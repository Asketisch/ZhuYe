//! 会话生命周期、控制面与模式切换处理器。

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use zhuye_hooks::HookEvent;
use zhuye_protocol::{
    AbortReason, ContextCompactedEvent, ContextCompactedStrategy, Event, EventMsg,
    TurnAbortedEvent, TurnId,
};

use super::turn_runner::abort_queued_turns;
use super::{LoopState, SessionShared};
use crate::plan::{FALLBACK_PLAN_MARKDOWN, read_latest_plan_file};
use crate::session_io::{apply_permission_mode_change, fan_out_session};

/// `/compact` 请求排队到下一回合 `pre_loop` 执行，并发出即时确认事件。
pub(super) async fn handle_compact(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    instructions: Option<String>,
) {
    // v1.x 保温:压缩将改写历史 → 取消在飞保温 + bump 代际(候选前缀即将失效)。
    shared.cfg.cache_warming.cancel_active();
    shared.cfg.bump_cache_generation();
    // v1.x:`/compact <指示>` 的附加指示写入共享槽,下一轮 `pre_loop` 取出注入摘要 prompt。
    shared.cfg.set_compact_focus(instructions);
    // v1.2 P1-12(已有-B):`/compact` 设置 `force_compact_next` 标志,让下一个 turn 的
    // `pre_loop` 强制运行 compactor(无视 trigger_tokens 阈值)。
    shared.cfg.request_force_compact();
    tracing::info!("/compact: force_compact_next queued; next turn's pre_loop will compact");
    // emit 一个 Noop event 让 TUI 知道请求已被接受(下一轮 pre_loop 才会 emit 真实的策略事件)。
    let _ = turn_tx
        .send(Event::new(
            sub_id,
            EventMsg::ContextCompacted(ContextCompactedEvent {
                strategy: ContextCompactedStrategy::Noop,
                removed_messages: 0,
                before_tokens: 0,
                after_tokens: 0,
            }),
        ))
        .await;
}

/// 取消指定子代理或全部在飞/排队中的主回合。
pub(super) async fn handle_interrupt(
    shared: &SessionShared,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    child_id: Option<String>,
) {
    // v1.x 保温:中断意味着用户介入 → 取消在飞保温任务。
    shared.cfg.cache_warming.cancel_active();
    // v1.x Plan mode:把 abort reason 同步写到 `AgentConfig` 上,让下一次 turn 的 `pre_loop`
    // 一次性消费并注入 ephemeral system block("## Previous Turn")。
    shared.cfg.set_last_abort_reason(AbortReason::UserInterrupt);
    if let Some(child) = child_id {
        // v1.4 A1(原 B3 预留):定向中断单个子代理。
        let hit = shared
            .cfg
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
        return;
    }

    abort_queued_turns(&mut state.pending, AbortReason::UserInterrupt).await;
    // v1.4 A1:真中断 —— 对所有在飞回合的 turn 级令牌执行 cancel。
    let cancelled: Vec<TurnId> = {
        let mut turns = shared.active_turns.lock();
        turns
            .drain()
            .map(|(id, tok)| {
                tok.cancel();
                id
            })
            .collect()
    };
    if cancelled.is_empty() {
        // 无在飞回合(空闲期按 Esc):保持旧回执行为 —— 发一条事件让客户端知道请求被接受。
        let _ = turn_tx
            .send(Event::new(
                sub_id,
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

/// 持久化截断 rollout 并隔离重绑待办/串行历史槽。
pub(super) async fn handle_rewind(
    shared: &SessionShared,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    to_turn_id: Option<String>,
) {
    // v1.x 保温:rewind 截断历史 → 取消在飞保温 + bump 代际(候选前缀已失效)。
    shared.cfg.cache_warming.cancel_active();
    shared.cfg.bump_cache_generation();
    let target = to_turn_id
        .as_deref()
        .and_then(|s| TurnId::parse_str(s).ok());
    let dropped = if let Some(rec) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
        let dropped = rec
            .truncate_after(target.as_ref())
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "历史截断失败,仅返回回退事件");
                0
            });
        if dropped > 0 {
            // 截断前缓存的种子历史可能包含被删除的消息。
            shared.cfg.preload_messages.write().clear();
            if shared.cfg.dynamic_context {
                let checklist = match rec.replay(shared.session_id).await {
                    Ok(records) => crate::resume::latest_dynamic_checklist(&records),
                    Err(error) => {
                        tracing::warn!(%error, "回退后待办重建失败,清空旧状态");
                        None
                    }
                };
                // 修复原因:旧槽缓存了已被回退的待办,在飞任务也可能写入它。
                // 新回合使用从保留记录重建的独立槽位。
                state.todos_slot = Arc::new(parking_lot::RwLock::new(checklist));
                state.todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
            }
        }
        dropped
    } else {
        0
    };
    if shared.cfg.serial_turns && dropped > 0 {
        // 修复原因:回退后的回放若失败,旧内存历史会复活被删消息。
        // 更换槽位也隔离仍可能写入旧副本的在飞任务。
        state.serial_history = Arc::new(Mutex::new(Vec::new()));
    }
    let _ = turn_tx
        .send(Event::new(
            sub_id,
            EventMsg::TurnRewound(zhuye_protocol::TurnRewoundEvent {
                to_turn_id,
                truncated_after: dropped,
            }),
        ))
        .await;
}

/// 执行显式会话关闭并确保 `SessionEnd` 至多触发一次。
pub(super) async fn handle_shutdown(
    shared: &SessionShared,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
) {
    abort_queued_turns(&mut state.pending, AbortReason::Shutdown).await;
    // 先触发取消令牌:任何正在 graph.run() 里跑的 turn 都会收到取消信号并尽快收尾。
    shared.cfg.cancel.cancel();
    // v1.x 修复:Shutdown 时清空在途 plan 审批 waiter。
    shared.plan_approval_gate.cancel_all();
    // v1.6:SessionEnd hook —— 显式关闭路径(与 SessionStart 配对)。
    let _ = shared
        .hook_engine
        .dispatch(&HookEvent::SessionEnd {
            session_id: shared.session_id,
            reason: "shutdown".into(),
        })
        .await;
    state.session_end_sent = true;
    let ev = Event::new(sub_id, EventMsg::ShutdownComplete);
    shared.emit_both(turn_tx, ev).await;
}

/// v1.4 C1:从状态中心查询子代理状态快照。
pub(super) async fn handle_query_subagents(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    child_id: Option<String>,
) {
    let children = shared
        .cfg
        .subagent_runtime
        .as_ref()
        .map_or_else(Vec::new, |reg| reg.snapshot(child_id.as_deref()));
    if child_id.is_some() && children.is_empty() {
        tracing::debug!(?child_id, "query_subagents: no matching child");
    }
    let ev = Event::new(
        sub_id,
        EventMsg::SubagentStatus(zhuye_protocol::SubagentStatusEvent { children }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// 终止指定后台任务（若存在）。
pub(super) fn handle_kill_background_task(shared: &SessionShared, task_id: String) {
    let killed = shared.background_tasks.kill(&task_id);
    if !killed {
        tracing::debug!(%task_id, "kill_background_task: unknown or terminal task");
    }
}

/// 请求进入 Plan 模式（经由 `PlanCoordinator` 与工具路径共享同源状态机）。
pub(super) async fn handle_enter_plan_mode(
    shared: &SessionShared,
    state: &LoopState,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
    task: String,
) {
    shared
        .plan_coordinator()
        .dispatch_request(turn_tx, sub_id, task, shared.has_persisted_session(state))
        .await;
}

/// 提交 Plan 计划等待审批（优先读取 `.zhuye/plan/` 最新计划文件，回退内置模板）。
pub(super) async fn handle_exit_plan_mode(
    shared: &SessionShared,
    state: &LoopState,
    turn_tx: mpsc::Sender<Event>,
    sub_id: String,
) {
    let markdown = read_latest_plan_file(&shared.cfg.current_workspace())
        .unwrap_or_else(|| FALLBACK_PLAN_MARKDOWN.to_string());
    shared
        .plan_coordinator()
        .dispatch_ready(
            turn_tx,
            sub_id,
            markdown,
            shared.has_persisted_session(state),
        )
        .await;
}

/// v1.x S4:`/effort` 调节下一轮 `model_call` 的 thinking effort 并失效缓存保温。
pub(super) fn handle_set_effort(
    shared: &SessionShared,
    effort: zhuye_protocol::ReasoningEffortMirror,
) {
    // v1.x 保温:effort 改变 thinking 配置 → 下一请求 wire 形态变化 → 取消在飞保温 + bump 代际。
    shared.cfg.cache_warming.cancel_active();
    shared.cfg.bump_cache_generation();
    tracing::info!(
        ?effort,
        "effort override applied; will take effect on next model_call"
    );
    shared.cfg.set_effort(effort);
}

/// 显式切换权限模式；遵循 v1.3 安全基线将 legacy `Bypass` 降级为 `Prompt`。
pub(super) fn handle_set_permission_mode(
    shared: &SessionShared,
    state: &LoopState,
    mode: zhuye_protocol::PermissionMode,
) {
    let target = sanitize_permission_mode_for_baseline(mode);
    if matches!(target, zhuye_protocol::PermissionMode::Prompt) && mode != target {
        use zhuye_protocol::{EVENT_ID_NONE, EventMsg, PermissionModeChangedEvent};
        let ev = Event::new(
            EVENT_ID_NONE,
            EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                from: mode,
                to: target,
            }),
        );
        fan_out_session(&shared.session_subs, &shared.session_seq, &ev);
        tracing::warn!(
            requested = ?mode,
            effective = ?target,
            "downgraded legacy PermissionMode::Bypass to Prompt per v1.3 safety baseline"
        );
    }
    // v1.x 修复:用户显式接管模式 = 所有在途 plan 审批作废。
    apply_mode_and_cancel_plans(shared, state, target);
}

/// 循环切换下一个 UI 权限模式。
pub(super) fn handle_cycle_permission_mode(shared: &SessionShared, state: &LoopState) {
    let next = shared.cfg.permission_mode().next_in_ui_cycle();
    apply_mode_and_cancel_plans(shared, state, next);
}

fn apply_mode_and_cancel_plans(
    shared: &SessionShared,
    state: &LoopState,
    target: zhuye_protocol::PermissionMode,
) {
    shared.plan_approval_gate.cancel_all();
    apply_permission_mode_change(
        &shared.cfg.permission_mode,
        shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()),
        target,
        &shared.session_subs,
        Arc::clone(&shared.session_seq),
        &shared.turn_subs,
        shared.has_persisted_session(state),
    );
}

/// v1.2 P1:进入目标模式 —— 装配 `GoalController`；无可用 LLM client 时诚实报错。
pub(super) async fn handle_enter_goal_mode(
    shared: &SessionShared,
    turn_tx: &mpsc::Sender<Event>,
    goal: String,
    verify_command: Option<String>,
    token_budget: Option<u64>,
) {
    let mut spec = shared
        .cfg
        .policy
        .resolve(zhuye_llm::policy::Role::Main)
        .primary
        .clone();
    if spec.is_empty() {
        spec = shared.cfg.current_model();
    }
    let Some(nc) = shared.registry.next_for(&spec, &[]) else {
        // 如实上报 error 事件，避免前端「目标模式」指示亮起而后端实际未激活。
        tracing::warn!("goal: no LLM client available for verification");
        let ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "GOAL_NO_CLIENT".into(),
                message: "目标模式未开启:没有可用的 LLM 客户端(检查 provider / api_key 配置)"
                    .into(),
                details: None,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    };
    let controller = Arc::new(zhuye_goal::GoalController::new(
        &goal,
        verify_command,
        token_budget,
        nc.client.clone(),
        shared.cfg.cancel.clone(),
        shared.cfg.telemetry.clone(),
    ));
    *shared.cfg.goal.write() = Some(controller);
    tracing::info!(goal = %goal, "goal mode entered");
}

/// 退出目标模式并清空控制器状态。
pub(super) fn handle_exit_goal_mode(shared: &SessionShared) {
    if let Some(c) = shared.cfg.goal.write().take() {
        c.clear();
    }
    tracing::info!("goal mode exited");
}

/// v1.3 安全基线:legacy `PermissionMode::Bypass` 仅因序列化兼容保留，入口一律降级为 `Prompt`。
pub(super) fn sanitize_permission_mode_for_baseline(
    requested: zhuye_protocol::PermissionMode,
) -> zhuye_protocol::PermissionMode {
    match requested {
        zhuye_protocol::PermissionMode::Bypass => zhuye_protocol::PermissionMode::Prompt,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, default_m4_deps};
    use crate::submission_loop::test_support::{new_harness, new_harness_with};
    use tokio_util::sync::CancellationToken;
    use zhuye_protocol::{PermissionMode, RolloutRecord, Submission, ThreadSettingsOverrides};

    #[derive(Debug)]
    struct TruncateStubRecorder {
        dropped: usize,
        records: Vec<RolloutRecord>,
    }

    #[async_trait::async_trait]
    impl zhuye_protocol::RolloutRecorder for TruncateStubRecorder {
        async fn record(&self, _: RolloutRecord) -> Result<(), zhuye_protocol::RolloutError> {
            Ok(())
        }
        async fn replay(
            &self,
            _: zhuye_protocol::ThreadId,
        ) -> Result<Vec<RolloutRecord>, zhuye_protocol::RolloutError> {
            Ok(self.records.clone())
        }
        async fn list_sessions(
            &self,
        ) -> Result<Vec<zhuye_protocol::SessionInfo>, zhuye_protocol::RolloutError> {
            Ok(Vec::new())
        }
        async fn truncate_after(
            &self,
            _: Option<&TurnId>,
        ) -> Result<usize, zhuye_protocol::RolloutError> {
            Ok(self.dropped)
        }
    }

    #[tokio::test]
    async fn rewind_rebinds_todos_and_serial_history_arcs() {
        let mut cfg = AgentConfig::new("openai/gpt-4o", ".");
        cfg.dynamic_context = true;
        cfg.serial_turns = true;
        let recorder = Arc::new(TruncateStubRecorder {
            dropped: 2,
            records: Vec::new(),
        });
        let mut m4 = default_m4_deps("test");
        m4.recorder = Some(recorder);
        cfg.m4 = Some(m4);

        let (shared, mut state, turn_tx, mut turn_rx, _) = new_harness_with(cfg);
        let stale_todos = Arc::clone(&state.todos_slot);
        let stale_todo_lock = Arc::clone(&state.todo_persistence);
        let stale_history = Arc::clone(&state.serial_history);

        handle_rewind(&shared, &mut state, "sub-rewind".into(), &turn_tx, None).await;

        assert!(!Arc::ptr_eq(&stale_todos, &state.todos_slot));
        assert!(!Arc::ptr_eq(&stale_todo_lock, &state.todo_persistence));
        assert!(!Arc::ptr_eq(&stale_history, &state.serial_history));
        let ev = turn_rx.recv().await.expect("TurnRewound event");
        assert!(matches!(
            ev.msg,
            EventMsg::TurnRewound(e) if e.truncated_after == 2
        ));
    }

    #[tokio::test]
    async fn interrupt_cancels_in_flight_turns_without_killing_session_cancel() {
        let (shared, mut state, turn_tx, _turn_rx, _) = new_harness(".");
        let turn_tok = shared.cfg.cancel.child_token();
        shared
            .active_turns
            .lock()
            .insert(TurnId::new(), turn_tok.clone());

        let (queued_tx, mut queued_rx) = tokio::sync::mpsc::channel(4);
        state.pending.push_back((
            Submission {
                id: "q-1".into(),
                op: zhuye_protocol::Op::UserInput {
                    items: vec![],
                    thread_settings: ThreadSettingsOverrides::default(),
                },
                trace: None,
                source_command: None,
                workspace: None,
                client_user_message_id: None,
            },
            queued_tx,
        ));

        handle_interrupt(&shared, &mut state, "sub-int".into(), &turn_tx, None).await;

        assert!(turn_tok.is_cancelled());
        assert!(!shared.cfg.cancel.is_cancelled());
        assert!(shared.active_turns.lock().is_empty());
        assert_eq!(
            shared.cfg.take_last_abort_reason(),
            Some(AbortReason::UserInterrupt)
        );
        let aborted = queued_rx.recv().await.expect("queued TurnAborted");
        assert!(matches!(aborted.msg, EventMsg::TurnAborted(_)));
    }

    #[tokio::test]
    async fn set_permission_mode_downgrades_legacy_bypass_to_prompt() {
        let (shared, state, _, _, mut sub_ev_rx) = new_harness(".");
        handle_set_permission_mode(&shared, &state, PermissionMode::Bypass);
        assert_eq!(shared.cfg.permission_mode(), PermissionMode::Prompt);
        let ev = sub_ev_rx.recv().await.expect("migration notification");
        assert!(matches!(
            ev.msg,
            EventMsg::PermissionModeChanged(e) if e.from == PermissionMode::Bypass && e.to == PermissionMode::Prompt
        ));
        let _ = CancellationToken::new();
    }
}
