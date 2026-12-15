//! VCR 录制 / 离线确定性回放模型客户端（[`VcrClient`]）。
//!
//! 解决离线回归与真实 provider 行为漂移测试的问题：
//! - [`VcrMode::Record`]：代理真实 [`ModelClient`] 请求，流结束时把完整有序 [`ChatEvent`] 帧序列写入 JSON 磁带（cassette）；
//! - [`VcrMode::Replay`]：完全脱离网络按请求指纹顺序重放磁带帧；磁带缺失或耗尽时显式返回 [`LlmError::Provider`] 失败（不静默伪成功）；
//! - [`VcrMode::Auto`]：磁带存在且命中当前请求序列则离线回放，否则实网录制并落盘。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{Stream, StreamExt, stream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::capabilities::{Capabilities, ProviderKind};
use crate::client::{BoxedModelClient, ModelClient};
use crate::error::LlmError;
use crate::event::ChatEvent;
use crate::model_catalog::ModelInfo;
use crate::request::ChatRequest;

/// VCR 客户端工作模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VcrMode {
    /// 始终联网调用上游并录制/覆盖本地磁带。
    Record,
    /// 严禁触网，仅从本地磁带回放；缺失记录即失败。
    #[default]
    Replay,
    /// 若磁带文件存在且命中记录则回放，否则调上游并追加录制。
    Auto,
}

/// 磁带中单次模型请求的录制条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcrEntry {
    /// 基于规范化 `ChatRequest` 生成的确定性 FNV-1a-128 指纹（32 hex）。
    pub request_fingerprint: String,
    /// 便于人工审查的模型名摘要（不包含任何 API 密钥）。
    pub model: String,
    /// 按接收顺序保存的完整流式事件帧（以邻接标签编码兼容 tuple 变体）。
    #[serde(with = "serde_events")]
    pub events: Vec<ChatEvent>,
}

/// 邻接标签编码器：[`ChatEvent`] 默认使用 `#[serde(tag = "type")]`，包含 `String` 等 tuple 新类型变体，
/// 直接调用 `serde_json` 会触发 `"cannot serialize tagged newtype variant"`；此处统一映射为 `type + data`。
mod serde_events {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::error::LlmError;
    use crate::event::ChatEvent;

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum WireEvent {
        MessageStart {
            id: String,
            model: String,
        },
        ContentDelta(String),
        AgentMessage {
            text: String,
        },
        ToolUseStart {
            id: String,
            name: String,
            input_json: String,
        },
        ToolUseDelta(String),
        ThinkingDelta(String),
        ThinkingSignature(String),
        RedactedThinking(String),
        MessageStop,
        MessageStopTruncated {
            stop_reason: String,
        },
        Usage {
            input_tokens: u32,
            output_tokens: u32,
            cached_tokens: u32,
            cache_write_tokens: u32,
        },
        Error(LlmError),
    }

    impl From<&ChatEvent> for WireEvent {
        fn from(ev: &ChatEvent) -> Self {
            match ev {
                ChatEvent::MessageStart { id, model } => Self::MessageStart {
                    id: id.clone(),
                    model: model.clone(),
                },
                ChatEvent::ContentDelta(s) => Self::ContentDelta(s.clone()),
                ChatEvent::AgentMessage { text } => Self::AgentMessage { text: text.clone() },
                ChatEvent::ToolUseStart {
                    id,
                    name,
                    input_json,
                } => Self::ToolUseStart {
                    id: id.clone(),
                    name: name.clone(),
                    input_json: input_json.clone(),
                },
                ChatEvent::ToolUseDelta(s) => Self::ToolUseDelta(s.clone()),
                ChatEvent::ThinkingDelta(s) => Self::ThinkingDelta(s.clone()),
                ChatEvent::ThinkingSignature(s) => Self::ThinkingSignature(s.clone()),
                ChatEvent::RedactedThinking(s) => Self::RedactedThinking(s.clone()),
                ChatEvent::MessageStop => Self::MessageStop,
                ChatEvent::MessageStopTruncated { stop_reason } => Self::MessageStopTruncated {
                    stop_reason: stop_reason.clone(),
                },
                ChatEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                } => Self::Usage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cached_tokens: *cached_tokens,
                    cache_write_tokens: *cache_write_tokens,
                },
                ChatEvent::Error(e) => Self::Error(e.clone()),
            }
        }
    }

    impl From<WireEvent> for ChatEvent {
        fn from(ev: WireEvent) -> Self {
            match ev {
                WireEvent::MessageStart { id, model } => Self::MessageStart { id, model },
                WireEvent::ContentDelta(s) => Self::ContentDelta(s),
                WireEvent::AgentMessage { text } => Self::AgentMessage { text },
                WireEvent::ToolUseStart {
                    id,
                    name,
                    input_json,
                } => Self::ToolUseStart {
                    id,
                    name,
                    input_json,
                },
                WireEvent::ToolUseDelta(s) => Self::ToolUseDelta(s),
                WireEvent::ThinkingDelta(s) => Self::ThinkingDelta(s),
                WireEvent::ThinkingSignature(s) => Self::ThinkingSignature(s),
                WireEvent::RedactedThinking(s) => Self::RedactedThinking(s),
                WireEvent::MessageStop => Self::MessageStop,
                WireEvent::MessageStopTruncated { stop_reason } => {
                    Self::MessageStopTruncated { stop_reason }
                }
                WireEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                } => Self::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                },
                WireEvent::Error(e) => Self::Error(e),
            }
        }
    }

    pub fn serialize<S: Serializer>(events: &[ChatEvent], s: S) -> Result<S::Ok, S::Error> {
        let wire: Vec<WireEvent> = events.iter().map(WireEvent::from).collect();
        wire.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ChatEvent>, D::Error> {
        let wire = Vec::<WireEvent>::deserialize(d)?;
        Ok(wire.into_iter().map(ChatEvent::from).collect())
    }
}

/// 持久化在磁盘上的 JSON VCR 磁带。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VcrCassette {
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<VcrEntry>,
}

impl VcrCassette {
    /// 构造空磁带。
    pub fn new() -> Self {
        Self {
            version: 1,
            entries: Vec::new(),
        }
    }

    /// 从 JSON 文件读取磁带；文件不存在时返回空磁带，格式非法报错。
    pub fn load(path: &Path) -> Result<Self, LlmError> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| LlmError::Internal(format!("读取 VCR 磁带 {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| LlmError::Internal(format!("解析 VCR 磁带 {}: {e}", path.display())))
    }

    /// 原子落盘（先写同目录临时文件再 rename），防止中途退出损坏既有磁带。
    pub fn save(&self, path: &Path) -> Result<(), LlmError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                LlmError::Internal(format!("创建 VCR 目录 {}: {e}", parent.display()))
            })?;
        }
        let encoded = serde_json::to_string_pretty(self)
            .map_err(|e| LlmError::Internal(format!("序列化 VCR 磁带失败: {e}")))?;
        let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, encoded.as_bytes())
            .map_err(|e| LlmError::Internal(format!("写入临时 VCR 磁带 {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            LlmError::Internal(format!("替换 VCR 磁带 {}: {e}", path.display()))
        })
    }
}

/// 计算 `ChatRequest` 的确定性 128-bit 指纹，忽略与语义无关的非确定性字段。
pub fn request_fingerprint(req: &ChatRequest) -> String {
    let normalized = serde_json::json!({
        "model": req.model,
        "system": req.system,
        "messages": req.messages,
        "tools": req.tools,
        "temperature": req.temperature,
        "max_tokens": req.max_tokens,
        "thinking": req.thinking,
    });
    let bytes = serde_json::to_vec(&normalized).unwrap_or_default();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0xaf63_bd4c_8601_b7df;
    for (i, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(i as u64);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h1:016x}{h2:016x}")
}

/// 包装上游 [`ModelClient`] 提供确定性录制与离线回放能力的客户端。
pub struct VcrClient {
    inner: Option<BoxedModelClient>,
    cassette_path: PathBuf,
    mode: VcrMode,
    state: Arc<Mutex<VcrState>>,
}

struct VcrState {
    cassette: VcrCassette,
    /// 记录同一个指纹已消费到第几条（支持多轮对话同前缀多次调用各自按序回放）。
    replay_cursors: HashMap<String, usize>,
}

impl VcrClient {
    /// 构造离线纯回放客户端（从 `cassette_path` 读取磁带）。
    pub fn replay_only(cassette_path: impl Into<PathBuf>) -> Result<Self, LlmError> {
        let cassette_path = cassette_path.into();
        let cassette = VcrCassette::load(&cassette_path)?;
        Ok(Self {
            inner: None,
            cassette_path,
            mode: VcrMode::Replay,
            state: Arc::new(Mutex::new(VcrState {
                cassette,
                replay_cursors: HashMap::new(),
            })),
        })
    }

    /// 以指定模式包装真实上游 [`ModelClient`]。
    pub fn wrap(
        inner: BoxedModelClient,
        cassette_path: impl Into<PathBuf>,
        mode: VcrMode,
    ) -> Result<Self, LlmError> {
        let cassette_path = cassette_path.into();
        let cassette = match mode {
            VcrMode::Record => VcrCassette::new(),
            VcrMode::Replay | VcrMode::Auto => VcrCassette::load(&cassette_path)?,
        };
        Ok(Self {
            inner: Some(inner),
            cassette_path,
            mode,
            state: Arc::new(Mutex::new(VcrState {
                cassette,
                replay_cursors: HashMap::new(),
            })),
        })
    }

    /// 返回当前磁带内已录制的条目数量。
    pub fn recorded_len(&self) -> usize {
        self.state.lock().cassette.entries.len()
    }

    fn take_replay_events(&self, fingerprint: &str) -> Option<Vec<ChatEvent>> {
        let mut st = self.state.lock();
        let cursor = st.replay_cursors.get(fingerprint).copied().unwrap_or(0);
        let mut nth = 0usize;
        let mut found = None;
        for entry in &st.cassette.entries {
            if entry.request_fingerprint == fingerprint {
                if nth == cursor {
                    found = Some(entry.events.clone());
                    break;
                }
                nth += 1;
            }
        }
        if found.is_some() {
            st.replay_cursors
                .insert(fingerprint.to_string(), cursor + 1);
        }
        found
    }
}

#[async_trait]
impl ModelClient for VcrClient {
    fn name(&self) -> &str {
        self.inner.as_deref().map_or("vcr", ModelClient::name)
    }

    fn capabilities(&self) -> Capabilities {
        self.inner
            .as_deref()
            .map_or_else(Capabilities::default, ModelClient::capabilities)
    }

    fn provider_kind(&self) -> ProviderKind {
        self.inner
            .as_deref()
            .map_or(ProviderKind::Custom, ModelClient::provider_kind)
    }

    fn warming_replayable(&self, request: &ChatRequest) -> bool {
        self.inner
            .as_deref()
            .is_none_or(|c| c.warming_replayable(request))
    }

    async fn list_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Option<Vec<ModelInfo>>, LlmError> {
        match &self.inner {
            Some(c) if self.mode != VcrMode::Replay => c.list_models(cancel).await,
            _ => Ok(None),
        }
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatEvent, LlmError>> + Send>>, LlmError> {
        let fp = request_fingerprint(&request);
        if matches!(self.mode, VcrMode::Replay | VcrMode::Auto) {
            if let Some(events) = self.take_replay_events(&fp) {
                let items: Vec<Result<ChatEvent, LlmError>> = events.into_iter().map(Ok).collect();
                return Ok(Box::pin(stream::iter(items)));
            }
            if self.mode == VcrMode::Replay {
                return Err(LlmError::InvalidRequest {
                    message: format!(
                        "VCR 离线回放未命中磁带记录（model={}, fingerprint={fp}, cassette={}）",
                        request.model,
                        self.cassette_path.display()
                    ),
                });
            }
        }

        let inner = self.inner.as_ref().ok_or_else(|| {
            LlmError::Internal("VcrClient 处于 Record/Auto 模式但未提供上游 ModelClient".into())
        })?;
        let model = request.model.clone();
        let mut upstream = inner.stream(request, cancel).await?;
        let mut collected = Vec::new();
        let state = Arc::clone(&self.state);
        let cassette_path = self.cassette_path.clone();

        let wrapped = async_stream::stream! {
            while let Some(item) = upstream.next().await {
                match item {
                    Ok(ev) => {
                        collected.push(ev.clone());
                        yield Ok(ev);
                    }
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                }
            }
            if !collected.is_empty() {
                let save_res = {
                    let mut guard = state.lock();
                    guard.cassette.entries.push(VcrEntry {
                        request_fingerprint: fp,
                        model,
                        events: collected,
                    });
                    guard.cassette.save(&cassette_path)
                };
                if let Err(err) = save_res {
                    // 修复原因/依据：VCR 录制落盘失败不能静默吞掉，否则 Replay 时会神秘失配或丢失磁带。
                    tracing::warn!(error = %err, "VCR 磁带落盘失败");
                    yield Err(err);
                }
            }
        };
        Ok(Box::pin(wrapped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::mock::{MockClient, MockReply};
    use crate::request::ChatMessage;
    use futures::StreamExt;

    fn user_msg(text: &str) -> ChatMessage {
        ChatMessage::User(crate::request::UserContent {
            blocks: vec![crate::request::ContentBlock::text(text)],
        })
    }

    #[tokio::test]
    async fn vcr_records_and_replays_offline_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let cassette = dir.path().join("vcr.json");
        let mock = Arc::new(MockClient::with_script(vec![
            MockReply::Text {
                text: "recorded-hello".into(),
            },
            MockReply::ToolCall {
                name: "echo".into(),
                args: serde_json::json!({"x": 42}),
            },
        ]));

        // 1. Record 模式写入磁盘磁带
        let recorder = VcrClient::wrap(mock, &cassette, VcrMode::Record).unwrap();
        let req1 = ChatRequest {
            model: "mock/test".into(),
            messages: vec![user_msg("hi 1")],
            ..Default::default()
        };
        let mut s1 = recorder
            .stream(req1.clone(), CancellationToken::new())
            .await
            .unwrap();
        let mut got1 = Vec::new();
        while let Some(ev) = s1.next().await {
            got1.push(ev.unwrap());
        }
        // 修复原因/依据：MockClient 按分片吐出 ContentDelta，需拼接后核对完整输出文本。
        let collected1: String = got1
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ContentDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(collected1, "recorded-hello");

        let req2 = ChatRequest {
            model: "mock/test".into(),
            messages: vec![user_msg("hi 2")],
            ..Default::default()
        };
        let mut s2 = recorder
            .stream(req2.clone(), CancellationToken::new())
            .await
            .unwrap();
        while let Some(ev) = s2.next().await {
            ev.unwrap();
        }
        assert_eq!(recorder.recorded_len(), 2);
        assert!(cassette.exists());

        // 2. 纯 Replay 客户端脱离上游精确回放，未录制输入显式报错
        let replayer = VcrClient::replay_only(&cassette).unwrap();
        let out1 = replayer
            .complete(req1, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out1.text, "recorded-hello");

        let mut rs2 = replayer
            .stream(req2, CancellationToken::new())
            .await
            .unwrap();
        let mut saw_tool = false;
        while let Some(ev) = rs2.next().await {
            if let Ok(ChatEvent::ToolUseStart { name, .. }) = ev
                && name == "echo"
            {
                saw_tool = true;
            }
        }
        assert!(saw_tool);

        let missing = ChatRequest {
            model: "mock/test".into(),
            messages: vec![user_msg("unrecorded")],
            ..Default::default()
        };
        assert!(
            replayer
                .stream(missing, CancellationToken::new())
                .await
                .is_err()
        );
    }
}
