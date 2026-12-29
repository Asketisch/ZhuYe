//! 共享 `M4Deps` 会话依赖引导（agent 定义、提示词库、skills、memory、notes、compactor、rollout）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use zhuye_agent_def::AgentDefinition;
use zhuye_compact::{Compactor, LlmSummarizer, Summarizer, SummarizerError};
use zhuye_config::ZhuyeConfig;
use zhuye_core::config::{CompactPrefixSlot, M4Deps, compactor_config_with_window};
use zhuye_llm::{ChatMessage, SharedModelRegistry};
use zhuye_memory::MemoryStore;
use zhuye_notes::NoteStore;
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::{RolloutRecorder, ThreadId};
use zhuye_recovery::{ActiveFileRecovery, SubagentRegistry};
use zhuye_rollout::{
    HybridRolloutRecorder, JsonlRolloutWriter, SqliteRolloutStore, path::default_base,
};
use zhuye_skills::SkillsCatalog;
use zhuye_task::coordinator::CoordinatorConfig;
use zhuye_telemetry::TelemetrySink;
use zhuye_tools::{Tool, ToolRegistry};

/// `bootstrap_m4` 的统一参数。
pub struct M4BootstrapOptions<'a> {
    pub workspace: &'a Path,
    pub agent_name: &'a str,
    pub model: &'a str,
    pub registry: &'a SharedModelRegistry,
    pub thread_id: ThreadId,
    pub cfg: &'a ZhuyeConfig,
    pub extra_prompt_dirs: &'a [PathBuf],
    pub extra_skill_dirs: &'a [PathBuf],
    pub rollout_base: Option<&'a Path>,
    pub rollout_enabled: bool,
    pub toml_trigger_tokens: Option<u32>,
    pub telemetry: Option<Arc<TelemetrySink>>,
    pub compact_prefix_slot: Option<CompactPrefixSlot>,
    /// 非 `None` 时向注册表挂载 `load_skill` / `read_skill_resource` / `add_session_note`。
    pub tools: Option<&'a ToolRegistry>,
    /// 为 `true` 时跳过全局/工作区默认 skill 目录与内置 skill 合并，仅加载 `extra_skill_dirs`。
    pub isolate_skills: bool,
}

/// `bootstrap_m4` 的产出：除 `M4Deps` 外返回 `memory_stack` 与 `preferences_path`
/// 供调用方挂载扩展工具（如 exec 层的 `MemoryTool` / `PreferenceTool`）。
pub struct M4BootstrapOutput {
    pub deps: M4Deps,
    pub memory_stack: zhuye_memory::MemoryStack,
    pub preferences_path: PathBuf,
}

/// 将 config 层 `[active] tools` / `[active] disallowed_tools` 应用到主 agent 定义。
fn apply_active_tool_filter(mut def: AgentDefinition, cfg: &ZhuyeConfig) -> AgentDefinition {
    let allow = &cfg.active.tools;
    let deny = &cfg.active.disallowed_tools;
    if !allow.is_empty() {
        if def.tools.is_empty() {
            def.tools = allow.clone();
        } else {
            def.tools.retain(|t| allow.iter().any(|x| x == t));
        }
    }
    if !deny.is_empty() {
        for t in deny {
            if !def.disallowed_tools.iter().any(|x| x == t) {
                def.disallowed_tools.push(t.clone());
            }
        }
    }
    if !allow.is_empty() || !deny.is_empty() {
        tracing::info!(
            allow = ?allow,
            deny = ?deny,
            "[active] 工具裁切已应用(白名单 ∩ / 黑名单 ∪)"
        );
    }
    def
}

fn build_note_store(thread_id: ThreadId) -> Option<Arc<dyn NoteStore>> {
    let home = zhuye_notes::resolve_notes_home()?;
    let dir = home.join("session-notes");
    let path = dir.join(format!("{thread_id}.jsonl"));
    match zhuye_notes::FileBackedNoteStore::open_or_create_default(&path) {
        Ok(s) => {
            tracing::info!(
                thread_id = %thread_id,
                path = %path.display(),
                "session notes 落盘已启用"
            );
            Some(Arc::new(s))
        }
        Err(e) => {
            tracing::warn!(
                thread_id = %thread_id,
                path = %path.display(),
                error = %e,
                "session notes 落盘打开失败,降级纯内存 store"
            );
            None
        }
    }
}

/// 无可用 LLM provider 时的降级摘要器，使 compactor 回落至 `smart_prune`。
pub struct NoopSummarizer;

#[async_trait::async_trait]
impl Summarizer for NoopSummarizer {
    async fn summarize_full(&self, _: &[ChatMessage]) -> Result<String, SummarizerError> {
        Err(SummarizerError::Cancelled)
    }

    async fn summarize_recent(
        &self,
        _: &[ChatMessage],
        _: Option<&str>,
    ) -> Result<String, SummarizerError> {
        Err(SummarizerError::Cancelled)
    }
}

/// 统一引导 M4 会话级依赖（exec、serve、门面 `build` / `build_async` 与 side-channel 共用唯一实现）。
pub fn bootstrap_m4(opts: M4BootstrapOptions<'_>) -> M4BootstrapOutput {
    let user_data_dir = zhuye_config::data_path_or_relative(&[]);

    // 1. 提示词库：home → workspace → 调用方追加目录（后者覆盖同名层），并兼容旧 `prompts.md`。
    let ws_prompts = opts.workspace.join(".zhuye").join("prompts");
    let home_prompts = user_data_dir.join("prompts");
    let legacy_prompts_md = user_data_dir.join("prompts.md");
    let legacy = std::fs::read_to_string(&legacy_prompts_md).ok();
    if legacy.is_some() {
        tracing::warn!(
            path = %legacy_prompts_md.display(),
            "~/.zhuye/prompts.md is deprecated; migrate to ~/.zhuye/prompts/default.md"
        );
    }
    let mut all_prompt_dirs = vec![home_prompts, ws_prompts];
    all_prompt_dirs.extend(opts.extra_prompt_dirs.iter().cloned());
    let prompt_dir_refs: Vec<&Path> = all_prompt_dirs.iter().map(PathBuf::as_path).collect();
    zhuye_prompt::init_library(&prompt_dir_refs, legacy.as_deref());

    // 2. Agent 定义加载 + `[active]` 工具过滤。
    let ws_agents = opts.workspace.join(".zhuye").join("agents");
    let home_agents = user_data_dir.join("agents");
    let mut agents = zhuye_agent_def::load_agents_dir(&ws_agents).unwrap_or_default();
    let home_agents_map = zhuye_agent_def::load_agents_dir(&home_agents).unwrap_or_default();
    agents.extend(home_agents_map);
    let active_def = agents.remove(opts.agent_name).unwrap_or_else(|| {
        #[allow(clippy::field_reassign_with_default)]
        {
            let mut d = AgentDefinition::default();
            d.name = opts.agent_name.to_string();
            d.description = "default agent".into();
            d.system_prompt = String::new();
            d.source = zhuye_agent_def::SystemPromptSource::BuiltinDefault;
            d
        }
    });
    let active_def = Arc::new(apply_active_tool_filter(active_def, opts.cfg));

    // 3. Skills 目录扫描（含调用方追加目录与可选内置 skill 包）。
    let mut skill_dirs_owned = if opts.isolate_skills {
        Vec::new()
    } else {
        zhuye_config::default_skill_dirs(opts.workspace)
    };
    for dir in opts.extra_skill_dirs {
        if !skill_dirs_owned.contains(dir) {
            skill_dirs_owned.push(dir.clone());
        }
    }
    let skill_dirs: Vec<&Path> = skill_dirs_owned.iter().map(PathBuf::as_path).collect();
    let skills_catalog = SkillsCatalog::new();
    skills_catalog.scan(&skill_dirs);
    if !opts.isolate_skills && !opts.extra_skill_dirs.is_empty() {
        let extra_refs: Vec<&Path> = opts.extra_skill_dirs.iter().map(PathBuf::as_path).collect();
        skills_catalog.load_dirs(&extra_refs);
    }
    if !opts.isolate_skills && opts.cfg.active.bundled_skills {
        zhuye_skills::merge_bundled(&skills_catalog);
    }
    let skills_catalog = Arc::new(skills_catalog);

    if let Some(tools) = opts.tools {
        tools.register_runtime_tool(Arc::new(zhuye_skills::LoadSkillTool::new(
            skills_catalog.clone(),
        )));
        tools.register_runtime_tool(Arc::new(zhuye_skills::ReadSkillResourceTool::new(
            skills_catalog.clone(),
        )));
    }

    // 4. Memory 与 Session Notes。
    let memory_stack = zhuye_memory::bootstrap_stack(opts.workspace, &user_data_dir);
    let memory: Arc<dyn MemoryStore> = memory_stack.store.clone();
    let preferences_path = user_data_dir.join("preferences.json");

    let note_store: Arc<dyn NoteStore> = match build_note_store(opts.thread_id) {
        Some(store) => store,
        None => Arc::new(zhuye_notes::InMemoryNoteStore::new()),
    };
    if let Some(tools) = opts.tools {
        let note_tool: Arc<dyn Tool> =
            Arc::new(zhuye_notes::AddSessionNoteTool::new(note_store.clone()));
        tools.register_runtime_tool(note_tool);
    }

    // 5. Recovery 与 Subagent 注册表。
    let file_recovery = Arc::new(ActiveFileRecovery::new(Arc::from(
        opts.workspace.to_path_buf(),
    )));
    let subagent_registry = SubagentRegistry::shared();

    // 6. Compactor + LLM 摘要器（带真实 policy / telemetry / 主前缀缓存槽）。
    let summarizer: Arc<dyn Summarizer> = {
        let policy = opts.cfg.routing_policy_with(opts.model);
        let spec = {
            let p = policy.resolve(zhuye_llm::Role::Compact).primary.clone();
            if p.is_empty() {
                opts.model.to_string()
            } else {
                p
            }
        };
        if opts.registry.next_for(&spec, &[]).is_some() {
            let mut sum = LlmSummarizer::new(opts.registry.clone(), Arc::new(policy), spec)
                .with_telemetry(opts.telemetry.clone());
            if let Some(slot) = opts.compact_prefix_slot.clone() {
                sum = sum.with_main_prefix_provider(Arc::new(move || slot.read().clone()));
            }
            Arc::new(sum)
        } else {
            Arc::new(NoopSummarizer)
        }
    };
    let compactor_cfg = compactor_config_with_window(
        opts.toml_trigger_tokens,
        opts.cfg.compact.trigger_ratio,
        opts.cfg.configured_context_window_for(opts.model),
        opts.model,
    );
    let consolidation_scope = match std::env::var("ZHUYE_MEMORY_CONSOLIDATION")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "session" => Some(zhuye_memory::MemoryScope::Session),
        "project" => Some(zhuye_memory::MemoryScope::Project),
        "user" => Some(zhuye_memory::MemoryScope::User),
        _ => None,
    };
    let consolidation_scope = match (consolidation_scope, memory_stack.backend) {
        (Some(_), zhuye_memory::MemoryBackend::Sqlite) => {
            tracing::info!(
                "sqlite 记忆后端:compact 固化未接入统一变更端口,新模式下禁用 \
                 (自动写入将在 M5b 经持久队列提供)"
            );
            None
        }
        (scope, _) => scope,
    };
    let compactor_base = Compactor::new(compactor_cfg, summarizer);
    compactor_base.set_trigger_policy(zhuye_core::config::compact_trigger_policy(
        opts.toml_trigger_tokens,
        opts.cfg.compact.trigger_ratio,
    ));
    let compactor = match consolidation_scope {
        Some(scope) if opts.registry.next_for(opts.model, &[]).is_some() => {
            tracing::info!(?scope, "memory consolidation enabled");
            Arc::new(compactor_base.with_memory_consolidation(
                memory.clone(),
                scope,
                opts.agent_name.to_string(),
            ))
        }
        _ => Arc::new(compactor_base),
    };

    // 7. Prompt 构建器 + Coordinator section。
    let prompt_builder = Arc::new(Mutex::new(PromptBuilder::new()));
    let coord_cfg = CoordinatorConfig::from_env_or_config(
        opts.cfg
            .coordinator
            .as_ref()
            .unwrap_or(&zhuye_config::CoordinatorSection::default()),
    );
    if coord_cfg.enabled {
        prompt_builder
            .lock()
            .upsert_section("Coordinator", coord_cfg.system_prompt);
        tracing::info!(
            max_workers = coord_cfg.max_workers,
            "coordinator mode enabled; system prompt 注入到 prompt_builder"
        );
    }

    // 8. Rollout 记录器（默认采用 Hybrid：SQLite WAL + BlobStore 无损主库 + JSONL 兼容镜像）。
    let recorder: Option<Arc<dyn RolloutRecorder>> = if opts.rollout_enabled {
        let base = opts
            .rollout_base
            .map_or_else(default_base, Path::to_path_buf);
        let rollout_cfg = opts.cfg.rollout.as_ref();
        let backend = rollout_cfg.map_or_default(|r| r.backend);
        match backend {
            zhuye_config::RolloutBackendKind::Jsonl => {
                Some(Arc::new(JsonlRolloutWriter::new(base, opts.thread_id)))
            }
            zhuye_config::RolloutBackendKind::Sqlite => match SqliteRolloutStore::open(&base) {
                Ok(store) => {
                    let mut rec = store.recorder(opts.thread_id);
                    if let Some(threshold) = rollout_cfg.and_then(|r| r.blob_threshold_bytes) {
                        rec = rec.with_blob_threshold(threshold);
                    }
                    Some(Arc::new(rec))
                }
                Err(err) => {
                    tracing::warn!(error = %err, "sqlite rollout init failed; falling back to jsonl");
                    Some(Arc::new(JsonlRolloutWriter::new(base, opts.thread_id)))
                }
            },
            zhuye_config::RolloutBackendKind::Hybrid => {
                match HybridRolloutRecorder::open(&base, opts.thread_id) {
                    Ok(hybrid) => Some(Arc::new(hybrid)),
                    Err(err) => {
                        tracing::warn!(error = %err, "hybrid rollout init failed; falling back to jsonl");
                        Some(Arc::new(JsonlRolloutWriter::new(base, opts.thread_id)))
                    }
                }
            }
        }
    } else {
        None
    };

    let deps = M4Deps {
        compactor,
        memory,
        skills: skills_catalog,
        prompt_builder,
        active_agent_def: active_def,
        recorder,
        note_store,
        file_recovery,
        subagent_registry,
        prompt_dirs: all_prompt_dirs,
        skill_dirs: skill_dirs_owned,
        bundled_skills: opts.cfg.active.bundled_skills,
        persona_enabled: opts.cfg.active.persona.unwrap_or(true),
        persona_paths: vec![
            opts.workspace.join(".zhuye").join("persona.toml"),
            user_data_dir.join("persona.toml"),
        ],
        preferences_path: Some(preferences_path.clone()),
    };

    M4BootstrapOutput {
        deps,
        memory_stack,
        preferences_path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `apply_active_tool_filter` 的三种组合语义。
    #[test]
    fn active_tool_filter_intersect_union_and_noop() {
        let cfg = ZhuyeConfig::default();
        let def = AgentDefinition::default();
        let out = apply_active_tool_filter(def, &cfg);
        assert!(out.tools.is_empty() && out.disallowed_tools.is_empty());

        let mut cfg = ZhuyeConfig::default();
        cfg.active.tools = vec!["get_weather".into(), "read".into()];
        let out = apply_active_tool_filter(AgentDefinition::default(), &cfg);
        assert_eq!(
            out.tools,
            vec!["get_weather".to_string(), "read".to_string()]
        );

        let def = AgentDefinition {
            tools: vec!["read".into(), "bash".into()],
            ..Default::default()
        };
        let out = apply_active_tool_filter(def, &cfg);
        assert_eq!(out.tools, vec!["read".to_string()]);

        let cfg2 = ZhuyeConfig {
            active: zhuye_config::ActiveSection {
                disallowed_tools: vec!["bash".into(), "write".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let def2 = AgentDefinition {
            disallowed_tools: vec!["bash".into(), "web_search".into()],
            ..Default::default()
        };
        let out = apply_active_tool_filter(def2, &cfg2);
        assert_eq!(
            out.disallowed_tools,
            vec![
                "bash".to_string(),
                "web_search".to_string(),
                "write".to_string()
            ]
        );
    }
}
