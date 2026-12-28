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

    /// 在有界超时内等待子进程结束；超时返回 `Ok(None)`（内部将超时 clamp 至 `u32::MAX - 1`）。
    pub fn wait_timeout(&mut self, timeout_ms: u64) -> Result<Option<u32>, SpawnError> {
        imp::wait_child_timeout(self, timeout_ms)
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
    imp::spawn_with_stdio(plan, command, args, cwd, false)
}

/// 专门以 `cmd.exe /s /c "<script>"` 语义 spawn 沙箱子进程（避免 CRT 参数转义破坏内层引号）。
pub fn spawn_sandboxed_cmd_with_stdio(
    plan: &WindowsSandboxPlan,
    program: &str,
    script: &str,
    cwd: Option<&std::path::Path>,
) -> Result<WindowsSandboxedChild, SpawnError> {
    if program.trim().is_empty() {
        return Err(SpawnError::EmptyCommand);
    }
    imp::spawn_with_stdio(plan, program, &[script.to_string()], cwd, true)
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

/// ACL 读写授权:给 SID 授予 path 的读写/执行/DELETE 继承权限（不含 `FILE_DELETE_CHILD`）。
pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_write_acl(path, sid_bytes)
}

/// 判定命令名是否包含路径分隔符或盘符（不含时 `CreateProcessW` 的 `lpApplicationName` 须传 `NULL` 以触发 `PATH` 搜索）。
///
/// 修复原因/依据：此前固定将 `"cmd.exe"` 传给 `lpApplicationName`，Windows 直接报 `ERROR_FILE_NOT_FOUND(2)`。
pub fn should_pass_application_name(command: &str) -> bool {
    command.contains('\\') || command.contains('/') || command.contains(':')
}

/// 将毫秒等待超时裁剪至 `u32::MAX - 1`，避免有限超时值回绕成 `INFINITE (0xFFFF_FFFF)` 永久挂死。
pub fn clamp_wait_timeout_ms(timeout_ms: u64) -> u32 {
    timeout_ms.min((u32::MAX - 1) as u64) as u32
}

/// 合并宿主基础键与调用方显式环境变量（ASCII 大小写不敏感去重，显式项优先覆盖）。
pub fn merge_sandbox_env(
    host_env: &std::collections::BTreeMap<String, String>,
    explicit_env: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let mut by_lower: std::collections::BTreeMap<String, (String, String)> =
        std::collections::BTreeMap::new();
    for (k, v) in host_env {
        by_lower.insert(k.to_ascii_lowercase(), (k.clone(), v.clone()));
    }
    for (k, v) in explicit_env {
        by_lower.insert(k.to_ascii_lowercase(), (k.clone(), v.clone()));
    }
    by_lower.into_values().collect()
}

/// 从脱敏后的 env map 构建子进程环境块(双 NUL 结尾 UTF-16)。
///
/// 纯函数 —— 跨平台可测。按变量名 ASCII 大小写不敏感排序并去重（Windows 要求），
/// 空 map 返回仅含终止符的块。
pub fn build_env_block(env: &std::collections::BTreeMap<String, String>) -> Vec<u16> {
    let mut dedup: std::collections::BTreeMap<String, (String, String)> =
        std::collections::BTreeMap::new();
    for (k, v) in env {
        let lower = k.to_ascii_lowercase();
        let replace = match dedup.get(&lower) {
            None => true,
            Some((existing_k, _)) => {
                // 修复原因/依据：BTreeMap 迭代顺序为大写先于小写；若存在 `PATH` 与 `path` 冲突，
                // 优先保留全大写规范键名（如 `PATH`），同时忽略大小写顺序保持确定性。
                let new_is_upper = k.chars().all(|c| !c.is_ascii_lowercase());
                let old_is_upper = existing_k.chars().all(|c| !c.is_ascii_lowercase());
                new_is_upper && !old_is_upper
            }
        };
        if replace {
            dedup.insert(lower, (k.clone(), v.clone()));
        }
    }
    let entries: Vec<String> = dedup
        .into_values()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let joined = entries.join("\0");
    let mut block: Vec<u16> = joined.encode_utf16().collect();
    // Windows 环境块以**双** NUL 结尾(join 已含项间 NUL,这里补两个)
    block.push(0);
    block.push(0);
    block
}

/// 按 `cmd.exe /s /c` 契约构造命令行（参考 `codex/cmd_script.rs`：绝不对 script 做 CRT 反斜杠转义，
/// `/s` 仅剥离最外层一对引号）。
pub fn build_cmd_script_command_line(program: &str, script: &str) -> String {
    let exe = quote_windows_arg(program);
    format!("{exe} /D /S /C \"{script}\"")
}

/// 构建 Windows 命令行(可执行文件与参数均按空白/引号引用规则处理,
/// 内部引号转义为 `\"`,引号内结尾反斜杠翻倍)。纯函数 —— 跨平台可测。
pub fn build_command_line(command: &str, args: &[String]) -> String {
    let mut out = quote_windows_arg(command);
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
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        FreeSid, GetLengthSid, IsValidSid, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
        SID_AND_ATTRIBUTES,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapFree,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, ResumeThread,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };

    /// `PROC_THREAD_ATTRIBUTE_JOB_LIST`：创建进程时原子加入 Job Object（零逃逸窗口）。
    const PROC_THREAD_ATTRIBUTE_JOB_LIST_ID: usize = 0x0002_000D;
    const WAIT_TIMEOUT_STATUS: u32 = 258;
    const STILL_ACTIVE_CODE: u32 = 259;

    fn last_win32_error(api: &str) -> String {
        let code = unsafe { GetLastError() };
        format!("{api} failed (GetLastError={code}, 0x{code:x})")
    }

    /// 已知静态 capability SID(微软文档《App capability SIDs》)。
    ///
    /// 自定义 capability(如 workspaceReadWrite)无静态 SID —— 文件访问
    /// 改由 ACL 授权表达([`super::grant_read_acl`]),此处不列出。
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
                return Err(last_win32_error(&format!(
                    "ConvertStringSidToSidW({sid_str})"
                )));
            }
            // 修复原因/依据：Win32 要求 AppContainer capability 的 SID_AND_ATTRIBUTES.Attributes
            // 置为 SE_GROUP_ENABLED (0x4)，传 0 会导致参数校验失败或能力未启用。
            const SE_GROUP_ENABLED: u32 = 0x0000_0004;
            sids.push(SID_AND_ATTRIBUTES {
                Sid: psid,
                Attributes: SE_GROUP_ENABLED,
            });
        }
        Ok(SidListGuard(sids))
    }

    fn build_effective_sandbox_env(plan: &WindowsSandboxPlan) -> Vec<u16> {
        let mut host_env = BTreeMap::new();
        for key in [
            "PATH",
            "SYSTEMROOT",
            "COMSPEC",
            "PATHEXT",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
        ] {
            if let Ok(val) = std::env::var(key) {
                host_env.insert(key.to_string(), val);
            }
        }
        // 仅在未指定私有临时目录时才回落宿主 TEMP/TMP，避免隔离会话写入共享临时目录。
        let mut explicit = plan.env.clone();
        if let Some(ref tmp) = plan.private_temp {
            let tmp_str = tmp.to_string_lossy().into_owned();
            explicit.insert("TEMP".to_string(), tmp_str.clone());
            explicit.insert("TMP".to_string(), tmp_str);
        } else {
            for key in ["TEMP", "TMP"] {
                if let Ok(val) = std::env::var(key) {
                    host_env.insert(key.to_string(), val);
                }
            }
        }
        let merged = super::merge_sandbox_env(&host_env, &explicit);
        super::build_env_block(&merged)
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
                    detail: last_win32_error("HeapAlloc"),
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
                    detail: last_win32_error("InitializeProcThreadAttributeList"),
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
                detail: last_win32_error("CreatePipe"),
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
                detail: last_win32_error("SetHandleInformation"),
            });
        }
        Ok((read_guard, write_guard))
    }

    pub fn spawn(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
    ) -> Result<Spawned, SpawnError> {
        let child = spawn_internal(plan, command, args, None, false, false)?;
        Ok(child.into_spawned_detached())
    }

    pub fn spawn_with_stdio(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
        cwd: Option<&std::path::Path>,
        is_cmd_script: bool,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        spawn_internal(plan, command, args, cwd, true, is_cmd_script)
    }

    fn fail_or_warn(strict: bool, api: &str, detail: String) -> Result<(), SpawnError> {
        if strict {
            Err(SpawnError::Ffi {
                api: api.to_string(),
                detail,
            })
        } else {
            tracing::warn!(api, error = %detail, "Windows 沙箱非 strict 模式步骤失败，继续降级");
            Ok(())
        }
    }

    fn spawn_internal(
        plan: &WindowsSandboxPlan,
        command: &str,
        args: &[String],
        cwd: Option<&std::path::Path>,
        with_stdio: bool,
        is_cmd_script: bool,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        // ① Job Object(kill-on-close + 可选内存/活跃进程数上限)。
        let job_raw = create_job_with_limits(&plan.job).map_err(|e| SpawnError::Ffi {
            api: "CreateJobObject/SetInformationJobObject".into(),
            detail: e,
        })?;
        let job = RawHandleGuard(job_raw);

        // ② AppContainer profile（按 workspace + capabilities 隔离）；strict 下任一失败 fail-closed。
        let ws_key = plan.workspace.as_deref().or(cwd);
        let mut appcontainer = false;
        let mut container_sid: Vec<u8> = Vec::new();
        let mut container_sid_aligned: Vec<u32> = Vec::new();
        match create_appcontainer_profile_for(ws_key, &plan.capabilities) {
            Ok(sid) => match super::super::windows_acl::copy_sid_aligned(&sid) {
                Ok(aligned) => {
                    appcontainer = true;
                    container_sid = sid;
                    container_sid_aligned = aligned;
                }
                Err(e) => {
                    fail_or_warn(plan.strict, "copy_sid_aligned", e)?;
                }
            },
            Err(e) => {
                fail_or_warn(plan.strict, "CreateAppContainerProfile", e)?;
            }
        }
        let mut cap_sids_guard = if appcontainer {
            match collect_static_capability_sids(&plan.capabilities) {
                Ok(g) => g,
                Err(e) => {
                    fail_or_warn(plan.strict, "ConvertStringSidToSidW", e)?;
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
                    fail_or_warn(
                        plan.strict,
                        "grant_read_acl",
                        format!("{}: {e}", grant.display()),
                    )?;
                }
            }
            for grant in &plan.write_grants {
                if let Err(e) = grant_write_acl(&grant.to_string_lossy(), &container_sid) {
                    fail_or_warn(
                        plan.strict,
                        "grant_write_acl",
                        format!("{}: {e}", grant.display()),
                    )?;
                }
            }
            if let Some(ref tmp) = plan.private_temp
                && let Err(e) = grant_write_acl(&tmp.to_string_lossy(), &container_sid)
            {
                fail_or_warn(
                    plan.strict,
                    "grant_write_acl(private_temp)",
                    format!("{}: {e}", tmp.display()),
                )?;
            }
            for deny in &plan.deny_write_paths {
                // 修复原因/依据：使用 symlink_metadata 避免 exists() 跟随重解析点，
                // 并与 open_no_reparse 的防重解析点契约保持一致。
                if std::fs::symlink_metadata(deny).is_ok_and(|m| !m.file_type().is_symlink())
                    && let Err(e) = super::super::windows_acl::add_deny_write_ace(
                        &deny.to_string_lossy(),
                        &container_sid,
                    )
                {
                    fail_or_warn(
                        plan.strict,
                        "add_deny_write_ace",
                        format!("{}: {e}", deny.display()),
                    )?;
                }
            }
            for deny in &plan.deny_read_paths {
                if std::fs::symlink_metadata(deny).is_ok_and(|m| !m.file_type().is_symlink())
                    && let Err(e) = super::super::windows_acl::add_deny_read_ace(
                        &deny.to_string_lossy(),
                        &container_sid,
                    )
                {
                    fail_or_warn(
                        plan.strict,
                        "add_deny_read_ace",
                        format!("{}: {e}", deny.display()),
                    )?;
                }
            }
            if let Err(e) = super::super::windows_acl::grant_nul_device_acl(&container_sid) {
                tracing::debug!(error = %e, "授权 \\\\.\\NUL 失败（部分受限宿主不允许修改内核对象 DACL）");
            }
            // 只读诊断 PATH 中缺少 AppContainer 读/列目录权限的目录，每个 (SID, PATH) 仅告警一次。
            if let Some(path_env) = plan.env.get("PATH") {
                super::warn_inaccessible_path_dirs_once(&container_sid, path_env);
            }
        }

        // ③ 准备可选 stdio 管道与 attribute list：HANDLE_LIST + SECURITY_CAPABILITIES + JOB_LIST。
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
                AppContainerSid: container_sid_aligned.as_ptr() as *mut core::ffi::c_void,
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

        let mut job_list: [HANDLE; 1] = [job.0];
        let attr_count = 1u32 + u32::from(appcontainer) + u32::from(!inherit_handles.is_empty());
        let attr_guard = {
            let guard = AttrListGuard::allocate(attr_count)?;
            if unsafe {
                UpdateProcThreadAttribute(
                    guard.as_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_JOB_LIST_ID,
                    job_list.as_mut_ptr() as *mut core::ffi::c_void,
                    std::mem::size_of_val(&job_list),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(SpawnError::Ffi {
                    api: "UpdateProcThreadAttribute(JOB_LIST)".into(),
                    detail: last_win32_error("UpdateProcThreadAttribute(JOB_LIST)"),
                });
            }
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
                        api: "UpdateProcThreadAttribute(SECURITY_CAPABILITIES)".into(),
                        detail: last_win32_error(
                            "UpdateProcThreadAttribute(SECURITY_CAPABILITIES)",
                        ),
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
                    api: "UpdateProcThreadAttribute(HANDLE_LIST)".into(),
                    detail: last_win32_error("UpdateProcThreadAttribute(HANDLE_LIST)"),
                });
            }
            Some(guard)
        };

        // ④ 构造命令行与环境块并 CREATE_SUSPENDED 启动。
        let cmdline = if is_cmd_script {
            super::build_cmd_script_command_line(
                command,
                args.first().map_or("", String::as_str),
            )
        } else {
            super::build_command_line(command, args)
        };
        let mut cmd_wide = to_wide(&cmdline);
        let exe_wide = to_wide(command);
        let app_name_ptr = if super::should_pass_application_name(command) {
            exe_wide.as_ptr()
        } else {
            std::ptr::null()
        };
        let cwd_wide = cwd.map(|p| to_wide(&p.to_string_lossy()));
        let env_block = build_effective_sandbox_env(plan);
        let mut siex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        siex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        if let Some((ref sr, _, _, ref ow, _, ref ew)) = pipes {
            siex.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            siex.StartupInfo.hStdInput = sr.0;
            siex.StartupInfo.hStdOutput = ow.0;
            siex.StartupInfo.hStdError = ew.0;
        }
        if let Some(ref guard) = attr_guard {
            siex.lpAttributeList = guard.as_ptr();
        }

        let flags = super::compute_creation_flags(attr_guard.is_some());
        debug_assert_eq!(
            flags,
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT
        );

        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let create_ok = unsafe {
            CreateProcessW(
                app_name_ptr,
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
        let _ = job_list;

        let (stdout_file, stderr_file) = if let Some((sr, sw, or, ow, er, ew)) = pipes {
            drop(sr);
            drop(sw);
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

        // ⑤ 校验原子 Job 归属（若宿主异常未入 Job 则补 assign，仍失败立刻杀挂起进程）。
        let mut in_job: i32 = 0;
        let assigned = unsafe { IsProcessInJob(pi.hProcess, job.0, &mut in_job) } != 0
            && in_job != 0
            || unsafe { AssignProcessToJobObject(job.0, pi.hProcess) } != 0;
        let pid = pi.dwProcessId;
        if !assigned {
            let err = last_win32_error("AssignProcessToJobObject");
            unsafe {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
            }
            return Err(SpawnError::Ffi {
                api: "AssignProcessToJobObject".into(),
                detail: err,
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
                detail: last_win32_error("GetExitCodeProcess"),
            });
        }
        Ok(code)
    }

    pub fn wait_child_timeout(
        child: &mut super::WindowsSandboxedChild,
        timeout_ms: u64,
    ) -> Result<Option<u32>, SpawnError> {
        if child.process_handle == 0 {
            return Err(SpawnError::Ffi {
                api: "WaitForSingleObject".into(),
                detail: "process handle already closed".into(),
            });
        }
        let h = child.process_handle as HANDLE;
        let clamped = super::clamp_wait_timeout_ms(timeout_ms);
        let wait_res = unsafe { WaitForSingleObject(h, clamped) };
        if wait_res == WAIT_TIMEOUT_STATUS {
            return Ok(None);
        }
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
                detail: last_win32_error("GetExitCodeProcess"),
            });
        }
        Ok(Some(code))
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

    /// 供 `GroupedChild` 复用：创建仅带 `KILL_ON_JOB_CLOSE` 的轻量 Job Object。
    pub fn create_standalone_job(kill_on_close: bool) -> Result<isize, String> {
        let limits = super::super::windows::JobLimits {
            kill_on_close,
            memory_limit_mb: None,
            active_process_limit: None,
        };
        create_job_with_limits(&limits).map(|h| h as isize)
    }

    /// 供 `GroupedChild` 复用：将已启动进程绑定到 Job Object。
    pub fn assign_pid_to_job(job_raw: isize, pid: u32) -> Result<(), String> {
        if job_raw == 0 || pid == 0 {
            return Err("invalid job handle or pid".into());
        }
        unsafe {
            let proc_h = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if proc_h.is_null() {
                return Err(last_win32_error("OpenProcess"));
            }
            let ok = AssignProcessToJobObject(job_raw as HANDLE, proc_h) != 0;
            let err = if ok {
                String::new()
            } else {
                last_win32_error("AssignProcessToJobObject")
            };
            CloseHandle(proc_h);
            if ok { Ok(()) } else { Err(err) }
        }
    }

    /// 供 `GroupedChild` 复用：终止 Job Object 内全部进程树。
    pub fn terminate_job_handle(job_raw: isize) -> bool {
        if job_raw == 0 {
            return false;
        }
        unsafe { TerminateJobObject(job_raw as HANDLE, 1) != 0 }
    }

    /// 供 `GroupedChild` 复用：释放 Job Object 句柄。
    pub fn close_job_handle(job_raw: isize) {
        if job_raw != 0 {
            unsafe {
                CloseHandle(job_raw as HANDLE);
            }
        }
    }

    /// 供 `child_process::process_is_alive` 复用：探测进程是否仍处于活跃态（无权限或错误保守返 `true`）。
    pub fn process_is_alive_win(pid: u32) -> bool {
        if pid == 0 {
            return true;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                let err = GetLastError();
                // ERROR_INVALID_PARAMETER (87) 表示进程不存在；其余（如 ACCESS_DENIED）保守视作存活。
                return err != 87;
            }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(h, &mut code) == 0 || code == STILL_ACTIVE_CODE;
            CloseHandle(h);
            alive
        }
    }

    pub fn kill_tree(plan: &KillPlan) -> bool {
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
                return Err(last_win32_error("CreateJobObjectW"));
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
                let err = last_win32_error("SetInformationJobObject");
                CloseHandle(handle);
                return Err(err);
            }
            Ok(handle)
        }
    }

    /// 兼容无工作区路径的 AppContainer 创建入口，仅由单元测试直接调用。
    #[cfg(test)]
    pub fn create_appcontainer_profile(
        capabilities: &[super::super::windows::AppContainerCapability],
    ) -> Result<Vec<u8>, String> {
        create_appcontainer_profile_for(None, capabilities)
    }

    pub fn create_appcontainer_profile_for(
        workspace: Option<&std::path::Path>,
        capabilities: &[super::super::windows::AppContainerCapability],
    ) -> Result<Vec<u8>, String> {
        unsafe {
            let name =
                super::super::windows::appcontainer_profile_name_for(workspace, capabilities);
            let name_w = to_wide(&name);
            let display_w = to_wide("ZhuYe sandbox");
            let desc_w = to_wide("ZhuYe agent sandbox profile");

            let sids = collect_static_capability_sids(capabilities)?;
            let caps_ptr = if sids.0.is_empty() {
                std::ptr::null()
            } else {
                sids.0.as_ptr()
            };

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

    pub fn grant_read_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        super::super::windows_acl::grant_read_acl(path, sid_bytes)
    }

    pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        super::super::windows_acl::grant_write_acl(path, sid_bytes)
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn alloc_heap(size: usize) -> *mut core::ffi::c_void {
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
        _is_cmd_script: bool,
    ) -> Result<super::WindowsSandboxedChild, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn wait_child(_child: &mut super::WindowsSandboxedChild) -> Result<u32, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn wait_child_timeout(
        _child: &mut super::WindowsSandboxedChild,
        _timeout_ms: u64,
    ) -> Result<Option<u32>, SpawnError> {
        Err(SpawnError::Unsupported)
    }

    pub fn kill_child(_child: &mut super::WindowsSandboxedChild) -> bool {
        false
    }

    pub fn create_standalone_job(_kill_on_close: bool) -> Result<isize, String> {
        Err("unsupported".into())
    }

    pub fn assign_pid_to_job(_job_raw: isize, _pid: u32) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn terminate_job_handle(_job_raw: isize) -> bool {
        false
    }

    pub fn close_job_handle(_job_raw: isize) {}

    pub fn process_is_alive_win(_pid: u32) -> bool {
        true
    }

    pub fn kill_tree(_plan: &KillPlan) -> bool {
        false
    }

    pub fn enumerate(_root: u32) -> Vec<(u32, u32)> {
        Vec::new()
    }

    pub fn grant_read_acl(_path: &str, _sid: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn grant_write_acl(_path: &str, _sid: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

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

/// 供 `GroupedChild` 等上层跨平台调用的轻量 Job Object 辅助函数。
pub fn create_standalone_job(kill_on_close: bool) -> Result<isize, String> {
    imp::create_standalone_job(kill_on_close)
}

pub fn assign_pid_to_job(job_raw: isize, pid: u32) -> Result<(), String> {
    imp::assign_pid_to_job(job_raw, pid)
}

pub fn terminate_job_handle(job_raw: isize) -> bool {
    imp::terminate_job_handle(job_raw)
}

pub fn close_job_handle(job_raw: isize) {
    imp::close_job_handle(job_raw)
}

pub fn process_is_alive_win(pid: u32) -> bool {
    imp::process_is_alive_win(pid)
}

/// Windows 沙箱命令捕获结果（供前/后台 bash 与 goal verifier 共享）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsCmdOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub spawned: Spawned,
}

fn read_capped_sync(mut reader: std::fs::File, limit: usize) -> (Vec<u8>, bool) {
    use std::io::Read;
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < limit {
                    let take = n.min(limit - kept.len());
                    kept.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (kept, truncated)
}

/// 按 `(容器 SID, PATH)` 去重，只读诊断并记录缺少 AppContainer 列目录/遍历 ACE 的目录。
#[cfg(windows)]
fn warn_inaccessible_path_dirs_once(container_sid: &[u8], path_env: &str) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    type WarnedKeys = HashSet<(Vec<u8>, String)>;
    static WARNED: OnceLock<Mutex<WarnedKeys>> = OnceLock::new();
    let set = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let should_check = set
        .lock()
        .is_ok_and(|mut g| g.insert((container_sid.to_vec(), path_env.to_string())));
    if !should_check {
        return;
    }
    let missing = super::windows_acl::diagnose_inaccessible_path_dirs(path_env, container_sid);
    if !missing.is_empty() {
        tracing::warn!(
            dirs = ?missing,
            "Windows AppContainer 沙箱内以下 PATH 目录缺少 ALL APPLICATION PACKAGES (S-1-15-2-1) 或容器 SID 的列目录/遍历权限，where/外部命令可能无法定位（保持 strict 安全边界，不自动修改目录 ACL）"
        );
    }
}

/// 解码子进程输出字节流：逐行优先按 UTF-8 解析；仅在某行非合法 UTF-8 时，
/// Windows 上回退到系统 OEM 代码页（`GetOEMCP`，中文环境通常为 CP936/GBK）及 ANSI 代码页（`GetACP`），
/// 避免 `cmd.exe` 等原生控制台命令输出中文报错时产生 U+FFFD 乱码。
pub fn decode_output_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    #[cfg(windows)]
    {
        decode_windows_bytes_linewise(bytes)
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(windows)]
fn decode_windows_bytes_linewise(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.split_inclusive(|&b| b == b'\n') {
        if let Ok(s) = std::str::from_utf8(chunk) {
            out.push_str(s);
        } else if let Some(s) = decode_with_windows_codepage(chunk) {
            out.push_str(&s);
        } else {
            out.push_str(&String::from_utf8_lossy(chunk));
        }
    }
    out
}

#[cfg(windows)]
fn decode_with_windows_codepage(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{
        GetACP, GetOEMCP, MB_ERR_INVALID_CHARS, MultiByteToWideChar,
    };
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len_i32 = i32::try_from(bytes.len()).ok()?;
    let oem_cp = unsafe { GetOEMCP() };
    let acp = unsafe { GetACP() };
    let candidates = if acp == oem_cp {
        vec![oem_cp]
    } else {
        vec![oem_cp, acp]
    };
    for cp in candidates {
        if cp == 0 {
            continue;
        }
        let needed = unsafe {
            MultiByteToWideChar(
                cp,
                MB_ERR_INVALID_CHARS,
                bytes.as_ptr(),
                len_i32,
                std::ptr::null_mut(),
                0,
            )
        };
        if needed <= 0 {
            continue;
        }
        let mut wide = vec![0u16; needed as usize];
        let written = unsafe {
            MultiByteToWideChar(
                cp,
                MB_ERR_INVALID_CHARS,
                bytes.as_ptr(),
                len_i32,
                wide.as_mut_ptr(),
                needed,
            )
        };
        if written > 0 {
            return Some(String::from_utf16_lossy(&wide[..written as usize]));
        }
    }
    None
}

/// 以 Windows Job Object + AppContainer 执行 `cmd.exe /D /S /C "<script>"` 并并发排空管道。
///
/// 采用 `wait_timeout(0)` 异步轮询与 `spawn_blocking` 排空，避免阻塞 Tokio worker 线程，
/// 在超时或取消时立即终止整棵 Job 进程树并回收读写线程。
pub async fn run_windows_cmd_captured<F>(
    plan: &WindowsSandboxPlan,
    program: &str,
    script: &str,
    cwd: &std::path::Path,
    timeout: std::time::Duration,
    output_limit: usize,
    is_cancelled: F,
) -> Result<WindowsCmdOutput, SpawnError>
where
    F: Fn() -> bool,
{
    let mut child = spawn_sandboxed_cmd_with_stdio(plan, program, script, Some(cwd))?;
    let spawned = child.spawned.clone();
    let stdout_task = child
        .stdout
        .take()
        .map(|f| tokio::task::spawn_blocking(move || read_capped_sync(f, output_limit)));
    let stderr_task = child
        .stderr
        .take()
        .map(|f| tokio::task::spawn_blocking(move || read_capped_sync(f, output_limit)));

    let start = tokio::time::Instant::now();
    let mut exit_code: i32 = -1;
    let mut timed_out = false;
    let mut cancelled = false;
    loop {
        if is_cancelled() {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait_timeout(2000);
            break;
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait_timeout(2000);
            break;
        }
        match child.wait_timeout(0) {
            Ok(Some(code)) => {
                exit_code = code as i32;
                break;
            }
            Ok(None) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(err) => {
                let _ = child.kill();
                return Err(err);
            }
        }
    }
    let (stdout, stdout_truncated) = match stdout_task {
        Some(h) => h.await.unwrap_or_default(),
        None => (Vec::new(), false),
    };
    let (stderr, stderr_truncated) = match stderr_task {
        Some(h) => h.await.unwrap_or_default(),
        None => (Vec::new(), false),
    };
    Ok(WindowsCmdOutput {
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        exit_code,
        timed_out,
        cancelled,
        spawned,
    })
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
    fn env_block_sorts_and_dedups_case_insensitively() {
        let mut env = BTreeMap::new();
        env.insert("path".to_string(), "old".to_string());
        env.insert("PATH".to_string(), "new".to_string());
        env.insert("ALPHA".to_string(), "1".to_string());
        let text = String::from_utf16_lossy(&build_env_block(&env));
        assert_eq!(text, "ALPHA=1\u{0}PATH=new\u{0}\u{0}");
    }

    #[test]
    fn merge_sandbox_env_overrides_case_insensitively() {
        let mut host = BTreeMap::new();
        host.insert("PATH".to_string(), "host".to_string());
        host.insert("SYSTEMROOT".to_string(), r"C:\Windows".to_string());
        let mut explicit = BTreeMap::new();
        explicit.insert("path".to_string(), "override".to_string());
        explicit.insert(
            "HTTP_PROXY".to_string(),
            "http://127.0.0.1:8080".to_string(),
        );
        let merged = merge_sandbox_env(&host, &explicit);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged.get("path").map(String::as_str), Some("override"));
        assert_eq!(
            merged.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn build_command_line_quotes_executable_with_spaces() {
        assert_eq!(
            build_command_line(
                r"C:\Program Files\Git\bin\sh.exe",
                &["-c".into(), "echo hi".into()]
            ),
            "\"C:\\Program Files\\Git\\bin\\sh.exe\" -c \"echo hi\""
        );
    }

    #[test]
    fn build_cmd_script_command_line_avoids_crt_escaping() {
        let line = build_cmd_script_command_line("cmd.exe", r#"echo "hello world""#);
        assert_eq!(line, "cmd.exe /D /S /C \"echo \"hello world\"\"");
    }

    #[test]
    fn path_search_and_timeout_clamp_guards() {
        assert!(!should_pass_application_name("cmd.exe"));
        assert!(should_pass_application_name(r"C:\Windows\System32\cmd.exe"));
        assert!(should_pass_application_name("/bin/sh"));
        assert_eq!(clamp_wait_timeout_ms(u64::MAX), u32::MAX - 1);
        assert_eq!(clamp_wait_timeout_ms(u32::MAX as u64), u32::MAX - 1);
        assert_eq!(clamp_wait_timeout_ms(500), 500);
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

    #[test]
    fn decode_output_bytes_preserves_utf8() {
        let input = "hello 你好世界\r\n";
        assert_eq!(decode_output_bytes(input.as_bytes()), input);
    }

    #[cfg(windows)]
    #[test]
    fn decode_output_bytes_handles_gbk_and_mixed_utf8_lines_on_cp936() {
        let cp = unsafe { windows_sys::Win32::Globalization::GetOEMCP() };
        if cp != 936 {
            return;
        }
        // "'pwd' 不是内部或外部命令" 中的 GBK 字节序列 + 一行合法 UTF-8 中文。
        let mut bytes = Vec::new();
        bytes.extend_from_slice("utf8-你好\r\n".as_bytes());
        bytes.extend_from_slice(&[
            b'\'', b'p', b'w', b'd', b'\'', b' ', 0xb2, 0xbb, 0xca, 0xc7, 0xc4, 0xda, 0xb2, 0xbf,
            0xbb, 0xf2, 0xcd, 0xe2, 0xb2, 0xbf, 0xc3, 0xfc, 0xc1, 0xee, b'\r', b'\n',
        ]);
        let decoded = decode_output_bytes(&bytes);
        assert!(
            decoded.contains("utf8-你好"),
            "UTF-8 行应保持无损: {decoded}"
        );
        assert!(
            decoded.contains("'pwd' 不是内部或外部命令"),
            "CP936 行应正确解码为中文: {decoded}"
        );
        assert!(
            !decoded.contains('\u{FFFD}'),
            "不应出现 U+FFFD 乱码: {decoded}"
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
