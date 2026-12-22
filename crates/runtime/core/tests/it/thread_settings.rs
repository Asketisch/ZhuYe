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
async fn sandbox_policy_os_forces_seatbelt_per_turn() {
    // 与 bash 单测一致:跨模块共享 env 锁串行化,整个测试期 env 关沙箱。
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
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
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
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
async fn full_access_with_sandbox_full_access_preserves_ssh_auth_sock() {
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
    let ws = tempfile::tempdir().unwrap();
    let ws_path = ws.path().canonicalize().unwrap();
    let prior_sock = std::env::var("SSH_AUTH_SOCK").ok();
    unsafe {
        std::env::set_var("SSH_AUTH_SOCK", "/tmp/zhuye-it-ssh.sock");
    }

    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script(
                "c1",
                "bash",
                serde_json::json!({"cmd": "echo \"SSH=${SSH_AUTH_SOCK:-missing}\""}),
            ),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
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
    let cfg = AgentConfig::new("scripted/m1", &ws_path).with_sandbox_default(Some(false));
    let thread = AgentThread::new(cfg, registry, tools, None, None);

    let mut h = thread
        .submit(sub_with_settings(
            "fa-ssh",
            "push",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::FullAccess),
                ..Default::default()
            },
        ))
        .await;
    let evs = drain_until_terminal(&mut h).await;
    unsafe {
        match prior_sock {
            Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
            None => std::env::remove_var("SSH_AUTH_SOCK"),
        }
    }
    let out_text = evs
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
        out_text.contains("SSH=/tmp/zhuye-it-ssh.sock"),
        "FullAccess + SandboxPolicy::FullAccess 应透传 SSH_AUTH_SOCK: {out_text}"
    );
}

#[tokio::test]
async fn protect_git_true_clamps_full_access_sandbox_policy_and_strips_ssh_env() {
    let _g = crate::common::SANDBOX_ENV_LOCK.lock().await;
    let ws = tempfile::tempdir().unwrap();
    let ws_path = ws.path().canonicalize().unwrap();
    // 构造已有提交记录的 .git 目录（protect_git=true 时必须保持只读）。
    std::fs::create_dir_all(ws_path.join(".git/refs/heads")).unwrap();
    std::fs::write(ws_path.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(ws_path.join(".git/refs/heads/main"), "0000000\n").unwrap();

    let prior_sock = std::env::var("SSH_AUTH_SOCK").ok();
    unsafe {
        std::env::set_var("SSH_AUTH_SOCK", "/tmp/zhuye-it-ssh-clamped.sock");
    }

    let client = Arc::new(ScriptedClient {
        scripts: std::sync::Mutex::new(vec![
            tool_call_script(
                "c1",
                "bash",
                serde_json::json!({
                    "cmd": "(echo x > .git/index.lock) 2>/dev/null; test -f .git/index.lock && echo GIT_WROTE || echo GIT_LOCKED; echo \"SSH=${SSH_AUTH_SOCK:-missing}\""
                }),
            ),
            vec![
                ChatEvent::MessageStart {
                    id: "m1".into(),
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
    let cfg = AgentConfig::new("scripted/m1", &ws_path)
        .with_sandbox_default(Some(false))
        .with_sandbox_protect_git(Some(true));
    let thread = AgentThread::new(cfg, registry, tools, None, None);

    let mut h = thread
        .submit(sub_with_settings(
            "fa-protect-git",
            "push",
            ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::FullAccess),
                ..Default::default()
            },
        ))
        .await;
    let evs = drain_until_terminal(&mut h).await;
    unsafe {
        match prior_sock {
            Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
            None => std::env::remove_var("SSH_AUTH_SOCK"),
        }
    }
    let out_text = evs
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
    if cfg!(target_os = "windows") {
        // 修复原因/依据：Windows 尚无原生 OS 隔离，protect_git=true 回落 ForceSandbox(strict)
        // 会 fail-closed 返回 SandboxUnavailable，绝不会回退裸执行。
        let any_err = evs.iter().any(|e| match &e.msg {
            EventMsg::ToolCallEnd(end) => end.output.is_error,
            _ => false,
        });
        assert!(
            any_err && out_text.contains("sandbox unavailable:"),
            "protect_git=true 在 Windows strict 沙箱应 fail-closed 返回 SandboxUnavailable: {out_text}"
        );
    } else {
        assert!(
            out_text.contains("SSH=missing"),
            "protect_git=true 时不得在 FullAccess 下透传 SSH_AUTH_SOCK: {out_text}"
        );
    }
    if cfg!(target_os = "macos") {
        assert!(
            out_text.contains("GIT_LOCKED"),
            "protect_git=true 时 macOS Seatbelt 应保持 .git 只读: {out_text}"
        );
    }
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
async fn thread_settings_model_overrides_routing_policy_and_explicit_effort_maps_for_anthropic() {
    struct CaptureClient {
        kind: zhuye_llm::ProviderKind,
        seen: std::sync::Mutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl ModelClient for CaptureClient {
        fn name(&self) -> &str {
            "capture"
        }
        fn provider_kind(&self) -> zhuye_llm::ProviderKind {
            self.kind
        }
        async fn stream(
            &self,
            request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>
        {
            self.seen.lock().unwrap().push(request);
            Ok(Box::pin(stream::iter(vec![
                Ok(ChatEvent::ContentDelta("ok".into())),
                Ok(ChatEvent::MessageStop),
            ])))
        }
    }

    let primary_client = Arc::new(CaptureClient {
        kind: zhuye_llm::ProviderKind::OpenAI,
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let override_client = Arc::new(CaptureClient {
        kind: zhuye_llm::ProviderKind::Anthropic,
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "openai",
        CredentialPool {
            entries: vec![PoolEntry {
                client: primary_client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    registry.register_pool(
        "anthropic",
        CredentialPool {
            entries: vec![PoolEntry {
                client: override_client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let policy = zhuye_llm::RoutingPolicy {
        main: zhuye_llm::SpecSlot::with_primary("openai/gpt-4o"),
        ..Default::default()
    };
    let cfg = AgentConfig::new("openai/gpt-4o", Path::new(".")).with_policy(Arc::new(policy));
    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);

    // 设置显式 thinking effort + 单回合 model override
    thread
        .submit(Submission {
            id: "set-eff".into(),
            op: Op::SetEffort {
                effort: zhuye_protocol::ReasoningEffortMirror::High,
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let mut h = thread
        .submit(sub_with_settings(
            "ov-1",
            "hello",
            ThreadSettingsOverrides {
                model: Some("anthropic/claude-3-7-sonnet".into()),
                ..Default::default()
            },
        ))
        .await;
    let _ = drain_until_terminal(&mut h).await;

    assert_eq!(
        primary_client.seen.lock().unwrap().len(),
        0,
        "thread_settings.model 显式覆盖时不应再命中原 policy.main.primary"
    );
    let captured = override_client.seen.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].model, "claude-3-7-sonnet");
    assert!(matches!(
        captured[0].thinking,
        Some(zhuye_llm::ThinkingConfig::Enabled {
            budget_tokens: 8192
        })
    ));
}

#[tokio::test]
async fn thread_settings_response_format_and_default_flow_reach_model_call() {
    struct RfCaptureClient {
        seen: std::sync::Mutex<Vec<ChatRequest>>,
    }
    #[async_trait]
    impl ModelClient for RfCaptureClient {
        fn name(&self) -> &str {
            "capture"
        }
        fn capabilities(&self) -> zhuye_llm::Capabilities {
            zhuye_llm::Capabilities {
                json_mode: true,
                ..Default::default()
            }
        }
        async fn stream(
            &self,
            request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>
        {
            self.seen.lock().unwrap().push(request);
            Ok(Box::pin(stream::iter(vec![
                Ok(ChatEvent::ContentDelta("{}".into())),
                Ok(ChatEvent::MessageStop),
            ])))
        }
    }

    let client = Arc::new(RfCaptureClient {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "openai",
        CredentialPool {
            entries: vec![PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let default_rf = zhuye_llm::ResponseFormat::JsonObject;
    let cfg = AgentConfig::new("openai/gpt-4o", Path::new(".")).with_response_format(default_rf);
    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);

    // 1. 回合 1 未显式指定 response_format 时应继承 AgentConfig 默认 JsonObject。
    let mut h1 = thread
        .submit(sub_with_settings(
            "rf-default",
            "hello",
            ThreadSettingsOverrides::default(),
        ))
        .await;
    let _ = drain_until_terminal(&mut h1).await;

    // 2. 回合 2 显式覆盖为 JsonSchema，应覆盖线程默认。
    let schema_rf = zhuye_protocol::ResponseFormat::JsonSchema {
        name: "result".into(),
        schema: serde_json::json!({
            "type": "object",
            "properties": {"ok": {"type": "boolean"}}
        }),
        strict: true,
    };
    let mut h2 = thread
        .submit(sub_with_settings(
            "rf-override",
            "hello schema",
            ThreadSettingsOverrides {
                response_format: Some(schema_rf),
                ..Default::default()
            },
        ))
        .await;
    let _ = drain_until_terminal(&mut h2).await;

    let captured = client.seen.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].response_format,
        Some(zhuye_llm::ResponseFormat::JsonObject)
    );
    assert!(matches!(
        &captured[1].response_format,
        Some(zhuye_llm::ResponseFormat::JsonSchema { name, strict: true, .. }) if name == "result"
    ));
}

#[tokio::test]
async fn has_active_turns_reflects_turn_lifecycle() {
    struct GatedClient {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ModelClient for GatedClient {
        fn name(&self) -> &str {
            "gated"
        }
        async fn stream(
            &self,
            _request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>
        {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(Box::pin(stream::iter(vec![
                Ok(ChatEvent::MessageStart {
                    id: "m1".into(),
                    model: "gated".into(),
                }),
                Ok(ChatEvent::ContentDelta("done".into())),
                Ok(ChatEvent::MessageStop),
            ])))
        }
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let client = Arc::new(GatedClient {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "gated",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let cfg = AgentConfig::new("gated/m1", Path::new("."));
    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);

    assert!(!thread.has_active_turns(), "空闲线程不应有活跃回合");
    let mut handle = thread.submit(Submission::user_input("hello")).await;

    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("回合应进入模型调用");
    assert!(
        thread.has_active_turns(),
        "模型流执行期间 has_active_turns 应为 true"
    );

    release.notify_one();
    // 消费到通道自然关闭，确保 finalize_turn 已完成 active_turns 摘除。
    while timeout(Duration::from_secs(5), handle.next())
        .await
        .expect("事件流应及时收尾")
        .is_some()
    {}
    assert!(
        !thread.has_active_turns(),
        "回合终结后 has_active_turns 应回落为 false"
    );
}

// 注:Goal 续跑权限继承回归已随 `goal-mode` 插件迁至
// `crates/runtime/session/tests/goal_mode_e2e.rs`。
