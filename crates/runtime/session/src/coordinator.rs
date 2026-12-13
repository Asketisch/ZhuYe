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

/// 在 M4 之上构建共享 M5 子代理层（供 `exec` 与 `ZhuyeBuilder` 共用）：
/// 创建 `SubAgentFactory` 并按 `TOML [[subagents]] > .zhuye/subagents > ~/.zhuye/subagents > explorer`
/// 优先级合并后注册全部 `call_<role>` 工具到 `ToolRegistry` 与 `m4.skills` 常驻工具集。
#[allow(clippy::too_many_arguments)]
pub fn bootstrap_m5(
    workspace: &Path,
    agent_name: &str,
    model: &str,
    registry: &zhuye_llm::SharedModelRegistry,
    tools: &Arc<ToolRegistry>,
    thread_id: zhuye_protocol::ThreadId,
    parent_recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    rollout_base: Option<&Path>,
    m4: &M4Deps,
    initial_cfg: &ZhuyeConfig,
    cancel: tokio_util::sync::CancellationToken,
) -> Arc<SubAgentFactory> {
    let child_registry: Option<zhuye_llm::SharedModelRegistry> =
        initial_cfg.to_child_registry().map(Arc::new);
    let factory = Arc::new(SubAgentFactory::new(
        thread_id,
        model.to_string(),
        Arc::clone(registry),
        child_registry,
        Arc::clone(tools),
        cancel,
        parent_recorder,
    ));
    if let Some(base) = rollout_base {
        factory.set_rollout_base(base.to_path_buf());
    }
    factory.set_workspace(workspace.to_path_buf());
    factory.set_subagent_registry(m4.subagent_registry.clone());
    factory.set_parent_skills(m4.skills.clone());

    let ws_subagents = workspace.join(".zhuye").join("subagents");
    let home_subagents = zhuye_config::data_path_or_relative(&["subagents"]);
    let home_md = zhuye_subagent::load_subagents_dir(&home_subagents).unwrap_or_default();
    let ws_md = zhuye_subagent::load_subagents_dir(&ws_subagents).unwrap_or_default();
    let toml_specs = initial_cfg.subagents.clone();
    let mut configs = zhuye_subagent::merge_by_priority(vec![home_md, ws_md, toml_specs]);

    if configs.is_empty() {
        configs.push(zhuye_config::SubagentSpecConfig {
            name: "Explorer".into(),
            role: "explorer".into(),
            model: None,
            system_prompt: String::new(),
            allowed_tools: vec!["bash".into(), "read".into(), "grep".into(), "glob".into()],
            allowed_skills: vec![],
            max_turns: None,
        });
    }

    let call_tool_names: Vec<String> = configs
        .iter()
        .map(|sc| format!("call_{}", sc.role))
        .collect();

    for sc in configs {
        let spec = zhuye_subagent::SubAgentSpec {
            name: sc.name,
            role: sc.role.clone(),
            model: sc.model,
            system_prompt: sc.system_prompt,
            allowed_tools: sc.allowed_tools,
            data_transfer: Default::default(),
            max_turns: sc.max_turns,
            allowed_skills: sc.allowed_skills,
        };
        let role = sc.role;
        let tool: Arc<dyn zhuye_tools::Tool> =
            Arc::new(zhuye_subagent::CallSubAgentTool::new(factory.clone(), spec));
        tools.register_runtime_tool(tool);
        tracing::debug!(role = %role, "registered subagent spec");
    }

    m4.skills.add_always_on_tools(call_tool_names);
    let _ = agent_name;
    factory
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
