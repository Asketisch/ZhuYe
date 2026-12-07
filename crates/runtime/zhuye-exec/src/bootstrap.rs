//! Session 引导:装配 M4(agent 定义 / 记忆 / 技能 / 压缩器)、
//! M5(子代理工厂)、M6(MCP)、LSP,以及 resume 回放。
//!
//! 从 `lib.rs` 原样抽出。这些是较重的启动函数,由 `async_main` 的
//! 正常分支与 resume 分支调用。

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zhuye_llm::SharedModelRegistry;
use zhuye_lsp::{LspConnectionManager, LspLifecycleEvent, LspTool};
use zhuye_mcp::{
    McpConnectionManager, McpRuntimeSyncOptions, McpServerConfig, OnToolsSyncedCallback,
};

use zhuye_protocol::ThreadId;
use zhuye_subagent::{CallSubAgentTool, SubAgentFactory};
use zhuye_tools::ToolRegistry;

// ── M4 引导 ────────────────────────────────────────────────────────────

/// 为当前 session 构造 M4 依赖项:复用 `zhuye_session::bootstrap_m4` 单一事实源,
/// 并委托 `zhuye_session::register_session_m4_tools` 注册 `MemoryTool` 与 `PreferenceTool`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn bootstrap_m4(
    workspace: &std::path::Path,
    tools: &ToolRegistry,
    agent_name: &str,
    model: &str,
    registry: &SharedModelRegistry,
    thread_id: ThreadId,
    toml_trigger_tokens: Option<u32>,
    cfg: &zhuye_config::ZhuyeConfig,
    telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    compact_prefix_slot: zhuye_core::config::CompactPrefixSlot,
) -> Option<zhuye_core::config::M4Deps> {
    let out = zhuye_session::bootstrap_m4(zhuye_session::M4BootstrapOptions {
        workspace,
        agent_name,
        model,
        registry,
        thread_id,
        cfg,
        extra_prompt_dirs: &[],
        extra_skill_dirs: &[],
        rollout_base: None,
        rollout_enabled: true,
        toml_trigger_tokens,
        telemetry,
        compact_prefix_slot: Some(compact_prefix_slot),
        tools: Some(tools),
    });

    // 与 ZhuyeBuilder / side-channel 共用唯一记忆与偏好工具装配函数。
    let rollout_base = zhuye_rollout::path::default_base();
    zhuye_session::register_session_m4_tools(
        tools,
        &out,
        agent_name,
        thread_id,
        Some(rollout_base.as_path()),
    );

    Some(out.deps)
}
/// 在 M4 之上构建 M5 层面:一个以当前 thread 为根的 `SubAgentFactory`,
/// 以及在父 `ToolRegistry` 上为每个声明的 subagent spec 注册一个
/// `call_<role>` 工具。
///
/// v0 提供两个硬编码 spec slot,用户将来可通过
/// `~/.zhuye/subagents/*.md` 覆盖;现阶段只接入一个 `explorer` spec
/// 以端到端跑通路径。
///
/// v0.2.2: 返回 `Arc<SubAgentFactory>` —— `async_main` 需要把它交给
/// `spawn_reload_task`,以便热重载检测到 model 变更时同步更新
/// 调用 `factory.set_default_model()` 设定子代理默认模型。
#[allow(clippy::too_many_arguments)]
pub(crate) fn bootstrap_m5(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    thread_id: ThreadId,
    parent_recorder: Arc<dyn zhuye_protocol::RolloutRecorder>,
    m4: &zhuye_core::config::M4Deps,
    initial_cfg: &zhuye_config::ZhuyeConfig,
) -> Arc<SubAgentFactory> {
    // v1.x 功能 1:从 `[subagent_models]` 段构建独立 child registry,
    // 让 subagent 用独立的 base_url + api_key + model。`None` = 父子共享。
    let child_registry: Option<SharedModelRegistry> =
        initial_cfg.to_child_registry().map(|reg| Arc::new(reg));
    let factory = Arc::new(SubAgentFactory::new(
        thread_id,
        model.to_string(),
        registry.clone(),
        child_registry,
        tools.clone(),
        CancellationToken::new(),
        Some(parent_recorder),
    ));
    // v1.12:子代理会话落盘 —— SessionMeta 带 parent_session_id,桌面
    // 侧栏据血缘把子会话挂在父会话下(minimax code 形态)。
    factory.set_rollout_base(zhuye_rollout::path::default_base());
    factory.set_workspace(workspace.to_path_buf());
    // v1.1.0 Phase 6 P0:把 `M4Deps` 里的 subagent registry 注入 factory,
    // 后续 `CallSubAgentTool::execute` 写 + `pre_loop` 读走同一 Arc。
    factory.set_subagent_registry(m4.subagent_registry.clone());
    // v1.x 功能 6:注入父 skills catalog,让 subagent 也能 LoadSkill / 使用 skill。
    factory.set_parent_skills(m4.skills.clone());

    // v1.x 功能 2:合并 subagent spec —— 优先级
    // TOML `[[subagents]]` > workspace `.zhuye/subagents/*.md`
    // > home `~/.zhuye/subagents/*.md` > 硬编码 explorer(仅当全部为空时)。
    let ws_subagents = workspace.join(".zhuye").join("subagents");
    let home_subagents = zhuye_config::data_path_or_relative(&["subagents"]);
    let home_md = zhuye_subagent::load_subagents_dir(&home_subagents).unwrap_or_default();
    let ws_md = zhuye_subagent::load_subagents_dir(&ws_subagents).unwrap_or_default();
    let toml_specs = initial_cfg.subagents.clone();
    let mut configs = zhuye_subagent::merge_by_priority(vec![home_md, ws_md, toml_specs]);

    // 全部源为空时回退硬编码 explorer(向后兼容)。v1.6:文案外置为
    // 提示词库的 `subagent.explorer` section。v1.13:system_prompt 留空,
    // 由 subagent 工厂在 spawn 时按**子代理实际模型**解析该 section
    // (此前 `resolve("")` 在启动时焊死 default 层文案,换模型后角色
    // 提示词不跟随);section 缺失时工厂回落通用兜底句。
    if configs.is_empty() {
        configs.push(zhuye_config::SubagentSpecConfig {
            name: "Explorer".into(),
            role: "explorer".into(),
            model: None,
            system_prompt: String::new(),
            allowed_tools: vec!["bash".into(), "read".into(), "grep".into(), "glob".into()],
            allowed_skills: vec![],
            max_turns: None,
        });
    }

    // v1.4 子代理可见性:`call_<role>` 是运行时动态注册的工具,不在静态
    // `ALWAYS_ON_TOOLS` 中;而 `pre_loop` 按 `m4.skills.active_tool_names()`
    // 计算 `effective_tools`(模型可见工具集)。不在此把 `call_<role>` 补入
    // always-on 可见集,模型请求里就没有子代理工具的 schema,LLM 永远无法
    // 委派(离线 mock provider 无视实际工具列表回放脚本,只能靠运行时
    // 真实 LLM 测试暴露)。
    let call_tool_names: Vec<String> = configs
        .iter()
        .map(|sc| format!("call_{}", sc.role))
        .collect();

    // 把合并后的 `SubagentSpecConfig` 映射为 `SubAgentSpec` 并注册为
    // `call_<role>` 工具。`data_transfer` 走默认配置。
    for sc in configs {
        let spec = zhuye_subagent::SubAgentSpec {
            name: sc.name,
            role: sc.role.clone(),
            model: sc.model,
            system_prompt: sc.system_prompt,
            allowed_tools: sc.allowed_tools,
            data_transfer: Default::default(),
            max_turns: sc.max_turns,
            allowed_skills: sc.allowed_skills,
        };
        let role = sc.role;
        let tool: Arc<dyn zhuye_tools::Tool> =
            Arc::new(CallSubAgentTool::new(factory.clone(), spec));
        // v1.3:走 `register_runtime_tool` 应用 Runtime 源安全 floor。
        tools.register_runtime_tool(tool);
        tracing::debug!(role = %role, "registered subagent spec");
    }

    // 补入 always-on 可见集(见上方 v1.4 注释)。
    m4.skills.add_always_on_tools(call_tool_names);

    let _ = (workspace, agent_name);
    factory
}

// ── M6 引导 (v0.3: MCP) ────────────────────────────────────────────────

/// v0.3: 构造托管 MCP 连接管理器并异步启动 `[mcp_servers]` 配置中的服务端。
///
/// 即使 `[mcp_servers]` 初始为空，也始终返回挂载了内置生命周期同步 actor 的
/// `Arc<McpConnectionManager>`，以便后续 `reload` 或插件热挂载的 MCP 服务能立即
/// 享受串行工具对账、`ToolsChanged` 刷新与 `Elicitation` 桥接。
pub(crate) async fn bootstrap_m6(
    initial_cfg: &zhuye_config::ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    elicitation_waiters: zhuye_tools::McpElicitationWaiters,
    on_tools_synced: Option<OnToolsSyncedCallback>,
) -> Arc<McpConnectionManager> {
    let manager = McpConnectionManager::with_runtime_sync(McpRuntimeSyncOptions {
        tools,
        elicitation_waiters: Some(elicitation_waiters),
        host_event_tx: Some(event_tx),
        on_tools_synced,
    });
    let configs = match initial_cfg.mcp_server_configs() {
        Ok(c) if c.is_empty() => return manager,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "MCP config invalid; skipping all MCP servers");
            return manager;
        }
    };

    for cfg_shape in &configs {
        let cfg: McpServerConfig = McpServerConfig::from(cfg_shape.clone());
        let manager_clone = manager.clone();
        tokio::spawn(async move {
            if let Err(e) = manager_clone.start_server(cfg.clone()).await {
                tracing::warn!(
                    server = %cfg.name,
                    error = %e,
                    "MCP server failed to start"
                );
            }
        });
    }
    tracing::info!(
        mcp_servers = configs.len(),
        "MCP bootstrap: spawning start tasks"
    );
    manager
}

/// v0.5: 启动 LSP server 集合并注册 `lsp` 工具。
///
/// 流程(完全镜像 `bootstrap_m6`):
/// 0. `lsp_plugin_disabled` = lsp 门控插件显式禁用(`[plugins]
///    .disabled_plugins` 含 "lsp")→ 整体关闭(见函数体注释)。
/// 1. 校验 `[lsp_servers]` 配置,失败 → warn + 整段跳过。
/// 2. 构造 `LspConnectionManager` + 内置 mpsc channel `internal_tx` →
///    `LspLifecycleEvent`,由后台 task 转成
///    `EventMsg::LspServerStarted/Failed` 推到 `event_tx`。
/// 3. 单例注册 `LspTool` 到 `ToolRegistry::Runtime`(`lsp` 走 single tool
///    + `action` enum 分派,不需要 per-method 注册)。
/// 4. 返回 `Arc<LspConnectionManager>`,给 reload task 用于 diff 重启(Phase B)。
///
/// 单 server 启动失败仅 warn,不阻塞其它 server 与 agent 启动。
pub(crate) async fn bootstrap_lsp(
    initial_cfg: &zhuye_config::ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    lsp_plugin_disabled: bool,
) -> Option<Arc<LspConnectionManager>> {
    // lsp 门控插件(默认关):激活始终需要 `[lsp_servers]` 定义(config
    // 路径,语义不变);插件承载**粗粒度开关** —— 显式禁用
    // (`[plugins].disabled_plugins` 含 "lsp")时即使有配置也整体关闭
    // (lsp 工具不注册、server 不启动)。插件启用是无独立效果的显式
    // 表态(无 [lsp_servers] 定义时本函数同样因空配置返回 None)。
    if lsp_plugin_disabled {
        tracing::info!("lsp plugin explicitly disabled; skipping LSP bootstrap");
        return None;
    }
    let configs = match initial_cfg.lsp_server_configs() {
        Ok(c) if c.is_empty() => return None,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "LSP config invalid; skipping all LSP servers");
            return None;
        }
    };
    let (internal_tx, mut internal_rx) = tokio::sync::mpsc::channel::<LspLifecycleEvent>(32);
    let manager = Arc::new(LspConnectionManager::new(internal_tx));

    // 后台 task:internal event → protocol Event → event_tx。
    let event_tx_clone = event_tx;
    tokio::spawn(async move {
        while let Some(evt) = internal_rx.recv().await {
            let msg = match evt {
                LspLifecycleEvent::Started {
                    server,
                    methods,
                    language_ids,
                } => zhuye_protocol::EventMsg::LspServerStarted(
                    zhuye_protocol::LspServerStartedEvent {
                        server,
                        methods,
                        language_ids,
                    },
                ),
                LspLifecycleEvent::Failed {
                    server,
                    error,
                    will_retry,
                } => zhuye_protocol::EventMsg::LspServerFailed(
                    zhuye_protocol::LspServerFailedEvent {
                        server,
                        error,
                        will_retry,
                    },
                ),
                LspLifecycleEvent::Stopped { server: _ } => continue,
            };
            if event_tx_clone
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    msg,
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // 单例 LspTool 注册(对照 exec/lib.rs:794 的 register_if_absent 调用)。
    let tool = Arc::new(LspTool::new(manager.clone()));
    // v1.3:走 `register_runtime_tool` 应用 Runtime 源安全 floor。
    tools.register_runtime_tool(tool);

    // 并发启动每个 server。
    for cfg_shape in &configs {
        let cfg: zhuye_lsp::LspServerConfig = match cfg_shape.clone().try_into() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "LSP config shape→strong-type conversion failed");
                continue;
            }
        };
        let mgr = manager.clone();
        tokio::spawn(async move {
            if let Err(e) = mgr.start_server(cfg).await {
                tracing::warn!(error = %e, "LSP server failed to start");
            }
        });
    }
    tracing::info!(
        lsp_servers = configs.len(),
        "LSP bootstrap: spawning start tasks"
    );
    Some(manager)
}

/// 读取先前 session 的 JSONL,重建适用于 `AgentThread` 继续运行的初始
/// 消息列表(工具调用对忠实重建,语义见 `zhuye_core::resume`)。
/// 返回(可能为空的)消息列表与匹配的 `ThreadId`。
pub(crate) async fn bootstrap_resume(thread_id_str: &str) -> anyhow::Result<ResumeBundle> {
    let parsed = uuid::Uuid::parse_str(thread_id_str)
        .map_err(|e| anyhow::anyhow!("invalid thread id '{thread_id_str}': {e}"))?;
    let tid = ThreadId(parsed);
    let base = zhuye_rollout::path::default_base();
    let records = zhuye_rollout::reader::replay(&base, tid).await?;
    let hydrated = zhuye_core::SessionLedger::hydrate_from_records(tid, &records);

    Ok(ResumeBundle {
        thread_id: tid,
        initial_messages: hydrated.initial_messages.clone(),
        prompt_snapshot: hydrated.prompt_snapshot.clone(),
        unsettled_inputs: hydrated.unsettled_inputs.clone(),
        unsettled_tools: hydrated.unsettled_tools.clone(),
        hydrated: Some(hydrated),
    })
}

/// [`bootstrap_resume`] 的结果:匹配的 `ThreadId` 与重建出的初始消息。
pub struct ResumeBundle {
    pub thread_id: ThreadId,
    pub initial_messages: Vec<zhuye_llm::ChatMessage>,
    /// v1.x:最后一条 Prompt Snapshot(`(model, system_json)`);无快照
    /// 为 `None`。激活条件(model 匹配 + 代际)由消费方判定。
    pub prompt_snapshot: Option<(String, serde_json::Value)>,
    /// v1.x:输入守恒对账 —— 崩溃窗口里未完成 turn 的 id(≤5 条)。
    /// 消费方据此显式告知「上次有输入未完成」,**永不自动重放**。
    pub unsettled_inputs: Vec<String>,
    /// 上次进程退出时尚未结清的工具执行。
    pub unsettled_tools: Vec<zhuye_protocol::ToolExecutionUncertainEvent>,
    /// 单次重放派生出的全量水合状态（供 `headless::bootstrap_session` 直接挂载 `AgentConfig`）。
    pub hydrated: Option<zhuye_core::HydratedSession>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::{ContentBlock, MessageRole, RolloutRecord, ThreadId, TurnId};

    /// 构造一个临时 HOME,在其下 `.zhuye/sessions/<今天>/<tid>.jsonl` 写入
    /// 给定 records,返回 tid 字符串。`bootstrap_resume` 通过 `default_base()`
    /// 读 `$HOME/.zhuye/sessions`,因此临时 HOME 能隔离测试。
    fn write_session(records: &[RolloutRecord]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        // 找出 SessionMeta 拿 tid;若无则造一个。
        let tid = records
            .iter()
            .find_map(|r| match r {
                RolloutRecord::SessionMeta { session_id, .. } => Some(*session_id),
                _ => None,
            })
            .unwrap_or_else(ThreadId::new);
        let base = dir.path().join(".zhuye").join("sessions");
        let path = zhuye_rollout::path::session_path_at(&base, tid, chrono::Utc::now());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        for r in records {
            writeln!(f, "{}", serde_json::to_string(r).unwrap()).unwrap();
        }
        (dir, tid.0.to_string())
    }

    /// v1.2 P2:旧格式(Value::String)向后兼容 —— resume 仍能还原纯文本消息。
    #[tokio::test]
    async fn resume_legacy_string_format() {
        let tid = ThreadId::new();
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::Value::String("hi".into()),
            ),
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::Value::String("hello".into()),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            assert_eq!(bundle.initial_messages.len(), 2);
            // User → Text block
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::User(uc) => {
                    assert_eq!(uc.blocks.len(), 1);
                    match &uc.blocks[0] {
                        zhuye_llm::ContentBlock::Text { text } => assert_eq!(text, "hi"),
                        other => panic!("expected Text block, got {other:?}"),
                    }
                }
                other => panic!("expected User, got {other:?}"),
            }
            // Assistant → text field
            match &bundle.initial_messages[1] {
                zhuye_llm::ChatMessage::Assistant(ac) => {
                    assert_eq!(ac.text.as_deref(), Some("hello"));
                }
                other => panic!("expected Assistant, got {other:?}"),
            }
        })
        .await;
    }

    /// v1.2 P2:新格式(Value::Array ContentBlocks)—— user 消息完整还原。
    #[tokio::test]
    async fn resume_new_format_user_blocks() {
        let tid = ThreadId::new();
        let user_blocks = vec![ContentBlock::Text {
            text: "what is 2+2?".into(),
        }];
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::to_value(&user_blocks).unwrap(),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            assert_eq!(bundle.initial_messages.len(), 1);
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::User(uc) => {
                    assert_eq!(uc.blocks.len(), 1);
                    match &uc.blocks[0] {
                        zhuye_llm::ContentBlock::Text { text } => {
                            assert_eq!(text, "what is 2+2?")
                        }
                        other => panic!("expected Text block, got {other:?}"),
                    }
                }
                other => panic!("expected User, got {other:?}"),
            }
        })
        .await;
    }

    /// v1.2 P2:新格式 assistant —— Text + ToolUse + ToolResult 完整还原,
    /// 且 ToolResult 拆成独立 ChatMessage::Tool(provider 要求交替)。
    #[tokio::test]
    async fn resume_new_format_assistant_with_tool_calls() {
        let tid = ThreadId::new();
        let assistant_blocks = vec![
            ContentBlock::Text {
                text: "let me check".into(),
            },
            ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                args: serde_json::json!({"path": "/tmp/x"}),
            },
            ContentBlock::ToolResult {
                call_id: "call_1".into(),
                output: zhuye_protocol::ToolOutput {
                    content: vec![ContentBlock::Text {
                        text: "file contents".into(),
                    }],
                    is_error: false,
                    metadata: serde_json::Value::Null,
                    elapsed_ms: 0,
                },
            },
        ];
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::to_value(&assistant_blocks).unwrap(),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            // ToolResult 拆出独立 Tool 消息,所以是 2 条:Assistant(含 tool_calls) + Tool
            assert_eq!(
                bundle.initial_messages.len(),
                2,
                "got {:?}",
                bundle.initial_messages
            );
            // 第一条:Assistant,含 text + tool_calls
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::Assistant(ac) => {
                    assert_eq!(ac.text.as_deref(), Some("let me check"));
                    assert_eq!(ac.tool_calls.len(), 1);
                    assert_eq!(ac.tool_calls[0].id, "call_1");
                    assert_eq!(ac.tool_calls[0].name, "read_file");
                }
                other => panic!("expected Assistant, got {other:?}"),
            }
            // 第二条:Tool(ToolResult),call_id 配对
            match &bundle.initial_messages[1] {
                zhuye_llm::ChatMessage::Tool(tr) => {
                    assert_eq!(tr.call_id, "call_1");
                    assert!(!tr.is_error);
                }
                other => panic!("expected Tool, got {other:?}"),
            }
        })
        .await;
    }

    /// resume 测试改写全局 `HOME` 隔离 session 目录,并行执行会互相踩
    /// (`bootstrap_resume` 读到别的测试的临时 HOME → 0 条消息)。
    /// 互斥锁把这三个测试串行化;结束时还原原 HOME。用 tokio Mutex:
    /// 锁要横跨测试体的 await 点,std Mutex 会触发
    /// `clippy::await_holding_lock`。
    static HOME_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn with_isolated_home<F, Fut>(home: &std::path::Path, f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lock = HOME_MUTEX.lock().await;
        let orig = std::env::var("HOME").ok();
        let orig_zhuye = std::env::var("ZHUYE_HOME").ok();
        // SAFETY: 已持锁串行化;测试 runtime 为 current_thread,
        // 无其他线程在本测试改写 HOME 期间读取。
        // rollout 默认目录优先读 ZHUYE_HOME。只改 HOME 时,CI 若已设
        // ZHUYE_HOME,resume 会读到另一个空目录,消息变成空列表。
        unsafe {
            std::env::set_var("HOME", home);
            std::env::remove_var("ZHUYE_HOME");
        }
        f().await;
        // SAFETY: 同上,仍持锁。
        unsafe {
            match orig {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match orig_zhuye {
                Some(h) => std::env::set_var("ZHUYE_HOME", h),
                None => std::env::remove_var("ZHUYE_HOME"),
            }
        }
    }
}
