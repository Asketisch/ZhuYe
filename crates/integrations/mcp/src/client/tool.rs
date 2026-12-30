//! `McpToolAdapter` — 把单个 MCP tool 包成 `zhuye_tools::Tool`。
//!
//! ## 关键约束
//!
//! - 工具全名强制 `mcp__<server>__<tool>` 前缀,与 7 个 Zhuye
//!   内置工具不冲突;并统一规整为 `^[A-Za-z0-9_-]{1,64}$`(见
//!   [`mcp_tool_full_name`]),避免严格校验工具名的 Anthropic/OpenAI
//!   兼容端点因插件作用域名中的 `:`/`@` 或超长名拒收整个请求。
//! - 双 cancel:`ToolContext::cancel`(ctrl-c)+ `McpClientInner::cancel`
//!   (manager shutdown)同时监听,tokio::select! 任一触发立即返
//!   `ToolError::Cancelled`。
//! - 单次 tool call 超时由 `McpServerConfig.timeout` 控制,默认 30s。
//! - 错误路径:rmcp 错误 → `ToolError::Execution`;
//!   超时 → `ToolError::Timeout { elapsed_ms }`;
//!   cancel → `ToolError::Cancelled`。
//! - `required_permission` 默认 `Prompt` —— MCP server 不可信,Zhuye
//!   M6 `ApprovalGate` 在 `ToolExecutionQueue` 路径上做每次确认。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rmcp::model::{CallToolRequest, CallToolRequestParams, ClientRequest, ServerResult};
use rmcp::service::PeerRequestOptions;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use zhuye_protocol::{
    EVENT_ID_NONE, Event, EventMsg, McpToolInvokedEvent, PermissionMode, ToolError, ToolOutput,
};
use zhuye_tools::{Tool, ToolContext};

use crate::client::manager::McpClientInner;
use crate::protocol::content::convert_mcp_content_checked;
use crate::protocol_ext::sampling::extract_mcp_app_metadata;

/// MCP 工具全名允许的最大长度。
///
/// 取 OpenAI 兼容网关更严格的 64 字符上限（同时满足 Anthropic 的 128 上限），
/// 防止严格校验工具名的端点在带插件/第三方 server 时以 HTTP 400 拒收整个请求。
pub const MAX_MCP_TOOL_NAME_LEN: usize = 64;

/// server 名规整片段的最大长度（含碰撞后缀）。
///
/// 前缀 `mcp__<server_key>__` 至多 39 字符，工具段仍保留至少 25 字符预算。
const MAX_MCP_SERVER_KEY_LEN: usize = 32;

/// 碰撞后缀长度：`_` + SHA-256 前 4 字节的 8 位小写十六进制。
const HASH_SUFFIX_LEN: usize = 9;

/// 把任意名称规整为工具名合法字符集 `[A-Za-z0-9_-]`。
///
/// 合法 ASCII 字符原样保留，其余字符（`:`、`@`、`.`、空格、非 ASCII 等）逐字符替换为 `_`。
pub fn sanitize_tool_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 取 `parts` 的 SHA-256 前 4 字节并格式化为 8 位小写十六进制。
///
/// 用 NUL 分隔各段，避免 `("ab", "c")` 与 `("a", "bc")` 生成相同散列输入。
fn short_hash_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hasher.update([0u8]);
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut head = [0u8; 4];
    head.copy_from_slice(&digest[..4]);
    format!("{:08x}", u32::from_be_bytes(head))
}

/// 把 MCP server 名（含 `plugin:<plugin_id>:<server>` 等内部作用域键）规整为合法片段。
///
/// 合法且不超长的 server 名原样返回，保持既有 `mcp__mock__echo` 等工具名逐字节不变；
/// 发生字符替换或超长截断时追加 `_` + 原名 SHA-256 前 8 位十六进制，
/// 保证不同 server（如 `a:b` 与 `a@b`）不会落入同一前缀。
pub fn mcp_server_key(server_name: &str) -> String {
    let sanitized = sanitize_tool_segment(server_name);
    if !sanitized.is_empty()
        && sanitized == server_name
        && sanitized.len() <= MAX_MCP_SERVER_KEY_LEN
    {
        return sanitized;
    }
    let keep = MAX_MCP_SERVER_KEY_LEN - HASH_SUFFIX_LEN;
    // 修复原因/依据：规整结果只含 ASCII，按字符截断不会破坏 UTF-8 边界。
    let mut key: String = sanitized.chars().take(keep).collect();
    key.push('_');
    key.push_str(&short_hash_hex(&[server_name]));
    key
}

/// 某 MCP server 工具全名的统一前缀 `mcp__<server_key>__`。
///
/// 注册刷新与反注册清理共用该函数，保证前缀对同一 server 的所有
/// [`mcp_tool_full_name`] 结果一致（server 名的碰撞后缀只取决于 server 名本身）。
pub fn mcp_tool_prefix(server_name: &str) -> String {
    format!("mcp__{}__", mcp_server_key(server_name))
}

/// 构造 wire-visible 合法（`^[A-Za-z0-9_-]{1,64}$`）的 MCP 工具全名。
///
/// 合法且不超长的 `mcp__<server>__<tool>` 原样返回；否则对工具段做字符规整并按剩余预算截断，
/// 追加 `_` + `(server_name, tool_name)` SHA-256 前 8 位十六进制，保证确定性且避免
/// 清洗碰撞（如 `a:b` 与 `a@b`）。原始工具名仍由 [`McpToolDescriptor::original_name`]
/// 保存用于实际 `tools/call`。
pub fn mcp_tool_full_name(server_name: &str, tool_name: &str) -> String {
    let prefix = mcp_tool_prefix(server_name);
    let remaining = MAX_MCP_TOOL_NAME_LEN.saturating_sub(prefix.len());
    let sanitized = sanitize_tool_segment(tool_name);
    if !sanitized.is_empty() && sanitized == tool_name && sanitized.len() <= remaining {
        return format!("{prefix}{sanitized}");
    }
    // 修复原因/依据：不同工具名清洗/截断后可能落入同一可读片段（如 `a:b` 与 `a@b`），
    // 仅靠字符替换会令两个工具在注册表中互相覆盖；带散列后缀可确定性地区分。
    let keep = remaining.saturating_sub(HASH_SUFFIX_LEN);
    let mut segment: String = sanitized.chars().take(keep).collect();
    segment.push('_');
    segment.push_str(&short_hash_hex(&[server_name, tool_name]));
    format!("{prefix}{segment}")
}

/// MCP server 暴露的单个 tool 描述符,由 `list_all_tools` 缓存。
#[derive(Debug, Clone)]
pub struct McpToolDescriptor {
    /// Zhuye 命名空间全名,例如 `mcp__filesystem__read_file`。
    pub full_name: String,
    /// MCP 原始名(去掉前缀),用于 `CallToolRequestParams::new`。
    pub original_name: String,
    /// LLM 可见的 description。
    pub description: String,
    /// MCP `inputSchema` (JSON Schema 2020-12),透传到 `Tool::parameters_schema`。
    pub input_schema: serde_json::Value,
    /// 从 `ToolAnnotations.read_only_hint` 推导的并发安全标记。
    pub is_concurrency_safe: bool,
}

/// 从 rmcp `Tool` 构造 `McpToolDescriptor`。
///
/// 放在 tool 模块供 manager 与 transport 共用:工具列表刷新
/// (`notifications/tools/list_changed`)需要用**同一套**命名规则重建描述符,
/// 否则刷新后的工具名与注册表里的对不上。
pub(crate) fn tool_descriptor_from_rmcp(
    server_name: &str,
    tool: &rmcp::model::Tool,
) -> McpToolDescriptor {
    let tool_name: &str = &tool.name;
    let full_name = mcp_tool_full_name(server_name, tool_name);
    let is_concurrency_safe = tool
        .annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false);
    // MCP inputSchema 是 JSON Schema 2020-12,Zhuye 直接吃。
    // `tool.input_schema: Arc<JsonObject>`,JsonObject = serde_json::Map<String, Value>。
    // `*tool.input_schema` deref Arc → Map,`.clone()` 走 `Map` 的 Clone impl。
    let input_schema = serde_json::Value::Object((*tool.input_schema).clone());
    McpToolDescriptor {
        full_name,
        original_name: tool_name.to_string(),
        description: tool
            .description
            .as_deref()
            .unwrap_or("(no description)")
            .to_string(),
        input_schema,
        is_concurrency_safe,
    }
}

/// `Tool` trait 适配器。
pub struct McpToolAdapter {
    pub full_name: String,
    pub original_name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub server_name: String,
    pub required_permission: PermissionMode,
    pub is_concurrency_safe: bool,
    /// 真实 server 启动时由 `from_descriptor` 填 `Some`;测试用 `None`,
    /// execute 路径会立即返 `ToolError::Execution`("client not initialized")。
    pub client: Option<Arc<McpClientInner>>,
    pub timeout: Duration,
    /// 可选事件通道:调用完成后 emit `EventMsg::McpToolInvoked`(供 TUI /
    /// JSONL 消费者配对 `call_id` 渲染调用链)。`None` 时静默。
    pub event_tx: Option<mpsc::Sender<Event>>,
}

impl McpToolAdapter {
    /// 由 `McpToolDescriptor` + `McpClientInner` 构造 adapter。
    /// `event_tx` 为 `Some` 时,`execute` 完成后 emit `McpToolInvoked`。
    pub fn from_descriptor(
        inner: Arc<McpClientInner>,
        desc: &McpToolDescriptor,
        server_name: &str,
        timeout: Duration,
        event_tx: Option<mpsc::Sender<Event>>,
    ) -> Self {
        Self {
            full_name: desc.full_name.clone(),
            original_name: desc.original_name.clone(),
            description: desc.description.clone(),
            input_schema: desc.input_schema.clone(),
            server_name: server_name.to_string(),
            // MCP tool 默认 `Prompt` —— server 提供方不可信,Zhuye
            // 通过 `ApprovalGate` (M6) 让用户确认每次调用。
            required_permission: PermissionMode::Prompt,
            is_concurrency_safe: desc.is_concurrency_safe,
            client: Some(inner),
            timeout,
            event_tx,
        }
    }

    /// 仅用 descriptor 构造(不接 `client`),供测试 / 调试场景使用;
    /// 实际注册到 `ToolRegistry` 的实例必须用 `from_descriptor`。
    #[cfg(test)]
    pub fn for_tests(desc: &McpToolDescriptor, server_name: &str, timeout: Duration) -> Self {
        Self {
            full_name: desc.full_name.clone(),
            original_name: desc.original_name.clone(),
            description: desc.description.clone(),
            input_schema: desc.input_schema.clone(),
            server_name: server_name.to_string(),
            required_permission: PermissionMode::Prompt,
            is_concurrency_safe: desc.is_concurrency_safe,
            client: None,
            timeout,
            event_tx: None,
        }
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters_schema(&self) -> serde_json::Value {
        self.input_schema.clone()
    }
    fn is_concurrency_safe(&self) -> bool {
        self.is_concurrency_safe
    }
    fn required_permission(&self) -> PermissionMode {
        self.required_permission
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        // 参数校验先于 client 检查 —— 错误信息更直观。
        let args_map = match args {
            serde_json::Value::Object(m) => m,
            serde_json::Value::Null => serde_json::Map::new(),
            other => {
                return Err(ToolError::InvalidArgs {
                    message: format!(
                        "mcp tool arguments must be a JSON object, got {}",
                        type_name_of(&other)
                    ),
                });
            }
        };
        let client = self.client.as_ref().ok_or_else(|| {
            ToolError::Execution("mcp tool adapter has no client (test-only?)".to_string())
        })?;
        let started = Instant::now();
        let timeout = self.timeout;
        let cancel_token = ctx.cancel.clone();
        let inner_cancel = client.cancel.clone();

        // 注入进度监听：当 ToolContext 携带 progress sink 时，通过 `send_cancellable_request`
        // 获取 rmcp 实际下发给服务端的 `progress_token`，并在调用期间实时路由 `notifications/progress`。
        let params =
            CallToolRequestParams::new(self.original_name.clone()).with_arguments(args_map);
        let result = if let Some(sink) = ctx.progress.clone() {
            let handle = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(ToolError::Cancelled),
                _ = inner_cancel.cancelled() => return Err(ToolError::Cancelled),
                h = client.peer.send_cancellable_request(
                    ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                    PeerRequestOptions::with_timeout(timeout),
                ) => h.map_err(|e| {
                    ToolError::Execution(format!("mcp call_tool({}): {e}", self.original_name))
                })?,
            };
            let token_str = handle.progress_token.0.to_string();
            let _progress_guard =
                client
                    .runtime_state
                    .register_progress(&self.server_name, &token_str, sink);
            let server_res = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(ToolError::Cancelled),
                _ = inner_cancel.cancelled() => return Err(ToolError::Cancelled),
                r = handle.await_response() => r,
            };
            // 修复原因/依据：rmcp 的 notification 处理通过 `spawn_service_task` 异步派发，
            // 极快返回的工具响应后让出一次调度以保证在 guard 清理前投递已入队的 progress 帧。
            tokio::task::yield_now().await;
            match server_res {
                Ok(ServerResult::CallToolResult(res)) => res,
                Ok(other) => {
                    return Err(ToolError::Execution(format!(
                        "mcp call_tool({}) returned unexpected response variant: {other:?}",
                        self.original_name
                    )));
                }
                Err(rmcp::ServiceError::Timeout { .. }) => {
                    return Err(ToolError::Timeout {
                        elapsed_ms: timeout.as_millis() as u64,
                    });
                }
                Err(rmcp::ServiceError::Cancelled { .. }) => {
                    return Err(ToolError::Cancelled);
                }
                Err(e) => {
                    return Err(ToolError::Execution(format!(
                        "mcp call_tool({}): {e}",
                        self.original_name
                    )));
                }
            }
        } else {
            // 双 cancel:外部 ctrl-c + manager shutdown 触发任一就返 Cancelled。
            // `biased` 保证先检查 cancel(低开销),再调实际 MCP call。
            let call_fut =
                async { tokio::time::timeout(timeout, client.peer.call_tool(params)).await };
            let r = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    return Err(ToolError::Cancelled);
                }
                _ = inner_cancel.cancelled() => {
                    return Err(ToolError::Cancelled);
                }
                r = call_fut => r,
            };
            let r = r.map_err(|_| ToolError::Timeout {
                elapsed_ms: timeout.as_millis() as u64,
            })?;
            r.map_err(|e| {
                ToolError::Execution(format!("mcp call_tool({}): {e}", self.original_name))
            })?
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let (mut content, invalid_content) = convert_mcp_content_checked(&result.content);
        // 当服务端仅返回 `structuredContent` 而省略文本 `content` 时，补充序列化文本以便模型消费。
        if content.is_empty()
            && let Some(structured) = &result.structured_content
        {
            let rendered =
                serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
            content.push(zhuye_protocol::ContentBlock::text(rendered));
        }
        let app_meta = extract_mcp_app_metadata(result.meta.as_ref(), &result.content);
        let is_error = result.is_error.unwrap_or(false) || invalid_content;
        // 调用完成(无论成功/业务错误)→ emit `McpToolInvoked`,
        // `call_id` 与 `ToolCallEnd.call_id` 一致,供前端配对渲染调用链。
        // 通道关闭(下游已退出)或满且超时/取消时不得无限阻塞。
        if let Some(tx) = &self.event_tx {
            let ev = Event::new(
                EVENT_ID_NONE,
                EventMsg::McpToolInvoked(McpToolInvokedEvent {
                    server: self.server_name.clone(),
                    tool: self.original_name.clone(),
                    call_id: ctx.call_id.clone(),
                }),
            );
            emit_invoked_event(tx, ev, &cancel_token, &inner_cancel).await?;
        }
        let mut metadata_map = serde_json::Map::new();
        metadata_map.insert("server".into(), serde_json::json!(self.server_name));
        metadata_map.insert(
            "original_name".into(),
            serde_json::json!(self.original_name),
        );
        metadata_map.insert("mcp_is_error".into(), serde_json::json!(is_error));
        metadata_map.insert("elapsed_ms".into(), serde_json::json!(elapsed_ms));
        if let Some(structured) = result.structured_content {
            metadata_map.insert("structured_content".into(), structured);
        }
        if let Some(app) = app_meta
            && let Ok(val) = serde_json::to_value(app)
        {
            metadata_map.insert("mcp_app".into(), val);
        }
        let metadata = serde_json::Value::Object(metadata_map);
        Ok(ToolOutput {
            content,
            is_error,
            metadata,
            elapsed_ms,
        })
    }
}

/// 异步投递 `McpToolInvoked` 事件,防下游通道满时 `send().await` 永久挂起。
/// 修复原因/依据:原实现直接 `tx.send(ev).await`,若消费端卡住/缓冲区满且此时触发取消或
/// 关闭,工具本身已完成却永远无法返回;改为先 `try_send`,满时叠加 cancel 与短超时保护。
async fn emit_invoked_event(
    tx: &mpsc::Sender<Event>,
    ev: Event,
    cancel_token: &tokio_util::sync::CancellationToken,
    inner_cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), ToolError> {
    match tx.try_send(ev) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
        Err(mpsc::error::TrySendError::Full(ev)) => {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => Err(ToolError::Cancelled),
                _ = inner_cancel.cancelled() => Err(ToolError::Cancelled),
                res = tokio::time::timeout(Duration::from_millis(200), tx.send(ev)) => {
                    if res.is_err() {
                        tracing::warn!("mcp event_tx 队列已满且 200ms 内未消费,丢弃本次 McpToolInvoked 事件以免阻塞工具返回");
                    }
                    Ok(())
                }
            }
        }
    }
}

fn type_name_of(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_tools::Tool;

    fn make_descriptor(readonly: bool) -> McpToolDescriptor {
        McpToolDescriptor {
            full_name: "mcp__mock__echo".to_string(),
            original_name: "echo".to_string(),
            description: "echo text".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            }),
            is_concurrency_safe: readonly,
        }
    }

    // 真正的 execute() 测试需要 rmcp server,留 Step 10 集成测试。
    // 这里只验证 metadata / schema / name 等非网络字段。

    #[test]
    fn from_descriptor_copies_full_name() {
        let desc = make_descriptor(true);
        let adapter = McpToolAdapter::for_tests(&desc, "mock", Duration::from_secs(30));
        assert_eq!(adapter.name(), "mcp__mock__echo");
        assert_eq!(adapter.description(), "echo text");
        assert!(adapter.is_concurrency_safe());
        assert_eq!(
            adapter.parameters_schema()["properties"]["text"]["type"],
            "string"
        );
    }

    #[test]
    fn default_required_permission_is_prompt() {
        let desc = make_descriptor(false);
        let adapter = McpToolAdapter::for_tests(&desc, "mock", Duration::from_secs(30));
        assert_eq!(adapter.required_permission(), PermissionMode::Prompt);
    }

    #[test]
    fn readonly_hint_propagates_to_concurrency_safe() {
        let desc_ro = make_descriptor(true);
        let adapter_ro = McpToolAdapter::for_tests(&desc_ro, "mock", Duration::from_secs(30));
        assert!(adapter_ro.is_concurrency_safe());

        let desc_rw = make_descriptor(false);
        let adapter_rw = McpToolAdapter::for_tests(&desc_rw, "mock", Duration::from_secs(30));
        assert!(!adapter_rw.is_concurrency_safe());
    }

    #[test]
    fn full_name_uses_double_underscore_separator() {
        let desc = McpToolDescriptor {
            full_name: "mcp__filesystem__read_file".to_string(),
            original_name: "read_file".to_string(),
            description: "r".to_string(),
            input_schema: serde_json::json!({}),
            is_concurrency_safe: false,
        };
        assert!(desc.full_name.starts_with("mcp__"));
        assert!(desc.full_name.contains("__filesystem__"));
        assert!(desc.full_name.ends_with("__read_file"));
    }

    #[tokio::test]
    async fn execute_without_client_returns_execution_error() {
        let desc = make_descriptor(false);
        let adapter = McpToolAdapter::for_tests(&desc, "mock", Duration::from_secs(30));
        let ctx = ToolContext::default();
        let err = adapter
            .execute(ctx, serde_json::json!({"text": "hi"}))
            .await
            .unwrap_err();
        match err {
            ToolError::Execution(msg) => assert!(msg.contains("no client")),
            other => panic!("expected Execution, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn execute_rejects_non_object_arguments() {
        let desc = make_descriptor(false);
        let adapter = McpToolAdapter::for_tests(&desc, "mock", Duration::from_secs(30));
        let ctx = ToolContext::default();
        let err = adapter
            .execute(ctx, serde_json::json!("not an object"))
            .await
            .unwrap_err();
        match err {
            ToolError::InvalidArgs { message } => {
                assert!(message.contains("JSON object"));
            }
            other => panic!("expected InvalidArgs, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn emit_invoked_event_does_not_hang_on_full_channel() {
        let (tx, _rx) = mpsc::channel(1);
        let cancel = tokio_util::sync::CancellationToken::new();
        let inner = tokio_util::sync::CancellationToken::new();
        let ev = Event::new(
            EVENT_ID_NONE,
            EventMsg::McpToolInvoked(McpToolInvokedEvent {
                server: "s".into(),
                tool: "t".into(),
                call_id: "c1".into(),
            }),
        );
        tx.try_send(ev.clone()).unwrap();
        // 未 cancel 时在有界超时后丢弃事件并正常返回 Ok(())
        let res = emit_invoked_event(&tx, ev.clone(), &cancel, &inner).await;
        assert!(res.is_ok(), "full channel timeout must not hang: {res:?}");

        // 触发 cancel 时立即返回 ToolError::Cancelled
        cancel.cancel();
        let err = emit_invoked_event(&tx, ev, &cancel, &inner)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Cancelled), "got: {err:?}");
    }

    fn assert_wire_valid(name: &str) {
        assert!(!name.is_empty(), "工具名不得为空");
        assert!(
            name.len() <= MAX_MCP_TOOL_NAME_LEN,
            "工具名超长({}): {name}",
            name.len()
        );
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
            "工具名含非法字符: {name}"
        );
    }

    #[test]
    fn safe_short_names_stay_unchanged() {
        assert_eq!(mcp_tool_full_name("mock", "echo"), "mcp__mock__echo");
        assert_eq!(
            mcp_tool_full_name("filesystem", "read_file"),
            "mcp__filesystem__read_file"
        );
        assert_eq!(mcp_server_key("filesystem"), "filesystem");
        assert_eq!(mcp_tool_prefix("filesystem"), "mcp__filesystem__");
    }

    #[test]
    fn plugin_scoped_server_tools_are_sanitized_and_share_prefix() {
        let server = "plugin:remote-connect@inline:remote-connect";
        let prefix = mcp_tool_prefix(server);
        assert_wire_valid(&prefix);
        assert!(prefix.starts_with("mcp__") && prefix.ends_with("__"));

        let tools = [
            "remote_list_ssh_hosts",
            "tailscale_probe_peer",
            "tailscale_status",
        ];
        let mut names = Vec::new();
        for tool in tools {
            let full = mcp_tool_full_name(server, tool);
            assert_wire_valid(&full);
            assert!(full.starts_with(&prefix), "{full} 应以 {prefix} 为前缀");
            assert!(full.ends_with(tool));
            assert_eq!(full, mcp_tool_full_name(server, tool), "命名必须确定性");
            names.push(full);
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tools.len(), "不同工具不得碰撞");
    }

    #[test]
    fn invalid_chars_are_sanitized_without_collisions() {
        assert_eq!(sanitize_tool_segment("a:b@c.d e/f中"), "a_b_c_d_e_f_");
        assert_eq!(
            mcp_tool_full_name("srv", "a_b"),
            "mcp__srv__a_b",
            "本就合法的工具名保持原样"
        );
        let colon = mcp_tool_full_name("srv", "a:b");
        let at = mcp_tool_full_name("srv", "a@b");
        assert_wire_valid(&colon);
        assert_wire_valid(&at);
        assert_ne!(colon, at, "清洗后同形的原工具名必须靠散列后缀区分");
        assert_ne!(colon, "mcp__srv__a_b");
        assert_eq!(colon, mcp_tool_full_name("srv", "a:b"));
    }

    #[test]
    fn overlong_names_are_truncated_and_distinct() {
        let server = "s".repeat(90);
        let prefix = mcp_tool_prefix(&server);
        assert_wire_valid(&prefix);
        let other_server = format!("{}different", "s".repeat(40));
        assert_ne!(
            mcp_server_key(&server),
            mcp_server_key(&other_server),
            "超长 server 截断后必须靠散列区分"
        );

        let long_a = format!("{}a", "x".repeat(200));
        let long_b = format!("{}b", "x".repeat(200));
        let name_a = mcp_tool_full_name("mock", &long_a);
        let name_b = mcp_tool_full_name("mock", &long_b);
        assert_wire_valid(&name_a);
        assert_wire_valid(&name_b);
        assert!(name_a.starts_with("mcp__mock__"));
        assert_ne!(name_a, name_b, "超长工具名截断后不得碰撞");
        assert_eq!(name_a, mcp_tool_full_name("mock", &long_a));

        let full_with_long_server = mcp_tool_full_name(&server, "echo");
        assert_wire_valid(&full_with_long_server);
        assert!(full_with_long_server.starts_with(&prefix));
    }

    #[test]
    fn plugin_scoped_exact_names_match_fixtures() {
        let server = "plugin:remote-connect@inline:remote-connect";
        assert_eq!(
            mcp_tool_full_name(server, "remote_list_ssh_hosts"),
            "mcp__plugin_remote-connect_i_9d273c97__remote_list_ssh_hosts"
        );
        assert_eq!(
            mcp_tool_full_name(server, "tailscale_probe_peer"),
            "mcp__plugin_remote-connect_i_9d273c97__tailscale_probe_peer"
        );
        assert_eq!(
            mcp_tool_full_name(server, "tailscale_status"),
            "mcp__plugin_remote-connect_i_9d273c97__tailscale_status"
        );
        let mock = "plugin:mock-binary-plugin@inline:mock";
        assert_eq!(
            mcp_tool_full_name(mock, "mock_echo"),
            "mcp__plugin_mock-binary-plug_78ced4e3__mock_echo"
        );
        assert_eq!(
            mcp_tool_full_name(mock, "mock_write_note"),
            "mcp__plugin_mock-binary-plug_78ced4e3__mock_write_note"
        );
    }

    #[test]
    fn tool_descriptor_sanitizes_full_name_and_keeps_original_name() {
        let server = "plugin:remote-connect@inline:remote-connect";
        let tool = rmcp::model::Tool::new(
            "remote_list_ssh_hosts",
            "list hosts",
            serde_json::Map::new(),
        );
        let desc = tool_descriptor_from_rmcp(server, &tool);
        assert_eq!(desc.original_name, "remote_list_ssh_hosts");
        assert_eq!(
            desc.full_name,
            mcp_tool_full_name(server, "remote_list_ssh_hosts")
        );
        assert_wire_valid(&desc.full_name);
        assert!(
            !desc.full_name.contains(':') && !desc.full_name.contains('@'),
            "全名不得泄漏 plugin 作用域非法字符: {}",
            desc.full_name
        );
    }
}
