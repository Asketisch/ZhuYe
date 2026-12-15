//! Zhuye Goal —— 目标模式(参考同类 agent 的 `/goal` 设计)。
//!
//! 让 agent 围绕目标持续迭代:每轮 turn 结束自动校验。未完成时生成续作文本,
//! 推进 `steering_queue`,等下一条 `UserInput` 合并;引擎不会自己再开一轮。
//!
//! 校验 = **LLM 自校验为主 + 可选命令**(`update_goal` 自判定 + `VerificationHook` 命令式)。
//!
//! 状态机设计参考 `thread_goals.status`:`active / paused / blocked /
//! budget_limited / complete`,含 **3-strike blocked 规则**(同一
//! blocker 连续 3 个 goal turn 才允许放弃)+ token budget 软停。
//!
//! 续作文本进 `steering_queue`。`submission_loop` 只在下一条 `UserInput`
//! 到达时 `drain_all`,把文本并进那条用户消息。图节点没有为 goal 再开一轮。
//!
//! 模块:
//! - [`state`] —— 状态机 + verdict + turn 记录。
//! - [`verifier`] —— LLM 自校验 + 命令校验。
//! - [`controller`] —— 每轮编排核心(`on_turn_end`)。

/// F35:长程自治(Ralph 循环 + 多目标账本 + 舰队看门狗 + ship gate)。
#[cfg(feature = "experimental")]
pub mod autonomy;
pub mod controller;
pub mod state;
pub mod verifier;

#[cfg(feature = "experimental")]
pub use autonomy::{
    FleetHealth, FleetWatchdog, GoalLedger, Iteration, RalphConfig, RalphLoop, RalphStatus,
    ShipCheck, ShipGate,
};
pub use controller::{GoalController, TurnResult, continuation_to_items};
pub use state::{
    BLOCKED_THRESHOLD, DEFAULT_TOKEN_BUDGET, GoalState, GoalStatus, GoalStopReason, GoalTurnRecord,
    GoalVerdict, NO_PROGRESS_THRESHOLD,
};
pub use verifier::{
    CommandVerifyOutcome, DefaultGoalVerifier, GoalVerifier, GoalVerifyOutput, GoalVerifyRequest,
    VerifyError, run_verify_command, run_verify_command_detailed, verify, verify_with_model,
};
