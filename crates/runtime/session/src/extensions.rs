//! 会话扩展工具与内置插件同步装配（供 `exec` 与 `ZhuyeBuilder` 共同消费，消除能力缺口）。

use std::path::Path;
use std::sync::Arc;

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_hooks::HookEngine;
use zhuye_llm::SharedModelRegistry;
use zhuye_llm::SharedQuotaTracker;
use zhuye_protocol::ThreadId;
use zhuye_tools::{ToolRegistry, ToolSource};

use crate::m4::M4BootstrapOutput;
use crate::queue_driver::start_queue_driver;
use crate::side_channel::SideChannelPostM4Hook;
use crate::tools::{CronTool, MemoryTool, PreferenceTool, QueueTool};

/// 在 `ToolRegistry` 上注册会话级 M4 工具（`MemoryTool` + `PreferenceTool`）。
///
/// 当 `rollout_base` 为 `Some(base)` 时同时绑定会话 rollout 路径记录记忆写入审计；
/// 库门面 `.without_rollout()` 模式传 `None` 以避免触碰外部磁盘目录。
pub fn register_session_m4_tools(
    tools: &ToolRegistry,
    out: &M4BootstrapOutput,
    agent_name: &str,
    thread_id: ThreadId,
    rollout_base: Option<&Path>,
) {
    let mut memory_tool = MemoryTool::with_editor(
        out.memory_stack.file.clone(),
        out.memory_stack.editor(),
        agent_name.to_string(),
    );
    if let Some(base) = rollout_base {
        memory_tool = memory_tool.with_session(base.to_path_buf(), thread_id);
    }
    tools.register_runtime_tool(Arc::new(memory_tool));
    tools.register_runtime_tool(Arc::new(PreferenceTool::new(&out.preferences_path)));
}

/// 构造为侧通道线程挂接 `MemoryTool` / `PreferenceTool` 的 M4 后置钩子。
pub fn session_side_channel_post_m4_hook(rollout_enabled: bool) -> SideChannelPostM4Hook {
    Arc::new(move |side_tools, m4_out, agent_name, thread_id| {
        let base = rollout_enabled.then(zhuye_rollout::path::default_base);
        register_session_m4_tools(side_tools, m4_out, agent_name, thread_id, base.as_deref());
    })
}

/// 构造并注册 `CronTool`；当处于 Tokio 运行时内时同步启动后台 cron 调度驱动。
///
/// `persistent_store` 为 `true` 时持久化到 `~/.zhuye/cron/<session>.json`；
/// `ZhuyeBuilder::without_rollout()` 传 `false` 以保持纯内存无落盘。
pub fn wire_cron_scheduler(
    tools: &ToolRegistry,
    thread: &Arc<AgentThread>,
    thread_id: ThreadId,
    tick_secs: u64,
    persistent_store: bool,
    resumed: bool,
) -> Arc<zhuye_stream::CronScheduler> {
    let cron_scheduler = {
        let mut scheduler =
            zhuye_stream::CronScheduler::new(Some(thread.submission_sender()), thread_id);
        if persistent_store && let Some(base) = zhuye_stream::default_cron_base() {
            scheduler = scheduler.with_store(zhuye_stream::store_path_for(&base, &thread_id));
        }
        Arc::new(scheduler)
    };
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(CronTool::new(cron_scheduler.clone())),
    );
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let sched = Arc::clone(&cron_scheduler);
        let cancel = thread.cancel_token().clone();
        handle.spawn(async move {
            let driver = (*sched).clone().start(tick_secs);
            cancel.cancelled().await;
            drop(driver);
        });
        tracing::info!(
            session_id = %thread_id,
            tick_secs,
            resumed,
            "cron scheduler started"
        );
    } else {
        tracing::debug!(
            session_id = %thread_id,
            "Tokio runtime absent; CronTool registered without background tick driver"
        );
    }
    cron_scheduler
}

/// 当 `goal-queue` bundled 插件启用时注册 `queue` 工具并在 Tokio 运行时下
/// 启动事件驱动的 `runtime` 队列与目标多轮驱动器（`goal` 工具与控制面本身由 `goal-mode` 默认插件承担）。
pub fn wire_goal_queue_plugin(
    enabled: &[String],
    disabled: &[String],
    tools: &ToolRegistry,
    thread: &Arc<AgentThread>,
    thread_id: ThreadId,
    persistent_store: bool,
) {
    wire_goal_queue_plugin_with_profile(
        zhuye_protocol::PluginProfile::Standard,
        enabled,
        disabled,
        tools,
        thread,
        thread_id,
        persistent_store,
    );
}

/// 结合 [`zhuye_protocol::PluginProfile`] 装配 `goal-queue` bundled 插件（`queue` 工具与队列驱动）。
pub fn wire_goal_queue_plugin_with_profile(
    profile: zhuye_protocol::PluginProfile,
    enabled: &[String],
    disabled: &[String],
    tools: &ToolRegistry,
    thread: &Arc<AgentThread>,
    thread_id: ThreadId,
    persistent_store: bool,
) {
    if !zhuye_plugin::bundled_plugin_enabled_with_profile("goal-queue", profile, enabled, disabled)
    {
        return;
    }
    let scheduler = {
        let mut s = zhuye_stream::QueueScheduler::new(Some(thread.submission_sender()), thread_id);
        if persistent_store && let Some(base) = zhuye_stream::default_queue_base() {
            s = s.with_store(zhuye_stream::queue_store_path_for(&base, &thread_id));
        }
        Arc::new(s)
    };
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(QueueTool::new(scheduler.clone())),
    );
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let cancel = thread.cancel_token().clone();
        let thread_c = Arc::clone(thread);
        handle.spawn(async move {
            let driver = start_queue_driver(scheduler, thread_c, 2, cancel.clone());
            cancel.cancelled().await;
            drop(driver);
        });
    }
    tracing::info!(session_id = %thread_id, "goal-queue plugin wired (queue tool + driver)");
}

/// 同步门面（`ZhuyeBuilder::build()` / `zhuye-py`）的内置插件挂载入口，
/// 对齐 `model-routing`、`smart-switch` 与默认开启的 `background-watch` 插件，
/// 消除 `build()` 与 `build_async()` 之间仅同步构造方丢失后台等待工具与钩子的漂移。
#[allow(clippy::too_many_arguments)]
pub fn mount_sync_bundled_plugins(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &Arc<AgentThread>,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
    quota_tracker: Option<SharedQuotaTracker>,
) {
    mount_sync_bundled_plugins_with_selection(
        tools,
        hooks,
        thread,
        cfg,
        enabled_plugins,
        model,
        registry,
        quota_tracker,
        None,
    );
}

/// 在 [`mount_sync_bundled_plugins`] 基础上注入显式初始提示词选择策略。
#[allow(clippy::too_many_arguments)]
pub fn mount_sync_bundled_plugins_with_selection(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &Arc<AgentThread>,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
    quota_tracker: Option<SharedQuotaTracker>,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
) {
    mount_sync_bundled_plugins_with_extras(
        tools,
        hooks,
        thread,
        cfg,
        enabled_plugins,
        model,
        registry,
        quota_tracker,
        initial_prompt_selection,
        &[],
    );
}

/// 同 [`mount_sync_bundled_plugins_with_selection`]，额外挂载宿主显式注入的 [`zhuye_plugin::RuntimePlugin`]。
#[allow(clippy::too_many_arguments)]
pub fn mount_sync_bundled_plugins_with_extras(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &Arc<AgentThread>,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
    quota_tracker: Option<SharedQuotaTracker>,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    extra_plugins: &[Arc<dyn zhuye_plugin::RuntimePlugin>],
) {
    if zhuye_plugin::bundled_plugin_enabled_with_profile(
        "model-routing",
        cfg.plugins.profile,
        enabled_plugins,
        &cfg.plugins.disabled_plugins,
    ) {
        let smart_switch_enabled = zhuye_plugin::bundled_plugin_enabled_with_profile(
            "smart-switch",
            cfg.plugins.profile,
            enabled_plugins,
            &cfg.plugins.disabled_plugins,
        );
        let mut routing_cfg =
            zhuye_model_routing::ModelRoutingConfig::from_zhuye_config(cfg, Some(model));
        if let Some(plugin_json) = cfg.plugins.config.get("model-routing") {
            routing_cfg.apply_plugin_json_override(plugin_json);
        }
        routing_cfg.smart_switch_polling = routing_cfg.smart_switch_polling && smart_switch_enabled;
        let tracker = if routing_cfg.quota_tracking {
            quota_tracker.clone()
        } else {
            None
        };
        hooks.register(zhuye_model_routing::ModelRoutingHook::new(
            routing_cfg.clone(),
            Some(Arc::clone(registry)),
            tracker.clone(),
        ));
        if let Some(tracker) = tracker
            && routing_cfg.smart_switch_polling
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let controller = zhuye_llm::SmartSwitchController::new(Arc::clone(registry), tracker);
            let cancel = thread.cancel_token().clone();
            handle.spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                    zhuye_llm::SMART_SWITCH_POLL_SECS,
                ));
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = interval.tick() => {
                            let _ = controller.poll_once().await;
                        }
                    }
                }
            });
        }
    }

    if zhuye_plugin::bundled_plugin_enabled_with_profile(
        "background-watch",
        cfg.plugins.profile,
        enabled_plugins,
        &cfg.plugins.disabled_plugins,
    ) {
        let policy = thread.background_watch_policy();
        let plugin = zhuye_plugin::BackgroundWatchPlugin::with_policy(Arc::clone(&policy));
        let contrib = plugin.build_contributions_sync(cfg.plugins.config.get("background-watch"));
        for hook in contrib.hooks {
            hooks.register_dyn(hook);
        }
        for (trust, tool) in contrib.tools {
            match trust {
                zhuye_plugin::PluginToolTrust::Builtin => {
                    tools.register_with_source(ToolSource::Builtin, tool);
                }
                zhuye_plugin::PluginToolTrust::Runtime => {
                    tools.register_runtime_tool(tool);
                }
                zhuye_plugin::PluginToolTrust::ExternalPlugin => {
                    tools.register_plugin_tool("background-watch", tool);
                }
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let cancel = thread.cancel_token().clone();
            handle.spawn(async move {
                cancel.cancelled().await;
                policy.reset();
            });
        }
    }

    // 同步路径同样按同一 `default_runtime_plugins` 清单挂载其余默认内置运行时插件，
    // 确保 `ZhuyeBuilder::build()` / `zhuye-py` 与 `build_async()` / headless 能力面零漂移。
    mount_sync_default_runtime_plugins(
        tools,
        hooks,
        thread,
        cfg,
        enabled_plugins,
        model,
        registry,
        quota_tracker,
        initial_prompt_selection,
        extra_plugins,
    );
}

fn default_user_command_dirs(workspace: &Path) -> Vec<std::path::PathBuf> {
    vec![
        workspace.join(".zhuye").join("commands"),
        zhuye_config::data_path(&[]).map_or_else(Default::default, |d| d.join("commands")),
    ]
}

struct PluginCommandsRescanner {
    commands: Arc<zhuye_plugin::CommandRegistry>,
}

impl zhuye_core::config::CommandsRescanner for PluginCommandsRescanner {
    fn rescan_commands(&self, workspace: &Path) -> usize {
        self.commands
            .register_user_dirs(&default_user_command_dirs(workspace))
    }
}

struct PluginTurnLifecycleHook {
    runtime: zhuye_plugin::SharedPluginRuntime,
}

#[async_trait::async_trait]
impl zhuye_core::config::SessionTurnLifecycle for PluginTurnLifecycleHook {
    async fn on_turn_start(&self, session_id: ThreadId) {
        let mut guard = self.runtime.lock().await;
        if let Some(rt) = guard.as_mut() {
            rt.begin_session_turn(session_id);
        }
    }

    async fn on_turn_finish(&self, session_id: ThreadId) {
        let mut guard = self.runtime.lock().await;
        if let Some(rt) = guard.as_mut() {
            let _ = rt.finish_session_turn(session_id).await;
        }
    }
}

/// 为已挂载 `SharedPluginRuntime` 的会话安装用户命令目录、`Op::RescanExtensions.commands` 重扫器
/// 以及回合级 `begin_session_turn` / `finish_session_turn` 生命周期守卫（`exec` 与 `build_async` 共用）。
pub async fn wire_plugin_runtime_session(
    thread: &Arc<AgentThread>,
    plugin_runtime: &zhuye_plugin::SharedPluginRuntime,
) -> usize {
    let ws = thread.config().current_workspace();
    let dirs = default_user_command_dirs(&ws);
    let (user_cmds, cmd_reg) = {
        let guard = plugin_runtime.lock().await;
        match guard.as_ref() {
            Some(rt) => (
                rt.register_user_commands(&dirs),
                Some(rt.commands_registry()),
            ),
            None => (0, None),
        }
    };
    if let Some(commands) = cmd_reg {
        *thread.commands_rescanner_handle().write() =
            Some(Arc::new(PluginCommandsRescanner { commands }));
    }
    thread
        .turn_lifecycle_hooks_handle()
        .write()
        .push(Arc::new(PluginTurnLifecycleHook {
            runtime: Arc::clone(plugin_runtime),
        }));
    user_cmds
}

/// 为 side-channel 子线程挂载所需同步内置插件（`plan-mode` / `smart-prompt`）。
///
/// 修复原因/依据:`plan-mode` / `smart-prompt` 从 `core` 抽离为插件后，
/// side-channel 复制工具表时若未同步挂载 `PlanModePlugin` 的钩子、工具结算拦截器与 `OpHandler`，
/// 其 `EnterPlanMode` / `ExitPlanMode` 将退化为无审批阻塞的空转调用并导致计划交互挂死。
pub(crate) fn mount_side_channel_plugins(
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
    model: &str,
    registry: &SharedModelRegistry,
) {
    let hooks = thread.hook_engine();
    let tools = thread.tools();
    let force_enable: Vec<&str> = if tools.get("EnterPlanMode").is_some() {
        vec!["plan-mode"]
    } else {
        Vec::new()
    };
    let plugins =
        crate::plugins::default_runtime_plugins(crate::plugins::DefaultRuntimePluginContext {
            cfg,
            model: Some(model),
            quota_tracker: None,
            enabled_plugins: &cfg.plugins.enabled_plugins,
            background_watch_policy: None,
            side_channel_driver: None,
            spill_registry: Some(thread.spill_registry()),
            nested_executor: Some(thread.nested_tool_executor()),
            memory_editor: None,
            initial_prompt_selection: None,
        })
        .into_iter()
        .filter(|p| matches!(p.name(), "plan-mode" | "smart-prompt"))
        .collect();
    mount_sync_runtime_plugins_inner(
        tools,
        &hooks,
        thread,
        cfg,
        &cfg.plugins.enabled_plugins,
        model,
        registry,
        None,
        plugins,
        &force_enable,
    );
}

#[allow(clippy::too_many_arguments)]
fn mount_sync_default_runtime_plugins(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
    quota_tracker: Option<SharedQuotaTracker>,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    extra_plugins: &[Arc<dyn zhuye_plugin::RuntimePlugin>],
) {
    let thread_cfg = thread.config();
    let side_channel_driver = thread_cfg.side_channel_driver.clone().map(Arc::new);
    let mut plugins =
        crate::plugins::default_runtime_plugins(crate::plugins::DefaultRuntimePluginContext {
            cfg,
            model: Some(model),
            quota_tracker,
            enabled_plugins,
            background_watch_policy: Some(thread.background_watch_policy()),
            side_channel_driver,
            spill_registry: Some(thread.spill_registry()),
            nested_executor: Some(thread.nested_tool_executor()),
            memory_editor: None,
            initial_prompt_selection: initial_prompt_selection.clone(),
        });
    let mut forced_names: Vec<&str> = Vec::new();
    for extra in extra_plugins {
        forced_names.push(extra.name());
        plugins.push(Arc::clone(extra));
    }
    if thread.commands_rescanner_handle().read().is_none() {
        let commands = Arc::new(zhuye_plugin::CommandRegistry::new());
        let ws = thread_cfg.current_workspace();
        commands.register_user_dirs(&default_user_command_dirs(&ws));
        *thread.commands_rescanner_handle().write() =
            Some(Arc::new(PluginCommandsRescanner { commands }));
    }
    mount_sync_runtime_plugins_inner(
        tools,
        hooks,
        thread,
        cfg,
        enabled_plugins,
        model,
        registry,
        initial_prompt_selection,
        plugins,
        &forced_names,
    );
}

#[allow(clippy::too_many_arguments)]
fn mount_sync_runtime_plugins_inner(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
    plugins: Vec<Arc<dyn zhuye_plugin::RuntimePlugin>>,
    force_enable: &[&str],
) {
    let thread_cfg = thread.config();
    let workspace = thread_cfg.current_workspace();
    let session_id = thread_cfg.session_id.unwrap_or_default();
    let recorder = thread_cfg.m4.as_ref().and_then(|m| m.recorder.clone());
    let skills = thread_cfg.m4.as_ref().map_or_else(
        || Arc::new(zhuye_skills::SkillsCatalog::new()),
        |m| Arc::clone(&m.skills),
    );
    let factory = Arc::new(zhuye_subagent::SubAgentFactory::new(
        session_id,
        model.to_string(),
        Arc::clone(registry),
        None,
        Arc::clone(tools),
        thread.cancel_token().clone(),
        recorder,
    ));
    let mut prompt_sections = Vec::new();
    let mut traffic_transforms = Vec::new();
    let mut prompt_transforms = Vec::new();
    let mut tool_spec_transforms = Vec::new();
    let mut post_tool_settlements = Vec::new();
    let mut op_handlers = std::collections::HashMap::new();
    let mut state_snapshots = std::collections::HashMap::new();
    let mut mode_listeners = Vec::new();
    let mut interrupt_listeners = Vec::new();
    let mut turn_listeners = Vec::new();
    let host_bridge = Some(thread.host_bridge());
    let approval_ctx = Some(Arc::new(thread_cfg.approval_context.clone()));
    let perm_mode = Some(Arc::clone(&thread_cfg.permission_mode));
    let extra_prompt_dirs = thread_cfg
        .m4
        .as_ref()
        .map_or_default(|m| m.prompt_dirs.clone());
    let waker = std::task::Waker::noop();

    let mut active_names = Vec::new();
    let mut ui_hints_list: Vec<zhuye_protocol::PluginUiHintContribution> = Vec::new();
    for plugin in plugins {
        let name = plugin.name();
        if matches!(name, "model-routing" | "background-watch") {
            continue;
        }
        let explicitly_disabled = cfg
            .plugins
            .disabled_plugins
            .iter()
            .any(|d| d.split('@').next() == Some(name));
        let explicit_enabled = enabled_plugins
            .iter()
            .any(|e| e.split('@').next() == Some(name));
        let forced = force_enable.contains(&name);
        let enabled = forced
            || zhuye_plugin::bundled_plugin_enabled_with_profile(
                name,
                cfg.plugins.profile,
                enabled_plugins,
                &cfg.plugins.disabled_plugins,
            )
            || (plugin.default_enabled()
                && !explicitly_disabled
                && (cfg.plugins.profile == zhuye_protocol::PluginProfile::Standard
                    || explicit_enabled));
        if !enabled {
            continue;
        }
        let config = cfg
            .plugins
            .config
            .get(name)
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
        let slug: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let plugin_data_dir = zhuye_config::data_dir()
            .unwrap_or_else(|| workspace.join(".zhuye"))
            .join("plugin-data")
            .join(&slug);
        let project_data_dir = workspace.join(".zhuye").join("plugin-data").join(&slug);
        let ctx = zhuye_plugin::PluginMountContext {
            plugin_id: name.to_string(),
            config,
            workspace: workspace.clone(),
            session_id,
            model_registry: Arc::clone(registry),
            tools: Arc::clone(tools),
            hooks: Arc::clone(hooks),
            skills: Arc::clone(&skills),
            factory: Arc::clone(&factory),
            event_tx: Some(thread.session_event_sender()),
            cancel: thread.cancel_token().clone(),
            host_bridge: host_bridge.clone(),
            approval_context: approval_ctx.clone(),
            permission_mode: perm_mode.clone(),
            extra_prompt_dirs: extra_prompt_dirs.clone(),
            initial_prompt_selection: initial_prompt_selection.clone(),
            plugin_data_dir,
            project_data_dir,
            mcp: None,
            commands: None,
            nested_executor: Some(thread.nested_tool_executor()),
            spill_registry: Some(thread.spill_registry()),
        };
        let mut fut = std::pin::pin!(plugin.mount(ctx));
        let mut task_cx = std::task::Context::from_waker(waker);
        let std::task::Poll::Ready(res) = fut.as_mut().poll(&mut task_cx) else {
            tracing::warn!(plugin = %name, "sync mount skipped pending future");
            continue;
        };
        match res {
            Ok(contrib) => {
                active_names.push(name.to_string());
                for hook in contrib.hooks {
                    hooks.register_dyn(hook);
                }
                for (trust, tool) in contrib.tools {
                    let tool_name = tool.name().to_string();
                    let always_visible = tool.always_visible();
                    match trust {
                        zhuye_plugin::PluginToolTrust::Builtin => {
                            tools.register_with_source(ToolSource::Builtin, tool);
                        }
                        zhuye_plugin::PluginToolTrust::Runtime => {
                            tools.register_runtime_tool(tool);
                        }
                        zhuye_plugin::PluginToolTrust::ExternalPlugin => {
                            tools.register_plugin_tool(name, tool);
                        }
                    }
                    if always_visible {
                        skills.add_always_on_tools([tool_name]);
                    }
                }
                if !contrib.skills.is_empty() {
                    let tagged: Vec<zhuye_skills::SkillMeta> = contrib
                        .skills
                        .into_iter()
                        .map(|mut s| {
                            s.plugin_id = Some(name.to_string());
                            s
                        })
                        .collect();
                    skills.add_plugin_skills(name, &tagged);
                }
                for spec in contrib.subagents {
                    factory.register_plugin_spec(name, spec.clone());
                    let tool = Arc::new(zhuye_subagent::CallSubAgentTool::new(
                        Arc::clone(&factory),
                        spec,
                    ));
                    tools.register_plugin_tool(name, tool);
                }
                prompt_sections.extend(contrib.prompt_sections);
                traffic_transforms.extend(contrib.traffic_transforms);
                prompt_transforms.extend(contrib.prompt_transforms);
                tool_spec_transforms.extend(contrib.tool_spec_transforms);
                post_tool_settlements.extend(contrib.post_tool_settlements);
                for handler in contrib.op_handlers {
                    for kind in handler.op_kinds() {
                        op_handlers.insert((*kind).to_string(), Arc::clone(&handler));
                    }
                }
                for snap in contrib.state_snapshots {
                    state_snapshots.insert(snap.extension_id().to_string(), snap);
                }
                mode_listeners.extend(contrib.mode_listeners);
                interrupt_listeners.extend(contrib.interrupt_listeners);
                turn_listeners.extend(contrib.turn_listeners);
                if let Some(hints) = plugin.ui_hints()
                    && !hints.entries.is_empty()
                {
                    ui_hints_list.push(zhuye_protocol::PluginUiHintContribution {
                        plugin: name.to_string(),
                        entries: hints.entries,
                    });
                }
            }
            Err(e) => {
                tracing::warn!(plugin = %name, error = %e, "sync runtime plugin mount failed");
            }
        }
    }

    prompt_sections.sort_by(|a, b| a.section_id().cmp(b.section_id()));
    traffic_transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
    prompt_transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
    tool_spec_transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
    post_tool_settlements.sort_by(|a, b| a.settlement_id().cmp(b.settlement_id()));
    mode_listeners.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));
    interrupt_listeners.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));
    turn_listeners.sort_by(|a, b| a.listener_id().cmp(b.listener_id()));

    let (sections_sink, transforms_sink) = crate::plugins::thread_plugin_sinks(thread);
    *sections_sink.write() = prompt_sections;
    *transforms_sink.write() = traffic_transforms;
    *thread.plugin_prompt_transforms_handle().write() = prompt_transforms;
    *thread.plugin_tool_spec_transforms_handle().write() = tool_spec_transforms;
    *thread.plugin_post_tool_settlements_handle().write() = post_tool_settlements;
    *thread.plugin_op_handlers_handle().write() = op_handlers;
    *thread.plugin_state_snapshots_handle().write() = state_snapshots;
    *thread.plugin_mode_listeners_handle().write() = mode_listeners;
    *thread.plugin_interrupt_listeners_handle().write() = interrupt_listeners;
    *thread.plugin_turn_listeners_handle().write() = turn_listeners;
    ui_hints_list.sort_by(|a, b| a.plugin.cmp(&b.plugin));
    let mut cap_snapshot = zhuye_plugin::compute_plugin_capabilities_snapshot(
        cfg.plugins.profile,
        enabled_plugins,
        &cfg.plugins.disabled_plugins,
        active_names.iter().map(String::as_str),
    );
    cap_snapshot.ui_hints = ui_hints_list;
    *thread.plugin_capabilities_handle().write() = cap_snapshot;
}

/// 统一构造或确保挂接协调器任务工具（`TaskCreate` / `TaskList` / `TaskGet` / `TaskUpdate`），
/// 供 `exec` 与 `ZhuyeBuilder` 共用，避免开启 Coordinator 模式后提示词引用的任务工具缺失。
pub fn ensure_coordinator_task_tools(
    tools: &Arc<ToolRegistry>,
    hook_engine: &Arc<HookEngine>,
    ephemeral_tasks: bool,
    ephemeral_teams: bool,
) -> Arc<zhuye_task::TaskManager> {
    let task_store: Arc<dyn zhuye_task::TaskStore> = if ephemeral_tasks {
        Arc::new(zhuye_task::InMemoryTaskStore::default())
    } else {
        match zhuye_task::FileTaskStore::with_default_home() {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(error = %e, "FileTaskStore 初始化失败，降级 InMemoryTaskStore");
                Arc::new(zhuye_task::InMemoryTaskStore::default())
            }
        }
    };
    let team_store: Arc<dyn zhuye_task::TeamStore> = if ephemeral_teams {
        Arc::new(zhuye_task::InMemoryTeamStore::default())
    } else {
        match zhuye_task::FileTeamStore::with_default_home() {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(error = %e, "FileTeamStore 初始化失败，降级 InMemoryTeamStore");
                Arc::new(zhuye_task::InMemoryTeamStore::default())
            }
        }
    };
    let manager = Arc::new(
        zhuye_task::TaskManager::new(task_store, team_store)
            .with_hook_engine(Arc::clone(hook_engine)),
    );
    zhuye_task::register_task_tools(tools, Arc::clone(&manager));
    manager
}

/// 注册 4 个 MCP Resource/Prompt 标准工具（`ListMcpResources`/`ReadMcpResource`/`ListMcpPrompts`/`GetMcpPrompt`）。
pub fn register_mcp_resource_prompt_tools(
    tools: &Arc<ToolRegistry>,
    mcp: &Arc<zhuye_mcp::McpConnectionManager>,
) {
    tools.register(Arc::new(zhuye_mcp::ListMcpResourcesTool::new(Arc::clone(
        mcp,
    ))));
    tools.register(Arc::new(zhuye_mcp::ReadMcpResourceTool::new(Arc::clone(
        mcp,
    ))));
    tools.register(Arc::new(zhuye_mcp::ListMcpPromptsTool::new(Arc::clone(
        mcp,
    ))));
    tools.register(Arc::new(zhuye_mcp::GetMcpPromptTool::new(Arc::clone(mcp))));
}

/// 单源引导 MCP 连接管理器并异步拉起 `[mcp_servers]` 中配置的 MCP 服务（供 `exec` 与 `ZhuyeBuilder` 共用）。
pub async fn bootstrap_mcp(
    initial_cfg: &ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    elicitation_waiters: zhuye_tools::McpElicitationWaiters,
    on_tools_synced: Option<zhuye_mcp::OnToolsSyncedCallback>,
) -> Arc<zhuye_mcp::McpConnectionManager> {
    bootstrap_mcp_with_pending(
        initial_cfg,
        event_tx,
        tools,
        elicitation_waiters,
        None,
        on_tools_synced,
    )
    .await
}

/// 同 [`bootstrap_mcp`]，额外挂载会话级 [`zhuye_tools::PendingRegistry`] 以便重连快照恢复 MCP Elicitation 卡片。
pub async fn bootstrap_mcp_with_pending(
    initial_cfg: &ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    elicitation_waiters: zhuye_tools::McpElicitationWaiters,
    pending_interactions: Option<zhuye_tools::PendingRegistry>,
    on_tools_synced: Option<zhuye_mcp::OnToolsSyncedCallback>,
) -> Arc<zhuye_mcp::McpConnectionManager> {
    let manager =
        zhuye_mcp::McpConnectionManager::with_runtime_sync(zhuye_mcp::McpRuntimeSyncOptions {
            tools: Arc::clone(&tools),
            elicitation_waiters: Some(elicitation_waiters),
            pending_interactions,
            host_event_tx: Some(event_tx),
            on_tools_synced,
        });
    if let Ok(cwd) = std::env::current_dir() {
        manager.set_workspace_root_sync(&cwd);
    }
    register_mcp_resource_prompt_tools(&tools, &manager);
    let configs = match initial_cfg.mcp_server_configs() {
        Ok(c) if c.is_empty() => return manager,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "MCP config invalid; skipping all MCP servers");
            return manager;
        }
    };
    for cfg_shape in &configs {
        let cfg = zhuye_mcp::McpServerConfig::from(cfg_shape.clone());
        let mgr = Arc::clone(&manager);
        tokio::spawn(async move {
            if let Err(e) = mgr.start_server(cfg.clone()).await {
                tracing::warn!(server = %cfg.name, error = %e, "MCP server failed to start");
            }
        });
    }
    tracing::info!(
        mcp_servers = configs.len(),
        "MCP bootstrap: spawning start tasks"
    );
    manager
}

/// 单源引导 LSP 服务集合并向 `ToolRegistry` 注册 `LspTool`（供 `exec` 与 `ZhuyeBuilder` 共用）。
pub async fn bootstrap_lsp(
    initial_cfg: &ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    lsp_plugin_disabled: bool,
) -> Option<Arc<zhuye_lsp::LspConnectionManager>> {
    if lsp_plugin_disabled {
        tracing::info!("lsp plugin explicitly disabled; skipping LSP bootstrap");
        return None;
    }
    let configs = match initial_cfg.lsp_server_configs() {
        Ok(c) if c.is_empty() => return None,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "LSP config invalid; skipping all LSP servers");
            return None;
        }
    };
    let (internal_tx, mut internal_rx) =
        tokio::sync::mpsc::channel::<zhuye_lsp::LspLifecycleEvent>(32);
    let manager = Arc::new(zhuye_lsp::LspConnectionManager::new(internal_tx));
    tokio::spawn(async move {
        while let Some(evt) = internal_rx.recv().await {
            let msg = match evt {
                zhuye_lsp::LspLifecycleEvent::Started {
                    server,
                    methods,
                    language_ids,
                } => zhuye_protocol::EventMsg::LspServerStarted(
                    zhuye_protocol::LspServerStartedEvent {
                        server,
                        methods,
                        language_ids,
                    },
                ),
                zhuye_lsp::LspLifecycleEvent::Failed {
                    server,
                    error,
                    will_retry,
                } => zhuye_protocol::EventMsg::LspServerFailed(
                    zhuye_protocol::LspServerFailedEvent {
                        server,
                        error,
                        will_retry,
                    },
                ),
                zhuye_lsp::LspLifecycleEvent::Stopped { .. } => continue,
            };
            if event_tx
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    msg,
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    tools.register_runtime_tool(Arc::new(zhuye_lsp::LspTool::new(Arc::clone(&manager))));
    for cfg_shape in &configs {
        let cfg: zhuye_lsp::LspServerConfig = match cfg_shape.clone().try_into() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "LSP config shape->strong-type conversion failed");
                continue;
            }
        };
        let mgr = Arc::clone(&manager);
        tokio::spawn(async move {
            if let Err(e) = mgr.start_server(cfg).await {
                tracing::warn!(error = %e, "LSP server failed to start");
            }
        });
    }
    tracing::info!(
        lsp_servers = configs.len(),
        "LSP bootstrap: spawning start tasks"
    );
    Some(manager)
}
