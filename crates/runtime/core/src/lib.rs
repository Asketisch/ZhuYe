//! core — AgentThread、submission_loop,以及(M2+)4 节点 StateGraph。
//!
//! M1 提供驱动单轮 LLM 调用所需的最小能力:
//! - `AgentConfig` — 运行时配置
//! - `AgentThread` — 持有 submission 通道与全局事件分发任务
//! - `TurnHandle` — 每轮事件接收器(M2+ 沿用此契约)
//! - `submission_loop` — 处理 `Op` 变体并分派给单轮 runner
//!
//! M2 新增:4 节点 StateGraph、`ToolExecutionQueue`、多 turn、hooks,
//! 以及状态持久化。

pub mod agent_thread;
pub mod background_tasks;
/// v1.x:prompt cache 保温(cache warming)调度器。
pub mod cache_warming;
pub mod config;
pub mod eval;
pub mod graph;
/// 会话账本与恢复水合唯一事实源。
pub mod ledger;
/// F63/F64/F65:引擎杂项(dry-run / 截止时间 / 通知栈 / ADR / 人话错误)。
#[cfg(feature = "experimental")]
pub mod misc;
pub mod poisoned;
/// 请求级系统提示词前缀缓存与原子失效协调器。
pub mod prompt_cache;
/// F11:派发 ReasonCode 稳定枚举 + 工作记忆连续性通知。
pub mod reason_code;
/// 统一 `<system-reminder>` 提醒信封与构造原语。
pub mod reminder;
pub mod resume;
pub(crate) mod session_io;
pub mod side_channel;
pub mod steering_queue;
pub mod subagent_registry;
pub mod submission_loop;
pub mod turn;
pub mod workspace;

pub use agent_thread::AgentThread;
pub use background_tasks::{
    BackgroundTask, BackgroundTaskQueue, BackgroundTaskStatus, spawn_background_stub,
};
pub use cache_warming::{CacheWarmingScheduler, WarmCandidate, WarmingStats};
pub use config::AgentConfig;
pub use eval::{
    EvalExpectations, EvalOp, EvalReport, EvalScenario, FinalStatus, run_all, run_scenario,
};
pub use graph::state::TurnMeterSnapshot;
pub use ledger::{HydratedSession, SessionLedger, TurnHistoryBasis};
pub use poisoned::{
    PoisonClass, PoisonConfig, PoisonDetector, PoisonSnapshot, PoisonVerdict, TurnEvidence,
};
pub use prompt_cache::{PrefixKey, PromptPrefixCache};
pub use session_io::{SessionSubscription, SessionSubscriptionEvent};
pub use side_channel::{
    MAX_CONCURRENT as SIDE_CHANNEL_MAX_CONCURRENT, SideChannelDriver, SideChannelEvent,
    SideChannelId, SideChannelInfo, SideChannelRegistry, SideChannelStartError, SideChannelStatus,
    SideThreadFactory,
};
pub use steering_queue::{SteeringMessage, SteeringPriority, SteeringQueue};
pub use subagent_registry::SubagentRuntimeRegistry;
pub use submission_loop::NodeContext;
pub use turn::TurnHandle;
pub use workspace::detect_project_root;
