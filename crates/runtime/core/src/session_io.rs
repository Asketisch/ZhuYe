//! 会话事件扇出、序号打标、最优努力落盘与权限模式变更广播原语。
//!
//! 从 `submission_loop` 抽离的底层叶子模块，供主循环与 `plan` 协调器共用，
//! 彻底消除双向依赖。

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use zhuye_protocol::{
    Event, EventMsg, PermissionMode, PermissionModeChangedEvent, RolloutRecord, RolloutRecorder,
};

/// 会话级事件扇出单调序号计数器（per-session 从 1 递增）。
///
/// 客户端据此检测跨事件流缺口（收到 `seq > last + 1` 时走 replay 重同步）；
/// graph 节点直发 per-turn channel（`seq = 0`）不参与缺口判定。
pub(crate) type SessionSeq = std::sync::atomic::AtomicU64;

/// 为事件打上单调递增值 `seq`。
pub(crate) fn stamp_session_seq(seq: &SessionSeq, ev: &Event) -> Event {
    let seq_no = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    Event {
        seq: seq_no,
        ..ev.clone()
    }
}

/// 非阻塞地向所有会话订阅者扇出事件（`try_send`）。
///
/// 慢消费或已关闭的订阅者不会阻塞主循环；通道满时丢弃高频帧。
static SUB_ID_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 会话事件广播注册表中的单个订阅条目。
#[derive(Debug, Clone)]
pub(crate) struct SessionSubEntry {
    pub id: u64,
    pub tx: mpsc::Sender<Event>,
    /// 受管订阅持有的背压丢帧计数；`None` 表示传统 `subscribe_session` 订阅者。
    pub dropped: Option<Arc<std::sync::atomic::AtomicU64>>,
}

/// 受管会话订阅产出的事件：正常会话事件或有界通道溢出丢帧通知。
#[derive(Debug, Clone)]
pub enum SessionSubscriptionEvent {
    /// 正常接收的会话级事件（已写入全局递增 `seq`）。
    Event(Box<Event>),
    /// 因消费端处理较慢、有界缓冲已满而被丢弃的事件条数。
    Lagged(u64),
}

/// 会话事件广播注册表：同时兼容传统 `mpsc::Receiver<Event>` 与带 `Drop` 自动退订/背压告警的 [`SessionSubscription`]。
#[derive(Debug, Default)]
pub(crate) struct SessionSubRegistry {
    entries: Mutex<Vec<SessionSubEntry>>,
}

impl SessionSubRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push_legacy(&self, tx: mpsc::Sender<Event>) {
        let id = SUB_ID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.entries.lock().push(SessionSubEntry {
            id,
            tx,
            dropped: None,
        });
    }

    pub(crate) fn subscribe_managed(self: &Arc<Self>, capacity: usize) -> SessionSubscription {
        let cap = capacity.max(1);
        let (tx, rx) = mpsc::channel(cap);
        let id = SUB_ID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
        self.entries.lock().push(SessionSubEntry {
            id,
            tx,
            dropped: Some(Arc::clone(&dropped)),
        });
        SessionSubscription {
            id,
            rx,
            dropped,
            registry: Arc::downgrade(self),
        }
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        self.entries.lock().retain(|e| e.id != id);
    }

    pub(crate) fn clear(&self) {
        self.entries.lock().clear();
    }

    pub(crate) fn subscriber_count(&self) -> usize {
        self.entries.lock().len()
    }

    fn send_nonblocking(&self, stamped: &Event) {
        let mut guard = self.entries.lock();
        guard.retain(|entry| match entry.tx.try_send(stamped.clone()) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(d) = &entry.dropped {
                    d.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
    }

    async fn send_reliable(&self, stamped: &Event) {
        let entries = self.entries.lock().clone();
        let mut dead_ids = Vec::new();
        for entry in entries {
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                entry.tx.send(stamped.clone()),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => dead_ids.push(entry.id),
                Err(_) => {
                    if let Some(d) = &entry.dropped {
                        d.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                }
            }
        }
        if !dead_ids.is_empty() {
            self.entries.lock().retain(|e| !dead_ids.contains(&e.id));
        }
    }
}

/// 带背压告警与 `Drop` 自动退订语义的受管会话事件订阅句柄。
#[derive(Debug)]
pub struct SessionSubscription {
    id: u64,
    rx: mpsc::Receiver<Event>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
    registry: std::sync::Weak<SessionSubRegistry>,
}

impl SessionSubscription {
    /// 读取并清零自上次消费以来因有界队列满而丢弃的事件数。
    pub fn take_lagged(&self) -> u64 {
        self.dropped.swap(0, std::sync::atomic::Ordering::AcqRel)
    }

    /// 异步接收下一条会话事件；若此前因背压发生过丢帧，优先返回 `Lagged(n)`。
    pub async fn recv(&mut self) -> Option<SessionSubscriptionEvent> {
        let lagged = self.take_lagged();
        if lagged > 0 {
            return Some(SessionSubscriptionEvent::Lagged(lagged));
        }
        match self.rx.recv().await {
            Some(ev) => Some(SessionSubscriptionEvent::Event(Box::new(ev))),
            None => {
                let lagged = self.take_lagged();
                if lagged > 0 {
                    Some(SessionSubscriptionEvent::Lagged(lagged))
                } else {
                    None
                }
            }
        }
    }

    /// 非阻塞尝试接收下一条会话事件或背压告警。
    pub fn try_recv(&mut self) -> Result<SessionSubscriptionEvent, mpsc::error::TryRecvError> {
        let lagged = self.take_lagged();
        if lagged > 0 {
            return Ok(SessionSubscriptionEvent::Lagged(lagged));
        }
        self.rx
            .try_recv()
            .map(|ev| SessionSubscriptionEvent::Event(Box::new(ev)))
    }
}

impl Drop for SessionSubscription {
    fn drop(&mut self) {
        if let Some(reg) = self.registry.upgrade() {
            reg.unsubscribe(self.id);
        }
    }
}

pub(crate) fn fan_out_session(subs: &SessionSubRegistry, seq: &SessionSeq, ev: &Event) {
    let stamped = stamp_session_seq(seq, ev);
    subs.send_nonblocking(&stamped);
}

/// 关键语义事件的可靠会话广播：与 [`fan_out_session`] 相同的全订阅者覆盖，
/// 但在通道满时等待容量（单订阅者上限 5s）而非静默丢弃。
///
/// 修复原因/依据：CI 慢管道下 turn 事件积压时，`PermissionModeChanged` / `PlanApproved` /
/// `PlanRejected` 曾被 `try_send` 静默丢弃，导致客户端权限状态漂移、审批提示条永不关闭。
pub(crate) async fn fan_out_session_reliable(
    subs: &SessionSubRegistry,
    seq: &SessionSeq,
    ev: &Event,
) {
    let stamped = stamp_session_seq(seq, ev);
    subs.send_reliable(&stamped).await;
}

/// 最优努力把一条 [`RolloutRecord`] 异步写入会话 JSONL。
///
/// 用 `tokio::spawn` 解耦，使同步调用方（如权限模式切换）与异步路径统一走同一落盘策略。
pub(crate) fn persist_rollout_best_effort<F>(recorder: Option<&Arc<dyn RolloutRecorder>>, build: F)
where
    F: FnOnce() -> RolloutRecord,
{
    if let Some(rec) = recorder.cloned() {
        let record = build();
        tokio::spawn(async move {
            if let Err(e) = rec.record(record).await {
                tracing::warn!(error = %e, "rollout: failed to persist plan/mode record");
            }
        });
    }
}

/// 将权限模式切换写入共享锁、原子失效前缀缓存、扇出会话与各在飞 turn 订阅者，并在首行
/// `SessionMeta` 已落盘的前提下异步追加 `RolloutRecord::PermissionModeChanged`。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_permission_mode_change(
    permission_mode: &Arc<parking_lot::RwLock<PermissionMode>>,
    recorder: Option<&Arc<dyn RolloutRecorder>>,
    prefix_cache: Option<&crate::prompt_cache::PromptPrefixCache>,
    to: PermissionMode,
    session_subs: &Arc<SessionSubRegistry>,
    session_seq: Arc<SessionSeq>,
    turn_subs: &Arc<Mutex<HashMap<String, mpsc::Sender<Event>>>>,
    meta_written: bool,
) {
    let from = *permission_mode.read();
    if from == to {
        return;
    }
    *permission_mode.write() = to;
    // 修复原因/依据：此前 `Auto -> Plan` 等实时模式切换未失效前缀缓存，
    // 下一请求继续复用旧模式的 `PromptSnapshotSlot` 覆盖 `## Active Mode`。
    if let Some(cache) = prefix_cache {
        cache.invalidate();
    }
    let ev = Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        EventMsg::PermissionModeChanged(PermissionModeChangedEvent { from, to }),
    );
    // 修复原因/依据：慢消费背压下 try_send 会静默丢弃权限变更导致界面与真实模式漂移，改走可靠广播。
    fan_out_session_reliable(session_subs, &session_seq, &ev).await;
    let guard = turn_subs.lock();
    for tx in guard.values() {
        let _ = tx.try_send(ev.clone());
    }
    // 修复原因/依据：`SessionMeta` 尚未落盘前不得写入该记录，否则它会占住 JSONL 物理首行，
    // 导致只认首行为 SessionMeta 的 rollout 索引丢失整个会话；首条消息前切的模式将在会话头
    // 落地时由初始模式通告补记。
    if meta_written {
        persist_rollout_best_effort(recorder, || RolloutRecord::PermissionModeChanged {
            from,
            to,
            at: chrono::Utc::now(),
        });
    }
    tracing::info!(?from, ?to, "permission mode changed");
}
