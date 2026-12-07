//! v1.5 R1 — `ThreadSettingsOverrides` 诚实化端到端。
//!
//! `Op::UserInput.thread_settings` 的三个字段此前是死信,现在逐一消费:
//! - `approval_policy = deny`:本回合需审批工具一律拒(不弹 modal、
//!   bash 不执行),无需会话级 approvals 开关;
//! - `approval_policy = prompt`:会话级审批关闭时强制本回合弹审批,
//!   回执 Approve 后工具正常执行;
//! - `sandbox_policy = os_sandbox`:env 关沙箱时,本回合强制启用 OS
//!   沙箱(写系统目录被内核拒绝)。
//!
//! 模型用脚本化 stub(回放工具调用 → 文本收口),与 full_link 同款。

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
use zhuye_protocol::{EventMsg, Op, Submission, ThreadSettingsOverrides, UserInputItem};
use zhuye_tools::ToolRegistry;

struct ScriptedClient {
    scripts: std::sync::Mutex<Vec<Vec<ChatEvent>>>,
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
        _request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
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

fn build_thread(client: Arc<ScriptedClient>) -> AgentThread {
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
    tools.register(Arc::new(zhuye_tools::builtins::BashTool::default()));
    tools.register(Arc::new(ApprovalProbeTool));
    // 会话级审批保持关闭:验证 overrides 自身的强制语义。
    let cfg = AgentConfig::new("scripted/m1", Path::new("."));
    AgentThread::new(cfg, registry, tools, None, None)
}

/// 只验证审批链路的探针工具:需要 Prompt,但执行本身不依赖平台 shell。
struct ApprovalProbeTool;

#[async_trait]
impl zhuye_tools::Tool for ApprovalProbeTool {
    fn name(&self) -> &str {
        "approval_probe"
    }

    fn description(&self) -> &str {
        "returns a deterministic marker after approval"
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
            content: vec![zhuye_protocol::ContentBlock::text("approved-run")],
            is_error: false,
            metadata: serde_json::Value::Null,
            elapsed_ms: 0,
        })
    }
}

async fn drain_until_terminal(handle: &mut zhuye_core::TurnHandle) -> Vec<zhuye_protocol::Event> {
    let mut events = Vec::new();
    let deadline = Duration::from_secs(15);
    while let Some(ev) = timeout(deadline, handle.next())
        .await
        .expect("event in time")
    {
        let terminal = matches!(ev.msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_));
        events.push(ev);
        if terminal {
            break;
        }
    }
    events
}

/// approval_policy = deny:需审批工具(bash)被直接拒,不弹 ApprovalRequest。
#[tokio::test]
async fn deny_policy_rejects_prompt_tool_without_modal() {
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script(
                "c1",
                "bash",
                serde_json::json!({"cmd": "echo should-not-run"}),
            ),
            // 模型第二次调用(工具被拒后仍会请求模型收口)。
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("工具被拒,我说明情况".into()),
                ChatEvent::MessageStop,
            ],
        ]),
    });
    let thread = build_thread(client);

    let settings = ThreadSettingsOverrides {
        approval_policy: Some(zhuye_protocol::ApprovalPolicy::Deny),
        ..Default::default()
    };
    let mut h = thread
        .submit(sub_with_settings("d1", "跑命令", settings))
        .await;
    let events = drain_until_terminal(&mut h).await;

    // 不应有任何 ApprovalRequest(不需要 modal)。
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::ApprovalRequest(_))),
        "deny 策略不应弹审批"
    );
    // 工具调用以 error 结束,原因来自 deny-all。
    let denied = events.iter().any(|e| match &e.msg {
        EventMsg::ToolCallEnd(end) => end.is_error,
        _ => false,
    });
    assert!(denied, "bash 应以错误结束");
    let denied_text = events
        .iter()
        .filter_map(|e| match &e.msg {
            EventMsg::ToolCallEnd(end) => Some(
                end.output
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_protocol::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .any(|t| t.contains("deny"));
    assert!(denied_text, "拒绝原因应含 deny 语义");
    assert!(matches!(
        events.last().map(|e| &e.msg),
        Some(EventMsg::TurnComplete(_))
    ));
}

/// approval_policy = prompt:会话级关闭时强制弹审批;Approve 回执后工具执行。
/// 用无副作用的 Prompt 探针隔离审批语义,避免 Windows 沙箱后端差异。
#[tokio::test]
async fn prompt_policy_forces_approval_modal_then_approves() {
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script("c1", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("ok".into()),
                ChatEvent::MessageStop,
            ],
        ]),
    });
    let thread = build_thread(client);

    let settings = ThreadSettingsOverrides {
        approval_policy: Some(zhuye_protocol::ApprovalPolicy::Prompt),
        ..Default::default()
    };
    let mut h = thread
        .submit(sub_with_settings("p1", "跑命令", settings))
        .await;

    // 等审批弹窗。
    let deadline = Duration::from_secs(10);
    let mut request_id = None;
    while request_id.is_none() {
        let ev = timeout(deadline, h.next())
            .await
            .expect("event in time")
            .expect("channel open");
        if let EventMsg::ApprovalRequest(a) = ev.msg {
            request_id = Some(a.request_id);
        }
    }
    let request_id = request_id.expect("应弹出 ApprovalRequest");

    // 回执 Approve(会话级 approvals 关闭时 gate 仍存在 —— overrides 强制)。
    let _ack = thread
        .submit(sub(
            "p1-ack",
            Op::ToolApproval {
                id: request_id,
                decision: zhuye_protocol::ReviewDecision::Approve,
            },
        ))
        .await;

    let events = drain_until_terminal(&mut h).await;
    let approved = events.iter().any(|e| match &e.msg {
        EventMsg::ToolCallEnd(end) => {
            !end.is_error
                && end
                    .output
                    .content
                    .iter()
                    .any(|b| matches!(b, zhuye_protocol::ContentBlock::Text { text } if text.contains("approved-run")))
        }
        _ => false,
    });
    assert!(approved, "Approve 回执后 bash 应执行成功");
}

/// sandbox_policy = os_sandbox:env 关沙箱时,本回合强制 OS 沙箱 ——
/// 写系统目录被内核拒绝(仅 macOS 有 Seatbelt 后端)。
#[cfg(target_os = "macos")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sandbox_policy_os_forces_seatbelt_per_turn() {
    // 与 bash 单测一致:env 锁串行化,整个测试期 env 关沙箱。
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
    let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
    // v1.9 S2:模型来源命令默认强制沙箱(env 关沙箱也无效)。本测试要
    // 验证「关沙箱时真的裸跑」这条对照路径,必须显式打开独立逃生口。
    let prior_bare = std::env::var("ZHUYE_UNTRUSTED_ALLOW_BARE").ok();
    unsafe {
        std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
        std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", "1");
    }
    let restore =
        |prior_on: Option<String>, prior_strict: Option<String>, prior_bare: Option<String>| {
            match prior_on {
                Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p) },
                None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL") },
            }
            match prior_strict {
                Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_STRICT", p) },
                None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_STRICT") },
            }
            match prior_bare {
                Some(p) => unsafe { std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", p) },
                None => unsafe { std::env::remove_var("ZHUYE_UNTRUSTED_ALLOW_BARE") },
            }
        };

    // Seatbelt 放行 workspace+tmp;$HOME 用户可写但不在放行清单 ——
    // 正好区分「无沙箱可写」与「有沙箱拒写」。
    let marker = format!(
        "{}/.zhuye-sb-probe",
        std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
    );
    let cmd = format!("touch {marker} 2>/dev/null; test -f {marker} && echo WROTE || echo BLOCKED");
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            // turn1:调工具 → 工具后收口(两段,防止队列串位)。
            tool_call_script("c1", "bash", serde_json::json!({"cmd": cmd})),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
            // turn2:os_sandbox 覆盖 → 应 BLOCKED。
            tool_call_script("c2", "bash", serde_json::json!({"cmd": cmd})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
        ]),
    });
    let thread = build_thread(client);

    // turn1:无覆盖(env 已关 + 显式 bare 豁免)→ 无沙箱 → 写成功。
    // (S2 后模型命令默认强制沙箱;此处裸跑是显式逃生口语义。)
    let mut h1 = thread
        .submit(sub_with_settings(
            "s1",
            "写系统目录",
            ThreadSettingsOverrides::default(),
        ))
        .await;
    let ev1 = drain_until_terminal(&mut h1).await;
    let t1 = ev1
        .iter()
        .filter_map(|e| match &e.msg {
            EventMsg::ToolCallEnd(end) => Some(
                end.output
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_protocol::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect::<String>();
    let _ = std::fs::remove_file(marker);
    assert!(t1.contains("WROTE"), "env 关沙箱时应可写: {t1}");

    // turn2:os_sandbox 覆盖 → Seatbelt 拒写。
    let settings = ThreadSettingsOverrides {
        sandbox_policy: Some(zhuye_protocol::SandboxPolicy::OsSandbox),
        ..Default::default()
    };
    let mut h2 = thread
        .submit(sub_with_settings("s2", "再写系统目录", settings))
        .await;
    let ev2 = drain_until_terminal(&mut h2).await;
    restore(prior_on, prior_strict, prior_bare);

    let t2 = ev2
        .iter()
        .filter_map(|e| match &e.msg {
            EventMsg::ToolCallEnd(end) => Some(
                end.output
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_protocol::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect::<String>();
    assert!(
        t2.contains("BLOCKED"),
        "os_sandbox 覆盖应拒写系统目录: {t2}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn full_access_unlocks_existing_git_repo_writes_while_keeping_sandbox() {
    let ws = tempfile::tempdir().unwrap();
    let ws_path = ws.path().canonicalize().unwrap();
    let init_ok = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(&ws_path)
        .status()
        .unwrap()
        .success();
    assert!(init_ok);
    std::fs::write(ws_path.join("seed.txt"), "seed\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e.com",
                "-c",
                "commit.gpgsign=false",
                "add",
                "seed.txt",
            ])
            .current_dir(&ws_path)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "seed",
            ])
            .current_dir(&ws_path)
            .status()
            .unwrap()
            .success()
    );
    std::fs::create_dir_all(ws_path.join(".agents")).unwrap();
    std::fs::write(ws_path.join("next.txt"), "next\n").unwrap();

    let cmd = "git add next.txt 2>&1 && git -c user.name=t -c user.email=t@e.com -c commit.gpgsign=false commit -m next 2>&1; \
               (touch .agents/bad.sh) 2>/dev/null; \
               test -f .agents/bad.sh && echo AGENTS_WROTE || echo AGENTS_BLOCKED";
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script("c1", "bash", serde_json::json!({"cmd": cmd})),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
            tool_call_script("c2", "bash", serde_json::json!({"cmd": cmd})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::MessageStop,
            ],
        ]),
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
    tools.register(Arc::new(zhuye_tools::builtins::BashTool::default()));
    let cfg = AgentConfig::new("scripted/m1", &ws_path);
    let thread = AgentThread::new(cfg, registry, tools, None, None);

    let extract_text = |events: &[zhuye_protocol::Event]| {
        events
            .iter()
            .filter_map(|e| match &e.msg {
                EventMsg::ToolCallEnd(end) => Some(
                    end.output
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            zhuye_protocol::ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<String>()
    };

    // turn 1: Auto 模式（默认 protect_git = None）应锁定已有仓库 .git。
    let mut h1 = thread
        .submit(sub_with_settings(
            "s1",
            "自动档提交",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::Auto),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::OsSandbox),
                ..Default::default()
            },
        ))
        .await;
    let ev1 = drain_until_terminal(&mut h1).await;
    let t1 = extract_text(&ev1);
    assert!(
        t1.contains("index.lock") || t1.contains("Operation not permitted"),
        "Auto 模式必须保护已有仓库 .git: {t1}"
    );
    assert!(t1.contains("AGENTS_BLOCKED"));

    // turn 2: FullAccess 模式应放开 .git 写入并成功 commit，同时保持 .agents 只读。
    let mut h2 = thread
        .submit(sub_with_settings(
            "s2",
            "完全访问提交",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::OsSandbox),
                ..Default::default()
            },
        ))
        .await;
    let ev2 = drain_until_terminal(&mut h2).await;
    let t2 = extract_text(&ev2);
    assert!(
        !t2.contains("Operation not permitted") && !t2.contains("index.lock"),
        "FullAccess 应允许提交已有仓库: {t2}"
    );
    assert!(
        t2.contains("AGENTS_BLOCKED"),
        ".agents 仍应受沙箱保护: {t2}"
    );
}

#[tokio::test]
async fn pinned_approval_policy_applies_to_default_turns_and_switches_live() {
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script("c1", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn1 ok".into()),
                ChatEvent::MessageStop,
            ],
            tool_call_script("c2", "approval_probe", serde_json::json!({})),
            vec![
                ChatEvent::MessageStart {
                    id: "m2".into(),
                    model: "scripted".into(),
                },
                ChatEvent::ContentDelta("turn2 denied".into()),
                ChatEvent::MessageStop,
            ],
        ]),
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
    tools.register(Arc::new(ApprovalProbeTool));
    let cfg = AgentConfig::new("scripted/m1", Path::new("."))
        .with_approvals(true)
        .with_approval_policy(Some(zhuye_protocol::ApprovalPolicy::FullAccess));
    let thread = AgentThread::new(cfg, registry, tools, None, None);

    // Turn 1: 未传单回合覆盖，继承会话固定 FullAccess，不得弹审批且工具执行成功。
    let mut h1 = thread
        .submit(sub_with_settings(
            "p1",
            "run probe",
            ThreadSettingsOverrides::default(),
        ))
        .await;
    let ev1 = drain_until_terminal(&mut h1).await;
    assert!(
        !ev1.iter()
            .any(|e| matches!(e.msg, EventMsg::ApprovalRequest(_))),
        "会话固定 FullAccess 时默认提交也不得弹审批"
    );
    assert!(ev1.iter().any(|e| matches!(
        &e.msg,
        EventMsg::ToolCallEnd(end) if !end.is_error
            && end.output.content.iter().any(|b| matches!(b, zhuye_protocol::ContentBlock::Text { text } if text.contains("approved-run")))
    )));

    // 热切换会话固定策略为 Deny 后，下一轮同样 Default 提交立刻按 Deny 生效。
    thread
        .config()
        .set_approval_policy(Some(zhuye_protocol::ApprovalPolicy::Deny));
    let mut h2 = thread
        .submit(sub_with_settings(
            "p2",
            "run probe denied",
            ThreadSettingsOverrides::default(),
        ))
        .await;
    let ev2 = drain_until_terminal(&mut h2).await;
    assert!(
        !ev2.iter()
            .any(|e| matches!(e.msg, EventMsg::ApprovalRequest(_))),
        "切换会话固定 Deny 后不得弹审批"
    );
    assert!(ev2.iter().any(|e| matches!(
        &e.msg,
        EventMsg::ToolCallEnd(end) if end.is_error
    )));
}

#[tokio::test]
async fn goal_continuation_inherits_turn1_full_access_without_prompt() {
    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            // Turn 1 主体：调用 approval_probe -> 输出文本 -> 校验 unmet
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
            // Turn 2 (`goal-cont-*`) 主体：再次调用 approval_probe -> 输出文本 -> 校验 met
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
        ]),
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
    tools.register(Arc::new(ApprovalProbeTool));
    let cfg = AgentConfig::new("scripted/m1", Path::new(".")).with_approvals(true);
    let thread = AgentThread::new(cfg, registry, tools, None, None);
    let mut session_rx = thread.subscribe_session();

    let mut enter_h = thread
        .submit(sub(
            "enter-goal",
            Op::EnterGoalMode {
                goal: "完成双轮权限一致测试".into(),
                verify_command: None,
                token_budget: None,
            },
        ))
        .await;
    while enter_h.next().await.is_some() {}

    // 仅在 Turn 1 传单回合 FullAccess（模拟未单独设 session slot 时的续跑继承）
    let mut h1 = thread
        .submit(sub_with_settings(
            "u1",
            "开始任务",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::WorkspaceOnly),
                ..Default::default()
            },
        ))
        .await;
    let ev1 = drain_until_terminal(&mut h1).await;
    assert!(
        !ev1.iter()
            .any(|e| matches!(e.msg, EventMsg::ApprovalRequest(_))),
        "Turn 1 FullAccess 不得弹审批"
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
                    |b| matches!(b, zhuye_protocol::ContentBlock::Text { text } if text.contains("approved-run")),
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
    assert!(
        turn2_probe_ok,
        "Goal 续跑 Turn 2 必须自动放行并执行 approval_probe"
    );
    assert!(turn2_complete, "Goal 续跑 Turn 2 必须完成");
}

#[tokio::test]
async fn goal_continuation_prefers_live_pinned_policy_over_turn1_settings() {
    struct FlipPinVerifierClient {
        scripts: std::sync::Mutex<Vec<Vec<ChatEvent>>>,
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
            // 第 3 次模型调用 = Turn 1 verifier，此时模拟用户在 UI 中改用固定 Deny
            if idx == 2 {
                self.cfg
                    .set_approval_policy(Some(zhuye_protocol::ApprovalPolicy::Deny));
            }
            let next = {
                let mut q = self.scripts.lock().unwrap();
                if q.is_empty() { vec![] } else { q.remove(0) }
            };
            Ok(Box::pin(stream::iter(
                next.into_iter().map(Ok::<ChatEvent, LlmError>),
            )))
        }
    }

    let cfg = AgentConfig::new("scripted/m1", Path::new(".")).with_approvals(true);
    let client = Arc::new(FlipPinVerifierClient {
        scripts: std::sync::Mutex::new(vec![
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
    tools.register(Arc::new(ApprovalProbeTool));
    let thread = AgentThread::new(cfg, registry, tools, None, None);
    let mut session_rx = thread.subscribe_session();

    let mut enter_h = thread
        .submit(sub(
            "enter-goal-flip",
            Op::EnterGoalMode {
                goal: "验证中途切换固定权限".into(),
                verify_command: None,
                token_budget: None,
            },
        ))
        .await;
    while enter_h.next().await.is_some() {}

    let mut h1 = thread
        .submit(sub_with_settings(
            "u1",
            "开始",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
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
    assert!(
        turn2_denied,
        "中途切换会话固定策略后，Goal Turn 2 必须使用新固定策略而非首轮旧快照"
    );
}
