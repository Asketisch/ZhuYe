//! LLM 错误 → 重试 / failover 动作分类(v1.0 多 provider)。

use std::time::Duration;

use zhuye_llm::LlmError;

/// v1.0 多 Provider 路由:把 LLM 错误分类为「下一步动作」决策。
/// 比 v0.x 的 `classify_retry` 多了 Failover / CooldownAndFailover 两支,
/// 由 `model_call` 据此切换 `ModelRegistry::next_for` 而非同 credential
/// 重试。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // 留作 Phase 3/4 扩展 / 单测用
pub(crate) enum RetryAction {
    /// 同 credential 立即重试(瞬时网络/5xx)。
    RetrySame { delay_ms: u64 },
    /// 切到下一个 credential,无 cooldown。
    Failover,
    /// 把当前 credential 标 cooldown + 切下一个。
    CooldownAndFailover { cooldown: Duration },
    /// v1.12 智能切换:错误体分类出的额度/余额耗尽(402 /
    /// `insufficient_quota` / `RESOURCE_EXHAUSTED` 等)—— 按
    /// `CooldownReason::QuotaExhausted` 长冷却 + 广播 QuotaExhausted
    /// 事件 + 切下一个 credential。与 `CooldownAndFailover` 的差别
    /// 在冷却原因与事件契约(宿主余额 UI / 智能切换依赖此信号)。
    QuotaExhausted { cooldown: Duration },
    /// 不可重试(`Auth` 自身也走 CooldownAndFailover,这条留给
    /// `Cancelled` / `ContextLengthExceeded` / 4xx 客户端错误)。
    GiveUp,
}

/// v1.10 重试退避:base×2^(attempt-1),封顶 10s;`attempt` 从 1 起。
///
/// 自动重试烧满 max_attempts(默认 10)期间,纯固定短退避会在持续性
/// 瞬时错误(SSE 断流 / 网络抖动)下高频空转打爆对端;指数退避让
/// 重试节奏逐步放缓,同时保持首两轮的快速重试体验。
pub(crate) fn retry_backoff_ms(base_ms: u64, attempt: u32) -> u64 {
    // 2^10 = 1024 倍已远超 10s 封顶,移位再大无意义。
    let shift = attempt.saturating_sub(1).min(10);
    base_ms
        .saturating_mul(1u64 << shift)
        .min(RETRY_BACKOFF_CAP_MS)
}

/// 等权随机抖动（equal jitter）：在确定性指数退避 `[75%, 100%]` 区间内打散
/// 重试风暴（anti-thundering-herd），同时保留下界 75% 防止瞬时打满限流窗口。
pub(crate) fn retry_backoff_with_jitter_ms(base_ms: u64, attempt: u32, jitter_seed: u64) -> u64 {
    let cap = retry_backoff_ms(base_ms, attempt);
    if cap <= 4 {
        return cap;
    }
    // splitmix64 一步散列足够均匀，无需引入外部 PRNG 依赖。
    let mut z = jitter_seed ^ (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let quarter = cap / 4;
    let floor = cap - quarter;
    floor + (z % (quarter + 1))
}

/// 根据当前请求/尝试生成非确定性但进程安全的抖动种子。
pub(crate) fn runtime_jitter_seed(attempt: u32) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    nanos ^ (u64::from(attempt) << 16) ^ u64::from(std::process::id())
}

/// 重试退避封顶:10s。
const RETRY_BACKOFF_CAP_MS: u64 = 10_000;

/// 耗尽类错误的默认冷却:1 小时(与 Auth 同级)。错误体不携带窗口
/// 重置时间,取 registry 指数退避的同一封顶 —— 充值/窗口重置前不至于
/// 高频重试打爆已耗尽的凭据,充值后最多 1h 自愈。
const EXHAUSTION_COOLDOWN: Duration = Duration::from_secs(3600);

pub(crate) fn classify_action(
    e: &LlmError,
    default_cooldown_rate_limited: Duration,
) -> RetryAction {
    match e {
        LlmError::Auth => RetryAction::CooldownAndFailover {
            // Auth 不会自愈,1 小时冷却,期间 routing 切到别的 key。
            cooldown: Duration::from_secs(3600),
        },
        LlmError::RateLimited { retry_after_ms } => RetryAction::CooldownAndFailover {
            cooldown: Duration::from_millis(*retry_after_ms).max(default_cooldown_rate_limited),
        },
        LlmError::Overloaded { retry_after_ms } => RetryAction::CooldownAndFailover {
            cooldown: Duration::from_millis(*retry_after_ms),
        },
        // 修复原因/依据：HTTP 408 (Request Timeout) 属瞬态网络/网关超时，原先落入 4xx GiveUp 导致单次抖动直接失败。
        LlmError::Provider { status: 408, .. } => RetryAction::RetrySame { delay_ms: 500 },
        LlmError::Provider { status, .. } if *status >= 500 => RetryAction::CooldownAndFailover {
            cooldown: Duration::from_secs(60),
        },
        LlmError::Http(_) => RetryAction::RetrySame { delay_ms: 1000 },
        LlmError::SseParse(_) | LlmError::Internal(_) => RetryAction::RetrySame { delay_ms: 500 },
        // v1.12 智能切换:4xx(含 provider 把耗尽 429 重映射为 Provider
        // 的场景)先过耗尽分类 —— 余额/配额类错误不是「请求写错了」,
        // 是「这个凭据用完了」,长冷却 + failover 而非终止回合。
        // 覆盖面:DeepSeek 402、聚合站 400 额度不足、provider 重映射的
        // 429(insufficient_quota / RESOURCE_EXHAUSTED / usage_limit)。
        LlmError::Provider { status, message } => {
            match zhuye_llm::classify_exhaustion(*status, message) {
                Some(_) => RetryAction::QuotaExhausted {
                    cooldown: EXHAUSTION_COOLDOWN,
                },
                None => RetryAction::GiveUp,
            }
        }
        // 400 请求体错误同样可能承载计费文案(部分厂商把余额类错误归
        // 400,如 GLM 1113 / 聚合站 额度不足),先过耗尽分类再兜底 GiveUp。
        LlmError::InvalidRequest { message } => {
            match zhuye_llm::classify_exhaustion(400, message) {
                Some(_) => RetryAction::QuotaExhausted {
                    cooldown: EXHAUSTION_COOLDOWN,
                },
                None => RetryAction::GiveUp,
            }
        }
        LlmError::ContextLengthExceeded { .. } | LlmError::Cancelled => RetryAction::GiveUp,
    }
}

#[allow(dead_code)]
pub(crate) fn classify_retry(e: &LlmError) -> (bool, u64) {
    match e {
        LlmError::Http(_) | LlmError::Provider { .. } => (true, 1000),
        LlmError::Overloaded { .. } => (true, 1000),
        LlmError::RateLimited { retry_after_ms } => (true, *retry_after_ms),
        LlmError::Auth
        | LlmError::InvalidRequest { .. }
        | LlmError::ContextLengthExceeded { .. }
        | LlmError::Cancelled
        | LlmError::SseParse(_)
        | LlmError::Internal(_) => (false, 0),
    }
}

/// 抽取 `LlmError` → `RoutingEvent.outcome` 字符串码。
pub(crate) fn outcome_code(e: &LlmError) -> &'static str {
    match e {
        LlmError::Auth => "auth",
        LlmError::RateLimited { .. } => "rate_limited",
        LlmError::Overloaded { .. } => "overloaded",
        LlmError::Provider { status, .. } if *status >= 500 => "provider_5xx",
        // v1.12 智能切换:4xx / 400 请求体命中耗尽词表 → 专码,
        // Routing/TriedCredential 的 reason 由此区分「耗尽」与「请求错」。
        LlmError::Provider { status, message }
            if zhuye_llm::classify_exhaustion(*status, message).is_some() =>
        {
            "quota_exhausted"
        }
        LlmError::InvalidRequest { message }
            if zhuye_llm::classify_exhaustion(400, message).is_some() =>
        {
            "quota_exhausted"
        }
        LlmError::Http(_) => "network",
        LlmError::SseParse(_) => "sse_parse",
        LlmError::Internal(_) => "internal",
        LlmError::Provider { .. } => "provider_4xx",
        LlmError::ContextLengthExceeded { .. } => "context_too_long",
        LlmError::InvalidRequest { .. } => "invalid_request",
        LlmError::Cancelled => "cancelled",
    }
}

pub(crate) fn error_code(e: &LlmError) -> &'static str {
    match e {
        LlmError::Auth => "AUTH_FAILED",
        LlmError::RateLimited { .. } => "RATE_LIMITED",
        LlmError::ContextLengthExceeded { .. } => "CONTEXT_TOO_LONG",
        LlmError::InvalidRequest { .. } => "INVALID_REQUEST",
        LlmError::Provider { .. } => "PROVIDER_ERROR",
        LlmError::Overloaded { .. } => "OVERLOADED",
        LlmError::Http(_) => "NETWORK_ERROR",
        LlmError::SseParse(_) => "SSE_PARSE_ERROR",
        LlmError::Cancelled => "CANCELLED",
        LlmError::Internal(_) => "INTERNAL_ERROR",
    }
}

/// 当单凭据且无跨模型 fallback 时，服务端瞬态故障（5xx、529 Overloaded、408 超时、瞬态 429 限流）
/// 应当走指数退避就地重试（直到耗尽 `max_attempts`），避免第 1 次瞬态抖动就冷却唯一凭据导致立即失败。
/// 注：计费/配额耗尽 429 已在上游映射为 `Provider { status: 429 }`，不会进入本分支。
pub(crate) fn isolated_server_retry_base_ms(e: &LlmError) -> Option<u64> {
    match e {
        LlmError::Provider { status, .. } if *status >= 500 || *status == 408 => Some(1000),
        // 修复原因/依据：E2E 故障矩阵实证单凭据池遇到瞬态 429（含流内 rate_limit/RESOURCE_EXHAUSTED）时，
        // 原先直接冷却唯一凭据并报 ALL_CREDENTIALS_EXHAUSTED，导致忽略 Retry-After 无法自愈。
        LlmError::Overloaded { retry_after_ms } | LlmError::RateLimited { retry_after_ms } => {
            Some((*retry_after_ms).clamp(500, 10_000))
        }
        _ => None,
    }
}

/// 区分可自愈的瞬时故障与终态语义错误（决定是否触发 Provider 级熔断计数）。
pub(crate) fn classify_error_kind(e: &LlmError) -> zhuye_llm::CooldownErrorKind {
    match e {
        LlmError::RateLimited { .. }
        | LlmError::Overloaded { .. }
        | LlmError::Http(_)
        | LlmError::SseParse(_)
        | LlmError::Internal(_) => zhuye_llm::CooldownErrorKind::Transient,
        LlmError::Provider { status, .. } if *status >= 500 || *status == 408 => {
            zhuye_llm::CooldownErrorKind::Transient
        }
        LlmError::Auth
        | LlmError::ContextLengthExceeded { .. }
        | LlmError::InvalidRequest { .. }
        | LlmError::Cancelled
        | LlmError::Provider { .. } => zhuye_llm::CooldownErrorKind::Terminal,
    }
}

/// 根据 LLM 错误构造路由注册表 `CooldownReason`。
pub(crate) fn build_cooldown_reason(e: &LlmError) -> zhuye_llm::CooldownReason {
    match e {
        LlmError::RateLimited { retry_after_ms } => zhuye_llm::CooldownReason::RateLimited {
            retry_after_ms: *retry_after_ms,
        },
        LlmError::Overloaded { .. } => zhuye_llm::CooldownReason::Overloaded,
        LlmError::Provider { status, .. } if *status == 404 => {
            zhuye_llm::CooldownReason::ModelUnavailable { status: *status }
        }
        LlmError::Provider { status, .. } => {
            zhuye_llm::CooldownReason::Provider5xx { status: *status }
        }
        _ => zhuye_llm::CooldownReason::Auth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_retry_matrix() {
        assert!(!classify_retry(&LlmError::Auth).0);
        assert!(
            classify_retry(&LlmError::RateLimited {
                retry_after_ms: 5000
            })
            .0
        );
        assert!(classify_retry(&LlmError::Overloaded { retry_after_ms: 0 }).0);
        assert!(classify_retry(&LlmError::Http("x".into())).0);
        assert!(
            classify_retry(&LlmError::Provider {
                status: 500,
                message: "x".into()
            })
            .0
        );
        assert!(!classify_retry(&LlmError::Cancelled).0);
        assert!(
            !classify_retry(&LlmError::InvalidRequest {
                message: "x".into()
            })
            .0
        );
    }

    #[test]
    fn error_code_covers_all_variants() {
        assert_eq!(error_code(&LlmError::Auth), "AUTH_FAILED");
        assert_eq!(error_code(&LlmError::Cancelled), "CANCELLED");
        assert_eq!(
            error_code(&LlmError::ContextLengthExceeded { used: 0, limit: 0 }),
            "CONTEXT_TOO_LONG"
        );
    }

    #[test]
    fn retry_backoff_is_exponential_and_capped() {
        // 指数增长:500ms 基数 → 500 / 1000 / 2000 / 4000 …
        assert_eq!(retry_backoff_ms(500, 1), 500);
        assert_eq!(retry_backoff_ms(500, 2), 1_000);
        assert_eq!(retry_backoff_ms(500, 3), 2_000);
        assert_eq!(retry_backoff_ms(500, 4), 4_000);
        // 封顶 10s,此后不再增长。
        assert_eq!(retry_backoff_ms(500, 6), 10_000);
        assert_eq!(retry_backoff_ms(500, 20), 10_000);
        // 饱和保护:大基数 × 大位移不回绕。
        assert_eq!(retry_backoff_ms(u64::MAX, 20), 10_000);
    }

    // ── v1.12 智能切换:耗尽分类 ────────────────────────────────────────

    /// 4xx 余额/配额类错误 → QuotaExhausted(长冷却 + failover),不再
    /// GiveUp 终止回合。
    #[test]
    fn exhaustion_4xx_classifies_quota_exhausted() {
        // DeepSeek 402 insufficient_balance。
        assert_eq!(
            classify_action(
                &LlmError::Provider {
                    status: 402,
                    message: r#"{"error":{"code":"insufficient_balance"}}"#.into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::QuotaExhausted {
                cooldown: EXHAUSTION_COOLDOWN
            }
        );
        // 聚合站 400 中文额度文案(InvalidRequest 承载)。
        assert_eq!(
            classify_action(
                &LlmError::InvalidRequest {
                    message: "套餐额度已用完".into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::QuotaExhausted {
                cooldown: EXHAUSTION_COOLDOWN
            }
        );
        // provider 重映射的 429 耗尽(OpenAI insufficient_quota)。
        assert_eq!(
            classify_action(
                &LlmError::Provider {
                    status: 429,
                    message: "You exceeded your current quota".into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::QuotaExhausted {
                cooldown: EXHAUSTION_COOLDOWN
            }
        );
    }

    /// 非 4xx 请求错误维持 GiveUp(请求写错重试无益)。
    #[test]
    fn plain_4xx_still_gives_up() {
        assert_eq!(
            classify_action(
                &LlmError::Provider {
                    status: 400,
                    message: "invalid parameter: temperature".into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::GiveUp
        );
        assert_eq!(
            classify_action(
                &LlmError::InvalidRequest {
                    message: "model not found".into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::GiveUp
        );
        // 5xx 维持 CooldownAndFailover(60s 短冷却),不走耗尽。
        assert_eq!(
            classify_action(
                &LlmError::Provider {
                    status: 500,
                    message: "余额不足".into()
                },
                Duration::from_secs(60)
            ),
            RetryAction::CooldownAndFailover {
                cooldown: Duration::from_secs(60)
            }
        );
    }

    /// 真正的 RateLimited(带 Retry-After、无耗尽文案)维持短冷却语义。
    #[test]
    fn rate_limited_path_unchanged() {
        assert_eq!(
            classify_action(
                &LlmError::RateLimited {
                    retry_after_ms: 5_000
                },
                Duration::from_secs(60)
            ),
            RetryAction::CooldownAndFailover {
                cooldown: Duration::from_secs(60)
            }
        );
    }

    /// 耗尽错误的 outcome 码带 quota_exhausted 专码(事件 reason 用)。
    #[test]
    fn exhaustion_outcome_code() {
        assert_eq!(
            outcome_code(&LlmError::Provider {
                status: 402,
                message: "Insufficient Balance".into()
            }),
            "quota_exhausted"
        );
        assert_eq!(
            outcome_code(&LlmError::Provider {
                status: 400,
                message: "invalid parameter".into()
            }),
            "provider_4xx"
        );
    }

    #[test]
    fn terminal_vs_transient_error_classification() {
        assert_eq!(
            classify_error_kind(&LlmError::Http("reset".into())),
            zhuye_llm::CooldownErrorKind::Transient
        );
        assert_eq!(
            classify_error_kind(&LlmError::RateLimited {
                retry_after_ms: 100
            }),
            zhuye_llm::CooldownErrorKind::Transient
        );
        assert_eq!(
            classify_error_kind(&LlmError::Auth),
            zhuye_llm::CooldownErrorKind::Terminal
        );
        assert_eq!(
            classify_error_kind(&LlmError::ContextLengthExceeded {
                used: 100,
                limit: 50
            }),
            zhuye_llm::CooldownErrorKind::Terminal
        );
        assert_eq!(
            build_cooldown_reason(&LlmError::Provider {
                status: 404,
                message: "model not found".into()
            }),
            zhuye_llm::CooldownReason::ModelUnavailable { status: 404 }
        );
    }

    /// 单凭据且无 fallback 时：5xx 与 Overloaded 走就地退避重试，限流/鉴权/4xx 保持不拦截。
    #[test]
    fn isolated_server_retry_base_ms_matches_5xx_and_overloaded() {
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Provider {
                status: 502,
                message: "bad gateway".into()
            }),
            Some(1000)
        );
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Provider {
                status: 504,
                message: "gateway timeout".into()
            }),
            Some(1000)
        );
        // Overloaded 尊重服务端建议间隔并钳制在 500ms..=10_000ms。
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Overloaded { retry_after_ms: 0 }),
            Some(500)
        );
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Overloaded {
                retry_after_ms: 2_500
            }),
            Some(2_500)
        );
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Overloaded {
                retry_after_ms: 60_000
            }),
            Some(10_000)
        );
        // 修复原因/依据：瞬态 429 与 HTTP 408 纳入单凭据原地退避重试；鉴权 / 402 耗尽 / SSE 解析仍不走该分支。
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::RateLimited {
                retry_after_ms: 1_000
            }),
            Some(1_000)
        );
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Provider {
                status: 408,
                message: "request timeout".into(),
            }),
            Some(1_000)
        );
        assert_eq!(
            classify_action(
                &LlmError::Provider {
                    status: 408,
                    message: "timeout".into(),
                },
                Duration::from_secs(1),
            ),
            RetryAction::RetrySame { delay_ms: 500 }
        );
        assert_eq!(isolated_server_retry_base_ms(&LlmError::Auth), None);
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::Provider {
                status: 402,
                message: "insufficient_balance".into()
            }),
            None
        );
        assert_eq!(
            isolated_server_retry_base_ms(&LlmError::SseParse("eof".into())),
            None
        );
    }

    #[test]
    fn jitter_backoff_stays_in_75_to_100_percent_band_and_varies_with_seed() {
        let cap = retry_backoff_ms(1_000, 3);
        assert_eq!(cap, 4_000);
        let mut seen = std::collections::HashSet::new();
        for seed in 0..16u64 {
            let v = retry_backoff_with_jitter_ms(1_000, 3, seed);
            assert!(
                (3_000..=4_000).contains(&v),
                "jitter {v} 应落在 [3000, 4000] 内"
            );
            seen.insert(v);
        }
        assert!(seen.len() >= 4, "不同 seed 应产出抖动差异: {seen:?}");
    }
}
