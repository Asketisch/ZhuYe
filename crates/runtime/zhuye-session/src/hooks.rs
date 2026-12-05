//! 共享 `HookEngine` 构造与无条件保护钩子注册。

use std::sync::Arc;

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_hooks::builtins::{PlanModeGate, build_read_before_edit};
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
    if zhuye_plugin::bundled_plugin_enabled("verify-hooks", enabled_plugins, disabled_plugins) {
        hooks_cfg.enable_hook_names(&["verification", "test_runner"]);
    }
    let engine = Arc::new(hooks_cfg.build_engine());
    for h in extra_hooks {
        engine.register_dyn(Arc::clone(h));
    }
    engine
}

/// 在 `AgentThread` 上无条件注册 `PlanModeGate` 与 `read_before_edit`。
///
/// 修复原因/依据：此前库门面仅在 `plan_mode = true` 时注册 `PlanModeGate` 且 `build()`
/// 漏装 `read_before_edit`，导致运行时切入 `/plan` 缺少只读拦截。`PlanModeGate` 在非 Plan
/// 模式下为纯 no-op，无条件注册可保证任意入口一致生效。
pub fn register_plan_and_edit_hooks(thread: &AgentThread, cfg: &ZhuyeConfig) {
    thread.register_hook(PlanModeGate::default_mode());
    let rbe_section = cfg.hooks.read_before_edit.as_ref();
    let (_rbe_state, rbe_hook) = build_read_before_edit(
        rbe_section.and_then(|s| s.enabled),
        rbe_section.and_then(|s| s.mtime_drift_tolerance_ms),
    );
    thread.register_hook(rbe_hook);
}
