//! 流式消费循环 — tokio::select! 主循环消费 ChatEvent 流。
//!
//! - `process_stream_events` — 从 `&mut dyn Stream` 消费事件
//! - `process_midstream_error` — 流中错误的 cooldown/failover 决策

use futures::{Stream, StreamExt};
use zhuye_llm::{ChatEvent, LlmError};
use zhuye_protocol::{
    AgentMessage, AgentMessageDelta, AgentMessageResetEvent, ContentBlock, ErrorEvent, Event,
    EventMsg, StreamErrorEvent, StreamRecoveryEvent, ThinkingDelta, ThinkingDeltaKind, TokenUsage,
    ToolCallBeginEvent, TriedCredential,
};

use super::super::retry::{
    RetryAction, classify_action, error_code, outcome_code, retry_backoff_ms,
};
use crate::graph::state::AgentState;
use crate::submission_loop::NodeContext;

/// 结束原因之后等待尾部 usage chunk 的上限。
///
/// provider 把 usage 放在「结束原因之后」的额外 chunk 里是常见做法
/// (OpenAI `stream_options.include_usage`、Kilo 免费池实测均如此)。
/// 该 chunk 通常紧随其后到达,但有些 provider 收尾后不立刻关连接 ——
/// 用短超时兜底,避免整个回合被拖住。
const USAGE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2000);

/// 按确定性排序从上下文快照加载双向流量变换插件列表。
fn sorted_traffic_transforms(
    ctx: &NodeContext,
) -> Vec<std::sync::Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>> {
    let mut transforms = ctx.env.plugin_traffic_transforms.read().clone();
    transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
    transforms
}

fn unmask_stream_chunk(
    unmaskers: &mut [Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>],
    chunk: &str,
) -> String {
    if unmaskers.is_empty() {
        return chunk.to_string();
    }
    let mut current = chunk.to_string();
    for unmasker in unmaskers.iter_mut() {
        match unmasker.push_chunk(&current) {
            Ok(next) => current = next,
            Err(e) => {
                tracing::warn!(
                    code = %e.code,
                    "流式占位符还原失败，保留原文: {}",
                    e.message
                );
                return current;
            }
        }
    }
    current
}

fn finish_stream_unmaskers(
    unmaskers: &mut [Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>],
) -> String {
    if unmaskers.is_empty() {
        return String::new();
    }
    let mut current = String::new();
    for unmasker in unmaskers.iter_mut() {
        let mut stage_out = String::new();
        if !current.is_empty() {
            match unmasker.push_chunk(&current) {
                Ok(s) => stage_out.push_str(&s),
                Err(e) => {
                    tracing::warn!(
                        code = %e.code,
                        "流尾占位符还原失败，保留原文: {}",
                        e.message
                    );
                    stage_out.push_str(&current);
                }
            }
        }
        match unmasker.finish() {
            Ok(tail) => stage_out.push_str(&tail),
            Err(e) => {
                tracing::warn!(
                    code = %e.code,
                    "流尾缓冲刷新失败，保留原文: {}",
                    e.message
                );
            }
        }
        current = stage_out;
    }
    current
}

fn unmask_full_text(
    transforms: &[std::sync::Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>],
    session_id: &str,
    text: &str,
) -> String {
    let mut current = text.to_string();
    for transform in transforms {
        match transform.unmask_text(session_id, &current) {
            Ok(next) => current = next,
            Err(e) => {
                tracing::warn!(
                    code = %e.code,
                    "整段响应占位符还原失败，保留原文: {}",
                    e.message
                );
                return current;
            }
        }
    }
    current
}

async fn flush_unmaskers_to_ui(
    ctx: &NodeContext,
    text_unmaskers: &mut [Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>],
    thinking_unmaskers: &mut [Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>],
) {
    let tail_text = finish_stream_unmaskers(text_unmaskers);
    if !tail_text.is_empty() {
        let _ = ctx
            .event_tx
            .send(Event::new(
                ctx.sub_id.clone(),
                EventMsg::AgentMessageDelta(AgentMessageDelta { delta: tail_text }),
            ))
            .await;
    }
    let tail_thinking = finish_stream_unmaskers(thinking_unmaskers);
    if !tail_thinking.is_empty() {
        let _ = ctx
            .event_tx
            .send(Event::new(
                ctx.sub_id.clone(),
                EventMsg::ThinkingDelta(ThinkingDelta {
                    delta: tail_thinking,
                    kind: ThinkingDeltaKind::Raw,
                }),
            ))
            .await;
    }
}

/// 解析流式累积的工具参数 JSON。
///
/// 空参数按空对象处理;非空但无效时保留错误,后续合成工具失败结果,
/// 不能将损坏的参数交给有副作用的工具或宿主 handler。
fn parse_tool_args(
    args_str: &str,
    tool_name: &str,
    call_id: &str,
    state: &mut AgentState,
) -> serde_json::Value {
    if args_str.trim().is_empty() {
        return serde_json::json!({});
    }
    serde_json::from_str(args_str).unwrap_or_else(|e| {
        tracing::warn!(
            tool = tool_name,
            args_len = args_str.len(),
            error = %e,
            "工具参数 JSON 无效;不会执行该调用"
        );
        state.invalid_tool_args.insert(
            call_id.to_string(),
            format!("工具 {tool_name} 的参数不是有效 JSON: {e}"),
        );
        serde_json::json!({})
    })
}

/// 流式消费返回值,与 `model_call` 交接完整思考文本/签名/密文与工具调用。
#[derive(Debug, Clone)]
pub(crate) struct StreamOutput {
    pub text: String,
    pub tool_calls: Vec<(String, String, serde_json::Value)>,
    pub usage: TokenUsage,
    pub provider: String,
    pub label: String,
    pub truncated: bool,
    pub thinking: String,
    pub thinking_signature: Option<String>,
    pub redacted_thinking: Option<String>,
}

/// 单次流式尝试的上报上下文:provider 名 / 路由池名 / 凭证标签 / 尝试序号。
///
/// 打成一个结构体只为收敛参数个数与语义:错误分类、冷却判定、事件上报
/// 都以这三元组为坐标系;`attempt` 用于把 RetrySame 的指数退避时长算成
/// 与 model_call 实际 sleep 一致的 `retry_in_ms`。
pub(crate) struct AttemptCtx<'a> {
    pub provider_name: &'a str,
    pub label: &'a str,
    pub attempt: u32,
}

/// 流式消费失败返回给上层重试循环的结构化信息。
///
/// 对于 `CooldownAndFailover` / `QuotaExhausted`（或部分无需在流层冷却的动作），
/// `error = Some(e)` 交由 `model_call` 统一决定「跨凭据冷却切换」或「单凭据就地重试」，
/// 避免在未知晓备用池/fallback 状态时过早锁定唯一凭据。
#[derive(Debug)]
pub(crate) struct MidstreamFailure {
    pub action: RetryAction,
    pub error: Option<LlmError>,
    pub had_visible_output: bool,
}

impl MidstreamFailure {
    fn give_up() -> Self {
        Self {
            action: RetryAction::GiveUp,
            error: None,
            had_visible_output: false,
        }
    }

    fn cancelled() -> Self {
        Self {
            action: RetryAction::GiveUp,
            error: Some(LlmError::Cancelled),
            had_visible_output: false,
        }
    }
}

/// 从 `client.stream()` 消费事件直到流结束。
///
/// `s` 是 `std::pin::pin!(stream_result?)` 的结果,类型为
/// `Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>`。
/// 由于 `Box` 是 `Unpin`,可以直接 `&mut *s` 传引用。
///
/// - `Ok(StreamOutput)` — 流正常结束
/// - `Err(MidstreamFailure)` — 流中发生错误,上层根据决策处理
pub(crate) async fn process_stream_events(
    s: &mut (dyn Stream<Item = std::result::Result<ChatEvent, LlmError>> + Send + Unpin),
    tried: &mut Vec<TriedCredential>,
    attempt_ctx: &AttemptCtx<'_>,
    state: &mut AgentState,
    ctx: &NodeContext,
    default_cooldown_rate_limited: std::time::Duration,
    // v1.x:首字节耗时出参(TTFT 拆解;None = 流结束仍无任何事件)。
    first_byte_ms: &mut Option<u64>,
) -> Result<StreamOutput, MidstreamFailure> {
    let AttemptCtx {
        provider_name,
        label,
        attempt,
    } = *attempt_ctx;
    let session_id_str = ctx.session_id.to_string();
    let transforms = sorted_traffic_transforms(ctx);
    let mut text_unmaskers: Vec<Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>> = transforms
        .iter()
        .map(|t| t.new_stream_unmasker(&session_id_str))
        .collect();
    let mut thinking_unmaskers: Vec<Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker>> =
        transforms
            .iter()
            .map(|t| t.new_stream_unmasker(&session_id_str))
            .collect();
    let started = std::time::Instant::now();
    let mut text_buf = String::new();
    let mut thinking_buf = String::new();
    let mut thinking_signature: Option<String> = None;
    let mut redacted_thinking: Option<String> = None;
    let mut tool_calls: Vec<(String, String, serde_json::Value)> = Vec::new();
    let mut current_tool: Option<(String, String)> = None;
    let mut current_args_str = String::new();
    // 本轮工具的参数是**从 ToolUseStart 带过来的**(`input_json` 非空)吗?
    //
    // provider 的两种参数投递形态:
    // - **分片形态**:ToolUseStart 带**空** `input_json`,参数随后由若干
    //   `ToolUseDelta` 分片送来(Anthropic / OpenAI / Responses)。
    // - **整包形态**:ToolUseStart 直接带**完整** `input_json`,**没有**
    //   delta(Ollama 原生格式;mock provider 也发整包 + 一份重复 delta)。
    //
    // 此前只累积 delta、把 `input_json` 整个忽略 —— 于是**整包形态的
    // provider 参数全丢**(工具收到 `args = null`,表现为「missing 'cmd'」
    // 这类假故障)。本标记用来区分两种形态:整包形态下忽略随后的 delta
    // (mock 会重复发一份),分片形态下正常累积。
    let mut args_from_start = false;
    let mut usage = TokenUsage::default();
    let mut stop = false;
    // 收到结束原因后的「排空」阶段:只再收 usage 事件。
    //
    // 某些 provider 把 usage 放在**结束原因之后**的额外 chunk 里 ——
    // OpenAI(`stream_options.include_usage`)与 Kilo 免费池实测均如此。
    // 此前在 `MessageStop` 处直接 break,尾部的 usage chunk 被丢弃 →
    // `token_count` 恒为 0,配额/成本统计全部失真。
    let mut draining = false;
    // 排空阶段的截止时刻(进入排空时设定)—— 整个排空窗口有界。
    let mut drain_deadline: Option<tokio::time::Instant> = None;
    let mut error: Option<LlmError> = None;
    let mut truncated = false;

    loop {
        // 排空阶段:在有界窗口内继续读,**跳过非 usage 事件**直到拿到 usage。
        //
        // 为什么不能只读一个事件:provider 的每个 chunk 都会先产出一个
        // `MessageStart`(OpenAI 兼容形状里 id/model 每帧都有),所以尾部
        // usage chunk 前面还隔着一个 `MessageStart` —— 只读一次拿到的是
        // 它,usage 反而被漏掉。
        if draining {
            let deadline = drain_deadline.unwrap_or_else(tokio::time::Instant::now);
            let next = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    if let Some(block) = preserve_interrupted_text(state, &mut text_buf) {
                        crate::graph::nodes::persist_assistant_step(ctx, std::slice::from_ref(&block))
                            .await;
                    }
                    return Err(MidstreamFailure::cancelled());
                },
                next = tokio::time::timeout_at(deadline, s.next()) => next,
            };
            match next {
                Ok(Some(Ok(ChatEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                }))) => {
                    usage = TokenUsage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        cache_write_tokens,
                        total_tokens: input_tokens.saturating_add(output_tokens),
                    };
                    break;
                }
                // 非 usage 事件(如每个 chunk 都带的 MessageStart)——跳过继续等。
                Ok(Some(Ok(_))) => continue,
                // 流结束 / 出错 / 超时 —— 放弃排空。
                _ => break,
            }
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                // 终态由 submission loop 统一发送。已流出的文本在这里落盘:
                // GiveUp 后 model_call 直接返回,走不到正常收尾的落盘点。
                flush_unmaskers_to_ui(ctx, &mut text_unmaskers, &mut thinking_unmaskers).await;
                if let Some(block) = preserve_interrupted_text(state, &mut text_buf) {
                    crate::graph::nodes::persist_assistant_step(ctx, std::slice::from_ref(&block))
                        .await;
                }
                return Err(MidstreamFailure::cancelled());
            }
            evt = s.next() => {
                match evt {
                    Some(Ok(ChatEvent::ContentDelta(d))) => {
                        text_buf.push_str(&d);
                        let ui_delta = if text_unmaskers.is_empty() {
                            d
                        } else {
                            unmask_stream_chunk(&mut text_unmaskers, &d)
                        };
                        if !ui_delta.is_empty() || text_unmaskers.is_empty() {
                            let _ = ctx.event_tx.send(Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::AgentMessageDelta(AgentMessageDelta { delta: ui_delta }),
                            )).await;
                        }
                    }
                    Some(Ok(ChatEvent::AgentMessage { text })) => {
                        // 非流式 provider 的整段消息:文本等价累积(历史 /
                        // rollout / CheckStop 与 delta 路径一致),整段转发
                        // 为协议 `agent_message`,不再拆 delta。
                        text_buf.push_str(&text);
                        let ui_text = unmask_full_text(&transforms, &session_id_str, &text);
                        let _ = ctx.event_tx.send(Event::new(
                            ctx.sub_id.clone(),
                            EventMsg::AgentMessage(AgentMessage { text: ui_text }),
                        )).await;
                    }
                    Some(Ok(ChatEvent::ThinkingDelta(d))) => {
                        // 转发 thinking delta 给 TUI(kind="raw" = token 级流式)。
                        thinking_buf.push_str(&d);
                        let ui_delta = if thinking_unmaskers.is_empty() {
                            d
                        } else {
                            unmask_stream_chunk(&mut thinking_unmaskers, &d)
                        };
                        if !ui_delta.is_empty() || thinking_unmaskers.is_empty() {
                            let _ = ctx.event_tx.send(Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::ThinkingDelta(ThinkingDelta {
                                    delta: ui_delta,
                                    kind: ThinkingDeltaKind::Raw,
                                }),
                            )).await;
                        }
                    }
                    Some(Ok(ChatEvent::ThinkingSignature(sig))) => {
                        if !sig.is_empty() {
                            thinking_signature
                                .get_or_insert_with(String::new)
                                .push_str(&sig);
                        }
                    }
                    Some(Ok(ChatEvent::RedactedThinking(data))) => {
                        if !data.is_empty() {
                            match &mut redacted_thinking {
                                Some(existing) if !existing.is_empty() => {
                                    existing.push('\n');
                                    existing.push_str(&data);
                                }
                                _ => redacted_thinking = Some(data),
                            }
                        }
                    }
                    Some(Ok(ChatEvent::ToolUseStart { id, name, input_json })) => {
                        // 整包形态(如 mock provider)的 ToolUseStart.input_json
                        // 已携带完整参数且不再发 delta —— begin 直接带解析后的
                        // 参数,GUI 工具卡立即展示「读哪个文件 / 执行哪条命令」;
                        // 流式形态保持 null,参数由 args delta 渐进补充。
                        let begin_args = if input_json.is_empty() {
                            serde_json::Value::Null
                        } else {
                            serde_json::from_str(&input_json).unwrap_or(serde_json::Value::Null)
                        };
                        let _ = ctx.event_tx.send(Event::new(
                            ctx.sub_id.clone(),
                            EventMsg::ToolCallBegin(ToolCallBeginEvent {
                                call_id: id.clone(),
                                tool_name: name.clone(),
                                args: begin_args,
                                child_id: None,
                            }),
                        )).await;
                        // 一个 assistant turn 可能并行发起多个工具调用
                        // (Anthropic / OpenAI 均支持)。遇到下一个 ToolUseStart
                        // 时,先把上一个工具累积的 (id, name, args) 落盘 ——
                        // 否则会被下面 clear() / 覆盖静默丢弃,导致只有最后一个
                        // 工具被记录、其余工具的 tool_use id 在历史里孤立
                        // (无配对 tool_result → provider 400)。
                        if let Some((prev_id, prev_name)) = current_tool.take() {
                            let prev_args =
                                parse_tool_args(&current_args_str, &prev_name, &prev_id, state);
                            tool_calls.push((prev_id, prev_name, prev_args));
                        }
                        current_tool = Some((id, name));
                        // 播种而非清空:整包形态的 provider(Ollama 原生
                        // 格式)把**完整**参数放在这里且**不发** delta ——
                        // 清空会把参数整个丢掉。
                        args_from_start = !input_json.is_empty();
                        current_args_str = input_json;
                    }
                    Some(Ok(ChatEvent::ToolUseDelta(partial))) => {
                        // 整包形态:参数已由 ToolUseStart 带全,随后的 delta
                        // 是重复的(mock provider 就这么发)—— 忽略,否则会
                        // 拼成两遍 JSON,解析失败又变回 `args = null`。
                        if !args_from_start {
                            current_args_str.push_str(&partial);
                            // v1.5 新功能:把流式工具参数增量转发给客户端 ——
                            // 此前只缓冲不转发,tool_call_begin 携带 args: null,
                            // 消费方在模型生成期间只能干等。additive 变体,
                            // 老客户端按未知 type 忽略。
                            //
                            // 只转发**真正被采纳**的分片:整包形态下的 delta
                            // 是重复的,转发会让客户端把同一段参数累积两遍。
                            if let Some((id, _)) = &current_tool {
                                let _ = ctx.event_tx.send(Event::new(
                                    ctx.sub_id.clone(),
                                    EventMsg::ToolCallArgsDelta(
                                        zhuye_protocol::ToolCallArgsDeltaEvent {
                                            call_id: id.clone(),
                                            delta: partial,
                                        },
                                    ),
                                ))
                                .await;
                            }
                        }
                    }
                    Some(Ok(ChatEvent::MessageStopTruncated { .. })) => {
                        truncated = true;
                        stop = true;
                    }
                    Some(Ok(ChatEvent::MessageStop)) | None => { stop = true; }
                    Some(Ok(ChatEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        cache_write_tokens,
                    })) => {
                        usage = TokenUsage {
                            input_tokens,
                            output_tokens,
                            cached_tokens,
                            cache_write_tokens,
                            total_tokens: input_tokens.saturating_add(output_tokens),
                        };
                    }
                    Some(Ok(ChatEvent::Error(e))) => { error = Some(e); stop = true; }
                    Some(Err(e)) => { error = Some(e); stop = true; }
                    Some(Ok(_)) => {}
                }
                // v1.x:TTFT —— 首个事件(含错误)到达即停表。
                if first_byte_ms.is_none() {
                    *first_byte_ms =
                        Some(started.elapsed().as_millis() as u64);
                }
                if stop {
                    // 流中出错:立即结束,不排空(错误优先)。
                    if error.is_some() {
                        break;
                    }
                    // 结束原因已到 —— 进入排空阶段等尾部 usage chunk。
                    draining = true;
                    drain_deadline =
                        Some(tokio::time::Instant::now() + USAGE_DRAIN_TIMEOUT);
                }
            }
        }
    }

    if let Some(e) = error {
        let action = classify_action(&e, default_cooldown_rate_limited);
        // 可见增量 = 文本 / thinking / 半成品工具调用已转发给客户端,
        // 客户端缓冲里存在半条 assistant 消息。
        let has_visible_output = !text_buf.is_empty()
            || !thinking_buf.is_empty()
            || current_tool.is_some()
            || !tool_calls.is_empty();
        if has_visible_output && matches!(action, RetryAction::GiveUp) {
            // 不可重试错误(4xx / 取消 / 上下文超限):可见增量无法撤回,
            // 保留已输出文本并结束本轮,由调用方决定是否续跑(原有行为)。
            // 文本随即落盘:本分支返回后 model_call 直接结束,不会再写记录。
            flush_unmaskers_to_ui(ctx, &mut text_unmaskers, &mut thinking_unmaskers).await;
            if let Some(block) = preserve_interrupted_text(state, &mut text_buf) {
                crate::graph::nodes::persist_assistant_step(ctx, std::slice::from_ref(&block))
                    .await;
            }
            tried.push(TriedCredential {
                label: label.to_string(),
                outcome: outcome_code(&e).to_string(),
            });
            state.deferred_error = Some(ErrorEvent {
                code: error_code(&e).into(),
                message: e.to_string(),
                details: Some(serde_json::json!({
                    "provider": provider_name,
                    "credential_label": label,
                    "tried": tried,
                })),
            });
            return Err(MidstreamFailure::give_up());
        }
        if has_visible_output {
            // v1.10:可重试错误(SSE 中断 / 网络 / 5xx / 429)不再因
            // 「已有可见增量」直接放弃 —— 那会让单次流式输出超过 provider
            // 超时的会话一次就死(实战:SSE_PARSE_ERROR 一击必杀)。
            // 改为:发 `AgentMessageReset` 让客户端清掉半成品缓冲,丢弃
            // 本地累积,按分类动作自动重试;重试从头重新生成,防止两次
            // 输出拼接污染。
            //
            // v1.x:流锚点恢复事件化(借鉴同类 agent 的 streaming-recovery 做法)——
            // 此前丢弃了什么、从哪里重开、第几次尝试,客户端与审计侧均
            // 不可见。现在:丢弃的尾部以 `RolloutRecord::StreamRecoveryDiscarded`
            // 留痕(resume 不回放,永不回流模型上下文),恢复过程以
            // `stream_recovery_*` 四事件广播。锚点语义:`previous_message`
            // = ZhuYe 的重试本就复用完整 `state.messages`(已提交内容
            // 不重跑,前缀缓存友好),即「重放同一请求」。
            let transient = classify_transient(&e);
            {
                if let Some(rec) = ctx.recorder.as_ref() {
                    let preview: String = text_buf.chars().take(200).collect();
                    let _ = rec
                        .record(zhuye_protocol::RolloutRecord::StreamRecoveryDiscarded {
                            turn_id: ctx.turn_id,
                            reason_code: error_code(&e).into(),
                            text_chars: text_buf.chars().count() as u64,
                            thinking_chars: thinking_buf.chars().count() as u64,
                            preview,
                            at: chrono::Utc::now(),
                        })
                        .await;
                }
                let recovery =
                    |anchor: Option<&str>, discarded: Option<(u64, u64)>, retry_ms: Option<u64>| {
                        StreamRecoveryEvent {
                            attempt,
                            reason_code: error_code(&e).into(),
                            transient: transient.map(str::to_string),
                            anchor: anchor.map(str::to_string),
                            discarded_text_chars: discarded.map(|(t, _)| t),
                            discarded_thinking_chars: discarded.map(|(_, th)| th),
                            retry_in_ms: retry_ms,
                        }
                    };
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::StreamRecoveryStarted(recovery(None, None, None)),
                    ))
                    .await;
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::StreamRecoveryAnchorSelected(recovery(
                            Some("previous_message"),
                            None,
                            None,
                        )),
                    ))
                    .await;
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::StreamRecoveryTailDiscarded(recovery(
                            None,
                            Some((
                                text_buf.chars().count() as u64,
                                thinking_buf.chars().count() as u64,
                            )),
                            None,
                        )),
                    ))
                    .await;
            }
            if matches!(
                action,
                RetryAction::CooldownAndFailover { .. } | RetryAction::QuotaExhausted { .. }
            ) {
                return Err(MidstreamFailure {
                    action,
                    error: Some(e),
                    had_visible_output: true,
                });
            }
            tried.push(TriedCredential {
                label: label.to_string(),
                outcome: outcome_code(&e).to_string(),
            });
            let retry_in_ms = action_retry_in_ms(&action, attempt);
            // StreamError 先行:告知失败原因与重试等待;随后 AgentMessageReset
            // 通知客户端清缓冲(UI 可显示「N ms 后重试」)。
            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::StreamError(StreamErrorEvent {
                        code: error_code(&e).into(),
                        message: e.to_string(),
                        retry_in_ms,
                        provider: Some(provider_name.to_string()),
                        credential_label: Some(label.to_string()),
                        tried: Some(tried.clone()),
                    }),
                ))
                .await;
            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::AgentMessageReset(AgentMessageResetEvent {
                        reason_code: error_code(&e).into(),
                        retry_in_ms,
                    }),
                ))
                .await;
            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::StreamRecoveryRetryStarted(StreamRecoveryEvent {
                        attempt,
                        reason_code: error_code(&e).into(),
                        transient: transient.map(str::to_string),
                        anchor: Some("previous_message".into()),
                        discarded_text_chars: None,
                        discarded_thinking_chars: None,
                        retry_in_ms: Some(retry_in_ms),
                    }),
                ))
                .await;
            return Err(MidstreamFailure {
                action,
                error: None,
                had_visible_output: true,
            });
        }
        return Err(process_midstream_error(
            e,
            attempt_ctx,
            tried,
            state,
            ctx,
            default_cooldown_rate_limited,
        )
        .await);
    }

    // 刷新跨 chunk 占位符缓冲区剩余尾部到 UI，同时保持返回历史 `text_buf`/`thinking_buf` 处于脱敏状态。
    flush_unmaskers_to_ui(ctx, &mut text_unmaskers, &mut thinking_unmaskers).await;

    // Flush pending tool call.
    if let Some((id, name)) = current_tool.take() {
        let args = parse_tool_args(&current_args_str, &name, &id, state);
        tool_calls.push((id, name, args));
    }

    Ok(StreamOutput {
        text: text_buf,
        tool_calls,
        usage,
        provider: provider_name.to_string(),
        label: label.to_string(),
        truncated,
        thinking: thinking_buf,
        thinking_signature,
        redacted_thinking,
    })
}

/// 保留已发送给客户端的文本,供中断后的持久化与恢复使用。
///
/// 返回本步新保留的文本块。调用方必须把它增量落盘:流被取消时
/// `model_call` 直接返回,不会走到正常收尾的落盘点,而回合结束路径
/// 不再整体重写 assistant 记录。
fn preserve_interrupted_text(state: &mut AgentState, text: &mut String) -> Option<ContentBlock> {
    if text.is_empty() {
        return None;
    }
    state.latest_content.clear();
    let block = ContentBlock::Text {
        text: std::mem::take(text),
    };
    state.latest_content.push(block.clone());
    Some(block)
}

/// 由重试动作推 `StreamError.retry_in_ms` / `AgentMessageReset.retry_in_ms`:
/// RetrySame 走指数退避(与 model_call 实际 sleep 同公式),Failover
/// 立即切换(0),CooldownAndFailover 用冷却时长。
fn action_retry_in_ms(action: &RetryAction, attempt: u32) -> u64 {
    match action {
        RetryAction::RetrySame { delay_ms } => retry_backoff_ms(*delay_ms, attempt),
        RetryAction::Failover => 0,
        RetryAction::CooldownAndFailover { cooldown }
        | RetryAction::QuotaExhausted { cooldown } => cooldown.as_millis() as u64,
        RetryAction::GiveUp => 0,
    }
}

/// 流式消费中发生错误时的处理逻辑:分类 + 事件 + 决策。
async fn process_midstream_error(
    e: LlmError,
    attempt_ctx: &AttemptCtx<'_>,
    tried: &mut Vec<TriedCredential>,
    state: &mut AgentState,
    ctx: &NodeContext,
    default_cooldown_rate_limited: std::time::Duration,
) -> MidstreamFailure {
    let AttemptCtx {
        provider_name,
        label,
        attempt,
    } = *attempt_ctx;
    let action = classify_action(&e, default_cooldown_rate_limited);
    let outcome = outcome_code(&e).to_string();

    match action {
        RetryAction::CooldownAndFailover { .. } | RetryAction::QuotaExhausted { .. } => {
            MidstreamFailure {
                action,
                error: Some(e),
                had_visible_output: false,
            }
        }
        // 退避由 model_call 统一处理,以便期间响应取消且不重复等待。
        // v1.10:补发 StreamError 消除重试期间的 UI 盲区 —— 此前只有
        // cooldown 路径有事件,RetrySame / Failover 期间客户端只见静默。
        RetryAction::RetrySame { .. } | RetryAction::Failover => {
            tried.push(TriedCredential {
                label: label.to_string(),
                outcome,
            });
            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::StreamError(StreamErrorEvent {
                        code: error_code(&e).into(),
                        message: e.to_string(),
                        retry_in_ms: action_retry_in_ms(&action, attempt),
                        provider: Some(provider_name.to_string()),
                        credential_label: Some(label.to_string()),
                        tried: Some(tried.clone()),
                    }),
                ))
                .await;
            MidstreamFailure {
                action,
                error: None,
                had_visible_output: false,
            }
        }
        RetryAction::GiveUp => {
            tried.push(TriedCredential {
                label: label.to_string(),
                outcome,
            });
            // v1.10:写 deferred_error 交由 submission loop 统一发
            // 「Error + TurnAborted」—— 失败回合必须带 turn 终态事件,
            // 否则客户端 turn 永远停在 streaming。
            //
            // 用户取消是例外:`Cancelled` 分类到 GiveUp,但它不是失败 ——
            // 交由 submission loop 的取消分支发 `TurnAborted(UserInterrupt)`,
            // 否则下游(子代理工厂 / UI)会把用户中断误记为 Failed。
            if state.deferred_error.is_none() && !matches!(e, LlmError::Cancelled) {
                state.deferred_error = Some(ErrorEvent {
                    code: error_code(&e).into(),
                    message: e.to_string(),
                    details: Some(serde_json::json!({
                        "provider": provider_name,
                        "credential_label": label,
                        "tried": tried.clone(),
                    })),
                });
            }
            if matches!(e, LlmError::Cancelled) {
                MidstreamFailure::cancelled()
            } else {
                MidstreamFailure::give_up()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    /// 最小 `NodeContext`(与 check_stop 测试同款),额外保留 event 接收端,
    /// 供断言转发的事件序列。
    pub(super) fn minimal_ctx() -> (
        NodeContext,
        tokio::sync::mpsc::Receiver<zhuye_protocol::Event>,
    ) {
        let (event_tx, rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(64);
        let mut ctx = NodeContext::for_test("/tmp", "stub/model");
        ctx.event_tx = event_tx;
        (ctx, rx)
    }

    /// v1.5 新功能回归:`ToolUseDelta` 必须以 `ToolCallArgsDelta` 事件转发,
    /// call_id 对应进行中的 tool_use;并行多工具时增量按 Start 边界归属。
    #[tokio::test]
    async fn tool_use_delta_is_forwarded_as_args_delta() {
        let (ctx, mut rx) = minimal_ctx();
        let events = vec![
            Ok(ChatEvent::ToolUseStart {
                id: "call-1".into(),
                name: "write".into(),
                input_json: String::new(),
            }),
            Ok(ChatEvent::ToolUseDelta("{\"path\":\"a".into())),
            Ok(ChatEvent::ToolUseDelta(".txt\"}".into())),
            // 第二个并行工具:上一工具的增量必须归属 call-1。
            Ok(ChatEvent::ToolUseStart {
                id: "call-2".into(),
                name: "edit".into(),
                input_json: String::new(),
            }),
            Ok(ChatEvent::ToolUseDelta("{\"x\":1}".into())),
            Ok(ChatEvent::MessageStop),
        ];
        let mut s = Box::pin(stream::iter(events));
        let mut tried = Vec::new();
        let mut state = AgentState::default();
        let result = process_stream_events(
            &mut s,
            &mut tried,
            &AttemptCtx {
                provider_name: "mock",
                label: "label",
                attempt: 1,
            },
            &mut state,
            &ctx,
            std::time::Duration::from_secs(1),
            &mut None,
        )
        .await;
        let out = result.unwrap();
        let tool_calls = out.tool_calls;
        // 两个工具的参数都被完整解析。
        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0].0, "call-1");
        assert_eq!(tool_calls[0].2["path"], "a.txt");
        assert_eq!(tool_calls[1].0, "call-2");
        assert_eq!(tool_calls[1].2["x"], 1);

        // 事件序列:每个 delta 都带正确的 call_id 转发。
        let mut args_deltas: Vec<(String, String)> = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EventMsg::ToolCallArgsDelta(d) = ev.msg {
                args_deltas.push((d.call_id, d.delta));
            }
        }
        assert_eq!(
            args_deltas,
            vec![
                ("call-1".to_string(), "{\"path\":\"a".to_string()),
                ("call-1".to_string(), ".txt\"}".to_string()),
                ("call-2".to_string(), "{\"x\":1}".to_string()),
            ],
            "ToolCallArgsDelta 必须按 Start 边界归属 call_id"
        );
    }
}

/// v1.x:瞬态错误分类 —— 判定流中断是否属于可自动恢复的网络 / 流层面
/// 故障(借鉴同类 agent 的 streaming-recovery 瞬态判定)。分类结果进
/// `stream_recovery_*` 事件的 `transient` 字段,供客户端与审计区分
/// 「网络抖动恢复」与「provider 真实拒绝」。判定两层:
/// 1. 变体级:`LlmError` 自带的瞬态家族(RateLimited / Overloaded /
///    Provider 5xx / SSE 解析);
/// 2. 消息正则兜底:provider 差异的超时 / 断流措辞(timeout /
///    stalled / connection reset / ECONNRESET / broken pipe / 解码中断)。
///
/// 返回 `None` = 无法归类(真实 4xx / 逻辑错误,恢复意义存疑)。
fn classify_transient(e: &LlmError) -> Option<&'static str> {
    // 变体级:传输 / 服务端瞬态家族。
    match e {
        LlmError::RateLimited { .. } | LlmError::Overloaded { .. } => {
            return Some("provider_stream_error");
        }
        LlmError::Provider { status, .. } if *status >= 500 => {
            return Some("provider_stream_error");
        }
        // Http 不在变体级短路:超时 / 断连的措辞差异交给下方正则细分
        // (timeout → provider_timeout,reset/broken pipe → network…)。
        LlmError::SseParse(_) => {
            return Some("provider_stream_error");
        }
        _ => {}
    }
    // 消息正则兜底(provider 措辞差异;小写匹配)。
    let msg = e.to_string().to_lowercase();
    const PATTERNS: &[(&str, &str)] = &[
        ("timeout", "provider_timeout"),
        ("timed out", "provider_timeout"),
        ("stalled", "provider_stream_error"),
        ("connection reset", "provider_network_error"),
        ("econnreset", "provider_network_error"),
        ("broken pipe", "provider_network_error"),
        ("stream disconnected", "provider_stream_error"),
        ("error decoding response body", "provider_stream_error"),
    ];
    PATTERNS
        .iter()
        .find(|(needle, _)| msg.contains(needle))
        .map(|(_, kind)| *kind)
}

#[cfg(test)]
mod recovery_tests {
    use super::tests::minimal_ctx;
    use super::*;
    use futures::stream;

    /// 审计修复(批次 2):流中途可重试错误 + 已有可见增量时,必须发出
    /// `stream_recovery_*` 四事件(started → anchor_selected →
    /// tail_discarded → … → retry_started,与 stream_error/reset 交错),
    /// 且 discarded 字符数与丢弃的半成品一致。
    #[tokio::test]
    async fn mid_stream_error_emits_recovery_events() {
        let (ctx, mut rx) = minimal_ctx();
        let mut state = AgentState::default();
        let mut tried = Vec::new();
        let attempt_ctx = AttemptCtx {
            provider_name: "stub",
            label: "c1",
            attempt: 1,
        };
        // 半成品:一段文本 delta,随后流中 SSE 解析错误(可重试)。
        let mut s = stream::iter(vec![
            Ok(ChatEvent::ContentDelta("说到一半".into())),
            Err(LlmError::SseParse("stream stalled".into())),
        ]);
        let result = process_stream_events(
            &mut s,
            &mut tried,
            &attempt_ctx,
            &mut state,
            &ctx,
            std::time::Duration::from_secs(1),
            &mut None,
        )
        .await;
        assert!(result.is_err(), "流中错误应返回 RetryAction 交给上层重试");
        // 收集事件(上限防挂死;RetrySame 延迟发生在上层,本函数不发)。
        let mut stages: Vec<String> = Vec::new();
        let mut discarded_text: Option<u64> = None;
        while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await
        {
            let Some(ev) = ev else { break };
            match ev.msg {
                EventMsg::StreamRecoveryStarted(_) => stages.push("started".into()),
                EventMsg::StreamRecoveryAnchorSelected(e) => {
                    assert_eq!(e.anchor.as_deref(), Some("previous_message"));
                    stages.push("anchor_selected".into());
                }
                EventMsg::StreamRecoveryTailDiscarded(e) => {
                    discarded_text = e.discarded_text_chars;
                    stages.push("tail_discarded".into());
                }
                EventMsg::StreamError(_) => stages.push("stream_error".into()),
                EventMsg::AgentMessageReset(_) => stages.push("reset".into()),
                EventMsg::StreamRecoveryRetryStarted(e) => {
                    assert!(e.retry_in_ms.is_some());
                    stages.push("retry_started".into());
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            stages,
            vec![
                "started",
                "anchor_selected",
                "tail_discarded",
                "stream_error",
                "reset",
                "retry_started"
            ],
            "恢复事件序:started → anchor → discarded → stream_error → reset → retry_started"
        );
        assert_eq!(discarded_text, Some("说到一半".chars().count() as u64));
    }

    /// 瞬态分类:变体级与消息正则兜底各验一条;4xx 不归类。
    #[test]
    fn classify_transient_covers_variants_and_message_regex() {
        assert_eq!(
            classify_transient(&LlmError::Overloaded { retry_after_ms: 0 }),
            Some("provider_stream_error")
        );
        assert_eq!(
            classify_transient(&LlmError::Http("operation timed out".into())),
            Some("provider_timeout")
        );
        assert_eq!(
            classify_transient(&LlmError::Auth),
            None,
            "鉴权错误不属于瞬态网络故障"
        );
    }

    struct StubUnmasker {
        buf: zhuye_sanitize::traffic::DelimitedPlaceholderBuffer,
        map: std::collections::HashMap<String, String>,
    }

    impl zhuye_sanitize::traffic::StreamDeltaUnmasker for StubUnmasker {
        fn push_chunk(
            &mut self,
            chunk: &str,
        ) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            let map = &self.map;
            Ok(self.buf.push_with(chunk, |token| map.get(token).cloned()))
        }

        fn finish(&mut self) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            let map = &self.map;
            Ok(self.buf.finish_with(|token| map.get(token).cloned()))
        }
    }

    struct StubPrefixTransform;

    impl zhuye_sanitize::traffic::LlmTrafficTransform for StubPrefixTransform {
        fn transform_id(&self) -> &str {
            "stub-mask"
        }

        fn transform_outbound(
            &self,
            _batch: &mut zhuye_sanitize::traffic::OutboundTextBatch<'_>,
        ) -> Result<(), zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(())
        }

        fn new_stream_unmasker(
            &self,
            _session_id: &str,
        ) -> Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker> {
            let mut map = std::collections::HashMap::new();
            map.insert(
                "{{TOKEN_1}}".to_string(),
                "sk-real-secret-value".to_string(),
            );
            Box::new(StubUnmasker {
                buf: zhuye_sanitize::traffic::DelimitedPlaceholderBuffer::new("{{", "}}", 64),
                map,
            })
        }

        fn unmask_tool_args(
            &self,
            _session_id: &str,
            _tool_name: &str,
            args: &serde_json::Value,
        ) -> Result<serde_json::Value, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(args.clone())
        }
    }

    #[tokio::test]
    async fn stream_unmasker_restores_split_placeholder_for_ui_while_keeping_masked_history() {
        let (ctx, mut rx) = super::tests::minimal_ctx();
        *ctx.env.plugin_traffic_transforms.write() = vec![std::sync::Arc::new(StubPrefixTransform)];
        let events: Vec<Result<ChatEvent, LlmError>> = vec![
            Ok(ChatEvent::ContentDelta("密钥是 {{TOK".into())),
            Ok(ChatEvent::ContentDelta("EN_1}} 结束".into())),
            Ok(ChatEvent::ThinkingDelta("思考 {{TOKEN".into())),
            Ok(ChatEvent::ThinkingDelta("_1}}".into())),
            Ok(ChatEvent::MessageStop),
        ];
        let mut s = Box::pin(stream::iter(events));
        let mut tried = Vec::new();
        let mut state = AgentState::default();
        let out = process_stream_events(
            &mut s,
            &mut tried,
            &AttemptCtx {
                provider_name: "mock",
                label: "c1",
                attempt: 1,
            },
            &mut state,
            &ctx,
            std::time::Duration::from_secs(1),
            &mut None,
        )
        .await
        .unwrap();
        let text_buf = out.text;
        let thinking_buf = out.thinking;

        // 历史/落盘缓冲必须保留占位符脱敏态，防止密文写进 rollout。
        assert_eq!(text_buf, "密钥是 {{TOKEN_1}} 结束");
        assert_eq!(thinking_buf, "思考 {{TOKEN_1}}");

        // UI 事件通道收到的增量拼合后应精确还原明文。
        let mut ui_text = String::new();
        let mut ui_thinking = String::new();
        while let Ok(ev) = rx.try_recv() {
            match ev.msg {
                EventMsg::AgentMessageDelta(d) => ui_text.push_str(&d.delta),
                EventMsg::ThinkingDelta(d) => ui_thinking.push_str(&d.delta),
                _ => {}
            }
        }
        assert_eq!(ui_text, "密钥是 sk-real-secret-value 结束");
        assert_eq!(ui_thinking, "思考 sk-real-secret-value");
    }

    #[tokio::test]
    async fn thinking_signature_and_redacted_thinking_propagate_to_stream_output() {
        let (ctx, _rx) = super::tests::minimal_ctx();
        let events: Vec<Result<ChatEvent, LlmError>> = vec![
            Ok(ChatEvent::ThinkingDelta("推理阶段".into())),
            Ok(ChatEvent::ThinkingSignature("sig-part-1-".into())),
            Ok(ChatEvent::ThinkingSignature("part-2".into())),
            Ok(ChatEvent::RedactedThinking("redacted-blob".into())),
            Ok(ChatEvent::ContentDelta("结论".into())),
            Ok(ChatEvent::MessageStop),
        ];
        let mut s = Box::pin(stream::iter(events));
        let mut tried = Vec::new();
        let mut state = AgentState::default();
        let out = process_stream_events(
            &mut s,
            &mut tried,
            &AttemptCtx {
                provider_name: "anthropic",
                label: "c1",
                attempt: 1,
            },
            &mut state,
            &ctx,
            std::time::Duration::from_secs(1),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(out.thinking, "推理阶段");
        assert_eq!(out.thinking_signature.as_deref(), Some("sig-part-1-part-2"));
        assert_eq!(out.redacted_thinking.as_deref(), Some("redacted-blob"));
        assert_eq!(out.text, "结论");
    }
}
