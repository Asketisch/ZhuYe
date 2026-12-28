//! `AgentThread` — 持有 submission 通道,以及每 turn / 每 session 的事件分发。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use zhuye_llm::SharedModelRegistry;
use zhuye_protocol::{Event, Submission};
use zhuye_tools::{Sanitizer, ToolExecutionQueue, ToolRegistry};

use crate::config::AgentConfig;
use crate::session_io::{
    SessionSeq, fan_out_session, fan_out_session_reliable, persist_rollout_best_effort,
};
use crate::steering_queue::{SteeringPriority, SteeringQueue};
use crate::submission_loop::{LoopSharedHandles, submission_loop_with_handles};
use crate::turn::TurnHandle;

/// 单个 session 事件订阅者的容量。
///
/// 修复原因/依据：session 订阅流除低频生命周期事件外，还承载 `HookStarted`/`HookFinished`、
/// `SteerQueued`/`SteerDrained` 以及 Goal 自动续跑 / cron / 后台唤醒通过 forwarder
/// 扇出的整回合事件；原容量 `16` 在多轮工具调用与 `TurnSettled` 并发窗口极易写满，
/// 导致 `try_send` 静默丢弃后续关键帧（`TurnComplete`、`ToolCallEnd`、`Error`）。
const SESSION_SUB_CAPACITY: usize = 2048;

/// M1 thread —— 一次一个 submission。M2 支持并发 turn。
pub struct AgentThread {
    cfg: AgentConfig,
    registry: SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    /// M6:由本结构持有,让 `register_hook` 能改动 queue 的 `HookEngine`。
    /// 同时以 `Arc` clone 传入 submission loop task。
    tools_queue: Arc<ToolExecutionQueue>,
    sub_tx: mpsc::Sender<Submission>,
    cancel: CancellationToken,
    /// v1.5 R2:后台任务队列(测试 / 诊断快照入口)。
    background_tasks: Arc<crate::background_tasks::BackgroundTaskQueue>,
    /// 插件与调度器共享的后台进程监听策略句柄（`BackgroundWatchPlugin` 挂载时启用）。
    bg_watch_policy: Arc<zhuye_tools::BackgroundWatchPolicy>,
    /// `Submission.id` → 该 submission 的事件 channel。submission loop 在
    /// 回合结束时移除条目,随之 drop `Sender` 并关闭调用方
    /// `TurnHandle` 里的 `Receiver`。
    turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    /// M6:会话级订阅者。`SessionConfigured` 与 `ShutdownComplete`
    /// 除逐回合 channel 外也在这里扇出,让 TUI 无需绑定某个
    /// submission 也能收到它们。
    session_subs: Arc<crate::session_io::SessionSubRegistry>,
    session_id: zhuye_protocol::ThreadId,
    session_seq: Arc<SessionSeq>,
    steering_queue: Arc<Mutex<SteeringQueue>>,
    pending_scheduled_turns: Arc<Mutex<VecDeque<zhuye_hooks::ScheduledTurnDirective>>>,
    turn_wake_tx: tokio::sync::watch::Sender<u64>,
    persisted_session: Arc<AtomicBool>,
    active_turns: Arc<Mutex<HashMap<zhuye_protocol::TurnId, CancellationToken>>>,
    loop_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AgentThread {
    /// 构造 `AgentThread`。
    ///
    /// `sanitizer` 控制工具输出密钥脱敏:
    /// - `Some(arc)` — 使用调用方注入的 sanitizer(典型来源:
    ///   `Sanitizer::from_config(&zhuye_config::SanitizeSection)`)。
    /// - `None` — fallback 到 `Sanitizer::with_defaults()`(10 个默认
    ///   pattern + `[REDACTED]`),与历史行为一致。
    ///
    /// 加这个参数是为了把 `~/.zhuye/config.toml [sanitize]` 段真正
    /// 接到 queue 内部 `Ok(Ok(_))` 分支的脱敏 pass 上 —— review 2026-06-30
    /// 之前的版本硬编码 `with_defaults`,用户的 `enabled = false` /
    /// `marker = "..."` / `extra_patterns = [...]` 全部死信。
    pub fn new(
        cfg: AgentConfig,
        registry: SharedModelRegistry,
        tools: Arc<ToolRegistry>,
        sanitizer: Option<Arc<Sanitizer>>,
        hook_engine: Option<Arc<zhuye_hooks::HookEngine>>,
    ) -> Self {
        let cancel = cfg.cancel.clone();
        let (sub_tx, sub_rx) = mpsc::channel::<Submission>(64);
        let turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let session_subs = Arc::new(crate::session_io::SessionSubRegistry::new());
        let mut base_ctx = cfg.shared_tool_context();
        let session_id = cfg.session_id.unwrap_or_default();
        base_ctx.session_id = session_id;
        base_ctx.cancel = cfg.cancel.clone();
        // v1.5 R2:后台任务队列 + 桥 —— bash 的 run_in_background 经
        // `TaskSpawner` 落到这里;完成的输出由 submission_loop 在 turn
        // 边界注入。队列 Arc 同时暴露给 `background_tasks()` 供测试 /
        // 诊断快照。
        let background_tasks = Arc::new(crate::background_tasks::BackgroundTaskQueue::new());
        let bg_watch_policy = Arc::new(zhuye_tools::BackgroundWatchPolicy::default());
        background_tasks.set_watch_policy(bg_watch_policy.clone());
        let background_bridge = Arc::new(crate::background_tasks::CoreTaskSpawner::new(
            background_tasks.clone(),
            cfg.workspace.clone(),
            cfg.cancel.clone(),
        ));
        base_ctx.background = Some(background_bridge);
        // v1.5 E2:人工输入持久化存储 —— request_human_input 的挂起 /
        // 应答文件闭环(~/.zhuye/human_input 或 env 覆盖)。缺失 HOME
        // 时为 None(工具退化为 TUI-only)。
        base_ctx.human_input = zhuye_tools::HumanInputStore::from_env_or_default().map(Arc::new);
        let session_seq = Arc::new(SessionSeq::new(0));
        // v1.x:允许外部注入从 config.toml `[hooks]` 构建的 HookEngine(含
        // builtin hook + 插件 hook)。此前硬编码 `HookEngine::new()`,导致
        // `[hooks]` 配置整段死信。`None` 时回退空 engine(向后兼容)。
        let hook_engine = hook_engine.unwrap_or_else(|| Arc::new(zhuye_hooks::HookEngine::new()));
        // 将钩子起止事件接入会话广播订阅流，确保调用方与监控面可观测钩子耗时与裁决。
        hook_engine.set_lifecycle_observer(Some(Arc::new(CoreHookLifecycleObserver {
            session_subs: Arc::downgrade(&session_subs),
            session_seq: Arc::clone(&session_seq),
        })));
        let mut tools_queue = match sanitizer {
            Some(arc) => {
                ToolExecutionQueue::with_sanitizer(tools.clone(), hook_engine, base_ctx, arc)
            }
            None => ToolExecutionQueue::with_defaults(tools.clone(), hook_engine, base_ctx),
        };
        // v1.x:prompt injection guard([prompt_guard] 配置,F01 起默认
        // 开启)。`None` = 显式关闭,queue 内部零开销。统计实例与
        // `ToolRegistry`(定义侧)共享同一份。
        tools_queue.set_prompt_guard(cfg.prompt_guard.clone(), cfg.guard_stats.clone());
        tools_queue.set_provenance(cfg.provenance_tracker.clone(), cfg.provenance_mode);
        // 注入会话级 permission_mode 共享句柄,让 PreToolUse hook(PlanModeGate)
        // 能读到运行时 `/mode` 切换后的实时模式。与 `ApprovalGate` 持有的句柄
        // 同源(cfg.permission_mode),保证 hook 与 gate 决策一致。
        tools_queue.set_session_permission_mode(cfg.permission_mode.clone());
        tools_queue.set_permission_resolver(cfg.permission_resolver.clone());
        tools_queue.set_traffic_transforms(Arc::clone(&cfg.plugin_traffic_transforms));
        let tools_queue = Arc::new(tools_queue);

        let steering_queue = Arc::new(Mutex::new(SteeringQueue::new()));
        let pending_scheduled_turns = Arc::new(Mutex::new(VecDeque::new()));
        let (turn_wake_tx, turn_wake_rx) = tokio::sync::watch::channel(0u64);
        let persisted_session = Arc::new(AtomicBool::new(false));
        let active_turns = Arc::new(Mutex::new(HashMap::new()));
        let loop_handles = LoopSharedHandles {
            session_id,
            session_seq: Arc::clone(&session_seq),
            steering_queue: Arc::clone(&steering_queue),
            pending_scheduled_turns: Arc::clone(&pending_scheduled_turns),
            turn_wake_tx: turn_wake_tx.clone(),
            turn_wake_rx,
            persisted_session: Arc::clone(&persisted_session),
            active_turns: Arc::clone(&active_turns),
            sub_tx: Some(sub_tx.clone()),
        };

        // 启动 submission_loop(它持有 sub_rx 与扇出句柄)。
        let turn_subs_c = turn_subs.clone();
        let session_subs_c = session_subs.clone();
        let registry_c = registry.clone();
        let tools_c = tools.clone();
        let cfg_c = cfg.clone();
        let tools_queue_for_loop = tools_queue.clone();
        let background_for_loop = background_tasks.clone();
        let bg_policy_for_loop = bg_watch_policy.clone();
        let loop_handle = tokio::spawn(async move {
            submission_loop_with_handles(
                sub_rx,
                turn_subs_c,
                session_subs_c,
                cfg_c,
                registry_c,
                tools_c,
                tools_queue_for_loop,
                background_for_loop,
                bg_policy_for_loop,
                loop_handles,
            )
            .await;
        });

        Self {
            cfg,
            registry,
            tools,
            tools_queue,
            sub_tx,
            cancel,
            background_tasks,
            bg_watch_policy,
            turn_subs,
            session_subs,
            session_id,
            session_seq,
            steering_queue,
            pending_scheduled_turns,
            turn_wake_tx,
            persisted_session,
            active_turns,
            loop_handle: Mutex::new(Some(loop_handle)),
        }
    }

    /// v1.5 R2:后台任务队列快照入口(测试 / 诊断)。
    pub fn background_tasks(&self) -> Arc<crate::background_tasks::BackgroundTaskQueue> {
        self.background_tasks.clone()
    }

    /// 获取插件与事件循环共享的后台进程监听策略句柄。
    pub fn background_watch_policy(&self) -> Arc<zhuye_tools::BackgroundWatchPolicy> {
        self.bg_watch_policy.clone()
    }

    /// 获取供 `PluginRuntime` 同步写入提示词段贡献器的共享句柄。
    pub fn plugin_prompt_sections_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>>>> {
        Arc::clone(&self.cfg.plugin_prompt_sections)
    }

    /// 获取供 `PluginRuntime` 同步写入 LLM 双向流量变换管道的共享句柄。
    pub fn plugin_traffic_transforms_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>> {
        Arc::clone(&self.cfg.plugin_traffic_transforms)
    }

    /// 获取供 `PluginRuntime` 写入系统提示词冻结前缀变换器的共享句柄。
    pub fn plugin_prompt_transforms_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_prompt::PromptTransform>>>> {
        Arc::clone(&self.cfg.plugin_prompt_transforms)
    }

    /// 获取供 `PluginRuntime` 写入工具规格列表变换器的共享句柄。
    pub fn plugin_tool_spec_transforms_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_prompt::ToolSpecTransform>>>> {
        Arc::clone(&self.cfg.plugin_tool_spec_transforms)
    }

    /// 获取供 `PluginRuntime` 写入工具结果后置结算拦截器的共享句柄。
    pub fn plugin_post_tool_settlements_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_tools::extension::PostToolSettlement>>>> {
        Arc::clone(&self.cfg.plugin_post_tool_settlements)
    }

    /// 获取供 `PluginRuntime` 写入控制面 `Op` 路由表的共享句柄。
    pub fn plugin_op_handlers_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<HashMap<String, Arc<dyn zhuye_tools::extension::PluginOpHandler>>>>
    {
        Arc::clone(&self.cfg.plugin_op_handlers)
    }

    /// 获取供 `PluginRuntime` 写入扩展只读状态快照提供者的共享句柄。
    pub fn plugin_state_snapshots_handle(
        &self,
    ) -> Arc<
        parking_lot::RwLock<
            HashMap<String, Arc<dyn zhuye_tools::extension::ExtensionSnapshotProvider>>,
        >,
    > {
        Arc::clone(&self.cfg.plugin_state_snapshots)
    }

    /// 获取供 `PluginRuntime` 写入权限模式变更监听器的共享句柄。
    pub fn plugin_mode_listeners_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_tools::extension::PermissionModeListener>>>>
    {
        Arc::clone(&self.cfg.plugin_mode_listeners)
    }

    /// 获取供 `PluginRuntime` 写入会话中断监听器的共享句柄。
    pub fn plugin_interrupt_listeners_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_tools::extension::SessionInterruptListener>>>>
    {
        Arc::clone(&self.cfg.plugin_interrupt_listeners)
    }

    /// 获取供 `PluginRuntime` 写入回合起止监听器的共享句柄。
    pub fn plugin_turn_listeners_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_tools::extension::SessionTurnListener>>>> {
        Arc::clone(&self.cfg.plugin_turn_listeners)
    }

    /// 获取供 `PluginRuntime` 同步写入生效插件能力快照的共享句柄。
    pub fn plugin_capabilities_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<zhuye_protocol::PluginsConfiguredEvent>> {
        Arc::clone(&self.cfg.plugin_capabilities)
    }

    /// 返回当前生效插件能力配置快照（用于 `serve` 握手播报与查询）。
    pub fn plugin_capabilities(&self) -> zhuye_protocol::PluginsConfiguredEvent {
        self.cfg.plugin_capabilities_snapshot()
    }

    /// 获取供 `PluginRuntime` / 宿主注册回合起止生命周期回调的共享句柄。
    pub fn turn_lifecycle_hooks_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Vec<Arc<dyn crate::config::SessionTurnLifecycle>>>> {
        Arc::clone(&self.cfg.turn_lifecycle_hooks)
    }

    /// 获取供 `PluginRuntime` / 宿主挂载命令重扫器的共享句柄。
    pub fn commands_rescanner_handle(
        &self,
    ) -> Arc<parking_lot::RwLock<Option<Arc<dyn crate::config::CommandsRescanner>>>> {
        Arc::clone(&self.cfg.commands_rescanner)
    }

    /// 返回向内嵌运行时插件开放的受控宿主能力桥接器。
    pub fn host_bridge(&self) -> Arc<dyn zhuye_tools::extension::ExtensionHostBridge> {
        Arc::new(CoreExtensionHostBridge {
            cfg: self.cfg.clone(),
            session_id: self.session_id,
            turn_subs: Arc::clone(&self.turn_subs),
            session_subs: Arc::clone(&self.session_subs),
            session_seq: Arc::clone(&self.session_seq),
            steering_queue: Arc::clone(&self.steering_queue),
            pending_scheduled_turns: Arc::clone(&self.pending_scheduled_turns),
            turn_wake_tx: self.turn_wake_tx.clone(),
            persisted_session: Arc::clone(&self.persisted_session),
            active_turns: Arc::clone(&self.active_turns),
            sub_tx: Some(self.sub_tx.clone()),
            tools: Arc::clone(&self.tools),
            tools_queue: Arc::clone(&self.tools_queue),
        })
    }

    /// 提交一个 `Submission`,并获取对应的 `TurnHandle` 用于接收其事件。
    /// submission 的 `id` 作为每 turn 事件路由的 key。
    pub async fn submit(&self, sub: Submission) -> TurnHandle {
        let (tx, rx) = mpsc::channel::<Event>(64);
        self.turn_subs.lock().insert(sub.id.clone(), tx);
        // 转发 submission;若循环已退出(如 `Op::Shutdown` 已处理,
        // `sub_rx` 已 drop),send 立即返回 Err。
        let sub_id = sub.id.clone();
        if self.sub_tx.send(sub).await.is_err() {
            // 移除刚插入的 turn 条目并 drop 其 `Sender`:否则 map 中残留的
            // Sender 会让 per-turn channel 永不关闭,调用方在
            // `TurnHandle::next()` 上永久等待(典型触发路径:Shutdown 后
            // cron driver 仍经 `submission_sender()` 注入新 submission)。
            self.turn_subs.lock().remove(&sub_id);
        }
        TurnHandle::new(rx)
    }

    /// v1.2 P1-2:clone 一份 submission sender 给外部调度器(cron driver),
    /// 让它能向 agent loop 注入 `Submission::user_input`。sender 是
    /// `mpsc::Sender`(clone 廉价、与 `submit` 共享同一 channel);loop
    /// 关闭后 send 返回 Err,调用方应忽略。
    ///
    /// 典型用法:`exec` 在 `AgentThread` 构造后取 sender,注入
    /// `CronScheduler`,driver 到期时 `tx.send(Submission::user_input(p))`。
    pub fn submission_sender(&self) -> mpsc::Sender<Submission> {
        self.sub_tx.clone()
    }

    /// 订阅 thread 范围的生命周期事件(`SessionConfigured`、`ShutdownComplete`)。
    /// 返回的 receiver 在 thread 关闭时一并关闭。多个订阅者相互独立;
    /// 每个订阅者各收到一份副本。
    pub fn subscribe_session(&self) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel::<Event>(SESSION_SUB_CAPACITY);
        self.session_subs.push_legacy(tx);
        rx
    }

    /// 订阅带容量背压检测（`SessionSubscriptionEvent::Lagged(n)`）与 `Drop` 自动退订语义的会话事件流。
    /// 多会话/桌面宿主建议优先使用此方法，避免长时间断连导致订阅者列表泄漏或无声丢包。
    pub fn subscribe_session_managed(
        &self,
        capacity: usize,
    ) -> crate::session_io::SessionSubscription {
        self.session_subs.subscribe_managed(capacity)
    }

    /// 返回当前仍挂接的会话订阅者数量（用于观测/测试确认 `Drop` 自动退订无泄漏）。
    pub fn session_subscriber_count(&self) -> usize {
        self.session_subs.subscriber_count()
    }

    /// 显式触发线程关机并等待主循环退出、在飞子代理与后台任务取消、rollout 缓冲刷盘完成。
    ///
    /// 返回 `true` 表示在 `timeout` 内收敛完毕；超时则中止剩余主循环任务并返回 `false`。
    pub async fn shutdown_and_wait(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        let _shut_handle = if !self.sub_tx.is_closed() {
            Some(
                self.submit(Submission {
                    id: format!("shutdown-{}", self.session_id),
                    op: zhuye_protocol::Op::Shutdown,
                    client_user_message_id: None,
                    trace: None,
                    workspace: None,
                    source_command: None,
                })
                .await,
            )
        } else {
            self.cancel.cancel();
            if let Some(reg) = &self.cfg.subagent_runtime {
                reg.cancel_all();
            }
            self.background_tasks.kill_all();
            None
        };

        let mut converged = true;
        let handle = self.loop_handle.lock().take();
        if let Some(mut handle) = handle {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::select! {
                res = &mut handle => {
                    if res.is_err() {
                        converged = false;
                    }
                }
                _ = tokio::time::sleep(rem) => {
                    self.cancel.cancel();
                    if let Some(reg) = &self.cfg.subagent_runtime {
                        reg.cancel_all();
                    }
                    self.background_tasks.kill_all();
                    handle.abort();
                    converged = false;
                }
            }
        }

        while !self.active_turns.lock().is_empty() {
            if tokio::time::Instant::now() >= deadline {
                converged = false;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        if let Some(m4) = &self.cfg.m4
            && let Some(recorder) = &m4.recorder
        {
            let rem = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(std::time::Duration::from_millis(100));
            if tokio::time::timeout(rem, recorder.flush()).await.is_err() {
                converged = false;
            }
        }
        self.session_subs.clear();
        // 修复原因/依据：插件/工具/钩子通过 `CoreExtensionHostBridge` 强持有 `AgentConfig` 与 `ToolRegistry`，
        // 而 `AgentConfig` 又反向持有上述处理器句柄，形成永久 Arc 引用环（ZhuYe-Flow E2E 在
        // `ulimit -n 1024` 下约 100 次会话即触发 `EMFILE`：audit.jsonl、rollout.db*、traces/* 全部滞留）。
        // 关机收敛后统一清空槽位并注销工具/钩子，确保所有底层资源立即释放。
        self.cfg.plugin_prompt_sections.write().clear();
        self.cfg.plugin_traffic_transforms.write().clear();
        self.cfg.plugin_prompt_transforms.write().clear();
        self.cfg.plugin_tool_spec_transforms.write().clear();
        self.cfg.plugin_post_tool_settlements.write().clear();
        self.cfg.plugin_op_handlers.write().clear();
        self.cfg.plugin_state_snapshots.write().clear();
        self.cfg.plugin_mode_listeners.write().clear();
        self.cfg.plugin_interrupt_listeners.write().clear();
        self.cfg.plugin_turn_listeners.write().clear();
        self.cfg.turn_lifecycle_hooks.write().clear();
        *self.cfg.commands_rescanner.write() = None;
        for name in self.tools.list() {
            self.tools.unregister(&name);
        }
        let hooks = self.hook_engine();
        for name in hooks.hook_names() {
            hooks.unregister(&name);
        }
        converged
    }

    /// 返回当前线程是否仍有未终结的活跃回合（用于宿主前/后台运行态对账）。
    pub fn has_active_turns(&self) -> bool {
        !self.active_turns.lock().is_empty()
    }

    /// 返回向当前活跃 `session_subs` 广播会话级事件的轻量转发通道（如后台 MCP 生命周期事件）。
    /// 当调用方持有 `AgentThread` 而没有单独会话级 `event_tx`（例如 SDK `ZhuyeBuilder`）时使用。
    pub fn session_event_sender(&self) -> mpsc::Sender<Event> {
        let (tx, mut rx) = mpsc::channel::<Event>(64);
        let subs = Arc::clone(&self.session_subs);
        let seq = Arc::clone(&self.session_seq);
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                crate::session_io::fan_out_session(&subs, &seq, &ev);
            }
        });
        tx
    }

    pub fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    /// v1.12:当前挂起人机交互快照(审批 / 问答 / 询问 / plan,按注册
    /// 时刻升序)。
    ///
    /// 活进程内的**权威查询面**:webview reload / 客户端换绑后据此重新
    /// 水合审批 UI,不依赖前端内存投影。子代理经共享 `ApprovalContext`
    /// 写入同一张表;plan 审批由 `PlanApprovalGate` 写入,同样出现在
    /// 快照里。会话关闭 / 进程重启后快照为空(交互随 waiter 消亡,
    /// 持久化层只有审计记录 —— 有意不跨进程重发,避免幽灵弹窗)。
    pub fn pending_interactions(&self) -> Vec<zhuye_protocol::PendingInteraction> {
        zhuye_tools::approval::pending_snapshot(&self.cfg.approval_context.pending)
    }

    /// 返回指定扩展 ID 挂载的只读状态快照提供者（供 `queue_driver` 等运行时扩展查询）。
    pub fn plugin_snapshot_provider(
        &self,
        extension_id: &str,
    ) -> Option<Arc<dyn zhuye_tools::extension::ExtensionSnapshotProvider>> {
        self.cfg
            .plugin_state_snapshots
            .read()
            .get(extension_id)
            .cloned()
    }

    /// 当前目标模式状态快照(权威值)—— `None` = 没有活跃目标。
    ///
    /// 通过扩展快照 SPI (`goal-mode`) 投影为 `zhuye_protocol::GoalState` DTO，
    /// 保持 Desktop 与 SDK 下游端口稳定不变；禁用 `goal-mode` 插件时始终返回 `None`。
    pub fn goal_snapshot(&self) -> Option<zhuye_protocol::GoalState> {
        let provider = self.plugin_snapshot_provider("goal-mode")?;
        if let Some(any) = provider.snapshot_any()
            && let Some(state) = any.downcast_ref::<zhuye_protocol::GoalState>()
        {
            return Some(state.clone());
        }
        if let Some(val) = provider.snapshot_json()
            && let Ok(state) = serde_json::from_value::<zhuye_protocol::GoalState>(val)
        {
            return Some(state);
        }
        None
    }

    pub fn registry(&self) -> &SharedModelRegistry {
        &self.registry
    }

    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// 返回线程底层工具执行队列（实现 [`zhuye_tools::NestedToolExecutor`]），供受控编排插件派发嵌套子调用。
    pub fn nested_tool_executor(&self) -> Arc<dyn zhuye_tools::NestedToolExecutor> {
        Arc::clone(&self.tools_queue) as Arc<dyn zhuye_tools::NestedToolExecutor>
    }

    /// 返回按当前线程隔离的超长结果溢出注册表。
    pub fn spill_registry(&self) -> Arc<zhuye_tools::SpillRegistry> {
        self.tools_queue.spill_registry()
    }

    /// 在 thread 共享的 `HookEngine` 上注册 hook。hook 会接收
    /// tool queue 处理的每一条 `PreToolUse` / `PostToolUse` /
    /// `PostToolUseFailure` 事件。
    pub fn hook_engine(&self) -> Arc<zhuye_hooks::HookEngine> {
        self.tools_queue.hook_engine().clone()
    }

    pub fn register_hook<H: zhuye_hooks::Hook + 'static>(&self, hook: H) {
        self.tools_queue.register_hook(hook);
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }
}

/// [`zhuye_tools::extension::ExtensionHostBridge`] 的核心实现，向运行期插件受控开放会话读写与广播能力。
pub(crate) struct CoreExtensionHostBridge {
    pub(crate) cfg: AgentConfig,
    pub(crate) session_id: zhuye_protocol::ThreadId,
    pub(crate) turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    pub(crate) session_subs: Arc<crate::session_io::SessionSubRegistry>,
    pub(crate) session_seq: Arc<SessionSeq>,
    pub(crate) steering_queue: Arc<Mutex<SteeringQueue>>,
    pub(crate) pending_scheduled_turns: Arc<Mutex<VecDeque<zhuye_hooks::ScheduledTurnDirective>>>,
    pub(crate) turn_wake_tx: tokio::sync::watch::Sender<u64>,
    pub(crate) persisted_session: Arc<AtomicBool>,
    pub(crate) active_turns: Arc<Mutex<HashMap<zhuye_protocol::TurnId, CancellationToken>>>,
    pub(crate) sub_tx: Option<mpsc::Sender<Submission>>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) tools_queue: Arc<ToolExecutionQueue>,
}

impl zhuye_tools::extension::ExtensionHostBridge for CoreExtensionHostBridge {
    fn session_id(&self) -> zhuye_protocol::ThreadId {
        self.session_id
    }

    fn current_workspace(&self) -> std::path::PathBuf {
        self.cfg.current_workspace()
    }

    fn current_model(&self) -> String {
        self.cfg.current_model()
    }

    fn main_model_spec(&self) -> String {
        let policy = self.cfg.current_policy();
        let primary = policy
            .resolve(zhuye_llm::policy::Role::Main)
            .primary
            .clone();
        if primary.is_empty() {
            self.cfg.current_model()
        } else {
            primary
        }
    }

    fn permission_mode(&self) -> zhuye_protocol::PermissionMode {
        self.cfg.permission_mode()
    }

    fn set_permission_mode<'a>(
        &'a self,
        target: zhuye_protocol::PermissionMode,
        sub_id: Option<&'a str>,
        persist_rollout: bool,
    ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
        Box::pin(async move {
            let from = self.cfg.permission_mode();
            if from == target {
                return;
            }
            let listeners = self.cfg.plugin_mode_listeners.read().clone();
            for listener in listeners {
                listener.on_permission_mode_changing(from, target);
            }
            *self.cfg.permission_mode.write() = target;
            self.cfg.invalidate_prompt_cache();
            let ev = Event::new(
                sub_id.unwrap_or(zhuye_protocol::EVENT_ID_NONE),
                zhuye_protocol::EventMsg::PermissionModeChanged(
                    zhuye_protocol::PermissionModeChangedEvent { from, to: target },
                ),
            );
            fan_out_session_reliable(&self.session_subs, &self.session_seq, &ev).await;
            {
                let guard = self.turn_subs.lock();
                for tx in guard.values() {
                    let _ = tx.try_send(ev.clone());
                }
            }
            if persist_rollout {
                let recorder = self.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref());
                persist_rollout_best_effort(recorder, || {
                    zhuye_protocol::RolloutRecord::PermissionModeChanged {
                        from,
                        to: target,
                        at: chrono::Utc::now(),
                    }
                });
            }
            tracing::info!(?from, to = ?target, "permission mode changed via host bridge");
        })
    }

    fn invalidate_prompt_cache(&self) {
        let _ = self.cfg.invalidate_prompt_cache();
    }

    fn recorder(&self) -> Option<Arc<dyn zhuye_protocol::RolloutRecorder>> {
        self.cfg.m4.as_ref().and_then(|m| m.recorder.clone())
    }

    fn has_persisted_session(&self) -> bool {
        self.persisted_session.load(Ordering::Acquire)
    }

    fn emit_session_event(&self, event: Event) {
        fan_out_session(&self.session_subs, &self.session_seq, &event);
    }

    fn emit_session_event_reliable<'a>(
        &'a self,
        event: Event,
    ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
        Box::pin(async move {
            fan_out_session_reliable(&self.session_subs, &self.session_seq, &event).await;
        })
    }

    fn emit_turn_and_session<'a>(
        &'a self,
        turn_tx: &'a mpsc::Sender<Event>,
        event: Event,
    ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = turn_tx.send(event.clone()).await;
            fan_out_session_reliable(&self.session_subs, &self.session_seq, &event).await;
        })
    }

    fn prompt_dirs(&self) -> Vec<std::path::PathBuf> {
        self.cfg
            .m4
            .as_ref()
            .map_or_default(|m| m.prompt_dirs.clone())
    }

    fn cancel_token(&self) -> CancellationToken {
        self.cfg.cancel.clone()
    }

    fn push_steering_text(&self, text: String, _source_command: Option<String>) {
        self.steering_queue.lock().push(
            SteeringPriority::Attachment,
            vec![zhuye_protocol::UserInputItem::Text { text }],
        );
    }

    fn wake_turn(&self, source: &str) {
        self.pending_scheduled_turns
            .lock()
            .push_back(zhuye_hooks::ScheduledTurnDirective {
                input: String::new(),
                reason: source.to_string(),
                emit_wake: true,
            });
        self.turn_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn resolve_side_channel_plan<'a>(
        &'a self,
        plan_id: &'a str,
        choice: zhuye_protocol::PlanApprovalChoice,
    ) -> zhuye_tools::extension::BoxFuture<'a, bool> {
        Box::pin(async move {
            match self.cfg.side_channel_driver.as_ref() {
                Some(driver) => driver.resolve_plan(plan_id, choice).await,
                None => false,
            }
        })
    }

    fn telemetry_sink_any(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.cfg
            .telemetry
            .clone()
            .map(|sink| sink as Arc<dyn std::any::Any + Send + Sync>)
    }

    fn active_turn_ids(&self) -> Vec<zhuye_protocol::TurnId> {
        self.active_turns.lock().keys().copied().collect()
    }

    fn submission_sender(&self) -> Option<mpsc::Sender<Submission>> {
        self.sub_tx.clone()
    }

    fn current_effort(&self) -> zhuye_protocol::ReasoningEffortMirror {
        self.cfg.current_effort()
    }

    fn current_approval_policy(&self) -> Option<zhuye_protocol::ApprovalPolicy> {
        self.cfg.current_approval_policy()
    }

    fn session_usage(&self) -> zhuye_protocol::TokenUsage {
        self.cfg.session_usage.read().clone()
    }

    fn token_budget(&self) -> Option<u64> {
        *self.cfg.token_budget.read()
    }

    fn context_window_size(&self) -> Option<u32> {
        *self.cfg.context_window_size.read()
    }

    fn last_context_tokens(&self) -> Option<u32> {
        *self.cfg.last_context_tokens.read()
    }

    fn set_model(&self, model_spec: &str) {
        let trimmed = model_spec.trim();
        if !trimmed.is_empty() {
            self.cfg.set_model(trimmed);
            let _ = self.cfg.invalidate_prompt_cache();
        }
    }

    fn set_effort(&self, effort: zhuye_protocol::ReasoningEffortMirror) {
        self.cfg.set_effort(effort);
    }

    fn list_tool_specs(&self) -> Vec<zhuye_tools::ToolSpec> {
        self.tools.list_specs()
    }

    fn invoke_tool<'a>(
        &'a self,
        name: &'a str,
        args: serde_json::Value,
        cancel: CancellationToken,
    ) -> zhuye_tools::extension::BoxFuture<'a, Result<zhuye_tools::ToolResult, String>> {
        let name = name.to_string();
        Box::pin(async move {
            let mut ctx = self.cfg.shared_tool_context();
            ctx.cancel = cancel;
            let req = zhuye_tools::ToolCallRequest {
                id: format!("plugin-call-{}", uuid::Uuid::new_v4()),
                name,
                args,
            };
            let result = zhuye_tools::NestedToolExecutor::execute_nested(
                self.tools_queue.as_ref(),
                req,
                &ctx,
            )
            .await;
            Ok(result)
        })
    }
}

/// 核心钩子执行生命周期观察者：将 `HookStarted` / `HookFinished` 扇出到会话事件订阅流。
struct CoreHookLifecycleObserver {
    session_subs: std::sync::Weak<crate::session_io::SessionSubRegistry>,
    session_seq: Arc<SessionSeq>,
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl zhuye_hooks::HookLifecycleObserver for CoreHookLifecycleObserver {
    fn on_hook_started(
        &self,
        call_id: &str,
        hook_name: &str,
        event_kind: zhuye_hooks::HookEventKind,
    ) {
        let Some(subs) = self.session_subs.upgrade() else {
            return;
        };
        let ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            zhuye_protocol::EventMsg::HookStarted(zhuye_protocol::HookStartedEvent {
                call_id: call_id.to_string(),
                hook_name: hook_name.to_string(),
                event_kind: format!("{event_kind:?}"),
                at_ms: unix_ms_now(),
            }),
        );
        crate::session_io::fan_out_session(&subs, &self.session_seq, &ev);
    }

    fn on_hook_finished(
        &self,
        call_id: &str,
        hook_name: &str,
        event_kind: zhuye_hooks::HookEventKind,
        elapsed_ms: u64,
        outcome: &str,
        reason: Option<&str>,
    ) {
        let Some(subs) = self.session_subs.upgrade() else {
            return;
        };
        let ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            zhuye_protocol::EventMsg::HookFinished(zhuye_protocol::HookFinishedEvent {
                call_id: call_id.to_string(),
                hook_name: hook_name.to_string(),
                event_kind: format!("{event_kind:?}"),
                elapsed_ms,
                outcome: outcome.to_string(),
                reason: reason.map(str::to_string),
            }),
        );
        crate::session_io::fan_out_session(&subs, &self.session_seq, &ev);
    }
}
