//! `zhuye` —— 顶层库门面。
//!
//! 支持两种访问方式:
//!
//! 1. **扁平 re-export**(扁平重导出)—— 适合希望显式写出类型名的深度用户:
//!
//!    ```rust
//!    use zhuye::{AgentThread, Submission, Op, Event, EventMsg, ModelRegistry};
//!    ```
//!
//! 2. **Builder**(构建器)—— 一行启动 + 合理默认:
//!
//!    ```rust,no_run
//!    use zhuye::{Submission, Zhuye};
//!
//!    #[tokio::main]
//!    async fn main() {
//!        let agent = Zhuye::builder("openai/gpt-4o") // 指定模型
//!            .workspace(".")                         // 指定工作目录
//!            .build() // 自带完整 M4(压缩器 + 记忆 + 技能 + JSONL recorder)
//!            .expect("builder 初始化失败");
//!        // 提交输入并消费事件流
//!        let mut stream = agent.submit(Submission::user_input("hello")).await;
//!        while let Some(_event) = stream.next().await {}
//!    }
//!    ```
//!
//! 门面映射关系见 `docs/architecture/architecture.md` 的「门面映射」一节。

// 门面是对外 SDK 形象:本 crate 内新定义的 pub item 缺文档即告警
// (re-export 不受影响,沿用来源 crate 的文档)。
#![warn(missing_docs)]

pub mod builder;
pub mod m4_bootstrap;
pub mod stream;

// ── Core(保持原状)─────────────────────────────────────────────────────────
pub use zhuye_core::resume::unsettled_tool_executions;
pub use zhuye_core::{
    AgentConfig, AgentThread, SessionSubscription, SessionSubscriptionEvent, TurnHandle,
};

// ── Prompt cache 保温(v1.x)───────────────────────────────────────────────
pub use zhuye_core::{CacheWarmingScheduler, WarmCandidate, WarmingStats};
pub use zhuye_llm::task_budget::{
    TaskBudget, TaskBudgetError, TaskBudgetLimits, TaskBudgetSnapshot,
};
pub use zhuye_llm::{
    CacheObservation, CacheWarmingDecision, CacheWarmingSettings, SkipReason, WarmingAction,
    WarmingPhase, effective_ttl_secs, evaluate, refresh_delay,
};

// ── Side-channel(用户驱动并发 agent,WP9/13)────────────────────────────
pub use zhuye_core::side_channel::{
    MAX_CONCURRENT, SideChannelDriver, SideChannelEvent, SideChannelId, SideChannelInfo,
    SideChannelRegistry, SideChannelStartError, SideChannelStatus, SideThreadFactory,
};

// ── LLM ────────────────────────────────────────────────────────────────────
pub use zhuye_llm::{
    AnthropicClient, AnthropicConfig, BudgetCheck, BudgetScope, Capabilities, ChatEvent,
    ChatMessage, ChatRequest, ContentBlock as LlmContentBlock, CostAttribution, CredentialPool,
    CursorClient, CursorConfig, GoogleClient, GoogleConfig, LlmError, ModelClient, ModelCost,
    ModelRegistry, OllamaClient, OllamaConfig, OpenAIClient, OpenAIConfig, OpenAIResponsesClient,
    OpenAIResponsesConfig, OverBudgetAction, PoolEntry, ProviderKind, RateCard, ResolvedPricing,
    SharedModelRegistry, SpendEntry, SpendLedger, SystemBlocks, ThinkingConfig, cost_for, price,
    pricing_for, pricing_table, providers, rate_card, rate_cards, resolve_pricing,
    set_model_pricing_overrides,
};

// ── 协议(Protocol)───────────────────────────────────────────────────────
pub use zhuye_protocol::{
    AbortReason, AgentMessage, AgentMessageDelta, AgentMessageResetEvent, ApprovalKind,
    ApprovalRequestEvent, BlobRef, BundledPluginStatus, ContentBlock, ContextCompactedEvent,
    ContextCompactedStrategy, CustomEvent, ErrorEvent, Event, EventMsg, HookFinishedEvent,
    HookInvocationRequestEvent, HookStartedEvent, InteractionKind, InteractionOutcome,
    InteractionResolvedEvent, MessageRole, ModelUsage, NullRecorder, Op, PROTOCOL_VERSION,
    PendingInteraction, PendingInteractionsEvent, PluginProfile, PluginsConfiguredEvent,
    PromptAction, PromptListEvent, PromptSelection, PromptSwitchedEvent, ProtocolError,
    RemoteCommandSpec, RemoteHookSpec, ResponseFormat, ReviewDecision, RiskLevel, RolloutError,
    RolloutRecord, RolloutRecorder, SandboxPolicy, SessionConfiguredEvent, SessionForkedEvent,
    SessionInfo, SessionStats, SessionTitleSource, SessionTitleUpdatedEvent, SteerDrainedEvent,
    SteerQueuedEvent, StreamErrorEvent, Submission, TaskBudgetSnapshotEvent, ThreadId,
    TokenCountEvent, TokenUsage, ToolCallBeginEvent, ToolCallEndEvent, ToolExecutionCancelEvent,
    ToolExecutionPhase, ToolExecutionUncertainEvent, ToolOutput, TurnAbortedEvent,
    TurnCompleteEvent, TurnId, TurnStartedEvent, TurnStatus, UnknownEventMsg, UserInputItem,
    WireEvent, WireEventMsg,
};

// ── Tools ──────────────────────────────────────────────────────────────────
pub use zhuye_protocol::PermissionMode;
pub use zhuye_tools::sanitize::provenance::ProvenanceMode;
pub use zhuye_tools::{
    Tool, ToolContext, ToolError, ToolOutput as ToolOutputType, ToolRegistry, ToolSpec,
};

// ── Hooks(M6 新暴露)────────────────────────────────────────────────────────
pub use zhuye_hooks::{
    Hook, HookAbortSignal, HookContext, HookDecision, HookEngine, HookError, HookEvent,
    HookEventKind, HookLifecycleObserver, SystemMessage,
};

// ── Memory(新暴露)─────────────────────────────────────────────────────────
pub use zhuye_memory::{FileMemoryStore, InMemoryStore, MemoryScope, MemoryStore};

// ── Skills(新暴露)─────────────────────────────────────────────────────────
pub use zhuye_skills::SkillsCatalog;

// ── Agent definitions(新暴露)──────────────────────────────────────────────
pub use zhuye_agent_def::AgentDefinition;

// ── Prompts(按模型匹配的外置提示词库,v1.6)──────────────────────────────
// TUI / GUI 下游经此消费:.zhuye/prompts/*.md 的发现、加载、按模型
// 三级回退(default → 厂商 → 精确模型名)与进程级初始化。
pub use zhuye_prompt::{PromptLibrary, PromptSet, init_library, library, split_spec};

// ── Compact(新暴露)─────────────────────────────────────────────────────────
pub use zhuye_compact::Compactor;

// ── Rollout(新暴露)─────────────────────────────────────────────────────────
pub use zhuye_rollout::{
    BlobStore, HybridRolloutRecorder, JsonlRolloutWriter, SqliteRolloutRecorder, SqliteRolloutStore,
};
// v1.x 读取侧:SDK 消费者(TUI / GUI)不依赖 cli 即可查询历史会话
// —— 列表、按 id 定位、回放、markdown 导出、按模型统计。
pub use zhuye_rollout::index::{
    TitleScanState, find_file_by_session_id, find_session_path, list_sessions,
    list_sessions_in_workspace, strip_synthetic_prompt_wrappers,
};
pub use zhuye_rollout::{
    all_model_usage, replay, replay_blocking, replay_path, session_stats, to_markdown,
};

// ── Telemetry(v1.x 新暴露)────────────────────────────────────────────────
// 数据记录 SDK 化:写入侧 `TelemetrySink` 由 `ZhuyeBuilder::with_telemetry`
// 注入(默认按 `[telemetry]` config 自动构造);读取侧 API 让 TUI / GUI
// 直接查询 model-io 全文(含 system prompt / 工具名 / usage)与 span 日志。
pub use zhuye_telemetry::{
    LangfuseConfig, LangfuseExporter, Level, ModelIoRecord, ModelRef, SpanStatus, SpanTreeNode,
    TelemetrySink, TraceEvent, UsageSnapshot, build_span_tree, list_model_io_files,
    list_span_log_files, read_model_io_file, read_session_model_io, read_session_span_events,
    read_span_log_file, resolve_traces_dir,
};

// ── Subagent(新暴露)───────────────────────────────────────────────────────
pub use zhuye_subagent::{CallSubAgentTool, DataTransferConfig, SubAgentFactory, SubAgentSpec};

// ── 审计:Activity 时间线(WP12)────────────────────────────────────────
pub use zhuye_telemetry::{
    ActivityEvent, ActivityFilter, ActivityKind, ActivityLevel, ActivityLogger, map_event,
    pump_events,
};

// ── 定时:integration 层的 cron / autopilot(WP11)─────────────────────
pub use zhuye_stream::{
    AutopilotConfig, AutopilotManager, AutopilotRun, AutopilotRunStatus, CronDriverHandle,
    CronJobSpec, CronSchedule, CronScheduler, CronStatus, HISTORY_CAP as AUTOPILOT_HISTORY_CAP,
    QueueCounts, QueueDriverHandle, QueueScheduler, QueueState, QueueStatusSummary, QueueTask,
    QueueTaskStatus,
};

// ── 编排:任务 / 团队 / squad(WP10)───────────────────────────────────
pub use zhuye_task::{
    Actor, ActorKind, ActorType, SquadError, SquadManager, SquadMember, SquadSpec, TaskManager,
    TeamFile, TeamMemberSpec,
};

// ── 讨论(Discussion,M9 首次暴露,v0.2.3 扩展)──────────────────────────────
// 顶层 re-export:核心 facade (M9) + LLM 实战集成所需的高级 API (v0.2.3)。
// `comm_tools` / `runtime` / `orchestrator` 仍走 `zhuye_discussion::*`,
// 避免 facade 臃肿;advanced 用户也可直接 import 完整路径。
pub use zhuye_discussion::{
    // 高级 API (v0.2.3 —— 真实 LLM 集成所需)
    AgentId,
    AgentSection,
    // 核心 facade (M9)
    DiscussionConfig,
    DiscussionId,
    DiscussionMode,
    DiscussionOrchestrator,
    DiscussionResult,
    DiscussionToolSet,
    MessageBus,
    MessageId,
    MessageKind,
    OrchestratorEvent,
    // v0.2.3 LLM wiring helper:把 AgentSection[] 编译成 LlmContext,
    // 返回 prompt_for_closure 喂给 DiscussionOrchestrator::run。
    build_context,
    prompt_for_closure,
    wire_participant_tools,
};

// ── 目标与编排流水线(Goal & Pipeline)───────────────────────────────────
pub use zhuye_goal::{
    GoalController, GoalState, GoalStatus, GoalStopReason, GoalTurnRecord, GoalVerdict,
    TurnResult as GoalTurnResult,
};
pub use zhuye_pipeline::{
    Checkpoint as PipelineCheckpoint, DiGraph, EdgeCondition, FailurePolicy, FlowCheckpointState,
    FlowEdge, FlowError, FlowNode, FlowRunReport, FlowSpec, FlowStepOutcome, HumanGateParams,
    HumanGateRunner, JoinNodeRunner, JournalRecord, LoopControlRunner, LoopParams, LoopSpec,
    NodeContext as PipelineNodeContext, NodeErrorPolicy, NodeOutcome, NodePolicy, NodeReport,
    NodeRunner, NodeStatus, ParallelSpec, Pipeline, PipelineContext, PipelineError, PipelineReport,
    RecoveryAction, RecoveryPlan, RunJournal, TEAM_PIPELINE_TOML, TeamNodeRunner,
    execute_flow_with_checkpoint, run_team_pipeline, run_team_pipeline_with_team,
};

// ── 权限策略解析（PermissionResolver）──────────────────────────────────
pub use zhuye_permissions::PermissionResolver;

// ── 插件宿主体系(Plugin runtime, manifest & SPI)────────────────────────
pub use zhuye_config::{
    McpServerEntry, McpTransport, PluginWasmConfig, SandboxSection, WasmTrustMode,
};
pub use zhuye_plugin::{
    ActivePromptPolicySnapshot, BUNDLED_PLUGIN_DEFAULTS, CommandRegistry, ExtensionHostBridge,
    ExtensionSnapshotProvider, LlmTrafficTransform, LoadedCommand, OutboundTextBatch,
    PermissionModeListener, PluginBootstrapOptions, PluginContributions, PluginError, PluginId,
    PluginManager, PluginManifest, PluginMountContext, PluginOpContext, PluginOpHandler,
    PluginPermissionsSpec, PluginReloadMode, PluginReloadOptions, PluginReloadOutcome,
    PluginRuntime, PluginScope, PluginStatus, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, PluginWasmTrustPolicy, PostToolSettlement, PostToolSettlementContext,
    PromptSectionContext, PromptSectionContributor, PromptTransform, PromptTransformContext,
    RuntimePlugin, RuntimePluginMetadata, SectionPlacement, SessionInterruptListener,
    SharedPluginRuntime, StreamDeltaUnmasker, ToolSpecTransform, TrafficTransformError,
    UserConfigOption, UserConfigType, WasmHostPolicy, WasmPromptContributorSpec, WasmToolSpec,
    bootstrap_plugins_v2, bundled_plugin_enabled_with_profile, compute_sections_fingerprint,
    redact_sensitive_config, reload_plugins_v2, resolve_plugin_config,
};

// ── Builder 外观(Builder facade)──────────────────────────────────────
pub use builder::{BuilderError, ZhuyeBuilder};

/// 便捷别名:用一条链式调用构造 `Zhuye`。`Zhuye` 即
/// `zhuye::Zhuye`,包装一个 `AgentThread`。
pub type Zhuye = builder::Zhuye;
