//! 两个 telemetry 存储的 JSONL writer。
//!
//! 模仿 `rollout::writer::JsonlRolloutWriter` 的轮转 pattern:
//! - [`SpanLogWriter`] 写 `<base>/log/zhuye-YYYY-MM-DD.jsonl`,按天 +
//!   size 双维度轮转(`.1.jsonl` / `.2.jsonl` / `.3.jsonl`)。
//! - [`ModelIoWriter`] 写 `<base>/model-io/model-io-sess_<id>.jsonl`,
//!   仅按 size 轮转(同一 session 一个文件)。
//!
//! 两者都通过 [`crate::model::serialize_redacted`] 做 16 KiB 截断脱敏。
//! 写失败只 `tracing::warn!`,不中断在途 turn(best-effort,对齐 rollout 哲学)。

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use parking_lot::Mutex;

use crate::model::{
    MAX_ROTATED_FILES, MODEL_IO_SUBDIR, ModelIoRecord, ROTATE_AFTER_BYTES, SPAN_LOG_SUBDIR,
    TelemetryWriteConfig, TraceEvent, serialize_redacted_with,
};

/// 内部可变状态。
struct Inner {
    current_path: Option<PathBuf>,
    writer: Option<BufWriter<std::fs::File>>,
    current_size: u64,
}

impl Inner {
    fn new() -> Self {
        Self {
            current_path: None,
            writer: None,
            current_size: 0,
        }
    }
}

fn shift_rotations(parent: &Path, stem_no_ext: &str, ext: &str) -> std::io::Result<()> {
    // stem_no_ext = "zhuye-2026-07-08" 或 "model-io-sess_xxx";ext = "jsonl"
    // 从高到低 shift:foo.3.jsonl 删,foo.2.jsonl→3,foo.1.jsonl→2,foo.jsonl→1
    for n in (1..=MAX_ROTATED_FILES).rev() {
        let src = if n == 1 {
            parent.join(format!("{stem_no_ext}.{ext}"))
        } else {
            parent.join(format!("{stem_no_ext}.{}.{ext}", n - 1))
        };
        let dst = parent.join(format!("{stem_no_ext}.{n}.{ext}"));
        if src.exists() {
            if dst.exists() {
                fs::remove_file(&dst)?;
            }
            fs::rename(&src, &dst)?;
        }
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// span 日志 writer(按天 + size 轮转)。
///
/// 文件名:`<base>/log/zhuye-YYYY-MM-DD.jsonl`(UTC 日期)。
/// 当 `current_size >= ROTATE_AFTER_BYTES` 时轮转;日期变化也触发新文件
/// (跨天的 span 写到新日期文件)。
pub struct SpanLogWriter {
    base_dir: PathBuf,
    /// v1.x:脱敏 / 截断配置(`[telemetry].redact` / `max_bytes`)。
    write_cfg: TelemetryWriteConfig,
    inner: Mutex<Inner>,
}

impl SpanLogWriter {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self::with_config(base_dir, TelemetryWriteConfig::default())
    }

    /// v1.x:带写入配置构造(redact / max_bytes 真正生效)。
    pub fn with_config(base_dir: impl Into<PathBuf>, write_cfg: TelemetryWriteConfig) -> Self {
        Self {
            base_dir: base_dir.into(),
            write_cfg,
            inner: Mutex::new(Inner::new()),
        }
    }

    fn day_path(&self) -> PathBuf {
        let day = Utc::now().format("%Y-%m-%d");
        self.base_dir
            .join(SPAN_LOG_SUBDIR)
            .join(format!("zhuye-{day}.jsonl"))
    }

    fn ensure_open(&self, g: &mut Inner) -> std::io::Result<()> {
        let path = self.day_path();
        // 日期变了 → 旧 writer 关闭,开新文件。
        if g.current_path.as_deref() != Some(path.as_path()) {
            if let Some(mut w) = g.writer.take() {
                let _ = w.flush();
            }
            ensure_parent(&path)?;
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            let size = file.metadata().map_or(0, |m| m.len());
            g.writer = Some(BufWriter::new(file));
            g.current_path = Some(path);
            g.current_size = size;
        }
        Ok(())
    }

    /// 追加一条 span 事件。best-effort:失败只 warn。
    pub fn append(&self, ev: &TraceEvent) {
        let line = match serialize_redacted_with(ev, &self.write_cfg) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "telemetry: serialize trace event failed");
                return;
            }
        };
        let line_bytes = line.len() as u64 + 1;
        let mut g = self.inner.lock();
        if let Err(e) = self.ensure_open(&mut g) {
            tracing::warn!(error = %e, "telemetry: open span log failed");
            return;
        }
        if let Some(w) = g.writer.as_mut()
            && let Err(e) = writeln!(w, "{line}").and_then(|()| w.flush())
        {
            tracing::warn!(error = %e, "telemetry: write span log failed");
            return;
        }
        g.current_size = g.current_size.saturating_add(line_bytes);
        if g.current_size >= ROTATE_AFTER_BYTES {
            self.rotate(&mut g);
        }
    }

    fn rotate(&self, g: &mut Inner) {
        let Some(current) = g.current_path.clone() else {
            return;
        };
        if let Some(mut w) = g.writer.take() {
            let _ = w.flush();
        }
        let Some(parent) = current.parent() else {
            return;
        };
        let Some(stem) = current
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".jsonl").map(String::from))
        else {
            return;
        };
        if let Err(e) = shift_rotations(parent, &stem, "jsonl") {
            tracing::warn!(error = %e, "telemetry: rotate span log shift failed");
        }
        // 重开新文件。
        match OpenOptions::new().create(true).append(true).open(&current) {
            Ok(file) => {
                g.writer = Some(BufWriter::new(file));
                g.current_size = 0;
            }
            Err(e) => {
                g.current_path = None;
                tracing::warn!(error = %e, "telemetry: reopen span log failed");
            }
        }
    }
}

/// model-io writer(按 session 一个文件,size 轮转)。
///
/// 文件名:`<base>/model-io/model-io-sess_<session_id>.jsonl`。
pub struct ModelIoWriter {
    base_dir: PathBuf,
    session_id: String,
    /// v1.x:脱敏 / 截断配置(`[telemetry].redact` / `max_bytes`)。
    write_cfg: TelemetryWriteConfig,
    inner: Mutex<Inner>,
}

impl ModelIoWriter {
    pub fn new(base_dir: impl Into<PathBuf>, session_id: impl Into<String>) -> Self {
        Self::with_config(base_dir, session_id, TelemetryWriteConfig::default())
    }

    /// v1.x:带写入配置构造(redact / max_bytes 真正生效)。
    pub fn with_config(
        base_dir: impl Into<PathBuf>,
        session_id: impl Into<String>,
        write_cfg: TelemetryWriteConfig,
    ) -> Self {
        Self {
            base_dir: base_dir.into(),
            session_id: session_id.into(),
            write_cfg,
            inner: Mutex::new(Inner::new()),
        }
    }

    fn session_path(&self) -> PathBuf {
        // 修复原因/依据：session_id 若含路径分隔符或 `..`，会逃逸到 model-io 目录外写入任意文件。
        let safe_id: String = self
            .session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe_id = if safe_id.is_empty() {
            "unknown"
        } else {
            &safe_id
        };
        self.base_dir
            .join(MODEL_IO_SUBDIR)
            .join(format!("model-io-sess_{safe_id}.jsonl"))
    }

    fn ensure_open(&self, g: &mut Inner) -> std::io::Result<()> {
        if g.current_path.is_some() {
            return Ok(());
        }
        let path = self.session_path();
        ensure_parent(&path)?;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata().map_or(0, |m| m.len());
        g.writer = Some(BufWriter::new(file));
        g.current_path = Some(path);
        g.current_size = size;
        Ok(())
    }

    /// 追加一条 model-io 记录。best-effort:失败只 warn。
    pub fn append(&self, rec: &ModelIoRecord) {
        let line = match serialize_redacted_with(rec, &self.write_cfg) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "telemetry: serialize model-io failed");
                return;
            }
        };
        let line_bytes = line.len() as u64 + 1;
        let mut g = self.inner.lock();
        if let Err(e) = self.ensure_open(&mut g) {
            tracing::warn!(error = %e, "telemetry: open model-io failed");
            return;
        }
        if let Some(w) = g.writer.as_mut()
            && let Err(e) = writeln!(w, "{line}").and_then(|()| w.flush())
        {
            tracing::warn!(error = %e, "telemetry: write model-io failed");
            return;
        }
        g.current_size = g.current_size.saturating_add(line_bytes);
        if g.current_size >= ROTATE_AFTER_BYTES {
            self.rotate(&mut g);
        }
    }

    fn rotate(&self, g: &mut Inner) {
        let Some(current) = g.current_path.clone() else {
            return;
        };
        if let Some(mut w) = g.writer.take() {
            let _ = w.flush();
        }
        let Some(parent) = current.parent() else {
            return;
        };
        let Some(stem) = current
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".jsonl").map(String::from))
        else {
            return;
        };
        if let Err(e) = shift_rotations(parent, &stem, "jsonl") {
            tracing::warn!(error = %e, "telemetry: rotate model-io shift failed");
        }
        match OpenOptions::new().create(true).append(true).open(&current) {
            Ok(file) => {
                g.writer = Some(BufWriter::new(file));
                g.current_size = 0;
            }
            Err(e) => {
                g.current_path = None;
                tracing::warn!(error = %e, "telemetry: reopen model-io failed");
            }
        }
    }
}

/// 读最近 N 天的 span 日志文件路径(供 TUI `/traces` overlay 读取)。
///
/// 返回按日期降序的 `(date_str, path)` 列表。只返回存在的文件。
pub fn list_span_log_files(base_dir: &Path, days: usize) -> Vec<(String, PathBuf)> {
    let log_dir = base_dir.join(SPAN_LOG_SUBDIR);
    let mut out = Vec::new();
    let now = Utc::now();
    for i in 0..days.max(1) {
        let day = now - chrono::Duration::days(i as i64);
        let day_str = day.format("%Y-%m-%d").to_string();
        let path = log_dir.join(format!("zhuye-{day_str}.jsonl"));
        if path.exists() {
            out.push((day_str, path));
        }
    }
    out
}

/// 拆分 `model-io-sess_<raw_id>.jsonl` 中的基础 `session_id` 与可选轮转序号。
///
/// 写入端会将 session_id 中的 `.` 替换为 `_`，因此末尾 `.<digits>` 只可能是轮转分片副本。
fn parse_model_io_file_name(name: &str) -> Option<(&str, Option<usize>)> {
    let raw = name
        .strip_prefix("model-io-sess_")
        .and_then(|s| s.strip_suffix(".jsonl"))?;
    if raw.is_empty() {
        return None;
    }
    if let Some((base_id, digits)) = raw.rsplit_once('.')
        && !base_id.is_empty()
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && let Ok(idx) = digits.parse::<usize>()
    {
        return Some((base_id, Some(idx)));
    }
    Some((raw, None))
}

/// 列出 `model-io/` 子目录下所有 session 的 `(session_id, path, mtime)`。
///
/// 与 [`list_span_log_files`] 对称 —— 按真实 `session_id` 去重聚合并过滤 `.N.jsonl`
/// 轮转后缀（避免 `.1/.2/.3` 被误报为独立幽灵会话或导致前缀匹配歧义）。若某会话刚
/// 轮转导致活跃文件为空，仍保留其条目（取活跃文件与全部轮转分片的最大 `mtime` 降序）。
pub fn list_model_io_files(base_dir: &Path) -> Vec<(String, PathBuf, std::time::SystemTime)> {
    let dir = base_dir.join(MODEL_IO_SUBDIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut aggregated: std::collections::HashMap<
        String,
        (PathBuf, bool, std::time::SystemTime),
    > = std::collections::HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some((id, shard_idx)) = parse_model_io_file_name(&name) else {
            continue;
        };
        let is_active = shard_idx.is_none();
        let path = entry.path();
        // 读 mtime 用于排序(失败时退化为 EPOCH,排到最后)。
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        aggregated
            .entry(id.to_string())
            .and_modify(|(best_path, best_is_active, best_mtime)| {
                if mtime > *best_mtime {
                    *best_mtime = mtime;
                }
                if is_active && !*best_is_active {
                    *best_path = path.clone();
                    *best_is_active = true;
                } else if !*best_is_active && mtime >= *best_mtime {
                    *best_path = path.clone();
                }
            })
            .or_insert((path, is_active, mtime));
    }
    let mut out: Vec<(String, PathBuf, std::time::SystemTime)> = aggregated
        .into_iter()
        .map(|(id, (path, _, mtime))| (id, path, mtime))
        .collect();
    // 按 mtime 降序（同时间戳按 session_id 字典序保持确定性）。
    out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    out
}

/// 读一个 model-io session 文件的全部记录(逐行解析,跳过坏行)。
pub fn read_model_io_file(path: &Path) -> Vec<ModelIoRecord> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<ModelIoRecord>(line) {
            out.push(rec);
        }
    }
    out
}

/// Span 树节点（供 CLI / Desktop TraceView 直接渲染层级结构，避免多端各自拼装）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SpanTreeNode {
    /// 当前节点的 Span 事件。
    pub event: TraceEvent,
    /// 按时间顺序排列的子 Span 节点列表。
    pub children: Vec<SpanTreeNode>,
}

/// 根据 `span_id` / `parent_span_id` 将平铺 [`TraceEvent`] 组装为层级森林。
///
/// 缺失父节点的孤儿事件直接作为根节点输出，同父兄弟节点保持输入时间序。
pub fn build_span_tree(events: &[TraceEvent]) -> Vec<SpanTreeNode> {
    use std::collections::{HashMap, HashSet};
    let present_ids: HashSet<&str> = events.iter().map(|e| e.span_id.as_str()).collect();
    let mut children_by_parent: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut root_indices = Vec::new();
    for (idx, ev) in events.iter().enumerate() {
        match ev.parent_span_id.as_deref() {
            Some(pid) if pid != ev.span_id && present_ids.contains(pid) => {
                children_by_parent.entry(pid).or_default().push(idx);
            }
            _ => root_indices.push(idx),
        }
    }
    fn build_node(
        idx: usize,
        events: &[TraceEvent],
        children_by_parent: &HashMap<&str, Vec<usize>>,
        visited: &mut HashSet<usize>,
    ) -> Option<SpanTreeNode> {
        if !visited.insert(idx) {
            return None;
        }
        let ev = &events[idx];
        let mut children = Vec::new();
        if let Some(child_idxs) = children_by_parent.get(ev.span_id.as_str()) {
            for &cidx in child_idxs {
                if let Some(child) = build_node(cidx, events, children_by_parent, visited) {
                    children.push(child);
                }
            }
        }
        Some(SpanTreeNode {
            event: ev.clone(),
            children,
        })
    }
    let mut visited = HashSet::new();
    let mut roots = Vec::new();
    for ridx in root_indices {
        if let Some(node) = build_node(ridx, events, &children_by_parent, &mut visited) {
            roots.push(node);
        }
    }
    roots
}

/// 按时间升序读取指定 `session_id` 在最近 `days` 天（含 `.N.jsonl` 轮转副本）的全部 span 事件。
pub fn read_session_span_events(base_dir: &Path, session_id: &str, days: usize) -> Vec<TraceEvent> {
    let mut paths = Vec::new();
    let log_dir = base_dir.join(SPAN_LOG_SUBDIR);
    let now = Utc::now();
    for i in (0..days.max(1)).rev() {
        let day = now - chrono::Duration::days(i as i64);
        let day_str = day.format("%Y-%m-%d").to_string();
        let stem = format!("zhuye-{day_str}");
        for n in (1..=MAX_ROTATED_FILES).rev() {
            let p = log_dir.join(format!("{stem}.{n}.jsonl"));
            if p.exists() {
                paths.push(p);
            }
        }
        let active = log_dir.join(format!("{stem}.jsonl"));
        if active.exists() {
            paths.push(active);
        }
    }
    let mut events = Vec::new();
    for path in paths {
        for ev in read_span_log_file(&path) {
            if ev.session_id.as_deref() == Some(session_id) {
                events.push(ev);
            }
        }
    }
    events.sort_by_key(|e| e.timestamp);
    events
}

/// 按时间升序读取指定 `session_id` 的完整 `model-io` 记录（包含全部轮转 `.N.jsonl` 与活跃文件）。
pub fn read_session_model_io(base_dir: &Path, session_id: &str) -> Vec<ModelIoRecord> {
    let dir = base_dir.join(MODEL_IO_SUBDIR);
    let mut shards: Vec<(usize, PathBuf)> = Vec::new();
    let mut active_path: Option<PathBuf> = None;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some((id, shard_idx)) = parse_model_io_file_name(&name) else {
                continue;
            };
            if id != session_id {
                continue;
            }
            match shard_idx {
                Some(idx) => shards.push((idx, entry.path())),
                None => active_path = Some(entry.path()),
            }
        }
    }
    // 分片序号越大越早，先按序号降序读取再接活跃文件，最后按 started_at 稳定排序。
    shards.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (_, p) in shards {
        out.extend(read_model_io_file(&p));
    }
    if let Some(active) = active_path {
        out.extend(read_model_io_file(&active));
    }
    out.sort_by_key(|r| r.started_at);
    out
}

/// 读一个 span 日志文件的全部事件(逐行解析,跳过坏行)。
pub fn read_span_log_file(path: &Path) -> Vec<TraceEvent> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<TraceEvent>(line) {
            out.push(ev);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TraceEvent, new_span_id, new_trace_id};
    use tempfile::tempdir;

    fn make_event(trace_id: &str, span_id: &str) -> TraceEvent {
        TraceEvent {
            timestamp: Utc::now(),
            level: crate::model::Level::Info,
            event: "test.event".into(),
            module: "test".into(),
            trace_id: trace_id.into(),
            span_id: span_id.into(),
            parent_span_id: None,
            session_id: Some("s1".into()),
            turn_id: None,
            tool_call_id: None,
            status: None,
            duration_ms: None,
            context: None,
        }
    }

    #[test]
    fn span_log_writer_appends_one_line() {
        let dir = tempdir().unwrap();
        let w = SpanLogWriter::new(dir.path());
        let ev = make_event("t1", &new_span_id());
        w.append(&ev);
        let files = list_span_log_files(dir.path(), 1);
        assert_eq!(files.len(), 1);
        let events = read_span_log_file(&files[0].1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "test.event");
    }

    #[test]
    fn span_log_writer_rotates_on_size() {
        let dir = tempdir().unwrap();
        let w = SpanLogWriter::new(dir.path());
        // 每条事件 context 塞 4 KiB,写 200 条 → ~800 KiB → 触发多次轮转。
        let trace = new_trace_id();
        let span = new_span_id();
        for _ in 0..200 {
            let mut ev = make_event(&trace, &span);
            ev.context = Some(serde_json::json!({"blob": "x".repeat(4096)}));
            w.append(&ev);
        }
        let files = list_span_log_files(dir.path(), 1);
        let log_dir = dir.path().join(SPAN_LOG_SUBDIR);
        // 应存在至少一个 .1.jsonl 轮转副本。
        let has_rotated = std::fs::read_dir(&log_dir).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".1.jsonl"))
        });
        assert!(has_rotated, "expected a rotated .1.jsonl");
        let _ = files;
    }

    #[test]
    fn model_io_writer_appends_one_record() {
        let dir = tempdir().unwrap();
        let w = ModelIoWriter::new(dir.path(), "sess-1");
        let rec = ModelIoRecord {
            started_at: Utc::now(),
            completed_at: Utc::now(),
            duration_ms: 100,
            attempt: 1,
            request_id: "r1".into(),
            trace_id: "t1".into(),
            turn_id: None,
            session_id: "sess-1".into(),
            query_source: "main_turn".into(),
            model: crate::model::ModelRef::default(),
            request: serde_json::json!({}),
            response: serde_json::json!({}),
            usage: crate::model::UsageSnapshot::default(),
        };
        w.append(&rec);
        let path = dir
            .path()
            .join(MODEL_IO_SUBDIR)
            .join("model-io-sess_sess-1.jsonl");
        let recs = read_model_io_file(&path);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].request_id, "r1");
    }

    #[test]
    fn span_log_redacts_large_context() {
        let dir = tempdir().unwrap();
        let w = SpanLogWriter::new(dir.path());
        let mut ev = make_event("t1", &new_span_id());
        ev.context = Some(serde_json::json!({"big": "y".repeat(20_000)}));
        w.append(&ev);
        let files = list_span_log_files(dir.path(), 1);
        let content = std::fs::read_to_string(&files[0].1).unwrap();
        assert!(content.contains(crate::model::REDACTION_MARKER));
        assert!(content.len() < 20_000);
    }

    #[test]
    fn read_skips_malformed_lines() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        std::fs::write(
            &path,
            "not json\n{}\n{\"event\":\"x\",\"timestamp\":\"2026-07-08T00:00:00Z\",\"level\":\"info\",\"module\":\"m\",\"trace_id\":\"t\",\"span_id\":\"s\"}\n",
        )
        .unwrap();
        let events = read_span_log_file(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "x");
    }

    #[test]
    fn build_span_tree_and_session_readers_aggregate_rotated_files() {
        let dir = tempdir().unwrap();
        let w = SpanLogWriter::new(dir.path());
        let trace = new_trace_id();
        let root_id = new_span_id();
        let child_id = new_span_id();

        let mut root = make_event(&trace, &root_id);
        root.event = "turn.start".into();
        let mut child = make_event(&trace, &child_id);
        child.parent_span_id = Some(root_id.clone());
        child.event = "model.call".into();
        let mut other = make_event(&trace, &new_span_id());
        other.session_id = Some("other-session".into());
        w.append(&root);
        w.append(&child);
        w.append(&other);

        let events = read_session_span_events(dir.path(), "s1", 1);
        assert_eq!(events.len(), 2);
        let tree = build_span_tree(&events);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].event.span_id, root_id);
        assert_eq!(tree[0].children.len(), 1);
        assert_eq!(tree[0].children[0].event.span_id, child_id);

        let mio = ModelIoWriter::new(dir.path(), "s1");
        mio.append(&ModelIoRecord {
            started_at: Utc::now(),
            completed_at: Utc::now(),
            duration_ms: 42,
            attempt: 1,
            request_id: "req-tree".into(),
            trace_id: trace,
            turn_id: None,
            session_id: "s1".into(),
            query_source: "main".into(),
            model: crate::model::ModelRef::default(),
            request: serde_json::json!({}),
            response: serde_json::json!({}),
            usage: crate::model::UsageSnapshot::default(),
        });
        let recs = read_session_model_io(dir.path(), "s1");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].request_id, "req-tree");
    }

    #[test]
    fn list_model_io_files_hides_rotated_shards_and_keeps_empty_active_session() {
        let dir = tempdir().unwrap();
        let mio_dir = dir.path().join(MODEL_IO_SUBDIR);
        fs::create_dir_all(&mio_dir).unwrap();
        let sid = "5facaf17-9cfd-4be1-a124-0ffdb6faf4cc";
        let mk_line = |req_id: &str, secs: i64| {
            let ts = chrono::DateTime::<Utc>::from_timestamp(secs, 0).unwrap();
            let rec = ModelIoRecord {
                started_at: ts,
                completed_at: ts,
                duration_ms: 10,
                attempt: 1,
                request_id: req_id.into(),
                trace_id: "t1".into(),
                turn_id: None,
                session_id: sid.into(),
                query_source: "main_turn".into(),
                model: crate::model::ModelRef::default(),
                request: serde_json::json!({}),
                response: serde_json::json!({}),
                usage: crate::model::UsageSnapshot::default(),
            };
            serde_json::to_string(&rec).unwrap() + "\n"
        };
        // 模拟轮转后活跃文件为空，真实记录全部在 .1/.2/.3 分片中。
        fs::write(mio_dir.join(format!("model-io-sess_{sid}.jsonl")), "").unwrap();
        fs::write(
            mio_dir.join(format!("model-io-sess_{sid}.1.jsonl")),
            mk_line("r3", 30),
        )
        .unwrap();
        fs::write(
            mio_dir.join(format!("model-io-sess_{sid}.2.jsonl")),
            mk_line("r2", 20),
        )
        .unwrap();
        fs::write(
            mio_dir.join(format!("model-io-sess_{sid}.3.jsonl")),
            mk_line("r1", 10),
        )
        .unwrap();

        let listed = list_model_io_files(dir.path());
        assert_eq!(listed.len(), 1, "轮转分片不得被列为独立幽灵会话");
        assert_eq!(listed[0].0, sid);
        assert!(listed[0].1.ends_with(format!("model-io-sess_{sid}.jsonl")));

        let recs = read_session_model_io(dir.path(), sid);
        let ids: Vec<&str> = recs.iter().map(|r| r.request_id.as_str()).collect();
        assert_eq!(ids, vec!["r1", "r2", "r3"]);
    }
}
