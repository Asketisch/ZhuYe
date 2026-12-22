//! `ModelClient` trait —— 所有 provider 实现的抽象接口。

use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use tokio_util::sync::CancellationToken;

use crate::capabilities::{Capabilities, ProviderKind};
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::ChatRequest;

pub type BoxedModelClient = std::sync::Arc<dyn ModelClient>;

/// v1.4 B2:`complete()` 的一次性产出。`text` 是全部 `ContentDelta`
/// 的拼接;`usage` 是流中的用量快照(`ChatEvent::Usage`,provider 不报
/// 则为 `None`)。
#[derive(Debug, Clone, Default)]
pub struct CompleteOutput {
    pub text: String,
    pub usage: Option<crate::event::UsageSnapshot>,
    /// 流是否因输出上限等原因被截断（`ChatEvent::MessageStopTruncated`）。
    pub truncated: bool,
    /// 截断时的上游停止原因（如 `"length"` / `"max_tokens"` / `"MAX_TOKENS"`）。
    pub stop_reason: Option<String>,
}

/// 以流式为优先的 LLM client。实现把 `ChatRequest` 映射成 provider 特定的
/// HTTP 调用,解析 SSE 响应,并产出 `ChatEvent`。
#[async_trait]
pub trait ModelClient: Send + Sync {
    /// Provider 名称(如 `"openai"`)。
    fn name(&self) -> &str;

    /// 对外声明的静态能力。
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// v1.0.0-rc2: 强类型 provider 标识。默认 `Custom` —— 让 plugin /
    /// test stub 无需 override 即可编译。内置 client 各自 override
    /// 为 `Anthropic` / `OpenAI` / `Ollama` / `Google`。
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::Custom
    }

    /// v1.x prompt cache 保温:该请求是否可被「1-token 重放」保温
    /// (重放 = 逐字节复刻请求,仅把 `max_tokens` 改为 1)。
    ///
    /// 默认可重放。provider 的 wire 形态里若有「与 `max_tokens` 派生
    /// 相关 / 被其约束」的缓存键字段时必须 override 为 false —— 否则
    /// 重放要么改变缓存键(保温无效),要么被 API 拒绝(Anthropic 的
    /// 显式 thinking:`max_tokens` 必须 > `budget_tokens`)。
    fn warming_replayable(&self, _request: &ChatRequest) -> bool {
        true
    }

    /// 流式执行一次 chat completion。返回 `Result` 是为了承载同步失败
    /// (auth、model not found 等)。流式错误以 `ChatEvent::Error` 形式
    /// 上报,可能终止也可能不终止整条流。
    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>;

    /// v1.4 B2:非流式便捷接口 —— 内部走 [`Self::stream`] 收集到流结束,
    /// 拼接全部文本增量并捕获最后一次用量快照。默认实现让所有 provider
    /// (含 plugin / 测试 stub)免实现即获得;provider 有原生非流式
    /// endpoint 时可 override 优化。结构化输出调用方(goal 校验 / 讨论
    /// 裁判)用它 + `ChatRequest::response_format` 一次拿完整 JSON。
    ///
    /// 流中途的 `ChatEvent::Error` 视为致命(与「收集到底」的调用方语义
    /// 一致 —— 非流式调用方无法对中途错误做续接),直接返回 `Err`。
    async fn complete(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<CompleteOutput, LlmError> {
        use futures::StreamExt;
        let mut stream = self.stream(request, cancel).await?;
        let mut out = CompleteOutput::default();
        while let Some(item) = stream.next().await {
            match item? {
                ChatEvent::ContentDelta(d) => out.text.push_str(&d),
                // 修复原因/依据:非流式 provider 或转发适配层通过整段 `AgentMessage`
                // 交付文本,且流中途 `ChatEvent::Error` 按契约必须转为 `Err` 中止;
                // 原先 `_ => {}` 静默丢弃两类事件,导致消息丢失和错误返回空成功。
                ChatEvent::AgentMessage { text } => out.text.push_str(&text),
                // 修复原因/依据:此前截断事件落入 `_ => {}`,导致非流式调用方
                // 拿到半截 JSON 却误判为正常结束。
                ChatEvent::MessageStopTruncated { stop_reason } => {
                    out.truncated = true;
                    out.stop_reason = Some(stop_reason);
                }
                ChatEvent::Error(e) => return Err(e),
                ChatEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                } => {
                    out.usage = Some(crate::event::UsageSnapshot {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        cache_write_tokens,
                    });
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// 拉取 provider 当前可用的**模型清单**。
    ///
    /// 默认实现返回 `Ok(None)` —— 该 provider 没有清单端点(诚实降级,
    /// **不编造**)。实现了清单端点的 provider(OpenAI 兼容 / Ollama)
    /// override 本方法。
    ///
    /// 语义:
    /// - `Ok(None)` = 该 provider 不提供清单;
    /// - `Ok(Some(list))` = 清单拿到了(可能为空列表);
    /// - `Err` = 端点存在但调用失败(网络 / 鉴权 / 解析)。
    ///
    /// 清单条目里的「免费」判定由 [`crate::model_catalog::FreeModelRules`]
    /// 负责 —— provider 披露的字段在不同方言下差别很大,判定规则独立于
    /// 清单本身。
    async fn list_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Option<Vec<ModelInfo>>, LlmError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use std::pin::Pin;
    use std::sync::Mutex;

    struct StubStreamClient(Mutex<Vec<Result<ChatEvent, LlmError>>>);

    #[async_trait]
    impl ModelClient for StubStreamClient {
        fn name(&self) -> &str {
            "stub"
        }

        async fn stream(
            &self,
            _request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError>
        {
            let events = std::mem::take(&mut *self.0.lock().unwrap());
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn complete_collects_agent_message_and_fails_on_stream_error() {
        let ok_client = StubStreamClient(Mutex::new(vec![
            Ok(ChatEvent::AgentMessage {
                text: "完整响应".into(),
            }),
            Ok(ChatEvent::MessageStop),
        ]));
        let out = ok_client
            .complete(ChatRequest::default(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.text, "完整响应");

        let err_client = StubStreamClient(Mutex::new(vec![
            Ok(ChatEvent::ContentDelta("partial".into())),
            Ok(ChatEvent::Error(LlmError::Provider {
                status: 200,
                message: "boom".into(),
            })),
        ]));
        let err = err_client
            .complete(ChatRequest::default(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");

        let trunc_client = StubStreamClient(Mutex::new(vec![
            Ok(ChatEvent::ContentDelta(r#"{"verdict":"me"#.into())),
            Ok(ChatEvent::MessageStopTruncated {
                stop_reason: "max_tokens".into(),
            }),
        ]));
        let trunc_out = trunc_client
            .complete(ChatRequest::default(), CancellationToken::new())
            .await
            .unwrap();
        assert!(trunc_out.truncated);
        assert_eq!(trunc_out.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(trunc_out.text, r#"{"verdict":"me"#);
    }
}
