//! 回合级工作区变更交付物事件载荷（`EventMsg::WorkspaceChanges`）。

use serde::{Deserialize, Serialize};

use crate::item::TurnId;

/// 单个变更文件的工作区状态分类。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceChangeKind {
    /// 新增文件。
    Added,
    /// 修改已有文件。
    Modified,
    /// 删除文件。
    Deleted,
    /// 重命名或移动文件。
    Renamed,
}

/// 单个变更文件的交付物摘要。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceChangeFile {
    /// 相对工作区根目录的路径（统一使用 `/` 分隔）。
    pub path: String,
    /// 变更类型。
    pub kind: WorkspaceChangeKind,
    /// 本回合新增行数。
    #[serde(default)]
    pub added_lines: u32,
    /// 本回合删除行数。
    #[serde(default)]
    pub deleted_lines: u32,
    /// 是否由模型通过 `present` 工具显式声明为核心交付物。
    #[serde(default)]
    pub presented: bool,
    /// 可选统一 diff 片段预览（仅在非巨型文件且启用预览时附带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

/// 回合收尾时聚合的工作区变更交付物事件（`type = "workspace_changes"`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceChangesEvent {
    /// 产出本次变更的回合 ID。
    pub turn_id: TurnId,
    /// 所属工作区根路径字符串。
    pub workspace: String,
    /// 本回合新增/修改/删除的文件摘要列表。
    #[serde(default)]
    pub files: Vec<WorkspaceChangeFile>,
    /// 汇总新增行数。
    #[serde(default)]
    pub total_added: u32,
    /// 汇总删除行数。
    #[serde(default)]
    pub total_deleted: u32,
    /// 通过 `present` 显式声明的交付物相对路径清单。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presented_files: Vec<String>,
}
