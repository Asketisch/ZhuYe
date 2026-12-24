//! SQLite WAL + BlobStore 无损持久化后端（Pillar 2）。
//!
//! 解决 JSONL 256 KiB 轮转仅留 3 份副本（>~1 MiB 丢早期消息）与 16 KiB 字符串字段截断问题：
//! - SQLite WAL 单库事务管理 `sessions` / `records` / `graph_checkpoints` / `pending_interactions`；
//! - 对密钥执行合规脱敏（`serialize_lossless_redacted`）但**不做 16 KiB 长度截断**；
//! - 超过 `blob_threshold_bytes`（默认 64 KiB）的 JSON 载荷外置存入内容寻址 [`BlobStore`]，
//!   并在 `replay` / `replay_since` 时透明还原完整对象；
//! - [`HybridRolloutRecorder`] 同时维护 SQLite 无损主库与 JSONL 兼容镜像，平滑兼容现有工具与历史数据。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use zhuye_protocol::{
    InteractionOutcome, MessageRole, PendingInteraction, RolloutError, RolloutRecord,
    RolloutRecorder, SessionInfo, ThreadId, TurnId,
};

use crate::blob_store::{BlobStore, DEFAULT_BLOB_THRESHOLD_BYTES};
use crate::index::{TitleScanState, extract_message_text, strip_synthetic_prompt_wrappers};
use crate::redact::serialize_lossless_redacted;
use crate::writer::JsonlRolloutWriter;

const DB_FILENAME: &str = "rollout.db";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    model TEXT NOT NULL DEFAULT '',
    parent_session_id TEXT,
    started_at TEXT NOT NULL,
    workspace TEXT,
    derived_title TEXT,
    explicit_title TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL,
    message_count INTEGER NOT NULL DEFAULT 0,
    has_meta INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS records (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    turn_id TEXT,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    is_blob INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_records_session_seq
    ON records(session_id, seq);

CREATE TABLE IF NOT EXISTS graph_checkpoints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    node TEXT NOT NULL,
    state_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_graph_checkpoints_session_id
    ON graph_checkpoints(session_id, id DESC);

CREATE TABLE IF NOT EXISTS pending_interactions (
    request_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    turn_id TEXT,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_pending_interactions_session_status
    ON pending_interactions(session_id, status, created_at_ms);
"#;

fn sql_err(e: rusqlite::Error) -> RolloutError {
    RolloutError::Storage(e.to_string())
}

fn record_kind_name(record: &RolloutRecord) -> &'static str {
    match record {
        RolloutRecord::SessionMeta { .. } => "session_meta",
        RolloutRecord::Message { .. } => "message",
        RolloutRecord::Compaction { .. } => "compaction",
        RolloutRecord::StreamRecoveryDiscarded { .. } => "stream_recovery_discarded",
        RolloutRecord::PromptSnapshot { .. } => "prompt_snapshot",
        RolloutRecord::InputDisposition { .. } => "input_disposition",
        RolloutRecord::Fork { .. } => "fork",
        RolloutRecord::Checkpoint { .. } => "checkpoint",
        RolloutRecord::Rewind { .. } => "rewind",
        RolloutRecord::DiscussionTranscript { .. } => "discussion_transcript",
        RolloutRecord::TokenCount { .. } => "token_count",
        RolloutRecord::PlanRequest { .. } => "plan_request",
        RolloutRecord::PlanReady { .. } => "plan_ready",
        RolloutRecord::PlanRejected { .. } => "plan_rejected",
        RolloutRecord::PermissionModeChanged { .. } => "permission_mode_changed",
        RolloutRecord::PromptSelectionChanged { .. } => "prompt_selection_changed",
        RolloutRecord::MemoryAccess { .. } => "memory_access",
        RolloutRecord::InteractionRequest { .. } => "interaction_request",
        RolloutRecord::InteractionResolution { .. } => "interaction_resolution",
        RolloutRecord::ToolExecution { .. } => "tool_execution",
        RolloutRecord::HistorySnapshot { .. } => "history_snapshot",
        RolloutRecord::ProvenanceSnapshot { .. } => "provenance_snapshot",
        RolloutRecord::DynamicContextSnapshot { .. } => "dynamic_context_snapshot",
        RolloutRecord::SessionTitle { .. } => "session_title",
        RolloutRecord::SessionForked { .. } => "session_forked",
    }
}

fn record_turn_id(record: &RolloutRecord) -> Option<TurnId> {
    match record {
        RolloutRecord::Message { turn_id, .. }
        | RolloutRecord::Compaction { turn_id, .. }
        | RolloutRecord::StreamRecoveryDiscarded { turn_id, .. }
        | RolloutRecord::InputDisposition { turn_id, .. }
        | RolloutRecord::Checkpoint { turn_id, .. }
        | RolloutRecord::Rewind { turn_id, .. }
        | RolloutRecord::TokenCount { turn_id, .. }
        | RolloutRecord::MemoryAccess { turn_id, .. }
        | RolloutRecord::ToolExecution { turn_id, .. }
        | RolloutRecord::HistorySnapshot { turn_id, .. }
        | RolloutRecord::ProvenanceSnapshot { turn_id, .. }
        | RolloutRecord::DynamicContextSnapshot { turn_id, .. } => Some(*turn_id),
        RolloutRecord::SessionForked { fork_turn_id, .. } => *fork_turn_id,
        _ => None,
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct BlobEnvelope {
    sha256: String,
    byte_len: u64,
}

fn encode_payload(
    blobs: &BlobStore,
    record: &RolloutRecord,
    threshold_bytes: usize,
) -> Result<(String, i64), RolloutError> {
    let json = serialize_lossless_redacted(record)?;
    if json.len() >= threshold_bytes {
        let blob_ref = blobs.put_str(&json, Some("application/json"), None)?;
        let env = BlobEnvelope {
            sha256: blob_ref.sha256,
            byte_len: blob_ref.byte_len,
        };
        let encoded = serde_json::to_string(&env)?;
        Ok((encoded, 1))
    } else {
        Ok((json, 0))
    }
}

fn decode_payload(
    blobs: &BlobStore,
    payload: &str,
    is_blob: i64,
) -> Result<RolloutRecord, RolloutError> {
    if is_blob != 0 {
        let env: BlobEnvelope = serde_json::from_str(payload)?;
        let raw = blobs.get_str(&env.sha256)?;
        Ok(serde_json::from_str(&raw)?)
    } else {
        Ok(serde_json::from_str(payload)?)
    }
}

/// 更新或按单个事件增量维护 SQLite `sessions` 汇总行（避免 list_sessions 全表扫描）。
fn apply_record_to_session_summary(
    conn: &Connection,
    session_id: ThreadId,
    record: &RolloutRecord,
) -> Result<(), RolloutError> {
    let sid = session_id.to_string();
    let now_iso = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT OR IGNORE INTO sessions (session_id, started_at) VALUES (?1, ?2)",
        params![sid, now_iso],
    )
    .map_err(sql_err)?;

    match record {
        RolloutRecord::SessionMeta {
            session_id: meta_sid,
            model,
            started_at,
            workspace,
            parent_session_id,
        } => {
            conn.execute(
                "INSERT INTO sessions (session_id, model, parent_session_id, started_at, workspace, has_meta)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1)
                 ON CONFLICT(session_id) DO UPDATE SET
                    model = excluded.model,
                    parent_session_id = excluded.parent_session_id,
                    started_at = excluded.started_at,
                    workspace = excluded.workspace,
                    has_meta = 1",
                params![
                    meta_sid.to_string(),
                    model,
                    parent_session_id.map(|p| p.to_string()),
                    started_at.to_rfc3339(),
                    workspace,
                ],
            )
            .map_err(sql_err)?;
        }
        RolloutRecord::SessionTitle { title, .. } => {
            if let Some(clean) = zhuye_protocol::derive_title(title) {
                conn.execute(
                    "UPDATE sessions SET explicit_title = ?1 WHERE session_id = ?2",
                    params![clean, sid],
                )
                .map_err(sql_err)?;
            }
        }
        RolloutRecord::Message {
            role: MessageRole::User,
            content,
            ..
        } => {
            let cleaned = strip_synthetic_prompt_wrappers(&extract_message_text(content));
            let maybe_title = (!cleaned.is_empty())
                .then(|| zhuye_protocol::derive_title(&cleaned))
                .flatten();
            conn.execute(
                "UPDATE sessions
                 SET message_count = message_count + 1,
                     derived_title = COALESCE(derived_title, ?1)
                 WHERE session_id = ?2",
                params![maybe_title, sid],
            )
            .map_err(sql_err)?;
        }
        RolloutRecord::Message { .. } => {
            conn.execute(
                "UPDATE sessions SET message_count = message_count + 1 WHERE session_id = ?1",
                params![sid],
            )
            .map_err(sql_err)?;
        }
        RolloutRecord::TokenCount {
            usage, cost_usd, ..
        } => {
            conn.execute(
                "UPDATE sessions
                 SET input_tokens = input_tokens + ?1,
                     output_tokens = output_tokens + ?2,
                     total_tokens = total_tokens + ?3,
                     cost_usd = CASE
                         WHEN ?4 IS NULL THEN cost_usd
                         ELSE COALESCE(cost_usd, 0.0) + ?4
                     END
                 WHERE session_id = ?5",
                params![
                    i64::from(usage.input_tokens),
                    i64::from(usage.output_tokens),
                    i64::from(usage.total_tokens),
                    cost_usd,
                    sid,
                ],
            )
            .map_err(sql_err)?;
        }
        RolloutRecord::InteractionRequest {
            request_id,
            kind,
            summary,
            created_at_ms,
            expires_at_ms,
            payload,
        } => {
            let interaction = PendingInteraction {
                request_id: request_id.clone(),
                kind: kind.clone(),
                summary: summary.clone(),
                created_at_ms: *created_at_ms,
                expires_at_ms: *expires_at_ms,
                payload: payload.clone(),
            };
            let payload_json = serde_json::to_string(&interaction)?;
            conn.execute(
                "INSERT INTO pending_interactions
                    (request_id, session_id, turn_id, payload_json, status, created_at_ms, expires_at_ms)
                 VALUES (?1, ?2, NULL, ?3, 'pending', ?4, ?5)
                 ON CONFLICT(request_id) DO UPDATE SET
                    payload_json = excluded.payload_json,
                    status = 'pending',
                    expires_at_ms = excluded.expires_at_ms",
                params![
                    request_id,
                    sid,
                    payload_json,
                    *created_at_ms as i64,
                    expires_at_ms.map(|ms| ms as i64),
                ],
            )
            .map_err(sql_err)?;
        }
        RolloutRecord::InteractionResolution {
            request_id,
            outcome,
            ..
        } => {
            let status = format!("{outcome:?}").to_lowercase();
            // 修复原因/依据：按 session_id 约束更新作用域，避免不同会话偶发碰撞 request_id 互相篡改状态。
            conn.execute(
                "UPDATE pending_interactions SET status = ?1 WHERE session_id = ?2 AND request_id = ?3",
                params![status, sid, request_id],
            )
            .map_err(sql_err)?;
        }
        _ => {
            conn.execute(
                "UPDATE sessions SET message_count = message_count + 1 WHERE session_id = ?1",
                params![sid],
            )
            .map_err(sql_err)?;
        }
    }
    Ok(())
}

/// 重建某个会话在 `sessions` 表的聚合行（用于 `truncate_after` 回退重算）。
fn rebuild_session_summary(
    conn: &Connection,
    blobs: &BlobStore,
    session_id: ThreadId,
) -> Result<(), RolloutError> {
    let sid = session_id.to_string();
    let mut stmt = conn
        .prepare("SELECT payload, is_blob FROM records WHERE session_id = ?1 ORDER BY seq ASC")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map(params![sid], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(sql_err)?;
    let mut recs = Vec::new();
    for r in rows {
        let (payload, is_blob) = r.map_err(sql_err)?;
        if let Ok(rec) = decode_payload(blobs, &payload, is_blob) {
            recs.push(rec);
        }
    }
    drop(stmt);

    conn.execute("DELETE FROM sessions WHERE session_id = ?1", params![sid])
        .map_err(sql_err)?;
    for rec in &recs {
        apply_record_to_session_summary(conn, session_id, rec)?;
    }
    Ok(())
}

/// 进程内可共享的 SQLite + BlobStore 无损 Rollout 存储底座。
#[derive(Debug)]
pub struct SqliteRolloutStore {
    base_dir: PathBuf,
    db_path: PathBuf,
    conn: Mutex<Connection>,
    blobs: BlobStore,
}

impl SqliteRolloutStore {
    /// 打开或初始化位于 `<base_dir>/rollout.db` 与 `<base_dir>/blobs` 的 WAL 持久化存储。
    pub fn open(base_dir: impl Into<PathBuf>) -> Result<Arc<Self>, RolloutError> {
        let base_dir = base_dir.into();
        std::fs::create_dir_all(&base_dir)?;
        let db_path = base_dir.join(DB_FILENAME);
        let conn = Connection::open(&db_path).map_err(sql_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(sql_err)?;
        conn.execute_batch(SCHEMA_SQL).map_err(sql_err)?;
        let blobs = BlobStore::new(base_dir.join("blobs"));
        Ok(Arc::new(Self {
            base_dir,
            db_path,
            conn: Mutex::new(conn),
            blobs,
        }))
    }

    /// 返回基目录路径。
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// 返回 SQLite 数据库文件路径。
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// 返回底层内容寻址 [`BlobStore`] 引用。
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// 为指定会话绑定写入句柄（默认超过 64 KiB 的记录转存 BlobStore）。
    pub fn recorder(self: &Arc<Self>, session_id: ThreadId) -> SqliteRolloutRecorder {
        SqliteRolloutRecorder {
            store: Arc::clone(self),
            session_id,
            blob_threshold_bytes: DEFAULT_BLOB_THRESHOLD_BYTES,
        }
    }

    /// 扫描历史 JSONL 目录并将尚未入库的会话一次性导入 SQLite（幂等）。
    pub fn import_jsonl_directory(&self) -> Result<usize, RolloutError> {
        let sessions = crate::index::list_sessions(&self.base_dir)?;
        let mut imported = 0usize;
        for info in sessions {
            let sid_str = info.session_id.to_string();
            let already_has_rows: i64 = {
                let conn = self.conn.lock();
                conn.query_row(
                    "SELECT COUNT(1) FROM records WHERE session_id = ?1",
                    params![sid_str],
                    |row| row.get(0),
                )
                .map_err(sql_err)?
            };
            if already_has_rows > 0 {
                continue;
            }
            let records = crate::reader::replay_blocking(&self.base_dir, info.session_id)?;
            if records.is_empty() {
                continue;
            }
            let mut conn = self.conn.lock();
            let tx = conn.transaction().map_err(sql_err)?;
            for rec in &records {
                let (payload, is_blob) =
                    encode_payload(&self.blobs, rec, DEFAULT_BLOB_THRESHOLD_BYTES)?;
                let turn_id_str = record_turn_id(rec).map(|t| t.to_string());
                let kind = record_kind_name(rec);
                tx.execute(
                    "INSERT INTO records (session_id, turn_id, kind, payload, is_blob, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        sid_str,
                        turn_id_str,
                        kind,
                        payload,
                        is_blob,
                        Utc::now().to_rfc3339()
                    ],
                )
                .map_err(sql_err)?;
                apply_record_to_session_summary(&tx, info.session_id, rec)?;
            }
            tx.commit().map_err(sql_err)?;
            imported += 1;
        }
        Ok(imported)
    }

    /// 从 SQLite 导出指定会话全部记录为兼容 JSONL 字符串（用于分享或离线归档）。
    pub fn export_session_jsonl(&self, session_id: ThreadId) -> Result<String, RolloutError> {
        let recs = self.replay_sync(session_id)?;
        let mut out = String::new();
        for rec in &recs {
            let line = serialize_lossless_redacted(rec)?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }

    /// 同步重放单会话全部记录。
    pub fn replay_sync(&self, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        self.replay_since_sync(session_id, 0).map(|(recs, _)| recs)
    }

    /// 同步增量重放 `seq > after_seq` 的记录并返回最新游标。
    pub fn replay_since_sync(
        &self,
        session_id: ThreadId,
        after_seq: u64,
    ) -> Result<(Vec<RolloutRecord>, u64), RolloutError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT seq, payload, is_blob
                 FROM records
                 WHERE session_id = ?1 AND seq > ?2
                 ORDER BY seq ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![session_id.to_string(), after_seq as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(sql_err)?;
        let mut recs = Vec::new();
        let mut last_seq = after_seq;
        for row in rows {
            let (seq, payload, is_blob) = row.map_err(sql_err)?;
            last_seq = last_seq.max(seq as u64);
            match decode_payload(&self.blobs, &payload, is_blob) {
                Ok(r) => recs.push(r),
                Err(err) => {
                    tracing::warn!(seq, error = %err, "sqlite rollout: skipping corrupt record");
                }
            }
        }
        Ok((recs, last_seq))
    }

    /// 同步列出 SQLite 库中全部会话元数据（按启动时间倒序）。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT session_id, model, started_at, message_count,
                        derived_title, explicit_title,
                        input_tokens, output_tokens, total_tokens,
                        cost_usd, workspace, parent_session_id
                 FROM sessions
                 WHERE has_meta = 1
                 ORDER BY started_at DESC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |row| {
                let sid_str: String = row.get(0)?;
                let model: String = row.get(1)?;
                let started_str: String = row.get(2)?;
                let message_count: i64 = row.get(3)?;
                let derived_title: Option<String> = row.get(4)?;
                let explicit_title: Option<String> = row.get(5)?;
                let input_tokens: i64 = row.get(6)?;
                let output_tokens: i64 = row.get(7)?;
                let total_tokens: i64 = row.get(8)?;
                let cost_usd: Option<f64> = row.get(9)?;
                let workspace: Option<String> = row.get(10)?;
                let parent_str: Option<String> = row.get(11)?;
                Ok((
                    sid_str,
                    model,
                    started_str,
                    message_count,
                    derived_title,
                    explicit_title,
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    cost_usd,
                    workspace,
                    parent_str,
                ))
            })
            .map_err(sql_err)?;

        let mut out = Vec::new();
        for item in rows {
            let (
                sid_str,
                model,
                started_str,
                message_count,
                derived_title,
                explicit_title,
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                workspace,
                parent_str,
            ) = item.map_err(sql_err)?;
            let Ok(session_id) = ThreadId::parse_str(&sid_str) else {
                continue;
            };
            let started_at = DateTime::parse_from_rfc3339(&started_str)
                .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc));
            let parent_session_id = parent_str
                .as_deref()
                .and_then(|s| ThreadId::parse_str(s).ok());
            // 显式重命名标题优先于首轮派生标题（与 TitleScanState 语义严格对齐）。
            let title = explicit_title.or(derived_title);
            out.push(SessionInfo {
                session_id,
                model,
                started_at,
                message_count: message_count.max(0) as usize,
                title,
                input_tokens: input_tokens.max(0) as u64,
                output_tokens: output_tokens.max(0) as u64,
                total_tokens: total_tokens.max(0) as u64,
                cost_usd,
                workspace,
                parent_session_id,
            });
        }
        Ok(out)
    }

    /// 清理 SQLite 库中已没有任何记录引用的孤儿 Blob 文件。
    pub fn gc_blobs_sync(&self) -> Result<usize, RolloutError> {
        // 修复原因/依据：此前先释放 conn 锁再执行 gc_unreferenced，期间并发写入的新 blob 尚未入库会被误删。
        let conn = self.conn.lock();
        let referenced: HashSet<String> = {
            let mut stmt = conn
                .prepare("SELECT payload FROM records WHERE is_blob = 1")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sql_err)?;
            let mut set = HashSet::new();
            for row in rows {
                let raw = row.map_err(sql_err)?;
                if let Ok(env) = serde_json::from_str::<BlobEnvelope>(&raw) {
                    set.insert(env.sha256);
                }
            }
            set
        };
        self.blobs.gc_unreferenced(&referenced)
    }
}

/// 同时检索 SQLite 库（若存在 `<base>/rollout.db`）与 JSONL 目录解析 `-c` / `-r N` 目标会话 ID。
pub fn resolve_session_index_any(
    base: &Path,
    continue_last: bool,
    resume_by: Option<usize>,
) -> anyhow::Result<ThreadId> {
    if !continue_last && resume_by.is_none() {
        anyhow::bail!("continue_last 与 resume_by 不能同时缺省");
    }
    let db_path = base.join(DB_FILENAME);
    if !db_path.exists() {
        return crate::index::resolve_session_index(base, continue_last, resume_by);
    }
    let sql_sessions = SqliteRolloutStore::open(base)
        .and_then(|s| s.list_sessions_sync())
        .unwrap_or_default();
    let jsonl_sessions = crate::index::list_sessions(base)?;
    let mut by_id: std::collections::HashMap<ThreadId, SessionInfo> = sql_sessions
        .into_iter()
        .map(|s| (s.session_id, s))
        .collect();
    for item in jsonl_sessions {
        by_id.entry(item.session_id).or_insert(item);
    }
    let mut all: Vec<SessionInfo> = by_id.into_values().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    if continue_last {
        return all
            .first()
            .map(|s| s.session_id)
            .ok_or_else(|| anyhow::anyhow!("没有任何历史会话可恢复"));
    }
    let idx = resume_by.unwrap_or(1);
    if idx == 0 || idx > all.len() {
        anyhow::bail!("请求第 {idx} 个历史会话越界（共有 {} 个会话）", all.len());
    }
    Ok(all[idx - 1].session_id)
}

/// 面向单会话的 SQLite + BlobStore [`RolloutRecorder`] 实现。
#[derive(Debug, Clone)]
pub struct SqliteRolloutRecorder {
    store: Arc<SqliteRolloutStore>,
    session_id: ThreadId,
    blob_threshold_bytes: usize,
}

impl SqliteRolloutRecorder {
    /// 绑定给定存储底座与会话 ID（默认 64 KiB 大对象外置阈值）。
    pub fn new(store: Arc<SqliteRolloutStore>, session_id: ThreadId) -> Self {
        Self {
            store,
            session_id,
            blob_threshold_bytes: DEFAULT_BLOB_THRESHOLD_BYTES,
        }
    }

    /// 自定义 BlobStore 外置阈值（主要供测试验证大载荷分流）。
    pub fn with_blob_threshold(mut self, threshold_bytes: usize) -> Self {
        self.blob_threshold_bytes = threshold_bytes.max(1);
        self
    }

    /// 返回共享存储底座句柄。
    pub fn store(&self) -> &Arc<SqliteRolloutStore> {
        &self.store
    }

    fn record_sync(&self, r: RolloutRecord) -> Result<(), RolloutError> {
        let (payload, is_blob) = encode_payload(&self.store.blobs, &r, self.blob_threshold_bytes)?;
        let sid_str = self.session_id.to_string();
        let turn_id_str = record_turn_id(&r).map(|t| t.to_string());
        let kind = record_kind_name(&r);
        let now_iso = Utc::now().to_rfc3339();

        let mut conn = self.store.conn.lock();
        let tx = conn.transaction().map_err(sql_err)?;
        tx.execute(
            "INSERT INTO records (session_id, turn_id, kind, payload, is_blob, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sid_str, turn_id_str, kind, payload, is_blob, now_iso],
        )
        .map_err(sql_err)?;
        apply_record_to_session_summary(&tx, self.session_id, &r)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn truncate_after_sync(&self, to_turn_id: Option<TurnId>) -> Result<usize, RolloutError> {
        let sid_str = self.session_id.to_string();
        let mut conn = self.store.conn.lock();
        let tx = conn.transaction().map_err(sql_err)?;
        let rows: Vec<(i64, Option<String>, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, turn_id, kind FROM records WHERE session_id = ?1 ORDER BY seq ASC",
                )
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map(params![sid_str], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(sql_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(sql_err)?
        };
        let target_turn_str = match to_turn_id {
            Some(tid) => tid.to_string(),
            None => match rows.iter().rev().find_map(|(_, t, _)| t.clone()) {
                Some(last) => last,
                None => return Ok(0),
            },
        };
        let Some(cut_seq) = rows.iter().find_map(|(seq, tid, _)| {
            (tid.as_deref() == Some(target_turn_str.as_str())).then_some(*seq)
        }) else {
            return Ok(0);
        };
        let dropped_messages = rows
            .iter()
            .filter(|(seq, _, kind)| *seq >= cut_seq && kind == "message")
            .count();
        tx.execute(
            "DELETE FROM records WHERE session_id = ?1 AND seq >= ?2 AND kind != 'session_meta'",
            params![sid_str, cut_seq],
        )
        .map_err(sql_err)?;
        rebuild_session_summary(&tx, &self.store.blobs, self.session_id)?;
        tx.commit().map_err(sql_err)?;
        Ok(dropped_messages)
    }

    fn fork_session_sync(
        &self,
        source_session_id: ThreadId,
        target_session_id: ThreadId,
        up_to_turn_id: Option<TurnId>,
        branch_name: String,
        git_commit_sha: Option<String>,
    ) -> Result<usize, RolloutError> {
        let src_records = self.store.replay_sync(source_session_id)?;
        let mut parent_model = String::from("unknown");
        let mut parent_workspace = None;
        let mut title_state = TitleScanState::new();
        for rec in &src_records {
            if let RolloutRecord::SessionMeta {
                model, workspace, ..
            } = rec
            {
                parent_model = model.clone();
                parent_workspace = workspace.clone();
            }
            title_state.push_record(rec);
        }

        let mut selected = Vec::new();
        selected.push(RolloutRecord::SessionMeta {
            session_id: target_session_id,
            model: parent_model,
            started_at: Utc::now(),
            workspace: parent_workspace,
            parent_session_id: Some(source_session_id),
        });

        let mut hit_target = false;
        let up_to_str = up_to_turn_id.map(|t| t.to_string());
        for rec in &src_records {
            if matches!(
                rec,
                RolloutRecord::SessionMeta { .. } | RolloutRecord::Fork { .. }
            ) {
                continue;
            }
            let rec_tid = record_turn_id(rec).map(|t| t.to_string());
            if let (Some(target), Some(rt), true) =
                (up_to_str.as_deref(), rec_tid.as_deref(), hit_target)
                && rt != target
            {
                break;
            }
            selected.push(rec.clone());
            if let (Some(target), Some(rt)) = (up_to_str.as_deref(), rec_tid.as_deref())
                && rt == target
            {
                hit_target = true;
            }
        }
        // 修复原因/依据：此前未命中目标回合仍静默复制整个父会话，会误导调用方以为已按目标回合截断分叉。
        if let Some(target) = up_to_turn_id
            && !hit_target
        {
            return Err(RolloutError::Storage(format!(
                "fork_session: 未在源会话 {source_session_id} 中找到目标回合 {target}"
            )));
        }

        let fork_marker = RolloutRecord::SessionForked {
            parent_session_id: source_session_id,
            child_session_id: target_session_id,
            fork_turn_id: up_to_turn_id,
            branch_name,
            git_commit_sha,
            at: Utc::now(),
        };
        selected.push(fork_marker.clone());
        let copied_count = selected.len();

        let target_sid_str = target_session_id.to_string();
        let src_sid_str = source_session_id.to_string();
        let now_iso = Utc::now().to_rfc3339();
        let mut conn = self.store.conn.lock();
        let tx = conn.transaction().map_err(sql_err)?;
        for rec in &selected {
            let (payload, is_blob) =
                encode_payload(&self.store.blobs, rec, self.blob_threshold_bytes)?;
            let turn_str = record_turn_id(rec).map(|t| t.to_string());
            let kind = record_kind_name(rec);
            tx.execute(
                "INSERT INTO records (session_id, turn_id, kind, payload, is_blob, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![target_sid_str, turn_str, kind, payload, is_blob, now_iso],
            )
            .map_err(sql_err)?;
            apply_record_to_session_summary(&tx, target_session_id, rec)?;
        }
        // 在源会话中也写一条 SessionForked 血缘边，形成可遍历 Fork DAG。
        let (src_payload, src_blob) =
            encode_payload(&self.store.blobs, &fork_marker, self.blob_threshold_bytes)?;
        tx.execute(
            "INSERT INTO records (session_id, turn_id, kind, payload, is_blob, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                src_sid_str,
                up_to_turn_id.map(|t| t.to_string()),
                record_kind_name(&fork_marker),
                src_payload,
                src_blob,
                now_iso
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(copied_count)
    }
}

#[async_trait]
impl RolloutRecorder for SqliteRolloutRecorder {
    fn supports_strict_tool_journal(&self) -> bool {
        // 修复原因/依据：SQLite WAL 在事务 commit 返回前已同步落盘 WAL 帧，跨进程
        // `--resume` 与 `SIGKILL` 后立即可见，满足严格工具开始记录契约。
        true
    }

    async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.record_sync(r))
            .await
            .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn replay(&self, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || store.replay_sync(session_id))
            .await
            .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || store.list_sessions_sync())
            .await
            .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn truncate_after(&self, to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError> {
        let this = self.clone();
        let target = to_turn_id.copied();
        tokio::task::spawn_blocking(move || this.truncate_after_sync(target))
            .await
            .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn flush(&self) -> Result<(), RolloutError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                .map_err(sql_err)
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn replay_since(
        &self,
        session_id: ThreadId,
        after_seq: u64,
    ) -> Result<(Vec<RolloutRecord>, u64), RolloutError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || store.replay_since_sync(session_id, after_seq))
            .await
            .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn save_graph_checkpoint(
        &self,
        turn_id: TurnId,
        node: &str,
        state: serde_json::Value,
    ) -> Result<(), RolloutError> {
        let store = Arc::clone(&self.store);
        let sid = self.session_id.to_string();
        let turn_str = turn_id.to_string();
        let node = node.to_string();
        let state_json = serde_json::to_string(&state)?;
        let now_iso = Utc::now().to_rfc3339();
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            conn.execute(
                "INSERT INTO graph_checkpoints (session_id, turn_id, node, state_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![sid, turn_str, node, state_json, now_iso],
            )
            .map_err(sql_err)?;
            Ok(())
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn load_latest_graph_checkpoint(
        &self,
        session_id: ThreadId,
    ) -> Result<Option<(TurnId, String, serde_json::Value)>, RolloutError> {
        let store = Arc::clone(&self.store);
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            let row = conn
                .query_row(
                    "SELECT turn_id, node, state_json
                     FROM graph_checkpoints
                     WHERE session_id = ?1
                     ORDER BY id DESC
                     LIMIT 1",
                    params![sid],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_err)?;
            let Some((turn_str, node, state_json)) = row else {
                return Ok(None);
            };
            let turn_id = TurnId::parse_str(&turn_str)
                .map_err(|e| RolloutError::Storage(format!("非法 checkpoint turn_id: {e}")))?;
            let state: serde_json::Value = serde_json::from_str(&state_json)?;
            Ok(Some((turn_id, node, state)))
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn save_pending_interaction(
        &self,
        interaction: &PendingInteraction,
        turn_id: Option<TurnId>,
    ) -> Result<(), RolloutError> {
        let store = Arc::clone(&self.store);
        let sid = self.session_id.to_string();
        let req_id = interaction.request_id.clone();
        let turn_str = turn_id.map(|t| t.to_string());
        let payload_json = serde_json::to_string(interaction)?;
        let created_at_ms = interaction.created_at_ms as i64;
        let expires_at_ms = interaction.expires_at_ms.map(|ms| ms as i64);
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            conn.execute(
                "INSERT INTO pending_interactions
                    (request_id, session_id, turn_id, payload_json, status, created_at_ms, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6)
                 ON CONFLICT(request_id) DO UPDATE SET
                    turn_id = COALESCE(excluded.turn_id, pending_interactions.turn_id),
                    payload_json = excluded.payload_json,
                    status = 'pending',
                    expires_at_ms = excluded.expires_at_ms
                 WHERE pending_interactions.session_id = excluded.session_id",
                params![req_id, sid, turn_str, payload_json, created_at_ms, expires_at_ms],
            )
            .map_err(sql_err)?;
            Ok(())
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn mark_interaction_resolved(
        &self,
        request_id: &str,
        outcome: InteractionOutcome,
    ) -> Result<(), RolloutError> {
        let store = Arc::clone(&self.store);
        let sid = self.session_id.to_string();
        let req_id = request_id.to_string();
        let status = format!("{outcome:?}").to_lowercase();
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE pending_interactions SET status = ?1 WHERE session_id = ?2 AND request_id = ?3",
                params![status, sid, req_id],
            )
            .map_err(sql_err)?;
            Ok(())
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn load_pending_interactions(
        &self,
        session_id: ThreadId,
    ) -> Result<Vec<PendingInteraction>, RolloutError> {
        let store = Arc::clone(&self.store);
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = store.conn.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT payload_json
                     FROM pending_interactions
                     WHERE session_id = ?1 AND status = 'pending'
                     ORDER BY created_at_ms ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![sid], |row| row.get::<_, String>(0))
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for r in rows {
                let json = r.map_err(sql_err)?;
                if let Ok(item) = serde_json::from_str::<PendingInteraction>(&json) {
                    out.push(item);
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }

    async fn fork_session(
        &self,
        source_session_id: ThreadId,
        target_session_id: ThreadId,
        up_to_turn_id: Option<TurnId>,
        branch_name: &str,
        git_commit_sha: Option<&str>,
    ) -> Result<usize, RolloutError> {
        let this = self.clone();
        let branch = branch_name.to_string();
        let sha = git_commit_sha.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            this.fork_session_sync(
                source_session_id,
                target_session_id,
                up_to_turn_id,
                branch,
                sha,
            )
        })
        .await
        .map_err(|e| RolloutError::Storage(format!("spawn_blocking 失败: {e}")))?
    }
}

/// 混合后端（SQLite+BlobStore 无损主库 + JSONL 兼容镜像）：
/// 写时同步双写、读时优先无损 SQLite（空库自动回退既有 JSONL）。
#[derive(Debug)]
pub struct HybridRolloutRecorder {
    sqlite: SqliteRolloutRecorder,
    jsonl: JsonlRolloutWriter,
}

impl HybridRolloutRecorder {
    /// 打开 `<base_dir>/rollout.db` 并挂载同目录下的 JSONL 兼容 writer。
    pub fn open(base_dir: impl Into<PathBuf>, session_id: ThreadId) -> Result<Self, RolloutError> {
        let base_dir = base_dir.into();
        let store = SqliteRolloutStore::open(&base_dir)?;
        let sqlite = store.recorder(session_id);
        let jsonl = JsonlRolloutWriter::new(base_dir, session_id);
        Ok(Self { sqlite, jsonl })
    }

    /// 返回底层无损 SQLite recorder。
    pub fn sqlite(&self) -> &SqliteRolloutRecorder {
        &self.sqlite
    }

    /// 返回兼容 JSONL writer。
    pub fn jsonl(&self) -> &JsonlRolloutWriter {
        &self.jsonl
    }
}

#[async_trait]
impl RolloutRecorder for HybridRolloutRecorder {
    fn supports_strict_tool_journal(&self) -> bool {
        // 修复原因/依据：Hybrid 默认后端同时同步写入无损 SQLite WAL 主库与 JSONL `.tool-journal`
        // 镜像，二者任一支持（实际两者皆支持）即满足 `[tool_journal].strict = true`。
        self.sqlite.supports_strict_tool_journal() || self.jsonl.supports_strict_tool_journal()
    }

    async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError> {
        self.sqlite.record(r.clone()).await?;
        // 兼容镜像最佳努力写入 JSONL（即使因超大文件/特殊权限失败也不阻塞无损主库，记 warn 即可）。
        if let Err(err) = self.jsonl.record(r).await {
            tracing::warn!(error = %err, "hybrid rollout: jsonl mirror write failed");
        }
        Ok(())
    }

    async fn replay(&self, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        let sql_recs = self.sqlite.replay(session_id).await?;
        if !sql_recs.is_empty() {
            return Ok(sql_recs);
        }
        self.jsonl.replay(session_id).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        let sql_sessions = self.sqlite.list_sessions().await?;
        let mut by_id: std::collections::HashMap<ThreadId, SessionInfo> = sql_sessions
            .into_iter()
            .map(|s| (s.session_id, s))
            .collect();
        for jsonl_s in self.jsonl.list_sessions().await? {
            by_id.entry(jsonl_s.session_id).or_insert(jsonl_s);
        }
        let mut merged: Vec<SessionInfo> = by_id.into_values().collect();
        merged.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        Ok(merged)
    }

    async fn truncate_after(&self, to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError> {
        let dropped_sql = self.sqlite.truncate_after(to_turn_id).await?;
        let dropped_jsonl = self.jsonl.truncate_after(to_turn_id).await?;
        Ok(dropped_sql.max(dropped_jsonl))
    }

    async fn flush(&self) -> Result<(), RolloutError> {
        let r1 = self.sqlite.flush().await;
        let r2 = self.jsonl.flush().await;
        r1?;
        r2
    }

    async fn replay_since(
        &self,
        session_id: ThreadId,
        after_seq: u64,
    ) -> Result<(Vec<RolloutRecord>, u64), RolloutError> {
        let (sql_recs, last_seq) = self.sqlite.replay_since(session_id, after_seq).await?;
        if after_seq == 0 && sql_recs.is_empty() {
            let legacy = self.jsonl.replay(session_id).await?;
            let count = legacy.len() as u64;
            return Ok((legacy, count));
        }
        Ok((sql_recs, last_seq))
    }

    async fn save_graph_checkpoint(
        &self,
        turn_id: TurnId,
        node: &str,
        state: serde_json::Value,
    ) -> Result<(), RolloutError> {
        self.sqlite
            .save_graph_checkpoint(turn_id, node, state)
            .await
    }

    async fn load_latest_graph_checkpoint(
        &self,
        session_id: ThreadId,
    ) -> Result<Option<(TurnId, String, serde_json::Value)>, RolloutError> {
        self.sqlite.load_latest_graph_checkpoint(session_id).await
    }

    async fn save_pending_interaction(
        &self,
        interaction: &PendingInteraction,
        turn_id: Option<TurnId>,
    ) -> Result<(), RolloutError> {
        self.sqlite
            .save_pending_interaction(interaction, turn_id)
            .await
    }

    async fn mark_interaction_resolved(
        &self,
        request_id: &str,
        outcome: InteractionOutcome,
    ) -> Result<(), RolloutError> {
        self.sqlite
            .mark_interaction_resolved(request_id, outcome)
            .await
    }

    async fn load_pending_interactions(
        &self,
        session_id: ThreadId,
    ) -> Result<Vec<PendingInteraction>, RolloutError> {
        self.sqlite.load_pending_interactions(session_id).await
    }

    async fn fork_session(
        &self,
        source_session_id: ThreadId,
        target_session_id: ThreadId,
        up_to_turn_id: Option<TurnId>,
        branch_name: &str,
        git_commit_sha: Option<&str>,
    ) -> Result<usize, RolloutError> {
        let copied = self
            .sqlite
            .fork_session(
                source_session_id,
                target_session_id,
                up_to_turn_id,
                branch_name,
                git_commit_sha,
            )
            .await?;
        // 若源会话存在 JSONL 文件，亦尽力派生兼容 JSONL 分叉副本。
        if self
            .jsonl
            .replay(source_session_id)
            .await
            .is_ok_and(|v| !v.is_empty())
        {
            let _ = crate::index::fork_session_with_id_up_to(
                self.sqlite.store().base_dir(),
                source_session_id,
                target_session_id,
                branch_name,
                up_to_turn_id.as_ref(),
            );
        }
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::{InteractionKind, SessionTitleSource, TokenUsage};

    #[tokio::test]
    async fn sqlite_and_blob_store_lossless_over_five_megabytes_and_redacts_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SqliteRolloutStore::open(tmp.path()).unwrap();
        let sid = ThreadId::new();
        let rec = store.recorder(sid);

        rec.record(RolloutRecord::session_meta(sid, "openai/gpt-5"))
            .await
            .unwrap();
        let huge = format!(
            "sk-1234567890abcdefghij1234567890abcdefghij\n{}",
            "超大工具输出无损校验-".repeat(250_000) // > 6.5 MiB
        );
        let t1 = TurnId::new();
        rec.record(RolloutRecord::message(
            t1,
            MessageRole::User,
            serde_json::json!(huge),
        ))
        .await
        .unwrap();
        rec.flush().await.unwrap();

        let replayed = rec.replay(sid).await.unwrap();
        assert_eq!(replayed.len(), 2);
        match &replayed[1] {
            RolloutRecord::Message { content, .. } => {
                let text = content.as_str().unwrap();
                assert!(!text.contains("sk-1234567890"), "合规密钥脱敏仍必须生效");
                assert!(
                    text.contains("[REDACTED:openai_key]"),
                    "应替换为 [REDACTED:openai_key]，实际前 80 字符: {}",
                    &text[..text.len().min(80)]
                );
                assert!(
                    text.len() > 5 * 1024 * 1024,
                    "大于 5 MiB 载荷必须零截断完整还原，实际 {} 字节",
                    text.len()
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 测试 JSONL 导出与增量游标 replay_since
        let (delta, cursor) = rec.replay_since(sid, 1).await.unwrap();
        assert_eq!(delta.len(), 1);
        assert!(cursor >= 2);
        let exported = store.export_session_jsonl(sid).unwrap();
        assert_eq!(exported.lines().count(), 2);
    }

    #[tokio::test]
    async fn sqlite_store_maintains_titles_tokens_checkpoints_pending_and_forks() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SqliteRolloutStore::open(tmp.path()).unwrap();
        let sid = ThreadId::new();
        let rec = store.recorder(sid);

        let t1 = TurnId::new();
        let t2 = TurnId::new();
        rec.record(RolloutRecord::session_meta(sid, "anthropic/claude"))
            .await
            .unwrap();
        rec.record(RolloutRecord::message(
            t1,
            MessageRole::User,
            serde_json::json!("<system-reminder>noise</system-reminder>\n真实首问"),
        ))
        .await
        .unwrap();
        rec.record(RolloutRecord::TokenCount {
            turn_id: t1,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                cached_tokens: 20,
                cache_write_tokens: 0,
                total_tokens: 150,
            },
            model: Some("anthropic/claude".into()),
            provider: Some("anthropic".into()),
            cost_usd: Some(0.05),
            at: Utc::now(),
        })
        .await
        .unwrap();
        rec.record(RolloutRecord::message(
            t2,
            MessageRole::User,
            serde_json::json!("第二轮"),
        ))
        .await
        .unwrap();
        rec.record(RolloutRecord::SessionTitle {
            title: "显式命名会话".into(),
            source: SessionTitleSource::User,
            at: Utc::now(),
        })
        .await
        .unwrap();

        let sessions = rec.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("显式命名会话"));
        assert_eq!(sessions[0].total_tokens, 150);
        assert!((sessions[0].cost_usd.unwrap() - 0.05).abs() < 1e-9);

        // 图检查点与挂起交互持久化恢复
        rec.save_graph_checkpoint(t2, "tool_exec", serde_json::json!({"iteration": 2}))
            .await
            .unwrap();
        let cp = rec
            .load_latest_graph_checkpoint(sid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cp.0, t2);
        assert_eq!(cp.1, "tool_exec");
        assert_eq!(cp.2["iteration"], 2);

        let interaction = PendingInteraction {
            request_id: "int-1".into(),
            kind: InteractionKind::Tool {
                tool_name: "bash".into(),
            },
            summary: "rm -rf /tmp/foo".into(),
            created_at_ms: 999,
            expires_at_ms: None,
            payload: serde_json::json!({"cmd": "echo hi"}),
        };
        rec.save_pending_interaction(&interaction, Some(t2))
            .await
            .unwrap();
        assert_eq!(rec.load_pending_interactions(sid).await.unwrap().len(), 1);
        rec.mark_interaction_resolved("int-1", InteractionOutcome::Answered)
            .await
            .unwrap();
        assert!(rec.load_pending_interactions(sid).await.unwrap().is_empty());

        // 从 t1 分叉创建子会话，确认 t2 不进入子会话
        let child = ThreadId::new();
        rec.fork_session(sid, child, Some(t1), "branch-a", Some("abc1234"))
            .await
            .unwrap();
        let child_recs = rec.replay(child).await.unwrap();
        assert!(child_recs.iter().all(|r| !matches!(
            r,
            RolloutRecord::Message { turn_id, .. } if *turn_id == t2
        )));
        assert!(child_recs.iter().any(|r| matches!(
            r,
            RolloutRecord::SessionForked { branch_name, git_commit_sha, .. }
            if branch_name == "branch-a" && git_commit_sha.as_deref() == Some("abc1234")
        )));

        // truncate_after 回退并校验统计重算
        let dropped = rec.truncate_after(Some(&t2)).await.unwrap();
        assert_eq!(dropped, 1);
        let after = rec.replay(sid).await.unwrap();
        assert!(after.iter().all(|r| !matches!(
            r,
            RolloutRecord::Message { turn_id, .. } if *turn_id == t2
        )));
    }

    #[tokio::test]
    async fn sqlite_and_hybrid_recorders_support_strict_tool_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SqliteRolloutStore::open(tmp.path()).unwrap();
        let sid = ThreadId::new();
        let t1 = TurnId::new();
        let sql_rec = store.recorder(sid);
        assert!(sql_rec.supports_strict_tool_journal());

        let hybrid = HybridRolloutRecorder::open(tmp.path(), sid).unwrap();
        assert!(hybrid.supports_strict_tool_journal());
        hybrid
            .record(RolloutRecord::session_meta(sid, "mock/m1"))
            .await
            .unwrap();
        hybrid
            .record(RolloutRecord::ToolExecution {
                session_id: sid,
                turn_id: t1,
                call_id: "call-strict-1".into(),
                tool_name: "bash".into(),
                phase: zhuye_protocol::ToolExecutionPhase::Started,
                is_error: None,
                at: Utc::now(),
            })
            .await
            .unwrap();

        let replayed = hybrid.replay(sid).await.unwrap();
        assert!(replayed.iter().any(|r| matches!(
            r,
            RolloutRecord::ToolExecution { call_id, .. } if call_id == "call-strict-1"
        )));
    }
}
