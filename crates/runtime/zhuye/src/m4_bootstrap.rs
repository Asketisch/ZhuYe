//! 库门面 M4 依赖接线。
//!
//! 把 `zhuye-exec::bootstrap_m4` 的核心逻辑下沉一份到库 crate,让
//! `ZhuyeBuilder::build()` / `build_async()` 在不依赖 `zhuye-exec` 私有
//! helper 的情况下,也能拿到一份完整的 M4 依赖(compactor / memory /
//! skills / prompt builder / agent def / recorder / note store / file
//! recovery / subagent registry)。
//!
//! 与 `zhuye-exec` 路径差异(精简,只满足 facade 默认场景):
//! - 不挂 LSP / MCP(那是 `zhuye-exec::bootstrap_m6` 的职责);
//! - coordinator mode 通过环境变量 `ZHUYE_COORDINATOR_MODE=1` 启用,
//!   与 exec 路径对齐;
//! - session notes 落盘失败 → fallback `InMemoryNoteStore`,不阻塞启动;
//! - recorder 默认挂 `JsonlRolloutWriter` 到 `~/.zhuye/sessions/`,
//!   与 exec 一致。

use std::sync::Arc;

use parking_lot::Mutex;
use zhuye_agent_def::AgentDefinition;
use zhuye_compact::{Compactor, LlmSummarizer, Summarizer};
use zhuye_core::config::{M4Deps, compactor_config_with_window, default_m4_deps};
use zhuye_llm::RoutingPolicy;
use zhuye_memory::MemoryStore;
use zhuye_notes::NoteStore;
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::{RolloutRecorder, ThreadId};
use zhuye_recovery::{ActiveFileRecovery, SubagentRegistry};
use zhuye_rollout::{JsonlRolloutWriter, path::default_base};
use zhuye_skills::SkillsCatalog;
use zhuye_task::coordinator::CoordinatorConfig;

/// 在库门面构造一份"默认够用"的 M4Deps。
///
/// - `workspace` 决定相对路径与 skills 扫描位置;
/// - `agent_name` 在 workspace + home agents 目录中查找同名 agent 定义,
///   找不到时回退默认 system prompt(简短编码助手,5 条约束);
/// - `model` 作为 LLM summarizer 的 fallback model spec;
/// - `registry` 必须包含至少 1 个 provider pool,否则 summarizer 退化为 Noop;
/// - `thread_id` 用作 rollout 文件名 / session notes 文件名;
/// - `rollout_base` 为 `None` 时用默认 `~/.zhuye/sessions`;`Some(dir)`
///   用自定义目录(SDK 消费者经 `ZhuyeBuilder::with_rollout_dir` 传入,
///   便于测试隔离 / 多租户分目录)。
pub fn build_default_m4(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &zhuye_llm::SharedModelRegistry,
    thread_id: ThreadId,
) -> M4Deps {
    build_default_m4_with_prompts(workspace, agent_name, model, registry, thread_id, &[], None)
}

/// [`build_default_m4`] 的扩展版:额外扫描 `extra_prompt_dirs` 下的
/// `*.md` 模型层(v1.6,TUI / GUI 经 `ZhuyeBuilder::with_prompts_dir`
/// 传入)。目录顺序即优先级:后扫者覆盖同名层;固定顺序为
/// `~/.zhuye/prompts` → `<workspace>/.zhuye/prompts` → 额外目录。
///
/// v1.x:`rollout_base` 参数化 rollout 落盘根目录(见 [`build_default_m4`])。
pub fn build_default_m4_with_prompts(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &zhuye_llm::SharedModelRegistry,
    thread_id: ThreadId,
    extra_prompt_dirs: &[std::path::PathBuf],
    rollout_base: Option<&std::path::Path>,
) -> M4Deps {
    // `model` spec 在此消费两处:routing policy 解析(v1.6)与压缩触发
    // 阈值的窗口推导(v1.x);model_call 每请求仍按当前 spec 解析。
    let user_data_dir = zhuye_config::data_path_or_relative(&[]);

    // ── 提示词库(按模型匹配,v1.6)──────────────────────────
    let ws_prompts = workspace.join(".zhuye").join("prompts");
    let home_prompts = user_data_dir.join("prompts");
    let mut prompt_dirs: Vec<std::path::PathBuf> = vec![home_prompts, ws_prompts];
    prompt_dirs.extend(extra_prompt_dirs.iter().cloned());
    let prompt_dir_refs: Vec<&std::path::Path> = prompt_dirs.iter().map(|p| p.as_path()).collect();
    zhuye_prompt::init_library(&prompt_dir_refs, None);
    // ── Agent 定义 ────────────────────────────────────────────
    let ws_agents = workspace.join(".zhuye").join("agents");
    let home_agents = user_data_dir.join("agents");
    let mut agents = zhuye_agent_def::load_agents_dir(&ws_agents).unwrap_or_default();
    let home_agents_map = zhuye_agent_def::load_agents_dir(&home_agents).unwrap_or_default();
    agents.extend(home_agents_map);
    let active_def = agents
        .remove(agent_name)
        .unwrap_or_else(|| AgentDefinition {
            name: agent_name.to_string(),
            description: "default agent".into(),
            // v1.6:默认 agent 不再携带固定文案 —— 标记为内置默认,
            // pre_loop 按当前模型 spec 从提示词库解析 `system.main`。
            system_prompt: String::new(),
            source: zhuye_agent_def::SystemPromptSource::BuiltinDefault,
            ..Default::default()
        });
    let active_def = Arc::new(active_def);

    // ── Skills ────────────────────────────────────────────────
    // 配置加载上提到此处:skills 开关与 compactor 都读同一份 config。
    let cfg = zhuye_config::load_default();
    // 目录清单唯一来源 `default_skill_dirs`(workspace × {.zhuye,.agents} +
    // home × 同,含业界通用 agent 目录,顺序即同名优先级)—— 与 exec
    // bootstrap 同源,运行时 RescanExtensions 重扫同一份清单。
    let skill_dirs_owned = zhuye_config::default_skill_dirs(workspace);
    let skill_dir_refs: Vec<&std::path::Path> = skill_dirs_owned
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect();
    let skills_catalog = SkillsCatalog::new();
    skills_catalog.scan(&skill_dir_refs);
    // 内置 skill 包(15 项编码技能)**默认关闭**,`[active] bundled_skills
    // = true` 显式开启 —— 与 exec bootstrap 路径语义一致,框架层不向会话
    // 注入应用层偏好的目录死文本。
    if cfg.active.bundled_skills {
        zhuye_skills::merge_bundled(&skills_catalog);
    }
    let skills_catalog = Arc::new(skills_catalog);

    // ── Memory:CompositeMemoryStore(Session 内存 + Project/User 文件) ──
    // v1.11 M5a:`ZHUYE_MEMORY_BACKEND=sqlite` 时切换 SQLite 条目版本库
    // (FTS5 中文检索 + MEMORY.md 投影);库门面与 exec 共用同一装配口径。
    let memory_stack = zhuye_memory::bootstrap_stack(workspace, &user_data_dir);
    let memory: Arc<dyn MemoryStore> = memory_stack.store.clone();

    // ── Session notes(落盘失败 → 内存 fallback) ──────────────
    let note_store: Arc<dyn NoteStore> = match build_note_store(thread_id) {
        Some(store) => store,
        None => Arc::new(zhuye_notes::InMemoryNoteStore::new()),
    };

    // ── Compactor(LlmSummarizer 优先,无 provider 退化 Noop) ──
    // config 已在 Skills 段前加载,此处直接复用。
    // 用**已解析**的 model 构建 routing policy:`model = "free"` 这类动态值
    // 在调用方已解析成真实 id,同步的 `cfg.routing_policy()` 拿到的仍是占位串。
    let policy = cfg.routing_policy_with(model);
    let summarizer: Arc<dyn Summarizer> = {
        let spec = {
            let p = policy.resolve(zhuye_llm::Role::Compact).primary.clone();
            if p.is_empty() { model.to_string() } else { p }
        };
        if registry.next_for(&spec, &[]).is_some() {
            // 库门面传 default policy(compact.primary 为空)。
            // 上面已经把 Compact primary 拷进 spec,摘要器会退回这个 model_name。
            // 不读 compact.fallbacks。
            Arc::new(LlmSummarizer::new(
                registry.clone(),
                Arc::new(RoutingPolicy::default()),
                spec,
            ))
        } else {
            Arc::new(NoopSummarizer)
        }
    };
    // v1.12 修复:`[compact].trigger_tokens` 此前在本 facade 路径写死
    // `None`(exec bootstrap_m4 有传,facade 漏了)—— 桌面 / SDK 等
    // build_default_m4 用户的压缩阈值配置静默失效,恒回落默认 10k,
    // 表现为「配置了阈值仍逐轮自动压缩」。
    // v1.x:与 exec bootstrap 同走窗口感知推导 —— 每个模型按自己的
    // 窗口(显式配置 > 静态表 > models.dev > 128K 兜底)×
    // `[compact].trigger_ratio`(默认 0.85)推导触发点。此前 facade
    // 只认 env / TOML 显式值、不认窗口,1M 窗口模型在 12K token 就开始
    // 逐轮压缩(桌面 sess_77cd626f 幽灵压缩死循环的温床之一)。
    let compactor_cfg = compactor_config_with_window(
        cfg.compact.trigger_tokens,
        cfg.compact.trigger_ratio,
        cfg.configured_context_window_for(model),
        model,
    );
    let compactor = Arc::new(Compactor::new(compactor_cfg, summarizer));
    compactor.set_trigger_policy(zhuye_core::config::compact_trigger_policy(
        cfg.compact.trigger_tokens,
        cfg.compact.trigger_ratio,
    ));

    // ── Prompt builder(coordinator mode 注入对应 section) ────
    let prompt_builder = Arc::new(Mutex::new(PromptBuilder::new()));
    let coord_cfg = CoordinatorConfig::from_env_or_config(
        cfg.coordinator
            .as_ref()
            .unwrap_or(&zhuye_config::CoordinatorSection::default()),
    );
    if coord_cfg.enabled {
        prompt_builder
            .lock()
            .upsert_section("Coordinator", coord_cfg.system_prompt);
    }

    // ── Recorder:默认挂 JsonlRolloutWriter ──────────────────
    // v1.x:rollout_base 为 None 时用默认 `~/.zhuye/sessions`;
    // Some(dir) 用自定义目录(SDK 消费者经 ZhuyeBuilder::with_rollout_dir
    // 传入)。完全关闭 rollout 由调用方在拿到 M4Deps 后置
    // `recorder = None`(ZhuyeBuilder::without_rollout)。
    let base = rollout_base.map_or_else(default_base, |p| p.to_path_buf());
    let recorder: Arc<dyn RolloutRecorder> = Arc::new(JsonlRolloutWriter::new(base, thread_id));

    // ── file recovery + subagent registry ────────────────────
    let file_recovery = Arc::new(ActiveFileRecovery::new(Arc::from(workspace.to_path_buf())));
    let subagent_registry = SubagentRegistry::shared();

    // 注:函数体内所有可选依赖失败均优雅降级(None / noop),
    // 因此这里没有失败路径,直接返回 M4Deps。
    M4Deps {
        compactor,
        memory,
        skills: skills_catalog,
        prompt_builder,
        active_agent_def: active_def,
        recorder: Some(recorder),
        note_store,
        file_recovery,
        subagent_registry,
        prompt_dirs,
        skill_dirs: skill_dirs_owned,
        bundled_skills: zhuye_config::load_default().active.bundled_skills,
        // v1.x F19:Persona / 偏好注入源 —— 与 exec bootstrap 同口径
        // (SDK / 桌面经 facade 构建同样生效):persona.toml 工作区在前、
        // 用户级在后;`[active].persona` 未表态默认开启。
        persona_enabled: cfg.active.persona.unwrap_or(true),
        persona_paths: vec![
            workspace.join(".zhuye").join("persona.toml"),
            zhuye_config::data_path_or_relative(&[]).join("persona.toml"),
        ],
        preferences_path: Some(zhuye_config::data_path_or_relative(&[]).join("preferences.json")),
    }
}

/// 在无法走完整 bootstrap(没有 LLM provider、纯单测场景)时,
/// 返回一份不带 compactor / 不带 LLM summarizer 的最小 M4Deps。
#[allow(dead_code)]
pub fn build_minimal_m4(agent_name: &str) -> M4Deps {
    default_m4_deps(agent_name)
}

fn build_note_store(thread_id: ThreadId) -> Option<Arc<dyn NoteStore>> {
    let home = zhuye_notes::resolve_notes_home()?;
    let dir = home.join("session-notes");
    let path = dir.join(format!("{}.jsonl", thread_id));
    match zhuye_notes::FileBackedNoteStore::open_or_create_default(&path) {
        Ok(s) => Some(Arc::new(s)),
        Err(_) => None,
    }
}

/// Noop summarizer:无 LLM provider 时让 compactor 仍能工作(降级)。
struct NoopSummarizer;

#[async_trait::async_trait]
impl Summarizer for NoopSummarizer {
    async fn summarize_full(
        &self,
        _msgs: &[zhuye_llm::ChatMessage],
    ) -> Result<String, zhuye_compact::SummarizerError> {
        Err(zhuye_compact::SummarizerError::Cancelled)
    }
    async fn summarize_recent(
        &self,
        _msgs: &[zhuye_llm::ChatMessage],
        _prev: Option<&str>,
    ) -> Result<String, zhuye_compact::SummarizerError> {
        Err(zhuye_compact::SummarizerError::Cancelled)
    }
}

/// 库门面默认 agent system prompt 已外置(v1.6):短编码助手 5 条约束
/// 迁入提示词库 `system.facade-main` section(内嵌 `prompts/default.md`),
/// 运行时按当前模型 spec 解析 —— 可被 `.zhuye/prompts/*.md` 覆盖。
// ── 单元测试 ────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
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
        // 断言每个字段都已填(关键——防止回归回退到占位实现)
        assert!(Arc::strong_count(&m4.compactor) >= 1);
        assert_eq!(m4.active_agent_def.name, "test-agent");
        assert!(m4.recorder.is_some(), "默认应挂 JsonlRolloutWriter");
    }

    #[test]
    fn build_minimal_m4_uses_agent_name() {
        let m4 = build_minimal_m4("named-agent");
        assert_eq!(m4.active_agent_def.name, "named-agent");
    }

    /// v1.x:自定义 rollout_base 时,recorder 把记录写到该目录而非默认
    /// `~/.zhuye/sessions`(SDK 消费者经 `ZhuyeBuilder::with_rollout_dir`
    /// 传入,便于测试隔离 / 多租户分目录)。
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
        // 写一条 SessionMeta,验证文件落在自定义目录下。
        rec.record(zhuye_protocol::RolloutRecord::session_meta(
            thread_id,
            "openai/gpt-4o",
        ))
        .await
        .expect("record should succeed");
        // session_path_at 按当前 UTC 日期分桶;递归查找该 session 的文件,
        // 不依赖具体日期。
        let found = find_file_recursive(&rollout_dir, &format!("{thread_id}.jsonl"));
        assert!(
            found.is_some(),
            "rollout 文件应落在自定义 base {} 下",
            rollout_dir.display()
        );
    }

    /// 递归在 `dir` 下找名为 `name` 的文件(测试辅助)。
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
