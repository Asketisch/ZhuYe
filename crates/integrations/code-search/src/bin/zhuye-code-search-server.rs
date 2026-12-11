//! `zhuye-code-search-server` — 代码索引检索插件的 MCP stdio shim 入口。
//!
//! 启动后根据 `ZHUYE_PLUGIN_CONFIG_JSON` 与本地环境自动分派三种运行态：
//! - **Remote**：直连远程 `coidx-http-server` REST API（全平台可用）；
//! - **Local**：自动准备索引目录并拉起本机 `coidx-mcp-server` 代理 stdio；
//! - **Degraded**：未就绪或配置无效时以静态 MCP 协议优雅降级，所有工具返回
//!   `isError: true` 与可操作修复提示，不阻断宿主启动。
//!
//! 通信协议：line-delimited JSON-RPC 2.0 over stdio（所有诊断日志写 `stderr`）。

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};
use zhuye_code_search::config::{BootTarget, DegradeReason, resolve_boot_target_from_env};
use zhuye_code_search::local::{LocalProxyConfig, run_local_proxy};
use zhuye_code_search::protocol::degraded_response;
use zhuye_code_search::remote::RemoteClient;

fn main() {
    match resolve_boot_target_from_env() {
        BootTarget::Remote(cfg) => {
            eprintln!(
                "[zhuye-code-search] 进入 Remote 模式 (base_url={})",
                cfg.base_url
            );
            match RemoteClient::new(cfg) {
                Ok(client) => {
                    if let Err(err) = client.run_stdio() {
                        eprintln!("[zhuye-code-search] Remote 主循环异常退出: {err}");
                        std::process::exit(1);
                    }
                }
                Err(err) => run_degraded(DegradeReason::InvalidConfig(err)),
            }
        }
        BootTarget::Local {
            bin_path,
            index_dir,
            default_repo,
            default_branch,
            timeout,
        } => {
            let proxy_cfg = LocalProxyConfig {
                bin_path,
                index_dir,
                default_repo,
                default_branch,
                timeout,
            };
            if let Err(err) = run_local_proxy(&proxy_cfg) {
                run_degraded(DegradeReason::InvalidConfig(err));
            }
        }
        BootTarget::Degraded(reason) => run_degraded(reason),
    }
}

/// 降级态主循环：静态应答 `initialize`/`tools/list`/`ping`，所有工具返回 `isError` 修复指引。
fn run_degraded(reason: DegradeReason) {
    eprintln!("[zhuye-code-search] 降级态: {}", reason.message());
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "parse error" }
            });
            if writeln!(stdout, "{err}").is_err() || stdout.flush().is_err() {
                break;
            }
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result = degraded_response(method, &params, &reason);
        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        if writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}
