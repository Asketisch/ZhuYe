//! `zhuye-task` — 结构化任务管理 (Task*) + 团队管理 (TeamCreate/Delete) + TodoWrite + Coordinator 模式。
//!
//! v1.1.0 引入。落地为 Rust builtin tools。
//!
//! ## 设计原则
//!
//! - **状态文档 ≠ 事件流**:Task / Team 持久化到 `~/.zhuye/tasks/<list>/<id>.json` 与
//!   `~/.zhuye/teams/<name>.json`,不复用 `zhuye-rollout` 的 JSONL 事件流。
//! - **钩子优先**:`HookEventKind::TaskCreated` / `TaskCompleted` / `TaskUpdated` 三个
//!   新事件,允许外部 hook 订阅任务生命周期(团队生命周期走 ToolCallEnd 透传)。
//! - **Coordinator 模式可配置**:258 行 system prompt 拆为 `coordinator_prompt.md` 资源,
//!   通过 `~/.zhuye/config.toml` 的 `[coordinator]` 表覆盖。
//! - **TodoWrite(V1) 与 Task 系统(V2) 并存**:TodoWrite 把清单写进
//!   **`ToolOutput.metadata["todos"]`**(输出通道),GUI 能展示;但**没有
//!   组件把它回灌进下一轮的模型上下文** —— 清单「只出不进」,LLM 写完即忘。
//!
//! ## 模块组织
//!
//! - [`model`] — `Task` / `TaskStatus` / `TeamFile` / `TeamMemberSpec` 数据结构。
//! - [`error`] — `TaskError` 统一错误类型。
//! - [`team`] — `lead_agent_id_for` / `parse_agent_id` / `validate_team_name` helper。
//! - [`store`] — `TaskStore` trait + `InMemoryTaskStore` + `FileTaskStore`。
//! - [`team_store`] — `TeamStore` trait + `InMemoryTeamStore` + `FileTeamStore`。
//! - [`manager`] — `TaskManager` 高层 API,组合 stores + 钩子触发 + event_sink。
//! - [`tools`] — 9 个 builtin tools(Task* / TodoWrite / Team*)。
//! - [`coordinator`] — Coordinator 模式配置 / worker 工具白名单 / scratchpad 路径
//!   / 默认 system prompt(`v1.1.0` Phase 4)。
//!
//! Coordinator 模式在 `coordinator.rs` 子模块。

pub mod actor;
pub mod coordinator;
pub mod error;
pub mod manager;
pub mod model;
pub mod squad;
/// F56:任务依赖图 + 重复检测 + 项目容器。
#[cfg(feature = "experimental")]
pub mod task_graph;
#[cfg(feature = "experimental")]
pub use task_graph::{
    DuplicateDetector, ProjectBundle, TaskGraph, TaskGraphError, TaskNode, TaskState,
};
pub mod store;
pub mod team;
pub mod team_store;
pub mod tools;

pub use coordinator::{
    DEFAULT_COORDINATOR_PROMPT, DEFAULT_MAX_WORKERS, INTERNAL_WORKER_TOOLS, WORKER_ROLE,
    build_core_with_coordinator, build_scratchpad_path, build_worker_tool_registry,
    ensure_scratchpad, is_coordinator_enabled,
};

pub use actor::{Actor, ActorKind, ActorType, actor_from_team_member};
pub use error::TaskError;
pub use manager::{TaskManager, TaskPatch, UpdateOutcome};
pub use model::{ListId, Task, TaskId, TaskStatus, TeamFile, TeamMemberSpec, TeamName};
pub use squad::{SquadError, SquadManager, SquadMember, SquadSpec, SquadTaskAssignment};
pub use store::{FileTaskStore, InMemoryTaskStore, TaskStore};
pub use team::{lead_agent_id_for, parse_agent_id, validate_team_name};
pub use team_store::{FileTeamStore, InMemoryTeamStore, TeamStore};
pub use tools::register_all as register_task_tools;
pub use tools::{
    TaskCreateTool, TaskGetTool, TaskListTool, TaskOutputTool, TaskStopTool, TaskUpdateTool,
    TeamCreateTool, TeamDeleteTool, TodoRow, TodoWriteTool,
};
