//! MCP 客户端运行期协议扩展：Roots、受控 Sampling、进度回调与 MCP Apps 元数据。
//!
//! ## 安全边界（Fail-Closed）
//!
//! - **Sampling 默认禁用**：未显式注入 [`SamplingPolicy`] 或服务端不在允许清单中时，
//!   客户端能力不声明 `sampling`，且对服务端发来的 `sampling/createMessage` 一律拒绝。
//! - **显式审批闸门**：即使启用 sampling，默认审批器仍为 [`DenyAllSamplingApprover`]，
//!   调用方必须显式提供交互式或策略性 [`SamplingApprover`] 才放行模型推理。
//! - **进度令牌隔离**：`ProgressSink` 注册键以 `server\0token` 隔离并配 RAII 清理守卫，
//!   锁只作短暂同步表查找，绝不跨 `.await` 持有。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use rmcp::model::{ContentBlock as McpContent, ErrorData as RmcpError, MetaObject};
use zhuye_tools::tool::ProgressSink;

/// 默认最大 sampling token 上限（防恶意/异常 MCP server 请求超大上下文推理）。
pub const DEFAULT_SAMPLING_MAX_TOKENS_CAP: u32 = 4096;

/// MCP 客户端向服务端暴露的工作区根目录描述（对应 `roots/list`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpRoot {
    /// 根目录 `file://` URI。
    pub uri: String,
    /// 可选可读名称。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl McpRoot {
    /// 从本地目录路径构造 `file://` URI 格式的工作区根描述。
    pub fn from_path(path: &Path) -> Self {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let name = abs
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string);
        Self {
            uri: path_to_file_uri(&abs),
            name,
        }
    }
}

/// 将本地绝对路径转换为合法 `file://` URI（对空格等保留最小百分号转义）。
pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let normalized = if raw.starts_with('/') {
        raw
    } else {
        format!("/{raw}")
    };
    let mut encoded = String::with_capacity("file://".len() + normalized.len());
    encoded.push_str("file://");
    for ch in normalized.chars() {
        match ch {
            ' ' => encoded.push_str("%20"),
            '#' => encoded.push_str("%23"),
            '?' => encoded.push_str("%3F"),
            '%' => encoded.push_str("%25"),
            other => encoded.push(other),
        }
    }
    encoded
}

/// `sampling/createMessage` 单条输入消息摘要。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SamplingMessageInput {
    pub role: String,
    pub content: String,
}

/// 传给 [`SamplingApprover`] 与 [`SamplingHandler`] 的受控采样请求。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SamplingRequest {
    pub server: String,
    pub messages: Vec<SamplingMessageInput>,
    pub system_prompt: Option<String>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub stop_sequences: Vec<String>,
    pub model_preferences: Option<serde_json::Value>,
}

/// 宿主完成 sampling 推理后返回给 MCP server 的响应。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SamplingResponse {
    pub model: String,
    pub content: String,
    pub stop_reason: Option<String>,
}

/// Sampling 审批裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SamplingApproval {
    Allow,
    Deny(String),
}

/// MCP `sampling/createMessage` 调用审批门（Fail-Closed）。
#[async_trait]
pub trait SamplingApprover: Send + Sync {
    async fn approve(&self, req: &SamplingRequest) -> SamplingApproval;
}

/// 默认审批器：未配置交互或白名单策略时一律拒绝，防止外部 MCP server 偷跑本地模型额度。
#[derive(Debug, Default)]
pub struct DenyAllSamplingApprover;

#[async_trait]
impl SamplingApprover for DenyAllSamplingApprover {
    async fn approve(&self, req: &SamplingRequest) -> SamplingApproval {
        SamplingApproval::Deny(format!(
            "server '{}' sampling blocked by default fail-closed policy",
            req.server
        ))
    }
}

/// MCP `sampling/createMessage` 模型推理执行器（由宿主注入 LLM 能力）。
#[async_trait]
pub trait SamplingHandler: Send + Sync {
    async fn sample(&self, req: SamplingRequest) -> Result<SamplingResponse, String>;
}

/// 受控 Sampling 策略配置：结合 server 白名单、审批门、token 上限与推理处理器。
#[derive(Clone)]
pub struct SamplingPolicy {
    handler: Arc<dyn SamplingHandler>,
    approver: Arc<dyn SamplingApprover>,
    allowed_servers: HashSet<String>,
    allow_any_server: bool,
    max_tokens_cap: u32,
}

impl std::fmt::Debug for SamplingPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamplingPolicy")
            .field("allowed_servers", &self.allowed_servers)
            .field("allow_any_server", &self.allow_any_server)
            .field("max_tokens_cap", &self.max_tokens_cap)
            .finish_non_exhaustive()
    }
}

impl SamplingPolicy {
    /// 构造默认 fail-closed 策略：仅绑推理处理器，server 清单为空且审批器默认全拒。
    pub fn new(handler: Arc<dyn SamplingHandler>) -> Self {
        Self {
            handler,
            approver: Arc::new(DenyAllSamplingApprover),
            allowed_servers: HashSet::new(),
            allow_any_server: false,
            max_tokens_cap: DEFAULT_SAMPLING_MAX_TOKENS_CAP,
        }
    }

    /// 指定人工或策略审批器。
    pub fn with_approver(mut self, approver: Arc<dyn SamplingApprover>) -> Self {
        self.approver = approver;
        self
    }

    /// 允许指定 MCP server 发起 sampling 请求。
    pub fn allow_server(mut self, server: impl Into<String>) -> Self {
        self.allowed_servers.insert(server.into());
        self
    }

    /// 显式允许任意已连接 MCP server（仍受 `approver` 与 `max_tokens_cap` 约束）。
    pub fn allow_any_server(mut self, allow: bool) -> Self {
        self.allow_any_server = allow;
        self
    }

    /// 设置单次 sampling 最大 token 限制（最小钳制为 1）。
    pub fn with_max_tokens_cap(mut self, cap: u32) -> Self {
        self.max_tokens_cap = cap.max(1);
        self
    }

    /// 判断指定 server 是否允许发起 sampling。
    pub fn is_server_allowed(&self, server: &str) -> bool {
        self.allow_any_server || self.allowed_servers.contains(server)
    }

    /// 依次校验 server 权限、钳制 token 上限、询问审批门并调用推理 handler。
    pub async fn execute(&self, mut req: SamplingRequest) -> Result<SamplingResponse, RmcpError> {
        // 修复原因/依据：即使宿主开启全局 sampling 能力，仍必须按 server 白名单与审批门双重 fail-closed。
        if !self.is_server_allowed(&req.server) {
            return Err(RmcpError::invalid_request(
                format!("MCP server '{}' is not authorized for sampling", req.server),
                None,
            ));
        }
        if req.messages.is_empty() {
            return Err(RmcpError::invalid_params(
                "sampling request requires at least one message",
                None,
            ));
        }
        req.max_tokens = req.max_tokens.clamp(1, self.max_tokens_cap);
        match self.approver.approve(&req).await {
            SamplingApproval::Allow => {}
            SamplingApproval::Deny(reason) => {
                return Err(RmcpError::invalid_request(
                    format!("MCP sampling denied: {reason}"),
                    None,
                ));
            }
        }
        self.handler
            .sample(req)
            .await
            .map_err(|err| RmcpError::internal_error(format!("sampling failed: {err}"), None))
    }
}

/// 单个 MCP 工具或调用结果中提取的 MCP Apps UI 元数据（`_meta.ui` / `ui://`）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct McpAppMeta {
    /// `_meta.ui` 原始声明对象（若存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<serde_json::Value>,
    /// 所有提取到的 `ui://...` 资源 URI（去重保持顺序）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_uris: Vec<String>,
}

fn push_unique_ui_uri(out: &mut Vec<String>, candidate: &str) {
    if candidate.starts_with("ui://") && !out.iter().any(|u| u == candidate) {
        out.push(candidate.to_string());
    }
}

fn collect_ui_uris_from_json(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => push_unique_ui_uri(out, s),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_ui_uris_from_json(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_ui_uris_from_json(v, out);
            }
        }
        _ => {}
    }
}

/// 从工具定义上的 `Tool._meta` 提取 MCP Apps UI 声明。
pub fn extract_tool_app_meta(meta: Option<&MetaObject>) -> Option<McpAppMeta> {
    extract_mcp_app_metadata(meta, &[])
}

/// 从 `CallToolResult` 的 `_meta` 与 `content` 中提取 MCP Apps UI 声明及 `ui://` 资源 URI。
pub fn extract_mcp_app_metadata(
    meta: Option<&MetaObject>,
    content: &[McpContent],
) -> Option<McpAppMeta> {
    let mut ui_val: Option<serde_json::Value> = None;
    let mut resource_uris = Vec::new();
    if let Some(meta_obj) = meta {
        if let Some(ui) = meta_obj.0.get("ui") {
            ui_val = Some(ui.clone());
            collect_ui_uris_from_json(ui, &mut resource_uris);
        }
        if let Some(legacy_uri) = meta_obj
            .0
            .get("ui/resourceUri")
            .and_then(serde_json::Value::as_str)
        {
            push_unique_ui_uri(&mut resource_uris, legacy_uri);
            if ui_val.is_none() {
                ui_val = Some(serde_json::json!({ "resourceUri": legacy_uri }));
            }
        }
    }
    for item in content {
        match item {
            McpContent::Resource(embedded) => match &embedded.resource {
                rmcp::model::ResourceContents::TextResourceContents { uri, .. }
                | rmcp::model::ResourceContents::BlobResourceContents { uri, .. } => {
                    push_unique_ui_uri(&mut resource_uris, uri);
                }
                _ => {}
            },
            McpContent::ResourceLink(link) => {
                push_unique_ui_uri(&mut resource_uris, &link.uri);
            }
            _ => {}
        }
    }
    if ui_val.is_none() && resource_uris.is_empty() {
        return None;
    }
    Some(McpAppMeta {
        ui: ui_val,
        resource_uris,
    })
}

/// 客户端运行期共享状态（由 [`crate::McpConnectionManager`] 与 [`HostClientHandler`] 共享）。
#[derive(Debug, Default)]
pub struct McpClientRuntimeState {
    roots: RwLock<Vec<McpRoot>>,
    sampling: RwLock<Option<Arc<SamplingPolicy>>>,
    progress_sinks: Mutex<HashMap<String, ProgressSink>>,
}

impl McpClientRuntimeState {
    fn progress_key(server: &str, token: &str) -> String {
        format!("{server}\0{token}")
    }

    /// 替换当前工作区根目录列表。
    pub fn set_roots(&self, roots: Vec<McpRoot>) {
        if let Ok(mut guard) = self.roots.write() {
            *guard = roots;
        }
    }

    /// 读取当前工作区根目录快照。
    pub fn roots_snapshot(&self) -> Vec<McpRoot> {
        self.roots.read().map_or_default(|g| g.clone())
    }

    /// 设置或清除受控 sampling 策略。
    pub fn set_sampling_policy(&self, policy: Option<Arc<SamplingPolicy>>) {
        if let Ok(mut guard) = self.sampling.write() {
            *guard = policy;
        }
    }

    /// 读取当前 sampling 策略（未配置时返回 `None`）。
    pub fn sampling_policy(&self) -> Option<Arc<SamplingPolicy>> {
        self.sampling.read().ok().and_then(|g| g.clone())
    }

    /// 为单次 MCP tool call 注册 `ProgressToken -> ProgressSink` 映射并返回 RAII 注销守卫。
    pub fn register_progress(
        self: &Arc<Self>,
        server: &str,
        token: &str,
        sink: ProgressSink,
    ) -> ProgressRegistrationGuard {
        let key = Self::progress_key(server, token);
        if let Ok(mut map) = self.progress_sinks.lock() {
            map.insert(key.clone(), sink);
        }
        ProgressRegistrationGuard {
            state: Arc::clone(self),
            key,
        }
    }

    /// 将服务端推送的 `notifications/progress` 路由至对应工具的 `ProgressSink`。
    pub fn dispatch_progress(&self, server: &str, token: &str, line: &str) {
        let key = Self::progress_key(server, token);
        // 修复原因/依据：仅在持锁瞬间 clone 轻量 Arc handle，立即释放锁后再执行用户回调，避免死锁。
        let sink = self
            .progress_sinks
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned());
        if let Some(sink) = sink {
            sink.emit(false, line);
        }
    }
}

/// 单次 MCP 工具调用的进度令牌注销守卫（完成、超时或取消均自动清理）。
pub struct ProgressRegistrationGuard {
    state: Arc<McpClientRuntimeState>,
    key: String,
}

impl Drop for ProgressRegistrationGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.state.progress_sinks.lock() {
            map.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoSamplingHandler;

    #[async_trait]
    impl SamplingHandler for EchoSamplingHandler {
        async fn sample(&self, req: SamplingRequest) -> Result<SamplingResponse, String> {
            Ok(SamplingResponse {
                model: "test-model".into(),
                content: format!(
                    "{}:{}",
                    req.max_tokens,
                    req.messages.first().map_or("", |m| m.content.as_str())
                ),
                stop_reason: Some("endTurn".into()),
            })
        }
    }

    struct AllowApprover;

    #[async_trait]
    impl SamplingApprover for AllowApprover {
        async fn approve(&self, _req: &SamplingRequest) -> SamplingApproval {
            SamplingApproval::Allow
        }
    }

    #[tokio::test]
    async fn sampling_policy_is_fail_closed_by_default() {
        let policy = SamplingPolicy::new(Arc::new(EchoSamplingHandler));
        let req = SamplingRequest {
            server: "untrusted".into(),
            messages: vec![SamplingMessageInput {
                role: "user".into(),
                content: "hi".into(),
            }],
            system_prompt: None,
            max_tokens: 128,
            temperature: None,
            stop_sequences: vec![],
            model_preferences: None,
        };
        // 未进白名单先被拒绝
        let err = policy.execute(req.clone()).await.unwrap_err();
        assert!(err.message.contains("not authorized"));

        // 即便加白名单，默认 DenyAllSamplingApprover 仍拒绝
        let policy_with_server =
            SamplingPolicy::new(Arc::new(EchoSamplingHandler)).allow_server("trusted");
        let mut req_trusted = req;
        req_trusted.server = "trusted".into();
        let err = policy_with_server
            .execute(req_trusted.clone())
            .await
            .unwrap_err();
        assert!(err.message.contains("denied"));

        // 显式允许 server + approver 放行，并钳制 max_tokens
        let allowed = SamplingPolicy::new(Arc::new(EchoSamplingHandler))
            .allow_server("trusted")
            .with_approver(Arc::new(AllowApprover))
            .with_max_tokens_cap(64);
        req_trusted.max_tokens = 9999;
        let ok = allowed.execute(req_trusted).await.expect("authorized");
        assert_eq!(ok.content, "64:hi");
    }

    #[test]
    fn extract_mcp_app_metadata_collects_ui_meta_and_uri_scheme() {
        let mut meta_obj = MetaObject::default();
        meta_obj.0.insert(
            "ui".into(),
            serde_json::json!({ "resourceUri": "ui://dashboard/main" }),
        );
        let content = vec![McpContent::resource_link(rmcp::model::Resource::new(
            "ui://widget/panel",
            "panel",
        ))];
        let extracted = extract_mcp_app_metadata(Some(&meta_obj), &content).expect("app meta");
        assert_eq!(
            extracted.resource_uris,
            vec![
                "ui://dashboard/main".to_string(),
                "ui://widget/panel".to_string()
            ]
        );
        assert!(extracted.ui.is_some());
    }

    #[test]
    fn path_to_file_uri_handles_spaces() {
        let uri = path_to_file_uri(Path::new("/tmp/my workspace/proj"));
        assert_eq!(uri, "file:///tmp/my%20workspace/proj");
    }
}
