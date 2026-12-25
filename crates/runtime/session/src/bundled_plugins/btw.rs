//! `btw` 进程内 `RuntimePlugin` —— `/btw` 旁白侧通道即时问答（零主历史污染）。
//!
//! 当挂载 `SideChannelDriver` 且未指定其它模型时，经独立无 rollout 的 side-channel 线程运行
//! 只读旁白问询；当侧通道未挂载或显式指定特定模型对比时，经 `ModelRegistry` 直接走一次性
//! 无历史无副作用补全调用。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zhuye_core::side_channel::{SideChannelDriver, SideChannelEvent};
use zhuye_llm::{
    ChatMessage, ChatRequest, ContentBlock as LlmContentBlock, SystemBlock, SystemBlocks,
    UserContent,
};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin,
};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

struct BtwTool {
    model_registry: zhuye_llm::SharedModelRegistry,
    side_channel_driver: Option<Arc<SideChannelDriver>>,
    default_model: Option<String>,
}

impl BtwTool {
    async fn run_ephemeral_completion(
        &self,
        model_spec: &str,
        question: &str,
        cancel: CancellationToken,
    ) -> Result<String, ToolError> {
        let next = self
            .model_registry
            .next_for(model_spec, &[])
            .ok_or_else(|| ToolError::Execution(format!("未找到可用模型凭据 `{model_spec}`")))?;
        let model_name = model_spec
            .split_once('/')
            .map_or(model_spec, |(_, m)| m)
            .to_string();
        let req = ChatRequest {
            response_format: None,
            model: model_name,
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![LlmContentBlock::text(question)],
            })],
            tools: Vec::new(),
            system: SystemBlocks(vec![SystemBlock {
                text: "You are answering an ephemeral /btw side-question cleanly and concisely. \
                       Do not assume files were modified; do not fabricate results."
                    .into(),
                cache_control: None,
                ephemeral: false,
            }]),
            temperature: Some(0.2),
            max_tokens: Some(1024),
            top_p: None,
            thinking: None,
            cache_control: Vec::new(),
            metadata: HashMap::new(),
            stop: Vec::new(),
        };
        let out = next
            .client
            .complete(req, cancel)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        Ok(out.text)
    }

    async fn run_via_side_channel(
        driver: &SideChannelDriver,
        question: &str,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        let mut events = driver.registry().subscribe_events();
        let (side_id, side_cancel) = driver
            .start("btw", question)
            .map_err(|e| format!("启动旁白侧通道失败: {e}"))?;
        let deadline = tokio::time::sleep(Duration::from_secs(60));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    side_cancel.cancel();
                    return Err("已取消".into());
                }
                _ = &mut deadline => {
                    side_cancel.cancel();
                    return Err("旁白问答超时".into());
                }
                recv = events.recv() => {
                    match recv {
                        Ok(SideChannelEvent::Done { id, summary, .. }) if id == side_id => {
                            return Ok(summary.unwrap_or_default());
                        }
                        Ok(SideChannelEvent::Error { id, message, .. }) if id == side_id => {
                            return Err(message);
                        }
                        Ok(SideChannelEvent::Cancelled { id, .. }) if id == side_id => {
                            return Err("旁白侧通道已取消".into());
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err("侧通道事件总线已关闭".into());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Tool for BtwTool {
    fn name(&self) -> &str {
        "btw"
    }

    fn description(&self) -> &str {
        "发起一条不进入主对话历史与持久化记录的轻量旁白问答（/btw）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "question": { "type": "string", "description": "要快速确认的旁白问题。" },
                "model": { "type": "string", "description": "可选指定模型 spec。" }
            },
            "required": ["question"],
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let question = args
            .get("question")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "question 不能为空".into(),
            })?;
        let explicit_model = args
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if explicit_model.is_none()
            && let Some(driver) = &self.side_channel_driver
        {
            match Self::run_via_side_channel(driver, question, ctx.cancel.clone()).await {
                Ok(answer) => {
                    return Ok(ToolOutput {
                        content: vec![ContentBlock::text(answer)],
                        is_error: false,
                        metadata: serde_json::json!({"mode": "side_channel", "ephemeral": true}),
                        elapsed_ms: 0,
                    });
                }
                Err(err) => {
                    // 修复原因/依据：原 `if let Ok(...)` 会把取消和超时一并吞掉，继而发起第二次
                    // LLM 请求浪费额度并违背取消语义；取消/超时必须立即终止并返回错误。
                    if ctx.cancel.is_cancelled() || err.contains("已取消") {
                        return Err(ToolError::Cancelled);
                    }
                    if err.contains("超时") {
                        return Err(ToolError::Execution(err));
                    }
                    tracing::warn!(error = %err, "btw 旁白侧通道失败，回退一次性补全");
                }
            }
        }

        let target_model = explicit_model
            .map(str::to_string)
            .or_else(|| self.default_model.clone())
            .ok_or_else(|| ToolError::Execution("未配置默认模型且未传 model".into()))?;
        let answer = self
            .run_ephemeral_completion(&target_model, question, ctx.cancel)
            .await?;
        Ok(ToolOutput {
            content: vec![ContentBlock::text(answer)],
            is_error: false,
            metadata: serde_json::json!({"mode": "ephemeral_completion", "model": target_model, "ephemeral": true}),
            elapsed_ms: 0,
        })
    }
}

/// `btw` 进程内默认开启插件。
#[derive(Default)]
pub struct BtwPlugin {
    side_channel_driver: Option<Arc<SideChannelDriver>>,
    default_model: Option<String>,
}

impl BtwPlugin {
    pub fn new(
        side_channel_driver: Option<Arc<SideChannelDriver>>,
        default_model: Option<String>,
    ) -> Self {
        Self {
            side_channel_driver,
            default_model,
        }
    }
}

#[async_trait]
impl RuntimePlugin for BtwPlugin {
    fn name(&self) -> &str {
        "btw"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "btw-quick-ask".into(),
                slot: PluginUiSlot::ComposerMenu,
                label: "旁白问答 (/btw)".into(),
                description: Some("不写入主会话历史的侧通道即时提问".into()),
                command: Some("/btw".into()),
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        Ok(PluginContributions {
            tools: vec![(
                PluginToolTrust::Builtin,
                Arc::new(BtwTool {
                    model_registry: ctx.model_registry,
                    side_channel_driver: self.side_channel_driver.clone(),
                    default_model: self.default_model.clone(),
                }),
            )],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::providers::{MockClient, MockReply};
    use zhuye_llm::{CredentialPool, ModelRegistry, PoolEntry};

    #[tokio::test]
    async fn btw_executes_ephemeral_query_cleanly() {
        let reg = Arc::new(ModelRegistry::new());
        let client = MockClient::with_script(vec![MockReply::Text {
            text: "side-answer-ok".into(),
        }]);
        reg.register_pool(
            "mock",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(client),
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let tool = BtwTool {
            model_registry: reg,
            side_channel_driver: None,
            default_model: Some("mock/test".into()),
        };
        let res = tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"question": "What does Cargo.toml do?"}),
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        match &res.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "side-answer-ok"),
            other => panic!("unexpected content: {other:?}"),
        }
    }
}
