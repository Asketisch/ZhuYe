//! M6.1.2 — `AgentThread::subscribe_session` 对 `SessionConfigured` 与
//! `ShutdownComplete` 的事件分发。事件仍继续到达每 turn channel;
//! session 订阅者是给不愿把生命周期事件绑到具体提交的 TUI 消费者
//! 提供的额外 sink。

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, stream};
use parking_lot::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::{
    Capabilities, ChatEvent, ChatRequest, CredentialPool, LlmError, ModelClient, ModelRegistry,
    PoolEntry,
};
use zhuye_protocol::{EventMsg, Op, Submission, UserInputItem};
use zhuye_tools::ToolRegistry;

struct StubClient {
    events: Mutex<Vec<ChatEvent>>,
}

impl StubClient {
    fn new(events: Vec<ChatEvent>) -> Self {
        Self {
            events: Mutex::new(events),
        }
    }
}

#[async_trait]
impl ModelClient for StubClient {
    fn name(&self) -> &str {
        "stub"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn stream(
        &self,
        _request: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        let events = self.events.lock().clone();
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn build_thread(registry: Arc<ModelRegistry>) -> AgentThread {
    let cfg = AgentConfig::new("stub/m1", Path::new("."));
    let tools = Arc::new(ToolRegistry::default());
    AgentThread::new(cfg, registry, tools, None, None)
}

fn user_input_sub(id: &str, text: &str) -> Submission {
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

fn shutdown_sub(id: &str) -> Submission {
    Submission {
        id: id.into(),
        op: Op::Shutdown,
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: None,
    }
}

#[tokio::test]
async fn subscribe_session_receives_session_configured() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("hi".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    let mut session_rx = thread.subscribe_session();
    let _handle = thread.submit(user_input_sub("s1", "hi")).await;

    // SessionConfigured 必须送达 session 订阅者,即使它也会进入 per-turn 通道。
    let ev = timeout(Duration::from_secs(2), session_rx.recv())
        .await
        .expect("session event arrived within 2s")
        .expect("session channel still open");
    assert!(
        matches!(ev.msg, EventMsg::SessionConfigured(_)),
        "got {:?}",
        ev.msg
    );
}

#[tokio::test]
async fn subscribe_session_receives_shutdown_complete() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    let mut session_rx = thread.subscribe_session();
    let _handle = thread.submit(shutdown_sub("s-shut")).await;

    let ev = timeout(Duration::from_secs(2), session_rx.recv())
        .await
        .expect("shutdown event arrived")
        .expect("channel open");
    assert!(
        matches!(ev.msg, EventMsg::ShutdownComplete),
        "got {:?}",
        ev.msg
    );
}

#[tokio::test]
async fn multiple_subscribers_each_get_the_event() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    let mut a = thread.subscribe_session();
    let mut b = thread.subscribe_session();
    let _handle = thread.submit(user_input_sub("s2", "hi")).await;

    let ev_a = timeout(Duration::from_secs(2), a.recv())
        .await
        .unwrap()
        .unwrap();
    let ev_b = timeout(Duration::from_secs(2), b.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev_a.msg, EventMsg::SessionConfigured(_)));
    assert!(matches!(ev_b.msg, EventMsg::SessionConfigured(_)));
}

#[tokio::test]
async fn session_configured_emitted_only_once_per_thread() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    let mut session_rx = thread.subscribe_session();
    let _h1 = thread.submit(user_input_sub("t1", "hi")).await;
    let _h2 = thread.submit(user_input_sub("t2", "hi again")).await;

    // 第一个事件必须是 SessionConfigured。
    let ev1 = timeout(Duration::from_secs(2), session_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev1.msg, EventMsg::SessionConfigured(_)));

    // 第二次提交不再产生 SessionConfigured。
    let next = timeout(Duration::from_millis(300), session_rx.recv()).await;
    match next {
        Err(_) => {} // timeout — expected: nothing else session-level
        Ok(Some(ev)) => assert!(
            !matches!(ev.msg, EventMsg::SessionConfigured(_)),
            "second SessionConfigured leaked: {:?}",
            ev.msg
        ),
        Ok(None) => {} // channel closed — also acceptable
    }
}

/// v1.x:`.with_session_id(sid)` 预分配 id 时,SessionConfigured 携带的
/// session_id 必须与之一致(而非 `new()` 内部的随机 id)—— GUI 按路由 id
/// 预分配 session,依赖事件 id == recorder 文件名 == SessionMeta 三者一致。
#[tokio::test]
async fn session_configured_reports_preallocated_session_id() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("hi".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let sid = zhuye_protocol::ThreadId::new();
    let cfg = AgentConfig::new("stub/m1", Path::new(".")).with_session_id(sid);
    let tools = Arc::new(ToolRegistry::default());
    let thread = AgentThread::new(cfg, registry, tools, None, None);

    let mut session_rx = thread.subscribe_session();
    let _handle = thread.submit(user_input_sub("s-pre", "hi")).await;

    let ev = timeout(Duration::from_secs(2), session_rx.recv())
        .await
        .expect("session event arrived within 2s")
        .expect("session channel still open");
    match ev.msg {
        EventMsg::SessionConfigured(sc) => assert_eq!(
            sc.session_id, sid,
            "SessionConfigured 必须回显预分配的 session_id"
        ),
        other => panic!("expected SessionConfigured, got {other:?}"),
    }
}

// ── v1.12:会话扇出序号(Event.seq)+ 挂起交互查询 ────────────────────

/// 会话扇出出口统一赋号:session 流上所有带 seq 的事件严格按 1,2,3…
/// 单调递增(同 loop 内无缺口);per-turn 专属流事件 seq = 0,不参与判定。
#[tokio::test]
async fn session_stream_events_have_monotonic_seq() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("hi".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    let mut session_rx = thread.subscribe_session();
    let _handle = thread.submit(user_input_sub("s-seq", "hi")).await;
    // 首条提交触发 SessionConfigured,Shutdown 后再收终态。
    let _ = thread.submit(shutdown_sub("s-seq-shut")).await;

    let (stamped_seen, saw_shutdown_complete) =
        drain_session_stream_asserting_monotonic_seq(&mut session_rx).await;
    assert!(
        saw_shutdown_complete,
        "必须在死线内等到 ShutdownComplete(赋号事件数 {stamped_seen})"
    );
    assert!(
        stamped_seen >= 2,
        "至少应收到 SessionConfigured 与 ShutdownComplete 两条赋号事件,实际 {stamped_seen}"
    );
}

/// 在宽裕死线内持续接收 session 流事件,断言 `seq` 严格 +1 单调,
/// 返回 `(赋号事件数, 是否见到 ShutdownComplete)`。
///
/// 修复原因/依据:此前的循环把单次 300ms 接收超时当作「流已空」直接
/// `break` —— 慢机上 `SessionConfigured` 与下一条赋号事件之间只要出现一次
/// 超过 300ms 的空档(首轮提示词装配、模型调用准备都可能),循环就提前退出,
/// 随即因「至少两条赋号事件」断言失败。接收超时只说明「此刻没有新事件」,
/// 是否终态只能由 `ShutdownComplete`、流关闭或总死线判定;总死线按慢机
/// 余量放宽到 30s,快机命中 `ShutdownComplete` 即返回,不拖慢测试。
async fn drain_session_stream_asserting_monotonic_seq(
    session_rx: &mut tokio::sync::mpsc::Receiver<zhuye_protocol::Event>,
) -> (usize, bool) {
    let mut last_seq = 0u64;
    let mut stamped_seen = 0usize;
    let mut saw_shutdown_complete = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !saw_shutdown_complete && std::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(300), session_rx.recv()).await {
            Ok(Some(ev)) => {
                if ev.seq > 0 {
                    assert_eq!(
                        ev.seq,
                        last_seq + 1,
                        "session 流 seq 必须严格 +1 单调,got {last_seq} → {}",
                        ev.seq
                    );
                    last_seq = ev.seq;
                    stamped_seen += 1;
                } else {
                    panic!("session 流事件不允许 seq = 0(必须由扇出出口赋号)");
                }
                if matches!(ev.msg, EventMsg::ShutdownComplete) {
                    saw_shutdown_complete = true;
                }
            }
            Ok(None) => break,
            // 单次接收超时不是终态:继续等到 ShutdownComplete 或总死线。
            Err(_) => continue,
        }
    }
    (stamped_seen, saw_shutdown_complete)
}

/// 回归:两条赋号事件之间出现 >300ms 空档时,单调序号校验不得提前退出。
///
/// 修复原因/依据:原循环把单次接收超时当作流结束,慢机上偶发在只收到
/// `SessionConfigured` 一条时就退出并断言失败(下游记为抖动用例)。这里
/// 让 `Shutdown` 延迟 450ms 提交,在校验循环运行期间确定性地制造空档,
/// 不依赖机器快慢。
#[tokio::test]
async fn session_stream_seq_check_tolerates_gap_between_events() {
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = Arc::new(build_thread(registry));

    let mut session_rx = thread.subscribe_session();
    let _handle = thread.submit(user_input_sub("s-seq-gap", "hi")).await;
    let delayed_shutdown = tokio::spawn({
        let thread = Arc::clone(&thread);
        async move {
            tokio::time::sleep(Duration::from_millis(450)).await;
            let _ = thread.submit(shutdown_sub("s-seq-gap-shut")).await;
        }
    });

    let (stamped_seen, saw_shutdown_complete) =
        drain_session_stream_asserting_monotonic_seq(&mut session_rx).await;
    delayed_shutdown.await.expect("延迟提交任务不应 panic");
    assert!(
        saw_shutdown_complete,
        "事件间存在 >300ms 空档时仍必须等到 ShutdownComplete(赋号事件数 {stamped_seen})"
    );
    // session 流上带序号的是生命周期事件(SessionConfigured / ShutdownComplete),
    // 模型增量走 per-turn 通道(seq = 0);旧逻辑在空档后只剩第一条。
    assert!(
        stamped_seen >= 2,
        "空档之后仍须收到 ShutdownComplete 这第二条赋号事件,实际 {stamped_seen}"
    );
}

/// 挂起交互查询面:注册表随 gate 注册而可见、随进程存活而权威。
/// 本测试验证空会话快照为空(不依赖审批流程;注册→可见的完整闭环由
/// tools 的 approval 测试覆盖)。
#[tokio::test]
async fn pending_interactions_empty_on_fresh_thread() {
    let registry = Arc::new(ModelRegistry::new());
    let thread = build_thread(registry);
    assert!(
        thread.pending_interactions().is_empty(),
        "新会话必须无挂起交互"
    );
}

#[tokio::test]
async fn managed_subscription_drops_unsubscribes_and_detects_lagged() {
    use zhuye_core::SessionSubscriptionEvent;
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("ok".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let thread = build_thread(registry);

    // 1. 验证 Drop 自动退订：订阅并 drop 后计数立即回零。
    let ephemeral = thread.subscribe_session_managed(4);
    assert_eq!(thread.session_subscriber_count(), 1);
    drop(ephemeral);
    assert_eq!(
        thread.session_subscriber_count(),
        0,
        "SessionSubscription 释放后必须立即从注册表摘除"
    );

    // 2. 验证有界背压 Lagged(n) 精确计数：容量为 2 时灌入 5 条事件，必报 Lagged(3) 且保留前 2 条。
    let mut bounded = thread.subscribe_session_managed(2);
    let tx = thread.session_event_sender();
    for idx in 0..5u64 {
        tx.send(zhuye_protocol::Event::new(
            format!("bg-{idx}"),
            EventMsg::ShutdownComplete,
        ))
        .await
        .unwrap();
    }
    // 给后台转发器极短暂机会写满并触发 Overflow。
    tokio::time::sleep(Duration::from_millis(40)).await;
    let first = timeout(Duration::from_secs(1), bounded.recv())
        .await
        .expect("recv first")
        .expect("not closed");
    match first {
        SessionSubscriptionEvent::Lagged(dropped) => {
            assert_eq!(dropped, 3, "容量 2 写入 5 条应精确丢弃 3 条");
        }
        other => panic!("期望首条报告背压 Lagged(3)，实际收到 {other:?}"),
    }
    let second = timeout(Duration::from_secs(1), bounded.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(second, SessionSubscriptionEvent::Event(_)));
    drop(bounded);
    assert_eq!(thread.session_subscriber_count(), 0);
}

#[derive(Debug, Default)]
struct FlushingSpyRecorder {
    flushed: std::sync::atomic::AtomicBool,
    records: Mutex<Vec<zhuye_protocol::RolloutRecord>>,
}

#[async_trait]
impl zhuye_protocol::RolloutRecorder for FlushingSpyRecorder {
    async fn record(
        &self,
        r: zhuye_protocol::RolloutRecord,
    ) -> Result<(), zhuye_protocol::RolloutError> {
        self.records.lock().push(r);
        Ok(())
    }

    async fn replay(
        &self,
        _session_id: zhuye_protocol::ThreadId,
    ) -> Result<Vec<zhuye_protocol::RolloutRecord>, zhuye_protocol::RolloutError> {
        Ok(self.records.lock().clone())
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

    async fn flush(&self) -> Result<(), zhuye_protocol::RolloutError> {
        self.flushed
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

#[tokio::test]
async fn shutdown_and_wait_flushes_recorder_and_cancels_subagents() {
    use zhuye_core::{SessionSubscriptionEvent, SubagentRuntimeRegistry};

    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let spy = Arc::new(FlushingSpyRecorder::default());
    let subagent_reg = Arc::new(SubagentRuntimeRegistry::new());
    let slot = subagent_reg.register("child-1", "explorer", CancellationToken::new());

    let mut m4 = zhuye_core::config::default_m4_deps("stub");
    m4.recorder = Some(spy.clone());
    let mut cfg = AgentConfig::new("stub/m1", Path::new(".")).with_m4(m4);
    cfg.subagent_runtime = Some(subagent_reg.clone());

    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);
    let mut sub = thread.subscribe_session_managed(8);

    assert!(slot.is_running());
    let converged = thread.shutdown_and_wait(Duration::from_secs(3)).await;
    assert!(converged, "shutdown_and_wait 应在超时前完成收敛");
    assert!(
        spy.flushed.load(std::sync::atomic::Ordering::Acquire),
        "关机收敛前必须调用 RolloutRecorder::flush()"
    );
    assert!(
        !slot.is_running() && slot.cancel_token().is_cancelled(),
        "关机收敛必须取消所有在飞子代理"
    );

    // 订阅端必须收到 ShutdownComplete，随后流闭合返回 None。
    let mut saw_shutdown = false;
    while let Some(item) = timeout(Duration::from_secs(1), sub.recv()).await.unwrap() {
        if let SessionSubscriptionEvent::Event(ev) = item
            && matches!(ev.msg, EventMsg::ShutdownComplete)
        {
            saw_shutdown = true;
        }
    }
    assert!(saw_shutdown, "订阅端应在 EOF 前收到 ShutdownComplete");
}

#[tokio::test]
async fn protocol_v1_session_configured_hook_lifecycle_rename_and_pending_query() {
    use zhuye_hooks::{Hook, HookDecision, HookEngine, HookError, HookEvent, HookEventKind};
    use zhuye_protocol::{
        InteractionKind, PendingInteraction, RolloutRecorder, SessionTitleSource,
    };

    struct CountingHook;
    #[async_trait]
    impl Hook for CountingHook {
        fn name(&self) -> &str {
            "test-observer-hook"
        }
        fn events(&self) -> &[HookEventKind] {
            &[HookEventKind::SessionStart]
        }
        async fn handle(&self, _event: &HookEvent) -> Result<HookDecision, HookError> {
            Ok(HookDecision::Allow)
        }
    }

    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m1".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("done".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let spy = Arc::new(FlushingSpyRecorder::default());
    let mut m4 = zhuye_core::config::default_m4_deps("stub");
    m4.recorder = Some(spy.clone());
    let sid = zhuye_protocol::ThreadId::new();
    let cfg = AgentConfig::new("stub/m1", Path::new("."))
        .with_session_id(sid)
        .with_m4(m4);
    let pending_reg = cfg.approval_context.pending.clone();
    let engine = Arc::new(HookEngine::new());
    engine.register(CountingHook);

    let thread = AgentThread::new(
        cfg,
        registry,
        Arc::new(ToolRegistry::default()),
        None,
        Some(engine),
    );
    let mut sub = thread.subscribe_session_managed(64);

    // 1. RenameSession 发生在首条 UserInput 之前：仍须先写 SessionMeta，再写 SessionTitle。
    let mut rename_handle = thread
        .submit(Submission {
            id: "ren-1".into(),
            op: Op::RenameSession {
                title: "  架构升级方案  ".into(),
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let mut saw_renamed = false;
    while let Some(ev) = timeout(Duration::from_secs(2), rename_handle.next())
        .await
        .unwrap()
    {
        if let EventMsg::SessionTitleUpdated(e) = ev.msg {
            assert_eq!(e.session_id, sid);
            assert_eq!(e.title, "架构升级方案");
            assert_eq!(e.source, SessionTitleSource::User);
            saw_renamed = true;
            break;
        }
    }
    assert!(saw_renamed, "RenameSession 必须产出 SessionTitleUpdated");

    let records = spy.replay(sid).await.unwrap();
    assert!(
        matches!(
            records.first(),
            Some(zhuye_protocol::RolloutRecord::SessionMeta { .. })
        ),
        "RenameSession 若触发持久化，首行必须是 SessionMeta"
    );
    assert!(
        records.iter().any(|r| matches!(
            r,
            zhuye_protocol::RolloutRecord::SessionTitle { title, source: SessionTitleSource::User, .. }
            if title == "架构升级方案"
        )),
        "RenameSession 必须持久化 RolloutRecord::SessionTitle"
    );

    // 2. QueryPendingInteractions 在存在挂起条目时必须如实回显快照。
    zhuye_tools::approval::pending_register(
        &pending_reg,
        PendingInteraction {
            request_id: "req-42".into(),
            kind: InteractionKind::Tool {
                tool_name: "bash".into(),
            },
            summary: "echo hi".into(),
            created_at_ms: 1234,
            expires_at_ms: None,
            payload: serde_json::json!({"cmd": "echo hi"}),
        },
    );
    let mut query_handle = thread
        .submit(Submission {
            id: "qry-1".into(),
            op: Op::QueryPendingInteractions,
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let mut saw_pending = false;
    while let Some(ev) = timeout(Duration::from_secs(2), query_handle.next())
        .await
        .unwrap()
    {
        if let EventMsg::PendingInteractions(p) = ev.msg {
            assert_eq!(p.session_id, sid);
            assert_eq!(p.interactions.len(), 1);
            assert_eq!(p.interactions[0].request_id, "req-42");
            saw_pending = true;
            break;
        }
    }
    assert!(saw_pending, "QueryPendingInteractions 必须回传活跃交互快照");

    // 3. Running a turn fires SessionStart hook -> HookStarted & HookFinished; SessionConfigured declares PROTOCOL_VERSION.
    let mut turn_handle = thread.submit(user_input_sub("t-1", "hi")).await;
    while let Some(ev) = timeout(Duration::from_secs(2), turn_handle.next())
        .await
        .unwrap()
    {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    assert!(thread.shutdown_and_wait(Duration::from_secs(2)).await);

    let mut saw_proto_v1 = false;
    let mut saw_hook_start = false;
    let mut saw_hook_finish = false;
    while let Some(item) = timeout(Duration::from_secs(2), sub.recv()).await.unwrap() {
        if let zhuye_core::SessionSubscriptionEvent::Event(ev) = item {
            match ev.msg {
                EventMsg::SessionConfigured(sc) => {
                    assert_eq!(sc.protocol_version, zhuye_protocol::PROTOCOL_VERSION);
                    assert!(sc.capabilities.iter().any(|c| c == "hook_lifecycle"));
                    saw_proto_v1 = true;
                }
                EventMsg::HookStarted(h) if h.hook_name == "test-observer-hook" => {
                    saw_hook_start = true;
                }
                EventMsg::HookFinished(h)
                    if h.hook_name == "test-observer-hook" && h.outcome == "allow" =>
                {
                    saw_hook_finish = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_proto_v1, "SessionConfigured 必须声明 PROTOCOL_VERSION");
    assert!(saw_hook_start, "激活钩子执行前必发 HookStarted");
    assert!(saw_hook_finish, "激活钩子执行后必发 HookFinished");
}

#[tokio::test]
async fn fork_at_turn_hybrid_recorder_creates_child_lineage_and_resumes() {
    use zhuye_protocol::{MessageRole, RolloutRecord, RolloutRecorder};
    use zhuye_rollout::HybridRolloutRecorder;

    let tmp = tempfile::tempdir().unwrap();
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m-fork".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("turn-reply".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let sid = zhuye_protocol::ThreadId::new();
    let hybrid = Arc::new(HybridRolloutRecorder::open(tmp.path(), sid).unwrap());
    let mut m4 = zhuye_core::config::default_m4_deps("stub");
    m4.recorder = Some(hybrid.clone());
    let cfg = AgentConfig::new("stub/m1", tmp.path())
        .with_session_id(sid)
        .with_m4(m4);

    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);

    // 运行第 1 回合，记录 turn_id
    let mut h1 = thread
        .submit(user_input_sub("t1", "first turn prompt"))
        .await;
    let mut turn1_id = None;
    while let Some(ev) = timeout(Duration::from_secs(2), h1.next()).await.unwrap() {
        if let EventMsg::TurnComplete(tc) = ev.msg {
            turn1_id = Some(tc.turn_id);
            break;
        }
    }
    let turn1_id = turn1_id.expect("turn 1 必须产出 TurnComplete");

    // 运行第 2 回合，作为分叉裁剪对比基线
    let mut h2 = thread
        .submit(user_input_sub("t2", "second turn prompt"))
        .await;
    while let Some(ev) = timeout(Duration::from_secs(2), h2.next()).await.unwrap() {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }

    // 非法 turn_id 必须返回 ErrorEvent{code: "invalid_turn_id"}
    let mut bad_fork = thread
        .submit(Submission {
            id: "fork-bad".into(),
            op: Op::ForkAtTurn {
                to_turn_id: Some("not-a-uuid".into()),
                restore_files: false,
                label: None,
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let mut saw_invalid = false;
    while let Some(ev) = timeout(Duration::from_secs(2), bad_fork.next())
        .await
        .unwrap()
    {
        if let EventMsg::Error(e) = ev.msg {
            assert_eq!(e.code, "invalid_turn_id");
            saw_invalid = true;
            break;
        }
    }
    assert!(saw_invalid, "非法 to_turn_id 必须上报 invalid_turn_id 错误");

    // 按第 1 回合分叉并命名分支
    let mut fork_handle = thread
        .submit(Submission {
            id: "fork-ok".into(),
            op: Op::ForkAtTurn {
                to_turn_id: Some(turn1_id.to_string()),
                restore_files: false,
                label: Some("exp-branch".into()),
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;

    let mut forked_ev = None;
    while let Some(ev) = timeout(Duration::from_secs(2), fork_handle.next())
        .await
        .unwrap()
    {
        if let EventMsg::SessionForked(sf) = ev.msg {
            forked_ev = Some(sf);
            break;
        }
    }
    let forked_ev = forked_ev.expect("ForkAtTurn 必须发出 SessionForked 事件");
    assert_eq!(forked_ev.parent_session_id, sid);
    assert_eq!(
        forked_ev.fork_turn_id.as_deref(),
        Some(turn1_id.to_string().as_str())
    );
    assert_eq!(forked_ev.branch_name.as_deref(), Some("exp-branch"));
    assert_eq!(forked_ev.restored_files, 0);

    assert!(thread.shutdown_and_wait(Duration::from_secs(2)).await);

    // 验证 Hybrid 后端已写 rollout.db 与 JSONL 镜像，且子会话仅含第 1 回合历史
    assert!(tmp.path().join("rollout.db").is_file());
    let child_records = hybrid.replay(forked_ev.child_session_id).await.unwrap();
    let user_joined = child_records
        .iter()
        .filter_map(|r| match r {
            RolloutRecord::Message {
                role: MessageRole::User,
                content,
                ..
            } => Some(content.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        user_joined.contains("first turn prompt"),
        "分叉子会话应保留第 1 回合用户消息: {user_joined}"
    );
    assert!(
        !user_joined.contains("second turn prompt"),
        "分叉子会话不得包含第 2 回合（分叉点之后）的消息: {user_joined}"
    );
    assert!(
        child_records
            .iter()
            .any(|r| matches!(r, RolloutRecord::SessionForked { parent_session_id, .. } if *parent_session_id == sid)),
        "子会话必须落盘 RolloutRecord::SessionForked 血缘记录"
    );

    let sessions = hybrid.list_sessions().await.unwrap();
    assert!(sessions.iter().any(|s| s.session_id == sid));
    assert!(
        sessions
            .iter()
            .any(|s| s.session_id == forked_ev.child_session_id)
    );
}

#[tokio::test]
async fn resumes_and_resurrects_pending_interactions_and_saves_graph_checkpoints() {
    use zhuye_protocol::{
        InteractionKind, InteractionOutcome, PendingInteraction, ReviewDecision, RolloutRecord,
        RolloutRecorder, TurnId,
    };
    use zhuye_rollout::HybridRolloutRecorder;

    let tmp = tempfile::tempdir().unwrap();
    let sid = zhuye_protocol::ThreadId::new();
    let hybrid = Arc::new(HybridRolloutRecorder::open(tmp.path(), sid).unwrap());
    hybrid
        .record(RolloutRecord::session_meta(sid, "stub/m1"))
        .await
        .unwrap();
    let t0 = TurnId::new();
    hybrid
        .save_pending_interaction(
            &PendingInteraction {
                request_id: "req-expired".into(),
                kind: InteractionKind::Tool {
                    tool_name: "read".into(),
                },
                summary: "expired prompt".into(),
                created_at_ms: 1,
                expires_at_ms: Some(1),
                payload: serde_json::json!({"tool_name": "read", "args": {}}),
            },
            Some(t0),
        )
        .await
        .unwrap();
    hybrid
        .save_pending_interaction(
            &PendingInteraction {
                request_id: "req-live".into(),
                kind: InteractionKind::Tool {
                    tool_name: "bash".into(),
                },
                summary: "bash: rm -rf tmp".into(),
                created_at_ms: 9_999_999_999_000,
                expires_at_ms: None,
                payload: serde_json::json!({"tool_name": "bash", "args": {"command": "echo ok"}}),
            },
            Some(t0),
        )
        .await
        .unwrap();
    hybrid.flush().await.unwrap();

    // 模拟 `--resume`: 启动全新 AgentThread
    let registry = Arc::new(ModelRegistry::new());
    registry.register_pool(
        "stub",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(StubClient::new(vec![
                    ChatEvent::MessageStart {
                        id: "m-res".into(),
                        model: "stub-1".into(),
                    },
                    ChatEvent::ContentDelta("ok".into()),
                    ChatEvent::MessageStop,
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let mut m4 = zhuye_core::config::default_m4_deps("stub");
    m4.recorder = Some(hybrid.clone());
    let cfg = AgentConfig::new("stub/m1", tmp.path())
        .with_session_id(sid)
        .with_m4(m4);
    let session_allow = cfg.approval_context.session_allow.clone();
    let thread = AgentThread::new(cfg, registry, Arc::new(ToolRegistry::default()), None, None);
    let mut sub = thread.subscribe_session_managed(64);

    // 1. QueryPendingInteractions 触发启动与复活检查: req-expired 被清理, req-live 保留且重发 ApprovalRequest
    let mut q = thread
        .submit(Submission {
            id: "q-res".into(),
            op: Op::QueryPendingInteractions,
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let mut pending_ids = Vec::new();
    let mut saw_resurrected_approval = false;
    while let Some(ev) = timeout(Duration::from_secs(2), q.next()).await.unwrap() {
        match ev.msg {
            EventMsg::ApprovalRequest(req) if req.request_id == "req-live" => {
                saw_resurrected_approval = true;
            }
            EventMsg::PendingInteractions(p) => {
                pending_ids = p.interactions.into_iter().map(|i| i.request_id).collect();
            }
            _ => {}
        }
    }
    assert!(
        saw_resurrected_approval,
        "resume 后首事件流应重建并广播未决 ApprovalRequest"
    );
    assert_eq!(
        pending_ids,
        vec!["req-live".to_string()],
        "已过期条目应自动清理，仅保留活跃的 req-live"
    );

    // 2. 通过 Op::ToolApproval 响应复活的请求 -> 广播 InteractionResolved 并清除持久化表
    let _app = thread
        .submit(Submission {
            id: "app-res".into(),
            op: Op::ToolApproval {
                id: "req-live".into(),
                decision: ReviewDecision::ApproveForSession,
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;

    let mut saw_resolved = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(zhuye_core::SessionSubscriptionEvent::Event(ev))) =
            timeout(Duration::from_millis(300), sub.recv()).await
            && let EventMsg::InteractionResolved(ir) = ev.msg
            && ir.request_id == "req-live"
            && ir.outcome == InteractionOutcome::Answered
        {
            saw_resolved = true;
            break;
        }
    }
    assert!(saw_resolved, "响应复活交互后必须发出 InteractionResolved");
    assert!(
        session_allow.lock().contains("bash"),
        "ApproveForSession 必须恢复生效至新线程 session_allow"
    );
    assert!(
        hybrid
            .load_pending_interactions(sid)
            .await
            .unwrap()
            .is_empty(),
        "决断后 SQLite pending_interactions 必须清空"
    );

    // 3. 运行一轮 turn 验证 StateGraph 检查点落盘
    let mut t = thread.submit(user_input_sub("t-cp", "hi")).await;
    while let Some(ev) = timeout(Duration::from_secs(2), t.next()).await.unwrap() {
        if matches!(ev.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    assert!(thread.shutdown_and_wait(Duration::from_secs(2)).await);
    let cp = hybrid.load_latest_graph_checkpoint(sid).await.unwrap();
    assert!(
        cp.is_some(),
        "StateGraph 停步边界必须持久化 graph_checkpoint"
    );
}

#[tokio::test]
async fn permission_mode_changed_is_delivered_reliably_when_subscriber_full() {
    let thread = build_thread(Arc::new(ModelRegistry::new()));
    let mut bounded = thread.subscribe_session_managed(1);

    // 占满订阅者容量（1 条），制造慢消费背压。
    thread
        .session_event_sender()
        .send(zhuye_protocol::Event::new(
            "filler",
            EventMsg::ShutdownComplete,
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 提交权限模式变更（默认 Auto → Prompt）；引擎必须走可靠广播等待容量，而不是直接 try_send 丢弃。
    let mut sub = thread
        .submit(zhuye_protocol::Submission {
            id: "mode-1".into(),
            op: zhuye_protocol::Op::SetPermissionMode {
                mode: zhuye_protocol::PermissionMode::Prompt,
            },
            client_user_message_id: None,
            trace: None,
            workspace: None,
            source_command: None,
        })
        .await;
    let _ = &mut sub;

    // 稍后开始消费：先读走占槽事件，紧接着必须能收到 PermissionModeChanged。
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut saw_mode_changed = false;
    for _ in 0..8 {
        match timeout(Duration::from_secs(2), bounded.recv()).await {
            Ok(Some(zhuye_core::SessionSubscriptionEvent::Event(ev))) => {
                if matches!(
                    ev.msg,
                    EventMsg::PermissionModeChanged(ref p)
                        if p.from == zhuye_protocol::PermissionMode::Auto
                            && p.to == zhuye_protocol::PermissionMode::Prompt
                ) {
                    saw_mode_changed = true;
                    break;
                }
            }
            Ok(Some(zhuye_core::SessionSubscriptionEvent::Lagged(_))) => continue,
            _ => break,
        }
    }
    assert!(
        saw_mode_changed,
        "订阅通道满时 PermissionModeChanged 必须通过可靠广播投递，不得静默丢弃"
    );
    assert!(thread.shutdown_and_wait(Duration::from_secs(2)).await);
}
