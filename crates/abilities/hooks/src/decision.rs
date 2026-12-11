//! `HookDecision` —— hook 可返回的 5 种决策,加上 `Combined` 包装。
//!
//! 协议层面的含义参见 `docs/specs/tools-and-hooks.md §4.2` / `§4.3`。

use serde::{Deserialize, Serialize};

use zhuye_protocol::PermissionMode;

/// hook 可注入到下一次模型调用的系统级提醒。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemMessage {
    pub content: String,
}

impl SystemMessage {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
        }
    }
}

/// hook 告知核心要执行的操作。同一事件下不同 hook 返回的多个
/// `HookDecision` 由 [`crate::engine::HookEngine::merge`] 合并。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookDecision {
    /// 允许操作继续执行。
    Allow,
    /// 拒绝操作。对 `PreToolUse` 表示工具不会运行;对 `Stop` 表示
    /// 强制让 turn 继续。
    Deny { reason: String },
    /// 替换工具的参数(仅对 `PreToolUse` 有意义)。
    /// 多个 hook 返回 `ModifyArgs` 时,后者覆盖前者。
    ModifyArgs(serde_json::Value),
    /// 注入系统级提醒(追加到下一次模型调用或工具结果)。
    /// 来自不同 hook 的多个 `InjectMessage` 会拼接。
    InjectMessage(SystemMessage),
    /// 切换即将到来的工具调用所使用的有效权限模式
    /// (仅对 `PreToolUse` 有意义)。
    PermissionOverride(PermissionMode),
    /// 推迟给用户决策:`ToolExecutionQueue` 将该调用路由到
    /// `ApprovalGate::ask_hook`,发出 `EventMsg::ApprovalRequest`
    /// (`ApprovalKind::Hook`)。`reason` 作为决策预览显示在模态框中。
    /// M6。
    Ask { reason: String },
    /// 切换本次(或池耗尽降级后)使用的模型 spec 及可选思考强度(仅 BeforeModelCall / OnModelPoolExhausted 消费)。
    SwitchModel {
        model_spec: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<zhuye_protocol::ReasoningEffortMirror>,
        #[serde(default)]
        reason: String,
    },
    /// 将指定 provider 凭据池下的某个凭据置入冷却(主要供 AfterModelCall 配合配额监控或外部限流器使用)。
    CooldownCredential {
        provider: String,
        label: String,
        duration_ms: u64,
        #[serde(default)]
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quota_notice: Option<QuotaExhaustedNotice>,
    },
    /// 由 hook 附带下发一条协议事件（例如 `TurnSettled` 产出的 `EventMsg::WorkspaceChanges` JSON 载荷）。
    EmitEvent(serde_json::Value),
    /// 在 `BeforeModelCall` 中按名隐藏当前步骤可见工具，并可声明在收尾步保留受控工具。
    FilterTools {
        #[serde(default)]
        hide: Vec<String>,
        #[serde(default)]
        preserve_on_wrapup: bool,
    },
    /// 在 `PostToolUse` 中改写或补充工具输出内容与可选扩展 metadata。
    RewriteToolOutput {
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<serde_json::Value>,
    },
    /// 在 `TurnSettled` 收尾后请求入队下一轮续跑输入并可选触发唤醒事件。
    ScheduleNextTurn {
        input: String,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        emit_wake: bool,
    },
    /// 单次 hook 调用返回的多重决策。
    Combined(Vec<HookDecision>),
}

/// 从 `HookDecision::ScheduleNextTurn` 提取的下一轮续跑指令。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduledTurnDirective {
    pub input: String,
    pub reason: String,
    pub emit_wake: bool,
}

/// 配额耗尽事件的附加元数据(供 `AfterModelCall` 触发 `QuotaExhausted` 协议事件)。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuotaExhaustedNotice {
    pub used_tokens: u64,
    pub max_tokens: u64,
    pub window_ends_secs: u64,
}

/// 从 `HookDecision::SwitchModel` 提取的切模指令。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelSwitchDirective {
    pub model_spec: String,
    pub effort: Option<zhuye_protocol::ReasoningEffortMirror>,
    pub reason: String,
}

/// 从 `HookDecision::CooldownCredential` 提取的凭据冷却指令。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CooldownDirective {
    pub provider: String,
    pub label: String,
    pub duration_ms: u64,
    pub reason: String,
    pub quota_notice: Option<QuotaExhaustedNotice>,
}

impl HookDecision {
    /// 将强类型协议事件封装为 [`HookDecision::EmitEvent`] 载荷。
    pub fn emit_event(msg: &zhuye_protocol::EventMsg) -> Self {
        Self::EmitEvent(serde_json::to_value(msg).unwrap_or(serde_json::Value::Null))
    }

    /// 展平一层 `Combined`,返回所有叶子决策。
    pub fn flatten(&self) -> Vec<&HookDecision> {
        match self {
            HookDecision::Combined(inner) => inner.iter().collect(),
            other => vec![other],
        }
    }
}

/// 把(可能 `Combined` 的)合并决策按优先级展开后的有效结果。
///
/// `HookEngine::dispatch` 返回的是 `merge` 之后的决策:单个 hook 返回
/// `Combined([InjectMessage, Deny])` 时,合并产物仍是含 `Deny` 叶子的
/// `Combined`。调用方若直接 `match` 顶层变体,`Combined` 会落进通配
/// 分支 —— `Deny` 被静默丢弃(Stop hook 否决失效 / PreToolUse 否决的工具
/// 照常执行)。本结构让调用方只关心「有效结果」,而无需关心决策的嵌套形态。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ResolvedDecision {
    /// 若任一叶子为 `Deny` 则 `Some`(取第一个原因)。
    pub deny_reason: Option<String>,
    /// 若无 `Deny` 且任一叶子为 `Ask` 则 `Some`。
    pub ask_reason: Option<String>,
    /// 参数替换;多个 `ModifyArgs` 时后者覆盖前者(与 `merge` 语义一致)。
    pub modified_args: Option<serde_json::Value>,
    /// 所有 `InjectMessage` 叶子的内容(按出现序)。
    pub injected: Vec<SystemMessage>,
    /// 若任一叶子为 `PermissionOverride` 则 `Some`。
    pub permission_override: Option<PermissionMode>,
    /// 切模指令;多个 `SwitchModel` 时后者覆盖前者(与 `merge` 语义一致)。
    pub switched_model: Option<ModelSwitchDirective>,
    /// 所有 `CooldownCredential` 叶子的凭据冷却指令(按出现序)。
    pub cooldowns: Vec<CooldownDirective>,
    /// 所有 `EmitEvent` 叶子的序列化协议事件载荷(按出现序)。
    pub emitted_events: Vec<serde_json::Value>,
    /// 所有 `FilterTools` 要求当前调用隐藏的工具名（按出现序去重保留）。
    pub hidden_tools: Vec<String>,
    /// 任一 `FilterTools` 声明在 `force_final_answer` 阶段仍需保留工具架构。
    pub preserve_tools_on_wrapup: bool,
    /// 若任一 `RewriteToolOutput` 生效，保留最后一个覆写输出文本与可选 metadata。
    pub rewritten_tool_output: Option<(String, Option<serde_json::Value>)>,
    /// 所有 `ScheduleNextTurn` 请求入队与唤醒的续跑指令（按出现序）。
    pub scheduled_next_turns: Vec<ScheduledTurnDirective>,
}

impl ResolvedDecision {
    /// 是否有效否决(`Deny` 优先于一切)。
    pub fn denied(&self) -> bool {
        self.deny_reason.is_some()
    }
}

impl HookDecision {
    /// 递归展平 `Combined` 并按优先级归类所有叶子:
    /// `Deny > Ask > ModifyArgs(后者胜) > InjectMessage(全部收集)`。
    ///
    /// 这是 `dispatch` 结果的规范消费入口 —— 无论决策是单变体还是
    /// `Combined`,调用方都应经此取有效结果,避免顶层 `match` 把
    /// `Combined` 当「无操作」丢弃。
    pub fn resolve(&self) -> ResolvedDecision {
        let mut out = ResolvedDecision::default();
        Self::resolve_into(self, &mut out);
        out
    }

    /// 按叶子**出现顺序** DFS 归类(栈式遍历会反转顺序,导致
    /// 「第一个 Deny 生效 / 最后一个 ModifyArgs 生效」的语义错乱)。
    fn resolve_into(d: &HookDecision, out: &mut ResolvedDecision) {
        match d {
            HookDecision::Combined(inner) => {
                for leaf in inner {
                    Self::resolve_into(leaf, out);
                }
            }
            HookDecision::Deny { reason } => {
                if out.deny_reason.is_none() {
                    out.deny_reason = Some(reason.clone());
                }
            }
            HookDecision::Ask { reason } => {
                if out.ask_reason.is_none() {
                    out.ask_reason = Some(reason.clone());
                }
            }
            HookDecision::ModifyArgs(v) => {
                out.modified_args = Some(v.clone());
            }
            HookDecision::InjectMessage(m) => {
                out.injected.push(m.clone());
            }
            HookDecision::PermissionOverride(m) => {
                out.permission_override = Some(*m);
            }
            HookDecision::SwitchModel {
                model_spec,
                effort,
                reason,
            } => {
                out.switched_model = Some(ModelSwitchDirective {
                    model_spec: model_spec.clone(),
                    effort: *effort,
                    reason: reason.clone(),
                });
            }
            HookDecision::CooldownCredential {
                provider,
                label,
                duration_ms,
                reason,
                quota_notice,
            } => {
                out.cooldowns.push(CooldownDirective {
                    provider: provider.clone(),
                    label: label.clone(),
                    duration_ms: *duration_ms,
                    reason: reason.clone(),
                    quota_notice: quota_notice.clone(),
                });
            }
            HookDecision::EmitEvent(ev) => {
                if !ev.is_null() {
                    out.emitted_events.push(ev.clone());
                }
            }
            HookDecision::FilterTools {
                hide,
                preserve_on_wrapup,
            } => {
                for tool_name in hide {
                    if !out
                        .hidden_tools
                        .iter()
                        .any(|existing| existing == tool_name)
                    {
                        out.hidden_tools.push(tool_name.clone());
                    }
                }
                if *preserve_on_wrapup {
                    out.preserve_tools_on_wrapup = true;
                }
            }
            HookDecision::RewriteToolOutput { output, metadata } => {
                out.rewritten_tool_output = Some((output.clone(), metadata.clone()));
            }
            HookDecision::ScheduleNextTurn {
                input,
                reason,
                emit_wake,
            } => {
                out.scheduled_next_turns.push(ScheduledTurnDirective {
                    input: input.clone(),
                    reason: reason.clone(),
                    emit_wake: *emit_wake,
                });
            }
            HookDecision::Allow => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_serde_roundtrip() {
        let d = HookDecision::Allow;
        let j = serde_json::to_string(&d).unwrap();
        assert_eq!(j, "{\"type\":\"allow\"}");
        let back: HookDecision = serde_json::from_str(&j).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn deny_carries_reason() {
        let d = HookDecision::Deny {
            reason: "no".into(),
        };
        let back: HookDecision = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn ask_carries_reason() {
        let d = HookDecision::Ask {
            reason: "this is risky".into(),
        };
        let j = serde_json::to_string(&d).unwrap();
        assert!(j.contains(r#""type":"ask""#), "got: {j}");
        let back: HookDecision = serde_json::from_str(&j).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn combined_flattens() {
        let d = HookDecision::Combined(vec![
            HookDecision::Allow,
            HookDecision::Deny { reason: "x".into() },
        ]);
        let leaves = d.flatten();
        assert_eq!(leaves.len(), 2);
    }

    #[test]
    fn resolve_bare_allow_is_empty() {
        let r = HookDecision::Allow.resolve();
        assert!(!r.denied());
        assert_eq!(r, ResolvedDecision::default());
    }

    #[test]
    fn resolve_bare_deny_carries_reason() {
        let r = HookDecision::Deny {
            reason: "nope".into(),
        }
        .resolve();
        assert!(r.denied());
        assert_eq!(r.deny_reason.as_deref(), Some("nope"));
        assert!(r.ask_reason.is_none());
    }

    #[test]
    fn resolve_combined_inject_and_deny() {
        // 内置 Stop hook 的典型形态:`Combined([InjectMessage, Deny])`。
        // 修复前调用方顶层 `match` 把这种 `Combined` 当「无操作」,
        // `Deny` 被静默丢弃 —— 本用例锁定 `resolve()` 能正确提取。
        let d = HookDecision::Combined(vec![
            HookDecision::InjectMessage(SystemMessage::new("tests failing: 2 failed")),
            HookDecision::Deny {
                reason: "tests failing".into(),
            },
        ]);
        let r = d.resolve();
        assert!(r.denied());
        assert_eq!(r.deny_reason.as_deref(), Some("tests failing"));
        assert_eq!(r.injected.len(), 1);
        assert_eq!(r.injected[0].content, "tests failing: 2 failed");
    }

    #[test]
    fn resolve_nested_combined_recurses() {
        // `merge` 目前不产生嵌套,但 `resolve` 契约上应能处理任意深度。
        let d = HookDecision::Combined(vec![
            HookDecision::Combined(vec![HookDecision::Deny {
                reason: "deep".into(),
            }]),
            HookDecision::InjectMessage(SystemMessage::new("note")),
        ]);
        let r = d.resolve();
        assert!(r.denied());
        assert_eq!(r.deny_reason.as_deref(), Some("deep"));
        assert_eq!(r.injected.len(), 1);
    }

    #[test]
    fn resolve_deny_takes_precedence_over_ask() {
        let d = HookDecision::Combined(vec![
            HookDecision::Ask {
                reason: "risky".into(),
            },
            HookDecision::Deny {
                reason: "blocked".into(),
            },
        ]);
        let r = d.resolve();
        assert!(r.denied());
        assert_eq!(r.deny_reason.as_deref(), Some("blocked"));
        // Ask 信息仍保留(由队列决定在 Deny 之后是否忽略)。
        assert_eq!(r.ask_reason.as_deref(), Some("risky"));
    }

    #[test]
    fn resolve_modify_args_last_wins() {
        let d = HookDecision::Combined(vec![
            HookDecision::ModifyArgs(serde_json::json!({"a": 1})),
            HookDecision::ModifyArgs(serde_json::json!({"a": 2})),
        ]);
        let r = d.resolve();
        assert_eq!(r.modified_args, Some(serde_json::json!({"a": 2})));
    }

    /// `SwitchModel` 后者覆盖前者,`CooldownCredential` 全部按序保留,`Deny` 仍压制二者。
    #[test]
    fn resolve_switch_model_and_cooldown_semantics() {
        let d = HookDecision::Combined(vec![
            HookDecision::SwitchModel {
                model_spec: "openai/gpt-4o-mini".into(),
                effort: Some(zhuye_protocol::ReasoningEffortMirror::Low),
                reason: "first".into(),
            },
            HookDecision::CooldownCredential {
                provider: "openai".into(),
                label: "k1".into(),
                duration_ms: 5_000,
                reason: "quota".into(),
                quota_notice: Some(QuotaExhaustedNotice {
                    used_tokens: 100,
                    max_tokens: 100,
                    window_ends_secs: 60,
                }),
            },
            HookDecision::SwitchModel {
                model_spec: "anthropic/claude-opus-4".into(),
                effort: Some(zhuye_protocol::ReasoningEffortMirror::High),
                reason: "escalate".into(),
            },
            HookDecision::CooldownCredential {
                provider: "anthropic".into(),
                label: "k2".into(),
                duration_ms: 10_000,
                reason: "rate_limit".into(),
                quota_notice: None,
            },
        ]);
        let r = d.resolve();
        assert!(r.deny_reason.is_none());
        let sw = r.switched_model.expect("应保留最后一条 SwitchModel");
        assert_eq!(sw.model_spec, "anthropic/claude-opus-4");
        assert_eq!(sw.effort, Some(zhuye_protocol::ReasoningEffortMirror::High));
        assert_eq!(sw.reason, "escalate");
        assert_eq!(r.cooldowns.len(), 2);
        assert_eq!(r.cooldowns[0].label, "k1");
        assert!(r.cooldowns[0].quota_notice.is_some());
        assert_eq!(r.cooldowns[1].label, "k2");
    }

    #[test]
    fn resolve_filter_tools_rewrite_and_schedule_next_turn() {
        let d = HookDecision::Combined(vec![
            HookDecision::FilterTools {
                hide: vec!["write".into(), "edit".into()],
                preserve_on_wrapup: false,
            },
            HookDecision::FilterTools {
                hide: vec!["edit".into(), "delete_file".into()],
                preserve_on_wrapup: true,
            },
            HookDecision::RewriteToolOutput {
                output: "Plan approved".into(),
                metadata: Some(serde_json::json!({"approved": true})),
            },
            HookDecision::ScheduleNextTurn {
                input: "continue next step".into(),
                reason: "goal_unmet".into(),
                emit_wake: true,
            },
        ]);
        let r = d.resolve();
        assert_eq!(r.hidden_tools, vec!["write", "edit", "delete_file"]);
        assert!(r.preserve_tools_on_wrapup);
        assert_eq!(
            r.rewritten_tool_output,
            Some((
                "Plan approved".into(),
                Some(serde_json::json!({"approved": true}))
            ))
        );
        assert_eq!(r.scheduled_next_turns.len(), 1);
        assert!(r.scheduled_next_turns[0].emit_wake);
        assert_eq!(r.scheduled_next_turns[0].input, "continue next step");
    }
}
