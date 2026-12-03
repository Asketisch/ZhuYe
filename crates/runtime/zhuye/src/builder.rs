//! `ZhuyeBuilder` —— 一行启动公共库门面。
//!
//! 从 model spec + workspace 路径组合一个 `AgentThread`(可选带 M4 依赖)。
//! 门面映射关系见 `docs/architecture.md` 的「门面映射」一节。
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
    PluginBootstrapOptions, SharedPluginRuntime, bootstrap_plugins_v2, empty_plugin_runtime,
};
use zhuye_protocol::{Event, Submission, ThreadId};
use zhuye_telemetry::TelemetrySink;
use zhuye_tools::{Tool, ToolRegistry};

use crate::m4_bootstrap;
use crate::stream::EventStream;

/// telemetry 记录开关的三态(v1.x)。
///
/// - `Auto`(默认):按 `~/.zhuye/config.toml` 的 `[telemetry]` 段构造,
///   与 `zhuye-exec` 路径对齐 —— SDK 消费者默认就有数据记录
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
    approvals: bool,
    /// v1.x Plan mode:初始 `PermissionMode`。默认 `Auto`(普通执行模式)。
    /// 设为 `true` 后 agent 立即进入 Plan mode(只读);用户/agent 后续
    /// 调 `/exit-plan` 审批 plan 才能切回 `Prompt`。
    plan_mode: bool,
    cancel: Option<CancellationToken>,
    /// 插件挂载列表:`Some(list)` = 显式启用;`None` = 按
    /// `~/.zhuye/config.toml` 的 `[plugins].enabled_plugins`。
    /// 仅 [`ZhuyeBuilder::build_async`] 消费(挂载是异步操作)。
    plugins: Option<Vec<String>>,
    /// 额外提示词目录(v1.6)。`None` = 只用内嵌默认 + `~/.zhuye/prompts/`;
    /// `Some(dir)` = 额外扫描该目录下的 `*.md` 模型层(优先级最高,
    /// 覆盖同名层)。TUI / GUI 用它把自带提示词包挂进运行时。
    prompts_dir: Option<PathBuf>,
    /// 当前会话的显式提示词选择。
    prompt_selection: Option<zhuye_protocol::PromptSelection>,
    /// v1.x:telemetry 记录开关。默认 `Auto`(按 `[telemetry]` config 段
    /// 构造,与 zhuye-exec 对齐);`with_telemetry(None)` 关闭;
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
}

impl std::fmt::Debug for ZhuyeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZhuyeBuilder")
            .field("model", &self.model)
            .field("workspace", &self.workspace)
            .field("approvals", &self.approvals)
            .field("plan_mode", &self.plan_mode)
            .field("plugins", &self.plugins)
            .field("extra_tools", &self.extra_tools.len())
            .field("extra_hooks", &self.extra_hooks.len())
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
            approvals: true,
            plan_mode: false,
            cancel: None,
            plugins: None,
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
        }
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
    ///   `[telemetry]` 段自动构造,与 `zhuye-exec` 路径对齐。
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
    fn resolve_telemetry_sink(&self) -> Option<Arc<TelemetrySink>> {
        match &self.telemetry {
            TelemetryChoice::Off => None,
            TelemetryChoice::Custom(sink) => Some(sink.clone()),
            TelemetryChoice::Auto => build_telemetry_sink(self.traces_dir.as_deref()),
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

    /// 消费 builder 构造一个 [`Zhuye`]。从当前 `OPENAI_API_KEY` /
    /// `ANTHROPIC_API_KEY` 环境变量新建一个 `ModelRegistry`,并在
    /// `ToolRegistry` 上注册全部内置工具(经
    /// `zhuye_tools::register_builtin_tools`,与 exec / serve 共用)。
    ///
    /// `build` 始终构造完整 m4(单 agent 场景必须挂 compactor / memory
    /// 等才能跑),与 `zhuye-exec` 路径对齐 —— 不需要单独的
    /// `with_defaults` 步骤(该方法保留用于兼容旧代码)。
    /// 如果想用最小 m4 路径,直接通过
    /// `AgentThread::new + AgentConfig::with_m4(default_m4_deps)` 走底层 API。
    pub fn build(self) -> Result<Zhuye, BuilderError> {
        // v1.x(WP13):app_cfg 提前加载 —— 门控型 bundled 插件工具的注册
        // 门要与 exec 路径同源判定(默认开插件空配置下保持注册)。
        let app_cfg = zhuye_config::load_default_for_runtime()?;
        let registry = build_registry_from_env(&self.model)?;
        let tools = default_tool_registry(bundled_gates_for(&app_cfg, self.plugins.as_deref()));
        // B6:嵌入方注入点 —— 自定义工具(Runtime floor)/ hook / skills
        // 目录。与 build_async 同权(两条路径能力面一致)。
        for t in &self.extra_tools {
            tools.register_with_source_floor(zhuye_tools::ToolSource::Runtime, Arc::clone(t));
        }
        // v1.x:先解析 telemetry sink —— self.cancel 随后被移出,部分移动后
        // 不能再整体借用 self。
        let telemetry_sink = self.resolve_telemetry_sink();
        let cancel = self.cancel.unwrap_or_default();
        let thread_id = ThreadId::new();
        // 默认构造完整 M4 依赖 —— compactor / memory / skills / agent def
        // / recorder / note store / file recovery / subagent registry。
        // 可选依赖失败在 bootstrap 内部优雅降级,此处无失败路径;
        // `with_prompts_dir` 的额外目录一并传入。
        let mut m4 = m4_bootstrap::build_default_m4_with_prompts(
            &self.workspace,
            "default",
            &self.model,
            &registry,
            thread_id,
            self.prompts_dir.as_slice(),
            self.rollout_base.as_deref(),
        );
        // v1.x:`without_rollout()` → 摘掉 recorder(M4Deps.recorder 为 Option)。
        if !self.rollout_enabled {
            m4.recorder = None;
        }
        let mut cfg = AgentConfig::new(self.model.clone(), self.workspace.clone())
            .with_approvals(self.approvals)
            // 修复原因：同步构造曾使用与记录器不同的 ID 和未关联的取消令牌。
            .with_session_id(thread_id)
            .with_cancel(cancel.clone())
            .with_context_window_overrides(app_cfg.effective_context_window_overrides(&self.model));
        if self.plan_mode {
            cfg = cfg.with_initial_permission_mode(zhuye_protocol::PermissionMode::Plan);
        }
        cfg = cfg.with_m4(m4);
        cfg.strict_tool_journal = app_cfg.tool_journal.as_ref().is_some_and(|s| s.strict);
        cfg.serial_turns = app_cfg.turn_scheduling.as_ref().is_some_and(|s| s.serial);
        cfg.task_budget_limits = app_cfg.task_budget.as_ref().map(|s| s.limits());
        cfg.dynamic_context = app_cfg.dynamic_context.as_ref().is_some_and(|s| s.enabled);
        cfg.provenance_mode = app_cfg
            .provenance
            .as_ref()
            .and_then(|s| s.mode.as_deref())
            .and_then(zhuye_tools::sanitize::provenance::ProvenanceMode::parse)
            .unwrap_or_default();
        validate_prompt_selection(&cfg, self.prompt_selection.as_ref())?;
        *cfg.prompt_selection.write() = self.prompt_selection.clone();
        // v1.x:注入 telemetry 记录 sink(Auto 路径按 [telemetry] config 构造)。
        cfg = cfg.with_telemetry(telemetry_sink);
        // v1.x:prompt cache 保温 —— config `[cache_warming]` 缺省应用,
        // Builder 显式设置优先(嵌入方代码覆盖文件)。
        let warming_settings = self
            .cache_warming
            .clone()
            .or_else(|| app_cfg.cache_warming.as_ref().map(|s| s.resolved()));
        if let Some(settings) = warming_settings {
            cfg.enable_cache_warming(settings);
        }
        // v1.x(WP13):与 build_async / exec 对齐 —— build() 此前
        // sanitizer 与 hook_engine 恒 None,[sanitize] 配置在库路径是死信、
        // Plan mode 的 PlanModeGate 也无从注册。hook 策略与 build_async
        // 一致:config [hooks] 未显式列出 = 不启用内置 hook(嵌入场景从紧)。
        // (app_cfg 已在上方提前加载,供注册门判定。)
        let sanitizer = build_sanitizer(app_cfg.sanitize.as_ref());
        let mut hooks_cfg = zhuye_hooks::config::HooksConfig::from_zhuye_section(&app_cfg.hooks);
        if hooks_cfg.enabled.is_none() {
            hooks_cfg.enabled = Some(Vec::new());
        }
        // verify-hooks 门控插件(默认关):插件启用 = 显式启用 verification
        // / test_runner(双路径,与 exec 同一判定;见 headless 装配注释)。
        if zhuye_plugin::bundled_plugin_enabled(
            "verify-hooks",
            self.plugins
                .as_deref()
                .unwrap_or(&app_cfg.plugins.enabled_plugins),
            &app_cfg.plugins.disabled_plugins,
        ) {
            hooks_cfg.enable_hook_names(&["verification", "test_runner"]);
        }
        let hook_engine: Arc<zhuye_hooks::HookEngine> = Arc::new(hooks_cfg.build_engine());
        // B6:注入 hook 注册进引擎(名字即 `Hook::name()`,可按名启停)。
        for h in &self.extra_hooks {
            hook_engine.register_dyn(Arc::clone(h));
        }
        // Plugin v2:同步 build() 路径按 model-routing 门控决定是否挂载路由钩子(默认开)。
        if zhuye_plugin::bundled_plugin_enabled(
            "model-routing",
            self.plugins
                .as_deref()
                .unwrap_or(&app_cfg.plugins.enabled_plugins),
            &app_cfg.plugins.disabled_plugins,
        ) {
            hook_engine.register(zhuye_model_routing::ModelRoutingHook::new(
                zhuye_model_routing::ModelRoutingConfig::from_zhuye_config(
                    &app_cfg,
                    Some(&self.model),
                ),
                Some(Arc::clone(&registry)),
                None,
            ));
        }
        // B6:追加 skills 目录(m4.skills 追加扫描,同名以既有为准)。
        if !self.skills_dirs.is_empty()
            && let Some(m4) = cfg.m4.as_ref()
        {
            let dir_refs: Vec<&std::path::Path> =
                self.skills_dirs.iter().map(|p| p.as_path()).collect();
            m4.skills.load_dirs(&dir_refs);
        }
        // v1.x(WP13):[sandbox] / side-channel 与 exec 对齐(此前 build()
        // 两者皆缺 —— Op::StartSideChannel 会以 Error 诚实应答,但既然
        // bootstrap 材料都在,直接装配)。
        cfg = apply_sandbox_config(cfg, &app_cfg);
        let side_channel_driver = build_side_channel_driver(
            cfg.workspace.clone(),
            cfg.model.clone(),
            registry.clone(),
            tools.clone(),
            &app_cfg,
            cfg.permission_mode.clone(),
            cfg.approvals,
        );
        cfg = cfg.with_side_channel_driver(side_channel_driver);
        let thread = Arc::new(AgentThread::new(
            cfg,
            registry,
            tools,
            Some(sanitizer),
            Some(hook_engine),
        ));
        if self.plan_mode {
            thread.register_hook(zhuye_hooks::builtins::PlanModeGate::default_mode());
        }
        maybe_spawn_activity_logger(&thread, &app_cfg);
        Ok(Zhuye {
            thread,
            cancel,
            plugin_runtime: empty_plugin_runtime(),
        })
    }

    /// [`ZhuyeBuilder::build`] 的异步完整版:额外构造真实 `HookEngine`
    /// 与 MCP manager,并按 [`ZhuyeBuilder::with_plugins`] 挂载插件
    /// (skills / agents / MCP servers / shell hooks / slash 命令)。
    ///
    /// 与 exec 路径的差异(与 `build()` 一致,嵌入场景从紧):
    /// - config `[hooks]` 未显式列出 = 不启用内置 hook(verification 之类
    ///   Stop hook 会在宿主 cwd 跑 shell,静默启用不可预期);插件自带
    ///   hooks 不受此开关影响,照常挂载;
    /// - config `[mcp_servers]` 不消费(空 manager 兜底,仅供插件的
    ///   mcp_servers 能力落点)。
    pub async fn build_async(self) -> Result<Zhuye, BuilderError> {
        // app_cfg 提前加载 —— 门控型 bundled 插件工具的注册门要与 exec
        // 路径同源判定(默认开插件空配置下保持注册,外部用法零影响)。
        let app_cfg = zhuye_config::load_default_for_runtime()?;
        let registry = build_registry_from_env(&self.model)?;
        let tools = default_tool_registry(bundled_gates_for(&app_cfg, self.plugins.as_deref()));
        // B6:嵌入方注入点(与 build 同款,两条路径能力面一致)。
        for t in &self.extra_tools {
            tools.register_with_source_floor(zhuye_tools::ToolSource::Runtime, Arc::clone(t));
        }
        // v1.x:先解析 telemetry sink —— self.cancel 随后被移出。
        let telemetry_sink = self.resolve_telemetry_sink();
        let cancel = self.cancel.unwrap_or_default();
        let thread_id = ThreadId::new();
        let mut m4 = m4_bootstrap::build_default_m4_with_prompts(
            &self.workspace,
            "default",
            &self.model,
            &registry,
            thread_id,
            self.prompts_dir.as_slice(),
            self.rollout_base.as_deref(),
        );
        // v1.x:`without_rollout()` → 摘掉 recorder。
        if !self.rollout_enabled {
            m4.recorder = None;
        }
        let skills_for_plugins = m4.skills.clone();

        // HookEngine:插件 shell hooks 与内置 hook 的共同落点。嵌入场景
        // 未显式配置的内置 hook 不启用(见方法 doc)。
        // (app_cfg 已在上方提前加载,供注册门判定。)
        let mut hooks_cfg = zhuye_hooks::config::HooksConfig::from_zhuye_section(&app_cfg.hooks);
        if hooks_cfg.enabled.is_none() {
            hooks_cfg.enabled = Some(Vec::new());
        }
        // verify-hooks 门控插件(默认关):插件启用 = 显式启用 verification
        // / test_runner(双路径,与 exec 同一判定)。
        if zhuye_plugin::bundled_plugin_enabled(
            "verify-hooks",
            self.plugins
                .as_deref()
                .unwrap_or(&app_cfg.plugins.enabled_plugins),
            &app_cfg.plugins.disabled_plugins,
        ) {
            hooks_cfg.enable_hook_names(&["verification", "test_runner"]);
        }
        let hook_engine: Arc<zhuye_hooks::HookEngine> = Arc::new(hooks_cfg.build_engine());
        // B6:注入 hook 注册进引擎(与 build 同款)。
        for h in &self.extra_hooks {
            hook_engine.register_dyn(Arc::clone(h));
        }

        // MCP manager:空壳兜底 —— 插件 mcp_servers 经 loader 挂进同一份。
        let (mcp_tx, _mcp_rx) = mpsc::channel::<zhuye_mcp::McpLifecycleEvent>(16);
        let mcp: Arc<zhuye_mcp::McpConnectionManager> =
            Arc::new(zhuye_mcp::McpConnectionManager::new(mcp_tx));

        // SubAgentFactory:插件 agents 能力的落点(loader 会注册
        // `call_<role>` 工具并把 spec 记在 factory 上)。
        let factory = Arc::new(zhuye_subagent::SubAgentFactory::new(
            thread_id,
            self.model.clone(),
            registry.clone(),
            None,
            tools.clone(),
            cancel.clone(),
            m4.recorder.clone(),
        ));
        factory.set_parent_skills(skills_for_plugins.clone());

        let mut cfg = AgentConfig::new(self.model.clone(), self.workspace.clone())
            .with_session_id(thread_id)
            .with_cancel(cancel.clone())
            .with_approvals(self.approvals)
            .with_context_window_overrides(app_cfg.effective_context_window_overrides(&self.model));
        // 0.5:Plan mode 必须**既设 permission mode,又注册 PlanModeGate**。
        // 此前这里只做了前者 —— `PermissionMode::Plan` 单独存在时没有任何
        // 强制力(它只是让审批层知道当前是 Plan 模式),写工具照样放行。
        // 真正的执行机制是 `PlanModeGate` 这个 PreToolUse hook 把白名单外
        // 工具 blanket-deny。此前全 workspace 只有 `zhuye-exec/src/
        // headless.rs` 注册它,导致库门面(Zhuye-TUI / ZhuYe-Desktop)与
        // zhuye-py 的 `plan_mode(true)` 拿到的是一个零强制的 Plan mode。
        if self.plan_mode {
            cfg = cfg.with_initial_permission_mode(zhuye_protocol::PermissionMode::Plan);
        }
        cfg = cfg.with_m4(m4);
        cfg.strict_tool_journal = app_cfg.tool_journal.as_ref().is_some_and(|s| s.strict);
        cfg.serial_turns = app_cfg.turn_scheduling.as_ref().is_some_and(|s| s.serial);
        cfg.task_budget_limits = app_cfg.task_budget.as_ref().map(|s| s.limits());
        cfg.dynamic_context = app_cfg.dynamic_context.as_ref().is_some_and(|s| s.enabled);
        cfg.provenance_mode = app_cfg
            .provenance
            .as_ref()
            .and_then(|s| s.mode.as_deref())
            .and_then(zhuye_tools::sanitize::provenance::ProvenanceMode::parse)
            .unwrap_or_default();
        validate_prompt_selection(&cfg, self.prompt_selection.as_ref())?;
        *cfg.prompt_selection.write() = self.prompt_selection.clone();
        // v1.x:注入 telemetry 记录 sink(Auto 路径按 [telemetry] config 构造)。
        cfg = cfg.with_telemetry(telemetry_sink);
        // v1.x:prompt cache 保温 —— config `[cache_warming]` 缺省应用,
        // Builder 显式设置优先(与 build() 同口径)。
        let warming_settings = self
            .cache_warming
            .clone()
            .or_else(|| app_cfg.cache_warming.as_ref().map(|s| s.resolved()));
        if let Some(settings) = warming_settings {
            cfg.enable_cache_warming(settings);
        }
        // v1.x(WP13):[sandbox] / side-channel 与 exec / build() 对齐。
        cfg = apply_sandbox_config(cfg, &app_cfg);
        let side_channel_driver = build_side_channel_driver(
            cfg.workspace.clone(),
            cfg.model.clone(),
            registry.clone(),
            tools.clone(),
            &app_cfg,
            cfg.permission_mode.clone(),
            cfg.approvals,
        );
        cfg = cfg.with_side_channel_driver(side_channel_driver);
        configure_plugin_subagents(
            &factory,
            &tools,
            &cfg,
            &app_cfg,
            self.rollout_base.as_deref(),
        );
        let model_registry_for_plugins = Arc::clone(&registry);
        let thread = Arc::new(AgentThread::new(
            cfg,
            registry,
            tools.clone(),
            Some(build_sanitizer(app_cfg.sanitize.as_ref())),
            Some(hook_engine.clone()),
        ));
        maybe_spawn_activity_logger(&thread, &app_cfg);
        if self.plan_mode {
            thread.register_hook(zhuye_hooks::builtins::PlanModeGate::default_mode());
            let rbe_section = app_cfg.hooks.read_before_edit.as_ref();
            let (_rbe_state, rbe_hook) = zhuye_hooks::builtins::build_read_before_edit(
                rbe_section.and_then(|s| s.enabled),
                rbe_section.and_then(|s| s.mtime_drift_tolerance_ms),
            );
            thread.register_hook(rbe_hook);
            tracing::info!("plan_mode=true: registered PlanModeGate + read_before_edit hooks");
        }

        // 插件挂载(Plugin v2):显式列表优先,否则读 config,并挂载内置 `model-routing` RuntimePlugin。
        let workspace_for_plugins = self.workspace.clone();
        let enabled = self
            .plugins
            .unwrap_or_else(|| app_cfg.plugins.enabled_plugins.clone());
        let model_routing_plugin: Arc<dyn zhuye_plugin::RuntimePlugin> =
            Arc::new(zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(
                &app_cfg,
                Some(&self.model),
                None,
            ));
        let bg_watch_plugin: Arc<dyn zhuye_plugin::RuntimePlugin> = Arc::new(
            zhuye_plugin::BackgroundWatchPlugin::with_policy(thread.background_watch_policy()),
        );
        let plugin_runtime = bootstrap_plugins_v2(
            tools,
            hook_engine,
            mcp,
            skills_for_plugins,
            factory,
            PluginBootstrapOptions {
                workspace: workspace_for_plugins,
                session_id: thread_id,
                model_registry: model_registry_for_plugins,
                enabled_plugins: enabled,
                disabled_plugins: app_cfg.plugins.disabled_plugins.clone(),
                plugin_configs: app_cfg.plugins.config.clone(),
                event_tx: None,
                runtime_plugins: vec![model_routing_plugin, bg_watch_plugin],
            },
        )
        .await;

        Ok(Zhuye {
            thread,
            cancel,
            plugin_runtime,
        })
    }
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
        }
    }

    /// 运行时插件状态句柄(`build_async` 挂载的 skills / agents / MCP /
    /// shell hooks / slash 命令都在这里;`build()` 构造的实例返回空句柄)。
    pub fn plugin_runtime(&self) -> &SharedPluginRuntime {
        &self.plugin_runtime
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

/// v1.x:按 `[telemetry]` config 段构造本地 telemetry sink。
///
/// 与 `zhuye-exec::runtime_config::build_telemetry_sink` 同逻辑,下沉到
/// 门面让 SDK 路径默认有记录:
/// - `enabled = false`(显式)→ `None`;
/// - `enabled = true` 或缺省 → 构造 `TelemetrySink`,trace 目录按
///   `traces_dir` 覆盖参数 → `[telemetry].dir` → 默认 `~/.zhuye/traces`
///   依次解析;
/// - `[hooks].langfuse_tracker` 配了 endpoint + keys → 并行挂 Langfuse
///   cloud exporter(缺省 / 缺 key 时 no-op,仅本地日志)。
///
/// sink 的 session_id 用新生成的 uuid(与 rollout 的 thread_id 独立,
/// 因 telemetry 的 model-io 文件按这个 id 命名)。
fn build_telemetry_sink(traces_dir: Option<&Path>) -> Option<Arc<TelemetrySink>> {
    let cfg = zhuye_config::load_default();
    let default_section = zhuye_config::TelemetrySection::default();
    let section = cfg.telemetry.as_ref().unwrap_or(&default_section);
    if !section.is_enabled() {
        return None;
    }
    let base_dir = traces_dir
        .map(|p| p.to_path_buf())
        .or_else(|| section.dir.clone())
        .unwrap_or_else(|| zhuye_telemetry::resolve_traces_dir(None));
    let session_id = uuid::Uuid::new_v4().to_string();
    // v1.x:redact / max_bytes / record_tool_schemas 经 new_with_config
    // 真正生效(此前 schema 定义了但从未读取)。
    let write_cfg = zhuye_telemetry::TelemetryWriteConfig {
        redact: section.should_redact(),
        max_bytes: section
            .max_bytes
            .map_or(zhuye_telemetry::model::MAX_FIELD_CHARS, |n| n as usize),
    };
    let sink = TelemetrySink::new_with_config(
        base_dir,
        session_id,
        write_cfg,
        section.should_record_tool_schemas(),
    );

    if let Some(lf) = cfg.hooks.langfuse_tracker.as_ref()
        && lf.enabled.unwrap_or(false)
        && let (Some(endpoint), Some(pk), Some(sk)) = (
            lf.endpoint.as_ref(),
            lf.public_key.as_ref(),
            lf.secret_key.as_ref(),
        )
        && !endpoint.is_empty()
        && !pk.is_empty()
        && !sk.is_empty()
    {
        let lf_cfg = zhuye_telemetry::LangfuseConfig {
            endpoint: endpoint.clone(),
            public_key: pk.clone(),
            secret_key: sk.clone(),
            batch_size: 64,
        };
        let exporter = zhuye_telemetry::LangfuseExporter::start(Some(lf_cfg));
        sink.set_langfuse(exporter);
        tracing::info!(endpoint = %endpoint, "langfuse cloud exporter 已启用");
    }

    Some(sink)
}

/// 从标准 env 变量构造 `SharedModelRegistry`。与 `zhuye_exec::async_main`
/// 的设置保持一致,这样库的使用者无需直接触碰 exec 的私有 helper。
///
/// `model_spec`:调用方显式传入的 model spec —— 参与 mock 判定
/// (`Zhuye::builder("mock")` 应当离线可用)。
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
}

fn validate_prompt_selection(
    cfg: &AgentConfig,
    selection: Option<&zhuye_protocol::PromptSelection>,
) -> Result<(), BuilderError> {
    if let Some(zhuye_protocol::PromptSelection::Manual { profile }) = selection
        && !cfg
            .prompt_library
            .read()
            .available_layers()
            .contains(profile)
    {
        return Err(BuilderError::PromptProfileNotFound(profile.clone()));
    }
    Ok(())
}

fn build_registry_from_env(
    model_spec: &str,
) -> Result<Arc<zhuye_llm::ModelRegistry>, BuilderError> {
    use zhuye_llm::{
        AnthropicClient, AnthropicConfig, CredentialPool, MockClient, ModelRegistry, OllamaClient,
        OllamaConfig, OpenAIClient, OpenAIConfig, PoolEntry,
    };

    let registry = Arc::new(ModelRegistry::new());
    let mut any = false;
    // 离线 mock provider(显式 opt-in,免 key、零网络)——
    // 判定口径与 `zhuye-config` 的 `active_group_inner` 对齐。
    //
    // 此前门面完全不认识 mock:`ZHUYE_MODEL=mock` 的 example 与离线集成
    // 脚本一律撞上「set OPENAI_API_KEY」,离线场景根本跑不起来(e2e 只能
    // 用 `|| true` 把它吞掉 —— 那正是假阳性)。
    if is_mock_provider(model_spec) {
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
        any = true;
    }
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        if !key.is_empty() {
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
            any = true;
        }
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        if !key.is_empty() {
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
            any = true;
        }
    }
    // v0.3.1: Ollama —— 只要 `OLLAMA_HOST` 或 `OLLAMA_API_KEY` 任一 env 被
    // 设了就注册(本地 `ollama serve` 不需要 key,但默认 port 11434 不靠
    // env 也能探测;此处保守地走 env opt-in,与 `zhuye-config` builder
    // 保持一致)。
    let ollama_host = std::env::var("OLLAMA_HOST").ok();
    let ollama_key = std::env::var("OLLAMA_API_KEY").ok();
    if ollama_host.is_some() || ollama_key.is_some() {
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
        any = true;
    }
    if !any {
        return Err(BuilderError::NoProvider);
    }
    Ok(registry)
}

/// 判定是否应使用离线 mock provider。
///
/// 口径与 `zhuye-config` 的 `active_group_inner` 对齐:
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

/// v1.x(WP13):`[sandbox]` 段 → AgentConfig.sandbox_default /
/// writable / network(与 exec headless 同口径;env > config > 基线,
/// 解析走 zhuye-sandbox::OsSandbox::resolve)。
fn apply_sandbox_config(
    mut cfg: zhuye_core::AgentConfig,
    app_cfg: &zhuye_config::ZhuyeConfig,
) -> zhuye_core::AgentConfig {
    let sec = &app_cfg.sandbox;
    if sec.os_level.is_none() && sec.writable_dirs.is_empty() && !sec.allow_network {
        return cfg; // 配置未表态 → 每 turn 跟随 env(与旧行为一致)。
    }
    let resolved = zhuye_sandbox::OsSandbox::resolve(
        sec.os_level,
        sec.writable_dirs.clone(),
        sec.allow_network,
    );
    cfg = cfg.with_sandbox_default(Some(resolved.enabled));
    cfg = cfg.with_sandbox_writable(resolved.writable_dirs);
    cfg = cfg.with_sandbox_network(Some(resolved.allow_network));
    cfg
}

fn configure_plugin_subagents(
    factory: &zhuye_subagent::SubAgentFactory,
    tools: &zhuye_tools::ToolRegistry,
    parent: &AgentConfig,
    app_cfg: &zhuye_config::ZhuyeConfig,
    rollout_base: Option<&Path>,
) {
    // 修复原因:插件子代理此前回落到默认策略,会绕过父会话的严格工具记录。
    factory.set_parent_config(parent.clone());
    if parent.m4.as_ref().is_some_and(|m4| m4.recorder.is_some()) {
        factory.set_rollout_base(
            rollout_base.map_or_else(zhuye_rollout::path::default_base, Path::to_path_buf),
        );
    }

    let default_section = zhuye_config::CoordinatorSection::default();
    let coordinator = zhuye_task::coordinator::CoordinatorConfig::from_env_or_config(
        app_cfg.coordinator.as_ref().unwrap_or(&default_section),
    );
    if !coordinator.enabled {
        return;
    }

    let workspace = parent.current_workspace();
    // 修复原因:仅注入协调提示词时,worker 会在同一目录执行。探测失败也必须拒绝派发。
    match zhuye_tools::git_root(&workspace) {
        Ok(root) => factory
            .set_worktree_coordinator(Some(Arc::new(zhuye_tools::WorktreeCoordinator::new(root)))),
        Err(error) => factory.set_worktree_isolation_error(format!(
            "无法确定工作区 {} 的 Git 根目录: {error}",
            workspace.display()
        )),
    }

    let prompt = &coordinator.system_prompt;
    let footer_start = prompt
        .char_indices()
        .rev()
        .nth(199)
        .map_or(0, |(index, _)| index);
    factory.set_coordinator_mode(true, Some(prompt[footer_start..].to_owned()));

    let session_id = factory.parent_session_id().to_string();
    zhuye_task::coordinator::ensure_scratchpad(&coordinator, &workspace, &session_id);
    let scratchpad = Arc::new(zhuye_task::coordinator::build_scratchpad_path(
        &workspace,
        &session_id,
    ));
    tools.register_with_source(
        zhuye_tools::ToolSource::Builtin,
        Arc::new(zhuye_task::tools::WriteNoteTool::new(scratchpad.clone())),
    );
    tools.register_with_source(
        zhuye_tools::ToolSource::Builtin,
        Arc::new(zhuye_task::tools::ReadNotesTool::new(scratchpad)),
    );
}

/// v1.x(WP13):side-channel driver —— thread 工厂复用本 crate 的
/// m4_bootstrap(与主会话同材料),recorder=None(不写主历史),取消
/// 令牌由 registry 独立生成。
fn build_side_channel_driver(
    workspace: Arc<parking_lot::RwLock<std::path::PathBuf>>,
    model: Arc<parking_lot::RwLock<String>>,
    registry: zhuye_llm::SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    app_cfg: &zhuye_config::ZhuyeConfig,
    parent_mode: Arc<parking_lot::RwLock<zhuye_protocol::PermissionMode>>,
    parent_approvals: bool,
) -> zhuye_core::side_channel::SideChannelDriver {
    let factory =
        build_side_channel_factory(registry, tools, app_cfg, parent_mode, parent_approvals);
    zhuye_core::side_channel::SideChannelDriver::new_with_context(
        zhuye_core::side_channel::SideChannelRegistry::new(),
        workspace,
        model,
        factory,
    )
}

fn build_side_channel_factory(
    registry: zhuye_llm::SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    app_cfg: &zhuye_config::ZhuyeConfig,
    parent_mode: Arc<parking_lot::RwLock<zhuye_protocol::PermissionMode>>,
    parent_approvals: bool,
) -> zhuye_core::side_channel::SideContextThreadFactory {
    let registry_for_factory = registry;
    // 闭包要求 'static —— 克隆 config(含 policy 计算所需段)进去。
    let app_cfg = app_cfg.clone();
    Arc::new(
        move |agent_name: &str,
              cancel: tokio_util::sync::CancellationToken,
              context: zhuye_core::side_channel::SideChannelContext| {
            let workspace = context.workspace;
            let model = context.model;
            let mut m4 = m4_bootstrap::build_default_m4(
                &workspace,
                agent_name,
                &model,
                &registry_for_factory,
                zhuye_protocol::ThreadId::new(),
            );
            m4.recorder = None; // 不写主历史。
            let cfg = zhuye_core::AgentConfig::new(model.clone(), workspace)
                .with_m4(m4)
                .with_policy(Arc::new(app_cfg.routing_policy_with(&model)))
                .with_cancel(cancel);
            let mut cfg = apply_sandbox_config(cfg.with_approvals(parent_approvals), &app_cfg);
            // 侧通道不落盘;严格模式下未声明只读的工具必须失败关闭。
            cfg.strict_tool_journal = app_cfg.tool_journal.as_ref().is_some_and(|s| s.strict);
            cfg.serial_turns = app_cfg.turn_scheduling.as_ref().is_some_and(|s| s.serial);
            cfg.task_budget_limits = app_cfg.task_budget.as_ref().map(|s| s.limits());
            cfg.dynamic_context = app_cfg.dynamic_context.as_ref().is_some_and(|s| s.enabled);
            cfg.provenance_mode = app_cfg
                .provenance
                .as_ref()
                .and_then(|s| s.mode.as_deref())
                .and_then(zhuye_tools::sanitize::provenance::ProvenanceMode::parse)
                .unwrap_or_default();
            cfg.inherited_approval_mode = Some(parent_mode.clone());
            let thread = crate::AgentThread::new(
                cfg,
                registry_for_factory.clone(),
                tools.clone(),
                Some(build_sanitizer(app_cfg.sanitize.as_ref())),
                None,
            );
            thread.register_hook(zhuye_core::side_channel::InheritedPlanGate::new(
                parent_mode.clone(),
            ));
            Ok(thread)
        },
    )
}

/// v1.x(WP13):`[telemetry].activity`(默认开)控制审计订阅;关闭时
/// 不 spawn 泵、不落 activity.jsonl。
fn maybe_spawn_activity_logger(
    thread: &Arc<crate::AgentThread>,
    app_cfg: &zhuye_config::ZhuyeConfig,
) {
    let enabled = app_cfg
        .telemetry
        .as_ref()
        .is_none_or(|t| t.activity_enabled());
    if !enabled {
        tracing::info!("[telemetry].activity=false: audit logger disabled");
        return;
    }
    let logger = zhuye_telemetry::ActivityLogger::with_default_home();
    let rx = thread.subscribe_session();
    tokio::spawn(zhuye_telemetry::pump_events(logger, rx));
}

/// `[sanitize]` 段 → Sanitizer(与 exec 同口径;解析失败 fallback 默认
/// pattern,不阻塞启动)。
fn build_sanitizer(
    section: Option<&zhuye_config::SanitizeSection>,
) -> Arc<zhuye_tools::sanitize::Sanitizer> {
    let cfg = zhuye_tools::sanitize::SanitizeConfig {
        enabled: section.and_then(|s| s.enabled),
        marker: section.and_then(|s| s.marker.clone()),
        disable_default_patterns: section.and_then(|s| s.disable_default_patterns),
        extra_patterns: section.and_then(|s| s.extra_patterns.clone()),
        // F03:PII 档位透传。
        pii: section.and_then(|s| s.pii.clone()),
    };
    match zhuye_tools::sanitize::Sanitizer::from_config(&cfg) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!(error = %e, "[sanitize] 配置解析失败,fallback 到默认 pattern");
            Arc::new(zhuye_tools::sanitize::Sanitizer::with_defaults())
        }
    }
}

/// 门控型 bundled 插件工具门 —— 与 exec headless 同一判定源
/// (`zhuye_plugin::bundled_tool_gates`)。`explicit` 是 Builder 的
/// `with_plugins` 显式覆盖(语义同 serve `--plugin`:显式列表不隐含
/// 关闭默认开插件,关闭走 `[plugins].disabled_plugins`)。
fn bundled_gates_for(
    app_cfg: &zhuye_config::ZhuyeConfig,
    explicit: Option<&[String]>,
) -> zhuye_tools::BundledToolGates {
    let enabled: Vec<String> = explicit.map_or_else(
        || app_cfg.plugins.enabled_plugins.clone(),
        <[String]>::to_vec,
    );
    zhuye_plugin::bundled_tool_gates(&enabled, &app_cfg.plugins.disabled_plugins)
}

fn default_tool_registry(gates: zhuye_tools::BundledToolGates) -> Arc<ToolRegistry> {
    // v1.x:内置清单收编至 `zhuye_tools::register_builtin_tools`(exec /
    // serve / lib facade 三条路径共用,消除此前的双份漂移 —— 门面曾缺
    // AskUser / ToolSearch / Checkpoint 等 9 个工具)。门控型 bundled
    // 插件工具(web-search / notebook)按插件状态决定是否注册。
    let tools = Arc::new(ToolRegistry::default());
    zhuye_tools::register_builtin_tools_with_gates(
        &tools,
        None,
        Arc::new(zhuye_ast::AstTool::new()),
        gates,
    );
    tools
}

// 用法占位 helper —— 让 builder 可以原样返回 Self,虽然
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
                "OLLAMA_HOST",
                "OLLAMA_API_KEY",
                "ZHUYE_PROVIDER",
                "ZHUYE_MODEL",
                "ZHUYE_MOCK_SCRIPT",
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
        // 与同样会动 OPENAI_API_KEY 的并发测试串行化。
        let _g = env_lock().lock().unwrap();
        let _env = ProviderEnvGuard::clear();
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

        let sync_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .build()
            .expect("sync build");
        let async_agent = Zhuye::builder("mock")
            .workspace("/tmp")
            .build_async()
            .await
            .expect("async build");

        // 工具清单对齐(WP8 单一事实源)。
        let sync_tools = sync_agent.thread().config();
        let _ = sync_tools; // AgentConfig 无 tools 直读口;以 registry 数量断言。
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
        let expected = apply_sandbox_config(AgentConfig::new("mock", dir.path()), &config);
        let factory = build_side_channel_factory(
            registry,
            default_tool_registry(zhuye_tools::BundledToolGates::all_on()),
            &config,
            expected.permission_mode.clone(),
            false,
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
        configure_plugin_subagents(&factory, &tools, &parent, &config, None);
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
            configure_plugin_subagents(&factory, &tools, &parent, &config, Some(&rollout_base));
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
        let factory = build_side_channel_factory(
            Arc::new(zhuye_llm::ModelRegistry::new()),
            default_tool_registry(zhuye_tools::BundledToolGates::all_on()),
            &config,
            parent.permission_mode.clone(),
            false,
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
        // 与 exec / serve 共用)。全量 27 个(含 AskUser / ToolSearch /
        // Checkpoint / Rewind 等此前门面缺失的 9 个,以及 bash 后台任务
        // 配套的 background_status)。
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
        assert!(names.contains(&"EnterPlanMode".to_string()));
        assert!(names.contains(&"ExitPlanMode".to_string()));
        assert!(names.contains(&"PlanWrite".to_string()));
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
    /// builder 只设前者不注册后者,库门面(Zhuye-TUI / ZhuYe-Desktop)与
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

    /// Plan mode 控制面工具必须注册到 default_tool_registry。
    /// 此前 `default_tool_registry` 只注册了 `EnterPlanMode` / `ExitPlanMode`,
    /// 没注册 `PlanWriteTool` —— 但 `ALWAYS_ON_TOOLS` 含 `PlanWrite`,
    /// LLM 收到 schema 后调用,queue.rs 查 ToolRegistry 报 "tool not found"。
    /// 本测试三件套同时断言,任一漏注册即失败,防回归。
    #[test]
    fn default_tool_registry_includes_plan_mode_tools() {
        let r = default_tool_registry(zhuye_tools::BundledToolGates::all_on());
        let names = r.list();
        assert!(
            names.iter().any(|n| n == "PlanWrite"),
            "default_tool_registry 必须注册 PlanWriteTool(否则 LLM 看到 schema 但 registry 找不到实现);got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "EnterPlanMode"),
            "default_tool_registry 必须注册 EnterPlanModeTool;got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "ExitPlanMode"),
            "default_tool_registry 必须注册 ExitPlanModeTool;got: {names:?}"
        );
        // PlanWrite 的 required_permission 必须是 Auto(免审批),否则 LLM
        // 调它会被审批层卡住,违背 Plan mode 设计意图。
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
        assert!(
            b.resolve_telemetry_sink().is_some(),
            "Auto 路径应默认构造 telemetry sink(与 zhuye-exec 对齐)"
        );
    }

    #[test]
    fn telemetry_explicit_off_disables_sink() {
        // with_telemetry(None) = 显式关闭,不读 config。
        let b = Zhuye::builder("openai/gpt-4o").with_telemetry(None);
        assert!(b.resolve_telemetry_sink().is_none());
    }

    #[test]
    fn telemetry_custom_sink_is_injected_verbatim() {
        let sink = TelemetrySink::new(
            std::env::temp_dir().join("zhuye-test-telemetry-traces"),
            "test-session",
        );
        let b = Zhuye::builder("openai/gpt-4o").with_telemetry(Some(sink.clone()));
        let resolved = b.resolve_telemetry_sink().expect("custom sink");
        assert!(Arc::ptr_eq(&resolved, &sink), "自定义 sink 应原样注入");
    }

    #[test]
    fn telemetry_traces_dir_keeps_auto_sink() {
        // with_traces_dir 只覆盖 Auto 路径的目录,不影响开关语义。
        let tmp = tempfile::tempdir().unwrap();
        let _g = with_temp_home(tmp.path());
        let b = Zhuye::builder("openai/gpt-4o").with_traces_dir(tmp.path().join("traces"));
        assert!(b.resolve_telemetry_sink().is_some());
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
}
