//! `sandbox` — OS 沙箱扩展。
//!
//! v1.2 P0-1:`os_sandbox` 从 stub 升级为真实沙箱(macOS Seatbelt +
//! Linux Landlock)。
//! v1.9 S2:`untrusted` 不可信来源强制隔离闸门 —— 模型/流程写的
//! 命令永不因全局沙箱开关关闭而裸跑。

pub mod backend;
pub mod egress_proxy;
pub mod ip_safety;
pub mod os_sandbox;
pub mod untrusted;

pub use backend::{
    LandlockBackend, PassthroughBackend, SandboxBackend, SandboxLaunch, SeatbeltBackend,
    WindowsBackend, default_shell_command, prepare_sandboxed_shell, resolve_backend,
};
#[cfg(unix)]
pub use backend::{unix_harden_pre_exec, unix_kill_process_group, unix_setpgid_pre_exec};
pub use egress_proxy::{
    CredentialBrokerRule, EgressProxyConfig, EgressProxyHandle, EgressProxyStats,
    is_dangerous_spawn_env_key, is_sensitive_env_key,
};
pub use ip_safety::{
    is_blocked_host, is_blocked_hostname, is_blocked_ip, is_blocked_v4, is_blocked_v6,
    is_metadata_or_link_local_ip, parse_ip_literal,
};

pub use os_sandbox::{
    DEFAULT_PROTECTED_ENTRIES, FULL_ACCESS_ENV_WHITELIST, GitProtectionSnapshot,
    NetworkEnforcementVerdict, OsSandbox, OsSandboxStatus, OsSandboxStubStatus,
    PROTECTED_ZHUYE_CHILDREN, PathProtection, PathProtectionVerdict, SENSITIVE_READ_SUFFIXES,
    candidate_homes, collect_full_access_env, detect_backend, probe_landlock_exec,
};
pub use untrusted::{CommandOrigin, GateDecision, UntrustedGate};

/// F25:CoW 隔离后端(平台选择 + 差异契约 + 合回策略)。
#[cfg(feature = "experimental")]
pub mod cow;
/// F23:网络出口管控(域名白名单 / 默认全禁 / 子域匹配)。
pub mod egress;
/// F24:Windows 沙箱策略层(AppContainer / Job Object / ACL / 进程树)。
pub mod windows;
/// F24:Windows 句柄式 ACL 加固执行层。
pub mod windows_acl;
/// F24:Windows FFI 执行层(spawn / job / kill / ACL 的 Win32 落地;
/// 非 Windows 提供_UNSUPPORTED stub,调用方回退平台原生后端)。
pub mod windows_ffi;
#[cfg(feature = "experimental")]
pub use cow::{
    ChangeKind, ChangeSet, CowBackend, CowWorkspace, FileChange, MergeStrategy, diff_hashes,
};
pub use egress::{EgressDecision, EgressPolicy, host_of};
pub use windows::{
    AppContainerCapability, JobLimits, KillPlan, WindowsSandbox, WindowsSandboxConfig,
    WindowsSandboxError, WindowsSandboxPlan, appcontainer_profile_name_for,
    canonical_windows_path_key,
};
pub use windows_ffi::{
    SpawnError, Spawned, build_cmd_script_command_line, build_command_line, build_env_block,
    decode_output_bytes, enumerate_process_tree, kill_tree, merge_sandbox_env, spawn_sandboxed,
    spawn_sandboxed_cmd_with_stdio, spawn_sandboxed_with_stdio,
};
