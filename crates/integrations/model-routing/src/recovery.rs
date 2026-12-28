//! 模型冷却恢复的正证据状态机与故障作用域分离（账号级 vs 单 Agent 回合级）。
//!
//! 设计依据：
//! 1. 仅凭“缺失读数 / 查额度失败 / 查询超时”绝不能解除冷却；必须具备正证据
//!    （成功完成一轮请求、新鲜额度读数低于阈值、明确 reset 时间已过、或人工重置凭据/换 Key）；
//! 2. 将 `AccountWide`（额度耗尽、计费、鉴权失败）与 `SingleAgentTurn`（空答复、瞬时超时、
//!    单次非法请求）分离，防止单个并发 Agent 的偶发故障误伤同账号下的其他 Agent；
//! 3. 无明确 reset 时间时采用指数退避（10m → 20m → 40m → … → 4h），仅在正证据到达后清零。

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 故障影响作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureScope {
    /// 账号级故障（影响共享同一 Provider/凭据的全部 Agent）。
    AccountWide,
    /// 单 Agent 回合级故障（仅对触发失败的 Agent 临时跳过该模型）。
    SingleAgentTurn,
}

/// 解除冷却所需的正证据类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryProof {
    /// 在该模型/凭据上成功完成了一次请求（须晚于冷却登记时刻）。
    CompletedTurn,
    /// 获取到了新鲜的配额使用率读数且低于阈值。
    FreshUsageBelowLimit,
    /// Provider 明确返回的重置时间已经到达（且无更新的满额读数）。
    ResetTimePassed,
    /// 用户主动执行了换 Key、重新登录或手动复位。
    UserActionReset,
}

/// 一次额度查询结果（明确区分“未满额”与“查询失败/缺失/超时”）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UsageReadOutcome {
    Fresh { used_ratio: f64 },
    Missing,
    Failed,
    Timeout,
}

/// 故障原因分类（决定作用域与重试策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingFailureCause {
    QuotaLimit,
    Billing,
    Authentication,
    ModelNotFound,
    RateLimit,
    EmptyAnswer,
    Timeout,
    Network,
    ProviderUnavailable,
    InvalidRequest,
}

impl RoutingFailureCause {
    /// 返回该故障应当施加的作用域。
    pub fn scope(self) -> FailureScope {
        match self {
            Self::QuotaLimit
            | Self::Billing
            | Self::Authentication
            | Self::ModelNotFound
            | Self::RateLimit => FailureScope::AccountWide,
            Self::EmptyAnswer
            | Self::Timeout
            | Self::Network
            | Self::ProviderUnavailable
            | Self::InvalidRequest => FailureScope::SingleAgentTurn,
        }
    }
}

#[derive(Debug, Clone)]
struct HoldRecord {
    hold_until: Instant,
    no_reset_strikes: u32,
    nearly_full_threshold: f64,
    has_provider_reset: bool,
}

/// 正证据驱动的冷却追踪器（分别索引账号级与单 Agent 级冻结项）。
#[derive(Debug, Default)]
pub struct PositiveRecoveryTracker {
    account_holds: HashMap<String, HoldRecord>,
    agent_holds: HashMap<(String, String), HoldRecord>,
}

impl PositiveRecoveryTracker {
    /// 创建空追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 计算无明确重置时间时的指数退避时长（10m、20m、40m、80m、160m，封顶 4h）。
    pub fn exponential_no_reset_delay(strike: u32) -> Duration {
        let shift = strike.saturating_sub(1).min(5);
        let mins = 10u64.saturating_mul(1u64 << shift).min(240);
        Duration::from_secs(mins * 60)
    }

    /// 登记一次故障冻结；`nearly_full_threshold` 默认 `1.0`（对余量 0.3% 即拒单的网关可设 `0.99`）。
    pub fn record_failure(
        &mut self,
        model_spec: &str,
        agent_id: Option<&str>,
        cause: RoutingFailureCause,
        provider_reset: Option<Duration>,
        nearly_full_threshold: f64,
        now: Instant,
    ) -> Duration {
        let threshold = if nearly_full_threshold.is_finite() {
            nearly_full_threshold.clamp(0.5, 1.0)
        } else {
            1.0
        };
        let entry = match cause.scope() {
            FailureScope::AccountWide => self
                .account_holds
                .entry(model_spec.to_string())
                .or_insert(HoldRecord {
                    hold_until: now,
                    no_reset_strikes: 0,
                    nearly_full_threshold: threshold,
                    has_provider_reset: false,
                }),
            FailureScope::SingleAgentTurn => {
                let aid = agent_id.unwrap_or("default").to_string();
                self.agent_holds
                    .entry((aid, model_spec.to_string()))
                    .or_insert(HoldRecord {
                        hold_until: now,
                        no_reset_strikes: 0,
                        nearly_full_threshold: threshold,
                        has_provider_reset: false,
                    })
            }
        };
        entry.nearly_full_threshold = threshold;
        let delay = match provider_reset {
            Some(d) => {
                entry.has_provider_reset = true;
                d
            }
            None => {
                entry.no_reset_strikes = entry.no_reset_strikes.saturating_add(1);
                entry.has_provider_reset = false;
                Self::exponential_no_reset_delay(entry.no_reset_strikes)
            }
        };
        entry.hold_until = now + delay;
        delay
    }

    /// 判断某 Agent 当前是否应跳过指定模型（同时检查账号级与本 Agent 专属冻结）。
    pub fn is_held(&self, model_spec: &str, agent_id: &str, now: Instant) -> bool {
        if let Some(rec) = self.account_holds.get(model_spec)
            && rec.hold_until > now
        {
            return true;
        }
        if let Some(rec) = self
            .agent_holds
            .get(&(agent_id.to_string(), model_spec.to_string()))
            && rec.hold_until > now
        {
            return true;
        }
        false
    }

    /// 评估一次额度查询结果；仅当新鲜读数严格低于阈值时才以正证据解除冻结。
    ///
    /// 防御原因/依据：查询失败、缺失或超时不代表额度恢复，绝不提前放行。
    pub fn observe_usage_read(
        &mut self,
        model_spec: &str,
        outcome: UsageReadOutcome,
    ) -> Option<RecoveryProof> {
        let UsageReadOutcome::Fresh { used_ratio } = outcome else {
            return None;
        };
        let threshold = self
            .account_holds
            .get(model_spec)
            .map_or(1.0, |r| r.nearly_full_threshold);
        if used_ratio.is_finite() && used_ratio < threshold {
            self.account_holds.remove(model_spec);
            return Some(RecoveryProof::FreshUsageBelowLimit);
        }
        None
    }

    /// 依据显式正证据解除冻结并清零退避计数。
    pub fn release_with_proof(
        &mut self,
        model_spec: &str,
        agent_id: Option<&str>,
        proof: RecoveryProof,
        now: Instant,
    ) -> bool {
        let can_release = match proof {
            RecoveryProof::CompletedTurn
            | RecoveryProof::FreshUsageBelowLimit
            | RecoveryProof::UserActionReset => true,
            RecoveryProof::ResetTimePassed => self
                .account_holds
                .get(model_spec)
                .is_some_and(|r| r.has_provider_reset && r.hold_until <= now),
        };
        if !can_release {
            return false;
        }
        let mut removed = false;
        if let Some(aid) = agent_id {
            removed |= self
                .agent_holds
                .remove(&(aid.to_string(), model_spec.to_string()))
                .is_some();
        }
        if agent_id.is_none()
            || proof == RecoveryProof::UserActionReset
            || proof == RecoveryProof::ResetTimePassed
        {
            removed |= self.account_holds.remove(model_spec).is_some();
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_single_agent_failures_and_requires_positive_proof() {
        let mut tracker = PositiveRecoveryTracker::new();
        let t0 = Instant::now();

        // 单 Agent 回合级故障不影响另一个 Agent。
        tracker.record_failure(
            "openai/gpt-5",
            Some("agent-a"),
            RoutingFailureCause::EmptyAnswer,
            None,
            1.0,
            t0,
        );
        assert!(tracker.is_held("openai/gpt-5", "agent-a", t0 + Duration::from_secs(1)));
        assert!(!tracker.is_held("openai/gpt-5", "agent-b", t0 + Duration::from_secs(1)));

        // 账号级额度故障并带 0.99 近满阈值。
        let d1 = tracker.record_failure(
            "google/gemini",
            Some("agent-a"),
            RoutingFailureCause::QuotaLimit,
            None,
            0.99,
            t0,
        );
        assert_eq!(d1, Duration::from_secs(10 * 60));
        let d2 = tracker.record_failure(
            "google/gemini",
            Some("agent-a"),
            RoutingFailureCause::QuotaLimit,
            None,
            0.99,
            t0,
        );
        assert_eq!(d2, Duration::from_secs(20 * 60));

        // 缺失、失败、超时以及 99.7%（≥0.99）读数均不得解除冻结。
        assert_eq!(
            tracker.observe_usage_read("google/gemini", UsageReadOutcome::Missing),
            None
        );
        assert_eq!(
            tracker.observe_usage_read("google/gemini", UsageReadOutcome::Failed),
            None
        );
        assert_eq!(
            tracker.observe_usage_read("google/gemini", UsageReadOutcome::Timeout),
            None
        );
        assert_eq!(
            tracker.observe_usage_read(
                "google/gemini",
                UsageReadOutcome::Fresh { used_ratio: 0.997 }
            ),
            None
        );
        assert!(tracker.is_held("google/gemini", "agent-b", t0 + Duration::from_secs(60)));

        // 新鲜读数 0.85 < 0.99 → 正证据解除冻结。
        assert_eq!(
            tracker.observe_usage_read(
                "google/gemini",
                UsageReadOutcome::Fresh { used_ratio: 0.85 }
            ),
            Some(RecoveryProof::FreshUsageBelowLimit)
        );
        assert!(!tracker.is_held("google/gemini", "agent-b", t0 + Duration::from_secs(60)));
    }
}
