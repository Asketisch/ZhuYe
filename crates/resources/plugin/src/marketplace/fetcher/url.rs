//! `UrlFetcher` —— Phase E:HTTP GET marketplace.json。

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use super::MarketplaceFetcher;
use super::util::tmp_sibling;
use crate::errors::{PluginError, Result};
use crate::manifest::MarketplaceSource;

/// 单份 marketplace.json 最大允许响应体（16 MiB），防止恶意端点 OOM。
const MAX_MARKETPLACE_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Phase E:HTTP GET marketplace.json,落到 `<dest>/.claude-plugin/marketplace.json`。
pub struct UrlFetcher;

#[async_trait]
impl MarketplaceFetcher for UrlFetcher {
    async fn fetch(&self, source: &MarketplaceSource, dest: &Path) -> Result<PathBuf> {
        let (url, headers) = match source {
            MarketplaceSource::Url { url, headers } => (url.clone(), headers.clone()),
            _ => unreachable!("router 必须按 variant 分派"),
        };
        // 生产路径恒禁止 loopback，仅测试辅助入口显式开启本地 wiremock 回环。
        Self::download_and_write(&url, &headers, dest, source, false).await?;
        Ok(dest.to_path_buf())
    }

    /// 增量刷新:再 GET 一次并原子替换(简单策略;若服务器返回与上次完全相同,内容不变)。
    async fn update(&self, source: &MarketplaceSource, dest: &Path) -> Result<()> {
        self.fetch(source, dest).await?;
        Ok(())
    }
}

fn url_origin(url: &reqwest::Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

fn is_cross_origin_safe_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "accept" | "accept-language" | "accept-encoding" | "user-agent"
    )
}

fn is_loopback_http(url: &reqwest::Url) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    url.host_str()
        .and_then(zhuye_tools::builtins::web::url_safety::parse_ip_literal)
        .is_some_and(|ip| ip.is_loopback())
}

async fn validate_and_resolve_hop(
    url: &reqwest::Url,
    allow_loopback: bool,
    initial_origin: &(String, String, Option<u16>),
) -> Result<Option<(String, Vec<SocketAddr>)>> {
    use zhuye_tools::builtins::web::url_safety::{
        is_blocked_host, is_blocked_ip, is_metadata_or_link_local_ip, parse_ip_literal,
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(PluginError::Http(format!(
            "仅允许 http/https URL，收到: {url}"
        )));
    }
    let Some(host) = url.host_str() else {
        return Err(PluginError::Http(format!("URL 缺少 host: {url}")));
    };
    let same_origin_loopback =
        allow_loopback && is_loopback_http(url) && url_origin(url) == *initial_origin;
    if let Some(ip) = parse_ip_literal(host) {
        if is_metadata_or_link_local_ip(&ip) {
            return Err(PluginError::Http(format!(
                "拒绝访问云元数据/链路本地地址: {ip}"
            )));
        }
        if is_blocked_ip(&ip) && !(same_origin_loopback && ip.is_loopback()) {
            return Err(PluginError::Http(format!("拒绝访问内网/保留地址: {ip}")));
        }
        return Ok(None);
    }
    if is_blocked_host(host) {
        return Err(PluginError::Http(format!("拒绝访问受禁主机名: {host}")));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| PluginError::Http(format!("DNS 解析失败 {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(PluginError::Http(format!("DNS 解析结果为空: {host}")));
    }
    for addr in &addrs {
        if is_blocked_ip(&addr.ip()) {
            return Err(PluginError::Http(format!(
                "拒绝解析到内网/保留地址: {host} -> {}",
                addr.ip()
            )));
        }
    }
    Ok(Some((host.to_string(), addrs)))
}

struct TmpDirGuard(Option<PathBuf>);
impl Drop for TmpDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

impl UrlFetcher {
    /// HTTP GET 共享实现(给 fetch / update 与本地测试复用)。
    ///
    /// 修复原因/依据：逐跳禁用自动重定向并执行 SSRF/DNS 钉定校验，跨域剥离自定义请求头，
    /// 通过 chunk 循环限制响应体大小，并在内存中校验 JSON 合法后再经临时目录原子替换 `dest`，
    /// 避免拉取失败或响应非法时破坏既有缓存。
    pub(super) async fn download_and_write(
        url: &str,
        headers: &BTreeMap<String, String>,
        dest: &Path,
        source: &MarketplaceSource,
        allow_loopback: bool,
    ) -> Result<()> {
        let initial_url = reqwest::Url::parse(url)
            .map_err(|e| PluginError::Http(format!("无效 URL {url}: {e}")))?;
        if !matches!(initial_url.scheme(), "http" | "https") {
            return Err(PluginError::Http(format!(
                "仅允许 http/https URL，收到: {url}"
            )));
        }
        let initial_origin = url_origin(&initial_url);

        let base_client = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // 修复原因/依据：禁用环境代理，防止 reqwest 走 HTTP(S)_PROXY 绕过本地 DNS 校验与地址钉定。
            .no_proxy()
            .build()
            .map_err(|e| PluginError::Http(format!("构造 HTTP client 失败: {e}")))?;

        let mut active_headers = headers.clone();
        // 修复原因/依据：禁止 marketplace 配置覆盖 Host / Content-Length / Transfer-Encoding 等敏感或逐跳头，
        // 或注入 CRLF / NUL 控制字符引发请求走私。
        for (k, v) in &active_headers {
            let kl = k.trim().to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "keep-alive"
                    | "proxy-connection"
                    | "proxy-authorization"
                    | "te"
                    | "trailer"
                    | "upgrade"
            ) || k.contains(['\r', '\n', '\0'])
                || v.contains(['\r', '\n', '\0'])
            {
                return Err(PluginError::Http(format!("拒绝受禁请求头: {k}")));
            }
        }
        let mut current_url = initial_url;
        let response = {
            let mut final_resp = None;
            for _hop in 0..=MAX_REDIRECT_HOPS {
                let pin =
                    validate_and_resolve_hop(&current_url, allow_loopback, &initial_origin).await?;
                let client = match pin {
                    Some((domain, addrs)) => reqwest::Client::builder()
                        .timeout(FETCH_TIMEOUT)
                        .redirect(reqwest::redirect::Policy::none())
                        .no_proxy()
                        .resolve_to_addrs(&domain, &addrs)
                        .build()
                        .map_err(|e| {
                            PluginError::Http(format!("构造钉定 HTTP client 失败: {e}"))
                        })?,
                    None => base_client.clone(),
                };
                let mut req = client.get(current_url.clone()).timeout(FETCH_TIMEOUT);
                for (k, v) in &active_headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                let r = req
                    .send()
                    .await
                    .map_err(|e| PluginError::Http(format!("GET {current_url} 失败: {e}")))?;
                if r.status().is_redirection()
                    && let Some(loc) = r
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                {
                    let next = current_url.join(loc).map_err(|e| {
                        PluginError::Http(format!("GET {current_url} 重定向 URL 无效: {e}"))
                    })?;
                    if !matches!(next.scheme(), "http" | "https") {
                        return Err(PluginError::Http(format!(
                            "拒绝非 http/https 重定向: {next}"
                        )));
                    }
                    if current_url.scheme() == "https" && next.scheme() == "http" {
                        return Err(PluginError::Http(
                            "拒绝 https 降级重定向至 http".to_string(),
                        ));
                    }
                    if url_origin(&current_url) != url_origin(&next) {
                        active_headers.retain(|k, _| {
                            is_cross_origin_safe_header(&k.trim().to_ascii_lowercase())
                        });
                    }
                    current_url = next;
                    continue;
                }
                final_resp = Some(r);
                break;
            }
            final_resp.ok_or_else(|| PluginError::Http(format!("GET {url} 重定向次数超过上限")))?
        };

        let status = response.status();
        if !status.is_success() {
            return Err(PluginError::Http(format!(
                "GET {url} 返回 {}",
                status.as_u16()
            )));
        }

        let mut raw_body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| PluginError::Http(format!("读 {url} body 失败: {e}")))?
        {
            if raw_body.len().saturating_add(chunk.len()) > MAX_MARKETPLACE_JSON_BYTES {
                return Err(PluginError::Http(format!(
                    "GET {url} 响应体超过上限 ({MAX_MARKETPLACE_JSON_BYTES} bytes)"
                )));
            }
            raw_body.extend_from_slice(&chunk);
        }

        // 先在内存校验 JSON 合法性，绝不先清空 dest 再写坏数据。
        serde_json::from_slice::<serde_json::Value>(&raw_body).map_err(|e| {
            PluginError::Validation(format!("GET {url} 返回非法 marketplace.json: {e}"))
        })?;

        let tmp = tmp_sibling(dest);
        let mut tmp_guard = TmpDirGuard(Some(tmp.clone()));
        let target_dir = tmp.join(".claude-plugin");
        std::fs::create_dir_all(&target_dir).map_err(|e| PluginError::StateIo {
            path: target_dir.clone(),
            source: e,
        })?;
        let target = target_dir.join("marketplace.json");
        std::fs::write(&target, &raw_body).map_err(|e| PluginError::StateIo {
            path: target.clone(),
            source: e,
        })?;

        let backup = if dest.symlink_metadata().is_ok() {
            let bak = tmp_sibling(dest);
            std::fs::rename(dest, &bak).map_err(|e| PluginError::StateIo {
                path: dest.to_path_buf(),
                source: e,
            })?;
            Some(bak)
        } else {
            None
        };
        if let Err(e) = std::fs::rename(&tmp, dest) {
            if let Some(bak) = backup {
                let _ = std::fs::rename(bak, dest);
            }
            return Err(PluginError::StateIo {
                path: dest.to_path_buf(),
                source: e,
            });
        }
        tmp_guard.0 = None;
        if let Some(bak) = backup {
            super::util::remove_path_any(&bak);
        }
        let _ = source; // 留作未来 metrics
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_forbidden_request_headers() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = MarketplaceSource::Url {
            url: "https://example.com/marketplace.json".into(),
            headers: BTreeMap::new(),
        };
        for (k, v) in [
            ("Host", "evil.example"),
            ("Content-Length", "10"),
            ("Transfer-Encoding", "chunked"),
            ("X-Test", "bad\r\nInjected: 1"),
        ] {
            let mut headers = BTreeMap::new();
            headers.insert(k.to_string(), v.to_string());
            let err = UrlFetcher::download_and_write(
                "https://example.com/marketplace.json",
                &headers,
                &dir.path().join("dest"),
                &src,
                false,
            )
            .await
            .expect_err("敏感或含控制字符的请求头必须被拒");
            assert!(matches!(err, PluginError::Http(_)), "{k}: {err:?}");
        }
    }

    #[test]
    fn remove_path_any_handles_file_and_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("plain.json");
        std::fs::write(&file, b"{}").unwrap();
        super::super::util::remove_path_any(&file);
        assert!(!file.exists());

        let subdir = dir.path().join("sub");
        std::fs::create_dir_all(subdir.join("nested")).unwrap();
        super::super::util::remove_path_any(&subdir);
        assert!(!subdir.exists());
    }
}
