//! 默认开启的内建 `RuntimePlugin` 套件（依赖高层会话运行时、Git、Memory 与 Pipeline）。

pub mod arena;
pub mod btw;
pub mod deliverables;
pub mod goal_mode;
pub mod memory_curator;
pub mod plan_mode;
pub mod smart_prompt;
pub mod workflow_dag;

pub use arena::ArenaPlugin;
pub use btw::BtwPlugin;
pub use deliverables::DeliverablesPlugin;
pub use goal_mode::{GoalDriverSnapshot, GoalModePlugin};
pub use memory_curator::MemoryCuratorPlugin;
pub use plan_mode::PlanModePlugin;
pub use smart_prompt::SmartPromptPlugin;
pub use workflow_dag::WorkflowDagPlugin;
