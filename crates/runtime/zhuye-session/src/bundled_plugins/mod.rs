//! Stage 2 默认开启内建 `RuntimePlugin` 套件（依赖高层会话运行时、Git、Memory 与 Pipeline）。

pub mod arena;
pub mod btw;
pub mod deliverables;
pub mod memory_curator;
pub mod workflow_dag;

pub use arena::ArenaPlugin;
pub use btw::BtwPlugin;
pub use deliverables::DeliverablesPlugin;
pub use memory_curator::MemoryCuratorPlugin;
pub use workflow_dag::WorkflowDagPlugin;
