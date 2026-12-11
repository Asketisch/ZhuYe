//! Goal 运行期共享状态与校验数据传输对象（DTO）。
//!
//! 本模块仅承载纯数据结构（状态枚举、判定结果、单轮校验记录与状态快照），
//! 供引擎状态查询、插件与外部前端共享，确保 `zhuye-core` 无需反向依赖
//! `zhuye-goal` 即可保留 `AgentThread::goal_snapshot` 兼容端口。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 连续阻塞回合阈值（3 次规则）。
pub const BLOCKED_THRESHOLD: u32 = 3;

/// 连续无工具调用且未达标的停滞熔断阈值（3 轮）。
pub const NO_PROGRESS_THRESHOLD: u32 = 3;

/// 默认 token 预算参考常量（当 `token_budget = None` 时不触发预算截断）。
pub const DEFAULT_TOKEN_BUDGET: u64 = 500_000;

/// 目标模式状态枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    /// 活跃状态，agent 正在朝目标工作。
    Active,
    /// 用户暂停（不再自动续作）。
    Paused,
    /// 同一阻塞原因连续到达阈值后标为阻塞，防止无限重试。
    Blocked,
    /// token 预算耗尽，触发软停收敛。
    BudgetLimited,
    /// 目标已验证达成并退出目标模式。
    Complete,
}

impl GoalStatus {
    /// 返回稳定的 snake_case 状态标识文本。
    pub fn as_str(&self) -> &'static str {
        match self {
            GoalStatus::Active => "active",
            GoalStatus::Paused => "paused",
            GoalStatus::Blocked => "blocked",
            GoalStatus::BudgetLimited => "budget_limited",
            GoalStatus::Complete => "complete",
        }
    }

    /// 是否处于不再继续自动推进的终止态。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            GoalStatus::Complete | GoalStatus::Blocked | GoalStatus::BudgetLimited
        )
    }
}

impl std::fmt::Display for GoalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Goal 非正常完成而终止的具体细分原因（供运行时发出错误事件与遥测记录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStopReason {
    /// 累计有效消耗达到显式设置的 `token_budget`。
    BudgetLimited,
    /// 同一阻塞原因连续重复达到 `BLOCKED_THRESHOLD` 轮。
    RepeatedBlocker,
    /// 连续达到 `NO_PROGRESS_THRESHOLD` 轮未执行任何工具且仍未达标，触发停滞熔断。
    NoProgress,
}

/// 目标完成度自校验的判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum GoalVerdict {
    /// 目标已达成 —— 每条需求均有当前直接证据支持。
    Met {
        /// 支持达成的证据摘要列表（每条需求一行）。
        evidence: Vec<String>,
    },
    /// 目标尚未达成 —— 仍有未完成的需求。
    Unmet {
        /// 仍需完成的需求列表。
        remaining: Vec<String>,
    },
    /// 遇到外部阻塞（权限缺失 / 依赖不可用 / 环境故障等）。
    Blocked {
        /// 阻塞原因说明。
        reason: String,
    },
}

impl GoalVerdict {
    /// 是否判定为已达成。
    pub fn is_met(&self) -> bool {
        matches!(self, GoalVerdict::Met { .. })
    }

    /// 是否判定为外部阻塞。
    pub fn is_blocked(&self) -> bool {
        matches!(self, GoalVerdict::Blocked { .. })
    }
}

/// 单轮 goal 校验记录（存历史，供前端展示与遥测记录）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalTurnRecord {
    /// 目标模式下的回合序号（从 1 起算或与控制器口径一致）。
    pub turn_index: u32,
    /// 本轮验真后的状态。
    pub status_after: GoalStatus,
    /// LLM 自校验判定结论。
    pub verdict: GoalVerdict,
    /// 可选验收命令是否通过；未配置校验命令时为 `None`。
    pub command_passed: Option<bool>,
    /// 本轮消耗的 token 数。
    pub tokens_used_this_turn: u64,
    /// 校验时间点（UTC）。
    pub at: DateTime<Utc>,
}

/// 目标模式运行时状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalState {
    /// 当前目标描述文本。
    pub goal: String,
    /// 可选命令行验收命令。
    pub verify_command: Option<String>,
    /// 可选显式 token 预算上限。
    pub token_budget: Option<u64>,
    /// 当前目标执行状态。
    pub status: GoalStatus,
    /// 累计已消耗 token（跨所有 goal turn）。
    pub tokens_used: u64,
    /// 累计 goal turn 数。
    pub turn_count: u32,
    /// 同一阻塞原因连续发生的轮次计数。
    pub consecutive_blocked_turns: u32,
    /// 最近一次触发阻塞的原因文本。
    #[serde(default)]
    pub last_blocker_reason: Option<String>,
    /// 连续无工具进展且未达标的停滞轮次计数。
    #[serde(default)]
    pub consecutive_no_progress_turns: u32,
    /// 目标启动时间（UTC）。
    pub started_at: DateTime<Utc>,
    /// 历轮校验记录列表。
    pub turns: Vec<GoalTurnRecord>,
}

impl GoalState {
    /// 新建处于活跃状态的目标快照。
    pub fn new(
        goal: impl Into<String>,
        verify_command: Option<String>,
        token_budget: Option<u64>,
    ) -> Self {
        Self {
            goal: goal.into(),
            verify_command,
            token_budget,
            status: GoalStatus::Active,
            tokens_used: 0,
            turn_count: 0,
            consecutive_blocked_turns: 0,
            last_blocker_reason: None,
            consecutive_no_progress_turns: 0,
            started_at: Utc::now(),
            turns: Vec::new(),
        }
    }

    /// 连续阻塞是否达到 3-strike 阈值。
    pub fn should_block(&self) -> bool {
        self.consecutive_blocked_turns >= BLOCKED_THRESHOLD
    }

    /// 连续无进展是否达到熔断阈值。
    pub fn should_stop_no_progress(&self) -> bool {
        self.consecutive_no_progress_turns >= NO_PROGRESS_THRESHOLD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_terminal_check() {
        assert!(GoalStatus::Complete.is_terminal());
        assert!(GoalStatus::Blocked.is_terminal());
        assert!(GoalStatus::BudgetLimited.is_terminal());
        assert!(!GoalStatus::Active.is_terminal());
        assert!(!GoalStatus::Paused.is_terminal());
    }

    #[test]
    fn verdict_helpers() {
        assert!(GoalVerdict::Met { evidence: vec![] }.is_met());
        assert!(!GoalVerdict::Unmet { remaining: vec![] }.is_met());
        assert!(GoalVerdict::Blocked { reason: "x".into() }.is_blocked());
    }

    #[test]
    fn new_state_is_active() {
        let s = GoalState::new("test", None, None);
        assert_eq!(s.status, GoalStatus::Active);
        assert_eq!(s.turn_count, 0);
        assert_eq!(s.consecutive_blocked_turns, 0);
    }

    #[test]
    fn should_block_only_after_threshold() {
        let mut s = GoalState::new("test", None, None);
        assert!(!s.should_block());
        s.consecutive_blocked_turns = 2;
        assert!(!s.should_block());
        s.consecutive_blocked_turns = 3;
        assert!(s.should_block());
    }
}
