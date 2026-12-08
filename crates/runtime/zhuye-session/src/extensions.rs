//! 会话扩展工具与内置插件同步装配（供 `zhuye-exec` 与 `ZhuyeBuilder` 共同消费，消除能力缺口）。

use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;
use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_goal::GoalController;
use zhuye_hooks::HookEngine;
use zhuye_llm::SharedModelRegistry;
use zhuye_llm::SharedQuotaTracker;
use zhuye_protocol::ThreadId;
use zhuye_tools::{ToolRegistry, ToolSource};

use crate::m4::M4BootstrapOutput;
use crate::queue_driver::start_queue_driver;
use crate::side_channel::SideChannelPostM4Hook;
use crate::tools::{CronTool, GoalTool, MemoryTool, PreferenceTool, QueueTool};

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

/// 当 `goal-queue` bundled 插件启用时注册 `queue` / `goal` 工具并在 Tokio 运行时下
/// 启动事件驱动的 `runtime` 队列与目标多轮驱动器（无跨层探针、无 150ms 轮询）。
pub fn wire_goal_queue_plugin(
    enabled: &[String],
    disabled: &[String],
    tools: &ToolRegistry,
    thread: &Arc<AgentThread>,
    goal_slot: Arc<RwLock<Option<Arc<GoalController>>>>,
    thread_id: ThreadId,
    persistent_store: bool,
) {
    if !zhuye_plugin::bundled_plugin_enabled("goal-queue", enabled, disabled) {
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
    tools.register_with_source(
        ToolSource::Builtin,
        Arc::new(GoalTool::new(thread.submission_sender(), goal_slot.clone())),
    );
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let cancel = thread.cancel_token().clone();
        let thread_c = Arc::clone(thread);
        handle.spawn(async move {
            let driver = start_queue_driver(scheduler, thread_c, goal_slot, 2, cancel.clone());
            cancel.cancelled().await;
            drop(driver);
        });
    }
    tracing::info!(session_id = %thread_id, "goal-queue plugin wired (queue + goal tools)");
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
    if zhuye_plugin::bundled_plugin_enabled(
        "model-routing",
        enabled_plugins,
        &cfg.plugins.disabled_plugins,
    ) {
        let smart_switch_enabled = zhuye_plugin::bundled_plugin_enabled(
            "smart-switch",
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
            quota_tracker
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

    if zhuye_plugin::bundled_plugin_enabled(
        "background-watch",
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

    // 同步路径同样按同一 `default_runtime_plugins` 清单挂载其余 Stage 2 内置运行时插件，
    // 确保 `ZhuyeBuilder::build()` / `zhuye-py` 与 `build_async()` / headless 能力面零漂移。
    mount_sync_default_runtime_plugins(tools, hooks, thread, cfg, enabled_plugins, model, registry);
}

fn mount_sync_default_runtime_plugins(
    tools: &Arc<ToolRegistry>,
    hooks: &Arc<HookEngine>,
    thread: &Arc<AgentThread>,
    cfg: &ZhuyeConfig,
    enabled_plugins: &[String],
    model: &str,
    registry: &SharedModelRegistry,
) {
    let thread_cfg = thread.config();
    let workspace = thread_cfg.current_workspace();
    let session_id = thread_cfg.session_id.unwrap_or_default();
    let side_channel_driver = thread_cfg.side_channel_driver.clone().map(Arc::new);
    let recorder = thread_cfg.m4.as_ref().and_then(|m| m.recorder.clone());

    let plugins =
        crate::plugins::default_runtime_plugins(crate::plugins::DefaultRuntimePluginContext {
            cfg,
            model: Some(model),
            quota_tracker: None,
            enabled_plugins,
            background_watch_policy: None,
            side_channel_driver,
            spill_registry: Some(thread.spill_registry()),
            nested_executor: Some(thread.nested_tool_executor()),
            memory_editor: None,
        });
    let skills = Arc::new(zhuye_skills::SkillsCatalog::new());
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
    let waker = std::task::Waker::noop();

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
        let enabled = zhuye_plugin::bundled_plugin_enabled(
            name,
            enabled_plugins,
            &cfg.plugins.disabled_plugins,
        ) || (plugin.default_enabled() && !explicitly_disabled);
        if !enabled {
            continue;
        }
        let config = cfg
            .plugins
            .config
            .get(name)
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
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
        };
        let mut fut = std::pin::pin!(plugin.mount(ctx));
        let mut task_cx = std::task::Context::from_waker(waker);
        let std::task::Poll::Ready(res) = fut.as_mut().poll(&mut task_cx) else {
            tracing::warn!(plugin = %name, "sync mount skipped pending future");
            continue;
        };
        match res {
            Ok(contrib) => {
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
                            tools.register_plugin_tool(name, tool);
                        }
                    }
                }
                prompt_sections.extend(contrib.prompt_sections);
                traffic_transforms.extend(contrib.traffic_transforms);
            }
            Err(e) => {
                tracing::warn!(plugin = %name, error = %e, "sync runtime plugin mount failed");
            }
        }
    }

    if !prompt_sections.is_empty() || !traffic_transforms.is_empty() {
        let (sections_sink, transforms_sink) = crate::plugins::thread_plugin_sinks(thread);
        if !prompt_sections.is_empty() {
            prompt_sections.sort_by(|a, b| a.section_id().cmp(b.section_id()));
            *sections_sink.write() = prompt_sections;
        }
        if !traffic_transforms.is_empty() {
            traffic_transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
            *transforms_sink.write() = traffic_transforms;
        }
    }
}
