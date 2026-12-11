//! 共享 `HookEngine` 构造与无条件保护钩子注册。

use std::sync::Arc;

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_hooks::builtins::build_read_before_edit;
use zhuye_hooks::{Hook, HookEngine};

/// 按 `[hooks]` 配置与门控开关构建 [`HookEngine`]，并注入调用方自定义 hook。
///
/// `explicit_only = true` 时（serve 与库门面嵌入场景）将未配置的内置 hook 收紧为空白名单，
/// 避免在宿主工作区意外执行 `verification` 等外部命令；`verify-hooks` 插件启用时显式
/// 注入 `verification` 与 `test_runner`。
pub fn build_hook_engine(
    cfg: &ZhuyeConfig,
    explicit_only: bool,
    enabled_plugins: &[String],
    disabled_plugins: &[String],
    extra_hooks: &[Arc<dyn Hook>],
) -> Arc<HookEngine> {
    let mut hooks_cfg = zhuye_hooks::config::HooksConfig::from_zhuye_section(&cfg.hooks);
    if explicit_only && hooks_cfg.enabled.is_none() {
        hooks_cfg.enabled = Some(Vec::new());
    }
    if zhuye_plugin::bundled_plugin_enabled_with_profile(
        "verify-hooks",
        cfg.plugins.profile,
        enabled_plugins,
        disabled_plugins,
    ) {
        hooks_cfg.enable_hook_names(&["verification", "test_runner"]);
    }
    let engine = Arc::new(hooks_cfg.build_engine());
    for h in extra_hooks {
        engine.register_dyn(Arc::clone(h));
    }
    engine
}

/// 在 `AgentThread` 上注册核心防护 hook（`read_before_edit`）；
/// `PlanModeGate` 已迁入默认开启的 [`crate::bundled_plugins::PlanModePlugin`]，不再硬编码注册。
pub fn register_plan_and_edit_hooks(thread: &AgentThread, cfg: &ZhuyeConfig) {
    let rbe_section = cfg.hooks.read_before_edit.as_ref();
    let (_rbe_state, rbe_hook) = build_read_before_edit(
        rbe_section.and_then(|s| s.enabled),
        rbe_section.and_then(|s| s.mtime_drift_tolerance_ms),
    );
    thread.register_hook(rbe_hook);
}
