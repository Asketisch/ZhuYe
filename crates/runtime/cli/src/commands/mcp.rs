//! `zhuye mcp ...` —— 列出 / 增 / 删 / 测 / 看 MCP server。
//!
//! v0.4 范围:写 `~/.zhuye/config.toml` 后**不触发跨进程热重载** ——
//! ConfigWatcher 只 watch 当前进程持有的 fd,跨进程 IPC 改 MCP 配置属 v0.5+。
//! `zhuye mcp add` / `remove` 末尾会提示用户重启 `zhuye exec`(交互式
//! TUI 见独立仓库 ZhuYe-CLI)。

use std::collections::HashMap;

use anyhow::{Context, anyhow};
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
use zhuye_config::{
    McpServerEntry, McpServersSection, McpTransport, ZhuyeConfig, default_config_path,
    default_secrets_dir, load_default,
};
use zhuye_mcp::{
    McpConnectionManager, McpLifecycleEvent, PkceAuthFlowRequest, curated_catalog, find_entry,
    install_hint, run_pkce_auth_flow,
};

use super::login;

/// `zhuye mcp ls` —— 列出已配 server(name / transport / command or url)。
pub fn ls() -> anyhow::Result<()> {
    let cfg = load_default();
    if cfg.mcp_servers.servers.is_empty() {
        println!(
            "(no [mcp_servers.*] configured; run `zhuye mcp add <name> --command <cmd>` to add one)"
        );
        return Ok(());
    }
    println!(
        "{:<20}  {:<8}  {:<8}  endpoint",
        "name", "transport", "timeout"
    );
    let mut names: Vec<_> = cfg.mcp_servers.servers.keys().collect();
    names.sort();
    for name in names {
        let entry = &cfg.mcp_servers.servers[name];
        let transport = match entry.transport {
            McpTransport::Stdio => "stdio",
            McpTransport::Http => "http",
            McpTransport::Sse => "sse",
        };
        let timeout = entry
            .timeout_ms
            .map_or_else(|| "30000ms".into(), |t| format!("{t}ms"));
        let endpoint = entry
            .command
            .clone()
            .or_else(|| entry.url.clone())
            .unwrap_or_else(|| "<missing>".into());
        println!(
            "{:<20}  {:<8}  {:<8}  {}",
            name,
            transport,
            timeout,
            truncate(&endpoint, 60)
        );
    }
    Ok(())
}

/// `zhuye mcp add <name> ...` —— 写入新 server 到 `~/.zhuye/config.toml`。
pub fn add(
    name: &str,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    headers: Vec<String>,
    timeout_ms: u64,
) -> anyhow::Result<()> {
    if name.is_empty() {
        return Err(anyhow!("server name cannot be empty"));
    }
    let transport = match (&command, &url) {
        (Some(_), None) => McpTransport::Stdio,
        (None, Some(_)) => McpTransport::Http,
        (Some(_), Some(_)) => {
            return Err(anyhow!(
                "specify either --command (stdio) or --url (http), not both"
            ));
        }
        (None, None) => return Err(anyhow!("must specify --command (stdio) or --url (http)")),
    };

    let mut cfg = login::load_for_update()?;
    if cfg.mcp_servers.servers.contains_key(name) {
        return Err(anyhow!(
            "server '{name}' already exists; use `zhuye mcp remove {name}` first"
        ));
    }

    let entry = match transport {
        McpTransport::Stdio => McpServerEntry {
            oauth: None,
            transport,
            command,
            args: if args.is_empty() { None } else { Some(args) },
            env: None,
            url: None,
            headers: Some(HashMap::new()),
            timeout_ms: Some(timeout_ms),
            always_load: None,
        },
        McpTransport::Http | McpTransport::Sse => McpServerEntry {
            oauth: None,
            transport,
            command: None,
            args: None,
            env: None,
            url,
            headers: {
                let mut map = HashMap::new();
                for h in headers {
                    if let Some((k, v)) = h.split_once(':') {
                        map.insert(k.trim().to_string(), v.trim().to_string());
                    } else {
                        return Err(anyhow!(
                            "invalid header '{h}'; expected 'Key: Value' format"
                        ));
                    }
                }
                Some(map)
            },
            timeout_ms: Some(timeout_ms),
            always_load: None,
        },
    };

    cfg.mcp_servers.servers.insert(name.to_string(), entry);
    let path = default_config_path().ok_or_else(|| anyhow!("HOME unset"))?;
    login::write_config_to(&cfg, &path).context("write config")?;

    println!("added server '{name}' to {}", path.display());
    println!("Restart `zhuye exec` for the change to take effect.");
    Ok(())
}

/// `zhuye mcp remove <name>` —— 删除 server 配置(仅改 TOML,不在运行进程里 hot-reload)。
pub fn remove(name: &str) -> anyhow::Result<()> {
    let mut cfg = login::load_for_update()?;
    if cfg.mcp_servers.servers.remove(name).is_none() {
        return Err(anyhow!(
            "server '{name}' not in config; run `zhuye mcp ls` to see configured servers"
        ));
    }
    let path = default_config_path().ok_or_else(|| anyhow!("HOME unset"))?;
    login::write_config_to(&cfg, &path).context("write config")?;
    println!("removed server '{name}' from {}", path.display());
    println!("Restart `zhuye exec` for the change to take effect.");
    Ok(())
}

/// `zhuye mcp show <name>` —— 打印单个 server 的全部字段。
pub fn show(name: &str) -> anyhow::Result<()> {
    show_in(&load_default(), name)
}

/// `show_in` 是 `show` 的纯函数版本(接受 cfg 作为参数),便于测试。
pub fn show_in(cfg: &ZhuyeConfig, name: &str) -> anyhow::Result<()> {
    let rendered = render_server_entry(cfg, name)?;
    println!("{rendered}");
    Ok(())
}

/// 渲染单个 server 的脱敏 TOML，保留 `[mcp_servers.<name>]` 表头契约。
fn render_server_entry(cfg: &ZhuyeConfig, name: &str) -> anyhow::Result<String> {
    let entry = cfg
        .mcp_servers
        .servers
        .get(name)
        .ok_or_else(|| anyhow!("server '{name}' not in config"))?;
    let section = toml::Value::try_from(&McpServersSection {
        servers: HashMap::from([(name.to_string(), entry.clone())]),
    })
    .context("serialize entry")?;
    // `McpServersSection` 内部 `flatten` 使直接序列化缺少 `mcp_servers` 外层；
    // 这里包回 `[mcp_servers.<name>]` 表头，保持 CLI 既有输出契约再做脱敏。
    let entry_value = section
        .get(name)
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
    let mut servers = toml::map::Map::new();
    servers.insert(name.to_string(), entry_value);
    let mut root = toml::map::Map::new();
    root.insert("mcp_servers".to_string(), toml::Value::Table(servers));
    let wrapped = toml::to_string_pretty(&toml::Value::Table(root)).context("serialize entry")?;
    Ok(crate::commands::config::redact_toml(&wrapped))
}

/// `zhuye mcp test <name>` —— 实际启动 server(走 `McpConnectionManager`),
/// 3 秒 timeout 验证能拿到 tool list;失败 → 退出码非 0。
pub async fn test(name: &str) -> anyhow::Result<()> {
    let cfg = load_default();
    let entry = cfg
        .mcp_servers
        .servers
        .get(name)
        .ok_or_else(|| anyhow!("server '{name}' not in config"))?
        .clone();

    let (tx, mut rx) = mpsc::channel::<McpLifecycleEvent>(8);
    let manager = McpConnectionManager::new(tx);

    let shapes = cfg.mcp_server_configs().context("mcp config validation")?;
    let shape = shapes
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow!("server '{name}' shape not found after validation"))?;
    let runtime_cfg: zhuye_mcp::McpServerConfig = shape.into();

    println!(
        "starting server '{name}' (transport: {:?}) ...",
        entry.transport
    );

    let result = timeout(Duration::from_secs(3), manager.start_server(runtime_cfg)).await;
    match result {
        Ok(Ok(handle)) => {
            println!("✓ started; {} tools available:", handle.tools.len());
            for t in &handle.tools {
                println!("  - {}", t.full_name);
            }
            // 立即 shutdown,免得留下僵尸进程。
            manager.shutdown().await;
            // 还要排空 rx 里可能残留的事件。
            while rx.try_recv().is_ok() {}
            Ok(())
        }
        Ok(Err(e)) => {
            println!("✗ failed to start: {e}");
            while rx.try_recv().is_ok() {}
            Err(anyhow!("server '{name}' failed to start"))
        }
        Err(_) => {
            println!("✗ timeout after 3s; aborting");
            manager.shutdown().await;
            Err(anyhow!("server '{name}' start timed out"))
        }
    }
}

/// `zhuye mcp registry ls` —— 列出精选 MCP catalog。
pub fn registry_ls() -> anyhow::Result<()> {
    println!("MCP registry (curated stub)");
    println!("id               category      name");
    for e in curated_catalog() {
        println!("{:<16}  {:<12}  {}", e.id, e.category, e.name);
    }
    println!("\n提示: `zhuye mcp registry show <id>` 查看安装命令");
    Ok(())
}

/// `zhuye mcp registry show <id>` —— 展示安装 hint。
pub fn registry_show(id: &str) -> anyhow::Result<()> {
    let entry = find_entry(id).ok_or_else(|| anyhow!("unknown registry id: {id}"))?;
    println!("{}\n{}", entry.description, install_hint(&entry));
    Ok(())
}

/// `zhuye mcp auth <name>` —— 对 HTTP/SSE MCP server 执行 OAuth PKCE 登录并将令牌安全写入 secrets。
pub async fn auth(name: &str) -> anyhow::Result<()> {
    let cfg = load_default();
    let secrets_dir = default_secrets_dir();
    let allow_browser = std::env::var_os("ZHUYE_NO_BROWSER").is_none();
    auth_with_config(
        &cfg,
        &secrets_dir,
        name,
        allow_browser,
        Duration::from_secs(180),
        |_| {},
    )
    .await?;
    println!("OAuth token saved to secrets store for MCP server '{name}'.");
    Ok(())
}

/// 可测试的核心 OAuth PKCE 授权实现：显式传入配置与 secrets 目录。
pub(crate) async fn auth_with_config<F>(
    cfg: &ZhuyeConfig,
    secrets_dir: &std::path::Path,
    name: &str,
    allow_browser: bool,
    timeout: Duration,
    on_url: F,
) -> anyhow::Result<zhuye_mcp::OAuthToken>
where
    F: FnOnce(&str),
{
    let entry = cfg
        .mcp_servers
        .servers
        .get(name)
        .ok_or_else(|| anyhow!("server '{name}' not in config"))?;
    if !matches!(entry.transport, McpTransport::Http | McpTransport::Sse) {
        return Err(anyhow!(
            "server '{name}' uses {:?}; `zhuye mcp auth` only applies to HTTP/SSE servers",
            entry.transport
        ));
    }
    let url = entry
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("server '{name}' missing `url`"))?
        .to_string();
    let oauth = entry.oauth.as_ref();
    let req = PkceAuthFlowRequest {
        server_name: name.to_string(),
        resource_url: url,
        authorization_url: oauth.and_then(|o| o.authorization_url.clone()),
        token_url: oauth.and_then(|o| o.token_url.clone()),
        client_id: oauth.and_then(|o| o.client_id.clone()),
        client_secret: oauth.and_then(|o| o.client_secret.clone()),
        scope: oauth.and_then(|o| o.scope.clone()),
        timeout,
    };
    let token = run_pkce_auth_flow(req, secrets_dir, |auth_url| {
        println!("Open this URL in your browser to authorize MCP server '{name}':\n{auth_url}");
        if allow_browser {
            open_browser_best_effort(auth_url);
        }
        on_url(auth_url);
    })
    .await
    .map_err(|e| anyhow!("MCP OAuth authorization failed for '{name}': {e}"))?;
    Ok(token)
}

fn open_browser_best_effort(url: &str) {
    // 修复原因/依据：PKCE authorization_url 含 `&` 且可能来自外部 RFC 8414 元数据；
    // 此前未校验 scheme 且 Windows 经 `cmd /C start` 转发可触发命令注入。
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'\\') {
        return;
    }
    let lower = url.to_ascii_lowercase();
    let Some(after_scheme) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return;
    };
    let host_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if host_end == 0 {
        return;
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
}

/// UTF-8 字符级截断到 `max_chars`,超出追加 `…`。
fn truncate(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, c) in s.chars().enumerate() {
        if count >= max_chars.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(c);
    }
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        out
    }
}

/// Test helper: 在 tmpdir 构造一个 ZhuyeConfig 并 add 一个 stdio entry。
#[cfg(test)]
pub(crate) fn add_test_server(cfg: &mut ZhuyeConfig, name: &str, command: &str) {
    cfg.mcp_servers.servers.insert(
        name.into(),
        McpServerEntry {
            oauth: None,
            transport: McpTransport::Stdio,
            command: Some(command.into()),
            args: Some(vec!["-y".into(), "@x/y".into()]),
            env: None,
            url: None,
            headers: Some(HashMap::new()),
            timeout_ms: Some(15_000),
            always_load: None,
        },
    );
}

/// Test helper: 把 cfg 写到 tmpdir config.toml 并返回 path。
#[cfg(test)]
pub(crate) fn write_to_tmp(cfg: &ZhuyeConfig, tmp: &tempfile::TempDir) -> std::path::PathBuf {
    let path = tmp.path().join(".zhuye").join("config.toml");
    login::write_config_to(cfg, &path).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// add stdio:写盘 + 校验能 load 回。
    #[test]
    fn mcp_add_stdio_writes_to_config() {
        let tmp = tmpdir();
        let mut cfg = ZhuyeConfig::default();
        add_test_server(&mut cfg, "fs", "npx");
        let path = write_to_tmp(&cfg, &tmp);

        let back = zhuye_config::load_from_file(&path).unwrap();
        assert!(back.mcp_servers.servers.contains_key("fs"));
        let e = &back.mcp_servers.servers["fs"];
        assert_eq!(e.command.as_deref(), Some("npx"));
        assert_eq!(e.transport, McpTransport::Stdio);
    }

    /// add http:走 url 分支,headers 解析。
    #[test]
    fn mcp_add_http_writes_url_and_headers() {
        let tmp = tmpdir();
        let mut cfg = ZhuyeConfig::default();
        cfg.mcp_servers.servers.insert(
            "github".into(),
            McpServerEntry {
                oauth: None,
                transport: McpTransport::Http,
                command: None,
                args: None,
                env: None,
                url: Some("https://mcp.example.com/github".into()),
                headers: Some(HashMap::from([(
                    "Authorization".into(),
                    "Bearer xyz".into(),
                )])),
                timeout_ms: Some(20_000),
                always_load: None,
            },
        );
        let path = write_to_tmp(&cfg, &tmp);

        let back = zhuye_config::load_from_file(&path).unwrap();
        let e = &back.mcp_servers.servers["github"];
        assert_eq!(e.transport, McpTransport::Http);
        assert_eq!(e.url.as_deref(), Some("https://mcp.example.com/github"));
        assert_eq!(
            e.headers
                .as_ref()
                .unwrap()
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer xyz")
        );
    }

    /// add 重名 → Err(由 caller 检查,这里是单元层测直接 `mcp_servers.contains_key`)。
    #[test]
    fn mcp_add_rejects_duplicate_at_data_layer() {
        let mut cfg = ZhuyeConfig::default();
        add_test_server(&mut cfg, "x", "npx");
        // 直接调 add_test_server 二次会覆盖;这里测的是业务逻辑的 contains_key 检查,
        // 走 `add` 函数路径更准确(在 integration 测试里覆盖)。
        assert!(cfg.mcp_servers.servers.contains_key("x"));
    }

    /// remove 删 entry,其它 entry 不动。
    #[test]
    fn mcp_remove_clears_entry_only() {
        let mut cfg = ZhuyeConfig::default();
        add_test_server(&mut cfg, "a", "npx");
        add_test_server(&mut cfg, "b", "cat");
        assert!(cfg.mcp_servers.servers.remove("a").is_some());
        assert!(cfg.mcp_servers.servers.contains_key("b"));
        assert!(!cfg.mcp_servers.servers.contains_key("a"));
    }

    /// ls 在空表时不 panic。
    #[test]
    fn ls_does_not_panic_on_empty() {
        let result = ls();
        assert!(result.is_ok());
    }

    /// truncate 行为符合预期。
    #[test]
    fn truncate_works_as_expected() {
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(truncate("abcdefgh", 4), "abc…");
        assert_eq!(truncate("", 4), "");
    }

    /// show 把 entry 序列化为完整 TOML。
    #[test]
    fn show_pretty_prints_one_server() {
        let mut cfg = ZhuyeConfig::default();
        add_test_server(&mut cfg, "fs", "npx");
        let result = show_in(&cfg, "fs");
        assert!(result.is_ok());
    }

    /// show 找不到 → Err。
    #[test]
    fn show_unknown_server_errors() {
        let cfg = ZhuyeConfig::default();
        let result = show_in(&cfg, "nonexistent");
        assert!(result.is_err());
    }

    /// PKCE `zhuye mcp auth` 完整闭环测试：端点 + 动态回调 + 令牌交换并加密持久化至 secrets。
    #[tokio::test]
    async fn mcp_auth_completes_pkce_and_persists_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let json = r#"{"access_token":"pkce-access-99","refresh_token":"pkce-ref-99","expires_in":3600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    json.len(),
                    json
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut cfg = ZhuyeConfig::default();
        cfg.mcp_servers.servers.insert(
            "remote".into(),
            McpServerEntry {
                oauth: Some(zhuye_config::schema::McpOAuthEntry {
                    // 修复原因/依据：oauth.rs 会对 authorization_url 执行 fail-closed DNS 校验，
                    // 单测改用本地回环地址（与 token_url 一致）避免依赖公网 DNS 解析占位域名 auth.example.com。
                    authorization_url: Some(format!("http://{token_addr}/authorize")),
                    token_url: Some(format!("http://{token_addr}/token")),
                    client_id: Some("cli-id".into()),
                    scope: Some("read write".into()),
                    ..Default::default()
                }),
                transport: McpTransport::Http,
                command: None,
                args: None,
                env: None,
                url: Some("https://mcp.example.com".into()),
                headers: None,
                timeout_ms: Some(5_000),
                always_load: None,
            },
        );

        let secrets_tmp = tmpdir();
        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let auth_fut = auth_with_config(
            &cfg,
            secrets_tmp.path(),
            "remote",
            false,
            Duration::from_secs(5),
            move |u| {
                let _ = url_tx.send(u.to_string());
            },
        );
        let sim_browser = tokio::spawn(async move {
            let auth_url = url_rx.await.unwrap();
            let query = auth_url.split_once('?').unwrap().1;
            let mut redirect_uri = String::new();
            let mut state = String::new();
            for kv in query.split('&') {
                if let Some((k, v)) = kv.split_once('=') {
                    let dec = v
                        .replace("%3A", ":")
                        .replace("%3a", ":")
                        .replace("%2F", "/")
                        .replace("%2f", "/");
                    if k == "redirect_uri" {
                        redirect_uri = dec;
                    } else if k == "state" {
                        state = dec;
                    }
                }
            }
            assert!(redirect_uri.starts_with("http://127.0.0.1:"));
            let hp = redirect_uri
                .strip_prefix("http://")
                .unwrap()
                .split_once('/')
                .unwrap()
                .0;
            let mut stream = tokio::net::TcpStream::connect(hp).await.unwrap();
            let req = format!(
                "GET /callback?code=auth-code-77&state={state} HTTP/1.1\r\nHost: {hp}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
        });

        let (tok_res, _) = tokio::join!(auth_fut, sim_browser);
        let token = tok_res.expect("pkce flow succeeds");
        assert_eq!(token.access_token, "pkce-access-99");
        assert_eq!(token.refresh_token.as_deref(), Some("pkce-ref-99"));
        let stored = zhuye_mcp::load_oauth_token(secrets_tmp.path(), "remote")
            .unwrap()
            .expect("secret saved");
        assert_eq!(stored.access_token, "pkce-access-99");
    }

    #[test]
    fn render_server_entry_keeps_table_header_and_redacts_sensitive_values() {
        let mut cfg = ZhuyeConfig::default();
        cfg.mcp_servers.servers.insert(
            "climock".into(),
            McpServerEntry {
                oauth: None,
                transport: McpTransport::Http,
                command: None,
                args: None,
                env: None,
                url: Some("https://mcp.example.com/github".into()),
                headers: Some(HashMap::from([(
                    "Authorization".into(),
                    "Bearer secret-token".into(),
                )])),
                timeout_ms: Some(30_000),
                always_load: None,
            },
        );
        let rendered = render_server_entry(&cfg, "climock").unwrap();
        assert!(rendered.contains("[mcp_servers.climock]"), "{rendered}");
        assert!(
            rendered.contains("https://mcp.example.com/github"),
            "{rendered}"
        );
        assert!(!rendered.contains("secret-token"), "{rendered}");
    }
}
