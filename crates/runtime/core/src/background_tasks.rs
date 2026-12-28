//! `background_tasks` —— Background Task Injection(P2 `background-tasks`)。
//!
//! 后台 bash/subagent 任务 stub:spawn 后异步完成,结果在 turn 边界注入。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zhuye_protocol::{
    BackgroundTaskEvent, BackgroundTaskStatusMirror, EVENT_ID_NONE, Event, EventMsg,
};

static BG_TASK_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn output_tail_preview(text: &str) -> String {
    const MAX: usize = 400;
    let trimmed = text.trim();
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - MAX;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &trimmed[start..])
}

/// 后台任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Killed,
}

impl BackgroundTaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Killed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    pub fn to_mirror(self) -> BackgroundTaskStatusMirror {
        match self {
            Self::Pending => BackgroundTaskStatusMirror::Pending,
            Self::Running => BackgroundTaskStatusMirror::Running,
            Self::Completed => BackgroundTaskStatusMirror::Completed,
            Self::Failed => BackgroundTaskStatusMirror::Failed,
            Self::Killed => BackgroundTaskStatusMirror::Killed,
        }
    }
}

/// 后台任务记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    pub kind: String,
    pub payload: String,
    pub status: BackgroundTaskStatus,
    pub result: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub notify_on_finish: bool,
    #[serde(default)]
    pub delivered: bool,
}

fn default_true() -> bool {
    true
}

/// 后台任务队列 —— 维护任务状态、watch 完成信号、取消令牌与客户端状态镜像推送。
#[derive(Debug)]
pub struct BackgroundTaskQueue {
    tasks: Mutex<Vec<BackgroundTask>>,
    signal: watch::Sender<u64>,
    task_cancels: Mutex<HashMap<String, CancellationToken>>,
    event_tx: Mutex<Option<mpsc::Sender<Event>>>,
    watch_policy: Mutex<Option<Arc<zhuye_tools::BackgroundWatchPolicy>>>,
}

impl Default for BackgroundTaskQueue {
    fn default() -> Self {
        let (signal, _) = watch::channel(0u64);
        Self {
            tasks: Mutex::new(Vec::new()),
            signal,
            task_cancels: Mutex::new(HashMap::new()),
            event_tx: Mutex::new(None),
            watch_policy: Mutex::new(None),
        }
    }
}

impl BackgroundTaskQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定会话扇出事件通道（由 `submission_loop` 安装，供后台进程实时向客户端推送状态变化）。
    pub fn set_event_tx(&self, tx: mpsc::Sender<Event>) {
        *self.event_tx.lock() = Some(tx);
    }

    /// 绑定插件/线程共享的自动唤醒策略句柄。
    pub fn set_watch_policy(&self, policy: Arc<zhuye_tools::BackgroundWatchPolicy>) {
        *self.watch_policy.lock() = Some(policy);
    }

    /// 订阅后台任务状态变更序号（调用方应先 subscribe 再查状态，防止竞态漏唤醒）。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.signal.subscribe()
    }

    /// 主动唤醒信号接收端（例如当前回合刚收尾时重检队列）。
    pub fn notify_signal(&self) {
        self.signal.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    fn emit_task_event(&self, task: &BackgroundTask) {
        let Some(tx) = self.event_tx.lock().clone() else {
            return;
        };
        let auto_wake = task.notify_on_finish
            && self.watch_policy.lock().as_ref().is_some_and(|p| {
                // 修复原因/依据：include_failed=false 时 Failed 终态不会触发 bg-wake-*，
                // 此前仍上报 auto_wake=true 会误导前端持续阻塞消息队列。
                p.auto_wake_on_finish()
                    && (task.status != BackgroundTaskStatus::Failed || p.include_failed())
            });
        let elapsed_ms = task
            .finished_at_ms
            .unwrap_or_else(now_unix_ms)
            .saturating_sub(task.started_at_ms);
        let output_preview = task.result.as_deref().map(output_tail_preview);
        let ev = Event::new(
            EVENT_ID_NONE,
            EventMsg::BackgroundTaskUpdated(BackgroundTaskEvent {
                task_id: task.id.clone(),
                kind: task.kind.clone(),
                command: task.payload.clone(),
                status: task.status.to_mirror(),
                exit_code: task.exit_code,
                elapsed_ms,
                output_preview,
                auto_wake,
            }),
        );
        let _ = tx.try_send(ev);
    }

    /// 注册 pending 任务并绑定每任务取消令牌。
    pub fn register_with_cancel(
        &self,
        id: impl Into<String>,
        kind: impl Into<String>,
        payload: impl Into<String>,
        cancel: CancellationToken,
    ) {
        let id = id.into();
        let task = BackgroundTask {
            id: id.clone(),
            kind: kind.into(),
            payload: payload.into(),
            status: BackgroundTaskStatus::Pending,
            result: None,
            exit_code: None,
            started_at_ms: now_unix_ms(),
            finished_at_ms: None,
            notify_on_finish: true,
            delivered: false,
        };
        self.task_cancels.lock().insert(id, cancel);
        self.tasks.lock().push(task.clone());
        self.emit_task_event(&task);
        self.notify_signal();
    }

    /// 注册 pending 任务（兼容既有无取消令牌调用方）。
    pub fn register(
        &self,
        id: impl Into<String>,
        kind: impl Into<String>,
        payload: impl Into<String>,
    ) {
        self.register_with_cancel(id, kind, payload, CancellationToken::new());
    }

    /// 标记任务进入运行态。
    pub fn mark_running(&self, id: &str) -> bool {
        let updated = {
            let mut g = self.tasks.lock();
            if let Some(t) = g.iter_mut().find(|t| t.id == id) {
                // 修复原因/依据：任务可能在 spawn 调度窗口内已被 kill，若无守卫会被晚到的 mark_running 覆盖回 Running。
                if t.status.is_terminal() {
                    None
                } else {
                    t.status = BackgroundTaskStatus::Running;
                    Some(t.clone())
                }
            } else {
                None
            }
        };
        if let Some(task) = updated {
            self.emit_task_event(&task);
            self.notify_signal();
            true
        } else {
            false
        }
    }

    /// 标记任务失败并记录可选退出码与输出详情。
    pub fn fail_with_code(
        &self,
        id: &str,
        exit_code: Option<i32>,
        reason: impl Into<String>,
    ) -> bool {
        self.task_cancels.lock().remove(id);
        let updated = {
            let mut g = self.tasks.lock();
            if let Some(t) = g.iter_mut().find(|t| t.id == id) {
                if t.status == BackgroundTaskStatus::Killed {
                    return false;
                }
                t.status = BackgroundTaskStatus::Failed;
                t.exit_code = exit_code;
                t.finished_at_ms = Some(now_unix_ms());
                t.result = Some(reason.into());
                Some(t.clone())
            } else {
                None
            }
        };
        if let Some(task) = updated {
            self.emit_task_event(&task);
            self.notify_signal();
            true
        } else {
            false
        }
    }

    /// 标记任务失败并写入原因（兼容既有签名）。
    pub fn fail(&self, id: &str, reason: impl Into<String>) -> bool {
        self.fail_with_code(id, None, reason)
    }

    /// 全部任务快照(状态查询工具用;不移除任何条目)。
    pub fn snapshot(&self) -> Vec<BackgroundTask> {
        self.tasks.lock().clone()
    }

    /// 标记任务成功完成并记录可选退出码。
    pub fn complete_with_code(
        &self,
        id: &str,
        exit_code: Option<i32>,
        result: impl Into<String>,
    ) -> bool {
        self.task_cancels.lock().remove(id);
        let updated = {
            let mut g = self.tasks.lock();
            if let Some(t) = g.iter_mut().find(|t| t.id == id) {
                if t.status == BackgroundTaskStatus::Killed {
                    return false;
                }
                t.status = BackgroundTaskStatus::Completed;
                t.exit_code = exit_code.or(Some(0));
                t.finished_at_ms = Some(now_unix_ms());
                t.result = Some(result.into());
                Some(t.clone())
            } else {
                None
            }
        };
        if let Some(task) = updated {
            self.emit_task_event(&task);
            self.notify_signal();
            true
        } else {
            false
        }
    }

    /// 标记任务完成并写入结果（兼容既有签名）。
    pub fn complete(&self, id: &str, result: impl Into<String>) -> bool {
        self.complete_with_code(id, Some(0), result)
    }

    /// 主动终止指定后台任务（停止子进程并禁止其后触发自动唤醒）。
    pub fn kill(&self, id: &str) -> bool {
        if let Some(tok) = self.task_cancels.lock().remove(id) {
            tok.cancel();
        }
        let updated = {
            let mut g = self.tasks.lock();
            if let Some(t) = g.iter_mut().find(|t| t.id == id) {
                if !t.status.is_terminal() {
                    t.status = BackgroundTaskStatus::Killed;
                    t.finished_at_ms = Some(now_unix_ms());
                    t.notify_on_finish = false;
                    t.delivered = true;
                    t.result = Some("[killed] 后台任务已被用户主动停止".into());
                    Some(t.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(task) = updated {
            self.emit_task_event(&task);
            self.notify_signal();
            true
        } else {
            false
        }
    }

    fn mark_killed_if_not_terminal(&self, id: &str) {
        self.task_cancels.lock().remove(id);
        let updated = {
            let mut g = self.tasks.lock();
            g.iter_mut().find(|t| t.id == id).and_then(|t| {
                if !t.status.is_terminal() {
                    t.status = BackgroundTaskStatus::Killed;
                    t.finished_at_ms = Some(now_unix_ms());
                    t.notify_on_finish = false;
                    t.delivered = true;
                    t.result = Some("[killed] 后台任务已终止".into());
                    Some(t.clone())
                } else {
                    None
                }
            })
        };
        if let Some(task) = updated {
            self.emit_task_event(&task);
            self.notify_signal();
        }
    }

    /// 是否存在尚未被 `background_wait` / 回合边界消费且允许唤醒的终态任务。
    pub fn has_undelivered_finished(&self, include_failed: bool) -> bool {
        self.tasks.lock().iter().any(|t| {
            !t.delivered
                && t.notify_on_finish
                && (t.status == BackgroundTaskStatus::Completed
                    || (include_failed && t.status == BackgroundTaskStatus::Failed))
        })
    }

    /// 排空已进入终态的任务（仅返回未被 `background_wait` 消费且允许投递的结果，含可选 `Failed`）。
    pub fn drain_undelivered_finished(&self, include_failed: bool) -> Vec<BackgroundTask> {
        let mut g = self.tasks.lock();
        let (finished, active): (Vec<_>, Vec<_>) =
            g.drain(..).partition(|t| t.status.is_terminal());
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for task in finished {
            let deliverable = !task.delivered
                && task.notify_on_finish
                && (task.status == BackgroundTaskStatus::Completed
                    || (include_failed && task.status == BackgroundTaskStatus::Failed));
            if deliverable {
                out.push(task);
            } else if task.status == BackgroundTaskStatus::Failed && !include_failed {
                // 修复原因:此前无条件 drain 全部终态任务再过滤,include_failed=false
                // 时 failed 任务被永久丢弃,background_status 查不到原始退出码
                // (2026-12 v0.1.19 的 T29 回归)。未选中的 failed 任务留在队列,
                // 与改动前 drain_completed 只取走 Completed 的语义对齐。
                keep.push(task);
            }
        }
        *g = active;
        g.extend(keep);
        out
    }

    /// 取出已完成及失败任务并从队列移除（供回合边界注入；修复此前遗漏 `Failed` 任务的缺陷）。
    pub fn drain_completed(&self) -> Vec<BackgroundTask> {
        self.drain_undelivered_finished(true)
    }

    fn collect_snapshot_infos(tasks: &[BackgroundTask]) -> Vec<zhuye_tools::BackgroundTaskInfo> {
        let now = now_unix_ms();
        tasks
            .iter()
            .map(|t| zhuye_tools::BackgroundTaskInfo {
                id: t.id.clone(),
                command: t.payload.clone(),
                status: t.status.as_str().to_string(),
                exit_code: t.exit_code,
                elapsed_ms: t
                    .finished_at_ms
                    .unwrap_or(now)
                    .saturating_sub(t.started_at_ms),
                result: t.result.clone(),
            })
            .collect()
    }

    fn to_wait_entry(task: &BackgroundTask, now: u64) -> zhuye_tools::BackgroundWaitEntry {
        zhuye_tools::BackgroundWaitEntry {
            id: task.id.clone(),
            command: task.payload.clone(),
            status: task.status.as_str().to_string(),
            exit_code: task.exit_code,
            elapsed_ms: task
                .finished_at_ms
                .unwrap_or(now)
                .saturating_sub(task.started_at_ms),
            result: task.result.clone(),
        }
    }

    fn try_take_wait_matches(
        &self,
        task_id: Option<&str>,
        wait_all: bool,
    ) -> Option<zhuye_tools::BackgroundWaitReport> {
        let now = now_unix_ms();
        let mut g = self.tasks.lock();
        if let Some(want) = task_id {
            let Some(pos) = g.iter().position(|t| t.id == want) else {
                // 未找到目标 id 时直接结束等待，避免阻塞到超时；仅回报未终态任务。
                let active: Vec<BackgroundTask> = g
                    .iter()
                    .filter(|t| !t.status.is_terminal())
                    .cloned()
                    .collect();
                let still_running = Self::collect_snapshot_infos(&active);
                return Some(zhuye_tools::BackgroundWaitReport {
                    timed_out: false,
                    cancelled: false,
                    finished: Vec::new(),
                    still_running,
                });
            };
            if !g[pos].status.is_terminal() {
                return None;
            }
            g[pos].delivered = true;
            g[pos].notify_on_finish = false;
            let finished = vec![Self::to_wait_entry(&g[pos], now)];
            let active: Vec<BackgroundTask> = g
                .iter()
                .filter(|t| !t.status.is_terminal())
                .cloned()
                .collect();
            return Some(zhuye_tools::BackgroundWaitReport {
                timed_out: false,
                cancelled: false,
                finished,
                still_running: Self::collect_snapshot_infos(&active),
            });
        }

        let has_active = g.iter().any(|t| !t.status.is_terminal());
        if wait_all {
            if has_active {
                return None;
            }
            let mut finished = Vec::new();
            for task in g.iter_mut() {
                if task.status.is_terminal() && !task.delivered {
                    task.delivered = true;
                    task.notify_on_finish = false;
                    finished.push(Self::to_wait_entry(task, now));
                }
            }
            if finished.is_empty() {
                finished = g
                    .iter()
                    .filter(|t| t.status.is_terminal())
                    .map(|t| Self::to_wait_entry(t, now))
                    .collect();
            }
            return Some(zhuye_tools::BackgroundWaitReport {
                timed_out: false,
                cancelled: false,
                finished,
                still_running: Vec::new(),
            });
        }

        // `task_id = None, wait_all = false`：只要存在尚未消费的终态任务立即唤醒，若空队列亦不空等。
        let mut finished = Vec::new();
        for task in g.iter_mut() {
            if task.status.is_terminal() && !task.delivered {
                task.delivered = true;
                task.notify_on_finish = false;
                finished.push(Self::to_wait_entry(task, now));
            }
        }
        if !finished.is_empty() || !has_active {
            let active: Vec<BackgroundTask> = g
                .iter()
                .filter(|t| !t.status.is_terminal())
                .cloned()
                .collect();
            return Some(zhuye_tools::BackgroundWaitReport {
                timed_out: false,
                cancelled: false,
                finished,
                still_running: Self::collect_snapshot_infos(&active),
            });
        }
        None
    }

    /// 事件驱动阻塞等待后台任务进入终态（使用 `watch` 信号，无轮询、超时不杀进程）。
    pub async fn wait_for(
        &self,
        task_id: Option<&str>,
        wait_all: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> zhuye_tools::BackgroundWaitReport {
        let mut rx = self.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let _ = rx.borrow_and_update();
            if let Some(report) = self.try_take_wait_matches(task_id, wait_all) {
                return report;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let active: Vec<BackgroundTask> = self.tasks.lock().iter().filter(|t| !t.status.is_terminal()).cloned().collect();
                    return zhuye_tools::BackgroundWaitReport {
                        timed_out: false,
                        cancelled: true,
                        finished: Vec::new(),
                        still_running: Self::collect_snapshot_infos(&active),
                    };
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let active: Vec<BackgroundTask> = self.tasks.lock().iter().filter(|t| !t.status.is_terminal()).cloned().collect();
                    return zhuye_tools::BackgroundWaitReport {
                        timed_out: true,
                        cancelled: false,
                        finished: Vec::new(),
                        still_running: Self::collect_snapshot_infos(&active),
                    };
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        let active: Vec<BackgroundTask> = self.tasks.lock().iter().filter(|t| !t.status.is_terminal()).cloned().collect();
                        return zhuye_tools::BackgroundWaitReport {
                            timed_out: false,
                            cancelled: false,
                            finished: Vec::new(),
                            still_running: Self::collect_snapshot_infos(&active),
                        };
                    }
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.tasks.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.lock().is_empty()
    }

    /// 终止所有尚未进入终态的后台任务（关机收尾使用），返回实际终止的任务数。
    pub fn kill_all(&self) -> usize {
        let active_ids: Vec<String> = self
            .tasks
            .lock()
            .iter()
            .filter(|t| !t.status.is_terminal())
            .map(|t| t.id.clone())
            .collect();
        let mut killed = 0usize;
        for id in active_ids {
            if self.kill(&id) {
                killed += 1;
            }
        }
        killed
    }
}

/// v1.5 R2:单条后台 bash 任务的捕获上限(与 bash 工具一致)。
const BG_OUTPUT_LIMIT: usize = 100 * 1024;

/// v1.5 R2:并发排空单个输出管道 —— 先捕获至多 `cap` 字节,捕获满后
/// **继续读取并丢弃**剩余输出直至 EOF。只 `take(cap).read_to_end` 的话,
/// 捕获满后无人再读管道,子进程把 pipe 缓冲(约 64KB)写满后会永久阻塞
/// 在 write 上,`wait()` 随之挂死、任务卡在 Running —— 后台任务恰恰是
/// 长输出(构建日志等)的重灾区,必须排空。
async fn drain_capped<R>(pipe: Option<&mut R>, cap: usize, buf: &mut Vec<u8>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(s) = pipe else {
        return;
    };
    let mut limited = s.take(cap as u64);
    if limited.read_to_end(buf).await.is_err() {
        return;
    }
    // 捕获满(Take 到达上限)或正常 EOF 后:绕过 Take 的限额继续排空。
    let mut discard = [0u8; 8192];
    loop {
        match limited.get_mut().read(&mut discard).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// v1.5 R2:后台命令执行规格。`program` + `args` 已含沙箱包裹
/// (Seatbelt 的 sandbox-exec argv / 裸 `sh -c`);`landlock` 为 true 时
/// (Linux)在 fork 后、exec 前应用 Landlock 规则;`seatbelt_profile`
/// 为 Seatbelt 临时 profile 路径,进程结束后负责删除避免临时目录泄漏。
pub struct BackgroundCommand {
    /// 队列登记 / 注入 LLM 用的人类可读命令文本。
    pub display: String,
    pub program: String,
    pub args: Vec<String>,
    pub landlock: bool,
    pub sandbox: zhuye_sandbox::OsSandbox,
    pub seatbelt_profile: Option<std::path::PathBuf>,
    pub full_access_bare: bool,
}

/// v1.5 R2:真实现 —— 后台执行一条命令(规格由调用方完成 OS 沙箱
/// 包裹),输出(含退出码)在完成时写回队列,由 turn 边界注入 /
/// `background_status` 工具消费。进程生命周期绑定会话取消令牌
/// (会话关闭 → kill_on_drop 收割)。
pub fn spawn_command(
    queue: Arc<BackgroundTaskQueue>,
    session_cancel: CancellationToken,
    cwd: std::path::PathBuf,
    spec: BackgroundCommand,
) -> String {
    use std::process::Stdio;
    let BackgroundCommand {
        display,
        program,
        args,
        landlock,
        sandbox,
        seatbelt_profile,
        full_access_bare,
    } = spec;
    let id = format!("bg-{}", uuid_stub_like());
    let task_cancel = session_cancel.child_token();
    queue.register_with_cancel(id.clone(), "bash", display, task_cancel.clone());
    let id_for_task = id.clone();
    let q = queue;
    let handle = tokio::spawn(async move {
        let id = id_for_task;
        if session_cancel.is_cancelled() || task_cancel.is_cancelled() {
            q.fail(&id, "[cancelled] 会话已关闭,后台任务未启动");
            if let Some(p) = seatbelt_profile {
                let _ = std::fs::remove_file(p);
            }
            return;
        }
        q.mark_running(&id);
        let mut command = tokio::process::Command::new(&program);
        #[cfg(windows)]
        {
            if args.len() == 4
                && args[0].eq_ignore_ascii_case("/D")
                && args[1].eq_ignore_ascii_case("/S")
                && args[2].eq_ignore_ascii_case("/C")
            {
                use std::os::windows::process::CommandExt;
                // 避免 Rust CRT 参数转义破坏 cmd.exe /D /S /C "<script>" 内的双引号。
                command
                    .as_std_mut()
                    .raw_arg(format!("/D /S /C \"{}\"", args[3]));
            } else {
                command.args(&args);
            }
        }
        #[cfg(not(windows))]
        command.args(&args);
        command
            .current_dir(&cwd)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Linux Landlock:与前台 BashTool 同款 —— fork 后、exec 前应用
        // 写白名单规则;内核不支持时失败关闭。pre_exec 来自
        // tokio Command 的固有方法,无需 std CommandExt 导入(多余导入
        // 会在 Linux 上被 -D warnings 的 unused-imports 拦截)。
        #[cfg(target_os = "linux")]
        if landlock {
            let ws = cwd.clone();
            let mut pre_exec = sandbox.landlock_pre_exec(ws);
            // 安全:仅在 pre_exec(子进程 fork 后)上下文调用,闭包内部
            // 只做 async-signal-safe 的 libc 调用(sandbox crate 保证)。
            unsafe {
                command.pre_exec(move || pre_exec());
            }
        }
        #[cfg(unix)]
        if !landlock {
            unsafe {
                command.pre_exec(zhuye_sandbox::unix_harden_pre_exec);
            }
        }
        #[cfg(target_os = "macos")]
        let _ = &sandbox;
        #[cfg(not(windows))]
        const BG_ENV_WHITELIST: &[&str] =
            &["PATH", "HOME", "LANG", "LC_ALL", "USER", "SHELL", "TMPDIR"];
        #[cfg(windows)]
        const BG_ENV_WHITELIST: &[&str] = &[
            "PATH",
            "SYSTEMROOT",
            "COMSPEC",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
        ];
        #[cfg(windows)]
        let mut collected_env = std::collections::BTreeMap::new();
        for key in BG_ENV_WHITELIST {
            if zhuye_sandbox::is_sensitive_env_key(key) {
                continue;
            }
            if let Ok(v) = std::env::var(key) {
                #[cfg(windows)]
                collected_env.insert((*key).to_string(), v.clone());
                command.env(key, v);
            }
        }
        if full_access_bare {
            for (key, v) in zhuye_sandbox::collect_full_access_env() {
                #[cfg(windows)]
                collected_env.insert(key.to_string(), v.clone());
                command.env(key, v);
            }
        }
        // 修复原因/依据：此前后台 bash 未透传 `network_allowlist` / `strict_network` 且未启动
        // `EgressProxyHandle`，与前台 `BashTool` 存在逃逸差异；此处保持前后台同源并由 task 持有句柄。
        let _egress_proxy = if sandbox.allow_network && !sandbox.network_allowlist.is_empty() {
            match zhuye_sandbox::EgressProxyHandle::start(zhuye_sandbox::EgressProxyConfig {
                policy: sandbox.egress_policy(),
                credentials: Vec::new(),
                ..Default::default()
            })
            .await
            {
                Ok(proxy) => {
                    for (k, v) in proxy.env_pairs() {
                        if v.is_empty() {
                            #[cfg(windows)]
                            collected_env.remove(k);
                            command.env_remove(k);
                        } else {
                            #[cfg(windows)]
                            collected_env.insert(k.to_string(), v.clone());
                            command.env(k, v);
                        }
                    }
                    // 修复原因/依据：确保后台 bash 同样彻底清除 NO_PROXY/no_proxy，与前台 BashTool 对齐。
                    #[cfg(windows)]
                    {
                        collected_env.remove("NO_PROXY");
                        collected_env.remove("no_proxy");
                    }
                    command.env_remove("NO_PROXY").env_remove("no_proxy");
                    Some(proxy)
                }
                Err(e) if sandbox.strict_network => {
                    q.fail(&id, format!("无法启动本地出站白名单代理: {e}"));
                    if let Some(p) = seatbelt_profile {
                        let _ = std::fs::remove_file(p);
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "background egress proxy bind failed; proceeding without proxy env");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(windows)]
        if matches!(
            sandbox.status(),
            zhuye_sandbox::OsSandboxStatus::WindowsJobObject
        ) {
            let _ = landlock;
            let mut win_plan = sandbox.windows_plan(&cwd);
            win_plan.env = collected_env;
            let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
            // 修复原因/依据：display 仅用于队列/LLM 展示，严禁作为实际命令交给 cmd.exe 执行。
            let win_cmd = if args.len() >= 2 && args[args.len() - 2].eq_ignore_ascii_case("/c") {
                args.last().cloned().unwrap_or_default()
            } else {
                format!("{program} {}", args.join(" "))
            };
            let cancel_clone = task_cancel.clone();
            match zhuye_sandbox::windows_ffi::run_windows_cmd_captured(
                &win_plan,
                &shell,
                &win_cmd,
                &cwd,
                std::time::Duration::from_secs(3600),
                BG_OUTPUT_LIMIT,
                move || cancel_clone.is_cancelled(),
            )
            .await
            {
                Ok(res) if res.cancelled => {
                    if session_cancel.is_cancelled() {
                        q.fail_with_code(&id, Some(-1), "[cancelled] 会话关闭,后台任务被终止");
                    } else {
                        q.mark_killed_if_not_terminal(&id);
                    }
                }
                Ok(res) => {
                    let mut text = zhuye_sandbox::decode_output_bytes(&res.stdout);
                    if !res.stderr.is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&format!(
                            "stderr:\n{}",
                            zhuye_sandbox::decode_output_bytes(&res.stderr)
                        ));
                    }
                    if text.len() > BG_OUTPUT_LIMIT {
                        zhuye_protocol::truncate_string_in_place(&mut text, BG_OUTPUT_LIMIT);
                        text.push_str("\n... [truncated]");
                    }
                    text.push_str(&format!("\n[exit_code: {}]", res.exit_code));
                    if res.exit_code == 0 {
                        q.complete_with_code(&id, Some(res.exit_code), text);
                    } else {
                        q.fail_with_code(&id, Some(res.exit_code), text);
                    }
                }
                Err(e) => {
                    q.fail(&id, format!("Windows sandbox spawn failed: {e}"));
                }
            }
            if let Some(p) = seatbelt_profile {
                let _ = std::fs::remove_file(p);
            }
            return;
        }
        // 与前台一致，Linux 沙箱安装失败时不能重试裸命令。
        let child = match zhuye_tools::child_process::GroupedChild::spawn(&mut command) {
            Ok(c) => c,
            // 已请求 Linux 沙箱时，安装失败绝不能退回裸执行。
            Err(e) if landlock => {
                tracing::error!(
                    %program,
                    error = %e,
                    "sandbox fail-closed; refusing to retry background spawn without sandbox"
                );
                q.fail(
                    &id,
                    format!("spawn failed: {e}(无法验证所需的沙箱或断网策略，拒绝无沙箱执行)"),
                );
                if let Some(p) = seatbelt_profile {
                    let _ = std::fs::remove_file(p);
                }
                return;
            }
            Err(e) => {
                q.fail(&id, format!("spawn failed: {e}"));
                if let Some(p) = seatbelt_profile {
                    let _ = std::fs::remove_file(p);
                }
                return;
            }
        };
        let mut child = child;
        let mut stdout = child.take_stdout();
        let mut stderr = child.take_stderr();
        // 并发排空两端管道(防写满阻塞)+ 等退出;会话取消 → 击杀。
        let collect = async {
            let mut out_buf = Vec::new();
            let mut err_buf = Vec::new();
            let out_fut = drain_capped(stdout.as_mut(), BG_OUTPUT_LIMIT, &mut out_buf);
            let err_fut = drain_capped(stderr.as_mut(), BG_OUTPUT_LIMIT, &mut err_buf);
            tokio::join!(out_fut, err_fut);
            let status = child.wait().await;
            (out_buf, err_buf, status)
        };
        tokio::select! {
            biased;
            _ = task_cancel.cancelled() => {
                child.terminate();
                let _ = child.wait().await;
                if session_cancel.is_cancelled() {
                    q.fail_with_code(&id, Some(-1), "[cancelled] 会话关闭,后台任务被终止");
                } else {
                    q.mark_killed_if_not_terminal(&id);
                }
            }
            r = collect => {
                let (out, err, status) = r;
                let exit_code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
                let mut text = zhuye_sandbox::decode_output_bytes(&out);
                if !err.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("stderr:\n{}", zhuye_sandbox::decode_output_bytes(&err)));
                }
                if text.len() > BG_OUTPUT_LIMIT {
                    zhuye_protocol::truncate_string_in_place(&mut text, BG_OUTPUT_LIMIT);
                    text.push_str("\n... [truncated]");
                }
                text.push_str(&format!("\n[exit_code: {exit_code}]"));
                if exit_code == 0 {
                    q.complete_with_code(&id, Some(exit_code), text);
                } else {
                    q.fail_with_code(&id, Some(exit_code), text);
                }
            }
        }
        // Seatbelt 临时 profile:进程结束后删除(成功 / 失败 / 取消路径
        // 统一收口),避免临时目录累积泄漏。
        if let Some(p) = seatbelt_profile {
            let _ = std::fs::remove_file(p);
        }
    });
    // 句柄分离:后台任务生命周期由队列 + 会话令牌管理,drop JoinHandle
    // 即 detach(tokio 语义),不随调用方丢弃。
    drop(handle);
    id
}

fn uuid_stub_like() -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = BG_TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{seq}", n)
}

/// spawn 简易后台任务(stub:tokio sleep + 固定结果)。
pub fn spawn_background_stub(
    queue: Arc<BackgroundTaskQueue>,
    id: impl Into<String>,
    kind: impl Into<String>,
    payload: impl Into<String>,
) -> JoinHandle<()> {
    let id_s = id.into();
    queue.register(id_s.clone(), kind, payload);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        queue.complete(&id_s, format!("background result for {id_s}"));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_completed_returns_finished_tasks() {
        let q = Arc::new(BackgroundTaskQueue::new());
        q.register("t1", "bash", "echo hi");
        q.complete("t1", "hi\n");
        let done = q.drain_completed();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].result.as_deref(), Some("hi\n"));
        assert_eq!(q.len(), 0);
    }

    #[tokio::test]
    async fn drain_excluded_failed_task_stays_queryable() {
        let q = Arc::new(BackgroundTaskQueue::new());
        q.register("ok", "bash", "echo hi");
        q.complete("ok", "hi\n");
        q.register("bad", "bash", "exit 1");
        assert!(q.fail_with_code("bad", Some(1), "boom\n"));

        // include_failed=false:仅成功任务被投递,failed 必须留在队列供 status 查询。
        let done = q.drain_undelivered_finished(false);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, "ok");
        assert_eq!(done[0].result.as_deref(), Some("hi\n"));
        let remaining = q.snapshot();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "bad");
        assert_eq!(remaining[0].status, BackgroundTaskStatus::Failed);
        assert_eq!(remaining[0].exit_code, Some(1));
        assert_eq!(remaining[0].result.as_deref(), Some("boom\n"));

        // 同一策略下重复排空不再交付任何任务,failed 仍可查。
        assert!(q.drain_undelivered_finished(false).is_empty());
        assert_eq!(q.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn spawn_stub_completes_task() {
        let q = Arc::new(BackgroundTaskQueue::new());
        let h = spawn_background_stub(q.clone(), "bg-1", "bash", "sleep 0");
        h.await.unwrap();
        let done = q.drain_completed();
        assert_eq!(done.len(), 1);
        assert!(done[0].result.as_ref().unwrap().contains("bg-1"));
    }
}

/// v1.5 R2:core 侧的 [`zhuye_tools::TaskSpawner`] 实现 —— 桥接工具层
/// 请求与 [`BackgroundTaskQueue`] 的真实进程管理。持有会话取消令牌
/// (后台任务存活期跨 turn,随会话关闭统一收割)。
#[derive(Debug)]
pub struct CoreTaskSpawner {
    queue: Arc<BackgroundTaskQueue>,
    workspace: Arc<parking_lot::RwLock<std::path::PathBuf>>,
    session_cancel: CancellationToken,
}

impl CoreTaskSpawner {
    pub fn new(
        queue: Arc<BackgroundTaskQueue>,
        workspace: Arc<parking_lot::RwLock<std::path::PathBuf>>,
        session_cancel: CancellationToken,
    ) -> Self {
        Self {
            queue,
            workspace,
            session_cancel,
        }
    }
}

impl zhuye_tools::TaskSpawner for CoreTaskSpawner {
    fn spawn_bash(
        &self,
        cmd: &str,
        cwd: &std::path::Path,
        sandbox_ctx: &zhuye_tools::BackgroundBashSandbox,
    ) -> Result<String, zhuye_protocol::ToolError> {
        // cwd 显式指定优先(工具上下文传当前工作区);否则跟随热切换句柄。
        let cwd = if cwd.as_os_str().is_empty() {
            self.workspace.read().clone()
        } else {
            cwd.to_path_buf()
        };
        // v1.5 R2+review:与前台 BashTool 同款 OS 沙箱 —— `os_sandbox`
        // 每 turn 覆盖(Some(on))> env(from_env);严格模式 fail-closed,
        // 绝不回退裸 `sh -c`。此前后台路径完全绕过沙箱,模型可借
        // run_in_background 逃逸 OS 层限制。
        // workspace-write:可写目录与网络开关与前台同源 —— 此前只传
        // v1.5 R2+M5:与前台 BashTool 共用 `prepare_os_sandbox` 单一事实源，
        // 统一执行 `UntrustedGate`、`enforce_or_fail` 与 `enforce_protected_paths`。
        let sandbox = sandbox_ctx.prepare_os_sandbox(&cwd)?;
        // 决定 (program, argv):Seatbelt → sandbox-exec 包裹(临时
        // profile 文件由任务进程结束后删除);Landlock → sh -c + pre_exec;
        // 非 strict 降级 → 裸 sh -c。
        let (program, args): (String, Vec<String>) =
            if matches!(sandbox.status(), zhuye_sandbox::OsSandboxStatus::Seatbelt) {
                match sandbox.seatbelt_argv(&cwd, cmd) {
                    Ok(pair) => pair,
                    Err(e) => {
                        if sandbox.strict {
                            let reason =
                                format!("sandbox profile 生成失败: {e};严格模式下拒绝裸执行");
                            return Err(zhuye_protocol::ToolError::SandboxUnavailable { reason });
                        }
                        ("sh".into(), vec!["-c".into(), cmd.to_string()])
                    }
                }
            } else if matches!(
                sandbox.status(),
                zhuye_sandbox::OsSandboxStatus::WindowsJobObject
            ) {
                let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
                (
                    shell,
                    vec!["/D".into(), "/S".into(), "/C".into(), cmd.to_string()],
                )
            } else {
                zhuye_sandbox::default_shell_command(cmd)
            };
        let seatbelt_profile = if program == "/usr/bin/sandbox-exec" {
            args.get(1).map(std::path::PathBuf::from)
        } else {
            None
        };
        let landlock = matches!(sandbox.status(), zhuye_sandbox::OsSandboxStatus::Landlock);
        Ok(spawn_command(
            self.queue.clone(),
            self.session_cancel.clone(),
            cwd,
            crate::background_tasks::BackgroundCommand {
                display: cmd.to_string(),
                program,
                args,
                landlock,
                sandbox,
                seatbelt_profile,
                full_access_bare: sandbox_ctx.full_access_bare,
            },
        ))
    }

    fn snapshot(&self) -> Vec<zhuye_tools::BackgroundTaskInfo> {
        let tasks = self.queue.snapshot();
        BackgroundTaskQueue::collect_snapshot_infos(&tasks)
    }

    fn wait_background<'a>(
        &'a self,
        task_id: Option<&'a str>,
        wait_all: bool,
        timeout_ms: u64,
        cancel: &'a CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<zhuye_tools::BackgroundWaitReport, zhuye_protocol::ToolError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let timeout = Duration::from_millis(timeout_ms.clamp(100, 600_000));
            Ok(self
                .queue
                .wait_for(task_id, wait_all, timeout, cancel)
                .await)
        })
    }

    fn kill_background<'a>(
        &'a self,
        task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, zhuye_protocol::ToolError>> + Send + 'a>> {
        Box::pin(async move { Ok(self.queue.kill(task_id)) })
    }
}

#[cfg(test)]
mod spawn_command_tests {
    use super::*;
    use std::time::Duration;

    /// 会话已取消时，后台命令不得启动，即使任务已登记。
    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_session_does_not_spawn_background_command() {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("must-not-run");
        let queue = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let id = spawn_command(
            queue.clone(),
            cancel,
            workspace.path().to_owned(),
            BackgroundCommand {
                display: "已取消命令".into(),
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "touch must-not-run".into()],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|task| task.id == id)
                    .unwrap();
                if task.status == BackgroundTaskStatus::Failed {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(result.result.unwrap().contains("未启动"));
        assert!(!marker.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_background_bash_honors_network_policy() {
        use zhuye_tools::TaskSpawner;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let queue = Arc::new(BackgroundTaskQueue::new());
        let spawner = CoreTaskSpawner::new(
            queue.clone(),
            Arc::new(parking_lot::RwLock::new(workspace.path().to_owned())),
            CancellationToken::new(),
        );
        let cmd = format!(
            "bash -c 'echo probe > /dev/tcp/127.0.0.1/{}'",
            listener.local_addr().unwrap().port()
        );
        for (allow, expected) in [
            (false, BackgroundTaskStatus::Failed),
            (true, BackgroundTaskStatus::Completed),
        ] {
            let policy = zhuye_tools::BackgroundBashSandbox {
                os_sandbox: Some(true),
                writable_dirs: Vec::new(),
                network: Some(allow),
                network_allowlist: Vec::new(),
                strict_network: false,
                // 本用例只测网络开关,`.git` 归属与沙箱网络无关。修复原因:
                // 字段新增(a6bd50c1)时漏了这条 Linux-only 用例 —— macOS 上
                // 它被 cfg 排除,编译不到,Linux CI 直接 E0063。
                git_protection: None,
                allow_git_write: None,
                full_access_bare: false,
                command_origin: None,
            };
            let id = spawner.spawn_bash(&cmd, workspace.path(), &policy).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let task = queue
                        .snapshot()
                        .into_iter()
                        .find(|task| task.id == id)
                        .unwrap();
                    if matches!(
                        task.status,
                        BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                    ) {
                        break task;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                result.status, expected,
                "allow={allow}: {:?}",
                result.result
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_background_missing_writable_dir_runs_sandboxed() {
        // 41fb600 起 `prepare_paths` 按设计跳过不存在的额外可写目录(修复
        // 「配置了尚未创建的目录导致全部 bash 命令失败」的可用性问题),
        // 缺失可写根不再构成「沙箱无法建立」。此处断言新契约:后台执行
        // 不被阻断,且 landlock 仍然生效 —— 工作区内可写、工作区外写被拒。
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside_marker = workspace.path().join("created-inside");
        let outside_marker = outside.path().join("must-not-exist");
        let mut sandbox = zhuye_sandbox::OsSandbox::enabled(vec![workspace.path().join("missing")]);
        sandbox.strict = false;
        sandbox.allow_network = true;
        let queue = Arc::new(BackgroundTaskQueue::new());
        let id = spawn_command(
            queue.clone(),
            CancellationToken::new(),
            workspace.path().to_owned(),
            BackgroundCommand {
                display: "缺失可写目录仍受沙箱约束".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    // 顺序有意为之:工作区外 touch 被 landlock 拒(退出码非
                    // 零但 sh 继续执行),末条为工作区内 touch 成功 → 整体
                    // 退出码 0 → 任务 Completed;outside 标记缺席即证明
                    // 全程未退化裸执行。
                    format!(
                        "touch '{}'; touch '{}'",
                        outside_marker.display(),
                        inside_marker.display()
                    ),
                ],
                landlock: true,
                sandbox,
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|task| task.id == id)
                    .unwrap();
                if matches!(
                    task.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // 末条命令(工作区内 touch)成功 → sh 退出码 0 → 任务 Completed;
        // 工作区外 touch 被 landlock 拒,标记不得出现(未退化为裸执行)。
        assert_eq!(result.status, BackgroundTaskStatus::Completed);
        assert!(inside_marker.exists(), "工作区内写必须放行");
        assert!(!outside_marker.exists(), "工作区外标记不得出现");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_background_unopenable_workspace_refuses_bare_execution() {
        // 真正的「沙箱无法建立」fail-closed 探针:workspace 根在 spawn 前
        // 被移除,landlock 打开沙箱根失败(prepare_paths 仅对 workspace 与
        // /dev/null 保留强制检查)→ 拒绝执行。无论 std 的 chdir 还是
        // pre_exec 沙箱闭包先失败,结果都是 spawn 失败,payload 永不落地。
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("must-not-run");
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_owned();
        let mut sandbox = zhuye_sandbox::OsSandbox::enabled(Vec::new());
        sandbox.strict = false;
        sandbox.allow_network = true;
        let queue = Arc::new(BackgroundTaskQueue::new());
        // 先移除沙箱根再入队,使「workspace 不可打开」 deterministically 成立。
        drop(workspace);
        let id = spawn_command(
            queue.clone(),
            CancellationToken::new(),
            workspace_path,
            BackgroundCommand {
                display: "不得裸执行".into(),
                program: "/bin/sh".into(),
                args: vec!["-c".into(), format!("touch '{}'", marker.display())],
                landlock: true,
                sandbox,
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|task| task.id == id)
                    .unwrap();
                if matches!(
                    task.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result.status, BackgroundTaskStatus::Failed);
        assert!(result.result.unwrap().contains("拒绝无沙箱执行"));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_multibyte_background_output_completes() {
        let queue = Arc::new(BackgroundTaskQueue::new());
        let id = spawn_command(
            queue.clone(),
            CancellationToken::new(),
            std::env::temp_dir(),
            BackgroundCommand {
                display: "大量多字节输出".into(),
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    "yes 中 | head -c 102388; printf x; yes 文 | head -c 4000 >&2".into(),
                ],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|task| task.id == id)
                    .unwrap();
                if matches!(
                    task.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            result.status,
            BackgroundTaskStatus::Completed,
            "{:?}",
            result.result
        );
        assert!(result.result.unwrap().contains("[truncated]"));
    }

    /// review 回归:输出远超捕获上限(100KB)的后台命令必须正常完成,
    /// 不能因管道无人排空而卡在 Running(修复前:子进程写满 pipe 后
    /// 永久阻塞,任务挂死)。透传沙箱,聚焦管道语义本身。
    #[tokio::test]
    async fn oversized_output_completes_not_hangs() {
        let queue = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();
        // seq 1 30000 ≈ 170KB stdout,超过 100KB 捕获上限。
        let id = spawn_command(
            queue.clone(),
            cancel.clone(),
            std::env::temp_dir(),
            BackgroundCommand {
                display: "seq 1 30000".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "seq 1 30000".into()],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        for _ in 0..200 {
            let snap = queue
                .snapshot()
                .into_iter()
                .find(|t| t.id == id)
                .expect("任务应已登记");
            if snap.status != BackgroundTaskStatus::Pending
                && snap.status != BackgroundTaskStatus::Running
            {
                assert_eq!(snap.status, BackgroundTaskStatus::Completed);
                let text = snap.result.expect("完成应有输出");
                assert!(text.contains("[exit_code: 0]"), "got: {text:?}");
                assert!(
                    text.len() >= BG_OUTPUT_LIMIT,
                    "捕获应打满上限(输出被截断到上限而非丢失)"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("10s 内未完成 —— 管道排空修复失效,任务卡死");
    }

    /// 会话取消:在飞后台任务被击杀并标记 Failed(cancelled 语义)。
    #[tokio::test]
    async fn session_cancel_kills_running_task() {
        let queue = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();
        let id = spawn_command(
            queue.clone(),
            cancel.clone(),
            std::env::temp_dir(),
            BackgroundCommand {
                display: "sleep 30".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        // 等任务进入 Running 后取消。
        for _ in 0..100 {
            if queue
                .snapshot()
                .iter()
                .any(|t| t.id == id && t.status == BackgroundTaskStatus::Running)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        for _ in 0..100 {
            let snap = queue
                .snapshot()
                .into_iter()
                .find(|t| t.id == id)
                .expect("任务应在队列");
            if snap.status == BackgroundTaskStatus::Failed {
                assert!(snap.result.unwrap_or_default().contains("cancelled"));
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("取消后任务未终止");
    }

    /// 会话取消时后台 shell 的子进程也不能继续写入。
    #[cfg(unix)]
    #[tokio::test]
    async fn session_cancel_kills_background_descendants() {
        let workspace = tempfile::tempdir().unwrap();
        let ready = workspace.path().join("ready");
        let escaped = workspace.path().join("escaped");
        let queue = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();
        let id = spawn_command(
            queue.clone(),
            cancel.clone(),
            workspace.path().to_owned(),
            BackgroundCommand {
                display: "后台后代".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "(printf ready > ready; sleep 1; printf escaped > escaped) & wait".into(),
                ],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|task| task.id == id)
                    .unwrap();
                if task.status == BackgroundTaskStatus::Failed {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(result.result.unwrap().contains("cancelled"));
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!escaped.exists());
    }

    #[tokio::test]
    async fn wait_for_receives_failed_and_kill_suppresses_wake() {
        let queue = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();

        // 1. Failed 任务（非零退出码）应当通过 wait_for 与 drain_undelivered_finished 返回，不再丢失。
        let fail_id = spawn_command(
            queue.clone(),
            cancel.clone(),
            std::env::temp_dir(),
            BackgroundCommand {
                display: "exit 7".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "echo fail-out; exit 7".into()],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        let report = queue
            .wait_for(Some(&fail_id), false, Duration::from_secs(5), &cancel)
            .await;
        assert!(!report.timed_out);
        assert_eq!(report.finished.len(), 1);
        assert_eq!(report.finished[0].status, "failed");
        assert_eq!(report.finished[0].exit_code, Some(7));
        assert!(
            !queue.has_undelivered_finished(true),
            "wait_for 已消费的任务不应二次唤醒"
        );

        // 2. 单独登记并完成 Failed 任务，验证 drain_undelivered_finished 不遗漏 Failed。
        queue.register("t-fail", "bash", "cargo build");
        queue.fail_with_code("t-fail", Some(101), "compile error");
        assert!(queue.has_undelivered_finished(true));
        let drained = queue.drain_undelivered_finished(true);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].id, "t-fail");

        // 3. kill 终止长任务后标记为 Killed 且不触发自动唤醒。
        let slow_id = spawn_command(
            queue.clone(),
            cancel.clone(),
            std::env::temp_dir(),
            BackgroundCommand {
                display: "sleep 30".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                landlock: false,
                sandbox: zhuye_sandbox::OsSandbox::passthrough(),
                seatbelt_profile: None,
                full_access_bare: false,
            },
        );
        assert!(queue.kill(&slow_id));
        assert!(
            !queue.has_undelivered_finished(true),
            "主动终止后不应触发自动唤醒"
        );
    }

    /// 验证 `CoreTaskSpawner::spawn_bash` 对 `full_access_bare` 与 `allow_git_write = Some(false)` 的前后台同源语义。
    #[cfg(unix)]
    #[tokio::test]
    async fn full_access_bare_background_preserves_ssh_env_and_respects_protect_git() {
        use zhuye_tools::TaskSpawner;
        static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _g = ENV_LOCK.lock().await;

        let workspace = tempfile::tempdir().unwrap();
        let prior_sock = std::env::var("SSH_AUTH_SOCK").ok();
        unsafe {
            std::env::set_var("SSH_AUTH_SOCK", "/tmp/zhuye-bg-test-ssh.sock");
        }

        let queue = Arc::new(BackgroundTaskQueue::new());
        let spawner = CoreTaskSpawner::new(
            queue.clone(),
            Arc::new(parking_lot::RwLock::new(workspace.path().to_owned())),
            CancellationToken::new(),
        );

        let mut bare_ctx = zhuye_tools::ToolContext::for_workspace(workspace.path());
        bare_ctx.os_sandbox = Some(false);
        bare_ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::FullAccess);
        bare_ctx.approval_policy = Some(zhuye_protocol::ApprovalPolicy::FullAccess);
        let bare_policy = zhuye_tools::BackgroundBashSandbox::from_context(&bare_ctx);
        assert!(bare_policy.full_access_bare);

        let bare_id = spawner
            .spawn_bash(
                "echo \"BG_SSH=${SSH_AUTH_SOCK:-missing}\"",
                workspace.path(),
                &bare_policy,
            )
            .unwrap();
        let bare_task = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|t| t.id == bare_id)
                    .unwrap();
                if matches!(
                    task.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let mut protected_ctx = bare_ctx.clone();
        protected_ctx.allow_git_write = Some(false);
        // 显式标为 UserAuthored，以免在无 Landlock 的 Linux VM 上提前被 UntrustedGate 拒绝，
        // 从而单独验证 allow_git_write=false 时不进入 full_access_bare 且不透传 SSH_AUTH_SOCK。
        protected_ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::UserAuthored);
        let protected_policy = zhuye_tools::BackgroundBashSandbox::from_context(&protected_ctx);
        assert!(
            !protected_policy.full_access_bare,
            "allow_git_write=false 时后台 bash 不得进入 full_access_bare"
        );
        let protected_id = spawner
            .spawn_bash(
                "echo \"BG_SSH=${SSH_AUTH_SOCK:-missing}\"",
                workspace.path(),
                &protected_policy,
            )
            .unwrap();
        let protected_task = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = queue
                    .snapshot()
                    .into_iter()
                    .find(|t| t.id == protected_id)
                    .unwrap();
                if matches!(
                    task.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        unsafe {
            match prior_sock {
                Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
                None => std::env::remove_var("SSH_AUTH_SOCK"),
            }
        }

        assert_eq!(bare_task.status, BackgroundTaskStatus::Completed);
        assert!(
            bare_task
                .result
                .as_deref()
                .is_some_and(|s| s.contains("BG_SSH=/tmp/zhuye-bg-test-ssh.sock")),
            "后台 FullAccess 应透传 SSH_AUTH_SOCK: {:?}",
            bare_task.result
        );
        assert_eq!(protected_task.status, BackgroundTaskStatus::Completed);
        assert!(
            protected_task
                .result
                .as_deref()
                .is_some_and(|s| s.contains("BG_SSH=missing")),
            "allow_git_write=false 时后台 bash 不得透传 SSH_AUTH_SOCK: {:?}",
            protected_task.result
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_bash_injects_egress_proxy_for_allowlist() {
        use zhuye_tools::TaskSpawner;
        let workspace = tempfile::tempdir().unwrap();
        let queue = Arc::new(BackgroundTaskQueue::new());
        let spawner = CoreTaskSpawner::new(
            queue.clone(),
            Arc::new(parking_lot::RwLock::new(workspace.path().to_owned())),
            CancellationToken::new(),
        );
        let policy = zhuye_tools::BackgroundBashSandbox {
            os_sandbox: Some(false),
            writable_dirs: Vec::new(),
            network: Some(true),
            network_allowlist: vec!["example.com".into()],
            strict_network: false,
            git_protection: None,
            allow_git_write: None,
            full_access_bare: false,
            // 显式标为 UserAuthored 仅测协作式代理 env 注入（ModelAuthored 拒绝裸跑见下方用例）。
            command_origin: Some(zhuye_sandbox::CommandOrigin::UserAuthored),
        };
        let id = spawner
            .spawn_bash(
                "echo \"PROXY=${HTTP_PROXY:-missing}|HTTPS=${HTTPS_PROXY:-missing}\"",
                workspace.path(),
                &policy,
            )
            .unwrap();
        let task = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let item = queue.snapshot().into_iter().find(|t| t.id == id).unwrap();
                if matches!(
                    item.status,
                    BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                ) {
                    break item;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(task.status, BackgroundTaskStatus::Completed);
        let out = task.result.as_deref().unwrap_or_default();
        assert!(
            out.contains("PROXY=http://127.0.0.1:") && out.contains("HTTPS=http://127.0.0.1:"),
            "后台 bash 开启 allow_network + allowlist 时必须注入本机回环代理: {out}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_bash_enforces_untrusted_gate_when_os_sandbox_disabled() {
        use zhuye_tools::TaskSpawner;
        static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _g = ENV_LOCK.lock().await;
        let prior = std::env::var("ZHUYE_UNTRUSTED_ALLOW_BARE").ok();
        unsafe {
            std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", "0");
        }

        let workspace = tempfile::tempdir().unwrap();
        // 修复原因：此前越权探针放在 `tempfile::tempdir()`，而 macOS 的系统临时
        // 目录位于 /var/folders（Seatbelt 按 vnode 解析为 /private/var/folders），
        // Seatbelt profile 会**有意放行**该临时区写入（沙箱进程依赖临时文件才能
        // 工作）——探针恰好落进放行区被合法写穿，macOS CI 连红
        // （run 51396543449；Linux Landlock 全拒、Windows gate 直接 Reject 才
        // 侥幸通过）。改为 $HOME 下的唯一探针路径：处于全部放行区
        // （workspace / writable_dirs / 临时区 / .zhuye 树 / /dev/null）之外，
        // 三平台语义一致 —— Seatbelt / Landlock 拒绝越权写出（gate
        // ForceSandbox 生效），Windows 无已接入后端时 gate 直接 Reject。
        let mut marker =
            std::path::PathBuf::from(std::env::var_os("HOME").expect("unix 测试环境必须提供 HOME"));
        marker.push(format!(
            "zhuye-untrusted-gate-escaped-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时钟早于 UNIX_EPOCH")
                .as_nanos()
        ));
        let queue = Arc::new(BackgroundTaskQueue::new());
        let spawner = CoreTaskSpawner::new(
            queue.clone(),
            Arc::new(parking_lot::RwLock::new(workspace.path().to_owned())),
            CancellationToken::new(),
        );
        let policy = zhuye_tools::BackgroundBashSandbox {
            os_sandbox: Some(false),
            full_access_bare: false,
            ..Default::default()
        };
        let cmd = format!("touch '{}'", marker.display());
        let res = spawner.spawn_bash(&cmd, workspace.path(), &policy);
        if let Ok(id) = res {
            // 反假绿强化：spawn 成功说明命令真的被调度（gate ForceSandbox →
            // Seatbelt / Landlock 包裹执行），越权 touch 必须以非零退出收场
            // （Failed）；若观察到 Completed 说明沙箱放行了越权写入，守卫必须红。
            let task = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let item = queue.snapshot().into_iter().find(|t| t.id == id).unwrap();
                    if matches!(
                        item.status,
                        BackgroundTaskStatus::Completed | BackgroundTaskStatus::Failed
                    ) {
                        break item;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("等待后台任务进入终态超时(10s)");
            assert_eq!(
                task.status,
                BackgroundTaskStatus::Failed,
                "沙箱内越权写入应导致任务失败: {:?}",
                task.result
            );
        }

        unsafe {
            match prior {
                Some(v) => std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", v),
                None => std::env::remove_var("ZHUYE_UNTRUSTED_ALLOW_BARE"),
            }
        }
        assert!(
            !marker.exists(),
            "全局 os_sandbox=false 且非 FullAccess 时后台 bash 不得绕过 UntrustedGate 写出工作区"
        );
    }

    #[test]
    fn failed_task_respects_include_failed_for_auto_wake() {
        let q = BackgroundTaskQueue::new();
        let policy = Arc::new(zhuye_tools::BackgroundWatchPolicy::default());
        policy.apply(true, false, 30_000);
        q.set_watch_policy(policy.clone());
        let (tx, mut rx) = mpsc::channel(16);
        q.set_event_tx(tx);

        q.register("bg-fail-1", "bash", "exit 1");
        let _ = rx.try_recv(); // Pending: auto_wake 仍应为 true
        assert!(q.fail_with_code("bg-fail-1", Some(1), "boom"));
        let ev = rx.try_recv().expect("应发出 Failed 事件");
        match ev.msg {
            EventMsg::BackgroundTaskUpdated(bg) => {
                assert_eq!(bg.status, BackgroundTaskStatusMirror::Failed);
                assert!(
                    !bg.auto_wake,
                    "include_failed=false 时 Failed 不应置 auto_wake=true"
                );
            }
            other => panic!("意外事件: {other:?}"),
        }

        policy.apply(true, true, 30_000);
        q.register("bg-fail-2", "bash", "exit 2");
        let _ = rx.try_recv();
        assert!(q.fail_with_code("bg-fail-2", Some(2), "boom2"));
        let ev2 = rx.try_recv().expect("应发出第二个 Failed 事件");
        match ev2.msg {
            EventMsg::BackgroundTaskUpdated(bg) => {
                assert_eq!(bg.status, BackgroundTaskStatusMirror::Failed);
                assert!(
                    bg.auto_wake,
                    "include_failed=true 时 Failed 应保持 auto_wake=true"
                );
            }
            other => panic!("意外事件: {other:?}"),
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_bash_full_access_bare_uses_cmd_exe_on_windows() {
        use zhuye_tools::TaskSpawner;
        let q = Arc::new(BackgroundTaskQueue::new());
        let cancel = CancellationToken::new();
        let ws = Arc::new(parking_lot::RwLock::new(std::env::temp_dir()));
        let spawner = CoreTaskSpawner::new(q.clone(), ws, cancel);
        let sbx = zhuye_tools::BackgroundBashSandbox {
            os_sandbox: Some(false),
            full_access_bare: true,
            ..Default::default()
        };
        let id = spawner
            .spawn_bash(r#"cmd /c "echo bg_win_ok""#, &std::env::temp_dir(), &sbx)
            .expect("Windows FullAccess 后台 bash 应成功启动");
        let task = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(t) = q.snapshot().into_iter().find(|t| t.id == id)
                    && t.status.is_terminal()
                {
                    return t;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("后台任务应在 10s 内完成");
        assert_eq!(
            task.status,
            BackgroundTaskStatus::Completed,
            "后台任务不应失败: {:?}",
            task.result
        );
        assert!(
            task.result.as_deref().unwrap_or("").contains("bg_win_ok"),
            "输出应包含 bg_win_ok: {:?}",
            task.result
        );
    }
}
