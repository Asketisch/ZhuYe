//! 审批、问答与 MCP elicitation 响应路由器。

use zhuye_tools::{complete_approval, complete_ask_user_input, complete_ask_user_question};

use super::SessionShared;

/// 处理工具审批与 hook 审批回复（`Op::ToolApproval` / `Op::HookApproval`）。
pub(super) async fn handle_tool_or_hook_approval(
    shared: &SessionShared,
    id: String,
    decision: zhuye_protocol::ReviewDecision,
) {
    // M6:把用户裁决交给等待中的 ApprovalGate。
    // 若 waiter 已被移除(超时 / 取消)则返回 false —— 静默丢弃。
    let mut resolved = complete_approval(&shared.approval_waiters, &id, decision.clone());
    if !resolved && let Some(driver) = shared.cfg.side_channel_driver.as_ref() {
        resolved = driver.resolve_approval(&id, decision).await;
    }
    if !resolved {
        tracing::debug!(
            request_id = %id,
            "approval reply arrived but no waiter; dropping"
        );
    }
}

/// 处理结构化问答回复（`Op::AskUserQuestionResponse`）。
pub(super) async fn handle_ask_user_question_response(
    shared: &SessionShared,
    id: String,
    answers: zhuye_protocol::AskUserAnswer,
) {
    // v1.1.0 P1 #14:TUI 在 question modal 上提交 / 取消时,投递结构化
    // 答案回阻塞的 `ask_user_question` 工具。`request_id` 配对
    // `AskUserQuestionEvent.request_id`;`answers` 由 TUI 从
    // `PendingQuestion.selected` + `custom` 序列化得到,用户按 Esc 时
    // 为空 `AskUserAnswer`。
    let mut resolved = complete_ask_user_question(&shared.question_waiters, &id, answers.clone());
    if !resolved && let Some(driver) = shared.cfg.side_channel_driver.as_ref() {
        resolved = driver.resolve_question(&id, answers).await;
    }
    if !resolved {
        tracing::debug!(
            request_id = %id,
            "ask_user_question reply arrived but no waiter; dropping"
        );
    }
}

/// 处理自由文本问答回复（`Op::AskUserInputResponse`）。
pub(super) async fn handle_ask_user_input_response(
    shared: &SessionShared,
    id: String,
    text: String,
) {
    let mut resolved = complete_ask_user_input(&shared.user_input_waiters, &id, text.clone());
    if !resolved && let Some(driver) = shared.cfg.side_channel_driver.as_ref() {
        resolved = driver.resolve_input(&id, text).await;
    }
    if !resolved {
        tracing::debug!(
            request_id = %id,
            "ask_user reply arrived but no waiter; dropping"
        );
    }
}

/// 处理 MCP Elicitation 回复（`Op::McpElicitationResponse`）。
pub(super) async fn handle_mcp_elicitation_response(
    shared: &SessionShared,
    response: zhuye_protocol::McpElicitationResponse,
) {
    let id = response.id.clone();
    // 修复原因/依据：先取出 mcp_elicitations waiter；若不存在则不得从共享 pending 表移除，
    // 防止碰撞或伪造 ID 误删 ToolApproval / AskUserQuestion / PlanApproval 等无关挂起项。
    let waiter = shared
        .cfg
        .approval_context
        .mcp_elicitations
        .lock()
        .remove(&id);
    if let Some(tx) = waiter {
        let _ = tx.send(response);
        let pending_entry = {
            let mut reg = shared.cfg.approval_context.pending.lock();
            if reg.get(&id).is_some_and(|e| {
                matches!(
                    e.kind,
                    zhuye_protocol::InteractionKind::McpElicitation { .. }
                )
            }) {
                reg.remove(&id)
            } else {
                None
            }
        };
        if let Some(entry) = pending_entry {
            let ev = zhuye_protocol::Event::new(
                zhuye_protocol::EVENT_ID_NONE,
                zhuye_protocol::EventMsg::InteractionResolved(
                    zhuye_protocol::InteractionResolvedEvent {
                        request_id: id,
                        kind: entry.kind,
                        outcome: zhuye_protocol::InteractionOutcome::Answered,
                    },
                ),
            );
            crate::session_io::fan_out_session_reliable(
                &shared.session_subs,
                &shared.session_seq,
                &ev,
            )
            .await;
        }
    } else {
        tracing::debug!(request_id = %id, "mcp elicitation reply arrived but no waiter; dropping");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submission_loop::test_support::new_harness;
    use zhuye_protocol::ReviewDecision;

    #[tokio::test]
    async fn tool_approvals_resolve_registered_waiters() {
        let (shared, _, _, _, _) = new_harness(".");

        let (app_tx, app_rx) = tokio::sync::oneshot::channel();
        shared
            .approval_waiters
            .lock()
            .insert("req-1".into(), app_tx);
        handle_tool_or_hook_approval(&shared, "req-1".into(), ReviewDecision::Approve).await;
        assert_eq!(app_rx.await.unwrap(), ReviewDecision::Approve);
    }

    #[tokio::test]
    async fn mcp_elicitation_without_waiter_preserves_unrelated_pending_entry() {
        let (shared, _, _, _, _) = new_harness(".");
        shared.cfg.approval_context.pending.lock().insert(
            "collide-1".into(),
            zhuye_protocol::PendingInteraction {
                request_id: "collide-1".into(),
                kind: zhuye_protocol::InteractionKind::Tool {
                    tool_name: "bash".into(),
                },
                summary: "bash".into(),
                created_at_ms: 0,
                expires_at_ms: None,
                payload: serde_json::Value::Null,
            },
        );
        handle_mcp_elicitation_response(
            &shared,
            zhuye_protocol::McpElicitationResponse {
                id: "collide-1".into(),
                action: "accept".into(),
                content: Some(serde_json::Value::Null),
            },
        )
        .await;
        assert!(
            shared
                .cfg
                .approval_context
                .pending
                .lock()
                .contains_key("collide-1"),
            "无对应 waiter 的 elicitation 回复不得删除无关挂起审批"
        );
    }
}
