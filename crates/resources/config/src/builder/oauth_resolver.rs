//! OAuth 与密库引用（`secret://`）凭据运行时解析器。
//!
//! 职责：
//! 1. 解析 `CredentialConfig.api_key` 中的 `secret://<entry_key>` 引用；
//! 2. 对 `auth_mode = "oauth_openai"` / `"oauth_copilot"` 构造带异步锁与文件锁的
//!    [`CredentialAuthResolver`]，在访问令牌过期前自动续期或交换短期会话令牌，
//!    防止刷新令牌并发轮转冲突；
//! 3. 为配额查询展开明文 `api_key`（如 `secret://...`）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use fs2::FileExt;
use parking_lot::Mutex as SyncMutex;
use serde::Deserialize;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};
use zeroize::Zeroize as _;
use zhuye_llm::{AuthRequestProfile, CredentialAuthResolver, LlmError, ResolvedCredentialAuth};
use zhuye_secrets::{OAuthSecretPayload, SecretStore, lock_filename_for, parse_secret_uri};

use crate::schema::CredentialConfig;

const DEFAULT_OPENAI_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const DEFAULT_OPENAI_RESOURCE: &str = "https://api.openai.com/v1";
const OPENAI_REFRESH_MARGIN_SECS: i64 = 180;

const DEFAULT_COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const DEFAULT_COPILOT_API_BASE: &str = "https://api.githubcopilot.com";
const COPILOT_SESSION_MARGIN_SECS: i64 = 120;

const DEAD_REFRESH_CODES: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

static REFRESH_MUTEXES: LazyLock<SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| SyncMutex::new(HashMap::new()));

pub(super) struct UnlockOnDrop(Option<std::fs::File>);

impl Drop for UnlockOnDrop {
    fn drop(&mut self) {
        if let Some(ref f) = self.0 {
            let _ = f.unlock();
        }
    }
}

/// 在阻塞线程池中打开并获取独占文件锁，避免 `flock` 阻塞 Tokio 工作线程。
pub(super) async fn acquire_exclusive_file_lock(lock_path: PathBuf) -> Option<UnlockOnDrop> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        // 修复原因/依据：此前 open/lock 失败仍返回 UnlockOnDrop(None)，导致调用方误以为已持有跨进程互斥锁而并发刷新 OAuth token。
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .ok()?;
        file.lock_exclusive().ok()?;
        Some(UnlockOnDrop(Some(file)))
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn refresh_mutex_for(cache_key: &str) -> Arc<AsyncMutex<()>> {
    let mut map = REFRESH_MUTEXES.lock();
    map.entry(cache_key.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

/// 取用户数据目录下的 `secrets` 根目录（与 `zhuye secrets` CLI 同源）。
pub fn default_secrets_dir() -> PathBuf {
    crate::paths::data_path_or_relative(&["secrets"])
}

/// 把 `CredentialConfig` 拆解为 `(静态 key, 可选动态解析器)`。
pub fn build_client_auth(
    cfg: &CredentialConfig,
) -> (String, Option<Arc<dyn CredentialAuthResolver>>) {
    build_client_auth_in(cfg, default_secrets_dir())
}

pub(crate) fn build_client_auth_in(
    cfg: &CredentialConfig,
    secrets_dir: PathBuf,
) -> (String, Option<Arc<dyn CredentialAuthResolver>>) {
    let mode = cfg.auth_mode.as_deref().map(str::trim);
    let extra_headers: Vec<(String, String)> = cfg
        .extra_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if let Some(secret_key) = parse_secret_uri(&cfg.api_key) {
        let secret_key = secret_key.to_string();
        match mode {
            Some("oauth_openai") => {
                let resolver = Arc::new(OpenAIOAuthResolver::new(
                    secrets_dir,
                    secret_key,
                    extra_headers,
                ));
                return (String::new(), Some(resolver));
            }
            Some("oauth_copilot") => {
                let resolver = Arc::new(CopilotOAuthResolver::new(
                    secrets_dir,
                    secret_key,
                    extra_headers,
                ));
                return (String::new(), Some(resolver));
            }
            Some("oauth_minimax") => {
                let resolver = Arc::new(super::oauth_providers::MiniMaxOAuthResolver::new(
                    secrets_dir,
                    secret_key,
                    extra_headers,
                ));
                return (String::new(), Some(resolver));
            }
            Some("oauth_mimo") => {
                let resolver = Arc::new(super::oauth_providers::MimoOAuthResolver::new(
                    secrets_dir,
                    secret_key,
                    extra_headers,
                ));
                return (String::new(), Some(resolver));
            }
            Some("oauth_cursor") => {
                let resolver = Arc::new(super::oauth_providers::CursorOAuthResolver::new(
                    secrets_dir,
                    secret_key,
                    extra_headers,
                ));
                return (String::new(), Some(resolver));
            }
            _ => {
                let resolver = Arc::new(SecretKeyResolver {
                    secrets_dir,
                    secret_key,
                    extra_headers,
                });
                return (String::new(), Some(resolver));
            }
        }
    }

    (cfg.api_key.clone(), None)
}

/// 为配额追踪器展开 `CredentialConfig.api_key`（支持 `secret://...` 引用）。
pub(crate) fn resolve_quota_api_key(raw: &str) -> String {
    let Some(secret_key) = parse_secret_uri(raw) else {
        return raw.to_string();
    };
    let dir = default_secrets_dir();
    let Ok(store) = SecretStore::open(&dir) else {
        return String::new();
    };
    if let Ok(Some(oauth)) = store.get_oauth(secret_key) {
        return oauth.access_token;
    }
    store.get(secret_key).ok().flatten().unwrap_or_default()
}

/// 从 `SecretStore` 按需读取静态密钥，避免明文长期滞留配置内存结构。
struct SecretKeyResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
}

#[async_trait::async_trait]
impl CredentialAuthResolver for SecretKeyResolver {
    async fn resolve(&self, _force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let token = store
            .get(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取密钥失败: {e}")))?
            .ok_or_else(|| LlmError::InvalidRequest {
                message: format!("未在密钥库找到凭据条目 '{}'", self.secret_key),
            })?;
        Ok(ResolvedCredentialAuth {
            token,
            extra_headers: self.extra_headers.clone(),
            base_url_override: None,
            request_profile: AuthRequestProfile::Standard,
        })
    }
}

/// OpenAI ChatGPT 订阅直连 OAuth 解析与自动续期。
struct OpenAIOAuthResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
    http: reqwest::Client,
}

impl OpenAIOAuthResolver {
    fn new(secrets_dir: PathBuf, secret_key: String, extra_headers: Vec<(String, String)>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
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
        let base_override = payload.endpoints.get("api_base").cloned();
        ResolvedCredentialAuth {
            token: payload.access_token.clone(),
            extra_headers: self.extra_headers.clone(),
            base_url_override: base_override,
            request_profile: AuthRequestProfile::OpenAIChatGptDirect,
        }
    }
}

#[derive(Deserialize)]
struct OpenAITokenReply {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: f64,
}

#[derive(Deserialize)]
struct OpenAITokenErrBody {
    #[serde(default)]
    error: serde_json::Value,
    #[serde(default)]
    error_description: String,
    #[serde(default)]
    code: String,
}

fn is_dead_refresh_error(body: &str) -> Option<String> {
    let parsed: OpenAITokenErrBody = serde_json::from_str(body).ok()?;
    let code = match &parsed.error {
        serde_json::Value::String(s) if !s.is_empty() => s.as_str(),
        serde_json::Value::Object(m) => m.get("code").and_then(|v| v.as_str()).unwrap_or(""),
        _ => parsed.code.as_str(),
    };
    if DEAD_REFRESH_CODES.contains(&code) {
        let detail = if parsed.error_description.is_empty() {
            code.to_string()
        } else {
            parsed.error_description
        };
        return Some(detail);
    }
    None
}

pub(super) fn lock_file_path(secrets_dir: &Path, secret_key: &str) -> PathBuf {
    secrets_dir.join(lock_filename_for(secret_key))
}

#[async_trait::async_trait]
impl CredentialAuthResolver for OpenAIOAuthResolver {
    async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let current = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取 OAuth 凭据失败: {e}")))?
            .ok_or(LlmError::Auth)?;
        let now = chrono::Utc::now().timestamp();
        if !force_refresh && !current.is_expiring_within(OPENAI_REFRESH_MARGIN_SECS, now) {
            return Ok(self.build_auth(&current));
        }

        let lock_key = format!("{}::{}", self.secrets_dir.display(), self.secret_key);
        let async_mutex = refresh_mutex_for(&lock_key);
        let _async_guard = async_mutex.lock().await;

        let lock_path = lock_file_path(&self.secrets_dir, &self.secret_key);
        // 修复原因/依据：获取跨进程文件锁失败时不得继续刷新，防止双进程并发轮转导致 refresh_token 失效。
        let _file_guard = acquire_exclusive_file_lock(lock_path)
            .await
            .ok_or_else(|| {
                LlmError::Internal("获取 OAuth 刷新文件锁失败，已拒绝并发刷新".into())
            })?;

        let reloaded = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("重载 OAuth 凭据失败: {e}")))?
            .unwrap_or(current.clone());
        let now = chrono::Utc::now().timestamp();
        let already_rotated = reloaded.access_token != current.access_token
            && !reloaded.is_expiring_within(OPENAI_REFRESH_MARGIN_SECS, now);
        if (!force_refresh && !reloaded.is_expiring_within(OPENAI_REFRESH_MARGIN_SECS, now))
            || (force_refresh && already_rotated)
        {
            return Ok(self.build_auth(&reloaded));
        }

        let Some(refresh_token) = reloaded.refresh_token.clone().filter(|s| !s.is_empty()) else {
            return Err(LlmError::Auth);
        };
        let token_url = reloaded
            .endpoints
            .get("token_url")
            .map_or(DEFAULT_OPENAI_TOKEN_URL, String::as_str);
        let client_id = reloaded
            .client_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("dynamic_agent_client");

        let resp = self
            .http
            .post(token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh_token.as_str()),
                ("resource", DEFAULT_OPENAI_RESOURCE),
            ])
            .send()
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                // 瞬时网络波动且旧 token 尚未绝对到期，放行当前 token 继续服务。
                if !force_refresh && !reloaded.is_expiring_within(0, now) {
                    return Ok(self.build_auth(&reloaded));
                }
                return Err(LlmError::Provider {
                    status: 503,
                    message: format!("OpenAI OAuth 刷新网络错误: {e}"),
                });
            }
        };

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            if is_dead_refresh_error(&body).is_some() {
                return Err(LlmError::Provider {
                    status: 401,
                    message: "OpenAI 登录已过期或被撤销，请在模型设置重新通过浏览器登录授权".into(),
                });
            }
            if !force_refresh && !reloaded.is_expiring_within(0, now) {
                return Ok(self.build_auth(&reloaded));
            }
            return Err(LlmError::Provider {
                status: status.as_u16(),
                message: format!("OpenAI OAuth 刷新失败: {body}"),
            });
        }

        let tok: OpenAITokenReply =
            serde_json::from_str(&body).map_err(|e| LlmError::Provider {
                status: 502,
                message: format!("OpenAI OAuth 刷新响应解析失败: {e}"),
            })?;
        let mut updated = reloaded;
        updated.access_token = tok.access_token;
        if let Some(rt) = tok.refresh_token.filter(|s| !s.is_empty()) {
            updated.refresh_token = Some(rt);
        }
        if let Some(id_tok) = tok.id_token.filter(|s| !s.is_empty()) {
            updated.id_token = Some(id_tok);
        }
        // 修复原因/依据：防止异常响应中的 NaN/Inf/超大 expires_in 转换或相加溢出。
        if tok.expires_in.is_finite() && tok.expires_in > 0.0 {
            let secs = tok.expires_in.min(i64::MAX as f64) as i64;
            updated.expires_at_unix = Some(chrono::Utc::now().timestamp().saturating_add(secs));
        }
        store
            .set_oauth(&self.secret_key, &updated)
            .map_err(|e| LlmError::Internal(format!("保存刷新后 OAuth 凭据失败: {e}")))?;

        Ok(self.build_auth(&updated))
    }
}

/// GitHub Copilot OAuth 解析：持有长期 GitHub Token，按需交换短期 Copilot Session Token。
struct CopilotOAuthResolver {
    secrets_dir: PathBuf,
    secret_key: String,
    extra_headers: Vec<(String, String)>,
    http: reqwest::Client,
    session_cache: AsyncRwLock<Option<CachedCopilotSession>>,
}

struct CachedCopilotSession {
    token: String,
    expires_at_unix: i64,
    api_base: String,
}

impl Drop for CachedCopilotSession {
    fn drop(&mut self) {
        self.token.zeroize();
        self.api_base.zeroize();
    }
}

#[derive(Deserialize)]
struct CopilotTradeResponse {
    token: String,
    expires_at: i64,
    #[serde(default)]
    endpoints: CopilotTradeEndpoints,
}

#[derive(Default, Deserialize)]
struct CopilotTradeEndpoints {
    #[serde(default)]
    api: String,
}

fn copilot_standard_headers(extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Editor-Version".into(), "vscode/1.140.0".into()),
        ("Editor-Plugin-Version".into(), "copilot-chat/0.68.0".into()),
        ("Copilot-Integration-Id".into(), "vscode-chat".into()),
        ("User-Agent".into(), "GitHubCopilotChat/0.68.0".into()),
        ("X-GitHub-Api-Version".into(), "2026-01-09".into()),
    ];
    headers.extend(extra.iter().cloned());
    headers
}

impl CopilotOAuthResolver {
    fn new(secrets_dir: PathBuf, secret_key: String, extra_headers: Vec<(String, String)>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            secrets_dir,
            secret_key,
            extra_headers,
            http,
            session_cache: AsyncRwLock::new(None),
        }
    }
}

#[async_trait::async_trait]
impl CredentialAuthResolver for CopilotOAuthResolver {
    async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
        let now = chrono::Utc::now().timestamp();
        if !force_refresh {
            let guard = self.session_cache.read().await;
            if let Some(ref s) = *guard {
                if s.expires_at_unix > now.saturating_add(COPILOT_SESSION_MARGIN_SECS) {
                    return Ok(ResolvedCredentialAuth {
                        token: s.token.clone(),
                        extra_headers: copilot_standard_headers(&self.extra_headers),
                        base_url_override: Some(s.api_base.clone()),
                        request_profile: AuthRequestProfile::GitHubCopilot,
                    });
                }
            }
        }

        let lock_key = format!(
            "copilot::{}::{}",
            self.secrets_dir.display(),
            self.secret_key
        );
        let mutex = refresh_mutex_for(&lock_key);
        let _guard = mutex.lock().await;

        let now = chrono::Utc::now().timestamp();
        if !force_refresh {
            let guard = self.session_cache.read().await;
            if let Some(ref s) = *guard {
                if s.expires_at_unix > now.saturating_add(COPILOT_SESSION_MARGIN_SECS) {
                    return Ok(ResolvedCredentialAuth {
                        token: s.token.clone(),
                        extra_headers: copilot_standard_headers(&self.extra_headers),
                        base_url_override: Some(s.api_base.clone()),
                        request_profile: AuthRequestProfile::GitHubCopilot,
                    });
                }
            }
        }

        let store = SecretStore::open(&self.secrets_dir)
            .map_err(|e| LlmError::Internal(format!("打开密钥库失败: {e}")))?;
        let payload = store
            .get_oauth(&self.secret_key)
            .map_err(|e| LlmError::Internal(format!("读取 Copilot 凭据失败: {e}")))?
            .ok_or(LlmError::Auth)?;

        let trade_url = payload
            .endpoints
            .get("token_url")
            .map_or(DEFAULT_COPILOT_TOKEN_URL, String::as_str);
        let fallback_api = payload
            .endpoints
            .get("api_base")
            .map_or(DEFAULT_COPILOT_API_BASE, String::as_str);

        let resp = self
            .http
            .get(trade_url)
            .header("Authorization", format!("token {}", payload.access_token))
            .header("Accept", "application/json")
            .header("Editor-Version", "vscode/1.140.0")
            .header("Editor-Plugin-Version", "copilot-chat/0.68.0")
            .header("Copilot-Integration-Id", "vscode-chat")
            .header("User-Agent", "GitHubCopilotChat/0.68.0")
            .send()
            .await
            .map_err(|e| LlmError::Provider {
                status: 503,
                message: format!("Copilot 会话令牌交换失败: {e}"),
            })?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(LlmError::Provider {
                status: status.as_u16(),
                message: format!("GitHub Copilot 授权无效或账号未开通 Copilot 服务: {body}"),
            });
        }
        if !status.is_success() {
            return Err(LlmError::Provider {
                status: status.as_u16(),
                message: format!("Copilot 会话交换失败: {body}"),
            });
        }
        let traded: CopilotTradeResponse =
            serde_json::from_str(&body).map_err(|e| LlmError::Provider {
                status: 502,
                message: format!("Copilot 会话响应解析失败: {e}"),
            })?;
        let api_base = if traded.endpoints.api.trim().is_empty() {
            fallback_api.to_string()
        } else {
            traded.endpoints.api
        };
        let session = CachedCopilotSession {
            token: traded.token,
            expires_at_unix: traded.expires_at,
            api_base,
        };
        let auth = ResolvedCredentialAuth {
            token: session.token.clone(),
            extra_headers: copilot_standard_headers(&self.extra_headers),
            base_url_override: Some(session.api_base.clone()),
            request_profile: AuthRequestProfile::GitHubCopilot,
        };
        *self.session_cache.write().await = Some(session);
        Ok(auth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zhuye_secrets::{OAuthSecretKind, format_secret_uri};

    #[tokio::test]
    async fn secret_key_resolver_reads_plaintext_from_secret_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        store.set("api/zhipu/u1", "zhipu.secret").unwrap();

        let cfg = CredentialConfig {
            label: "u1".into(),
            api_key: format_secret_uri("api/zhipu/u1"),
            ..Default::default()
        };
        let (static_key, resolver) = build_client_auth_in(&cfg, dir.path().to_path_buf());
        assert!(static_key.is_empty());
        let resolved = resolver.unwrap().resolve(false).await.unwrap();
        assert_eq!(resolved.token, "zhipu.secret");
        assert_eq!(resolved.request_profile, AuthRequestProfile::Standard);
    }

    #[tokio::test]
    async fn openai_oauth_resolver_auto_refreshes_near_expiry_and_persists() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "acc-new",
                "refresh_token": "ref-new",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        let mut endpoints = BTreeMap::new();
        endpoints.insert("token_url".into(), format!("{}/oauth/token", server.uri()));
        store
            .set_oauth(
                "oauth/openai/u1",
                &OAuthSecretPayload {
                    kind: OAuthSecretKind::OpenAIChatGpt,
                    access_token: "acc-old".into(),
                    refresh_token: Some("ref-old".into()),
                    id_token: None,
                    expires_at_unix: Some(chrono::Utc::now().timestamp() + 30),
                    client_id: Some("dyn_c1".into()),
                    host_id: None,
                    account_id: None,
                    label: Some("u@example.com".into()),
                    plan: None,
                    scopes: vec![],
                    endpoints,
                    extra: BTreeMap::new(),
                },
            )
            .unwrap();

        let cfg = CredentialConfig {
            label: "u@example.com".into(),
            api_key: format_secret_uri("oauth/openai/u1"),
            auth_mode: Some("oauth_openai".into()),
            ..Default::default()
        };
        let (_, resolver) = build_client_auth_in(&cfg, dir.path().to_path_buf());
        let resolver = resolver.unwrap();
        let first = resolver.resolve(false).await.unwrap();
        assert_eq!(first.token, "acc-new");
        assert_eq!(
            first.request_profile,
            AuthRequestProfile::OpenAIChatGptDirect
        );

        // 刷新后写回 SecretStore，第二次解析直接命中缓存不再请求远端。
        let persisted = store.get_oauth("oauth/openai/u1").unwrap().unwrap();
        assert_eq!(persisted.access_token, "acc-new");
        assert_eq!(persisted.refresh_token.as_deref(), Some("ref-new"));
        let second = resolver.resolve(false).await.unwrap();
        assert_eq!(second.token, "acc-new");
    }

    #[tokio::test]
    async fn copilot_oauth_resolver_trades_session_token_and_caches() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .and(header("Authorization", "token gh-long-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token": "cp-session-1",
                "expires_at": chrono::Utc::now().timestamp() + 1800,
                "endpoints": { "api": "https://api.enterprise.example" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            "token_url".into(),
            format!("{}/copilot_internal/v2/token", server.uri()),
        );
        store
            .set_oauth(
                "oauth/copilot/octocat",
                &OAuthSecretPayload {
                    kind: OAuthSecretKind::GitHubCopilot,
                    access_token: "gh-long-token".into(),
                    refresh_token: None,
                    id_token: None,
                    expires_at_unix: None,
                    client_id: None,
                    host_id: None,
                    account_id: Some("octocat".into()),
                    label: Some("octocat".into()),
                    plan: None,
                    scopes: vec![],
                    endpoints,
                    extra: BTreeMap::new(),
                },
            )
            .unwrap();

        let cfg = CredentialConfig {
            label: "octocat".into(),
            api_key: format_secret_uri("oauth/copilot/octocat"),
            auth_mode: Some("oauth_copilot".into()),
            ..Default::default()
        };
        let (_, resolver) = build_client_auth_in(&cfg, dir.path().to_path_buf());
        let resolver = resolver.unwrap();
        let res = resolver.resolve(false).await.unwrap();
        assert_eq!(res.token, "cp-session-1");
        assert_eq!(
            res.base_url_override.as_deref(),
            Some("https://api.enterprise.example")
        );
        assert_eq!(res.request_profile, AuthRequestProfile::GitHubCopilot);
        assert!(res.extra_headers.iter().any(|(k, _)| k == "Editor-Version"));

        // 命中内存短期缓存，expect(1) 断言不会重复请求。
        let res2 = resolver.resolve(false).await.unwrap();
        assert_eq!(res2.token, "cp-session-1");
    }
}
