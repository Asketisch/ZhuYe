//! MiniMax Code / 小米 MiMo / Cursor OAuth 与会话运行时解析器。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use zhuye_llm::{AuthRequestProfile, CredentialAuthResolver, LlmError, ResolvedCredentialAuth};
use zhuye_secrets::{OAuthSecretPayload, SecretStore};

use super::oauth_resolver::{acquire_exclusive_file_lock, lock_file_path, refresh_mutex_for};

const MINIMAX_CLIENT_ID: &str = "mcode-public";
const MINIMAX_SCOPE: &str = "agent.default";
const MINIMAX_AUDIENCE: &str = "agent-backend";
const MINIMAX_REFRESH_MARGIN_SECS: i64 = 600;

const MIMO_USER_AGENT: &str = "miNative PC/Normal Windows_NT/10.0.26100 SDKV/1.0.0 DEVT/PC DEVS/Windows APP/miaccount_desktop APPV/0.1.0";
const MIMO_APP_VERSION: &str = "26.929.292248";
const MIMO_REFRESH_MARGIN_SECS: i64 = 600;
const MIMO_SESSION_TTL_SECS: i64 = 24 * 3600;

/// MiniMax Code（Mavis）OAuth2 自动续期与请求头注入。
pub(super) struct MiniMaxOAuthResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
    session_id: String,
    http: reqwest::Client,
}

impl MiniMaxOAuthResolver {
    pub(super) fn new(
        secrets_dir: PathBuf,
        secret_key: String,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let session_id = format!(
            "mavis-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        Self {
            secrets_dir,
            secret_key,
            extra_headers,
            session_id,
            http,
        }
    }

    fn build_auth(&self, payload: &OAuthSecretPayload) -> ResolvedCredentialAuth {
        let tz_secs = chrono::Local::now().offset().local_minus_utc();
        let mut headers = self.extra_headers.clone();
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("X-Mavis-Session-Id"))
        {
            headers.push(("X-Mavis-Session-Id".into(), self.session_id.clone()));
        }
        headers.push(("X-Mavis-Timezone-Offset".into(), tz_secs.to_string()));
        ResolvedCredentialAuth {
            token: payload.access_token.clone(),
            extra_headers: headers,
            base_url_override: payload.endpoints.get("api_base").cloned(),
            request_profile: AuthRequestProfile::MiniMaxCode,
        }
    }
}

#[derive(Deserialize)]
struct MiniMaxTokenReply {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: f64,
}

#[async_trait::async_trait]
impl CredentialAuthResolver for MiniMaxOAuthResolver {
    async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let current = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取 MiniMax OAuth 凭据失败: {e}")))?
            .ok_or_else(|| LlmError::InvalidRequest {
                message: format!("未找到 MiniMax OAuth 凭据 '{}'", self.secret_key),
            })?;

        let now = chrono::Utc::now().timestamp();
        if !force_refresh && !current.is_expiring_within(MINIMAX_REFRESH_MARGIN_SECS, now) {
            return Ok(self.build_auth(&current));
        }

        let mutex = refresh_mutex_for(&format!(
            "{}:{}",
            self.secrets_dir.display(),
            self.secret_key
        ));
        let _async_guard = mutex.lock().await;

        // 修复原因/依据：获取跨进程文件锁失败时不得继续刷新，避免并发轮转失效。
        let _flock =
            acquire_exclusive_file_lock(lock_file_path(&self.secrets_dir, &self.secret_key))
                .await
                .ok_or_else(|| {
                    LlmError::Internal("获取 MiniMax OAuth 刷新文件锁失败，已拒绝并发刷新".into())
                })?;

        let reloaded = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("重载 MiniMax OAuth 凭据失败: {e}")))?
            .ok_or(LlmError::Auth)?;
        let now = chrono::Utc::now().timestamp();
        if !force_refresh && !reloaded.is_expiring_within(MINIMAX_REFRESH_MARGIN_SECS, now) {
            return Ok(self.build_auth(&reloaded));
        }
        if force_refresh && reloaded.access_token != current.access_token {
            return Ok(self.build_auth(&reloaded));
        }

        let refresh_token = reloaded
            .refresh_token
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| LlmError::Provider {
                status: 401,
                message: "MiniMax OAuth 缺少 refresh_token，请在模型设置重新授权".into(),
            })?;
        let token_url = reloaded
            .endpoints
            .get("token_url")
            .map_or("https://account.minimax.cn/oauth2/token", String::as_str);

        let resp = self
            .http
            .post(token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", MINIMAX_CLIENT_ID),
                ("scope", MINIMAX_SCOPE),
                ("audience", MINIMAX_AUDIENCE),
            ])
            .send()
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                if !force_refresh && !reloaded.is_expiring_within(0, now) {
                    return Ok(self.build_auth(&reloaded));
                }
                return Err(LlmError::Provider {
                    status: 503,
                    message: format!("MiniMax OAuth 刷新网络错误: {e}"),
                });
            }
        };

        let status = resp.status();
        if status.is_redirection() {
            return Err(LlmError::Provider {
                status: 502,
                message: "MiniMax 登录域名发生跨区重定向（请确认国内/海外站区或代理设置）".into(),
            });
        }
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            if status.as_u16() == 400 && body.contains("invalid_grant") {
                return Err(LlmError::Provider {
                    status: 401,
                    message: "MiniMax 登录已过期，请在模型设置重新扫码授权".into(),
                });
            }
            if !force_refresh && !reloaded.is_expiring_within(0, now) {
                return Ok(self.build_auth(&reloaded));
            }
            return Err(LlmError::Provider {
                status: status.as_u16(),
                message: format!("MiniMax OAuth 刷新失败: {body}"),
            });
        }

        let parsed: MiniMaxTokenReply =
            serde_json::from_str(&body).map_err(|e| LlmError::Provider {
                status: 502,
                message: format!("MiniMax OAuth 刷新响应解析失败: {e}"),
            })?;
        let mut updated = reloaded;
        updated.access_token = parsed.access_token;
        if let Some(rt) = parsed.refresh_token.filter(|s| !s.is_empty()) {
            updated.refresh_token = Some(rt);
        }
        // 修复原因/依据：防止异常响应中的 NaN/Inf/超大 expires_in 转换或相加溢出。
        if parsed.expires_in.is_finite() && parsed.expires_in > 0.0 {
            let secs = parsed.expires_in.min(i64::MAX as f64) as i64;
            updated.expires_at_unix = Some(chrono::Utc::now().timestamp().saturating_add(secs));
        }
        store
            .set_oauth(&self.secret_key, &updated)
            .map_err(|e| LlmError::Internal(format!("保存 MiniMax 刷新凭据失败: {e}")))?;

        Ok(self.build_auth(&updated))
    }
}

/// 小米 MiMo 客户端 Cookie 会话解析与自动重签。
pub(super) struct MimoOAuthResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct MimoRefreshCreds {
    #[serde(rename = "userId")]
    user_id: String,
    #[serde(default, rename = "cUserId")]
    c_user_id: String,
    #[serde(rename = "passToken")]
    pass_token: String,
    #[serde(default, rename = "deviceId")]
    device_id: String,
    base: String,
}

impl MimoOAuthResolver {
    pub(super) fn new(
        secrets_dir: PathBuf,
        secret_key: String,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            secrets_dir,
            secret_key,
            extra_headers,
            http,
        }
    }

    fn build_auth(&self, payload: &OAuthSecretPayload) -> ResolvedCredentialAuth {
        let mut headers = self.extra_headers.clone();
        headers.push(("Cookie".into(), payload.access_token.clone()));
        headers.push(("User-Agent".into(), MIMO_USER_AGENT.into()));
        headers.push(("X-Client-Version".into(), MIMO_APP_VERSION.into()));
        ResolvedCredentialAuth {
            token: String::new(),
            extra_headers: headers,
            base_url_override: payload.endpoints.get("api_base").cloned(),
            request_profile: AuthRequestProfile::XiaomiMimoApp,
        }
    }

    async fn renew_cookies(&self, creds: &MimoRefreshCreds) -> Result<String, LlmError> {
        let base = creds.base.trim_end_matches('/');
        let mut cookies: BTreeMap<String, String> = BTreeMap::new();
        let mut acct_cookies: BTreeMap<String, String> = BTreeMap::new();
        acct_cookies.insert("userId".into(), creds.user_id.clone());
        acct_cookies.insert("passToken".into(), creds.pass_token.clone());
        if !creds.c_user_id.is_empty() {
            acct_cookies.insert("cUserId".into(), creds.c_user_id.clone());
        }
        if !creds.device_id.is_empty() {
            acct_cookies.insert("deviceId".into(), creds.device_id.clone());
        }
        acct_cookies.insert("pass_ua".into(), "pc".into());
        acct_cookies.insert("uLocale".into(), "zh_CN".into());

        let base_host = url::Url::parse(base)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();

        let mut url = format!("{base}/user/xiaomi/me");
        for _hop in 0..=10 {
            let parsed = url::Url::parse(&url).map_err(|e| LlmError::Provider {
                status: 502,
                message: format!("MiMo 会话 URL 无效: {e}"),
            })?;
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            let cookie_str = if host == "account.xiaomi.com" {
                acct_cookies
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            } else {
                cookies
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            let mut req = self
                .http
                .get(url.clone())
                .header("User-Agent", MIMO_USER_AGENT)
                .header("X-Client-Version", MIMO_APP_VERSION);
            if !cookie_str.is_empty() {
                req = req.header("Cookie", cookie_str);
            }
            let resp = req.send().await.map_err(|e| LlmError::Provider {
                status: 503,
                message: format!("小米 MiMo 续签失败: {e}"),
            })?;
            let target_map = if host == "account.xiaomi.com" {
                &mut acct_cookies
            } else {
                &mut cookies
            };
            for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(s) = val.to_str()
                    && let Some(pair) = s.split(';').next()
                    && let Some((k, v)) = pair.split_once('=')
                {
                    let name = k.trim();
                    if !name.is_empty() {
                        target_map.insert(name.into(), v.trim().into());
                    }
                }
            }
            let status = resp.status();
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if status.is_redirection()
                && let Some(loc_str) = loc
            {
                let mut next = parsed.join(&loc_str).map_err(|e| LlmError::Provider {
                    status: 502,
                    message: format!("MiMo 跳转地址无效: {e}"),
                })?;
                let next_host = next.host_str().unwrap_or("").to_ascii_lowercase();
                if next.scheme() == "http" && next_host == base_host {
                    let _ = next.set_scheme("https");
                }
                // 修复原因/依据：防止异常响应将携带 Xiaomi 登录 Cookie 的续签请求重定向至不可信第三方或明文 HTTP 主机。
                let trusted_host = (!base_host.is_empty() && next_host == base_host)
                    || next_host == "account.xiaomi.com"
                    || next_host.ends_with(".xiaomi.com")
                    || next_host.ends_with(".mi.com");
                if next.scheme() != "https" || !trusted_host {
                    return Err(LlmError::Provider {
                        status: 502,
                        message: format!("MiMo 续签拒绝跳转到非可信地址: {next}"),
                    });
                }
                url = next.into();
                continue;
            }
            if host == "account.xiaomi.com" || status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(LlmError::Provider {
                    status: 401,
                    message: "小米账号登录已失效，请在模型设置重新扫码授权".into(),
                });
            }
            if !status.is_success() || cookies.is_empty() {
                return Err(LlmError::Provider {
                    status: status.as_u16(),
                    message: format!("小米 MiMo 会话续签返回异常 HTTP {}", status.as_u16()),
                });
            }
            let header_val = cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Ok(header_val);
        }
        Err(LlmError::Provider {
            status: 502,
            message: "小米 MiMo 会话重签重定向次数过多".into(),
        })
    }
}

#[async_trait::async_trait]
impl CredentialAuthResolver for MimoOAuthResolver {
    async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let current = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取 MiMo 会话失败: {e}")))?
            .ok_or(LlmError::Auth)?;
        let now = chrono::Utc::now().timestamp();
        if !force_refresh
            && !current.access_token.trim().is_empty()
            && !current.is_expiring_within(MIMO_REFRESH_MARGIN_SECS, now)
        {
            return Ok(self.build_auth(&current));
        }

        let mutex = refresh_mutex_for(&format!(
            "{}:{}",
            self.secrets_dir.display(),
            self.secret_key
        ));
        let _guard = mutex.lock().await;
        // 修复原因/依据：复用 zhuye_secrets::lock_filename_for 避免锁文件名冲突或穿越，且锁获取失败时拒绝并发续签。
        let lock_path = lock_file_path(&self.secrets_dir, &self.secret_key);
        let _flock = acquire_exclusive_file_lock(lock_path)
            .await
            .ok_or_else(|| {
                LlmError::Internal("获取 MiMo 会话刷新文件锁失败，已拒绝并发刷新".into())
            })?;
        let reloaded = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("重载 MiMo 会话失败: {e}")))?
            .ok_or(LlmError::Auth)?;
        let now_after_lock = chrono::Utc::now().timestamp();
        if !force_refresh
            && !reloaded.access_token.trim().is_empty()
            && !reloaded.is_expiring_within(MIMO_REFRESH_MARGIN_SECS, now_after_lock)
        {
            return Ok(self.build_auth(&reloaded));
        }
        let raw_creds = reloaded.refresh_token.as_deref().ok_or(LlmError::Auth)?;
        let creds: MimoRefreshCreds =
            serde_json::from_str(raw_creds).map_err(|_| LlmError::Auth)?;
        let fresh_cookies = self.renew_cookies(&creds).await?;

        let mut updated = reloaded;
        updated.access_token = fresh_cookies;
        updated.expires_at_unix = Some(
            chrono::Utc::now()
                .timestamp()
                .saturating_add(MIMO_SESSION_TTL_SECS),
        );
        store
            .set_oauth(&self.secret_key, &updated)
            .map_err(|e| LlmError::Internal(format!("保存 MiMo 续签会话失败: {e}")))?;
        Ok(self.build_auth(&updated))
    }
}

/// Cursor OAuth Token 解析器（校验有效期、注入可选团队头与目标网关地址）。
pub(super) struct CursorOAuthResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
}

impl CursorOAuthResolver {
    pub(super) fn new(
        secrets_dir: PathBuf,
        secret_key: String,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            secrets_dir,
            secret_key,
            extra_headers,
        }
    }
}

#[async_trait::async_trait]
impl CredentialAuthResolver for CursorOAuthResolver {
    async fn resolve(&self, _force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let current = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取 Cursor 凭据失败: {e}")))?
            .ok_or(LlmError::Auth)?;
        let now = chrono::Utc::now().timestamp();
        if current.is_expiring_within(0, now) {
            return Err(LlmError::Provider {
                status: 401,
                message: "Cursor 登录令牌已过期，请在模型设置重新通过浏览器授权".into(),
            });
        }
        let mut headers = self.extra_headers.clone();
        if let Some(team_id) = current
            .extra
            .get("team_id")
            .filter(|s| !s.trim().is_empty())
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-cursor-team-id"))
        {
            headers.push(("x-cursor-team-id".into(), team_id.clone()));
        }
        Ok(ResolvedCredentialAuth {
            token: current.access_token,
            extra_headers: headers,
            base_url_override: current.endpoints.get("api_base").cloned(),
            request_profile: AuthRequestProfile::CursorConnect,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zhuye_secrets::{OAuthSecretKind, format_secret_uri};

    use crate::builder::oauth_resolver::build_client_auth_in;
    use crate::schema::CredentialConfig;

    #[tokio::test]
    async fn minimax_oauth_resolver_auto_refreshes_and_injects_mavis_headers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "mm-acc-new",
                "refresh_token": "mm-ref-new",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        let mut endpoints = BTreeMap::new();
        endpoints.insert("token_url".into(), format!("{}/oauth2/token", server.uri()));
        endpoints.insert(
            "api_base".into(),
            "https://agent.minimax.cn/mavis/api/v1/llm/v1".into(),
        );
        store
            .set_oauth(
                "oauth/minimax/u1",
                &OAuthSecretPayload {
                    kind: OAuthSecretKind::MiniMaxCode,
                    access_token: "mm-acc-old".into(),
                    refresh_token: Some("mm-ref-old".into()),
                    id_token: None,
                    expires_at_unix: Some(chrono::Utc::now().timestamp() + 30),
                    client_id: Some("mcode-public".into()),
                    host_id: None,
                    account_id: Some("u1".into()),
                    label: Some("MiniMax CN".into()),
                    plan: None,
                    scopes: vec![],
                    endpoints,
                    extra: BTreeMap::new(),
                },
            )
            .unwrap();

        let cfg = CredentialConfig {
            label: "MiniMax CN".into(),
            api_key: format_secret_uri("oauth/minimax/u1"),
            auth_mode: Some("oauth_minimax".into()),
            ..Default::default()
        };
        let (_, resolver) = build_client_auth_in(&cfg, dir.path().to_path_buf());
        let res = resolver.unwrap().resolve(false).await.unwrap();
        assert_eq!(res.token, "mm-acc-new");
        assert_eq!(res.request_profile, AuthRequestProfile::MiniMaxCode);
        assert!(
            res.extra_headers
                .iter()
                .any(|(k, _)| k == "X-Mavis-Session-Id")
        );
        let saved = store.get_oauth("oauth/minimax/u1").unwrap().unwrap();
        assert_eq!(saved.refresh_token.as_deref(), Some("mm-ref-new"));
    }

    #[tokio::test]
    async fn cursor_oauth_resolver_rejects_expired_token_and_attaches_team() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        let mut extra = BTreeMap::new();
        extra.insert("team_id".into(), "99".into());
        store
            .set_oauth(
                "oauth/cursor/u1",
                &OAuthSecretPayload {
                    kind: OAuthSecretKind::Cursor,
                    access_token: "cur-acc".into(),
                    refresh_token: None,
                    id_token: None,
                    expires_at_unix: Some(chrono::Utc::now().timestamp() + 3600),
                    client_id: None,
                    host_id: None,
                    account_id: None,
                    label: Some("alice@cursor.com".into()),
                    plan: Some("Pro".into()),
                    scopes: vec![],
                    endpoints: BTreeMap::new(),
                    extra,
                },
            )
            .unwrap();

        let cfg = CredentialConfig {
            label: "alice@cursor.com".into(),
            api_key: format_secret_uri("oauth/cursor/u1"),
            auth_mode: Some("oauth_cursor".into()),
            ..Default::default()
        };
        let (_, resolver) = build_client_auth_in(&cfg, dir.path().to_path_buf());
        let res = resolver.unwrap().resolve(false).await.unwrap();
        assert_eq!(res.token, "cur-acc");
        assert_eq!(res.request_profile, AuthRequestProfile::CursorConnect);
        assert!(
            res.extra_headers
                .iter()
                .any(|(k, v)| k == "x-cursor-team-id" && v == "99")
        );
    }
}
