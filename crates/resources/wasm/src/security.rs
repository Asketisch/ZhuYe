//! WASM 插件签名校验（Ed25519 + SHA-256）与 `@0.3.0` 受控 `host-http` 执行器。

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zhuye_sandbox::EgressPolicy;

use crate::WasmError;

/// `.wasm.sig.json` 旁路签名清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmSignatureSidecar {
    /// `.wasm` 文件原始字节的 SHA-256（小写 hex）。
    pub sha256: String,
    /// 使用 Ed25519 私钥对原始 `.wasm` 字节签名的 64 字节十六进制编码。
    pub signature_hex: String,
    /// 可选密钥标识（便于轮换与审计追踪）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

/// WASM 插件二进制签名信任策略。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WasmTrustPolicy {
    /// 关闭校验（仅兼容纯开发态本地自写模块）。
    #[default]
    Off,
    /// 若 `.wasm.sig.json` 存在则强制按内含 sha256 与可信公钥验签；缺失则放行。
    OptionalVerified {
        trusted_public_keys_hex: Vec<String>,
    },
    /// 严格强制模式：必须存在 `.wasm.sig.json` 且匹配至少一把可信 Ed25519 公钥（fail-closed）。
    RequireSignature {
        trusted_public_keys_hex: Vec<String>,
    },
}

/// 计算字节切片的小写 SHA-256 hex。
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 小写十六进制编码。
pub fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 解码严格十六进制字符串（拒绝奇数长度或非法字符）。
pub fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let trimmed = s.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err("hex string length must be even".to_string());
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for &[b0, b1] in pairs {
        let hi = hex_nibble(b0)?;
        let lo = hex_nibble(b1)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte: {b:#x}")),
    }
}

/// 使用 PKCS#8 DER 编码的 Ed25519 私钥对 `.wasm` 字节生成规范旁路签名清单。
pub fn sign_wasm_bytes_ed25519(
    pkcs8_der: &[u8],
    wasm_bytes: &[u8],
    key_id: Option<String>,
) -> Result<(WasmSignatureSidecar, String), WasmError> {
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_der)
        .map_err(|e| WasmError::Call(format!("无效 Ed25519 PKCS8 密钥: {e}")))?;
    let sig = key_pair.sign(wasm_bytes);
    let pk_hex = encode_hex(key_pair.public_key().as_ref());
    let sidecar = WasmSignatureSidecar {
        sha256: sha256_hex(wasm_bytes),
        signature_hex: encode_hex(sig.as_ref()),
        key_id,
    };
    Ok((sidecar, pk_hex))
}

/// 依据 [`WasmTrustPolicy`] 校验磁盘 `.wasm` 文件完整性与 Ed25519 签名（fail-closed）。
pub fn verify_wasm_file_signature(
    wasm_path: &Path,
    policy: &WasmTrustPolicy,
) -> Result<(), WasmError> {
    verify_wasm_file_signature_bytes(wasm_path, policy).map(|_| ())
}

/// 校验并返回已验签的 WASM 字节（供加载编译直接复用，消除验签→加载之间的 TOCTOU 双读窗口）。
pub fn verify_wasm_file_signature_bytes(
    wasm_path: &Path,
    policy: &WasmTrustPolicy,
) -> Result<Vec<u8>, WasmError> {
    let trusted_keys = match policy {
        WasmTrustPolicy::Off => {
            return std::fs::read(wasm_path).map_err(|e| {
                WasmError::Call(format!("读取 WASM 组件 {}: {e}", wasm_path.display()))
            });
        }
        WasmTrustPolicy::OptionalVerified {
            trusted_public_keys_hex,
        }
        | WasmTrustPolicy::RequireSignature {
            trusted_public_keys_hex,
        } => trusted_public_keys_hex,
    };

    let sidecar_path = sidecar_path_for(wasm_path);
    match std::fs::symlink_metadata(&sidecar_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(WasmError::Call(format!(
                    "WASM 签名清单非法（符号链接或非普通文件）: {}",
                    sidecar_path.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match policy {
                WasmTrustPolicy::RequireSignature { .. } => Err(WasmError::Call(format!(
                    "WASM 严格签名校验失败：缺少旁路签名清单 {}",
                    sidecar_path.display()
                ))),
                _ => std::fs::read(wasm_path).map_err(|e| {
                    WasmError::Call(format!("读取 WASM 组件 {}: {e}", wasm_path.display()))
                }),
            };
        }
        Err(e) => {
            return Err(WasmError::Call(format!(
                "读取 WASM 签名清单元数据失败 {}: {e}",
                sidecar_path.display()
            )));
        }
    }

    if trusted_keys.is_empty() {
        return Err(WasmError::Call(
            "WASM 签名校验失败：策略要求验签但未配置任何可信 Ed25519 公钥".to_string(),
        ));
    }

    let raw_sidecar = std::fs::read_to_string(&sidecar_path).map_err(|e| {
        WasmError::Call(format!(
            "读取 WASM 签名清单 {}: {e}",
            sidecar_path.display()
        ))
    })?;
    let sidecar: WasmSignatureSidecar = serde_json::from_str(&raw_sidecar).map_err(|e| {
        WasmError::Json(format!(
            "解析 WASM 签名清单 {}: {e}",
            sidecar_path.display()
        ))
    })?;

    let wasm_bytes = std::fs::read(wasm_path)
        .map_err(|e| WasmError::Call(format!("读取 WASM 组件 {}: {e}", wasm_path.display())))?;
    let actual_sha = sha256_hex(&wasm_bytes);
    if !actual_sha.eq_ignore_ascii_case(&sidecar.sha256) {
        return Err(WasmError::Call(format!(
            "WASM SHA-256 摘要不匹配（期望 {}，实际 {actual_sha}）",
            sidecar.sha256
        )));
    }

    let sig_bytes = decode_hex(&sidecar.signature_hex)
        .map_err(|e| WasmError::Call(format!("WASM 签名 hex 格式非法: {e}")))?;
    for pk_hex in trusted_keys {
        let Ok(pk_bytes) = decode_hex(pk_hex) else {
            continue;
        };
        if UnparsedPublicKey::new(&ED25519, &pk_bytes)
            .verify(&wasm_bytes, &sig_bytes)
            .is_ok()
        {
            return Ok(wasm_bytes);
        }
    }

    Err(WasmError::Call(format!(
        "WASM Ed25519 签名验证失败（key_id={:?}）：未命中任何可信公钥",
        sidecar.key_id
    )))
}

/// 返回 `.wasm` 对应的标准旁路签名清单路径（`<file>.wasm.sig.json`）。
pub fn sidecar_path_for(wasm_path: &Path) -> std::path::PathBuf {
    let mut os = wasm_path.as_os_str().to_os_string();
    os.push(".sig.json");
    std::path::PathBuf::from(os)
}

/// `@0.3.0 host-http` 宿主侧有界请求策略（默认 `DenyAll`）。
#[derive(Debug, Clone)]
pub struct HostHttpConfig {
    /// 出站域名白名单策略（复用 `zhuye_sandbox::EgressPolicy` 边界 matcher）。
    pub policy: EgressPolicy,
    /// 单次 HTTP 请求超时（默认 10s）。
    pub timeout: Duration,
    /// 响应体最大字节数（默认 512 KiB，超限截断并标记 `truncated: true`）。
    pub max_response_bytes: usize,
}

impl Default for HostHttpConfig {
    fn default() -> Self {
        Self {
            policy: EgressPolicy::DenyAll,
            timeout: Duration::from_secs(10),
            max_response_bytes: 512 * 1024,
        }
    }
}

impl HostHttpConfig {
    /// 基于指定域名白名单构造受控出站配置（空列表等价 `DenyAll`）。
    pub fn allowlist(domains: Vec<String>) -> Self {
        let cleaned: Vec<String> = domains
            .into_iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        let policy = if cleaned.is_empty() {
            EgressPolicy::DenyAll
        } else {
            EgressPolicy::Allowlist { domains: cleaned }
        };
        Self {
            policy,
            ..Default::default()
        }
    }

    /// 覆盖请求超时时间（为 0 时回落默认 10s，避免无限挂起）。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
        self
    }

    /// 覆盖响应体最大字节上限（为 0 时保留默认 512 KiB）。
    pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        if max_bytes > 0 {
            self.max_response_bytes = max_bytes;
        }
        self
    }

    /// 计算宿主策略与插件 manifest 声明域名列表的**安全交集**（默认拒绝）。
    ///
    /// 修复原因/依据：插件清单本身不可信，绝不能自行扩大宿主的出站域名白名单；
    /// 仅当宿主策略与插件声明同时允许某域名时，才向该插件实例放行 `host-http`。
    pub fn intersect_allowlist(&self, plugin_requested: &[String]) -> Self {
        let requested: Vec<String> = plugin_requested
            .iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        let policy = if requested.is_empty() {
            EgressPolicy::DenyAll
        } else {
            match &self.policy {
                EgressPolicy::DenyAll => EgressPolicy::DenyAll,
                EgressPolicy::AllowAll => EgressPolicy::Allowlist { domains: requested },
                EgressPolicy::Allowlist {
                    domains: host_domains,
                } => {
                    let host_policy = EgressPolicy::Allowlist {
                        domains: host_domains.clone(),
                    };
                    let req_policy = EgressPolicy::Allowlist {
                        domains: requested.clone(),
                    };
                    let normalize_probe = |dom: &str| -> Option<String> {
                        // 修复原因/依据：此前使用 trim_start_matches("*.") 会按字符集反复剥离任意数量的 '*' 与 '.'，
                        // 使 "*.*.example.com" / "..example.com" / "**example.com" 等畸形项被误当成合法域名放行。
                        let trimmed = dom.trim().trim_end_matches('.');
                        let probe = trimmed.strip_prefix("*.").unwrap_or(trimmed);
                        if probe.is_empty() || probe.contains('*') || probe.starts_with('.') {
                            return None;
                        }
                        Some(probe.to_string())
                    };
                    let mut effective = Vec::new();
                    for dom in &requested {
                        if let Some(probe) = normalize_probe(dom)
                            && host_policy.check(&probe).allowed
                            && !effective.contains(dom)
                        {
                            effective.push(dom.clone());
                        }
                    }
                    for dom in host_domains {
                        if let Some(probe) = normalize_probe(dom)
                            && req_policy.check(&probe).allowed
                            && !effective.contains(dom)
                        {
                            effective.push(dom.clone());
                        }
                    }
                    if effective.is_empty() {
                        EgressPolicy::DenyAll
                    } else {
                        EgressPolicy::Allowlist { domains: effective }
                    }
                }
            }
        };
        Self {
            policy,
            timeout: self.timeout,
            max_response_bytes: self.max_response_bytes,
        }
    }
}

/// 计算 URL 的规范源（协议、小写主机、默认或显式端口），用于判断重定向是否跨域。
fn url_origin(url: &reqwest::Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

/// 判断请求头在跨域重定向后是否允许继续透传。
///
/// 修复原因/依据：跨域跳转若继续携带 `Authorization` / `Cookie` / `x-api-key`
/// 或其他自定义敏感头，会导致凭据泄漏给第三方域名；仅保留无凭据语义的基础协商头。
fn is_cross_origin_safe_header(lower_name: &str, keep_body: bool) -> bool {
    matches!(
        lower_name,
        "accept" | "accept-language" | "accept-encoding" | "user-agent"
    ) || (keep_body && matches!(lower_name, "content-type" | "content-language"))
}

/// 判断策略是否通过显式 IP 字面量精确放行目标地址（不支持通配/AllowAll 隐式放行内网）。
fn is_explicit_ip_allowlisted(policy: &EgressPolicy, ip: &std::net::IpAddr) -> bool {
    match policy {
        EgressPolicy::Allowlist { domains } => domains.iter().any(|entry| {
            zhuye_tools::builtins::web::url_safety::parse_ip_literal(entry)
                .is_some_and(|allowed| allowed == *ip)
        }),
        EgressPolicy::DenyAll | EgressPolicy::AllowAll => false,
    }
}

/// 校验目标 URL 语法、协议与域名白名单，再执行 IP/DNS SSRF 防护并返回需钉定的解析地址。
async fn validate_and_resolve_url(
    url: &reqwest::Url,
    policy: &EgressPolicy,
) -> Result<Option<(String, Vec<std::net::SocketAddr>)>, String> {
    use zhuye_tools::builtins::web::url_safety::{
        is_blocked_host, is_blocked_ip, is_metadata_or_link_local_ip, parse_ip_literal,
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("仅允许 http/https URL，收到: {url}"));
    }
    let Some(host) = url.host_str() else {
        return Err(format!("无法解析 URL 主机名: {url}"));
    };
    let decision = policy.check(host);
    if !decision.allowed {
        return Err(format!("host-http 出站拦截: {}", decision.reason));
    }
    if let Some(ip) = parse_ip_literal(host) {
        // 云元数据与链路本地地址即使出现在显式白名单中也必须无条件阻断。
        if is_metadata_or_link_local_ip(&ip) {
            return Err(format!("host-http 拒绝云元数据/链路本地地址: {ip}"));
        }
        if is_blocked_ip(&ip) && !is_explicit_ip_allowlisted(policy, &ip) {
            return Err(format!("host-http 拒绝内网/保留地址: {ip}"));
        }
        return Ok(None);
    }
    if is_blocked_host(host) {
        return Err(format!("host-http 拒绝受禁主机名: {host}"));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("host-http DNS 解析失败 {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("host-http DNS 解析结果为空: {host}"));
    }
    for addr in &addrs {
        // 域名解析结果一律禁止落入内网/保留/元数据段，防止 DNS rebinding 绕过白名单。
        if is_blocked_ip(&addr.ip()) {
            return Err(format!(
                "host-http 拒绝解析到内网/保留地址: {host} -> {}",
                addr.ip()
            ));
        }
    }
    Ok(Some((host.to_string(), addrs)))
}

/// 在临时单线程 tokio runtime 中执行异步 HTTP 任务。
fn run_in_temp_rt<F>(fut: F) -> Result<String, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化 HTTP runtime 失败: {e}"))?;
    rt.block_on(fut)
}

/// 在宿主侧执行经过域名白名单、SSRF 防护、方法规范与体积上限约束的同步 HTTP 请求。
pub fn execute_host_http(
    cfg: &HostHttpConfig,
    method: &str,
    url: &str,
    headers_json: &str,
    body: &str,
) -> Result<String, String> {
    let initial_url =
        reqwest::Url::parse(url).map_err(|e| format!("host-http URL 解析失败 {url}: {e}"))?;
    if !matches!(initial_url.scheme(), "http" | "https") {
        return Err(format!("仅允许 http/https URL，收到: {url}"));
    }
    let Some(initial_host) = initial_url.host_str() else {
        return Err(format!("无法解析 URL 主机名: {url}"));
    };
    let decision = cfg.policy.check(initial_host);
    if !decision.allowed {
        return Err(format!("host-http 出站拦截: {}", decision.reason));
    }

    let req_method = match method.trim().to_ascii_uppercase().as_str() {
        "GET" => reqwest::Method::GET,
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "DELETE" => reqwest::Method::DELETE,
        "PATCH" => reqwest::Method::PATCH,
        "HEAD" => reqwest::Method::HEAD,
        other => return Err(format!("不支持的 HTTP 方法: {other}")),
    };

    let extra_headers: BTreeMap<String, String> = if headers_json.trim().is_empty() {
        BTreeMap::new()
    } else {
        serde_json::from_str(headers_json)
            .map_err(|e| format!("host-http headers-json 解析失败: {e}"))?
    };
    for (k, v) in &extra_headers {
        let kl = k.trim().to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "te"
                | "upgrade"
        ) || k.contains(['\r', '\n'])
            || v.contains(['\r', '\n'])
        {
            return Err(format!("host-http 拒绝受禁请求头: {k}"));
        }
    }

    let timeout = cfg.timeout;
    let max_bytes = cfg.max_response_bytes;
    let body_owned = body.to_string();
    let policy = cfg.policy.clone();

    let fut = execute_host_http_async(
        initial_url,
        req_method,
        extra_headers,
        body_owned,
        policy,
        timeout,
        max_bytes,
    );

    // 修复原因/依据：WASM 宿主函数常运行在 `spawn_blocking` 或测试 `current_thread` 运行时内；
    // 直接嵌套 `block_on` 会触发 tokio panic。无运行时上下文时直接在本线程运行，
    // 处于任意运行时上下文内时通过 `std::thread::scope` 隔离到独立线程执行临时 runtime。
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            s.spawn(move || run_in_temp_rt(fut))
                .join()
                .unwrap_or_else(|_| Err("host-http 异步执行线程 panic".to_string()))
        })
    } else {
        run_in_temp_rt(fut)
    }
}

async fn execute_host_http_async(
    initial_url: reqwest::Url,
    req_method: reqwest::Method,
    mut active_headers: BTreeMap<String, String>,
    mut current_body: String,
    policy: EgressPolicy,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    // 修复原因/依据：禁用自动重定向并逐跳执行 SSRF/白名单/DNS 钉定校验，
    // 同时仅在同一请求周期内复用 base_client（避免跨已销毁测试 runtime 复用连接池）。
    let base_client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        // 修复原因/依据：禁用环境代理，避免 reqwest 走 HTTP(S)_PROXY 绕过本地 DNS 校验与地址钉定。
        .no_proxy()
        .build()
        .map_err(|e| format!("构造 HTTP client 失败: {e}"))?;
    let mut current_url = initial_url;
    let mut current_method = req_method;
    let resp = {
        let mut final_resp = None;
        for _hop in 0..=5 {
            let pin = validate_and_resolve_url(&current_url, &policy).await?;
            let req_client = match pin {
                Some((domain, addrs)) => reqwest::Client::builder()
                    .timeout(timeout)
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .resolve_to_addrs(&domain, &addrs)
                    .build()
                    .map_err(|e| format!("构造钉定 HTTP client 失败: {e}"))?,
                None => base_client.clone(),
            };
            let mut builder = req_client
                .request(current_method.clone(), current_url.clone())
                .timeout(timeout);
            for (k, v) in &active_headers {
                builder = builder.header(k, v);
            }
            if !current_body.is_empty() {
                builder = builder.body(current_body.clone());
            }
            let r = builder
                .send()
                .await
                .map_err(|e| format!("host-http 请求失败: {e}"))?;
            if r.status().is_redirection()
                && let Some(loc) = r
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
            {
                let next = current_url
                    .join(loc)
                    .map_err(|e| format!("host-http 重定向 URL 无效: {e}"))?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(format!("host-http 拒绝非 http/https 重定向: {next}"));
                }
                if current_url.scheme() == "https" && next.scheme() == "http" {
                    return Err("host-http 拒绝 https 降级重定向至 http".to_string());
                }
                let Some(host) = next.host_str() else {
                    return Err(format!("host-http 重定向缺少 host: {next}"));
                };
                let dec = policy.check(host);
                if !dec.allowed {
                    return Err(format!("host-http 重定向被拦截: {}", dec.reason));
                }
                let status_code = r.status().as_u16();
                // 303 按 RFC 9110 规范保留 HEAD 方法，其余方法转为 GET 并清空请求体。
                if status_code == 303 {
                    if current_method != reqwest::Method::HEAD {
                        current_method = reqwest::Method::GET;
                    }
                    current_body.clear();
                } else if matches!(status_code, 301 | 302)
                    && current_method == reqwest::Method::POST
                {
                    current_method = reqwest::Method::GET;
                    current_body.clear();
                }
                if url_origin(&current_url) != url_origin(&next) {
                    let keep_body = !current_body.is_empty();
                    active_headers.retain(|k, _| {
                        is_cross_origin_safe_header(&k.trim().to_ascii_lowercase(), keep_body)
                    });
                } else if current_body.is_empty() {
                    active_headers.retain(|k, _| {
                        !matches!(
                            k.trim().to_ascii_lowercase().as_str(),
                            "content-type" | "content-language"
                        )
                    });
                }
                current_url = next;
                continue;
            }
            final_resp = Some(r);
            break;
        }
        final_resp.ok_or_else(|| "host-http 重定向次数超过上限".to_string())?
    };
    let status = resp.status().as_u16();
    let mut resp_headers = serde_json::Map::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(
                k.as_str().to_string(),
                serde_json::Value::String(s.to_string()),
            );
        }
    }
    let mut raw_bytes = Vec::new();
    let mut truncated = false;
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取 host-http 响应体失败: {e}"))?
    {
        let remaining = max_bytes.saturating_sub(raw_bytes.len());
        if chunk.len() > remaining {
            raw_bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        raw_bytes.extend_from_slice(&chunk);
    }
    let body_text = String::from_utf8_lossy(&raw_bytes).into_owned();
    serde_json::to_string(&serde_json::json!({
        "status": status,
        "headers": resp_headers,
        "body": body_text,
        "truncated": truncated,
    }))
    .map_err(|e| format!("序列化 host-http 响应失败: {e}"))
}

#[cfg(test)]
mod host_http_security_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn host_http_blocks_metadata_even_if_allowlisted_and_blocks_private_on_allow_all() {
        let meta_cfg = HostHttpConfig::allowlist(vec!["169.254.169.254".into()]);
        assert!(
            execute_host_http(&meta_cfg, "GET", "http://169.254.169.254/latest", "{}", "").is_err()
        );
        let open_cfg = HostHttpConfig {
            policy: EgressPolicy::AllowAll,
            ..Default::default()
        };
        assert!(execute_host_http(&open_cfg, "GET", "http://127.0.0.1:9/", "{}", "").is_err());
        assert!(execute_host_http(&open_cfg, "GET", "http://10.0.0.1/", "{}", "").is_err());
    }

    #[test]
    fn host_http_cross_origin_redirect_strips_sensitive_headers_and_303_preserves_head() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target.local_addr().unwrap();
        let captured_target = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_bg = captured_target.clone();
        let target_thread = std::thread::spawn(move || {
            let (mut s, _) = target.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            *captured_bg.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_thread = std::thread::spawn(move || {
            let (mut s, _) = origin.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 303 See Other\r\nLocation: http://{target_addr}/done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes());
        });

        // 两个回环地址端口不同，属于跨域重定向（origin 含端口）。
        let cfg = HostHttpConfig::allowlist(vec!["127.0.0.1".into()]);
        let headers = serde_json::json!({
            "Authorization": "Bearer top-secret",
            "Cookie": "sid=abc",
            "X-Api-Key": "secret-key",
            "X-Custom": "drop-me",
            "Accept": "text/plain"
        })
        .to_string();
        let raw = execute_host_http(
            &cfg,
            "HEAD",
            &format!("http://{origin_addr}/start"),
            &headers,
            "",
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["status"], 200);

        origin_thread.join().unwrap();
        target_thread.join().unwrap();
        let seen = captured_target.lock().unwrap().to_ascii_lowercase();
        assert!(
            seen.starts_with("head /done http/1.1\r\n"),
            "应保留 HEAD: {seen}"
        );
        assert!(
            !seen.contains("top-secret"),
            "跨域不得转发 Authorization: {seen}"
        );
        assert!(!seen.contains("sid=abc"), "跨域不得转发 Cookie: {seen}");
        assert!(
            !seen.contains("secret-key"),
            "跨域不得转发 X-Api-Key: {seen}"
        );
        assert!(
            !seen.contains("drop-me"),
            "跨域不得转发非安全自定义头: {seen}"
        );
        assert!(
            seen.contains("accept: text/plain"),
            "应保留安全协商头: {seen}"
        );
    }

    #[test]
    fn intersect_allowlist_rejects_malformed_wildcards() {
        let host = HostHttpConfig::allowlist(vec!["*.example.com".into()]);
        let merged = host.intersect_allowlist(&[
            "*.*.example.com".into(),
            "..example.com".into(),
            "**example.com".into(),
            "*.".into(),
            "api.example.com".into(),
        ]);
        assert!(merged.policy.check("api.example.com").allowed);
        assert!(!merged.policy.check("other.example.com").allowed);
        assert!(!merged.policy.check("example.com").allowed);
    }
}
