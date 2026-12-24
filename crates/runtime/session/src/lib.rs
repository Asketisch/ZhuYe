//! `session` —— 共享会话装配与配置投影层。
//!
//! 将 `exec`（headless / serve）与 `zhuye`（库门面同步/异步 Builder）
//! 原先各自手写的「`ZhuyeConfig` → `AgentConfig` / `M4Deps` / `HookEngine` /
//! `Sanitizer` / `TelemetrySink` / coordinator / side-channel」装配收敛为
//! 单一事实源，消除两条分支与两个入口之间的静默漂移。

pub mod bundled_plugins;
pub mod config_map;
pub mod coordinator;
pub mod extensions;
pub mod hooks;
pub mod m4;
pub mod observability;
pub mod plugins;
pub mod queue_driver;
pub mod security;
pub mod side_channel;
pub mod tools;

pub use config_map::{
    AgentConfigOptions, apply_permission_layers, apply_sandbox_config, apply_zhuye_config,
    default_tool_registry, default_tool_registry_with_options, resolve_prompt_guard,
};
pub use coordinator::{apply_coordinator_from_config, bootstrap_m5, configure_plugin_subagents};
pub use extensions::{
    bootstrap_lsp, bootstrap_mcp, bootstrap_mcp_with_pending, ensure_coordinator_task_tools,
    mount_sync_bundled_plugins, mount_sync_bundled_plugins_with_extras,
    mount_sync_bundled_plugins_with_selection, register_mcp_resource_prompt_tools,
    register_session_m4_tools, session_side_channel_post_m4_hook, wire_cron_scheduler,
    wire_goal_queue_plugin, wire_goal_queue_plugin_with_profile, wire_plugin_runtime_session,
};
pub use hooks::{
    AgentsMdHook, CrossSessionRecallHook, EnvContextHook, build_hook_engine,
    memory_consolidate_interval_secs, register_context_injection_hooks,
    register_plan_and_edit_hooks, spawn_memory_consolidation_task,
};
pub use m4::{M4BootstrapOptions, M4BootstrapOutput, NoopSummarizer, bootstrap_m4};
pub use observability::{
    build_sanitizer, build_telemetry_sink, maybe_build_activity_logger, maybe_spawn_activity_logger,
};
pub use plugins::{
    DefaultRuntimePluginContext, default_runtime_plugins, goal_mode_plugin_from_config,
    reload_runtime_plugins, thread_plugin_sinks, thread_runtime_plugin_extras,
    thread_runtime_plugin_extras_with_selection,
};
pub use queue_driver::start_queue_driver;
pub use security::{
    build_secret_chain, default_secrets_dir, in_memory_audit_log, open_session_audit_log,
    record_security_event, resolve_secret_reference, resolve_secret_reference_with_config,
    try_open_session_audit_log,
};
pub use side_channel::{
    SideChannelPostM4Hook, SideChannelSecurity, build_side_channel_driver,
    build_side_channel_factory,
};
pub use tools::{CronTool, GoalTool, MemoryTool, PreferenceTool, QueueTool};
