//! OpenAI provider —— Chat Completions 流式。
//!
//! 请求体:`POST /v1/chat/completions`,`stream: true`。解析 SSE 响应
//! (`data: {...}` 分块)并映射为 `ChatEvent`。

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
use crate::request::{ChatMessage, ChatRequest, ContentBlock, ThinkingConfig, ToolSpec};

const DEFAULT_BASE_URL: &str = "https://api.openai.com";

#[derive(Debug, Clone)]
pub struct OpenAIConfig {
    pub api_key: String,
    pub base_url: Option<String>,
    pub timeout: Duration,
    /// `[openai] temperature` 段配置的默认采样温度。请求侧显式值
    /// 优先;`None` 不发送该字段(provider 默认)。
    pub temperature: Option<f32>,
    /// `[openai] max_tokens` 段配置的默认输出上限。请求侧显式值
    /// 优先;`None` 不发送该字段(provider 默认)。
    pub max_tokens: Option<u32>,
}

impl Default for OpenAIConfig {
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

pub struct OpenAIClient {
    config: OpenAIConfig,
    http: reqwest::Client,
    auth_resolver: Option<Arc<dyn CredentialAuthResolver>>,
}

impl OpenAIClient {
    pub fn new(config: OpenAIConfig) -> Result<Self, LlmError> {
        let http = super::stream_http_client(config.timeout)?;
        Ok(Self {
            config,
            http,
            auth_resolver: None,
        })
    }

    /// 挂载动态凭据解析器（支持 OAuth 自动续期与动态网关地址覆盖）。
    pub fn with_auth_resolver(mut self, resolver: Arc<dyn CredentialAuthResolver>) -> Self {
        self.auth_resolver = Some(resolver);
        self
    }
}

#[async_trait]
impl ModelClient for OpenAIClient {
    fn name(&self) -> &str {
        "openai"
    }

    fn provider_kind(&self) -> crate::ProviderKind {
        crate::ProviderKind::OpenAI
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            // OpenAI 服务端自动缓存 ≥1024 token 的 prompt 前缀;响应里的
            // `cached_tokens` 经 `parse_chunk` 已读回,pricing 的
            // `cache_read_factor: 0.5` 计价正常。注入器对 OpenAI 是纯 no-op
            //(`From<ChatRequest>` 不读 `system`/`cache_control`/`metadata`),
            // 标 `true` 仅表示「本 provider 有缓存语义」,不影响出站 wire。
            prompt_caching: true,
            extended_thinking: false,
            vision: true,
            json_mode: true,
            system_blocks: false,
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        // provider 段配置的 temperature / max_tokens 作为默认值回填
        // (请求侧显式值优先)。
        let mut request = request;
        crate::providers::apply_request_param_defaults(
            &mut request,
            self.config.temperature,
            self.config.max_tokens,
        );
        let body: Value = serde_json::to_value(OpenAIRequest::from(request))
            .map_err(|e| LlmError::Internal(e.to_string()))?;

        let payload_str = body.to_string();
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
                let url = resolve_endpoint_url(base, "/chat/completions", auth.request_profile);
                let req = self
                    .http
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "text/event-stream")
                    .header("X-Request-Id", uuid::Uuid::new_v4().to_string())
                    .body(payload_str.clone());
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

        // 非 SSE 响应(网关把普通 JSON 当 200 返回)显式报错,
        // 不再让流以「成功但零内容」静默收场。
        let response = crate::providers::ensure_sse_response(response, "chat/completions").await?;
        Ok(Box::pin(stream_sse(response, cancel)))
    }

    /// R0-1:拉取 OpenAI 兼容的模型清单(`GET {base}/v1/models`)。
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
            // 端点不存在(404/405)→ 该 provider 没有清单能力,诚实降级为 None;
            // 其余状态是真实故障,上报错误。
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
        Ok(Some(parse_model_listing(&body)))
    }
}

/// 解析 OpenAI 兼容的模型清单响应(`{"object":"list","data":[...]}`)。
///
/// ⚠️ 各家端点披露的字段差别很大,这里按「能取到什么就取什么」的顺序探测:
/// - 上下文窗口:`context_window` → `context_length` → `top_provider.context_length`;
/// - 免费标记:`isFree` → `pricing` 全零 → `None`(交给规则判);
/// - 思考档位:`x_ofm_efforts`;
/// - 视觉:`architecture.input_modalities` / `input_modalities` /
///   `modalities.input` 含 `"image"`(OpenRouter 与聚合网关两种口径);
/// - 输出上限:`max_output_tokens` → `top_provider.max_completion_tokens`。
///
/// 未披露的字段保持 `None`,由调用方决定是否用 models.dev 目录补齐
/// (`crate::models_dev::enrich_model_info`)。
///
/// `openai.rs` 与 `responses.rs` 共用本函数,避免两处解析漂移。
pub(crate) fn parse_model_listing(body: &Value) -> Vec<ModelInfo> {
    let Some(data) = body.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    data.iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_str)?;
            if id.is_empty() {
                return None;
            }
            Some(ModelInfo {
                id: id.to_string(),
                context_window: extract_context_window(entry),
                is_free: extract_is_free(entry),
                efforts: entry
                    .get("x_ofm_efforts")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    }),
                owned_by: entry
                    .get("owned_by")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                supports_vision: extract_supports_vision(entry),
                max_output_tokens: extract_max_output_tokens(entry),
                free_tier: extract_is_free(entry)
                    .filter(|b| *b)
                    .map(|_| crate::model_catalog::free_tier_hint(id)),
            })
        })
        .collect()
}

/// 从清单条目取视觉能力:三种 modalities 口径,含 `image` 即具备;
/// 字段全缺 → `None`(未披露,不是「不支持」)。
fn extract_supports_vision(entry: &Value) -> Option<bool> {
    let modalities = entry
        .get("architecture")
        .and_then(|a| a.get("input_modalities"))
        .or_else(|| entry.get("input_modalities"))
        .or_else(|| entry.get("modalities").and_then(|m| m.get("input")))?
        .as_array()?;
    Some(
        modalities
            .iter()
            .filter_map(|v| v.as_str())
            .any(|s| s.eq_ignore_ascii_case("image")),
    )
}

/// 从清单条目取最大输出 token:顶层 `max_output_tokens` 优先,其次
/// `top_provider.max_completion_tokens`(OpenRouter 形态)。
fn extract_max_output_tokens(entry: &Value) -> Option<u32> {
    let candidates = [
        entry.get("max_output_tokens"),
        entry
            .get("top_provider")
            .and_then(|tp| tp.get("max_completion_tokens")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(v) = candidate.as_u64() {
            if v > 0 && v <= u32::MAX as u64 {
                return Some(v as u32);
            }
        }
    }
    None
}

/// 从清单条目里取上下文窗口(三种字段形态依次探测)。
fn extract_context_window(entry: &Value) -> Option<u32> {
    let candidates = [
        entry.get("context_window"),
        entry.get("context_length"),
        entry
            .get("top_provider")
            .and_then(|tp| tp.get("context_length")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(v) = candidate.as_u64() {
            if v > 0 && v <= u32::MAX as u64 {
                return Some(v as u32);
            }
        }
    }
    None
}

/// 从清单条目里取免费标记:显式 `isFree` 优先,其次 `pricing` 全零。
///
/// `pricing` 全零是「这条线路不花钱」的另一种表述(免费池常这么标),
/// 与显式标记同等的权威性 —— 两者冲突时以 `isFree` 为准。
fn extract_is_free(entry: &Value) -> Option<bool> {
    if let Some(flag) = entry.get("isFree").and_then(Value::as_bool) {
        return Some(flag);
    }
    let pricing = entry.get("pricing")?;
    let prompt = pricing.get("prompt").and_then(Value::as_str)?;
    let completion = pricing.get("completion").and_then(Value::as_str)?;
    // 价格字段是字符串("0" / "0.00" / "0.000");非零一律视为收费。
    let is_zero = |raw: &str| raw.trim().parse::<f64>().is_ok_and(|v| v == 0.0);
    Some(is_zero(prompt) && is_zero(completion))
}

fn classify_status(status: u16, body: &str, headers: &reqwest::header::HeaderMap) -> LlmError {
    match status {
        // 修复原因/依据：与 google.rs / ollama.rs 口径对齐，403 与 401 同属凭据鉴权失败，支持冷却并切至备用凭据。
        401 | 403 => LlmError::Auth,
        429 => {
            // v1.12 智能切换:429 + 余额/配额耗尽文案(如 insufficient_quota)
            // 按耗尽处理 —— RateLimited 会丢掉 body,下游 classify_action
            // 无从识别「用完了」。映射为 Provider{429} 交统一耗尽分类。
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

// ── SSE → ChatEvent ──────────────────────────────────────────────────────────

fn stream_sse(
    response: Response,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<ChatEvent, LlmError>> + Send {
    let byte_stream = super::strip_sse_bom(response.bytes_stream());
    let mut sse = EventStream::new(byte_stream).peekable();
    let mut tools = StreamingTools::default();
    let mut saw_stop = false;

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
                        if !saw_stop {
                            yield Err(LlmError::SseParse("OpenAI 流在终态前结束".into()));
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
                    let mut tool_events = Some(tools.accept(&val));
                    for ev in parse_chunk(&val) {
                        match ev {
                            ChatEvent::ToolUseStart { .. } | ChatEvent::ToolUseDelta(_) => {
                                if let Some(events) = tool_events.take() {
                                    for event in events { yield Ok(event); }
                                }
                            }
                            ChatEvent::MessageStop | ChatEvent::MessageStopTruncated { .. } => {
                                saw_stop = true;
                                if let Some(events) = tool_events.take() {
                                    for event in events { yield Ok(event); }
                                }
                                for event in tools.finish() { yield Ok(event); }
                                yield Ok(ev);
                            }
                            _ => yield Ok(ev),
                        }
                    }
                    if let Some(events) = tool_events {
                        for event in events { yield Ok(event); }
                    }
                }
            }
        }
    }
}

/// OpenAI 可按 index 交错发送多个工具的参数。内部事件协议只表示
/// 当前工具的增量,因此首个工具实时转发,其余工具按首次出现顺序暂存,
/// 在模型结束前依次输出,避免分片归错工具且不改变既有事件类型。
#[derive(Default)]
struct StreamingTools {
    calls: Vec<StreamingTool>,
}

#[derive(Default)]
struct StreamingTool {
    choice: u64,
    index: u64,
    id: String,
    name: String,
    chunks: Vec<String>,
    started: bool,
    finished: bool,
}

impl StreamingTools {
    fn accept(&mut self, value: &Value) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return events;
        };
        for (choice_pos, choice) in choices.iter().enumerate() {
            let choice_index = choice
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(choice_pos as u64);
            let Some(calls) = choice
                .get("delta")
                .and_then(|d| d.get("tool_calls"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for (pos, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(pos as u64);
                let slot = self
                    .calls
                    .iter()
                    .position(|c| c.choice == choice_index && c.index == index)
                    .unwrap_or_else(|| {
                        self.calls.push(StreamingTool {
                            choice: choice_index,
                            index,
                            ..Default::default()
                        });
                        self.calls.len() - 1
                    });
                let entry = &mut self.calls[slot];
                if let Some(id) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.id = id.to_string();
                }
                if let Some(name) = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.name.push_str(name);
                }
                if let Some(args) = call
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.chunks.push(args.to_string());
                }
                if slot == 0 && !entry.finished {
                    // 函数名也可能分片;参数开始前等待名称拼接完成。
                    if !entry.started
                        && !entry.id.is_empty()
                        && !entry.name.is_empty()
                        && !entry.chunks.is_empty()
                    {
                        events.push(ChatEvent::ToolUseStart {
                            id: entry.id.clone(),
                            name: entry.name.clone(),
                            input_json: String::new(),
                        });
                        entry.started = true;
                    }
                    if entry.started {
                        events.extend(entry.chunks.drain(..).map(ChatEvent::ToolUseDelta));
                    }
                }
            }
        }
        events
    }

    fn finish(&mut self) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        for entry in &mut self.calls {
            if entry.finished {
                continue;
            }
            if !entry.started && (!entry.id.is_empty() || !entry.name.is_empty()) {
                events.push(ChatEvent::ToolUseStart {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    input_json: String::new(),
                });
                entry.started = true;
            }
            if entry.started {
                events.extend(entry.chunks.drain(..).map(ChatEvent::ToolUseDelta));
            }
            entry.finished = true;
        }
        events
    }
}

fn parse_chunk(v: &Value) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("");

    // R2:错误可能**在流里**下发 —— HTTP 仍是 200,但某一帧是
    // `data: {"error":{...}}`。
    //
    // 实测(dsh-our-free-model 本地网关 / OpenCode 车道):地区门与配额用尽
    // 就是这个形状。该帧既无 `choices` 也无 `usage`,此前被整块丢弃 →
    // 上层收到一条「成功但零内容」的流,turn 以 `success` + 0 token 收场,
    // **真实错误被静默吞掉**(用户只看到「助手没说话」,没有任何错误提示)。
    //
    // 这里显式产出 Error 事件,让错误沿既有的错误通路冒泡:
    // - 载荷自报限流(`code` / `type` 含 rate)→ `RateLimited` → 冷却 +
    //   failover(换凭据/换模型重来),与 HTTP 429 的语义一致;
    // - 其余 → `Provider{status: 200}` —— HTTP 层确实是 200,错误是流里
    //   带回来的;`status < 500` 让重试矩阵判 GiveUp(地区门换凭据也没用,
    //   不做无谓重试)。
    if let Some(err) = v.get("error") {
        if err.is_object() {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider returned an in-stream error")
                .to_string();
            let tag = err
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| err.get("type").and_then(Value::as_str))
                .unwrap_or("");
            let full = if tag.is_empty() || message.contains(tag) {
                message
            } else {
                format!("{tag}: {message}")
            };
            // 修复原因/依据:SSE 错误帧里的 `insufficient_quota` 等耗尽载荷此前因
            // 文案含 `"quota"` 被归为 `RateLimited{retry_after_ms:1000}` 并丢弃原始
            // 信息,导致无法触发长期耗尽冷却与识别明细;对齐 HTTP 429 分流,
            // 优先按统一耗尽词表识别(仅对显式 rate 标签的非钱包限流保留短冷却)。
            let tag_lower = tag.to_ascii_lowercase();
            let msg_lower = full.to_ascii_lowercase();
            let exhaustion = crate::billing::exhaustion::classify_exhaustion(200, &full);
            let is_exhaustion = matches!(
                exhaustion,
                Some(crate::billing::exhaustion::ExhaustionKind::Wallet)
            ) || (exhaustion.is_some() && !tag_lower.contains("rate"));
            let is_rate =
                !is_exhaustion && (tag_lower.contains("rate") || msg_lower.contains("rate limit"));
            out.push(ChatEvent::Error(if is_rate {
                LlmError::RateLimited {
                    retry_after_ms: 1000,
                }
            } else {
                LlmError::Provider {
                    status: 200,
                    message: full,
                }
            }));
            return out;
        }
    }

    if !id.is_empty() || !model.is_empty() {
        out.push(ChatEvent::MessageStart {
            id: id.to_string(),
            model: model.to_string(),
        });
    }

    if let Some(usage) = v.get("usage") {
        if usage.is_object() {
            let raw_input = usage
                .get("prompt_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as u32;
            let output = usage
                .get("completion_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as u32;
            // 优先读 OpenAI 规范的 `prompt_tokens_details.cached_tokens`，为 0/缺失时
            // 按兼容方言依次兜底（Moonshot 顶层 `cached_tokens` / DeepSeek `prompt_cache_hit_tokens` /
            // 中继透传的 Anthropic `cache_read_input_tokens`）。
            let cached = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|x| x.as_u64())
                .filter(|&v| v > 0)
                .or_else(|| {
                    usage
                        .get("cached_tokens")
                        .and_then(|x| x.as_u64())
                        .filter(|&v| v > 0)
                })
                .or_else(|| {
                    usage
                        .get("prompt_cache_hit_tokens")
                        .and_then(|x| x.as_u64())
                        .filter(|&v| v > 0)
                })
                .or_else(|| {
                    usage
                        .get("cache_read_input_tokens")
                        .and_then(|x| x.as_u64())
                        .filter(|&v| v > 0)
                })
                .unwrap_or(0) as u32;
            let cache_write = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(|x| x.as_u64())
                .filter(|&v| v > 0)
                .or_else(|| {
                    usage
                        .get("cache_creation_input_tokens")
                        .and_then(|x| x.as_u64())
                        .filter(|&v| v > 0)
                })
                .unwrap_or(0) as u32;
            // 若兼容中继未将缓存分段折入 `prompt_tokens`（出现 `cached + cache_write > input`），
            // 自动折叠对齐「cached/cache_write 是 input_tokens 子集」的不变式。
            let input = if cached.saturating_add(cache_write) > raw_input {
                zhuye_protocol::TokenUsage::fold_cache_segments(raw_input, cached, cache_write)
            } else {
                raw_input
            };
            out.push(ChatEvent::Usage {
                input_tokens: input,
                output_tokens: output,
                cached_tokens: cached,
                cache_write_tokens: cache_write,
            });
        }
    }

    if let Some(choices) = v.get("choices").and_then(|x| x.as_array()) {
        for choice in choices {
            let finish = choice.get("finish_reason").and_then(|x| x.as_str());
            if let Some(delta) = choice.get("delta") {
                if let Some(content) = delta.get("content").and_then(|x| x.as_str()) {
                    if !content.is_empty() {
                        out.push(ChatEvent::ContentDelta(content.to_string()));
                    }
                }
                // 修复原因/依据：OpenAI Structured Outputs 拒答时改用 delta.refusal
                // 返回原因而非 delta.content；此前忽略该字段会变成静默空回复。
                if let Some(refusal) = delta
                    .get("refusal")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                {
                    out.push(ChatEvent::Error(LlmError::Provider {
                        status: 200,
                        message: format!("model refused structured output: {refusal}"),
                    }));
                }
                // reasoning_content:DeepSeek / Qwen / 部分 OpenAI o-series 兼容端点
                // 用此字段流式输出思考过程(区别于正文 content)。此前被忽略,
                // 导致这些模型的 reasoning 在 provider 层就已丢失。
                //
                // R1:另一批兼容端点(免费模型池实测:OpenRouter / Kilo 系)用
                // `delta.reasoning` 承载同一语义。两者并存时 `reasoning_content`
                // 优先;都没有则不产出 ThinkingDelta。
                let reasoning = delta
                    .get("reasoning_content")
                    .and_then(|x| x.as_str())
                    .or_else(|| delta.get("reasoning").and_then(|x| x.as_str()));
                if let Some(rc) = reasoning {
                    if !rc.is_empty() {
                        out.push(ChatEvent::ThinkingDelta(rc.to_string()));
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let args = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        if !id.is_empty() || !name.is_empty() {
                            out.push(ChatEvent::ToolUseStart {
                                id: id.to_string(),
                                name: name.to_string(),
                                input_json: String::new(),
                            });
                        }
                        if !args.is_empty() {
                            out.push(ChatEvent::ToolUseDelta(args.to_string()));
                        }
                    }
                }
            }
            if finish.is_some() && finish != Some("null") {
                // OpenAI 通过 `finish_reason == "length"` 表示输出被截断。
                // 单独上报该事件,让引擎能自动续接。
                if finish == Some("length") {
                    out.push(ChatEvent::MessageStopTruncated {
                        stop_reason: "length".to_string(),
                    });
                } else {
                    out.push(ChatEvent::MessageStop);
                }
            }
        }
    }
    out
}

// ── ChatRequest → OpenAI request body ────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct OpenAIRequest {
    model: String,
    messages: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<String>,
    stream: bool,
    /// 流式 usage 必须显式请求:OpenAI 兼容服务端(含 vLLM/各类网关)默认
    /// **不在**流里下发 usage 帧,缺省时 `token_count` 恒为 0 —— 配额、
    /// 成本与 GUI 用量面板全部失真。`stream.rs` 的排空逻辑(收 stop 后
    /// 继续等尾帧 usage)正是为这一帧准备的。不支持该参数的服务端会
    /// 忽略它,无副作用。
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    /// v1.4 B1:结构化输出(`response_format` 参数)。`None` 不序列化,
    /// 与历史请求体逐字节一致。
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<Value>,
}

/// v1.4 B1:`ResponseFormat` → OpenAI `response_format` wire 形态。
/// `Text` 映射为 `{"type":"text"}`(显式纯文本);`None` 完全省略。
/// `JsonSchema` 在 `strict == true` 时先经 `fold_schema_for_provider` 收紧，
/// 避免 unsupported keywords 触发上游 400 且将约束说明保留在 schema description 中。
pub(crate) fn openai_response_format(rf: &crate::request::ResponseFormat) -> Value {
    use crate::request::ResponseFormat;
    match rf {
        ResponseFormat::Text => serde_json::json!({"type": "text"}),
        ResponseFormat::JsonObject => serde_json::json!({"type": "json_object"}),
        ResponseFormat::JsonSchema {
            name,
            schema,
            strict,
        } => {
            let folded = crate::schema_fold::fold_schema_with_strict(schema, *strict);
            let safe_name = crate::structured_json::sanitize_schema_name(name);
            serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": safe_name,
                    "schema": folded.schema,
                    "strict": folded.effective_strict,
                }
            })
        }
    }
}

impl From<ChatRequest> for OpenAIRequest {
    /// 对测试 / snapshot 公开。生产代码走 `OpenAIClient::stream`。
    fn from(mut req: ChatRequest) -> Self {
        // 防御性折叠:主路径已在 `model_call` 折叠过(幂等)。直接构造
        // `ChatRequest` 的调用方(summarizer / 库嵌入)若带内联 System,
        // 这里兜底,保证线上只有一条首位 system(否则严格网关 400:
        // System message must be at the beginning.)。
        req.fold_system_messages();
        let mut messages = Vec::new();
        if let Some(sys) = req.system.as_single_string() {
            messages.push(serde_json::json!({"role": "system", "content": sys}));
        }
        for m in crate::request::lift_tool_images(req.messages) {
            push_message(m, &mut messages);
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
                            "function": {
                                "name": name,
                                "description": description,
                                "parameters": parameters,
                                "strict": true,
                            }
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
                        "function": {"name": name, "description": description, "parameters": parameters}
                    }),
                }
            })
            .collect();
        let reasoning_effort = match &req.thinking {
            Some(ThinkingConfig::OpenAIReasoning { effort }) => {
                // v1.10 功能4:发 wire 前按目标模型钳制档位 —— 不同模型族
                // 上限不同(qwen→high / deepseek→max / OpenAI→ultra /
                // 未知→high),超出上限的档位被降到模型支持的最高档。
                Some(
                    crate::reasoning_effort::effort_wire_str(
                        crate::reasoning_effort::clamp_effort_for_model(*effort, &req.model),
                    )
                    .to_string(),
                )
            }
            _ => None,
        };
        let model = req.model.rsplit('/').next().unwrap_or(&req.model);
        let reasoning_model = model.strip_prefix('o').is_some_and(|suffix| {
            let mut chars = suffix.chars();
            chars.next().is_some_and(|c| c.is_ascii_digit())
                && matches!(chars.next(), None | Some('-'))
        });
        Self {
            model: req.model,
            messages,
            tools,
            temperature: req.temperature,
            max_tokens: if reasoning_model {
                None
            } else {
                req.max_tokens
            },
            max_completion_tokens: if reasoning_model {
                req.max_tokens
            } else {
                None
            },
            top_p: req.top_p,
            stop: req.stop,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            reasoning_effort,
            response_format: req.response_format.as_ref().map(openai_response_format),
        }
    }
}

/// `stream_options` wire 形态 —— 目前只有 `include_usage` 一项。
#[derive(Debug, Serialize)]
pub struct StreamOptions {
    include_usage: bool,
}

fn push_message(m: ChatMessage, out: &mut Vec<Value>) {
    match m {
        ChatMessage::System(s) => out.push(serde_json::json!({"role": "system", "content": s})),
        ChatMessage::User(u) => {
            // 把文本块拼接为单字符串,适配 OpenAI 更简单的 schema。
            let mut text = String::new();
            let mut parts: Vec<Value> = Vec::new();
            for b in u.blocks {
                match b {
                    ContentBlock::Text { text: t } => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&t);
                    }
                    ContentBlock::Image { data, mime_type } => {
                        let b64 = super::encode_base64(&data);
                        parts.push(serde_json::json!({
                            "type": "image_url",
                            "image_url": {"url": format!("data:{mime_type};base64,{b64}")}
                        }));
                    }
                    ContentBlock::Audio { data, mime_type } => {
                        let format = mime_type.split('/').nth(1).unwrap_or("wav").to_string();
                        let b64 = super::encode_base64(&data);
                        parts.push(serde_json::json!({
                            "type": "input_audio",
                            "input_audio": {"data": b64, "format": format}
                        }));
                    }
                    ContentBlock::Document {
                        data,
                        mime_type,
                        filename,
                        extracted_text,
                    } => {
                        let piece = if let Some(txt) =
                            extracted_text.as_deref().filter(|s| !s.is_empty())
                        {
                            txt.to_string()
                        } else {
                            let name = filename.as_deref().unwrap_or("document");
                            format!("[document: {name} ({mime_type}), {} bytes]", data.len())
                        };
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&piece);
                    }
                }
            }
            if !parts.is_empty() {
                if !text.is_empty() {
                    parts.insert(0, serde_json::json!({"type": "text", "text": text}));
                }
                out.push(serde_json::json!({"role": "user", "content": parts}));
            } else {
                out.push(serde_json::json!({"role": "user", "content": text}));
            }
        }
        ChatMessage::Assistant(a) => {
            let mut msg = serde_json::json!({"role": "assistant"});
            if let Some(t) = a.text {
                msg["content"] = Value::String(t);
            }
            if !a.tool_calls.is_empty() {
                let tcs: Vec<Value> = a
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {"name": tc.name, "arguments": serde_json::to_string(&tc.arguments).unwrap_or_default()}
                        })
                    })
                    .collect();
                msg["tool_calls"] = Value::Array(tcs);
            }
            out.push(msg);
        }
        ChatMessage::Tool(t) => {
            out.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": t.call_id,
                "content": t.wire_text(),
            }));
        }
    }
}

// (无 async_stream import —— stream_sse 内通过路径使用该宏)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{SystemBlocks, UserContent};

    #[test]
    fn 交错的工具参数按索引归属且首个工具实时输出() {
        let mut tools = StreamingTools::default();
        let first = tools.accept(
            &serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"a","function":{"name":"alpha","arguments":"{\"x\":"}},
                {"index":1,"id":"b","function":{"name":"beta","arguments":"{\"y\":"}}
            ]}}]}),
        );
        assert!(
            matches!(&first[..], [ChatEvent::ToolUseStart { id, name, .. }, ChatEvent::ToolUseDelta(part)]
            if id == "a" && name == "alpha" && part == "{\"x\":")
        );
        let next = tools.accept(
            &serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":1,"function":{"arguments":"2}"}},
                {"index":0,"function":{"arguments":"1}"}}
            ]}}]}),
        );
        assert!(matches!(&next[..], [ChatEvent::ToolUseDelta(part)] if part == "1}"));
        let rest = tools.finish();
        assert!(
            matches!(&rest[..], [ChatEvent::ToolUseStart { id, name, .. }, ChatEvent::ToolUseDelta(a), ChatEvent::ToolUseDelta(b)]
            if id == "b" && name == "beta" && a == "{\"y\":" && b == "2}")
        );
        assert!(tools.finish().is_empty());
    }

    #[test]
    fn 工具标识和名称分片到齐后再输出参数() {
        let mut tools = StreamingTools::default();
        assert!(
            tools
                .accept(
                    &serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                        {"index":0,"id":"a","function":{"arguments":"{}"}}
                    ]}}]})
                )
                .is_empty()
        );
        let events = tools.accept(
            &serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"name":"echo"}}
            ]}}]}),
        );
        assert!(
            matches!(&events[..], [ChatEvent::ToolUseStart { id, name, .. }, ChatEvent::ToolUseDelta(args)]
            if id == "a" && name == "echo" && args == "{}")
        );
    }

    #[test]
    fn 函数名跨分片拼接后才开始调用() {
        let mut tools = StreamingTools::default();
        assert!(
            tools
                .accept(&serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"a","function":{"name":"find_"}}
                ]}}]}))
                .is_empty()
        );
        let events = tools.accept(&serde_json::json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"name":"file","arguments":"{}"}}
        ]}}]}));
        assert!(
            matches!(&events[..], [ChatEvent::ToolUseStart { id, name, .. }, ChatEvent::ToolUseDelta(args)]
            if id == "a" && name == "find_file" && args == "{}")
        );
    }

    /// 版本段拼接规则 —— 无版本段补 /v1;已有版本段(/v1、/v4)
    /// 不重复追加;尾斜杠归一。
    #[test]
    fn join_endpoint_respects_version_segment() {
        let j = crate::providers::join_versioned_endpoint;
        assert_eq!(
            j("https://api.openai.com", "/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        // OpenAI SDK 风格(带 /v1):不再拼出 /v1/v1/...。
        assert_eq!(
            j("https://gw.example.com/v1", "/chat/completions"),
            "https://gw.example.com/v1/chat/completions"
        );
        // 智谱式版本段(/api/paas/v4):正确落到 v4 下。
        assert_eq!(
            j("https://open.bigmodel.cn/api/paas/v4", "/chat/completions"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        // 尾斜杠归一。
        assert_eq!(
            j("https://gw.example.com/v1/", "/models"),
            "https://gw.example.com/v1/models"
        );
        // 非数字版本段不算版本段(仍补 /v1)。
        assert_eq!(
            j("https://gw.example.com/api", "/models"),
            "https://gw.example.com/api/v1/models"
        );
    }

    #[test]
    fn 清单解析_取id与上下文窗口() {
        let body = serde_json::json!({
            "object": "list",
            "data": [
                {"id": "cohere/north-mini-code:free", "context_length": 256000, "owned_by": "kilo"},
                {"id": "a-model", "top_provider": {"context_length": 1000000}}
            ]
        });
        let list = parse_model_listing(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "cohere/north-mini-code:free");
        assert_eq!(list[0].context_window, Some(256000));
        assert_eq!(list[0].owned_by.as_deref(), Some("kilo"));
        assert_eq!(list[1].context_window, Some(1000000));
    }

    #[test]
    fn 清单解析_显式免费标记优先() {
        let body = serde_json::json!({
            "data": [
                {"id": "x-free", "isFree": true},
                {"id": "y-paid", "isFree": false},
                {"id": "z-pricing-zero", "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "w-pricing-paid", "pricing": {"prompt": "3", "completion": "15"}},
                {"id": "v-no-marker"}
            ]
        });
        let list = parse_model_listing(&body);
        assert_eq!(list[0].is_free, Some(true));
        assert_eq!(list[1].is_free, Some(false));
        assert_eq!(list[2].is_free, Some(true));
        assert_eq!(list[3].is_free, Some(false));
        assert_eq!(list[4].is_free, None);
    }

    #[test]
    fn 清单解析_空data返回空列表() {
        let body = serde_json::json!({"object": "list"});
        assert!(parse_model_listing(&body).is_empty());
    }

    #[test]
    fn 清单解析_读思考档位菜单() {
        let body = serde_json::json!({
            "data": [{"id": "m", "x_ofm_efforts": ["none", "low", "high"]}]
        });
        let list = parse_model_listing(&body);
        assert_eq!(
            list[0].efforts.as_deref(),
            Some(["none".to_string(), "low".to_string(), "high".to_string()].as_slice())
        );
    }

    #[test]
    fn 思考字段回落_读delta_reasoning() {
        // R1:部分兼容端点(免费模型池)用 `reasoning` 而非 `reasoning_content`。
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"reasoning": "thinking..."}}]
        });
        let events = parse_chunk(&chunk);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingDelta(s) if s == "thinking..."))
        );
    }

    /// R2:错误帧(`data: {"error":{...}}`)必须变成 Error 事件 ——
    /// 此前整块被丢弃,turn 会以「success + 0 token」收场,真实错误静默丢失。
    #[test]
    fn 流内错误帧_产出error事件() {
        let chunk = serde_json::json!({
            "error": {
                "message": "This model is not available in your country",
                "type": "server_error"
            }
        });
        let events = parse_chunk(&chunk);
        let err = events
            .iter()
            .find_map(|e| match e {
                ChatEvent::Error(e) => Some(e),
                _ => None,
            })
            .expect("错误帧必须产出 Error 事件");
        match err {
            LlmError::Provider { status, message } => {
                assert_eq!(*status, 200, "HTTP 层确实是 200 —— 错误在流里");
                assert!(
                    message.contains("not available in your country"),
                    "{message}"
                );
            }
            other => panic!("期望 Provider 错误,得到 {other:?}"),
        }
        // 不得同时产出正文 —— 错误帧不是内容帧。
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(_) | ChatEvent::ThinkingDelta(_)))
        );
    }

    /// R2:流内错误帧自报限流时,语义对齐 HTTP 429 —— 走冷却 + failover。
    #[test]
    fn 流内错误帧_限流语义对齐429() {
        let chunk = serde_json::json!({
            "error": {
                "message": "Free usage limit reached.",
                "type": "rate_limit_error",
                "code": "RATE_LIMIT"
            }
        });
        let events = parse_chunk(&chunk);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::Error(LlmError::RateLimited { .. })))
        );
    }

    /// 流内错误帧报 insufficient_quota 时保留耗尽错误详情而非退化成限流。
    #[test]
    fn 流内错误帧_配额耗尽保留耗尽错误() {
        let chunk = serde_json::json!({
            "error": {
                "message": "You exceeded your current quota",
                "type": "insufficient_quota",
                "code": "insufficient_quota"
            }
        });
        let events = parse_chunk(&chunk);
        let err = events
            .iter()
            .find_map(|e| match e {
                ChatEvent::Error(e) => Some(e),
                _ => None,
            })
            .expect("必须产出 Error");
        match err {
            LlmError::Provider { status, message } => {
                assert_eq!(*status, 200);
                assert!(message.contains("insufficient_quota"), "{message}");
                assert!(
                    crate::billing::exhaustion::classify_exhaustion(*status, message).is_some(),
                    "下游应识别为耗尽:{message}"
                );
            }
            other => panic!("期望保留耗尽详情的 Provider 错误,实际 {other:?}"),
        }
    }

    /// 普通 chunk 不带 `error` 字段时,行为不变(不误伤)。
    #[test]
    fn 普通chunk不受流内错误处理影响() {
        let chunk = serde_json::json!({
            "id": "x", "model": "m",
            "choices": [{"index": 0, "delta": {"content": "hi"}}]
        });
        let events = parse_chunk(&chunk);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(s) if s == "hi"))
        );
        assert!(!events.iter().any(|e| matches!(e, ChatEvent::Error(_))));
    }

    #[test]
    fn 思考字段_两者并存时reasoning_content优先() {
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {
                "reasoning_content": "primary",
                "reasoning": "secondary"
            }}]
        });
        let events = parse_chunk(&chunk);
        let deltas: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ThinkingDelta(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 1, "只应产出一条思考增量:{deltas:?}");
        assert_eq!(deltas[0], "primary");
    }

    #[test]
    fn 思考字段_都没有时不产出思考事件() {
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "hi"}}]
        });
        let events = parse_chunk(&chunk);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingDelta(_)))
        );
    }

    #[test]
    fn tool_images_follow_the_complete_tool_result_batch() {
        use crate::request::{
            AssistantContent, ChatMessage, ChatRequest, ContentBlock, ToolCallRequest, ToolResult,
        };
        let call = |id: &str| ToolCallRequest {
            id: id.into(),
            name: "echo".into(),
            arguments: serde_json::json!({}),
        };
        let req = ChatRequest {
            messages: vec![
                ChatMessage::Assistant(AssistantContent {
                    tool_calls: vec![call("a"), call("b")],
                    ..Default::default()
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "a".into(),
                    content: vec![ContentBlock::Image {
                        data: vec![0x89, b'P', b'N', b'G'],
                        mime_type: "image/png".into(),
                    }],
                    is_error: false,
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "b".into(),
                    content: vec![ContentBlock::text("完成")],
                    is_error: false,
                }),
            ],
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        let roles: Vec<_> = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
        assert_eq!(
            wire["messages"][3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw=="
        );
    }

    /// 回归:空工具结果必须序列化为占位文本,而不是空串。
    ///
    /// 修复原因/依据:部分 OpenAI 兼容网关路线对 `"content": ""` 的 tool
    /// 消息直接返回 400(空信箱场景的 `read_messages` 即稳定触发),空串对
    /// 模型也无信息量。无内容块与仅空白两种形态都归一为占位。
    #[test]
    fn 空工具结果序列化为占位文本而非空串() {
        use crate::request::{ChatMessage, ChatRequest, ContentBlock, ToolResult};
        for content in [
            vec![],
            vec![ContentBlock::text("")],
            vec![ContentBlock::text("  \n")],
        ] {
            let req = ChatRequest {
                messages: vec![ChatMessage::Tool(ToolResult {
                    call_id: "c1".into(),
                    content,
                    is_error: false,
                })],
                ..Default::default()
            };
            let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
            assert_eq!(
                wire["messages"][0]["content"], "(no output)",
                "空工具结果不得以空串上 wire"
            );
        }
    }

    #[test]
    fn base64_roundtrip_known_values() {
        assert_eq!(super::super::encode_base64(b""), "");
        assert_eq!(super::super::encode_base64(b"f"), "Zg==");
        assert_eq!(super::super::encode_base64(b"fo"), "Zm8=");
        assert_eq!(super::super::encode_base64(b"foo"), "Zm9v");
        assert_eq!(super::super::encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(super::super::encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(super::super::encode_base64(b"foobar"), "Zm9vYmFy");
    }

    // ── v1.10 功能4:思考强度按模型族钳制后上 wire ──────────────────

    /// 构造带 thinking 的最小请求(不发网络,只走 From<ChatRequest> 转换)。
    fn req_with_effort(model: &str, effort: crate::request::ReasoningEffort) -> ChatRequest {
        ChatRequest {
            model: model.to_string(),
            thinking: Some(ThinkingConfig::OpenAIReasoning { effort }),
            ..Default::default()
        }
    }

    #[test]
    fn 思考强度_qwen系ultra钳制到high() {
        let wire = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "qwen3-max",
            crate::request::ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire["reasoning_effort"], "high", "qwen 系最高 high");
    }

    #[test]
    fn 思考强度_deepseek系ultra钳制到max() {
        let wire = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "deepseek-reasoner",
            crate::request::ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire["reasoning_effort"], "max", "deepseek 系最高 max");
    }

    #[test]
    fn 思考强度_openai系ultra原样上wire() {
        let wire = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "gpt-5.1",
            crate::request::ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(
            wire["reasoning_effort"], "ultra",
            "OpenAI gpt-5/o 系支持 ultra"
        );
        // o 系前缀同理。
        let wire_o = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "o3-mini",
            crate::request::ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(wire_o["reasoning_effort"], "ultra");
    }

    #[test]
    fn 思考强度_未知模型ultra钳制到high() {
        let wire = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "some-private-model",
            crate::request::ReasoningEffort::Ultra,
        )))
        .unwrap();
        assert_eq!(
            wire["reasoning_effort"], "high",
            "未知模型保守只发到 high,避免整请求被兼容端点拒绝"
        );
    }

    #[test]
    fn 思考强度_低档位不被抬升() {
        // 钳制只降不升:qwen 上请求 low 仍是 low。
        let wire = serde_json::to_value(OpenAIRequest::from(req_with_effort(
            "qwen3-max",
            crate::request::ReasoningEffort::Low,
        )))
        .unwrap();
        assert_eq!(wire["reasoning_effort"], "low");
        // 未设置 thinking → 不发 reasoning_effort 字段(历史行为不变)。
        let wire_none = serde_json::to_value(OpenAIRequest::from(ChatRequest {
            model: "gpt-5.1".into(),
            ..Default::default()
        }))
        .unwrap();
        assert!(wire_none.get("reasoning_effort").is_none());
    }

    #[test]
    fn openai_request_basic() {
        let req = ChatRequest {
            response_format: None,
            model: "gpt-4o".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            })],
            tools: vec![],
            system: SystemBlocks::default(),
            temperature: Some(0.5),
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert_eq!(v["model"], "gpt-4o");
        assert_eq!(v["stream"], true);
        assert_eq!(v["temperature"], 0.5);
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hi");
    }

    #[test]
    fn parse_chunk_text_and_usage() {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {"content": "Hello"},
                "finish_reason": null
            }]
        });
        let evs = parse_chunk(&chunk);
        assert!(
            evs.iter()
                .any(|e| matches!(e, ChatEvent::MessageStart { .. }))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(s) if s == "Hello"))
        );

        let stop = serde_json::json!({
            "choices": [{"finish_reason": "stop"}]
        });
        let evs = parse_chunk(&stop);
        assert!(evs.iter().any(|e| matches!(e, ChatEvent::MessageStop)));

        let usage = serde_json::json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 3}}
        });
        let evs = parse_chunk(&usage);
        assert!(matches!(
            evs.as_slice(),
            [ChatEvent::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: 3,
                cache_write_tokens: 0,
            }]
        ));

        // 兼容网关：cache_write_tokens 与其它方言 cached 字段及未折入分段保护。
        let relay_usage = serde_json::json!({
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 40},
                "prompt_cache_hit_tokens": 500
            }
        });
        let evs = parse_chunk(&relay_usage);
        assert!(matches!(
            evs.as_slice(),
            [ChatEvent::Usage {
                input_tokens: 660,
                output_tokens: 20,
                cached_tokens: 500,
                cache_write_tokens: 40,
            }]
        ));
    }

    #[test]
    fn classify_status_401() {
        let h = reqwest::header::HeaderMap::new();
        let e = classify_status(401, "bad", &h);
        assert!(matches!(e, LlmError::Auth));
    }

    #[test]
    fn classify_status_429_honors_retry_after() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "5".parse().unwrap());
        let e = classify_status(429, "rate", &h);
        match e {
            LlmError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 5000),
            _ => panic!("expected RateLimited"),
        }
    }

    #[test]
    fn classify_status_context_length() {
        let h = reqwest::header::HeaderMap::new();
        let e = classify_status(400, r#"{"error":{"code":"context_length_exceeded"}}"#, &h);
        assert!(matches!(e, LlmError::ContextLengthExceeded { .. }));
    }

    /// v1.0.0-rc2：`OpenAIClient` 重写 `provider_kind() = OpenAI`。
    #[test]
    fn provider_kind_reports_openai() {
        let client = OpenAIClient::new(OpenAIConfig::default()).unwrap();
        assert_eq!(client.provider_kind(), crate::ProviderKind::OpenAI);
        assert_eq!(client.name(), "openai");
    }

    /// v1.x: OpenAI `prompt_caching` 标 `true` —— 表示本 provider 有缓存
    /// 语义(服务端自动缓存 ≥1024 token 前缀)。注入器对 OpenAI 是纯 no-op
    /// (`From<ChatRequest>` 不读 `system`/`cache_control`/`metadata`),
    /// 故出站 body 无 `cache_control` 字段(wire 安全)。
    #[test]
    fn openai_capabilities_advertise_prompt_caching() {
        let client = OpenAIClient::new(OpenAIConfig::default()).unwrap();
        assert!(
            client.capabilities().prompt_caching,
            "OpenAI 应标 prompt_caching = true"
        );
    }

    /// 出站 body 不含 `cache_control` 字段 —— `From<ChatRequest>` 不读
    /// `cache_control`/`system`/`metadata`,故翻转 `prompt_caching` 标志对
    /// wire 是纯 no-op(OpenAI 服务端自动缓存,无需显式 cache breakpoint)。
    #[test]
    fn openai_request_body_has_no_cache_control() {
        let req = ChatRequest {
            response_format: None,
            model: "gpt-4o".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            })],
            tools: vec![],
            // 故意填 cache_control —— 证明 From<ChatRequest> 不读它。
            system: SystemBlocks(vec![crate::request::SystemBlock {
                text: "sys".into(),
                cache_control: Some(crate::request::CacheControl {
                    kind: crate::request::CacheControlKind::Ephemeral,
                    ttl: Some(crate::request::CacheTtl::OneHour),
                }),
                ephemeral: false,
            }]),
            temperature: None,
            max_tokens: None,
            top_p: None,
            thinking: None,
            cache_control: vec![crate::request::CacheBreak {
                after_message_index: 0,
                ttl: crate::request::CacheTtl::OneHour,
            }],
            metadata: {
                let mut m = std::collections::HashMap::new();
                m.insert("cache_break_tool".to_string(), "true".to_string());
                m
            },
            stop: vec![],
        };
        let v: Value = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        let body = v.to_string();
        assert!(
            !body.contains("cache_control"),
            "OpenAI 出站 body 不应含 cache_control,wire 是 no-op;got: {body}"
        );
    }

    /// 流式 usage 必须显式请求:缺 `stream_options.include_usage` 时
    /// OpenAI 兼容服务端不在流里下发 usage 帧 → `token_count` 恒 0
    /// (GUI 用量/配额/成本全部失真,实机测试在 vLLM 网关上复现)。
    #[test]
    fn openai_stream_request_asks_for_usage() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            })],
            ..Default::default()
        };
        let v: Value = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert_eq!(
            v.get("stream").and_then(Value::as_bool),
            Some(true),
            "出站请求应为流式;got: {v}"
        );
        assert_eq!(
            v.pointer("/stream_options/include_usage")
                .and_then(Value::as_bool),
            Some(true),
            "流式请求必须带 stream_options.include_usage,否则服务端不下发 usage;got: {v}"
        );
    }
    // ── v1.4 B1:response_format 映射 ─────────────────────────────

    #[test]
    fn openai_response_format_none_omitted() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![crate::request::ContentBlock::text("hi")],
            })],
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert!(
            wire.get("response_format").is_none(),
            "无 response_format 时不得序列化该字段: {wire}"
        );
    }

    #[test]
    fn openai_response_format_json_object_mapping() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            response_format: Some(crate::ResponseFormat::JsonObject),
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert_eq!(wire["response_format"]["type"], "json_object");
    }

    #[test]
    fn openai_response_format_json_schema_mapping() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "answer".into(),
                schema: serde_json::json!({"type": "object", "properties": {}}),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert_eq!(wire["response_format"]["type"], "json_schema");
        assert_eq!(wire["response_format"]["json_schema"]["name"], "answer");
        assert_eq!(wire["response_format"]["json_schema"]["strict"], true);
        assert_eq!(
            wire["response_format"]["json_schema"]["schema"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn openai_response_format_and_tools_fold_strict_constraints() {
        let mut meta = std::collections::HashMap::new();
        meta.insert("strict_tools".into(), "true".into());
        let req = ChatRequest {
            model: "gpt-4o".into(),
            tools: vec![ToolSpec::Function {
                name: "calc".into(),
                description: "calc".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"age": {"type": "integer", "minimum": 18}}
                }),
            }],
            metadata: meta,
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "profile".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {"code": {"type": "string", "pattern": "^[A-Z]+$"}}
                }),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        let rf_schema = &wire["response_format"]["json_schema"]["schema"];
        assert!(rf_schema["properties"]["code"].get("pattern").is_none());
        assert!(
            rf_schema["description"]
                .as_str()
                .unwrap()
                .contains("pattern"),
            "被折叠约束应写进 schema description: {rf_schema}"
        );
        let fn_tool = &wire["tools"][0]["function"];
        assert_eq!(fn_tool["strict"], true);
        assert_eq!(fn_tool["parameters"]["additionalProperties"], false);
        assert!(fn_tool["description"].as_str().unwrap().contains("minimum"));
    }

    #[test]
    fn openai_response_format_sanitizes_name_and_downgrades_unfoldable_strict() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "我的 schema.v1!".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "x": {"anyOf": [{"type": "string"}, {"type": "number"}]}
                    }
                }),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        assert_eq!(wire["response_format"]["json_schema"]["name"], "schema_v1");
        assert_eq!(wire["response_format"]["json_schema"]["strict"], false);
    }

    #[test]
    fn openai_parse_chunk_reports_refusal_as_error() {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1",
            "model": "gpt-4o",
            "choices": [{"index": 0, "delta": {"refusal": "cannot comply"}}]
        });
        let events = parse_chunk(&chunk);
        assert!(events.iter().any(|ev| matches!(
            ev,
            ChatEvent::Error(LlmError::Provider { status: 200, message })
                if message.contains("cannot comply")
        )));
    }
}

#[cfg(test)]
mod system_fold_tests {
    use super::*;
    use crate::request::{ChatMessage, ContentBlock, SystemBlock, SystemBlocks, UserContent};

    fn user(text: &str) -> ChatMessage {
        ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text(text)],
        })
    }

    /// 内联 System(压缩摘要 / hook 注入)不能原样留在消息中途 —— 严格网关
    /// 会以「System message must be at the beginning.」400 拒绝。折叠后线上
    /// 只有一条首位 system,内容完整保留。
    #[test]
    fn 内联system折叠为单条首位system消息() {
        let req = ChatRequest {
            model: "deepseek-chat".into(),
            messages: vec![
                user("第一问"),
                ChatMessage::Assistant(crate::request::AssistantContent::default()),
                ChatMessage::System("hook 注入的提醒".into()),
            ],
            system: SystemBlocks(vec![SystemBlock {
                text: "核心 prompt".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            ..Default::default()
        };
        let wire = serde_json::to_value(OpenAIRequest::from(req)).unwrap();
        let msgs = wire["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant"]);
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(sys.contains("核心 prompt"), "system 应含核心 prompt: {sys}");
        assert!(
            sys.contains("hook 注入的提醒"),
            "system 应含注入内容: {sys}"
        );
    }
}
