//! `background-watch` 进程内 `RuntimePlugin` —— 控制后台进程等待工具、提示词钩子与空闲期自动唤醒策略。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind, SystemMessage};
use zhuye_tools::BackgroundWatchPolicy;
use zhuye_tools::builtins::{BackgroundKillTool, BackgroundWaitTool};

use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

/// `background-watch` 插件运行时配置（对应 `[plugins.config.background-watch]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundWatchConfig {
    /// 后台命令在会话空闲期结束时自动唤醒 LLM 续跑。
    pub auto_wake_on_finish: bool,
    /// 非零退出码（失败）任务是否同样投递与自动唤醒。
    pub include_failed: bool,
    /// `background_wait` 默认等待超时（毫秒）。
    pub default_wait_timeout_ms: u64,
    /// 是否向模型暴露 `background_kill` 工具。
    pub kill_tool_enabled: bool,
}

impl Default for BackgroundWatchConfig {
    fn default() -> Self {
        Self {
            auto_wake_on_finish: true,
            include_failed: true,
            default_wait_timeout_ms: 120_000,
            kill_tool_enabled: true,
        }
    }
}

impl BackgroundWatchConfig {
    /// 用 `[plugins.config.background-watch]` JSON 覆盖默认配置。
    pub fn apply_plugin_json_override(&mut self, value: &serde_json::Value) {
        let Some(obj) = value.as_object() else {
            return;
        };
        if let Some(v) = obj.get("auto_wake_on_finish").and_then(|v| v.as_bool()) {
            self.auto_wake_on_finish = v;
        }
        if let Some(v) = obj.get("include_failed").and_then(|v| v.as_bool()) {
            self.include_failed = v;
        }
        if let Some(v) = obj.get("default_wait_timeout_ms").and_then(|v| v.as_u64()) {
            self.default_wait_timeout_ms = v.clamp(1_000, 600_000);
        }
        if let Some(v) = obj.get("kill_tool_enabled").and_then(|v| v.as_bool()) {
            self.kill_tool_enabled = v;
        }
    }

    pub fn fingerprint(&self) -> u64 {
        let mut fp = self.default_wait_timeout_ms;
        if self.auto_wake_on_finish {
            fp ^= 1 << 63;
        }
        if self.include_failed {
            fp ^= 1 << 62;
        }
        if self.kill_tool_enabled {
            fp ^= 1 << 61;
        }
        fp
    }
}

/// 仅在 `bash` 启动后台任务时触发的后置提示钩子（普通工具调用零开销，插件卸载即移除）。
struct BackgroundWatchHook {
    auto_wake: bool,
}

#[async_trait]
impl Hook for BackgroundWatchHook {
    fn name(&self) -> &str {
        "background_watch_guidance"
    }

    fn description(&self) -> &str {
        "当 bash(run_in_background=true) 启动后台命令时引导使用 background_wait 或等待自动唤醒"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::PostToolUse]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        let HookEvent::PostToolUse { tool, result, .. } = event else {
            return Ok(HookDecision::Allow);
        };
        let is_bg_bash = tool.eq_ignore_ascii_case("bash")
            && result.metadata.get("background").and_then(|v| v.as_bool()) == Some(true);
        if !is_bg_bash {
            return Ok(HookDecision::Allow);
        }
        let reminder = if self.auto_wake {
            "<system-reminder>后台进程监听已启用：严禁使用 sleep + background_status 定时轮询。若当前步骤即需要输出结果，请调用 `background_wait` 零轮询阻塞等待；若无其他立即工作，可直接结束本回合，进程结束时会自动唤醒续跑并注入结果。</system-reminder>"
        } else {
            "<system-reminder>严禁使用 sleep + background_status 定时轮询。可使用 `background_wait` 一次挂起等待后台进程完成或失败。</system-reminder>"
        };
        Ok(HookDecision::InjectMessage(SystemMessage::new(reminder)))
    }
}

/// 后台进程监听插件本体（默认启用；支持 `[plugins].disabled_plugins` 与运行期热重载）。
pub struct BackgroundWatchPlugin {
    policy: Option<Arc<BackgroundWatchPolicy>>,
    base_config: BackgroundWatchConfig,
}

impl BackgroundWatchPlugin {
    pub fn new(
        policy: Option<Arc<BackgroundWatchPolicy>>,
        base_config: BackgroundWatchConfig,
    ) -> Self {
        Self {
            policy,
            base_config,
        }
    }

    pub fn with_policy(policy: Arc<BackgroundWatchPolicy>) -> Self {
        Self::new(Some(policy), BackgroundWatchConfig::default())
    }

    /// 同步构建 `background-watch` 的策略、工具与钩子贡献，供 `ZhuyeBuilder::build()`
    /// 与异步 `RuntimePlugin::mount` 共用单一事实源，防止同步门面遗漏插件能力。
    pub fn build_contributions_sync(
        &self,
        plugin_config: Option<&serde_json::Value>,
    ) -> PluginContributions {
        let mut merged = self.base_config.clone();
        if let Some(cfg) = plugin_config {
            merged.apply_plugin_json_override(cfg);
        }

        if let Some(policy) = &self.policy {
            policy.apply(
                merged.auto_wake_on_finish,
                merged.include_failed,
                merged.default_wait_timeout_ms,
            );
        }

        let mut tools: Vec<(PluginToolTrust, Arc<dyn zhuye_tools::Tool>)> = vec![(
            PluginToolTrust::Builtin,
            Arc::new(BackgroundWaitTool::with_policy(self.policy.clone())),
        )];
        if merged.kill_tool_enabled {
            tools.push((PluginToolTrust::Builtin, Arc::new(BackgroundKillTool)));
        }

        let hooks: Vec<Arc<dyn Hook>> = vec![Arc::new(BackgroundWatchHook {
            auto_wake: merged.auto_wake_on_finish,
        })];

        PluginContributions {
            hooks,
            tools,
            prompt_sections: Vec::new(),
            traffic_transforms: Vec::new(),
            tasks: Vec::new(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl RuntimePlugin for BackgroundWatchPlugin {
    fn name(&self) -> &str {
        "background-watch"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_fingerprint(&self) -> u64 {
        let has_policy = u64::from(self.policy.is_some());
        self.base_config.fingerprint() ^ has_policy.rotate_left(5)
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut contributions = self.build_contributions_sync(Some(&ctx.config));
        if let Some(policy) = self.policy.clone() {
            let cancel = ctx.cancel;
            contributions.tasks.push(tokio::spawn(async move {
                cancel.cancelled().await;
                policy.reset();
            }));
        }
        Ok(contributions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zhuye_hooks::HookEngine;
    use zhuye_mcp::McpConnectionManager;
    use zhuye_skills::SkillsCatalog;
    use zhuye_subagent::SubAgentFactory;
    use zhuye_tools::{ToolOutput, ToolRegistry};

    use crate::{
        PluginBootstrapOptions, PluginReloadOptions, bootstrap_plugins_v2, reload_plugins_v2,
    };

    #[tokio::test]
    async fn plugin_mount_and_hot_disable_toggles_tools_hooks_and_policy() {
        let policy = Arc::new(BackgroundWatchPolicy::default());
        assert!(!policy.auto_wake_on_finish());

        let tools = Arc::new(ToolRegistry::new());
        let hooks = Arc::new(HookEngine::new());
        let (mcp_tx, _rx) = tokio::sync::mpsc::channel(4);
        let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
        let skills = Arc::new(SkillsCatalog::new());
        let registry = Arc::new(zhuye_llm::ModelRegistry::new());
        let session_id = zhuye_protocol::ThreadId::new();
        let factory = Arc::new(SubAgentFactory::new(
            session_id,
            "mock/test",
            registry.clone(),
            None,
            tools.clone(),
            tokio_util::sync::CancellationToken::new(),
            None,
        ));

        let rt = bootstrap_plugins_v2(
            tools.clone(),
            hooks.clone(),
            mcp,
            skills,
            factory,
            PluginBootstrapOptions {
                workspace: std::env::temp_dir(),
                session_id: zhuye_protocol::ThreadId::new(),
                model_registry: Arc::new(zhuye_llm::ModelRegistry::new()),
                enabled_plugins: Vec::new(),
                disabled_plugins: Vec::new(),
                plugin_configs: HashMap::new(),
                event_tx: None,
                runtime_plugins: vec![Arc::new(BackgroundWatchPlugin::with_policy(policy.clone()))],
                prompt_sections_sink: None,
                traffic_transforms_sink: None,
                extra: Default::default(),
            },
        )
        .await;

        assert!(tools.get("background_wait").is_some());
        assert!(tools.get("background_kill").is_some());
        assert!(policy.auto_wake_on_finish());

        // 运行期热禁用：工具立即卸载，自动唤醒开关同步复位为 false。
        reload_plugins_v2(
            &rt,
            PluginReloadOptions {
                enabled_plugins: Vec::new(),
                disabled_plugins: vec!["background-watch".into()],
                plugin_configs: HashMap::new(),
                updated_runtime_plugins: Vec::new(),
                ..Default::default()
            },
        )
        .await;
        tokio::task::yield_now().await;
        assert!(tools.get("background_wait").is_none());
        assert!(tools.get("background_kill").is_none());
        assert!(!policy.auto_wake_on_finish());

        // 重新启用并关闭 kill_tool_enabled 与 auto_wake_on_finish。
        let mut cfgs = HashMap::new();
        cfgs.insert(
            "background-watch".to_string(),
            serde_json::json!({
                "auto_wake_on_finish": false,
                "kill_tool_enabled": false,
                "default_wait_timeout_ms": 45000
            }),
        );
        reload_plugins_v2(
            &rt,
            PluginReloadOptions {
                enabled_plugins: vec!["background-watch@inline".into()],
                disabled_plugins: Vec::new(),
                plugin_configs: cfgs,
                updated_runtime_plugins: Vec::new(),
                ..Default::default()
            },
        )
        .await;
        assert!(tools.get("background_wait").is_some());
        assert!(tools.get("background_kill").is_none());
        assert!(!policy.auto_wake_on_finish());
        assert_eq!(policy.default_wait_timeout_ms(), 45_000);
    }

    #[tokio::test]
    async fn hook_only_injects_on_background_bash() {
        let hook = BackgroundWatchHook { auto_wake: true };
        let fg = HookEvent::PostToolUse {
            tool: "bash".into(),
            result: ToolOutput {
                content: vec![],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 5,
            },
            elapsed_ms: 5,
            args: None,
        };
        assert_eq!(hook.handle(&fg).await.unwrap(), HookDecision::Allow);

        let bg = HookEvent::PostToolUse {
            tool: "bash".into(),
            result: ToolOutput {
                content: vec![],
                is_error: false,
                metadata: serde_json::json!({ "background": true, "task_id": "bg-1" }),
                elapsed_ms: 1,
            },
            elapsed_ms: 1,
            args: None,
        };
        assert!(matches!(
            hook.handle(&bg).await.unwrap(),
            HookDecision::InjectMessage(_)
        ));
    }
}
