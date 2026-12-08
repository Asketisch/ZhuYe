//! 共享内置 `RuntimePlugin` 清单（唯一事实源）。
//!
//! 将 `zhuye-exec`（headless / serve / reload）与 `zhuye`（异步门面 Builder）原本各自手写的
//! `RuntimePlugin` 列表与双向 sink 绑定收敛为统一入口，确保后续新默认插件一次接入、全入口自动生效。

use std::sync::Arc;

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_llm::SharedQuotaTracker;
use zhuye_plugin::RuntimePlugin;

/// 构造默认内置 `RuntimePlugin` 清单所需的只读上下文。
pub struct DefaultRuntimePluginContext<'a> {
    /// 已解析生效的配置对象。
    pub cfg: &'a ZhuyeConfig,
    /// 当前会话主模型 spec（可选）。
    pub model: Option<&'a str>,
    /// 共享配额追踪器（用于 `model-routing` / `smart-switch` 冷却与换池决策）。
    pub quota_tracker: Option<SharedQuotaTracker>,
    /// 合并命令行参数后的显式启用插件列表。
    pub enabled_plugins: &'a [String],
    /// 后台命令监听器共享策略句柄（提供时挂载 `background-watch` 插件）。
    pub background_watch_policy: Option<Arc<zhuye_tools::BackgroundWatchPolicy>>,
}

/// 生成供 `bootstrap_plugins_v2` 挂载的全部内置进程内 `RuntimePlugin` 清单。
///
/// 所有受 `[plugins].disabled_plugins` / `[plugins].enabled_plugins` / `default_enabled`
/// 管控的内置有状态插件统一在此登记，禁止调用方私自硬编码装配列表。
pub fn default_runtime_plugins(
    ctx: DefaultRuntimePluginContext<'_>,
) -> Vec<Arc<dyn RuntimePlugin>> {
    let smart_switch_enabled = zhuye_plugin::bundled_plugin_enabled(
        "smart-switch",
        ctx.enabled_plugins,
        &ctx.cfg.plugins.disabled_plugins,
    );
    let mut plugins: Vec<Arc<dyn RuntimePlugin>> = vec![Arc::new(
        zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(
            ctx.cfg,
            ctx.model,
            ctx.quota_tracker,
        )
        .with_smart_switch_polling(smart_switch_enabled),
    )];
    if let Some(policy) = ctx.background_watch_policy {
        plugins.push(Arc::new(zhuye_plugin::BackgroundWatchPlugin::with_policy(
            policy,
        )));
    }
    plugins
}

/// `reload_plugins_v2` 专用的插件实例增量重建入口。
///
/// 当 `[routing]` 等外部配置段变更导致无状态 config-hash 变化时，从唯一清单重建受影响的插件实例。
pub fn reload_runtime_plugins(
    cfg: &ZhuyeConfig,
    model: Option<&str>,
    quota_tracker: Option<SharedQuotaTracker>,
    enabled_plugins: &[String],
    routing_changed: bool,
) -> Vec<Arc<dyn RuntimePlugin>> {
    if !routing_changed {
        return Vec::new();
    }
    default_runtime_plugins(DefaultRuntimePluginContext {
        cfg,
        model,
        quota_tracker,
        enabled_plugins,
        background_watch_policy: None,
    })
}

/// 从 `AgentThread` 提取插件提示词段与双向流量变换器写入句柄，供 `PluginBootstrapOptions` 绑定。
pub fn thread_plugin_sinks(
    thread: &AgentThread,
) -> (
    zhuye_plugin::SharedPromptSectionsSink,
    zhuye_plugin::SharedTrafficTransformsSink,
) {
    (
        thread.plugin_prompt_sections_handle(),
        thread.plugin_traffic_transforms_handle(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_runtime_plugins_include_routing_and_background_watch_when_policy_present() {
        let cfg = ZhuyeConfig::default();
        let policy = Arc::new(zhuye_tools::BackgroundWatchPolicy::default());
        let list = default_runtime_plugins(DefaultRuntimePluginContext {
            cfg: &cfg,
            model: Some("anthropic/claude-sonnet-4"),
            quota_tracker: None,
            enabled_plugins: &[],
            background_watch_policy: Some(policy),
        });
        let names: Vec<&str> = list.iter().map(|p| p.name()).collect();
        assert!(names.contains(&"model-routing"));
        assert!(names.contains(&"background-watch"));
    }

    #[test]
    fn reload_runtime_plugins_only_rebuilds_when_routing_changed() {
        let cfg = ZhuyeConfig::default();
        assert!(reload_runtime_plugins(&cfg, None, None, &[], false).is_empty());
        let rebuilt = reload_runtime_plugins(&cfg, Some("mock/m"), None, &[], true);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].name(), "model-routing");
    }
}
