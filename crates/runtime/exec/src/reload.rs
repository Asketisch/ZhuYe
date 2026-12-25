//! Config 热重载:registry 替换、section diff、事件推送。
//!
//! 从原 `lib.rs` 原样抽出。这些自由函数构成单一职责的聚合点,
//! 既被 `async_main` 的 reload 任务调用,也被集成/单元测试覆盖。

use std::sync::Arc;

use zhuye_config::{ConfigSection, ConfigWatcher};
use zhuye_core::AgentConfig;
use zhuye_llm::ModelRegistry;
use zhuye_mcp::{McpConnectionManager, McpServerConfig};
use zhuye_plugin::runtime::{PluginReloadOptions, SharedPluginRuntime, reload_plugins_v2};
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::ToolRegistry;

use crate::apply_coordinator_from_config;

/// 监听 config watcher,每次变更重建 `ModelRegistry` 内的 provider client。
/// 已发出的 LLM 请求不受影响;下一个 turn 用新 client。
///
/// M8 P1b:除 registry 替换外,还会推一条 `EventMsg::ConfigReloaded`
/// 到 `event_tx`,让 headless `zhuye exec` 的 JSONL 流与 TUI 都能
/// 感知到本次 reload。`path` 是解析后的 config 文件路径,会带入
/// 事件 payload。
///
/// v0.2.2: 新增 `previous_cfg` / `agent_cfg` / `factory` / `recorder` 参数。
/// `previous_cfg` 用于和 `new_cfg` 做 `diff_sections`;`agent_cfg` 与
/// `factory` 用于把新的 model spec 推到 agent 线程与后续 spawn 的子 agent;
/// `recorder` 在 provider 真正变更时写第二次 `RolloutRecord::SessionMeta`,
/// 让热重载对 JSONL 也是可见的。Resume 分支没 factory,传 `None`。
/// 9 个参数超过 clippy 默认 7 上限 —— 同 `handle_reload`:这是单一职责
/// 纯路径聚合点,bundle 进 struct 增加跳转成本而无功能收益。
#[allow(clippy::too_many_arguments)]
pub fn spawn_reload_task(
    registry: Arc<ModelRegistry>,
    watcher: ConfigWatcher,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    path: std::path::PathBuf,
    previous_cfg: zhuye_config::ZhuyeConfig,
    agent_cfg: AgentConfig,
    factory: Option<Arc<SubAgentFactory>>,
    recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    mcp_manager: Option<Arc<McpConnectionManager>>,
    tools: Arc<ToolRegistry>,
    plugin_runtime: Option<SharedPluginRuntime>,
    hook_engine: Option<Arc<zhuye_hooks::HookEngine>>,
) {
    spawn_reload_task_with_lsp(
        registry,
        watcher,
        event_tx,
        path,
        previous_cfg,
        agent_cfg,
        factory,
        recorder,
        mcp_manager,
        None,
        tools,
        plugin_runtime,
        hook_engine,
    );
}

/// 监听 config watcher 并同步热重载（含可选 `[lsp_servers]` 连接管理器）。
#[allow(clippy::too_many_arguments)]
pub fn spawn_reload_task_with_lsp(
    registry: Arc<ModelRegistry>,
    watcher: ConfigWatcher,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    path: std::path::PathBuf,
    previous_cfg: zhuye_config::ZhuyeConfig,
    agent_cfg: AgentConfig,
    factory: Option<Arc<SubAgentFactory>>,
    recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    mcp_manager: Option<Arc<McpConnectionManager>>,
    lsp_manager: Option<Arc<zhuye_lsp::LspConnectionManager>>,
    tools: Arc<ToolRegistry>,
    plugin_runtime: Option<SharedPluginRuntime>,
    hook_engine: Option<Arc<zhuye_hooks::HookEngine>>,
) {
    tokio::spawn(async move {
        let mut rx = watcher.subscribe();
        // 注意:不能再在循环前预调一次 `rx.changed()`「跳过初始值」——
        // watch::Receiver 新订阅时已把当前值视为已见,那次预调会**吞掉
        // 启动后第一次真实变更**,loop 里的 `changed()` 则永远等不到
        // 第二次。直接进入循环:sender drop 时 `changed()` 返 Err 退出。
        // 在 reload 循环外持有 mutable 状态,每次迭代更新为最新 cfg。
        let mut prev = previous_cfg;
        while rx.changed().await.is_ok() {
            let new_cfg = rx.borrow().clone();
            match handle_reload_with_lsp(
                &prev,
                &new_cfg,
                &registry,
                &agent_cfg,
                factory.as_deref(),
                recorder.as_deref(),
                &path,
                &event_tx,
                mcp_manager.as_deref(),
                lsp_manager.as_deref(),
                &tools,
                plugin_runtime.as_ref(),
                hook_engine.as_ref(),
            )
            .await
            {
                Ok(()) => {
                    tracing::debug!("config reload handled; event pushed");
                    prev = new_cfg;
                }
                Err(e) => tracing::warn!(error = %e, "config reload emit failed"),
            }
        }
        tracing::debug!("config reload task exiting");
    });
}

/// M8 P1b + v0.2.2:纯(好吧,async)reload handler。
///
/// 流程:
/// 1. `apply_to_registry` 替换 provider `Arc<dyn ModelClient>`(M7)。
/// 2. `diff_sections(old, new)` 算出本轮变更的 section 列表。
/// 3. 若 `resolved_model_spec` 在 old/new 之间变了,调 `agent_cfg.set_model(...)`
///    与 `factory.set_default_model(...)` 同步推给运行中的 agent 和后续 spawn 的
///    子 agent;再 emit 一次 `SessionConfigured` + 写第二次 `RolloutRecord::SessionMeta`,
///    让 JSONL / TUI banner 都看到新 model。
/// 4. 推 `EventMsg::ConfigReloaded { sections_changed, .. }`。
///
/// registry apply 失败时**不**推送该事件
/// (M7 行为:保留旧 provider,仅 `tracing::warn!`)。
///
/// 抽取为 `pub` 自由函数,便于下方 `tests::` 中的单元测试覆盖事件构造
/// 路径,无需触碰 `notify` 或真实的 `ConfigWatcher`。
///
/// 10 个参数超过 clippy 默认 7 上限 —— 这是有意为之,本函数是单一职责
/// 的纯路径聚合点,bundle 参数进 struct 会增加跳转成本而无功能收益。
#[allow(clippy::too_many_arguments)]
pub async fn handle_reload(
    old_cfg: &zhuye_config::ZhuyeConfig,
    new_cfg: &zhuye_config::ZhuyeConfig,
    registry: &Arc<ModelRegistry>,
    agent_cfg: &AgentConfig,
    factory: Option<&SubAgentFactory>,
    recorder: Option<&dyn zhuye_protocol::RolloutRecorder>,
    path: &std::path::Path,
    event_tx: &tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    mcp_manager: Option<&McpConnectionManager>,
    tools: &ToolRegistry,
    plugin_runtime: Option<&SharedPluginRuntime>,
    hook_engine: Option<&Arc<zhuye_hooks::HookEngine>>,
) -> Result<(), String> {
    handle_reload_with_lsp(
        old_cfg,
        new_cfg,
        registry,
        agent_cfg,
        factory,
        recorder,
        path,
        event_tx,
        mcp_manager,
        None,
        tools,
        plugin_runtime,
        hook_engine,
    )
    .await
}

/// 支持可选 `LspConnectionManager` 的完整热重载入口。
#[allow(clippy::too_many_arguments)]
pub async fn handle_reload_with_lsp(
    old_cfg: &zhuye_config::ZhuyeConfig,
    new_cfg: &zhuye_config::ZhuyeConfig,
    registry: &Arc<ModelRegistry>,
    agent_cfg: &AgentConfig,
    factory: Option<&SubAgentFactory>,
    recorder: Option<&dyn zhuye_protocol::RolloutRecorder>,
    path: &std::path::Path,
    event_tx: &tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    mcp_manager: Option<&McpConnectionManager>,
    lsp_manager: Option<&zhuye_lsp::LspConnectionManager>,
    tools: &ToolRegistry,
    plugin_runtime: Option<&SharedPluginRuntime>,
    hook_engine: Option<&Arc<zhuye_hooks::HookEngine>>,
) -> Result<(), String> {
    // 修复原因/依据:仅在模型/端点/发现/窗口覆盖相关配置段确实变化时才重建
    // ModelRegistry 池。若只是 `[mcp_servers]` / `[hooks]` 等无关段变更(或
    // `old_cfg == new_cfg` 空重载),无条件 `apply_to_registry` 会重建所有连接池
    // 并在 mock 模式下用 `MockClient::from_env()` 顶掉在飞会话的脚本游标。
    // 词表与差异判定统一由 `ZhuyeConfig::diff` 提供（强类型穷尽解构）。
    let diff = old_cfg.diff(new_cfg);
    // 修复原因/依据：须在改写 ModelRegistry 之前解析 old_spec；否则 old_spec 失败返回 Err 时 registry 已被新配置改写，
    // 导致调用方保留 prev 却出现配置与运行时池状态不一致。
    let old_spec = zhuye_config::resolve_model_spec(old_cfg, registry)
        .await
        .map_err(|e| format!("resolve old model failed: {e}"))?;
    let mut applied_new_registry = false;
    if diff.affects_model_registry() {
        if let Err(e) = new_cfg.apply_to_registry(registry) {
            return Err(format!("apply_to_registry failed: {e}"));
        }
        applied_new_registry = true;
    }
    let sections_changed = diff.section_names();
    // `model = "free"` 这类运行时才知道的值要在**这里**重新解析 —— 配置
    // 改的可能是 `[model_discovery]` 规则,或 provider 换了(清单跟着变)。
    // 解析失败 → 本轮 reload 报错(保留旧 model)并回滚 registry,不静默沿用半更新状态。
    let new_spec = match zhuye_config::resolve_model_spec(new_cfg, registry).await {
        Ok(spec) => spec,
        Err(e) => {
            if applied_new_registry && let Err(rb_err) = old_cfg.apply_to_registry(registry) {
                tracing::warn!(error = %rb_err, "reload rollback apply_to_registry failed");
            }
            return Err(format!("resolve new model failed: {e}"));
        }
    };
    if let Some(m4) = agent_cfg.m4.as_ref() {
        m4.compactor
            .set_trigger_policy(zhuye_core::config::compact_trigger_policy(
                new_cfg.compact.trigger_tokens,
                new_cfg.compact.trigger_ratio,
            ));
    }
    let model_changed = old_spec != new_spec && new_spec.is_some();
    let effective_model = new_spec.as_deref().unwrap_or("");
    let effective_model = if effective_model.is_empty() {
        agent_cfg.current_model()
    } else {
        effective_model.to_owned()
    };
    agent_cfg
        .set_context_window_overrides(new_cfg.effective_context_window_overrides(&effective_model));
    if diff.contains(ConfigSection::Model)
        && let Some(effort) = new_cfg.resolve_reasoning_effort()
    {
        agent_cfg.set_effort(effort);
    }
    if let Some(new_model) = new_spec.as_ref() {
        if model_changed {
            agent_cfg.set_model(new_model.clone());
            if let Some(f) = factory {
                f.set_default_model(new_model.clone());
            }
            tracing::info!(
                old = old_spec.as_deref().unwrap_or("<none>"),
                new = %new_model,
                "config reload: model swapped"
            );
            // provider/model 真的变了 → 重新 emit SessionConfigured 让
            // TUI banner 刷新。
            //
            // v1.x:不再向 JSONL 写第二条 `SessionMeta`。此前每次热重载切
            // model 都 append 一条带**新 ThreadId::new()** 的 SessionMeta,
            // 导致同一 JSONL 文件出现多个 session id —— `list_sessions` 按
            // 首行 SessionMeta 的 id 归类,后续会话与文件名漂移,`/session`
            // 列表里一次对话变多条。SessionConfigured 事件足以刷新 banner,
            // JSONL 不需要重复 header(rotation 机制已保证多文件场景的连续性)。
            let _ = recorder; // 参数保留(签名稳定),仅不再写重复 header。
            // 修复原因/依据：热重载重建 SessionConfiguredEvent 时必须复用原会话的
            // `session_id`、计算后的 `context_window_size` 以及当前审批/沙箱策略，
            // 避免覆盖为随机 ThreadId 與硬编码默认值导致客户端状态失真。
            let sc = agent_cfg.session_configured_event(
                new_model.clone(),
                zhuye_llm::ModelRegistry::provider_name(new_model)
                    .unwrap_or("unknown")
                    .to_string(),
            );
            event_tx
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    zhuye_protocol::EventMsg::SessionConfigured(sc),
                ))
                .await
                .map_err(|e| format!("event_tx closed (SessionConfigured): {e}"))?;
        }
    }
    // 修复原因/依据：热重载更改模型或 `[routing]`/`[active]` 时必须同步刷新
    // `AgentConfig.policy`，否则 `model_call` 仍会读取启动期固化的旧 `policy.main.primary`
    // 与旧 `max_attempts`/路由策略。
    if model_changed || diff.any(&[ConfigSection::Routing, ConfigSection::Active]) {
        agent_cfg.set_policy(Arc::new(new_cfg.routing_policy_with(&effective_model)));
    }
    let event = zhuye_protocol::Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        zhuye_protocol::EventMsg::ConfigReloaded(zhuye_protocol::ConfigReloadedEvent {
            path: path.to_path_buf(),
            sections_changed: sections_changed.clone(),
            at: std::time::SystemTime::now(),
        }),
    );

    // v0.3: MCP server diff。校验失败不阻塞 ConfigReloaded 推送,
    // 只 warn + 跳过 reload —— 现有 server 继续运行,等下一次保存若
    // 配置仍有错用户能持续看到。
    if diff.contains(ConfigSection::McpServers) {
        if let Some(manager) = mcp_manager {
            match new_cfg.mcp_server_configs() {
                Ok(new_shapes) => {
                    let new_configs: Vec<McpServerConfig> =
                        new_shapes.into_iter().map(McpServerConfig::from).collect();
                    manager
                        .reload(new_configs, |_name, tool_names| {
                            for tn in tool_names {
                                tools.unregister(tn);
                            }
                        })
                        .await
                        .map_err(|e| format!("mcp reload: {e}"))?;
                }
                Err(e) => {
                    tracing::warn!(error = %e,
                        "MCP config invalid on reload; existing servers kept running");
                }
            }
        }
    }

    // `[lsp_servers]` 段变更 → 通过 `LspConnectionManager::reload` 增删并重启变化后的 LSP 服务。
    if diff.contains(ConfigSection::LspServers)
        && let Some(lsp) = lsp_manager
    {
        match new_cfg.lsp_server_configs() {
            Ok(shapes) => {
                let mut parsed = Vec::with_capacity(shapes.len());
                for shape in shapes {
                    let name = shape.name.clone();
                    match zhuye_lsp::LspServerConfig::try_from(shape) {
                        Ok(cfg) => parsed.push(cfg),
                        Err(e) => tracing::warn!(
                            server = %name,
                            error = %e,
                            "LSP config invalid on reload; skipping server"
                        ),
                    }
                }
                if let Err(e) = lsp.reload(parsed).await {
                    tracing::warn!(error = %e, "LSP reload failed");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "LSP config invalid on reload; existing servers kept running");
            }
        }
    }

    // v1.1.0 Phase 4:`[coordinator]` 段变更 → 热重载 coordinator 开关、
    // footer、WriteNote/ReadNotes 工具与 prompt_builder section。
    if diff.contains(ConfigSection::Coordinator) {
        if let Some(f) = factory {
            apply_coordinator_from_config(
                new_cfg,
                agent_cfg.current_workspace().as_path(),
                agent_cfg.m4.as_ref(),
                f,
                tools,
            );
        }
    }

    // Plugin v2: `[plugins]`、`[routing]`、`[prompts]` 或 `[sanitize]` 段变更 → 同步磁盘插件、`disabled_plugins`、
    // `[plugins.config.<name>]` 以及内置 `RuntimePlugin`。
    if diff.any(&[
        ConfigSection::Plugins,
        ConfigSection::Routing,
        ConfigSection::Prompts,
        ConfigSection::Sanitize,
    ]) {
        if let Some(rt) = plugin_runtime {
            let routing_changed = diff.contains(ConfigSection::Routing);
            let prompts_changed = diff.contains(ConfigSection::Prompts);
            let sanitize_changed = diff.contains(ConfigSection::Sanitize);
            let current_model = agent_cfg.current_model();
            let updated_runtime_plugins = zhuye_session::reload_runtime_plugins(
                &new_cfg,
                Some(&current_model),
                agent_cfg.quota_tracker.clone(),
                &new_cfg.plugins.enabled_plugins,
                routing_changed,
                prompts_changed,
                sanitize_changed,
            );
            reload_plugins_v2(
                rt,
                PluginReloadOptions {
                    enabled_plugins: new_cfg.plugins.enabled_plugins.clone(),
                    disabled_plugins: new_cfg.plugins.disabled_plugins.clone(),
                    plugin_configs: new_cfg.plugins.config.clone(),
                    profile: Some(new_cfg.plugins.profile),
                    updated_runtime_plugins,
                    reload_mode: zhuye_plugin::PluginReloadMode::DeferredForActiveSessions,
                },
            )
            .await;
            if routing_changed {
                tracing::info!("config reload: runtime routing plugins resynced from [routing]");
            }
        }
    }

    // v1.x:`[hooks]` 段变更 → 应用引擎级 enable/disable。此前 diff 检出
    // hooks 变更但无 handler —— 用户改 hook 开关静默不生效。引擎 API
    // 按名字幂等(未知名字 no-op),差集应用安全。
    if diff.contains(ConfigSection::Hooks) {
        if let Some(engine) = hook_engine {
            apply_hook_toggles(engine, &old_cfg.hooks, &new_cfg.hooks);
        }
    }

    // v1.2 P1-12:`[token_budget]` 段变更 → 更新会话预算上限。env
    // `ZHUYE_TOKEN_BUDGET` 优先于 TOML;`None` = 关闭预算(仅靠
    // max_iterations)。下一轮 `model_call` 读最新值。
    if diff.contains(ConfigSection::TokenBudget) {
        let budget = zhuye_core::config::token_budget_from_env(
            new_cfg
                .token_budget
                .as_ref()
                .and_then(|s| s.session_total_tokens),
        );
        agent_cfg.set_token_budget(budget);
        let per_turn_input = new_cfg
            .token_budget
            .as_ref()
            .and_then(|s| s.per_turn_input_tokens);
        agent_cfg.set_per_turn_input_tokens(per_turn_input);
        tracing::info!(
            ?budget,
            ?per_turn_input,
            "config reload: token_budget updated"
        );
    }

    if diff.contains(ConfigSection::AskUserQuestion) {
        let timeout_secs = new_cfg
            .ask_user_question
            .as_ref()
            .and_then(|s| s.resolved())
            .map(|r| r.default_timeout_secs);
        agent_cfg.set_ask_user_question_timeout_secs(timeout_secs);
        tracing::info!(
            ?timeout_secs,
            "config reload: ask_user_question timeout updated"
        );
    }

    // v1.x:`active.max_iterations` 段变更 → 更新全局迭代上限。env
    // `ZHUYE_MAX_ITERATIONS` 优先于 TOML;缺省回退默认 32。下一轮
    // `submission_loop` 构造 `NodeContext` 时读最新值。
    if diff.contains(ConfigSection::Active) {
        let max_iter = zhuye_core::config::max_iterations_from_env(new_cfg.active.max_iterations);
        agent_cfg.set_max_iterations(max_iter);
        tracing::info!(max_iter, "config reload: active.max_iterations updated");
    }

    // (`model-routing` 插件已在上方通过 `reload_plugins_v2` 完成热重挂;这里保留日志以维持可观测性。)
    if diff.contains(ConfigSection::Routing) {
        let n = new_cfg.effort_model_routes().len();
        tracing::info!(
            routes = n,
            "config reload: routing.complexity routes applied via model-routing plugin"
        );
    }

    // v1.x 功能 1:`[subagent_models]` 段变更 → 重建 child registry。
    // 后续 `spawn()` 拿新 registry(独立 base_url + api_key + model)。
    // `None` = 清除独立凭证,回退父子共享(向后兼容)。
    if diff.contains(ConfigSection::SubagentModels) {
        if let Some(f) = factory {
            let child_reg = new_cfg.to_child_registry().map(Arc::new);
            f.set_child_registry(child_reg.clone());
            tracing::info!(
                has_child_registry = child_reg.is_some(),
                "config reload: subagent_models updated"
            );
        }
    }

    // v1.x:`[cache_warming]` 段变更 → 更新保温调度器设置(下一轮 fire
    // 时生效;关闭即取消在飞保温任务)。此外任何配置重载都可能改动
    // 工具清单 / 提示词(插件热挂载、MCP 增删)→ 统一 bump 缓存代际,
    // 让保温候选在 fire 时失效重验。
    if diff.contains(ConfigSection::CacheWarming) {
        let settings = new_cfg
            .cache_warming
            .as_ref()
            .map_or_else(zhuye_llm::CacheWarmingSettings::default, |s| s.resolved());
        agent_cfg.enable_cache_warming(settings);
        tracing::info!("config reload: cache_warming updated");
    }
    let restart_only: Vec<&'static str> = diff
        .sections()
        .iter()
        .copied()
        .filter(|s| !s.is_hot_reloaded())
        .map(ConfigSection::as_str)
        .collect();
    if !restart_only.is_empty() {
        tracing::info!(
            sections = ?restart_only,
            "config reload: restart-only sections changed (will apply on next session)"
        );
    }
    if !diff.is_empty() {
        agent_cfg.bump_cache_generation();
    }

    event_tx
        .send(event)
        .await
        .map_err(|e| format!("event_tx closed: {e}"))
}

/// `[hooks]` 段的 `enabled` / `disabled` 差集 → 引擎级 enable/disable。
/// `enabled` 是显式白名单(离开 = disable,进入 = enable);`disabled`
/// 是显式黑名单(进入 = disable,离开 = enable)。引擎 API 幂等,
/// 未知名字 no-op。
fn apply_hook_toggles(
    engine: &Arc<zhuye_hooks::HookEngine>,
    old: &zhuye_config::HooksSection,
    new: &zhuye_config::HooksSection,
) {
    // owned 集合:两个 &Option 输入的生命周期不同,借用集合无法统一。
    let set = |opt: &Option<Vec<String>>| -> std::collections::HashSet<String> {
        opt.as_deref().unwrap_or_default().iter().cloned().collect()
    };
    let (old_enabled, new_enabled) = (set(&old.enabled), set(&new.enabled));
    let (old_disabled, new_disabled) = (set(&old.disabled), set(&new.disabled));
    let mut toggles: Vec<(bool, String)> = Vec::new();
    for name in new_disabled.difference(&old_disabled) {
        toggles.push((false, name.clone()));
    }
    for name in old_disabled.difference(&new_disabled) {
        toggles.push((true, name.clone()));
    }
    for name in old_enabled.difference(&new_enabled) {
        toggles.push((false, name.clone()));
    }
    for name in new_enabled.difference(&old_enabled) {
        toggles.push((true, name.clone()));
    }
    for (enable, name) in toggles {
        // 引擎 API 收 &str:借用后日志再拿所有权值。
        let applied = if enable {
            engine.enable(&name)
        } else {
            engine.disable(&name)
        };
        tracing::info!(hook = %name, enable, applied, "config reload: hook toggle");
    }
}

/// 比较两份 `ZhuyeConfig`,返回发生变化的 section 名列表（委托 `ZhuyeConfig::diff`）。
pub fn diff_sections_for_test(
    old: &zhuye_config::ZhuyeConfig,
    new: &zhuye_config::ZhuyeConfig,
) -> Vec<String> {
    old.diff(new).section_names()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证 `handle_reload_with_lsp` 在 `[lsp_servers]` 变更时纳入 `sections_changed` 并安全驱动空变更 reload。
    #[tokio::test]
    async fn handle_reload_with_lsp_tracks_lsp_section_change() {
        let old_cfg = zhuye_config::ZhuyeConfig::default();
        let mut new_cfg = old_cfg.clone();
        new_cfg.lsp_servers.servers.insert(
            "demo".into(),
            zhuye_config::schema::LspServerEntry {
                command: "python3".into(),
                args: vec!["-c".into(), "pass".into()],
                env: std::collections::HashMap::new(),
                file_patterns: vec![zhuye_config::LspFilePattern {
                    glob: "**/*.rs".into(),
                    language_id: "rust".into(),
                }],
                root_uri: None,
                initialization_options: None,
                timeout_ms: Some(1_000),
            },
        );
        // 测试段 diff 与事件通知链路，传入 None 作为 lsp_manager 避免外部子进程依赖；
        // LspConnectionManager::reload 自身已在 lsp::manager 测试中用真子进程闭环覆盖。
        let registry = Arc::new(ModelRegistry::new());
        let agent_cfg = AgentConfig::new("mock", std::path::PathBuf::from("/tmp"));
        let tools = ToolRegistry::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        handle_reload_with_lsp(
            &old_cfg,
            &new_cfg,
            &registry,
            &agent_cfg,
            None,
            None,
            std::path::Path::new("/tmp/config.toml"),
            &tx,
            None,
            None,
            &tools,
            None,
            None,
        )
        .await
        .expect("handle_reload_with_lsp succeeds");

        let ev = rx.recv().await.expect("ConfigReloaded emitted");
        match ev.msg {
            zhuye_protocol::EventMsg::ConfigReloaded(reloaded) => {
                assert!(reloaded.sections_changed.iter().any(|s| s == "lsp_servers"));
            }
            other => panic!("expected ConfigReloaded, got {other:?}"),
        }
    }
}
