//! 会话级插件启停与能力配置快照事件载荷。
//!
//! 通过独立事件 [`EventMsg::PluginsConfigured`] 与 [`EventMsg::PluginState`]
//! 在握手期及响应 [`Op::QueryPlugins`] 时广播，既不破坏既有 `SessionConfiguredEvent`
//! 结构体字段，也能让 Desktop / CLI 即时感知哪些内置/外部插件当前处于启用或禁用态。

use serde::{Deserialize, Serialize};

/// 插件装配预设模式。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginProfile {
    /// 标准模式（默认）：启用全部 `default_enabled = true` 的内置插件，仅关闭显式禁用项。
    #[default]
    Standard,
    /// 纯净基座模式：关闭非基座所需的内置默认插件，仅放行显式配置启用的插件。
    Pure,
}

impl PluginProfile {
    /// 返回稳定的 snake_case 名称字符串。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Pure => "pure",
        }
    }
}

impl std::fmt::Display for PluginProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for PluginProfile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" | "std" | "default" => Ok(Self::Standard),
            "pure" | "minimal" | "base" => Ok(Self::Pure),
            other => Err(format!(
                "unknown plugin profile '{other}'; expected 'standard' or 'pure'"
            )),
        }
    }
}

/// 单个内置（bundled）插件的当前启用态描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundledPluginStatus {
    /// 内置插件名称（如 `"plan-mode"`、`"goal-mode"`、`"smart-prompt"`）。
    pub name: String,
    /// 内置默认开关（`true` 表示默认开启）。
    pub default_enabled: bool,
    /// 当前会话实际是否生效。
    pub enabled: bool,
    /// 是否被配置显式禁用（位于 `disabled_plugins`）。
    pub disabled_explicitly: bool,
}

/// 会话生效插件清单与开关配置快照。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PluginsConfiguredEvent {
    /// 当前生效的插件装配预设（如 `"standard"` 或 `"pure"`）。
    #[serde(default)]
    pub profile: String,
    /// 当前已激活生效的插件 id 列表（含内置默认插件与已安装启用插件）。
    #[serde(default)]
    pub active_plugins: Vec<String>,
    /// 明确处于禁用状态的插件 id 列表。
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    /// 所有已知内置（bundled）插件的细粒度状态表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundled_plugins: Vec<BundledPluginStatus>,
}
