//! `ZhuyeConfig → AgentConfig` 统一映射、权限三层装配、沙箱解析与工具注册。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentConfig;
use zhuye_core::config::{CompactPrefixSlot, M4Deps};
use zhuye_core::subagent_registry::SubagentRuntimeRegistry;
use zhuye_llm::{CacheWarmingSettings, RoutingPolicy, SharedQuotaTracker};
use zhuye_permissions::{
    ChainedPermissionStore, FilePermissionStore, InMemoryPermissionStore, PermissionResolver,
    PermissionStore, PolicyConfig, PolicyEngine, RiskAwareYoloClassifier, StorePermissionResolver,
};
use zhuye_protocol::{PermissionMode, ThreadId};
use zhuye_sanitize::guard_stats::GuardStats;
use zhuye_sanitize::prompt_guard::PromptGuard;
use zhuye_telemetry::TelemetrySink;
use zhuye_tools::{ApprovalContext, BundledToolGates, ToolRegistry};

/// 构造会话 `AgentConfig` 时的附加运行期句柄。
#[derive(Default)]
pub struct AgentConfigOptions {
    pub initial_permission_mode: Option<PermissionMode>,
    pub approvals: Option<bool>,
    pub cancel: Option<CancellationToken>,
    pub session_id: Option<ThreadId>,
    pub telemetry: Option<Arc<TelemetrySink>>,
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
    pub quota_tracker: Option<SharedQuotaTracker>,
    pub token_budget: Option<u64>,
    pub max_iterations: Option<u32>,
    pub compact_prefix_slot: Option<CompactPrefixSlot>,
    pub policy: Option<Arc<RoutingPolicy>>,
    pub tool_defer_enabled: bool,
    pub cache_warming_override: Option<CacheWarmingSettings>,
    pub prompt_guard: Option<Arc<PromptGuard>>,
    pub guard_stats: Option<Arc<GuardStats>>,
    pub subagent_runtime: Option<Arc<SubagentRuntimeRegistry>>,
    pub approval_context: Option<ApprovalContext>,
    pub m4: Option<M4Deps>,
    pub extra_tool_env: HashMap<String, String>,
    pub apply_permissions: bool,
}

/// 解析 `[prompt_guard]` 与 env `ZHUYE_PROMPT_GUARD`（F01 起默认开启）。
pub fn resolve_prompt_guard(
    cfg: &ZhuyeConfig,
) -> (Option<Arc<PromptGuard>>, Option<Arc<GuardStats>>) {
    let prompt_guard_env = std::env::var("ZHUYE_PROMPT_GUARD")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase());
    let prompt_guard_enabled = match prompt_guard_env.as_deref() {
        Some("1") | Some("true") | Some("yes") => true,
        Some("0") | Some("false") | Some("no") => false,
        _ => cfg
            .prompt_guard
            .as_ref()
            .and_then(|s| s.enabled)
            .unwrap_or(true),
    };
    if !prompt_guard_enabled {
        return (None, None);
    }
    tracing::info!(
        "[prompt_guard] enabled (F01 起默认开启,置 [prompt_guard] enabled=false 或 \
         ZHUYE_PROMPT_GUARD=0 可关闭):工具输出与外部工具定义将做注入扫描"
    );
    (
        Some(Arc::new(PromptGuard::new())),
        Some(Arc::new(GuardStats::new())),
    )
}

/// `[sandbox]` 配置段 → `AgentConfig` 沙箱默认开关 / 可写目录 / 网络开关。
pub fn apply_sandbox_config(mut cfg: AgentConfig, zhuye_cfg: &ZhuyeConfig) -> AgentConfig {
    let sec = &zhuye_cfg.sandbox;
    if sec.os_level.is_none()
        && sec.writable_dirs.is_empty()
        && !sec.allow_network
        && sec.network_allowlist.is_empty()
        && !sec.strict_network
        && sec.protect_git.is_none()
    {
        return cfg;
    }
    let resolved = zhuye_sandbox::OsSandbox::resolve(
        sec.os_level,
        sec.writable_dirs.clone(),
        sec.allow_network,
    )
    .with_network_allowlist(sec.network_allowlist.clone(), sec.strict_network);
    tracing::info!(
        enabled = resolved.enabled,
        writable_dirs = sec.writable_dirs.len(),
        allow_network = sec.allow_network,
        allowlist = sec.network_allowlist.len(),
        strict_network = sec.strict_network,
        protect_git = ?sec.protect_git,
        "[sandbox] resolved → AgentConfig.sandbox_default (env 优先)"
    );
    cfg = cfg.with_sandbox_default(Some(resolved.enabled));
    cfg = cfg.with_sandbox_writable(resolved.writable_dirs);
    cfg = cfg.with_sandbox_network(Some(resolved.allow_network));
    cfg = cfg.with_sandbox_network_allowlist(resolved.network_allowlist, resolved.strict_network);
    cfg = cfg.with_sandbox_protect_git(sec.protect_git);
    cfg
}

/// 统一将 [`ZhuyeConfig`] 与运行时选项映射到 [`AgentConfig`]。
///
/// 覆盖沙箱、tool_journal、serial_turns、task_budget、dynamic_context、
/// provenance、context_window_overrides、initial_effort、cache_warming、
/// result_budget、web_search BRAVE_API_KEY、prompt_guard 与权限规则层。
pub fn apply_zhuye_config(
    mut cfg: AgentConfig,
    zhuye_cfg: &ZhuyeConfig,
    opts: AgentConfigOptions,
) -> AgentConfig {
    let model = cfg.current_model();
    let workspace = cfg.current_workspace();

    cfg = apply_sandbox_config(cfg, zhuye_cfg);
    if let Some(m4) = opts.m4 {
        cfg = cfg.with_m4(m4);
    }
    if let Some(ctx) = opts.approval_context {
        cfg = cfg.with_approval_context(ctx);
    }
    if let Some(on) = opts.approvals {
        cfg = cfg.with_approvals(on);
    }
    if let Some(policy) = opts.policy {
        cfg = cfg.with_policy(policy);
    }
    if let Some(budget) = opts.token_budget {
        cfg = cfg.with_token_budget(Some(budget));
    }
    if let Some(max_iter) = opts.max_iterations {
        cfg = cfg.with_max_iterations(max_iter);
    }
    if let Some(tracker) = opts.quota_tracker {
        cfg = cfg.with_quota_tracker(Some(tracker));
    }
    if let Some(sink) = opts.telemetry {
        cfg = cfg.with_telemetry(Some(sink));
    }
    let audit_log_ref = opts.audit_log.clone();
    if let Some(audit_log) = opts.audit_log {
        cfg = cfg.with_audit_log(Some(audit_log));
    }
    if let Some(cancel) = opts.cancel {
        cfg = cfg.with_cancel(cancel);
    }
    if let Some(id) = opts.session_id {
        cfg = cfg.with_session_id(id);
    }
    if let Some(rt) = opts.subagent_runtime {
        cfg = cfg.with_subagent_runtime(rt);
    }
    if let Some(mode) = opts.initial_permission_mode {
        cfg = cfg.with_initial_permission_mode(mode);
    }
    if let Some(slot) = opts.compact_prefix_slot {
        cfg = cfg.with_compact_main_prefix_slot(slot);
    }

    cfg = cfg
        .with_context_window_overrides(zhuye_cfg.effective_context_window_overrides(&model))
        .with_initial_effort(zhuye_cfg.resolve_reasoning_effort());

    // `[web_search]` → 工具级 env（含 secret:// 引用解引用、多后端 FailoverChain 与代理配置）。
    let mut tool_env = opts.extra_tool_env;
    if let Some(ws) = &zhuye_cfg.web_search {
        let secrets_dir = crate::security::default_secrets_dir();
        let resolve_opt = |raw: &Option<String>| -> Option<String> {
            let trimmed = raw.as_deref()?.trim();
            if trimmed.is_empty() {
                return None;
            }
            match crate::security::resolve_secret_reference_with_config(
                trimmed,
                zhuye_cfg.secrets.as_ref(),
                Some(secrets_dir.as_path()),
                audit_log_ref.as_deref(),
            ) {
                Ok(val) => Some(val),
                Err(e) => {
                    tracing::warn!(error = %e, "解析 web_search secret 引用失败，跳过该后端字段");
                    None
                }
            }
        };
        let brave_key = resolve_opt(&ws.api_key);
        let tavily_key = resolve_opt(&ws.tavily_api_key);
        if let Some(key) = &brave_key {
            tool_env.insert("BRAVE_API_KEY".to_string(), key.clone());
        }
        if let Some(key) = &tavily_key {
            tool_env.insert("TAVILY_API_KEY".to_string(), key.clone());
        }
        if let Some(proxy) = resolve_opt(&ws.proxy) {
            tool_env.insert("WEB_SEARCH_PROXY".to_string(), proxy);
        }
        let mut chain: Vec<zhuye_tools::guards::web_guard::BackendConfig> = Vec::new();
        for entry in &ws.backends {
            if let Some(kind) = zhuye_tools::guards::web_guard::SearchBackend::parse(&entry.backend)
            {
                chain.push(zhuye_tools::guards::web_guard::BackendConfig {
                    backend: kind,
                    endpoint: entry.endpoint.clone(),
                    api_key: resolve_opt(&entry.api_key).or_else(|| match kind {
                        zhuye_tools::guards::web_guard::SearchBackend::Brave => brave_key.clone(),
                        zhuye_tools::guards::web_guard::SearchBackend::Tavily => tavily_key.clone(),
                        _ => None,
                    }),
                });
            }
        }
        if chain.is_empty()
            && let Some(kind_str) = ws.backend.as_deref()
            && let Some(kind) = zhuye_tools::guards::web_guard::SearchBackend::parse(kind_str)
        {
            chain.push(zhuye_tools::guards::web_guard::BackendConfig {
                backend: kind,
                endpoint: ws.endpoint.clone(),
                api_key: match kind {
                    zhuye_tools::guards::web_guard::SearchBackend::Brave => brave_key,
                    zhuye_tools::guards::web_guard::SearchBackend::Tavily => tavily_key,
                    _ => brave_key.or(tavily_key),
                },
            });
        } else if ws.endpoint.as_deref().is_some_and(|e| !e.trim().is_empty()) {
            tool_env.insert(
                "SEARXNG_ENDPOINT".to_string(),
                ws.endpoint.clone().unwrap_or_default(),
            );
        }
        if !chain.is_empty()
            && let Ok(serialized) =
                serde_json::to_string(&zhuye_tools::guards::web_guard::FailoverChain::new(chain))
        {
            tool_env.insert("WEB_SEARCH_BACKENDS".to_string(), serialized);
        }
    }
    if !tool_env.is_empty() {
        cfg = cfg.with_tool_env(tool_env);
    }

    cfg.prompt_guard = opts.prompt_guard;
    cfg.guard_stats = opts.guard_stats;
    cfg.strict_tool_journal = zhuye_cfg.tool_journal.as_ref().is_some_and(|s| s.strict);
    cfg.serial_turns = zhuye_cfg.turn_scheduling.as_ref().is_some_and(|s| s.serial);
    cfg.task_budget_limits = zhuye_cfg.task_budget.as_ref().map(|s| s.limits());
    cfg = cfg
        .with_per_turn_input_tokens(
            zhuye_cfg
                .token_budget
                .as_ref()
                .and_then(|s| s.per_turn_input_tokens),
        )
        .with_max_cost_usd(zhuye_cfg.token_budget.as_ref().and_then(|s| s.max_cost_usd));
    if let Some(m) = zhuye_cfg.model.as_ref()
        && let Some(input_usd) = m.input_price_usd_per_mtok()
    {
        zhuye_llm::set_model_pricing_overrides(std::iter::once((
            model,
            input_usd,
            m.output_price_usd_per_mtok(),
        )));
    }
    cfg = cfg.with_ask_user_question_timeout_secs(
        zhuye_cfg
            .ask_user_question
            .as_ref()
            .and_then(|s| s.resolved())
            .map(|r| r.default_timeout_secs),
    );
    cfg.dynamic_context = zhuye_cfg
        .dynamic_context
        .as_ref()
        .is_some_and(|s| s.enabled);
    cfg.provenance_mode = match zhuye_cfg
        .provenance
        .as_ref()
        .and_then(|s| s.mode.as_deref())
    {
        Some(raw) => match zhuye_tools::sanitize::provenance::ProvenanceMode::parse(raw) {
            Some(mode) => mode,
            None => {
                // 修复原因/依据：未知 provenance.mode 若静默回退，用户会误以为已开启严格溯源策略。
                tracing::warn!(mode = %raw, "未识别的 provenance.mode 配置，回退默认值");
                Default::default()
            }
        },
        None => Default::default(),
    };
    cfg.tool_defer_enabled = opts.tool_defer_enabled;

    let warming_settings = opts
        .cache_warming_override
        .or_else(|| zhuye_cfg.cache_warming.as_ref().map(|s| s.resolved()));
    if let Some(settings) = warming_settings {
        cfg.enable_cache_warming(settings);
    }

    if let Some(section) = &zhuye_cfg.tool_results {
        let resolved = section.resolved();
        cfg.result_budget = Some(Arc::new(zhuye_tools::result_budget::ResultBudget {
            enabled: true,
            max_inline_bytes: resolved.max_inline_bytes,
            preview_chars: resolved.preview_chars,
            persist: resolved.persist,
            emit_locator: resolved.emit_locator,
        }));
    }

    if opts.apply_permissions {
        cfg = apply_permission_layers(cfg, zhuye_cfg, &workspace);
    }
    cfg
}

/// 权限三层装配（config > project > user）+ YOLO 分类器。
///
/// 使用同步构造接口，使同步 `ZhuyeBuilder::build` 与异步路径共享同一权限逻辑。
pub fn apply_permission_layers(
    mut cfg: AgentConfig,
    initial_cfg: &ZhuyeConfig,
    workspace: &Path,
) -> AgentConfig {
    let file_store: Arc<dyn PermissionStore> = match FilePermissionStore::with_default_home() {
        Ok(store) => Arc::new(store),
        Err(error) => {
            tracing::warn!(%error, "无法确定用户权限文件路径，仍应用会话与项目规则");
            Arc::new(InMemoryPermissionStore::new())
        }
    };
    let cfg_rules = initial_cfg
        .permissions
        .as_ref()
        .map_or_else(Vec::new, |sec| {
            let rules = sec.expanded_rules();
            tracing::info!(
                rules = rules.len(),
                "loaded permissions rules from config.toml [permissions]"
            );
            rules
        });
    let cfg_store: Arc<dyn PermissionStore> =
        Arc::new(InMemoryPermissionStore::with_rules(cfg_rules));

    let project_path = workspace.join(".zhuye").join("permissions.toml");
    let project_file = FilePermissionStore::with_path(project_path.clone());
    if let Ok(rules) = project_file.list_sync()
        && !rules.is_empty()
    {
        tracing::info!(
            rules = rules.len(),
            path = %project_path.display(),
            "loaded project permissions from .zhuye/permissions.toml"
        );
    }
    let project_store: Arc<dyn PermissionStore> = Arc::new(project_file);
    let chained: Arc<dyn PermissionStore> = Arc::new(ChainedPermissionStore::new(vec![
        cfg_store,
        project_store,
        file_store,
    ]));
    let policy_cfg = initial_cfg
        .permissions
        .as_ref()
        .map_or_else(PolicyConfig::default, |p| p.policy_config());
    let engine = PolicyEngine::new(policy_cfg);
    let resolver: Arc<dyn PermissionResolver> =
        Arc::new(StorePermissionResolver::with_engine(chained, engine));
    cfg = cfg.with_permission_resolver(resolver);
    cfg.yolo_classifier = Some(Arc::new(RiskAwareYoloClassifier::default()));
    cfg
}

/// 构造包含全部内置工具（含受门控控制的工具与 AST 工具）的默认工具注册表。
/// 构造并填满内置工具的注册表，同时注入 `[ask_user_question]` 的题数/选项上限与门控开关。
pub fn default_tool_registry_with_options(
    ask_user_question_max: Option<u32>,
    ask_user_question_max_options: Option<u8>,
    gates: zhuye_tools::BundledToolGates,
) -> std::sync::Arc<zhuye_tools::ToolRegistry> {
    let reg = default_tool_registry(ask_user_question_max, gates);
    if let Some(max_options) = ask_user_question_max_options {
        reg.register(std::sync::Arc::new(
            zhuye_tools::builtins::AskUserQuestionTool {
                max_questions: ask_user_question_max.unwrap_or(4).clamp(1, 4) as u8,
                max_options: max_options.clamp(1, 4),
            },
        ));
    }
    reg
}

pub fn default_tool_registry(
    ask_user_question_max: Option<u32>,
    gates: BundledToolGates,
) -> Arc<ToolRegistry> {
    let tools = Arc::new(ToolRegistry::default());
    zhuye_tools::register_builtin_tools_with_gates(
        &tools,
        ask_user_question_max,
        Arc::new(zhuye_ast::AstTool::new()),
        gates,
    );
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_config::schema::integrations::{WebSearchBackendEntry, WebSearchSection};

    #[test]
    fn apply_zhuye_config_maps_web_search_failover_chain_and_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ZhuyeConfig {
            web_search: Some(WebSearchSection {
                api_key: Some("brave-k".to_string()),
                tavily_api_key: Some("tavily-k".to_string()),
                backend: Some("brave".to_string()),
                endpoint: None,
                backends: vec![
                    WebSearchBackendEntry {
                        backend: "brave".to_string(),
                        endpoint: None,
                        api_key: None,
                    },
                    WebSearchBackendEntry {
                        backend: "tavily".to_string(),
                        endpoint: None,
                        api_key: None,
                    },
                ],
                proxy: Some("http://127.0.0.1:8888".to_string()),
            }),
            ..Default::default()
        };
        let applied = apply_zhuye_config(
            AgentConfig::new("mock/mock-1", dir.path()),
            &cfg,
            AgentConfigOptions::default(),
        );
        assert_eq!(
            applied.tool_env.get("BRAVE_API_KEY").map(String::as_str),
            Some("brave-k")
        );
        assert_eq!(
            applied.tool_env.get("TAVILY_API_KEY").map(String::as_str),
            Some("tavily-k")
        );
        assert_eq!(
            applied.tool_env.get("WEB_SEARCH_PROXY").map(String::as_str),
            Some("http://127.0.0.1:8888")
        );
        let raw_chain = applied.tool_env.get("WEB_SEARCH_BACKENDS").unwrap();
        let chain: zhuye_tools::guards::web_guard::FailoverChain =
            serde_json::from_str(raw_chain).unwrap();
        assert_eq!(chain.backends.len(), 2);
        assert_eq!(chain.backends[1].api_key.as_deref(), Some("tavily-k"));
    }

    #[tokio::test]
    async fn apply_zhuye_config_wires_permissions_policy_engine_and_decision_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ZhuyeConfig {
            permissions: Some(zhuye_config::PermissionsSection {
                precedence: Some("last_match".to_string()),
                unspecified_default: Some("deny".to_string()),
                self_protection: Some(true),
                deny_labels: None,
                unattended: Some(true),
                allow: vec!["Read".to_string()],
                deny: vec![],
                rules: vec![],
            }),
            ..Default::default()
        };
        let applied = apply_zhuye_config(
            AgentConfig::new("mock/mock-1", dir.path()),
            &cfg,
            AgentConfigOptions {
                apply_permissions: true,
                ..Default::default()
            },
        );
        let resolver = applied
            .permission_resolver
            .expect("apply_permissions=true must wire permission_resolver");
        // 未列明规则的工具因 unspecified_default="deny" 被拒绝，并保留稳定 reason code。
        let dec = resolver
            .resolve_with_decision("unknown_tool", None, &[])
            .await;
        assert_eq!(dec.action, zhuye_permissions::RuleMatch::Deny);
        assert_eq!(dec.reason.code(), "no_rules_default_deny");

        // 高危风险标签（sudo）直接触发 RiskLabel 硬拒，即使规则引擎配置了 last_match。
        let sudo_dec = resolver
            .resolve_with_decision("bash", Some("sudo rm -rf /tmp/test"), &[])
            .await;
        assert_eq!(sudo_dec.action, zhuye_permissions::RuleMatch::Deny);
        assert_eq!(sudo_dec.reason.code(), "risk_label:privilege_escalation");
    }
}
