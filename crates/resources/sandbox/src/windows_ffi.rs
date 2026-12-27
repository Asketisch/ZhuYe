//! # Windows FFI 执行层(F24)
//!
//! 把 [`super::windows`] 的**策略层**(plan / KillPlan)落到 Win32 调用:
//!
//! | 策略 | FFI | API 面 |
//! |---|---|---|
//! | Job Limits | `create_job_with_limits` | `CreateJobObjectW` / `SetInformationJobObject` |
//! | 进程树击杀 | `kill_tree` | `OpenProcess` + `TerminateProcess` |
//! | 树枚举 | `enumerate_process_tree` | `CreateToolhelp32Snapshot` |
//! | spawn | `spawn_with_stdio` | `CreateProcessW` + `EXTENDED_STARTUPINFO_PRESENT` + `CreatePipe` |
//! | AppContainer | `create_appcontainer_profile` | `CreateAppContainerProfile` / `ConvertStringSidToSidW` |
//! | ACL 读写授权 | `grant_read_acl` / `grant_write_acl` | `GetNamedSecurityInfoW` / `SetEntriesInAclW` / `SetNamedSecurityInfoW` |
//!
//! ## 跨平台边界
//!
//! 公共 API 在**所有平台**编译(用户要求:没有 Windows 环境也要先写代码):
//!
//! - 非 Windows:`spawn_sandboxed` 返回 [`SpawnError::Unsupported`]、
//!   `kill_tree` 返回 `false`、`enumerate_process_tree` 返回空 —— 调用方
//!   回退平台原生后端(Seatbelt / Landlock);
//! - Windows:真实 FFI。已通过 **`cargo check --target x86_64-pc-windows-msvc`**
//!   编译验证(API 路径经 windows-sys 0.59 源码逐一核对);真实 sandbox 行为
//!   需要 Windows 集成测试(`#[cfg(windows)] #[ignore]` 标注)。
//!
//! ## 执行顺序的安全性
//!
//! spawn 采用 **CREATE_SUSPENDED → AssignProcessToJobObject → ResumeThread**
//! 三段:若先 spawn 再 assign,子进程有窗口期可逃逸出 job(KILL_ON_CLOSE
//! 对未加入的进程无效)。挂起态无此窗口。
//!
//! ## capability SID 的务实取舍
//!
//! `DeriveCapabilitySidsFromName`(userenv)在 windows-sys 0.59 无导出。
//! 改用**已知静态 capability SID 表**(微软文档《App capability SIDs》:
//! internetClient = S-1-15-3-1 等)+ `ConvertStringSidToSidW`。
//! `WorkspaceReadWrite` 是自定义 capability,无静态 SID,不进 profile 的
//! capability 数组 —— 文件访问改由 **ACL 授权**(容器 SID +
//! [`grant_read_acl`])表达,语义等价且不需要自定义 capability 注册。
//!
//! ## 凭据卫生
//!
//! 子进程 env 由 [`build_env_block`] 从**脱敏后**的 map 构建(与 F08
//! `zhuye_secrets::provider::scrub_env` 同源),不继承父进程完整环境。

use super::windows::{KillPlan, WindowsSandboxPlan};

/// 计算 `CreateProcessW` 的 `dwCreationFlags`（纯函数，跨平台可测）。
///
/// 修复原因/依据：此前传入 `STARTUPINFOEXW` 时漏传 `EXTENDED_STARTUPINFO_PRESENT`，
/// 导致内核把 `STARTUPINFOEXW` 当成 `STARTUPINFOW` 并静默忽略 `lpAttributeList` 中的
/// AppContainer `SECURITY_CAPABILITIES` 与 `HANDLE_LIST` 隔离属性。
pub fn compute_creation_flags(has_attr_list: bool) -> u32 {
    const CREATE_SUSPENDED_FLAG: u32 = 0x0000_0004;
    const CREATE_UNICODE_ENVIRONMENT_FLAG: u32 = 0x0000_0400;
    const EXTENDED_STARTUPINFO_PRESENT_FLAG: u32 = 0x0008_0000;
    let mut flags = CREATE_SUSPENDED_FLAG | CREATE_UNICODE_ENVIRONMENT_FLAG;
    if has_attr_list {
        flags |= EXTENDED_STARTUPINFO_PRESENT_FLAG;
    }
    flags
}

/// 受 Windows Job Object（+ AppContainer）约束的子进程句柄（RAII 自动回收 Job 与进程句柄）。
#[derive(Debug)]
pub struct WindowsSandboxedChild {
    /// spawn 摘要（pid / Job / AppContainer 状态）。
    pub spawned: Spawned,
    /// 子进程 stdout 读取端（仅 `spawn_sandboxed_with_stdio` 填充）。
    pub stdout: Option<std::fs::File>,
    /// 子进程 stderr 读取端（仅 `spawn_sandboxed_with_stdio` 填充）。
    pub stderr: Option<std::fs::File>,
    #[cfg(windows)]
    process_handle: isize,
    #[cfg(windows)]
    job_handle: isize,
}

impl WindowsSandboxedChild {
    /// 等待子进程结束并返回退出码；非 Windows 返回 `SpawnError::Unsupported`。
    pub fn wait(&mut self) -> Result<u32, SpawnError> {
        imp::wait_child(self)
    }

    /// 通过 Job Object（含子孙进程树）终止子进程。
    pub fn kill(&mut self) -> bool {
        imp::kill_child(self)
    }

    /// 脱离句柄托管（仅供旧 `spawn_sandboxed` API 维持 `KILL_ON_CLOSE` 语义）：
    /// 关闭 process 句柄，但有意保留 `job_handle` 直到调用方进程结束。
    #[cfg(windows)]
    fn into_spawned_detached(mut self) -> Spawned {
        if self.process_handle != 0 {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(
                    self.process_handle as windows_sys::Win32::Foundation::HANDLE,
                );
            }
            self.process_handle = 0;
        }
        self.job_handle = 0;
        self.spawned.clone()
    }
}

impl Drop for WindowsSandboxedChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            unsafe {
                if self.process_handle != 0 {
                    CloseHandle(self.process_handle as HANDLE);
                    self.process_handle = 0;
                }
                if self.job_handle != 0 {
                    CloseHandle(self.job_handle as HANDLE);
                    self.job_handle = 0;
                }
            }
        }
    }
}

/// spawn 错误。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SpawnError {
    /// 非 Windows 平台:策略层可用但 FFI 不可用。
    #[error("windows sandbox unsupported on this platform")]
    Unsupported,
    /// plan 未通过校验。
    #[error("plan invalid: {0}")]
    PlanInvalid(String),
    /// Win32 调用失败(带上下文;Windows 侧附 GetLastError 描述)。
    #[error("win32 {api} failed: {detail}")]
    Ffi { api: String, detail: String },
    /// 命令行为空。
    #[error("command is empty")]
    EmptyCommand,
}

/// spawn 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    /// 子进程 pid。
    pub pid: u32,
    /// 是否已加入 Job Object(KILL_ON_CLOSE 生效的前提)。
    pub assigned_to_job: bool,
    /// AppContainer 是否已应用(profile 创建成功且 attribute 注入)。
    pub appcontainer: bool,
    /// 实际生效的 capability 名列表。
    pub capabilities: Vec<String>,
}

/// spawn 一个沙箱内进程(按 plan 应用 Job / AppContainer)。
///
/// 跨平台入口:`plan` 来自 [`super::windows::WindowsSandbox::plan`]。
pub fn spawn_sandboxed(
    plan: &WindowsSandboxPlan,
    command: &str,
    args: &[String],
) -> Result<Spawned, SpawnError> {
    if command.trim().is_empty() {
        return Err(SpawnError::EmptyCommand);
    }
    imp::spawn(plan, command, args)
}

/// spawn 沙箱子进程并接管工作目录与 stdin(EOF)/stdout/stderr 管道（返回 RAII 子进程与 Job 句柄）。
pub fn spawn_sandboxed_with_stdio(
    plan: &WindowsSandboxPlan,
    command: &str,
    args: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<WindowsSandboxedChild, SpawnError> {
    if command.trim().is_empty() {
        return Err(SpawnError::EmptyCommand);
    }
    imp::spawn_with_stdio(plan, command, args, cwd)
}

/// 按击杀计划终止进程树。返回是否全部终止成功(非 Windows 恒 false)。
pub fn kill_tree(plan: &KillPlan) -> bool {
    imp::kill_tree(plan)
}

/// 枚举进程树(树内成员的 (pid, parent) 对;非 Windows 返回空)。
pub fn enumerate_process_tree(root: u32) -> Vec<(u32, u32)> {
    imp::enumerate(root)
}

/// ACL 读授权:给 SID 授予 path 的读/执行权限(Windows FFI;
/// 非 Windows 返回 unsupported —— 调用方回退平台原生机制)。
pub fn grant_read_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_read_acl(path, sid_bytes)
}

/// ACL 读写授权:给 SID 授予 path 的读写/执行继承权限（用于 AppContainer 可写工作区）。
pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_write_acl(path, sid_bytes)
}

/// 从脱敏后的 env map 构建子进程环境块(双 NUL 结尾 UTF-16)。
///
/// 纯函数 —— 跨平台可测。`key=value` 按字典序排序(Windows 要求环境块
/// 按 name 排序,不区分大小写),空 map 返回仅含终止符的块。
pub fn build_env_block(env: &std::collections::BTreeMap<String, String>) -> Vec<u16> {
    let mut entries: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    entries.sort();
    let joined = entries.join("\0");
    let mut block: Vec<u16> = joined.encode_utf16().collect();
    // Windows 环境块以**双** NUL 结尾(join 已含项间 NUL,这里补两个)
    block.push(0);
    block.push(0);
    block
}

/// 构建 Windows 命令行(参数引用规则:含空白或引号的参数加双引号,
/// 内部引号转义为 `\"`,引号内结尾反斜杠翻倍)。纯函数 —— 跨平台可测。
pub fn build_command_line(command: &str, args: &[String]) -> String {
    let mut out = command.to_string();
    for a in args {
        out.push(' ');
        out.push_str(&quote_windows_arg(a));
    }
    out
}

/// 单个参数的引用。
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    // 内部引号 → \" ;引号内结尾的反斜杠需翻倍(Windows 引用规则)。
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    if backslashes > 0 {
        out.push_str(&"\\".repeat(backslashes * 2));
    }
    out.push('"');
    out
}

// ── 平台实现 ─────────────────────────────────────────────────────────────

/// Windows 真实 FFI。
#[cfg(windows)]
mod imp {
    use super::super::windows::{KillPlan, WindowsSandboxPlan};
    use super::{SpawnError, Spawned};
    use std::collections::BTreeMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE,
        GetLastError, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree,
        SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSidToSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
        NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW,
        TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::CreateAppContainerProfile;
    use windows_sys::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, FreeSid, GetLengthSid, IsValidSid, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapFree,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    /// 已知静态 capability SID(微软文档《App capability SIDs》)。
    ///
    /// 自定义 capability(如 workspaceReadWrite)无静态 SID —— 文件访问
    /// 改由 ACL 授权表达([`super::grant_read_acl`]),此处不列出。
    ///
    /// 必须 `pub`:同名跨平台测试 `static_capability_sid_table_matches_docs`
    /// 在 Windows 上走本函数(非 Windows 侧对应实现即 `pub`);此处私有会让
    /// Windows 的 `cargo test` 直接以 E0603 编译失败(macOS 编译不到该分支,
    /// 本地不可见)。
    pub fn static_capability_sid(
        cap: &super::super::windows::AppContainerCapability,
    ) -> Option<&'static str> {
        use super::super::windows::AppContainerCapability as C;
        match cap {
            C::InternetClient => Some("S-1-15-3-1"),
            C::PrivateNetworkClientServer => Some("S-1-15-3-3"),
            C::DocumentsLibrary => Some("S-1-15-3-4"),
            C::WorkspaceReadWrite => None,
        }
    }

    /// 持有由 `ConvertStringSidToSidW`（`LocalAlloc`）分配的 SID 列表，保证异常早退也释放。
    struct SidListGuard(Vec<SID_AND_ATTRIBUTES>);

    impl Drop for SidListGuard {
        fn drop(&mut self) {
            for sid in &self.0 {
                if !sid.Sid.is_null() {
                    unsafe {
                        LocalFree(sid.Sid);
                    }
                }
            }
        }
    }

    fn collect_static_capability_sids(
        capabilities: &[super::super::windows::AppContainerCapability],
    ) -> Result<SidListGuard, String> {
        let mut sids = Vec::new();
        for cap in capabilities {
            let Some(sid_str) = static_capability_sid(cap) else {
                continue;
            };
            let sid_w = to_wide(sid_str);
            let mut psid: PSID = std::ptr::null_mut();
            if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut psid) } == 0 {
                return Err(format!("ConvertStringSidToSidW({sid_str}) failed"));
            }
            sids.push(SID_AND_ATTRIBUTES {
                Sid: psid,
                Attributes: 0,
            });
        }
        Ok(SidListGuard(sids))
    }

    fn appcontainer_profile_name(
        capabilities: &[super::super::windows::AppContainerCapability],
    ) -> String {
        let mut names: Vec<&'static str> = capabilities.iter().map(|c| c.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let mut hasher = DefaultHasher::new();
        names.hash(&mut hasher);
        format!("zhuye.sandbox.{:016x}", hasher.finish())
    }

    fn build_minimal_sandbox_env() -> Vec<u16> {
        let mut env_map = BTreeMap::new();
        for key in [
            "PATH",
            "SYSTEMROOT",
            "COMSPEC",
            "TEMP",
            "TMP",
            "PATHEXT",
            "USERPROFILE",
        ] {
            if let Ok(val) = std::env::var(key) {
                env_map.insert(key.to_string(), val);
            }
        }
        super::build_env_block(&env_map)
    }

    /// 持有 `HANDLE` 的轻量 RAII 守卫，保证早退时不泄漏内核句柄。
    struct RawHandleGuard(HANDLE);

    impl RawHandleGuard {
        fn into_raw(mut self) -> HANDLE {
            let h = self.0;
            self.0 = std::ptr::null_mut();
            h
        }
    }

    impl Drop for RawHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// 持有 `PROC_THREAD_ATTRIBUTE_LIST` 堆内存与初始化状态，防止早退泄漏或对未初始化列表调 Delete。
    struct AttrListGuard {
        mem: *mut core::ffi::c_void,
        initialized: bool,
    }

    impl AttrListGuard {
        fn allocate(attr_count: u32) -> Result<Self, SpawnError> {
            let mut attr_size = 0usize;
            unsafe {
                InitializeProcThreadAttributeList(
                    std::ptr::null_mut(),
                    attr_count,
                    0,
                    &mut attr_size,
                );
            }
            let mem = unsafe { alloc_heap(attr_size) };
            if mem.is_null() {
                return Err(SpawnError::Ffi {
                    api: "HeapAlloc".into(),
                    detail: "OOM".into(),
                });
            }
            let mut guard = Self {
                mem,
                initialized: false,
            };
            if unsafe {
                InitializeProcThreadAttributeList(
                    mem as LPPROC_THREAD_ATTRIBUTE_LIST,
                    attr_count,
                    0,
                    &mut attr_size,
                )
            } == 0
            {
                return Err(SpawnError::Ffi {
                    api: "InitializeProcThreadAttributeList".into(),
                    detail: "init failed".into(),
                });
            }
            guard.initialized = true;
            Ok(guard)
        }

        fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.mem as LPPROC_THREAD_ATTRIBUTE_LIST
        }
    }

    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            if !self.mem.is_null() {
                unsafe {
                    if self.initialized {
                        DeleteProcThreadAttributeList(self.mem as LPPROC_THREAD_ATTRIBUTE_LIST);
                    }
                    free_heap(self.mem);
                }
            }
        }
    }

    /// 创建一对匿名管道；按 `child_reads` 决定继承端，并关闭父进程端的继承标志防止子进程误继承多余句柄。
    fn create_stdio_pipe(
        child_reads: bool,
    ) -> Result<(RawHandleGuard, RawHandleGuard), SpawnError> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };
        let mut read_h: HANDLE = std::ptr::null_mut();
        let mut write_h: HANDLE = std::ptr::null_mut();
        if unsafe { CreatePipe(&mut read_h, &mut write_h, &sa, 0) } == 0 {
            return Err(SpawnError::Ffi {
                api: "CreatePipe".into(),
                detail: "CreatePipe returned 0".into(),
            });
        }
        let read_guard = RawHandleGuard(read_h);
        let write_guard = RawHandleGuard(write_h);
        let parent_h = if child_reads {
            write_guard.0
        } else {
            read_guard.0
        };
        if unsafe { SetHandleInformation(parent_h, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(SpawnError::Ffi {
                api: "SetHandleInformation".into(),
                detail: "failed to clear HANDLE_FLAG_INHERIT on parent pipe".into(),
            });
        }
        Ok((read_guard, write_guard))
    }

    pub fn spawn(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
    ) -> Result<Spawned, SpawnError> {
        let child = spawn_internal(plan, command, args, None, false)?;
        Ok(child.into_spawned_detached())
    }

    pub fn spawn_with_stdio(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
        cwd: Option<&std::path::Path>,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        spawn_internal(plan, command, args, cwd, true)
    }

    fn spawn_internal(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
        cwd: Option<&std::path::Path>,
        with_stdio: bool,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        // ① Job Object(kill-on-close + 可选内存/活跃进程数上限)。
        let job_raw = create_job_with_limits(&plan.job).map_err(|e| SpawnError::Ffi {
            api: "CreateJobObject/SetInformationJobObject".into(),
            detail: e,
        })?;
        let job = RawHandleGuard(job_raw);

        // ② AppContainer profile：无论是否联网均创建对应能力集的 AppContainer
        //    （断网时传入空能力数组，内核默认阻止全部网络出站）；失败才降级为 Job Object 并 warn。
        let mut appcontainer = false;
        let mut container_sid: Vec<u8> = Vec::new();
        match create_appcontainer_profile(&plan.capabilities) {
            Ok(sid) => {
                appcontainer = true;
                container_sid = sid;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "AppContainer profile 创建失败,降级为仅 Job Object 隔离"
                );
            }
        }
        let mut cap_sids_guard = if appcontainer {
            match collect_static_capability_sids(&plan.capabilities) {
                Ok(g) => g,
                Err(e) => {
                    tracing::warn!(error = %e, "能力 SID 转换失败,降级为仅 Job Object 隔离");
                    appcontainer = false;
                    SidListGuard(Vec::new())
                }
            }
        } else {
            SidListGuard(Vec::new())
        };
        if appcontainer && !container_sid.is_empty() {
            for grant in &plan.read_grants {
                if let Err(e) = grant_read_acl(&grant.to_string_lossy(), &container_sid) {
                    tracing::warn!(path = %grant.display(), error = %e, "AppContainer 读 ACL 授权失败");
                }
            }
            for grant in &plan.write_grants {
                if let Err(e) = grant_write_acl(&grant.to_string_lossy(), &container_sid) {
                    tracing::warn!(path = %grant.display(), error = %e, "AppContainer 写 ACL 授权失败");
                }
            }
        }

        // ③ 准备可选 stdio 管道与 attribute list，确保 HANDLE_LIST + SECURITY_CAPABILITIES 均有效挂载。
        let pipes = if with_stdio {
            let (stdin_r, stdin_w) = create_stdio_pipe(true)?;
            let (stdout_r, stdout_w) = create_stdio_pipe(false)?;
            let (stderr_r, stderr_w) = create_stdio_pipe(false)?;
            Some((stdin_r, stdin_w, stdout_r, stdout_w, stderr_r, stderr_w))
        } else {
            None
        };

        let mut sec_caps = if appcontainer {
            let caps_ptr = if cap_sids_guard.0.is_empty() {
                std::ptr::null_mut()
            } else {
                cap_sids_guard.0.as_mut_ptr()
            };
            Some(SECURITY_CAPABILITIES {
                AppContainerSid: container_sid.as_ptr() as *mut core::ffi::c_void,
                Capabilities: caps_ptr,
                CapabilityCount: cap_sids_guard.0.len() as u32,
                Reserved: 0,
            })
        } else {
            None
        };

        let mut inherit_handles: Vec<HANDLE> =
            if let Some((ref sr, _, _, ref ow, _, ref ew)) = pipes {
                vec![sr.0, ow.0, ew.0]
            } else {
                Vec::new()
            };

        let attr_count = u32::from(appcontainer) + u32::from(!inherit_handles.is_empty());
        let attr_guard = if attr_count > 0 {
            let guard = AttrListGuard::allocate(attr_count)?;
            if appcontainer {
                let cap_ptr = sec_caps.as_mut().map_or(std::ptr::null_mut(), |c| {
                    c as *mut _ as *mut core::ffi::c_void
                });
                if unsafe {
                    UpdateProcThreadAttribute(
                        guard.as_ptr(),
                        0,
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                        cap_ptr,
                        std::mem::size_of::<SECURITY_CAPABILITIES>(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } == 0
                {
                    return Err(SpawnError::Ffi {
                        api: "UpdateProcThreadAttribute".into(),
                        detail: "security capabilities attach failed".into(),
                    });
                }
            }
            if !inherit_handles.is_empty()
                && unsafe {
                    UpdateProcThreadAttribute(
                        guard.as_ptr(),
                        0,
                        PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                        inherit_handles.as_mut_ptr() as *mut core::ffi::c_void,
                        std::mem::size_of_val(inherit_handles.as_slice()),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } == 0
            {
                return Err(SpawnError::Ffi {
                    api: "UpdateProcThreadAttribute".into(),
                    detail: "handle list attach failed".into(),
                });
            }
            Some(guard)
        } else {
            None
        };

        // ④ CREATE_SUSPENDED → assign → resume(无逃逸窗口)。
        let cmdline = super::build_command_line(command, args);
        let mut cmd_wide = to_wide(&cmdline);
        let exe_wide = to_wide(command);
        let cwd_wide = cwd.map(|p| to_wide(&p.to_string_lossy()));
        let env_block = build_minimal_sandbox_env();
        let mut siex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        siex.StartupInfo.cb = if attr_guard.is_some() {
            std::mem::size_of::<STARTUPINFOEXW>() as u32
        } else {
            std::mem::size_of::<STARTUPINFOW>() as u32
        };
        if let Some((ref sr, _, _, ref ow, _, ref ew)) = pipes {
            siex.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            siex.StartupInfo.hStdInput = sr.0;
            siex.StartupInfo.hStdOutput = ow.0;
            siex.StartupInfo.hStdError = ew.0;
        }
        if let Some(ref guard) = attr_guard {
            siex.lpAttributeList = guard.as_ptr();
        }

        // 修复原因/依据：attr_guard 存在时必须带上 EXTENDED_STARTUPINFO_PRESENT，
        // 否则 Windows 会忽略 lpAttributeList 并导致 AppContainer 与 HANDLE_LIST 失效。
        let flags = super::compute_creation_flags(attr_guard.is_some());
        debug_assert_eq!(
            flags,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | if attr_guard.is_some() {
                    EXTENDED_STARTUPINFO_PRESENT
                } else {
                    0
                }
        );

        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let create_ok = unsafe {
            CreateProcessW(
                exe_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                i32::from(!inherit_handles.is_empty()),
                flags,
                env_block.as_ptr() as *const core::ffi::c_void,
                cwd_wide.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                &siex.StartupInfo,
                &mut pi,
            )
        };
        // 修复原因/依据：必须在 drop(attr_guard) / drop(pipes) 调用 CloseHandle/HeapFree 前捕获，
        // 避免后续 Win32 释放调用覆盖线程上次错误码。
        let create_last_err = if create_ok == 0 {
            unsafe { GetLastError() }
        } else {
            0
        };
        // attribute list / sec_caps 仅在 CreateProcessW 调用期需要。
        drop(attr_guard);
        let _ = sec_caps;

        // 先构造管道所有权转换：无论 CreateProcessW 成功或失败，子端管道都在此释放（仅父端保留）。
        let (stdout_file, stderr_file) = if let Some((sr, sw, or, ow, er, ew)) = pipes {
            drop(sr);
            drop(sw); // 关闭父侧写端，立即向子进程 stdin 传递 EOF
            drop(ow);
            drop(ew);
            if create_ok == 0 {
                drop(or);
                drop(er);
                (None, None)
            } else {
                unsafe {
                    (
                        Some(std::fs::File::from_raw_handle(or.into_raw())),
                        Some(std::fs::File::from_raw_handle(er.into_raw())),
                    )
                }
            }
        } else {
            (None, None)
        };

        if create_ok == 0 {
            return Err(SpawnError::Ffi {
                api: "CreateProcessW".into(),
                detail: format!("CreateProcessW returned 0 (GetLastError={create_last_err})"),
            });
        }

        // ⑤ 挂起态 assign → resume。若加入 Job Object 失败则立即终止挂起进程并关闭所有句柄，绝不放行逃逸进程。
        let assigned = unsafe { AssignProcessToJobObject(job.0, pi.hProcess) } != 0;
        let pid = pi.dwProcessId;
        if !assigned {
            unsafe {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
            }
            return Err(SpawnError::Ffi {
                api: "AssignProcessToJobObject".into(),
                detail: "无法将挂起进程加入 Job Object，已终止子进程".into(),
            });
        }
        unsafe {
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
        }

        let spawned = Spawned {
            pid,
            assigned_to_job: assigned,
            appcontainer,
            capabilities: plan
                .capabilities
                .iter()
                .map(|c| c.as_str().to_string())
                .collect(),
        };

        Ok(super::WindowsSandboxedChild {
            spawned,
            stdout: stdout_file,
            stderr: stderr_file,
            process_handle: pi.hProcess as isize,
            job_handle: job.into_raw() as isize,
        })
    }

    pub fn wait_child(child: &mut super::WindowsSandboxedChild) -> Result<u32, SpawnError> {
        if child.process_handle == 0 {
            return Err(SpawnError::Ffi {
                api: "WaitForSingleObject".into(),
                detail: "process handle already closed".into(),
            });
        }
        let h = child.process_handle as HANDLE;
        let wait_res = unsafe { WaitForSingleObject(h, INFINITE) };
        if wait_res != WAIT_OBJECT_0 {
            return Err(SpawnError::Ffi {
                api: "WaitForSingleObject".into(),
                detail: format!("unexpected wait status {wait_res}"),
            });
        }
        let mut code = 0u32;
        if unsafe { GetExitCodeProcess(h, &mut code) } == 0 {
            return Err(SpawnError::Ffi {
                api: "GetExitCodeProcess".into(),
                detail: "GetExitCodeProcess returned 0".into(),
            });
        }
        Ok(code)
    }

    pub fn kill_child(child: &mut super::WindowsSandboxedChild) -> bool {
        let mut ok = false;
        if child.job_handle != 0 {
            ok = unsafe { TerminateJobObject(child.job_handle as HANDLE, 1) } != 0;
        }
        if !ok && child.process_handle != 0 {
            ok = unsafe { TerminateProcess(child.process_handle as HANDLE, 1) } != 0;
        }
        ok
    }

    pub fn kill_tree(plan: &KillPlan) -> bool {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        let mut all_ok = true;
        for &pid in &plan.pids {
            unsafe {
                let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if handle.is_null() {
                    all_ok = false;
                    continue;
                }
                if TerminateProcess(handle, 1) == 0 {
                    all_ok = false;
                }
                CloseHandle(handle);
            }
        }
        all_ok
    }

    pub fn enumerate(root: u32) -> Vec<(u32, u32)> {
        // ToolHelp 枚举全量 (pid, ppid),复用策略层 KillPlan::build 收集
        // 树成员(环安全),返回树内成员的 (pid, parent) 对。
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
                return Vec::new();
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut all: Vec<(u32, u32)> = Vec::new();
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    all.push((entry.th32ProcessID, entry.th32ParentProcessID));
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
            let tree = KillPlan::build(root, &all);
            all.into_iter()
                .filter(|(pid, _)| tree.pids.contains(pid))
                .collect()
        }
    }

    fn create_job_with_limits(job: &super::super::windows::JobLimits) -> Result<HANDLE, String> {
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err("CreateJobObjectW returned null".into());
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            if job.kill_on_close {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            }
            if let Some(mb) = job.memory_limit_mb {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
                limits.ProcessMemoryLimit =
                    (mb as usize).checked_mul(1024 * 1024).ok_or_else(|| {
                        CloseHandle(handle);
                        format!("memory_limit_mb 溢出: {mb}")
                    })?;
            }
            // 修复原因/依据：此前 JobLimits.active_process_limit 从未写入 Win32 Job Object。
            if let Some(max_procs) = job.active_process_limit {
                if max_procs == 0 {
                    CloseHandle(handle);
                    return Err("active_process_limit must be > 0".into());
                }
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                limits.BasicLimitInformation.ActiveProcessLimit = max_procs;
            }
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                CloseHandle(handle);
                return Err("SetInformationJobObject failed".into());
            }
            Ok(handle)
        }
    }

    /// 创建 AppContainer profile:
    /// ① 已知静态 capability SID → ConvertStringSidToSidW 转 PSID;
    /// ② CreateAppContainerProfile 注册(幂等,同名重建不报错);
    /// ③ DeriveAppContainerSidFromAppContainerName 取容器 SID。
    /// 返回容器 SID 字节(供 attribute 注入与 ACL 授权)。
    ///
    /// 必须 `pub`:Windows 侧集成测试(profile 幂等性 / ACL 授权)直接
    /// 调用 `imp::create_appcontainer_profile`;私有会让 `cargo test` 以
    /// E0603 编译失败(macOS 编译不到该分支,本地不可见)。
    pub fn create_appcontainer_profile(
        capabilities: &[super::super::windows::AppContainerCapability],
    ) -> Result<Vec<u8>, String> {
        unsafe {
            // 修复原因：此前用 `capabilities.len()` 命名导致不同能力组合互相碰撞，
            // 且 `hr != 0` 未豁免 `ERROR_ALREADY_EXISTS`，同时固定读取 68 字节会越界并泄漏 SID。
            let name = appcontainer_profile_name(capabilities);
            let name_w = to_wide(&name);
            let display_w = to_wide("ZhuYe sandbox");
            let desc_w = to_wide("ZhuYe agent sandbox profile");

            // ① 静态 capability SID 字符串 → PSID（RAII 自动释放）。
            let sids = collect_static_capability_sids(capabilities)?;
            let caps_ptr = if sids.0.is_empty() {
                std::ptr::null()
            } else {
                sids.0.as_ptr()
            };

            // ② 创建 profile（已存在 HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS) 视为幂等成功）。
            let mut profile_psid: PSID = std::ptr::null_mut();
            let hr = CreateAppContainerProfile(
                name_w.as_ptr(),
                display_w.as_ptr(),
                desc_w.as_ptr(),
                caps_ptr,
                sids.0.len() as u32,
                &mut profile_psid,
            );
            if !profile_psid.is_null() {
                FreeSid(profile_psid);
            }
            const HRESULT_ALREADY_EXISTS: i32 = (0x8007_0000u32 | ERROR_ALREADY_EXISTS) as i32;
            if hr != 0 && hr != HRESULT_ALREADY_EXISTS {
                return Err(format!("CreateAppContainerProfile hr=0x{hr:x}"));
            }

            // ③ 取容器 SID 并按实际有效长度复制后用 `FreeSid` 释放。
            let mut container_psid: PSID = std::ptr::null_mut();
            let hr =
                DeriveAppContainerSidFromAppContainerName(name_w.as_ptr(), &mut container_psid);
            if hr != 0 || container_psid.is_null() {
                if !container_psid.is_null() {
                    FreeSid(container_psid);
                }
                return Err(format!(
                    "DeriveAppContainerSidFromAppContainerName hr=0x{hr:x}"
                ));
            }
            if IsValidSid(container_psid) == 0 {
                FreeSid(container_psid);
                return Err(
                    "DeriveAppContainerSidFromAppContainerName returned invalid SID".into(),
                );
            }
            let sid_len = GetLengthSid(container_psid) as usize;
            let bytes = std::slice::from_raw_parts(container_psid as *const u8, sid_len).to_vec();
            FreeSid(container_psid);
            Ok(bytes)
        }
    }

    /// 统一 ACL 授权助手：为 AppContainer SID 授予给定访问掩码并向下继承到子目录与文件。
    fn grant_acl_mask(path: &str, sid_bytes: &[u8], access_permissions: u32) -> Result<(), String> {
        if sid_bytes.is_empty() {
            return Err("empty SID".into());
        }
        // 修复原因：此前 GetNamedSecurityInfoW 对 `ppsecuritydescriptor` 传 null 却随后
        // 对内部指针 `old_dacl` 调用 `LocalFree` 引发堆损坏。现通过 `sd` 统一持并释放。
        unsafe {
            let path_w = to_wide(path);
            // ① 取现有 DACL 与持有其内存的安全描述符。
            let mut old_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let hr = GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old_dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            if hr != 0 {
                return Err(format!("GetNamedSecurityInfoW hr=0x{hr:x}"));
            }
            // ② 构造显式访问项(BuildExplicitAccessWithName 在 windows-sys 无
            //    导出,手工填充 —— 语义与 aclapi.h 内联实现一致)。
            let ea = EXPLICIT_ACCESS_W {
                grfAccessPermissions: access_permissions,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: sid_bytes.as_ptr() as *mut u16,
                },
            };
            // ③ 合并新 DACL
            let mut new_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
            let hr = SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl);
            if !sd.is_null() {
                LocalFree(sd);
            }
            if hr != 0 {
                return Err(format!("SetEntriesInAclW hr=0x{hr:x}"));
            }
            // ④ 应用
            let hr = SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_dacl,
                std::ptr::null_mut(),
            );
            if !new_dacl.is_null() {
                LocalFree(new_dacl as *mut core::ffi::c_void);
            }
            if hr != 0 {
                return Err(format!("SetNamedSecurityInfoW hr=0x{hr:x}"));
            }
            Ok(())
        }
    }

    /// ACL 读授权:给 AppContainer SID 授予 path 的 GENERIC_READ|EXECUTE
    /// (目录继承)。策略层 `plan.read_grants` 的落地。
    pub fn grant_read_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        grant_acl_mask(path, sid_bytes, GENERIC_READ | GENERIC_EXECUTE)
    }

    /// ACL 写授权:给 AppContainer SID 授予 path 的 GENERIC_READ|WRITE|EXECUTE
    /// (目录继承)。策略层 `plan.write_grants` 的落地。
    pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        grant_acl_mask(
            path,
            sid_bytes,
            GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE,
        )
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn alloc_heap(size: usize) -> *mut core::ffi::c_void {
        // edition 2024:unsafe fn 体内的 FFI 调用仍需显式 unsafe 块。
        unsafe {
            let heap = GetProcessHeap();
            HeapAlloc(heap, HEAP_ZERO_MEMORY, size)
        }
    }

    unsafe fn free_heap(ptr: *mut core::ffi::c_void) {
        unsafe {
            let heap = GetProcessHeap();
            HeapFree(heap, 0, ptr);
        }
    }
}

/// 非 Windows stub:策略层可跨平台测试,FFI 不可用。
#[cfg(not(windows))]
mod imp {
    use super::{KillPlan, SpawnError, Spawned, WindowsSandboxPlan};

    pub fn spawn(
        _plan: &WindowsSandboxPlan,
        _command: &str,
        _args: &[String],
    ) -> Result<Spawned, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn spawn_with_stdio(
        _plan: &WindowsSandboxPlan,
        _command: &str,
        _args: &[String],
        _cwd: Option<&std::path::Path>,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn wait_child(_child: &mut super::WindowsSandboxedChild) -> Result<u32, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn kill_child(_child: &mut super::WindowsSandboxedChild) -> bool {
        false
    }

    pub fn kill_tree(_plan: &KillPlan) -> bool {
        false
    }

    pub fn enumerate(_root: u32) -> Vec<(u32, u32)> {
        Vec::new()
    }

    /// 非 Windows:ACL 授权不可用。
    pub fn grant_read_acl(_path: &str, _sid: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    /// 非 Windows:ACL 写授权不可用。
    pub fn grant_write_acl(_path: &str, _sid: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    /// 非 Windows stub:SID 表是纯逻辑,跨平台可测(与 Windows imp 同表)。
    /// 仅测试消费(host 平台无 FFI 调用方),故 allow dead_code。
    #[allow(dead_code)]
    pub fn static_capability_sid(
        cap: &super::super::windows::AppContainerCapability,
    ) -> Option<&'static str> {
        use super::super::windows::AppContainerCapability as C;
        match cap {
            C::InternetClient => Some("S-1-15-3-1"),
            C::PrivateNetworkClientServer => Some("S-1-15-3-3"),
            C::DocumentsLibrary => Some("S-1-15-3-4"),
            C::WorkspaceReadWrite => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::windows::{AppContainerCapability, WindowsSandbox, WindowsSandboxConfig};
    // JobLimits 仅被 `#[cfg(not(windows))]` 用例使用;Windows 编译该
    // 导入为 unused(-D warnings 拒收),按平台门控分开导入。
    #[cfg(not(windows))]
    use super::super::windows::JobLimits;
    use super::*;
    use std::collections::BTreeMap;
    // 真机集成测试直接调 Win32 API:CloseHandle 只在本模块的 `imp` 里导入,
    // `use super::*` 取不到子模块的导入项,须显式引入(仅 Windows)。
    #[cfg(windows)]
    use windows_sys::Win32::Foundation::CloseHandle;

    fn plan() -> WindowsSandboxPlan {
        WindowsSandbox::new(WindowsSandboxConfig::default()).plan()
    }

    #[test]
    fn build_command_line_plain_args() {
        assert_eq!(build_command_line("cmd", &[]), "cmd");
        assert_eq!(
            build_command_line("cmd", &["a".into(), "b".into()]),
            "cmd a b"
        );
    }

    #[test]
    fn build_command_line_quotes_spaces() {
        assert_eq!(
            build_command_line("cmd", &["hello world".into()]),
            "cmd \"hello world\""
        );
    }

    #[test]
    fn build_command_line_escapes_inner_quotes() {
        assert_eq!(
            build_command_line("cmd", &["say \"hi\"".into()]),
            "cmd \"say \\\"hi\\\"\""
        );
    }

    #[test]
    fn build_command_line_no_quotes_without_whitespace() {
        // 无空白/tab/引号的参数不加引号(Windows 引用规则);反斜杠
        // 只在**引号内**的结尾才需翻倍,未引用形态原样保留。
        assert_eq!(
            build_command_line("cmd", &["C:\\dir\\".into()]),
            "cmd C:\\dir\\"
        );
        // 含空白 → 引用 + 结尾反斜杠翻倍(防与引号结合成转义)。
        assert_eq!(
            build_command_line("cmd", &["C:\\my dir\\".into()]),
            "cmd \"C:\\my dir\\\\\""
        );
    }

    #[test]
    fn env_block_shape() {
        let mut env = BTreeMap::new();
        env.insert("B".to_string(), "2".to_string());
        env.insert("A".to_string(), "1".to_string());
        let block = build_env_block(&env);
        // UTF-16 lossy:A=1 NUL B=2 NUL NUL(双 NUL 结尾)
        let text: String = String::from_utf16_lossy(&block);
        assert_eq!(text, "A=1\u{0}B=2\u{0}\u{0}");
    }

    #[test]
    fn env_block_empty() {
        let block = build_env_block(&BTreeMap::new());
        assert_eq!(block, vec![0, 0]);
    }

    #[test]
    fn env_block_value_with_equals() {
        let mut env = BTreeMap::new();
        env.insert("K".to_string(), "v=1".to_string());
        let text = String::from_utf16_lossy(&build_env_block(&env));
        assert_eq!(text, "K=v=1\u{0}\u{0}", "值中的 = 不拆分");
    }

    #[test]
    fn spawn_rejects_empty_command() {
        let err = spawn_sandboxed(&plan(), "  ", &[]).unwrap_err();
        assert_eq!(err, SpawnError::EmptyCommand);
    }

    #[cfg(not(windows))]
    #[test]
    fn spawn_unsupported_on_non_windows() {
        let err = spawn_sandboxed(&plan(), "cmd", &[]).unwrap_err();
        assert_eq!(err, SpawnError::Unsupported);
        let stdio_err = spawn_sandboxed_with_stdio(&plan(), "cmd", &[], None).unwrap_err();
        assert_eq!(stdio_err, SpawnError::Unsupported);
        assert!(!kill_tree(&KillPlan::build(1, &[])));
        assert!(enumerate_process_tree(1).is_empty());
        assert!(grant_read_acl("x", &[1]).is_err());
        assert!(grant_write_acl("x", &[1]).is_err());
    }

    #[test]
    fn creation_flags_include_extended_startupinfo_when_attr_list_present() {
        let plain = compute_creation_flags(false);
        let ext = compute_creation_flags(true);
        // EXTENDED_STARTUPINFO_PRESENT (0x0008_0000) + CREATE_SUSPENDED (0x4) + CREATE_UNICODE_ENVIRONMENT (0x400)
        assert_eq!(plain, 0x0000_0404);
        assert_eq!(ext, 0x0008_0404);
        assert_ne!(ext & 0x0008_0000, 0);
        assert_eq!(plain & 0x0008_0000, 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn plan_carries_capabilities_into_spawn_path() {
        // 策略层 → spawn 入口的形状契约:capabilities 经 plan 传入,
        // Windows 侧据此创建 AppContainer(此处仅验证跨平台字段通路)。
        let p = plan();
        assert!(!p.capabilities.is_empty());
        assert!(
            p.capabilities
                .contains(&AppContainerCapability::WorkspaceReadWrite)
        );
        let _ = JobLimits::default();
    }

    #[test]
    fn static_capability_sid_table_matches_docs() {
        // 已知静态 capability SID(微软文档)—— 表值写错会让 token 缺
        // capability,网络类工具静默失效。锁死字面量。
        let caps = [
            (AppContainerCapability::InternetClient, "S-1-15-3-1"),
            (
                AppContainerCapability::PrivateNetworkClientServer,
                "S-1-15-3-3",
            ),
            (AppContainerCapability::DocumentsLibrary, "S-1-15-3-4"),
        ];
        for (cap, expected) in caps {
            assert_eq!(imp::static_capability_sid(&cap), Some(expected));
        }
        // 自定义 capability 无静态 SID(文件访问走 ACL)。
        assert_eq!(
            imp::static_capability_sid(&AppContainerCapability::WorkspaceReadWrite),
            None
        );
    }

    // ── Windows 真机集成测试(仅 Windows 且显式 --ignored 跑)──────────
    //
    // 运行:`cargo test -p sandbox --target x86_64-pc-windows-msvc -- --ignored`
    // 验证真实 Win32 行为:job 创建、挂起态 assign、树枚举、ACL 授权。
    // 标注 #[ignore] —— 非 Windows 开发机与默认 CI 不跑。

    /// 真实 spawn:notepad.exe 在 Job Object 里跑起来再杀掉。
    /// 验证:CreateProcessW / assign / kill 全链路。
    #[cfg(windows)]
    #[test]
    #[ignore = "Windows 真机集成测试:--ignored 显式运行"]
    fn real_spawn_and_kill_in_job() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        let mut plan = plan();
        plan.job.memory_limit_mb = Some(256);
        let spawned = spawn_sandboxed(&plan, "cmd.exe", &["/c".into(), "echo ok".into()])
            .expect("真实 spawn 应成功");
        assert!(spawned.assigned_to_job, "子进程应已加入 Job Object");
        assert!(spawned.pid > 0);

        // 树枚举应能找到该进程。
        let tree = enumerate_process_tree(spawned.pid);
        assert!(
            tree.iter().any(|(pid, _)| *pid == spawned.pid),
            "树枚举应含刚 spawn 的进程"
        );

        // 击杀并确认退出。
        assert!(kill_tree(&KillPlan::build(spawned.pid, &[])));
        // 等待进程退出(经 OpenProcess 轮询退出码,简化验证)。
        unsafe {
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};
            let h = OpenProcess(PROCESS_QUERY_INFORMATION, 0, spawned.pid);
            if !h.is_null() {
                let mut code = 0u32;
                for _ in 0..50 {
                    if WaitForSingleObject(h, 100) == WAIT_OBJECT_0 {
                        GetExitCodeProcess(h, &mut code);
                        break;
                    }
                }
                CloseHandle(h);
            }
        }
    }

    /// 真实 AppContainer:profile 创建 + 容器 SID 派生。
    #[cfg(windows)]
    #[test]
    #[ignore = "Windows 真机集成测试:--ignored 显式运行"]
    fn real_appcontainer_profile_lifecycle() {
        use super::imp;
        // 建带静态 capability 的 profile。
        let caps = vec![
            AppContainerCapability::InternetClient,
            AppContainerCapability::PrivateNetworkClientServer,
        ];
        let sid = imp::create_appcontainer_profile(&caps).expect("profile 创建应成功");
        assert!(!sid.is_empty(), "容器 SID 应非空");
        // 幂等:同名重建不报错。
        let sid2 = imp::create_appcontainer_profile(&caps).expect("重建应幂等");
        assert_eq!(sid, sid2, "同 capability 集合应派生同一容器 SID");
    }

    /// 真实 ACL:给 %TEMP% 下新建目录授予读授权。
    #[cfg(windows)]
    #[test]
    #[ignore = "Windows 真机集成测试:--ignored 显式运行"]
    fn real_grant_read_acl() {
        use super::imp;
        let dir = std::env::temp_dir().join(format!("zhuye_acl_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录");
        // 先建一个空 profile 拿容器 SID。
        let sid = imp::create_appcontainer_profile(&[]).expect("profile");
        let result = imp::grant_read_acl(dir.to_str().expect("utf8"), &sid);
        std::fs::remove_dir_all(&dir).ok();
        assert!(result.is_ok(), "ACL 授权应成功:{result:?}");
    }

    /// 真实 env 注入:子进程读到的环境变量来自脱敏后的块(而非继承)。
    /// 验证 env block 传递路径(当前 spawn 传 NULL 继承,本测试在启用
    /// env 注入后应转绿——现标注为待启用状态的活文档)。
    #[cfg(windows)]
    #[test]
    #[ignore = "待 env 注入启用后转绿:--ignored 显式运行"]
    fn real_spawn_env_injection() {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};
        let mut plan = plan();
        plan.job.memory_limit_mb = Some(128);
        // spawn_sandboxed 当前对 env 传 NULL(继承)——本测试作为启用
        // 注入后的验收标准保留。
        let spawned =
            spawn_sandboxed(&plan, "cmd.exe", &["/c".into(), "exit".into()]).expect("spawn");
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_INFORMATION, 0, spawned.pid);
            assert!(!h.is_null());
            CloseHandle(h);
        }
    }

    /// 真实 stdio + RAII 句柄 spawn（Windows 真机集成测试）：
    /// 验证 `EXTENDED_STARTUPINFO_PRESENT`、`lpCurrentDirectory`、stdout/stderr 管道与 Job 回收。
    #[cfg(windows)]
    #[test]
    #[ignore = "Windows 真机集成测试:--ignored 显式运行"]
    fn real_spawn_with_stdio_and_cwd() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("zhuye_win_stdio_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let mut p = plan();
        p.job.active_process_limit = Some(4);
        let mut child = spawn_sandboxed_with_stdio(
            &p,
            "cmd.exe",
            &["/c".into(), "echo zhuye_ok".into()],
            Some(&dir),
        )
        .expect("带 stdio 管道的沙箱 spawn 应成功");
        let exit_code = child.wait().expect("等待子进程结束");
        assert_eq!(exit_code, 0);
        let mut out = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            stdout.read_to_string(&mut out).expect("读取子进程 stdout");
        }
        assert!(out.contains("zhuye_ok"), "stdout={out}");
        drop(child);
        std::fs::remove_dir_all(&dir).ok();
    }
}
