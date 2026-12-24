//! 通知集成 —— Webhook stub(Telegram/Discord/Slack/通用 URL)。

use serde::{Deserialize, Serialize};

/// 通知投递错误。
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    /// webhook HTTP 请求失败(网络层;仅 `webhook` feature)。
    #[cfg(feature = "webhook")]
    #[error("webhook request failed: {0}")]
    Request(#[from] reqwest::Error),
    /// webhook 返回非 2xx 状态码。
    #[error("webhook HTTP {0}")]
    Status(u16),
}

/// 支持的通知渠道(Phase stub 仅记录,不真正投递除非启用 `webhook` feature)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChannel {
    Webhook,
    Telegram,
    Discord,
    Slack,
    System,
}

/// 一条待发送通知。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub channel: NotificationChannel,
    pub title: String,
    pub body: String,
    /// 可选 webhook URL(从 config 注入)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
}

/// Webhook 通知器 stub。
///
/// 默认仅 `tracing::info!` 记录;启用 `integration/webhook` feature
/// 且提供 URL 时会 POST JSON body。
#[derive(Debug, Clone, Default)]
pub struct WebhookNotifier {
    pub default_url: Option<String>,
}

impl WebhookNotifier {
    pub fn new(default_url: Option<String>) -> Self {
        Self { default_url }
    }

    /// 发送通知(best-effort,失败不 panic)。
    pub async fn send(&self, payload: NotificationPayload) -> Result<(), NotifyError> {
        let url = payload
            .webhook_url
            .clone()
            .or_else(|| self.default_url.clone());
        tracing::info!(
            channel = ?payload.channel,
            title = %payload.title,
            has_url = url.is_some(),
            "notifications stub: 记录通知(真实投递留 v2.x)"
        );
        #[cfg(feature = "webhook")]
        if let Some(u) = url {
            if !u.starts_with("http://") && !u.starts_with("https://") {
                return Err(NotifyError::Status(400));
            }
            let body = serde_json::json!({
                "title": payload.title,
                "body": payload.body,
                "source": "zhuye",
            });
            // 修复原因/依据：复用带超时且禁自动重定向的客户端，防连接池泄漏、无限挂起与 302 SSRF。
            static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
            let client = CLIENT.get_or_init(|| {
                reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(5))
                    .timeout(std::time::Duration::from_secs(15))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new())
            });
            let resp = client.post(&u).json(&body).send().await?;
            if !resp.status().is_success() {
                return Err(NotifyError::Status(resp.status().as_u16()));
            }
            return Ok(());
        }
        Ok(())
    }

    /// TUI / CLI 状态摘要。
    pub fn status_line(&self) -> String {
        match &self.default_url {
            Some(u) if !u.is_empty() => format!("notifications: webhook 已配置 ({})", mask_url(u)),
            _ => "notifications: stub(未配置 webhook_url — 见 [notifications] 段)".into(),
        }
    }
}

fn mask_url(url: &str) -> String {
    // review 修复:此前 `&url[..8]` / `&url[len-4..]` 按字节切片,URL 含
    // 非 ASCII(如中文路径)时切在多字节字符中间会 panic;改用 `get`
    // 安全切片,取不到边界时降级为整体掩码。
    if url.len() <= 12 {
        return "***".into();
    }
    let head = url.get(..8).unwrap_or("");
    let tail = url.get(url.len().saturating_sub(4)..).unwrap_or("");
    if head.is_empty() || tail.is_empty() {
        return "***".into();
    }
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_without_url_is_ok() {
        let n = WebhookNotifier::default();
        n.send(NotificationPayload {
            channel: NotificationChannel::Webhook,
            title: "t".into(),
            body: "b".into(),
            webhook_url: None,
        })
        .await
        .unwrap();
    }

    #[test]
    fn status_line_stub() {
        let n = WebhookNotifier::default();
        assert!(n.status_line().contains("stub"));
    }
}
