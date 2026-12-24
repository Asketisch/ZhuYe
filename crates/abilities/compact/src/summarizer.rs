//! LLM 驱动的对话摘要。
//!
//! 对应 zhuye `summarizer.py` 的移植版。生成包含 9 个章节的中文摘要,
//! 用 `<summary>...</summary>` 标签包裹。在
//! [`crate::strategy::Compactor`] 中作为兜底策略:当 microcompact +
//! smart_prune 仍使对话超出预算时调用。
//!
//! 循环依赖规避:`Summarizer` trait 是 `Compactor` 依赖的抽象类型;
//! 具体实现 `LlmSummarizer` 虽位于本 crate,但只接收由调用方注入的
//! `Arc<dyn ModelClient>`。这意味着 `compact` 仅依赖
//! `llm` 的类型,而不依赖任何 provider 实现。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use thiserror::Error;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use zhuye_llm::{
    ChatEvent, ChatMessage, ChatRequest, ContentBlock, ModelClient, Role, RoutingPolicy,
    SharedModelRegistry, SystemBlocks, ToolSpec, UserContent,
};
use zhuye_telemetry::{ModelRef, SpanStatus, TelemetrySink, UsageSnapshot};

/// 单次摘要调用的默认超时,与 zhuye 保持一致。
pub const SUMMARIZE_TIMEOUT: Duration = Duration::from_secs(90);

/// 9 段式中文 prompt。镜像 Zhuye `summarizer.py` 的 SUMMARIZE_PROMPT。
pub const SUMMARIZE_PROMPT_FULL: &str = r#"你是一个专业的对话摘要助手。请分析以下对话历史,并按照以下9个部分生成结构化摘要。

## 输出格式
请用中文输出,使用以下9个章节(标题保持中文):

# 1. 主要请求和意图
# 2. 关键技术概念
# 3. 文件和代码部分
# 4. 错误和修复
# 5. 问题解决
# 6. 所有用户消息
# 7. 待处理任务
# 8. 当前工作
# 9. 可选的下一步

请将完整的摘要包裹在 <summary>...</summary> 标签中,例如:
<summary>
# 1. 主要请求和意图
...
</summary>

## 对话历史
{{ conversation }}
"#;

/// 增量摘要的 prompt(已存在历史摘要时使用)。
pub const SUMMARIZE_PROMPT_RECENT: &str = r#"你是一个专业的对话摘要助手。请基于之前的摘要和最近的新对话,生成更新后的摘要。

## 之前的摘要
<previous-summary>
{{ previous_summary }}
</previous-summary>

## 最近的对话
{{ recent_conversation }}

## 输出格式
请用中文输出9个章节(同之前格式),包裹在 <summary>...</summary> 标签中。
"#;

/// 摘要过程可能产生的错误。
#[derive(Debug, Error)]
pub enum SummarizerError {
    /// LLM 调用失败。
    #[error("summarizer llm error: {0}")]
    Llm(String),
    /// 流结束但未包含 `<summary>` 标签。
    #[error("summarizer output missing <summary> tag")]
    NoSummaryTag,
    /// 已被取消。
    #[error("summarizer cancelled")]
    Cancelled,
}

/// 摘要器抽象 trait。实现可使用任意后端(LLM、mock、固件文件等)。
#[async_trait]
pub trait Summarizer: Send + Sync {
    /// 摘要完整对话。
    async fn summarize_full(&self, msgs: &[ChatMessage]) -> Result<String, SummarizerError>;

    /// 在已有旧摘要的前提下,摘要最近的对话切片。若实现不支持
    /// 增量模式,可回退到 `summarize_full`。
    async fn summarize_recent(
        &self,
        msgs: &[ChatMessage],
        previous_summary: Option<&str>,
    ) -> Result<String, SummarizerError>;

    /// v1.4 D2:记忆固化 —— 从对话切片提取「值得跨会话长期记住」的
    /// 事实条目(每条一句)。默认不支持(Noop / 测试 stub 免实现)。
    async fn extract_memories(
        &self,
        _msgs: &[ChatMessage],
    ) -> Result<Vec<String>, SummarizerError> {
        Err(SummarizerError::Cancelled)
    }

    /// v1.x:`/compact <指示>` 的附加指示注入版全量摘要。默认忽略 focus
    /// 直接回落 [`Self::summarize_full`](测试 stub / 旧实现零适配);
    /// `LlmSummarizer` 覆盖以把「## 用户附加指示」段拼进 prompt。
    async fn summarize_full_with_focus(
        &self,
        msgs: &[ChatMessage],
        focus: Option<&str>,
    ) -> Result<String, SummarizerError> {
        let _ = focus;
        self.summarize_full(msgs).await
    }

    /// v1.x:附加指示注入版增量摘要(默认回落,同上)。
    async fn summarize_recent_with_focus(
        &self,
        msgs: &[ChatMessage],
        previous_summary: Option<&str>,
        focus: Option<&str>,
    ) -> Result<String, SummarizerError> {
        let _ = focus;
        self.summarize_recent(msgs, previous_summary).await
    }
}

/// v1.x:`/compact <指示>` 附加指示 → prompt 段(空指示返回空串)。
pub fn compact_focus_block(focus: Option<&str>) -> String {
    match focus.map(str::trim) {
        Some(f) if !f.is_empty() => {
            format!("\n\n## 用户附加指示\n本次压缩摘要请特别关注以下用户指示:\n\n{f}\n")
        }
        _ => String::new(),
    }
}

/// 由 LLM 驱动的 summarizer。流式读取模型响应,拼接
/// `ContentDelta` 事件,并解析出 `<summary>...</summary>`。
///
/// 持 `SharedModelRegistry` + `Arc<RoutingPolicy>`。选模型时:
/// `Role::Compact` 的 primary 非空就用它,否则用构造时传入的 `model_name`。
/// 失败只在这一个 spec 的凭据池里 `next_for`,不读 compact 槽的 `fallbacks`。
pub struct LlmSummarizer {
    registry: SharedModelRegistry,
    policy: Arc<RoutingPolicy>,
    /// 构造时写入的 spec。`Compact` primary 为空时,调用用这个值。
    model_name: String,
    timeout: Duration,
    /// v1.2 P1:可选 telemetry sink,注入后每次摘要调用落 model-io 记录
    /// (query_source = "compact")。`None`(默认)= 不落库,向后兼容。
    telemetry: Option<Arc<TelemetrySink>>,
    /// v1.x:主循环前缀提供器(借鉴同类 agent:compact 摘要请求复用主循环
    /// 的 system + 工具目录,使摘要请求命中主前缀缓存)。`None`(默认)
    /// = 历史行为(空 system + noop 工具,整段请求不命中任何缓存)。
    /// 返回 `(system, tools)`;闭包由 exec bootstrap 注入,读取
    /// `AgentConfig` 的最近成功请求前缀槽。
    main_prefix_provider: Option<MainPrefixProvider>,
}

impl std::fmt::Debug for LlmSummarizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmSummarizer")
            .field("model_name", &self.model_name)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// 主循环前缀提供器类型(摘要请求命中主前缀缓存;见字段文档)。
pub type MainPrefixProvider =
    Arc<dyn Fn() -> Option<(zhuye_llm::SystemBlocks, Vec<zhuye_llm::ToolSpec>)> + Send + Sync>;

impl LlmSummarizer {
    /// `policy.compact.primary` 非空时,调用用它;否则用 `model_name`。
    /// 失败只在该 spec 的凭据池里切换,不走 `fallbacks`。
    pub fn new(
        registry: SharedModelRegistry,
        policy: Arc<RoutingPolicy>,
        model_name: impl Into<String>,
    ) -> Self {
        Self {
            registry,
            policy,
            model_name: model_name.into(),
            timeout: SUMMARIZE_TIMEOUT,
            telemetry: None,
            main_prefix_provider: None,
        }
    }

    /// v1.x:注入主循环前缀提供器(compact 摘要请求命中主前缀缓存)。
    /// 返回 `Self` 供链式调用。
    pub fn with_main_prefix_provider(mut self, provider: MainPrefixProvider) -> Self {
        self.main_prefix_provider = Some(provider);
        self
    }

    /// v1.2 P1:注入 telemetry sink。返回 `Self` 供链式调用,不破坏 `new()`
    /// 既有签名。`exec::bootstrap` 构造 summarizer 后链式调用。
    pub fn with_telemetry(mut self, sink: Option<Arc<TelemetrySink>>) -> Self {
        self.telemetry = sink;
        self
    }
}

/// v1.6:按库解析单条摘要 prompt section(`compact.full` /
/// `compact.recent` / `compact.memory-extract`),缺失时回落编译期
/// 常量。空 spec → default 层;若需按 compact 子代理的模型覆盖,
/// 由库的用户层文件即可(子代理继承会话模型)。
fn resolve_prompt_section(key: &str, fallback: &str) -> String {
    zhuye_prompt::library()
        .resolve("")
        .get_or(key, fallback)
        .to_string()
}

#[async_trait]
impl Summarizer for LlmSummarizer {
    async fn summarize_full(&self, msgs: &[ChatMessage]) -> Result<String, SummarizerError> {
        self.summarize_full_with_focus(msgs, None).await
    }

    async fn summarize_recent(
        &self,
        msgs: &[ChatMessage],
        previous_summary: Option<&str>,
    ) -> Result<String, SummarizerError> {
        self.summarize_recent_with_focus(msgs, previous_summary, None)
            .await
    }

    async fn summarize_full_with_focus(
        &self,
        msgs: &[ChatMessage],
        focus: Option<&str>,
    ) -> Result<String, SummarizerError> {
        let conversation = serialize_messages(msgs);
        // v1.6:prompt 从提示词库解析(`compact.full`),`{{ conversation }}`
        // 占位符语义不变(库文件与常量同源)。
        let template = resolve_prompt_section("compact.full", SUMMARIZE_PROMPT_FULL);
        let mut prompt = template.replace("{{ conversation }}", &conversation);
        prompt.push_str(&compact_focus_block(focus));
        call_summarizer(self, &prompt, None).await
    }

    async fn summarize_recent_with_focus(
        &self,
        msgs: &[ChatMessage],
        previous_summary: Option<&str>,
        focus: Option<&str>,
    ) -> Result<String, SummarizerError> {
        let recent = serialize_messages(msgs);
        let recent_template = resolve_prompt_section("compact.recent", SUMMARIZE_PROMPT_RECENT);
        let full_template = resolve_prompt_section("compact.full", SUMMARIZE_PROMPT_FULL);
        let mut prompt = match previous_summary {
            Some(prev) if !prev.is_empty() => {
                // 修复原因/依据：链式 replace 会把 prev 中恰巧出现的 `{{ recent_conversation }}` 二次替换展开。
                let mut out =
                    String::with_capacity(recent_template.len() + prev.len() + recent.len());
                let mut rest = recent_template.as_str();
                while let Some(pos) = rest.find("{{ ") {
                    out.push_str(&rest[..pos]);
                    let after = &rest[pos..];
                    if let Some(tail) = after.strip_prefix("{{ previous_summary }}") {
                        out.push_str(prev);
                        rest = tail;
                    } else if let Some(tail) = after.strip_prefix("{{ recent_conversation }}") {
                        out.push_str(&recent);
                        rest = tail;
                    } else {
                        out.push_str("{{ ");
                        rest = &after[3..];
                    }
                }
                out.push_str(rest);
                out
            }
            _ => {
                // 无先前摘要 → 行为等同 full。
                full_template.replace("{{ conversation }}", &recent)
            }
        };
        prompt.push_str(&compact_focus_block(focus));
        call_summarizer(self, &prompt, Some(previous_summary.unwrap_or(""))).await
    }

    async fn extract_memories(&self, msgs: &[ChatMessage]) -> Result<Vec<String>, SummarizerError> {
        let conversation = serialize_messages(msgs);
        let template = resolve_prompt_section("compact.memory-extract", MEMORY_EXTRACT_PROMPT);
        let prompt = template.replace("{{ conversation }}", &conversation);
        // 修复原因/依据:`MEMORY_EXTRACT_PROMPT` 要求输出纯 `- fact` 列表而不含
        // `<summary>` 标签;此前走 `call_summarizer` 被强制要求 `<summary>` 必然报
        // `NoSummaryTag` 失败,改走原始响应辅助函数。
        let text = call_summarizer_raw(self, &prompt, None).await?;
        Ok(text
            .lines()
            .map(|l| l.trim())
            .filter_map(|l| l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")))
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && l.len() <= 500)
            .take(10)
            .collect())
    }
}

/// v1.4 D2:记忆固化 prompt —— 只提取稳定的、值得跨会话记住的事实
/// (决策 / 偏好 / 约束),拒绝过程性内容;上限 10 条,每条一句。
pub const MEMORY_EXTRACT_PROMPT: &str = r#"You are a memory curator. From the conversation below, extract durable facts worth remembering across sessions: decisions made, user preferences, project constraints, key domain knowledge.

Rules:
- Only stable, reusable facts. NEVER include transient task state, in-progress work, or file lists.
- At most 10 items; skip if nothing qualifies.
- One sentence per item, self-contained (no pronouns referring to the conversation).

Output format: a plain markdown bullet list, one item per line (`- fact`). Output NOTHING else.

<conversation>
{{ conversation }}
</conversation>"#;

async fn call_summarizer(
    s: &LlmSummarizer,
    prompt: &str,
    previous: Option<&str>,
) -> Result<String, SummarizerError> {
    let raw = call_summarizer_raw(s, prompt, previous).await?;
    parse_summary(&raw).ok_or(SummarizerError::NoSummaryTag)
}

async fn call_summarizer_raw(
    s: &LlmSummarizer,
    prompt: &str,
    _previous: Option<&str>,
) -> Result<String, SummarizerError> {
    // v1.x:优先复用主循环前缀(system + 工具目录与主请求一致 → 摘要
    // 请求命中主前缀缓存);带 cache_skip_write 标记(provider 不在
    // compact prompt 上落写锚点,等效锚点前移)。无提供器 → 历史形态。
    let fallback = || {
        (
            SystemBlocks::default(),
            vec![ToolSpec::Function {
                name: "noop".into(),
                description: "no-op tool to satisfy tool-use-only providers".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }],
        )
    };
    let (system, tools) = s
        .main_prefix_provider
        .as_ref()
        .and_then(|p| p())
        .unwrap_or_else(fallback);
    let mut request = ChatRequest {
        model: s.model_name.clone(),
        system,
        messages: vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text(prompt)],
        })],
        tools,
        ..Default::default()
    };
    if s.main_prefix_provider.is_some() {
        request
            .metadata
            .insert("cache_skip_write".to_string(), "true".to_string());
    }
    let cancel = CancellationToken::new();

    // primary 非空用 Compact 槽,否则用构造时的 model_name。
    // 下面的循环只对这一个 spec 做 next_for,不读 slot.fallbacks。
    // 速率限制 / Auth / 5xx 会 mark_cooldown 再换池内下一条凭据。
    let initial_spec = s.policy.resolve(Role::Compact).primary.clone();
    let spec = if initial_spec.is_empty() {
        s.model_name.clone()
    } else {
        initial_spec
    };
    let mut exclude: Vec<Arc<dyn ModelClient>> = Vec::new();
    let max_attempts = s.policy.max_attempts;
    let mut attempt: u32 = 0;
    // v1.2 P1:整体调用计时(从首次尝试到流消费完成)。
    let call_started = std::time::Instant::now();
    // 记录成功 break 出来的凭证信息(供落库 query_source/metadata)。
    let (stream, succ_provider, succ_label, succ_model): (_, String, String, String) = loop {
        attempt += 1;
        if attempt > max_attempts {
            return Err(SummarizerError::Llm("all credentials exhausted".into()));
        }
        let nc = match s.registry.next_for(&spec, &exclude) {
            Some(nc) => nc,
            None => return Err(SummarizerError::Llm("no credential available".into())),
        };
        let client = nc.client.clone();
        let label = nc.label.clone();
        let provider = client.name().to_string();
        let model_name = spec
            .split_once('/')
            .map_or(spec.as_str(), |(_, m)| m)
            .to_string();
        let req = ChatRequest {
            // 剥掉 "provider/" 前缀，符合 `ChatRequest.model` 纯模型名契约，
            // 避免前缀泄漏到上游 API 请求体（与 core model_call 一致）。
            model: model_name.clone(),
            ..request.clone()
        };
        let budget = zhuye_llm::task_budget::current_task_budget();
        let stream_fut = async {
            if let Some(budget) = budget.as_ref() {
                zhuye_llm::task_budget::stream_with_task_budget(
                    client.as_ref(),
                    req,
                    cancel.clone(),
                    budget,
                    4096,
                    false,
                )
                .await
                .map_err(|error| match error {
                    zhuye_llm::task_budget::BudgetedCallError::Model(error) => error,
                    zhuye_llm::task_budget::BudgetedCallError::Budget(error) => {
                        zhuye_llm::LlmError::InvalidRequest {
                            message: error.to_string(),
                        }
                    }
                })
            } else {
                client.stream(req, cancel.clone()).await
            }
        };
        match timeout(s.timeout, stream_fut).await {
            Ok(Ok(stream)) => {
                s.registry.clear_cooldown(&provider, &label);
                break (stream, provider, label, model_name);
            }
            Ok(Err(e)) => {
                use zhuye_llm::{CooldownReason, LlmError};
                let cooldown = match &e {
                    LlmError::Auth => Duration::from_secs(3600),
                    LlmError::RateLimited { retry_after_ms } => {
                        Duration::from_millis(*retry_after_ms)
                            .max(s.policy.default_cooldown_rate_limited)
                    }
                    LlmError::Overloaded { retry_after_ms } => {
                        Duration::from_millis(*retry_after_ms)
                    }
                    LlmError::Provider { status, .. } if *status >= 500 => Duration::from_secs(60),
                    LlmError::ContextLengthExceeded { .. } | LlmError::InvalidRequest { .. } => {
                        // 客户端错误,不重试
                        return Err(SummarizerError::Llm(e.to_string()));
                    }
                    _ => Duration::from_secs(0), // 瞬时网络/解析错误,试下一个
                };
                if !cooldown.is_zero() {
                    let reason = match &e {
                        LlmError::Auth => CooldownReason::Auth,
                        LlmError::RateLimited { retry_after_ms } => CooldownReason::RateLimited {
                            retry_after_ms: *retry_after_ms,
                        },
                        LlmError::Overloaded { .. } => CooldownReason::Overloaded,
                        LlmError::Provider { status, .. } => {
                            CooldownReason::Provider5xx { status: *status }
                        }
                        _ => CooldownReason::Auth,
                    };
                    s.registry
                        .mark_cooldown(&provider, &label, cooldown, reason);
                }
                exclude.push(client);
            }
            Err(_) => {
                // 单次 timeout → 切下一个 credential,不 mark_cooldown
                // (timeout 不代表 credential 不可用,可能只是网络抖动)。
                exclude.push(client);
            }
        }
    };
    let mut s_pin = std::pin::pin!(stream);
    let stream_deadline = tokio::time::Instant::now() + s.timeout;
    let mut buf = String::new();
    let mut cancelled = false;
    let mut stopped = false;
    // v1.2 P1:累积 token usage(此前 `_ => {}` 把 Usage 事件丢了)。
    let mut usage_input: u64 = 0;
    let mut usage_output: u64 = 0;
    let mut usage_cached: u64 = 0;
    let mut usage_cache_write: u64 = 0;
    loop {
        // 有些提供方在停止帧之后发送用量。停止后只做有界排空,
        // 避免少计摘要用量,同时防止连接未关闭时长期等待。
        let next = if stopped {
            tokio::time::timeout(Duration::from_secs(1), s_pin.next())
                .await
                .ok()
                .flatten()
        } else {
            // 修复原因/依据：建流超时仅覆盖握手阶段，若流式响应中途挂死会永久阻塞；补齐整体 deadline。
            match tokio::time::timeout_at(stream_deadline, s_pin.next()).await {
                Ok(ev) => ev,
                Err(_) => return Err(SummarizerError::Llm("summarizer stream timed out".into())),
            }
        };
        let evt = match next {
            Some(Ok(e)) => e,
            Some(Err(e)) => {
                if cancelled {
                    return Err(SummarizerError::Cancelled);
                }
                return Err(SummarizerError::Llm(e.to_string()));
            }
            None => break,
        };
        if cancel.is_cancelled() {
            cancelled = true;
            continue;
        }
        match evt {
            ChatEvent::ContentDelta(d) if !stopped => buf.push_str(&d),
            ChatEvent::AgentMessage { text } if !stopped => buf.push_str(&text),
            // 修复原因/依据：推理过程（ThinkingDelta）并非最终摘要正文，混入会导致 `<summary>` 提取错误或污染记忆。
            ChatEvent::MessageStop | ChatEvent::MessageStopTruncated { .. } => stopped = true,
            ChatEvent::Error(e) => return Err(SummarizerError::Llm(e.to_string())),
            ChatEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
            } => {
                usage_input = input_tokens as u64;
                usage_output = output_tokens as u64;
                usage_cached = cached_tokens as u64;
                usage_cache_write = cache_write_tokens as u64;
            }
            _ => {}
        }
    }
    if cancelled {
        return Err(SummarizerError::Cancelled);
    }
    // v1.2 P1:落库本次摘要调用(若有 sink)。完整 prompt 已序列化进 request,
    // 响应是 summary 全文(buf)。cost 由 pricing 表估算。
    if let Some(sink) = s.telemetry.as_ref()
        && sink.enabled()
    {
        let cost_usd = zhuye_llm::price(
            &succ_model,
            &zhuye_protocol::TokenUsage {
                input_tokens: usage_input as u32,
                output_tokens: usage_output as u32,
                cached_tokens: usage_cached as u32,
                cache_write_tokens: usage_cache_write as u32,
                total_tokens: (usage_input + usage_output) as u32,
            },
        );
        let model_ref = ModelRef {
            model_id: succ_model.clone(),
            provider_id: Some(succ_provider.clone()),
            role: Some("compact".into()),
            source: Some("compact".into()),
        };
        let req_record = serde_json::json!({
            "model": spec,
            "attempt": attempt,
            "provider": succ_provider,
            "credential_label": succ_label,
            "messages": serde_json::to_value(&request.messages).unwrap_or(serde_json::Value::Null),
            "system": serde_json::to_value(&request.system).unwrap_or(serde_json::Value::Null),
        });
        let resp_record = serde_json::json!({
            "finish_reason": "stop",
            "text": buf,
        });
        sink.record_model_call(
            None,
            None,
            model_ref,
            req_record,
            resp_record,
            UsageSnapshot {
                input_tokens: usage_input,
                output_tokens: usage_output,
                cached_tokens: usage_cached,
                cache_write_tokens: usage_cache_write,
                total_tokens: usage_input + usage_output,
                cost_usd,
            },
            call_started.elapsed().as_millis() as u64,
            attempt,
            SpanStatus::Completed,
            "compact",
        );
    }
    Ok(buf)
}

/// 把消息序列化为 LLM 可读的纯文本 transcript。
/// 上限约 200k 字符,防病态输入。
pub fn serialize_messages(messages: &[ChatMessage]) -> String {
    let mut out = String::new();
    let mut total = 0usize;
    for m in messages {
        let s = match m {
            ChatMessage::System(s) => format!("[System]\n{s}\n"),
            ChatMessage::User(u) => {
                let mut s = String::from("[User]\n");
                for b in &u.blocks {
                    match b {
                        ContentBlock::Text { text } => s.push_str(text),
                        ContentBlock::Image { .. } => s.push_str("[image]"),
                        ContentBlock::Audio { mime_type, .. } => {
                            s.push_str(&format!("[audio:{mime_type}]"));
                        }
                        ContentBlock::Document {
                            filename,
                            mime_type,
                            extracted_text,
                            ..
                        } => {
                            if let Some(txt) = extracted_text {
                                s.push_str(txt);
                            } else {
                                s.push_str(&format!(
                                    "[document:{}:{mime_type}]",
                                    filename.as_deref().unwrap_or("unnamed")
                                ));
                            }
                        }
                    }
                }
                s.push('\n');
                s
            }
            ChatMessage::Assistant(a) => {
                let mut s = String::from("[Assistant]\n");
                if let Some(text) = &a.text {
                    s.push_str(text);
                }
                if !a.tool_calls.is_empty() {
                    s.push_str(&format!(
                        "\n[Tools: {}]\n",
                        a.tool_calls
                            .iter()
                            .map(|t| t.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                s.push('\n');
                s
            }
            ChatMessage::Tool(t) => format!("[Tool({})]\n{}\n", t.call_id, t.content_as_text()),
        };
        if total + s.len() > 200_000 {
            out.push_str("...[truncated for length]...");
            break;
        }
        out.push_str(&s);
        out.push_str("\n---\n");
        total += s.len();
    }
    out
}

/// 从 LLM 原始输出中提取 `<summary>...</summary>` 内容。
/// 无该标签时返回 `None`。
pub fn parse_summary(raw: &str) -> Option<String> {
    let start = raw.find("<summary>")?;
    let after = start + "<summary>".len();
    let end = raw[after..].find("</summary>")?;
    Some(raw[after..after + end].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::AssistantContent;

    #[tokio::test]
    async fn 摘要调用共享当前任务预算并在不足时拒绝请求() {
        use zhuye_llm::task_budget::{TaskBudget, TaskBudgetLimits, scope_task_budget};
        use zhuye_llm::{CredentialPool, MockClient, MockReply, ModelRegistry, PoolEntry};

        let client = Arc::new(MockClient::with_script(vec![MockReply::Text {
            text: "<summary>已总结</summary>".into(),
        }]));
        let registry = Arc::new(ModelRegistry::new());
        registry.register_pool(
            "mock",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: client.clone(),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let summarizer =
            LlmSummarizer::new(registry, Arc::new(RoutingPolicy::default()), "mock/model");
        let small = TaskBudget::new(TaskBudgetLimits {
            total_tokens: Some(1),
            ..Default::default()
        });
        assert!(
            scope_task_budget(small, summarizer.summarize_full(&[]))
                .await
                .is_err()
        );
        assert!(client.recorded_requests().is_empty());

        let budget = TaskBudget::new(TaskBudgetLimits {
            total_tokens: Some(10000),
            ..Default::default()
        });
        assert_eq!(
            scope_task_budget(budget.clone(), summarizer.summarize_full(&[]))
                .await
                .unwrap(),
            "已总结"
        );
        assert_eq!(budget.snapshot().actual_tokens, 4);
        assert_eq!(budget.snapshot().settled_calls, 1);
        assert_eq!(budget.snapshot().reserved_tokens, 0);
    }

    #[test]
    fn parse_summary_extracts_content() {
        let raw = "<analysis>blah</analysis><summary>hello world</summary>extra";
        assert_eq!(parse_summary(raw).as_deref(), Some("hello world"));
    }

    #[test]
    fn parse_summary_trims_whitespace() {
        let raw = "<summary>\n  hello\n  world  \n</summary>";
        assert_eq!(parse_summary(raw).as_deref(), Some("hello\n  world"));
    }

    #[test]
    fn parse_summary_returns_none_when_no_tag() {
        assert!(parse_summary("no tags here").is_none());
    }

    #[test]
    fn parse_summary_returns_none_when_unclosed() {
        assert!(parse_summary("<summary>unfinished").is_none());
    }

    #[test]
    fn compact_focus_block_empty_when_none_or_blank() {
        assert_eq!(compact_focus_block(None), "");
        assert_eq!(compact_focus_block(Some("   ")), "");
    }

    #[test]
    fn compact_focus_block_carries_instruction() {
        let block = compact_focus_block(Some("聚焦数据库改动"));
        assert!(block.contains("## 用户附加指示"));
        assert!(block.contains("聚焦数据库改动"));
    }

    #[test]
    fn serialize_messages_includes_all_roles() {
        let msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hi")],
            }),
            ChatMessage::Assistant(AssistantContent {
                text: Some("hello".into()),
                tool_calls: vec![],
                thinking: None,
                ..Default::default()
            }),
            ChatMessage::Tool(zhuye_llm::ToolResult {
                call_id: "c1".into(),
                content: vec![zhuye_llm::ContentBlock::text("ok")],
                is_error: false,
            }),
        ];
        let s = serialize_messages(&msgs);
        assert!(s.contains("[System]"));
        assert!(s.contains("[User]"));
        assert!(s.contains("[Assistant]"));
        assert!(s.contains("[Tool(c1)]"));
    }

    #[test]
    fn serialize_messages_truncates_at_200k() {
        let huge = "x".repeat(300_000);
        let msgs = vec![ChatMessage::System(huge)];
        let s = serialize_messages(&msgs);
        assert!(s.contains("[truncated for length]"));
        assert!(s.len() < 210_000);
    }

    #[tokio::test]
    async fn extract_memories_parses_plain_bullets_without_summary_tag() {
        use zhuye_llm::{CredentialPool, MockClient, MockReply, ModelRegistry, PoolEntry};

        let client = Arc::new(MockClient::with_script(vec![MockReply::Text {
            text: "- 使用 SQLite 持久化记忆\n* 默认关闭缓存保温\n".into(),
        }]));
        let registry = Arc::new(ModelRegistry::new());
        registry.register_pool(
            "mock",
            CredentialPool {
                entries: vec![PoolEntry {
                    client,
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let summarizer =
            LlmSummarizer::new(registry, Arc::new(RoutingPolicy::default()), "mock/model");
        let memories = summarizer.extract_memories(&[]).await.unwrap();
        assert_eq!(
            memories,
            vec![
                "使用 SQLite 持久化记忆".to_string(),
                "默认关闭缓存保温".to_string()
            ]
        );
    }

    #[test]
    fn summarize_prompts_have_placeholders() {
        assert!(SUMMARIZE_PROMPT_FULL.contains("{{ conversation }}"));
        assert!(SUMMARIZE_PROMPT_RECENT.contains("{{ previous_summary }}"));
        assert!(SUMMARIZE_PROMPT_RECENT.contains("{{ recent_conversation }}"));
    }
}
