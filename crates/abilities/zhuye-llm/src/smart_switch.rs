//! 智能切换编排器(v1.12 smart-switch 门控型 bundled 插件的能力本体)。
//!
//! 形态:门控型(goal-queue / web-search 先例)—— 能力本体留在引擎
//! crate(`zhuye-llm`),注册与否由插件启用状态决定
//! (`zhuye_plugin::bundled_plugin_enabled("smart-switch", …)`,默认开,
//! 见 `plugins/smart-switch/` 门控目录)。
//!
//! 职责边界(与引擎既有机制的分工):
//! - **凭据冷却的登记与消费**(`mark_cooldown` → `next_for` 跳过 →
//!   spec 链切 fallback 组)由 `zhuye-core` model_call 已有;本模块
//!   **不重复**请求级切换;
//! - 本模块补的是**主动面**:周期轮询厂商余额/套餐 API ——
//!   ① 耗尽**提前**冷却(不必等下一次请求先失败一轮);
//!   ② **恢复解除冷却**(充值 / 窗口重置后凭据自动回归轮换 —— 此前
//!   QuotaExhausted 冷却只能等过期,充值不生效);
//!   ③ 「整组耗尽」快照(宿主据此做持久化跟随与 UI 标记)。
//!
//! 无状态依赖:查询本体的失败语义与套餐类一致 —— 瞬时失败跳过本轮,
//! 不误伤(见 `QuotaTracker::poll_via_api_all`)。

use std::collections::HashSet;
use std::time::Duration;

use crate::billing::cooldown::CooldownReason;
use crate::billing::quota::SharedQuotaTracker;
use crate::providers::quota::QuotaSnapshot;
use crate::registry::SharedModelRegistry;

/// 轮询周期:默认 5 分钟(插件默认开启;余额 API 的请求压力可控)。
pub const SMART_SWITCH_POLL_SECS: u64 = 300;

/// 无窗口重置信息时的耗尽冷却时长:1 小时(与 model_call 错误体分类
/// 的耗尽冷却同级;registry 指数退避同样以 1h 封顶)。
const DEFAULT_EXHAUSTION_COOLDOWN: Duration = Duration::from_secs(3600);

/// 由快照推冷却时长:窗口类(`resets_at`)取「距重置」时长;钱包类
/// 无重置概念取默认 1h。下限 60s,防时钟偏差导致 0 冷却空转。
pub fn cooldown_from_snapshot(snapshot: &QuotaSnapshot) -> Duration {
    const FLOOR: Duration = Duration::from_secs(60);
    match snapshot.resets_at {
        Some(resets) => {
            let until = (resets - chrono::Utc::now()).to_std().unwrap_or(FLOOR);
            until.max(FLOOR)
        }
        None => DEFAULT_EXHAUSTION_COOLDOWN,
    }
}

/// 智能切换编排器:持 registry + quota tracker 句柄,做主动轮询与
/// 组级耗尽汇总。`Arc` 共享;全部方法线程安全。
pub struct SmartSwitchController {
    registry: SharedModelRegistry,
    tracker: SharedQuotaTracker,
}

impl SmartSwitchController {
    /// 装配:exec / 桌面宿主在 `build_quota_tracker` 产出 tracker 后调用。
    pub fn new(registry: SharedModelRegistry, tracker: SharedQuotaTracker) -> Self {
        Self { registry, tracker }
    }

    pub fn registry(&self) -> &SharedModelRegistry {
        &self.registry
    }

    pub fn tracker(&self) -> &SharedQuotaTracker {
        &self.tracker
    }

    /// 主动轮询一轮:
    /// - 快照耗尽 → `mark_cooldown(QuotaExhausted)`(提前冷却);
    /// - 快照恢复且此前因 `QuotaExhausted` 冷却 → `clear_cooldown`
    ///   (充值 / 窗口重置回归轮换;Auth / 5xx 冷却不归本模块管)。
    ///
    /// 返回本轮成功查询的 `(provider, label, snapshot)` 全集
    /// (含未耗尽 —— 宿主 UI 可直接消费余额数字)。
    pub async fn poll_once(&self) -> Vec<(String, String, QuotaSnapshot)> {
        let results = self.tracker.poll_via_api_all().await;
        for (provider, label, snapshot) in &results {
            // 修复原因：查询失败或没有额度数据并不证明凭据恢复，不能解除耗尽冷却。
            if !snapshot.success
                || (snapshot.balance.is_none()
                    && snapshot.remaining_tokens.is_none()
                    && snapshot.utilization.is_none())
            {
                continue;
            }
            if snapshot.is_exhausted() {
                let cooldown = cooldown_from_snapshot(snapshot);
                self.registry.mark_cooldown(
                    provider,
                    label,
                    cooldown,
                    CooldownReason::QuotaExhausted {
                        window_ends_secs: cooldown.as_secs(),
                    },
                );
                tracing::info!(
                    provider = %provider,
                    label = %label,
                    cooldown_secs = cooldown.as_secs(),
                    balance = ?snapshot.balance,
                    utilization = ?snapshot.utilization,
                    "smart-switch: credential exhausted (proactive cooldown)"
                );
            } else if self.is_quota_cooled(provider, label) {
                // 只解除 QuotaExhausted 冷却:Auth / 5xx 冷却语义不同
                // (key 无效不会因为「余额恢复了」就有效)。
                self.registry.clear_cooldown(provider, label);
                tracing::info!(
                    provider = %provider,
                    label = %label,
                    "smart-switch: credential recovered (cooldown cleared)"
                );
            }
        }
        results
    }

    /// 该凭据当前是否带着 QuotaExhausted 原因的**活跃**冷却
    /// (过期条目视为未冷却 —— 查询命中说明池里还有效)。
    fn is_quota_cooled(&self, provider: &str, label: &str) -> bool {
        self.registry
            .cooldown_entries(provider)
            .into_iter()
            .any(|(l, entry)| {
                l == label
                    && entry.is_active(std::time::Instant::now())
                    && matches!(entry.reason, CooldownReason::QuotaExhausted { .. })
            })
    }

    /// 当前「整组耗尽」的组 id 清单:组内凭据数 ≥ 1 且**全部**冷却中
    /// (任何原因)。宿主据此做持久化跟随(`[active].group` 迁移)与
    /// UI 标红;空闲窗口的轮询比请求期 SpecFallback 更早给出信号。
    pub fn drained_groups(&self) -> Vec<String> {
        let mut drained = Vec::new();
        for provider in self.registry.list() {
            let entries = self.registry.all_clients(&provider);
            if entries.is_empty() {
                continue;
            }
            let cooled: HashSet<String> = self
                .registry
                .cooldown_entries(&provider)
                .into_iter()
                .filter(|(_, e)| e.is_active(std::time::Instant::now()))
                .map(|(l, _)| l)
                .collect();
            if entries.iter().all(|e| cooled.contains(&e.label)) {
                drained.push(provider);
            }
        }
        drained
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::quota::QuotaTracker;
    use crate::providers::quota::{QuotaError, QuotaProvider};
    use crate::registry::CredentialPool;
    use crate::registry::ModelRegistry;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::Mutex;

    /// 可编程快照的 mock provider(query 结果从槽位读,测试间可改)。
    struct MockProvider {
        snapshot: Mutex<Result<QuotaSnapshot, QuotaError>>,
    }

    #[async_trait]
    impl QuotaProvider for MockProvider {
        async fn query(&self, _base: &str, _key: &str) -> Result<QuotaSnapshot, QuotaError> {
            self.snapshot.lock().unwrap().clone()
        }
    }

    fn wallet_snap(balance: f64) -> QuotaSnapshot {
        QuotaSnapshot {
            success: true,
            error: None,
            utilization: None,
            resets_at: None,
            remaining_tokens: None,
            max_tokens: None,
            balance: Some(balance),
            currency: Some("USD".into()),
        }
    }

    fn plan_snap(utilization: f64) -> QuotaSnapshot {
        QuotaSnapshot {
            success: true,
            error: None,
            utilization: Some(utilization),
            resets_at: None,
            remaining_tokens: None,
            max_tokens: None,
            balance: None,
            currency: None,
        }
    }

    fn pool_entry(
        client: Arc<dyn crate::client::ModelClient>,
        label: &str,
    ) -> crate::registry::PoolEntry {
        crate::registry::PoolEntry {
            client,
            label: label.to_string(),
            weight: 1,
        }
    }

    /// 钱包耗尽 → 提前冷却;充值后恢复解除冷却。
    #[tokio::test]
    async fn poll_applies_and_clears_cooldown() {
        let registry = Arc::new(ModelRegistry::new());
        let tracker = Arc::new(QuotaTracker::new());
        let mock = Arc::new(MockProvider {
            snapshot: Mutex::new(Ok(wallet_snap(0.0))),
        });
        let provider: Arc<dyn QuotaProvider> = mock.clone();
        tracker.register(
            "ds",
            "key-1",
            crate::billing::quota::QuotaConfig {
                window_secs: 3600,
                max_tokens: 0,
                check_via: Some(crate::billing::quota::QuotaSource::Deepseek),
            },
        );
        tracker.register_credential("ds", "key-1", "https://api.deepseek.com", "sk");
        tracker.register_provider("ds", "key-1", provider.clone());

        // 池里放一个哑 client(冷却登记要求池存在;client 本体不被调用)。
        struct Dummy;
        #[async_trait]
        impl crate::client::ModelClient for Dummy {
            fn name(&self) -> &str {
                "dummy"
            }
            async fn stream(
                &self,
                _req: crate::request::ChatRequest,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = Result<crate::event::ChatEvent, crate::error::LlmError>,
                            > + Send,
                    >,
                >,
                crate::error::LlmError,
            > {
                unimplemented!()
            }
        }
        registry.register_pool(
            "ds",
            CredentialPool {
                entries: vec![pool_entry(Arc::new(Dummy), "key-1")],
            },
        );

        let controller = SmartSwitchController::new(registry.clone(), tracker.clone());
        // 轮询:余额 0 → 提前冷却。
        let results = controller.poll_once().await;
        assert_eq!(results.len(), 1);
        assert!(
            registry.healthy_clients("ds/any").is_empty(),
            "耗尽后应无健康凭据"
        );
        assert!(controller.drained_groups().contains(&"ds".to_string()));

        // 查询失败不代表充值成功，不能解除已耗尽的冷却。
        let mut failed = wallet_snap(25.0);
        failed.success = false;
        failed.error = Some("synthetic query failure".into());
        *mock.snapshot.lock().unwrap() = Ok(failed);
        controller.poll_once().await;
        assert!(registry.healthy_clients("ds/any").is_empty());
        let mut unknown = wallet_snap(25.0);
        unknown.balance = None;
        *mock.snapshot.lock().unwrap() = Ok(unknown);
        controller.poll_once().await;
        assert!(registry.healthy_clients("ds/any").is_empty());

        // 充值恢复 → 解除冷却,凭据回归轮换。
        *mock.snapshot.lock().unwrap() = Ok(wallet_snap(25.0));
        controller.poll_once().await;
        assert_eq!(
            registry.healthy_clients("ds/any").len(),
            1,
            "恢复后应回归可用"
        );
        assert!(!controller.drained_groups().contains(&"ds".to_string()));
    }

    /// 组级汇总:部分凭据耗尽不算整组耗尽。
    #[tokio::test]
    async fn drained_groups_requires_all_credentials_cooled() {
        let registry = Arc::new(ModelRegistry::new());
        let tracker = Arc::new(QuotaTracker::new());
        let exhausted: Arc<dyn QuotaProvider> = Arc::new(MockProvider {
            snapshot: Mutex::new(Ok(plan_snap(100.0))),
        });
        let fine: Arc<dyn QuotaProvider> = Arc::new(MockProvider {
            snapshot: Mutex::new(Ok(plan_snap(10.0))),
        });
        tracker.register(
            "grp",
            "a",
            crate::billing::quota::QuotaConfig {
                window_secs: 3600,
                max_tokens: 1000,
                check_via: Some(crate::billing::quota::QuotaSource::Kimi),
            },
        );
        tracker.register(
            "grp",
            "b",
            crate::billing::quota::QuotaConfig {
                window_secs: 3600,
                max_tokens: 1000,
                check_via: Some(crate::billing::quota::QuotaSource::Kimi),
            },
        );
        tracker.register_credential("grp", "a", "https://api.kimi.com", "sk-a");
        tracker.register_credential("grp", "b", "https://api.kimi.com", "sk-b");
        tracker.register_provider("grp", "a", exhausted);
        tracker.register_provider("grp", "b", fine);

        struct Dummy;
        #[async_trait]
        impl crate::client::ModelClient for Dummy {
            fn name(&self) -> &str {
                "dummy"
            }
            async fn stream(
                &self,
                _req: crate::request::ChatRequest,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = Result<crate::event::ChatEvent, crate::error::LlmError>,
                            > + Send,
                    >,
                >,
                crate::error::LlmError,
            > {
                unimplemented!()
            }
        }
        registry.register_pool(
            "grp",
            CredentialPool {
                entries: vec![
                    pool_entry(Arc::new(Dummy), "a"),
                    pool_entry(Arc::new(Dummy), "b"),
                ],
            },
        );

        let controller = SmartSwitchController::new(registry.clone(), tracker.clone());
        controller.poll_once().await;
        assert!(
            !controller.drained_groups().contains(&"grp".to_string()),
            "b 凭据仍健康 → 组不算耗尽"
        );
        assert_eq!(registry.healthy_clients("grp/any").len(), 1);
    }

    /// 冷却时长:窗口重置时间优先,无重置取默认 1h,且有 60s 下限。
    #[test]
    fn cooldown_from_snapshot_prefers_reset_time() {
        let soon = chrono::Utc::now() + chrono::Duration::minutes(10);
        let mut s = plan_snap(100.0);
        s.resets_at = Some(soon);
        let d = cooldown_from_snapshot(&s);
        assert!((590..=601).contains(&d.as_secs()), "约 10 分钟,实际 {d:?}");

        let mut s = plan_snap(100.0);
        s.resets_at = Some(chrono::Utc::now() - chrono::Duration::minutes(1)); // 过去时刻
        assert_eq!(
            cooldown_from_snapshot(&s),
            Duration::from_secs(60),
            "下限 60s"
        );

        assert_eq!(
            cooldown_from_snapshot(&wallet_snap(0.0)),
            DEFAULT_EXHAUSTION_COOLDOWN
        );
    }
}
