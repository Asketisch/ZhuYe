//! 插件系统配置 section。
//!
//! 包含:
//! - `PluginMarketplaceConfig` / `PluginMarketplaceKind` — marketplace 源定义
//! - `PluginsSection` — 已启用插件列表 + marketplace 源

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

// ── Plugins (v1.0.0-rc2) ───────────────────────────────────────────

/// 单个 plugin 在 `[plugins.marketplaces.<name>]` 下的源定义。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PluginMarketplaceConfig {
    #[serde(rename = "type", default)]
    pub kind: PluginMarketplaceKind,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub auto_update: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginMarketplaceKind {
    #[default]
    Directory,
    File,
    Github,
    Url,
}

pub use zhuye_protocol::PluginProfile;

/// WASM 插件组件签名信任模式（对应 `[plugins.wasm].trust_mode`）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmTrustMode {
    /// 关闭验签（仅兼容本地开发调试）。
    #[default]
    Off,
    /// 若存在 `.wasm.sig.json` 旁路清单则强制校验；缺失则放行。
    OptionalVerified,
    /// 严格强制模式：必须存在 `.wasm.sig.json` 且匹配至少一把可信 Ed25519 公钥（fail-closed）。
    RequireSignature,
}

fn default_wasm_http_timeout_secs() -> u64 {
    10
}

fn default_wasm_http_max_bytes() -> usize {
    512 * 1024
}

fn default_wasm_max_kv_keys() -> usize {
    64
}

fn default_wasm_max_kv_total_bytes() -> usize {
    64 * 1024
}

/// `[plugins.wasm]` 段 —— WASM `@0.3.0` 宿主签名信任、出站 HTTP 白名单与 KV 持久化策略。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PluginWasmConfig {
    /// `.wasm` 组件签名校验模式（默认 `off`）。
    #[serde(default)]
    pub trust_mode: WasmTrustMode,
    /// 可信 Ed25519 公钥十六进制编码列表。
    #[serde(default)]
    pub trusted_public_keys: Vec<String>,
    /// 全局允许 WASM `@0.3.0 host-http` 出站的域名白名单（默认空 = `DenyAll`）。
    /// 实际授予权限取本列表与插件 manifest `[permissions].network_allowlist` 的交集。
    #[serde(default)]
    pub http_allowlist: Vec<String>,
    /// 单次 `host-http` 请求超时（秒，默认 10）。
    #[serde(default = "default_wasm_http_timeout_secs")]
    pub http_timeout_secs: u64,
    /// 单次 `host-http` 响应体上限（字节，默认 512 KiB）。
    #[serde(default = "default_wasm_http_max_bytes")]
    pub http_max_response_bytes: usize,
    /// 是否为声明 `[permissions].persist_kv = true` 的插件启用原子落盘 KV（默认 `false`）。
    #[serde(default)]
    pub persist_kv: bool,
    /// 单个 WASM 插件实例允许的最大 KV 键数（默认 64）。
    #[serde(default = "default_wasm_max_kv_keys")]
    pub max_kv_keys: usize,
    /// 单个 WASM 插件实例允许的最大 KV 总字节数（默认 64 KiB）。
    #[serde(default = "default_wasm_max_kv_total_bytes")]
    pub max_kv_total_bytes: usize,
}

impl Default for PluginWasmConfig {
    fn default() -> Self {
        Self {
            trust_mode: WasmTrustMode::Off,
            trusted_public_keys: Vec::new(),
            http_allowlist: Vec::new(),
            http_timeout_secs: default_wasm_http_timeout_secs(),
            http_max_response_bytes: default_wasm_http_max_bytes(),
            persist_kv: false,
            max_kv_keys: default_wasm_max_kv_keys(),
            max_kv_total_bytes: default_wasm_max_kv_total_bytes(),
        }
    }
}

/// `[plugins]` 段 —— 描述已启用的 plugin 与已知的 marketplace 源。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PluginsSection {
    /// 插件装配预设：`standard`（默认开启全部非实验默认插件）| `pure`（关闭非基座默认插件）。
    #[serde(default)]
    pub profile: PluginProfile,
    #[serde(default)]
    pub enabled_plugins: Vec<String>,
    /// 显式禁用列表(`[plugins].disabled_plugins`,条目形如
    /// `name@marketplace` 或裸 `name`)。统一管控所有默认开启的
    /// bundled 插件(含 `RuntimePlugin` 与门控工具插件,清单见
    /// `plugin::BUNDLED_PLUGIN_DEFAULTS`):写入即关闭对应能力
    /// 与工具(tools 面消失、tool_search 搜不到)。
    ///
    /// 与 `[active].disallowed_tools`(工具名级可见性过滤,工具已注册
    /// 仅 LLM 不可见)**粒度不同、互不替代**:前者是插件级注册开关,
    /// 后者是工具级可见性裁剪;优先级为
    /// `enabled_plugins`(针对 Pure 放行)与 `disabled_plugins > profile > default_enabled`。
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    #[serde(default)]
    pub marketplaces: HashMap<String, PluginMarketplaceConfig>,
    /// 插件专属配置表(TOML `[plugins.config.<plugin_name>]`),经 `user_config` schema
    /// 补全默认值与校验后注入 `RuntimePlugin` / `ShellHook` / WASM `@0.2.0`/`@0.3.0` `host-context`。
    #[serde(default)]
    pub config: HashMap<String, serde_json::Value>,
    /// WASM `@0.3.0` 宿主签名验签、受控出站 HTTP 与 KV 持久化策略（默认全保守关闭）。
    #[serde(default)]
    pub wasm: PluginWasmConfig,
}

impl PluginsSection {
    /// 检查某个 plugin id 是否启用。
    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        self.enabled_plugins.iter().any(|p| p == plugin_id)
    }

    /// 检查某个 plugin 是否被显式禁用(条目取 `@` 前名字比对,
    /// 与 enabled 列表的 `goal-queue@inline` 比对口径一致)。
    pub fn is_disabled(&self, name: &str) -> bool {
        self.disabled_plugins
            .iter()
            .any(|p| p.split('@').next() == Some(name))
    }
}
