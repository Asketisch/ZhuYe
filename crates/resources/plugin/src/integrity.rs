//! 插件缓存目录确定性完整性摘要（SHA-256）。
//!
//! 区别于 `release.rs` 写入的 `checksum_sha256`（`.tar.gz` 归档 provenance 摘要），
//! 本模块计算**解包后目录树**的确定性 SHA-256，供 `PluginRuntime::enable_one`
//! 在加载期重算核对，防止本地缓存被篡改后仍被静默加载。

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::errors::{PluginError, Result};

/// 递归计算 `root` 目录树的确定性 SHA-256（小写 hex）。
///
/// 哈希输入覆盖：按字典序排列的 `/` 分隔相对路径、Unix 可执行位（`0` / `1`）、
/// 文件字节长度及流式文件内容；遇到符号链接立即拒绝以防路径逃逸或 TOCTOU。
pub fn compute_plugin_dir_sha256(root: &Path) -> Result<String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    for (rel, full) in files {
        let meta = fs::symlink_metadata(&full).map_err(|source| PluginError::StateIo {
            path: full.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(PluginError::Validation(format!(
                "插件目录包含符号链接，拒绝计算完整性摘要: {}",
                full.display()
            )));
        }
        let executable = is_executable(&meta);
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(if executable { b"1" } else { b"0" });
        hasher.update([0u8]);
        hasher.update(meta.len().to_le_bytes());
        hasher.update([0u8]);

        let mut f = File::open(&full).map_err(|source| PluginError::StateIo {
            path: full.clone(),
            source,
        })?;
        loop {
            let n = f.read(&mut buf).map_err(|source| PluginError::StateIo {
                path: full.clone(),
                source,
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|source| PluginError::StateIo {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| PluginError::StateIo {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|source| PluginError::StateIo {
            path: path.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(PluginError::Validation(format!(
                "插件目录包含符号链接，拒绝计算完整性摘要: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| PluginError::Validation("无法计算相对插件路径".into()))?;
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((normalized, path));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_sha256_detects_tampering_and_is_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plugin.toml"), "name = \"demo\"\n").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), "hello").unwrap();

        let h1 = compute_plugin_dir_sha256(dir.path()).unwrap();
        let h2 = compute_plugin_dir_sha256(dir.path()).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        // 篡改内容后摘要必须改变
        std::fs::write(dir.path().join("sub/a.txt"), "evil!").unwrap();
        let h3 = compute_plugin_dir_sha256(dir.path()).unwrap();
        assert_ne!(h1, h3);

        // 新增文件后摘要必须改变
        std::fs::write(dir.path().join("extra.sh"), "echo pwn").unwrap();
        let h4 = compute_plugin_dir_sha256(dir.path()).unwrap();
        assert_ne!(h3, h4);
    }

    #[cfg(unix)]
    #[test]
    fn dir_sha256_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "ok").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link.txt")).unwrap();
        assert!(compute_plugin_dir_sha256(dir.path()).is_err());
    }
}
