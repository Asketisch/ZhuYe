//! Plan 模式审批协调器：统一收口 `Op` 路径与 `tool_exec` 工具路径。
//!
//! 两处共用相同的「gate 注册 → 落盘 → 发送事件 → 等待决策 → 翻转 `PermissionMode`」
//! 状态迁移，不再在 `submission_loop` 与 `tool_exec` 之间做 8 参数双向回调。

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use zhuye_protocol::{
    ContentBlock, Event, EventMsg, PermissionMode, PermissionModeChangedEvent, PlanApprovalChoice,
    PlanApprovedEvent, PlanId, PlanReadyEvent, PlanRejectedEvent, PlanRequestEvent, RolloutRecord,
    RolloutRecorder,
};
use zhuye_tools::PlanApprovalGate;

use crate::config::AgentConfig;
use crate::plan::storage::{persist_plan_markdown, read_latest_plan_file, resolve_plan_markdown};
use crate::plan::turn_state::PlanTurnState;
use crate::session_io::{SessionSeq, fan_out_session_reliable, persist_rollout_best_effort};

/// Plan 审批方向，决定同一个 [`PlanApprovalChoice`] 落入哪个目标权限模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDirection {
    /// `ExitPlanMode`：离开 Plan 模式进入执行（`AutoMode` → `AcceptEdits`，`ManualApprove` → `Prompt`）。
    Exit,
    /// `EnterPlanMode`：进入 `PermissionMode::Plan`。
    Enter,
}

/// 单向作用域的 Plan 模式协调句柄（只持有门禁、订阅扇出、序号、模式/工作区锁与 recorder）。
#[derive(Clone)]
pub struct PlanCoordinator {
    gate: Arc<PlanApprovalGate>,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
    permission_mode: Arc<RwLock<PermissionMode>>,
    workspace: Arc<RwLock<PathBuf>>,
    recorder: Option<Arc<dyn RolloutRecorder>>,
    prefix_cache: Option<crate::prompt_cache::PromptPrefixCache>,
}

impl PlanCoordinator {
    /// 构造作用域精确的 Plan 协调句柄。
    pub(crate) fn new(
        gate: Arc<PlanApprovalGate>,
        session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
        session_seq: Arc<SessionSeq>,
        permission_mode: Arc<RwLock<PermissionMode>>,
        workspace: Arc<RwLock<PathBuf>>,
        recorder: Option<Arc<dyn RolloutRecorder>>,
    ) -> Self {
        Self {
            gate,
            session_subs,
            session_seq,
            permission_mode,
            workspace,
            recorder,
            prefix_cache: None,
        }
    }

    /// 绑定前缀缓存，以便计划审批触发模式切换时同步原子失效。
    pub(crate) fn with_prefix_cache(
        mut self,
        cache: crate::prompt_cache::PromptPrefixCache,
    ) -> Self {
        self.prefix_cache = Some(cache);
        self
    }

    /// 从会话共享 [`AgentConfig`] 构建协调句柄（`submission_loop` / 测试共用）。
    pub(crate) fn from_config(
        gate: Arc<PlanApprovalGate>,
        session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
        session_seq: Arc<SessionSeq>,
        cfg: &AgentConfig,
    ) -> Self {
        Self::new(
            gate,
            session_subs,
            session_seq,
            Arc::clone(&cfg.permission_mode),
            Arc::clone(&cfg.workspace),
            cfg.m4.as_ref().and_then(|m| m.recorder.clone()),
        )
        .with_prefix_cache(crate::prompt_cache::PromptPrefixCache::from_config(cfg))
    }

    /// 供 `Op::PlanApproval` / `SetPermissionMode` 路由审批或取消在飞 waiter。
    pub fn gate(&self) -> &Arc<PlanApprovalGate> {
        &self.gate
    }

    /// 当前权限模式快照。
    pub fn permission_mode(&self) -> PermissionMode {
        *self.permission_mode.read()
    }

    /// 当前工作区路径快照。
    pub fn current_workspace(&self) -> PathBuf {
        self.workspace.read().clone()
    }

    /// 将用户审批决策落入会话级 `permission_mode` 并可靠广播给全部订阅者。
    pub async fn apply_choice(
        &self,
        choice: PlanApprovalChoice,
        plan_id: PlanId,
        direction: PlanDirection,
        sub_id: &str,
    ) {
        apply_plan_approval_choice(
            choice,
            plan_id,
            direction,
            &self.permission_mode,
            self.recorder.as_ref(),
            self.prefix_cache.as_ref(),
            sub_id,
            &self.session_subs,
            Arc::clone(&self.session_seq),
        )
        .await;
    }

    /// `Op::EnterPlanMode` 入口：先注册 waiter 再发送 `PlanRequest`，并在后台等待决策。
    pub async fn dispatch_request(
        &self,
        turn_tx: mpsc::Sender<Event>,
        sub_id: String,
        task: String,
        meta_written: bool,
    ) {
        if self.permission_mode() == PermissionMode::Plan {
            tracing::info!(
                %task,
                "EnterPlanMode requested but already in Plan mode; skipping PlanRequest"
            );
            return;
        }
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            task.clone(),
            serde_json::json!({ "task": task }),
        );
        let request_at = chrono::Utc::now();
        if meta_written {
            persist_rollout_best_effort(self.recorder.as_ref(), || RolloutRecord::PlanRequest {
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
            return;
        }
        tracing::info!(plan_id = %plan_id, %task, "plan request emitted");
        spawn_plan_waiter(
            rx,
            plan_id,
            PlanDirection::Enter,
            Arc::clone(&self.permission_mode),
            self.recorder.clone(),
            self.prefix_cache.clone(),
            sub_id,
            Arc::clone(&self.session_subs),
            Arc::clone(&self.session_seq),
        );
    }

    /// `Op::ExitPlanMode`（`/exit-plan` slash）入口：先注册 waiter 再发送 `PlanReady`，后台等决策。
    pub async fn dispatch_ready(
        &self,
        turn_tx: mpsc::Sender<Event>,
        sub_id: String,
        markdown: String,
        meta_written: bool,
    ) {
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            markdown.chars().take(120).collect::<String>(),
            serde_json::json!({ "markdown": markdown }),
        );
        let plan_path = persist_plan_markdown(&self.current_workspace(), plan_id, &markdown);
        let ready_at = chrono::Utc::now();
        let ready_path = plan_path.clone();
        let ready_markdown = markdown.clone();
        if meta_written {
            persist_rollout_best_effort(self.recorder.as_ref(), || RolloutRecord::PlanReady {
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
        spawn_plan_waiter(
            rx,
            plan_id,
            PlanDirection::Exit,
            Arc::clone(&self.permission_mode),
            self.recorder.clone(),
            self.prefix_cache.clone(),
            sub_id,
            Arc::clone(&self.session_subs),
            Arc::clone(&self.session_seq),
        );
    }

    /// `tool_exec` 检测到 `ExitPlanModeTool` 后阻塞等待用户审批（`turn_cancel` 响应 Interrupt/Shutdown）。
    pub async fn dispatch_ready_blocking(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        markdown: String,
        turn_cancel: &CancellationToken,
    ) -> Option<PlanApprovalChoice> {
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            markdown.chars().take(120).collect::<String>(),
            serde_json::json!({ "markdown": markdown }),
        );
        let plan_path = persist_plan_markdown(&self.current_workspace(), plan_id, &markdown);
        let ready_at = chrono::Utc::now();
        let ready_path = plan_path.clone();
        let ready_markdown = markdown.clone();
        persist_rollout_best_effort(self.recorder.as_ref(), || RolloutRecord::PlanReady {
            plan_id,
            markdown: ready_markdown,
            path: ready_path,
            at: ready_at,
        });
        if turn_tx
            .send(Event::new(
                sub_id,
                EventMsg::PlanReady(PlanReadyEvent {
                    plan_id,
                    markdown: markdown.clone(),
                    path: plan_path,
                }),
            ))
            .await
            .is_err()
        {
            let _ = self.gate.cancel(plan_id);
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
        // 修复原因/依据：监听回合级 `turn_cancel`（父级 `cfg.cancel` 级联），避免仅监听
        // 会话级令牌导致 `Op::Interrupt` 无法唤醒阻塞中的 plan 审批弹窗。
        await_blocking_decision(self, rx, plan_id, PlanDirection::Exit, sub_id, turn_cancel).await
    }

    /// `tool_exec` 检测到 `EnterPlanModeTool` 后阻塞等待用户确认是否进入计划模式。
    pub async fn dispatch_request_blocking(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        task: String,
        turn_cancel: &CancellationToken,
    ) -> Option<PlanApprovalChoice> {
        if self.permission_mode() == PermissionMode::Plan {
            tracing::info!(
                %task,
                "EnterPlanMode requested but already in Plan mode; skipping PlanRequest"
            );
            return None;
        }
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            task.clone(),
            serde_json::json!({ "task": task }),
        );
        let request_at = chrono::Utc::now();
        persist_rollout_best_effort(self.recorder.as_ref(), || RolloutRecord::PlanRequest {
            plan_id,
            task: task.clone(),
            at: request_at,
        });
        if turn_tx
            .send(Event::new(
                sub_id,
                EventMsg::PlanRequest(PlanRequestEvent {
                    plan_id,
                    task: task.clone(),
                }),
            ))
            .await
            .is_err()
        {
            let _ = self.gate.cancel(plan_id);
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
        await_blocking_decision(self, rx, plan_id, PlanDirection::Enter, sub_id, turn_cancel).await
    }

    /// 处理 `tool_exec` 中 `EnterPlanMode` / `ExitPlanMode` 的派发、阻断与决策信号回写。
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_plan_tool_result(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        result: &mut zhuye_tools::ToolResult,
        step_blocks_for_plan: &[ContentBlock],
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        turn_cancel: &CancellationToken,
        plan_state: &mut PlanTurnState,
    ) {
        match tool_name {
            "EnterPlanMode" => {
                if self.permission_mode() == PermissionMode::Plan {
                    tracing::info!(
                        tool_call_id = %result.call_id,
                        "EnterPlanMode called but already in Plan mode; skipping PlanRequest dispatch"
                    );
                } else if result.is_error {
                    emit_plan_rejected(
                        turn_tx,
                        sub_id,
                        format!(
                            "EnterPlanMode tool failed: {}",
                            summarize_tool_error(result)
                        ),
                        self.recorder.as_ref(),
                    )
                    .await;
                } else {
                    let task = args
                        .get("task")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if task.is_empty() {
                        emit_plan_rejected(
                            turn_tx,
                            sub_id,
                            "EnterPlanMode tool returned empty 'task'".to_string(),
                            self.recorder.as_ref(),
                        )
                        .await;
                    } else {
                        let _ = self
                            .dispatch_request_blocking(turn_tx, sub_id, task, turn_cancel)
                            .await;
                    }
                }
            }
            "ExitPlanMode" => {
                // 不限制必须已在 Plan 模式：非 Plan 模式下直接调用 `ExitPlanMode`
                // 属于上游集成测试覆盖的合法工作流（PlanApprovalGate 始终走人工确认）。
                if result.is_error {
                    emit_plan_rejected(
                        turn_tx,
                        sub_id,
                        format!("ExitPlanMode tool failed: {}", summarize_tool_error(result)),
                        self.recorder.as_ref(),
                    )
                    .await;
                } else {
                    let workspace = self.current_workspace();
                    let markdown = read_latest_plan_file(&workspace)
                        .unwrap_or_else(|| resolve_plan_markdown(args, step_blocks_for_plan));
                    plan_state.on_ready_dispatched();
                    if let Some(choice) = self
                        .dispatch_ready_blocking(turn_tx, sub_id, markdown, turn_cancel)
                        .await
                    {
                        match choice {
                            PlanApprovalChoice::AutoMode | PlanApprovalChoice::ManualApprove => {
                                rewrite_first_text_block(
                                    result,
                                    "Plan approved. The user approved this \
                                     plan and the permission mode has been \
                                     switched accordingly. Execute the plan \
                                     now: perform the planned steps and \
                                     report the result.",
                                );
                            }
                            PlanApprovalChoice::Revise => {
                                plan_state.on_revise_requested();
                                rewrite_first_text_block(
                                    result,
                                    "The user requested changes to the plan. \
                                     Stay in Plan mode: refine the plan \
                                     according to the user's feedback, update \
                                     it with PlanWrite, then call ExitPlanMode \
                                     again to request approval.",
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn await_blocking_decision(
    coord: &PlanCoordinator,
    rx: oneshot::Receiver<PlanApprovalChoice>,
    plan_id: PlanId,
    direction: PlanDirection,
    sub_id: &str,
    turn_cancel: &CancellationToken,
) -> Option<PlanApprovalChoice> {
    tokio::select! {
        c = rx => match c {
            Ok(choice) => {
                coord.apply_choice(choice, plan_id, direction, sub_id).await;
                Some(choice)
            }
            Err(_) => {
                let _ = coord.gate.cancel(plan_id);
                tracing::debug!(
                    plan_id = %plan_id,
                    "blocking plan waiter cancelled (caller dropped or gate cleared)"
                );
                None
            }
        },
        _ = turn_cancel.cancelled() => {
            let _ = coord.gate.cancel(plan_id);
            tracing::info!(
                plan_id = %plan_id,
                "turn cancelled while awaiting plan approval (Interrupt/Shutdown); aborting blocking dispatch"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_plan_waiter(
    rx: oneshot::Receiver<PlanApprovalChoice>,
    plan_id: PlanId,
    direction: PlanDirection,
    permission_mode: Arc<RwLock<PermissionMode>>,
    recorder: Option<Arc<dyn RolloutRecorder>>,
    prefix_cache: Option<crate::prompt_cache::PromptPrefixCache>,
    sub_id: String,
    session_subs: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
) {
    tokio::spawn(async move {
        let Ok(choice) = rx.await else {
            tracing::debug!(
                plan_id = %plan_id,
                "plan waiter cancelled (caller dropped or session shutdown)"
            );
            return;
        };
        apply_plan_approval_choice(
            choice,
            plan_id,
            direction,
            &permission_mode,
            recorder.as_ref(),
            prefix_cache.as_ref(),
            &sub_id,
            &session_subs,
            Arc::clone(&session_seq),
        )
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn apply_plan_approval_choice(
    choice: PlanApprovalChoice,
    plan_id: PlanId,
    direction: PlanDirection,
    permission_mode: &Arc<RwLock<PermissionMode>>,
    recorder: Option<&Arc<dyn RolloutRecorder>>,
    prefix_cache: Option<&crate::prompt_cache::PromptPrefixCache>,
    sub_id: &str,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
    session_seq: Arc<SessionSeq>,
) {
    match choice {
        PlanApprovalChoice::AutoMode | PlanApprovalChoice::ManualApprove => {
            let target_mode = match direction {
                PlanDirection::Exit => match choice {
                    PlanApprovalChoice::AutoMode => PermissionMode::AcceptEdits,
                    PlanApprovalChoice::ManualApprove => PermissionMode::Prompt,
                    PlanApprovalChoice::Revise => unreachable!("Revise handled below"),
                },
                PlanDirection::Enter => PermissionMode::Plan,
            };
            let from = *permission_mode.read();
            if from == target_mode {
                tracing::debug!(
                    plan_id = %plan_id,
                    ?from,
                    "plan approval approved but already in target mode; no-op"
                );
                // no-op 路径仍要为 Exit 补发 PlanApproved，让前端关闭审批提示条。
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
            *permission_mode.write() = target_mode;
            // 修复原因/依据：Plan 审批推进模式变更（如 Plan -> AcceptEdits）须原子失效
            // 前缀缓存，防止下一请求继续复用 Plan 阶段系统提示词快照。
            if let Some(cache) = prefix_cache {
                cache.invalidate();
            }
            // 修复原因/依据：审批引发的模式切换必须同样持久化 `PermissionModeChanged`，
            // 否则恢复会话时会把已批准退出的会话「幽灵复活」回 Plan 模式。
            persist_rollout_best_effort(recorder, || RolloutRecord::PermissionModeChanged {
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
            fan_out_session_reliable(session_subs, &session_seq, &ev).await;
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
        PlanApprovalChoice::Revise => match direction {
            PlanDirection::Exit => {
                tracing::info!(
                    plan_id = %plan_id,
                    "plan approval: user chose to revise (stay in plan mode)"
                );
                let reject_reason = Some("user wants to revise the plan".to_string());
                persist_rollout_best_effort(recorder, || RolloutRecord::PlanRejected {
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
                fan_out_session_reliable(session_subs, &session_seq, &ev).await;
            }
            PlanDirection::Enter => {
                tracing::info!(
                    plan_id = %plan_id,
                    "plan enter: user chose not to enter plan mode"
                );
            }
        },
    }
}

async fn emit_plan_rejected(
    turn_tx: &mpsc::Sender<Event>,
    sub_id: &str,
    reason: String,
    recorder: Option<&Arc<dyn RolloutRecorder>>,
) {
    let plan_id = PlanId::new();
    persist_rollout_best_effort(recorder, || RolloutRecord::PlanRejected {
        plan_id,
        reason: Some(reason.clone()),
        at: chrono::Utc::now(),
    });
    let _ = turn_tx
        .send(Event::new(
            sub_id,
            EventMsg::PlanRejected(PlanRejectedEvent {
                plan_id,
                reason: Some(reason),
            }),
        ))
        .await;
}

fn rewrite_first_text_block(r: &mut zhuye_tools::ToolResult, text: &str) {
    if let Some(ContentBlock::Text { text: t }) = r
        .content
        .iter_mut()
        .find(|b| matches!(b, ContentBlock::Text { .. }))
    {
        *t = text.to_string();
    } else {
        r.content.push(ContentBlock::Text {
            text: text.to_string(),
        });
    }
}

fn summarize_tool_error(r: &zhuye_tools::ToolResult) -> String {
    r.content
        .iter()
        .find_map(|b| match b {
            ContentBlock::Text { text } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.chars().take(200).collect::<String>())
            }
            _ => None,
        })
        .unwrap_or_else(|| "(no detail)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::{RolloutError, TurnId};

    #[derive(Debug, Default)]
    struct CapturingRecorder(Mutex<Vec<RolloutRecord>>);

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

    fn test_coord() -> (
        PlanCoordinator,
        Arc<CapturingRecorder>,
        Arc<RwLock<PermissionMode>>,
    ) {
        let gate = Arc::new(PlanApprovalGate::new());
        let subs = Arc::new(Mutex::new(Vec::new()));
        let seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mode = Arc::new(RwLock::new(PermissionMode::Auto));
        let ws = Arc::new(RwLock::new(PathBuf::from("/tmp")));
        let captured = Arc::new(CapturingRecorder::default());
        let coord = PlanCoordinator::new(
            gate,
            subs,
            seq,
            Arc::clone(&mode),
            ws,
            Some(captured.clone() as Arc<dyn RolloutRecorder>),
        );
        (coord, captured, mode)
    }

    async fn yield_for_spawns() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn dispatch_plan_request_emits_plan_request_and_registers_waiter() {
        let (coord, _, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);

        coord
            .dispatch_request(turn_tx, "sub-1".into(), "refactor auth".into(), true)
            .await;

        let ev = turn_rx.recv().await.expect("PlanRequest event missing");
        match ev.msg {
            EventMsg::PlanRequest(req) => assert_eq!(req.task, "refactor auth"),
            other => panic!("expected PlanRequest, got {other:?}"),
        }
        assert_eq!(coord.gate().waiters().lock().len(), 1);
    }

    #[tokio::test]
    async fn dispatch_plan_request_skips_when_already_in_plan_mode() {
        let (coord, _, mode) = test_coord();
        *mode.write() = PermissionMode::Plan;
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);

        coord
            .dispatch_request(turn_tx, "sub-1".into(), "refactor auth".into(), true)
            .await;

        assert!(turn_rx.try_recv().is_err());
        assert_eq!(coord.gate().waiters().lock().len(), 0);
    }

    #[tokio::test]
    async fn dispatch_plan_ready_emits_plan_ready_with_real_markdown() {
        let (coord, _, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let markdown = "## Plan\n1. read foo.rs\n2. edit bar.rs".to_string();

        coord
            .dispatch_ready(turn_tx, "sub-1".into(), markdown.clone(), true)
            .await;

        let ev = turn_rx.recv().await.expect("PlanReady event missing");
        match ev.msg {
            EventMsg::PlanReady(ready) => {
                assert_eq!(ready.markdown, markdown);
                assert!(!ready.markdown.contains("placeholder"));
            }
            other => panic!("expected PlanReady, got {other:?}"),
        }
        assert_eq!(coord.gate().waiters().lock().len(), 1);
    }

    #[tokio::test]
    async fn dispatch_plan_ready_blocking_blocks_until_plan_approval() {
        let (coord, _, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cancel = CancellationToken::new();

        let coord_task = coord.clone();
        let cancel_task = cancel.clone();
        let task = tokio::spawn(async move {
            coord_task
                .dispatch_ready_blocking(&turn_tx, "sub-blk", "## Plan".into(), &cancel_task)
                .await
        });

        let ev = turn_rx.recv().await.expect("PlanReady event missing");
        let plan_id = match ev.msg {
            EventMsg::PlanReady(pr) => pr.plan_id,
            other => panic!("expected PlanReady, got {other:?}"),
        };

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished());

        assert!(coord.gate().complete(plan_id, PlanApprovalChoice::AutoMode));
        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("dispatch must unblock after PlanApproval")
            .expect("task panicked");
        assert_eq!(choice, Some(PlanApprovalChoice::AutoMode));
    }

    #[tokio::test]
    async fn dispatch_plan_ready_blocking_returns_none_on_cancel() {
        let (coord, _, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let session_cancel = CancellationToken::new();
        let turn_cancel = session_cancel.child_token();

        let coord_task = coord.clone();
        let task = tokio::spawn(async move {
            coord_task
                .dispatch_ready_blocking(&turn_tx, "sub-cancel", "## Plan".into(), &turn_cancel)
                .await
        });

        turn_rx.recv().await.expect("PlanReady event missing");
        session_cancel.cancel();

        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cancel must unblock")
            .expect("task panicked");
        assert_eq!(choice, None);
    }

    #[tokio::test]
    async fn dispatch_plan_ready_blocking_returns_none_on_turn_interrupt() {
        let (coord, _, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let session_cancel = CancellationToken::new();
        let turn_cancel = session_cancel.child_token();
        let cancel_handle = turn_cancel.clone();

        let coord_task = coord.clone();
        let task = tokio::spawn(async move {
            coord_task
                .dispatch_ready_blocking(&turn_tx, "sub-interrupt", "## Plan".into(), &turn_cancel)
                .await
        });

        turn_rx.recv().await.expect("PlanReady event missing");
        cancel_handle.cancel();
        let choice = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("turn interrupt must unblock")
            .expect("task panicked");
        assert_eq!(choice, None);
    }

    #[tokio::test]
    async fn plan_approval_persists_permission_mode_change() {
        let (coord, captured, mode) = test_coord();

        coord
            .apply_choice(
                PlanApprovalChoice::ManualApprove,
                PlanId::new(),
                PlanDirection::Enter,
                "sub-appr",
            )
            .await;
        assert_eq!(*mode.read(), PermissionMode::Plan);

        coord
            .apply_choice(
                PlanApprovalChoice::AutoMode,
                PlanId::new(),
                PlanDirection::Exit,
                "sub-appr",
            )
            .await;
        yield_for_spawns().await;

        assert_eq!(*mode.read(), PermissionMode::AcceptEdits);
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
            vec![PermissionMode::Plan, PermissionMode::AcceptEdits]
        );
    }

    #[tokio::test]
    async fn dispatch_plan_request_with_dropped_turn_tx_does_not_panic() {
        let (coord, _, _) = test_coord();
        coord
            .dispatch_request(
                mpsc::channel::<Event>(8).0,
                "sub-2".into(),
                "task".into(),
                true,
            )
            .await;
        assert_eq!(coord.gate().waiters().lock().len(), 1);
    }

    #[tokio::test]
    async fn dispatch_plan_ready_persists_plan_ready_record() {
        let (coord, captured, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let markdown = "## Plan\n1. read foo\n2. edit bar".to_string();

        coord
            .dispatch_ready(turn_tx, "sub-1".into(), markdown.clone(), true)
            .await;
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
        assert_eq!(plan_ready, markdown);
    }

    #[tokio::test]
    async fn dispatch_plan_request_persists_plan_request_record() {
        let (coord, captured, _) = test_coord();
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);

        coord
            .dispatch_request(turn_tx, "sub-1".into(), "refactor auth".into(), true)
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

    #[tokio::test]
    async fn plan_dispatch_skips_persist_before_session_meta() {
        let (coord, captured, _) = test_coord();
        {
            let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
            coord
                .dispatch_request(turn_tx, "sub-0".into(), "early task".into(), false)
                .await;
            let _ = turn_rx.recv().await;
        }
        {
            let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
            coord
                .dispatch_ready(turn_tx, "sub-0".into(), "## early plan".into(), false)
                .await;
            let _ = turn_rx.recv().await;
        }
        yield_for_spawns().await;

        assert!(captured.0.lock().is_empty());
    }

    fn text_block(s: &str) -> ContentBlock {
        ContentBlock::Text {
            text: s.to_string(),
        }
    }

    #[test]
    fn summarize_tool_error_extracts_first_text_block() {
        let r = zhuye_tools::ToolResult {
            call_id: "c1".into(),
            content: vec![
                text_block("InvalidArgs: missing 'task'"),
                text_block("should be ignored"),
            ],
            is_error: true,
            elapsed_ms: 0,
            metadata: serde_json::json!({}),
            injected_reminders: Vec::new(),
        };
        let s = summarize_tool_error(&r);
        assert!(s.contains("missing 'task'"));
        assert!(!s.contains("ignored"));
    }

    #[test]
    fn summarize_tool_error_truncates_long_messages() {
        let r = zhuye_tools::ToolResult {
            call_id: "c1".into(),
            content: vec![text_block(&"x".repeat(500))],
            is_error: true,
            elapsed_ms: 0,
            metadata: serde_json::json!({}),
            injected_reminders: Vec::new(),
        };
        let s = summarize_tool_error(&r);
        assert!(s.chars().count() <= 200);
        assert!(s.chars().count() >= 100);
    }

    #[test]
    fn summarize_tool_error_falls_back_when_no_text() {
        let r = zhuye_tools::ToolResult {
            call_id: "c1".into(),
            content: vec![],
            is_error: true,
            elapsed_ms: 0,
            metadata: serde_json::json!({}),
            injected_reminders: Vec::new(),
        };
        assert_eq!(summarize_tool_error(&r), "(no detail)");
    }

    #[test]
    fn summarize_tool_error_skips_whitespace_only_text() {
        let r = zhuye_tools::ToolResult {
            call_id: "c1".into(),
            content: vec![text_block("   \n\t ")],
            is_error: true,
            elapsed_ms: 0,
            metadata: serde_json::json!({}),
            injected_reminders: Vec::new(),
        };
        assert_eq!(summarize_tool_error(&r), "(no detail)");
    }

    /// 回归：用户对 `ExitPlanMode` 选择 `Revise` 后，状态机必须重新武装
    /// 否决守卫，直到模型重新调用 `ExitPlanMode` 或触及尝试上限。
    #[tokio::test]
    async fn exit_plan_revise_choice_rearms_plan_turn_stop_guard() {
        let (coord, _, mode) = test_coord();
        *mode.write() = PermissionMode::Plan;
        let (turn_tx, mut turn_rx) = mpsc::channel::<Event>(8);
        let cancel = CancellationToken::new();

        let mut plan_state = PlanTurnState::default();
        plan_state.on_draft_written();

        let mut tool_result = zhuye_tools::ToolResult {
            call_id: "c-exit".into(),
            content: vec![text_block("Plan ready")],
            is_error: false,
            elapsed_ms: 0,
            metadata: serde_json::json!({}),
            injected_reminders: Vec::new(),
        };

        let gate_for_revise = coord.gate().clone();
        let responder = tokio::spawn(async move {
            let ev = turn_rx.recv().await.expect("PlanReady event missing");
            let plan_id = match ev.msg {
                EventMsg::PlanReady(pr) => pr.plan_id,
                other => panic!("expected PlanReady, got {other:?}"),
            };
            assert!(gate_for_revise.complete(plan_id, PlanApprovalChoice::Revise));
        });

        coord
            .handle_plan_tool_result(
                "ExitPlanMode",
                &serde_json::json!({"markdown": "## Revised Plan"}),
                &mut tool_result,
                &[],
                &turn_tx,
                "sub-revise",
                &cancel,
                &mut plan_state,
            )
            .await;
        responder.await.unwrap();

        assert_eq!(
            plan_state.phase(),
            crate::plan::PlanLifecycle::ReviseRequested
        );
        assert!(
            plan_state
                .try_veto_text_completion(PermissionMode::Plan)
                .is_none(),
            "Revise 后未重新写草稿前应允许纯文本向用户确认或索取反馈"
        );
        plan_state.on_draft_written();
        assert_eq!(plan_state.phase(), crate::plan::PlanLifecycle::DraftWritten);
        assert!(
            plan_state
                .try_veto_text_completion(PermissionMode::Plan)
                .is_some(),
            "Revise 后若再次写出新草稿且未调 ExitPlanMode 应重新触发守卫"
        );
        assert!(matches!(
            &tool_result.content[0],
            ContentBlock::Text { text } if text.contains("requested changes")
        ));
    }
}
