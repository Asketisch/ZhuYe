//! `subagent` —— Tool-per-Agent 形式的子代理 factory 与 session forking。
//!
//! 每个子代理以 `call_<role>` 名称的工具形式暴露给父级 LLM。
//! 调用时,factory spawn 一个全新 `AgentThread`(in_flight + 1),跑一次
//! user-input turn,返回抽取出的结果。`SpawnedChild` 析构或在终态
//! `collect_result` 时自动释放槽位(in-flight 语义,而非总 spawn 数)。
//! 并发上限为 `MAX_IN_FLIGHT = 16`;同时超过该数量的 spawn 会返回
//! `SubAgentError::MaxDepthExceeded`。
//!
//! `Session::fork(branch_name)` 是一个薄封装:分配子 `ThreadId`,
//! 并向父级 recorder 写入 `RolloutRecord::Fork`,使父子 session 的关系在
//! 恢复时可查询。

pub mod data_transfer;
pub mod error;
/// F28:外部 agent 编排(能力协商 + 审批桥 + 会话五态)。
pub mod external;
/// 外部 agent 跨进程 stdio JSONL 传输实现。
pub mod external_transport;
pub mod factory;
/// F34:子代理治理(作业账本 + 心跳 + AIMD 并发 + 深度守卫 + 分型)。
#[cfg(feature = "experimental")]
pub mod governance;
pub mod loader;
pub mod spec;
pub mod tools;
pub mod worker_registry;

pub use data_transfer::{DataTransferConfig, ResultExtractor};
pub use error::SubAgentError;
pub use external::{
    Capability, CapabilitySet, ExternalApprovalRequest, MediatorDecision, MediatorPolicy,
    PermissionMediator, SessionMachine, SessionState, TransitionError,
};
pub use external_transport::{
    DEFAULT_EXTERNAL_MAX_OUTPUT_BYTES, ExternalAgentConfig, ExternalAgentTransport,
    ExternalApprovalHandler, ExternalTransportError, ExternalTurnResult, SubprocessJsonlTransport,
};
pub use factory::{SpawnThreadOverrides, SpawnedChild, SubAgentFactory};
#[cfg(feature = "experimental")]
pub use governance::{
    AgentKind, AimdController, DepthError, DepthGuard, HeartbeatMonitor, JobLedger, JobRecord,
    JobStatus, LedgerError,
};
pub use loader::{
    LoadError, load_subagents_dir, merge_by_priority, parse_subagent_md, parse_subagent_str,
};
pub use spec::SubAgentSpec;
pub use tools::CallSubAgentTool;
pub use worker_registry::{INTERNAL_WORKER_TOOLS, build_worker_tool_registry};

/// 子代理最大并发 in-flight 上限(同一父 session 同时存活的 spawn 数)。
///
/// **注意**:这是 in-flight 计数,不是总 spawn 数。`SpawnedChild` 析构
/// 或 `collect_result` 完成时会自动释放槽位,确保长 session 不会累积
/// 到上限。`MAX_DEPTH` 名称保留向后兼容(已 export 给其它 crate)。
pub const MAX_DEPTH: u8 = 16;
