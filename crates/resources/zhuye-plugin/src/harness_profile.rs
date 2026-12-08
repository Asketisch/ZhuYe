//! `harness-profile` 进程内 `RuntimePlugin` —— 运行时 Harness 档位切换（`balanced` / `minimal` / `strict`）。
//!
//! 档位语义：
//! - `balanced`（默认）：与既有标准 Harness 一致，不改核心提示词也不追加额外审批弹窗；
//! - `minimal`：经 [`PromptSectionContributor::overrides_core_prompt`] 注入极简核心提示词替代冗长段落；
//! - `strict`：挂载 `PreToolUse` 钩子，对写文件/执行类高影响工具统一收紧为 `HookDecision::Ask`。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};
use zhuye_prompt::{PromptSectionContributor, SectionPlacement};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

/// 运行时 Harness 档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessProfile {
    /// 默认均衡档：保留既有提示词与权限语义。
    #[default]
    Balanced,
    /// 极简提示词档：替换主系统核心提示词，显著压缩固定 token 占用。
    Minimal,
    /// 严格门控档：所有写/执行类工具调用必须触发确认。
    Strict,
}

impl HarnessProfile {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "balanced" | "default" => Some(Self::Balanced),
            "minimal" | "min" | "compact" => Some(Self::Minimal),
            "strict" | "hardened" => Some(Self::Strict),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Minimal => "minimal",
            Self::Strict => "strict",
        }
    }
}

struct MinimalCorePromptSection;

impl PromptSectionContributor for MinimalCorePromptSection {
    fn section_id(&self) -> &str {
        "harness_profile_minimal_core"
    }

    fn placement(&self) -> SectionPlacement {
        SectionPlacement::FrozenHeader
    }

    fn overrides_core_prompt(&self) -> bool {
        true
    }

    fn render_section(&self, workspace: &std::path::Path, _model_spec: &str) -> Option<String> {
        Some(format!(
            "You are ZhuYe, an accurate coding agent operating in {}. Inspect before editing, \
             keep changes minimal, cite verified observations only, and respect tool permissions.",
            workspace.display()
        ))
    }
}

const STRICT_GUARDED_TOOLS: &[&str] = &[
    "bash",
    "write",
    "edit",
    "multi_edit",
    "apply_patch",
    "delete_file",
    "code_execute",
    "code_run_stored",
    "workflow_run_dag",
    "workflow_resume_dag",
];

struct StrictProfileHook;

#[async_trait]
impl Hook for StrictProfileHook {
    fn name(&self) -> &str {
        "harness_profile_strict_gate"
    }

    fn description(&self) -> &str {
        "harness-profile strict 档：对写入与命令执行类工具统一触发显式审批确认"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::PreToolUse]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        let HookEvent::PreToolUse { tool, ctx, .. } = event else {
            return Ok(HookDecision::Allow);
        };
        if STRICT_GUARDED_TOOLS.contains(&tool.as_str())
            && !matches!(ctx.permission_mode, PermissionMode::Deny)
        {
            return Ok(HookDecision::Ask {
                reason: format!("harness-profile=strict 要求人工确认执行 `{tool}`"),
            });
        }
        Ok(HookDecision::Allow)
    }
}

struct HarnessProfileStatusTool {
    profile: HarnessProfile,
}

#[async_trait]
impl Tool for HarnessProfileStatusTool {
    fn name(&self) -> &str {
        "harness_profile_status"
    }

    fn description(&self) -> &str {
        "查询当前激活的 harness-profile 档位（balanced / minimal / strict）与约束详情。"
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
        _ctx: ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let info = serde_json::json!({
            "profile": self.profile.as_str(),
            "overrides_core_prompt": matches!(self.profile, HarnessProfile::Minimal),
            "strict_tool_gate": matches!(self.profile, HarnessProfile::Strict),
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&info).unwrap_or_else(|_| info.to_string()),
            )],
            is_error: false,
            metadata: info,
            elapsed_ms: 0,
        })
    }
}

/// `harness-profile` 进程内默认开启插件。
#[derive(Default)]
pub struct HarnessProfilePlugin {
    default_profile: HarnessProfile,
}

impl HarnessProfilePlugin {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_profile(default_profile: HarnessProfile) -> Self {
        Self { default_profile }
    }

    fn resolve_profile(&self, config: &serde_json::Value) -> HarnessProfile {
        config
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .and_then(HarnessProfile::parse)
            .unwrap_or(self.default_profile)
    }
}

#[async_trait]
impl RuntimePlugin for HarnessProfilePlugin {
    fn name(&self) -> &str {
        "harness-profile"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "harness-profile-selector".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "Harness 运行模式".into(),
                description: Some(
                    "在 balanced（默认）/ minimal（极简提示）/ strict（严格门控）之间切换".into(),
                ),
                command: Some("harness:profile".into()),
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let profile = self.resolve_profile(&ctx.config);
        let mut contrib = PluginContributions {
            tools: vec![(
                PluginToolTrust::Builtin,
                Arc::new(HarnessProfileStatusTool { profile }),
            )],
            ..Default::default()
        };
        match profile {
            HarnessProfile::Balanced => {}
            HarnessProfile::Minimal => {
                contrib
                    .prompt_sections
                    .push(Arc::new(MinimalCorePromptSection));
            }
            HarnessProfile::Strict => {
                contrib.hooks.push(Arc::new(StrictProfileHook));
            }
        }
        Ok(contrib)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn balanced_minimal_strict_behave_distinctly() {
        assert!(
            !MinimalCorePromptSection
                .render_section(&PathBuf::from("/tmp"), "mock/test")
                .unwrap()
                .is_empty()
        );
        assert!(MinimalCorePromptSection.overrides_core_prompt());

        let strict = StrictProfileHook;
        let ask = strict
            .handle(&HookEvent::PreToolUse {
                tool: "bash".into(),
                args: serde_json::json!({}),
                ctx: zhuye_hooks::HookContext {
                    session_id: zhuye_protocol::ThreadId::new(),
                    turn_id: zhuye_protocol::TurnId::new(),
                    workspace: PathBuf::from("/tmp"),
                    permission_mode: PermissionMode::Auto,
                    approval_policy: None,
                },
            })
            .await
            .unwrap();
        assert!(matches!(ask, HookDecision::Ask { .. }));
    }
}
