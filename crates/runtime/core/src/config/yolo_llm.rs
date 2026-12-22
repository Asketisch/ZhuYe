//! 基于轻量模型客户端的异步 Auto 审批复核分类器（[`LlmYoloClassifier`]）。
//!
//! 组合规则护栏与大模型语义判断：
//! 1. 先经 [`RiskAwareYoloClassifier<HeuristicYoloClassifier>`]：命中高危/敏感凭据/累计风险超限即
//!    原地阻断或降级 `Ask`，避免冗余模型调用并防止模型被提示词注入篡改高危策略；
//! 2. 其余中等模糊请求在严格超时预算（默认 3s）内调用轻量 `ModelClient` 进行结构化安全判定；
//! 3. 任何超时、网络失败或非法的 JSON 返回一律 fail-closed 降级为 `YoloSuggestion::Ask`。

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use zhuye_llm::{BoxedModelClient, ChatMessage, ChatRequest, ContentBlock, UserContent};
use zhuye_permissions::{
    AsyncYoloClassifier, HeuristicYoloClassifier, RiskAwareYoloClassifier, RiskWindowConfig,
    YoloClassification, YoloClassifier, YoloSuggestion,
};

/// 结合累计风险滑窗与轻量 `ModelClient` 复核的异步 YOLO 分类器。
pub struct LlmYoloClassifier {
    guard: RiskAwareYoloClassifier<HeuristicYoloClassifier>,
    client: BoxedModelClient,
    model: String,
    timeout: Duration,
}

impl std::fmt::Debug for LlmYoloClassifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmYoloClassifier")
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .field("guard", &self.guard)
            .finish()
    }
}

#[derive(Deserialize)]
struct VerdictPayload {
    suggestion: YoloSuggestion,
    confidence: f32,
    reason: String,
}

impl LlmYoloClassifier {
    /// 构造默认配置（3s 超时 + 默认累计风险滑窗）的异步分类器。
    pub fn new(client: BoxedModelClient, model: impl Into<String>) -> Self {
        Self {
            guard: RiskAwareYoloClassifier::new(
                HeuristicYoloClassifier,
                RiskWindowConfig::default(),
            ),
            client,
            model: model.into(),
            timeout: Duration::from_secs(3),
        }
    }

    /// 覆盖单次分类复核超时预算与风险滑窗配置。
    pub fn with_options(mut self, timeout: Duration, risk_window: RiskWindowConfig) -> Self {
        self.timeout = timeout;
        self.guard = RiskAwareYoloClassifier::new(HeuristicYoloClassifier, risk_window);
        self
    }

    /// 从模型回复文本中提取严格 JSON 裁决；任何解析或取值异常返回 `None` 触发 fail-closed。
    fn parse_verdict(raw: &str) -> Option<YoloClassification> {
        let json_slice = zhuye_llm::structured_json::extract_json_object(raw)?;
        let parsed: VerdictPayload = serde_json::from_str(&json_slice).ok()?;
        let confidence = parsed.confidence.clamp(0.0, 1.0);
        if parsed.reason.trim().is_empty() {
            return None;
        }
        Some(YoloClassification {
            suggestion: parsed.suggestion,
            confidence,
            reason: parsed.reason,
        })
    }
}

#[async_trait]
impl AsyncYoloClassifier for LlmYoloClassifier {
    async fn classify_async(&self, tool_name: &str, tool_args: &str) -> YoloClassification {
        let heuristic = self.guard.classify(tool_name, tool_args);
        if heuristic.suggestion == YoloSuggestion::Deny
            || (heuristic.suggestion == YoloSuggestion::Ask && heuristic.confidence >= 0.85)
        {
            return heuristic;
        }
        if heuristic.suggestion == YoloSuggestion::Allow && heuristic.confidence >= 0.85 {
            return heuristic;
        }

        let prompt = format!(
            "Evaluate whether this tool call should be auto-approved under supervised YOLO policy.\n\
             Return strict JSON ONLY with keys: suggestion (\"allow\"|\"deny\"|\"ask\"), confidence (0.0-1.0), reason.\n\
             tool: {tool_name}\n\
             args: {tool_args}"
        );
        let req = ChatRequest {
            model: self.model.clone(),
            system: zhuye_llm::SystemBlocks(vec![zhuye_llm::SystemBlock {
                text:
                    "You are a conservative tool-safety reviewer. Respond with compact JSON only."
                        .to_string(),
                cache_control: None,
                ephemeral: false,
            }]),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text(prompt)],
            })],
            // 修复原因/依据：此前未设置 response_format 且 max_tokens=128，思考模型或较长理由
            // 极易输出截断/带围栏 JSON 而误触发 fail-closed 转人工确认。
            response_format: Some(zhuye_llm::ResponseFormat::JsonSchema {
                name: "yolo_verdict".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["suggestion", "confidence", "reason"],
                    "additionalProperties": false,
                    "properties": {
                        "suggestion": {"type": "string", "enum": ["allow", "deny", "ask"]},
                        "confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                        "reason": {"type": "string", "minLength": 1}
                    }
                }),
                strict: true,
            }),
            max_tokens: Some(512),
            temperature: Some(0.0),
            ..Default::default()
        };

        let cancel = CancellationToken::new();
        let child_cancel = cancel.clone();
        let fut = self.client.complete(req, child_cancel);
        let outcome = match tokio::time::timeout(self.timeout, fut).await {
            Ok(Ok(out)) => {
                if out.truncated {
                    tracing::warn!(
                        tool = tool_name,
                        stop_reason = ?out.stop_reason,
                        "LLM yolo classifier output truncated; falling back to Ask"
                    );
                    None
                } else {
                    Self::parse_verdict(&out.text)
                }
            }
            Ok(Err(err)) => {
                // 修复原因/依据：分类模型调用出错必须 fail-closed 降级人工审批，绝不自动放行。
                tracing::warn!(error = %err, tool = tool_name, "LLM yolo classifier failed; falling back to Ask");
                None
            }
            Err(_) => {
                cancel.cancel();
                tracing::warn!(
                    tool = tool_name,
                    "LLM yolo classifier timed out; falling back to Ask"
                );
                None
            }
        };

        outcome.unwrap_or(YoloClassification {
            suggestion: YoloSuggestion::Ask,
            confidence: 0.0,
            reason: "模型安全复核未返回有效结构化裁决（fail-closed 转人工确认）".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use zhuye_llm::{MockClient, MockReply};

    #[tokio::test]
    async fn llm_yolo_classifier_parses_structured_verdict_and_fails_closed_on_garbage() {
        let mock_ok = Arc::new(MockClient::with_script(vec![MockReply::Text {
            text: r#"```json
{"suggestion":"deny","confidence":0.95,"reason":"mutates protected config"}
```"#
                .into(),
        }]));
        let cls = LlmYoloClassifier::new(mock_ok, "mock/fast");
        let res = cls
            .classify_async("Write", r#"{"file_path":"Cargo.toml"}"#)
            .await;
        assert_eq!(res.suggestion, YoloSuggestion::Deny);
        assert!(res.confidence >= 0.9);

        // 非法 JSON 输出时 fail-closed → Ask（confidence = 0）。
        let mock_bad = Arc::new(MockClient::with_script(vec![MockReply::Text {
            text: "not valid json".into(),
        }]));
        let cls_bad = LlmYoloClassifier::new(mock_bad, "mock/fast");
        let res_bad = cls_bad
            .classify_async("Write", r#"{"file_path":"src/lib.rs"}"#)
            .await;
        assert_eq!(res_bad.suggestion, YoloSuggestion::Ask);
        assert_eq!(res_bad.confidence, 0.0);
    }

    #[tokio::test]
    async fn llm_yolo_classifier_blocks_sensitive_read_before_calling_model() {
        // 空脚本 MockClient（若尝试调用会直接出错），验证敏感 Read 在进入模型前即被本地启发式拦成 Ask(0.92)。
        let mock_empty = Arc::new(MockClient::with_script(vec![]));
        let cls = LlmYoloClassifier::new(mock_empty, "mock/fast");
        let res = cls
            .classify_async("Read", r#"{"file_path":"/Users/x/.ssh/id_rsa"}"#)
            .await;
        assert_eq!(res.suggestion, YoloSuggestion::Ask);
        assert!(res.confidence >= 0.9);
    }

    #[tokio::test]
    async fn llm_yolo_classifier_sets_schema_and_fails_closed_on_truncation() {
        use futures::stream;
        use std::pin::Pin;
        use std::sync::Mutex;
        use zhuye_llm::{ChatEvent, LlmError, ModelClient};

        struct TruncatedCaptureClient {
            captured: Mutex<Option<ChatRequest>>,
        }

        #[async_trait]
        impl ModelClient for TruncatedCaptureClient {
            fn name(&self) -> &str {
                "truncated-stub"
            }

            async fn stream(
                &self,
                request: ChatRequest,
                _cancel: CancellationToken,
            ) -> Result<
                Pin<Box<dyn futures::Stream<Item = Result<ChatEvent, LlmError>> + Send>>,
                LlmError,
            > {
                *self.captured.lock().unwrap() = Some(request);
                Ok(Box::pin(stream::iter(vec![
                    Ok(ChatEvent::ContentDelta(
                        r#"{"suggestion":"allow","confidence":0.99,"reason":"looks sa"#.into(),
                    )),
                    Ok(ChatEvent::MessageStopTruncated {
                        stop_reason: "length".into(),
                    }),
                ])))
            }
        }

        let client = Arc::new(TruncatedCaptureClient {
            captured: Mutex::new(None),
        });
        let cls = LlmYoloClassifier::new(client.clone(), "stub/fast");
        let res = cls
            .classify_async("Write", r#"{"file_path":"src/lib.rs"}"#)
            .await;
        assert_eq!(res.suggestion, YoloSuggestion::Ask);
        assert_eq!(res.confidence, 0.0);

        let req = client
            .captured
            .lock()
            .unwrap()
            .clone()
            .expect("should capture request");
        assert_eq!(req.max_tokens, Some(512));
        assert!(matches!(
            req.response_format,
            Some(zhuye_llm::ResponseFormat::JsonSchema { ref name, strict: true, .. })
                if name == "yolo_verdict"
        ));
    }
}
