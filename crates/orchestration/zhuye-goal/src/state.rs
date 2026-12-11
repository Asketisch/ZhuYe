//! Goal 状态机与检验数据结构重导出。
//!
//! 数据结构已下沉至 [`zhuye_protocol::goal`] 作为全框架唯一定义，
//! 消除 `zhuye-core` 对本 crate 的依赖并保持所有公开类型与字段兼容。

pub use zhuye_protocol::goal::{
    BLOCKED_THRESHOLD, DEFAULT_TOKEN_BUDGET, GoalState, GoalStatus, GoalStopReason, GoalTurnRecord,
    GoalVerdict, NO_PROGRESS_THRESHOLD,
};
