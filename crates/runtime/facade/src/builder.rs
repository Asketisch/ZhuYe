//! `ZhuyeBuilder` —— 一行启动公共库门面。
//!
//! 从 model spec + workspace 路径组合一个 `AgentThread`(可选带 M4 依赖)。
//! 门面映射关系见 `docs/architecture/architecture.md` 的「门面映射」一节。
//!
//! 两种构造模式:
//!
//! 1. **一键启动** —— `Zhuye::builder("openai/gpt-4o").build()`
//!    直接得到一个 thread:内置 builtin 工具全量注册
//!    (经 `zhuye_tools::register_builtin_tools`,与 exec / serve 共用
//!    单一事实源),完整 M4 依赖已装配,`approvals` 默认 `true`,
//!    Prompt 权限工具会弹 modal。适合最小集成 / 单测。
//!
//! 2. **完整 M4 + 扩展注入** —— `build()` / `build_async()` 始终构造
//!    完整 M4 依赖(compactor + memory + skills + prompt builder +
//!    agent def),并在 `~/.zhuye/sessions/` 下挂一个 JSONL rollout
//!    recorder;自定义工具 / hook / skills / 插件经 builder setter 注入
//!    (`build_async` 额外接 MCP manager 与 SubAgentFactory)。
//!    适合任何真正需要可恢复的 session。详见 `m4_bootstrap.rs`。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_hooks::Hook;
use zhuye_plugin::runtime::{
    PluginBootstrapOptions, SharedPluginRuntime, empty_plugin_runtime, try_bootstrap_plugins_v2,
};
use zhuye_protocol::{Event, Submission, ThreadId};
use zhuye_telemetry::TelemetrySink;
use zhuye_tools::{Tool, ToolRegistry};

use crate::stream::EventStream;

/// telemetry 记录开关的三态(v1.x)。
///
/// - `Auto`(默认):按 `~/.zhuye/config.toml` 的 `[telemetry]` 段构造,
///   与 `exec` 路径对齐 —— SDK 消费者默认就有数据记录
///   (model-io 全文 + span 日志落到 `~/.zhuye/traces/`);
/// - `Off`:`with_telemetry(None)` 显式关闭;
/// - `Custom(sink)`:`with_telemetry(Some(sink))` 注入自建 sink
///   (自定义目录 / 测试替身 / 多租户隔离)。
///
/// Debug 手写(不 derive):`TelemetrySink` 未实现 Debug。
#[derive(Clone)]
enum TelemetryChoice {
    Auto,
    Off,
    Custom(Arc<TelemetrySink>),
}

impl Default for TelemetryChoice {
    fn default() -> Self {
        TelemetryChoice::Auto
    }
}

// TelemetrySink 未实现 Debug(内部持有 writer/Mutex),手写一份只暴露
// 变体名的 Debug —— ZhuyeBuilder derive Debug 需要所有字段可 Debug。
impl std::fmt::Debug for TelemetryChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TelemetryChoice::Auto => f.write_str("Auto"),
            TelemetryChoice::Off => f.write_str("Off"),
            TelemetryChoice::Custom(_) => f.write_str("Custom(<sink>)"),
        }
    }
}

/// [`ZhuyeBuilder`] 的链式 builder。
///
/// 由 [`Zhuye::builder`] 构造。
#[derive(Clone)]
pub struct ZhuyeBuilder {
    model: String,
    workspace: PathBuf,
    agent_name: String,
    approvals: bool,
    /// v1.x Plan mode:初始 `PermissionMode`。默认 `Auto`(普通执行模式)。
    /// 设为 `true` 后 agent 立即进入 Plan mode(只读);用户/agent 后续
    /// 调 `/exit-plan` 审批 plan 才能切回 `Prompt`。
    plan_mode: bool,
    /// 全自动模式（等价 `--full-auto`：`PermissionMode::Bubble`）；与 `plan_mode` 互斥。
    full_auto: bool,
    cancel: Option<CancellationToken>,
    /// 插件挂载列表:`Some(list)` = 显式启用;`None` = 按
    /// `~/.zhuye/config.toml` 的 `[plugins].enabled_plugins`。
    /// 仅 [`ZhuyeBuilder::build_async`] 与同步内置插件装载消费。
    plugins: Option<Vec<String>>,
    /// 额外禁用的插件 id 列表（与 `[plugins].disabled_plugins` 合并）。
    disabled_plugins: Vec<String>,
    /// 可选插件装配预设覆盖（`Standard` | `Pure`）。
    plugin_profile: Option<zhuye_protocol::PluginProfile>,
    /// 额外提示词目录(v1.6)。`None` = 只用内嵌默认 + `~/.zhuye/prompts/`;
    /// `Some(dir)` = 额外扫描该目录下的 `*.md` 模型层(优先级最高,
    /// 覆盖同名层)。TUI / GUI 用它把自带提示词包挂进运行时。
    prompts_dir: Option<PathBuf>,
    /// 当前会话的显式提示词选择。
    prompt_selection: Option<zhuye_protocol::PromptSelection>,
    /// v1.x:telemetry 记录开关。默认 `Auto`(按 `[telemetry]` config 段
    /// 构造,与 exec 对齐);`with_telemetry(None)` 关闭;
    /// `with_telemetry(Some(sink))` 自定义。
    telemetry: TelemetryChoice,
    /// v1.x:`Auto` 路径下的 telemetry 目录覆盖(`with_traces_dir`)。
    /// `None` = 用 `[telemetry].dir` 或默认 `~/.zhuye/traces`。
    traces_dir: Option<PathBuf>,
    /// v1.x:rollout 落盘根目录。`None` = 默认 `~/.zhuye/sessions`;
    /// `Some(dir)` = 自定义(`with_rollout_dir`,便于测试隔离 / 多租户)。
    rollout_base: Option<PathBuf>,
    /// v1.x:rollout 开关(默认 true)。`without_rollout()` 置 false ——
    /// 拿到 M4Deps 后把 `recorder` 置 `None`。
    rollout_enabled: bool,
    /// v1.x B6:嵌入方注入的自定义工具(`with_tool`)。`build` /
    /// `build_async` 两条路径都在 builtin 之后注册(同名覆盖 builtin)。
    extra_tools: Vec<Arc<dyn Tool>>,
    /// v1.x B6:嵌入方注入的 hook(`with_hook`),注册进 HookEngine。
    extra_hooks: Vec<Arc<dyn Hook>>,
    /// v1.x B6:额外 skills 目录(`with_skills_dir`),与 bootstrap 同语义:
    /// `SkillsCatalog` 追加扫描(优先级最低,同名以既有为准)。
    skills_dirs: Vec<PathBuf>,
    /// v1.x:prompt cache 保温设置(`cache_warming`)。`None`(默认)=
    /// 按 `~/.zhuye/config.toml` 的 `[cache_warming]` 段(缺省关闭);
    /// `Some` = 嵌入方显式设置(优先于文件)。
    cache_warming: Option<zhuye_llm::CacheWarmingSettings>,
    /// 会话默认结构化输出格式（可被单回合 `ThreadSettingsOverrides.response_format` 覆盖）。
    response_format: Option<zhuye_protocol::ResponseFormat>,
    /// 宿主注入自定义 rollout 持久化实现（覆盖默认 JSONL writer）。
    custom_rollout_recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    /// 宿主注入共享模型注册表（供多会话宿主池复用连接与凭证）。
    custom_model_registry: Option<zhuye_llm::SharedModelRegistry>,
    /// 宿主额外挂载的运行时插件列表（在 `build` 与 `build_async` 均生效）。
    extra_runtime_plugins: Vec<Arc<dyn zhuye_plugin::RuntimePlugin>>,
    /// 宿主编程式注入的插件专属配置（覆盖 `[plugins.config.<name>]`）。
    extra_plugin_configs: std::collections::HashMap<String, serde_json::Value>,
    /// 额外磁盘插件根目录（用于嵌入方或测试隔离挂载，不修改 `$ZHUYE_HOME`）。
    extra_plugin_dirs: Vec<PathBuf>,
    /// 可选 WASM `@0.3.0` 策略覆盖（覆盖 `[plugins.wasm]`）。
    wasm_config: Option<zhuye_config::PluginWasmConfig>,
    /// 恢复指定历史会话 ID（从 rollout 回放并水合账本状态）。
    resume_thread_id: Option<ThreadId>,
    /// 宿主覆写任务预算限制（覆盖 `[task_budget]` 配置）。
    task_budget: Option<zhuye_llm::task_budget::TaskBudgetLimits>,
    /// 宿主自定义权限解析器（覆写默认本地三层文件规则解析）。
    custom_permission_resolver: Option<Arc<dyn zhuye_permissions::PermissionResolver>>,
    /// 会话级 OS 沙箱配置覆写（仅作用于当前会话内存态，避免改写全局 env/config.toml）。
    sandbox_override: Option<zhuye_config::SandboxSection>,
    /// 为 `true` 时忽略宿主机 `config.toml` 的 `[mcp_servers]`，仅挂载编程式注入条目。
    isolated_mcp: bool,
    /// 会话级编程式注入的 MCP Server 条目（同名覆盖磁盘配置）。
    extra_mcp_servers: std::collections::HashMap<String, zhuye_config::McpServerEntry>,
    /// 为 `true` 时跳过默认全局/工作区 skill 目录与内置 skill 合并，仅加载 `with_skills_dir` 目录。
    isolated_skills: bool,
    /// 会话级工具白名单覆盖（写入内存态 `[active].tools`）。
    allowed_tools: Option<Vec<String>>,
    /// 会话级工具黑名单追加（写入内存态 `[active].disallowed_tools`）。
    disallowed_tools: Vec<String>,
}

impl std::fmt::Debug for ZhuyeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZhuyeBuilder")
            .field("model", &self.model)
            .field("workspace", &self.workspace)
            .field("approvals", &self.approvals)
            .field("plan_mode", &self.plan_mode)
            .field("plugins", &self.plugins)
            .field("disabled_plugins", &self.disabled_plugins)
            .field("plugin_profile", &self.plugin_profile)
            .field("extra_tools", &self.extra_tools.len())
            .field("extra_hooks", &self.extra_hooks.len())
            .field("extra_runtime_plugins", &self.extra_runtime_plugins.len())
            .field("extra_plugin_configs", &self.extra_plugin_configs.len())
            .field("extra_plugin_dirs", &self.extra_plugin_dirs.len())
            .field("resume_thread_id", &self.resume_thread_id)
            .field("skills_dirs", &self.skills_dirs)
            .finish_non_exhaustive()
    }
}

impl ZhuyeBuilder {
    /// 为给定 model spec(例如 `"openai/gpt-4o"`、
    /// `"anthropic/claude-3-5-sonnet-latest"`)启动 builder。
    /// 该 spec 必须在由环境变量派生的 `ModelRegistry` 中已注册
    /// (见 `headless_run` 示例)。
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            workspace: PathBuf::from("."),
            agent_name: "default".to_string(),
            approvals: true,
            plan_mode: false,
            full_auto: false,
            cancel: None,
            plugins: None,
            disabled_plugins: Vec::new(),
            plugin_profile: None,
            prompts_dir: None,
            prompt_selection: None,
            telemetry: TelemetryChoice::Auto,
            traces_dir: None,
            rollout_base: None,
            rollout_enabled: true,
            extra_tools: Vec::new(),
            extra_hooks: Vec::new(),
            skills_dirs: Vec::new(),
            cache_warming: None,
            response_format: None,
            custom_rollout_recorder: None,
            custom_model_registry: None,
            extra_runtime_plugins: Vec::new(),
            extra_plugin_configs: std::collections::HashMap::new(),
            extra_plugin_dirs: Vec::new(),
            wasm_config: None,
            resume_thread_id: None,
            task_budget: None,
            custom_permission_resolver: None,
            sandbox_override: None,
            isolated_mcp: false,
            extra_mcp_servers: std::collections::HashMap::new(),
            isolated_skills: false,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
        }
    }

    /// 编程式覆写当前会话 OS 沙箱策略（仅内存态生效，不污染同进程其他会话或全局 env）。
    pub fn with_sandbox_override(mut self, sandbox: zhuye_config::SandboxSection) -> Self {
        self.sandbox_override = Some(sandbox);
        self
    }

    /// 开关 MCP 隔离：为 `true` 时忽略宿主机 `config.toml` 中的 `[mcp_servers]`。
    pub fn with_isolated_mcp(mut self, isolated: bool) -> Self {
        self.isolated_mcp = isolated;
        self
    }

    /// 编程式注入单个 MCP Server 配置（仅在 `build_async()` 中连接挂载）。
    pub fn with_mcp_server(
        mut self,
        name: impl Into<String>,
        entry: zhuye_config::McpServerEntry,
    ) -> Self {
        self.extra_mcp_servers.insert(name.into(), entry);
        self
    }

    /// 批量编程式注入 MCP Server 配置（仅在 `build_async()` 中连接挂载）。
    pub fn with_mcp_servers(
        mut self,
        entries: impl IntoIterator<Item = (String, zhuye_config::McpServerEntry)>,
    ) -> Self {
        self.extra_mcp_servers.extend(entries);
        self
    }

    /// 开关 Skill 隔离：为 `true` 时跳过默认全局/工作区目录与内置 skill 合并，仅扫描 `with_skills_dir`。
    pub fn with_isolated_skills(mut self, isolated: bool) -> Self {
        self.isolated_skills = isolated;
        self
    }

    /// 编程式设置会话级工具白名单（写入内存态 `[active].tools`）。
    pub fn with_allowed_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_tools = Some(tools);
        self
    }

    /// 编程式设置会话级工具黑名单（写入内存态 `[active].disallowed_tools`）。
    pub fn with_disallowed_tools(mut self, tools: Vec<String>) -> Self {
        self.disallowed_tools = tools;
        self
    }

    /// 注入自定义 [`zhuye_protocol::RolloutRecorder`] 实现（覆盖默认本地 JSONL 记录器）。
    pub fn with_rollout_recorder(
        mut self,
        recorder: Arc<dyn zhuye_protocol::RolloutRecorder>,
    ) -> Self {
        self.custom_rollout_recorder = Some(recorder);
        self
    }

    /// 注入外部预构建的 [`zhuye_llm::SharedModelRegistry`]（多会话宿主池可共享模型池与配额）。
    pub fn with_model_registry(mut self, registry: zhuye_llm::SharedModelRegistry) -> Self {
        self.custom_model_registry = Some(registry);
        self
    }

    /// 注入自定义 [`zhuye_plugin::RuntimePlugin`]（同步与异步构建均强制挂载）。
    pub fn with_runtime_plugin(mut self, plugin: Arc<dyn zhuye_plugin::RuntimePlugin>) -> Self {
        self.extra_runtime_plugins.push(plugin);
        self
    }

    /// 编程式注入单个插件的配置 JSON（覆盖磁盘 `[plugins.config.<name>]`）。
    pub fn with_plugin_config(
        mut self,
        plugin_name: impl Into<String>,
        config: serde_json::Value,
    ) -> Self {
        self.extra_plugin_configs.insert(plugin_name.into(), config);
        self
    }

    /// 批量编程式注入多个插件的配置 JSON（覆盖磁盘 `[plugins.config.<name>]`）。
    pub fn with_plugin_configs(
        mut self,
        configs: std::collections::HashMap<String, serde_json::Value>,
    ) -> Self {
        self.extra_plugin_configs.extend(configs);
        self
    }

    /// 追加额外磁盘插件根目录（仅在当前会话的 `PluginRuntime` 内存视图中可见）。
    pub fn with_extra_plugin_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.extra_plugin_dirs.push(dir.as_ref().to_path_buf());
        self
    }

    /// 覆盖 WASM `@0.3.0` 签名信任、出站 HTTP 白名单与 KV 持久化策略。
    pub fn with_wasm_config(mut self, cfg: zhuye_config::PluginWasmConfig) -> Self {
        self.wasm_config = Some(cfg);
        self
    }

    /// 指定要恢复的历史会话 ID；构建时从 rollout 目录读取记录并水合历史消息与预算统计。
    pub fn resume(mut self, thread_id: ThreadId) -> Self {
        self.resume_thread_id = Some(thread_id);
        self
    }

    /// 设置任务级预算限制（覆盖 `config.toml [task_budget]`）。
    pub fn with_task_budget(mut self, limits: zhuye_llm::task_budget::TaskBudgetLimits) -> Self {
        self.task_budget = Some(limits);
        self
    }

    /// 注入自定义 [`zhuye_permissions::PermissionResolver`]（优先于本地三层权限规则装配）。
    pub fn with_permission_resolver(
        mut self,
        resolver: Arc<dyn zhuye_permissions::PermissionResolver>,
    ) -> Self {
        self.custom_permission_resolver = Some(resolver);
        self
    }

    /// 配置会话默认结构化输出格式（`ResponseFormat::JsonObject` / `JsonSchema` / `Text`）。
    pub fn with_response_format(
        mut self,
        format: impl Into<Option<zhuye_protocol::ResponseFormat>>,
    ) -> Self {
        self.response_format = format.into();
        self
    }

    /// v1.x:prompt cache 保温设置(空闲期 / 回合内以廉价重放刷新
    /// provider prompt cache TTL)。默认关闭 —— 保温是引擎自发花钱的
    /// 行为;不调用本方法时按 `[cache_warming]` config 段(缺省关)。
    /// 传入 `enabled: false` 的设置可显式关闭(覆盖 config)。
    pub fn cache_warming(mut self, settings: zhuye_llm::CacheWarmingSettings) -> Self {
        self.cache_warming = Some(settings);
        self
    }

    /// 设置 workspace 根目录。工具以此路径为基准做相对路径操作。
    pub fn workspace(mut self, path: impl AsRef<Path>) -> Self {
        self.workspace = path.as_ref().to_path_buf();
        self
    }

    /// 切换审批门控。默认 `true`(Prompt 权限工具会在
    /// `EventMsg::ApprovalRequest` 上阻塞);yolo / headless 执行时设为 `false`。
    pub fn approvals(mut self, on: bool) -> Self {
        self.approvals = on;
        self
    }

    /// v1.x Plan mode:让 agent 一启动就进入 Plan mode(只读)。
    ///
    /// 设为 `true` 后 `AgentConfig::permission_mode` 初始化为
    /// `PermissionMode::Plan`,所有写工具(bash/edit/write)在第一个
    /// turn 起就被 `PlanModeGate` hook blanket-deny。适合 `--plan-mode`
    /// CLI 旗标 / agent 自动规划场景。
    pub fn plan_mode(mut self, on: bool) -> Self {
        self.plan_mode = on;
        self
    }

    /// 以全自动托管模式启动（初始权限设为 `PermissionMode::Bubble`；与 `plan_mode` 互斥）。
    pub fn full_auto(mut self, on: bool) -> Self {
        self.full_auto = on;
        self
    }

    /// 指定主代理定义名（对应 `.zhuye/agents/<name>.md`，缺省 `"default"`）。
    pub fn agent(mut self, name: impl Into<String>) -> Self {
        self.agent_name = name.into();
        self
    }

    /// 提供自定义取消 token(Ctrl-C 处理器、超时截止)。
    pub fn cancel_token(mut self, token: CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// 启用插件挂载(仅 [`ZhuyeBuilder::build_async`] 消费)。
    ///
    /// - `Some(list)` —— 显式启用列表,忽略 config;
    /// - `None`(默认)—— 按 `~/.zhuye/config.toml` 的
    ///   `[plugins].enabled_plugins`。
    ///
    /// 插件的 skills / agents / MCP servers / shell hooks / slash 命令
    /// 在 `build_async` 里挂载到共享 registry;未安装的 id 仅 warn 跳过,
    /// 不阻塞启动。
    pub fn with_plugins(mut self, enabled: Option<Vec<String>>) -> Self {
        self.plugins = enabled;
        self
    }

    /// 显式追加禁用的插件 id 列表（与 `[plugins].disabled_plugins` 合并生效）。
    pub fn with_disabled_plugins(mut self, disabled: Vec<String>) -> Self {
        self.disabled_plugins = disabled;
        self
    }

    /// 指定插件装配预设档位（`PluginProfile::Standard` 默认全开；`PluginProfile::Pure` 纯净基座）。
    pub fn with_plugin_profile(mut self, profile: zhuye_protocol::PluginProfile) -> Self {
        self.plugin_profile = Some(profile);
        self
    }

    /// v1.6:额外提示词目录(按模型匹配的外置提示词库)。
    ///
    /// 传入的目录在 `~/.zhuye/prompts/` 之后扫描,同名层以本目录
    /// 优先 —— TUI / GUI 由此把自带提示词包挂进运行时。目录约定:
    /// `default.md` / `<厂商>.md` / `<精确模型名>.md`,每个文件用
    /// `## key` 分节,缺失 key 落回内嵌默认。
    pub fn with_prompts_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.prompts_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// 指定当前会话的提示词选择，优先于共享默认。
    pub fn with_prompt_selection(mut self, selection: zhuye_protocol::PromptSelection) -> Self {
        self.prompt_selection = Some(selection);
        self
    }

    /// v1.x:配置 telemetry 数据记录(model-io 全文 + span 日志)。
    ///
    /// - `Some(sink)` —— 注入自建 sink(自定义目录 / 测试替身);
    /// - `None` —— 显式关闭 telemetry;
    /// - **不调用本方法**(默认)—— 按 `~/.zhuye/config.toml` 的
    ///   `[telemetry]` 段自动构造,与 `exec` 路径对齐。
    ///   `[telemetry] enabled` 缺省为 `true`,故 SDK 消费者默认就有
    ///   数据记录落到 `~/.zhuye/traces/`。
    ///
    /// 记录内容:每次 LLM 调用的完整 messages + system prompt + 工具名 +
    /// usage(input/output/cached/cache_write/cost)、turn/tool span。
    /// 读取侧 API 经 `zhuye` 门面 re-export(见 `lib.rs`)。
    pub fn with_telemetry(mut self, sink: Option<Arc<TelemetrySink>>) -> Self {
        self.telemetry = match sink {
            Some(s) => TelemetryChoice::Custom(s),
            None => TelemetryChoice::Off,
        };
        self
    }

    /// v1.x:`Auto` telemetry 路径下的 trace 目录覆盖。
    ///
    /// 优先级高于 `[telemetry].dir`;不设置则用 config 值或默认
    /// `~/.zhuye/traces`。与 `with_telemetry(Some(sink))` 同时使用时
    /// 本设置无效(sink 自带目录)。
    pub fn with_traces_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.traces_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// v1.x:自定义 rollout 会话记录落盘根目录。
    ///
    /// 默认 `~/.zhuye/sessions`(YYYY/MM/DD 分桶)。传入自定义目录便于
    /// 测试隔离 / 多租户分目录存储。rollout 记录会话消息、TokenCount
    /// (含模型归属)、Compaction 等审计轨迹,是 `session_stats` 统计的
    /// 数据源。异步 Builder 装配的插件子代理也在同一根目录独立记录。
    pub fn with_rollout_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.rollout_base = Some(dir.as_ref().to_path_buf());
        self
    }

    /// v1.x:完全关闭 rollout 会话记录(不落任何 session JSONL)。
    ///
    /// 适用于纯一次性执行 / 隐私敏感场景。关闭后 `session_stats` 等
    /// 读取侧 API 对该会话无数据可查,插件子代理也不会开启记录器。
    pub fn without_rollout(mut self) -> Self {
        self.rollout_enabled = false;
        self
    }

    /// v1.x B6:注入自定义工具(嵌入场景)。`build` / `build_async` 两条
    /// 路径均在 builtin 注册之后挂载 —— 同名工具覆盖 builtin(嵌入方
    /// 显式行为);走 `register_with_source_floor(Runtime, ...)`,自动
    /// 应用 Runtime 源的 `Prompt` 安全 floor。可多次调用。
    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.extra_tools.push(tool);
        self
    }

    /// v1.x B6:注入自定义 hook(嵌入场景)。`build` / `build_async` 均注册
    /// 进 HookEngine(hook 名即 `Hook::name()`,引擎按名启停)。可多次调用。
    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.extra_hooks.push(hook);
        self
    }

    /// v1.x B6:追加 skills 扫描目录(嵌入场景,如宿主自带的技能包)。
    /// 与 bootstrap 同语义:`SkillsCatalog` 扫描,同名以既有条目为准。
    /// 可多次调用;`build` / `build_async` 均生效。
    pub fn with_skills_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.skills_dirs.push(dir.as_ref().to_path_buf());
        self
    }

    /// 按当前 telemetry 配置解析出最终注入 `AgentConfig` 的 sink。
    ///
    /// - `Off` → `None`(telemetry 关闭);
    /// - `Custom(sink)` → 原样注入;
    /// - `Auto` → 按 `[telemetry]` config 段构造(见 `build_telemetry_sink`)。
    fn resolve_telemetry_sink(
        &self,
        cfg: &zhuye_config::ZhuyeConfig,
    ) -> Option<Arc<TelemetrySink>> {
        match &self.telemetry {
            TelemetryChoice::Off => None,
            TelemetryChoice::Custom(sink) => Some(sink.clone()),
            TelemetryChoice::Auto => {
                zhuye_session::build_telemetry_sink(cfg, self.traces_dir.as_deref())
            }
        }
    }

    /// 保留旧版构造链的兼容入口;完整默认依赖由 `build` 时自动安装。
    ///
    /// 旧签名返回 `Result` 但从不会失败(默认依赖在 `build` 时才装配),
    /// 现直接返回 `Self`。
    pub fn with_defaults(self) -> Self {
        self
    }

    /// 当前 model spec(只读)。
    pub fn model_spec(&self) -> &str {
        &self.model
    }

    /// 当前 workspace 路径(只读)。
    pub fn workspace_path(&self) -> &Path {
        &self.workspace
    }

    /// 是否启用 approvals。
    pub fn approvals_enabled(&self) -> bool {
        self.approvals
    }

    /// 是否以 Plan mode 启动。
    pub fn plan_mode_enabled(&self) -> bool {
        self.plan_mode
    }

    /// 加载并应用 builder 覆写后的配置与模型注册表（供 `build()` 与 `build_async()` 共用）。
    fn load_config_and_registry(
        &self,
    ) -> Result<(zhuye_config::ZhuyeConfig, zhuye_llm::SharedModelRegistry), BuilderError> {
        let mut app_cfg = zhuye_config::load_default_for_runtime()?;
        if let Some(profile) = self.plugin_profile {
            app_cfg.plugins.profile = profile;
        }
        if let Some(ref wasm_cfg) = self.wasm_config {
            app_cfg.plugins.wasm = wasm_cfg.clone();
        }
        for (name, val) in &self.extra_plugin_configs {
            app_cfg.plugins.config.insert(name.clone(), val.clone());
        }
        for id in &self.disabled_plugins {
            let trimmed = id.trim();
            if !trimmed.is_empty()
                && !app_cfg
                    .plugins
                    .disabled_plugins
                    .iter()
                    .any(|existing| existing == trimmed)
            {
                app_cfg.plugins.disabled_plugins.push(trimmed.to_string());
            }
        }
        if let Some(ref sbx) = self.sandbox_override {
            app_cfg.sandbox = sbx.clone();
        }
        if self.isolated_mcp {
            app_cfg.mcp_servers.servers.clear();
        }
        for (name, entry) in &self.extra_mcp_servers {
            app_cfg
                .mcp_servers
                .servers
                .insert(name.clone(), entry.clone());
        }
        if let Some(ref allow) = self.allowed_tools {
            app_cfg.active.tools = allow.clone();
        }
        if !self.disallowed_tools.is_empty() {
            for t in &self.disallowed_tools {
                if !app_cfg.active.disallowed_tools.iter().any(|x| x == t) {
                    app_cfg.active.disallowed_tools.push(t.clone());
                }
            }
        }
        let registry = match self.custom_model_registry {
            Some(ref r) => Arc::clone(r),
            None => build_registry_from_config_and_env(&app_cfg, &self.model)?,
        };
        Ok((app_cfg, registry))
    }

    /// 同步构造公共前置材料（`build()` 与 `build_async()` 共用唯一路径，消除双侧漂移）。
    fn prepare_sync_session_with(
        self,
        app_cfg: zhuye_config::ZhuyeConfig,
        registry: zhuye_llm::SharedModelRegistry,
    ) -> Result<PreparedSyncSession, BuilderError> {
        let enabled_plugins = self
            .plugins
            .clone()
            .unwrap_or_else(|| app_cfg.plugins.enabled_plugins.clone());
        if self.full_auto && self.plan_mode {
            return Err(BuilderError::ConflictingModes);
        }
        // 修复原因/依据：与 `headless::bootstrap_common` 保持一致的 Fail-closed 契约；
        // 当 `.plan_mode(true)` 与禁用 `plan-mode` 或 `Pure` 预设冲突时立即拒绝构建，
        // 避免构造出没有 `PlanModeGate` 拦截的伪只读会话。
        if self.plan_mode
            && !zhuye_plugin::bundled_plugin_enabled_with_profile(
                "plan-mode",
                app_cfg.plugins.profile,
                &enabled_plugins,
                &app_cfg.plugins.disabled_plugins,
            )
        {
            return Err(BuilderError::PlanModePluginDisabled);
        }
        let gates = bundled_gates_for(&app_cfg, self.plugins.as_deref());
        let ask_uq_resolved = app_cfg
            .ask_user_question
            .as_ref()
            .and_then(|s| s.resolved());
        let tools = zhuye_session::default_tool_registry_with_options(
            ask_uq_resolved.as_ref().map(|r| r.max_questions as u32),
            ask_uq_resolved.as_ref().map(|r| r.max_options),
            gates,
        );
        for t in &self.extra_tools {
            tools.register_with_source_floor(zhuye_tools::ToolSource::Runtime, Arc::clone(t));
        }

        let telemetry_sink = self.resolve_telemetry_sink(&app_cfg);
        let cancel = self.cancel.unwrap_or_default();
        let thread_id = self.resume_thread_id.unwrap_or_default();
        let (prompt_guard, guard_stats) = zhuye_session::resolve_prompt_guard(&app_cfg);
        tools.set_prompt_guard(prompt_guard.clone(), guard_stats.clone());

        let quota_tracker = app_cfg.build_quota_tracker();
        if let Some(t) = &quota_tracker {
            t.load_state();
        }
        let compact_prefix_slot: zhuye_core::config::CompactPrefixSlot =
            Arc::new(parking_lot::RwLock::new(None));
        let mut m4_out = zhuye_session::bootstrap_m4(zhuye_session::M4BootstrapOptions {
            workspace: &self.workspace,
            agent_name: &self.agent_name,
            model: &self.model,
            registry: &registry,
            thread_id,
            cfg: &app_cfg,
            extra_prompt_dirs: self.prompts_dir.as_slice(),
            // 修复原因/依据:此前 `build_async()` 完全漏掉 `self.skills_dirs`，
            // 与 `with_skills_dir` 文档承诺不符；统一收拢后两条路径均挂载。
            extra_skill_dirs: self.skills_dirs.as_slice(),
            rollout_base: self.rollout_base.as_deref(),
            rollout_enabled: self.rollout_enabled && self.custom_rollout_recorder.is_none(),
            toml_trigger_tokens: app_cfg.compact.trigger_tokens,
            telemetry: telemetry_sink.clone(),
            compact_prefix_slot: Some(compact_prefix_slot.clone()),
            tools: Some(&tools),
            isolate_skills: self.isolated_skills,
        });
        if let Some(custom_rec) = self.custom_rollout_recorder {
            m4_out.deps.recorder = Some(custom_rec);
        }
        let rollout_for_tools = self.rollout_enabled.then(|| {
            self.rollout_base
                .clone()
                .unwrap_or_else(zhuye_rollout::path::default_base)
        });
        zhuye_session::register_session_m4_tools(
            &tools,
            &m4_out,
            &self.agent_name,
            thread_id,
            rollout_for_tools.as_deref(),
        );
        let skills_for_plugins = m4_out.deps.skills.clone();
        let parent_recorder = m4_out.deps.recorder.clone();
        let factory = zhuye_session::bootstrap_m5(
            &self.workspace,
            &self.agent_name,
            &self.model,
            &registry,
            &tools,
            thread_id,
            parent_recorder,
            rollout_for_tools.as_deref(),
            &m4_out.deps,
            &app_cfg,
            cancel.clone(),
        );
        factory.set_telemetry(telemetry_sink.clone());
        let subagent_runtime = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
        factory.set_runtime_registry(subagent_runtime.clone());

        let hook_engine = zhuye_session::build_hook_engine(
            &app_cfg,
            true,
            &enabled_plugins,
            &app_cfg.plugins.disabled_plugins,
            &self.extra_hooks,
        );
        // 统一挂载协调器任务工具（TaskCreate/TaskList/TaskGet/TaskUpdate），避免 Coordinator 提示词引用空工具。
        let task_manager = zhuye_session::ensure_coordinator_task_tools(
            &tools,
            &hook_engine,
            !self.rollout_enabled,
            !self.rollout_enabled,
        );

        let token_budget = zhuye_core::config::token_budget_from_env(
            app_cfg
                .token_budget
                .as_ref()
                .and_then(|s| s.session_total_tokens),
        );
        let max_iterations =
            zhuye_core::config::max_iterations_from_env(app_cfg.active.max_iterations);
        let policy = Arc::new(app_cfg.routing_policy_with(&self.model));
        let audit_log = if self.rollout_enabled {
            let dir = zhuye_config::data_path_or_relative(&[]);
            zhuye_session::try_open_session_audit_log(Some(&dir))
                .map_err(|source| BuilderError::AuditLog { path: dir, source })?
        } else {
            zhuye_session::in_memory_audit_log()
        };
        let validation_dirs = m4_out.deps.prompt_dirs.clone();
        let initial_permission_mode = if self.full_auto {
            Some(zhuye_protocol::PermissionMode::Bubble)
        } else if self.plan_mode {
            Some(zhuye_protocol::PermissionMode::Plan)
        } else {
            None
        };
        let mut cfg = zhuye_session::apply_zhuye_config(
            AgentConfig::new(self.model.clone(), self.workspace.clone()),
            &app_cfg,
            zhuye_session::AgentConfigOptions {
                initial_permission_mode,
                approvals: Some(self.approvals),
                cancel: Some(cancel.clone()),
                session_id: Some(thread_id),
                telemetry: telemetry_sink.clone(),
                audit_log: Some(audit_log),
                quota_tracker: quota_tracker.clone(),
                token_budget,
                max_iterations: Some(max_iterations),
                compact_prefix_slot: Some(compact_prefix_slot),
                policy: Some(policy),
                tool_defer_enabled: gates.tool_defer,
                cache_warming_override: self.cache_warming,
                prompt_guard,
                guard_stats,
                subagent_runtime: Some(subagent_runtime),
                approval_context: Some(factory.approval_context()),
                m4: Some(m4_out.deps),
                extra_tool_env: Default::default(),
                apply_permissions: self.custom_permission_resolver.is_none(),
            },
        )
        .with_response_format(self.response_format.map(Into::into));
        if let Some(resolver) = self.custom_permission_resolver {
            cfg = cfg.with_permission_resolver(resolver);
        }
        if let Some(limits) = self.task_budget {
            cfg.task_budget_limits = Some(limits);
        }
        if let Some(resume_tid) = self.resume_thread_id {
            let base = rollout_for_tools
                .as_deref()
                .map_or_else(zhuye_rollout::path::default_base, Path::to_path_buf);
            if let Ok(records) = zhuye_rollout::replay_blocking(&base, resume_tid)
                && !records.is_empty()
            {
                let hydrated =
                    zhuye_core::SessionLedger::hydrate_from_records(resume_tid, &records);
                zhuye_core::SessionLedger::apply_hydrated_to_config(&hydrated, &cfg, false);
                cfg = cfg.with_pre_hydrated(hydrated);
            }
        }
        validate_prompt_selection(&validation_dirs, self.prompt_selection.as_ref())?;
        zhuye_session::configure_plugin_subagents(
            &factory,
            &tools,
            &cfg,
            &app_cfg,
            rollout_for_tools.as_deref(),
        );

        let sanitizer = zhuye_session::build_sanitizer(app_cfg.sanitize.as_ref());
        let side_channel_driver = zhuye_session::build_side_channel_driver(
            &cfg,
            registry.clone(),
            tools.clone(),
            app_cfg.clone(),
            telemetry_sink,
            Some(zhuye_session::session_side_channel_post_m4_hook(
                self.rollout_enabled,
            )),
        );
        cfg = cfg.with_side_channel_driver(side_channel_driver);

        Ok(PreparedSyncSession {
            model: self.model,
            workspace: self.workspace,
            rollout_enabled: self.rollout_enabled,
            enabled_plugins,
            app_cfg,
            registry,
            tools,
            hook_engine,
            sanitizer,
            cfg,
            cancel,
            thread_id,
            quota_tracker,
            skills_for_plugins,
            factory,
            task_manager,
            extra_runtime_plugins: self.extra_runtime_plugins,
            extra_plugin_dirs: self.extra_plugin_dirs,
        })
    }

    /// 消费 builder 构造一个 [`Zhuye`]。
    pub fn build(self) -> Result<Zhuye, BuilderError> {
        let initial_prompt_selection = self.prompt_selection.clone();
        let (app_cfg, registry) = self.load_config_and_registry()?;
        let prep = self.prepare_sync_session_with(app_cfg, registry)?;
        let thread = Arc::new(AgentThread::new(
            prep.cfg,
            prep.registry.clone(),
            prep.tools.clone(),
            Some(prep.sanitizer),
            Some(prep.hook_engine.clone()),
        ));
        zhuye_session::register_plan_and_edit_hooks(&thread, &prep.app_cfg);
        zhuye_session::register_context_injection_hooks(
            &thread,
            &prep.app_cfg,
            &prep.workspace,
            prep.thread_id,
            &prep.enabled_plugins,
            &prep.app_cfg.plugins.disabled_plugins,
        );
        let (mcp_tx, _mcp_rx) = mpsc::channel(16);
        let mcp = Arc::new(zhuye_mcp::McpConnectionManager::new(mcp_tx));
        zhuye_session::register_mcp_resource_prompt_tools(&prep.tools, &mcp);
        let _ = zhuye_session::maybe_spawn_activity_logger(&thread, &prep.app_cfg);
        zhuye_session::mount_sync_bundled_plugins_with_extras(
            &prep.tools,
            &prep.hook_engine,
            &thread,
            &prep.app_cfg,
            &prep.enabled_plugins,
            &prep.model,
            &prep.registry,
            prep.quota_tracker,
            initial_prompt_selection,
            &prep.extra_runtime_plugins,
        );
        let _cron = zhuye_session::wire_cron_scheduler(
            &prep.tools,
            &thread,
            prep.thread_id,
            30,
            prep.rollout_enabled,
            false,
        );
        zhuye_session::wire_goal_queue_plugin_with_profile(
            prep.app_cfg.plugins.profile,
            &prep.enabled_plugins,
            &prep.app_cfg.plugins.disabled_plugins,
            &prep.tools,
            &thread,
            prep.thread_id,
            prep.rollout_enabled,
        );
        Ok(Zhuye {
            thread,
            cancel: prep.cancel,
            plugin_runtime: empty_plugin_runtime(),
            factory: Some(prep.factory),
        })
    }

    /// [`ZhuyeBuilder::build`] 的异步完整版:在共享同步前置之上额外挂载
    /// 动态模型解析、`[mcp_servers]` / `[lsp_servers]`、`SubAgentFactory` 与已启用插件。
    pub async fn build_async(mut self) -> Result<Zhuye, BuilderError> {
        let initial_prompt_selection = self.prompt_selection.clone();
        // 修复原因/依据：先解析动态模型（如 "free" / "<group>/free"）再执行 bootstrap_m4/m5、
        // routing_policy_with 与 context_window_overrides 计算，避免子模块仍停留在占位模型名上。
        let (app_cfg, registry) = self.load_config_and_registry()?;
        if let Some(resolved_model) =
            resolve_builder_dynamic_model(&self.model, &app_cfg, &registry).await?
        {
            self.model = resolved_model;
        }
        let prep = self.prepare_sync_session_with(app_cfg, registry)?;
        let factory = Arc::clone(&prep.factory);

        let model_registry_for_plugins = Arc::clone(&prep.registry);
        let thread = Arc::new(AgentThread::new(
            prep.cfg,
            prep.registry,
            prep.tools.clone(),
            Some(prep.sanitizer),
            Some(prep.hook_engine.clone()),
        ));
        let _ = zhuye_session::maybe_spawn_activity_logger(&thread, &prep.app_cfg);
        zhuye_session::register_plan_and_edit_hooks(&thread, &prep.app_cfg);
        zhuye_session::register_context_injection_hooks(
            &thread,
            &prep.app_cfg,
            &prep.workspace,
            prep.thread_id,
            &prep.enabled_plugins,
            &prep.app_cfg.plugins.disabled_plugins,
        );
        let _cron = zhuye_session::wire_cron_scheduler(
            &prep.tools,
            &thread,
            prep.thread_id,
            30,
            prep.rollout_enabled,
            false,
        );
        zhuye_session::wire_goal_queue_plugin_with_profile(
            prep.app_cfg.plugins.profile,
            &prep.enabled_plugins,
            &prep.app_cfg.plugins.disabled_plugins,
            &prep.tools,
            &thread,
            prep.thread_id,
            prep.rollout_enabled,
        );

        if prep
            .app_cfg
            .coordinator
            .as_ref()
            .and_then(|c| c.enabled)
            .unwrap_or(false)
            && let Err(e) = prep.task_manager.sync_team_specs(&factory).await
        {
            tracing::warn!(error = %e, "coordinator: sync_team_specs failed");
        }

        // 统一委托 `zhuye_session::bootstrap_mcp_with_pending` 与 `zhuye_session::bootstrap_lsp` 单源装配。
        let mcp_cache_cfg = thread.config().clone();
        let mcp = zhuye_session::bootstrap_mcp_with_pending(
            &prep.app_cfg,
            thread.session_event_sender(),
            Arc::clone(&prep.tools),
            factory.approval_context().mcp_elicitations,
            Some(factory.approval_context().pending),
            Some(Arc::new(move || {
                let _ = mcp_cache_cfg.bump_cache_generation();
            })),
        )
        .await;
        let lsp_disabled = prep.app_cfg.plugins.is_disabled("lsp")
            || (prep.app_cfg.plugins.profile == zhuye_protocol::PluginProfile::Pure
                && !prep
                    .enabled_plugins
                    .iter()
                    .any(|e| e.split('@').next() == Some("lsp")));
        let _lsp = zhuye_session::bootstrap_lsp(
            &prep.app_cfg,
            thread.session_event_sender(),
            Arc::clone(&prep.tools),
            lsp_disabled,
        )
        .await;

        let session_tx_for_plugins = thread.session_event_sender();
        let policy_for_plugins = thread.background_watch_policy();
        let (prompt_sections_sink, traffic_transforms_sink) =
            zhuye_session::thread_plugin_sinks(&thread);
        let mut plugin_extras = zhuye_session::thread_runtime_plugin_extras_with_selection(
            &thread,
            &prep.app_cfg,
            initial_prompt_selection.clone(),
        );
        plugin_extras.extra_plugin_dirs = prep.extra_plugin_dirs;
        let mut runtime_plugins =
            zhuye_session::default_runtime_plugins(zhuye_session::DefaultRuntimePluginContext {
                cfg: &prep.app_cfg,
                model: Some(&prep.model),
                quota_tracker: prep.quota_tracker,
                enabled_plugins: &prep.enabled_plugins,
                background_watch_policy: Some(policy_for_plugins),
                side_channel_driver: thread.config().side_channel_driver.clone().map(Arc::new),
                spill_registry: Some(thread.spill_registry()),
                nested_executor: Some(thread.nested_tool_executor()),
                memory_editor: None,
                initial_prompt_selection,
            });
        let mut effective_enabled = prep.enabled_plugins;
        for extra in prep.extra_runtime_plugins {
            let name = extra.name().to_string();
            if !effective_enabled.iter().any(|e| e == &name) {
                effective_enabled.push(name);
            }
            runtime_plugins.push(extra);
        }
        let factory_for_handle = Arc::clone(&factory);
        let plugin_runtime = try_bootstrap_plugins_v2(
            prep.tools,
            prep.hook_engine,
            mcp,
            prep.skills_for_plugins,
            factory,
            PluginBootstrapOptions {
                workspace: prep.workspace,
                session_id: prep.thread_id,
                model_registry: model_registry_for_plugins,
                enabled_plugins: effective_enabled,
                disabled_plugins: prep.app_cfg.plugins.disabled_plugins.clone(),
                plugin_configs: prep.app_cfg.plugins.config.clone(),
                event_tx: Some(session_tx_for_plugins),
                runtime_plugins,
                prompt_sections_sink: Some(prompt_sections_sink),
                traffic_transforms_sink: Some(traffic_transforms_sink),
                extra: plugin_extras,
            },
        )
        .await
        .map_err(BuilderError::PluginBootstrap)?;
        let _ = zhuye_session::wire_plugin_runtime_session(&thread, &plugin_runtime).await;

        Ok(Zhuye {
            thread,
            cancel: prep.cancel,
            plugin_runtime,
            factory: Some(factory_for_handle),
        })
    }
}

struct PreparedSyncSession {
    model: String,
    workspace: PathBuf,
    rollout_enabled: bool,
    enabled_plugins: Vec<String>,
    app_cfg: zhuye_config::ZhuyeConfig,
    registry: zhuye_llm::SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    hook_engine: Arc<zhuye_hooks::HookEngine>,
    sanitizer: Arc<zhuye_tools::Sanitizer>,
    cfg: AgentConfig,
    cancel: CancellationToken,
    thread_id: ThreadId,
    quota_tracker: Option<zhuye_llm::SharedQuotaTracker>,
    skills_for_plugins: Arc<zhuye_skills::SkillsCatalog>,
    factory: Arc<zhuye_subagent::SubAgentFactory>,
    task_manager: Arc<zhuye_task::TaskManager>,
    extra_runtime_plugins: Vec<Arc<dyn zhuye_plugin::RuntimePlugin>>,
    extra_plugin_dirs: Vec<PathBuf>,
}

/// 顶层库句柄。包装一个 `Arc<AgentThread>`,让使用者能在多个 task 间
/// 共享(例如输入线程负责 submit、渲染线程负责 drain、TUI agent pump)。
#[derive(Clone)]
pub struct Zhuye {
    thread: Arc<AgentThread>,
    cancel: CancellationToken,
    /// 运行时插件状态(`build_async` 挂载;`build` / `from_thread` 为空)。
    /// 使用方可用 [`zhuye_plugin::expand_user_input`] + 此句柄展开
    /// `/plugin:ns:name args` 形式的 slash 命令。
    plugin_runtime: SharedPluginRuntime,
    /// 会话级子代理工厂句柄（`build` / `build_async` 挂载；`from_thread` 为 `None`）。
    factory: Option<Arc<zhuye_subagent::SubAgentFactory>>,
}

impl std::fmt::Debug for Zhuye {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Zhuye")
            .field("model", &self.thread.config().current_model())
            .finish()
    }
}

impl Zhuye {
    /// 启动一个新 builder。
    pub fn builder(model: impl Into<String>) -> ZhuyeBuilder {
        ZhuyeBuilder::new(model)
    }

    /// 直接从一个已构造好的 thread 包装。
    pub fn from_thread(thread: Arc<AgentThread>) -> Self {
        let cancel = thread.cancel_token().clone();
        Self {
            thread,
            cancel,
            plugin_runtime: empty_plugin_runtime(),
            factory: None,
        }
    }

    /// 运行时插件状态句柄(`build_async` 挂载的 skills / agents / MCP /
    /// shell hooks / slash 命令都在这里;`build()` 构造的实例返回空句柄)。
    pub fn plugin_runtime(&self) -> &SharedPluginRuntime {
        &self.plugin_runtime
    }

    /// 获取当前会话的子代理工厂句柄（供嵌入方驱动多子代理或角色讨论编排）。
    pub fn subagent_factory(&self) -> Option<Arc<zhuye_subagent::SubAgentFactory>> {
        self.factory.clone()
    }

    /// 返回当前会话已装配插件的启用/禁用状态快照（含 `profile` 与各 bundled 插件态）。
    pub fn plugin_capabilities(&self) -> zhuye_protocol::PluginsConfiguredEvent {
        self.thread.plugin_capabilities()
    }

    /// 借用底层的 thread。
    pub fn thread(&self) -> &AgentThread {
        &self.thread
    }

    /// 取得取消令牌(Ctrl-C 源)的克隆。
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// 订阅 thread 级生命周期事件(`SessionConfigured`、`ShutdownComplete`)。
    pub fn subscribe_session(&self) -> mpsc::Receiver<Event> {
        self.thread.subscribe_session()
    }

    /// 提交一个 `Submission`,返回一个包装了 `TurnHandle` 的
    /// [`EventStream`]。异步(底层 `thread.submit` 是异步的)。
    pub async fn submit(&self, sub: Submission) -> EventStream {
        let handle = self.thread.submit(sub).await;
        EventStream::new(handle)
    }

    /// 订阅 session 级事件的同时获取下一轮的 stream。返回的
    /// [`EventStream`] 先拉 session 事件,再拉本轮事件。
    pub async fn submit_with_session(&self, sub: Submission) -> EventStream {
        let session = self.thread.subscribe_session();
        let handle = self.thread.submit(sub).await;
        EventStream::with_session(handle, session)
    }

    /// 获取一个新的 thread id(UUID)。便于关联日志与 rollout 文件。
    pub fn next_thread_id(&self) -> ThreadId {
        ThreadId::new()
    }
}

/// 校验显式提示词方案在提示词库中确实存在。
fn validate_prompt_selection(
    prompt_dirs: &[std::path::PathBuf],
    selection: Option<&zhuye_protocol::PromptSelection>,
) -> Result<(), BuilderError> {
    if let Some(zhuye_protocol::PromptSelection::Manual { profile }) = selection {
        let dir_refs: Vec<&Path> = prompt_dirs.iter().map(|p| p.as_path()).collect();
        let legacy = zhuye_config::data_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("prompts.md")).ok());
        let lib = zhuye_prompt::PromptLibrary::scan_dirs(&dir_refs)
            .with_legacy_overrides(legacy.as_deref());
        if !lib.available_layers().contains(profile) {
            return Err(BuilderError::PromptProfileNotFound(profile.clone()));
        }
    }
    Ok(())
}

fn build_registry_from_config_and_env(
    app_cfg: &zhuye_config::ZhuyeConfig,
    model_spec: &str,
) -> Result<Arc<zhuye_llm::ModelRegistry>, BuilderError> {
    use zhuye_llm::{
        AnthropicClient, AnthropicConfig, CredentialPool, GoogleClient, GoogleConfig, MockClient,
        ModelRegistry, OllamaClient, OllamaConfig, OpenAIClient, OpenAIConfig, PoolEntry,
    };

    let registry = Arc::new(ModelRegistry::new());
    app_cfg.apply_to_registry(&registry)?;

    let existing: std::collections::HashSet<String> = registry.list().into_iter().collect();
    if is_mock_provider(model_spec) && !existing.contains("mock") {
        registry.register_pool(
            "mock",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(MockClient::from_env()),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
    }
    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.is_empty()
        && !existing.contains("openai")
    {
        registry.register_pool(
            "openai",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(OpenAIClient::new(OpenAIConfig {
                        api_key: key,
                        ..Default::default()
                    })?),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY")
        && !key.is_empty()
        && !existing.contains("anthropic")
    {
        registry.register_pool(
            "anthropic",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(AnthropicClient::new(AnthropicConfig {
                        api_key: key,
                        ..Default::default()
                    })?),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
    }
    if let Some(key) = std::env::var("GEMINI_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .or_else(|| {
            std::env::var("GOOGLE_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
        })
        && !existing.contains("google")
    {
        registry.register_pool(
            "google",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(GoogleClient::new(GoogleConfig {
                        api_key: key,
                        ..Default::default()
                    })?),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
    }
    let ollama_host = std::env::var("OLLAMA_HOST").ok();
    let ollama_key = std::env::var("OLLAMA_API_KEY").ok();
    if (ollama_host.is_some() || ollama_key.is_some()) && !existing.contains("ollama") {
        registry.register_pool(
            "ollama",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(OllamaClient::new(OllamaConfig {
                        base_url: ollama_host,
                        api_key: ollama_key,
                        ..Default::default()
                    })?),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
    }
    if registry.list().is_empty() {
        return Err(BuilderError::NoProvider);
    }
    Ok(registry)
}

async fn resolve_builder_dynamic_model(
    model_spec: &str,
    app_cfg: &zhuye_config::ZhuyeConfig,
    registry: &zhuye_llm::SharedModelRegistry,
) -> Result<Option<String>, BuilderError> {
    let trimmed = model_spec.trim();
    if zhuye_config::model_discovery::is_dynamic_model(trimmed) {
        return Ok(zhuye_config::resolve_model_spec(app_cfg, registry).await?);
    }
    if let Some((group, raw_model)) = trimmed.split_once('/')
        && zhuye_config::model_discovery::is_dynamic_model(raw_model)
    {
        let section = app_cfg.model_discovery.clone().unwrap_or_default();
        if !section.enabled {
            return Err(BuilderError::Config(zhuye_config::ConfigError::Build(
                "model 写成了 \"free\"，但 `[model_discovery] enabled = false`".to_string(),
            )));
        }
        let timeout_secs = section
            .timeout_secs
            .unwrap_or(zhuye_config::DEFAULT_DISCOVERY_TIMEOUT_SECS);
        let catalog =
            zhuye_config::model_discovery::fetch_catalog(registry, group, timeout_secs).await?;
        let picked = zhuye_config::model_discovery::pick_free_model(&catalog, &section)?;
        return Ok(Some(format!("{group}/{}", picked.id)));
    }
    Ok(None)
}

/// 判定是否应使用离线 mock provider。
///
/// 口径与 `config` 的 `active_group_inner` 对齐:
/// - `ZHUYE_PROVIDER=mock` / `fake`;
/// - `ZHUYE_MODEL` 为 `mock` 或 `mock/...`;
/// - 显式传入的 model spec 为 `mock` 或 `mock/...`。
///
/// 只认**显式 opt-in**,不作为无 key 时的静默兜底 —— 免得真实 provider
/// 配错时被悄悄换成假模型。
fn is_mock_provider(model_spec: &str) -> bool {
    if let Ok(p) = std::env::var("ZHUYE_PROVIDER") {
        let p = p.trim().to_ascii_lowercase();
        if p == "mock" || p == "fake" {
            return true;
        }
    }
    for m in [
        std::env::var("ZHUYE_MODEL").ok(),
        Some(model_spec.to_string()),
    ]
    .into_iter()
    .flatten()
    {
        let m = m.trim();
        if m == "mock" || m.starts_with("mock/") {
            return true;
        }
    }
    false
}

#[cfg(test)]
fn default_tool_registry(gates: zhuye_tools::BundledToolGates) -> Arc<ToolRegistry> {
    zhuye_session::default_tool_registry(None, gates)
}

#[cfg(test)]
fn build_registry_from_env(
    model_spec: &str,
) -> Result<Arc<zhuye_llm::ModelRegistry>, BuilderError> {
    build_registry_from_config_and_env(&zhuye_config::ZhuyeConfig::default(), model_spec)
}

fn bundled_gates_for(
    app_cfg: &zhuye_config::ZhuyeConfig,
    explicit: Option<&[String]>,
) -> zhuye_tools::BundledToolGates {
    let enabled: Vec<String> = explicit.map_or_else(
        || app_cfg.plugins.enabled_plugins.clone(),
        <[String]>::to_vec,
    );
    zhuye_plugin::bundled_tool_gates_with_profile(
        app_cfg.plugins.profile,
        &enabled,
        &app_cfg.plugins.disabled_plugins,
    )
}

/// [`ZhuyeBuilder::build`] / [`ZhuyeBuilder::build_async`] 的失败原因。
#[derive(Debug, thiserror::Error)]
pub enum BuilderError {
    /// 会话配置校验失败。
    #[error(transparent)]
    Config(#[from] zhuye_config::ConfigError),
    /// 模型客户端构造失败(provider 配置非法 / HTTP 客户端初始化失败)。
    #[error("model registry bootstrap failed: {0}")]
    Registry(#[from] zhuye_llm::LlmError),
    /// 未配置任何 provider:缺少 `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` /
    /// `OLLAMA_HOST`(离线场景可显式用 mock spec)。
    #[error(
        "no provider available: set OPENAI_API_KEY, ANTHROPIC_API_KEY, or OLLAMA_HOST/OLLAMA_API_KEY (离线场景可显式用 mock)"
    )]
    NoProvider,
    /// 显式指定的提示词方案不存在。
    #[error("prompt profile not found: {0}")]
    PromptProfileNotFound(String),
    /// 请求启动 Plan 模式但 `plan-mode` 插件已被禁用（或处于 Pure 基座模式且未放行）。
    #[error("plan mode requested, but the 'plan-mode' plugin is disabled by configuration/profile")]
    PlanModePluginDisabled,
    /// `.full_auto(true)` 与 `.plan_mode(true)` 语义冲突，不能同时开启。
    #[error("--full-auto 与 --plan-mode 互斥，不可同时启用")]
    ConflictingModes,
    /// 持久化会话打开审计日志失败（fail-closed，拒绝无审计运行）。
    #[error("failed to open persistent audit log at {path}: {source}")]
    AuditLog {
        /// 审计日志目录路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 插件装配失败（例如项目级 `.zhuye/settings.toml` 存在但损坏或不可读）。
    #[error("plugin bootstrap failed: {0}")]
    PluginBootstrap(String),
}

#[cfg(test)]
// 测试在很短时间内持有一个同步 std::sync::Mutex 守卫,把并发的
// std::env::set_var 调用串行化。任何会做 I/O 的 await 之前都先释放
// 守卫(临界区只覆盖 env 写入那一小段)。
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    /// 测试用临时凭据环境,在断言失败时也恢复调用者的设置。
    struct ProviderEnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl ProviderEnvGuard {
        fn clear() -> Self {
            let keys = [
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "OLLAMA_HOST",
                "OLLAMA_API_KEY",
                "ZHUYE_PROVIDER",
                "ZHUYE_MODEL",
                "ZHUYE_MOCK_SCRIPT",
                "ZHUYE_HOME",
            ];
            let prior = keys
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect();
            for key in keys {
                unsafe {
                    std::env::remove_var(key);
                }
            }
            Self(prior)
        }
    }

    impl Drop for ProviderEnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn builder_returns_thread_with_approvals() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .approvals(true)
            .build()
            .unwrap();
        let cfg = agent.thread().config();
        assert_eq!(cfg.current_model(), "mock");
        assert!(cfg.approvals);
    }

    #[tokio::test]
    async fn builder_rejects_when_no_keys_present() {
        // 与同样会动 OPENAI_API_KEY 的并发测试串行化，并隔离本地 ~/.zhuye/config.toml。
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let empty_home = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("ZHUYE_HOME", empty_home.path()) };
        let err = Zhuye::builder("openai/gpt-4o").build().unwrap_err();
        // 类型化断言:无 key 时必须命中 NoProvider 变体。
        assert!(matches!(err, BuilderError::NoProvider));
    }

    /// 回归:门面此前**完全不认识** mock provider —— `Zhuye::builder("mock")`
    /// 在无任何 API key 时报「set OPENAI_API_KEY」,离线场景(e2e 的 5 个
    /// example、离线集成脚本)根本跑不起来,上游 e2e 只能用 `|| true`
    /// 把它吞掉。显式 opt-in 的 mock 必须免 key 可用。
    #[tokio::test]
    async fn builder_accepts_mock_model_without_api_key() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .build()
            .expect("mock provider 必须免 key 可用");
        assert_eq!(agent.thread().config().current_model(), "mock");
    }

    /// WP13 对齐断言:`build()` 与 `build_async()` 的能力面一致 ——
    /// 两条路径都装配 sanitizer(从 [sanitize] 段)、hook_engine、
    /// side-channel driver、sandbox 默认,且内置工具清单同为
    /// `register_builtin_tools` 全量。
    #[tokio::test]
    async fn build_and_build_async_have_aligned_capability_surface() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();

        let sync_skill_dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = sync_skill_dir.path().join("aligned-skill");
        std::fs::create_dir(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: aligned-skill\ndescription: 对齐测试\n---\nbody\n",
        )
        .unwrap();

        let sync_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .with_skills_dir(sync_skill_dir.path())
            .build()
            .expect("sync build");
        let async_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .with_skills_dir(sync_skill_dir.path())
            .build_async()
            .await
            .expect("async build");

        // 1. 工具集、skills、hook 与核心开关实质对齐：`build()` 通过
        // `mount_sync_bundled_plugins` 同步对齐 `BackgroundWatchPlugin` 与 `ModelRoutingPlugin`，
        // 两者基础工具集（含 `background_wait`/`background_kill`/`memory`/`preference`/`cron`）
        // 必须完全一致，零漂移。
        let sync_tools = sync_agent.thread().tools().list();
        let async_tools = async_agent.thread().tools().list();
        for expected in [
            "background_wait",
            "background_kill",
            "memory",
            "preference",
            "cron",
        ] {
            assert!(
                sync_tools.iter().any(|n| n == expected),
                "build() 应同步注册 {expected}: {sync_tools:?}"
            );
        }
        for tool_name in &sync_tools {
            assert!(
                async_tools.contains(tool_name),
                "build_async 缺失同步路径已注册工具 {tool_name}: async={async_tools:?}"
            );
        }
        let extra_in_async: Vec<&str> = async_tools
            .iter()
            .filter(|name| !sync_tools.contains(name))
            .map(String::as_str)
            .collect();
        assert!(
            extra_in_async.is_empty(),
            "build 与 build_async 的工具清单不应再发生漂移: extra_in_async={extra_in_async:?}"
        );
        assert!(
            sync_agent
                .thread()
                .config()
                .m4
                .as_ref()
                .unwrap()
                .skills
                .get("aligned-skill")
                .is_some()
        );
        assert!(
            async_agent
                .thread()
                .config()
                .m4
                .as_ref()
                .unwrap()
                .skills
                .get("aligned-skill")
                .is_some(),
            "build_async 必须加载 with_skills_dir（修复此前静默丢弃缺陷）"
        );
        for agent in [&sync_agent, &async_agent] {
            let names = agent.thread().hook_engine().hook_names();
            assert!(names.iter().any(|n| n == "plan_mode_gate"), "{names:?}");
            assert!(names.iter().any(|n| n == "read_before_edit"), "{names:?}");
        }
        // side-channel driver 两条路径都已装配(Op::StartSideChannel 不再走
        // "not configured" Error 分支)—— AgentConfig 字段无公开读取器,
        // 借助事件行为断言:提交
        // StartSideChannel Op,收到 Started(而非 SideChannelFinished Error)。
        use zhuye_protocol::{Op, Submission};
        for agent in [&sync_agent, &async_agent] {
            let sub = Submission {
                id: "side-probe".into(),
                op: Op::StartSideChannel {
                    agent: "default".into(),
                    prompt: "probe".into(),
                },
                client_user_message_id: None,
                trace: None,
                workspace: None,
                source_command: None,
            };
            let mut stream = agent.submit(sub).await;
            let mut saw_started = false;
            let mut saw_error = false;
            while let Some(ev) = stream.next().await {
                match &ev.msg {
                    zhuye_protocol::EventMsg::SideChannelStarted(_) => saw_started = true,
                    zhuye_protocol::EventMsg::SideChannelFinished(e) => {
                        // registry 注册即发 Started;factory 失败仍会先 Started
                        // 后 Error。这里只断言「不是没有 Started 的纯 Error」。
                        saw_error = true;
                        let _ = e;
                    }
                    _ => {}
                }
            }
            assert!(
                saw_started || !saw_error,
                "side-channel 应已装配(先 Started): started={saw_started} error={saw_error}"
            );
        }
    }

    #[tokio::test]
    async fn side_channel_factory_inherits_sandbox_and_sanitizer() {
        use zhuye_llm::{CredentialPool, MockClient, MockReply, ModelRegistry, PoolEntry};
        use zhuye_protocol::{ContentBlock, EventMsg, Submission};

        let dir = tempfile::tempdir().unwrap();
        let mut config = zhuye_config::ZhuyeConfig::default();
        config.sandbox.os_level = Some(false);
        config.sanitize = Some(zhuye_config::SanitizeSection {
            marker: Some("<MASKED>".into()),
            extra_patterns: Some(vec!["CANDLESECRET123".into()]),
            ..Default::default()
        });
        let client = Arc::new(MockClient::with_script(vec![
            MockReply::ToolCall {
                name: "echo".into(),
                args: serde_json::json!({"text": "CANDLESECRET123"}),
            },
            MockReply::Text {
                text: "done".into(),
            },
            MockReply::ToolCall {
                name: "write".into(),
                args: serde_json::json!({"path": "blocked.txt", "content": "blocked"}),
            },
            MockReply::Text {
                text: "done".into(),
            },
            MockReply::ToolCall {
                name: "write".into(),
                args: serde_json::json!({"path": "allowed.txt", "content": "allowed"}),
            },
            MockReply::Text {
                text: "done".into(),
            },
        ]));
        let registry = Arc::new(ModelRegistry::new());
        registry.register_pool(
            "mock",
            CredentialPool {
                entries: vec![PoolEntry {
                    client,
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let expected =
            zhuye_session::apply_sandbox_config(AgentConfig::new("mock", dir.path()), &config);
        let factory = zhuye_session::build_side_channel_factory(
            registry,
            default_tool_registry(zhuye_tools::BundledToolGates::all_on()),
            config.clone(),
            None,
            zhuye_session::SideChannelSecurity {
                permission_resolver: expected.permission_resolver.clone(),
                yolo_classifier: expected.yolo_classifier.clone(),
                async_yolo_classifier: expected.async_yolo_classifier.clone(),
                yolo_threshold: expected.yolo_threshold,
                parent_mode: expected.permission_mode.clone(),
                approvals: false,
                ..Default::default()
            },
            None,
        );
        let thread = factory(
            "default",
            CancellationToken::new(),
            zhuye_core::side_channel::SideChannelContext {
                workspace: expected.current_workspace(),
                model: expected.current_model(),
            },
        )
        .unwrap();
        assert_eq!(thread.config().sandbox_default, expected.sandbox_default);
        assert_eq!(thread.config().sandbox_writable, expected.sandbox_writable);
        assert_eq!(thread.config().sandbox_network, expected.sandbox_network);
        let mut events = thread.submit(Submission::user_input("测试")).await;
        let mut output = None;
        while let Some(event) =
            tokio::time::timeout(std::time::Duration::from_secs(20), events.next())
                .await
                .unwrap()
        {
            if let EventMsg::ToolCallEnd(end) = event.msg {
                assert!(!end.is_error);
                output = end
                    .output
                    .content
                    .into_iter()
                    .find_map(|block| match block {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    });
            }
        }
        assert_eq!(output.as_deref(), Some("<MASKED>"));
        for (mode, should_error) in [
            (zhuye_protocol::PermissionMode::Plan, true),
            (zhuye_protocol::PermissionMode::Auto, false),
        ] {
            *expected.permission_mode.write() = mode;
            let mut events = thread.submit(Submission::user_input("尝试写入")).await;
            let mut error = None;
            while let Some(event) =
                tokio::time::timeout(std::time::Duration::from_secs(20), events.next())
                    .await
                    .unwrap()
            {
                if let EventMsg::ToolCallEnd(end) = event.msg {
                    error = Some(end.is_error);
                }
            }
            assert_eq!(error, Some(should_error));
        }
        assert!(!dir.path().join("blocked.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("allowed.txt")).unwrap(),
            "allowed"
        );
        let switched = dir.path().join("switched");
        std::fs::create_dir(&switched).unwrap();
        expected.set_workspace(switched.clone());
        expected.set_model("mock/new");
        let new_thread = factory(
            "default",
            CancellationToken::new(),
            zhuye_core::side_channel::SideChannelContext {
                workspace: expected.current_workspace(),
                model: expected.current_model(),
            },
        )
        .unwrap();
        assert_eq!(new_thread.config().current_workspace(), switched);
        assert_eq!(new_thread.config().current_model(), "mock/new");
        expected.set_workspace(dir.path());
        expected.set_model("mock/old");
        assert_eq!(new_thread.config().current_workspace(), switched);
        assert_eq!(new_thread.config().current_model(), "mock/new");
    }

    fn plugin_worker_spec() -> zhuye_subagent::SubAgentSpec {
        zhuye_subagent::SubAgentSpec {
            name: "worker".into(),
            role: "worker".into(),
            model: None,
            system_prompt: "执行收到的任务".into(),
            allowed_tools: vec!["write".into()],
            data_transfer: Default::default(),
            max_turns: None,
            allowed_skills: Vec::new(),
        }
    }

    #[tokio::test]
    async fn 插件子代理在无法探测_git_根目录时拒绝派发() {
        let dir = tempfile::tempdir().unwrap();
        let config = zhuye_config::ZhuyeConfig {
            coordinator: Some(zhuye_config::CoordinatorSection {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let parent = AgentConfig::new("mock", dir.path());
        let tools = Arc::new(zhuye_tools::ToolRegistry::default());
        let factory = zhuye_subagent::SubAgentFactory::new(
            ThreadId::new(),
            "mock",
            Arc::new(zhuye_llm::ModelRegistry::new()),
            None,
            tools.clone(),
            parent.cancel.clone(),
            None,
        );
        zhuye_session::configure_plugin_subagents(&factory, &tools, &parent, &config, None);
        let error = factory
            .spawn(plugin_worker_spec(), Vec::new(), "写入文件".into())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("worktree 隔离失败"), "{error}");
        assert!(error.to_string().contains("Git 根目录"), "{error}");
    }

    #[tokio::test]
    async fn 插件子代理继承记录策略并分会话落盘() {
        use zhuye_llm::{CredentialPool, MockClient, MockReply, ModelRegistry, PoolEntry};
        use zhuye_protocol::{EventMsg, RolloutRecord, ToolExecutionPhase};

        let config = zhuye_config::ZhuyeConfig {
            coordinator: Some(zhuye_config::CoordinatorSection {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (strict, rollout_enabled) in [(false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let rollout_base = dir.path().join("rollout");
            let parent_id = ThreadId::new();
            let mut parent = AgentConfig::new("mock", dir.path()).with_approvals(false);
            parent.strict_tool_journal = strict;
            let mut m4 = zhuye_core::config::default_m4_deps("test");
            if rollout_enabled {
                m4.recorder = Some(Arc::new(zhuye_rollout::JsonlRolloutWriter::new(
                    &rollout_base,
                    parent_id,
                )));
            }
            parent.m4 = Some(m4);
            let registry = Arc::new(ModelRegistry::new());
            registry.register_pool("mock", CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(MockClient::with_script(vec![
                        MockReply::ToolCall {
                            name: "write".into(),
                            args: serde_json::json!({"path": "worker.txt", "content": "worker"}),
                        },
                        MockReply::Text { text: "执行结束".into() },
                    ])),
                    label: "mock".into(),
                    weight: 1,
                }],
            });
            let tools = default_tool_registry(zhuye_tools::BundledToolGates::all_on());
            let factory = zhuye_subagent::SubAgentFactory::new(
                parent_id,
                "mock",
                registry,
                None,
                tools.clone(),
                parent.cancel.clone(),
                None,
            );
            zhuye_session::configure_plugin_subagents(
                &factory,
                &tools,
                &parent,
                &config,
                Some(&rollout_base),
            );
            let mut child = factory
                .spawn(plugin_worker_spec(), Vec::new(), "写入文件".into())
                .await
                .unwrap();
            let call_id = loop {
                let event = child.handle.next().await.expect("子代理应调用写工具");
                if let EventMsg::ToolCallBegin(call) = event.msg {
                    assert_eq!(call.tool_name, "write");
                    break call.call_id;
                }
            };
            let receipt = loop {
                let event = child.handle.next().await.expect("子代理应返回工具回执");
                if let EventMsg::ToolCallEnd(receipt) = event.msg {
                    break receipt;
                }
            };
            assert_eq!(receipt.call_id, call_id);
            assert_eq!(receipt.is_error, !rollout_enabled, "{receipt:?}");
            let worker_file = dir.path().join("worker.txt");
            if rollout_enabled {
                assert_eq!(std::fs::read_to_string(worker_file).unwrap(), "worker");
                let child_path =
                    zhuye_rollout::index::find_session_path(&rollout_base, child.session_id)
                        .expect("子代理应有独立记录文件");
                let records =
                    zhuye_rollout::reader::replay_path(&child_path.with_extension("tool-journal"))
                        .await
                        .unwrap();
                let phases: Vec<_> = records
                    .iter()
                    .filter_map(|record| match record {
                        RolloutRecord::ToolExecution {
                            session_id,
                            call_id,
                            phase,
                            ..
                        } if *session_id == child.session_id && *call_id == receipt.call_id => {
                            Some(*phase)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    phases,
                    [ToolExecutionPhase::Started, ToolExecutionPhase::Completed]
                );
            } else {
                assert!(!worker_file.exists());
                assert!(
                    format!("{:?}", receipt.output).contains("严格工具记录需要支持的持久化后端")
                );
            }
            child.collect_result().await.unwrap();
        }
    }

    #[tokio::test]
    async fn 侧通道继承严格工具记录策略() {
        let config = zhuye_config::ZhuyeConfig {
            tool_journal: Some(zhuye_config::ToolJournalSection { strict: true }),
            ..Default::default()
        };
        let parent = AgentConfig::new("mock/mock-1", ".");
        let factory = zhuye_session::build_side_channel_factory(
            Arc::new(zhuye_llm::ModelRegistry::new()),
            default_tool_registry(zhuye_tools::BundledToolGates::all_on()),
            config,
            None,
            zhuye_session::SideChannelSecurity {
                permission_resolver: parent.permission_resolver.clone(),
                yolo_classifier: parent.yolo_classifier.clone(),
                async_yolo_classifier: parent.async_yolo_classifier.clone(),
                yolo_threshold: parent.yolo_threshold,
                parent_mode: parent.permission_mode.clone(),
                approvals: false,
                ..Default::default()
            },
            None,
        );
        let thread = factory(
            "default",
            tokio_util::sync::CancellationToken::new(),
            zhuye_core::side_channel::SideChannelContext {
                workspace: parent.current_workspace(),
                model: parent.current_model(),
            },
        )
        .unwrap();
        assert!(thread.config().strict_tool_journal);
        assert!(thread.config().m4.as_ref().unwrap().recorder.is_none());
    }

    /// `is_mock_provider` 的判定口径:只认**显式 opt-in**,
    /// 普通 model spec 不得被静默换成假模型。
    #[test]
    fn mock_provider_detection_is_explicit_only() {
        let _g = env_lock().lock().unwrap();
        let prior_provider = std::env::var("ZHUYE_PROVIDER").ok();
        let prior_model = std::env::var("ZHUYE_MODEL").ok();
        unsafe {
            std::env::remove_var("ZHUYE_PROVIDER");
            std::env::remove_var("ZHUYE_MODEL");
        }
        assert!(!is_mock_provider("openai/gpt-4o"));
        assert!(!is_mock_provider("anthropic/claude"));
        assert!(is_mock_provider("mock"));
        assert!(is_mock_provider("mock/mock-1"));
        unsafe {
            std::env::set_var("ZHUYE_PROVIDER", "mock");
        }
        assert!(is_mock_provider("openai/gpt-4o"));
        unsafe {
            std::env::remove_var("ZHUYE_PROVIDER");
        }
        unsafe {
            std::env::set_var("ZHUYE_MODEL", "mock");
        }
        assert!(is_mock_provider("openai/gpt-4o"));
        if let Some(v) = prior_provider {
            unsafe {
                std::env::set_var("ZHUYE_PROVIDER", v);
            }
        }
        if let Some(v) = prior_model {
            unsafe {
                std::env::set_var("ZHUYE_MODEL", v);
            }
        }
    }

    fn env_lock() -> &'static std::sync::Mutex<()> {
        use std::sync::OnceLock;
        static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn default_tool_registry_has_all_builtins_plus_plan_tools_plus_ast_plus_web() {
        // 内置清单收编至 zhuye_tools::register_builtin_tools(单一事实源,
        // 与 exec / serve 共用)。纯内核基础工具全开共 25 个（plan 工具已迁移至 `plan-mode` 插件）。
        let r = default_tool_registry(zhuye_tools::BundledToolGates::all_on());
        let names = r.list();
        assert_eq!(
            names.len(),
            zhuye_tools::BUILTIN_TOOL_COUNT,
            "got {names:?}"
        );
        assert!(names.contains(&"bash".into()));
        assert!(names.contains(&"background_status".to_string()));
        assert!(names.contains(&"read".into()));
        assert!(!names.contains(&"EnterPlanMode".to_string()));
        assert!(!names.contains(&"ExitPlanMode".to_string()));
        assert!(!names.contains(&"PlanWrite".to_string()));
        assert!(names.contains(&"EnterWorktree".to_string()));
        assert!(names.contains(&"ExitWorktree".to_string()));
        assert!(names.contains(&"ast".to_string()));
        assert!(names.contains(&"web_fetch".to_string()));
        assert!(names.contains(&"web_search".to_string()));
        // v1.x:门面与 exec 并集后新增可见的 9 个。
        for added in ["checkpoint", "rewind", "tool_search", "image_view", "brief"] {
            assert!(names.iter().any(|n| n == added), "门面缺内置工具 {added}");
        }
    }

    /// `plan_mode(true)` 让 `AgentConfig::permission_mode` 初始化为
    /// `Plan`,agent 立即进入只读调研状态。
    ///
    /// 注:验证逻辑下沉到 `zhuye_core::config::agent_config_with_initial_permission_mode`
    /// (直接测 `with_initial_permission_mode` API,不 spawn submission_loop 避免
    /// 泄漏后台 task 让 `builder_rejects_when_no_keys_present` 之类的并发测试 hang)。
    /// builder 这边的 wiring 是 1 行 `if self.plan_mode { cfg = cfg.with_initial_permission_mode(...) }`
    /// —— 由 `default_tool_registry_has_all_builtins_plus_plan_tools` 之类的
    /// build 路径间接覆盖。
    ///
    /// **0.5 补强**:permission mode 单独存在时**没有任何强制力** ——
    /// `PermissionMode::Plan` 只是让审批层知道当前是 Plan 模式,写工具照样
    /// 放行。真正的执行机制是 `PlanModeGate` 这个 PreToolUse hook。此前
    /// builder 只设前者不注册后者,库门面(ZhuYe-CLI / ZhuYe-Desktop)与
    /// zhuye-py 的 `plan_mode(true)` 拿到的是零强制的 Plan mode。
    /// 下面两条断言分别守住这两个必要条件。
    #[test]
    fn builder_plan_mode_compiles() {
        // smoke test:确保 builder API 在编译期就接受 `plan_mode` 调用。
        let _b = Zhuye::builder("openai/gpt-4o").plan_mode(true);
    }

    /// 回归(0.5):`plan_mode(true)` 必须让 AgentConfig 的初始 permission
    /// mode 变成 `Plan`。
    #[test]
    fn builder_plan_mode_sets_plan_permission_mode() {
        let mut cfg =
            zhuye_core::AgentConfig::new("openai/gpt-4o".to_string(), std::env::temp_dir());
        // 与 builder.rs:233-235 的 wiring 保持一致(这里是可单测的重放)。
        cfg = cfg.with_initial_permission_mode(zhuye_protocol::PermissionMode::Plan);
        assert_eq!(
            *cfg.permission_mode.read(),
            zhuye_protocol::PermissionMode::Plan,
            "plan_mode(true) 必须把 permission_mode 设为 Plan"
        );
    }

    /// 回归(0.5):Plan mode 的强制力来自 hook,不是 permission mode。
    /// 这条断言守住"PlanModeGate 是可达的默认构造"—— 若 hook 改名 /
    /// 改签名,这里先编译失败,提示去同步 builder 里的注册调用。
    #[test]
    fn plan_mode_gate_hook_is_constructible() {
        use zhuye_hooks::hook::Hook as _;
        let gate = zhuye_hooks::builtins::PlanModeGate::default_mode();
        assert_eq!(gate.name(), "plan_mode_gate");
    }

    /// `plan_mode(false)`(默认)保持 `PermissionMode::Auto`,与历史行为兼容。
    /// 行为验证见 `zhuye_core::config::tests::agent_config_default_permission_mode_is_auto`。
    #[test]
    fn builder_plan_mode_default_compiles() {
        let _b = Zhuye::builder("openai/gpt-4o");
    }

    #[tokio::test]
    async fn from_thread_wraps_existing_thread() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let t = Arc::new(AgentThread::new(
            AgentConfig::new("mock", Path::new(".")),
            build_registry_from_env("mock").unwrap(),
            default_tool_registry(zhuye_tools::BundledToolGates::all_on()),
            None,
            None,
        ));
        let agent = Zhuye::from_thread(t);
        assert!(!agent.thread().config().approvals);
    }

    #[tokio::test]
    async fn next_thread_id_is_unique() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock").build().unwrap();
        let a = agent.next_thread_id();
        let b = agent.next_thread_id();
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn cancel_token_returns_cloneable_handle() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock").build().unwrap();
        let t = agent.cancel_token().clone();
        t.cancel();
        assert!(agent.cancel_token().is_cancelled());
        assert!(
            agent.thread().cancel_token().is_cancelled(),
            "取消必须传递到底层会话"
        );
    }

    #[tokio::test]
    async fn sync_builder_uses_rollout_thread_id_for_session() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().unwrap();
        let agent = Zhuye::builder("mock")
            .with_rollout_dir(dir.path())
            .build()
            .unwrap();
        let session_id = agent
            .thread()
            .config()
            .session_id
            .expect("会话应使用记录器的线程 ID");
        let mut stream = agent.submit(Submission::user_input("hello")).await;
        while let Some(event) = stream.next().await {
            if matches!(event.msg, zhuye_protocol::EventMsg::TurnComplete(_)) {
                break;
            }
        }
        let expected = format!("{session_id}.jsonl");
        let mut pending = vec![dir.path().to_path_buf()];
        let mut found = false;
        while let Some(path) = pending.pop() {
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                if entry.path().is_dir() {
                    pending.push(entry.path());
                } else if entry.file_name() == expected.as_str() {
                    found = true;
                }
            }
        }
        assert!(found, "会话事件和记录文件 ID 应一致");
    }

    #[tokio::test]
    async fn session_subscriber_yields_configured_event() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        use std::time::Duration;
        use zhuye_protocol::EventMsg;
        let agent = Zhuye::builder("mock").build().unwrap();
        let mut rx = agent.subscribe_session();
        let _ = agent.submit(Submission::user_input("hello")).await;
        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev.msg, EventMsg::SessionConfigured(_)));
    }

    #[tokio::test]
    async fn submit_with_session_attaches_session_subscriber() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        use std::time::Duration;
        use zhuye_protocol::EventMsg;
        let agent = Zhuye::builder("mock").build().unwrap();
        let mut stream = agent
            .submit_with_session(Submission::user_input("hello"))
            .await;
        let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev.msg, EventMsg::SessionConfigured(_)));
    }

    /// 默认装配（含默认开启的 `plan-mode` 插件）必须把 Plan 模式控制面三件套注册到线程工具表，
    /// 而纯内核 `default_tool_registry` 本身不再硬编码绑定它们。
    #[tokio::test]
    async fn default_tool_registry_includes_plan_mode_tools() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let raw = default_tool_registry(zhuye_tools::BundledToolGates::all_on());
        assert!(
            raw.get("PlanWrite").is_none(),
            "纯内核工具表不应硬编码 PlanWrite"
        );

        let agent = Zhuye::builder("mock").without_rollout().build().unwrap();
        let r = agent.thread().tools();
        let names = r.list();
        assert!(
            names.iter().any(|n| n == "PlanWrite"),
            "挂载 plan-mode 插件后必须注册 PlanWriteTool;got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "EnterPlanMode"),
            "挂载 plan-mode 插件后必须注册 EnterPlanModeTool;got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "ExitPlanMode"),
            "挂载 plan-mode 插件后必须注册 ExitPlanModeTool;got: {names:?}"
        );
        let planwrite = r
            .get("PlanWrite")
            .expect("PlanWrite must be registered")
            .required_permission();
        assert_eq!(
            planwrite,
            zhuye_protocol::PermissionMode::Auto,
            "PlanWrite.required_permission 必须为 Auto,Plan mode 下免审批直写"
        );
    }

    // ── v1.x:telemetry / rollout 配置 wiring ────────────────────────────

    /// 持锁期间把 `$HOME` 指到 `home`;guard drop 时还原原值。
    /// 与 `env_lock` 共用一把锁,避免并行测试互相污染 env。
    struct TempHomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prior: Option<String>,
    }

    impl Drop for TempHomeGuard {
        fn drop(&mut self) {
            // SAFETY: 持锁期间还原,无并发 env 变更。
            match &self.prior {
                Some(h) => unsafe { std::env::set_var("HOME", h) },
                None => unsafe { std::env::remove_var("HOME") },
            }
        }
    }

    fn with_temp_home(home: &Path) -> TempHomeGuard {
        let lock = env_lock().lock().unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var("HOME").ok();
        // SAFETY: env_lock 已串行化所有 env 变更。
        unsafe { std::env::set_var("HOME", home) };
        TempHomeGuard { _lock: lock, prior }
    }

    #[test]
    fn telemetry_auto_constructs_sink_from_default_config() {
        // Auto 路径:HOME 指向空 tmpdir(无 config.toml)→ `[telemetry]`
        // 缺省 enabled=true → sink 非 None(SDK 路径默认有数据记录)。
        let tmp = tempfile::tempdir().unwrap();
        let _g = with_temp_home(tmp.path());
        let b = Zhuye::builder("openai/gpt-4o");
        let cfg = zhuye_config::load_default();
        assert!(
            b.resolve_telemetry_sink(&cfg).is_some(),
            "Auto 路径应默认构造 telemetry sink(与 zhuye-exec 对齐)"
        );
    }

    #[test]
    fn telemetry_explicit_off_disables_sink() {
        // with_telemetry(None) = 显式关闭,不读 config。
        let b = Zhuye::builder("openai/gpt-4o").with_telemetry(None);
        let cfg = zhuye_config::ZhuyeConfig::default();
        assert!(b.resolve_telemetry_sink(&cfg).is_none());
    }

    #[test]
    fn telemetry_custom_sink_is_injected_verbatim() {
        let sink = TelemetrySink::new(
            std::env::temp_dir().join("zhuye-test-telemetry-traces"),
            "test-session",
        );
        let b = Zhuye::builder("openai/gpt-4o").with_telemetry(Some(sink.clone()));
        let cfg = zhuye_config::ZhuyeConfig::default();
        let resolved = b.resolve_telemetry_sink(&cfg).expect("custom sink");
        assert!(Arc::ptr_eq(&resolved, &sink), "自定义 sink 应原样注入");
    }

    #[test]
    fn telemetry_traces_dir_keeps_auto_sink() {
        // with_traces_dir 只覆盖 Auto 路径的目录,不影响开关语义。
        let tmp = tempfile::tempdir().unwrap();
        let _g = with_temp_home(tmp.path());
        let b = Zhuye::builder("openai/gpt-4o").with_traces_dir(tmp.path().join("traces"));
        let cfg = zhuye_config::load_default();
        assert!(b.resolve_telemetry_sink(&cfg).is_some());
    }

    #[test]
    fn rollout_config_fields_default_on() {
        // 默认:rollout 开启、无自定义目录。
        let b = Zhuye::builder("openai/gpt-4o");
        assert!(b.rollout_enabled);
        assert!(b.rollout_base.is_none());
        // without_rollout 关闭;with_rollout_dir 设目录。
        let b2 = Zhuye::builder("openai/gpt-4o").without_rollout();
        assert!(!b2.rollout_enabled);
        let b3 = Zhuye::builder("openai/gpt-4o").with_rollout_dir("/tmp/custom-sessions");
        assert_eq!(
            b3.rollout_base.as_deref(),
            Some(std::path::Path::new("/tmp/custom-sessions"))
        );
    }

    // ── B6:with_tool / with_hook / with_skills_dir 注入点闭环 ────────

    /// 最小自定义工具:execute 返回固定文本,断言注册与调用面。
    struct ProbeTool;
    #[async_trait::async_trait]
    impl Tool for ProbeTool {
        fn name(&self) -> &str {
            "probe_builder_tool"
        }
        fn description(&self) -> &str {
            "builder 注入测试工具"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn is_concurrency_safe(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _ctx: zhuye_tools::ToolContext,
            _: serde_json::Value,
        ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
            Ok(zhuye_protocol::ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text("probe-ok")],
                is_error: false,
                metadata: serde_json::Value::Null,
                elapsed_ms: 0,
            })
        }
    }

    /// 最小自定义 hook:PreToolUse 一律 Allow(可被引擎按名启停)。
    struct ProbeHook;
    #[async_trait::async_trait]
    impl Hook for ProbeHook {
        fn name(&self) -> &str {
            "probe_builder_hook"
        }
        fn description(&self) -> &str {
            "builder 注入测试 hook"
        }
        fn events(&self) -> &[zhuye_hooks::HookEventKind] {
            &[zhuye_hooks::HookEventKind::PreToolUse]
        }
        async fn handle(
            &self,
            _event: &zhuye_hooks::HookEvent,
        ) -> Result<zhuye_hooks::HookDecision, zhuye_hooks::HookError> {
            Ok(zhuye_hooks::HookDecision::Allow)
        }
    }

    #[tokio::test]
    async fn with_tool_and_hook_register_into_runtime() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .with_tool(Arc::new(ProbeTool))
            .with_hook(Arc::new(ProbeHook))
            .build()
            .expect("mock build");
        // 工具注册进 registry(Runtime floor),hook 注册进引擎(按名可见)。
        assert!(
            agent.thread().tools().get("probe_builder_tool").is_some(),
            "with_tool 应注册进 ToolRegistry"
        );
        let engine = agent.thread().hook_engine();
        assert!(
            engine
                .hook_names()
                .iter()
                .any(|n| n == "probe_builder_hook"),
            "with_hook 应注册进 HookEngine"
        );
    }

    #[tokio::test]
    async fn with_skills_dir_loads_extra_skill() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("builder-skill").with_extension("md"),
            "---\nname: builder-skill\ndescription: 注入测试\n---\nbody\n",
        )
        .unwrap();
        // 目录约定:SKILL.md 文件名;load_dirs 扫描目录下的 SKILL.md。
        std::fs::create_dir(dir.path().join("builder-skill")).unwrap();
        std::fs::write(
            dir.path().join("builder-skill").join("SKILL.md"),
            "---\nname: builder-skill\ndescription: 注入测试\n---\nbody\n",
        )
        .unwrap();
        let agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .with_skills_dir(dir.path())
            .build()
            .expect("mock build");
        let m4 = agent.thread().config().m4.clone().expect("m4");
        assert!(
            m4.skills.get("builder-skill").is_some(),
            "with_skills_dir 应追加挂载(同名以既有为准)"
        );
    }

    #[tokio::test]
    async fn plan_mode_with_disabled_plugin_or_pure_profile_fails_closed() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();

        let err_disabled = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .plan_mode(true)
            .with_disabled_plugins(vec!["plan-mode".into()])
            .build()
            .expect_err("禁用 plan-mode 时启用 plan_mode 必须失败");
        assert!(matches!(err_disabled, BuilderError::PlanModePluginDisabled));

        let err_pure = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .plan_mode(true)
            .with_plugin_profile(zhuye_protocol::PluginProfile::Pure)
            .build()
            .expect_err("pure 预设关闭 plan-mode 时启用 plan_mode 必须失败");
        assert!(matches!(err_pure, BuilderError::PlanModePluginDisabled));

        let ok_whitelisted = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .plan_mode(true)
            .with_plugin_profile(zhuye_protocol::PluginProfile::Pure)
            .with_plugins(Some(vec!["plan-mode".into()]))
            .build()
            .expect("pure 预设下显式放行 plan-mode 应允许启动 plan_mode");
        let cap = ok_whitelisted.plugin_capabilities();
        assert_eq!(cap.profile, "pure");
        assert!(cap.active_plugins.iter().any(|p| p == "plan-mode"));
    }

    #[tokio::test]
    async fn pure_profile_disables_default_plugins_unless_whitelisted() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();

        let pure_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .with_plugin_profile(zhuye_protocol::PluginProfile::Pure)
            .build_async()
            .await
            .expect("pure build_async");
        let cap = pure_agent.plugin_capabilities();
        assert_eq!(cap.profile, "pure");
        assert!(!cap.active_plugins.iter().any(|p| p == "plan-mode"));
        assert!(!cap.active_plugins.iter().any(|p| p == "goal-mode"));
        assert!(!cap.active_plugins.iter().any(|p| p == "smart-prompt"));
        let tools = pure_agent.thread().tools().list();
        for excluded in [
            "EnterPlanMode",
            "ExitPlanMode",
            "PlanWrite",
            "goal",
            "web_search",
        ] {
            assert!(
                !tools.iter().any(|t| t == excluded),
                "pure 基座不应注册插件工具 {excluded}: {tools:?}"
            );
        }

        let whitelisted = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .with_plugin_profile(zhuye_protocol::PluginProfile::Pure)
            .with_plugins(Some(vec!["goal-mode".into()]))
            .build_async()
            .await
            .expect("pure + goal-mode whitelist");
        let tools_w = whitelisted.thread().tools().list();
        assert!(tools_w.iter().any(|t| t == "goal"));
        assert!(!tools_w.iter().any(|t| t == "EnterPlanMode"));
    }

    #[tokio::test]
    async fn builder_supports_full_auto_agent_name_and_shared_subagent_mcp_tools() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();

        let conflict = Zhuye::builder("mock")
            .workspace("/tmp")
            .full_auto(true)
            .plan_mode(true)
            .build();
        assert!(matches!(conflict, Err(BuilderError::ConflictingModes)));

        let sync_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .full_auto(true)
            .agent("reviewer")
            .build()
            .expect("sync build with full_auto");
        assert_eq!(
            sync_agent.thread().config().permission_mode(),
            zhuye_protocol::PermissionMode::Bubble
        );
        assert_eq!(
            sync_agent
                .thread()
                .config()
                .m4
                .as_ref()
                .unwrap()
                .active_agent_def
                .name,
            "reviewer"
        );
        let hooks = sync_agent.thread().hook_engine().hook_names();
        assert!(hooks.iter().any(|h| h == "agents-md-inject"), "{hooks:?}");
        assert!(
            hooks.iter().any(|h| h == "cross-session-recall"),
            "{hooks:?}"
        );
        let tools = sync_agent.thread().tools().list();
        for required in [
            "call_explorer",
            "ListMcpResources",
            "ReadMcpResource",
            "ListMcpPrompts",
            "GetMcpPrompt",
        ] {
            assert!(tools.iter().any(|t| t == required), "{tools:?}");
        }
    }

    #[tokio::test]
    async fn builder_wires_default_response_format() {
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .without_rollout()
            .with_telemetry(None)
            .with_response_format(zhuye_protocol::ResponseFormat::JsonObject)
            .build()
            .expect("build with response_format");
        assert_eq!(
            *agent.thread().config().default_response_format.read(),
            Some(zhuye_llm::ResponseFormat::JsonObject)
        );
    }

    #[tokio::test]
    async fn builder_wires_host_injections_resume_task_tools_and_budget() {
        use zhuye_permissions::{
            InMemoryPermissionStore, PermissionResolver, StorePermissionResolver,
        };
        use zhuye_protocol::RolloutRecorder;

        struct StubRuntimePlugin;
        #[async_trait::async_trait]
        impl zhuye_plugin::RuntimePlugin for StubRuntimePlugin {
            fn name(&self) -> &'static str {
                "host-injected-stub"
            }
            async fn mount(
                &self,
                _ctx: zhuye_plugin::PluginMountContext,
            ) -> Result<zhuye_plugin::PluginContributions, String> {
                Ok(zhuye_plugin::PluginContributions::default())
            }
        }

        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
        let dir = tempfile::tempdir().unwrap();
        let tid = ThreadId::new();

        // 预先落盘一条历史 rollout 记录，验证 `.resume(tid)` 水合历史消息与会话 ID。
        let writer = zhuye_rollout::JsonlRolloutWriter::new(dir.path(), tid);
        writer
            .record(zhuye_protocol::RolloutRecord::session_meta(tid, "mock"))
            .await
            .unwrap();
        let turn_id = zhuye_protocol::TurnId::new();
        writer
            .record(zhuye_protocol::RolloutRecord::message(
                turn_id,
                zhuye_protocol::MessageRole::User,
                serde_json::json!("historical question"),
            ))
            .await
            .unwrap();

        let custom_registry = Arc::new(zhuye_llm::ModelRegistry::new());
        let custom_recorder: Arc<dyn RolloutRecorder> = Arc::new(zhuye_protocol::NullRecorder);
        let custom_resolver: Arc<dyn PermissionResolver> = Arc::new(StorePermissionResolver::new(
            Arc::new(InMemoryPermissionStore::new()),
        ));
        let budget = zhuye_llm::task_budget::TaskBudgetLimits {
            max_cost_usd: Some(3.5),
            ..Default::default()
        };

        let agent = Zhuye::builder("mock")
            .workspace(dir.path())
            .with_rollout_dir(dir.path())
            .with_telemetry(None)
            .with_model_registry(Arc::clone(&custom_registry))
            .with_rollout_recorder(Arc::clone(&custom_recorder))
            .with_runtime_plugin(Arc::new(StubRuntimePlugin))
            .resume(tid)
            .with_task_budget(budget)
            .with_permission_resolver(Arc::clone(&custom_resolver))
            .build()
            .expect("build with host injections");

        assert!(Arc::ptr_eq(agent.thread().registry(), &custom_registry));
        assert_eq!(agent.thread().config().session_id, Some(tid));
        assert_eq!(
            agent
                .thread()
                .config()
                .task_budget_limits
                .as_ref()
                .and_then(|b| b.max_cost_usd),
            Some(3.5)
        );
        assert!(agent.thread().config().permission_resolver.is_some());
        assert_eq!(agent.thread().config().preload_messages.read().len(), 1);
        let tools = agent.thread().tools().list();
        assert!(tools.iter().any(|t| t == "TaskCreate"), "{tools:?}");
        assert!(
            agent
                .thread()
                .plugin_capabilities()
                .active_plugins
                .iter()
                .any(|p| p == "host-injected-stub")
        );
    }

    #[tokio::test]
    async fn session_overrides_isolate_sandbox_skills_tools_and_expose_factory() {
        let dir = tempfile::tempdir().unwrap();
        let ws_skill = dir.path().join(".zhuye").join("skills").join("leaked");
        std::fs::create_dir_all(&ws_skill).unwrap();
        std::fs::write(
            ws_skill.join("SKILL.md"),
            "---\nname: leaked\ndescription: should not load\n---\nbody\n",
        )
        .unwrap();

        let custom_skills = dir.path().join("only-these");
        let allowed_skill = custom_skills.join("scoped");
        std::fs::create_dir_all(&allowed_skill).unwrap();
        std::fs::write(
            allowed_skill.join("SKILL.md"),
            "---\nname: scoped\ndescription: allowed skill\n---\nbody\n",
        )
        .unwrap();

        let sbx = zhuye_config::SandboxSection {
            os_level: Some(true),
            writable_dirs: vec![dir.path().to_path_buf()],
            allow_network: false,
            network_allowlist: vec!["api.example.com".into()],
            strict_network: true,
            protect_git: Some(true),
        };
        let agent = Zhuye::builder("mock")
            .workspace(dir.path())
            .with_rollout_dir(dir.path())
            .with_telemetry(None)
            .with_sandbox_override(sbx)
            .with_isolated_skills(true)
            .with_skills_dir(&custom_skills)
            .with_isolated_mcp(true)
            .with_allowed_tools(vec!["read".into(), "echo".into()])
            .with_disallowed_tools(vec!["bash".into()])
            .build()
            .expect("build with isolated session overrides");

        let cfg = agent.thread().config();
        assert_eq!(cfg.sandbox_default, Some(true));
        assert_eq!(cfg.sandbox_network, Some(false));
        assert_eq!(cfg.sandbox_network_allowlist, vec!["api.example.com"]);
        assert!(cfg.sandbox_strict_network);
        assert_eq!(cfg.sandbox_protect_git, Some(true));
        assert!(agent.subagent_factory().is_some());

        let m4 = cfg.m4.as_ref().expect("m4 deps present");
        let loaded_skills = m4.skills.names();
        assert_eq!(loaded_skills, vec!["scoped".to_string()]);
        assert_eq!(m4.active_agent_def.tools, vec!["read", "echo"]);
        assert!(
            m4.active_agent_def
                .disallowed_tools
                .iter()
                .any(|t| t == "bash")
        );
    }
}
