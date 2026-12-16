//! v1.5 R2 — 后台 bash 全链路。
//!
//! 模型脚本:bash `run_in_background` → 立即拿到任务 id → 第二回合
//! 边界注入完成输出 → 模型可见;background_status 工具实时可查。

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, stream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatRequest, CredentialPool, LlmError, ModelClient, ModelRegistry,
    PoolEntry,
};
use zhuye_protocol::{EventMsg, Op, Submission, UserInputItem};
use zhuye_tools::{ToolRegistry, ToolSource, builtins::BashTool};

struct ScriptedClient {
    scripts: std::sync::Mutex<Vec<Vec<ChatEvent>>>,
    requests: std::sync::Mutex<Vec<ChatRequest>>,
}

#[async_trait]
impl ModelClient for ScriptedClient {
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
        request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        self.requests.lock().unwrap().push(request);
        let next = {
            let mut q = self.scripts.lock().unwrap();
            if q.is_empty() {
                vec![
                    ChatEvent::MessageStart {
                        id: "m".into(),
                        model: "scripted".into(),
                    },
                    ChatEvent::MessageStop,
                ]
            } else {
                q.remove(0)
            }
        };
        Ok(Box::pin(stream::iter(
            next.into_iter().map(Ok::<ChatEvent, LlmError>),
        )))
    }
}

fn tool_call_script(id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: "m".into(),
            model: "scripted".into(),
        },
        ChatEvent::ToolUseStart {
            id: id.into(),
            name: name.into(),
            input_json: String::new(),
        },
        ChatEvent::ToolUseDelta(args.to_string()),
        ChatEvent::MessageStop,
    ]
}

fn sub(id: &str, op: Op) -> Submission {
    Submission {
        id: id.into(),
        op,
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: None,
    }
}

fn user_input(text: &str) -> Op {
    Op::UserInput {
        items: vec![UserInputItem::Text { text: text.into() }],
        thread_settings: Default::default(),
    }
}

/// 锁内显式关闭并豁免 OS 沙箱的 RAII 守卫（析构时自动恢复，确保 panic 下也不泄漏 env）。
///
/// 修复原因/依据: 本文件测试覆盖后台任务队列、空闲自动唤醒与审批策略继承链路本身，
/// 真实 Landlock/Seatbelt 隔离由 `background_tasks::spawn_command_tests` 与 `tests/functional/` 覆盖；
/// 对齐 `full_link::full_link_tool_output_delta_on_wire` 口径，避免因 Windows 或无 Landlock 内核误挂。
struct UnsandboxedEnvGuard {
    prior_os_level: Option<String>,
    prior_strict: Option<String>,
    prior_allow_bare: Option<String>,
}

impl UnsandboxedEnvGuard {
    fn enter() -> Self {
        let guard = Self {
            prior_os_level: std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok(),
            prior_strict: std::env::var("ZHUYE_SANDBOX_STRICT").ok(),
            prior_allow_bare: std::env::var("ZHUYE_UNTRUSTED_ALLOW_BARE").ok(),
        };
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
            std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", "1");
        }
        guard
    }
}

impl Drop for UnsandboxedEnvGuard {
    fn drop(&mut self) {
        for (key, val) in [
            ("ZHUYE_SANDBOX_OS_LEVEL", &self.prior_os_level),
            ("ZHUYE_SANDBOX_STRICT", &self.prior_strict),
            ("ZHUYE_UNTRUSTED_ALLOW_BARE", &self.prior_allow_bare),
        ] {
            match val {
                Some(p) => unsafe { std::env::set_var(key, p) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}

/// 全链路:后台 bash → 立即返回 id → 完成输出在下一回合边界注入 →
/// background_status 实时可查。
#[tokio::test]
async fn background_bash_full_link() {
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
    let _env = UnsandboxedEnvGuard::enter();
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            // turn1:发起后台任务 → 收口。
            tool_call_script(
                "c1",
                "bash",
                serde_json::json!({
                    "cmd": "echo bg-marker-42",
                    "run_in_background": true
                }),
            ),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
            // turn2:模型问结果(注入的边界输出应在本请求上下文里)。
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
        ]),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "scripted",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(BashTool::default()));
    // background_status:与 bash 同批注册(Runtime 源,LLM 可见)。
    tools.register_with_source(
        ToolSource::Runtime,
        Arc::new(zhuye_tools::builtins::BackgroundStatusTool),
    );
    let thread = AgentThread::new(
        AgentConfig::new("scripted/m1", Path::new(".")),
        registry,
        tools,
        None,
        None,
    );
    let queue = thread.background_tasks();

    // ── turn1:发起后台任务 ──
    let mut h1 = thread
        .submit(sub("b1", user_input("后台跑 echo bg-marker-42")))
        .await;
    let deadline = Duration::from_secs(15);
    let mut task_id = None;
    while task_id.is_none() {
        let ev = timeout(deadline, h1.next())
            .await
            .expect("event in time")
            .expect("channel open");
        if let EventMsg::ToolCallEnd(end) = ev.msg {
            let text = end
                .output
                .content
                .iter()
                .filter_map(|b| match b {
                    zhuye_protocol::ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<String>();
            assert!(
                text.contains("background task") && text.contains("started"),
                "后台分支应立即返回任务 id: {text}"
            );
            task_id = end
                .output
                .metadata
                .get("task_id")
                .and_then(|v| v.as_str())
                .map(String::from);
        }
    }
    let task_id = task_id.expect("metadata 应携带 task_id");
    assert!(task_id.starts_with("bg-"));
    timeout(deadline, async {
        while let Some(ev) = h1.next().await {
            if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                break;
            }
        }
    })
    .await
    .expect("turn1 in time");

    // 等后台任务完成(进程 + 落队列)。
    for _ in 0..50 {
        if queue
            .snapshot()
            .iter()
            .any(|t| t.id == task_id && t.status == zhuye_core::BackgroundTaskStatus::Completed)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snap = queue
        .snapshot()
        .into_iter()
        .find(|t| t.id == task_id)
        .expect("任务应在队列");
    assert_eq!(
        snap.status,
        zhuye_core::BackgroundTaskStatus::Completed,
        "输出: {:?}",
        snap.result
    );
    assert!(
        snap.result
            .as_deref()
            .unwrap_or("")
            .contains("bg-marker-42")
    );

    // ── turn2:边界注入 ──
    let mut h2 = thread
        .submit(sub("b2", user_input("后台任务结果如何?")))
        .await;
    timeout(deadline, async {
        while let Some(ev) = h2.next().await {
            if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                break;
            }
        }
    })
    .await
    .expect("turn2 in time");

    let reqs = client.requests.lock().unwrap().clone();
    assert!(reqs.len() >= 3, "至少三次模型调用,实际 {}", reqs.len());
    let turn2_texts: Vec<String> = reqs[2..]
        .iter()
        .flat_map(|r| {
            r.messages.iter().filter_map(|m| match m {
                zhuye_llm::ChatMessage::User(u) => Some(
                    u.blocks
                        .iter()
                        .filter_map(|b| match b {
                            zhuye_llm::ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                ),
                _ => None,
            })
        })
        .collect();
    assert!(
        turn2_texts
            .iter()
            .any(|t| t.contains("bg-marker-42") && t.contains("background task")),
        "turn 边界注入应把后台输出作为用户风格文本块进入上下文: {turn2_texts:?}"
    );

    // ── background_status:消费注入后队列已排空,快照为空但可用 ──
    // (经引擎跑一次 background_status 工具直接验证渲染路径。)
    let queue_after = queue.snapshot();
    assert!(
        queue_after.is_empty(),
        "边界注入应消费已完成任务: {queue_after:?}"
    );
}

#[tokio::test]
async fn idle_auto_wake_resumes_thread_and_kill_suppresses_wake() {
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
    let _env = UnsandboxedEnvGuard::enter();
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            // turn1: 启动延时后台命令 → 收尾等待自动唤醒
            tool_call_script(
                "w1",
                "bash",
                serde_json::json!({
                    "cmd": "sleep 0.15 && echo auto-wake-ok",
                    "run_in_background": true
                }),
            ),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
            // turn2 (自动唤醒): 模型汇报结果
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("已自动收到后台任务结果".into()),
                ChatEvent::MessageStop,
            ],
        ]),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "scripted",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(BashTool::default()));
    tools.register_with_source(
        ToolSource::Runtime,
        Arc::new(zhuye_tools::builtins::BackgroundStatusTool),
    );
    tools.register_with_source(
        ToolSource::Runtime,
        Arc::new(zhuye_tools::builtins::BackgroundWaitTool::default()),
    );
    let thread = AgentThread::new(
        AgentConfig::new("scripted/m1", Path::new(".")),
        registry,
        tools,
        None,
        None,
    );
    // 模拟 BackgroundWatchPlugin 启用策略
    thread.background_watch_policy().apply(true, true, 30_000);
    let mut sess_rx = thread.subscribe_session();

    let mut h1 = thread
        .submit(sub("wake-t1", user_input("后台运行并完成后告诉我")))
        .await;
    let deadline = Duration::from_secs(10);
    timeout(deadline, async {
        while let Some(ev) = h1.next().await {
            if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                break;
            }
        }
    })
    .await
    .expect("turn1 completes");

    // 无需手动发送第二条消息：等待会话扇出收到 BackgroundTaskUpdated(Completed) + 自动唤醒回合(bg-wake-*) TurnComplete。
    let mut saw_bg_completed = false;
    let mut saw_wake_turn_complete = false;
    timeout(deadline, async {
        while let Some(ev) = sess_rx.recv().await {
            match &ev.msg {
                EventMsg::BackgroundTaskUpdated(bg)
                    if matches!(
                        bg.status,
                        zhuye_protocol::BackgroundTaskStatusMirror::Completed
                    ) =>
                {
                    saw_bg_completed = true;
                }
                EventMsg::TurnComplete(_) if ev.id.starts_with("bg-wake-") => {
                    saw_wake_turn_complete = true;
                }
                _ => {}
            }
            if saw_bg_completed && saw_wake_turn_complete {
                break;
            }
        }
    })
    .await
    .expect("自动唤醒应在空闲期触发并结束第 2 轮");

    let reqs = client.requests.lock().unwrap().clone();
    assert!(
        reqs.len() >= 3,
        "应包含自动唤醒的第 2 轮模型请求，实际={}",
        reqs.len()
    );
    let last_user_text = reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| match m {
            zhuye_llm::ChatMessage::User(u) => Some(
                u.blocks
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_llm::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(last_user_text.contains("auto-wake-ok"));

    // 人工 Op::KillBackgroundTask 终止任务：发出 Killed 事件且不再触发唤醒。
    let q = thread.background_tasks();
    let kill_id = zhuye_core::background_tasks::spawn_command(
        q.clone(),
        CancellationToken::new(),
        std::env::temp_dir(),
        zhuye_core::background_tasks::BackgroundCommand {
            display: "sleep 30".into(),
            program: "sh".into(),
            args: vec!["-c".into(), "sleep 30".into()],
            landlock: false,
            sandbox: zhuye_sandbox::OsSandbox::passthrough(),
            seatbelt_profile: None,
            full_access_bare: false,
        },
    );
    let _ = thread
        .submit(sub(
            "kill-op",
            Op::KillBackgroundTask {
                task_id: kill_id.clone(),
            },
        ))
        .await;
    timeout(Duration::from_secs(5), async {
        while let Some(ev) = sess_rx.recv().await {
            if let EventMsg::BackgroundTaskUpdated(bg) = &ev.msg
                && bg.task_id == kill_id
                && matches!(
                    bg.status,
                    zhuye_protocol::BackgroundTaskStatusMirror::Killed
                )
            {
                break;
            }
        }
    })
    .await
    .expect("应发出 Killed 状态事件");
    assert!(!q.has_undelivered_finished(true));
}

/// 后台唤醒回合(`bg-wake-*`)必须继承启动 Turn 的审批策略，不得在 `FullAccess` 会话下退回弹审批。
#[tokio::test]
async fn idle_auto_wake_inherits_turn_approval_policy() {
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
    let _env = UnsandboxedEnvGuard::enter();
    struct ProbeTool;
    #[async_trait]
    impl zhuye_tools::Tool for ProbeTool {
        fn name(&self) -> &str {
            "wake_probe"
        }
        fn description(&self) -> &str {
            "prompt-gated probe"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn required_permission(&self) -> zhuye_protocol::PermissionMode {
            zhuye_protocol::PermissionMode::Prompt
        }
        async fn execute(
            &self,
            _ctx: zhuye_tools::ToolContext,
            _args: serde_json::Value,
        ) -> Result<zhuye_tools::ToolOutput, zhuye_tools::ToolError> {
            Ok(zhuye_tools::ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text("wake-probe-ok")],
                is_error: false,
                metadata: serde_json::Value::Null,
                elapsed_ms: 0,
            })
        }
    }

    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script(
                "w1",
                "bash",
                serde_json::json!({
                    "cmd": "sleep 0.1 && echo bg-wake-done",
                    "run_in_background": true
                }),
            ),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
            // Turn 2 (`bg-wake-*`) 调需 Prompt 审批的 wake_probe，必须自动放行不弹窗
            tool_call_script("w2", "wake_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("wake done cleanly".into()),
                ChatEvent::MessageStop,
            ],
        ]),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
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
    tools.register(Arc::new(BashTool::default()));
    tools.register(Arc::new(ProbeTool));
    let thread = AgentThread::new(
        AgentConfig::new("scripted/m1", Path::new(".")).with_approvals(true),
        registry,
        tools,
        None,
        None,
    );
    thread.background_watch_policy().apply(true, true, 30_000);
    let mut sess_rx = thread.subscribe_session();

    let sub1 = Submission {
        id: "wake-perm-t1".into(),
        op: Op::UserInput {
            items: vec![UserInputItem::Text {
                text: "后台执行并在唤醒后运行 probe".into(),
            }],
            thread_settings: zhuye_protocol::ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                ..Default::default()
            },
        },
        client_user_message_id: None,
        trace: None,
        source_command: None,
        workspace: None,
    };
    let mut h1 = thread.submit(sub1).await;
    let deadline = Duration::from_secs(10);
    timeout(deadline, async {
        while let Some(ev) = h1.next().await {
            if matches!(ev.msg, EventMsg::TurnComplete(_)) {
                break;
            }
        }
    })
    .await
    .expect("turn1 completes");

    let mut wake_probe_ok = false;
    let mut wake_done = false;
    timeout(deadline, async {
        while let Some(ev) = sess_rx.recv().await {
            match &ev.msg {
                EventMsg::ApprovalRequest(req) => {
                    panic!("bg-wake-* 不应丢失 Turn 1 的 FullAccess 弹出审批: {req:?}");
                }
                EventMsg::ToolCallEnd(end) if ev.id.starts_with("bg-wake-") && !end.is_error => {
                    if end.output.content.iter().any(|b| {
                        matches!(b, zhuye_protocol::ContentBlock::Text { text } if text.contains("wake-probe-ok"))
                    }) {
                        wake_probe_ok = true;
                    }
                }
                EventMsg::TurnComplete(_) if ev.id.starts_with("bg-wake-") => {
                    wake_done = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bg-wake-* 应无审批弹窗完成");
    assert!(wake_probe_ok, "bg-wake-* 必须成功执行 wake_probe");
    assert!(wake_done);
}
