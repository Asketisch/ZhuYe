//! 按命令隔离进程组（Unix 独立 process group，Windows Job Object），
//! 在取消或任务丢弃时清理仍在组内的后代。
//!
//! 自行创建新会话/逃逸组的后代不受此机制覆盖。

use std::io;
use tokio::process::{Child, Command};

/// 与子进程共同持有其进程组（或 Windows Job Object），确保丢弃时先终止整棵进程树再丢弃子进程。
pub struct GroupedChild {
    child: Child,
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
    #[cfg(windows)]
    job_handle: isize,
}

impl GroupedChild {
    /// 在独立进程组（或 Windows Job Object）中启动命令；调用方仍须配置标准流与环境。
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        #[allow(unused_mut)]
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let group = match child.id().and_then(|id| i32::try_from(id).ok()) {
            Some(id) if id > 1 => rustix::process::Pid::from_raw(id),
            _ => None,
        };
        #[cfg(unix)]
        if group.is_none() {
            let _ = child.start_kill();
            return Err(io::Error::other("无法取得安全的子进程组 ID"));
        }
        #[cfg(windows)]
        let job_handle = match (
            zhuye_sandbox::windows_ffi::create_standalone_job(true),
            child.id(),
        ) {
            (Ok(job), Some(pid)) => {
                if let Err(err) = zhuye_sandbox::windows_ffi::assign_pid_to_job(job, pid) {
                    tracing::debug!(%err, pid, "GroupedChild 加入 Job Object 失败（可能位于不可嵌套宿主 Job）");
                    zhuye_sandbox::windows_ffi::close_job_handle(job);
                    0
                } else {
                    job
                }
            }
            (Ok(job), None) => {
                zhuye_sandbox::windows_ffi::close_job_handle(job);
                0
            }
            (Err(err), _) => {
                tracing::debug!(%err, "GroupedChild 创建 Job Object 失败");
                0
            }
        };
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
            #[cfg(windows)]
            job_handle,
        })
    }

    /// 先向进程组（或 Job Object）发送终止信号，再终止直接子进程；调用方应继续等待回收。
    pub fn terminate(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            if let Err(error) =
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL)
            {
                if error != rustix::io::Errno::SRCH {
                    tracing::warn!(%error, "终止子进程组失败");
                }
            }
        }
        #[cfg(windows)]
        if self.job_handle != 0 {
            let _ = zhuye_sandbox::windows_ffi::terminate_job_handle(self.job_handle);
            zhuye_sandbox::windows_ffi::close_job_handle(self.job_handle);
            self.job_handle = 0;
        }
        let _ = self.child.start_kill();
    }

    /// 取出标准输出管道。
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// 取出标准错误管道。
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// 等待并回收直接子进程，在返回前解除进程组保护，避免误杀复用的 PID。
    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let result = self.child.wait().await;
        #[cfg(unix)]
        {
            self.group = None;
        }
        #[cfg(windows)]
        if self.job_handle != 0 {
            zhuye_sandbox::windows_ffi::close_job_handle(self.job_handle);
            self.job_handle = 0;
        }
        result
    }
}

impl Drop for GroupedChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.group.is_some() {
            self.terminate();
        }
        #[cfg(windows)]
        if self.job_handle != 0 {
            self.terminate();
        }
    }
}

/// 当前进程的真实用户 ID;Windows 无对应概念,返回 `None`。
#[cfg(unix)]
pub fn current_uid() -> Option<u32> {
    Some(rustix::process::getuid().as_raw())
}

/// Windows 无 POSIX uid。
#[cfg(not(unix))]
pub fn current_uid() -> Option<u32> {
    None
}

/// 探测进程是否存活(`kill(pid, 0)` 语义):进程存在即视为存活,无权限
/// 信号也算存活;`pid <= 1` 或探测出错时保守返回 `true`。
#[cfg(unix)]
pub fn process_is_alive(pid: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    rustix::process::test_kill_process(pid).is_ok()
}

/// Windows 通过 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess == STILL_ACTIVE`
/// 探测存活（访问被拒等异常保守视作存活，防止误删孤儿目录）。
#[cfg(windows)]
pub fn process_is_alive(pid: u32) -> bool {
    zhuye_sandbox::windows_ffi::process_is_alive_win(pid)
}

#[cfg(all(not(unix), not(windows)))]
pub fn process_is_alive(pid: u32) -> bool {
    let _ = pid;
    true
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 宿主丢弃执行 future 时，进程组析构仍必须阻止后代继续写入。
    #[tokio::test]
    async fn dropping_execution_future_terminates_group() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().to_owned();
        let ready = cwd.join("ready");
        let escaped = cwd.join("escaped");
        let task = tokio::spawn(async move {
            let mut command = Command::new("/bin/sh");
            command
                .current_dir(cwd)
                .arg("-c")
                .arg("(printf ready > ready; sleep 1; printf escaped > escaped) & wait");
            let _child = GroupedChild::spawn(&mut command).unwrap();
            std::future::pending::<()>().await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!escaped.exists());
    }
}
