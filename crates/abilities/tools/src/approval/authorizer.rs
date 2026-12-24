//! 工具执行前统一授权模块（[`ToolAuthorizer`]）与后置钩子提醒收集器。
//!
//! 将原本分散在 `PreToolUse`、`ToolExecutionQueue`、`ApprovalGate` 与
//! 写类工具体 `sandbox::resolve_writable_path_with_approval` 中的四段重入校验
//! 收口为单一执行前决策边界：
//!
//! 1. 派发 `PreToolUse` 钩子并展开 `ResolvedDecision`；
//! 2. 执行无损参数修复与默认值填充，保证规则与路径校验面向最终生效参数；
//! 3. 一次性展开规范化路径/资源别名（logical / physical / workspace alias）并评估权限规则；
//! 4. 执行工具声明的动作/模式权限检查；
//! 5. 对文件写工具在执行前完成工作区写根/受保护元数据/子代理硬边界校验与单次强制询问，
//!    批准后在 [`ToolContext`] 中签发 [`PreauthorizedWrite`]，消除工具体内二次重入弹窗；
//! 6. 统一走 [`ApprovalGate`] 裁决并记录会话记忆。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zhuye_hooks::{HookContext, HookEngine, HookEvent};
use zhuye_permissions::PermissionResolver;
use zhuye_protocol::{ContentBlock, PermissionMode, ReviewDecision, RiskLevel, ToolError};

use crate::approval::ApprovalGate;
use crate::queue::{ToolCallRequest, ToolResult, permission_resources, tool_error_output};
use crate::sandbox::{WritablePathDecision, classify_writable_path_with_git};
use crate::tool::{PreauthorizedWrite, Tool, ToolContext};

/// 授权阶段产生的中间产物：放行并携带已规范化上下文，或立即阻断返回 [`ToolResult`]。
pub(crate) enum AuthorizationOutcome {
    Proceed {
        ctx: Box<ToolContext>,
        effective_args: serde_json::Value,
        pre_injected_reminders: Vec<String>,
    },
    Blocked(Box<ToolResult>),
}

/// 单一执行前工具授权器。
pub(crate) struct ToolAuthorizer<'a> {
    pub hook_engine: &'a HookEngine,
    pub permission_resolver: Option<&'a Arc<dyn PermissionResolver>>,
}

struct GateEvaluation {
    policy_decision: Option<zhuye_permissions::RuleMatch>,
    resource_refs: Vec<String>,
    effective_perm: PermissionMode,
    outside_write: Option<(String, PathBuf)>,
    risk: RiskLevel,
}

fn block_result(
    call_id: &str,
    msg: impl Into<String>,
    metadata: serde_json::Value,
) -> AuthorizationOutcome {
    AuthorizationOutcome::Blocked(Box::new(ToolResult {
        call_id: call_id.to_string(),
        content: vec![ContentBlock::text(msg)],
        is_error: true,
        elapsed_ms: 0,
        metadata,
        injected_reminders: Vec::new(),
    }))
}

fn block_from_error(call_id: &str, err: &ToolError) -> AuthorizationOutcome {
    let output = tool_error_output(err, 0);
    AuthorizationOutcome::Blocked(Box::new(ToolResult {
        call_id: call_id.to_string(),
        content: output.content,
        is_error: true,
        elapsed_ms: 0,
        metadata: output.metadata,
        injected_reminders: Vec::new(),
    }))
}

fn record_edited_audit(
    audit_log: Option<&Arc<zhuye_audit::AuditLog>>,
    tool_name: &str,
    outcome: zhuye_audit::AuditOutcome,
    risk: RiskLevel,
    original_args: &serde_json::Value,
    edited_args: &serde_json::Value,
    note: &str,
) {
    let Some(audit) = audit_log else {
        return;
    };
    let _ = audit.record(zhuye_audit::AuditEntry {
        kind: zhuye_audit::AuditKind::Approval,
        subject: tool_name.to_string(),
        outcome,
        detail: serde_json::json!({
            "decision": "approve_edited",
            "edited_by_user": true,
            "risk": format!("{risk:?}").to_lowercase(),
            "note": note,
            "original_args": original_args,
            "edited_args": edited_args,
        }),
    });
}

impl<'a> ToolAuthorizer<'a> {
    async fn evaluate_gates(
        &self,
        call_name: &str,
        call_id: &str,
        tool: &dyn Tool,
        ctx: &mut ToolContext,
        effective_args: &mut serde_json::Value,
        has_gate: bool,
    ) -> Result<GateEvaluation, AuthorizationOutcome> {
        // 2. 参数无损修复（在 hook 改写或用户修订之后、权限与路径判定之前）。
        {
            let schema = tool.parameters_schema();
            let repaired = crate::guards::arg_repair::repair_args(effective_args, &schema);
            let with_defaults = crate::guards::arg_repair::apply_defaults(&repaired.args, &schema);
            let mut notes = repaired.notes;
            notes.extend(with_defaults.notes);
            if !notes.is_empty() {
                *effective_args = with_defaults.args;
                tracing::debug!(
                    tool = %call_name,
                    notes = ?notes,
                    "arg_repair: 参数已无损修正"
                );
                let repair_json = serde_json::json!(
                    notes
                        .iter()
                        .map(|n| serde_json::json!({"path": n.path, "change": n.change}))
                        .collect::<Vec<_>>()
                );
                match ctx.metadata.as_object_mut() {
                    Some(obj) => {
                        obj.insert("arg_repair".into(), repair_json);
                    }
                    None => {
                        ctx.metadata = serde_json::json!({ "arg_repair": repair_json });
                    }
                }
            }
        }

        // 3. 规范化资源目标并一次性评估权限规则。
        let workspace = ctx.workspace_path();
        let resource_refs =
            permission_resources(tool.permission_target(effective_args), &workspace);
        let ref_strs: Vec<&str> = resource_refs.iter().map(String::as_str).collect();
        let full_decision = if let Some(resolver) = self.permission_resolver {
            Some(
                resolver
                    .resolve_with_decision(
                        call_name,
                        tool.permission_command(effective_args),
                        &ref_strs,
                    )
                    .await,
            )
        } else {
            None
        };
        let policy_decision = full_decision.as_ref().map(|d| d.action);
        if policy_decision == Some(zhuye_permissions::RuleMatch::Deny)
            || (policy_decision == Some(zhuye_permissions::RuleMatch::Ask) && !has_gate)
        {
            let reason_code = full_decision
                .as_ref()
                .map_or_else(|| "rule".to_string(), |d| d.reason.code());
            // 保留 `"denied by rule for <tool>"` 前缀以兼容既有用例断言，同时附加稳定策略原因码便于观测。
            let msg = if reason_code == "rule" || reason_code == "no_match" {
                format!("denied by rule for {call_name}")
            } else {
                format!("denied by rule for {call_name} (policy: {reason_code})")
            };
            return Err(block_result(
                call_id,
                msg,
                serde_json::json!({"approval": "denied", "policy": reason_code}),
            ));
        }

        // 4. 工具与当前会话模式声明的权限检查。
        let effective_perm = tool.action_permission_in_mode(ctx.permission_mode, effective_args);
        if matches!(effective_perm, PermissionMode::Deny) {
            return Err(block_result(
                call_id,
                format!("denied by tool permission for {call_name}"),
                serde_json::json!({"approval": "denied", "policy": "tool_deny"}),
            ));
        }

        // 5. 文件写类工具的执行前路径边界预裁决。
        ctx.preauthorized_write = None;
        let mut outside_write: Option<(String, PathBuf)> = None;
        if let Some(raw_path) = writable_target_for_preauth(call_name, effective_args, &workspace) {
            match classify_writable_path_with_git(
                &workspace,
                &ctx.os_sandbox_writable,
                Path::new(raw_path),
                ctx.allow_git_write.unwrap_or(false),
            ) {
                Ok(WritablePathDecision::Allow(resolved_path)) => {
                    ctx.preauthorized_write = Some(PreauthorizedWrite {
                        raw_path: raw_path.to_string(),
                        resolved_path,
                    });
                }
                Ok(WritablePathDecision::AskApproval(resolved_path)) => {
                    if ctx.subagent_scope || !has_gate {
                        let err = ToolError::PathEscape {
                            path: PathBuf::from(raw_path),
                        };
                        return Err(block_from_error(call_id, &err));
                    }
                    outside_write = Some((raw_path.to_string(), resolved_path));
                }
                Err(err) => {
                    return Err(block_from_error(call_id, &err));
                }
            }
        }

        let risk = tool.risk_level(effective_args);
        Ok(GateEvaluation {
            policy_decision,
            resource_refs,
            effective_perm,
            outside_write,
            risk,
        })
    }

    /// 执行工具调用前的全部安全、规则、沙箱写边界与交互审批裁决。
    pub(crate) async fn authorize(
        &self,
        call: &ToolCallRequest,
        tool: &dyn Tool,
        mut ctx: ToolContext,
        gate: Option<&Arc<ApprovalGate>>,
    ) -> AuthorizationOutcome {
        // 1. PreToolUse 钩子。
        let hook_ctx = HookContext {
            session_id: ctx.session_id,
            turn_id: ctx.turn_id,
            workspace: ctx.workspace_path(),
            permission_mode: ctx.permission_mode,
            approval_policy: gate.and_then(|g| g.turn_policy()),
        };
        let pre_decision = self
            .hook_engine
            .dispatch(&HookEvent::PreToolUse {
                tool: call.name.clone(),
                args: call.args.clone(),
                ctx: hook_ctx,
            })
            .await;

        let mut effective_args = call.args.clone();
        let mut hook_ask_reason: Option<String> = None;
        let resolved = pre_decision.resolve();
        if let Some(mode) = resolved.permission_override {
            ctx.permission_mode = mode;
        }
        if let Some(new_args) = resolved.modified_args {
            effective_args = new_args;
        }

        let mut pre_injected_reminders = Vec::new();
        if !resolved.injected.is_empty() {
            let combined = resolved
                .injected
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            pre_injected_reminders.push(combined.clone());
            let prev = std::mem::replace(
                &mut ctx.metadata,
                serde_json::Value::Object(Default::default()),
            );
            let mut obj = prev.as_object().cloned().unwrap_or_default();
            obj.insert(
                "system_reminder".into(),
                serde_json::Value::String(combined),
            );
            ctx.metadata = serde_json::Value::Object(obj);
        }
        if let Some(reason) = resolved.ask_reason {
            hook_ask_reason = Some(reason);
        }
        forward_emitted_hook_events(ctx.event_forwarder.as_deref(), resolved.emitted_events);
        if let Some(reason) = resolved.deny_reason {
            return block_result(
                &call.id,
                format!("Denied by hook: {reason}"),
                serde_json::json!({"hook": "deny"}),
            );
        }

        let eval = match self
            .evaluate_gates(
                &call.name,
                &call.id,
                tool,
                &mut ctx,
                &mut effective_args,
                gate.is_some(),
            )
            .await
        {
            Ok(ev) => ev,
            Err(blocked) => return blocked,
        };
        let mut outside_write = eval.outside_write;
        let ref_strs: Vec<&str> = eval.resource_refs.iter().map(String::as_str).collect();

        // 6. 单次审批门仲裁（合并普通工具审批、越界写强制询问与用户修订参数重验）。
        if let Some(gate_ref) = gate {
            if gate_ref.is_deny_all() {
                return block_result(
                    &call.id,
                    format!(
                        "denied by policy for {} (approval_policy = deny)",
                        call.name
                    ),
                    serde_json::json!({"approval": "denied", "policy": "deny_all"}),
                );
            }
            let mode_forces_gate = matches!(
                ctx.permission_mode,
                PermissionMode::Prompt | PermissionMode::Deny
            );
            let tool_requires_prompt =
                matches!(eval.effective_perm, PermissionMode::Prompt) || mode_forces_gate;
            let high_risk_must_approve = eval.risk == RiskLevel::High;
            let forced_outside = outside_write.is_some();

            if forced_outside
                || tool_requires_prompt
                || hook_ask_reason.is_some()
                || high_risk_must_approve
                || eval.policy_decision == Some(zhuye_permissions::RuleMatch::Ask)
            {
                if let Some(reason) = gate_ref.session_deny_reason(&call.name) {
                    return AuthorizationOutcome::Blocked(Box::new(ToolResult {
                        call_id: call.id.clone(),
                        content: vec![ContentBlock::text(format!(
                            "Approval denied (remembered for this session): {reason}"
                        ))],
                        is_error: true,
                        elapsed_ms: 0,
                        metadata: serde_json::json!({
                            "approval": "denied_for_session",
                            "tool": call.name,
                        }),
                        injected_reminders: Vec::new(),
                    }));
                }
                let came_from_hook_only = hook_ask_reason.is_some() && !forced_outside;
                let decision = if let Some(reason) = hook_ask_reason {
                    let hook_dec = gate_ref
                        .ask_hook("pre_tool_use", reason, eval.risk, &ctx.cancel)
                        .await;
                    if forced_outside
                        && matches!(
                            hook_dec,
                            ReviewDecision::Approve | ReviewDecision::ApproveForSession
                        )
                    {
                        gate_ref
                            .ask_tool_with_resources_and_policy(
                                &call.name,
                                &effective_args,
                                eval.risk,
                                &ctx.cancel,
                                Some(&ref_strs),
                                eval.policy_decision,
                                true,
                            )
                            .await
                    } else {
                        hook_dec
                    }
                } else {
                    gate_ref
                        .ask_tool_with_resources_and_policy(
                            &call.name,
                            &effective_args,
                            eval.risk,
                            &ctx.cancel,
                            Some(&ref_strs),
                            eval.policy_decision,
                            forced_outside,
                        )
                        .await
                };
                match decision {
                    ReviewDecision::Approve => {}
                    ReviewDecision::ApproveForSession => {
                        // 修复原因/依据：hook_ask 弹窗或越界写强制询问不应把该工具永久加入普通 session_allow。
                        if !came_from_hook_only && !forced_outside && eval.risk != RiskLevel::High {
                            gate_ref.allow_for_session(&call.name);
                        }
                    }
                    ReviewDecision::ApproveEdited { edited_args } => {
                        if effective_args.is_object() && !edited_args.is_object() {
                            record_edited_audit(
                                ctx.audit_log.as_ref(),
                                &call.name,
                                zhuye_audit::AuditOutcome::Denied,
                                eval.risk,
                                &call.args,
                                &edited_args,
                                "edited_args must be JSON object",
                            );
                            return block_result(
                                &call.id,
                                format!(
                                    "Edited args rejected for {}: expected JSON object",
                                    call.name
                                ),
                                serde_json::json!({"approval": "edited_invalid", "edited_by_user": true}),
                            );
                        }
                        let prev_outside_resolved = outside_write.as_ref().map(|(_, p)| p.clone());
                        effective_args = edited_args;
                        let re_eval = match self
                            .evaluate_gates(
                                &call.name,
                                &call.id,
                                tool,
                                &mut ctx,
                                &mut effective_args,
                                true,
                            )
                            .await
                        {
                            Ok(ev) => ev,
                            Err(blocked) => {
                                record_edited_audit(
                                    ctx.audit_log.as_ref(),
                                    &call.name,
                                    zhuye_audit::AuditOutcome::Denied,
                                    eval.risk,
                                    &call.args,
                                    &effective_args,
                                    "re-evaluation blocked by permission or path policy",
                                );
                                return blocked;
                            }
                        };
                        // 若修订后的写目标转移到了新的工作区外路径，必须再次确认新路径本身，防止静默切换越界目标。
                        if let Some((ref raw_new, ref res_new)) = re_eval.outside_write
                            && prev_outside_resolved.as_ref() != Some(res_new)
                        {
                            let new_refs: Vec<&str> =
                                re_eval.resource_refs.iter().map(String::as_str).collect();
                            let follow_dec = gate_ref
                                .ask_tool_forced_with_resources(
                                    &call.name,
                                    &effective_args,
                                    re_eval.risk,
                                    &ctx.cancel,
                                    &new_refs,
                                )
                                .await;
                            if !matches!(follow_dec, ReviewDecision::Approve) {
                                record_edited_audit(
                                    ctx.audit_log.as_ref(),
                                    &call.name,
                                    zhuye_audit::AuditOutcome::Denied,
                                    re_eval.risk,
                                    &call.args,
                                    &effective_args,
                                    "edited outside-workspace path not approved",
                                );
                                return block_from_error(
                                    &call.id,
                                    &ToolError::PermissionDenied {
                                        reason: format!(
                                            "用户未批准写入修订后的工作区外路径 {raw_new}"
                                        ),
                                    },
                                );
                            }
                        }
                        outside_write = re_eval.outside_write;
                        match ctx.metadata.as_object_mut() {
                            Some(obj) => {
                                obj.insert("edited_by_user".into(), serde_json::json!(true));
                                obj.insert("original_args".into(), call.args.clone());
                            }
                            None => {
                                ctx.metadata = serde_json::json!({
                                    "edited_by_user": true,
                                    "original_args": call.args,
                                });
                            }
                        }
                        record_edited_audit(
                            ctx.audit_log.as_ref(),
                            &call.name,
                            zhuye_audit::AuditOutcome::Allowed,
                            re_eval.risk,
                            &call.args,
                            &effective_args,
                            "re-evaluated and approved without saving session rule",
                        );
                    }
                    ReviewDecision::Deny { reason } => {
                        if let Some((raw, _)) = outside_write {
                            let err = ToolError::PermissionDenied {
                                reason: format!("用户拒绝写入工作区外路径 {raw}: {reason}"),
                            };
                            return block_from_error(&call.id, &err);
                        }
                        return block_result(
                            &call.id,
                            format!("Approval denied: {reason}"),
                            serde_json::json!({"approval": "denied"}),
                        );
                    }
                    ReviewDecision::RejectForSession { reason } => {
                        if let Some((raw, _)) = outside_write {
                            let err = ToolError::PermissionDenied {
                                reason: format!("用户拒绝写入工作区外路径 {raw}: {reason}"),
                            };
                            return block_from_error(&call.id, &err);
                        }
                        gate_ref.deny_for_session(call.name.clone(), reason.clone());
                        return block_result(
                            &call.id,
                            format!("Approval denied (will not ask again this session): {reason}"),
                            serde_json::json!({
                                "approval": "denied_for_session",
                                "tool": call.name,
                            }),
                        );
                    }
                }
            }
            if let Some((raw_path, resolved_path)) = outside_write {
                ctx.preauthorized_write = Some(PreauthorizedWrite {
                    raw_path,
                    resolved_path,
                });
            }
            ctx.preauthorized_by_authorizer = true;
        }

        AuthorizationOutcome::Proceed {
            ctx: Box::new(ctx),
            effective_args,
            pre_injected_reminders,
        }
    }
}

/// 识别内置文件写工具是否具备可预授权的目标路径（缺参或缺失文件时交由工具自身返回 `InvalidArgs`）。
fn writable_target_for_preauth<'a>(
    tool_name: &str,
    args: &'a serde_json::Value,
    workspace: &Path,
) -> Option<&'a str> {
    let raw = args.get("path").and_then(serde_json::Value::as_str)?;
    if raw.trim().is_empty() {
        return None;
    }
    match tool_name {
        "write" => args
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(|_| raw),
        "edit" => {
            if args
                .get("old_string")
                .and_then(serde_json::Value::as_str)
                .is_some()
                && args
                    .get("new_string")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
            {
                Some(raw)
            } else {
                None
            }
        }
        "delete_file" => {
            // 遵守 schema `additionalProperties: false` 与缺失文件返回 `InvalidArgs` 的既有契约：
            // 含额外字段或目标在文件系统不存在时不提前弹出越界审批。
            let only_path = args.as_object().is_some_and(|obj| obj.len() == 1);
            if !only_path {
                return None;
            }
            let p = Path::new(raw);
            let check = if p.is_absolute() {
                p.to_path_buf()
            } else {
                workspace.join(p)
            };
            if check.symlink_metadata().is_ok() {
                Some(raw)
            } else {
                None
            }
        }
        "notebook_edit" => {
            let action = args
                .get("action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if matches!(action, "edit" | "insert" | "delete") {
                Some(raw)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 将钩子通过 `EmitEvent` 产出的载荷转为协议事件转发给宿主。
pub(crate) fn forward_emitted_hook_events(
    forwarder: Option<&crate::tool::ToolEventForwarder>,
    events: Vec<serde_json::Value>,
) {
    let Some(fwd) = forwarder else {
        return;
    };
    for raw in events {
        match serde_json::from_value::<zhuye_protocol::EventMsg>(raw) {
            Ok(msg) => fwd.forward(msg),
            Err(e) => tracing::warn!(error = %e, "忽略格式无效的 Hook EmitEvent 载荷"),
        }
    }
}

/// `PostToolUse` / `PostToolUseFailure` 钩子派发汇总结果。
pub(crate) struct PostHookOutcome {
    pub injected_reminders: Vec<String>,
    pub emitted_events: Vec<serde_json::Value>,
    pub rewritten_output: Option<(String, Option<serde_json::Value>)>,
}

/// 派发 `PostToolUse` / `PostToolUseFailure` 钩子，附带可选 `HookContext`，
/// 提取系统提醒、旁路事件与工具结果改写指令。
pub(crate) async fn dispatch_post_tool_hooks(
    hook_engine: &HookEngine,
    event: &HookEvent,
    context: Option<&zhuye_hooks::HookContext>,
) -> PostHookOutcome {
    let resolved = hook_engine
        .dispatch_with_context(event, context)
        .await
        .resolve();
    let injected_reminders = resolved
        .injected
        .into_iter()
        .map(|m| m.content)
        .filter(|s| !s.trim().is_empty())
        .collect();
    PostHookOutcome {
        injected_reminders,
        emitted_events: resolved.emitted_events,
        rewritten_output: resolved.rewritten_tool_output,
    }
}
