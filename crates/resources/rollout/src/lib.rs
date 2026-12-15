//! `rollout` —— 带轮转与脱敏的 JSONL rollout 持久化。
//!
//! `core` 产出的每条 [`zhuye_protocol::RolloutRecord`] 都会
//! 追加到 per-thread 文件,位于
//! `$ZHUYE_HOME/sessions/YYYY/MM/DD/<thread_id>.jsonl`(默认数据目录为
//! `~/.zhuye`)。文件大小到 256 KiB
//! 时触发轮转,最多保留 3 份轮转副本。
//!
//! 大字符串字段截断到 16 KiB 并标记为 `[redacted]`,防止失控的工具输出
//! 把 rollout 撑爆。脱敏 pass 对所有 record 类型统一 —— 不维护
//! key 名的黑名单,因为各 provider 的 schema 差异较大。
//!
//! Resume 只回放历史:[`replay::replay`] 返回该 thread 的全部
//! [`zhuye_protocol::RolloutRecord`],由 caller
//! (`exec::bootstrap_resume`) 丢弃飞行中的工具调用对、
//! 注入一条合成 `<system-reminder>resumed session</system-reminder>`。
//!
//! v1.x:`SessionInfo` 携带 `input_tokens` / `output_tokens` / `total_tokens`
//! / `cost_usd`,从每条 `RolloutRecord::TokenCount` 聚合。旧 jsonl
//! 没有该记录时,四个字段分别为 0 / None。`model_call` 节点在每次 LLM
//! 调用后 best-effort 追加一条 `TokenCount` 记录,让 CLI
//! `zhuye session ls/show` 跨进程可见累计。

/// F42:GenUI 产物(内容寻址 + 可见性 + 沙箱渲染策略)。
#[cfg(feature = "experimental")]
pub mod artifacts;
pub mod blob_store;
pub mod export;
pub mod index;
pub mod path;
pub mod reader;
pub mod redact;
pub mod search;
/// F48:会话索引 + 血缘 + 变更捕获。
#[cfg(feature = "experimental")]
pub mod session_store;
pub mod sqlite_store;
#[cfg(feature = "experimental")]
pub use artifacts::{
    Artifact, ArtifactError, ArtifactKind, ArtifactStore, ArtifactVisibility, RenderPolicy,
};
#[cfg(feature = "experimental")]
pub use session_store::{ChangeEvent, ChangeLog, Lineage, SessionEntry, SessionIndex};
pub mod types;
pub mod writer;

pub use blob_store::{BlobStore, DEFAULT_BLOB_THRESHOLD_BYTES, sha256_hex};
pub use export::{
    MAX_MARKDOWN_CHARS, MarkdownExport, export_session_markdown, exports_dir, render_transcript,
    render_usage_section, to_markdown,
};
pub use index::{
    TitleScanState, all_model_usage, derive_title_from_body, resolve_display_title, session_stats,
    strip_synthetic_prompt_wrappers,
};
pub use reader::{replay, replay_blocking, replay_path};
pub use search::{SearchHit, SearchOptions, search_sessions};
pub use sqlite_store::{
    HybridRolloutRecorder, SqliteRolloutRecorder, SqliteRolloutStore, resolve_session_index_any,
};
pub use writer::JsonlRolloutWriter;

// `RolloutRecord` 在此 re-export,是因为 `redact.rs` 通过
// `crate::RolloutRecord` 引用它。其它 protocol 类型(MessageRole、
// NullRecorder、RolloutRecorder、SessionInfo)此前也在这里 re-export,
// 但没有使用者 —— caller 直接从 `zhuye_protocol` 导入。
pub use zhuye_protocol::RolloutRecord;
