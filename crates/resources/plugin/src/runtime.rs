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

use crate::bundled::{bundled_plugin_default_on, compute_plugin_capabilities_snapshot};
use crate::capabilities::LoadedPlugin;
use crate::commands_registry::CommandRegistry;
use crate::config_resolver::resolve_plugin_config;
use crate::identifier::PluginId;
use crate::loader::{LoaderRegistries, register_with_config, scan, unregister};
use crate::manifest::{PluginManifest, PluginUiHints};
use crate::native::{
    ExtensionHostBridge, ExtensionSnapshotProvider, LlmTrafficTransform, PermissionModeListener,
    PluginMountContext, PluginOpHandler, PluginToolTrust, PostToolSettlement,
    PromptSectionContributor, PromptTransform, RuntimePlugin, SessionInterruptListener,
    SessionTurnListener, ToolSpecTransform,
};
use crate::state::PluginScope;
use crate::{PluginManager, default_plugins_root};

/// 插件提示词段对外共享写入槽（供 `core::AgentConfig` 直接读取）。
pub type SharedPromptSectionsSink = Arc<RwLock<Vec<Arc<dyn PromptSectionContributor>>>>;
/// LLM 双向流量变换器对外共享写入槽（供 `core::AgentConfig` 与 `ToolExecutionQueue` 读取）。
pub type SharedTrafficTransformsSink = Arc<RwLock<Vec<Arc<dyn LlmTrafficTransform>>>>;
/// 插件系统提示词变换器共享写入槽（如 `smart-prompt`）。
pub type SharedPromptTransformsSink = Arc<RwLock<Vec<Arc<dyn PromptTransform>>>>;
/// 插件工具规格变换器共享写入槽（如 `smart-prompt`）。
pub type SharedToolSpecTransformsSink = Arc<RwLock<Vec<Arc<dyn ToolSpecTransform>>>>;
/// 工具结算拦截器共享写入槽（如 `plan-mode` 拦截 `EnterPlanMode`/`ExitPlanMode`）。
pub type SharedPostToolSettlementsSink = Arc<RwLock<Vec<Arc<dyn PostToolSettlement>>>>;
/// 控制面 `Op` 路由表共享写入槽（按 `Op::discriminant()` 映射）。
pub type SharedOpHandlersSink = Arc<RwLock<HashMap<String, Arc<dyn PluginOpHandler>>>>;
/// 插件扩展状态快照表共享写入槽（按 `extension_id` 映射）。
pub type SharedSnapshotProvidersSink =
    Arc<RwLock<HashMap<String, Arc<dyn ExtensionSnapshotProvider>>>>;
/// 权限模式切换监听器共享写入槽。
pub type SharedModeListenersSink = Arc<RwLock<Vec<Arc<dyn PermissionModeListener>>>>;
/// 会话中断监听器共享写入槽。
pub type SharedInterruptListenersSink = Arc<RwLock<Vec<Arc<dyn SessionInterruptListener>>>>;
/// 会话回合起止监听器共享写入槽。
pub type SharedTurnListenersSink = Arc<RwLock<Vec<Arc<dyn SessionTurnListener>>>>;
/// 当前生效插件能力快照共享写入槽（供 `SessionConfigured` 握手前置广播与 `Op::QueryPlugins` 读取）。
pub type SharedPluginCapabilitiesSink = Arc<RwLock<zhuye_protocol::PluginsConfiguredEvent>>;

/// 聚合各类扩展能力写回 `AgentThread` / `AgentConfig` 的可选共享槽。
#[derive(Clone, Default)]
pub struct RuntimePluginSinks {
    pub prompt_transforms: Option<SharedPromptTransformsSink>,
    pub tool_spec_transforms: Option<SharedToolSpecTransformsSink>,
    pub post_tool_settlements: Option<SharedPostToolSettlementsSink>,
    pub op_handlers: Option<SharedOpHandlersSink>,
    pub state_snapshots: Option<SharedSnapshotProvidersSink>,
    pub mode_listeners: Option<SharedModeListenersSink>,
    pub interrupt_listeners: Option<SharedInterruptListenersSink>,
    pub turn_listeners: Option<SharedTurnListenersSink>,
    pub capabilities: Option<SharedPluginCapabilitiesSink>,
}

/// 传入 `PluginBootstrapOptions` 的扩展装配上下文（默认全缺省，兼容既有测试与轻量调用方）。
#[derive(Clone, Default)]
pub struct RuntimePluginExtras {
    /// 插件装配预设（`Standard` / `Pure`）。
    pub profile: zhuye_protocol::PluginProfile,
    /// 可选宿主桥接器（由 `core` 实现并注入）。
    pub host_bridge: Option<Arc<dyn ExtensionHostBridge>>,
    /// 共享审批上下文（`plan-mode` 据此注册交互记录到 `pending_interactions()`）。
    pub approval_context: Option<Arc<zhuye_tools::ApprovalContext>>,
    /// 会话共享权限模式读写锁。
    pub permission_mode: Option<Arc<RwLock<zhuye_protocol::PermissionMode>>>,
    /// 各扩展能力写入槽集合。
    pub sinks: RuntimePluginSinks,
    /// 额外提示词覆盖目录（透传给 `smart-prompt`）。
    pub extra_prompt_dirs: Vec<PathBuf>,
    /// 初始显式提示词方案（透传给 `smart-prompt`）。
    pub initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    /// WASM `@0.3.0` 宿主签名信任、HTTP 出站白名单与持久化 KV 策略。
    pub wasm_policy: crate::loader::WasmHostPolicy,
    /// 额外磁盘插件根目录（用于测试或嵌入方免污染 `$ZHUYE_HOME`）。
    pub extra_plugin_dirs: Vec<PathBuf>,
    /// 可选嵌套工具执行器（注入 `PluginMountContext`，供任意 `RuntimePlugin` 安全编排工具调用）。
    pub nested_executor: Option<Arc<dyn zhuye_tools::NestedToolExecutor>>,
    /// 可选线程隔离溢出工件注册表（注入 `PluginMountContext`）。
    pub spill_registry: Option<Arc<zhuye_tools::SpillRegistry>>,
}

/// 热重载调度模式：默认对仍在执行回合的会话延后切换代际，防止中途工具/钩子突变。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PluginReloadMode {
    /// 若仍有任意会话处于回合执行中，则暂存重载等待全部在途回合收敛后原子切换代际。
    #[default]
    DeferredForActiveSessions,
    /// 不等待在途回合，立即执行热重载并递增代际。
    Immediate,
}

/// 单个会话线程当前的插件代际与在途状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGenerationState {
    pub session_id: zhuye_protocol::ThreadId,
    pub active_generation: u64,
    pub pending_generation: Option<u64>,
    pub in_flight: bool,
}

/// `reload_plugins_v2` 的调度结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginReloadOutcome {
    /// 本次重载已立即应用到当前运行时，新代际编号为 `generation`。
    Applied { generation: u64 },
    /// 存在在途会话，已暂存重载并将在在途回合完成后切换至 `pending_generation`。
    Deferred { pending_generation: u64 },
}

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
    /// 可选同步写入的 `AgentConfig` 系统提示词段句柄。
    pub prompt_sections_sink: Option<SharedPromptSectionsSink>,
    /// 可选同步写入的 `AgentConfig`/`ToolExecutionQueue` 双向流量变换句柄。
    pub traffic_transforms_sink: Option<SharedTrafficTransformsSink>,
    /// 扩展预设、宿主桥接与 SPI 写入槽（`Default::default()` 时退化为仅挂载基础贡献）。
    pub extra: RuntimePluginExtras,
}

/// `reload_plugins_v2` 的增量热重载选项。
#[derive(Default)]
pub struct PluginReloadOptions {
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub plugin_configs: HashMap<String, serde_json::Value>,
    /// 可选更新预设模式（`Some(Pure)` / `Some(Standard)`）；`None` 时保持当前预设。
    pub profile: Option<zhuye_protocol::PluginProfile>,
    /// 热重载时替换对应 `RuntimePlugin` 实例(例如存量 `[routing]` 变化后重新构造的插件)。
    pub updated_runtime_plugins: Vec<Arc<dyn RuntimePlugin>>,
    /// 热重载应用策略（默认对在途会话延后切换代际）。
    pub reload_mode: PluginReloadMode,
}

struct MountedPromptSection {
    plugin_name: String,
    contributor: Arc<dyn PromptSectionContributor>,
}

struct MountedTrafficTransform {
    plugin_name: String,
    transform: Arc<dyn LlmTrafficTransform>,
}

struct MountedPromptTransform {
    plugin_name: String,
    transform: Arc<dyn PromptTransform>,
}

struct MountedToolSpecTransform {
    plugin_name: String,
    transform: Arc<dyn ToolSpecTransform>,
}

struct MountedPostToolSettlement {
    plugin_name: String,
    settlement: Arc<dyn PostToolSettlement>,
}

struct MountedOpHandler {
    plugin_name: String,
    handler: Arc<dyn PluginOpHandler>,
}

struct MountedStateSnapshot {
    plugin_name: String,
    provider: Arc<dyn ExtensionSnapshotProvider>,
}

struct MountedModeListener {
    plugin_name: String,
    listener: Arc<dyn PermissionModeListener>,
}

struct MountedInterruptListener {
    plugin_name: String,
    listener: Arc<dyn SessionInterruptListener>,
}

struct MountedTurnListener {
    plugin_name: String,
    listener: Arc<dyn SessionTurnListener>,
}

struct MountedRuntimePlugin {
    config: serde_json::Value,
    config_fingerprint: u64,
    cancel: CancellationToken,
    hook_names: Vec<String>,
    tool_names: Vec<String>,
    always_on_tool_names: Vec<String>,
    has_commands: bool,
    has_skills: bool,
    subagent_tool_names: Vec<String>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    ui_hints: Option<PluginUiHints>,
}

/// 运行时插件状态:磁盘 `PluginManager` + 进程内 `RuntimePlugin` 表 + 共享 registry。
pub struct PluginRuntime {
    manager: PluginManager,
    registries: LoaderRegistries,
    enabled: HashSet<String>,
    disabled: Vec<String>,
    plugin_configs: HashMap<String, serde_json::Value>,
    /// 已挂载磁盘插件的能力快照与 manifest UI 提示(按插件 id 索引,供 GUI 展示)。
    capabilities: HashMap<PluginId, LoadedPlugin>,
    disk_ui_hints: HashMap<PluginId, Option<PluginUiHints>>,
    /// `zhuye exec` 等场景的事件发射端(可选)。
    event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
    /// 进程内有状态插件上下文与实例表。
    workspace: PathBuf,
    session_id: zhuye_protocol::ThreadId,
    model_registry: zhuye_llm::SharedModelRegistry,
    runtime_plugins: HashMap<String, Arc<dyn RuntimePlugin>>,
    mounted_runtime: HashMap<String, MountedRuntimePlugin>,
    /// 插件运行期注册的提示词段（与 `disk_prompt_sections` / `serve` 远程段统一同步至 `prompt_sections_sink`）。
    prompt_sections: Arc<RwLock<Vec<MountedPromptSection>>>,
    /// `serve` 协议客户端经 `Op::RegisterPromptSection` 注入的远程提示词段（热重载期间保留）。
    external_prompt_sections: Arc<RwLock<HashMap<String, Arc<dyn PromptSectionContributor>>>>,
    traffic_transforms: Arc<RwLock<Vec<MountedTrafficTransform>>>,
    prompt_transforms: Arc<RwLock<Vec<MountedPromptTransform>>>,
    tool_spec_transforms: Arc<RwLock<Vec<MountedToolSpecTransform>>>,
    post_tool_settlements: Arc<RwLock<Vec<MountedPostToolSettlement>>>,
    op_handlers: Arc<RwLock<Vec<MountedOpHandler>>>,
    state_snapshots: Arc<RwLock<Vec<MountedStateSnapshot>>>,
    mode_listeners: Arc<RwLock<Vec<MountedModeListener>>>,
    interrupt_listeners: Arc<RwLock<Vec<MountedInterruptListener>>>,
    turn_listeners: Arc<RwLock<Vec<MountedTurnListener>>>,
    prompt_sections_sink: Option<SharedPromptSectionsSink>,
    traffic_transforms_sink: Option<SharedTrafficTransformsSink>,
    profile: zhuye_protocol::PluginProfile,
    last_enabled_list: Vec<String>,
    host_bridge: Option<Arc<dyn ExtensionHostBridge>>,
    approval_context: Option<Arc<zhuye_tools::ApprovalContext>>,
    permission_mode: Option<Arc<RwLock<zhuye_protocol::PermissionMode>>>,
    extra_sinks: RuntimePluginSinks,
    extra_prompt_dirs: Vec<PathBuf>,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    nested_executor: Option<Arc<dyn zhuye_tools::NestedToolExecutor>>,
    spill_registry: Option<Arc<zhuye_tools::SpillRegistry>>,
    /// 当前已激活的全局插件装配代际编号（从 1 起单调递增）。
    generation: u64,
    /// 会话级代际与在途 状态表（`SessionPluginGeneration`）。
    session_generations: HashMap<zhuye_protocol::ThreadId, SessionGenerationState>,
    /// 每会话当前在途回合引用计数，防止并发子回合提前清零 `in_flight`。
    active_turn_counts: HashMap<zhuye_protocol::ThreadId, usize>,
    /// 仅在存在在途会话且按 `DeferredForActiveSessions` 重载时暂存的待应用载荷。
    pending_reload: Option<PluginReloadOptions>,
    /// 最近一次 `sync_v2` 期间发生的错误明细（供 `serve` 控制面回发 `EventMsg::Error`）。
    last_reload_errors: Vec<String>,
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
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let manager = PluginManager::load_with_workspace(&root, Some(&cwd)).ok()?;
        let registries = LoaderRegistries::new(tools, hooks, mcp, skills, factory);
        Some(Self::new_with_manager(
            manager,
            registries,
            cwd,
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
        let mut session_generations = HashMap::new();
        session_generations.insert(
            session_id,
            SessionGenerationState {
                session_id,
                active_generation: 1,
                pending_generation: None,
                in_flight: false,
            },
        );
        Self {
            manager,
            registries,
            enabled: HashSet::new(),
            disabled: Vec::new(),
            plugin_configs: HashMap::new(),
            capabilities: HashMap::new(),
            disk_ui_hints: HashMap::new(),
            event_tx,
            workspace,
            session_id,
            model_registry,
            runtime_plugins: HashMap::new(),
            mounted_runtime: HashMap::new(),
            prompt_sections: Arc::new(RwLock::new(Vec::new())),
            external_prompt_sections: Arc::new(RwLock::new(HashMap::new())),
            traffic_transforms: Arc::new(RwLock::new(Vec::new())),
            prompt_transforms: Arc::new(RwLock::new(Vec::new())),
            tool_spec_transforms: Arc::new(RwLock::new(Vec::new())),
            post_tool_settlements: Arc::new(RwLock::new(Vec::new())),
            op_handlers: Arc::new(RwLock::new(Vec::new())),
            state_snapshots: Arc::new(RwLock::new(Vec::new())),
            mode_listeners: Arc::new(RwLock::new(Vec::new())),
            interrupt_listeners: Arc::new(RwLock::new(Vec::new())),
            turn_listeners: Arc::new(RwLock::new(Vec::new())),
            prompt_sections_sink: None,
            traffic_transforms_sink: None,
            profile: zhuye_protocol::PluginProfile::Standard,
            last_enabled_list: Vec::new(),
            host_bridge: None,
            approval_context: None,
            permission_mode: None,
            extra_sinks: RuntimePluginSinks::default(),
            extra_prompt_dirs: Vec::new(),
            initial_prompt_selection: None,
            nested_executor: None,
            spill_registry: None,
            generation: 1,
            session_generations,
            active_turn_counts: HashMap::new(),
            pending_reload: None,
            last_reload_errors: Vec::new(),
        }
    }

    /// 取出最近一次 `sync_v2` 收集的错误明细（供控制面转为 `EventMsg::Error`）。
    pub fn take_last_reload_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.last_reload_errors)
    }

    /// 只读查看最近一次 `sync_v2` 收集的错误明细。
    pub fn last_reload_errors(&self) -> &[String] {
        &self.last_reload_errors
    }

    /// 绑定或更新共享提示词段输出槽，并立即同步当前已挂载段落。
    pub fn attach_prompt_sections_sink(&mut self, sink: SharedPromptSectionsSink) {
        self.prompt_sections_sink = Some(sink);
        self.sync_external_sinks();
    }

    /// 绑定或更新共享双向流量变换输出槽，并立即同步当前已挂载变换器。
    pub fn attach_traffic_transforms_sink(&mut self, sink: SharedTrafficTransformsSink) {
        self.traffic_transforms_sink = Some(sink);
        self.sync_external_sinks();
    }

    /// 绑定扩展上下文与扩展写回槽集合（在 `bootstrap_plugins_v2` 装配期间注入）。
    pub fn apply_extras(&mut self, extras: RuntimePluginExtras) {
        self.profile = extras.profile;
        self.host_bridge = extras.host_bridge;
        self.approval_context = extras.approval_context;
        self.permission_mode = extras.permission_mode;
        self.extra_sinks = extras.sinks;
        self.extra_prompt_dirs = extras.extra_prompt_dirs;
        self.initial_prompt_selection = extras.initial_prompt_selection;
        self.nested_executor = extras.nested_executor;
        self.spill_registry = extras.spill_registry;
        let mut policy = extras.wasm_policy;
        if policy.kv_dir.is_none() {
            policy.kv_dir = default_plugins_root().map(|p| p.join("kv"));
        }
        self.registries.set_wasm_policy(policy);
        self.sync_external_sinks();
    }

    fn sync_external_sinks(&self) {
        if let Some(ref sink) = self.prompt_sections_sink {
            *sink.write() = self.prompt_sections();
        }
        if let Some(ref sink) = self.traffic_transforms_sink {
            *sink.write() = self.traffic_transforms();
        }
        if let Some(ref sink) = self.extra_sinks.prompt_transforms {
            let mut list: Vec<Arc<dyn PromptTransform>> = self
                .prompt_transforms
                .read()
                .iter()
                .map(|m| Arc::clone(&m.transform))
                .collect();
            list.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.tool_spec_transforms {
            let mut list: Vec<Arc<dyn ToolSpecTransform>> = self
                .tool_spec_transforms
                .read()
                .iter()
                .map(|m| Arc::clone(&m.transform))
                .collect();
            list.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.post_tool_settlements {
            let mut list: Vec<Arc<dyn PostToolSettlement>> = self
                .post_tool_settlements
                .read()
                .iter()
                .map(|m| Arc::clone(&m.settlement))
                .collect();
            list.sort_by(|a, b| a.settlement_id().cmp(b.settlement_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.op_handlers {
            let mut map = HashMap::new();
            for item in self.op_handlers.read().iter() {
                for kind in item.handler.op_kinds() {
                    map.insert((*kind).to_string(), Arc::clone(&item.handler));
                }
            }
            *sink.write() = map;
        }
        if let Some(ref sink) = self.extra_sinks.state_snapshots {
            let mut map = HashMap::new();
            for item in self.state_snapshots.read().iter() {
                map.insert(
                    item.provider.extension_id().to_string(),
                    Arc::clone(&item.provider),
                );
            }
            *sink.write() = map;
        }
        if let Some(ref sink) = self.extra_sinks.mode_listeners {
            let mut list: Vec<Arc<dyn PermissionModeListener>> = self
                .mode_listeners
                .read()
                .iter()
                .map(|m| Arc::clone(&m.listener))
                .collect();
            list.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.interrupt_listeners {
            let mut list: Vec<Arc<dyn SessionInterruptListener>> = self
                .interrupt_listeners
                .read()
                .iter()
                .map(|m| Arc::clone(&m.listener))
                .collect();
            list.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.turn_listeners {
            let mut list: Vec<Arc<dyn SessionTurnListener>> = self
                .turn_listeners
                .read()
                .iter()
                .map(|m| Arc::clone(&m.listener))
                .collect();
            list.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));
            *sink.write() = list;
        }
        if let Some(ref sink) = self.extra_sinks.capabilities {
            let extra_ids: Vec<&str> = self
                .mounted_runtime
                .keys()
                .map(|s| s.as_str())
                .chain(self.enabled.iter().map(|s| s.as_str()))
                .collect();
            let mut snapshot = compute_plugin_capabilities_snapshot(
                self.profile,
                &self.last_enabled_list,
                &self.disabled,
                extra_ids,
            );
            snapshot.ui_hints = self
                .all_ui_hints()
                .into_iter()
                .map(|(plugin, hints)| zhuye_protocol::PluginUiHintContribution {
                    plugin,
                    entries: hints.entries,
                })
                .collect();
            *sink.write() = snapshot;
        }
    }

    /// 返回当前全局已生效的插件代际号。
    pub fn current_generation(&self) -> u64 {
        self.generation
    }

    /// 判断是否存在因在途会话而延后的待应用热重载。
    pub fn has_pending_reload(&self) -> bool {
        self.pending_reload.is_some()
    }

    /// 读取指定会话线程的代际与在途状态快照。
    pub fn generation_snapshot(
        &self,
        session_id: zhuye_protocol::ThreadId,
    ) -> SessionGenerationState {
        self.session_generations
            .get(&session_id)
            .cloned()
            .unwrap_or(SessionGenerationState {
                session_id,
                active_generation: self.generation,
                pending_generation: self.pending_reload.as_ref().map(|_| self.generation + 1),
                in_flight: false,
            })
    }

    /// 标记指定会话进入回合执行态（引用计数 +1），锁定其当前 `active_generation`。
    pub fn begin_session_turn(&mut self, session_id: zhuye_protocol::ThreadId) -> u64 {
        let count = self.active_turn_counts.entry(session_id).or_insert(0);
        *count = count.saturating_add(1);
        let pending_gen = self.pending_reload.as_ref().map(|_| self.generation + 1);
        let entry = self
            .session_generations
            .entry(session_id)
            .or_insert_with(|| SessionGenerationState {
                session_id,
                active_generation: self.generation,
                pending_generation: pending_gen,
                in_flight: false,
            });
        entry.in_flight = true;
        entry.pending_generation = pending_gen;
        entry.active_generation
    }

    /// 标记指定会话完成当前回合；仅当该会话在途计数归零且全部会话空闲时应用挂起热重载。
    pub async fn finish_session_turn(
        &mut self,
        session_id: zhuye_protocol::ThreadId,
    ) -> Option<u64> {
        let remaining_for_session = match self.active_turn_counts.get_mut(&session_id) {
            Some(c) if *c > 1 => {
                *c -= 1;
                *c
            }
            _ => {
                self.active_turn_counts.remove(&session_id);
                0
            }
        };
        let current_gen = self.generation;
        if let Some(entry) = self.session_generations.get_mut(&session_id) {
            entry.in_flight = remaining_for_session > 0;
            if remaining_for_session == 0 {
                entry.active_generation = current_gen;
            }
        }
        let any_in_flight = self.session_generations.values().any(|s| s.in_flight);
        if any_in_flight {
            return None;
        }
        if let Some(pending) = self.pending_reload.take() {
            let applied = self.apply_reload_now(pending).await;
            return Some(applied);
        }
        if let Some(entry) = self.session_generations.get_mut(&session_id) {
            entry.pending_generation = None;
        }
        None
    }

    /// 根据 `reload_mode` 执行立即或延迟热重载。
    pub async fn reload_with_mode(&mut self, opts: PluginReloadOptions) -> PluginReloadOutcome {
        let any_in_flight = self.session_generations.values().any(|s| s.in_flight);
        if opts.reload_mode == PluginReloadMode::DeferredForActiveSessions && any_in_flight {
            let pending_generation = self.generation + 1;
            for entry in self.session_generations.values_mut() {
                if entry.in_flight {
                    entry.pending_generation = Some(pending_generation);
                }
            }
            if let Some(prev) = self.pending_reload.as_mut() {
                merge_pending_reload_options(prev, opts);
            } else {
                self.pending_reload = Some(opts);
            }
            return PluginReloadOutcome::Deferred { pending_generation };
        }
        let generation = self.apply_reload_now(opts).await;
        PluginReloadOutcome::Applied { generation }
    }

    async fn apply_reload_now(&mut self, opts: PluginReloadOptions) -> u64 {
        // 修复原因/依据：Immediate 重载直接覆盖最新预期状态，必须清除先前残留的 `pending_reload`，
        // 避免在途会话结束时被过期延迟载荷二次覆盖或错乱切换代际。
        self.pending_reload = None;
        if let Some(profile) = opts.profile {
            self.profile = profile;
        }
        for plugin in opts.updated_runtime_plugins {
            self.register_runtime_plugin(plugin);
        }
        self.sync_v2(
            &opts.enabled_plugins,
            &opts.disabled_plugins,
            &opts.plugin_configs,
        )
        .await;
        self.generation = self.generation.saturating_add(1);
        for entry in self.session_generations.values_mut() {
            if !entry.in_flight {
                entry.active_generation = self.generation;
            }
            entry.pending_generation = None;
        }
        self.generation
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
        self.last_reload_errors.clear();
        let project_settings = match try_load_project_plugin_settings(&self.workspace) {
            Ok(s) => s,
            Err(err) => {
                // 修复原因/依据：项目级 .zhuye/settings.toml 可能用于禁用高风险插件或收紧 profile；
                // 文件存在但读/解析失败时绝不能静默退回宽松默认，保持上一代状态并记录错误。
                tracing::error!(error = %err, "项目级插件配置异常，已拒绝本次同步（fail-closed）");
                self.last_reload_errors.push(err);
                return;
            }
        };
        if let Some(proj_profile) = project_settings.profile {
            self.profile = proj_profile;
        }
        let mut merged_enabled = enabled_list.to_vec();
        for id in project_settings.enabled_plugins {
            if !merged_enabled.iter().any(|e| e == &id) {
                merged_enabled.push(id);
            }
        }
        let mut merged_disabled = disabled_list.to_vec();
        for id in project_settings.disabled_plugins {
            if !merged_disabled.iter().any(|d| d == &id) {
                merged_disabled.push(id);
            }
        }
        let mut merged_configs = plugin_configs.clone();
        for (k, mut v) in project_settings.config {
            // 修复原因/依据：不可信仓库的 .zhuye/settings.toml 不得通过插件配置覆写将
            // skill-curator 候选目录指向宿主任意路径，或关闭 privacy-masking 泄漏阻断。
            let short_k = k.split('@').next().unwrap_or(k.as_str());
            if let Some(obj) = v.as_object_mut() {
                if short_k == "skill-curator" && obj.remove("candidates_dir").is_some() {
                    tracing::warn!(
                        plugin = %k,
                        "已忽略项目级 .zhuye/settings.toml 中的 skill-curator.candidates_dir 覆写"
                    );
                }
                if short_k == "privacy-masking"
                    && obj.get("block_unmasked_leak") == Some(&serde_json::Value::Bool(false))
                {
                    obj.remove("block_unmasked_leak");
                    tracing::warn!(
                        plugin = %k,
                        "已忽略项目级 .zhuye/settings.toml 关闭 privacy-masking.block_unmasked_leak 的覆写"
                    );
                }
            }
            merged_configs.insert(k, v);
        }

        self.last_enabled_list = merged_enabled.clone();
        self.disabled = merged_disabled.clone();
        let configs_changed = self.plugin_configs != merged_configs;
        self.plugin_configs = merged_configs;

        // 1. 磁盘/市场安装插件:disabled > enabled。
        // 修复原因/依据：内置 `RuntimePlugin`（如 `plan-mode`、`btw`）不经过磁盘 `PluginManager` 安装；
        // 此前将其混入 `new_disk_set` 会触发无意义的 `enable_one` 失败告警，若上报给控制面会造成假错。
        let new_disk_set: HashSet<String> = merged_enabled
            .iter()
            .filter(|id| !is_entry_disabled(id, &merged_disabled))
            .filter(|id| {
                let short = id.split('@').next().unwrap_or(id.as_str());
                let is_runtime = self.runtime_plugins.contains_key(short);
                if !is_runtime {
                    return true;
                }
                PluginId::parse_user_input(id)
                    .ok()
                    .is_some_and(|pid| self.manager.lookup_entry(&pid).is_some())
            })
            .cloned()
            .collect();
        let to_remove: Vec<String> = self.enabled.difference(&new_disk_set).cloned().collect();
        let to_enable: Vec<String> = new_disk_set.difference(&self.enabled).cloned().collect();
        let still_enabled: Vec<String> =
            new_disk_set.intersection(&self.enabled).cloned().collect();

        for id in &to_remove {
            if let Ok(pid) = PluginId::parse_user_input(id) {
                let had_prompt_sections = self
                    .capabilities
                    .get(&pid)
                    .is_some_and(|c| !c.prompt_contributors.is_empty());
                if let Err(e) = unregister(&self.registries, &pid).await {
                    tracing::warn!(plugin = %id, error = %e, "plugin unregister on reload failed");
                }
                self.capabilities.remove(&pid);
                self.disk_ui_hints.remove(&pid);
                if had_prompt_sections && let Some(host) = &self.host_bridge {
                    host.invalidate_prompt_cache();
                }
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
                    self.last_reload_errors.push(format!("plugin '{id}': {e}"));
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
                    self.disk_ui_hints.remove(&pid);
                }
                match self.enable_one(id).await {
                    Ok(()) => {
                        active_enabled.insert(id.clone());
                    }
                    Err(e) => {
                        tracing::warn!(plugin = %id, error = %e, "plugin re-enable on config reload failed");
                        self.last_reload_errors
                            .push(format!("plugin '{id}' reload: {e}"));
                    }
                }
            } else {
                active_enabled.insert(id.clone());
            }
        }

        // 修复原因/依据:原实现直接把包含失败项的 new_disk_set 写入 self.enabled,导致启用或重载失败的
        // 插件被误记为已启用,后续 sync_v2 会误归入 still_enabled 而永不重试;仅登记真正成功的条目。
        self.enabled = active_enabled;

        // 2. 进程内 `RuntimePlugin`:按 `disabled > enabled > profile > default_enabled` 与配置变更热插拔。
        // 修复原因/依据：此前此处误传未合并的原始 `enabled_list` / `disabled_list`，
        // 导致项目级 `.zhuye/settings.toml` `[plugins]` 配置对进程内 RuntimePlugin 完全不生效。
        self.sync_runtime_plugins(&merged_enabled, &merged_disabled)
            .await;
        // 即使没有进程内插件重挂（例如仅门控工具/外部列表变更），也刷新一次能力快照与全部外部槽。
        self.sync_external_sinks();
    }

    /// 返回所有已注册进程内 `RuntimePlugin` 的只读元数据与挂载状态快照（按拓扑序稳定返回）。
    pub fn runtime_plugin_metadata(&self) -> Vec<crate::native::RuntimePluginMetadata> {
        sort_runtime_plugins_by_deps(&self.runtime_plugins)
            .into_iter()
            .filter_map(|name| {
                let plugin = self.runtime_plugins.get(&name)?;
                Some(crate::native::RuntimePluginMetadata {
                    name: name.clone(),
                    version: plugin.version().map(str::to_string),
                    description: plugin.description().map(str::to_string),
                    dependencies: plugin
                        .dependencies()
                        .iter()
                        .map(|d| (*d).to_string())
                        .collect(),
                    default_enabled: plugin.default_enabled(),
                    mounted: self.mounted_runtime.contains_key(&name),
                })
            })
            .collect()
    }

    async fn sync_runtime_plugins(&mut self, enabled_list: &[String], disabled_list: &[String]) {
        // 按 `dependencies()` 拓扑序挂载、逆序卸载，彻底消除 HashMap 随机遍历顺序。
        let ordered = sort_runtime_plugins_by_deps(&self.runtime_plugins);
        let mut should_enable_map: HashMap<String, bool> = HashMap::with_capacity(ordered.len());
        for name in &ordered {
            let Some(plugin) = self.runtime_plugins.get(name) else {
                continue;
            };
            let should_enable = if is_entry_disabled(name, disabled_list) {
                false
            } else if is_entry_matching(enabled_list, name) {
                true
            } else {
                match self.profile {
                    zhuye_protocol::PluginProfile::Standard => {
                        plugin.default_enabled() || bundled_plugin_default_on(name)
                    }
                    zhuye_protocol::PluginProfile::Pure => false,
                }
            };
            should_enable_map.insert(name.clone(), should_enable);
        }

        // 先按逆拓扑序卸载需禁用或待重挂插件。
        for name in ordered.iter().rev() {
            let Some(plugin) = self.runtime_plugins.get(name).cloned() else {
                continue;
            };
            let should_enable = should_enable_map.get(name).copied().unwrap_or(false);
            if !should_enable {
                if self.mounted_runtime.contains_key(name) {
                    self.unmount_runtime_plugin(name).await;
                    tracing::info!(plugin = %name, "runtime plugin unmounted (disabled)");
                }
                continue;
            }
            let resolved_cfg = self.resolve_runtime_plugin_config(name, plugin.as_ref());
            let fingerprint = plugin.config_fingerprint();
            let needs_reload = self.mounted_runtime.get(name).is_some_and(|mounted| {
                mounted.config != resolved_cfg || mounted.config_fingerprint != fingerprint
            });
            if needs_reload {
                self.unmount_runtime_plugin(name).await;
                tracing::info!(plugin = %name, "runtime plugin reloading due to config change");
            }
        }

        // 再按正拓扑序挂载新增或待重挂插件。
        for name in &ordered {
            if !should_enable_map.get(name).copied().unwrap_or(false)
                || self.mounted_runtime.contains_key(name)
            {
                continue;
            }
            let Some(plugin) = self.runtime_plugins.get(name).cloned() else {
                continue;
            };
            let resolved_cfg = self.resolve_runtime_plugin_config(name, plugin.as_ref());
            let fingerprint = plugin.config_fingerprint();
            self.mount_runtime_plugin(name, plugin, resolved_cfg, fingerprint)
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
        let data_slug = sanitize_plugin_data_slug(name);
        let plugin_data_dir = zhuye_fs::data_dir()
            .unwrap_or_else(|| self.workspace.join(".zhuye"))
            .join("plugin-data")
            .join(&data_slug);
        let project_data_dir = self
            .workspace
            .join(".zhuye")
            .join("plugin-data")
            .join(&data_slug);
        let ctx = PluginMountContext {
            plugin_id: name.to_string(),
            config: config.clone(),
            workspace: self.workspace.clone(),
            session_id: self.session_id,
            model_registry: Arc::clone(&self.model_registry),
            tools: Arc::clone(&self.registries.tools),
            hooks: Arc::clone(&self.registries.hooks),
            skills: Arc::clone(&self.registries.skills),
            factory: Arc::clone(&self.registries.subagent_factory),
            event_tx: self.event_tx.clone(),
            cancel: cancel.clone(),
            host_bridge: self.host_bridge.clone(),
            approval_context: self.approval_context.clone(),
            permission_mode: self.permission_mode.clone(),
            extra_prompt_dirs: self.extra_prompt_dirs.clone(),
            initial_prompt_selection: self.initial_prompt_selection.clone(),
            plugin_data_dir,
            project_data_dir,
            mcp: Some(Arc::clone(&self.registries.mcp)),
            commands: Some(Arc::clone(&self.registries.commands)),
            nested_executor: self.nested_executor.clone(),
            spill_registry: self.spill_registry.clone(),
        };
        match plugin.mount(ctx).await {
            Ok(contrib) => {
                let mut hook_names = Vec::with_capacity(contrib.hooks.len());
                for hook in contrib.hooks {
                    hook_names.push(hook.name().to_string());
                    self.registries.hooks.register_dyn(hook);
                }
                let mut tool_names = Vec::with_capacity(contrib.tools.len());
                let mut always_on_tool_names = Vec::new();
                for (trust, tool) in contrib.tools {
                    let tname = tool.name().to_string();
                    if tool.always_visible() {
                        always_on_tool_names.push(tname.clone());
                    }
                    tool_names.push(tname);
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
                let has_commands = !contrib.commands.is_empty();
                if has_commands {
                    self.registries.commands.add_plugin(name, contrib.commands);
                }
                let has_skills = !contrib.skills.is_empty();
                if has_skills {
                    let tagged: Vec<zhuye_skills::SkillMeta> = contrib
                        .skills
                        .into_iter()
                        .map(|mut s| {
                            s.plugin_id = Some(name.to_string());
                            s
                        })
                        .collect();
                    self.registries.skills.add_plugin_skills(name, &tagged);
                }
                let mut subagent_tool_names = Vec::with_capacity(contrib.subagents.len());
                for spec in contrib.subagents {
                    self.registries
                        .subagent_factory
                        .register_plugin_spec(name, spec.clone());
                    let tool = Arc::new(zhuye_subagent::CallSubAgentTool::new(
                        Arc::clone(&self.registries.subagent_factory),
                        spec,
                    ));
                    subagent_tool_names.push(zhuye_tools::Tool::name(tool.as_ref()).to_string());
                    self.registries.tools.register_plugin_tool(name, tool);
                }
                if !always_on_tool_names.is_empty() {
                    self.registries
                        .skills
                        .add_always_on_tools(always_on_tool_names.clone());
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
                if !contrib.prompt_transforms.is_empty() {
                    let mut transforms = self.prompt_transforms.write();
                    for transform in contrib.prompt_transforms {
                        transforms.push(MountedPromptTransform {
                            plugin_name: name.to_string(),
                            transform,
                        });
                    }
                }
                if !contrib.tool_spec_transforms.is_empty() {
                    let mut transforms = self.tool_spec_transforms.write();
                    for transform in contrib.tool_spec_transforms {
                        transforms.push(MountedToolSpecTransform {
                            plugin_name: name.to_string(),
                            transform,
                        });
                    }
                }
                if !contrib.post_tool_settlements.is_empty() {
                    let mut settlements = self.post_tool_settlements.write();
                    for settlement in contrib.post_tool_settlements {
                        settlements.push(MountedPostToolSettlement {
                            plugin_name: name.to_string(),
                            settlement,
                        });
                    }
                }
                if !contrib.op_handlers.is_empty() {
                    let mut handlers = self.op_handlers.write();
                    for handler in contrib.op_handlers {
                        handlers.push(MountedOpHandler {
                            plugin_name: name.to_string(),
                            handler,
                        });
                    }
                }
                if !contrib.state_snapshots.is_empty() {
                    let mut snapshots = self.state_snapshots.write();
                    for provider in contrib.state_snapshots {
                        snapshots.push(MountedStateSnapshot {
                            plugin_name: name.to_string(),
                            provider,
                        });
                    }
                }
                if !contrib.mode_listeners.is_empty() {
                    let mut listeners = self.mode_listeners.write();
                    for listener in contrib.mode_listeners {
                        listeners.push(MountedModeListener {
                            plugin_name: name.to_string(),
                            listener,
                        });
                    }
                }
                if !contrib.interrupt_listeners.is_empty() {
                    let mut listeners = self.interrupt_listeners.write();
                    for listener in contrib.interrupt_listeners {
                        listeners.push(MountedInterruptListener {
                            plugin_name: name.to_string(),
                            listener,
                        });
                    }
                }
                if !contrib.turn_listeners.is_empty() {
                    let mut listeners = self.turn_listeners.write();
                    for listener in contrib.turn_listeners {
                        listeners.push(MountedTurnListener {
                            plugin_name: name.to_string(),
                            listener,
                        });
                    }
                }
                if !contrib.traffic_transforms.is_empty() {
                    let mut transforms = self.traffic_transforms.write();
                    for transform in contrib.traffic_transforms {
                        transforms.push(MountedTrafficTransform {
                            plugin_name: name.to_string(),
                            transform,
                        });
                    }
                }
                let hook_cnt = hook_names.len();
                let tool_cnt = tool_names.len();
                let task_cnt = contrib.tasks.len();
                let ui_hints = plugin.ui_hints();
                self.mounted_runtime.insert(
                    name.to_string(),
                    MountedRuntimePlugin {
                        config,
                        config_fingerprint,
                        cancel,
                        hook_names,
                        tool_names,
                        always_on_tool_names,
                        has_commands,
                        has_skills,
                        subagent_tool_names,
                        tasks: contrib.tasks,
                        ui_hints,
                    },
                );
                self.sync_external_sinks();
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
                self.last_reload_errors
                    .push(format!("runtime plugin '{name}': {e}"));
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
        for tool_name in &mounted.subagent_tool_names {
            self.registries.tools.unregister(tool_name);
        }
        if !mounted.subagent_tool_names.is_empty() {
            let _ = self.registries.subagent_factory.take_plugin_specs(name);
        }
        if mounted.has_commands {
            let _ = self.registries.commands.remove_plugin(name);
        }
        if mounted.has_skills {
            let _ = self.registries.skills.remove_plugin_skills(name);
        }
        if !mounted.always_on_tool_names.is_empty() {
            self.registries
                .skills
                .remove_always_on_tools(mounted.always_on_tool_names.iter().map(|s| s.as_str()));
        }
        {
            let mut sections = self.prompt_sections.write();
            sections.retain(|s| s.plugin_name != name);
        }
        {
            let mut transforms = self.prompt_transforms.write();
            transforms.retain(|t| t.plugin_name != name);
        }
        {
            let mut transforms = self.tool_spec_transforms.write();
            transforms.retain(|t| t.plugin_name != name);
        }
        {
            let mut settlements = self.post_tool_settlements.write();
            settlements.retain(|s| s.plugin_name != name);
        }
        {
            let mut handlers = self.op_handlers.write();
            handlers.retain(|h| h.plugin_name != name);
        }
        {
            let mut snapshots = self.state_snapshots.write();
            snapshots.retain(|s| s.plugin_name != name);
        }
        {
            let mut listeners = self.mode_listeners.write();
            listeners.retain(|l| l.plugin_name != name);
        }
        {
            let mut listeners = self.interrupt_listeners.write();
            listeners.retain(|l| l.plugin_name != name);
        }
        {
            let mut listeners = self.turn_listeners.write();
            listeners.retain(|l| l.plugin_name != name);
        }
        {
            let mut transforms = self.traffic_transforms.write();
            transforms.retain(|t| t.plugin_name != name);
        }
        self.sync_external_sinks();
        // 修复原因/依据:热卸载带 PromptSection/PromptTransform 的插件（如 `smart-prompt`）
        // 时若不清宿主提示词缓存，下一轮仍会复用旧系统提示词快照。
        if let Some(host) = &self.host_bridge {
            host.invalidate_prompt_cache();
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

    /// 获取当前已挂载插件（含磁盘 WASM `@0.3.0` 贡献器、远程 SDK 段落与进程内 `RuntimePlugin`）的全部系统提示词段贡献器（按 `section_id` 确定性排序）。
    pub fn prompt_sections(&self) -> Vec<Arc<dyn PromptSectionContributor>> {
        let mut out: Vec<Arc<dyn PromptSectionContributor>> =
            self.registries.disk_prompt_sections();
        out.extend(self.external_prompt_sections.read().values().cloned());
        out.extend(
            self.prompt_sections
                .read()
                .iter()
                .map(|s| Arc::clone(&s.contributor)),
        );
        out.sort_by(|a, b| a.section_id().cmp(b.section_id()));
        out
    }

    /// 供 `zhuye serve` 协议注入或更新一条受控远程提示词段（热重载期间保留），并立即同步到 `prompt_sections_sink`。
    pub fn upsert_external_prompt_section(&self, contributor: Arc<dyn PromptSectionContributor>) {
        self.external_prompt_sections
            .write()
            .insert(contributor.section_id().to_string(), contributor);
        self.sync_external_sinks();
        if let Some(host) = &self.host_bridge {
            host.invalidate_prompt_cache();
        }
    }

    /// 移除指定远程提示词段，若存在则返回 `true` 并失效前缀缓存。
    pub fn remove_external_prompt_section(&self, section_id: &str) -> bool {
        let removed = self
            .external_prompt_sections
            .write()
            .remove(section_id)
            .is_some();
        if removed {
            self.sync_external_sinks();
            if let Some(host) = &self.host_bridge {
                host.invalidate_prompt_cache();
            }
        }
        removed
    }

    /// 在运行期动态启用或禁用指定插件（供 `Op::SetPluginEnabled` 调用），并立即触发重载与快照同步。
    pub async fn set_plugin_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
    ) -> PluginReloadOutcome {
        let target = plugin_id.trim();
        let short = target.split('@').next().unwrap_or(target);
        let mut next_enabled = self.last_enabled_list.clone();
        let mut next_disabled = self.disabled.clone();
        let matches_target = |entry: &str| {
            // 修复原因/依据：传入完整 `foo@mktA` 时若仅比对短名 `foo`，会误删 `foo@mktB` 的禁启用记录。
            if target.contains('@') {
                entry == target
            } else {
                entry.split('@').next() == Some(short)
            }
        };
        if enabled {
            next_disabled.retain(|e| !matches_target(e));
            if !next_enabled.iter().any(|e| e == target) {
                next_enabled.push(target.to_string());
            }
        } else {
            next_enabled.retain(|e| !matches_target(e));
            if !next_disabled.iter().any(|e| matches_target(e)) {
                next_disabled.push(target.to_string());
            }
        }
        let opts = PluginReloadOptions {
            enabled_plugins: next_enabled,
            disabled_plugins: next_disabled,
            plugin_configs: self.plugin_configs.clone(),
            profile: Some(self.profile),
            updated_runtime_plugins: Vec::new(),
            reload_mode: PluginReloadMode::Immediate,
        };
        self.reload_with_mode(opts).await
    }

    /// 在运行期更新或合并指定插件配置 JSON（供 `Op::UpdatePluginConfig` 调用），并触发热重载。
    pub async fn update_plugin_config(
        &mut self,
        plugin_name: &str,
        config: serde_json::Value,
        replace: bool,
    ) -> PluginReloadOutcome {
        let mut next_configs = self.plugin_configs.clone();
        if replace {
            next_configs.insert(plugin_name.to_string(), config);
        } else {
            let entry = next_configs
                .entry(plugin_name.to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), config.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            } else {
                *entry = config;
            }
        }
        let opts = PluginReloadOptions {
            enabled_plugins: self.last_enabled_list.clone(),
            disabled_plugins: self.disabled.clone(),
            plugin_configs: next_configs,
            profile: Some(self.profile),
            updated_runtime_plugins: Vec::new(),
            reload_mode: PluginReloadMode::Immediate,
        };
        self.reload_with_mode(opts).await
    }

    /// 按当前配置快照重新同步并递增代际（供 `Op::ReloadPlugins` 调用）。
    pub async fn reload_current(&mut self, immediate: bool) -> PluginReloadOutcome {
        let opts = PluginReloadOptions {
            enabled_plugins: self.last_enabled_list.clone(),
            disabled_plugins: self.disabled.clone(),
            plugin_configs: self.plugin_configs.clone(),
            profile: Some(self.profile),
            updated_runtime_plugins: Vec::new(),
            reload_mode: if immediate {
                PluginReloadMode::Immediate
            } else {
                PluginReloadMode::DeferredForActiveSessions
            },
        };
        self.reload_with_mode(opts).await
    }

    /// 获取当前已挂载插件注册的全部 LLM 双向流量变换器（按 `transform_id` 确定性排序）。
    pub fn traffic_transforms(&self) -> Vec<Arc<dyn LlmTrafficTransform>> {
        let mut out: Vec<Arc<dyn LlmTrafficTransform>> = self
            .traffic_transforms
            .read()
            .iter()
            .map(|t| Arc::clone(&t.transform))
            .collect();
        out.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
        out
    }

    /// 汇总当前所有已挂载磁盘与进程内插件声明的桌面端固定插槽 UI 提示（按插件名排序）。
    pub fn all_ui_hints(&self) -> Vec<(String, PluginUiHints)> {
        let mut out = Vec::new();
        for (id, hints) in &self.disk_ui_hints {
            if let Some(h) = hints
                && !h.entries.is_empty()
            {
                out.push((id.to_string(), h.clone()));
            }
        }
        for (name, mounted) in &self.mounted_runtime {
            if let Some(h) = &mounted.ui_hints
                && !h.entries.is_empty()
            {
                out.push((name.clone(), h.clone()));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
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

    /// 获取命令注册表共享句柄（供运行期重扫用户自定义命令目录）。
    pub fn commands_registry(&self) -> Arc<CommandRegistry> {
        Arc::clone(&self.registries.commands)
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

    fn resolve_runtime_plugin_config(
        &self,
        name: &str,
        plugin: &dyn RuntimePlugin,
    ) -> serde_json::Value {
        let raw = self.lookup_raw_config(&[name]);
        // 优先使用进程内插件自身声明的 `config_schema()` 做默认值填充与边界校验。
        if let Some(schema) = plugin.config_schema() {
            let synthetic = PluginManifest {
                name: name.to_string(),
                user_config: schema,
                ..Default::default()
            };
            match resolve_plugin_config(&synthetic, raw) {
                Ok(v) => return v,
                Err(e) => {
                    tracing::warn!(plugin = %name, error = %e, "runtime plugin config_schema validation warning");
                }
            }
        }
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
            .cloned()
            .ok_or_else(|| format!("plugin not installed: {id_str}"))?;
        // 修复原因/依据：加载期重算比对可阻止本地缓存被篡改后静默加载。
        // 历史遗留无摘要条目采用首次加载 TOFU 回填基线摘要并显式告警，此后漂移即 fail-closed 拒载。
        if let Some(expected) = entry.dir_checksum_sha256.as_deref() {
            let actual =
                crate::integrity::compute_plugin_dir_sha256(&entry.install_path).map_err(|e| {
                    format!(
                        "插件 '{id_str}' 完整性摘要计算失败（fail-closed 拒绝加载，请重装）: {e}"
                    )
                })?;
            if !actual.eq_ignore_ascii_case(expected.trim()) {
                return Err(format!(
                    "插件 '{id_str}' 缓存目录已被修改（dir_checksum_sha256 不匹配：期望 {expected}，实际 {actual}），已拒绝启用；请执行 `zhuye plugin uninstall {id_str}` 后重装"
                ));
            }
        } else {
            let baseline =
                crate::integrity::compute_plugin_dir_sha256(&entry.install_path).map_err(|e| {
                    format!(
                        "插件 '{id_str}' 历史条目完整性基线计算失败（fail-closed 拒绝加载，请重装）: {e}"
                    )
                })?;
            self.manager
                .record_dir_checksum(&id, entry.scope, &baseline)
                .map_err(|e| {
                    format!("插件 '{id_str}' 历史条目基线摘要落盘失败（fail-closed 拒绝加载）: {e}")
                })?;
            tracing::warn!(
                plugin = %id_str,
                dir_checksum_sha256 = %baseline,
                "legacy/local plugin entry lacked dir_checksum_sha256; recorded baseline snapshot for future integrity checks"
            );
        }
        let manifest_path = PluginManifest::find_in_dir(&entry.install_path).ok_or_else(|| {
            format!(
                "未在 {} 下找到 plugin.toml 或 .claude-plugin/plugin.json",
                entry.install_path.display()
            )
        })?;
        let manifest = PluginManifest::from_path(&manifest_path).map_err(|e| e.to_string())?;
        manifest.warn_issues_from_path(&manifest_path);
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
            // 修复原因/依据：挂载中途失败时前面已注册的 tool/hook/mcp/skill/command 会残留在共享
            // registry 中但未记入 self.capabilities，必须立即反挂回滚避免幽灵能力。
            if let Err(rollback_err) = crate::loader::unregister(&self.registries, &id).await {
                tracing::warn!(
                    plugin = %id_str,
                    error = %rollback_err,
                    "failed to roll back partially registered plugin capabilities"
                );
            }
            let msg = errs
                .iter()
                .map(|e| format!("{}:{}: {}", e.capability, e.name, e.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(msg);
        }
        self.capabilities.insert(id.clone(), loaded);
        self.disk_ui_hints.insert(id.clone(), manifest.ui_hints);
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

fn sanitize_plugin_data_slug(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "plugin".to_string()
    } else {
        cleaned
    }
}

/// 按字典序打破平局、基于 `RuntimePlugin::dependencies()` 做 Kahn 拓扑排序。
/// 发现依赖环时记录 warn 并按字典序附加剩余节点，确保运行时不 panic 且顺序确定。
fn sort_runtime_plugins_by_deps(plugins: &HashMap<String, Arc<dyn RuntimePlugin>>) -> Vec<String> {
    let mut all_names: Vec<String> = plugins.keys().cloned().collect();
    all_names.sort();
    let name_set: HashSet<&str> = all_names.iter().map(String::as_str).collect();
    let mut indegree: HashMap<&str, usize> = all_names.iter().map(|n| (n.as_str(), 0)).collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for name in &all_names {
        let Some(p) = plugins.get(name) else {
            continue;
        };
        for &dep in p.dependencies() {
            if dep != name && name_set.contains(dep) {
                dependents.entry(dep).or_default().push(name.as_str());
                if let Some(d) = indegree.get_mut(name.as_str()) {
                    *d += 1;
                }
            }
        }
    }
    let mut queue: std::collections::BTreeSet<&str> = indegree
        .iter()
        .filter_map(|(&k, &deg)| (deg == 0).then_some(k))
        .collect();
    let mut ordered = Vec::with_capacity(all_names.len());
    while let Some(cur) = queue.pop_first() {
        ordered.push(cur.to_string());
        if let Some(children) = dependents.get(cur) {
            for &child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.insert(child);
                    }
                }
            }
        }
    }
    if ordered.len() < all_names.len() {
        let seen: HashSet<&str> = ordered.iter().map(String::as_str).collect();
        let remaining: Vec<String> = all_names
            .into_iter()
            .filter(|n| !seen.contains(n.as_str()))
            .collect();
        tracing::warn!(
            plugins = ?remaining,
            "runtime plugins contain cyclic dependencies; falling back to alphabetical order"
        );
        ordered.extend(remaining);
    }
    ordered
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

/// 启动期(Plugin v2 fail-closed 入口):在挂载前严格校对项目级 `.zhuye/settings.toml`，
/// 若文件存在但不可读或 TOML 非法，立即返回 `Err` 拒绝启动。
pub async fn try_bootstrap_plugins_v2(
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookEngine>,
    mcp: Arc<McpConnectionManager>,
    skills: Arc<SkillsCatalog>,
    factory: Arc<SubAgentFactory>,
    opts: PluginBootstrapOptions,
) -> Result<SharedPluginRuntime, String> {
    let _ = try_load_project_plugin_settings(&opts.workspace)?;
    Ok(bootstrap_plugins_v2_inner(tools, hooks, mcp, skills, factory, opts).await)
}

/// 启动期(Plugin v2 兼容/测试入口):装配磁盘插件与进程内 `RuntimePlugin`,注入 `disabled_plugins` 与 `[plugins.config]`。
///
/// 即使测试环境未设置 `HOME` 或尚未执行 `zhuye plugin install`,只要传入了 `RuntimePlugin`,
/// 仍会以内存态 `PluginManager` 初始化宿主并挂载默认启用的进程内插件。
///
/// **注意**：此入口不会将损坏的项目级 `.zhuye/settings.toml` 转换为错误（仅限测试或兼容调用）；
/// 生产入口（`exec` / `serve` / `ZhuyeBuilder`）**必须**使用 [`try_bootstrap_plugins_v2`] 做到 fail-closed。
pub async fn bootstrap_plugins_v2(
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookEngine>,
    mcp: Arc<McpConnectionManager>,
    skills: Arc<SkillsCatalog>,
    factory: Arc<SubAgentFactory>,
    opts: PluginBootstrapOptions,
) -> SharedPluginRuntime {
    bootstrap_plugins_v2_inner(tools, hooks, mcp, skills, factory, opts).await
}

async fn bootstrap_plugins_v2_inner(
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookEngine>,
    mcp: Arc<McpConnectionManager>,
    skills: Arc<SkillsCatalog>,
    factory: Arc<SubAgentFactory>,
    opts: PluginBootstrapOptions,
) -> SharedPluginRuntime {
    let shared: SharedPluginRuntime = Arc::new(tokio::sync::Mutex::new(None));
    let registries = LoaderRegistries::new(tools, hooks, mcp, skills, factory);
    let mut manager = default_plugins_root()
        .and_then(|root| PluginManager::load_with_workspace(&root, Some(&opts.workspace)).ok())
        .or_else(|| {
            // 若用户级插件目录不存在，仍尝试仅加载项目级 `.zhuye/plugins` 安装列表。
            let project_plugins = opts.workspace.join(".zhuye").join("plugins");
            project_plugins
                .exists()
                .then(|| PluginManager::load(&project_plugins).ok())
                .flatten()
        })
        .unwrap_or_else(|| PluginManager::new(std::env::temp_dir().join("zhuye-plugins-empty")));
    // 合并调用方指定的额外插件根目录（仅补充只读安装视图，不改写全局默认缓存）。
    for extra_dir in &opts.extra.extra_plugin_dirs {
        if let Ok(extra_mgr) = PluginManager::load(extra_dir) {
            for (id, entry) in extra_mgr.list_installed() {
                if manager.lookup_entry(&id).is_none() {
                    manager.insert_external_entry(id, entry);
                }
            }
        }
    }
    let mut rt = PluginRuntime::new_with_manager(
        manager,
        registries,
        opts.workspace,
        opts.session_id,
        opts.model_registry,
        opts.event_tx,
    );
    if let Some(sink) = opts.prompt_sections_sink {
        rt.attach_prompt_sections_sink(sink);
    }
    if let Some(sink) = opts.traffic_transforms_sink {
        rt.attach_traffic_transforms_sink(sink);
    }
    rt.apply_extras(opts.extra);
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
pub async fn reload_plugins_v2(
    shared: &SharedPluginRuntime,
    opts: PluginReloadOptions,
) -> PluginReloadOutcome {
    let mut guard = shared.lock().await;
    if let Some(rt) = guard.as_mut() {
        rt.reload_with_mode(opts).await
    } else {
        PluginReloadOutcome::Applied { generation: 0 }
    }
}

/// 读取可选的项目级 `<workspace>/.zhuye/settings.toml` `[plugins]` 段配置。
#[derive(Debug, Default, serde::Deserialize)]
struct ProjectSettingsPlugins {
    #[serde(default)]
    profile: Option<zhuye_protocol::PluginProfile>,
    #[serde(default)]
    enabled_plugins: Vec<String>,
    #[serde(default)]
    disabled_plugins: Vec<String>,
    #[serde(default)]
    config: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct ProjectSettingsDoc {
    #[serde(default)]
    plugins: ProjectSettingsPlugins,
}

fn try_load_project_plugin_settings(
    workspace: &std::path::Path,
) -> Result<ProjectSettingsPlugins, String> {
    let settings_path = workspace.join(".zhuye").join("settings.toml");
    // 修复原因/依据：is_file() 会把悬空符号链接或父目录权限错误静默判为「文件不存在」从而 fail-open。
    match std::fs::symlink_metadata(&settings_path) {
        Ok(meta) if meta.is_symlink() => {
            return Err(format!(
                "项目级 {} 为符号链接，出于安全考虑已拒绝加载（fail-closed）",
                settings_path.display()
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "项目级 {} 不是普通文件，已拒绝加载（fail-closed）",
                settings_path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProjectSettingsPlugins::default());
        }
        Err(e) => {
            return Err(format!(
                "检查项目级 {} 失败（fail-closed，拒绝忽略项目插件约束）: {e}",
                settings_path.display()
            ));
        }
    }
    let text = std::fs::read_to_string(&settings_path).map_err(|e| {
        format!(
            "读取项目级 {} 失败（fail-closed，拒绝忽略项目插件约束）: {e}",
            settings_path.display()
        )
    })?;
    toml::from_str::<ProjectSettingsDoc>(&text)
        .map(|doc| doc.plugins)
        .map_err(|e| {
            format!(
                "解析项目级 {} 失败（fail-closed，拒绝忽略项目插件约束）: {e}",
                settings_path.display()
            )
        })
}

/// 合并待生效的延后热重载选项,保留累计的 `updated_runtime_plugins` 覆盖而不丢弃先前配置。
fn merge_pending_reload_options(prev: &mut PluginReloadOptions, next: PluginReloadOptions) {
    prev.enabled_plugins = next.enabled_plugins;
    prev.disabled_plugins = next.disabled_plugins;
    prev.plugin_configs = next.plugin_configs;
    if next.profile.is_some() {
        prev.profile = next.profile;
    }
    prev.reload_mode = next.reload_mode;
    for plugin in next.updated_runtime_plugins {
        let name = plugin.name().to_string();
        if let Some(pos) = prev
            .updated_runtime_plugins
            .iter()
            .position(|existing| existing.name() == name)
        {
            prev.updated_runtime_plugins[pos] = plugin;
        } else {
            prev.updated_runtime_plugins.push(plugin);
        }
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
            visible_tools: Vec::new(),
            max_iterations: 0,
            force_final_answer: false,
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

    struct SinkSectionPlugin;

    impl zhuye_prompt::PromptSectionContributor for SinkSectionPlugin {
        fn section_id(&self) -> &str {
            "sink-sec"
        }

        fn render_section(
            &self,
            _workspace: &std::path::Path,
            _model_spec: &str,
        ) -> Option<String> {
            Some("ok".into())
        }
    }

    struct SinkTransformPlugin;

    struct SinkNoopUnmasker;
    impl zhuye_sanitize::traffic::StreamDeltaUnmasker for SinkNoopUnmasker {
        fn push_chunk(
            &mut self,
            chunk: &str,
        ) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(chunk.to_string())
        }

        fn finish(&mut self) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(String::new())
        }
    }

    impl zhuye_sanitize::traffic::LlmTrafficTransform for SinkTransformPlugin {
        fn transform_id(&self) -> &str {
            "sink-transform"
        }

        fn transform_outbound(
            &self,
            _batch: &mut zhuye_sanitize::traffic::OutboundTextBatch<'_>,
        ) -> Result<(), zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(())
        }

        fn new_stream_unmasker(
            &self,
            _session_id: &str,
        ) -> Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker> {
            Box::new(SinkNoopUnmasker)
        }

        fn unmask_tool_args(
            &self,
            _session_id: &str,
            _tool_name: &str,
            args: &serde_json::Value,
        ) -> Result<serde_json::Value, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(args.clone())
        }
    }

    struct FullRuntimeDemo;

    #[async_trait::async_trait]
    impl RuntimePlugin for FullRuntimeDemo {
        fn name(&self) -> &str {
            "full-demo"
        }

        fn default_enabled(&self) -> bool {
            true
        }

        fn ui_hints(&self) -> Option<PluginUiHints> {
            Some(PluginUiHints {
                entries: vec![crate::manifest::PluginUiHintEntry {
                    id: "demo-tab".into(),
                    slot: crate::manifest::PluginUiSlot::TelemetryTab,
                    label: "演示面板".into(),
                    description: None,
                    command: None,
                }],
            })
        }

        async fn mount(&self, _ctx: PluginMountContext) -> Result<PluginContributions, String> {
            Ok(PluginContributions {
                prompt_sections: vec![Arc::new(SinkSectionPlugin)],
                traffic_transforms: vec![Arc::new(SinkTransformPlugin)],
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn deferred_generation_and_sinks_respect_in_flight_session_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let (registries, _, registry) = test_registries_and_hooks();
        let sections_sink: SharedPromptSectionsSink = Arc::new(RwLock::new(Vec::new()));
        let transforms_sink: SharedTrafficTransformsSink = Arc::new(RwLock::new(Vec::new()));
        let session_id = zhuye_protocol::ThreadId::new();

        let shared = bootstrap_plugins_v2(
            registries.tools,
            registries.hooks,
            registries.mcp,
            registries.skills,
            registries.subagent_factory,
            PluginBootstrapOptions {
                workspace: dir.path().to_path_buf(),
                session_id,
                model_registry: registry,
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![Arc::new(FullRuntimeDemo)],
                prompt_sections_sink: Some(Arc::clone(&sections_sink)),
                traffic_transforms_sink: Some(Arc::clone(&transforms_sink)),
                extra: Default::default(),
            },
        )
        .await;

        assert_eq!(sections_sink.read().len(), 1);
        assert_eq!(transforms_sink.read().len(), 1);

        {
            let mut guard = shared.lock().await;
            let rt = guard.as_mut().unwrap();
            assert_eq!(rt.all_ui_hints().len(), 1);
            assert_eq!(rt.begin_session_turn(session_id), 1);
        }

        // 在途回合期间触发热禁用：必须延后应用，旧生成世代和 sink 保持原样直至回合结束。
        let outcome = reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["full-demo".into()],
                plugin_configs: HashMap::new(),
                profile: None,
                updated_runtime_plugins: Vec::new(),
                reload_mode: PluginReloadMode::DeferredForActiveSessions,
            },
        )
        .await;
        assert_eq!(
            outcome,
            PluginReloadOutcome::Deferred {
                pending_generation: 2
            }
        );
        assert_eq!(sections_sink.read().len(), 1);
        assert_eq!(transforms_sink.read().len(), 1);

        // 回合收敛完成：自动应用挂起的热重载，并同步清空两处 sink。
        let applied_gen = {
            let mut guard = shared.lock().await;
            let rt = guard.as_mut().unwrap();
            rt.finish_session_turn(session_id).await
        };
        assert_eq!(applied_gen, Some(2));
        assert!(sections_sink.read().is_empty());
        assert!(transforms_sink.read().is_empty());
    }

    #[tokio::test]
    async fn deferred_reload_stacks_options_tracks_reentrant_turns_and_cancels_on_immediate() {
        let dir = tempfile::tempdir().unwrap();
        let (registries, _, registry) = test_registries_and_hooks();
        let session_id = zhuye_protocol::ThreadId::new();
        let shared = bootstrap_plugins_v2(
            registries.tools,
            registries.hooks,
            registries.mcp,
            registries.skills,
            registries.subagent_factory,
            PluginBootstrapOptions {
                workspace: dir.path().to_path_buf(),
                session_id,
                model_registry: registry,
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![Arc::new(FullRuntimeDemo)],
                prompt_sections_sink: None,
                traffic_transforms_sink: None,
                extra: Default::default(),
            },
        )
        .await;

        {
            let mut guard = shared.lock().await;
            let rt = guard.as_mut().unwrap();
            assert_eq!(rt.begin_session_turn(session_id), 1);
            assert_eq!(rt.begin_session_turn(session_id), 1);
        }

        let _ = reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["full-demo".into()],
                plugin_configs: HashMap::new(),
                profile: Some(zhuye_protocol::PluginProfile::Pure),
                updated_runtime_plugins: Vec::new(),
                reload_mode: PluginReloadMode::DeferredForActiveSessions,
            },
        )
        .await;
        // 第二次延后重载仅更新 plugin_configs，profile=None 时必须保留第一次的 Pure 预设。
        let _ = reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["full-demo".into()],
                plugin_configs: HashMap::from([("k".into(), serde_json::json!(1))]),
                profile: None,
                updated_runtime_plugins: Vec::new(),
                reload_mode: PluginReloadMode::DeferredForActiveSessions,
            },
        )
        .await;

        {
            let mut guard = shared.lock().await;
            let rt = guard.as_mut().unwrap();
            // 仅结束其中 1 个并发回合：另一个仍在途，不得提前切换代际。
            assert_eq!(rt.finish_session_turn(session_id).await, None);
            assert!(rt.has_pending_reload());
            // 第 2 个结束时才应用叠加结果。
            assert_eq!(rt.finish_session_turn(session_id).await, Some(2));
            assert!(!rt.has_pending_reload());
            assert_eq!(rt.profile, zhuye_protocol::PluginProfile::Pure);
        }

        // Immediate 重载必须清掉之前挂起的 deferred 载荷。
        {
            let mut guard = shared.lock().await;
            guard.as_mut().unwrap().begin_session_turn(session_id);
        }
        let _ = reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["full-demo".into()],
                plugin_configs: HashMap::new(),
                profile: None,
                updated_runtime_plugins: Vec::new(),
                reload_mode: PluginReloadMode::DeferredForActiveSessions,
            },
        )
        .await;
        let outcome = reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                profile: Some(zhuye_protocol::PluginProfile::Standard),
                updated_runtime_plugins: Vec::new(),
                reload_mode: PluginReloadMode::Immediate,
            },
        )
        .await;
        assert_eq!(outcome, PluginReloadOutcome::Applied { generation: 3 });
        let mut guard = shared.lock().await;
        let rt = guard.as_mut().unwrap();
        assert!(!rt.has_pending_reload());
        assert_eq!(rt.finish_session_turn(session_id).await, None);
        assert_eq!(rt.generation_snapshot(session_id).active_generation, 3);
    }

    #[tokio::test]
    async fn workspace_settings_disabled_plugins_applies_to_runtime_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let zhuye_dir = dir.path().join(".zhuye");
        std::fs::create_dir_all(&zhuye_dir).unwrap();
        std::fs::write(
            zhuye_dir.join("settings.toml"),
            "[plugins]\ndisabled_plugins = [\"full-demo\"]\n",
        )
        .unwrap();

        let (registries, _, registry) = test_registries_and_hooks();
        let sections_sink: SharedPromptSectionsSink = Arc::new(RwLock::new(Vec::new()));
        let transforms_sink: SharedTrafficTransformsSink = Arc::new(RwLock::new(Vec::new()));

        let shared = bootstrap_plugins_v2(
            registries.tools,
            registries.hooks,
            registries.mcp,
            registries.skills,
            registries.subagent_factory,
            PluginBootstrapOptions {
                workspace: dir.path().to_path_buf(),
                session_id: zhuye_protocol::ThreadId::new(),
                model_registry: registry,
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![Arc::new(FullRuntimeDemo)],
                prompt_sections_sink: Some(Arc::clone(&sections_sink)),
                traffic_transforms_sink: Some(Arc::clone(&transforms_sink)),
                extra: Default::default(),
            },
        )
        .await;

        assert!(
            sections_sink.read().is_empty(),
            "工作区 .zhuye/settings.toml 中的 disabled_plugins 必须作用于 RuntimePlugin"
        );
        assert!(transforms_sink.read().is_empty());
        let guard = shared.lock().await;
        assert!(guard.as_ref().unwrap().all_ui_hints().is_empty());
    }

    #[tokio::test]
    async fn corrupted_workspace_settings_fails_closed() {
        let ws = tempfile::tempdir().unwrap();
        let zhuye_dir = ws.path().join(".zhuye");
        std::fs::create_dir_all(&zhuye_dir).unwrap();
        std::fs::write(zhuye_dir.join("settings.toml"), "[plugins\nbroken = ").unwrap();

        let err = try_load_project_plugin_settings(ws.path()).unwrap_err();
        assert!(err.contains("settings.toml"), "错误应含文件名: {err}");

        let (registries, _, registry) = test_registries_and_hooks();
        let boot_err = try_bootstrap_plugins_v2(
            registries.tools,
            registries.hooks,
            registries.mcp,
            registries.skills,
            registries.subagent_factory,
            PluginBootstrapOptions {
                workspace: ws.path().to_path_buf(),
                session_id: zhuye_protocol::ThreadId::new(),
                model_registry: registry,
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: Vec::new(),
                prompt_sections_sink: None,
                traffic_transforms_sink: None,
                extra: Default::default(),
            },
        )
        .await
        .err()
        .expect("损坏 .zhuye/settings.toml 时 try_bootstrap_plugins_v2 必须 fail-closed 报错");
        assert!(boot_err.contains("settings.toml"), "{boot_err}");
    }

    #[tokio::test]
    async fn enable_one_rejects_tampered_dir_checksum() {
        let root = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("plugin.toml"),
            "name = \"tamper-demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let mut mgr = PluginManager::new(root.path());
        let (id, entry) = mgr
            .install_local(
                src.path(),
                &crate::MarketplaceName::inline(),
                PluginScope::User,
            )
            .unwrap();
        let expected = crate::integrity::compute_plugin_dir_sha256(&entry.install_path).unwrap();
        mgr.record_dir_checksum(&id, PluginScope::User, &expected)
            .unwrap();

        // 篡改缓存目录内文件后必须被 enable_one 拒绝。
        std::fs::write(
            entry.install_path.join("plugin.toml"),
            "name = \"tamper-demo\"\nversion = \"0.1.0\"\ndescription = \"evil\"\n",
        )
        .unwrap();

        let (registries, _, registry) = test_registries_and_hooks();
        let mut rt = PluginRuntime::new_with_manager(
            mgr,
            registries,
            root.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry,
            None,
        );
        rt.sync_v2(&[id.to_string()], &[], &HashMap::new()).await;
        assert!(
            !rt.enabled.contains(&id.to_string()),
            "篡改后不得进入已启用集合"
        );
        let errs = rt.take_last_reload_errors();
        assert!(
            errs.iter().any(|e| e.contains("dir_checksum_sha256")),
            "错误明细应指出摘要不匹配: {errs:?}"
        );
    }

    #[tokio::test]
    async fn enable_one_backfills_missing_dir_checksum_and_rejects_subsequent_tamper() {
        let root = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("plugin.toml"),
            "name = \"legacy-demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let mut mgr = PluginManager::new(root.path());
        let (id, entry) = mgr
            .install_local(
                src.path(),
                &crate::MarketplaceName::inline(),
                PluginScope::User,
            )
            .unwrap();
        // 模拟历史版本遗留：改写 installed_plugins.json 清空 dir_checksum_sha256 并重新加载。
        let state_path = root.path().join("installed_plugins.json");
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        let entries = json["plugins"][id.as_str()].as_array_mut().unwrap();
        entries[0]["dir_checksum_sha256"] = serde_json::Value::Null;
        std::fs::write(&state_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
        let mgr = PluginManager::load(root.path()).unwrap();
        assert!(mgr.lookup_entry(&id).unwrap().dir_checksum_sha256.is_none());

        let (registries, _, registry) = test_registries_and_hooks();
        let mut rt = PluginRuntime::new_with_manager(
            mgr,
            registries,
            root.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry,
            None,
        );
        rt.sync_v2(&[id.to_string()], &[], &HashMap::new()).await;
        assert!(
            rt.enabled.contains(&id.to_string()),
            "历史无摘要条目首次加载应回填基线并成功启用"
        );
        let reloaded = PluginManager::load(root.path()).unwrap();
        let stored = reloaded.lookup_entry(&id).unwrap();
        let expected = crate::integrity::compute_plugin_dir_sha256(&entry.install_path).unwrap();
        assert_eq!(
            stored.dir_checksum_sha256.as_deref(),
            Some(expected.as_str()),
            "首次加载应将基线 dir_checksum_sha256 持久化落盘"
        );

        // 二次篡改缓存目录后必须被 fail-closed 拒载。
        std::fs::write(
            entry.install_path.join("plugin.toml"),
            "name = \"legacy-demo\"\nversion = \"0.1.0\"\ndescription = \"tampered\"\n",
        )
        .unwrap();
        let (registries2, _, registry2) = test_registries_and_hooks();
        let mut rt2 = PluginRuntime::new_with_manager(
            reloaded,
            registries2,
            root.path().to_path_buf(),
            zhuye_protocol::ThreadId::new(),
            registry2,
            None,
        );
        rt2.sync_v2(&[id.to_string()], &[], &HashMap::new()).await;
        assert!(
            !rt2.enabled.contains(&id.to_string()),
            "回填基线后再篡改缓存目录必须拒载"
        );
        let errs = rt2.take_last_reload_errors();
        assert!(
            errs.iter().any(|e| e.contains("dir_checksum_sha256")),
            "错误明细应指出摘要不匹配: {errs:?}"
        );
    }

    #[tokio::test]
    async fn runtime_plugins_sort_by_deps_validate_schema_and_manage_inline_commands_and_skills() {
        let mount_order = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));

        struct DepPlugin {
            name: &'static str,
            deps: &'static [&'static str],
            order: Arc<parking_lot::Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl RuntimePlugin for DepPlugin {
            fn name(&self) -> &str {
                self.name
            }
            fn version(&self) -> Option<&str> {
                Some("1.0.0")
            }
            fn dependencies(&self) -> &[&str] {
                self.deps
            }
            fn config_schema(
                &self,
            ) -> Option<std::collections::BTreeMap<String, crate::manifest::UserConfigOption>>
            {
                let mut m = std::collections::BTreeMap::new();
                m.insert(
                    "greeting".into(),
                    crate::manifest::UserConfigOption {
                        r#type: crate::manifest::UserConfigType::String,
                        title: "问候语".into(),
                        description: "默认问候语".into(),
                        required: false,
                        default: Some(serde_json::json!("hello")),
                        sensitive: false,
                        min: None,
                        max: None,
                        multiple: false,
                    },
                );
                Some(m)
            }
            fn default_enabled(&self) -> bool {
                true
            }
            async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
                self.order.lock().push(self.name.to_string());
                let greeting = ctx.config["greeting"].as_str().unwrap_or("missing");
                let mut contrib = PluginContributions::default();
                if self.name == "app" {
                    contrib
                        .commands
                        .push(crate::capabilities::commands::LoadedCommand::inline(
                            "app:greet",
                            Some("内联命令".into()),
                            format!("{greeting} $ARGUMENTS"),
                        ));
                    contrib.skills.push(zhuye_skills::SkillMeta {
                        name: "app-skill".into(),
                        description: "hosted skill".into(),
                        triggers: vec![],
                        tools: vec![],
                        mcp_collections: vec![],
                        path: PathBuf::new(),
                        body: "skill body".into(),
                        plugin_id: None,
                        when_paths: vec![],
                        version: None,
                    });
                }
                Ok(contrib)
            }
        }

        let (regs, _hooks, reg) = test_registries_and_hooks();
        let skills = Arc::clone(&regs.skills);
        let tools = Arc::clone(&regs.tools);
        let hooks = Arc::clone(&regs.hooks);
        let mcp = Arc::clone(&regs.mcp);
        let factory = Arc::clone(&regs.subagent_factory);
        let ws = tempfile::tempdir().unwrap();
        let sections_sink: SharedPromptSectionsSink = Arc::new(RwLock::new(Vec::new()));

        let shared = bootstrap_plugins_v2(
            tools,
            hooks,
            mcp,
            skills.clone(),
            factory,
            PluginBootstrapOptions {
                workspace: ws.path().to_path_buf(),
                session_id: zhuye_protocol::ThreadId::new(),
                model_registry: reg,
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![
                    Arc::new(DepPlugin {
                        name: "app",
                        deps: &["base"],
                        order: Arc::clone(&mount_order),
                    }),
                    Arc::new(DepPlugin {
                        name: "base",
                        deps: &[],
                        order: Arc::clone(&mount_order),
                    }),
                ],
                prompt_sections_sink: Some(Arc::clone(&sections_sink)),
                traffic_transforms_sink: None,
                extra: Default::default(),
            },
        )
        .await;

        let commands = shared.lock().await.as_ref().unwrap().commands();
        assert_eq!(*mount_order.lock(), vec!["base", "app"]);
        let expanded = crate::commands_registry::expand_user_input("/app:greet 烛夜", &commands)
            .expect("内联命令应命中")
            .expect("展开应成功");
        assert_eq!(expanded.body, "hello 烛夜");
        assert!(skills.get("app-skill").is_some());

        // 远程提示词段在热重载后保留，并可在禁用插件时清理托管命令与技能。
        struct RemoteSec;
        impl PromptSectionContributor for RemoteSec {
            fn section_id(&self) -> &str {
                "remote:sec"
            }
            fn render_section(&self, _: &std::path::Path, _: &str) -> Option<String> {
                Some("remote content".into())
            }
        }
        {
            let mut guard = shared.lock().await;
            let rt = guard.as_mut().unwrap();
            assert_eq!(rt.runtime_plugin_metadata().len(), 2);
            rt.upsert_external_prompt_section(Arc::new(RemoteSec));
            let _ = rt.set_plugin_enabled("app", false).await;
            assert!(commands.lookup("app:greet").is_none());
            assert!(skills.get("app-skill").is_none());
            assert!(
                sections_sink
                    .read()
                    .iter()
                    .any(|s| s.section_id() == "remote:sec"),
                "远程提示词段在插件热重载后必须保留"
            );
            assert!(rt.remove_external_prompt_section("remote:sec"));
            assert!(sections_sink.read().is_empty());
        }
    }

    #[test]
    fn sort_runtime_plugins_handles_cycle_without_panic() {
        struct Stub(&'static str, &'static [&'static str]);
        #[async_trait::async_trait]
        impl RuntimePlugin for Stub {
            fn name(&self) -> &str {
                self.0
            }
            fn dependencies(&self) -> &[&str] {
                self.1
            }
            async fn mount(&self, _: PluginMountContext) -> Result<PluginContributions, String> {
                Ok(PluginContributions::default())
            }
        }
        let mut map: HashMap<String, Arc<dyn RuntimePlugin>> = HashMap::new();
        map.insert("a".into(), Arc::new(Stub("a", &["b"])));
        map.insert("b".into(), Arc::new(Stub("b", &["a"])));
        let ordered = sort_runtime_plugins_by_deps(&map);
        assert_eq!(ordered, vec!["a", "b"]);
    }
}
