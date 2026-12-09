//! Provider 级三态熔断器（`Closed` / `Open` / `HalfOpen`）。
//!
//! 将全站点连续瞬时故障（5xx / 529 Overloaded / 网络超时 / 限流风暴）与单凭据/单模型故障隔离：
//! - 仅对瞬时故障推进失败计数，达到 `failure_threshold` 后切换至 [`CircuitState::Open`]；
//! - `Auth`、`ContextLengthExceeded`、4xx 请求错误与单模型 404 属于终态语义错误，绝不触发整组 Provider 熔断；
//! - `Open` 超时到期后自动进入 [`CircuitState::HalfOpen`] 允许单次探测；成功恢复至 `Closed`，失败立即重开并指数退避。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// 熔断器三态枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    /// 正常关闭态：放行请求并统计连续瞬时故障次数。
    Closed,
    /// 熔断开启态：在冷却窗口结束前直接拒绝该 Provider 请求（快速失败/触发跨组降级）。
    Open,
    /// 半开探测态：冷却窗口已到，允许探测请求验证 Provider 是否恢复。
    HalfOpen,
}

/// 熔断器可调参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    /// 触发熔断开启所需的连续瞬时故障次数阈值（默认 5 次）。
    pub failure_threshold: u32,
    /// 首次熔断开启的基础冷却时长（默认 30 秒）。
    pub base_open_duration: Duration,
    /// 连续重开后指数退避的封顶时长（默认 10 分钟）。
    pub max_open_duration: Duration,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            base_open_duration: Duration::from_secs(30),
            max_open_duration: Duration::from_secs(600),
        }
    }
}

/// 供诊断接口与桌面监控面板消费的单个 Provider 熔断器只读快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerSnapshot {
    pub provider: String,
    pub state: CircuitState,
    pub consecutive_failures: u32,
    pub open_count: u32,
    /// 若当前处于 `Open` 状态，距离进入 `HalfOpen` 探测还需等待的毫秒数。
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone)]
enum InternalCircuit {
    Closed {
        consecutive_failures: u32,
    },
    Open {
        opened_at: Instant,
        open_duration: Duration,
        open_count: u32,
    },
}

impl Default for InternalCircuit {
    fn default() -> Self {
        Self::Closed {
            consecutive_failures: 0,
        }
    }
}

/// 按 Provider 隔离的三态熔断器注册表。
pub struct ProviderCircuitRegistry {
    config: CircuitBreakerConfig,
    states: RwLock<HashMap<String, InternalCircuit>>,
}

impl Default for ProviderCircuitRegistry {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl ProviderCircuitRegistry {
    /// 按给定配置构建熔断器注册表。
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config: CircuitBreakerConfig {
                failure_threshold: config.failure_threshold.max(1),
                base_open_duration: config.base_open_duration.max(Duration::from_millis(1)),
                max_open_duration: config
                    .max_open_duration
                    .max(config.base_open_duration)
                    .max(Duration::from_millis(1)),
            },
            states: RwLock::new(HashMap::new()),
        }
    }

    /// 返回给定 Provider 当前在 `now` 时刻的有效状态（`Open` 到期即表现为 `HalfOpen`）。
    pub fn effective_state(&self, provider: &str, now: Instant) -> CircuitState {
        let guard = self.states.read();
        match guard.get(provider) {
            None | Some(InternalCircuit::Closed { .. }) => CircuitState::Closed,
            Some(InternalCircuit::Open {
                opened_at,
                open_duration,
                ..
            }) => {
                if now.saturating_duration_since(*opened_at) >= *open_duration {
                    CircuitState::HalfOpen
                } else {
                    CircuitState::Open
                }
            }
        }
    }

    /// 检查 `now` 时刻是否允许向 `provider` 发起派位请求（仅 `Open` 且未到期返回 `false`）。
    pub fn allow_request(&self, provider: &str, now: Instant) -> bool {
        self.effective_state(provider, now) != CircuitState::Open
    }

    /// 记录一次成功调用：立即将 `Closed` / `Open` / `HalfOpen` 复位为健康关闭态。
    pub fn record_success(&self, provider: &str) {
        self.states.write().insert(
            provider.to_string(),
            InternalCircuit::Closed {
                consecutive_failures: 0,
            },
        );
    }

    /// 记录一次 Provider 级瞬时故障；达到阈值或半开探测失败时转入 `Open` 并指数退避。
    pub fn record_transient_failure(&self, provider: &str, now: Instant) -> CircuitState {
        let mut states = self.states.write();
        let entry = states.entry(provider.to_string()).or_default();
        match entry {
            InternalCircuit::Closed {
                consecutive_failures,
            } => {
                *consecutive_failures = consecutive_failures.saturating_add(1);
                if *consecutive_failures >= self.config.failure_threshold {
                    *entry = InternalCircuit::Open {
                        opened_at: now,
                        open_duration: self.config.base_open_duration,
                        open_count: 1,
                    };
                    CircuitState::Open
                } else {
                    CircuitState::Closed
                }
            }
            InternalCircuit::Open {
                opened_at,
                open_duration,
                open_count,
            } => {
                // 若已越过开放窗口处于半开探测，失败立即按指数退避重开并加倍窗口；仍在 Open 内则不重复放大。
                if now.saturating_duration_since(*opened_at) >= *open_duration {
                    let next_count = open_count.saturating_add(1);
                    let shift = next_count.saturating_sub(1).min(8);
                    let next_dur = self
                        .config
                        .base_open_duration
                        .saturating_mul(1u32 << shift)
                        .min(self.config.max_open_duration);
                    *entry = InternalCircuit::Open {
                        opened_at: now,
                        open_duration: next_dur,
                        open_count: next_count,
                    };
                }
                CircuitState::Open
            }
        }
    }

    /// 终态语义错误（如 Auth / 404 模型不存在 / ContextLengthExceeded）不累加 Provider 熔断计数器。
    pub fn record_terminal_error(&self, _provider: &str) {}

    /// 显式重置指定 Provider 的熔断器（例如用户补充/更换凭据或手动恢复）。
    pub fn reset(&self, provider: &str) {
        self.states.write().remove(provider);
    }

    /// 返回单个 Provider 的只读诊断快照。
    pub fn snapshot(&self, provider: &str, now: Instant) -> CircuitBreakerSnapshot {
        let guard = self.states.read();
        snapshot_from_entry(provider, guard.get(provider), now)
    }

    /// 列出全部已记录 Provider 的熔断器快照（按 provider 名排序）。
    pub fn all_snapshots(&self, now: Instant) -> Vec<CircuitBreakerSnapshot> {
        let guard = self.states.read();
        let mut out: Vec<CircuitBreakerSnapshot> = guard
            .iter()
            .map(|(provider, entry)| snapshot_from_entry(provider, Some(entry), now))
            .collect();
        out.sort_by(|a, b| a.provider.cmp(&b.provider));
        out
    }
}

fn snapshot_from_entry(
    provider: &str,
    entry: Option<&InternalCircuit>,
    now: Instant,
) -> CircuitBreakerSnapshot {
    match entry {
        None => CircuitBreakerSnapshot {
            provider: provider.to_string(),
            state: CircuitState::Closed,
            consecutive_failures: 0,
            open_count: 0,
            retry_after_ms: None,
        },
        Some(InternalCircuit::Closed {
            consecutive_failures,
        }) => CircuitBreakerSnapshot {
            provider: provider.to_string(),
            state: CircuitState::Closed,
            consecutive_failures: *consecutive_failures,
            open_count: 0,
            retry_after_ms: None,
        },
        Some(InternalCircuit::Open {
            opened_at,
            open_duration,
            open_count,
        }) => {
            let elapsed = now.saturating_duration_since(*opened_at);
            if elapsed >= *open_duration {
                CircuitBreakerSnapshot {
                    provider: provider.to_string(),
                    state: CircuitState::HalfOpen,
                    consecutive_failures: 0,
                    open_count: *open_count,
                    retry_after_ms: None,
                }
            } else {
                let rem = open_duration.saturating_sub(elapsed);
                CircuitBreakerSnapshot {
                    provider: provider.to_string(),
                    state: CircuitState::Open,
                    consecutive_failures: 0,
                    open_count: *open_count,
                    retry_after_ms: Some(rem.as_millis() as u64),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_open_half_open_closed_and_terminal_isolation() {
        let reg = ProviderCircuitRegistry::new(CircuitBreakerConfig {
            failure_threshold: 2,
            base_open_duration: Duration::from_secs(10),
            max_open_duration: Duration::from_secs(60),
        });
        let t0 = Instant::now();

        // 终态错误不会触发熔断计数。
        reg.record_terminal_error("provider-a");
        reg.record_terminal_error("provider-a");
        reg.record_terminal_error("provider-a");
        assert_eq!(reg.effective_state("provider-a", t0), CircuitState::Closed);
        assert!(reg.allow_request("provider-a", t0));

        // 连续 2 次瞬时故障 → Open。
        assert_eq!(
            reg.record_transient_failure("provider-a", t0),
            CircuitState::Closed
        );
        assert_eq!(
            reg.record_transient_failure("provider-a", t0),
            CircuitState::Open
        );
        assert!(!reg.allow_request("provider-a", t0 + Duration::from_secs(5)));

        // 超时到期 → HalfOpen 放行探测。
        let t_half = t0 + Duration::from_secs(10);
        assert_eq!(
            reg.effective_state("provider-a", t_half),
            CircuitState::HalfOpen
        );
        assert!(reg.allow_request("provider-a", t_half));

        // 半开探测失败 → 指数退避重开（20s）。
        assert_eq!(
            reg.record_transient_failure("provider-a", t_half),
            CircuitState::Open
        );
        assert!(!reg.allow_request("provider-a", t_half + Duration::from_secs(15)));
        let t_half2 = t_half + Duration::from_secs(20);
        assert_eq!(
            reg.effective_state("provider-a", t_half2),
            CircuitState::HalfOpen
        );

        // 半开探测成功 → 彻底恢复 Closed。
        reg.record_success("provider-a");
        assert_eq!(
            reg.effective_state("provider-a", t_half2),
            CircuitState::Closed
        );
        assert_eq!(reg.snapshot("provider-a", t_half2).consecutive_failures, 0);
    }
}
