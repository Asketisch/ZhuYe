//! 待审候选记忆与整理建议箱持久化（`~/.zhuye/memory-distill/staging/<ws-hash>.json`）。
//!
//! 防止 350M 小模型偶发幻觉直接污染权威记忆库：默认先将候选事实与合并建议存入本地
//! staging 文件（原子写 + 上限 100 条 FIFO 淘汰），由用户经 `memory_distill_review`
//! 工具或 `/memory-review` 命令审阅后一键批准写入 `zhuye-memory`。

use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zhuye_memory::MemoryScope;

use crate::DistillError;
use crate::pipeline::distill::commit_fact_to_store;
use crate::pipeline::format::{format_enriched_body, sanitize_entry_key};
use crate::pipeline::schemas::{ConflictNote, MergeProposal};
use crate::store_bridge::{MemoryStoreBridge, StoreWriteOutcome, WriteAuthority};

/// 单个工作区待审箱最大条目上限（超限时按先进先出裁剪最旧 `Pending` 项）。
const MAX_STAGING_ITEMS: usize = 100;

/// 候选条目的载荷类型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StagingPayload {
    /// 新抽取出或待更新的一条记忆事实。
    Fact {
        key: String,
        content: String,
        layer: String,
        scope: MemoryScope,
        keywords: Vec<String>,
        topic: Option<String>,
        confidence: f32,
        source_session: Option<String>,
        source_turn: Option<String>,
    },
    /// 两阶段整理产出的语义合并/取代建议。
    Merge {
        scope: MemoryScope,
        proposal: MergeProposal,
    },
    /// 两阶段整理发现的矛盾警示（批准即忽略/确认已阅，或手动修稿后再写库）。
    Conflict {
        scope: MemoryScope,
        conflict: ConflictNote,
    },
}

/// 一条待审记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StagingItem {
    pub id: String,
    pub created_at: String,
    pub payload: StagingPayload,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StagingFile {
    items: Vec<StagingItem>,
}

/// 审阅操作统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReport {
    pub approved: usize,
    pub rejected: usize,
    pub skipped_tombstoned: usize,
    pub conflicts: usize,
    pub remaining: usize,
    pub details: Vec<String>,
}

/// 工作区作用域的待审候选箱存储。
#[derive(Debug, Clone)]
pub struct StagingStore {
    file_path: PathBuf,
}

impl StagingStore {
    /// 为指定工作区和用户数据目录构造候选箱路径。
    pub fn for_workspace(workspace: &Path, user_data_dir: &Path) -> Self {
        let canon = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut hasher = Sha256::new();
        hasher.update(canon.to_string_lossy().as_bytes());
        let digest: String = hasher
            .finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        let file_path = user_data_dir
            .join("memory-distill")
            .join("staging")
            .join(format!("{digest}.json"));
        Self { file_path }
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    /// 列出全部待审记录。
    pub fn list(&self) -> Result<Vec<StagingItem>, DistillError> {
        Ok(self.load_file()?.items)
    }

    /// 批量追加候选记录（按条目去重或更新同类待审键），原子落盘。
    pub fn enqueue(&self, new_payloads: Vec<StagingPayload>) -> Result<usize, DistillError> {
        if new_payloads.is_empty() {
            return Ok(0);
        }
        let mut doc = self.load_file()?;
        let mut added = 0usize;
        for payload in new_payloads {
            // 同目标键或同合并目标若已在候选箱，用最新版本覆盖以免重复堆叠待审项。
            let dedup_sig = payload_signature(&payload);
            doc.items
                .retain(|existing| payload_signature(&existing.payload) != dedup_sig);
            let short_id = Uuid::new_v4().to_string()[..8].to_string();
            doc.items.push(StagingItem {
                id: short_id,
                created_at: Utc::now().to_rfc3339(),
                payload,
            });
            added += 1;
        }
        if doc.items.len() > MAX_STAGING_ITEMS {
            let overflow = doc.items.len() - MAX_STAGING_ITEMS;
            doc.items.drain(0..overflow);
        }
        self.save_file(&doc)?;
        Ok(added)
    }

    /// 批准指定 ID 列表（`ids` 为空且 `all = true` 时批准全部）正式写入 `zhuye-memory`。
    pub fn approve(
        &self,
        ids: &[String],
        all: bool,
        bridge: &MemoryStoreBridge,
        agent_type: &str,
        enrich_keywords: bool,
    ) -> Result<ReviewReport, DistillError> {
        let mut doc = self.load_file()?;
        let mut report = ReviewReport::default();
        let mut kept: Vec<StagingItem> = Vec::with_capacity(doc.items.len());

        for item in doc.items.drain(..) {
            let selected = all || ids.iter().any(|id| id == &item.id);
            if !selected {
                kept.push(item);
                continue;
            }
            match apply_staging_item(&item.payload, bridge, agent_type, enrich_keywords)? {
                ApplyStatus::Applied(msg) => {
                    report.approved += 1;
                    report.details.push(format!("[{}] {}", item.id, msg));
                }
                ApplyStatus::Tombstoned(msg) => {
                    report.skipped_tombstoned += 1;
                    report.details.push(format!("[{}] {}", item.id, msg));
                }
                ApplyStatus::Conflict(msg) => {
                    report.conflicts += 1;
                    report.details.push(format!("[{}] {}", item.id, msg));
                    kept.push(item);
                }
            }
        }
        doc.items = kept;
        report.remaining = doc.items.len();
        self.save_file(&doc)?;
        Ok(report)
    }

    /// 拒绝/丢弃指定 ID 列表（`all = true` 时清空候选箱）。
    pub fn reject(&self, ids: &[String], all: bool) -> Result<ReviewReport, DistillError> {
        let mut doc = self.load_file()?;
        let before = doc.items.len();
        if all {
            doc.items.clear();
        } else {
            doc.items
                .retain(|item| !ids.iter().any(|id| id == &item.id));
        }
        let rejected = before - doc.items.len();
        let remaining = doc.items.len();
        self.save_file(&doc)?;
        Ok(ReviewReport {
            rejected,
            remaining,
            ..Default::default()
        })
    }

    fn load_file(&self) -> Result<StagingFile, DistillError> {
        match std::fs::read_to_string(&self.file_path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
                DistillError::Staging(format!(
                    "解析待审候选箱 {} 失败: {e}",
                    self.file_path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StagingFile::default()),
            Err(e) => Err(DistillError::Io(e)),
        }
    }

    fn save_file(&self, doc: &StagingFile) -> Result<(), DistillError> {
        if let Some(parent) = self.file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(doc)
            .map_err(|e| DistillError::Staging(format!("序列化候选箱失败: {e}")))?;
        zhuye_fs::write_atomic(&self.file_path, json.as_bytes())?;
        Ok(())
    }
}

enum ApplyStatus {
    Applied(String),
    Tombstoned(String),
    Conflict(String),
}

fn apply_staging_item(
    payload: &StagingPayload,
    bridge: &MemoryStoreBridge,
    agent_type: &str,
    enrich_keywords: bool,
) -> Result<ApplyStatus, DistillError> {
    match payload {
        StagingPayload::Fact {
            key,
            content,
            scope,
            keywords,
            topic,
            source_session,
            source_turn,
            ..
        } => {
            let safe_key = sanitize_entry_key(key)
                .ok_or_else(|| DistillError::Staging(format!("候选条目键 `{key}` 不合法")))?;
            let (outcome, topic_note) = commit_fact_to_store(
                bridge,
                *scope,
                agent_type,
                &safe_key,
                content,
                keywords,
                topic.as_deref(),
                enrich_keywords,
                WriteAuthority::UserApproved,
                source_session.as_deref(),
                source_turn.as_deref(),
                Some("staging-approved"),
            )?;
            match outcome {
                StoreWriteOutcome::Written { .. } => Ok(ApplyStatus::Applied(format!(
                    "已写入 {scope}/{safe_key}{topic_note}"
                ))),
                StoreWriteOutcome::SkippedTombstoned => Ok(ApplyStatus::Tombstoned(format!(
                    "条目 {scope}/{safe_key} 为墓碑，已跳过"
                ))),
                StoreWriteOutcome::Conflict => Ok(ApplyStatus::Conflict(format!(
                    "条目 {scope}/{safe_key} 写入冲突，保留待审"
                ))),
            }
        }
        StagingPayload::Merge { scope, proposal } => {
            let _lease = bridge.acquire_claim_lease(*scope, agent_type, "memory-distill-review")?;
            let keep_key = sanitize_entry_key(&proposal.keep_key).ok_or_else(|| {
                DistillError::Staging(format!("合并目标键 `{}` 不合法", proposal.keep_key))
            })?;
            let merged_value = format_enriched_body(
                &proposal.merged_content,
                &proposal.keywords,
                enrich_keywords,
            );
            match bridge.write_entry(
                *scope,
                agent_type,
                &keep_key,
                &merged_value,
                None,
                WriteAuthority::UserApproved,
                None,
                None,
                Some("consolidate-merge"),
            )? {
                StoreWriteOutcome::Written { .. } => {
                    for drop_key in &proposal.drop_keys {
                        if drop_key != &keep_key {
                            bridge.delete_entry(*scope, agent_type, drop_key)?;
                        }
                    }
                    Ok(ApplyStatus::Applied(format!(
                        "已合并至 {scope}/{keep_key}，清理 {} 个冗余条目",
                        proposal.drop_keys.len()
                    )))
                }
                StoreWriteOutcome::SkippedTombstoned => Ok(ApplyStatus::Tombstoned(format!(
                    "目标 {scope}/{keep_key} 已删除，跳过合并"
                ))),
                StoreWriteOutcome::Conflict => Ok(ApplyStatus::Conflict(format!(
                    "合并目标 {scope}/{keep_key} 冲突，保留待审"
                ))),
            }
        }
        StagingPayload::Conflict { scope, conflict } => Ok(ApplyStatus::Applied(format!(
            "已确认冲突提醒 ({scope}: {} vs {})",
            conflict.key_a, conflict.key_b
        ))),
    }
}

fn payload_signature(payload: &StagingPayload) -> String {
    match payload {
        StagingPayload::Fact { key, scope, .. } => format!("fact:{scope}:{}", key.to_lowercase()),
        StagingPayload::Merge { scope, proposal } => {
            format!("merge:{scope}:{}", proposal.keep_key.to_lowercase())
        }
        StagingPayload::Conflict { scope, conflict } => format!(
            "conflict:{scope}:{}:{}",
            conflict.key_a.to_lowercase(),
            conflict.key_b.to_lowercase()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_enqueue_approve_and_reject_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        let staging = StagingStore::for_workspace(&ws, &data);
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data);

        let added = staging
            .enqueue(vec![
                StagingPayload::Fact {
                    key: "test-cmd".into(),
                    content: "用 cargo nextest 跑并行单测".into(),
                    layer: "procedural".into(),
                    scope: MemoryScope::Project,
                    keywords: vec!["测试命令".into(), "nextest".into()],
                    topic: None,
                    confidence: 0.9,
                    source_session: Some("s1".into()),
                    source_turn: Some("t1".into()),
                },
                StagingPayload::Fact {
                    key: "drop-me".into(),
                    content: "误抽条目".into(),
                    layer: "episodic".into(),
                    scope: MemoryScope::Project,
                    keywords: vec![],
                    topic: None,
                    confidence: 0.5,
                    source_session: None,
                    source_turn: None,
                },
            ])
            .unwrap();
        assert_eq!(added, 2);

        let items = staging.list().unwrap();
        assert_eq!(items.len(), 2);
        let approve_id = items[0].id.clone();
        let reject_id = items[1].id.clone();

        let rej = staging.reject(&[reject_id], false).unwrap();
        assert_eq!(rej.rejected, 1);
        assert_eq!(rej.remaining, 1);

        let app = staging
            .approve(&[approve_id], false, &bridge, "default", true)
            .unwrap();
        assert_eq!(app.approved, 1);
        assert_eq!(app.remaining, 0);

        let entries = bridge
            .list_entries(MemoryScope::Project, "default")
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "test-cmd");
        assert!(entries[0].value.contains("关键词: 测试命令, nextest"));
    }
}
