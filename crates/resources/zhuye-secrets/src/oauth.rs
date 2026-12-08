//! OAuth 结构化凭据加密负载与 `secret://` 引用解析辅助。

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{SecretError, SecretStore};

/// 模型组 `api_key` 字段引用的密库条目 URI 前缀。
pub const SECRET_URI_PREFIX: &str = "secret://";

/// 解析 `secret://<entry_key>` 引用串，返回条目名；非引用串返回 `None`。
pub fn parse_secret_uri(value: &str) -> Option<&str> {
    let rest = value.trim().strip_prefix(SECRET_URI_PREFIX)?;
    if rest.is_empty() { None } else { Some(rest) }
}

/// 将密库条目名拼装为 `secret://<entry_key>` 引用串。
pub fn format_secret_uri(key: &str) -> String {
    format!("{SECRET_URI_PREFIX}{key}")
}

/// 计算指定条目名对应的刷新锁文件名（安全 ASCII，无路径穿越风险）。
pub fn lock_filename_for(entry_key: &str) -> String {
    let digest = Sha256::digest(entry_key.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest.as_slice()[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!(".refresh-{hex}.lock")
}

/// 密库中 OAuth 凭据的类型标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthSecretKind {
    OpenAIChatGpt,
    GitHubCopilot,
    MiniMaxCode,
    XiaomiMimo,
    Cursor,
    GenericOAuth,
}

/// 持久化在 `SecretStore` 内的 OAuth 凭据负载（明文绝不进 `config.toml`）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthSecretPayload {
    pub kind: OAuthSecretKind,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    /// 访问令牌过期 Unix 秒时间戳；`None` 表示需靠端点探测或无固定到期时刻。
    #[serde(default)]
    pub expires_at_unix: Option<i64>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, String>,
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
}

/// 手写 Debug：敏感 Token 全部脱敏，绝不泄入日志。
impl fmt::Debug for OAuthSecretPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthSecretPayload")
            .field("kind", &self.kind)
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at_unix", &self.expires_at_unix)
            .field("client_id", &self.client_id)
            .field("account_id", &self.account_id)
            .field("label", &self.label)
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

impl OAuthSecretPayload {
    /// 判断访问令牌是否已过期或将在 `margin_secs` 秒内过期。
    pub fn is_expiring_within(&self, margin_secs: i64, now_unix: i64) -> bool {
        self.expires_at_unix
            .is_some_and(|exp| exp <= now_unix.saturating_add(margin_secs))
    }
}

impl SecretStore {
    /// 读取并反序列化指定条目的 OAuth 凭据负载。
    pub fn get_oauth(&self, name: &str) -> Result<Option<OAuthSecretPayload>, SecretError> {
        let Some(raw) = self.get(name)? else {
            return Ok(None);
        };
        let payload = serde_json::from_str(&raw)?;
        Ok(Some(payload))
    }

    /// 序列化并加密写入指定条目的 OAuth 凭据负载。
    pub fn set_oauth(&self, name: &str, payload: &OAuthSecretPayload) -> Result<(), SecretError> {
        let raw = serde_json::to_string(payload)?;
        self.set(name, &raw)
    }

    /// 若 `value` 是 `secret://<key>` 引用，则删除对应条目并返回 `true`。
    pub fn delete_secret_ref(&self, value: &str) -> Result<bool, SecretError> {
        let Some(key) = parse_secret_uri(value) else {
            return Ok(false);
        };
        self.delete(key)
    }

    /// 返回密钥库根目录路径（供并发刷新文件锁定位）。
    pub fn store_dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_payload_roundtrip_and_redacted_debug() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        let payload = OAuthSecretPayload {
            kind: OAuthSecretKind::OpenAIChatGpt,
            access_token: "acc-super-secret".into(),
            refresh_token: Some("ref-super-secret".into()),
            id_token: Some("id-super-secret".into()),
            expires_at_unix: Some(1_800_000_000),
            client_id: Some("dyn_1".into()),
            host_id: Some("urn:uuid:1".into()),
            account_id: Some("sub_1".into()),
            label: Some("u@example.com".into()),
            plan: Some("plus".into()),
            scopes: vec!["openid".into()],
            endpoints: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let debug_str = format!("{payload:?}");
        assert!(!debug_str.contains("acc-super-secret"));
        assert!(!debug_str.contains("ref-super-secret"));
        assert!(!debug_str.contains("id-super-secret"));

        store.set_oauth("oauth/openai/1", &payload).unwrap();
        let loaded = store.get_oauth("oauth/openai/1").unwrap().unwrap();
        assert_eq!(loaded, payload);
        assert!(loaded.is_expiring_within(60, 1_799_999_950));
        assert!(!loaded.is_expiring_within(60, 1_799_999_000));
    }

    #[test]
    fn secret_uri_parse_and_delete() {
        assert_eq!(parse_secret_uri("secret://oauth/a"), Some("oauth/a"));
        assert_eq!(parse_secret_uri("secret://"), None);
        assert_eq!(parse_secret_uri("sk-123"), None);

        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        store.set("oauth/a", "val").unwrap();
        assert!(store.delete_secret_ref("secret://oauth/a").unwrap());
        assert!(!store.delete_secret_ref("secret://oauth/a").unwrap());
        assert!(!store.delete_secret_ref("sk-plain").unwrap());
    }

    #[test]
    fn lock_filename_is_deterministic_ascii() {
        let a = lock_filename_for("oauth/openai/user@a");
        let b = lock_filename_for("oauth/openai/user@a");
        let c = lock_filename_for("oauth/openai/user@b");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with(".refresh-"));
        assert!(a.ends_with(".lock"));
        assert!(!a.contains('/'));
    }
}
