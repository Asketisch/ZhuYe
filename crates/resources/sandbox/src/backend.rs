//! 跨平台 OS 沙箱后端统一抽象与 Unix `pre_exec` 进程强化。
//!
//! 解决两类问题：
//! 1. 统一 [`SandboxBackend`] trait 收口 Seatbelt / Landlock / WindowsPlan 的准备与校验语义，
//!    减少执行器（前/后台 bash、goal verifier）各自重复拼装平台分支。
//! 2. 为所有 Unix 子进程（无论 macOS Seatbelt 还是 Linux 路径）提供异步信号安全的
//!    [`unix_harden_pre_exec`] 强化：将继承的非标准 fd（`>= 3`）标记 `FD_CLOEXEC`、
//!    关闭核心转储（`RLIMIT_CORE = 0`），并在 Linux 上设置 `PR_SET_DUMPABLE = 0` 防同级窥探。

use std::path::{Path, PathBuf};

use crate::os_sandbox::{OsSandbox, OsSandboxStatus};
use crate::windows::WindowsSandboxPlan;

/// 准备就绪的沙箱子进程启动描述（由 [`SandboxBackend::prepare_shell`] 产出）。
#[derive(Debug, Clone)]
pub struct SandboxLaunch {
    pub program: String,
    pub args: Vec<String>,
    /// Seatbelt 临时 `.sb` profile 文件路径；命令结束后应由调用方清理。
    pub seatbelt_profile: Option<PathBuf>,
    /// 是否需要在 `fork` 后、`exec` 前安装 Linux Landlock + seccomp。
    pub apply_landlock: bool,
    /// 是否在 Unix 子进程执行前安装 `FD_CLOEXEC` / `RLIMIT_CORE=0` / `PR_SET_DUMPABLE=0` 护栏。
    pub apply_unix_hardening: bool,
    /// 是否走 Windows Job Object + AppContainer (`windows_ffi::spawn_sandboxed_*`) 隔离执行路径。
    pub use_windows_job: bool,
}

/// 各平台 OS 沙箱后端统一接口。
pub trait SandboxBackend: Send + Sync {
    /// 当前后端对应的状态枚举值。
    fn kind(&self) -> OsSandboxStatus;

    /// 后端可执行性校验（严格模式失败关闭）。
    fn enforce(&self, sandbox: &OsSandbox) -> Result<(), String>;

    /// 生成具体命令行包装与执行期启动描述。
    fn prepare_shell(
        &self,
        sandbox: &OsSandbox,
        workspace: &Path,
        shell_cmd: &str,
    ) -> std::io::Result<SandboxLaunch>;

    /// 生成对应的 Windows AppContainer + Job 计划（跨平台纯数据）。
    fn windows_plan(&self, sandbox: &OsSandbox, workspace: &Path) -> WindowsSandboxPlan {
        sandbox.windows_plan(workspace)
    }
}

/// 根据 [`OsSandboxStatus`] 解析对应平台后端实现。
pub fn resolve_backend(status: OsSandboxStatus) -> Box<dyn SandboxBackend> {
    match status {
        OsSandboxStatus::Seatbelt => Box::new(SeatbeltBackend),
        OsSandboxStatus::Landlock => Box::new(LandlockBackend),
        OsSandboxStatus::WindowsJobObject => Box::new(WindowsBackend),
        OsSandboxStatus::Disabled | OsSandboxStatus::NoBackend => {
            Box::new(PassthroughBackend { status })
        }
    }
}

/// macOS `sandbox-exec` / Seatbelt 后端。
#[derive(Debug, Default, Clone, Copy)]
pub struct SeatbeltBackend;

impl SandboxBackend for SeatbeltBackend {
    fn kind(&self) -> OsSandboxStatus {
        OsSandboxStatus::Seatbelt
    }

    fn enforce(&self, sandbox: &OsSandbox) -> Result<(), String> {
        sandbox.enforce_or_fail()
    }

    fn prepare_shell(
        &self,
        sandbox: &OsSandbox,
        workspace: &Path,
        shell_cmd: &str,
    ) -> std::io::Result<SandboxLaunch> {
        let (program, args) = sandbox.seatbelt_argv(workspace, shell_cmd)?;
        let seatbelt_profile = if program == "/usr/bin/sandbox-exec" {
            args.get(1).map(PathBuf::from)
        } else {
            None
        };
        Ok(SandboxLaunch {
            program,
            args,
            seatbelt_profile,
            apply_landlock: false,
            apply_unix_hardening: true,
            use_windows_job: false,
        })
    }
}

/// Linux Landlock ABI v3 + seccomp 后端。
#[derive(Debug, Default, Clone, Copy)]
pub struct LandlockBackend;

impl SandboxBackend for LandlockBackend {
    fn kind(&self) -> OsSandboxStatus {
        OsSandboxStatus::Landlock
    }

    fn enforce(&self, sandbox: &OsSandbox) -> Result<(), String> {
        sandbox.enforce_or_fail()
    }

    fn prepare_shell(
        &self,
        _sandbox: &OsSandbox,
        _workspace: &Path,
        shell_cmd: &str,
    ) -> std::io::Result<SandboxLaunch> {
        Ok(SandboxLaunch {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), shell_cmd.to_string()],
            seatbelt_profile: None,
            apply_landlock: true,
            apply_unix_hardening: true,
            use_windows_job: false,
        })
    }
}

/// Windows AppContainer + Job Object 隔离后端（已接通 `windows_ffi::spawn_sandboxed_cmd_with_stdio`）。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsBackend;

impl SandboxBackend for WindowsBackend {
    fn kind(&self) -> OsSandboxStatus {
        OsSandboxStatus::WindowsJobObject
    }

    fn enforce(&self, sandbox: &OsSandbox) -> Result<(), String> {
        sandbox.enforce_or_fail()
    }

    fn prepare_shell(
        &self,
        sandbox: &OsSandbox,
        _workspace: &Path,
        shell_cmd: &str,
    ) -> std::io::Result<SandboxLaunch> {
        if let Err(reason) = sandbox.enforce_or_fail() {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, reason));
        }
        #[cfg(windows)]
        let launch = SandboxLaunch {
            program: std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()),
            args: vec!["/D".into(), "/S".into(), "/C".into(), shell_cmd.to_string()],
            seatbelt_profile: None,
            apply_landlock: false,
            apply_unix_hardening: false,
            use_windows_job: true,
        };
        #[cfg(not(windows))]
        let launch = SandboxLaunch {
            program: "sh".into(),
            args: vec!["-c".into(), shell_cmd.to_string()],
            seatbelt_profile: None,
            apply_landlock: false,
            apply_unix_hardening: true,
            use_windows_job: false,
        };
        Ok(launch)
    }
}

/// 未启用或无后端时的透传实现（仍对严格模式 fail-closed，并对 Unix 附带进程强化）。
#[derive(Debug, Clone, Copy)]
pub struct PassthroughBackend {
    status: OsSandboxStatus,
}

impl SandboxBackend for PassthroughBackend {
    fn kind(&self) -> OsSandboxStatus {
        self.status
    }

    fn enforce(&self, sandbox: &OsSandbox) -> Result<(), String> {
        sandbox.enforce_or_fail()
    }

    fn prepare_shell(
        &self,
        _sandbox: &OsSandbox,
        _workspace: &Path,
        shell_cmd: &str,
    ) -> std::io::Result<SandboxLaunch> {
        let (program, args) = default_shell_command(shell_cmd);
        Ok(SandboxLaunch {
            program,
            args,
            seatbelt_profile: None,
            apply_landlock: false,
            apply_unix_hardening: cfg!(unix),
            use_windows_job: false,
        })
    }
}

/// 构造当前平台默认无沙箱 Shell 启动参数（Windows 使用 `COMSPEC`/`cmd.exe /D /S /C`，其他平台使用 `sh -c`）。
pub fn default_shell_command(shell_cmd: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        (
            shell,
            vec!["/D".into(), "/S".into(), "/C".into(), shell_cmd.to_string()],
        )
    }
    #[cfg(not(windows))]
    {
        (
            "sh".to_string(),
            vec!["-c".to_string(), shell_cmd.to_string()],
        )
    }
}

/// Unix 子进程 `fork` 后、`exec` 前异步信号安全护栏：
/// 1. 为 `fd >= 3` 设置 `FD_CLOEXEC`（保留 std `exec_fail_pipe` 报错通道直到 `execve` 完成，
///    同时彻底消除未标记 cloexec 的父进程句柄泄漏到不可信子进程）；
/// 2. 将 `RLIMIT_CORE` 软/硬上限置 `0`，防止子进程崩溃转储内存中的上下文或凭据；
/// 3. 在 Linux 上设置 `PR_SET_DUMPABLE = 0`，阻断非特权同级 `ptrace` / `/proc/<pid>/mem` 读取。
///
/// # Safety
/// 必须在 `Command::pre_exec` 回调内调用，本实现只执行 async-signal-safe 的 libc 系统调用、
/// 不做任何堆内存分配或锁获取。
/// 将子进程放入独立进程组（`pgid = pid`），便于超时或取消时整组终止孙进程。
///
/// # Safety
/// 必须在 `Command::pre_exec` 回调内调用，只执行 async-signal-safe 的 `setpgid(0, 0)`。
#[cfg(unix)]
pub fn unix_setpgid_pre_exec() -> std::io::Result<()> {
    if unsafe { libc::setpgid(0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 向独立进程组发送 `SIGKILL`，清理超时或取消后的遗留孙进程。
#[cfg(unix)]
pub fn unix_kill_process_group(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
pub fn unix_harden_pre_exec() -> std::io::Result<()> {
    // 1. 先清理继承 fd（Linux 优先 `SYS_close_range` + `CLOSE_RANGE_CLOEXEC`）。
    let cloexec_done = {
        #[cfg(target_os = "linux")]
        {
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
            unsafe {
                libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) == 0
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    };
    if !cloexec_done {
        let mut nofile = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let max_fd: libc::c_int =
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) } == 0 {
                nofile.rlim_cur.min(4096) as libc::c_int
            } else {
                1024
            };
        for fd in 3..max_fd {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
                // 修复原因/依据：不直接 close(fd) 而加 FD_CLOEXEC，既阻止继承泄露又不误关 Rust std 的 fail_pipe。
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
            }
        }
    }

    // 2. 禁止生成 core dump（忽略部分受限容器下 ENOSYS，仅作最佳安全硬化不阻断合法执行）。
    let core_zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let _ = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &core_zero) };

    // 3. Linux 禁止同 uid 进程 ptrace / /proc/pid/mem 转储。
    #[cfg(target_os = "linux")]
    {
        let _ = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    }

    Ok(())
}

/// 一站式便捷封装：按 `sandbox.status()` 解析后端并准备执行启动描述。
pub fn prepare_sandboxed_shell(
    sandbox: &OsSandbox,
    workspace: &Path,
    shell_cmd: &str,
) -> std::io::Result<SandboxLaunch> {
    let backend = resolve_backend(sandbox.status());
    backend.prepare_shell(sandbox, workspace, shell_cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_backend_matches_status_and_propagates_windows_plan() {
        let win = OsSandbox {
            enabled: true,
            strict: true,
            backend: OsSandboxStatus::WindowsJobObject,
            ..Default::default()
        };
        let backend = resolve_backend(win.status());
        assert_eq!(backend.kind(), OsSandboxStatus::WindowsJobObject);
        assert!(
            backend.enforce(&win).is_ok(),
            "WindowsJobObject 接线后 enforce 应返回 Ok"
        );
        let plan = backend.windows_plan(&win, Path::new("/tmp/ws"));
        assert!(!plan.allow_network);
        assert!(plan.strict);
        assert_eq!(plan.workspace.as_deref(), Some(Path::new("/tmp/ws")));
    }

    #[test]
    fn passthrough_backend_uses_platform_default_shell() {
        let sbx = OsSandbox::passthrough();
        let launch = PassthroughBackend {
            status: OsSandboxStatus::Disabled,
        }
        .prepare_shell(&sbx, Path::new("."), "echo ok")
        .expect("passthrough prepare_shell 应成功");
        #[cfg(windows)]
        {
            assert!(
                launch.program.to_ascii_lowercase().ends_with("cmd.exe"),
                "Windows 无沙箱 Shell 应为 cmd.exe/COMSPEC，实际: {}",
                launch.program
            );
            assert_eq!(launch.args, vec!["/D", "/S", "/C", "echo ok"]);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(launch.program, "sh");
            assert_eq!(launch.args, vec!["-c", "echo ok"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_harden_pre_exec_strips_non_cloexec_fds_and_disables_core_dumps() {
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        // 刻意打开一个不带 FD_CLOEXEC 的父进程管道写端，验证 exec 前是否被强制关闭且 rlimit_core == 0。
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("leaked_secret.txt");
        let file = std::fs::File::create(&file_path).unwrap();
        let raw_fd = file.into_raw_fd();
        let orig_flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        assert!(orig_flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(raw_fd, libc::F_SETFD, orig_flags & !libc::FD_CLOEXEC) },
            0
        );

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "if (true >&{raw_fd}) 2>/dev/null; then echo LEAKED; else echo CLEAN; fi; ulimit -c"
        ));
        unsafe {
            cmd.pre_exec(|| unix_harden_pre_exec());
        }
        let out = cmd.output().unwrap();
        // 关闭父进程保留的 raw_fd。
        unsafe {
            libc::close(raw_fd);
        }
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("CLEAN"),
            "父进程非 CLOEXEC fd 不得泄漏给子进程: {stdout}"
        );
        assert!(
            stdout.lines().any(|l| l.trim() == "0"),
            "RLIMIT_CORE 必须被置 0: {stdout}"
        );
    }
}
