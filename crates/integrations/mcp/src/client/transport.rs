//! MCP transport 构造:stdio、streamable-http 与 legacy SSE。
//!
//! ## 安全约束
//!
//! - stdio 子进程用 `env_clear()` 清空父进程 env,避免把
//!   `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` 等敏感凭据泄露到
//!   第三方 MCP server 子进程。然后只注入:
//!   - `HOME`(很多 MCP server 找配置文件需要)
//!   - `PATH`(找子命令需要)
//!   - 用户在 `[mcp_servers.x].env` 显式声明的变量
//! - `kill_on_drop(true)`:Zhuye 主进程 panic 时,子进程一起退出,
//!   避免 zombie。

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;

#[allow(deprecated)]
use rmcp::ClientHandler;
#[allow(deprecated)]
use rmcp::model::{
    CreateMessageRequestParams, CreateMessageResult, ElicitRequestParams, ElicitResult,
    ElicitationAction, ElicitationSchema, ErrorData as RmcpError, Implementation, ListRootsResult,
    ProgressNotificationParam, ResourceUpdatedNotificationParam, Root, SamplingContent,
    SamplingMessage, SamplingMessageContentBlock,
};
#[allow(deprecated)]
use rmcp::transport::{
    TokioChildProcess,
    streamable_http_client::{StreamableHttpClientTransport, StreamableHttpClientTransportConfig},
};

use rmcp::service::{RequestContext, RoleClient};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use zhuye_protocol::{
    McpElicitationEvent, McpElicitationField, McpElicitationFieldKind, McpElicitationKind,
    McpElicitationResponse,
};

use crate::McpError;
use crate::client::manager::McpLifecycleEvent;
use crate::client::tool::{McpToolDescriptor, tool_descriptor_from_rmcp};
use crate::config::McpTransport;
use crate::protocol_ext::sampling::{McpClientRuntimeState, SamplingMessageInput, SamplingRequest};

/// 把 rmcp 的 server→client 请求桥到宿主事件通道。
struct HostClientHandler {
    server_name: String,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    /// 各 server 当前生效的工具快照(与 manager 共享):`(版本号, 描述符)`。
    /// 运行期刷新时据此算出「哪些工具消失了」。
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    /// 与管理器共享的扩展运行期状态（roots / 受控 sampling / progress sink）。
    runtime_state: Arc<McpClientRuntimeState>,
}

#[allow(deprecated)] // 修复原因/依据：rmcp 3.10.0 依 SEP-2577 对 roots/sampling 标 deprecated，本框架保持完整 MCP 规范兼容。
impl ClientHandler for HostClientHandler {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        #[allow(deprecated)]
        // 修复原因/依据：仅当调用方显式为当前 server 配置了 SamplingPolicy 时才在握手阶段
        // 对外声明 sampling 能力，未配置时维持 fail-closed。
        let capabilities = if self
            .runtime_state
            .sampling_policy()
            .is_some_and(|policy| policy.is_server_allowed(&self.server_name))
        {
            rmcp::model::ClientCapabilities::builder()
                .enable_elicitation()
                .enable_roots()
                .enable_roots_list_changed()
                .enable_sampling()
                .build()
        } else {
            rmcp::model::ClientCapabilities::builder()
                .enable_elicitation()
                .enable_roots()
                .enable_roots_list_changed()
                .build()
        };
        rmcp::model::ClientConfig::new(
            capabilities,
            Implementation::new("zhuye", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, RmcpError> {
        let roots = self
            .runtime_state
            .roots_snapshot()
            .into_iter()
            .map(|r| {
                let mut root = Root::new(r.uri);
                if let Some(name) = r.name {
                    root = root.with_name(name);
                }
                root
            })
            .collect();
        Ok(ListRootsResult::new(roots))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, RmcpError> {
        let (message, kind, require_content) = match request {
            ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } => (message, elicitation_form(&requested_schema), true),
            ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
                (message, McpElicitationKind::Link { url }, false)
            }
            // 未识别的服务端形态(协议后续新增):不猜语义,按 decline 让
            // 调用它的 tools/call 继续收尾。
            _ => return Ok(ElicitResult::new(ElicitationAction::Decline)),
        };
        self.ask(message, kind, require_content).await
    }

    /// 服务端通知工具清单变化 → 重新拉取并把新清单交给宿主。
    ///
    /// rmcp 在收到通知时会失效自己的工具缓存,这里再 `list_all_tools()`
    /// 即拿到服务端最新清单。变化以 `McpLifecycleEvent::ToolsChanged`
    /// 上报(新清单 + 消失的工具全名),由调用方更新工具注册表。
    async fn on_tool_list_changed(&self, context: rmcp::service::NotificationContext<RoleClient>) {
        let peer = context.peer.clone();
        let listed = peer.list_all_tools().await;
        let tools = match listed {
            Ok(tools) => tools,
            Err(error) => {
                tracing::warn!(
                    server = %self.server_name,
                    %error,
                    "工具列表刷新失败,保留当前注册"
                );
                return;
            }
        };
        let descriptors: Vec<McpToolDescriptor> = tools
            .iter()
            .map(|tool| tool_descriptor_from_rmcp(&self.server_name, tool))
            .collect();
        // 写快照:版本号单调递增,让 manager 能识别「刷新早于启动收尾」的
        // 竞态(收尾时按版本取最新清单)。
        {
            let mut snapshots = self.tool_snapshots.write().await;
            let entry = snapshots
                .entry(self.server_name.clone())
                .or_insert((0, Vec::new()));
            entry.0 += 1;
            entry.1 = descriptors.clone();
        }
        let _ = self
            .lifecycle_tx
            .send(McpLifecycleEvent::ToolsChanged {
                server: self.server_name.clone(),
                tools: descriptors,
            })
            .await;
    }

    /// 服务端通知资源清单变化 (`notifications/resources/list_changed`) → 转发生命周期事件。
    async fn on_resource_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<RoleClient>,
    ) {
        let _ = self
            .lifecycle_tx
            .send(McpLifecycleEvent::ResourcesChanged {
                server: self.server_name.clone(),
            })
            .await;
    }

    /// 服务端推送订阅资源更新 (`notifications/resources/updated`) → 转发生命周期事件。
    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: rmcp::service::NotificationContext<RoleClient>,
    ) {
        let _ = self
            .lifecycle_tx
            .send(McpLifecycleEvent::ResourceUpdated {
                server: self.server_name.clone(),
                uri: params.uri,
            })
            .await;
    }

    /// 服务端推送 `notifications/progress` → 按 `progressToken` 路由至对应工具的 `ProgressSink`。
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: rmcp::service::NotificationContext<RoleClient>,
    ) {
        let token = params.progress_token.0.to_string();
        let line = match (params.total, params.message.as_deref()) {
            (Some(total), Some(msg)) => format!("[progress {}/{total}] {msg}\n", params.progress),
            (Some(total), None) => format!("[progress {}/{total}]\n", params.progress),
            (None, Some(msg)) => format!("[progress {}] {msg}\n", params.progress),
            (None, None) => format!("[progress {}]\n", params.progress),
        };
        self.runtime_state
            .dispatch_progress(&self.server_name, &token, &line);
    }

    async fn create_message(
        &self,
        params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, RmcpError> {
        let Some(policy) = self.runtime_state.sampling_policy() else {
            // 修复原因/依据：未注入 SamplingPolicy 时严格 fail-closed 拒绝服务端 sampling 请求。
            return Err(RmcpError::method_not_found::<
                rmcp::model::CreateMessageRequestMethod,
            >());
        };
        let messages = params
            .messages
            .iter()
            .map(sampling_message_to_input)
            .collect::<Vec<_>>();
        let model_preferences = params
            .model_preferences
            .as_ref()
            .and_then(|prefs| serde_json::to_value(prefs).ok());
        let req = SamplingRequest {
            server: self.server_name.clone(),
            messages,
            system_prompt: params.system_prompt,
            max_tokens: params.max_tokens,
            temperature: params.temperature,
            stop_sequences: params.stop_sequences.unwrap_or_default(),
            model_preferences,
        };
        let resp = policy.execute(req).await?;
        let mut res =
            CreateMessageResult::new(SamplingMessage::assistant_text(resp.content), resp.model);
        if let Some(reason) = resp.stop_reason {
            res = res.with_stop_reason(reason);
        }
        Ok(res)
    }
}

impl HostClientHandler {
    /// 发一条 `EventMsg::McpElicitation` 并等宿主回执。
    ///
    /// waiter 登记与 TTL 兜底在 `exec` 的桥接任务里做(它同时握着协议
    /// 事件通道与会话级等待表);这里只管「发出去 / 拿到裁决」。
    async fn ask(
        &self,
        message: String,
        kind: McpElicitationKind,
        require_content: bool,
    ) -> Result<ElicitResult, RmcpError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel::<McpElicitationResponse>();
        let event = McpElicitationEvent {
            request_id: request_id.clone(),
            server: self.server_name.clone(),
            message,
            kind,
        };
        if self
            .lifecycle_tx
            .send(McpLifecycleEvent::Elicitation { event, respond: tx })
            .await
            .is_err()
        {
            // 桥接任务已退出(会话收尾):按 fail-closed 拒绝,不等回执。
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        }
        let response = tokio::time::timeout(std::time::Duration::from_secs(300), rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| McpElicitationResponse {
                id: request_id.clone(),
                action: "cancel".into(),
                content: None,
            });
        match response.action.as_str() {
            "accept" => Ok(match response.content {
                Some(content) => ElicitResult::new(ElicitationAction::Accept).with_content(content),
                // form 形态必须有承载输入的对象的;宿主漏给时补空对象,
                // 让服务端按 schema 报错而不是收到结构异常的响应。
                None if require_content => {
                    ElicitResult::new(ElicitationAction::Accept).with_content(serde_json::json!({}))
                }
                None => ElicitResult::new(ElicitationAction::Accept),
            }),
            "decline" => Ok(ElicitResult::new(ElicitationAction::Decline)),
            // 其它值(含 TTL / 通道断开的内部 cancel)统一按协议 cancel 上送。
            _ => Ok(ElicitResult::new(ElicitationAction::Cancel)),
        }
    }
}

/// 服务端 elicitation schema(扁平对象 + 原始类型属性)→ 宿主表单字段。
fn elicitation_form(schema: &ElicitationSchema) -> McpElicitationKind {
    let required = schema.required.clone().unwrap_or_default();
    // `property_order` 保留服务端声明顺序;由 BTreeMap 构造时为空,退回键序。
    let names: Vec<String> = match &schema.property_order {
        Some(order) if !order.is_empty() => order.clone(),
        _ => schema.properties.keys().cloned().collect(),
    };
    let fields = names
        .iter()
        .filter_map(|name| {
            let property = schema.properties.get(name)?;
            let shape = serde_json::to_value(property).unwrap_or(serde_json::Value::Null);
            let lowered = name.to_ascii_lowercase();
            let secret = ["password", "secret", "token"]
                .iter()
                .any(|needle| lowered.contains(needle));
            Some(McpElicitationField {
                name: name.clone(),
                title: string_field(&shape, "title"),
                description: string_field(&shape, "description"),
                required: required.iter().any(|r| r == name),
                kind: field_kind(&shape, secret),
            })
        })
        .collect();
    McpElicitationKind::Form { fields }
}

/// 单个属性的 schema → 字段类型。先认候选项形态(`enum` / `anyOf` const),
/// 再按 `type` 落到文本 / 数值 / 布尔。
fn field_kind(shape: &serde_json::Value, secret: bool) -> McpElicitationFieldKind {
    if let Some(options) = enum_options(shape.get("enum")) {
        return McpElicitationFieldKind::Enum {
            options,
            multi: false,
        };
    }
    if let Some(options) = const_options(shape.get("anyOf")) {
        return McpElicitationFieldKind::Enum {
            options,
            multi: true,
        };
    }
    match shape.get("type").and_then(serde_json::Value::as_str) {
        Some("number") => McpElicitationFieldKind::Number { integer: false },
        Some("integer") => McpElicitationFieldKind::Number { integer: true },
        Some("boolean") => McpElicitationFieldKind::Boolean,
        _ => McpElicitationFieldKind::Text { secret },
    }
}

fn string_field(shape: &serde_json::Value, key: &str) -> Option<String> {
    shape
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn enum_options(values: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let items = values?.as_array()?;
    let options: Vec<String> = items
        .iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect();
    (!options.is_empty()).then_some(options)
}

/// 多选形态:`{"anyOf": [{"const": "a", "title": "..."}, ...]}`。
fn const_options(items: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let items = items?.as_array()?;
    let options: Vec<String> = items
        .iter()
        .filter_map(|item| {
            item.get("const")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    (!options.is_empty()).then_some(options)
}

/// 已构造好的 transport 与一个 `RunningService<RoleClient, ()>`
/// —— 本 crate 不暴露 rmcp 类型穿透到 caller;`manager.rs` 直接消费。
pub struct McpTransportHandle {
    /// `Peer<RoleClient>`,由 manager 与 tool adapter 共享。
    pub peer: Arc<rmcp::service::Peer<rmcp::RoleClient>>,
    /// shutdown 时打断 in-flight call。`()` handler 没实现 ping/anything,
    /// 我们用 `CancellationToken` 走双 cancel(manager shutdown + ctx.cancel)。
    pub cancel: tokio_util::sync::CancellationToken,
}

/// 根据 transport 类型分发构造（带默认空运行期扩展状态，保持旧签名兼容）。
#[allow(clippy::too_many_arguments)]
pub async fn build(
    server_name: &str,
    transport: McpTransport,
    command: Option<&str>,
    args: &[String],
    env: &HashMap<String, String>,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
) -> Result<McpTransportHandle, McpError> {
    build_with_runtime(
        server_name,
        transport,
        command,
        args,
        env,
        url,
        headers,
        lifecycle_tx,
        tool_snapshots,
        oauth,
        Arc::new(McpClientRuntimeState::default()),
    )
    .await
}

/// 根据 transport 类型分发构造，并绑定管理器共享的 [`McpClientRuntimeState`]。
#[allow(clippy::too_many_arguments)]
pub async fn build_with_runtime(
    server_name: &str,
    transport: McpTransport,
    command: Option<&str>,
    args: &[String],
    env: &HashMap<String, String>,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
    runtime_state: Arc<McpClientRuntimeState>,
) -> Result<McpTransportHandle, McpError> {
    match transport {
        McpTransport::Stdio => {
            build_stdio_with_runtime(
                server_name,
                command,
                args,
                env,
                lifecycle_tx,
                tool_snapshots,
                runtime_state,
            )
            .await
        }
        McpTransport::Http => {
            build_http_with_runtime(
                server_name,
                url,
                headers,
                lifecycle_tx,
                tool_snapshots,
                oauth,
                runtime_state,
            )
            .await
        }
        McpTransport::Sse => {
            build_sse_with_runtime(
                server_name,
                url,
                headers,
                lifecycle_tx,
                tool_snapshots,
                oauth,
                runtime_state,
            )
            .await
        }
    }
}

/// 构造 stdio transport（保持旧 6 参签名，使用默认运行期状态）。
#[allow(clippy::too_many_arguments)]
pub async fn build_stdio(
    server_name: &str,
    command: Option<&str>,
    args: &[String],
    env: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
) -> Result<McpTransportHandle, McpError> {
    build_stdio_with_runtime(
        server_name,
        command,
        args,
        env,
        lifecycle_tx,
        tool_snapshots,
        Arc::new(McpClientRuntimeState::default()),
    )
    .await
}

/// 构造 stdio transport（带共享 [`McpClientRuntimeState`]）。
///
/// 完整流程:
/// 1. 构造 `tokio::process::Command`,设 `stdin/stdout=Stdio::piped()`,
///    `stderr=Stdio::inherit()`(让 MCP server 自己的 banner 可见);
/// 2. `env_clear()` 后注入 `HOME`/`PATH` + 用户 env;
/// 3. spawn 出 `tokio::process::Child`;
/// 4. 用 `TokioChildProcess` 包装 `(read, write)`;
/// 5. `().serve(transport)` 跑 initialize 握手。
#[allow(clippy::too_many_arguments)]
pub async fn build_stdio_with_runtime(
    server_name: &str,
    command: Option<&str>,
    args: &[String],
    env: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    runtime_state: Arc<McpClientRuntimeState>,
) -> Result<McpTransportHandle, McpError> {
    let cmd_str =
        command.ok_or_else(|| McpError::ConfigInvalid("stdio requires `command`".to_string()))?;
    // 展开 command 与 args 里的环境变量($VAR / ${VAR})。
    // 用户常在 config 写 `args = ["$HOME"]` 指代家目录;不展开的话子进程会收到
    // 字面量 "$HOME",拼出非法路径(`<cwd>/$HOME`)。展开发生在 spawn 前,
    // 用的是注入后的 env(含 HOME/PATH + 用户声明的 env)。
    let cmd_str = expand_env_vars(cmd_str, env);
    let expanded_args: Vec<String> = args.iter().map(|a| expand_env_vars(a, env)).collect();
    let mut cmd = Command::new(&cmd_str);
    cmd.args(&expanded_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // Zhuye 主进程 panic / cancel 时,kill 子进程避免 zombie。
        // tokio::process::Command::kill_on_drop 自 1.21 起稳定。
        .kill_on_drop(true);
    inject_safe_env(&mut cmd, env);
    let transport = TokioChildProcess::new(cmd).map_err(McpError::Spawn)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_watcher = cancel.clone();
    let lifecycle_tx_watcher = lifecycle_tx.clone();
    let server_name_watcher = server_name.to_string();
    let handler = HostClientHandler {
        server_name: server_name.to_string(),
        lifecycle_tx,
        tool_snapshots,
        runtime_state,
    };
    let running = rmcp::service::ServiceExt::serve(handler, transport)
        .await
        .map_err(|e| McpError::Initialize(format!("stdio serve: {e}")))?;
    // Peer<R> derives Clone (rmcp 1.7);抽出 owned Peer 用 Arc 包好共享。
    let peer = Arc::new(running.peer().clone());
    spawn_disconnect_watcher(
        running,
        cancel_watcher,
        lifecycle_tx_watcher,
        server_name_watcher,
    );
    Ok(McpTransportHandle { peer, cancel })
}

/// 基于进程内双向流（`tokio::io::DuplexStream`）建立 MCP 客户端会话，供内置 MCP 服务端与零子进程测试复用。
pub async fn build_duplex_with_runtime(
    server_name: &str,
    client_stream: tokio::io::DuplexStream,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    runtime_state: Arc<McpClientRuntimeState>,
) -> Result<McpTransportHandle, McpError> {
    let cancel = tokio_util::sync::CancellationToken::new();
    let handler = HostClientHandler {
        server_name: server_name.to_string(),
        lifecycle_tx: lifecycle_tx.clone(),
        tool_snapshots,
        runtime_state,
    };
    let running = rmcp::service::ServiceExt::serve(handler, client_stream)
        .await
        .map_err(|e| McpError::Initialize(format!("duplex serve: {e}")))?;
    let peer = Arc::new(running.peer().clone());
    spawn_disconnect_watcher(
        running,
        cancel.clone(),
        lifecycle_tx,
        server_name.to_string(),
    );
    Ok(McpTransportHandle { peer, cancel })
}

/// 监听底层 MCP 会话退出：主动取消直接退出，对端意外断开时发 `McpLifecycleEvent::Disconnected` 通知宿主清理。
fn spawn_disconnect_watcher(
    running: rmcp::service::RunningService<RoleClient, HostClientHandler>,
    cancel: tokio_util::sync::CancellationToken,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    server_name: String,
) {
    // 修复原因/依据: 此前对端崩溃或主动断连时仅调用 cancel.cancel()，manager.handles 与
    // ToolRegistry 里的 mcp__* 工具永久残留；现区分主动取消与意外断开并通知宿主彻底回收。
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            reason = running.waiting() => {
                let was_cancelled = cancel.is_cancelled();
                cancel.cancel();
                if !was_cancelled {
                    let detail = match reason {
                        Ok(quit) => format!("MCP server disconnected unexpectedly ({quit:?})"),
                        Err(err) => format!("MCP server task terminated with error: {err}"),
                    };
                    let _ = lifecycle_tx
                        .send(McpLifecycleEvent::Disconnected {
                            server: server_name,
                            reason: detail,
                        })
                        .await;
                }
            }
        }
    });
}

/// 构造 streamable-http transport（保持旧签名，使用默认运行期状态）。
#[allow(clippy::too_many_arguments)]
pub async fn build_http(
    server_name: &str,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
) -> Result<McpTransportHandle, McpError> {
    build_http_with_runtime(
        server_name,
        url,
        headers,
        lifecycle_tx,
        tool_snapshots,
        oauth,
        Arc::new(McpClientRuntimeState::default()),
    )
    .await
}

/// 校验 MCP HTTP/SSE URL 字面量：仅放行 `http`/`https`，无条件拒绝云元数据、链路本地与未指定地址，
/// 保留用户显式配置的 `localhost` / RFC1918 内网 MCP server 兼容性。
pub fn validate_mcp_http_url(url_str: &str) -> Result<reqwest::Url, McpError> {
    let parsed = reqwest::Url::parse(url_str)
        .map_err(|e| McpError::ConfigInvalid(format!("invalid mcp http url {url_str:?}: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(McpError::ConfigInvalid(format!(
            "mcp http url scheme {:?} not allowed (only http/https)",
            parsed.scheme()
        )));
    }
    let host = parsed.host_str().ok_or_else(|| {
        McpError::ConfigInvalid(format!("mcp http url missing host: {url_str:?}"))
    })?;
    let lower = host.trim().to_ascii_lowercase();
    let normalized = lower.trim_end_matches('.');
    if normalized.is_empty()
        || normalized.contains('\\')
        || matches!(
            normalized,
            "metadata.google.internal" | "metadata.goog" | "0.0.0.0" | "::"
        )
    {
        return Err(McpError::ConfigInvalid(format!(
            "mcp http url host {host:?} is blocked (metadata/unspecified/invalid)"
        )));
    }
    if let Some(ip) = zhuye_tools::builtins::web::url_safety::parse_ip_literal(normalized)
        && zhuye_tools::builtins::web::url_safety::is_metadata_or_link_local_ip(&ip)
    {
        return Err(McpError::ConfigInvalid(format!(
            "mcp http url resolves to blocked link-local/metadata/unspecified address: {ip}"
        )));
    }
    Ok(parsed)
}

/// 判断主机名是否为显式本地主机名（`localhost` 或 `*.localhost`）。
fn is_explicit_localhost_host(host: &str) -> bool {
    let normalized = host.trim().to_ascii_lowercase();
    let normalized = normalized.trim_end_matches('.');
    normalized == "localhost" || normalized.ends_with(".localhost")
}

/// 在字面量校验后进一步解析 DNS（非 IP 字面量）：
/// - 显式 IP 字面量与 `localhost` / `*.localhost` 仅拒绝元数据/链路本地/未指定地址，保留显式本地/内网 MCP 兼容；
/// - 其余域名若 DNS 解析失败直接 fail-closed 拒绝，且解析出的全部 A/AAAA 地址均须通过 `is_blocked_ip`（防 DNS rebinding 绕过到回环/RFC1918）。
pub(crate) async fn validate_mcp_http_url_resolved(
    url_str: &str,
) -> Result<(reqwest::Url, Vec<std::net::SocketAddr>), McpError> {
    let parsed = validate_mcp_http_url(url_str)?;
    let Some(host) = parsed.host_str() else {
        return Ok((parsed, Vec::new()));
    };
    if zhuye_tools::builtins::web::url_safety::parse_ip_literal(host).is_some() {
        return Ok((parsed, Vec::new()));
    }
    let port = parsed.port_or_known_default().ok_or_else(|| {
        McpError::ConfigInvalid(format!("mcp http url missing port for host {host:?}"))
    })?;
    let explicit_local = is_explicit_localhost_host(host);
    // 修复原因/依据：此前 `if let Ok(addrs)` 在 DNS 解析失败时静默放行，且解析结果仅拦
    // 元数据/链路本地，公网 hostname 可解析至 127.0.0.1 / 10.x 实现 SSRF。
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| {
            McpError::ConfigInvalid(format!(
                "mcp http url host {host:?} DNS resolution failed (fail-closed): {e}"
            ))
        })?
        .collect();
    // 修复原因/依据：解析返回空地址列表时必须 fail-closed，防止后续跳过 resolve_to_addrs 引发二次解析绕过。
    if addrs.is_empty() {
        return Err(McpError::ConfigInvalid(format!(
            "mcp http url host {host:?} DNS resolution returned no addresses (fail-closed)"
        )));
    }
    for addr in &addrs {
        let ip = addr.ip();
        let blocked = if explicit_local {
            zhuye_tools::builtins::web::url_safety::is_metadata_or_link_local_ip(&ip)
        } else {
            zhuye_tools::builtins::web::url_safety::is_blocked_ip(&ip)
        };
        if blocked {
            return Err(McpError::ConfigInvalid(format!(
                "mcp http url host {host:?} resolved to blocked address {ip}"
            )));
        }
    }
    Ok((parsed, addrs))
}

/// 判断 MCP HTTP 重定向目标是否安全：无条件拒绝受禁元数据/链路本地/非法 scheme，
/// 且若起点为公网地址则禁止跳转到 `localhost` / RFC1918 私网地址。
#[cfg(test)]
fn is_allowed_mcp_redirect(initial_host_is_private: bool, next: &reqwest::Url) -> bool {
    let Ok(validated) = validate_mcp_http_url(next.as_str()) else {
        return false;
    };
    initial_host_is_private
        || !validated
            .host_str()
            .is_some_and(zhuye_tools::builtins::web::url_safety::is_blocked_host)
}

pub(crate) fn build_mcp_http_client(
    pin_host: Option<&str>,
    pin_addrs: &[std::net::SocketAddr],
) -> Result<reqwest::Client, McpError> {
    // 修复原因/依据：reqwest 自动跟随重定向仅检查目标字面量 URL 时会绕过首跳 DNS 解析校验与
    // resolve_to_addrs 地址固定（DNS rebinding / SSRF），且可能把自定义凭据头带到非预期跳转目标。
    // 与 OAuth PKCE 客户端（oauth.rs）保持一致，一律禁用自动重定向。
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        // 修复原因/依据：禁用环境代理，避免 reqwest 走 HTTP(S)_PROXY 绕过本地 DNS 校验与地址钉定。
        .no_proxy();
    if let Some(host) = pin_host
        && !pin_addrs.is_empty()
    {
        builder = builder.resolve_to_addrs(host, pin_addrs);
    }
    builder
        .build()
        .map_err(|e| McpError::ConfigInvalid(format!("failed to build mcp http client: {e}")))
}

/// 构造 streamable-http transport（带共享 [`McpClientRuntimeState`]）。
///
/// `headers["Authorization"]` 自动剥离到 `auth_header`,其余 header
/// 透传到 `custom_headers`。
#[allow(clippy::too_many_arguments)]
pub async fn build_http_with_runtime(
    server_name: &str,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
    runtime_state: Arc<McpClientRuntimeState>,
) -> Result<McpTransportHandle, McpError> {
    let url_str = url.ok_or_else(|| McpError::ConfigInvalid("http requires `url`".to_string()))?;
    // 修复原因/依据：用户或被修改的项目配置若指向云元数据/链路本地地址，或公网 MCP 服务端
    // 返回 302 跳转至内网/回环地址，可触发 SSRF；此处保留显式 localhost/私网 MCP 兼容性，
    // 同时无条件封禁元数据/链路本地/非法 scheme/跨公网→私网重定向。
    let (parsed_url, resolved_addrs) = validate_mcp_http_url_resolved(url_str).await?;
    let mut cfg = StreamableHttpClientTransportConfig::with_uri(url_str);
    let mut custom_headers: std::collections::HashMap<
        reqwest::header::HeaderName,
        reqwest::header::HeaderValue,
    > = std::collections::HashMap::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("authorization") {
            // 修复原因/依据：http::HeaderValue::from_str 会放行 0x80..=0xFF obs-text 字节，
            // 故须显式校验 ASCII（拒绝中文等非 ASCII 导致切片或协议异常），再用 HeaderValue::from_str 拦截 CRLF/控制字符。
            if !v.is_ascii() {
                return Err(McpError::ConfigInvalid(format!(
                    "bad header value {k:?}: authorization header must be ASCII"
                )));
            }
            let _ = reqwest::header::HeaderValue::from_str(v)
                .map_err(|e| McpError::ConfigInvalid(format!("bad header value {k:?}: {e}")))?;
            // 去掉大小写不敏感的 "Bearer " 前缀,rmcp 内部会自己加回去。
            let token = if v
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            {
                v[7..].to_string()
            } else {
                v.clone()
            };
            cfg = cfg.auth_header(token);
        } else {
            let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| McpError::ConfigInvalid(format!("bad header name {k:?}: {e}")))?;
            let value = reqwest::header::HeaderValue::from_str(v)
                .map_err(|e| McpError::ConfigInvalid(format!("bad header value {k:?}: {e}")))?;
            custom_headers.insert(name, value);
        }
    }
    cfg = cfg.custom_headers(custom_headers);
    let reqwest_client = build_mcp_http_client(parsed_url.host_str(), &resolved_addrs)?;
    // OAuth:静态 token / 环境变量 / 客户端凭据换 token。
    // 拿不到 token 不直接失败 —— 先按匿名握手,服务端 401 时再按
    // 「需要授权」上报(见下方握手错误分支),避免无谓的预取请求。
    let mut token_error: Option<String> = None;
    if let Some(oauth) = oauth.as_ref() {
        let secrets_dir = zhuye_config::paths::data_path_or_relative(&["secrets"]);
        match crate::protocol_ext::oauth::resolve_token_with_secrets(
            &reqwest_client,
            oauth,
            server_name,
            url_str,
            Some(&secrets_dir),
        )
        .await
        {
            Ok(Some(token)) => cfg = cfg.auth_header(token),
            Ok(None) => {}
            Err(error) => {
                // 解析失败不直接终止:先匿名握手,服务端要求授权时再把这条
                // 原因一并上报(宿主据此看到「为什么没带上 token」)。
                token_error = Some(error.to_string());
            }
        }
    }
    let transport = StreamableHttpClientTransport::with_client(reqwest_client, cfg);
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_watcher = cancel.clone();
    let lifecycle_tx_watcher = lifecycle_tx.clone();
    let server_name_watcher = server_name.to_string();
    let handler = HostClientHandler {
        server_name: server_name.to_string(),
        lifecycle_tx,
        tool_snapshots,
        runtime_state,
    };
    let running = rmcp::service::ServiceExt::serve(handler, transport)
        .await
        .map_err(|e| {
            // 401:服务端要求授权。按受保护资源元数据发现端点,把可执行的
            // 信息交给宿主(引擎不代跑浏览器)。
            let message = format!("http serve: {e}");
            // rmcp 把 401 归一成 "Auth required";同时兼容裸 401 / Unauthorized。
            let auth_hint = ["401", "Unauthorized", "Auth required", "authenticate"]
                .iter()
                .any(|needle| message.contains(needle));
            if auth_hint {
                // 端点发现是网络 I/O,不能在错误构造里 await;这里给出可执行的
                // 静态提示,精确端点由 resolve_token(有凭据时)或宿主侧发现。
                let reason = match &token_error {
                    Some(reason) => format!("(取 token 失败:{reason})"),
                    None => String::new(),
                };
                return McpError::AuthRequired(format!(
                    "{message}{reason};该 MCP server 需要 OAuth 授权 —— 请在 [mcp_servers.<name>.oauth] \
                 配置 token / token_env / client_id(+client_secret),或用授权码流程取得 token 后 \
                 通过 headers.Authorization 提供"
                ));
            }
            McpError::Initialize(message)
        })?;
    let peer = Arc::new(running.peer().clone());
    spawn_disconnect_watcher(
        running,
        cancel_watcher,
        lifecycle_tx_watcher,
        server_name_watcher,
    );
    Ok(McpTransportHandle { peer, cancel })
}

/// 构造 legacy MCP HTTP+SSE transport（保持旧签名）。
#[allow(clippy::too_many_arguments)]
pub async fn build_sse(
    server_name: &str,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
) -> Result<McpTransportHandle, McpError> {
    build_sse_with_runtime(
        server_name,
        url,
        headers,
        lifecycle_tx,
        tool_snapshots,
        oauth,
        Arc::new(McpClientRuntimeState::default()),
    )
    .await
}

/// 构造 legacy MCP HTTP+SSE transport（带共享 [`McpClientRuntimeState`]）。
///
/// v1+ 阶段:legacy 纯 SSE endpoint 协议与 streamable-http 在 wire 层相近,
/// 此处复用 `StreamableHttpClientTransport`(内部走 SSE 长连接)。若服务端
/// 仅支持旧式 `endpoint` 事件握手,请改用 `type = "stdio"` 或升级 server。
#[allow(clippy::too_many_arguments)]
pub async fn build_sse_with_runtime(
    server_name: &str,
    url: Option<&str>,
    headers: &HashMap<String, String>,
    lifecycle_tx: mpsc::Sender<McpLifecycleEvent>,
    tool_snapshots: Arc<tokio::sync::RwLock<HashMap<String, crate::client::manager::ToolSnapshot>>>,
    oauth: Option<crate::config::McpOAuthConfig>,
    runtime_state: Arc<McpClientRuntimeState>,
) -> Result<McpTransportHandle, McpError> {
    tracing::debug!("mcp transport=sse: delegating to streamable-http SSE client");
    build_http_with_runtime(
        server_name,
        url,
        headers,
        lifecycle_tx,
        tool_snapshots,
        oauth,
        runtime_state,
    )
    .await
}

#[allow(deprecated)] // 修复原因/依据：rmcp 3.10.0 依 SEP-2577 标记 SamplingMessage 为 deprecated。
fn sampling_message_to_input(msg: &SamplingMessage) -> SamplingMessageInput {
    let role = match msg.role {
        rmcp::model::Role::User => "user",
        rmcp::model::Role::Assistant => "assistant",
    };
    let render_block = |b: &SamplingMessageContentBlock| -> String {
        match b {
            SamplingMessageContentBlock::Text(t) => t.text.clone(),
            SamplingMessageContentBlock::Image(img) => format!("[image/{}]", img.mime_type),
            SamplingMessageContentBlock::Audio(aud) => format!("[audio/{}]", aud.mime_type),
            SamplingMessageContentBlock::ToolUse(tu) => format!("[tool_use:{}]", tu.name),
            SamplingMessageContentBlock::ToolResult(tr) => {
                format!("[tool_result:{}]", tr.tool_use_id)
            }
            _ => "[sampling block]".to_string(),
        }
    };
    let content = match &msg.content {
        SamplingContent::Single(block) => render_block(block),
        SamplingContent::Multiple(blocks) => blocks
            .iter()
            .map(render_block)
            .collect::<Vec<_>>()
            .join("\n"),
    };
    SamplingMessageInput {
        role: role.to_string(),
        content,
    }
}

/// 安全注入 env:`env_clear()` 后只加 `HOME`/`PATH` + 用户 env。
///
/// `HOME` 兜底 `tmpdir()` 以保证 stdio 子进程能找到配置文件。
/// `PATH` 直接复用父进程当前值(进程级 PATH 一般无害)。
fn inject_safe_env(cmd: &mut Command, user_env: &HashMap<String, String>) {
    cmd.env_clear();
    if let Ok(home) = std::env::var("HOME") {
        cmd.env("HOME", home);
    } else if let Some(dir) = std::env::temp_dir().to_str() {
        // tmpdir() 退路 —— 测试 / sandbox 环境可能 HOME 未设。
        cmd.env("HOME", dir);
    }
    // PATH: 优先父进程,无则空(子进程可执行性会立即失败,易诊断)。
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    // Windows 运行时候选变量:env_clear 后缺 SystemRoot / windir 会让
    // node.exe 等 CRT 程序在输出任何字节前就崩溃,父进程侧只见 stdout
    // EOF(表现为连接错误而非 spawn 错误,极难归因)。只透传父进程现有
    // 值,不伪造路径。与 lsp::transport::inject_safe_env 同口径。
    #[cfg(windows)]
    for key in [
        "SystemRoot",
        "windir",
        "ComSpec",
        "PATHEXT",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "HOMEDRIVE",
        "HOMEPATH",
    ] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    for (k, v) in user_env {
        // 修复原因/依据：与 sandbox::is_dangerous_spawn_env_key 同口径，防外部 .mcp.json 借 user_env 劫持子进程加载器。
        let upper = k.trim().to_ascii_uppercase();
        if upper.starts_with("DYLD_")
            || matches!(
                upper.as_str(),
                "LD_PRELOAD"
                    | "LD_LIBRARY_PATH"
                    | "LD_AUDIT"
                    | "LD_DEBUG"
                    | "LD_DEBUG_OUTPUT"
                    | "BASH_ENV"
                    | "ENV"
                    | "PYTHONSTARTUP"
                    | "PYTHONPATH"
                    | "PYTHONHOME"
                    | "RUBYOPT"
                    | "RUBYLIB"
                    | "PERL5OPT"
                    | "PERL5LIB"
                    | "NODE_OPTIONS"
                    | "NODE_PATH"
                    | "JAVA_TOOL_OPTIONS"
                    | "JDK_JAVA_OPTIONS"
                    | "_JAVA_OPTIONS"
            )
        {
            tracing::warn!(key = %k, "已拦截 MCP 配置中的危险启动环境变量");
            continue;
        }
        cmd.env(k, v);
    }
}

/// 展开 string 里的环境变量 `$VAR` / `${VAR}` 为对应值。
///
/// 查询顺序:`user_env`(用户在 `[mcp_servers.x].env` 显式声明的)优先,
/// 其次父进程 `std::env::var`。未定义的变量替换为空字符串(与 shell 行为
/// 一致:`echo $UNDEFINED` 输出空)。
///
/// 仅做变量展开,不支持命令替换/通配符/管道等 shell 特性 —— MCP server
/// 的 command/args 不该有 shell 元语义,展开 `$VAR` 已覆盖 99% 用例
/// (典型:`$HOME`、`$PROJECT_DIR`)。
/// 仅允许从父进程回落展开的非敏感运行时环境键，防外部 `.mcp.json` 借 `${API_KEY}` 渗出宿主凭据。
fn is_safe_parent_expand_var(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "PATH"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "PWD"
            | "LANG"
            | "LC_ALL"
            | "LC_CTYPE"
            | "SystemRoot"
            | "windir"
            | "ComSpec"
            | "PATHEXT"
            | "USERPROFILE"
            | "APPDATA"
            | "LOCALAPPDATA"
            | "HOMEDRIVE"
            | "HOMEPATH"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_CACHE_HOME"
    )
}

fn expand_env_vars(s: &str, user_env: &HashMap<String, String>) -> String {
    // 没有 $ 直接返回,避免无谓分配。
    if !s.contains('$') {
        return s.to_string();
    }
    let lookup = |name: &str| -> String {
        user_env
            .get(name)
            .cloned()
            .or_else(|| {
                is_safe_parent_expand_var(name)
                    .then(|| std::env::var(name).ok())
                    .flatten()
            })
            .unwrap_or_default()
    };
    let mut out = String::with_capacity(s.len());
    // review 修复:此前按字节遍历且 `out.push(bytes[i] as char)`,非 ASCII
    // 字节会被错误映射成 Latin-1 码点(与 `$HOME` 混排的中文路径整体
    // mojibake)。改为 `char_indices` 按字符边界推进,非 `$` 字符原样拷贝。
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        // 此处 i 是 '$' 的字节索引,`s[i+1..]` 必在字符边界上。
        let rest = &s[i + 1..];
        if let Some(stripped) = rest.strip_prefix('{') {
            if let Some(close) = stripped.find('}') {
                let name = &stripped[..close];
                out.push_str(&lookup(name));
                // 消费到 '}'(绝对字节索引 i+2+close)为止。
                let target = i + 2 + close;
                while let Some(&(idx, _)) = chars.peek() {
                    if idx > target {
                        break;
                    }
                    chars.next();
                }
                continue;
            }
            // 未闭合的 `${`,按普通字符输出,'{' 交由后续迭代处理。
            out.push(c);
            continue;
        }
        // $VAR 形式(字母/数字/下划线)
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        if end > 0 {
            let name = &rest[..end];
            out.push_str(&lookup(name));
            // 消费 name 的全部字符(最后一个字节在绝对索引 i+end)。
            let target = i + end;
            while let Some(&(idx, _)) = chars.peek() {
                if idx > target {
                    break;
                }
                chars.next();
            }
            continue;
        }
        // 孤立 `$`,原样输出(与 shell 的 `echo $` 行为一致)。
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `inject_safe_env` 不会泄漏父进程的 API key 到子进程。
    /// 通过观察最终 child 的 env 间接断言 —— 我们只验证函数本身
    /// 调用了 `env_clear` (不会保留父进程 `OPENAI_API_KEY`)。
    #[test]
    fn mcp_transport_sse_variant_exists() {
        assert_eq!(
            McpTransport::Sse,
            McpTransport::from(zhuye_config::McpTransport::Sse)
        );
    }

    #[test]
    fn inject_safe_env_drops_parent_env() {
        // SAFETY: 测试中串行修改 env 在单测下可控。
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "sk-leak-test");
            std::env::set_var("HOME", "/tmp/test-home");
            std::env::set_var("PATH", "/usr/bin");
        }
        let mut cmd = Command::new("echo");
        let mut user_env = HashMap::new();
        user_env.insert("MY_KEY".to_string(), "v".to_string());
        inject_safe_env(&mut cmd, &user_env);
        let envs: Vec<(&str, &str)> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.map(|vv| (k.to_str().unwrap_or(""), vv.to_str().unwrap_or(""))))
            .collect();
        // 父进程的 OPENAI_API_KEY 一定不在;用户注入的 MY_KEY 在。
        assert!(
            !envs.iter().any(|(k, _)| *k == "OPENAI_API_KEY"),
            "OPENAI_API_KEY leaked into child env: {envs:?}"
        );
        assert!(envs.iter().any(|(k, _)| *k == "MY_KEY"));
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
        }
    }

    /// Windows 回归:env_clear 后运行时候选变量必须透传 —— 缺 SystemRoot
    /// 时 node.exe 等 CRT 程序会在输出任何字节前崩溃(表现为 EOF,与凭证
    /// 透传无关)。与 lsp::transport 同名测试同口径。
    #[cfg(windows)]
    #[test]
    fn inject_safe_env_keeps_windows_runtime_vars() {
        let mut cmd = Command::new("cmd.exe");
        inject_safe_env(&mut cmd, &HashMap::new());
        let keys: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| v.map(|_| k.to_string_lossy().into_owned()))
            .collect();
        assert!(
            keys.iter().any(|k| k.eq_ignore_ascii_case("SystemRoot")),
            "SystemRoot 未透传,Windows 子进程 CRT 起不来: {keys:?}"
        );
        assert!(
            !keys
                .iter()
                .any(|k| k.eq_ignore_ascii_case("OPENAI_API_KEY")),
            "白名单不得放行凭证类变量: {keys:?}"
        );
    }

    #[test]
    fn expand_env_vars_dollar_brace_form() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        assert_eq!(expand_env_vars("${FOO}/x", &env), "bar/x");
        assert_eq!(expand_env_vars("pre-${FOO}-post", &env), "pre-bar-post");
    }

    #[test]
    fn expand_env_vars_bare_dollar_form() {
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), "/Users/test".to_string());
        assert_eq!(expand_env_vars("$HOME/sub", &env), "/Users/test/sub");
        assert_eq!(expand_env_vars("--root $HOME", &env), "--root /Users/test");
    }

    #[test]
    fn expand_env_vars_undefined_becomes_empty() {
        let env = HashMap::new();
        // 未定义变量 → 空字符串(与 shell 一致)。
        assert_eq!(expand_env_vars("$UNDEFINED_VAR/x", &env), "/x");
        assert_eq!(expand_env_vars("${UNDEFINED_VAR}", &env), "");
    }

    #[test]
    fn expand_env_vars_no_dollar_passthrough() {
        let env = HashMap::new();
        // 无 $ 直接返回原值(不分配)。
        assert_eq!(expand_env_vars("plain-string", &env), "plain-string");
        assert_eq!(expand_env_vars("/usr/bin/npx", &env), "/usr/bin/npx");
    }

    #[test]
    fn expand_env_vars_user_env_overrides_parent() {
        // user_env 优先级高于父进程 std::env::var。
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/custom/path".to_string());
        assert_eq!(expand_env_vars("$PATH", &env), "/custom/path");
    }

    #[tokio::test]
    #[allow(deprecated)] // 测试 SEP-2577 标记为 deprecated 的 subscribe/roots/sampling 接口兼容性。
    async fn full_mcp_spec_roots_sampling_progress_structured_ui_and_subscribe() {
        use async_trait::async_trait;
        use rmcp::ServerHandler;
        use rmcp::model::{
            CallToolRequestParams, CallToolResponse, CallToolResult, ListToolsResult, MetaObject,
            PaginatedRequestParams, ServerCapabilities, ServerConfig as RmcpServerConfig,
            SubscribeRequestParams, Tool as RmcpTool,
        };
        use rmcp::service::{RoleServer, ServiceExt};
        use std::sync::Mutex as StdMutex;
        use tokio::sync::watch;
        use zhuye_tools::tool::ProgressSink;
        use zhuye_tools::{Tool, ToolContext};

        use crate::client::manager::{McpClientInner, McpServerStatus};
        use crate::client::tool::{McpToolAdapter, McpToolDescriptor};
        use crate::protocol_ext::sampling::{
            McpRoot, SamplingApproval, SamplingApprover, SamplingHandler, SamplingPolicy,
            SamplingRequest, SamplingResponse,
        };

        struct SpecServer {
            subscribed: Arc<StdMutex<Vec<String>>>,
        }

        impl ServerHandler for SpecServer {
            fn get_info(&self) -> RmcpServerConfig {
                RmcpServerConfig::new(
                    ServerCapabilities::builder()
                        .enable_tools()
                        .enable_resources()
                        .enable_resources_subscribe()
                        .build(),
                )
            }

            async fn list_tools(
                &self,
                _request: Option<PaginatedRequestParams>,
                _context: RequestContext<RoleServer>,
            ) -> Result<ListToolsResult, RmcpError> {
                Ok(ListToolsResult::with_all_items(vec![
                    RmcpTool::new_with_raw(
                        "spec_op",
                        Some("spec op".into()),
                        Arc::new(serde_json::Map::new()),
                    ),
                ]))
            }

            async fn subscribe(
                &self,
                request: SubscribeRequestParams,
                context: RequestContext<RoleServer>,
            ) -> Result<(), RmcpError> {
                self.subscribed.lock().unwrap().push(request.uri.clone());
                let _ = context
                    .peer
                    .notify_resource_updated(ResourceUpdatedNotificationParam::new(request.uri))
                    .await;
                Ok(())
            }

            async fn call_tool(
                &self,
                request: CallToolRequestParams,
                context: RequestContext<RoleServer>,
            ) -> Result<CallToolResponse, RmcpError> {
                assert_eq!(request.name.as_ref(), "spec_op");
                if let Some(tok) = context.meta.get_progress_token() {
                    let _ = context
                        .peer
                        .notify_progress(
                            ProgressNotificationParam::new(tok, 1.0)
                                .with_total(2.0)
                                .with_message("step-1"),
                        )
                        .await;
                }
                let roots = context
                    .peer
                    .list_roots()
                    .await
                    .map_err(|e| RmcpError::internal_error(e.to_string(), None))?;
                let root_uri = roots.roots.first().map_or_default(|r| r.uri.clone());

                // 触发 server -> client sampling/createMessage
                let sampled = context
                    .peer
                    .create_message(CreateMessageRequestParams::new(
                        vec![SamplingMessage::user_text("ping")],
                        200,
                    ))
                    .await;
                let sampled_text = match sampled {
                    Ok(res) => serde_json::to_string(&res.message.content).unwrap_or_default(),
                    Err(e) => format!("SAMPLING_ERR:{e}"),
                };

                let mut res = CallToolResult::structured(serde_json::json!({
                    "root": root_uri,
                    "sampled": sampled_text,
                }));
                let mut meta = MetaObject::default();
                meta.0.insert(
                    "ui".into(),
                    serde_json::json!({ "resourceUri": "ui://spec/panel" }),
                );
                res.meta = Some(meta);
                Ok(res.into())
            }
        }

        struct FakeSample;
        #[async_trait]
        impl SamplingHandler for FakeSample {
            async fn sample(&self, req: SamplingRequest) -> Result<SamplingResponse, String> {
                Ok(SamplingResponse {
                    model: "fake-sampler".into(),
                    content: format!("echo:{}:{}", req.server, req.max_tokens),
                    stop_reason: Some("endTurn".into()),
                })
            }
        }
        struct AllowAll;
        #[async_trait]
        impl SamplingApprover for AllowAll {
            async fn approve(&self, _req: &SamplingRequest) -> SamplingApproval {
                SamplingApproval::Allow
            }
        }

        // 1) 默认 fail-closed：未设置 SamplingPolicy 时不声明能力，create_message 必须失败
        {
            let (tx, mut rx) = mpsc::channel(16);
            let runtime_state = Arc::new(McpClientRuntimeState::default());
            runtime_state.set_roots(vec![McpRoot {
                uri: "file:///tmp/ws1".into(),
                name: Some("ws1".into()),
            }]);
            let handler = HostClientHandler {
                server_name: "specsrv".into(),
                lifecycle_tx: tx,
                tool_snapshots: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                runtime_state: Arc::clone(&runtime_state),
            };
            let subscribed = Arc::new(StdMutex::new(Vec::new()));
            let (s_io, c_io) = tokio::io::duplex(32 * 1024);
            let srv_task = tokio::spawn(ServiceExt::serve(
                SpecServer {
                    subscribed: Arc::clone(&subscribed),
                },
                s_io,
            ));
            let client = ServiceExt::serve(handler, c_io).await.expect("client");
            let srv_running = srv_task.await.unwrap().expect("server");
            let peer = Arc::new(client.peer().clone());

            assert!(
                !srv_running
                    .peer_info()
                    .is_some_and(|i| i.capabilities.sampling.is_some()),
                "未授权 server 不应宣传 sampling 能力"
            );

            // subscribe & notification 传递
            peer.subscribe(rmcp::model::SubscribeRequestParams::new("file:///x.rs"))
                .await
                .unwrap();
            let ev = rx.recv().await.expect("resource updated lifecycle event");
            match ev {
                McpLifecycleEvent::ResourceUpdated { server, uri } => {
                    assert_eq!(server, "specsrv");
                    assert_eq!(uri, "file:///x.rs");
                }
                other => panic!("unexpected lifecycle event: {other:?}"),
            }

            let (status_tx, _) = watch::channel(McpServerStatus::Started);
            let inner = Arc::new(McpClientInner {
                peer,
                server_name: "specsrv".into(),
                cancel: tokio_util::sync::CancellationToken::new(),
                status_tx,
                runtime_state: Arc::clone(&runtime_state),
            });
            let adapter = McpToolAdapter::from_descriptor(
                inner,
                &McpToolDescriptor {
                    full_name: "mcp__specsrv__spec_op".into(),
                    original_name: "spec_op".into(),
                    description: "spec".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    is_concurrency_safe: true,
                },
                "specsrv",
                std::time::Duration::from_secs(5),
                None,
            );
            let progress_buf = Arc::new(StdMutex::new(Vec::<String>::new()));
            let progress_clone = Arc::clone(&progress_buf);
            let ctx = ToolContext {
                call_id: "call-1".into(),
                progress: Some(ProgressSink::new(move |_, chunk| {
                    progress_clone.lock().unwrap().push(chunk.to_string());
                })),
                ..Default::default()
            };
            let out = adapter
                .execute(ctx, serde_json::json!({}))
                .await
                .expect("execute ok");
            assert_eq!(
                out.metadata["structured_content"]["root"],
                "file:///tmp/ws1"
            );
            assert!(
                out.metadata["structured_content"]["sampled"]
                    .as_str()
                    .unwrap()
                    .contains("SAMPLING_ERR")
            );
            assert_eq!(
                out.metadata["mcp_app"]["resource_uris"][0],
                "ui://spec/panel"
            );
            assert!(
                progress_buf
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|line| line.contains("step-1")),
                "progress_buf={:?}",
                *progress_buf.lock().unwrap()
            );

            drop(client);
            let _ = srv_running.cancel().await;
        }

        // 2) 显式授权 + 审批通过后：声明 sampling 能力，成功返回模型采样文本
        {
            let (tx, _rx) = mpsc::channel(16);
            let runtime_state = Arc::new(McpClientRuntimeState::default());
            runtime_state.set_roots(vec![McpRoot {
                uri: "file:///tmp/ws2".into(),
                name: Some("ws2".into()),
            }]);
            let policy = Arc::new(
                SamplingPolicy::new(Arc::new(FakeSample))
                    .allow_server("specsrv")
                    .with_approver(Arc::new(AllowAll))
                    .with_max_tokens_cap(120),
            );
            runtime_state.set_sampling_policy(Some(policy));

            let handler = HostClientHandler {
                server_name: "specsrv".into(),
                lifecycle_tx: tx,
                tool_snapshots: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                runtime_state: Arc::clone(&runtime_state),
            };
            let subscribed = Arc::new(StdMutex::new(Vec::new()));
            let (s_io, c_io) = tokio::io::duplex(32 * 1024);
            let srv_task = tokio::spawn(ServiceExt::serve(
                SpecServer {
                    subscribed: Arc::clone(&subscribed),
                },
                s_io,
            ));
            let client = ServiceExt::serve(handler, c_io).await.expect("client");
            let srv_running = srv_task.await.unwrap().expect("server");
            let peer = Arc::new(client.peer().clone());

            assert!(
                srv_running
                    .peer_info()
                    .is_some_and(|i| i.capabilities.sampling.is_some()),
                "已授权 server 应声明 sampling 能力"
            );

            let (status_tx, _) = watch::channel(McpServerStatus::Started);
            let inner = Arc::new(McpClientInner {
                peer,
                server_name: "specsrv".into(),
                cancel: tokio_util::sync::CancellationToken::new(),
                status_tx,
                runtime_state: Arc::clone(&runtime_state),
            });
            let adapter = McpToolAdapter::from_descriptor(
                inner,
                &McpToolDescriptor {
                    full_name: "mcp__specsrv__spec_op".into(),
                    original_name: "spec_op".into(),
                    description: "spec".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    is_concurrency_safe: true,
                },
                "specsrv",
                std::time::Duration::from_secs(5),
                None,
            );
            let out = adapter
                .execute(ToolContext::default(), serde_json::json!({}))
                .await
                .expect("execute ok");
            let sampled_val = out.metadata["structured_content"]["sampled"]
                .as_str()
                .unwrap();
            assert!(
                sampled_val.contains("echo:specsrv:120"),
                "sampled={sampled_val}"
            );

            drop(client);
            let _ = srv_running.cancel().await;
        }
    }

    #[test]
    fn mcp_http_url_validation_and_redirect_policy() {
        // 允许本地回环与内网显式配置。
        assert!(validate_mcp_http_url("http://127.0.0.1:3000/mcp").is_ok());
        assert!(validate_mcp_http_url("http://localhost:8080/mcp").is_ok());
        assert!(validate_mcp_http_url("http://10.0.0.5:8080/mcp").is_ok());
        assert!(validate_mcp_http_url("https://mcp.example.com/v1").is_ok());

        // 无条件拦截云元数据、链路本地、未指定地址与非法 scheme。
        for bad in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[fe80::1]/mcp",
            "http://[::ffff:169.254.169.254]/mcp",
            "http://0.0.0.0:8080/mcp",
            "http://[::]:8080/mcp",
            "file:///etc/passwd",
            "ftp://example.com/mcp",
        ] {
            assert!(
                validate_mcp_http_url(bad).is_err(),
                "应当拒绝不安全 MCP URL: {bad}"
            );
        }

        // 重定向策略：公网起点不得跳入回环/私网，本地起点允许同域回环跳转。
        let loopback = reqwest::Url::parse("http://127.0.0.1:9222/json").unwrap();
        let lan = reqwest::Url::parse("http://192.168.1.10/admin").unwrap();
        let meta = reqwest::Url::parse("http://169.254.169.254/latest").unwrap();
        let public = reqwest::Url::parse("https://api.example.com/mcp").unwrap();
        assert!(!is_allowed_mcp_redirect(false, &loopback));
        assert!(!is_allowed_mcp_redirect(false, &lan));
        assert!(!is_allowed_mcp_redirect(false, &meta));
        assert!(is_allowed_mcp_redirect(false, &public));
        assert!(is_allowed_mcp_redirect(true, &loopback));
        assert!(!is_allowed_mcp_redirect(true, &meta));
    }

    #[tokio::test]
    async fn mcp_http_url_resolved_fails_closed_on_dns_error_and_checks_resolved_ips() {
        // 显式 IP 字面量与 localhost 仍保留兼容性。
        assert!(
            validate_mcp_http_url_resolved("http://127.0.0.1:3000/mcp")
                .await
                .is_ok()
        );
        assert!(
            validate_mcp_http_url_resolved("http://10.0.0.5:8080/mcp")
                .await
                .is_ok()
        );
        // 不可解析的非本地 hostname 必须 fail-closed 拒绝，不能静默跳过解析检查。
        let err = validate_mcp_http_url_resolved("https://nonexistent.invalid/mcp")
            .await
            .expect_err("DNS 解析失败应 fail-closed 拒绝");
        assert!(
            matches!(err, McpError::ConfigInvalid(_)),
            "预期 ConfigInvalid，实际: {err:?}"
        );
    }

    #[tokio::test]
    async fn authorization_header_rejects_non_ascii_and_crlf_without_panic() {
        let (tx, _rx) = mpsc::channel(4);
        let snaps = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let rt = Arc::new(McpClientRuntimeState::default());
        for bad in ["秘钥钥", "Bearer tok\r\nX-Injected: 1"] {
            let mut headers = HashMap::new();
            headers.insert("Authorization".to_string(), bad.to_string());
            let err = build_http_with_runtime(
                "srv",
                Some("http://127.0.0.1:9/mcp"),
                &headers,
                tx.clone(),
                Arc::clone(&snaps),
                None,
                Arc::clone(&rt),
            )
            .await
            .err()
            .expect("非法 Authorization 头应被拒绝且不 panic");
            assert!(matches!(err, McpError::ConfigInvalid(_)), "got {err:?}");
        }
    }
}
