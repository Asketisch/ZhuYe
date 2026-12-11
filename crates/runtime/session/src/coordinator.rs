//! 共享 Coordinator 模式装配与热重载入口。

use std::path::Path;
use std::sync::Arc;

use zhuye_config::{CoordinatorSection, ZhuyeConfig};
use zhuye_core::AgentConfig;
use zhuye_core::config::M4Deps;
use zhuye_subagent::SubAgentFactory;
use zhuye_task::coordinator::{CoordinatorConfig, build_scratchpad_path, ensure_scratchpad};
use zhuye_tools::{ToolRegistry, ToolSource, WorktreeCoordinator, git_root};

/// 根据 `[coordinator]` 配置启用或关闭 coordinator 模式（启动与热重载共用）。
pub fn apply_coordinator_from_config(
    cfg: &ZhuyeConfig,
    workspace: &Path,
    m4: Option<&M4Deps>,
    factory: &SubAgentFactory,
    tools: &ToolRegistry,
) {
    let default_section = CoordinatorSection::default();
    let section = cfg.coordinator.as_ref().unwrap_or(&default_section);
    let coord_cfg = CoordinatorConfig::from_env_or_config(section);

    if let Some(m4) = m4 {
        let mut pb = m4.prompt_builder.lock();
        if coord_cfg.enabled {
            pb.upsert_section("Coordinator", coord_cfg.system_prompt.clone());
        } else {
            pb.remove_section("Coordinator");
        }
    }

    if coord_cfg.enabled {
        let thread_id = factory.parent_session_id();
        ensure_scratchpad(&coord_cfg, workspace, &thread_id.to_string());
        let scratchpad = build_scratchpad_path(workspace, &thread_id.to_string());
        let footer = coordinator_footer(&coord_cfg.system_prompt);
        // 修复原因/依据:根目录探测失败也是隔离失败;先登记错误,禁止 worker
        // 派发退回共享目录,coordinator 仍可在本轮向宿主报告具体原因。
        match git_root(workspace) {
            Ok(root) => {
                let coord = Arc::new(WorktreeCoordinator::new(root));
                factory.set_worktree_coordinator(Some(coord));
                tracing::info!("coordinator worktree 隔离已启用");
            }
            Err(e) => {
                factory.set_worktree_isolation_error(format!(
                    "无法确定工作区 {} 的 Git 根目录: {e}",
                    workspace.display()
                ));
                tracing::warn!(
                    error = %e,
                    "coordinator worktree 无法初始化,将拒绝派发 worker"
                );
            }
        }
        factory.set_coordinator_mode(true, Some(footer));
        let scratchpad = Arc::new(scratchpad);
        tools.register_with_source(
            ToolSource::Builtin,
            Arc::new(zhuye_task::tools::WriteNoteTool::new(scratchpad.clone())),
        );
        tools.register_with_source(
            ToolSource::Builtin,
            Arc::new(zhuye_task::tools::ReadNotesTool::new(scratchpad)),
        );
        tracing::info!(
            scratchpad = %build_scratchpad_path(workspace, &thread_id.to_string()).display(),
            max_workers = coord_cfg.max_workers,
            "coordinator mode active"
        );
    } else {
        factory.set_coordinator_mode(false, None);
        factory.set_worktree_coordinator(None);
        tools.unregister("WriteNote");
        tools.unregister("ReadNotes");
        tracing::info!("coordinator mode disabled");
    }
}

/// 异步插件子代理工厂的统一接线（注入父配置、rollout 根目录与 coordinator 策略）。
pub fn configure_plugin_subagents(
    factory: &SubAgentFactory,
    tools: &ToolRegistry,
    parent: &AgentConfig,
    app_cfg: &ZhuyeConfig,
    rollout_base: Option<&Path>,
) {
    // 修复原因:插件子代理此前回落到默认策略,会绕过父会话的严格工具记录。
    factory.set_parent_config(parent.clone());
    if parent.m4.as_ref().is_some_and(|m4| m4.recorder.is_some()) {
        factory.set_rollout_base(
            rollout_base.map_or_else(zhuye_rollout::path::default_base, Path::to_path_buf),
        );
    }
    let workspace = parent.current_workspace();
    apply_coordinator_from_config(app_cfg, &workspace, parent.m4.as_ref(), factory, tools);
}

/// 取 coordinator system_prompt 末尾至多 200 个**字符**作为 footer（按 char 边界安全截取）。
pub(crate) fn coordinator_footer(prompt: &str) -> String {
    prompt
        .chars()
        .rev()
        .take(200)
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_footer_handles_multibyte_without_panic() {
        let prompt: String = "中".repeat(300);
        let footer = coordinator_footer(&prompt);
        assert_eq!(footer.chars().count(), 200);
        assert!(footer.chars().all(|c| c == '中'));
    }

    #[test]
    fn coordinator_footer_short_prompt_returned_verbatim() {
        let prompt = "你好,这是一个很短的 coordinator prompt。";
        let footer = coordinator_footer(prompt);
        assert_eq!(footer, prompt);
    }

    #[test]
    fn coordinator_footer_preserves_order() {
        let mut prompt = String::new();
        for i in 0..250u8 {
            prompt.push((b'a' + (i % 26)) as char);
            prompt.push(char::from_digit((i / 26) as u32, 10).unwrap_or('0'));
        }
        let footer = coordinator_footer(&prompt);
        assert!(footer.chars().count() == 200);
        assert!(
            prompt.ends_with(&footer),
            "footer must be an ordered suffix of the prompt"
        );
    }
}
