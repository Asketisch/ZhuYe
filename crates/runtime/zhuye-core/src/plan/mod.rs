//! Plan 模式状态机、草稿文件仓储与审批协调器。
//!
//! 将原先散落在 `submission_loop` / `tool_exec` / `state` / `check_stop`
//! 四处的双向耦合收拢到单向清晰的 `plan` 模块：
//! - [`turn_state::PlanTurnState`] —— 回合内写草稿 / 提交审批 / 要求修改 状态机；
//! - [`storage`] —— `.zhuye/plan/*.md` 持久化、递归读取、草稿预览事件；
//! - [`coordinator::PlanCoordinator`] —— `PlanRequest` / `PlanReady` 派发与模式切换落地。

pub mod coordinator;
pub mod storage;
pub mod turn_state;

pub use coordinator::{PlanCoordinator, PlanDirection};
pub use storage::{
    DEFAULT_PLAN_DIR, FALLBACK_PLAN_MARKDOWN, maybe_emit_plan_draft_updated, persist_plan_markdown,
    read_latest_plan_file, resolve_plan_draft_path, resolve_plan_markdown,
};
pub use turn_state::{PlanLifecycle, PlanTurnState};
