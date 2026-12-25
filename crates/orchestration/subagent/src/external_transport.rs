//! 外部 agent 跨进程传输运行时（[`ExternalAgentTransport`] + [`SubprocessJsonlTransport`]）。
//!
//! 把外部 CLI / Agent（stdio JSONL 协议）包装为受 [`CapabilitySet`] 协商、
//! [`PermissionMediator`] fail-closed 审批桥以及 [`SessionMachine`] 五态机治理的运行时会话。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use crate::external::{
    CapabilitySet, ExternalApprovalRequest, MediatorDecision, MediatorPolicy, PermissionMediator,
    SessionMachine, SessionState, TransitionError,
};

/// 外部 agent 单轮输出字节上限（默认 4 MiB），防止恶意或失控子进程 OOM 宿主。
pub const DEFAULT_EXTERNAL_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// 外部 agent 传输错误。
#[derive(Debug, thiserror::Error)]
pub enum ExternalTransportError {
    #[error("external agent spawn failed: {0}")]
    SpawnFailed(String),
    #[error("external agent negotiation failed: {0}")]
    NegotiationFailed(String),
    #[error("external agent state transition error: {0}")]
    InvalidTransition(#[from] TransitionError),
    #[error("external agent timeout after {0:?}")]
    Timeout(Duration),
    #[error("external agent output exceeded {0} bytes")]
    OutputLimitExceeded(usize),
    #[error("external agent I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("external agent protocol error: {0}")]
    Protocol(String),
}

/// 外部 agent 子进程启动与运行期治理配置。
#[derive(Debug, Clone)]
pub struct ExternalAgentConfig {
    /// 可执行文件或解释器命令。
    pub program: String,
    /// 启动参数。
    pub args: Vec<String>,
    /// 可选工作区目录（`None` 继承当前工作目录）。
    pub cwd: Option<PathBuf>,
    /// 显式白名单注入子进程的环境变量（启动前强制 `env_clear`）。
    pub env: HashMap<String, String>,
    /// 宿主宣称并参与交集协商的能力集合。
    pub host_capabilities: CapabilitySet,
    /// 审批转发策略（默认 [`MediatorPolicy::ForwardRisky`]）。
    pub approval_policy: MediatorPolicy,
    /// 人工审批超时（超时即按 `MediatorDecision::timeout()` fail-closed 拒绝）。
    pub approval_timeout: Duration,
    /// 握手与单轮执行超时。
    pub turn_timeout: Duration,
    /// 单轮允许读取的最大 stdout 字节数。
    pub max_output_bytes: usize,
}

impl ExternalAgentConfig {
    /// 创建带合理超时与全能力宿主宣言的默认配置。
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        let mut host_capabilities = CapabilitySet::new();
        for cap in crate::external::Capability::ALL {
            host_capabilities = host_capabilities.with(cap);
        }
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: HashMap::new(),
            host_capabilities,
            approval_policy: MediatorPolicy::ForwardRisky,
            approval_timeout: Duration::from_secs(30),
            turn_timeout: Duration::from_secs(120),
            max_output_bytes: DEFAULT_EXTERNAL_MAX_OUTPUT_BYTES,
        }
    }
}

/// 外部 agent 单轮完成后的结构化结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalTurnResult {
    pub final_text: String,
    pub session_id: Option<String>,
    pub negotiated_capabilities: CapabilitySet,
    pub raw_events: Vec<serde_json::Value>,
}

/// 宿主侧人工审批处理器；超时或未提供时 fail-closed 返回拒绝。
#[async_trait]
pub trait ExternalApprovalHandler: Send + Sync {
    async fn decide(&self, req: &ExternalApprovalRequest) -> MediatorDecision;
}

/// 外部 agent 会话传输抽象：覆盖能力协商、轮次执行、挂起/恢复与受控终止。
#[async_trait]
pub trait ExternalAgentTransport: Send + Sync {
    /// 启动外部进程并完成能力协商握手，状态从 `Created -> Active`。
    async fn start(&self) -> Result<CapabilitySet, ExternalTransportError>;

    /// 向已启动外部 agent 下发提示词并等待完成，期间转发审批请求。
    async fn run_turn(
        &self,
        prompt: &str,
        approver: Option<&dyn ExternalApprovalHandler>,
    ) -> Result<ExternalTurnResult, ExternalTransportError>;

    /// 挂起外部会话（`Active/Resumed -> Suspended`）。
    async fn suspend(&self) -> Result<(), ExternalTransportError>;

    /// 恢复已挂起的外部会话（`Suspended -> Resumed`）。
    async fn resume(&self, session_id: Option<&str>) -> Result<(), ExternalTransportError>;

    /// 终止外部会话并销毁子进程（`* -> Terminated`）。
    async fn terminate(&self) -> Result<(), ExternalTransportError>;

    /// 查询当前生命周期状态。
    fn state(&self) -> SessionState;
}

struct SubprocessInner {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    mediator: PermissionMediator,
    negotiated: CapabilitySet,
    session_id: Option<String>,
}

/// 基于 stdio JSONL 协议的外部 agent 传输实现（环境隔离 + 退出自动强杀）。
pub struct SubprocessJsonlTransport {
    config: ExternalAgentConfig,
    machine: parking_lot::Mutex<SessionMachine>,
    io: AsyncMutex<SubprocessInner>,
}

impl SubprocessJsonlTransport {
    pub fn new(config: ExternalAgentConfig) -> Self {
        let policy = config.approval_policy;
        Self {
            config,
            machine: parking_lot::Mutex::new(SessionMachine::new()),
            io: AsyncMutex::new(SubprocessInner {
                child: None,
                stdin: None,
                stdout: None,
                mediator: PermissionMediator::new(policy),
                negotiated: CapabilitySet::new(),
                session_id: None,
            }),
        }
    }

    async fn read_json_line(
        reader: &mut BufReader<ChildStdout>,
        timeout: Duration,
        remaining_bytes: &mut usize,
        max_bytes: usize,
    ) -> Result<Option<serde_json::Value>, ExternalTransportError> {
        use tokio::io::AsyncBufReadExt;
        // 修复原因/依据：原 read_line 会无限缓冲直到遇到 `\n` 导致恶意子进程 OOM；
        // 改为分块 fill_buf 并在累计超过 remaining_bytes 时立即中止。
        let read_fut = async {
            let mut raw = Vec::new();
            loop {
                let buf = reader.fill_buf().await?;
                if buf.is_empty() {
                    return Ok::<Option<Vec<u8>>, ExternalTransportError>(if raw.is_empty() {
                        None
                    } else {
                        Some(raw)
                    });
                }
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let take = pos + 1;
                    if take > *remaining_bytes {
                        return Err(ExternalTransportError::OutputLimitExceeded(max_bytes));
                    }
                    raw.extend_from_slice(&buf[..take]);
                    *remaining_bytes -= take;
                    reader.consume(take);
                    return Ok(Some(raw));
                }
                let take = buf.len();
                if take > *remaining_bytes {
                    return Err(ExternalTransportError::OutputLimitExceeded(max_bytes));
                }
                raw.extend_from_slice(buf);
                *remaining_bytes -= take;
                reader.consume(take);
            }
        };
        let Some(raw) = tokio::time::timeout(timeout, read_fut)
            .await
            .map_err(|_| ExternalTransportError::Timeout(timeout))??
        else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&raw)
            .map_err(|e| ExternalTransportError::Protocol(format!("invalid UTF-8 JSONL: {e}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Some(serde_json::Value::Null));
        }
        serde_json::from_str(trimmed)
            .map(Some)
            .map_err(|e| ExternalTransportError::Protocol(format!("invalid JSONL frame: {e}")))
    }

    async fn write_frame(
        stdin: &mut ChildStdin,
        frame: &serde_json::Value,
        timeout: Duration,
    ) -> Result<(), ExternalTransportError> {
        let mut raw = serde_json::to_string(frame)
            .map_err(|e| ExternalTransportError::Protocol(e.to_string()))?;
        raw.push('\n');
        // 修复原因/依据：子进程卡死或管道缓冲区写满时 stdin.write_all/flush 会永久阻塞，
        // 统一套用超时并在超时后由调用方终止/清理子进程句柄。
        tokio::time::timeout(timeout, async {
            stdin.write_all(raw.as_bytes()).await?;
            stdin.flush().await
        })
        .await
        .map_err(|_| ExternalTransportError::Timeout(timeout))??;
        Ok(())
    }
}

fn build_isolated_command(config: &ExternalAgentConfig) -> Command {
    let mut cmd = Command::new(&config.program);
    cmd.args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &config.cwd {
        cmd.current_dir(cwd);
    }
    // 修复原因/依据：遵循子进程 env_clear 隔离契约，仅放行基础运行时变量及显式配置 env，
    // 防止意外将宿主 PROVIDER API KEY / 云凭据泄漏给外部不可信 agent 进程。
    cmd.env_clear();
    if let Ok(home) = std::env::var("HOME") {
        cmd.env("HOME", home);
    }
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    #[cfg(windows)]
    for key in [
        "SystemRoot",
        "windir",
        "ComSpec",
        "PATHEXT",
        "USERPROFILE",
        "TEMP",
        "TMP",
    ] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    for (k, v) in &config.env {
        cmd.env(k, v);
    }
    cmd
}

#[async_trait]
impl ExternalAgentTransport for SubprocessJsonlTransport {
    async fn start(&self) -> Result<CapabilitySet, ExternalTransportError> {
        if self.state() != SessionState::Created {
            return Err(ExternalTransportError::InvalidTransition(TransitionError {
                from: self.state(),
                to: SessionState::Active,
            }));
        }
        let mut inner = self.io.lock().await;
        if self.state() != SessionState::Created {
            return Err(ExternalTransportError::InvalidTransition(TransitionError {
                from: self.state(),
                to: SessionState::Active,
            }));
        }
        let mut cmd = build_isolated_command(&self.config);
        let mut child = cmd
            .spawn()
            .map_err(|e| ExternalTransportError::SpawnFailed(e.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ExternalTransportError::SpawnFailed("missing stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExternalTransportError::SpawnFailed("missing stdout pipe".into()))?;
        // 修复原因/依据：此前 stderr 设为 piped 却无人读取，子进程输出超 64KB 会永久写阻塞死锁。
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut discard = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut discard).await {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
        let mut reader = BufReader::new(stdout);
        let mut budget = self.config.max_output_bytes;

        let frame = loop {
            match Self::read_json_line(
                &mut reader,
                self.config.turn_timeout,
                &mut budget,
                self.config.max_output_bytes,
            )
            .await?
            {
                Some(serde_json::Value::Null) => continue,
                Some(v) => break v,
                None => {
                    return Err(ExternalTransportError::NegotiationFailed(
                        "external agent closed stdout before handshake".into(),
                    ));
                }
            }
        };

        let cap_names: Vec<String> = frame
            .get("capabilities")
            .and_then(|v| v.as_array())
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            });
        let advertised = CapabilitySet::from_names(&cap_names);
        let negotiated = self.config.host_capabilities.intersect(&advertised);
        let session_id = frame
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        self.machine.lock().transition(SessionState::Active)?;
        inner.child = Some(child);
        inner.stdin = Some(stdin);
        inner.stdout = Some(reader);
        inner.negotiated = negotiated.clone();
        inner.session_id = session_id;
        Ok(negotiated)
    }

    async fn run_turn(
        &self,
        prompt: &str,
        approver: Option<&dyn ExternalApprovalHandler>,
    ) -> Result<ExternalTurnResult, ExternalTransportError> {
        let cur = self.state();
        if cur != SessionState::Active && cur != SessionState::Resumed {
            return Err(ExternalTransportError::Protocol(format!(
                "run_turn requires Active/Resumed state, current={}",
                cur.as_str()
            )));
        }
        let mut inner = self.io.lock().await;
        let res = self.run_turn_inner(&mut inner, prompt, approver).await;
        if res.is_err() {
            // 修复原因/依据：turn 期间超时/EOF/写失败会导致子进程协议帧失步或僵死，
            // 出错后必须立即杀掉并清空句柄，严禁后续复用已损坏的子进程。
            inner.stdin = None;
            inner.stdout = None;
            if let Some(mut child) = inner.child.take() {
                let _ = child.kill().await;
            }
            let mut m = self.machine.lock();
            if !m.is_terminated() {
                let _ = m.transition(SessionState::Terminated);
            }
        }
        res
    }

    async fn suspend(&self) -> Result<(), ExternalTransportError> {
        let mut inner = self.io.lock().await;
        // 修复原因/依据：先校验状态转移合法性再发控制帧，防非法状态下误向子进程发 suspend。
        self.machine.lock().transition(SessionState::Suspended)?;
        if let Some(stdin) = inner.stdin.as_mut() {
            let _ = Self::write_frame(
                stdin,
                &serde_json::json!({"type": "suspend"}),
                self.config.turn_timeout,
            )
            .await;
        }
        Ok(())
    }

    async fn resume(&self, session_id: Option<&str>) -> Result<(), ExternalTransportError> {
        let mut inner = self.io.lock().await;
        // 修复原因/依据：先校验状态转移合法性再改写 session_id 与发送 resume 控制帧。
        self.machine.lock().transition(SessionState::Resumed)?;
        if let Some(id) = session_id {
            inner.session_id = Some(id.to_string());
        }
        let sid = inner.session_id.clone();
        if let Some(stdin) = inner.stdin.as_mut() {
            let _ = Self::write_frame(
                stdin,
                &serde_json::json!({"type": "resume", "session_id": sid}),
                self.config.turn_timeout,
            )
            .await;
        }
        Ok(())
    }

    async fn terminate(&self) -> Result<(), ExternalTransportError> {
        let mut inner = self.io.lock().await;
        if let Some(mut stdin) = inner.stdin.take() {
            let shutdown_timeout = self.config.turn_timeout.min(Duration::from_secs(5));
            let _ = Self::write_frame(
                &mut stdin,
                &serde_json::json!({"type": "shutdown"}),
                shutdown_timeout,
            )
            .await;
            drop(stdin);
        }
        if let Some(mut child) = inner.child.take() {
            let _ = child.kill().await;
        }
        inner.stdout = None;
        if !self.machine.lock().is_terminated() {
            self.machine.lock().transition(SessionState::Terminated)?;
        }
        Ok(())
    }

    fn state(&self) -> SessionState {
        self.machine.lock().state
    }
}

impl SubprocessJsonlTransport {
    async fn run_turn_inner(
        &self,
        inner: &mut SubprocessInner,
        prompt: &str,
        approver: Option<&dyn ExternalApprovalHandler>,
    ) -> Result<ExternalTurnResult, ExternalTransportError> {
        let negotiated = inner.negotiated.clone();
        let req_frame = serde_json::json!({
            "type": "user_input",
            "prompt": prompt,
        });
        let deadline = tokio::time::Instant::now() + self.config.turn_timeout;
        let stdin = inner
            .stdin
            .as_mut()
            .ok_or_else(|| ExternalTransportError::Protocol("stdin closed".into()))?;
        Self::write_frame(stdin, &req_frame, self.config.turn_timeout).await?;

        let mut remaining_bytes = self.config.max_output_bytes;
        let mut text = String::new();
        let mut raw_events = Vec::new();

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(ExternalTransportError::Timeout(self.config.turn_timeout));
            }
            let left = deadline.saturating_duration_since(now);
            let frame = {
                let reader = inner
                    .stdout
                    .as_mut()
                    .ok_or_else(|| ExternalTransportError::Protocol("stdout closed".into()))?;
                Self::read_json_line(
                    reader,
                    left,
                    &mut remaining_bytes,
                    self.config.max_output_bytes,
                )
                .await?
            };
            let Some(val) = frame else {
                return Err(ExternalTransportError::Protocol(
                    "external agent EOF mid-turn".into(),
                ));
            };
            if val.is_null() {
                continue;
            }
            raw_events.push(val.clone());
            let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "agent_message_delta" => {
                    if let Some(d) = val.get("delta").and_then(|v| v.as_str()) {
                        text.push_str(d);
                    }
                }
                "agent_message" => {
                    if let Some(full) = val.get("text").and_then(|v| v.as_str()) {
                        text = full.to_string();
                    }
                }
                "approval_request" => {
                    let req = ExternalApprovalRequest {
                        request_id: val
                            .get("request_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        action: val
                            .get("action")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        risky: val.get("risky").and_then(|v| v.as_bool()).unwrap_or(true),
                    };
                    let decision = if let Some(d) = inner.mediator.pre_decide(&req) {
                        d
                    } else if let Some(handler) = approver {
                        match tokio::time::timeout(
                            self.config.approval_timeout,
                            handler.decide(&req),
                        )
                        .await
                        {
                            Ok(dec) => {
                                if dec.approved {
                                    inner.mediator.record_approval(&req);
                                }
                                dec
                            }
                            Err(_) => MediatorDecision::timeout(),
                        }
                    } else {
                        // 修复原因/依据：无人工或策略处理器时按 fail-closed 拒绝，严禁静默放行高危动作。
                        MediatorDecision::deny("fail-closed: no approval handler attached")
                    };
                    let reply = serde_json::json!({
                        "type": "approval_response",
                        "request_id": req.request_id,
                        "approved": decision.approved,
                        "reason": decision.reason,
                        "timed_out": decision.timed_out,
                    });
                    let write_left = deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .max(Duration::from_millis(1));
                    if let Some(stdin) = inner.stdin.as_mut() {
                        Self::write_frame(stdin, &reply, write_left).await?;
                    }
                }
                "turn_complete" | "result" => {
                    if let Some(summary) = val.get("text").and_then(|v| v.as_str())
                        && text.is_empty()
                    {
                        text = summary.to_string();
                    }
                    break;
                }
                "error" => {
                    let msg = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown external error");
                    return Err(ExternalTransportError::Protocol(msg.to_string()));
                }
                _ => {}
            }
        }

        Ok(ExternalTurnResult {
            final_text: text,
            session_id: inner.session_id.clone(),
            negotiated_capabilities: negotiated,
            raw_events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external::Capability;

    struct ScriptedApprover {
        delay: Duration,
        approve: bool,
    }

    #[async_trait]
    impl ExternalApprovalHandler for ScriptedApprover {
        async fn decide(&self, req: &ExternalApprovalRequest) -> MediatorDecision {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if self.approve {
                MediatorDecision::approve(format!("allowed {}", req.action))
            } else {
                MediatorDecision::deny(format!("denied {}", req.action))
            }
        }
    }

    #[tokio::test]
    async fn subprocess_jsonl_transport_full_lifecycle_and_fail_closed_approval() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock_ext_agent.py");
        std::fs::write(
            &script,
            r#"import json, sys

print(json.dumps({
    "type": "session_configured",
    "session_id": "ext-sess-1",
    "capabilities": ["streaming", "tool_calls", "approval_requests", "unknown_future_cap"]
}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    kind = msg.get("type")
    if kind == "shutdown":
        break
    if kind in ("suspend", "resume"):
        continue
    if kind == "user_input":
        prompt = msg.get("prompt", "")
        if prompt == "ask_risky":
            print(json.dumps({
                "type": "approval_request",
                "request_id": "req-1",
                "action": "bash: rm -rf tmp",
                "risky": True
            }), flush=True)
            resp = json.loads(sys.stdin.readline())
            print(json.dumps({
                "type": "agent_message",
                "text": f"approved={resp['approved']};timed_out={resp['timed_out']}"
            }), flush=True)
        else:
            print(json.dumps({"type": "agent_message_delta", "delta": "hi "}), flush=True)
            print(json.dumps({"type": "agent_message_delta", "delta": prompt}), flush=True)
        print(json.dumps({"type": "turn_complete"}), flush=True)
"#,
        )
        .unwrap();

        let mut cfg = ExternalAgentConfig::new("python3", vec![script.display().to_string()]);
        cfg.approval_policy = MediatorPolicy::ForwardFirstOnly;
        cfg.approval_timeout = Duration::from_millis(80);
        cfg.turn_timeout = Duration::from_secs(5);

        let transport = SubprocessJsonlTransport::new(cfg);
        assert_eq!(transport.state(), SessionState::Created);
        let negotiated = transport.start().await.expect("start handshake");
        assert_eq!(transport.state(), SessionState::Active);
        assert!(negotiated.supports(Capability::Streaming));
        assert!(negotiated.supports(Capability::ApprovalRequests));
        assert!(!negotiated.supports(Capability::McpTools));

        // 1. 审批超时 → fail-closed 拒绝并上报给子进程
        let timeout_approver = ScriptedApprover {
            delay: Duration::from_millis(250),
            approve: true,
        };
        let timed_out_turn = transport
            .run_turn("ask_risky", Some(&timeout_approver))
            .await
            .expect("turn completes with denied reply");
        assert_eq!(timed_out_turn.final_text, "approved=False;timed_out=True");

        // 2. 允许后 → ForwardFirstOnly 记住前缀，第二次无 handler 仍自动批准
        let allow_approver = ScriptedApprover {
            delay: Duration::ZERO,
            approve: true,
        };
        let allowed_turn = transport
            .run_turn("ask_risky", Some(&allow_approver))
            .await
            .expect("approved");
        assert_eq!(allowed_turn.final_text, "approved=True;timed_out=False");

        let cached_turn = transport
            .run_turn("ask_risky", None)
            .await
            .expect("remembered by ForwardFirstOnly");
        assert_eq!(cached_turn.final_text, "approved=True;timed_out=False");

        // 3. suspend -> resume -> echo -> terminate 五态迁移
        transport.suspend().await.expect("suspend");
        assert_eq!(transport.state(), SessionState::Suspended);
        transport.resume(Some("ext-sess-1")).await.expect("resume");
        assert_eq!(transport.state(), SessionState::Resumed);
        let after_resume = transport
            .run_turn("after", None)
            .await
            .expect("resumed turn");
        assert_eq!(after_resume.final_text, "hi after");
        assert_eq!(after_resume.session_id.as_deref(), Some("ext-sess-1"));

        transport.terminate().await.expect("terminate");
        assert_eq!(transport.state(), SessionState::Terminated);
    }
}
