//! Windows 句柄式 ACL 授权、拒绝与撤销模块（F24 加固）。
//!
//! 解决路径级 `GetNamedSecurityInfoW` 的三类核心风险：
//! 1. 符号链接/重解析点（TOCTOU）绕过 → 使用 `CreateFileW(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)`
//!    取句柄后核验 `FILE_ATTRIBUTE_REPARSE_POINT`；
//! 2. 并发改写 DACL 丢失 ACE → 对每个规范化路径哈希建立跨进程排他锁文件（`LockFileEx`）；
//! 3. 授权掩码误配 → 写掩码使用 `FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE`
//!    （刻意不含 `FILE_DELETE_CHILD`，防止父目录绕过 `.git`/`.zhuye` 上的 deny-write）；
//!    拒绝 `FILE_DELETE_CHILD` 时仅使用 `CONTAINER_INHERIT_ACE`（严禁继承到文件，避免破坏 `FullControl`）；
//!    `deny_read` 严禁施用于文件系统根目录，空 DACL 严禁静默覆盖锁死宿主。

use std::path::Path;

/// 允许文件读写与自身删除/原子替换，但刻意排除 `FILE_DELETE_CHILD`（0x40）防绕过子目录 deny-write。
pub const WIN_WRITE_ACCESS_MASK: u32 = 0x0012_0089 | 0x0012_0116 | 0x0012_00A0 | 0x0001_0000; // FILE_GENERIC_READ | WRITE | EXECUTE | DELETE

/// `FILE_DELETE_CHILD` 访问位（禁止加到文件 ACE）。
pub const WIN_FILE_DELETE_CHILD: u32 = 0x0000_0040;

/// 拒绝 `FILE_DELETE_CHILD` 时只能对容器（目录）生效的继承标志。
///
/// 修复原因/依据：`0x40` 属于 `FILE_ALL_ACCESS`，若携带 `OBJECT_INHERIT_ACE` 落到文件上，
/// 会导致宿主与管理员以 `FullControl` 打开文件时全部失败。
pub const fn deny_delete_child_inheritance_flags() -> u32 {
    // CONTAINER_INHERIT_ACE = 0x02
    0x02
}

/// 判定字符串是否代表 Windows / POSIX 文件系统根目录（严禁施加 `deny_read` 锁死系统）。
pub fn is_windows_filesystem_root(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return true;
    }
    // 归一化分隔符并折叠重复斜杠，避免 `C:\\\\`、`///`、`\\\\.\\C:\\`、`\\\\server\\share` 绕过检查。
    let unified: String = trimmed.replace('\\', "/");
    if let Some(rest) = unified.strip_prefix("//") {
        // UNC 共享根（`//server/share`）或设备/卷根（`//./C:/`、`//?/Volume{...}/`）
        let trimmed_rest = rest.trim_matches('/');
        if trimmed_rest.is_empty() {
            return true;
        }
        let parts: Vec<&str> = trimmed_rest.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() <= 2 && !matches!(parts.first(), Some(&"." | &"?")) {
            return true;
        }
        if matches!(parts.first(), Some(&"." | &"?")) && parts.len() <= 2 {
            return true;
        }
    }
    let normalized = crate::windows::canonical_windows_path_key(Path::new(trimmed));
    let collapsed = collapse_slashes(&normalized.replace('\\', "/"));
    let trimmed_end = collapsed.trim_end_matches('/');
    if trimmed_end.is_empty() {
        return true;
    }
    let bytes = trimmed_end.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn collapse_slashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for ch in s.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

/// 校验原始 SID 字节缓冲的基本结构合法性（revision == 1、子授权计数与总长度精确匹配）。
pub fn is_valid_sid_bytes(sid_bytes: &[u8]) -> bool {
    if sid_bytes.len() < 8 || sid_bytes.len() > 68 {
        return false;
    }
    if sid_bytes[0] != 1 {
        return false;
    }
    let sub_auth_count = sid_bytes[1] as usize;
    sid_bytes.len() == 8 + sub_auth_count * 4
}

/// 将 SID 字节复制为 4 字节对齐的 `Vec<u32>`，满足 Win32 `PSID` 对齐契约。
pub fn copy_sid_aligned(sid_bytes: &[u8]) -> Result<Vec<u32>, String> {
    if !is_valid_sid_bytes(sid_bytes) {
        return Err(format!("invalid SID byte layout (len={})", sid_bytes.len()));
    }
    let words = sid_bytes.len() / 4;
    let mut aligned = vec![0u32; words];
    for (idx, chunk) in sid_bytes.as_chunks::<4>().0.iter().enumerate() {
        aligned[idx] = u32::from_ne_bytes(*chunk);
    }
    Ok(aligned)
}

/// 为 SID 授予只读/执行权限（句柄式、防重解析点、跨进程锁）。
pub fn grant_read_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_read_acl(path, sid_bytes)
}

/// 为 SID 授予读写/执行/`DELETE` 权限（不含 `FILE_DELETE_CHILD`）。
pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_write_acl(path, sid_bytes)
}

/// 为 SID 添加显式拒绝写入与删除权限（保护 `.git`/`.agents`/`.aws`/`.zhuye`/`protected_paths`）。
pub fn add_deny_write_ace(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::add_deny_write_ace(path, sid_bytes)
}

/// 为 SID 添加显式拒绝读取权限（拒绝施用于文件系统根目录）。
pub fn add_deny_read_ace(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    if is_windows_filesystem_root(path) {
        return Err(format!(
            "refusing to add deny_read ACE on root path: {path}"
        ));
    }
    imp::add_deny_read_ace(path, sid_bytes)
}

/// 撤销指定 SID 在对象上的显式 ACE（规避 `icacls` 对随机 SID 报 `ERROR_NONE_MAPPED`）。
pub fn revoke_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
    imp::revoke_acl(path, sid_bytes)
}

/// 授权 `\\.\NUL` 访问权限（避免 AppContainer 下重定向 `> NUL` 失败）。
pub fn grant_nul_device_acl(sid_bytes: &[u8]) -> Result<(), String> {
    imp::grant_nul_device_acl(sid_bytes)
}

/// 只读检查目录是否对 AppContainer（`ALL APPLICATION PACKAGES` 或指定容器 SID）授予列目录/遍历权限。
/// 返回 `None` 表示当前平台不支持或无法读取 DACL（不做任何权限变更）。
pub fn path_has_appcontainer_read_access(path: &str, container_sid: &[u8]) -> Option<bool> {
    imp::path_has_appcontainer_read_access(path, container_sid)
}

/// 只读诊断 `PATH` 中已存在但缺少 AppContainer 列目录/遍历 ACE 的目录列表（不修改任何 ACL）。
pub fn diagnose_inaccessible_path_dirs(path_env: &str, container_sid: &[u8]) -> Vec<String> {
    #[cfg(windows)]
    {
        let mut missing = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for entry in std::env::split_paths(path_env) {
            let s = entry.to_string_lossy().trim().to_string();
            if s.is_empty() {
                continue;
            }
            let key = crate::windows::canonical_windows_path_key(&entry);
            if !seen.insert(key) {
                continue;
            }
            if !entry.is_dir() {
                continue;
            }
            if path_has_appcontainer_read_access(&s, container_sid) == Some(false) {
                missing.push(s);
            }
        }
        missing
    }
    #[cfg(not(windows))]
    {
        let _ = (path_env, container_sid);
        Vec::new()
    }
}

#[cfg(windows)]
mod imp {
    use super::{WIN_WRITE_ACCESS_MASK, copy_sid_aligned, deny_delete_child_inheritance_flags};
    use std::path::Path;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ACCESS_MODE, DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
        GetSecurityInfo, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
        SetEntriesInAclW, SetNamedSecurityInfoW, SetSecurityInfo, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, IsValidSid, PSECURITY_DESCRIPTOR, PSID,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK,
        LockFileEx, OPEN_ALWAYS, OPEN_EXISTING, UnlockFileEx,
    };

    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_APPEND_DATA: u32 = 0x0000_0004;
    const FILE_WRITE_EA: u32 = 0x0000_0010;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const DELETE_BIT: u32 = 0x0001_0000;
    const FILE_DELETE_CHILD_BIT: u32 = 0x0000_0040;
    /// 修复原因/依据：`FILE_GENERIC_WRITE` 包含 `READ_CONTROL | SYNCHRONIZE`，而 `GENERIC_READ`
    /// 打开同样需要这两位；拒绝写入时仅拒绝真实写/追加/属性/删除位，避免破坏受保护路径只读访问。
    const DENY_WRITE_ACCESS_MASK: u32 =
        FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES | DELETE_BIT;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_err(api: &str) -> String {
        let code = unsafe { GetLastError() };
        format!("{api} failed (GetLastError={code}, 0x{code:x})")
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// 跨进程文件锁守卫：防止并发改写同一目录 DACL 互相覆盖丢 ACE。
    struct AclPathLock(HANDLE);

    impl AclPathLock {
        fn acquire(path: &str) -> Result<Self, String> {
            let lock_dir = std::env::temp_dir().join("zhuye-acl-locks");
            std::fs::create_dir_all(&lock_dir)
                .map_err(|e| format!("create acl lock dir failed: {e}"))?;
            let key = crate::windows::canonical_windows_path_key(Path::new(path));
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in key.as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            let lock_path = lock_dir.join(format!("{hash:016x}.lock"));
            let wide = to_wide(&lock_path.to_string_lossy());
            // 不带 FILE_SHARE_DELETE，防止锁文件被他人删除导致双锁并发。
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_ALWAYS,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(last_err("CreateFileW(acl_lock)"));
            }
            let mut overlapped = unsafe { std::mem::zeroed() };
            let ok = unsafe { LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &mut overlapped) };
            if ok == 0 {
                let err = last_err("LockFileEx");
                unsafe { CloseHandle(h) };
                return Err(err);
            }
            Ok(Self(h))
        }
    }

    impl Drop for AclPathLock {
        fn drop(&mut self) {
            unsafe {
                let mut overlapped = std::mem::zeroed();
                let _ = UnlockFileEx(self.0, 0, 1, 0, &mut overlapped);
                CloseHandle(self.0);
            }
        }
    }

    fn open_no_reparse(path: &str) -> Result<HandleGuard, String> {
        let wide = to_wide(path);
        // 修复原因/依据：GetFileInformationByHandle 需要 FILE_READ_ATTRIBUTES，否则无 SeBackupPrivilege 时报 ERROR_ACCESS_DENIED。
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Err(last_err(&format!("CreateFileW({path})")));
        }
        let guard = HandleGuard(h);
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(guard.0, &mut info) } == 0 {
            return Err(last_err("GetFileInformationByHandle"));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("refusing to mutate ACL on reparse point: {path}"));
        }
        Ok(guard)
    }

    fn apply_handle_acls(
        path: &str,
        sid_bytes: &[u8],
        specs: &[(ACCESS_MODE, u32, u32)],
    ) -> Result<(), String> {
        let sid_aligned = copy_sid_aligned(sid_bytes)?;
        let psid = sid_aligned.as_ptr() as PSID;
        if unsafe { IsValidSid(psid) } == 0 {
            return Err("IsValidSid returned false".into());
        }
        let _lock = AclPathLock::acquire(path)?;
        let handle = open_no_reparse(path)?;
        unsafe {
            let mut old_dacl: *mut ACL = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let hr = GetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old_dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            if hr != 0 {
                return Err(format!("GetSecurityInfo hr=0x{hr:x}"));
            }
            // 修复原因/依据：对象拥有 NULL DACL 时意味着“所有人完全访问”；直接写入单条 ACE
            // 会把原 NULL DACL 替换为仅含当前条目的 DACL，可能锁死宿主与管理员。
            if old_dacl.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return Err(format!("refusing to overwrite NULL DACL on: {path}"));
            }
            let eas: Vec<EXPLICIT_ACCESS_W> = specs
                .iter()
                .map(
                    |&(access_mode, access_permissions, inheritance)| EXPLICIT_ACCESS_W {
                        grfAccessPermissions: access_permissions,
                        grfAccessMode: access_mode,
                        grfInheritance: inheritance,
                        Trustee: TRUSTEE_W {
                            pMultipleTrustee: std::ptr::null_mut(),
                            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                            TrusteeForm: TRUSTEE_IS_SID,
                            TrusteeType: TRUSTEE_IS_UNKNOWN,
                            ptstrName: sid_aligned.as_ptr() as *mut u16,
                        },
                    },
                )
                .collect();
            let mut new_dacl: *mut ACL = std::ptr::null_mut();
            let hr = SetEntriesInAclW(eas.len() as u32, eas.as_ptr(), old_dacl, &mut new_dacl);
            if !sd.is_null() {
                LocalFree(sd);
            }
            if hr != 0 {
                return Err(format!("SetEntriesInAclW hr=0x{hr:x}"));
            }
            let hr = SetSecurityInfo(
                handle.0,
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
                return Err(format!("SetSecurityInfo hr=0x{hr:x}"));
            }
        }
        Ok(())
    }

    pub fn grant_read_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        apply_handle_acls(
            path,
            sid_bytes,
            &[(
                GRANT_ACCESS,
                GENERIC_READ | GENERIC_EXECUTE,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            )],
        )
    }

    pub fn grant_write_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        apply_handle_acls(
            path,
            sid_bytes,
            &[(
                GRANT_ACCESS,
                WIN_WRITE_ACCESS_MASK,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            )],
        )
    }

    pub fn add_deny_write_ace(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        // 拒绝写与删除（含子对象继承）及仅容器级 FILE_DELETE_CHILD，在单次持锁打开句柄内原子更新。
        apply_handle_acls(
            path,
            sid_bytes,
            &[
                (
                    DENY_ACCESS,
                    DENY_WRITE_ACCESS_MASK,
                    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
                ),
                (
                    DENY_ACCESS,
                    FILE_DELETE_CHILD_BIT,
                    deny_delete_child_inheritance_flags(),
                ),
            ],
        )
    }

    pub fn add_deny_read_ace(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        apply_handle_acls(
            path,
            sid_bytes,
            &[(
                DENY_ACCESS,
                FILE_GENERIC_READ,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            )],
        )
    }

    pub fn revoke_acl(path: &str, sid_bytes: &[u8]) -> Result<(), String> {
        apply_handle_acls(
            path,
            sid_bytes,
            &[(REVOKE_ACCESS, 0, SUB_CONTAINERS_AND_OBJECTS_INHERIT)],
        )
    }

    pub fn grant_nul_device_acl(sid_bytes: &[u8]) -> Result<(), String> {
        let sid_aligned = copy_sid_aligned(sid_bytes)?;
        let psid = sid_aligned.as_ptr() as PSID;
        if unsafe { IsValidSid(psid) } == 0 {
            return Err("IsValidSid returned false".into());
        }
        let nul_w = to_wide(r"\\.\NUL");
        let _lock = AclPathLock::acquire(r"\\.\NUL")?;
        unsafe {
            // 修复原因/依据：此前直接向 SetEntriesInAclW 传 OldAcl=NULL 会用单条 ACE 覆盖系统 \Device\Null DACL，
            // 锁死 SYSTEM 与其他进程。必须先读取现有 DACL 并合并，读取失败或为 NULL DACL 时 fail-closed 拒绝修改。
            let mut old_dacl: *mut ACL = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let hr = GetNamedSecurityInfoW(
                nul_w.as_ptr(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old_dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            if hr != 0 {
                return Err(format!("GetNamedSecurityInfoW(NUL) hr=0x{hr:x}"));
            }
            if old_dacl.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return Err("refusing to overwrite NULL DACL on \\\\.\\NUL".into());
            }
            let ea = EXPLICIT_ACCESS_W {
                grfAccessPermissions: GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: 0,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: sid_aligned.as_ptr() as *mut u16,
                },
            };
            let mut new_dacl: *mut ACL = std::ptr::null_mut();
            let hr = SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl);
            if !sd.is_null() {
                LocalFree(sd);
            }
            if hr != 0 {
                return Err(format!("SetEntriesInAclW(NUL) hr=0x{hr:x}"));
            }
            let hr = SetNamedSecurityInfoW(
                nul_w.as_ptr(),
                SE_KERNEL_OBJECT,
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
                return Err(format!("SetNamedSecurityInfoW(NUL) hr=0x{hr:x}"));
            }
        }
        Ok(())
    }

    pub fn path_has_appcontainer_read_access(path: &str, container_sid: &[u8]) -> Option<bool> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL_SIZE_INFORMATION,
            AclSizeInformation, EqualSid, GetAce, GetAclInformation,
        };

        const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
        const ACCESS_DENIED_ACE_TYPE: u8 = 1;
        const INHERIT_ONLY_ACE: u8 = 0x08;
        const FILE_LIST_DIRECTORY: u32 = 0x0001;
        const FILE_TRAVERSE: u32 = 0x0020;
        const READ_TRAVERSE_BITS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE;

        let container_aligned = copy_sid_aligned(container_sid).ok()?;
        let container_psid = container_aligned.as_ptr() as PSID;
        if unsafe { IsValidSid(container_psid) } == 0 {
            return None;
        }
        let wide = to_wide(path);
        // 仅请求 READ_CONTROL | FILE_READ_ATTRIBUTES，严禁申请 WRITE_DAC。
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        let guard = HandleGuard(h);
        unsafe {
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let hr = GetSecurityInfo(
                guard.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            if hr != 0 {
                return None;
            }
            if dacl.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return Some(true);
            }
            let aap_w = to_wide("S-1-15-2-1");
            let mut aap_sid: PSID = std::ptr::null_mut();
            let has_aap =
                ConvertStringSidToSidW(aap_w.as_ptr(), &mut aap_sid) != 0 && !aap_sid.is_null();

            let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            let ok = GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                core::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            );
            let mut allowed_mask: u32 = 0;
            let mut denied_mask: u32 = 0;
            if ok != 0 {
                for i in 0..info.AceCount {
                    let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                    if GetAce(dacl, i, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                        continue;
                    }
                    let header = &*(ace_ptr as *const ACE_HEADER);
                    if (header.AceFlags & INHERIT_ONLY_ACE) != 0 {
                        continue;
                    }
                    match header.AceType {
                        ACCESS_ALLOWED_ACE_TYPE => {
                            let ace = &*(ace_ptr as *const ACCESS_ALLOWED_ACE);
                            let sid_ptr = (&ace.SidStart as *const u32) as PSID;
                            let matched = EqualSid(sid_ptr, container_psid) != 0
                                || (has_aap && EqualSid(sid_ptr, aap_sid) != 0);
                            if matched {
                                allowed_mask |= ace.Mask;
                            }
                        }
                        ACCESS_DENIED_ACE_TYPE => {
                            let ace = &*(ace_ptr as *const ACCESS_DENIED_ACE);
                            let sid_ptr = (&ace.SidStart as *const u32) as PSID;
                            let matched = EqualSid(sid_ptr, container_psid) != 0
                                || (has_aap && EqualSid(sid_ptr, aap_sid) != 0);
                            if matched {
                                denied_mask |= ace.Mask;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if has_aap {
                LocalFree(aap_sid);
            }
            if !sd.is_null() {
                LocalFree(sd);
            }
            if ok == 0 {
                return None;
            }
            let allowed_read = (allowed_mask & READ_TRAVERSE_BITS) == READ_TRAVERSE_BITS
                || (allowed_mask & GENERIC_ALL_BIT) != 0
                || ((allowed_mask & GENERIC_READ) != 0 && (allowed_mask & GENERIC_EXECUTE) != 0);
            let denied_read = (denied_mask & READ_TRAVERSE_BITS) != 0
                || (denied_mask & (GENERIC_READ | GENERIC_EXECUTE | GENERIC_ALL_BIT)) != 0;
            Some(allowed_read && !denied_read)
        }
    }

    const GENERIC_ALL_BIT: u32 = 0x1000_0000;
}

#[cfg(not(windows))]
mod imp {
    pub fn grant_read_acl(_path: &str, _sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn grant_write_acl(_path: &str, _sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn add_deny_write_ace(_path: &str, _sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn add_deny_read_ace(_path: &str, _sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn revoke_acl(_path: &str, _sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn grant_nul_device_acl(_sid_bytes: &[u8]) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn path_has_appcontainer_read_access(_path: &str, _container_sid: &[u8]) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_mask_includes_delete_and_excludes_delete_child() {
        const DELETE: u32 = 0x0001_0000;
        assert_ne!(WIN_WRITE_ACCESS_MASK & DELETE, 0, "写授权必须包含 DELETE");
        assert_eq!(
            WIN_WRITE_ACCESS_MASK & WIN_FILE_DELETE_CHILD,
            0,
            "写授权严禁包含 FILE_DELETE_CHILD"
        );
        assert_eq!(
            deny_delete_child_inheritance_flags(),
            0x02,
            "拒绝 FILE_DELETE_CHILD 仅限容器继承"
        );
    }

    #[test]
    fn root_path_guard_blocks_volume_and_drive_roots() {
        assert!(is_windows_filesystem_root("C:\\"));
        assert!(is_windows_filesystem_root("c:/"));
        assert!(is_windows_filesystem_root("\\\\?\\C:\\"));
        assert!(is_windows_filesystem_root("/"));
        assert!(is_windows_filesystem_root(""));
        assert!(!is_windows_filesystem_root("C:\\work\\repo\\.env"));
        assert!(!is_windows_filesystem_root("/home/user/.env"));
    }

    #[test]
    fn sid_alignment_and_validation_rejects_malformed_bytes() {
        assert!(!is_valid_sid_bytes(&[]));
        assert!(!is_valid_sid_bytes(&[2, 0, 0, 0, 0, 0, 0, 0])); // revision != 1
        assert!(!is_valid_sid_bytes(&[1, 1, 0, 0, 0, 0, 0, 0])); // 缺 4 字节 subauth
        // S-1-1-0 (Everyone): rev=1, count=1, auth=1, subauth=0
        let everyone = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let aligned = copy_sid_aligned(&everyone).expect("合法 SID 应通过");
        assert_eq!(aligned.len(), 3);
        assert_eq!((aligned.as_ptr() as usize) % 4, 0);
    }
}
