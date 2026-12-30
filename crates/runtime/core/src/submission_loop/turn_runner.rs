//! 单轮 UserInput 回合装配、执行调度与收尾处理。

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::Instrument as _;
use zhuye_hooks::{HookContext, HookEvent};
use zhuye_llm::ChatMessage;
use zhuye_protocol::{
    AbortReason, ErrorEvent, Event, EventMsg, MessageRole, PermissionModeChangedEvent,
    RolloutRecord, ThreadSettingsOverrides, TokenCountEvent, TurnAbortedEvent, TurnCompleteEvent,
    TurnId, TurnStartedEvent, TurnStatus, UserInputItem,
};
use zhuye_tools::ApprovalGate;

use super::input::resolve_user_input_items;
use super::{LoopState, SessionShared};
use crate::config::{CacheHandles, CompactionHandles, M4Deps, NodeRuntimeEnv};
use crate::graph::StateGraph;
use crate::graph::state::AgentState;
use crate::session_io::persist_rollout_best_effort;

/// 传递给每个图节点的轻量 clone 的回合级上下文。
#[derive(Clone)]
pub struct NodeContext {
    pub turn_id: TurnId,
    /// M5:会话生命周期内稳定的线程 id。由 `submission_loop` 设置一次,
    /// 跨回合复用,让 rollout recorder 能用同一 session 标记每条记录。
    pub session_id: zhuye_protocol::ThreadId,
    /// 当前 turn 用的 model spec(`Arc<RwLock<String>>`)：支持热重载切换模型。
    pub model: Arc<parking_lot::RwLock<String>>,
    /// 逐回合显式 `thread_settings.model` 覆盖；存在时优先级高于 `policy.main.primary`。
    pub model_override: Option<String>,
    /// v1.0 多 Provider 路由策略。
    pub policy: Arc<zhuye_llm::RoutingPolicy>,
    pub registry: zhuye_llm::SharedModelRegistry,
    pub hook_engine: Arc<zhuye_hooks::HookEngine>,
    pub tools_queue: Arc<zhuye_tools::ToolExecutionQueue>,
    pub sub_id: String,
    pub cancel: tokio_util::sync::CancellationToken,
    pub event_tx: mpsc::Sender<Event>,
    /// 本回合初始用户消息。M4：`pre_loop` 通过 `MessageHistory::seed_once` 播种一次。
    pub messages: Vec<ChatMessage>,
    pub max_iterations: u32,
    /// M4 依赖。设为 Option 是为了让测试可以省略。
    pub m4: Option<M4Deps>,
    /// M5:从 `m4.recorder` 复制出的可选 recorder。
    pub recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    /// M6:回合级审批 gate。
    pub approval_gate: Option<Arc<ApprovalGate>>,
    /// v1.x S4:当前会话 reasoning effort。
    pub effort: Arc<parking_lot::RwLock<zhuye_protocol::ReasoningEffortMirror>>,
    /// 是否显式设定过 reasoning effort（区分未设置时的默认值与用户/配置指定值）。
    pub effort_explicit: Arc<std::sync::atomic::AtomicBool>,
    /// v1.2 P1-12:会话级累计 token 用量(跨 turn 累加)。
    pub session_usage: Arc<parking_lot::RwLock<zhuye_protocol::TokenUsage>>,
    /// 会话级 64 位精确累计总 token（与 `session_usage` 同步累加，避免 u32 饱和绕过高额预算）。
    pub session_total_tokens_u64: Arc<std::sync::atomic::AtomicU64>,
    /// v1.2 P1-12:会话级 token 预算硬上限。
    pub token_budget: Arc<parking_lot::RwLock<Option<u64>>>,
    /// `[token_budget].max_cost_usd` 会话累计美元预算上限。
    pub max_cost_usd: Arc<parking_lot::RwLock<Option<f64>>>,
    /// 会话共享美元花费账本（跨回合累计 + 前置预算熔断）。
    pub spend_ledger: Arc<parking_lot::Mutex<zhuye_llm::SpendLedger>>,
    /// v1.2 P1:本地 Langfuse 式日志 sink。
    pub telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    /// 本回合根 `turn.started` span id（用于构建 turn → model.request → tool.call 树）。
    pub telemetry_turn_span_id: Option<String>,
    /// 会话级「当前 todo 清单」槽。
    pub todos_slot: Arc<parking_lot::RwLock<Option<String>>>,
    /// 在同一会话中串行持久化待办更新与压缩快照。
    pub todo_persistence: Arc<tokio::sync::Mutex<()>>,
    /// v1.4 A2:会话级转向队列句柄。
    pub steering_queue: Option<Arc<parking_lot::Mutex<crate::steering_queue::SteeringQueue>>>,
    /// 在飞异步子代理登记表。
    pub pending_subagents: Option<Arc<zhuye_tools::PendingSubagentRegistry>>,
    /// v1.5 R1:OS 沙箱覆盖。
    pub sandbox_override: Option<bool>,
    /// 本回合是否放行工作区及可写根内的 `.git` 写入（综合 `[sandbox].protect_git` 与 `FullAccess`）。
    pub allow_git_write: Option<bool>,
    /// 本回合有效的审批策略（`ThreadSettingsOverrides.approval_policy`），透传给子代理等复合工具。
    pub approval_policy: Option<zhuye_protocol::ApprovalPolicy>,
    /// 本回合有效的沙箱策略（`ThreadSettingsOverrides.sandbox_policy`），透传给子代理等复合工具。
    pub sandbox_policy: Option<zhuye_protocol::SandboxPolicy>,
    /// 本回合结构化输出格式（优先级：`ThreadSettingsOverrides.response_format` > `AgentConfig.default_response_format`）。
    pub response_format: Option<zhuye_llm::ResponseFormat>,
    /// 运行时环境策略视图（替代原先整颗 65+ 字段 `AgentConfig`）。
    pub env: NodeRuntimeEnv,
    /// 压缩与 rapid-refill 熔断句柄。
    pub compaction: CompactionHandles,
    /// Prompt 缓存代际、保温与 Prompt Snapshot 句柄。
    pub cache: CacheHandles,
    /// 上一回合中断原因（take-once，经 `PromptSectionContext` 透传给插件）。
    pub last_abort_reason: Arc<parking_lot::RwLock<Option<AbortReason>>>,
    /// v1.4 C1:子代理状态上报槽（主会话为 `None`）。
    pub subagent_status: Option<Arc<crate::subagent_registry::SubagentStatusSlot>>,
    /// 工具账本严格记录策略标志。
    pub strict_tool_journal: bool,
    /// 当前会话是否已经打开并持久化首条记录。
    pub persisted_session: Arc<std::sync::atomic::AtomicBool>,
}

impl NodeContext {
    /// 一次性消费最近一次中止原因（在 `pre_loop` 中触发一次提示后清零）。
    pub fn take_last_abort_reason(&self) -> Option<AbortReason> {
        self.last_abort_reason.write().take()
    }

    /// 测试夹具：按工作区路径与模型名构造隔离、无副作用的最小 [`NodeContext`]。
    #[cfg(test)]
    pub(crate) fn for_test(
        workspace: impl Into<std::path::PathBuf>,
        model: impl Into<String>,
    ) -> Self {
        let model = model.into();
        let workspace = workspace.into();
        let cfg = crate::config::AgentConfig::new(&model, &workspace);
        let (event_tx, _rx) = mpsc::channel(8);
        let hook_engine = Arc::new(zhuye_hooks::HookEngine::new());
        let tools_queue = Arc::new(zhuye_tools::ToolExecutionQueue::with_defaults(
            Arc::new(zhuye_tools::ToolRegistry::new()),
            Arc::clone(&hook_engine),
            zhuye_tools::ToolContext::for_workspace(&workspace),
        ));
        Self {
            turn_id: TurnId::new(),
            session_id: zhuye_protocol::ThreadId::new(),
            model: Arc::new(parking_lot::RwLock::new(model)),
            model_override: None,
            policy: cfg.current_policy(),
            registry: Arc::new(zhuye_llm::ModelRegistry::new()),
            hook_engine,
            tools_queue,
            sub_id: "sub-test".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            event_tx,
            messages: vec![],
            max_iterations: 32,
            m4: None,
            recorder: None,
            approval_gate: None,
            effort: Arc::clone(&cfg.effort),
            effort_explicit: Arc::clone(&cfg.effort_explicit),
            session_usage: Arc::clone(&cfg.session_usage),
            session_total_tokens_u64: Arc::clone(&cfg.session_total_tokens_u64),
            token_budget: Arc::clone(&cfg.token_budget),
            max_cost_usd: Arc::clone(&cfg.max_cost_usd),
            spend_ledger: Arc::clone(&cfg.spend_ledger),
            telemetry: None,
            telemetry_turn_span_id: None,
            todos_slot: Arc::clone(&cfg.todos_slot),
            todo_persistence: Arc::new(tokio::sync::Mutex::new(())),
            steering_queue: None,
            pending_subagents: None,
            sandbox_override: None,
            allow_git_write: None,
            approval_policy: None,
            sandbox_policy: None,
            response_format: None,
            env: NodeRuntimeEnv::from_config(&cfg),
            compaction: CompactionHandles::from_config(&cfg),
            cache: CacheHandles::from_config(&cfg),
            last_abort_reason: Arc::clone(&cfg.last_abort_reason),
            subagent_status: None,
            strict_tool_journal: false,
            persisted_session: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

/// 回合任务无论正常退出还是 panic,都通知调度器释放串行槽位。
pub(super) struct SerialTurnFinished(pub mpsc::UnboundedSender<()>);

impl Drop for SerialTurnFinished {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// 构造任务预算即时快照事件，供回合结束或缓存保温复用。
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

/// 中止所有仍在 `pending` 队列中等待排队的回合。
pub(super) async fn abort_queued_turns(
    pending: &mut std::collections::VecDeque<(zhuye_protocol::Submission, mpsc::Sender<Event>)>,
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

/// 汇总本轮输出、工具异常与终态标志为中毒检测证据。
pub(super) fn poison_evidence(
    state: &AgentState,
    user_cancelled: bool,
) -> crate::poisoned::TurnEvidence {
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

/// 处理 `Op::UserInput`：发送一次性的会话配置事件、登记在飞回合、并在异步任务中执行 4 节点状态图。
pub(super) async fn handle_user_input(
    shared: &Arc<SessionShared>,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: mpsc::Sender<Event>,
    items: Vec<UserInputItem>,
    thread_settings: ThreadSettingsOverrides,
) {
    // 回合覆盖字段未显式指定时回退会话级固定策略，保证后续/队列/后台唤醒与子代理权限一致。
    let mut thread_settings = thread_settings;
    if thread_settings.approval_policy.is_none() {
        thread_settings.approval_policy = shared.cfg.current_approval_policy();
    }
    if thread_settings.sandbox_policy.is_none() {
        thread_settings.sandbox_policy = shared.cfg.sandbox_default.map(|on| {
            if on {
                zhuye_protocol::SandboxPolicy::OsSandbox
            } else {
                zhuye_protocol::SandboxPolicy::WorkspaceOnly
            }
        });
    }
    // v1.x 保温:新请求即将到来 → 取消在飞保温任务(真实请求会刷新缓存,重放已无意义)。
    shared.cfg.cache_warming.cancel_active();
    let turn_span = tracing::info_span!("agent.turn", sub_id = %sub_id);
    let spawn_span = turn_span.clone();
    async {
        // P2:合并 steering 队列与未投递的已完成/失败后台任务结果。
        if !sub_id.starts_with(super::GOAL_AUTO_CONTINUE_ID_PREFIX) && !sub_id.starts_with("sched-")
        {
            // 用户手动发起了新回合（将顺带消费 steering_queue），取消之前挂起的自动续跑触发。
            shared.pending_scheduled_turns.lock().clear();
        }
        let mut steering_items = Vec::new();
        {
            let mut sq = shared.steering_queue.lock();
            for msg in sq.drain_all() {
                // 与 pre_loop::inject_steering_messages 对齐：非 Now 优先级文本以 <system-reminder> 包裹，
                // 防止 `[goal continuation]` 等内部挂载项作为裸用户文本落盘或暴露在 UI 气泡中。
                let wrap_attachment =
                    !matches!(msg.priority, crate::steering_queue::SteeringPriority::Now);
                for item in msg.items {
                    steering_items.push(match item {
                        zhuye_protocol::UserInputItem::Text { text } if wrap_attachment => {
                            zhuye_protocol::UserInputItem::Text {
                                text: crate::reminder::wrap_inline(&text),
                            }
                        }
                        other => other,
                    });
                }
            }
        }
        let is_goal_auto_continue = sub_id.starts_with(super::GOAL_AUTO_CONTINUE_ID_PREFIX);
        let mut merged_items = if is_goal_auto_continue && !steering_items.is_empty() {
            // steering_queue 已携带目标未达标续跑上下文时，无需重复叠放外层唤醒文本
            Vec::new()
        } else {
            items
        };
        merged_items.extend(steering_items);
        merged_items.extend(super::input::format_background_task_items(
            shared
                .background_tasks
                .drain_undelivered_finished(shared.bg_watch_policy.include_failed()),
        ));

        emit_session_configured_if_needed(shared, state, &turn_tx).await;

        let model: Arc<parking_lot::RwLock<String>> = thread_settings.model.clone().map_or_else(
            || Arc::clone(&shared.cfg.model),
            |s| Arc::new(parking_lot::RwLock::new(s)),
        );
        // 子令牌继承父级(Shutdown 仍生效),`Op::Interrupt` 只 cancel 回合子令牌。
        let cancel = shared.cfg.cancel.child_token();
        let turn_id = TurnId::new();
        let turn_cancel = cancel.child_token();
        shared
            .active_turns
            .lock()
            .insert(turn_id, turn_cancel.clone());
        let active_turn_guard = ActiveTurnGuard {
            shared: Arc::clone(shared),
            turn_id,
        };

        let _ = turn_tx
            .send(Event::new(
                sub_id.clone(),
                EventMsg::TurnStarted(TurnStartedEvent {
                    turn_id,
                    user_message_id: Some(uuid::Uuid::new_v4().to_string()),
                }),
            ))
            .await;
        shared.cfg.spend_ledger.lock().reset_turn();

        let serial_guard = shared.cfg.serial_turns.then(|| {
            state.serial_running = true;
            SerialTurnFinished(shared.serial_done_tx.clone())
        });

        let inherited_budget = shared.cfg.inherited_task_budget_slot.as_ref().map_or_else(
            || shared.cfg.inherited_task_budget.clone(),
            |slot| slot.read().clone(),
        );
        let task_budget = inherited_budget.or_else(|| {
            shared
                .cfg
                .task_budget_limits
                .clone()
                .map(zhuye_llm::task_budget::TaskBudget::new)
        });

        let shared_turn = Arc::clone(shared);
        let todos_slot_turn = Arc::clone(&state.todos_slot);
        let todo_persistence_turn = Arc::clone(&state.todo_persistence);
        let serial_history_turn = Arc::clone(&state.serial_history);
        let mut boot_hydration_turn = state.boot_hydration.take();

        // 修复原因/依据(L87):此前 `UserPromptSubmit` 与 rollout replay 在 `submission_loop`
        // 主循环同步 `.await`,缓慢或阻塞的 user-prompt hook 会卡死整个接收循环,导致
        // `Op::Interrupt` / `Op::Shutdown` / 审批回执全量失效;统一迁入 spawned 回合任务并
        // 通过 `tokio::select!` 响应 `turn_cancel`,确保随时可中断。
        tokio::spawn(
            async move {
                let _serial_guard = serial_guard;
                let _active_turn_guard = active_turn_guard;
                let lifecycle_hooks = shared_turn.cfg.turn_lifecycle_hooks.read().clone();
                let turn_listeners = shared_turn.cfg.plugin_turn_listeners.read().clone();
                let turn_workspace = shared_turn.cfg.current_workspace();
                for hook in &lifecycle_hooks {
                    hook.on_turn_start(shared_turn.session_id).await;
                }
                for listener in &turn_listeners {
                    listener.on_turn_start(turn_id, &turn_workspace).await;
                }

                run_spawned_turn_body(
                    &shared_turn,
                    &turn_tx,
                    &sub_id,
                    turn_id,
                    &turn_cancel,
                    &thread_settings,
                    merged_items,
                    &serial_history_turn,
                    &mut boot_hydration_turn,
                    model,
                    todos_slot_turn,
                    todo_persistence_turn,
                    task_budget,
                )
                .await;

                for listener in &turn_listeners {
                    listener.on_turn_finish(turn_id).await;
                }
                for hook in &lifecycle_hooks {
                    hook.on_turn_finish(shared_turn.session_id).await;
                }
            }
            .instrument(spawn_span),
        );
    }
    .instrument(turn_span)
    .await;
}

/// 回合级 RAII 守卫：无论正常结束、早退、取消还是 panic，都保证注销 `active_turns`、
/// 唤醒排队中的定时回合与后台任务监听，并还原单回合覆盖的 `tools_queue.max_concurrency`。
struct ActiveTurnGuard {
    shared: Arc<SessionShared>,
    turn_id: TurnId,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        // 修复原因/依据：并发回合各自覆盖全局队列上限时，按 LIFO/FIFO 保存 prev 会永久错乱；
        // 改为移除当前 turn_id 后按活跃集合最小值重算，空集合时恢复基础上限。
        let next_limit = {
            let mut state = self.shared.turn_concurrency_overrides.lock();
            if state.1.remove(&self.turn_id).is_some() {
                Some(state.1.values().copied().min().unwrap_or(state.0))
            } else {
                None
            }
        };
        if let Some(limit) = next_limit {
            self.shared.tools_queue.set_max_concurrency(limit);
        }
        self.shared.active_turns.lock().remove(&self.turn_id);
        if !self.shared.pending_scheduled_turns.lock().is_empty() {
            self.shared
                .turn_wake_tx
                .send_modify(|v| *v = v.wrapping_add(1));
        }
        self.shared.background_tasks.notify_signal();
    }
}

/// 将 `UserPromptSubmit`、历史装载、状态图运行与 `finalize_turn` 收拢在单入口内，
/// 保证任何早退/取消路径都能稳定落入外层的 `SessionTurnLifecycle::on_turn_finish`。
#[allow(clippy::too_many_arguments)]
async fn run_spawned_turn_body(
    shared_turn: &Arc<SessionShared>,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    turn_cancel: &tokio_util::sync::CancellationToken,
    thread_settings: &ThreadSettingsOverrides,
    merged_items: Vec<UserInputItem>,
    serial_history_turn: &parking_lot::Mutex<Vec<ChatMessage>>,
    boot_hydration_turn: &mut Option<crate::ledger::HydratedSession>,
    model: Arc<parking_lot::RwLock<String>>,
    todos_slot_turn: Arc<parking_lot::RwLock<Option<String>>>,
    todo_persistence_turn: Arc<tokio::sync::Mutex<()>>,
    task_budget: Option<Arc<zhuye_llm::task_budget::TaskBudget>>,
) {
    let Some(merged_items) = resolve_user_prompt_hook(
        shared_turn,
        turn_tx,
        sub_id,
        turn_id,
        turn_cancel,
        thread_settings,
        merged_items,
    )
    .await
    else {
        return;
    };

    let messages = build_initial_messages(
        shared_turn,
        turn_tx,
        sub_id,
        turn_id,
        merged_items,
        serial_history_turn,
        boot_hydration_turn,
    )
    .await;

    let ctx = build_node_context(
        shared_turn,
        turn_tx,
        sub_id,
        turn_id,
        turn_cancel,
        model.clone(),
        messages,
        thread_settings,
        todos_slot_turn,
        todo_persistence_turn,
    );

    let memory_seed = shared_turn.cfg.serial_turns.then(|| ctx.messages.clone());
    let turn_span_guard = shared_turn
        .cfg
        .telemetry
        .as_ref()
        .map(|sink| sink.enter_turn(&turn_id.to_string()));
    let mut ctx = ctx;
    ctx.telemetry_turn_span_id = turn_span_guard.as_ref().map(|g| g.span_id().to_string());
    let mut final_state = run_graph_with_budget(
        StateGraph::new(AgentState::default(), ctx),
        turn_cancel,
        &task_budget,
    )
    .await;

    finalize_turn(
        shared_turn,
        turn_tx,
        sub_id,
        turn_id,
        turn_cancel,
        &model,
        &mut final_state,
        memory_seed,
        serial_history_turn,
        task_budget.as_deref(),
        turn_span_guard.as_ref(),
    )
    .await;
}

/// 首轮触发时发送 `SessionConfigured`、写 `SessionMeta` 并通告非默认权限模式。
pub(super) async fn emit_session_configured_if_needed(
    shared: &SessionShared,
    state: &mut LoopState,
    turn_tx: &mpsc::Sender<Event>,
) {
    if state.session_emitted {
        return;
    }
    let current_model = shared.cfg.current_model();
    let mut sc = shared.cfg.session_configured_event(
        current_model.clone(),
        zhuye_llm::ModelRegistry::provider_name(&current_model)
            .unwrap_or("unknown")
            .to_string(),
    );
    sc.session_id = shared.session_id;
    let ev = Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        EventMsg::SessionConfigured(sc),
    );
    shared.emit_both(turn_tx, ev).await;
    if shared.cfg.has_plugin_capabilities() {
        let cap = shared.cfg.plugin_capabilities_snapshot();
        let plugin_ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            EventMsg::PluginsConfigured(cap),
        );
        shared.emit_both(turn_tx, plugin_ev).await;
    }

    if let Some(rec) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
        let ws = state.session_workspace.clone().or_else(|| {
            shared
                .cfg
                .current_workspace()
                .to_str()
                .map(|s| s.to_string())
        });
        let _ = rec
            .record(RolloutRecord::SessionMeta {
                parent_session_id: None,
                session_id: shared.session_id,
                model: shared.cfg.current_model(),
                started_at: chrono::Utc::now(),
                workspace: ws,
            })
            .await;
    }
    state.session_emitted = true;
    shared
        .persisted_session
        .store(true, std::sync::atomic::Ordering::Release);

    let initial_mode = shared.cfg.permission_mode();
    if initial_mode != zhuye_protocol::PermissionMode::Auto {
        let ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                from: zhuye_protocol::PermissionMode::Auto,
                to: initial_mode,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        // v1.x 修复:初始模式通告同步落盘,保证 `--resume` / GUI bind 能还原权限模式。
        persist_rollout_best_effort(
            shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()),
            || RolloutRecord::PermissionModeChanged {
                from: zhuye_protocol::PermissionMode::Auto,
                to: initial_mode,
                at: chrono::Utc::now(),
            },
        );
        tracing::info!(
            mode = ?initial_mode,
            "session starts in non-default permission mode; announced"
        );
    }
    super::session_ops::emit_resurrected_prompts_once(shared, state, turn_tx).await;
}

/// 执行 `UserPromptSubmit` hook（支持取消抢占），拒绝时发出错误并中止回合。
async fn resolve_user_prompt_hook(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    turn_cancel: &tokio_util::sync::CancellationToken,
    thread_settings: &ThreadSettingsOverrides,
    mut merged_items: Vec<UserInputItem>,
) -> Option<Vec<UserInputItem>> {
    let hook_ctx = HookContext {
        session_id: shared.session_id,
        turn_id,
        workspace: shared.cfg.current_workspace(),
        permission_mode: shared.cfg.permission_mode(),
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
        _ = turn_cancel.cancelled() => {
            cancel_before_turn_start(shared, turn_tx, sub_id, turn_id, &hook_ctx).await;
            return None;
        }
        d = shared.hook_engine.dispatch(&prompt_event) => d,
    };
    if turn_cancel.is_cancelled() {
        cancel_before_turn_start(shared, turn_tx, sub_id, turn_id, &hook_ctx).await;
        return None;
    }
    let resolved = decision.resolve();
    for payload in resolved.emitted_events {
        match serde_json::from_value::<EventMsg>(payload) {
            Ok(msg) => {
                let _ = turn_tx.send(Event::new(sub_id.to_string(), msg)).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "UserPromptSubmit 插件发出的 EventMsg 反序列化失败，已忽略");
            }
        }
    }
    if let Some(reason) = resolved.deny_reason {
        tracing::info!(reason = %reason, "UserPromptSubmit denied; rejecting turn");
        // active_turns 移除、turn_wake_tx 与 background_tasks 唤醒统一由 ActiveTurnGuard::drop 执行。
        let _ = turn_tx
            .send(Event::new(
                sub_id.to_string(),
                EventMsg::Error(ErrorEvent {
                    message: format!("prompt rejected by hook: {reason}"),
                    code: "prompt_rejected".into(),
                    details: Some(serde_json::json!({ "reason": reason })),
                }),
            ))
            .await;
        let _ = turn_tx
            .send(Event::new(
                sub_id.to_string(),
                EventMsg::TurnAborted(TurnAbortedEvent {
                    turn_id,
                    reason: AbortReason::Error {
                        code: "prompt_rejected".into(),
                        message: reason,
                    },
                }),
            ))
            .await;
        return None;
    }
    if let Some(mode) = resolved.permission_override {
        // 允许 UserPromptSubmit 钩子在放行回合前切换有效权限模式（持久化跟随会话状态）。
        shared
            .host_bridge()
            .set_permission_mode(mode, Some(sub_id), false)
            .await;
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
    Some(merged_items)
}

async fn cancel_before_turn_start(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    hook_ctx: &HookContext,
) {
    shared.hook_engine.rollback_prompt_submit(hook_ctx);
    // active_turns 移除、turn_wake_tx 与 background_tasks 唤醒统一由 ActiveTurnGuard::drop 执行。
    let reason = if shared.cfg.cancel.is_cancelled() {
        AbortReason::Shutdown
    } else {
        AbortReason::UserInterrupt
    };
    let _ = turn_tx
        .send(Event::new(
            sub_id.to_string(),
            EventMsg::TurnAborted(TurnAbortedEvent { turn_id, reason }),
        ))
        .await;
}

/// 组装恢复历史、未决崩溃项提示与本轮用户消息，并在启用 recorder 时记录历史快照。
async fn build_initial_messages(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    mut merged_items: Vec<UserInputItem>,
    serial_history: &parking_lot::Mutex<Vec<ChatMessage>>,
    boot_cache: &mut Option<crate::ledger::HydratedSession>,
) -> Vec<ChatMessage> {
    // 崩溃后记录的开始项可能已经产生副作用。通知宿主并把同一事实写入本轮输入。
    let uncertain = std::mem::take(&mut *shared.cfg.recovered_tool_executions.lock());
    if !uncertain.is_empty() {
        for item in &uncertain {
            let _ = turn_tx
                .send(Event::new(
                    sub_id.to_string(),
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

    let skills = shared.cfg.m4.as_ref().map(|m| Arc::clone(&m.skills));
    let messages =
        resolve_user_input_items(merged_items, shared.cfg.current_workspace(), skills).await;
    let basis = crate::ledger::SessionLedger::load_turn_history_basis(
        &shared.cfg,
        shared.session_id,
        serial_history,
        boot_cache,
    )
    .await;
    let base = basis.messages;
    let replay_record_count = basis.replay_record_count;
    let last_message_turn_id = basis.last_message_turn_id;

    if let Some(rec) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
        let _ = rec
            .record(RolloutRecord::HistorySnapshot {
                turn_id,
                replay_record_count,
                last_message_turn_id,
                visible_messages: base.len(),
            })
            .await;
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
                zhuye_llm::ContentBlock::Audio { mime_type, data } => {
                    zhuye_protocol::ContentBlock::Text {
                        text: format!("[audio:{mime_type}; bytes={}]", data.len()),
                    }
                }
                zhuye_llm::ContentBlock::Document {
                    mime_type,
                    filename,
                    extracted_text,
                    ..
                } => zhuye_protocol::ContentBlock::Text {
                    text: extracted_text.unwrap_or_else(|| {
                        format!(
                            "[document:{}; mime={mime_type}]",
                            filename.as_deref().unwrap_or("unnamed")
                        )
                    }),
                },
            })
            .collect();
        if !user_blocks.is_empty() {
            let _ = rec
                .record(RolloutRecord::message(
                    turn_id,
                    MessageRole::User,
                    serde_json::to_value(&user_blocks).unwrap_or(serde_json::Value::Null),
                ))
                .await;
        }
    }

    if base.is_empty() {
        messages
    } else {
        let mut combined = base;
        combined.extend(messages);
        combined
    }
}

#[allow(clippy::too_many_arguments)]
fn build_node_context(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    turn_cancel: &tokio_util::sync::CancellationToken,
    model: Arc<parking_lot::RwLock<String>>,
    messages: Vec<ChatMessage>,
    thread_settings: &ThreadSettingsOverrides,
    todos_slot: Arc<parking_lot::RwLock<Option<String>>>,
    todo_persistence: Arc<tokio::sync::Mutex<()>>,
) -> NodeContext {
    let global_max = shared.cfg.current_max_iterations();
    let max_iterations = shared
        .cfg
        .m4
        .as_ref()
        .and_then(|m| m.active_agent_def.max_turns)
        .map_or(global_max, |n| n.min(global_max));

    if let Some(mc) = thread_settings.max_tool_concurrency {
        let mc = mc.max(1);
        let effective = {
            let mut state = shared.turn_concurrency_overrides.lock();
            if state.1.is_empty() {
                state.0 = shared.tools_queue.max_concurrency();
            }
            state.1.insert(turn_id, mc);
            state.1.values().copied().min().unwrap_or(mc)
        };
        shared.tools_queue.set_max_concurrency(effective);
        tracing::info!(
            turn_max_concurrency = mc,
            effective_max_concurrency = effective,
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
        Some(zhuye_protocol::ApprovalPolicy::Auto) | None => shared.approval_enabled,
    };
    // 修复原因/依据：当配置显式强制 `[sandbox].protect_git = true` 时，即使调用方在
    // `thread_settings` 中请求 `SandboxPolicy::FullAccess`，也必须钳制回 `OsSandbox`
    // （并同源下传 `NodeContext.sandbox_policy`），防止前台/后台/子代理绕开 `.git` 只读保护。
    let effective_sandbox_policy = match thread_settings.sandbox_policy {
        Some(zhuye_protocol::SandboxPolicy::FullAccess)
            if shared.cfg.sandbox_protect_git == Some(true) =>
        {
            tracing::warn!(
                "[sandbox].protect_git = true 已开启，将本回合 SandboxPolicy::FullAccess 收敛为 OsSandbox"
            );
            Some(zhuye_protocol::SandboxPolicy::OsSandbox)
        }
        other => other,
    };
    let sandbox_override = effective_sandbox_policy
        .map(|p| matches!(p, zhuye_protocol::SandboxPolicy::OsSandbox))
        .or(shared.cfg.sandbox_default);
    let allow_git_write = resolve_allow_git_write(
        shared.cfg.sandbox_protect_git,
        thread_settings.approval_policy,
    );

    let response_format = thread_settings
        .response_format
        .clone()
        .map(Into::into)
        .or_else(|| shared.cfg.default_response_format.read().clone());

    NodeContext {
        turn_id,
        session_id: shared.session_id,
        model,
        model_override: thread_settings.model.clone(),
        policy: shared.cfg.current_policy(),
        registry: Arc::clone(&shared.registry),
        hook_engine: Arc::clone(&shared.hook_engine),
        tools_queue: Arc::clone(&shared.tools_queue),
        sub_id: sub_id.to_string(),
        cancel: turn_cancel.clone(),
        event_tx: turn_tx.clone(),
        messages,
        max_iterations,
        m4: shared.cfg.m4.clone(),
        recorder: shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()),
        effort: Arc::clone(&shared.cfg.effort),
        effort_explicit: Arc::clone(&shared.cfg.effort_explicit),
        session_usage: Arc::clone(&shared.cfg.session_usage),
        session_total_tokens_u64: Arc::clone(&shared.cfg.session_total_tokens_u64),
        token_budget: Arc::clone(&shared.cfg.token_budget),
        max_cost_usd: Arc::clone(&shared.cfg.max_cost_usd),
        spend_ledger: Arc::clone(&shared.cfg.spend_ledger),
        telemetry: shared.cfg.telemetry.clone(),
        telemetry_turn_span_id: None,
        todos_slot,
        todo_persistence,
        steering_queue: Some(Arc::clone(&shared.steering_queue)),
        pending_subagents: Some(Arc::clone(&shared.cfg.pending_subagents)),
        sandbox_override,
        allow_git_write,
        approval_policy: thread_settings.approval_policy,
        sandbox_policy: effective_sandbox_policy,
        response_format,
        env: NodeRuntimeEnv::from_config(&shared.cfg),
        compaction: CompactionHandles::from_config(&shared.cfg),
        cache: CacheHandles::from_config(&shared.cfg),
        last_abort_reason: Arc::clone(&shared.cfg.last_abort_reason),
        subagent_status: shared.cfg.subagent_status.clone(),
        strict_tool_journal: shared.cfg.strict_tool_journal,
        persisted_session: Arc::clone(&shared.persisted_session),
        approval_gate: turn_approval_enabled.then(|| {
            let mut g = ApprovalGate::with_state(
                turn_tx.clone(),
                sub_id.to_string(),
                Arc::clone(&shared.approval_waiters),
                Arc::clone(&shared.session_allow),
                shared.cfg.permission_resolver.clone(),
                Some(Arc::clone(&shared.question_waiters)),
                Some(Arc::clone(&shared.user_input_waiters)),
                Some(
                    shared
                        .cfg
                        .inherited_approval_mode
                        .clone()
                        .unwrap_or_else(|| shared.cfg.permission_mode.clone()),
                ),
            )
            .with_turn_cancel(turn_cancel.clone())
            .with_turn_policy(thread_settings.approval_policy)
            .with_pending_registry(shared.cfg.approval_context.pending.clone())
            .with_recorder(shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()))
            .with_turn_id(Some(turn_id))
            .with_workspace(Arc::clone(&shared.cfg.workspace));
            if let Some(secs) = *shared.cfg.ask_user_question_timeout_secs.read() {
                g = g.with_question_timeout_secs(secs);
            }
            if shared.cfg.yolo_classifier.is_some() {
                g.set_yolo_classifier(
                    shared.cfg.yolo_classifier.clone(),
                    Some(shared.cfg.yolo_threshold),
                );
            }
            if shared.cfg.async_yolo_classifier.is_some() {
                g.set_async_yolo_classifier(
                    shared.cfg.async_yolo_classifier.clone(),
                    Some(shared.cfg.yolo_threshold),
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
    }
}

async fn run_graph_with_budget(
    graph: StateGraph,
    turn_cancel: &tokio_util::sync::CancellationToken,
    task_budget: &Option<Arc<zhuye_llm::task_budget::TaskBudget>>,
) -> AgentState {
    if let Some(budget) = task_budget.as_ref() {
        let remaining = budget.remaining_time();
        let run = zhuye_llm::task_budget::scope_task_budget(budget.clone(), graph.run());
        tokio::pin!(run);
        if let Some(remaining) = remaining {
            tokio::select! {
                state = &mut run => state,
                _ = tokio::time::sleep(remaining) => {
                    // 触发回合取消后等待图清理工具与模型流,不能抛弃在途任务或让串行队列提前运行。
                    turn_cancel.cancel();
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
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_turn(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    turn_id: TurnId,
    turn_cancel: &tokio_util::sync::CancellationToken,
    model: &parking_lot::RwLock<String>,
    final_state: &mut AgentState,
    memory_seed: Option<Vec<ChatMessage>>,
    serial_history: &parking_lot::Mutex<Vec<ChatMessage>>,
    task_budget: Option<&zhuye_llm::task_budget::TaskBudget>,
    turn_span_guard: Option<&zhuye_telemetry::TurnSpan>,
) {
    if let Some(budget) = task_budget {
        let _ = turn_tx
            .send(Event::new(
                sub_id.to_string(),
                task_budget_snapshot(budget, turn_id),
            ))
            .await;
    }
    if let Some(seed) = memory_seed {
        *serial_history.lock() =
            crate::resume::repair_orphan_tool_calls(final_state.messages.replay_snapshot(seed));
    }
    // 修复原因:不清的话子代理在用户中断后继续跑完,结果被之后某个回合的 `check_stop`
    // 当成待回填结果注入;若它卡在审批上,此后每个回合收尾都会为它挂起。
    shared.cfg.pending_subagents.abandon_turn(turn_cancel);

    let turn_usage_snapshot = final_state.metrics.total_usage().clone();
    if let Some(g) = turn_span_guard {
        let status = if final_state.completed_normally {
            zhuye_telemetry::SpanStatus::Completed
        } else {
            zhuye_telemetry::SpanStatus::Failed
        };
        g.complete(
            status,
            serde_json::json!({
                "iteration": final_state.iteration,
                "input_tokens": turn_usage_snapshot.input_tokens,
                "output_tokens": turn_usage_snapshot.output_tokens,
                "total_tokens": turn_usage_snapshot.total_tokens,
            }),
        );
    }

    // v1.2 P1-12:预算耗尽也算 turn 完成(发 TurnComplete,状态 `TokenBudgetExceeded`)。
    if final_state.completed_normally || final_state.budget_exceeded {
        let model_for_pricing = model.read().clone();
        let _ = turn_tx
            .send(Event::new(
                sub_id.to_string(),
                EventMsg::TokenCount(TokenCountEvent {
                    input_tokens: turn_usage_snapshot.input_tokens,
                    output_tokens: turn_usage_snapshot.output_tokens,
                    cached_tokens: turn_usage_snapshot.cached_tokens,
                    cache_write_tokens: turn_usage_snapshot.cache_write_tokens,
                    total_tokens: turn_usage_snapshot.total_tokens,
                    turn_total: true,
                    cost_usd: zhuye_llm::providers::pricing::price(
                        &model_for_pricing,
                        &turn_usage_snapshot,
                    ),
                    ..Default::default()
                }),
            ))
            .await;

        let status = if final_state.budget_exceeded {
            TurnStatus::TokenBudgetExceeded
        } else if final_state.hit_max_iterations {
            TurnStatus::MaxIterations
        } else {
            TurnStatus::Success
        };
        let raw_turn_tokens = u64::from(turn_usage_snapshot.total_tokens);
        if let Some(slot) = &shared.cfg.subagent_status {
            slot.set_iteration(final_state.iteration);
            slot.add_tokens(raw_turn_tokens);
        }
        // 计费有效 token：排除高占比 KV 缓存重读并修复历史未折叠计数。
        let effective_tokens = effective_turn_tokens(&turn_usage_snapshot);
        let last_assistant_text = final_state
            .latest_content
            .iter()
            .find_map(|b| match b {
                zhuye_protocol::ContentBlock::Text { text } if !text.is_empty() => {
                    Some(text.clone())
                }
                _ => None,
            })
            .unwrap_or_default();

        // v1.9 C3:喂中毒检测器证据并判定。guard 必须在 await 前释放。
        let poison_verdict = {
            let user_cancelled = turn_cancel.is_cancelled();
            let evidence = poison_evidence(final_state, user_cancelled);
            shared.poison_detector.lock().record_turn(&evidence)
        };
        if let Some(verdict) = poison_verdict {
            tracing::warn!(
                class = verdict.class.code(),
                "poison detector: session retired"
            );
            let notice = crate::reason_code::ContinuityNotice::new(
                crate::reason_code::ReasonCode::SessionPoisoned,
                verdict.lost_memory.clone(),
            );
            let _ = turn_tx
                .send(Event::new(
                    sub_id.to_string(),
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

        // 预算耗尽且**零文本产出**时,在 TurnComplete 之前显式发一条带 code 的 Error 事件。
        if last_assistant_text.is_empty() {
            if final_state.hit_max_iterations {
                let _ = turn_tx
                    .send(Event::new(
                        sub_id.to_string(),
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
            } else if final_state.budget_exceeded && final_state.deferred_error.is_none() {
                let session_spent = shared
                    .cfg
                    .session_total_tokens_u64
                    .load(std::sync::atomic::Ordering::Acquire)
                    .max(u64::from(shared.cfg.session_usage.read().total_tokens));
                let _ = turn_tx
                    .send(Event::new(
                        sub_id.to_string(),
                        EventMsg::Error(ErrorEvent {
                            code: "token_budget_exhausted".into(),
                            message: format!(
                                "token 预算耗尽(turn_tokens={}, session_tokens={},且模型未产出\
                                 任何文本回复)",
                                turn_usage_snapshot.total_tokens, session_spent
                            ),
                            details: None,
                        }),
                    ))
                    .await;
            }
        }

        // 在发送 TurnComplete 之前派发 TurnSettled 钩子，允许目标/交付物/观测插件完成自校验、排程续跑并广播扩展事件。
        let settled_ctx = zhuye_hooks::HookContext {
            session_id: shared.cfg.session_id.unwrap_or_default(),
            turn_id,
            workspace: shared.cfg.current_workspace(),
            permission_mode: shared.cfg.permission_mode(),
            approval_policy: None,
        };
        let settled_decision = shared
            .hook_engine
            .dispatch(&zhuye_hooks::HookEvent::TurnSettled {
                turn_id,
                workspace: settled_ctx.workspace.clone(),
                summary: last_assistant_text.clone(),
                tool_calls: final_state.turn_tool_calls,
                termination_reason: match status {
                    TurnStatus::Success => "completed".to_string(),
                    TurnStatus::MaxIterations => "max_iterations".to_string(),
                    TurnStatus::TokenBudgetExceeded => "token_budget_exceeded".to_string(),
                    TurnStatus::Stopped => "stopped".to_string(),
                },
                total_tokens: effective_tokens,
                had_error: final_state.turn_tool_errors > 0 || final_state.deferred_error.is_some(),
                final_assistant_text: last_assistant_text.clone(),
                executed_tools: final_state.executed_tools.clone(),
                ctx: settled_ctx,
            })
            .await
            .resolve();
        for directive in settled_decision.scheduled_next_turns {
            if !final_state.budget_exceeded && !shared.cfg.cancel.is_cancelled() {
                let should_wake = directive.emit_wake;
                shared.pending_scheduled_turns.lock().push_back(directive);
                if should_wake {
                    shared.turn_wake_tx.send_modify(|v| *v = v.wrapping_add(1));
                }
            }
        }
        for payload in settled_decision.emitted_events {
            match serde_json::from_value::<EventMsg>(payload) {
                Ok(msg) => {
                    let _ = turn_tx.send(Event::new(sub_id.to_string(), msg)).await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "TurnSettled 插件发出的 EventMsg 反序列化失败，已忽略");
                }
            }
        }

        let has_pending_continuation = !final_state.budget_exceeded
            && !shared.cfg.cancel.is_cancelled()
            && (!shared.pending_scheduled_turns.lock().is_empty()
                || (shared.bg_watch_policy.auto_wake_on_finish()
                    && !*shared.suppress_auto_bg_wake.lock()
                    && shared
                        .background_tasks
                        .has_undelivered_finished(shared.bg_watch_policy.include_failed())));

        let _ = turn_tx
            .send(Event::new(
                sub_id.to_string(),
                EventMsg::TurnComplete(TurnCompleteEvent {
                    turn_id,
                    usage: turn_usage_snapshot,
                    status,
                    has_pending_continuation,
                }),
            ))
            .await;
    }

    // 必须在 `.take()` 消费 deferred_error 之前捕获失败码、消息与 tried 摘要，
    // 否则下方 RolloutRecord::InputDisposition.reason 只能写笼统的 `"error"`。
    let (terminal_error_reason, suppress_bg_wake_on_failure) = if turn_cancel.is_cancelled() {
        // 用户主动中断回合时同样抑制失败后台任务在毫秒后立刻自动唤醒新回合，待下次用户输入或正常完结再恢复。
        (None, !shared.cfg.cancel.is_cancelled())
    } else if let Some(error) = final_state.deferred_error.as_ref() {
        let tried_summary = error
            .details
            .as_ref()
            .and_then(|d| d.get("tried"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("outcome").and_then(|o| o.as_str()))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty());
        let reason = match tried_summary {
            Some(outcomes) => format!(
                "error:{}:{} [tried: {}]",
                error.code, error.message, outcomes
            ),
            None => format!("error:{}:{}", error.code, error.message),
        };
        let suppress = matches!(
            error.code.as_str(),
            "ALL_CREDENTIALS_EXHAUSTED"
                | "MAX_ATTEMPTS"
                | "RETRY_BUDGET_EXHAUSTED"
                | "AUTH_FAILED"
                | "RATE_LIMITED"
        );
        (Some(reason), suppress)
    } else {
        (None, false)
    };

    // 修复原因/依据：task budget 截止时间超时时 run_graph_with_budget 同时置 turn_cancel.cancel() 与
    // budget_exceeded = true，上方分支已发送 TurnComplete(TokenBudgetExceeded)，此处必须排除
    // budget_exceeded 以避免再发一次 TurnAborted 造成双终态。
    if !final_state.completed_normally
        && !final_state.budget_exceeded
        && (turn_cancel.is_cancelled() || final_state.deferred_error.is_some())
    {
        // v1.10:取消**优先于**并发错误 —— 被取消的回合终态也必须是 Cancelled。
        let event = if turn_cancel.is_cancelled() {
            let reason = if shared.cfg.cancel.is_cancelled() {
                AbortReason::Shutdown
            } else {
                AbortReason::UserInterrupt
            };
            final_state.deferred_error = None;
            EventMsg::TurnAborted(TurnAbortedEvent { turn_id, reason })
        } else if let Some(error) = final_state.deferred_error.take() {
            let code = error.code.clone();
            let message = error.message.clone();
            let _ = turn_tx
                .send(Event::new(sub_id.to_string(), EventMsg::Error(error)))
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
        let _ = turn_tx.send(Event::new(sub_id.to_string(), event)).await;
    }

    if final_state.completed_normally {
        *shared.suppress_auto_bg_wake.lock() = false;
    } else if suppress_bg_wake_on_failure {
        *shared.suppress_auto_bg_wake.lock() = true;
    }

    // active_turns 移除、turn_wake_tx 与 background_tasks 唤醒统一由 ActiveTurnGuard::drop 执行。
    // v1.x:输入守恒 ledger —— turn 终态处置显式落盘。
    {
        let (disposition, reason): (String, String) = if final_state.hit_max_iterations {
            ("promoted".into(), "max_iterations".into())
        } else if final_state.completed_normally {
            ("promoted".into(), "turn_complete".into())
        } else if final_state.budget_exceeded {
            ("promoted".into(), "token_budget_exceeded".into())
        } else if turn_cancel.is_cancelled() {
            (
                "aborted".into(),
                if shared.cfg.cancel.is_cancelled() {
                    "shutdown".into()
                } else {
                    "user_interrupt".into()
                },
            )
        } else {
            (
                "failed".into(),
                terminal_error_reason.unwrap_or_else(|| "error".to_string()),
            )
        };
        persist_rollout_best_effort(
            shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()),
            || RolloutRecord::InputDisposition {
                turn_id,
                disposition,
                reason,
                at: chrono::Utc::now(),
            },
        );
    }

    shared.cfg.cache_warming.cancel_active();
    if final_state.completed_normally {
        shared
            .cfg
            .cache_warming
            .schedule(zhuye_llm::WarmingPhase::Idle);
    }
}

/// 根据配置表态与本回合审批策略解析工作区 `.git` 写放行开关。
///
/// 显式 `[sandbox].protect_git` 优先；未表态（`None`）时默认只读保护，
/// 仅在 `ApprovalPolicy::FullAccess` 回合自动放行。
fn resolve_allow_git_write(
    protect_git: Option<bool>,
    approval_policy: Option<zhuye_protocol::ApprovalPolicy>,
) -> Option<bool> {
    match protect_git {
        Some(true) => Some(false),
        Some(false) => Some(true),
        None => Some(matches!(
            approval_policy,
            Some(zhuye_protocol::ApprovalPolicy::FullAccess)
        )),
    }
}

/// 计算单回合有效计费 token：先归一化历史未折叠缓存分段，再扣除缓存重读 `cached_tokens`。
fn effective_turn_tokens(usage: &zhuye_protocol::TokenUsage) -> u64 {
    let normalized = usage.repair_unfolded_cache_segments();
    let non_cached_input = normalized
        .input_tokens
        .saturating_sub(normalized.cached_tokens);
    u64::from(non_cached_input).saturating_add(u64::from(normalized.output_tokens))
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

    #[test]
    fn allow_git_write_follows_config_and_full_access_policy() {
        use zhuye_protocol::ApprovalPolicy;
        assert_eq!(resolve_allow_git_write(None, None), Some(false));
        assert_eq!(
            resolve_allow_git_write(None, Some(ApprovalPolicy::Auto)),
            Some(false)
        );
        assert_eq!(
            resolve_allow_git_write(None, Some(ApprovalPolicy::FullAccess)),
            Some(true)
        );
        assert_eq!(
            resolve_allow_git_write(Some(true), Some(ApprovalPolicy::FullAccess)),
            Some(false)
        );
        assert_eq!(
            resolve_allow_git_write(Some(false), Some(ApprovalPolicy::Prompt)),
            Some(true)
        );
    }

    #[test]
    fn effective_turn_tokens_excludes_cached_reads_and_repairs_legacy_unfolded() {
        // 标准已折叠口径（同 e98c3a44 实测）：input=1,264,876（含 cached=1,175,616）+ output=14,310
        let folded = zhuye_protocol::TokenUsage {
            input_tokens: 1_264_876,
            output_tokens: 14_310,
            cached_tokens: 1_175_616,
            cache_write_tokens: 0,
            total_tokens: 1_279_186,
        };
        assert_eq!(effective_turn_tokens(&folded), 103_570);

        // 历史未折叠 Anthropic 口径（cached + cache_write > input_tokens）
        let legacy = zhuye_protocol::TokenUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            cached_tokens: 50_000,
            cache_write_tokens: 2_000,
            total_tokens: 1_500,
        };
        assert_eq!(effective_turn_tokens(&legacy), 3_500);
    }
}
