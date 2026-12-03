//! `submission_loop` — 消费 `Submission`,通过 4 节点 `StateGraph` 驱动
//! turn,并发出事件。
//!
//! M2:把 M1 的内联 LLM 循环换成真正的 `StateGraph::run`,使用
//! `nodes::model_call` / `nodes::tool_exec` / `nodes::check_stop`。
//! M3:hook 通过 `HookEngine` 触发。
//! M4:`pre_loop` 在每次 model call 之前运行 compaction + memory +
//! skills + prompt builder;`NodeContext` 携带 M4 依赖。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zhuye_hooks::{HookContext, HookEngine, HookEvent};
use zhuye_llm::{ChatMessage, SharedModelRegistry};
use zhuye_protocol::{
    AbortReason, ContextCompactedEvent, ContextCompactedStrategy, ErrorEvent, Event, EventMsg,
    ExtensionsRescannedEvent, GuardStatsEvent, MessageRole, PermissionMode,
    PermissionModeChangedEvent, PlanApprovedEvent, PlanId, PlanReadyEvent, PlanRejectedEvent,
    PlanRequestEvent, ReasoningEffortMirror, RolloutRecord, RolloutRecorder,
    SessionConfiguredEvent, Submission, TokenCountEvent, TurnAbortedEvent, TurnCompleteEvent,
    TurnId, TurnStartedEvent, TurnStatus, UserInputItem,
};
use zhuye_tools::{
    ApprovalGate, ApprovalWaiters, AskUserInputWaiters, AskUserQuestionWaiters, PlanApprovalGate,
    ToolExecutionQueue, ToolRegistry, complete_approval, complete_ask_user_input,
    complete_ask_user_question,
};

use crate::background_tasks::{BackgroundTask, BackgroundTaskQueue, BackgroundTaskStatus};
use crate::config::{AgentConfig, M4Deps};
use crate::graph::StateGraph;
use crate::graph::state::AgentState;
use crate::steering_queue::{SteeringPriority, SteeringQueue};

/// 回合任务无论正常退出还是 panic,都通知调度器释放串行槽位。
struct SerialTurnFinished(mpsc::UnboundedSender<()>);

pub(crate) fn task_budget_snapshot(
    budget: &zhuye_llm::task_budget::TaskBudget,
    turn_id: TurnId,
) -> EventMsg {
    let snapshot = budget.snapshot();
    EventMsg::TaskBudgetSnapshot(zhuye_protocol::TaskBudgetSnapshotEvent {
        task_id: budget.id().to_string(),
        turn_id,
        estimated_tokens: snapshot.estimated_tokens,
        actual_tokens: snapshot.actual_tokens,
        reserved_tokens: snapshot.reserved_tokens,
        unknown_estimated_tokens: snapshot.unknown_estimated_tokens,
        unknown_calls: snapshot.unknown_calls,
        estimate_overrun_tokens: snapshot.estimate_overrun_tokens,
        dispatched_subagents: snapshot.dispatched_subagents,
    })
}

impl Drop for SerialTurnFinished {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

async fn abort_queued_turns(
    pending: &mut VecDeque<(Submission, mpsc::Sender<Event>)>,
    reason: AbortReason,
) {
    while let Some((sub, tx)) = pending.pop_front() {
        let _ = tx
            .send(Event::new(
                sub.id,
                EventMsg::TurnAborted(TurnAbortedEvent {
                    turn_id: TurnId::new(),
                    reason: reason.clone(),
                }),
            ))
            .await;
    }
}

fn poison_evidence(state: &AgentState, user_cancelled: bool) -> crate::poisoned::TurnEvidence {
    crate::poisoned::TurnEvidence {
        output_hash: crate::poisoned::output_blocks_fingerprint(&state.latest_content),
        tool_calls: state.turn_tool_calls,
        tool_errors: state.turn_tool_errors,
        tool_timeouts: state.turn_tool_timeouts,
        completed_with_outcome: state.completed_normally
            || state.budget_exceeded
            || state.hit_max_iterations
            || user_cancelled,
    }
}

#[cfg(test)]
mod poison_evidence_tests {
    use super::*;

    #[test]
    fn iteration_limit_and_user_cancellation_are_not_transport_failures() {
        let mut state = AgentState::default();
        assert!(!poison_evidence(&state, false).completed_with_outcome);
        assert!(poison_evidence(&state, true).completed_with_outcome);
        state.hit_max_iterations = true;
        assert!(poison_evidence(&state, false).completed_with_outcome);
    }
}

/// 传递给每个图节点的轻量 clone 的回合级上下文。
#[derive(Clone)]
pub struct NodeContext {
    pub turn_id: TurnId,
    /// M5:会话生命周期内稳定的线程 id。由 `submission_loop` 设置一次,
    /// 跨回合复用,让 rollout recorder 能用同一 session 标记每条记录。
    pub session_id: zhuye_protocol::ThreadId,
    /// 当前 turn 用的 model spec。v0.2.2 起改为 `Arc<RwLock<String>>`:
    /// 持 `AgentConfig.model` 的共享副本,`model_call` / `cache_break`
    /// 每次读最新值,使 `zhuye-exec` 热重载切换 model 时下一个 LLM
    /// 请求立刻走新 model。`Arc` clone 廉价、锁粒度仅 RwLock<String>。
    pub model: Arc<parking_lot::RwLock<String>>,
    /// v1.0 多 Provider 路由:角色 → spec slot 的路由策略。`model_call`
    /// 入口用 `policy.resolve(Role::Main)` 拿到 spec,失败时由
    /// `ModelRegistry::next_for` 在 pool 内自动切下一个 credential。
    pub policy: Arc<zhuye_llm::RoutingPolicy>,
    pub registry: SharedModelRegistry,
    pub hook_engine: Arc<HookEngine>,
    pub tools_queue: Arc<ToolExecutionQueue>,
    pub sub_id: String,
    pub cancel: CancellationToken,
    pub event_tx: mpsc::Sender<Event>,
    /// 本回合的初始消息(用户输入)。M4:在 `pre_loop` 末尾被
    /// state.messages 取代。
    pub messages: Vec<ChatMessage>,
    pub max_iterations: u32,
    /// M4 依赖。设为 Option 是为了让测试可以省略。
    pub m4: Option<M4Deps>,
    /// M5:从 `m4.recorder` 复制出的可选 recorder,让单个节点(尤其是
    /// `pre_loop`)能直接发 Compaction / Message 记录,而不必穿透 `m4`。
    pub recorder: Option<Arc<dyn RolloutRecorder>>,
    /// M6:回合级审批 gate。当 TUI / lib 客户端希望 `Prompt` 权限工具
    /// 需要确认时为 `Some`;headless `zhuye-exec` 式免确认执行时为 `None`。
    pub approval_gate: Option<Arc<ApprovalGate>>,
    /// v1.x S4:当前会话的 reasoning effort(`Low` / `Medium` / `High`)。
    /// `model_call` 在入口拍快照构造 `ChatRequest::thinking`;中途
    /// `/effort` 切换影响下一轮而非当前轮。
    pub effort: Arc<parking_lot::RwLock<ReasoningEffortMirror>>,
    /// v1.2 P1-12:会话级累计 token 用量(跨 turn 累加)。`model_call`
    /// 每次调用后累加 `_usage`;预算检查与 `get_context_remaining` 工具读它。
    pub session_usage: Arc<parking_lot::RwLock<zhuye_protocol::TokenUsage>>,
    /// v1.2 P1-12:会话级 token 预算硬上限(共享句柄,与 `AgentConfig`
    /// 同一把 RwLock,让热重载贯穿)。`None` = 仅靠 `max_iterations`;
    /// `Some(n)` = 累计 `total_tokens >= n` 时 `model_call` 提前返回 `None`。
    pub token_budget: Arc<parking_lot::RwLock<Option<u64>>>,
    /// v1.2 P1-12(已有-B):`/compact` 强制标志共享句柄。`Op::Compact` 置
    /// `true`,`pre_loop` 读 + 清零,据此强制运行 compactor(无视阈值)。
    pub force_compact_next: Arc<parking_lot::RwLock<bool>>,
    /// v1.2 P1:本地 Langfuse 式日志 sink。`None` = telemetry 关闭;
    /// `Some` = `model_call` / `tool_exec` / turn 开始结束都写 trace 事件
    /// 与 model-io 记录到 `~/.zhuye/traces/`。turn 级 span 由
    /// `submission_loop` 的 `enter_turn` guard 自动管理(RAII)。
    pub telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    /// v1.2 P1:目标模式 controller。`None` = 未激活;turn 结束后
    /// submission_loop 调 `on_turn_end` 自校验 + 续作。
    pub goal: Arc<parking_lot::RwLock<Option<Arc<zhuye_goal::GoalController>>>>,
    /// 会话级「当前 todo 清单」槽(渲染好的紧凑文本)—— 见
    /// `AgentConfig::todos_slot`。`tool_exec` 写,`pre_loop` 读并注入。
    pub todos_slot: Arc<parking_lot::RwLock<Option<String>>>,
    /// 在同一会话中串行持久化待办更新与压缩快照。
    pub todo_persistence: Arc<tokio::sync::Mutex<()>>,
    /// v1.x Plan mode:共享的 `PlanApprovalGate`,供 `tool_exec` 在
    /// LLM 调用 `EnterPlanModeTool` / `ExitPlanModeTool` 后直接注册
    /// waiter 并通过 `dispatch_plan_request` / `dispatch_plan_ready`
    /// 发出 `PlanRequest` / `PlanReady` 事件。`None` 表示未启用
    /// (测试 / 旧调用方),`tool_exec` 看到 `None` 会走 no-op 路径
    /// —— 仅记录 `ToolCallEnd`,不触发 plan mode 切换。
    pub plan_approval_gate: Option<Arc<PlanApprovalGate>>,
    /// v1.x Plan mode:session-wide subscriber channel。`tool_exec` 在
    /// 合成 plan mode 事件后,经 `fan_out_session` 同步广播给所有
    /// 会话级订阅者(TUI 多 tab / 持久化层 / 外接 dashboard)。
    /// `None` 表示无订阅者,跳过 fan_out。
    pub plan_session_subs: Option<Arc<Mutex<Vec<mpsc::Sender<Event>>>>>,
    /// v1.12:会话扇出序号计数器。`tool_exec` 的 plan dispatch 经
    /// `fan_out_session` 广播时用它赋号,保证 plan 事件与主循环事件
    /// 共享同一单调序列。`None`(测试 / 旧构造方)时 dispatch 用
    /// 模块级 fallback 计数器(仅保证 API 兼容,序号不参与跨流判定)。
    pub session_seq: Option<Arc<SessionSeq>>,
    /// v1.4 A2:会话级转向队列句柄。`pre_loop` 在每次(含 ToolExec 回环)
    /// 入口收割其中的 Now / Attachment 消息并注入 `state.messages` 尾部,
    /// 实现「回合中途边跑边改需求」—— 此前转向只在下一个 turn 边界
    /// 合并,正在跑的回合无法收到补充指示。`None`(测试 / 旧构造方)=
    /// 跳过收割,行为不变。
    pub steering_queue: Option<Arc<Mutex<SteeringQueue>>>,
    /// 在飞异步子代理登记表(与工具侧 `ToolContext.pending_subagents`
    /// 同一份 `Arc`)。
    ///
    /// `check_stop` 在回合收尾前查它:有在飞子代理说明模型其实还没拿到
    /// 结果,回合应**挂起等待**而不是结束;子代理终结后把结果注入上下文
    /// 并回到 `PreLoop` 续跑本轮。`None`(测试 / 旧构造方)= 无异步子代理
    /// 能力,`check_stop` 行为与旧版一致。
    pub pending_subagents: Option<Arc<zhuye_tools::PendingSubagentRegistry>>,
    /// v1.5 R1:OS 沙箱覆盖(`ThreadSettingsOverrides.sandbox_policy` 每
    /// turn 下发)。`tool_exec` 经 ToolEventForwarder 透传给队列 →
    /// `ToolContext.os_sandbox` → BashTool。`None` = 跟随 env。
    pub sandbox_override: Option<bool>,
    /// v1.x Plan mode:共享 `AgentConfig`(整个 `cfg.clone()` —— 大部分字段是
    /// `Arc<RwLock<…>>`,clone 廉价)。`tool_exec` 在 dispatch plan
    /// 模式事件时通过它转发给 `spawn_plan_approval_waiter`,让审批
    /// 决策能真正翻转会话级 `permission_mode` 槽(否则会写到临时
    /// cfg 上,session 看不到)。
    pub cfg: AgentConfig,
}

fn format_background_task_items(tasks: Vec<BackgroundTask>) -> Vec<UserInputItem> {
    tasks
        .into_iter()
        .filter_map(|task| {
            let body = task.result?;
            let status_word = match task.status {
                BackgroundTaskStatus::Failed => "failed",
                _ => "completed",
            };
            let exit_note = task
                .exit_code
                .map_or_default(|code| format!(" exit_code={code}"));
            Some(UserInputItem::Text {
                text: format!(
                    "<system-reminder>[background task {} ({}) {}{}]\ncmd: {}\n{}</system-reminder>",
                    task.id, task.kind, status_word, exit_note, task.payload, body
                ),
            })
        })
        .collect()
}

fn build_background_wake_submission(
    tasks: Vec<BackgroundTask>,
    workspace: Option<String>,
) -> Option<Submission> {
    let items = format_background_task_items(tasks);
    if items.is_empty() {
        return None;
    }
    Some(Submission {
        id: format!("bg-wake-{}", uuid::Uuid::new_v4()),
        op: zhuye_protocol::Op::UserInput {
            items,
            thread_settings: zhuye_protocol::ThreadSettingsOverrides::default(),
        },
        trace: None,
        source_command: Some("__background_task__".to_string()),
        workspace,
        client_user_message_id: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn submission_loop(
    mut sub_rx: mpsc::Receiver<Submission>,
    turn_subs: Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    cfg: AgentConfig,
    registry: SharedModelRegistry,
    // F01:`Op::QueryGuardStats` 从这里取裁决统计快照(此前未用,
    // 下划线前缀转正)。
    tools: Arc<ToolRegistry>,
    tools_queue: Arc<ToolExecutionQueue>,
    background_tasks: Arc<BackgroundTaskQueue>,
    bg_watch_policy: Arc<zhuye_tools::BackgroundWatchPolicy>,
) {
    // Hook engine 由 `tools_queue` 持有(M6)。此处不构造它;
    // queue 提供 `register_hook` 供调用方扩展。
    let hook_engine = tools_queue.hook_engine().clone();

    // M6:会话级审批状态。waiters map 被所有回合级 gate 共享,让
    // request_id(uuid)能直接路由,无需定位原始 gate。session_allow 集合
    // 让 ApproveForSession 决策跨回合持续生效。
    let approval_waiters: ApprovalWaiters = cfg.approval_context.waiters.clone();
    // v1.1.0 P1 #14:session-wide ask-user-question waiters。同 `approval_waiters`
    // 模式 —— per-turn gate 通过 `with_state(..., Some(qw.clone()))` 共享引用,
    // `Op::AskUserQuestionResponse` 进来时由 `complete_ask_user_question` 全局
    // 路由,不需要找原始 gate。
    let question_waiters: AskUserQuestionWaiters = cfg.approval_context.question_waiters.clone();
    let user_input_waiters: AskUserInputWaiters = cfg.approval_context.user_input_waiters.clone();
    let session_allow = cfg.approval_context.session_allow.clone();
    // v1.9 C3:会话级中毒检测器(submission_loop 即会话作用域)。
    // turn 结束时喂证据;判定中毒 → 向客户端发带 `session_poisoned`
    // code 的 Error 事件,宿主据此退役本会话(新开会话迁移 notes/memory)。
    let poison_detector = Arc::new(Mutex::new(crate::poisoned::PoisonDetector::with_defaults()));
    // v1.x Plan mode:全局 `PlanApprovalGate` 持有所有 pending plan 切换
    // 请求的 oneshot。`Op::EnterPlanMode` / `Op::ExitPlanMode` 注册 waiter
    // 然后 emit `PlanRequest` / `PlanReady` 等待 TUI 回执;`Op::PlanApproval`
    // 投递决策后由 `complete_plan_approval` 唤醒 waiter。
    // 包裹在 `Arc` 内,让 `tool_exec` 节点(`NodeContext`)可以共享同一份
    // gate 状态(原 `PlanApprovalGate` 不实现 `Clone`)。
    // v1.12:注入会话级挂起交互注册表,plan 审批进入
    // `pending_interactions()` 查询面(与工具审批同表)。
    let plan_approval_gate = Arc::new(
        PlanApprovalGate::new().with_pending_registry(cfg.approval_context.pending.clone()),
    );
    // P2:session 级 steering 队列与后台任务注入队列。
    let steering_queue = Arc::new(Mutex::new(SteeringQueue::new()));
    // v1.4 A1:在飞回合表 —— turn 级取消令牌的登记处。每个 UserInput
    // turn spawn 前登记(turn_id → 从会话令牌派生的 child_token),
    // turn 任务退出时注销。`Op::Interrupt`(不带 child_id)对表中所有
    // 令牌执行 cancel,让正在 `graph.run()` 里跑的 turn 真正停下来
    // (模型流 / bash 击杀 / 审批等待都监听该令牌)—— 此前 Interrupt
    // 只发事件不取消,正在跑的 turn 打不断。会话级 `Op::Shutdown` 走
    // `cfg.cancel.cancel()`(父令牌),级联所有 child_token,不经本表。
    let active_turns: Arc<Mutex<HashMap<TurnId, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    // 是否安装回合级 ApprovalGate。M6 v0:通过 `AgentConfig.approvals`
    // 标志(由 TUI / lib facade 设置)或 `ZHUYE_APPROVALS=1` 环境变量
    // 显式开启。headless `zhuye-exec` 保持关闭,让既有 JSONL 路径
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
    let session_id = cfg.session_id.unwrap_or_default();
    let mut existing_session = false;
    let mut todos_slot = cfg.todos_slot.clone();
    let mut todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
    if let Some(recorder) = cfg.m4.as_ref().and_then(|m| m.recorder.clone())
        && cfg.session_id.is_some()
        && let Ok(records) = recorder.replay(session_id).await
    {
        crate::resume::restore_tainted_sources(&records, &cfg.provenance_tracker);
        if cfg.dynamic_context
            && let Some(checklist) = crate::resume::latest_dynamic_checklist(&records)
        {
            *todos_slot.write() = Some(checklist);
        }
        existing_session = records
            .iter()
            .any(|record| matches!(record, RolloutRecord::SessionMeta { .. }));
        let has_prompt_override = cfg.prompt_selection.read().is_some();
        if !has_prompt_override
            && let Some(selection) = records.iter().rev().find_map(|record| match record {
                RolloutRecord::PromptSelectionChanged { selection } => Some(selection.clone()),
                _ => None,
            })
        {
            *cfg.prompt_selection.write() = selection;
        }
    }
    let _ = hook_engine
        .dispatch(&HookEvent::SessionStart {
            session_id,
            config: serde_json::json!({ "model": cfg.current_model() }),
        })
        .await;
    // v1.6:SessionEnd 是否已派发。`Op::Shutdown` 与提交通道关闭两条
    // 退出路径互斥触发,保证每个会话恰好一次(与 SessionStart 配对)。
    let mut session_end_sent = false;

    let mut session_emitted = false;
    // v1.12:会话扇出序号计数器(从 1 起单调递增)。会话扇出出口
    // (`fan_out_session` / `fan_out_session_reliable`)统一 stamp,客户端
    // 据此检测缺口;per-turn 专属流不赋号(`seq = 0`)。`Arc` 包装以便
    // 进入 spawn 的转发任务 / plan waiter。
    let session_seq = Arc::new(SessionSeq::new(0));
    // v1.x 保温:开启时挂事件出口 —— forwarder 把调度器的
    // `CacheWarming` 事件 stamp seq 后扇出到 session 订阅者
    // (与 side-channel 转发任务同形;channel 满则 try_send 丢帧,
    // 可观测性事件不阻塞引擎)。
    if cfg.cache_warming.settings().enabled {
        let (warm_tx, mut warm_rx) = mpsc::channel::<Event>(32);
        cfg.cache_warming.set_event_tx(warm_tx);
        let warm_subs = Arc::clone(&session_subs);
        let warm_seq = Arc::clone(&session_seq);
        tokio::spawn(async move {
            while let Some(ev) = warm_rx.recv().await {
                fan_out_session(&warm_subs, &warm_seq, &ev);
            }
        });
    }
    // 后台进程实时状态转发：将 Running/Completed/Failed/Killed 事件经会话扇出推送至客户端。
    {
        let (bg_ev_tx, mut bg_ev_rx) = mpsc::channel::<Event>(64);
        background_tasks.set_event_tx(bg_ev_tx);
        let bg_subs = Arc::clone(&session_subs);
        let bg_seq = Arc::clone(&session_seq);
        tokio::spawn(async move {
            while let Some(ev) = bg_ev_rx.recv().await {
                fan_out_session(&bg_subs, &bg_seq, &ev);
            }
        });
    }
    let mut bg_watch_rx = background_tasks.subscribe();
    // v1.x:从首条 Submission(通常是首条 UserInput)携带的 `workspace`
    // 字段捕获。GUI 主动注入当前激活工作区;CLI / 测试场景不指定 →
    // 后续 `cfg.current_workspace()` 作为回退。捕获后保持不变,即使
    // `set_workspace` 后续切换工作区也不影响已归属 session。
    let mut session_workspace: Option<String> = None;
    let (serial_done_tx, mut serial_done_rx) = mpsc::unbounded_channel();
    let mut serial_running = false;
    let mut input_closed = false;
    let mut pending: VecDeque<(Submission, mpsc::Sender<Event>)> = VecDeque::new();
    // 无 recorder 时也要保留上一轮的上下文;只有显式串行模式读写此槽。
    let mut serial_history: Arc<Mutex<Vec<ChatMessage>>> = Arc::new(Mutex::new(Vec::new()));
    loop {
        let queued = if cfg.serial_turns && !serial_running {
            pending.pop_front()
        } else {
            None
        };
        let (mut sub, queued_tx) = if let Some((sub, tx)) = queued {
            (sub, Some(tx))
        } else {
            if input_closed && !serial_running {
                break;
            }
            if !input_closed
                && !serial_running
                && active_turns.lock().is_empty()
                && bg_watch_policy.auto_wake_on_finish()
                && background_tasks.has_undelivered_finished(bg_watch_policy.include_failed())
            {
                let _ = bg_watch_rx.borrow_and_update();
                let drained =
                    background_tasks.drain_undelivered_finished(bg_watch_policy.include_failed());
                if let Some(wake_sub) =
                    build_background_wake_submission(drained, session_workspace.clone())
                {
                    (wake_sub, None)
                } else {
                    continue;
                }
            } else {
                tokio::select! {
                    done = serial_done_rx.recv(), if serial_running => {
                        if done.is_some() { serial_running = false; }
                        continue;
                    }
                    sub = sub_rx.recv(), if !input_closed => match sub {
                        Some(sub) => (sub, None),
                        None => { input_closed = true; continue; }
                    },
                    changed = bg_watch_rx.changed(), if !input_closed && !serial_running => {
                        if changed.is_err()
                            || !active_turns.lock().is_empty()
                            || !bg_watch_policy.auto_wake_on_finish()
                        {
                            continue;
                        }
                        let drained = background_tasks
                            .drain_undelivered_finished(bg_watch_policy.include_failed());
                        if let Some(wake_sub) =
                            build_background_wake_submission(drained, session_workspace.clone())
                        {
                            (wake_sub, None)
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
        let turn_tx = match queued_tx.or_else(|| turn_subs.lock().remove(&sub.id)) {
            Some(tx) => tx,
            None => {
                let (tx, mut rx) = mpsc::channel::<Event>(64);
                let session_subs = Arc::clone(&session_subs);
                let forwarder_seq = Arc::clone(&session_seq);
                tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        fan_out_session(&session_subs, &forwarder_seq, &event);
                    }
                });
                tx
            }
        };

        // 首条 Submission(无论 op 类型)就锁定 workspace —— 之后即使
        // 切 workspace 也不影响该 session 的归属。
        if session_workspace.is_none() {
            session_workspace = sub.workspace.clone();
        }

        // 问答是解除当前回合阻塞的控制信号,必须在新输入入队前分流。
        if let zhuye_protocol::Op::UserInput { items, .. } = &mut sub.op {
            let mut rest = Vec::new();
            let mut answered = false;
            for item in std::mem::take(items) {
                if let UserInputItem::QuestionAnswer {
                    request_id,
                    answers,
                } = item
                {
                    answered = true;
                    let mut resolved =
                        complete_ask_user_question(&question_waiters, &request_id, answers.clone());
                    if !resolved && let Some(driver) = cfg.side_channel_driver.as_ref() {
                        resolved = driver.resolve_question(&request_id, answers).await;
                    }
                    if !resolved {
                        tracing::debug!(request_id = %request_id, "inline question_answer arrived but no waiter; dropping");
                    }
                } else {
                    rest.push(item);
                }
            }
            *items = rest;
            if cfg.serial_turns && answered && items.is_empty() {
                continue;
            }
            if cfg.serial_turns && serial_running {
                pending.push_back((sub, turn_tx));
                continue;
            }
        }

        match sub.op {
            zhuye_protocol::Op::UserInput {
                items,
                thread_settings,
            } => {
                // v1.x 保温:新请求即将到来 → 取消在飞保温任务(真实请求
                // 会刷新缓存,重放已无意义)。候选槽保留,代际兜底。
                cfg.cache_warming.cancel_active();
                // v1.3 analytics:一个 turn 一个根 span,涵盖 pre_loop →
                // model_call → tool_exec → check_stop 全程,OTLP 后端
                // 看到的是嵌套 span 而非离散事件。
                let turn_span = tracing::info_span!(
                    "agent.turn",
                    sub_id = %sub.id,
                );
                let _turn_enter = turn_span.enter();
                // P2:合并 steering 队列中的 NOW / ATTACHMENT 消息。
                let mut merged_items = items;
                {
                    let mut sq = steering_queue.lock();
                    for msg in sq.drain_all() {
                        merged_items.extend(msg.items);
                    }
                }
                // P2:注入未投递的已完成/失败后台任务结果(作为 system 风格文本块)。
                merged_items.extend(format_background_task_items(
                    background_tasks.drain_undelivered_finished(bg_watch_policy.include_failed()),
                ));

                if !session_emitted {
                    let mut sc = SessionConfiguredEvent::new(
                        cfg.current_model(),
                        provider_of(&cfg.current_model()),
                    );
                    // v1.x:覆盖 `new()` 内部生成的随机 id,统一为 loop 的
                    // session_id —— 保证 SessionConfigured.session_id 与
                    // recorder 文件名 / SessionMeta.session_id 三者一致
                    // (GUI 按路由 id 预分配 session,依赖此一致性)。
                    sc.session_id = session_id;
                    // v1.x:填入模型上下文窗口(供 TUI 上下文用量条做分母)。
                    // 级联:config.toml `[context_windows]` per-model 覆盖表(优先)
                    // → 内置 `context_window_for` 静态回退表 → None。
                    // 让用户能为新/私端模型直接配窗口,无需改代码 + 重新编译。
                    // v1.10 功能3:覆盖查询改为归一化匹配(去 provider 前缀 /
                    // tag、小写、前缀兜底),且覆盖表已合并
                    // `[model].context_window`(exec bootstrap 装配)。
                    // 注意:RwLock guard 不是 Send,先把值拷出来再 await。
                    let override_hit = cfg.context_window_override_for(&sc.model);
                    sc.context_window_size =
                        override_hit.or_else(|| zhuye_llm::context_window_for(&sc.model));
                    // v1.2 P1-12:同步写入共享句柄,让 `get_context_remaining`
                    // 工具读到同一值(热重载切 model 后此处刷新)。
                    *cfg.context_window_size.write() = sc.context_window_size;
                    let ev = Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        EventMsg::SessionConfigured(sc),
                    );
                    let _ = turn_tx.send(ev.clone()).await;
                    fan_out_session(&session_subs, &session_seq, &ev);
                    // M5:把会话头部持久化到 rollout recorder。
                    // v1.x:workspace 字段 —— 首条 Submission 携带的
                    // `workspace` 优先,否则回退到 `cfg.current_workspace()`
                    // 解析出的字符串(由 `set_workspace` 后台管理)。
                    if let Some(rec) = cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
                        let ws = session_workspace
                            .clone()
                            .or_else(|| cfg.current_workspace().to_str().map(|s| s.to_string()));
                        let _ = rec
                            .record(RolloutRecord::SessionMeta {
                                parent_session_id: None,
                                session_id,
                                model: cfg.current_model(),
                                started_at: chrono::Utc::now(),
                                workspace: ws,
                            })
                            .await;
                        let selection = cfg.prompt_selection.read().clone();
                        let _ = rec
                            .record(RolloutRecord::PromptSelectionChanged { selection })
                            .await;
                    }
                    session_emitted = true;
                    // v1.11 基建#11:初始权限模式通告 —— 会话以非 Auto 模式
                    // 启动(`--plan-mode` → Plan / `--full-auto` → Bubble)时,
                    // 在 SessionConfigured 之后发一条 `PermissionModeChanged`
                    // 全局事件,让客户端(TUI / GUI / SDK)能感知并展示当前
                    // 模式。此前初始模式只在引擎内部生效,客户端无从得知
                    // 「会话正处于完全托管 / Plan 模式」。仅通告一次
                    // (session_emitted 分支天然只进一次);from 固定 Auto
                    // (未通告前的客户端缺省认知)。
                    let initial_mode = cfg.permission_mode();
                    if initial_mode != zhuye_protocol::PermissionMode::Auto {
                        let ev = Event::new(
                            zhuye_protocol::EVENT_ID_NONE,
                            EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                                from: zhuye_protocol::PermissionMode::Auto,
                                to: initial_mode,
                            }),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                        // v1.x 修复:初始模式通告**同步落盘**。首条消息前经
                        // `Op::SetPermissionMode` 切的模式因「SessionMeta 未写
                        // 不落盘」守卫被跳过,这里在 SessionMeta 之后补记,
                        // 保证 `--resume` / GUI bind 仍能从最后一条
                        // PermissionModeChanged 还原权限模式。
                        persist_rollout_best_effort(&cfg, || {
                            RolloutRecord::PermissionModeChanged {
                                from: zhuye_protocol::PermissionMode::Auto,
                                to: initial_mode,
                                at: chrono::Utc::now(),
                            }
                        });
                        tracing::info!(
                            mode = ?initial_mode,
                            "session starts in non-default permission mode; announced"
                        );
                    }
                }
                // 共享 `cfg.model` 的 Arc 副本,让后续 graph 节点的每次
                // LLM 调用都读最新值(配合热重载)。`thread_settings.model`
                // 仍是 String,这里做一次 String→Arc<RwLock> 适配。
                let model: Arc<parking_lot::RwLock<String>> = thread_settings.model.map_or_else(
                    || Arc::clone(&cfg.model),
                    |s| Arc::new(parking_lot::RwLock::new(s)),
                );
                // review 修复:turn 用 session cancel 的**子令牌** —— 此前
                // 直接共享 cfg.cancel,`Op::Interrupt` 无法只取消当前 turn
                // (cancel session 令牌会连整个会话一起杀)。子令牌继承父级
                // (Shutdown 仍生效),`Op::Interrupt` 只 cancel 子令牌。
                let cancel = cfg.cancel.child_token();
                let sub_id = sub.id.clone();
                let turn_id = TurnId::new();
                // v1.4 A1:派生本回合专属 child_token —— 会话级取消
                // (`Op::Shutdown`)经父令牌自动级联,而 `Op::Interrupt`
                // 只取消本回合令牌,粒度从「会话」细化到「回合」。
                // 登记进在飞回合表供 Interrupt 路由;turn 任务退出时注销。
                let turn_cancel = cancel.child_token();
                active_turns.lock().insert(turn_id, turn_cancel.clone());
                let _ = turn_tx
                    .send(Event::new(
                        sub_id.clone(),
                        EventMsg::TurnStarted(TurnStartedEvent {
                            turn_id,
                            user_message_id: Some(uuid::Uuid::new_v4().to_string()),
                        }),
                    ))
                    .await;

                let serial_guard = cfg.serial_turns.then(|| {
                    serial_running = true;
                    SerialTurnFinished(serial_done_tx.clone())
                });
                let cfg_turn = cfg.clone();
                let hook_engine_turn = hook_engine.clone();
                let registry_turn = registry.clone();
                let tools_queue_turn = tools_queue.clone();
                let turn_tx_clone = turn_tx.clone();
                let sub_id_clone = sub_id.clone();
                let cfg_goal_clone = cfg.goal.read().clone();
                let steering_queue_clone = steering_queue.clone();
                let poison_detector_clone = poison_detector.clone();
                let cfg_telemetry_clone = cfg.telemetry.clone();
                let status_slot = cfg.subagent_status.clone();
                let turn_cancel_clone = turn_cancel.clone();
                let session_cancel_clone = cfg.cancel.clone();
                let active_turns_clone = active_turns.clone();
                let warming_clone = cfg.cache_warming.clone();
                let cfg_ledger = cfg.clone();
                let pending_subagents = cfg.pending_subagents.clone();
                let telemetry_sink = cfg.telemetry.clone();
                let approval_waiters_turn = approval_waiters.clone();
                let session_allow_turn = session_allow.clone();
                let question_waiters_turn = question_waiters.clone();
                let user_input_waiters_turn = user_input_waiters.clone();
                let todos_slot_turn = todos_slot.clone();
                let todo_persistence_turn = todo_persistence.clone();
                let plan_approval_gate_turn = plan_approval_gate.clone();
                let session_subs_turn = session_subs.clone();
                let session_seq_turn = Arc::clone(&session_seq);
                let inherited_budget = cfg.inherited_task_budget_slot.as_ref().map_or_else(
                    || cfg.inherited_task_budget.clone(),
                    |slot| slot.read().clone(),
                );
                let task_budget = inherited_budget.or_else(|| {
                    cfg.task_budget_limits
                        .clone()
                        .map(zhuye_llm::task_budget::TaskBudget::new)
                });
                let serial_history_clone = serial_history.clone();
                let background_tasks_turn = background_tasks.clone();

                // 修复原因/依据(L87):此前 `UserPromptSubmit` 与 rollout replay 在 `submission_loop`
                // 主循环同步 `.await`,缓慢或阻塞的 user-prompt hook 会卡死整个接收循环,导致
                // `Op::Interrupt` / `Op::Shutdown` / 审批回执全量失效;统一迁入 spawned 回合任务并
                // 通过 `tokio::select!` 响应 `turn_cancel`,确保随时可中断。
                tokio::spawn(async move {
                    let _serial_guard = serial_guard;
                    let mut merged_items = merged_items;

                    // v1.5 E1:UserPromptSubmit hook —— prompt 进模型前的最后一道关卡。
                    {
                        let hook_ctx = HookContext {
                            session_id,
                            turn_id,
                            workspace: cfg_turn.current_workspace(),
                            permission_mode: cfg_turn.permission_mode(),
                            approval_policy: thread_settings.approval_policy,
                        };
                        let prompt_text = merged_items
                            .iter()
                            .filter_map(|i| match i {
                                UserInputItem::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let prompt_event = HookEvent::UserPromptSubmit {
                            text: prompt_text,
                            ctx: hook_ctx.clone(),
                        };
                        let decision = tokio::select! {
                                biased;
                                _ = turn_cancel_clone.cancelled() => {
                                    hook_engine_turn.rollback_prompt_submit(&hook_ctx);
                                    active_turns_clone.lock().remove(&turn_id);
                        background_tasks_turn.notify_signal();
                                    let reason = if session_cancel_clone.is_cancelled() {
                                        AbortReason::Shutdown
                                    } else {
                                        AbortReason::UserInterrupt
                                    };
                                    let _ = turn_tx_clone
                                        .send(Event::new(
                                            sub_id_clone.clone(),
                                            EventMsg::TurnAborted(TurnAbortedEvent { turn_id, reason }),
                                        ))
                                        .await;
                                    return;
                                }
                                d = hook_engine_turn.dispatch(&prompt_event) => d,
                            };
                        if turn_cancel_clone.is_cancelled() {
                            hook_engine_turn.rollback_prompt_submit(&hook_ctx);
                            active_turns_clone.lock().remove(&turn_id);
                            background_tasks_turn.notify_signal();
                            let reason = if session_cancel_clone.is_cancelled() {
                                AbortReason::Shutdown
                            } else {
                                AbortReason::UserInterrupt
                            };
                            let _ = turn_tx_clone
                                .send(Event::new(
                                    sub_id_clone.clone(),
                                    EventMsg::TurnAborted(TurnAbortedEvent { turn_id, reason }),
                                ))
                                .await;
                            return;
                        }
                        let resolved = decision.resolve();
                        if let Some(reason) = resolved.deny_reason {
                            tracing::info!(reason = %reason, "UserPromptSubmit denied; rejecting turn");
                            active_turns_clone.lock().remove(&turn_id);
                            background_tasks_turn.notify_signal();
                            let _ = turn_tx_clone
                                .send(Event::new(
                                    sub_id_clone.clone(),
                                    EventMsg::Error(zhuye_protocol::ErrorEvent {
                                        message: format!("prompt rejected by hook: {reason}"),
                                        code: "prompt_rejected".into(),
                                        details: Some(serde_json::json!({ "reason": reason })),
                                    }),
                                ))
                                .await;
                            let _ = turn_tx_clone
                                .send(Event::new(
                                    sub_id_clone.clone(),
                                    EventMsg::TurnAborted(TurnAbortedEvent {
                                        turn_id,
                                        reason: AbortReason::Error {
                                            code: "prompt_rejected".into(),
                                            message: reason,
                                        },
                                    }),
                                ))
                                .await;
                            return; // 跳过本回合:不落盘、不进模型。
                        }
                        if !resolved.injected.is_empty() {
                            let guidance = resolved
                                .injected
                                .iter()
                                .map(|m| m.content.as_str())
                                .collect::<Vec<_>>()
                                .join("\n");
                            merged_items.push(UserInputItem::Text {
                                text: format!("<system-reminder>{guidance}</system-reminder>"),
                            });
                        }
                    }

                    // 崩溃后记录的开始项可能已经产生副作用。通知宿主并把同一
                    // 事实写入本轮输入,避免模型在看不到原调用时盲目重试。
                    let uncertain = std::mem::take(&mut *cfg_turn.recovered_tool_executions.lock());
                    if !uncertain.is_empty() {
                        for item in &uncertain {
                            let _ = turn_tx_clone
                                .send(Event::new(
                                    sub_id_clone.clone(),
                                    EventMsg::ToolExecutionUncertain(item.clone()),
                                ))
                                .await;
                        }
                        let details = serde_json::to_string(&uncertain).unwrap_or_default();
                        merged_items.push(UserInputItem::Text {
                            text: format!(
                                "<system-reminder>以下工具执行结果未知,可能已产生副作用;请先核实,不要自动重试。记录为数据:{details}</system-reminder>"
                            ),
                        });
                    }

                    let messages =
                        user_input_items_to_messages(merged_items, &cfg_turn.current_workspace());

                    let mut replay_record_count = None;
                    let mut last_message_turn_id = None;
                    let retained_history = cfg_turn
                        .in_memory_history_authoritative
                        .then(|| serial_history_clone.lock().clone())
                        .filter(|history| !history.is_empty());
                    let base: Vec<ChatMessage> = if let Some(history) = retained_history {
                        history
                    } else if let Some(rec) = cfg_turn.m4.as_ref().and_then(|m| m.recorder.clone())
                    {
                        match rec.replay(session_id).await {
                            Ok(records) => {
                                replay_record_count = Some(records.len());
                                last_message_turn_id = records.iter().rev().find_map(|record| {
                                    if let RolloutRecord::Message { turn_id, .. } = record {
                                        Some(*turn_id)
                                    } else {
                                        None
                                    }
                                });
                                let mut base = crate::resume::records_to_preload(&records);
                                if base.is_empty() {
                                    base = std::mem::take(&mut *cfg_turn.preload_messages.write());
                                }
                                base
                            }
                            Err(e) => {
                                tracing::warn!("rollout replay 回填失败,退化为无历史轮: {e:#}");
                                if cfg_turn.serial_turns {
                                    serial_history_clone.lock().clone()
                                } else {
                                    Vec::new()
                                }
                            }
                        }
                    } else {
                        let history = serial_history_clone.lock().clone();
                        if cfg_turn.serial_turns && !history.is_empty() {
                            history
                        } else {
                            std::mem::take(&mut *cfg_turn.preload_messages.write())
                        }
                    };

                    if let Some(rec) = cfg_turn.m4.as_ref().and_then(|m| m.recorder.clone()) {
                        let _ = rec
                            .record(RolloutRecord::HistorySnapshot {
                                turn_id,
                                replay_record_count,
                                last_message_turn_id,
                                visible_messages: base.len(),
                            })
                            .await;
                    }

                    if let Some(rec) = cfg_turn.m4.as_ref().and_then(|m| m.recorder.clone()) {
                        let user_blocks: Vec<zhuye_protocol::ContentBlock> = messages
                            .iter()
                            .filter_map(|m| match m {
                                ChatMessage::User(uc) => Some(uc.blocks.iter().cloned()),
                                _ => None,
                            })
                            .flatten()
                            .map(|b| match b {
                                zhuye_llm::ContentBlock::Text { text } => {
                                    zhuye_protocol::ContentBlock::Text { text }
                                }
                                zhuye_llm::ContentBlock::Image { data, mime_type } => {
                                    zhuye_protocol::ContentBlock::Image { data, mime_type }
                                }
                            })
                            .collect();
                        if !user_blocks.is_empty() {
                            let _ = rec
                                .record(RolloutRecord::message(
                                    turn_id,
                                    MessageRole::User,
                                    serde_json::to_value(&user_blocks)
                                        .unwrap_or(serde_json::Value::Null),
                                ))
                                .await;
                        }
                    }

                    let messages = if base.is_empty() {
                        messages
                    } else {
                        let mut v = base;
                        v.extend(messages);
                        v
                    };

                    let global_max = cfg_turn.current_max_iterations();
                    let max_iterations = cfg_turn
                        .m4
                        .as_ref()
                        .and_then(|m| m.active_agent_def.max_turns)
                        .map_or(global_max, |n| n.min(global_max));

                    if let Some(mc) = thread_settings.max_tool_concurrency {
                        tools_queue_turn.set_max_concurrency(mc);
                        tracing::info!(
                            max_concurrency = mc,
                            "thread_settings: tool concurrency adjusted"
                        );
                    }
                    let turn_approval_enabled = match thread_settings.approval_policy {
                        Some(zhuye_protocol::ApprovalPolicy::Prompt) => {
                            tracing::info!("thread_settings: approval forced on (prompt)");
                            true
                        }
                        Some(zhuye_protocol::ApprovalPolicy::Deny) => {
                            tracing::info!("thread_settings: approval deny-all for this turn");
                            true
                        }
                        Some(
                            zhuye_protocol::ApprovalPolicy::AutoApprove
                            | zhuye_protocol::ApprovalPolicy::FullAccess,
                        ) => true,
                        Some(zhuye_protocol::ApprovalPolicy::Auto) | None => approval_enabled,
                    };
                    let sandbox_override = thread_settings
                        .sandbox_policy
                        .map(|p| matches!(p, zhuye_protocol::SandboxPolicy::OsSandbox))
                        .or(cfg_turn.sandbox_default);

                    let ctx = NodeContext {
                        turn_id,
                        session_id,
                        model: model.clone(),
                        policy: cfg_turn.policy.clone(),
                        registry: registry_turn,
                        hook_engine: hook_engine_turn,
                        tools_queue: tools_queue_turn,
                        sub_id: sub_id_clone.clone(),
                        cancel: turn_cancel_clone.clone(),
                        event_tx: turn_tx_clone.clone(),
                        messages,
                        max_iterations,
                        m4: cfg_turn.m4.clone(),
                        recorder: cfg_turn.m4.as_ref().and_then(|m| m.recorder.clone()),
                        effort: cfg_turn.effort.clone(),
                        session_usage: cfg_turn.session_usage.clone(),
                        token_budget: cfg_turn.token_budget.clone(),
                        force_compact_next: cfg_turn.force_compact_next.clone(),
                        telemetry: cfg_turn.telemetry.clone(),
                        goal: cfg_turn.goal.clone(),
                        todos_slot: todos_slot_turn,
                        todo_persistence: todo_persistence_turn,
                        plan_approval_gate: Some(plan_approval_gate_turn),
                        plan_session_subs: Some(session_subs_turn),
                        session_seq: Some(session_seq_turn),
                        steering_queue: Some(steering_queue_clone.clone()),
                        pending_subagents: Some(cfg_turn.pending_subagents.clone()),
                        sandbox_override,
                        cfg: cfg_turn.clone(),
                        approval_gate: turn_approval_enabled.then(|| {
                            let g = ApprovalGate::with_state(
                                turn_tx_clone.clone(),
                                sub_id_clone.clone(),
                                approval_waiters_turn,
                                session_allow_turn,
                                cfg_turn.permission_resolver.clone(),
                                Some(question_waiters_turn),
                                Some(user_input_waiters_turn),
                                Some(
                                    cfg_turn
                                        .inherited_approval_mode
                                        .clone()
                                        .unwrap_or_else(|| cfg_turn.permission_mode.clone()),
                                ),
                            )
                            .with_turn_cancel(turn_cancel_clone.clone())
                            .with_turn_policy(thread_settings.approval_policy)
                            .with_pending_registry(cfg_turn.approval_context.pending.clone())
                            .with_recorder(cfg_turn.m4.as_ref().and_then(|m| m.recorder.clone()));
                            if cfg_turn.yolo_classifier.is_some() {
                                g.set_yolo_classifier(
                                    cfg_turn.yolo_classifier.clone(),
                                    Some(cfg_turn.yolo_threshold),
                                );
                            }
                            if matches!(
                                thread_settings.approval_policy,
                                Some(zhuye_protocol::ApprovalPolicy::Deny)
                            ) {
                                g.set_deny_all(true);
                            }
                            Arc::new(g)
                        }),
                    };

                    let memory_seed = cfg_turn.serial_turns.then(|| ctx.messages.clone());
                    let state = AgentState::default();
                    let graph = StateGraph::new(state, ctx);
                    let turn_span_guard = telemetry_sink
                        .as_ref()
                        .map(|sink| sink.enter_turn(&turn_id.to_string()));
                    let mut final_state = if let Some(budget) = task_budget.as_ref() {
                        let remaining = budget.remaining_time();
                        let run =
                            zhuye_llm::task_budget::scope_task_budget(budget.clone(), graph.run());
                        tokio::pin!(run);
                        if let Some(remaining) = remaining {
                            tokio::select! {
                                state = &mut run => state,
                                _ = tokio::time::sleep(remaining) => {
                                    // 触发回合取消后等待图清理工具与模型流,不能
                                    // 抛弃在途任务或让串行队列提前运行。
                                    turn_cancel_clone.cancel();
                                    let mut state = run.await;
                                    state.budget_exceeded = true;
                                    state
                                }
                            }
                        } else {
                            run.await
                        }
                    } else {
                        graph.run().await
                    };
                    if let Some(budget) = task_budget.as_ref() {
                        let _ = turn_tx_clone
                            .send(Event::new(
                                sub_id_clone.clone(),
                                task_budget_snapshot(budget, turn_id),
                            ))
                            .await;
                    }
                    if let Some(mut seed) = memory_seed {
                        // 没有 M4 时 pre_loop 不播种状态,此时只把本轮新增
                        // 消息接在输入之后;有 M4 时状态本身已含全部历史。
                        if final_state.history_seeded {
                            seed = final_state.messages.messages.clone();
                        } else {
                            seed.extend(final_state.messages.messages.iter().cloned());
                        }
                        *serial_history_clone.lock() =
                            crate::resume::repair_orphan_tool_calls(seed);
                    }
                    // 异步子代理不跨越派发它的回合:回合已收尾,仍登记在表的
                    // 本回合条目一并放弃。正常收尾时表里已无本回合条目
                    // (`check_stop` 等到了全部结果),这里是空操作;起作用的是
                    // 被打断 / 出错 / 触顶收尾时来不及等待的子代理 —— 后台任务
                    // 监听回合令牌与本条目的放弃句柄,子代理随之取消,这里负责
                    // 清掉表项(被打断的回合令牌已触发,子代理其实早已停下)。
                    // 修复原因:不清的话子代理在用户中断后继续跑完,结果被之后
                    // 某个回合的 `check_stop` 当成待回填结果注入;若它卡在审批上,
                    // 此后每个回合收尾都会为它挂起。
                    pending_subagents.abandon_turn(&turn_cancel_clone);
                    // 显式标完成(带 status),防止 guard 只写兜底的 note。
                    if let Some(g) = &turn_span_guard {
                        let status = if final_state.completed_normally {
                            zhuye_telemetry::SpanStatus::Completed
                        } else {
                            zhuye_telemetry::SpanStatus::Failed
                        };
                        g.complete(
                            status,
                            serde_json::json!({
                                "iteration": final_state.iteration,
                                "input_tokens": final_state.total_usage.input_tokens,
                                "output_tokens": final_state.total_usage.output_tokens,
                                "total_tokens": final_state.total_usage.total_tokens,
                            }),
                        );
                    }

                    // v1.2 P1-12:预算耗尽也算 turn 完成(发 TurnComplete,
                    // 状态 `TokenBudgetExceeded`),区别于 `completed_normally`
                    // (自然结束 / MaxIterations)。两者都走 turn-completion 路径;
                    // 异常取消(error / cancel)仍走 `!completed_normally &&
                    // !budget_exceeded` 的静默丢弃分支。
                    if final_state.completed_normally || final_state.budget_exceeded {
                        // v1.x S4:把 `model.read()` 的 String 快照先 clone 出来,
                        // 否则 RwLockReadGuard 跨 .await → future !Send。
                        // pricing 表 lookup 不需要 RwLock 持有,只要 model 字符串。
                        let model_for_pricing = model.read().clone();
                        let _ = turn_tx_clone
                            .send(Event::new(
                                sub_id_clone.clone(),
                                EventMsg::TokenCount(TokenCountEvent {
                                    input_tokens: final_state.total_usage.input_tokens,
                                    output_tokens: final_state.total_usage.output_tokens,
                                    cached_tokens: final_state.total_usage.cached_tokens,
                                    cache_write_tokens: final_state.total_usage.cache_write_tokens,
                                    total_tokens: final_state.total_usage.total_tokens,
                                    // v1.x:标记本条为**回合累计** —— 消费方据此避免
                                    // 与逐次调用的快照重复累计(否则会话总量与费用翻倍)。
                                    turn_total: true,
                                    // v1.x S4:用当前 model spec + total_usage 算
                                    // per-turn USD cost;model 不在 pricing 表里
                                    // (未知 / 本地无标价的 model) → None,TUI
                                    // 显示 "$—" 而非 "$0.00"(保守)。
                                    cost_usd: zhuye_llm::providers::pricing::price(
                                        &model_for_pricing,
                                        &final_state.total_usage,
                                    ),
                                    ..Default::default()
                                }),
                            ))
                            .await;
                        // v1.2 P1-12:turn 状态优先级 —— 预算耗尽 >
                        // MaxIterations > Success。预算耗尽时 model_call
                        // 提前返回 None,iteration 通常 < 32,故需显式判
                        // budget_exceeded 才不会误报 Success。
                        // GAIA-fix: MaxIterations 改由 `hit_max_iterations`
                        // 标志判断(由 `model_call` 触发上限时置位),而非
                        // 硬编码 `iteration > 32`——后者在配置上限 < 32
                        // (如 GAIA 的 20)时会把"用尽迭代未作答"误报为
                        // `Success`,既掩盖真因又丢失诊断信号。
                        let status = if final_state.budget_exceeded {
                            TurnStatus::TokenBudgetExceeded
                        } else if final_state.hit_max_iterations {
                            TurnStatus::MaxIterations
                        } else {
                            TurnStatus::Success
                        };
                        // v1.2 P1:goal 自校验需本轮 token 数 —— 在
                        // `final_state.total_usage` 被 move 进 TurnComplete 前捕获。
                        let goal_turn_tokens = final_state.total_usage.total_tokens as u64;
                        // v1.4 C1:子代理自报告 —— 迭代数 + token 用量
                        // (在 total_usage 被 move 进 TurnComplete 前捕获)。
                        //
                        // 注意:上游原本在此处紧接着发送 TurnComplete,本归并
                        // 把该发送**下移**到 rollout 落盘之后(见下方「先落盘
                        // 后发送」注释段)—— 客户端收到 TurnComplete 即可提交
                        // 下一轮,若先发后落,下一轮 replay 会读不到本轮最后
                        // 一条 assistant 记录,造成间歇性跨轮失忆。
                        if let Some(slot) = &status_slot {
                            slot.set_iteration(final_state.iteration);
                            slot.add_tokens(goal_turn_tokens);
                        }
                        // 提取本轮 assistant 的最后一条非空纯文本(goal 自校验
                        // 用)。注意:此提取不再与 recorder 绑定 —— 原先它嵌在
                        // `if let Some(rec) = recorder` 内,导致无 recorder 时
                        // goal 校验被静默跳过(既有耦合 bug,顺带修正)。
                        let last_assistant_text = final_state
                            .latest_content
                            .iter()
                            .find_map(|b| match b {
                                zhuye_protocol::ContentBlock::Text { text } => {
                                    if text.is_empty() {
                                        None
                                    } else {
                                        Some(text.clone())
                                    }
                                }
                                _ => None,
                            })
                            .unwrap_or_default();

                        // v1.9 C3:喂中毒检测器证据并判定。
                        // - Output:最终 assistant 文本指纹(空文本不计)。
                        // - Error/Timeout:tool_exec 累计的本 turn 工具计数。
                        // - Transport:有结论(自然结束/预算耗尽/MaxIterations)
                        //   重置连击;异常终止(give-up,用户取消除外)累加。
                        {
                            let user_cancelled = turn_cancel_clone.is_cancelled();
                            let evidence = poison_evidence(&final_state, user_cancelled);
                            // 注意:guard 必须在 await 前释放(parking_lot
                            // MutexGuard 非 Send,跨 await 会破坏 spawn)。
                            let poison_verdict =
                                poison_detector_clone.lock().record_turn(&evidence);
                            if let Some(verdict) = poison_verdict {
                                tracing::warn!(
                                    class = verdict.class.code(),
                                    "poison detector: session retired"
                                );
                                // F11:带稳定 ReasonCode 与四类工作记忆
                                // 连续性通知 —— 宿主据此提示用户「哪些状态
                                // 丢了 / 是否已迁移」,而不是静默换新会话。
                                let notice = crate::reason_code::ContinuityNotice::new(
                                    crate::reason_code::ReasonCode::SessionPoisoned,
                                    verdict.lost_memory.clone(),
                                );
                                let _ = turn_tx_clone
                                    .send(Event::new(
                                        sub_id_clone.clone(),
                                        EventMsg::Error(ErrorEvent {
                                            code: crate::reason_code::ReasonCode::SessionPoisoned
                                                .as_str()
                                                .to_string(),
                                            message: verdict.reason.clone(),
                                            details: Some(serde_json::json!({
                                                "reason_code": crate::reason_code::ReasonCode::SessionPoisoned.as_str(),
                                                "poison_class": verdict.class.code(),
                                                "lost_memory": notice.lost.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
                                                "continuity_notice": notice.message,
                                                "advice": "retire this session: start a fresh session and carry over notes/memory, not conversation history",
                                            })),
                                        }),
                                    ))
                                    .await;
                            }
                        }

                        // assistant 内容已在每个步骤完成时增量落盘
                        // (`graph::nodes::persist_assistant_step`):一次 model_call
                        // 的文本 + 工具调用一条,一批工具结果再一条,同一 turn_id。
                        // 这里不再整体重写 —— 重写会让下一轮回填把同一段历史
                        // 读两遍。消费端 `records_to_preload` 按 turn 归并,
                        // 块顺序与此前的整体记录逐块一致。
                        //
                        // 落盘发生在 TurnComplete **之前** 仍是硬约束:客户端
                        // 收到 TurnComplete 后可立即提交下一轮,replay 必须已经
                        // 读得到最后一步。增量落盘满足这一点(最后一步在
                        // model_call / tool_exec 返回前已写完)。

                        // 预算耗尽且**零文本产出**时,在
                        // TurnComplete 之前显式发一条带 code 的 Error 事件。
                        // 此前这两种故障与「模型正常空回复」不可区分 ——
                        // turn 以 success 形态收尾、`prompt()` 返回空串,
                        // 上层管线把空文本当报告处理或静默丢结果。SDK 侧
                        // 对 Error 事件统一升为异常,可衔接 failover。
                        // 注意:预算耗尽但模型给出了最终答案(文本非空)时
                        // **不**发错误 —— 强制收口成功是合法完成。
                        if last_assistant_text.is_empty() {
                            if final_state.hit_max_iterations {
                                let _ = turn_tx_clone
                                    .send(Event::new(
                                        sub_id_clone.clone(),
                                        EventMsg::Error(ErrorEvent {
                                            code: "iteration_budget_exhausted".into(),
                                            message: format!(
                                                "迭代预算耗尽(max_iterations={},且模型未产出\
                                                 任何文本回复);请提高预算或检查工具回路",
                                                final_state.iteration
                                            ),
                                            details: Some(serde_json::json!({
                                                "iterations": final_state.iteration,
                                            })),
                                        }),
                                    ))
                                    .await;
                            } else if final_state.budget_exceeded {
                                let _ = turn_tx_clone
                                    .send(Event::new(
                                        sub_id_clone.clone(),
                                        EventMsg::Error(ErrorEvent {
                                            code: "token_budget_exhausted".into(),
                                            message: format!(
                                                "token 预算耗尽(total_tokens={},且模型未产出\
                                                 任何文本回复)",
                                                final_state.total_usage.total_tokens
                                            ),
                                            details: None,
                                        }),
                                    ))
                                    .await;
                            }
                        }

                        let _ = turn_tx_clone
                            .send(Event::new(
                                sub_id_clone,
                                EventMsg::TurnComplete(TurnCompleteEvent {
                                    turn_id,
                                    usage: final_state.total_usage,
                                    status,
                                }),
                            ))
                            .await;

                        // v1.2 P1:目标模式 —— turn 结束后自校验。
                        // work_context = 本轮 assistant 最后的文本。
                        if let Some(goal) = &cfg_goal_clone {
                            let tokens = goal_turn_tokens;
                            match goal.on_turn_end(&last_assistant_text, tokens).await {
                                Ok(tr) => {
                                    if let Some(prompt) = tr.continuation_prompt {
                                        // 推进 steering 队列。下一条 UserInput
                                        // 在 turn 边界 drain_all 时合并,
                                        // 这里不自行提交新回合。
                                        let items = zhuye_goal::continuation_to_items(&prompt);
                                        steering_queue_clone.lock().push(
                                            crate::steering_queue::SteeringPriority::Attachment,
                                            items,
                                        );
                                    }
                                    // telemetry:记录 goal.turn.verified。
                                    if let Some(sink) = &cfg_telemetry_clone {
                                        sink.record_goal_event(
                                            Some(&turn_id.to_string()),
                                            "goal.turn.verified",
                                            zhuye_telemetry::Level::Info,
                                            serde_json::json!({
                                                "verdict": match &tr.verdict {
                                                    zhuye_goal::GoalVerdict::Met { .. } => "met",
                                                    zhuye_goal::GoalVerdict::Unmet { .. } => "unmet",
                                                    zhuye_goal::GoalVerdict::Blocked { .. } => "blocked",
                                                },
                                                "status": tr.status.as_str(),
                                                "goal_turn": final_state.iteration,
                                                "tokens_used": tokens,
                                            }),
                                        );
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "goal verification failed; continuing");
                                }
                            }
                        }
                    } else if turn_cancel_clone.is_cancelled()
                        || final_state.deferred_error.is_some()
                    {
                        // 取消或流错误留下的部分回复,已由 model_call /
                        // tool_exec 在中断点增量落盘(含流被取消时
                        // `preserve_interrupted_text` 保留的半截文本)。
                        // 这里不再整体重写,避免与已落盘的步骤重复;
                        // 终态事件仍在落盘之后发送,客户端可立即续跑。
                        // v1.10:取消**优先于**并发错误 —— 被取消的回合即便
                        // 同时产生了耗尽 / 超时错误,终态也必须是 Cancelled
                        // (UserInterrupt / Shutdown);把用户中断记为 Failed
                        // 会让子代理状态中心与 UI 误判。
                        let event = if turn_cancel_clone.is_cancelled() {
                            let reason = if session_cancel_clone.is_cancelled() {
                                AbortReason::Shutdown
                            } else {
                                AbortReason::UserInterrupt
                            };
                            final_state.deferred_error = None;
                            EventMsg::TurnAborted(TurnAbortedEvent { turn_id, reason })
                        } else if let Some(error) = final_state.deferred_error.take() {
                            // v1.10:Error 之后再补发 TurnAborted(AbortReason::Error)
                            // 作为 turn 级终态 —— 此前失败回合只发 Error、不发任何
                            // turn 终态事件,客户端的 turn 状态永远停在 streaming:
                            // 停止按钮恒显、点击后引擎空闲分支回一条现编
                            // turn_id 的 TurnAborted,客户端按 id 配对不到 → 静默
                            // no-op(实战:Desktop SSE_PARSE_ERROR 后卡死)。
                            // 终态用真实 turn_id、事件 id 用原 submission id,
                            // 客户端可据此终结对应 turn。
                            let code = error.code.clone();
                            let message = error.message.clone();
                            let _ = turn_tx_clone
                                .send(Event::new(sub_id_clone.clone(), EventMsg::Error(error)))
                                .await;
                            EventMsg::TurnAborted(TurnAbortedEvent {
                                turn_id,
                                reason: AbortReason::Error { code, message },
                            })
                        } else {
                            EventMsg::TurnAborted(TurnAbortedEvent {
                                turn_id,
                                reason: AbortReason::UserInterrupt,
                            })
                        };
                        let _ = turn_tx_clone.send(Event::new(sub_id_clone, event)).await;
                    }
                    // v1.4 A1:turn 已终态(完成 / 取消 / 异常),统一注销
                    // 在飞回合表条目。陈旧条目(极端时序下 Interrupt 先到)
                    // 的 remove 是幂等 no-op。
                    active_turns_clone.lock().remove(&turn_id);
                    background_tasks_turn.notify_signal();
                    // v1.x:输入守恒 ledger —— turn 终态处置显式落盘(与
                    // turn 的 Message 记录配对;缺失即崩溃窗口,resume 对账
                    // 据此告知,**永不自动重放**)。
                    {
                        let (disposition, reason): (String, String) =
                            if final_state.completed_normally {
                                ("promoted".into(), "turn_complete".into())
                            } else if final_state.budget_exceeded {
                                ("promoted".into(), "token_budget_exceeded".into())
                            } else if turn_cancel_clone.is_cancelled() {
                                (
                                    "aborted".into(),
                                    if session_cancel_clone.is_cancelled() {
                                        "shutdown".into()
                                    } else {
                                        "user_interrupt".into()
                                    },
                                )
                            } else {
                                (
                                    "failed".into(),
                                    final_state.deferred_error.as_ref().map_or_else(
                                        || "error".to_string(),
                                        |e| format!("error:{}", e.code),
                                    ),
                                )
                            };
                        persist_rollout_best_effort(&cfg_ledger, || {
                            RolloutRecord::InputDisposition {
                                turn_id,
                                disposition,
                                reason,
                                at: chrono::Utc::now(),
                            }
                        });
                    }
                    // v1.x 保温:turn 终态 → 取消回合内在飞保温;正常完成
                    // 则布防空闲保温(预算耗尽同样布防 —— 上下文仍在,
                    // 空闲期保温依然有效)。排程器内部自判 enabled / 候选
                    // 可重放,关闭时全部 no-op。
                    warming_clone.cancel_active();
                    if final_state.completed_normally {
                        warming_clone.schedule(zhuye_llm::WarmingPhase::Idle);
                    }
                });
            }
            zhuye_protocol::Op::Compact { instructions } => {
                // v1.x 保温:压缩将改写历史 → 取消在飞保温 + bump 代际
                // (候选前缀即将失效)。
                cfg.cache_warming.cancel_active();
                cfg.bump_cache_generation();
                // v1.x:`/compact <指示>` 的附加指示写入共享槽,下一轮
                // `pre_loop` 取出注入摘要 prompt。
                cfg.set_compact_focus(instructions);
                // v1.2 P1-12(已有-B):`/compact` 设置 `force_compact_next`
                // 标志,让下一个 turn 的 `pre_loop` 强制运行 compactor(无视
                // trigger_tokens 阈值)。架构原因:`Op::Compact` 到达时无活跃
                // turn / 无可压缩 messages,真正的压缩只能在下一个 turn 的
                // `pre_loop`(有 messages 时)做。
                cfg.request_force_compact();
                tracing::info!(
                    "/compact: force_compact_next queued; next turn's pre_loop will compact"
                );
                // emit 一个 Noop event 让 TUI 知道请求已被接受(下一轮
                // pre_loop 才会 emit 真实的 Microcompact/SmartPrune event)。
                let _ = turn_tx
                    .send(Event::new(
                        sub.id,
                        EventMsg::ContextCompacted(ContextCompactedEvent {
                            strategy: ContextCompactedStrategy::Noop,
                            removed_messages: 0,
                            before_tokens: 0,
                            after_tokens: 0,
                        }),
                    ))
                    .await;
            }
            zhuye_protocol::Op::Interrupt { child_id } => {
                // v1.x 保温:中断意味着用户介入 → 取消在飞保温任务。
                cfg.cache_warming.cancel_active();
                // v1.x Plan mode:把 abort reason 同步写到 `AgentConfig` 上,
                // 让下一次 turn 的 `pre_loop` 一次性消费并注入 ephemeral
                // system block("## Previous Turn"),提醒 LLM 上轮被中断、
                // 在 Plan mode 下应当收尾并调 `ExitPlanMode`。仅在当前 mode
                // 是 Plan 时这条 hint 才有意义 —— 但写入总是无副作用,让
                // `pre_loop` 自行决定是否消费(避免在这里再读一次锁)。
                cfg.set_last_abort_reason(AbortReason::UserInterrupt);
                if let Some(child) = child_id {
                    // v1.4 A1(原 B3 预留):定向中断单个子代理。查子代理
                    // 运行注册表并 cancel 对应令牌;被中断子代理的
                    // `TurnAborted`(带其真实 turn_id)由它自己的 spawn 任务
                    // 在取消路径 emit,这里不重复发。父会话不受影响。
                    let hit = cfg
                        .subagent_runtime
                        .as_ref()
                        .is_some_and(|reg| reg.cancel_child(&child));
                    if hit {
                        tracing::info!(child_id = %child, "subagent interrupt dispatched");
                    } else {
                        tracing::warn!(
                            child_id = %child,
                            "interrupt targeted unknown/finished subagent; no-op"
                        );
                    }
                } else {
                    abort_queued_turns(&mut pending, AbortReason::UserInterrupt).await;
                    // v1.4 A1:真中断 —— 对所有在飞回合的 turn 级令牌执行
                    // cancel。graph 各节点(模型流 select! / bash
                    // kill_on_cancel / 审批等待)收到取消信号后尽快收尾,
                    // 回合任务在 `!completed_normally` 分支用**真实 turn_id**
                    // emit `TurnAborted`。此前实现只发一条现编 turn_id 的
                    // 事件、正在跑的 turn 照常跑完,中断名存实亡。
                    let cancelled: Vec<TurnId> = {
                        let mut turns = active_turns.lock();
                        turns
                            .drain()
                            .map(|(id, tok)| {
                                tok.cancel();
                                id
                            })
                            .collect()
                    };
                    if cancelled.is_empty() {
                        // 无在飞回合(空闲期按 Esc):保持旧回执行为 ——
                        // 发一条事件让客户端知道请求被接受;此时没有真实
                        // turn_id 可引用,沿用新生成 id 的历史约定。
                        let _ = turn_tx
                            .send(Event::new(
                                sub.id,
                                EventMsg::TurnAborted(TurnAbortedEvent {
                                    turn_id: TurnId::new(),
                                    reason: AbortReason::UserInterrupt,
                                }),
                            ))
                            .await;
                    } else {
                        tracing::info!(
                            turns = ?cancelled,
                            "interrupt cancelled in-flight turn(s)"
                        );
                    }
                }
            }
            // 批次十九 → 批次二十二:`Op::Rewind` —— 对话回退。
            // 现在真正做持久化截断:调 `RolloutRecorder::truncate_after` 删除
            // 目标 turn(含)及之后的 JSONL 记录(`JsonlRolloutWriter` 会先写
            // `.bak` 备份,可恢复)。引擎的会话内多轮 history 每 turn 重建,
            // 截断后下一次 turn 自然从更短的 rollout 回放 —— 故此处不持有
            // 内存 history 也能正确回退。`None` = 回退到最后一个 turn(最常用)。
            // truncate 失败不致命:warn 后降级为纯事件回执(旧行为)。
            zhuye_protocol::Op::Rewind { to_turn_id } => {
                // v1.x 保温:rewind 截断历史 → 取消在飞保温 + bump 代际
                // (候选前缀已失效)。
                cfg.cache_warming.cancel_active();
                cfg.bump_cache_generation();
                let target = to_turn_id
                    .as_deref()
                    .and_then(|s| zhuye_protocol::TurnId::parse_str(s).ok());
                let dropped = if let Some(rec) = cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
                    let dropped =
                        rec.truncate_after(target.as_ref())
                            .await
                            .unwrap_or_else(|error| {
                                tracing::warn!(%error, "历史截断失败,仅返回回退事件");
                                0
                            });
                    if dropped > 0 {
                        // 截断前缓存的种子历史可能包含被删除的消息。
                        cfg.preload_messages.write().clear();
                        if cfg.dynamic_context {
                            let checklist = match rec.replay(session_id).await {
                                Ok(records) => crate::resume::latest_dynamic_checklist(&records),
                                Err(error) => {
                                    tracing::warn!(%error, "回退后待办重建失败,清空旧状态");
                                    None
                                }
                            };
                            // 修复原因:旧槽缓存了已被回退的待办,在飞任务也可能
                            // 写入它。新回合使用从保留记录重建的独立槽位。
                            todos_slot = Arc::new(parking_lot::RwLock::new(checklist));
                            todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
                        }
                    }
                    dropped
                } else {
                    0
                };
                if cfg.serial_turns && dropped > 0 {
                    // 修复原因:回退后的回放若失败,旧内存历史会复活被删
                    // 消息。更换槽位也隔离仍可能写入旧副本的在飞任务。
                    serial_history = Arc::new(Mutex::new(Vec::new()));
                }
                let _ = turn_tx
                    .send(Event::new(
                        sub.id,
                        EventMsg::TurnRewound(zhuye_protocol::TurnRewoundEvent {
                            to_turn_id: to_turn_id.clone(),
                            truncated_after: dropped,
                        }),
                    ))
                    .await;
            }
            zhuye_protocol::Op::Shutdown => {
                abort_queued_turns(&mut pending, AbortReason::Shutdown).await;
                // 先触发取消令牌:任何正在 graph.run() 里跑的 turn
                // (LLM 流 / 工具执行 / 审批等待)都会收到取消信号并尽快收尾,
                // 而不是被 detached 后继续空转或挂死。此前漏了这一步,导致
                // Shutdown 后 spawned turn 任务成为孤儿(其 turn_tx 已被本
                // 循环 drop,send 永久失败却无人 await)。
                cfg.cancel.cancel();
                // v1.x 修复:Shutdown 时清空在途 plan 审批 waiter。spawn 版
                // waiter 是裸 rx.await、不监听取消令牌,不清会泄漏到进程结束;
                // blocking 版虽已听回合令牌(父级级联可解),一并清理保持语义
                // 明确:「会话关闭 = 所有待决审批作废」。
                plan_approval_gate.cancel_all();
                // v1.6:SessionEnd hook —— 显式关闭路径(与 SessionStart
                // 配对)。通知外部命令式 hook 落审计 / 清理资源。
                let _ = hook_engine
                    .dispatch(&HookEvent::SessionEnd {
                        session_id,
                        reason: "shutdown".into(),
                    })
                    .await;
                session_end_sent = true;
                let ev = Event::new(sub.id, EventMsg::ShutdownComplete);
                let _ = turn_tx.send(ev.clone()).await;
                fan_out_session(&session_subs, &session_seq, &ev);
                break;
            }
            // v1.4 A2:回合中途转向入口。客户端(界面 / SDK)对正在跑的
            // 回合投喂补充指示:push 进会话转向队列,正在跑的 turn 会在
            // 下一次 pre_loop(ToolExec 回环入口)收割注入;若无在飞
            // turn,消息留队,下一个 UserInput turn 边界合并(既有行为)。
            zhuye_protocol::Op::Steer { priority, items } => {
                // v1.x 保温:新指令将在下一 turn 边界合入 → 取消在飞保温。
                cfg.cache_warming.cancel_active();
                // v1.x:转向输入字节上限(借鉴同类 agent 的「按字节而非字符数」做法——
                // 按 UTF-8 实测)—— 防止一条巨型 steer 把下一轮
                // 上下文一次性撑爆(绕过压缩水位的正常节奏)。超限拒绝入队,
                // 以结构化错误应答。
                let payload_bytes = serde_json::to_vec(&items).map_or(0usize, |v| v.len());
                if payload_bytes > zhuye_protocol::MAX_STEER_INPUT_BYTES {
                    let ev = Event::new(
                        sub.id.clone(),
                        EventMsg::Error(zhuye_protocol::ErrorEvent {
                            code: "steer_input_too_large".into(),
                            message: format!(
                                "转向输入过大:{payload_bytes} 字节 > 上限 \
                                 {} 字节;请拆分后分批发送。",
                                zhuye_protocol::MAX_STEER_INPUT_BYTES
                            ),
                            details: Some(serde_json::json!({
                                "payload_bytes": payload_bytes,
                                "max_bytes": zhuye_protocol::MAX_STEER_INPUT_BYTES,
                                "items": items.len(),
                            })),
                        }),
                    );
                    let _ = turn_tx.send(ev.clone()).await;
                    fan_out_session(&session_subs, &session_seq, &ev);
                } else {
                    let p = match priority {
                        zhuye_protocol::SteeringPriorityMirror::Now => SteeringPriority::Now,
                        zhuye_protocol::SteeringPriorityMirror::Attachment => {
                            SteeringPriority::Attachment
                        }
                    };
                    tracing::info!(
                        priority = ?p,
                        items = items.len(),
                        payload_bytes,
                        "steer: mid-turn steering queued"
                    );
                    steering_queue.lock().push(p, items);
                }
            }
            // v1.4 C1:子代理状态查询 —— 从状态中心取快照(全 clone,不
            // 阻塞任何子代理),SubagentStatus 事件经 per-turn 通道 + 会话
            // 扇出双路送达。`child_id = None` 列出全部,`Some` 定向。
            zhuye_protocol::Op::QuerySubagents { child_id } => {
                let children = cfg.subagent_runtime.as_ref().map_or_else(
                    || Default::default(),
                    |reg| reg.snapshot(child_id.as_deref()),
                );
                if child_id.is_some() && children.is_empty() {
                    tracing::debug!(?child_id, "query_subagents: no matching child");
                }
                let ev = Event::new(
                    sub.id.clone(),
                    EventMsg::SubagentStatus(zhuye_protocol::SubagentStatusEvent { children }),
                );
                let _ = turn_tx.send(ev.clone()).await;
                fan_out_session(&session_subs, &session_seq, &ev);
            }
            // ── v1.x:side-channel agent(WP9)────────────────────────
            // 用户驱动、与主 agent 并发的独立 agent 运行。driver 未配置
            // (库路径默认)时以 Error 事件诚实应答,不静默丢弃。
            zhuye_protocol::Op::StartSideChannel { agent, prompt } => {
                let Some(driver) = cfg.side_channel_driver.as_ref() else {
                    let ev = Event::new(
                        sub.id.clone(),
                        EventMsg::SideChannelFinished(side_channel_error_event(
                            "side-channel driver not configured",
                        )),
                    );
                    let _ = turn_tx.send(ev.clone()).await;
                    fan_out_session(&session_subs, &session_seq, &ev);
                    continue;
                };
                // 必须在启动前订阅,以免任务立即结束时丢失终态。
                let mut side_events = driver.registry().subscribe_events();
                let mut side_approvals = driver.subscribe_approvals();
                let mut side_interactions = driver.subscribe_interactions();
                match driver.start(&agent, &prompt) {
                    Ok((id, _cancel)) => {
                        let side_id = id.clone();
                        tracing::info!(%id, %agent, "side-channel started");
                        let ev = Event::new(
                            sub.id.clone(),
                            EventMsg::SideChannelStarted(
                                zhuye_protocol::SideChannelEvent::Started {
                                    id,
                                    agent_name: agent.clone(),
                                    prompt: prompt.clone(),
                                    started_at_ms: now_ms(),
                                },
                            ),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                        let subscribers = session_subs.clone();
                        // v1.12:扇出序号计数器 clone 进 side-channel 任务。
                        let fanout_seq = Arc::clone(&session_seq);
                        let session_cancel = cfg.cancel.clone();
                        tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _ = session_cancel.cancelled() => break,
                                    approval = side_approvals.recv() => {
                                        match approval {
                                            Ok((id, request)) if id == side_id => {
                                                let event = Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::ApprovalRequest(request));
                                                fan_out_session(&subscribers, &fanout_seq, &event);
                                            }
                                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                            _ => {}
                                        }
                                    }
                                    interaction = side_interactions.recv() => {
                                        match interaction {
                                            Ok((id, msg)) if id == side_id => {
                                                let event = Event::new(zhuye_protocol::EVENT_ID_NONE, msg);
                                                fan_out_session(&subscribers, &fanout_seq, &event);
                                            }
                                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                            _ => {}
                                        }
                                    }
                                    event = side_events.recv() => {
                                        use crate::side_channel::SideChannelEvent as CoreEvent;
                                        let payload = match event {
                                            Ok(CoreEvent::Done { id, finished_at_ms, summary }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Done { id, finished_at_ms, summary }),
                                            Ok(CoreEvent::Cancelled { id, finished_at_ms }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Cancelled { id, finished_at_ms }),
                                            Ok(CoreEvent::Error { id, finished_at_ms, message }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Error { id, finished_at_ms, message }),
                                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                            _ => None,
                                        };
                                        if let Some(payload) = payload {
                                            // 终态与交互事件走独立广播,收尾前排空已发送事件以免竞争丢失。
                                            while let Ok((id, msg)) = side_interactions.try_recv() {
                                                if id == side_id {
                                                    fan_out_session(&subscribers, &fanout_seq, &Event::new(zhuye_protocol::EVENT_ID_NONE, msg));
                                                }
                                            }
                                            while let Ok((id, request)) = side_approvals.try_recv() {
                                                if id == side_id {
                                                    fan_out_session(&subscribers, &fanout_seq, &Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::ApprovalRequest(request)));
                                                }
                                            }
                                            let event = Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::SideChannelFinished(payload));
                                            fan_out_session(&subscribers, &fanout_seq, &event);
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "side-channel start failed");
                        let ev = Event::new(
                            sub.id.clone(),
                            EventMsg::SideChannelFinished(side_channel_error_event(&e.to_string())),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                    }
                }
            }
            zhuye_protocol::Op::CancelSideChannel { id } => {
                if let Some(driver) = cfg.side_channel_driver.as_ref()
                    && !driver.cancel(&id)
                {
                    tracing::debug!(%id, "cancel_side_channel: unknown or terminal id (noop)");
                }
            }
            zhuye_protocol::Op::QuerySideChannels { id } => {
                let channels = cfg.side_channel_driver.as_ref().map_or_else(
                    || Default::default(),
                    |d| {
                        d.list()
                            .into_iter()
                            .filter(|c| id.as_deref().is_none_or(|want| want == c.id))
                            .map(protocol_side_channel_info)
                            .collect()
                    },
                );
                let ev = Event::new(
                    sub.id.clone(),
                    EventMsg::SideChannelStatus(zhuye_protocol::SideChannelStatusSnapshot {
                        channels,
                    }),
                );
                let _ = turn_tx.send(ev.clone()).await;
                fan_out_session(&session_subs, &session_seq, &ev);
            }
            zhuye_protocol::Op::KillBackgroundTask { task_id } => {
                let killed = background_tasks.kill(&task_id);
                if !killed {
                    tracing::debug!(%task_id, "kill_background_task: unknown or terminal task");
                }
            }
            zhuye_protocol::Op::ToolApproval { id, decision }
            | zhuye_protocol::Op::HookApproval { id, decision } => {
                // M6:把用户裁决交给等待中的 ApprovalGate。
                // 若 waiter 已被移除(超时 / 取消)则返回 false —— 静默丢弃。
                let mut resolved = complete_approval(&approval_waiters, &id, decision.clone());
                if !resolved && let Some(driver) = cfg.side_channel_driver.as_ref() {
                    resolved = driver.resolve_approval(&id, decision).await;
                }
                if !resolved {
                    tracing::debug!(
                        request_id = %id,
                        "approval reply arrived but no waiter; dropping"
                    );
                }
            }
            // ── v1.x Plan mode:完整状态机 ─────────────────────────────
            // 流程:
            // 1. 生成 `PlanId`,在 `plan_approval_gate` 注册 oneshot waiter
            // 2. emit `PlanRequest` / `PlanReady` 等待 TUI 用户审批
            // 3. 阻塞在 `rx.await`;cancel token 触发或 caller 退出 → Deny
            // 4. 决策 approve → flip `PermissionMode` + emit `PermissionModeChanged`
            //    决策 deny → emit `PlanRejected { reason }`
            // 5. `Op::PlanApproval { id, decision }` 由后续轮询的 `match` arm
            //    投递决策(`complete_plan_approval`)唤醒本 waiter
            //
            // v1.x 修复:两条 Op 路径统一走 `dispatch_plan_request` /
            // `dispatch_plan_ready` helper,与 `tool_exec` 在 LLM 调
            // `EnterPlanModeTool` / `ExitPlanModeTool` 后的合成路径
            // 共享同一份代码 —— 避免「LLM 触发但 `Op::ExitPlanMode`
            // 路径永远没被走,placeholder 永远暴露」的 drift。
            zhuye_protocol::Op::EnterPlanMode { task } => {
                dispatch_plan_request(
                    &plan_approval_gate,
                    &session_subs,
                    Arc::clone(&session_seq),
                    turn_tx.clone(),
                    sub.id.clone(),
                    cfg.clone(),
                    task,
                    session_emitted || existing_session,
                )
                .await;
            }
            zhuye_protocol::Op::ExitPlanMode => {
                // Op 路径(`/exit-plan` slash / 桌面兜底提交):与工具路径同源
                // —— 优先读 `.zhuye/plan/` 最新 plan 文件(PlanWrite/write
                // 的落盘产物),读不到才走**确定性安全回退**。此前恒用占位
                // 串,兜底路径提交给用户审批的是 placeholder 而非真实计划。
                let markdown = crate::graph::nodes::read_latest_plan_file(&cfg.current_workspace())
                    .unwrap_or_else(|| FALLBACK_PLAN_MARKDOWN.to_string());
                dispatch_plan_ready(
                    &plan_approval_gate,
                    &session_subs,
                    Arc::clone(&session_seq),
                    turn_tx.clone(),
                    sub.id.clone(),
                    cfg.clone(),
                    markdown,
                    session_emitted || existing_session,
                )
                .await;
            }
            // v1.x Plan mode:`Op::PlanApproval` 由 TUI 在 modal 上按 1/2/3 后
            // 发出,把选择投递给对应 `PlanId` 的 waiter。`id` 是 String
            // (序列化稳定),parse 到 `PlanId` 才能查到 waiter。
            zhuye_protocol::Op::PlanApproval {
                id: plan_id_str,
                choice,
            } => match plan_id_str.parse::<PlanId>() {
                Ok(plan_id) => {
                    // 修复原因/依据(L85):此前直接调用 free function `complete_plan_approval` 绕过
                    // `PlanApprovalGate::complete`,导致 pending_interactions 注册表条目在完成后不移除。
                    let mut resolved = plan_approval_gate.complete(plan_id, choice);
                    if !resolved && let Some(driver) = cfg.side_channel_driver.as_ref() {
                        resolved = driver.resolve_plan(&plan_id_str, choice).await;
                    }
                    if !resolved {
                        tracing::debug!(plan_id = %plan_id, "plan approval reply arrived but no waiter; dropping");
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        plan_id = %plan_id_str,
                        error = %e,
                        "malformed plan_id in Op::PlanApproval; dropping"
                    );
                }
            },
            // v1.x S4:`/effort low|medium|high` slash 的 Op 路径。写
            // `cfg.effort` 槽(下一轮 `model_call` 读最新值构造
            // `ChatRequest::thinking`)。不 emit 任何 Event —— slash 派发
            // 端已直接推 Pill 反馈用户;这里只做审计行 + 写槽。
            zhuye_protocol::Op::SetEffort { effort } => {
                // v1.x 保温:effort 改变 thinking 配置 → 下一请求 wire
                // 形态变化 → 取消在飞保温 + bump 代际。
                cfg.cache_warming.cancel_active();
                cfg.bump_cache_generation();
                tracing::info!(
                    ?effort,
                    "effort override applied; will take effect on next model_call"
                );
                cfg.set_effort(effort);
            }
            // v1.1.0 P1 #14:TUI 在 question modal 上提交 / 取消时,投递结构化
            // 答案回阻塞的 `ask_user_question` 工具。`request_id` 配对
            // `AskUserQuestionEvent.request_id`;`answers` 由 TUI 从
            // `PendingQuestion.selected` + `custom` 序列化得到,用户按 Esc 时
            // 为空 `AskUserAnswer`。
            zhuye_protocol::Op::AskUserQuestionResponse { id, answers } => {
                let mut resolved =
                    complete_ask_user_question(&question_waiters, &id, answers.clone());
                if !resolved && let Some(driver) = cfg.side_channel_driver.as_ref() {
                    resolved = driver.resolve_question(&id, answers).await;
                }
                if !resolved {
                    tracing::debug!(
                        request_id = %id,
                        "ask_user_question reply arrived but no waiter; dropping"
                    );
                }
            }
            zhuye_protocol::Op::AskUserInputResponse { id, text } => {
                let mut resolved = complete_ask_user_input(&user_input_waiters, &id, text.clone());
                if !resolved && let Some(driver) = cfg.side_channel_driver.as_ref() {
                    resolved = driver.resolve_input(&id, text).await;
                }
                if !resolved {
                    tracing::debug!(
                        request_id = %id,
                        "ask_user reply arrived but no waiter; dropping"
                    );
                }
            }
            zhuye_protocol::Op::McpElicitationResponse(response) => {
                let id = response.id.clone();
                if let Some(tx) = cfg.approval_context.mcp_elicitations.lock().remove(&id) {
                    let _ = tx.send(response);
                } else {
                    tracing::debug!(request_id = %id, "mcp elicitation reply arrived but no waiter; dropping");
                }
            }
            zhuye_protocol::Op::SetPermissionMode { mode } => {
                // v1.3 safety baseline(plan §四):旧版 `Bypass` 模式
                // 仍可经历史 config 快照与残留的 client RPC 触达,
                // 但已不再是合法的终端用户权限状态。当协议层下发
                // `PermissionMode::Bypass`(无论来源是过期配置还是
                // 直接调用)时,统一降级为 `Prompt` 并发出一次性
                // migration 通知 —— 绝不静默授予 blanket bypass 语义。
                // `Bypass` 仅在 protocol 枚举中保留以维持序列化兼容。
                let target = sanitize_permission_mode_for_baseline(mode);
                if matches!(target, zhuye_protocol::PermissionMode::Prompt) && mode != target {
                    use zhuye_protocol::{
                        EVENT_ID_NONE, Event, EventMsg, PermissionModeChangedEvent,
                    };
                    let ev = Event::new(
                        EVENT_ID_NONE,
                        EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                            from: mode,
                            to: target,
                        }),
                    );
                    fan_out_session(&session_subs, &session_seq, &ev);
                    tracing::warn!(
                        requested = ?mode,
                        effective = ?target,
                        "downgraded legacy PermissionMode::Bypass to Prompt per v1.3 safety baseline"
                    );
                }
                // v1.x 修复:用户显式接管模式 = 所有在途 plan 审批作废。
                // 不清的话:(a) 悬挂的 blocking waiter 在用户稍后点了仍显示
                // 的弹窗时被迟到 Op::PlanApproval 唤醒,再次翻转模式**覆盖
                // 用户刚设置的模式**;(b) spawn 版 waiter 泄漏到会话关闭。
                // cancel_all 解除全部 waiter —— 迟到的 PlanApproval 因查无
                // waiter 而 no-op(complete_plan_approval 返回 false)。
                plan_approval_gate.cancel_all();
                apply_permission_mode_change(
                    &cfg,
                    target,
                    &session_subs,
                    Arc::clone(&session_seq),
                    &turn_subs,
                    session_emitted || existing_session,
                );
            }
            zhuye_protocol::Op::CyclePermissionMode => {
                let next = cfg.permission_mode().next_in_ui_cycle();
                plan_approval_gate.cancel_all();
                apply_permission_mode_change(
                    &cfg,
                    next,
                    &session_subs,
                    Arc::clone(&session_seq),
                    &turn_subs,
                    session_emitted || existing_session,
                );
            }
            // v1.2 P1:目标模式 —— 构造 GoalController 放入 cfg.goal。
            // 校验用 LLM client 从 registry 取主模型的 client(与主 agent 同模型,
            // 除非 [goal].verification_model 指定 —— 后者后续接入)。
            zhuye_protocol::Op::EnterGoalMode {
                goal,
                verify_command,
                token_budget,
            } => {
                // 与 `model_call` 节点同源的 spec 选取:policy 主 slot 的
                // primary 优先;为空时(TUI bootstrap 未注入 routing policy,
                // 如 `zhuye tui` 直接启动)回退当前激活 model spec ——
                // 否则 `next_for("")` 恒为 None,goal 模式被静默丢弃
                // (warn 后 continue,校验永不发生)。
                let mut spec = cfg
                    .policy
                    .resolve(zhuye_llm::policy::Role::Main)
                    .primary
                    .clone();
                if spec.is_empty() {
                    spec = cfg.current_model();
                }
                let client = match registry.next_for(&spec, &[]) {
                    Some(nc) => nc.client.clone(),
                    None => {
                        // 此前只是 warn + continue —— **静默丢弃**目标模式:
                        // 命令返回了 submission id(看起来成功),GUI 的
                        // 「目标模式」投影还亮着,而引擎里根本没有
                        // controller(校验永不发生)。用户无从得知。
                        //
                        // 现在**如实上报**:发一条 error 事件,让前端能提示
                        // 「目标模式没开成」,而不是让用户对着一个假投影
                        // 干等。
                        tracing::warn!("goal: no LLM client available for verification");
                        let ev = Event::new(
                            zhuye_protocol::EVENT_ID_NONE,
                            zhuye_protocol::EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "GOAL_NO_CLIENT".into(),
                                message: "目标模式未开启:没有可用的 LLM 客户端(检查 provider / api_key 配置)".into(),
                                details: None,
                            }),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                        continue;
                    }
                };
                let controller = Arc::new(zhuye_goal::GoalController::new(
                    &goal,
                    verify_command,
                    token_budget,
                    client,
                    cfg.cancel.clone(),
                    cfg.telemetry.clone(),
                ));
                *cfg.goal.write() = Some(controller);
                tracing::info!(goal = %goal, "goal mode entered");
            }
            // v1.2 P1:退出目标模式 —— 清空 controller。
            zhuye_protocol::Op::ExitGoalMode => {
                if let Some(c) = cfg.goal.write().take() {
                    c.clear();
                }
                tracing::info!("goal mode exited");
            }
            // v1.6.1:`/prompt` slash 的引擎端。List 查询可用层 + 当前生效
            // 层;Switch 按 bootstrap 记录的目录序重扫提示词库(用户改了
            // `.zhuye/prompts/*.md` 后即时生效,下一请求自动使用)。
            // 两个动作都不开 turn —— 应答事件经 per-submission 通道 +
            // 会话扇出双路送达(与 SubagentStatus 同款),再靠
            // `SubmissionClosed` 收尾。
            zhuye_protocol::Op::PromptCommand { action } => {
                use zhuye_protocol::{PromptAction, PromptListEvent, PromptSwitchedEvent};
                match action {
                    PromptAction::List => {
                        let lib = cfg.prompt_library.read().clone();
                        let resolved = cfg.resolve_prompt(&cfg.current_model());
                        let ev = Event::new(
                            sub.id.clone(),
                            EventMsg::PromptList(PromptListEvent {
                                available: lib.available_layers(),
                                current_spec: cfg.current_model(),
                                active_layers: resolved.set.layers,
                                selection: cfg.current_prompt_selection(),
                                profile: resolved.profile,
                                fallback_reason: resolved.fallback_reason,
                                groups: zhuye_prompt::tool_catalog(),
                            }),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                    }
                    PromptAction::Switch { layer } => {
                        // v1.x 保温:提示词库切换改写 system prompt →
                        // 取消在飞保温 + bump 代际。
                        cfg.cache_warming.cancel_active();
                        cfg.bump_cache_generation();
                        // layer 槽位当前固定走全量重扫;预留未来聚焦切换。
                        let dirs = cfg
                            .m4
                            .as_ref()
                            .map_or_else(|| Default::default(), |m| m.prompt_dirs.clone());
                        let dir_refs: Vec<&std::path::Path> =
                            dirs.iter().map(|p| p.as_path()).collect();
                        let legacy = zhuye_config::data_dir()
                            .and_then(|dir| std::fs::read_to_string(dir.join("prompts.md")).ok());
                        let lib = zhuye_prompt::PromptLibrary::scan_dirs(&dir_refs)
                            .with_legacy_overrides(legacy.as_deref());
                        *cfg.prompt_library.write() = Arc::new(lib);
                        let resolved = cfg.resolve_prompt(&cfg.current_model());
                        tracing::info!(
                            dirs = dirs.len(),
                            layers = ?resolved.set.layers,
                            "/prompt: prompt library rescanned"
                        );
                        let ev = Event::new(
                            sub.id.clone(),
                            EventMsg::PromptSwitched(PromptSwitchedEvent {
                                action: layer.clone().unwrap_or_else(|| "reload".into()),
                                active_layers: resolved.set.layers,
                                selection: cfg.current_prompt_selection(),
                                profile: resolved.profile,
                                fallback_reason: resolved.fallback_reason,
                            }),
                        );
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                    }
                    PromptAction::Select { selection } => {
                        let missing = match &selection {
                            Some(zhuye_protocol::PromptSelection::Manual { profile }) => !cfg
                                .prompt_library
                                .read()
                                .available_layers()
                                .contains(profile),
                            _ => false,
                        };
                        let persist_error = if !missing && (session_emitted || existing_session) {
                            if let Some(recorder) = cfg.m4.as_ref().and_then(|m| m.recorder.clone())
                            {
                                recorder
                                    .record(RolloutRecord::PromptSelectionChanged {
                                        selection: selection.clone(),
                                    })
                                    .await
                                    .err()
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let msg = if missing {
                            EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "PROMPT_PROFILE_NOT_FOUND".into(),
                                message: "提示词方案不存在".into(),
                                details: None,
                            })
                        } else if let Some(error) = persist_error {
                            EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "PROMPT_PERSIST_FAILED".into(),
                                message: format!("无法保存提示词选择: {error}"),
                                details: None,
                            })
                        } else {
                            *cfg.prompt_selection.write() = selection;
                            // 修复原因/依据(L86):切换会话提示词方案改变了系统前缀字节,必须立即
                            // 停掉在飞缓存保温并 bump 代际、清空 prompt_snapshot,否则旧方案保温重放/快照复用会读陈旧系统块。
                            cfg.cache_warming.cancel_active();
                            cfg.bump_cache_generation();
                            *cfg.prompt_snapshot.write() = None;
                            let resolved = cfg.resolve_prompt(&cfg.current_model());
                            EventMsg::PromptSwitched(PromptSwitchedEvent {
                                action: "select".into(),
                                active_layers: resolved.set.layers,
                                selection: cfg.current_prompt_selection(),
                                profile: resolved.profile,
                                fallback_reason: resolved.fallback_reason,
                            })
                        };
                        let ev = Event::new(sub.id.clone(), msg);
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                    }
                    PromptAction::SaveDefault { selection } => {
                        let missing = match &selection {
                            zhuye_protocol::PromptSelection::Manual { profile } => !cfg
                                .prompt_library
                                .read()
                                .available_layers()
                                .contains(profile),
                            _ => false,
                        };
                        let result = if missing {
                            Err("提示词方案不存在".to_string())
                        } else if let Some(path) = zhuye_config::default_config_path() {
                            zhuye_config::save_prompt_selection(&path, &selection)
                                .map_err(|error| error.to_string())
                        } else {
                            Err("无法定位配置文件".to_string())
                        };
                        let msg = match result {
                            Ok(()) => {
                                *cfg.prompt_default.write() = selection;
                                *cfg.prompt_selection.write() = None;
                                // 修复原因/依据(L86):保存默认方案同样改变生效提示词,同步失效保温与快照。
                                cfg.cache_warming.cancel_active();
                                cfg.bump_cache_generation();
                                *cfg.prompt_snapshot.write() = None;
                                if (session_emitted || existing_session)
                                    && let Some(recorder) =
                                        cfg.m4.as_ref().and_then(|m| m.recorder.clone())
                                    && let Err(error) = recorder
                                        .record(RolloutRecord::PromptSelectionChanged {
                                            selection: None,
                                        })
                                        .await
                                {
                                    tracing::warn!(%error, "无法保存提示词会话状态");
                                }
                                let resolved = cfg.resolve_prompt(&cfg.current_model());
                                EventMsg::PromptSwitched(PromptSwitchedEvent {
                                    action: "save_default".into(),
                                    active_layers: resolved.set.layers,
                                    selection: cfg.current_prompt_selection(),
                                    profile: resolved.profile,
                                    fallback_reason: resolved.fallback_reason,
                                })
                            }
                            Err(message) => EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "PROMPT_SAVE_FAILED".into(),
                                message,
                                details: None,
                            }),
                        };
                        let ev = Event::new(sub.id.clone(), msg);
                        let _ = turn_tx.send(ev.clone()).await;
                        fan_out_session(&session_subs, &session_seq, &ev);
                    }
                }
            }
            // v1.x:`Op::RescanExtensions` 的引擎端 —— 运行时重扫扩展目录。
            // skills 经 m4.skills(`SkillsCatalog::rescan` 替换文件型并保留
            // 插件注入;bundled 补挂对齐 bootstrap 语义);目录序与
            // bootstrap 一致(workspace → 用户级)。commands 当前无运行时
            // 索引重扫(正文实时读盘),请求位照常应答回执 `false`。
            // 不开 turn —— 应答经 per-submission 通道 + 会话扇出双路送达
            // (与 PromptCommand 同款),收尾由 serve/SDK 层负责。
            zhuye_protocol::Op::RescanExtensions { skills, commands } => {
                // v1.x 保温:skills / 工具集可能变化 → 取消在飞保温 +
                // bump 代际。
                cfg.cache_warming.cancel_active();
                cfg.bump_cache_generation();
                let mut skills_count = 0usize;
                if skills && let Some(m4) = cfg.m4.as_ref() {
                    // 目录序与 bootstrap 同源(M4Deps.skill_dirs,core 不
                    // 反推目录);空序 = rescan 仅保插件型不变。
                    let dir_refs: Vec<&std::path::Path> =
                        m4.skill_dirs.iter().map(|p| p.as_path()).collect();
                    skills_count = m4.skills.rescan(&dir_refs);
                    // bundled 与 bootstrap 同口径:配置开启时补挂(否则
                    // rescan 替换文件型后内置包整体丢失;merge_bundled
                    // 幂等,同名以文件目录扫描结果优先)。
                    if m4.bundled_skills {
                        zhuye_skills::merge_bundled(&m4.skills);
                        skills_count = m4.skills.names().len();
                    }
                    tracing::info!(skills = skills_count, "extensions rescan: skills");
                }
                if commands {
                    tracing::info!(
                        "extensions rescan: commands 索引运行时重扫尚未接线(正文实时读盘)"
                    );
                }
                let ev = Event::new(
                    sub.id.clone(),
                    EventMsg::ExtensionsRescanned(ExtensionsRescannedEvent {
                        skills: skills_count,
                        commands: false,
                    }),
                );
                let _ = turn_tx.send(ev.clone()).await;
                fan_out_session(&session_subs, &session_seq, &ev);
            }
            // F01:`Op::QueryGuardStats` 的引擎端 —— prompt_guard 裁决统计
            // 快照。统计实例挂在 ToolRegistry(定义侧)与 ToolExecutionQueue
            // (输出侧)共享句柄上;guard 未启用时快照为 None,应答
            // `enabled = false` + 全零。不开 turn,应答双路送达同上。
            zhuye_protocol::Op::QueryGuardStats => {
                let ev = Event::new(
                    sub.id.clone(),
                    EventMsg::GuardStats(match tools.guard_stats_snapshot() {
                        Some(s) => GuardStatsEvent {
                            enabled: true,
                            definitions_blocked: s.definitions_blocked,
                            definitions_reviewed: s.definitions_reviewed,
                            outputs_blocked: s.outputs_blocked,
                            outputs_reviewed: s.outputs_reviewed,
                        },
                        None => GuardStatsEvent::default(),
                    }),
                );
                let _ = turn_tx.send(ev.clone()).await;
                fan_out_session(&session_subs, &session_seq, &ev);
            }
            // v1.3 SDK:`RegisterTools` / `ToolExecutionResponse` 是 serve
            // 模式的**进程内控制 Op**,由 `zhuye serve` 的 stdin 循环就
            // 地处理,正常不进 submission_loop。误入时(如 exec 转发 /
            // 未来其它入口)安全忽略并留审计日志,不影响 turn 状态。
            zhuye_protocol::Op::RegisterTools { .. }
            | zhuye_protocol::Op::ToolExecutionResponse { .. } => {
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
    if !session_end_sent {
        let _ = hook_engine
            .dispatch(&HookEvent::SessionEnd {
                session_id,
                reason: "closed".into(),
            })
            .await;
    }
}

/// v1.3 安全基线(plan §四):legacy `PermissionMode::Bypass` 仅因序列化
/// 兼容保留在协议枚举中(旧配置 / 已保存会话仍可能序列化出该值)。
/// 它**绝不**是合法的运行时目标。在每个入口点 —— `Op::SetPermissionMode`
/// 以及未来任何经配置解析为 `Bypass` 的路径 —— 一律降级为最严格的等价值,
/// 让"一揽子绕过"语义无法借旧快照回潮。
fn sanitize_permission_mode_for_baseline(
    requested: zhuye_protocol::PermissionMode,
) -> zhuye_protocol::PermissionMode {
    match requested {
        zhuye_protocol::PermissionMode::Bypass => zhuye_protocol::PermissionMode::Prompt,
        other => other,
    }
}

fn provider_of(model_spec: &str) -> String {
    model_spec
        .split_once('/')
        .map_or_else(|| "unknown".to_string(), |(p, _)| p.to_string())
}

/// 把会话级事件扇出给所有订阅者。用 `try_send`,让慢速 / 无界消费的
/// 订阅者绝不阻塞 submission loop;channel 满或已关闭时静默丢弃事件
/// (订阅者会看到一段空缺,语义等同丢掉一帧 UI 渲染)。
/// v1.x:构造 side-channel Error 事件载荷。
fn side_channel_error_event(message: &str) -> zhuye_protocol::SideChannelEvent {
    zhuye_protocol::SideChannelEvent::Error {
        id: String::new(),
        finished_at_ms: now_ms(),
        message: message.to_string(),
    }
}

/// v1.x:core 侧 SideChannelInfo → 协议侧 SideChannelInfo。
fn protocol_side_channel_info(
    info: crate::side_channel::SideChannelInfo,
) -> zhuye_protocol::SideChannelInfo {
    zhuye_protocol::SideChannelInfo {
        id: info.id,
        agent_name: info.agent_name,
        prompt: info.prompt,
        started_at_ms: info.started_at_ms,
        status: info.status,
        duration_ms: info.duration_ms,
    }
}

/// 当前 UNIX epoch 毫秒。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// v1.12:会话扇出序号 —— 本 loop 所有经会话扇出出口投递的事件在此统一
/// 赋号(per-session 单调,从 1 起)。客户端据此做缺口检测:收到
/// `seq > last + 1` 即丢过事件,应走 replay 链路重同步。注意 per-turn
/// 专属流(graph 节点直发 turn channel,`seq = 0`)不参与缺口判定。
pub(crate) type SessionSeq = std::sync::atomic::AtomicU64;

/// 会话扇出序号赋号 + stamp。
fn stamp_session_seq(seq: &SessionSeq, ev: &Event) -> Event {
    let seq_no = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    Event {
        seq: seq_no,
        ..ev.clone()
    }
}

fn fan_out_session(subs: &Mutex<Vec<mpsc::Sender<Event>>>, seq: &SessionSeq, ev: &Event) {
    let stamped = stamp_session_seq(seq, ev);
    let guard = subs.lock();
    for tx in guard.iter() {
        let _ = tx.try_send(stamped.clone());
    }
}

/// 关键事件的可靠会话广播:与 [`fan_out_session`] 同样的「全订阅者」
/// 语义,但订阅者通道满时**等待容量**(单订阅者上限 5s)而不是静默
/// 丢弃。
///
/// 仅供低频语义事件(权限模式切换 / plan 审批回执 / plan 拒绝)使用
/// —— 这类事件一旦丢失,客户端权限状态漂移、审批提示条永不关闭
/// (CI 慢管道下曾实测 turn 事件积压瞬间 `PermissionModeChanged` /
/// `PlanApproved` 被 [`fan_out_session`] 的 `try_send` 静默丢弃,
/// 功能测试 `test_A8b_plan审批_工具路径全链路` 据此失败)。高频事件
/// (token_count / delta)继续走 [`fan_out_session`] 的 fire-and-forget,
/// 避免慢消费者反向阻塞图推进。接收端已关闭时 `send` 立即返回 Err,
/// 不会因订阅者退出而悬挂。
async fn fan_out_session_reliable(
    subs: &Mutex<Vec<mpsc::Sender<Event>>>,
    seq: &SessionSeq,
    ev: &Event,
) {
    let stamped = stamp_session_seq(seq, ev);
    let senders = subs.lock().clone();
    for tx in senders {
        let payload = stamped.clone();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(payload)).await;
    }
}

/// v1.x:best-effort 把一条 [`RolloutRecord`] 落进 session JSONL。
///
/// 与 `submission_loop` 里 user/assistant 消息落盘同款写法:从 `cfg.m4.recorder`
/// 取 writer,失败只 `tracing::warn!` 不阻断主流程。用 `tokio::spawn` 解耦,
/// 让**同步**调用点(如 [`apply_permission_mode_change`])也能触发持久化而
/// 无需改签名;plan dispatch 等已在 async 上下文的调用点同样适用。
///
/// 顺序保证:同一 turn 内的多条 record 可能在 spawn task 里乱序落盘。
/// 但 plan / mode 切换是低频、语义独立的事件,乱序不影响 JSONL 还原
/// (每条 record 自带 `at` 时间戳,消费方可按时序重排)。
fn persist_rollout_best_effort<F>(cfg: &AgentConfig, build: F)
where
    F: FnOnce() -> RolloutRecord,
{
    if let Some(rec) = cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
        let record = build();
        tokio::spawn(async move {
            if let Err(e) = rec.record(record).await {
                tracing::warn!(error = %e, "rollout: failed to persist plan/mode record");
            }
        });
    }
}

/// v1.1.0 P1:`/mode` / Shift+Tab / `Op::SetPermissionMode` 写入 mode 并广播。
fn apply_permission_mode_change(
    cfg: &AgentConfig,
    to: PermissionMode,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    turn_subs: &Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    meta_written: bool,
) {
    let from = cfg.permission_mode();
    if from == to {
        return;
    }
    cfg.set_permission_mode(to);
    let ev = Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        EventMsg::PermissionModeChanged(PermissionModeChangedEvent { from, to }),
    );
    fan_out_session(session_subs, &session_seq, &ev);
    let guard = turn_subs.lock();
    for tx in guard.values() {
        let _ = tx.try_send(ev.clone());
    }
    // v1.x:把 mode 切换落进 session JSONL(best-effort)。与 EventMsg 的
    // 广播不同,持久化是为了让 `--resume` / `/export` 能还原权限状态轨迹。
    // 单点覆盖 /mode slash、CyclePermissionMode、Bypass→Prompt 降级三条路径。
    //
    // v1.x 修复:`SessionMeta` 尚未落盘(首条 UserInput 未到 / 非恢复会话)
    // 时**不能**持久化本记录 —— 否则它会成为 jsonl 物理首行,而 rollout
    // 索引只认首行为 SessionMeta,整个会话会从 `/session` 列表消失。
    // 首条消息前切的模式由会话头落地时的初始模式通告补记(见 session_emitted 块)。
    if meta_written {
        persist_rollout_best_effort(&cfg, || RolloutRecord::PermissionModeChanged {
            from,
            to,
            at: chrono::Utc::now(),
        });
    }
    tracing::info!(?from, ?to, "permission mode changed");
}

// ── v1.x Plan mode:公共 mode-flip 纯函数 ──────────────────────────
//
// 主循环 spawn 版 waiter 与 tool_exec 阻塞版 dispatch 共用,避免 mode-flip
// 逻辑在两处漂移。两条路径只在「如何拿到 choice」上不同(spawn vs await),
// 落地动作(set permission_mode + 广播 / emit PlanRejected)完全一致。

/// Plan 审批的方向。决定同一个 [`PlanApprovalChoice`] 落到哪个目标 mode。
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanDirection {
    /// `ExitPlanMode`:批准后离开 Plan 模式进入执行。
    /// `AutoMode` → `AcceptEdits`;`ManualApprove` → `Prompt`。
    Exit,
    /// `EnterPlanMode`:批准后进入 Plan 模式(两种 choice 都切 `Plan`)。
    Enter,
}

/// 把用户审批决策落到会话级 `permission_mode` 并广播给所有订阅者。
///
/// - `AutoMode` / `ManualApprove` → 按 `direction` 计算 `target_mode`,
///   `cfg.set_permission_mode(target)` + 广播 `PermissionModeChanged`
/// - `Revise` → `Exit` 方向 emit `PlanRejected`(让 TUI 关 modal、焦点回输入框);
///   `Enter` 方向静默(不进入 plan 模式)
///
/// 已处于目标 mode 时 no-op(重入保护)。不 persist mode 切换 —— 与原 spawn
/// waiter 行为一致(`apply_permission_mode_change` 的 persist 只覆盖 slash 路径)。
#[allow(clippy::too_many_arguments)]
async fn apply_plan_approval_choice(
    choice: zhuye_protocol::PlanApprovalChoice,
    plan_id: PlanId,
    direction: PlanDirection,
    cfg: &AgentConfig,
    sub_id: &str,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
) {
    use zhuye_protocol::PlanApprovalChoice as C;
    match choice {
        C::AutoMode | C::ManualApprove => {
            let target_mode = match direction {
                PlanDirection::Exit => match choice {
                    C::AutoMode => PermissionMode::AcceptEdits,
                    C::ManualApprove => PermissionMode::Prompt,
                    C::Revise => unreachable!("Revise 已在下方分支处理"),
                },
                PlanDirection::Enter => PermissionMode::Plan,
            };
            let from = cfg.permission_mode();
            if from == target_mode {
                // 已处于目标 mode(罕见但可能 —— 重入 EnterPlanMode)。
                tracing::debug!(
                    plan_id = %plan_id,
                    ?from,
                    "plan approval approved but already in target mode; no-op"
                );
                // no-op 路径同样要发关闭事件:Exit 方向的 plan_approval
                // 提示条靠 `PlanApproved` 事件关闭(TUI 不做乐观关闭),
                // 缺了它提示条会挂死。
                if matches!(direction, PlanDirection::Exit) {
                    fan_out_session_reliable(
                        session_subs,
                        &session_seq,
                        &Event::new(
                            sub_id,
                            EventMsg::PlanApproved(PlanApprovedEvent { plan_id }),
                        ),
                    )
                    .await;
                }
                return;
            }
            cfg.set_permission_mode(target_mode);
            // v1.x 修复:审批触发的模式切换**补落盘**。此前只有 slash /
            // SetPermissionMode 路径持久化 PermissionModeChanged —— 审批
            // 批准(AutoMode→AcceptEdits / ManualApprove→Prompt)不落盘,
            // 会话重开时 bind 取最后一条记录,已批准退出的会话「幽灵复活」
            // 为 Plan 模式。极序竞态(pre-meta 弹窗被答,此记录先于
            // SessionMeta 落盘)由 rollout 索引的前缀扫描兜底。
            persist_rollout_best_effort(cfg, || RolloutRecord::PermissionModeChanged {
                from,
                to: target_mode,
                at: chrono::Utc::now(),
            });
            let ev = Event::new(
                sub_id,
                EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                    from,
                    to: target_mode,
                }),
            );
            // 关键回执:丢失会让客户端权限状态漂移,必须可靠投递。
            fan_out_session_reliable(session_subs, &session_seq, &ev).await;
            // Exit 方向(ExitPlanMode 审批)补发 `PlanApproved`:TUI 的
            // plan_approval 提示条不乐观关闭,靠此事件「关闭提示条 + 推
            // ✓ Plan approved 确认行」同帧完成。协议里该事件早已定义
            // (与 PlanRejected 配对),此前引擎从未 emit —— 确认行是死代码。
            if matches!(direction, PlanDirection::Exit) {
                fan_out_session_reliable(
                    session_subs,
                    &session_seq,
                    &Event::new(
                        sub_id,
                        EventMsg::PlanApproved(PlanApprovedEvent { plan_id }),
                    ),
                )
                .await;
            }
            tracing::info!(
                plan_id = %plan_id,
                ?from,
                ?target_mode,
                "plan mode transition committed"
            );
        }
        C::Revise => match direction {
            PlanDirection::Exit => {
                // 留在 plan 模式,不改 permission mode;emit `PlanRejected`
                // 让 TUI 关闭 modal 并把焦点还给输入框(用户输入反馈继续 plan)。
                tracing::info!(
                    plan_id = %plan_id,
                    "plan approval: user chose to revise (stay in plan mode)"
                );
                let reject_reason = Some("user wants to revise the plan".to_string());
                persist_rollout_best_effort(cfg, || RolloutRecord::PlanRejected {
                    plan_id,
                    reason: reject_reason.clone(),
                    at: chrono::Utc::now(),
                });
                let ev = Event::new(
                    sub_id,
                    EventMsg::PlanRejected(PlanRejectedEvent {
                        plan_id,
                        reason: reject_reason,
                    }),
                );
                // 审批拒绝回执同样关键:丢失会让 TUI 的 plan modal 挂死。
                fan_out_session_reliable(session_subs, &session_seq, &ev).await;
            }
            PlanDirection::Enter => {
                tracing::info!(
                    plan_id = %plan_id,
                    "plan enter: user chose not to enter plan mode"
                );
                // Enter 的 Revise = 不进入,留当前 mode;无事件。
            }
        },
    }
}

/// v1.x Plan mode:把 plan approval 决策路由到 `PermissionMode` 翻转。
///
/// 由 `Op::EnterPlanMode` / `Op::ExitPlanMode` 触发:
/// - 阻塞在 `rx.await` 等待 `Op::PlanApproval` 的决策
/// - `Approve` / `ApproveForSession` → `cfg.set_permission_mode(target)` +
///   emit `EventMsg::PermissionModeChanged { from, to }`
/// - `Deny { reason }` → emit `EventMsg::PlanRejected { plan_id, reason }`
/// - rx channel 关闭(cancel / caller drop)→ 静默退出,不发事件
///
/// 函数 spawn 到独立 task,因为 `submission_loop` 的主循环要立即回到
/// `sub_rx.recv()` 处理后续 `Op::PlanApproval`,而 plan 决策可能在很久
/// 之后(用户离开键盘几小时)才到。
#[allow(clippy::too_many_arguments)]
fn spawn_plan_approval_waiter(
    rx: tokio::sync::oneshot::Receiver<zhuye_protocol::PlanApprovalChoice>,
    plan_id: PlanId,
    cfg: AgentConfig,
    sub_id: String,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
) {
    tokio::spawn(async move {
        let choice = match rx.await {
            Ok(c) => c,
            Err(_) => {
                tracing::debug!(
                    plan_id = %plan_id,
                    "plan approval waiter cancelled (caller dropped or session shutdown)"
                );
                return;
            }
        };
        apply_plan_approval_choice(
            choice,
            plan_id,
            PlanDirection::Exit,
            &cfg,
            &sub_id,
            &session_subs,
            Arc::clone(&session_seq),
        )
        .await;
    });
}

/// EnterPlan 路径(`dispatch_plan_request`)的简化 waiter:审批通过 → 切到
/// `Plan` 模式;否则留在原模式。与 `spawn_plan_approval_waiter` 分开,因为
/// EnterPlan 的语义是"请求进入 plan 模式"(目标固定 Plan),而非 ready 路径
/// 的"选择如何执行"(AutoMode/ManualApprove/Revise)。
fn spawn_plan_enter_waiter(
    rx: tokio::sync::oneshot::Receiver<zhuye_protocol::PlanApprovalChoice>,
    plan_id: PlanId,
    cfg: AgentConfig,
    sub_id: String,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
) {
    tokio::spawn(async move {
        let choice = match rx.await {
            Ok(c) => c,
            Err(_) => {
                tracing::debug!(
                    plan_id = %plan_id,
                    "plan enter waiter cancelled (caller dropped or session shutdown)"
                );
                return;
            }
        };
        apply_plan_approval_choice(
            choice,
            plan_id,
            PlanDirection::Enter,
            &cfg,
            &sub_id,
            &session_subs,
            Arc::clone(&session_seq),
        )
        .await;
    });
}

/// v1.x Plan mode:LTM 通过 `Op::EnterPlanMode` 或 LLM 通过
/// `EnterPlanModeTool` 进入 Plan mode 的统一入口。
///
/// 1. 生成 `PlanId` 并在 `plan_approval_gate` 注册 oneshot waiter
///    —— 必须在 emit 事件**之前**注册,以防 TUI 在事件到达前已发出
///    `Op::PlanApproval` 导致 decision 丢失。
/// 2. emit `PlanRequest { task }` 给 TUI 弹 modal 审批。
/// 3. `spawn_plan_approval_waiter` 阻塞等待用户决策,审批通过才真正
///    翻转 `PermissionMode`。
///
/// 该 helper 由 `submission_loop` 主循环的 `Op::EnterPlanMode` 分支
/// 与 `tool_exec` 在检测到 `EnterPlanModeTool` 成功调用后共用,确保
/// 两条路径走完全相同的「注册 → emit → spawn waiter」序列。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_plan_request(
    gate: &Arc<PlanApprovalGate>,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
    cfg: AgentConfig,
    task: String,
    meta_written: bool,
) {
    // 已在 Plan 模式：EnterPlanMode 是冗余调用（用户已选择计划模式），
    // 不再发 PlanRequest 让客户端弹确认框。与 tool_exec 的工具路径守卫
    // 同口径，补上 Op 路径。
    if cfg.permission_mode() == PermissionMode::Plan {
        tracing::info!(%task, "EnterPlanMode requested but already in Plan mode; skipping PlanRequest");
        return;
    }
    let plan_id = PlanId::new();
    // v1.12:带摘要注册 —— 挂起交互查询面(plan 类)可见规划目标。
    let rx = gate.register_with_summary(plan_id, task.clone(), serde_json::json!({ "task": task }));
    // v1.x:把 PlanRequest 落进 session JSONL,让 resume / export 能还原 plan 起点。
    // v1.x 修复:SessionMeta 未落盘时跳过(与 apply_permission_mode_change 同理
    // —— 首行必须是 SessionMeta,否则 rollout 索引丢弃整个会话)。
    // tool_exec(LLM 工具)路径恒在首条 UserInput 之后,meta 必已写。
    let request_at = chrono::Utc::now();
    if meta_written {
        persist_rollout_best_effort(&cfg, || RolloutRecord::PlanRequest {
            plan_id,
            task: task.clone(),
            at: request_at,
        });
    }
    if turn_tx
        .send(Event::new(
            sub_id.clone(),
            EventMsg::PlanRequest(PlanRequestEvent {
                plan_id,
                task: task.clone(),
            }),
        ))
        .await
        .is_err()
    {
        tracing::warn!(
            plan_id = %plan_id,
            "turn_tx dropped before PlanRequest could be delivered; waiter will be cancelled"
        );
        // 不需要显式 cancel:oneshot::Receiver drop 后 rx.await 返回 Err,
        // waiter 静默退出。
        return;
    }
    tracing::info!(plan_id = %plan_id, %task, "plan request emitted");
    spawn_plan_enter_waiter(
        rx,
        plan_id,
        cfg,
        sub_id,
        session_subs.clone(),
        Arc::clone(&session_seq),
    );
}

/// v1.x Plan mode:LLM / slash 退出 Plan mode 的统一入口。
///
/// `markdown` 是已经过 fallback 解析的真实字符串(`tool_exec` 路径会
/// 优先用 `args["markdown"]` → `state.latest_content` 末段 assistant
/// 文本 → [`FALLBACK_PLAN_MARKDOWN`];slash 路径只到 fallback)。行为
/// 与 [`dispatch_plan_request`] 对称。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_plan_ready(
    gate: &Arc<PlanApprovalGate>,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
    cfg: AgentConfig,
    markdown: String,
    meta_written: bool,
) {
    let plan_id = PlanId::new();
    // v1.12:带摘要注册(取 plan 预览,截断交给 gate 侧 registry 摘要约定)。
    let rx = gate.register_with_summary(
        plan_id,
        markdown.chars().take(120).collect::<String>(),
        serde_json::json!({ "markdown": markdown }),
    );
    // 把 plan 落盘成持久产物(`<workspace>/.zhuye/plan/<plan_id>.md`)。
    // best-effort:失败返回 None,不阻断下面的 PlanReady 发送。
    let plan_path = persist_plan_markdown(&cfg.current_workspace(), plan_id, &markdown);
    // v1.x:同步把 PlanReady(markdown 全文 + path)落进 session JSONL。
    // 与 .md 双写:JSONL 让 session 完整可还原 / 可 export,.md 给 LLM cat 引用。
    // v1.x 修复:SessionMeta 未落盘时跳过 JSONL 记录(首行必须是 SessionMeta,
    // 见 dispatch_plan_request 同款守卫);.md 产物按 plan_id 独立命名,无首行约束。
    let ready_at = chrono::Utc::now();
    let ready_path = plan_path.clone();
    let ready_markdown = markdown.clone();
    if meta_written {
        persist_rollout_best_effort(&cfg, || RolloutRecord::PlanReady {
            plan_id,
            markdown: ready_markdown,
            path: ready_path,
            at: ready_at,
        });
    }
    if turn_tx
        .send(Event::new(
            sub_id.clone(),
            EventMsg::PlanReady(PlanReadyEvent {
                plan_id,
                markdown: markdown.clone(),
                path: plan_path,
            }),
        ))
        .await
        .is_err()
    {
        tracing::warn!(
            plan_id = %plan_id,
            "turn_tx dropped before PlanReady could be delivered; waiter will be cancelled"
        );
        return;
    }
    tracing::info!(
        plan_id = %plan_id,
        markdown_chars = markdown.len(),
        "plan ready emitted"
    );
    spawn_plan_approval_waiter(
        rx,
        plan_id,
        cfg,
        sub_id,
        session_subs.clone(),
        Arc::clone(&session_seq),
    );
}

// ── v1.x Plan mode:tool_exec 专用阻塞版 dispatch ────────────────────
//
// 与上方 spawn 版的关键差异:`tool_exec` 是 agent 图节点,返回值决定图的走向。
// 若像主循环那样把 waiter spawn 到后台再立即返回,agent 图会继续推进
// (PreLoop → ModelCall),在 plan 未批准时就开始写代码 —— 这正是本修复要消除
// 的 bug。因此图节点路径**必须同步 await** 用户决策。
//
// 两条路径共用 [`apply_plan_approval_choice`] 落地 mode 切换,保证语义一致。

/// `tool_exec` 检测到 LLM 调 `ExitPlanModeTool` 成功后,改调本函数:
/// emit `PlanReady` 后**同步 await** 用户 `Op::PlanApproval` 决策,绝不 spawn。
///
/// 配合 `cfg.cancel` 保证 session Shutdown 时能退出,避免图节点永久挂起。
/// 返回用户 `choice`;`None` = waiter 被 cancel 或 `turn_tx` 提前 drop。
/// `tool_exec` 拿到任意返回后照常走 `PreLoop` —— 此时 mode 已翻转
/// (Approve)或仍处 Plan(Revise / cancel),下一轮按新 mode 自然推进。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_plan_ready_blocking(
    gate: &Arc<PlanApprovalGate>,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
    cfg: AgentConfig,
    markdown: String,
    turn_cancel: tokio_util::sync::CancellationToken,
) -> Option<zhuye_protocol::PlanApprovalChoice> {
    let plan_id = PlanId::new();
    // v1.12:带摘要注册(同 spawn 版,挂起交互查询面可见 plan 预览)。
    let rx = gate.register_with_summary(
        plan_id,
        markdown.chars().take(120).collect::<String>(),
        serde_json::json!({ "markdown": markdown }),
    );
    // plan 落盘(与 spawn 版一致,best-effort;失败降级为 None path)。
    let plan_path = persist_plan_markdown(&cfg.current_workspace(), plan_id, &markdown);
    let ready_at = chrono::Utc::now();
    let ready_path = plan_path.clone();
    let ready_markdown = markdown.clone();
    persist_rollout_best_effort(&cfg, || RolloutRecord::PlanReady {
        plan_id,
        markdown: ready_markdown,
        path: ready_path,
        at: ready_at,
    });
    if turn_tx
        .send(Event::new(
            sub_id.clone(),
            EventMsg::PlanReady(PlanReadyEvent {
                plan_id,
                markdown: markdown.clone(),
                path: plan_path,
            }),
        ))
        .await
        .is_err()
    {
        let _ = gate.cancel(plan_id);
        tracing::warn!(
            plan_id = %plan_id,
            "turn_tx dropped before PlanReady could be delivered; blocking dispatch aborted"
        );
        return None;
    }
    tracing::info!(
        plan_id = %plan_id,
        markdown_chars = markdown.len(),
        "plan ready emitted (blocking); awaiting user decision in tool_exec"
    );
    // v1.x 修复:select 监听**回合级**令牌(`NodeContext.cancel`,Op::Interrupt
    // 经在飞回合表 cancel 它)。它是会话令牌的 child:`Op::Shutdown` 级联
    // 取消依旧覆盖。此前这里监听 cfg.cancel(会话级),plan 审批弹窗待决时
    // 按停止/Interrupt 完全唤不醒等待,turn 悬挂在审批上(TurnAborted 不发、
    // active_turns 残留)—— GUI「停止按钮不再静默失效」在 plan 审批上的盲区。
    let cancel = turn_cancel;
    tokio::select! {
        c = rx => match c {
            Ok(choice) => {
                apply_plan_approval_choice(
                    choice, plan_id, PlanDirection::Exit,
                    &cfg, &sub_id, session_subs, session_seq.clone(),
                ).await;
                Some(choice)
            }
            Err(_) => {
                let _ = gate.cancel(plan_id);
                tracing::debug!(
                    plan_id = %plan_id,
                    "blocking plan waiter cancelled (caller dropped or gate cleared)"
                );
                None
            }
        },
        _ = cancel.cancelled() => {
            let _ = gate.cancel(plan_id);
            tracing::info!(
                plan_id = %plan_id,
                "turn cancelled while awaiting plan approval (Interrupt/Shutdown); aborting blocking dispatch"
            );
            None
        }
    }
}

/// `tool_exec` 检测到 LLM 调 `EnterPlanModeTool` 成功后,改调本函数:
/// emit `PlanRequest` 后同步 await 用户决策。语义对称 [`dispatch_plan_ready_blocking`]。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_plan_request_blocking(
    gate: &Arc<PlanApprovalGate>,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
    cfg: AgentConfig,
    task: String,
    turn_cancel: tokio_util::sync::CancellationToken,
) -> Option<zhuye_protocol::PlanApprovalChoice> {
    // 已在 Plan 模式：同 spawn 版守卫，不注册 waiter / 不发 PlanRequest。
    if cfg.permission_mode() == PermissionMode::Plan {
        tracing::info!(%task, "EnterPlanMode requested but already in Plan mode; skipping PlanRequest");
        return None;
    }
    let plan_id = PlanId::new();
    // v1.12:带摘要注册(同 spawn 版)。
    let rx = gate.register_with_summary(plan_id, task.clone(), serde_json::json!({ "task": task }));
    let request_at = chrono::Utc::now();
    persist_rollout_best_effort(&cfg, || RolloutRecord::PlanRequest {
        plan_id,
        task: task.clone(),
        at: request_at,
    });
    if turn_tx
        .send(Event::new(
            sub_id.clone(),
            EventMsg::PlanRequest(PlanRequestEvent {
                plan_id,
                task: task.clone(),
            }),
        ))
        .await
        .is_err()
    {
        let _ = gate.cancel(plan_id);
        tracing::warn!(
            plan_id = %plan_id,
            "turn_tx dropped before PlanRequest could be delivered; blocking dispatch aborted"
        );
        return None;
    }
    tracing::info!(
        plan_id = %plan_id,
        %task,
        "plan request emitted (blocking); awaiting user decision in tool_exec"
    );
    // v1.x 修复:与 dispatch_plan_ready_blocking 同款 —— 监听回合级令牌
    // (Interrupt / Shutdown 均可唤醒),而非会话级 cfg.cancel。
    let cancel = turn_cancel;
    tokio::select! {
        c = rx => match c {
            Ok(choice) => {
                apply_plan_approval_choice(
                    choice, plan_id, PlanDirection::Enter,
                    &cfg, &sub_id, session_subs, session_seq.clone(),
                ).await;
                Some(choice)
            }
            Err(_) => {
                let _ = gate.cancel(plan_id);
                None
            }
        },
        _ = cancel.cancelled() => {
            let _ = gate.cancel(plan_id);
            tracing::info!(
                plan_id = %plan_id,
                "turn cancelled while awaiting plan-entry approval (Interrupt/Shutdown); aborting blocking dispatch"
            );
            None
        },
    }
}

/// v1.x Plan mode:`Op::ExitPlanMode`(slash `/exit-plan`)与
/// `tool_exec` 在 LLM 调 `ExitPlanModeTool` 但**省略 markdown**
/// 时共用的确定性回退。**不**显示 placeholder 之类的非确定性
/// 字符串 —— 让 TUI / 集成测试可以稳定断言。
pub(crate) const FALLBACK_PLAN_MARKDOWN: &str = "(plan markdown not provided — pass `markdown` to ExitPlanModeTool or supply plan content in your prior assistant turn)";

/// plan markdown 落盘目录,相对于工作区根(`<workspace>/.zhuye/plan/`)。
///
/// 与 `zhuye-rollout` 的 `DEFAULT_ROLLOUT_DIR = ".zhuye/sessions"`、
/// `zhuye-telemetry` 的 `DEFAULT_TRACES_DIR = ".zhuye/traces"` 同级,
/// 让 plan 成为可引用、可 `cat` 的持久产物(而非只在内存里飘一次的事件载荷)。
/// 注:`detect_project_root` 已把 `.zhuye/` 列为项目根标记,此目录天然契合。
pub(crate) const DEFAULT_PLAN_DIR: &str = ".zhuye/plan";

/// 把 plan markdown 落盘到 `<workspace>/.zhuye/plan/<plan_id>.md`。
///
/// best-effort:写盘失败只 `tracing::warn!` 并返回 `None`,**不**阻断
/// `PlanReady` 事件发送——渲染永远不依赖落盘成功(降级为旧的无文件行为)。
/// `create_dir_all` 保证 `.zhuye/plan/` 缺失时自动建出。
///
/// 这是 core 侧的框架行为(像 sessions/traces 那样自动落盘),不经
/// `PlanModeGate` hook,因此不受 Plan 模式只读约束。
fn persist_plan_markdown(
    workspace: &std::path::Path,
    plan_id: PlanId,
    markdown: &str,
) -> Option<std::path::PathBuf> {
    let dir = workspace.join(DEFAULT_PLAN_DIR);
    let path = dir.join(format!("{plan_id}.md"));
    match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, markdown)) {
        Ok(()) => {
            tracing::info!(plan_id = %plan_id, path = %path.display(), "plan markdown persisted");
            Some(path)
        }
        Err(e) => {
            tracing::warn!(plan_id = %plan_id, error = %e, "failed to persist plan markdown");
            None
        }
    }
}

/// v1.2 P0:把一批 `UserInputItem` 转成原子化的用户消息。
///
/// 所有 Text / Image / File item 合并进同一个 `UserContent.blocks` 数组,
/// 保证 provider 收到图文混排而非多个割裂的连续 user role。Text-only 单
/// item 与旧实现完全一致。
/// `LocalImage` 按路径读图(相对 workspace 解析)转内联 `Image` 块,
/// `Skill` 解析正文以 `<skill>` 文本块注入(与 `load_skill` 工具的上下文
/// 效果一致,但不激活工具集),`QuestionAnswer` 在消息层仍为 `None` ——
/// 它在 `Op::UserInput` 分支上游经 question gate 完成路径消费,语义是
/// "回答挂起的问题",不是对话内容。
///
/// v1.x 新增 `File` 分支 —— 把文件 mention 展开为带路径标注的文本块
/// (`@<path>` 或 `@<path>:L<start>-L<end>`)。真实读取由 LLM `/read`
/// 工具按需触发(避免无谓 IO 与抽象泄露)。
fn user_input_items_to_messages(
    items: Vec<UserInputItem>,
    workspace: &std::path::Path,
) -> Vec<ChatMessage> {
    let blocks: Vec<zhuye_llm::ContentBlock> = items
        .into_iter()
        .filter_map(|item| match item {
            UserInputItem::Text { text } => Some(zhuye_llm::ContentBlock::Text { text }),
            UserInputItem::Image { data, mime_type } => {
                Some(zhuye_llm::ContentBlock::Image { data, mime_type })
            }
            UserInputItem::File { path, range } => {
                let annotation = match range {
                    Some(r) => format!("@{}:L{}-L{}", path, r.start_line, r.end_line),
                    None => format!("@{}", path),
                };
                Some(zhuye_llm::ContentBlock::Text { text: annotation })
            }
            UserInputItem::LocalImage { path } => {
                let resolved = if path.is_absolute() {
                    path
                } else {
                    workspace.join(&path)
                };
                let Some(mime) = image_mime_of(resolved.extension().and_then(|e| e.to_str()))
                else {
                    tracing::warn!(
                        path = %resolved.display(),
                        "local_image: 不认识的图片扩展名,跳过该 item"
                    );
                    return None;
                };
                match std::fs::read(&resolved) {
                    Ok(data) => Some(zhuye_llm::ContentBlock::Image {
                        data,
                        mime_type: mime.to_string(),
                    }),
                    Err(e) => {
                        tracing::warn!(
                            path = %resolved.display(),
                            error = %e,
                            "local_image: 图片读取失败,跳过该 item"
                        );
                        None
                    }
                }
            }
            UserInputItem::Skill { name, .. } => match load_skill_body(workspace, &name) {
                Some(body) => Some(zhuye_llm::ContentBlock::Text {
                    text: format!("<skill name=\"{name}\">\n{body}\n</skill>"),
                }),
                None => Some(zhuye_llm::ContentBlock::Text {
                    text: format!("[skill not found: {name}]"),
                }),
            },
            UserInputItem::QuestionAnswer { .. } => None,
        })
        .collect();
    if blocks.is_empty() {
        Vec::new()
    } else {
        vec![ChatMessage::User(zhuye_llm::UserContent { blocks })]
    }
}

/// 由扩展名推断图片 MIME;不认识的扩展名返回 `None`(调用方跳过)。
fn image_mime_of(ext: Option<&str>) -> Option<&'static str> {
    let lower = ext?.to_ascii_lowercase();
    match lower.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// 就地 skill 激活的正文解析:依次找 workspace 与用户目录下的
/// `<dir>/skills/<name>/SKILL.md`,返回 frontmatter 之后的正文。
/// 两处都不存在 / 解析失败时返回 `None`。
fn load_skill_body(workspace: &std::path::Path, name: &str) -> Option<String> {
    let mut candidates = vec![
        workspace
            .join(".zhuye")
            .join("skills")
            .join(name)
            .join("SKILL.md"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(
            std::path::PathBuf::from(home)
                .join(".zhuye")
                .join("skills")
                .join(name)
                .join("SKILL.md"),
        );
    }
    for path in candidates {
        if let Ok(meta) = zhuye_skills::loader::parse_skill_file(&path) {
            return Some(meta.body);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::RolloutError;

    #[test]
    fn provider_of_strips_model_name() {
        assert_eq!(provider_of("openai/gpt-4o"), "openai");
        assert_eq!(provider_of("claude-3"), "unknown");
    }

    #[test]
    fn user_input_text_remains_single_user_text_block() {
        let messages = user_input_items_to_messages(
            vec![UserInputItem::Text {
                text: "hello".into(),
            }],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 1);
                match &content.blocks[0] {
                    zhuye_llm::ContentBlock::Text { text } => assert_eq!(text, "hello"),
                    other => panic!("expected text block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn user_input_text_and_image_become_ordered_blocks() {
        let png = vec![0x89, 0x50, 0x4e, 0x47];
        let messages = user_input_items_to_messages(
            vec![
                UserInputItem::Text {
                    text: "describe this".into(),
                },
                UserInputItem::Image {
                    data: png.clone(),
                    mime_type: "image/png".into(),
                },
            ],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 2);
                assert!(matches!(
                    &content.blocks[0],
                    zhuye_llm::ContentBlock::Text { text } if text == "describe this"
                ));
                match &content.blocks[1] {
                    zhuye_llm::ContentBlock::Image { data, mime_type } => {
                        assert_eq!(data, &png);
                        assert_eq!(mime_type, "image/png");
                    }
                    other => panic!("expected image block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn image_only_input_becomes_user_image_message() {
        let messages = user_input_items_to_messages(
            vec![UserInputItem::Image {
                data: vec![1, 2, 3],
                mime_type: "image/jpeg".into(),
            }],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => assert!(matches!(
                &content.blocks[0],
                zhuye_llm::ContentBlock::Image { mime_type, .. } if mime_type == "image/jpeg"
            )),
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_items_alone_produce_no_messages() {
        // 不存在的图片路径:读取失败 → warn + 跳过(fail-soft),无消息。
        let messages = user_input_items_to_messages(
            vec![UserInputItem::LocalImage {
                path: std::path::PathBuf::from("x.png"),
            }],
            std::path::Path::new("."),
        );
        assert!(messages.is_empty());
    }

    #[test]
    fn local_image_file_becomes_inline_image_block() {
        let dir = std::env::temp_dir().join(format!("zhuye-li-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("pic.PNG");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        let messages = user_input_items_to_messages(
            vec![UserInputItem::LocalImage { path: img }],
            std::path::Path::new("."),
        );
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => match &content.blocks[0] {
                zhuye_llm::ContentBlock::Image { data, mime_type } => {
                    assert_eq!(data, &b"\x89PNG\r\n\x1a\n".to_vec());
                    assert_eq!(mime_type, "image/png");
                }
                other => panic!("expected image block, got {other:?}"),
            },
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn skill_item_injects_body_and_notfound_note() {
        let dir = std::env::temp_dir().join(format!("zhuye-skill-{}", std::process::id()));
        let skill_dir = dir.join(".zhuye").join("skills").join("inline-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: inline-skill\ndescription: d\n---\nINLINE_SKILL_BODY",
        )
        .unwrap();
        let messages = user_input_items_to_messages(
            vec![
                UserInputItem::Skill {
                    name: "inline-skill".into(),
                    args: None,
                },
                UserInputItem::Skill {
                    name: "nope".into(),
                    args: None,
                },
            ],
            &dir,
        );
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 2);
                match &content.blocks[0] {
                    zhuye_llm::ContentBlock::Text { text } => {
                        assert!(text.contains("<skill name=\"inline-skill\">"), "{text}");
                        assert!(text.contains("INLINE_SKILL_BODY"), "{text}");
                    }
                    other => panic!("expected text block, got {other:?}"),
                }
                match &content.blocks[1] {
                    zhuye_llm::ContentBlock::Text { text } => {
                        assert_eq!(text, "[skill not found: nope]");
                    }
                    other => panic!("expected text block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    // ── v1.x Plan 模式:计划请求分发 ──
    //
    // 验证两条统一入口(slash `Op` 路径 + LLM tool_exec 路径共享)在调用后:
    // 1. 在 `plan_approval_gate` 注册了 waiter(可被 `complete_plan_approval`
    //    解析回 decision,即 oneshot 存在)。
    // 2. 经 `turn_tx` 发出 `PlanRequest { task }` / `PlanReady { plan_id, markdown }`
    //    事件,且 markdown 是真实传入的字符串而非 placeholder。
    //
    // 不验证模式翻转 / waiter task 唤醒 —— 那是 `spawn_plan_approval_waiter`
    // 的职责,已在 TUI reducer snapshot + unit 测试覆盖。

    fn test_cfg() -> AgentConfig {
        // 最小可用的 `AgentConfig`。`spawn_plan_approval_waiter` 持有 cfg 但
        // 仅在 user 决策到达后才读写 `permission_mode` —— 测试在收到事件后
        // 立即 drop cfg / waiters,waiter task 因 oneshot drop 而静默退出,
        // 不会真正触发 mode 翻转。
        AgentConfig::new("anthropic/x", "/tmp")
    }

    #[tokio::test]
    async fn dispatch_plan_request_emits_plan_request_and_registers_waiter() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cfg = test_cfg();

        dispatch_plan_request(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            turn_tx,
            "sub-1".to_string(),
            cfg,
            "refactor auth".to_string(),
            true,
        )
        .await;

        // 事件应到达 turn_tx,且为 PlanRequest { task }。
        let ev = turn_rx.recv().await.expect("PlanRequest event missing");
        match ev.msg {
            EventMsg::PlanRequest(req) => {
                assert_eq!(req.task, "refactor auth");
            }
            other => panic!("expected PlanRequest, got {other:?}"),
        }
        // gate 上应有一个 pending waiter(registration 成功)。
        assert_eq!(
            gate.waiters().lock().len(),
            1,
            "dispatch_plan_request should register exactly one waiter"
        );
    }

    #[tokio::test]
    async fn dispatch_plan_request_skips_when_already_in_plan_mode() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        // 用户已显式选择计划模式：EnterPlanMode 是冗余调用，不得再发
        // PlanRequest（否则客户端会弹「进入计划模式？」确认框）。
        let cfg = test_cfg().with_initial_permission_mode(PermissionMode::Plan);

        dispatch_plan_request(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            turn_tx,
            "sub-1".to_string(),
            cfg,
            "refactor auth".to_string(),
            true,
        )
        .await;

        assert!(
            turn_rx.try_recv().is_err(),
            "already in Plan mode must not emit PlanRequest"
        );
        assert_eq!(
            gate.waiters().lock().len(),
            0,
            "already in Plan mode must not register a plan waiter"
        );
    }

    #[tokio::test]
    async fn dispatch_plan_ready_emits_plan_ready_with_real_markdown() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cfg = test_cfg();
        let markdown = "## Plan\n1. read foo.rs\n2. edit bar.rs".to_string();

        dispatch_plan_ready(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            turn_tx,
            "sub-1".to_string(),
            cfg,
            markdown.clone(),
            true,
        )
        .await;

        let ev = turn_rx.recv().await.expect("PlanReady event missing");
        match ev.msg {
            EventMsg::PlanReady(ready) => {
                assert_eq!(
                    ready.markdown, markdown,
                    "PlanReady.markdown must be the caller-supplied markdown, not a placeholder"
                );
                assert!(
                    !ready.markdown.contains("placeholder"),
                    "placeholder string must not leak into PlanReady.markdown"
                );
            }
            other => panic!("expected PlanReady, got {other:?}"),
        }
        assert_eq!(
            gate.waiters().lock().len(),
            1,
            "dispatch_plan_ready should register exactly one waiter"
        );
    }

    #[tokio::test]
    async fn dispatch_plan_ready_blocking_blocks_until_plan_approval() {
        // 核心修复不变量:阻塞版 dispatch 在用户 PlanApproval 到达前必须
        // 挂起(与 spawn 版的关键差异)。这是 tool_exec 不再「未批准就推进」
        // 的保证 —— 若此测试失败,说明 agent 图会在 plan 审批前继续跑。
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cfg = test_cfg();

        let gate_for_task = gate.clone();
        let subs_for_task = session_subs.clone();
        let task = tokio::spawn(async move {
            dispatch_plan_ready_blocking(
                &gate_for_task,
                &subs_for_task,
                session_seq.clone(),
                turn_tx,
                "sub-blk".into(),
                cfg,
                "## Plan".into(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        });

        // 1. 必须先 emit PlanReady(且 register 了 waiter)。
        let ev = turn_rx.recv().await.expect("PlanReady event missing");
        let plan_id = match ev.msg {
            EventMsg::PlanReady(pr) => pr.plan_id,
            other => panic!("expected PlanReady, got {other:?}"),
        };

        // 2. 未投递决策,task 必须仍在阻塞。用 sleep + is_finished 非阻塞探测。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !task.is_finished(),
            "blocking dispatch must not return before PlanApproval arrives"
        );

        // 3. 投递 AutoMode → task 解除阻塞,返回 Some(AutoMode)。
        assert!(gate.complete(plan_id, zhuye_protocol::PlanApprovalChoice::AutoMode));
        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("dispatch must unblock after PlanApproval")
            .expect("task panicked");
        assert_eq!(choice, Some(zhuye_protocol::PlanApprovalChoice::AutoMode));
    }

    #[tokio::test]
    async fn dispatch_plan_ready_blocking_returns_none_on_cancel() {
        // Shutdown 语义(级联):dispatch 监听回合级 child token,父级
        // cfg.cancel.cancel()(Op::Shutdown)必须级联唤醒并返回 None。
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cfg = test_cfg();
        let cancel = cfg.cancel.clone();
        let turn_token = cfg.cancel.child_token();

        let gate_for_task = gate.clone();
        let subs_for_task = session_subs.clone();
        let task = tokio::spawn(async move {
            dispatch_plan_ready_blocking(
                &gate_for_task,
                &subs_for_task,
                session_seq.clone(),
                turn_tx,
                "sub-cancel".into(),
                cfg,
                "## Plan".into(),
                turn_token,
            )
            .await
        });

        // 等 emit 完成确认 dispatch 已进入阻塞等待,再触发 cancel(避免 race)。
        turn_rx.recv().await.expect("PlanReady event missing");
        cancel.cancel();

        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cancel must unblock the dispatch")
            .expect("task panicked");
        assert_eq!(
            choice, None,
            "cancel must abort blocking dispatch with None"
        );
    }

    /// v1.x 修复回归:Op::Interrupt 只 cancel 回合级 child token —— 此前
    /// blocking dispatch 监听会话级 cfg.cancel,审批弹窗待决时按停止完全
    /// 唤不醒等待,turn 悬挂在审批上(TurnAborted 不发、active_turns 残留)。
    #[tokio::test]
    async fn dispatch_plan_ready_blocking_returns_none_on_turn_interrupt() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cfg = test_cfg();
        let turn_token = cfg.cancel.child_token();
        let cancel_handle = turn_token.clone();

        let gate_for_task = gate.clone();
        let subs_for_task = session_subs.clone();
        let task = tokio::spawn(async move {
            dispatch_plan_ready_blocking(
                &gate_for_task,
                &subs_for_task,
                session_seq.clone(),
                turn_tx,
                "sub-interrupt".into(),
                cfg,
                "## Plan".into(),
                turn_token,
            )
            .await
        });

        turn_rx.recv().await.expect("PlanReady event missing");
        // 仅取消回合令牌(Interrupt 语义),会话令牌不动。
        cancel_handle.cancel();
        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("turn interrupt must unblock the dispatch")
            .expect("task panicked");
        assert_eq!(
            choice, None,
            "turn-level cancel must abort blocking dispatch"
        );
    }

    /// v1.x 修复回归:审批触发的模式切换必须落盘 PermissionModeChanged ——
    /// 否则 bind/resume 取最后一条记录,已批准退出的会话「幽灵复活」为
    /// Plan 模式。
    #[tokio::test]
    async fn plan_approval_persists_permission_mode_change() {
        let captured = Arc::new(CapturingRecorder::default());
        let cfg = cfg_with_recorder(captured.clone());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // Enter 方向批准 → Plan。
        apply_plan_approval_choice(
            zhuye_protocol::PlanApprovalChoice::ManualApprove,
            PlanId::new(),
            PlanDirection::Enter,
            &cfg,
            "sub-appr",
            &session_subs,
            session_seq.clone(),
        )
        .await;
        assert!(matches!(
            cfg.permission_mode(),
            zhuye_protocol::PermissionMode::Plan
        ));

        // Exit 方向 AutoMode → AcceptEdits。
        apply_plan_approval_choice(
            zhuye_protocol::PlanApprovalChoice::AutoMode,
            PlanId::new(),
            PlanDirection::Exit,
            &cfg,
            "sub-appr",
            &session_subs,
            session_seq.clone(),
        )
        .await;
        yield_for_spawns().await;

        assert!(matches!(
            cfg.permission_mode(),
            zhuye_protocol::PermissionMode::AcceptEdits
        ));
        let recs = captured.0.lock().clone();
        let persisted: Vec<_> = recs
            .iter()
            .filter_map(|r| match r {
                RolloutRecord::PermissionModeChanged { to, .. } => Some(*to),
                _ => None,
            })
            .collect();
        assert_eq!(
            persisted,
            vec![
                zhuye_protocol::PermissionMode::Plan,
                zhuye_protocol::PermissionMode::AcceptEdits,
            ],
            "审批两跳的落盘顺序应为 Plan → AcceptEdits,实得 {recs:?}"
        );
    }

    #[tokio::test]
    async fn dispatch_plan_request_with_dropped_turn_tx_does_not_panic() {
        // turn_tx 提前 drop 时,helper 应记录 warn 并安全返回(oneshot Receiver
        // drop 后 waiter task 静默退出),不应 panic / hang。
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cfg = test_cfg();

        dispatch_plan_request(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            mpsc::channel::<Event>(8).0, // 立即丢弃 rx;tx 唯一引用在 helper 内
            "sub-2".to_string(),
            cfg,
            "task".to_string(),
            true,
        )
        .await;
        // waiter 已注册(注册在 send 失败之前),但 waiter task 会因 rx drop 退出。
        assert_eq!(gate.waiters().lock().len(), 1);
    }

    // ── v1.x:plan 事件落进 session JSONL 的端到端验证 ──────────────────
    //
    // CapturingRecorder 收集 record 调用,断言 dispatch_plan_ready /
    // dispatch_plan_request 真的把对应 RolloutRecord 写进了 recorder(而非
    // 只 emit 内存事件)。persist_rollout_best_effort 用 tokio::spawn,测试需
    // yield 一下让 spawn task 跑完。

    /// 测试用 recorder:把每次 record 调用收进 Vec,供断言。
    /// 包装 `parking_lot::Mutex<Vec<RolloutRecord>>`(与文件其余处同款锁)。
    #[derive(Debug, Default)]
    struct CapturingRecorder(parking_lot::Mutex<Vec<RolloutRecord>>);

    #[async_trait::async_trait]
    impl RolloutRecorder for CapturingRecorder {
        async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError> {
            self.0.lock().push(r);
            Ok(())
        }
        async fn replay(
            &self,
            _session_id: zhuye_protocol::ThreadId,
        ) -> Result<Vec<RolloutRecord>, RolloutError> {
            Ok(self.0.lock().clone())
        }
        async fn list_sessions(&self) -> Result<Vec<zhuye_protocol::SessionInfo>, RolloutError> {
            Ok(Vec::new())
        }
        async fn truncate_after(
            &self,
            _to_turn_id: Option<&TurnId>,
        ) -> Result<usize, RolloutError> {
            Ok(0)
        }
    }

    /// 构造注入了 CapturingRecorder 的 AgentConfig。
    fn cfg_with_recorder(captured: Arc<CapturingRecorder>) -> AgentConfig {
        let mut m4 = crate::config::default_m4_deps("test");
        m4.recorder = Some(captured as Arc<dyn RolloutRecorder>);
        AgentConfig::new("anthropic/x", "/tmp").with_m4(m4)
    }

    /// 等待 tokio::spawn 的 best-effort 落盘 task 完成(yield 让出执行权)。
    async fn yield_for_spawns() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn dispatch_plan_ready_persists_plan_ready_record() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let captured = Arc::new(CapturingRecorder::default());
        let cfg = cfg_with_recorder(captured.clone());
        let markdown = "## Plan\n1. read foo\n2. edit bar".to_string();

        dispatch_plan_ready(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            turn_tx,
            "sub-1".to_string(),
            cfg,
            markdown.clone(),
            true,
        )
        .await;
        // 消费 emit 的事件,避免 channel 积压。
        let _ = turn_rx.recv().await;

        yield_for_spawns().await;

        let recs = captured.0.lock().clone();
        let plan_ready = recs
            .iter()
            .find_map(|r| match r {
                RolloutRecord::PlanReady { markdown, .. } => Some(markdown.clone()),
                _ => None,
            })
            .expect("PlanReady record should be persisted");
        assert_eq!(plan_ready, markdown, "persisted markdown must match input");
    }

    #[tokio::test]
    async fn dispatch_plan_request_persists_plan_request_record() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let captured = Arc::new(CapturingRecorder::default());
        let cfg = cfg_with_recorder(captured.clone());

        dispatch_plan_request(
            &gate,
            &session_subs,
            Arc::clone(&session_seq),
            turn_tx,
            "sub-1".to_string(),
            cfg,
            "refactor auth".to_string(),
            true,
        )
        .await;
        let _ = turn_rx.recv().await;
        yield_for_spawns().await;

        let recs = captured.0.lock().clone();
        let task = recs
            .iter()
            .find_map(|r| match r {
                RolloutRecord::PlanRequest { task, .. } => Some(task.clone()),
                _ => None,
            })
            .expect("PlanRequest record should be persisted");
        assert_eq!(task, "refactor auth");
    }

    /// v1.x 修复:SessionMeta 未落盘(`meta_written = false`,即首条 UserInput
    /// 之前经 Op 触发 plan 流程)时,PlanRequest / PlanReady **不得**写进
    /// recorder —— 否则它们会成为 jsonl 物理首行,rollout 索引只认首行
    /// SessionMeta,整个会话会从列表消失(与 apply_permission_mode_change
    /// 同款守卫)。
    #[tokio::test]
    async fn plan_dispatch_skips_persist_before_session_meta() {
        let gate = Arc::new(PlanApprovalGate::new());
        let session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>> = Arc::new(Mutex::new(Vec::new()));
        let session_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let captured = Arc::new(CapturingRecorder::default());

        {
            let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
            dispatch_plan_request(
                &gate,
                &session_subs,
                session_seq.clone(),
                turn_tx,
                "sub-0".to_string(),
                cfg_with_recorder(captured.clone()),
                "early task".to_string(),
                false,
            )
            .await;
            let _ = turn_rx.recv().await;
        }
        {
            let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
            dispatch_plan_ready(
                &gate,
                &session_subs,
                session_seq.clone(),
                turn_tx,
                "sub-0".to_string(),
                cfg_with_recorder(captured.clone()),
                "## early plan".to_string(),
                false,
            )
            .await;
            let _ = turn_rx.recv().await;
        }
        yield_for_spawns().await;

        let recs = captured.0.lock().clone();
        assert!(
            recs.is_empty(),
            "pre-meta plan dispatch must not persist records, got {recs:?}"
        );
    }

    // ── persist_plan_markdown:plan 落盘为持久产物 ────────────────────────
    //
    // 验证:plan markdown 在 dispatch_plan_ready 时被写到
    // `<workspace>/.zhuye/plan/<plan_id>.md`,成为可引用、可 `cat` 的文件。
    // 失败 best-effort(返回 None,不 panic)。

    #[test]
    fn persist_plan_markdown_writes_file_under_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let pid = PlanId::new();
        let md = "## Plan\n1. read auth.rs\n2. edit token validation";

        let path = persist_plan_markdown(tmp.path(), pid, md);

        let path = path.expect("落盘成功应返回 Some(path)");
        assert!(
            path.starts_with(tmp.path().join(DEFAULT_PLAN_DIR)),
            "path 应在 <workspace>/.zhuye/plan/ 下, got {}",
            path.display()
        );
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(format!("{pid}.md").as_str()),
            "文件名应是 <plan_id>.md"
        );
        assert!(path.exists(), "文件应真实存在");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            md,
            "文件内容应等于传入的 markdown"
        );
    }

    #[test]
    fn persist_plan_markdown_creates_missing_dir() {
        // .zhuye/plan/ 不存在时,create_dir_all 应自动建出。
        let tmp = tempfile::tempdir().unwrap();
        let plan_dir = tmp.path().join(DEFAULT_PLAN_DIR);
        assert!(!plan_dir.exists(), "前置:目录应不存在");

        let path = persist_plan_markdown(tmp.path(), PlanId::new(), "# plan");

        assert!(path.is_some(), "应返回 Some");
        assert!(plan_dir.exists(), "目录应被自动创建");
        assert!(plan_dir.is_dir());
    }

    #[test]
    fn persist_plan_markdown_returns_none_on_failure() {
        // 不可写路径(在一个文件下当 workspace)应 best-effort 失败:
        // 只返回 None,不 panic。
        let tmp = tempfile::tempdir().unwrap();
        let file_as_ws = tmp.path().join("not-a-dir");
        std::fs::write(&file_as_ws, b"x").unwrap(); // 这是个文件,不是目录

        let path = persist_plan_markdown(&file_as_ws, PlanId::new(), "# plan");

        assert!(path.is_none(), "不可写 workspace 应返回 None 而非 panic");
    }
}
