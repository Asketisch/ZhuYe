//! Anthropic provider —— Messages 流式 + prompt 缓存。
//!
//! 请求体:`POST /v1/messages`,`stream: true`。解析 SSE 事件流
//! (类型化事件如 `message_start`、`content_block_start`、
//! `content_block_delta`、`message_delta`、`message_stop`)。

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eventsource_stream::EventStream;
use futures::{Stream, StreamExt};
use reqwest::Response;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::auth::{
    CredentialAuthResolver, HeaderAuthKind, apply_resolved_auth, resolve_endpoint_url,
    send_with_auth_retry,
};

use crate::capabilities::Capabilities;
use crate::client::ModelClient;
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::{
    CacheControl, CacheControlKind, CacheTtl, ChatMessage, ChatRequest, ContentBlock,
    EMPTY_TOOL_RESULT_PLACEHOLDER, ThinkingConfig, ToolSpec, non_empty_tool_text,
};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// M8:尾部需要附加 `cache_control: ephemeral` 的工具数。
/// Anthropic 单次请求最多支持 4 个 cache breakpoint;我们保留最后一个给
/// system prompt,剩余 3 个用于工具定义。
const CACHE_TAIL_TOOLS: usize = 3;

#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub api_key: String,
    pub base_url: Option<String>,
    pub timeout: Duration,
    /// `[anthropic] temperature` 段配置的默认采样温度。请求侧
    /// 显式值优先;`None` 不发送该字段(provider 默认)。
    pub temperature: Option<f32>,
    /// `[anthropic] max_tokens` 段配置的默认输出上限。请求侧
    /// 显式值优先;`None` 回落 provider 默认(4096)。
    pub max_tokens: Option<u32>,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: None,
            // 语义为「建连 + 读空闲」双层超时(见 `stream_http_client`),
            // 非整请求总时长;120s 覆盖思考期静默窗口并允许上层完整 10 次重试。
            timeout: crate::providers::DEFAULT_STREAM_READ_TIMEOUT,
            temperature: None,
            max_tokens: None,
        }
    }
}

pub struct AnthropicClient {
    config: AnthropicConfig,
    http: reqwest::Client,
    auth_resolver: Option<Arc<dyn CredentialAuthResolver>>,
}

impl AnthropicClient {
    pub fn new(config: AnthropicConfig) -> Result<Self, LlmError> {
        let http = super::stream_http_client(config.timeout)?;
        Ok(Self {
            config,
            http,
            auth_resolver: None,
        })
    }

    /// 挂载动态凭据解析器（支持 OAuth 自动续期与动态端点覆盖）。
    pub fn with_auth_resolver(mut self, resolver: Arc<dyn CredentialAuthResolver>) -> Self {
        self.auth_resolver = Some(resolver);
        self
    }
}

/// 拼接模型清单端点(与 chat 端点同一套版本段规则):官方
/// `https://api.anthropic.com` → `…/v1/models`;base 已含 `/v1` 时不
/// 重复追加(与桌面端 `build_models_url` 同口径)。
fn models_endpoint(base: &str) -> String {
    crate::providers::join_versioned_endpoint(base.trim_end_matches('/'), "/models")
}

#[async_trait]
impl ModelClient for AnthropicClient {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn provider_kind(&self) -> crate::ProviderKind {
        crate::ProviderKind::Anthropic
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            prompt_caching: true,
            extended_thinking: true,
            vision: true,
            json_mode: true, // via tool-forced JSON
            system_blocks: true,
        }
    }

    fn warming_replayable(&self, request: &ChatRequest) -> bool {
        // 显式 thinking(`Enabled { budget_tokens }`)不可重放:Anthropic
        // 要求 `max_tokens > budget_tokens`,1-token 重放会被 API 直接
        // 拒绝(budget 与 max_tokens 虽然解耦,但这个约束无法绕过 ——
        // 保温重放只能改 max_tokens,不能动 thinking 配置,否则缓存键
        // 就变了)。wire 上 `OpenAIReasoning` 映射为 thinking = None
        // (见 `AnthropicRequest::from`),不受影响,仍然可重放。
        !matches!(request.thinking, Some(ThinkingConfig::Enabled { .. }))
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        // v1.4 B1:结构化输出经强制工具调用实现，仅在 JsonObject 或根为 object 的
        // JsonSchema 时启用工具注入与流侧解包（非 object 根改为提示词兜底，防止 Anthropic 400）。
        let structured_tool_name = resolve_anthropic_structured_tool_name(
            request.response_format.as_ref(),
            &request.tools,
        );
        // provider 段配置的 temperature / max_tokens 作为默认值回填
        // (请求侧显式值优先)。
        let mut request = request;
        crate::providers::apply_request_param_defaults(
            &mut request,
            self.config.temperature,
            self.config.max_tokens,
        );
        // 修复原因/依据：若 provider 默认配置了较小的 `max_tokens`（如 2048）而本次请求携带
        // 较高 `ThinkingConfig::Enabled { budget_tokens }`，发 wire 前必须确保 `max_tokens > budget_tokens`。
        if let Some(ThinkingConfig::Enabled { budget_tokens }) = &request.thinking
            && request.max_tokens.is_some_and(|m| m <= *budget_tokens)
        {
            request.max_tokens = Some(budget_tokens.saturating_add(4096));
        }
        let body: Value = serde_json::to_value(AnthropicRequest::from(request))
            .map_err(|e| LlmError::Internal(e.to_string()))?;

        let payload_str = body.to_string();
        let response = send_with_auth_retry(
            &self.config.api_key,
            self.auth_resolver.as_ref(),
            &cancel,
            |auth| {
                let effective_base = auth
                    .base_url_override
                    .as_deref()
                    .or(self.config.base_url.as_deref());
                let is_official = effective_base.is_none_or(|u| {
                    reqwest::Url::parse(u)
                        .ok()
                        .and_then(|p| p.host_str().map(str::to_ascii_lowercase))
                        .is_some_and(|h| h == "api.anthropic.com")
                });
                let base = effective_base.unwrap_or(DEFAULT_BASE_URL);
                let url = resolve_endpoint_url(base, "/messages", auth.request_profile);
                let kind = if is_official {
                    HeaderAuthKind::XApiKey
                } else {
                    HeaderAuthKind::Bearer
                };
                let req = self
                    .http
                    .post(&url)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .header("Content-Type", "application/json")
                    .header("Accept", "text/event-stream")
                    .body(payload_str.clone());
                Ok(apply_resolved_auth(req, kind, auth))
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
        let response = crate::providers::ensure_sse_response(response, "v1/messages").await?;

        if let Some(tool_name) = structured_tool_name {
            Ok(Box::pin(unwrap_structured_output(
                stream_sse(response, cancel),
                tool_name,
            )))
        } else {
            Ok(Box::pin(stream_sse(response, cancel)))
        }
    }

    /// 拉取 Anthropic 兼容的模型清单(`GET {base}/v1/models`)。
    ///
    /// 此前本 provider 走 trait 默认实现(`Ok(None)` = 无清单端点),
    /// anthropic 格式的接入(内置段与 `[[provider_group]]` endpoint =
    /// anthropic,含 Magpie / 第三方路由网关等)在引擎内
    /// **连模型清单都拿不到** —— `model = "free"` 动态值与
    /// `zhuye models list` 对这类端点全部失效。桌面端此前用直连 HTTP
    /// 补了这个缺口,现在引擎侧对齐,两侧口径一致。
    ///
    /// 语义对齐 `OpenAIClient::list_models`:
    /// - 空 key **不发**认证头(免 Key 的本地网关);
    /// - 404/405 → `Ok(None)`(端点不提供清单,诚实降级);
    /// - URL 拼接复用 `join_versioned_endpoint`(base 已含 `/v1` 不重复追加,
    ///   与桌面端 `build_models_url` 同口径)。
    async fn list_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Option<Vec<ModelInfo>>, LlmError> {
        let response = send_with_auth_retry(
            &self.config.api_key,
            self.auth_resolver.as_ref(),
            &cancel,
            |auth| {
                let effective_base = auth
                    .base_url_override
                    .as_deref()
                    .or(self.config.base_url.as_deref());
                let is_official = effective_base.is_none_or(|u| {
                    reqwest::Url::parse(u)
                        .ok()
                        .and_then(|p| p.host_str().map(str::to_ascii_lowercase))
                        .is_some_and(|h| h == "api.anthropic.com")
                });
                let url = models_endpoint(effective_base.unwrap_or(DEFAULT_BASE_URL));
                let kind = if is_official {
                    HeaderAuthKind::XApiKey
                } else {
                    HeaderAuthKind::Bearer
                };
                let req = self
                    .http
                    .get(&url)
                    .header("Accept", "application/json")
                    .header("anthropic-version", ANTHROPIC_VERSION);
                Ok(apply_resolved_auth(req, kind, auth))
            },
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            // 404/405 = 该端点没有清单能力,诚实降级;其余状态是真实故障。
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
        // 响应形状与 OpenAI 兼容清单同为 `{"data":[...]}`(条目字段为
        // id / display_name / type 等),字段探测解析器直接复用:
        // anthropic 端点不报 context_window / pricing 时对应项为 None,
        // 不编造。
        Ok(Some(crate::providers::openai::parse_model_listing(&body)))
    }
}

/// 仅对 `JsonObject` / `JsonSchema` 启用 `structured_output` 流解包（`Text` 显式纯文本不包装）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_structured_response_format(rf: Option<&crate::request::ResponseFormat>) -> bool {
    crate::structured_json::is_structured_format(rf)
}

/// v1.4 B1:结构化输出内部工具默认名(`AnthropicRequest::from` 注入,
/// 本函数的流适配层据此拦截解包)。
pub(crate) const STRUCTURED_OUTPUT_TOOL: &str = "structured_output";
/// 当调用方已占用 `structured_output` 时回退的内部工具名前缀。
const STRUCTURED_OUTPUT_TOOL_FALLBACK: &str = "__zhuye_structured_output";

/// 判断是否可将本次 `response_format` 映射为 Anthropic 工具注入并避开与业务工具重名。
///
/// 修复原因/依据：Anthropic 工具 `input_schema` 强制要求根为 `type: "object"`，
/// 且工具名必须全局唯一；非 object 根或重名若直接注入将触发 HTTP 400。
fn resolve_anthropic_structured_tool_name(
    rf: Option<&crate::request::ResponseFormat>,
    caller_tools: &[ToolSpec],
) -> Option<String> {
    let eligible = match rf {
        Some(crate::request::ResponseFormat::JsonObject) => true,
        Some(crate::request::ResponseFormat::JsonSchema { schema, .. }) => {
            schema.get("type").and_then(Value::as_str) == Some("object")
        }
        Some(crate::request::ResponseFormat::Text) | None => false,
    };
    if !eligible {
        return None;
    }
    let has_name = |candidate: &str| caller_tools.iter().any(|t| t.name() == candidate);
    if !has_name(STRUCTURED_OUTPUT_TOOL) {
        return Some(STRUCTURED_OUTPUT_TOOL.to_string());
    }
    let mut seq = 1u32;
    loop {
        let candidate = if seq == 1 {
            STRUCTURED_OUTPUT_TOOL_FALLBACK.to_string()
        } else {
            format!("{STRUCTURED_OUTPUT_TOOL_FALLBACK}_{seq}")
        };
        if !has_name(&candidate) {
            return Some(candidate);
        }
        seq = seq.saturating_add(1);
    }
}

/// v1.4 B1:流侧解包 —— 把强制结构化输出工具调用的参数还原为普通文本输出。
///
/// 修复原因/依据：
/// 1. 收到其它工具的 `ToolUseStart` 时必须立刻重置 `capturing = false`，防止并行工具
///    回放时（如 `state.tools.finish()`）把业务工具的参数分片吞进结构化 JSON；
/// 2. 暂存普通 `ContentDelta`，当本步实际调用了结构化工具且产出了非空 JSON 时丢弃
///    前置散文，避免 `"好的，如下：{...}"` 污染最终 JSON；
/// 3. 读取 `ToolUseStart.input_json`，兼容首帧直接携带完整 `input` 且无 delta 的网关。
fn unwrap_structured_output<S>(
    inner: S,
    tool_name: String,
) -> impl Stream<Item = Result<ChatEvent, LlmError>> + Send
where
    S: Stream<Item = Result<ChatEvent, LlmError>> + Send,
{
    async_stream::stream! {
        let mut inner = Box::pin(inner);
        let mut capturing = false;
        let mut saw_structured = false;
        let mut json = String::new();
        let mut pending_text: Vec<String> = Vec::new();
        while let Some(item) = inner.next().await {
            let ev = match item {
                Ok(e) => e,
                Err(e) => {
                    yield Err(e);
                    continue;
                }
            };
            match ev {
                ChatEvent::ToolUseStart {
                    name, input_json, ..
                } if name == tool_name => {
                    capturing = true;
                    saw_structured = true;
                    json.clear();
                    if !input_json.is_empty() {
                        json.push_str(&input_json);
                    }
                }
                ChatEvent::ToolUseStart {
                    id,
                    name,
                    input_json,
                } => {
                    capturing = false;
                    yield Ok(ChatEvent::ToolUseStart {
                        id,
                        name,
                        input_json,
                    });
                }
                ChatEvent::ToolUseDelta(d) if capturing => {
                    json.push_str(&d);
                }
                ChatEvent::ContentDelta(t) => {
                    pending_text.push(t);
                }
                ChatEvent::MessageStop => {
                    if saw_structured && !json.is_empty() {
                        pending_text.clear();
                        yield Ok(ChatEvent::ContentDelta(std::mem::take(&mut json)));
                    } else {
                        for chunk in pending_text.drain(..) {
                            yield Ok(ChatEvent::ContentDelta(chunk));
                        }
                    }
                    capturing = false;
                    saw_structured = false;
                    yield Ok(ChatEvent::MessageStop);
                }
                ChatEvent::MessageStopTruncated { stop_reason } => {
                    if saw_structured && !json.is_empty() {
                        pending_text.clear();
                        yield Ok(ChatEvent::ContentDelta(std::mem::take(&mut json)));
                    } else {
                        for chunk in pending_text.drain(..) {
                            yield Ok(ChatEvent::ContentDelta(chunk));
                        }
                    }
                    capturing = false;
                    saw_structured = false;
                    yield Ok(ChatEvent::MessageStopTruncated { stop_reason });
                }
                other => yield Ok(other),
            }
        }
    }
}

fn classify_status(status: u16, body: &str, headers: &reqwest::header::HeaderMap) -> LlmError {
    match status {
        // 修复原因/依据：与 google.rs / ollama.rs 口径对齐，403 与 401 同属凭据鉴权失败，支持冷却并切至备用凭据。
        401 | 403 => LlmError::Auth,
        429 => {
            // v1.12 智能切换:429 + 耗尽文案(如 usage_limit_reached)按耗尽
            // 处理 —— RateLimited 会丢掉 body,下游 classify_action 无从
            // 识别「用完了」。映射为 Provider{429} 交统一耗尽分类。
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
        // 修复原因/依据：兼容 Anthropic 兼容网关的上下文超长文案变体。
        400 if body.contains("prompt is too long")
            || body.contains("context_length_exceeded")
            || body.contains("maximum context length")
            || body.contains("too many tokens") =>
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

// ── SSE → ChatEvent 解析 ──────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct StreamState {
    /// 只有 message_stop 才代表正常结束。
    finished: bool,
    /// 当前 content block 是否为 thinking 块。
    in_thinking: bool,
    /// 线缆原始 input tokens(取自 `message_start.message.usage.input_tokens`)。
    /// **注意**:Anthropic 只报「既未从缓存读出、也未为缓存写入」的部分,
    /// **不含**下面两个缓存分段;发射 `ChatEvent::Usage` 时才折入
    /// (见 `fold_cache_segments`)。
    input_tokens: u32,
    /// 累计 output tokens(由 `message_delta.usage.output_tokens` 更新)。
    output_tokens: u32,
    /// 已缓存 input tokens(取自 `message_start.message.usage.cache_read_input_tokens`)。
    /// 缓存读折扣段;折入后是 `input_tokens` 的子集。
    cached_tokens: u32,
    /// M8:cache_creation input tokens(取自
    /// `message_start.message.usage.cache_creation_input_tokens`)。
    /// 缓存写计费段;折入后是 `input_tokens` 的子集。
    cache_write_tokens: u32,
    /// Usage 事件是否已发出(我们在 message_stop 时统一发一次)。
    usage_emitted: bool,
    /// `message_delta.delta.stop_reason`(如 `end_turn`、`max_tokens`、
    /// `tool_use`、`stop_sequence`)。在 `message_stop` 事件触发时,
    /// 若输出触达 `max_tokens`,据此上报 `MessageStopTruncated`;
    /// 引擎据此自动续接被截断的回合。
    stop_reason: Option<String>,
    /// Anthropic content block 可按 index 交错;内部事件只表示当前工具,
    /// 因此缓冲除首个工具外的参数分片,消息结束前按出现顺序输出。
    tools: AnthropicTools,
}

fn stream_sse(
    response: Response,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<ChatEvent, LlmError>> + Send {
    let byte_stream = super::strip_sse_bom(response.bytes_stream());
    let mut sse = EventStream::new(byte_stream).peekable();
    let mut state = StreamState::default();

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
                        if !state.finished {
                            yield Err(LlmError::SseParse("Anthropic 流在 message_stop 前结束".into()));
                        }
                        return;
                    };
                    let evt = match item {
                        Ok(ev) => ev,
                        Err(e) => {
                            yield Err(LlmError::SseParse(e.to_string()));
                            return;
                        }
                    };
                    // event 字段位于 evt.event;数据位于 evt.data
                    for ev in parse_sse_event(&evt.event, &evt.data, &mut state) {
                        yield Ok(ev);
                    }
                    if evt.event == "error" {
                        return;
                    }
                }
            }
        }
    }
}

fn parse_sse_event(event: &str, data: &str, state: &mut StreamState) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    let v: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => {
            // 无法解析的错误事件也必须显式失败;未知事件继续兼容忽略。
            if event == "error" {
                return vec![ChatEvent::Error(LlmError::SseParse(format!(
                    "Anthropic 错误事件 JSON 无效: {e}"
                )))];
            }
            return vec![];
        }
    };
    match event {
        "message_start" => {
            let id = v
                .pointer("/message/id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let model = v
                .pointer("/message/model")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(input) = v
                .pointer("/message/usage/input_tokens")
                .and_then(|x| x.as_u64())
            {
                state.input_tokens = input as u32;
            }
            if let Some(cached) = v
                .pointer("/message/usage/cache_read_input_tokens")
                .and_then(|x| x.as_u64())
            {
                state.cached_tokens = cached as u32;
            }
            // M8:采集 cache_creation 段(按 write 档倍率计费,与 cache_read 折扣段不同)。
            if let Some(write) = v
                .pointer("/message/usage/cache_creation_input_tokens")
                .and_then(|x| x.as_u64())
            {
                state.cache_write_tokens = write as u32;
            }
            if let Some(output) = v
                .pointer("/message/usage/output_tokens")
                .and_then(|x| x.as_u64())
            {
                state.output_tokens = output as u32;
            }
            out.push(ChatEvent::MessageStart { id, model });
        }
        "content_block_start" => {
            let block_type = v
                .pointer("/content_block/type")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            state.in_thinking = block_type == "thinking";
            if block_type == "redacted_thinking"
                && let Some(data) = v
                    .pointer("/content_block/data")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
            {
                out.push(ChatEvent::RedactedThinking(data.to_string()));
            }
            if block_type == "tool_use" {
                let id = v
                    .pointer("/content_block/id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = v
                    .pointer("/content_block/name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let index = v.get("index").and_then(Value::as_u64);
                // 修复原因/依据：部分 Anthropic 兼容网关会在 content_block_start 中直接携带
                // 完整 `content_block.input` 对象而不发送 `input_json_delta`；仅在非空对象时
                // 透传，兼容标准 Anthropic 空占位 `{}`。
                let initial_input = v
                    .pointer("/content_block/input")
                    .filter(|val| val.as_object().is_some_and(|m| !m.is_empty()))
                    .and_then(|val| serde_json::to_string(val).ok())
                    .unwrap_or_default();
                out.extend(
                    state
                        .tools
                        .start_with_input(index, &id, &name, initial_input),
                );
            }
        }
        "content_block_delta" => {
            let delta_type = v
                .pointer("/delta/type")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            match delta_type {
                "text_delta" => {
                    if let Some(text) = v.pointer("/delta/text").and_then(|x| x.as_str()) {
                        out.push(ChatEvent::ContentDelta(text.to_string()));
                    }
                }
                "input_json_delta" => {
                    if let Some(partial) = v.pointer("/delta/partial_json").and_then(|x| x.as_str())
                    {
                        let index = v.get("index").and_then(Value::as_u64);
                        out.extend(state.tools.delta(index, partial));
                    }
                }
                "thinking_delta" => {
                    if let Some(text) = v.pointer("/delta/thinking").and_then(|x| x.as_str()) {
                        out.push(ChatEvent::ThinkingDelta(text.to_string()));
                    }
                }
                "signature_delta" => {
                    if let Some(sig) = v.pointer("/delta/signature").and_then(|x| x.as_str())
                        && !sig.is_empty()
                    {
                        out.push(ChatEvent::ThinkingSignature(sig.to_string()));
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            state.in_thinking = false;
        }
        "message_delta" => {
            if let Some(output) = v.pointer("/usage/output_tokens").and_then(|x| x.as_u64()) {
                state.output_tokens = output as u32;
            }
            // 部分网关(如本地 magpie/vLLM 桥)的 `message_start.message.usage`
            // 里 input_tokens 恒为 0,真实值在尾帧 `message_delta.usage` 才给出
            // —— 这里覆盖采集(仅非 0 时,避免把 start 帧已读到的真值冲掉)。
            if let Some(input) = v
                .pointer("/usage/input_tokens")
                .and_then(|x| x.as_u64())
                .filter(|n| *n > 0)
            {
                state.input_tokens = input as u32;
            }
            if let Some(cached) = v
                .pointer("/usage/cache_read_input_tokens")
                .and_then(|x| x.as_u64())
                .filter(|n| *n > 0)
            {
                state.cached_tokens = cached as u32;
            }
            if let Some(write) = v
                .pointer("/usage/cache_creation_input_tokens")
                .and_then(|x| x.as_u64())
                .filter(|n| *n > 0)
            {
                state.cache_write_tokens = write as u32;
            }
            // 采集 stop_reason;后续的 `message_stop` 事件据此区分是否被 max_tokens 截断。
            if let Some(reason) = v
                .pointer("/delta/stop_reason")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                state.stop_reason = Some(reason.to_string());
            }
            // 在 message_delta 阶段发出最终的 Usage 事件(message_stop 紧随其后)。
            if !state.usage_emitted {
                // Anthropic 线缆的 `input_tokens` **不含**两个缓存分段,而引擎
                // 契约要求 `cached` / `cache_write` 是 `input_tokens` 的子集
                // —— 折入后再上报,否则 `cached > input` 会让缓存命中率算出
                // > 100% 的荒谬值,计价与上下文占用也会一并低报。
                out.push(ChatEvent::Usage {
                    input_tokens: zhuye_protocol::TokenUsage::fold_cache_segments(
                        state.input_tokens,
                        state.cached_tokens,
                        state.cache_write_tokens,
                    ),
                    output_tokens: state.output_tokens,
                    cached_tokens: state.cached_tokens,
                    cache_write_tokens: state.cache_write_tokens,
                });
                state.usage_emitted = true;
            }
        }
        "message_stop" => {
            state.finished = true;
            out.extend(state.tools.finish());
            // `max_tokens` ⇒ 输出在生成中途被截断;以独立事件上报,
            // 让引擎自动续接被截断的回合。
            if state.stop_reason.as_deref() == Some("max_tokens") {
                out.push(ChatEvent::MessageStopTruncated {
                    stop_reason: "max_tokens".to_string(),
                });
            } else {
                out.push(ChatEvent::MessageStop);
            }
        }
        "error" => {
            // Anthropic 可在 HTTP 200 的事件流中报告错误,必须交给
            // 路由器处理,不能把错误流当成成功的空回复。
            let kind = v
                .pointer("/error/type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let message = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let retry_after_ms = v
                .pointer("/error/retry_after_ms")
                .and_then(Value::as_u64)
                .unwrap_or(1000);
            let error = match kind {
                "overloaded_error" => LlmError::Overloaded { retry_after_ms },
                "rate_limit_error" => LlmError::RateLimited { retry_after_ms },
                "authentication_error" => LlmError::Auth,
                "invalid_request_error" => LlmError::InvalidRequest {
                    message: message.to_owned(),
                },
                "permission_error" => LlmError::Provider {
                    status: 403,
                    message: message.to_owned(),
                },
                "not_found_error" => LlmError::Provider {
                    status: 404,
                    message: message.to_owned(),
                },
                _ => LlmError::Provider {
                    status: 500,
                    message: format!("Anthropic 流错误 {kind}: {message}"),
                },
            };
            out.push(ChatEvent::Error(error));
        }
        _ => {
            // ping / 其它未知类型化事件 —— 忽略
        }
    }
    out
}

/// 按 Anthropic content block index 归属并行工具参数。
#[derive(Debug, Default)]
struct AnthropicTools {
    calls: Vec<AnthropicTool>,
}

#[derive(Debug)]
struct AnthropicTool {
    index: u64,
    id: String,
    name: String,
    initial_input: String,
    chunks: Vec<String>,
    started: bool,
}

impl AnthropicTools {
    fn start_with_input(
        &mut self,
        index: Option<u64>,
        id: &str,
        name: &str,
        initial_input: String,
    ) -> Vec<ChatEvent> {
        let Some(index) = index else {
            return vec![anthropic_parse_error("工具 content_block_start 缺少 index")];
        };
        if id.is_empty() || name.is_empty() {
            return vec![anthropic_parse_error(
                "工具 content_block_start 缺少 id 或 name",
            )];
        }
        if self
            .calls
            .iter()
            .any(|call| call.index == index || call.id == id)
        {
            return vec![anthropic_parse_error(
                "工具 content_block 的 index 或 id 重复",
            )];
        }
        let started = self.calls.is_empty();
        let mut events = Vec::new();
        if started {
            events.push(ChatEvent::ToolUseStart {
                id: id.to_owned(),
                name: name.to_owned(),
                input_json: initial_input.clone(),
            });
        }
        self.calls.push(AnthropicTool {
            index,
            id: id.to_owned(),
            name: name.to_owned(),
            initial_input,
            chunks: Vec::new(),
            started,
        });
        events
    }

    fn delta(&mut self, index: Option<u64>, partial: &str) -> Vec<ChatEvent> {
        if partial.is_empty() {
            return Vec::new();
        }
        let Some(index) = index else {
            return vec![anthropic_parse_error("工具 content_block_delta 缺少 index")];
        };
        let Some(slot) = self.calls.iter().position(|call| call.index == index) else {
            return vec![anthropic_parse_error(
                "工具参数增量找不到对应 content_block",
            )];
        };
        self.calls[slot].chunks.push(partial.to_owned());
        if slot == 0 && self.calls[slot].started {
            vec![ChatEvent::ToolUseDelta(partial.to_owned())]
        } else {
            Vec::new()
        }
    }

    fn finish(&mut self) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        for call in self.calls.iter_mut().skip(1) {
            events.push(ChatEvent::ToolUseStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input_json: call.initial_input.clone(),
            });
            events.extend(call.chunks.drain(..).map(ChatEvent::ToolUseDelta));
            call.started = true;
        }
        self.calls.clear();
        events
    }
}

fn anthropic_parse_error(message: &str) -> ChatEvent {
    ChatEvent::Error(LlmError::SseParse(message.to_owned()))
}

// ── ChatRequest → Anthropic 请求体 转换 ────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct AnthropicRequest {
    model: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Value>,
    messages: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop_sequences: Vec<String>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
    /// v1.4 B1:结构化输出的强制工具选择(`{"type":"tool","name":
    /// "structured_output"}`)。`None` 不序列化,历史请求体不变。
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
}

impl From<ChatRequest> for AnthropicRequest {
    /// 对测试 / snapshot 公开。生产代码走 `AnthropicClient::stream`。
    fn from(mut req: ChatRequest) -> Self {
        // 防御性折叠内联 System(主路径已在 `model_call` 折叠,幂等)。
        // Anthropic 的 system 是顶层字段,`push_message` 会丢弃内联 System
        // —— 压缩摘要/hook 注入内容会直接消失;先折叠才能保住内容,
        // 也让 `cache_control.after_message_index` 与实际消息下标对齐。
        req.fold_system_messages();
        // 断点 TTL 的唯一事实源:请求层写入的配置意图(`inject_cache_control`
        // 按 `ZHUYE_CACHE_TTL` 写入,默认 1h)。消息锚点断点逐条携带 ttl;
        // 工具尾部断点与 system 兜底断点沿用同一配置。修复:此前消息锚点 /
        // 工具尾部 / system 兜底三处硬编码 "5m",配置 TTL 只落在显式携带
        // cache_control 的 system 块一处 —— 默认配置下每回合增长的消息
        // 前缀只有 5 分钟寿命,长生命周期设计的意图没有传导到 wire。
        let configured_ttl = req
            .cache_control
            .first()
            .map(|b| b.ttl)
            .or_else(|| {
                req.system
                    .0
                    .iter()
                    .rev()
                    .find_map(|b| b.cache_control.as_ref().and_then(|c| c.ttl))
            })
            .unwrap_or(CacheTtl::FiveMinutes);
        let ttl_str = match configured_ttl {
            CacheTtl::FiveMinutes => "5m",
            CacheTtl::OneHour => "1h",
        };
        // 在最后一块 system block 上注入 cache_control(若尚无)。
        let mut system_blocks: Vec<Value> = req
            .system
            .0
            .iter()
            .map(|b| {
                let mut v = serde_json::json!({"type": "text", "text": b.text});
                if let Some(cc) = b.cache_control {
                    v["cache_control"] = cache_control_json(cc);
                }
                v
            })
            .collect();
        let mut bp_count = system_blocks
            .iter()
            .filter(|v| v.get("cache_control").is_some())
            .count();
        if !system_blocks.is_empty()
            && bp_count < 4
            && system_blocks
                .last()
                .and_then(|v| v.get("cache_control"))
                .is_none()
        {
            let cc = serde_json::json!({"type": "ephemeral", "ttl": ttl_str});
            system_blocks.last_mut().unwrap()["cache_control"] = cc;
            bp_count += 1;
        }

        // 构造 messages
        let mut messages = Vec::new();
        for m in req.messages {
            push_message(m, &mut messages);
        }

        // M8:对 prompt 中靠后的 N 条 message content blocks 附加
        // `cache_control: ephemeral`(由上游 `zhuye_prompt::inject_cache_control`
        // 写入 `req.cache_control: Vec<CacheBreak>`)。跳过 thinking 块
        // —— Anthropic API 拒绝在 thinking 内容上设置 cache_control。
        // TTL 逐断点取请求层写入的配置值(见上方 configured_ttl)。
        // v1.x:`cache_skip_write`(compact 摘要请求,借鉴同类 agent 的
        // skipCacheWrite 做法)—— 不在 compact prompt 消息上落写锚点,等效
        // 「锚点前移到 compact prompt 之前的真实上下文」:压缩前最后一次
        // 全上下文读吃满存量缓存,只付尾部增量写入。system 断点保留
        // (前缀与主循环一致,天然命中)。
        let skip_cache_write =
            req.metadata.get("cache_skip_write").map(String::as_str) == Some("true");
        let mut message_break_indices: Vec<usize> = req
            .cache_control
            .iter()
            .map(|b| b.after_message_index)
            .filter(|&i| i < messages.len())
            .collect();
        message_break_indices.sort_unstable();
        message_break_indices.dedup();
        // 修复原因/依据：Anthropic API 硬限制单请求最多 4 个 cache_control 断点，
        // 若 system + message + tail tools 超过 4 个会直接返回 HTTP 400。
        let reserve_tool_bp = usize::from(
            !req.tools.is_empty()
                && !skip_cache_write
                && req.metadata.get("cache_break_tool").map(String::as_str) == Some("true"),
        );
        if !message_break_indices.is_empty() && !skip_cache_write {
            let msg_budget = 4usize.saturating_sub(bp_count + reserve_tool_bp);
            for idx in message_break_indices.into_iter().rev().take(msg_budget) {
                if let Some(msg) = messages.get_mut(idx) {
                    attach_cache_break_to_message(msg, req.thinking.is_some(), ttl_str);
                    bp_count += 1;
                }
            }
        }

        // 工具定义(Anthropic 没有 `type:"function"` 外层)
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| match t {
                ToolSpec::Function {
                    name,
                    description,
                    parameters,
                } => serde_json::json!({
                    "name": name,
                    "description": description,
                    "input_schema": parameters,
                }),
            })
            .collect();

        // M8:尾部工具附加 `cache_control: ephemeral`(由 `caching.rs`
        // 通过 `req.metadata["cache_break_tool"]` 标记启用)，受总断点上限 4 约束。
        if !tools.is_empty()
            && !skip_cache_write
            && bp_count < 4
            && req.metadata.get("cache_break_tool").map(String::as_str) == Some("true")
        {
            let remaining = 4usize.saturating_sub(bp_count);
            let take_n = CACHE_TAIL_TOOLS.min(remaining).min(tools.len());
            let start = tools.len().saturating_sub(take_n);
            for t in &mut tools[start..] {
                t["cache_control"] = serde_json::json!({"type": "ephemeral", "ttl": ttl_str});
            }
        }

        // v1.4 B1:结构化输出 —— Anthropic 无原生 response_format,经强制
        // 工具调用实现:注入结构化工具(避开与业务工具重名)+ `tool_choice`。
        // 修复原因/依据：
        // 1. 启用 extended thinking 时 Anthropic API 拒绝 forced `tool_choice`
        //    （HTTP 400），即使 `!had_caller_tools` 也必须降为 `auto` 并补提示；
        // 2. 非 `object` 根 `JsonSchema` 无法作为 Anthropic 工具 `input_schema`，
        //    改为在消息尾部注入纯 JSON schema 指令避免 400；
        // 3. `fold_schema_with_strict_opts(..., false)` 不向 `input_schema.description`
        //    重复写入说明，仅放在工具 `description` 一处。
        let had_caller_tools = !tools.is_empty();
        let thinking_enabled = matches!(req.thinking, Some(ThinkingConfig::Enabled { .. }));
        let structured_tool_name =
            resolve_anthropic_structured_tool_name(req.response_format.as_ref(), &req.tools);
        let tool_choice = match (&req.response_format, structured_tool_name) {
            (
                Some(crate::request::ResponseFormat::JsonSchema {
                    name,
                    schema,
                    strict,
                }),
                Some(tool_name),
            ) => {
                let folded =
                    crate::schema_fold::fold_schema_with_strict_opts(schema, *strict, false);
                let safe_name = crate::structured_json::sanitize_schema_name(name);
                tools.push(serde_json::json!({
                    "name": tool_name,
                    "description": format!("Output the final answer as a JSON value conforming to this schema ({safe_name}).{}", folded.notes),
                    "input_schema": folded.schema,
                }));
                if thinking_enabled {
                    append_anthropic_user_reminder(
                        &mut messages,
                        format!(
                            "<system-reminder>Submit your final JSON answer by calling the `{tool_name}` tool conforming to schema `{safe_name}`.</system-reminder>"
                        ),
                    );
                    Some(serde_json::json!({"type": "auto"}))
                } else if !had_caller_tools {
                    Some(serde_json::json!({"type": "tool", "name": tool_name}))
                } else {
                    Some(serde_json::json!({"type": "auto"}))
                }
            }
            (Some(crate::request::ResponseFormat::JsonObject), Some(tool_name)) => {
                tools.push(serde_json::json!({
                    "name": tool_name,
                    "description": "Output the final answer as a single JSON object.",
                    "input_schema": serde_json::json!({"type": "object"}),
                }));
                if thinking_enabled {
                    append_anthropic_user_reminder(
                        &mut messages,
                        format!(
                            "<system-reminder>Submit your final answer as a single JSON object by calling the `{tool_name}` tool.</system-reminder>"
                        ),
                    );
                    Some(serde_json::json!({"type": "auto"}))
                } else if !had_caller_tools {
                    Some(serde_json::json!({"type": "tool", "name": tool_name}))
                } else {
                    Some(serde_json::json!({"type": "auto"}))
                }
            }
            (Some(rf @ crate::request::ResponseFormat::JsonSchema { .. }), None) => {
                let instr = crate::structured_json::format_schema_prompt_instruction(rf, "", true);
                if !instr.is_empty() {
                    append_anthropic_user_reminder(
                        &mut messages,
                        format!("<system-reminder>{instr}</system-reminder>"),
                    );
                }
                None
            }
            // `Text` 与 `None`:纯文本,不注入内部工具。
            _ => None,
        };

        // Anthropic 要求提供 max_tokens；若未显式指定且启用 thinking，需确保默认
        // 响应上限严格大于 `budget_tokens`，避免高思考预算触发 400 invalid_request_error。
        let thinking_budget = match &req.thinking {
            Some(ThinkingConfig::Enabled { budget_tokens }) => Some(*budget_tokens),
            _ => None,
        };
        let max_tokens = req
            .max_tokens
            .unwrap_or_else(|| thinking_budget.map_or(4096, |b| b.saturating_add(4096).max(4096)));

        // Thinking —— 启用时 temperature 必须为 1。
        let thinking = match &req.thinking {
            Some(ThinkingConfig::Enabled { budget_tokens }) => Some(serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget_tokens
            })),
            Some(ThinkingConfig::OpenAIReasoning { .. }) => None,
            _ => None,
        };
        let temperature = if thinking.is_some() {
            // Anthropic 要求启用 thinking 时 temperature=1。
            Some(1.0)
        } else {
            req.temperature
        };

        Self {
            model: req.model,
            system: system_blocks,
            messages,
            tools,
            max_tokens,
            temperature,
            // 修复原因/依据：Anthropic API 在启用 extended thinking 时拒绝同时携带 top_p。
            top_p: if thinking.is_some() { None } else { req.top_p },
            stop_sequences: req.stop,
            stream: true,
            thinking,
            tool_choice,
        }
    }
}

/// 将结构化输出提示优先合并进尾部 `user` 消息的 content 数组，避免产生连续 `user` 角色。
fn append_anthropic_user_reminder(messages: &mut Vec<Value>, text: String) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.push(serde_json::json!({"type": "text", "text": text}));
        return;
    }
    messages.push(serde_json::json!({
        "role": "user",
        "content": [{"type": "text", "text": text}],
    }));
}

/// M8:为 Anthropic 消息的最后一块 content block 附加 `cache_control: ephemeral`。
/// `thinking_enabled = true` 时跳过 thinking 块 —— Anthropic API 拒绝在
/// thinking 内容上设置 cache_control。`ttl_str` 为请求层写入的配置 TTL
/// (5m / 1h;修复前此处硬编码 "5m",配置意图不生效)。
/// - `{role: "user", content: [tool_result]}`:附加到 tool_result 块;
/// - `{role: "user", content: [text,...]}`:附加到最后一块 text;
/// - `{role: "assistant", content: [text|tool_use|thinking]}`:附加到最后一块
///   非 thinking 块(全为 thinking 时跳过)。
fn attach_cache_break_to_message(msg: &mut Value, thinking_enabled: bool, ttl_str: &str) {
    let cc = || serde_json::json!({"type": "ephemeral", "ttl": ttl_str});
    let mut attached = false;
    if let Some(content_arr) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
        // 从右向左遍历 content blocks;取首个非 thinking 块(在启用 thinking 时)。
        for block in content_arr.iter_mut().rev() {
            let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if thinking_enabled && matches!(block_type, "thinking" | "redacted_thinking") {
                continue;
            }
            // 仅在 Anthropic API 接受 cache_control 的类型上附加:
            // text / image / tool_use / tool_result / document。
            // 跳过 thinking(已过滤)和任何未知类型。
            if matches!(
                block_type,
                "text" | "image" | "tool_use" | "tool_result" | "document"
            ) {
                block["cache_control"] = cc();
                attached = true;
            }
            // 未知类型 —— 放弃,以避免发送无效的 wire 形状。
            break;
        }
    }
    // 审计改进:全 thinking / 空 content / 未知类型时会静默丢断点 ——
    // 概率低,但命中率异常时无从排查,补一条 debug 日志。
    if !attached {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("?");
        let kinds: Vec<&str> =
            msg.get("content")
                .and_then(|c| c.as_array())
                .map_or(Vec::new(), |arr| {
                    arr.iter()
                        .filter_map(|b| b.get("type").and_then(|t| t.as_str()))
                        .collect()
                });
        tracing::debug!(
            role,
            blocks = ?kinds,
            "cache 断点未附加:消息无可附加的 content block(全 thinking / 空 / 未知类型)"
        );
    }
}

fn cache_control_json(cc: CacheControl) -> Value {
    let mut v = serde_json::json!({"type": match cc.kind {
        CacheControlKind::Ephemeral => "ephemeral",
    }});
    if let Some(ttl) = cc.ttl {
        v["ttl"] = match ttl {
            CacheTtl::FiveMinutes => Value::String("5m".into()),
            CacheTtl::OneHour => Value::String("1h".into()),
        };
    } else {
        v["ttl"] = Value::String("5m".into());
    }
    v
}

fn push_message(m: ChatMessage, out: &mut Vec<Value>) {
    match m {
        ChatMessage::System(s) => {
            // System 在 Anthropic 中是顶层字段,不是消息。
            // 正常路径已在 `AnthropicRequest::from` 入口折叠内联 System
            // (内容进顶层 system blocks);这里只剩最后一道保险,
            // 真走到说明有调用方绕过折叠,忽略而不发非法消息。
            let _ = s;
        }
        ChatMessage::User(u) => {
            let content: Vec<Value> = u
                .blocks
                .into_iter()
                .map(|b| match b {
                    ContentBlock::Text { text } => {
                        serde_json::json!({"type": "text", "text": text})
                    }
                    ContentBlock::Image { data, mime_type } => {
                        let b64 = super::encode_base64(&data);
                        serde_json::json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": mime_type, "data": b64}
                        })
                    }
                    ContentBlock::Audio { data, mime_type } => {
                        serde_json::json!({
                            "type": "text",
                            "text": format!("[audio: {mime_type}, {} bytes]", data.len())
                        })
                    }
                    ContentBlock::Document {
                        data,
                        mime_type,
                        filename,
                        extracted_text,
                    } => {
                        if mime_type == "application/pdf" && !data.is_empty() {
                            let b64 = super::encode_base64(&data);
                            let mut obj = serde_json::json!({
                                "type": "document",
                                "source": {"type": "base64", "media_type": mime_type, "data": b64}
                            });
                            if let Some(title) = filename {
                                obj["title"] = Value::String(title);
                            }
                            obj
                        } else if let Some(text) = extracted_text {
                            serde_json::json!({"type": "text", "text": text})
                        } else {
                            let name = filename.as_deref().unwrap_or("document");
                            serde_json::json!({
                                "type": "text",
                                "text": format!("[document: {name} ({mime_type}), {} bytes]", data.len())
                            })
                        }
                    }
                })
                .collect();
            out.push(serde_json::json!({"role": "user", "content": content}));
        }
        ChatMessage::Assistant(a) => {
            let mut content: Vec<Value> = Vec::new();
            // Anthropic 要求 assistant 回放中 thinking/redacted_thinking 块位于最前且携带原始签名。
            if let Some(think) = a.thinking {
                let mut block = serde_json::json!({"type": "thinking", "thinking": think});
                if let Some(sig) = a.thinking_signature {
                    block["signature"] = Value::String(sig);
                }
                content.push(block);
            }
            if let Some(redacted) = a.redacted_thinking {
                content.push(serde_json::json!({
                    "type": "redacted_thinking",
                    "data": redacted,
                }));
            }
            if let Some(t) = a.text {
                content.push(serde_json::json!({"type": "text", "text": t}));
            }
            for tc in a.tool_calls {
                content.push(serde_json::json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": tc.arguments,
                }));
            }
            out.push(serde_json::json!({"role": "assistant", "content": content}));
        }
        ChatMessage::Tool(t) => {
            let mut blocks: Vec<Value> = t
                .content
                .into_iter()
                .map(|b| match b {
                    ContentBlock::Text { text } => {
                        serde_json::json!({"type": "text", "text": non_empty_tool_text(&text)})
                    }
                    ContentBlock::Image { data, mime_type } => {
                        let b64 = super::encode_base64(&data);
                        serde_json::json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": mime_type, "data": b64}
                        })
                    }
                    ContentBlock::Audio { data, mime_type } => {
                        serde_json::json!({
                            "type": "text",
                            "text": format!("[audio: {mime_type}, {} bytes]", data.len())
                        })
                    }
                    ContentBlock::Document {
                        data,
                        mime_type,
                        filename,
                        extracted_text,
                    } => {
                        if let Some(text) = extracted_text {
                            serde_json::json!({"type": "text", "text": text})
                        } else if mime_type == "application/pdf" && !data.is_empty() {
                            let b64 = super::encode_base64(&data);
                            serde_json::json!({
                                "type": "document",
                                "source": {"type": "base64", "media_type": mime_type, "data": b64}
                            })
                        } else {
                            let name = filename.as_deref().unwrap_or("document");
                            serde_json::json!({
                                "type": "text",
                                "text": format!("[document: {name} ({mime_type}), {} bytes]", data.len())
                            })
                        }
                    }
                })
                .collect();
            // 修复原因/依据:上游不接受空 `content: []`;无内容块时补占位文本块。
            if blocks.is_empty() {
                blocks.push(serde_json::json!({
                    "type": "text",
                    "text": EMPTY_TOOL_RESULT_PLACEHOLDER,
                }));
            }
            out.push(serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": t.call_id,
                    "content": blocks,
                    "is_error": t.is_error,
                }]
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{CacheBreak, ContentBlock as CB, SystemBlock, SystemBlocks, UserContent};

    /// 回归:空工具结果的 `tool_result` 必须带一个非空文本块。
    ///
    /// 修复原因/依据:上游对空内容块/空文本块直接拒收,空 `content: []`
    /// 同样不合法;无内容块与仅空白两种形态都归一为占位文本块。
    #[test]
    fn 空工具结果归一为占位文本块() {
        use crate::request::{ChatMessage, ToolResult};
        for content in [vec![], vec![CB::text(" ")]] {
            let req = ChatRequest {
                messages: vec![ChatMessage::Tool(ToolResult {
                    call_id: "c1".into(),
                    content,
                    is_error: false,
                })],
                ..Default::default()
            };
            let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
            let block = &wire["messages"][0]["content"][0]["content"];
            assert_eq!(
                block,
                &serde_json::json!([{"type": "text", "text": "(no output)"}]),
                "空工具结果不得产出空块或空文本块"
            );
        }
    }

    #[test]
    fn system_gets_cache_control_injected() {
        let req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![],
            tools: vec![],
            system: SystemBlocks(vec![SystemBlock {
                text: "you are helpful".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            temperature: None,
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let system = v["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["type"], "text");
        assert_eq!(
            system[0]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "5m"})
        );
    }

    #[test]
    fn existing_cache_control_is_preserved() {
        let req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![],
            tools: vec![],
            system: SystemBlocks(vec![SystemBlock {
                text: "x".into(),
                cache_control: Some(CacheControl {
                    kind: CacheControlKind::Ephemeral,
                    ttl: Some(CacheTtl::OneHour),
                }),
                ephemeral: false,
            }]),
            temperature: None,
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert_eq!(
            v["system"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn thinking_forces_temperature_one() {
        let req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![],
            tools: vec![],
            system: SystemBlocks::default(),
            temperature: Some(0.5),
            max_tokens: Some(1024),
            top_p: None,
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 1024,
            }),
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert_eq!(v["temperature"], 1.0);
        assert_eq!(v["thinking"]["type"], "enabled");
        assert_eq!(v["thinking"]["budget_tokens"], 1024);
    }

    #[test]
    fn max_tokens_defaults_to_4096() {
        let req = ChatRequest {
            response_format: None,
            model: "m".into(),
            messages: vec![],
            tools: vec![],
            system: SystemBlocks::default(),
            temperature: None,
            max_tokens: None,
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert_eq!(v["max_tokens"], 4096);
    }

    #[test]
    fn high_thinking_budget_lifts_default_max_tokens() {
        let req = ChatRequest {
            model: "claude-3-7-sonnet".into(),
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 8192,
            }),
            ..Default::default()
        };
        let v: Value = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert_eq!(v["thinking"]["budget_tokens"], 8192);
        assert_eq!(v["max_tokens"], 12288);
    }

    #[test]
    fn parse_message_start_emits_message_start_event() {
        let mut state = StreamState::default();
        let data = r#"{"message":{"id":"msg_1","model":"claude-3-5-sonnet-latest","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":7}}}"#;
        let evs = parse_sse_event("message_start", data, &mut state);
        assert!(
            matches!(&evs[0], ChatEvent::MessageStart { id, model } if id == "msg_1" && model.starts_with("claude"))
        );
        assert_eq!(state.input_tokens, 10);
        assert_eq!(state.cached_tokens, 7);
    }

    #[test]
    fn parse_content_block_delta_text_and_tool() {
        let mut state = StreamState::default();
        // text delta(测试用 SSE delta 类型字符串)
        let data = r#"{"index":0,"delta":{"type":"text_delta","text":"Hello"}}"#;
        let evs = parse_sse_event("content_block_delta", data, &mut state);
        assert!(matches!(&evs[0], ChatEvent::ContentDelta(s) if s == "Hello"));

        // tool_use start(测试用 SSE event 类型字符串)
        let data = r#"{"index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash"},"delta":{}}"#;
        let evs = parse_sse_event("content_block_start", data, &mut state);
        assert!(
            matches!(&evs[0], ChatEvent::ToolUseStart { id, name, .. } if id == "toolu_1" && name == "bash")
        );

        // input_json_delta(测试用 SSE delta 类型字符串)
        let data = r#"{"index":1,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":"}}"#;
        let evs = parse_sse_event("content_block_delta", data, &mut state);
        assert!(matches!(&evs[0], ChatEvent::ToolUseDelta(s) if s.contains("cmd")));

        // 兼容首帧直接携带非空 input 对象的网关。
        let mut state2 = StreamState::default();
        let data = r#"{"index":0,"content_block":{"type":"tool_use","id":"toolu_2","name":"structured_output","input":{"ok":true}}}"#;
        let evs = parse_sse_event("content_block_start", data, &mut state2);
        assert!(matches!(
            &evs[0],
            ChatEvent::ToolUseStart { id, name, input_json }
                if id == "toolu_2" && name == "structured_output" && input_json.contains("\"ok\"")
        ));
    }

    #[test]
    fn 并行工具交错参数按index归属() {
        let mut state = StreamState::default();
        let start = |state: &mut StreamState, index: u64, id: &str| {
            parse_sse_event(
                "content_block_start",
                &serde_json::json!({
                    "index": index,
                    "content_block": {"type": "tool_use", "id": id, "name": "lookup", "input": {}}
                })
                .to_string(),
                state,
            )
        };
        let delta = |state: &mut StreamState, index: u64, partial: &str| {
            parse_sse_event(
                "content_block_delta",
                &serde_json::json!({
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": partial}
                })
                .to_string(),
                state,
            )
        };
        let first = start(&mut state, 0, "toolu-a");
        assert!(matches!(&first[..], [ChatEvent::ToolUseStart { id, .. }] if id == "toolu-a"));
        assert!(start(&mut state, 1, "toolu-b").is_empty());
        assert!(matches!(
            &delta(&mut state, 0, r#"{"key":"#)[..],
            [ChatEvent::ToolUseDelta(part)] if part == r#"{"key":"#
        ));
        assert!(delta(&mut state, 1, r#"{"key":"#).is_empty());
        assert!(matches!(
            &delta(&mut state, 0, r#""alpha"}"#)[..],
            [ChatEvent::ToolUseDelta(part)] if part == r#""alpha"}"#
        ));
        assert!(delta(&mut state, 1, r#""beta"}"#).is_empty());
        let finished = state.tools.finish();
        assert!(matches!(
            &finished[..],
            [ChatEvent::ToolUseStart { id, .. }, ChatEvent::ToolUseDelta(first),
             ChatEvent::ToolUseDelta(last)]
            if id == "toolu-b" && first == r#"{"key":"# && last == r#""beta"}"#
        ));
    }

    #[test]
    fn 工具content_block标识缺失或重复时显式报错() {
        let mut state = StreamState::default();
        let missing_index = parse_sse_event(
            "content_block_start",
            r#"{"content_block":{"type":"tool_use","id":"a","name":"lookup"}}"#,
            &mut state,
        );
        assert!(matches!(
            &missing_index[..],
            [ChatEvent::Error(LlmError::SseParse(_))]
        ));
        parse_sse_event(
            "content_block_start",
            r#"{"index":0,"content_block":{"type":"tool_use","id":"a","name":"lookup"}}"#,
            &mut state,
        );
        let duplicate = parse_sse_event(
            "content_block_start",
            r#"{"index":1,"content_block":{"type":"tool_use","id":"a","name":"lookup"}}"#,
            &mut state,
        );
        assert!(matches!(
            &duplicate[..],
            [ChatEvent::Error(LlmError::SseParse(_))]
        ));
        let orphan = parse_sse_event(
            "content_block_delta",
            r#"{"index":9,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
            &mut state,
        );
        assert!(matches!(
            &orphan[..],
            [ChatEvent::Error(LlmError::SseParse(_))]
        ));
    }

    #[test]
    fn 流内错误按类型分类且坏错误事件不静默() {
        let mut state = StreamState::default();
        let overloaded = parse_sse_event(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
            &mut state,
        );
        assert!(matches!(
            &overloaded[..],
            [ChatEvent::Error(LlmError::Overloaded {
                retry_after_ms: 1000
            })]
        ));
        let limited = parse_sse_event(
            "error",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"limited"}}"#,
            &mut state,
        );
        assert!(matches!(
            &limited[..],
            [ChatEvent::Error(LlmError::RateLimited { .. })]
        ));
        let malformed = parse_sse_event("error", "bad json", &mut state);
        assert!(matches!(
            &malformed[..],
            [ChatEvent::Error(LlmError::SseParse(_))]
        ));
    }

    #[test]
    fn parse_thinking_delta() {
        let mut state = StreamState::default();
        let data = r#"{"index":0,"content_block":{"type":"thinking","thinking":""},"delta":{}}"#;
        parse_sse_event("content_block_start", data, &mut state);
        assert!(state.in_thinking);
        let data = r#"{"index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#;
        let evs = parse_sse_event("content_block_delta", data, &mut state);
        assert!(matches!(&evs[0], ChatEvent::ThinkingDelta(s) if s == "hmm"));
    }

    #[test]
    fn classify_status_401_and_429() {
        let h = reqwest::header::HeaderMap::new();
        assert!(matches!(classify_status(401, "", &h), LlmError::Auth));
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "3".parse().unwrap());
        match classify_status(429, "", &h) {
            LlmError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 3000),
            _ => panic!(),
        }
    }

    #[test]
    fn message_stop_emits_stop() {
        let mut state = StreamState::default();
        let evs = parse_sse_event("message_stop", "{}", &mut state);
        assert!(matches!(&evs[0], ChatEvent::MessageStop));
    }

    /// 网关(magpie/vLLM 桥)的 `message_start.message.usage.input_tokens`
    /// 恒 0,真实 input 在尾帧 `message_delta.usage` 才给出 —— 尾帧非 0
    /// input 必须覆盖采集,否则 anthropic 流的 input/total 计量失真。
    #[test]
    fn message_delta_usage_overrides_zero_input() {
        let mut state = StreamState::default();
        let start = serde_json::json!({
            "type": "message_start",
            "message": {"id": "m1", "model": "m", "usage": {"input_tokens": 0, "output_tokens": 0}}
        });
        parse_sse_event("message_start", &start.to_string(), &mut state);
        let delta = serde_json::json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"input_tokens": 56, "output_tokens": 26}
        });
        let evs = parse_sse_event("message_delta", &delta.to_string(), &mut state);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                ChatEvent::Usage {
                    input_tokens: 56,
                    output_tokens: 26,
                    ..
                }
            )),
            "尾帧 usage 应覆盖 start 帧的 0 input;got: {evs:?}"
        );
        // 0 值不覆盖:start 帧读到的真值不被尾帧缺省冲掉。
        let mut state2 = StreamState::default();
        let start2 = serde_json::json!({
            "type": "message_start",
            "message": {"id": "m2", "model": "m", "usage": {"input_tokens": 40, "output_tokens": 0}}
        });
        parse_sse_event("message_start", &start2.to_string(), &mut state2);
        let delta2 = serde_json::json!({
            "type": "message_delta",
            "usage": {"output_tokens": 8}
        });
        let evs2 = parse_sse_event("message_delta", &delta2.to_string(), &mut state2);
        assert!(evs2.iter().any(|e| matches!(
            e,
            ChatEvent::Usage {
                input_tokens: 40,
                output_tokens: 8,
                ..
            }
        )));
    }

    // ── M8：cache_control 接线（wire-up）───────────────────────────────────

    fn make_req_with_tools_and_cache() -> ChatRequest {
        let mut req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![CB::text("hi")],
            })],
            tools: (0..5)
                .map(|i| ToolSpec::Function {
                    name: format!("t{i}"),
                    description: "".into(),
                    parameters: serde_json::json!({"type": "object"}),
                })
                .collect(),
            system: SystemBlocks::default(),
            temperature: None,
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        req.metadata
            .insert("cache_break_tool".to_string(), "true".to_string());
        req
    }

    #[test]
    fn from_request_attaches_cache_control_to_last_n_tools() {
        let req = make_req_with_tools_and_cache();
        let v = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        // 前 (5 - 3 = 2) 个工具未变;最后 3 个获得 cache_control。
        for (i, t) in tools.iter().enumerate() {
            let has_cc = t.get("cache_control").is_some();
            if i < 2 {
                assert!(!has_cc, "tool[{i}] should NOT have cache_control, got {t}");
            } else {
                assert!(has_cc, "tool[{i}] should have cache_control, got {t}");
                assert_eq!(t["cache_control"]["type"], "ephemeral");
                assert_eq!(t["cache_control"]["ttl"], "5m");
            }
        }
    }

    #[test]
    fn from_request_skips_tool_cache_control_when_metadata_flag_missing() {
        let mut req = make_req_with_tools_and_cache();
        req.metadata.remove("cache_break_tool");
        let v = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let tools = v["tools"].as_array().unwrap();
        for (i, t) in tools.iter().enumerate() {
            assert!(
                t.get("cache_control").is_none(),
                "tool[{i}] should NOT have cache_control when flag absent, got {t}"
            );
        }
    }

    #[test]
    fn from_request_anchor_message_gets_cache_control() {
        use crate::request::CacheBreak;
        let req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![CB::text("first")],
                }),
                ChatMessage::Assistant(crate::request::AssistantContent {
                    text: Some("second".into()),
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                }),
                ChatMessage::User(UserContent {
                    blocks: vec![CB::text("third — anchor")],
                }),
            ],
            tools: vec![],
            system: SystemBlocks::default(),
            temperature: None,
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: vec![CacheBreak {
                after_message_index: 2,
                ttl: CacheTtl::FiveMinutes,
            }],
            metadata: Default::default(),
            stop: vec![],
        };
        let v = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let messages = v["messages"].as_array().unwrap();
        // 第三条消息的最后一块 content block 带 cache_control。
        let last = messages[2]["content"].as_array().unwrap().last().unwrap();
        assert_eq!(last["cache_control"]["type"], "ephemeral");
        assert_eq!(last["cache_control"]["ttl"], "5m");
        // 前两条消息未变。
        for (i, m) in messages.iter().enumerate().take(2) {
            let blocks = m["content"].as_array().unwrap();
            for b in blocks {
                assert!(
                    b.get("cache_control").is_none(),
                    "messages[{i}] should not have cache_control, got {b}"
                );
            }
        }
    }

    #[test]
    fn from_request_anchor_skips_thinking_block_when_thinking_enabled() {
        // M8:启用 thinking 时,锚点 `attach_cache_break_to_message` 辅助函数
        // 必须跳过 thinking 块(Anthropic API 拒绝在 thinking 内容上设置
        // cache_control)。手工构造一条带 [text, thinking] 的 assistant 消息,
        // 断言只有 text 块获得 cache_control。
        use crate::request::AssistantContent;
        let req = ChatRequest {
            response_format: None,
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![ChatMessage::Assistant(AssistantContent {
                text: Some("hi".into()),
                tool_calls: vec![],
                thinking: Some("internal monologue".into()),
                ..Default::default()
            })],
            tools: vec![],
            system: SystemBlocks::default(),
            temperature: None,
            max_tokens: Some(1024),
            top_p: None,
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 1024,
            }),
            cache_control: vec![CacheBreak {
                after_message_index: 0,
                ttl: CacheTtl::FiveMinutes,
            }],
            metadata: Default::default(),
            stop: vec![],
        };
        let v = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let blocks = v["messages"][0]["content"].as_array().unwrap();
        // 顺序(review 修复):[thinking, text] —— Anthropic 要求 assistant
        // 回放消息 thinking 在最前。cache_control 锚点应跳过 thinking、
        // 落在 text 上(从右向左首个非 thinking 块)。
        assert_eq!(blocks[0]["type"], "thinking");
        assert!(
            blocks[0].get("cache_control").is_none(),
            "thinking block must NOT carry cache_control, got {blocks:?}"
        );
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["cache_control"]["type"], "ephemeral");
    }

    /// v1.0.0-rc2：`AnthropicClient` 重写 `provider_kind() = Anthropic`。
    #[test]
    fn provider_kind_reports_anthropic() {
        let client = AnthropicClient::new(AnthropicConfig::default()).unwrap();
        assert_eq!(client.provider_kind(), crate::ProviderKind::Anthropic);
        assert_eq!(client.name(), "anthropic");
    }
    // ── v1.4 B1:结构化输出的强制工具注入与流解包 ────────────────

    #[test]
    fn anthropic_structured_output_injects_tool_and_tool_choice() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "verdict".into(),
                schema: serde_json::json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let tools = wire["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "只注入 structured_output 一个工具");
        assert_eq!(tools[0]["name"], "structured_output");
        assert!(
            tools[0]["input_schema"]["properties"]["ok"].is_object(),
            "schema 原样进入 input_schema"
        );
        assert_eq!(wire["tool_choice"]["type"], "tool");
        assert_eq!(wire["tool_choice"]["name"], "structured_output");
    }

    #[test]
    fn anthropic_no_response_format_no_tool_choice() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert!(wire.get("tool_choice").is_none());
        assert!(wire["tools"].as_array().is_none_or(|a| a.is_empty()));
    }

    /// 流解包:structured_output 的 tool_use 参数被还原为 ContentDelta,
    /// 内部工具名对上层不可见。
    #[tokio::test]
    async fn unwrap_structured_output_restores_text() {
        use futures::StreamExt;
        let events = vec![
            Ok(ChatEvent::MessageStart {
                id: "m".into(),
                model: "claude".into(),
            }),
            Ok(ChatEvent::ToolUseStart {
                id: "t1".into(),
                name: STRUCTURED_OUTPUT_TOOL.into(),
                input_json: String::new(),
            }),
            Ok(ChatEvent::ToolUseDelta(r#""ok": true"#.into())),
            Ok(ChatEvent::MessageStop),
        ];
        let inner = futures::stream::iter(events);
        let out: Vec<ChatEvent> = unwrap_structured_output(inner, STRUCTURED_OUTPUT_TOOL.into())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        // 期望:MessageStart → ContentDelta(完整 JSON 文本) → MessageStop。
        // 内部 ToolUseStart / ToolUseDelta 不应透传。
        let mut saw_json = false;
        for ev in &out {
            match ev {
                ChatEvent::ContentDelta(t) if t.contains("\"ok\"") => saw_json = true,
                ChatEvent::ToolUseStart { .. } | ChatEvent::ToolUseDelta(_) => {
                    panic!("内部工具事件不应透传: {ev:?}")
                }
                _ => {}
            }
        }
        assert!(saw_json, "应产出包含 JSON 的 ContentDelta,实际: {out:?}");
        assert!(matches!(out.last(), Some(ChatEvent::MessageStop)));
    }

    #[tokio::test]
    async fn unwrap_structured_output_isolates_parallel_tools_prose_and_start_input() {
        use futures::StreamExt;
        // 场景：前置说明散文 + structured_output 首帧整包 input + 后续并行业务工具 read_file。
        let events = vec![
            Ok(ChatEvent::ContentDelta("让我整理如下：".into())),
            Ok(ChatEvent::ToolUseStart {
                id: "s1".into(),
                name: STRUCTURED_OUTPUT_TOOL.into(),
                input_json: r#"{"ok":true}"#.into(),
            }),
            Ok(ChatEvent::ToolUseStart {
                id: "t2".into(),
                name: "read_file".into(),
                input_json: String::new(),
            }),
            Ok(ChatEvent::ToolUseDelta(r#"{"path":"a.rs"}"#.into())),
            Ok(ChatEvent::MessageStop),
        ];
        let out: Vec<ChatEvent> =
            unwrap_structured_output(futures::stream::iter(events), STRUCTURED_OUTPUT_TOOL.into())
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|r| r.unwrap())
                .collect();
        let texts: Vec<&str> = out
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ContentDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![r#"{"ok":true}"#],
            "前置散文不得拼接且并行工具参数不得污染 JSON"
        );
        let deltas: Vec<&str> = out
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ToolUseDelta(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            deltas,
            vec![r#"{"path":"a.rs"}"#],
            "业务工具参数必须原样透传"
        );
    }

    #[tokio::test]
    async fn unwrap_structured_output_flushes_text_when_tool_not_called() {
        use futures::StreamExt;
        let events = vec![
            Ok(ChatEvent::ContentDelta(r#"{"fallback":1}"#.into())),
            Ok(ChatEvent::MessageStop),
        ];
        let out: Vec<ChatEvent> =
            unwrap_structured_output(futures::stream::iter(events), STRUCTURED_OUTPUT_TOOL.into())
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|r| r.unwrap())
                .collect();
        assert!(
            out.iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(t) if t == r#"{"fallback":1}"#))
        );
    }

    #[test]
    fn anthropic_thinking_without_caller_tools_uses_auto_tool_choice() {
        let req = ChatRequest {
            model: "claude-3-7-sonnet".into(),
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 2048,
            }),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![CB::text("return json")],
            })],
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "verdict".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["ok"],
                    "properties": {"ok": {"type": "boolean"}}
                }),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert_eq!(
            wire["tool_choice"]["type"], "auto",
            "thinking 启用时禁止 forced tool_choice"
        );
        assert_eq!(wire["messages"].as_array().unwrap().len(), 1);
        assert!(
            wire["messages"][0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("structured_output")))
        );
    }

    #[test]
    fn anthropic_avoids_duplicate_tool_name_and_dedups_notes() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
            tools: vec![ToolSpec::Function {
                name: "structured_output".into(),
                description: "caller tool".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }],
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "profile".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["code"],
                    "properties": {"code": {"type": "string", "pattern": "^[A-Z]+$"}}
                }),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let tools = wire["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "structured_output");
        assert_eq!(tools[1]["name"], "__zhuye_structured_output");
        assert!(
            tools[1]["description"]
                .as_str()
                .unwrap()
                .contains("pattern")
        );
        assert!(
            tools[1]["input_schema"].get("description").is_none(),
            "notes 不应在工具描述和 input_schema.description 双写"
        );
    }

    #[test]
    fn anthropic_non_object_root_schema_falls_back_to_prompt() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![CB::text("list items")],
            })],
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "list".into(),
                schema: serde_json::json!({"type": "array", "items": {"type": "string"}}),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        assert!(wire["tools"].as_array().is_none_or(|a| a.is_empty()));
        assert!(wire.get("tool_choice").is_none());
        let user_blocks = wire["messages"][0]["content"].as_array().unwrap();
        assert!(user_blocks.iter().any(|b| {
            b["text"]
                .as_str()
                .is_some_and(|t| t.contains("Required JSON Schema"))
        }));
    }

    #[test]
    fn anthropic_caller_tools_with_response_format_keeps_auto_tool_choice() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
            tools: vec![ToolSpec::Function {
                name: "read_file".into(),
                description: "read".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }],
            response_format: Some(crate::ResponseFormat::JsonObject),
            ..Default::default()
        };
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let tools = wire["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(wire["tool_choice"]["type"], "auto");
    }

    #[test]
    fn anthropic_text_response_format_does_not_unwrap_normal_tools() {
        assert!(!is_structured_response_format(Some(
            &crate::ResponseFormat::Text
        )));
        assert!(!is_structured_response_format(None));
        assert!(is_structured_response_format(Some(
            &crate::ResponseFormat::JsonObject
        )));
        assert!(is_structured_response_format(Some(
            &crate::ResponseFormat::JsonSchema {
                name: "x".into(),
                schema: serde_json::json!({"type": "object", "properties": {}}),
                strict: true,
            }
        )));
    }

    /// 清单端点拼接:官方 base 补 /v1;已含 /v1 不重复追加;尾斜杠归一。
    #[test]
    fn models_endpoint_respects_version_segment() {
        assert_eq!(
            models_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_endpoint("https://gw.example.com/v1"),
            "https://gw.example.com/v1/models"
        );
        assert_eq!(
            models_endpoint("https://gw.example.com/v1/"),
            "https://gw.example.com/v1/models"
        );
    }

    /// 清单解析复用 OpenAI 形状的探测解析器:anthropic 端点只报
    /// id / display_name → 其余字段 None 不编造。
    #[test]
    fn 清单解析_anthropic形状条目取id() {
        let body = serde_json::json!({
            "data": [
                {"type": "model", "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5"},
                {"type": "model", "id": "claude-opus-4-1", "display_name": "Claude Opus 4.1"}
            ],
            "has_more": false
        });
        let list = crate::providers::openai::parse_model_listing(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "claude-sonnet-4-5");
        assert_eq!(list[0].context_window, None);
        assert_eq!(list[0].is_free, None);
        assert_eq!(list[1].id, "claude-opus-4-1");
    }
}

#[cfg(test)]
mod system_fold_tests {
    use super::*;
    use crate::request::{ChatMessage, ContentBlock, SystemBlock, SystemBlocks, UserContent};

    /// Anthropic 的 system 是顶层字段:内联 System 必须折叠进去而不能被静默
    /// 丢弃(此前 `push_message` 直接忽略,压缩摘要/hook 注入内容会消失)。
    #[test]
    fn 内联system折叠进顶层system块而非被丢弃() {
        let req = ChatRequest {
            model: "claude-3-5-sonnet-latest".into(),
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
        let wire = serde_json::to_value(AnthropicRequest::from(req)).unwrap();
        let system_texts: Vec<&str> = wire["system"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["text"].as_str().unwrap())
            .collect();
        assert!(
            system_texts.iter().any(|t| t.contains("核心 prompt"))
                && system_texts.iter().any(|t| t.contains("压缩摘要")),
            "顶层 system 应含全部内容: {system_texts:?}"
        );
        let roles: Vec<&str> = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        assert!(
            !roles.contains(&"system"),
            "messages 不应含 system: {roles:?}"
        );
    }

    #[test]
    fn thinking_signature_redacted_thinking_and_document_roundtrip() {
        let mut state = StreamState::default();
        parse_sse_event(
            "content_block_start",
            r#"{"index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            &mut state,
        );
        let ev_sig = parse_sse_event(
            "content_block_delta",
            r#"{"index":0,"delta":{"type":"signature_delta","signature":"sig-ant-1"}}"#,
            &mut state,
        );
        assert!(
            ev_sig
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingSignature(s) if s == "sig-ant-1"))
        );

        let ev_redacted = parse_sse_event(
            "content_block_start",
            r#"{"index":1,"content_block":{"type":"redacted_thinking","data":"opaque-redacted"}}"#,
            &mut state,
        );
        assert!(
            ev_redacted
                .iter()
                .any(|e| matches!(e, ChatEvent::RedactedThinking(s) if s == "opaque-redacted"))
        );

        let req = ChatRequest {
            model: "claude-sonnet-4-20250514".into(),
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![ContentBlock::Document {
                        data: b"%PDF-1.4".to_vec(),
                        mime_type: "application/pdf".into(),
                        filename: Some("spec.pdf".into()),
                        extracted_text: None,
                    }],
                }),
                ChatMessage::Assistant(crate::request::AssistantContent {
                    thinking: Some("step".into()),
                    thinking_signature: Some("sig-ant-1".into()),
                    redacted_thinking: Some("opaque-redacted".into()),
                    text: Some("done".into()),
                    tool_calls: vec![crate::request::ToolCallRequest {
                        id: "tu_1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({"path": "a.txt"}),
                    }],
                }),
            ],
            cache_control: vec![crate::request::CacheBreak {
                after_message_index: 1,
                ttl: crate::request::CacheTtl::OneHour,
            }],
            ..Default::default()
        };
        let ar = AnthropicRequest::from(req);
        let json = serde_json::to_value(&ar).unwrap();
        let msgs = json["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["content"][0]["type"], "document");
        assert_eq!(
            msgs[0]["content"][0]["source"]["media_type"],
            "application/pdf"
        );

        let assistant_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["signature"], "sig-ant-1");
        assert_eq!(assistant_blocks[1]["type"], "redacted_thinking");
        assert_eq!(assistant_blocks[1]["data"], "opaque-redacted");
        assert_eq!(assistant_blocks[2]["type"], "text");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
        // redacted_thinking 不可挂 cache_control，断点应落到非 thinking 的可缓存块上。
        assert!(assistant_blocks[1].get("cache_control").is_none());
        assert!(assistant_blocks[3].get("cache_control").is_some());
    }
}
