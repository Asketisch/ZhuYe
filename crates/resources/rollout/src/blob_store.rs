//! 内容寻址大对象存储（BlobStore）。
//!
//! 解决 JSONL 16 KiB 字段截断与 ~1 MiB 轮转丢历史问题：超过内联阈值的工具输出、
//! 提示词或二进制附件按 SHA-256 哈希去重写入 `<base>/blobs/<xx>/<sha256>`，
//! 数据库与消息记录中仅保存紧凑 [`zhuye_protocol::BlobRef`] 引用。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use zhuye_protocol::{BlobRef, RolloutError};

/// SQLite 外置大载荷的默认阈值（64 KiB）：超过此字节数的 JSON 记录外置进 BlobStore。
pub const DEFAULT_BLOB_THRESHOLD_BYTES: usize = 64 * 1024;

/// 计算字节切片的 64 位小写 SHA-256 十六进制摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 严格校验 SHA-256 摘要格式（防止路径穿越）。
fn validate_sha256(sha: &str) -> Result<(), RolloutError> {
    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(RolloutError::Storage(format!(
            "非法 Blob SHA-256 摘要（必须为 64 位小写十六进制）：`{sha}`"
        )));
    }
    Ok(())
}

/// 基于磁盘内容寻址的 SHA-256 对象存储。
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    /// 以给定根目录（通常为 `<rollout_base>/blobs`）构造 BlobStore。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 返回 BlobStore 根目录路径。
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, sha256: &str) -> Result<PathBuf, RolloutError> {
        validate_sha256(sha256)?;
        Ok(self.root.join(&sha256[..2]).join(sha256))
    }

    /// 原子写入字节载荷并返回内容寻址引用 [`BlobRef`]（同摘要已存在时直接去重复用）。
    pub fn put_bytes(
        &self,
        bytes: &[u8],
        mime_type: Option<&str>,
        filename: Option<&str>,
    ) -> Result<BlobRef, RolloutError> {
        let sha256 = sha256_hex(bytes);
        let target = self.path_for(&sha256)?;
        if !target.exists() {
            let parent = target.parent().ok_or_else(|| {
                RolloutError::Storage(format!("Blob 路径缺少父目录: {}", target.display()))
            })?;
            fs::create_dir_all(parent)?;
            let tmp_name = format!(".tmp-{}-{}", sha256, uuid::Uuid::new_v4());
            let tmp_path = parent.join(tmp_name);
            let mut f: File = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            drop(f);
            // 修复原因/依据：并发写入相同 SHA-256 对象时 rename 若目标已落盘可直接删除临时文件，
            // 保证内容寻址写入天然幂等无竞态。
            if let Err(err) = fs::rename(&tmp_path, &target) {
                let _ = fs::remove_file(&tmp_path);
                if !target.exists() {
                    return Err(err.into());
                }
            }
        }
        Ok(BlobRef {
            sha256,
            byte_len: bytes.len() as u64,
            mime_type: mime_type.map(str::to_string),
            filename: filename.map(str::to_string),
        })
    }

    /// 原子写入 UTF-8 文本并返回 [`BlobRef`]。
    pub fn put_str(
        &self,
        text: &str,
        mime_type: Option<&str>,
        filename: Option<&str>,
    ) -> Result<BlobRef, RolloutError> {
        self.put_bytes(text.as_bytes(), mime_type, filename)
    }

    /// 按 SHA-256 摘要读取完整字节并校验内容哈希未损坏。
    pub fn get_bytes(&self, sha256: &str) -> Result<Vec<u8>, RolloutError> {
        let path = self.path_for(sha256)?;
        let bytes = fs::read(&path)?;
        let actual = sha256_hex(&bytes);
        if actual != sha256 {
            return Err(RolloutError::Storage(format!(
                "Blob 校验失败（文件被篡改或损坏）：expected={sha256} actual={actual}"
            )));
        }
        Ok(bytes)
    }

    /// 按 SHA-256 摘要读取完整 UTF-8 字符串。
    pub fn get_str(&self, sha256: &str) -> Result<String, RolloutError> {
        let bytes = self.get_bytes(sha256)?;
        String::from_utf8(bytes)
            .map_err(|e| RolloutError::Storage(format!("Blob `{sha256}` 不是合法 UTF-8：{e}")))
    }

    /// 检查给定摘要是否已持久化存在于 BlobStore 中。
    pub fn exists(&self, sha256: &str) -> bool {
        self.path_for(sha256).is_ok_and(|p| p.exists())
    }

    /// 清理未被 `referenced_sha256s` 引用的孤儿 Blob 文件，返回清理个数。
    pub fn gc_unreferenced(
        &self,
        referenced_sha256s: &HashSet<String>,
    ) -> Result<usize, RolloutError> {
        if !self.root.exists() {
            return Ok(0);
        }
        let mut removed = 0usize;
        for bucket in fs::read_dir(&self.root)? {
            let bucket = bucket?;
            let bpath = bucket.path();
            if !bpath.is_dir() {
                continue;
            }
            for item in fs::read_dir(&bpath)? {
                let item = item?;
                let ipath = item.path();
                if !ipath.is_file() {
                    continue;
                }
                let Some(name) = ipath.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with(".tmp-") {
                    // 修复原因/依据：并发 put_bytes 写入中的临时文件尚未 rename，
                    // 仅回收超过宽限期的陈旧残片，防止 GC 误删在途写入。
                    const TMP_GC_GRACE_PERIOD: std::time::Duration =
                        std::time::Duration::from_secs(3600);
                    let is_stale = fs::metadata(&ipath)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|mtime| std::time::SystemTime::now().duration_since(mtime).ok())
                        .is_some_and(|age| age >= TMP_GC_GRACE_PERIOD);
                    if is_stale && fs::remove_file(&ipath).is_ok() {
                        removed += 1;
                    }
                    continue;
                }
                if !referenced_sha256s.contains(name) && fs::remove_file(&ipath).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_store_dedups_and_verifies_six_megabyte_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("blobs"));
        let large = "长文本测试数据-".repeat(400_000); // > 6 MiB UTF-8
        let r1 = store
            .put_str(&large, Some("text/plain"), Some("huge.txt"))
            .unwrap();
        let r2 = store.put_str(&large, Some("text/plain"), None).unwrap();
        assert_eq!(r1.sha256, r2.sha256);
        assert_eq!(r1.byte_len as usize, large.len());
        assert!(store.exists(&r1.sha256));

        let restored = store.get_str(&r1.sha256).unwrap();
        assert_eq!(restored, large, "大于 6 MiB 载荷必须逐字节无损还原");
    }

    #[test]
    fn blob_store_rejects_traversal_and_detects_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("blobs"));
        assert!(store.get_bytes("../etc/passwd").is_err());

        let r = store.put_bytes(b"hello blob", None, None).unwrap();
        let path = store.root().join(&r.sha256[..2]).join(&r.sha256);
        fs::write(&path, b"corrupted!").unwrap();
        assert!(
            store.get_bytes(&r.sha256).is_err(),
            "损坏的 Blob 必须被 SHA-256 检出"
        );
    }

    #[test]
    fn blob_store_gc_removes_only_unreferenced() {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("blobs"));
        let keep = store.put_bytes(b"keep-me", None, None).unwrap();
        let drop_me = store.put_bytes(b"orphan", None, None).unwrap();
        let keep_set: HashSet<String> = [keep.sha256.clone()].into_iter().collect();
        let removed = store.gc_unreferenced(&keep_set).unwrap();
        assert_eq!(removed, 1);
        assert!(store.exists(&keep.sha256));
        assert!(!store.exists(&drop_me.sha256));
    }

    #[test]
    fn blob_store_gc_preserves_recent_tmp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("blobs");
        let store = BlobStore::new(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fresh_tmp = root.join(".tmp-inflight-123");
        std::fs::write(&fresh_tmp, b"partial").unwrap();

        let removed = store.gc_unreferenced(&HashSet::new()).unwrap();
        assert_eq!(removed, 0);
        assert!(
            fresh_tmp.exists(),
            "刚创建的临时文件处于宽限期内，不得被 GC 误删"
        );
    }
}
