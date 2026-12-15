//! JSONL reader / replay 辅助函数。
//!
//! 同时被 [`crate::writer::JsonlRolloutWriter::replay`](转发到
//! [`replay_path`])以及恢复 session 时的 `exec::bootstrap_resume` 使用。

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader};

use zhuye_protocol::{RolloutError, RolloutRecord, ThreadId};

/// 逐行读取 `path` 里的所有 record。
///
/// 行分类(v0.2.1 增强):
/// - 正常 record → push 到输出
/// - 未知 variant(forward-compat,旧 consumer 读 v0.3+ 写入)→ `debug!` + skip
/// - 真正 JSON 损坏(截断 / 非 JSON)→ `warn!` + skip
///
/// 未知 variant 走 debug 是为了避免 v0.2 → v0.3 升级后日志刷屏;且**不打印
/// line 内容**(可能含 prompt/工具结果),防敏感信息泄露到 stderr。
pub async fn replay_path(path: &Path) -> Result<Vec<RolloutRecord>, RolloutError> {
    replay_path_from(path, 0).await
}

/// 从指定字节偏移逐行读取记录,供增量回放复用同一套解析规则。
pub(crate) async fn replay_path_from(
    path: &Path,
    offset: u64,
) -> Result<Vec<RolloutRecord>, RolloutError> {
    let (records, _, _) =
        replay_path_from_incremental(path, offset, ReplayFingerprint::default()).await?;
    Ok(records)
}

/// 单遍流式增量读取与 FNV-1a 指纹累积，消除回放缓存的二次全文件哈希读取。
pub(crate) async fn replay_path_from_incremental(
    path: &Path,
    offset: u64,
    prev_fp: ReplayFingerprint,
) -> Result<(Vec<RolloutRecord>, u64, ReplayFingerprint), RolloutError> {
    let mut out = Vec::new();
    if !path.exists() {
        return Ok((out, 0, ReplayFingerprint::default()));
    }
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(SeekFrom::Start(offset)).await?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut hash = prev_fp.prefix_hash;
    let mut line_aligned = prev_fp.line_aligned;
    let mut end_len = offset;
    loop {
        line.clear();
        // 修复原因:强杀可能把多字节字符截断。逐行读取字节,单条
        // 非法 UTF-8 只影响自身,不能让此前完整的记录一起丢失。
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            break;
        }
        fnv1a_update(&mut hash, &line);
        line_aligned = line.last().copied() == Some(b'\n');
        end_len = end_len.saturating_add(n as u64);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<RolloutRecord>(&line) {
            Ok(r) => out.push(r),
            Err(e) => {
                // serde_json 对未知 enum variant 的错误信息固定包含此字面量
                // (跨 platform 稳定);用于区分 forward-compat 与真损坏。
                if e.to_string().contains("unknown variant") {
                    tracing::debug!(
                        error = %e,
                        "rollout: skip unknown variant (forward-compat)"
                    );
                } else {
                    tracing::warn!(
                        error = %e,
                        "rollout: skip malformed line"
                    );
                }
            }
        }
    }
    Ok((
        out,
        end_len,
        ReplayFingerprint {
            prefix_hash: hash,
            line_aligned,
        },
    ))
}

/// 按时间顺序读取会话的全部保留记录,包括任意日期目录和轮转副本。
pub async fn replay(base: &Path, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
    let paths = session_files(base, session_id)?;
    // 工具执行账本不随对话文件轮转,否则长时间执行可能丢失开始记录。
    // 最后追加使账本成为相同调用阶段的权威顺序;旧会话无此文件时为空。
    let mut candidate_paths = paths.clone();
    if let Some(path) = paths.last()
        && let Some(stem) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.split('.').next())
    {
        candidate_paths.push(path.with_file_name(format!("{stem}.tool-journal")));
    }
    replay_paths(&candidate_paths).await
}

/// [`replay`] 的同步阻塞版 —— 供库门面同步 `ZhuyeBuilder::build()`（或在非 async 上下文）安全回放会话历史，
/// 避免嵌套 `block_on` 触发 Tokio runtime panic。
pub fn replay_blocking(
    base: &Path,
    session_id: ThreadId,
) -> Result<Vec<RolloutRecord>, RolloutError> {
    use std::io::BufRead as _;
    let paths = session_files(base, session_id)?;
    let mut candidate_paths = paths.clone();
    if let Some(path) = paths.last()
        && let Some(stem) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.split('.').next())
    {
        candidate_paths.push(path.with_file_name(format!("{stem}.tool-journal")));
    }
    let mut combined = Vec::new();
    let mut line = Vec::new();
    for path in &candidate_paths {
        if !path.exists() {
            continue;
        }
        let file = std::fs::File::open(path)?;
        let mut reader = std::io::BufReader::new(file);
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<RolloutRecord>(&line) {
                Ok(r) => combined.push(r),
                Err(e) => {
                    if e.to_string().contains("unknown variant") {
                        tracing::debug!(error = %e, "rollout: skip unknown variant (forward-compat)");
                    } else {
                        tracing::warn!(error = %e, "rollout: skip malformed line");
                    }
                }
            }
        }
    }
    Ok(combined)
}

/// 按给定顺序读取记录;调用方负责排序和对账账本位置。
pub(crate) async fn replay_paths(paths: &[PathBuf]) -> Result<Vec<RolloutRecord>, RolloutError> {
    let mut combined = Vec::new();
    for path in paths {
        combined.extend(replay_path(path).await?);
    }
    Ok(combined)
}

const FNV1A_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV1A_PRIME: u64 = 0x100000001b3;

#[inline]
fn fnv1a_update(state: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *state ^= u64::from(b);
        *state = state.wrapping_mul(FNV1A_PRIME);
    }
}

/// 文件状态快照:缓存前缀 FNV-1a 指纹和末尾字节对齐状态，支持增量续算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayFingerprint {
    pub(crate) prefix_hash: u64,
    pub(crate) line_aligned: bool,
}

impl Default for ReplayFingerprint {
    fn default() -> Self {
        Self {
            prefix_hash: FNV1A_OFFSET_BASIS,
            line_aligned: true,
        }
    }
}

pub(crate) fn replay_fingerprint(
    path: &Path,
    prefix_len: u64,
) -> std::io::Result<ReplayFingerprint> {
    let mut file = std::fs::File::open(path)?;
    let line_aligned = if prefix_len == 0 {
        true
    } else {
        file.seek(SeekFrom::Start(prefix_len - 1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        last[0] == b'\n'
    };
    file.seek(SeekFrom::Start(0))?;
    let mut hash = FNV1A_OFFSET_BASIS;
    let mut remaining = prefix_len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        fnv1a_update(&mut hash, &buf[..n]);
        remaining = remaining.saturating_sub(n as u64);
    }
    Ok(ReplayFingerprint {
        prefix_hash: hash,
        line_aligned,
    })
}

/// 同一日期内先读较旧的高编号副本,最后读活跃文件;跨日期按目录升序。
/// 同时支持文件名 thread id 和首行内部 session id 两种入口。
pub(crate) fn session_files(base: &Path, session_id: ThreadId) -> std::io::Result<Vec<PathBuf>> {
    let mut stem = session_id.to_string();
    let mut paths = crate::index::find_files_by_name_prefix(base, &stem)?;
    if paths.is_empty()
        && let Some(path) = crate::index::find_file_by_session_id(base, &session_id)?
        && let Some(name) = path.file_stem().and_then(|s| s.to_str())
    {
        stem = name.split('.').next().unwrap_or(name).to_owned();
        paths = crate::index::find_files_by_name_prefix(base, &stem)?;
    }
    let mut ranked = Vec::new();
    for path in paths {
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let rank = if name == stem {
            0
        } else if let Some(n) = name
            .strip_prefix(&format!("{stem}."))
            .and_then(|n| n.parse::<usize>().ok())
        {
            n
        } else {
            continue;
        };
        ranked.push((
            path.parent().map(Path::to_path_buf),
            std::cmp::Reverse(rank),
            path,
        ));
    }
    ranked.sort();
    Ok(ranked.into_iter().map(|(_, _, path)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use zhuye_protocol::{MessageRole, TurnId};

    #[tokio::test]
    async fn roundtrips_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let mut lines = Vec::new();
        let sid = ThreadId::new();
        let tid = TurnId::new();
        let records = vec![
            RolloutRecord::session_meta(sid, "anthropic/claude"),
            RolloutRecord::message(tid, MessageRole::User, serde_json::json!("hi")),
            RolloutRecord::message(tid, MessageRole::Assistant, serde_json::json!("hello")),
            RolloutRecord::Compaction {
                turn_id: tid,
                strategy: "microcompact".into(),
                removed_count: 5,
                summary: "<summary>...</summary>".into(),
                before_tokens: 0,
                after_tokens: 0,
                context_snapshot: None,
            },
            RolloutRecord::Fork {
                parent_session_id: sid,
                branch_name: "explorer".into(),
                child_session_id: None,
            },
        ];
        for r in &records {
            lines.push(serde_json::to_string(r).unwrap());
        }
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let back = replay_path(&path).await.unwrap();
        assert_eq!(back.len(), records.len());
        for (a, b) in records.iter().zip(back.iter()) {
            assert_eq!(a, b);
        }
    }

    #[tokio::test]
    async fn skips_malformed_lines() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let sid = ThreadId::new();
        let good = serde_json::to_string(&RolloutRecord::session_meta(sid, "m")).unwrap();
        let body = format!("{good}\nnot json\n\n{good}\n");
        std::fs::write(&path, body).unwrap();

        let back = replay_path(&path).await.unwrap();
        assert_eq!(back.len(), 2, "should skip 1 malformed + 1 empty");
    }

    #[tokio::test]
    async fn 跳过强杀留下的半个多字节字符并保留完整记录() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.tool-journal");
        let started = RolloutRecord::ToolExecution {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            call_id: "call-1".into(),
            tool_name: "写入".into(),
            phase: zhuye_protocol::ToolExecutionPhase::Started,
            is_error: None,
            at: chrono::Utc::now(),
        };
        let mut bytes = serde_json::to_vec(&started).unwrap();
        bytes.extend_from_slice(b"\n{\"tool_name\":\"\xe5");
        std::fs::write(&path, bytes).unwrap();

        assert_eq!(replay_path(&path).await.unwrap(), vec![started]);
    }

    #[tokio::test]
    async fn missing_file_returns_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.jsonl");
        let back = replay_path(&path).await.unwrap();
        assert!(back.is_empty());
    }

    /// 未知 variant 应被静默 skip(v0.2.1 行为:走 debug log,不带 line 内容)。
    /// 模拟 v0.3+ 加新 variant,旧 consumer 读 → 不 panic,不报 warn。
    #[tokio::test]
    async fn skips_unknown_variant_silently() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let sid = ThreadId::new();
        let good = serde_json::to_string(&RolloutRecord::session_meta(sid, "m")).unwrap();
        // 模拟 v0.3 加的新 variant;serde_json 解析时报 "unknown variant"。
        let unknown = r#"{"type":"discussion_message","payload":{}}"#;
        let body = format!("{good}\n{unknown}\n{good}\n");
        std::fs::write(&path, body).unwrap();

        let back = replay_path(&path).await.unwrap();
        assert_eq!(back.len(), 2, "should skip 1 unknown variant + 2 known");
    }
}
