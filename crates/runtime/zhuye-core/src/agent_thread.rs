//! `AgentThread` — 持有 submission 通道,以及每 turn / 每 session 的事件分发。

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use zhuye_llm::SharedModelRegistry;
use zhuye_protocol::{Event, Submission};
use zhuye_tools::{Sanitizer, ToolExecutionQueue, ToolRegistry};

use crate::config::AgentConfig;
use crate::submission_loop::submission_loop;
use crate::turn::TurnHandle;

/// 单个 session 事件订阅者的容量。生命周期事件(`SessionConfigured`、
/// `ShutdownComplete`)出现频率低,小缓冲即可;慢订阅者会丢弃最早挂起的事件。
const SESSION_SUB_CAPACITY: usize = 16;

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
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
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
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let mut base_ctx = cfg.shared_tool_context();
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
        // v1.x:允许外部注入从 config.toml `[hooks]` 构建的 HookEngine(含
        // builtin hook + 插件 hook)。此前硬编码 `HookEngine::new()`,导致
        // `[hooks]` 配置整段死信。`None` 时回退空 engine(向后兼容)。
        let hook_engine = hook_engine.unwrap_or_else(|| Arc::new(zhuye_hooks::HookEngine::new()));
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

        // 启动 submission_loop(它持有 sub_rx 与扇出句柄)。
        let turn_subs_c = turn_subs.clone();
        let session_subs_c = session_subs.clone();
        let registry_c = registry.clone();
        let tools_c = tools.clone();
        let cfg_c = cfg.clone();
        let tools_queue_for_loop = tools_queue.clone();
        let background_for_loop = background_tasks.clone();
        let bg_policy_for_loop = bg_watch_policy.clone();
        tokio::spawn(async move {
            submission_loop(
                sub_rx,
                turn_subs_c,
                session_subs_c,
                cfg_c,
                registry_c,
                tools_c,
                tools_queue_for_loop,
                background_for_loop,
                bg_policy_for_loop,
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
    /// 典型用法:`zhuye-exec` 在 `AgentThread` 构造后取 sender,注入
    /// `CronScheduler`,driver 到期时 `tx.send(Submission::user_input(p))`。
    pub fn submission_sender(&self) -> mpsc::Sender<Submission> {
        self.sub_tx.clone()
    }

    /// 订阅 thread 范围的生命周期事件(`SessionConfigured`、`ShutdownComplete`)。
    /// 返回的 receiver 在 thread 关闭时一并关闭。多个订阅者相互独立;
    /// 每个订阅者各收到一份副本。
    pub fn subscribe_session(&self) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel::<Event>(SESSION_SUB_CAPACITY);
        self.session_subs.lock().push(tx);
        rx
    }

    /// 返回向当前活跃 `session_subs` 广播会话级事件的轻量转发通道（如后台 MCP 生命周期事件）。
    /// 当调用方持有 `AgentThread` 而没有单独会话级 `event_tx`（例如 SDK `ZhuyeBuilder`）时使用。
    pub fn session_event_sender(&self) -> mpsc::Sender<Event> {
        let (tx, mut rx) = mpsc::channel::<Event>(64);
        let subs = Arc::clone(&self.session_subs);
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let mut guard = subs.lock();
                guard.retain(|sub| match sub.try_send(ev.clone()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                    Err(mpsc::error::TrySendError::Closed(_)) => false,
                });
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

    /// 当前目标模式状态快照(权威值)—— `None` = 没有活跃目标。
    ///
    /// GUI 此前只能靠前端投影猜「目标模式是否活跃」(协议无 goal 事件),
    /// 答不出「跑到第几轮 / LM 判定是什么 / 累计多少 token / 被什么卡住」。
    /// 本方法把 `GoalController` 里的 `GoalState` 原样交出去。
    pub fn goal_snapshot(&self) -> Option<zhuye_goal::GoalState> {
        self.cfg.goal.read().as_ref().and_then(|c| c.snapshot())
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
