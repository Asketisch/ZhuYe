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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

fn is_already_safe_token(raw: &str, cfg: &PrivacyMaskingConfig) -> bool {
    raw.starts_with("{{PRIV_")
        || raw.contains("[REDACTED")
        || (cfg.ignore_loopback_ip && (raw == "127.0.0.1" || raw == "0.0.0.0"))
        || cfg.allowlist.iter().any(|allowed| allowed == raw)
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
            let mut rebuilt = String::with_capacity(current.len());
            let mut last = 0usize;
            for caps in pat.regex().captures_iter(&current) {
                let Some((start, end)) = extract_secret_target_span(pat.id, &caps) else {
                    continue;
                };
                if start < last {
                    continue;
                }
                let raw = &current[start..end];
                if is_already_safe_token(raw, cfg) {
                    continue;
                }
                rebuilt.push_str(&current[last..start]);
                let ph = vault.intern(session_id, &format!("SEC_{}", pat.id), raw);
                rebuilt.push_str(&ph);
                last = end;
            }
            if last > 0 {
                rebuilt.push_str(&current[last..]);
                current = rebuilt;
            }
        }
    } else {
        for rule in PII_RULES.iter() {
            let mut rebuilt = String::with_capacity(current.len());
            let mut last = 0usize;
            for m in rule.regex().find_iter(&current) {
                let start = m.start();
                let end = m.end();
                if start < last {
                    continue;
                }
                let raw = &current[start..end];
                if is_already_safe_token(raw, cfg) {
                    continue;
                }
                rebuilt.push_str(&current[last..start]);
                let ph = vault.intern(session_id, rule.code, raw);
                rebuilt.push_str(&ph);
                last = end;
            }
            if last > 0 {
                rebuilt.push_str(&current[last..]);
                current = rebuilt;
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

struct PrivacyStreamUnmasker {
    session_id: String,
    vault: Arc<PrivacyVault>,
    buf: DelimitedPlaceholderBuffer,
}

impl StreamDeltaUnmasker for PrivacyStreamUnmasker {
    fn push_chunk(&mut self, chunk: &str) -> Result<String, TrafficTransformError> {
        Ok(self.buf.push_with(chunk, |ph| {
            let resolved = self.vault.resolve(&self.session_id, ph)?;
            self.vault
                .stream_unmasked_total
                .fetch_add(1, Ordering::Relaxed);
            Some(resolved)
        }))
    }

    fn finish(&mut self) -> Result<String, TrafficTransformError> {
        Ok(self.buf.finish_with(|ph| {
            let resolved = self.vault.resolve(&self.session_id, ph)?;
            self.vault
                .stream_unmasked_total
                .fetch_add(1, Ordering::Relaxed);
            Some(resolved)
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
                let raw = vault.resolve(session_id, ph)?;
                vault.tool_unmasked_total.fetch_add(1, Ordering::Relaxed);
                Some(raw)
            });
            out.push_str(&buf.finish_with(|ph| {
                let raw = vault.resolve(session_id, ph)?;
                vault.tool_unmasked_total.fetch_add(1, Ordering::Relaxed);
                Some(raw)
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

/// `privacy-masking` 进程内默认开启插件。
#[derive(Default)]
pub struct PrivacyMaskingPlugin {
    base_config: PrivacyMaskingConfig,
    vault: Arc<PrivacyVault>,
}

impl PrivacyMaskingPlugin {
    pub fn new() -> Self {
        Self::default()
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
        let transform: Arc<dyn LlmTrafficTransform> = Arc::new(PrivacyTrafficTransform {
            cfg: merged,
            vault: Arc::clone(&self.vault),
        });
        let tool: Arc<dyn Tool> = Arc::new(PrivacyStatusTool {
            vault: Arc::clone(&self.vault),
        });
        Ok(PluginContributions {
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
        let mut msg =
            "key=sk-ant-api03-1234567890abcdef1234567890 email=alice@corp.io local=127.0.0.1"
                .to_string();
        let mut arg_val = serde_json::json!({
            "token": "ghp_1234567890abcdefghij1234567890abcd",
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

        assert!(!msg.contains("sk-ant-api03"));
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
            "key=sk-ant-api03-1234567890abcdef1234567890 email=alice@corp.io local=127.0.0.1"
        );

        let unmasked_arg = transform
            .unmask_tool_args("sess-priv-1", "bash", &arg_val)
            .unwrap();
        assert_eq!(
            unmasked_arg["token"],
            serde_json::json!("ghp_1234567890abcdefghij1234567890abcd")
        );
        assert_eq!(
            unmasked_arg["nested"][0],
            serde_json::json!("192.168.10.25")
        );
    }
}
