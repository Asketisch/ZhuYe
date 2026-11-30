//! `zhuye-model-routing` —— 自动切换模型插件(`plugins/model-routing` 的能力本体)。
//!
//! 实现 `zhuye_plugin::RuntimePlugin`,把以下原位于核心运行时与入口层的策略逻辑整体收归插件:
//! - 启发式复杂度分级与迟滞防抖(`TierRouter`)
//! - 思考档位 → 模型映射(`effort_model_routes` / `complexity`)
//! - 凭据池耗尽跨模型 `fallbacks` 降级链
//! - 配额追踪(`QuotaTracker`)用量记账与耗尽冷却切换
//! - `models.dev` 目录 24h TTL 后台刷新协程(受插件取消令牌托管)

pub mod config;
pub mod hook;

use std::sync::Arc;

use async_trait::async_trait;
use zhuye_config::ZhuyeConfig;
use zhuye_llm::SharedQuotaTracker;
use zhuye_plugin::{PluginContributions, PluginMountContext, RuntimePlugin};

pub use config::{ModelRoutingConfig, TierBindingsConfig};
pub use hook::ModelRoutingHook;

/// 自动切换模型插件(`name = "model-routing"`),默认启用并支持运行期禁启用与配置热重载。
pub struct ModelRoutingPlugin {
    base_config: ModelRoutingConfig,
    quota_tracker: Option<SharedQuotaTracker>,
}

impl ModelRoutingPlugin {
    /// 以显式配置和可选配额追踪器构造插件实例。
    pub fn new(base_config: ModelRoutingConfig, quota_tracker: Option<SharedQuotaTracker>) -> Self {
        Self {
            base_config,
            quota_tracker,
        }
    }

    /// 从 [`ZhuyeConfig`] 自动桥接 `[routing.main]` 与 `[plugins.config.model-routing]` 构造插件实例。
    pub fn from_zhuye_config(
        cfg: &ZhuyeConfig,
        cli_model: Option<&str>,
        quota_tracker: Option<SharedQuotaTracker>,
    ) -> Self {
        let base_config = ModelRoutingConfig::from_zhuye_config(cfg, cli_model);
        Self::new(base_config, quota_tracker)
    }

    /// 构造默认配置的模型路由插件(供未读取配置文件的库门面路径使用)。
    pub fn with_defaults(quota_tracker: Option<SharedQuotaTracker>) -> Self {
        Self::new(ModelRoutingConfig::default(), quota_tracker)
    }
}

fn should_skip_models_dev_refresh(default_model: Option<&str>) -> bool {
    if std::env::var("ZHUYE_MODELS_DEV_REFRESH").as_deref() == Ok("0") {
        return true;
    }
    if let Some(m) = default_model {
        let provider = m.split_once('/').map_or(m, |(p, _)| p);
        if provider == "mock" || m.starts_with("mock") {
            return true;
        }
    }
    false
}

#[async_trait]
impl RuntimePlugin for ModelRoutingPlugin {
    fn name(&self) -> &str {
        "model-routing"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_fingerprint(&self) -> u64 {
        let tracker_bit = u64::from(self.quota_tracker.is_some());
        self.base_config.fingerprint() ^ tracker_bit.rotate_left(7)
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut merged = self.base_config.clone();
        merged.apply_plugin_json_override(&ctx.config);

        let tracker = if merged.quota_tracking {
            self.quota_tracker.clone()
        } else {
            None
        };
        let hook = Arc::new(ModelRoutingHook::new(
            merged.clone(),
            Some(Arc::clone(&ctx.model_registry)),
            tracker,
        ));

        let mut tasks = Vec::new();
        if merged.models_dev_refresh
            && !should_skip_models_dev_refresh(merged.default_model.as_deref())
        {
            let cancel = ctx.cancel.clone();
            tasks.push(tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::debug!("models.dev refresh cancelled on plugin unmount");
                    }
                    res = zhuye_llm::refresh_if_stale() => {
                        match res {
                            Ok(true) => tracing::debug!("models.dev 目录已按 TTL 后台刷新"),
                            Ok(false) => {}
                            Err(e) => tracing::debug!(
                                error = %e,
                                "models.dev 目录后台刷新失败(离线可用,沿用快照/磁盘缓存)"
                            ),
                        }
                    }
                }
            }));
        }

        Ok(PluginContributions {
            hooks: vec![hook],
            tools: Vec::new(),
            prompt_sections: Vec::new(),
            tasks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use zhuye_hooks::{HookEngine, HookEvent};
    use zhuye_mcp::McpConnectionManager;
    use zhuye_plugin::{PluginBootstrapOptions, bootstrap_plugins_v2, reload_plugins_v2};
    use zhuye_plugin::{PluginReloadOptions, SkillsCatalog, SubAgentFactory};
    use zhuye_protocol::{ReasoningEffortMirror, ThreadId};
    use zhuye_tools::ToolRegistry;

    #[tokio::test]
    async fn plugin_bootstrap_default_on_and_hot_disable_stops_routing() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Arc::new(ToolRegistry::new());
        let hooks = Arc::new(HookEngine::new());
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mcp = Arc::new(McpConnectionManager::new(tx));
        let skills = Arc::new(SkillsCatalog::new());
        let registry = Arc::new(zhuye_llm::ModelRegistry::new());
        for pool in ["anthropic", "deepseek"] {
            registry.register_pool(
                pool,
                zhuye_llm::CredentialPool {
                    entries: vec![zhuye_llm::PoolEntry {
                        client: Arc::new(zhuye_llm::providers::MockClient::new()),
                        label: "default".into(),
                        weight: 1,
                    }],
                },
            );
        }
        let factory = Arc::new(SubAgentFactory::new(
            ThreadId::new(),
            "mock/default",
            Arc::clone(&registry),
            None,
            Arc::clone(&tools),
            tokio_util::sync::CancellationToken::new(),
            None,
        ));

        let cfg = ZhuyeConfig {
            routing: Some(zhuye_config::RoutingSection {
                main: zhuye_config::SpecSlotConfig {
                    primary: Some("openai/gpt-5".into()),
                    fallbacks: vec!["anthropic/claude-sonnet-4".into()],
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        let plugin: Arc<dyn RuntimePlugin> =
            Arc::new(ModelRoutingPlugin::from_zhuye_config(&cfg, None, None));

        let shared = bootstrap_plugins_v2(
            tools,
            Arc::clone(&hooks),
            mcp,
            skills,
            factory,
            PluginBootstrapOptions {
                workspace: dir.path().to_path_buf(),
                session_id: ThreadId::new(),
                model_registry: Arc::clone(&registry),
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![plugin],
            },
        )
        .await;

        assert!(
            hooks
                .hook_names()
                .iter()
                .any(|n| n == "model-routing:router")
        );

        let exhausted_ev = HookEvent::OnModelPoolExhausted {
            current_spec: "openai/gpt-5".into(),
            role: "main".into(),
            attempt: 1,
            tried_specs: vec!["openai/gpt-5".into()],
            last_error_code: None,
            ctx: zhuye_hooks::HookContext {
                session_id: ThreadId::new(),
                turn_id: zhuye_protocol::TurnId::new(),
                workspace: dir.path().to_path_buf(),
                permission_mode: zhuye_protocol::PermissionMode::Auto,
                approval_policy: None,
            },
        };
        let sw = hooks
            .dispatch(&exhausted_ev)
            .await
            .resolve()
            .switched_model
            .expect("默认启用应触发 fallback 切换");
        assert_eq!(sw.model_spec, "anthropic/claude-sonnet-4");

        // 热重载禁用 model-routing 后,钩子立刻卸载,不再触发切换。
        reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["model-routing@inline".into()],
                plugin_configs: HashMap::new(),
                updated_runtime_plugins: Vec::new(),
            },
        )
        .await;
        assert!(
            !hooks
                .hook_names()
                .iter()
                .any(|n| n == "model-routing:router")
        );
        assert!(
            hooks
                .dispatch(&exhausted_ev)
                .await
                .resolve()
                .switched_model
                .is_none()
        );

        // 重新启用并叠加 [plugins.config.model-routing] 档位覆盖。
        let mut cfgs = HashMap::new();
        cfgs.insert(
            "model-routing".into(),
            serde_json::json!({
                "complexity": { "high": "deepseek/deepseek-reasoner" }
            }),
        );
        reload_plugins_v2(
            &shared,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: cfgs,
                updated_runtime_plugins: Vec::new(),
            },
        )
        .await;
        let before_ev = HookEvent::BeforeModelCall {
            model_spec: "openai/gpt-5".into(),
            effort: ReasoningEffortMirror::High,
            iteration: 0,
            prompt_chars: 100,
            last_user_text: "plan".into(),
            needs_tools: false,
            recent_failures: 0,
            ctx: zhuye_hooks::HookContext {
                session_id: ThreadId::new(),
                turn_id: zhuye_protocol::TurnId::new(),
                workspace: dir.path().to_path_buf(),
                permission_mode: zhuye_protocol::PermissionMode::Auto,
                approval_policy: None,
            },
        };
        let high_sw = hooks
            .dispatch(&before_ev)
            .await
            .resolve()
            .switched_model
            .expect("重新启用后应命中 complexity 覆盖");
        assert_eq!(high_sw.model_spec, "deepseek/deepseek-reasoner");
    }
}
