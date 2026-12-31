//! 按大小轮转的 JSONL rollout writer。
//!
//! 一个 [`JsonlRolloutWriter`] 实例绑定一个 [`ThreadId`],把记录写到
//! `<base>/YYYY/MM/DD/<thread_id>.jsonl`。当文件超过
//! [`crate::types::ROTATE_AFTER_BYTES`] 时触发无损轮转:
//!
//! 1. 关闭当前文件。
//! 2. 探测当前目录最大历史分片编号 `M`，依次将 `<id>.M.jsonl → <id>.(M+1).jsonl`、
//!    ……、`<id>.1.jsonl → <id>.2.jsonl`、`<id>.jsonl → <id>.1.jsonl` 整体后移一位，
//!    **无损保留全部历史分片**（不再截断删除旧副本）。
//! 3. 重新打开一份新的 `<id>.jsonl`,并**重写 `SessionMeta` 行**。
//!
//! # 为什么轮转时要重写 `SessionMeta`
//!
//! session 索引(`crate::index::parse_first_session_meta`)要求
//! 每个 `<id>[.N].jsonl` 文件的第一行必须是 `SessionMeta`。`SessionMeta`
//! 在 thread 生命周期里通常由 `submission_loop` 一次性产出;
//! 若不在轮转时重写,每次轮转新开的活跃 `<id>.jsonl` 首行就会是 `Message`,
//! 导致索引与恢复扫描退化。为维持「首行 = SessionMeta」不变量,
//! writer 在首次见到 `SessionMeta` 时缓存之,每份轮转新文件
//! 都把这条 meta 重新写到首行。
//!
//! 并发:用 `parking_lot::Mutex` 串行化所有写操作,确保 writer
//! 满足 `Send + Sync`,可以安全地放在 `Arc` 后面共享。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use parking_lot::Mutex;

use crate::path::session_path_at;
use crate::redact::serialize_redacted;
use crate::types::ROTATE_AFTER_BYTES;
use chrono::{DateTime, Utc};
use zhuye_protocol::{RolloutError, RolloutRecord, RolloutRecorder, SessionInfo, ThreadId, TurnId};

fn open_jsonl_for_append(path: &Path) -> std::io::Result<(File, u64)> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    let mut size = file.metadata()?.len();
    // 修复原因:强杀可能留下半行,直接续写会把第一条新记录拼进残片。
    // 补分隔符即可,保留可解析但缺少结尾换行的旧记录。
    if size > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
            size = size.saturating_add(1);
        }
    }
    Ok((file, size))
}

/// 缓存的 `SessionMeta` 快照,用于轮转时重写。`session_id` 直接挂在
/// [`JsonlRolloutWriter`] 上;此处只缓存 `model` + `started_at` 以便
/// `rotate()` 能合成一份 `SessionMeta`,写入新打开文件的首行
/// (不变量含义见模块级 doc)。
///
/// v1.x:增加 `workspace` 与 `parent_session_id` 缓存 —— 轮转时完整带到新文件首行,
/// 保证索引层 `SessionInfo.workspace` 与子会话父子归属在轮转后仍可命中。
#[derive(Clone)]
struct CachedSessionMeta {
    model: String,
    started_at: DateTime<Utc>,
    parent_session_id: Option<ThreadId>,
    workspace: Option<String>,
}

/// 内部可变状态,由外层 `Mutex` 保护。
struct Inner {
    current_path: Option<PathBuf>,
    /// 当 `current_path` 为 `Some` 时,本字段恒为 `Some`;
    /// 缓冲区在每次 `record()` 调用时都 flush,因此进程崩溃
    /// 至多丢失一条记录。
    writer: Option<BufWriter<File>>,
    current_size: u64,
    /// 在第一条 `SessionMeta` 记录流过 `record()` 时被设置。
    /// `rotate()` 用它把同一份 meta 重写到新文件首行,
    /// 以保证索引的「首行 = SessionMeta」契约。
    /// 在见到 `SessionMeta` 之前为 `None`(此时轮转是 no-op)。
    session_meta: Option<CachedSessionMeta>,
    /// 最近一次提示词选择，轮转后保留以支持会话恢复。
    prompt_selection: Option<Option<zhuye_protocol::PromptSelection>>,
    /// 当前打开文件的设备与 inode 标识,用于检测外部截断或替换后重开。
    file_id: Option<(u64, u64)>,
    /// 缓存的工具执行账本缓冲写入器（每次 ToolExecution 仍立即 flush，避免重复 open/seek）。
    journal_writer: Option<(PathBuf, BufWriter<File>)>,
}

fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// 从已有会话文件按顺序扫描缓存 `SessionMeta` 与最新 `PromptSelectionChanged`。
///
/// 修复原因/依据:此前直接对匹配路径调用 `File::open` + `BufReader::lines()`,当路径
/// 指向 `/dev/full` 或 `/dev/zero` 这类无 EOF / 无换行符的字符设备(如 Linux 下的
/// `ENOSPC` 故障注入测试)时,`lines()` 会无限读取零字节直至触发 OOM 击杀进程。
/// 现仅扫描普通文件(`is_file()`)并按当前文件长度设读取上限。
fn recover_cached_header(
    files: &[PathBuf],
    meta_out: &mut Option<CachedSessionMeta>,
    selection_out: &mut Option<Option<zhuye_protocol::PromptSelection>>,
) {
    use std::io::BufRead;
    let max_scan_bytes = ROTATE_AFTER_BYTES.saturating_mul(2).max(1024 * 1024);
    for path in files {
        let Ok(path_meta) = fs::metadata(path) else {
            continue;
        };
        if !path_meta.is_file() {
            continue;
        }
        let Ok(file) = File::open(path) else {
            continue;
        };
        let Ok(file_meta) = file.metadata() else {
            continue;
        };
        if !file_meta.is_file() {
            continue;
        }
        let cap = file_meta.len().min(max_scan_bytes);
        let reader = std::io::BufReader::new(file.take(cap));
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<RolloutRecord>(&line) else {
                continue;
            };
            match rec {
                RolloutRecord::SessionMeta {
                    model,
                    started_at,
                    parent_session_id,
                    workspace,
                    ..
                } if meta_out.is_none() => {
                    *meta_out = Some(CachedSessionMeta {
                        model,
                        started_at,
                        parent_session_id,
                        workspace,
                    });
                }
                RolloutRecord::PromptSelectionChanged { selection } => {
                    *selection_out = Some(selection);
                }
                _ => {}
            }
        }
    }
}

/// 持久化 JSONL writer,一个 thread 一份。
pub struct JsonlRolloutWriter {
    base_dir: PathBuf,
    session_id: ThreadId,
    inner: Mutex<Inner>,
    replay_cache: Mutex<ReplayCache>,
}

#[derive(Default)]
struct ReplayCache {
    session_id: Option<ThreadId>,
    records: Vec<RolloutRecord>,
    paths: Vec<PathBuf>,
    fingerprints: Vec<crate::reader::ReplayFingerprint>,
    lengths: Vec<u64>,
}

impl std::fmt::Debug for JsonlRolloutWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlRolloutWriter")
            .field("base_dir", &self.base_dir)
            .field("session_id", &self.session_id)
            .finish()
    }
}

impl JsonlRolloutWriter {
    /// 构造一个以 `base_dir` 为根的 writer。第一次 `record()` 调用会
    /// 惰性创建按日期划分的目录。
    pub fn new(base_dir: impl Into<PathBuf>, session_id: ThreadId) -> Self {
        Self {
            base_dir: base_dir.into(),
            session_id,
            inner: Mutex::new(Inner {
                current_path: None,
                writer: None,
                current_size: 0,
                session_meta: None,
                prompt_selection: None,
                file_id: None,
                journal_writer: None,
            }),
            replay_cache: Mutex::new(ReplayCache::default()),
        }
    }

    fn ensure_open(&self, g: &mut Inner) -> std::io::Result<()> {
        if let Some(current) = g.current_path.as_ref() {
            // 修复原因/依据:外部调用 `index::truncate_session_after_turn` 后文件长度会收缩(或
            // 被 rename 更换 inode);若不重开与校准 `current_size`,活跃 writer 的
            // 句柄可能继续写入已 unlink 的旧 inode(或按虚高 size 过早触发轮转)。
            if let Ok(meta) = fs::metadata(current) {
                let disk_id = file_identity(&meta);
                let disk_len = meta.len();
                let inode_changed =
                    disk_id.is_some() && g.file_id.is_some() && disk_id != g.file_id;
                if !inode_changed && disk_len >= g.current_size {
                    return Ok(());
                }
                if let Some(mut w) = g.writer.take() {
                    let _ = w.flush();
                }
                let (file, size) = open_jsonl_for_append(current)?;
                g.file_id = file.metadata().ok().and_then(|m| file_identity(&m));
                g.writer = Some(BufWriter::new(file));
                g.current_size = size;
                return Ok(());
            }
            return Ok(());
        }
        let existing = crate::reader::session_files(&self.base_dir, self.session_id)?;
        // 修复原因/依据:恢复既有会话时可能直接追加记录而不重写 `SessionMeta`;
        // 若不从既有文件回填 `session_meta`,超过 `MAX_ROTATED_FILES` 次轮转后
        // 新文件首行缺少 `SessionMeta`,会话会从索引列表消失。
        if !existing.is_empty() && (g.session_meta.is_none() || g.prompt_selection.is_none()) {
            recover_cached_header(&existing, &mut g.session_meta, &mut g.prompt_selection);
        }
        // 恢复旧会话时继续写原日期目录,避免同一会话被拆成多份活跃文件。
        let path = existing
            .last()
            .and_then(|path| {
                let name = path.file_stem()?.to_str()?.split('.').next()?;
                Some(path.with_file_name(format!("{name}.jsonl")))
            })
            .unwrap_or_else(|| {
                session_path_at(&self.base_dir, self.session_id, chrono::Utc::now())
            });
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let (file, size) = open_jsonl_for_append(&path)?;
        g.file_id = file.metadata().ok().and_then(|m| file_identity(&m));
        g.writer = Some(BufWriter::new(file));
        g.current_path = Some(path);
        g.current_size = size;
        Ok(())
    }

    fn rotate(g: &mut Inner, session_id: ThreadId) -> std::io::Result<()> {
        let Some(current) = g.current_path.take() else {
            return Ok(());
        };
        // Flush + drop writer,让 rename 作用在已关闭的文件上。
        if let Some(mut w) = g.writer.take() {
            w.flush()?;
        }

        let Some(stem) = current
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
        else {
            return Ok(());
        };
        let Some(parent) = current.parent() else {
            return Ok(());
        };

        let raw_stem = stem.trim_end_matches(".jsonl");
        let prefix = format!("{raw_stem}.");
        // 无损保留全部历史分片：探测当前目录已有最大分片编号后整体后移一位，不再删除旧分片。
        let max_existing = fs::read_dir(parent)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix(&prefix)?
                    .strip_suffix(".jsonl")?
                    .parse::<usize>()
                    .ok()
            })
            .max()
            .unwrap_or(0);
        for n in (1..=max_existing.saturating_add(1)).rev() {
            let src = if n == 1 {
                current.clone()
            } else {
                parent.join(format!("{raw_stem}.{}.jsonl", n - 1))
            };
            let dst = parent.join(format!("{raw_stem}.{n}.jsonl"));
            if src.exists() {
                if dst.exists() {
                    fs::remove_file(&dst)?;
                }
                fs::rename(&src, &dst)?;
            }
        }

        // 在原路径重新打开一份新文件。
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&current)?;
        g.file_id = file.metadata().ok().and_then(|m| file_identity(&m));
        g.writer = Some(BufWriter::new(file));
        g.current_path = Some(current);
        g.current_size = 0;

        // 把 `SessionMeta` 重写为第一行,使新打开的文件满足索引的
        // 「首行 = SessionMeta」契约。否则每份轮转文件都会以
        // `Message` 开头,经过足够多次轮转后 session 会从
        // `/session` 中消失。
        if let Some(meta) = g.session_meta.clone() {
            let line = serialize_redacted(&RolloutRecord::SessionMeta {
                session_id,
                model: meta.model,
                started_at: meta.started_at,
                parent_session_id: meta.parent_session_id,
                workspace: meta.workspace,
            })?;
            if let Some(w) = g.writer.as_mut() {
                writeln!(w, "{line}")?;
                w.flush()?;
            }
            // 把刚写入的 meta 行大小计入(字符串字节数 + 换行)。
            g.current_size = g.current_size.saturating_add(line.len() as u64 + 1);
            if let Some(selection) = g.prompt_selection.clone() {
                let line =
                    serialize_redacted(&RolloutRecord::PromptSelectionChanged { selection })?;
                if let Some(writer) = g.writer.as_mut() {
                    writeln!(writer, "{line}")?;
                    writer.flush()?;
                }
                g.current_size = g.current_size.saturating_add(line.len() as u64 + 1);
            }
        }
        Ok(())
    }
}

#[async_trait]
impl RolloutRecorder for JsonlRolloutWriter {
    fn supports_strict_tool_journal(&self) -> bool {
        true
    }

    async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError> {
        let line = serialize_redacted(&r)?;
        let line_bytes = line.len() as u64 + 1; // +1 是换行符

        let mut g = self.inner.lock();
        // 在首次见到 `SessionMeta` 时缓存之,以便 `rotate()` 能把同一份
        // meta 写到每份轮转文件的首行。只保留第一次出现
        // (引擎每个 thread 只发一次 SessionMeta)。
        if g.session_meta.is_none()
            && let RolloutRecord::SessionMeta {
                model,
                started_at,
                parent_session_id,
                workspace,
                ..
            } = &r
        {
            g.session_meta = Some(CachedSessionMeta {
                model: model.clone(),
                started_at: *started_at,
                parent_session_id: *parent_session_id,
                workspace: workspace.clone(),
            });
        }

        Self::ensure_open(self, &mut g)?;
        if let Some(w) = g.writer.as_mut() {
            writeln!(w, "{}", line)?;
            w.flush()?;
        }
        g.current_size = g.current_size.saturating_add(line_bytes);
        if let RolloutRecord::PromptSelectionChanged { selection } = &r {
            g.prompt_selection = Some(selection.clone());
        }

        if g.current_size >= ROTATE_AFTER_BYTES {
            Self::rotate(&mut g, self.session_id)?;
        }
        if matches!(&r, RolloutRecord::ToolExecution { .. }) {
            // 修复原因:工具可能跨越多次轮转,仅写主 JSONL 会在仍执行时
            // 被淘汰。账本不随对话轮转,且须在返回成功前刷出。
            // 主文件先写:若它失败,账本中的开始项仍是权威的未结清状态。
            let path = g
                .current_path
                .as_ref()
                .ok_or(RolloutError::NoActiveFile)?
                .with_extension("tool-journal");
            let need_open = g
                .journal_writer
                .as_ref()
                .is_none_or(|(cached, _)| cached != &path);
            if need_open {
                let (file, _) = open_jsonl_for_append(&path)?;
                g.journal_writer = Some((path, BufWriter::new(file)));
            }
            if let Some((_, journal)) = g.journal_writer.as_mut() {
                writeln!(journal, "{line}")?;
                journal.flush()?;
            }
        }
        Ok(())
    }

    async fn replay(&self, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        let paths = crate::reader::session_files(&self.base_dir, session_id)?;
        let mut replay_paths = paths.clone();
        if let Some(path) = paths.last()
            && let Some(stem) = session_stem_from_path(path)
        {
            let journal = path.with_file_name(format!("{stem}.tool-journal"));
            // 修复原因:账本可能在会话中途创建;只有实际存在时才纳入缓存路径,
            // 文件出现后路径集合变化会触发全量回放。
            if journal.exists() {
                replay_paths.push(journal);
            }
        }
        let lengths: Vec<_> = replay_paths
            .iter()
            .map(|path| std::fs::metadata(path).map_or(0, |m| m.len()))
            .collect();
        // 仅持锁提取元数据快照，避免在 Mutex 临界区内执行同步磁盘哈希 IO。
        let candidate = {
            let cache = self.replay_cache.lock();
            let reusable = cache.session_id == Some(session_id)
                && cache.paths == replay_paths
                && cache.lengths.len() == lengths.len()
                && cache.fingerprints.len() == lengths.len()
                && cache
                    .lengths
                    .iter()
                    .zip(&lengths)
                    .all(|(old, new)| new >= old);
            if reusable {
                Some((cache.lengths.clone(), cache.fingerprints.clone()))
            } else {
                None
            }
        };
        let verified_prev = if let Some((old_lengths, old_fps)) = candidate {
            let disk_fps = replay_paths
                .iter()
                .zip(&old_lengths)
                .map(|(path, len)| crate::reader::replay_fingerprint(path, *len).ok())
                .collect::<Option<Vec<_>>>();
            let matches_prefix = disk_fps.as_ref() == Some(&old_fps)
                && old_lengths
                    .iter()
                    .zip(&lengths)
                    .zip(&old_fps)
                    .all(|((old, new), fp)| old == new || fp.line_aligned);
            if matches_prefix {
                let cache = self.replay_cache.lock();
                if cache.session_id == Some(session_id)
                    && cache.paths == replay_paths
                    && cache.lengths == old_lengths
                    && cache.fingerprints == old_fps
                {
                    if lengths == old_lengths {
                        return Ok(cache.records.clone());
                    }
                    Some((cache.records.clone(), old_lengths, old_fps))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some((mut records, old_lengths, mut new_fps)) = verified_prev {
            let mut new_lengths = old_lengths.clone();
            for idx in 0..replay_paths.len() {
                if lengths[idx] == old_lengths[idx] {
                    continue;
                }
                let (delta, end_len, updated_fp) = crate::reader::replay_path_from_incremental(
                    &replay_paths[idx],
                    old_lengths[idx],
                    new_fps[idx],
                )
                .await?;
                records.extend(delta);
                new_lengths[idx] = end_len;
                new_fps[idx] = updated_fp;
            }
            let mut cache = self.replay_cache.lock();
            if cache.session_id == Some(session_id) && cache.paths == replay_paths {
                cache.records = records.clone();
                cache.lengths = new_lengths;
                cache.fingerprints = new_fps;
            }
            return Ok(records);
        }
        // 冷路径：单遍流式读取同时构建 records + 精确长度与 FNV-1a 指纹。
        let mut records = Vec::new();
        let mut new_lengths = Vec::with_capacity(replay_paths.len());
        let mut fingerprints = Vec::with_capacity(replay_paths.len());
        for path in &replay_paths {
            let (recs, end_len, fp) = crate::reader::replay_path_from_incremental(
                path,
                0,
                crate::reader::ReplayFingerprint::default(),
            )
            .await?;
            records.extend(recs);
            new_lengths.push(end_len);
            fingerprints.push(fp);
        }
        let mut cache = self.replay_cache.lock();
        *cache = ReplayCache {
            session_id: Some(session_id),
            records: records.clone(),
            paths: replay_paths,
            fingerprints,
            lengths: new_lengths,
        };
        Ok(records)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        Ok(crate::index::list_sessions(&self.base_dir)?)
    }

    /// 破坏性回退:`to_turn_id`(含)及其后的记录全部丢弃,只保留之前的。
    /// `None` = 丢弃最后一个 turn。
    ///
    /// # 流程(全在 `inner` mutex 内,同步 IO)
    /// 1. 按时间顺序汇总当前会话全部文件(`.N.jsonl` 轮转副本到活跃 `.jsonl`)。
    /// 2. 定位 `to_turn_id` 首次出现的文件 `k` 与行索引(含跨文件回退)。
    /// 3. 未找到目标 turn → no-op,返回 0。
    /// 4. **备份**:为受影响文件分别写 `<stem>.rewind-<unix_ts>.bak`。
    /// 5. 原地重写 `k`,删除中间轮转副本 `(k+1)..active`,活跃文件仅保留头部 `SessionMeta`。
    /// 6. 重开活跃文件的 `BufWriter`,清空 `replay_cache`,返回被丢弃的 `Message` 记录数。
    async fn truncate_after(&self, to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError> {
        let dropped = {
            let mut g = self.inner.lock();
            Self::ensure_open(self, &mut g)?;
            self.truncate_inner(&mut g, to_turn_id)?
        };
        if dropped > 0 {
            *self.replay_cache.lock() = ReplayCache::default();
        }
        Ok(dropped)
    }

    async fn flush(&self) -> Result<(), RolloutError> {
        let mut g = self.inner.lock();
        if let Some(w) = g.writer.as_mut() {
            w.flush()?;
            w.get_ref().sync_data()?;
        }
        if let Some((_, jw)) = g.journal_writer.as_mut() {
            jw.flush()?;
            jw.get_ref().sync_data()?;
        }
        Ok(())
    }

    async fn fork_session(
        &self,
        source_session_id: ThreadId,
        target_session_id: ThreadId,
        up_to_turn_id: Option<TurnId>,
        branch_name: &str,
        git_commit_sha: Option<&str>,
    ) -> Result<usize, RolloutError> {
        // 确保缓冲先刷盘再执行同步 JSONL 前缀复制。
        self.flush().await?;
        let base = self.base_dir.clone();
        let branch = branch_name.to_string();
        let sha = git_commit_sha.map(str::to_string);
        tokio::task::spawn_blocking(move || -> Result<usize, RolloutError> {
            crate::index::fork_session_with_id_up_to(
                &base,
                source_session_id,
                target_session_id,
                &branch,
                up_to_turn_id.as_ref(),
            )?;
            let marker = RolloutRecord::SessionForked {
                parent_session_id: source_session_id,
                child_session_id: target_session_id,
                fork_turn_id: up_to_turn_id,
                branch_name: branch,
                git_commit_sha: sha,
                at: chrono::Utc::now(),
            };
            if let Some(child_path) = crate::index::find_session_path(&base, target_session_id)
                && let Ok(line) = crate::redact::serialize_redacted(&marker)
                && let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(child_path)
            {
                use std::io::Write;
                let _ = writeln!(f, "{line}");
            }
            if let Some(parent_path) = crate::index::find_session_path(&base, source_session_id)
                && let Ok(line) = crate::redact::serialize_redacted(&marker)
                && let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(parent_path)
            {
                use std::io::Write;
                let _ = writeln!(f, "{line}");
            }
            let recs = crate::reader::replay_blocking(&base, target_session_id)?;
            Ok(recs.len())
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn save_pending_interaction(
        &self,
        interaction: &zhuye_protocol::PendingInteraction,
        _turn_id: Option<TurnId>,
    ) -> Result<(), RolloutError> {
        self.record(RolloutRecord::InteractionRequest {
            request_id: interaction.request_id.clone(),
            kind: interaction.kind.clone(),
            summary: interaction.summary.clone(),
            created_at_ms: interaction.created_at_ms,
            expires_at_ms: interaction.expires_at_ms,
            payload: interaction.payload.clone(),
        })
        .await
    }

    async fn mark_interaction_resolved(
        &self,
        request_id: &str,
        outcome: zhuye_protocol::InteractionOutcome,
    ) -> Result<(), RolloutError> {
        self.record(RolloutRecord::InteractionResolution {
            request_id: request_id.to_string(),
            outcome,
            at: chrono::Utc::now(),
        })
        .await
    }

    async fn load_pending_interactions(
        &self,
        session_id: ThreadId,
    ) -> Result<Vec<zhuye_protocol::PendingInteraction>, RolloutError> {
        let records = self.replay(session_id).await?;
        let mut pending: std::collections::HashMap<String, zhuye_protocol::PendingInteraction> =
            std::collections::HashMap::new();
        for rec in records {
            match rec {
                RolloutRecord::InteractionRequest {
                    request_id,
                    kind,
                    summary,
                    created_at_ms,
                    expires_at_ms,
                    payload,
                } => {
                    pending.insert(
                        request_id.clone(),
                        zhuye_protocol::PendingInteraction {
                            request_id,
                            kind,
                            summary,
                            created_at_ms,
                            expires_at_ms,
                            payload,
                        },
                    );
                }
                RolloutRecord::InteractionResolution { request_id, .. } => {
                    pending.remove(&request_id);
                }
                _ => {}
            }
        }
        let mut out: Vec<_> = pending.into_values().collect();
        out.sort_by_key(|p| p.created_at_ms);
        Ok(out)
    }
}

impl JsonlRolloutWriter {
    /// `truncate_after` 的同步核心,持有 `inner` 锁的调用方使用。
    /// 支持跨已轮转 `.N.jsonl` 文件的截断并维持活跃 `.jsonl` 首行 `SessionMeta` 不变量。
    fn truncate_inner(
        &self,
        g: &mut Inner,
        to_turn_id: Option<&TurnId>,
    ) -> Result<usize, RolloutError> {
        let current = g.current_path.clone().ok_or(RolloutError::NoActiveFile)?;
        if let Some(mut w) = g.writer.take() {
            let _ = w.flush();
        }
        if let Some((_, mut jw)) = g.journal_writer.take() {
            let _ = jw.flush();
        }

        let res = (|| -> Result<usize, RolloutError> {
            let mut paths = crate::reader::session_files(&self.base_dir, self.session_id)?;
            if !paths.iter().any(|p| p == &current) {
                paths.push(current.clone());
            }
            truncate_session_files(&paths, to_turn_id)
        })();

        // 无论截断成功或失败,均恢复 `writer` 与 `current_size` 以维持 `Inner` 不变量。
        if let Ok((file, size)) = open_jsonl_for_append(&current) {
            g.file_id = file.metadata().ok().and_then(|m| file_identity(&m));
            g.writer = Some(BufWriter::new(file));
            g.current_size = size;
        }
        res
    }
}

/// 跨会话全部 JSONL 文件(旧 `.N.jsonl` 轮转副本 → 新活跃 `.jsonl`)执行截断。
/// 返回被丢弃的 `Message` 记录总数;未找到目标 turn 时 no-op 返回 0。
pub(crate) fn truncate_session_files(
    paths: &[PathBuf],
    to_turn_id: Option<&TurnId>,
) -> Result<usize, RolloutError> {
    if paths.is_empty() {
        return Ok(0);
    }
    let contents: Vec<String> = paths
        .iter()
        .map(std::fs::read_to_string)
        .collect::<Result<_, _>>()?;

    let Some(target_tid) = resolve_target_turn_id(&contents, to_turn_id) else {
        return Ok(0);
    };

    // 从最旧文件到最新文件查找首个出现 `target_tid` 的位置(单 turn 可能跨轮转边界)。
    let Some((hit_idx, kept, dropped_in_hit)) = contents
        .iter()
        .enumerate()
        .find_map(|(idx, body)| truncate_content(body, Some(&target_tid)).map(|r| (idx, r.0, r.1)))
    else {
        return Ok(0);
    };

    let active_idx = paths.len() - 1;
    let mut total_dropped = dropped_in_hit;
    let mut dropped_turn_ids = collect_dropped_turn_ids(&contents[hit_idx], Some(&target_tid));

    write_backup(&paths[hit_idx], &contents[hit_idx])?;
    rewrite_file_in_place(&paths[hit_idx], &kept)?;

    if hit_idx < active_idx {
        for j in (hit_idx + 1)..active_idx {
            write_backup(&paths[j], &contents[j])?;
            total_dropped += count_messages(&contents[j]);
            dropped_turn_ids.extend(collect_all_turn_ids(&contents[j]));
            fs::remove_file(&paths[j])?;
        }
        write_backup(&paths[active_idx], &contents[active_idx])?;
        total_dropped += count_messages(&contents[active_idx]);
        dropped_turn_ids.extend(collect_all_turn_ids(&contents[active_idx]));
        let header = extract_active_header(&contents);
        rewrite_file_in_place(&paths[active_idx], &header)?;
    }

    // 修复原因/依据：严格工具账本 `<stem>.tool-journal` 不随主文件轮转，若仅截断
    // `.jsonl`，下次回放仍会从账本中复活已回退回合的工具记录；此处同步截断同会话账本。
    dropped_turn_ids.insert(target_tid);
    truncate_tool_journal_if_present(&paths[active_idx], &dropped_turn_ids)?;

    Ok(total_dropped)
}

fn collect_dropped_turn_ids(content: &str, to_turn_id: Option<&TurnId>) -> HashSet<TurnId> {
    let mut lines: Vec<(&str, Option<TurnId>, bool)> = Vec::new();
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        let (turn_id, is_message) = parse_line_meta(trimmed);
        lines.push((trimmed, turn_id, is_message));
    }
    let Some(cut_idx) = locate_cut(&lines, to_turn_id) else {
        return HashSet::new();
    };
    lines[cut_idx..]
        .iter()
        .filter_map(|(_, tid, _)| *tid)
        .collect()
}

fn collect_all_turn_ids(content: &str) -> HashSet<TurnId> {
    content
        .lines()
        .filter_map(|line| parse_line_meta(line).0)
        .collect()
}

/// 从 `<stem>[.<N>].jsonl` 文件名中提取完整会话 stem（保留 stem 内部点号）。
fn session_stem_from_path(path: &Path) -> Option<&str> {
    let file_name = path.file_name()?.to_str()?;
    let without_jsonl = file_name.strip_suffix(".jsonl")?;
    if let Some((base, suffix)) = without_jsonl.rsplit_once('.')
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(base);
    }
    Some(without_jsonl)
}

fn truncate_tool_journal_if_present(
    active_path: &Path,
    dropped_turn_ids: &HashSet<TurnId>,
) -> Result<(), RolloutError> {
    // 修复原因/依据：此前使用 split('.').next() 会截断包含点号的会话文件名 stem，导致账本定位错误。
    let Some(stem) = session_stem_from_path(active_path) else {
        return Ok(());
    };
    let journal_path = active_path.with_file_name(format!("{stem}.tool-journal"));
    if !journal_path.exists() {
        return Ok(());
    }
    let journal_body = std::fs::read_to_string(&journal_path)?;
    let mut cut_idx: Option<usize> = None;
    let mut lines = Vec::new();
    for (idx, line) in journal_body.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_end_matches('\n');
        let (tid, _) = parse_line_meta(trimmed);
        if cut_idx.is_none()
            && let Some(t) = tid
            && dropped_turn_ids.contains(&t)
        {
            cut_idx = Some(idx);
        }
        lines.push(trimmed);
    }
    if let Some(cut) = cut_idx {
        let mut kept = String::new();
        for line in &lines[..cut] {
            kept.push_str(line);
            kept.push('\n');
        }
        write_backup(&journal_path, &journal_body)?;
        rewrite_file_in_place(&journal_path, &kept)?;
    }
    Ok(())
}

fn resolve_target_turn_id(contents: &[String], to_turn_id: Option<&TurnId>) -> Option<TurnId> {
    if let Some(tid) = to_turn_id {
        return Some(*tid);
    }
    // `None` 时从最新文件倒序找最后一个拥有 turn_id 的 turn。
    for body in contents.iter().rev() {
        if let Some(tid) = body.lines().rev().find_map(|line| parse_line_meta(line).0) {
            return Some(tid);
        }
    }
    None
}

fn count_messages(content: &str) -> usize {
    content
        .lines()
        .filter(|line| parse_line_meta(line).1)
        .count()
}

fn line_type(line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .get("type")?
        .as_str()
        .map(str::to_owned)
}

fn extract_active_header(contents: &[String]) -> String {
    let mut out = String::new();
    let active_body = contents.last().map_or("", String::as_str);
    let mut has_meta = false;
    for line in active_body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match line_type(trimmed).as_deref() {
            Some("session_meta") => {
                out.push_str(trimmed);
                out.push('\n');
                has_meta = true;
            }
            Some("prompt_selection_changed") if has_meta => {
                out.push_str(trimmed);
                out.push('\n');
            }
            _ => break,
        }
    }
    if !has_meta {
        for body in contents {
            if let Some(meta_line) = body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && line_type(l).as_deref() == Some("session_meta"))
            {
                return format!("{meta_line}\n");
            }
        }
    }
    out
}

fn rewrite_file_in_place(path: &Path, kept: &str) -> std::io::Result<()> {
    // 原地截断重写以保留 inode,让同一进程内持有 `O_APPEND` 句柄的调用方持续生效。
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(kept.as_bytes())?;
    file.set_len(kept.len() as u64)?;
    file.flush()
}

/// `truncate_inner` 与跨文件 [`truncate_session_files`] 共享的纯核心:
/// 全文解析 → 定位截断行(`to_turn_id` 含)→ 返回 `(保留文本, 丢弃的
/// Message 记录数)`。空文件或未找到目标 turn → `None`(调用方 no-op)。
fn truncate_content(content: &str, to_turn_id: Option<&TurnId>) -> Option<(String, usize)> {
    if content.is_empty() {
        return None;
    }

    // 每个 entry:(line_str, turn_id 若有, 是否 Message)。
    let mut lines: Vec<(&str, Option<TurnId>, bool)> = Vec::new();
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        let (turn_id, is_message) = parse_line_meta(trimmed);
        lines.push((trimmed, turn_id, is_message));
    }

    // 定位截断行索引(该行及其后全部丢弃)。
    let cut_idx = locate_cut(&lines, to_turn_id)?;

    // 保留 cut_idx 之前的行 + 结尾换行。
    let mut kept = String::new();
    let mut dropped_messages = 0usize;
    for (i, (line, _, is_message)) in lines.iter().enumerate() {
        if i < cut_idx {
            kept.push_str(line);
            kept.push('\n');
        } else if *is_message {
            dropped_messages += 1;
        }
    }
    Some((kept, dropped_messages))
}

/// 解析一行 JSONL,返回 (该行关联的 turn_id 若有, 是否为 Message 记录)。
/// turn_id 来自 Message/Compaction/Checkpoint/Rewind 变体。
fn parse_line_meta(line: &str) -> (Option<TurnId>, bool) {
    // 用 serde_json::Value 解包,避免对全枚举 from_str 的
    // 版本/变体耦合。
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return (None, false);
    };
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let is_message = ty == "message";
    let turn_id = v.get("turn_id").and_then(|t| t.as_str()).and_then(|s| {
        // 解析失败(malformed)→ None,与 reader 的宽容策略一致。
        TurnId::parse_str(s).ok()
    });
    (turn_id, is_message)
}

/// 在已解析的行列表里定位截断行索引。
/// `Some(tid)` → 第一行 turn_id == tid 的索引。
/// `None` → 最后一个有 turn_id 的 turn 的「首行」索引(丢弃整个最后 turn)。
fn locate_cut(
    lines: &[(&str, Option<TurnId>, bool)],
    to_turn_id: Option<&TurnId>,
) -> Option<usize> {
    match to_turn_id {
        Some(target) => lines.iter().position(|(_, tid, _)| *tid == Some(*target)),
        None => {
            // 找最后一个 turn_id 的值,再回到该 turn 在文件中的第一次出现。
            let last_tid = lines.iter().rev().find_map(|(_, tid, _)| *tid)?;
            lines.iter().position(|(_, tid, _)| *tid == Some(last_tid))
        }
    }
}

/// 把截断前的全文复制到 `<path>.rewind-<unix_ts>.bak`(同目录),可恢复。
/// 失败不致命:warn 后继续(用户已通过原子 rewrite 得到一致性保证)。
fn write_backup(path: &Path, content: &str) -> std::io::Result<()> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut bak = path.to_path_buf();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session");
    bak.set_file_name(format!("{stem}.rewind-{ts}.bak"));
    // 极端情况下同秒重复 rewind:加 `-2` / `-3` 直到不冲突。
    let mut n = 2;
    while bak.exists() {
        bak.set_file_name(format!("{stem}.rewind-{ts}-{n}.bak"));
        n += 1;
    }
    std::fs::write(&bak, content)?;
    tracing::debug!("rollout rewind backup written: {}", bak.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn append_message(writer: &JsonlRolloutWriter, sid: ThreadId, text: &str) {
        writer
            .record(RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::json!(text),
            ))
            .await
            .unwrap();
        let _ = sid;
    }

    #[tokio::test]
    async fn replay_cache_incremental_and_invalidates_external_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let writer = JsonlRolloutWriter::new(dir.path(), sid);
        writer
            .record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        append_message(&writer, sid, "first").await;
        assert_eq!(writer.replay(sid).await.unwrap().len(), 2);
        append_message(&writer, sid, "second").await;
        let records = writer.replay(sid).await.unwrap();
        assert_eq!(records.len(), 3);
        assert!(
            records.iter().any(
                |r| matches!(r, RolloutRecord::Message { content, .. } if content == "second")
            )
        );

        let path = crate::reader::session_files(dir.path(), sid)
            .unwrap()
            .remove(0);
        std::fs::write(&path, "").unwrap();
        assert!(writer.replay(sid).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn replay_cache_reparses_partial_line_after_append() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let writer = JsonlRolloutWriter::new(dir.path(), sid);
        writer
            .record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        let path = crate::reader::session_files(dir.path(), sid)
            .unwrap()
            .remove(0);
        let record = RolloutRecord::message(
            TurnId::new(),
            MessageRole::User,
            serde_json::json!("recovered"),
        );
        let line = serde_json::to_string(&record).unwrap();
        let split = line.len() / 2;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&line.as_bytes()[..split]).unwrap();
        file.flush().unwrap();
        assert_eq!(writer.replay(sid).await.unwrap().len(), 1);
        file.write_all(&line.as_bytes()[split..]).unwrap();
        file.write_all(b"\n").unwrap();
        file.flush().unwrap();
        let records = writer.replay(sid).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1], record);
    }

    #[tokio::test]
    async fn 工具开始记录跨多次轮转仍可恢复() {
        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let turn_id = TurnId::new();
        let writer = JsonlRolloutWriter::new(dir.path(), sid);
        writer
            .record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        writer
            .record(RolloutRecord::ToolExecution {
                session_id: sid,
                turn_id,
                call_id: "long".into(),
                tool_name: "bash".into(),
                phase: zhuye_protocol::ToolExecutionPhase::Started,
                is_error: None,
                at: Utc::now(),
            })
            .await
            .unwrap();
        for _ in 0..5 {
            JsonlRolloutWriter::rotate(&mut writer.inner.lock(), sid).unwrap();
        }
        let records = writer.replay(sid).await.unwrap();
        assert!(records.iter().any(|record| matches!(record,
            RolloutRecord::ToolExecution { call_id, phase: zhuye_protocol::ToolExecutionPhase::Started, .. }
            if call_id == "long")));
    }

    #[tokio::test]
    async fn 账本损坏尾行不影响新记录恢复() {
        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let turn_id = TurnId::new();
        let writer = JsonlRolloutWriter::new(dir.path(), sid);
        writer
            .record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        let entry = |phase| RolloutRecord::ToolExecution {
            session_id: sid,
            turn_id,
            call_id: "call".into(),
            tool_name: "write".into(),
            phase,
            is_error: None,
            at: Utc::now(),
        };
        writer
            .record(entry(zhuye_protocol::ToolExecutionPhase::Started))
            .await
            .unwrap();
        let path = writer
            .inner
            .lock()
            .current_path
            .clone()
            .unwrap()
            .with_extension("tool-journal");
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        write!(file, "{{\"partial\":").unwrap();
        file.flush().unwrap();
        writer
            .record(entry(zhuye_protocol::ToolExecutionPhase::Completed))
            .await
            .unwrap();
        let records = writer.replay(sid).await.unwrap();
        assert!(records.iter().any(|record| matches!(record,
            RolloutRecord::ToolExecution { call_id, phase: zhuye_protocol::ToolExecutionPhase::Completed, .. }
            if call_id == "call")));
    }

    #[tokio::test]
    async fn 主文件重启后隔开损坏尾行再写入() {
        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let meta = RolloutRecord::session_meta(sid, "mock/model");
        let initial = JsonlRolloutWriter::new(dir.path(), sid);
        initial.record(meta.clone()).await.unwrap();
        let path = initial.inner.lock().current_path.clone().unwrap();
        drop(initial);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"text\":\"\xe5")
            .unwrap();

        let next = RolloutRecord::message(
            TurnId::new(),
            zhuye_protocol::MessageRole::User,
            serde_json::json!("恢复后第一条消息"),
        );
        let resumed = JsonlRolloutWriter::new(dir.path(), sid);
        resumed.record(next.clone()).await.unwrap();

        assert_eq!(resumed.replay(sid).await.unwrap(), vec![meta, next]);
        assert_eq!(
            resumed.inner.lock().current_size,
            fs::metadata(path).unwrap().len()
        );
    }

    #[tokio::test]
    async fn rotation_preserves_prompt_selection_for_resume() {
        let dir = tempfile::tempdir().unwrap();
        let sid = ThreadId::new();
        let writer = JsonlRolloutWriter::new(dir.path(), sid);
        writer
            .record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        let selection = Some(zhuye_protocol::PromptSelection::Manual {
            profile: "claude".into(),
        });
        writer
            .record(RolloutRecord::PromptSelectionChanged {
                selection: selection.clone(),
            })
            .await
            .unwrap();
        for _ in 0..5 {
            JsonlRolloutWriter::rotate(&mut writer.inner.lock(), sid).unwrap();
        }
        let records = writer.replay(sid).await.unwrap();
        assert!(records.iter().any(|record| matches!(record,
            RolloutRecord::PromptSelectionChanged { selection: found } if found == &selection)));
    }
    use tempfile::tempdir;
    use zhuye_protocol::{MessageRole, TurnId};

    fn big_record(n: usize) -> RolloutRecord {
        RolloutRecord::message(
            TurnId::new(),
            MessageRole::Assistant,
            serde_json::json!({"i": n, "blob": "x".repeat(2048)}),
        )
    }

    #[tokio::test]
    async fn append_writes_single_line() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::session_meta(sid, "openai/gpt-4o"))
            .await
            .unwrap();
        w.record(big_record(1)).await.unwrap();

        let path = session_path_at(dir.path(), sid, chrono::Utc::now());
        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "got lines: {lines:?}");
        // 首行是 SessionMeta
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["type"], "session_meta");
    }

    #[tokio::test]
    async fn rotates_after_threshold() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        // 每条记录约 2 KiB;200 条记录 ≈ 400 KiB,足以触发 1 次以上轮转。
        for i in 0..200 {
            w.record(big_record(i)).await.unwrap();
        }
        // 轮转出的文件位于 `.1.jsonl`
        let rotated = dir
            .path()
            .join(".")
            .join("..")
            .canonicalize()
            .unwrap()
            .join("2026");
        // 更简单:遍历日期目录找任一 `.1.jsonl`
        let mut found_rotated = false;
        for entry in walkdir(dir.path()) {
            if entry.ends_with(".1.jsonl") {
                found_rotated = true;
                break;
            }
        }
        assert!(found_rotated, "expected a rotated .1.jsonl file");
        // 抑制未使用警告。
        let _ = rotated;
    }

    #[tokio::test]
    async fn retains_all_rotated_shards_beyond_legacy_cap() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        // 强制 5 次轮转:共写 5 × ROTATE_AFTER_BYTES 大小的数据。
        for i in 0..(5 * 200) {
            w.record(big_record(i)).await.unwrap();
        }
        let mut indices = Vec::new();
        for entry in walkdir(dir.path()) {
            if let Some(name) = std::path::Path::new(&entry)
                .file_name()
                .and_then(|s| s.to_str())
                && let Some(rest) = name.strip_prefix(&format!("{sid}."))
                && let Some(num) = rest.strip_suffix(".jsonl")
            {
                indices.push(num.to_string());
            }
        }
        let max_idx: usize = indices
            .iter()
            .filter_map(|s| s.parse().ok())
            .max()
            .unwrap_or(0);
        assert!(
            max_idx > crate::types::MAX_ROTATED_FILES,
            "无损轮转应保留超过 MAX_ROTATED_FILES({}) 份的历史分片，实际 max_idx={max_idx}",
            crate::types::MAX_ROTATED_FILES
        );
    }

    /// Bug fix:轮转后,当前活跃文件和每份轮转出的 `.N` 副本都必须
    /// 以 `SessionMeta`(同 `session_id`)开头。修复前,轮转会
    /// 删除唯一带 `SessionMeta` 的文件并重新打开一个无 meta 的活跃
    /// 文件,导致 session 从 `/session` 中消失。
    #[tokio::test]
    async fn rotation_keeps_session_meta_in_each_file() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        // 先植入 meta(此时被缓存),再强制多次轮转。
        w.record(RolloutRecord::session_meta(sid, "openai/gpt-4o"))
            .await
            .unwrap();
        for i in 0..(5 * 200) {
            w.record(big_record(i)).await.unwrap();
        }

        let mut checked = 0;
        for entry in walkdir(dir.path()) {
            let path = std::path::Path::new(&entry);
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let body = std::fs::read_to_string(path).unwrap();
            let first = body.lines().next().expect("non-empty file");
            let v: serde_json::Value = serde_json::from_str(first).unwrap();
            assert_eq!(
                v["type"],
                "session_meta",
                "{} first line is not SessionMeta",
                path.display()
            );
            assert_eq!(
                v["session_id"].as_str().unwrap(),
                sid.to_string(),
                "{} SessionMeta session_id mismatch",
                path.display()
            );
            checked += 1;
        }
        assert!(checked >= 2, "expected ≥2 jsonl files, checked {checked}");
    }

    #[tokio::test]
    async fn redaction_applied_on_write() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::message(
            TurnId::new(),
            MessageRole::User,
            serde_json::json!("x".repeat(20_000)),
        ))
        .await
        .unwrap();
        let path = session_path_at(dir.path(), sid, chrono::Utc::now());
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("[redacted]"), "missing marker in body");
        // 文件体应明显小于原始 20KB。
        assert!(body.len() < 18_000, "body too large: {}", body.len());
    }

    // 小 helper:遍历一层日期目录,把全部路径收集成字符串。
    fn walkdir(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(p: &Path, out: &mut Vec<String>) {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    let path = e.path();
                    if path.is_dir() {
                        walk(&path, out);
                    } else {
                        out.push(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
        walk(root, &mut out);
        out
    }

    // ── truncate_after 测试(批次二十二)──────────────────────────────────

    /// 写一个含多 turn 的会话:SessionMeta + 3 个 user/assistant 对。
    /// 返回各 Message 的 turn_id 供测试定位截断点。
    async fn seed_three_turns(
        dir: &Path,
    ) -> (
        JsonlRolloutWriter,
        ThreadId,
        Vec<TurnId>, // 每个 Message 的 turn_id,共 6 条
    ) {
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.to_path_buf(), sid);
        w.record(RolloutRecord::session_meta(sid, "openai/gpt-4o"))
            .await
            .unwrap();
        let mut tids = Vec::new();
        for i in 0..6 {
            let tid = TurnId::new();
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            w.record(RolloutRecord::message(
                tid,
                role,
                serde_json::json!(format!("msg-{i}")),
            ))
            .await
            .unwrap();
            tids.push(tid);
        }
        (w, sid, tids)
    }

    #[tokio::test]
    async fn truncate_after_specific_turn_drops_turn_and_after() {
        let dir = tempdir().unwrap();
        let (w, sid, tids) = seed_three_turns(dir.path()).await;
        // 截断到 tids[2](第 3 条 Message)→ 应保留 SessionMeta + tids[0,1],
        // 丢弃 tids[2..6](4 条 Message)。
        let dropped = w.truncate_after(Some(&tids[2])).await.unwrap();
        assert_eq!(dropped, 4, "应丢弃 tids[2..6] 共 4 条 Message");

        let records = w.replay(sid).await.unwrap();
        // SessionMeta + 2 条 Message = 共 3 条记录。
        assert_eq!(records.len(), 3, "got: {records:?}");
        // 第一行仍是 SessionMeta。
        assert!(matches!(records[0], RolloutRecord::SessionMeta { .. }));
        // 剩余 Message 的 turn_id == tids[0], tids[1]。
        if let RolloutRecord::Message { turn_id, .. } = &records[1] {
            assert_eq!(*turn_id, tids[0]);
        } else {
            panic!("records[1] 应是 Message");
        }
        if let RolloutRecord::Message { turn_id, .. } = &records[2] {
            assert_eq!(*turn_id, tids[1]);
        } else {
            panic!("records[2] 应是 Message");
        }
    }

    #[tokio::test]
    async fn truncate_after_none_drops_last_turn() {
        let dir = tempdir().unwrap();
        let (w, sid, _tids) = seed_three_turns(dir.path()).await;
        // None = 丢弃最后一个 turn(tids[4] + tids[5] 属同一 turn? 这里每条
        // Message 有独立 turn_id,故 None 丢弃最后一个 turn_id 的整 turn
        // = tids[5])。
        let dropped = w.truncate_after(None).await.unwrap();
        assert_eq!(dropped, 1, "None 应丢弃最后一条 Message");

        let records = w.replay(sid).await.unwrap();
        // SessionMeta + 5 条 Message。
        assert_eq!(records.len(), 6, "got: {records:?}");
    }

    #[tokio::test]
    async fn truncate_after_unknown_turn_is_noop() {
        let dir = tempdir().unwrap();
        let (w, sid, _tids) = seed_three_turns(dir.path()).await;
        let before = w.replay(sid).await.unwrap();
        let dropped = w
            .truncate_after(Some(&TurnId::new())) // 不存在的 tid
            .await
            .unwrap();
        assert_eq!(dropped, 0, "未知 tid 应是 no-op");
        let after = w.replay(sid).await.unwrap();
        assert_eq!(before.len(), after.len());
        // 不应产生 .bak 备份(未改动)。
        assert!(
            walkdir(dir.path()).iter().all(|p| !p.contains(".bak")),
            "no-op 不应写备份"
        );
    }

    #[tokio::test]
    async fn truncate_after_keeps_session_meta_first_line() {
        let dir = tempdir().unwrap();
        let (w, sid, tids) = seed_three_turns(dir.path()).await;
        // 截断到第一个 Message(tids[0])→ 只剩 SessionMeta。
        let dropped = w.truncate_after(Some(&tids[0])).await.unwrap();
        assert_eq!(dropped, 6, "丢弃全部 6 条 Message");

        let records = w.replay(sid).await.unwrap();
        assert_eq!(records.len(), 1, "只剩 SessionMeta");
        assert!(matches!(records[0], RolloutRecord::SessionMeta { .. }));
    }

    #[tokio::test]
    async fn truncate_after_creates_backup_file() {
        let dir = tempdir().unwrap();
        let (w, sid, tids) = seed_three_turns(dir.path()).await;
        // 先记下截断前的全文。
        let path = session_path_at(dir.path(), sid, chrono::Utc::now());
        let pre_content = std::fs::read_to_string(&path).unwrap();

        let _ = w.truncate_after(Some(&tids[3])).await.unwrap();

        // 应存在一个 .bak 文件,内容 == 截断前全文。
        let mut bak_content: Option<String> = None;
        for p in walkdir(dir.path()) {
            if p.contains(".rewind-") && p.ends_with(".bak") {
                bak_content = Some(std::fs::read_to_string(&p).unwrap());
                break;
            }
        }
        let bak = bak_content.expect("应存在 .bak 备份");
        assert_eq!(bak, pre_content, "备份应 == 截断前全文");
    }

    #[tokio::test]
    async fn truncate_after_then_record_appends_correctly() {
        let dir = tempdir().unwrap();
        let (w, sid, tids) = seed_three_turns(dir.path()).await;
        // 截断到中间,再追加一条新 Message,确认文件可继续写
        // + SessionMeta 仍在第一行。
        let _ = w.truncate_after(Some(&tids[2])).await.unwrap(); // 剩 SessionMeta + 2 Message
        let new_tid = TurnId::new();
        w.record(RolloutRecord::message(
            new_tid,
            MessageRole::User,
            serde_json::json!("post-rewind"),
        ))
        .await
        .unwrap();

        let records = w.replay(sid).await.unwrap();
        // SessionMeta + 2(保留) + 1(新)= 4。
        assert_eq!(records.len(), 4, "got: {records:?}");
        assert!(matches!(records[0], RolloutRecord::SessionMeta { .. }));
        // 最后一条是新 turn_id。
        if let RolloutRecord::Message { turn_id, .. } = records.last().unwrap() {
            assert_eq!(*turn_id, new_tid);
        } else {
            panic!("最后一条应是新 Message");
        }
    }

    #[tokio::test]
    async fn external_truncate_keeps_live_writer_recording_visible_on_replay() {
        let dir = tempdir().unwrap();
        let (w, sid, tids) = seed_three_turns(dir.path()).await;

        let dropped =
            crate::index::truncate_session_after_turn(dir.path(), sid, Some(&tids[2])).unwrap();
        assert_eq!(dropped, 4);

        let after_tid = TurnId::new();
        w.record(RolloutRecord::message(
            after_tid,
            MessageRole::User,
            serde_json::json!("after-external-truncate"),
        ))
        .await
        .unwrap();

        let records = w.replay(sid).await.unwrap();
        assert_eq!(records.len(), 4, "got: {records:?}");
        assert!(matches!(
            records.last().unwrap(),
            RolloutRecord::Message { turn_id, .. } if *turn_id == after_tid
        ));
    }

    #[tokio::test]
    async fn reopened_writer_recovers_session_meta_across_max_rotations() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        {
            let first = JsonlRolloutWriter::new(dir.path(), sid);
            first
                .record(RolloutRecord::session_meta(sid, "mock/model"))
                .await
                .unwrap();
        }

        // 新建 writer 直接追加记录(不再写 SessionMeta),并触发超过历史 3 分片阈值的多次轮转。
        let rot_cap = crate::types::MAX_ROTATED_FILES;
        let reopened = JsonlRolloutWriter::new(dir.path(), sid);
        for i in 0..=(rot_cap + 1) {
            reopened
                .record(RolloutRecord::message(
                    TurnId::new(),
                    MessageRole::User,
                    serde_json::json!(format!("turn-{i}")),
                ))
                .await
                .unwrap();
            JsonlRolloutWriter::rotate(&mut reopened.inner.lock(), sid).unwrap();
        }
        reopened
            .record(RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::json!("final-turn"),
            ))
            .await
            .unwrap();

        let sessions = crate::index::list_sessions(dir.path()).unwrap();
        assert!(
            sessions.iter().any(|s| s.session_id == sid),
            "多次轮转后仍应保留 SessionMeta 供索引发现"
        );
    }

    /// 回归测试:当历史路径指向 `/dev/zero`(与 Linux `/dev/full` 同属无限零字节字符设备)时,
    /// `recover_cached_header` 必须跳过非普通文件,绝不能无限读取导致 OOM。
    #[cfg(unix)]
    #[test]
    fn recover_cached_header_skips_infinite_device_files() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("infinite.jsonl");
        std::os::unix::fs::symlink("/dev/zero", &target).unwrap();

        let mut meta = None;
        let mut selection = None;
        recover_cached_header(&[target], &mut meta, &mut selection);
        assert!(meta.is_none());
        assert!(selection.is_none());
    }

    #[tokio::test]
    async fn truncate_after_crosses_rotated_files_and_clears_boundary_turn() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();

        let t1 = TurnId::new();
        let t2 = TurnId::new();
        let t3 = TurnId::new();

        // 回合 1（在 .2.jsonl）
        w.record(RolloutRecord::message(
            t1,
            MessageRole::User,
            serde_json::json!("u1"),
        ))
        .await
        .unwrap();
        w.record(RolloutRecord::message(
            t1,
            MessageRole::Assistant,
            serde_json::json!("a1"),
        ))
        .await
        .unwrap();
        JsonlRolloutWriter::rotate(&mut w.inner.lock(), sid).unwrap();

        // 回合 2 的 User（在 .1.jsonl），随后触发轮转，Assistant 落在活跃 .jsonl（贴合 56800b3f 场景）
        w.record(RolloutRecord::message(
            t2,
            MessageRole::User,
            serde_json::json!("u2"),
        ))
        .await
        .unwrap();
        JsonlRolloutWriter::rotate(&mut w.inner.lock(), sid).unwrap();
        w.record(RolloutRecord::message(
            t2,
            MessageRole::Assistant,
            serde_json::json!("a2"),
        ))
        .await
        .unwrap();
        w.record(RolloutRecord::message(
            t3,
            MessageRole::User,
            serde_json::json!("u3"),
        ))
        .await
        .unwrap();

        // 先预热 replay 缓存,确保回退后不会命中过期缓存。
        let before = w
            .replay(sid)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| matches!(r, RolloutRecord::Message { .. }))
            .count();
        assert_eq!(before, 5);

        // 回退到跨越 .1.jsonl -> .jsonl 边界的 t2,应同时清除 t2(2 条)和 t3(1 条)。
        let dropped = w.truncate_after(Some(&t2)).await.unwrap();
        assert_eq!(dropped, 3);

        let msgs: Vec<_> = w
            .replay(sid)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                RolloutRecord::Message { turn_id, .. } => Some(turn_id),
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec![t1, t1]);

        // 回退到轮转副本中的首条回合时，应清理中间副本并保持活跃文件仍带 SessionMeta。
        let t_new = TurnId::new();
        w.record(RolloutRecord::message(
            t_new,
            MessageRole::User,
            serde_json::json!("edited"),
        ))
        .await
        .unwrap();
        let sessions = crate::index::list_sessions(dir.path()).unwrap();
        assert!(sessions.iter().any(|s| s.session_id == sid));
    }

    #[tokio::test]
    async fn truncate_after_none_drops_last_turn_even_if_rotated() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();

        let t1 = TurnId::new();
        let t2 = TurnId::new();
        w.record(RolloutRecord::message(
            t1,
            MessageRole::User,
            serde_json::json!("u1"),
        ))
        .await
        .unwrap();
        w.record(RolloutRecord::message(
            t2,
            MessageRole::User,
            serde_json::json!("u2"),
        ))
        .await
        .unwrap();
        // 仅含 t1/t2 的文件被轮转到 .1.jsonl,活跃文件当前只有 SessionMeta。
        JsonlRolloutWriter::rotate(&mut w.inner.lock(), sid).unwrap();

        let dropped = w.truncate_after(None).await.unwrap();
        assert_eq!(dropped, 1);

        let msgs: Vec<_> = w
            .replay(sid)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                RolloutRecord::Message { turn_id, .. } => Some(turn_id),
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec![t1]);
    }

    #[tokio::test]
    async fn truncate_after_also_trims_tool_journal_for_dropped_turns() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();

        let t1 = TurnId::new();
        let t2 = TurnId::new();
        w.record(RolloutRecord::message(
            t1,
            MessageRole::User,
            serde_json::json!("u1"),
        ))
        .await
        .unwrap();
        w.record(RolloutRecord::ToolExecution {
            session_id: sid,
            turn_id: t1,
            call_id: "c1".into(),
            tool_name: "read".into(),
            phase: zhuye_protocol::ToolExecutionPhase::Completed,
            is_error: Some(false),
            at: chrono::Utc::now(),
        })
        .await
        .unwrap();
        w.record(RolloutRecord::message(
            t2,
            MessageRole::User,
            serde_json::json!("u2"),
        ))
        .await
        .unwrap();
        w.record(RolloutRecord::ToolExecution {
            session_id: sid,
            turn_id: t2,
            call_id: "c2".into(),
            tool_name: "write".into(),
            phase: zhuye_protocol::ToolExecutionPhase::Completed,
            is_error: Some(false),
            at: chrono::Utc::now(),
        })
        .await
        .unwrap();

        let dropped = w.truncate_after(Some(&t2)).await.unwrap();
        assert_eq!(dropped, 1);

        let replayed = w.replay(sid).await.unwrap();
        let tool_calls: Vec<_> = replayed
            .iter()
            .filter_map(|r| match r {
                RolloutRecord::ToolExecution { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        assert!(tool_calls.contains(&"c1"));
        assert!(!tool_calls.contains(&"c2"));

        let journal_path = w
            .inner
            .lock()
            .current_path
            .clone()
            .unwrap()
            .with_extension("tool-journal");
        let journal_body = std::fs::read_to_string(journal_path).unwrap();
        assert!(journal_body.contains("\"c1\""));
        assert!(!journal_body.contains("\"c2\""));
    }

    #[tokio::test]
    async fn pending_interactions_roundtrip_and_resolve_in_jsonl() {
        let dir = tempdir().unwrap();
        let sid = ThreadId::new();
        let w = JsonlRolloutWriter::new(dir.path(), sid);
        w.record(RolloutRecord::session_meta(sid, "mock/model"))
            .await
            .unwrap();
        let req1 = zhuye_protocol::PendingInteraction {
            request_id: "plan-1".into(),
            kind: zhuye_protocol::InteractionKind::Plan {
                plan_id: "plan-1".into(),
            },
            summary: "execute plan".into(),
            created_at_ms: 100,
            expires_at_ms: None,
            payload: serde_json::json!({ "markdown": "# plan" }),
        };
        let req2 = zhuye_protocol::PendingInteraction {
            request_id: "plan-2".into(),
            kind: zhuye_protocol::InteractionKind::Plan {
                plan_id: "plan-2".into(),
            },
            summary: "second plan".into(),
            created_at_ms: 200,
            expires_at_ms: None,
            payload: serde_json::json!({ "markdown": "# plan 2" }),
        };
        w.save_pending_interaction(&req1, None).await.unwrap();
        w.save_pending_interaction(&req2, None).await.unwrap();

        let loaded = w.load_pending_interactions(sid).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].request_id, "plan-1");
        assert_eq!(loaded[1].request_id, "plan-2");

        // 模拟冷重启：使用新的 JsonlRolloutWriter 实例回放并核销 plan-1。
        let w2 = JsonlRolloutWriter::new(dir.path(), sid);
        w2.mark_interaction_resolved("plan-1", zhuye_protocol::InteractionOutcome::Answered)
            .await
            .unwrap();
        let remaining = w2.load_pending_interactions(sid).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].request_id, "plan-2");
    }
}
