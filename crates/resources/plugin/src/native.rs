//! Plugin v2 轨道一:进程内 `RuntimePlugin`、`PromptSectionContributor` 与 `LlmTrafficTransform` 抽象。
//!
//! 与只能挂外部脚本/WASM 的声明式清单相比,`RuntimePlugin` 允许具备完整 Rust 类型系统、
//! 后台协程与状态机的内建插件以统一契约挂载到 `PluginRuntime`,并支持通过 config 的
//! `[plugins].disabled_plugins` / `[plugins.config.<name>]` 进行启停与热重载:
//! - 注册 `HookEngine` 钩子(如模型生命周期 `BeforeModelCall` / `OnModelPoolExhausted` / `AfterModelCall`)
//! - 注册 `ToolRegistry` 工具(按 [`PluginToolTrust`] 区分内置基线与外部降权基线)
//! - 注册 [`PromptSectionContributor`] 冻结/动态系统提示词段贡献器
//! - 注册 [`LlmTrafficTransform`] LLM 双向流量变换器（出站脱敏 + 流式还原 + 工具参数内存中还原）
//! - 托管随插件卸载自动 `cancel()` 的后台 `tokio::task::JoinHandle<()>`

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

pub use zhuye_prompt::{
    ActivePromptPolicySnapshot, PromptSectionContext, PromptSectionContributor, PromptTransform,
    PromptTransformContext, SectionPlacement, ToolSpecTransform, compute_sections_fingerprint,
};
pub use zhuye_sanitize::traffic::{
    LlmTrafficTransform, OutboundTextBatch, StreamDeltaUnmasker, TrafficTransformError,
};
pub use zhuye_tools::extension::{
    ExtensionHostBridge, ExtensionSnapshotProvider, PermissionModeListener, PluginOpContext,
    PluginOpHandler, PostToolSettlement, PostToolSettlementContext, SessionInterruptListener,
    SessionTurnListener,
};

/// 工具注册信任级别:决定挂入 `ToolRegistry` 时采用哪条 `ToolSource` 安全基线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginToolTrust {
    /// 与核心内置工具同级别(保留原生 `ToolSource::Builtin` 与权限判定)。
    Builtin,
    /// 运行时内建非内置工具(`ToolSource::Runtime`)。
    Runtime,
    /// 外部第三方插件工具(`ToolSource::Plugin`,强制 `Prompt` 最低审批门限)。
    ExternalPlugin,
}

/// 传入 [`RuntimePlugin::mount`] 的运行时上下文快照。
pub struct PluginMountContext {
    /// 规范化后的插件名/id(例如 `"model-routing"`)。
    pub plugin_id: String,
    /// 经过默认值/schema 校验后的插件配置 JSON(来自 `[plugins.config.<name>]` 与兼容桥接)。
    pub config: serde_json::Value,
    /// 当前会话工作区根目录。
    pub workspace: PathBuf,
    /// 当前会话线程 id。
    pub session_id: zhuye_protocol::ThreadId,
    /// 共享模型注册表与凭据池。
    pub model_registry: zhuye_llm::SharedModelRegistry,
    /// 当前会话工具注册表（供编排型插件查阅或构造受控子调度）。
    pub tools: Arc<zhuye_tools::ToolRegistry>,
    /// 当前会话 Hook 引擎（供编排型插件延续 PreToolUse/PostToolUse 策略）。
    pub hooks: Arc<zhuye_hooks::HookEngine>,
    /// 当前会话技能目录（供 `skill-curator` 晋升后刷新/查询）。
    pub skills: Arc<zhuye_skills::SkillsCatalog>,
    /// 子代理工厂（供工作流或并行节点复用）。
    pub factory: Arc<zhuye_subagent::SubAgentFactory>,
    /// 可选协议事件发送通道(如无头模式下的事件流)。
    pub event_tx: Option<tokio::sync::mpsc::Sender<zhuye_protocol::Event>>,
    /// 插件实例专属取消令牌:disable / 热重载卸载 / 会话结束时由宿主触发 `cancel()`。
    pub cancel: CancellationToken,
    /// 可选宿主会话桥接器（由 `core` 实现，允许插件读写模式、发事件、推进转向与唤醒回合）。
    pub host_bridge: Option<Arc<dyn ExtensionHostBridge>>,
    /// 可选共享审批上下文（`plan-mode` 插件据此把审批写入 `pending_interactions()` 权威表）。
    pub approval_context: Option<Arc<zhuye_tools::ApprovalContext>>,
    /// 可选会话共享权限模式读写锁。
    pub permission_mode: Option<Arc<parking_lot::RwLock<zhuye_protocol::PermissionMode>>>,
    /// 宿主要求额外加载的外置提示词扫描目录（兼容 `ZhuyeBuilder::with_prompts_dir`）。
    pub extra_prompt_dirs: Vec<PathBuf>,
    /// 宿主会话启动期指定的显式提示词方案（兼容 `--prompt-profile` / `with_prompt_selection`）。
    pub initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    /// 宿主为该插件分配的全局专属数据目录（`<data_dir>/plugin-data/<plugin_id>`）。
    pub plugin_data_dir: PathBuf,
    /// 宿主为该插件分配的项目级专属数据目录（`<workspace>/.zhuye/plugin-data/<plugin_id>`）。
    pub project_data_dir: PathBuf,
    /// 可选共享 MCP 连接管理器。
    pub mcp: Option<Arc<zhuye_mcp::McpConnectionManager>>,
    /// 可选共享 slash 命令注册表。
    pub commands: Option<Arc<crate::commands_registry::CommandRegistry>>,
    /// 可选嵌套工具执行器（走完整权限、审批与 Hook 管线）。
    pub nested_executor: Option<Arc<dyn zhuye_tools::NestedToolExecutor>>,
    /// 可选按线程隔离的溢出工件注册表。
    pub spill_registry: Option<Arc<zhuye_tools::SpillRegistry>>,
}

/// 插件挂载后向宿主交回的实体集合(卸载时由 `PluginRuntime` 自动反注册并取消协程)。
#[derive(Default)]
pub struct PluginContributions {
    pub hooks: Vec<Arc<dyn zhuye_hooks::Hook>>,
    pub tools: Vec<(PluginToolTrust, Arc<dyn zhuye_tools::Tool>)>,
    /// 托管的 slash 命令模板（卸载时自动从 `CommandRegistry` 移除）。
    pub commands: Vec<crate::capabilities::commands::LoadedCommand>,
    /// 托管的技能元数据（卸载时自动从 `SkillsCatalog` 移除）。
    pub skills: Vec<zhuye_skills::SkillMeta>,
    /// 托管的子代理规格（自动注册 spec 与 `call_<role>` 工具并在卸载时清理）。
    pub subagents: Vec<zhuye_subagent::SubAgentSpec>,
    pub prompt_sections: Vec<Arc<dyn PromptSectionContributor>>,
    pub prompt_transforms: Vec<Arc<dyn PromptTransform>>,
    pub tool_spec_transforms: Vec<Arc<dyn ToolSpecTransform>>,
    pub post_tool_settlements: Vec<Arc<dyn PostToolSettlement>>,
    pub op_handlers: Vec<Arc<dyn PluginOpHandler>>,
    pub state_snapshots: Vec<Arc<dyn ExtensionSnapshotProvider>>,
    pub mode_listeners: Vec<Arc<dyn PermissionModeListener>>,
    pub interrupt_listeners: Vec<Arc<dyn SessionInterruptListener>>,
    pub turn_listeners: Vec<Arc<dyn SessionTurnListener>>,
    pub traffic_transforms: Vec<Arc<dyn LlmTrafficTransform>>,
    pub tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// 进程内 `RuntimePlugin` 只读元信息快照（供宿主诊断、状态查询与依赖排序使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePluginMetadata {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub dependencies: Vec<String>,
    pub default_enabled: bool,
    pub mounted: bool,
}

/// 进程内有状态插件统一接口。
#[async_trait::async_trait]
pub trait RuntimePlugin: Send + Sync {
    /// 插件唯一名称(例如 `"model-routing"`),需与 `BUNDLED_PLUGIN_DEFAULTS` 及 `plugins/<name>/plugin.toml` 对齐。
    fn name(&self) -> &str;

    /// 可选语义化版本号。
    fn version(&self) -> Option<&str> {
        None
    }

    /// 可选单行人类可读描述。
    fn description(&self) -> Option<&str> {
        None
    }

    /// 声明前置依赖的 `RuntimePlugin` 名称（宿主按拓扑序挂载、逆序卸载）。
    fn dependencies(&self) -> &[&str] {
        &[]
    }

    /// 可选声明配置 schema（`[plugins.config.<name>]` 将据此填充默认值与校验，无需磁盘 `plugin.toml`）。
    fn config_schema(
        &self,
    ) -> Option<std::collections::BTreeMap<String, crate::manifest::UserConfigOption>> {
        None
    }

    /// 默认开启状态(当 `enabled_plugins` 与 `disabled_plugins` 均未显式提及该插件时使用)。
    fn default_enabled(&self) -> bool {
        false
    }

    /// 可选实例配置指纹:除 `[plugins.config.<name>]` 变更外,当运行时桥接了外部配置(如 `[routing]`)
    /// 并构造了新插件实例时,宿主持此指纹变化即可判定需要热重挂。
    fn config_fingerprint(&self) -> u64 {
        0
    }

    /// 可选声明该插件希望展示在桌面端固定插槽中的受控 UI 提示。
    fn ui_hints(&self) -> Option<crate::manifest::PluginUiHints> {
        None
    }

    /// 挂载插件并产出其全部钩子、工具、提示词段、流量变换器与后台任务句柄。
    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String>;
}
