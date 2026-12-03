//! 运行时插件装配 —— 启动挂载、双轨插件托管与运行期热重载同步。
//!
//! 本模块为 exec / serve / 门面 Builder / Python 绑定共用装配入口,同时承载:
//! 1. **磁盘/市场声明式插件**(`PluginManager` + `loader::register_with_config`):
//!    解析 `user_config` 默认值并注入 `ShellHook` 与 `@0.2.0` `WasmHook`/`WasmTool`;
//! 2. **进程内有状态 `RuntimePlugin`**(例如 `model-routing`):按
//!    `disabled > enabled > default_enabled` 规则挂载钩子、工具、提示词段与后台协程,
//!    并在 `reload_plugins_v2` 配置变更或禁启用切换时热重挂或取消卸载。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;

use zhuye_hooks::HookEngine;
use zhuye_mcp::McpConnectionManager;
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::ToolRegistry;

use crate::bundled::bundled_plugin_default_on;
use crate::capabilities::LoadedPlugin;
use crate::commands_registry::CommandRegistry;
use crate::config_resolver::resolve_plugin_config;
use crate::identifier::PluginId;
use crate::loader::{LoaderRegistries, register_with_config, scan, unregister};
use crate::manifest::PluginManifest;
use crate::native::{PluginMountContext, PluginToolTrust, PromptSectionContributor, RuntimePlugin};
use crate::state::PluginScope;
use crate::{PluginManager, default_plugins_root};

/// `bootstrap_plugins_v2` 的装配上下文与双轨插件选项。
pub struct PluginBootstrapOptions {
    /// 当前会话工作区根目录。
    pub workspace: PathBuf,
    /// 当前会话线程 id。
    pub session_id: zhuye_protocol::ThreadId,
    /// 共享模型注册表与凭据池。
    pub model_registry: zhuye_llm::SharedModelRegistry,
    /// `[plugins].enabled_plugins` 与 CLI `--plugin` 合并后的启用列表。
    pub enabled_plugins: Vec<String>,
    /// `[plugins].disabled_plugins` 显式禁用列表(最高优先级)。
    pub disabled_plugins: Vec<String>,
    /// `[plugins.config.<name>]` 插件专属配置映射表。
    pub plugin_configs: HashMap<String, serde_json::Value>,
    /// 无头模式等事件通道(可选)。
    pub event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
    /// 需要由插件宿主托管生命周期的进程内 `RuntimePlugin` 列表。
    pub runtime_plugins: Vec<Arc<dyn RuntimePlugin>>,
}

/// `reload_plugins_v2` 的增量热重载选项。
pub struct PluginReloadOptions {
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub plugin_configs: HashMap<String, serde_json::Value>,
    /// 热重载时替换对应 `RuntimePlugin` 实例(例如存量 `[routing]` 变化后重新构造的插件)。
    pub updated_runtime_plugins: Vec<Arc<dyn RuntimePlugin>>,
}

struct MountedPromptSection {
    plugin_name: String,
    contributor: Arc<dyn PromptSectionContributor>,
}

struct MountedRuntimePlugin {
    config: serde_json::Value,
    config_fingerprint: u64,
    cancel: CancellationToken,
    hook_names: Vec<String>,
    tool_names: Vec<String>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// 运行时插件状态:磁盘 `PluginManager` + 进程内 `RuntimePlugin` 表 + 共享 registry。
pub struct PluginRuntime {
    manager: PluginManager,
    registries: LoaderRegistries,
    enabled: HashSet<String>,
    disabled: Vec<String>,
    plugin_configs: HashMap<String, serde_json::Value>,
    /// 已挂载磁盘插件的能力快照(按插件 id 索引,供 GUI 展示)。
    capabilities: HashMap<PluginId, LoadedPlugin>,
    /// `zhuye exec` 等场景的事件发射端(可选)。
    event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
    /// 进程内有状态插件上下文与实例表。
    workspace: PathBuf,
    session_id: zhuye_protocol::ThreadId,
    model_registry: zhuye_llm::SharedModelRegistry,
    runtime_plugins: HashMap<String, Arc<dyn RuntimePlugin>>,
    mounted_runtime: HashMap<String, MountedRuntimePlugin>,
    prompt_sections: Arc<RwLock<Vec<MountedPromptSection>>>,
}

impl Drop for PluginRuntime {
    fn drop(&mut self) {
        // 确保会话关闭/对象析构时所有插件后台协程收到取消信号并及时退出,不残留悬空任务。
        for (_, mut mounted) in self.mounted_runtime.drain() {
            mounted.cancel.cancel();
            for task in mounted.tasks.drain(..) {
                task.abort();
            }
        }
    }
}

impl PluginRuntime {
    /// 构造 `PluginRuntime`;`HOME` 未设或 plugins 目录读取失败时返回 `None`。
    pub fn try_new(
        tools: Arc<ToolRegistry>,
        hooks: Arc<HookEngine>,
        mcp: Arc<McpConnectionManager>,
        skills: Arc<SkillsCatalog>,
        factory: Arc<SubAgentFactory>,
    ) -> Option<Self> {
        let root = default_plugins_root()?;
        let manager = PluginManager::load(&root).ok()?;
        let registries = LoaderRegistries::new(tools, hooks, mcp, skills, factory);
        Some(Self::new_with_manager(
            manager,
            registries,
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            zhuye_protocol::ThreadId::new(),
            Arc::new(zhuye_llm::ModelRegistry::new()),
            None,
        ))
    }

    /// 供 v2 装配与测试构造完整可控的 `PluginRuntime`。
    pub fn new_with_manager(
        manager: PluginManager,
        registries: LoaderRegistries,
        workspace: PathBuf,
        session_id: zhuye_protocol::ThreadId,
        model_registry: zhuye_llm::SharedModelRegistry,
        event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
    ) -> Self {
        Self {
            manager,
            registries,
            enabled: HashSet::new(),
            disabled: Vec::new(),
            plugin_configs: HashMap::new(),
            capabilities: HashMap::new(),
            event_tx,
            workspace,
            session_id,
            model_registry,
            runtime_plugins: HashMap::new(),
            mounted_runtime: HashMap::new(),
            prompt_sections: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// 注册(或替换)一个进程内 `RuntimePlugin`。
    pub fn register_runtime_plugin(&mut self, plugin: Arc<dyn RuntimePlugin>) {
        self.runtime_plugins
            .insert(plugin.name().to_string(), plugin);
    }

    /// 仅按 enabled 列表同步(兼容旧版单参数入口,保留既有 `disabled` 与 `plugin_configs`)。
    pub async fn sync_enabled(&mut self, enabled_list: &[String]) {
        let disabled = self.disabled.clone();
        let configs = self.plugin_configs.clone();
        self.sync_v2(enabled_list, &disabled, &configs).await;
    }

    /// Plugin v2 全量同步:同时处理磁盘声明式插件与进程内 `RuntimePlugin` 的启停、配置校验与热重挂。
    pub async fn sync_v2(
        &mut self,
        enabled_list: &[String],
        disabled_list: &[String],
        plugin_configs: &HashMap<String, serde_json::Value>,
    ) {
        self.disabled = disabled_list.to_vec();
        let configs_changed = &self.plugin_configs != plugin_configs;
        self.plugin_configs = plugin_configs.clone();

        // 1. 磁盘/市场安装插件:disabled > enabled。
        let new_disk_set: HashSet<String> = enabled_list
            .iter()
            .filter(|id| !is_entry_disabled(id, disabled_list))
            .cloned()
            .collect();
        let to_remove: Vec<String> = self.enabled.difference(&new_disk_set).cloned().collect();
        let to_enable: Vec<String> = new_disk_set.difference(&self.enabled).cloned().collect();
        let still_enabled: Vec<String> =
            new_disk_set.intersection(&self.enabled).cloned().collect();

        for id in &to_remove {
            if let Ok(pid) = PluginId::parse_user_input(id) {
                if let Err(e) = unregister(&self.registries, &pid).await {
                    tracing::warn!(plugin = %id, error = %e, "plugin unregister on reload failed");
                }
                self.capabilities.remove(&pid);
            }
        }

        let mut active_enabled: HashSet<String> = HashSet::new();

        for id in &to_enable {
            match self.enable_one(id).await {
                Ok(()) => {
                    active_enabled.insert(id.clone());
                }
                Err(e) => {
                    tracing::warn!(plugin = %id, error = %e, "plugin enable failed");
                }
            }
        }

        // 配置变化时对仍保持启用的磁盘插件也触发一次反注册再重新注册,使新配置实时透传到 ShellHook / WASM host-context。
        for id in &still_enabled {
            let needs_reload = configs_changed
                && PluginId::parse_user_input(id)
                    .ok()
                    .is_some_and(|pid| self.lookup_raw_config_by_id(&pid).is_some());
            if needs_reload {
                if let Ok(pid) = PluginId::parse_user_input(id) {
                    if let Err(e) = unregister(&self.registries, &pid).await {
                        tracing::warn!(plugin = %id, error = %e, "plugin unregister on config reload failed");
                    }
                    self.capabilities.remove(&pid);
                }
                match self.enable_one(id).await {
                    Ok(()) => {
                        active_enabled.insert(id.clone());
                    }
                    Err(e) => {
                        tracing::warn!(plugin = %id, error = %e, "plugin re-enable on config reload failed");
                    }
                }
            } else {
                active_enabled.insert(id.clone());
            }
        }

        // 修复原因/依据:原实现直接把包含失败项的 new_disk_set 写入 self.enabled,导致启用或重载失败的
        // 插件被误记为已启用,后续 sync_v2 会误归入 still_enabled 而永不重试;仅登记真正成功的条目。
        self.enabled = active_enabled;

        // 2. 进程内 `RuntimePlugin`:按 `disabled > enabled > default_enabled` 与配置变更热插拔。
        self.sync_runtime_plugins(enabled_list, disabled_list).await;
    }

    async fn sync_runtime_plugins(&mut self, enabled_list: &[String], disabled_list: &[String]) {
        let names: Vec<String> = self.runtime_plugins.keys().cloned().collect();
        for name in names {
            let Some(plugin) = self.runtime_plugins.get(&name).cloned() else {
                continue;
            };
            let should_enable = !is_entry_disabled(&name, disabled_list)
                && (is_entry_matching(enabled_list, &name)
                    || plugin.default_enabled()
                    || bundled_plugin_default_on(&name));

            if !should_enable {
                if self.mounted_runtime.contains_key(&name) {
                    self.unmount_runtime_plugin(&name).await;
                    tracing::info!(plugin = %name, "runtime plugin unmounted (disabled)");
                }
                continue;
            }

            let resolved_cfg = self.resolve_runtime_plugin_config(&name);
            let fingerprint = plugin.config_fingerprint();
            let needs_mount = match self.mounted_runtime.get(&name) {
                None => true,
                Some(mounted) => {
                    mounted.config != resolved_cfg || mounted.config_fingerprint != fingerprint
                }
            };
            if !needs_mount {
                continue;
            }
            if self.mounted_runtime.contains_key(&name) {
                self.unmount_runtime_plugin(&name).await;
                tracing::info!(plugin = %name, "runtime plugin reloading due to config change");
            }
            self.mount_runtime_plugin(&name, plugin, resolved_cfg, fingerprint)
                .await;
        }
    }

    async fn mount_runtime_plugin(
        &mut self,
        name: &str,
        plugin: Arc<dyn RuntimePlugin>,
        config: serde_json::Value,
        config_fingerprint: u64,
    ) {
        let cancel = CancellationToken::new();
        let ctx = PluginMountContext {
            plugin_id: name.to_string(),
            config: config.clone(),
            workspace: self.workspace.clone(),
            session_id: self.session_id,
            model_registry: Arc::clone(&self.model_registry),
            event_tx: self.event_tx.clone(),
            cancel: cancel.clone(),
        };
        match plugin.mount(ctx).await {
            Ok(contrib) => {
                let mut hook_names = Vec::with_capacity(contrib.hooks.len());
                for hook in contrib.hooks {
                    hook_names.push(hook.name().to_string());
                    self.registries.hooks.register_dyn(hook);
                }
                let mut tool_names = Vec::with_capacity(contrib.tools.len());
                for (trust, tool) in contrib.tools {
                    tool_names.push(tool.name().to_string());
                    match trust {
                        PluginToolTrust::Builtin => self.registries.tools.register(tool),
                        PluginToolTrust::Runtime => {
                            self.registries.tools.register_runtime_tool(tool)
                        }
                        PluginToolTrust::ExternalPlugin => {
                            self.registries.tools.register_plugin_tool(name, tool)
                        }
                    }
                }
                if !contrib.prompt_sections.is_empty() {
                    let mut sections = self.prompt_sections.write();
                    for contributor in contrib.prompt_sections {
                        sections.push(MountedPromptSection {
                            plugin_name: name.to_string(),
                            contributor,
                        });
                    }
                }
                let hook_cnt = hook_names.len();
                let tool_cnt = tool_names.len();
                let task_cnt = contrib.tasks.len();
                self.mounted_runtime.insert(
                    name.to_string(),
                    MountedRuntimePlugin {
                        config,
                        config_fingerprint,
                        cancel,
                        hook_names,
                        tool_names,
                        tasks: contrib.tasks,
                    },
                );
                tracing::info!(
                    plugin = %name,
                    hooks = hook_cnt,
                    tools = tool_cnt,
                    tasks = task_cnt,
                    "runtime plugin mounted"
                );
            }
            Err(e) => {
                cancel.cancel();
                tracing::warn!(plugin = %name, error = %e, "runtime plugin mount failed");
            }
        }
    }

    async fn unmount_runtime_plugin(&mut self, name: &str) {
        let Some(mut mounted) = self.mounted_runtime.remove(name) else {
            return;
        };
        mounted.cancel.cancel();
        for hook_name in &mounted.hook_names {
            self.registries.hooks.unregister(hook_name);
        }
        for tool_name in &mounted.tool_names {
            self.registries.tools.unregister(tool_name);
        }
        {
            let mut sections = self.prompt_sections.write();
            sections.retain(|s| s.plugin_name != name);
        }
        for mut task in mounted.tasks.drain(..) {
            tokio::select! {
                _ = &mut task => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                    task.abort();
                }
            }
        }
    }

    /// 检查某进程内 `RuntimePlugin` 当前是否已挂载激活。
    pub fn is_runtime_mounted(&self, name: &str) -> bool {
        self.mounted_runtime.contains_key(name)
    }

    /// 获取当前已挂载插件贡献的全部系统提示词段贡献器。
    pub fn prompt_sections(&self) -> Vec<Arc<dyn PromptSectionContributor>> {
        self.prompt_sections
            .read()
            .iter()
            .map(|s| Arc::clone(&s.contributor))
            .collect()
    }

    /// 只读访问插件命令注册表 —— 用户输入 `/cmd args` 展开用。
    pub fn commands(&self) -> Arc<CommandRegistry> {
        Arc::clone(&self.registries.commands)
    }

    /// 已挂载插件的**能力快照**(按插件 id 索引)。
    pub fn capabilities(&self) -> &HashMap<PluginId, LoadedPlugin> {
        &self.capabilities
    }

    /// 单个插件的能力快照(未挂载 → `None`)。
    pub fn plugin_capabilities(&self, id: &PluginId) -> Option<&LoadedPlugin> {
        self.capabilities.get(id)
    }

    /// 挂载用户级 slash 命令目录(B4):`<ws>/.zhuye/commands` 与 `~/.zhuye/commands`。
    pub fn register_user_commands(&self, dirs: &[PathBuf]) -> usize {
        self.registries.commands.register_user_dirs(dirs)
    }

    fn lookup_raw_config<'a>(&'a self, candidates: &[&str]) -> Option<&'a serde_json::Value> {
        for key in candidates {
            if let Some(val) = self.plugin_configs.get(*key) {
                return Some(val);
            }
        }
        None
    }

    fn lookup_raw_config_by_id(&self, id: &PluginId) -> Option<&serde_json::Value> {
        let full = id.to_string();
        let short = id.name();
        self.lookup_raw_config(&[&full, short])
    }

    fn resolve_runtime_plugin_config(&self, name: &str) -> serde_json::Value {
        let raw = self.lookup_raw_config(&[name]);
        // 若同名清单恰好已安装到磁盘,复用其 user_config 校验与默认值填充;否则直接透传配置对象。
        if let Some(id) = self
            .manager
            .list_installed()
            .into_iter()
            .find(|(pid, _)| pid.name() == name)
            .map(|(pid, _)| pid)
            && let Some(entry) = self.manager.lookup_entry(&id)
            && let Some(manifest_path) = PluginManifest::find_in_dir(&entry.install_path)
            && let Ok(manifest) = PluginManifest::from_path(&manifest_path)
        {
            match resolve_plugin_config(&manifest, raw) {
                Ok(v) => return v,
                Err(e) => {
                    tracing::warn!(plugin = %name, error = %e, "runtime plugin user_config validation warning");
                }
            }
        }
        raw.cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()))
    }

    async fn enable_one(&mut self, id_str: &str) -> Result<(), String> {
        let id = PluginId::parse_user_input(id_str).map_err(|e| e.to_string())?;
        let entry = self
            .manager
            .lookup_entry(&id)
            .ok_or_else(|| format!("plugin not installed: {id_str}"))?;
        let manifest_path = PluginManifest::find_in_dir(&entry.install_path).ok_or_else(|| {
            format!(
                "未在 {} 下找到 plugin.toml 或 .claude-plugin/plugin.json",
                entry.install_path.display()
            )
        })?;
        let manifest = PluginManifest::from_path(&manifest_path).map_err(|e| e.to_string())?;
        let raw_cfg = self.lookup_raw_config(&[id_str, id.name(), manifest.name.as_str()]);
        let resolved_cfg = resolve_plugin_config(&manifest, raw_cfg)?;

        let (loaded, scan_errs) = scan(&id, &manifest, &entry.install_path);
        for e in &scan_errs {
            tracing::warn!(
                plugin = %id_str,
                capability = %e.capability,
                error = %e.message,
                "plugin capability scan warning"
            );
        }
        let skill_count = loaded.skills.len();
        let command_count = loaded.commands.len();
        let scope_str = match entry.scope {
            PluginScope::Managed => "managed",
            PluginScope::User => "user",
            PluginScope::Project => "project",
            PluginScope::Local => "local",
        };
        let version = entry.version.clone();
        if let Err(errs) =
            register_with_config(&self.registries, &loaded, Some(&resolved_cfg)).await
        {
            let msg = errs
                .iter()
                .map(|e| format!("{}:{}: {}", e.capability, e.name, e.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(msg);
        }
        self.capabilities.insert(id.clone(), loaded);
        tracing::info!(plugin = %id_str, "plugin capabilities registered");
        if let Some(tx) = &self.event_tx {
            let msg = zhuye_protocol::EventMsg::PluginLoaded(zhuye_protocol::PluginLoadedEvent {
                plugin: id_str.to_string(),
                scope: scope_str.to_string(),
                version,
                skill_count,
                command_count,
            });
            let _ = tx
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    msg,
                ))
                .await;
        }
        Ok(())
    }
}

fn is_entry_matching(list: &[String], name: &str) -> bool {
    let short = name.split('@').next().unwrap_or(name);
    list.iter().any(|entry| {
        if entry.contains('@') && name.contains('@') {
            entry == name
        } else {
            entry.split('@').next() == Some(short)
        }
    })
}

fn is_entry_disabled(id_or_name: &str, disabled_list: &[String]) -> bool {
    let short = id_or_name.split('@').next().unwrap_or(id_or_name);
    disabled_list.iter().any(|entry| {
        if entry.contains('@') && id_or_name.contains('@') {
            entry == id_or_name
        } else {
            entry.split('@').next() == Some(short)
        }
    })
}

/// 共享 `Arc<tokio::sync::Mutex<Option<PluginRuntime>>>` 供 reload task 异步更新。
pub type SharedPluginRuntime = Arc<tokio::sync::Mutex<Option<PluginRuntime>>>;

/// 构造一个"无插件"的空 runtime 句柄 —— 测试 / 不启用插件的调用方使用。
pub fn empty_plugin_runtime() -> SharedPluginRuntime {
    Arc::new(tokio::sync::Mutex::new(None))
}

/// 启动期(兼容入口):构造 runtime 并同步 enabled 列表。
pub async fn bootstrap_plugins(
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookEngine>,
    mcp: Arc<McpConnectionManager>,
    skills: Arc<SkillsCatalog>,
    factory: Arc<SubAgentFactory>,
    enabled_list: &[String],
    event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
) -> SharedPluginRuntime {
    let shared: SharedPluginRuntime = Arc::new(tokio::sync::Mutex::new(None));
    let Some(mut rt) = PluginRuntime::try_new(tools, hooks, mcp, skills, factory) else {
        tracing::debug!("plugin runtime skipped (no HOME or plugins root)");
        return shared;
    };
    if let Some(tx) = event_tx {
        rt.event_tx = Some(tx);
    }
    rt.sync_enabled(enabled_list).await;
    *shared.lock().await = Some(rt);
    shared
}

/// 启动期(Plugin v2 入口):装配磁盘插件与进程内 `RuntimePlugin`,注入 `disabled_plugins` 与 `[plugins.config]`。
///
/// 即使测试环境未设置 `HOME` 或尚未执行 `zhuye plugin install`,只要传入了 `RuntimePlugin`,
/// 仍会以内存态 `PluginManager` 初始化宿主并挂载默认启用的进程内插件。
pub async fn bootstrap_plugins_v2(
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookEngine>,
    mcp: Arc<McpConnectionManager>,
    skills: Arc<SkillsCatalog>,
    factory: Arc<SubAgentFactory>,
    opts: PluginBootstrapOptions,
) -> SharedPluginRuntime {
    let shared: SharedPluginRuntime = Arc::new(tokio::sync::Mutex::new(None));
    let registries = LoaderRegistries::new(tools, hooks, mcp, skills, factory);
    let manager = default_plugins_root()
        .and_then(|root| PluginManager::load(&root).ok())
        .unwrap_or_else(|| PluginManager::new(std::env::temp_dir().join("zhuye-plugins-empty")));
    let mut rt = PluginRuntime::new_with_manager(
        manager,
        registries,
        opts.workspace,
        opts.session_id,
        opts.model_registry,
        opts.event_tx,
    );
    for plugin in opts.runtime_plugins {
        rt.register_runtime_plugin(plugin);
    }
    rt.sync_v2(
        &opts.enabled_plugins,
        &opts.disabled_plugins,
        &opts.plugin_configs,
    )
    .await;
    *shared.lock().await = Some(rt);
    shared
}

/// reload 时 plugins 段变更(兼容入口):仅 diff enabled 列表并同步。
pub async fn reload_plugins(shared: &SharedPluginRuntime, enabled_list: &[String]) {
    let mut guard = shared.lock().await;
    if let Some(rt) = guard.as_mut() {
        rt.sync_enabled(enabled_list).await;
    }
}

/// reload 时配置段变更(Plugin v2 入口):同时同步 `enabled`、`disabled`、`plugin_configs` 与替身 `RuntimePlugin`。
pub async fn reload_plugins_v2(shared: &SharedPluginRuntime, opts: PluginReloadOptions) {
    let mut guard = shared.lock().await;
    if let Some(rt) = guard.as_mut() {
        for plugin in opts.updated_runtime_plugins {
            rt.register_runtime_plugin(plugin);
        }
        rt.sync_v2(
            &opts.enabled_plugins,
            &opts.disabled_plugins,
            &opts.plugin_configs,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarketplaceName;
    use crate::native::PluginContributions;
    use std::sync::atomic::Ordering;
    use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};

    fn test_registries_and_hooks() -> (
        LoaderRegistries,
        Arc<HookEngine>,
        Arc<zhuye_llm::ModelRegistry>,
    ) {
        let tools = Arc::new(ToolRegistry::new());
        let hooks = Arc::new(HookEngine::new());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mcp = Arc::new(McpConnectionManager::new(tx));
        let skills = Arc::new(SkillsCatalog::new());
        let registry = Arc::new(zhuye_llm::ModelRegistry::new());
        let factory = Arc::new(SubAgentFactory::new(
            zhuye_protocol::ThreadId::new(),
            "openai/gpt-4o",
            Arc::clone(&registry),
            None,
            Arc::clone(&tools),
            CancellationToken::new(),
            None,
        ));
        let registries = LoaderRegistries::new(tools, Arc::clone(&hooks), mcp, skills, factory);
        (registries, hooks, registry)
    }

    struct TestHook(String);

    #[async_trait::async_trait]
    impl Hook for TestHook {
        fn name(&self) -> &str {
            &self.0
        }
        fn description(&self) -> &str {
            "test hook"
        }
        fn events(&self) -> &[HookEventKind] {
            &[HookEventKind::BeforeModelCall]
        }
        async fn handle(&self, _event: &HookEvent) -> Result<HookDecision, HookError> {
            Ok(HookDecision::Allow)
        }
    }

    struct DummyRuntimePlugin {
        default_on: bool,
        cancel_count: Arc<std::sync::atomic::AtomicUsize>,
        fingerprint: Arc<std::sync::atomic::AtomicU64>,
    }

    #[async_trait::async_trait]
    impl RuntimePlugin for DummyRuntimePlugin {
        fn name(&self) -> &str {
            "dummy-routing"
        }
        fn default_enabled(&self) -> bool {
            self.default_on
        }
        fn config_fingerprint(&self) -> u64 {
            self.fingerprint.load(Ordering::Relaxed)
        }
        async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
            let cancel_count = Arc::clone(&self.cancel_count);
            let token = ctx.cancel.clone();
            let handle = tokio::spawn(async move {
                token.cancelled().await;
                cancel_count.fetch_add(1, Ordering::Relaxed);
            });
            let suffix = ctx
                .config
                .get("tag")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            Ok(PluginContributions {
                hooks: vec![Arc::new(TestHook(format!("dummy-hook:{suffix}")))],
                ..Default::default()
            }
            .with_task(handle))
        }
    }

    trait WithTaskExt {
        fn with_task(self, h: tokio::task::JoinHandle<()>) -> Self;
    }
    impl WithTaskExt for PluginContributions {
        fn with_task(mut self, h: tokio::task::JoinHandle<()>) -> Self {
            self.tasks.push(h);
            self
        }
    }

    #[tokio::test]
    async fn runtime_plugin_mounts_and_hot_unmounts_on_disable() {
        let dir = tempfile::tempdir().unwrap();
        let (registries, hooks, registry) = test_registries_and_hooks();

        let mut rt = PluginRuntime::new_with_manager(
            PluginManager::new(dir.path()),
            registries,
            dir.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry,
            None,
        );
        let cancel_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fingerprint = Arc::new(std::sync::atomic::AtomicU64::new(1));
        rt.register_runtime_plugin(Arc::new(DummyRuntimePlugin {
            default_on: true,
            cancel_count: Arc::clone(&cancel_count),
            fingerprint: Arc::clone(&fingerprint),
        }));

        // 1. 默认开启自动挂载。
        let mut cfgs = HashMap::new();
        cfgs.insert("dummy-routing".into(), serde_json::json!({"tag": "v1"}));
        rt.sync_v2(&[], &[], &cfgs).await;
        assert!(rt.is_runtime_mounted("dummy-routing"));
        assert!(hooks.hook_names().iter().any(|n| n == "dummy-hook:v1"));

        // 2. 配置变更触发热重挂(先卸载旧钩子并取消旧任务,再挂载新钩子)。
        cfgs.insert("dummy-routing".into(), serde_json::json!({"tag": "v2"}));
        rt.sync_v2(&[], &[], &cfgs).await;
        assert_eq!(cancel_count.load(Ordering::Relaxed), 1);
        assert!(!hooks.hook_names().iter().any(|n| n == "dummy-hook:v1"));
        assert!(hooks.hook_names().iter().any(|n| n == "dummy-hook:v2"));

        // 3. 加入 disabled_plugins 后热卸载并彻底清理钩子与第二代协程。
        rt.sync_v2(&[], &["dummy-routing@inline".into()], &cfgs)
            .await;
        assert_eq!(cancel_count.load(Ordering::Relaxed), 2);
        assert!(!rt.is_runtime_mounted("dummy-routing"));
        assert!(!hooks.hook_names().iter().any(|n| n == "dummy-hook:v2"));
    }

    #[tokio::test]
    async fn disk_plugin_user_config_defaults_reach_shell_hook() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_src = dir.path().join("src-plugin");
        std::fs::create_dir_all(plugin_src.join("hooks")).unwrap();
        std::fs::write(
            plugin_src.join("plugin.toml"),
            r#"
name = "cfg-hook-demo"
version = "0.1.0"
hooks = "hooks/hooks.json"

[user_config.mode]
type = "string"
title = "模式"
description = "运行模式"
default = "strict"
"#,
        )
        .unwrap();
        std::fs::write(
            plugin_src.join("hooks/hooks.json"),
            r#"{
  "hooks": {
    "before_model_call": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "cfg=$(printf '%s' \"$ZHUYE_PLUGIN_CONFIG_JSON\" | tr -d '\"'); printf '{\"decision\":\"switch_model\",\"model_spec\":\"stub/m2\",\"reason\":\"%s\"}' \"$cfg\""
          }
        ]
      }
    ]
  }
}"#,
        )
        .unwrap();

        let plugins_root = dir.path().join("root");
        let mut mgr = PluginManager::new(&plugins_root);
        let (id, _) = mgr
            .install_local(&plugin_src, &MarketplaceName::inline(), PluginScope::User)
            .expect("install_local 应成功");

        let (registries, hooks, registry) = test_registries_and_hooks();

        let mut rt = PluginRuntime::new_with_manager(
            mgr,
            registries,
            dir.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry,
            None,
        );
        let mut cfgs = HashMap::new();
        cfgs.insert("cfg-hook-demo".into(), serde_json::json!({"threshold": 42}));
        rt.sync_v2(&[id.to_string()], &[], &cfgs).await;

        let ev = HookEvent::BeforeModelCall {
            model_spec: "stub/m1".into(),
            effort: zhuye_protocol::ReasoningEffortMirror::Medium,
            iteration: 0,
            prompt_chars: 10,
            last_user_text: "hi".into(),
            needs_tools: false,
            recent_failures: 0,
            ctx: zhuye_hooks::HookContext {
                session_id: zhuye_protocol::ThreadId::new(),
                turn_id: zhuye_protocol::TurnId::new(),
                workspace: dir.path().to_path_buf(),
                permission_mode: zhuye_protocol::PermissionMode::Auto,
                approval_policy: None,
            },
        };
        let res = hooks.dispatch(&ev).await.resolve();
        let sw = res.switched_model.expect("shell hook 应生效并切模");
        assert_eq!(sw.model_spec, "stub/m2");
        assert!(sw.reason.contains("mode:strict"), "reason={}", sw.reason);
        assert!(sw.reason.contains("threshold:42"), "reason={}", sw.reason);
    }

    #[tokio::test]
    async fn sync_v2_does_not_mark_failed_plugin_enabled_and_retries_after_fix() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_src = dir.path().join("retry-plugin");
        std::fs::create_dir_all(&plugin_src).unwrap();
        std::fs::write(
            plugin_src.join("plugin.toml"),
            "name = \"retry-plugin\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let plugins_root = dir.path().join("plugins_root");
        let mut mgr = PluginManager::new(&plugins_root);
        let (id, entry) = mgr
            .install_local(&plugin_src, &MarketplaceName::inline(), PluginScope::User)
            .unwrap();
        let manifest_path = entry.install_path.join("plugin.toml");
        // 安装后破坏已落盘的 plugin.toml,使 enable_one 解析失败
        std::fs::write(&manifest_path, "not valid toml ===").unwrap();

        let (registries, _, registry) = test_registries_and_hooks();
        let mut rt = PluginRuntime::new_with_manager(
            mgr,
            registries,
            dir.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry,
            None,
        );

        // 首次 sync:enable_one 失败,不得登记在 self.enabled
        rt.sync_v2(&[id.to_string()], &[], &HashMap::new()).await;
        assert!(
            !rt.enabled.contains(&id.to_string()),
            "启用失败的插件不应被记录在 enabled 中"
        );

        // 修复 manifest 后用完全相同的 enabled_list 再次 sync:应重试并成功启用
        std::fs::write(
            &manifest_path,
            "name = \"retry-plugin\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        rt.sync_v2(&[id.to_string()], &[], &HashMap::new()).await;
        assert!(
            rt.enabled.contains(&id.to_string()),
            "修复 manifest 后同 enabled_list 再次 sync_v2 必须重试并启用"
        );
    }
}
