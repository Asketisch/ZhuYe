//! # MCP 协议完整性扩展(F29)
//!
//! 补三块让远程 MCP 服务器真正可用的协议能力:
//!
//! 1. **OAuth 客户端**([`OAuthConfig`] / [`OAuthFlow`])—— 很多远程 MCP
//!    服务器要登录。实现发现 + PKCE + 回环回调 + 刷新令牌的形状。
//! 2. **Elicitation**([`ElicitationRequest`])—— 服务器会主动向用户提问
//!    (「请提供 API 端点」)。请求路由到本机审批 / ask_user。
//! 3. **Sampling**([`SamplingRequest`])—— 服务器请求宿主帮忙调一次模型。
//!    **必须走审批**(服务器不该能免费花用户的 token)。
//!
//! ## 安全约束(三条硬规则)
//!
//! - **Sampling 一律要审批** —— 否则恶意 MCP server 可以无限调用模型烧钱。
//! - **Elicitation 的 `secret` 字段不回显** —— 密码类输入不能进日志/上下文。
//! - **OAuth token 存 secrets 而非 config** —— 与 F08 一致,token 是凭据。
//!
//! ## 为什么 PKCE 是必须的
//!
//! 本地回环回调(`http://127.0.0.1:port/callback`)在同机其它进程可监听。
//! 没有 PKCE,攻击者截获 code 就能换 token。PKCE 的 `code_verifier` 只存在
//! 于发起方内存中,截获 code 也换不到 token。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// OAuth 授权服务器元数据(发现结果)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    /// 可选:动态客户端注册端点。
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    /// 支持的 scopes。
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    /// 是否要求 PKCE(现代服务器应为 true)。
    #[serde(default)]
    pub require_pkce: bool,
}

/// OAuth 客户端配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthConfig {
    /// 客户端 id(动态注册或预置)。
    pub client_id: String,
    /// 客户端密钥(公开客户端通常为空)。
    #[serde(default)]
    pub client_secret: Option<String>,
    /// 请求的 scope。
    #[serde(default)]
    pub scopes: Vec<String>,
    /// 回调端口(`0` = 让系统分配)。
    #[serde(default)]
    pub callback_port: u16,
}

impl OAuthConfig {
    /// 是否公开客户端(无 secret)。
    pub fn is_public_client(&self) -> bool {
        self.client_secret.is_none()
    }

    /// 回调地址。
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.callback_port)
    }

    /// scope 拼成空格分隔串(OAuth 规范)。
    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }
}

/// OAuth 流程阶段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthStage {
    /// 已发现元数据。
    Discovered,
    /// 已生成授权 URL,等用户在浏览器完成授权。
    AwaitingCallback,
    /// 已拿到 code,正在换 token。
    ExchangingCode,
    /// 已拿到 token。
    Authorized,
    /// 失败。
    Failed { reason: String },
}

/// 已获得的令牌。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// 过期时间(UNIX 秒;`None` = 不过期/未知)。
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scope: Option<String>,
    /// 自动换票凭据指纹（URL / client_id / scope / grant_type），用于在配置变更时使旧缓存失效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_hash: Option<String>,
}

impl OAuthToken {
    /// 在 `now` 时刻是否已过期(留 60 秒余量)。
    pub fn is_expired_at(&self, now: u64) -> bool {
        match self.expires_at {
            Some(deadline) => now + 60 >= deadline,
            None => false,
        }
    }

    /// 是否可刷新。
    pub fn can_refresh(&self) -> bool {
        self.refresh_token.is_some()
    }
}

/// PKCE 挑战对。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    /// `code_verifier`(只存内存,永不落盘/进日志)。
    pub verifier: String,
    /// `code_challenge`(S256(verifier))。
    pub challenge: String,
    /// 固定 `"S256"`。
    pub method: String,
}

impl PkceChallenge {
    /// 从 verifier 构造(调用方生成随机 verifier)。
    ///
    /// `hash_fn` 由调用方注入(通常 SHA-256 + base64url);本 crate 不引
    /// 加密依赖。
    pub fn from_verifier<F>(verifier: impl Into<String>, hash_fn: F) -> PkceChallenge
    where
        F: Fn(&str) -> String,
    {
        let verifier = verifier.into();
        let challenge = hash_fn(&verifier);
        PkceChallenge {
            verifier,
            challenge,
            method: "S256".to_string(),
        }
    }

    /// 生成授权 URL 的查询参数。
    pub fn auth_params(&self) -> BTreeMap<String, String> {
        let mut params = BTreeMap::new();
        params.insert("code_challenge".into(), self.challenge.clone());
        params.insert("code_challenge_method".into(), self.method.clone());
        params
    }
}

/// 动态客户端注册请求(CIMD / RFC 7591)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRegistrationRequest {
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    /// `"none"` = 公开客户端。
    pub token_endpoint_auth_method: String,
}

impl ClientRegistrationRequest {
    /// 公开客户端注册(本地 CLI 的标准形态)。
    pub fn public(client_name: impl Into<String>, redirect_uri: impl Into<String>) -> Self {
        ClientRegistrationRequest {
            client_name: client_name.into(),
            redirect_uris: vec![redirect_uri.into()],
            token_endpoint_auth_method: "none".to_string(),
        }
    }
}

// ── Elicitation ──────────────────────────────────────────────────────────

/// 服务器向用户提问的字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationField {
    pub name: String,
    pub description: String,
    /// 是否密码类(**不得回显**)。
    #[serde(default)]
    pub secret: bool,
    /// 是否必填。
    #[serde(default)]
    pub required: bool,
}

/// Elicitation 请求(服务器 → 用户)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    pub request_id: String,
    /// 服务器名(UI 显示"谁在问")。
    pub server: String,
    /// 给用户看的说明。
    pub message: String,
    pub fields: Vec<ElicitationField>,
}

impl ElicitationRequest {
    /// 必填字段列表。
    pub fn required_fields(&self) -> Vec<&ElicitationField> {
        self.fields.iter().filter(|f| f.required).collect()
    }

    /// 是否含密码类字段(UI 应遮罩输入)。
    pub fn has_secret_fields(&self) -> bool {
        self.fields.iter().any(|f| f.secret)
    }

    /// 校验用户提交的答案:必填非空、不含未知字段。
    pub fn validate_answers(
        &self,
        answers: &BTreeMap<String, String>,
    ) -> Result<(), ElicitationError> {
        for field in &self.fields {
            if field.required {
                match answers.get(&field.name) {
                    Some(v) if !v.trim().is_empty() => {}
                    _ => {
                        return Err(ElicitationError::MissingRequired(field.name.clone()));
                    }
                }
            }
        }
        let known: std::collections::HashSet<&str> =
            self.fields.iter().map(|f| f.name.as_str()).collect();
        for key in answers.keys() {
            if !known.contains(key.as_str()) {
                return Err(ElicitationError::UnknownField(key.clone()));
            }
        }
        Ok(())
    }
}

/// Elicitation 错误。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ElicitationError {
    #[error("missing required field: {0}")]
    MissingRequired(String),
    #[error("unknown field in answers: {0}")]
    UnknownField(String),
}

// ── Sampling ─────────────────────────────────────────────────────────────

/// 服务器请求宿主调一次模型。
///
/// **必须走审批** —— 服务器不该能免费花用户的 token。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SamplingRequest {
    pub request_id: String,
    pub server: String,
    /// 请求的提示词(截断后的预览,用于审批 UI)。
    pub prompt_preview: String,
    /// 请求的最大 token 数。
    pub max_tokens: u64,
    /// 服务器声明的用途(便于用户判断)。
    #[serde(default)]
    pub purpose: Option<String>,
}

impl SamplingRequest {
    /// 审批 UI 的一行摘要。
    pub fn approval_summary(&self) -> String {
        let purpose = self.purpose.as_deref().unwrap_or("(未声明用途)");
        format!(
            "{} 请求调用模型:{} · 最多 {} tokens",
            self.server, purpose, self.max_tokens
        )
    }

    /// 该请求是否明显异常(供审批 UI 标红)。
    ///
    /// 判据:请求 token 数异常大(> 32k)或未声明用途。
    pub fn is_suspicious(&self) -> bool {
        self.max_tokens > 32_768 || self.purpose.as_deref().unwrap_or("").trim().is_empty()
    }
}

/// Sampling 裁决(宿主侧)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingDecision {
    /// 允许(调用模型)。
    Allow,
    /// 拒绝(不调用,回错误)。
    Deny,
}

impl SamplingDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            SamplingDecision::Allow => "allow",
            SamplingDecision::Deny => "deny",
        }
    }
}

/// 资源订阅状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSubscription {
    pub uri: String,
    /// 订阅是否仍然有效。
    pub active: bool,
    /// 最近一次收到变更通知的时间。
    #[serde(default)]
    pub last_notified_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_s256(s: &str) -> String {
        // 测试用:确定性伪哈希(不引 sha2)。
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in s.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        format!("{h:016x}")
    }

    #[test]
    fn public_client_has_no_secret() {
        let cfg = OAuthConfig {
            client_id: "abc".into(),
            client_secret: None,
            scopes: vec!["read".into(), "write".into()],
            callback_port: 0,
        };
        assert!(cfg.is_public_client());
        assert_eq!(cfg.redirect_uri(), "http://127.0.0.1:0/callback");
        assert_eq!(cfg.scope_string(), "read write");
    }

    #[test]
    fn confidential_client_has_secret() {
        let cfg = OAuthConfig {
            client_id: "abc".into(),
            client_secret: Some("s".into()),
            scopes: vec![],
            callback_port: 8080,
        };
        assert!(!cfg.is_public_client());
        assert_eq!(cfg.redirect_uri(), "http://127.0.0.1:8080/callback");
    }

    #[test]
    fn pkce_challenge_shape() {
        let pkce = PkceChallenge::from_verifier("my-verifier-123", fake_s256);
        assert_eq!(pkce.method, "S256");
        assert_eq!(pkce.challenge, fake_s256("my-verifier-123"));
        assert_ne!(pkce.challenge, pkce.verifier, "challenge 不能等于 verifier");
        let params = pkce.auth_params();
        assert_eq!(params["code_challenge_method"], "S256");
    }

    #[test]
    fn token_expiry_with_margin() {
        let token = OAuthToken {
            access_token: "at".into(),
            refresh_token: None,
            expires_at: Some(1000),
            scope: None,
            binding_hash: None,
        };
        assert!(!token.is_expired_at(900), "还有 100 秒,不算过期");
        assert!(token.is_expired_at(950), "留 60 秒余量 → 950 已算过期");
        assert!(token.is_expired_at(1000));
    }

    #[test]
    fn token_without_expiry_never_expires() {
        let token = OAuthToken {
            access_token: "at".into(),
            refresh_token: None,
            expires_at: None,
            scope: None,
            binding_hash: None,
        };
        assert!(!token.is_expired_at(u64::MAX / 2));
    }

    #[test]
    fn token_refresh_capability() {
        let with_refresh = OAuthToken {
            access_token: "a".into(),
            refresh_token: Some("r".into()),
            expires_at: None,
            scope: None,
            binding_hash: None,
        };
        assert!(with_refresh.can_refresh());
        let without = OAuthToken {
            access_token: "a".into(),
            refresh_token: None,
            expires_at: None,
            scope: None,
            binding_hash: None,
        };
        assert!(!without.can_refresh());
    }

    #[test]
    fn client_registration_public() {
        let req = ClientRegistrationRequest::public("zhuye", "http://127.0.0.1:0/callback");
        assert_eq!(req.token_endpoint_auth_method, "none");
        assert_eq!(req.redirect_uris.len(), 1);
    }

    #[test]
    fn elicitation_required_fields() {
        let req = ElicitationRequest {
            request_id: "e1".into(),
            server: "api-server".into(),
            message: "请提供凭据".into(),
            fields: vec![
                ElicitationField {
                    name: "endpoint".into(),
                    description: "API 端点".into(),
                    secret: false,
                    required: true,
                },
                ElicitationField {
                    name: "token".into(),
                    description: "访问令牌".into(),
                    secret: true,
                    required: true,
                },
                ElicitationField {
                    name: "note".into(),
                    description: "备注".into(),
                    secret: false,
                    required: false,
                },
            ],
        };
        assert_eq!(req.required_fields().len(), 2);
        assert!(req.has_secret_fields());
    }

    #[test]
    fn elicitation_validate_answers_ok() {
        let req = ElicitationRequest {
            request_id: "e".into(),
            server: "s".into(),
            message: "m".into(),
            fields: vec![ElicitationField {
                name: "x".into(),
                description: "d".into(),
                secret: false,
                required: true,
            }],
        };
        let mut answers = BTreeMap::new();
        answers.insert("x".to_string(), "value".to_string());
        assert!(req.validate_answers(&answers).is_ok());
    }

    #[test]
    fn elicitation_validate_rejects_missing_required() {
        let req = ElicitationRequest {
            request_id: "e".into(),
            server: "s".into(),
            message: "m".into(),
            fields: vec![ElicitationField {
                name: "x".into(),
                description: "d".into(),
                secret: false,
                required: true,
            }],
        };
        let err = req.validate_answers(&BTreeMap::new()).unwrap_err();
        assert_eq!(err, ElicitationError::MissingRequired("x".into()));
    }

    #[test]
    fn elicitation_validate_rejects_blank_required() {
        let req = ElicitationRequest {
            request_id: "e".into(),
            server: "s".into(),
            message: "m".into(),
            fields: vec![ElicitationField {
                name: "x".into(),
                description: "d".into(),
                secret: false,
                required: true,
            }],
        };
        let mut answers = BTreeMap::new();
        answers.insert("x".to_string(), "   ".to_string());
        assert!(req.validate_answers(&answers).is_err(), "空白不算填了");
    }

    #[test]
    fn elicitation_validate_rejects_unknown_field() {
        let req = ElicitationRequest {
            request_id: "e".into(),
            server: "s".into(),
            message: "m".into(),
            fields: vec![],
        };
        let mut answers = BTreeMap::new();
        answers.insert("ghost".to_string(), "v".to_string());
        assert_eq!(
            req.validate_answers(&answers).unwrap_err(),
            ElicitationError::UnknownField("ghost".into())
        );
    }

    #[test]
    fn sampling_summary_and_suspicion() {
        let normal = SamplingRequest {
            request_id: "s1".into(),
            server: "helper".into(),
            prompt_preview: "summarize".into(),
            max_tokens: 1000,
            purpose: Some("summarize a file".into()),
        };
        assert!(!normal.is_suspicious());
        assert!(normal.approval_summary().contains("helper"));

        let huge = SamplingRequest {
            max_tokens: 100_000,
            ..normal.clone()
        };
        assert!(huge.is_suspicious(), "超大 token 请求应标红");

        let no_purpose = SamplingRequest {
            purpose: None,
            ..normal
        };
        assert!(no_purpose.is_suspicious(), "未声明用途应标红");
    }

    #[test]
    fn sampling_decision_labels() {
        assert_eq!(SamplingDecision::Allow.as_str(), "allow");
        assert_eq!(SamplingDecision::Deny.as_str(), "deny");
    }

    #[test]
    fn oauth_metadata_serializes() {
        let m = OAuthMetadata {
            authorization_endpoint: "https://x/auth".into(),
            token_endpoint: "https://x/token".into(),
            registration_endpoint: Some("https://x/register".into()),
            scopes_supported: vec!["read".into()],
            require_pkce: true,
        };
        let json = serde_json::to_string(&m).expect("serialize");
        let back: OAuthMetadata = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, m);
    }

    #[test]
    fn resource_subscription() {
        let sub = ResourceSubscription {
            uri: "file:///x".into(),
            active: true,
            last_notified_at: Some(100),
        };
        let json = serde_json::to_string(&sub).expect("serialize");
        let back: ResourceSubscription = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, sub);
    }
}

// ── 客户端侧运行时:发现 + 换 token ─────────────────────────────────────

use crate::McpError;

/// MCP 客户端关心的 OAuth 端点(受保护资源元数据 + 授权服务器元数据)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthEndpoints {
    /// 受保护资源元数据 URL(RFC 9728)。
    pub resource_metadata_url: Option<String>,
    /// 授权端点(授权码流程由宿主完成)。
    pub authorization_url: Option<String>,
    /// token 端点。
    pub token_url: Option<String>,
    /// 动态客户端注册端点。
    pub registration_url: Option<String>,
    /// 授权服务器 issuer。
    pub issuer: Option<String>,
    /// 服务端声明支持的 scope。
    pub scopes_supported: Vec<String>,
}

impl OAuthEndpoints {
    /// 面向宿主的可读摘要(出现在失败事件里,宿主据此完成授权)。
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(url) = &self.authorization_url {
            parts.push(format!("授权端点={url}"));
        }
        if let Some(url) = &self.token_url {
            parts.push(format!("token 端点={url}"));
        }
        if let Some(url) = &self.resource_metadata_url {
            parts.push(format!("受保护资源元数据={url}"));
        }
        if !self.scopes_supported.is_empty() {
            parts.push(format!("scope={}", self.scopes_supported.join(",")));
        }
        if parts.is_empty() {
            "服务端未提供可发现的端点".to_string()
        } else {
            parts.join("；")
        }
    }
}

/// 从 `WWW-Authenticate: Bearer resource_metadata="..."` 里取元数据 URL。
pub fn parse_resource_metadata_url(header: &str) -> Option<String> {
    let lowered = header.to_ascii_lowercase();
    if !lowered.contains("bearer") {
        return None;
    }
    let marker = "resource_metadata=";
    let start = lowered.find(marker)? + marker.len();
    let rest = &header[start..];
    let value = rest.trim_start();
    let value = value.strip_prefix('"').unwrap_or(value);
    let end = value.find('"').unwrap_or(value.len());
    let url = value[..end].trim();
    (!url.is_empty()).then(|| url.to_string())
}

/// 受保护资源元数据(RFC 9728)。
#[derive(Debug, Clone, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

/// 授权服务器元数据(RFC 8414)。
#[derive(Debug, Clone, Deserialize)]
struct AuthorizationServerMetadata {
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    registration_endpoint: Option<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

/// 取受保护资源元数据(默认 well-known 路径;也接受显式 URL)。
/// 校验 OAuth 外部端点 URL（含 DNS 解析与私网/元数据拦截），并构造绑定解析 IP、禁用代理与重定向的客户端。
async fn validated_pinned_client(url: &str) -> Result<(reqwest::Url, reqwest::Client), McpError> {
    let (parsed, addrs) = crate::client::transport::validate_mcp_http_url_resolved(url).await?;
    let client = crate::client::transport::build_mcp_http_client(parsed.host_str(), &addrs)?;
    Ok((parsed, client))
}

fn truncate_error_body(body: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut chars = body.chars();
    let head: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…(truncated)")
    } else {
        head
    }
}

pub async fn discover_protected_resource(
    _http: &reqwest::Client,
    resource_url: &str,
    explicit_metadata_url: Option<&str>,
) -> Result<OAuthEndpoints, McpError> {
    let metadata_url = match explicit_metadata_url {
        Some(url) => url.to_string(),
        None => {
            let base = resource_url.trim_end_matches('/');
            // RFC 9728:路径插入式 —— <origin>/.well-known/oauth-protected-resource<path>
            let (origin, path) = split_origin_path(base);
            format!("{origin}/.well-known/oauth-protected-resource{path}")
        }
    };
    // 修复原因/依据：发现阶段 URL 来自外部 WWW-Authenticate 头或远端 JSON，必须经 DNS 解析校验 +
    // IP pinning + no_proxy + 禁用重定向，阻断 DNS rebinding 与代理绕过 SSRF。
    let (_parsed, pinned_http) = validated_pinned_client(&metadata_url).await?;
    let response = pinned_http
        .get(&metadata_url)
        .send()
        .await
        .map_err(|error| {
            McpError::Initialize(format!("取受保护资源元数据失败({metadata_url}): {error}"))
        })?;
    if !response.status().is_success() {
        return Err(McpError::Initialize(format!(
            "受保护资源元数据不可用({metadata_url}): HTTP {}",
            response.status()
        )));
    }
    let metadata: ProtectedResourceMetadata = response
        .json()
        .await
        .map_err(|error| McpError::Initialize(format!("受保护资源元数据解析失败: {error}")))?;
    let mut endpoints = OAuthEndpoints {
        resource_metadata_url: Some(metadata_url),
        scopes_supported: metadata.scopes_supported,
        ..OAuthEndpoints::default()
    };
    // 授权服务器元数据:优先用 authorization_servers[0]。
    if let Some(issuer) = metadata.authorization_servers.first() {
        let discovered = discover_authorization_server(&pinned_http, issuer).await?;
        endpoints.authorization_url = discovered.authorization_url;
        endpoints.token_url = discovered.token_url;
        endpoints.registration_url = discovered.registration_url;
        endpoints.issuer = discovered.issuer.or_else(|| Some(issuer.clone()));
        if endpoints.scopes_supported.is_empty() {
            endpoints.scopes_supported = discovered.scopes_supported;
        }
    }
    Ok(endpoints)
}

/// 取授权服务器元数据(RFC 8414)。
pub async fn discover_authorization_server(
    _http: &reqwest::Client,
    issuer: &str,
) -> Result<OAuthEndpoints, McpError> {
    let base = issuer.trim_end_matches('/');
    let _ = crate::client::transport::validate_mcp_http_url(base)?;
    let (origin, path) = split_origin_path(base);
    let candidates = [
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
        format!("{base}/.well-known/oauth-authorization-server"),
    ];
    let mut last_error = String::new();
    for candidate in candidates {
        let (_parsed, pinned_http) = match validated_pinned_client(&candidate).await {
            Ok(pair) => pair,
            Err(e) => {
                last_error = e.to_string();
                continue;
            }
        };
        let response = match pinned_http.get(&candidate).send().await {
            Ok(response) => response,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        if !response.status().is_success() {
            last_error = format!("HTTP {}", response.status());
            continue;
        }
        let metadata: AuthorizationServerMetadata = match response.json().await {
            Ok(metadata) => metadata,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        if let Some(ref u) = metadata.authorization_endpoint {
            let _ = crate::client::transport::validate_mcp_http_url_resolved(u).await?;
        }
        if let Some(ref u) = metadata.token_endpoint {
            let _ = crate::client::transport::validate_mcp_http_url_resolved(u).await?;
        }
        if let Some(ref u) = metadata.registration_endpoint {
            let _ = crate::client::transport::validate_mcp_http_url_resolved(u).await?;
        }
        return Ok(OAuthEndpoints {
            resource_metadata_url: None,
            authorization_url: metadata.authorization_endpoint,
            token_url: metadata.token_endpoint,
            registration_url: metadata.registration_endpoint,
            issuer: metadata.issuer.or_else(|| Some(base.to_string())),
            scopes_supported: metadata.scopes_supported,
        });
    }
    Err(McpError::Initialize(format!(
        "授权服务器元数据不可用({base}): {last_error}"
    )))
}

/// 极简 urlencoded 转义(键值都是 ASCII 配置值)。
fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 拆出 origin 与 path(`https://h/p` → (`https://h`, `/p`))。
fn split_origin_path(url: &str) -> (String, String) {
    match url.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('/') {
            Some((host, path)) => (format!("{scheme}://{host}"), format!("/{path}")),
            None => (format!("{scheme}://{rest}"), String::new()),
        },
        None => (url.to_string(), String::new()),
    }
}

/// token 端点的请求体参数。
#[derive(Debug, Clone)]
pub enum TokenGrant {
    /// `client_credentials`。
    ClientCredentials {
        client_id: String,
        client_secret: Option<String>,
        scope: Option<String>,
    },
    /// `refresh_token`。
    RefreshToken {
        client_id: Option<String>,
        refresh_token: String,
        scope: Option<String>,
    },
    /// `authorization_code` + PKCE `code_verifier`。
    AuthorizationCode {
        client_id: String,
        client_secret: Option<String>,
        code: String,
        redirect_uri: String,
        code_verifier: String,
    },
}

/// 用授权码/刷新令牌/客户端凭据向 token 端点换取令牌。
pub async fn request_token(
    http: &reqwest::Client,
    token_url: &str,
    grant: &TokenGrant,
) -> Result<OAuthToken, McpError> {
    request_token_with_client_secret(http, token_url, grant, None).await
}

/// 内部带可选 `client_secret` 的 token 请求实现（供 refresh_token 等流程透传）。
async fn request_token_with_client_secret(
    _http: &reqwest::Client,
    token_url: &str,
    grant: &TokenGrant,
    client_secret: Option<&str>,
) -> Result<OAuthToken, McpError> {
    let (_parsed, pinned_http) = validated_pinned_client(token_url).await?;
    let mut form: Vec<(&str, String)> = Vec::new();
    match grant {
        TokenGrant::ClientCredentials {
            client_id,
            client_secret,
            scope,
        } => {
            form.push(("grant_type", "client_credentials".to_string()));
            form.push(("client_id", client_id.clone()));
            if let Some(secret) = client_secret {
                form.push(("client_secret", secret.clone()));
            }
            if let Some(scope) = scope {
                form.push(("scope", scope.clone()));
            }
        }
        TokenGrant::RefreshToken {
            client_id,
            refresh_token,
            scope,
        } => {
            form.push(("grant_type", "refresh_token".to_string()));
            form.push(("refresh_token", refresh_token.clone()));
            if let Some(client_id) = client_id {
                form.push(("client_id", client_id.clone()));
            }
            if let Some(scope) = scope {
                form.push(("scope", scope.clone()));
            }
        }
        TokenGrant::AuthorizationCode {
            client_id,
            client_secret,
            code,
            redirect_uri,
            code_verifier,
        } => {
            form.push(("grant_type", "authorization_code".to_string()));
            form.push(("client_id", client_id.clone()));
            form.push(("code", code.clone()));
            form.push(("redirect_uri", redirect_uri.clone()));
            form.push(("code_verifier", code_verifier.clone()));
            if let Some(secret) = client_secret {
                form.push(("client_secret", secret.clone()));
            }
        }
    }
    if let Some(secret) = client_secret.filter(|s| !s.is_empty()) {
        form.push(("client_secret", secret.to_string()));
    }
    // 手写 urlencoded body:reqwest 的 `form()` 需要额外 feature,
    // 这里不引入 —— body 就是几个键值对,手写更可控。
    let body = form
        .iter()
        .map(|(key, value)| format!("{}={}", url_encode(key), url_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let response = pinned_http
        .post(token_url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|error| McpError::Initialize(format!("token 请求失败({token_url}): {error}")))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = truncate_error_body(&response.text().await.unwrap_or_default());
        return Err(McpError::Initialize(format!(
            "token 请求被拒({token_url}): HTTP {status} {body}"
        )));
    }
    let raw: serde_json::Value = response
        .json()
        .await
        .map_err(|error| McpError::Initialize(format!("token 响应解析失败: {error}")))?;
    let mut token: OAuthToken = serde_json::from_value(raw.clone())
        .map_err(|error| McpError::Initialize(format!("token 响应结构解析失败: {error}")))?;
    // 兼容 RFC 6749 标准的 expires_in（相对秒数）字段，自动换算为绝对 UNIX 时间戳。
    if token.expires_at.is_none()
        && let Some(expires_in) = raw.get("expires_in").and_then(|v| v.as_u64())
    {
        token.expires_at = Some(current_unix_secs().saturating_add(expires_in));
    }
    Ok(token)
}

/// 按配置解析出可用的 bearer token。
///
/// 顺序:静态 `token` → `token_env` 环境变量 → 客户端凭据换 token
/// (token 端点缺省时按受保护资源元数据发现)。
pub async fn resolve_token(
    http: &reqwest::Client,
    oauth: &crate::config::McpOAuthConfig,
    resource_url: &str,
) -> Result<Option<String>, McpError> {
    resolve_token_with_secrets(http, oauth, "", resource_url, None).await
}

/// 生成密码学强度随机 PKCE 挑战对（SHA-256 + base64url 无填充）。
pub fn generate_pkce_challenge() -> PkceChallenge {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    PkceChallenge::from_verifier(verifier, |v| {
        let digest = Sha256::digest(v.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
    })
}

/// 构造 Authorization Code + PKCE 授权跳转 URL。
pub fn build_pkce_authorization_url(
    authorization_url: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    scope: Option<&str>,
    pkce: &PkceChallenge,
) -> String {
    let mut pairs = vec![
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("state", state),
        ("code_challenge", pkce.challenge.as_str()),
        ("code_challenge_method", pkce.method.as_str()),
    ];
    if let Some(sc) = scope.filter(|s| !s.trim().is_empty()) {
        pairs.push(("scope", sc));
    }
    let query = pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let sep = if authorization_url.contains('?') {
        '&'
    } else {
        '?'
    };
    format!("{authorization_url}{sep}{query}")
}

/// 本地回环 OAuth 回调监听句柄（绑定 `127.0.0.1:0` 动态端口）。
pub struct LoopbackAuthServer {
    listener: tokio::net::TcpListener,
    pub redirect_uri: String,
    expected_state: String,
}

impl LoopbackAuthServer {
    /// 绑定本机临时回环端口，返回实际可用的 `redirect_uri`。
    pub async fn bind(expected_state: impl Into<String>) -> Result<Self, McpError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(McpError::Spawn)?;
        let port = listener.local_addr().map_err(McpError::Spawn)?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
            expected_state: expected_state.into(),
        })
    }

    /// 等待浏览器重定向回调并校验 CSRF `state`，返回授权码 `code`。
    pub async fn wait_for_code(self, timeout: std::time::Duration) -> Result<String, McpError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(McpError::Initialize("MCP OAuth 浏览器授权超时".into()));
            }
            let accepted = tokio::time::timeout(remaining, self.listener.accept())
                .await
                .map_err(|_| McpError::Initialize("MCP OAuth 浏览器授权超时".into()))?
                .map_err(McpError::Spawn)?;
            let (mut stream, _) = accepted;
            let mut buf = Vec::with_capacity(4096);
            let mut tmp = [0u8; 2048];
            let read_ok = loop {
                let read_rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if read_rem.is_zero() || buf.len() >= 8192 {
                    break !buf.is_empty();
                }
                match tokio::time::timeout(read_rem, stream.read(&mut tmp)).await {
                    Ok(Ok(0)) => break !buf.is_empty(),
                    Ok(Ok(n)) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n")
                            || buf.windows(2).any(|w| w == b"\n\n")
                        {
                            break true;
                        }
                    }
                    Ok(Err(_)) | Err(_) => break false,
                }
            };
            if !read_ok {
                // 忽略空连接或浏览器预连接探测，继续等待真实回调。
                continue;
            }
            let req = String::from_utf8_lossy(&buf);
            let first_line = req.lines().next().unwrap_or("");
            let path_part = first_line.split_whitespace().nth(1).unwrap_or("/");
            if path_part.starts_with("/favicon.ico") {
                let _ = stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
                continue;
            }
            let query = path_part.split_once('?').map_or("", |(_, q)| q);
            let mut params = BTreeMap::new();
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    params.insert(k.to_string(), url_decode(v));
                }
            }
            if params.get("state").map(String::as_str) != Some(self.expected_state.as_str()) {
                // 修复原因/依据：本机其他进程或浏览器预取误打回调端口时应返回 400 并继续等待正确回调，
                // 防止单次杂散请求直接 DoS 中断整个 OAuth 授权流程。
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\n\r\nOAuth state mismatch")
                    .await;
                continue;
            }
            if let Some(err) = params.get("error") {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\n\r\nOAuth denied",
                    )
                    .await;
                return Err(McpError::AuthRequired(format!("OAuth 授权被拒绝: {err}")));
            }
            let Some(code) = params.remove("code").filter(|c| !c.is_empty()) else {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\n\r\nMissing code",
                    )
                    .await;
                continue;
            };
            let html = "<html><body><h3>Authorization completed.</h3><p>You may close this window and return to ZhuYe.</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                html.len(),
                html
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
            return Ok(code);
        }
    }
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 生成 MCP OAuth 在 `secrets` 中的标准凭据键。
pub fn oauth_secret_key(server_name: &str) -> String {
    let sanitized: String = server_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("mcp_oauth_{sanitized}")
}

/// 将 [`OAuthToken`] 加密存储至 `secrets`（绝不写入 config.toml 明文）。
pub fn save_oauth_token(
    secrets_dir: &std::path::Path,
    server_name: &str,
    token: &OAuthToken,
) -> Result<(), McpError> {
    let store = zhuye_secrets::SecretStore::open(secrets_dir)
        .map_err(|e| McpError::Initialize(format!("打开 secrets store 失败: {e}")))?;
    let json = serde_json::to_string(token)
        .map_err(|e| McpError::Initialize(format!("序列化 OAuth token 失败: {e}")))?;
    store
        .set(&oauth_secret_key(server_name), &json)
        .map_err(|e| McpError::Initialize(format!("保存 OAuth token 失败: {e}")))?;
    Ok(())
}

/// 从 `secrets` 读取已保存的 MCP OAuth token（兼容纯 token 串或 JSON 负载）。
pub fn load_oauth_token(
    secrets_dir: &std::path::Path,
    server_name: &str,
) -> Result<Option<OAuthToken>, McpError> {
    let store = zhuye_secrets::SecretStore::open(secrets_dir)
        .map_err(|e| McpError::Initialize(format!("打开 secrets store 失败: {e}")))?;
    let key = oauth_secret_key(server_name);
    let Some(raw) = store
        .get(&key)
        .map_err(|e| McpError::Initialize(format!("读取 OAuth token 失败: {e}")))?
    else {
        return Ok(None);
    };
    if let Ok(parsed) = serde_json::from_str::<OAuthToken>(&raw) {
        return Ok(Some(parsed));
    }
    Ok(Some(OAuthToken {
        access_token: raw,
        refresh_token: None,
        expires_at: None,
        scope: None,
        binding_hash: None,
    }))
}

/// 删除 `secrets` 中存储的 MCP OAuth token。
pub fn delete_oauth_token(
    secrets_dir: &std::path::Path,
    server_name: &str,
) -> Result<bool, McpError> {
    let store = zhuye_secrets::SecretStore::open(secrets_dir)
        .map_err(|e| McpError::Initialize(format!("打开 secrets store 失败: {e}")))?;
    store
        .delete(&oauth_secret_key(server_name))
        .map_err(|e| McpError::Initialize(format!("删除 OAuth token 失败: {e}")))
}

/// 用 PKCE Authorization Code 换取访问令牌并安全加密持久化到 `secrets`。
pub async fn exchange_pkce_code_and_store(
    http: &reqwest::Client,
    server_name: &str,
    token_url: &str,
    grant: &TokenGrant,
    secrets_dir: &std::path::Path,
) -> Result<OAuthToken, McpError> {
    let token = request_token(http, token_url, grant).await?;
    save_oauth_token(secrets_dir, server_name, &token)?;
    Ok(token)
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn oauth_binding_hash(oauth: &crate::config::McpOAuthConfig, resource_url: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for part in [
        resource_url.trim(),
        oauth.token_url.as_deref().unwrap_or("").trim(),
        oauth.client_id.as_deref().unwrap_or("").trim(),
        oauth.scope.as_deref().unwrap_or("").trim(),
        oauth.grant_type.as_deref().unwrap_or("").trim(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, digest)
}

/// RFC 7591 动态客户端注册：为未预置 `client_id` 的公开 PKCE 客户端申请临时 `client_id`。
pub async fn register_dynamic_client(
    _http: &reqwest::Client,
    registration_url: &str,
    client_name: &str,
    redirect_uri: &str,
) -> Result<String, McpError> {
    let (_parsed, pinned_http) = validated_pinned_client(registration_url).await?;
    let payload = serde_json::json!({
        "client_name": client_name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = pinned_http
        .post(registration_url)
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .map_err(|e| {
            McpError::Initialize(format!("动态客户端注册失败({registration_url}): {e}"))
        })?;
    if !response.status().is_success() {
        let status = response.status();
        let body = truncate_error_body(&response.text().await.unwrap_or_default());
        return Err(McpError::AuthRequired(format!(
            "动态客户端注册被拒({registration_url}): HTTP {status} {body}"
        )));
    }
    let val: serde_json::Value = response
        .json()
        .await
        .map_err(|e| McpError::Initialize(format!("动态注册响应解析失败: {e}")))?;
    val.get("client_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| McpError::AuthRequired("动态客户端注册响应缺少 client_id".into()))
}

/// PKCE 授权登录流程参数。
#[derive(Debug, Clone)]
pub struct PkceAuthFlowRequest {
    pub server_name: String,
    pub resource_url: String,
    pub authorization_url: Option<String>,
    pub token_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
    pub timeout: std::time::Duration,
}

/// 执行完整的 MCP OAuth PKCE 交互登录（端点发现 + 可选动态注册 + 回环回调 + 加密落盘）。
pub async fn run_pkce_auth_flow<F>(
    req: PkceAuthFlowRequest,
    secrets_dir: &std::path::Path,
    on_authorize_url: F,
) -> Result<OAuthToken, McpError>
where
    F: FnOnce(&str),
{
    // 修复原因/依据：替换裸 reqwest::Client::new()，增加超时、禁用重定向与代理防挂起/SSRF/代理绕过。
    let http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| McpError::Initialize(format!("构建 OAuth HTTP 客户端失败: {e}")))?;
    let mut authorization_url = req
        .authorization_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut token_url = req
        .token_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut registration_url = None;

    if authorization_url.is_none() || token_url.is_none() || req.client_id.is_none() {
        if let Ok(endpoints) = discover_protected_resource(&http, &req.resource_url, None).await {
            if authorization_url.is_none() {
                authorization_url = endpoints.authorization_url;
            }
            if token_url.is_none() {
                token_url = endpoints.token_url;
            }
            registration_url = endpoints.registration_url;
        }
    }

    let authorization_url = authorization_url.ok_or_else(|| {
        McpError::AuthRequired(format!(
            "MCP server '{}' 未配置 authorization_url 且元数据发现失败",
            req.server_name
        ))
    })?;
    let token_url = token_url.ok_or_else(|| {
        McpError::AuthRequired(format!(
            "MCP server '{}' 未配置 token_url 且元数据发现失败",
            req.server_name
        ))
    })?;
    let _ = crate::client::transport::validate_mcp_http_url_resolved(&authorization_url).await?;
    let _ = crate::client::transport::validate_mcp_http_url_resolved(&token_url).await?;

    let pkce = generate_pkce_challenge();
    let state = uuid::Uuid::new_v4().simple().to_string();
    let loopback = LoopbackAuthServer::bind(&state).await?;
    let redirect_uri = loopback.redirect_uri.clone();

    let client_id = match req
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => id.to_string(),
        None => {
            let reg_url = registration_url.ok_or_else(|| {
                McpError::AuthRequired(format!(
                    "MCP server '{}' 未配置 client_id 且服务不支持动态客户端注册",
                    req.server_name
                ))
            })?;
            register_dynamic_client(&http, &reg_url, "zhuye", &redirect_uri).await?
        }
    };

    let auth_url = build_pkce_authorization_url(
        &authorization_url,
        &client_id,
        &redirect_uri,
        &state,
        req.scope.as_deref(),
        &pkce,
    );
    on_authorize_url(&auth_url);

    let code = loopback.wait_for_code(req.timeout).await?;
    exchange_pkce_code_and_store(
        &http,
        &req.server_name,
        &token_url,
        &TokenGrant::AuthorizationCode {
            client_id,
            client_secret: req.client_secret,
            code,
            redirect_uri,
            code_verifier: pkce.verifier,
        },
        secrets_dir,
    )
    .await
}

/// 并发调用受同一把过程级锁 + 缓存约束保护 —— 当前直接使用请求参数换票。
pub async fn resolve_token_with_secrets(
    http: &reqwest::Client,
    oauth: &crate::config::McpOAuthConfig,
    server_name: &str,
    resource_url: &str,
    secrets_dir: Option<&std::path::Path>,
) -> Result<Option<String>, McpError> {
    if let Some(token) = oauth
        .token
        .as_ref()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(Some(token.trim().to_string()));
    }
    if let Some(env_name) = oauth.token_env.as_ref().filter(|name| !name.is_empty())
        && let Ok(value) = std::env::var(env_name)
        && !value.trim().is_empty()
    {
        return Ok(Some(value.trim().to_string()));
    }

    // 检查加密存储中的用户授权令牌（支持无感 refresh_token 刷新写回）。
    // 若配置了自动换票（client_id / token_url / grant_type）且存储项记录了 binding_hash，
    // 仅当当前 endpoint / client_id / scope 未变化时命中缓存，避免换端口/改配置后误用旧票。
    let current_binding = oauth_binding_hash(oauth, resource_url);
    let has_auto_client_config = oauth
        .client_id
        .as_ref()
        .is_some_and(|v| !v.trim().is_empty())
        || oauth
            .token_url
            .as_ref()
            .is_some_and(|v| !v.trim().is_empty())
        || oauth
            .grant_type
            .as_ref()
            .is_some_and(|v| !v.trim().is_empty());
    if let Some(dir) = secrets_dir
        && !server_name.trim().is_empty()
        && let Ok(Some(saved)) = load_oauth_token(dir, server_name)
    {
        let binding_matches = match saved.binding_hash.as_deref() {
            Some(h) => h == current_binding,
            // 无 binding_hash 的历史持久化记录属于 PKCE/手工授权（仅无自动 client_credentials 时直接复用）。
            None => !has_auto_client_config || saved.refresh_token.is_some(),
        };
        let now = current_unix_secs();
        if binding_matches && !saved.is_expired_at(now) {
            return Ok(Some(saved.access_token));
        }
        if binding_matches && let Some(refresh) = saved.refresh_token.clone() {
            let token_url = match oauth.token_url.clone().filter(|v| !v.is_empty()) {
                Some(u) => Some(u),
                None => discover_protected_resource(http, resource_url, None)
                    .await
                    .ok()
                    .and_then(|e| e.token_url),
            };
            if let Some(t_url) = token_url {
                let mut refreshed = request_token_with_client_secret(
                    http,
                    &t_url,
                    &TokenGrant::RefreshToken {
                        client_id: oauth.client_id.clone(),
                        refresh_token: refresh.clone(),
                        scope: oauth.scope.clone(),
                    },
                    oauth.client_secret.as_deref(),
                )
                .await?;
                // 修复原因/依据：RFC 6749 允许刷新响应省略未轮换的 refresh_token，且须保留 binding_hash 防下次缓存失配。
                if refreshed.refresh_token.is_none() {
                    refreshed.refresh_token = Some(refresh);
                }
                if refreshed.binding_hash.is_none() {
                    refreshed.binding_hash = saved.binding_hash.clone().or(Some(current_binding));
                }
                let _ = save_oauth_token(dir, server_name, &refreshed);
                return Ok(Some(refreshed.access_token));
            }
        }
    }

    let refresh_token = oauth
        .refresh_token
        .clone()
        .filter(|value| !value.trim().is_empty());
    let client_id = oauth
        .client_id
        .clone()
        .filter(|value| !value.trim().is_empty());
    let explicit_grant = oauth
        .grant_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);

    // 按显式 grant_type 严格路由，未指定时才走 refresh_token -> client_credentials 推断。
    let (grant, extra_secret) = match explicit_grant.as_deref() {
        Some("client_credentials") => {
            let Some(cid) = client_id else {
                return Err(McpError::AuthRequired(format!(
                    "MCP server '{server_name}' 配置了 grant_type=client_credentials 但缺少 client_id"
                )));
            };
            (
                TokenGrant::ClientCredentials {
                    client_id: cid,
                    client_secret: oauth.client_secret.clone(),
                    scope: oauth.scope.clone(),
                },
                None,
            )
        }
        Some("refresh_token") => {
            let Some(refresh) = refresh_token else {
                return Err(McpError::AuthRequired(format!(
                    "MCP server '{server_name}' 配置了 grant_type=refresh_token 但缺少 refresh_token"
                )));
            };
            (
                TokenGrant::RefreshToken {
                    client_id,
                    refresh_token: refresh,
                    scope: oauth.scope.clone(),
                },
                oauth.client_secret.as_deref(),
            )
        }
        Some(other) => {
            let hint = if other == "authorization_code" {
                format!("请先执行 `zhuye mcp auth {server_name}` 完成 PKCE 授权登录")
            } else {
                "支持 client_credentials / refresh_token / authorization_code".to_string()
            };
            return Err(McpError::AuthRequired(format!(
                "MCP server '{server_name}' 配置了无法自动换票的 grant_type='{other}'：{hint}"
            )));
        }
        None => {
            if client_id.is_none() && refresh_token.is_none() {
                return Ok(None);
            }
            if let Some(refresh) = refresh_token {
                (
                    TokenGrant::RefreshToken {
                        client_id,
                        refresh_token: refresh,
                        scope: oauth.scope.clone(),
                    },
                    oauth.client_secret.as_deref(),
                )
            } else {
                (
                    TokenGrant::ClientCredentials {
                        client_id: client_id.unwrap_or_default(),
                        client_secret: oauth.client_secret.clone(),
                        scope: oauth.scope.clone(),
                    },
                    None,
                )
            }
        }
    };

    let token_url = match oauth.token_url.clone().filter(|value| !value.is_empty()) {
        Some(url) => url,
        None => {
            let endpoints = discover_protected_resource(http, resource_url, None).await?;
            let summary = endpoints.summary();
            endpoints.token_url.ok_or_else(|| {
                McpError::AuthRequired(format!("MCP 服务端要求授权,但未发现 token 端点({summary})"))
            })?
        }
    };
    let mut token =
        request_token_with_client_secret(http, &token_url, &grant, extra_secret).await?;
    token.binding_hash = Some(current_binding);
    // 修复原因/依据: 此前仅缓存 refresh/PKCE 换得的令牌，导致 client_credentials / 显式 refresh_token
    // 每次会话重连都重复向授权服务器换票；现统一写入 secrets store 并在有效期内直接复用。
    if let Some(dir) = secrets_dir
        && !server_name.trim().is_empty()
    {
        let _ = save_oauth_token(dir, server_name, &token);
    }
    Ok(Some(token.access_token))
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    #[test]
    fn parses_resource_metadata_from_www_authenticate() {
        let header = r#"Bearer realm="mcp", resource_metadata="https://h/.well-known/oauth-protected-resource/mcp""#;
        assert_eq!(
            parse_resource_metadata_url(header).as_deref(),
            Some("https://h/.well-known/oauth-protected-resource/mcp")
        );
        assert!(parse_resource_metadata_url("Basic realm=\"x\"").is_none());
    }

    #[test]
    fn splits_origin_and_path() {
        assert_eq!(
            split_origin_path("https://h/mcp"),
            ("https://h".to_string(), "/mcp".to_string())
        );
        assert_eq!(
            split_origin_path("https://h"),
            ("https://h".to_string(), String::new())
        );
    }

    #[tokio::test]
    async fn pkce_loopback_secret_storage_and_resolve_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let pkce = generate_pkce_challenge();
        assert_eq!(pkce.method, "S256");
        assert_ne!(pkce.verifier, pkce.challenge);

        let url = build_pkce_authorization_url(
            "https://auth.example.com/authorize",
            "cli-client",
            "http://127.0.0.1:9999/callback",
            "csrf-1",
            Some("read write"),
            &pkce,
        );
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=csrf-1"));

        // 测试真实 loopback 回调接收授权码与 state 校验
        let server = LoopbackAuthServer::bind("state-xyz").await.unwrap();
        let cb_url = format!("{}?code=auth-code-99&state=state-xyz", server.redirect_uri);
        let client = reqwest::Client::new();
        let wait_fut = server.wait_for_code(std::time::Duration::from_secs(5));
        let send_fut = client.get(&cb_url).send();
        let (code_res, http_res) = tokio::join!(wait_fut, send_fut);
        assert_eq!(code_res.unwrap(), "auth-code-99");
        assert!(http_res.unwrap().status().is_success());

        // 加密写入 secrets 并通过 resolve_token_with_secrets 自动读出
        let token = OAuthToken {
            access_token: "mcp-access-secret-123".into(),
            refresh_token: Some("mcp-refresh-123".into()),
            expires_at: None,
            scope: Some("read".into()),
            binding_hash: None,
        };
        save_oauth_token(dir.path(), "demo-mcp", &token).unwrap();
        let resolved = resolve_token_with_secrets(
            &client,
            &crate::config::McpOAuthConfig::default(),
            "demo-mcp",
            "https://mcp.example.com",
            Some(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(resolved.as_deref(), Some("mcp-access-secret-123"));
        assert!(delete_oauth_token(dir.path(), "demo-mcp").unwrap());
        assert!(load_oauth_token(dir.path(), "demo-mcp").unwrap().is_none());
    }

    /// 回归：`grant_type` 优先决定换票流派、缺少必填凭据显式报错，且成功换票后缓存进 secrets。
    #[tokio::test]
    async fn resolve_token_honors_explicit_grant_type_and_persists_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let captured_body = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
        let captured_srv = captured_body.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits_srv = hits_srv.clone();
                let captured_srv = captured_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos + 4]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let raw = String::from_utf8_lossy(&buf).to_string();
                    *captured_srv.lock().await = raw;
                    hits_srv.fetch_add(1, Ordering::Relaxed);
                    let json = r#"{"access_token":"cc-tok-1","expires_in":3600,"scope":"read"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        json.len(),
                        json
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let oauth = crate::config::McpOAuthConfig {
            token_url: Some(format!("http://{addr}/token")),
            client_id: Some("cid".into()),
            client_secret: Some("csec".into()),
            grant_type: Some("client_credentials".into()),
            // 即使配置中误带了 refresh_token，也必须尊重显式 client_credentials。
            refresh_token: Some("stale-refresh".into()),
            ..Default::default()
        };

        let first = resolve_token_with_secrets(
            &client,
            &oauth,
            "srv-cc",
            "https://mcp.example.com",
            Some(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(first.as_deref(), Some("cc-tok-1"));
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        let body = captured_body.lock().await.clone();
        assert!(
            body.contains("grant_type=client_credentials"),
            "body={body}"
        );
        assert!(!body.contains("stale-refresh"));

        // 令牌已持久化并带 expires_at，第二次解析应直接命中本地 secrets 缓存。
        let saved = load_oauth_token(dir.path(), "srv-cc")
            .unwrap()
            .expect("应已落盘");
        assert!(saved.expires_at.is_some());
        let second = resolve_token_with_secrets(
            &client,
            &oauth,
            "srv-cc",
            "https://mcp.example.com",
            Some(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(second.as_deref(), Some("cc-tok-1"));
        assert_eq!(
            hits.load(Ordering::Relaxed),
            1,
            "应命中 secrets 缓存而非重打端点"
        );

        // 显式指定 grant_type=refresh_token 但缺 refresh_token 应明确报 AuthRequired。
        let bad_oauth = crate::config::McpOAuthConfig {
            token_url: Some(format!("http://{addr}/token")),
            client_id: Some("cid".into()),
            grant_type: Some("refresh_token".into()),
            ..Default::default()
        };
        let err = resolve_token_with_secrets(
            &client,
            &bad_oauth,
            "srv-bad",
            "https://mcp.example.com",
            Some(dir.path()),
        )
        .await
        .expect_err("缺 refresh_token 应报 AuthRequired");
        assert!(matches!(err, McpError::AuthRequired(_)));
    }
}
