//! `wasm` —— WASM 组件插件宿主(wasmtime 组件模型)。
//!
//! 面向社区插件生态:任何语言(Rust / TypeScript / Python / Go …)按
//! `crates/resources/wasm/wit/plugin.wit` 契约产出单个 `.wasm` 组件,
//! 经 plugin manifest 声明后由本 crate 进程内实例化 —— 零子进程、零 JSON-RPC 样板。
//!
//! ## 关键设计
//!
//! - **JSON 字符串 ABI**:进出均为 JSON 文本(契约见 wit 注释与
//!   docs/plugins/dev-guide.md),动态语言作者无需生成强类型绑定。
//! - **确定性超时**:进程级单例 `Engine` 开启 epoch 中断,后台线程
//!   定期推进 epoch;每次调用按 [`DEFAULT_CALL_DEADLINE`] 设定
//!   deadline,超时立即截断,绝不 panic 主进程。
//! - **fail-closed**:hook 调用超时 / `Err` / 非法 JSON / 缺 `action`
//!   一律 Deny(与 shell hook 同语义);tool 报错即 `is_error = true`。
//! - **权限**:WASM 工具经既有外部工具 floor = `Prompt` 注册,与 MCP
//!   工具同基线 —— 组件声明 `Auto` 不会生效。
//! - **沙箱边界**:组件默认无 FS / 无网络 / 无环境变量(空 store)。

pub mod security;
pub use security::{
    HostHttpConfig, WasmSignatureSidecar, WasmTrustPolicy, decode_hex, encode_hex,
    execute_host_http, sha256_hex, sidecar_path_for, sign_wasm_bytes_ed25519,
    verify_wasm_file_signature, verify_wasm_file_signature_bytes,
};

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine as WasmEngine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::WasiCtx;

use zhuye_hooks::{
    DecisionParseOptions, HookContext, HookDecision, HookError, HookEvent,
    parse_decision_json_value,
};
use zhuye_protocol::ToolOutput;
use zhuye_tools::ToolContext;

/// 单次导出调用的默认 deadline(epoch 中断)。超过即截断 —— hook 按
/// Deny、tool 按 `is_error` 处理(fail-closed)。
pub const DEFAULT_CALL_DEADLINE: Duration = Duration::from_secs(30);

/// epoch ticker 的推进间隔。deadline 以 epoch 计(1 epoch ≈ 此间隔),
/// 精度足够(超时误差 ≤ 10ms)。
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// epoch tick 的毫秒数(set_epoch_deadline 以 tick 计,换算用)。
const EPOCH_TICK_MS: u64 = 10;

wasmtime::component::bindgen!({
    path: "wit",
    world: "zhuye:plugin/zhuye-hook@0.1.0",
});

wasmtime::component::bindgen!({
    path: "wit",
    world: "zhuye:plugin/zhuye-tool@0.1.0",
});

mod wit_v2_hook {
    wasmtime::component::bindgen!({
        path: "wit/v0.2.0",
        world: "zhuye:plugin/zhuye-hook@0.2.0",
    });
}

mod wit_v2_tool {
    wasmtime::component::bindgen!({
        path: "wit/v0.2.0",
        world: "zhuye:plugin/zhuye-tool@0.2.0",
    });
}

mod wit_v3_hook {
    wasmtime::component::bindgen!({
        path: "wit/v0.3.0",
        world: "zhuye:plugin/zhuye-hook@0.3.0",
    });
}

mod wit_v3_tool {
    wasmtime::component::bindgen!({
        path: "wit/v0.3.0",
        world: "zhuye:plugin/zhuye-tool@0.3.0",
    });
}

mod wit_v3_prompt {
    wasmtime::component::bindgen!({
        path: "wit/v0.3.0",
        world: "zhuye:plugin/zhuye-prompt-contributor@0.3.0",
    });
}

/// 单个 WASM 插件实例的会话期 KV 键数上限(防恶意组件撑爆宿主内存)。
pub const MAX_KV_KEYS: usize = 64;
/// 单个 WASM 插件实例的会话期 KV 总字节上限(key + value <= 64 KiB)。
pub const MAX_KV_TOTAL_BYTES: usize = 64 * 1024;
/// WASM 工具 `describe.timeout_ms` 允许声明的最大超时上限（5 分钟），防止恶意组件设无穷等待。
pub const MAX_WASM_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

/// WASM 插件 KV 配额上限（支持由宿主 `[plugins.wasm]` 配置按需调优）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvLimits {
    pub max_keys: usize,
    pub max_total_bytes: usize,
}

impl Default for KvLimits {
    fn default() -> Self {
        Self {
            max_keys: MAX_KV_KEYS,
            max_total_bytes: MAX_KV_TOTAL_BYTES,
        }
    }
}

/// WASM 插件跨调用有界 KV 存储（支持会话内存态或原子落盘持久化）。
#[derive(Debug, Clone)]
pub struct PluginKvStore {
    inner: Arc<Mutex<BTreeMap<String, String>>>,
    persist_path: Option<Arc<PathBuf>>,
    limits: KvLimits,
}

impl Default for PluginKvStore {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BTreeMap::new())),
            persist_path: None,
            limits: KvLimits::default(),
        }
    }
}

impl PluginKvStore {
    /// 创建一个空的有界内存 KV 存储实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用自定义配额创建有界内存 KV 存储实例。
    pub fn new_with_limits(limits: KvLimits) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BTreeMap::new())),
            persist_path: None,
            limits,
        }
    }

    /// 打开带原子持久化文件的有界 KV 存储（重启恢复且不超过键数与字节上限）。
    pub fn open_persisted(path: impl Into<PathBuf>) -> Result<Self, String> {
        Self::open_persisted_with_limits(path, KvLimits::default())
    }

    /// 使用自定义配额打开带原子持久化文件的有界 KV 存储。
    pub fn open_persisted_with_limits(
        path: impl Into<PathBuf>,
        limits: KvLimits,
    ) -> Result<Self, String> {
        let path = path.into();
        let mut map = BTreeMap::new();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("读取持久化 KV {}: {e}", path.display()))?;
            let loaded: BTreeMap<String, String> = serde_json::from_str(&raw)
                .map_err(|e| format!("解析持久化 KV {}: {e}", path.display()))?;
            if loaded.len() > limits.max_keys {
                return Err(format!("kv key limit exceeded (max {})", limits.max_keys));
            }
            let total_bytes: usize = loaded.iter().map(|(k, v)| k.len() + v.len()).sum();
            if total_bytes > limits.max_total_bytes {
                return Err(format!(
                    "kv byte limit exceeded (max {} bytes)",
                    limits.max_total_bytes
                ));
            }
            map = loaded;
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(map)),
            persist_path: Some(Arc::new(path)),
            limits,
        })
    }

    fn flush_if_persisted(&self, map: &BTreeMap<String, String>) -> Result<(), String> {
        let Some(path) = &self.persist_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 KV 目录 {}: {e}", parent.display()))?;
        }
        let encoded =
            serde_json::to_vec_pretty(map).map_err(|e| format!("序列化持久化 KV 失败: {e}"))?;
        zhuye_fs::write_atomic(path, &encoded)
            .map_err(|e| format!("原子落盘持久化 KV {}: {e}", path.display()))
    }

    /// 读取键对应的字符串值。
    pub fn get(&self, key: &str) -> Option<String> {
        let guard = self.inner.lock().ok()?;
        guard.get(key).cloned()
    }

    /// 写入键值,超出键数或总字节上限时返回错误而不破坏已有数据。
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "kv store mutex poisoned".to_string())?;
        let new_keys = guard.len() + usize::from(!guard.contains_key(key));
        if new_keys > self.limits.max_keys {
            return Err(format!(
                "kv key limit exceeded (max {})",
                self.limits.max_keys
            ));
        }
        let prev_bytes = guard
            .get(key)
            .map_or(0, |old| key.len().saturating_add(old.len()));
        let curr_bytes: usize = guard
            .iter()
            .map(|(k, v)| k.len().saturating_add(v.len()))
            .sum();
        let next_bytes = curr_bytes
            .saturating_sub(prev_bytes)
            .saturating_add(key.len())
            .saturating_add(value.len());
        if next_bytes > self.limits.max_total_bytes {
            return Err(format!(
                "kv byte limit exceeded (max {} bytes)",
                self.limits.max_total_bytes
            ));
        }
        let prev_val = guard.insert(key.to_string(), value.to_string());
        if let Err(err) = self.flush_if_persisted(&guard) {
            // 修复原因/依据：原子落盘失败时回滚内存快照，保证内存与磁盘一致。
            match prev_val {
                Some(old) => {
                    guard.insert(key.to_string(), old);
                }
                None => {
                    guard.remove(key);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// 枚举当前所有键名（按字典序稳定返回）。
    pub fn list_keys(&self) -> Vec<String> {
        self.inner
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.keys().cloned().collect())
    }

    /// 清空当前插件 KV 存储中的所有键值（持久化模式下同步原子落盘，失败则回滚）。
    pub fn clear(&self) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "kv store mutex poisoned".to_string())?;
        if guard.is_empty() {
            return Ok(());
        }
        let backup = guard.clone();
        guard.clear();
        if let Err(err) = self.flush_if_persisted(&guard) {
            *guard = backup;
            return Err(err);
        }
        Ok(())
    }

    /// 返回当前键数与字节上限配置。
    pub fn limits(&self) -> KvLimits {
        self.limits
    }

    /// 删除指定键,若原本存在则返回 `true`。
    pub fn delete(&self, key: &str) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        let removed = guard.remove(key);
        if removed.is_some() {
            if self.flush_if_persisted(&guard).is_err() {
                if let Some(old) = removed {
                    guard.insert(key.to_string(), old);
                }
                return false;
            }
            true
        } else {
            false
        }
    }

    /// 返回当前键数量(便于调试与测试断言)。
    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.len())
    }

    /// 判断 KV 存储是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// 两个 world 均无 import(纯计算沙箱):linker 无需额外 define。
// 生成类型:zhuye_hook::ZhuyeHookWorld / zhuye_tool::ZhuyeToolWorld
// (bindgen 按包名分层)。

/// 进程级按需 epoch ticker 同步器：零活跃 WASM 调用时条件变量挂起，避免空转唤醒。
struct EpochTickerState {
    active_calls: Mutex<usize>,
    cv: Condvar,
}

static EPOCH_TICKER: std::sync::OnceLock<Arc<EpochTickerState>> = std::sync::OnceLock::new();

struct ActiveEpochGuard(&'static Arc<EpochTickerState>);

impl ActiveEpochGuard {
    fn enter() -> Self {
        let state = EPOCH_TICKER.get_or_init(|| {
            Arc::new(EpochTickerState {
                active_calls: Mutex::new(0),
                cv: Condvar::new(),
            })
        });
        let mut active = state.active_calls.lock().unwrap_or_else(|e| e.into_inner());
        *active += 1;
        state.cv.notify_all();
        drop(active);
        Self(state)
    }
}

impl Drop for ActiveEpochGuard {
    fn drop(&mut self) {
        let mut active = self
            .0
            .active_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
    }
}

static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static PRE_INSTANTIATIONS: AtomicU64 = AtomicU64::new(0);

/// WASM 宿主编译缓存与预实例化复用指标快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WasmHostMetrics {
    pub component_cache_hits: u64,
    pub component_cache_misses: u64,
    pub component_cache_entries: usize,
    pub pre_instantiations: u64,
}

/// 读取进程级 WASM 组件缓存命中率与 `InstancePre` 预实例化统计快照。
pub fn wasm_host_metrics() -> WasmHostMetrics {
    let entries = COMPONENT_CACHE
        .get()
        .and_then(|m| m.lock().ok())
        .map_or(0, |g| g.len());
    WasmHostMetrics {
        component_cache_hits: CACHE_HITS.load(Ordering::Relaxed),
        component_cache_misses: CACHE_MISSES.load(Ordering::Relaxed),
        component_cache_entries: entries,
        pre_instantiations: PRE_INSTANTIATIONS.load(Ordering::Relaxed),
    }
}

/// 进程级单例引擎(epoch 中断开启 + 按需 ticker 线程；支持环境变量调优线性内存与预实例化缓存)。
pub fn shared_engine() -> &'static WasmEngine {
    static ENGINE: std::sync::OnceLock<WasmEngine> = std::sync::OnceLock::new();
    let engine = ENGINE.get_or_init(|| {
        let mut cfg = Config::new();
        cfg.wasm_component_model(true);
        cfg.epoch_interruption(true);
        WasmEngine::new(&cfg).expect("wasmtime engine 初始化")
    });
    let state = EPOCH_TICKER.get_or_init(|| {
        Arc::new(EpochTickerState {
            active_calls: Mutex::new(0),
            cv: Condvar::new(),
        })
    });
    static TICKER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    TICKER.get_or_init(|| {
        let state = Arc::clone(state);
        std::thread::spawn(move || {
            loop {
                {
                    let mut active = state.active_calls.lock().unwrap_or_else(|e| e.into_inner());
                    while *active == 0 {
                        active = state.cv.wait(active).unwrap_or_else(|e| e.into_inner());
                    }
                }
                std::thread::sleep(EPOCH_TICK);
                engine.increment_epoch();
            }
        });
    });
    engine
}

/// 单个 WASM guest 调用的最大线性内存（64 MiB），防恶意组件 OOM。
const MAX_GUEST_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// WASM guest 返回字符串上限（1 MiB），防超大 JSON 串打爆解析内存。
const MAX_GUEST_STR_BYTES: usize = 1024 * 1024;

/// 进程级 Hook Linker（WASI + `@0.2.0` + `@0.3.0 host-context / host-http`），只构建并绑定宿主符号一次。
fn shared_hook_linker() -> Result<&'static Linker<HostState>, String> {
    static LINKER: std::sync::OnceLock<Result<Linker<HostState>, String>> =
        std::sync::OnceLock::new();
    LINKER
        .get_or_init(|| {
            let mut linker = Linker::new(shared_engine());
            // wasi:io/poll 隐式 imports(wasip2 规范)由 wasmtime-wasi 提供(sync 实现)。
            wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| format!("{e}"))?;
            wit_v2_hook::ZhuyeHook::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
                &mut linker,
                |state| state,
            )
            .map_err(|e| format!("{e}"))?;
            wit_v3_hook::ZhuyeHook::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
                &mut linker,
                |state| state,
            )
            .map_err(|e| format!("{e}"))?;
            Ok(linker)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 进程级 Tool Linker（WASI + `@0.2.0` + `@0.3.0 host-context / host-http`），只构建并绑定宿主符号一次。
fn shared_tool_linker() -> Result<&'static Linker<HostState>, String> {
    static LINKER: std::sync::OnceLock<Result<Linker<HostState>, String>> =
        std::sync::OnceLock::new();
    LINKER
        .get_or_init(|| {
            let mut linker = Linker::new(shared_engine());
            wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| format!("{e}"))?;
            wit_v2_tool::ZhuyeTool::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
                &mut linker,
                |state| state,
            )
            .map_err(|e| format!("{e}"))?;
            wit_v3_tool::ZhuyeTool::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
                &mut linker,
                |state| state,
            )
            .map_err(|e| format!("{e}"))?;
            Ok(linker)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 进程级 PromptContributor Linker（WASI + `@0.3.0 host-context`）。
fn shared_prompt_linker() -> Result<&'static Linker<HostState>, String> {
    static LINKER: std::sync::OnceLock<Result<Linker<HostState>, String>> =
        std::sync::OnceLock::new();
    LINKER
        .get_or_init(|| {
            let mut linker = Linker::new(shared_engine());
            wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| format!("{e}"))?;
            wit_v3_prompt::ZhuyePromptContributor::add_to_linker::<
                _,
                wasmtime::component::HasSelf<_>,
            >(&mut linker, |state| state)
            .map_err(|e| format!("{e}"))?;
            Ok(linker)
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Clone)]
enum HookPre {
    V3(wit_v3_hook::ZhuyeHookPre<HostState>),
    V2(wit_v2_hook::ZhuyeHookPre<HostState>),
    V1(ZhuyeHookPre<HostState>),
}

#[derive(Clone)]
enum ToolPre {
    V3(wit_v3_tool::ZhuyeToolPre<HostState>),
    V2(wit_v2_tool::ZhuyeToolPre<HostState>),
    V1(ZhuyeToolPre<HostState>),
}

type SharedToolPre = Arc<std::sync::OnceLock<Result<ToolPre, String>>>;

fn get_or_init_hook_pre(
    component: &Component,
    cell: &std::sync::OnceLock<Result<HookPre, String>>,
) -> Result<HookPre, String> {
    cell.get_or_init(|| {
        let linker = shared_hook_linker()?;
        let instance_pre = linker
            .instantiate_pre(component)
            .map_err(|e| format!("{e}"))?;
        PRE_INSTANTIATIONS.fetch_add(1, Ordering::Relaxed);
        if let Ok(pre) = wit_v3_hook::ZhuyeHookPre::new(instance_pre.clone()) {
            Ok(HookPre::V3(pre))
        } else if let Ok(pre) = wit_v2_hook::ZhuyeHookPre::new(instance_pre.clone()) {
            Ok(HookPre::V2(pre))
        } else {
            ZhuyeHookPre::new(instance_pre)
                .map(HookPre::V1)
                .map_err(|e| format!("{e}"))
        }
    })
    .clone()
}

fn get_or_init_tool_pre(
    component: &Component,
    cell: &std::sync::OnceLock<Result<ToolPre, String>>,
) -> Result<ToolPre, String> {
    cell.get_or_init(|| {
        let linker = shared_tool_linker()?;
        let instance_pre = linker
            .instantiate_pre(component)
            .map_err(|e| format!("{e}"))?;
        PRE_INSTANTIATIONS.fetch_add(1, Ordering::Relaxed);
        if let Ok(pre) = wit_v3_tool::ZhuyeToolPre::new(instance_pre.clone()) {
            Ok(ToolPre::V3(pre))
        } else if let Ok(pre) = wit_v2_tool::ZhuyeToolPre::new(instance_pre.clone()) {
            Ok(ToolPre::V2(pre))
        } else {
            ZhuyeToolPre::new(instance_pre)
                .map(ToolPre::V1)
                .map_err(|e| format!("{e}"))
        }
    })
    .clone()
}

/// Store 数据:WASI 上下文(wasip2 组件规范隐式 import `wasi:io/poll`;
/// guest 经 wasip2 target 产出时必带)。默认无 stdio / 无 FS / 无 env
/// —— 组件拿不到任何宿主能力（`@0.3.0` 增加受控 `host-http` 域名白名单）。
struct HostState {
    wasi: WasiCtx,
    table: wasmtime::component::ResourceTable,
    config_json: Arc<String>,
    kv_store: PluginKvStore,
    http_config: Arc<HostHttpConfig>,
    limits: StoreLimits,
}

impl wasmtime_wasi::WasiView for HostState {
    fn ctx(&mut self) -> wasmtime_wasi::WasiCtxView<'_> {
        wasmtime_wasi::WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

macro_rules! impl_v2_host_context {
    ($mod_path:ident) => {
        impl $mod_path::zhuye::plugin::host_context::Host for HostState {
            fn get_config(&mut self) -> String {
                self.config_json.as_ref().clone()
            }

            fn state_get(&mut self, key: String) -> Option<String> {
                self.kv_store.get(&key)
            }

            fn state_set(&mut self, key: String, value: String) -> Result<(), String> {
                self.kv_store.set(&key, &value)
            }

            fn state_delete(&mut self, key: String) -> bool {
                self.kv_store.delete(&key)
            }
        }
    };
}

macro_rules! impl_v3_host_http {
    ($mod_path:ident) => {
        impl $mod_path::zhuye::plugin::host_http::Host for HostState {
            fn request(
                &mut self,
                method: String,
                url: String,
                headers_json: String,
                body: String,
            ) -> Result<String, String> {
                execute_host_http(&self.http_config, &method, &url, &headers_json, &body)
            }
        }
    };
}

impl_v2_host_context!(wit_v2_hook);
impl_v2_host_context!(wit_v2_tool);
impl_v2_host_context!(wit_v3_hook);
impl_v2_host_context!(wit_v3_tool);
impl_v2_host_context!(wit_v3_prompt);
impl_v3_host_http!(wit_v3_hook);
impl_v3_host_http!(wit_v3_tool);

impl HostState {
    fn with_context(
        config_json: Arc<String>,
        kv_store: PluginKvStore,
        http_config: Arc<HostHttpConfig>,
    ) -> Self {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_GUEST_MEMORY_BYTES)
            .tables(16)
            .instances(8)
            .build();
        Self {
            wasi: wasmtime_wasi::WasiCtxBuilder::new().build(),
            table: wasmtime::component::ResourceTable::new(),
            config_json,
            kv_store,
            http_config,
            limits,
        }
    }
}

fn deadline_ticks_from(d: Duration) -> u64 {
    if d.is_zero() {
        0
    } else {
        // 修复原因/依据：避免超大 Duration 的 u128 毫秒值直接 `as u64` 截断为小值甚至 0 触发立即超时。
        let millis = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        (millis / EPOCH_TICK_MS).max(1)
    }
}

fn new_bounded_store(
    engine: &WasmEngine,
    config_json: Arc<String>,
    kv_store: PluginKvStore,
    http_config: Arc<HostHttpConfig>,
    deadline_ticks: u64,
) -> Store<HostState> {
    new_bounded_store_with_cancel(
        engine,
        config_json,
        kv_store,
        http_config,
        deadline_ticks,
        None,
    )
}

fn new_bounded_store_with_cancel(
    engine: &WasmEngine,
    config_json: Arc<String>,
    kv_store: PluginKvStore,
    http_config: Arc<HostHttpConfig>,
    deadline_ticks: u64,
    cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Store<HostState> {
    let mut store = Store::new(
        engine,
        HostState::with_context(config_json, kv_store, http_config),
    );
    store.limiter(|s| &mut s.limits);
    if deadline_ticks == 0 {
        store.set_epoch_deadline(0);
    } else if let Some(flag) = cancel_flag {
        if flag.load(std::sync::atomic::Ordering::Acquire) {
            store.set_epoch_deadline(0);
        } else {
            let mut remaining = deadline_ticks;
            store.set_epoch_deadline(1);
            // 修复原因/依据：此前 `WasmTool::execute` 在取消分支仅提前 return，未向 Wasmtime Store
            // 通知终止，导致 `spawn_blocking` 后台线程持续满载运行到 30s deadline。
            // 现逐 epoch tick 轮询取消标志并在取消或耗尽 ticks 时立即 trap，快速释放工作线程。
            store.epoch_deadline_callback(move |_ctx| {
                if flag.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(wasmtime::Error::msg("wasm execution cancelled"));
                }
                remaining = remaining.saturating_sub(1);
                if remaining == 0 {
                    Err(wasmtime::Error::msg("wasm epoch deadline exceeded"))
                } else {
                    Ok(wasmtime::UpdateDeadline::Continue(1))
                }
            });
        }
    } else {
        store.set_epoch_deadline(deadline_ticks);
    }
    store
}

/// 在 `spawn_blocking` 中运行阻塞式 WASM 调用，并支持取消信号发生时主动推进 epoch 抢占中断后台执行。
async fn execute_blocking_with_cancel<F, T, CFut>(
    already_cancelled: bool,
    cancelled: CFut,
    f: F,
) -> Result<T, zhuye_protocol::ToolError>
where
    F: FnOnce(Arc<std::sync::atomic::AtomicBool>) -> T + Send + 'static,
    T: Send + 'static,
    CFut: std::future::Future<Output = ()>,
{
    if already_cancelled {
        return Err(zhuye_protocol::ToolError::Cancelled);
    }
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag_for_worker = Arc::clone(&cancel_flag);
    let mut handle = tokio::task::spawn_blocking(move || f(flag_for_worker));
    tokio::select! {
        biased;
        _ = cancelled => {
            cancel_flag.store(true, std::sync::atomic::Ordering::Release);
            shared_engine().increment_epoch();
            let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
            Err(zhuye_protocol::ToolError::Cancelled)
        }
        joined = &mut handle => joined.map_err(|e| {
            zhuye_protocol::ToolError::Execution(format!("wasm tool: blocking join: {e}"))
        }),
    }
}

/// 已编译 WASM 组件缓存键：规范路径 + 文件长度 + 修改时间戳（纳秒）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ComponentCacheKey {
    path: PathBuf,
    len: u64,
    modified_nanos: Option<u128>,
}

/// 进程级已编译组件缓存上限（防止频繁创建临时组件时无限增长）。
const MAX_COMPONENT_CACHE_ENTRIES: usize = 128;

/// 进程级已编译组件缓存（`Component` 内部由 `Arc` 托管，命中克隆成本极低）。
static COMPONENT_CACHE: OnceLock<Mutex<HashMap<ComponentCacheKey, Component>>> = OnceLock::new();

fn component_cache_key(path: &Path) -> Option<ComponentCacheKey> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canonical).ok()?;
    let modified_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Some(ComponentCacheKey {
        path: canonical,
        len: meta.len(),
        modified_nanos,
    })
}

/// 从文件加载组件并做契约校验(编译期即可发现非 zhuye 世界 / 损坏
/// 组件 —— 挂载期显式报错,不延后到首次调用)。
///
/// 相同路径、文件长度与修改时间的组件复用内存编译缓存；文件内容变化时自动重新编译。
pub fn load_component(path: &Path) -> Result<Component, WasmError> {
    load_component_verified(path, &WasmTrustPolicy::Off)
}

/// 按信任策略验证签名与完整性后从文件加载组件（支持内存缓存与复用命中计数）。
pub fn load_component_verified(
    path: &Path,
    policy: &WasmTrustPolicy,
) -> Result<Component, WasmError> {
    // 修复原因/依据: 先执行签名/摘要 fail-closed 校验并直接复用已验签字节编译，
    // 消除验签与 Component::from_file 双读之间的 TOCTOU 文件替换窗口。
    let verified_bytes = verify_wasm_file_signature_bytes(path, policy)?;
    let cache = COMPONENT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = component_cache_key(path);
    if let Some(ref k) = key
        && let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(k)
    {
        CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(cached.clone());
    }
    CACHE_MISSES.fetch_add(1, Ordering::Relaxed);

    let component =
        Component::new(shared_engine(), &verified_bytes).map_err(WasmError::Component)?;
    if let Some(k) = key
        && let Ok(mut guard) = cache.lock()
    {
        // 移除同路径的旧版本缓存，再做容量兜底，确保长期运行不累积陈旧条目。
        guard.retain(|existing, _| existing.path != k.path);
        if guard.len() >= MAX_COMPONENT_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(k, component.clone());
    }
    Ok(component)
}

/// 宿主侧错误。
#[derive(Debug, thiserror::Error)]
pub enum WasmError {
    /// 组件编译 / 加载失败(非 wasm 组件、非 zhuye 世界、文件损坏)。
    #[error("wasm component load failed: {0}")]
    Component(#[source] wasmtime::Error),
    /// 导出调用失败(超时 trap / guest 显式 Err / 实例化失败)。
    #[error("wasm call failed: {0}")]
    Call(String),
    /// 决策 / 声明 / 输出 JSON 解析失败(fail-closed 由调用方决定)。
    #[error("wasm json invalid: {0}")]
    Json(String),
}

// ── WasmHook:进程内 hook(zhuye-hook 世界)──────────────────────────

/// 进程内 WASM hook:实现 [`zhuye_hooks::Hook`],决策 JSON 协议兼容
/// shell hook 的 stdout 协议(见 [`decision_from_json`] 的双键解析;
/// 超时 / `Err` / 非法 JSON → Deny,保持 fail-closed)。
pub struct WasmHook {
    component: Component,
    pre: Arc<std::sync::OnceLock<Result<HookPre, String>>>,
    name: String,
    /// 订阅的事件 kind(来自 hooks.json 的 event 名,loader 传入)。
    /// 引擎按 `events()` 过滤派发 —— 返回空切片会让 hook 永远不被调用
    /// (此前如此,整条链路静默失效)。
    kind: zhuye_hooks::HookEventKind,
    /// 工具名 matcher(hooks.json 的 `matcher`,与 ShellHook 同语义)。
    matcher: Option<String>,
    deadline: Duration,
    /// 合并默认值与 `[plugins.config.<name>]` 后的 JSON 配置字符串(透传给 `host-context::get-config`)。
    config_json: Arc<String>,
    /// 插件实例共享的会话期内存 KV(透传给 `host-context::state-*`)。
    kv_store: PluginKvStore,
    /// `@0.3.0 host-http` 出站白名单配置（默认 `DenyAll`）。
    http_config: Arc<HostHttpConfig>,
}

impl WasmHook {
    /// 从 `.wasm` 文件构造（按默认 Off 签名策略）。
    pub fn from_file(
        path: &Path,
        name: impl Into<String>,
        kind: zhuye_hooks::HookEventKind,
        matcher: Option<String>,
    ) -> Result<Self, WasmError> {
        Self::from_file_with_trust(path, name, kind, matcher, &WasmTrustPolicy::Off)
    }

    /// 显式带 [`WasmTrustPolicy`] 从 `.wasm` 文件构造 Hook（严格模式在加载期直接 fail-closed）。
    pub fn from_file_with_trust(
        path: &Path,
        name: impl Into<String>,
        kind: zhuye_hooks::HookEventKind,
        matcher: Option<String>,
        policy: &WasmTrustPolicy,
    ) -> Result<Self, WasmError> {
        Ok(Self {
            component: load_component_verified(path, policy)?,
            pre: Arc::new(std::sync::OnceLock::new()),
            name: name.into(),
            kind,
            matcher,
            deadline: DEFAULT_CALL_DEADLINE,
            config_json: Arc::new("{}".to_string()),
            kv_store: PluginKvStore::new(),
            http_config: Arc::new(HostHttpConfig::default()),
        })
    }

    /// 配置 `@0.3.0 host-http` 域名白名单出站策略。
    pub fn with_http_config(mut self, http_config: HostHttpConfig) -> Self {
        self.http_config = Arc::new(http_config);
        self
    }

    /// 自定义 deadline(测试用;生产默认 [`DEFAULT_CALL_DEADLINE`])。
    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d;
        self
    }

    /// 注入插件配置 JSON(供 `zhuye:plugin@0.2.0/host-context::get-config` 读取)。
    pub fn with_config_json(mut self, config_json: impl Into<String>) -> Self {
        let s = config_json.into();
        if !s.is_empty() {
            self.config_json = Arc::new(s);
        }
        self
    }

    /// 注入共享的插件有界内存 KV 实例(供 `zhuye:plugin@0.2.0/host-context::state-*` 跨轮读写)。
    pub fn with_kv_store(mut self, kv_store: PluginKvStore) -> Self {
        self.kv_store = kv_store;
        self
    }
}

impl std::fmt::Debug for WasmHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmHook")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// 决策 JSON → [`HookDecision`]。
///
/// 协议兼容两套字段(wit 注释与 docs/plugins/overview.md 承诺「与 shell hook 的
/// stdout 协议逐字段一致」,宿主必须兑现):
/// - 决策键:`action`(wasm 原生)或 `decision`(shell 协议);
/// - 取值:`allow` / `ok` / 缺省 → Allow(hook 未表达拒绝,保留空对象兼容性);
///   `deny` / `block` → Deny;`ask` → Ask;
///   `inject` / `message` → InjectMessage(内容键 `content` 回落 `reason`);
///   未知值 → Deny(fail-closed,避免拼写错误静默放行);
/// - wasm 扩展:`modify_args`(带 `args` 对象改写工具入参)。
///
/// 非法 JSON → Deny(fail-closed,与 shell 的「非 JSON 当信息性输出放行」
/// 不同:wasm 契约明确要求返回决策 JSON,非法即组件缺陷)。
fn decision_from_json(json: &str, hook_name: &str) -> HookDecision {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return HookDecision::Allow;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return HookDecision::Deny {
            reason: format!("wasm hook: 决策 JSON 非法: {trimmed}"),
        };
    };
    if !v.is_object() {
        return HookDecision::Deny {
            reason: format!("wasm hook: 决策必须是 JSON 对象: {trimmed}"),
        };
    }
    parse_decision_json_value(
        &v,
        DecisionParseOptions {
            hook_name,
            source_label: "wasm hook",
            strict_modify_args: true,
            raw_fallback: None,
        },
    )
}

/// 序列化 hook 事件，并在缺少 `workspace` 时注入当前会话工作区路径。
fn serialize_event_with_context(
    event: &HookEvent,
    context: Option<&HookContext>,
) -> Result<String, HookError> {
    let mut payload = serde_json::to_value(event)
        .map_err(|e| HookError::Other(format!("wasm hook: 事件序列化失败: {e}")))?;
    if let Some(context) = context
        && let Some(object) = payload.as_object_mut()
    {
        // Stop 等事件本身不携带 workspace；补充当前会话工作区路径，避免 WASM 组件只能按空目录处理。
        object.insert("workspace".into(), serde_json::json!(context.workspace));
    }
    serde_json::to_string(&payload)
        .map_err(|e| HookError::Other(format!("wasm hook: 事件序列化失败: {e}")))
}

#[async_trait]
impl zhuye_hooks::Hook for WasmHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "WASM 组件 hook(进程内,JSON 决策协议)"
    }

    // 引擎 dispatch 按 events() 过滤(`[].contains(kind)` 恒 false),
    // 必须如实返回 hooks.json 声明的 kind;matcher 在 handle 内消化
    // (与 ShellHook 同款两段式)。
    fn events(&self) -> &[zhuye_hooks::HookEventKind] {
        std::slice::from_ref(&self.kind)
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        self.handle_with_context(event, None).await
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, HookError> {
        // matcher:仅对携带工具名的三类事件生效(与 ShellHook::matcher_allows 完全同语义)。
        // 修复原因/依据:
        // 1) 此前漏匹配 PostToolUseFailure 的 tool 字段;
        // 2) 此前用 `tool.is_some_and(...)` 判定,导致非工具事件(Stop / UserPromptSubmit 等)
        //    在 hooks.json 声明 `"matcher": "*"` 时因 tool=None 直接返回 Allow 跳过组件调用。
        let tool = match event {
            HookEvent::PreToolUse { tool, .. }
            | HookEvent::PostToolUse { tool, .. }
            | HookEvent::PostToolUseFailure { tool, .. } => Some(tool.as_str()),
            _ => None,
        };
        if let Some(pattern) = self.matcher.as_deref()
            && let Some(t) = tool
            && !zhuye_hooks::shell::wildcard_match(pattern, t)
        {
            return Ok(HookDecision::Allow);
        }
        let event_json = serialize_event_with_context(event, context)?;
        // bindgen 生成的是同步调用:wasm 执行是纯 CPU,放 spawn_blocking
        // 避免阻塞 tokio worker;epoch deadline 保证最长阻塞时长
        // (超时 trap → fail-closed)。
        let component = self.component.clone();
        let pre_cell = Arc::clone(&self.pre);
        let config_json = Arc::clone(&self.config_json);
        let kv_store = self.kv_store.clone();
        let http_config = Arc::clone(&self.http_config);
        let deadline_ticks = deadline_ticks_from(self.deadline);
        let call_result =
            tokio::task::spawn_blocking(move || -> Result<Result<String, String>, String> {
                let engine = shared_engine();
                let _epoch_guard = ActiveEpochGuard::enter();
                let pre = get_or_init_hook_pre(&component, &pre_cell)?;
                let mut store =
                    new_bounded_store(engine, config_json, kv_store, http_config, deadline_ticks);
                match pre {
                    HookPre::V3(hook_pre) => {
                        let world = hook_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e}"))?;
                        world
                            .call_handle(&mut store, &event_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                    HookPre::V2(hook_pre) => {
                        let world = hook_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e}"))?;
                        world
                            .call_handle(&mut store, &event_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                    HookPre::V1(hook_pre) => {
                        // 向后兼容 @0.1.0 无状态纯计算组件。
                        let world = hook_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e:#}"))?;
                        world
                            .call_handle(&mut store, &event_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                }
            })
            .await
            .map_err(|e| HookError::Other(format!("wasm hook: blocking join: {e}")))?;
        match call_result {
            // 两层:wasmtime(trap)/ guest result。
            Ok(Ok(decision_json)) => {
                if decision_json.len() > MAX_GUEST_STR_BYTES {
                    return Ok(HookDecision::Deny {
                        reason: format!(
                            "wasm hook: 返回 JSON 超过 {} 字节上限(fail-closed)",
                            MAX_GUEST_STR_BYTES
                        ),
                    });
                }
                Ok(decision_from_json(&decision_json, &self.name))
            }
            Ok(Err(user_err)) => Ok(HookDecision::Deny {
                reason: format!("wasm hook: 组件返回 Err: {user_err}"),
            }),
            Err(msg) => {
                // epoch 超时表现为 wasmtime trap;非超时 trap(如 guest
                // 在 deadline 边缘被打断时的任意点异常)一律 fail-closed
                // Deny —— 决策路径不向引擎传播 Err。
                if msg.contains("epoch") {
                    Ok(HookDecision::Deny {
                        reason: format!("wasm hook: 超时(>{:?})", self.deadline),
                    })
                } else {
                    Ok(HookDecision::Deny {
                        reason: format!("wasm hook: 调用失败(fail-closed): {msg}"),
                    })
                }
            }
        }
    }
}

// ── WasmTool:进程内工具(zhuye-tool 世界)────────────────────────────

/// 从 WASM 工具 `describe()` JSON 解析出的声明与调度元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct WasmToolMetadata {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub is_read_only: bool,
    pub is_concurrency_safe: bool,
    pub is_deferred: bool,
    pub always_visible: bool,
    pub execution_timeout: Option<Duration>,
    pub risk_level: zhuye_protocol::RiskLevel,
}

/// 解析并校验 WASM 工具 `describe()` 返回的 JSON（缺省字段保持旧 `@0.1.0`/`@0.2.0` 兼容）。
pub fn parse_describe_json(desc: &str) -> Result<WasmToolMetadata, WasmError> {
    if desc.len() > MAX_GUEST_STR_BYTES {
        return Err(WasmError::Json(format!(
            "describe 输出超过 {} 字节上限",
            MAX_GUEST_STR_BYTES
        )));
    }
    let v: serde_json::Value = serde_json::from_str(desc)
        .map_err(|e| WasmError::Json(format!("describe 非法 JSON: {e}")))?;
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .to_string();
    if name.is_empty() {
        return Err(WasmError::Json("describe 缺 name".into()));
    }
    let description = v
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or_default()
        .to_string();
    // parameters 缺省给空 object 而非 JSON null —— OpenAI / Anthropic
    // 的工具 schema 字段要求 object,null 会被 provider 拒单。
    let parameters = match v.get("parameters") {
        Some(p) if p.is_object() => p.clone(),
        Some(p) => {
            return Err(WasmError::Json(format!(
                "describe.parameters 必须是 JSON object:{p}"
            )));
        }
        None => serde_json::json!({"type": "object", "properties": {}}),
    };
    let is_read_only = v
        .get("is_read_only")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let is_concurrency_safe = v
        .get("is_concurrency_safe")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let is_deferred = v
        .get("is_deferred")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let always_visible = v
        .get("always_visible")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let execution_timeout = v
        .get("timeout_ms")
        .and_then(serde_json::Value::as_u64)
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms).min(MAX_WASM_TOOL_TIMEOUT));
    let risk_level = match v
        .get("risk_level")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("low") => zhuye_protocol::RiskLevel::Low,
        Some("high") => zhuye_protocol::RiskLevel::High,
        _ => zhuye_protocol::RiskLevel::Medium,
    };
    Ok(WasmToolMetadata {
        name,
        description,
        parameters,
        is_read_only,
        is_concurrency_safe,
        is_deferred,
        always_visible,
        execution_timeout,
        risk_level,
    })
}

/// 进程内 WASM 工具:实现 [`zhuye_tools::Tool`]。声明来自组件的
/// `describe()`;执行走 `invoke()`(超时 → `is_error`)。
pub struct WasmTool {
    component: Component,
    pre: SharedToolPre,
    name: String,
    /// 组件 describe() 的描述(manifest 覆盖可能改写;loader 读取)。
    pub description: String,
    parameters: serde_json::Value,
    is_read_only: bool,
    is_concurrency_safe: bool,
    is_deferred: bool,
    always_visible: bool,
    risk_level: zhuye_protocol::RiskLevel,
    deadline: Duration,
    /// 合并默认值与 `[plugins.config.<name>]` 后的 JSON 配置字符串(透传给 `host-context::get-config`)。
    config_json: Arc<String>,
    /// 注入共享的有界内存 KV(供 `zhuye:plugin@0.2.0`/`@0.3.0` 访问)。
    kv_store: PluginKvStore,
    /// `@0.3.0 host-http` 出站白名单配置（默认 `DenyAll`）。
    http_config: Arc<HostHttpConfig>,
}

impl WasmTool {
    /// 从 `.wasm` 文件构造:实例化调 `describe()` 拿声明。
    /// 失败(非 zhuye-tool 世界 / describe 非法)即返回错误 —— 挂载期
    /// 显式报错,不注册半成品工具。
    pub async fn from_file(path: &Path) -> Result<Self, WasmError> {
        Self::from_file_with_context(path, "{}", PluginKvStore::new()).await
    }

    /// 从 `.wasm` 文件构造并预先绑定配置 JSON 与共享 KV(确保组件在 `describe()` 期也可访问)。
    pub async fn from_file_with_context(
        path: &Path,
        config_json: impl Into<String>,
        kv_store: PluginKvStore,
    ) -> Result<Self, WasmError> {
        Self::from_file_with_options(
            path,
            config_json,
            kv_store,
            HostHttpConfig::default(),
            WasmTrustPolicy::Off,
        )
        .await
    }

    /// 完整可配构造函数：同时注入配置 JSON、KV、`host-http` 策略与签名信任策略。
    pub async fn from_file_with_options(
        path: &Path,
        config_json: impl Into<String>,
        kv_store: PluginKvStore,
        http_config: HostHttpConfig,
        policy: WasmTrustPolicy,
    ) -> Result<Self, WasmError> {
        let path_buf = path.to_path_buf();
        let raw_cfg = config_json.into();
        let config_json = Arc::new(if raw_cfg.trim().is_empty() {
            "{}".to_string()
        } else {
            raw_cfg
        });
        let cfg_for_blocking = Arc::clone(&config_json);
        let kv_for_blocking = kv_store.clone();
        let http_config = Arc::new(http_config);
        let http_for_blocking = Arc::clone(&http_config);
        let (component, pre_cell, desc) = tokio::task::spawn_blocking(
            move || -> Result<(Component, SharedToolPre, String), WasmError> {
                let component = load_component_verified(&path_buf, &policy)?;
                let engine = shared_engine();
                let _epoch_guard = ActiveEpochGuard::enter();
                let pre_cell = Arc::new(std::sync::OnceLock::new());
                let pre = get_or_init_tool_pre(&component, &pre_cell).map_err(WasmError::Call)?;
                let deadline_ticks = deadline_ticks_from(DEFAULT_CALL_DEADLINE);
                let mut store = new_bounded_store(
                    engine,
                    cfg_for_blocking,
                    kv_for_blocking,
                    http_for_blocking,
                    deadline_ticks,
                );
                let desc = match pre {
                    ToolPre::V3(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(WasmError::Component)?;
                        world
                            .call_describe(&mut store)
                            .map_err(|e| WasmError::Call(format!("describe: {e}")))?
                    }
                    ToolPre::V2(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(WasmError::Component)?;
                        world
                            .call_describe(&mut store)
                            .map_err(|e| WasmError::Call(format!("describe: {e}")))?
                    }
                    ToolPre::V1(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(WasmError::Component)?;
                        world
                            .call_describe(&mut store)
                            .map_err(|e| WasmError::Call(format!("describe: {e}")))?
                    }
                };
                Ok((component, pre_cell, desc))
            },
        )
        .await
        .map_err(|e| WasmError::Call(format!("describe blocking join: {e}")))??;
        // 返回构造继续下方的 JSON 解析，注意重新打包 Arc<String> 写入实例字段。
        let meta = parse_describe_json(&desc)?;
        let deadline = meta
            .execution_timeout
            .unwrap_or(DEFAULT_CALL_DEADLINE)
            .min(MAX_WASM_TOOL_TIMEOUT);
        Ok(Self {
            component,
            pre: pre_cell,
            name: meta.name,
            description: meta.description,
            parameters: meta.parameters,
            is_read_only: meta.is_read_only,
            is_concurrency_safe: meta.is_concurrency_safe,
            is_deferred: meta.is_deferred,
            always_visible: meta.always_visible,
            risk_level: meta.risk_level,
            deadline,
            config_json,
            kv_store,
            http_config,
        })
    }

    /// 注入 HTTP 出站域名白名单策略。
    pub fn with_http_config(mut self, http_config: HostHttpConfig) -> Self {
        self.http_config = Arc::new(http_config);
        self
    }

    /// 注入插件配置 JSON(供 `@0.2.0` 组件读取)。
    pub fn with_config_json(mut self, config_json: impl Into<String>) -> Self {
        let s = config_json.into();
        if !s.is_empty() {
            self.config_json = Arc::new(s);
        }
        self
    }

    /// 注入共享的有界内存 KV 存储(供 `@0.2.0` 组件读写)。
    pub fn with_kv_store(mut self, kv_store: PluginKvStore) -> Self {
        self.kv_store = kv_store;
        self
    }

    /// 自定义 deadline（同时作为 `execution_timeout` 上限提示；测试与 manifest 覆盖用）。
    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d.min(MAX_WASM_TOOL_TIMEOUT);
        self
    }

    /// 供 manifest 覆盖或测试显式设置只读/并发安全提示（仍受外部工具 `floor = Prompt` 夹紧）。
    pub fn with_concurrency_safe(mut self, safe: bool) -> Self {
        self.is_concurrency_safe = safe;
        self
    }

    /// manifest 显式描述覆盖:仅当组件 `describe()` 未给出描述时生效。
    pub fn with_description_override(mut self, desc: String) -> Self {
        if self.description.is_empty() {
            self.description = desc;
        }
        self
    }
}

impl std::fmt::Debug for WasmTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmTool")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// guest 输出 JSON → [`ToolOutput`]。
///
/// wit 契约(`plugin.wit`)只要求 `content` / `is_error`;`metadata` /
/// `elapsed_ms` 可省 —— 宿主补缺省(metadata `{}`;elapsed_ms 由宿主
/// 计时,guest 填的 0 本来就没有意义)。此前直接
/// `from_str::<ToolOutput>` 要求四字段齐全,严格超出契约。
fn guest_output_to_tool_output(
    out_json: &str,
    started: std::time::Instant,
) -> Result<ToolOutput, zhuye_protocol::ToolError> {
    if out_json.len() > MAX_GUEST_STR_BYTES {
        return Err(zhuye_protocol::ToolError::Execution(format!(
            "wasm tool: 输出超过 {} 字节上限",
            MAX_GUEST_STR_BYTES
        )));
    }
    let v: serde_json::Value = serde_json::from_str(out_json).map_err(|e| {
        zhuye_protocol::ToolError::Execution(format!("wasm tool: 输出非法 JSON: {e}"))
    })?;
    if !v.is_object() {
        return Err(zhuye_protocol::ToolError::Execution(format!(
            "wasm tool: 输出必须是 JSON 对象:{out_json}"
        )));
    }
    let content: Vec<zhuye_protocol::ContentBlock> = match v.get("content") {
        Some(c) => serde_json::from_value(c.clone()).map_err(|e| {
            zhuye_protocol::ToolError::Execution(format!("wasm tool: content 块非法: {e}"))
        })?,
        None => Vec::new(),
    };
    let is_error = v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false);
    let metadata = v
        .get("metadata")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    Ok(ToolOutput {
        content,
        is_error,
        metadata,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[async_trait]
impl zhuye_tools::Tool for WasmTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.parameters.clone()
    }

    fn always_visible(&self) -> bool {
        self.always_visible
    }

    fn is_deferred(&self) -> bool {
        self.is_deferred
    }

    fn is_concurrency_safe(&self) -> bool {
        self.is_concurrency_safe
    }

    fn is_read_only(&self) -> bool {
        self.is_read_only
    }

    fn risk_level(&self, _args: &serde_json::Value) -> zhuye_protocol::RiskLevel {
        self.risk_level
    }

    fn execution_timeout(&self, _args: &serde_json::Value) -> Option<Duration> {
        Some(self.deadline)
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, zhuye_protocol::ToolError> {
        // 修复原因/依据: 此前忽略 ToolContext.cancel，取消已触发的 turn 时仍会继续编译/实例化并运行 WASM 工具。
        if ctx.cancel.is_cancelled() {
            return Err(zhuye_protocol::ToolError::Cancelled);
        }
        let args_json = serde_json::to_string(&args)
            .map_err(|e| zhuye_protocol::ToolError::Execution(e.to_string()))?;
        let component = self.component.clone();
        let pre_cell = Arc::clone(&self.pre);
        let config_json = Arc::clone(&self.config_json);
        let kv_store = self.kv_store.clone();
        let deadline_ticks = deadline_ticks_from(self.deadline);
        let started = std::time::Instant::now();
        let http_config = Arc::clone(&self.http_config);
        let call_result = execute_blocking_with_cancel(
            ctx.cancel.is_cancelled(),
            ctx.cancel.cancelled(),
            move |cancel_flag| -> Result<Result<String, String>, String> {
                let engine = shared_engine();
                let _epoch_guard = ActiveEpochGuard::enter();
                let pre = get_or_init_tool_pre(&component, &pre_cell)?;
                let mut store = new_bounded_store_with_cancel(
                    engine,
                    config_json,
                    kv_store,
                    http_config,
                    deadline_ticks,
                    Some(cancel_flag),
                );
                match pre {
                    ToolPre::V3(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e}"))?;
                        world
                            .call_invoke(&mut store, &args_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                    ToolPre::V2(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e}"))?;
                        world
                            .call_invoke(&mut store, &args_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                    ToolPre::V1(tool_pre) => {
                        let world = tool_pre
                            .instantiate(&mut store)
                            .map_err(|e| format!("{e}"))?;
                        world
                            .call_invoke(&mut store, &args_json)
                            .map_err(|e| format!("{e:#}"))
                    }
                }
            },
        )
        .await?;
        match call_result {
            Ok(Ok(out_json)) => guest_output_to_tool_output(&out_json, started),
            Ok(Err(user_err)) => Err(zhuye_protocol::ToolError::Execution(format!(
                "wasm tool: 组件返回 Err: {user_err}"
            ))),
            Err(msg) => {
                if msg.contains("epoch") {
                    Err(zhuye_protocol::ToolError::Execution(format!(
                        "wasm tool: 超时(>{:?})",
                        self.deadline
                    )))
                } else {
                    Err(zhuye_protocol::ToolError::Execution(format!(
                        "wasm tool: {msg}"
                    )))
                }
            }
        }
    }
}

// ── 决策 / 输出解析单元测试(纯函数,不依赖 wasm 产物)────────────────

#[cfg(test)]
mod decision_tests {
    use super::*;

    /// wit 注释与 docs 承诺「与 shell hook 的 stdout 协议逐字段一致」:
    /// shell 协议的 `decision` / `block` / `message` / `reason` 键组合
    /// 必须全部可用,否则社区按 shell 协议写的组件会被 fail-closed 拒掉。
    #[test]
    fn 决策解析_兼容shell协议键() {
        // decision: deny + reason。
        assert!(matches!(
            decision_from_json(r#"{"decision":"deny","reason":"nope"}"#, "h"),
            HookDecision::Deny { reason } if reason == "nope"
        ));
        // decision: block(shell 别名)。
        assert!(matches!(
            decision_from_json(r#"{"decision":"block","reason":"b"}"#, "h"),
            HookDecision::Deny { .. }
        ));
        // decision 缺省 → Allow(shell:hook 未表达拒绝)。
        assert!(matches!(
            decision_from_json(r#"{"reason":"info only"}"#, "h"),
            HookDecision::Allow
        ));
        // 空输出 → Allow(shell 的信息性输出)。
        assert!(matches!(decision_from_json("  ", "h"), HookDecision::Allow));
        // inject:message 别名 + reason 内容(shell 协议)。
        match decision_from_json(r#"{"decision":"message","reason":"note"}"#, "h") {
            HookDecision::InjectMessage(m) => assert_eq!(m.content, "note"),
            other => panic!("message 应 InjectMessage:{other:?}"),
        }
        // inject:action(wasm)用 content 键。
        match decision_from_json(r#"{"action":"inject","content":"c1"}"#, "h") {
            HookDecision::InjectMessage(m) => assert_eq!(m.content, "c1"),
            other => panic!("{other:?}"),
        }
        // 未知 action 值 → Deny(fail-closed,避免拼写错误静默放行)。
        assert!(matches!(
            decision_from_json(r#"{"action":"weird"}"#, "h"),
            HookDecision::Deny { .. }
        ));
        // modify_args:wasm 扩展。
        assert!(matches!(
            decision_from_json(r#"{"action":"modify_args","args":{"a":1}}"#, "h"),
            HookDecision::ModifyArgs(_)
        ));
        // 非法 JSON → Deny(fail-closed)。
        assert!(matches!(
            decision_from_json("not json", "h"),
            HookDecision::Deny { .. }
        ));
        // 非对象 JSON → Deny。
        assert!(matches!(
            decision_from_json(r#""str""#, "h"),
            HookDecision::Deny { .. }
        ));
    }

    /// guest 输出只要求 wit 契约的 content / is_error;metadata / elapsed_ms
    /// 可省略(宿主补缺省并按真实耗时填 elapsed_ms)。
    #[test]
    fn 工具输出解析_缺省字段() {
        let started = std::time::Instant::now();
        let out = guest_output_to_tool_output(
            r#"{"content":[{"type":"text","text":"hi"}],"is_error":false}"#,
            started,
        )
        .expect("两字段输出应可解析");
        assert!(!out.is_error);
        assert_eq!(out.metadata, serde_json::json!({}));
        assert_eq!(out.content.len(), 1);
        // 完整字段照常透传。
        let out2 = guest_output_to_tool_output(
            r#"{"content":[],"is_error":true,"metadata":{"k":1},"elapsed_ms":999}"#,
            started,
        )
        .expect("完整输出应可解析");
        assert!(out2.is_error);
        assert_eq!(out2.metadata["k"], 1);
        // 非对象 → 报错。
        assert!(guest_output_to_tool_output(r#""text""#, started).is_err());
        assert!(guest_output_to_tool_output("bad", started).is_err());
    }
}

// ── 契约闭环测试(依赖 plugin-demo 样例产物;缺失即 skip,不假绿)──

#[cfg(test)]
mod contract_tests {
    use super::*;
    use zhuye_hooks::Hook as _;
    use zhuye_tools::Tool as _;

    /// 样例组件夹具路径(源码与构建脚本已迁至 Asketisch/ZhuYe-Plugins)。
    fn demo_wasm(name: &str) -> Option<std::path::PathBuf> {
        // 测试 cwd = crate 目录(crates/resources/wasm)。
        let p = std::path::Path::new("../../../tests/fixtures/plugins/plugin-demo/bin")
            .join(format!("{name}.wasm"));
        p.exists().then_some(p)
    }

    fn tokio_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime")
    }

    /// 加载 Rust 样例 hook 组件:组件校验 + Allow/inject 决策闭环 +
    /// 事件订阅与 matcher 语义。
    #[test]
    fn wasm_hook_demo_allow_roundtrip() {
        let Some(path) = demo_wasm("zhuye-demo-hook") else {
            eprintln!("skip:样例组件夹具缺失(tests/fixtures/plugins/plugin-demo/bin)");
            return;
        };
        let hook = WasmHook::from_file(
            &path,
            "test:demo-hook",
            zhuye_hooks::HookEventKind::PostToolUse,
            Some("bash".into()),
        )
        .expect("加载失败");
        // events() 必须如实上报 kind —— 引擎 dispatch 按 events() 过滤,
        // 空切片曾让 wasm hook 永远不被派发。
        assert!(
            hook.events()
                .contains(&zhuye_hooks::HookEventKind::PostToolUse)
        );
        let ev: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "post_tool_use",
            "tool": "bash",
            "result": { "content": [{"type": "text", "text": "out"}], "is_error": false, "metadata": null, "elapsed_ms": 1 },
            "elapsed_ms": 1
        }))
        .expect("构造 HookEvent 失败");
        let rt = tokio_runtime();
        let decision = rt.block_on(hook.handle(&ev)).expect("handle 不应 Err");
        // 样例策略:post_tool_use + bash → inject(决策协议注入分支);
        // 决策 JSON 由组件构造,经宿主解析回 HookDecision —— 闭环验证。
        match &decision {
            HookDecision::InjectMessage(m) => {
                assert!(m.content.contains("[demo-wasm]"), "注入内容:{m:?}");
            }
            other => panic!("样例 hook 应 InjectMessage: got {other:?}"),
        }
        // matcher 不命中(非 bash)→ 不调用组件,直接 Allow。
        let ev_other: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "post_tool_use",
            "tool": "grep",
            "result": { "content": [{"type": "text", "text": "out"}], "is_error": false, "metadata": null, "elapsed_ms": 1 },
            "elapsed_ms": 1
        }))
        .expect("构造 HookEvent 失败");
        let decision = rt
            .block_on(hook.handle(&ev_other))
            .expect("handle 不应 Err");
        assert!(
            matches!(decision, HookDecision::Allow),
            "matcher 不命中应 Allow"
        );
    }

    /// 超时 fail-closed:极短 deadline → Deny(不 panic)。
    #[test]
    fn wasm_hook_timeout_fail_closed() {
        let Some(path) = demo_wasm("zhuye-demo-hook") else {
            eprintln!("skip:样例组件缺失");
            return;
        };
        let hook = WasmHook::from_file(
            &path,
            "test:timeout-hook",
            zhuye_hooks::HookEventKind::PostToolUse,
            None,
        )
        .expect("加载失败")
        .with_deadline(Duration::from_millis(0));
        let ev: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "post_tool_use",
            "tool": "bash",
            "result": { "content": [{"type": "text", "text": "out"}], "is_error": false, "metadata": null, "elapsed_ms": 1 },
            "elapsed_ms": 1
        }))
        .expect("构造失败");
        let rt = tokio_runtime();
        let decision = rt.block_on(hook.handle(&ev)).expect("handle 不应 Err");
        // deadline=0 → epoch 立即过期 → trap → fail-closed Deny。
        assert!(
            matches!(decision, HookDecision::Deny { .. }),
            "超时应 Deny: got {decision:?}"
        );
    }

    /// 加载 Rust 样例 tool 组件:describe 声明 + invoke 输出闭环。
    #[test]
    fn wasm_tool_demo_describe_and_invoke() {
        let Some(path) = demo_wasm("zhuye-demo-tool") else {
            eprintln!("skip:样例组件夹具缺失(tests/fixtures/plugins/plugin-demo/bin)");
            return;
        };
        let rt = tokio_runtime();
        rt.block_on(async move {
            let tool = WasmTool::from_file(&path).await.expect("加载失败");
            assert_eq!(tool.name(), "demo_echo", "describe 的 name");
            assert!(
                tool.description().contains("echo"),
                "describe 的 description"
            );
            let schema = tool.parameters_schema();
            assert_eq!(schema["type"], "object", "参数 schema 形态");

            let ctx = ToolContext::default();
            let out = tool
                .execute(ctx, serde_json::json!({ "text": "hello-wasm" }))
                .await
                .expect("invoke 不应 Err");
            assert!(!out.is_error);
            let text = serde_json::to_string(&out.content).unwrap();
            assert!(text.contains("hello-wasm"), "echo 回显: {text}");
        });
    }

    /// 验证 `PluginKvStore` 的跨调用读写、覆盖计费、64 键上限与 64 KiB 容量上限。
    #[test]
    fn plugin_kv_store_enforces_keys_and_byte_limits() {
        let kv = PluginKvStore::new();
        assert!(kv.is_empty());

        kv.set("k1", "v1").expect("初次写入应成功");
        assert_eq!(kv.get("k1").as_deref(), Some("v1"));
        assert_eq!(kv.len(), 1);

        // 覆盖已有键不应触发键数上涨。
        kv.set("k1", "v2").expect("覆盖写入应成功");
        assert_eq!(kv.get("k1").as_deref(), Some("v2"));
        assert_eq!(kv.len(), 1);

        // 验证 64 键上限。
        for idx in 1..MAX_KV_KEYS {
            kv.set(&format!("key_{idx}"), "x").expect("上限内应成功");
        }
        assert_eq!(kv.len(), MAX_KV_KEYS);
        assert!(kv.set("overflow_key", "x").is_err(), "第 65 个键应被拒绝");

        assert!(kv.delete("key_1"));
        assert!(!kv.delete("key_1"));

        // 验证 64 KiB 总字节上限且失败时不破坏原值。
        let kv_bytes = PluginKvStore::new();
        let big = "a".repeat(MAX_KV_TOTAL_BYTES - 10);
        kv_bytes.set("big", &big).expect("未超总字节上限");
        assert!(
            kv_bytes.set("too_much", "12345678901").is_err(),
            "超出 64 KiB 应报错"
        );
        // 更新已有大键为更小值应释放配额并允许写入新键。
        kv_bytes.set("big", "small").expect("缩小原有键值应成功");
        kv_bytes.set("after", "ok").expect("释放后写入新键应成功");
        assert_eq!(kv_bytes.get("after").as_deref(), Some("ok"));
    }

    /// 验证 `HostState` 为 `@0.2.0` 钩子与工具世界提供配置读取和共享有界状态访问。
    #[test]
    fn v2_host_context_shares_kv_and_config_across_worlds() {
        let shared_kv = PluginKvStore::new();
        let cfg = Arc::new(r#"{"hysteresis":2}"#.to_string());
        let mut hook_host = HostState::with_context(
            Arc::clone(&cfg),
            shared_kv.clone(),
            Arc::new(HostHttpConfig::default()),
        );
        let mut tool_host =
            HostState::with_context(cfg, shared_kv, Arc::new(HostHttpConfig::default()));

        use wit_v2_hook::zhuye::plugin::host_context::Host as HookHost;
        use wit_v2_tool::zhuye::plugin::host_context::Host as ToolHost;

        assert_eq!(HookHost::get_config(&mut hook_host), r#"{"hysteresis":2}"#);
        HookHost::state_set(&mut hook_host, "streak".into(), "3".into())
            .expect("hook 写状态应成功");
        assert_eq!(
            ToolHost::state_get(&mut tool_host, "streak".into()).as_deref(),
            Some("3")
        );
        assert!(ToolHost::state_delete(&mut tool_host, "streak".into()));
        assert_eq!(HookHost::state_get(&mut hook_host, "streak".into()), None);
    }

    /// 验证 `decision_from_json` 对 `switch_model` / `cooldown_credential` 的解析与非法字段保护。
    #[test]
    fn 决策解析_切模与冷却动作() {
        let sw = decision_from_json(
            r#"{"action":"switch_model","model_spec":"anthropic/claude-opus-4","effort":"xhigh","reason":"complex"}"#,
            "h",
        );
        match sw {
            HookDecision::SwitchModel {
                model_spec,
                effort,
                reason,
            } => {
                assert_eq!(model_spec, "anthropic/claude-opus-4");
                assert_eq!(effort, Some(zhuye_protocol::ReasoningEffortMirror::XHigh));
                assert_eq!(reason, "complex");
            }
            other => panic!("期望 SwitchModel,实际 {other:?}"),
        }

        // 缺 model_spec 退化为 Allow,避免阻断主循环。
        assert!(matches!(
            decision_from_json(r#"{"decision":"switch_model","model_spec":"  "}"#, "h"),
            HookDecision::Allow
        ));

        let cd = decision_from_json(
            r#"{"decision":"cooldown_credential","provider":"openai","label":"k1","duration_ms":60000,"reason":"quota","quota_notice":{"used_tokens":500,"max_tokens":500,"window_ends_secs":120}}"#,
            "h",
        );
        match cd {
            HookDecision::CooldownCredential {
                provider,
                label,
                duration_ms,
                quota_notice,
                ..
            } => {
                assert_eq!(provider, "openai");
                assert_eq!(label, "k1");
                assert_eq!(duration_ms, 60_000);
                assert_eq!(quota_notice.map(|q| q.window_ends_secs), Some(120));
            }
            other => panic!("期望 CooldownCredential,实际 {other:?}"),
        }
    }

    #[test]
    fn 决策解析_扩展变体全覆盖() {
        let perm = decision_from_json(r#"{"action":"permission_override","mode":"plan"}"#, "h");
        assert_eq!(
            perm,
            HookDecision::PermissionOverride(zhuye_protocol::PermissionMode::Plan)
        );

        let filter = decision_from_json(
            r#"{"action":"filter_tools","hide":["write","edit"],"preserve_on_wrapup":true}"#,
            "h",
        );
        assert_eq!(
            filter,
            HookDecision::FilterTools {
                hide: vec!["write".into(), "edit".into()],
                preserve_on_wrapup: true
            }
        );

        let emit = decision_from_json(
            r#"{"action":"emit_event","event":{"type":"custom","v":1}}"#,
            "h",
        );
        assert_eq!(
            emit,
            HookDecision::EmitEvent(serde_json::json!({"type": "custom", "v": 1}))
        );

        let rewrite = decision_from_json(
            r#"{"action":"rewrite_tool_output","output":"masked","metadata":{"count":2}}"#,
            "h",
        );
        assert_eq!(
            rewrite,
            HookDecision::RewriteToolOutput {
                output: "masked".into(),
                metadata: Some(serde_json::json!({"count": 2}))
            }
        );

        let sched = decision_from_json(
            r#"{"action":"schedule_next_turn","input":"step 2","reason":"goal","emit_wake":true}"#,
            "h",
        );
        assert_eq!(
            sched,
            HookDecision::ScheduleNextTurn {
                input: "step 2".into(),
                reason: "goal".into(),
                emit_wake: true
            }
        );

        let comb = decision_from_json(
            r#"{"action":"combined","decisions":[{"action":"inject","content":"hi"},{"action":"deny","reason":"halt"}]}"#,
            "h",
        );
        assert_eq!(comb.resolve().deny_reason.as_deref(), Some("halt"));
    }

    #[test]
    fn 事件上下文序列化_注入会话工作区() {
        let ev: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "stop",
            "reason": "agent_decision",
            "attempt": 0
        }))
        .expect("构造 Stop HookEvent");
        let ctx: HookContext = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "00000000-0000-0000-0000-000000000000",
            "workspace": "/tmp/zhuye-ws",
            "permission_mode": "auto"
        }))
        .expect("构造 HookContext");
        let raw = serialize_event_with_context(&ev, Some(&ctx)).expect("序列化成功");
        let val: serde_json::Value = serde_json::from_str(&raw).expect("JSON 合法");
        assert_eq!(val["workspace"], "/tmp/zhuye-ws");
    }

    #[test]
    fn 组件编译缓存命中并在变更后失效() {
        let dir = std::env::temp_dir().join(format!("zhuye-wasm-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("empty_component.wasm");
        // 最小合法 WASM 组件二进制头(version=0x0d, layer=0x01)。
        let min_component = b"\x00asm\x0d\x00\x01\x00";
        std::fs::write(&path, min_component).unwrap();

        let _c1 = load_component(&path).expect("首次加载应成功");
        let k1 = component_cache_key(&path).expect("缓存键存在");
        {
            let guard = COMPONENT_CACHE.get().unwrap().lock().unwrap();
            assert!(guard.contains_key(&k1), "首次加载应写入编译缓存");
        }
        let _c2 = load_component(&path).expect("第二次加载应命中缓存");

        // 附加空 custom section (id=0, size=1, name_len=0) 使文件长度变化，强制缓存失效重编。
        std::fs::write(&path, b"\x00asm\x0d\x00\x01\x00\x00\x01\x00").unwrap();
        let _c3 = load_component(&path).expect("变更后重新编译应成功");
        let k2 = component_cache_key(&path).expect("新缓存键存在");
        assert_ne!(k1, k2);
        {
            let guard = COMPONENT_CACHE.get().unwrap().lock().unwrap();
            assert!(!guard.contains_key(&k1), "旧版本缓存应被清理");
            assert!(guard.contains_key(&k2), "新版本缓存应生效");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wasm_tool_尊重取消令牌() {
        let component = Component::from_binary(shared_engine(), b"\x00asm\x0d\x00\x01\x00")
            .expect("构造最小组件");
        let tool = WasmTool {
            component,
            pre: Arc::new(OnceLock::new()),
            name: "dummy".into(),
            description: "dummy".into(),
            parameters: serde_json::json!({"type": "object"}),
            is_read_only: false,
            is_concurrency_safe: false,
            is_deferred: false,
            always_visible: false,
            risk_level: zhuye_protocol::RiskLevel::Medium,
            deadline: DEFAULT_CALL_DEADLINE,
            config_json: Arc::new("{}".into()),
            kv_store: PluginKvStore::new(),
            http_config: Arc::new(HostHttpConfig::default()),
        };
        let ctx = ToolContext::default();
        ctx.cancel.cancel();
        let rt = tokio_runtime();
        let err = rt
            .block_on(zhuye_tools::Tool::execute(
                &tool,
                ctx,
                serde_json::json!({}),
            ))
            .expect_err("已取消应返回 Cancelled");
        assert!(matches!(err, zhuye_protocol::ToolError::Cancelled));
    }

    #[test]
    fn 取消令牌必须中断后台阻塞的_wasm_线程() {
        // 最小核心 WASM 无限循环模块: (module (func (export "spin") (loop (br 0))))
        const SPIN_WASM: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + version 1
            0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type: () -> ()
            0x03, 0x02, 0x01, 0x00, // func 0 -> type 0
            0x07, 0x08, 0x01, 0x04, b's', b'p', b'i', b'n', 0x00, 0x00, // export "spin"
            0x0a, 0x09, 0x01, 0x07, 0x00, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b, // loop br 0
        ];
        let engine = shared_engine();
        let module = wasmtime::Module::new(engine, SPIN_WASM).expect("编译无限循环 WASM 模块");
        let module2 = module.clone();
        let cancel = ToolContext::default().cancel;
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished_probe = Arc::clone(&finished);

        let rt = tokio_runtime();
        rt.block_on(async move {
            let deadline_ticks = deadline_ticks_from(Duration::from_secs(5));
            let cancel_trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                cancel_trigger.cancel();
            });
            let res = execute_blocking_with_cancel(
                cancel.is_cancelled(),
                cancel.cancelled(),
                move |flag_for_worker| -> Result<(), String> {
                    let _guard = ActiveEpochGuard::enter();
                    let mut store = new_bounded_store_with_cancel(
                        shared_engine(),
                        Arc::new("{}".into()),
                        PluginKvStore::new(),
                        Arc::new(HostHttpConfig::default()),
                        deadline_ticks,
                        Some(flag_for_worker),
                    );
                    let inst =
                        wasmtime::Instance::new(&mut store, &module, &[]).expect("instantiate");
                    let spin = inst
                        .get_typed_func::<(), ()>(&mut store, "spin")
                        .expect("get spin");
                    let call_res = spin.call(&mut store, ()).map_err(|e| format!("{e}"));
                    finished_probe.store(true, std::sync::atomic::Ordering::Release);
                    call_res
                },
            )
            .await;
            assert!(matches!(res, Err(zhuye_protocol::ToolError::Cancelled)));
            assert!(
                finished.load(std::sync::atomic::Ordering::Acquire),
                "触发取消后 WASM 后台执行线程必须在 epoch 抢占下退出，不能继续空转到超时"
            );

            // 验证未取消时的正常有限时间 deadline 依然通过 epoch trap 报超时错误。
            let short_ticks = deadline_ticks_from(Duration::from_millis(40));
            let never_cancel = ToolContext::default().cancel;
            let timeout_res = execute_blocking_with_cancel(
                false,
                never_cancel.cancelled(),
                move |flag| -> Result<(), String> {
                    let _guard = ActiveEpochGuard::enter();
                    let mut store = new_bounded_store_with_cancel(
                        shared_engine(),
                        Arc::new("{}".into()),
                        PluginKvStore::new(),
                        Arc::new(HostHttpConfig::default()),
                        short_ticks,
                        Some(flag),
                    );
                    let inst =
                        wasmtime::Instance::new(&mut store, &module2, &[]).expect("instantiate");
                    let spin = inst
                        .get_typed_func::<(), ()>(&mut store, "spin")
                        .expect("get spin");
                    spin.call(&mut store, ()).map_err(|e| format!("{e:#}"))
                },
            )
            .await
            .expect("blocking call should finish with timeout error");
            let err_msg = timeout_res.expect_err("有限 deadline 必须因 epoch 过期而 trap");
            assert!(err_msg.contains("epoch"), "unexpected error: {err_msg}");
        });
    }
}

/// `@0.3.0` 进程内 WASM 提示词段落贡献器（`zhuye-prompt-contributor` 世界）。
pub struct WasmPromptContributor {
    component: Component,
    pre: Arc<
        std::sync::OnceLock<Result<wit_v3_prompt::ZhuyePromptContributorPre<HostState>, String>>,
    >,
    config_json: Arc<String>,
    kv_store: PluginKvStore,
    deadline: Duration,
}

impl std::fmt::Debug for WasmPromptContributor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmPromptContributor")
            .finish_non_exhaustive()
    }
}

impl WasmPromptContributor {
    /// 从已签或本地 `.wasm` 文件构造 Prompt 贡献器。
    pub fn from_file(path: &Path, policy: &WasmTrustPolicy) -> Result<Self, WasmError> {
        Ok(Self {
            component: load_component_verified(path, policy)?,
            pre: Arc::new(std::sync::OnceLock::new()),
            config_json: Arc::new("{}".to_string()),
            kv_store: PluginKvStore::new(),
            deadline: DEFAULT_CALL_DEADLINE,
        })
    }

    pub fn with_config_json(mut self, cfg: impl Into<String>) -> Self {
        let s = cfg.into();
        if !s.is_empty() {
            self.config_json = Arc::new(s);
        }
        self
    }

    pub fn with_kv_store(mut self, kv: PluginKvStore) -> Self {
        self.kv_store = kv;
        self
    }

    /// 异步执行 `contribute(context_json)` 并返回生成的提示词片段。
    pub async fn contribute(&self, context_json: impl Into<String>) -> Result<String, WasmError> {
        let ctx_json = context_json.into();
        let component = self.component.clone();
        let pre_cell = Arc::clone(&self.pre);
        let config_json = Arc::clone(&self.config_json);
        let kv_store = self.kv_store.clone();
        let ticks = deadline_ticks_from(self.deadline);

        let call_res =
            tokio::task::spawn_blocking(move || -> Result<Result<String, String>, String> {
                let engine = shared_engine();
                let _epoch_guard = ActiveEpochGuard::enter();
                let pre = pre_cell
                    .get_or_init(|| {
                        let linker = shared_prompt_linker()?;
                        let ip = linker
                            .instantiate_pre(&component)
                            .map_err(|e| format!("{e}"))?;
                        PRE_INSTANTIATIONS.fetch_add(1, Ordering::Relaxed);
                        wit_v3_prompt::ZhuyePromptContributorPre::new(ip)
                            .map_err(|e| format!("{e}"))
                    })
                    .clone()?;
                let mut store = new_bounded_store(
                    engine,
                    config_json,
                    kv_store,
                    Arc::new(HostHttpConfig::default()),
                    ticks,
                );
                let world = pre.instantiate(&mut store).map_err(|e| format!("{e}"))?;
                world
                    .call_contribute(&mut store, &ctx_json)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| WasmError::Call(format!("prompt contributor join: {e}")))?;

        match call_res {
            Ok(Ok(text)) if text.len() <= MAX_GUEST_STR_BYTES => Ok(text),
            Ok(Ok(_)) => Err(WasmError::Json("prompt contributor 输出超限".into())),
            Ok(Err(e)) => Err(WasmError::Call(format!(
                "prompt contributor returned Err: {e}"
            ))),
            Err(e) => Err(WasmError::Call(e)),
        }
    }
}

#[cfg(test)]
mod v3_security_tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::Ed25519KeyPair;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn persisted_kv_roundtrips_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let kv_path = dir.path().join("kv.json");
        {
            let kv = PluginKvStore::open_persisted(&kv_path).unwrap();
            kv.set("counter", "42").unwrap();
            assert_eq!(kv.get("counter").as_deref(), Some("42"));
        }
        let reopened = PluginKvStore::open_persisted(&kv_path).unwrap();
        assert_eq!(reopened.get("counter").as_deref(), Some("42"));
        assert!(reopened.delete("counter"));
        let reopened2 = PluginKvStore::open_persisted(&kv_path).unwrap();
        assert!(reopened2.is_empty());
    }

    #[test]
    fn ed25519_signature_verification_accepts_valid_and_rejects_tampered_wasm() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let wasm_path = dir.path().join("plugin.wasm");
        let bytes = b"\x00asm\x01\x00\x00\x00dummy-payload";
        std::fs::write(&wasm_path, bytes).unwrap();

        let (sidecar, pk_hex) =
            sign_wasm_bytes_ed25519(pkcs8.as_ref(), bytes, Some("key-1".into())).unwrap();
        std::fs::write(
            sidecar_path_for(&wasm_path),
            serde_json::to_vec_pretty(&sidecar).unwrap(),
        )
        .unwrap();

        let policy = WasmTrustPolicy::RequireSignature {
            trusted_public_keys_hex: vec![pk_hex],
        };
        assert!(verify_wasm_file_signature(&wasm_path, &policy).is_ok());

        // 篡改 .wasm 字节后 SHA-256 立即拒绝。
        std::fs::write(&wasm_path, b"\x00asm\x01\x00\x00\x00evil-payload").unwrap();
        assert!(verify_wasm_file_signature(&wasm_path, &policy).is_err());

        // 恢复原内容但缺旁路清单 → RequireSignature 必须拒绝。
        std::fs::write(&wasm_path, bytes).unwrap();
        std::fs::remove_file(sidecar_path_for(&wasm_path)).unwrap();
        assert!(verify_wasm_file_signature(&wasm_path, &policy).is_err());
    }

    #[test]
    fn host_http_enforces_egress_allowlist_and_hits_local_mock() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            );
        });

        let deny_cfg = HostHttpConfig::default();
        assert!(
            execute_host_http(&deny_cfg, "GET", &format!("http://{addr}/x"), "{}", "").is_err()
        );

        let allow_cfg = HostHttpConfig {
            policy: zhuye_sandbox::EgressPolicy::Allowlist {
                domains: vec!["127.0.0.1".into()],
            },
            ..Default::default()
        };
        assert!(
            execute_host_http(&allow_cfg, "GET", "https://evil.example.com", "{}", "").is_err()
        );
        let ok =
            execute_host_http(&allow_cfg, "GET", &format!("http://{addr}/ping"), "{}", "").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["body"], "hello");
        assert_eq!(parsed["truncated"], false);
        handle.join().unwrap();
    }

    #[test]
    fn host_http_intersect_allowlist_never_expands_host_policy() {
        let deny_host = HostHttpConfig::default();
        let eff = deny_host.intersect_allowlist(&["api.example.com".into()]);
        assert_eq!(eff.policy, zhuye_sandbox::EgressPolicy::DenyAll);

        let host = HostHttpConfig::allowlist(vec!["*.example.com".into(), "docs.rs".into()]);
        let eff2 = host.intersect_allowlist(&["api.example.com".into(), "evil.org".into()]);
        assert!(eff2.policy.check("api.example.com").allowed);
        assert!(!eff2.policy.check("evil.org").allowed);
        assert!(!eff2.policy.check("docs.rs").allowed);

        // 插件未声明域名时恒 DenyAll。
        let eff3 = host.intersect_allowlist(&[]);
        assert_eq!(eff3.policy, zhuye_sandbox::EgressPolicy::DenyAll);
    }

    #[test]
    fn describe_json_parses_optional_tool_metadata_and_clamps_timeout() {
        let meta = parse_describe_json(
            r#"{
                "name": "kv_reader",
                "description": "read kv",
                "is_read_only": true,
                "is_concurrency_safe": true,
                "is_deferred": true,
                "always_visible": false,
                "timeout_ms": 999999999,
                "risk_level": "high"
            }"#,
        )
        .expect("应成功解析扩展 metadata");
        assert!(meta.is_read_only);
        assert!(meta.is_concurrency_safe);
        assert!(meta.is_deferred);
        assert!(!meta.always_visible);
        assert_eq!(meta.risk_level, zhuye_protocol::RiskLevel::High);
        assert_eq!(meta.execution_timeout, Some(MAX_WASM_TOOL_TIMEOUT));

        // 缺省字段维持向后兼容默认值。
        let minimal = parse_describe_json(r#"{"name": "basic"}"#).unwrap();
        assert!(!minimal.is_read_only);
        assert!(!minimal.is_concurrency_safe);
        assert!(!minimal.is_deferred);
        assert!(!minimal.always_visible);
        assert_eq!(minimal.risk_level, zhuye_protocol::RiskLevel::Medium);
        assert_eq!(minimal.execution_timeout, None);
    }

    #[test]
    fn kv_store_supports_custom_limits_list_keys_and_clear() {
        let kv = PluginKvStore::new_with_limits(KvLimits {
            max_keys: 2,
            max_total_bytes: 32,
        });
        kv.set("b", "2").unwrap();
        kv.set("a", "1").unwrap();
        assert_eq!(kv.list_keys(), vec!["a", "b"]);
        assert!(kv.set("c", "3").is_err(), "超出自定义 max_keys=2 应拒写");
        kv.clear().unwrap();
        assert!(kv.is_empty());
        kv.set("c", "3").unwrap();
        assert_eq!(kv.list_keys(), vec!["c"]);
    }
}
