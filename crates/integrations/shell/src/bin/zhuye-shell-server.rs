//! `zhuye-shell-server` — 常驻 shell 会话的 MCP stdio server(WP16)。
//!
//! 工具:`shell_run`(启动,返回 session_id)/ `shell_read`(增量输出 +
//! 退出码)/ `shell_write`(stdin)/ `shell_kill` / `shell_list`。
//!
//! 与内置 `bash` 工具的分工:bash 一次性;本 server 管理长驻交互会话
//! (REPL / dev server / watch)。PTY 不做(见 shell 模块 doc)。
//! 进程环境 env_clear(不继承宿主凭据),cwd 取参数(默认临时目录)。

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use zhuye_shell::ShellSessions;

const PROTOCOL_VERSION: &str = "2025-06-18";

fn tools_json() -> Value {
    json!({
        "tools": [
            {
                "name": "shell_run",
                "description": "启动一个常驻 shell 会话(后台进程),立即返回 session_id。输出用 shell_read 增量取,stdin 用 shell_write,停止用 shell_kill。适合 REPL / dev server / watch 等长任务;一次性命令请用内置 bash。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "完整命令行(Unix 经 sh -c；Windows 优先 sh 否则经 %ComSpec% /D /S /C 执行)"},
                        "cwd": {"type": "string", "description": "工作目录(默认系统临时目录)"}
                    },
                    "required": ["command"]
                }
            },
            {
                "name": "shell_read",
                "description": "读取会话的自上次调用以来的新增输出(stdout / stderr 分流)与退出状态。",
                "inputSchema": {
                    "type": "object",
                    "properties": {"session_id": {"type": "string"}},
                    "required": ["session_id"]
                }
            },
            {
                "name": "shell_write",
                "description": "向会话的 stdin 写入文本(自行带 \\n;写 EOF 用 shell_close_stdin)。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": {"type": "string"},
                        "input": {"type": "string"}
                    },
                    "required": ["session_id", "input"]
                }
            },
            {
                "name": "shell_close_stdin",
                "description": "关闭会话 stdin(让读 stdin 的程序收到 EOF 自然退出)。",
                "inputSchema": {
                    "type": "object",
                    "properties": {"session_id": {"type": "string"}},
                    "required": ["session_id"]
                }
            },
            {
                "name": "shell_kill",
                "description": "终止会话(SIGKILL)。",
                "inputSchema": {
                    "type": "object",
                    "properties": {"session_id": {"type": "string"}},
                    "required": ["session_id"]
                }
            },
            {
                "name": "shell_list",
                "description": "列出全部活跃会话 id。",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "shell_wait",
                "description": "基于事件监听阻塞等待常驻 shell 会话退出，或输出匹配指定正则模式（无轮询；超时不终止进程）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": {"type": "string"},
                        "pattern": {"type": "string", "description": "可选正则表达式（命中 stdout/stderr 即唤醒返回，适合等待服务就绪日志）"},
                        "timeout_ms": {"type": "integer", "description": "最大等待毫秒数（默认 120000，上限 600000）"}
                    },
                    "required": ["session_id"]
                }
            }
        ]
    })
}

fn main() {
    let pool = Arc::new(ShellSessions::new());
    let default_cwd = std::env::temp_dir();
    // 全局 runtime:**不能**每请求新建 —— ShellSession::spawn 在请求的
    // runtime 里 tokio::spawn pump 任务,请求 runtime drop 会 abort pump,
    // 后续 read 永远拿不到输出(实测:run 后 read 恒空)。所有请求共用
    // 同一个 runtime,pump 与退出监视随 server 进程存活。
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    eprintln!("[shell-server] ready");
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (writer_tx, mut writer_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // 独立 writer 线程串行写 stdout 并立刻 flush，避免多个并发 RPC 响应交错撕裂。
    let writer_handle = std::thread::spawn(move || {
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        while let Some(resp) = writer_rx.blocking_recv() {
            if writeln!(lock, "{resp}").is_err() || lock.flush().is_err() {
                break;
            }
        }
    });

    // 独立 stdin 读取线程只负责按行切分，确保耗时的 `shell_wait` 不再阻塞主读取循环。
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if line_tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let server_pool = Arc::clone(&pool);
    runtime.block_on(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                maybe_line = line_rx.recv() => {
                    let Some(line) = maybe_line else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        let err = json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": {"code": -32700, "message": "parse error"},
                        });
                        let _ = writer_tx.send(err.to_string());
                        continue;
                    };
                    let Some(id) = msg.get("id").cloned() else {
                        continue;
                    };
                    let method = msg
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    let pool_cloned = Arc::clone(&server_pool);
                    let cwd_cloned = default_cwd.clone();
                    let tx = writer_tx.clone();
                    // 修复原因/依据：此前在 stdin 读取循环内同步 `runtime.block_on(handle_request)`，
                    // 单次 600s `shell_wait` 会彻底卡死后续 `shell_kill`/`shell_list` 请求；
                    // 现每请求并发 spawn 到运行时并通过 JoinHandle 隔离 panic 后经统一 writer 输出。
                    tasks.spawn(async move {
                        let id_for_err = id.clone();
                        let payload = match tokio::spawn(async move {
                            handle_request(&method, &params, &pool_cloned, &cwd_cloned).await
                        })
                        .await
                        {
                            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            Err(join_err) => json!({
                                "jsonrpc": "2.0",
                                "id": id_for_err,
                                "result": {
                                    "content": [{"type": "text", "text": format!("server panic: {join_err}")}],
                                    "isError": true,
                                }
                            }),
                        };
                        let _ = tx.send(payload.to_string());
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }

        // stdin EOF：先留出短窗口收拢快速响应的在途请求，随后 shutdown 清理全部存活子进程树，避免孤儿进程残留。
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        server_pool.shutdown().await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        tasks.abort_all();
        drop(writer_tx);
    });

    let _ = writer_handle.join();
}

async fn handle_request(
    method: &str,
    params: &Value,
    pool: &ShellSessions,
    default_cwd: &std::path::Path,
) -> Value {
    match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "serverInfo": {
                "name": "zhuye-shell",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {"tools": {"listChanged": false}},
        }),
        "tools/list" => tools_json(),
        "tools/call" => dispatch_tool(params, pool, default_cwd).await,
        "ping" => json!({}),
        other => json!({
            "content": [{"type": "text", "text": format!("method not implemented: {other}")}],
            "isError": true,
        }),
    }
}

async fn dispatch_tool(
    params: &Value,
    pool: &ShellSessions,
    default_cwd: &std::path::Path,
) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let result: Result<String, String> = async {
        match name {
            "shell_run" => {
                let command = str_arg(&args, "command")?;
                let cwd = args
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map_or_else(|| default_cwd.to_path_buf(), PathBuf::from);
                let session = pool
                    .run(build_shell_argv(&command), &cwd, true)
                    .map_err(|e| format!("spawn failed: {e}"))?;
                Ok(format!(
                    "session {} started: {} (cwd {})",
                    session.id,
                    session.command,
                    cwd.display()
                ))
            }
            "shell_read" => {
                let id = str_arg(&args, "session_id")?;
                let session = pool.get(&id).ok_or(format!("unknown session: {id}"))?;
                let (delta, _exited) = session.read_delta();
                let mut out = String::new();
                if !delta.stdout.is_empty() {
                    out.push_str(&format!("--- stdout ---\n{}", delta.stdout));
                }
                if !delta.stderr.is_empty() {
                    out.push_str(&format!("--- stderr ---\n{}", delta.stderr));
                }
                match delta.exit_code {
                    Some(code) => out.push_str(&format!("--- exited: {code} ---\n")),
                    None => out.push_str("--- still running ---\n"),
                }
                Ok(out)
            }
            "shell_write" => {
                let id = str_arg(&args, "session_id")?;
                let input = str_arg(&args, "input")?;
                let session = pool.get(&id).ok_or(format!("unknown session: {id}"))?;
                let ok = session
                    .write_stdin(&input)
                    .await
                    .map_err(|e| format!("write failed: {e}"))?;
                if ok {
                    Ok("written".into())
                } else {
                    Err("session stdin already closed (process exited?)".into())
                }
            }
            "shell_close_stdin" => {
                let id = str_arg(&args, "session_id")?;
                let session = pool.get(&id).ok_or(format!("unknown session: {id}"))?;
                session.close_stdin().await;
                Ok("stdin closed (EOF sent)".into())
            }
            "shell_kill" => {
                let id = str_arg(&args, "session_id")?;
                match pool.remove_with_status(&id).await {
                    Some(true) => Ok("killed".into()),
                    Some(false) => Ok("already exited (session removed)".into()),
                    None => Err(format!("unknown session: {id}")),
                }
            }
            "shell_list" => {
                let ids = pool.list();
                if ids.is_empty() {
                    Ok("(no active sessions)".into())
                } else {
                    Ok(ids.join("\n"))
                }
            }
            "shell_wait" => {
                let id = str_arg(&args, "session_id")?;
                let pattern = args.get("pattern").and_then(Value::as_str);
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(120_000)
                    .clamp(100, 600_000);
                let session = pool.get(&id).ok_or(format!("unknown session: {id}"))?;
                let (delta, _exited, matched, timed_out) = session
                    .wait_for(pattern, std::time::Duration::from_millis(timeout_ms))
                    .await?;
                let mut out = String::new();
                if !delta.stdout.is_empty() {
                    out.push_str(&format!("--- stdout ---\n{}", delta.stdout));
                }
                if !delta.stderr.is_empty() {
                    out.push_str(&format!("--- stderr ---\n{}", delta.stderr));
                }
                if let Some(code) = delta.exit_code {
                    out.push_str(&format!("--- exited: {code} ---\n"));
                } else if matched {
                    out.push_str("--- pattern matched (still running) ---\n");
                } else if timed_out {
                    out.push_str(&format!(
                        "--- timed out after {timeout_ms} ms (still running) ---\n"
                    ));
                } else {
                    out.push_str("--- still running ---\n");
                }
                Ok(out)
            }
            other => Err(format!("unknown tool: {other}")),
        }
    }
    .await;
    match result {
        Ok(text) => json!({
            "content": [{"type": "text", "text": text}],
            "isError": false,
        }),
        Err(err) => json!({
            "content": [{"type": "text", "text": err}],
            "isError": true,
        }),
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| format!("缺少 {key} 参数"))
}

/// 构造跨平台 shell 命令行 argv：
/// - Unix（Linux / macOS）固定走 `sh -c <command>`；
/// - Windows 若 `PATH` 存在 `sh` / `sh.exe`（如 Git Bash / MSYS2）则沿用 `sh -c`，
///   否则回退 `%ComSpec% /D /S /C <command>`（默认 `cmd.exe`）。
fn build_shell_argv(command: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let comspec = std::env::var("ComSpec")
            .ok()
            .filter(|s| !s.trim().is_empty());
        build_shell_argv_for(true, has_sh_on_path(), comspec.as_deref(), command)
    }
    #[cfg(not(windows))]
    {
        build_shell_argv_for(false, true, None, command)
    }
}

fn build_shell_argv_for(
    is_windows: bool,
    has_sh: bool,
    comspec: Option<&str>,
    command: &str,
) -> Vec<String> {
    if !is_windows || has_sh {
        return vec!["sh".into(), "-c".into(), command.into()];
    }
    // 修复原因/依据：标准 Windows 环境无 sh.exe，硬编码 `sh -c` 会直接报 spawn failed。
    let shell_exe = comspec
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cmd.exe");
    vec![
        shell_exe.into(),
        "/D".into(),
        "/S".into(),
        "/C".into(),
        command.into(),
    ]
}

#[cfg(windows)]
fn has_sh_on_path() -> bool {
    let Some(path_os) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_os)
        .any(|dir| dir.join("sh").is_file() || dir.join("sh.exe").is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_always_uses_sh_c() {
        assert_eq!(
            build_shell_argv_for(false, false, Some("cmd.exe"), "echo hi"),
            vec!["sh", "-c", "echo hi"]
        );
    }

    #[test]
    fn windows_prefers_sh_when_available() {
        assert_eq!(
            build_shell_argv_for(true, true, Some(r"C:\Windows\System32\cmd.exe"), "echo hi"),
            vec!["sh", "-c", "echo hi"]
        );
    }

    #[test]
    fn windows_falls_back_to_comspec_or_cmd_without_sh() {
        assert_eq!(
            build_shell_argv_for(true, false, Some(r"C:\Windows\System32\cmd.exe"), "dir"),
            vec![r"C:\Windows\System32\cmd.exe", "/D", "/S", "/C", "dir"]
        );
        assert_eq!(
            build_shell_argv_for(true, false, None, "dir"),
            vec!["cmd.exe", "/D", "/S", "/C", "dir"]
        );
        assert_eq!(
            build_shell_argv_for(true, false, Some("   "), "dir"),
            vec!["cmd.exe", "/D", "/S", "/C", "dir"]
        );
    }

    #[test]
    fn build_shell_argv_host_smoke() {
        let argv = build_shell_argv("echo ok");
        assert_eq!(argv.last().map(String::as_str), Some("echo ok"));
        #[cfg(not(windows))]
        assert_eq!(argv, vec!["sh", "-c", "echo ok"]);
    }
}
