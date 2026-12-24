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

/// 解析外部 hook（shell / WASM）JSON 决策时的来源与行为控制选项。
#[derive(Debug, Clone, Copy)]
pub struct DecisionParseOptions<'a> {
    /// hook 注册名（用于默认拒因和告警日志）。
    pub hook_name: &'a str,
    /// 来源标签（如 `"hook"` 或 `"wasm hook"`，用于默认拒因和日志上下文）。
    pub source_label: &'a str,
    /// `modify_args` 缺少 `args` 对象时是否按 fail-closed 返回 `Deny`；否则记录告警并退回 `Allow`。
    pub strict_modify_args: bool,
    /// `inject` 既无 `content` 又无 `reason` 时的原始回退文本（兼容 shell stdout）。
    pub raw_fallback: Option<&'a str>,
}

/// 将外部 hook 返回的 JSON 对象统一解析为 [`HookDecision`]（覆盖全部 13 个变体）。
///
/// 动作字段按 `action` → `decision` → `type` 顺序读取；缺省按 `allow` 处理（表达"未拒绝"）。
pub fn parse_decision_json_value(
    v: &serde_json::Value,
    opts: DecisionParseOptions<'_>,
) -> HookDecision {
    parse_decision_json_inner(v, opts, 0)
}

/// 递归解析 JSON 决策对象，限制 `combined` 最大嵌套深度防止畸形载荷引发栈溢出。
fn parse_decision_json_inner(
    v: &serde_json::Value,
    opts: DecisionParseOptions<'_>,
    depth: usize,
) -> HookDecision {
    // 修复原因/依据: 外部 shell / WASM hook 可能返回多层嵌套的 `combined` 决策；
    // 此前各自手写扁平 match，既漏掉了多个 HookDecision 变体，也未约束递归深度。
    const MAX_COMBINED_DEPTH: usize = 8;
    if depth > MAX_COMBINED_DEPTH {
        // 修复原因/依据：恶意或损坏的 hook 可能构造超深 `combined` 决策绕过内层 Deny；
        // fail-closed 返回 Deny，避免退回 Allow 放行危险调用。
        tracing::warn!(
            hook = opts.hook_name,
            source = opts.source_label,
            depth,
            "hook returned deeply nested combined decisions; failing closed (deny)"
        );
        return HookDecision::Deny {
            reason: format!(
                "{} '{}' exceeded max combined decision nesting depth ({MAX_COMBINED_DEPTH})",
                opts.source_label, opts.hook_name
            ),
        };
    }
    if !v.is_object() {
        // 修复原因/依据：决策已成功解析为 JSON 但非对象，属于畸形决策载荷，
        // 按 fail-closed 原则返回 Deny（shell 空输出与非 JSON 文本信息性输出仍保持 Allow）。
        tracing::warn!(
            hook = opts.hook_name,
            source = opts.source_label,
            "hook decision JSON value is not an object; failing closed (deny)"
        );
        return HookDecision::Deny {
            reason: format!(
                "{} '{}' returned non-object JSON decision",
                opts.source_label, opts.hook_name
            ),
        };
    }

    // 动作字段优先级: action(wasm) -> decision(shell) -> type(HookDecision serde 标签)。
    // 修复原因/依据：跳过 null 字段以继续回退；若存在非 null 但非字符串的值属于畸形载荷，须 fail-closed 拒绝。
    let action_val = ["action", "decision", "type"]
        .into_iter()
        .find_map(|k| v.get(k).filter(|val| !val.is_null()));
    let action = match action_val {
        None => "allow".to_string(),
        Some(val) => match val.as_str() {
            Some(s) => s.to_ascii_lowercase(),
            None => {
                return HookDecision::Deny {
                    reason: format!(
                        "{} '{}' returned non-string decision action",
                        opts.source_label, opts.hook_name
                    ),
                };
            }
        },
    };
    let reason = v
        .get("reason")
        .and_then(|r| r.as_str())
        .unwrap_or_default()
        .to_string();

    match action.as_str() {
        "allow" | "ok" => HookDecision::Allow,
        "deny" | "block" => HookDecision::Deny {
            reason: if reason.is_empty() {
                format!("denied by {} '{}'", opts.source_label, opts.hook_name)
            } else {
                reason
            },
        },
        "ask" => HookDecision::Ask {
            reason: if reason.is_empty() {
                format!("asked by {} '{}'", opts.source_label, opts.hook_name)
            } else {
                reason
            },
        },
        "inject" | "message" | "inject_message" => {
            // 优先读取 content，再兼容 message 字符串/对象，最后回退 reason 或原始输出。
            let content = v
                .get("content")
                .and_then(|c| c.as_str())
                .map(str::to_string)
                .or_else(|| {
                    v.get("message")
                        .and_then(|m| {
                            m.as_str()
                                .or_else(|| m.get("content").and_then(|c| c.as_str()))
                        })
                        .map(str::to_string)
                })
                .unwrap_or_else(|| {
                    if !reason.is_empty() {
                        reason
                    } else {
                        opts.raw_fallback.unwrap_or_default().to_string()
                    }
                });
            HookDecision::InjectMessage(SystemMessage::new(content))
        }
        "modify_args" => match v.get("args") {
            Some(args) if args.is_object() => HookDecision::ModifyArgs(args.clone()),
            _ if opts.strict_modify_args => HookDecision::Deny {
                reason: format!("{}: modify_args 缺 args 对象", opts.source_label),
            },
            _ => {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned modify_args without an object args field; treating as allow"
                );
                HookDecision::Allow
            }
        },
        "permission_override" => {
            let mode = v
                .get("mode")
                .or_else(|| v.get("permission_mode"))
                .and_then(|m| serde_json::from_value::<PermissionMode>(m.clone()).ok());
            match mode {
                Some(m) => HookDecision::PermissionOverride(m),
                None => {
                    tracing::warn!(
                        hook = opts.hook_name,
                        source = opts.source_label,
                        "hook returned invalid or missing permission_override mode; treating as allow"
                    );
                    HookDecision::Allow
                }
            }
        }
        "switch_model" => {
            let model_spec = v
                .get("model_spec")
                .and_then(|s| s.as_str())
                .map_or("", str::trim);
            if model_spec.is_empty() {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned switch_model without non-empty model_spec; treating as allow"
                );
                HookDecision::Allow
            } else {
                let effort = v.get("effort").and_then(|e| {
                    serde_json::from_value::<zhuye_protocol::ReasoningEffortMirror>(e.clone()).ok()
                });
                HookDecision::SwitchModel {
                    model_spec: model_spec.to_string(),
                    effort,
                    reason,
                }
            }
        }
        "cooldown_credential" => {
            let provider = v
                .get("provider")
                .and_then(|s| s.as_str())
                .map_or("", str::trim);
            let label = v
                .get("label")
                .and_then(|s| s.as_str())
                .map_or("", str::trim);
            let duration_ms = v.get("duration_ms").and_then(|n| n.as_u64()).unwrap_or(0);
            if provider.is_empty() || label.is_empty() || duration_ms == 0 {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned incomplete cooldown_credential; treating as allow"
                );
                HookDecision::Allow
            } else {
                let quota_notice = v
                    .get("quota_notice")
                    .and_then(|q| serde_json::from_value::<QuotaExhaustedNotice>(q.clone()).ok());
                HookDecision::CooldownCredential {
                    provider: provider.to_string(),
                    label: label.to_string(),
                    duration_ms,
                    reason,
                    quota_notice,
                }
            }
        }
        "emit_event" => match v
            .get("event")
            .or_else(|| v.get("payload"))
            .filter(|e| !e.is_null())
        {
            Some(ev) => HookDecision::EmitEvent(ev.clone()),
            None => {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned emit_event without event payload; treating as allow"
                );
                HookDecision::Allow
            }
        },
        "filter_tools" => {
            let hide = match v.get("hide") {
                None => Vec::new(),
                Some(raw) => match serde_json::from_value::<Vec<String>>(raw.clone()) {
                    Ok(list) => list,
                    Err(_) => {
                        tracing::warn!(
                            hook = opts.hook_name,
                            source = opts.source_label,
                            "hook returned invalid filter_tools hide list; treating as allow"
                        );
                        return HookDecision::Allow;
                    }
                },
            };
            let preserve_on_wrapup = v
                .get("preserve_on_wrapup")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            HookDecision::FilterTools {
                hide,
                preserve_on_wrapup,
            }
        }
        "rewrite_tool_output" => match v.get("output").and_then(|o| o.as_str()) {
            Some(output) => {
                let metadata = v.get("metadata").filter(|m| !m.is_null()).cloned();
                HookDecision::RewriteToolOutput {
                    output: output.to_string(),
                    metadata,
                }
            }
            None => {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned rewrite_tool_output without output string; treating as allow"
                );
                HookDecision::Allow
            }
        },
        "schedule_next_turn" => {
            let input = v
                .get("input")
                .and_then(|s| s.as_str())
                .map_or("", str::trim);
            if input.is_empty() {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned schedule_next_turn without non-empty input; treating as allow"
                );
                HookDecision::Allow
            } else {
                let emit_wake = v
                    .get("emit_wake")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                HookDecision::ScheduleNextTurn {
                    input: input.to_string(),
                    reason,
                    emit_wake,
                }
            }
        }
        "combined" => match v
            .get("decisions")
            .or_else(|| v.get("items"))
            .and_then(|a| a.as_array())
        {
            Some(items) => HookDecision::Combined(
                items
                    .iter()
                    .map(|item| parse_decision_json_inner(item, opts, depth + 1))
                    .collect(),
            ),
            None => {
                tracing::warn!(
                    hook = opts.hook_name,
                    source = opts.source_label,
                    "hook returned combined without decisions array; treating as allow"
                );
                HookDecision::Allow
            }
        },
        other => {
            // 修复原因/依据：插件将 `deny`/`block` 拼错时若按 Allow 放行会静默绕过安全钩子，
            // 与超时/非零退出 fail-closed 语义冲突；缺省动作字段仍保留 Allow 兼容性。
            tracing::warn!(
                hook = opts.hook_name,
                source = opts.source_label,
                action = other,
                "hook returned unknown decision action; deny (fail-closed)"
            );
            HookDecision::Deny {
                reason: format!(
                    "{} '{}' returned unknown decision action '{other}' (fail-closed)",
                    opts.source_label, opts.hook_name
                ),
            }
        }
    }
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

    #[test]
    fn 未知决策动作_fail_closed_拒绝_缺省动作仍放行() {
        let opts = DecisionParseOptions {
            hook_name: "guard",
            source_label: "hook",
            strict_modify_args: false,
            raw_fallback: None,
        };
        assert_eq!(
            parse_decision_json_value(&serde_json::json!({}), opts),
            HookDecision::Allow
        );
        match parse_decision_json_value(&serde_json::json!({"decision": "dney"}), opts) {
            HookDecision::Deny { reason } => {
                assert!(reason.contains("dney"), "拒因应带未知动作名: {reason}");
            }
            other => panic!("拼错 decision 应 fail-closed 返回 Deny，得到: {other:?}"),
        }
        assert!(matches!(
            parse_decision_json_value(&serde_json::json!({"action": "typo"}), opts),
            HookDecision::Deny { .. }
        ));
    }

    #[test]
    fn 共享解析覆盖全部十三类决策变体() {
        let opts = DecisionParseOptions {
            hook_name: "demo",
            source_label: "hook",
            strict_modify_args: false,
            raw_fallback: Some("raw"),
        };

        assert_eq!(
            parse_decision_json_value(&serde_json::json!({"decision": "allow"}), opts),
            HookDecision::Allow
        );
        assert_eq!(
            parse_decision_json_value(&serde_json::json!({"decision": "deny"}), opts),
            HookDecision::Deny {
                reason: "denied by hook 'demo'".into()
            }
        );
        assert_eq!(
            parse_decision_json_value(&serde_json::json!({"action": "ask"}), opts),
            HookDecision::Ask {
                reason: "asked by hook 'demo'".into()
            }
        );
        assert_eq!(
            parse_decision_json_value(&serde_json::json!({"decision": "inject"}), opts),
            HookDecision::InjectMessage(SystemMessage::new("raw"))
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"action": "modify_args", "args": {"x": 1}}),
                opts
            ),
            HookDecision::ModifyArgs(serde_json::json!({"x": 1}))
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"decision": "permission_override", "mode": "plan"}),
                opts
            ),
            HookDecision::PermissionOverride(PermissionMode::Plan)
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"action": "emit_event", "event": {"type": "custom", "ok": true}}),
                opts
            ),
            HookDecision::EmitEvent(serde_json::json!({"type": "custom", "ok": true}))
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"action": "filter_tools", "hide": ["write"], "preserve_on_wrapup": true}),
                opts
            ),
            HookDecision::FilterTools {
                hide: vec!["write".into()],
                preserve_on_wrapup: true
            }
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"decision": "rewrite_tool_output", "output": "clean", "metadata": {"masked": 1}}),
                opts
            ),
            HookDecision::RewriteToolOutput {
                output: "clean".into(),
                metadata: Some(serde_json::json!({"masked": 1}))
            }
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({"type": "schedule_next_turn", "input": "next", "reason": "r", "emit_wake": true}),
                opts
            ),
            HookDecision::ScheduleNextTurn {
                input: "next".into(),
                reason: "r".into(),
                emit_wake: true
            }
        );
        assert_eq!(
            parse_decision_json_value(
                &serde_json::json!({
                    "action": "combined",
                    "decisions": [
                        {"action": "inject", "content": "warn"},
                        {"decision": "deny", "reason": "stop"}
                    ]
                }),
                opts
            ),
            HookDecision::Combined(vec![
                HookDecision::InjectMessage(SystemMessage::new("warn")),
                HookDecision::Deny {
                    reason: "stop".into()
                }
            ])
        );

        // 超过最大嵌套深度的 combined 应 fail-closed 收敛为 Deny，且不发生栈溢出。
        let mut deep = serde_json::json!({"action": "deny", "reason": "deep"});
        for _ in 0..10 {
            deep = serde_json::json!({"action": "combined", "decisions": [deep]});
        }
        let parsed_deep = parse_decision_json_value(&deep, opts);
        assert!(
            parsed_deep.resolve().denied(),
            "超深 combined 应 fail-closed 返回 Deny: {parsed_deep:?}"
        );

        // 非对象顶层 JSON 决策同样应 fail-closed 返回 Deny。
        for malformed in [
            serde_json::json!(["deny"]),
            serde_json::json!("deny"),
            serde_json::json!(42),
            serde_json::json!(null),
        ] {
            let parsed = parse_decision_json_value(&malformed, opts);
            assert!(
                parsed.resolve().denied(),
                "非对象 JSON {malformed} 应 fail-closed 返回 Deny: {parsed:?}"
            );
        }
    }
}
