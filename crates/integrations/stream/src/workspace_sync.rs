//! Workspace Clone/Sync —— Git 仓库克隆到本地 workspace。

use std::path::{Path, PathBuf};
use std::process::Command;

/// Git clone 选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSyncOptions {
    /// 远程 URL。
    pub url: String,
    /// 目标目录(不存在则创建父目录)。
    pub dest: PathBuf,
    /// 可选 branch / tag。
    pub branch: Option<String>,
    /// `--depth` 浅克隆(0 = 全量)。
    pub depth: u32,
}

/// workspace 同步错误。
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceSyncError {
    /// 远程 URL 为空。
    #[error("workspace-sync: url 不能为空")]
    EmptyUrl,
    /// 参数含不安全字符或选项注入。
    #[error("workspace-sync 参数非法: {0}")]
    InvalidArg(String),
    /// 文件系统 I/O 失败(含 git 子进程启动失败)。
    #[error("workspace-sync io: {0}")]
    Io(#[from] std::io::Error),
    /// `git clone` 进程退出非零(stderr 摘要见消息)。
    #[error("git clone 失败: {0}")]
    GitFailed(String),
}

/// 克隆 Git 仓库到 `dest`。
///
/// 使用 `git clone`;失败返回 stderr 摘要。
pub fn clone_repo(opts: &WorkspaceSyncOptions) -> Result<PathBuf, WorkspaceSyncError> {
    let url = opts.url.trim();
    if url.is_empty() {
        return Err(WorkspaceSyncError::EmptyUrl);
    }
    if url.starts_with('-') || url.contains('\0') {
        return Err(WorkspaceSyncError::InvalidArg(
            "url 不能以 '-' 开头或包含 NUL".into(),
        ));
    }
    // 修复原因/依据：限制 Git 协议白名单并显式关闭 ext/file 协议，防 ext:: 任意命令执行与本地文件越权克隆。
    let allowed_scheme = url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
        || url.starts_with("git://")
        || (url.contains('@') && url.contains(':') && !url.contains("://") && !url.contains("::"));
    if !allowed_scheme {
        return Err(WorkspaceSyncError::InvalidArg(format!(
            "不支持的 Git URL 协议: {url}"
        )));
    }
    if let Some(ref b) = opts.branch {
        let bt = b.trim();
        if bt.is_empty() || bt.starts_with('-') || bt.contains('\0') {
            return Err(WorkspaceSyncError::InvalidArg("branch 非法".into()));
        }
    }
    if let Some(parent) = opts.dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "protocol.file.allow=never",
        "clone",
    ]);
    if opts.depth > 0 {
        cmd.arg("--depth").arg(opts.depth.to_string());
    }
    if let Some(ref b) = opts.branch {
        cmd.arg("--branch").arg(b.trim());
    }
    cmd.arg("--").arg(url).arg(&opts.dest);
    let out = cmd.output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(WorkspaceSyncError::GitFailed(err.into_owned()));
    }
    Ok(opts.dest.clone())
}

/// 检查路径是否为 git 仓库。
pub fn is_git_repo(path: &Path) -> bool {
    path.join(".git").exists()
}

pub fn sync_status_line() -> String {
    "workspace-sync: `zhuye workspace clone <url> [--dest DIR]`".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_url_errors() {
        let opts = WorkspaceSyncOptions {
            url: "".into(),
            dest: PathBuf::from("/tmp/x"),
            branch: None,
            depth: 0,
        };
        assert!(clone_repo(&opts).is_err());
    }

    #[test]
    fn is_git_repo_false_for_tmp() {
        assert!(!is_git_repo(Path::new("/tmp/nonexistent-repo-xyz")));
    }
}
