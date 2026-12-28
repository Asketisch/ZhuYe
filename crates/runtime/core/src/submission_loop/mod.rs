//! `submission_loop` — 消费 `Submission`，通过 4 节点 `StateGraph` 驱动
//! turn，并发出事件。
//!
//! M2：把 M1 的内联 LLM 循环换成真正的 `StateGraph::run`，使用
//! `nodes::model_call` / `nodes::tool_exec` / `nodes::check_stop`。
//! M3：hook 通过 `HookEngine` 触发。
//! M4：`pre_loop` 在每次 model call 之前运行 compaction + memory +
//! skills + prompt builder；`NodeContext` 携带 M4 依赖。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zhuye_hooks::{HookEngine, HookEvent};
use zhuye_llm::{ChatMessage, SharedModelRegistry};
use zhuye_protocol::{Event, Submission, TurnId};
use zhuye_tools::{
    ApprovalWaiters, AskUserInputWaiters, AskUserQuestionWaiters, ToolExecutionQueue, ToolRegistry,
};

use crate::background_tasks::BackgroundTaskQueue;
use crate::config::AgentConfig;
use crate::session_io::{SessionSeq, fan_out_session};
use crate::steering_queue::SteeringQueue;

mod approval_ops;
pub(crate) mod input;
mod prompt_ops;
mod session_ops;
mod side_channel;
mod turn_runner;

pub use turn_runner::NodeContext;
pub(crate) use turn_runner::task_budget_snapshot;

/// 直连 `/goal` 自动续跑内部派发回合的 `Submission::id` 前缀与来源标记。
pub(super) const GOAL_AUTO_CONTINUE_ID_PREFIX: &str = "goal-cont-";
pub(super) const GOAL_AUTO_CONTINUE_SOURCE: &str = "__goal_auto_continue__";

/// 会话级不可变共享句柄，供各个 Op 分发分支与异步回合任务安全借用。
pub(super) struct SessionShared {
    pub cfg: AgentConfig,
    pub registry: SharedModelRegistry,
    pub tools: Arc<ToolRegistry>,
    pub tools_queue: Arc<ToolExecutionQueue>,
    pub background_tasks: Arc<BackgroundTaskQueue>,
    pub bg_watch_policy: Arc<zhuye_tools::BackgroundWatchPolicy>,
    pub hook_engine: Arc<HookEngine>,
    pub approval_waiters: ApprovalWaiters,
    pub question_waiters: AskUserQuestionWaiters,
    pub user_input_waiters: AskUserInputWaiters,
    pub session_allow: Arc<Mutex<HashSet<String>>>,
    pub poison_detector: Arc<Mutex<crate::poisoned::PoisonDetector>>,
    pub steering_queue: Arc<Mutex<SteeringQueue>>,
    pub active_turns: Arc<Mutex<HashMap<TurnId, CancellationToken>>>,
    /// 回合级工具并发覆盖表 `(基础上限, {turn_id -> 上限})`；活跃时取最小值，归零时恢复基础上限。
    pub turn_concurrency_overrides: Arc<Mutex<(usize, HashMap<TurnId, usize>)>>,
    pub approval_enabled: bool,
    pub session_id: zhuye_protocol::ThreadId,
    pub existing_session: bool,
    pub turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    pub session_subs: Arc<crate::session_io::SessionSubRegistry>,
    pub session_seq: Arc<SessionSeq>,
    pub serial_done_tx: mpsc::UnboundedSender<()>,
    /// 插件或扩展挂起的跨回合自动续跑指令队列。
    pub pending_scheduled_turns: Arc<Mutex<VecDeque<zhuye_hooks::ScheduledTurnDirective>>>,
    /// 通用扩展续跑唤醒通道。
    pub turn_wake_tx: tokio::sync::watch::Sender<u64>,
    /// 当前会话是否已有持久化的首行 `SessionMeta` / 历史条目。
    pub persisted_session: Arc<AtomicBool>,
    /// 上一回合因凭据冷却/重试耗尽失败时暂停后台进程自动唤醒，避免紧跟着空转连环失败。
    pub suppress_auto_bg_wake: Arc<Mutex<bool>>,
    /// 宿主会话提交通道发送端（可选，`AgentThread` 注入后通过 `CoreExtensionHostBridge` 开放给插件）。
    pub sub_tx: Option<mpsc::Sender<Submission>>,
}

/// 由 [`crate::agent_thread::AgentThread`] 预构建并注入事件循环的跨线程共享句柄集合。
pub(crate) struct LoopSharedHandles {
    pub session_id: zhuye_protocol::ThreadId,
    pub session_seq: Arc<SessionSeq>,
    pub steering_queue: Arc<Mutex<SteeringQueue>>,
    pub pending_scheduled_turns: Arc<Mutex<VecDeque<zhuye_hooks::ScheduledTurnDirective>>>,
    pub turn_wake_tx: tokio::sync::watch::Sender<u64>,
    pub turn_wake_rx: tokio::sync::watch::Receiver<u64>,
    pub persisted_session: Arc<AtomicBool>,
    pub active_turns: Arc<Mutex<HashMap<TurnId, CancellationToken>>>,
    pub sub_tx: Option<mpsc::Sender<Submission>>,
}

impl SessionShared {
    /// 同时向当前 submission 的专属通道与会话广播订阅者发送事件。
    pub(super) async fn emit_both(&self, turn_tx: &mpsc::Sender<Event>, ev: Event) {
        let _ = turn_tx.send(ev.clone()).await;
        fan_out_session(&self.session_subs, &self.session_seq, &ev);
    }

    /// 会话元数据是否已写入 rollout（首次首轮完成或恢复自已有会话）。
    pub(super) fn has_persisted_session(&self, state: &LoopState) -> bool {
        state.session_emitted || self.existing_session
    }

    /// 构造供插件 `PluginOpHandler` 使用的宿主能力桥接器。
    pub(super) fn host_bridge(&self) -> Arc<dyn zhuye_tools::extension::ExtensionHostBridge> {
        Arc::new(crate::agent_thread::CoreExtensionHostBridge {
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
            sub_tx: self.sub_tx.clone(),
            tools: Arc::clone(&self.tools),
            tools_queue: Arc::clone(&self.tools_queue),
        })
    }
}

/// 仅归主事件循环独占持有的可变状态。
pub(super) struct LoopState {
    pub todos_slot: Arc<parking_lot::RwLock<Option<String>>>,
    pub todo_persistence: Arc<tokio::sync::Mutex<()>>,
    pub session_end_sent: bool,
    pub session_emitted: bool,
    pub session_workspace: Option<String>,
    pub serial_running: bool,
    pub input_closed: bool,
    pub pending: VecDeque<(Submission, mpsc::Sender<Event>)>,
    /// 无 recorder 时也要保留上一轮的上下文；只有显式串行模式读写此槽。
    pub serial_history: Arc<Mutex<Vec<ChatMessage>>>,
    /// 启动期 `SessionLedger::open` 水合出的首回合基底投影（避免首轮重复重放 JSONL）。
    pub boot_hydration: Option<crate::ledger::HydratedSession>,
    /// 本次启动是否复活了来自上一进程的未决人机交互请求。
    pub has_resurrected_pending: bool,
    /// 是否已向客户端补发过复活的交互提示事件（防重放多次）。
    pub resurrected_prompts_emitted: bool,
    /// 最近一轮外部用户输入携带的回合设置，供 `goal-cont-*` / `bg-wake-*` 自动续跑一致继承权限/沙箱/模型覆盖。
    pub last_turn_settings: zhuye_protocol::ThreadSettingsOverrides,
}

#[allow(clippy::too_many_arguments)]
pub async fn submission_loop(
    sub_rx: mpsc::Receiver<Submission>,
    turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    cfg: AgentConfig,
    registry: SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    tools_queue: Arc<ToolExecutionQueue>,
    background_tasks: Arc<BackgroundTaskQueue>,
    bg_watch_policy: Arc<zhuye_tools::BackgroundWatchPolicy>,
) {
    let session_id = cfg.session_id.unwrap_or_default();
    let (turn_wake_tx, turn_wake_rx) = tokio::sync::watch::channel(0u64);
    let handles = LoopSharedHandles {
        session_id,
        session_seq: Arc::new(SessionSeq::new(0)),
        steering_queue: Arc::new(Mutex::new(SteeringQueue::new())),
        pending_scheduled_turns: Arc::new(Mutex::new(VecDeque::new())),
        turn_wake_tx,
        turn_wake_rx,
        persisted_session: Arc::new(AtomicBool::new(false)),
        active_turns: Arc::new(Mutex::new(HashMap::new())),
        sub_tx: None,
    };
    let sub_registry = Arc::new(crate::session_io::SessionSubRegistry::new());
    for tx in session_subs.lock().iter().cloned() {
        sub_registry.push_legacy(tx);
    }
    submission_loop_with_handles(
        sub_rx,
        turn_subs,
        sub_registry,
        cfg,
        registry,
        tools,
        tools_queue,
        background_tasks,
        bg_watch_policy,
        handles,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn submission_loop_with_handles(
    mut sub_rx: mpsc::Receiver<Submission>,
    turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    session_subs: Arc<crate::session_io::SessionSubRegistry>,
    cfg: AgentConfig,
    registry: SharedModelRegistry,
    // F01:`Op::QueryGuardStats` 从这里取裁决统计快照(此前未用,
    // 下划线前缀转正)。
    tools: Arc<ToolRegistry>,
    tools_queue: Arc<ToolExecutionQueue>,
    background_tasks: Arc<BackgroundTaskQueue>,
    bg_watch_policy: Arc<zhuye_tools::BackgroundWatchPolicy>,
    handles: LoopSharedHandles,
) {
    // Hook engine 由 `tools_queue` 持有(M6)。此处不构造它;
    // queue 提供 `register_hook` 供调用方扩展。
    let hook_engine = tools_queue.hook_engine().clone();

    // M6:会话级审批状态。waiters map 被所有回合级 gate 共享,让
    // request_id(uuid)能直接路由,无需定位原始 gate。session_allow 集合
    // 让 ApproveForSession 决策跨回合持续生效。
    let approval_waiters = cfg.approval_context.waiters.clone();
    // v1.1.0 P1 #14:session-wide ask-user-question waiters。同 `approval_waiters`
    // 模式 —— per-turn gate 通过 `with_state(..., Some(qw.clone()))` 共享引用,
    // `Op::AskUserQuestionResponse` 进来时由 `complete_ask_user_question` 全局
    // 路由,不需要找原始 gate。
    let question_waiters = cfg.approval_context.question_waiters.clone();
    let user_input_waiters = cfg.approval_context.user_input_waiters.clone();
    let session_allow = cfg.approval_context.session_allow.clone();
    // v1.9 C3:会话级中毒检测器(submission_loop 即会话作用域)。
    // turn 结束时喂证据;判定中毒 → 向客户端发带 `session_poisoned`
    // code 的 Error 事件,宿主据此退役本会话(新开会话迁移 notes/memory)。
    let poison_detector = Arc::new(Mutex::new(crate::poisoned::PoisonDetector::with_defaults()));
    // P2:session 级 steering 队列与后台任务注入队列。
    let steering_queue = handles.steering_queue;
    // v1.4 A1:在飞回合表 —— turn 级取消令牌的登记处。每个 UserInput
    // turn spawn 前登记(turn_id → 从会话令牌派生的 child_token),
    // turn 任务退出时注销。`Op::Interrupt`(不带 child_id)对表中所有
    // 令牌执行 cancel,让正在 `graph.run()` 里跑的 turn 真正停下来
    // (模型流 / bash 击杀 / 审批等待都监听该令牌)—— 此前 Interrupt
    // 只发事件不取消,正在跑的 turn 打不断。会话级 `Op::Shutdown` 走
    // `cfg.cancel.cancel()`(父令牌),级联所有 child_token,不经本表。
    let active_turns = handles.active_turns;
    // 是否安装回合级 ApprovalGate。M6 v0:通过 `AgentConfig.approvals`
    // 标志(由 TUI / lib facade 设置)或 `ZHUYE_APPROVALS=1` 环境变量
    // 显式开启。headless `exec` 保持关闭,让既有 JSONL 路径
    // 默认维持免确认行为。
    let approval_enabled = cfg.approvals
        || std::env::var("ZHUYE_APPROVALS")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    // SessionStart hook 每线程只触发一次。
    //
    // v1.x:`session_id` 优先用外部注入(`cfg.session_id`),否则回退到内部
    // 新分配(历史行为)。外部注入让 recorder 文件名、`SessionMeta.session_id`
    // 与 `SessionConfigured` 报告的 id 三者一致(TUI / 持久化场景需要)。
    let session_id = handles.session_id;
    let todos_slot = cfg.todos_slot.clone();
    let todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
    let boot_hydration = crate::ledger::SessionLedger::open(&cfg).await;
    let existing_session = boot_hydration.as_ref().is_some_and(|h| h.existing_session);
    if existing_session {
        handles.persisted_session.store(true, Ordering::Release);
    }
    let _ = hook_engine
        .dispatch(&HookEvent::SessionStart {
            session_id,
            config: serde_json::json!({ "model": cfg.current_model() }),
        })
        .await;

    // v1.12:会话扇出序号计数器(从 1 起单调递增)。会话扇出出口
    // (`fan_out_session` / `fan_out_session_reliable`)统一 stamp,客户端
    // 据此检测缺口;per-turn 专属流不赋号(`seq = 0`)。`Arc` 包装以便
    // 进入 spawn 的转发任务 / plan waiter。
    let session_seq = handles.session_seq;
    // v1.x 保温:开启时挂事件出口 —— forwarder 把调度器的
    // `CacheWarming` 事件 stamp seq 后扇出到 session 订阅者
    // (与 side-channel 转发任务同形;channel 满则 try_send 丢帧,
    // 可观测性事件不阻塞引擎)。
    if cfg.cache_warming.settings().enabled {
        let (warm_tx, warm_rx) = mpsc::channel::<Event>(32);
        cfg.cache_warming.set_event_tx(warm_tx);
        spawn_session_forwarder(warm_rx, &session_subs, &session_seq);
    }
    // 后台进程实时状态转发：将 Running/Completed/Failed/Killed 事件经会话扇出推送至客户端。
    {
        let (bg_ev_tx, bg_ev_rx) = mpsc::channel::<Event>(64);
        background_tasks.set_event_tx(bg_ev_tx);
        spawn_session_forwarder(bg_ev_rx, &session_subs, &session_seq);
    }

    let mut bg_watch_rx = background_tasks.subscribe();
    let (serial_done_tx, mut serial_done_rx) = mpsc::unbounded_channel();
    let pending_scheduled_turns = handles.pending_scheduled_turns;
    let turn_wake_tx = handles.turn_wake_tx;
    let mut turn_wake_rx = handles.turn_wake_rx;
    let persisted_session = handles.persisted_session;
    let suppress_auto_bg_wake = Arc::new(Mutex::new(false));
    let base_max_concurrency = tools_queue.max_concurrency();
    let shared = Arc::new(SessionShared {
        cfg,
        registry,
        tools,
        tools_queue,
        background_tasks,
        bg_watch_policy,
        hook_engine,
        approval_waiters,
        question_waiters,
        user_input_waiters,
        session_allow,
        poison_detector,
        steering_queue,
        active_turns,
        turn_concurrency_overrides: Arc::new(Mutex::new((base_max_concurrency, HashMap::new()))),
        approval_enabled,
        session_id,
        existing_session,
        turn_subs,
        session_subs,
        session_seq,
        serial_done_tx,
        pending_scheduled_turns,
        turn_wake_tx,
        persisted_session,
        suppress_auto_bg_wake,
        sub_tx: handles.sub_tx,
    });
    let mut state = LoopState {
        todos_slot,
        todo_persistence,
        // v1.6:SessionEnd 是否已派发。`Op::Shutdown` 与提交通道关闭两条
        // 退出路径互斥触发,保证每个会话恰好一次(与 SessionStart 配对)。
        session_end_sent: false,
        session_emitted: false,
        // v1.x:从首条 Submission(通常是首条 UserInput)携带的 `workspace`
        // 字段捕获。GUI 主动注入当前激活工作区;CLI / 测试场景不指定 →
        // 后续 `cfg.current_workspace()` 作为回退。捕获后保持不变,即使
        // `set_workspace` 后续切换工作区也不影响已归属 session。
        session_workspace: None,
        serial_running: false,
        input_closed: false,
        pending: VecDeque::new(),
        serial_history: Arc::new(Mutex::new(Vec::new())),
        boot_hydration,
        has_resurrected_pending: false,
        resurrected_prompts_emitted: false,
        last_turn_settings: zhuye_protocol::ThreadSettingsOverrides::default(),
    };
    state.has_resurrected_pending =
        session_ops::arm_resurrected_interactions(&shared, state.boot_hydration.as_ref()).await;

    loop {
        let queued = if shared.cfg.serial_turns && !state.serial_running {
            state.pending.pop_front()
        } else {
            None
        };
        let (mut sub, queued_tx) = if let Some((sub, tx)) = queued {
            (sub, Some(tx))
        } else {
            if state.input_closed && !state.serial_running {
                break;
            }
            if !state.input_closed
                && !state.serial_running
                && !*shared.suppress_auto_bg_wake.lock()
                && shared.active_turns.lock().is_empty()
                && shared.bg_watch_policy.auto_wake_on_finish()
                && shared
                    .background_tasks
                    .has_undelivered_finished(shared.bg_watch_policy.include_failed())
            {
                let _ = bg_watch_rx.borrow_and_update();
                let drained = shared
                    .background_tasks
                    .drain_undelivered_finished(shared.bg_watch_policy.include_failed());
                let wake_settings = effective_continuation_settings(&shared, &state);
                if let Some(wake_sub) = input::build_background_wake_submission(
                    drained,
                    state.session_workspace.clone(),
                    wake_settings,
                ) {
                    (wake_sub, None)
                } else {
                    continue;
                }
            } else if !state.input_closed
                && !state.serial_running
                && shared.active_turns.lock().is_empty()
                && !shared.cfg.cancel.is_cancelled()
                && let Some(sched_sub) = take_scheduled_turn_submission(
                    &shared,
                    &state,
                    &mut turn_wake_rx,
                    state.session_workspace.clone(),
                )
            {
                (sched_sub, None)
            } else {
                tokio::select! {
                    done = serial_done_rx.recv(), if state.serial_running => {
                        if done.is_some() { state.serial_running = false; }
                        continue;
                    }
                    sub = sub_rx.recv(), if !state.input_closed => match sub {
                        Some(sub) => (sub, None),
                        None => { state.input_closed = true; continue; }
                    },
                    changed = bg_watch_rx.changed(), if !state.input_closed && !state.serial_running => {
                        if changed.is_err()
                            || *shared.suppress_auto_bg_wake.lock()
                            || !shared.active_turns.lock().is_empty()
                            || !shared.bg_watch_policy.auto_wake_on_finish()
                        {
                            continue;
                        }
                        let drained = shared
                            .background_tasks
                            .drain_undelivered_finished(shared.bg_watch_policy.include_failed());
                        let wake_settings = effective_continuation_settings(&shared, &state);
                        if let Some(wake_sub) = input::build_background_wake_submission(
                            drained,
                            state.session_workspace.clone(),
                            wake_settings,
                        ) {
                            (wake_sub, None)
                        } else {
                            continue;
                        }
                    }
                    changed = turn_wake_rx.changed(), if !state.input_closed && !state.serial_running => {
                        if changed.is_err() || !shared.active_turns.lock().is_empty() {
                            continue;
                        }
                        if let Some(sched_sub) = take_scheduled_turn_submission(
                            &shared,
                            &state,
                            &mut turn_wake_rx,
                            state.session_workspace.clone(),
                        ) {
                            (sched_sub, None)
                        } else {
                            continue;
                        }
                    }
                }
            }
        };

        // `AgentThread::submit` 会预注册 per-turn 订阅者;调度器等内部
        // 发送方直接注入 submission sender 时没有外部 handle。此时建立
        // 一个转发器,把回合事件送到 session 订阅者(serve 据此输出
        // cron 触发的回合,activity 也能记录)。
        let turn_tx = match queued_tx.or_else(|| shared.turn_subs.lock().remove(&sub.id)) {
            Some(tx) => tx,
            None => {
                let (tx, rx) = mpsc::channel::<Event>(64);
                spawn_session_forwarder(rx, &shared.session_subs, &shared.session_seq);
                tx
            }
        };

        // 首条 Submission(无论 op 类型)就锁定 workspace —— 之后即使
        // 切 workspace 也不影响该 session 的归属。
        if state.session_workspace.is_none() {
            state.session_workspace = sub.workspace.clone();
        }

        // 问答是解除当前回合阻塞的控制信号,必须在新输入入队前分流。
        match input::preprocess_user_input(&shared, &mut state, &mut sub).await {
            input::PreprocessOutcome::Consumed => continue,
            input::PreprocessOutcome::Queue => {
                state.pending.push_back((sub, turn_tx));
                continue;
            }
            input::PreprocessOutcome::Proceed => {}
        }

        match sub.op {
            zhuye_protocol::Op::UserInput {
                items,
                thread_settings,
            } => {
                if !sub.id.starts_with(GOAL_AUTO_CONTINUE_ID_PREFIX)
                    && !sub.id.starts_with("bg-wake-")
                    && !sub
                        .source_command
                        .as_deref()
                        .is_some_and(|src| src.starts_with("__"))
                {
                    state.last_turn_settings = thread_settings.clone();
                    // 用户手动发起新输入时解除之前因凭据/重试耗尽触发的后台自动唤醒抑制
                    *shared.suppress_auto_bg_wake.lock() = false;
                }
                turn_runner::handle_user_input(
                    &shared,
                    &mut state,
                    sub.id,
                    turn_tx.clone(),
                    items,
                    thread_settings,
                )
                .await;
            }
            zhuye_protocol::Op::Compact { instructions } => {
                session_ops::handle_compact(&shared, sub.id, &turn_tx, instructions).await;
            }
            zhuye_protocol::Op::Interrupt { child_id } => {
                session_ops::handle_interrupt(&shared, &mut state, sub.id, &turn_tx, child_id)
                    .await;
            }
            zhuye_protocol::Op::Rewind { to_turn_id } => {
                session_ops::handle_rewind(&shared, &mut state, sub.id, &turn_tx, to_turn_id).await;
            }
            zhuye_protocol::Op::Shutdown => {
                session_ops::handle_shutdown(&shared, &mut state, sub.id, &turn_tx).await;
                break;
            }
            zhuye_protocol::Op::Steer { priority, items } => {
                input::handle_steer(&shared, sub.id, &turn_tx, priority, items).await;
            }
            zhuye_protocol::Op::QuerySubagents { child_id } => {
                session_ops::handle_query_subagents(&shared, sub.id, &turn_tx, child_id).await;
            }
            zhuye_protocol::Op::StartSideChannel { agent, prompt } => {
                side_channel::handle_start_side_channel(&shared, sub.id, &turn_tx, agent, prompt)
                    .await;
            }
            zhuye_protocol::Op::CancelSideChannel { id } => {
                side_channel::handle_cancel_side_channel(&shared, id);
            }
            zhuye_protocol::Op::QuerySideChannels { id } => {
                side_channel::handle_query_side_channels(&shared, sub.id, &turn_tx, id).await;
            }
            zhuye_protocol::Op::KillBackgroundTask { task_id } => {
                session_ops::handle_kill_background_task(&shared, task_id);
            }
            zhuye_protocol::Op::ToolApproval { id, decision }
            | zhuye_protocol::Op::HookApproval { id, decision } => {
                approval_ops::handle_tool_or_hook_approval(&shared, id, decision).await;
            }
            ref op @ (zhuye_protocol::Op::EnterPlanMode { .. }
            | zhuye_protocol::Op::ExitPlanMode
            | zhuye_protocol::Op::PlanApproval { .. }) => {
                if !try_dispatch_plugin_op(
                    &shared,
                    &state,
                    &sub.id,
                    sub.source_command.as_deref(),
                    &turn_tx,
                    op,
                )
                .await
                {
                    emit_plugin_disabled_error(
                        &shared,
                        &sub.id,
                        &turn_tx,
                        "plan-mode",
                        op.discriminant(),
                    )
                    .await;
                }
            }
            zhuye_protocol::Op::SetEffort { effort } => {
                session_ops::handle_set_effort(&shared, effort);
            }
            zhuye_protocol::Op::AskUserQuestionResponse { id, answers } => {
                approval_ops::handle_ask_user_question_response(&shared, id, answers).await;
            }
            zhuye_protocol::Op::AskUserInputResponse { id, text } => {
                approval_ops::handle_ask_user_input_response(&shared, id, text).await;
            }
            zhuye_protocol::Op::McpElicitationResponse(response) => {
                approval_ops::handle_mcp_elicitation_response(&shared, response).await;
            }
            zhuye_protocol::Op::SetPermissionMode { mode } => {
                session_ops::handle_set_permission_mode(&shared, &state, &sub.id, &turn_tx, mode)
                    .await;
            }
            zhuye_protocol::Op::CyclePermissionMode => {
                session_ops::handle_cycle_permission_mode(&shared, &state).await;
            }
            ref op @ (zhuye_protocol::Op::EnterGoalMode { .. }
            | zhuye_protocol::Op::ExitGoalMode) => {
                if !try_dispatch_plugin_op(
                    &shared,
                    &state,
                    &sub.id,
                    sub.source_command.as_deref(),
                    &turn_tx,
                    op,
                )
                .await
                {
                    emit_plugin_disabled_error(
                        &shared,
                        &sub.id,
                        &turn_tx,
                        "goal-mode",
                        op.discriminant(),
                    )
                    .await;
                }
            }
            ref op @ zhuye_protocol::Op::PromptCommand { .. } => {
                if !try_dispatch_plugin_op(
                    &shared,
                    &state,
                    &sub.id,
                    sub.source_command.as_deref(),
                    &turn_tx,
                    op,
                )
                .await
                {
                    emit_plugin_disabled_error(
                        &shared,
                        &sub.id,
                        &turn_tx,
                        "smart-prompt",
                        op.discriminant(),
                    )
                    .await;
                }
            }
            zhuye_protocol::Op::RescanExtensions { skills, commands } => {
                prompt_ops::handle_rescan_extensions(&shared, sub.id, &turn_tx, skills, commands)
                    .await;
            }
            zhuye_protocol::Op::QueryGuardStats => {
                prompt_ops::handle_query_guard_stats(&shared, sub.id, &turn_tx).await;
            }
            zhuye_protocol::Op::QueryPlugins => {
                let cap = shared.cfg.plugin_capabilities_snapshot();
                let ev = Event::new(sub.id, zhuye_protocol::EventMsg::PluginState(cap));
                shared.emit_both(&turn_tx, ev).await;
            }
            zhuye_protocol::Op::RenameSession { title } => {
                session_ops::handle_rename_session(&shared, &mut state, sub.id, &turn_tx, title)
                    .await;
            }
            zhuye_protocol::Op::QueryPendingInteractions => {
                session_ops::handle_query_pending_interactions(
                    &shared, &mut state, sub.id, &turn_tx,
                )
                .await;
            }
            zhuye_protocol::Op::ForkAtTurn {
                to_turn_id,
                restore_files,
                label,
            } => {
                session_ops::handle_fork_at_turn(
                    &shared,
                    &state,
                    sub.id,
                    &turn_tx,
                    to_turn_id,
                    restore_files,
                    label,
                )
                .await;
            }
            ref op @ zhuye_protocol::Op::Custom {
                ref kind,
                ref payload,
            } => {
                let custom_key = format!("custom:{kind}");
                let matched_handler = {
                    let handlers = shared.cfg.plugin_op_handlers.read();
                    handlers
                        .get(&custom_key)
                        .or_else(|| handlers.get("custom"))
                        .cloned()
                };
                if let Some(handler) = matched_handler {
                    let op_ctx = zhuye_tools::extension::PluginOpContext {
                        sub_id: sub.id.clone(),
                        source_command: sub.source_command.clone(),
                        has_persisted_session: shared.has_persisted_session(&state),
                        turn_tx: turn_tx.clone(),
                        host: shared.host_bridge(),
                    };
                    if let Err(err) = handler.handle_op(op, &op_ctx).await {
                        let ev = Event::new(
                            &sub.id,
                            zhuye_protocol::EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "plugin_op_failed".into(),
                                message: err,
                                details: Some(serde_json::json!({
                                    "op": "custom",
                                    "kind": kind,
                                })),
                            }),
                        );
                        shared.emit_both(&turn_tx, ev).await;
                    }
                } else {
                    let ev = Event::new(
                        sub.id,
                        zhuye_protocol::EventMsg::Custom(zhuye_protocol::CustomEvent {
                            kind: kind.clone(),
                            payload: payload.clone(),
                        }),
                    );
                    shared.emit_both(&turn_tx, ev).await;
                }
            }
            // v1.3+ SDK:以下控制面 Op 由 `zhuye serve` 的 stdin 循环就地处理,正常不进 submission_loop。
            zhuye_protocol::Op::RegisterTools { .. }
            | zhuye_protocol::Op::ToolExecutionResponse { .. }
            | zhuye_protocol::Op::UnregisterTools { .. }
            | zhuye_protocol::Op::ToolExecutionOutputDelta { .. }
            | zhuye_protocol::Op::RegisterHooks { .. }
            | zhuye_protocol::Op::UnregisterHooks { .. }
            | zhuye_protocol::Op::HookInvocationResponse { .. }
            | zhuye_protocol::Op::SetPluginEnabled { .. }
            | zhuye_protocol::Op::UpdatePluginConfig { .. }
            | zhuye_protocol::Op::ReloadPlugins { .. }
            | zhuye_protocol::Op::RegisterPromptSection { .. }
            | zhuye_protocol::Op::UnregisterPromptSection { .. }
            | zhuye_protocol::Op::RegisterCommands { .. }
            | zhuye_protocol::Op::UnregisterCommands { .. } => {
                tracing::debug!(
                    op = sub.op.discriminant(),
                    "serve-local op reached core loop; ignored"
                );
            }
        }

        drop(turn_tx);
    }

    // v1.6:提交通道关闭(所有发送端 drop —— exec 进程收尾 / 客户端断开)
    // 时触发 SessionEnd。`Op::Shutdown` 路径已派发过则跳过,保证每会话
    // 恰好一次。注意此处在 loop 之外,`hook_engine` 仍存活。
    if !state.session_end_sent {
        let _ = shared
            .hook_engine
            .dispatch(&HookEvent::SessionEnd {
                session_id: shared.session_id,
                reason: "closed".into(),
            })
            .await;
    }
}

/// 计算自动续跑与后台唤醒应当沿用的有效 `ThreadSettingsOverrides`：
/// 在 `state.last_turn_settings` 基础上，优先采用实时会话固定的 `approval_policy`，并在缺失时回填 `sandbox_default`。
fn effective_continuation_settings(
    shared: &SessionShared,
    state: &LoopState,
) -> zhuye_protocol::ThreadSettingsOverrides {
    let mut settings = state.last_turn_settings.clone();
    if let Some(pinned) = shared.cfg.current_approval_policy() {
        settings.approval_policy = Some(pinned);
    }
    if settings.sandbox_policy.is_none() {
        settings.sandbox_policy = shared.cfg.sandbox_default.map(|on| {
            if on {
                zhuye_protocol::SandboxPolicy::OsSandbox
            } else {
                zhuye_protocol::SandboxPolicy::WorkspaceOnly
            }
        });
    }
    settings
}

/// 若扩展钩子 (`TurnSettled::ScheduleNextTurn` / `wake_turn`) 挂起了续跑指令且取消令牌未触发，弹出首条指令构造续跑 `Submission`。
fn take_scheduled_turn_submission(
    shared: &SessionShared,
    state: &LoopState,
    turn_wake_rx: &mut tokio::sync::watch::Receiver<u64>,
    workspace: Option<String>,
) -> Option<Submission> {
    let _ = turn_wake_rx.borrow_and_update();
    if shared.cfg.cancel.is_cancelled() {
        shared.pending_scheduled_turns.lock().clear();
        return None;
    }
    let directive = shared.pending_scheduled_turns.lock().pop_front()?;
    let settings = effective_continuation_settings(shared, state);
    Some(input::build_scheduled_turn_submission(
        directive, workspace, settings,
    ))
}

/// 尝试将控制面 `Op` 分发给已挂载的插件 `PluginOpHandler`；命中并处理完毕返回 `true`。
pub(super) async fn try_dispatch_plugin_op(
    shared: &SessionShared,
    state: &LoopState,
    sub_id: &str,
    source_command: Option<&str>,
    turn_tx: &mpsc::Sender<Event>,
    op: &zhuye_protocol::Op,
) -> bool {
    let handler = shared
        .cfg
        .plugin_op_handlers
        .read()
        .get(op.discriminant())
        .cloned();
    let Some(handler) = handler else {
        return false;
    };
    let op_ctx = zhuye_tools::extension::PluginOpContext {
        sub_id: sub_id.to_string(),
        source_command: source_command.map(str::to_string),
        has_persisted_session: shared.has_persisted_session(state),
        turn_tx: turn_tx.clone(),
        host: shared.host_bridge(),
    };
    if let Err(err) = handler.handle_op(op, &op_ctx).await {
        let ev = Event::new(
            sub_id,
            zhuye_protocol::EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "plugin_op_failed".into(),
                message: err,
                details: Some(serde_json::json!({
                    "op": op.discriminant(),
                    "handler_id": handler.handler_id(),
                })),
            }),
        );
        shared.emit_both(turn_tx, ev).await;
    }
    true
}

/// 当扩展对应的内嵌插件被禁用且无处理器接管时，返回结构化 `plugin_disabled` 错误事件。
pub(super) async fn emit_plugin_disabled_error(
    shared: &SessionShared,
    sub_id: &str,
    turn_tx: &mpsc::Sender<Event>,
    plugin_id: &str,
    op_kind: &str,
) {
    let ev = Event::new(
        sub_id,
        zhuye_protocol::EventMsg::Error(zhuye_protocol::ErrorEvent {
            code: "plugin_disabled".into(),
            message: format!("插件 `{plugin_id}` 未启用，无法处理 `{op_kind}` 控制指令"),
            details: Some(serde_json::json!({
                "plugin": plugin_id,
                "op": op_kind,
            })),
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// 将无独立消费端的事件通道统一转接到会话广播订阅者，并自动写入单调序号。
fn spawn_session_forwarder(
    mut rx: mpsc::Receiver<Event>,
    session_subs: &Arc<crate::session_io::SessionSubRegistry>,
    session_seq: &Arc<SessionSeq>,
) {
    let subs = Arc::clone(session_subs);
    let seq = Arc::clone(session_seq);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            fan_out_session(&subs, &seq, &ev);
        }
    });
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    /// 为各子模块单元测试按给定 [`AgentConfig`] 构造完全隔离的 `SessionShared` 与 `LoopState`。
    pub(super) fn new_harness_with(
        cfg: AgentConfig,
    ) -> (
        Arc<SessionShared>,
        LoopState,
        mpsc::Sender<Event>,
        mpsc::Receiver<Event>,
        mpsc::Receiver<Event>,
    ) {
        let tools = Arc::new(ToolRegistry::new());
        let hook_engine = Arc::new(HookEngine::new());
        let tools_queue = Arc::new(ToolExecutionQueue::with_defaults(
            Arc::clone(&tools),
            Arc::clone(&hook_engine),
            cfg.shared_tool_context(),
        ));
        let background_tasks = Arc::new(BackgroundTaskQueue::new());
        let bg_watch_policy = Arc::new(zhuye_tools::BackgroundWatchPolicy::default());
        let (turn_tx, turn_rx) = mpsc::channel(32);
        let (sub_ev_tx, sub_ev_rx) = mpsc::channel(32);
        let (serial_done_tx, _serial_done_rx) = mpsc::unbounded_channel();
        let todos_slot = cfg.todos_slot.clone();
        let approval_waiters = cfg.approval_context.waiters.clone();
        let question_waiters = cfg.approval_context.question_waiters.clone();
        let user_input_waiters = cfg.approval_context.user_input_waiters.clone();
        let session_allow = cfg.approval_context.session_allow.clone();
        let session_id = cfg.session_id.unwrap_or_default();
        let (turn_wake_tx, _turn_wake_rx) = tokio::sync::watch::channel(0u64);
        let base_max_concurrency = tools_queue.max_concurrency();
        let shared = Arc::new(SessionShared {
            cfg,
            registry: Arc::new(zhuye_llm::ModelRegistry::new()),
            tools,
            tools_queue,
            background_tasks,
            bg_watch_policy,
            hook_engine,
            approval_waiters,
            question_waiters,
            user_input_waiters,
            session_allow,
            poison_detector: Arc::new(Mutex::new(crate::poisoned::PoisonDetector::with_defaults())),
            steering_queue: Arc::new(Mutex::new(SteeringQueue::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            turn_concurrency_overrides: Arc::new(Mutex::new((
                base_max_concurrency,
                HashMap::new(),
            ))),
            approval_enabled: false,
            session_id,
            existing_session: false,
            turn_subs: Arc::new(Mutex::new(HashMap::new())),
            session_subs: {
                let reg = Arc::new(crate::session_io::SessionSubRegistry::new());
                reg.push_legacy(sub_ev_tx);
                reg
            },
            session_seq: Arc::new(SessionSeq::new(0)),
            serial_done_tx,
            pending_scheduled_turns: Arc::new(Mutex::new(VecDeque::new())),
            turn_wake_tx,
            persisted_session: Arc::new(AtomicBool::new(false)),
            suppress_auto_bg_wake: Arc::new(Mutex::new(false)),
            sub_tx: None,
        });
        let state = LoopState {
            todos_slot,
            todo_persistence: Arc::new(tokio::sync::Mutex::new(())),
            session_end_sent: false,
            session_emitted: false,
            session_workspace: None,
            serial_running: false,
            input_closed: false,
            pending: VecDeque::new(),
            serial_history: Arc::new(Mutex::new(Vec::new())),
            boot_hydration: None,
            has_resurrected_pending: false,
            resurrected_prompts_emitted: false,
            last_turn_settings: zhuye_protocol::ThreadSettingsOverrides::default(),
        };
        (shared, state, turn_tx, turn_rx, sub_ev_rx)
    }

    /// 默认配置下的子模块测试夹具快捷入口。
    pub(super) fn new_harness(
        workspace: impl Into<std::path::PathBuf>,
    ) -> (
        Arc<SessionShared>,
        LoopState,
        mpsc::Sender<Event>,
        mpsc::Receiver<Event>,
        mpsc::Receiver<Event>,
    ) {
        new_harness_with(AgentConfig::new("openai/gpt-4o", workspace))
    }
}
