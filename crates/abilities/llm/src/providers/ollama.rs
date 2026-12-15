//! Ollama provider —— 原生 `/api/chat` NDJSON 流。
//!
//! 选用原生端点而非 OpenAI-compat `/v1/chat/completions`,理由:
//! - 拿到 `keep_alive` / `num_ctx` / `num_gpu` 等 Ollama 专属字段;
//! - 真 `prompt_eval_count` / `eval_count` 直接从流末尾 `done:true`
//!   chunk 拿到,无需借助 OpenAI 透传的 `prompt_tokens` / `completion_tokens`;
//! - 原生 tool-call 格式(`arguments` 是 JSON object,不是字符串);
//!
//! 流形态:每行一个 JSON 对象,不是 SSE `data:` 前缀。`stream_ndjson`
//! 用 `BufRead::lines()` 风格按 `\n` 切分,逐行 `serde_json::from_str`。

use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use reqwest::Response;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::capabilities::Capabilities;
use crate::client::ModelClient;
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::{ChatMessage, ChatRequest, ContentBlock, ToolSpec, UserContent};

/// Ollama 默认 endpoint,本地 `ollama serve` 监听端口。
const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
/// 默认模型 —— 体积小、社区维护、`ollama pull llama3.2` 一键拉。
const DEFAULT_MODEL: &str = "llama3.2";
/// 默认超时 300s。语义为「建连 + 读空闲」双层超时(见 `stream_http_client`),
/// 非整请求总时长;本地首次模型加载 30s+ 与推理思考期无字节窗口都覆盖。
const DEFAULT_TIMEOUT_SECS: u64 = 300;

#[derive(Debug, Clone)]
pub struct OllamaConfig {
    /// Ollama server URL,默认 `http://127.0.0.1:11434`。
    pub base_url: Option<String>,
    /// 可选;Ollama Cloud / 反向代理带认证时填。
    pub api_key: Option<String>,
    /// `Some(0)` 立即卸载、`Some(-1)` 永久保留、`None` 走 server 默认 5 分钟。
    pub keep_alive_secs: Option<i64>,
    /// 上下文窗口大小(传给 Ollama `options.num_ctx`)。
    pub num_ctx: Option<u32>,
    /// GPU 层数(传给 Ollama `options.num_gpu`)。
    pub num_gpu: Option<u32>,
    /// HTTP 超时(建连 + 读空闲双层,见 `stream_http_client`);本地首次
    /// 模型加载可能较慢,默认 300s。
    pub timeout: Duration,
    /// 默认 model 覆盖。builder 一般已带;这里是兜底。
    pub model: Option<String>,
    /// `[ollama] temperature` 段配置的默认采样温度。请求侧显式值
    /// 优先;`None` 不发送该字段。
    pub temperature: Option<f32>,
    /// `[ollama] max_tokens` 段配置的默认输出上限(映射为
    /// `options.num_predict`)。请求侧显式值优先。
    pub max_tokens: Option<u32>,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            api_key: None,
            keep_alive_secs: None,
            num_ctx: None,
            num_gpu: None,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            model: None,
            temperature: None,
            max_tokens: None,
        }
    }
}

pub struct OllamaClient {
    config: OllamaConfig,
    http: reqwest::Client,
}

impl OllamaClient {
    pub fn new(config: OllamaConfig) -> Result<Self, LlmError> {
        let http = super::stream_http_client(config.timeout)?;
        Ok(Self { config, http })
    }

    fn resolved_base_url(&self) -> String {
        self.config
            .base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string()
    }
}

#[async_trait]
impl ModelClient for OllamaClient {
    fn name(&self) -> &str {
        "ollama"
    }

    fn provider_kind(&self) -> crate::ProviderKind {
        crate::ProviderKind::Ollama
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // 多数 Ollama 模型(qwen2.5 / llama3.1 / mistral-nemo / command-r)
            // 支持 tool call;小模型(llama3.2:1b / 旧 mistral / gemma:2b)不
            // 支持,core 已按 tool_use 过滤 LLM schema,错配时这些
            // 模型会返回 raw text 而非 tool_call。
            tool_use: true,
            // Ollama 不暴露 Anthropic/OpenAI 那种 cache hit 计费;
            // 模型的"留在显存里"是服务端决策,与 LLM token 计费无关。
            prompt_caching: false,
            // Ollama 无 `thinking` 字段;`ChatRequest.thinking` 透传时被忽略。
            extended_thinking: false,
            // Ollama 原生与 ImageViewTool 均已支持 base64 图片输入(`msg["images"]`)。
            vision: true,
            // Ollama 支持 `format: "json"` 强制 JSON 输出。
            json_mode: true,
            // Ollama 接受单字符串 system prompt,无多 block 概念。
            system_blocks: false,
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        let model = if request.model.is_empty() {
            self.config
                .model
                .clone()
                .unwrap_or_else(|| DEFAULT_MODEL.to_string())
        } else {
            request.model.clone()
        };
        // provider 段配置的 temperature / max_tokens 作为默认值回填
        // (请求侧显式值优先)。
        let mut request = request;
        crate::providers::apply_request_param_defaults(
            &mut request,
            self.config.temperature,
            self.config.max_tokens,
        );
        let req = build_request(&request, &model, &self.config);

        let url = format!("{}/api/chat", self.resolved_base_url());

        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }

        // `api_key` 仅在显式配置时透传(Ollama Cloud / 反向代理);本地
        // `ollama serve` 不需要 Authorization header,留空即跳过。
        let mut request_builder = self.http.post(&url).json(&req);
        if let Some(key) = self.config.api_key.as_deref().filter(|k| !k.is_empty()) {
            request_builder = request_builder.header("Authorization", format!("Bearer {key}"));
        }

        let response = request_builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            let status_code = status.as_u16();
            let text = response.text().await.unwrap_or_default();
            return Err(classify_status(status_code, &text));
        }

        Ok(Box::pin(stream_ndjson(response, cancel)))
    }

    /// R0-1:拉取 Ollama 原生模型清单(`GET {base}/api/tags`)。
    ///
    /// Ollama 的清单只有本地已拉取的模型(`name` / `model` 字段),不带
    /// 免费标记 —— 免费判定交给规则层。
    async fn list_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Option<Vec<ModelInfo>>, LlmError> {
        let url = format!("{}/api/tags", self.resolved_base_url());

        let mut req = self.http.get(&url).header("Accept", "application/json");
        if let Some(key) = self.config.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.header("Authorization", format!("Bearer {key}"));
        }

        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }

        let response = req.send().await?;
        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let status_code = status.as_u16();
            let text = response.text().await.unwrap_or_default();
            return Err(classify_status(status_code, &text));
        }

        let body: Value = response
            .json()
            .await
            .map_err(|e| LlmError::Internal(format!("model listing parse failed: {e}")))?;
        let Some(models) = body.get("models").and_then(Value::as_array) else {
            return Ok(Some(Vec::new()));
        };
        let list = models
            .iter()
            .filter_map(|entry| {
                let id = entry
                    .get("name")
                    .or_else(|| entry.get("model"))
                    .and_then(Value::as_str)?;
                if id.is_empty() {
                    return None;
                }
                Some(ModelInfo {
                    id: id.to_string(),
                    ..Default::default()
                })
            })
            .collect();
        Ok(Some(list))
    }
}

// ── Status 分类 ─────────────────────────────────────────────────────────

fn classify_status(status: u16, body: &str) -> LlmError {
    match status {
        401 | 403 => LlmError::Auth,
        404 if body.contains("model") || body.contains("not found") => {
            // Ollama 在 model 不存在时返回 404;区别于 endpoint 404(后者也
            // 走同一分支,zhuye 把它当作 model not found 也无害)。
            LlmError::InvalidRequest {
                message: format!("model not found: {body}"),
            }
        }
        400 if body.contains("context length") || body.contains("too long") => {
            LlmError::ContextLengthExceeded { used: 0, limit: 0 }
        }
        400 => LlmError::InvalidRequest {
            message: body.to_string(),
        },
        429 => {
            // v1.12 智能切换:429 + 耗尽文案按耗尽处理 —— RateLimited 会
            // 丢掉 body,下游 classify_action 无从识别「用完了」。映射为
            // Provider{429} 交统一耗尽分类。
            if crate::billing::exhaustion::classify_exhaustion(429, body).is_some() {
                return LlmError::Provider {
                    status: 429,
                    message: body.to_string(),
                };
            }
            LlmError::RateLimited {
                retry_after_ms: 1000,
            }
        }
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

// ── NDJSON → ChatEvent ──────────────────────────────────────────────────

fn stream_ndjson(
    response: Response,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<ChatEvent, LlmError>> + Send {
    let byte_stream = response.bytes_stream();

    async_stream::stream! {
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = byte_stream;
        let mut saw_done = false;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    yield Ok(ChatEvent::Error(LlmError::Cancelled));
                    return;
                }
                next = stream.next() => {
                    let Some(item) = next else {
                        // EOF:flush 缓冲区残留字节(可能最后一行无换行符)。
                        if !buf.is_empty() {
                            if let Some(evt) = parse_line(&buf) {
                                match evt {
                                    Ok(events) => {
                                        for ev in events {
                                            if matches!(
                                                ev,
                                                ChatEvent::MessageStop
                                                    | ChatEvent::MessageStopTruncated { .. }
                                            ) {
                                                saw_done = true;
                                            }
                                            yield Ok(ev);
                                        }
                                    }
                                    Err(e) => {
                                        yield Err(e);
                                        return;
                                    }
                                }
                            }
                        }
                        // 修复原因/依据：Ollama NDJSON 流在未收到 `done: true` 结束帧前断开时，
                        // 原先静默返回会导致上层误判为正常结束；现报错 SseParse 交由重试/重连。
                        if !saw_done {
                            yield Err(LlmError::SseParse(
                                "ollama stream ended unexpectedly before done=true".into(),
                            ));
                        }
                        return;
                    };
                    match item {
                        Ok(chunk) => {
                            buf.extend_from_slice(&chunk);
                            // 按 `\n` 切分;残余部分留在 buf 等下个 chunk。
                            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                                let line: Vec<u8> = buf.drain(..=pos).collect();
                                let line = &line[..line.len() - 1]; // 去掉 `\n`
                                if line.is_empty() {
                                    continue;
                                }
                                if let Some(evt) = parse_line(line) {
                                    match evt {
                                        Ok(events) => {
                                            for ev in events {
                                                if matches!(
                                                    ev,
                                                    ChatEvent::MessageStop
                                                        | ChatEvent::MessageStopTruncated { .. }
                                                ) {
                                                    saw_done = true;
                                                }
                                                yield Ok(ev);
                                            }
                                        }
                                        Err(e) => {
                                            yield Err(e);
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            yield Err(LlmError::Http(e.to_string()));
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// 解析一行 NDJSON(已剥去末尾 `\n`),返回该行产生的所有 `ChatEvent`。
///
/// - 成功:`Some(Ok(events))` —— 调用方负责把 vec 逐条 yield 出去。
/// - 解析失败:`Some(Err(SseParse))` —— 让 caller 中断流。
/// - 空行 / 纯空白心跳:`None` —— 跳过。
fn parse_line(line: &[u8]) -> Option<Result<Vec<ChatEvent>, LlmError>> {
    if line.is_empty() || line.iter().all(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let val: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(e) => return Some(Err(LlmError::SseParse(format!("invalid NDJSON: {e}")))),
    };
    let events = parse_chunk(&val);
    if events.is_empty() {
        return None;
    }
    Some(Ok(events))
}

fn parse_chunk(v: &Value) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("");

    // 错误形态:`{"error": "..."}`(Ollama 在流中途失败时会发)。
    if let Some(err_msg) = v.get("error").and_then(|x| x.as_str()) {
        out.push(ChatEvent::Error(LlmError::Provider {
            status: 500,
            message: err_msg.to_string(),
        }));
        return out;
    }

    // 第一个有 model 字段的 chunk → MessageStart。
    if !model.is_empty() {
        out.push(ChatEvent::MessageStart {
            id: id.to_string(),
            model: model.to_string(),
        });
    }

    // `done: true` chunk 携带 usage 统计 + MessageStop。
    let done = v.get("done").and_then(|x| x.as_bool()).unwrap_or(false);
    if done {
        let input = v
            .get("prompt_eval_count")
            .and_then(|x| x.as_u64())
            .unwrap_or(0) as u32;
        let output = v.get("eval_count").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        out.push(ChatEvent::Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: 0,
            cache_write_tokens: 0,
        });
        let done_reason = v.get("done_reason").and_then(|x| x.as_str()).unwrap_or("");
        if done_reason == "length" {
            out.push(ChatEvent::MessageStopTruncated {
                stop_reason: "length".to_string(),
            });
        } else {
            out.push(ChatEvent::MessageStop);
        }
        return out;
    }

    // 非 done chunk:从 `message` 字段读 assistant delta。
    if let Some(msg) = v.get("message") {
        // 文本增量
        if let Some(content) = msg.get("content").and_then(|x| x.as_str()) {
            if !content.is_empty() {
                out.push(ChatEvent::ContentDelta(content.to_string()));
            }
        }
        // tool calls (Ollama 原生格式:`{"function": {"name": ..., "arguments": {...}}}`)
        // 修复原因/依据：同一 chunk 的 `tool_calls` 数组可返回多个并行工具调用，原先仅取 `tcs.first()`
        // 静默丢弃后续 tool calls；现逐项全部发出。
        if let Some(tcs) = msg.get("tool_calls").and_then(|x| x.as_array()) {
            for (idx, tc) in tcs.iter().enumerate() {
                let raw_id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
                let id = if raw_id.is_empty() && tcs.len() > 1 {
                    format!("ollama-tc-{idx}")
                } else {
                    raw_id.to_string()
                };
                let name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let args_val = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let args_str = serde_json::to_string(&args_val).unwrap_or_default();
                out.push(ChatEvent::ToolUseStart {
                    id,
                    name: name.to_string(),
                    input_json: args_str,
                });
            }
        }
    }

    out
}

// ── ChatRequest → OllamaRequest ─────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct OllamaRequest {
    pub model: String,
    pub messages: Vec<Value>,
    pub stream: bool,
    /// `temperature` / `top_p` 在 Ollama 是顶层字段(不是 `options.*`)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// v1.4 B1:结构化输出。`JsonObject` → `"json"`(字符串);`JsonSchema`
    /// → schema 对象(Ollama 结构化输出支持把 JSON Schema 直接作为
    /// `format` 值)。原来是 `Option<String>`,为承载 schema 对象放宽为
    /// `Option<Value>`(wire 形态不变:None 时跳过序列化)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    /// Ollama 调参(`num_ctx` / `num_gpu` 等)放在 `options` 子对象。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
}

impl From<ChatRequest> for OllamaRequest {
    /// 公开供 test/snapshot 访问;生产路径走 `OllamaClient::stream`。
    fn from(mut req: ChatRequest) -> Self {
        // 防御性折叠内联 System(主路径已在 `model_call` 折叠,幂等):
        // Ollama 原样透传 system 位置,中途出现会被严格上游拒绝。
        req.fold_system_messages();
        let mut messages = Vec::new();
        if let Some(sys) = req.system.as_single_string() {
            messages.push(serde_json::json!({"role": "system", "content": sys}));
        }
        for m in crate::request::lift_tool_images(req.messages) {
            push_message(m, &mut messages);
        }
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| match t {
                ToolSpec::Function {
                    name,
                    description,
                    parameters,
                } => serde_json::json!({
                    "type": "function",
                    "function": {"name": name, "description": description, "parameters": parameters}
                }),
            })
            .collect();
        // v1.4 B1:结构化输出 → Ollama `format` 字段。
        let format = match &req.response_format {
            Some(crate::request::ResponseFormat::JsonObject) => Some(serde_json::json!("json")),
            Some(crate::request::ResponseFormat::JsonSchema { schema, .. }) => Some(schema.clone()),
            // Text / None:纯文本,不设置 format。
            _ => None,
        };
        // review 修复:`max_tokens` 此前被静默丢弃 —— Ollama 的输出上限
        // 需要 `options.num_predict`。`build_request` 会把 config 的
        // num_ctx/num_gpu 合并进同一 options 对象。
        let options = req
            .max_tokens
            .map(|n| serde_json::json!({ "num_predict": n }));
        Self {
            model: req.model,
            messages,
            stream: true,
            temperature: req.temperature,
            top_p: req.top_p,
            format,
            options,
            keep_alive: None,
            tools,
            stop: req.stop,
        }
    }
}

/// 构造实际发送的 Ollama 请求,把 `OllamaConfig` 里的 num_ctx/num_gpu/
/// keep_alive 字段一并合并。`build_request` 与 `OllamaRequest::from`
/// 分开:前者处理"运行时拼接配置 + 解析 ChatRequest";后者只做 schema 转换。
fn build_request(req: &ChatRequest, model: &str, config: &OllamaConfig) -> OllamaRequest {
    let mut body = OllamaRequest::from(req.clone());
    body.model = model.to_string();
    if let Some(secs) = config.keep_alive_secs {
        body.keep_alive = Some(format_keep_alive(secs));
    }
    // review 修复:此前 config 的 options 会整体覆盖 `OllamaRequest::from`
    // 写入的 num_predict(来自 max_tokens);改为合并进同一对象。
    let has_config_options = config.num_ctx.is_some() || config.num_gpu.is_some();
    if has_config_options {
        let mut options = match body.options.take() {
            Some(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        if let Some(n) = config.num_ctx {
            options.insert("num_ctx".into(), Value::from(n));
        }
        if let Some(n) = config.num_gpu {
            options.insert("num_gpu".into(), Value::from(n));
        }
        body.options = Some(Value::Object(options));
    }
    body
}

/// Ollama `keep_alive` 字段接受字符串:
/// - `"5m"` / `"1h"` 等带单位格式
/// - 纯数字字符串 `"300"` 表示秒
/// - `"-1"` 表示永久
/// - `"0"` 表示立即卸载
///
/// 为简单起见,纯数字直接字符串化(负数加 `-`);用户也可以通过其它
/// 入口(直接配 config)传 `"5m"` 字面量,后续 v0.4 考虑支持字符串字段。
fn format_keep_alive(secs: i64) -> String {
    secs.to_string()
}

fn push_message(m: ChatMessage, out: &mut Vec<Value>) {
    match m {
        ChatMessage::System(s) => {
            out.push(serde_json::json!({"role": "system", "content": s}));
        }
        ChatMessage::User(u) => push_user(u, out),
        ChatMessage::Assistant(a) => {
            let mut msg = serde_json::json!({"role": "assistant"});
            if let Some(t) = a.text {
                if !t.is_empty() {
                    msg["content"] = Value::String(t);
                }
            }
            if !a.tool_calls.is_empty() {
                let tcs: Vec<Value> = a
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments,
                            }
                        })
                    })
                    .collect();
                msg["tool_calls"] = Value::Array(tcs);
            }
            out.push(msg);
        }
        ChatMessage::Tool(t) => {
            // Ollama tool 角色 messages:`{"role": "tool", "content": "..."}`。
            // Ollama 不像 OpenAI 那样要求 `tool_call_id` 字段,匹配 content 靠
            // 上一轮 assistant 的 tool_call 顺序;core 维持顺序即可。
            // Ollama tool content 只接受字符串,用 content_as_text()(Image
            // 块占位,而非字节数组文本)。
            out.push(serde_json::json!({
                "role": "tool",
                "content": t.wire_text(),
            }));
        }
    }
}

fn push_user(u: UserContent, out: &mut Vec<Value>) {
    let mut text = String::new();
    let mut images: Vec<String> = Vec::new();
    for b in u.blocks {
        match b {
            ContentBlock::Text { text: t } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&t);
            }
            ContentBlock::Image { data, mime_type } => {
                // Ollama 接受 base64 图片数据(无 data URI 前缀)。
                images.push(super::encode_base64(&data));
                let _ = mime_type; // Ollama 不需要 mime_type
            }
            ContentBlock::Audio { data, mime_type } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[audio: {mime_type}, {} bytes]", data.len()));
            }
            ContentBlock::Document {
                data,
                mime_type,
                filename,
                extracted_text,
            } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                if let Some(txt) = extracted_text.as_deref().filter(|s| !s.is_empty()) {
                    text.push_str(txt);
                } else {
                    let name = filename.as_deref().unwrap_or("document");
                    text.push_str(&format!(
                        "[document: {name} ({mime_type}), {} bytes]",
                        data.len()
                    ));
                }
            }
        }
    }
    let mut msg = serde_json::json!({"role": "user", "content": text});
    if !images.is_empty() {
        msg["images"] = Value::Array(images.into_iter().map(Value::String).collect());
    }
    out.push(msg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::SystemBlocks;

    /// 回归:空工具结果的 tool 消息 `content` 不得为空串。
    ///
    /// 修复原因/依据:与 OpenAI Chat 同源 —— 部分兼容网关拒绝空串工具
    /// 结果(400);线格式层统一归一为占位文本。
    #[test]
    fn 空工具结果输出归一为占位文本() {
        use crate::request::{ChatMessage, ChatRequest, ToolResult};
        let req = ChatRequest {
            messages: vec![ChatMessage::Tool(ToolResult {
                call_id: "c1".into(),
                content: vec![],
                is_error: false,
            })],
            ..Default::default()
        };
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        assert_eq!(wire["messages"][0]["content"], "(no output)");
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
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        let roles: Vec<_> = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
        assert_eq!(wire["messages"][3]["images"][0], "iVBORw==");
    }

    #[test]
    fn ollama_request_basic() {
        let req = ChatRequest {
            response_format: None,
            model: "llama3.2".into(),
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
        let body = OllamaRequest::from(req);
        let v: Value = serde_json::to_value(body).unwrap();
        assert_eq!(v["model"], "llama3.2");
        assert_eq!(v["stream"], true);
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hi");
    }

    #[test]
    fn ollama_request_with_tools() {
        let req = ChatRequest {
            response_format: None,
            model: "qwen2.5:7b".into(),
            messages: vec![],
            tools: vec![ToolSpec::Function {
                name: "search".into(),
                description: "web search".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            system: SystemBlocks::default(),
            temperature: None,
            max_tokens: None,
            top_p: None,
            thinking: None,
            cache_control: vec![],
            metadata: Default::default(),
            stop: vec![],
        };
        let v: Value = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        assert_eq!(v["tools"][0]["type"], "function");
        assert_eq!(v["tools"][0]["function"]["name"], "search");
        assert_eq!(v["tools"][0]["function"]["description"], "web search");
    }

    #[test]
    fn build_request_with_keep_alive_zero_and_options() {
        let req = ChatRequest {
            response_format: None,
            model: "llama3.2".into(),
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
        let cfg = OllamaConfig {
            keep_alive_secs: Some(0),
            num_ctx: Some(4096),
            num_gpu: Some(35),
            ..Default::default()
        };
        let body = build_request(&req, "llama3.2", &cfg);
        let v: Value = serde_json::to_value(body).unwrap();
        assert_eq!(v["keep_alive"], "0");
        assert_eq!(v["options"]["num_ctx"], 4096);
        assert_eq!(v["options"]["num_gpu"], 35);
    }

    #[test]
    fn build_request_with_keep_alive_negative_one() {
        let req = ChatRequest::default();
        let cfg = OllamaConfig {
            keep_alive_secs: Some(-1),
            ..Default::default()
        };
        let body = build_request(&req, "llama3.2", &cfg);
        let v: Value = serde_json::to_value(body).unwrap();
        assert_eq!(v["keep_alive"], "-1");
    }

    /// 回归:`max_tokens` 此前被静默丢弃 —— Ollama 的输出上限需要
    /// `options.num_predict`,不映射等于用户设的上限完全无效。
    #[test]
    fn max_tokens_maps_to_num_predict() {
        let req = ChatRequest {
            max_tokens: Some(1024),
            ..Default::default()
        };
        let body = OllamaRequest::from(req);
        let v: Value = serde_json::to_value(body).unwrap();
        assert_eq!(v["options"]["num_predict"], 1024);
    }

    /// 回归:config 的 num_ctx/num_gpu 与 max_tokens 推出的 num_predict
    /// 必须**合并**进同一 options 对象 —— 此前 config 分支整体覆盖了
    /// options,把 num_predict 冲掉。
    #[test]
    fn config_options_merge_with_num_predict() {
        let req = ChatRequest {
            max_tokens: Some(1024),
            ..Default::default()
        };
        let cfg = OllamaConfig {
            num_ctx: Some(4096),
            num_gpu: Some(35),
            ..Default::default()
        };
        let body = build_request(&req, "llama3.2", &cfg);
        let v: Value = serde_json::to_value(body).unwrap();
        assert_eq!(v["options"]["num_predict"], 1024);
        assert_eq!(v["options"]["num_ctx"], 4096);
        assert_eq!(v["options"]["num_gpu"], 35);
    }

    /// 回归:没有 max_tokens 时不应凭空造出 options 子对象。
    #[test]
    fn no_max_tokens_leaves_options_absent() {
        let req = ChatRequest::default();
        let body = OllamaRequest::from(req);
        let v: Value = serde_json::to_value(body).unwrap();
        assert!(v.get("options").is_none(), "options 不应出现: {v}");
    }

    #[test]
    fn parse_chunk_text_delta() {
        let chunk = serde_json::json!({
            "model": "llama3.2",
            "message": {"role": "assistant", "content": "Hello"},
            "done": false
        });
        let evs = parse_chunk(&chunk);
        assert!(
            evs.iter()
                .any(|e| matches!(e, ChatEvent::ContentDelta(s) if s == "Hello"))
        );
    }

    #[test]
    fn parse_chunk_tool_call() {
        let chunk = serde_json::json!({
            "model": "qwen2.5",
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "function": {
                        "name": "search",
                        "arguments": {"query": "rust"}
                    }
                }]
            },
            "done": false
        });
        let evs = parse_chunk(&chunk);
        let tool_start = evs.iter().find_map(|e| match e {
            ChatEvent::ToolUseStart {
                name, input_json, ..
            } => Some((name.clone(), input_json.clone())),
            _ => None,
        });
        let (name, input_json) = tool_start.expect("expected ToolUseStart");
        assert_eq!(name, "search");
        // arguments 是 JSON object,序列化后是 object 字符串。
        let parsed: Value = serde_json::from_str(&input_json).unwrap();
        assert_eq!(parsed["query"], "rust");
    }

    #[test]
    fn parse_chunk_done_with_usage() {
        let chunk = serde_json::json!({
            "model": "llama3.2",
            "message": {"role": "assistant", "content": ""},
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 42,
            "eval_count": 17,
            "total_duration": 1234567890u64
        });
        let evs = parse_chunk(&chunk);
        let usage = evs.iter().find_map(|e| match e {
            ChatEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
            } => Some((
                *input_tokens,
                *output_tokens,
                *cached_tokens,
                *cache_write_tokens,
            )),
            _ => None,
        });
        let (input, output, cached, write) = usage.expect("expected Usage event");
        assert_eq!(input, 42);
        assert_eq!(output, 17);
        assert_eq!(cached, 0);
        assert_eq!(write, 0);
        assert!(evs.iter().any(|e| matches!(e, ChatEvent::MessageStop)));
    }

    #[test]
    fn parse_chunk_error_message() {
        let chunk = serde_json::json!({
            "error": "model 'foo' not found"
        });
        let evs = parse_chunk(&chunk);
        let err = evs.iter().find_map(|e| match e {
            ChatEvent::Error(LlmError::Provider { status, message }) => {
                Some((*status, message.clone()))
            }
            _ => None,
        });
        let (status, message) = err.expect("expected Error(Provider)");
        assert_eq!(status, 500);
        assert!(message.contains("not found"));
    }

    #[test]
    fn classify_status_401() {
        let e = classify_status(401, "unauthorized");
        assert!(matches!(e, LlmError::Auth));
    }

    #[test]
    fn classify_status_404_model_not_found() {
        let e = classify_status(404, r#"{"error":"model \"foo\" not found"}"#);
        match e {
            LlmError::InvalidRequest { message } => {
                assert!(message.contains("model not found"));
            }
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn classify_status_500_internal() {
        let e = classify_status(500, "ollama internal");
        match e {
            LlmError::Provider { status, message } => {
                assert_eq!(status, 500);
                assert!(message.contains("ollama"));
            }
            other => panic!("expected Provider, got {other:?}"),
        }
    }

    #[test]
    fn classify_status_context_length() {
        let e = classify_status(400, "context length exceeded");
        assert!(matches!(e, LlmError::ContextLengthExceeded { .. }));
    }

    #[test]
    fn capabilities_flags() {
        let client = OllamaClient::new(OllamaConfig::default()).unwrap();
        let c = client.capabilities();
        assert!(c.tool_use);
        assert!(c.json_mode);
        assert!(!c.prompt_caching);
        assert!(!c.extended_thinking);
        assert!(c.vision);
        assert!(!c.system_blocks);
    }

    #[test]
    fn parse_chunk_emits_multiple_tool_calls_and_length_truncation() {
        let multi = serde_json::json!({
            "model": "qwen2.5",
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"function": {"name": "read", "arguments": {"path": "a.rs"}}},
                    {"function": {"name": "read", "arguments": {"path": "b.rs"}}}
                ]
            },
            "done": false
        });
        let evs = parse_chunk(&multi);
        let tools: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ToolUseStart { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2);
        assert_ne!(tools[0].0, tools[1].0);

        let trunc = serde_json::json!({
            "model": "qwen2.5",
            "message": {"role": "assistant", "content": ""},
            "done": true,
            "done_reason": "length",
            "prompt_eval_count": 10,
            "eval_count": 20
        });
        let done_evs = parse_chunk(&trunc);
        assert!(done_evs.iter().any(|e| matches!(
            e,
            ChatEvent::MessageStopTruncated { stop_reason } if stop_reason == "length"
        )));
    }

    #[test]
    fn base64_roundtrip_known_values() {
        assert_eq!(super::super::encode_base64(b""), "");
        assert_eq!(super::super::encode_base64(b"f"), "Zg==");
        assert_eq!(super::super::encode_base64(b"fo"), "Zm8=");
        assert_eq!(super::super::encode_base64(b"foo"), "Zm9v");
    }

    #[test]
    fn parse_line_empty_returns_none() {
        assert!(parse_line(b"").is_none());
        assert!(parse_line(b"\n").is_none());
        assert!(parse_line(b"   ").is_none());
    }

    #[test]
    fn parse_line_invalid_json_returns_sse_parse_error() {
        let result = parse_line(b"not json at all");
        match result {
            Some(Err(LlmError::SseParse(_))) => {}
            other => panic!("expected SseParse error, got {other:?}"),
        }
    }

    #[test]
    fn resolved_base_url_trims_trailing_slash() {
        let cfg = OllamaConfig {
            base_url: Some("http://example.test:11434/".into()),
            ..Default::default()
        };
        let client = OllamaClient::new(cfg).unwrap();
        assert_eq!(client.resolved_base_url(), "http://example.test:11434");
    }

    #[test]
    fn resolved_base_url_default_when_none() {
        let client = OllamaClient::new(OllamaConfig::default()).unwrap();
        assert_eq!(client.resolved_base_url(), "http://127.0.0.1:11434");
    }

    /// v1.0.0-rc2：`OllamaClient` 重写 `provider_kind() = Ollama`。
    #[test]
    fn provider_kind_reports_ollama() {
        let client = OllamaClient::new(OllamaConfig::default()).unwrap();
        assert_eq!(client.provider_kind(), crate::ProviderKind::Ollama);
        assert_eq!(client.name(), "ollama");
    }
    // ── v1.4 B1:format 映射 ─────────────────────────────────────

    #[test]
    fn ollama_json_object_sets_format_json() {
        let req = ChatRequest {
            model: "llama3".into(),
            response_format: Some(crate::ResponseFormat::JsonObject),
            ..Default::default()
        };
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        assert_eq!(wire["format"], "json");
    }

    #[test]
    fn ollama_json_schema_sets_format_object() {
        let schema = serde_json::json!({"type": "object", "properties": {}});
        let req = ChatRequest {
            model: "llama3".into(),
            response_format: Some(crate::ResponseFormat::JsonSchema {
                name: "a".into(),
                schema: schema.clone(),
                strict: true,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        assert_eq!(wire["format"], schema, "schema 对象应原样作为 format");
    }

    #[test]
    fn ollama_no_response_format_no_format() {
        let req = ChatRequest {
            model: "llama3".into(),
            ..Default::default()
        };
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        assert!(wire.get("format").is_none());
    }
}

#[cfg(test)]
mod system_fold_tests {
    use super::*;
    use crate::request::{ChatMessage, ContentBlock, SystemBlock, SystemBlocks, UserContent};

    /// 内联 System 折叠后,Ollama 线上消息只有一条首位 system。
    #[test]
    fn 内联system折叠为单条首位system消息() {
        let req = ChatRequest {
            model: "qwen2.5:7b".into(),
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
        let wire = serde_json::to_value(OllamaRequest::from(req)).unwrap();
        let msgs = wire["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user"]);
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(
            sys.contains("核心 prompt") && sys.contains("压缩摘要"),
            "{sys}"
        );
    }
}
