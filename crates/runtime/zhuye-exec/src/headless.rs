//! headless 会话 bootstrap —— `zhuye exec` 与 `zhuye serve` 的共享装配层。
//!
//! v1.3 SDK:原 `async_main` 的装配段(config / hooks / registry / 工具 /
//! task / MCP / LSP / plugin / reload)抽取为三个可复用函数,exec 与
//! serve 共用,保证两条入口的行为不再漂移:
//!
//! - [`bootstrap_common`]:config 加载 + tracing + 工具注册表 + 取消令牌
//!   + workspace 解析(两个分支的前半段);
//! - [`bootstrap_normal`]:普通分支后半段(M4/M5 bootstrap、AgentThread、
//!   cron、hooks、MCP/LSP/plugin、reload drainer);
//! - [`bootstrap_resumed`]:resume 分支(回放历史 + 最小依赖)。

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zhuye_config::ConfigWatcher;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::ModelRegistry;
use zhuye_mcp::McpConnectionManager;
use zhuye_plugin::runtime::{PluginBootstrapOptions, SharedPluginRuntime, bootstrap_plugins_v2};
use zhuye_protocol::{Event, EventMsg, Submission, ThreadId};
use zhuye_task::coordinator::CoordinatorConfig;
use zhuye_tools::{Sanitizer, ToolRegistry, ToolSource};

use crate::bootstrap::{
    ResumeBundle, bootstrap_lsp, bootstrap_m4, bootstrap_m5, bootstrap_m6, bootstrap_resume,
    register_exec_m4_tools,
};
use crate::jsonl::JsonlWriter;
use crate::reload::spawn_reload_task;
use crate::runtime_config::{
    apply_coordinator_from_config, build_sanitizer, build_telemetry_sink, init_tracing,
};

/// headless bootstrap 的公共参数(exec / serve 各自的 args 投影)。
#[derive(Debug, Clone, Default)]
pub struct HeadlessArgs {
    /// Agent 定义名(默认 `"default"`)。
    pub agent: Option<String>,
    /// 任务 / 团队用内存 store(不落盘)。
    pub ephemeral_tasks: bool,
    pub ephemeral_teams: bool,
    /// 从 cwd 向上探测项目根作为工作区。
    pub auto_root: bool,
    /// 启动即进入 Plan mode(只读)。
    pub plan_mode: bool,
    /// v1.11 基建#11:显式完全托管模式(`--full-auto` / `--yolo`)——
    /// 会话以 `PermissionMode::Bubble` 启动。与 `plan_mode` 互斥
    /// (clap 层 enforce)。
    pub full_auto: bool,
    /// 内置 hook 仅在 `[hooks].enabled` 显式列出时启用(serve 用)。
    /// exec / TUI 保持「未配置 = 全部启用」;serve 是 SDK 嵌入入口,
    /// 默认启用 `verification` 之类 Stop hook 会在宿主 cwd 跑
    /// `cargo test`,对宿主进程既慢又不可预期。
    pub hooks_explicit_only: bool,
    /// 显式插件 id 列表(`serve --plugin <id>` 可多次)。`None` /
    /// 空 = 按 config 的 `[plugins].enabled_plugins` 挂载(默认);
    /// 非空 = **显式覆盖**配置(SDK 嵌入方按需精确加载,不读全局开关)。
    pub plugins: Option<Vec<String>>,
}

/// 解析插件挂载列表:显式 `--plugin` 覆盖优先,否则用 config。
///
/// 注:覆盖只作用于本次启动装配;若运行中 config 的 `[plugins]` 段
/// 发生热重载,同步目标仍是 config 列表(见 `reload.rs`)—— 显式
/// 加载是进程级语义,不回写配置。
pub fn resolve_enabled_plugins(
    args: &HeadlessArgs,
    cfg: &zhuye_config::ZhuyeConfig,
) -> Vec<String> {
    match args.plugins.as_deref() {
        Some(list) if !list.is_empty() => list.to_vec(),
        _ => cfg.plugins.enabled_plugins.clone(),
    }
}

/// v1.10 功能2:goal + 队列模式的交付插件名。
/// `zhuye plugin install plugins/goal-queue && zhuye plugin enable goal-queue`
/// 后,headless 装配 `goal` / `queue` 工具并启动队列 driver。
pub const GOAL_QUEUE_PLUGIN: &str = "goal-queue";

/// v1.12 智能切换的交付插件名。门控判定与 goal-queue 同一套
/// `bundled_plugin_enabled` 语义(默认开;`disabled_plugins` 显式禁用)。
pub const SMART_SWITCH_PLUGIN: &str = "smart-switch";

/// enabled 列表里的条目形如 `goal-queue@inline` / `goal-queue@user`,
/// 取 `@` 前的名字比对。判定委托 `zhuye_plugin::bundled_plugin_enabled`
/// (goal-queue 在 bundled 默认表中登记为默认关,显式启用才开;
/// `[plugins].disabled_plugins` 显式禁用同样生效 —— 与其余门控插件
/// 共用同一套语义)。
pub fn goal_queue_plugin_enabled(enabled: &[String], disabled: &[String]) -> bool {
    zhuye_plugin::bundled_plugin_enabled(GOAL_QUEUE_PLUGIN, enabled, disabled)
}

/// v1.10 功能2:`goal-queue` 插件启用时注册 `queue` / `goal` 工具并启动
/// 队列 driver(事件驱动串行消费,持久化到 `~/.zhuye/queue/<session>.json`)。
/// 未启用时 no-op —— goal 模式的 Op 路径(`Op::EnterGoalMode`)不受影响,
/// 插件只是给 headless / SDK 侧的模型补上工具入口。
#[allow(clippy::too_many_arguments)]
fn wire_goal_queue_plugin(
    enabled: &[String],
    disabled: &[String],
    tools: &Arc<ToolRegistry>,
    thread: &Arc<AgentThread>,
    goal_slot: Arc<parking_lot::RwLock<Option<Arc<zhuye_goal::GoalController>>>>,
    thread_id: zhuye_protocol::ThreadId,
) {
    if !goal_queue_plugin_enabled(enabled, disabled) {
        return;
    }
    // 队列:完成信号走 per-turn 事件监视(出队时经 `AgentThread::submit`
    // 拿到该 submission 的事件通道,在 TurnComplete / TurnAborted / 通道
    // 关闭时按任务 id 结清)—— Stop hook 覆盖不到绕过 check_stop 的结束
    // 路径(凭证耗尽 / 预算耗尽 / Interrupt),曾致 active 任务永久卡
    // Running。driver 周期 tick 只作兜底。
    // v1.11 基建#6:goal 探针 —— driver 每个 goal turn 结束后读共享
    // `AgentConfig.goal` 槽的 controller 快照,决定续跑 / 结清;
    // zhuye-stream(integrations 层)不依赖 zhuye-core,经闭包解耦。
    let scheduler = {
        let thread_for_queue = Arc::clone(thread);
        let submitter: zhuye_stream::TurnSubmitter = Arc::new(move |sub| {
            let t = Arc::clone(&thread_for_queue);
            Box::pin(async move { Some(t.submit(sub).await.into_receiver()) })
        });
        let probe_slot = goal_slot.clone();
        let probe: zhuye_stream::GoalProbe = Arc::new(move || {
            let controller = probe_slot.read().clone();
            match controller.as_ref().and_then(|c| c.snapshot()) {
                // 活跃(或 Paused 等):state 仍在,直接映射。
                Some(state) => zhuye_stream::GoalProbeSnapshot {
                    status: goal_status_to_probe(state.status),
                    turns: state.turn_count,
                },
                // state 已 clear:终态记忆区分 met / blocked / 预算尽;
                // 无记忆 = 未进入 / 已退出(None)。
                None => {
                    let controller = controller.as_ref();
                    zhuye_stream::GoalProbeSnapshot {
                        status: controller
                            .and_then(|c| c.outcome())
                            .map_or(zhuye_stream::GoalProbeStatus::None, goal_status_to_probe),
                        turns: 0,
                    }
                }
            }
        });
        let mut s = zhuye_stream::QueueScheduler::new(Some(thread.submission_sender()), thread_id)
            .with_turn_submitter(submitter)
            .with_goal_probe(probe);
        if let Some(base) = zhuye_stream::default_queue_base() {
            s = s.with_store(zhuye_stream::queue_store_path_for(&base, &thread_id));
        }
        Arc::new(s)
    };
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(crate::QueueTool::new(scheduler.clone())),
    );
    let queue_driver = (*scheduler).clone().start(2);
    tokio::spawn(async move {
        let _handle = queue_driver;
        std::future::pending::<()>().await;
    });
    // goal:共享 `AgentConfig.goal` 槽读状态;enter/exit 经 submission
    // 通道提交 Op(引擎构造 controller,复用校验/3-strike/预算语义)。
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(crate::GoalTool::new(thread.submission_sender(), goal_slot)),
    );
    tracing::info!(session_id = %thread_id, "goal-queue plugin wired (queue + goal tools)");
}

/// v1.11 基建#6:`GoalStatus` → 队列探针状态映射(goal probe 闭包用)。
fn goal_status_to_probe(status: zhuye_goal::GoalStatus) -> zhuye_stream::GoalProbeStatus {
    match status {
        zhuye_goal::GoalStatus::Active => zhuye_stream::GoalProbeStatus::Active,
        zhuye_goal::GoalStatus::Paused => zhuye_stream::GoalProbeStatus::Paused,
        zhuye_goal::GoalStatus::Blocked => zhuye_stream::GoalProbeStatus::Blocked,
        zhuye_goal::GoalStatus::BudgetLimited => zhuye_stream::GoalProbeStatus::BudgetLimited,
        zhuye_goal::GoalStatus::Complete => zhuye_stream::GoalProbeStatus::Complete,
    }
}

/// [`bootstrap_common`] 的产物:两个分支后续装配都要用的共享句柄。
pub struct HeadlessCommon {
    pub initial_cfg: zhuye_config::ZhuyeConfig,
    pub config_path: PathBuf,
    pub registry: Arc<ModelRegistry>,
    pub hook_engine: Arc<zhuye_hooks::HookEngine>,
    pub sanitizer: Arc<Sanitizer>,
    /// v1.x:prompt injection guard(F01 起默认开启;`[prompt_guard]
    /// enabled = false` / env `ZHUYE_PROMPT_GUARD=0` 关闭,None = 关闭)。
    pub prompt_guard: Option<Arc<zhuye_sanitize::prompt_guard::PromptGuard>>,
    /// F01:guard 裁决统计(定义侧已挂 `tools`,输出侧经 AgentConfig
    /// 进 queue;两处共享同一实例)。guard 关闭时为 `None`。
    pub guard_stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    pub tools: Arc<ToolRegistry>,
    pub task_manager: Arc<zhuye_task::TaskManager>,
    pub cancel: CancellationToken,
    pub workspace: PathBuf,
    /// `"provider/model"` 形式的完整 spec。
    pub model: String,
    pub watcher: ConfigWatcher,
    /// reload / MCP / LSP 生命周期事件的公共通道(消费者由各分支自定)。
    pub reload_tx: mpsc::Sender<Event>,
    /// `reload_tx` 的接收端，新建和恢复会话均桥接到 stdout。
    pub(crate) _reload_rx: ReloadRxHandle,
    /// v1.x(tool-defer 门控插件,默认关):MCP 工具按需加载开关。
    /// `bootstrap_normal` / `bootstrap_resumed` 据此设置 `AgentConfig`。
    pub tool_defer_enabled: bool,
}

/// [`bootstrap_normal`] / [`bootstrap_resumed`] 的产物。
pub struct HeadlessSession {
    pub thread: Arc<AgentThread>,
    pub tools: Arc<ToolRegistry>,
    /// resume 分支回放进 thread 的历史消息数(普通分支为 0)。exec 用它
    /// 拼合成 reminder 文案;serve 忽略。
    pub prior_messages: usize,
    /// v1.x:输入守恒对账 —— 崩溃窗口里未完成 turn 的输入条数。
    /// `resumed_prompt` 据此在续跑提示中显式告知(永不自动重放)。
    pub unsettled_inputs: usize,
    /// 运行时插件状态 —— exec / serve 用它在 submit 前展开
    /// `/plugin:ns:name args` 形式的 slash 命令(`expand_user_input`)。
    pub plugin_runtime: SharedPluginRuntime,
    /// v1.12 智能切换编排器(smart-switch 门控插件启用且声明了 quota
    /// 时 `Some`)。serve_main 据此启动主动轮询任务(GroupDrained 事件
    /// 要走 stdout drainer,故装配在 serve 层而非 bootstrap);exec
    /// 一次性运行不轮询,读快照走 `tracker.check_via_api`。
    pub smart_switch: Option<Arc<zhuye_llm::SmartSwitchController>>,
}

/// 装配公共前半段:config → tracing → 工具注册表 → task manager →
/// 取消令牌 → workspace。与原 `async_main` 步骤 0-3 逐行对应。
pub async fn bootstrap_common(args: &HeadlessArgs) -> anyhow::Result<HeadlessCommon> {
    // 0. 尽早加载配置,让 `init_tracing` 能按 [analytics] 决定是否启用 OTLP。
    let config_path = zhuye_config::default_config_path()
        .ok_or_else(|| anyhow::anyhow!("HOME unset; cannot locate config directory"))?;
    let initial_cfg = zhuye_config::load_default_for_runtime()?;
    init_tracing(initial_cfg.analytics.as_ref());

    // `[sanitize]` 段接到 queue 的脱敏 pass;失败 → warn + fallback 默认。
    let sanitizer = build_sanitizer(initial_cfg.sanitize.as_ref());

    // F01:`[prompt_guard]` 由 opt-in 转默认开启（委托 `zhuye_session`）。
    let (prompt_guard, guard_stats) = zhuye_session::resolve_prompt_guard(&initial_cfg);

    // 从 `~/.zhuye/config.toml [hooks]` 段构建 HookEngine(含 builtin +
    // 插件 hook),AgentThread 与 TaskManager 共享同一份（委托 `zhuye_session`）。
    let plugin_enabled_ids = resolve_enabled_plugins(args, &initial_cfg);
    let plugin_disabled_ids = initial_cfg.plugins.disabled_plugins.clone();
    let hook_engine = zhuye_session::build_hook_engine(
        &initial_cfg,
        args.hooks_explicit_only,
        &plugin_enabled_ids,
        &plugin_disabled_ids,
        &[],
    );

    // 1. ModelRegistry(env 兜底;v1.3 起 `ZHUYE_MODEL=mock` 可离线注册
    //    mock provider)+ 热重载 watcher。
    let registry = Arc::new(ModelRegistry::new());
    initial_cfg
        .apply_to_registry(&registry)
        .map_err(|e| anyhow::anyhow!("failed to build provider from config: {e}"))?;
    // 无 provider / 无显式 model 都要 fail-fast 且报因可读 —— 不再回落
    // 内置默认模型名(打向第三方兼容端点只会得到难诊断的远端错误)。
    if initial_cfg.active_group().is_none() {
        anyhow::bail!(
            "no model group configured: declare a [[model_group]] and set [active].group in {}, \
             or set OPENAI_API_KEY/ANTHROPIC_API_KEY env, or ZHUYE_MODEL=mock",
            config_path.display()
        );
    }
    // `model = "free"` 这类**运行时才知道**的值(从 provider 清单里挑一个
    // 免费模型)在此解析成真实 id —— 之后 `AgentConfig.model` 拿到的永远是
    // 具体模型,事件流 / tracing 里也不会出现 "free" 这种占位。
    let model = zhuye_config::resolve_model_spec(&initial_cfg, &registry)
        .await
        .map_err(|e| anyhow::anyhow!("failed to resolve model: {e}"))?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no model configured for the active model group: set the group's model \
                 or a [[model_group.credentials]].model entry in {} (or ZHUYE_MODEL env)",
                config_path.display()
            )
        })?;

    // v1.10 功能3:`apply_to_registry` 用静态 spec 灌窗口覆盖表;动态模型
    // (`model = "free"`)解析出的真实 id 可能不同 → 在此按最终 spec 重灌,
    // 让 `[model].context_window` 精确键到最终模型。
    zhuye_llm::set_context_window_overrides(
        &initial_cfg.effective_context_window_overrides(&model),
    );

    // v1.5 实战修复:新用户首次运行(HOME 下无 `~/.zhuye/`)时,notify
    // watcher 要求被监听路径存在,否则 bootstrap 直接失败。先确保父目录
    // 存在(与 login 写配置时的目录语义一致)。
    if let Some(parent) = config_path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!("failed to create config dir {}: {e}", parent.display())
        })?;
    }
    let watcher = ConfigWatcher::spawn(config_path.clone(), initial_cfg.clone()).map_err(|e| {
        anyhow::anyhow!(
            "failed to spawn config watcher at {}: {e}",
            config_path.display()
        )
    })?;
    // `ConfigReloaded` 事件的专用 channel;消费者由各分支接。
    let (reload_tx, reload_rx) = mpsc::channel::<Event>(8);
    // 把 reload_rx 存进 HeadlessCommon 之外单独带回 —— 直接作为字段携带
    // Receiver 会让 HeadlessCommon 无法 Clone;这里包成消费端句柄。
    let reload_rx = ReloadRxHandle(reload_rx);

    // 2. 工具注册表(builtin 全量注册 —— 单一事实源 `zhuye_session::default_tool_registry`)。
    let ask_uq_max = initial_cfg
        .ask_user_question
        .as_ref()
        .and_then(|s| s.resolved())
        .map(|r| r.max_questions as u32);
    let gates = zhuye_plugin::bundled_tool_gates(&plugin_enabled_ids, &plugin_disabled_ids);
    let tools = zhuye_session::default_tool_registry(ask_uq_max, gates);
    // F01:guard 接到注册表 —— 后续 MCP / plugin / runtime 工具注册时扫描定义。
    tools.set_prompt_guard(prompt_guard.clone(), guard_stats.clone());

    // task 系统:默认 FileTaskStore 持久化,`--ephemeral-*` / HOME 缺失
    // 时降级内存后端。
    let task_store: Arc<dyn zhuye_task::TaskStore> = if args.ephemeral_tasks {
        Arc::new(zhuye_task::InMemoryTaskStore::default())
    } else {
        match zhuye_task::FileTaskStore::with_default_home() {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "FileTaskStore 初始化失败,降级到 InMemoryTaskStore"
                );
                Arc::new(zhuye_task::InMemoryTaskStore::default())
            }
        }
    };
    let team_store: Arc<dyn zhuye_task::TeamStore> = if args.ephemeral_teams {
        Arc::new(zhuye_task::InMemoryTeamStore::default())
    } else {
        match zhuye_task::FileTeamStore::with_default_home() {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "FileTeamStore 初始化失败,降级到 InMemoryTeamStore"
                );
                Arc::new(zhuye_task::InMemoryTeamStore::default())
            }
        }
    };
    let task_manager = Arc::new(
        zhuye_task::TaskManager::new(task_store, team_store).with_hook_engine(hook_engine.clone()),
    );
    zhuye_task::register_task_tools(&tools, task_manager.clone());

    // v1.4 D1:tokenizer feature 开启时注册 tiktoken 全局估算器
    // (set-once;失败仅 warn,回退启发式,不阻塞启动)。
    #[cfg(feature = "tokenizer")]
    match zhuye_compact::global_tiktoken_estimator() {
        Ok(est) => {
            if zhuye_compact::set_global_estimator(est) {
                tracing::info!("tiktoken estimator registered (tokenizer feature)");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "tiktoken estimator init failed; using heuristic");
        }
    }

    // 3. Ctrl-C 取消令牌 + workspace 解析。
    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        });
    }
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let workspace = if args.auto_root {
        zhuye_core::detect_project_root(&workspace)
    } else {
        workspace
    };

    Ok(HeadlessCommon {
        initial_cfg,
        config_path,
        registry,
        hook_engine,
        sanitizer,
        prompt_guard,
        guard_stats,
        tools,
        task_manager,
        cancel,
        tool_defer_enabled: gates.tool_defer,
        workspace,
        model,
        watcher,
        reload_tx,
        _reload_rx: reload_rx,
    })
}

/// `HeadlessCommon` 内部携带的 reload 接收端句柄。
///
/// `bootstrap_normal` / `bootstrap_resumed` 消费它(桥接到 stdout);
/// `HeadlessCommon` 被 drop 时接收端一并释放,reload task 的发送端
/// send 失败后自然退出,不会泄漏。
pub(crate) struct ReloadRxHandle(pub(crate) mpsc::Receiver<Event>);

fn exec_side_channel_post_m4_hook() -> zhuye_session::SideChannelPostM4Hook {
    Arc::new(|side_tools, m4_out, agent_name, thread_id| {
        register_exec_m4_tools(side_tools, m4_out, agent_name, thread_id);
    })
}

/// v1.11 基建#11 / v1.x plan-mode:会话初始权限模式选择(纯函数,便于单测)。
/// `--full-auto` → Bubble(通知式自动批准)。不用 Bypass —— 它被 v1.3 安全
/// 基线降级拦截,Bubble 是可达的「从不询问」语义(高危工具仍强制审批)。
/// 否则 `--plan-mode` → Plan;默认 Auto。
fn initial_permission_mode(full_auto: bool, plan_mode: bool) -> zhuye_protocol::PermissionMode {
    if full_auto {
        zhuye_protocol::PermissionMode::Bubble
    } else if plan_mode {
        zhuye_protocol::PermissionMode::Plan
    } else {
        zhuye_protocol::PermissionMode::Auto
    }
}

/// 读取 cron driver tick 间隔;缺省 30 秒,允许测试和运维调小。
fn cron_tick_secs() -> u64 {
    const DEFAULT: u64 = 30;
    std::env::var("ZHUYE_CRON_TICK_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(DEFAULT, |secs: u64| secs.clamp(1, 3600))
}

/// v1.11 基建#8(重构):后台记忆整理节流 —— env
/// `ZHUYE_MEMORY_CONSOLIDATE_SECS`(秒;0 = 关闭;缺省 / 非法值 = 默认
/// 300;上限 86400 防误配)。
fn memory_consolidate_interval_secs() -> u64 {
    const DEFAULT: u64 = 300;
    match std::env::var("ZHUYE_MEMORY_CONSOLIDATE_SECS") {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT).min(86_400),
        Err(_) => DEFAULT,
    }
}

/// v1.11 基建#8(重构):后台记忆整理任务 —— **纯 exec 层时间节流**,
/// 不订阅引擎事件(TurnComplete 只走 per-turn 通道,session 订阅者
/// 收不到;精确的「每 N turns」语义在 core 无免费挂点)。
///
/// 归属说明:「定期整理」是宿主侧的运维特性,核心层只提供
/// `Consolidator` 幂等纯函数(无变化不写盘);interval / 触发全部留在
/// 本层,保证引擎循环稳定。`secs == 0` 显式关闭。
fn spawn_memory_consolidation_task(workspace: &std::path::Path, agent_name: &str) {
    // v1.11 M5a:sqlite 记忆后端下禁用后台文件整理 —— 它直接改写
    // MEMORY.md,会绕过条目版本库(投影以 DB 为准,下次对账还会把
    // 整理结果当外部编辑导回来);条目唯一性由 sqlite 写入路径保证。
    if zhuye_memory::backend_from_env() == zhuye_memory::MemoryBackend::Sqlite {
        tracing::info!("sqlite 记忆后端:后台文件整理任务禁用(条目唯一性由写入路径保证)");
        return;
    }
    let secs = memory_consolidate_interval_secs();
    if secs == 0 {
        return;
    }
    let user_data_dir = zhuye_config::data_path_or_relative(&[]);
    let consolidator = Arc::new(zhuye_memory::Consolidator::new(
        Arc::new(zhuye_memory::FileMemoryStore::with_user_data_dir(
            workspace,
            &user_data_dir,
        )),
        agent_name,
    ));
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // interval 首 tick 立即返回 —— 首轮 run 跳过(会话刚开始,文件
        // 尚未形成;冷启动空跑虽幂等但无意义)。
        interval.tick().await;
        loop {
            interval.tick().await;
            let c = consolidator.clone();
            // spawn_blocking:文件 I/O 不阻塞事件流;失败仅记日志
            // (Consolidator::run 内部已逐 scope 降级)。
            let _ = tokio::task::spawn_blocking(move || c.run()).await;
        }
    });
    tracing::info!(secs, agent = %agent_name, "memory consolidation task spawned");
}

/// 读取 autopilot driver tick 间隔;缺省 30 秒,允许测试和运维调小
/// (与 `cron_tick_secs` 同款 env 口径)。
fn autopilot_tick_secs() -> u64 {
    const DEFAULT: u64 = 30;
    std::env::var("ZHUYE_AUTOPILOT_TICK_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(DEFAULT, |secs: u64| secs.clamp(1, 3600))
}

/// v1.x:Autopilot 真实调度 driver(`~/.zhuye/autopilot/config.json`
/// opt-in)。注入走 `fire_if_due` + `submission_sender`(与 cron 同款
/// orphan 转发路径,事件同时到 stdout 与终态 watcher);终态回填用
/// 会话订阅里 fire 之后的第一个 turn 终态 / error 事件。
///
/// 简化语义(文档化):autopilot 面向默认会话的无人值守执行;若客户端
/// 回合与注入回合并发,回填可能取到先到者的终态 —— max_concurrent
/// 占位仍在,不会双发。首 tick 延后一个间隔:interval 的首次 tick 在
/// spawn 后立即触发,而 serve 的会话订阅此时可能尚未建立(实测竞态),
/// 且与「配置保存后从下一个 schedule 点开始」语义一致。
fn spawn_autopilot_driver(thread: &Arc<AgentThread>) {
    let manager = zhuye_stream::autopilot::shared_manager(zhuye_config::data_path_or_relative(&[
        "autopilot",
    ]));
    let tx = thread.submission_sender();
    let mut session_rx = thread.subscribe_session();
    let tick = autopilot_tick_secs();
    // 在途运行登记表:按提交途径区分主会话队列与具名 agent side-channel,
    // 在发送 `Submission` 前预登记,避免唤醒 watcher 时出现事件抢跑。
    #[derive(Default)]
    struct AutopilotInFlight {
        turn_runs: std::collections::VecDeque<String>,
        pending_side_subs: std::collections::HashMap<String, String>,
        active_side_channels: std::collections::HashMap<String, String>,
    }
    let in_flight = std::sync::Arc::new(std::sync::Mutex::new(AutopilotInFlight::default()));
    let fire_manager = manager.clone();
    let fire_in_flight = in_flight.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(tick));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let Ok(Some((config, run))) = fire_manager.reserve_due_run() else {
                continue;
            };
            if run.status != zhuye_stream::autopilot::AutopilotRunStatus::InProgress {
                continue;
            }
            let (sub, is_side_channel) = zhuye_stream::autopilot::submission_for_config(&config);
            let sub_id = sub.id.clone();
            {
                let mut guard = fire_in_flight.lock().expect("in_flight lock poisoned");
                if is_side_channel {
                    guard
                        .pending_side_subs
                        .insert(sub_id.clone(), run.id.clone());
                } else {
                    guard.turn_runs.push_back(run.id.clone());
                }
            }
            if tx.send(sub).await.is_err() {
                let mut guard = fire_in_flight.lock().expect("in_flight lock poisoned");
                if is_side_channel {
                    guard.pending_side_subs.remove(&sub_id);
                } else {
                    guard.turn_runs.retain(|id| id != &run.id);
                }
                drop(guard);
                let _ = fire_manager.finalize_run(
                    &run.id,
                    zhuye_stream::autopilot::AutopilotRunStatus::Failed,
                    Some("autopilot submission channel unavailable".into()),
                );
            }
        }
    });
    // 终态回填:主会话回合按 `TurnComplete` / `TurnAborted` 队列顺序回填;
    // 具名 agent side-channel 按 `SideChannelStarted` -> `SideChannelFinished`
    // (`side_id` 或 sync error 的 `ev.id`)精确归属 run_id。
    let watcher_manager = manager;
    let watcher_in_flight = in_flight;
    tokio::spawn(async move {
        let mut failure: Option<String> = None;
        while let Some(ev) = session_rx.recv().await {
            match &ev.msg {
                EventMsg::TurnComplete(_) => {
                    let run_id = watcher_in_flight
                        .lock()
                        .expect("in_flight lock poisoned")
                        .turn_runs
                        .pop_front();
                    let Some(run_id) = run_id else {
                        continue;
                    };
                    let _ = watcher_manager.finalize_run(
                        &run_id,
                        if failure.is_none() {
                            zhuye_stream::autopilot::AutopilotRunStatus::Success
                        } else {
                            zhuye_stream::autopilot::AutopilotRunStatus::Failed
                        },
                        failure.take(),
                    );
                    failure = None;
                }
                EventMsg::TurnAborted(_) => {
                    let run_id = watcher_in_flight
                        .lock()
                        .expect("in_flight lock poisoned")
                        .turn_runs
                        .pop_front();
                    let Some(run_id) = run_id else {
                        continue;
                    };
                    let _ = watcher_manager.finalize_run(
                        &run_id,
                        zhuye_stream::autopilot::AutopilotRunStatus::Failed,
                        Some("autopilot turn aborted".into()),
                    );
                    failure = None;
                }
                EventMsg::Error(e) => {
                    failure = Some(e.message.clone());
                }
                EventMsg::SideChannelStarted(zhuye_protocol::SideChannelEvent::Started {
                    id: side_id,
                    ..
                }) => {
                    let mut guard = watcher_in_flight.lock().expect("in_flight lock poisoned");
                    if let Some(run_id) = guard.pending_side_subs.remove(&ev.id) {
                        guard.active_side_channels.insert(side_id.clone(), run_id);
                    }
                }
                EventMsg::SideChannelFinished(sc) => {
                    let side_id = match sc {
                        zhuye_protocol::SideChannelEvent::Started { id, .. }
                        | zhuye_protocol::SideChannelEvent::Done { id, .. }
                        | zhuye_protocol::SideChannelEvent::Cancelled { id, .. }
                        | zhuye_protocol::SideChannelEvent::Error { id, .. } => id,
                    };
                    let run_id = {
                        let mut guard = watcher_in_flight.lock().expect("in_flight lock poisoned");
                        guard
                            .active_side_channels
                            .remove(side_id)
                            .or_else(|| guard.pending_side_subs.remove(&ev.id))
                    };
                    let Some(run_id) = run_id else {
                        continue;
                    };
                    let (status, err) = match sc {
                        zhuye_protocol::SideChannelEvent::Done { .. } => {
                            (zhuye_stream::autopilot::AutopilotRunStatus::Success, None)
                        }
                        zhuye_protocol::SideChannelEvent::Cancelled { .. } => (
                            zhuye_stream::autopilot::AutopilotRunStatus::Failed,
                            Some("autopilot side-channel cancelled".into()),
                        ),
                        zhuye_protocol::SideChannelEvent::Error { message, .. } => (
                            zhuye_stream::autopilot::AutopilotRunStatus::Failed,
                            Some(message.clone()),
                        ),
                        zhuye_protocol::SideChannelEvent::Started { .. } => continue,
                    };
                    let _ = watcher_manager.finalize_run(&run_id, status, err);
                }
                _ => {}
            }
        }
    });
    tracing::info!(tick_secs = tick, "autopilot driver started");
}

/// 转发配置及 MCP 生命周期事件，每次单独持有 stdout 锁以避免阻塞主输出。
fn spawn_reload_drainer(mut rx: mpsc::Receiver<Event>) {
    let (sync_tx, sync_rx) = std::sync::mpsc::channel::<Event>();
    std::thread::spawn(move || {
        for event in sync_rx {
            let mut writer = JsonlWriter::new(std::io::stdout().lock());
            if let Err(e) = writer.write_event(&event) {
                tracing::warn!(error = %e, "config-reload jsonl write failed; dropping");
                break;
            }
        }
        tracing::debug!("config-reload drainer thread exited");
    });
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if sync_tx.send(event).is_err() {
                break;
            }
        }
    });
}

/// 统一会话后半段装配（normal 与 resume 共用单一路径，彻底消除两条分支间的漂移）。
async fn bootstrap_session(
    common: HeadlessCommon,
    args: &HeadlessArgs,
    resume: Option<ResumeBundle>,
) -> anyhow::Result<HeadlessSession> {
    let HeadlessCommon {
        initial_cfg,
        config_path,
        registry,
        hook_engine,
        sanitizer,
        prompt_guard,
        guard_stats,
        tools,
        task_manager,
        cancel,
        workspace,
        model,
        watcher,
        reload_tx,
        _reload_rx: ReloadRxHandle(reload_rx),
        tool_defer_enabled,
    } = common;

    let is_resumed = resume.is_some();
    let thread_id = resume.as_ref().map_or_else(ThreadId::new, |b| b.thread_id);
    let agent_name = args.agent.as_deref().unwrap_or("default");
    let telemetry_sink = build_telemetry_sink(&initial_cfg, None);
    let compact_prefix_slot: zhuye_core::config::CompactPrefixSlot =
        Arc::new(parking_lot::RwLock::new(None));
    let m4 = bootstrap_m4(
        &workspace,
        &tools,
        agent_name,
        &model,
        &registry,
        thread_id,
        initial_cfg.compact.trigger_tokens,
        &initial_cfg,
        telemetry_sink.clone(),
        compact_prefix_slot.clone(),
    )
    .expect("bootstrap_m4 must succeed for headless/serve session");
    let policy = Arc::new(initial_cfg.routing_policy_with(&model));
    let parent_recorder: Arc<dyn zhuye_protocol::RolloutRecorder> = m4
        .recorder
        .clone()
        .unwrap_or_else(|| Arc::new(zhuye_protocol::NullRecorder));
    let skills_for_plugins = m4.skills.clone();

    // M5:子代理工厂（normal 与 resume 共用，补齐 resume 的 runtime_registry 与 coordinator）。
    let factory = bootstrap_m5(
        &workspace,
        agent_name,
        &model,
        &registry,
        tools.clone(),
        thread_id,
        parent_recorder.clone(),
        &m4,
        &initial_cfg,
    );
    factory.set_telemetry(telemetry_sink.clone());
    // 修复原因/依据:此前仅 normal 分支装配 SubagentRuntimeRegistry，resume 会话无法通过
    // `Op::Interrupt { child_id }` 定向取消子代理；现两条路径统一装配。
    let subagent_runtime = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
    factory.set_runtime_registry(subagent_runtime.clone());
    factory.set_cancel(cancel.clone());

    let coord_enabled = CoordinatorConfig::from_env_or_config(
        initial_cfg
            .coordinator
            .as_ref()
            .unwrap_or(&zhuye_config::CoordinatorSection::default()),
    )
    .enabled;
    if coord_enabled && let Err(e) = task_manager.sync_team_specs(&factory).await {
        tracing::warn!(error = %e, "coordinator: sync_team_specs 失败");
    }
    apply_coordinator_from_config(&initial_cfg, &workspace, Some(&m4), &factory, &tools);

    let token_budget = zhuye_core::config::token_budget_from_env(
        initial_cfg
            .token_budget
            .as_ref()
            .and_then(|s| s.session_total_tokens),
    );
    let max_iterations =
        zhuye_core::config::max_iterations_from_env(initial_cfg.active.max_iterations);
    let quota_tracker = initial_cfg.build_quota_tracker();
    if let Some(t) = &quota_tracker {
        t.load_state();
    }
    let enabled_plugins = resolve_enabled_plugins(args, &initial_cfg);
    // 修复原因/依据:此前 resume 分支硬编码 `smart_switch: None` 且错误注释称未装配
    // quota_tracker，导致 `zhuye serve --resume` 永不轮询配额；现两条路径统一装配。
    let smart_switch = quota_tracker.as_ref().and_then(|t| {
        zhuye_plugin::bundled_plugin_enabled(
            SMART_SWITCH_PLUGIN,
            &enabled_plugins,
            &initial_cfg.plugins.disabled_plugins,
        )
        .then(|| {
            Arc::new(zhuye_llm::SmartSwitchController::new(
                registry.clone(),
                t.clone(),
            ))
        })
    });

    let mut cfg = zhuye_session::apply_zhuye_config(
        AgentConfig::new(model.clone(), workspace.clone()),
        &initial_cfg,
        zhuye_session::AgentConfigOptions {
            initial_permission_mode: Some(initial_permission_mode(args.full_auto, args.plan_mode)),
            approvals: None,
            cancel: Some(cancel),
            session_id: Some(thread_id),
            prompt_selection: None,
            telemetry: telemetry_sink.clone(),
            quota_tracker: quota_tracker.clone(),
            token_budget,
            max_iterations: Some(max_iterations),
            compact_prefix_slot: Some(compact_prefix_slot),
            policy: Some(policy),
            tool_defer_enabled,
            cache_warming_override: None,
            prompt_guard,
            guard_stats,
            subagent_runtime: Some(subagent_runtime),
            approval_context: Some(factory.approval_context()),
            m4: Some(m4),
            extra_tool_env: Default::default(),
            apply_permissions: true,
        },
    );

    if let Some(bundle) = &resume {
        cfg = cfg.with_preload_messages(bundle.initial_messages.clone());
        if let Some((snap_model, snap_system)) = &bundle.prompt_snapshot
            && *snap_model == model
        {
            cfg.prompt_snapshot
                .write()
                .replace(zhuye_core::config::PromptSnapshotSlot {
                    model: snap_model.clone(),
                    system_json: snap_system.clone(),
                    generation: cfg.current_cache_generation(),
                    mutable_memory: String::new(),
                    mutable_persona: String::new(),
                });
            tracing::info!(model = %snap_model, "prompt snapshot 已从会话记录恢复激活");
        }
        *cfg.recovered_tool_executions.lock() = bundle.unsettled_tools.clone();
    }

    // 修复原因/依据:必须先在 cfg 上挂载 `side_channel_driver` 再调 `factory.set_parent_config`,
    // 此前 resume 分支顺序颠倒导致子代理无法继承主会话 side-channel driver。
    let side_channel_driver = zhuye_session::build_side_channel_driver(
        &cfg,
        registry.clone(),
        tools.clone(),
        initial_cfg.clone(),
        telemetry_sink,
        Some(exec_side_channel_post_m4_hook()),
    );
    cfg = cfg.with_side_channel_driver(side_channel_driver);
    factory.set_parent_config(cfg.clone());
    factory.set_workspace(cfg.current_workspace());
    factory.set_rollout_base(zhuye_rollout::path::default_base());

    let cfg_for_reload = cfg.clone();
    let goal_slot = cfg.goal.clone();
    let thread = Arc::new(AgentThread::new(
        cfg,
        registry.clone(),
        tools.clone(),
        Some(sanitizer),
        Some(hook_engine.clone()),
    ));
    zhuye_session::maybe_spawn_activity_logger(&thread, &initial_cfg);

    // Cron 与 Autopilot 调度器（normal 与 resume 共用）。
    let cron_scheduler = {
        let mut scheduler =
            zhuye_stream::CronScheduler::new(Some(thread.submission_sender()), thread_id);
        if let Some(base) = zhuye_stream::default_cron_base() {
            scheduler = scheduler.with_store(zhuye_stream::store_path_for(&base, &thread_id));
        }
        Arc::new(scheduler)
    };
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(crate::CronTool::new(cron_scheduler.clone())),
    );
    let cron_driver = (*cron_scheduler).clone().start(cron_tick_secs());
    tokio::spawn(async move {
        let _handle = cron_driver;
        std::future::pending::<()>().await;
    });
    tracing::info!(
        session_id = %thread_id,
        tick_secs = cron_tick_secs(),
        resumed = is_resumed,
        "cron scheduler started"
    );
    spawn_autopilot_driver(&thread);

    // Plan mode hooks + read_before_edit + exec 上下文注入 hooks。
    zhuye_session::register_plan_and_edit_hooks(&thread, &initial_cfg);
    if initial_cfg.active.agents_md.unwrap_or(true) {
        let user_data_dir = zhuye_config::data_path_or_relative(&[]);
        thread.register_hook(crate::builtin_hooks::AgentsMdHook::new(
            workspace.clone(),
            Some(user_data_dir),
        ));
    }
    let recall_hook = crate::builtin_hooks::CrossSessionRecallHook::new(thread_id.to_string());
    let recall_hook = if zhuye_memory::backend_from_env() == zhuye_memory::MemoryBackend::Sqlite {
        recall_hook.with_workspace_filter(workspace.display().to_string())
    } else {
        recall_hook
    };
    thread.register_hook(recall_hook);

    if args.plan_mode {
        tracing::info!("exec started with --plan-mode; only read-only tools are usable");
    }

    // MCP / LSP + 4 个 MCP Resource/Prompt 工具（normal 与 resume 统一注册）。
    let mcp_manager = bootstrap_m6(
        &initial_cfg,
        reload_tx.clone(),
        tools.clone(),
        factory.approval_context().mcp_elicitations.clone(),
    )
    .await;
    let _lsp_manager = bootstrap_lsp(
        &initial_cfg,
        reload_tx.clone(),
        tools.clone(),
        initial_cfg.plugins.is_disabled("lsp"),
    )
    .await;
    let mcp_for_plugins = mcp_manager.clone().unwrap_or_else(|| {
        let (tx, _rx) = tokio::sync::mpsc::channel::<zhuye_mcp::McpLifecycleEvent>(16);
        Arc::new(McpConnectionManager::new(tx))
    });
    tools.register(Arc::new(zhuye_mcp::ListMcpResourcesTool::new(
        mcp_for_plugins.clone(),
    )));
    tools.register(Arc::new(zhuye_mcp::ReadMcpResourceTool::new(
        mcp_for_plugins.clone(),
    )));
    tools.register(Arc::new(zhuye_mcp::ListMcpPromptsTool::new(
        mcp_for_plugins.clone(),
    )));
    tools.register(Arc::new(zhuye_mcp::GetMcpPromptTool::new(
        mcp_for_plugins.clone(),
    )));

    let model_routing_plugin: Arc<dyn zhuye_plugin::RuntimePlugin> =
        Arc::new(zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(
            &initial_cfg,
            Some(&model),
            quota_tracker,
        ));
    let bg_watch_plugin: Arc<dyn zhuye_plugin::RuntimePlugin> = Arc::new(
        zhuye_plugin::BackgroundWatchPlugin::with_policy(thread.background_watch_policy()),
    );
    let plugin_runtime = bootstrap_plugins_v2(
        tools.clone(),
        thread.hook_engine(),
        mcp_for_plugins,
        skills_for_plugins,
        factory.clone(),
        PluginBootstrapOptions {
            workspace: workspace.clone(),
            session_id: thread_id,
            model_registry: registry.clone(),
            enabled_plugins: enabled_plugins.clone(),
            disabled_plugins: initial_cfg.plugins.disabled_plugins.clone(),
            plugin_configs: initial_cfg.plugins.config.clone(),
            event_tx: Some(reload_tx.clone()),
            runtime_plugins: vec![model_routing_plugin, bg_watch_plugin],
        },
    )
    .await;

    let user_cmd_dirs = vec![
        thread
            .config()
            .current_workspace()
            .join(".zhuye")
            .join("commands"),
        zhuye_config::data_path(&[]).map_or_else(Default::default, |d| d.join("commands")),
    ];
    let user_cmds = {
        let guard = plugin_runtime.lock().await;
        match guard.as_ref() {
            Some(rt) => rt.register_user_commands(&user_cmd_dirs),
            None => 0,
        }
    };
    if user_cmds > 0 {
        tracing::info!(
            count = user_cmds,
            resumed = is_resumed,
            "user slash commands mounted"
        );
    }

    wire_goal_queue_plugin(
        &enabled_plugins,
        &initial_cfg.plugins.disabled_plugins,
        &tools,
        &thread,
        goal_slot,
        thread_id,
    );

    spawn_reload_task(
        registry,
        watcher,
        reload_tx,
        config_path,
        initial_cfg,
        cfg_for_reload,
        Some(factory),
        Some(parent_recorder),
        mcp_manager,
        tools.clone(),
        Some(plugin_runtime.clone()),
        Some(hook_engine),
    );
    // 修复原因：丢弃接收端会使 MCP 交互请求无法送达宿主并被直接拒绝。
    spawn_reload_drainer(reload_rx);

    spawn_memory_consolidation_task(&workspace, agent_name);

    let (prior_messages, unsettled_inputs) = match resume {
        Some(b) => (b.initial_messages.len(), b.unsettled_inputs.len()),
        None => (0, 0),
    };
    Ok(HeadlessSession {
        thread,
        tools,
        prior_messages,
        plugin_runtime,
        unsettled_inputs,
        smart_switch,
    })
}

/// 装配普通分支后半段,返回可供 exec / serve 使用的 session。
pub async fn bootstrap_normal(
    common: HeadlessCommon,
    args: &HeadlessArgs,
) -> anyhow::Result<HeadlessSession> {
    bootstrap_session(common, args, None).await
}

/// 装配 resume 分支:回放历史消息并与普通分支共用同一 [`bootstrap_session`] 主路径。
pub async fn bootstrap_resumed(
    common: HeadlessCommon,
    args: &HeadlessArgs,
    thread_id_str: &str,
) -> anyhow::Result<HeadlessSession> {
    let bundle = bootstrap_resume(thread_id_str).await?;
    bootstrap_session(common, args, Some(bundle)).await
}

/// 供 exec / serve 复用的 resume 三选一解析(`--resume` / `-c` / `-r`)。
pub fn resolve_resume_thread_id(
    resume: Option<&str>,
    continue_last: bool,
    resume_by: Option<usize>,
) -> anyhow::Result<Option<String>> {
    if let Some(s) = resume {
        return Ok(Some(s.to_string()));
    }
    if continue_last || resume_by.is_some() {
        let base = zhuye_rollout::path::default_base();
        let tid = zhuye_rollout::index::resolve_session_index(&base, continue_last, resume_by)?;
        return Ok(Some(tid.to_string()));
    }
    Ok(None)
}

/// 内置 `/prompt` slash 分流(v1.6.1,提示词层管理)。
///
/// - `/prompt` 或 `/prompt list` → `Op::PromptCommand { List }`,引擎回
///   `EventMsg::PromptList`(可用层 + 生效层);
/// - `/prompt reload`(或 `/prompt rescan`)→ `Switch { layer: None }`,
///   引擎按启动目录序重扫提示词库,回 `EventMsg::PromptSwitched`;
/// - `/prompt <其他词>` → 同 Switch,词作为 action 名透传(预留聚焦切换);
/// - 不以 `/prompt` 开头(含 `/prompts` 等相近词)→ 返回 `None`,调用方
///   继续走插件展开 / 普通 prompt。
///
/// 与插件命令的关系:本命令是引擎内置(协议级),优先于插件展开;
/// TUI/GUI 也可不经 slash 直接构造 `Op::PromptCommand` 提交。
pub fn expand_prompt_slash(prompt: &str) -> Option<Submission> {
    let rest = prompt.trim().strip_prefix("/prompt")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let mut args = rest.split_whitespace();
    let arg = args.next().unwrap_or("list");
    let action = match arg {
        "list" | "" => zhuye_protocol::PromptAction::List,
        "reload" | "rescan" => zhuye_protocol::PromptAction::Switch { layer: None },
        "default" => zhuye_protocol::PromptAction::Select {
            selection: Some(zhuye_protocol::PromptSelection::Default),
        },
        "auto" => zhuye_protocol::PromptAction::Select {
            selection: Some(zhuye_protocol::PromptSelection::Auto),
        },
        "follow" => zhuye_protocol::PromptAction::Select { selection: None },
        "use" => zhuye_protocol::PromptAction::Select {
            selection: Some(zhuye_protocol::PromptSelection::Manual {
                profile: args.next().unwrap_or_default().to_string(),
            }),
        },
        other => zhuye_protocol::PromptAction::Switch {
            layer: Some(other.to_string()),
        },
    };
    Some(
        Submission::with_id(
            uuid::Uuid::new_v4().to_string(),
            zhuye_protocol::Op::PromptCommand { action },
        )
        .with_source_command("prompt"),
    )
}

/// 给 `bootstrap_resumed` 用的合成 prompt(与 exec 历史行为一致)。
/// v1.x:输入守恒扩展 —— `unsettled > 0` 时显式告知
/// 「上次会话有输入未完成」,由用户决定是否重发(**永不自动重放**)。
pub fn resumed_prompt_with_unsettled(
    thread_id: &str,
    prior_messages: usize,
    unsettled: usize,
) -> String {
    let base = format!(
        "<system-reminder>Resumed session {thread_id} ({prior_messages} prior messages)</system-reminder>"
    );
    let base = if unsettled > 0 {
        format!(
            "{base}\n<system-reminder>上次会话异常退出,有 {unsettled} 条输入未完成\
             (处置记录缺失)。这些输入**不会自动重发**;如需继续,请重新描述你的请求。</system-reminder>"
        )
    } else {
        base
    };
    format!("{base}\n\nContinue.")
}

/// 展开用户输入中的插件 slash 命令(`/plugin:ns:name args`)并构造
/// Submission。
///
/// - 输入不以 `/` 开头或未命中任何已挂载命令 → 原样构造
///   `Submission::user_input`(直通,不影响普通 prompt);
/// - 命中 → 以命令 md 正文(剥 frontmatter + `$ARGUMENTS`/`$1`..`$9`
///   替换)替换输入,并在 `Submission::source_command` 标注命令名;
/// - 命中但命令文件读取失败 → 返回 `Err`(exec 直接报错退出;serve
///   侧调用方选择降级为原样转发)。
pub async fn expand_plugin_command(
    plugin_runtime: &SharedPluginRuntime,
    prompt: String,
) -> anyhow::Result<Submission> {
    // 先快照命令注册表并尽快释放 runtime 锁 —— 展开期间的文件 IO 不占锁。
    let registry = {
        let guard = plugin_runtime.lock().await;
        match guard.as_ref() {
            Some(rt) => rt.commands(),
            None => return Ok(Submission::user_input(prompt)),
        }
    };
    match zhuye_plugin::expand_user_input(&prompt, &registry) {
        None => Ok(Submission::user_input(prompt)),
        Some(Ok(expanded)) => {
            tracing::info!(command = %expanded.name, "plugin command expanded");
            Ok(Submission::user_input(expanded.body).with_source_command(expanded.name))
        }
        Some(Err(e)) => {
            // split_whitespace 自带按首尾空白裁切,无需先 trim。
            let name = prompt
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/');
            Err(anyhow::anyhow!("插件命令 `{name}` 展开失败: {e}"))
        }
    }
}

// ── v1.7:CLI 图片输入(`--image`)────────────────────────────────

/// 单张图片读取上限(10 MiB),与 `image_view` 工具的限额一致 ——
/// 防止超大图片撑爆请求体 / token 预算。
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 按扩展名推断图片 MIME(仅支持常见栅格格式)。返回 `None` 表示
/// 不支持的格式。
pub fn image_mime_for_path(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// 读取本地图片文件为 `UserInputItem::Image`(数据内联,core 已接线到
/// LLM Image block)。扩展名不支持 / 文件不可读 / 超过
/// [`MAX_IMAGE_BYTES`] → `Err`(exec 报错退出)。
pub fn load_image_item(path: &str) -> anyhow::Result<zhuye_protocol::UserInputItem> {
    let mime = image_mime_for_path(path)
        .ok_or_else(|| anyhow::anyhow!("不支持的图片格式(仅 png/jpeg/gif/webp/bmp): {path}"))?;
    let data = std::fs::read(path).map_err(|e| anyhow::anyhow!("读取图片失败 {path}: {e}"))?;
    if data.len() > MAX_IMAGE_BYTES {
        anyhow::bail!(
            "图片超过大小上限({} bytes > {}): {path}",
            data.len(),
            MAX_IMAGE_BYTES
        );
    }
    Ok(zhuye_protocol::UserInputItem::Image {
        data,
        mime_type: mime.to_string(),
    })
}

#[cfg(test)]
mod side_channel_security_tests {
    use super::*;

    #[tokio::test]
    async fn side_channel_inherits_classifier_and_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let classifier: Arc<dyn zhuye_permissions::YoloClassifier> =
            Arc::new(zhuye_permissions::HeuristicYoloClassifier);
        let workspace = Arc::new(parking_lot::RwLock::new(dir.path().to_path_buf()));
        let factory = zhuye_session::build_side_channel_factory(
            Arc::new(ModelRegistry::new()),
            Arc::new(ToolRegistry::new()),
            zhuye_config::ZhuyeConfig::default(),
            None,
            zhuye_session::SideChannelSecurity {
                permission_resolver: None,
                yolo_classifier: Some(classifier.clone()),
                yolo_threshold: 0.93,
                parent_mode: Arc::new(parking_lot::RwLock::new(
                    zhuye_protocol::PermissionMode::Auto,
                )),
                approvals: true,
            },
            Some(exec_side_channel_post_m4_hook()),
        );
        let thread = factory(
            "default",
            CancellationToken::new(),
            zhuye_core::side_channel::SideChannelContext {
                workspace: workspace.read().clone(),
                model: "mock".into(),
            },
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            thread.config().yolo_classifier.as_ref().unwrap(),
            &classifier
        ));
        assert_eq!(thread.config().yolo_threshold, 0.93);
        assert!(thread.config().approvals);
        let switched = dir.path().join("switched");
        std::fs::create_dir(&switched).unwrap();
        *workspace.write() = switched.clone();
        let side = factory(
            "default",
            CancellationToken::new(),
            zhuye_core::side_channel::SideChannelContext {
                workspace: workspace.read().clone(),
                model: "mock/new".into(),
            },
        )
        .unwrap();
        assert_eq!(side.config().current_workspace(), switched);
        assert_eq!(side.config().current_model(), "mock/new");
        *workspace.write() = dir.path().to_path_buf();
        assert_eq!(side.config().current_workspace(), switched);
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    /// 1×1 透明 PNG(最小合法文件,89 字节)。
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn mime_detection_by_extension() {
        assert_eq!(image_mime_for_path("a.png"), Some("image/png"));
        assert_eq!(image_mime_for_path("B.PNG"), Some("image/png"));
        assert_eq!(image_mime_for_path("c.jpg"), Some("image/jpeg"));
        assert_eq!(image_mime_for_path("d.jpeg"), Some("image/jpeg"));
        assert_eq!(image_mime_for_path("e.gif"), Some("image/gif"));
        assert_eq!(image_mime_for_path("f.webp"), Some("image/webp"));
        assert_eq!(image_mime_for_path("g.bmp"), Some("image/bmp"));
        assert_eq!(image_mime_for_path("h.txt"), None);
        assert_eq!(image_mime_for_path("noext"), None);
        assert_eq!(image_mime_for_path("i.svg"), None, "svg 不在内联白名单");
    }

    #[test]
    fn loads_png_into_image_item() {
        let dir = std::env::temp_dir().join(format!("zhuye-exec-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.png");
        std::fs::write(&p, TINY_PNG).unwrap();
        let item = load_image_item(p.to_str().unwrap()).unwrap();
        match item {
            zhuye_protocol::UserInputItem::Image { data, mime_type } => {
                assert_eq!(data, TINY_PNG);
                assert_eq!(mime_type, "image/png");
            }
            other => panic!("应为 Image item,得到 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unsupported_and_missing() {
        assert!(load_image_item("/nonexistent/x.txt").is_err());
        let dir = std::env::temp_dir().join(format!("zhuye-exec-img2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.txt");
        std::fs::write(&p, b"hello").unwrap();
        assert!(load_image_item(p.to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_image() {
        // 构造一个"扩展名合法但超限"的场景:用 png 扩展名写 11MiB 数据。
        let dir = std::env::temp_dir().join(format!("zhuye-exec-img3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.png");
        std::fs::write(&p, vec![0u8; MAX_IMAGE_BYTES + 1]).unwrap();
        let err = load_image_item(p.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("超过大小上限"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_input_items_submission_carries_images() {
        let sub = zhuye_protocol::Submission::user_input_items(vec![
            zhuye_protocol::UserInputItem::Image {
                data: TINY_PNG.to_vec(),
                mime_type: "image/png".into(),
            },
            zhuye_protocol::UserInputItem::Text {
                text: "看这张图".into(),
            },
        ]);
        match &sub.op {
            zhuye_protocol::Op::UserInput { items, .. } => {
                assert_eq!(items.len(), 2);
                assert!(matches!(
                    items[0],
                    zhuye_protocol::UserInputItem::Image { .. }
                ));
            }
            other => panic!("应为 UserInput op,得到 {other:?}"),
        }
    }
}

#[cfg(test)]
mod prompt_slash_tests {
    use super::*;

    /// `/prompt` 分流:List / reload / 透传词 / 非 /prompt 前缀不命中。
    #[test]
    fn expand_prompt_slash_parses_actions() {
        // 裸 `/prompt` 与 `/prompt list` → List。
        for input in ["/prompt", "/prompt  ", "/prompt list"] {
            let sub = expand_prompt_slash(input).expect("should match");
            assert_eq!(sub.source_command.as_deref(), Some("prompt"));
            match sub.op {
                zhuye_protocol::Op::PromptCommand {
                    action: zhuye_protocol::PromptAction::List,
                } => {}
                other => panic!("expected List, got {other:?}"),
            }
        }
        // `/prompt reload` → Switch { layer: None }。
        let sub = expand_prompt_slash("/prompt reload").expect("should match");
        match sub.op {
            zhuye_protocol::Op::PromptCommand {
                action: zhuye_protocol::PromptAction::Switch { layer: None },
            } => {}
            other => panic!("expected Switch(None), got {other:?}"),
        }
        // `/prompt <其他词>` → Switch 透传词(预留聚焦切换)。
        let sub = expand_prompt_slash("/prompt my-layer").expect("should match");
        match sub.op {
            zhuye_protocol::Op::PromptCommand {
                action: zhuye_protocol::PromptAction::Switch { layer: Some(l) },
            } => assert_eq!(l, "my-layer"),
            other => panic!("expected Switch(Some), got {other:?}"),
        }
        // 相近前缀不命中(留给插件 / 普通 prompt)。
        for input in ["/prompts", "/promptx", "plain text", "/plan only"] {
            assert!(expand_prompt_slash(input).is_none(), "{input} 不应命中");
        }
    }
}

// ── v1.10 功能2:goal-queue 插件门控单测 ────────────────────────────
#[cfg(test)]
mod goal_queue_tests {
    use super::{GOAL_QUEUE_PLUGIN, goal_queue_plugin_enabled};

    #[test]
    fn 门控按插件名匹配任意scope后缀() {
        let empty: Vec<String> = vec![];
        assert!(goal_queue_plugin_enabled(
            &["goal-queue@inline".to_string()],
            &empty
        ));
        assert!(goal_queue_plugin_enabled(
            &["demo@inline".to_string(), "goal-queue@user".to_string()],
            &empty
        ));
        assert!(!goal_queue_plugin_enabled(
            &["demo@inline".to_string()],
            &empty
        ));
        assert!(!goal_queue_plugin_enabled(&[], &empty));
        // 前缀相似但不相等,不命中。
        assert!(!goal_queue_plugin_enabled(
            &["goal-queue2@inline".to_string()],
            &empty
        ));
        assert_eq!(GOAL_QUEUE_PLUGIN, "goal-queue");
    }

    /// 显式禁用最强:即使 enabled 里也关(与 bundled 统一判定一致)。
    #[test]
    fn 显式禁用优先于启用() {
        assert!(!goal_queue_plugin_enabled(
            &["goal-queue@inline".to_string()],
            &["goal-queue@user".to_string()]
        ));
    }
}

#[cfg(test)]
mod initial_mode_and_throttle_tests {
    use super::*;

    /// v1.11 基建#11:初始权限模式映射 —— full_auto 优先于 plan_mode
    /// (同时给两个旗标时完全托管赢),三分支逐个断言。
    #[test]
    fn 初始权限模式_三分支与优先级() {
        use zhuye_protocol::PermissionMode;
        assert_eq!(initial_permission_mode(true, true), PermissionMode::Bubble);
        assert_eq!(initial_permission_mode(true, false), PermissionMode::Bubble);
        assert_eq!(initial_permission_mode(false, true), PermissionMode::Plan);
        assert_eq!(initial_permission_mode(false, false), PermissionMode::Auto);
    }

    /// v1.11 基建#8:后台记忆整理节流 env 解析 —— 缺省 300 / "0" 显式
    /// 关闭 / 非法值回退默认 / 超上限钳到 86400 / 前后空白容忍。
    /// (env 依赖的断言必须顺序执行,合并为一个用例。)
    #[test]
    fn 记忆整理节流_env_解析与钳制() {
        const VAR: &str = "ZHUYE_MEMORY_CONSOLIDATE_SECS";
        let prev = std::env::var(VAR).ok();
        // SAFETY: 单测内短临界区设置 env(本用例独占该变量,测后恢复)。
        unsafe { std::env::remove_var(VAR) };
        assert_eq!(memory_consolidate_interval_secs(), 300, "缺省应为 300 秒");
        unsafe { std::env::set_var(VAR, "0") };
        assert_eq!(memory_consolidate_interval_secs(), 0, "0 = 显式关闭");
        unsafe { std::env::set_var(VAR, "not-a-number") };
        assert_eq!(memory_consolidate_interval_secs(), 300, "非法值回退默认");
        unsafe { std::env::set_var(VAR, "999999") };
        assert_eq!(
            memory_consolidate_interval_secs(),
            86_400,
            "超上限钳到 86400"
        );
        unsafe { std::env::set_var(VAR, " 60 ") };
        assert_eq!(memory_consolidate_interval_secs(), 60, "前后空白应容忍");
        // SAFETY: 恢复原值。
        unsafe { std::env::remove_var(VAR) };
        if let Some(p) = prev {
            unsafe { std::env::set_var(VAR, p) };
        }
    }

    /// 回归守卫：`bootstrap_session` 的正常路径与 resume 路径必须对齐全部关键会话能力
    /// （Coordinator、`SubagentRuntimeRegistry`、`smart_switch`、4 个 MCP Resource/Prompt
    /// 工具、`hook_engine`、以及 `side_channel_driver` 先行挂载再传入 `factory.set_parent_config`）。
    #[tokio::test]
    async fn bootstrap_session_normal_and_resumed_have_aligned_capabilities() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, "").expect("write config.toml");
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).expect("mkdir ws");

        let make_common = |ws: PathBuf, cfg_path: PathBuf| {
            let mut initial_cfg = zhuye_config::ZhuyeConfig {
                coordinator: Some(zhuye_config::CoordinatorSection {
                    enabled: Some(true),
                    ..Default::default()
                }),
                model_group: vec![zhuye_config::ModelGroupSection {
                    id: "mock".into(),
                    credentials: vec![zhuye_config::CredentialConfig {
                        label: "default".into(),
                        quota: Some(zhuye_llm::QuotaConfig {
                            window_secs: 3600,
                            max_tokens: 1000,
                            check_via: None,
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            initial_cfg.plugins.disabled_plugins.push("lsp".into());

            let registry = Arc::new(ModelRegistry::new());
            registry.register_pool(
                "mock",
                zhuye_llm::CredentialPool {
                    entries: vec![zhuye_llm::PoolEntry {
                        client: Arc::new(zhuye_llm::MockClient::with_script(vec![])),
                        label: "default".into(),
                        weight: 1,
                    }],
                },
            );
            let watcher =
                ConfigWatcher::spawn(cfg_path.clone(), initial_cfg.clone()).expect("watcher");
            let (reload_tx, reload_rx) = mpsc::channel::<Event>(8);
            let sanitizer = build_sanitizer(initial_cfg.sanitize.as_ref());
            let (prompt_guard, guard_stats) = zhuye_session::resolve_prompt_guard(&initial_cfg);
            let hook_engine = zhuye_session::build_hook_engine(
                &initial_cfg,
                true,
                &initial_cfg.plugins.enabled_plugins,
                &initial_cfg.plugins.disabled_plugins,
                &[],
            );
            let gates = zhuye_plugin::bundled_tool_gates(
                &initial_cfg.plugins.enabled_plugins,
                &initial_cfg.plugins.disabled_plugins,
            );
            let tools = zhuye_session::default_tool_registry(None, gates);
            let task_manager = Arc::new(zhuye_task::TaskManager::new(
                Arc::new(zhuye_task::InMemoryTaskStore::default()),
                Arc::new(zhuye_task::InMemoryTeamStore::default()),
            ));
            HeadlessCommon {
                initial_cfg,
                config_path: cfg_path,
                registry,
                hook_engine,
                sanitizer,
                prompt_guard,
                guard_stats,
                tools,
                task_manager,
                cancel: CancellationToken::new(),
                workspace: ws,
                model: "mock/default".into(),
                watcher,
                reload_tx,
                _reload_rx: ReloadRxHandle(reload_rx),
                tool_defer_enabled: gates.tool_defer,
            }
        };

        let args = HeadlessArgs {
            ephemeral_tasks: true,
            ephemeral_teams: true,
            ..Default::default()
        };

        let normal = bootstrap_session(make_common(ws.clone(), cfg_path.clone()), &args, None)
            .await
            .expect("bootstrap normal session");

        let resumed_tid = ThreadId::new();
        let resumed = bootstrap_session(
            make_common(ws, cfg_path),
            &args,
            Some(ResumeBundle {
                thread_id: resumed_tid,
                initial_messages: vec![],
                prompt_snapshot: None,
                unsettled_inputs: vec![],
                unsettled_tools: vec![],
            }),
        )
        .await
        .expect("bootstrap resumed session");

        // 1. 工具集（含 4 个 MCP Resource/Prompt 工具）完全一致。
        let normal_tools = normal.tools.list();
        let resumed_tools = resumed.tools.list();
        assert_eq!(normal_tools, resumed_tools);
        for mcp_tool in [
            "ListMcpResources",
            "ReadMcpResource",
            "ListMcpPrompts",
            "GetMcpPrompt",
        ] {
            assert!(
                resumed_tools.iter().any(|t| t == mcp_tool),
                "resume 路径缺失 MCP 工具 {mcp_tool}"
            );
        }

        // 2. smart_switch、SubagentRuntimeRegistry、Coordinator prompt section、side-channel 均对齐。
        assert!(normal.smart_switch.is_some());
        assert!(resumed.smart_switch.is_some());

        for sess in [&normal, &resumed] {
            let cfg = sess.thread.config();
            assert!(
                cfg.subagent_runtime.is_some(),
                "SubagentRuntimeRegistry 必须双侧装配"
            );
            assert!(
                cfg.side_channel_driver.is_some(),
                "side_channel_driver 必须双侧装配"
            );
            let pb = cfg.m4.as_ref().expect("m4").prompt_builder.lock();
            assert!(
                pb.section_count() > 0,
                "Coordinator section 必须注入到 prompt_builder"
            );
        }

        // 3. hook_engine 名称集合完全对齐（插件 hook 注册顺序依赖非确定序，按字典序归一化）。
        let mut normal_hooks = normal.thread.hook_engine().hook_names();
        let mut resumed_hooks = resumed.thread.hook_engine().hook_names();
        normal_hooks.sort();
        resumed_hooks.sort();
        assert_eq!(normal_hooks, resumed_hooks);
    }
}
