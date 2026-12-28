//! `skill-curator` 进程内 `RuntimePlugin` —— 候选技能隔离区 staging 与人工审批晋升。
//!
//! 严格维持工作区 `.zhuye/skills-candidates/` 与正式生效目录 `.zhuye/skills/` 的物理隔离：
//! 1. `skill_candidate_stage`：写入隔离区并执行密钥/路径穿越/供应链安全扫描，绝不自动激活；
//! 2. `skill_candidate_list`：列出候选技能及扫描摘要；
//! 3. `skill_candidate_review`：最低 `Prompt` 审批门限，经用户批准后才原子晋升到 `skills/` 或拒绝归档。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_skills::SkillsCatalog;
use zhuye_skills::candidates::{
    list_candidates, promote_candidate, reject_candidate, stage_candidate,
};
use zhuye_tools::{Tool, ToolContext};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

fn resolve_dirs(ctx: &ToolContext, override_candidates: Option<&PathBuf>) -> (PathBuf, PathBuf) {
    let ws = ctx.workspace_path();
    let cand = override_candidates
        .cloned()
        .unwrap_or_else(|| ws.join(".zhuye").join("skills-candidates"));
    let active = ws.join(".zhuye").join("skills");
    (cand, active)
}

struct SkillCandidateListTool {
    override_candidates: Option<PathBuf>,
}

#[async_trait]
impl Tool for SkillCandidateListTool {
    fn name(&self) -> &str {
        "skill_candidate_list"
    }

    fn description(&self) -> &str {
        "列出工作区隔离候选区 skills-candidates 中的待审核或已审核技能列表。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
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
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let (cand_dir, _) = resolve_dirs(&ctx, self.override_candidates.as_ref());
        let list = list_candidates(&cand_dir).map_err(|e| ToolError::Execution(e.to_string()))?;
        let text = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into());
        Ok(ToolOutput {
            content: vec![ContentBlock::text(text)],
            is_error: false,
            metadata: serde_json::json!({"count": list.len(), "candidates_dir": cand_dir.display().to_string()}),
            elapsed_ms: 0,
        })
    }
}

struct SkillCandidateStageTool {
    override_candidates: Option<PathBuf>,
}

#[async_trait]
impl Tool for SkillCandidateStageTool {
    fn name(&self) -> &str {
        "skill_candidate_stage"
    }

    fn description(&self) -> &str {
        "将新技能暂存到隔离的 skills-candidates 目录并执行供应链与密钥安全扫描（不会激活进入工具集）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "候选技能目录名（与 SKILL.md frontmatter name 一致）。" },
                "skill_md": { "type": "string", "description": "完整的 SKILL.md 内容（含 YAML frontmatter）。" },
                "source": { "type": "string", "description": "可选来源标签，默认 curator-agent。" },
                "source_context": { "type": "string", "description": "可选来源对话摘要，用于拦截文字体系异常漂移幻觉。" }
            },
            "required": ["name", "skill_md"],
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
        let name = args
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 name".into(),
            })?;
        let skill_md = args
            .get("skill_md")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 skill_md".into(),
            })?;
        let source = args
            .get("source")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("curator-agent");
        let (cand_dir, active_dir) = resolve_dirs(&ctx, self.override_candidates.as_ref());
        // 容量前置检查：已激活技能达到上限时提前阻止新增（仅允许更新既有同名技能）。
        let active_entries: Vec<String> = std::fs::read_dir(&active_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let is_update = active_entries.iter().any(|n| n == name);
        zhuye_skills::check_skill_capacity_for_stage(
            active_entries.len(),
            zhuye_skills::DEFAULT_MAX_ACTIVE_SKILLS,
            is_update,
        )
        .map_err(|e| ToolError::Execution(e.to_string()))?;
        if let Some(src_ctx) = args
            .get("source_context")
            .and_then(serde_json::Value::as_str)
            && let Some(fam) = zhuye_skills::detect_unexpected_script_drift(skill_md, src_ctx)
        {
            return Err(ToolError::Execution(format!(
                "检测到文字体系异常漂移（{}），拒绝写入技能候选区",
                fam.as_str()
            )));
        }
        let sid = ctx.session_id.to_string();
        let rec = stage_candidate(&cand_dir, name, skill_md, &[], source, Some(&sid))
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let json = serde_json::to_value(&rec).unwrap_or_default();
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&json).unwrap_or_else(|_| json.to_string()),
            )],
            is_error: false,
            metadata: json,
            elapsed_ms: 0,
        })
    }
}

struct SkillCandidateReviewTool {
    override_candidates: Option<PathBuf>,
    catalog: Arc<SkillsCatalog>,
}

#[async_trait]
impl Tool for SkillCandidateReviewTool {
    fn name(&self) -> &str {
        "skill_candidate_review"
    }

    fn description(&self) -> &str {
        "对隔离区中的候选技能执行批准晋升（promote 到正式 skills 目录）或拒绝（reject）；必须经用户审批。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "action": { "type": "string", "enum": ["promote", "reject"] },
                "reason": { "type": "string", "description": "reject 时的可选拒绝原因。" }
            },
            "required": ["name", "action"],
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        // 晋升/激活技能必须过显式用户审批门限。
        PermissionMode::Prompt
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let name = args
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 name".into(),
            })?;
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 action".into(),
            })?;
        let reason = args.get("reason").and_then(serde_json::Value::as_str);
        let (cand_dir, active_dir) = resolve_dirs(&ctx, self.override_candidates.as_ref());

        match action {
            "promote" => {
                let lock_path = ctx.workspace_path().join(".zhuye").join("skills.lock");
                let promoted_dir =
                    promote_candidate(&cand_dir, &active_dir, name, Some(&lock_path))
                        .map_err(|e| ToolError::Execution(e.to_string()))?;
                // 即时将新晋升技能装载进当前会话目录（忽略单目录加载失败以保留写盘结果）。
                let _ = self.catalog.load_dirs(&[active_dir.as_path()]);
                let meta = serde_json::json!({
                    "action": "promote",
                    "name": name,
                    "promoted_dir": promoted_dir.display().to_string(),
                });
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(format!(
                        "候选技能 `{name}` 已通过复核扫描并晋升至 {}",
                        promoted_dir.display()
                    ))],
                    is_error: false,
                    metadata: meta,
                    elapsed_ms: 0,
                })
            }
            "reject" => {
                let rec = reject_candidate(&cand_dir, name, reason)
                    .map_err(|e| ToolError::Execution(e.to_string()))?;
                let meta = serde_json::to_value(&rec).unwrap_or_default();
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(format!("已拒绝候选技能 `{name}`"))],
                    is_error: false,
                    metadata: meta,
                    elapsed_ms: 0,
                })
            }
            other => Err(ToolError::InvalidArgs {
                message: format!("不支持的 action `{other}`（仅支持 promote | reject）"),
            }),
        }
    }
}

/// `skill-curator` 进程内默认开启插件。
#[derive(Default)]
pub struct SkillCuratorPlugin {
    override_candidates: Option<PathBuf>,
}

impl SkillCuratorPlugin {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_candidates_dir(dir: PathBuf) -> Self {
        Self {
            override_candidates: Some(dir),
        }
    }
}

#[async_trait]
impl RuntimePlugin for SkillCuratorPlugin {
    fn name(&self) -> &str {
        "skill-curator"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "skill-candidates-panel".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "技能候选审批区".into(),
                description: Some("隔离暂存候选技能并经安全扫描与人工确认后晋升启用".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let override_candidates = ctx
            .config
            .get("candidates_dir")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.override_candidates.clone());
        let catalog = Arc::clone(&ctx.skills);
        Ok(PluginContributions {
            tools: vec![
                (
                    PluginToolTrust::Builtin,
                    Arc::new(SkillCandidateListTool {
                        override_candidates: override_candidates.clone(),
                    }),
                ),
                (
                    PluginToolTrust::Builtin,
                    Arc::new(SkillCandidateStageTool {
                        override_candidates: override_candidates.clone(),
                    }),
                ),
                (
                    PluginToolTrust::Builtin,
                    Arc::new(SkillCandidateReviewTool {
                        override_candidates,
                        catalog,
                    }),
                ),
            ],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stage_keeps_skills_dir_isolated_until_explicit_promote() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Arc::new(parking_lot::RwLock::new(dir.path().to_path_buf()));
        let ctx = ToolContext {
            workspace: ws,
            ..Default::default()
        };
        let stage = SkillCandidateStageTool {
            override_candidates: None,
        };
        let catalog = Arc::new(SkillsCatalog::new());
        let review = SkillCandidateReviewTool {
            override_candidates: None,
            catalog: Arc::clone(&catalog),
        };
        assert_eq!(review.required_permission(), PermissionMode::Prompt);

        let skill_md = "---\nname: demo-curator\ndescription: sample skill\n---\nRun diagnostics.";
        stage
            .execute(
                ctx.clone(),
                serde_json::json!({"name": "demo-curator", "skill_md": skill_md}),
            )
            .await
            .unwrap();
        assert!(
            !dir.path()
                .join(".zhuye/skills/demo-curator/SKILL.md")
                .exists(),
            "stage 绝不能写入激活目录"
        );

        review
            .execute(
                ctx,
                serde_json::json!({"name": "demo-curator", "action": "promote"}),
            )
            .await
            .unwrap();
        assert!(
            dir.path()
                .join(".zhuye/skills/demo-curator/SKILL.md")
                .is_file()
        );
        assert!(catalog.get("demo-curator").is_some());
    }
}
