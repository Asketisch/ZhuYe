//! OpenAI Responses API —— `/v1/responses` 流式实现(P2 `openai-responses`)。
//!
//! 与 Chat Completions(`/v1/chat/completions`)并行,通过
//! `[openai] responses_api = true` 在 builder 阶段切换。
//!
//! Responses API 的 SSE 事件类型（类型化 `event:` 字段，`data:` 携带 JSON）：
//! - `response.created` / `response.in_progress` → 映射到 `MessageStart`；
//! - `response.output_text.delta` → 映射到 `ContentDelta`；
//! - `response.output_item.added`（`function_call`）→ 映射到 `ToolUseStart`；
//! - `response.function_call_arguments.delta` → 映射到 `ToolUseDelta`；
//! - `response.completed` → 映射到 `Usage` + `MessageStop`。
//!
//! 非 OpenAI 兼容网关若不支持 Responses,缺省 `responses_api = false` 走 Chat Completions。

use base64::Engine as _;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eventsource_stream::EventStream;
use futures::{Stream, StreamExt};
use reqwest::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::auth::{
    AuthRequestProfile, CredentialAuthResolver, HeaderAuthKind, apply_resolved_auth,
    normalize_direct_chatgpt_responses_body, resolve_endpoint_url, send_with_auth_retry,
};

use crate::capabilities::Capabilities;
use crate::client::ModelClient;
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::{ChatRequest, ContentBlock, ToolSpec};

const DEFAULT_BASE_URL: &str = "https://api.openai.com";

/// Responses API 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAIResponsesConfig {
    pub api_key: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// 模型 id,如 `gpt-4o`。
    #[serde(default = "default_model")]
    pub model: String,
    /// 段配置的默认采样温度。请求侧显式值优先。
    #[serde(default)]
    pub temperature: Option<f32>,
    /// 段配置的默认输出上限(映射为 `max_output_tokens`)。
    /// 请求侧显式值优先。
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

fn default_timeout_secs() -> u64 {
    // 语义为「建连 + 读空闲」双层超时(见 `stream_http_client`),
    // 非整请求总时长;120s 覆盖思考期静默窗口并允许上层完整 10 次重试。
    crate::providers::DEFAULT_STREAM_READ_TIMEOUT.as_secs()
}

fn default_model() -> String {
    "gpt-4o".into()
}

impl Default for OpenAIResponsesConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: None,
            timeout_secs: default_timeout_secs(),
            model: default_model(),
            temperature: None,
            max_tokens: None,
        }
    }
}

/// OpenAI Responses API client(`/v1/responses` 流式)。
pub struct OpenAIResponsesClient {
    config: OpenAIResponsesConfig,
    http: reqwest::Client,
    auth_resolver: Option<Arc<dyn CredentialAuthResolver>>,
}

impl OpenAIResponsesClient {
    pub fn new(config: OpenAIResponsesConfig) -> Result<Self, LlmError> {
        let http = super::stream_http_client(Duration::from_secs(config.timeout_secs))?;
        Ok(Self {
            config,
            http,
            auth_resolver: None,
        })
    }

    /// 挂载动态凭据解析器（支持 OAuth 自动续期与直连作用域协议裁剪）。
    pub fn with_auth_resolver(mut self, resolver: Arc<dyn CredentialAuthResolver>) -> Self {
        self.auth_resolver = Some(resolver);
        self
    }

    pub fn endpoint_path(&self) -> &'static str {
        "/v1/responses"
    }
}

#[async_trait]
impl ModelClient for OpenAIResponsesClient {
    fn name(&self) -> &str {
        "openai-responses"
    }

    fn provider_kind(&self) -> crate::ProviderKind {
        crate::ProviderKind::OpenAI
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            prompt_caching: true,
            extended_thinking: true,
            vision: true,
            json_mode: true,
            ..Capabilities::default()
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        let body: Value = {
            // provider 段配置的 temperature / max_tokens 作为默认值
            // 回填(请求侧显式值优先)。Responses 的输出上限字段名是
            // `max_output_tokens`,由 `ResponsesRequest::from` 映射。
            let mut request = request;
            crate::providers::apply_request_param_defaults(
                &mut request,
                self.config.temperature,
                self.config.max_tokens,
            );
            serde_json::to_value(ResponsesRequest::from(request))
                .map_err(|e| LlmError::Internal(e.to_string()))?
        };

        let response = send_with_auth_retry(
            &self.config.api_key,
            self.auth_resolver.as_ref(),
            &cancel,
            |auth| {
                let mut payload_val = body.clone();
                if auth.request_profile == AuthRequestProfile::OpenAIChatGptDirect {
                    normalize_direct_chatgpt_responses_body(&mut payload_val);
                }
                let base = auth
                    .base_url_override
                    .as_deref()
                    .or(self.config.base_url.as_deref())
                    .unwrap_or(DEFAULT_BASE_URL);
                let url = resolve_endpoint_url(base, "/responses", auth.request_profile);
                let req = self
                    .http
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "text/event-stream")
                    .header("X-Request-Id", uuid::Uuid::new_v4().to_string())
                    .body(payload_val.to_string());
                Ok(apply_resolved_auth(req, HeaderAuthKind::Bearer, auth))
            },
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            let status_code = status.as_u16();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(classify_status(status_code, &text, &headers));
        }

        // 非 SSE 响应显式报错(同 openai.rs,不再静默零内容收场)。
        let response = crate::providers::ensure_sse_response(response, "v1/responses").await?;
        Ok(Box::pin(stream_sse(response, cancel)))
    }

    /// R0-1:与 Chat Completions 共用同一份清单解析器(端点同为 `{base}/v1/models`)。
    async fn list_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Option<Vec<ModelInfo>>, LlmError> {
        let response = send_with_auth_retry(
            &self.config.api_key,
            self.auth_resolver.as_ref(),
            &cancel,
            |auth| {
                let base = auth
                    .base_url_override
                    .as_deref()
                    .or(self.config.base_url.as_deref())
                    .unwrap_or(DEFAULT_BASE_URL);
                let url = resolve_endpoint_url(base, "/models", auth.request_profile);
                let req = self.http.get(&url).header("Accept", "application/json");
                Ok(apply_resolved_auth(req, HeaderAuthKind::Bearer, auth))
            },
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::NOT_FOUND
                || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
            {
                return Ok(None);
            }
            let status_code = status.as_u16();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(classify_status(status_code, &text, &headers));
        }

        let body: Value = response
            .json()
            .await
            .map_err(|e| LlmError::Internal(format!("model listing parse failed: {e}")))?;
        Ok(Some(crate::providers::openai::parse_model_listing(&body)))
    }
}

fn classify_status(status: u16, body: &str, headers: &reqwest::header::HeaderMap) -> LlmError {
    match status {
        // 修复原因/依据：与 google.rs / ollama.rs 口径对齐，403 与 401 同属凭据鉴权失败，支持冷却并切至备用凭据。
        401 | 403 => LlmError::Auth,
        429 => {
            // v1.12 智能切换:429 + 余额/配额耗尽文案按耗尽处理 ——
            // RateLimited 会丢掉 body,下游 classify_action 无从识别
            // 「用完了」。映射为 Provider{429} 交统一耗尽分类。
            if crate::billing::exhaustion::classify_exhaustion(429, body).is_some() {
                return LlmError::Provider {
                    status: 429,
                    message: body.to_string(),
                };
            }
            let retry_after_ms = super::parse_retry_after_ms(headers).unwrap_or(1000);
            LlmError::RateLimited { retry_after_ms }
        }
        529 => LlmError::Overloaded {
            retry_after_ms: super::parse_retry_after_ms(headers).unwrap_or(1000),
        },
        // 修复原因/依据：兼容各家 OpenAI 兼容网关常见的上下文超长文案变体。
        400 if body.contains("context_length_exceeded")
            || body.contains("maximum context length")
            || body.contains("too many tokens")
            || body.contains("prompt is too long") =>
        {
            LlmError::ContextLengthExceeded { used: 0, limit: 0 }
        }
        400 => LlmError::InvalidRequest {
            message: body.to_string(),
        },
        500..=599 => LlmError::Provider {
            status,
            message: body.to_string(),
        },
        _ => LlmError::Provider {
            status,
            message: body.to_string(),
        },
    }
}

// ── SSE → ChatEvent(类型化 `event:` 字段路由)────────────────────────────

fn stream_sse(
    response: Response,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<ChatEvent, LlmError>> + Send {
    let byte_stream = super::strip_sse_bom(response.bytes_stream());
    let mut sse = EventStream::new(byte_stream).peekable();
    let mut tools = ResponseTools::default();

    async_stream::stream! {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    yield Ok(ChatEvent::Error(LlmError::Cancelled));
                    return;
                }
                next = sse.next() => {
                    let Some(item) = next else {
                        yield Err(LlmError::SseParse("Responses 流在终态前结束".into()));
                        return;
                    };
                    let evt = match item {
                        Ok(ev) => ev,
                        Err(e) => {
                            yield Err(LlmError::SseParse(e.to_string()));
                            return;
                        }
                    };
                    // Responses SSE:`[DONE]` 不出现(用 response.completed 收尾),
                    // 但兼容个别网关仍发 [DONE]。
                    if evt.data == "[DONE]" {
                        for event in tools.finish() { yield Ok(event); }
                        return;
                    }
                    let val: Value = match serde_json::from_str(&evt.data) {
                        Ok(v) => v,
                        Err(e) => {
                            yield Err(LlmError::SseParse(format!("invalid JSON: {e}")));
                            return;
                        }
                    };
                    if evt.event == "error" || evt.event == "response.failed" {
                        yield Ok(ChatEvent::Error(response_stream_error(&val)));
                        return;
                    }
                    if evt.event == "response.incomplete" {
                        let reason = val.pointer("/response/incomplete_details/reason")
                            .and_then(Value::as_str).unwrap_or("unknown");
                        if reason == "max_output_tokens" && tools.calls.is_empty() {
                            for event in parse_responses_event("response.completed", &val) {
                                match event {
                                    ChatEvent::MessageStop => yield Ok(ChatEvent::MessageStopTruncated {
                                        stop_reason: reason.to_owned(),
                                    }),
                                    other => yield Ok(other),
                                }
                            }
                        } else {
                            yield Ok(ChatEvent::Error(LlmError::Provider {
                                status: 200,
                                message: format!("Responses 未完成: {reason}"),
                            }));
                        }
                        return;
                    }
                    match tools.accept(&evt.event, &val) {
                        Ok(Some(events)) => {
                            for event in events { yield Ok(event); }
                        }
                        Ok(None) => {
                            if evt.event == "response.completed" {
                                for event in tools.finish() { yield Ok(event); }
                            }
                            for event in parse_responses_event(&evt.event, &val) {
                                yield Ok(event);
                            }
                        }
                        Err(error) => {
                            yield Err(error);
                            return;
                        }
                    }
                    // response.completed 是终态事件,收到即结束流。
                    if evt.event == "response.completed" {
                        return;
                    }
                }
            }
        }
    }
}

/// 把 Responses 的流内失败还原为可路由的错误,保留上游信息。
fn response_stream_error(value: &Value) -> LlmError {
    let error = value.pointer("/response/error").unwrap_or(value);
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Responses 流发生错误");
    match code {
        "invalid_prompt" | "invalid_request_error" | "invalid_request" => {
            LlmError::InvalidRequest {
                message: format!("{code}: {message}"),
            }
        }
        "context_length_exceeded" => LlmError::ContextLengthExceeded { used: 0, limit: 0 },
        "authentication_error" | "invalid_api_key" => LlmError::Auth,
        "rate_limit_exceeded" | "rate_limit_error" => LlmError::RateLimited {
            retry_after_ms: 1000,
        },
        _ => LlmError::Provider {
            status: 500,
            message: format!("{code}: {message}"),
        },
    }
}

/// Responses 的参数分片通过 output_index / item_id 标识调用,而内部
/// ChatEvent 增量只对应当前调用。首个调用实时转发,其余按出现顺序
/// 缓存至结束,避免交错分片被归到错误工具。
#[derive(Default)]
struct ResponseTools {
    calls: Vec<ResponseTool>,
}

struct ResponseTool {
    index: Option<u64>,
    item_id: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
    buffered: Vec<String>,
}

impl ResponseTools {
    fn accept(&mut self, event: &str, value: &Value) -> Result<Option<Vec<ChatEvent>>, LlmError> {
        match event {
            "response.output_item.added"
                if value.pointer("/item/type").and_then(Value::as_str) == Some("function_call") =>
            {
                let index = value.get("output_index").and_then(Value::as_u64);
                let item_id = value
                    .pointer("/item/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if self.calls.iter().any(|call| {
                    (index.is_some() && call.index == index)
                        || (item_id.is_some() && call.item_id == item_id)
                }) || (!self.calls.is_empty() && index.is_none() && item_id.is_none())
                {
                    return Err(LlmError::SseParse(
                        "Responses 工具调用标识重复或缺失".into(),
                    ));
                }
                let call_id = value
                    .pointer("/item/call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = value
                    .pointer("/item/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if call_id.is_empty() || name.is_empty() {
                    return Err(LlmError::SseParse(
                        "Responses 工具调用缺少 call_id 或 name".into(),
                    ));
                }
                if self.calls.iter().any(|call| call.call_id == call_id) {
                    return Err(LlmError::SseParse("Responses 工具调用 call_id 重复".into()));
                }
                let mut events = Vec::new();
                if self.calls.is_empty() {
                    events.push(ChatEvent::ToolUseStart {
                        id: call_id.to_owned(),
                        name: name.to_owned(),
                        input_json: String::new(),
                    });
                }
                self.calls.push(ResponseTool {
                    index,
                    item_id,
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    arguments: String::new(),
                    buffered: Vec::new(),
                });
                if let Some(args) = value
                    .pointer("/item/arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.append(self.calls.len() - 1, args, &mut events);
                }
                Ok(Some(events))
            }
            "response.function_call_arguments.delta" => {
                let slot = self.find(value, value.get("item_id").and_then(Value::as_str))?;
                let mut events = Vec::new();
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.append(slot, delta, &mut events);
                }
                Ok(Some(events))
            }
            "response.function_call_arguments.done" => {
                let slot = self.find(value, value.get("item_id").and_then(Value::as_str))?;
                self.finalize_arguments(slot, value.get("arguments").and_then(Value::as_str))
                    .map(Some)
            }
            "response.output_item.done"
                if value.pointer("/item/type").and_then(Value::as_str) == Some("function_call") =>
            {
                let slot = self.find(value, value.pointer("/item/id").and_then(Value::as_str))?;
                self.finalize_arguments(
                    slot,
                    value.pointer("/item/arguments").and_then(Value::as_str),
                )
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    fn find(&self, value: &Value, item_id: Option<&str>) -> Result<usize, LlmError> {
        let index = value.get("output_index").and_then(Value::as_u64);
        let item_id = item_id.filter(|id| !id.is_empty());
        let matching: Vec<usize> = self
            .calls
            .iter()
            .enumerate()
            .filter(|(_, call)| {
                let index_matches = index.is_none() || call.index.is_none() || call.index == index;
                let id_matches = item_id.is_none()
                    || call.item_id.is_none()
                    || call.item_id.as_deref() == item_id;
                index_matches && id_matches
            })
            .map(|(position, _)| position)
            .collect();
        match matching.as_slice() {
            [position] => Ok(*position),
            _ => Err(LlmError::SseParse(
                "Responses 工具参数无法唯一关联到调用".into(),
            )),
        }
    }

    fn append(&mut self, slot: usize, delta: &str, events: &mut Vec<ChatEvent>) {
        if delta.is_empty() {
            return;
        }
        self.calls[slot].arguments.push_str(delta);
        if slot == 0 {
            events.push(ChatEvent::ToolUseDelta(delta.to_owned()));
        } else {
            self.calls[slot].buffered.push(delta.to_owned());
        }
    }

    fn finalize_arguments(
        &mut self,
        slot: usize,
        arguments: Option<&str>,
    ) -> Result<Vec<ChatEvent>, LlmError> {
        let mut events = Vec::new();
        if let Some(arguments) = arguments {
            let current = &self.calls[slot].arguments;
            let remainder = arguments
                .strip_prefix(current.as_str())
                .ok_or_else(|| LlmError::SseParse("Responses 最终工具参数与增量不一致".into()))?;
            self.append(slot, remainder, &mut events);
        }
        Ok(events)
    }

    fn finish(&mut self) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        for call in self.calls.iter_mut().skip(1) {
            events.push(ChatEvent::ToolUseStart {
                id: call.call_id.clone(),
                name: call.name.clone(),
                input_json: String::new(),
            });
            events.extend(call.buffered.drain(..).map(ChatEvent::ToolUseDelta));
        }
        self.calls.clear();
        events
    }
}

/// 把单个 Responses SSE 事件(`event` 类型 + `data` JSON)映射为 0..N 个 ChatEvent。
fn parse_responses_event(event: &str, v: &Value) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    match event {
        "response.created" | "response.in_progress" => {
            // review 修复:Responses SSE 的 created/in_progress 事件负载是
            // {"type": ..., "response": {...}} 嵌套结构,id/model 在
            // `response` 之下;此前读顶层导致 MessageStart 恒为空。
            // 兼容部分代理可能给出的顶层扁平形状。
            let obj = v.get("response").unwrap_or(v);
            let id = obj.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let model = obj.get("model").and_then(|x| x.as_str()).unwrap_or("");
            if !id.is_empty() || !model.is_empty() {
                out.push(ChatEvent::MessageStart {
                    id: id.to_string(),
                    model: model.to_string(),
                });
            }
        }
        "response.output_text.delta" => {
            if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                if !delta.is_empty() {
                    out.push(ChatEvent::ContentDelta(delta.to_string()));
                }
            }
        }
        // 修复原因/依据：Responses API 结构化输出拒答经 response.refusal.delta 下发，
        // 此前被 `_ => {}` 忽略导致上层收到空文本。
        "response.refusal.delta" => {
            if let Some(delta) = v
                .get("delta")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                out.push(ChatEvent::Error(LlmError::Provider {
                    status: 200,
                    message: format!("model refused structured output: {delta}"),
                }));
            }
        }
        "response.completed" => {
            // usage 在 `response.usage`:output_tokens / input_tokens /
            // input_tokens_details.cached_tokens。
            // review 修复:负载是 {"type": ..., "response": {...}} 嵌套结构,
            // 此前读顶层 usage 导致 token 计量恒 0;兼容顶层扁平形状。
            let obj = v.get("response").unwrap_or(v);
            if let Some(usage) = obj.get("usage") {
                let input = usage
                    .get("input_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0) as u32;
                let output = usage
                    .get("output_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0) as u32;
                let cached = usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0) as u32;
                out.push(ChatEvent::Usage {
                    input_tokens: input,
                    output_tokens: output,
                    cached_tokens: cached,
                    cache_write_tokens: 0,
                });
            }
            out.push(ChatEvent::MessageStop);
        }
        // OpenAI Responses API reasoning 流(o-series):
        //   response.reasoning_text.delta          — 原始推理文本增量
        //   response.reasoning_summary_text.delta  — 推理摘要增量
        // 两者都映射到 ThinkingDelta(kind 由 stream.rs 固定为 "raw")。
        "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
            if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                if !delta.is_empty() {
                    out.push(ChatEvent::ThinkingDelta(delta.to_string()));
                }
            }
        }
        "response.output_item.done"
            if v.pointer("/item/type").and_then(Value::as_str) == Some("reasoning") =>
        {
            if let Some(enc) = v
                .pointer("/item/encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(ChatEvent::ThinkingSignature(enc.to_string()));
            }
        }
        // 其他事件(web_search 等)忽略,不影响主流。
        _ => {}
    }
    out
}

// ── ChatRequest → Responses 请求体 ──────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ResponsesRequest {
    model: String,
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    /// v1.4 B1:结构化输出(`text.format` 子对象)。`None` 不序列化,
    /// 历史请求体不变。
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<Value>,
    /// v1.10 功能4:推理强度(`reasoning.effort` 子对象)。`None` 不序列化,
    /// 历史请求体不变。档位按目标模型钳制(同 Chat Completions 路径,
    /// 见 `reasoning_effort::clamp_effort_for_model`)。
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
}

impl From<ChatRequest> for ResponsesRequest {
    fn from(mut req: ChatRequest) -> Self {
        // 防御性折叠内联 System(主路径已在 `model_call` 折叠,幂等):
        // Responses 的 system 走顶层 `instructions`,消息流里的 system 只是
        // 兼容兜底,不应依赖它承载摘要/hook 注入内容。
        req.fold_system_messages();
        // Responses 用 `input`(message 数组)替代 `messages`;system 拆到
        // `instructions`(顶层)。
        let instructions = req.system.as_single_string();
        let mut input: Vec<Value> = Vec::new();
        for m in req.messages {
            push_input_message(m, &mut input);
        }
        let strict_tools = req.metadata.get("strict_tools").map(String::as_str) == Some("true");
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                if strict_tools {
                    let (name, description, parameters, strict) = t.strict_folded_parts();
                    if strict {
                        return serde_json::json!({
                            "type": "function",
                            "name": name,
                            "description": description,
                            "parameters": parameters,
                            "strict": true,
                        });
                    }
                }
                match t {
                    ToolSpec::Function {
                        name,
                        description,
                        parameters,
                    } => serde_json::json!({
                        "type": "function",
                        "name": name,
                        "description": description,
                        "parameters": parameters,
                    }),
                }
            })
            .collect();
        // v1.4 B1:结构化输出 → Responses `text.format`。Responses 的
        // wire 形态与 Chat Completions 的 `response_format` 同构。
        let text = req.response_format.as_ref().map(|rf| {
            let format = match rf {
                crate::request::ResponseFormat::Text => {
                    serde_json::json!({"type": "text"})
                }
                crate::request::ResponseFormat::JsonObject => {
                    serde_json::json!({"type": "json_object"})
                }
                crate::request::ResponseFormat::JsonSchema {
                    name,
                    schema,
                    strict,
                } => {
                    let folded = crate::schema_fold::fold_schema_with_strict(schema, *strict);
                    let safe_name = crate::structured_json::sanitize_schema_name(name);
                    serde_json::json!({
                        "type": "json_schema",
                        "name": safe_name,
                        "schema": folded.schema,
                        "strict": folded.effective_strict,
                    })
                }
            };
            serde_json::json!({"format": format})
        });
        // v1.10 功能4:thinking → `reasoning.effort`(此前被整个丢弃)。
        // 发 wire 前按目标模型钳制档位(qwen→high / deepseek→max /
        // OpenAI→ultra / 未知→high)。
        let reasoning = match &req.thinking {
            Some(crate::request::ThinkingConfig::OpenAIReasoning { effort }) => {
                Some(serde_json::json!({
                    "effort": crate::reasoning_effort::effort_wire_str(
                        crate::reasoning_effort::clamp_effort_for_model(*effort, &req.model)
                    ),
                    "summary": "auto"
                }))
            }
            _ => None,
        };
        let previous_response_id = req.metadata.get("previous_response_id").cloned();
        Self {
            model: req.model,
            input,
            tools,
            temperature: req.temperature,
            max_output_tokens: req.max_tokens,
            top_p: req.top_p,
            stream: true,
            instructions,
            text,
            reasoning,
            previous_response_id,
        }
    }
}

/// 把 ChatMessage 追加到 Responses `input` 数组(role + content)。
fn push_input_message(m: crate::request::ChatMessage, out: &mut Vec<Value>) {
    use crate::request::ChatMessage;
    match m {
        ChatMessage::System(s) => {
            // system 在 Responses 走顶层 `instructions`,但若消息流里混入
            // 额外 system(罕见),作为 role=system message 保留兼容。
            out.push(serde_json::json!({"role": "system", "content": s}));
        }
        ChatMessage::User(u) => {
            let content = blocks_to_responses_content(u.blocks);
            out.push(serde_json::json!({"role": "user", "content": content}));
        }
        ChatMessage::Assistant(a) => {
            if let Some(enc) = a.thinking_signature.as_deref().filter(|s| !s.is_empty()) {
                let summary = a
                    .thinking
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map_or_default(|text| {
                        vec![serde_json::json!({"type": "summary_text", "text": text})]
                    });
                out.push(serde_json::json!({
                    "type": "reasoning",
                    "encrypted_content": enc,
                    "summary": summary,
                }));
            }
            // Responses 的函数调用是独立 input item,不能放入消息 content。
            if let Some(t) = a.text {
                if !t.is_empty() {
                    out.push(serde_json::json!({"role": "assistant", "content": t}));
                }
            }
            for tc in &a.tool_calls {
                out.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": tc.id,
                    "name": tc.name,
                    "arguments": tc.arguments.to_string(),
                }));
            }
        }
        ChatMessage::Tool(t) => {
            // Responses 支持在工具回执中直接传入图片内容块。
            let output = if t
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. }))
            {
                blocks_to_responses_content(t.content)
            } else {
                Value::String(t.wire_text())
            };
            out.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": t.call_id,
                "output": output,
            }));
        }
    }
}

/// ContentBlock 列表 → Responses content(text 直出字符串,其余走数组)。
fn blocks_to_responses_content(blocks: Vec<ContentBlock>) -> Value {
    // 纯文本单块 → 直接字符串(最常见路径,省 token)。
    if blocks.len() == 1 {
        if let ContentBlock::Text { text } = &blocks[0] {
            return Value::String(text.clone());
        }
    }
    let arr: Vec<Value> = blocks
        .into_iter()
        .map(|b| match b {
            ContentBlock::Text { text } => {
                serde_json::json!({"type": "input_text", "text": text})
            }
            ContentBlock::Image { data, mime_type } => {
                let data = base64::engine::general_purpose::STANDARD.encode(data);
                serde_json::json!({"type": "input_image", "image_url": format!("data:{mime_type};base64,{data}")})
            }
            ContentBlock::Audio { data, mime_type } => {
                let format = mime_type
                    .split('/')
                    .nth(1)
                    .unwrap_or("wav")
                    .to_string();
                let b64 = super::encode_base64(&data);
                serde_json::json!({
                    "type": "input_audio",
                    "input_audio": {"data": b64, "format": format}
                })
            }
            ContentBlock::Document {
                data,
                mime_type,
                filename,
                extracted_text,
            } => {
                if !data.is_empty() {
                    let b64 = super::encode_base64(&data);
                    serde_json::json!({
                        "type": "input_file",
                        "filename": filename.unwrap_or_else(|| "document".into()),
                        "file_data": format!("data:{mime_type};base64,{b64}"),
                    })
                } else {
                    serde_json::json!({
                        "type": "input_text",
                        "text": extracted_text.unwrap_or_default(),
                    })
                }
            }
        })
        .collect();
    Value::Array(arr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 回归:空工具结果的 `function_call_output.output` 不得为空串。
    ///
    /// 修复原因/依据:与 OpenAI Chat 同源 —— 部分兼容网关拒绝空串工具
    /// 结果(400);线格式层统一归一为占位文本。
    #[test]
    fn 空工具结果输出归一为占位文本() {
        use crate::request::{ChatMessage, ChatRequest, ContentBlock, ToolResult};
        for content in [vec![], vec![ContentBlock::text(" ")]] {
            let req = ChatRequest {
                messages: vec![ChatMessage::Tool(ToolResult {
                    call_id: "c1".into(),
                    content,
                    is_error: false,
                })],
                ..Default::default()
            };
            let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
            assert_eq!(wire["input"][0]["output"], "(no output)");
        }
    }

    #[test]
    fn endpoint_is_v1_responses() {
        let c = OpenAIResponsesClient::new(OpenAIResponsesConfig::default()).unwrap();
        assert_eq!(c.endpoint_path(), "/v1/responses");
    }

    #[test]
    fn parse_created_emits_message_start() {
        // 真实 wire 格式:{"type": ..., "response": {...}} 嵌套。
        let v =
            json!({"type": "response.created", "response": {"id": "resp_123", "model": "gpt-4o"}});
        let evs = parse_responses_event("response.created", &v);
        assert!(matches!(
            evs[0],
            ChatEvent::MessageStart { ref id, ref model } if id == "resp_123" && model == "gpt-4o"
        ));
        // 兼容顶层扁平形状(部分代理)。
        let flat = json!({"id": "resp_flat", "model": "gpt-4o"});
        let evs = parse_responses_event("response.created", &flat);
        assert!(matches!(
            evs[0],
            ChatEvent::MessageStart { ref id, .. } if id == "resp_flat"
        ));
    }

    #[test]
    fn parse_text_delta_emits_content_delta() {
        let v = json!({"delta": "Hello"});
        let evs = parse_responses_event("response.output_text.delta", &v);
        assert!(matches!(
            evs[0],
            ChatEvent::ContentDelta(ref s) if s == "Hello"
        ));
    }

    #[test]
    fn parse_output_item_added_function_call_emits_tool_use_start() {
        let v = json!({
            "item": {"type": "function_call", "call_id": "call_1", "name": "search"}
        });
        let evs = ResponseTools::default()
            .accept("response.output_item.added", &v)
            .unwrap()
            .unwrap();
        assert!(matches!(
            evs[0],
            ChatEvent::ToolUseStart { ref id, ref name, .. } if id == "call_1" && name == "search"
        ));
    }

    #[test]
    fn parse_function_call_arguments_delta_emits_tool_use_delta() {
        let v = json!({"delta": "{\"q\":"});
        let mut tools = ResponseTools::default();
        tools
            .accept(
                "response.output_item.added",
                &json!({
                    "item": {"type": "function_call", "call_id": "call_1", "name": "search"}
                }),
            )
            .unwrap();
        let evs = tools
            .accept("response.function_call_arguments.delta", &v)
            .unwrap()
            .unwrap();
        assert!(matches!(
            evs[0],
            ChatEvent::ToolUseDelta(ref s) if s == "{\"q\":"
        ));
    }

    #[test]
    fn 不同工具交错参数和最终快照保持关联() {
        let mut tools = ResponseTools::default();
        for (index, item_id, call_id) in [(0, "fc-a", "call-a"), (1, "fc-b", "call-b")] {
            tools
                .accept(
                    "response.output_item.added",
                    &json!({
                        "output_index": index, "item": {
                            "type": "function_call", "id": item_id, "call_id": call_id,
                            "name": "lookup", "arguments": ""
                        }
                    }),
                )
                .unwrap();
        }
        let a = tools
            .accept(
                "response.function_call_arguments.delta",
                &json!({
                    "output_index": 0, "item_id": "fc-a", "delta": "{\"key\":"
                }),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(&a[..], [ChatEvent::ToolUseDelta(s)] if s == "{\"key\":"));
        assert!(
            tools
                .accept(
                    "response.function_call_arguments.delta",
                    &json!({
                        "output_index": 1, "item_id": "fc-b", "delta": "{\"key\":"
                    })
                )
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let a_tail = tools
            .accept(
                "response.function_call_arguments.done",
                &json!({
                    "output_index": 0, "item_id": "fc-a", "arguments": "{\"key\":\"alpha\"}"
                }),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(&a_tail[..], [ChatEvent::ToolUseDelta(s)] if s == "\"alpha\"}"));
        tools
            .accept(
                "response.function_call_arguments.done",
                &json!({
                    "output_index": 1, "item_id": "fc-b", "arguments": "{\"key\":\"beta\"}"
                }),
            )
            .unwrap();
        let second = tools.finish();
        assert!(matches!(&second[..], [
            ChatEvent::ToolUseStart { id, name, .. }, ChatEvent::ToolUseDelta(first),
            ChatEvent::ToolUseDelta(last)
        ] if id == "call-b" && name == "lookup" && first == "{\"key\":" && last == "\"beta\"}"));
    }

    #[test]
    fn 工具参数标识冲突或最终快照不匹配时失败() {
        let mut tools = ResponseTools::default();
        tools
            .accept(
                "response.output_item.added",
                &json!({
                    "output_index": 0, "item": {
                        "type": "function_call", "id": "fc-a", "call_id": "call-a", "name": "lookup"
                    }
                }),
            )
            .unwrap();
        assert!(
            tools
                .accept(
                    "response.function_call_arguments.delta",
                    &json!({
                        "output_index": 0, "item_id": "other", "delta": "{}"
                    })
                )
                .is_err()
        );
        tools
            .accept(
                "response.function_call_arguments.delta",
                &json!({
                    "output_index": 0, "item_id": "fc-a", "delta": "{\"key\":"
                }),
            )
            .unwrap();
        assert!(
            tools
                .accept(
                    "response.function_call_arguments.done",
                    &json!({
                        "output_index": 0, "item_id": "fc-a", "arguments": "{\"other\":1}"
                    })
                )
                .is_err()
        );
    }

    #[test]
    fn parse_completed_emits_usage_and_stop() {
        // 真实 wire 格式:usage 嵌套在 response 之下。
        let v = json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "input_tokens_details": {"cached_tokens": 3}
                }
            }
        });
        let evs = parse_responses_event("response.completed", &v);
        // 期望事件顺序：`[`Usage`, `MessageStop`]。
        assert!(matches!(
            evs[0],
            ChatEvent::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: 3,
                ..
            }
        ));
        assert!(matches!(evs[1], ChatEvent::MessageStop));
    }

    #[test]
    fn parse_unknown_event_yields_nothing() {
        let v = json!({"foo": "bar"});
        let evs = parse_responses_event("response.web_search.foo", &v);
        assert!(evs.is_empty());
    }

    #[test]
    fn parse_reasoning_text_delta_yields_thinking() {
        let v = json!({"delta": "thinking step"});
        let evs = parse_responses_event("response.reasoning_text.delta", &v);
        assert_eq!(evs.len(), 1);
        assert!(matches!(
            evs[0],
            ChatEvent::ThinkingDelta(ref s) if s == "thinking step"
        ));
    }

    #[test]
    fn parse_reasoning_summary_text_delta_yields_thinking() {
        let v = json!({"delta": "summary"});
        let evs = parse_responses_event("response.reasoning_summary_text.delta", &v);
        assert_eq!(evs.len(), 1);
        assert!(matches!(
            evs[0],
            ChatEvent::ThinkingDelta(ref s) if s == "summary"
        ));
    }

    #[test]
    fn user_and_tool_images_include_original_bytes() {
        use crate::request::{ChatMessage, ChatRequest, ContentBlock, ToolResult, UserContent};
        let image = || ContentBlock::Image {
            data: vec![0x89, b'P', b'N', b'G'],
            mime_type: "image/png".into(),
        };
        let req = ChatRequest {
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![image()],
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "c1".into(),
                    content: vec![ContentBlock::text("截图"), image()],
                    is_error: false,
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "c2".into(),
                    content: vec![],
                    is_error: false,
                }),
            ],
            ..Default::default()
        };
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        assert_eq!(
            wire["input"][0]["content"][0]["image_url"],
            "data:image/png;base64,iVBORw=="
        );
        assert_eq!(wire["input"][1]["output"][0]["text"], "截图");
        assert_eq!(
            wire["input"][1]["output"][1]["image_url"],
            "data:image/png;base64,iVBORw=="
        );
        // 无图片的空结果走纯字符串分支,并按空结果归一契约输出占位文本。
        assert_eq!(wire["input"][2]["output"], "(no output)");
    }

    #[test]
    fn responses_request_includes_instructions_and_input() {
        use crate::request::{ChatMessage, ChatRequest, SystemBlock, SystemBlocks, UserContent};
        let req = ChatRequest {
            model: "gpt-4o".into(),
            system: SystemBlocks(vec![SystemBlock {
                text: "be brief".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::Text { text: "hi".into() }],
            })],
            ..Default::default()
        };
        let r = ResponsesRequest::from(req);
        assert_eq!(r.instructions.as_deref(), Some("be brief"));
        // input 应有 1 条 user message,content 是字符串 "hi"(单文本块优化)。
        assert_eq!(r.input.len(), 1);
        assert_eq!(r.input[0]["role"], "user");
        assert_eq!(r.input[0]["content"], "hi");
        assert!(r.stream);
    }
    // ── v1.4 B1:text.format 映射 ────────────────────────────────

    #[test]
    fn responses_json_schema_sets_text_format() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "answer".into(),
                schema: serde_json::json!({"type": "object"}),
                strict: false,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        assert_eq!(wire["text"]["format"]["type"], "json_schema");
        assert_eq!(wire["text"]["format"]["name"], "answer");
        assert_eq!(wire["text"]["format"]["strict"], false);
    }

    #[test]
    fn responses_json_schema_sanitizes_name_and_downgrades_unfoldable_strict() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "bad.name 中文".into(),
                schema: serde_json::json!({"type": "array", "items": {"type": "string"}}),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        assert_eq!(wire["text"]["format"]["name"], "bad_name");
        assert_eq!(wire["text"]["format"]["strict"], false);
    }

    #[test]
    fn responses_refusal_delta_emits_error() {
        let evs =
            parse_responses_event("response.refusal.delta", &json!({"delta": "policy block"}));
        assert!(matches!(
            &evs[..],
            [ChatEvent::Error(LlmError::Provider { status: 200, message })]
                if message.contains("policy block")
        ));
    }

    #[test]
    fn responses_no_response_format_no_text() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            ..Default::default()
        };
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        assert!(wire.get("text").is_none());
    }
}

// ── v1.10 功能4:reasoning.effort 上 wire(按模型族钳制)──────────────
#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use crate::request::{ReasoningEffort, ThinkingConfig};

    fn req(model: &str, effort: ReasoningEffort) -> ChatRequest {
        ChatRequest {
            model: model.to_string(),
            thinking: Some(ThinkingConfig::OpenAIReasoning { effort }),
            ..Default::default()
        }
    }

    #[test]
    fn reasoning_effort_序列化为_effort_子对象并钳制() {
        // gpt-5.1 + ultra → 原样。
        let wire = serde_json::to_value(ResponsesRequest::from(req(
            "gpt-5.1",
            ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire["reasoning"]["effort"], "ultra");
        // qwen3 + ultra → 钳到 high。
        let wire_q = serde_json::to_value(ResponsesRequest::from(req(
            "qwen3-max",
            ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire_q["reasoning"]["effort"], "high");
        // deepseek + ultra → 钳到 max。
        let wire_d = serde_json::to_value(ResponsesRequest::from(req(
            "deepseek-chat",
            ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire_d["reasoning"]["effort"], "max");
    }

    #[test]
    fn 未设置thinking时不发reasoning字段() {
        let wire = serde_json::to_value(ResponsesRequest::from(ChatRequest {
            model: "gpt-5.1".into(),
            ..Default::default()
        }))
        .unwrap();
        assert!(wire.get("reasoning").is_none(), "历史请求体不变");
    }
}

#[cfg(test)]
mod system_fold_tests {
    use super::*;
    use crate::request::{ChatMessage, ContentBlock, SystemBlock, SystemBlocks, UserContent};

    /// 内联 System 折叠进顶层 `instructions`,input 里不再出现 system 条目。
    #[test]
    fn 内联system折叠进instructions() {
        let req = ChatRequest {
            model: "gpt-5".into(),
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![ContentBlock::text("第一问")],
                }),
                ChatMessage::System("压缩摘要".into()),
            ],
            system: SystemBlocks(vec![SystemBlock {
                text: "核心 prompt".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            ..Default::default()
        };
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        let instructions = wire["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("核心 prompt") && instructions.contains("压缩摘要"),
            "{instructions}"
        );
        let roles: Vec<&str> = wire["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        assert!(!roles.contains(&"system"), "input 不应含 system: {roles:?}");
        assert_eq!(roles, ["user"]);
    }

    #[test]
    fn responses_capabilities_advertise_caching_and_thinking() {
        let client = OpenAIResponsesClient::new(OpenAIResponsesConfig::default()).unwrap();
        let caps = client.capabilities();
        assert!(caps.tool_use);
        assert!(caps.prompt_caching);
        assert!(caps.extended_thinking);
        assert!(caps.vision);
        assert!(caps.json_mode);
    }

    #[test]
    fn reasoning_signature_previous_response_and_media_roundtrip() {
        let evs = parse_responses_event(
            "response.output_item.done",
            &serde_json::json!({
                "item": {
                    "type": "reasoning",
                    "encrypted_content": "enc-reason-xyz"
                }
            }),
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, ChatEvent::ThinkingSignature(s) if s == "enc-reason-xyz"))
        );

        let mut req = ChatRequest {
            model: "o3".into(),
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![
                        ContentBlock::Audio {
                            data: vec![1, 2, 3],
                            mime_type: "audio/wav".into(),
                        },
                        ContentBlock::Document {
                            data: b"%PDF".to_vec(),
                            mime_type: "application/pdf".into(),
                            filename: Some("spec.pdf".into()),
                            extracted_text: None,
                        },
                    ],
                }),
                ChatMessage::Assistant(crate::request::AssistantContent {
                    thinking: Some("step".into()),
                    thinking_signature: Some("enc-reason-xyz".into()),
                    text: Some("done".into()),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        };
        req.metadata
            .insert("previous_response_id".into(), "resp-0".into());
        let wire = serde_json::to_value(ResponsesRequest::from(req)).unwrap();
        assert_eq!(wire["previous_response_id"], "resp-0");
        assert_eq!(wire["input"][0]["content"][0]["type"], "input_audio");
        assert_eq!(wire["input"][0]["content"][1]["type"], "input_file");
        assert_eq!(wire["input"][1]["type"], "reasoning");
        assert_eq!(wire["input"][1]["encrypted_content"], "enc-reason-xyz");
    }
}
