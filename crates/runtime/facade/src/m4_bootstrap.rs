//! 库门面 M4 依赖接线（薄转发至 `zhuye_session::bootstrap_m4`）。
//!
//! 保留本模块导出以维持 `zhuye::m4_bootstrap::*` 的既有公共 API 兼容性；
//! 实际装配逻辑由 [`zhuye_session::bootstrap_m4`] 单源承载，避免与 `exec` 漂移。

use zhuye_core::config::{M4Deps, default_m4_deps};
use zhuye_protocol::ThreadId;

/// 在库门面构造一份完整的 `M4Deps`（委托 [`zhuye_session::bootstrap_m4`]）。
pub fn build_default_m4(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &zhuye_llm::SharedModelRegistry,
    thread_id: ThreadId,
) -> M4Deps {
    build_default_m4_with_prompts(workspace, agent_name, model, registry, thread_id, &[], None)
}

/// [`build_default_m4`] 的扩展版：额外扫描 `extra_prompt_dirs` 下的 `*.md` 模型层，
/// 并支持参数化 `rollout_base`。
pub fn build_default_m4_with_prompts(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &zhuye_llm::SharedModelRegistry,
    thread_id: ThreadId,
    extra_prompt_dirs: &[std::path::PathBuf],
    rollout_base: Option<&std::path::Path>,
) -> M4Deps {
    let cfg = zhuye_config::load_default();
    zhuye_session::bootstrap_m4(zhuye_session::M4BootstrapOptions {
        workspace,
        agent_name,
        model,
        registry,
        thread_id,
        cfg: &cfg,
        extra_prompt_dirs,
        extra_skill_dirs: &[],
        rollout_base,
        rollout_enabled: true,
        toml_trigger_tokens: cfg.compact.trigger_tokens,
        telemetry: None,
        compact_prefix_slot: None,
        tools: None,
        isolate_skills: false,
    })
    .deps
}

/// 在无法走完整 bootstrap（无 LLM provider、纯单测场景）时，返回最小 `M4Deps`。
#[allow(dead_code)]
pub fn build_minimal_m4(agent_name: &str) -> M4Deps {
    default_m4_deps(agent_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use zhuye_protocol::ThreadId;

    #[test]
    fn build_default_m4_attaches_every_required_field() {
        let tmp = TempDir::new().expect("tempdir");
        let registry: zhuye_llm::SharedModelRegistry = Arc::new(zhuye_llm::ModelRegistry::new());
        let m4 = build_default_m4(
            tmp.path(),
            "test-agent",
            "openai/gpt-4o",
            &registry,
            ThreadId::new(),
        );
        assert!(Arc::strong_count(&m4.compactor) >= 1);
        assert_eq!(m4.active_agent_def.name, "test-agent");
        assert!(m4.recorder.is_some(), "默认应挂 JsonlRolloutWriter");
    }

    #[test]
    fn build_minimal_m4_uses_agent_name() {
        let m4 = build_minimal_m4("named-agent");
        assert_eq!(m4.active_agent_def.name, "named-agent");
    }

    #[tokio::test]
    async fn build_default_m4_writes_rollout_to_custom_base() {
        let tmp = TempDir::new().expect("tempdir");
        let registry: zhuye_llm::SharedModelRegistry = Arc::new(zhuye_llm::ModelRegistry::new());
        let rollout_dir = tmp.path().join("custom-sessions");
        let thread_id = ThreadId::new();
        let m4 = build_default_m4_with_prompts(
            tmp.path(),
            "test-agent",
            "openai/gpt-4o",
            &registry,
            thread_id,
            &[],
            Some(&rollout_dir),
        );
        let rec = m4.recorder.expect("默认应挂 recorder");
        rec.record(zhuye_protocol::RolloutRecord::session_meta(
            thread_id,
            "openai/gpt-4o",
        ))
        .await
        .expect("record should succeed");
        let found = find_file_recursive(&rollout_dir, &format!("{thread_id}.jsonl"));
        assert!(
            found.is_some(),
            "rollout 文件应落在自定义 base {} 下",
            rollout_dir.display()
        );
    }

    fn find_file_recursive(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find_file_recursive(&path, name) {
                    return Some(found);
                }
            } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
                return Some(path);
            }
        }
        None
    }
}
