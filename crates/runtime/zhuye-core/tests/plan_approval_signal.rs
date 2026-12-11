//! 非 Plan 模式收尾清空工具与未挂载 `plan-mode` 插件时控制面快速失败回归测试。
//!
//! 原完整 Plan 生命周期与审批回写集成测试已随 `PlanModePlugin` 迁至 `zhuye-session/tests/plan_mode_e2e.rs`。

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
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatRequest, CredentialPool, LlmError, ModelClient, ModelRegistry,
    PoolEntry,
};
use zhuye_protocol::{EventMsg, Op, PlanApprovalChoice, Submission, UserInputItem};
use zhuye_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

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

struct ReadStub;

#[async_trait]
impl Tool for ReadStub {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "stub read"
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({"type": "object"})
    }

    fn is_concurrency_safe(&self) -> bool {
        true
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

/// 非 Plan 模式的收口轮保持清空工具（基础核心安全阀不变）。
#[tokio::test]
async fn force_final_answer_clears_tools_outside_plan_mode() {
    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(RecordingStub::new(vec![
        read_tool_batch("m1", "tc1"),
        read_tool_batch("m2", "tc2"),
        read_tool_batch("m3", "tc3"),
    ]));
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
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_max_iterations(3);
    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(ReadStub));
    let thread = Arc::new(AgentThread::new(cfg, registry, tools, None, None));

    let mut handle = thread.submit(user_sub("sub-ff2", "just loop")).await;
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
    assert!(reqs[3].tools.is_empty(), "非 Plan 收口轮应清空工具");
}

/// 纯内核线程未挂载 `plan-mode` 插件时，Plan 相关控制面 `Op` 应显式返回 `plugin_disabled`。
#[tokio::test]
async fn unmounted_plan_ops_emit_plugin_disabled_error() {
    let registry = Arc::new(ModelRegistry::new());
    let stub = Arc::new(RecordingStub::new(vec![]));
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
    let cfg = AgentConfig::new("stub/m1", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    let thread = Arc::new(AgentThread::new(cfg, registry, tools, None, None));

    for op in [
        Op::EnterPlanMode {
            task: "demo".into(),
        },
        Op::ExitPlanMode,
        Op::PlanApproval {
            id: "00000000-0000-0000-0000-000000000000".into(),
            choice: PlanApprovalChoice::ManualApprove,
        },
    ] {
        let mut handle = thread.submit(op_sub("op-1", op)).await;
        let ev = timeout(Duration::from_secs(2), handle.next())
            .await
            .expect("error event arrives")
            .expect("channel open");
        assert!(
            matches!(&ev.msg, EventMsg::Error(e) if e.code == "plugin_disabled"),
            "got {:?}",
            ev.msg
        );
    }
}
