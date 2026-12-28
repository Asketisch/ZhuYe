//! 会话 c77e74bb 复现与修复回归测试：
//! 1. 单凭据且无 fallback 遇到混合 SSE 中断 / 5xx / Overloaded 时，跑满 `max_attempts` (10)
//!    不提前 `ALL_CREDENTIALS_EXHAUSTED`，并在 telemetry 与 `RolloutRecord::InputDisposition`
//!    中留存完整 `tried` 诊断上下文；若第 10 次前恢复则正常完成回合。
//! 2. `429 RateLimited` 仍按原语义立即冷却并以 `ALL_CREDENTIALS_EXHAUSTED` 收尾。
//! 3. 回合因凭据/重试耗尽失败后，已完成的后台任务不再立即自动触发 0ms 幽灵续跑；
//!    直到用户下次发起新输入时才恢复投递该后台任务结果。

use std::collections::VecDeque;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt, stream};
use parking_lot::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use zhuye_compact::{Compactor, CompactorConfig, Summarizer, SummarizerError};
use zhuye_core::background_tasks::{BackgroundCommand, BackgroundTaskStatus, spawn_command};
use zhuye_core::config::M4Deps;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatMessage, ChatRequest, CredentialPool, LlmError, ModelClient,
    ModelRegistry, PoolEntry, RoutingPolicy,
};
use zhuye_memory::{FileMemoryStore, MemoryStore};
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::{
    EventMsg, Op, RolloutError, RolloutRecord, RolloutRecorder, SessionInfo, Submission, ThreadId,
    TurnId, TurnStatus, UserInputItem,
};
use zhuye_tools::ToolRegistry;

/// 每次 `stream()` 返回一段脚本：同步错误、流中途错误或完整事件序列，并记录收到的请求。
enum CallOutcome {
    SyncErr(LlmError),
    MidStreamErr {
        head: Vec<ChatEvent>,
        err: LlmError,
    },
    /// 流在建流成功后挂起直到取消。
    PendingUntilCancel,
    OkEvents(Vec<ChatEvent>),
}

struct ScriptedRetryClient {
    outcomes: Mutex<VecDeque<CallOutcome>>,
    requests: Mutex<Vec<ChatRequest>>,
    calls: Mutex<u32>,
}

impl ScriptedRetryClient {
    fn new(outcomes: Vec<CallOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.into()),
            requests: Mutex::new(Vec::new()),
            calls: Mutex::new(0),
        }
    }

    fn call_count(&self) -> u32 {
        *self.calls.lock()
    }

    fn captured_requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().clone()
    }

    fn push_outcome(&self, outcome: CallOutcome) {
        self.outcomes.lock().push_back(outcome);
    }
}

#[async_trait]
impl ModelClient for ScriptedRetryClient {
    fn name(&self) -> &str {
        "stub"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    async fn stream(
        &self,
        request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        *self.calls.lock() += 1;
        self.requests.lock().push(request);
        let outcome =
            self.outcomes.lock().pop_front().unwrap_or_else(|| {
                CallOutcome::SyncErr(LlmError::Internal("script exhausted".into()))
            });
        match outcome {
            CallOutcome::SyncErr(e) => Err(e),
            CallOutcome::MidStreamErr { head, err } => {
                let s = stream::iter(head.into_iter().map(Ok)).chain(stream::iter([Err(err)]));
                Ok(Box::pin(s))
            }
            CallOutcome::PendingUntilCancel => Ok(Box::pin(futures::stream::pending())),
            CallOutcome::OkEvents(evs) => Ok(Box::pin(stream::iter(evs.into_iter().map(Ok)))),
        }
    }
}

fn ok_text_events(text: &str) -> Vec<ChatEvent> {
    vec![
        ChatEvent::MessageStart {
            id: "msg-ok".into(),
            model: "stub-m1".into(),
        },
        ChatEvent::ContentDelta(text.into()),
        ChatEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 0,
            cache_write_tokens: 0,
        },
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

#[derive(Debug, Default)]
struct MemRecorder(Mutex<Vec<RolloutRecord>>);

impl MemRecorder {
    fn records(&self) -> Vec<RolloutRecord> {
        self.0.lock().clone()
    }
}

#[async_trait]
impl RolloutRecorder for MemRecorder {
    async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError> {
        self.0.lock().push(r);
        Ok(())
    }

    async fn replay(&self, _session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        Ok(self.0.lock().clone())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        Ok(Vec::new())
    }

    async fn truncate_after(&self, _to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError> {
        Ok(0)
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

fn make_m4_with_recorder(recorder: Arc<dyn RolloutRecorder>, tmp: &Path) -> M4Deps {
    let memory: Arc<dyn MemoryStore> = Arc::new(FileMemoryStore::new(tmp, tmp));
    let compactor = Arc::new(Compactor::new(
        CompactorConfig {
            summarize_after: false,
            ..Default::default()
        },
        Arc::new(NoopSummarizer),
    ));
    M4Deps {
        compactor,
        memory,
        skills: Arc::new(zhuye_skills::SkillsCatalog::new()),
        prompt_builder: Arc::new(Mutex::new(PromptBuilder::new())),
        active_agent_def: Arc::new(Default::default()),
        recorder: Some(recorder),
        note_store: Arc::new(zhuye_notes::InMemoryNoteStore::new()),
        file_recovery: Arc::new(zhuye_recovery::ActiveFileRecovery::new(Arc::from(
            tmp.to_path_buf(),
        ))),
        subagent_registry: zhuye_recovery::SubagentRegistry::shared(),
        prompt_dirs: Vec::new(),
        skill_dirs: Vec::new(),
        bundled_skills: false,
        persona_enabled: false,
        persona_paths: Vec::new(),
        preferences_path: None,
    }
}

fn single_cred_registry(client: Arc<dyn ModelClient>) -> Arc<ModelRegistry> {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client,
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    registry
}

/// 场景 1：单凭据无 fallback 时遭遇 SSE 中断 + 502/504 + Overloaded，
/// 应跑满默认 `max_attempts = 10`（不提前 ALL_CREDENTIALS_EXHAUSTED），
/// 且把真实终态错误码与 `[tried: ...]` 写入 InputDisposition.reason 和 telemetry。
#[tokio::test]
async fn single_cred_mixed_server_errors_burn_all_10_attempts_and_log_tried() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let session_id = ThreadId::new();
    let recorder = Arc::new(MemRecorder::default());
    let telemetry = zhuye_telemetry::TelemetrySink::new(tmp.path(), session_id.to_string());

    let client = Arc::new(ScriptedRetryClient::new(vec![
        CallOutcome::MidStreamErr {
            head: vec![ChatEvent::ThinkingDelta("thinking...".into())],
            err: LlmError::SseParse("unexpected EOF".into()),
        },
        CallOutcome::MidStreamErr {
            head: vec![ChatEvent::ThinkingDelta("retry thinking".into())],
            err: LlmError::SseParse("stream truncated".into()),
        },
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "gateway timeout".into(),
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 502,
            message: "bad gateway".into(),
        }),
        CallOutcome::MidStreamErr {
            head: vec![ChatEvent::MessageStart {
                id: "m-half".into(),
                model: "stub-m1".into(),
            }],
            err: LlmError::Provider {
                status: 503,
                message: "upstream unavailable".into(),
            },
        },
        CallOutcome::SyncErr(LlmError::Overloaded {
            retry_after_ms: 500,
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "timeout 7".into(),
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 500,
            message: "internal 8".into(),
        }),
        CallOutcome::SyncErr(LlmError::SseParse("eof 9".into())),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "timeout 10".into(),
        }),
    ]));

    let cfg = AgentConfig::new("stub/m1", tmp.path())
        .with_retry_backoff_cap_ms(0)
        .with_session_id(session_id)
        .with_telemetry(Some(telemetry))
        .with_m4(make_m4_with_recorder(recorder.clone(), tmp.path()));
    let thread = AgentThread::new(
        cfg,
        single_cred_registry(client.clone()),
        Arc::new(ToolRegistry::default()),
        None,
        None,
    );
    let mut handle = thread.submit(user_sub("t-10", "run")).await;

    let mut error_codes = Vec::new();
    while let Some(ev) = handle.next().await {
        if let EventMsg::Error(e) = ev.msg {
            error_codes.push(e.code);
        }
    }

    assert_eq!(
        client.call_count(),
        10,
        "单凭据 5xx/SSE/Overloaded 必须跑满默认 10 次重试"
    );
    assert!(
        !error_codes.iter().any(|c| c == "ALL_CREDENTIALS_EXHAUSTED"),
        "不应在首次 5xx 时提前 ALL_CREDENTIALS_EXHAUSTED: {error_codes:?}"
    );
    assert_eq!(error_codes.last().map(String::as_str), Some("MAX_ATTEMPTS"));

    // 校验 InputDisposition.reason 留存完整错误码与 tried 上下文（修复 take() 置空丢失）。
    // persist_rollout_best_effort 为异步 spawn，让出几个调度片等待落盘完成。
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let disp_reasons: Vec<String> = recorder
        .records()
        .into_iter()
        .filter_map(|r| match r {
            RolloutRecord::InputDisposition {
                disposition,
                reason,
                ..
            } if disposition == "failed" => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(disp_reasons.len(), 1, "应记录一条 failed disposition");
    assert!(
        disp_reasons[0].starts_with("error:MAX_ATTEMPTS:"),
        "reason 应含精确错误码而非笼统 error: {}",
        disp_reasons[0]
    );
    assert!(
        disp_reasons[0].contains("[tried:"),
        "reason 应保留 tried 凭据链路: {}",
        disp_reasons[0]
    );

    // 校验 telemetry model-io 失败记录里保存了 tried 明细。
    let mio_path = tmp
        .path()
        .join("model-io")
        .join(format!("model-io-sess_{session_id}.jsonl"));
    let mio_raw = std::fs::read_to_string(&mio_path).expect("读取 model-io jsonl");
    assert!(
        mio_raw.contains("sse_parse") && mio_raw.contains("provider_5xx"),
        "telemetry 失败记录应留存各次尝试的 outcome: {mio_raw}"
    );
}

/// 场景 2：前 9 次连续 504/SSE 超时失败，第 10 次恢复时必须顺利完成回合。
#[tokio::test]
async fn single_cred_recovers_on_10th_attempt_after_9_timeouts() {
    let client = Arc::new(ScriptedRetryClient::new(vec![
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "t1".into(),
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "t2".into(),
        }),
        CallOutcome::SyncErr(LlmError::SseParse("t3".into())),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 502,
            message: "t4".into(),
        }),
        CallOutcome::SyncErr(LlmError::Overloaded {
            retry_after_ms: 500,
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "t6".into(),
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "t7".into(),
        }),
        CallOutcome::SyncErr(LlmError::Provider {
            status: 504,
            message: "t8".into(),
        }),
        CallOutcome::SyncErr(LlmError::SseParse("t9".into())),
        CallOutcome::OkEvents(ok_text_events("recovered on attempt 10")),
    ]));
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_retry_backoff_cap_ms(0);
    let thread = AgentThread::new(
        cfg,
        single_cred_registry(client.clone()),
        Arc::new(ToolRegistry::default()),
        None,
        None,
    );
    let mut handle = thread.submit(user_sub("t-recover", "hello")).await;

    let mut final_status = None;
    let mut reply = String::new();
    while let Some(ev) = handle.next().await {
        match ev.msg {
            EventMsg::AgentMessageDelta(d) => reply.push_str(&d.delta),
            EventMsg::AgentMessage(m) => {
                if reply.is_empty() {
                    reply = m.text;
                }
            }
            EventMsg::TurnComplete(tc) => final_status = Some(tc.status),
            _ => {}
        }
    }

    assert_eq!(client.call_count(), 10);
    assert_eq!(final_status, Some(TurnStatus::Success));
    assert!(reply.contains("recovered on attempt 10"), "reply={reply}");
}

/// 场景 3：单凭据遇到 429 RateLimited 仍维持原有即时冷却失败语义，不盲目重打 10 次。
#[tokio::test]
async fn single_cred_rate_limited_still_cools_down_immediately() {
    let client = Arc::new(ScriptedRetryClient::new(vec![CallOutcome::SyncErr(
        LlmError::RateLimited {
            retry_after_ms: 1_000,
        },
    )]));
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_retry_backoff_cap_ms(0);
    let thread = AgentThread::new(
        cfg,
        single_cred_registry(client.clone()),
        Arc::new(ToolRegistry::default()),
        None,
        None,
    );
    let mut handle = thread.submit(user_sub("t-429", "hi")).await;

    let mut error_codes = Vec::new();
    while let Some(ev) = handle.next().await {
        if let EventMsg::Error(e) = ev.msg {
            error_codes.push(e.code);
        }
    }

    assert_eq!(client.call_count(), 1, "429 单凭据应立即冷却不空转重试");
    assert_eq!(
        error_codes.last().map(String::as_str),
        Some("ALL_CREDENTIALS_EXHAUSTED")
    );
}

/// 场景 4：Turn 1 因凭据全部耗尽失败后，后台任务完成不再自动触发 0ms 幽灵续跑；
/// 用户主动发送 Turn 2 后，挂起/抑制期间完成的后台任务输出随 Turn 2 正常送达。
#[tokio::test]
async fn failed_turn_suppresses_auto_bg_wake_until_next_user_input() {
    let client = Arc::new(ScriptedRetryClient::new(vec![CallOutcome::SyncErr(
        LlmError::RateLimited { retry_after_ms: 1 },
    )]));
    // 用 50ms 限流冷却保证如果触发了 bg-wake，冷却过期后也会复现失败/调用；
    // 通过 suppress_auto_bg_wake 验证期间绝不自动发出 bg-wake 回合。
    let policy = RoutingPolicy {
        default_cooldown_rate_limited: Duration::from_millis(50),
        ..RoutingPolicy::default()
    };
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_policy(Arc::new(policy));
    let thread = AgentThread::new(
        cfg,
        single_cred_registry(client.clone()),
        Arc::new(ToolRegistry::default()),
        None,
        None,
    );
    thread.background_watch_policy().apply(true, true, 30_000);
    let mut sess_rx = thread.subscribe_session();

    // Turn 1 触发 ALL_CREDENTIALS_EXHAUSTED，应开启 suppress_auto_bg_wake。
    let mut h1 = thread.submit(user_sub("u1", "start")).await;
    let mut t1_err = None;
    while let Some(ev) = h1.next().await {
        if let EventMsg::Error(e) = ev.msg {
            t1_err = Some(e.code);
        }
    }
    assert_eq!(t1_err.as_deref(), Some("ALL_CREDENTIALS_EXHAUSTED"));
    assert_eq!(client.call_count(), 1);

    // 启动一个快速后台任务（耗时极短），等待其完成；
    // 此前 bug 会在其完成瞬间立即触发 bg-wake-* 并发起第 2 次 0ms 模型调用。
    let _bg_id = spawn_command(
        thread.background_tasks(),
        CancellationToken::new(),
        std::env::temp_dir(),
        BackgroundCommand {
            display: "echo bg-payload-ok".into(),
            program: "sh".into(),
            args: vec!["-c".into(), "echo bg-payload-ok".into()],
            landlock: false,
            sandbox: zhuye_sandbox::OsSandbox::passthrough(),
            seatbelt_profile: None,
            full_access_bare: false,
        },
    );

    timeout(Duration::from_secs(5), async {
        loop {
            let done = thread
                .background_tasks()
                .snapshot()
                .iter()
                .any(|t| matches!(t.status, BackgroundTaskStatus::Completed));
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("后台任务应在 5s 内完成");

    // 等待超过冷却时长(50ms) + bg watch 周期，确保未触发任何 bg-wake-* 回合。
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(5), sess_rx.recv()).await {
        if matches!(ev.msg, EventMsg::TurnStarted(_)) && ev.id.starts_with("bg-wake-") {
            panic!("失败回合后不应自动唤醒 bg-wake 回合，却收到: {ev:?}");
        }
    }
    assert_eq!(
        client.call_count(),
        1,
        "抑制期间后台任务完成后不得再次自动打模型"
    );

    // 用户发送 Turn 2 恢复会话后，完成态后台任务结果应随 Turn 2 送入模型请求。
    client.push_outcome(CallOutcome::OkEvents(ok_text_events("user resumed ok")));
    let mut h2 = thread.submit(user_sub("u2", "continue now")).await;
    let mut t2_done = false;
    while let Some(ev) = h2.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            t2_done = true;
            break;
        }
    }
    assert!(t2_done, "Turn 2 应正常完成");
    assert_eq!(client.call_count(), 2);

    let reqs = client.captured_requests();
    let second_req_text = reqs[1]
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::User(u) => Some(
                u.blocks
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_llm::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        second_req_text.contains("bg-payload-ok"),
        "用户主动续行 Turn 2 应携带此前被抑制的后台任务输出: {second_req_text}"
    );
}

/// 回归：用户中断（`Op::Interrupt`）后，已失败/完成的后台任务不得在毫秒后立即自动唤醒新回合，
/// 且中断取消不得发出 Error 事件。
#[tokio::test]
async fn user_interrupt_suppresses_auto_bg_wake_until_next_user_input() {
    let client = Arc::new(ScriptedRetryClient::new(vec![
        CallOutcome::PendingUntilCancel,
    ]));
    let cfg = AgentConfig::new("stub/m1", Path::new("."));
    let thread = AgentThread::new(
        cfg,
        single_cred_registry(client.clone()),
        Arc::new(ToolRegistry::default()),
        None,
        None,
    );
    thread.background_watch_policy().apply(true, true, 30_000);
    let mut sess_rx = thread.subscribe_session();

    let mut h1 = thread.submit(user_sub("u1", "start")).await;
    // 等流真正进入挂起状态再启动后台任务并发 Interrupt（模拟 7b2e059f 中后台任务先结束、随后用户打断回合）。
    timeout(Duration::from_secs(5), async {
        while client.call_count() < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("首轮请求应发出");

    let (program, args) = zhuye_sandbox::default_shell_command("echo bg-after-interrupt");
    let bg_id = spawn_command(
        thread.background_tasks(),
        CancellationToken::new(),
        std::env::temp_dir(),
        BackgroundCommand {
            display: "echo bg-after-interrupt".into(),
            program,
            args,
            landlock: false,
            sandbox: zhuye_sandbox::OsSandbox::passthrough(),
            seatbelt_profile: None,
            full_access_bare: true,
        },
    );
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(t) = thread
                .background_tasks()
                .snapshot()
                .into_iter()
                .find(|t| t.id == bg_id)
                && t.status.is_terminal()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("后台任务应在 5s 内完成");

    let _ = thread
        .submit(Submission {
            id: "int-1".into(),
            op: Op::Interrupt { child_id: None },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;

    let mut saw_error = None;
    let mut saw_aborted = false;
    while let Some(ev) = h1.next().await {
        match ev.msg {
            EventMsg::Error(e) => saw_error = Some(e),
            EventMsg::TurnAborted(_) => saw_aborted = true,
            _ => {}
        }
    }
    assert!(saw_aborted, "中断回合应以 TurnAborted 收尾");
    assert!(
        saw_error.is_none(),
        "用户中断取消不得误发 Error 事件: {saw_error:?}"
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(5), sess_rx.recv()).await {
        if matches!(ev.msg, EventMsg::TurnStarted(_)) && ev.id.starts_with("bg-wake-") {
            panic!("用户中断后不应自动唤醒 bg-wake 回合，却收到: {ev:?}");
        }
    }
    assert_eq!(
        client.call_count(),
        1,
        "用户中断后抑制期间不得被后台任务再次自动打模型"
    );

    client.push_outcome(CallOutcome::OkEvents(ok_text_events(
        "resumed after interrupt",
    )));
    let mut h2 = thread.submit(user_sub("u2", "continue")).await;
    let mut t2_done = false;
    while let Some(ev) = h2.next().await {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            t2_done = true;
            break;
        }
    }
    assert!(t2_done, "Turn 2 应正常完成");
    assert_eq!(client.call_count(), 2);
}
