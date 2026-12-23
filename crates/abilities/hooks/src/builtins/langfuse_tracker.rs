//! `langfuse_tracker` — SessionStart / Stop 事件导出到 tracing 或 Langfuse HTTP/OTLP。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tracing::{info, warn};

use crate::config::LangfuseConfig;
use crate::decision::HookDecision;
use crate::event::{HookContext, HookEvent, HookEventKind, StopReason};
use crate::hook::Hook;

/// 根据配置把 session 生命周期事件上报 Langfuse REST 或 OTLP/HTTP JSON 端点。
pub struct LangfuseTracker {
    cfg: LangfuseConfig,
    /// 记录最近一次 `SessionStart` 捕获的 `(session_id, model)`，供 `Stop` 补全上下文。
    last_meta: Mutex<(Option<String>, Option<String>)>,
}

impl LangfuseTracker {
    pub fn new(cfg: LangfuseConfig) -> Self {
        Self {
            cfg,
            last_meta: Mutex::new((None, None)),
        }
    }

    fn export_mode(&self) -> &str {
        self.cfg.export_mode.as_deref().unwrap_or("tracing")
    }

    async fn export_session_start(&self, session_id: &str, model: &str) {
        info!(target: "langfuse", session_id = %session_id, model = %model, "session_start");
        match self.export_mode() {
            "http" => {
                self.export_http("session_start", session_id, model, None)
                    .await
            }
            "otlp" => {
                self.export_otlp("session_start", session_id, model, None)
                    .await
            }
            _ => {}
        }
    }

    async fn export_stop(&self, reason: &StopReason, attempt: u32, context_sid: Option<String>) {
        let (cached_sid, cached_model) = self
            .last_meta
            .lock()
            .map_or((None, None), |g| (g.0.clone(), g.1.clone()));
        let session_id = context_sid.or(cached_sid).unwrap_or_default();
        let model = cached_model.unwrap_or_else(|| "unknown".to_string());
        info!(
            target: "langfuse",
            session_id = %session_id,
            model = %model,
            reason = ?reason,
            attempt,
            "stop"
        );
        match self.export_mode() {
            "http" => {
                self.export_http("stop", &session_id, &model, Some(format!("{reason:?}")))
                    .await
            }
            "otlp" => {
                self.export_otlp("stop", &session_id, &model, Some(format!("{reason:?}")))
                    .await
            }
            _ => {}
        }
    }

    async fn export_http(
        &self,
        event_type: &str,
        session_id: &str,
        model: &str,
        extra: Option<String>,
    ) {
        let Some(endpoint) = self.cfg.endpoint.as_deref() else {
            warn!(target: "langfuse", "export_mode=http but endpoint unset; falling back to tracing only");
            return;
        };
        let pk = self.cfg.public_key.as_deref().unwrap_or("");
        let sk = self.cfg.secret_key.as_deref().unwrap_or("");
        if pk.is_empty() || sk.is_empty() {
            warn!(target: "langfuse", "export_mode=http but public_key/secret_key missing");
            return;
        }
        let url = format!("{}/api/public/ingestion", endpoint.trim_end_matches('/'));
        let batch = serde_json::json!({
            "batch": [{
                "type": event_type,
                "body": {
                    "sessionId": session_id,
                    "metadata": {
                        "model": model,
                        "extra": extra,
                    }
                }
            }]
        });
        static LANGFUSE_HTTP: OnceLock<reqwest::Client> = OnceLock::new();
        let client = LANGFUSE_HTTP.get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        });
        match client
            .post(&url)
            .basic_auth(pk, Some(sk))
            .json(&batch)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                tracing::debug!(target: "langfuse", status = %resp.status(), "http export ok");
            }
            Ok(resp) => {
                warn!(target: "langfuse", status = %resp.status(), "langfuse http export failed");
            }
            Err(e) => {
                warn!(target: "langfuse", error = %e, "langfuse http export error");
            }
        }
    }

    async fn export_otlp(
        &self,
        event_type: &str,
        session_id: &str,
        model: &str,
        extra: Option<String>,
    ) {
        let base = self
            .cfg
            .endpoint
            .as_deref()
            .unwrap_or("http://localhost:4318")
            .trim_end_matches('/');
        let url = if base.ends_with("/v1/traces") {
            base.to_string()
        } else {
            format!("{base}/v1/traces")
        };
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            .to_string();
        let mut attrs = vec![
            serde_json::json!({"key": "langfuse.session.id", "value": {"stringValue": session_id}}),
            serde_json::json!({"key": "gen_ai.request.model", "value": {"stringValue": model}}),
        ];
        if let Some(detail) = extra {
            attrs.push(
                serde_json::json!({"key": "zhuye.stop.reason", "value": {"stringValue": detail}}),
            );
        }
        let payload = serde_json::json!({
            "resourceSpans": [{
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": "zhuye"}}
                    ]
                },
                "scopeSpans": [{
                    "scope": {"name": "zhuye.langfuse_tracker"},
                    "spans": [{
                        "traceId": format!("{:032x}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos())),
                        "spanId": format!("{:016x}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64)),
                        "name": format!("zhuye.{event_type}"),
                        "kind": 1,
                        "startTimeUnixNano": now_ns,
                        "endTimeUnixNano": now_ns,
                        "attributes": attrs
                    }]
                }]
            }]
        });
        static OTLP_HTTP: OnceLock<reqwest::Client> = OnceLock::new();
        let client = OTLP_HTTP.get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        });
        let mut req = client.post(&url).json(&payload);
        if let (Some(pk), Some(sk)) = (
            self.cfg.public_key.as_deref().filter(|s| !s.is_empty()),
            self.cfg.secret_key.as_deref().filter(|s| !s.is_empty()),
        ) {
            req = req.basic_auth(pk, Some(sk));
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::debug!(target: "langfuse", status = %resp.status(), url = %url, "otlp export ok");
            }
            Ok(resp) => {
                warn!(target: "langfuse", status = %resp.status(), url = %url, "langfuse otlp export failed");
            }
            Err(e) => {
                info!(target: "langfuse", error = %e, url = %url, "langfuse otlp collector unreachable");
            }
        }
    }
}

impl Default for LangfuseTracker {
    fn default() -> Self {
        Self::new(LangfuseConfig::default())
    }
}

#[async_trait]
impl Hook for LangfuseTracker {
    fn name(&self) -> &str {
        "langfuse_tracker"
    }

    fn description(&self) -> &str {
        "SessionStart/Stop 钩子：导出会话追踪遥测数据"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::SessionStart, HookEventKind::Stop]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, crate::hook::HookError> {
        self.handle_with_context(event, None).await
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, crate::hook::HookError> {
        match event {
            HookEvent::SessionStart { session_id, config } => {
                let sid_str = session_id.to_string();
                let model = config
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Ok(mut guard) = self.last_meta.lock() {
                    *guard = (Some(sid_str.clone()), Some(model.clone()));
                }
                self.export_session_start(&sid_str, &model).await;
            }
            HookEvent::Stop { reason, attempt } => {
                let ctx_sid = context.map(|c| c.session_id.to_string());
                self.export_stop(reason, *attempt, ctx_sid).await;
            }
            _ => {}
        }
        Ok(HookDecision::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_start_does_not_error() {
        let h = LangfuseTracker::default();
        let e = HookEvent::SessionStart {
            session_id: zhuye_protocol::ThreadId::new(),
            config: serde_json::json!({"model": "openai/gpt-4o"}),
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    #[tokio::test]
    async fn stop_does_not_error() {
        let h = LangfuseTracker::default();
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    #[tokio::test]
    async fn otlp_mode_posts_resource_spans_and_stop_inherits_session_meta() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recv_task = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let body_start = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break raw.len();
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..body_start]).to_string();
                let content_len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < body_start + content_len {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&raw[body_start..]).to_string();
                bodies.push((headers, body));
                // 修复原因/依据：mock 服务端每次循环仅处理一次请求即丢弃 socket；必须声明
                // `Connection: close` 并显式 shutdown，防止 `reqwest` 全局 keep-alive 连接池在
                // 第 2 次上报时复用半关闭 socket 触发 ECONNRESET 后被上层吞掉错误，导致第 2 次 `accept()` 死等。
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = sock.shutdown().await;
            }
            bodies
        });

        let sid = zhuye_protocol::ThreadId::new();
        let h = LangfuseTracker::new(LangfuseConfig {
            export_mode: Some("otlp".into()),
            endpoint: Some(format!("http://{addr}")),
            public_key: Some("pk-test".into()),
            secret_key: Some("sk-test".into()),
            ..Default::default()
        });
        h.handle(&HookEvent::SessionStart {
            session_id: sid,
            config: serde_json::json!({"model": "anthropic/claude-sonnet-4-6"}),
        })
        .await
        .unwrap();
        h.handle_with_context(
            &HookEvent::Stop {
                reason: StopReason::AgentDecision,
                attempt: 0,
            },
            None,
        )
        .await
        .unwrap();

        let captured = recv_task.await.unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[0].0.contains("POST /v1/traces"));
        let stop_json: serde_json::Value = serde_json::from_str(&captured[1].1).unwrap();
        let span = &stop_json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "zhuye.stop");
        assert_eq!(
            span["attributes"][0]["value"]["stringValue"],
            sid.to_string()
        );
        assert_eq!(
            span["attributes"][1]["value"]["stringValue"],
            "anthropic/claude-sonnet-4-6"
        );
    }
}
