//! LLM 双向流量变换管道契约（`LlmTrafficTransform`）与跨 chunk 占位符状态机。
//!
//! 支撑流式双向隐私脱敏、请求观测与受控流量改写插件：
//! 1. [`LlmTrafficTransform::transform_outbound`] —— 请求离机前变换出站文本，
//!    若返回 `Err` 必须触发 **fail-closed** 拦截发送；
//! 2. [`LlmTrafficTransform::new_stream_unmasker`] —— 针对单条流式响应创建
//!    独立的 [`StreamDeltaUnmasker`]，跨 UTF-8 / SSE chunk 边界缓冲并还原占位符；
//! 3. [`LlmTrafficTransform::unmask_tool_args`] —— 在 `ToolExecutionQueue` 派发前
//!    于会话内存中还原工具参数真实值，不落盘 rollout 明文。

use serde::{Deserialize, Serialize};

/// 双向流量变换失败错误（触发 fail-closed 拦截发送）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct TrafficTransformError {
    /// 稳定机器可读错误码（例如 `"privacy_masking_blocked"`）。
    pub code: String,
    /// 人类可读的错误说明。
    pub message: String,
}

impl TrafficTransformError {
    /// 构造带错误码和说明的阻断错误。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 单次出站模型调用的文本与 JSON 载荷视图（与具体 `zhuye-llm` 类型解耦）。
pub struct OutboundTextBatch<'a> {
    /// 会话 ID 字符串（用于会话级确定性占位符查找/映射）。
    pub session_id: &'a str,
    /// 回合 ID 字符串。
    pub turn_id: &'a str,
    /// 本次请求目标模型 spec。
    pub model: &'a str,
    /// 目标 provider 名（若已解析）。
    pub provider: &'a str,
    /// 所有出站文本片段的可变借用（system blocks、user/assistant/tool_result 文本）。
    pub texts: Vec<&'a mut String>,
    /// 历史消息内已存在的 `ToolUse.args` JSON 值引用（供二次防漏脱敏）。
    pub tool_args: Vec<&'a mut serde_json::Value>,
}

/// 单条流式输出通道的跨 chunk 占位符还原器。
///
/// 实现需保证当占位符（如 `{{SECRET_TYPE_xxxx}}`）被 SSE chunk 边界切分时，
/// 暂存不完整的候选前缀直至后续 chunk 拼齐后再决定还原或原样吐出，且正确处理
/// 任意 UTF-8 字符边界。
pub trait StreamDeltaUnmasker: Send {
    /// 推入一段流式文本增量，返回当前可安全发送给下游的已还原前缀。
    fn push_chunk(&mut self, chunk: &str) -> Result<String, TrafficTransformError>;

    /// 流结束时刷新内部残留缓冲。
    fn finish(&mut self) -> Result<String, TrafficTransformError>;
}

/// LLM 双向流量变换管道 trait（通过 `PluginContributions::traffic_transforms` 挂载）。
pub trait LlmTrafficTransform: Send + Sync {
    /// 变换器唯一标识（例如 `"privacy-masking"`）。
    fn transform_id(&self) -> &str;

    /// 出站前对请求文本与历史工具参数执行变换（如脱敏替换）。
    ///
    /// 返回 `Err` 时调用方必须 **fail-closed** 拦截请求，绝不原样发出。
    fn transform_outbound(
        &self,
        batch: &mut OutboundTextBatch<'_>,
    ) -> Result<(), TrafficTransformError>;

    /// 为单条流式增量渠道（assistant 文本 / thinking 等）构造独立有状态还原器。
    fn new_stream_unmasker(&self, session_id: &str) -> Box<dyn StreamDeltaUnmasker>;

    /// 单次非流式整段文本还原辅助入口。
    fn unmask_text(&self, session_id: &str, text: &str) -> Result<String, TrafficTransformError> {
        let mut unmasker = self.new_stream_unmasker(session_id);
        let mut out = unmasker.push_chunk(text)?;
        out.push_str(&unmasker.finish()?);
        Ok(out)
    }

    /// 在 `ToolExecutionQueue` 派发执行前将工具参数里的占位符还原为会话内存真实值。
    fn unmask_tool_args(
        &self,
        session_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, TrafficTransformError>;
}

/// 基于起止定界符（默认 `{{` / `}}`）的跨 chunk 占位符流式缓冲状态机。
///
/// 安全约束：
/// - 若某个 `{{` 后迟迟未见 `}}` 且长度超过 `max_pending_bytes`，则视为普通文本
///   吐出 `{{` 与累积内容，避免流式响应被恶意/意外 `{{` 无限卡住；
/// - 若遇到新的 `{{`，先把旧的未闭合片段吐出，再从新 `{{` 重新缓冲。
#[derive(Debug, Clone)]
pub struct DelimitedPlaceholderBuffer {
    open: &'static str,
    close: &'static str,
    max_pending_bytes: usize,
    pending: String,
}

impl Default for DelimitedPlaceholderBuffer {
    fn default() -> Self {
        Self::new("{{", "}}", 128)
    }
}

impl DelimitedPlaceholderBuffer {
    /// 构造可自定义定界符与最大挂起字节数的缓冲器。
    pub fn new(open: &'static str, close: &'static str, max_pending_bytes: usize) -> Self {
        Self {
            open,
            close,
            max_pending_bytes: max_pending_bytes.max(open.len() + close.len() + 8),
            pending: String::new(),
        }
    }

    /// 推入下一段 UTF-8 增量，经 `resolve` 回调把完整占位符（含定界符）还原为原值。
    pub fn push_with<F>(&mut self, chunk: &str, mut resolve: F) -> String
    where
        F: FnMut(&str) -> Option<String>,
    {
        if chunk.is_empty() {
            return String::new();
        }
        self.pending.push_str(chunk);
        let mut out = String::new();
        loop {
            if self.pending.is_empty() {
                break;
            }
            if self.pending.starts_with(self.open) {
                let search_from = self.open.len();
                if let Some(rel_end) = self.pending[search_from..].find(self.close) {
                    let close_end = search_from + rel_end + self.close.len();
                    let candidate = &self.pending[..close_end];
                    // 若中间又出现了新的起始定界符，说明前一个 `{{` 不是占位符，先把前段吐出。
                    if let Some(nested_open) =
                        candidate[search_from..candidate.len() - self.close.len()].find(self.open)
                    {
                        let flush_end = search_from + nested_open;
                        out.push_str(&self.pending[..flush_end]);
                        self.pending.drain(..flush_end);
                        continue;
                    }
                    if let Some(restored) = resolve(candidate) {
                        out.push_str(&restored);
                    } else {
                        out.push_str(candidate);
                    }
                    self.pending.drain(..close_end);
                    continue;
                }
                // 尚未看到闭合 `}}`：检查是否遇到内嵌新 `{{` 或超过长度预算。
                if let Some(nested_open) = self.pending[search_from..].find(self.open) {
                    let flush_end = search_from + nested_open;
                    out.push_str(&self.pending[..flush_end]);
                    self.pending.drain(..flush_end);
                    continue;
                }
                if self.pending.len() > self.max_pending_bytes {
                    out.push_str(&self.pending);
                    self.pending.clear();
                }
                break;
            }
            if let Some(open_pos) = self.pending.find(self.open) {
                out.push_str(&self.pending[..open_pos]);
                self.pending.drain(..open_pos);
                continue;
            }
            // 检查末尾是否残留 `open` 的真前缀（例如 trailing `'{'`），若是则暂存，其余立即吐出。
            let keep = trailing_prefix_len(&self.pending, self.open);
            let flush_end = self.pending.len() - keep;
            if flush_end > 0 {
                out.push_str(&self.pending[..flush_end]);
                self.pending.drain(..flush_end);
            }
            break;
        }
        out
    }

    /// 刷新流末尾残留内容（不再等待后续 chunk）。
    pub fn finish_with<F>(&mut self, mut resolve: F) -> String
    where
        F: FnMut(&str) -> Option<String>,
    {
        if self.pending.is_empty() {
            return String::new();
        }
        if self.pending.starts_with(self.open)
            && let Some(rel_end) = self.pending[self.open.len()..].find(self.close)
        {
            let close_end = self.open.len() + rel_end + self.close.len();
            let candidate = &self.pending[..close_end];
            let mut out = resolve(candidate).unwrap_or_else(|| candidate.to_string());
            out.push_str(&self.pending[close_end..]);
            self.pending.clear();
            return out;
        }
        std::mem::take(&mut self.pending)
    }
}

fn trailing_prefix_len(text: &str, open: &str) -> usize {
    let bytes = text.as_bytes();
    let open_bytes = open.as_bytes();
    let max_k = bytes.len().min(open_bytes.len().saturating_sub(1));
    for k in (1..=max_k).rev() {
        if bytes[bytes.len() - k..] == open_bytes[..k] {
            return k;
        }
    }
    0
}

/// 递归遍历 JSON 值，对其中的全部字符串叶子应用字符串变换函数。
pub fn map_json_strings_in_place<F>(
    val: &mut serde_json::Value,
    f: &mut F,
) -> Result<(), TrafficTransformError>
where
    F: FnMut(&mut String) -> Result<(), TrafficTransformError>,
{
    match val {
        serde_json::Value::String(s) => f(s),
        serde_json::Value::Array(items) => {
            for item in items {
                map_json_strings_in_place(item, f)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                map_json_strings_in_place(v, f)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn placeholder_split_across_arbitrary_chunks_unmasks_cleanly() {
        let input = "你好 {{API_KEY_a1b2c3}} 世界，以及 {普通括号} 和 {{UNKNOWN_1}} 结尾";
        let resolver = |token: &str| -> Option<String> {
            (token == "{{API_KEY_a1b2c3}}").then(|| "sk-real-secret-value".to_string())
        };
        let mut buf = DelimitedPlaceholderBuffer::default();
        let mut assembled = String::new();
        // 按每 1 个 Unicode 标量值切分，覆盖跨 `{{` / 汉字 / `}}` 的全部边界。
        for ch in input.chars() {
            let mut single = [0u8; 4];
            let s = ch.encode_utf8(&mut single);
            assembled.push_str(&buf.push_with(s, resolver));
        }
        assembled.push_str(&buf.finish_with(resolver));
        assert_eq!(
            assembled,
            "你好 sk-real-secret-value 世界，以及 {普通括号} 和 {{UNKNOWN_1}} 结尾"
        );
    }

    #[test]
    fn unclosed_delimiter_flushes_without_deadlock() {
        let mut buf = DelimitedPlaceholderBuffer::new("{{", "}}", 16);
        let out1 = buf.push_with("prefix {{never_closed_long_text_exceeds_budget", |_| None);
        let out2 = buf.finish_with(|_| None);
        assert_eq!(
            format!("{out1}{out2}"),
            "prefix {{never_closed_long_text_exceeds_budget"
        );
    }

    proptest! {
        #[test]
        fn arbitrary_chunk_splits_preserve_identity(
            text in "[a-zA-Z0-9\\{\\}_ \\u4e00-\\u9fa5]{0,80}",
            split_step in 1usize..9,
        ) {
            let resolver = |token: &str| -> Option<String> {
                (token == "{{K_1}}").then(|| "VAL1".to_string())
            };
            let mut expected = String::new();
            let mut single = DelimitedPlaceholderBuffer::default();
            expected.push_str(&single.push_with(&text, resolver));
            expected.push_str(&single.finish_with(resolver));

            let mut chunked = DelimitedPlaceholderBuffer::default();
            let mut actual = String::new();
            let chars: Vec<char> = text.chars().collect();
            for group in chars.chunks(split_step) {
                let s: String = group.iter().collect();
                actual.push_str(&chunked.push_with(&s, resolver));
            }
            actual.push_str(&chunked.finish_with(resolver));
            prop_assert_eq!(actual, expected);
        }
    }
}
