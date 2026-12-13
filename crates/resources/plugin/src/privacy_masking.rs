//! `privacy-masking` 进程内 `RuntimePlugin` —— 出站可逆隐私/密钥脱敏与流式/工具参数还原。
//!
//! 实现 [`LlmTrafficTransform`] 契约：
//! 1. 请求离机前将文本与历史工具参数中的密钥（复用 `zhuye_sanitize::default_patterns`）与
//!    PII（复用 `zhuye_tools::sanitize::pii::default_pii_rules`）替换为会话级稳定占位符
//!    `{{PRIV_<KIND>_<ID>}}`，映射表仅驻留内存；
//! 2. 流式输出通过 `DelimitedPlaceholderBuffer` 跨 SSE/UTF-8 边界无损还原；
//! 3. 工具执行前在 `ToolExecutionQueue` 内存中还原参数占位符，落盘 rollout 保持脱敏态；
//! 4. 启用 `block_unmasked_leak` 时执行二遍复检，发现未屏蔽明文密钥则 fail-closed 拦截发送。

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_sanitize::CompiledPattern;
use zhuye_sanitize::traffic::{
    DelimitedPlaceholderBuffer, LlmTrafficTransform, OutboundTextBatch, StreamDeltaUnmasker,
    TrafficTransformError,
};
use zhuye_tools::sanitize::pii::{PiiRule, default_pii_rules};
use zhuye_tools::{Tool, ToolContext};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

static SECRET_PATTERNS: LazyLock<Vec<CompiledPattern>> =
    LazyLock::new(zhuye_sanitize::default_patterns);
static PII_RULES: LazyLock<Vec<PiiRule>> = LazyLock::new(default_pii_rules);

/// `privacy-masking` 运行时配置（对应 `[plugins.config.privacy-masking]`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyMaskingConfig {
    pub enabled: bool,
    pub mask_secrets: bool,
    pub mask_pii: bool,
    /// 是否放行回环与未指定测试 IP（`127.0.0.1`、`0.0.0.0`），避免本地服务 URL 被改写。
    pub ignore_loopback_ip: bool,
    /// 免脱敏白名单字面量（如已知公开示例串）。
    pub allowlist: Vec<String>,
    /// 出站脱敏后若仍检出高危密钥，是否触发 fail-closed 阻断请求。
    pub block_unmasked_leak: bool,
    /// 视为「已脱敏安全标记」的附加字面量（在内置 `{{PRIV_` / `[REDACTED` 之外）。
    /// 修复原因：`[sanitize].marker`（如 `<MASKED_SECRET>`）先于本插件把密钥
    /// 替换为用户自定义标记；若本插件不识别该标记，KEY_ASSIGN 等赋值形态会
    /// 把标记当敏感值再掩一层 `{{PRIV_SEC_*}}`，用户可见的 marker 契约被破坏。
    /// 会话装配时由 `[sanitize].marker` 自动注入。
    pub safe_markers: Vec<String>,
}

impl Default for PrivacyMaskingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mask_secrets: true,
            mask_pii: true,
            ignore_loopback_ip: true,
            allowlist: Vec::new(),
            block_unmasked_leak: true,
            safe_markers: Vec::new(),
        }
    }
}

impl PrivacyMaskingConfig {
    pub fn apply_plugin_json_override(&mut self, val: &serde_json::Value) {
        let Some(obj) = val.as_object() else {
            return;
        };
        if let Some(v) = obj.get("enabled").and_then(serde_json::Value::as_bool) {
            self.enabled = v;
        }
        if let Some(v) = obj.get("mask_secrets").and_then(serde_json::Value::as_bool) {
            self.mask_secrets = v;
        }
        if let Some(v) = obj.get("mask_pii").and_then(serde_json::Value::as_bool) {
            self.mask_pii = v;
        }
        if let Some(v) = obj
            .get("ignore_loopback_ip")
            .and_then(serde_json::Value::as_bool)
        {
            self.ignore_loopback_ip = v;
        }
        if let Some(v) = obj
            .get("block_unmasked_leak")
            .and_then(serde_json::Value::as_bool)
        {
            self.block_unmasked_leak = v;
        }
        if let Some(arr) = obj.get("allowlist").and_then(serde_json::Value::as_array) {
            self.allowlist = arr
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
        if let Some(arr) = obj
            .get("safe_markers")
            .and_then(serde_json::Value::as_array)
        {
            self.safe_markers = arr
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
    }
}

/// 单会话双向映射表（单向容量上限防内存无限膨胀）。
#[derive(Default)]
struct SessionVault {
    next_id: u64,
    raw_to_placeholder: HashMap<String, String>,
    placeholder_to_raw: HashMap<String, String>,
}

const MAX_VAULT_ENTRIES_PER_SESSION: usize = 4096;

/// 会话级脱敏/还原内存保险库与审计计数器。
#[derive(Default)]
pub struct PrivacyVault {
    sessions: RwLock<HashMap<String, SessionVault>>,
    pub masked_total: AtomicU64,
    pub stream_unmasked_total: AtomicU64,
    pub tool_unmasked_total: AtomicU64,
    pub blocked_total: AtomicU64,
}

impl PrivacyVault {
    fn intern(&self, session_id: &str, kind: &str, raw: &str) -> String {
        let mut sessions = self.sessions.write();
        let entry = sessions.entry(session_id.to_string()).or_default();
        if let Some(existing) = entry.raw_to_placeholder.get(raw) {
            return existing.clone();
        }
        if entry.raw_to_placeholder.len() >= MAX_VAULT_ENTRIES_PER_SESSION {
            // 超过单会话映射上限时停止分配新可逆槽位，退回不可逆占位符避免内存无界增长。
            return format!("{{{{PRIV_{kind}_OVERFLOW}}}}");
        }
        entry.next_id += 1;
        let placeholder = format!("{{{{PRIV_{kind}_{}}}}}", entry.next_id);
        entry
            .raw_to_placeholder
            .insert(raw.to_string(), placeholder.clone());
        entry
            .placeholder_to_raw
            .insert(placeholder.clone(), raw.to_string());
        self.masked_total.fetch_add(1, Ordering::Relaxed);
        placeholder
    }

    fn resolve(&self, session_id: &str, placeholder: &str) -> Option<String> {
        let sessions = self.sessions.read();
        sessions
            .get(session_id)
            .and_then(|s| s.placeholder_to_raw.get(placeholder))
            .cloned()
    }

    /// 会话结束后清理该会话占用的可逆映射表，防止长驻服务内存中积累过期映射。
    pub fn remove_session(&self, session_id: &str) {
        self.sessions.write().remove(session_id);
    }

    /// 只读审计统计摘要（绝不返回任何原始敏感值）。
    pub fn snapshot(&self, session_id: &str) -> serde_json::Value {
        let active_mappings = self
            .sessions
            .read()
            .get(session_id)
            .map_or(0, |s| s.placeholder_to_raw.len());
        serde_json::json!({
            "active_mappings": active_mappings,
            "masked_total": self.masked_total.load(Ordering::Relaxed),
            "stream_unmasked_total": self.stream_unmasked_total.load(Ordering::Relaxed),
            "tool_unmasked_total": self.tool_unmasked_total.load(Ordering::Relaxed),
            "blocked_total": self.blocked_total.load(Ordering::Relaxed),
        })
    }
}

/// 判断单个脱敏标记是否匹配 `[sanitize]` 产出的已脱敏形态。
///
/// 修复原因：此前 `raw.contains(marker)` 若遇到较短的用户自定义标记（如 `"MASK"`），
/// 会让含该子串的真实明文密钥（如 `token=MASK_REAL_SECRET_8899`）同时绕过出站脱敏与
/// `verify_no_secret_leak` 复检。收敛为精确字面量、`scheme://<marker>`（`DB_URL`）
/// 以及 `[<inner>:<type_id>]`（`typed_marker`）三种合法产出形态。
fn matches_safe_marker(raw: &str, marker: &str) -> bool {
    if raw == marker {
        return true;
    }
    if raw
        .split_once("://")
        .is_some_and(|(_, rest)| rest == marker)
    {
        return true;
    }
    let inner = marker.strip_prefix('[').unwrap_or(marker);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    raw.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|body| body.rsplit_once(':'))
        .is_some_and(|(lhs, suffix)| {
            lhs == inner
                && !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// 判断单个片段是否为本插件自身签发的 `{{PRIV_<KIND>_<ID|OVERFLOW>}}` 占位符。
///
/// 修复原因：此前 `is_already_safe_token` 直接使用 `raw.contains("{{PRIV_")` 与
/// `raw.contains("[REDACTED")`，导致任意包含该子串的真实明文密钥（如
/// `token={{PRIV_REAL_SECRET_1234` 或 `token=[REDACTED_REAL_SECRET`）都能同时绕过
/// 出站脱敏与 `verify_no_secret_leak` 二次复检。改为精确结构校验，并严格复用
/// `matches_safe_marker(raw, "[REDACTED]")`。
fn is_vault_placeholder(raw: &str) -> bool {
    let Some(inner) = raw
        .strip_prefix("{{PRIV_")
        .and_then(|s| s.strip_suffix("}}"))
    else {
        return false;
    };
    let Some((kind, id)) = inner.rsplit_once('_') else {
        return false;
    };
    !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && (id == "OVERFLOW" || (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())))
}

fn is_already_safe_token(raw: &str, cfg: &PrivacyMaskingConfig) -> bool {
    let is_vault_token = is_vault_placeholder(raw)
        || raw
            .split_once("://")
            .is_some_and(|(_, rest)| is_vault_placeholder(rest));
    is_vault_token
        || matches_safe_marker(raw, "[REDACTED]")
        // 用户配置的脱敏标记（如 `<MASKED_SECRET>`）已被 [sanitize] 层先行替换,
        // 不再二次掩码(修复依据见 PrivacyMaskingConfig::safe_markers 与 matches_safe_marker)。
        || cfg
            .safe_markers
            .iter()
            .any(|marker| matches_safe_marker(raw, marker))
        || (cfg.ignore_loopback_ip && (raw == "127.0.0.1" || raw == "0.0.0.0"))
        || cfg.allowlist.iter().any(|allowed| allowed == raw)
}

fn replace_matches_in_string(
    input: &str,
    session_id: &str,
    kind: &str,
    cfg: &PrivacyMaskingConfig,
    vault: &PrivacyVault,
    mut spans: impl Iterator<Item = (usize, usize)>,
) -> Option<String> {
    let mut rebuilt = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut modified = false;
    for (start, end) in &mut spans {
        if start >= end || start < last {
            continue;
        }
        let raw = &input[start..end];
        if is_already_safe_token(raw, cfg) {
            continue;
        }
        rebuilt.push_str(&input[last..start]);
        let ph = vault.intern(session_id, kind, raw);
        rebuilt.push_str(&ph);
        last = end;
        modified = true;
    }
    if modified {
        rebuilt.push_str(&input[last..]);
        Some(rebuilt)
    } else {
        None
    }
}

fn mask_with_regex(
    text: &str,
    session_id: &str,
    cfg: &PrivacyMaskingConfig,
    vault: &PrivacyVault,
    is_secret: bool,
) -> String {
    let mut current = text.to_string();
    if is_secret {
        for pat in SECRET_PATTERNS.iter() {
            let kind = format!("SEC_{}", pat.id);
            let spans = pat
                .regex()
                .captures_iter(&current)
                .filter_map(|caps| extract_secret_target_span(pat.id, &caps));
            if let Some(next) =
                replace_matches_in_string(&current, session_id, &kind, cfg, vault, spans)
            {
                current = next;
            }
        }
    } else {
        for rule in PII_RULES.iter() {
            let spans = rule
                .regex()
                .find_iter(&current)
                .map(|m| (m.start(), m.end()));
            if let Some(next) =
                replace_matches_in_string(&current, session_id, rule.code, cfg, vault, spans)
            {
                current = next;
            }
        }
    }
    current
}

fn verify_no_secret_leak(text: &str, cfg: &PrivacyMaskingConfig) -> Option<&'static str> {
    for pat in SECRET_PATTERNS.iter() {
        for caps in pat.regex().captures_iter(text) {
            let Some((start, end)) = extract_secret_target_span(pat.id, &caps) else {
                continue;
            };
            let raw = &text[start..end];
            if !is_already_safe_token(raw, cfg) {
                return Some(pat.id);
            }
        }
    }
    None
}

fn mask_string_in_place(
    s: &mut String,
    session_id: &str,
    cfg: &PrivacyMaskingConfig,
    vault: &PrivacyVault,
) -> Result<(), TrafficTransformError> {
    if !cfg.enabled || s.is_empty() {
        return Ok(());
    }
    let mut updated = std::mem::take(s);
    if cfg.mask_secrets {
        updated = mask_with_regex(&updated, session_id, cfg, vault, true);
    }
    if cfg.mask_pii {
        updated = mask_with_regex(&updated, session_id, cfg, vault, false);
    }
    if cfg.mask_secrets
        && cfg.block_unmasked_leak
        && let Some(rule_id) = verify_no_secret_leak(&updated, cfg)
    {
        vault.blocked_total.fetch_add(1, Ordering::Relaxed);
        *s = updated;
        return Err(TrafficTransformError::new(
            "privacy_masking_leak",
            format!("出站复检发现未屏蔽密钥片段 ({rule_id})，已 fail-closed 拦截请求"),
        ));
    }
    *s = updated;
    Ok(())
}

fn mask_json_value(
    val: &mut serde_json::Value,
    session_id: &str,
    cfg: &PrivacyMaskingConfig,
    vault: &PrivacyVault,
) -> Result<(), TrafficTransformError> {
    match val {
        serde_json::Value::String(s) => mask_string_in_place(s, session_id, cfg, vault),
        serde_json::Value::Array(arr) => {
            for item in arr {
                mask_json_value(item, session_id, cfg, vault)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                mask_json_value(v, session_id, cfg, vault)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn extract_secret_target_span(id: &str, caps: &regex::Captures<'_>) -> Option<(usize, usize)> {
    let m = match id {
        // KEY_ASSIGN / BEARER_TOKEN 只替换敏感值载荷，保留键名/Bearer 语法便于模型理解上下文。
        "KEY_ASSIGN" => caps.get(4),
        "BEARER_TOKEN" => caps.get(1),
        _ => caps.get(0),
    }?;
    Some((m.start(), m.end()))
}

fn resolve_and_count_placeholder(
    vault: &PrivacyVault,
    session_id: &str,
    placeholder: &str,
    counter: &AtomicU64,
) -> Option<String> {
    let raw = vault.resolve(session_id, placeholder)?;
    counter.fetch_add(1, Ordering::Relaxed);
    Some(raw)
}

struct PrivacyStreamUnmasker {
    session_id: String,
    vault: Arc<PrivacyVault>,
    buf: DelimitedPlaceholderBuffer,
}

impl StreamDeltaUnmasker for PrivacyStreamUnmasker {
    fn push_chunk(&mut self, chunk: &str) -> Result<String, TrafficTransformError> {
        Ok(self.buf.push_with(chunk, |ph| {
            resolve_and_count_placeholder(
                &self.vault,
                &self.session_id,
                ph,
                &self.vault.stream_unmasked_total,
            )
        }))
    }

    fn finish(&mut self) -> Result<String, TrafficTransformError> {
        Ok(self.buf.finish_with(|ph| {
            resolve_and_count_placeholder(
                &self.vault,
                &self.session_id,
                ph,
                &self.vault.stream_unmasked_total,
            )
        }))
    }
}

struct PrivacyTrafficTransform {
    cfg: PrivacyMaskingConfig,
    vault: Arc<PrivacyVault>,
}

fn unmask_json_value(
    val: &serde_json::Value,
    session_id: &str,
    vault: &PrivacyVault,
) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => {
            let mut buf = DelimitedPlaceholderBuffer::new("{{PRIV_", "}}", 96);
            let mut out = buf.push_with(s, |ph| {
                resolve_and_count_placeholder(vault, session_id, ph, &vault.tool_unmasked_total)
            });
            out.push_str(&buf.finish_with(|ph| {
                resolve_and_count_placeholder(vault, session_id, ph, &vault.tool_unmasked_total)
            }));
            serde_json::Value::String(out)
        }
        serde_json::Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|v| unmask_json_value(v, session_id, vault))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), unmask_json_value(v, session_id, vault)))
                .collect(),
        ),
        other => other.clone(),
    }
}

impl LlmTrafficTransform for PrivacyTrafficTransform {
    fn transform_id(&self) -> &str {
        "privacy-masking"
    }

    fn transform_outbound(
        &self,
        batch: &mut OutboundTextBatch<'_>,
    ) -> Result<(), TrafficTransformError> {
        if !self.cfg.enabled {
            return Ok(());
        }
        for txt in &mut batch.texts {
            mask_string_in_place(txt, batch.session_id, &self.cfg, &self.vault)?;
        }
        for arg in &mut batch.tool_args {
            mask_json_value(arg, batch.session_id, &self.cfg, &self.vault)?;
        }
        Ok(())
    }

    fn new_stream_unmasker(&self, session_id: &str) -> Box<dyn StreamDeltaUnmasker> {
        Box::new(PrivacyStreamUnmasker {
            session_id: session_id.to_string(),
            vault: Arc::clone(&self.vault),
            buf: DelimitedPlaceholderBuffer::new("{{PRIV_", "}}", 96),
        })
    }

    fn unmask_tool_args(
        &self,
        session_id: &str,
        _tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, TrafficTransformError> {
        Ok(unmask_json_value(args, session_id, &self.vault))
    }
}

struct PrivacyStatusTool {
    vault: Arc<PrivacyVault>,
}

#[async_trait]
impl Tool for PrivacyStatusTool {
    fn name(&self) -> &str {
        "privacy_status"
    }

    fn description(&self) -> &str {
        "查看当前会话可逆隐私/密钥脱敏计数与映射统计（不返回明文）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let stats = self.vault.snapshot(&ctx.session_id.to_string());
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&stats).unwrap_or_else(|_| stats.to_string()),
            )],
            is_error: false,
            metadata: stats,
            elapsed_ms: 0,
        })
    }
}

struct PrivacySessionCleanupHook {
    vault: Arc<PrivacyVault>,
}

#[async_trait]
impl Hook for PrivacySessionCleanupHook {
    fn name(&self) -> &str {
        "privacy-masking:session-cleanup"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::SessionEnd]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        if let HookEvent::SessionEnd { session_id, .. } = event {
            self.vault.remove_session(&session_id.to_string());
        }
        Ok(HookDecision::Allow)
    }
}

/// `privacy-masking` 进程内默认开启插件。
#[derive(Default)]
pub struct PrivacyMaskingPlugin {
    base_config: PrivacyMaskingConfig,
    vault: Arc<PrivacyVault>,
    /// 会话装配时注入的 `[sanitize].marker`(None = 未配置/用默认 `[REDACTED]`)。
    sanitize_marker: Option<String>,
}

impl PrivacyMaskingPlugin {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入 `[sanitize].marker`:自定义标记在本插件之前生效,必须纳入
    /// 「已脱敏」识别,否则会被赋值形态密钥正则二次掩码(见
    /// `PrivacyMaskingConfig::safe_markers` doc-comment)。
    pub fn with_sanitize_marker(mut self, marker: Option<String>) -> Self {
        self.sanitize_marker = marker.filter(|m| !m.trim().is_empty());
        self
    }

    pub fn vault(&self) -> Arc<PrivacyVault> {
        Arc::clone(&self.vault)
    }
}

#[async_trait]
impl RuntimePlugin for PrivacyMaskingPlugin {
    fn name(&self) -> &str {
        "privacy-masking"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.base_config.hash(&mut hasher);
        self.sanitize_marker.hash(&mut hasher);
        hasher.finish()
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "privacy-audit".into(),
                slot: PluginUiSlot::TelemetryTab,
                label: "隐私脱敏审计".into(),
                description: Some("查看出站密钥与 PII 占位符映射次数及工具还原统计".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut merged = self.base_config.clone();
        merged.apply_plugin_json_override(&ctx.config);
        // 修复原因：当 `[plugins.config.privacy-masking].enabled = false` 时，不应继续向
        // 注册表挂载 `privacy_status` 工具，避免向模型暴露已停用的隐私脱敏工具面。
        if !merged.enabled {
            return Ok(PluginContributions::default());
        }
        // `[sanitize].marker` 注入为安全标记:该标记先于本插件替换密钥,
        // 不得被二次掩码(修复依据见 safe_markers doc-comment)。
        if let Some(marker) = self.sanitize_marker.as_ref() {
            if !merged.safe_markers.contains(marker) {
                merged.safe_markers.push(marker.clone());
            }
        }
        let transform: Arc<dyn LlmTrafficTransform> = Arc::new(PrivacyTrafficTransform {
            cfg: merged,
            vault: Arc::clone(&self.vault),
        });
        let tool: Arc<dyn Tool> = Arc::new(PrivacyStatusTool {
            vault: Arc::clone(&self.vault),
        });
        let cleanup_hook: Arc<dyn Hook> = Arc::new(PrivacySessionCleanupHook {
            vault: Arc::clone(&self.vault),
        });
        Ok(PluginContributions {
            hooks: vec![cleanup_hook],
            traffic_transforms: vec![transform],
            tools: vec![(PluginToolTrust::Builtin, tool)],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_outbound_unmasks_split_chunks_and_tool_args_reversibly() {
        let vault = Arc::new(PrivacyVault::default());
        let transform = PrivacyTrafficTransform {
            cfg: PrivacyMaskingConfig::default(),
            vault: Arc::clone(&vault),
        };
        let mut msg = "key=AKIA0000111122223333 email=alice@corp.io local=127.0.0.1".to_string();
        let mut arg_val = serde_json::json!({
            "token": "Bearer secret_bearer_token_for_unit_test_1234",
            "nested": ["192.168.10.25"]
        });
        let mut batch = OutboundTextBatch {
            session_id: "sess-priv-1",
            turn_id: "turn-1",
            model: "mock/test",
            provider: "mock",
            texts: vec![&mut msg],
            tool_args: vec![&mut arg_val],
        };
        transform.transform_outbound(&mut batch).unwrap();

        assert!(!msg.contains("AKIA0000111122223333"));
        assert!(!msg.contains("alice@corp.io"));
        assert!(msg.contains("127.0.0.1"), "回环测试地址不应被误脱敏");
        assert!(msg.contains("{{PRIV_"));
        assert!(arg_val["token"].as_str().unwrap().contains("{{PRIV_"));

        // 模拟 SSE 按字节切分占位符，流式还原必须拼回完整明文。
        let mut unmasker = transform.new_stream_unmasker("sess-priv-1");
        let split_at = msg.find("{{PRIV_").unwrap() + 5;
        let mut restored = unmasker.push_chunk(&msg[..split_at]).unwrap();
        restored.push_str(&unmasker.push_chunk(&msg[split_at..]).unwrap());
        restored.push_str(&unmasker.finish().unwrap());
        assert_eq!(
            restored,
            "key=AKIA0000111122223333 email=alice@corp.io local=127.0.0.1"
        );

        let unmasked_arg = transform
            .unmask_tool_args("sess-priv-1", "bash", &arg_val)
            .unwrap();
        assert_eq!(
            unmasked_arg["token"],
            serde_json::json!("Bearer secret_bearer_token_for_unit_test_1234")
        );
        assert_eq!(
            unmasked_arg["nested"][0],
            serde_json::json!("192.168.10.25")
        );
    }

    /// 修复回归:`[sanitize].marker`(如 `<MASKED_SECRET>`)先于本插件把密钥
    /// 替换为标记;标记必须纳入「已脱敏」识别,否则 KEY_ASSIGN 赋值形态会把
    /// 标记当敏感值二次掩码成 `{{PRIV_SEC_*}}`,破坏用户可见的 marker 契约。
    #[test]
    fn sanitize_marker_survives_outbound_masking() {
        let vault = Arc::new(PrivacyVault::default());
        let mut cfg = PrivacyMaskingConfig::default();
        cfg.safe_markers.push("<MASKED_SECRET>".to_string());
        let transform = PrivacyTrafficTransform {
            cfg,
            vault: Arc::clone(&vault),
        };
        // 模拟 [sanitize] 层已把 `token=ZHUYE_SUPER_TOKEN_8899` 替换为标记后的形态。
        let mut msg = "token=<MASKED_SECRET>".to_string();
        let mut batch = OutboundTextBatch {
            session_id: "sess-priv-marker",
            turn_id: "turn-marker",
            model: "mock/test",
            provider: "mock",
            texts: vec![&mut msg],
            tool_args: Vec::new(),
        };
        transform.transform_outbound(&mut batch).unwrap();
        assert_eq!(msg, "token=<MASKED_SECRET>", "自定义 marker 不得被二次掩码");
        assert!(!msg.contains("{{PRIV_"), "marker 不应进入占位符保险库");
    }

    /// 修复回归：短字面量 `safe_markers` 不得通过子串包含放行真实密钥。
    #[test]
    fn short_safe_marker_does_not_bypass_real_secret_substring() {
        let vault = Arc::new(PrivacyVault::default());
        let mut cfg = PrivacyMaskingConfig::default();
        cfg.safe_markers.push("MASK".to_string());
        let transform = PrivacyTrafficTransform {
            cfg,
            vault: Arc::clone(&vault),
        };
        let mut msg =
            "token=MASK url=postgres://MASK typed=[MASK:aws_key] secret=MASK_REAL_SECRET_8899"
                .to_string();
        let mut batch = OutboundTextBatch {
            session_id: "sess-priv-short",
            turn_id: "turn-short",
            model: "mock/test",
            provider: "mock",
            texts: vec![&mut msg],
            tool_args: Vec::new(),
        };
        transform.transform_outbound(&mut batch).unwrap();
        assert!(msg.contains("token=MASK "), "精确 marker 应保留: {msg}");
        assert!(
            msg.contains("url=postgres://MASK "),
            "DB_URL marker 应保留: {msg}"
        );
        assert!(
            msg.contains("typed=[MASK:aws_key]"),
            "typed marker 应保留: {msg}"
        );
        assert!(
            !msg.contains("MASK_REAL_SECRET_8899") && msg.contains("secret={{PRIV_SEC_KEY_ASSIGN_"),
            "含子串的真实密钥仍必须被掩码: {msg}"
        );
    }

    /// 修复回归：含有 `{{PRIV_` 或 `[REDACTED` 子串的真实密钥不得绕过出站脱敏与复检。
    #[test]
    fn crafted_placeholder_or_redacted_substring_does_not_bypass_masking() {
        let vault = Arc::new(PrivacyVault::default());
        let transform = PrivacyTrafficTransform {
            cfg: PrivacyMaskingConfig::default(),
            vault: Arc::clone(&vault),
        };
        let mut msg = "token=REAL_{{PRIV_FAKE_SECRET_XYZ Bearer REAL_[REDACTED_KEY_999 postgres://user:pass@host/{{PRIV_SEC_1}}".to_string();
        let mut batch = OutboundTextBatch {
            session_id: "sess-priv-bypass",
            turn_id: "turn-bypass",
            model: "mock/test",
            provider: "mock",
            texts: vec![&mut msg],
            tool_args: Vec::new(),
        };
        transform.transform_outbound(&mut batch).unwrap();
        assert!(
            !msg.contains("PRIV_FAKE_SECRET_XYZ"),
            "伪造占位符必须被掩码: {msg}"
        );
        assert!(
            !msg.contains("REAL_[REDACTED_KEY_999"),
            "伪造 REDACTED 前缀必须被掩码: {msg}"
        );
        assert!(
            !msg.contains("user:pass@host"),
            "DB_URL 夹带占位符仍必须被掩码: {msg}"
        );
        vault.remove_session("sess-priv-bypass");
        assert_eq!(vault.snapshot("sess-priv-bypass")["active_mappings"], 0);
    }
}
