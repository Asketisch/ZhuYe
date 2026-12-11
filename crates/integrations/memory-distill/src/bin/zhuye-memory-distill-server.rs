//! `zhuye-memory-distill-server` —— 本地 GGUF 记忆沉淀插件的常驻 MCP stdio Server。
//!
//! 同时托管两项通信面：
//! 1. `stdin`/`stdout`：手写行分隔 JSON-RPC 2.0 MCP 服务（stdout 严格仅出协议响应，日志全走 stderr）；
//! 2. 本机 IPC 监听 + 有界后台沉淀队列：异步消费来自 `zhuye-memory-distill-hook` 的 `TurnSettled` 事件。

use std::io::{self, BufRead, Write};
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zhuye_memory_distill::config::{MemoryDistillConfig, resolve_user_data_dir};
use zhuye_memory_distill::engine::build_engine;
use zhuye_memory_distill::ipc::start_ipc_server;
use zhuye_memory_distill::mcp::{DistillService, handle_request, run_background_queue};

fn main() {
    init_stderr_tracing();

    let cfg = MemoryDistillConfig::from_env();
    let workspace = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let user_data_dir = resolve_user_data_dir();
    let engine = build_engine(&cfg);
    let service = Arc::new(DistillService::new(cfg, engine, workspace.clone()));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (queue_tx, queue_rx) = mpsc::channel(32);
    let bg_service = Arc::clone(&service);
    runtime.spawn(async move {
        run_background_queue(bg_service, queue_rx).await;
    });

    // IPC 监听器绑定失败不阻断 MCP 主协议工具运行，写 stderr 告警后继续提供手动工具面。
    let _ipc_guard = match start_ipc_server(&user_data_dir, &workspace, queue_tx) {
        Ok(guard) => Some(guard),
        Err(e) => {
            tracing::warn!(error = %e, "启动记忆沉淀本机 IPC 失败，TurnSettled 自动入队不可用");
            None
        }
    };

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
                "error": { "code": -32700, "message": "parse error" },
            });
            writeln!(stdout, "{err}").ok();
            stdout.flush().ok();
            continue;
        };
        // JSON-RPC 通知（无 id）不回包。
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result = runtime.block_on(handle_request(method, &params, &service));
        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        writeln!(stdout, "{resp}").ok();
        stdout.flush().ok();
    }

    // stdin 关闭（宿主退出）：主动释放显存/内存并退出。
    service.engine.unload();
}

fn init_stderr_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}
