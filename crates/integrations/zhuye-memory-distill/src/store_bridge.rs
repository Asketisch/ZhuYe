//! 对接 `zhuye-memory` 权威记忆存储（File 与 SQLite 双后端统一桥接）。
//!
//! 关键安全契约：
//! 1. 遵循 `zhuye-memory` 扁平 re-export 与写侧唯一权威链；
//! 2. `Auto` 自动沉淀写入 SQLite 时显式构造 `MemoryChange` 且 `revive = false`，
//!    **严禁越过墓碑复活用户曾删除的条目**；
//! 3. `Staging -> Approve` 用户确认写入时走 `MemoryEditor::write_entry_with_provenance`
//!    （允许用户显式重建）；
//! 4. 语义整理删除与写回在 `try_acquire_claim_lease` 排他租约保护下执行。

use std::path::Path;
use std::sync::Arc;

use zhuye_memory::{
    ChangeAction, ClaimLeaseGuard, EntryKind, EntryWriteOptions, MemoryChange, MemoryEditor,
    MemoryEntry, MemoryError, MemoryScope, MemoryStack, SqliteMemoryStore, bootstrap_stack,
    try_acquire_claim_lease, validate_topic_name,
};

use crate::DistillError;
use crate::config::resolve_user_data_dir;

/// 写入权威记忆库时的来源通道授权级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAuthority {
    /// 后台自动沉淀：绝不复活 SQLite 墓碑，遇并发修改或墓碑跳过而非强行覆盖。
    AutoDistill,
    /// 用户人工审批通过（`/memory-review` / `memory_distill_review`）：允许创建或显式重建。
    UserApproved,
}

/// 写入结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreWriteOutcome {
    /// 已新增或更新条目。
    Written { updated: bool },
    /// 命中用户已删除的墓碑，自动写入已跳过。
    SkippedTombstoned,
    /// 与期望快照冲突（外部/另一并发会话已改动该条目）。
    Conflict,
}

/// 记忆后端句柄包装（统一 `FileMemoryStore` 与可选 `SqliteMemoryStore`）。
pub struct MemoryStoreBridge {
    stack: MemoryStack,
    editor: Arc<dyn MemoryEditor>,
    workspace: std::path::PathBuf,
}

impl MemoryStoreBridge {
    /// 为指定工作区打开当前生效的记忆后端（自动跟随 `ZHUYE_MEMORY_BACKEND`）。
    pub fn open(workspace: &Path) -> Self {
        let user_data_dir = resolve_user_data_dir();
        Self::open_with_data_dir(workspace, &user_data_dir)
    }

    /// 显式指定用户数据目录打开记忆后端（供测试沙箱隔离）。
    pub fn open_with_data_dir(workspace: &Path, user_data_dir: &Path) -> Self {
        let stack = bootstrap_stack(workspace, user_data_dir);
        let editor = stack.editor();
        Self {
            stack,
            editor,
            workspace: workspace.to_path_buf(),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self.stack.sqlite {
            Some(_) => "sqlite",
            None => "markdown",
        }
    }

    /// 列出指定 `(scope, agent_type)` 下的全部活跃条目。
    pub fn list_entries(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Vec<MemoryEntry>, DistillError> {
        self.editor
            .list_entries(scope, agent_type)
            .map_err(|e| DistillError::Memory(e.to_string()))
    }

    /// 写入或更新一条记忆条目，附带来源 `(session_id, turn_id)` 与授权语义。
    #[allow(clippy::too_many_arguments)]
    pub fn write_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        expected_value: Option<&str>,
        authority: WriteAuthority,
        source_session: Option<&str>,
        source_turn: Option<&str>,
        reason: Option<&str>,
    ) -> Result<StoreWriteOutcome, DistillError> {
        if let (WriteAuthority::AutoDistill, Some(sqlite)) = (authority, &self.stack.sqlite) {
            return self.write_sqlite_auto(
                sqlite,
                scope,
                agent_type,
                key,
                value,
                expected_value,
                source_session,
                source_turn,
                reason,
            );
        }

        let existing = self
            .editor
            .list_entries(scope, agent_type)
            .map_err(|e| DistillError::Memory(e.to_string()))?
            .into_iter()
            .any(|e| e.key == key);
        let opts = EntryWriteOptions {
            replace_document: false,
            create_only: false,
            expected_value: expected_value.map(str::to_string),
        };
        match self.editor.write_entry_with_provenance(
            scope,
            agent_type,
            key,
            value,
            &opts,
            source_session,
            source_turn,
        ) {
            Ok(()) => Ok(StoreWriteOutcome::Written { updated: existing }),
            Err(MemoryError::DocumentChanged | MemoryError::RevisionConflict { .. }) => {
                Ok(StoreWriteOutcome::Conflict)
            }
            Err(MemoryError::Tombstoned { .. }) => Ok(StoreWriteOutcome::SkippedTombstoned),
            Err(e) => Err(DistillError::Memory(e.to_string())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_sqlite_auto(
        &self,
        sqlite: &SqliteMemoryStore,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        expected_value: Option<&str>,
        source_session: Option<&str>,
        source_turn: Option<&str>,
        reason: Option<&str>,
    ) -> Result<StoreWriteOutcome, DistillError> {
        let rev = sqlite
            .current_revision(scope, agent_type)
            .map_err(|e| DistillError::Memory(e.to_string()))?;
        let active = sqlite
            .active_entries(scope, agent_type)
            .map_err(|e| DistillError::Memory(e.to_string()))?;
        let cur = active.iter().find(|e| e.key == key);
        if let Some(exp) = expected_value
            && cur.is_none_or(|e| e.value != exp)
        {
            return Ok(StoreWriteOutcome::Conflict);
        }
        let mut ch = MemoryChange::add(key, value, "memory-distill:auto")
            .with_provenance(source_session, source_turn);
        ch.kind = EntryKind::Fact;
        ch.reason = reason.map(str::to_string);
        // 修复原因/依据：后台自动沉淀必须置 revive=false，禁止复活用户主动删除过的墓碑条目。
        ch.revive = false;
        let updated = cur.is_some();
        if updated {
            ch.action = ChangeAction::Update;
        }
        match sqlite.apply_changes(scope, agent_type, std::slice::from_ref(&ch), Some(rev)) {
            Ok(report) => {
                let first = report.outcomes.first();
                if first.is_some_and(|o| !o.applied) {
                    if first
                        .and_then(|o| o.skipped_reason.as_deref())
                        .is_some_and(|r| r.contains("tombstone"))
                    {
                        return Ok(StoreWriteOutcome::SkippedTombstoned);
                    }
                    return Ok(StoreWriteOutcome::Conflict);
                }
                Ok(StoreWriteOutcome::Written { updated })
            }
            Err(MemoryError::RevisionConflict { .. } | MemoryError::DocumentChanged) => {
                Ok(StoreWriteOutcome::Conflict)
            }
            Err(MemoryError::Tombstoned { .. }) => Ok(StoreWriteOutcome::SkippedTombstoned),
            Err(e) => Err(DistillError::Memory(e.to_string())),
        }
    }

    /// 将长专题详情写入或增量更新到 `topics/<topic>.md`（原子写，保留同专题下的其他小节）。
    pub fn upsert_topic_section(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        topic: &str,
        section_key: &str,
        section_body: &str,
    ) -> Result<(), DistillError> {
        validate_topic_name(topic).map_err(|e| DistillError::Memory(e.to_string()))?;
        let existing = self
            .stack
            .file
            .load_topic(scope, agent_type, topic)
            .map_err(|e| DistillError::Memory(e.to_string()))?;
        let mut sections = zhuye_memory::split_sections(scope, &existing);
        let mut updated = false;
        for sec in &mut sections {
            if sec.title == section_key {
                sec.body = section_body.trim().to_string();
                updated = true;
                break;
            }
        }
        let mut rendered = String::new();
        for sec in &sections {
            if sec.title.is_empty() && sec.body.trim().is_empty() {
                continue;
            }
            if !sec.title.is_empty() {
                rendered.push_str(&format!("## {}\n", sec.title));
            }
            if !sec.body.trim().is_empty() {
                rendered.push_str(sec.body.trim());
                rendered.push('\n');
            }
            rendered.push('\n');
        }
        if !updated {
            rendered.push_str(&format!("## {section_key}\n{}\n", section_body.trim()));
        }
        self.stack
            .file
            .save_topic(scope, agent_type, topic, rendered.trim_start())
            .map_err(|e| DistillError::Memory(e.to_string()))
    }

    /// 申请进程内排他整理租约，防止与 `memory-curator` 或并行工具写入冲突。
    pub fn acquire_claim_lease(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        holder: &str,
    ) -> Result<ClaimLeaseGuard, DistillError> {
        let root_str = match scope {
            MemoryScope::Project => self.workspace.display().to_string(),
            MemoryScope::User => resolve_user_data_dir().display().to_string(),
            MemoryScope::Session => "session".to_string(),
        };
        try_acquire_claim_lease(scope, agent_type, &root_str, holder)
            .map_err(|e| DistillError::Memory(e.to_string()))
    }

    /// 删除指定条目（用于语义合并后移除冗余旧键）。
    pub fn delete_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
    ) -> Result<(), DistillError> {
        self.editor
            .delete_entry(scope, agent_type, key, &EntryWriteOptions::default())
            .map_err(|e| DistillError::Memory(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_auto_write_respects_tombstone_while_user_approved_revives() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("home");
        let sqlite = SqliteMemoryStore::open(dir.path(), &data_dir);
        let stack = MemoryStack {
            backend: zhuye_memory::MemoryBackend::Sqlite,
            store: Arc::new(SqliteMemoryStore::open(dir.path(), &data_dir)),
            file: Arc::new(zhuye_memory::FileMemoryStore::with_user_data_dir(
                dir.path(),
                &data_dir,
            )),
            sqlite: Some(Arc::new(sqlite)),
        };
        let editor = stack.editor();
        let bridge = MemoryStoreBridge {
            stack,
            editor,
            workspace: dir.path().to_path_buf(),
        };

        // 先写入并删除，留下墓碑。
        bridge
            .write_entry(
                MemoryScope::Project,
                "default",
                "deleted-key",
                "old",
                None,
                WriteAuthority::UserApproved,
                None,
                None,
                None,
            )
            .unwrap();
        bridge
            .delete_entry(MemoryScope::Project, "default", "deleted-key")
            .unwrap();

        // 自动沉淀不能复活墓碑。
        let auto_res = bridge
            .write_entry(
                MemoryScope::Project,
                "default",
                "deleted-key",
                "new auto",
                None,
                WriteAuthority::AutoDistill,
                Some("s1"),
                Some("t1"),
                Some("distill"),
            )
            .unwrap();
        assert_eq!(auto_res, StoreWriteOutcome::SkippedTombstoned);

        // 用户人工审批可以显式重建。
        let approved_res = bridge
            .write_entry(
                MemoryScope::Project,
                "default",
                "deleted-key",
                "approved new",
                None,
                WriteAuthority::UserApproved,
                Some("s1"),
                Some("t1"),
                None,
            )
            .unwrap();
        assert_eq!(approved_res, StoreWriteOutcome::Written { updated: false });
    }
}
