//! 会话生命周期、控制面与模式切换处理器。

use std::sync::Arc;

use tokio::sync::mpsc;
use zhuye_hooks::HookEvent;
use zhuye_protocol::{
    AbortReason, ApprovalKind, ApprovalRequestEvent, AskUserInputEvent, AskUserQuestionEvent,
    ContextCompactedEvent, ContextCompactedStrategy, Event, EventMsg, InteractionKind,
    InteractionOutcome, InteractionResolvedEvent, MessageRole, PendingInteraction, Question,
    ReviewDecision, RolloutRecord, TurnAbortedEvent, TurnId,
};

use super::turn_runner::abort_queued_turns;
use super::{LoopState, SessionShared};
use crate::session_io::{apply_permission_mode_change, fan_out_session_reliable};

/// `/compact` 请求排队到下一回合 `pre_loop` 执行，并发出即时确认事件。
pub(super) async fn handle_compact(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    instructions: Option<String>,
) {
    // 压缩将改写历史 → 原子失效全部前缀缓存面（保温 + 代际 + 快照 + 压缩前缀）。
    shared.cfg.invalidate_prompt_cache();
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
    // 用户主动中断时清空待触发的扩展自动续跑队列，并通知中断监听器清理状态（如直连 goal-mode）。
    // 同时须在 drain active_turns 之前同步置位 suppress_auto_bg_wake，封死 submission_loop
    // 下一轮迭代抢在被取消回合收尾前立刻触发 bg-wake-* 的竞态窗口。
    *shared.suppress_auto_bg_wake.lock() = true;
    shared.pending_scheduled_turns.lock().clear();
    let listeners = shared.cfg.plugin_interrupt_listeners.read().clone();
    for listener in listeners {
        listener.on_interrupt(None);
    }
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
    let target = to_turn_id
        .as_deref()
        .and_then(|s| TurnId::parse_str(s).ok());
    let dropped = crate::ledger::SessionLedger::rewind(
        &shared.cfg,
        shared.session_id,
        target.as_ref(),
        &mut state.todos_slot,
        &mut state.todo_persistence,
        &mut state.serial_history,
        &mut state.boot_hydration,
    )
    .await;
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
    // 同步收敛在飞子代理与后台任务，避免游离任务在线程关闭后继续运行或写盘。
    if let Some(reg) = &shared.cfg.subagent_runtime {
        let cancelled = reg.cancel_all();
        if cancelled > 0 {
            tracing::debug!(cancelled, "shutdown: cancelled active subagents");
        }
    }
    let killed_bg = shared.background_tasks.kill_all();
    if killed_bg > 0 {
        tracing::debug!(killed_bg, "shutdown: killed active background tasks");
    }
    // v1.6:SessionEnd hook —— 显式关闭路径(与 SessionStart 配对)，并通知已挂载插件清理在途交互（如 Plan waiter）。
    let _ = shared
        .hook_engine
        .dispatch(&HookEvent::SessionEnd {
            session_id: shared.session_id,
            reason: "shutdown".into(),
        })
        .await;
    state.session_end_sent = true;
    // 发送 ShutdownComplete 前将 rollout 缓冲区落盘，确保关机等待方拿到即已持久化。
    if let Some(m4) = &shared.cfg.m4
        && let Some(recorder) = &m4.recorder
        && let Err(err) = recorder.flush().await
    {
        tracing::warn!(error = %err, "shutdown: failed to flush rollout recorder");
    }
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

/// v1.x S4:`/effort` 调节下一轮 `model_call` 的 thinking effort 并失效缓存保温。
pub(super) fn handle_set_effort(
    shared: &SessionShared,
    effort: zhuye_protocol::ReasoningEffortMirror,
) {
    // effort 改变 thinking 配置 → 下一请求 wire 形态变化 → 原子失效全部前缀缓存。
    shared.cfg.invalidate_prompt_cache();
    tracing::info!(
        ?effort,
        "effort override applied; will take effect on next model_call"
    );
    shared.cfg.set_effort(effort);
}

/// 显式切换权限模式；遵循 v1.3 安全基线将 legacy `Bypass` 降级为 `Prompt`，
/// 且进入 `Plan` 前校验 `plan_mode_gate` 处于激活状态（fail-closed，防伪只读模式）。
pub(super) async fn handle_set_permission_mode(
    shared: &SessionShared,
    state: &LoopState,
    sub_id: &str,
    turn_tx: &mpsc::Sender<Event>,
    mode: zhuye_protocol::PermissionMode,
) {
    let target = sanitize_permission_mode_for_baseline(mode);
    if matches!(target, zhuye_protocol::PermissionMode::Plan)
        && !shared.hook_engine.has_active_hook("plan_mode_gate")
    {
        tracing::warn!(
            "refusing SetPermissionMode(Plan): plan_mode_gate hook not active (plan-mode disabled or pure profile)"
        );
        super::emit_plugin_disabled_error(
            shared,
            sub_id,
            turn_tx,
            "plan-mode",
            "set_permission_mode",
        )
        .await;
        return;
    }
    if matches!(target, zhuye_protocol::PermissionMode::Prompt) && mode != target {
        use zhuye_protocol::{EVENT_ID_NONE, EventMsg, PermissionModeChangedEvent};
        let ev = Event::new(
            EVENT_ID_NONE,
            EventMsg::PermissionModeChanged(PermissionModeChangedEvent {
                from: mode,
                to: target,
            }),
        );
        fan_out_session_reliable(&shared.session_subs, &shared.session_seq, &ev).await;
        tracing::warn!(
            requested = ?mode,
            effective = ?target,
            "downgraded legacy PermissionMode::Bypass to Prompt per v1.3 safety baseline"
        );
    }
    // v1.x 修复:用户显式接管模式 = 所有在途 plan 审批作废。
    apply_mode_and_cancel_plans(shared, state, target).await;
}

/// 循环切换下一个 UI 权限模式；当 `plan_mode_gate` 未启用时跳过 `Plan` 挡位。
pub(super) async fn handle_cycle_permission_mode(shared: &SessionShared, state: &LoopState) {
    let mut next = shared.cfg.permission_mode().next_in_ui_cycle();
    if matches!(next, zhuye_protocol::PermissionMode::Plan)
        && !shared.hook_engine.has_active_hook("plan_mode_gate")
    {
        next = next.next_in_ui_cycle();
    }
    apply_mode_and_cancel_plans(shared, state, next).await;
}

async fn apply_mode_and_cancel_plans(
    shared: &SessionShared,
    state: &LoopState,
    target: zhuye_protocol::PermissionMode,
) {
    let from = shared.cfg.permission_mode();
    if from != target {
        let listeners = shared.cfg.plugin_mode_listeners.read().clone();
        for listener in listeners {
            listener.on_permission_mode_changing(from, target);
        }
    }
    let prefix_cache = crate::prompt_cache::PromptPrefixCache::from_config(&shared.cfg);
    apply_permission_mode_change(
        &shared.cfg.permission_mode,
        shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()),
        Some(&prefix_cache),
        target,
        &shared.session_subs,
        Arc::clone(&shared.session_seq),
        &shared.turn_subs,
        shared.has_persisted_session(state),
    )
    .await;
}

/// 显式重命名会话标题：确保 `SessionMeta` 先于标题记录落盘，写入 `RolloutRecord::SessionTitle` 并广播更新事件。
pub(super) async fn handle_rename_session(
    shared: &SessionShared,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    title: String,
) {
    let Some(normalized) = zhuye_protocol::derive_title(&title) else {
        let ev = Event::new(
            sub_id,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "invalid_session_title".into(),
                message: "会话标题不能为空白字符串".into(),
                details: None,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    };
    if let Some(recorder) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()) {
        // 修复原因/依据：确保 JSONL 首行恒为 `SessionMeta`，避免重命名发生在首轮对话前导致索引漏判该会话。
        if !state.session_emitted {
            super::turn_runner::emit_session_configured_if_needed(shared, state, turn_tx).await;
        }
        if let Err(err) = recorder
            .record(zhuye_protocol::RolloutRecord::SessionTitle {
                title: normalized.clone(),
                source: zhuye_protocol::SessionTitleSource::User,
                at: chrono::Utc::now(),
            })
            .await
        {
            tracing::warn!(error = %err, "rename_session: failed to persist SessionTitle");
        }
    }
    let ev = Event::new(
        sub_id,
        EventMsg::SessionTitleUpdated(zhuye_protocol::SessionTitleUpdatedEvent {
            session_id: shared.session_id,
            title: normalized,
            source: zhuye_protocol::SessionTitleSource::User,
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// 查询当前会话尚未了结的全部挂起人机交互快照并响应 [`EventMsg::PendingInteractions`]。
pub(super) async fn handle_query_pending_interactions(
    shared: &SessionShared,
    state: &mut LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
) {
    emit_resurrected_prompts_once(shared, state, turn_tx).await;
    let interactions =
        zhuye_tools::approval::pending_snapshot(&shared.cfg.approval_context.pending);
    let ev = Event::new(
        sub_id,
        EventMsg::PendingInteractions(zhuye_protocol::PendingInteractionsEvent {
            session_id: shared.session_id,
            interactions,
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// 从历史某个回合边界分叉出新会话，可选联动还原对应工作区 Git Checkpoint 快照。
pub(super) async fn handle_fork_at_turn(
    shared: &SessionShared,
    _state: &LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    to_turn_id: Option<String>,
    restore_files: bool,
    label: Option<String>,
) {
    let Some(recorder) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()) else {
        let ev = Event::new(
            sub_id,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "recorder_unavailable".into(),
                message: "当前线程未启用 rollout 持久化，无法执行会话分叉".into(),
                details: None,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    };

    let target_turn = match to_turn_id.as_deref() {
        Some(raw) => match TurnId::parse_str(raw) {
            Ok(tid) => Some(tid),
            Err(err) => {
                let ev = Event::new(
                    sub_id,
                    EventMsg::Error(zhuye_protocol::ErrorEvent {
                        code: "invalid_turn_id".into(),
                        message: format!("非法的目标回合 ID `{raw}`: {err}"),
                        details: None,
                    }),
                );
                shared.emit_both(turn_tx, ev).await;
                return;
            }
        },
        None => None,
    };

    let history = match recorder.replay(shared.session_id).await {
        Ok(recs) => recs,
        Err(err) => {
            let ev = Event::new(
                sub_id,
                EventMsg::Error(zhuye_protocol::ErrorEvent {
                    code: "fork_replay_failed".into(),
                    message: format!("重放源会话记录失败: {err}"),
                    details: None,
                }),
            );
            shared.emit_both(turn_tx, ev).await;
            return;
        }
    };

    // 查找目标分叉回合或其之前最近的 Git Checkpoint SHA。
    let mut matched_sha: Option<String> = None;
    for rec in &history {
        if let zhuye_protocol::RolloutRecord::Checkpoint { turn_id, sha, .. } = rec {
            if target_turn.is_none_or(|t| t == *turn_id) {
                matched_sha = Some(sha.clone());
                if target_turn == Some(*turn_id) {
                    break;
                }
            }
        }
    }

    // 修复原因/依据：先校验 checkpoint SHA 存在并完成数据库/rollout 分叉，再执行破坏性工作区恢复，
    // 防止 fork_session 失败时工作区已被回滚但分叉会话并未创建。
    if restore_files && matched_sha.is_none() {
        let ev = Event::new(
            sub_id,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "checkpoint_not_found".into(),
                message: "所选分叉点缺少可恢复的 Git Checkpoint SHA".into(),
                details: None,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    }

    let child_id = zhuye_protocol::ThreadId::new();
    let branch_name = label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("fork-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S")));

    if let Err(err) = recorder
        .fork_session(
            shared.session_id,
            child_id,
            target_turn,
            &branch_name,
            matched_sha.as_deref(),
        )
        .await
    {
        let ev = Event::new(
            sub_id,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "fork_session_failed".into(),
                message: format!("创建分叉会话失败: {err}"),
                details: None,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    }

    let mut restored_files = 0usize;
    if restore_files && let Some(ref sha) = matched_sha {
        let ws = shared.cfg.current_workspace();
        if let Err(err) = zhuye_recovery::restore_git_checkpoint(&ws, sha) {
            let ev = Event::new(
                sub_id,
                EventMsg::Error(zhuye_protocol::ErrorEvent {
                    code: "restore_git_checkpoint_failed".into(),
                    message: format!("恢复工作区快照失败: {err}"),
                    details: None,
                }),
            );
            shared.emit_both(turn_tx, ev).await;
            return;
        }
        restored_files = 1;
    }

    let ev = Event::new(
        sub_id,
        EventMsg::SessionForked(zhuye_protocol::SessionForkedEvent {
            parent_session_id: shared.session_id,
            child_session_id: child_id,
            fork_turn_id: target_turn.map(|t| t.to_string()),
            branch_name: Some(branch_name),
            git_commit_sha: matched_sha,
            restored_files,
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

async fn finalize_resurrected_interaction(
    shared: &SessionShared,
    req_id: &str,
    kind: InteractionKind,
    outcome: InteractionOutcome,
    note: Option<String>,
) {
    zhuye_tools::approval::pending_resolve(&shared.cfg.approval_context.pending, req_id);
    if let Some(rec) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()) {
        let _ = rec.mark_interaction_resolved(req_id, outcome).await;
        let _ = rec
            .record(RolloutRecord::InteractionResolution {
                request_id: req_id.to_string(),
                outcome,
                at: chrono::Utc::now(),
            })
            .await;
        if let Some(msg) = note {
            let reminder = crate::reminder::wrap(&msg);
            let _ = rec
                .record(RolloutRecord::message(
                    TurnId::new(),
                    MessageRole::User,
                    serde_json::json!([zhuye_protocol::ContentBlock::text(reminder)]),
                ))
                .await;
        }
    }
    let resolved_ev = Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        EventMsg::InteractionResolved(InteractionResolvedEvent {
            request_id: req_id.to_string(),
            kind,
            outcome,
        }),
    );
    fan_out_session_reliable(&shared.session_subs, &shared.session_seq, &resolved_ev).await;
}

/// 跨 `--resume` 启动时复活未了结的挂起交互，注册可用 waiter 并自动清理已过期的历史条目。
/// 若至少存在一条活跃复活条目则返回 `true`。
pub(super) async fn arm_resurrected_interactions(
    shared: &Arc<SessionShared>,
    boot_hydration: Option<&crate::ledger::HydratedSession>,
) -> bool {
    let mut items: Vec<PendingInteraction> =
        boot_hydration.map_or_default(|h| h.pending_interactions.clone());
    if let Some(rec) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.as_ref())
        && let Ok(db_items) = rec.load_pending_interactions(shared.session_id).await
    {
        for item in db_items {
            if !items
                .iter()
                .any(|existing| existing.request_id == item.request_id)
            {
                items.push(item);
            }
        }
    }
    if items.is_empty() {
        return false;
    }
    let mut armed_any = false;
    let now = current_epoch_ms();
    for entry in items {
        if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
            finalize_resurrected_interaction(
                shared,
                &entry.request_id,
                entry.kind.clone(),
                InteractionOutcome::Expired,
                None,
            )
            .await;
            continue;
        }
        armed_any = true;
        zhuye_tools::approval::pending_register(
            &shared.cfg.approval_context.pending,
            entry.clone(),
        );
        match &entry.kind {
            InteractionKind::Tool { tool_name } => {
                let mut waiters = shared.approval_waiters.lock();
                if waiters.contains_key(&entry.request_id) {
                    continue;
                }
                let (tx, rx) = tokio::sync::oneshot::channel::<ReviewDecision>();
                waiters.insert(entry.request_id.clone(), tx);
                drop(waiters);
                let shared_bg = Arc::clone(shared);
                let req_id = entry.request_id.clone();
                let tool_name = tool_name.clone();
                let kind = entry.kind.clone();
                tokio::spawn(async move {
                    let cancel = shared_bg.cfg.cancel.clone();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        res = rx => {
                            if let Ok(decision) = res {
                                if matches!(decision, ReviewDecision::ApproveForSession) {
                                    shared_bg.session_allow.lock().insert(tool_name.clone());
                                }
                                let note = format!(
                                    "[resumed-interaction] 上一进程挂起的工具审批 `{tool_name}` (request_id={req_id}) 已由用户决定: {decision:?}。已执行过的工具调用不会自动重放。"
                                );
                                finalize_resurrected_interaction(
                                    &shared_bg,
                                    &req_id,
                                    kind,
                                    InteractionOutcome::Answered,
                                    Some(note),
                                ).await;
                            } else {
                                shared_bg.approval_waiters.lock().remove(&req_id);
                            }
                        }
                    }
                });
            }
            InteractionKind::Hook { hook_name } => {
                let mut waiters = shared.approval_waiters.lock();
                if waiters.contains_key(&entry.request_id) {
                    continue;
                }
                let (tx, rx) = tokio::sync::oneshot::channel::<ReviewDecision>();
                waiters.insert(entry.request_id.clone(), tx);
                drop(waiters);
                let shared_bg = Arc::clone(shared);
                let req_id = entry.request_id.clone();
                let hook_name = hook_name.clone();
                let kind = entry.kind.clone();
                tokio::spawn(async move {
                    let cancel = shared_bg.cfg.cancel.clone();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        res = rx => {
                            if let Ok(decision) = res {
                                let note = format!(
                                    "[resumed-interaction] 上一进程挂起的钩子审批 `{hook_name}` (request_id={req_id}) 已由用户决定: {decision:?}。"
                                );
                                finalize_resurrected_interaction(
                                    &shared_bg,
                                    &req_id,
                                    kind,
                                    InteractionOutcome::Answered,
                                    Some(note),
                                ).await;
                            }
                        }
                    }
                });
            }
            InteractionKind::Question => {
                let mut waiters = shared.question_waiters.lock();
                if waiters.contains_key(&entry.request_id) {
                    continue;
                }
                let (tx, rx) = tokio::sync::oneshot::channel::<zhuye_protocol::AskUserAnswer>();
                waiters.insert(entry.request_id.clone(), tx);
                drop(waiters);
                let shared_bg = Arc::clone(shared);
                let req_id = entry.request_id.clone();
                let kind = entry.kind.clone();
                tokio::spawn(async move {
                    let cancel = shared_bg.cfg.cancel.clone();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        res = rx => {
                            if let Ok(ans) = res {
                                let ans_json = serde_json::to_string(&ans).unwrap_or_default();
                                let note = format!(
                                    "[resumed-interaction] 上一进程挂起的问答 (request_id={req_id}) 收到用户回复: {ans_json}"
                                );
                                finalize_resurrected_interaction(
                                    &shared_bg,
                                    &req_id,
                                    kind,
                                    InteractionOutcome::Answered,
                                    Some(note),
                                ).await;
                            }
                        }
                    }
                });
            }
            InteractionKind::AskUser => {
                let mut waiters = shared.user_input_waiters.lock();
                if waiters.contains_key(&entry.request_id) {
                    continue;
                }
                let (tx, rx) = tokio::sync::oneshot::channel::<String>();
                waiters.insert(entry.request_id.clone(), tx);
                drop(waiters);
                let shared_bg = Arc::clone(shared);
                let req_id = entry.request_id.clone();
                let kind = entry.kind.clone();
                tokio::spawn(async move {
                    let cancel = shared_bg.cfg.cancel.clone();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        res = rx => {
                            if let Ok(text) = res {
                                let note = format!(
                                    "[resumed-interaction] 上一进程挂起的自由文本询问 (request_id={req_id}) 收到用户回复: {text}"
                                );
                                finalize_resurrected_interaction(
                                    &shared_bg,
                                    &req_id,
                                    kind,
                                    InteractionOutcome::Answered,
                                    Some(note),
                                ).await;
                            }
                        }
                    }
                });
            }
            InteractionKind::Plan { .. } | InteractionKind::McpElicitation { .. } => {
                // Plan 由 Op::PlanApproval 按 recorder 未决行结算；MCP Elicitation 绑定实时进程通道，不跨重启复活。
            }
        }
    }
    armed_any
}

/// 在首轮事件流或首次查询时，为跨 `--resume` 复活的未决交互补发一次重建提示事件。
pub(super) async fn emit_resurrected_prompts_once(
    shared: &SessionShared,
    state: &mut LoopState,
    turn_tx: &mpsc::Sender<Event>,
) {
    if !state.has_resurrected_pending || state.resurrected_prompts_emitted {
        return;
    }
    state.resurrected_prompts_emitted = true;
    let items = zhuye_tools::approval::pending_snapshot(&shared.cfg.approval_context.pending);
    if items.is_empty() {
        return;
    }
    for entry in items {
        let maybe_ev = match &entry.kind {
            InteractionKind::Tool { tool_name } => {
                let args = entry
                    .payload
                    .get("args")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                Some(Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    EventMsg::ApprovalRequest(ApprovalRequestEvent {
                        request_id: entry.request_id.clone(),
                        kind: ApprovalKind::Tool {
                            tool_name: tool_name.clone(),
                            args,
                        },
                        risk: zhuye_protocol::RiskLevel::Medium,
                        source_role: None,
                        source_session_id: None,
                    }),
                ))
            }
            InteractionKind::Hook { hook_name } => {
                let preview = entry
                    .payload
                    .get("decision_preview")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&entry.summary)
                    .to_string();
                Some(Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    EventMsg::ApprovalRequest(ApprovalRequestEvent {
                        request_id: entry.request_id.clone(),
                        kind: ApprovalKind::Hook {
                            hook_name: hook_name.clone(),
                            decision_preview: preview,
                        },
                        risk: zhuye_protocol::RiskLevel::Medium,
                        source_role: None,
                        source_session_id: None,
                    }),
                ))
            }
            InteractionKind::Question => entry
                .payload
                .get("questions")
                .and_then(|v| serde_json::from_value::<Vec<Question>>(v.clone()).ok())
                .map(|questions| {
                    Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        EventMsg::AskUserQuestion(AskUserQuestionEvent::new(
                            entry.request_id.clone(),
                            questions,
                        )),
                    )
                }),
            InteractionKind::AskUser => {
                let prompt = entry
                    .payload
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&entry.summary)
                    .to_string();
                let mut ev = AskUserInputEvent::new(entry.request_id.clone(), prompt);
                if entry.payload.get("secret").and_then(|v| v.as_bool()) == Some(true) {
                    ev = ev.with_secret(true);
                }
                if let Some(ph) = entry.payload.get("placeholder").and_then(|v| v.as_str()) {
                    ev = ev.with_placeholder(ph);
                }
                Some(Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    EventMsg::AskUserInput(ev),
                ))
            }
            InteractionKind::Plan { .. } | InteractionKind::McpElicitation { .. } => None,
        };
        if let Some(ev) = maybe_ev {
            shared.emit_both(turn_tx, ev).await;
        }
    }
    let snap = zhuye_tools::approval::pending_snapshot(&shared.cfg.approval_context.pending);
    if !snap.is_empty() {
        let ev = Event::new(
            zhuye_protocol::EVENT_ID_NONE,
            EventMsg::PendingInteractions(zhuye_protocol::PendingInteractionsEvent {
                session_id: shared.session_id,
                interactions: snap,
            }),
        );
        shared.emit_both(turn_tx, ev).await;
    }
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
        cfg.provenance_tracker.mark("workspace:stale");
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
        assert!(
            !shared.cfg.provenance_tracker.is_tainted("workspace:stale"),
            "回退截断后必须清洗不再存在的来源污染状态"
        );
        assert_eq!(*shared.cfg.todos_slot.read(), *state.todos_slot.read());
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
        let (shared, state, turn_tx, _, mut sub_ev_rx) = new_harness(".");
        handle_set_permission_mode(
            &shared,
            &state,
            "sub-bypass",
            &turn_tx,
            PermissionMode::Bypass,
        )
        .await;
        assert_eq!(shared.cfg.permission_mode(), PermissionMode::Prompt);
        let ev = sub_ev_rx.recv().await.expect("migration notification");
        assert!(matches!(
            ev.msg,
            EventMsg::PermissionModeChanged(e) if e.from == PermissionMode::Bypass && e.to == PermissionMode::Prompt
        ));
        let _ = CancellationToken::new();
    }

    #[tokio::test]
    async fn set_and_cycle_permission_mode_fail_closed_without_plan_mode_gate() {
        let (shared, state, turn_tx, mut turn_rx, _) = new_harness(".");
        assert!(!shared.hook_engine.has_active_hook("plan_mode_gate"));

        handle_set_permission_mode(&shared, &state, "sub-plan", &turn_tx, PermissionMode::Plan)
            .await;
        assert_eq!(
            shared.cfg.permission_mode(),
            PermissionMode::Auto,
            "未注册 plan_mode_gate 时不得切入 Plan 模式"
        );
        let err_ev = turn_rx.recv().await.expect("plugin_disabled error event");
        assert!(matches!(
            err_ev.msg,
            EventMsg::Error(e) if e.code == "plugin_disabled"
        ));

        shared.cfg.set_permission_mode(PermissionMode::Prompt);
        handle_cycle_permission_mode(&shared, &state).await;
        assert_ne!(
            shared.cfg.permission_mode(),
            PermissionMode::Plan,
            "CyclePermissionMode 在无 plan_mode_gate 时必须跳过 Plan"
        );
    }
}
