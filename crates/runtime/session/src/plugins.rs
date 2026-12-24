//! 共享内置 `RuntimePlugin` 清单（唯一事实源）。
//!
//! 将 `exec`（headless / serve / reload）与 `zhuye`（异步门面 Builder）原本各自手写的
//! `RuntimePlugin` 列表与双向 sink 绑定收敛为统一入口，确保后续新默认插件一次接入、全入口自动生效。

use std::sync::Arc;

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_core::side_channel::SideChannelDriver;
use zhuye_llm::SharedQuotaTracker;
use zhuye_memory::storage::editor::MemoryEditor;
use zhuye_plugin::RuntimePlugin;
use zhuye_tools::{NestedToolExecutor, SpillRegistry};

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
    /// 会话 side-channel 驱动句柄（提供时供 `btw` 执行无历史旁白侧通道）。
    pub side_channel_driver: Option<Arc<SideChannelDriver>>,
    /// 线程作用域超长工具结果溢出注册表（供 `spill-locator` 读取）。
    pub spill_registry: Option<Arc<SpillRegistry>>,
    /// 嵌套工具执行器（供 `code-mode` / `workflow-dag` 走完整权限与沙箱链路）。
    pub nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    /// 记忆条目编辑器句柄（可选，供 `memory-curator` 统计与并发巩固）。
    pub memory_editor: Option<Arc<dyn MemoryEditor>>,
    /// 会话启动/恢复期显式传入的提示词选择（供 `smart-prompt` 在同步/异步路径初始化）。
    pub initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
}

/// 从配置构造 `GoalModePlugin`，可选注入需断点恢复或跨重绑保活的 `GoalState`。
pub fn goal_mode_plugin_from_config(
    cfg: &ZhuyeConfig,
    initial_goal_state: Option<(zhuye_protocol::GoalState, bool)>,
) -> crate::bundled_plugins::GoalModePlugin {
    crate::bundled_plugins::GoalModePlugin::new()
        .with_default_max_turns(
            cfg.goal
                .as_ref()
                .and_then(|g| g.max_turns)
                .filter(|n| *n > 0),
        )
        .with_default_verification_model(
            cfg.goal.as_ref().and_then(|g| g.verification_model.clone()),
        )
        .with_default_verify_timeout_seconds(
            cfg.goal.as_ref().and_then(|g| g.verify_timeout_seconds),
        )
        .with_initial_state(initial_goal_state)
}

/// 生成供 `bootstrap_plugins_v2` 挂载的全部内置进程内 `RuntimePlugin` 清单。
///
/// 所有受 `[plugins].disabled_plugins` / `[plugins].enabled_plugins` / `default_enabled`
/// 管控的内置有状态插件统一在此登记，禁止调用方私自硬编码装配列表。
pub fn default_runtime_plugins(
    ctx: DefaultRuntimePluginContext<'_>,
) -> Vec<Arc<dyn RuntimePlugin>> {
    let smart_switch_enabled = zhuye_plugin::bundled_plugin_enabled_with_profile(
        "smart-switch",
        ctx.cfg.plugins.profile,
        ctx.enabled_plugins,
        &ctx.cfg.plugins.disabled_plugins,
    );
    let mut plugins: Vec<Arc<dyn RuntimePlugin>> = vec![
        Arc::new(
            zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(
                ctx.cfg,
                ctx.model,
                ctx.quota_tracker,
            )
            .with_smart_switch_polling(smart_switch_enabled),
        ),
        // 规划模式、目标自驱、智能提示词、安全脱敏、交付物汇总、旁白问答与多模型对比
        Arc::new(crate::bundled_plugins::PlanModePlugin::new()),
        Arc::new(goal_mode_plugin_from_config(ctx.cfg, None)),
        Arc::new(
            crate::bundled_plugins::SmartPromptPlugin::new()
                .with_default_selection(ctx.cfg.prompts.clone())
                .with_initial_selection(ctx.initial_prompt_selection.clone()),
        ),
        Arc::new(
            zhuye_plugin::PrivacyMaskingPlugin::new()
                // `[sanitize].marker` 纳入「已脱敏」识别:自定义标记先于本插件
                // 生效,不识别会被赋值形态密钥正则二次掩码,破坏 marker 契约。
                .with_sanitize_marker(ctx.cfg.sanitize.as_ref().and_then(|s| s.marker.clone())),
        ),
        Arc::new(crate::bundled_plugins::DeliverablesPlugin::new()),
        Arc::new(crate::bundled_plugins::BtwPlugin::new(
            ctx.side_channel_driver,
            ctx.model.map(str::to_string),
        )),
        Arc::new(crate::bundled_plugins::ArenaPlugin::new()),
        // 记忆策展、技能候选审批、溢出工件定位与回合计量
        Arc::new(match ctx.spill_registry {
            Some(reg) => zhuye_plugin::SpillLocatorPlugin::with_registry(reg),
            None => zhuye_plugin::SpillLocatorPlugin::new(),
        }),
        Arc::new(crate::bundled_plugins::MemoryCuratorPlugin::new(
            ctx.memory_editor,
            "default",
            None,
        )),
        Arc::new(zhuye_plugin::SkillCuratorPlugin::new()),
        Arc::new(zhuye_plugin::TurnMeterPlugin::new()),
        // 运行护栏档位、受限脚本执行与工作流 DAG 编排
        Arc::new(zhuye_plugin::HarnessProfilePlugin::new()),
        Arc::new(zhuye_plugin::CodeModePlugin::with_executor(
            ctx.nested_executor.clone(),
        )),
        Arc::new(crate::bundled_plugins::WorkflowDagPlugin::new(
            ctx.nested_executor,
        )),
    ];
    if let Some(policy) = ctx.background_watch_policy {
        plugins.push(Arc::new(zhuye_plugin::BackgroundWatchPlugin::with_policy(
            policy,
        )));
    }
    plugins
}

/// `reload_plugins_v2` 专用的插件实例增量重建入口。
///
/// 当 `[routing]`、`[prompts]` 或 `[sanitize]` 等外部配置段变更导致无状态 config-hash 变化时，
/// 重建受影响的路由、提示词或隐私脱敏插件实例；其它插件通过 `[plugins.config.<name>]` 与禁启用 diff
/// 由 `PluginRuntime` 自动热重挂。
pub fn reload_runtime_plugins(
    cfg: &ZhuyeConfig,
    model: Option<&str>,
    quota_tracker: Option<SharedQuotaTracker>,
    enabled_plugins: &[String],
    routing_changed: bool,
    prompts_changed: bool,
    sanitize_changed: bool,
) -> Vec<Arc<dyn RuntimePlugin>> {
    let mut rebuilt: Vec<Arc<dyn RuntimePlugin>> = Vec::new();
    if routing_changed {
        let smart_switch_enabled = zhuye_plugin::bundled_plugin_enabled_with_profile(
            "smart-switch",
            cfg.plugins.profile,
            enabled_plugins,
            &cfg.plugins.disabled_plugins,
        );
        rebuilt.push(Arc::new(
            zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(cfg, model, quota_tracker)
                .with_smart_switch_polling(smart_switch_enabled),
        ));
    }
    if prompts_changed {
        rebuilt.push(Arc::new(
            crate::bundled_plugins::SmartPromptPlugin::new()
                .with_default_selection(cfg.prompts.clone()),
        ));
    }
    if sanitize_changed {
        rebuilt.push(Arc::new(
            zhuye_plugin::PrivacyMaskingPlugin::new()
                .with_sanitize_marker(cfg.sanitize.as_ref().and_then(|s| s.marker.clone())),
        ));
    }
    rebuilt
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

/// 从 `AgentThread` 与 `ZhuyeConfig` 构造完整 `RuntimePluginExtras`，
/// 一次性接通 `PluginProfile`、宿主能力桥接、审批/权限锁及全套扩展 SPI 写入槽。
pub fn thread_runtime_plugin_extras(
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
) -> zhuye_plugin::RuntimePluginExtras {
    thread_runtime_plugin_extras_with_selection(thread, cfg, None)
}

/// 将 `config::PluginWasmConfig` 投影为 `plugin::WasmHostPolicy`（默认保守关闭，无反向依赖）。
pub fn wasm_host_policy_from_config(cfg: &ZhuyeConfig) -> zhuye_plugin::WasmHostPolicy {
    let w = &cfg.plugins.wasm;
    let trust_policy = match w.trust_mode {
        zhuye_config::WasmTrustMode::Off => zhuye_plugin::PluginWasmTrustPolicy::Off,
        zhuye_config::WasmTrustMode::OptionalVerified => {
            zhuye_plugin::PluginWasmTrustPolicy::OptionalVerified {
                trusted_public_keys_hex: w.trusted_public_keys.clone(),
            }
        }
        zhuye_config::WasmTrustMode::RequireSignature => {
            zhuye_plugin::PluginWasmTrustPolicy::RequireSignature {
                trusted_public_keys_hex: w.trusted_public_keys.clone(),
            }
        }
    };
    zhuye_plugin::WasmHostPolicy {
        trust_policy,
        http_allowlist: w.http_allowlist.clone(),
        http_timeout_secs: w.http_timeout_secs,
        http_max_response_bytes: w.http_max_response_bytes,
        persist_kv: w.persist_kv,
        kv_dir: zhuye_plugin::default_plugins_root().map(|p| p.join("kv")),
        max_kv_keys: w.max_kv_keys,
        max_kv_total_bytes: w.max_kv_total_bytes,
    }
}

/// 在 [`thread_runtime_plugin_extras`] 基础上显式注入启动/恢复期提示词选择策略。
pub fn thread_runtime_plugin_extras_with_selection(
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
    initial_prompt_selection: Option<zhuye_protocol::PromptSelection>,
) -> zhuye_plugin::RuntimePluginExtras {
    let tcfg = thread.config();
    zhuye_plugin::RuntimePluginExtras {
        profile: cfg.plugins.profile,
        host_bridge: Some(thread.host_bridge()),
        approval_context: Some(Arc::new(tcfg.approval_context.clone())),
        permission_mode: Some(Arc::clone(&tcfg.permission_mode)),
        sinks: zhuye_plugin::RuntimePluginSinks {
            prompt_transforms: Some(thread.plugin_prompt_transforms_handle()),
            tool_spec_transforms: Some(thread.plugin_tool_spec_transforms_handle()),
            post_tool_settlements: Some(thread.plugin_post_tool_settlements_handle()),
            op_handlers: Some(thread.plugin_op_handlers_handle()),
            state_snapshots: Some(thread.plugin_state_snapshots_handle()),
            mode_listeners: Some(thread.plugin_mode_listeners_handle()),
            interrupt_listeners: Some(thread.plugin_interrupt_listeners_handle()),
            turn_listeners: Some(thread.plugin_turn_listeners_handle()),
            capabilities: Some(thread.plugin_capabilities_handle()),
        },
        extra_prompt_dirs: tcfg.m4.as_ref().map_or_default(|m| m.prompt_dirs.clone()),
        initial_prompt_selection,
        wasm_policy: wasm_host_policy_from_config(cfg),
        extra_plugin_dirs: Vec::new(),
        nested_executor: Some(thread.nested_tool_executor()),
        spill_registry: Some(thread.spill_registry()),
    }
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
            model: Some("mock/test-model"),
            quota_tracker: None,
            enabled_plugins: &[],
            background_watch_policy: Some(policy),
            side_channel_driver: None,
            spill_registry: None,
            nested_executor: None,
            memory_editor: None,
            initial_prompt_selection: None,
        });
        let names: Vec<&str> = list.iter().map(|p| p.name()).collect();
        for expected in [
            "plan-mode",
            "goal-mode",
            "smart-prompt",
            "model-routing",
            "background-watch",
            "privacy-masking",
            "deliverables",
            "btw",
            "arena",
            "spill-locator",
            "memory-curator",
            "skill-curator",
            "turn-meter",
            "harness-profile",
            "code-mode",
            "workflow-dag",
        ] {
            assert!(names.contains(&expected), "默认插件清单缺少 {expected}");
        }
    }

    #[test]
    fn reload_runtime_plugins_rebuilds_only_affected_plugins() {
        let cfg = ZhuyeConfig::default();
        assert!(reload_runtime_plugins(&cfg, None, None, &[], false, false, false).is_empty());
        let rebuilt = reload_runtime_plugins(&cfg, Some("mock/m"), None, &[], true, false, false);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].name(), "model-routing");
        let rebuilt_prompts =
            reload_runtime_plugins(&cfg, Some("mock/m"), None, &[], false, true, false);
        assert_eq!(rebuilt_prompts.len(), 1);
        assert_eq!(rebuilt_prompts[0].name(), "smart-prompt");
        let rebuilt_sanitize =
            reload_runtime_plugins(&cfg, Some("mock/m"), None, &[], false, false, true);
        assert_eq!(rebuilt_sanitize.len(), 1);
        assert_eq!(rebuilt_sanitize[0].name(), "privacy-masking");
    }
}
