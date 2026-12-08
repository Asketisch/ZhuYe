//! 条目编辑端口(v1.11 M5a):`MemoryTool` 等写侧消费方经此 trait
//! 操作条目,**不感知**底层是文件(`FileMemoryStore` 旧路径)还是
//! SQLite 条目版本库(`SqliteMemoryStore` 新路径)—— 所有既有写入
//! 口收敛到同一接口(plan §2:唯一权威写入链)。

use serde::{Deserialize, Serialize};

use crate::edit::{EntryWriteOptions, MemoryEntry};
use crate::lifecycle::consolidate::ConsolidateStats;
use crate::model::{MemoryError, MemoryScope};
use crate::store::FileMemoryStore;

/// 条目级来源溯源与读取命中遥测统计（S3.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntryStats {
    pub scope: MemoryScope,
    pub key: String,
    /// 写入该记忆条目的来源会话 ID（可选）。
    pub source_session: Option<String>,
    /// 写入该记忆条目的来源回合 ID（可选）。
    pub source_turn: Option<String>,
    /// 写入通道来源标记（例如 `"tool"` / `"import"`）。
    pub source: String,
    /// 记录时间（RFC3339 UTC）。
    pub recorded_from: String,
    /// 被检索/注回上下文的累计命中次数。
    pub read_count: u64,
    /// 最近一次被检索命中的时间（RFC3339 UTC）。
    pub last_read_at: Option<String>,
}

/// 条目编辑抽象:列 / 写 / 删 / 整理 / 溯源遥测。
pub trait MemoryEditor: Send + Sync {
    /// 列出当前全部(活跃)条目。
    fn list_entries(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Vec<MemoryEntry>, MemoryError>;

    /// 新增 / 更新条目(语义见各实现的乐观锁与 create_only 约定)。
    fn write_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        opts: &EntryWriteOptions,
    ) -> Result<(), MemoryError>;

    /// 删除条目(旧路径物理移除标题块;新路径软失效 + 墓碑)。
    fn delete_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        opts: &EntryWriteOptions,
    ) -> Result<(), MemoryError>;

    /// 确定性整理(去重 / 合并);无文件可整理时返回 `None`。
    fn consolidate_entries(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Option<ConsolidateStats>, MemoryError>;

    /// 带来源 `(session_id, turn_id)` 溯源的新增/更新入口；默认委托 [`Self::write_entry`]。
    #[allow(clippy::too_many_arguments)]
    fn write_entry_with_provenance(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        opts: &EntryWriteOptions,
        _source_session: Option<&str>,
        _source_turn: Option<&str>,
    ) -> Result<(), MemoryError> {
        self.write_entry(scope, agent_type, key, value, opts)
    }

    /// 列出条目的来源溯源与读命中遥测统计；不支持的后端返回空列表。
    fn entry_stats(
        &self,
        _scope: MemoryScope,
        _agent_type: &str,
    ) -> Result<Vec<MemoryEntryStats>, MemoryError> {
        Ok(Vec::new())
    }
}

impl MemoryEditor for FileMemoryStore {
    fn list_entries(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        FileMemoryStore::list_entries(self, scope, agent_type)
    }

    fn write_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        opts: &EntryWriteOptions,
    ) -> Result<(), MemoryError> {
        FileMemoryStore::add_entry(self, scope, agent_type, key, value, opts)
    }

    fn delete_entry(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        opts: &EntryWriteOptions,
    ) -> Result<(), MemoryError> {
        FileMemoryStore::remove_entry(self, scope, agent_type, key, opts)
    }

    fn consolidate_entries(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Option<ConsolidateStats>, MemoryError> {
        FileMemoryStore::consolidate(self, scope, agent_type)
    }

    fn write_entry_with_provenance(
        &self,
        scope: MemoryScope,
        agent_type: &str,
        key: &str,
        value: &str,
        opts: &EntryWriteOptions,
        source_session: Option<&str>,
        source_turn: Option<&str>,
    ) -> Result<(), MemoryError> {
        FileMemoryStore::add_entry(self, scope, agent_type, key, value, opts)?;
        self.record_entry_provenance(scope, agent_type, key, source_session, source_turn);
        Ok(())
    }

    fn entry_stats(
        &self,
        scope: MemoryScope,
        agent_type: &str,
    ) -> Result<Vec<MemoryEntryStats>, MemoryError> {
        FileMemoryStore::list_entry_stats(self, scope, agent_type)
    }
}
