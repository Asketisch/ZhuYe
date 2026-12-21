//! `HookEvent` —— 引擎派发的 12 类事件。
//!
//! 参见 `docs/specs/tools-and-hooks.md §4.1`。注意:`HookEvent` **不**直接
//! 携带 `ToolContext`(后者位于 `tools`),以避免依赖循环。
//! 需要上下文的 hook 可读取此处暴露的精简字段
//! (workspace、session_id、turn_id、permission_mode、approval_policy)。
//! 完整的 `ToolContext` 可由工具实现通过 `Tool::execute` 获得。

use serde::{Deserialize, Serialize};

use zhuye_protocol::{ApprovalPolicy, PermissionMode, ThreadId, ToolError, ToolOutput, TurnId};

/// `HookEvent` 的种类标签 —— 供 `Hook::events` 过滤使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEventKind {
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    SessionStart,
    /// v1.5 E1:用户输入提交时触发(引擎把 prompt 交给模型之前)。
    /// Deny 可拒绝整个回合;InjectMessage 以 system-reminder 附加引导。
    UserPromptSubmit,
    /// v1.5 E1:上下文压缩即将执行时触发。Deny 跳过本轮压缩;
    /// InjectMessage 在压缩后追加 System 提醒。
    PreCompact,
    /// v1.6:上下文压缩完成后触发(与 `PreCompact` 配对)。
    /// hook 收到实际采用的策略与压缩前后 token 数;决策仅作信息性
    /// 记录(压缩已发生,不可回滚)。
    PostCompact,
    /// v1.6:会话结束时触发(与 `SessionStart` 配对)。`Op::Shutdown`
    /// 或提交通道关闭(submission_loop 退出)两个路径都会触发。
    SessionEnd,
    // ── v1.1.0:task 生命周期事件(task) ──
    /// `TaskCreate` 工具成功落盘后触发。
    TaskCreated,
    /// `TaskUpdate` 把 status 改为 `completed` 时触发(已存在任务)。
    TaskCompleted,
    /// `TaskUpdate` 改了除 status→completed 之外的字段时触发。
    TaskUpdated,
    // ── Plugin v2:模型调用生命周期事件 ──
    /// 模型流式调用发起前触发:允许路由插件动态切换 `model_spec` / `effort` 或拒绝调用。
    BeforeModelCall,
    /// 当前 `model_spec` 的凭据池全部耗尽/冷却时触发:允许路由插件返回跨模型降级 `SwitchModel`。
    OnModelPoolExhausted,
    /// 模型单次流式调用成功收尾后触发:允许配额/观测插件记账或通过 `CooldownCredential` 冷却凭据。
    AfterModelCall,
    /// 回合完全收敛结算时触发（位于 `Stop` 通过后、`TurnComplete` 发出前；仅供只读聚合/交付物与遥测，区别于可拦截继续的 `Stop`）。
    TurnSettled,
}

impl HookEventKind {
    /// 返回标准 `PascalCase` 事件名称。
    pub fn as_str(self) -> &'static str {
        match self {
            HookEventKind::PreToolUse => "PreToolUse",
            HookEventKind::PostToolUse => "PostToolUse",
            HookEventKind::PostToolUseFailure => "PostToolUseFailure",
            HookEventKind::Stop => "Stop",
            HookEventKind::SessionStart => "SessionStart",
            HookEventKind::UserPromptSubmit => "UserPromptSubmit",
            HookEventKind::PreCompact => "PreCompact",
            HookEventKind::PostCompact => "PostCompact",
            HookEventKind::SessionEnd => "SessionEnd",
            HookEventKind::TaskCreated => "TaskCreated",
            HookEventKind::TaskCompleted => "TaskCompleted",
            HookEventKind::TaskUpdated => "TaskUpdated",
            HookEventKind::BeforeModelCall => "BeforeModelCall",
            HookEventKind::OnModelPoolExhausted => "OnModelPoolExhausted",
            HookEventKind::AfterModelCall => "AfterModelCall",
            HookEventKind::TurnSettled => "TurnSettled",
        }
    }

    /// 兼容解析 `PascalCase` 或 `snake_case` 钩子事件名；未识别则返回 `None`。
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "pretooluse" | "pre_tool_use" => Some(Self::PreToolUse),
            "posttooluse" | "post_tool_use" => Some(Self::PostToolUse),
            "posttoolusefailure" | "post_tool_use_failure" => Some(Self::PostToolUseFailure),
            "stop" => Some(Self::Stop),
            "sessionstart" | "session_start" => Some(Self::SessionStart),
            "userpromptsubmit" | "user_prompt_submit" => Some(Self::UserPromptSubmit),
            "precompact" | "pre_compact" => Some(Self::PreCompact),
            "postcompact" | "post_compact" => Some(Self::PostCompact),
            "sessionend" | "session_end" => Some(Self::SessionEnd),
            "taskcreated" | "task_created" => Some(Self::TaskCreated),
            "taskcompleted" | "task_completed" => Some(Self::TaskCompleted),
            "taskupdated" | "task_updated" => Some(Self::TaskUpdated),
            "beforemodelcall" | "before_model_call" => Some(Self::BeforeModelCall),
            "onmodelpoolexhausted" | "on_model_pool_exhausted" => Some(Self::OnModelPoolExhausted),
            "aftermodelcall" | "after_model_call" => Some(Self::AfterModelCall),
            "turnsettled" | "turn_settled" => Some(Self::TurnSettled),
            _ => None,
        }
    }
}

/// 触发 stop 的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 模型发出最终消息(无工具调用)。
    AgentDecision,
    /// 图执行达到 `max_iterations` 安全阀。
    MaxIterations,
    /// 用户中断(Ctrl-C)。
    UserInterrupt,
}

/// 暴露给 hook 的 `ToolContext` 精简视图(避免 tools↔hooks 循环)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookContext {
    pub session_id: ThreadId,
    pub turn_id: TurnId,
    pub workspace: std::path::PathBuf,
    pub permission_mode: PermissionMode,
    /// 本回合的审批策略覆盖(`ThreadSettingsOverrides.approval_policy`)。
    ///
    /// `None` = 未覆盖/不在回合内。`PlanModeGate` 用它实现「完全访问
    /// 下 Plan 模式放开 bash」；其余 hook 可忽略。additive 字段，旧
    /// shell hook 的 JSON 输入缺该键时按 `None` 反序列化。
    #[serde(default)]
    pub approval_policy: Option<ApprovalPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookEvent {
    /// 工具运行前触发。hook 可返回 `Deny`、`ModifyArgs` 或
    /// `PermissionOverride`。
    PreToolUse {
        tool: String,
        args: serde_json::Value,
        ctx: HookContext,
    },
    /// 工具成功返回后触发。
    PostToolUse {
        tool: String,
        result: ToolOutput,
        elapsed_ms: u64,
        /// 可选只读工具调用参数摘要（供插件拦截器感知调用参数，如 `PlanWrite`/`TodoWrite`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<serde_json::Value>,
    },
    /// 工具返回错误(或超时)后触发。
    PostToolUseFailure {
        tool: String,
        error: ToolError,
        elapsed_ms: u64,
        /// 可选只读工具调用参数摘要（与 `PostToolUse` 对称，供失败审计/自愈钩子感知调用入参）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<serde_json::Value>,
    },
    /// agent 希望结束本 turn 时触发。hook 可返回 `Deny` 强制继续。
    Stop { reason: StopReason, attempt: u32 },
    /// 会话启动时触发一次。hook 接收已解析的 config。
    SessionStart {
        session_id: ThreadId,
        config: serde_json::Value,
    },
    /// v1.5 E1:用户输入提交时触发(进模型前)。hook 收到 prompt 文本;
    /// Deny 拒绝整个回合(prompt 不进模型、不落盘),InjectMessage 以
    /// `<system-reminder>` 附加引导后照常执行。
    UserPromptSubmit { text: String, ctx: HookContext },
    /// v1.5 E1:上下文压缩即将执行时触发。`trigger` = `"manual"`(/compact)
    /// 或 `"threshold"`(超阈值)。Deny 跳过本轮压缩;InjectMessage 在
    /// 压缩后追加 System 提醒。
    PreCompact { trigger: String, ctx: HookContext },
    /// v1.6:上下文压缩完成后触发。`strategy` 为实际采用的策略名
    /// (`"llm_summary"` / `"smart_prune"` / `"microcompact"` / `"noop"`),
    /// `before_tokens` / `after_tokens` 为压缩前后估算。决策仅作信息性
    /// 记录(压缩已发生,不可回滚)。
    PostCompact {
        strategy: String,
        removed_messages: usize,
        before_tokens: u32,
        after_tokens: u32,
        ctx: HookContext,
    },
    /// v1.6:会话结束时触发。`reason` = `"shutdown"`(显式 `Op::Shutdown`)
    /// 或 `"closed"`(提交通道关闭,所有发送端 drop)。
    SessionEnd {
        session_id: ThreadId,
        reason: String,
    },
    // ── v1.1.0:task 生命周期事件(task) ──
    /// `TaskCreate` 工具成功落盘后触发。`task` 是任务的 JSON 快照
    /// (使用 `serde_json::Value` 避免 `hooks ↔ task` 反向依赖)。
    TaskCreated { task: serde_json::Value },
    /// `TaskUpdate` 把 status 改为 `completed` 时触发。`previous_status`
    /// 是变更前的状态字符串(`"pending"` / `"in_progress"` / `"deleted"`)。
    TaskCompleted {
        task: serde_json::Value,
        previous_status: String,
    },
    /// `TaskUpdate` 改了除 status→completed 之外的字段时触发。
    TaskUpdated {
        task: serde_json::Value,
        changed_fields: Vec<String>,
    },
    // ── Plugin v2:模型调用生命周期事件 ──
    /// 模型流式调用发起前触发:允许路由插件动态切换 `model_spec` / `effort` 或拒绝调用。
    BeforeModelCall {
        model_spec: String,
        effort: zhuye_protocol::ReasoningEffortMirror,
        iteration: u32,
        prompt_chars: usize,
        last_user_text: String,
        needs_tools: bool,
        recent_failures: u32,
        /// 本次模型调用可见的工具名清单（供插件在 `BeforeModelCall` 中按需隐藏特定工具）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        visible_tools: Vec<String>,
        /// 当前回合允许的最大迭代步数上限（供模式插件在收尾步协同约束）。
        #[serde(default)]
        max_iterations: u32,
        /// 是否已进入强制总结/收尾步（为 `true` 时，插件可返回 `FilterTools { preserve_on_wrapup: true, .. }` 保留收尾工具）。
        #[serde(default)]
        force_final_answer: bool,
        ctx: HookContext,
    },
    /// 当前 `model_spec` 的凭据池全部耗尽/冷却时触发:允许路由插件返回跨模型降级 `SwitchModel`。
    OnModelPoolExhausted {
        current_spec: String,
        role: String,
        attempt: u32,
        /// 本次 `model_call` 已经尝试过的 spec 列表(防止插件切换成环)。
        tried_specs: Vec<String>,
        last_error_code: Option<String>,
        ctx: HookContext,
    },
    /// 模型单次流式调用成功收尾后触发:允许配额/成本/观测插件记账或冷却凭据。
    AfterModelCall {
        model_spec: String,
        provider: String,
        credential_label: String,
        usage: zhuye_protocol::TokenUsage,
        truncated: bool,
        has_tool_calls: bool,
        elapsed_ms: u64,
        ctx: HookContext,
    },
    /// 回合已完全收敛结算后触发（携带 `turn_id`、工作区与本轮摘要，仅供交付物、目标验真与观测插件消费）。
    TurnSettled {
        turn_id: TurnId,
        workspace: std::path::PathBuf,
        summary: String,
        tool_calls: u32,
        /// 本回合结束原因（如 `"completed"`、`"max_iterations"`、`"aborted"`、`"error"`）。
        #[serde(default)]
        termination_reason: String,
        /// 本回合累计消耗 token 总量。
        #[serde(default)]
        total_tokens: u64,
        /// 本回合是否在结束前发生错误。
        #[serde(default)]
        had_error: bool,
        /// 本回合末助手输出文本（截断供验真或审计用）。
        #[serde(default)]
        final_assistant_text: String,
        /// 本回合内成功/尝试执行的工具名清单（供目标无进展判定等插件消费）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        executed_tools: Vec<String>,
        ctx: HookContext,
    },
}

impl HookEvent {
    /// 返回当前事件的种类(供 `Hook::events` 过滤)。
    pub fn kind(&self) -> HookEventKind {
        match self {
            HookEvent::PreToolUse { .. } => HookEventKind::PreToolUse,
            HookEvent::PostToolUse { .. } => HookEventKind::PostToolUse,
            HookEvent::PostToolUseFailure { .. } => HookEventKind::PostToolUseFailure,
            HookEvent::Stop { .. } => HookEventKind::Stop,
            HookEvent::SessionStart { .. } => HookEventKind::SessionStart,
            HookEvent::UserPromptSubmit { .. } => HookEventKind::UserPromptSubmit,
            HookEvent::PreCompact { .. } => HookEventKind::PreCompact,
            HookEvent::PostCompact { .. } => HookEventKind::PostCompact,
            HookEvent::SessionEnd { .. } => HookEventKind::SessionEnd,
            HookEvent::TaskCreated { .. } => HookEventKind::TaskCreated,
            HookEvent::TaskCompleted { .. } => HookEventKind::TaskCompleted,
            HookEvent::TaskUpdated { .. } => HookEventKind::TaskUpdated,
            HookEvent::BeforeModelCall { .. } => HookEventKind::BeforeModelCall,
            HookEvent::OnModelPoolExhausted { .. } => HookEventKind::OnModelPoolExhausted,
            HookEvent::AfterModelCall { .. } => HookEventKind::AfterModelCall,
            HookEvent::TurnSettled { .. } => HookEventKind::TurnSettled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn kind_matches_variant() {
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(e.kind(), HookEventKind::Stop);
    }

    #[test]
    fn post_compact_serde_roundtrip() {
        let ctx = HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp"),
            permission_mode: PermissionMode::Auto,
            approval_policy: None,
        };
        let e = HookEvent::PostCompact {
            strategy: "llm_summary".into(),
            removed_messages: 12,
            before_tokens: 90_000,
            after_tokens: 30_000,
            ctx,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"kind\":\"post_compact\""), "json: {json}");
        let back: HookEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind(), HookEventKind::PostCompact);
    }

    #[test]
    fn session_end_serde_roundtrip() {
        let e = HookEvent::SessionEnd {
            session_id: ThreadId::new(),
            reason: "shutdown".into(),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"kind\":\"session_end\""), "json: {json}");
        let back: HookEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind(), HookEventKind::SessionEnd);
    }

    #[test]
    fn context_serde_roundtrip() {
        let c = HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp"),
            permission_mode: PermissionMode::Auto,
            approval_policy: Some(ApprovalPolicy::FullAccess),
        };
        let back: HookContext = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.workspace, PathBuf::from("/tmp"));
    }

    /// 模型生命周期三事件的 `kind()` 与 JSON 往返序列化校验。
    #[test]
    fn model_lifecycle_events_serde_roundtrip() {
        let ctx = HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp/ws"),
            permission_mode: PermissionMode::Auto,
            approval_policy: None,
        };
        let events = vec![
            (
                HookEvent::BeforeModelCall {
                    model_spec: "openai/gpt-5".into(),
                    effort: zhuye_protocol::ReasoningEffortMirror::High,
                    iteration: 1,
                    prompt_chars: 1200,
                    last_user_text: "重构架构".into(),
                    needs_tools: true,
                    recent_failures: 0,
                    visible_tools: Vec::new(),
                    max_iterations: 0,
                    force_final_answer: false,
                    ctx: ctx.clone(),
                },
                HookEventKind::BeforeModelCall,
            ),
            (
                HookEvent::OnModelPoolExhausted {
                    current_spec: "openai/gpt-5".into(),
                    role: "main".into(),
                    attempt: 2,
                    tried_specs: vec!["openai/gpt-5".into()],
                    last_error_code: Some("rate_limited".into()),
                    ctx: ctx.clone(),
                },
                HookEventKind::OnModelPoolExhausted,
            ),
            (
                HookEvent::AfterModelCall {
                    model_spec: "anthropic/claude-sonnet-4".into(),
                    provider: "anthropic".into(),
                    credential_label: "primary".into(),
                    usage: zhuye_protocol::TokenUsage {
                        input_tokens: 100,
                        output_tokens: 50,
                        cached_tokens: 20,
                        ..Default::default()
                    },
                    truncated: false,
                    has_tool_calls: true,
                    elapsed_ms: 420,
                    ctx,
                },
                HookEventKind::AfterModelCall,
            ),
        ];
        for (ev, expected_kind) in events {
            assert_eq!(ev.kind(), expected_kind);
            let json = serde_json::to_string(&ev).expect("应可序列化");
            let back: HookEvent = serde_json::from_str(&json).expect("应可反序列化");
            assert_eq!(back.kind(), expected_kind);
        }
    }

    /// `TurnSettled` 事件的 `kind()` 与 JSON 往返校验。
    #[test]
    fn turn_settled_serde_roundtrip() {
        let tid = TurnId::new();
        let ctx = HookContext {
            session_id: ThreadId::new(),
            turn_id: tid,
            workspace: PathBuf::from("/tmp/ws"),
            permission_mode: PermissionMode::Auto,
            approval_policy: None,
        };
        let ev = HookEvent::TurnSettled {
            turn_id: tid,
            workspace: PathBuf::from("/tmp/ws"),
            summary: "完成改动".into(),
            tool_calls: 3,
            termination_reason: "completed".into(),
            total_tokens: 150,
            had_error: false,
            final_assistant_text: "已完成".into(),
            executed_tools: vec!["bash".into()],
            ctx,
        };
        assert_eq!(ev.kind(), HookEventKind::TurnSettled);
        let json = serde_json::to_string(&ev).expect("应可序列化");
        assert!(json.contains("\"kind\":\"turn_settled\""), "json={json}");
        let back: HookEvent = serde_json::from_str(&json).expect("应可反序列化");
        assert_eq!(back.kind(), HookEventKind::TurnSettled);
    }
}
