//! MCP 连接生命周期管理:start_server / reload diff / shutdown。
//!
//! 启动流程:
//! 1. `transport::build()` 构造 stdio / http transport 并跑 initialize 握手
//! 2. `Peer<RoleClient>::list_all_tools()` 缓存 tool 描述符
//! 3. 把 handle 插 `handles` map
//! 4. 推 `McpLifecycleEvent::Started`
//!
//! 重载流程(增量 diff):
//! - `added`:新配置里有但 handles 里没有 → 启动
//! - `removed`:handles 里有但新配置里没有 → 停掉 + 通知 caller 反注册 tool
//! - `changed`:handles 与新配置都有但字段值变了 → 停 + 启动
//!
//! Shutdown(stdio):排空 handles,对每个 entry 走 transport `cancel`。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::protocol_ext::sampling::{McpClientRuntimeState, McpRoot, SamplingPolicy};
use rmcp::RoleClient;
use rmcp::service::Peer;
use tokio::sync::{Mutex as AsyncMutex, RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zhuye_protocol::{
    CustomEvent, EVENT_ID_NONE, Event, EventMsg, InteractionKind, InteractionOutcome,
    InteractionResolvedEvent, McpElicitationEvent, McpElicitationResponse, McpServerFailedEvent,
    McpServerStartedEvent, McpTransportMirror, PendingInteraction,
};
use zhuye_tools::approval::{PendingRegistry, pending_register, pending_resolve};
use zhuye_tools::{McpElicitationWaiters, ToolRegistry, ToolSource};

use crate::McpError;
use crate::client::tool::{
    McpToolAdapter, McpToolDescriptor, mcp_tool_prefix, tool_descriptor_from_rmcp,
};
use crate::client::transport;
use crate::config::{McpServerConfig, McpTransport};

/// MCP 工具集变更后的回调（例如使调用方的 Prompt/工具目录缓存失效）。
pub type OnToolsSyncedCallback = Arc<dyn Fn() + Send + Sync>;

/// 构造内置运行时同步器时传递给 [`McpConnectionManager::with_runtime_sync`] 的配置。
#[derive(Clone)]
pub struct McpRuntimeSyncOptions {
    /// 目标工具注册表：由管理器在串行同步点维护 `mcp__*` 工具的差集注册与反注册。
    pub tools: Arc<ToolRegistry>,
    /// 宿主 Elicitation 等待表（父子代理共享，由 `Op::McpElicitationResponse` 解锁）。
    pub elicitation_waiters: Option<McpElicitationWaiters>,
    /// 可选会话级挂起交互注册表（供重连快照重建 MCP Elicitation 卡片）。
    pub pending_interactions: Option<PendingRegistry>,
    /// 宿主协议事件发送通道（投递 `McpServerStarted` / `Failed` / `McpElicitation` / `McpToolInvoked`）。
    pub host_event_tx: Option<mpsc::Sender<Event>>,
    /// 工具清单实际增删变更后的通知回调。
    pub on_tools_synced: Option<OnToolsSyncedCallback>,
}

struct McpSyncTarget {
    tools: Arc<ToolRegistry>,
    host_event_tx: Option<mpsc::Sender<Event>>,
    on_tools_synced: Option<OnToolsSyncedCallback>,
    /// 单一串行对账锁：把启动收尾注册、`ToolsChanged` 刷新与 `stop_server` 反注册串行化，
    /// 消除并发启动任务、插件加载器与 `list_changed` 通知之间互踩导致的死工具复活竞态。
    sync_lock: AsyncMutex<()>,
}

const DEFAULT_ELICITATION_TTL_SECS: u64 = 300;

fn mcp_elicitation_ttl() -> std::time::Duration {
    let secs = std::env::var("ZHUYE_MCP_ELICITATION_TTL_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_ELICITATION_TTL_SECS);
    std::time::Duration::from_secs(secs)
}

fn transport_mirror(t: McpTransport) -> McpTransportMirror {
    match t {
        McpTransport::Stdio => McpTransportMirror::Stdio,
        McpTransport::Http => McpTransportMirror::Http,
        McpTransport::Sse => McpTransportMirror::Sse,
    }
}

/// 单个 MCP server 已建立连接后的运行时内部状态。
///
/// `Arc<McpClientInner>` 由 `McpToolAdapter` 持有,用于并发调用
/// `call_tool` / `list_all_tools`。
pub struct McpClientInner {
    /// rmcp client peer。
    pub peer: Arc<Peer<RoleClient>>,
    pub server_name: String,
    /// shutdown 时打断 in-flight call + 当外部 cancel 触发时 `tokio::select!`
    /// 优先返回 `Cancelled`。
    pub cancel: CancellationToken,
    /// status 变化广播(Started / Failed / Stopped),给 TUI / 监控用。
    pub status_tx: watch::Sender<McpServerStatus>,
    /// 与管理器共享的运行期扩展状态（roots / sampling / progress sink 路由）。
    pub runtime_state: Arc<McpClientRuntimeState>,
}

/// MCP server 在 manager 中的 entry。
pub struct McpServerHandle {
    pub server_name: String,
    /// 启动后 list_all_tools 缓存(给 reload 时复用 + 给 caller 注册 adapter)。
    pub tools: Vec<McpToolDescriptor>,
    pub inner: Arc<McpClientInner>,
    /// HTTP 重连 task(stdio 不启动);留 Option 以便未来切换协议栈。
    pub task: Option<JoinHandle<()>>,
    pub transport_kind: McpTransport,
    /// 给 reload diff 算法用。
    pub startup_config: McpServerConfig,
}

/// 单个 server 的工具快照:版本号 + 描述符列表。
pub type ToolSnapshot = (u64, Vec<McpToolDescriptor>);

/// MCP server 状态广播。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerStatus {
    Started,
    Failed { error: String },
    Stopped,
}

/// 生命周期事件,推到 `exec` 后转 `EventMsg::McpServerStarted/Failed`。
#[derive(Debug)]
pub enum McpLifecycleEvent {
    Started {
        server: String,
        tools: usize,
        /// 批次十八:工具全名列表(从 `tool_descriptors.full_name`),供 TUI
        /// `/mcp` overlay 展示工具清单(而非只看聚合 count)。
        tool_names: Vec<String>,
        transport: McpTransport,
    },
    Failed {
        server: String,
        error: String,
        will_retry: bool,
    },
    Stopped {
        server: String,
    },
    /// MCP server 请求宿主用户交互；由 exec 转成协议事件。
    Elicitation {
        event: McpElicitationEvent,
        respond: tokio::sync::oneshot::Sender<McpElicitationResponse>,
    },
    /// 服务端主动通知 `notifications/tools/list_changed` 后重新拉到的
    /// 工具清单。`tools` 是新的**完整**清单 —— 调用方按「注册表里该
    /// server 的现状」与它求差集,自行反注册消失的工具(事件里不带
    /// `removed`:刷新与启动注册的先后不可预知,注册表才是权威面)。
    ToolsChanged {
        server: String,
        tools: Vec<McpToolDescriptor>,
    },
    /// 服务端主动通知 `notifications/resources/list_changed`。
    ResourcesChanged {
        server: String,
    },
    /// 服务端主动推送已订阅资源的变更通知 (`notifications/resources/updated`)。
    ResourceUpdated {
        server: String,
        uri: String,
    },
    /// 连接因对端退出、崩溃或网络中断意外断开（非 `stop_server` 主动关闭）。
    Disconnected {
        server: String,
        reason: String,
    },
}

/// 集中管理器。
pub struct McpConnectionManager {
    handles: RwLock<HashMap<String, McpServerHandle>>,
    event_tx: mpsc::Sender<McpLifecycleEvent>,
    /// 各 server **当前生效**的工具快照:`(版本号, 描述符列表)`。
    ///
    /// 服务端可用 `notifications/tools/list_changed` 在运行期增删工具;
    /// 快照随刷新更新(版本号单调递增),`stop_server` 按它反注册 —— 否则会用
    /// 启动时的旧清单反注册,漏掉运行期新增的工具(注册表里残留死工具)。
    ///
    /// 版本号还用来解决「刷新早于 `start_server` 收尾」的竞态:通知可能在
    /// 首次 `tools/list` 应答之后立刻到达,此时若只看自己那次列表结果,
    /// 拿到的就是**旧清单**。收尾时按版本号取最新快照即可。
    tool_snapshots: Arc<RwLock<HashMap<String, ToolSnapshot>>>,
    /// 运行时托管同步目标（由 `with_runtime_sync` 注入）。为 `Some` 时由管理器内部
    /// 串行对账 `ToolRegistry` 并驱动后台事件/Elicitation actor，无需调用方自建 `rx` 循环。
    sync_target: Option<Arc<McpSyncTarget>>,
    /// 运行期共享扩展状态（roots / 受控 sampling / progress sink）。
    runtime_state: Arc<McpClientRuntimeState>,
}

/// v1.0.0-rc2: 把 plugin 提供的 server name 加 plugin 命名空间。
///
/// 命名规则:`plugin:<plugin_id>:<original_name>`,scoped 命名空间。
/// `ToolRegistry` / `PluginManager::unload`
/// 都靠这个前缀区分 builtin / 用户配置 / plugin 三类 MCP server。
pub fn scoped_plugin_name(plugin_id: &str, original_name: &str) -> String {
    format!("plugin:{plugin_id}:{original_name}")
}

/// 给定 plugin 的所有 scoped server 名(`server_names` 过滤)。
/// `PluginManager::unload` 用此找出该 plugin 注册过的 server,逐一 stop。
pub fn list_plugin_servers(all_servers: &[String], plugin_id: &str) -> Vec<String> {
    let prefix = format!("plugin:{plugin_id}:");
    all_servers
        .iter()
        .filter(|n| n.starts_with(&prefix))
        .cloned()
        .collect()
}

impl McpConnectionManager {
    /// 构造 manager(不启动任何 server,留给 caller 调 `start_server`)。
    pub fn new(event_tx: mpsc::Sender<McpLifecycleEvent>) -> Self {
        Self {
            handles: RwLock::new(HashMap::new()),
            event_tx,
            tool_snapshots: Arc::new(RwLock::new(HashMap::new())),
            sync_target: None,
            runtime_state: Arc::new(McpClientRuntimeState::default()),
        }
    }

    /// 构造并启动内置生命周期同步 actor 的管理器。
    ///
    /// 统一接管工具注册表差集对账、Elicitation waiter 登记与 TTL fail-closed、
    /// 以及向宿主事件流转发 `McpServerStarted` / `McpServerFailed` / `McpElicitation`
    /// 与 `McpToolInvoked`，避免各宿主自行消费或丢弃 `McpLifecycleEvent`。
    pub fn with_runtime_sync(opts: McpRuntimeSyncOptions) -> Arc<Self> {
        let (internal_tx, mut internal_rx) = mpsc::channel::<McpLifecycleEvent>(64);
        let sync_target = Arc::new(McpSyncTarget {
            tools: opts.tools,
            host_event_tx: opts.host_event_tx.clone(),
            on_tools_synced: opts.on_tools_synced,
            sync_lock: AsyncMutex::new(()),
        });
        let manager = Arc::new(Self {
            handles: RwLock::new(HashMap::new()),
            event_tx: internal_tx,
            tool_snapshots: Arc::new(RwLock::new(HashMap::new())),
            sync_target: Some(Arc::clone(&sync_target)),
            runtime_state: Arc::new(McpClientRuntimeState::default()),
        });
        // 修复原因/依据：后台同步协程仅持有 `Weak<McpConnectionManager>`，
        // 避免与 `self.event_tx` 形成 Arc 循环引用导致关闭阶段无法销毁内部通道。
        let weak_manager = Arc::downgrade(&manager);
        let elicitation_waiters = opts.elicitation_waiters;
        let pending_interactions = opts.pending_interactions;
        let host_event_tx = opts.host_event_tx;
        tokio::spawn(async move {
            while let Some(evt) = internal_rx.recv().await {
                let msg = match evt {
                    McpLifecycleEvent::Started {
                        server,
                        mut tools,
                        mut tool_names,
                        transport,
                    } => {
                        if let Some(mgr) = weak_manager.upgrade() {
                            if let Some(descriptors) = mgr.server_tool_snapshot(&server).await {
                                tools = descriptors.len();
                                tool_names =
                                    descriptors.iter().map(|d| d.full_name.clone()).collect();
                            }
                            mgr.sync_server_tools_internal(&sync_target, &server, None)
                                .await;
                        }
                        EventMsg::McpServerStarted(McpServerStartedEvent {
                            server,
                            tool_count: tools,
                            tool_names,
                            transport: transport_mirror(transport),
                        })
                    }
                    McpLifecycleEvent::Failed {
                        server,
                        error,
                        will_retry,
                    } => EventMsg::McpServerFailed(McpServerFailedEvent {
                        server,
                        error,
                        will_retry,
                    }),
                    McpLifecycleEvent::Stopped { server: _ } => continue,
                    McpLifecycleEvent::ToolsChanged { server, tools } => {
                        if let Some(mgr) = weak_manager.upgrade() {
                            mgr.sync_server_tools_internal(&sync_target, &server, Some(&tools))
                                .await;
                        }
                        continue;
                    }
                    McpLifecycleEvent::ResourcesChanged { server } => {
                        tracing::debug!(server = %server, "MCP server resource list changed");
                        continue;
                    }
                    McpLifecycleEvent::ResourceUpdated { server, uri } => {
                        tracing::info!(server = %server, uri = %uri, "MCP subscribed resource updated");
                        EventMsg::Custom(CustomEvent {
                            kind: "mcp.resource_updated".into(),
                            payload: serde_json::json!({
                                "server": server,
                                "uri": uri,
                            }),
                        })
                    }
                    McpLifecycleEvent::Disconnected { server, reason } => {
                        tracing::warn!(server = %server, error = %reason, "MCP server disconnected unexpectedly; cleaning up handle and tools");
                        if let Some(mgr) = weak_manager.upgrade() {
                            mgr.cleanup_disconnected_server(&server).await;
                        }
                        EventMsg::McpServerFailed(McpServerFailedEvent {
                            server,
                            error: reason,
                            will_retry: false,
                        })
                    }
                    McpLifecycleEvent::Elicitation { event, respond } => {
                        handle_elicitation_event(
                            event,
                            respond,
                            elicitation_waiters.as_ref(),
                            pending_interactions.as_ref(),
                            host_event_tx.as_ref(),
                        )
                        .await;
                        continue;
                    }
                };
                if let Some(tx) = &host_event_tx
                    && tx.send(Event::new(EVENT_ID_NONE, msg)).await.is_err()
                {
                    break;
                }
            }
        });
        manager
    }

    /// 当前管理器是否启用了内置运行时同步（`with_runtime_sync`）。
    pub fn has_runtime_sync(&self) -> bool {
        self.sync_target.is_some()
    }

    /// 设置暴露给所有 MCP server（`roots/list`）的工作区根目录，并尽力推送变更通知。
    pub async fn set_roots(&self, roots: Vec<McpRoot>) {
        self.runtime_state.set_roots(roots);
        let peers = self.server_peers().await;
        for (server, peer) in peers {
            if let Err(err) = peer.notify_roots_list_changed().await {
                tracing::debug!(server = %server, error = %err, "notify_roots_list_changed failed");
            }
        }
    }

    /// 以单个本地工作区目录设置 `roots/list`（同步初始化用，握手前立即可见）。
    pub fn set_workspace_root_sync(&self, workspace: &std::path::Path) {
        self.runtime_state
            .set_roots(vec![McpRoot::from_path(workspace)]);
    }

    /// 以单个本地工作区目录设置 `roots/list`。
    pub async fn set_workspace_root(&self, workspace: &std::path::Path) {
        self.set_roots(vec![McpRoot::from_path(workspace)]).await;
    }

    /// 注入或更新受控 `sampling/createMessage` 策略（默认不注入 = fail-closed）。
    pub fn set_sampling_policy(&self, policy: Option<Arc<SamplingPolicy>>) {
        self.runtime_state.set_sampling_policy(policy);
    }

    /// 订阅指定 MCP server 上的资源更新（`resources/subscribe`）。
    #[allow(deprecated)] // 修复原因/依据：rmcp 3.10.0 依 SEP-2577 将 subscribe 标为 deprecated，保留兼容旧版 MCP server。
    pub async fn subscribe_resource(&self, server: &str, uri: &str) -> Result<(), McpError> {
        let peer = self
            .server_peers()
            .await
            .into_iter()
            .find(|(name, _)| name == server)
            .map(|(_, p)| p)
            .ok_or_else(|| McpError::Call(format!("server '{server}' not connected")))?;
        peer.subscribe(rmcp::model::SubscribeRequestParams::new(uri))
            .await
            .map_err(|e| McpError::Call(format!("resources/subscribe({uri}): {e}")))
    }

    /// 取消订阅指定 MCP server 上的资源更新（`resources/unsubscribe`）。
    #[allow(deprecated)] // 修复原因/依据：rmcp 3.10.0 依 SEP-2577 将 unsubscribe 标为 deprecated，保留兼容旧版 MCP server。
    pub async fn unsubscribe_resource(&self, server: &str, uri: &str) -> Result<(), McpError> {
        let peer = self
            .server_peers()
            .await
            .into_iter()
            .find(|(name, _)| name == server)
            .map(|(_, p)| p)
            .ok_or_else(|| McpError::Call(format!("server '{server}' not connected")))?;
        peer.unsubscribe(rmcp::model::UnsubscribeRequestParams::new(uri))
            .await
            .map_err(|e| McpError::Call(format!("resources/unsubscribe({uri}): {e}")))
    }

    /// 在单一串行对账锁内同步指定 server 的工具清单。
    async fn sync_server_tools_internal(
        &self,
        target: &McpSyncTarget,
        server: &str,
        fallback_tools: Option<&[McpToolDescriptor]>,
    ) {
        let _guard = target.sync_lock.lock().await;
        // 注册刷新与反注册共用同一规整前缀函数，避免清洗后工具残留死条目。
        let prefix = mcp_tool_prefix(server);
        // 若 server 已被 stop_server 移除，只清残余 MCP 工具，防止并发刷新复活已停用工具。
        let Some((client, timeout, always_load)) = self.server_client_with_options(server).await
        else {
            let removed = unregister_server_mcp_tools(&target.tools, &prefix, &[]);
            if removed > 0
                && let Some(cb) = &target.on_tools_synced
            {
                cb();
            }
            return;
        };

        let snapshot = self.server_tool_snapshot(server).await;
        let descriptors = snapshot.as_deref().or(fallback_tools).unwrap_or(&[]);
        let new_names: HashSet<String> = descriptors.iter().map(|d| d.full_name.clone()).collect();
        let removed_names: Vec<String> = target
            .tools
            .list_with_source()
            .into_iter()
            .filter_map(|(name, src)| {
                (matches!(src, ToolSource::Mcp)
                    && name.starts_with(&prefix)
                    && !new_names.contains(&name))
                .then_some(name)
            })
            .collect();
        let mut changed = 0usize;
        for name in &removed_names {
            if target.tools.unregister(name) {
                changed += 1;
                tracing::info!(server = %server, tool = %name, "MCP 工具已下线，反注册");
            }
        }
        for descriptor in descriptors {
            let adapter = McpToolAdapter::from_descriptor(
                Arc::clone(&client),
                descriptor,
                server,
                timeout,
                target.host_event_tx.clone(),
            );
            let arc: Arc<dyn zhuye_tools::Tool> = Arc::new(adapter);
            if target
                .tools
                .register_if_absent_with_floor(ToolSource::Mcp, arc)
            {
                changed += 1;
            }
            if target.tools.is_tool_always_load(&descriptor.full_name) != always_load {
                target
                    .tools
                    .set_tool_always_load(&descriptor.full_name, always_load);
                changed += 1;
            }
        }
        if changed > 0
            && let Some(cb) = &target.on_tools_synced
        {
            cb();
        }
        tracing::info!(
            server = %server,
            current = descriptors.len(),
            removed = removed_names.len(),
            "MCP 工具清单已同步"
        );
    }

    /// 当前在跑的 server 名。
    pub async fn server_names(&self) -> Vec<String> {
        self.handles.read().await.keys().cloned().collect()
    }

    /// 当前在跑的 server 快照:`(server_name, peer)` 对。
    ///
    /// 给 `ListMcpResources` / `ReadMcpResource` 工具直接调用 rmcp peer 的
    /// `list_all_resources()` / `read_resource()`,避免每个工具各自读锁。
    pub async fn server_peers(&self) -> Vec<(String, Arc<Peer<RoleClient>>)> {
        self.handles
            .read()
            .await
            .values()
            .map(|h| (h.server_name.clone(), Arc::clone(&h.inner.peer)))
            .collect()
    }

    /// 当前在跑的 server 快照:`(server_name, peer, timeout)` 三元组。
    ///
    /// 修复原因/依据：prompts/resources 读取若不带 per-server 超时与取消信号，
    /// 单台卡死的远端 MCP server 会永久挂起工具调用。
    pub async fn server_peers_with_timeout(
        &self,
    ) -> Vec<(String, Arc<Peer<RoleClient>>, std::time::Duration)> {
        self.handles
            .read()
            .await
            .values()
            .map(|h| {
                (
                    h.server_name.clone(),
                    Arc::clone(&h.inner.peer),
                    h.startup_config.timeout,
                )
            })
            .collect()
    }

    /// 取某 server 的运行时内部句柄 + 单次调用超时。
    ///
    /// 供工具列表刷新(`notifications/tools/list_changed`)重建 adapter:
    /// 新工具必须绑到**同一个活连接**上,否则调用会落到已失效的 peer。
    pub async fn server_client(
        &self,
        name: &str,
    ) -> Option<(Arc<McpClientInner>, std::time::Duration)> {
        self.server_client_with_options(name)
            .await
            .map(|(client, timeout, _)| (client, timeout))
    }

    /// 取某 server 的运行时内部句柄、单次调用超时与 `always_load` 标志。
    pub async fn server_client_with_options(
        &self,
        name: &str,
    ) -> Option<(Arc<McpClientInner>, std::time::Duration, bool)> {
        self.handles.read().await.get(name).map(|handle| {
            (
                Arc::clone(&handle.inner),
                handle.startup_config.timeout,
                handle.startup_config.always_load,
            )
        })
    }

    /// 取某 server **当前生效**的工具描述符快照。
    ///
    /// 启动注册的时序可能与工具列表刷新交错:注册前读快照才能拿到最新
    /// 清单(而不是启动时那次列表的旧结果)。
    pub async fn server_tool_snapshot(&self, name: &str) -> Option<Vec<McpToolDescriptor>> {
        let snapshots = self.tool_snapshots.read().await;
        snapshots
            .get(name)
            .map(|(_, descriptors)| descriptors.clone())
    }

    /// 启动一个 MCP server,完整跑完 initialize + list_all_tools。
    ///
    /// 错误路径返回 `McpError::Initialize` 或 `Spawn`,由 caller 决定
    /// 是否 warn + 跳过整 server。
    pub async fn start_server(&self, cfg: McpServerConfig) -> Result<McpServerHandle, McpError> {
        let name = cfg.name.clone();
        let transport_kind = cfg.transport;
        // 当前启动路径没有自动重连任务，不能向宿主声称稍后会重试。
        let will_retry = false;
        let build_result = tokio::time::timeout(
            cfg.timeout,
            transport::build_with_runtime(
                &name,
                cfg.transport,
                cfg.command.as_deref(),
                &cfg.args,
                &cfg.env,
                cfg.url.as_deref(),
                &cfg.headers,
                self.event_tx.clone(),
                self.tool_snapshots.clone(),
                cfg.oauth.clone(),
                Arc::clone(&self.runtime_state),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            Err(McpError::Timeout {
                elapsed_ms: cfg.timeout.as_millis().min(u64::MAX as u128) as u64,
            })
        });
        let handle = match build_result {
            Ok(h) => h,
            Err(e) => {
                let _ = self
                    .event_tx
                    .send(McpLifecycleEvent::Failed {
                        server: name.clone(),
                        error: format!("{e}"),
                        will_retry,
                    })
                    .await;
                return Err(e);
            }
        };
        // list_all_tools 一次拉全(rmcp 内部自动分页)。
        // 记下当前快照版本:收尾时若发现版本已被刷新(通知早到),改用快照里的
        // 最新清单,避免把旧清单注册进工具表。
        let base_version = {
            let snapshots = self.tool_snapshots.read().await;
            snapshots.get(&name).map_or(0, |(version, _)| *version)
        };
        let tools = match tokio::time::timeout(cfg.timeout, handle.peer.list_all_tools()).await {
            Err(_) => {
                handle.cancel.cancel();
                let error = McpError::Timeout {
                    elapsed_ms: cfg.timeout.as_millis().min(u64::MAX as u128) as u64,
                };
                let _ = self
                    .event_tx
                    .send(McpLifecycleEvent::Failed {
                        server: name.clone(),
                        error: format!("list_all_tools: {error}"),
                        will_retry,
                    })
                    .await;
                return Err(error);
            }
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                // 握手后列工具失败时仍要结束后台连接及其子进程。
                handle.cancel.cancel();
                let msg = format!("list_all_tools: {e}");
                let _ = self
                    .event_tx
                    .send(McpLifecycleEvent::Failed {
                        server: name.clone(),
                        error: msg.clone(),
                        will_retry,
                    })
                    .await;
                return Err(McpError::Initialize(msg));
            }
        };
        let mut tool_descriptors = tools
            .iter()
            .map(|t| tool_descriptor_from_rmcp(&name, t))
            .collect::<Vec<_>>();
        // 刷新可能发生在本次列表应答期间或之后(通知先到):在单次写锁内完成版本判定与写入,
        // 避免先读后写期间释放锁导致旧清单反过来覆写 on_tool_list_changed 已写入的新快照。
        {
            let mut snapshots = self.tool_snapshots.write().await;
            if let Some((version, descriptors)) = snapshots.get(&name)
                && *version > base_version
            {
                tool_descriptors = descriptors.clone();
            } else {
                snapshots.insert(name.clone(), (base_version, tool_descriptors.clone()));
            }
        }
        let (status_tx, _status_rx) = watch::channel(McpServerStatus::Started);
        let inner = Arc::new(McpClientInner {
            peer: Arc::clone(&handle.peer),
            server_name: name.clone(),
            cancel: handle.cancel.clone(),
            status_tx,
            runtime_state: Arc::clone(&self.runtime_state),
        });
        let server_handle = McpServerHandle {
            server_name: name.clone(),
            tools: tool_descriptors.clone(),
            inner,
            task: None,
            transport_kind,
            startup_config: cfg,
        };
        // 插 map。
        {
            let mut handles = self.handles.write().await;
            handles.insert(
                name.clone(),
                McpServerHandle {
                    server_name: server_handle.server_name.clone(),
                    tools: server_handle.tools.clone(),
                    inner: Arc::clone(&server_handle.inner),
                    task: None,
                    transport_kind: server_handle.transport_kind,
                    startup_config: server_handle.startup_config.clone(),
                },
            );
        }
        // 把 cancel token 也保存到 handle 上,shutdown 时调它。
        // (此处 inner.cancel 已经共享;无需额外存储。)
        let _ = handle; // drop 触发 RunningService DropGuard
        // 若启用了内置运行时同步，在返回前即于串行锁内把工具写进 ToolRegistry，
        // 确保插件 loader 与 reload 调用方返回后新工具立即可见且不与 list_changed 互踩。
        if let Some(target) = &self.sync_target {
            self.sync_server_tools_internal(target, &name, Some(&tool_descriptors))
                .await;
        }
        // 通知 caller。
        let _ = self
            .event_tx
            .send(McpLifecycleEvent::Started {
                server: name,
                tools: tool_descriptors.len(),
                tool_names: tool_descriptors
                    .iter()
                    .map(|d| d.full_name.clone())
                    .collect(),
                transport: transport_kind,
            })
            .await;
        Ok(server_handle)
    }

    /// v1.0.0-rc2: 启动一个 plugin 提供的 MCP server。
    ///
    /// 把 `original_name` 在内部改写为 `plugin:<plugin_id>:<original_name>`,
    /// 然后复用 `start_server` 的 transport + initialize + list_all_tools 流程。
    /// 反注册走 `stop_server(scoped_name)`。
    ///
    /// 设计要点:
    /// - **scoped_name 是 manager 内部唯一标识** —— 不会与 builtin MCP
    ///   server 名冲突,也不会与其他 plugin 的同名 server 冲突。
    /// - **server_handle 内的 tool full name 仍带 `mcp__` 前缀**(沿用
    ///   `tool_descriptor_from_rmcp`),但 server 段经 `mcp_tool_prefix` 规整为
    ///   `[A-Za-z0-9_-]` 并带碰撞散列(内部 scoped_name 仍保留 `plugin:` 前缀),
    ///   因此 `ToolRegistry` 通过清洗后的 `mcp__plugin_foo_fs_<hash>__read_file`
    ///   这类合法名字区分 plugin tool。
    /// - **plugin unload** 时,`PluginManager` 调 `stop_server(scoped_name)`
    ///   拿到所有 tool 名,再 `tools.unregister(...)`。
    pub async fn start_server_with_namespace(
        &self,
        plugin_id: &str,
        original_name: &str,
        cfg_template: McpServerConfig,
    ) -> Result<McpServerHandle, McpError> {
        let scoped = scoped_plugin_name(plugin_id, original_name);
        let mut cfg = cfg_template;
        cfg.name = scoped;
        self.start_server(cfg).await
    }

    /// 关掉一个 server(从 handles 移除 + cancel)。用于 reload 的
    /// `removed` / `changed` 分支。返回被移除的 tool 全名,给 caller
    /// 反注册 `ToolRegistry`。
    pub async fn stop_server(&self, name: &str) -> Option<Vec<String>> {
        self.remove_and_unregister_server(name, true).await
    }

    /// 清理意外断开连接或崩溃退出的 server：移除 handle、清理工具快照并反注册残留 `mcp__*` 工具。
    pub async fn cleanup_disconnected_server(&self, name: &str) -> Option<Vec<String>> {
        self.remove_and_unregister_server(name, false).await
    }

    async fn remove_and_unregister_server(
        &self,
        name: &str,
        emit_stopped: bool,
    ) -> Option<Vec<String>> {
        // review 修复:此前写锁 guard 活到函数结尾,期间 `event_tx.send(...).await`
        // (bounded mpsc,接收端慢时背压阻塞)会卡住所有 start_server /
        // reload / server_names。先在作用域内完成 remove + cancel,再 drop
        // 锁、最后 send 事件(对齐 start_server 的写法)。
        let removed_entry = {
            let mut handles = self.handles.write().await;
            handles.remove(name).inspect(|entry| {
                // cancel in-flight calls + 触发 TokioChildProcess DropGuard 杀子进程。
                entry.inner.cancel.cancel();
            })
        };
        if emit_stopped && removed_entry.is_none() {
            return None;
        }
        let stopped_name = name.to_string();
        if emit_stopped {
            // 锁已释放,事件发送背压不再阻塞 registry。
            let _ = self
                .event_tx
                .send(McpLifecycleEvent::Stopped {
                    server: stopped_name.clone(),
                })
                .await;
        }
        // 按**当前生效**的工具名快照反注册(运行期刷新可能增删过工具,
        // 启动时的旧清单会漏掉新增项,注册表里残留死工具)。
        let current: Vec<String> = {
            let mut snapshots = self.tool_snapshots.write().await;
            match snapshots.remove(&stopped_name) {
                Some((_, descriptors)) => descriptors
                    .iter()
                    .map(|descriptor| descriptor.full_name.clone())
                    .collect(),
                None => removed_entry.as_ref().map_or_default(|entry| {
                    entry
                        .tools
                        .iter()
                        .map(|tool| tool.full_name.clone())
                        .collect()
                }),
            }
        };
        if let Some(target) = &self.sync_target {
            let _guard = target.sync_lock.lock().await;
            let prefix = mcp_tool_prefix(&stopped_name);
            let removed = unregister_server_mcp_tools(&target.tools, &prefix, &current);
            if removed > 0
                && let Some(cb) = &target.on_tools_synced
            {
                cb();
            }
        }
        Some(current)
    }

    /// reload diff 算法。`new_configs` 已经按 name 排序。
    ///
    /// `on_remove` 回调每停一个 server 调一次,参数是 tool 全名列表,
    /// 由 caller 决定怎么从 `ToolRegistry` 反注册。
    ///
    /// 整体算法:
    /// 1. 算 removed / changed / added 三组
    /// 2. 对 removed + changed:先停(start_server 失败的话旧 handle 还在)
    /// 3. 对 changed:在新 process 启动成功后,旧 handle 才正式 remove
    /// 4. 对 added:start_server + register
    pub async fn reload<F, R>(
        &self,
        new_configs: Vec<McpServerConfig>,
        mut on_remove: F,
    ) -> Result<Vec<String>, McpError>
    where
        F: FnMut(&str, &[String]) -> R,
    {
        let new_names: HashSet<String> = new_configs.iter().map(|c| c.name.clone()).collect();
        let old_names: Vec<String> = self.handles.read().await.keys().cloned().collect();

        // removed: 仅清理配置来源（非 `plugin:` 命名空间）中已被移除的 server，
        // 避免 TOML 热重载误停插件托管的 MCP 服务。
        let mut stopped_tools: Vec<String> = Vec::new();
        for name in &old_names {
            if !name.starts_with("plugin:")
                && !new_names.contains(name)
                && let Some(tool_names) = self.stop_server(name).await
            {
                on_remove(name, &tool_names);
                stopped_tools.extend(tool_names);
            }
        }

        // changed: 新旧都在,字段变了 → 停旧 + 启新
        let new_by_name: HashMap<String, McpServerConfig> = new_configs
            .iter()
            .map(|c| (c.name.clone(), c.clone()))
            .collect();
        let old_snapshots: Vec<(String, McpServerConfig)> = {
            let handles = self.handles.read().await;
            handles
                .values()
                .map(|h| (h.server_name.clone(), h.startup_config.clone()))
                .collect()
        };
        for (name, old_cfg) in old_snapshots {
            if let Some(new_cfg) = new_by_name.get(&name)
                && !entry_unchanged(&old_cfg, new_cfg)
            {
                tracing::info!(server = %name, "MCP server config changed, restarting");
                // 先停旧
                if let Some(tool_names) = self.stop_server(&name).await {
                    on_remove(&name, &tool_names);
                    stopped_tools.extend(tool_names);
                }
                // 再启新
                let new_cfg = new_cfg.clone();
                match self.start_server(new_cfg).await {
                    Ok(handle) => {
                        // tool 注册由 caller (bootstrap_m6 风格) 处理;
                        // 我们只确保 server 启动完成。
                        let _ = handle;
                    }
                    Err(e) => {
                        tracing::warn!(server = %name, error = %e,
                            "MCP server failed to start after config change");
                    }
                }
            }
        }

        // added: 新有但旧没有 → 启动
        let mut added_tools: Vec<String> = Vec::new();
        let existing: HashSet<String> = self.handles.read().await.keys().cloned().collect();
        for cfg in new_configs {
            if !existing.contains(&cfg.name) {
                match self.start_server(cfg.clone()).await {
                    Ok(handle) => {
                        for t in &handle.tools {
                            added_tools.push(t.full_name.clone());
                        }
                    }
                    Err(e) => {
                        tracing::warn!(server = %cfg.name, error = %e,
                            "MCP server failed to start on reload add");
                    }
                }
            }
        }
        // 返回:被反注册的 tool 全名 + 被新注册的 tool 全名,给 caller 决定
        // 是否需要重新调度。
        stopped_tools.extend(added_tools);
        Ok(stopped_tools)
    }

    /// 优雅 shutdown 所有 server。等同于对每个 entry 调 `stop_server`。
    /// 由 `exec` 在主进程退出前调,让 stdio 子进程收到 SIGTERM
    /// 而不是被 `kill_on_drop` 强杀。
    pub async fn shutdown(&self) {
        let names: Vec<String> = self.handles.read().await.keys().cloned().collect();
        for name in names {
            let _ = self.stop_server(&name).await;
        }
    }
}

/// 比对 `old_cfg` 与 `new_cfg` 的运行期关键字段,判断是否需要重启。
///
/// 修复原因/依据:`timeout` 被 `McpToolAdapter` 在工具注册时按值拷贝,`oauth` 决定传输层鉴权;
/// 此前忽略这两项导致 reload 改配后既不重启也不刷新 adapter 超时或 OAuth 凭据,现纳入比对以触发重建。
fn entry_unchanged(old: &McpServerConfig, new: &McpServerConfig) -> bool {
    old.transport == new.transport
        && old.command == new.command
        && old.args == new.args
        && old.env == new.env
        && old.url == new.url
        && old.headers == new.headers
        && old.timeout == new.timeout
        && old.always_load == new.always_load
        && old.oauth == new.oauth
}

fn unregister_server_mcp_tools(
    registry: &ToolRegistry,
    prefix: &str,
    extra_names: &[String],
) -> usize {
    let mut to_remove: HashSet<String> = registry
        .list_with_source()
        .into_iter()
        .filter_map(|(name, src)| {
            (matches!(src, ToolSource::Mcp) && name.starts_with(prefix)).then_some(name)
        })
        .collect();
    // 兼容旧测试通过 `register_mcp_tool` 仅检查前缀的条目，但仅移除 `ToolSource::Mcp` 防止误伤 builtin。
    let known_mcp: HashSet<String> = registry
        .list_with_source()
        .into_iter()
        .filter_map(|(name, src)| matches!(src, ToolSource::Mcp).then_some(name))
        .collect();
    for name in extra_names {
        if known_mcp.contains(name) {
            to_remove.insert(name.clone());
        }
    }
    let mut removed = 0usize;
    for name in to_remove {
        if registry.unregister(&name) {
            removed += 1;
        }
    }
    removed
}

async fn handle_elicitation_event(
    event: McpElicitationEvent,
    respond: tokio::sync::oneshot::Sender<McpElicitationResponse>,
    elicitation_waiters: Option<&McpElicitationWaiters>,
    pending_interactions: Option<&PendingRegistry>,
    host_event_tx: Option<&mpsc::Sender<Event>>,
) {
    let request_id = event.request_id.clone();
    let server = event.server.clone();
    let (Some(waiters), Some(host_tx)) = (elicitation_waiters, host_event_tx) else {
        // 无宿主裁决能力时立即 fail-closed 取消，防止远端 MCP server 永久挂起。
        let _ = respond.send(McpElicitationResponse {
            id: request_id,
            action: "cancel".into(),
            content: None,
        });
        return;
    };
    let ttl = mcp_elicitation_ttl();
    let created_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let expires_at_ms = created_at_ms.saturating_add(ttl.as_millis() as u64);
    // 顺序关键：必须先把 waiter 与 pending 快照登记进等待表再发事件，避免宿主秒回或重连快照漏项。
    waiters.lock().insert(request_id.clone(), respond);
    if let Some(pending) = pending_interactions {
        pending_register(
            pending,
            PendingInteraction {
                request_id: request_id.clone(),
                kind: InteractionKind::McpElicitation {
                    server: server.clone(),
                },
                summary: event.message.chars().take(200).collect(),
                created_at_ms,
                expires_at_ms: Some(expires_at_ms),
                payload: serde_json::json!({
                    "server": event.server,
                    "message": event.message,
                    "kind": event.kind,
                }),
            },
        );
    }
    let ev = Event::new(EVENT_ID_NONE, EventMsg::McpElicitation(event));
    if host_tx.send(ev).await.is_err() {
        if let Some(pending) = pending_interactions {
            let _ = pending_resolve(pending, &request_id);
        }
        if let Some(tx) = waiters.lock().remove(&request_id) {
            let _ = tx.send(McpElicitationResponse {
                id: request_id,
                action: "cancel".into(),
                content: None,
            });
        }
        return;
    }
    let waiters_for_ttl = Arc::clone(waiters);
    let pending_for_ttl = pending_interactions.cloned();
    let host_tx_for_ttl = host_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(ttl).await;
        let removed = waiters_for_ttl.lock().remove(&request_id);
        if let Some(tx) = removed {
            if let Some(pending) = pending_for_ttl.as_ref()
                && let Some(entry) = pending_resolve(pending, &request_id)
            {
                let _ = host_tx_for_ttl
                    .send(Event::new(
                        EVENT_ID_NONE,
                        EventMsg::InteractionResolved(InteractionResolvedEvent {
                            request_id: request_id.clone(),
                            kind: entry.kind,
                            outcome: InteractionOutcome::Expired,
                        }),
                    ))
                    .await;
            }
            tracing::warn!(
                server = %server,
                request_id = %request_id,
                "MCP elicitation 未在 TTL 内获宿主裁决；按 cancel 了结"
            );
            let _ = tx.send(McpElicitationResponse {
                id: request_id,
                action: "cancel".into(),
                content: None,
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    fn make_cfg(name: &str, command: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpTransport::Stdio,
            command: Some(command.to_string()),
            args: vec!["--port".to_string(), "9000".to_string()],
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            timeout: Duration::from_secs(30),
            always_load: false,
            oauth: None,
        }
    }

    #[test]
    fn entry_unchanged_detects_command_change() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.command = Some("cat".to_string());
        assert!(!entry_unchanged(&a, &b));
    }

    #[test]
    fn entry_unchanged_detects_arg_change() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.args = vec!["--help".to_string()];
        assert!(!entry_unchanged(&a, &b));
    }

    #[test]
    fn entry_unchanged_detects_env_change() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.env.insert("FOO".into(), "bar".into());
        assert!(!entry_unchanged(&a, &b));
    }

    #[test]
    fn entry_unchanged_true_for_identical_cfgs() {
        let a = make_cfg("fs", "echo");
        let b = a.clone();
        assert!(entry_unchanged(&a, &b));
    }

    #[test]
    fn entry_unchanged_detects_timeout_and_oauth_changes() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.timeout = Duration::from_secs(60);
        assert!(!entry_unchanged(&a, &b), "timeout 变化应触发重建");

        let mut c = a.clone();
        c.oauth = Some(crate::config::McpOAuthConfig {
            token: Some("tok".into()),
            ..Default::default()
        });
        assert!(!entry_unchanged(&a, &c), "oauth 变化应触发重建");
    }

    #[test]
    fn entry_unchanged_detects_transport_change() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.transport = McpTransport::Http;
        b.url = Some("https://x".into());
        assert!(!entry_unchanged(&a, &b));
    }

    #[test]
    fn entry_unchanged_detects_always_load_change() {
        let a = make_cfg("fs", "echo");
        let mut b = a.clone();
        b.always_load = true;
        assert!(
            !entry_unchanged(&a, &b),
            "always_load 变更应触发重连/同步刷新"
        );
    }

    // ── v1.0.0-rc2: plugin 命名空间 ─────────────────────────────────────

    #[test]
    fn scoped_plugin_name_uses_plugin_prefix() {
        assert_eq!(scoped_plugin_name("foo", "bar"), "plugin:foo:bar");
        assert_eq!(
            scoped_plugin_name("code-formatter", "lint"),
            "plugin:code-formatter:lint"
        );
    }

    #[test]
    fn list_plugin_servers_filters_by_prefix() {
        let servers = vec![
            "fs".to_string(),
            "github".to_string(),
            "plugin:foo:fs".to_string(),
            "plugin:foo:github".to_string(),
            "plugin:bar:fs".to_string(),
        ];
        let foo_servers = list_plugin_servers(&servers, "foo");
        assert_eq!(
            foo_servers,
            vec!["plugin:foo:fs".to_string(), "plugin:foo:github".to_string()]
        );
    }

    #[test]
    fn list_plugin_servers_unknown_plugin_returns_empty() {
        let servers = vec!["plugin:foo:fs".to_string()];
        assert!(list_plugin_servers(&servers, "bar").is_empty());
    }

    #[tokio::test]
    async fn runtime_sync_elicitation_cancels_when_host_unavailable_and_only_removes_mcp_tools() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zhuye_tools::Tool;

        struct StubTool(&'static str);
        #[async_trait::async_trait]
        impl Tool for StubTool {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "stub"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _: zhuye_tools::ToolContext,
                _: serde_json::Value,
            ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
                unreachable!()
            }
        }

        let tools = Arc::new(ToolRegistry::default());
        assert!(tools.register_if_absent(ToolSource::Builtin, Arc::new(StubTool("mcp__s__built"))));
        tools.register_if_absent(ToolSource::Mcp, Arc::new(StubTool("mcp__s__ping")));

        let cb_hits = Arc::new(AtomicUsize::new(0));
        let cb_hits_clone = Arc::clone(&cb_hits);
        let mgr = McpConnectionManager::with_runtime_sync(McpRuntimeSyncOptions {
            tools: Arc::clone(&tools),
            elicitation_waiters: None,
            pending_interactions: None,
            host_event_tx: None,
            on_tools_synced: Some(Arc::new(move || {
                cb_hits_clone.fetch_add(1, Ordering::Relaxed);
            })),
        });
        assert!(mgr.has_runtime_sync());

        // 通过 `ToolsChanged` 同步：server 未启动时仅移除 Mcp 源工具，不得移除同名 Builtin。
        let _ = mgr
            .event_tx
            .send(McpLifecycleEvent::ToolsChanged {
                server: "s".into(),
                tools: vec![],
            })
            .await;
        // 触发 Elicitation：无宿主通道时立即返回 cancel，不挂死。
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        let _ = mgr
            .event_tx
            .send(McpLifecycleEvent::Elicitation {
                event: McpElicitationEvent {
                    request_id: "req-1".into(),
                    server: "s".into(),
                    message: "token?".into(),
                    kind: zhuye_protocol::McpElicitationKind::Form { fields: vec![] },
                },
                respond: resp_tx,
            })
            .await;

        let resp = tokio::time::timeout(Duration::from_secs(2), resp_rx)
            .await
            .expect("elicitation response in time")
            .expect("cancel sent");
        assert_eq!(resp.action, "cancel");
        assert!(tools.get("mcp__s__ping").is_none(), "Mcp 工具应被清理");
        assert!(tools.get("mcp__s__built").is_some(), "Builtin 不得被反注册");
        assert!(cb_hits.load(Ordering::Relaxed) >= 1, "应触发工具同步回调");
    }

    #[tokio::test]
    async fn runtime_sync_cleans_up_tools_and_emits_failure_on_unexpected_disconnect() {
        use zhuye_tools::Tool;

        struct StubTool(&'static str);
        #[async_trait::async_trait]
        impl Tool for StubTool {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "stub"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _: zhuye_tools::ToolContext,
                _: serde_json::Value,
            ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
                unreachable!()
            }
        }

        let tools = Arc::new(ToolRegistry::default());
        tools.register_if_absent(ToolSource::Mcp, Arc::new(StubTool("mcp__drop__echo")));
        let (host_tx, mut host_rx) = mpsc::channel(8);
        let mgr = McpConnectionManager::with_runtime_sync(McpRuntimeSyncOptions {
            tools: Arc::clone(&tools),
            elicitation_waiters: None,
            pending_interactions: None,
            host_event_tx: Some(host_tx),
            on_tools_synced: None,
        });

        let _ = mgr
            .event_tx
            .send(McpLifecycleEvent::ResourcesChanged {
                server: "drop".into(),
            })
            .await;
        let _ = mgr
            .event_tx
            .send(McpLifecycleEvent::Disconnected {
                server: "drop".into(),
                reason: "eof".into(),
            })
            .await;

        let ev = tokio::time::timeout(Duration::from_secs(2), host_rx.recv())
            .await
            .expect("host event timely")
            .expect("event present");
        match ev.msg {
            EventMsg::McpServerFailed(failed) => {
                assert_eq!(failed.server, "drop");
                assert_eq!(failed.error, "eof");
                assert!(!failed.will_retry);
            }
            other => panic!("expected McpServerFailed, got {other:?}"),
        }
        assert!(
            tools.get("mcp__drop__echo").is_none(),
            "意外断开后必须反注册遗留的 MCP 工具"
        );
    }

    #[tokio::test]
    async fn mcp_elicitation_registers_and_cleans_pending_interaction() {
        let waiters = McpElicitationWaiters::default();
        let pending = zhuye_tools::approval::new_pending_registry();
        let (host_tx, mut host_rx) = mpsc::channel(4);
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        let ev = McpElicitationEvent {
            request_id: "elicit-snap-1".into(),
            server: "demo".into(),
            message: "请确认操作".into(),
            kind: zhuye_protocol::McpElicitationKind::Link {
                url: "https://example.com".into(),
            },
        };
        handle_elicitation_event(ev, resp_tx, Some(&waiters), Some(&pending), Some(&host_tx)).await;
        let snap = zhuye_tools::approval::pending_snapshot(&pending);
        assert_eq!(snap.len(), 1);
        assert!(matches!(
            &snap[0].kind,
            InteractionKind::McpElicitation { server } if server == "demo"
        ));
        assert!(matches!(
            host_rx.try_recv().unwrap().msg,
            EventMsg::McpElicitation(_)
        ));
        // 清理 waiter 避免测试悬挂。
        let _ = waiters.lock().remove("elicit-snap-1");
        let _ = pending_resolve(&pending, "elicit-snap-1");
        assert!(zhuye_tools::approval::pending_snapshot(&pending).is_empty());
        drop(resp_rx);

        // 发送通道关闭时必须 fail-closed 清理 pending 快照并返 cancel。
        let (closed_tx, closed_rx) = mpsc::channel(1);
        drop(closed_rx);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        handle_elicitation_event(
            McpElicitationEvent {
                request_id: "elicit-closed-1".into(),
                server: "demo".into(),
                message: "通道已关闭".into(),
                kind: zhuye_protocol::McpElicitationKind::Link {
                    url: "https://example.com".into(),
                },
            },
            cancel_tx,
            Some(&waiters),
            Some(&pending),
            Some(&closed_tx),
        )
        .await;
        assert!(zhuye_tools::approval::pending_snapshot(&pending).is_empty());
        assert_eq!(cancel_rx.await.unwrap().action, "cancel");
    }

    #[tokio::test]
    async fn runtime_sync_registers_and_removes_sanitized_plugin_mcp_tools() {
        use crate::client::tool::mcp_tool_full_name;
        use zhuye_tools::Tool;

        struct StubTool(String);
        #[async_trait::async_trait]
        impl Tool for StubTool {
            fn name(&self) -> &str {
                &self.0
            }
            fn description(&self) -> &str {
                "stub"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _: zhuye_tools::ToolContext,
                _: serde_json::Value,
            ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
                unreachable!()
            }
        }

        async fn wait_for(tools: &ToolRegistry, name: &str, present: bool) {
            for _ in 0..200 {
                if tools.get(name).is_some() == present {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("工具 {name} 未在预期时间内变成 present={present}");
        }

        let scoped = scoped_plugin_name("remote-connect@inline", "remote-connect");
        let prefix = mcp_tool_prefix(&scoped);
        let generated = mcp_tool_full_name(&scoped, "remote_list_ssh_hosts");
        let builtin_decoy = format!("{prefix}builtin_decoy");

        let tools = Arc::new(ToolRegistry::default());
        assert!(tools.register_if_absent(
            ToolSource::Builtin,
            Arc::new(StubTool(builtin_decoy.clone()))
        ));
        let (host_tx, mut host_rx) = mpsc::channel(8);
        let mgr = McpConnectionManager::with_runtime_sync(McpRuntimeSyncOptions {
            tools: Arc::clone(&tools),
            elicitation_waiters: None,
            pending_interactions: None,
            host_event_tx: Some(host_tx),
            on_tools_synced: None,
        });

        // 用规整命名注册 MCP 工具，模拟启动/刷新后的注册表状态。
        assert!(tools.register_if_absent(ToolSource::Mcp, Arc::new(StubTool(generated.clone()))));

        // 刷新清理走 sync_server_tools_internal：按规整前缀移除同 server 的 MCP 工具。
        mgr.event_tx
            .send(McpLifecycleEvent::ToolsChanged {
                server: scoped.clone(),
                tools: vec![],
            })
            .await
            .expect("send ToolsChanged");
        wait_for(&tools, &generated, false).await;
        assert!(tools.get(&builtin_decoy).is_some(), "Builtin 不得被误删");

        // 重新注入后由意外断开路径清理：remove_and_unregister_server 共用同一前缀函数。
        assert!(tools.register_if_absent(ToolSource::Mcp, Arc::new(StubTool(generated.clone()))));

        // 意外断开走 remove_and_unregister_server：按规整前缀清掉 MCP 工具，保留同前缀 Builtin。
        mgr.event_tx
            .send(McpLifecycleEvent::Disconnected {
                server: scoped.clone(),
                reason: "eof".into(),
            })
            .await
            .expect("send Disconnected");
        let ev = tokio::time::timeout(Duration::from_secs(2), host_rx.recv())
            .await
            .expect("host event timely")
            .expect("event present");
        assert!(matches!(ev.msg, EventMsg::McpServerFailed(_)));
        assert!(
            tools.get(&generated).is_none(),
            "清洗后的 MCP 工具必须被反注册"
        );
        assert!(tools.get(&builtin_decoy).is_some(), "Builtin 不得被反注册");
        assert!(generated.starts_with(&prefix));
        assert!(!generated.contains(':') && !generated.contains('@'));
    }
}
