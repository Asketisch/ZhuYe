//! `memory-curator` 进程内 `RuntimePlugin` —— 记忆租约并发锁、访问热度统计与自动巩固策展。
//!
//! 1. 通过 [`PromptSectionContributor`]（[`SectionPlacement::DynamicReminder`]）输出最近记忆策展与
//!    活跃条目读命中摘要；
//! 2. `memory_curator_stats`：读取 [`MemoryEditor::entry_stats`]，返回来源 `(session_id, turn_id)` 与
//!    `read_count` / `last_read_at`；
//! 3. `memory_consolidate`：先经 [`try_acquire_claim_lease`] 获取进程内排他租约后再执行确定性巩固去重。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use zhuye_memory::lifecycle::consolidate::try_acquire_claim_lease;
use zhuye_memory::storage::editor::MemoryEditor;
use zhuye_memory::{MemoryScope, bootstrap_stack};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin,
};
use zhuye_prompt::{PromptSectionContributor, SectionPlacement};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

fn parse_scope(raw: Option<&str>) -> MemoryScope {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("user") | Some("global") => MemoryScope::User,
        _ => MemoryScope::Project,
    }
}

fn default_editor_for_workspace(workspace: &std::path::Path) -> Arc<dyn MemoryEditor> {
    let data_dir = zhuye_config::data_path_or_relative(&[]);
    let stack = bootstrap_stack(workspace, &data_dir);
    if let Some(sqlite) = stack.sqlite {
        sqlite
    } else {
        stack.file
    }
}

struct MemoryCuratorReminder {
    summary: Arc<RwLock<Option<String>>>,
}

impl PromptSectionContributor for MemoryCuratorReminder {
    fn section_id(&self) -> &str {
        "memory_curator_telemetry"
    }

    fn placement(&self) -> SectionPlacement {
        SectionPlacement::DynamicReminder
    }

    fn render_section(&self, _workspace: &std::path::Path, _model_spec: &str) -> Option<String> {
        self.summary.read().clone()
    }
}

struct MemoryCuratorStatsTool {
    editor: Option<Arc<dyn MemoryEditor>>,
    agent_type: String,
    summary_slot: Arc<RwLock<Option<String>>>,
}

#[async_trait]
impl Tool for MemoryCuratorStatsTool {
    fn name(&self) -> &str {
        "memory_curator_stats"
    }

    fn description(&self) -> &str {
        "查询记忆条目的来源溯源（source_session/source_turn）与检索命中热度统计（read_count/last_read_at）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["project", "user"] }
            },
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let scope = parse_scope(args.get("scope").and_then(serde_json::Value::as_str));
        let ws = ctx.workspace_path();
        let editor = self
            .editor
            .clone()
            .unwrap_or_else(|| default_editor_for_workspace(&ws));
        let stats = editor
            .entry_stats(scope, &self.agent_type)
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        let total_reads: u64 = stats.iter().map(|s| s.read_count).sum();
        if stats.is_empty() {
            *self.summary_slot.write() = None;
        } else {
            *self.summary_slot.write() = Some(format!(
                "[MemoryCurator] scope={} entries={} total_reads={}",
                scope,
                stats.len(),
                total_reads
            ));
        }

        let meta = serde_json::json!({
            "scope": scope.to_string(),
            "count": stats.len(),
            "total_reads": total_reads,
            "entries": stats,
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

struct MemoryConsolidateTool {
    editor: Option<Arc<dyn MemoryEditor>>,
    agent_type: String,
    scope_root: Option<PathBuf>,
    summary_slot: Arc<RwLock<Option<String>>>,
}

#[async_trait]
impl Tool for MemoryConsolidateTool {
    fn name(&self) -> &str {
        "memory_consolidate"
    }

    fn description(&self) -> &str {
        "先申请排他整理租约（ClaimLeaseGuard），再对记忆条目执行确定性去重、合并与统计刷新。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["project", "user"] }
            },
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let scope = parse_scope(args.get("scope").and_then(serde_json::Value::as_str));
        let ws = ctx.workspace_path();
        let root_str = self
            .scope_root
            .as_ref()
            .unwrap_or(&ws)
            .display()
            .to_string();
        let holder = ctx.session_id.to_string();
        let _lease = try_acquire_claim_lease(scope, &self.agent_type, &root_str, &holder)
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        let editor = self
            .editor
            .clone()
            .unwrap_or_else(|| default_editor_for_workspace(&ws));
        let stats = editor
            .consolidate_entries(scope, &self.agent_type)
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        let meta = match stats {
            Some(ref s) => {
                *self.summary_slot.write() = Some(format!(
                    "[MemoryCurator] consolidated scope={} before={} after={} empty_dropped={}",
                    scope, s.sections_before, s.sections_after, s.dropped_empty
                ));
                serde_json::json!({
                    "consolidated": true,
                    "sections_before": s.sections_before,
                    "sections_after": s.sections_after,
                    "merged": s.merged,
                    "dropped_empty": s.dropped_empty,
                })
            }
            None => serde_json::json!({"consolidated": false, "reason": "no_entries"}),
        };
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

/// `memory-curator` 进程内默认开启插件。
pub struct MemoryCuratorPlugin {
    editor: Option<Arc<dyn MemoryEditor>>,
    agent_type: String,
    scope_root: Option<PathBuf>,
    summary_slot: Arc<RwLock<Option<String>>>,
}

impl Default for MemoryCuratorPlugin {
    fn default() -> Self {
        Self::new(None, "default".to_string(), None)
    }
}

impl MemoryCuratorPlugin {
    pub fn new(
        editor: Option<Arc<dyn MemoryEditor>>,
        agent_type: impl Into<String>,
        scope_root: Option<PathBuf>,
    ) -> Self {
        Self {
            editor,
            agent_type: agent_type.into(),
            scope_root,
            summary_slot: Arc::new(RwLock::new(None)),
        }
    }
}

#[async_trait]
impl RuntimePlugin for MemoryCuratorPlugin {
    fn name(&self) -> &str {
        "memory-curator"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "memory-curator-panel".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "记忆策展与遥测".into(),
                description: Some("查看记忆条目溯源热度与并发租约整理统计".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let initial_editor = self
            .editor
            .clone()
            .unwrap_or_else(|| default_editor_for_workspace(&ctx.workspace));
        if let Ok(entries) = initial_editor.entry_stats(MemoryScope::Project, &self.agent_type)
            && !entries.is_empty()
        {
            let reads: u64 = entries.iter().map(|e| e.read_count).sum();
            *self.summary_slot.write() = Some(format!(
                "[MemoryCurator] project_entries={} total_reads={}",
                entries.len(),
                reads
            ));
        }
        Ok(PluginContributions {
            prompt_sections: vec![Arc::new(MemoryCuratorReminder {
                summary: Arc::clone(&self.summary_slot),
            })],
            tools: vec![
                (
                    PluginToolTrust::Builtin,
                    Arc::new(MemoryCuratorStatsTool {
                        editor: self.editor.clone(),
                        agent_type: self.agent_type.clone(),
                        summary_slot: Arc::clone(&self.summary_slot),
                    }),
                ),
                (
                    PluginToolTrust::Builtin,
                    Arc::new(MemoryConsolidateTool {
                        editor: self.editor.clone(),
                        agent_type: self.agent_type.clone(),
                        scope_root: self.scope_root.clone(),
                        summary_slot: Arc::clone(&self.summary_slot),
                    }),
                ),
            ],
            ..Default::default()
        })
    }
}

/// 校验证明一次后台记忆复盘批次未发生文字体系幻觉。
///
/// 修复原因/依据：若某条新增/修改记忆混入来源对话从未出现过的大段陌生文字体系，
/// 必须整体拒收本批次并同步跳过 `forget` / `archive`，避免丢失真实替代内容却误删旧记忆。
pub fn guard_memory_review_batch(
    candidate_texts: &[&str],
    source_context: &str,
) -> Result<(), String> {
    for text in candidate_texts {
        if let Some(fam) = zhuye_skills::detect_unexpected_script_drift(text, source_context) {
            return Err(format!(
                "检测到记忆复盘文字体系异常漂移（{}），已跳过本批写入及删除/归档操作",
                fam.as_str()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_memory::{EntryWriteOptions, FileMemoryStore};

    #[tokio::test]
    async fn stats_and_consolidate_track_provenance_and_hold_lease() {
        let dir = tempfile::tempdir().unwrap();
        let file = Arc::new(FileMemoryStore::with_user_data_dir(
            dir.path().to_path_buf(),
            dir.path().join("home"),
        ));
        file.write_entry_with_provenance(
            MemoryScope::Project,
            "agent",
            "arch",
            "fact one",
            &EntryWriteOptions::default(),
            Some("sess-curator"),
            Some("turn-7"),
        )
        .unwrap();

        let summary_slot = Arc::new(RwLock::new(None));
        let stats_tool = MemoryCuratorStatsTool {
            editor: Some(file.clone()),
            agent_type: "agent".into(),
            summary_slot: Arc::clone(&summary_slot),
        };
        let out = stats_tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"scope": "project"}),
            )
            .await
            .unwrap();
        assert_eq!(out.metadata["count"], serde_json::json!(1));
        assert_eq!(
            out.metadata["entries"][0]["source_session"],
            serde_json::json!("sess-curator")
        );
        assert!(summary_slot.read().is_some());

        // 租约互斥验证：外部先持有时 memory_consolidate 必须报 ClaimBusy 失败。
        let _guard = try_acquire_claim_lease(
            MemoryScope::Project,
            "agent",
            &dir.path().display().to_string(),
            "other-holder",
        )
        .unwrap();
        let cons_tool = MemoryConsolidateTool {
            editor: Some(file),
            agent_type: "agent".into(),
            scope_root: Some(dir.path().to_path_buf()),
            summary_slot,
        };
        assert!(
            cons_tool
                .execute(
                    ToolContext::default(),
                    serde_json::json!({"scope": "project"})
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn memory_review_guard_blocks_batch_on_script_drift() {
        assert!(guard_memory_review_batch(&["更新 Cargo 依赖"], "修复 Rust 工作区构建").is_ok());
        assert!(
            guard_memory_review_batch(
                &["Приветмиртестированиезависимостей"],
                "修复 Rust 工作区构建"
            )
            .is_err()
        );
    }
}
