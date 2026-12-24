//! `plugin` —— 插件 manifest、lifecycle 与 capability loader。
//!
//! 覆盖插件全生命周期:manifest 解析(`PluginManifest` / `PluginId` /
//! `PluginStatus` / `InstalledPluginsFile`)、本地安装与 marketplace
//! 拉取(`manager`)、五类 capability(commands / agents / hooks /
//! skills / mcp,外加 wasm_tools)的扫描与挂载(`capabilities` +
//! `loader::LoaderRegistries`),并接入 `exec::handle_reload` 的
//! plugins 分支。
//!
//! 关键 schema 字段保持一致,便于跨工具互读 manifest。
//!
//! [`runtime`] 模块承载运行时装配(`PluginRuntime` / `bootstrap_plugins`),
//! 从 `exec` 下沉而来,供 exec / serve / 门面 Builder / Python
//! 绑定共用同一套挂载入口;[`commands_registry`] 承载插件 slash 命令的
//! 注册与用户输入展开。

pub mod background_watch;
pub mod bundled;
pub mod capabilities;
pub mod code_mode;
pub mod commands_registry;
pub mod config_resolver;
pub mod dependency;
pub mod errors;
pub mod harness_profile;
pub mod identifier;
pub mod integrity;
pub mod loader;
pub mod manager;
pub mod manifest;
pub mod marketplace;
pub mod native;
pub mod privacy_masking;
pub mod release;
pub mod runtime;
pub mod skill_curator;
pub mod spill_locator;
pub mod state;
pub mod turn_meter;

// ── 公共 re-export ────────────────────────────────────────────────────

pub use background_watch::{BackgroundWatchConfig, BackgroundWatchPlugin};
pub use bundled::{
    BUNDLED_PLUGIN_DEFAULTS, bundled_plugin_default_on, bundled_plugin_enabled,
    bundled_plugin_enabled_with_profile, bundled_tool_gates, bundled_tool_gates_with_profile,
    compute_plugin_capabilities_snapshot, is_bundled_plugin,
};
pub use capabilities::host_target_triple;
pub use capabilities::{
    CapabilityError, LoadedPlugin, WasmPromptContributorLoaded, WasmToolLoaded,
    agents::LoadedAgent,
    commands::LoadedCommand,
    hooks::LoadedHook,
    mcp::{LoadedMcpServer, McpSource, McpTransportKind},
    skills::LoadedSkill,
};
pub use code_mode::CodeModePlugin;
pub use commands_registry::{CommandRegistry, ExpandError, expand_command, expand_user_input};
pub use config_resolver::{redact_sensitive_config, resolve_plugin_config};
pub use dependency::{DepResolver, ResolvedDep};
pub use errors::{PluginError, Result};
pub use harness_profile::{HarnessProfile, HarnessProfilePlugin};
pub use identifier::{MarketplaceName, PluginId, RESERVED_MARKETPLACE_NAMES};
pub use loader::{PluginWasmTrustPolicy, WasmHostPolicy};
pub use manager::{InstallReport, PluginInstallFailure, PluginManager};
pub use manifest::{
    HookSpec, ManifestIssue, ManifestIssueSeverity, MarketplaceManifest, MarketplaceSource,
    McpServerConfig, McpServerSpec, PluginAuthor, PluginDependency, PluginManifest,
    PluginMarketplaceEntry, PluginPermissionsSpec, PluginRepository, PluginUiHintEntry,
    PluginUiHints, PluginUiSlot, UserConfigOption, UserConfigType, WasmPromptContributorSpec,
    WasmToolSpec,
};
pub use native::{
    ActivePromptPolicySnapshot, ExtensionHostBridge, ExtensionSnapshotProvider,
    LlmTrafficTransform, OutboundTextBatch, PermissionModeListener, PluginContributions,
    PluginMountContext, PluginOpContext, PluginOpHandler, PluginToolTrust, PostToolSettlement,
    PostToolSettlementContext, PromptSectionContext, PromptSectionContributor, PromptTransform,
    PromptTransformContext, RuntimePlugin, RuntimePluginMetadata, SectionPlacement,
    SessionInterruptListener, SessionTurnListener, StreamDeltaUnmasker, ToolSpecTransform,
    TrafficTransformError, compute_sections_fingerprint,
};
pub use privacy_masking::{PrivacyMaskingConfig, PrivacyMaskingPlugin, PrivacyVault};
pub use release::{
    CATALOG_RELEASE_TAG, CHECKSUM_FILE, DEFAULT_API_BASE, DEFAULT_PLUGIN_REPO, PLUGIN_INDEX_FILE,
    PLUGIN_REPO_ENV, ParsedAsset, ReleaseAsset, ReleaseInstall, ReleaseLocator,
    install_from_release, parse_plugin_asset, parse_sha256_sums, select_asset, sha256_file,
    verify_against_sums,
};
pub use runtime::{
    PluginBootstrapOptions, PluginReloadMode, PluginReloadOptions, PluginReloadOutcome,
    PluginRuntime, RuntimePluginExtras, RuntimePluginSinks, SessionGenerationState,
    SharedInterruptListenersSink, SharedModeListenersSink, SharedOpHandlersSink,
    SharedPluginCapabilitiesSink, SharedPluginRuntime, SharedPostToolSettlementsSink,
    SharedPromptSectionsSink, SharedPromptTransformsSink, SharedSnapshotProvidersSink,
    SharedToolSpecTransformsSink, SharedTrafficTransformsSink, SharedTurnListenersSink,
    bootstrap_plugins, bootstrap_plugins_v2, empty_plugin_runtime, reload_plugins,
    reload_plugins_v2, try_bootstrap_plugins_v2,
};
pub use skill_curator::SkillCuratorPlugin;
pub use spill_locator::{FetchArtifactTool, SpillLocatorPlugin};
pub use state::{
    InstallationEntry, InstalledPluginsFile, KnownMarketplace, KnownMarketplacesFile, PluginScope,
    PluginStatus,
};
pub use turn_meter::{TurnMeterConfig, TurnMeterPlugin};
pub use zhuye_skills::{SkillMeta, SkillsCatalog};
pub use zhuye_subagent::{CallSubAgentTool, SubAgentFactory, SubAgentSpec};

/// `Utc::now()` 的 thin wrapper —— 给 CLI / 集成测试在不直接依赖 `chrono`
/// 的前提下构造 `InstallationEntry` / `KnownMarketplace`。
pub fn state_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

/// 用户数据目录下的 `plugins` —— `PluginManager` 默认根目录。
///
/// 优先使用非空 `ZHUYE_HOME`，否则回退到用户主目录下的 `.zhuye`。
pub fn default_plugins_root() -> Option<std::path::PathBuf> {
    zhuye_fs::data_dir().map(|dir| dir.join("plugins"))
}

/// `~/.zhuye/plugins/marketplaces.json` —— known marketplaces 持久化点。
pub fn default_marketplaces_path() -> Option<std::path::PathBuf> {
    default_plugins_root().map(|p| p.join("marketplaces.json"))
}
