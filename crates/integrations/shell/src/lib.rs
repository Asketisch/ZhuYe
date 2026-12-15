//! `shell` — 常驻 shell 会话池(WP16 收编 ZhuYe-Desktop
//! `src-tauri/src/shell_sessions.rs` 的 registry + `commands/shell.rs` 的
//! pump 正确性细节)。
//!
//! 与内置 `bash` 工具的区别:bash 是**一次性**命令(跑完拿全部输出);
//! 本 crate 是**可交互**的长驻会话—— 启动进程 → 随时读增量输出 →
//! 写 stdin → kill。典型场景:REPL、watch、dev server、需要提前中断的
//! 长任务。
//!
//! ## 正确性细节(自桌面端原样保留,均有依据)
//!
//! - **有界分块读取 + `from_utf8_lossy`**:非 UTF-8 输出不能让
//!   reader 提前退出并堵塞子进程的管道(否则进程写满 pipe 后卡死);
//! - **锁不跨 await**:等待退出用 `try_wait` 轮询,输出锁只在读快照时
//!   短暂持有 —— 否则进程关闭 stdout 后仍在运行时无法 kill;
//! - **锁覆盖序号与发送**:输出序号在拿锁后分配,保证 stdout/stderr/exit
//!   的序号与写入顺序一致。
//!
//! PTY(resize / raw mode)**明确不做**(桌面端同样没有,共同缺口)。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;
use regex::Regex;
use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use tokio::sync::{Mutex as AsyncMutex, watch};

const MAX_BUFFER_BYTES: usize = 1024 * 1024;

/// 单会话输出缓冲(按流分段;`read` 工具取增量)。
#[derive(Debug, Default)]
pub struct OutputBuffer {
    pub stdout: String,
    pub stderr: String,
    /// 进程退出码;`None` = 仍在运行。
    pub exit_code: Option<i32>,
    /// 单调递增序号(stdout + stderr 合计)。
    pub seq: u64,
    /// 尚未报告的 stdout 丢弃字节数。
    pub stdout_dropped: usize,
    /// 尚未报告的 stderr 丢弃字节数。
    pub stderr_dropped: usize,
}

fn append_bounded(target: &mut String, dropped: &mut usize, text: &str) {
    target.push_str(text);
    if target.len() > MAX_BUFFER_BYTES {
        // 修复原因:长期无人读取或无换行的输出会无限占用内存;丢弃旧内容并报告。
        let mut remove = target.len() - MAX_BUFFER_BYTES;
        while !target.is_char_boundary(remove) {
            remove += 1;
        }
        target.drain(..remove);
        *dropped = dropped.saturating_add(remove);
    }
}

/// Windows Job Object 句柄 —— ShellSession 整树终止的实现载体。
///
/// 创建时设 `KILL_ON_JOB_CLOSE`:会话 kill() 走 `terminate()`(整树立即
/// 终止,孙进程即使父死也杀得到);句柄 drop 关闭时作业内残存进程一并
/// 终止 —— 比 Unix 侧「kill_on_drop 只杀直接子进程」更强,属有意收紧:
/// 桌面会话池销毁会话不应留孤儿进程。
/// 任何一步 FFI 失败 → None,行为降级为修复前(仅杀直接子进程)。
#[cfg(windows)]
struct JobHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for JobHandle {}

#[cfg(windows)]
impl JobHandle {
    fn create_kill_on_close() -> Arc<std::sync::Mutex<Option<JobHandle>>> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        let slot = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                tracing::warn!("CreateJobObjectW 失败:shell kill 降级为仅杀直接子进程");
                None
            } else {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of_val(&info) as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    tracing::warn!("SetInformationJobObject 失败:shell kill 降级为仅杀直接子进程");
                    None
                } else {
                    Some(JobHandle(job))
                }
            }
        };
        Arc::new(std::sync::Mutex::new(slot))
    }

    /// 把已 spawn 的进程挂进作业;此后它衍生的一切子进程自动是成员。
    fn assign(&mut self, pid: u32) {
        if pid == 0 {
            return;
        }
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                tracing::warn!(pid, "OpenProcess 失败:shell kill 降级为仅杀直接子进程");
                return;
            }
            if AssignProcessToJobObject(self.0, process) == 0 {
                tracing::warn!(
                    pid,
                    "AssignProcessToJobObject 失败:kill 降级为仅杀直接子进程"
                );
            }
            CloseHandle(process);
        }
    }

    /// 整树终止(异步发起;直接子进程随后由 start_kill 幂等收尾)。
    fn terminate(&mut self) -> bool {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe { TerminateJobObject(self.0, u32::MAX) != 0 }
    }
}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE:关句柄即清场。
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// 一个运行中的 shell 会话。
pub struct ShellSession {
    pub id: String,
    pub command: String,
    /// 子进程句柄(kill / try_wait 用;监视任务回收退出的进程)。
    pub child: Arc<AsyncMutex<Option<Child>>>,
    /// 输出缓冲(pump 任务写,`read` 工具消费)。
    pub output: Arc<Mutex<OutputBuffer>>,
    /// 兼容保留的读取游标;读取后缓冲已清空,游标归零。
    pub cursor: Arc<Mutex<(usize, usize)>>,
    stdin: Arc<AsyncMutex<Option<tokio::process::ChildStdin>>>,
    signal: watch::Sender<u64>,
    kill_requested: AtomicBool,
    /// Unix:独立进程组 ID(与首进程 PID 相等)。
    /// 修复原因/依据:watcher 在首进程退出后会 take 走 `self.child`,把 pgid 独立持久化
    /// 在 Option<Child> 之外后,后续 `kill` / `remove` 仍能按 `-pgid` 清理仍在运行的孤儿孙进程。
    #[cfg(unix)]
    pgid: Option<i32>,
    /// Windows:会话的 Job Object(整树终止句柄;与 Unix 进程组对等)。
    /// None = 作业创建失败,降级为仅杀直接子进程(修复前行为)。
    #[cfg(windows)]
    job: Arc<std::sync::Mutex<Option<JobHandle>>>,
}

impl ShellSession {
    /// 启动一个 shell 会话:spawn 子进程 + 两条 pump 任务(分块容错解码,
    /// 退出后写 exit code)。
    ///
    /// `argv` 直接透传(首个元素是程序,其余为参数)—— 调用方自行决定
    /// 是否包 `sh -c`;MCP server 层统一包,库层不强制。
    pub fn spawn(
        id: String,
        argv: Vec<String>,
        cwd: &std::path::Path,
        env_clear: bool,
    ) -> std::io::Result<Self> {
        if argv.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "shell command must not be empty",
            ));
        }
        let mut command = tokio::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true);
        // 为整条命令创建独立进程组,终止时可以一并清理普通子进程;
        // Windows 用 Job Object 达成同一语义(成员关系挂进程,父死杀得到)。
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        let job = JobHandle::create_kill_on_close();
        if env_clear {
            // 与框架其它 spawn 子进程一致:不继承宿主凭据。
            command.env_clear();
            command.env("HOME", std::env::var("HOME").unwrap_or_default());
            command.env("PATH", std::env::var("PATH").unwrap_or_default());
            // Windows 运行时候选变量:缺 SystemRoot 时 CRT 程序在输出前
            // 即崩溃(与 lsp / mcp 的 inject_safe_env 同口径)。
            #[cfg(windows)]
            for key in [
                "SystemRoot",
                "windir",
                "ComSpec",
                "PATHEXT",
                "USERPROFILE",
                "TEMP",
                "TMP",
                "APPDATA",
                "LOCALAPPDATA",
                "HOMEDRIVE",
                "HOMEPATH",
            ] {
                if let Ok(value) = std::env::var(key) {
                    command.env(key, value);
                }
            }
        }
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let pgid = child.id().and_then(|id| i32::try_from(id).ok());
        #[cfg(windows)]
        {
            let mut job_slot = job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = job_slot.as_mut() {
                handle.assign(child.id().unwrap_or(0));
            }
        }
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let stdin = child.stdin.take().expect("piped");

        let (signal, _) = watch::channel(0u64);
        let session = Self {
            id,
            command: argv.join(" "),
            child: Arc::new(AsyncMutex::new(Some(child))),
            output: Arc::new(Mutex::new(OutputBuffer::default())),
            cursor: Arc::new(Mutex::new((0, 0))),
            stdin: Arc::new(AsyncMutex::new(Some(stdin))),
            signal,
            kill_requested: AtomicBool::new(false),
            #[cfg(unix)]
            pgid,
            #[cfg(windows)]
            job,
        };

        // 两条 pump:有界分块读取并容错解码(细节见模块 doc)。
        pump_stream(stdout, session.output.clone(), session.signal.clone(), true);
        pump_stream(
            stderr,
            session.output.clone(),
            session.signal.clone(),
            false,
        );

        // 退出监视:try_wait 轮询(50ms;不在锁内 await),退出码写入缓冲并广播 watch 信号。
        let child_lock = session.child.clone();
        let out_buf = session.output.clone();
        let exit_sig = session.signal.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let mut guard = child_lock.lock().await;
                let Some(child) = guard.as_mut() else {
                    break; // 句柄已被移除。
                };
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let code = status.code().unwrap_or(-1);
                        let mut buf = out_buf.lock();
                        buf.exit_code = Some(code);
                        buf.seq += 1;
                        let OutputBuffer {
                            stdout,
                            stdout_dropped,
                            ..
                        } = &mut *buf;
                        append_bounded(stdout, stdout_dropped, &format!("\n[exit {code}]\n"));
                        guard.take();
                        drop(buf);
                        exit_sig.send_modify(|n| *n = n.wrapping_add(1));
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        out_buf.lock().exit_code = Some(-1);
                        guard.take();
                        exit_sig.send_modify(|n| *n = n.wrapping_add(1));
                        break;
                    }
                }
            }
        });

        Ok(session)
    }

    /// 写 stdin(会话可能已退出 → `Ok(false)`)。
    pub async fn write_stdin(&self, input: &str) -> std::io::Result<bool> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Ok(false);
        };
        stdin.write_all(input.as_bytes()).await?;
        stdin.flush().await?;
        Ok(true)
    }

    /// 关闭 stdin(让读 stdin 的程序收到 EOF 自然退出)。
    pub async fn close_stdin(&self) {
        *self.stdin.lock().await = None;
    }

    /// 取走增量输出,并返回进程是否已退出。
    pub fn read_delta(&self) -> (OutputDelta, bool) {
        let mut buf = self.output.lock();
        let mut cursor = self.cursor.lock();
        let mut stdout = std::mem::take(&mut buf.stdout);
        let mut stderr = std::mem::take(&mut buf.stderr);
        let stdout_dropped = std::mem::take(&mut buf.stdout_dropped);
        let stderr_dropped = std::mem::take(&mut buf.stderr_dropped);
        if stdout_dropped > 0 {
            stdout.insert_str(0, &format!("[stdout 已丢弃 {stdout_dropped} 字节]\n"));
        }
        if stderr_dropped > 0 {
            stderr.insert_str(0, &format!("[stderr 已丢弃 {stderr_dropped} 字节]\n"));
        }
        *cursor = (0, 0);
        (
            OutputDelta {
                stdout,
                stderr,
                exit_code: buf.exit_code,
                seq: buf.seq,
            },
            buf.exit_code.is_some(),
        )
    }

    /// 零轮询阻塞等待进程退出或输出匹配指定正则（超时仍保持后台进程存活）。
    ///
    /// 返回 `(增量输出, 是否已退出, 是否命中正则模式, 是否超时)`。
    pub async fn wait_for(
        &self,
        pattern: Option<&str>,
        timeout: std::time::Duration,
    ) -> Result<(OutputDelta, bool, bool, bool), String> {
        let re = match pattern.map(str::trim).filter(|p| !p.is_empty()) {
            Some(pat) => Some(Regex::new(pat).map_err(|e| format!("invalid pattern: {e}"))?),
            None => None,
        };
        let mut rx = self.signal.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let _ = rx.borrow_and_update();
            let (exited, matched) = {
                let buf = self.output.lock();
                let is_exited = buf.exit_code.is_some();
                let is_matched = re
                    .as_ref()
                    .is_some_and(|r| r.is_match(&buf.stdout) || r.is_match(&buf.stderr));
                (is_exited, is_matched)
            };
            if exited || matched {
                let (delta, exited_now) = self.read_delta();
                return Ok((delta, exited_now, matched, false));
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    let (delta, exited_now) = self.read_delta();
                    return Ok((delta, exited_now, false, true));
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        let (delta, exited_now) = self.read_delta();
                        return Ok((delta, exited_now, false, false));
                    }
                }
            }
        }
    }

    /// kill(SIGKILL)。返回是否还有一个活进程/进程组可杀。
    pub async fn kill(&self) -> bool {
        // 先拿 child 锁与 watcher 同步回收状态,但不再以 guard.as_mut().is_some() 为前提:
        // 即使直接子进程已退出(child 已被 take 置 None),持久化的 pgid / JobHandle 仍代表存活的后代进程组。
        let mut guard = self.child.lock().await;
        if self.kill_requested.swap(true, Ordering::AcqRel) {
            return false;
        }
        #[cfg(unix)]
        let killed = if let Some(pgid) = self.pgid {
            // 修复原因/依据:原实现在 guard.as_mut() 为 None 时直接返回 false,导致首进程退出后
            // 仍在后台运行(如 `sleep 60 &`)的同进程组孙进程无法被 `kill` / `remove` 清理。
            unsafe { libc::kill(-pgid, libc::SIGKILL) == 0 }
        } else {
            guard.as_mut().is_some_and(|c| c.start_kill().is_ok())
        };
        #[cfg(not(unix))]
        let killed = {
            // 先作业整树终止(孙进程一并),再杀尚存的直接子进程(幂等)。
            let job_killed = self
                .job
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .is_some_and(|handle| handle.terminate());
            let child_killed = guard.as_mut().is_some_and(|c| c.start_kill().is_ok());
            job_killed || child_killed
        };
        if !killed {
            self.kill_requested.store(false, Ordering::Release);
            return false;
        }
        // 保留句柄供监视任务回收并发布退出状态,即使调用方取消也不丢状态。
        true
    }
}

impl Drop for ShellSession {
    fn drop(&mut self) {
        // 修复原因/依据：此前 ShellSession 缺乏 Drop 清理，若调用方或会话池未显式调用
        // kill()/remove() 即丢弃会话，Unix 进程组会继续残留在后台成为孤儿进程。
        #[cfg(unix)]
        {
            if !self.kill_requested.swap(true, Ordering::AcqRel) {
                if let Some(pgid) = self.pgid {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                } else if let Ok(mut guard) = self.child.try_lock() {
                    if let Some(ref mut child) = *guard {
                        let _ = child.start_kill();
                    }
                }
            }
        }
        // Windows 侧通过 JobHandle::drop（KILL_ON_JOB_CLOSE）随结构体销毁整树回收。
    }
}

/// `read_delta` 的返回。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDelta {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub seq: u64,
}

/// 单流 pump:有界读取并容错解码写入缓冲。
fn pump_stream<R>(
    reader: R,
    buffer: Arc<Mutex<OutputBuffer>>,
    signal: watch::Sender<u64>,
    is_stdout: bool,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut reader = reader;
        let mut chunk = [0u8; 8192];
        let mut pending = Vec::new();
        while let Ok(n) = reader.read(&mut chunk).await {
            pending.extend_from_slice(&chunk[..n]);
            // 保留跨块的不完整 UTF-8 序列,非法字节仍按替换字符输出。
            let tail = if n == 0 {
                0
            } else {
                (1..=pending.len().min(3)).rev().find(|&len| {
                            matches!(std::str::from_utf8(&pending[pending.len() - len..]), Err(e) if e.valid_up_to() == 0 && e.error_len().is_none())
                        }).unwrap_or(0)
            };
            let end = pending.len() - tail;
            let line = String::from_utf8_lossy(&pending[..end]);
            let mut buf = buffer.lock();
            if is_stdout {
                let OutputBuffer {
                    stdout,
                    stdout_dropped,
                    ..
                } = &mut *buf;
                append_bounded(stdout, stdout_dropped, &line);
            } else {
                let OutputBuffer {
                    stderr,
                    stderr_dropped,
                    ..
                } = &mut *buf;
                append_bounded(stderr, stderr_dropped, &line);
            }
            buf.seq += 1;
            drop(buf);
            signal.send_modify(|s| *s = s.wrapping_add(1));
            pending.drain(..end);
            if n == 0 {
                break;
            }
        }
    });
}

/// 默认最大活跃 shell 会话数，防止长期运行期间无限堆积子进程。
pub const DEFAULT_MAX_SESSIONS: usize = 64;

/// 会话池:id → 会话(线程安全;`take` 语义保留桌面端 API 形状)。
pub struct ShellSessions {
    processes: Mutex<HashMap<String, Arc<ShellSession>>>,
    seq: AtomicU64,
    max_sessions: usize,
}

impl Default for ShellSessions {
    fn default() -> Self {
        Self {
            processes: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
            max_sessions: DEFAULT_MAX_SESSIONS,
        }
    }
}

impl ShellSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造指定并发会话上限的会话池（下限为 1，便于测试与嵌入式宿主配额控制）。
    pub fn with_max_sessions(max_sessions: usize) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            ..Self::default()
        }
    }

    /// 满容量时优先淘汰已退出的旧会话（按 id 升序淘汰最早会话），避免僵尸记录占满配额。
    fn gc_exited_until_below_cap(map: &mut HashMap<String, Arc<ShellSession>>, cap: usize) {
        if map.len() < cap {
            return;
        }
        let mut exited_ids: Vec<String> = map
            .iter()
            .filter(|(_, sess)| sess.output.lock().exit_code.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        exited_ids.sort();
        for id in exited_ids {
            if map.len() < cap {
                break;
            }
            map.remove(&id);
        }
    }

    /// spawn 并注册;id 自动分配(`sh-<8hex>`)。
    pub fn run(
        &self,
        argv: Vec<String>,
        cwd: &std::path::Path,
        env_clear: bool,
    ) -> std::io::Result<Arc<ShellSession>> {
        {
            let mut map = self.processes.lock();
            Self::gc_exited_until_below_cap(&mut map, self.max_sessions);
            if map.len() >= self.max_sessions {
                return Err(std::io::Error::other(format!(
                    "shell session limit reached ({})",
                    self.max_sessions
                )));
            }
        }
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("sh-{:08x}", n);
        let session = Arc::new(ShellSession::spawn(id.clone(), argv, cwd, env_clear)?);
        let inserted = {
            let mut map = self.processes.lock();
            Self::gc_exited_until_below_cap(&mut map, self.max_sessions);
            if map.len() >= self.max_sessions {
                false
            } else {
                map.insert(id, session.clone());
                true
            }
        };
        if !inserted {
            drop(session);
            return Err(std::io::Error::other(format!(
                "shell session limit reached ({})",
                self.max_sessions
            )));
        }
        Ok(session)
    }

    /// 关闭全部仍在池中的会话并终止其进程树（供 server stdin EOF 或宿主退出调用）。
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<ShellSession>> = {
            let mut map = self.processes.lock();
            map.drain().map(|(_, sess)| sess).collect()
        };
        for sess in sessions {
            sess.kill().await;
        }
    }

    /// 取会话(不摘除;kill / read 后仍可寻址)。
    pub fn get(&self, id: &str) -> Option<Arc<ShellSession>> {
        self.processes.lock().get(id).cloned()
    }

    /// 列全部会话 id。
    pub fn list(&self) -> Vec<String> {
        self.processes.lock().keys().cloned().collect()
    }

    /// 移除会话(先 kill):
    /// - `None`:会话不存在;
    /// - `Some(true)`:会话存在且确实杀死了存活进程/进程组;
    /// - `Some(false)`:会话存在但进程与后台进程组均已提前退出。
    pub async fn remove_with_status(&self, id: &str) -> Option<bool> {
        let session = self.processes.lock().remove(id)?;
        Some(session.kill().await)
    }

    /// 移除会话(先 kill),返回会话原本是否存在。
    pub async fn remove(&self, id: &str) -> bool {
        self.remove_with_status(id).await.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_is_bounded_and_counts_discarded_utf8() {
        let mut output = String::new();
        let mut dropped = 0;
        append_bounded(&mut output, &mut dropped, &"中".repeat(MAX_BUFFER_BYTES));
        assert!(output.len() <= MAX_BUFFER_BYTES);
        assert_eq!(output.len() + dropped, MAX_BUFFER_BYTES * 3);
    }

    #[tokio::test]
    async fn pump_preserves_split_unicode_and_bounds_unterminated_output() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(16384);
        let buffer = Arc::new(Mutex::new(OutputBuffer::default()));
        let (signal_tx, _signal_rx) = watch::channel(0u64);
        pump_stream(reader, buffer.clone(), signal_tx, true);
        writer.write_all(&[0xe4]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        writer.write_all(&[0xb8, 0xad]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(buffer.lock().stdout, "中");
        let large = vec![b'x'; MAX_BUFFER_BYTES + 8192];
        writer.write_all(&large).await.unwrap();
        writer.shutdown().await.unwrap();
        for _ in 0..100 {
            if buffer.lock().stdout_dropped > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let output = buffer.lock();
        assert!(output.stdout.len() <= MAX_BUFFER_BYTES);
        assert!(output.stdout_dropped > 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_captures_stdout_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        let session = pool
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "echo hello-shell; echo err-line >&2".into(),
                ],
                dir.path(),
                true,
            )
            .unwrap();
        // 等退出(exit code 写入即完成)。read_delta 消费游标 —— 增量必须
        // 累积拼接,而不是用最后一次覆盖(最后一次往往只剩 exit 行)。
        let mut all_stdout = String::new();
        let mut all_stderr = String::new();
        let mut exit_code = None;
        for _ in 0..100 {
            let (delta, exited) = session.read_delta();
            all_stdout.push_str(&delta.stdout);
            all_stderr.push_str(&delta.stderr);
            if let Some(code) = delta.exit_code {
                exit_code = Some(code);
            }
            if exited {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(exit_code, Some(0));
        assert!(all_stdout.contains("hello-shell"), "{all_stdout}");
        assert!(all_stderr.contains("err-line"), "{all_stderr}");
        assert!(all_stdout.contains("[exit 0]"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_delta_returns_only_increment() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        let session = pool
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "echo one; sleep 0.3; echo two".into(),
                ],
                dir.path(),
                true,
            )
            .unwrap();
        // 第一批读到 "one"。修复原因(windows-11-arm run 49257199016):
        // ARM 模拟层启动 sh 较慢,120ms 定时点可能在首行落盘前到达,
        // 定长 sleep 把启动噪声当断言失败。改轮询等增量出现(下限 5s,
        // 与 wait_for 同纪律),时序只影响等待时长、不影响断言口径。
        let mut first_stdout = String::new();
        for _ in 0..100 {
            let (delta, _) = session.read_delta();
            first_stdout.push_str(&delta.stdout);
            if first_stdout.contains("one") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(first_stdout.contains("one"), "{first_stdout}");
        // 等第二行(同样轮询;此时 sleep 0.3 已过半,不会等太久)。
        let mut second_stdout = String::new();
        for _ in 0..100 {
            let (delta, _) = session.read_delta();
            second_stdout.push_str(&delta.stdout);
            if second_stdout.contains("two") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            !second_stdout.contains("one") && second_stdout.contains("two"),
            "增量应不含已读内容:{second_stdout}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kill_stops_running_process() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        let session = pool
            .run(vec!["sleep".into(), "30".into()], dir.path(), true)
            .unwrap();
        assert!(session.kill().await, "活进程应可杀");
        // 再杀一次:终止请求已发出,返回 false。
        assert!(!session.kill().await);
        let mut exit_code = None;
        for _ in 0..100 {
            let (delta, exited) = session.read_delta();
            if exited {
                exit_code = delta.exit_code;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(exit_code.is_some(), "终止后必须可观察到退出状态");
        assert!(pool.remove(&session.id).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_terminates_background_children() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("child-finished");
        let command = format!("(sleep 1; touch '{}') & echo ready; wait", marker.display());
        let session = ShellSessions::new()
            .run(vec!["sh".into(), "-c".into(), command], dir.path(), true)
            .unwrap();
        let mut ready = false;
        for _ in 0..100 {
            if session.read_delta().0.stdout.contains("ready") {
                ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(ready, "后台子进程必须在终止前启动");
        assert!(session.kill().await);
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        assert!(!marker.exists(), "终止会话后后台子进程不应继续执行");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remove_kills_surviving_background_children_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("orphan-finished");
        // 首进程 sh 不 wait 直接退出,留下同进程组后台孙进程 sleep 后创建标记文件。
        let command = format!("(sleep 1; touch '{}') & echo spawned", marker.display());
        let pool = ShellSessions::new();
        let session = pool
            .run(vec!["sh".into(), "-c".into(), command], dir.path(), true)
            .unwrap();
        // 等到首进程退出且 watcher 完成 guard.take()。
        let mut exited = false;
        for _ in 0..80 {
            let (delta, done) = session.read_delta();
            let _ = delta;
            if done {
                exited = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(exited, "首进程应已退出并清空 child 句柄");
        // 虽已 exited,但后台孙进程仍在同一进程组中:remove_with_status 应返回 Some(true) 并杀死孙进程。
        assert_eq!(pool.remove_with_status(&session.id).await, Some(true));
        // 再移除未知会话返回 None。
        assert_eq!(pool.remove_with_status(&session.id).await, None);
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "首进程退出后孤立的后台孙进程必须被 remove 杀死"
        );
    }

    #[tokio::test]
    async fn empty_argv_returns_invalid_input() {
        let dir = tempfile::tempdir().unwrap();
        let result = ShellSessions::new().run(Vec::new(), dir.path(), true);
        assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::InvalidInput));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdin_write_reaches_process() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        // cat 读 stdin 回显到 stdout。
        let session = pool.run(vec!["cat".into()], dir.path(), true).unwrap();
        assert!(session.write_stdin("echo via-stdin\n").await.unwrap());
        for _ in 0..40 {
            let (delta, _) = session.read_delta();
            if delta.stdout.contains("via-stdin") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("stdin 内容未回显");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_utf8_output_does_not_break_pump() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        // 非法 UTF-8 字节(POSIX 八进制转义)+ 后续正常行:容错解码不能让
        // reader 提前退出。增量累积(read_delta 消费游标)。
        let session = pool
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'bad\\377\\376 bytes\\n'; echo after-binary".into(),
                ],
                dir.path(),
                true,
            )
            .unwrap();
        let mut all_stdout = String::new();
        for _ in 0..60 {
            let (delta, exited) = session.read_delta();
            all_stdout.push_str(&delta.stdout);
            if exited && all_stdout.contains("after-binary") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("非 UTF-8 输出后 pump 应继续工作(累积:{all_stdout})");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_for_wakes_on_regex_pattern_then_exit() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::new();
        let session = pool
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "sleep 0.08; echo 'Listening on :8080'; sleep 0.12; echo 'bye'".into(),
                ],
                dir.path(),
                true,
            )
            .unwrap();
        let (delta, exited, matched, timed_out) = session
            .wait_for(Some("Listening on"), std::time::Duration::from_secs(5))
            .await
            .expect("regex match wait");
        assert!(!timed_out);
        assert!(matched);
        assert!(!exited, "命中就绪日志时进程仍在运行");
        assert!(delta.stdout.contains("Listening on :8080"));

        let (end_delta, exited2, _, timed_out2) = session
            .wait_for(None, std::time::Duration::from_secs(5))
            .await
            .expect("exit wait");
        assert!(!timed_out2);
        assert!(exited2);
        assert_eq!(end_delta.exit_code, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_terminates_running_process_group_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("leaked-on-drop");
        let cmd = format!("(sleep 1; touch '{}') & wait", marker.display());
        let session = ShellSession::spawn(
            "sh-drop-test".into(),
            vec!["sh".into(), "-c".into(), cmd],
            dir.path(),
            true,
        )
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // 不显式调 kill()，直接 drop ShellSession 必须连带清理后台进程组。
        drop(session);
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "Drop 必须终止整个进程组，防止孤儿进程写标记文件"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_gc_exited_and_enforce_max_limit_and_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ShellSessions::with_max_sessions(2);

        // 2 个已退出的短会话：第 3 个 run 触发已退出会话 GC 后应放行。
        let s1 = pool
            .run(
                vec!["sh".into(), "-c".into(), "echo a".into()],
                dir.path(),
                true,
            )
            .unwrap();
        let s2 = pool
            .run(
                vec!["sh".into(), "-c".into(), "echo b".into()],
                dir.path(),
                true,
            )
            .unwrap();
        s1.wait_for(None, std::time::Duration::from_secs(3))
            .await
            .unwrap();
        s2.wait_for(None, std::time::Duration::from_secs(3))
            .await
            .unwrap();

        let a1 = pool
            .run(vec!["sleep".into(), "30".into()], dir.path(), true)
            .unwrap();
        let a2 = pool
            .run(vec!["sleep".into(), "30".into()], dir.path(), true)
            .unwrap();
        // 池中 2 个活跃进程已满，第 3 个应被限流拒绝。
        let rejected = pool.run(vec!["sleep".into(), "30".into()], dir.path(), true);
        assert!(rejected.is_err(), "活跃会话满配额时不得无界扩张");

        drop(a1);
        drop(a2);
        pool.shutdown().await;
        assert!(pool.list().is_empty(), "shutdown 后会话池必须清空");
    }
}
