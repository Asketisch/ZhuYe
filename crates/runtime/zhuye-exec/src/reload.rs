//! Config 热重载:registry 替换、section diff、事件推送。
//!
//! 从原 `lib.rs` 原样抽出。这些自由函数构成单一职责的聚合点,
//! 既被 `async_main` 的 reload 任务调用,也被集成/单元测试覆盖。

use std::sync::Arc;

use zhuye_config::ConfigWatcher;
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
            match handle_reload(
                &prev,
                &new_cfg,
                &registry,
                &agent_cfg,
                factory.as_deref(),
                recorder.as_deref(),
                &path,
                &event_tx,
                mcp_manager.as_deref(),
                &tools,
                plugin_runtime.as_ref(),
                hook_engine.as_ref(),
            )
            .await
            {
                Ok(()) => tracing::debug!("config reload handled; event pushed"),
                Err(e) => tracing::warn!(error = %e, "config reload emit failed"),
            }
            prev = new_cfg;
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
    // 修复原因/依据:仅在模型/端点/发现/窗口覆盖相关配置段确实变化时才重建
    // ModelRegistry 池。若只是 `[mcp_servers]` / `[hooks]` 等无关段变更(或
    // `old_cfg == new_cfg` 空重载),无条件 `apply_to_registry` 会重建所有连接池
    // 并在 mock 模式下用 `MockClient::from_env()` 顶掉在飞会话的脚本游标。
    let registry_cfg_changed = old_cfg.model_group != new_cfg.model_group
        || old_cfg.active != new_cfg.active
        || old_cfg.model != new_cfg.model
        || old_cfg.context_windows != new_cfg.context_windows
        || old_cfg.model_discovery != new_cfg.model_discovery;
    if registry_cfg_changed && let Err(e) = new_cfg.apply_to_registry(registry) {
        return Err(format!("apply_to_registry failed: {e}"));
    }
    let sections_changed = diff_sections(old_cfg, new_cfg);
    if old_cfg.prompts != new_cfg.prompts {
        *agent_cfg.prompt_default.write() = new_cfg.prompts.clone();
    }
    // `model = "free"` 这类运行时才知道的值要在**这里**重新解析 —— 配置
    // 改的可能是 `[model_discovery]` 规则,或 provider 换了(清单跟着变)。
    // 解析失败 → 本轮 reload 报错(保留旧 model),不静默沿用旧值。
    let old_spec = zhuye_config::resolve_model_spec(old_cfg, registry)
        .await
        .map_err(|e| format!("resolve old model failed: {e}"))?;
    let new_spec = zhuye_config::resolve_model_spec(new_cfg, registry)
        .await
        .map_err(|e| format!("resolve new model failed: {e}"))?;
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
            let sc = zhuye_protocol::SessionConfiguredEvent::new(
                new_model.clone(),
                provider_of_spec(new_model),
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
    if old_cfg.mcp_servers != new_cfg.mcp_servers {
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

    // v1.1.0 Phase 4:`[coordinator]` 段变更 → 热重载 coordinator 开关、
    // footer、WriteNote/ReadNotes 工具与 prompt_builder section。
    if sections_changed.iter().any(|s| s == "coordinator") {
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

    // Plugin v2: `[plugins]` 或 `[routing]` 段变更 → 同步磁盘插件、`disabled_plugins`、
    // `[plugins.config.<name>]` 以及内置 `RuntimePlugin`(`model-routing`)。
    if sections_changed
        .iter()
        .any(|s| s == "plugins" || s == "routing")
    {
        if let Some(rt) = plugin_runtime {
            let routing_changed = sections_changed.iter().any(|s| s == "routing");
            let updated_runtime_plugins: Vec<Arc<dyn zhuye_plugin::RuntimePlugin>> =
                if routing_changed {
                    vec![Arc::new(
                        zhuye_model_routing::ModelRoutingPlugin::from_zhuye_config(
                            &new_cfg,
                            Some(&agent_cfg.current_model()),
                            agent_cfg.quota_tracker.clone(),
                        ),
                    )]
                } else {
                    Vec::new()
                };
            reload_plugins_v2(
                rt,
                PluginReloadOptions {
                    enabled_plugins: new_cfg.plugins.enabled_plugins.clone(),
                    disabled_plugins: new_cfg.plugins.disabled_plugins.clone(),
                    plugin_configs: new_cfg.plugins.config.clone(),
                    updated_runtime_plugins,
                },
            )
            .await;
            if routing_changed {
                tracing::info!("config reload: model-routing plugin resynced from [routing]");
            }
        }
    }

    // v1.x:`[hooks]` 段变更 → 应用引擎级 enable/disable。此前 diff 检出
    // hooks 变更但无 handler —— 用户改 hook 开关静默不生效。引擎 API
    // 按名字幂等(未知名字 no-op),差集应用安全。
    if sections_changed.iter().any(|s| s == "hooks") {
        if let Some(engine) = hook_engine {
            apply_hook_toggles(engine, &old_cfg.hooks, &new_cfg.hooks);
        }
    }

    // v1.2 P1-12:`[token_budget]` 段变更 → 更新会话预算上限。env
    // `ZHUYE_TOKEN_BUDGET` 优先于 TOML;`None` = 关闭预算(仅靠
    // max_iterations)。下一轮 `model_call` 读最新值。
    if sections_changed.iter().any(|s| s == "token_budget") {
        let budget = zhuye_core::config::token_budget_from_env(
            new_cfg
                .token_budget
                .as_ref()
                .and_then(|s| s.session_total_tokens),
        );
        agent_cfg.set_token_budget(budget);
        tracing::info!(?budget, "config reload: token_budget updated");
    }

    // v1.x:`active.max_iterations` 段变更 → 更新全局迭代上限。env
    // `ZHUYE_MAX_ITERATIONS` 优先于 TOML;缺省回退默认 32。下一轮
    // `submission_loop` 构造 `NodeContext` 时读最新值。
    if sections_changed.iter().any(|s| s == "active") {
        let max_iter = zhuye_core::config::max_iterations_from_env(new_cfg.active.max_iterations);
        agent_cfg.set_max_iterations(max_iter);
        tracing::info!(max_iter, "config reload: active.max_iterations updated");
    }

    // (`model-routing` 插件已在上方通过 `reload_plugins_v2` 完成热重挂;这里保留日志以维持可观测性。)
    if sections_changed.iter().any(|s| s == "routing") {
        let n = new_cfg.effort_model_routes().len();
        tracing::info!(
            routes = n,
            "config reload: routing.complexity routes applied via model-routing plugin"
        );
    }

    // v1.x 功能 1:`[subagent_models]` 段变更 → 重建 child registry。
    // 后续 `spawn()` 拿新 registry(独立 base_url + api_key + model)。
    // `None` = 清除独立凭证,回退父子共享(向后兼容)。
    if sections_changed.iter().any(|s| s == "subagent_models") {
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
    if sections_changed.iter().any(|s| s == "cache_warming") {
        let settings = new_cfg
            .cache_warming
            .as_ref()
            .map_or_else(zhuye_llm::CacheWarmingSettings::default, |s| s.resolved());
        agent_cfg.enable_cache_warming(settings);
        tracing::info!("config reload: cache_warming updated");
    }
    if !sections_changed.is_empty() {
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

/// 比较两份 `ZhuyeConfig`,返回发生变化的 section 名列表。
/// v0.2.2 升级替代 M8 的 `vec!["all"]` 占位实现。
///
/// v0.3: 加 `mcp_servers` —— 走 `PartialEq` 直接比对,manager 用
/// `entry_unchanged` 做字段级细分(只重启真改了 command/args/env/url
/// 的 server,timeout 变化不 restart)。
pub fn diff_sections_for_test(
    old: &zhuye_config::ZhuyeConfig,
    new: &zhuye_config::ZhuyeConfig,
) -> Vec<String> {
    diff_sections(old, new)
}

pub(crate) fn diff_sections(
    old: &zhuye_config::ZhuyeConfig,
    new: &zhuye_config::ZhuyeConfig,
) -> Vec<String> {
    let mut out = Vec::new();
    if old.prompts != new.prompts {
        out.push("prompts".to_string());
    }
    if old.active != new.active {
        out.push("active".to_string());
    }
    // 模型组(`[[model_group]]`)是唯一的模型接入单元 —— 组变化(新增 /
    // 删除 / 改端点或凭据)统一报 "model_group"。
    if old.model_group != new.model_group {
        out.push("model_group".to_string());
    }
    if old.compact != new.compact {
        out.push("compact".to_string());
    }
    // v1.2 P1-12:`[token_budget]` 段变更 → reload 时重新生效(下一轮
    // model_call 读最新 budget)。预算变更不影响已计入的 session_usage。
    if old.token_budget != new.token_budget {
        out.push("token_budget".to_string());
    }
    if old.hooks != new.hooks {
        out.push("hooks".to_string());
    }
    if old.mcp_servers != new.mcp_servers {
        out.push("mcp_servers".to_string());
    }
    // v1.0.0-rc2: `[plugins]` 段变更 → PluginManager 走 sync 路径
    // (enable 新加的、disable 移除的、reload 修改的)。
    if old.plugins != new.plugins {
        out.push("plugins".to_string());
    }
    // v1.1.0 Phase 4: `[coordinator]` 段变更 → reload 时 coordinator
    // 重新生效(enabled / system_prompt_path / max_workers)。
    if old.coordinator != new.coordinator {
        out.push("coordinator".to_string());
    }
    // v1.2 P1: `[telemetry]` 段变更 → reload 时触发 writer 重开文件
    // (用户改了 dir / max_bytes / enabled)。
    if old.telemetry != new.telemetry {
        out.push("telemetry".to_string());
    }
    // v1.2 P1: `[goal]` 段变更 → reload 时重新生效(max_turns / 校验模型)。
    if old.goal != new.goal {
        out.push("goal".to_string());
    }
    // v1.x:`[cache_warming]` 段变更 → reload 时更新保温设置(下一轮
    // fire 时生效;关闭即取消在飞保温任务)。
    if old.cache_warming != new.cache_warming {
        out.push("cache_warming".to_string());
    }
    // v1.x 功能 2:`[[subagents]]` 段变更 → reload 时重建 spec 注册
    // (用户增删改 subagent 定义)。`Vec<SubagentSpecConfig>` 走 PartialEq。
    if old.subagents != new.subagents {
        out.push("subagents".to_string());
    }
    // `[web_search]` 段变更 → reload 报告(实际 key 注入发生在 bootstrap,
    // 热重载后下一进程实例生效;此处仅做 diff 通知)。
    if old.web_search != new.web_search {
        out.push("web_search".to_string());
    }
    // 修复原因/依据(L83):此前 `diff_sections` 遗漏 `routing` 与 `subagent_models`,
    // 下游 reload_plugins_v2 / rebuild_child_registry 虽监听这两个段名却永远收不到变更通知;
    // 补齐两端差异判定以打通热重载链路。
    if old.routing != new.routing {
        out.push("routing".to_string());
    }
    if old.subagent_models != new.subagent_models {
        out.push("subagent_models".to_string());
    }
    out
}

/// 把 `"{provider}/{model}"` 拆分,返回 provider 段。
/// 与 `zhuye_core::submission_loop::provider_of` 同语义 —— 这里是
/// SessionConfigured 重新 emit 时的局部副本,避免 `submission_loop` 私有
/// 工具跨 crate 暴露。
fn provider_of_spec(model_spec: &str) -> String {
    model_spec
        .split_once('/')
        .map_or_else(|| "unknown".to_string(), |(p, _)| p.to_string())
}
