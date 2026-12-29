//! `smart-prompt` 插件端到端集成测试（从 `core` 抽离后的插件路径验证）。
//!
//! 覆盖：
//! - 多线程之间的 `prompt_selection` 与工作区提示词目录彼此隔离；
//! - 跨模型 fallback 后仍按会话 `PromptSelection` 切换系统提示词与 `tool.<name>` 描述；
//! - 精确模型层与厂商层提示词覆写生效，及 `zhuye_prompt::init_library` 兼容接口行为；
//! - 运行中热切换模型时 `Manual` 方案保持稳定；
//! - `Op::PromptCommand`（`List` / `Switch` / `Select`）重扫词库并刷新下轮请求；
//! - 禁用 `smart-prompt`（或 `PluginProfile::Pure`）时核心回落中性提示词、子代理策略快照撤回，且 `PromptCommand` 返回 `Error(code = "plugin_disabled")`。

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{Stream, stream};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use zhuye_agent_def::{AgentDefinition, SystemPromptSource};
use zhuye_config::ZhuyeConfig;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatRequest, CredentialPool, LlmError, ModelClient, ModelRegistry,
    PoolEntry, RoutingPolicy, SpecSlot,
};
use zhuye_mcp::McpConnectionManager;
use zhuye_plugin::native::ActivePromptPolicySnapshot;
use zhuye_plugin::runtime::{PluginBootstrapOptions, SharedPluginRuntime, bootstrap_plugins_v2};
use zhuye_protocol::{
    EventMsg, Op, PluginProfile, PromptAction, PromptSelection, Submission, ThreadId, UserInputItem,
};
use zhuye_session::bundled_plugins::SmartPromptPlugin;
use zhuye_session::{
    M4BootstrapOptions, bootstrap_m4, thread_runtime_plugin_extras_with_selection,
};
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::{ToolRegistry, builtins::EchoTool};

struct StubClient {
    batches: Mutex<Vec<Vec<ChatEvent>>>,
    last_request: Mutex<Option<ChatRequest>>,
}

impl StubClient {
    fn single(events: Vec<ChatEvent>) -> Self {
        Self {
            batches: Mutex::new(vec![events]),
            last_request: Mutex::new(None),
        }
    }

    fn many(batches: Vec<Vec<ChatEvent>>) -> Self {
        Self {
            batches: Mutex::new(batches),
            last_request: Mutex::new(None),
        }
    }
}

#[async_trait]
impl ModelClient for StubClient {
    fn name(&self) -> &str {
        "stub"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            prompt_caching: true,
            ..Default::default()
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        *self.last_request.lock() = Some(request);
        let events = {
            let mut guard = self.batches.lock();
            if guard.len() > 1 {
                guard.remove(0)
            } else {
                guard.first().cloned().unwrap_or_default()
            }
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn ok_batch(id: &str) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: id.into(),
            model: "stub-1".into(),
        },
        ChatEvent::ContentDelta("ok".into()),
        ChatEvent::MessageStop,
    ]
}

fn make_sub(text: &str) -> Submission {
    Submission {
        id: format!("sub-{}", uuid::Uuid::new_v4()),
        op: Op::UserInput {
            items: vec![UserInputItem::Text { text: text.into() }],
            thread_settings: Default::default(),
        },
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: None,
    }
}

fn make_prompts_dir(dir: &Path, provider: &str, model: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        dir.join(format!("{provider}.md")),
        format!(
            "## tool.echo\n{provider}-layer echo description.\n\n## system.main\n{provider}-layer main prompt.\n"
        ),
    )?;
    std::fs::write(
        dir.join(format!("{model}.md")),
        format!(
            "## system.main\n{model}-exact main prompt.\n\n## tool.echo\n{provider}-layer echo description.\n"
        ),
    )?;
    Ok(())
}

/// 进程级全局兼容库互斥锁，避免与 `zhuye_prompt::init_library` 测试互相踩踏。
static PROMPT_LIBRARY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn build_thread_with_smart_prompt(
    cfg: AgentConfig,
    registry: Arc<ModelRegistry>,
    app_cfg: &ZhuyeConfig,
    initial_selection: Option<PromptSelection>,
) -> (Arc<AgentThread>, SharedPluginRuntime) {
    let tools = Arc::new(ToolRegistry::new());
    tools.register_with_source(zhuye_tools::ToolSource::Builtin, Arc::new(EchoTool));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let (mcp_tx, _mcp_rx) = tokio::sync::mpsc::channel(16);
    let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
    let skills = Arc::new(SkillsCatalog::new());
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        thread.config().current_model(),
        Arc::clone(&registry),
        None,
        Arc::clone(&tools),
        thread.cancel_token().clone(),
        None,
    ));
    let extras =
        thread_runtime_plugin_extras_with_selection(&thread, app_cfg, initial_selection.clone());
    let rt = bootstrap_plugins_v2(
        tools,
        thread.hook_engine(),
        mcp,
        skills,
        factory,
        PluginBootstrapOptions {
            workspace: thread.config().current_workspace(),
            session_id: ThreadId::new(),
            model_registry: registry,
            enabled_plugins: app_cfg.plugins.enabled_plugins.clone(),
            disabled_plugins: app_cfg.plugins.disabled_plugins.clone(),
            plugin_configs: HashMap::new(),
            event_tx: Some(thread.session_event_sender()),
            runtime_plugins: vec![Arc::new(
                SmartPromptPlugin::new()
                    .with_default_selection(app_cfg.prompts.clone())
                    .with_initial_selection(initial_selection),
            )],
            prompt_sections_sink: Some(thread.plugin_prompt_sections_handle()),
            traffic_transforms_sink: Some(thread.plugin_traffic_transforms_handle()),
            extra: extras,
        },
    )
    .await;
    (thread, rt)
}

fn builtin_m4_with_prompt_dir(
    workspace: &Path,
    prompt_dir: &Path,
    registry: &Arc<ModelRegistry>,
) -> zhuye_core::config::M4Deps {
    let app_cfg = ZhuyeConfig::default();
    let extra = vec![prompt_dir.to_path_buf()];
    let mut out = bootstrap_m4(M4BootstrapOptions {
        workspace,
        agent_name: "default",
        model: "stub/m1",
        registry,
        thread_id: ThreadId::new(),
        cfg: &app_cfg,
        extra_prompt_dirs: &extra,
        extra_skill_dirs: &[],
        rollout_base: None,
        rollout_enabled: false,
        toml_trigger_tokens: None,
        telemetry: None,
        compact_prefix_slot: None,
        tools: None,
        isolate_skills: false,
    });
    // 强制使用仅含该测试目录的 prompt_dirs，避免受宿主 `~/.zhuye/prompts` 干扰。
    out.deps.prompt_dirs = extra;
    out.deps.active_agent_def = Arc::new(AgentDefinition {
        name: "tester".into(),
        source: SystemPromptSource::BuiltinDefault,
        ..Default::default()
    });
    out.deps
}

#[tokio::test]
async fn prompt_selection_and_workspace_are_isolated_between_threads() {
    let root = tempfile::tempdir().unwrap();
    let mut sessions = Vec::new();
    let mut clients = Vec::new();
    for text in ["第一个工作区", "第二个工作区"] {
        let dir = root.path().join(format!("p{}", sessions.len()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("default.md"), format!("## system.main\n{text}\n")).unwrap();
        let client = Arc::new(StubClient::single(ok_batch("m")));
        let registry = Arc::new(ModelRegistry::new());
        registry.register_pool(
            "stub",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: client.clone(),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let m4 = builtin_m4_with_prompt_dir(root.path(), &dir, &registry);
        let cfg = AgentConfig::new("stub/m1", root.path()).with_m4(m4);
        let app_cfg = ZhuyeConfig::default();
        let (thread, _rt) = build_thread_with_smart_prompt(cfg, registry, &app_cfg, None).await;
        sessions.push((thread, _rt));
        clients.push(client);
    }
    for (thread, _rt) in &sessions {
        let mut handle = thread.submit(make_sub("test")).await;
        while handle.next().await.is_some() {}
    }
    for (client, expected) in clients.iter().zip(["第一个工作区", "第二个工作区"]) {
        let request = client.last_request.lock().clone().unwrap();
        assert!(
            request
                .system
                .0
                .iter()
                .any(|block| block.text.contains(expected)),
            "请求应包含本线程对应的提示词文案 `{expected}`"
        );
    }
}

#[tokio::test]
async fn fallback_model_uses_session_system_prompt_and_tool_description() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("team-profile.md"),
        "## system.main\nfallback-session-profile\n\n## tool.echo\nfallback-echo-description\n",
    )
    .unwrap();
    let client = Arc::new(StubClient::single(ok_batch("fallback")));
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let m4 = builtin_m4_with_prompt_dir(tmp.path(), tmp.path(), &registry);
    let policy = RoutingPolicy {
        main: SpecSlot {
            primary: "unavailable/primary".into(),
            fallbacks: vec!["stub/m1".into()],
            weights: vec![1],
        },
        max_attempts: 1,
        ..Default::default()
    };
    let cfg = AgentConfig::new("unavailable/primary", tmp.path())
        .with_m4(m4)
        .with_policy(Arc::new(policy));
    let app_cfg = ZhuyeConfig::default();
    let (thread, _rt) = build_thread_with_smart_prompt(
        cfg,
        Arc::clone(&registry),
        &app_cfg,
        Some(PromptSelection::Manual {
            profile: "team-profile".into(),
        }),
    )
    .await;
    // Plugin v2: 跨模型 fallback 由 `model-routing` 插件通过 `OnModelPoolExhausted` 钩子承载。
    thread
        .hook_engine()
        .register(zhuye_model_routing::ModelRoutingHook::new(
            zhuye_model_routing::ModelRoutingConfig {
                fallbacks: vec!["stub/m1".into()],
                ..Default::default()
            },
            Some(registry),
            None,
        ));

    let mut handle = thread.submit(make_sub("fallback")).await;
    while handle.next().await.is_some() {}
    let request = client
        .last_request
        .lock()
        .clone()
        .expect("fallback request");
    assert!(
        request
            .system
            .0
            .iter()
            .any(|block| block.text.contains("fallback-session-profile"))
    );
    let echo = request.tools.iter().find_map(|tool| match tool {
        zhuye_llm::ToolSpec::Function {
            name, description, ..
        } if name == "echo" => Some(description.as_str()),
        _ => None,
    });
    assert_eq!(echo, Some("fallback-echo-description"));
}

#[tokio::test]
async fn model_layer_prompts_end_to_end() {
    let _library_guard = PROMPT_LIBRARY_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let prompts_dir = tmp.path().join("prompts");
    make_prompts_dir(&prompts_dir, "stub", "m1").expect("write prompt layers");

    // 1) 保留对传统全局提示词库兼容 API 的回归检查。
    zhuye_prompt::init_library(&[prompts_dir.as_path()], None);

    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(StubClient::single(ok_batch("m1")));
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: stub.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let m4 = builtin_m4_with_prompt_dir(tmp.path(), &prompts_dir, &registry);
    let cfg = AgentConfig::new("stub/m1", tmp.path()).with_m4(m4);
    let app_cfg = ZhuyeConfig::default();
    let (thread, _rt) = build_thread_with_smart_prompt(
        cfg,
        registry,
        &app_cfg,
        Some(PromptSelection::Manual {
            profile: "m1".into(),
        }),
    )
    .await;

    // 2) spec = stub/m1 -> 精确层 system.main + 厂商层 tool.echo 描述。
    let mut handle = thread.submit(make_sub("hi")).await;
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let req = stub.last_request.lock().clone().expect("model was called");
    assert!(
        req.system
            .0
            .iter()
            .any(|b| b.text.contains("m1-exact main prompt.")),
        "精确模型层 system.main 应在请求 system 中"
    );
    let echo_desc = req.tools.iter().find_map(|t| match t {
        zhuye_llm::ToolSpec::Function {
            name, description, ..
        } if name == "echo" => Some(description.clone()),
        _ => None,
    });
    assert_eq!(
        echo_desc.as_deref(),
        Some("stub-layer echo description."),
        "厂商层 tool.echo 描述应覆盖内嵌默认"
    );

    // 3) 重扫为空目录(模拟用户删除覆盖文件) -> 回落内嵌默认。
    let empty_dir = tmp.path().join("empty-prompts");
    std::fs::create_dir_all(&empty_dir).unwrap();
    zhuye_prompt::init_library(&[empty_dir.as_path()], None);
    let set = zhuye_prompt::library().resolve("stub/m1");
    assert!(
        set.get("system.main")
            .unwrap_or_default()
            .contains("先读后改"),
        "无用户层时应回落内嵌默认 system.main"
    );
    assert_ne!(
        set.get("tool.echo"),
        Some("stub-layer echo description."),
        "无用户层时 tool.echo 应回到内嵌默认"
    );

    // 清理：恢复全局库到内嵌默认，不污染其他测试。
    zhuye_prompt::init_library(&[], None);
}

#[tokio::test]
async fn hot_model_swap_keeps_manual_selection_stable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let prompts_dir = tmp.path().join("prompts");
    make_prompts_dir(&prompts_dir, "stub", "m1").expect("write prompt layers");
    std::fs::write(
        prompts_dir.join("m2.md"),
        "## system.main\nm2-exact main prompt.\n",
    )
    .expect("write m2 layer");

    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(StubClient::many(vec![ok_batch("t1"), ok_batch("t2")]));
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: stub.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let m4 = builtin_m4_with_prompt_dir(tmp.path(), &prompts_dir, &registry);
    let cfg = AgentConfig::new("stub/m1", tmp.path()).with_m4(m4);
    let app_cfg = ZhuyeConfig::default();
    let (thread, _rt) = build_thread_with_smart_prompt(
        cfg,
        registry,
        &app_cfg,
        Some(PromptSelection::Manual {
            profile: "m1".into(),
        }),
    )
    .await;

    let mut handle = thread.submit(make_sub("first turn")).await;
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let req1 = stub.last_request.lock().clone().expect("first request");
    assert!(
        req1.system
            .0
            .iter()
            .any(|b| b.text.contains("m1-exact main prompt.")),
        "切换前请求应命中 m1 精确层"
    );

    // 热切换模型但当前方案为 Manual("m1") -> 应保持手动选中的 m1 层。
    thread.config().set_model("stub/m2");
    let mut handle = thread.submit(make_sub("second turn")).await;
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let req2 = stub.last_request.lock().clone().expect("second request");
    assert!(
        req2.system
            .0
            .iter()
            .any(|b| b.text.contains("m1-exact main prompt.")),
        "热切换后手动方案应保持不变"
    );
    assert!(
        !req2
            .system
            .0
            .iter()
            .any(|b| b.text.contains("m2-exact main prompt.")),
        "热切换后不应自动应用其他方案"
    );
}

#[tokio::test]
async fn prompt_command_lists_and_rescans_library() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let prompts_dir = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    std::fs::write(
        prompts_dir.join("m1.md"),
        "## system.main\nm1-exact main prompt.\n",
    )
    .expect("write m1 layer");

    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(StubClient::single(ok_batch("m1")));
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: stub.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let m4 = builtin_m4_with_prompt_dir(tmp.path(), &prompts_dir, &registry);
    let cfg = AgentConfig::new("stub/m1", tmp.path()).with_m4(m4);
    let app_cfg = ZhuyeConfig::default();
    let (thread, _rt) = build_thread_with_smart_prompt(cfg, registry, &app_cfg, None).await;

    let make_op_sub = |op: Op| Submission {
        id: "prompt-op".into(),
        op,
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: Some("prompt".into()),
    };

    // ── List：可用层含目录里的 m1 + 内置厂商层。
    let mut handle = thread
        .submit(make_op_sub(Op::PromptCommand {
            action: PromptAction::List,
        }))
        .await;
    let mut saw_list = false;
    while let Some(ev) = handle.next().await {
        if let EventMsg::PromptList(info) = ev.msg {
            assert!(info.available.iter().any(|l| l == "m1"));
            assert!(info.available.iter().any(|l| l == "claude"));
            assert_eq!(info.current_spec, "stub/m1");
            assert_eq!(info.profile, "default");
            saw_list = true;
        }
    }
    assert!(saw_list, "List 应答 PromptList 事件");

    // ── Switch：重扫后应答 PromptSwitched；随后选中 m2 并切模型，下一请求命中 m2。
    std::fs::write(
        prompts_dir.join("m2.md"),
        "## system.main\nm2-exact main prompt.\n",
    )
    .expect("write m2 layer");
    let mut handle = thread
        .submit(make_op_sub(Op::PromptCommand {
            action: PromptAction::Switch { layer: None },
        }))
        .await;
    let mut saw_switched = false;
    while let Some(ev) = handle.next().await {
        if let EventMsg::PromptSwitched(info) = ev.msg {
            assert_eq!(info.action, "reload");
            saw_switched = true;
        }
    }
    assert!(saw_switched, "Switch 应答 PromptSwitched 事件");

    let mut handle = thread
        .submit(make_op_sub(Op::PromptCommand {
            action: PromptAction::Select {
                selection: Some(PromptSelection::Manual {
                    profile: "m2".into(),
                }),
            },
        }))
        .await;
    while handle.next().await.is_some() {}

    thread.config().set_model("stub/m2");
    let mut handle = thread.submit(make_sub("after rescan")).await;
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let req = stub
        .last_request
        .lock()
        .clone()
        .expect("request after rescan");
    assert!(
        req.system
            .0
            .iter()
            .any(|b| b.text.contains("m2-exact main prompt.")),
        "重扫后的库应在下一请求生效 m2 层"
    );
}

#[tokio::test]
async fn disabled_smart_prompt_uses_neutral_core_and_rejects_prompt_command() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let prompts_dir = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    std::fs::write(
        prompts_dir.join("default.md"),
        "## system.main\nshould-not-inject-when-disabled\n\n## tool.echo\nshould-not-override-echo\n",
    )
    .unwrap();

    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(StubClient::single(ok_batch("m1")));
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: stub.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let m4 = builtin_m4_with_prompt_dir(tmp.path(), &prompts_dir, &registry);
    let cfg = AgentConfig::new("stub/m1", tmp.path()).with_m4(m4);
    let mut app_cfg = ZhuyeConfig::default();
    app_cfg.plugins.profile = PluginProfile::Pure;
    let (thread, _rt) = build_thread_with_smart_prompt(cfg, registry, &app_cfg, None).await;

    // `Pure` 档位未启用 `smart-prompt`：策略快照不可见、用户层与工具描述覆写不生效。
    assert!(thread.plugin_snapshot_provider("smart-prompt").is_none());

    let mut handle = thread.submit(make_sub("hello pure")).await;
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let req = stub.last_request.lock().clone().expect("pure mode request");
    assert!(
        !req.system
            .0
            .iter()
            .any(|b| b.text.contains("should-not-inject-when-disabled")),
        "关闭 smart-prompt 后外置 default.md 不应覆写系统提示词"
    );
    let echo_desc = req.tools.iter().find_map(|t| match t {
        zhuye_llm::ToolSpec::Function {
            name, description, ..
        } if name == "echo" => Some(description.clone()),
        _ => None,
    });
    assert_ne!(
        echo_desc.as_deref(),
        Some("should-not-override-echo"),
        "关闭 smart-prompt 后外置 tool.echo 不应覆写内置工具描述"
    );

    // 控制面 `Op::PromptCommand` 必须明确返回 `plugin_disabled` 并结束 per-submission 流。
    let mut op_handle = thread
        .submit(Submission::with_id(
            "disabled-prompt-op",
            Op::PromptCommand {
                action: PromptAction::List,
            },
        ))
        .await;
    let mut saw_error = false;
    while let Some(ev) = op_handle.next().await {
        if let EventMsg::Error(e) = ev.msg {
            assert_eq!(e.code, "plugin_disabled");
            assert!(
                e.message.contains("smart-prompt"),
                "错误应点名 smart-prompt: {}",
                e.message
            );
            saw_error = true;
        }
    }
    assert!(saw_error, "关闭 smart-prompt 时应收到 plugin_disabled 错误");
}

#[tokio::test]
async fn smart_prompt_publishes_active_policy_snapshot_for_subagents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let prompts_dir = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    std::fs::write(
        prompts_dir.join("custom-role.md"),
        "## system.main\ncustom-role-main\n",
    )
    .unwrap();

    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(StubClient::single(ok_batch("m1")));
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: stub,
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let m4 = builtin_m4_with_prompt_dir(tmp.path(), &prompts_dir, &registry);
    let cfg = AgentConfig::new("stub/m1", tmp.path()).with_m4(m4);
    let app_cfg = ZhuyeConfig::default();
    let (thread, _rt) = build_thread_with_smart_prompt(
        cfg,
        registry,
        &app_cfg,
        Some(PromptSelection::Manual {
            profile: "custom-role".into(),
        }),
    )
    .await;

    let provider = thread
        .plugin_snapshot_provider("smart-prompt")
        .expect("启用 smart-prompt 时应注册策略快照");
    let snap_any = provider.snapshot_any().expect("策略快照不应为空");
    let policy = snap_any
        .downcast_ref::<ActivePromptPolicySnapshot>()
        .expect("快照类型应为 ActivePromptPolicySnapshot");
    assert_eq!(
        policy.selection,
        PromptSelection::Manual {
            profile: "custom-role".into(),
        }
    );
    let resolved = policy
        .library
        .resolve_selection("stub/m1", &policy.selection);
    assert_eq!(resolved.set.get("system.main"), Some("custom-role-main"));
}
