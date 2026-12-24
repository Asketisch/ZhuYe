//! `verification` —— Stop hook,运行 shell 命令(如 `cargo test`),
//! 若失败则否决 turn 完成。
//!
//! 参见 `docs/specs/tools-and-hooks.md §5.4`。
//!
//! M3 v0:直接调用 `tokio::process::Command`(不经过 `ToolExecutionQueue`,
//! 以避免 hook 的递归派发)。最长 5 分钟。

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use crate::decision::{HookDecision, SystemMessage};
use crate::event::{HookContext, HookEvent, HookEventKind, StopReason};
use crate::hook::Hook;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_ATTEMPTS: u32 = 2;
const OUTPUT_LIMIT: usize = 100 * 1024;

pub struct VerificationHook {
    run_on_stop: bool,
    test_command: String,
}

impl VerificationHook {
    pub fn new(run_on_stop: bool, test_command: impl Into<String>) -> Self {
        Self {
            run_on_stop,
            test_command: test_command.into(),
        }
    }
}

impl Default for VerificationHook {
    fn default() -> Self {
        Self::new(true, "cargo test")
    }
}

#[async_trait]
impl Hook for VerificationHook {
    fn name(&self) -> &str {
        "verification"
    }

    fn description(&self) -> &str {
        "Stop 钩子：回合结束前执行测试命令，失败则最多否决 2 次"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::Stop]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, crate::hook::HookError> {
        self.handle_with_context(event, None).await
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, crate::hook::HookError> {
        if !self.run_on_stop {
            return Ok(HookDecision::Allow);
        }
        if let HookEvent::Stop { reason, attempt } = event {
            if matches!(reason, StopReason::AgentDecision) && *attempt < MAX_ATTEMPTS {
                let workspace = context.map(|c| c.workspace.as_path());
                let result = run_command(&self.test_command, workspace).await;
                // 命令本身不存在(toolchain 未安装 / 不在 PATH,桌面端 Finder
                // 启动无 ~/.cargo/bin 时必现)或无法执行 → 验证前提不成立,
                // 视为「无法验证」而非「测试失败」:注入假失败 + 否决完成
                // 会让与任务无关的 turn(如纯问候)被迫连答数轮。
                if result.cannot_verify {
                    tracing::warn!(
                        command = %self.test_command,
                        tail = %result.tail,
                        "verification hook: test command not executable; skipping verification"
                    );
                    return Ok(HookDecision::Allow);
                }
                if !result.passed {
                    let summary = format!(
                        "Tests failed ({}). Last 30 lines:\n{}",
                        result.command, result.tail
                    );
                    return Ok(HookDecision::Combined(vec![
                        HookDecision::InjectMessage(SystemMessage::new(summary)),
                        HookDecision::Deny {
                            reason: "tests failing".into(),
                        },
                    ]));
                }
            }
        }
        Ok(HookDecision::Allow)
    }
}

struct CommandResult {
    command: String,
    passed: bool,
    tail: String,
    /// 命令无法执行(spawn 失败 / exit 127 command not found)—— 区别于
    /// 「测试跑了但失败」。
    cannot_verify: bool,
}

async fn run_command(cmd: &str, workspace: Option<&Path>) -> CommandResult {
    // 修复原因/依据：此前硬编码 `Command::new("sh")` 且未设置 `.current_dir(workspace)`，
    // 导致在工作区外启动的宿主或 Windows 无 Git Bash 环境下验证命令误判/在错误目录运行。
    // 复用 `shell::build_shell_command`（含 Windows `%ComSpec%` 回退）并切换至当前工作区。
    let mut command = crate::shell::build_shell_command(cmd);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(ws) = workspace.filter(|p| !p.as_os_str().is_empty() && p.exists()) {
        command.current_dir(ws);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CommandResult {
                command: cmd.to_string(),
                passed: false,
                tail: format!("spawn error: {e}"),
                cannot_verify: true,
            };
        }
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out_buf = Vec::with_capacity(8192);
    let mut err_buf = Vec::with_capacity(8192);
    // review 修复:此前先串行 read_to_end stdout 再 stderr —— 若进程
    // stderr 写满 64KB 管道而 stdout 无输出,子进程写 stderr 阻塞等我们读,
    // 我们等 stdout 数据,双方互等(经典 pipe 死锁),最后 5 分钟超时被
    // 误判"测试失败"否决 turn。改为 tokio::join! 并发排空两个管道。
    let mut child = child;
    let collect = async {
        async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(
            pipe: Option<&mut R>,
            buf: &mut Vec<u8>,
            limit: usize,
        ) {
            let Some(s) = pipe else {
                return;
            };
            let mut chunk = [0u8; 8192];
            while let Ok(n) = s.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if n >= limit {
                    buf.clear();
                    buf.extend_from_slice(&chunk[n - limit..n]);
                } else {
                    if buf.len() + n > limit {
                        let drop_n = buf.len() + n - limit;
                        buf.drain(..drop_n);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
        // 修复原因/依据：原 `s.take(OUTPUT_LIMIT).read_to_end` 在输出超过上限后停止读取管道，
        // 会导致子进程写满 64KB 管道缓冲永久阻塞超时；改为滚动保留尾部并排空至 EOF。
        let out_fut = drain_tail(stdout.as_mut(), &mut out_buf, OUTPUT_LIMIT);
        let err_fut = drain_tail(stderr.as_mut(), &mut err_buf, OUTPUT_LIMIT);
        let ((), (), wait) = tokio::join!(out_fut, err_fut, child.wait());
        wait
    };
    let exit = timeout(VERIFY_TIMEOUT, collect).await;
    let (passed, cannot_verify) = match exit {
        Ok(Ok(status)) => match status.code() {
            Some(0) => (true, false),
            // 127 = command not found:验证命令本身不存在。
            Some(127) => (false, true),
            Some(_) => (false, false),
            None => (false, true), // 被信号杀死,结果不可信
        },
        Ok(Err(e)) => {
            return CommandResult {
                command: cmd.to_string(),
                passed: false,
                tail: format!("wait error: {e}"),
                cannot_verify: true,
            };
        }
        Err(_) => {
            return CommandResult {
                command: cmd.to_string(),
                passed: false,
                tail: format!("timeout after {}s", VERIFY_TIMEOUT.as_secs()),
                cannot_verify: false, // 超时说明命令存在且在跑,按失败处理
            };
        }
    };
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out_buf),
        String::from_utf8_lossy(&err_buf)
    );
    // 为摘要保留最后 30 行。
    let tail: String = combined
        .lines()
        .rev()
        .take(30)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    CommandResult {
        command: cmd.to_string(),
        passed,
        tail,
        cannot_verify,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_allows() {
        let h = VerificationHook::new(false, "false");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    #[tokio::test]
    async fn successful_command_allows() {
        let h = VerificationHook::new(true, "true");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    #[tokio::test]
    async fn failing_command_denies_with_summary() {
        let h = VerificationHook::new(true, "echo FAILED && exit 1");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        let d = h.handle(&e).await.unwrap();
        match d {
            HookDecision::Combined(parts) => {
                assert_eq!(parts.len(), 2);
                match &parts[0] {
                    HookDecision::InjectMessage(m) => assert!(m.content.contains("FAILED")),
                    other => panic!("expected inject, got {other:?}"),
                }
                assert!(matches!(parts[1], HookDecision::Deny { .. }));
            }
            other => panic!("expected combined, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn allows_after_max_attempts() {
        let h = VerificationHook::new(true, "false");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: MAX_ATTEMPTS,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    /// 命令不存在(exit 127)≠ 测试失败:视为「无法验证」并放行,
    /// 否则无 toolchain 的环境里每个 turn 都会被假失败否决(桌面端
    /// Finder 启动无 ~/.cargo/bin 时必现)。
    #[tokio::test]
    async fn command_not_found_allows() {
        let h = VerificationHook::new(true, "definitely-not-a-real-cmd-xyz");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    /// 非零退出(测试真的跑了但挂了)仍然否决 + 注入摘要。
    #[tokio::test]
    async fn real_test_failure_still_denies() {
        let h = VerificationHook::new(true, "echo FAILED && exit 1");
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        let d = h.handle(&e).await.unwrap();
        assert!(matches!(d, HookDecision::Combined(_)));
    }

    #[tokio::test]
    async fn handle_with_context_runs_command_in_workspace() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("marker.txt"), "ok").unwrap();
        let h = VerificationHook::new(true, "test -f marker.txt");
        let ctx = HookContext {
            session_id: zhuye_protocol::ThreadId::new(),
            turn_id: zhuye_protocol::TurnId::new(),
            workspace: ws.path().to_path_buf(),
            permission_mode: zhuye_protocol::PermissionMode::Auto,
            approval_policy: None,
        };
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(
            h.handle_with_context(&e, Some(&ctx)).await.unwrap(),
            HookDecision::Allow
        );
    }
}
