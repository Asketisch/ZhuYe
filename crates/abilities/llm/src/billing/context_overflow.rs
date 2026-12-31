//! 上下文窗口超限错误分类 —— 从 HTTP 400 / `InvalidRequest` 文本识别「请求过长」。
//!
//! 背景：部分兼容网关或未在静态表/`[context_windows]` 覆盖的模型端点，
//! 实际窗口上限小于客户端估算阈值；切模型后历史原样重发会直接触发 400
//! （例如 Anthropic `prompt is too long`、OpenAI `context_length_exceeded`、
//! 或 MiniMax 风格 `invalid params, 400 (2013)`）。
//!
//! 分类分层：
//! - **强特征**：明确的上下文/token 超限错误短语，直接命中；
//! - **排除项**：额度/余额耗尽与 `response_format` 不支持错误一律返回 `false`，
//!   避免与计费切组或结构化输出降级路径互抢；
//! - **MiniMax `2013` 高水位辅助判定**：`2013` 在 MiniMax 属于通用参数错误码，
//!   仅在估算输入 token 达到高水位时才视作疑似超长，避免低水位真参数错误误触发压缩。

use crate::billing::exhaustion::classify_exhaustion;
use crate::structured_json::is_response_format_unsupported_error;

/// 疑似 MiniMax `2013` 参数错误由上下文超长引起时的最低估算输入 token 水位。
pub const MINIMAX_2013_OVERFLOW_MIN_TOKENS: u32 = 64_000;

/// 明确的上下文窗口 / 输入长度超限特征词（统一按小写匹配）。
const STRONG_OVERFLOW_PATTERNS: &[&str] = &[
    "context_length_exceeded",
    "context length exceeded",
    "context_window_exceeded",
    "context window exceeded",
    "maximum context length",
    "maximum context window",
    "max context length",
    "max_context_length",
    "max_prompt_tokens",
    "prompt is too long",
    "prompt too long",
    "input is too long",
    "input too long",
    "input length exceeds",
    "exceeds the maximum context",
    "exceeds maximum context",
    "exceeds the context window",
    "exceeds context window",
    "exceeds the maximum number of tokens",
    "exceeds model context",
    "too many tokens",
    "token limit exceeded",
    "tokens exceed",
    "request too large",
    "reduce the length of the messages",
    "reduce your prompt",
    "longer than the model",
    "insufficient context window",
    "上下文超",
    "上下文过长",
    "超出上下文",
    "超过最大上下文",
    "输入过长",
    "超出最大输入",
    "超过模型最大",
];

/// 判断 HTTP 400 / `InvalidRequest` 错误文案是否明确表示「上下文超限」。
///
/// 严格排除计费耗尽与 `response_format` 不支持错误。
pub fn is_context_overflow_error(message: &str) -> bool {
    if message.trim().is_empty() {
        return false;
    }
    if classify_exhaustion(400, message).is_some()
        || is_response_format_unsupported_error(message)
    {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    STRONG_OVERFLOW_PATTERNS
        .iter()
        .any(|pat| lower.contains(pat) || message.contains(pat))
}

/// 判断是否为疑似上下文超限导致的请求失败（包含高水位 MiniMax `2013` 兜底）。
pub fn is_context_overflow_or_likely_2013(message: &str, estimated_input_tokens: u32) -> bool {
    if is_context_overflow_error(message) {
        return true;
    }
    if estimated_input_tokens < MINIMAX_2013_OVERFLOW_MIN_TOKENS {
        return false;
    }
    if classify_exhaustion(400, message).is_some()
        || is_response_format_unsupported_error(message)
    {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("2013") && lower.contains("invalid params")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_explicit_overflow_messages() {
        for msg in [
            "This model's maximum context length is 128000 tokens. However, your messages resulted in 158158 tokens.",
            "prompt is too long: 210000 tokens > 200000 maximum",
            "context_length_exceeded: input too long",
            "insufficient context window for request",
            "请求失败：输入过长，超过模型最大上下文限制",
            "reduce the length of the messages or completion",
        ] {
            assert!(is_context_overflow_error(msg), "应识别超限文案: {msg}");
        }
    }

    #[test]
    fn rejects_billing_and_response_format_and_generic_params() {
        for msg in [
            "账户余额不足,请充值后重试",
            "insufficient_quota: exceeded your current quota",
            "response_format json_schema is not supported",
            "invalid max_tokens value",
            "invalid_request_error: invalid params, 400 (2013)",
            "",
        ] {
            assert!(!is_context_overflow_error(msg), "不应误判为明确超限: {msg}");
        }
    }

    #[test]
    fn minimax_2013_requires_high_token_estimate() {
        let msg = "invalid_request_error: invalid params, 400 (2013)";
        assert!(!is_context_overflow_or_likely_2013(msg, 2_000));
        assert!(!is_context_overflow_or_likely_2013(msg, 63_999));
        assert!(is_context_overflow_or_likely_2013(msg, 158_158));
    }
}
