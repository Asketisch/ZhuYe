//! 单通道事件出口 `SessionEventBus`。
//!
//! 将主回合事件、`serve_session` 的 `sink`、`RemoteBridge`、配置热重载、MCP 生命周期
//! （含 `ElicitationRequest`）与 LSP 生命周期事件全部收敛到单一串行 JSONL writer：
//! - 整个进程只允许这一条写线程触碰 `std::io::stdout()`；
//! - 主事件循环永不在 `.await` 期间持有 `StdoutLock`，消除 `spawn_reload_drainer`
//!   跨线程抢锁饥饿及 `ElicitationRequest` 死锁风险；
//! - `finish()` 在返回前先排空所有已就绪事件并 `JsonlWriter::flush()`，保证短命
//!   `zhuye exec` 进程尾部流式增量不丢失。

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use zhuye_protocol::Event;
use zhuye_telemetry::ActivityLogger;

use crate::jsonl::JsonlWriter;

enum WriterMsg {
    Event(Box<Event>),
    Shutdown,
}

/// 将单条事件写入 `ActivityLogger`（若启用）及 JSONL 缓冲；写入底层流失败返回 `false`。
fn record_and_write<W: Write>(
    writer: &mut JsonlWriter<W>,
    activity: Option<&ActivityLogger>,
    ev: &Event,
) -> bool {
    if let Some(logger) = activity
        && let Some(act) = zhuye_telemetry::map_event(ev)
    {
        let _ = logger.record(act);
    }
    if let Err(e) = writer.write_event(ev) {
        tracing::warn!(error = %e, "session_event_bus: jsonl write failed; stopping writer");
        return false;
    }
    true
}

/// 进程级单一串行事件写总线。
pub(crate) struct SessionEventBus {
    event_tx: mpsc::Sender<Event>,
    stop_tx: Option<oneshot::Sender<()>>,
    done_rx: oneshot::Receiver<()>,
    forwarders: Vec<JoinHandle<()>>,
}

impl SessionEventBus {
    /// 启动独占标准输出且可选同步写 `activity.jsonl` 的串行事件总线。
    pub(crate) fn spawn_stdout_with_activity(activity: Option<Arc<ActivityLogger>>) -> Self {
        Self::spawn_with_writer_and_activity(std::io::stdout(), activity)
    }

    /// 启动写入自定义 `Write` 目标的串行事件总线（供测试隔离验证并发写入与刷新）。
    #[cfg(test)]
    pub(crate) fn spawn_with_writer<W: Write + Send + 'static>(out: W) -> Self {
        Self::spawn_with_writer_and_activity(out, None)
    }

    /// 启动写入自定义 `Write` 目标与可选 `ActivityLogger` 的串行事件总线。
    pub(crate) fn spawn_with_writer_and_activity<W: Write + Send + 'static>(
        out: W,
        activity: Option<Arc<ActivityLogger>>,
    ) -> Self {
        let (event_tx, mut event_rx) = mpsc::channel::<Event>(256);
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let (sync_tx, sync_rx) = std::sync::mpsc::channel::<WriterMsg>();

        std::thread::spawn(move || {
            let mut writer = JsonlWriter::new(out);
            let act_ref = activity.as_deref();
            'outer: while let Ok(msg) = sync_rx.recv() {
                match msg {
                    WriterMsg::Event(ev) => {
                        if !record_and_write(&mut writer, act_ref, &ev) {
                            break;
                        }
                    }
                    WriterMsg::Shutdown => {
                        let _ = writer.flush();
                        break;
                    }
                }
                // 修复原因/依据：`JsonlWriter` 对 <4KB 的流式 delta 攒批，而在长期单写线程中
                // 不会每条新建即 drop；若网关发送一条 `AgentMessageDelta` 后挂起等客户端打断，
                // 一直不 flush 会导致流式增量卡死在内存缓冲。先贪心排空当前已入队事件保留批写效率，
                // 一旦通道瞬时清空即立刻 `flush()` 推送给读端。
                loop {
                    match sync_rx.try_recv() {
                        Ok(WriterMsg::Event(ev)) => {
                            if !record_and_write(&mut writer, act_ref, &ev) {
                                break 'outer;
                            }
                        }
                        Ok(WriterMsg::Shutdown) => {
                            let _ = writer.flush();
                            break 'outer;
                        }
                        Err(_) => {
                            let _ = writer.flush();
                            break;
                        }
                    }
                }
            }
            let _ = writer.flush();
            let _ = done_tx.send(());
        });

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    maybe_ev = event_rx.recv() => {
                        match maybe_ev {
                            Some(ev) => {
                                if sync_tx.send(WriterMsg::Event(Box::new(ev))).is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = &mut stop_rx => {
                        // 超时强制收口时，先把通道内已经排队的事件冲进写线程，再通知收尾刷新。
                        while let Ok(ev) = event_rx.try_recv() {
                            if sync_tx.send(WriterMsg::Event(Box::new(ev))).is_err() {
                                break;
                            }
                        }
                        break;
                    }
                }
            }
            let _ = sync_tx.send(WriterMsg::Shutdown);
        });

        Self {
            event_tx,
            stop_tx: Some(stop_tx),
            done_rx,
            forwarders: Vec::new(),
        }
    }

    /// 克隆发送端（供 `serve_session` `sink`、主循环或多生产者注入同一出口）。
    pub(crate) fn sender(&self) -> mpsc::Sender<Event> {
        self.event_tx.clone()
    }

    /// 将辅助通道（如 `reload_rx` 承载的 `ConfigReloaded` / `ElicitationRequest`）
    /// 并发桥接到本总线的同一写队列，不另开写锁。
    pub(crate) fn forward_receiver(&mut self, mut rx: mpsc::Receiver<Event>) {
        let tx = self.event_tx.clone();
        self.forwarders.push(tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        }));
    }

    /// 向出口投递单条事件；通道关闭（例如 broken pipe）时返回 `false`。
    pub(crate) async fn send(&self, ev: Event) -> bool {
        self.event_tx.send(ev).await.is_ok()
    }

    /// 在 `timeout` 内等待仍在排空的在飞发送端投递完终态事件并退出，超时才强制截断并刷新落盘。
    pub(crate) async fn finish(mut self, timeout: Duration) {
        tokio::task::yield_now().await;
        for h in self.forwarders {
            h.abort();
        }
        drop(self.event_tx);
        // 修复原因/依据：`serve_session` 收到 `Op::Shutdown` 退出时，在飞回合转发任务仍持有
        // `sink` 副本等待送达 `TurnAborted` 与 `SubmissionClosed`；不能一进 `finish` 就发
        // `stop_tx` 强断转发环（曾导致 C3 挂起期 shutdown 丢失终态并提前关闭 stdout）。
        let done_rx = &mut self.done_rx;
        if tokio::time::timeout(timeout, done_rx).await.is_err() {
            if let Some(stop_tx) = self.stop_tx.take() {
                let _ = stop_tx.send(());
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), self.done_rx).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use zhuye_protocol::{EVENT_ID_NONE, ErrorEvent, EventMsg};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn bus_serializes_concurrent_turn_and_reload_streams_without_interleaving() {
        let buf = SharedBuf::default();
        let mut bus = SessionEventBus::spawn_with_writer(buf.clone());

        let (reload_tx, reload_rx) = mpsc::channel::<Event>(32);
        bus.forward_receiver(reload_rx);

        // 在模拟阻塞场景下并发向同一总线写入 20 条热重载事件 + 20 条主回合 delta，
        // 不持有 stdout 锁，也不允许 JSON 行交错或丢事件。
        let p1 = tokio::spawn(async move {
            for i in 0..20 {
                let ev = Event::new(
                    EVENT_ID_NONE,
                    EventMsg::Error(ErrorEvent {
                        code: "reload".into(),
                        message: format!("reload-{i}"),
                        details: None,
                    }),
                );
                reload_tx.send(ev).await.unwrap();
            }
        });

        let main_tx = bus.sender();
        let p2 = tokio::spawn(async move {
            for i in 0..20 {
                let ev = Event::new(
                    format!("turn-{i}"),
                    EventMsg::AgentMessageDelta(zhuye_protocol::AgentMessageDelta {
                        delta: format!("chunk-{i}"),
                    }),
                );
                main_tx.send(ev).await.unwrap();
            }
        });

        p1.await.unwrap();
        p2.await.unwrap();
        bus.finish(Duration::from_secs(2)).await;

        let raw = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(
            lines.len(),
            40,
            "40 条事件（含尾部攒批 delta）应全部 flush 落盘"
        );
        for line in lines {
            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("每行都必须是完整未交错的合法 JSON");
            assert!(parsed.get("msg").is_some());
        }
    }
}
