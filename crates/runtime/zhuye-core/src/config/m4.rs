//! `M4Deps` — M4 生产依赖的合集(compactor、memory、skills、prompt builder、
//! agent def、recorder、note store、file recovery、subagent registry)以及
//! `default_m4_deps` 测试辅助。

use std::sync::Arc;

use parking_lot::Mutex;
use zhuye_agent_def::AgentDefinition;
use zhuye_compact::Compactor;
use zhuye_memory::{FileMemoryStore, MemoryStore};
use zhuye_notes::NoteStore;
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::RolloutRecorder;
use zhuye_recovery::{ActiveFileRecovery, SubagentRegistry};
use zhuye_skills::SkillsCatalog;

/// M4 依赖合集。每个字段独立可选,生产 bootstrap 可渐进填入。
#[derive(Clone)]
pub struct M4Deps {
    pub compactor: Arc<Compactor>,
    pub memory: Arc<dyn MemoryStore>,
    pub skills: Arc<SkillsCatalog>,
    pub prompt_builder: Arc<Mutex<PromptBuilder>>,
    pub active_agent_def: Arc<AgentDefinition>,
    /// M5:[`RolloutRecord`] 的可选持久化 sink。测试中为 `None`;
    /// `zhuye-exec` 启动时接入 `JsonlRolloutWriter`。
    pub recorder: Option<Arc<dyn RolloutRecorder>>,
    /// v1.1.0 Phase 6 P0:Session memory 笔记存储(FIFO 30 + JSONL
    /// 落盘)。`pre_loop` 调 `as_meta_message()` 把当前队列渲染成
    /// `<system-reminder>` 注入到 LLM。
    pub note_store: Arc<dyn NoteStore>,
    /// v1.1.0 Phase 6 P0:post-compact 活跃文件恢复。`pre_loop` 在压缩
    /// 触发后调 `recover(&messages)`,把最近 write / edit 过的文件
    /// 内容(50k token 预算,10 文件上限)注入到 `<system-reminder>`。
    pub file_recovery: Arc<ActiveFileRecovery>,
    /// v1.1.0 Phase 6 P0:已完成子代理调用注册表。`CallSubAgentTool`
    /// 写,`pre_loop` 读 + 渲染为 `[已完成的子代理调用记录]` 防止 LLM
    /// 重复 spawn。FIFO cap=32,跨 turn 共享在 `M4Deps` 上。
    pub subagent_registry: Arc<SubagentRegistry>,
    /// v1.6.1:提示词库目录序(home 在前、workspace 在后,`/prompt`
    /// 重扫按此序装配)。默认空 —— 仅内嵌默认;bootstrap / Builder
    /// 装配时记录,`Op::PromptCommand` 的 Switch 动作用它重扫。
    pub prompt_dirs: Vec<std::path::PathBuf>,
    /// v1.x:skills 扫描目录序(workspace → 用户级)。运行时
    /// `Op::RescanExtensions` 的 skills 重扫按此序装配,与 bootstrap
    /// 同源 —— core 不反推目录(分层约束)。默认空(rescan 无文件目录)。
    pub skill_dirs: Vec<std::path::PathBuf>,
    /// v1.x:`[active].bundled_skills` 的 bootstrap 表态。rescan 替换
    /// 文件型 skills 后按此标志补挂内置包(与 bootstrap 同口径);core
    /// 不读 config(分层约束),状态由装配方注入。
    pub bundled_skills: bool,
    /// v1.x F19:`[active].persona` 开关的 bootstrap 表态(false = 整段
    /// 不注入)。core 不读 config(分层约束),状态由装配方注入
    /// (与 `bundled_skills` 同口径)。
    pub persona_enabled: bool,
    /// v1.x F19:persona.toml 候选文件序(工作区在前、用户级在后,**取
    /// 第一个存在者**;工作区是更具体的局,局部覆盖全局)。core 不反推
    /// 目录(分层约束),默认空 = 无 persona。
    pub persona_paths: Vec<std::path::PathBuf>,
    /// v1.x F19:偏好库文件(`$ZHUYE_HOME/preferences.json`)。工具
    /// (`preference` observe)与 CLI(`zhuye preference accept` 等)写
    /// 同一份,`pre_loop` 每 turn 重读(不养进程内陈旧副本)。
    /// `None` = 偏好注入关闭(测试默认)。
    pub preferences_path: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for M4Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("M4Deps")
            .field("compactor", &"<dyn Compactor>")
            .field("memory", &"<dyn MemoryStore>")
            .field("skills", &self.skills)
            .field("prompt_builder", &"<PromptBuilder>")
            .field("active_agent_def", &self.active_agent_def.name)
            .field(
                "recorder",
                &self.recorder.as_ref().map(|_| "<dyn RolloutRecorder>"),
            )
            .field("note_store", &"<dyn NoteStore>")
            .field("file_recovery", &self.file_recovery)
            .field("subagent_registry", &self.subagent_registry)
            .finish_non_exhaustive()
    }
}

/// 测试辅助:按给定 agent 名构造一个 no-op `M4Deps`。
/// 使用空 `Compactor`(no-op)+ 空 `FileMemoryStore`(写入 tempdir 或
/// scratch 目录)+ 空 `SkillsCatalog` + 默认 `PromptBuilder` +
/// 默认 `AgentDefinition`。
/// 构造测试与缺省兜底用的 no-op `Compactor`（不发起真实 LLM 摘要）。
fn build_noop_compactor() -> Arc<Compactor> {
    use std::sync::Arc as StdArc;
    use zhuye_compact::{CompactorConfig, Summarizer};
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
    Arc::new(Compactor::new(
        CompactorConfig {
            summarize_after: false, // 测试与兜底不希望发生真实 LLM 调用
            ..Default::default()
        },
        StdArc::new(NoopSummarizer),
    ))
}

fn m4_deps_with_compactor(agent_name: &str, compactor: Arc<Compactor>) -> M4Deps {
    // 用唯一 tempdir 存 memory,避免测试间相互污染。
    let tmp = std::env::temp_dir().join(format!("zhuye-test-mem-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&tmp);
    let memory: Arc<dyn MemoryStore> = Arc::new(FileMemoryStore::new(&tmp, &tmp));
    let skills = Arc::new(SkillsCatalog::new());
    let prompt_builder = Arc::new(Mutex::new(PromptBuilder::new()));
    let note_store: Arc<dyn zhuye_notes::NoteStore> =
        Arc::new(zhuye_notes::InMemoryNoteStore::new());
    let file_recovery = Arc::new(zhuye_recovery::ActiveFileRecovery::new(Arc::from(tmp)));
    let subagent_registry = zhuye_recovery::SubagentRegistry::shared();
    let mut def = AgentDefinition::default();
    #[allow(clippy::field_reassign_with_default)] // pre-M5: clearer than struct-literal
    {
        def.name = agent_name.to_string();
        def.description = format!("test agent {agent_name}");
        def.system_prompt = "You are a test agent.".into();
    }
    M4Deps {
        compactor,
        memory,
        skills,
        prompt_builder,
        active_agent_def: Arc::new(def),
        recorder: None,
        note_store,
        file_recovery,
        subagent_registry,
        prompt_dirs: Vec::new(),
        skill_dirs: Vec::new(),
        bundled_skills: false,
        persona_enabled: false,
        persona_paths: Vec::new(),
        preferences_path: None,
    }
}

/// 测试辅助:按给定 agent 名构造一个 no-op `M4Deps`。
/// 保留固定 `DEFAULT_TRIGGER_TOKENS`（10k）供现有压缩测试复用。
pub fn default_m4_deps(agent_name: &str) -> M4Deps {
    m4_deps_with_compactor(agent_name, build_noop_compactor())
}

/// 构造子代理使用的 `M4Deps`：优先复用从父会话继承的 [`Compactor`]，
/// 缺失时兜底使用按模型窗口 85% 自适应的压缩策略，避免回落到 10k 测试默认值。
pub fn subagent_m4_deps(agent_name: &str, inherited_compactor: Option<Arc<Compactor>>) -> M4Deps {
    let compactor = match inherited_compactor {
        Some(c) => c,
        None => {
            let c = build_noop_compactor();
            c.set_trigger_policy(zhuye_compact::TriggerPolicy::WindowRatio(0.85));
            c
        }
    };
    m4_deps_with_compactor(agent_name, compactor)
}
