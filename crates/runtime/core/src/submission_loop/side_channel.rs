//! Side-channel（独立并发代理）管理与事件投影辅助。

use std::sync::Arc;

use tokio::sync::mpsc;
use zhuye_protocol::{Event, EventMsg};

use super::SessionShared;
use crate::session_io::fan_out_session;

/// 启动一条独立 side-channel 代理并挂载广播转发器。
pub(super) async fn handle_start_side_channel(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    agent: String,
    prompt: String,
) {
    // 用户驱动、与主 agent 并发的独立 agent 运行。driver 未配置
    // (库路径默认)时以 Error 事件诚实应答,不静默丢弃。
    let Some(driver) = shared.cfg.side_channel_driver.as_ref() else {
        let ev = Event::new(
            sub_id,
            EventMsg::SideChannelFinished(side_channel_error_event(
                "side-channel driver not configured",
            )),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    };
    // 必须在启动前订阅,以免任务立即结束时丢失终态。
    let mut side_events = driver.registry().subscribe_events();
    let mut side_approvals = driver.subscribe_approvals();
    let mut side_interactions = driver.subscribe_interactions();
    match driver.start(&agent, &prompt) {
        Ok((id, _cancel)) => {
            let side_id = id.clone();
            tracing::info!(%id, %agent, "side-channel started");
            // 修复原因/依据:时间戳取注册表句柄的打点(`registry.start` 内唯一
            // 一次取时),与 `SideChannelStatus` 查询快照及终态事件同一时间源;
            // 此前现场另取一次 `now_ms()`,毫秒翻边时两者相差 1ms。
            let started_at_ms = driver
                .registry()
                .get(&id)
                .map_or_else(now_ms, |info| info.started_at_ms);
            let ev = Event::new(
                sub_id,
                EventMsg::SideChannelStarted(zhuye_protocol::SideChannelEvent::Started {
                    id,
                    agent_name: agent,
                    prompt,
                    started_at_ms,
                }),
            );
            shared.emit_both(turn_tx, ev).await;
            let subscribers = shared.session_subs.clone();
            // v1.12:扇出序号计数器 clone 进 side-channel 任务。
            let fanout_seq = Arc::clone(&shared.session_seq);
            let session_cancel = shared.cfg.cancel.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        approval = side_approvals.recv() => {
                            match approval {
                                Ok((id, request)) if id == side_id => {
                                    let event = Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::ApprovalRequest(request));
                                    fan_out_session(&subscribers, &fanout_seq, &event);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                _ => {}
                            }
                        }
                        interaction = side_interactions.recv() => {
                            match interaction {
                                Ok((id, msg)) if id == side_id => {
                                    let event = Event::new(zhuye_protocol::EVENT_ID_NONE, msg);
                                    fan_out_session(&subscribers, &fanout_seq, &event);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                _ => {}
                            }
                        }
                        event = side_events.recv() => {
                            use crate::side_channel::SideChannelEvent as CoreEvent;
                            let payload = match event {
                                Ok(CoreEvent::Done { id, finished_at_ms, summary }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Done { id, finished_at_ms, summary }),
                                Ok(CoreEvent::Cancelled { id, finished_at_ms }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Cancelled { id, finished_at_ms }),
                                Ok(CoreEvent::Error { id, finished_at_ms, message }) if id == side_id => Some(zhuye_protocol::SideChannelEvent::Error { id, finished_at_ms, message }),
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                _ => None,
                            };
                            if let Some(payload) = payload {
                                // 终态与交互事件走独立广播,收尾前排空已发送事件以免竞争丢失。
                                while let Ok((id, msg)) = side_interactions.try_recv() {
                                    if id == side_id {
                                        fan_out_session(&subscribers, &fanout_seq, &Event::new(zhuye_protocol::EVENT_ID_NONE, msg));
                                    }
                                }
                                while let Ok((id, request)) = side_approvals.try_recv() {
                                    if id == side_id {
                                        fan_out_session(&subscribers, &fanout_seq, &Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::ApprovalRequest(request)));
                                    }
                                }
                                let event = Event::new(zhuye_protocol::EVENT_ID_NONE, EventMsg::SideChannelFinished(payload));
                                fan_out_session(&subscribers, &fanout_seq, &event);
                                break;
                            }
                        }
                    }
                }
            });
        }
        Err(e) => {
            tracing::warn!(error = %e, "side-channel start failed");
            let ev = Event::new(
                sub_id,
                EventMsg::SideChannelFinished(side_channel_error_event(&e.to_string())),
            );
            shared.emit_both(turn_tx, ev).await;
        }
    }
}

/// 取消指定 side-channel 任务。
pub(super) fn handle_cancel_side_channel(shared: &SessionShared, id: String) {
    if let Some(driver) = shared.cfg.side_channel_driver.as_ref()
        && !driver.cancel(&id)
    {
        tracing::debug!(%id, "cancel_side_channel: unknown or terminal id (noop)");
    }
}

/// 查询当前 side-channel 任务快照。
pub(super) async fn handle_query_side_channels(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    id: Option<String>,
) {
    let channels = shared
        .cfg
        .side_channel_driver
        .as_ref()
        .map_or_else(Vec::new, |d| {
            d.list()
                .into_iter()
                .filter(|c| id.as_deref().is_none_or(|want| want == c.id))
                .map(protocol_side_channel_info)
                .collect()
        });
    let ev = Event::new(
        sub_id,
        EventMsg::SideChannelStatus(zhuye_protocol::SideChannelStatusSnapshot { channels }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// v1.x:构造 side-channel Error 事件载荷。
pub(super) fn side_channel_error_event(message: &str) -> zhuye_protocol::SideChannelEvent {
    zhuye_protocol::SideChannelEvent::Error {
        id: String::new(),
        finished_at_ms: now_ms(),
        message: message.to_string(),
    }
}

/// v1.x:core 侧 SideChannelInfo → 协议侧 SideChannelInfo。
pub(super) fn protocol_side_channel_info(
    info: crate::side_channel::SideChannelInfo,
) -> zhuye_protocol::SideChannelInfo {
    zhuye_protocol::SideChannelInfo {
        id: info.id,
        agent_name: info.agent_name,
        prompt: info.prompt,
        started_at_ms: info.started_at_ms,
        status: info.status,
        duration_ms: info.duration_ms,
    }
}

/// 当前 UNIX epoch 毫秒。
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submission_loop::test_support::new_harness;

    #[tokio::test]
    async fn start_side_channel_without_driver_emits_error_and_query_empty() {
        let (shared, _, turn_tx, mut turn_rx, _) = new_harness(".");
        handle_start_side_channel(
            &shared,
            "sub-sc".into(),
            &turn_tx,
            "reviewer".into(),
            "inspect".into(),
        )
        .await;
        let ev = turn_rx.recv().await.expect("SideChannelFinished");
        assert!(matches!(
            ev.msg,
            EventMsg::SideChannelFinished(zhuye_protocol::SideChannelEvent::Error { .. })
        ));

        handle_query_side_channels(&shared, "sub-q".into(), &turn_tx, None).await;
        let q = turn_rx.recv().await.expect("SideChannelStatus");
        assert!(matches!(
            q.msg,
            EventMsg::SideChannelStatus(s) if s.channels.is_empty()
        ));
    }

    /// 协议 `SideChannelStarted` 的时间戳必须取自注册表句柄的打点,并与查询
    /// 快照严格相等 —— 同一逻辑属性只允许一个时间源。
    ///
    /// 修复原因/依据:此前 Started 事件现场另取一次 `now_ms()`,毫秒翻边时
    /// 与注册表打点相差 1ms,下游按身份字段做严格相等断言会偶发失败。两次
    /// 取时的偏差只在翻边处出现,故循环多次以放大捕获概率。
    #[tokio::test]
    async fn started_event_timestamp_comes_from_registry_stamp() {
        use crate::side_channel::{
            SideChannelDriver, SideChannelEvent as CoreEvent, SideChannelRegistry,
        };
        use crate::submission_loop::test_support::new_harness_with;

        let registry = SideChannelRegistry::new();
        let mut reg_events = registry.subscribe_events();
        let driver = SideChannelDriver::without_factory(registry);
        let cfg =
            crate::config::AgentConfig::new("mock", ".").with_side_channel_driver(driver.clone());
        let (shared, _state, turn_tx, mut turn_rx, _sub_rx) = new_harness_with(cfg);

        for _ in 0..2000 {
            handle_start_side_channel(
                &shared,
                "sub-sc-ts".into(),
                &turn_tx,
                "reviewer".into(),
                "inspect".into(),
            )
            .await;
            let ev = turn_rx.recv().await.expect("SideChannelStarted");
            let EventMsg::SideChannelStarted(zhuye_protocol::SideChannelEvent::Started {
                id,
                started_at_ms,
                ..
            }) = ev.msg
            else {
                panic!("expected SideChannelStarted, got {:?}", ev.msg);
            };
            let stamp = driver
                .registry()
                .get(&id)
                .expect("快照应存在")
                .started_at_ms;
            assert_eq!(started_at_ms, stamp, "Started 事件时间戳必须取注册表打点");
            // 等终态落定、释放并发名额后再进入下一轮。
            loop {
                match reg_events.recv().await {
                    Ok(CoreEvent::Started { .. }) => continue,
                    Ok(_) => break,
                    Err(_) => panic!("注册表事件流不应关闭"),
                }
            }
        }
    }
}
