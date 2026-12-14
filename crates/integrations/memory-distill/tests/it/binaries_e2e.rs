//! 端到端二进制契约测试（不依赖本地 GGUF 模型）：
//! 1. `zhuye-memory-distill-server` stdio JSON-RPC 往返、stdout 纯净与降级态清晰报错；
//! 2. `zhuye-memory-distill-hook` 在无服务/异常/有服务三种场景下均返回 `allow` 且退出码为 0。

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zhuye_memory_distill::ipc::start_ipc_server;

#[test]
fn server_binary_stdio_mcp_roundtrip_and_clean_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("zhuye-home");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let server_bin = env!("CARGO_BIN_EXE_zhuye-memory-distill-server");
    let mut child = Command::new(server_bin)
        .current_dir(&ws)
        .env("ZHUYE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 zhuye-memory-distill-server 失败");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let send_and_recv = |stdin: &mut std::process::ChildStdin,
                         reader: &mut BufReader<std::process::ChildStdout>,
                         req: Value|
     -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(line.trim()).expect("stdout 每行必须是合法 JSON-RPC 响应")
    };

    let init = send_and_recv(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "zhuye-memory-distill");

    let list = send_and_recv(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);

    let status = send_and_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "memory_distill_status", "arguments": {}}
        }),
    );
    assert_eq!(status["result"]["isError"], false);
    let status_text = status["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_status: Value = serde_json::from_str(status_text).unwrap();
    assert_eq!(parsed_status["engine"]["ready"], false);
    assert!(
        parsed_status["engine"]["unavailable_reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "降级态必须给出清晰不可用原因"
    );

    drop(stdin);
    let exit = child.wait().unwrap();
    assert!(exit.success(), "stdin 关闭后 server 应正常退出");
}

#[test]
fn hook_binary_always_exits_zero_without_daemon_and_delivers_when_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("zhuye-home");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let hook_bin = env!("CARGO_BIN_EXE_zhuye-memory-distill-hook");
    let event_json = json!({
        "kind": "turn_settled",
        "turn_id": "11111111-1111-1111-1111-111111111111",
        "workspace": ws.display().to_string(),
        "summary": "记住本仓库使用 cargo nextest run 运行单元测试。",
        "tool_calls": 1,
        "ctx": {
            "session_id": "22222222-2222-2222-2222-222222222222",
            "turn_id": "11111111-1111-1111-1111-111111111111",
            "workspace": ws.display().to_string(),
            "permission_mode": "auto"
        }
    });

    // 1. 无常驻服务时仍须返回 allow + exit 0。
    let mut no_srv = Command::new(hook_bin)
        .env("ZHUYE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(no_srv.stdin.take().unwrap(), "{event_json}").unwrap();
    let out1 = no_srv.wait_with_output().unwrap();
    assert!(out1.status.success(), "无服务时 hook 必须 exit 0");
    let dec1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(dec1["decision"], "allow");

    // 2. 常驻服务在线时应通过 IPC 收到该 TurnSettled 请求。
    let (tx, mut rx) = mpsc::channel(4);
    let _ipc = start_ipc_server(&home, &ws, tx).unwrap();

    let mut with_srv = Command::new(hook_bin)
        .env("ZHUYE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(with_srv.stdin.take().unwrap(), "{event_json}").unwrap();
    let out2 = with_srv.wait_with_output().unwrap();
    assert!(out2.status.success());
    let dec2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(dec2["decision"], "allow");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let received = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(2), rx.recv()).await })
        .expect("应在超时前收到 IPC 消息")
        .expect("通道未关闭");
    assert_eq!(received.session_id, "22222222-2222-2222-2222-222222222222");
    assert_eq!(received.turn_id, "11111111-1111-1111-1111-111111111111");
}
