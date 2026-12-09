//! 轻量级本机 IPC：供 `zhuye-memory-distill-hook` 在 300ms 内将 `TurnSettled` 事件投递给常驻 MCP Server。
//!
//! 隔离与并发设计：
//! - 端点登记目录位于 `<user_data_dir>/run/memory-distill-endpoints/<pid>.json`，每个运行中的
//!   `zhuye-memory-distill-server` 只管理并清理自己的 PID 文件与套接字，避免并发会话互相踩踏；
//! - Unix 平台使用 `0600` 权限的 Unix Domain Socket；非 Unix（Windows）回环监听 `127.0.0.1:0`
//!   并携带随机 32 字节 Hex Bearer Token；
//! - 协议为单行 JSON 往返，客户端采用纯 `std` 阻塞 I/O + 严格短超时，Hook 二进制无需启动 tokio。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
#[cfg(not(unix))]
use uuid::Uuid;

use crate::DistillError;

/// Hook 投递给常驻 Server 的回合沉淀请求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnSettledIpcRequest {
    #[serde(default)]
    pub token: Option<String>,
    pub session_id: String,
    pub turn_id: String,
    pub workspace: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub tool_calls: u32,
}

/// 常驻 Server 回给 Hook 的即时确认响应。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnSettledIpcAck {
    pub accepted: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EndpointTransport {
    Unix { socket_path: PathBuf },
    Tcp { addr: String, token: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EndpointMeta {
    pid: u32,
    workspace: String,
    transport: EndpointTransport,
    started_at: String,
}

/// 常驻 Server 持有的 IPC 监听句柄（Drop 时停止监听并清理本实例端点文件）。
pub struct IpcServerHandle {
    meta_path: PathBuf,
    socket_path: Option<PathBuf>,
    transport: EndpointTransport,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // 发起一次空连接唤醒阻塞在 accept() 的工作线程，确保测试和进程退出瞬间收口。
        match &self.transport {
            EndpointTransport::Unix { socket_path } => {
                #[cfg(unix)]
                let _ = std::os::unix::net::UnixStream::connect(socket_path);
                #[cfg(not(unix))]
                let _ = socket_path;
            }
            EndpointTransport::Tcp { addr, .. } => {
                if let Ok(parsed) = addr.parse() {
                    let _ =
                        std::net::TcpStream::connect_timeout(&parsed, Duration::from_millis(50));
                }
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.meta_path);
        if let Some(sock) = &self.socket_path {
            let _ = std::fs::remove_file(sock);
        }
    }
}

/// 返回端点登记目录 `<user_data_dir>/run/memory-distill-endpoints`。
pub fn endpoints_dir(user_data_dir: &Path) -> PathBuf {
    user_data_dir.join("run").join("memory-distill-endpoints")
}

fn strip_verbatim_prefix(raw: &str) -> &str {
    raw.strip_prefix(r"\\?\").unwrap_or(raw)
}

fn normalize_workspace_str(workspace: &Path) -> String {
    let resolved = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let text = resolved.to_string_lossy();
    // 修复原因/依据：Windows `canonicalize()` 返回 `\\?\C:\...` 前缀，而 Hook 上下文往往携带
    // `C:\...` 普通路径（或反之），统一剥离 `\\?\` 确保双端工作区精确匹配命中。
    strip_verbatim_prefix(&text).to_string()
}

/// 启动本机 IPC 监听器并把合法 `TurnSettledIpcRequest` 非阻塞推入 `queue_tx`。
pub fn start_ipc_server(
    user_data_dir: &Path,
    workspace: &Path,
    queue_tx: mpsc::Sender<TurnSettledIpcRequest>,
) -> Result<IpcServerHandle, DistillError> {
    let dir = endpoints_dir(user_data_dir);
    std::fs::create_dir_all(&dir)?;
    let pid = std::process::id();
    let meta_path = dir.join(format!("{pid}.json"));
    let ws_canon = normalize_workspace_str(workspace);
    let shutdown = Arc::new(AtomicBool::new(false));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let socket_path = user_data_dir
            .join("run")
            .join(format!("memory-distill-{pid}.sock"));
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path)?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));

        let transport = EndpointTransport::Unix {
            socket_path: socket_path.clone(),
        };
        let meta = EndpointMeta {
            pid,
            workspace: ws_canon,
            transport: transport.clone(),
            started_at: Utc::now().to_rfc3339(),
        };
        write_meta_file(&meta_path, &meta)?;

        let stop_flag = Arc::clone(&shutdown);
        let thread = std::thread::Builder::new()
            .name("zhuye-distill-ipc".to_string())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        handle_stream(stream, None, &queue_tx);
                    }
                }
            })
            .map_err(DistillError::Io)?;

        Ok(IpcServerHandle {
            meta_path,
            socket_path: Some(socket_path),
            transport,
            shutdown,
            thread: Some(thread),
        })
    }

    #[cfg(not(unix))]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let transport = EndpointTransport::Tcp {
            addr: addr.clone(),
            token: token.clone(),
        };
        let meta = EndpointMeta {
            pid,
            workspace: ws_canon,
            transport: transport.clone(),
            started_at: Utc::now().to_rfc3339(),
        };
        write_meta_file(&meta_path, &meta)?;

        let stop_flag = Arc::clone(&shutdown);
        let thread = std::thread::Builder::new()
            .name("zhuye-distill-ipc".to_string())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        handle_stream(stream, Some(&token), &queue_tx);
                    }
                }
            })
            .map_err(DistillError::Io)?;

        Ok(IpcServerHandle {
            meta_path,
            socket_path: None,
            transport,
            shutdown,
            thread: Some(thread),
        })
    }
}

fn write_meta_file(path: &Path, meta: &EndpointMeta) -> Result<(), DistillError> {
    let json = serde_json::to_string(meta)
        .map_err(|e| DistillError::Ipc(format!("序列化 IPC 端点失败: {e}")))?;
    zhuye_fs::write_atomic(path, json.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn handle_stream<S: std::io::Read + std::io::Write>(
    stream: S,
    expected_token: Option<&str>,
    queue_tx: &mpsc::Sender<TurnSettledIpcRequest>,
) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    let ack = match serde_json::from_str::<TurnSettledIpcRequest>(line.trim()) {
        Ok(req) => {
            if let Some(expected) = expected_token
                && req.token.as_deref() != Some(expected)
            {
                TurnSettledIpcAck {
                    accepted: false,
                    reason: Some("unauthorized".into()),
                }
            } else {
                match queue_tx.try_send(req) {
                    Ok(()) => TurnSettledIpcAck {
                        accepted: true,
                        reason: None,
                    },
                    Err(mpsc::error::TrySendError::Full(_)) => TurnSettledIpcAck {
                        accepted: false,
                        reason: Some("queue_full".into()),
                    },
                    Err(mpsc::error::TrySendError::Closed(_)) => TurnSettledIpcAck {
                        accepted: false,
                        reason: Some("queue_closed".into()),
                    },
                }
            }
        }
        Err(e) => TurnSettledIpcAck {
            accepted: false,
            reason: Some(format!("invalid_payload: {e}")),
        },
    };
    if let Ok(resp) = serde_json::to_string(&ack) {
        let mut inner = reader.into_inner();
        let _ = writeln!(inner, "{resp}");
        let _ = inner.flush();
    }
}

/// 供轻量 Hook 二进制调用：在超时限制内发现存活的常驻 Server 并投递请求。
///
/// 发现失效 PID 文件时顺手清理，避免残留文件累积。
pub fn send_turn_settled(
    user_data_dir: &Path,
    req: &TurnSettledIpcRequest,
    timeout: Duration,
) -> Result<TurnSettledIpcAck, String> {
    let dir = endpoints_dir(user_data_dir);
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("无法读取 IPC 端点目录 {}: {e}", dir.display()))?;

    let ws_canon = normalize_workspace_str(Path::new(&req.workspace));

    let mut candidates: Vec<(bool, PathBuf, EndpointMeta)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<EndpointMeta>(&raw) else {
            continue;
        };
        let ws_match = meta.workspace == ws_canon || meta.workspace == req.workspace;
        candidates.push((ws_match, path, meta));
    }

    // 精确匹配工作区的端点排在最前，其次按启动时间倒序。
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.2.started_at.cmp(&a.2.started_at))
    });

    if candidates.is_empty() {
        return Err("未找到运行中的 memory-distill 常驻服务".into());
    }

    let mut last_err = String::new();
    for (_, meta_path, meta) in candidates {
        let mut outgoing = req.clone();
        if let EndpointTransport::Tcp { ref token, .. } = meta.transport {
            outgoing.token = Some(token.clone());
        }
        match send_to_endpoint(&meta.transport, &outgoing, timeout) {
            Ok(ack) => return Ok(ack),
            Err(SendAttemptError::DeadEndpoint(msg)) => {
                // 清理已退出进程留下的僵尸端点元数据（若同 PID socket 存在也一并移除）。
                let _ = std::fs::remove_file(&meta_path);
                if let EndpointTransport::Unix { socket_path } = &meta.transport {
                    let _ = std::fs::remove_file(socket_path);
                }
                last_err = msg;
            }
            Err(SendAttemptError::Other(msg)) => {
                last_err = msg;
            }
        }
    }
    Err(last_err)
}

enum SendAttemptError {
    DeadEndpoint(String),
    Other(String),
}

fn send_to_endpoint(
    transport: &EndpointTransport,
    req: &TurnSettledIpcRequest,
    timeout: Duration,
) -> Result<TurnSettledIpcAck, SendAttemptError> {
    let payload = serde_json::to_string(req)
        .map_err(|e| SendAttemptError::Other(format!("序列化请求失败: {e}")))?;

    match transport {
        EndpointTransport::Unix { socket_path } => {
            #[cfg(unix)]
            {
                use std::os::unix::net::UnixStream;
                let stream = UnixStream::connect(socket_path).map_err(|e| {
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) {
                        SendAttemptError::DeadEndpoint(format!("unix socket 已失效: {e}"))
                    } else {
                        SendAttemptError::Other(format!("连接 unix socket 失败: {e}"))
                    }
                })?;
                let _ = stream.set_read_timeout(Some(timeout));
                let _ = stream.set_write_timeout(Some(timeout));
                roundtrip_line(stream, &payload)
            }
            #[cfg(not(unix))]
            {
                let _ = socket_path;
                Err(SendAttemptError::Other("当前平台不支持 Unix socket".into()))
            }
        }
        EndpointTransport::Tcp { addr, .. } => {
            let parsed = addr
                .parse()
                .map_err(|e| SendAttemptError::Other(format!("非法回环地址 {addr}: {e}")))?;
            let stream = std::net::TcpStream::connect_timeout(&parsed, timeout).map_err(|e| {
                if e.kind() == std::io::ErrorKind::ConnectionRefused {
                    SendAttemptError::DeadEndpoint(format!("TCP 回环端点已失效: {e}"))
                } else {
                    SendAttemptError::Other(format!("连接回环端点失败: {e}"))
                }
            })?;
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));
            roundtrip_line(stream, &payload)
        }
    }
}

fn roundtrip_line<S: std::io::Read + std::io::Write>(
    mut stream: S,
    payload: &str,
) -> Result<TurnSettledIpcAck, SendAttemptError> {
    writeln!(stream, "{payload}")
        .and_then(|()| stream.flush())
        .map_err(|e| SendAttemptError::Other(format!("发送 IPC 请求失败: {e}")))?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| SendAttemptError::Other(format!("读取 IPC 响应失败: {e}")))?;
    serde_json::from_str::<TurnSettledIpcAck>(resp_line.trim())
        .map_err(|e| SendAttemptError::Other(format!("解析 IPC 响应失败: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_roundtrip_delivers_request_and_cleans_up_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        let handle = start_ipc_server(&data, &ws, tx).unwrap();

        let req = TurnSettledIpcRequest {
            token: None,
            session_id: "sess-1".into(),
            turn_id: "turn-9".into(),
            workspace: ws.display().to_string(),
            summary: "记住打包命令".into(),
            tool_calls: 2,
        };
        let ack = send_turn_settled(&data, &req, Duration::from_millis(500)).unwrap();
        assert!(ack.accepted);

        let received = rx.try_recv().unwrap();
        assert_eq!(received.session_id, "sess-1");
        assert_eq!(received.turn_id, "turn-9");

        let meta_path = handle.meta_path.clone();
        drop(handle);
        assert!(!meta_path.exists(), "退出时应清理 PID 元数据文件");

        // 服务停止后再次投递应清理残余并返回明确错误。
        assert!(send_turn_settled(&data, &req, Duration::from_millis(200)).is_err());
    }

    #[test]
    fn strip_verbatim_prefix_normalizes_windows_unc_paths() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\repo\ws"), r"C:\repo\ws");
        assert_eq!(strip_verbatim_prefix("/Users/alice/ws"), "/Users/alice/ws");
    }
}
