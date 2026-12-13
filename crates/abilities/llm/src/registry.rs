//! `ModelRegistry` — name → `CredentialPool` 多 credential 池。
//!
//! v1.0 多 Provider 路由改造:从 `HashMap<String, Arc<dyn ModelClient>>`
//! 单值映射升级为 `HashMap<String, CredentialPool>` 池化结构。同 provider
//! 可持 N 个 credential(同 provider 不同 API key),通过 `next_for` 做
//! weighted round-robin + cooldown 过滤 + exclude 过滤的派位决策。
//!
//! ## 锁设计
//!
//! - `pools` / `cooldowns` 用 `parking_lot::RwLock`(高读低写);
//! - `cursors` 用 `RwLock<HashMap<String, Arc<AtomicUsize>>>`:
//!   `next_for` 读锁取出 `Arc<AtomicUsize>`,后续 `fetch_add(1, Relaxed)`
//!   完全 lock-free,避免在 LLM 热路径上持锁。
//!
//! ## 兼容性
//!
//! `get` / `resolve` / `list` 行为对外保持:`get("anthropic")` 仍返回首个
//! available client(无 cooldown 时的池首)。Phase 4 移除旧
//! `register(name, client)` API —— v1.0.0-rc1 之前一直保留,
//! rc1 落地后所有 caller 已迁到 `register_pool` / `upsert_credential`。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

use parking_lot::RwLock;

use crate::billing::circuit_breaker::{
    CircuitBreakerConfig, CircuitBreakerSnapshot, CircuitState, ProviderCircuitRegistry,
};
use crate::client::ModelClient;
use crate::cooldown::{CooldownEntry, CooldownKey, CooldownReason, compute_backoff};

pub type SharedModelRegistry = Arc<ModelRegistry>;
type PoolCooldownKey = (String, Option<String>);

/// 共享的 credential 池,每个 provider 持有一份。
pub struct ModelRegistry {
    /// 实例唯一标识:隔离进程内多个独立 registry 的模型清单缓存。
    instance_id: u64,
    /// 凭据池代际号:凭据增删/替换时递增,使同实例的旧清单缓存失效。
    catalog_generation: AtomicU64,
    /// provider 名 → 该 provider 下的 credential 池(顺序固定,不重排)。
    pools: RwLock<HashMap<String, CredentialPool>>,
    /// provider → `(label, model_id)` 冷却状态（支持凭据级与三元组模型级隔离冷却）。
    cooldowns: RwLock<HashMap<String, HashMap<PoolCooldownKey, CooldownEntry>>>,
    /// provider → 三态熔断器（Closed / Open / HalfOpen）。
    circuit_breaker: ProviderCircuitRegistry,
    /// provider → weighted round-robin 游标(`Arc<AtomicUsize>` 允许
    /// 读锁外 fetch_add)。
    cursors: RwLock<HashMap<String, Arc<AtomicUsize>>>,
    /// provider → preferred label(`[active].credential` 钉住的条目)。
    /// 命中的条目可用时 `next_for` 始终优先派位;不存在/cooldown 中/
    /// 已被整池替换时自然回落加权轮询。
    preferred: RwLock<HashMap<String, String>>,
}

impl Default for ModelRegistry {
    fn default() -> Self {
        Self::with_circuit_breaker_config(CircuitBreakerConfig::default())
    }
}

impl std::fmt::Debug for ModelRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pools = self.pools.read();
        let count = pools.len();
        let total: usize = pools.values().map(|p| p.entries.len()).sum();
        f.debug_struct("ModelRegistry")
            .field("provider_count", &count)
            .field("credential_count", &total)
            .finish_non_exhaustive()
    }
}

/// 单 provider 下的 credential 列表。
#[derive(Default)]
pub struct CredentialPool {
    pub entries: Vec<PoolEntry>,
}

/// 单 credential 记录:client + label + weight。
#[derive(Clone)]
pub struct PoolEntry {
    pub client: Arc<dyn ModelClient>,
    pub label: String,
    pub weight: u32,
}

/// `next_for` 返回值:带 label 诊断信息的 client。
#[derive(Clone)]
pub struct NextClient {
    pub client: Arc<dyn ModelClient>,
    pub label: String,
}

impl ModelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 以自定义 Provider 熔断器参数构造注册表（便于测试与精细调参）。
    pub fn with_circuit_breaker_config(config: CircuitBreakerConfig) -> Self {
        Self {
            instance_id: NEXT_REGISTRY_ID.fetch_add(1, Ordering::Relaxed),
            catalog_generation: AtomicU64::new(0),
            pools: RwLock::new(HashMap::new()),
            cooldowns: RwLock::new(HashMap::new()),
            circuit_breaker: ProviderCircuitRegistry::new(config),
            cursors: RwLock::new(HashMap::new()),
            preferred: RwLock::new(HashMap::new()),
        }
    }

    /// 返回 `(instance_id, catalog_generation)`,供进程内模型清单缓存区分
    /// 独立 `ModelRegistry` 实例及凭据池变更代际。
    pub fn catalog_cache_scope(&self) -> (u64, u64) {
        (
            self.instance_id,
            self.catalog_generation.load(Ordering::Acquire),
        )
    }

    fn bump_catalog_generation(&self) {
        self.catalog_generation.fetch_add(1, Ordering::Release);
    }

    /// 注册完整的 credential pool。`register_pool` 是幂等的:同 provider
    /// 再调一次会整池替换,适用于 `apply_to_registry` 整段重写场景。
    ///
    /// 同时确保游标存在(避免 `next_for` 第一次走的锁升级),并清掉该
    /// provider 的旧 preferred —— 整池替换后旧 label 可能已不存在,钉住
    /// 语义由调用方(`apply_to_registry`)基于新配置重新施加。
    pub fn register_pool(&self, name: impl Into<String>, pool: CredentialPool) {
        let name = name.into();
        self.pools.write().insert(name.clone(), pool);
        self.cursors
            .write()
            .entry(name.clone())
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)));
        self.preferred.write().remove(&name);
        self.bump_catalog_generation();
    }

    /// 钉住 provider 池中的某个 label(`[active].credential`)。label 未
    /// 命中池内条目时静默忽略 —— `next_for` 找不到就回落加权轮询,不让
    /// 手写错的 label 阻断请求。整池替换(`register_pool`)会清掉钉住。
    pub fn set_preferred(&self, provider: &str, label: &str) {
        self.preferred
            .write()
            .insert(provider.to_string(), label.to_string());
    }

    /// 读取 provider 当前的钉住 label(诊断 / 测试用)。
    pub fn preferred_label(&self, provider: &str) -> Option<String> {
        self.preferred.read().get(provider).cloned()
    }

    /// 解除 provider 的钉住(切回全池加权轮询)。
    pub fn clear_preferred(&self, provider: &str) {
        self.preferred.write().remove(provider);
    }

    /// 整 provider 段移除(给 reload 用来整段重写)。同时清掉 cooldown
    /// 与游标。
    pub fn unregister(&self, name: &str) {
        self.pools.write().remove(name);
        self.cooldowns.write().remove(name);
        self.cursors.write().remove(name);
        self.preferred.write().remove(name);
        self.bump_catalog_generation();
    }

    /// 在已有 pool 上 upsert 单 credential:`label` 存在则替换,否则追加。
    /// 适用于 `handle_reload` 增量 diff 场景。
    ///
    /// 调用前需保证 `name` 已有 pool(否则会插入空 entries 的 pool,
    /// 后续 `next_for` 返回 `None`)。若需要新建,先调 `register_pool`。
    pub fn upsert_credential(&self, name: &str, entry: PoolEntry) {
        let mut pools = self.pools.write();
        let pool = pools.entry(name.to_string()).or_default();
        if let Some(existing) = pool.entries.iter_mut().find(|e| e.label == entry.label) {
            *existing = entry;
        } else {
            pool.entries.push(entry);
        }
        drop(pools);
        self.bump_catalog_generation();
    }

    /// 按 label 删除单 credential。pool 变空后**保留**空 pool(让
    /// `handle_reload` 知道该 provider 仍存在)。
    pub fn remove_credential(&self, name: &str, label: &str) {
        let mut pools = self.pools.write();
        if let Some(pool) = pools.get_mut(name) {
            pool.entries.retain(|e| e.label != label);
        }
        drop(pools);
        if let Some(cd_map) = self.cooldowns.write().get_mut(name) {
            cd_map.retain(|(lbl, _), _| lbl != label);
        }
        // 删的正是钉住条目时一并解除,避免残留永不命中的 preferred。
        if self.preferred.read().get(name).is_some_and(|p| p == label) {
            self.clear_preferred(name);
        }
        self.bump_catalog_generation();
    }

    /// 旧 API:按 provider 名取首个 available client(无 cooldown 时的池首)。
    pub fn get(&self, name: &str) -> Option<Arc<dyn ModelClient>> {
        self.next_for(name, &[]).map(|nc| nc.client)
    }

    /// 旧 API:解析 `"provider/model"` spec 取首个 available client。
    /// `model_call` 等业务方仍可继续调用,Phase 2 改为 `next_for`。
    pub fn resolve(&self, spec: &str) -> Option<Arc<dyn ModelClient>> {
        self.next_for(spec, &[]).map(|nc| nc.client)
    }

    /// 只读探测 `spec` 对应凭据池的首个候选 client，用于读取 `capabilities()` /
    /// `provider_kind()` 等静态元信息；与 `resolve` 的关键区别是不调用 `next_for`，
    /// 从而**不**消耗轮询游标，也不会在准备请求阶段打乱多凭据派位顺序。
    pub fn peek_client(&self, spec: &str) -> Option<Arc<dyn ModelClient>> {
        let provider = Self::provider_name(spec).unwrap_or(spec);
        let pools = self.pools.read();
        let pool = pools.get(provider)?;
        if let Some(pref) = self.preferred.read().get(provider)
            && let Some(entry) = pool.entries.iter().find(|e| &e.label == pref)
        {
            return Some(Arc::clone(&entry.client));
        }
        pool.entries
            .iter()
            .find(|e| e.weight > 0)
            .or_else(|| pool.entries.first())
            .map(|e| Arc::clone(&e.client))
    }

    /// 解析 `"provider/model"` spec 的 provider 前缀（纯字符串，无锁）。
    /// 不含 `/` 时返回 `None`，由调用方决定回退 `"unknown"` 还是原串。
    pub fn provider_name(spec: &str) -> Option<&str> {
        spec.split_once('/').map(|(p, _)| p)
    }

    /// 解析 `"provider/model"` spec 的 model 部分(纯字符串,无锁)。
    pub fn model_name<'a>(spec: &'a str) -> &'a str {
        spec.split_once('/').map_or(spec, |(_, m)| m)
    }

    /// 列出已注册的所有 provider 名(按字典序)。
    pub fn list(&self) -> Vec<String> {
        let mut names: Vec<_> = self.pools.read().keys().cloned().collect();
        names.sort();
        names
    }

    /// v1.0 多 Provider 路由核心:从 `spec` 对应 provider 的 pool 里
    /// 派位出下一个可用的 client。
    ///
    /// 步骤:
    /// 1. 取 pool
    /// 2. 过滤掉仍在 cooldown 的 entry(`until > now`)
    /// 3. 过滤掉 `exclude` 列表里 `Arc::ptr_eq` 命中的 entry
    /// 4. 按 weight 加权 round-robin 选下标
    /// 5. `fetch_add(1, Relaxed)` 推进游标(锁外完成)
    ///
    /// 返回 `None` 表示该 provider 下所有 credential 都不可用。
    pub fn next_for(&self, spec: &str, exclude: &[Arc<dyn ModelClient>]) -> Option<NextClient> {
        let provider = Self::provider_name(spec).unwrap_or(spec);
        let model_id = Self::model_name(spec);
        let now = Instant::now();
        if !self.circuit_breaker.allow_request(provider, now) {
            return None;
        }
        let pools = self.pools.read();
        let pool = pools.get(provider)?;
        if pool.entries.is_empty() {
            return None;
        }
        let cooldowns = self.cooldowns.read();
        let provider_cooldowns = cooldowns.get(provider);

        // 过滤:凭据级 `(label, None)`、模型级 `(label, Some(model_id))` 不在冷却中，且不在 exclude 中。
        let available: Vec<usize> = pool
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                if let Some(cd_map) = provider_cooldowns
                    && is_entry_cooled_at(cd_map, &e.label, Some(model_id), now)
                {
                    return false;
                }
                !exclude.iter().any(|ex| Arc::ptr_eq(ex, &e.client))
            })
            .map(|(i, _)| i)
            .collect();

        if available.is_empty() {
            return None;
        }

        // v1.5:[active].credential 钉住 —— preferred 条目可用(不在
        // cooldown / exclude)时始终优先派位,不消耗轮询游标;它进
        // cooldown 后不在 `available` 里,其余条目自然按权重轮询接管,
        // 即"钉住主条目 + 池内 failover"语义。label 未命中池内条目时
        // 静默回落轮询。
        if let Some(preferred) = self.preferred.read().get(provider).cloned() {
            if let Some(&idx) = available
                .iter()
                .find(|&&i| pool.entries[i].label == preferred)
            {
                let entry = &pool.entries[idx];
                return Some(NextClient {
                    client: entry.client.clone(),
                    label: entry.label.clone(),
                });
            }
        }

        // 计算总权重(忽略 weight=0 的 entry,但上面已过滤掉 cooldown,
        // weight=0 entry 也应在过滤后被排除 —— 额外检查)
        let total_weight: u32 = available
            .iter()
            .map(|&i| pool.entries[i].weight)
            .filter(|&w| w > 0)
            .sum();
        if total_weight == 0 {
            return None;
        }

        // 取游标(锁外 fetch_add)
        let cursor = {
            let cursors_read = self.cursors.read();
            cursors_read.get(provider).cloned()
        };
        let cursor = match cursor {
            Some(c) => c,
            None => {
                // 旧 register 路径没建游标,补建一个。
                let mut cursors = self.cursors.write();
                cursors
                    .entry(provider.to_string())
                    .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
                    .clone()
            }
        };

        let pos = cursor.fetch_add(1, Ordering::Relaxed) as u32;
        let target = pos % total_weight;

        // 在 available 里按 weight 累加,找 target 落点
        let mut acc = 0u32;
        for &i in &available {
            let w = pool.entries[i].weight;
            if w == 0 {
                continue;
            }
            acc += w;
            if target < acc {
                let entry = &pool.entries[i];
                return Some(NextClient {
                    client: entry.client.clone(),
                    label: entry.label.clone(),
                });
            }
        }
        // 理论不可达(累加必 ≥ total_weight ≥ target+1);兜底返回最后
        let last_idx = *available.last().expect("non-empty available");
        let entry = &pool.entries[last_idx];
        Some(NextClient {
            client: entry.client.clone(),
            label: entry.label.clone(),
        })
    }

    /// 把 `(provider, label)` 下全部模型（凭据全局键 `(label, None)`）标记为 cooldown。
    pub fn mark_cooldown(
        &self,
        provider: &str,
        label: &str,
        duration: Duration,
        reason: CooldownReason,
    ) {
        self.mark_scoped_cooldown(provider, label, None, duration, reason);
    }

    /// 按三元组 `(provider, label, model_id)` 标记特定模型冷却，同凭据下的其他模型不受影响。
    pub fn mark_model_cooldown(
        &self,
        provider: &str,
        label: &str,
        model_id: &str,
        duration: Duration,
        reason: CooldownReason,
    ) {
        self.mark_scoped_cooldown(provider, label, Some(model_id), duration, reason);
    }

    fn mark_scoped_cooldown(
        &self,
        provider: &str,
        label: &str,
        model_id: Option<&str>,
        duration: Duration,
        reason: CooldownReason,
    ) {
        let now = Instant::now();
        let mut cd_map = self.cooldowns.write();
        let inner = cd_map.entry(provider.to_string()).or_default();
        let key = (label.to_string(), model_id.map(str::to_string));
        let (new_until, previous_until) = match inner.get(&key) {
            Some(prev) if prev.is_active(now) => {
                let remaining = prev.until.saturating_duration_since(now);
                let backoff = compute_backoff(remaining, duration);
                (now + backoff, Some(prev.until))
            }
            Some(prev) => (now + duration, Some(prev.until)),
            None => (now + duration, None),
        };
        inner.insert(
            key,
            CooldownEntry {
                until: new_until,
                reason,
                previous_until,
            },
        );
    }

    /// 清除凭据全局 cooldown(成功调用后由 `model_call` 调)。
    pub fn clear_cooldown(&self, provider: &str, label: &str) {
        if let Some(cd_map) = self.cooldowns.write().get_mut(provider) {
            cd_map.remove(&(label.to_string(), None));
        }
    }

    /// 清除三元组 `(provider, label, model_id)` 的模型级冷却，并一并清理可能残留的全局冷却键。
    pub fn clear_model_cooldown(&self, provider: &str, label: &str, model_id: &str) {
        if let Some(cd_map) = self.cooldowns.write().get_mut(provider) {
            cd_map.remove(&(label.to_string(), Some(model_id.to_string())));
            cd_map.remove(&(label.to_string(), None));
        }
    }

    /// v1.12 智能切换:读某池当前的凭据级冷却条目 `(label, entry)` 快照。
    pub fn cooldown_entries(&self, provider: &str) -> Vec<(String, CooldownEntry)> {
        let cd_map = self.cooldowns.read();
        match cd_map.get(provider) {
            Some(inner) => inner
                .iter()
                .filter(|((_, model), _)| model.is_none())
                .map(|((k, _), v)| (k.clone(), v.clone()))
                .collect(),
            None => Vec::new(),
        }
    }

    /// 读取指定 Provider 下的全部冷却条目（同时含全局键 `model_id = None` 与三元组 `model_id = Some(...)`）。
    pub fn model_cooldown_entries(
        &self,
        provider: &str,
    ) -> Vec<(String, Option<String>, CooldownEntry)> {
        let cd_map = self.cooldowns.read();
        match cd_map.get(provider) {
            Some(inner) => inner
                .iter()
                .map(|((lbl, model), entry)| (lbl.clone(), model.clone(), entry.clone()))
                .collect(),
            None => Vec::new(),
        }
    }

    /// 导出全局全部冷却条目三元组视图（供健康检查 / 桌面面板展示）。
    pub fn all_cooldowns(&self) -> Vec<(CooldownKey, CooldownEntry)> {
        let cd_map = self.cooldowns.read();
        let mut out = Vec::new();
        for (provider, inner) in cd_map.iter() {
            for ((label, model_id), entry) in inner {
                out.push((
                    CooldownKey {
                        provider: provider.clone(),
                        label: label.clone(),
                        model_id: model_id.clone(),
                    },
                    entry.clone(),
                ));
            }
        }
        out
    }

    /// 记录 Provider 请求成功，恢复对应熔断器为 `Closed`。
    pub fn record_provider_success(&self, provider: &str) {
        self.circuit_breaker.record_success(provider);
    }

    /// 记录 Provider 级瞬时故障；若达到阈值或处于半开探测，熔断器切入 `Open`。
    pub fn record_provider_transient_failure(&self, provider: &str) -> CircuitState {
        self.circuit_breaker
            .record_transient_failure(provider, Instant::now())
    }

    /// 读取单个 Provider 当前熔断器快照。
    pub fn circuit_breaker_snapshot(&self, provider: &str) -> CircuitBreakerSnapshot {
        self.circuit_breaker.snapshot(provider, Instant::now())
    }

    /// 列出所有活跃/记录过的 Provider 熔断器快照。
    pub fn all_circuit_breakers(&self) -> Vec<CircuitBreakerSnapshot> {
        self.circuit_breaker.all_snapshots(Instant::now())
    }

    /// 重置指定 Provider 的熔断器与该 Provider 冷却状态（用于手动复位恢复）。
    pub fn reset_circuit_breaker(&self, provider: &str) {
        self.circuit_breaker.reset(provider);
        self.cooldowns.write().remove(provider);
    }

    /// 列出某 provider 池内的**全部** client —— 不按 cooldown 过滤,
    /// 也**不**动轮询游标。
    ///
    /// 供模型清单发现这类只读探测使用:清单是 provider 级的事实,不该被
    /// 「某条凭据正在冷却」挡住(冷却只该影响推理请求的派位)。
    pub fn all_clients(&self, provider: &str) -> Vec<NextClient> {
        let pools = self.pools.read();
        let Some(pool) = pools.get(provider) else {
            return Vec::new();
        };
        pool.entries
            .iter()
            .map(|e| NextClient {
                client: e.client.clone(),
                label: e.label.clone(),
            })
            .collect()
    }

    /// 列出某 provider 下当前不在 cooldown 的 client,供 TUI `/status` /
    /// `healthy_clients` 等只读接口用。
    pub fn healthy_clients(&self, spec: &str) -> Vec<NextClient> {
        let provider = Self::provider_name(spec).unwrap_or(spec);
        let model_id = spec.split_once('/').map(|(_, m)| m);
        let now = Instant::now();
        if !self.circuit_breaker.allow_request(provider, now) {
            return Vec::new();
        }
        let pools = self.pools.read();
        let Some(pool) = pools.get(provider) else {
            return Vec::new();
        };
        let cooldowns = self.cooldowns.read();
        let provider_cooldowns = cooldowns.get(provider);
        pool.entries
            .iter()
            .filter(|e| {
                if let Some(cd_map) = provider_cooldowns
                    && is_entry_cooled_at(cd_map, &e.label, model_id, now)
                {
                    return false;
                }
                true
            })
            .map(|e| NextClient {
                client: e.client.clone(),
                label: e.label.clone(),
            })
            .collect()
    }
}

fn is_entry_cooled_at(
    cd_map: &HashMap<PoolCooldownKey, CooldownEntry>,
    label: &str,
    model_id: Option<&str>,
    now: Instant,
) -> bool {
    if cd_map
        .get(&(label.to_string(), None))
        .is_some_and(|cd| cd.is_active(now))
    {
        return true;
    }
    if let Some(model) = model_id
        && cd_map
            .get(&(label.to_string(), Some(model.to_string())))
            .is_some_and(|cd| cd.is_active(now))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LlmError;
    use crate::event::ChatEvent;
    use async_trait::async_trait;
    use futures::stream;
    use std::pin::Pin;

    struct Stub(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl ModelClient for Stub {
        fn name(&self) -> &str {
            "stub"
        }
        async fn stream(
            &self,
            _: crate::request::ChatRequest,
            _: tokio_util::sync::CancellationToken,
        ) -> Result<
            Pin<Box<dyn futures::Stream<Item = Result<ChatEvent, LlmError>> + Send>>,
            LlmError,
        > {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Box::pin(stream::empty()))
        }
    }

    fn stub() -> Arc<Stub> {
        Arc::new(Stub(Arc::new(std::sync::atomic::AtomicUsize::new(0))))
    }
    fn as_client(s: Arc<Stub>) -> Arc<dyn ModelClient> {
        s
    }

    #[test]
    fn model_name_strips_provider() {
        assert_eq!(ModelRegistry::model_name("openai/gpt-4o"), "gpt-4o");
        assert_eq!(ModelRegistry::model_name("claude-3"), "claude-3");
    }

    // ── v1.0 多 Provider 路由:CredentialPool 测试 ──────────────────────

    fn entry(label: &str, weight: u32) -> PoolEntry {
        PoolEntry {
            client: as_client(stub()),
            label: label.to_string(),
            weight,
        }
    }

    fn pool(entries: Vec<PoolEntry>) -> CredentialPool {
        CredentialPool { entries }
    }

    #[test]
    fn register_pool_creates_single_credential_pool() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        let nc = r.next_for("openai/gpt-4o", &[]).expect("next_for");
        assert_eq!(nc.label, "work");
        assert_eq!(nc.client.name(), "stub");
    }

    #[test]
    fn next_for_round_robins_through_weighted_pool() {
        let r = ModelRegistry::new();
        r.register_pool(
            "openai",
            pool(vec![
                entry("work", 1),
                entry("personal", 1),
                entry("backup", 1),
            ]),
        );
        let labels: Vec<String> = (0..6)
            .map(|_| r.next_for("openai/x", &[]).unwrap().label)
            .collect();
        // 3 entries weight=1:顺序应稳定循环 work → personal → backup → ...
        assert_eq!(
            labels,
            vec!["work", "personal", "backup", "work", "personal", "backup"]
        );
    }

    #[test]
    fn next_for_weighted_distribution() {
        // work weight=2, personal weight=1 → 6 次里 work 占 4 次,personal 2 次
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 2), entry("personal", 1)]));
        let mut work = 0;
        let mut personal = 0;
        for _ in 0..6 {
            match r.next_for("openai/x", &[]).unwrap().label.as_str() {
                "work" => work += 1,
                "personal" => personal += 1,
                _ => panic!("unexpected label"),
            }
        }
        assert_eq!(work, 4, "weight=2 应占 4/6");
        assert_eq!(personal, 2, "weight=1 应占 2/6");
    }

    #[test]
    fn next_for_excludes_listed_clients() {
        let r = ModelRegistry::new();
        let work_client = as_client(stub());
        let personal_client = as_client(stub());
        r.register_pool(
            "openai",
            pool(vec![
                PoolEntry {
                    client: work_client.clone(),
                    label: "work".into(),
                    weight: 1,
                },
                PoolEntry {
                    client: personal_client.clone(),
                    label: "personal".into(),
                    weight: 1,
                },
            ]),
        );
        // exclude work → 只剩 personal
        let nc = r.next_for("openai/x", &[work_client]).unwrap();
        assert_eq!(nc.label, "personal");
    }

    #[test]
    fn next_for_returns_none_when_all_excluded() {
        let r = ModelRegistry::new();
        let c1: Arc<dyn ModelClient> = as_client(stub());
        r.register_pool(
            "openai",
            pool(vec![PoolEntry {
                client: c1.clone(),
                label: "work".into(),
                weight: 1,
            }]),
        );
        // exclude 唯一的 entry → next_for 应返 None
        let nc = r.next_for("openai/x", &[c1]);
        assert!(nc.is_none());
    }

    #[test]
    fn next_for_skips_cooldown_entries() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1), entry("personal", 1)]));
        // work 进 cooldown 1 小时
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(3600),
            CooldownReason::Auth,
        );
        // 取 4 次,每次都应是 personal(work 被跳)
        for _ in 0..4 {
            let nc = r.next_for("openai/x", &[]).unwrap();
            assert_eq!(nc.label, "personal", "work 应被 cooldown 跳过");
        }
    }

    #[test]
    fn clear_cooldown_re_enables_credential() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(3600),
            CooldownReason::Auth,
        );
        assert!(r.next_for("openai/x", &[]).is_none());
        r.clear_cooldown("openai", "work");
        let nc = r.next_for("openai/x", &[]).unwrap();
        assert_eq!(nc.label, "work");
    }

    #[test]
    fn mark_cooldown_doubles_when_still_active() {
        // Phase 4 指数退避:第一次 60s cooldown 后**不 sleep** 立即第二次
        // 30s → 新 until ≈ now + max(60s × 2, 30s) = 120s,且
        // previous_until 留作审计。
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(60),
            CooldownReason::RateLimited {
                retry_after_ms: 60_000,
            },
        );
        // 立即第二次 mark(remaining ≈ 60s,requested = 30s)
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(30),
            CooldownReason::RateLimited {
                retry_after_ms: 30_000,
            },
        );
        // 验证:仍在 cooldown 且 healthy_clients 空(说明新 until > now)
        assert!(
            r.healthy_clients("openai/x").is_empty(),
            "backoff 后 credential 应仍在 cooldown"
        );
        // 验证 previous_until 字段:读 cooldowns map 内部
        let cd_map = r.cooldowns.read();
        let entry = cd_map
            .get("openai")
            .unwrap()
            .get(&("work".into(), None))
            .unwrap();
        assert!(
            entry.previous_until.is_some(),
            "second mark 应记录 previous_until"
        );
        // 新 until - now 应 ≈ 120s(允许浮点误差)
        let remaining = entry.until.saturating_duration_since(Instant::now());
        assert!(
            remaining >= Duration::from_secs(115) && remaining <= Duration::from_secs(125),
            "expected ~120s backoff, got {remaining:?}"
        );
    }

    #[test]
    fn mark_cooldown_uses_max_when_requested_larger() {
        // remaining 短(30s)但 requested 大(3600s)→ 应走 requested,
        // 不走 2 × remaining = 60s。
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(30),
            CooldownReason::RateLimited {
                retry_after_ms: 30_000,
            },
        );
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(3600),
            CooldownReason::Auth,
        );
        let cd_map = r.cooldowns.read();
        let entry = cd_map
            .get("openai")
            .unwrap()
            .get(&("work".into(), None))
            .unwrap();
        let remaining = entry.until.saturating_duration_since(Instant::now());
        // remaining ≈ 3600s(Auth),不应被截到 60s
        assert!(
            remaining >= Duration::from_secs(3590),
            "expected ~3600s (requested wins over 2x remaining), got {remaining:?}"
        );
    }

    #[test]
    fn mark_cooldown_caps_at_one_hour() {
        // 旧 cooldown 接近 1h,新 requested 0s → 2 × remaining > 1h → cap。
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(3600),
            CooldownReason::Auth,
        );
        // 立即再 mark(remaining ≈ 3600s,requested = 0)
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(0),
            CooldownReason::RateLimited { retry_after_ms: 0 },
        );
        let cd_map = r.cooldowns.read();
        let entry = cd_map
            .get("openai")
            .unwrap()
            .get(&("work".into(), None))
            .unwrap();
        let remaining = entry.until.saturating_duration_since(Instant::now());
        // cap 1h(3600s),不应超过
        assert!(
            remaining <= Duration::from_secs(3600),
            "cap should hold, got {remaining:?}"
        );
    }

    #[test]
    fn mark_cooldown_first_time_has_no_previous() {
        // 首次进 cooldown:previous_until = None。
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(60),
            CooldownReason::Auth,
        );
        let cd_map = r.cooldowns.read();
        let entry = cd_map
            .get("openai")
            .unwrap()
            .get(&("work".into(), None))
            .unwrap();
        assert!(entry.previous_until.is_none());
    }

    #[test]
    fn unregister_removes_provider() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        assert_eq!(r.list(), vec!["openai".to_string()]);
        r.unregister("openai");
        assert!(r.list().is_empty());
        assert!(r.next_for("openai/x", &[]).is_none());
    }

    #[test]
    fn upsert_credential_replaces_existing_label() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.upsert_credential("openai", entry("work", 5)); // 改 weight
        // weight=5 单 entry → 6 次都应拿 work
        for _ in 0..6 {
            assert_eq!(r.next_for("openai/x", &[]).unwrap().label, "work");
        }
    }

    #[test]
    fn upsert_credential_appends_new_label() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1)]));
        r.upsert_credential("openai", entry("personal", 1));
        let labels: Vec<String> = (0..4)
            .map(|_| r.next_for("openai/x", &[]).unwrap().label)
            .collect();
        // work + personal 循环
        assert_eq!(labels, vec!["work", "personal", "work", "personal"]);
    }

    #[test]
    fn remove_credential_drops_entry() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1), entry("personal", 1)]));
        r.remove_credential("openai", "work");
        // 只剩 personal
        for _ in 0..3 {
            assert_eq!(r.next_for("openai/x", &[]).unwrap().label, "personal");
        }
    }

    #[test]
    fn healthy_clients_excludes_cooldown() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("work", 1), entry("personal", 1)]));
        r.mark_cooldown(
            "openai",
            "work",
            Duration::from_secs(3600),
            CooldownReason::Auth,
        );
        let healthy = r.healthy_clients("openai/x");
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].label, "personal");
    }

    #[test]
    fn empty_pool_returns_none() {
        let r = ModelRegistry::new();
        // register_pool 不带 entries 也能跑(无 client → 全部不可用)
        r.register_pool("openai", CredentialPool::default());
        assert!(r.next_for("openai/x", &[]).is_none());
        assert!(r.healthy_clients("openai/x").is_empty());
    }

    #[test]
    fn unknown_provider_returns_none() {
        let r = ModelRegistry::new();
        assert!(r.next_for("missing/x", &[]).is_none());
        assert!(r.resolve("missing/x").is_none());
        assert!(r.get("missing").is_none());
    }

    /// v1.0.0-rc2: 内置 client 各自 override `provider_kind()`。
    /// 通过 `registry.next_for` 拿到 `NextClient`,再调其
    /// `client.provider_kind()` 验 enum 正确。
    #[test]
    fn provider_kind_stub_defaults_to_custom() {
        use crate::ProviderKind;

        let r = ModelRegistry::new();
        r.register_pool(
            "anthropic",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: as_client(stub()),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );

        // 测试 stub 默认 ProviderKind::Custom(未 override);真实 builtin
        // client 在 providers/{anthropic,openai,ollama}.rs 内 override,
        // 见各自 `impl ModelClient for XxxClient` 块的 `provider_kind`。
        // 此处验证 registry 层 NextClient 透传无误。
        let nc = r.next_for("anthropic/x", &[]).unwrap();
        assert_eq!(nc.client.provider_kind(), ProviderKind::Custom);

        // 真实 builtin client 的 override 验证见 providers/*/tests 模块,
        // 不在本 registry 单元测范围。
    }

    // ── v1.5:[active].credential 钉住(preferred label)──────────────

    /// preferred 条目可用时始终优先派位,且不消耗轮询游标。
    #[test]
    fn preferred_label_pins_selection() {
        let r = ModelRegistry::new();
        r.register_pool(
            "anthropic",
            pool(vec![entry("default", 1), entry("minimax", 1)]),
        );
        r.set_preferred("anthropic", "minimax");

        for _ in 0..5 {
            let nc = r.next_for("anthropic/x", &[]).unwrap();
            assert_eq!(nc.label, "minimax", "钉住后必须始终命中 minimax");
        }
        // 游标未被钉住派位消耗:解除钉住后从池首重新开始。
        r.clear_preferred("anthropic");
        assert_eq!(r.next_for("anthropic/x", &[]).unwrap().label, "default");
    }

    /// preferred 进 cooldown 后回落其余条目的加权轮询(failover);
    /// cooldown 过期前钉住条目不被选中,恢复后重新被钉住。
    #[test]
    fn preferred_in_cooldown_falls_over_to_rest() {
        let r = ModelRegistry::new();
        r.register_pool(
            "anthropic",
            pool(vec![entry("minimax", 1), entry("backup", 1)]),
        );
        r.set_preferred("anthropic", "minimax");
        r.mark_cooldown(
            "anthropic",
            "minimax",
            Duration::from_secs(60),
            CooldownReason::Auth,
        );

        assert_eq!(r.next_for("anthropic/x", &[]).unwrap().label, "backup");
        assert_eq!(r.next_for("anthropic/x", &[]).unwrap().label, "backup");
    }

    /// preferred label 未命中池内条目 → 静默回落全池轮询。
    #[test]
    fn unknown_preferred_label_falls_back_to_round_robin() {
        let r = ModelRegistry::new();
        r.register_pool("openai", pool(vec![entry("a", 1), entry("b", 1)]));
        r.set_preferred("openai", "ghost");
        let labels: Vec<String> = (0..4)
            .map(|_| r.next_for("openai/x", &[]).unwrap().label)
            .collect();
        assert!(labels.contains(&"a".to_string()) && labels.contains(&"b".to_string()));
    }

    /// 整池替换(register_pool)清掉旧 preferred;remove_credential 删除
    /// 钉住条目时一并解除。
    #[test]
    fn preferred_cleared_on_pool_replace_and_credential_remove() {
        let r = ModelRegistry::new();
        r.register_pool("anthropic", pool(vec![entry("a", 1)]));
        r.set_preferred("anthropic", "a");
        r.register_pool("anthropic", pool(vec![entry("b", 1)]));
        assert_eq!(r.preferred_label("anthropic"), None, "整池替换须清钉住");

        r.register_pool("openai", pool(vec![entry("x", 1), entry("y", 1)]));
        r.set_preferred("openai", "x");
        r.remove_credential("openai", "x");
        assert_eq!(r.preferred_label("openai"), None, "删除钉住条目须解除");

        // unregister 同样清理。
        r.set_preferred("anthropic", "b");
        r.unregister("anthropic");
        assert_eq!(r.preferred_label("anthropic"), None);
    }

    #[test]
    fn provider_name_extracts_prefix_without_fallback() {
        assert_eq!(
            ModelRegistry::provider_name("openai/gpt-4o"),
            Some("openai")
        );
        assert_eq!(ModelRegistry::provider_name("mock/mock-1"), Some("mock"));
        assert_eq!(ModelRegistry::provider_name("claude-3"), None);
        assert_eq!(ModelRegistry::model_name("openai/gpt-4o"), "gpt-4o");
    }

    #[test]
    fn model_scoped_cooldown_isolates_affected_model_while_keeping_sibling_models_alive() {
        let r = ModelRegistry::new();
        r.register_pool("provider-a", pool(vec![entry("k1", 1)]));

        r.mark_model_cooldown(
            "provider-a",
            "k1",
            "model-alpha",
            Duration::from_secs(60),
            CooldownReason::RateLimited {
                retry_after_ms: 60_000,
            },
        );

        assert!(
            r.next_for("provider-a/model-alpha", &[]).is_none(),
            "被三元组冷却命中的 model 必须被跳过"
        );
        assert_eq!(
            r.next_for("provider-a/model-beta", &[]).unwrap().label,
            "k1",
            "同凭据下的其他模型必须保持可用"
        );

        // 全局凭据冷却仍作用于所有模型。
        r.mark_cooldown(
            "provider-a",
            "k1",
            Duration::from_secs(60),
            CooldownReason::Auth,
        );
        assert!(r.next_for("provider-a/model-beta", &[]).is_none());
    }

    #[test]
    fn circuit_breaker_opens_after_threshold_and_recovers_in_half_open() {
        let r = ModelRegistry::with_circuit_breaker_config(CircuitBreakerConfig {
            failure_threshold: 2,
            base_open_duration: Duration::from_millis(30),
            max_open_duration: Duration::from_millis(120),
        });
        r.register_pool("provider-a", pool(vec![entry("k1", 1)]));

        assert_eq!(
            r.record_provider_transient_failure("provider-a"),
            CircuitState::Closed
        );
        assert!(r.next_for("provider-a/model-alpha", &[]).is_some());

        assert_eq!(
            r.record_provider_transient_failure("provider-a"),
            CircuitState::Open
        );
        assert!(
            r.next_for("provider-a/model-alpha", &[]).is_none(),
            "熔断开启后 next_for 必须直接快速失败"
        );

        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(
            r.circuit_breaker_snapshot("provider-a").state,
            CircuitState::HalfOpen
        );
        assert!(
            r.next_for("provider-a/model-alpha", &[]).is_some(),
            "半开状态应允许单次探测"
        );
        r.record_provider_success("provider-a");
        assert_eq!(
            r.circuit_breaker_snapshot("provider-a").state,
            CircuitState::Closed
        );
    }
}
