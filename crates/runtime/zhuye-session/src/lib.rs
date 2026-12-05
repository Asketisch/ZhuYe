//! `zhuye-session` —— 共享会话装配与配置投影层。
//!
//! 将 `zhuye-exec`（headless / serve）与 `zhuye`（库门面同步/异步 Builder）
//! 原先各自手写的「`ZhuyeConfig` → `AgentConfig` / `M4Deps` / `HookEngine` /
//! `Sanitizer` / `TelemetrySink` / coordinator / side-channel」装配收敛为
//! 单一事实源，消除两条分支与两个入口之间的静默漂移。

pub mod config_map;
pub mod coordinator;
pub mod hooks;
pub mod m4;
pub mod observability;
pub mod side_channel;

pub use config_map::{
    AgentConfigOptions, apply_permission_layers, apply_sandbox_config, apply_zhuye_config,
    default_tool_registry, resolve_prompt_guard,
};
pub use coordinator::{apply_coordinator_from_config, configure_plugin_subagents};
pub use hooks::{build_hook_engine, register_plan_and_edit_hooks};
pub use m4::{M4BootstrapOptions, M4BootstrapOutput, NoopSummarizer, bootstrap_m4};
pub use observability::{build_sanitizer, build_telemetry_sink, maybe_spawn_activity_logger};
pub use side_channel::{
    SideChannelPostM4Hook, SideChannelSecurity, build_side_channel_driver,
    build_side_channel_factory,
};
