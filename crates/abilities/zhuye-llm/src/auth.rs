//! 运行时动态凭据解析（OAuth 自动续期、会话交换与请求协议适配）。

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;

/// 动态凭据对应的线协议适配画像。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthRequestProfile {
    /// 常规协议透传。
    #[default]
    Standard,
    /// OpenAI ChatGPT 订阅直连作用域（Responses API 专用裁剪规则）。
    OpenAIChatGptDirect,
    /// GitHub Copilot API 会话协议（携带编辑器兼容头与动态会话端点）。
    GitHubCopilot,
    /// MiniMax Code Mavis Anthropic 协议（Bearer + placeholder x-api-key + identity 流）。
    MiniMaxCode,
    /// 小米 MiMo 客户端 Cookie 会话协议。
    XiaomiMimoApp,
    /// Cursor Connect + Protobuf 线协议。
    CursorConnect,
}

/// 静态/主认证头的放置方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderAuthKind {
    Bearer,
    XApiKey,
    XGoogApiKey,
}

/// 单次请求解析得到的最新认证上下文。
#[derive(Clone)]
pub struct ResolvedCredentialAuth {
    /// 当前可用于请求的无记名或 API 密钥令牌；空串表示免 Key 端点。
    pub token: String,
    /// 附加请求头（如 `ChatGPT-Account-Id`、`Editor-Version` 等）。
    pub extra_headers: Vec<(String, String)>,
    /// 覆盖组/凭据配置的静态 `base_url`（例如 Copilot Session 动态网关地址）。
    pub base_url_override: Option<String>,
    /// 对应的请求体裁剪画像。
    pub request_profile: AuthRequestProfile,
}

impl fmt::Debug for ResolvedCredentialAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredentialAuth")
            .field("has_token", &(!self.token.is_empty()))
            .field("extra_headers_count", &self.extra_headers.len())
            .field("base_url_override", &self.base_url_override)
            .field("request_profile", &self.request_profile)
            .finish()
    }
}

impl ResolvedCredentialAuth {
    /// 以静态 API Key 构造标准认证上下文。
    pub fn static_key(api_key: &str) -> Self {
        Self {
            token: api_key.to_string(),
            extra_headers: Vec::new(),
            base_url_override: None,
            request_profile: AuthRequestProfile::Standard,
        }
    }
}

/// 运行时动态凭据解析器（由 `zhuye-config` 等上层挂载）。
#[async_trait]
pub trait CredentialAuthResolver: Send + Sync {
    /// 返回可用凭据；`force_refresh = true` 时跳过本地未过期缓存强制续期。
    async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError>;
}

/// 解析请求前凭据：存在动态解析器时调用之，否则包装静态 Key。
pub async fn resolve_request_auth(
    static_key: &str,
    resolver: Option<&Arc<dyn CredentialAuthResolver>>,
    force_refresh: bool,
) -> Result<ResolvedCredentialAuth, LlmError> {
    match resolver {
        Some(r) => r.resolve(force_refresh).await,
        None => Ok(ResolvedCredentialAuth::static_key(static_key)),
    }
}

/// 按认证画像拼接端点 URL（如 GitHub Copilot / Cursor Connect 不附加 `/v1` 版本段）。
pub fn resolve_endpoint_url(base: &str, path: &str, profile: AuthRequestProfile) -> String {
    let base = base.trim_end_matches('/');
    match profile {
        AuthRequestProfile::GitHubCopilot | AuthRequestProfile::CursorConnect => {
            format!("{base}{path}")
        }
        AuthRequestProfile::Standard
        | AuthRequestProfile::OpenAIChatGptDirect
        | AuthRequestProfile::MiniMaxCode
        | AuthRequestProfile::XiaomiMimoApp => {
            crate::providers::join_versioned_endpoint(base, path)
        }
    }
}

/// 将已解析的认证令牌及附加请求头注入 `reqwest::RequestBuilder`。
pub fn apply_resolved_auth(
    mut req: reqwest::RequestBuilder,
    kind: HeaderAuthKind,
    auth: &ResolvedCredentialAuth,
) -> reqwest::RequestBuilder {
    if auth.request_profile == AuthRequestProfile::MiniMaxCode {
        if !auth.token.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", auth.token));
        }
        req = req
            .header("x-api-key", "sk-xxx")
            .header("User-Agent", "MiniMaxAgent")
            .header("X-Mavis-Agent-Id", "main")
            .header("Accept-Encoding", "identity");
    } else if !auth.token.is_empty() {
        req = match kind {
            HeaderAuthKind::Bearer => req.header("Authorization", format!("Bearer {}", auth.token)),
            HeaderAuthKind::XApiKey => req.header("x-api-key", &auth.token),
            HeaderAuthKind::XGoogApiKey => req.header("x-goog-api-key", &auth.token),
        };
    }
    for (name, val) in &auth.extra_headers {
        req = req.header(name, val);
    }
    req
}

/// 统一执行 HTTP 发送，并在收到 `401` 且存在动态解析器时触发至多 1 次强制刷新并重放请求。
pub async fn send_with_auth_retry<F>(
    static_key: &str,
    resolver: Option<&Arc<dyn CredentialAuthResolver>>,
    cancel: &CancellationToken,
    mut build_req: F,
) -> Result<reqwest::Response, LlmError>
where
    F: FnMut(&ResolvedCredentialAuth) -> Result<reqwest::RequestBuilder, LlmError>,
{
    let auth = resolve_request_auth(static_key, resolver, false).await?;
    if cancel.is_cancelled() {
        return Err(LlmError::Cancelled);
    }
    let response = build_req(&auth)?.send().await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && resolver.is_some() {
        drop(response);
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let refreshed = resolve_request_auth(static_key, resolver, true).await?;
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        return Ok(build_req(&refreshed)?.send().await?);
    }
    Ok(response)
}

/// 按 OpenAI ChatGPT 订阅直连规范裁剪 `/v1/responses` 请求体。
pub fn normalize_direct_chatgpt_responses_body(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.insert("store".into(), Value::Bool(false));
    obj.insert("stream".into(), Value::Bool(true));

    for dropped in [
        "temperature",
        "top_p",
        "max_output_tokens",
        "truncation",
        "previous_response_id",
        "user",
        "safety_identifier",
        "prompt_cache_retention",
        "metadata",
    ] {
        obj.remove(dropped);
    }

    if let Some(Value::Array(items)) = obj.get_mut("input") {
        for item in items.iter_mut() {
            if let Some(map) = item.as_object_mut() {
                if map.get("role").and_then(Value::as_str) == Some("system") {
                    map.insert("role".into(), Value::String("developer".into()));
                }
            }
        }
    }

    const HOSTED_TOOLS: [&str; 8] = [
        "image_generation",
        "file_search",
        "code_interpreter",
        "computer_use",
        "computer_use_preview",
        "computer",
        "mcp",
        "tool_search",
    ];
    let remove_tools = if let Some(Value::Array(tools)) = obj.get_mut("tools") {
        tools.retain(|tool| {
            let t = tool.get("type").and_then(Value::as_str).unwrap_or_default();
            !HOSTED_TOOLS.contains(&t)
        });
        tools.is_empty()
    } else {
        false
    };
    if remove_tools {
        obj.remove("tools");
        obj.remove("tool_choice");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockResolver(AtomicUsize);

    #[async_trait]
    impl CredentialAuthResolver for MockResolver {
        async fn resolve(&self, force_refresh: bool) -> Result<ResolvedCredentialAuth, LlmError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ResolvedCredentialAuth {
                token: if force_refresh || n > 0 {
                    "fresh-tok".into()
                } else {
                    "stale-tok".into()
                },
                extra_headers: vec![("X-Test".into(), "ok".into())],
                base_url_override: None,
                request_profile: AuthRequestProfile::Standard,
            })
        }
    }

    #[test]
    fn direct_chatgpt_body_strips_unsupported_fields_and_hosted_tools() {
        let mut body = serde_json::json!({
            "model": "gpt-4o",
            "temperature": 0.7,
            "max_output_tokens": 1000,
            "stream": false,
            "input": [
                {"type": "message", "role": "system", "content": "hi"},
                {"type": "message", "role": "user", "content": "yo"}
            ],
            "tools": [
                {"type": "function", "name": "read_file"},
                {"type": "web_search"},
                {"type": "file_search"}
            ]
        });
        normalize_direct_chatgpt_responses_body(&mut body);
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert!(body.get("temperature").is_none());
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["input"][0]["role"], "developer");
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "read_file");
        assert_eq!(tools[1]["type"], "web_search");
    }

    #[tokio::test]
    async fn send_with_auth_retry_refreshes_once_on_401() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer stale-tok",
            ))
            .respond_with(wiremock::ResponseTemplate::new(401))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer fresh-tok",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let resolver: Arc<dyn CredentialAuthResolver> = Arc::new(MockResolver(AtomicUsize::new(0)));
        let cancel = CancellationToken::new();
        let resp = send_with_auth_retry("", Some(&resolver), &cancel, |auth| {
            Ok(apply_resolved_auth(
                client.get(server.uri()),
                HeaderAuthKind::Bearer,
                auth,
            ))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }
}
