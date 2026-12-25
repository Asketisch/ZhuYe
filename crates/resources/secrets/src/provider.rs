//! # 凭据 provider 抽象(F08)
//!
//! 把「密钥存哪」与「怎么用」解耦。三种后端:
//!
//! | provider | 保护边界 | 适用 |
//! |---|---|---|
//! | [`FileProvider`] | 文件权限 + AEAD(现有 `secrets` 加密文件) | 默认、无依赖 |
//! | [`CommandProvider`] | 外部程序(1Password CLI / `security` / `pass`) | 有钥匙串工具时 |
//! | [`EnvProvider`] | 进程环境 | CI / 临时覆盖 |
//!
//! ## 为什么用 trait 而不是 enum
//!
//! 用户可能塞自己的 provider(公司 vault),trait 让外部实现无需改本 crate。
//! 内置三个实现覆盖绝大多数场景。
//!
//! ## OS 钥匙串的诚实边界
//!
//! [`CommandProvider`] 走命令行(`security` / `op`),**不是**直接链接
//! Keychain / Credential Manager API。原因:直接链接需要平台特定依赖
//! (Security.framework / windows-sys 凭据 API),而 CLI 封装已经足够
//! 覆盖 macOS(`security add-generic-password` / `find-generic-password`)、
//! Linux(`secret-tool`)、跨平台 1Password(`op`)。文档明确写这一点,
//! 不假装"原生钥匙串"。
//!
//! ## 子进程 env 脱敏
//!
//! [`scrub_env`] 是配套的出口护栏:任何要 spawn 的子进程,env 都应先过
//! 它 —— 把疑似凭据的变量名(`*_API_KEY` / `*_TOKEN` / `*_SECRET` …)
//! 过滤掉,避免 agent 跑的 bash 命令能从 `/proc/self/environ` 读到密钥。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

/// provider 错误。
#[derive(Debug, Error)]
pub enum ProviderError {
    /// 后端不存在 / 命令不可执行。
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    /// 读取失败。
    #[error("lookup failed for {key}: {detail}")]
    LookupFailed { key: String, detail: String },
    /// 写入失败。
    #[error("store failed for {key}: {detail}")]
    StoreFailed { key: String, detail: String },
    /// 删除失败。
    #[error("delete failed for {key}: {detail}")]
    DeleteFailed { key: String, detail: String },
}

/// 凭据保存位置的来源标签(UI 徽标 / 诊断用)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    File,
    Command,
    Env,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::File => "encrypted-file",
            ProviderKind::Command => "system-keychain",
            ProviderKind::Env => "env",
        }
    }
}

/// 凭据 provider。
pub trait SecretProvider: Send + Sync {
    /// 来源标签。
    fn kind(&self) -> ProviderKind;

    /// 读取一个凭据。`Ok(None)` = 不存在(与"读取失败"区分)。
    fn get(&self, key: &str) -> Result<Option<String>, ProviderError>;

    /// 写入/覆盖。
    fn set(&self, key: &str, value: &str) -> Result<(), ProviderError>;

    /// 删除。不存在视为成功(幂等)。
    fn delete(&self, key: &str) -> Result<(), ProviderError>;

    /// 后端当前是否可用(用于启动期探测 / UI 显示)。
    fn available(&self) -> bool {
        true
    }
}

/// 加密文件 provider —— 委托给 `secrets` 的加密存储。
///
/// 这里用闭包注入读写,避免本模块反向依赖加密实现(也便于测试)。
/// 三个回调类型抽成别名,避免 clippy `type_complexity`。
pub type GetFn = Box<dyn Fn(&str) -> Result<Option<String>, ProviderError> + Send + Sync>;
pub type SetFn = Box<dyn Fn(&str, &str) -> Result<(), ProviderError> + Send + Sync>;
pub type DelFn = Box<dyn Fn(&str) -> Result<(), ProviderError> + Send + Sync>;

pub struct FileProvider {
    get_fn: GetFn,
    set_fn: SetFn,
    del_fn: DelFn,
}

impl FileProvider {
    pub fn new(get_fn: GetFn, set_fn: SetFn, del_fn: DelFn) -> FileProvider {
        FileProvider {
            get_fn,
            set_fn,
            del_fn,
        }
    }
}

impl SecretProvider for FileProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::File
    }
    fn get(&self, key: &str) -> Result<Option<String>, ProviderError> {
        (self.get_fn)(key)
    }
    fn set(&self, key: &str, value: &str) -> Result<(), ProviderError> {
        (self.set_fn)(key, value)
    }
    fn delete(&self, key: &str) -> Result<(), ProviderError> {
        (self.del_fn)(key)
    }
}

/// 外部命令 provider(1Password CLI / `security` / `secret-tool` / `pass`)。
///
/// 三个命令模板:`get` / `set` / `delete`,`{key}` 与 `{value}` 占位。
/// 命令以 **argv 数组**执行(不经 shell),避免 key/value 里的特殊字符
/// 被解释 —— 这是安全底线,不让凭据值进入 shell 解析。
pub struct CommandProvider {
    program: String,
    /// `get` 的 argv 模板,`{key}` 会被替换。
    get_args: Vec<String>,
    /// `set` 的 argv 模板(`{key}` / `{value}`)。
    set_args: Vec<String>,
    /// `delete` 的 argv 模板(`{key}`)。
    delete_args: Vec<String>,
    preset: CommandPreset,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandPreset {
    Custom,
    Macos,
    SecretService,
    VaultCli,
    WindowsCredMan,
}

impl CommandProvider {
    pub fn new(
        program: impl Into<String>,
        get_args: Vec<String>,
        set_args: Vec<String>,
        delete_args: Vec<String>,
    ) -> CommandProvider {
        CommandProvider {
            program: program.into(),
            get_args,
            set_args,
            delete_args,
            preset: CommandPreset::Custom,
        }
    }

    /// macOS `security` 钥匙串预设(通用密码项,service = "zhuye")。
    pub fn macos_keychain() -> CommandProvider {
        let mut provider = CommandProvider::new(
            "security",
            vec![
                "find-generic-password".into(),
                "-s".into(),
                "zhuye".into(),
                "-a".into(),
                "{key}".into(),
                "-w".into(),
            ],
            vec![
                "add-generic-password".into(),
                "-U".into(),
                "-s".into(),
                "zhuye".into(),
                "-a".into(),
                "{key}".into(),
                "-w".into(),
                "{value}".into(),
            ],
            vec![
                "delete-generic-password".into(),
                "-s".into(),
                "zhuye".into(),
                "-a".into(),
                "{key}".into(),
            ],
        );
        provider.preset = CommandPreset::Macos;
        provider
    }

    /// 1Password CLI 预设(`op`),vault 名 `zhuye`。
    pub fn onepassword() -> CommandProvider {
        let mut provider = CommandProvider::new(
            "op",
            vec!["read".into(), "op://zhuye/{key}/password".into()],
            vec![
                "item".into(),
                "create".into(),
                "--vault".into(),
                "zhuye".into(),
                "--title".into(),
                "{key}".into(),
                "--category".into(),
                "password".into(),
                "-".into(),
            ],
            vec!["item".into(), "delete".into(), "{key}".into()],
        );
        provider.preset = CommandPreset::VaultCli;
        provider
    }

    /// Linux Secret Service 预设(`secret-tool`)。
    pub fn linux_secret_service() -> CommandProvider {
        let mut provider = CommandProvider::new(
            "secret-tool",
            vec![
                "lookup".into(),
                "service".into(),
                "zhuye".into(),
                "account".into(),
                "{key}".into(),
            ],
            vec![
                "store".into(),
                "--label".into(),
                "zhuye".into(),
                "service".into(),
                "zhuye".into(),
                "account".into(),
                "{key}".into(),
            ],
            vec![
                "clear".into(),
                "service".into(),
                "zhuye".into(),
                "account".into(),
                "{key}".into(),
            ],
        );
        provider.preset = CommandPreset::SecretService;
        provider
    }

    /// Windows Credential Manager 预设（经 `powershell.exe` 调用 `advapi32.dll` CredReadW/CredWriteW/CredDeleteW）。
    ///
    /// 安全约定：目标名通过 `ZHUYE_CRED_TARGET` 环境变量传入，写入密文通过 stdin 传入，
    /// 绝不将凭据明文或未转义 key 拼入命令行参数。
    pub fn windows_credential_manager() -> CommandProvider {
        const PS_COMMON_PINVOKE: &str = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class ZhuyeCredMan {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct CREDENTIAL {
        public uint Flags;
        public uint Type;
        public IntPtr TargetName;
        public IntPtr Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint CredentialBlobSize;
        public IntPtr CredentialBlob;
        public uint Persist;
        public uint AttributeCount;
        public IntPtr Attributes;
        public IntPtr TargetAlias;
        public IntPtr UserName;
    }
    [DllImport("advapi32.dll", EntryPoint="CredReadW", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool CredRead(string target, uint type, uint flags, out IntPtr credPtr);
    [DllImport("advapi32.dll", EntryPoint="CredWriteW", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool CredWrite(ref CREDENTIAL cred, uint flags);
    [DllImport("advapi32.dll", EntryPoint="CredDeleteW", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool CredDelete(string target, uint type, uint flags);
    [DllImport("advapi32.dll")]
    public static extern void CredFree(IntPtr buffer);
}
"@
"#;
        let get_script = format!(
            "{PS_COMMON_PINVOKE}\n\
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n\
             $ptr = [IntPtr]::Zero;\n\
             if (-not [ZhuyeCredMan]::CredRead($env:ZHUYE_CRED_TARGET, 1, 0, [ref]$ptr)) {{\n\
                 $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error();\n\
                 if ($err -eq 1168) {{ exit 44 }}\n\
                 Write-Error \"CredRead failed: $err\"; exit 1\n\
             }}\n\
             try {{\n\
                 $c = [Runtime.InteropServices.Marshal]::PtrToStructure($ptr, [Type][ZhuyeCredMan+CREDENTIAL]);\n\
                 $bytes = New-Object byte[] $c.CredentialBlobSize;\n\
                 if ($c.CredentialBlobSize -gt 0) {{ [Runtime.InteropServices.Marshal]::Copy($c.CredentialBlob, $bytes, 0, $c.CredentialBlobSize) }}\n\
                 [Console]::Out.Write([System.Text.Encoding]::UTF8.GetString($bytes));\n\
             }} finally {{ [ZhuyeCredMan]::CredFree($ptr) }}\n"
        );
        let set_script = format!(
            "{PS_COMMON_PINVOKE}\n\
             [Console]::InputEncoding = [System.Text.Encoding]::UTF8;\n\
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n\
             $val = [Console]::In.ReadToEnd();\n\
             $bytes = [System.Text.Encoding]::UTF8.GetBytes($val);\n\
             $blob = [Runtime.InteropServices.Marshal]::AllocHGlobal([Math]::Max(1, $bytes.Length));\n\
             $tPtr = [Runtime.InteropServices.Marshal]::StringToHGlobalUni($env:ZHUYE_CRED_TARGET);\n\
             $uPtr = [Runtime.InteropServices.Marshal]::StringToHGlobalUni('zhuye');\n\
             try {{\n\
                 if ($bytes.Length -gt 0) {{ [Runtime.InteropServices.Marshal]::Copy($bytes, 0, $blob, $bytes.Length) }}\n\
                 $c = New-Object ZhuyeCredMan+CREDENTIAL;\n\
                 $c.Type = 1; $c.TargetName = $tPtr; $c.UserName = $uPtr;\n\
                 $c.CredentialBlobSize = [uint32]$bytes.Length; $c.CredentialBlob = $blob; $c.Persist = 2;\n\
                 if (-not [ZhuyeCredMan]::CredWrite([ref]$c, 0)) {{ Write-Error (\"CredWrite failed: \" + [Runtime.InteropServices.Marshal]::GetLastWin32Error()); exit 1 }}\n\
             }} finally {{\n\
                 [Runtime.InteropServices.Marshal]::FreeHGlobal($blob);\n\
                 [Runtime.InteropServices.Marshal]::FreeHGlobal($tPtr);\n\
                 [Runtime.InteropServices.Marshal]::FreeHGlobal($uPtr);\n\
             }}\n"
        );
        let del_script = format!(
            "{PS_COMMON_PINVOKE}\n\
             if (-not [ZhuyeCredMan]::CredDelete($env:ZHUYE_CRED_TARGET, 1, 0)) {{\n\
                 $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error();\n\
                 if ($err -eq 1168) {{ exit 44 }}\n\
                 Write-Error \"CredDelete failed: $err\"; exit 1\n\
             }}\n"
        );
        let mut provider = CommandProvider::new(
            "powershell.exe",
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                get_script,
            ],
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                set_script,
            ],
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                del_script,
            ],
        );
        provider.preset = CommandPreset::WindowsCredMan;
        provider
    }

    /// 返回当前操作系统的原生钥匙串/凭据管理器预设（macOS / Linux / Windows）。
    pub fn os_keychain_default() -> Option<CommandProvider> {
        #[cfg(target_os = "macos")]
        {
            Some(Self::macos_keychain())
        }
        #[cfg(target_os = "linux")]
        {
            Some(Self::linux_secret_service())
        }
        #[cfg(target_os = "windows")]
        {
            Some(Self::windows_credential_manager())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            None
        }
    }

    fn expand(template: &[String], key: &str, value: Option<&str>) -> Vec<String> {
        template
            .iter()
            .map(|a| {
                a.replace("{key}", key)
                    .replace("{value}", value.unwrap_or(""))
            })
            .collect()
    }

    fn run(
        &self,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<(std::process::ExitStatus, String, String), ProviderError> {
        self.run_with_env(args, stdin, &[])
    }

    fn run_with_env(
        &self,
        args: &[String],
        stdin: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Result<(std::process::ExitStatus, String, String), ProviderError> {
        use std::io::Write;
        use std::process::Stdio;
        // 修复原因/依据: x86_64 Rosetta 下 glibc posix_spawnp 对不存在命令不返回 ENOENT，
        // 而是子进程以退出码 127 收尾；先在父进程校验可执行路径存在性，确保缺失时稳定返回 Unavailable。
        let resolved = resolve_program(&self.program).ok_or_else(|| {
            ProviderError::Unavailable(format!("{}: command not found", self.program))
        })?;
        let mut cmd = Command::new(resolved);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| ProviderError::Unavailable(format!("{}: {e}", self.program)))?;
        if let Some(input) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            if let Err(error) = pipe.write_all(input.as_bytes()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProviderError::Unavailable(format!(
                    "{}: stdin: {error}",
                    self.program
                )));
            }
        }
        let out = child
            .wait_with_output()
            .map_err(|e| ProviderError::Unavailable(format!("{}: {e}", self.program)))?;
        Ok((
            out.status,
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        ))
    }

    fn windows_target(key: &str) -> Result<String, String> {
        if key.is_empty() || key.contains(['\0', '\r', '\n']) {
            return Err("key contains disallowed control characters or is empty".into());
        }
        Ok(format!("zhuye:{key}"))
    }

    fn missing(&self, status: std::process::ExitStatus, stderr: &str) -> bool {
        match self.preset {
            // 系统钥匙串命令将条目不存在映射为退出码 44。
            CommandPreset::Macos | CommandPreset::WindowsCredMan => status.code() == Some(44),
            // lookup 没有匹配时返回 1 且没有错误消息；其它失败不能当作未找到。
            CommandPreset::SecretService => status.code() == Some(1) && stderr.trim().is_empty(),
            CommandPreset::Custom | CommandPreset::VaultCli => false,
        }
    }

    /// 返回精确标题匹配的条目 ID；重复标题必须报错，避免操作错误条目。
    fn vault_item(&self, key: &str) -> Result<Option<String>, String> {
        let args = ["item", "list", "--vault", "zhuye", "--format", "json"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let (status, stdout, stderr) = self.run(&args, None).map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("{}: {}", status, stderr.trim()));
        }
        let items: Vec<serde_json::Value> =
            serde_json::from_str(&stdout).map_err(|e| e.to_string())?;
        let mut matches = items
            .iter()
            .filter(|item| item.get("title").and_then(|v| v.as_str()) == Some(key));
        let Some(item) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("duplicate item titles".into());
        }
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            })
            .ok_or_else(|| "invalid item id".to_string())?;
        Ok(Some(id.to_string()))
    }
}

impl SecretProvider for CommandProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Command
    }

    fn available(&self) -> bool {
        if self.preset == CommandPreset::WindowsCredMan && !cfg!(target_os = "windows") {
            return false;
        }
        // 修复原因/依据: 先解析 PATH / 可执行位，避免 Rosetta 仿真下缺失程序经 posix_spawnp 返回 127 假装可用。
        let Some(resolved) = resolve_program(&self.program) else {
            return false;
        };
        let probe_arg = if self.preset == CommandPreset::WindowsCredMan {
            "-Help"
        } else {
            "--version"
        };
        // `which` 语义:对已解析到的可执行文件尝试无害参数探测,可拉起即视为可用。
        Command::new(resolved)
            .arg(probe_arg)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    fn get(&self, key: &str) -> Result<Option<String>, ProviderError> {
        if self.preset == CommandPreset::WindowsCredMan {
            let target =
                Self::windows_target(key).map_err(|detail| ProviderError::LookupFailed {
                    key: key.into(),
                    detail,
                })?;
            let (status, stdout, stderr) =
                self.run_with_env(&self.get_args, None, &[("ZHUYE_CRED_TARGET", &target)])?;
            if !status.success() {
                if self.missing(status, &stderr) {
                    return Ok(None);
                }
                return Err(ProviderError::LookupFailed {
                    key: key.to_string(),
                    detail: format!("{}: {}", status, stderr.trim()),
                });
            }
            let value = stdout.trim_end_matches(['\n', '\r']).to_string();
            return Ok(if value.is_empty() { None } else { Some(value) });
        }
        let vault_id = if self.preset == CommandPreset::VaultCli {
            match self
                .vault_item(key)
                .map_err(|detail| ProviderError::LookupFailed {
                    key: key.into(),
                    detail,
                })? {
                Some(id) => Some(id),
                None => return Ok(None),
            }
        } else {
            None
        };
        let args = Self::expand(&self.get_args, vault_id.as_deref().unwrap_or(key), None);
        // secret-tool 的 store 语义从 stdin 读值;get 不需要。
        let (status, stdout, stderr) = self.run(&args, None)?;
        if !status.success() {
            if self.missing(status, &stderr) {
                return Ok(None);
            }
            return Err(ProviderError::LookupFailed {
                key: key.to_string(),
                detail: format!("{}: {}", status, stderr.trim()),
            });
        }
        let value = stdout.trim_end_matches(['\n', '\r']).to_string();
        if value.is_empty() {
            return Ok(None);
        }
        Ok(Some(value))
    }

    fn set(&self, key: &str, value: &str) -> Result<(), ProviderError> {
        if self.preset == CommandPreset::WindowsCredMan {
            let target =
                Self::windows_target(key).map_err(|detail| ProviderError::StoreFailed {
                    key: key.into(),
                    detail,
                })?;
            let (status, _out, err) = self.run_with_env(
                &self.set_args,
                Some(value),
                &[("ZHUYE_CRED_TARGET", &target)],
            )?;
            return if status.success() {
                Ok(())
            } else {
                Err(ProviderError::StoreFailed {
                    key: key.to_string(),
                    detail: format!("{}: {}", status, redact_value(err.trim(), value)),
                })
            };
        }
        if self.preset == CommandPreset::VaultCli {
            return self.set_vault_item(key, value);
        }
        if self.preset == CommandPreset::Macos
            && std::path::Path::new(&self.program).file_name()
                == Some(std::ffi::OsStr::new("security"))
        {
            return self.set_macos_keychain_via_stdin(key, value);
        }
        let uses_stdin = self.preset == CommandPreset::SecretService
            || std::path::Path::new(&self.program).file_name()
                == Some(std::ffi::OsStr::new("secret-tool"));
        if !uses_stdin && !self.set_args.iter().any(|arg| arg.contains("{value}")) {
            return Err(ProviderError::StoreFailed {
                key: key.into(),
                detail: "set command does not accept a value".into(),
            });
        }
        let args = Self::expand(&self.set_args, key, Some(value));
        let stdin = if uses_stdin { Some(value) } else { None };
        let (status, _out, err) = self.run(&args, stdin)?;
        if status.success() {
            Ok(())
        } else {
            Err(ProviderError::StoreFailed {
                key: key.to_string(),
                detail: format!("{}: {}", status, redact_value(err.trim(), value)),
            })
        }
    }

    fn delete(&self, key: &str) -> Result<(), ProviderError> {
        if self.preset == CommandPreset::WindowsCredMan {
            let target =
                Self::windows_target(key).map_err(|detail| ProviderError::DeleteFailed {
                    key: key.into(),
                    detail,
                })?;
            let (status, _out, err) =
                self.run_with_env(&self.delete_args, None, &[("ZHUYE_CRED_TARGET", &target)])?;
            return if status.success() || self.missing(status, &err) {
                Ok(())
            } else {
                Err(ProviderError::DeleteFailed {
                    key: key.into(),
                    detail: format!("{}: {}", status, err.trim()),
                })
            };
        }
        let vault_id = if self.preset == CommandPreset::VaultCli {
            match self
                .vault_item(key)
                .map_err(|detail| ProviderError::DeleteFailed {
                    key: key.into(),
                    detail,
                })? {
                Some(id) => Some(id),
                None => return Ok(()),
            }
        } else {
            None
        };
        let mut args = Self::expand(&self.delete_args, vault_id.as_deref().unwrap_or(key), None);
        if vault_id.is_some() {
            args.extend(["--vault".into(), "zhuye".into()]);
        }
        let (status, _out, err) = self.run(&args, None)?;
        // clear 的非零退出不能证明条目不存在，必须向调用者报告失败。
        if status.success() || (self.preset == CommandPreset::Macos && self.missing(status, &err)) {
            Ok(())
        } else {
            Err(ProviderError::DeleteFailed {
                key: key.into(),
                detail: format!("{}: {}", status, err.trim()),
            })
        }
    }
}

fn redact_value(text: &str, value: &str) -> String {
    if value.is_empty() {
        text.to_string()
    } else {
        text.replace(value, "[redacted]")
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    // 按 cfg 拆分为两个自洽分支：共享的 `is_file` 早退守卫会在 Windows 下
    // 使剩余分支退化为 `return true`，触发 clippy::needless_bool（CI 仅 Windows 编译路径报红）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn resolve_candidate(candidate: &Path) -> Option<PathBuf> {
    if is_executable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    if candidate.extension().is_none() {
        let pathext = std::env::var_os("PATHEXT")
            .unwrap_or_else(|| std::ffi::OsString::from(".EXE;.CMD;.BAT;.COM"));
        for ext in pathext.to_string_lossy().split(';') {
            let ext = ext.trim().trim_start_matches('.');
            if ext.is_empty() {
                continue;
            }
            let with_ext = candidate.with_extension(ext);
            if is_executable_file(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

/// 在不实际 fork/spawn 的情况下解析外部命令路径。
///
/// 修复原因/依据: 避免在 x86_64 Rosetta 等环境中依赖 `Command::spawn()` 的 ENOENT；
/// 显式路径直接校验文件与可执行位，裸命令名按 `PATH`（Windows 含 `PATHEXT`）查找。
fn resolve_program(program: &str) -> Option<PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return resolve_candidate(Path::new(trimmed));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = resolve_candidate(&dir.join(trimmed)) {
            return Some(found);
        }
    }
    None
}

impl CommandProvider {
    fn set_vault_item(&self, key: &str, value: &str) -> Result<(), ProviderError> {
        let failure = |detail: String| ProviderError::StoreFailed {
            key: key.into(),
            detail: redact_value(&detail, value),
        };
        let existing = self.vault_item(key).map_err(failure)?;
        let (args, mut template) = if let Some(id) = existing {
            let get_args = [
                "item", "get", &id, "--vault", "zhuye", "--format", "json", "--reveal",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            let (status, stdout, stderr) = self.run(&get_args, None)?;
            if !status.success() {
                return Err(failure(format!("{}: {}", status, stderr.trim())));
            }
            let template: serde_json::Value =
                serde_json::from_str(&stdout).map_err(|e| failure(e.to_string()))?;
            if template.get("category").and_then(|v| v.as_str()) != Some("PASSWORD") {
                return Err(failure("existing item has a different category".into()));
            }
            (
                vec![
                    "item".into(),
                    "edit".into(),
                    id,
                    "--vault".into(),
                    "zhuye".into(),
                ],
                template,
            )
        } else {
            (
                Self::expand(&self.set_args, key, None),
                serde_json::json!({
                    "category": "PASSWORD", "title": key,
                    "fields": [{"id": "password", "type": "CONCEALED", "purpose": "PASSWORD", "label": "password"}]
                }),
            )
        };
        let fields = template
            .get_mut("fields")
            .and_then(|v| v.as_array_mut())
            .ok_or_else(|| failure("item has no fields".into()))?;
        let field = fields
            .iter_mut()
            .find(|field| field.get("id").and_then(|v| v.as_str()) == Some("password"))
            .ok_or_else(|| failure("item has no password field".into()))?;
        field["value"] = serde_json::Value::String(value.into());
        let input = serde_json::to_string(&template).map_err(|e| failure(e.to_string()))?;
        // 凭据只经 stdin 传递，避免出现在进程参数；已有条目用模板更新而非重复创建。
        let (status, _, stderr) = self.run(&args, Some(&input))?;
        if status.success() {
            Ok(())
        } else {
            Err(failure(format!("{}: {}", status, stderr.trim())))
        }
    }

    /// macOS Keychain 经 `security -i` 从 stdin 写入凭据（password 按 `-X <hex>` 传递），避免秘密暴露在进程 argv。
    fn set_macos_keychain_via_stdin(&self, key: &str, value: &str) -> Result<(), ProviderError> {
        use std::fmt::Write as _;
        if key.contains(['\0', '\r', '\n']) {
            return Err(ProviderError::StoreFailed {
                key: key.into(),
                detail: "key contains disallowed control characters".into(),
            });
        }
        let mut escaped_key = String::with_capacity(key.len() + 2);
        escaped_key.push('"');
        for ch in key.chars() {
            if ch == '\\' || ch == '"' {
                escaped_key.push('\\');
            }
            escaped_key.push(ch);
        }
        escaped_key.push('"');

        let mut hex = String::with_capacity(value.len() * 2);
        for &b in value.as_bytes() {
            let _ = write!(hex, "{b:02x}");
        }
        let mut cmd_line = format!("add-generic-password -U -s zhuye -a {escaped_key} -X {hex}\n");
        let args = vec!["-i".to_string()];
        let res = self.run(&args, Some(&cmd_line));
        // 安全擦除临时 hex 与 stdin 命令缓冲区。
        unsafe {
            hex.as_bytes_mut().fill(0);
            cmd_line.as_bytes_mut().fill(0);
        }
        let (status, _out, err) = res?;
        if status.success() {
            Ok(())
        } else {
            Err(ProviderError::StoreFailed {
                key: key.to_string(),
                detail: format!("{}: {}", status, redact_value(err.trim(), value)),
            })
        }
    }
}

/// 环境变量 provider(只读语义:set / delete 不支持)。
///
/// CI 与临时覆盖用:凭据来自 env,不落盘。
pub struct EnvProvider {
    prefix: String,
    /// 允许的前缀白名单为空 = 直接按 key 原名查找。
    env: HashMap<String, String>,
}

impl EnvProvider {
    /// 从进程环境构造(只读取真正存在的变量)。
    pub fn from_process(prefix: impl Into<String>, keys: &[&str]) -> EnvProvider {
        let prefix = prefix.into();
        let mut env = HashMap::new();
        for k in keys {
            let name = if prefix.is_empty() {
                k.to_string()
            } else {
                format!("{prefix}{k}")
            };
            if let Ok(v) = std::env::var(&name) {
                env.insert(k.to_string(), v);
            }
        }
        EnvProvider { prefix, env }
    }

    /// 从显式 map 构造(测试用)。
    pub fn from_map(prefix: impl Into<String>, env: HashMap<String, String>) -> EnvProvider {
        EnvProvider {
            prefix: prefix.into(),
            env,
        }
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

impl SecretProvider for EnvProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Env
    }
    fn get(&self, key: &str) -> Result<Option<String>, ProviderError> {
        Ok(self.env.get(key).cloned())
    }
    fn set(&self, key: &str, _value: &str) -> Result<(), ProviderError> {
        Err(ProviderError::StoreFailed {
            key: key.to_string(),
            detail: "env provider is read-only".to_string(),
        })
    }
    fn delete(&self, key: &str) -> Result<(), ProviderError> {
        if !self.env.contains_key(key) {
            return Ok(());
        }
        Err(ProviderError::DeleteFailed {
            key: key.to_string(),
            detail: "env provider is read-only".to_string(),
        })
    }
}

/// 多 provider 级联:按顺序尝试,第一个命中的胜出。
///
/// 典型装配:env(临时覆盖)→ 系统钥匙串 → 加密文件(兜底)。
pub struct ProviderChain {
    providers: Vec<Box<dyn SecretProvider>>,
}

impl ProviderChain {
    pub fn new(providers: Vec<Box<dyn SecretProvider>>) -> ProviderChain {
        ProviderChain { providers }
    }

    /// 首个命中的 provider 与其值。
    pub fn get(&self, key: &str) -> Result<Option<(ProviderKind, String)>, ProviderError> {
        for p in &self.providers {
            if let Some(v) = p.get(key)? {
                return Ok(Some((p.kind(), v)));
            }
        }
        Ok(None)
    }

    /// 写入到**第一个可写**的 provider(env 只读会被跳过)。
    pub fn set(&self, key: &str, value: &str) -> Result<ProviderKind, ProviderError> {
        let mut last_err = None;
        for p in &self.providers {
            match p.set(key, value) {
                Ok(()) => return Ok(p.kind()),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| ProviderError::StoreFailed {
            key: key.to_string(),
            detail: "no writable provider in chain".to_string(),
        }))
    }

    /// 删除时**所有** provider 都尝试(同一凭据可能多处存在)。
    pub fn delete(&self, key: &str) -> Result<(), ProviderError> {
        let mut first_error = None;
        for p in &self.providers {
            if let Err(error) = p.delete(key)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 各 provider 的可用性(UI 诊断)。
    pub fn availability(&self) -> Vec<(ProviderKind, bool)> {
        self.providers
            .iter()
            .map(|p| (p.kind(), p.available()))
            .collect()
    }
}

/// 判断一个 env 变量名是否像凭据(需要从子进程 env 里抹掉)。
///
/// 保守:命中任一后缀/片段即视为凭据。宁可多抹(工具读不到环境变量
/// 只影响少数场景),不可少抹(密钥泄漏给 agent 起的 bash)。
pub fn looks_like_credential(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const FRAGMENTS: [&str; 12] = [
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "AUTH",
        "SESSION_KEY",
        "COOKIE",
    ];
    FRAGMENTS.iter().any(|f| upper.contains(f))
}

/// 子进程 env 脱敏:返回一份**去掉疑似凭据变量**的 env 副本。
///
/// 调用方在 spawn 工具进程时用它替代继承的 `std::env::vars()`。
pub fn scrub_env(env: impl IntoIterator<Item = (String, String)>) -> HashMap<String, String> {
    env.into_iter()
        .filter(|(k, _)| !looks_like_credential(k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;

    fn map_provider(data: Arc<Mutex<HashMap<String, String>>>) -> FileProvider {
        let d1 = data.clone();
        let d2 = data.clone();
        FileProvider::new(
            Box::new(move |k| Ok(d1.lock().unwrap().get(k).cloned())),
            Box::new(move |k, v| {
                d2.lock().unwrap().insert(k.to_string(), v.to_string());
                Ok(())
            }),
            Box::new(move |k| {
                data.lock().unwrap().remove(k);
                Ok(())
            }),
        )
    }

    /// 进程内唯一的「写脚本 → spawn」串行锁。
    ///
    /// 修复原因(依据):Linux 上 spawn 在 clone 瞬间复制整个 fd 表,子进程在
    /// 自己 exec / 退出之前一直持有这份副本。若复制时别的测试线程正好把脚本
    /// 打开着写(`fs::write`),即使该线程随后已 close,脚本 inode 的写计数也
    /// 降不到零 —— 它紧接着 exec 自己的脚本会得到 ETXTBSY(`Text file busy`),
    /// 命令被误判为不可用。2026-12 v0.1.19 的 Linux CI 即因两个「写脚本 →
    /// 执行」用例并行而偶发失败(macOS 的 posix_spawn 在内核内完成,无此窗口)。
    /// 本模块所有会 spawn 子进程的测试必须全程持有本锁:写文件期间没有别的
    /// 线程在 clone,exec 期间也没有仍持有旧副本的子进程,两者不重叠才成立。
    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    /// 取 spawn 串行锁;某个用例 panic 后锁被毒化,其余用例照常串行执行。
    fn spawn_guard() -> std::sync::MutexGuard<'static, ()> {
        SPAWN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn file_provider_roundtrip() {
        let data = Arc::new(Mutex::new(HashMap::new()));
        let p = map_provider(data);
        assert_eq!(p.kind(), ProviderKind::File);
        assert!(p.get("k").unwrap().is_none());
        p.set("k", "v").unwrap();
        assert_eq!(p.get("k").unwrap(), Some("v".to_string()));
        p.delete("k").unwrap();
        assert!(p.get("k").unwrap().is_none());
    }

    #[test]
    fn env_provider_readonly() {
        let mut m = HashMap::new();
        m.insert("OPENAI".to_string(), "sk-test".to_string());
        let p = EnvProvider::from_map("ZHUYE_", m);
        assert_eq!(p.kind(), ProviderKind::Env);
        assert_eq!(p.get("OPENAI").unwrap(), Some("sk-test".to_string()));
        assert!(p.set("X", "y").is_err(), "env provider 不可写");
        assert!(
            p.delete("OPENAI").is_err(),
            "env provider 中存在的凭据不可删"
        );
        assert!(p.delete("X").is_ok(), "不存在的凭据按幂等语义处理");
    }

    #[test]
    fn chain_prefers_first_hit() {
        let a = Arc::new(Mutex::new(HashMap::new()));
        let b = Arc::new(Mutex::new(HashMap::new()));
        b.lock()
            .unwrap()
            .insert("k".to_string(), "from-file".to_string());
        let chain = ProviderChain::new(vec![Box::new(map_provider(a)), Box::new(map_provider(b))]);
        assert_eq!(
            chain.get("k").unwrap(),
            Some((ProviderKind::File, "from-file".to_string()))
        );
        assert!(chain.get("missing").unwrap().is_none());
    }

    #[test]
    fn chain_set_skips_readonly_env() {
        let file = Arc::new(Mutex::new(HashMap::new()));
        let env = EnvProvider::from_map("P_", HashMap::new());
        let chain = ProviderChain::new(vec![Box::new(env), Box::new(map_provider(file.clone()))]);
        let kind = chain.set("k", "v").unwrap();
        assert_eq!(kind, ProviderKind::File, "env 只读应被跳过");
        assert_eq!(file.lock().unwrap().get("k"), Some(&"v".to_string()));
    }

    #[test]
    fn chain_delete_touches_all() {
        let a = Arc::new(Mutex::new(HashMap::new()));
        let b = Arc::new(Mutex::new(HashMap::new()));
        a.lock().unwrap().insert("k".to_string(), "1".to_string());
        b.lock().unwrap().insert("k".to_string(), "2".to_string());
        let chain = ProviderChain::new(vec![
            Box::new(map_provider(a.clone())),
            Box::new(map_provider(b.clone())),
        ]);
        chain.delete("k").unwrap();
        assert!(a.lock().unwrap().is_empty());
        assert!(b.lock().unwrap().is_empty(), "所有后端都应删除");
    }

    #[test]
    fn chain_delete_reports_readonly_values_but_continues_other_deletions() {
        let file = Arc::new(Mutex::new(HashMap::from([("k".into(), "stored".into())])));
        let env = EnvProvider::from_map("", HashMap::from([("k".into(), "override".into())]));
        let chain = ProviderChain::new(vec![Box::new(env), Box::new(map_provider(file.clone()))]);
        assert!(matches!(
            chain.delete("k"),
            Err(ProviderError::DeleteFailed { .. })
        ));
        assert!(file.lock().unwrap().is_empty());
        assert!(chain.delete("missing").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn command_failures_are_not_reported_as_missing_or_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = spawn_guard();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("command");
        std::fs::write(
            &script,
            "#!/bin/sh\necho authentication-failed >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let provider = CommandProvider::new(
            script.to_string_lossy(),
            vec![],
            vec!["{value}".into()],
            vec![],
        );
        // 断言带实际返回值:失败时 CI 日志里能直接看到 provider 给出的变体
        // (含 OS 错误原文),不必为了看一眼错误再复现。
        let err = provider.get("k").expect_err("命令失败不得被报告为取到值");
        assert!(matches!(err, ProviderError::LookupFailed { .. }), "{err:?}");
        let err = provider
            .delete("k")
            .expect_err("命令失败不得被报告为删除成功");
        assert!(matches!(err, ProviderError::DeleteFailed { .. }), "{err:?}");
        let err = provider
            .set("k", "synthetic")
            .expect_err("命令失败不得被报告为写入成功");
        assert!(matches!(err, ProviderError::StoreFailed { .. }), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn vault_preset_writes_secret_via_stdin_and_updates_existing_item() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = spawn_guard();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("command");
        let data = dir.path();
        std::fs::write(&script, format!("#!/bin/sh\ncase \"$1 $2\" in\n  'item list') cat '{}/list.json';;\n  'item get') cat '{}/item.json';;\n  'item create'|'item edit') printf '%s\\n' \"$@\" > '{}/args'; cat > '{}/input';;\n  *) exit 1;;\nesac\n", data.display(), data.display(), data.display(), data.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut provider = CommandProvider::onepassword();
        provider.program = script.to_string_lossy().into_owned();
        std::fs::write(data.join("list.json"), "[]").unwrap();
        provider.set("example", "synthetic-password").unwrap();
        let input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join("input")).unwrap()).unwrap();
        assert_eq!(input["title"], "example");
        assert_eq!(input["fields"][0]["value"], "synthetic-password");
        assert!(
            !std::fs::read_to_string(data.join("args"))
                .unwrap()
                .contains("synthetic-password")
        );

        std::fs::write(
            data.join("list.json"),
            r#"[{"id":"item123","title":"example"}]"#,
        )
        .unwrap();
        std::fs::write(data.join("item.json"), r#"{"category":"PASSWORD","fields":[{"id":"password","value":"old"},{"id":"other","value":"keep"}]}"#).unwrap();
        provider.set("example", "updated").unwrap();
        let args = std::fs::read_to_string(data.join("args")).unwrap();
        assert!(args.contains("edit\nitem123\n"), "{args}");
        let input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join("input")).unwrap()).unwrap();
        assert_eq!(input["fields"][0]["value"], "updated");
        assert_eq!(input["fields"][1]["value"], "keep");
    }

    #[test]
    fn credential_name_detection() {
        assert!(looks_like_credential("OPENAI_API_KEY"));
        assert!(looks_like_credential("GITHUB_TOKEN"));
        assert!(looks_like_credential("DB_PASSWORD"));
        assert!(looks_like_credential("aws_secret_access_key"));
        assert!(looks_like_credential("ANTHROPIC_APIKEY"));
        assert!(!looks_like_credential("PATH"));
        assert!(!looks_like_credential("HOME"));
        assert!(!looks_like_credential("LANG"));
    }

    #[test]
    fn scrub_env_drops_credentials_keeps_rest() {
        let env = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("OPENAI_API_KEY".to_string(), "sk-secret".to_string()),
            ("HOME".to_string(), "/root".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_x".to_string()),
        ];
        let scrubbed = scrub_env(env);
        assert_eq!(scrubbed.get("PATH"), Some(&"/usr/bin".to_string()));
        assert_eq!(scrubbed.get("HOME"), Some(&"/root".to_string()));
        assert!(!scrubbed.contains_key("OPENAI_API_KEY"), "凭据必须被抹");
        assert!(!scrubbed.contains_key("GITHUB_TOKEN"), "凭据必须被抹");
    }

    #[test]
    fn command_provider_templates_expand() {
        let args = CommandProvider::expand(
            &["read".to_string(), "op://zhuye/{key}/password".to_string()],
            "openai",
            None,
        );
        assert_eq!(args, vec!["read", "op://zhuye/openai/password"]);
        let set_args = CommandProvider::expand(
            &[
                "--key".to_string(),
                "{key}".to_string(),
                "--value".to_string(),
                "{value}".to_string(),
            ],
            "k",
            Some("v"),
        );
        assert_eq!(set_args, vec!["--key", "k", "--value", "v"]);
    }

    #[test]
    fn command_provider_missing_binary_reports_unavailable() {
        let _guard = spawn_guard();
        let p = CommandProvider::new(
            "definitely-not-installed-xyz",
            vec!["get".into()],
            vec!["set".into(), "{value}".into()],
            vec!["del".into()],
        );
        assert!(!p.available());
        assert!(matches!(p.get("k"), Err(ProviderError::Unavailable(_))));
        assert!(matches!(
            p.set("k", "v"),
            Err(ProviderError::Unavailable(_))
        ));
        assert!(matches!(p.delete("k"), Err(ProviderError::Unavailable(_))));

        let missing_path = std::env::temp_dir().join("zhuye-missing-secret-provider-bin");
        let by_path = CommandProvider::new(
            missing_path.to_string_lossy(),
            vec!["get".into()],
            vec![],
            vec![],
        );
        assert!(!by_path.available());
        assert!(matches!(
            by_path.get("k"),
            Err(ProviderError::Unavailable(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn command_provider_non_executable_file_reports_unavailable() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = spawn_guard();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-exec");
        std::fs::write(&file, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let p = CommandProvider::new(file.to_string_lossy(), vec!["get".into()], vec![], vec![]);
        assert!(!p.available());
        assert!(matches!(p.get("k"), Err(ProviderError::Unavailable(_))));
    }

    #[test]
    fn presets_have_expected_program() {
        assert_eq!(CommandProvider::macos_keychain().program, "security");
        assert_eq!(CommandProvider::onepassword().program, "op");
        assert_eq!(
            CommandProvider::linux_secret_service().program,
            "secret-tool"
        );
        let win = CommandProvider::windows_credential_manager();
        assert_eq!(win.program, "powershell.exe");
        assert!(win.set_args.iter().all(|a| !a.contains("{value}")));
        assert!(matches!(
            win.set("bad\nkey", "secret"),
            Err(ProviderError::StoreFailed { .. })
        ));
        assert!(matches!(
            win.get("bad\0key"),
            Err(ProviderError::LookupFailed { .. })
        ));
        if cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        )) {
            assert!(CommandProvider::os_keychain_default().is_some());
        }
    }
}
