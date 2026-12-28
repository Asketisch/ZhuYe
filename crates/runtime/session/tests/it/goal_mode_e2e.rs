//! `goal-mode` 插件端到端集成测试（从 `core` 抽离后的插件路径验证）。
//!
//! 覆盖：
//! - 缺可用 LLM 客户端时 `EnterGoalMode` 如实发射 `GOAL_NO_CLIENT` 错误；
//! - 直连 `/goal` 按组剥离模型名并自动续跑直至 `met`（含 `<system-reminder>[goal continuation]` 包裹且不叠放唤醒文案）；
//! - 校验错误 `GOAL_VERIFY_FAILED` 停止续跑、无界缓存 token 不误判预算、`token_budget` 有效 token 计量与 `GOAL_BUDGET_EXCEEDED`；
//! - 连续 3 轮无工具 `unmet` 触发 `GOAL_NO_PROGRESS` 熔断；
//! - 单 turn 触及 `max_iterations` 注入 Goal 检查点引导并遵守 `max_turns` 上限发射 `GOAL_TURN_CAP`；
//! - `goal-cont-*` 续跑继承首轮设置与实时固定权限策略；
//! - `Op::Interrupt` 清空直连 Goal，以及回合中途激活 `EnterGoalMode` 不误校验在飞回合；
//! - 禁用 `goal-mode` 插件时 `goal` 工具不可见且控制 `Op` 返回 `Error(code = "plugin_disabled")`。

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
use zhuye_config::ZhuyeConfig;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatRequest, CredentialPool, LlmError, ModelClient, ModelRegistry,
    PoolEntry,
};
use zhuye_mcp::McpConnectionManager;
use zhuye_plugin::runtime::{PluginBootstrapOptions, SharedPluginRuntime, bootstrap_plugins_v2};
use zhuye_protocol::{
    ApprovalPolicy, ContentBlock, Event, EventMsg, Op, PermissionMode, Submission, ThreadId,
    ThreadSettingsOverrides, UserInputItem,
};
use zhuye_session::bundled_plugins::GoalModePlugin;
use zhuye_session::thread_runtime_plugin_extras;
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, builtins::EchoTool};

struct ScriptedGoalClient {
    replies: Mutex<Vec<Result<Vec<ChatEvent>, LlmError>>>,
    recorded: Mutex<Vec<ChatRequest>>,
    provider_name: &'static str,
    with_tool_use: bool,
}

impl ScriptedGoalClient {
    fn from_events(batches: Vec<Vec<ChatEvent>>) -> Self {
        Self {
            replies: Mutex::new(batches.into_iter().map(Ok).collect()),
            recorded: Mutex::new(Vec::new()),
            provider_name: "anthropic",
            with_tool_use: false,
        }
    }

    fn from_results(batches: Vec<Result<Vec<ChatEvent>, LlmError>>) -> Self {
        Self {
            replies: Mutex::new(batches),
            recorded: Mutex::new(Vec::new()),
            provider_name: "anthropic",
            with_tool_use: false,
        }
    }

    fn with_tools(mut self) -> Self {
        self.provider_name = "scripted";
        self.with_tool_use = true;
        self
    }
}

#[async_trait]
impl ModelClient for ScriptedGoalClient {
    fn name(&self) -> &str {
        self.provider_name
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: self.with_tool_use,
            ..Default::default()
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        self.recorded.lock().push(request);
        let next = {
            let mut q = self.replies.lock();
            if q.is_empty() {
                Ok(vec![
                    ChatEvent::MessageStart {
                        id: "done".into(),
                        model: "scripted".into(),
                    },
                    ChatEvent::MessageStop,
                ])
            } else {
                q.remove(0)
            }
        };
        match next {
            Ok(evs) => Ok(Box::pin(stream::iter(evs.into_iter().map(Ok)))),
            Err(e) => Err(e),
        }
    }
}

struct ApprovalProbeTool;

#[async_trait]
impl Tool for ApprovalProbeTool {
    fn name(&self) -> &str {
        "approval_probe"
    }

    fn description(&self) -> &str {
        "probe permission for goal continuation tests"
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Prompt
    }

    async fn execute(&self, _ctx: ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput {
            content: vec![ContentBlock::text("approved-run")],
            is_error: false,
            metadata: Value::Null,
            elapsed_ms: 0,
        })
    }
}

fn tool_call_script(id: &str, name: &str, args: Value) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: id.into(),
            model: "scripted".into(),
        },
        ChatEvent::ToolUseStart {
            id: format!("tc-{id}"),
            name: name.into(),
            input_json: args.to_string(),
        },
        ChatEvent::MessageStop,
    ]
}

fn usage_reply(text: &str, input: u32, output: u32, cached: u32) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: "m".into(),
            model: "stub-goal".into(),
        },
        ChatEvent::ContentDelta(text.into()),
        ChatEvent::Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cache_write_tokens: 0,
        },
        ChatEvent::MessageStop,
    ]
}

fn make_sub(text: &str) -> Submission {
    Submission::user_input(text)
}

fn sub_with_settings(id: &str, text: &str, settings: ThreadSettingsOverrides) -> Submission {
    Submission {
        id: id.into(),
        op: Op::UserInput {
            items: vec![UserInputItem::Text { text: text.into() }],
            thread_settings: settings,
        },
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: None,
    }
}

async fn mount_goal_plugin(
    thread: &Arc<AgentThread>,
    tools: Arc<ToolRegistry>,
    registry: Arc<ModelRegistry>,
    max_turns: Option<u32>,
    disable_goal: bool,
) -> SharedPluginRuntime {
    let mut app_cfg = ZhuyeConfig::default();
    if disable_goal {
        app_cfg.plugins.disabled_plugins.push("goal-mode".into());
    }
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
            runtime_plugins: vec![Arc::new(
                GoalModePlugin::new().with_default_max_turns(max_turns),
            )],
            prompt_sections_sink: Some(thread.plugin_prompt_sections_handle()),
            traffic_transforms_sink: Some(thread.plugin_traffic_transforms_handle()),
            extra: extras,
        },
    )
    .await
}

async fn enter_standalone_goal(thread: &AgentThread, goal: &str, token_budget: Option<u64>) {
    let sub = Submission::with_id(
        "enter-goal",
        Op::EnterGoalMode {
            goal: goal.into(),
            verify_command: None,
            token_budget,
        },
    );
    let mut handle = thread.submit(sub).await;
    while handle.next().await.is_some() {}
}

async fn drain_until_terminal(handle: &mut zhuye_core::TurnHandle) -> Vec<Event> {
    let mut out = Vec::new();
    while let Some(ev) = handle.next().await {
        let terminal = matches!(ev.msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_));
        out.push(ev);
        if terminal {
            break;
        }
    }
    out
}

#[tokio::test]
async fn goal_mode_without_client_reports_error() {
    let registry = Arc::new(ModelRegistry::new());
    let tools = Arc::new(ToolRegistry::default());
    let cfg = AgentConfig::new("missing/model", Path::new("."));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&registry),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, registry, None, false).await;
    let mut session_rx = thread.subscribe_session();

    let mut handle = thread
        .submit(Submission::with_id(
            "goal-sub",
            Op::EnterGoalMode {
                goal: "probe goal".into(),
                verify_command: None,
                token_budget: None,
            },
        ))
        .await;

    let mut saw_error = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => {
                if let EventMsg::Error(e) = &ev.msg {
                    assert_eq!(e.code, "GOAL_NO_CLIENT", "错误码不对:{e:?}");
                    assert!(
                        e.message.contains("目标模式"),
                        "错误文案应说明目标模式没开成:{e:?}"
                    );
                    saw_error = true;
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    while let Some(ev) = handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    assert!(saw_error, "无可用客户端时应发出 GOAL_NO_CLIENT 错误");
}

#[tokio::test]
async fn standalone_goal_mode_passes_nonempty_model_and_auto_continues_until_met() {
    let client = Arc::new(ScriptedGoalClient::from_events(vec![
        vec![
            ChatEvent::ContentDelta("我已完成调研规划，尚未改动代码".into()),
            ChatEvent::MessageStop,
        ],
        vec![
            ChatEvent::ContentDelta(r#"{"verdict":"unmet","remaining":["实施修改并验证"]}"#.into()),
            ChatEvent::MessageStop,
        ],
        vec![
            ChatEvent::ContentDelta("已完成全部修改并通过测试".into()),
            ChatEvent::MessageStop,
        ],
        vec![
            ChatEvent::ContentDelta(r#"{"verdict":"met","evidence":["测试全绿"]}"#.into()),
            ChatEvent::MessageStop,
        ],
    ]));

    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, Arc::clone(&tools), reg, None, false).await;
    assert!(
        tools.get("goal").is_some(),
        "goal-mode 挂载后应注册 Builtin `goal` 工具"
    );
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "更新并完成全部接线", None).await;
    let mut user_handle = thread.submit(make_sub("更新并完成全部接线")).await;

    let mut turn1_complete = false;
    while let Some(ev) = user_handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            turn1_complete = true;
            break;
        }
    }
    assert!(turn1_complete, "Turn 1 应发出 TurnComplete");

    let mut turn2_complete = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => {
                if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                    turn2_complete = true;
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }

    assert!(
        turn2_complete,
        "直连 /goal 第 1 轮 unmet 后必须自动续跑第 2 轮"
    );
    assert!(
        thread.goal_snapshot().is_none(),
        "达成 met 终态后应退出活跃 Goal"
    );

    let calls = client.recorded.lock();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[1].model, "minimax-code/MiniMax-M3.1-Flash");
    assert_eq!(calls[3].model, "minimax-code/MiniMax-M3.1-Flash");

    let sys1 = calls[0]
        .system
        .0
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        sys1.contains("Goal Mode Active"),
        "Goal 激活首轮应注入 Goal Mode Active 指令: {sys1}"
    );
    let msg2 = format!("{:?}", calls[2].messages);
    assert!(msg2.contains("实施修改并验证"));
    assert!(msg2.contains("<system-reminder>[goal continuation]"));
    assert!(!msg2.contains("继续推进并执行当前目标"));
}

#[tokio::test]
async fn standalone_goal_verify_error_emits_error_event_without_looping() {
    let client = Arc::new(ScriptedGoalClient::from_results(vec![
        Ok(vec![
            ChatEvent::ContentDelta("partial work".into()),
            ChatEvent::MessageStop,
        ]),
        Err(LlmError::Provider {
            status: 400,
            message: "invalid model".into(),
        }),
    ]));

    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;

    enter_standalone_goal(&thread, "do work", None).await;
    let mut turn_handle = thread.submit(make_sub("do work")).await;
    let mut saw_verify_err = false;
    let mut turn_completes = 0usize;
    while let Some(ev) = turn_handle.next().await {
        match &ev.msg {
            EventMsg::Error(err) if err.code == "GOAL_VERIFY_FAILED" => saw_verify_err = true,
            EventMsg::TurnComplete(_) => turn_completes += 1,
            _ => {}
        }
    }
    assert!(saw_verify_err, "Goal 校验报错应发 GOAL_VERIFY_FAILED");
    assert_eq!(turn_completes, 1);
    assert!(thread.goal_snapshot().is_none());
}

#[tokio::test]
async fn standalone_goal_unbounded_survives_million_cached_tokens_and_completes() {
    let client = Arc::new(ScriptedGoalClient::from_events(vec![
        usage_reply("已修复 5/12 处编译错误", 1_264_876, 14_310, 1_175_616),
        usage_reply(
            r#"{"verdict":"unmet","remaining":["完成剩余 7 处编译错误并全量验证"]}"#,
            200,
            30,
            0,
        ),
        usage_reply("已完成全部修复并通过检查", 400_000, 3_000, 380_000),
        usage_reply(
            r#"{"verdict":"met","evidence":["cargo check pass"]}"#,
            200,
            20,
            0,
        ),
    ]));
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "修复全部编译错误", None).await;
    let mut turn1_handle = thread.submit(make_sub("修复全部编译错误")).await;
    let mut turn1_errors = Vec::new();
    let mut turn1_done = false;
    while let Some(ev) = turn1_handle.next().await {
        match ev.msg {
            EventMsg::Error(e) => turn1_errors.push(e.code),
            EventMsg::TurnComplete(_) => {
                turn1_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(turn1_done);
    assert!(turn1_errors.is_empty(), "{turn1_errors:?}");

    let mut turn2_done = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => {
                assert!(!matches!(ev.msg, EventMsg::Error(_)), "{:?}", ev.msg);
                if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                    turn2_done = true;
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    assert!(turn2_done);
    assert!(thread.goal_snapshot().is_none());
    assert_eq!(client.recorded.lock().len(), 4);
}

#[tokio::test]
async fn standalone_goal_explicit_budget_counts_effective_tokens_and_emits_error() {
    let client = Arc::new(ScriptedGoalClient::from_events(vec![
        usage_reply("第一阶段修改完成", 1_264_876, 14_310, 1_175_616),
        usage_reply(
            r#"{"verdict":"unmet","remaining":["完成收尾验证"]}"#,
            100,
            20,
            0,
        ),
        usage_reply("第二阶段进行中", 60_000, 10_000, 10_000),
        usage_reply(
            r#"{"verdict":"unmet","remaining":["仍差最后检查"]}"#,
            100,
            20,
            0,
        ),
    ]));
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "按预算完成修改", Some(150_000)).await;
    let mut turn1_handle = thread.submit(make_sub("按预算完成修改")).await;
    let mut turn1_done = false;
    while let Some(ev) = turn1_handle.next().await {
        assert!(!matches!(&ev.msg, EventMsg::Error(e) if e.code == "GOAL_BUDGET_EXCEEDED"));
        if let EventMsg::TurnComplete(tc) = &ev.msg {
            assert!(
                tc.has_pending_continuation,
                "Goal 未达成排入续跑时首轮 TurnComplete 必须标记 has_pending_continuation=true"
            );
            turn1_done = true;
            break;
        }
    }
    assert!(turn1_done);

    let mut saw_budget_err = false;
    let mut turn2_complete_after_err = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => match &ev.msg {
                EventMsg::Error(err) if err.code == "GOAL_BUDGET_EXCEEDED" => {
                    assert!(err.message.contains("仍差最后检查"));
                    saw_budget_err = true;
                }
                EventMsg::TurnComplete(tc) if saw_budget_err => {
                    assert!(
                        !tc.has_pending_continuation,
                        "Goal 预算终止轮 TurnComplete 必须标记 has_pending_continuation=false"
                    );
                    turn2_complete_after_err = true;
                    break;
                }
                _ => {}
            },
            Ok(None) | Err(_) => break,
        }
    }
    assert!(saw_budget_err);
    assert!(turn2_complete_after_err);
    assert!(thread.goal_snapshot().is_none());
    assert_eq!(client.recorded.lock().len(), 4);
}

#[tokio::test]
async fn standalone_goal_no_progress_breaker_emits_error_after_three_toolless_unmet_turns() {
    let client = Arc::new(ScriptedGoalClient::from_events(vec![
        usage_reply("第 1 轮只分析不改代码", 100, 20, 0),
        usage_reply(r#"{"verdict":"unmet","remaining":["改代码"]}"#, 50, 10, 0),
        usage_reply("第 2 轮仍只分析", 100, 20, 0),
        usage_reply(r#"{"verdict":"unmet","remaining":["改代码"]}"#, 50, 10, 0),
        usage_reply("第 3 轮还是没调工具", 100, 20, 0),
        usage_reply(r#"{"verdict":"unmet","remaining":["改代码"]}"#, 50, 10, 0),
    ]));
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "实施修复", None).await;
    let mut turn1_handle = thread.submit(make_sub("实施修复")).await;
    while let Some(ev) = turn1_handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }

    let mut saw_no_progress = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => match &ev.msg {
                EventMsg::Error(err) if err.code == "GOAL_NO_PROGRESS" => {
                    saw_no_progress = true;
                }
                EventMsg::TurnComplete(_) if saw_no_progress => break,
                _ => {}
            },
            Ok(None) | Err(_) => break,
        }
    }
    assert!(saw_no_progress);
    assert!(thread.goal_snapshot().is_none());
    assert_eq!(client.recorded.lock().len(), 6);
}

#[tokio::test]
async fn standalone_goal_max_iterations_avoids_final_answer_and_respects_goal_max_turns() {
    let tool_round = |id: &str| {
        vec![
            ChatEvent::MessageStart {
                id: id.into(),
                model: "stub-goal".into(),
            },
            ChatEvent::ToolUseStart {
                id: format!("tc-{id}"),
                name: "echo".into(),
                input_json: r#"{"text":"work"}"#.into(),
            },
            ChatEvent::MessageStop,
        ]
    };
    let client = Arc::new(
        ScriptedGoalClient::from_events(vec![
            tool_round("m1"),
            tool_round("m2"),
            usage_reply("Turn 1 已完成前 2 步，剩余第 2 轮项", 500, 40, 0),
            usage_reply(
                r#"{"verdict":"unmet","remaining":["完成剩余步骤"]}"#,
                100,
                20,
                0,
            ),
            tool_round("m3"),
            usage_reply("Turn 2 又完成一步", 500, 40, 0),
            usage_reply(
                r#"{"verdict":"unmet","remaining":["还有第 3 步"]}"#,
                100,
                20,
                0,
            ),
        ])
        .with_tools(),
    );
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."))
        .with_max_iterations(2);
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(EchoTool));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, Some(2), false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "多轮持续推进", None).await;
    let mut turn1_handle = thread.submit(make_sub("多轮持续推进")).await;
    while let Some(ev) = turn1_handle.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }

    let mut cap_err = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(2), session_rx.recv()).await {
            Ok(Some(ev)) => match &ev.msg {
                EventMsg::Error(err) if err.code == "GOAL_TURN_CAP" => {
                    cap_err = Some(err.clone());
                }
                EventMsg::TurnComplete(_) if cap_err.is_some() => break,
                _ => {}
            },
            Ok(None) | Err(_) => break,
        }
    }
    let cap_err = cap_err.expect("应按 max_turns=2 发射 GOAL_TURN_CAP");
    assert_eq!(
        cap_err.details.as_ref().and_then(|d| d["cap"].as_u64()),
        Some(2)
    );
    assert!(thread.goal_snapshot().is_none());

    let calls = client.recorded.lock();
    let wrapup_msgs = format!("{:?}", calls[2].messages);
    assert!(
        wrapup_msgs.contains("Tools are paused for this turn-boundary wrap-up")
            && wrapup_msgs.contains("Goal mode can verify and continue in the next turn")
            && wrapup_msgs.contains("Goal mode will automatically verify and continue"),
        "Goal 触顶收口必须引导总结进度供下一轮续跑: {wrapup_msgs}"
    );
    assert!(!wrapup_msgs.contains("Give your final answer"));
}

#[tokio::test]
async fn goal_continuation_inherits_turn1_full_access_without_prompt() {
    let client = Arc::new(
        ScriptedGoalClient::from_events(vec![
            tool_call_script("g1", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn1 progress".into()),
                ChatEvent::MessageStop,
            ],
            vec![
                ChatEvent::MessageStart {
                    id: "v1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta(
                    r#"{"verdict":"unmet","remaining":["run turn2 tool"]}"#.into(),
                ),
                ChatEvent::MessageStop,
            ],
            tool_call_script("g2", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn2 done".into()),
                ChatEvent::MessageStop,
            ],
            vec![
                ChatEvent::MessageStart {
                    id: "v2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta(r#"{"verdict":"met","evidence":["ok"]}"#.into()),
                ChatEvent::MessageStop,
            ],
        ])
        .with_tools(),
    );
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "scripted",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(ApprovalProbeTool));
    let cfg = AgentConfig::new("scripted/m1", Path::new(".")).with_approvals(true);
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "完成双轮权限一致测试", None).await;

    let mut h1 = thread
        .submit(sub_with_settings(
            "u1",
            "开始任务",
            ThreadSettingsOverrides {
                approval_policy: Some(ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::WorkspaceOnly),
                ..Default::default()
            },
        ))
        .await;
    let ev1 = drain_until_terminal(&mut h1).await;
    assert!(
        !ev1.iter()
            .any(|e| matches!(e.msg, EventMsg::ApprovalRequest(_)))
    );

    let mut turn2_complete = false;
    let mut turn2_probe_ok = false;
    while let Ok(Some(ev)) = timeout(Duration::from_secs(5), session_rx.recv()).await {
        match &ev.msg {
            EventMsg::ApprovalRequest(req) => {
                panic!("Goal 续跑 Turn 2 不得丢失 FullAccess 弹出审批: {req:?}");
            }
            EventMsg::ToolCallEnd(end) if ev.id.starts_with("goal-cont-") && !end.is_error => {
                if end.output.content.iter().any(
                    |b| matches!(b, ContentBlock::Text { text } if text.contains("approved-run")),
                ) {
                    turn2_probe_ok = true;
                }
            }
            EventMsg::TurnComplete(_) if ev.id.starts_with("goal-cont-") => {
                turn2_complete = true;
                break;
            }
            _ => {}
        }
    }
    assert!(turn2_probe_ok);
    assert!(turn2_complete);
}

#[tokio::test]
async fn goal_continuation_prefers_live_pinned_policy_over_turn1_settings() {
    struct FlipPinVerifierClient {
        scripts: Mutex<Vec<Vec<ChatEvent>>>,
        cfg: AgentConfig,
        call_idx: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ModelClient for FlipPinVerifierClient {
        fn name(&self) -> &str {
            "scripted"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tool_use: true,
                ..Default::default()
            }
        }
        async fn stream(
            &self,
            _request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>
        {
            let idx = self
                .call_idx
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 2 {
                self.cfg.set_approval_policy(Some(ApprovalPolicy::Deny));
            }
            let next = {
                let mut q = self.scripts.lock();
                if q.is_empty() { vec![] } else { q.remove(0) }
            };
            Ok(Box::pin(stream::iter(next.into_iter().map(Ok))))
        }
    }

    let cfg = AgentConfig::new("scripted/m1", Path::new(".")).with_approvals(true);
    let client = Arc::new(FlipPinVerifierClient {
        scripts: Mutex::new(vec![
            tool_call_script("g1", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn1 ok".into()),
                ChatEvent::MessageStop,
            ],
            vec![
                ChatEvent::MessageStart {
                    id: "v1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta(r#"{"verdict":"unmet","remaining":["next"]}"#.into()),
                ChatEvent::MessageStop,
            ],
            tool_call_script("g2", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn2 denied".into()),
                ChatEvent::MessageStop,
            ],
            vec![
                ChatEvent::MessageStart {
                    id: "v2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta(r#"{"verdict":"met","evidence":["done"]}"#.into()),
                ChatEvent::MessageStop,
            ],
        ]),
        cfg: cfg.clone(),
        call_idx: std::sync::atomic::AtomicUsize::new(0),
    });
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "scripted",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(ApprovalProbeTool));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;
    let mut session_rx = thread.subscribe_session();

    enter_standalone_goal(&thread, "验证中途切换固定权限", None).await;

    let mut h1 = thread
        .submit(sub_with_settings(
            "u1",
            "开始",
            ThreadSettingsOverrides {
                approval_policy: Some(ApprovalPolicy::FullAccess),
                ..Default::default()
            },
        ))
        .await;
    let _ = drain_until_terminal(&mut h1).await;

    let mut turn2_denied = false;
    while let Ok(Some(ev)) = timeout(Duration::from_secs(5), session_rx.recv()).await {
        match &ev.msg {
            EventMsg::ApprovalRequest(req) => {
                panic!("切换为固定 Deny 后不应弹审批: {req:?}");
            }
            EventMsg::ToolCallEnd(end) if ev.id.starts_with("goal-cont-") && end.is_error => {
                turn2_denied = true;
            }
            EventMsg::TurnComplete(_) if ev.id.starts_with("goal-cont-") => break,
            _ => {}
        }
    }
    assert!(turn2_denied);
}

#[tokio::test]
async fn interrupt_clears_standalone_goal_before_subsequent_user_turn() {
    let client = Arc::new(ScriptedGoalClient::from_events(vec![usage_reply(
        "普通回复",
        10,
        5,
        0,
    )]));
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "Magpie",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("Magpie/minimax-code/MiniMax-M3.1-Flash", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, tools, reg, None, false).await;

    enter_standalone_goal(&thread, "待取消的目标", None).await;
    assert!(thread.goal_snapshot().is_some());

    let mut int_h = thread
        .submit(Submission::with_id("int", Op::Interrupt { child_id: None }))
        .await;
    while int_h.next().await.is_some() {}
    assert!(
        thread.goal_snapshot().is_none(),
        "Op::Interrupt 必须清空直连 goal 状态"
    );

    let mut h = thread.submit(make_sub("普通问题")).await;
    let _ = drain_until_terminal(&mut h).await;
    assert_eq!(
        client.recorded.lock().len(),
        1,
        "清空 Goal 后普通回合不应触发第 2 次校验 LLM 调用"
    );
}

#[tokio::test]
async fn disabled_goal_mode_removes_tool_and_rejects_control_ops() {
    let reg = Arc::new(ModelRegistry::new());
    let tools = Arc::new(ToolRegistry::default());
    let cfg = AgentConfig::new("missing/model", Path::new("."));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let _rt = mount_goal_plugin(&thread, Arc::clone(&tools), reg, None, true).await;
    assert!(tools.get("goal").is_none());

    for op in [
        Op::EnterGoalMode {
            goal: "g".into(),
            verify_command: None,
            token_budget: None,
        },
        Op::ExitGoalMode,
    ] {
        let mut h = thread.submit(Submission::with_id("dis", op)).await;
        let ev = timeout(Duration::from_secs(2), h.next())
            .await
            .expect("error arrives")
            .expect("channel open");
        assert!(
            matches!(&ev.msg, EventMsg::Error(e) if e.code == "plugin_disabled"),
            "禁用 goal-mode 时应报 plugin_disabled; got {:?}",
            ev.msg
        );
    }
}

#[tokio::test]
async fn goal_mode_plugin_wires_verification_model_and_verify_timeout() {
    let reg = Arc::new(ModelRegistry::new());
    let main_client = Arc::new(ScriptedGoalClient::from_events(vec![usage_reply(
        "main work ok",
        10,
        5,
        0,
    )]));
    let verify_client = Arc::new(ScriptedGoalClient::from_events(vec![usage_reply(
        r#"{"verdict":"met","evidence":["verified by secondary model"]}"#,
        8,
        4,
        0,
    )]));
    reg.register_pool(
        "main",
        CredentialPool {
            entries: vec![PoolEntry {
                client: main_client,
                label: "m".into(),
                weight: 1,
            }],
        },
    );
    reg.register_pool(
        "verifier",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::clone(&verify_client) as Arc<dyn ModelClient>,
                label: "v".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    let cfg = AgentConfig::new("main/work-model", Path::new("."));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));
    let app_cfg = ZhuyeConfig::default();
    let (mcp_tx, _mcp_rx) = tokio::sync::mpsc::channel(8);
    let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
    let skills = Arc::new(SkillsCatalog::new());
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "main/work-model",
        Arc::clone(&reg),
        None,
        Arc::clone(&tools),
        thread.cancel_token().clone(),
        None,
    ));
    let extras = thread_runtime_plugin_extras(&thread, &app_cfg);
    let _rt = bootstrap_plugins_v2(
        tools,
        thread.hook_engine(),
        mcp,
        skills,
        factory,
        PluginBootstrapOptions {
            workspace: thread.config().current_workspace(),
            session_id: ThreadId::new(),
            model_registry: reg,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            plugin_configs: HashMap::new(),
            event_tx: Some(thread.session_event_sender()),
            runtime_plugins: vec![Arc::new(
                GoalModePlugin::new()
                    .with_default_max_turns(Some(3))
                    .with_default_verification_model(Some("verifier/judge-mini".into()))
                    .with_default_verify_timeout_seconds(Some(12)),
            )],
            prompt_sections_sink: Some(thread.plugin_prompt_sections_handle()),
            traffic_transforms_sink: Some(thread.plugin_traffic_transforms_handle()),
            extra: extras,
        },
    )
    .await;

    enter_standalone_goal(&thread, "verify with dedicated model", None).await;
    let snap = thread.goal_snapshot().expect("应建立 GoalController 快照");
    assert_eq!(snap.status, zhuye_protocol::GoalStatus::Active);

    let mut handle = thread.submit(make_sub("complete the task")).await;
    let _evs = drain_until_terminal(&mut handle).await;
    let recorded = verify_client.recorded.lock();
    assert_eq!(
        recorded.len(),
        1,
        "应使用 [goal].verification_model 指定的模型执行校验"
    );
    assert_eq!(recorded[0].model, "judge-mini");
}

#[tokio::test]
async fn goal_mode_plugin_restores_initial_state_and_offsets_turn_baseline() {
    use zhuye_plugin::native::RuntimePlugin;
    use zhuye_protocol::{GoalState, GoalStatus};

    let mut restored_state = GoalState::new("finish resumed goal", None, None);
    restored_state.status = GoalStatus::Blocked;
    restored_state.turn_count = 2;
    restored_state.tokens_used = 150;
    restored_state.consecutive_blocked_turns = 2;
    restored_state.consecutive_no_progress_turns = 2;

    let app_cfg = ZhuyeConfig {
        goal: Some(zhuye_config::GoalSection {
            max_turns: Some(2),
            verification_model: None,
            verify_timeout_seconds: None,
        }),
        ..Default::default()
    };
    // 同状态连续两次构造恢复插件，config_fingerprint 必须互异，避免热重载误复用跳过重挂。
    let plugin_a =
        zhuye_session::goal_mode_plugin_from_config(&app_cfg, Some((restored_state.clone(), true)));
    let plugin_b =
        zhuye_session::goal_mode_plugin_from_config(&app_cfg, Some((restored_state.clone(), true)));
    assert_ne!(
        plugin_a.config_fingerprint(),
        plugin_b.config_fingerprint(),
        "每次注入恢复状态都应生成唯一指纹，确保热重绑时重新挂载"
    );

    let client = Arc::new(
        ScriptedGoalClient::from_events(vec![
            tool_call_script("r1", "echo", serde_json::json!({"text": "step1"})),
            usage_reply("step1 done", 10, 5, 0),
            usage_reply(r#"{"verdict":"unmet","remaining":["step2"]}"#, 8, 4, 0),
            tool_call_script("r2", "echo", serde_json::json!({"text": "step2"})),
            usage_reply("step2 done", 10, 5, 0),
            usage_reply(
                r#"{"verdict":"met","evidence":["all resumed steps done"]}"#,
                8,
                4,
                0,
            ),
        ])
        .with_tools(),
    );
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "scripted",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(EchoTool));
    let cfg = AgentConfig::new("scripted/m1", Path::new("."));
    let thread = Arc::new(AgentThread::new(
        cfg,
        Arc::clone(&reg),
        Arc::clone(&tools),
        None,
        None,
    ));

    let (mcp_tx, _mcp_rx) = tokio::sync::mpsc::channel(8);
    let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
    let skills = Arc::new(SkillsCatalog::new());
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "scripted/m1",
        Arc::clone(&reg),
        None,
        Arc::clone(&tools),
        thread.cancel_token().clone(),
        None,
    ));
    let extras = thread_runtime_plugin_extras(&thread, &app_cfg);
    let _rt = bootstrap_plugins_v2(
        tools,
        thread.hook_engine(),
        mcp,
        skills,
        factory,
        PluginBootstrapOptions {
            workspace: thread.config().current_workspace(),
            session_id: ThreadId::new(),
            model_registry: reg,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            plugin_configs: HashMap::new(),
            event_tx: Some(thread.session_event_sender()),
            runtime_plugins: vec![Arc::new(plugin_a)],
            prompt_sections_sink: Some(thread.plugin_prompt_sections_handle()),
            traffic_transforms_sink: Some(thread.plugin_traffic_transforms_handle()),
            extra: extras,
        },
    )
    .await;

    let snap = thread
        .goal_snapshot()
        .expect("挂载恢复插件后无需再发 EnterGoalMode 即应暴露活跃快照");
    assert_eq!(snap.status, GoalStatus::Active);
    assert_eq!(snap.turn_count, 2);
    assert_eq!(snap.consecutive_blocked_turns, 0);

    let mut session_rx = thread.subscribe_session();
    let mut h1 = thread.submit(make_sub("resume execution")).await;
    let ev1 = drain_until_terminal(&mut h1).await;
    assert!(
        !ev1.iter()
            .any(|e| matches!(&e.msg, EventMsg::Error(err) if err.code == "GOAL_TURN_CAP")),
        "turn_baseline 抵扣历史轮次 2 后，恢复第 1 轮（累计 3）不应提前触发 cap=2 上限"
    );

    let mut cont_done = false;
    while let Ok(Some(ev)) = timeout(Duration::from_secs(5), session_rx.recv()).await {
        match &ev.msg {
            EventMsg::Error(err) => panic!("恢复后续跑不应报错: {err:?}"),
            EventMsg::TurnComplete(_) if ev.id.starts_with("goal-cont-") => {
                cont_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(cont_done, "恢复后的 Goal 应自动续跑并完成");
    assert!(
        thread.goal_snapshot().is_none(),
        "Goal 达成 Complete 后应清空活跃快照"
    );
}
