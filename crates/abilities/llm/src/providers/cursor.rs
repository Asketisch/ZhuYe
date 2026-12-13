//! Cursor Connect + Protobuf 原生模型客户端（`AgentService/RunSSE` + `BidiService/BidiAppend`）。

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_stream::try_stream;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::cursor_pb::{
    ConnectFrameDecoder, PbWriter, decode_fields, encode_connect_frame, pb_num, pb_str,
};
use super::cursor_wire::{
    build_cursor_run, decode_mcp_call, decode_usage, encode_bidi_append, encode_exec_close,
    encode_exec_refuse, encode_exec_reply, encode_kv_blob_reply, encode_kv_empty_ack,
    parse_connect_error,
};
use crate::auth::{CredentialAuthResolver, resolve_request_auth};
use crate::capabilities::{Capabilities, ProviderKind};
use crate::client::ModelClient;
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::request::ChatRequest;

const DEFAULT_BASE_URL: &str = "https://api2.cursor.sh";
const CONNECT_USER_AGENT: &str = "connect-es/1.6.1";
const DEFAULT_CLIENT_VERSION: &str = "cli-2026.09.23-86fc751";

#[derive(Debug, Clone)]
pub struct CursorConfig {
    pub api_key: String,
    pub base_url: Option<String>,
    pub timeout: Duration,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: None,
            timeout: super::DEFAULT_STREAM_READ_TIMEOUT,
        }
    }
}

pub struct CursorClient {
    config: CursorConfig,
    http: reqwest::Client,
    auth_resolver: Option<Arc<dyn CredentialAuthResolver>>,
}

impl CursorClient {
    pub fn new(config: CursorConfig) -> Result<Self, LlmError> {
        let http = super::stream_http_client(config.timeout)?;
        Ok(Self {
            config,
            http,
            auth_resolver: None,
        })
    }

    pub fn with_auth_resolver(mut self, resolver: Arc<dyn CredentialAuthResolver>) -> Self {
        self.auth_resolver = Some(resolver);
        self
    }
}

struct BidiSender {
    http: reqwest::Client,
    base: String,
    token: String,
    run_id: String,
    extra_headers: Vec<(String, String)>,
    seq_counter: AtomicU64,
    write_lock: AsyncMutex<()>,
}

impl BidiSender {
    async fn append(&self, msg: &[u8]) -> Result<(), LlmError> {
        let _guard = self.write_lock.lock().await;
        let seq = self.seq_counter.fetch_add(1, Ordering::SeqCst);
        let body = encode_bidi_append(msg, &self.run_id, seq);
        let url = format!(
            "{}/aiserver.v1.BidiService/BidiAppend",
            self.base.trim_end_matches('/')
        );
        let mut req = self
            .http
            .post(&url)
            .header("content-type", "application/proto")
            .header("connect-protocol-version", "1")
            .header("user-agent", CONNECT_USER_AGENT)
            .header("x-cursor-client-version", DEFAULT_CLIENT_VERSION)
            .header("x-cursor-client-type", "cli")
            .header("x-ghost-mode", "true")
            .header("x-request-id", &self.run_id)
            .body(body);
        if !self.token.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", self.token));
        }
        for (k, v) in &self.extra_headers {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let text = resp.bytes().await.unwrap_or_default();
            return Err(
                parse_connect_error(status, &text).unwrap_or_else(|| LlmError::Provider {
                    status,
                    message: String::from_utf8_lossy(&text).into_owned(),
                }),
            );
        }
        Ok(())
    }
}

#[async_trait]
impl ModelClient for CursorClient {
    fn name(&self) -> &str {
        "cursor"
    }

    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::Custom
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            prompt_caching: false,
            extended_thinking: true,
            vision: true,
            json_mode: false,
            system_blocks: true,
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        let mut auth =
            resolve_request_auth(&self.config.api_key, self.auth_resolver.as_ref(), false).await?;
        let built = Arc::new(build_cursor_run(&request));
        let model_name = request.model.clone();

        let mut base = auth
            .base_url_override
            .as_deref()
            .or(self.config.base_url.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string();

        let run_id = Uuid::new_v4().to_string();
        let mut sse_id_pb = PbWriter::new();
        sse_id_pb.str(1, &run_id);
        let sse_body = encode_connect_frame(0, &sse_id_pb.into_bytes());

        let send_sse = |eff_base: &str, tok: &str, extra: &[(String, String)]| {
            let url = format!("{eff_base}/agent.v1.AgentService/RunSSE");
            let mut req = self
                .http
                .post(&url)
                .header("content-type", "application/connect+proto")
                .header("connect-protocol-version", "1")
                .header("user-agent", CONNECT_USER_AGENT)
                .header("x-cursor-client-version", DEFAULT_CLIENT_VERSION)
                .header("x-cursor-client-type", "cli")
                .header("x-ghost-mode", "true")
                .header("x-request-id", &run_id)
                .header("x-cursor-streaming", "true")
                .header("accept-encoding", "identity")
                .body(sse_body.clone());
            if !tok.is_empty() {
                req = req.header("Authorization", format!("Bearer {tok}"));
            }
            for (k, v) in extra {
                req = req.header(k, v);
            }
            req.send()
        };

        let mut resp = send_sse(&base, &auth.token, &auth.extra_headers).await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && self.auth_resolver.is_some() {
            drop(resp);
            auth = resolve_request_auth(&self.config.api_key, self.auth_resolver.as_ref(), true)
                .await?;
            base = auth
                .base_url_override
                .as_deref()
                .or(self.config.base_url.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_BASE_URL)
                .trim_end_matches('/')
                .to_string();
            resp = send_sse(&base, &auth.token, &auth.extra_headers).await?;
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let text = resp.bytes().await.unwrap_or_default();
            return Err(
                parse_connect_error(status, &text).unwrap_or_else(|| LlmError::Provider {
                    status,
                    message: String::from_utf8_lossy(&text).into_owned(),
                }),
            );
        }

        let sender = Arc::new(BidiSender {
            http: self.http.clone(),
            base,
            token: auth.token,
            run_id: run_id.clone(),
            extra_headers: auth.extra_headers,
            seq_counter: AtomicU64::new(0),
            write_lock: AsyncMutex::new(()),
        });
        sender.append(&built.first_client_message).await?;

        let mut byte_stream = resp.bytes_stream();

        let stream = try_stream! {
            yield ChatEvent::MessageStart {
                id: run_id.clone(),
                model: model_name,
            };

            let mut decoder = ConnectFrameDecoder::default();
            let mut stopped = false;

            while !stopped {
                let chunk_opt = tokio::select! {
                    _ = cancel.cancelled() => Err(LlmError::Cancelled),
                    next = byte_stream.next() => Ok(next),
                }?;
                let Some(chunk_res) = chunk_opt else {
                    break;
                };
                let chunk_bytes = chunk_res?;
                decoder.push(&chunk_bytes);

                while let Some((is_end, payload)) = decoder
                    .next_frame()
                    .map_err(|e| LlmError::Provider { status: 502, message: e })?
                {
                    if is_end {
                        if let Some(err) = parse_connect_error(200, &payload) {
                            Err(err)?;
                        }
                        stopped = true;
                        yield ChatEvent::MessageStop;
                        break;
                    }

                    for m in decode_fields(&payload) {
                        match m.num {
                            1 => {
                                for u in decode_fields(m.data) {
                                    let uf = decode_fields(u.data);
                                    match u.num {
                                        1 => {
                                            let t = pb_str(&uf, 1);
                                            if !t.is_empty() {
                                                yield ChatEvent::ContentDelta(t);
                                            }
                                        }
                                        4 => {
                                            let t = pb_str(&uf, 1);
                                            if !t.is_empty() {
                                                yield ChatEvent::ThinkingDelta(t);
                                            }
                                        }
                                        14 => {
                                            let (inp, out, cr, cw) = decode_usage(&uf, 0);
                                            if inp > 0 || out > 0 {
                                                yield ChatEvent::Usage {
                                                    input_tokens: inp,
                                                    output_tokens: out,
                                                    cached_tokens: cr,
                                                    cache_write_tokens: cw,
                                                };
                                            }
                                        }
                                        31 => {
                                            let (inp, out, cr, cw) = decode_usage(&uf, 1);
                                            if inp > 0 || out > 0 {
                                                yield ChatEvent::Usage {
                                                    input_tokens: inp,
                                                    output_tokens: out,
                                                    cached_tokens: cr,
                                                    cache_write_tokens: cw,
                                                };
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            2 => {
                                let es = decode_fields(m.data);
                                let exec_num = pb_num(&es, 1);
                                let exec_str = pb_str(&es, 15);
                                let mut handled = false;
                                for e in &es {
                                    match e.num {
                                        11 => {
                                            let (cid, name, input_json) = decode_mcp_call(e.data);
                                            handled = true;
                                            yield ChatEvent::ToolUseStart {
                                                id: cid,
                                                name,
                                                input_json,
                                            };
                                        }
                                        36 => {
                                            handled = true;
                                            let reply = encode_exec_reply(exec_num, &exec_str, 36, &built.mcp_srv_reply);
                                            sender.append(&reply).await?;
                                            sender.append(&encode_exec_close(exec_num)).await?;
                                        }
                                        10 => {
                                            handled = true;
                                            let reply = encode_exec_reply(exec_num, &exec_str, 10, &built.env_reply);
                                            sender.append(&reply).await?;
                                            sender.append(&encode_exec_close(exec_num)).await?;
                                        }
                                        _ => {}
                                    }
                                }
                                if !handled {
                                    sender.append(&encode_exec_refuse(exec_num)).await?;
                                    sender.append(&encode_exec_close(exec_num)).await?;
                                }
                            }
                            4 => {
                                let kv = decode_fields(m.data);
                                let kv_id = pb_num(&kv, 1);
                                for k in &kv {
                                    if k.num == 2 {
                                        let inner = decode_fields(k.data);
                                        let want_hex = super::cursor_wire::hex_encode(
                                            super::cursor_pb::pb_field(&inner, 1)
                                                .map_or(&[][..], |f| f.data),
                                        );
                                        let blob = built.blobs.get(&want_hex).map(Vec::as_slice);
                                        let reply = encode_kv_blob_reply(kv_id, blob);
                                        sender.append(&reply).await?;
                                    } else if k.num == 3 {
                                        sender.append(&encode_kv_empty_ack(kv_id)).await?;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !stopped {
                // 修复原因/依据：Connect 协议正常结束必发送 `is_end` 帧（`stopped = true`）；
                // 若底流在收到 `is_end` 前意外关闭（不论是否有残留半帧字节），都不得伪装为
                // `MessageStop` 正常完成，而应返回 502 错误交由上层重连。
                let message = if decoder.has_trailing_bytes() {
                    "Cursor Connect 流意外截断（存在未完整帧字节）".into()
                } else {
                    "Cursor Connect 流在未收到 end-stream 帧时意外结束".into()
                };
                Err(LlmError::Provider {
                    status: 502,
                    message,
                })?;
            }
        };

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{ChatMessage, ContentBlock, ToolSpec, UserContent};
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn cursor_client_streams_text_thinking_tools_and_usage() {
        let server = MockServer::start().await;

        let mut txt = PbWriter::new();
        txt.str(1, "Hello Cursor");
        let mut upd_txt = PbWriter::new();
        upd_txt.bytes(1, &txt.into_bytes());
        let mut msg1 = PbWriter::new();
        msg1.bytes(1, &upd_txt.into_bytes());

        let mut thk = PbWriter::new();
        thk.str(1, "Thinking...");
        let mut upd_thk = PbWriter::new();
        upd_thk.bytes(4, &thk.into_bytes());
        let mut msg2 = PbWriter::new();
        msg2.bytes(1, &upd_thk.into_bytes());

        let mut turn_end = PbWriter::new();
        turn_end.varint(1, 20).varint(2, 5).varint(3, 4);
        let mut upd_usage = PbWriter::new();
        upd_usage.bytes(14, &turn_end.into_bytes());
        let mut msg3 = PbWriter::new();
        msg3.bytes(1, &upd_usage.into_bytes());

        let mut body = Vec::new();
        body.extend_from_slice(&encode_connect_frame(0, &msg1.into_bytes()));
        body.extend_from_slice(&encode_connect_frame(0, &msg2.into_bytes()));
        body.extend_from_slice(&encode_connect_frame(0, &msg3.into_bytes()));
        body.extend_from_slice(&encode_connect_frame(2, b"{}"));

        Mock::given(method("POST"))
            .and(path("/agent.v1.AgentService/RunSSE"))
            .and(header("Authorization", "Bearer cur-tok"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body, "application/connect+proto"),
            )
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/aiserver.v1.BidiService/BidiAppend"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(Vec::<u8>::new()))
            .mount(&server)
            .await;

        let client = CursorClient::new(CursorConfig {
            api_key: "cur-tok".into(),
            base_url: Some(server.uri()),
            timeout: Duration::from_secs(10),
        })
        .unwrap();

        let req = ChatRequest {
            model: "claude-4.5-sonnet".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            })],
            tools: vec![ToolSpec::Function {
                name: "ping".into(),
                description: "ping".into(),
                parameters: json!({"type": "object"}),
            }],
            ..Default::default()
        };

        let mut s = client
            .stream(req, CancellationToken::new())
            .await
            .expect("stream starts");
        let mut collected = Vec::new();
        while let Some(ev) = s.next().await {
            collected.push(ev.unwrap());
        }
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(t) if t == "Hello Cursor"))
        );
        assert!(
            collected
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingDelta(t) if t == "Thinking..."))
        );
        assert!(collected.iter().any(|e| matches!(
            e,
            ChatEvent::Usage {
                input_tokens: 20,
                output_tokens: 5,
                cached_tokens: 4,
                ..
            }
        )));
        assert!(matches!(collected.last(), Some(ChatEvent::MessageStop)));
    }

    #[tokio::test]
    async fn cursor_client_errors_on_eof_without_end_frame() {
        let server = MockServer::start().await;

        let mut txt = PbWriter::new();
        txt.str(1, "Partial");
        let mut upd_txt = PbWriter::new();
        upd_txt.bytes(1, &txt.into_bytes());
        let mut msg1 = PbWriter::new();
        msg1.bytes(1, &upd_txt.into_bytes());
        let body = encode_connect_frame(0, &msg1.into_bytes());

        Mock::given(method("POST"))
            .and(path("/agent.v1.AgentService/RunSSE"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body, "application/connect+proto"),
            )
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/aiserver.v1.BidiService/BidiAppend"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(Vec::<u8>::new()))
            .mount(&server)
            .await;

        let client = CursorClient::new(CursorConfig {
            api_key: "cur-tok".into(),
            base_url: Some(server.uri()),
            timeout: Duration::from_secs(10),
        })
        .unwrap();

        let req = ChatRequest {
            model: "claude-4.5-sonnet".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            })],
            ..Default::default()
        };

        let mut s = client
            .stream(req, CancellationToken::new())
            .await
            .expect("stream starts");
        let mut saw_error = false;
        while let Some(ev) = s.next().await {
            if ev.is_err() {
                saw_error = true;
                break;
            }
        }
        assert!(saw_error, "未收到 end-stream 帧提前 EOF 必须报错");
    }
}
