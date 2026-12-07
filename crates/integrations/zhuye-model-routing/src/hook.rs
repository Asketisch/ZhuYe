//! `ModelRoutingHook`:实现模型调用前选模(`BeforeModelCall`)、凭据池耗尽降级
//! (`OnModelPoolExhausted`) 与调用后配额统计冷却(`AfterModelCall`)。

use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use parking_lot::Mutex;
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind, QuotaExhaustedNotice};
use zhuye_llm::routing::{ComplexitySignals, ModelTier, TierRouter};
use zhuye_llm::{SharedModelRegistry, SharedQuotaTracker};

use crate::config::ModelRoutingConfig;

/// 核心模型路由钩子:把原本分散在 `zhuye-core::model_call` 中的选模与降级逻辑收敛到此插件实现。
pub struct ModelRoutingHook {
    config: ModelRoutingConfig,
    registry: Option<SharedModelRegistry>,
    quota_tracker: Option<SharedQuotaTracker>,
    /// 会话级有状态分级路由器:维护当前档位与 `downgrade_streak` 迟滞计数器。
    tier_router: Mutex<TierRouter>,
    /// 最近连续模型调用失败计数(在 `OnModelPoolExhausted` 递增,`AfterModelCall` 成功后归零)。
    consecutive_failures: AtomicU32,
}

impl ModelRoutingHook {
    /// 构造路由钩子实例。
    pub fn new(
        config: ModelRoutingConfig,
        registry: Option<SharedModelRegistry>,
        quota_tracker: Option<SharedQuotaTracker>,
    ) -> Self {
        let initial_tier = if config.tiers.spec_for(ModelTier::Standard).is_some() {
            ModelTier::Standard
        } else if config.tiers.spec_for(ModelTier::Flagship).is_some() {
            ModelTier::Flagship
        } else {
            ModelTier::Cheap
        };
        let hysteresis = config.hysteresis.max(1);
        Self {
            config,
            registry,
            quota_tracker,
            tier_router: Mutex::new(TierRouter::new(initial_tier, hysteresis)),
            consecutive_failures: AtomicU32::new(0),
        }
    }

    /// 供状态查询/测试查看当前 `TierRouter` 所处档位。
    pub fn current_tier(&self) -> ModelTier {
        self.tier_router.lock().current()
    }

    async fn handle_before_model_call(
        &self,
        model_spec: &str,
        effort: zhuye_protocol::ReasoningEffortMirror,
        iteration: u32,
        last_user_text: &str,
        needs_tools: bool,
        recent_failures: u32,
    ) -> HookDecision {
        // 优先级 1:显式思考档位 → 模型映射([routing.main.complexity] / [plugins.config.model-routing.complexity])。
        if let Some(routed) = self.config.complexity.get(&effort) {
            let routed = routed.trim();
            if !routed.is_empty() && routed != model_spec {
                return HookDecision::SwitchModel {
                    model_spec: routed.to_string(),
                    effort: None,
                    reason: format!("complexity_route:{effort:?}"),
                };
            }
            if !routed.is_empty() {
                // 已命中显式 effort 映射且等于当前模型 → 保持不变,不再被启发式改走。
                return HookDecision::Allow;
            }
        }

        // 优先级 2:启用了 `auto_tier` 且配置了 `tiers` 时走有状态 `TierRouter`。
        if !self.config.tier_routing_active() {
            return HookDecision::Allow;
        }

        let failures = recent_failures.max(self.consecutive_failures.load(Ordering::Relaxed));
        let (target_tier, decision_reason) = {
            let mut router = self.tier_router.lock();
            if iteration == 0 || failures > 0 {
                let mut signals = ComplexitySignals::from_prompt(last_user_text, needs_tools);
                signals.recent_failures = failures;
                let decision = router.route(&signals);
                (decision.tier, decision.reason)
            } else {
                // 同一 turn 的工具续跑(iteration > 0 且无新失败):沿用本轮选定的档位,
                // 避免连续工具调用误推进 downgrade_streak 并保持 prompt cache 稳定。
                (router.current(), "keep_turn_tier".to_string())
            }
        };

        if let Some(target_spec) = self.config.tiers.spec_for(target_tier)
            && target_spec != model_spec
        {
            // 若挂载了 registry,仅当目标池存在可用凭据时才切模,否则保留当前可用模型。
            if let Some(reg) = &self.registry
                && reg.next_for(target_spec, &[]).is_none()
            {
                return HookDecision::Allow;
            }
            return HookDecision::SwitchModel {
                model_spec: target_spec.to_string(),
                effort: None,
                reason: format!("tier:{}:{decision_reason}", target_tier.as_str()),
            };
        }

        HookDecision::Allow
    }

    fn handle_pool_exhausted(&self, tried_specs: &[String]) -> HookDecision {
        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);

        for raw in &self.config.fallbacks {
            let fb = raw.trim();
            if fb.is_empty() || tried_specs.iter().any(|s| s == fb) {
                continue;
            }
            if let Some(reg) = &self.registry
                && reg.next_for(fb, &[]).is_none()
            {
                continue;
            }
            return HookDecision::SwitchModel {
                model_spec: fb.to_string(),
                effort: None,
                reason: "all_credentials_exhausted".to_string(),
            };
        }

        HookDecision::Allow
    }

    async fn handle_after_model_call(
        &self,
        model_spec: &str,
        credential_label: &str,
        usage: &zhuye_protocol::TokenUsage,
    ) -> HookDecision {
        // 本次流式响应成功结束 → 重置连续失败计数。
        self.consecutive_failures.store(0, Ordering::Relaxed);

        let Some(tracker) = &self.quota_tracker else {
            return HookDecision::Allow;
        };
        let pool_name = model_spec.split_once('/').map_or(model_spec, |(p, _)| p);
        // 修复原因/依据：此前此处直接在 LLM 结束热路径同步 await `check_via_api()` 发起 HTTP
        // 请求，且忽略 `!snapshot.success`（导致失败快照屏蔽本地统计）并把无重置时间的钱包凭据
        // `duration_ms` 压成 `1ms` / `max_tokens: 0`。统一收归 `QuotaTracker::record_usage_and_evaluate`
        // 做非阻塞评估 + 后台节流刷新。
        let Some(decision) = tracker.record_usage_and_evaluate(
            pool_name,
            credential_label,
            usage.total_tokens as u64,
        ) else {
            return HookDecision::Allow;
        };
        let duration_ms = u64::try_from(decision.duration.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);

        HookDecision::CooldownCredential {
            provider: pool_name.to_string(),
            label: credential_label.to_string(),
            duration_ms,
            reason: "quota_exhausted".to_string(),
            quota_notice: Some(QuotaExhaustedNotice {
                used_tokens: decision.used_tokens,
                max_tokens: decision.max_tokens,
                window_ends_secs: decision.window_ends_secs,
            }),
        }
    }
}

#[async_trait]
impl Hook for ModelRoutingHook {
    fn name(&self) -> &str {
        "model-routing:router"
    }

    fn description(&self) -> &str {
        "TierRouter heuristic tiering, effort complexity routes, cross-model fallbacks, and quota cooldown"
    }

    fn events(&self) -> &[HookEventKind] {
        &[
            HookEventKind::BeforeModelCall,
            HookEventKind::OnModelPoolExhausted,
            HookEventKind::AfterModelCall,
        ]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        match event {
            HookEvent::BeforeModelCall {
                model_spec,
                effort,
                iteration,
                last_user_text,
                needs_tools,
                recent_failures,
                ..
            } => Ok(self
                .handle_before_model_call(
                    model_spec,
                    *effort,
                    *iteration,
                    last_user_text,
                    *needs_tools,
                    *recent_failures,
                )
                .await),
            HookEvent::OnModelPoolExhausted { tried_specs, .. } => {
                Ok(self.handle_pool_exhausted(tried_specs))
            }
            HookEvent::AfterModelCall {
                model_spec,
                credential_label,
                usage,
                ..
            } => Ok(self
                .handle_after_model_call(model_spec, credential_label, usage)
                .await),
            _ => Ok(HookDecision::Allow),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use zhuye_hooks::HookContext;
    use zhuye_llm::QuotaConfig;
    use zhuye_llm::QuotaTracker;
    use zhuye_protocol::{PermissionMode, ReasoningEffortMirror, ThreadId, TokenUsage, TurnId};

    use crate::config::TierBindingsConfig;

    fn test_ctx() -> HookContext {
        HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp"),
            permission_mode: PermissionMode::Auto,
            approval_policy: None,
        }
    }

    #[tokio::test]
    async fn effort_complexity_map_switches_model() {
        let mut cfg = ModelRoutingConfig::default();
        cfg.complexity.insert(
            ReasoningEffortMirror::High,
            "anthropic/claude-opus-4".into(),
        );
        let hook = ModelRoutingHook::new(cfg, None, None);

        let dec = hook
            .handle(&HookEvent::BeforeModelCall {
                model_spec: "openai/gpt-4o".into(),
                effort: ReasoningEffortMirror::High,
                iteration: 0,
                prompt_chars: 100,
                last_user_text: "fix typo".into(),
                needs_tools: false,
                recent_failures: 0,
                ctx: test_ctx(),
            })
            .await
            .unwrap();

        match dec {
            HookDecision::SwitchModel { model_spec, .. } => {
                assert_eq!(model_spec, "anthropic/claude-opus-4");
            }
            other => panic!("期望 SwitchModel,实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn tier_router_upgrades_immediately_and_downgrades_with_hysteresis() {
        let cfg = ModelRoutingConfig {
            auto_tier: Some(true),
            hysteresis: 2,
            tiers: TierBindingsConfig {
                cheap: Some("openai/gpt-4o-mini".into()),
                standard: Some("openai/gpt-5".into()),
                flagship: Some("anthropic/claude-opus-4".into()),
            },
            ..Default::default()
        };
        let hook = ModelRoutingHook::new(cfg, None, None);

        // 1. 架构重构词 → 立即升至 flagship。
        let d1 = hook
            .handle(&HookEvent::BeforeModelCall {
                model_spec: "openai/gpt-5".into(),
                effort: ReasoningEffortMirror::Medium,
                iteration: 0,
                prompt_chars: 20_000,
                last_user_text: "请帮我重构整个模块架构".into(),
                needs_tools: true,
                recent_failures: 0,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(
            d1,
            HookDecision::SwitchModel { ref model_spec, .. } if model_spec == "anthropic/claude-opus-4"
        ));
        assert_eq!(hook.current_tier(), ModelTier::Flagship);

        // 2. 第 1 轮轻任务:受 hysteresis=2 保护仍留在 flagship。
        let d2 = hook
            .handle(&HookEvent::BeforeModelCall {
                model_spec: "anthropic/claude-opus-4".into(),
                effort: ReasoningEffortMirror::Medium,
                iteration: 0,
                prompt_chars: 15_000,
                last_user_text: "fix typo".into(),
                needs_tools: false,
                recent_failures: 0,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(d2, HookDecision::Allow));
        assert_eq!(hook.current_tier(), ModelTier::Flagship);

        // 3. 第 2 轮连续轻任务:触发降档回 cheap。
        let d3 = hook
            .handle(&HookEvent::BeforeModelCall {
                model_spec: "anthropic/claude-opus-4".into(),
                effort: ReasoningEffortMirror::Medium,
                iteration: 0,
                prompt_chars: 15_000,
                last_user_text: "format file".into(),
                needs_tools: false,
                recent_failures: 0,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(
            d3,
            HookDecision::SwitchModel { ref model_spec, .. } if model_spec == "openai/gpt-4o-mini"
        ));
        assert_eq!(hook.current_tier(), ModelTier::Cheap);
    }

    #[tokio::test]
    async fn pool_exhausted_picks_first_untried_fallback_without_loop() {
        let cfg = ModelRoutingConfig {
            fallbacks: vec![
                "openai/gpt-5".into(),
                "anthropic/claude-sonnet-4".into(),
                "deepseek/deepseek-chat".into(),
            ],
            ..Default::default()
        };
        let hook = ModelRoutingHook::new(cfg, None, None);

        let d = hook
            .handle(&HookEvent::OnModelPoolExhausted {
                current_spec: "openai/gpt-5".into(),
                role: "main".into(),
                attempt: 1,
                tried_specs: vec!["openai/gpt-5".into()],
                last_error_code: Some("rate_limited".into()),
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(
            d,
            HookDecision::SwitchModel { ref model_spec, .. } if model_spec == "anthropic/claude-sonnet-4"
        ));

        // 全部都试过后不再返回切换,交由核心结束并报 ALL_CREDENTIALS_EXHAUSTED。
        let exhausted = hook
            .handle(&HookEvent::OnModelPoolExhausted {
                current_spec: "deepseek/deepseek-chat".into(),
                role: "main".into(),
                attempt: 3,
                tried_specs: vec![
                    "openai/gpt-5".into(),
                    "anthropic/claude-sonnet-4".into(),
                    "deepseek/deepseek-chat".into(),
                ],
                last_error_code: None,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(exhausted, HookDecision::Allow));
    }

    #[tokio::test]
    async fn after_model_call_emits_cooldown_when_quota_exhausted() {
        let tracker = Arc::new(QuotaTracker::new());
        tracker.register(
            "openai",
            "primary",
            QuotaConfig {
                window_secs: 600,
                max_tokens: 100,
                check_via: None,
            },
        );
        let hook = ModelRoutingHook::new(ModelRoutingConfig::default(), None, Some(tracker));

        let ok_decision = hook
            .handle(&HookEvent::AfterModelCall {
                model_spec: "openai/gpt-5".into(),
                provider: "openai".into(),
                credential_label: "primary".into(),
                usage: TokenUsage {
                    total_tokens: 40,
                    ..Default::default()
                },
                truncated: false,
                has_tool_calls: false,
                elapsed_ms: 50,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        assert!(matches!(ok_decision, HookDecision::Allow));

        let cd_decision = hook
            .handle(&HookEvent::AfterModelCall {
                model_spec: "openai/gpt-5".into(),
                provider: "openai".into(),
                credential_label: "primary".into(),
                usage: TokenUsage {
                    total_tokens: 80,
                    ..Default::default()
                },
                truncated: false,
                has_tool_calls: false,
                elapsed_ms: 50,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        match cd_decision {
            HookDecision::CooldownCredential {
                provider,
                label,
                duration_ms,
                quota_notice,
                ..
            } => {
                assert_eq!(provider, "openai");
                assert_eq!(label, "primary");
                assert!(duration_ms > 0);
                assert_eq!(
                    quota_notice.as_ref().map(|n| (n.used_tokens, n.max_tokens)),
                    Some((120, 100))
                );
            }
            other => panic!("期望 CooldownCredential,实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn cached_wallet_exhaustion_uses_hour_cooldown_and_failed_snapshot_falls_back() {
        let tracker = Arc::new(QuotaTracker::new());
        // 钱包凭据：window_secs=0, max_tokens=0，由缓存 API 余额判定。
        tracker.register(
            "deepseek",
            "wallet",
            QuotaConfig {
                window_secs: 0,
                max_tokens: 0,
                check_via: Some(zhuye_llm::QuotaSource::Deepseek),
            },
        );
        // 失败快照不得覆盖/进入有效判定缓存。
        tracker.record_snapshot(
            "deepseek",
            "wallet",
            zhuye_llm::QuotaSnapshot {
                success: false,
                error: Some("401".into()),
                utilization: None,
                resets_at: None,
                remaining_tokens: None,
                max_tokens: None,
                balance: None,
                currency: None,
            },
        );
        tracker.record_snapshot(
            "deepseek",
            "wallet",
            zhuye_llm::QuotaSnapshot {
                success: true,
                error: None,
                utilization: None,
                resets_at: None,
                remaining_tokens: None,
                max_tokens: None,
                balance: Some(0.0),
                currency: Some("USD".into()),
            },
        );
        let hook = ModelRoutingHook::new(ModelRoutingConfig::default(), None, Some(tracker));
        let dec = hook
            .handle(&HookEvent::AfterModelCall {
                model_spec: "deepseek/deepseek-chat".into(),
                provider: "deepseek".into(),
                credential_label: "wallet".into(),
                usage: TokenUsage {
                    total_tokens: 10,
                    ..Default::default()
                },
                truncated: false,
                has_tool_calls: false,
                elapsed_ms: 10,
                ctx: test_ctx(),
            })
            .await
            .unwrap();
        match dec {
            HookDecision::CooldownCredential { duration_ms, .. } => {
                assert_eq!(duration_ms, 3_600_000, "钱包类无 resets_at 不得退化为 1ms");
            }
            other => panic!("期望 1h 冷却，实际 {other:?}"),
        }
    }
}
