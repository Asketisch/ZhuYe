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
pub(crate) fn fan_out_session(
    subs: &Mutex<Vec<mpsc::Sender<Event>>>,
    seq: &SessionSeq,
    ev: &Event,
) {
    let stamped = stamp_session_seq(seq, ev);
    let guard = subs.lock();
    for tx in guard.iter() {
        let _ = tx.try_send(stamped.clone());
    }
}

/// 关键语义事件的可靠会话广播：与 [`fan_out_session`] 相同的全订阅者覆盖，
/// 但在通道满时等待容量（单订阅者上限 5s）而非静默丢弃。
///
/// 修复原因/依据：CI 慢管道下 turn 事件积压时，`PermissionModeChanged` / `PlanApproved` /
/// `PlanRejected` 曾被 `try_send` 静默丢弃，导致客户端权限状态漂移、审批提示条永不关闭。
pub(crate) async fn fan_out_session_reliable(
    subs: &Mutex<Vec<mpsc::Sender<Event>>>,
    seq: &SessionSeq,
    ev: &Event,
) {
    let stamped = stamp_session_seq(seq, ev);
    let senders = subs.lock().clone();
    for tx in senders {
        let payload = stamped.clone();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(payload)).await;
    }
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
pub(crate) fn apply_permission_mode_change(
    permission_mode: &Arc<parking_lot::RwLock<PermissionMode>>,
    recorder: Option<&Arc<dyn RolloutRecorder>>,
    prefix_cache: Option<&crate::prompt_cache::PromptPrefixCache>,
    to: PermissionMode,
    session_subs: &Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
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
    fan_out_session(session_subs, &session_seq, &ev);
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
