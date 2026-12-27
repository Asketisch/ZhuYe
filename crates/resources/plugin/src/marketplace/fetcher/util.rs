//! 内部工具 —— 给 fetcher 各实现复用。

use std::path::{Path, PathBuf};

/// 生成 dest 旁边的临时目录路径 —— 用 `.tmp-<nanos>-<seq>` 后缀避免同级并发或同刻调用冲突。
pub(super) fn tmp_sibling(dest: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = dest.file_name().and_then(|s| s.to_str()).unwrap_or("dest");
    // 修复原因/依据：纳秒时间戳在低分辨率时钟下连续调用两次（如 tmp 与 bak）可能撞名，叠加原子序号消除碰撞。
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("{stem}.tmp-{nanos}-{seq}"))
}

/// 截断 stderr 到 `max_bytes`,避免超长输出爆栈。
pub(super) fn truncate_stderr(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        // 找最近的 UTF-8 字符边界,避免截到半截 multi-byte。
        let mut cut = max_bytes;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…(truncated)", &s[..cut])
    }
}

/// 删除文件 / 符号链接或目录（原子替换清理旧备份时复用）。
///
/// 修复原因/依据：此前备份路径无条件调用 `remove_dir_all`，当既有 `dest` 是普通文件或符号链接时
/// 会静默失败并遗留 `.tmp-*` 备份文件。
pub(super) fn remove_path_any(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}
