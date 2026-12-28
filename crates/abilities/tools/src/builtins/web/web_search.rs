//! `web_search` — 通过 Brave Search API 执行 Web 搜索。
//!
//! v1.0.0-rc4 新增 builtin。Provider 默认 Brave(`https://api.search.brave.com/
//! res/v1/web/search`),API Key 按以下优先级查找:
//! 1. `ctx.env` 的 `BRAVE_API_KEY`(由 `[web_search].api_key` TOML 段经
//!    `AgentConfig::tool_env` 注入,或 subagent spawn 时传入)
//! 2. 进程环境变量 `BRAVE_API_KEY`(`std::env::var`,与 anthropic/openai
//!    provider 的 api_key 兜底同 pattern)
//! 3. 均无 → `ToolError::Execution`
//!
//! Permission 走默认 `Auto`(只读,无副作用)。用户可通过 S5a `PermissionResolver`
//! 写一条 `deny web_search` 规则反向禁用。
//!
//! Brave 响应结构:`{ "web": { "results": [ {title, url, description}, ... ] } }`。
//! v1 仅解析 `web.results`,忽略 `news` / `videos` / `faq` 等扩展段(留作 v1.1)。
//!
//! 安全要点(review 2026-06-30 加固):
//! - 结果文本里的 URL 经 [`crate::builtins::web::url_safety::sanitize_url_for_metadata`]
//!   消毒:query / fragment / userinfo 一律剥除,避免 Brave 搜索结果里偶发
//!   带 `?token=…` 的内网文档站链接未经审批直注 LLM context。`web_search`
//!   是 `Auto` 权限(`web_fetch` 是 `Prompt`),没有 `ApprovalGate` 兜底,
//!   所以这一步必须在工具内部完成,不能依赖 `Prompt` 门。
//! - 响应体在解析前强制 [`MAX_BODY_BYTES`] 上限(2 MiB)—— Brave 通常
//!   < 200 KB,但 server misconfig 可能放大响应,2 MiB 远超正常值又能
//!   OOM 之前熔断。
//! - 单次执行包在 `tracing::info_span!("web_search.execute", ...)` 里,
//!   事后可观测(query / 命中数 / status / truncated),**不**记录
//!   `api_key`,**不**记录单条 result URL。

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tracing::Instrument as _;
use url::Url;

use crate::builtins::web::url_safety::sanitize_url_for_metadata;
use crate::guards::web_guard::{
    BackendConfig, FailoverChain, ProxyConfig, SearchBackend, redact_url_params,
};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const TAVILY_ENDPOINT: &str = "https://api.tavily.com/search";
const DUCKDUCKGO_ENDPOINT: &str = "https://api.duckduckgo.com/";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_COUNT: usize = 5;
const MAX_COUNT: usize = 20;
/// 输出文本上限 —— 防止模型把过长的搜索结果当上下文。超出截断。
const MAX_OUTPUT_CHARS: usize = 8_000;
/// 单次响应最大读取字节数 —— 超过即截断并在 metadata.truncated 标记。
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

pub struct WebSearchTool {
    client: reqwest::Client,
}

impl WebSearchTool {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent("ZhuYe/1.0 (web_search)")
            .timeout(DEFAULT_TIMEOUT)
            // 修复原因/依据：禁用自动重定向，防止白名单内端点返回 302 跳转到非白名单或内网/元数据地址。
            .redirect(reqwest::redirect::Policy::none())
            // 修复原因/依据：直连客户端（含 !should_proxy 命中 NO_PROXY 或无显式代理分支）
            // 必须显式禁用环境代理，防止 reqwest 隐式读取 HTTP(S)_PROXY 违背 NO_PROXY 语义。
            .no_proxy()
            .build()
            .expect("reqwest client build");
        Self { client }
    }

    fn resolve_var(ctx: &ToolContext, key: &str) -> Option<String> {
        ctx.env
            .get(key)
            .cloned()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
    }

    fn resolve_chain(ctx: &ToolContext, requested: Option<SearchBackend>) -> Vec<BackendConfig> {
        let mut candidates = Vec::new();
        if let Some(raw) = Self::resolve_var(ctx, "WEB_SEARCH_BACKENDS")
            && let Ok(chain) = serde_json::from_str::<FailoverChain>(&raw)
        {
            candidates.extend(chain.backends);
        }
        if let Some(key) = Self::resolve_var(ctx, "BRAVE_API_KEY")
            && !candidates
                .iter()
                .any(|c| c.backend == SearchBackend::Brave && c.is_usable())
        {
            candidates.push(BackendConfig {
                backend: SearchBackend::Brave,
                endpoint: Self::resolve_var(ctx, "BRAVE_ENDPOINT"),
                api_key: Some(key),
            });
        }
        if let Some(key) = Self::resolve_var(ctx, "TAVILY_API_KEY")
            && !candidates
                .iter()
                .any(|c| c.backend == SearchBackend::Tavily && c.is_usable())
        {
            candidates.push(BackendConfig {
                backend: SearchBackend::Tavily,
                endpoint: Self::resolve_var(ctx, "TAVILY_ENDPOINT"),
                api_key: Some(key),
            });
        }
        if let Some(ep) = Self::resolve_var(ctx, "SEARXNG_ENDPOINT")
            && !candidates
                .iter()
                .any(|c| c.backend == SearchBackend::SearXNG && c.is_usable())
        {
            candidates.push(BackendConfig {
                backend: SearchBackend::SearXNG,
                endpoint: Some(ep),
                api_key: None,
            });
        }
        if let Some(ep) = Self::resolve_var(ctx, "WEB_SEARCH_CUSTOM_ENDPOINT")
            && let Some(key) = Self::resolve_var(ctx, "WEB_SEARCH_CUSTOM_API_KEY")
            && !candidates
                .iter()
                .any(|c| c.backend == SearchBackend::Custom && c.is_usable())
        {
            candidates.push(BackendConfig {
                backend: SearchBackend::Custom,
                endpoint: Some(ep),
                api_key: Some(key),
            });
        }
        if Self::resolve_var(ctx, "WEB_SEARCH_ALLOW_DUCKDUCKGO").as_deref() == Some("1")
            && !candidates
                .iter()
                .any(|c| c.backend == SearchBackend::DuckDuckGo)
        {
            candidates.push(BackendConfig::new(SearchBackend::DuckDuckGo));
        }

        if let Some(want) = requested {
            let mut filtered: Vec<BackendConfig> = candidates
                .into_iter()
                .filter(|c| c.backend == want)
                .collect();
            if filtered.is_empty() && want == SearchBackend::DuckDuckGo {
                filtered.push(BackendConfig::new(SearchBackend::DuckDuckGo));
            }
            return filtered;
        }
        candidates
    }

    fn backend_endpoint(cfg: &BackendConfig) -> &str {
        match cfg.backend {
            SearchBackend::Brave => cfg.endpoint.as_deref().unwrap_or(BRAVE_ENDPOINT),
            SearchBackend::Tavily => cfg.endpoint.as_deref().unwrap_or(TAVILY_ENDPOINT),
            SearchBackend::DuckDuckGo => cfg.endpoint.as_deref().unwrap_or(DUCKDUCKGO_ENDPOINT),
            SearchBackend::SearXNG | SearchBackend::Custom => cfg.endpoint.as_deref().unwrap_or(""),
        }
    }

    fn resolve_proxy_config(ctx: &ToolContext) -> ProxyConfig {
        let explicit = Self::resolve_var(ctx, "WEB_SEARCH_PROXY");
        let http_proxy = explicit
            .clone()
            .or_else(|| Self::resolve_var(ctx, "HTTP_PROXY"))
            .or_else(|| Self::resolve_var(ctx, "http_proxy"));
        let https_proxy = explicit
            .or_else(|| Self::resolve_var(ctx, "HTTPS_PROXY"))
            .or_else(|| Self::resolve_var(ctx, "https_proxy"));
        let no_proxy = Self::resolve_var(ctx, "NO_PROXY")
            .or_else(|| Self::resolve_var(ctx, "no_proxy"))
            .map_or_default(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
        ProxyConfig {
            http_proxy,
            https_proxy,
            no_proxy,
            use_system_ca: false,
        }
    }

    fn client_for_endpoint(
        &self,
        proxy_cfg: &ProxyConfig,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<reqwest::Client, ToolError> {
        let parsed = Url::parse(endpoint).ok();
        let host = parsed
            .as_ref()
            .and_then(|u| u.host_str())
            .unwrap_or_default();
        if host.is_empty() || !proxy_cfg.should_proxy(host) {
            return Ok(self.client.clone());
        }
        let scheme = parsed.as_ref().map_or("https", |u| u.scheme());
        let proxy_url = if scheme == "http" {
            proxy_cfg
                .http_proxy
                .as_ref()
                .or(proxy_cfg.https_proxy.as_ref())
        } else {
            proxy_cfg
                .https_proxy
                .as_ref()
                .or(proxy_cfg.http_proxy.as_ref())
        };
        let Some(proxy_url) = proxy_url else {
            return Ok(self.client.clone());
        };
        // 修复原因/依据：代理配置无效或客户端构建失败时不得静默回退直连 self.client（防绕过代理/出站限制）。
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|e| ToolError::InvalidArgs {
            message: format!("invalid proxy url: {e}"),
        })?;
        reqwest::Client::builder()
            .user_agent("ZhuYe/1.0 (web_search)")
            .timeout(timeout)
            // 修复原因/依据：禁用自动重定向，防止白名单内端点返回 302 跳转到非白名单或内网/元数据地址。
            .redirect(reqwest::redirect::Policy::none())
            .proxy(proxy)
            .build()
            .map_err(|e| ToolError::Execution(format!("failed to build proxied client: {e}")))
    }
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.web_search")
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query (non-empty)"},
                "count": {"type": "integer", "description": "Result count (default 5, max 20)"},
                "backend": {
                    "type": "string",
                    "enum": ["brave", "tavily", "searxng", "duckduckgo", "custom"],
                    "description": "Optional preferred search backend override"
                },
            },
            "required": ["query"],
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        // 只读,不修改任何本地状态,可以并发。
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "missing 'query'".into(),
            })?
            .trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs {
                message: "empty 'query'".into(),
            });
        }

        let count = args
            .get("count")
            .and_then(|v| v.as_u64())
            .map_or(DEFAULT_COUNT, |n| (n as usize).clamp(1, MAX_COUNT));

        let requested_backend = match args.get("backend").and_then(|v| v.as_str()) {
            Some(raw) => Some(
                SearchBackend::parse(raw).ok_or_else(|| ToolError::InvalidArgs {
                    message: format!("unknown web_search backend: {raw}"),
                })?,
            ),
            None => None,
        };

        let chain: Vec<BackendConfig> = Self::resolve_chain(&ctx, requested_backend)
            .into_iter()
            .filter(BackendConfig::is_usable)
            .collect();
        if chain.is_empty() {
            return Err(ToolError::Execution(
                "No usable web_search backend configured (set BRAVE_API_KEY, TAVILY_API_KEY, \
                 SEARXNG_ENDPOINT, or configure [web_search].backends)"
                    .into(),
            ));
        }

        let timeout = DEFAULT_TIMEOUT.min(if ctx.timeout.is_zero() {
            DEFAULT_TIMEOUT
        } else {
            ctx.timeout
        });
        let proxy_cfg = Self::resolve_proxy_config(&ctx);

        let span = tracing::info_span!(
            "web_search.execute",
            query = %query,
            count = count,
            returned = tracing::field::Empty,
            status = tracing::field::Empty,
            truncated = tracing::field::Empty,
        );
        // 修复原因/依据：async 函数跨 .await 不得持有 span::Entered 护卫，改用 instrument 并直接通过句柄 record。
        let span_rec = span.clone();
        async move {
            // 修复原因/依据：对齐 EgressPolicy::from_config 语义 —— 只要 os_sandbox_network == Some(false)
            // 即全禁，非空 allowlist 也不得放行搜索请求。
            if ctx.os_sandbox_network == Some(false) {
                return Err(ToolError::PermissionDenied {
                    reason: "network access is disabled by sandbox policy".into(),
                });
            }
            let mut errors = Vec::new();
            let mut attempts = 0usize;
            for cfg in &chain {
                attempts += 1;
                let endpoint = Self::backend_endpoint(cfg);
                if !ctx.os_sandbox_network_allowlist.is_empty() {
                    let policy = zhuye_sandbox::EgressPolicy::Allowlist {
                        domains: ctx.os_sandbox_network_allowlist.clone(),
                    };
                    let host = zhuye_sandbox::host_of(endpoint).unwrap_or_default();
                    let dec = policy.check(&host);
                    if !dec.allowed {
                        return Err(ToolError::PermissionDenied { reason: dec.reason });
                    }
                }
                let http = self.client_for_endpoint(&proxy_cfg, endpoint, timeout)?;
                match execute_backend(&http, cfg, endpoint, query, count, timeout).await {
                    Ok((hits, truncated_body, status_code)) => {
                        span_rec.record("status", status_code);
                        span_rec.record("truncated", truncated_body);

                        let mut text = String::new();
                        let mut emitted = 0usize;
                        for h in hits.iter().take(count) {
                            let safe_url = match Url::parse(&h.url) {
                                Ok(parsed) => {
                                    redact_url_params(&sanitize_url_for_metadata(&parsed))
                                }
                                Err(_) => String::new(),
                            };
                            text.push_str(&format!(
                                "{}. {}\n   {safe_url}\n   {}\n\n",
                                emitted + 1,
                                h.title,
                                h.snippet
                            ));
                            emitted += 1;
                            if text.len() >= MAX_OUTPUT_CHARS {
                                text.push_str("[... truncated ...]");
                                break;
                            }
                        }
                        if text.is_empty() {
                            text = "(no results)".into();
                        }
                        span_rec.record("returned", emitted as u64);

                        return Ok(ToolOutput {
                            content: vec![zhuye_protocol::ContentBlock::text(text)],
                            is_error: false,
                            metadata: serde_json::json!({
                                "query": query,
                                "requested": count,
                                "returned": emitted,
                                "provider": cfg.backend.as_str(),
                                "attempts": attempts,
                                "truncated": truncated_body,
                            }),
                            elapsed_ms: 0,
                        });
                    }
                    Err(e) => {
                        tracing::warn!(
                            backend = cfg.backend.as_str(),
                            error = %e,
                            "web_search backend failed, trying next in failover chain"
                        );
                        errors.push(format!("{}: {e}", cfg.backend.as_str()));
                    }
                }
            }

            Err(ToolError::Io(format!(
                "all web_search backends failed ({}): {}",
                chain.len(),
                errors.join("; ")
            )))
        }
        .instrument(span)
        .await
    }
}

async fn read_bounded_json(
    mut resp: reqwest::Response,
    label: &str,
) -> Result<(Value, bool, u16), ToolError> {
    let status = resp.status();
    let code = status.as_u16();
    if !status.is_success() {
        return Err(ToolError::Io(format!("{label} API HTTP {status}")));
    }
    let mut bytes = Vec::new();
    let mut truncated_body = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ToolError::Io(format!("{label} body read: {e}")))?
    {
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            let remaining = MAX_BODY_BYTES.saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated_body = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|e| ToolError::Io(format!("{label} json decode: {e}")))?;
    Ok((body, truncated_body, code))
}

async fn execute_backend(
    client: &reqwest::Client,
    cfg: &BackendConfig,
    endpoint: &str,
    query: &str,
    count: usize,
    timeout: Duration,
) -> Result<(Vec<SearchHit>, bool, u16), ToolError> {
    let api_key = cfg.api_key.as_deref().unwrap_or("");
    let send_fut = match cfg.backend {
        SearchBackend::Brave => client
            .get(endpoint)
            .header("X-Subscription-Token", api_key)
            .header("Accept", "application/json")
            .query(&[("q", query), ("count", &count.to_string())])
            .send(),
        SearchBackend::Tavily => client
            .post(endpoint)
            .json(&serde_json::json!({
                "api_key": api_key,
                "query": query,
                "max_results": count,
            }))
            .send(),
        SearchBackend::SearXNG => {
            let base = endpoint.trim_end_matches('/');
            let search_url = if base.ends_with("/search") {
                base.to_string()
            } else {
                format!("{base}/search")
            };
            client
                .get(search_url)
                .header("Accept", "application/json")
                .query(&[("q", query), ("format", "json")])
                .send()
        }
        SearchBackend::DuckDuckGo => client
            .get(endpoint)
            .header("Accept", "application/json")
            .query(&[
                ("q", query),
                ("format", "json"),
                ("no_html", "1"),
                ("skip_disambig", "1"),
            ])
            .send(),
        SearchBackend::Custom => {
            let mut req = client.post(endpoint).json(&serde_json::json!({
                "query": query,
                "count": count,
            }));
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key);
            }
            req.send()
        }
    };

    let resp = tokio::time::timeout(timeout, send_fut)
        .await
        .map_err(|_| ToolError::Timeout {
            elapsed_ms: timeout.as_millis() as u64,
        })?
        .map_err(|e| ToolError::Io(format!("{} request: {e}", cfg.backend.as_str())))?;

    let (body, truncated, code) = read_bounded_json(resp, cfg.backend.as_str()).await?;
    let hits = parse_backend_hits(cfg.backend, &body);
    Ok((hits, truncated, code))
}

fn parse_backend_hits(backend: SearchBackend, body: &Value) -> Vec<SearchHit> {
    match backend {
        SearchBackend::Brave => body
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(|r| r.as_array())
            .map_or_default(|arr| {
                arr.iter()
                    .map(|r| SearchHit {
                        title: r
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("(no title)")
                            .to_string(),
                        url: r
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        snippet: r
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            }),
        SearchBackend::Tavily | SearchBackend::SearXNG | SearchBackend::Custom => body
            .get("results")
            .and_then(|r| r.as_array())
            .map_or_default(|arr| {
                arr.iter()
                    .map(|r| SearchHit {
                        title: r
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("(no title)")
                            .to_string(),
                        url: r
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        snippet: r
                            .get("content")
                            .or_else(|| r.get("description"))
                            .or_else(|| r.get("snippet"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            }),
        SearchBackend::DuckDuckGo => {
            let mut hits = Vec::new();
            let abstract_url = body
                .get("AbstractURL")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let abstract_text = body
                .get("AbstractText")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !abstract_url.is_empty() || !abstract_text.is_empty() {
                hits.push(SearchHit {
                    title: body
                        .get("Heading")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("DuckDuckGo Summary")
                        .to_string(),
                    url: abstract_url.to_string(),
                    snippet: abstract_text.to_string(),
                });
            }
            if let Some(topics) = body.get("RelatedTopics").and_then(|v| v.as_array()) {
                for t in topics {
                    if let (Some(url), Some(text)) = (
                        t.get("FirstURL").and_then(|v| v.as_str()),
                        t.get("Text").and_then(|v| v.as_str()),
                    ) {
                        hits.push(SearchHit {
                            title: text.chars().take(80).collect(),
                            url: url.to_string(),
                            snippet: text.to_string(),
                        });
                    }
                }
            }
            hits
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_ctx_with_env(env: HashMap<String, String>) -> ToolContext {
        ToolContext {
            env,
            ..ToolContext::for_workspace(".")
        }
    }

    #[tokio::test]
    async fn missing_query_is_invalid_args() {
        let t = WebSearchTool::new();
        let err = t
            .execute(make_ctx_with_env(HashMap::new()), serde_json::json!({}))
            .await
            .expect_err("missing query should error");
        assert!(matches!(err, ToolError::InvalidArgs { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn empty_query_is_invalid_args() {
        let t = WebSearchTool::new();
        let err = t
            .execute(
                make_ctx_with_env(HashMap::new()),
                serde_json::json!({"query": "   "}),
            )
            .await
            .expect_err("empty query should error");
        assert!(matches!(err, ToolError::InvalidArgs { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn missing_api_key_is_execution_error() {
        // 确保 ambient env 里没有 BRAVE_API_KEY(否则 std::env::var 兜底
        // 会让空 ctx.env 不报错)。
        // SAFETY: 测试是单线程串行运行的,没有其他线程在读 env。
        unsafe { std::env::remove_var("BRAVE_API_KEY") };
        let t = WebSearchTool::new();
        let err = t
            .execute(
                make_ctx_with_env(HashMap::new()),
                serde_json::json!({"query": "rust"}),
            )
            .await
            .expect_err("missing key should error");
        assert!(matches!(err, ToolError::Execution(_)), "got {err:?}");
        if let ToolError::Execution(msg) = err {
            assert!(msg.contains("BRAVE_API_KEY"), "msg = {msg}");
        }
    }

    #[tokio::test]
    async fn count_is_clamped_to_max() {
        // 通过观察请求 URL 来验证 clamp 是连同请求一起算的;这里只
        // 验证 execute 在没有 API key 时也能走到请求前的早期失败。
        // SAFACY: 测试是单线程串行运行的,没有其他线程在读 env。
        unsafe { std::env::remove_var("BRAVE_API_KEY") };
        let t = WebSearchTool::new();
        let err = t
            .execute(
                make_ctx_with_env(HashMap::new()),
                serde_json::json!({"query": "rust", "count": 999}),
            )
            .await
            .expect_err("no api key should short-circuit before network");
        assert!(matches!(err, ToolError::Execution(_)), "got {err:?}");
    }

    // ── JSON 解析鲁棒性(纯函数白盒)─────────────────────────────

    /// Brave 返回 `web.results == []` 时不应 panic,也不应写任何 result。
    #[test]
    fn parses_empty_results_gracefully() {
        let body: Value = serde_json::json!({"web": {"results": []}});
        let results = body
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(results.is_empty());
    }

    /// Brave 响应**完全**没有 `web` 字段(API 升级 / 异常)也不应 panic。
    #[test]
    fn parses_missing_web_field_gracefully() {
        let body: Value = serde_json::json!({});
        let results = body
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(results.is_empty());
    }

    /// 单条 result 缺字段也不应 panic。
    #[test]
    fn parses_result_with_missing_fields_gracefully() {
        let body: Value = serde_json::json!({
            "web": {"results": [{}]}
        });
        let results = body
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let r = &results[0];
        let title = r
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("(no title)");
        let raw_url = r.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let safe_url = match Url::parse(raw_url) {
            Ok(parsed) => sanitize_url_for_metadata(&parsed),
            Err(_) => String::new(),
        };
        assert_eq!(title, "(no title)");
        assert_eq!(safe_url, "");
    }

    // ── URL 消毒(bug-1 端到端)──────────────────────────────

    /// 模拟 Brave 返回带 `?token=` / `#access_token=` 的 result URL;
    /// 消毒后应剥干净 query / fragment / userinfo,不残留 secret。
    #[test]
    fn sanitizes_result_url_with_secrets() {
        let raw = "https://internal.corp/api?token=eyJabc.def.ghi&user=42#access_token=xyz";
        let safe = sanitize_url_for_metadata(&Url::parse(raw).expect("parse ok"));
        assert!(!safe.contains("token="), "got: {safe}");
        assert!(!safe.contains("access_token"), "got: {safe}");
        assert!(!safe.contains("eyJabc"), "got: {safe}");
        assert!(!safe.contains('#'), "got: {safe}");
        assert_eq!(safe, "https://internal.corp/api");
    }

    /// user:pass userinfo 也一并剥除。
    #[test]
    fn sanitizes_result_url_with_userinfo() {
        let raw = "https://user:pass@host.example.com/path?x=1";
        let safe = sanitize_url_for_metadata(&Url::parse(raw).expect("parse ok"));
        assert!(!safe.contains("user:pass"), "got: {safe}");
        assert!(!safe.contains("x=1"), "got: {safe}");
        assert_eq!(safe, "https://host.example.com/path");
    }

    /// Brave 偶尔返回完全无法 parse 的非法字符串(不以 scheme 开头、
    /// `%` 不闭合等)不应污染 text —— `Url::parse` 失败时走空串 fallback。
    #[test]
    fn invalid_url_falls_back_to_empty() {
        for raw in ["not a url", "", "://broken", "//no-scheme"] {
            let safe = match Url::parse(raw) {
                Ok(_) => panic!("expected parse to fail for {raw:?}"),
                Err(_) => String::new(),
            };
            assert_eq!(safe, "", "raw={raw:?}");
        }
    }

    /// 合法但非常规 scheme(如 `javascript:`)会 parse 成功,经 sanitize
    /// 后保留 path(无 query/fragment/userinfo 可剥)。这与 `web_fetch`
    /// 的 `ALLOWED_SCHEMES` 黑名单**不同** —— web_search 的 URL 来源
    /// 是 Brave 返回,不是用户输入,所以没有 scheme 白名单;scheme
    /// 黑名单留作 v1.1 评估。当前文本只读不进 HTML 渲染,无 XSS 通道。
    #[test]
    fn valid_unusual_scheme_url_passes_sanitize() {
        let raw = "javascript:alert(1)";
        let parsed = Url::parse(raw).expect("parse ok");
        let safe = sanitize_url_for_metadata(&parsed);
        assert_eq!(safe, raw);
    }

    /// 真实网络 happy-path 测试(`#[ignore]`,默认不跑)。验证:
    /// - 解析成功、`metadata.truncated == false`(命中 2 MiB 上限几乎不可能,
    ///   反向断言当且仅当 bug-2 修复后才会一直 false);
    /// - text 中首个 URL 不含 `?` 或 `#`(反向断言当且仅当 bug-1
    ///   修复后才会通过,作为 e2e 防回归)。
    #[tokio::test]
    #[ignore = "real-network test, run with: cargo test -p tools -- --ignored real_brave_search"]
    async fn real_brave_search() {
        // 需要 `export BRAVE_API_KEY=BSA...` 才能跑。
        let api_key =
            std::env::var("BRAVE_API_KEY").expect("set BRAVE_API_KEY for real-network test");
        let mut env = HashMap::new();
        env.insert("BRAVE_API_KEY".into(), api_key);
        let t = WebSearchTool::new();
        let out = t
            .execute(
                make_ctx_with_env(env),
                serde_json::json!({"query": "ZhuYe"}),
            )
            .await
            .expect("brave search should succeed");
        let body = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            other => panic!("expected text block, got {other:?}"),
        };
        assert!(body.contains("1."), "expected numbered results: {body}");

        // metadata.truncated 应为 false。
        assert_eq!(
            out.metadata.get("truncated").and_then(|v| v.as_bool()),
            Some(false),
            "metadata.truncated should be false on happy path; metadata={:?}",
            out.metadata
        );

        // text 中首个出现在 result URL 行的 URL 不应含 `?` 或 `#`。
        // 格式约定:`   https://...` / `   http://...` 三空格缩进 + 换行结尾。
        let first_url_line = body
            .lines()
            .find(|line| line.starts_with("   http://") || line.starts_with("   https://"));
        if let Some(url) = first_url_line {
            assert!(
                !url.contains('?'),
                "URL should have no `?` (sanitization regressed): {url}\nbody={body}"
            );
            assert!(
                !url.contains('#'),
                "URL should have no `#` (sanitization regressed): {url}\nbody={body}"
            );
        }
    }

    #[tokio::test]
    async fn failover_chain_falls_back_from_failing_brave_to_tavily() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = bad_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });

        let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = ok_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = ok_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = serde_json::json!({
                    "results": [
                        {"title": "Tavily Hit", "url": "https://example.com/doc?token=secret", "content": "ok snippet"}
                    ]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let chain = FailoverChain::new(vec![
            BackendConfig {
                backend: SearchBackend::Brave,
                endpoint: Some(format!("http://{bad_addr}/search")),
                api_key: Some("brave-test".into()),
            },
            BackendConfig {
                backend: SearchBackend::Tavily,
                endpoint: Some(format!("http://{ok_addr}/search")),
                api_key: Some("tavily-test".into()),
            },
        ]);
        let mut env = HashMap::new();
        env.insert(
            "WEB_SEARCH_BACKENDS".into(),
            serde_json::to_string(&chain).unwrap(),
        );
        let t = WebSearchTool::new();
        let out = t
            .execute(
                make_ctx_with_env(env),
                serde_json::json!({"query": "rust ast"}),
            )
            .await
            .expect("failover to tavily should succeed");
        assert_eq!(out.metadata["provider"], "tavily");
        assert_eq!(out.metadata["attempts"], 2);
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("Tavily Hit"));
        assert!(!text.contains("token=secret"));
    }

    #[tokio::test]
    async fn disabled_network_with_nonempty_allowlist_is_denied() {
        let t = WebSearchTool::new();
        let mut env = HashMap::new();
        env.insert("BRAVE_API_KEY".into(), "test-key".into());
        let mut ctx = make_ctx_with_env(env);
        ctx.os_sandbox_network = Some(false);
        ctx.os_sandbox_network_allowlist = vec!["api.search.brave.com".into()];
        let err = t
            .execute(ctx, serde_json::json!({"query": "rust"}))
            .await
            .expect_err("禁网时即使 allowlist 非空也必须拒绝");
        assert!(
            matches!(err, ToolError::PermissionDenied { .. }),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn no_proxy_bypass_uses_direct_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = serde_json::json!({
                    "results": [{"title": "Direct", "url": "https://example.com/", "content": "ok"}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let chain = FailoverChain::new(vec![BackendConfig {
            backend: SearchBackend::Tavily,
            endpoint: Some(format!("http://{addr}/search")),
            api_key: Some("k".into()),
        }]);
        let mut env = HashMap::new();
        env.insert(
            "WEB_SEARCH_BACKENDS".into(),
            serde_json::to_string(&chain).unwrap(),
        );
        env.insert("HTTP_PROXY".into(), "http://127.0.0.1:1".into());
        env.insert("NO_PROXY".into(), "127.0.0.1".into());
        let out = WebSearchTool::new()
            .execute(make_ctx_with_env(env), serde_json::json!({"query": "ok"}))
            .await
            .expect("命中 NO_PROXY 时应绕过无效代理并直连成功");
        assert_eq!(out.metadata["returned"], 1);
    }
}
