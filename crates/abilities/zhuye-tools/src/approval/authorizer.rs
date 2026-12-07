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
    Blocked(ToolResult),
}

/// 单一执行前工具授权器。
pub(crate) struct ToolAuthorizer<'a> {
    pub hook_engine: &'a HookEngine,
    pub permission_resolver: Option<&'a Arc<dyn PermissionResolver>>,
}

impl<'a> ToolAuthorizer<'a> {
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

        // 2. 参数无损修复（在 hook 改写之后、权限与路径判定之前）。
        {
            let schema = tool.parameters_schema();
            let repaired = crate::guards::arg_repair::repair_args(&effective_args, &schema);
            let with_defaults = crate::guards::arg_repair::apply_defaults(&repaired.args, &schema);
            let mut notes = repaired.notes;
            notes.extend(with_defaults.notes);
            if !notes.is_empty() {
                effective_args = with_defaults.args;
                tracing::debug!(
                    tool = %call.name,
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
        if let Some(reason) = resolved.deny_reason {
            return AuthorizationOutcome::Blocked(ToolResult {
                call_id: call.id.clone(),
                content: vec![ContentBlock::text(format!("Denied by hook: {reason}"))],
                is_error: true,
                elapsed_ms: 0,
                metadata: serde_json::json!({"hook": "deny"}),
                injected_reminders: Vec::new(),
            });
        }

        // 3. 规范化资源目标并一次性评估权限规则。
        let workspace = ctx.workspace_path();
        let expanded_resources =
            permission_resources(tool.permission_target(&effective_args), &workspace);
        let resource_refs: Vec<&str> = expanded_resources.iter().map(String::as_str).collect();
        let policy_decision = if let Some(resolver) = self.permission_resolver {
            Some(
                resolver
                    .resolve_with_resources(
                        &call.name,
                        tool.permission_command(&effective_args),
                        &resource_refs,
                    )
                    .await,
            )
        } else {
            None
        };
        if policy_decision == Some(zhuye_permissions::RuleMatch::Deny)
            || (policy_decision == Some(zhuye_permissions::RuleMatch::Ask) && gate.is_none())
        {
            return AuthorizationOutcome::Blocked(ToolResult {
                call_id: call.id.clone(),
                content: vec![ContentBlock::text(format!(
                    "denied by rule for {}",
                    call.name
                ))],
                is_error: true,
                elapsed_ms: 0,
                metadata: serde_json::json!({"approval": "denied"}),
                injected_reminders: Vec::new(),
            });
        }

        // 4. 工具与当前会话模式声明的权限检查。
        let effective_perm = tool.action_permission_in_mode(ctx.permission_mode, &effective_args);
        if matches!(effective_perm, PermissionMode::Deny) {
            return AuthorizationOutcome::Blocked(ToolResult {
                call_id: call.id.clone(),
                content: vec![ContentBlock::text(format!(
                    "denied by tool permission for {}",
                    call.name
                ))],
                is_error: true,
                elapsed_ms: 0,
                metadata: serde_json::json!({"approval": "denied", "policy": "tool_deny"}),
                injected_reminders: Vec::new(),
            });
        }

        // 5. 文件写类工具的执行前路径边界预裁决（避免工具体内重入审批门造成双问与裸路径漏查）。
        let mut outside_write: Option<(String, PathBuf)> = None;
        if let Some(raw_path) = writable_target_for_preauth(&call.name, &effective_args, &workspace)
        {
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
                    if ctx.subagent_scope {
                        let output = tool_error_output(
                            &ToolError::PathEscape {
                                path: PathBuf::from(raw_path),
                            },
                            0,
                        );
                        return AuthorizationOutcome::Blocked(ToolResult {
                            call_id: call.id.clone(),
                            content: output.content,
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: output.metadata,
                            injected_reminders: Vec::new(),
                        });
                    }
                    if gate.is_none() {
                        let output = tool_error_output(
                            &ToolError::PathEscape {
                                path: PathBuf::from(raw_path),
                            },
                            0,
                        );
                        return AuthorizationOutcome::Blocked(ToolResult {
                            call_id: call.id.clone(),
                            content: output.content,
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: output.metadata,
                            injected_reminders: Vec::new(),
                        });
                    }
                    outside_write = Some((raw_path.to_string(), resolved_path));
                }
                Err(err) => {
                    let output = tool_error_output(&err, 0);
                    return AuthorizationOutcome::Blocked(ToolResult {
                        call_id: call.id.clone(),
                        content: output.content,
                        is_error: true,
                        elapsed_ms: 0,
                        metadata: output.metadata,
                        injected_reminders: Vec::new(),
                    });
                }
            }
        }

        // 6. 单次审批门仲裁（合并普通工具审批与越界写强制询问）。
        if let Some(gate_ref) = gate {
            if gate_ref.is_deny_all() {
                return AuthorizationOutcome::Blocked(ToolResult {
                    call_id: call.id.clone(),
                    content: vec![ContentBlock::text(format!(
                        "denied by policy for {} (approval_policy = deny)",
                        call.name
                    ))],
                    is_error: true,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({"approval": "denied", "policy": "deny_all"}),
                    injected_reminders: Vec::new(),
                });
            }
            let mode_forces_gate = matches!(
                ctx.permission_mode,
                PermissionMode::Prompt | PermissionMode::Deny
            );
            let tool_requires_prompt =
                matches!(effective_perm, PermissionMode::Prompt) || mode_forces_gate;
            let risk = tool.risk_level(&effective_args);
            let high_risk_must_approve = risk == RiskLevel::High;
            let forced_outside = outside_write.is_some();

            if forced_outside
                || tool_requires_prompt
                || hook_ask_reason.is_some()
                || high_risk_must_approve
                || policy_decision == Some(zhuye_permissions::RuleMatch::Ask)
            {
                if let Some(reason) = gate_ref.session_deny_reason(&call.name) {
                    return AuthorizationOutcome::Blocked(ToolResult {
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
                    });
                }
                let decision = if let Some(reason) = hook_ask_reason {
                    // 若存在钩子询问，先完成钩子审批；若同时越界且未获强制许可，下文仍落强制确认。
                    let hook_dec = gate_ref
                        .ask_hook("pre_tool_use", reason, risk, &ctx.cancel)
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
                                risk,
                                &ctx.cancel,
                                Some(&resource_refs),
                                policy_decision,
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
                            risk,
                            &ctx.cancel,
                            Some(&resource_refs),
                            policy_decision,
                            forced_outside,
                        )
                        .await
                };
                match decision {
                    ReviewDecision::Approve => {}
                    ReviewDecision::ApproveForSession => {
                        gate_ref.allow_for_session(&call.name);
                    }
                    ReviewDecision::Deny { reason } => {
                        if let Some((raw, _)) = outside_write {
                            let err = ToolError::PermissionDenied {
                                reason: format!("用户拒绝写入工作区外路径 {raw}: {reason}"),
                            };
                            let output = tool_error_output(&err, 0);
                            return AuthorizationOutcome::Blocked(ToolResult {
                                call_id: call.id.clone(),
                                content: output.content,
                                is_error: true,
                                elapsed_ms: 0,
                                metadata: output.metadata,
                                injected_reminders: Vec::new(),
                            });
                        }
                        return AuthorizationOutcome::Blocked(ToolResult {
                            call_id: call.id.clone(),
                            content: vec![ContentBlock::text(format!("Approval denied: {reason}"))],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({"approval": "denied"}),
                            injected_reminders: Vec::new(),
                        });
                    }
                    ReviewDecision::RejectForSession { reason } => {
                        if let Some((raw, _)) = outside_write {
                            // 修复原因/依据：越界写的拒绝不写入工具级 session_deny，避免连带封死工作区内的正常写操作。
                            let err = ToolError::PermissionDenied {
                                reason: format!("用户拒绝写入工作区外路径 {raw}: {reason}"),
                            };
                            let output = tool_error_output(&err, 0);
                            return AuthorizationOutcome::Blocked(ToolResult {
                                call_id: call.id.clone(),
                                content: output.content,
                                is_error: true,
                                elapsed_ms: 0,
                                metadata: output.metadata,
                                injected_reminders: Vec::new(),
                            });
                        }
                        gate_ref.deny_for_session(call.name.clone(), reason.clone());
                        return AuthorizationOutcome::Blocked(ToolResult {
                            call_id: call.id.clone(),
                            content: vec![ContentBlock::text(format!(
                                "Approval denied (will not ask again this session): {reason}"
                            ))],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({
                                "approval": "denied_for_session",
                                "tool": call.name,
                            }),
                            injected_reminders: Vec::new(),
                        });
                    }
                }
            }
            if let Some((raw_path, resolved_path)) = outside_write {
                ctx.preauthorized_write = Some(PreauthorizedWrite {
                    raw_path,
                    resolved_path,
                });
            }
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

/// 派发 `PostToolUse` / `PostToolUseFailure` 钩子并提取 `InjectMessage` 文本。
pub(crate) async fn collect_post_hook_reminders(
    hook_engine: &HookEngine,
    event: &HookEvent,
) -> Vec<String> {
    let resolved = hook_engine.dispatch(event).await.resolve();
    resolved
        .injected
        .into_iter()
        .map(|m| m.content)
        .filter(|s| !s.trim().is_empty())
        .collect()
}
