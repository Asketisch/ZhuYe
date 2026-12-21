//! `plan-mode` 插件端到端集成测试（从 `core` 抽离后的插件路径验证）。
//!
//! 覆盖：
//! - `PlanModePlugin` 挂载后的工具注册（`EnterPlanMode`/`ExitPlanMode`/`PlanWrite`）；
//! - 审批信号回写进模型历史（批准 `ManualApprove` / 修订 `Revise`）；
//! - `max_iterations` 强制收尾轮保留 Plan 控制面工具；
//! - `SetPermissionMode` 与 `Op::Shutdown` 作废在途 Plan waiter 且不悬挂；
//! - M4 提示词注入（`## Active Mode` / `## Previous Turn` 一次性消费）与 `write`/`edit` 隐藏；
//! - 禁用 `plan-mode` 插件后下发 Plan 控制 `Op` 返回 `Error(code = "plugin_disabled")`。

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, stream};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use zhuye_agent_def::AgentDefinition;
use zhuye_compact::{Compactor, CompactorConfig, Summarizer, SummarizerError};
use zhuye_config::ZhuyeConfig;
use zhuye_core::config::M4Deps;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatMessage, ChatRequest, CredentialPool, LlmError, ModelClient,
    ModelRegistry, PoolEntry,
};
use zhuye_mcp::McpConnectionManager;
use zhuye_memory::{FileMemoryStore, MemoryScope, MemoryStore};
use zhuye_plugin::runtime::{PluginBootstrapOptions, SharedPluginRuntime, bootstrap_plugins_v2};
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::{
    AbortReason, EventMsg, Op, PermissionMode, PlanApprovalChoice, Submission, ThreadId,
    UserInputItem,
};
use zhuye_session::bundled_plugins::PlanModePlugin;
use zhuye_session::thread_runtime_plugin_extras;
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, builtins::EchoTool};

struct RecordingStub {
    batches: Mutex<Vec<Vec<ChatEvent>>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl RecordingStub {
    fn new(batches: Vec<Vec<ChatEvent>>) -> Self {
        Self {
            batches: Mutex::new(batches),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().clone()
    }
}

#[async_trait]
impl ModelClient for RecordingStub {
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
        self.requests.lock().push(request);
        let mut b = self.batches.lock();
        let events = if b.is_empty() {
            vec![
                ChatEvent::MessageStart {
                    id: "done".into(),
                    model: "stub-1".into(),
                },
                ChatEvent::MessageStop,
            ]
        } else {
            b.remove(0)
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

struct NoopSummarizer;
#[async_trait]
impl Summarizer for NoopSummarizer {
    async fn summarize_full(&self, _msgs: &[ChatMessage]) -> Result<String, SummarizerError> {
        Err(SummarizerError::Cancelled)
    }

    async fn summarize_recent(
        &self,
        _msgs: &[ChatMessage],
        _prev: Option<&str>,
    ) -> Result<String, SummarizerError> {
        Err(SummarizerError::Cancelled)
    }
}

struct NamedStubTool {
    name: String,
}

#[async_trait]
impl Tool for NamedStubTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "named stub"
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _ctx: ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text("ok")],
            is_error: false,
            metadata: Value::Null,
            elapsed_ms: 0,
        })
    }
}

fn make_m4_deps(agent_name: &str, system_prompt: &str) -> M4Deps {
    let compactor = Arc::new(Compactor::new(
        CompactorConfig {
            summarize_after: false,
            trigger_tokens: zhuye_compact::DEFAULT_TRIGGER_TOKENS,
            ..Default::default()
        },
        Arc::new(NoopSummarizer),
    ));
    let tmp = std::env::temp_dir().join(format!("zhuye-plan-e2e-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&tmp);
    let memory: Arc<dyn MemoryStore> = Arc::new(FileMemoryStore::new(&tmp, &tmp));
    let skills = Arc::new(SkillsCatalog::new());
    let prompt_builder = Arc::new(Mutex::new(PromptBuilder::new()));
    let note_store: Arc<dyn zhuye_notes::NoteStore> =
        Arc::new(zhuye_notes::InMemoryNoteStore::new());
    let file_recovery = Arc::new(zhuye_recovery::ActiveFileRecovery::new(Arc::from(tmp)));
    let subagent_registry = zhuye_recovery::SubagentRegistry::shared();
    let def = AgentDefinition {
        name: agent_name.to_string(),
        description: "test".into(),
        system_prompt: system_prompt.into(),
        source: zhuye_agent_def::SystemPromptSource::Custom,
        memory: vec![MemoryScope::Project],
        ..Default::default()
    };
    M4Deps {
        compactor,
        memory,
        skills,
        prompt_builder,
        active_agent_def: Arc::new(def),
        recorder: None,
        note_store,
        file_recovery,
        subagent_registry,
        prompt_dirs: Vec::new(),
        skill_dirs: Vec::new(),
        bundled_skills: false,
        persona_enabled: false,
        persona_paths: Vec::new(),
        preferences_path: None,
    }
}

async fn mount_plan_plugin(
    thread: &Arc<AgentThread>,
    tools: Arc<ToolRegistry>,
    skills: Arc<SkillsCatalog>,
    registry: Arc<ModelRegistry>,
    disable_plan: bool,
) -> SharedPluginRuntime {
    let mut app_cfg = ZhuyeConfig::default();
    if disable_plan {
        app_cfg.plugins.disabled_plugins.push("plan-mode".into());
    }
    let (mcp_tx, _mcp_rx) = tokio::sync::mpsc::channel(16);
    let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "stub/m1",
        Arc::clone(&registry),
        None,
        Arc::clone(&tools),
        thread.cancel_token().clone(),
        None,
    ));
    let extras = thread_runtime_plugin_extras(thread, &app_cfg);
    bootstrap_plugins_v2(
        tools,
        thread.hook_engine(),
        mcp,
        skills,
        factory,
        PluginBootstrapOptions {
            workspace: thread.config().current_workspace(),
            session_id: ThreadId::new(),
            model_registry: registry,
            enabled_plugins: Vec::new(),
            disabled_plugins: app_cfg.plugins.disabled_plugins,
            plugin_configs: HashMap::new(),
            event_tx: Some(thread.session_event_sender()),
            runtime_plugins: vec![Arc::new(PlanModePlugin::new())],
            prompt_sections_sink: Some(thread.plugin_prompt_sections_handle()),
            traffic_transforms_sink: Some(thread.plugin_traffic_transforms_handle()),
            extra: extras,
        },
    )
    .await
}

fn user_sub(id: &str, text: &str) -> Submission {
    Submission {
        id: id.into(),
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

fn op_sub(id: &str, op: Op) -> Submission {
    Submission {
        id: id.into(),
        op,
        workspace: None,
        client_user_message_id: None,
        trace: None,
        source_command: None,
    }
}

fn tool_result_text(req: &ChatRequest) -> String {
    let mut out = String::new();
    for m in &req.messages {
        if let ChatMessage::Tool(tr) = m {
            for b in &tr.content {
                if let zhuye_llm::ContentBlock::Text { text } = b {
                    out.push_str(text);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn tool_names(req: &ChatRequest) -> Vec<&str> {
    req.tools
        .iter()
        .map(|t| match t {
            zhuye_llm::ToolSpec::Function { name, .. } => name.as_str(),
        })
        .collect()
}

fn exit_plan_mode_batch(msg_id: &str, tool_call_id: &str) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: msg_id.into(),
            model: "stub-1".into(),
        },
        ChatEvent::ContentDelta("## Plan\n- step 1".into()),
        ChatEvent::ToolUseStart {
            id: tool_call_id.into(),
            name: "ExitPlanMode".into(),
            input_json: String::new(),
        },
        ChatEvent::ToolUseDelta("{}".into()),
        ChatEvent::MessageStop,
    ]
}

fn read_tool_batch(msg_id: &str, tool_call_id: &str) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: msg_id.into(),
            model: "stub-1".into(),
        },
        ChatEvent::ToolUseStart {
            id: tool_call_id.into(),
            name: "read".into(),
            input_json: String::new(),
        },
        ChatEvent::ToolUseDelta("{}".into()),
        ChatEvent::MessageStop,
    ]
}

fn register_stub(stub: Arc<RecordingStub>) -> Arc<ModelRegistry> {
    let registry = Arc::new(ModelRegistry::new());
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
    registry
}

#[tokio::test]
async fn plan_approval_approved_rewrites_model_tool_output() {
    let stub = Arc::new(RecordingStub::new(vec![
        exit_plan_mode_batch("m1", "tc1"),
        vec![
            ChatEvent::MessageStart {
                id: "m2".into(),
                model: "stub-1".into(),
            },
            ChatEvent::ContentDelta("executing".into()),
            ChatEvent::MessageStop,
        ],
    ]));
    let registry = register_stub(stub.clone());
    let ws = tempfile::tempdir().unwrap();
    let cfg = AgentConfig::new("stub/m1", ws.path()).with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(
        &thread,
        tools,
        Arc::new(SkillsCatalog::new()),
        registry,
        false,
    )
    .await;

    let mut handle = thread.submit(user_sub("sub-plan", "make a plan")).await;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("event arrives within 5s")
    {
        match ev.msg {
            EventMsg::PlanReady(ready) => {
                let t = thread.clone();
                let pid = ready.plan_id.to_string();
                tokio::spawn(async move {
                    t.submit(op_sub(
                        "sub-approve",
                        Op::PlanApproval {
                            id: pid,
                            choice: PlanApprovalChoice::ManualApprove,
                        },
                    ))
                    .await;
                });
            }
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let reqs = stub.requests();
    assert!(reqs.len() >= 2, "审批后应续跑;got {}", reqs.len());
    let text = tool_result_text(&reqs[1]);
    assert!(text.contains("Plan approved"), "got: {text}");
    assert!(text.contains("Execute the plan now"), "got: {text}");
}

#[tokio::test]
async fn plan_approval_revise_rewrites_then_approval_continues() {
    let stub = Arc::new(RecordingStub::new(vec![
        exit_plan_mode_batch("m1", "tc1"),
        exit_plan_mode_batch("m2", "tc2"),
        vec![
            ChatEvent::MessageStart {
                id: "m3".into(),
                model: "stub-1".into(),
            },
            ChatEvent::ContentDelta("done".into()),
            ChatEvent::MessageStop,
        ],
    ]));
    let registry = register_stub(stub.clone());
    let ws = tempfile::tempdir().unwrap();
    let cfg = AgentConfig::new("stub/m1", ws.path()).with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(
        &thread,
        tools,
        Arc::new(SkillsCatalog::new()),
        registry,
        false,
    )
    .await;

    let mut handle = thread.submit(user_sub("sub-plan", "make a plan")).await;
    let mut plan_ready_count = 0u32;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("event arrives within 5s")
    {
        match ev.msg {
            EventMsg::PlanReady(ready) => {
                plan_ready_count += 1;
                let choice = if plan_ready_count == 1 {
                    PlanApprovalChoice::Revise
                } else {
                    PlanApprovalChoice::ManualApprove
                };
                let t = thread.clone();
                let pid = ready.plan_id.to_string();
                tokio::spawn(async move {
                    t.submit(op_sub("sub-approve", Op::PlanApproval { id: pid, choice }))
                        .await;
                });
            }
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let reqs = stub.requests();
    assert!(reqs.len() >= 3, "got {}", reqs.len());
    assert!(tool_result_text(&reqs[1]).contains("The user requested changes"));
    let final_text = tool_result_text(&reqs[2]);
    assert!(final_text.contains("Plan approved"));
    assert!(final_text.contains("The user requested changes"));
}

#[tokio::test]
async fn force_final_answer_keeps_exit_plan_mode_in_plan_mode() {
    let stub = Arc::new(RecordingStub::new(vec![
        read_tool_batch("m1", "tc1"),
        read_tool_batch("m2", "tc2"),
        read_tool_batch("m3", "tc3"),
    ]));
    let registry = register_stub(stub.clone());
    let ws = tempfile::tempdir().unwrap();
    let cfg = AgentConfig::new("stub/m1", ws.path())
        .with_initial_permission_mode(PermissionMode::Plan)
        .with_max_iterations(3);
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(NamedStubTool {
        name: "read".into(),
    }));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(
        &thread,
        tools,
        Arc::new(SkillsCatalog::new()),
        registry,
        false,
    )
    .await;

    let mut handle = thread
        .submit(user_sub("sub-ff", "research then plan"))
        .await;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("event arrives within 5s")
    {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let reqs = stub.requests();
    assert!(reqs.len() >= 4, "got {}", reqs.len());
    let final_tools = tool_names(&reqs[3]);
    assert!(
        final_tools.contains(&"ExitPlanMode"),
        "Plan 收口轮必须保留 ExitPlanMode, got {final_tools:?}"
    );
    assert!(
        final_tools.contains(&"read"),
        "Plan 收口轮保留注册表工具, got {final_tools:?}"
    );
}

#[tokio::test]
async fn set_permission_mode_cancels_pending_plan_approval() {
    let stub = Arc::new(RecordingStub::new(vec![exit_plan_mode_batch("m1", "tc1")]));
    let registry = register_stub(stub.clone());
    let ws = tempfile::tempdir().unwrap();
    let cfg = AgentConfig::new("stub/m1", ws.path())
        .with_initial_permission_mode(PermissionMode::Plan)
        .with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(
        &thread,
        tools,
        Arc::new(SkillsCatalog::new()),
        registry,
        false,
    )
    .await;

    let mut session_rx = thread.subscribe_session();
    let mut handle = thread.submit(user_sub("sub-sw", "plan something")).await;
    let mut completed = false;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("turn 不得悬挂在审批等待上")
    {
        match ev.msg {
            EventMsg::PlanReady(_) => {
                let t = thread.clone();
                tokio::spawn(async move {
                    t.submit(op_sub(
                        "sub-setmode",
                        Op::SetPermissionMode {
                            mode: PermissionMode::Auto,
                        },
                    ))
                    .await;
                });
            }
            EventMsg::TurnComplete(_) => {
                completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(completed);
    let mut mode_changes: Vec<(PermissionMode, PermissionMode)> = Vec::new();
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while mode_changes.len() < 2 && std::time::Instant::now() < drain_deadline {
        let Ok(Some(ev)) = timeout(Duration::from_millis(200), session_rx.recv()).await else {
            continue;
        };
        if let EventMsg::PermissionModeChanged(m) = ev.msg {
            mode_changes.push((m.from, m.to));
        }
    }
    assert_eq!(
        mode_changes,
        vec![
            (PermissionMode::Auto, PermissionMode::Plan),
            (PermissionMode::Plan, PermissionMode::Auto),
        ]
    );
}

#[tokio::test]
async fn shutdown_clears_pending_plan_approval() {
    let stub = Arc::new(RecordingStub::new(vec![exit_plan_mode_batch("m1", "tc1")]));
    let registry = register_stub(stub.clone());
    let ws = tempfile::tempdir().unwrap();
    let cfg = AgentConfig::new("stub/m1", ws.path())
        .with_initial_permission_mode(PermissionMode::Plan)
        .with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(
        &thread,
        tools,
        Arc::new(SkillsCatalog::new()),
        registry,
        false,
    )
    .await;

    let mut session_rx = thread.subscribe_session();
    let mut handle = thread.submit(user_sub("sub-sd", "plan something")).await;
    let mut turn_ended = false;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("shutdown 不得悬挂")
    {
        match ev.msg {
            EventMsg::PlanReady(_) => {
                let t = thread.clone();
                tokio::spawn(async move {
                    t.submit(op_sub("sub-shutdown", Op::Shutdown)).await;
                });
            }
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) => {
                turn_ended = true;
                break;
            }
            _ => {}
        }
    }
    assert!(turn_ended);
    let mut saw_shutdown = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let Ok(Some(ev)) = timeout(Duration::from_millis(200), session_rx.recv()).await else {
            if session_rx.is_closed() {
                break;
            }
            continue;
        };
        if matches!(ev.msg, EventMsg::ShutdownComplete) {
            saw_shutdown = true;
            break;
        }
    }
    assert!(saw_shutdown);
}

#[tokio::test]
async fn m4_plan_plugin_injects_active_mode_and_previous_turn_and_filters_tools() {
    let stub = Arc::new(RecordingStub::new(vec![
        vec![
            ChatEvent::MessageStart {
                id: "m1".into(),
                model: "stub-1".into(),
            },
            ChatEvent::ContentDelta("ok".into()),
            ChatEvent::MessageStop,
        ],
        vec![
            ChatEvent::MessageStart {
                id: "m2".into(),
                model: "stub-1".into(),
            },
            ChatEvent::ContentDelta("ok2".into()),
            ChatEvent::MessageStop,
        ],
    ]));
    let registry = register_stub(stub.clone());
    let m4 = make_m4_deps("tester", "You are a tester.");
    let skills = Arc::clone(&m4.skills);
    let cfg = AgentConfig::new("stub/m1", Path::new("."))
        .with_m4(m4)
        .with_initial_permission_mode(PermissionMode::Plan);
    cfg.set_last_abort_reason(AbortReason::UserInterrupt);

    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(EchoTool));
    tools.register(Arc::new(NamedStubTool {
        name: "write".into(),
    }));
    tools.register(Arc::new(NamedStubTool {
        name: "edit".into(),
    }));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(&thread, tools, skills, registry, false).await;

    let mut h1 = thread.submit(user_sub("s1", "hi")).await;
    while let Some(ev) = h1.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let reqs = stub.requests();
    let req = &reqs[0];
    assert!(req.system.0.iter().any(|b| {
        b.text.contains("## Active Mode")
            && b.text.contains("currently in Plan mode")
            && b.text.contains("ExitPlanMode")
    }));
    assert!(req.system.0.iter().any(|b| {
        b.text.contains("## Previous Turn")
            && b.text.contains("interrupted by the user")
            && b.text.contains("ExitPlanMode")
    }));
    assert_eq!(thread.config().take_last_abort_reason(), None);

    let names = tool_names(req);
    assert!(!names.contains(&"write"), "got {names:?}");
    assert!(!names.contains(&"edit"), "got {names:?}");
    assert!(names.contains(&"PlanWrite"), "got {names:?}");
    assert!(names.contains(&"ExitPlanMode"), "got {names:?}");
    assert!(names.contains(&"EnterPlanMode"), "got {names:?}");

    // 第二轮不再含 ## Previous Turn。
    let mut h2 = thread.submit(user_sub("s2", "hi2")).await;
    while let Some(ev) = h2.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    let reqs = stub.requests();
    assert!(
        !reqs[1]
            .system
            .0
            .iter()
            .any(|b| b.text.contains("## Previous Turn"))
    );
}

#[tokio::test]
async fn m4_plan_plugin_disabled_rejects_plan_ops_with_plugin_disabled() {
    let stub = Arc::new(RecordingStub::new(vec![]));
    let registry = register_stub(stub);
    let m4 = make_m4_deps("tester", "You are a tester.");
    let skills = Arc::clone(&m4.skills);
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_m4(m4);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(&thread, Arc::clone(&tools), skills, registry, true).await;

    assert!(tools.get("EnterPlanMode").is_none());
    assert!(tools.get("ExitPlanMode").is_none());
    assert!(tools.get("PlanWrite").is_none());

    for op in [
        Op::EnterPlanMode {
            task: "plan".into(),
        },
        Op::ExitPlanMode,
        Op::PlanApproval {
            id: "p1".into(),
            choice: PlanApprovalChoice::AutoMode,
        },
    ] {
        let mut h = thread.submit(op_sub("disabled-plan", op)).await;
        let ev = timeout(Duration::from_secs(2), h.next())
            .await
            .expect("error arrives")
            .expect("channel open");
        assert!(
            matches!(&ev.msg, EventMsg::Error(e) if e.code == "plugin_disabled"),
            "禁用 plan-mode 插件时应返回 plugin_disabled; got {:?}",
            ev.msg
        );
    }
}

/// 测试替身：故意让 `load_pending_interactions` 持续返回已写入的条目，
/// 模拟 CI run 50721557838 中 SQLite 异步落盘/清理滞后的竞态窗口。
#[derive(Debug, Default)]
struct StalePendingRecorder {
    pending: Mutex<Vec<zhuye_protocol::PendingInteraction>>,
    resolved: Mutex<Vec<String>>,
}

#[async_trait]
impl zhuye_protocol::RolloutRecorder for StalePendingRecorder {
    async fn record(
        &self,
        _r: zhuye_protocol::RolloutRecord,
    ) -> Result<(), zhuye_protocol::RolloutError> {
        Ok(())
    }

    async fn replay(
        &self,
        _session_id: ThreadId,
    ) -> Result<Vec<zhuye_protocol::RolloutRecord>, zhuye_protocol::RolloutError> {
        Ok(Vec::new())
    }

    async fn list_sessions(
        &self,
    ) -> Result<Vec<zhuye_protocol::SessionInfo>, zhuye_protocol::RolloutError> {
        Ok(Vec::new())
    }

    async fn truncate_after(
        &self,
        _to_turn_id: Option<&zhuye_protocol::TurnId>,
    ) -> Result<usize, zhuye_protocol::RolloutError> {
        Ok(0)
    }

    async fn save_pending_interaction(
        &self,
        interaction: &zhuye_protocol::PendingInteraction,
        _turn_id: Option<zhuye_protocol::TurnId>,
    ) -> Result<(), zhuye_protocol::RolloutError> {
        self.pending.lock().push(interaction.clone());
        Ok(())
    }

    async fn mark_interaction_resolved(
        &self,
        request_id: &str,
        _outcome: zhuye_protocol::InteractionOutcome,
    ) -> Result<(), zhuye_protocol::RolloutError> {
        self.resolved.lock().push(request_id.to_string());
        Ok(())
    }

    async fn load_pending_interactions(
        &self,
        _session_id: ThreadId,
    ) -> Result<Vec<zhuye_protocol::PendingInteraction>, zhuye_protocol::RolloutError> {
        Ok(self.pending.lock().clone())
    }
}

#[tokio::test]
async fn duplicate_plan_approval_with_stale_pending_keeps_auto_mode() {
    let stub = Arc::new(RecordingStub::new(vec![
        exit_plan_mode_batch("m1", "tc1"),
        vec![
            ChatEvent::MessageStart {
                id: "m2".into(),
                model: "stub-1".into(),
            },
            ChatEvent::ContentDelta("done".into()),
            ChatEvent::MessageStop,
        ],
    ]));
    let registry = register_stub(stub);
    let rec = Arc::new(StalePendingRecorder::default());
    let mut m4 = make_m4_deps("tester", "You are a tester.");
    m4.recorder = Some(Arc::clone(&rec) as Arc<dyn zhuye_protocol::RolloutRecorder>);
    let skills = Arc::clone(&m4.skills);
    let cfg = AgentConfig::new("stub/m1", Path::new("."))
        .with_m4(m4)
        .with_initial_permission_mode(PermissionMode::Plan)
        .with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(&thread, tools, skills, registry, false).await;

    let mut handle = thread.submit(user_sub("sub-dup", "plan something")).await;
    let mut plan_id = None;
    while let Some(ev) = timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("turn 不得悬挂")
    {
        match ev.msg {
            EventMsg::PlanReady(ready) => {
                let id = ready.plan_id.to_string();
                plan_id = Some(id.clone());
                let t = Arc::clone(&thread);
                tokio::spawn(async move {
                    let mut h1 = t
                        .submit(op_sub(
                            "sub-approve-1",
                            Op::PlanApproval {
                                id: id.clone(),
                                choice: PlanApprovalChoice::AutoMode,
                            },
                        ))
                        .await;
                    let _ = timeout(Duration::from_secs(2), h1.next()).await;
                });
            }
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    let id = plan_id.expect("必须收到 PlanReady");
    assert_eq!(thread.config().permission_mode(), PermissionMode::Auto);
    // 确保 recorder 已收到 save_pending_interaction 且仍会返回旧 pending 条目。
    assert!(
        !rec.pending.lock().is_empty(),
        "前置条件：recorder 必须仍持有该 plan 的 stale pending 条目"
    );

    // 发送重复的 plan_approval（模拟 A8b 补发）：不得切回 Plan 模式。
    let mut h2 = thread
        .submit(op_sub(
            "sub-approve-2",
            Op::PlanApproval {
                id,
                choice: PlanApprovalChoice::AutoMode,
            },
        ))
        .await;
    let _ = timeout(Duration::from_secs(2), h2.next()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        thread.config().permission_mode(),
        PermissionMode::Auto,
        "重复 plan_approval 在 stale pending 下不得把 Auto 切回 Plan"
    );
}

#[tokio::test]
async fn resurrected_exit_plan_with_markdown_payload_switches_to_auto() {
    let stub = Arc::new(RecordingStub::new(vec![]));
    let registry = register_stub(stub);
    let plan_id = zhuye_protocol::PlanId::new();
    let rec = Arc::new(StalePendingRecorder::default());
    rec.pending.lock().push(zhuye_protocol::PendingInteraction {
        request_id: plan_id.to_string(),
        kind: zhuye_protocol::InteractionKind::Plan {
            plan_id: plan_id.to_string(),
        },
        summary: "resurrected exit".into(),
        created_at_ms: 1,
        expires_at_ms: None,
        payload: serde_json::json!({ "markdown": "# resumed plan" }),
    });
    let mut m4 = make_m4_deps("tester", "You are a tester.");
    m4.recorder = Some(Arc::clone(&rec) as Arc<dyn zhuye_protocol::RolloutRecorder>);
    let skills = Arc::clone(&m4.skills);
    let cfg = AgentConfig::new("stub/m1", Path::new("."))
        .with_m4(m4)
        .with_initial_permission_mode(PermissionMode::Plan)
        .with_approvals(true);
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_plan_plugin(&thread, tools, skills, registry, false).await;

    let mut h = thread
        .submit(op_sub(
            "sub-resurrect",
            Op::PlanApproval {
                id: plan_id.to_string(),
                choice: PlanApprovalChoice::AutoMode,
            },
        ))
        .await;
    let _ = timeout(Duration::from_secs(2), h.next()).await;
    assert_eq!(
        thread.config().permission_mode(),
        PermissionMode::Auto,
        "跨 --resume 复活的 Exit plan（payload.markdown）批准后必须从 Plan 切到 Auto"
    );
    assert_eq!(
        rec.resolved.lock().len(),
        1,
        "复活结算不得重复调用 mark_interaction_resolved"
    );
}
