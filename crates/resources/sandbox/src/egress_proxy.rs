//! 本机回环 HTTP / HTTPS-CONNECT 出站白名单代理与 Credential Broker。
//!
//! 解决受沙箱子进程（`curl` / `git` / 包管理器等）两类安全需求：
//! 1. **域名前哨控制**：子进程环境变量注入 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY`
//!    指向仅绑定 `127.0.0.1:<ephemeral>` 的本地代理；所有非 [`EgressPolicy`] 放行的
//!    明文 HTTP 目标与 `CONNECT host:port` 隧道请求统一拦截并返回 `403 Forbidden`。
//! 2. **凭据零暴露（Credential Broker）**：沙箱环境构建时剥离敏感环境变量（见
//!    [`is_sensitive_env_key`]）；仅当出站明文请求的目标主机精确匹配已配置的授权域名时，
//!    由宿主代理侧剥除伪造头并注入真实认证请求头，子进程环境变量与记忆始终不可见明文秘钥。

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::egress::{EgressPolicy, host_of};
use crate::ip_safety::{
    is_blocked_hostname, is_blocked_ip, is_metadata_or_link_local_ip, parse_ip_literal,
};

/// Credential Broker 注入规则：仅对指定授权域名注入目标认证头。
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialBrokerRule {
    /// 允许注入该凭据的域名清单（遵循与 `EgressPolicy::Allowlist` 一致的边界匹配）。
    pub domains: Vec<String>,
    /// 注入的 HTTP 请求头名称（如 `Authorization` / `x-api-key`）。
    pub header_name: String,
    /// 真实认证头值（Debug 打印恒脱敏）。
    pub header_value: String,
}

impl fmt::Debug for CredentialBrokerRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialBrokerRule")
            .field("domains", &self.domains)
            .field("header_name", &self.header_name)
            .field("header_value", &"[REDACTED]")
            .finish()
    }
}

impl CredentialBrokerRule {
    /// 复用 [`EgressPolicy`] 域边界匹配规则判断是否授权给 `host` 注入此凭据。
    pub fn matches_host(&self, host: &str) -> bool {
        if self.domains.is_empty()
            || self.header_name.contains(['\r', '\n', ':'])
            || self.header_value.contains(['\r', '\n'])
        {
            return false;
        }
        EgressPolicy::Allowlist {
            domains: self.domains.clone(),
        }
        .check(host)
        .allowed
    }
}

/// 本地出站代理配置。
#[derive(Debug, Clone)]
pub struct EgressProxyConfig {
    /// 出站域名策略（Allowlist / DenyAll / AllowAll）。
    pub policy: EgressPolicy,
    /// 可选 Credential Broker 注入规则集合。
    pub credentials: Vec<CredentialBrokerRule>,
    /// 单次 HTTP 请求头读取上限（防头部洪泛 OOM）。
    pub max_header_bytes: usize,
}

impl Default for EgressProxyConfig {
    fn default() -> Self {
        Self {
            policy: EgressPolicy::DenyAll,
            credentials: Vec::new(),
            max_header_bytes: 64 * 1024,
        }
    }
}

/// 代理运行期统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EgressProxyStats {
    pub allowed: u64,
    pub blocked: u64,
    pub injected: u64,
}

#[derive(Default)]
struct ProxyCounters {
    allowed: AtomicU64,
    blocked: AtomicU64,
    injected: AtomicU64,
}

/// 判断环境变量名是否属于潜在敏感凭据（供沙箱进程剥离复用）。
pub fn is_sensitive_env_key(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase().replace('-', "_");
    // 修复原因/依据：此前清单遗漏 ACCESS_KEY / PASSWD / PASSPHRASE / COOKIE / APIKEY 等常见凭据键。
    upper.ends_with("_API_KEY")
        || upper.ends_with("_APIKEY")
        || upper.ends_with("_ACCESS_KEY")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_PASSWD")
        || upper.ends_with("_PWD")
        || upper.ends_with("_PASSPHRASE")
        || upper.ends_with("_PRIVATE_KEY")
        || upper.ends_with("_CREDENTIAL")
        || upper.ends_with("_CREDENTIALS")
        || upper.ends_with("_COOKIE")
        || matches!(
            upper.as_str(),
            "API_KEY"
                | "APIKEY"
                | "ACCESS_KEY"
                | "SECRET"
                | "TOKEN"
                | "AUTH_TOKEN"
                | "AUTHORIZATION"
                | "BEARER_TOKEN"
                | "AWS_SESSION_TOKEN"
                | "PASSWORD"
                | "PASSWD"
                | "PASSPHRASE"
                | "CREDENTIALS"
                | "COOKIE"
        )
}

/// 判断环境变量名是否属于动态链接器或脚本启动劫持键（外部 `.mcp.json` / LSP 配置注入时必须拦截）。
pub fn is_dangerous_spawn_env_key(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    // 修复原因/依据：外部配置的 user_env 此前直接透传给子进程，可能借 LD_PRELOAD / DYLD_* / BASH_ENV / NODE_OPTIONS 劫持执行。
    upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "LD_AUDIT"
                | "LD_DEBUG"
                | "LD_DEBUG_OUTPUT"
                | "BASH_ENV"
                | "ENV"
                | "PYTHONSTARTUP"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "RUBYOPT"
                | "RUBYLIB"
                | "PERL5OPT"
                | "PERL5LIB"
                | "NODE_OPTIONS"
                | "NODE_PATH"
                | "JAVA_TOOL_OPTIONS"
                | "JDK_JAVA_OPTIONS"
                | "_JAVA_OPTIONS"
        )
}

/// 正在运行的回环出站代理句柄；`Drop` 时自动关闭监听并清理后台 accept 循环。
pub struct EgressProxyHandle {
    addr: SocketAddr,
    counters: Arc<ProxyCounters>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl fmt::Debug for EgressProxyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressProxyHandle")
            .field("addr", &self.addr)
            .field("stats", &self.stats())
            .finish()
    }
}

const MAX_PROXY_CONCURRENT_CONNS: usize = 128;
const PROXY_HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const PROXY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const PROXY_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

impl EgressProxyHandle {
    /// 在 `127.0.0.1:0` 上启动本机回环 HTTP / `CONNECT` 出站代理。
    pub async fn start(config: EgressProxyConfig) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let counters = Arc::new(ProxyCounters::default());
        let counters_bg = Arc::clone(&counters);
        let cfg = Arc::new(config);
        let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_CONCURRENT_CONNS));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _)) => {
                                let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                                    // 修复原因/依据：连接数达上限时直接丢弃新连接，防本机慢连接耗尽宿主任务与 fd。
                                    drop(stream);
                                    continue;
                                };
                                let cfg = Arc::clone(&cfg);
                                let counters = Arc::clone(&counters_bg);
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let _ = handle_client(stream, cfg, counters).await;
                                });
                            }
                            // 修复原因/依据：瞬态 accept 错误（如 EMFILE / ECONNABORTED）不得永久终止代理循环。
                            Err(_) => {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            addr,
            counters,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    /// 监听的回环地址。
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 标准代理 URL（如 `http://127.0.0.1:54321`）。
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 供沙箱子进程注入的标准大小写代理环境变量列表（显式清空 `NO_PROXY`/`no_proxy` 防绕过）。
    pub fn env_pairs(&self) -> [(&'static str, String); 8] {
        let url = self.proxy_url();
        [
            ("HTTP_PROXY", url.clone()),
            ("HTTPS_PROXY", url.clone()),
            ("ALL_PROXY", url.clone()),
            ("http_proxy", url.clone()),
            ("https_proxy", url.clone()),
            ("all_proxy", url),
            ("NO_PROXY", String::new()),
            ("no_proxy", String::new()),
        ]
    }

    /// 读取当前放行 / 拦截 / 凭据注入计数快照。
    pub fn stats(&self) -> EgressProxyStats {
        EgressProxyStats {
            allowed: self.counters.allowed.load(Ordering::Relaxed),
            blocked: self.counters.blocked.load(Ordering::Relaxed),
            injected: self.counters.injected.load(Ordering::Relaxed),
        }
    }

    /// 主动关闭代理（`Drop` 亦会触发）。
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for EgressProxyHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn handle_client(
    mut client: TcpStream,
    cfg: Arc<EgressProxyConfig>,
    counters: Arc<ProxyCounters>,
) -> io::Result<()> {
    let (raw_head, leftover) = match tokio::time::timeout(
        PROXY_HEAD_TIMEOUT,
        read_http_head(&mut client, cfg.max_header_bytes),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            let _ = write_error_response(&mut client, 400, "Bad Request", &err.to_string()).await;
            return Ok(());
        }
        Err(_) => {
            let _ =
                write_error_response(&mut client, 408, "Request Timeout", "header read timeout")
                    .await;
            return Ok(());
        }
    };

    let head_str = match std::str::from_utf8(&raw_head) {
        Ok(s) => s,
        Err(_) => {
            let _ = write_error_response(&mut client, 400, "Bad Request", "non-utf8 headers").await;
            return Ok(());
        }
    };
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1");
    // 修复原因/依据：拒绝多余 token 或控制字符，防止 CRLF / 请求行注入走私。
    let has_ctl = |s: &str| s.bytes().any(|b| b < 0x20 || b == 0x7f);
    if method.is_empty()
        || target.is_empty()
        || parts.next().is_some()
        || has_ctl(method)
        || has_ctl(target)
        || has_ctl(version)
        || !version.starts_with("HTTP/1.")
    {
        let _ =
            write_error_response(&mut client, 400, "Bad Request", "malformed request line").await;
        return Ok(());
    }

    let raw_headers: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    // 修复原因/依据：所有转发头行一律校验控制字符（禁裸 \r/\n/\0 等 CTL，保留 HTAB 0x09）与合法头名，
    // 防止代理将畸形头行透传给上游造成 HTTP 头部走私。
    let has_header_ctl = |s: &str| s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f);
    let mut connection_hop_headers: Vec<String> = Vec::new();
    for line in &raw_headers {
        if has_header_ctl(line) {
            let _ = write_error_response(
                &mut client,
                400,
                "Bad Request",
                "control character in header line",
            )
            .await;
            return Ok(());
        }
        let Some((name, value)) = line.split_once(':') else {
            let _ = write_error_response(&mut client, 400, "Bad Request", "malformed header line")
                .await;
            return Ok(());
        };
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() || trimmed_name.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            let _ =
                write_error_response(&mut client, 400, "Bad Request", "invalid header name").await;
            return Ok(());
        }
        if trimmed_name.eq_ignore_ascii_case("Connection") {
            for token in value.split(',') {
                let t = token.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    if matches!(t.as_str(), "content-length" | "transfer-encoding") {
                        let _ = write_error_response(
                            &mut client,
                            400,
                            "Bad Request",
                            "forbidden framing header in Connection",
                        )
                        .await;
                        return Ok(());
                    }
                    if !connection_hop_headers.contains(&t) {
                        connection_hop_headers.push(t);
                    }
                }
            }
        }
    }
    // 修复原因/依据：多个 Host 头会导致代理与上游对目标主机解析不一致（Host 混淆/走私）。
    if count_header(&raw_headers, "Host") > 1 {
        let _ =
            write_error_response(&mut client, 400, "Bad Request", "duplicate Host header").await;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, dial_addr) = match parse_connect_target(target) {
            Some(pair) => pair,
            None => {
                let _ =
                    write_error_response(&mut client, 400, "Bad Request", "invalid CONNECT target")
                        .await;
                return Ok(());
            }
        };
        let decision = cfg.policy.check(&host);
        if !decision.allowed {
            counters.blocked.fetch_add(1, Ordering::Relaxed);
            let _ = write_error_response(&mut client, 403, "Forbidden", &decision.reason).await;
            return Ok(());
        }
        let mut upstream = match resolve_and_connect_upstream(&host, &dial_addr, &cfg.policy).await
        {
            Ok(s) => s,
            Err((code, reason, msg)) => {
                if code == 403 {
                    counters.blocked.fetch_add(1, Ordering::Relaxed);
                }
                let _ = write_error_response(&mut client, code, reason, &msg).await;
                return Ok(());
            }
        };
        counters.allowed.fetch_add(1, Ordering::Relaxed);
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        if !leftover.is_empty() {
            tokio::time::timeout(PROXY_IDLE_TIMEOUT, upstream.write_all(&leftover))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy write timeout"))??;
        }
        let _ = relay_with_idle_timeout(&mut client, &mut upstream, PROXY_IDLE_TIMEOUT).await;
        return Ok(());
    }

    // 修复原因/依据：拒绝重复 Content-Length 或同时出现 Transfer-Encoding 与 Content-Length，防 HTTP 请求走私。
    let cl_count = count_header(&raw_headers, "Content-Length");
    if cl_count > 1 {
        let _ = write_error_response(
            &mut client,
            400,
            "Bad Request",
            "duplicate Content-Length header",
        )
        .await;
        return Ok(());
    }
    if find_header(&raw_headers, "Transfer-Encoding").is_some() && cl_count > 0 {
        let _ = write_error_response(
            &mut client,
            400,
            "Bad Request",
            "conflicting Transfer-Encoding and Content-Length",
        )
        .await;
        return Ok(());
    }

    // 明文 HTTP 代理：解析 URL 宿主并执行出站白名单 + Credential Broker 头注入。
    let host_hdr = find_header(&raw_headers, "Host");
    let Some(parsed) = parse_http_target(target, host_hdr) else {
        let _ = write_error_response(
            &mut client,
            400,
            "Bad Request",
            "cannot resolve target host",
        )
        .await;
        return Ok(());
    };
    let decision = cfg.policy.check(&parsed.host);
    if !decision.allowed {
        counters.blocked.fetch_add(1, Ordering::Relaxed);
        let _ = write_error_response(&mut client, 403, "Forbidden", &decision.reason).await;
        return Ok(());
    }

    let mut upstream =
        match resolve_and_connect_upstream(&parsed.host, &parsed.dial_addr, &cfg.policy).await {
            Ok(s) => s,
            Err((code, reason, msg)) => {
                if code == 403 {
                    counters.blocked.fetch_add(1, Ordering::Relaxed);
                }
                let _ = write_error_response(&mut client, code, reason, &msg).await;
                return Ok(());
            }
        };
    counters.allowed.fetch_add(1, Ordering::Relaxed);

    // 确定待注入凭据规则，并提前剥除代理头、客户端 Host、RFC 9110 hop-by-hop 头及待替换认证头防止伪造或混淆。
    let matching_creds: Vec<&CredentialBrokerRule> = cfg
        .credentials
        .iter()
        .filter(|rule| rule.matches_host(&parsed.host))
        .collect();
    let mut outbound = format!("{method} {} {version}\r\n", parsed.origin_path);
    for line in &raw_headers {
        let Some((name, _value)) = line.split_once(':') else {
            continue;
        };
        let trimmed = name.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "proxy-connection" | "proxy-authorization" | "connection" | "host"
        ) || connection_hop_headers.iter().any(|h| h == &lower)
        {
            continue;
        }
        // 修复原因/依据：只要命中任何 CredentialBrokerRule，就先剔除子进程自带同名认证头再注入宿主密钥。
        if matching_creds
            .iter()
            .any(|rule| rule.header_name.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        outbound.push_str(line);
        outbound.push_str("\r\n");
    }
    // 统一用解析后的目标权威覆盖出站 Host，杜绝 absolute-form URI 与 Host 头不一致。
    outbound.push_str(&format!("Host: {}\r\n", parsed.host_header));
    for rule in matching_creds {
        outbound.push_str(&format!("{}: {}\r\n", rule.header_name, rule.header_value));
        counters.injected.fetch_add(1, Ordering::Relaxed);
    }
    outbound.push_str("Connection: close\r\n\r\n");

    tokio::time::timeout(PROXY_IDLE_TIMEOUT, upstream.write_all(outbound.as_bytes()))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy write timeout"))??;
    if !leftover.is_empty() {
        tokio::time::timeout(PROXY_IDLE_TIMEOUT, upstream.write_all(&leftover))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy write timeout"))??;
    }
    let _ = relay_with_idle_timeout(&mut client, &mut upstream, PROXY_IDLE_TIMEOUT).await;
    Ok(())
}

async fn resolve_and_connect_upstream(
    host: &str,
    dial_addr: &str,
    policy: &EgressPolicy,
) -> Result<TcpStream, (u16, &'static str, String)> {
    let port: u16 = dial_addr
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .ok_or_else(|| (400, "Bad Request", format!("invalid port in {dial_addr}")))?;
    let deadline = tokio::time::Instant::now() + PROXY_CONNECT_TIMEOUT;

    let validated_addrs: Vec<SocketAddr> = if let Some(ip) = parse_ip_literal(host) {
        // 云元数据与链路本地地址即使出现在显式白名单中也必须阻断。
        if is_metadata_or_link_local_ip(&ip) {
            return Err((
                403,
                "Forbidden",
                format!("egress blocked metadata/link-local ip: {ip}"),
            ));
        }
        if is_blocked_ip(&ip) && !is_explicit_ip_allowlisted(policy, &ip) {
            return Err((
                403,
                "Forbidden",
                format!("egress blocked internal/reserved ip: {ip}"),
            ));
        }
        vec![SocketAddr::new(ip, port)]
    } else {
        if is_blocked_hostname(host) {
            return Err((403, "Forbidden", format!("egress blocked host: {host}")));
        }
        let addrs: Vec<SocketAddr> =
            tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| {
                    (
                        504,
                        "Gateway Timeout",
                        "upstream dns resolve timeout".to_string(),
                    )
                })?
                .map_err(|e| {
                    (
                        502,
                        "Bad Gateway",
                        format!("upstream dns resolve failed: {e}"),
                    )
                })?
                .collect();
        if addrs.is_empty() {
            return Err((
                502,
                "Bad Gateway",
                "upstream dns resolved empty".to_string(),
            ));
        }
        for addr in &addrs {
            // 修复原因/依据：域名解析结果一律禁止落入内网/保留/元数据段，防止 DNS rebinding 绕过白名单。
            if is_blocked_ip(&addr.ip()) {
                return Err((
                    403,
                    "Forbidden",
                    format!("egress blocked resolved ip: {}", addr.ip()),
                ));
            }
        }
        addrs
    };

    let mut last_err = String::from("no validated address");
    for addr in validated_addrs {
        match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = err.to_string(),
            Err(_) => {
                return Err((
                    504,
                    "Gateway Timeout",
                    "upstream connect timeout".to_string(),
                ));
            }
        }
    }
    Err((
        502,
        "Bad Gateway",
        format!("upstream connect failed: {last_err}"),
    ))
}

async fn relay_with_idle_timeout(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    idle_timeout: std::time::Duration,
) -> io::Result<()> {
    let mut c_buf = vec![0u8; 8192];
    let mut u_buf = vec![0u8; 8192];
    let mut c_eof = false;
    let mut u_eof = false;
    let mut deadline = tokio::time::Instant::now() + idle_timeout;

    loop {
        if c_eof && u_eof {
            return Ok(());
        }
        tokio::select! {
            res = client.read(&mut c_buf), if !c_eof => {
                match res {
                    Ok(0) => {
                        c_eof = true;
                        let _ = upstream.shutdown().await;
                    }
                    Ok(n) => {
                        tokio::time::timeout(idle_timeout, upstream.write_all(&c_buf[..n]))
                            .await
                            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy write timeout"))??;
                        deadline = tokio::time::Instant::now() + idle_timeout;
                    }
                    Err(e) => return Err(e),
                }
            }
            res = upstream.read(&mut u_buf), if !u_eof => {
                match res {
                    Ok(0) => {
                        u_eof = true;
                        let _ = client.shutdown().await;
                    }
                    Ok(n) => {
                        tokio::time::timeout(idle_timeout, client.write_all(&u_buf[..n]))
                            .await
                            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy write timeout"))??;
                        deadline = tokio::time::Instant::now() + idle_timeout;
                    }
                    Err(e) => return Err(e),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "proxy idle timeout"));
            }
        }
    }
}

fn count_header(headers: &[&str], target: &str) -> usize {
    headers
        .iter()
        .filter(|line| {
            line.split_once(':')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(target))
        })
        .count()
}

fn is_explicit_ip_allowlisted(policy: &EgressPolicy, ip: &IpAddr) -> bool {
    match policy {
        EgressPolicy::Allowlist { domains } => domains
            .iter()
            .any(|entry| parse_ip_literal(entry).is_some_and(|allowed| allowed == *ip)),
        EgressPolicy::DenyAll | EgressPolicy::AllowAll => false,
    }
}

struct ParsedHttpTarget {
    host: String,
    host_header: String,
    dial_addr: String,
    origin_path: String,
}

fn parse_connect_target(target: &str) -> Option<(String, String)> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let host = host_of(target)?;
    let dial_addr = if target.starts_with('[') {
        if target.contains("]:") {
            target.to_string()
        } else {
            format!("{target}:443")
        }
    } else if target.contains(':') {
        target.to_string()
    } else {
        format!("{target}:443")
    };
    Some((host, dial_addr))
}

fn parse_http_target(target: &str, host_header: Option<&str>) -> Option<ParsedHttpTarget> {
    // 修复原因/依据：非 CONNECT 分支仅建立裸 TCP 连接；若接受 https:// 会把注入的凭据以明文发往 443 端口。
    if let Some((scheme, after_scheme)) = target.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let default_port = 80;
        let split_at = after_scheme
            .find(['/', '?', '#', '\\'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..split_at];
        let tail = &after_scheme[split_at..];
        let origin_path = if tail.is_empty() {
            "/".to_string()
        } else if tail.starts_with('/') {
            tail.to_string()
        } else {
            format!("/{tail}")
        };
        let host = host_of(target)?;
        let dial_addr = format_dial_addr(authority, default_port)?;
        return Some(ParsedHttpTarget {
            host,
            host_header: strip_userinfo(authority).to_string(),
            dial_addr,
            origin_path,
        });
    }
    let hdr = host_header?.trim();
    let host = host_of(hdr)?;
    let dial_addr = format_dial_addr(hdr, 80)?;
    if !target.starts_with('/') {
        return None;
    }
    Some(ParsedHttpTarget {
        host,
        host_header: strip_userinfo(hdr).to_string(),
        dial_addr,
        origin_path: target.to_string(),
    })
}

fn strip_userinfo(authority: &str) -> &str {
    match authority.rfind('@') {
        Some(idx) => &authority[idx + 1..],
        None => authority,
    }
}

fn format_dial_addr(authority: &str, default_port: u16) -> Option<String> {
    let clean = strip_userinfo(authority).trim();
    if clean.is_empty() {
        return None;
    }
    if clean.starts_with('[') {
        if clean.contains("]:") {
            Some(clean.to_string())
        } else {
            Some(format!("{clean}:{default_port}"))
        }
    } else if clean.contains(':') {
        Some(clean.to_string())
    } else {
        Some(format!("{clean}:{default_port}"))
    }
}

fn find_header<'a>(headers: &[&'a str], target: &str) -> Option<&'a str> {
    headers.iter().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case(target)
            .then_some(value.trim())
    })
}

async fn read_http_head(
    stream: &mut TcpStream,
    max_bytes: usize,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let leftover = buf.split_off(pos + 4);
            return Ok((buf, leftover));
        }
        if buf.len() >= max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers exceed cap",
            ));
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        let to_read = remaining.min(tmp.len());
        let n = stream.read(&mut tmp[..to_read]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof before end of headers",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_error_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &str,
) -> io::Result<()> {
    let payload = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(payload.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex as AsyncMutex;

    async fn read_full_http_request(stream: &mut TcpStream) -> String {
        let mut buf = vec![0u8; 4096];
        let mut total = Vec::new();
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            total.extend_from_slice(&buf[..n]);
            if find_header_end(&total).is_some() {
                break;
            }
        }
        String::from_utf8_lossy(&total).into_owned()
    }

    #[tokio::test]
    async fn proxy_allows_domain_injects_broker_credential_and_blocks_disallowed() {
        let captured = Arc::new(AsyncMutex::new(Vec::<String>::new()));
        let captured_bg = Arc::clone(&captured);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                let captured_bg = Arc::clone(&captured_bg);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut s).await;
                    captured_bg.lock().await.push(req);
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let proxy = EgressProxyHandle::start(EgressProxyConfig {
            policy: EgressPolicy::Allowlist {
                domains: vec!["127.0.0.1".into()],
            },
            credentials: vec![CredentialBrokerRule {
                domains: vec!["127.0.0.1".into()],
                header_name: "Authorization".into(),
                header_value: "Bearer brokered-real-secret".into(),
            }],
            ..Default::default()
        })
        .await
        .unwrap();

        // 1. 白名单域名放行 HTTP，并剥除伪造认证头改为注入真实 Credential Broker 头。
        let mut c1 = TcpStream::connect(proxy.addr()).await.unwrap();
        let req1 = format!(
            "GET http://{upstream_addr}/v1/data HTTP/1.1\r\nHost: {upstream_addr}\r\nAuthorization: Bearer fake-child-hdr\r\n\r\n"
        );
        c1.write_all(req1.as_bytes()).await.unwrap();
        let mut resp1 = String::new();
        c1.read_to_string(&mut resp1).await.unwrap();
        assert!(resp1.starts_with("HTTP/1.1 200 OK"), "{resp1}");
        assert!(resp1.ends_with("ok"), "{resp1}");

        let seen = captured.lock().await;
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("GET /v1/data HTTP/1.1\r\n"));
        assert!(seen[0].contains("Authorization: Bearer brokered-real-secret"));
        assert!(!seen[0].contains("fake-child-hdr"));

        // 2. 非白名单域名（HTTP 与 CONNECT）一律 403 Forbidden，绝不泄密。
        let mut c2 = TcpStream::connect(proxy.addr()).await.unwrap();
        c2.write_all(
            b"GET http://evil.example.com/steal HTTP/1.1\r\nHost: evil.example.com\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp2 = String::new();
        c2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden"), "{resp2}");

        let mut c3 = TcpStream::connect(proxy.addr()).await.unwrap();
        c3.write_all(
            b"CONNECT evil.example.com:443 HTTP/1.1\r\nHost: evil.example.com:443\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp3 = String::new();
        c3.read_to_string(&mut resp3).await.unwrap();
        assert!(resp3.starts_with("HTTP/1.1 403 Forbidden"), "{resp3}");

        // 3. 白名单 CONNECT 隧道打通。
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let (mut s, _) = echo_listener.accept().await.unwrap();
            let mut b = [0u8; 5];
            s.read_exact(&mut b).await.unwrap();
            s.write_all(&b).await.unwrap();
        });
        let mut c4 = TcpStream::connect(proxy.addr()).await.unwrap();
        c4.write_all(
            format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let mut head = [0u8; 128];
        let n = c4.read(&mut head).await.unwrap();
        let head_s = std::str::from_utf8(&head[..n]).unwrap();
        assert!(head_s.contains("200 Connection Established"), "{head_s}");
        c4.write_all(b"hello").await.unwrap();
        let mut echoed = [0u8; 5];
        c4.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");

        let stats = proxy.stats();
        assert_eq!(stats.allowed, 2);
        assert_eq!(stats.blocked, 2);
        assert_eq!(stats.injected, 1);

        echo_task.abort();
        server.abort();
    }

    #[test]
    fn sensitive_env_key_detection_and_credential_debug_redaction() {
        assert!(is_sensitive_env_key("OPENAI_API_KEY"));
        assert!(is_sensitive_env_key("github_token"));
        assert!(is_sensitive_env_key("AWS_SECRET"));
        assert!(!is_sensitive_env_key("PATH"));
        assert!(!is_sensitive_env_key("HOME"));

        let rule = CredentialBrokerRule {
            domains: vec!["api.github.com".into()],
            header_name: "Authorization".into(),
            header_value: "Bearer top-secret-value".into(),
        };
        let dbg = format!("{rule:?}");
        assert!(
            !dbg.contains("top-secret-value"),
            "Debug 不得泄漏凭据: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"));
        assert!(rule.matches_host("api.github.com"));
        assert!(!rule.matches_host("evil-github.com"));
    }

    #[tokio::test]
    async fn proxy_rejects_duplicate_host_and_overwrites_mismatched_host() {
        let captured = Arc::new(AsyncMutex::new(Vec::<String>::new()));
        let captured_bg = Arc::clone(&captured);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                let captured_bg = Arc::clone(&captured_bg);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut s).await;
                    captured_bg.lock().await.push(req);
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let proxy = EgressProxyHandle::start(EgressProxyConfig {
            policy: EgressPolicy::Allowlist {
                domains: vec!["127.0.0.1".into()],
            },
            ..Default::default()
        })
        .await
        .unwrap();

        // 1. 重复 Host 头必须返回 400 Bad Request。
        let mut c1 = TcpStream::connect(proxy.addr()).await.unwrap();
        c1.write_all(
            format!(
                "GET http://{upstream_addr}/dup HTTP/1.1\r\nHost: {upstream_addr}\r\nHost: evil.example.com\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp1 = String::new();
        c1.read_to_string(&mut resp1).await.unwrap();
        assert!(resp1.starts_with("HTTP/1.1 400 Bad Request"), "{resp1}");

        // 2. 单个伪造 Host 头必须被覆盖为请求行目标权威。
        let mut c2 = TcpStream::connect(proxy.addr()).await.unwrap();
        c2.write_all(
            format!("GET http://{upstream_addr}/ok HTTP/1.1\r\nHost: spoofed.example.com\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp2 = String::new();
        c2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 200 OK"), "{resp2}");

        let seen = captured.lock().await;
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].contains(&format!("Host: {upstream_addr}\r\n")),
            "出站 Host 应被覆盖为目标权威: {}",
            seen[0]
        );
        assert!(!seen[0].contains("spoofed.example.com"), "{}", seen[0]);

        server.abort();
    }

    #[tokio::test]
    async fn proxy_blocks_ssrf_loopback_on_allow_all_and_metadata_on_allowlist() {
        let open_proxy = EgressProxyHandle::start(EgressProxyConfig {
            policy: EgressPolicy::AllowAll,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut c1 = TcpStream::connect(open_proxy.addr()).await.unwrap();
        c1.write_all(b"GET http://127.0.0.1:9/x HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n")
            .await
            .unwrap();
        let mut resp1 = String::new();
        c1.read_to_string(&mut resp1).await.unwrap();
        assert!(resp1.starts_with("HTTP/1.1 403 Forbidden"), "{resp1}");

        let meta_proxy = EgressProxyHandle::start(EgressProxyConfig {
            policy: EgressPolicy::Allowlist {
                domains: vec!["169.254.169.254".into()],
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let mut c2 = TcpStream::connect(meta_proxy.addr()).await.unwrap();
        c2.write_all(
            b"GET http://169.254.169.254/latest HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp2 = String::new();
        c2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden"), "{resp2}");
    }

    #[tokio::test]
    async fn env_pairs_clears_no_proxy_and_head_read_respects_cap() {
        let proxy = EgressProxyHandle::start(EgressProxyConfig::default())
            .await
            .unwrap();
        let pairs = proxy.env_pairs();
        assert!(pairs.iter().any(|(k, v)| *k == "NO_PROXY" && v.is_empty()));
        assert!(pairs.iter().any(|(k, v)| *k == "no_proxy" && v.is_empty()));

        // 验证 read_http_head 不会读超 max_bytes。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let err = read_http_head(&mut s, 16).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET http://example.com/very-long-path HTTP/1.1\r\nHost: example.com\r\n\r\n",
            )
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_rejects_ctl_duplicate_cl_and_strips_connection_hop_headers() {
        let captured = Arc::new(AsyncMutex::new(Vec::<String>::new()));
        let captured_bg = Arc::clone(&captured);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                let captured_bg = Arc::clone(&captured_bg);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut s).await;
                    captured_bg.lock().await.push(req);
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let proxy = EgressProxyHandle::start(EgressProxyConfig {
            policy: EgressPolicy::Allowlist {
                domains: vec!["127.0.0.1".into()],
            },
            ..Default::default()
        })
        .await
        .unwrap();

        // 1. 请求头含裸 \0 控制字符 → 400。
        let mut c1 = TcpStream::connect(proxy.addr()).await.unwrap();
        c1.write_all(
            format!("GET http://{upstream_addr}/a HTTP/1.1\r\nHost: {upstream_addr}\r\nX-Bad: a\0b\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r1 = String::new();
        c1.read_to_string(&mut r1).await.unwrap();
        assert!(r1.starts_with("HTTP/1.1 400 Bad Request"), "{r1}");

        // 2. 重复 Content-Length → 400。
        let mut c2 = TcpStream::connect(proxy.addr()).await.unwrap();
        c2.write_all(
            format!("POST http://{upstream_addr}/b HTTP/1.1\r\nHost: {upstream_addr}\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r2 = String::new();
        c2.read_to_string(&mut r2).await.unwrap();
        assert!(r2.starts_with("HTTP/1.1 400 Bad Request"), "{r2}");

        // 3. Connection 点名 framing 头 Content-Length → 400。
        let mut c3 = TcpStream::connect(proxy.addr()).await.unwrap();
        c3.write_all(
            format!("POST http://{upstream_addr}/c HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: Content-Length\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r3 = String::new();
        c3.read_to_string(&mut r3).await.unwrap();
        assert!(r3.starts_with("HTTP/1.1 400 Bad Request"), "{r3}");

        // 4. Connection 点名自定义逐跳头 → 上游不得收到该头。
        let mut c4 = TcpStream::connect(proxy.addr()).await.unwrap();
        c4.write_all(
            format!(
                "GET http://{upstream_addr}/d HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: X-Secret-Hop, keep-alive\r\nX-Secret-Hop: drop\r\nX-Keep: yes\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut r4 = String::new();
        c4.read_to_string(&mut r4).await.unwrap();
        assert!(r4.starts_with("HTTP/1.1 200 OK"), "{r4}");

        let seen = captured.lock().await;
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].contains("X-Secret-Hop"), "{}", seen[0]);
        assert!(!seen[0].contains("drop"), "{}", seen[0]);
        assert!(seen[0].contains("X-Keep: yes"), "{}", seen[0]);

        server.abort();
    }
}
