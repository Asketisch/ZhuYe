//! Google AI(Gemini)provider —— `generateContent` 流式。
//!
//! 请求体:`POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse`,
//! 认证走 `x-goog-api-key`(官方)或 `Authorization: Bearer`(第三方
//! Gemini 兼容网关)。解析 SSE `data: {...}` 分块并映射为 `ChatEvent`。
//!
//! 线格式要点(与 OpenAI / Anthropic 的三个关键差异):
//! - `contents` 只有 `user` / `model` 两种 role,system 走顶层
//!   `systemInstruction`,tool 结果不是独立 role 而是 `user` 消息里的
//!   `functionResponse` part(按**工具名**而非 call_id 配对);
//! - 工具调用参数整块到达(`functionCall.args` 是完整 JSON 对象,无
//!   增量分片),id 由本适配层合成(线缆上不存在);
//! - `usageMetadata.promptTokenCount` 是「本次 prompt 的全部输入」,
//!   `cachedContentTokenCount` 是其子集 —— 与 OpenAI 同口径,
//!   **无需** Anthropic 式的 `fold_cache_segments` 折入(契约 6)。

use std::collections::HashMap;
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
    CredentialAuthResolver, HeaderAuthKind, apply_resolved_auth, send_with_auth_retry,
};

use crate::capabilities::Capabilities;
use crate::client::ModelClient;
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::{ChatMessage, ChatRequest, ContentBlock, ThinkingConfig, ToolSpec};

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// Google AI 的默认版本段。`v1beta` 承载最新能力(含 `responseJsonSchema`
/// 与 thinkingConfig);第三方网关的 base_url 已带版本段时不重复追加。
const DEFAULT_API_VERSION: &str = "v1beta";

#[derive(Debug, Clone)]
pub struct GoogleConfig {
    pub api_key: String,
    pub base_url: Option<String>,
    pub timeout: Duration,
    /// `[model_group] temperature` 组级默认采样温度。请求侧显式值
    /// 优先;`None` 不发送该字段(provider 默认)。
    pub temperature: Option<f32>,
    /// 组级默认输出上限(`generationConfig.maxOutputTokens`)。
    /// 请求侧显式值优先;`None` 不发送该字段。
    pub max_tokens: Option<u32>,
}

impl Default for GoogleConfig {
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

pub struct GoogleClient {
    config: GoogleConfig,
    http: reqwest::Client,
    auth_resolver: Option<Arc<dyn CredentialAuthResolver>>,
}

impl GoogleClient {
    pub fn new(config: GoogleConfig) -> Result<Self, LlmError> {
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

/// 拼 Gemini 端点:base 无版本段时补默认版本段,已有版本段(`/v1` /
/// `/v1beta` / `/v1alpha`)直接接 path。Gemini 的版本段带字母后缀
/// (`v1beta`),[`super::join_versioned_endpoint`] 的 `v<纯数字>` 规则
/// 识别不了,这里用同思路的专用版本段规则。
fn gemini_endpoint(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let last = base.rsplit('/').next().unwrap_or("");
    let is_version_segment =
        last == "v1" || last == "v1beta" || last == "v1alpha" || last == "v1beta1";
    if is_version_segment {
        format!("{base}{path}")
    } else {
        format!("{base}/{DEFAULT_API_VERSION}{path}")
    }
}

/// 模型清单 / chat 共用的模型段:用户写 `gemini-2.5-flash` 或
/// `models/gemini-2.5-flash` 都归一成裸 id(清单条目的 `name` 带
/// `models/` 前缀,存进配置后回填不能拼出 `models/models/...`)。
fn normalize_model_id(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

#[async_trait]
impl ModelClient for GoogleClient {
    fn name(&self) -> &str {
        "google"
    }

    fn provider_kind(&self) -> crate::ProviderKind {
        crate::ProviderKind::Google
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            // Gemini 的 prompt caching 是服务端行为(2.5 系隐式缓存 +
            // 显式 context caching),命中经 `cachedContentTokenCount`
            // 报回。注入器对本 provider 是纯 no-op(`From<ChatRequest>`
            // 不读 `cache_control`/`metadata`),标 `true` 仅表示
            // 「本 provider 有缓存语义」,不影响出站 wire(与 OpenAI 同口径)。
            prompt_caching: true,
            // 2.5 系支持 `thinkingConfig.thinkingBudget`;`ThinkingConfig::
            // Enabled { budget_tokens }` 映射为该字段(见 `generation_config`)。
            extended_thinking: true,
            vision: true,
            json_mode: true,     // responseMimeType + responseJsonSchema
            system_blocks: true, // systemInstruction 接受多 text part
        }
    }

    fn warming_replayable(&self, request: &ChatRequest) -> bool {
        // 显式 thinking(`Enabled { budget_tokens }`)不可重放:Gemini 要求
        // `thinkingBudget < maxOutputTokens`,1-token 重放会被 API 直接
        // 拒绝(保温重放只能改 maxOutputTokens,不能动 thinkingConfig,
        // 否则缓存键就变了)。与 Anthropic 的同名约束同型。
        !matches!(request.thinking, Some(ThinkingConfig::Enabled { .. }))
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
        let wire = GeminiRequest::from(request);
        let body: Value =
            serde_json::to_value(&wire).map_err(|e| LlmError::Internal(e.to_string()))?;

        let payload_str = body.to_string();
        let model = normalize_model_id(&wire.model).to_string();
        let response = send_with_auth_retry(
            &self.config.api_key,
            self.auth_resolver.as_ref(),
            &cancel,
            |auth| {
                let effective_base = auth
                    .base_url_override
                    .as_deref()
                    .or(self.config.base_url.as_deref());
                let is_official =
                    effective_base.is_none_or(|u| u.contains("generativelanguage.googleapis.com"));
                let base = effective_base
                    .unwrap_or(DEFAULT_BASE_URL)
                    .trim_end_matches('/');
                let url = format!(
                    "{}?alt=sse",
                    gemini_endpoint(base, &format!("/models/{model}:streamGenerateContent"))
                );
                let kind = if is_official {
                    HeaderAuthKind::XGoogApiKey
                } else {
                    HeaderAuthKind::Bearer
                };
                let req = self
                    .http
                    .post(&url)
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
        let response =
            crate::providers::ensure_sse_response(response, "streamGenerateContent").await?;
        Ok(Box::pin(stream_sse(response, cancel)))
    }

    /// 拉取 Google AI 的模型清单(`GET {base}/{version}/models`)。
    ///
    /// 语义对齐 `OpenAIClient::list_models`:空 key 不发认证头;
    /// 404/405 → `Ok(None)`(端点不提供清单,诚实降级);其余状态如实报错。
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
                let is_official =
                    effective_base.is_none_or(|u| u.contains("generativelanguage.googleapis.com"));
                let base = effective_base
                    .unwrap_or(DEFAULT_BASE_URL)
                    .trim_end_matches('/');
                let url = gemini_endpoint(base, "/models");
                let kind = if is_official {
                    HeaderAuthKind::XGoogApiKey
                } else {
                    HeaderAuthKind::Bearer
                };
                let req = self.http.get(&url).header("Accept", "application/json");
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
        Ok(Some(parse_model_listing(&body)))
    }
}

/// 解析 Google AI 的模型清单响应(`{"models":[...]}`)。
///
/// 条目字段:`name`(形如 `models/gemini-2.5-flash`,存 id 时剥前缀)、
/// `displayName`、`inputTokenLimit` / `outputTokenLimit`、
/// `supportedGenerationMethods`。清单不披露视觉能力与免费标记
/// (对应项保持 `None`,由 models.dev 目录按需补齐),不编造。
fn parse_model_listing(body: &Value) -> Vec<ModelInfo> {
    let Some(models) = body.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|entry| {
            let raw_name = entry.get("name").and_then(Value::as_str)?;
            let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
            if id.is_empty() {
                return None;
            }
            Some(ModelInfo {
                id: id.to_string(),
                context_window: entry
                    .get("inputTokenLimit")
                    .and_then(Value::as_u64)
                    .filter(|v| *v > 0 && *v <= u32::MAX as u64)
                    .map(|v| v as u32),
                is_free: None,
                efforts: None,
                owned_by: None,
                supports_vision: None,
                max_output_tokens: entry
                    .get("outputTokenLimit")
                    .and_then(Value::as_u64)
                    .filter(|v| *v > 0 && *v <= u32::MAX as u64)
                    .map(|v| v as u32),
                free_tier: None,
            })
        })
        .collect()
}

fn classify_status(status: u16, body: &str, headers: &reqwest::header::HeaderMap) -> LlmError {
    match status {
        401 | 403 => LlmError::Auth,
        429 => {
            // v1.12 智能切换:429 + 耗尽文案(如 RESOURCE_EXHAUSTED)按耗尽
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
        // 上下文超限:Gemini 的 400 文案形如
        // "input token count ... exceeds the maximum number of tokens
        // allowed"(按字段探测,别家网关换文案时不误伤)。
        400 if body.contains("exceeds the maximum number of tokens") => {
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
    let mut saw_stop = false;
    // MessageStart 只在首个内容帧产出一次(responseId / modelVersion
    // 每帧都带,重复发会让下游收到多个 start)。
    let mut started = false;
    // functionCall 线缆上无 id;按本流内出现顺序合成(工具结果按名字
    // 配对,id 只需在回合内唯一)。
    let mut next_call_index: u64 = 0;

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
                            yield Err(LlmError::SseParse("Gemini 流在终态前结束".into()));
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
                    // Gemini 的 SSE 没有 [DONE] 哨兵帧;空 data 帧跳过。
                    if evt.data.trim().is_empty() {
                        continue;
                    }
                    let val: Value = match serde_json::from_str(&evt.data) {
                        Ok(v) => v,
                        Err(e) => {
                            yield Err(LlmError::SseParse(format!("invalid JSON: {e}")));
                            return;
                        }
                    };
                    for ev in parse_chunk(&val, &mut saw_stop, &mut started, &mut next_call_index) {
                        yield Ok(ev);
                    }
                    if saw_stop {
                        return;
                    }
                }
            }
        }
    }
}

/// 解析单帧 Gemini 流式响应。
///
/// 帧形状:`{"candidates":[{"content":{"parts":[...],"role":"model"},
/// "finishReason":"STOP","index":0}],"usageMetadata":{...},
/// "modelVersion":"...","responseId":"..."}`。usage 帧逐块累积下发,
/// 引擎消费「最后一次」Usage(`model_call/stream.rs` 覆写语义),照常发。
fn parse_chunk(
    v: &Value,
    saw_stop: &mut bool,
    started: &mut bool,
    next_call_index: &mut u64,
) -> Vec<ChatEvent> {
    let mut out = Vec::new();

    // R2(对齐 openai.rs):错误可能**在流里**下发 —— HTTP 仍是 200,
    // 但某一帧是 `data: {"error":{...}}`。显式产出 Error 事件,让错误
    // 沿既有错误通路冒泡;配额 / 限流语义映射 `RateLimited`
    // (RESOURCE_EXHAUSTED / quota / rate 字样),走冷却 + failover。
    if let Some(err) = v.get("error").filter(|e| e.is_object()) {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("provider returned an in-stream error")
            .to_string();
        let tag = err
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| {
                err.get("code")
                    .and_then(Value::as_u64)
                    .map(|_| "google_error")
            })
            .unwrap_or("");
        let is_rate = tag.eq_ignore_ascii_case("RESOURCE_EXHAUSTED")
            || tag.to_lowercase().contains("rate")
            || message.to_lowercase().contains("rate limit")
            || message.to_lowercase().contains("quota");
        let code = err.get("code").and_then(Value::as_u64).unwrap_or(200) as u16;
        out.push(ChatEvent::Error(if is_rate {
            LlmError::RateLimited {
                retry_after_ms: 1000,
            }
        } else {
            LlmError::Provider {
                status: code,
                message,
            }
        }));
        *saw_stop = true;
        return out;
    }

    let Some(candidates) = v.get("candidates").and_then(Value::as_array) else {
        // usage 在无 candidates 的帧上照发(排空路径兜底)。
        if let Some(ev) = usage_event(v) {
            out.push(ev);
        }
        // 无 candidates 且带 promptFeedback.blockReason:prompt 被安全
        // 策略整单拦截,不会有任何内容帧 —— 显式报错并终止,不让流以
        // 「成功但零内容」静默收场。
        if let Some(reason) = v
            .get("promptFeedback")
            .and_then(|pf| pf.get("blockReason"))
            .and_then(Value::as_str)
        {
            out.push(ChatEvent::Error(LlmError::Provider {
                status: 200,
                message: format!("prompt 被 Gemini 安全策略拦截(blockReason: {reason})"),
            }));
            *saw_stop = true;
        }
        return out;
    };

    let response_id = v.get("responseId").and_then(Value::as_str).unwrap_or("");
    let model_version = v.get("modelVersion").and_then(Value::as_str).unwrap_or("");
    // finishReason 攒到内容事件之后统一发 stop(见下方 usage 顺序注释)。
    let mut finish_reason: Option<String> = None;
    for cand in candidates {
        if let Some(content) = cand.get("content") {
            if let Some(parts) = content.get("parts").and_then(Value::as_array) {
                for part in parts {
                    // 提取 Gemini 思考签名 part.thoughtSignature，支持多轮原样回传。
                    if let Some(sig) = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(ChatEvent::ThinkingSignature(sig.to_string()));
                    }
                    // 思考摘要 part:`{"text": "...", "thought": true}`。
                    let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if text.is_empty() {
                            continue;
                        }
                        if is_thought {
                            out.push(ChatEvent::ThinkingDelta(text.to_string()));
                        } else {
                            if !*started && !response_id.is_empty() {
                                out.push(ChatEvent::MessageStart {
                                    id: response_id.to_string(),
                                    model: model_version.to_string(),
                                });
                                *started = true;
                            }
                            out.push(ChatEvent::ContentDelta(text.to_string()));
                        }
                    }
                    // 工具调用:参数整块到达,无增量分片。合成 id 后按
                    // Start + 全量 Delta 发出(与 OpenAI 的聚合终态一致)。
                    if let Some(call) = part.get("functionCall").filter(|c| c.is_object()) {
                        let name = call
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = call
                            .get("args")
                            .cloned()
                            .unwrap_or_else(|| Value::Object(Default::default()));
                        let id = format!("call_{}", next_call_index);
                        *next_call_index += 1;
                        if !*started && !response_id.is_empty() {
                            out.push(ChatEvent::MessageStart {
                                id: response_id.to_string(),
                                model: model_version.to_string(),
                            });
                            *started = true;
                        }
                        out.push(ChatEvent::ToolUseStart {
                            id,
                            name,
                            input_json: String::new(),
                        });
                        out.push(ChatEvent::ToolUseDelta(
                            serde_json::to_string(&args).unwrap_or_default(),
                        ));
                    }
                }
            }
        }
        // finishReason:MAX_TOKENS = 输出触达上限 → 截断(引擎自动续接);
        // 其余(STOP / SAFETY / RECITATION …)一律视为正常收尾 —— SAFETY
        // 属内容策略拦截,续接也不会有产出,plain stop 语义更诚实。
        if let Some(finish) = cand.get("finishReason").and_then(Value::as_str) {
            if !finish.is_empty() && !finish.eq_ignore_ascii_case("null") {
                finish_reason = Some(finish.to_string());
            }
        }
    }

    // 事件顺序:内容 → usage → stop(与 OpenAI 的 usage 帧在 finish
    // 之前到位一致)。usage 取自本帧 `usageMetadata`(每帧累积下发,
    // 引擎消费「最后一次」;无则不发,不编造)。
    if let Some(ev) = usage_event(v) {
        out.push(ev);
    }
    if let Some(reason) = finish_reason {
        *saw_stop = true;
        if reason == "MAX_TOKENS" {
            out.push(ChatEvent::MessageStopTruncated {
                stop_reason: reason,
            });
        } else {
            out.push(ChatEvent::MessageStop);
        }
    }
    out
}

/// 从帧上取 `usageMetadata` 并映射为 `ChatEvent::Usage`(无该字段时
/// 返回 `None`)。`promptTokenCount` 已含 cached 段 —— 契约 6 无需折入。
fn usage_event(v: &Value) -> Option<ChatEvent> {
    let usage = v.get("usageMetadata").filter(|u| u.is_object())?;
    let input = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let output = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    // thinking 模型的思考 token 单列(thoughtsTokenCount),按输出
    // 计费 —— 计入 output 让计费 / 总量口径与上游一致。
    let thoughts = usage
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    Some(ChatEvent::Usage {
        input_tokens: input,
        output_tokens: output.saturating_add(thoughts),
        cached_tokens: cached,
        // Gemini 无显式 cache-write 计费段(context caching 按
        // 存储时长计费,不在 token usage 里)。
        cache_write_tokens: 0,
    })
}

// ── ChatRequest → Gemini request body ────────────────────────────────────────

/// Gemini wire 请求体(camelCase 是 proto3 JSON 的官方字段名)。
/// `model` 不上 wire(`#[serde(skip)]`)—— 模型名在 URL path 上
/// (`/models/{model}:…`),留在结构体里仅供 `stream` 拼 URL。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiRequest {
    contents: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<Value>,
    /// 不上 wire(`#[serde(skip)]`):URL path 携带模型名。
    #[serde(skip)]
    pub model: String,
}

impl From<ChatRequest> for GeminiRequest {
    /// 对测试 / snapshot 公开。生产代码走 `GoogleClient::stream`。
    fn from(mut req: ChatRequest) -> Self {
        // 防御性折叠内联 System(主路径已在 `model_call` 折叠,幂等)。
        // Gemini 的 system 走顶层 systemInstruction,`push_message`
        // 不认内联 System —— 不折叠会直接丢内容。
        req.fold_system_messages();

        let system_instruction = req
            .system
            .0
            .iter()
            .filter(|b| !b.text.is_empty())
            .map(|b| serde_json::json!({"text": b.text}))
            .collect::<Vec<_>>();
        let system_instruction = if system_instruction.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "parts": system_instruction }))
        };

        // call_id → 工具名映射:functionResponse 按**工具名**配对
        // (线缆无 call_id 概念),名字来自同一请求里更早的 assistant
        // tool_calls;找不到时兜底用 call_id(上游仍可读到错误信息)。
        let mut call_names: HashMap<String, String> = HashMap::new();

        for m in &req.messages {
            if let ChatMessage::Assistant(a) = m {
                for tc in &a.tool_calls {
                    call_names.insert(tc.id.clone(), tc.name.clone());
                }
            }
        }

        let mut contents = Vec::new();
        for m in std::mem::take(&mut req.messages) {
            push_message(m, &mut contents, &call_names);
        }

        // 工具声明:单 tool 条目承载全部 functionDeclarations。
        let declarations: Vec<Value> = req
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
                    "parameters": parameters
                }),
            })
            .collect();
        let tools = if declarations.is_empty() {
            Vec::new()
        } else {
            vec![serde_json::json!({"functionDeclarations": declarations})]
        };

        Self {
            contents,
            system_instruction,
            tools,
            generation_config: generation_config(&req),
            model: req.model.clone(),
        }
    }
}

/// `generationConfig` 组装:采样参数 + 结构化输出 + thinking 预算。
/// 全部字段缺席时整体省略(与 provider 默认行为一致)。
fn generation_config(req: &ChatRequest) -> Option<Value> {
    use crate::request::ResponseFormat;
    let mut cfg = serde_json::Map::new();
    if let Some(t) = req.temperature {
        cfg.insert("temperature".into(), serde_json::json!(t));
    }
    if let Some(t) = req.top_p {
        cfg.insert("topP".into(), serde_json::json!(t));
    }
    if let Some(m) = req.max_tokens {
        cfg.insert("maxOutputTokens".into(), serde_json::json!(m));
    }
    if !req.stop.is_empty() {
        cfg.insert("stopSequences".into(), serde_json::json!(req.stop));
    }
    match &req.response_format {
        // `responseJsonSchema` 接受完整 JSON Schema（v1beta 新字段，原生支持
        // minimum/maximum/minLength/pattern/可选字段等约束）。
        // 修复原因/依据：此前将默认 `strict: true` 直接传给 `fold_schema_for_provider`，
        // 会把 Gemini 原生支持的约束提前剥离并强制全部可选字段为必填，反而削弱结构化稳定性。
        Some(ResponseFormat::JsonSchema { schema, .. }) => {
            let mut clean_schema = schema.clone();
            if let Some(obj) = clean_schema.as_object_mut() {
                obj.remove("$schema");
            }
            cfg.insert(
                "responseMimeType".into(),
                serde_json::json!("application/json"),
            );
            cfg.insert("responseJsonSchema".into(), clean_schema);
        }
        Some(ResponseFormat::JsonObject) => {
            cfg.insert(
                "responseMimeType".into(),
                serde_json::json!("application/json"),
            );
        }
        Some(ResponseFormat::Text) | None => {}
    }
    match &req.thinking {
        // 显式思考预算:Enabled 直传;Disabled 关思考(thinkingBudget: 0)。
        // `OpenAIReasoning`(reasoning_effort 配置)是 OpenAI 语义,
        // Gemini 无档位词表,不上 wire(诚实缺省,不猜映射)。
        Some(ThinkingConfig::Enabled { budget_tokens }) => {
            cfg.insert(
                "thinkingConfig".into(),
                serde_json::json!({"thinkingBudget": budget_tokens}),
            );
        }
        Some(ThinkingConfig::Disabled) => {
            cfg.insert(
                "thinkingConfig".into(),
                serde_json::json!({"thinkingBudget": 0}),
            );
        }
        _ => {}
    }
    if cfg.is_empty() {
        None
    } else {
        Some(Value::Object(cfg))
    }
}

/// 单条消息 → Gemini `contents` 条目(role 只有 `user` / `model`)。
fn push_message(m: ChatMessage, out: &mut Vec<Value>, call_names: &HashMap<String, String>) {
    match m {
        ChatMessage::System(_) => {
            // 不可达:From 入口已 fold_system_messages(幂等)。防御性
            // 丢弃 —— System 内容已并入顶层 systemInstruction。
        }
        ChatMessage::User(u) => {
            let mut parts = Vec::new();
            for b in u.blocks {
                match b {
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            parts.push(serde_json::json!({"text": text}));
                        }
                    }
                    ContentBlock::Image { data, mime_type }
                    | ContentBlock::Audio { data, mime_type } => {
                        parts.push(serde_json::json!({
                            "inlineData": {"mimeType": mime_type, "data": super::encode_base64(&data)}
                        }));
                    }
                    ContentBlock::Document {
                        data,
                        mime_type,
                        filename,
                        extracted_text,
                    } => {
                        if !data.is_empty() {
                            parts.push(serde_json::json!({
                                "inlineData": {"mimeType": mime_type, "data": super::encode_base64(&data)}
                            }));
                        } else if let Some(text) = extracted_text {
                            parts.push(serde_json::json!({"text": text}));
                        } else if let Some(name) = filename {
                            parts.push(serde_json::json!({"text": format!("[document: {name}]")}));
                        }
                    }
                }
            }
            if !parts.is_empty() {
                out.push(serde_json::json!({"role": "user", "parts": parts}));
            }
        }
        ChatMessage::Assistant(a) => {
            let mut parts = Vec::new();
            let mut sig_pending = a.thinking_signature.filter(|s| !s.is_empty());
            // 思考摘要回填历史:`{"text": ..., "thought": true, "thoughtSignature": ...}`
            if let Some(t) = &a.thinking {
                if !t.is_empty() {
                    let mut p = serde_json::json!({"text": t, "thought": true});
                    if let Some(sig) = sig_pending.take() {
                        p["thoughtSignature"] = Value::String(sig);
                    }
                    parts.push(p);
                }
            }
            if let Some(t) = &a.text {
                if !t.is_empty() {
                    let mut p = serde_json::json!({"text": t});
                    if let Some(sig) = sig_pending.take() {
                        p["thoughtSignature"] = Value::String(sig);
                    }
                    parts.push(p);
                }
            }
            for tc in &a.tool_calls {
                let mut p = serde_json::json!({
                    "functionCall": {"name": tc.name, "args": tc.arguments}
                });
                if let Some(sig) = sig_pending.take() {
                    p["thoughtSignature"] = Value::String(sig);
                }
                parts.push(p);
            }
            if !parts.is_empty() {
                out.push(serde_json::json!({"role": "model", "parts": parts}));
            }
        }
        ChatMessage::Tool(t) => {
            let name = call_names
                .get(&t.call_id)
                .cloned()
                .unwrap_or_else(|| t.call_id.clone());
            let mut response = serde_json::Map::new();
            response.insert("output".into(), serde_json::json!(t.wire_text()));
            if t.is_error {
                response.insert("is_error".into(), serde_json::json!(true));
            }
            out.push(serde_json::json!({
                "role": "user",
                "parts": [{"functionResponse": {"name": name, "response": Value::Object(response)}}]
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{
        AssistantContent, SystemBlock, SystemBlocks, ToolCallRequest, ToolResult, UserContent,
    };

    fn user(text: &str) -> ChatMessage {
        ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text(text)],
        })
    }

    // ── 请求映射 ─────────────────────────────────────────────────

    /// 回归:空工具结果的 `functionResponse.response.output` 不得为空串。
    ///
    /// 修复原因/依据:与 OpenAI Chat 同源 —— 部分兼容网关拒绝空串工具
    /// 结果(400);线格式层统一归一为占位文本。
    #[test]
    fn 空工具结果输出归一为占位文本() {
        let req = ChatRequest {
            messages: vec![ChatMessage::Tool(ToolResult {
                call_id: "c1".into(),
                content: vec![],
                is_error: false,
            })],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        assert_eq!(
            wire["contents"][0]["parts"][0]["functionResponse"]["response"]["output"],
            "(no output)"
        );
    }

    #[test]
    fn 请求映射_基础文本与system块() {
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            messages: vec![user("hi")],
            system: SystemBlocks(vec![SystemBlock {
                text: "核心 prompt".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            temperature: Some(0.5),
            max_tokens: Some(1024),
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        // 模型名不上 wire(在 URL path 上)。
        assert!(wire.get("model").is_none(), "{wire}");
        let sys = wire["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], "核心 prompt");
        assert_eq!(wire["contents"][0]["role"], "user");
        assert_eq!(wire["contents"][0]["parts"][0]["text"], "hi");
        assert_eq!(wire["generationConfig"]["temperature"], 0.5);
        assert_eq!(wire["generationConfig"]["maxOutputTokens"], 1024);
        assert!(wire.get("tools").is_none(), "无工具时不发 tools 字段");
    }

    #[test]
    fn 请求映射_内联system折叠进system_instruction() {
        // 压缩摘要 / hook 注入走内联 System —— 不折叠会直接丢内容。
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            messages: vec![
                ChatMessage::System("hook 注入的提醒".into()),
                user("第一问"),
                ChatMessage::Assistant(AssistantContent::default()),
                ChatMessage::System("压缩摘要".into()),
            ],
            system: SystemBlocks(vec![SystemBlock {
                text: "核心 prompt".into(),
                cache_control: None,
                ephemeral: false,
            }]),
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        let sys: Vec<&str> = wire["systemInstruction"]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["text"].as_str().unwrap())
            .collect();
        assert_eq!(sys, ["核心 prompt", "hook 注入的提醒", "压缩摘要"]);
        let roles: Vec<&str> = wire["contents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["role"].as_str().unwrap())
            .collect();
        // 空 assistant(text / tool_calls 全空)不产 contents 条目
        // (Gemini 拒绝空 parts),只留真实对话轮次。
        assert_eq!(roles, ["user"], "contents 里不应残留 system");
    }

    #[test]
    fn 请求映射_工具声明与调用与结果() {
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            messages: vec![
                user("列一下文件"),
                ChatMessage::Assistant(AssistantContent {
                    text: Some("我来查看。".into()),
                    tool_calls: vec![ToolCallRequest {
                        id: "call_0".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "/tmp/a"}),
                    }],
                    ..Default::default()
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "call_0".into(),
                    content: vec![ContentBlock::text("文件内容")],
                    is_error: false,
                }),
            ],
            tools: vec![ToolSpec::Function {
                name: "read_file".into(),
                description: "读文件".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        // 工具声明:单 tool 条目 + functionDeclarations。
        let decl = &wire["tools"][0]["functionDeclarations"][0];
        assert_eq!(decl["name"], "read_file");
        assert_eq!(decl["parameters"]["type"], "object");
        // assistant 回合:文本 part + functionCall part,role = model。
        let model_turn = &wire["contents"][1];
        assert_eq!(model_turn["role"], "model");
        assert_eq!(model_turn["parts"][0]["text"], "我来查看。");
        assert_eq!(model_turn["parts"][1]["functionCall"]["name"], "read_file");
        assert_eq!(
            model_turn["parts"][1]["functionCall"]["args"]["path"],
            "/tmp/a"
        );
        // 工具结果:user role 的 functionResponse,**按工具名**配对
        // (call_id 不出现在线缆上)。
        let tool_turn = &wire["contents"][2];
        assert_eq!(tool_turn["role"], "user");
        let fr = &tool_turn["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "read_file");
        assert_eq!(fr["response"]["output"], "文件内容");
        assert!(fr["response"].get("is_error").is_none());
    }

    #[test]
    fn 请求映射_工具结果错误标记与图片占位() {
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            messages: vec![
                ChatMessage::Assistant(AssistantContent {
                    tool_calls: vec![ToolCallRequest {
                        id: "c1".into(),
                        name: "render".into(),
                        arguments: serde_json::json!({}),
                    }],
                    ..Default::default()
                }),
                ChatMessage::Tool(ToolResult {
                    call_id: "c1".into(),
                    content: vec![
                        ContentBlock::text("板面状态"),
                        ContentBlock::Image {
                            data: vec![1; 5000],
                            mime_type: "image/png".into(),
                        },
                    ],
                    is_error: true,
                }),
            ],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        let fr = &wire["contents"][1]["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "render");
        let text = fr["response"]["output"].as_str().unwrap();
        assert!(text.contains("板面状态"));
        // 绝不把字节流灌进文本;is_error 标记在场。
        assert!(!text.contains("[1, 1, 1"));
        assert!(
            fr["response"]["output"]
                .as_str()
                .unwrap()
                .contains("[image: image/png, 5000 bytes]")
        );
        assert_eq!(fr["response"]["is_error"], true);
    }

    #[test]
    fn 请求映射_用户图片走inline_data() {
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![
                    ContentBlock::text("这是什么图"),
                    ContentBlock::Image {
                        data: b"PNG".to_vec(),
                        mime_type: "image/png".into(),
                    },
                ],
            })],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        let img = &wire["contents"][0]["parts"][1]["inlineData"];
        assert_eq!(img["mimeType"], "image/png");
        assert_eq!(img["data"], "UE5H");
    }

    #[test]
    fn 请求映射_结构化输出与thinking预算() {
        let req = ChatRequest {
            model: "gemini-2.5-pro".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "answer".into(),
                schema: serde_json::json!({"type": "object"}),
                strict: true,
            }),
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 4096,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        assert_eq!(
            wire["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            wire["generationConfig"]["responseJsonSchema"]["type"],
            "object"
        );
        assert_eq!(
            wire["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            4096
        );
        // 含原生 JSON Schema 约束且 strict: true 时，Gemini 不应提前剥离约束或强制可选字段。
        let constrained = ChatRequest {
            model: "gemini-2.5-pro".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "profile".into(),
                schema: serde_json::json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "required": ["code"],
                    "properties": {
                        "code": {"type": "string", "pattern": "^[A-Z]+$"},
                        "note": {"type": "string", "minLength": 2}
                    }
                }),
                strict: true,
            }),
            ..Default::default()
        };
        let wire_constrained = serde_json::to_value(GeminiRequest::from(constrained)).unwrap();
        let rs = &wire_constrained["generationConfig"]["responseJsonSchema"];
        assert!(rs.get("$schema").is_none(), "应移除顶层 $schema");
        assert_eq!(rs["properties"]["code"]["pattern"], "^[A-Z]+$");
        assert_eq!(rs["properties"]["note"]["minLength"], 2);
        assert_eq!(rs["required"], serde_json::json!(["code"]));
        // Disabled → thinkingBudget: 0(关思考)。
        let off = ChatRequest {
            model: "gemini-2.5-flash".into(),
            thinking: Some(ThinkingConfig::Disabled),
            ..Default::default()
        };
        let wire_off = serde_json::to_value(GeminiRequest::from(off)).unwrap();
        assert_eq!(
            wire_off["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );
        // OpenAIReasoning 是 OpenAI 语义,不上 Gemini wire。
        let oa = ChatRequest {
            model: "gemini-2.5-flash".into(),
            thinking: Some(ThinkingConfig::OpenAIReasoning {
                effort: crate::request::ReasoningEffort::High,
            }),
            ..Default::default()
        };
        let wire_oa = serde_json::to_value(GeminiRequest::from(oa)).unwrap();
        assert!(wire_oa.get("generationConfig").is_none(), "{wire_oa}");
    }

    #[test]
    fn 请求映射_stop序列与全缺省省略generation_config() {
        let req = ChatRequest {
            model: "gemini-2.5-flash".into(),
            stop: vec!["END".into()],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        assert_eq!(wire["generationConfig"]["stopSequences"][0], "END");
        let bare = ChatRequest {
            model: "gemini-2.5-flash".into(),
            ..Default::default()
        };
        let wire_bare = serde_json::to_value(GeminiRequest::from(bare)).unwrap();
        assert!(wire_bare.get("generationConfig").is_none());
        assert!(wire_bare.get("systemInstruction").is_none());
    }

    #[test]
    fn 端点拼接_版本段识别() {
        // 官方裸域 → 补默认版本段。
        assert_eq!(
            gemini_endpoint("https://generativelanguage.googleapis.com", "/models"),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        // base 已带版本段(/v1beta、/v1)→ 不重复追加。
        assert_eq!(
            gemini_endpoint("https://gw.example.com/v1beta", "/models"),
            "https://gw.example.com/v1beta/models"
        );
        assert_eq!(
            gemini_endpoint("https://gw.example.com/v1", "/models"),
            "https://gw.example.com/v1/models"
        );
        // 尾斜杠归一。
        assert_eq!(
            gemini_endpoint("https://gw.example.com/v1beta/", "/models"),
            "https://gw.example.com/v1beta/models"
        );
        // 非版本段路径原样保留(网关自定义前缀)。
        assert_eq!(
            gemini_endpoint("https://gw.example.com/api/google", "/models"),
            "https://gw.example.com/api/google/v1beta/models"
        );
    }

    #[test]
    fn 模型id归一_剥models前缀() {
        assert_eq!(normalize_model_id("gemini-2.5-flash"), "gemini-2.5-flash");
        assert_eq!(
            normalize_model_id("models/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
    }

    // ── SSE 解析 ─────────────────────────────────────────────────

    #[test]
    fn sse解析_文本与usage与正常收尾() {
        let frame = serde_json::json!({
            "candidates": [{
                "content": {"parts": [{"text": "你好"}], "role": "model"},
                "finishReason": "STOP",
                "index": 0
            }],
            "usageMetadata": {
                "promptTokenCount": 10,
                "candidatesTokenCount": 5,
                "totalTokenCount": 15,
                "cachedContentTokenCount": 4
            },
            "modelVersion": "gemini-2.5-flash",
            "responseId": "resp-1"
        });
        let mut saw_stop = false;
        let mut started = false;
        let mut idx = 0;
        let events = parse_chunk(&frame, &mut saw_stop, &mut started, &mut idx);
        assert!(matches!(
            &events[..],
            [
                ChatEvent::MessageStart { id, model },
                ChatEvent::ContentDelta(t),
                ChatEvent::Usage { input_tokens, output_tokens, cached_tokens, cache_write_tokens },
                ChatEvent::MessageStop
            ]
            if id == "resp-1" && model == "gemini-2.5-flash"
                && t == "你好"
                && *input_tokens == 10 && *output_tokens == 5
                && *cached_tokens == 4 && *cache_write_tokens == 0
        ));
        assert!(saw_stop);
    }

    /// 契约 6(wire 口径备案):Gemini 的 `promptTokenCount` 本就含
    /// `cachedContentTokenCount`(同 OpenAI),适配层直接透传,
    /// 断言「cached ≤ input」成立 —— 防止未来误加 Anthropic 式折入。
    #[test]
    fn sse解析_cached是input的子集_无需折入() {
        let frame = serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": "x"}]}, "finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 1,
                "cachedContentTokenCount": 30
            }
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        let usage = events.iter().find_map(|e| match e {
            ChatEvent::Usage {
                input_tokens,
                cached_tokens,
                ..
            } => Some((*input_tokens, *cached_tokens)),
            _ => None,
        });
        let (input, cached) = usage.expect("usage 事件");
        assert!(cached <= input, "cached({cached}) 必须 ≤ input({input})");
    }

    #[test]
    fn sse解析_thinking摘要走thinking增量() {
        let frame = serde_json::json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "让我想想", "thought": true},
                    {"text": "答案"}
                ]}
            }]
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingDelta(s) if s == "让我想想"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(s) if s == "答案"))
        );
    }

    #[test]
    fn sse解析_functioncall合成id并全量下发参数() {
        let frame = serde_json::json!({
            "candidates": [{
                "content": {"parts": [
                    {"functionCall": {"name": "read_file", "args": {"path": "/tmp/a"}}},
                    {"functionCall": {"name": "list_dir", "args": {}}}
                ]}
            }],
            "responseId": "resp-2"
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        // 两个调用各产 Start + Delta,id 按序合成,参数一次性全量。
        let starts: Vec<(&String, &String)> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ToolUseStart { id, name, .. } => Some((id, name)),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            vec![
                (&"call_0".to_string(), &"read_file".to_string()),
                (&"call_1".to_string(), &"list_dir".to_string())
            ]
        );
        let deltas: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ToolUseDelta(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 2);
        let args0: Value = serde_json::from_str(deltas[0]).unwrap();
        assert_eq!(args0["path"], "/tmp/a");
        // 缺 args 时兜底空对象(不是 null / 缺字段)。
        assert_eq!(
            serde_json::from_str::<Value>(deltas[1]).unwrap(),
            serde_json::json!({})
        );
        // 首帧带 responseId 时先发 MessageStart(只一次)。
        assert!(matches!(
            events.first(),
            Some(ChatEvent::MessageStart { id, .. }) if id == "resp-2"
        ));
    }

    #[test]
    fn sse解析_超出输出上限上报截断() {
        let frame = serde_json::json!({
            "candidates": [{
                "content": {"parts": [{"text": "截断"}]},
                "finishReason": "MAX_TOKENS"
            }]
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        assert!(matches!(
            &events[..],
            [_, ChatEvent::MessageStopTruncated { stop_reason }] if stop_reason == "MAX_TOKENS"
        ));
    }

    /// R2(对齐 openai.rs):流内错误帧必须产出 Error 事件,配额 /
    /// 限流语义映射 `RateLimited` 走冷却 + failover。
    #[test]
    fn sse解析_流内错误帧_限流语义对齐429() {
        let frame = serde_json::json!({
            "error": {
                "code": 429,
                "message": "Resource has been exhausted (e.g. check quota).",
                "status": "RESOURCE_EXHAUSTED"
            }
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::Error(LlmError::RateLimited { .. }))),
            "{events:?}"
        );
        // 非限流错误 → Provider(status 取 error.code)。
        let frame2 = serde_json::json!({
            "error": {
                "code": 400,
                "message": "Invalid JSON payload received.",
                "status": "INVALID_ARGUMENT"
            }
        });
        let events2 = parse_chunk(&frame2, &mut false, &mut false, &mut 0);
        assert!(matches!(
            &events2[..],
            [ChatEvent::Error(LlmError::Provider { status: 400, .. })]
        ));
    }

    /// prompt 被安全策略整单拦截(candidates 缺席 + promptFeedback
    /// blockReason)→ 显式 Error 事件,不让流静默零内容收场。
    #[test]
    fn sse解析_prompt被拦截产出error事件() {
        let frame = serde_json::json!({
            "promptFeedback": {"blockReason": "SAFETY"}
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        assert!(matches!(
            &events[..],
            [ChatEvent::Error(LlmError::Provider { status: 200, .. })]
        ));
    }

    #[test]
    fn sse解析_finish_reason空值不产生stop() {
        let frame = serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": "hi"}]}, "finishReason": null}]
        });
        let events = parse_chunk(&frame, &mut false, &mut false, &mut 0);
        assert!(!events.iter().any(|e| matches!(
            e,
            ChatEvent::MessageStop | ChatEvent::MessageStopTruncated { .. }
        )));
    }

    // ── 清单解析 ─────────────────────────────────────────────────

    #[test]
    fn 清单解析_剥前缀与窗口与输出上限() {
        let body = serde_json::json!({
            "models": [
                {
                    "name": "models/gemini-2.5-flash",
                    "displayName": "Gemini 2.5 Flash",
                    "inputTokenLimit": 1048576,
                    "outputTokenLimit": 65536,
                    "supportedGenerationMethods": ["generateContent"]
                },
                {"name": "models/embedding-001", "inputTokenLimit": 2048}
            ]
        });
        let list = parse_model_listing(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "gemini-2.5-flash");
        assert_eq!(list[0].context_window, Some(1048576));
        assert_eq!(list[0].max_output_tokens, Some(65536));
        // 清单不披露的字段保持 None(不编造)。
        assert_eq!(list[0].is_free, None);
        assert_eq!(list[0].supports_vision, None);
        assert_eq!(list[1].id, "embedding-001");
        assert_eq!(list[1].max_output_tokens, None);
    }

    #[test]
    fn 清单解析_空models返回空列表() {
        assert!(parse_model_listing(&serde_json::json!({"models": []})).is_empty());
        assert!(parse_model_listing(&serde_json::json!({"error": {"code": 404}})).is_empty());
    }

    // ── 状态码与保温可行性 ───────────────────────────────────────

    #[test]
    fn classify_status_401_403映射auth() {
        let h = reqwest::header::HeaderMap::new();
        assert!(matches!(
            classify_status(401, "bad key", &h),
            LlmError::Auth
        ));
        assert!(matches!(
            classify_status(403, "restricted", &h),
            LlmError::Auth
        ));
    }

    #[test]
    fn classify_status_429_honors_retry_after() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "7".parse().unwrap());
        match classify_status(429, "quota", &h) {
            LlmError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 7000),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn classify_status_上下文超限文案映射() {
        let h = reqwest::header::HeaderMap::new();
        let e = classify_status(
            400,
            "input token count 2000000 exceeds the maximum number of tokens allowed",
            &h,
        );
        assert!(matches!(e, LlmError::ContextLengthExceeded { .. }));
        // 其它 400 仍是 InvalidRequest。
        let e2 = classify_status(400, "invalid argument", &h);
        assert!(matches!(e2, LlmError::InvalidRequest { .. }));
    }

    #[test]
    fn provider_kind_reports_google() {
        let client = GoogleClient::new(GoogleConfig::default()).unwrap();
        assert_eq!(client.provider_kind(), crate::ProviderKind::Google);
        assert_eq!(client.name(), "google");
    }

    #[test]
    fn capabilities_advertise_tool_use_and_caching() {
        let client = GoogleClient::new(GoogleConfig::default()).unwrap();
        let caps = client.capabilities();
        assert!(caps.tool_use);
        assert!(caps.prompt_caching);
        assert!(caps.extended_thinking);
        assert!(caps.vision);
        assert!(caps.json_mode);
        assert!(caps.system_blocks);
    }

    /// 显式 thinking 不可 1-token 重放(Gemini 要求
    /// `thinkingBudget < maxOutputTokens`,保温重放会被拒)。
    #[test]
    fn warming_replayable_disallows_explicit_thinking() {
        let client = GoogleClient::new(GoogleConfig::default()).unwrap();
        let plain = ChatRequest {
            model: "gemini-2.5-flash".into(),
            ..Default::default()
        };
        assert!(client.warming_replayable(&plain));
        let thinking = ChatRequest {
            model: "gemini-2.5-pro".into(),
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 1024,
            }),
            ..Default::default()
        };
        assert!(!client.warming_replayable(&thinking));
    }

    #[test]
    fn base64_roundtrip_known_values() {
        assert_eq!(super::super::encode_base64(b""), "");
        assert_eq!(super::super::encode_base64(b"f"), "Zg==");
        assert_eq!(super::super::encode_base64(b"fo"), "Zm8=");
        assert_eq!(super::super::encode_base64(b"foo"), "Zm9v");
        assert_eq!(super::super::encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(super::super::encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn thought_signature_and_multimodal_blocks_roundtrip() {
        let mut next_call = 0u64;
        let mut started = false;
        let mut saw_stop = false;
        let parsed = parse_chunk(
            &serde_json::json!({
                "responseId": "r1",
                "modelVersion": "gemini-2.5-pro",
                "candidates": [{
                    "content": {
                        "parts": [
                            {"text": "thinking step", "thought": true, "thoughtSignature": "sig-gem-1"},
                            {"text": "final"}
                        ]
                    }
                }]
            }),
            &mut saw_stop,
            &mut started,
            &mut next_call,
        );
        assert!(
            parsed
                .iter()
                .any(|e| matches!(e, ChatEvent::ThinkingSignature(s) if s == "sig-gem-1"))
        );

        let req = ChatRequest {
            model: "gemini-2.5-pro".into(),
            messages: vec![
                ChatMessage::User(UserContent {
                    blocks: vec![ContentBlock::Document {
                        data: b"%PDF".to_vec(),
                        mime_type: "application/pdf".into(),
                        filename: Some("doc.pdf".into()),
                        extracted_text: None,
                    }],
                }),
                ChatMessage::Assistant(AssistantContent {
                    thinking: Some("thinking step".into()),
                    thinking_signature: Some("sig-gem-1".into()),
                    text: Some("final".into()),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        };
        let wire = serde_json::to_value(GeminiRequest::from(req)).unwrap();
        assert_eq!(
            wire["contents"][0]["parts"][0]["inlineData"]["mimeType"],
            "application/pdf"
        );
        assert_eq!(
            wire["contents"][1]["parts"][0]["thoughtSignature"],
            "sig-gem-1"
        );
    }
}
