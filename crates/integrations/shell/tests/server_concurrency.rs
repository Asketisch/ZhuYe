//! `zhuye-shell-server` JSON-RPC 并发调度与进程生命周期集成测试。

#[cfg(unix)]
mod unix_tests {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    fn parse_session_id(text: &str) -> String {
        text.split_whitespace()
            .find(|tok| tok.starts_with("sh-"))
            .unwrap_or_else(|| panic!("未找到 session_id: {text}"))
            .to_string()
    }

    #[test]
    fn shell_wait_does_not_block_concurrent_list_and_kill() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_zhuye-shell-server"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动 zhuye-shell-server");

        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        // 1) 启动长任务
        let run_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "shell_run",
                "arguments": {
                    "command": "sleep 20",
                    "cwd": dir.path().to_string_lossy(),
                }
            }
        });
        writeln!(stdin, "{run_req}").unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let run_resp: Value = serde_json::from_str(&line).unwrap();
        let text = run_resp["result"]["content"][0]["text"].as_str().unwrap();
        let session_id = parse_session_id(text);

        // 2) 发起阻塞等待 3s 的 shell_wait（若 server 串行 block_on，这里会把整个主循环锁死 3s）
        let started = Instant::now();
        let wait_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "shell_wait",
                "arguments": {
                    "session_id": session_id,
                    "timeout_ms": 3000
                }
            }
        });
        writeln!(stdin, "{wait_req}").unwrap();

        // 3) 紧接着发送 shell_list 与 shell_kill；并发 server 应在 1s 内响应且终止 wait。
        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "shell_list", "arguments": {}}
        });
        writeln!(stdin, "{list_req}").unwrap();

        let kill_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "shell_kill", "arguments": {"session_id": session_id}}
        });
        writeln!(stdin, "{kill_req}").unwrap();
        stdin.flush().unwrap();

        let mut responses = std::collections::HashMap::new();
        for _ in 0..3 {
            line.clear();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "stdout 提前关闭");
            let v: Value = serde_json::from_str(&line).unwrap();
            let id = v["id"].as_i64().unwrap();
            responses.insert(id, v);
        }
        let elapsed = started.elapsed();

        drop(stdin);
        let _ = child.wait();

        assert!(
            elapsed < Duration::from_millis(1500),
            "shell_wait 不应阻塞并发的 shell_list / shell_kill（耗时 {elapsed:?}）"
        );
        let wait_text = responses[&2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            !wait_text.contains("[timed_out]"),
            "被 kill 中断的 shell_wait 不应走到 3s 超时: {wait_text}"
        );
        assert!(responses.contains_key(&3));
        assert!(responses.contains_key(&4));
    }

    #[test]
    fn stdin_eof_shuts_down_surviving_shell_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("orphaned-after-server-eof");
        let cmd = format!("sleep 1; touch '{}'", marker.display());

        let mut child = Command::new(env!("CARGO_BIN_EXE_zhuye-shell-server"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动 zhuye-shell-server");

        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let run_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "shell_run",
                "arguments": {
                    "command": cmd,
                    "cwd": dir.path().to_string_lossy(),
                }
            }
        });
        writeln!(stdin, "{run_req}").unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(!line.is_empty());

        // 关闭 stdin，触发 server 正常退出，应同步清理尚未结束的子进程。
        drop(stdin);
        let status = child.wait().expect("等待 server 退出");
        assert!(status.success());

        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !marker.exists(),
            "server 在 stdin EOF 退出时必须清理仍在运行的 shell 会话进程树"
        );
    }
}
