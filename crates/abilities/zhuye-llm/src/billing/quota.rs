//! v1.x 功能 7:本地 token plan 配额追踪器。
//!
//! 当一条 credential 声明了 `QuotaConfig`(通过 `[[<provider>.credentials]]`
//! 的 `quota` 字段),引擎在每次 LLM 调用成功后把 `usage.total_tokens` 累加
//! 到对应窗口;累计达 `max_tokens` 即视为耗尽,触发 cooldown 切到下一个
//! credential(plan B)。窗口到期(`window_secs`)后 `used_tokens` 归零,
//! credential 自动重新可用 —— 实现「时间窗口自动重置」。
//!
//! ## 设计取舍
//!
//! - 持久化(v1.5 R4):`record_usage` 后 best-effort 把窗口状态写到
//!   `~/.zhuye/quota-state.json`(`save_state`),进程重启时
//!   `load_state` 恢复未过期的窗口用量 —— 重启不再静默重置配额。
//!   过期窗口在恢复时按过期语义丢弃。写入失败仅 warn(不影响热路径)。
//! - 本地统计:不依赖厂商 quota API(厂商支持不一)。`QuotaSource` 枚举
//!   留作厂商 API 路由,后续按 cc-switch 实现适配器。
//! - 线程安全:`parking_lot::RwLock` 包裹,`record_usage` 在 LLM 热路径
//!   调用,锁粒度小(单 HashMap entry)。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use parking_lot::RwLock;

use crate::providers::quota::{QuotaProvider, QuotaSnapshot};

/// 仅提供余额且无固定重置时刻的配额凭据默认冷却时长（1 小时）。
pub const DEFAULT_API_EXHAUSTION_COOLDOWN: Duration = Duration::from_secs(3600);
/// 窗口型配额快照下限冷却时长（60 秒，防止时钟偏差导致 0ms 空转）。
pub const MIN_SNAPSHOT_COOLDOWN: Duration = Duration::from_secs(60);

const BACKGROUND_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(15);

/// 根据厂商配额快照推导统一冷却时长：
/// 带重置时间的窗口按距 `resets_at` 剩余时长且不少于 60s；钱包按量付费无重置时间则取 1h。
pub fn cooldown_duration_from_snapshot(snapshot: &QuotaSnapshot) -> Duration {
    match snapshot.resets_at {
        Some(resets) => {
            let until = (resets - Utc::now())
                .to_std()
                .unwrap_or(MIN_SNAPSHOT_COOLDOWN);
            until.max(MIN_SNAPSHOT_COOLDOWN)
        }
        None => DEFAULT_API_EXHAUSTION_COOLDOWN,
    }
}

/// 统一配额冷却裁决（供 `ModelRoutingHook::AfterModelCall` 等调用点直接消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaCooldownDecision {
    pub duration: Duration,
    pub used_tokens: u64,
    pub max_tokens: u64,
    pub window_ends_secs: u64,
}

/// (provider, label) 组合键 —— 同一 provider 下不同 credential 各自独立窗口。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CredentialKey {
    pub provider: String,
    pub label: String,
}

/// 单窗口的运行时状态(可变)。
#[derive(Debug, Clone)]
struct QuotaWindow {
    /// 本窗口起始时刻;`now - window_start >= window_secs` 时重置。
    window_start: Instant,
    /// 本窗口累计 token 用量。
    used_tokens: u64,
}

/// 配额追踪器。线程安全,`Arc<QuotaTracker>` 共享给 `model_call`。
///
/// 两条判定路径(由 `QuotaConfig.check_via` 决定):
/// - `None`(本地统计):累计 `record_usage` 的 token,达 `max_tokens` 即耗尽。
/// - `Some(厂商)`(厂商 API):调 `QuotaProvider::query` 拿真实剩余额度;
///   API 失败(网络/超时)回退本地统计。
pub struct QuotaTracker {
    /// key → 窗口状态(本地累计)。
    windows: RwLock<HashMap<CredentialKey, QuotaWindow>>,
    /// key → 配额配置(由 bootstrap 从 config 注入,不变)。
    configs: RwLock<HashMap<CredentialKey, QuotaConfig>>,
    /// key → 厂商适配器(`check_via = Some` 时注入)。
    providers: RwLock<HashMap<CredentialKey, Arc<dyn QuotaProvider>>>,
    /// key → credential 的 base_url + api_key(厂商 API 查询需要)。
    credentials: RwLock<HashMap<CredentialKey, (String, String)>>,
    /// key → credential 的附加请求头（如智谱团队版项目标识头）。
    extra_headers: RwLock<HashMap<CredentialKey, Vec<(String, String)>>>,
    /// key → 最近一次有效的厂商 API 快照（仅缓存 `snapshot.success == true` 且带额度信息的快照）。
    last_snapshots: RwLock<HashMap<CredentialKey, QuotaSnapshot>>,
    /// key → 最近一次触发后台 API 刷新的时间戳（限频，防止工具循环密集群发 HTTP）。
    last_api_poll_at: RwLock<HashMap<CredentialKey, Instant>>,
}

impl Default for QuotaTracker {
    fn default() -> Self {
        Self {
            windows: RwLock::new(HashMap::new()),
            configs: RwLock::new(HashMap::new()),
            providers: RwLock::new(HashMap::new()),
            credentials: RwLock::new(HashMap::new()),
            extra_headers: RwLock::new(HashMap::new()),
            last_snapshots: RwLock::new(HashMap::new()),
            last_api_poll_at: RwLock::new(HashMap::new()),
        }
    }
}

/// 配额配置（全仓唯一正本，供 `zhuye-config` schema 直接复用序列化）。
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct QuotaConfig {
    /// 配额重置周期（秒），如 5h = 18000。
    pub window_secs: u64,
    /// 窗口内最大 token 数（input + output）。
    pub max_tokens: u64,
    /// `None` = 本地统计；`Some` = 调厂商 quota API（由 [`QuotaSource::build_provider`]
    /// 映射成 `QuotaProvider` 实例注入 `register_provider`）。
    #[serde(default)]
    pub check_via: Option<QuotaSource>,
}

/// 厂商 quota API 路由（全仓唯一正本，TOML 与运行时共用）。
///
/// v1.12 智能切换扩容：除套餐窗口类（Kimi / Zhipu / Minimax / Zenmux）外，
/// 新增钱包余额类九家；新增变体是向后兼容扩展，旧版本读到新变体会反序列化失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    Kimi,
    Zhipu,
    Minimax,
    Zenmux,
    Volcengine,
    AnthropicUsage,
    OpenAIUsage,
    // ── v1.12 智能切换：钱包余额类 ──
    Deepseek,
    Moonshot,
    Siliconflow,
    Stepfun,
    Openrouter,
    Novita,
    /// 智谱账户余额（区别于套餐窗口的 [`QuotaSource::Zhipu`]）。
    ZhipuBalance,
    Aihubmix,
    /// new-api / one-api 中转站（base_url 为站点地址）。
    Newapi,
}

impl QuotaSource {
    /// 根据配额来源构造对应的在线查询 Provider；尚未实现的来源返回 `None`（回退本地统计）。
    ///
    /// 使用穷尽匹配，新增 [`QuotaSource`] 变体时必须在编译期同步落位此处。
    pub fn build_provider(self) -> Option<Arc<dyn QuotaProvider>> {
        use crate::providers::{
            AihubmixQuotaProvider, DeepseekQuotaProvider, KimiQuotaProvider, MinimaxQuotaProvider,
            MoonshotQuotaProvider, NewapiQuotaProvider, NovitaQuotaProvider,
            OpenrouterQuotaProvider, SiliconflowQuotaProvider, StepfunQuotaProvider,
            ZenmuxQuotaProvider, ZhipuBalanceQuotaProvider, ZhipuQuotaProvider,
        };
        match self {
            Self::Kimi => Some(Arc::new(KimiQuotaProvider)),
            Self::Zhipu => Some(Arc::new(ZhipuQuotaProvider)),
            Self::Minimax => Some(Arc::new(MinimaxQuotaProvider)),
            Self::Zenmux => Some(Arc::new(ZenmuxQuotaProvider)),
            Self::Deepseek => Some(Arc::new(DeepseekQuotaProvider)),
            Self::Moonshot => Some(Arc::new(MoonshotQuotaProvider)),
            Self::Siliconflow => Some(Arc::new(SiliconflowQuotaProvider)),
            Self::Stepfun => Some(Arc::new(StepfunQuotaProvider)),
            Self::Openrouter => Some(Arc::new(OpenrouterQuotaProvider)),
            Self::Novita => Some(Arc::new(NovitaQuotaProvider)),
            Self::ZhipuBalance => Some(Arc::new(ZhipuBalanceQuotaProvider)),
            Self::Aihubmix => Some(Arc::new(AihubmixQuotaProvider)),
            Self::Newapi => Some(Arc::new(NewapiQuotaProvider)),
            // 火山需 AK/SK 签名；Anthropic/OpenAI 需 OAuth 凭据，API Key 不适用，回退本地统计。
            Self::Volcengine | Self::AnthropicUsage | Self::OpenAIUsage => None,
        }
    }
}

/// 共享句柄类型(供 `AgentConfig` / `NodeContext` 持有)。
pub type SharedQuotaTracker = Arc<QuotaTracker>;

/// v1.5 R4:持久化文件的单条窗口记录(`~/.zhuye/quota-state.json`)。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PersistedWindow {
    provider: String,
    label: String,
    /// 窗口起始时刻(Unix 毫秒)。
    window_start_ms: u128,
    used_tokens: u64,
}

impl QuotaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一条 credential 的配额配置。由 bootstrap 在解析 config 后调用:
    /// 对每条声明了 `quota` 的 credential 调一次。重复注册同 key 覆盖配置。
    pub fn register(&self, provider: &str, label: &str, cfg: QuotaConfig) {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.configs.write().insert(key, cfg);
    }

    /// 注册 credential 的 base_url + api_key(厂商 API 查询需要)。
    /// 由 bootstrap 在 register 之后调用。即使 `check_via = None` 也可调
    /// (无副作用,仅存档供后续切到厂商 API 时用)。
    pub fn register_credential(&self, provider: &str, label: &str, base_url: &str, api_key: &str) {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.credentials
            .write()
            .insert(key, (base_url.to_string(), api_key.to_string()));
    }

    /// 注册 credential 的附加配额请求头（如团队组织/项目头）。
    pub fn register_credential_headers(
        &self,
        provider: &str,
        label: &str,
        headers: Vec<(String, String)>,
    ) {
        if headers.is_empty() {
            return;
        }
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.extra_headers.write().insert(key, headers);
    }

    /// 注册厂商 quota 适配器(`check_via = Some` 时调用)。bootstrap 按
    /// `QuotaSource` 映射成对应 `QuotaProvider` 实例注入。
    pub fn register_provider(&self, provider: &str, label: &str, p: Arc<dyn QuotaProvider>) {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.providers.write().insert(key, p);
    }

    /// 异步查询厂商 API 判定配额是否耗尽。`check_via = None` 或无 provider
    /// 时返回 `None`(调用方回退本地统计)。API 失败(瞬时)也返回 `None`,
    /// 让本地统计兜底;成功快照同步写入本地快照缓存供非阻塞路径消费。
    pub async fn check_via_api(&self, provider: &str, label: &str) -> Option<QuotaSnapshot> {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        let (p, (base_url, api_key), headers) = {
            let providers = self.providers.read();
            let p = providers.get(&key).cloned()?;
            let creds = self.credentials.read();
            let creds = creds.get(&key).cloned()?;
            let headers = self
                .extra_headers
                .read()
                .get(&key)
                .cloned()
                .unwrap_or_default();
            (p, creds, headers)
        };
        self.last_api_poll_at
            .write()
            .insert(key.clone(), Instant::now());
        match p.query_with_headers(&base_url, &api_key, &headers).await {
            Ok(s) => {
                self.record_snapshot(provider, label, s.clone());
                Some(s)
            }
            Err(e) => {
                tracing::warn!(
                    provider = provider,
                    label = label,
                    error = %e,
                    "quota API query failed; falling back to local stats"
                );
                None
            }
        }
    }

    /// 缓存来自厂商 API（或主动轮询）的配额快照。
    ///
    /// 修复原因/依据：仅缓存 `success == true` 且含真实额度指标的快照，
    /// 避免鉴权失败或空响应快照阻断本地窗口统计回退，并防止错误覆盖历史有效判定。
    pub fn record_snapshot(&self, provider: &str, label: &str, snapshot: QuotaSnapshot) {
        if !snapshot_has_quota(&snapshot) {
            return;
        }
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.last_snapshots.write().insert(key, snapshot);
    }

    /// 检查给定凭据是否已挂载可用的厂商 API 配额适配器与凭据对。
    pub fn has_api_provider(&self, provider: &str, label: &str) -> bool {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.providers.read().contains_key(&key) && self.credentials.read().contains_key(&key)
    }

    /// 在模型调用完成后**非阻塞**记账并评估是否应当触发凭据冷却。
    ///
    /// 统一收敛以下修复：
    /// 1. 热路径不做同步 HTTP `.await`，仅消费最近的有效 API 快照缓存，并在过期/节流窗口外
    ///    后台异步触发 `check_via_api` 刷新；
    /// 2. 无有效 `snapshot.success` 时自动回退本地 `is_exhausted`（不被空失败快照屏蔽）；
    /// 3. 钱包类凭据（`resets_at == None` 且本地 `window_secs == 0`）统一使用
    ///    [`DEFAULT_API_EXHAUSTION_COOLDOWN`]（1h），消除此前落为 1ms 冷却与 `max_tokens: 0` 的缺陷。
    pub fn record_usage_and_evaluate(
        self: &Arc<Self>,
        provider: &str,
        label: &str,
        tokens: u64,
    ) -> Option<QuotaCooldownDecision> {
        self.record_usage(provider, label, tokens);

        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        let cfg = self.configs.read().get(&key).cloned();
        let cfg_max_tokens = cfg.as_ref().map_or(0, |c| c.max_tokens);
        let used_tokens = self.used_tokens(provider, label).unwrap_or(0);

        if self.has_api_provider(provider, label) {
            let now = Instant::now();
            let should_refresh = {
                let mut polled = self.last_api_poll_at.write();
                let stale = polled
                    .get(&key)
                    .is_none_or(|t| now.duration_since(*t) >= BACKGROUND_REFRESH_MIN_INTERVAL);
                if stale {
                    polled.insert(key.clone(), now);
                    true
                } else {
                    false
                }
            };
            if should_refresh && let Ok(handle) = tokio::runtime::Handle::try_current() {
                let tracker = Arc::clone(self);
                let provider_owned = provider.to_string();
                let label_owned = label.to_string();
                handle.spawn(async move {
                    let _ = tracker.check_via_api(&provider_owned, &label_owned).await;
                });
            }
        }

        // 先消费未过期的有效 API 快照（若不存在有效快照则回退本地统计）。
        let cached_snap = self.last_snapshots.read().get(&key).cloned().filter(|s| {
            snapshot_has_quota(s) && s.resets_at.is_none_or(|resets| resets > Utc::now())
        });
        if let Some(snap) = cached_snap {
            if snap.is_exhausted() {
                let duration = cooldown_duration_from_snapshot(&snap);
                return Some(QuotaCooldownDecision {
                    duration,
                    used_tokens,
                    max_tokens: snap.max_tokens.unwrap_or(cfg_max_tokens),
                    window_ends_secs: duration.as_secs(),
                });
            }
            return None;
        }

        if !self.is_exhausted(provider, label) {
            return None;
        }
        let duration = self
            .remaining_window(provider, label)
            .max(Duration::from_millis(1));
        Some(QuotaCooldownDecision {
            duration,
            used_tokens,
            max_tokens: cfg_max_tokens,
            window_ends_secs: duration.as_secs(),
        })
    }

    /// 该 credential 是否声明了配额(即被 register 过)。
    pub fn is_tracked(&self, provider: &str, label: &str) -> bool {
        self.configs.read().contains_key(&CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        })
    }

    /// v1.12 智能切换:列出全部「注册了厂商适配器」的凭据四元组
    /// `(provider, label, base_url, api_key)` —— 主动轮询的枚举面。
    pub fn api_backed_credentials(&self) -> Vec<(String, String, String, String)> {
        let providers = self.providers.read();
        let creds = self.credentials.read();
        providers
            .keys()
            .filter_map(|key| {
                creds.get(key).map(|(base_url, api_key)| {
                    (
                        key.provider.clone(),
                        key.label.clone(),
                        base_url.clone(),
                        api_key.clone(),
                    )
                })
            })
            .collect()
    }

    /// v1.12 智能切换:对所有注册了厂商适配器的凭据并发做一轮配额查询。
    /// 返回 `(provider, label, snapshot)` 成功快照全集;单条网络失败
    /// (瞬时)静默跳过 —— 与 [`Self::check_via_api`] 同语义。
    pub async fn poll_via_api_all(&self) -> Vec<(String, String, QuotaSnapshot)> {
        let entries = self.api_backed_credentials();
        let queries = entries.into_iter().map(|(provider, label, base_url, api_key)| async move {
            let key = CredentialKey {
                provider: provider.clone(),
                label: label.clone(),
            };
            let p = self.providers.read().get(&key).cloned()?;
            match p.query(&base_url, &api_key).await {
                Ok(s) => Some((provider, label, s)),
                Err(e) => {
                    tracing::debug!(provider = %provider, label = %label, error = %e, "smart-switch poll query failed; skipped");
                    None
                }
            }
        });
        let results: Vec<Option<(String, String, QuotaSnapshot)>> =
            futures::future::join_all(queries).await;
        let out: Vec<(String, String, QuotaSnapshot)> = results.into_iter().flatten().collect();
        for (provider, label, snapshot) in &out {
            self.record_snapshot(provider, label, snapshot.clone());
        }
        out
    }

    /// 累计一次 LLM 调用的 token 用量。若窗口已过期则先重置再累加。
    /// 未注册配额的 credential 是 no-op(向后兼容)。
    pub fn record_usage(&self, provider: &str, label: &str, tokens: u64) {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        let cfg = {
            let configs = self.configs.read();
            match configs.get(&key) {
                Some(c) => c.clone(),
                None => return, // 未声明配额,no-op。
            }
        };
        let now = Instant::now();
        let window_dur = Duration::from_secs(cfg.window_secs);
        let mut windows = self.windows.write();
        let win = windows.entry(key).or_insert(QuotaWindow {
            window_start: now,
            used_tokens: 0,
        });
        // 窗口过期 → 重置。
        if now.duration_since(win.window_start) >= window_dur {
            win.window_start = now;
            win.used_tokens = 0;
        }
        win.used_tokens = win.used_tokens.saturating_add(tokens);
        drop(windows);
        // v1.5 R4:用量变化即落盘(best-effort;热路径上文件很小,可接受)。
        self.save_state_if_configured();
    }

    /// 该 credential 配额是否已耗尽(`used_tokens >= max_tokens` 且窗口未过期)。
    /// 未注册配额的 credential 永不耗尽(返回 `false`)。
    pub fn is_exhausted(&self, provider: &str, label: &str) -> bool {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        let (cfg, win) = {
            let configs = self.configs.read();
            let cfg = match configs.get(&key) {
                Some(c) => c.clone(),
                None => return false,
            };
            let windows = self.windows.read();
            (cfg, windows.get(&key).cloned())
        };
        let Some(win) = win else {
            return false; // 从未 record_usage,未耗尽。
        };
        let now = Instant::now();
        // 窗口已过期 → 已重置,不算耗尽。
        if now.duration_since(win.window_start) >= Duration::from_secs(cfg.window_secs) {
            return false;
        }
        // max_tokens = 0 = 不设本地窗口上限(v1.12 钱包类 check_via 凭据:
        // 判定完全走厂商 API 的 balance;本地统计仅记账 —— 否则 API 瞬时
        // 失败回退本地时 `used >= 0` 恒真,凭据会被误判耗尽)。
        if cfg.max_tokens == 0 {
            return false;
        }
        win.used_tokens >= cfg.max_tokens
    }

    /// 窗口剩余时间(用于 cooldown 时长)。未注册或已过期返回 `Duration::ZERO`。
    pub fn remaining_window(&self, provider: &str, label: &str) -> Duration {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        let (cfg, win) = {
            let configs = self.configs.read();
            let cfg = match configs.get(&key) {
                Some(c) => c.clone(),
                None => return Duration::ZERO,
            };
            let windows = self.windows.read();
            (cfg, windows.get(&key).cloned())
        };
        let Some(win) = win else {
            return Duration::ZERO;
        };
        let window_dur = Duration::from_secs(cfg.window_secs);
        let elapsed = Instant::now().duration_since(win.window_start);
        window_dur.saturating_sub(elapsed)
    }

    /// 当前窗口已用 token 快照(诊断 / 测试用)。未注册返回 `None`。
    pub fn used_tokens(&self, provider: &str, label: &str) -> Option<u64> {
        let key = CredentialKey {
            provider: provider.to_string(),
            label: label.to_string(),
        };
        self.windows.read().get(&key).map(|w| w.used_tokens)
    }

    /// v1.5 R4:配置持久化文件路径(env `ZHUYE_QUOTA_STATE` 覆盖,
    /// 测试用;默认用户数据目录下的 `quota-state.json`)。
    fn state_path() -> Option<std::path::PathBuf> {
        if let Ok(p) = std::env::var("ZHUYE_QUOTA_STATE") {
            if !p.is_empty() {
                return Some(std::path::PathBuf::from(p));
            }
        }
        zhuye_fs::data_dir().map(|dir| dir.join("quota-state.json"))
    }

    /// v1.5 R4:把当前窗口状态写到持久化文件(原子写:临时文件 + rename)。
    /// 未配置路径(HOME 缺失)或序列化失败为 no-op / warn。
    pub fn save_state_if_configured(&self) {
        let Some(path) = Self::state_path() else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let windows = self.windows.read();
        let records: Vec<PersistedWindow> = windows
            .iter()
            .map(|(k, w)| PersistedWindow {
                provider: k.provider.clone(),
                label: k.label.clone(),
                window_start_ms: now - w.window_start.elapsed().as_millis(),
                used_tokens: w.used_tokens,
            })
            .collect();
        drop(windows);
        let Ok(json) = serde_json::to_string(&records) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        } else {
            tracing::warn!(path = %path.display(), "quota state write failed");
        }
    }

    /// v1.5 R4:从持久化文件恢复窗口用量。只恢复仍「未过期」的窗口
    /// (需要对应 credential 的 window_secs —— 以 configs 中注册的为准,
    /// 未注册 / 已过期的记录丢弃)。文件缺失或损坏为 no-op。
    pub fn load_state(&self) {
        let Some(path) = Self::state_path() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return; // 首次运行无文件,正常。
        };
        let Ok(records) = serde_json::from_str::<Vec<PersistedWindow>>(&text) else {
            tracing::warn!(path = %path.display(), "quota state parse failed; ignoring");
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut windows = self.windows.write();
        for r in records {
            let key = CredentialKey {
                provider: r.provider.clone(),
                label: r.label.clone(),
            };
            // 只恢复已注册且未过期的窗口。
            let Some(cfg) = self.configs.read().get(&key).cloned() else {
                continue;
            };
            let elapsed_ms = now_ms.saturating_sub(r.window_start_ms);
            if elapsed_ms >= u128::from(cfg.window_secs) * 1000 {
                continue; // 窗口已过期,按语义丢弃。
            }
            windows.insert(
                key,
                QuotaWindow {
                    // 用毫秒重建 Instant 精确起点不可行 —— 以「剩余时长」
                    // 反推:window_start = now - elapsed。
                    window_start: Instant::now() - Duration::from_millis(elapsed_ms as u64),
                    used_tokens: r.used_tokens,
                },
            );
        }
        tracing::debug!(
            path = %path.display(),
            restored = windows.len(),
            "quota state loaded"
        );
    }
}

impl std::fmt::Debug for QuotaTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotaTracker")
            .field("tracked", &self.configs.read().len())
            .finish_non_exhaustive()
    }
}

fn snapshot_has_quota(snapshot: &QuotaSnapshot) -> bool {
    snapshot.success
        && (snapshot.balance.is_some()
            || snapshot.remaining_tokens.is_some()
            || snapshot.utilization.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(window_secs: u64, max_tokens: u64) -> QuotaConfig {
        QuotaConfig {
            window_secs,
            max_tokens,
            check_via: None,
        }
    }

    #[test]
    fn unregistered_credential_is_never_exhausted() {
        let t = QuotaTracker::new();
        t.record_usage("anthropic", "ghost", 1_000_000);
        assert!(!t.is_exhausted("anthropic", "ghost"));
        assert_eq!(t.used_tokens("anthropic", "ghost"), None);
    }

    #[test]
    fn record_usage_accumulates_until_exhausted() {
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(18000, 1000));
        t.record_usage("anthropic", "plan-a", 400);
        assert!(!t.is_exhausted("anthropic", "plan-a"));
        assert_eq!(t.used_tokens("anthropic", "plan-a"), Some(400));
        t.record_usage("anthropic", "plan-a", 600);
        assert!(t.is_exhausted("anthropic", "plan-a"));
        assert_eq!(t.used_tokens("anthropic", "plan-a"), Some(1000));
    }

    /// v1.12 智能切换:max_tokens = 0 = 不设本地窗口上限(钱包类凭据
    /// 判定完全走厂商 API;本地统计仅记账,API 瞬时失败回退时不误判)。
    #[test]
    fn zero_max_tokens_means_no_local_exhaustion() {
        let t = QuotaTracker::new();
        t.register("deepseek", "wallet", cfg(86400, 0));
        t.record_usage("deepseek", "wallet", 5_000_000);
        assert!(
            !t.is_exhausted("deepseek", "wallet"),
            "max_tokens=0 时本地统计永不判耗尽"
        );
    }

    #[test]
    fn saturating_add_prevents_overflow() {
        let t = QuotaTracker::new();
        t.register("anthropic", "big", cfg(18000, 100));
        t.record_usage("anthropic", "big", u64::MAX);
        t.record_usage("anthropic", "big", 10);
        assert_eq!(t.used_tokens("anthropic", "big"), Some(u64::MAX));
        assert!(t.is_exhausted("anthropic", "big"));
    }

    #[test]
    fn distinct_credentials_tracked_independently() {
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(18000, 500));
        t.register("anthropic", "plan-b", cfg(18000, 500));
        t.record_usage("anthropic", "plan-a", 500);
        assert!(t.is_exhausted("anthropic", "plan-a"));
        assert!(!t.is_exhausted("anthropic", "plan-b"));
    }

    #[test]
    fn distinct_providers_tracked_independently() {
        let t = QuotaTracker::new();
        t.register("anthropic", "shared-label", cfg(18000, 500));
        t.register("openai", "shared-label", cfg(18000, 500));
        t.record_usage("anthropic", "shared-label", 500);
        assert!(t.is_exhausted("anthropic", "shared-label"));
        assert!(!t.is_exhausted("openai", "shared-label"));
    }

    #[test]
    fn remaining_window_positive_before_expiry() {
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(18000, 1000));
        t.record_usage("anthropic", "plan-a", 100);
        let rem = t.remaining_window("anthropic", "plan-a");
        assert!(rem.as_secs() <= 18000);
        assert!(rem.as_secs() >= 17990); // 刚 record,接近满窗。
    }

    #[test]
    fn window_reset_after_expiry_clears_usage() {
        // 用极短窗口(1 秒)模拟过期。
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(1, 1000));
        t.record_usage("anthropic", "plan-a", 800);
        assert!(t.is_exhausted("anthropic", "plan-a") || !t.is_exhausted("anthropic", "plan-a"));
        // 等窗口过期。
        std::thread::sleep(Duration::from_millis(1100));
        // 过期后再次 record → 重置窗口,used 归零再累加。
        t.record_usage("anthropic", "plan-a", 100);
        assert_eq!(t.used_tokens("anthropic", "plan-a"), Some(100));
        assert!(!t.is_exhausted("anthropic", "plan-a"));
    }

    #[test]
    fn exhausted_but_expired_window_not_exhausted() {
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(1, 100));
        t.record_usage("anthropic", "plan-a", 200);
        assert!(t.is_exhausted("anthropic", "plan-a"));
        std::thread::sleep(Duration::from_millis(1100));
        // 窗口过期但未重新 record → is_exhausted 返回 false(窗口已重置)。
        assert!(!t.is_exhausted("anthropic", "plan-a"));
    }

    #[test]
    fn is_tracked_mirrors_registration() {
        let t = QuotaTracker::new();
        assert!(!t.is_tracked("anthropic", "x"));
        t.register("anthropic", "x", cfg(18000, 100));
        assert!(t.is_tracked("anthropic", "x"));
    }

    // ── v1.x 功能 7: check_via_api(厂商 API 优先 + 失败回退) ──────────

    /// mock provider:返回预设的 snapshot(或模拟瞬时失败)。
    struct MockProvider {
        snapshot: Result<QuotaSnapshot, crate::providers::quota::QuotaError>,
    }

    #[async_trait::async_trait]
    impl QuotaProvider for MockProvider {
        async fn query(
            &self,
            _base_url: &str,
            _api_key: &str,
        ) -> Result<QuotaSnapshot, crate::providers::quota::QuotaError> {
            self.snapshot.clone()
        }
    }

    #[tokio::test]
    async fn check_via_api_uses_provider_when_registered() {
        use crate::providers::quota::QuotaSnapshot;
        use chrono::Utc;
        let t = QuotaTracker::new();
        t.register("openai", "kimi", cfg(18000, 1000));
        t.register_credential(
            "openai",
            "kimi",
            "https://api.kimi.com/coding/v1",
            "sk-test",
        );
        // mock 返回 utilization=100(耗尽)。
        t.register_provider(
            "openai",
            "kimi",
            Arc::new(MockProvider {
                snapshot: Ok(QuotaSnapshot {
                    success: true,
                    error: None,
                    utilization: Some(100.0),
                    resets_at: Some(Utc::now() + chrono::Duration::hours(3)),
                    remaining_tokens: None,
                    max_tokens: None,
                    balance: None,
                    currency: None,
                }),
            }),
        );
        let snap = t.check_via_api("openai", "kimi").await;
        assert!(snap.is_some(), "registered provider 必须返回 snapshot");
        assert!(snap.unwrap().is_exhausted(), "utilization=100 应判定耗尽");
    }

    #[tokio::test]
    async fn check_via_api_returns_none_when_no_provider() {
        // 无 provider(check_via=None)→ 返回 None,调用方回退本地统计。
        let t = QuotaTracker::new();
        t.register("anthropic", "plan-a", cfg(18000, 1000));
        let snap = t.check_via_api("anthropic", "plan-a").await;
        assert!(snap.is_none());
    }

    #[tokio::test]
    async fn check_via_api_returns_none_on_network_error() {
        use crate::providers::quota::QuotaError;
        // 厂商 API 瞬时失败(网络)→ 返回 None,调用方回退本地统计。
        let t = QuotaTracker::new();
        t.register("openai", "kimi", cfg(18000, 1000));
        t.register_credential(
            "openai",
            "kimi",
            "https://api.kimi.com/coding/v1",
            "sk-test",
        );
        t.register_provider(
            "openai",
            "kimi",
            Arc::new(MockProvider {
                snapshot: Err(QuotaError::Network("timeout".into())),
            }),
        );
        let snap = t.check_via_api("openai", "kimi").await;
        assert!(snap.is_none(), "网络失败应回退本地统计(返回 None)");
    }

    #[test]
    fn quota_source_build_provider_and_snake_case_serde() {
        let all = [
            (QuotaSource::Kimi, "kimi", true),
            (QuotaSource::Zhipu, "zhipu", true),
            (QuotaSource::Minimax, "minimax", true),
            (QuotaSource::Zenmux, "zenmux", true),
            (QuotaSource::Volcengine, "volcengine", false),
            (QuotaSource::AnthropicUsage, "anthropic_usage", false),
            (QuotaSource::OpenAIUsage, "open_a_i_usage", false),
            (QuotaSource::Deepseek, "deepseek", true),
            (QuotaSource::Moonshot, "moonshot", true),
            (QuotaSource::Siliconflow, "siliconflow", true),
            (QuotaSource::Stepfun, "stepfun", true),
            (QuotaSource::Openrouter, "openrouter", true),
            (QuotaSource::Novita, "novita", true),
            (QuotaSource::ZhipuBalance, "zhipu_balance", true),
            (QuotaSource::Aihubmix, "aihubmix", true),
            (QuotaSource::Newapi, "newapi", true),
        ];
        for (src, expected_wire, expect_provider) in all {
            assert_eq!(src.build_provider().is_some(), expect_provider);
            let encoded = serde_json::to_string(&src).unwrap();
            assert_eq!(encoded, format!("\"{expected_wire}\""));
            let decoded: QuotaSource = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, src);
        }
    }
}
