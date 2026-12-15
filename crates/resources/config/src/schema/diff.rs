//! 强类型配置段差异比较（`ZhuyeConfig::diff`）。
//!
//! 将顶层 [`ZhuyeConfig`] 的 section 词表与差异判定统一收口在 schema 正主内，
//! 并通过无 `..` 通配符的穷尽解构强制保证：新增任何顶层配置段时，必须在此显式
//! 归类为 [`ConfigSection`] 或明确排除，从编译期杜绝热重载词表漏报漂移。

use super::ZhuyeConfig;

/// 顶层配置段枚举（与 `config.toml` 段名及 `ConfigReloadedEvent.sections_changed`
/// 的线格式字符串一一对应，排除内部迁移版本号 `config_version`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigSection {
    Prompts,
    Active,
    ModelGroup,
    Compact,
    TokenBudget,
    TaskBudget,
    Sandbox,
    Hooks,
    McpServers,
    LspServers,
    Plugins,
    Routing,
    SubagentModels,
    Coordinator,
    Sanitize,
    PromptGuard,
    Provenance,
    DynamicContext,
    AskUserQuestion,
    Model,
    ContextWindows,
    ModelDiscovery,
    Goal,
    CacheWarming,
    ToolResults,
    ToolJournal,
    TurnScheduling,
    Telemetry,
    Analytics,
    Notifications,
    PostgresSession,
    SseRedis,
    Bridge,
    Voice,
    Dap,
    Acp,
    WebSearch,
    Secrets,
    Rollout,
    Permissions,
    Subagents,
}

impl ConfigSection {
    /// 全部用户可见配置段列表（供遍历与全覆盖测试使用）。
    pub const ALL: [Self; 41] = [
        Self::Prompts,
        Self::Active,
        Self::ModelGroup,
        Self::Compact,
        Self::TokenBudget,
        Self::TaskBudget,
        Self::Sandbox,
        Self::Hooks,
        Self::McpServers,
        Self::LspServers,
        Self::Plugins,
        Self::Routing,
        Self::SubagentModels,
        Self::Coordinator,
        Self::Sanitize,
        Self::PromptGuard,
        Self::Provenance,
        Self::DynamicContext,
        Self::AskUserQuestion,
        Self::Model,
        Self::ContextWindows,
        Self::ModelDiscovery,
        Self::Goal,
        Self::CacheWarming,
        Self::ToolResults,
        Self::ToolJournal,
        Self::TurnScheduling,
        Self::Telemetry,
        Self::Analytics,
        Self::Notifications,
        Self::PostgresSession,
        Self::SseRedis,
        Self::Bridge,
        Self::Voice,
        Self::Dap,
        Self::Acp,
        Self::WebSearch,
        Self::Secrets,
        Self::Rollout,
        Self::Permissions,
        Self::Subagents,
    ];

    /// 返回对应的 TOML 段名 / 协议线格式键名（snake_case）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prompts => "prompts",
            Self::Active => "active",
            Self::ModelGroup => "model_group",
            Self::Compact => "compact",
            Self::TokenBudget => "token_budget",
            Self::TaskBudget => "task_budget",
            Self::Sandbox => "sandbox",
            Self::Hooks => "hooks",
            Self::McpServers => "mcp_servers",
            Self::LspServers => "lsp_servers",
            Self::Plugins => "plugins",
            Self::Routing => "routing",
            Self::SubagentModels => "subagent_models",
            Self::Coordinator => "coordinator",
            Self::Sanitize => "sanitize",
            Self::PromptGuard => "prompt_guard",
            Self::Provenance => "provenance",
            Self::DynamicContext => "dynamic_context",
            Self::AskUserQuestion => "ask_user_question",
            Self::Model => "model",
            Self::ContextWindows => "context_windows",
            Self::ModelDiscovery => "model_discovery",
            Self::Goal => "goal",
            Self::CacheWarming => "cache_warming",
            Self::ToolResults => "tool_results",
            Self::ToolJournal => "tool_journal",
            Self::TurnScheduling => "turn_scheduling",
            Self::Telemetry => "telemetry",
            Self::Analytics => "analytics",
            Self::Notifications => "notifications",
            Self::PostgresSession => "postgres_session",
            Self::SseRedis => "sse_redis",
            Self::Bridge => "bridge",
            Self::Voice => "voice",
            Self::Dap => "dap",
            Self::Acp => "acp",
            Self::WebSearch => "web_search",
            Self::Secrets => "secrets",
            Self::Rollout => "rollout",
            Self::Permissions => "permissions",
            Self::Subagents => "subagents",
        }
    }

    /// 该配置段是否会在运行时重建或影响 `ModelRegistry`（包含模型列表发现与窗口覆盖）。
    pub const fn affects_model_registry(self) -> bool {
        matches!(
            self,
            Self::ModelGroup
                | Self::Active
                | Self::Model
                | Self::ContextWindows
                | Self::ModelDiscovery
        )
    }

    /// 该配置段变更时是否会影响活跃线程配置/提示词快照（例如 `AgentConfig`、系统提示词、沙箱/预算/审批策略）。
    pub const fn affects_thread_snapshot(self) -> bool {
        matches!(
            self,
            Self::Prompts
                | Self::Active
                | Self::ModelGroup
                | Self::Compact
                | Self::TokenBudget
                | Self::TaskBudget
                | Self::Sandbox
                | Self::Hooks
                | Self::Routing
                | Self::SubagentModels
                | Self::Coordinator
                | Self::Sanitize
                | Self::PromptGuard
                | Self::Provenance
                | Self::DynamicContext
                | Self::AskUserQuestion
                | Self::Model
                | Self::Goal
                | Self::CacheWarming
                | Self::ToolResults
                | Self::ToolJournal
                | Self::TurnScheduling
                | Self::WebSearch
                | Self::Secrets
                | Self::Rollout
                | Self::Permissions
        )
    }

    /// 该配置段是否属于无需重建底层连接即可就地微调的运行参数（预算/压缩阈值/路由/模式/调度等）。
    pub const fn affects_in_place_tuning(self) -> bool {
        matches!(
            self,
            Self::Compact
                | Self::TokenBudget
                | Self::TaskBudget
                | Self::Routing
                | Self::SubagentModels
                | Self::AskUserQuestion
                | Self::Model
                | Self::ContextWindows
                | Self::CacheWarming
                | Self::ToolResults
                | Self::ToolJournal
                | Self::TurnScheduling
                | Self::WebSearch
                | Self::Permissions
        )
    }

    /// 该配置段变更时是否会影响插件、Hook、MCP、LSP 或扩展协调器的挂载与运行状态。
    pub const fn affects_plugins(self) -> bool {
        matches!(
            self,
            Self::Plugins
                | Self::Hooks
                | Self::McpServers
                | Self::LspServers
                | Self::Coordinator
                | Self::Subagents
                | Self::Goal
        )
    }

    /// 该配置段变更时是否已接入运行期热生效逻辑；`false` 表示当前仅随事件通知，重启会话生效。
    pub const fn is_hot_reloaded(self) -> bool {
        matches!(
            self,
            Self::Prompts
                | Self::Active
                | Self::ModelGroup
                | Self::Compact
                | Self::TokenBudget
                | Self::Hooks
                | Self::McpServers
                | Self::LspServers
                | Self::Plugins
                | Self::Routing
                | Self::SubagentModels
                | Self::Coordinator
                | Self::Model
                | Self::ContextWindows
                | Self::ModelDiscovery
                | Self::CacheWarming
        )
    }
}

/// 两份 [`ZhuyeConfig`] 的强类型差异结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDiff {
    changed: Vec<ConfigSection>,
}

impl ConfigDiff {
    /// 是否没有任何用户配置段发生变化。
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty()
    }

    /// 指定配置段是否发生变更。
    pub fn contains(&self, section: ConfigSection) -> bool {
        self.changed.contains(&section)
    }

    /// 给定切片中是否任一配置段发生变更。
    pub fn any(&self, sections: &[ConfigSection]) -> bool {
        sections.iter().any(|s| self.contains(*s))
    }

    /// 是否需要重建 `ModelRegistry`（任意模型组、活跃组、模型窗口或模型发现配置变更）。
    pub fn affects_model_registry(&self) -> bool {
        self.changed.iter().any(|s| s.affects_model_registry())
    }

    /// 是否影响活跃线程配置或系统提示词快照。
    pub fn affects_thread_snapshot(&self) -> bool {
        self.changed.iter().any(|s| s.affects_thread_snapshot())
    }

    /// 是否影响可就地热更新的运行调优参数（预算/压缩/路由/调度等）。
    pub fn affects_in_place_tuning(&self) -> bool {
        self.changed.iter().any(|s| s.affects_in_place_tuning())
    }

    /// 是否影响插件、Hook、MCP/LSP 服务或子代理/协调器扩展状态。
    pub fn affects_plugins(&self) -> bool {
        self.changed.iter().any(|s| s.affects_plugins())
    }

    /// 发生变更的强类型段集合。
    pub fn sections(&self) -> &[ConfigSection] {
        &self.changed
    }

    /// 转为协议事件 `ConfigReloadedEvent.sections_changed` 使用的字符串数组。
    pub fn section_names(&self) -> Vec<String> {
        self.changed
            .iter()
            .map(|s| s.as_str().to_string())
            .collect()
    }
}

impl ZhuyeConfig {
    /// 逐段比较两份 [`ZhuyeConfig`]，返回强类型 [`ConfigDiff`]。
    ///
    /// 修复原因/依据：此前 `exec/src/reload.rs` 手抄 16 组字符串比较，
    /// 曾先后发生 `routing` / `subagent_models`（L83）与 `model` / `context_windows` /
    /// `model_discovery` 漏报（导致 `sections_changed` 为空且跳过 `bump_cache_generation`）。
    /// 此处禁止使用 `..` 省略字段，确保每次扩展 schema 都强制更新 diff 映射。
    pub fn diff(&self, other: &Self) -> ConfigDiff {
        let mut changed = Vec::new();
        let ZhuyeConfig {
            active,
            prompts,
            model_group,
            compact,
            token_budget,
            task_budget,
            sandbox,
            hooks,
            mcp_servers,
            lsp_servers,
            plugins,
            routing,
            subagent_models,
            coordinator,
            sanitize,
            prompt_guard,
            provenance,
            dynamic_context,
            ask_user_question,
            model,
            context_windows,
            model_discovery,
            goal,
            cache_warming,
            tool_results,
            tool_journal,
            turn_scheduling,
            telemetry,
            analytics,
            notifications,
            postgres_session,
            sse_redis,
            bridge,
            voice,
            dap,
            acp,
            web_search,
            secrets,
            rollout,
            permissions,
            subagents,
            // 内部迁移版本号仅描述文件格式版本，不属于用户配置段差异。
            config_version: _,
        } = self;

        macro_rules! push_if_changed {
            ($field:expr, $other_field:expr, $variant:ident) => {
                if $field != $other_field {
                    changed.push(ConfigSection::$variant);
                }
            };
        }

        push_if_changed!(prompts, &other.prompts, Prompts);
        push_if_changed!(active, &other.active, Active);
        push_if_changed!(model_group, &other.model_group, ModelGroup);
        push_if_changed!(compact, &other.compact, Compact);
        push_if_changed!(token_budget, &other.token_budget, TokenBudget);
        push_if_changed!(task_budget, &other.task_budget, TaskBudget);
        push_if_changed!(sandbox, &other.sandbox, Sandbox);
        push_if_changed!(hooks, &other.hooks, Hooks);
        push_if_changed!(mcp_servers, &other.mcp_servers, McpServers);
        push_if_changed!(lsp_servers, &other.lsp_servers, LspServers);
        push_if_changed!(plugins, &other.plugins, Plugins);
        push_if_changed!(routing, &other.routing, Routing);
        push_if_changed!(subagent_models, &other.subagent_models, SubagentModels);
        push_if_changed!(coordinator, &other.coordinator, Coordinator);
        push_if_changed!(sanitize, &other.sanitize, Sanitize);
        push_if_changed!(prompt_guard, &other.prompt_guard, PromptGuard);
        push_if_changed!(provenance, &other.provenance, Provenance);
        push_if_changed!(dynamic_context, &other.dynamic_context, DynamicContext);
        push_if_changed!(ask_user_question, &other.ask_user_question, AskUserQuestion);
        push_if_changed!(model, &other.model, Model);
        push_if_changed!(context_windows, &other.context_windows, ContextWindows);
        push_if_changed!(model_discovery, &other.model_discovery, ModelDiscovery);
        push_if_changed!(goal, &other.goal, Goal);
        push_if_changed!(cache_warming, &other.cache_warming, CacheWarming);
        push_if_changed!(tool_results, &other.tool_results, ToolResults);
        push_if_changed!(tool_journal, &other.tool_journal, ToolJournal);
        push_if_changed!(turn_scheduling, &other.turn_scheduling, TurnScheduling);
        push_if_changed!(telemetry, &other.telemetry, Telemetry);
        push_if_changed!(analytics, &other.analytics, Analytics);
        push_if_changed!(notifications, &other.notifications, Notifications);
        push_if_changed!(postgres_session, &other.postgres_session, PostgresSession);
        push_if_changed!(sse_redis, &other.sse_redis, SseRedis);
        push_if_changed!(bridge, &other.bridge, Bridge);
        push_if_changed!(voice, &other.voice, Voice);
        push_if_changed!(dap, &other.dap, Dap);
        push_if_changed!(acp, &other.acp, Acp);
        push_if_changed!(web_search, &other.web_search, WebSearch);
        push_if_changed!(secrets, &other.secrets, Secrets);
        push_if_changed!(rollout, &other.rollout, Rollout);
        push_if_changed!(permissions, &other.permissions, Permissions);
        push_if_changed!(subagents, &other.subagents, Subagents);

        ConfigDiff { changed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn identical_configs_produce_empty_diff() {
        let cfg = ZhuyeConfig::default();
        let diff = cfg.diff(&cfg);
        assert!(diff.is_empty());
        assert!(!diff.affects_model_registry());
        assert!(diff.section_names().is_empty());
    }

    #[test]
    fn config_version_only_change_does_not_appear_in_diff() {
        let old = ZhuyeConfig::default();
        let mut new = old.clone();
        new.config_version = old.config_version + 1;
        assert!(old.diff(&new).is_empty());
    }

    #[test]
    fn section_names_are_unique_snake_case() {
        let names: HashSet<&str> = ConfigSection::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(names.len(), ConfigSection::ALL.len());
    }

    #[test]
    fn model_and_context_windows_and_discovery_trigger_registry_and_diff() {
        let base = ZhuyeConfig::default();

        let mut with_model = base.clone();
        with_model.model = Some(super::super::ModelSection {
            context_window: Some(128_000),
            ..Default::default()
        });
        let d_model = base.diff(&with_model);
        assert!(d_model.contains(ConfigSection::Model));
        assert!(d_model.affects_model_registry());
        assert_eq!(d_model.section_names(), vec!["model"]);

        let mut with_cw = base.clone();
        let cw: super::super::ContextWindowsSection =
            toml::from_str("\"custom-m\" = 65536").unwrap();
        with_cw.context_windows = Some(cw);
        let d_cw = base.diff(&with_cw);
        assert!(d_cw.contains(ConfigSection::ContextWindows));
        assert!(d_cw.affects_model_registry());

        let mut with_disc = base.clone();
        with_disc.model_discovery = Some(super::super::ModelDiscoverySection {
            enabled: false,
            ..Default::default()
        });
        let d_disc = base.diff(&with_disc);
        assert!(d_disc.contains(ConfigSection::ModelDiscovery));
        assert!(d_disc.affects_model_registry());
        assert!(!d_disc.affects_plugins());
        assert!(!d_disc.affects_thread_snapshot());
    }

    #[test]
    fn reload_impact_helpers_classify_tuning_snapshot_and_plugins() {
        let base = ZhuyeConfig::default();

        let mut tuning = base.clone();
        tuning.compact.trigger_tokens = Some(12_345);
        let d_tuning = base.diff(&tuning);
        assert!(d_tuning.affects_in_place_tuning());
        assert!(d_tuning.affects_thread_snapshot());
        assert!(!d_tuning.affects_plugins());
        assert!(!d_tuning.affects_model_registry());

        let mut plugin = base.clone();
        plugin.plugins.enabled_plugins.push("demo".into());
        let d_plugin = base.diff(&plugin);
        assert!(d_plugin.affects_plugins());
        assert!(!d_plugin.affects_in_place_tuning());
    }
}
