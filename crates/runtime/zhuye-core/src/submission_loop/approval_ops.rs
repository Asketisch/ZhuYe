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

/// 处理 Plan 模式审批回复（`Op::PlanApproval`）。
pub(super) async fn handle_plan_approval(
    shared: &SessionShared,
    plan_id_str: String,
    choice: zhuye_protocol::PlanApprovalChoice,
) {
    // v1.x Plan mode:`Op::PlanApproval` 由 TUI 在 modal 上按 1/2/3 后
    // 发出,把选择投递给对应 `PlanId` 的 waiter。`id` 是 String
    // (序列化稳定),parse 到 `PlanId` 才能查到 waiter。
    match plan_id_str.parse::<zhuye_protocol::PlanId>() {
        Ok(plan_id) => {
            // 修复原因/依据(L85):此前直接调用 free function `complete_plan_approval` 绕过
            // `PlanApprovalGate::complete`,导致 pending_interactions 注册表条目在完成后不移除。
            let mut resolved = shared.plan_approval_gate.complete(plan_id, choice);
            if !resolved && let Some(driver) = shared.cfg.side_channel_driver.as_ref() {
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
pub(super) fn handle_mcp_elicitation_response(
    shared: &SessionShared,
    response: zhuye_protocol::McpElicitationResponse,
) {
    let id = response.id.clone();
    if let Some(tx) = shared
        .cfg
        .approval_context
        .mcp_elicitations
        .lock()
        .remove(&id)
    {
        let _ = tx.send(response);
    } else {
        tracing::debug!(request_id = %id, "mcp elicitation reply arrived but no waiter; dropping");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submission_loop::test_support::new_harness;
    use zhuye_protocol::{PlanApprovalChoice, ReviewDecision};

    #[tokio::test]
    async fn plan_and_tool_approvals_resolve_registered_waiters() {
        let (shared, _, _, _, _) = new_harness(".");

        // 畸形 id 不 panic，直接安全丢弃。
        handle_plan_approval(
            &shared,
            "not-a-uuid".into(),
            PlanApprovalChoice::ManualApprove,
        )
        .await;

        let plan_id = zhuye_protocol::PlanId::new();
        let plan_rx = shared.plan_approval_gate.register(plan_id);
        handle_plan_approval(&shared, plan_id.to_string(), PlanApprovalChoice::AutoMode).await;
        assert_eq!(plan_rx.await.unwrap(), PlanApprovalChoice::AutoMode);

        let (app_tx, app_rx) = tokio::sync::oneshot::channel();
        shared
            .approval_waiters
            .lock()
            .insert("req-1".into(), app_tx);
        handle_tool_or_hook_approval(&shared, "req-1".into(), ReviewDecision::Approve).await;
        assert_eq!(app_rx.await.unwrap(), ReviewDecision::Approve);
    }
}
