//! protocol —— Submission / Op / EventMsg / Item 等数据结构定义。
//!
//! 协议是 `core` 与其客户端(TUI / exec / lib)之间的公共契约。
//! 具备异步友好(mpsc 通道)、可序列化(JSON)以及版本稳定
//! (v0 已冻结,新增变体均以非破坏方式追加)的特性。
//!
//! 完整规范参见 `sdks/PROTOCOL.md`。

// 协议层是公共契约:pub item 缺文档在 CI 即告警,防止新增项裸奔。
#![warn(missing_docs)]

pub mod actor;
pub mod ask_user_input;
pub mod bash_command;
pub mod error;
pub mod event;
pub mod event_msg;
pub mod goal;
pub mod mcp_elicitation {
    //! MCP elicitation 的公共载荷重导出。
    pub use crate::event_msg::{
        McpElicitationEvent, McpElicitationField, McpElicitationFieldKind, McpElicitationKind,
        McpElicitationResponse,
    };
}
pub mod item;
pub mod op;
pub mod op_prompt;
pub mod question;
pub mod recorder;
pub mod stats;
pub mod submission;
pub mod text;

/// 编译期生成的线格式变体名单(由 `build.rs` 从枚举源码解析,与 serde tag 同源)。
///
/// `zhuye capabilities` 与契约守卫读取这里;常量随源码自动更新,禁止手改。
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/wire_names.rs"));
}

pub use actor::{Actor, ActorKind, ActorType};
pub use bash_command::{BASH_COMMAND_KEYS, resolve_bash_command, split_shell_segments};
pub use error::ProtocolError;
/// 当前协议基线版本号（Protocol v0 wire 兼容递增演进）。
pub const PROTOCOL_VERSION: u32 = 1;
pub use event::{
    EVENT_ID_NONE, Event, MAX_STEER_INPUT_BYTES, UnknownEventMsg, WireEvent, WireEventMsg,
};
pub use event_msg::{
    AbortReason, AgentMessage, AgentMessageDelta, AgentMessageResetEvent, ApprovalKind,
    ApprovalRequestEvent, AskUserInputEvent, BackgroundTaskEvent, BackgroundTaskStatusMirror,
    BundledPluginStatus, CacheWarmingAction, CacheWarmingEvent, CacheWarmingPhase,
    CollabFinishedEvent, CollabMessageEvent, CollabStartedEvent, CompositionCategory,
    CompositionCategoryId, ConfigReloadedEvent, ContextCompactedEvent, ContextCompactedStrategy,
    ContextCompositionEvent, CustomEvent, ErrorEvent, EventMsg, ExtensionsRescannedEvent,
    GuardStatsEvent, HookFinishedEvent, HookInvocationRequestEvent, HookStartedEvent,
    InteractionKind, InteractionOutcome, InteractionResolvedEvent, LspServerFailedEvent,
    LspServerStartedEvent, McpElicitationEvent, McpElicitationField, McpElicitationFieldKind,
    McpElicitationKind, McpElicitationResponse, McpServerFailedEvent, McpServerStartedEvent,
    McpToolInvokedEvent, McpTransportMirror, PendingInteraction, PendingInteractionsEvent,
    PermissionBubbleEvent, PermissionModeChangedEvent, PlanApprovedEvent, PlanDraftUpdatedEvent,
    PlanReadyEvent, PlanRejectedEvent, PlanRequestEvent, PlanStepEvent, PlanStepStatus,
    PluginLoadedEvent, PluginProfile, PluginUiHintContribution, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, PluginsConfiguredEvent, PromptGroup, PromptListEvent, PromptSwitchedEvent,
    PromptVariantRef, QuotaExhaustedEvent, RoutingEvent, RoutingEventKind, SessionForkedEvent,
    SessionTitleSource, SessionTitleUpdatedEvent, SideChannelEvent, SideChannelInfo,
    SideChannelStatusMirror, SideChannelStatusSnapshot, SteerDrainedEvent, SteerQueuedEvent,
    StreamErrorEvent, StreamRecoveryEvent, SubagentProgressEvent, SubagentProgressKind,
    SubagentRunStateMirror, SubagentStatusEvent, SubagentStatusSnapshot, TaskBudgetSnapshotEvent,
    ThinkingDelta, ThinkingDeltaKind, TokenCountEvent, TokenUsage, ToolCallArgsDeltaEvent,
    ToolCallBeginEvent, ToolCallEndEvent, ToolCallOutputDeltaEvent, ToolExecutionCancelEvent,
    ToolExecutionRequestEvent, ToolExecutionUncertainEvent, TriedCredential, TurnAbortedEvent,
    TurnCompleteEvent, TurnRewoundEvent, TurnStartedEvent, TurnStatus, WorkspaceChangeFile,
    WorkspaceChangeKind, WorkspaceChangesEvent, default_protocol_capabilities,
};
pub use goal::{
    BLOCKED_THRESHOLD, DEFAULT_TOKEN_BUDGET, GoalState, GoalStatus, GoalStopReason, GoalTurnRecord,
    GoalVerdict, NO_PROGRESS_THRESHOLD,
};
pub use item::{
    ApprovalPolicy, BlobRef, ContentBlock, FileRange, PermissionMode, PlanApprovalChoice, PlanId,
    ReasoningEffortMirror, ResponseFormat, ReviewDecision, RiskLevel, SandboxPolicy,
    SessionConfiguredEvent, SteeringPriorityMirror, ThreadId, ThreadSettingsOverrides, ToolError,
    ToolOutput, TurnId, UserInputItem, is_edit_tool_name,
};
pub use op::{Op, RemoteCommandSpec, RemoteHookSpec, RemoteToolSpec};
pub use op_prompt::{PromptAction, PromptSelection};
pub use question::{
    Answer, AskUserAnswer, AskUserQuestionEvent, MAX_HEADER_CHARS, MAX_OPTIONS, MAX_QUESTIONS,
    MIN_OPTIONS, Question, QuestionError, QuestionOption,
};
pub use recorder::{
    MemoryOp, MessageRole, NullRecorder, RolloutError, RolloutRecord, RolloutRecorder, SessionInfo,
    ToolExecutionPhase, derive_title,
};
pub use stats::{ModelUsage, SessionStats};
pub use submission::{Submission, W3cTraceContext};
pub use text::{floor_char_boundary, truncate_chars, truncate_str, truncate_string_in_place};
