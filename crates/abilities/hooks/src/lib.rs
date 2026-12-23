//! `hooks` —— Hook trait、HookEngine、12 类事件、7 种决策、内置 hook。
//!
//! 协议参见 `docs/specs/tools-and-hooks.md §4`。`PermissionMode` 从
//! `protocol` 再导出(其实际定义位于该 crate,以打破
//! `tools` ↔ `hooks` 的依赖循环)。

pub mod abort;
pub mod bash_classify;
pub mod builtins;
pub mod config;
pub mod decision;
pub mod engine;
pub mod event;
/// F61:hook 体系扩展(新钩点 + HTTP/prompt-judge 形态 + exit 2 兼容)。
#[cfg(feature = "experimental")]
pub mod extended;
pub mod file_read_state;
pub mod hook;
pub mod remote;
/// F07:LLM 审批评审器 + 不变地板 + 连续拒绝熔断。
#[cfg(feature = "experimental")]
pub mod reviewer;
pub mod shell;

pub use abort::HookAbortSignal;
pub use bash_classify::{BashCommandClass, classify_command};
pub use decision::{
    CooldownDirective, DecisionParseOptions, HookDecision, ModelSwitchDirective,
    QuotaExhaustedNotice, ResolvedDecision, ScheduledTurnDirective, SystemMessage,
    parse_decision_json_value,
};
pub use engine::{HookDispatchOutcome, HookEngine, HookLifecycleObserver, HookSummary};
pub use event::{HookContext, HookEvent, HookEventKind, StopReason};
#[cfg(feature = "experimental")]
pub use extended::{
    HookDecl, HookForm, HookKind, HookRegistry, HookVerdict, parse_judge_output,
    render_judge_prompt,
};
pub use file_read_state::{DenyReason, FileReadStateTracker, ReadRecord, SharedFileReadState};
pub use hook::{Hook, HookError};
pub use remote::{DEFAULT_REMOTE_HOOK_TIMEOUT, RemoteHook, RemoteHookBridge};
#[cfg(feature = "experimental")]
pub use reviewer::{
    InvariantFloor, JudgeFn, ModelReviewer, ReviewOutcome, ReviewRequest, ReviewVerdict,
    ReviewerConfig, ReviewerStats,
};
pub use shell::{DEFAULT_SHELL_HOOK_TIMEOUT, ShellHook, wildcard_match};

// 再导出 PermissionMode,便于把其视作 hook 协议一部分的用户使用
// (确实如此 —— 它出现在 `HookDecision::PermissionOverride` 中)。
pub use zhuye_protocol::PermissionMode;
