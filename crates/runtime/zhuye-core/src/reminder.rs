//! 统一的系统提醒信封与 `<system-reminder>` 消息构造原语。
//!
//! 将原位于 `misc/f63.rs` 的 [`SystemReminderEnvelope`] 与引擎内多处重复手写的
//! `<system-reminder>` 拼接逻辑收敛于单一模块：
//! - 对普通正文提供幂等包裹 [`wrap`] 与对话消息构造 [`chat_message`]（避免双重标签）；
//! - 对带结构化分类与属性通知提供 XML 转义安全的 [`SystemReminderEnvelope::render`]。

use serde::{Deserialize, Serialize};
use zhuye_llm::{ChatMessage, UserContent};
use zhuye_protocol::ContentBlock as ProtocolContentBlock;

/// 幂等将正文包裹为标准 `<system-reminder>\n...\n</system-reminder>`。
///
/// 若 `content` 经裁剪后已以 `<system-reminder>` 开头，直接规范返回，避免双重嵌套；
/// 若为空串则返回空串。
pub fn wrap(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("<system-reminder>") {
        trimmed.to_string()
    } else {
        format!("<system-reminder>\n{trimmed}\n</system-reminder>")
    }
}

/// 紧凑单行包裹（`<system-reminder>{text}</system-reminder>`），
/// 供转向队列 `Attachment` 等沿用行内格式契约的场景使用。
pub fn wrap_inline(content: &str) -> String {
    if content.trim_start().starts_with("<system-reminder>") {
        content.to_string()
    } else {
        format!("<system-reminder>{content}</system-reminder>")
    }
}

/// 构造供 LLM 上下文尾部追加的 User `<system-reminder>` 消息（append-only，前缀缓存友好）。
pub fn chat_message(content: &str) -> ChatMessage {
    ChatMessage::User(UserContent {
        blocks: vec![zhuye_llm::ContentBlock::Text {
            text: wrap(content),
        }],
    })
}

/// 构造协议层的文本内容块 `<system-reminder>`（用于同时落盘与回灌）。
pub fn protocol_block(content: &str) -> ProtocolContentBlock {
    ProtocolContentBlock::Text {
        text: wrap(content),
    }
}

/// 判断给定文本是否已属于 `<system-reminder>` 提醒块。
pub fn is_reminder_text(text: &str) -> bool {
    text.trim_start().starts_with("<system-reminder>")
}

/// 结构化系统提醒信封（带 XML 语义类型与属性转义）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemReminderEnvelope {
    /// 提醒类型（`budget` / `deadline` / `hook` / `safety` 等）。
    pub kind: String,
    /// 正文内容。
    pub content: String,
}

impl SystemReminderEnvelope {
    /// 构造带类型标签的系统提醒信封。
    pub fn new(kind: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            content: content.into(),
        }
    }

    /// 渲染成带 XML 属性与转义的 `<system-reminder kind="...">...</system-reminder>`。
    pub fn render(&self) -> String {
        format!(
            "<system-reminder kind=\"{}\">{}</system-reminder>",
            escape_xml(&self.kind),
            escape_xml(&self.content)
        )
    }

    /// 以非结构化 `<system-reminder>\n...\n</system-reminder>` 形式构造成可追加消息。
    pub fn into_chat_message(self) -> ChatMessage {
        chat_message(&self.content)
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_is_idempotent_and_ignores_empty() {
        assert_eq!(wrap("   "), "");
        assert_eq!(
            wrap("hello"),
            "<system-reminder>\nhello\n</system-reminder>"
        );
        assert_eq!(
            wrap("<system-reminder>\nhello\n</system-reminder>"),
            "<system-reminder>\nhello\n</system-reminder>"
        );
    }

    #[test]
    fn envelope_escapes_xml_specials() {
        let env = SystemReminderEnvelope::new("safety\"a", "<tag>&\"x\"");
        let rendered = env.render();
        assert!(rendered.contains("kind=\"safety&quot;a\""));
        assert!(rendered.contains("&lt;tag&gt;&amp;&quot;x&quot;"));
    }
}
