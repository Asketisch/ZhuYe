//! Session 引导:装配 M4(agent 定义 / 记忆 / 技能 / 压缩器)、
//! M5(子代理工厂)、M6(MCP)、LSP,以及 resume 回放。
//!
//! 从 `lib.rs` 原样抽出。这些是较重的启动函数,由 `async_main` 的
//! 正常分支与 resume 分支调用。

use std::sync::Arc;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use zhuye_agent_def::AgentDefinition;
use zhuye_compact::{Compactor, LlmSummarizer, Summarizer, SummarizerError};
use zhuye_llm::{ChatMessage, SharedModelRegistry};
use zhuye_lsp::{LspConnectionManager, LspLifecycleEvent, LspTool};
use zhuye_mcp::{McpConnectionManager, McpLifecycleEvent, McpServerConfig, McpToolAdapter};
use zhuye_memory::MemoryStore;

use crate::{MemoryTool, PreferenceTool};
use zhuye_prompt::PromptBuilder;
use zhuye_protocol::ThreadId;
use zhuye_rollout::JsonlRolloutWriter;
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::{CallSubAgentTool, SubAgentFactory};
use zhuye_task::coordinator::CoordinatorConfig;
use zhuye_tools::ToolRegistry;

// ── Thread-local 工具注册表句柄 ───────────────────────────────────────

// M4 bootstrap 用的 thread-local tool registry 句柄。`async_main`
// 在调用 `bootstrap_m4` 前设置之。
thread_local! {
    pub(crate) static TOOLS: std::cell::RefCell<Option<Arc<ToolRegistry>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn tools() -> Arc<ToolRegistry> {
    TOOLS.with(|t| t.borrow().clone().expect("tools not initialized"))
}

// ── M4 引导 ────────────────────────────────────────────────────────────

// 默认 agent 系统提示已外置(v1.6):原 5 条约束迁入提示词库
// `system.main` section(内嵌 `prompts/default.md`),运行时按当前
// 模型 spec 解析,可被 `.zhuye/prompts/*.md` 按模型覆盖。

/// v1.1.0 Phase 6 P0:在 `$ZHUYE_HOME/session-notes/<thread_id>.jsonl`
/// 上构造 `FileBackedNoteStore`。任何一步失败都返回 `None` —— caller
/// (`bootstrap_m4`) 会 fallback 到纯 `InMemoryNoteStore`,保证启动不
/// 因 note 落盘失败而阻塞。
fn build_note_store(
    thread_id: zhuye_protocol::ThreadId,
) -> Option<Arc<dyn zhuye_notes::NoteStore>> {
    let home = zhuye_notes::resolve_notes_home()?;
    let dir = home.join("session-notes");
    let path = dir.join(format!("{}.jsonl", thread_id));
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
                "session notes JSONL 初始化失败;fallback 纯 RAM"
            );
            None
        }
    }
}

/// `[active] tools` / `[active] disallowed_tools` → 主 agent 定义
/// 的工具过滤字段。规则:
/// - cfg `tools` 非空:def.tools 为空 → 直接采用;否则求交(两边都列
///   才保留,取更严格者);
/// - cfg `disallowed_tools` 非空:并集(排除是叠加语义);
/// - cfg 两项皆空:原样返回(零行为变化)。
fn apply_active_tool_filter(
    mut def: AgentDefinition,
    cfg: &zhuye_config::ZhuyeConfig,
) -> AgentDefinition {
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

/// 为当前 session 构造 M4 依赖项:agent 定义、记忆、技能、压缩器、
/// prompt 构建器。
#[allow(clippy::too_many_arguments)]
pub(crate) fn bootstrap_m4(
    workspace: &std::path::Path,
    tools: &ToolRegistry,
    agent_name: &str,
    model: &str,
    registry: &SharedModelRegistry,
    thread_id: ThreadId,
    toml_trigger_tokens: Option<u32>,
    cfg: &zhuye_config::ZhuyeConfig,
    telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    compact_prefix_slot: zhuye_core::config::CompactPrefixSlot,
) -> Option<zhuye_core::config::M4Deps> {
    // Agent 定义:从 workspace + home agent 目录加载。
    let user_data_dir = zhuye_config::data_path_or_relative(&[]);

    // v1.6:按模型匹配的外置提示词库。home 在前、workspace 在后
    // (workspace 同名层优先),另兼容旧版 `~/.zhuye/prompts.md`。
    let ws_prompts = workspace.join(".zhuye").join("prompts");
    let home_prompts = user_data_dir.join("prompts");
    let legacy_prompts_md = user_data_dir.join("prompts.md");
    let legacy = std::fs::read_to_string(&legacy_prompts_md).ok();
    if legacy.is_some() {
        tracing::warn!(
            path = %legacy_prompts_md.display(),
            "~/.zhuye/prompts.md is deprecated; migrate to ~/.zhuye/prompts/default.md"
        );
    }
    zhuye_prompt::init_library(&[&home_prompts, &ws_prompts], legacy.as_deref());

    let ws_agents = workspace.join(".zhuye").join("agents");
    let home_agents = user_data_dir.join("agents");
    let mut agents = zhuye_agent_def::load_agents_dir(&ws_agents).unwrap_or_default();
    let home_agents_map = zhuye_agent_def::load_agents_dir(&home_agents).unwrap_or_default();
    agents.extend(home_agents_map);
    let active_def = agents.remove(agent_name).unwrap_or_else(|| {
        #[allow(clippy::field_reassign_with_default)] // pre-M5
        {
            // v1.6:默认 agent 不再携带固定文案 —— `BuiltinDefault` 来源
            // 标记让 pre_loop 按当前模型 spec 从提示词库解析 `system.main`。
            let mut d = AgentDefinition::default();
            d.name = agent_name.to_string();
            d.description = "default agent".into();
            d.system_prompt = String::new();
            d.source = zhuye_agent_def::SystemPromptSource::BuiltinDefault;
            d
        }
    });
    // 把 config 层 `[active] tools` / `[active] disallowed_tools`
    // 应用到主 agent 定义(serve / SDK 接入方由此裁掉内置工具,无需写
    // `.zhuye/agents/*.md`)。语义与 agent 定义层一致:
    // - `tools` 非空:与定义层白名单**求交**(定义层为空时直接采用);
    // - `disallowed_tools` 非空:与定义层黑名单**取并集**。
    // 两项都为空时不动 agent 定义(向后兼容)。
    let active_def = apply_active_tool_filter(active_def, cfg);
    let active_def = Arc::new(active_def);

    // Skills:扫描默认目录清单(workspace × {.zhuye,.agents} + home × 同)
    // —— 唯一来源 `zhuye_config::default_skill_dirs`,顺序即同名优先级;
    // `.agents/skills` 为业界通用 agent 目录(跨 agent 互操作)。
    let skill_dirs_owned = zhuye_config::default_skill_dirs(workspace);
    let skill_dirs: Vec<&std::path::Path> = skill_dirs_owned
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect();
    let skills_catalog = SkillsCatalog::new();
    skills_catalog.scan(&skill_dirs);
    // 内置 skill 包(15 项编码技能,编译期嵌入)**默认关闭**:框架层不向
    // 会话注入应用层偏好的目录死文本,`[active] bundled_skills = true` 显式
    // 开启。同名 skill 以文件目录扫描结果优先(`merge_bundled` 内部
    // `get().is_none()` 守卫),用户自定义始终覆盖内置。
    if cfg.active.bundled_skills {
        zhuye_skills::merge_bundled(&skills_catalog);
    }
    let skills_catalog = Arc::new(skills_catalog);

    // 注册 `load_skill` 工具。
    // v1.3:走 `register_runtime_tool`,触发 Runtime 源的 `Prompt` 安全
    // floor。即使 `load_skill` 自身声明 `Auto`,外部 source 也会被
    // `FloorEnforcingTool` 包装抬升到 `Prompt`,避免被 plugin / MCP
    // 利用做静态放行。
    let load_skill = Arc::new(zhuye_skills::LoadSkillTool::new(skills_catalog.clone()));
    tools.register_runtime_tool(load_skill);
    // v1.4 D3:附属资源读取(渐进披露第三级)—— 与 load_skill 同源
    // catalog,按需读取 skill 目录下的 scripts / references。
    let read_skill_resource = Arc::new(zhuye_skills::ReadSkillResourceTool::new(
        skills_catalog.clone(),
    ));
    tools.register_runtime_tool(read_skill_resource);

    // Memory:project + user 走文件,session 走内存。
    // v1.x:接线 `CompositeMemoryStore`(此前孤儿)—— Session scope 走内存
    // (进程退出即丢,对话历史已在 rollout JSONL),Project/User scope 走文件。
    // v1.11 M5a:`ZHUYE_MEMORY_BACKEND=sqlite` 切换 SQLite 条目版本库
    // (FTS5 中文检索 + MEMORY.md 投影);默认保持 Markdown 旧路径,
    // 两种模式共享同一检索路由(`MemoryStore::retrieve`)与编辑端口。
    let memory_stack = zhuye_memory::bootstrap_stack(workspace, &user_data_dir);
    let memory: Arc<dyn MemoryStore> = memory_stack.store.clone();
    let file_store = memory_stack.file.clone();

    // v1.x:memory 读写工具 —— 写侧与 pre_loop 注入读侧共用同一个
    // FileMemoryStore(同一 resolve_path 口径);agent_type 取构造时的
    // 活跃 agent 名(不引入进程级全局,桌面端曾因此出现「GUI 写的记忆
    // agent 读不到」)。走 register_runtime_tool 应用 Runtime 源安全 floor。
    // v1.11 M5a:条目写入经 `MemoryStack::editor` 路由(sqlite 模式 =
    // SQLite 变更端口,禁止文件写旁路);topic 文件继续走文件 store。
    tools.register_runtime_tool(Arc::new(
        MemoryTool::with_editor(file_store, memory_stack.editor(), agent_name.to_string())
            .with_session(zhuye_rollout::path::default_base(), thread_id),
    ));

    // v1.x F19:用户偏好观察工具 —— 与 pre_loop 注入侧共用
    // `$ZHUYE_HOME/preferences.json`(工具 observe 写、注入每 turn 读,
    // CLI accept/reject 在另一进程改状态)。审批门在用户侧:工具只能
    // 记 pending,模型不能自我确认。
    let preferences_path = user_data_dir.join("preferences.json");
    tools.register_runtime_tool(Arc::new(PreferenceTool::new(&preferences_path)));

    // v1.1.0 Phase 6 P0:Session memory notes。
    //
    // 路径 = `$ZHUYE_HOME/session-notes/<thread_id>.jsonl`,落盘失败
    // 时 fallback 纯 RAM store(不阻塞启动)。`AddSessionNoteTool` 走
    // 同一 Arc,工具调用写入和 pre_loop 注入读到同一份 FIFO 队列。
    let note_store: Arc<dyn zhuye_notes::NoteStore> = match build_note_store(thread_id) {
        Some(store) => store,
        None => Arc::new(zhuye_notes::InMemoryNoteStore::new()),
    };
    let note_tool: Arc<dyn zhuye_tools::Tool> =
        Arc::new(zhuye_notes::AddSessionNoteTool::new(note_store.clone()));
    // v1.3:走 `register_runtime_tool` 应用 Runtime 源安全 floor。
    tools.register_runtime_tool(note_tool);

    // v1.1.0 Phase 6 P0:Active File Recovery。post-compact 扫最近
    // write / edit 工具调用,重读文件内容注入 `<system-reminder>`。
    // workspace 走当前 session 的 workspace 绝对路径(与 `MemoryStore`
    // 一致)。`ActiveFileRecovery` 自身无 I/O 副作用,构造不会失败。
    let file_recovery = Arc::new(zhuye_recovery::ActiveFileRecovery::new(Arc::from(
        workspace.to_path_buf(),
    )));

    // v1.1.0 Phase 6 P0:子代理调用注册表。`bootstrap_m5` 会把同一
    // Arc 注入 `SubAgentFactory`,`CallSubAgentTool::execute` 写,
    // `pre_loop` 读。纯 RAM,不落盘(子代理 session 结束即清理)。
    let subagent_registry = zhuye_recovery::SubagentRegistry::shared();

    // Compactor:在有 LLM 客户端时接上 LLM 摘要器。
    // 先把 Compact primary 拷进 spec(空则用主模型),再把这份真实 policy
    // 和 spec 一起交给 LlmSummarizer。摘要器不读 compact.fallbacks,
    // 失败只在该 spec 的凭据池里切换。
    let summarizer: Arc<dyn Summarizer> = {
        let policy = cfg.routing_policy_with(model);
        // 选 compact slot 的 primary 作 spec 起点(向后兼容 model)
        let spec = {
            let p = policy.resolve(zhuye_llm::Role::Compact).primary.clone();
            if p.is_empty() { model.to_string() } else { p }
        };
        if registry.next_for(&spec, &[]).is_some() {
            Arc::new(
                LlmSummarizer::new(registry.clone(), Arc::new(policy), spec)
                    .with_telemetry(telemetry)
                    // v1.x:compact 摘要请求复用主循环前缀(命中主缓存)。
                    // 槽由 exec 创建并与 AgentConfig 共享(模型每步更新)。
                    .with_main_prefix_provider({
                        let slot = compact_prefix_slot;
                        Arc::new(move || slot.read().clone())
                    }),
            )
        } else {
            Arc::new(NoopSummarizer)
        }
    };
    // M8 P0b:触发阈值取自环境变量 `ZHUYE_AUTO_COMPACT_INPUT_TOKENS`
    // > TOML `[compact].trigger_tokens` > 模型上下文窗口 × 压缩比。
    // v1.x:窗口联动升级为「每个模型按自己的窗口(显式配置 > 静态表 >
    // models.dev > 128K 兜底)× `[compact].trigger_ratio`(默认 0.85)」
    // 推导,不再有一刀切 10k(1M 窗口模型在 12K token 就触发压缩是
    // 桌面 sess_77cd626f 幽灵压缩死循环的温床)。
    let compactor_cfg = zhuye_core::config::compactor_config_with_window(
        toml_trigger_tokens,
        cfg.compact.trigger_ratio,
        cfg.configured_context_window_for(model),
        model,
    );
    // v1.4 D2:记忆固化门控 —— `ZHUYE_MEMORY_CONSOLIDATION`:
    //   未设 / `0` / `false` = 关闭(默认,行为不变);
    //   `1` / `session` = 写 Session scope(进程内,重启即丢,最安全);
    //   `project` / `user` = 显式写对应文件 scope(入 VCS / 跨项目,
    //   需用户显式授权)。
    // LLM 摘要器在位时才接线(Noop 摘要器提取不出内容,徒劳)。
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
    // v1.11 M5a:sqlite 后端下 compact 固化(append_memories 整文旁路)
    // 尚未适配统一变更端口 —— 新模式禁用,不允许继续文件写旁路
    // (plan §12 M5a 退出条件;可靠自动写入属 M5b 持久队列)。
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
        toml_trigger_tokens,
        cfg.compact.trigger_ratio,
    ));
    let compactor = match consolidation_scope {
        Some(scope) if registry.next_for(&model, &[]).is_some() => {
            tracing::info!(?scope, "memory consolidation enabled");
            Arc::new(compactor_base.with_memory_consolidation(
                memory.clone(),
                scope,
                agent_name.to_string(),
            ))
        }
        _ => Arc::new(compactor_base),
    };

    // Prompt 构建器。
    // v1.1.0 Phase 4:若 `CoordinatorConfig::enabled`,把 coordinator
    // system prompt 作为命名 section 追加到 prompt_builder;`build_request`
    // 阶段会把 section 拼到 core 末尾,见 `zhuye-prompt::builder::add_section`。
    let prompt_builder = Arc::new(Mutex::new(PromptBuilder::new()));
    let coord_cfg = CoordinatorConfig::from_env_or_config(
        cfg.coordinator
            .as_ref()
            .unwrap_or(&zhuye_config::CoordinatorSection::default()),
    );
    if coord_cfg.enabled {
        prompt_builder
            .lock()
            .upsert_section("Coordinator", coord_cfg.system_prompt.clone());
        tracing::info!(
            max_workers = coord_cfg.max_workers,
            "coordinator mode enabled; system prompt 注入到 prompt_builder"
        );
    }

    Some(zhuye_core::config::M4Deps {
        compactor,
        memory,
        skills: skills_catalog,
        prompt_builder,
        active_agent_def: active_def,
        recorder: Some(Arc::new(JsonlRolloutWriter::new(
            zhuye_rollout::path::default_base(),
            thread_id,
        ))),
        note_store,
        file_recovery,
        subagent_registry,
        // v1.6.1:`/prompt` Switch 重扫用的目录序(home 在前、workspace 在后,
        // 与启动时 init_library 同序)。
        prompt_dirs: vec![home_prompts, ws_prompts],
        skill_dirs: skill_dirs_owned,
        bundled_skills: cfg.active.bundled_skills,
        // v1.x F19:Persona / 偏好注入源。persona.toml 工作区在前、用户级
        // 在后(第一个存在者生效 —— 工作区是更具体的局,局部覆盖全局);
        // `[active].persona` 未表态默认开启(文件不存在零变化)。
        persona_enabled: cfg.active.persona.unwrap_or(true),
        persona_paths: vec![
            workspace.join(".zhuye").join("persona.toml"),
            user_data_dir.join("persona.toml"),
        ],
        preferences_path: Some(preferences_path),
    })
}

/// M4 bootstrap 用的 thread-local tool registry 句柄。
///
/// 在 M4 之上构建 M5 层面:一个以当前 thread 为根的 `SubAgentFactory`,
/// 以及在父 `ToolRegistry` 上为每个声明的 subagent spec 注册一个
/// `call_<role>` 工具。
///
/// v0 提供两个硬编码 spec slot,用户将来可通过
/// `~/.zhuye/subagents/*.md` 覆盖;现阶段只接入一个 `explorer` spec
/// 以端到端跑通路径。
///
/// v0.2.2: 返回 `Arc<SubAgentFactory>` —— `async_main` 需要把它交给
/// `spawn_reload_task`,以便热重载检测到 model 变更时同步更新
/// 调用 `factory.set_default_model()` 设定子代理默认模型。
#[allow(clippy::too_many_arguments)]
pub(crate) fn bootstrap_m5(
    workspace: &std::path::Path,
    agent_name: &str,
    model: &str,
    registry: &SharedModelRegistry,
    thread_id: ThreadId,
    parent_recorder: Arc<dyn zhuye_protocol::RolloutRecorder>,
    m4: &zhuye_core::config::M4Deps,
    initial_cfg: &zhuye_config::ZhuyeConfig,
) -> Arc<SubAgentFactory> {
    // v1.x 功能 1:从 `[subagent_models]` 段构建独立 child registry,
    // 让 subagent 用独立的 base_url + api_key + model。`None` = 父子共享。
    let child_registry: Option<SharedModelRegistry> =
        initial_cfg.to_child_registry().map(|reg| Arc::new(reg));
    let factory = Arc::new(SubAgentFactory::new(
        thread_id,
        model.to_string(),
        registry.clone(),
        child_registry,
        tools(),
        CancellationToken::new(),
        Some(parent_recorder),
    ));
    // v1.12:子代理会话落盘 —— SessionMeta 带 parent_session_id,桌面
    // 侧栏据血缘把子会话挂在父会话下(minimax code 形态)。
    factory.set_rollout_base(zhuye_rollout::path::default_base());
    factory.set_workspace(workspace.to_path_buf());
    // v1.1.0 Phase 6 P0:把 `M4Deps` 里的 subagent registry 注入 factory,
    // 后续 `CallSubAgentTool::execute` 写 + `pre_loop` 读走同一 Arc。
    factory.set_subagent_registry(m4.subagent_registry.clone());
    // v1.x 功能 6:注入父 skills catalog,让 subagent 也能 LoadSkill / 使用 skill。
    factory.set_parent_skills(m4.skills.clone());

    // v1.x 功能 2:合并 subagent spec —— 优先级
    // TOML `[[subagents]]` > workspace `.zhuye/subagents/*.md`
    // > home `~/.zhuye/subagents/*.md` > 硬编码 explorer(仅当全部为空时)。
    let ws_subagents = workspace.join(".zhuye").join("subagents");
    let home_subagents = zhuye_config::data_path_or_relative(&["subagents"]);
    let home_md = zhuye_subagent::load_subagents_dir(&home_subagents).unwrap_or_default();
    let ws_md = zhuye_subagent::load_subagents_dir(&ws_subagents).unwrap_or_default();
    let toml_specs = initial_cfg.subagents.clone();
    let mut configs = zhuye_subagent::merge_by_priority(vec![home_md, ws_md, toml_specs]);

    // 全部源为空时回退硬编码 explorer(向后兼容)。v1.6:文案外置为
    // `subagent.explorer` section —— 空字符串让 subagent 工厂按模型解析,
    // section 缺失时由工厂回落本英文短句(内嵌默认仍在提示词库里)。
    if configs.is_empty() {
        configs.push(zhuye_config::SubagentSpecConfig {
            name: "Explorer".into(),
            role: "explorer".into(),
            model: None,
            system_prompt: zhuye_prompt::library()
                .resolve("")
                .get_or(
                    "subagent.explorer",
                    "You are an explorer subagent. Inspect the codebase and return a concise summary.",
                )
                .into(),
            allowed_tools: vec!["bash".into(), "read".into(), "grep".into(), "glob".into()],
            allowed_skills: vec![],
            max_turns: None,
        });
    }

    // v1.4 子代理可见性:`call_<role>` 是运行时动态注册的工具,不在静态
    // `ALWAYS_ON_TOOLS` 中;而 `pre_loop` 按 `m4.skills.active_tool_names()`
    // 计算 `effective_tools`(模型可见工具集)。不在此把 `call_<role>` 补入
    // always-on 可见集,模型请求里就没有子代理工具的 schema,LLM 永远无法
    // 委派(离线 mock provider 无视实际工具列表回放脚本,只能靠运行时
    // 真实 LLM 测试暴露)。
    let call_tool_names: Vec<String> = configs
        .iter()
        .map(|sc| format!("call_{}", sc.role))
        .collect();

    // 把合并后的 `SubagentSpecConfig` 映射为 `SubAgentSpec` 并注册为
    // `call_<role>` 工具。`data_transfer` 走默认配置。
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
            Arc::new(CallSubAgentTool::new(factory.clone(), spec));
        // v1.3:走 `register_runtime_tool` 应用 Runtime 源安全 floor。
        tools().register_runtime_tool(tool);
        tracing::debug!(role = %role, "registered subagent spec");
    }

    // 补入 always-on 可见集(见上方 v1.4 注释)。
    m4.skills.add_always_on_tools(call_tool_names);

    let _ = (workspace, agent_name);
    factory
}

// ── M6 引导 (v0.3: MCP) ────────────────────────────────────────────────

/// MCP server 发起的 elicitation 等待宿主裁决的绝对死线(秒)。
///
/// 与 `ApprovalGate` 的审批 TTL(`zhuye_tools::approval::DEFAULT_APPROVAL_TTL_SECS`)
/// 同口径:elicitation 同样是「要人答」的阻塞请求,等不到答案就必须
/// fail-closed 了结,不能把 rmcp 请求永久挂在 MCP 连接上。
const MCP_ELICITATION_TTL_SECS: u64 = 300;

/// 读出本次会话实际生效的 elicitation 死线。
///
/// 默认 [`MCP_ELICITATION_TTL_SECS`];`ZHUYE_MCP_ELICITATION_TTL_SECS` 可覆盖
/// (测试与无人值守场景需要更短的兜底时间)。非正数视为未设置。
fn mcp_elicitation_ttl() -> std::time::Duration {
    let secs = std::env::var("ZHUYE_MCP_ELICITATION_TTL_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(MCP_ELICITATION_TTL_SECS);
    std::time::Duration::from_secs(secs)
}

/// v0.3: 启动 v0.3 M6 MCP server 集合。
///
/// 流程:
/// 1. 校验 `[mcp_servers]` 配置,失败 → warn + 整段跳过(单 server 错不阻塞)。
/// 2. 构造 `McpConnectionManager` + 内置 mpsc channel `internal_tx` →
///    `McpLifecycleEvent`,由后台 task 转成 `EventMsg::McpServerStarted/Failed`
///    推到 `event_tx` 经 JSONL stdout drainer 输出(M8 沿用的模式)。
///    `McpLifecycleEvent::Elicitation` 分支额外把回执 waiter 登记进
///    `elicitation_waiters`(与 `AgentConfig.approval_context` 同一张表,
///    父子代理共享),宿主经 `Op::McpElicitationResponse` 按 request_id 解锁;
///    超过 [`MCP_ELICITATION_TTL_SECS`] 未裁决按 `cancel` 了结。
/// 3. 对每个 server 并发 `tokio::spawn` 启动任务 → `start_server` → 拿到
///    `McpServerHandle` 后逐个 `register_if_absent` 把 adapter 写到
///    `ToolRegistry::Runtime`。
/// 4. 返回 `Arc<McpConnectionManager>`,给 reload task 用于 diff 重启。
///
/// 单 server 启动失败(spawn / initialize / list_tools)仅 warn,不阻塞
/// 其它 server 与 agent 启动。
pub(crate) async fn bootstrap_m6(
    initial_cfg: &zhuye_config::ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    elicitation_waiters: zhuye_tools::McpElicitationWaiters,
) -> Option<Arc<McpConnectionManager>> {
    let configs = match initial_cfg.mcp_server_configs() {
        Ok(c) if c.is_empty() => return None,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "MCP config invalid; skipping all MCP servers");
            return None;
        }
    };
    let (internal_tx, mut internal_rx) = tokio::sync::mpsc::channel::<McpLifecycleEvent>(32);
    let manager = Arc::new(McpConnectionManager::new(internal_tx));

    // 后台 task:internal event → protocol Event → event_tx (经 JSONL drainer 推到 stdout)。
    let event_tx_clone = event_tx.clone();
    let elicitations = elicitation_waiters;
    // 工具注册表必须在**当前线程**取(TOOLS 是 thread_local,后台 task 可能
    // 跑在别的 worker 线程上,那时 thread_local 取不到 → panic「tools not
    // initialized」,整个生命周期转发任务会被打挂,连带的 elicitation /
    // 工具刷新事件全部丢失)。
    let registry = tools();
    let registry_for_task = registry.clone();
    // 工具列表刷新时需要拿活连接重建 adapter。
    let manager_for_tools = manager.clone();
    tokio::spawn(async move {
        while let Some(evt) = internal_rx.recv().await {
            let msg = match evt {
                McpLifecycleEvent::Started {
                    server,
                    tools,
                    tool_names,
                    transport,
                } => zhuye_protocol::EventMsg::McpServerStarted(
                    zhuye_protocol::McpServerStartedEvent {
                        server,
                        tool_count: tools,
                        tool_names,
                        transport: transport_mirror_from_runtime(transport),
                    },
                ),
                McpLifecycleEvent::Failed {
                    server,
                    error,
                    will_retry,
                } => zhuye_protocol::EventMsg::McpServerFailed(
                    zhuye_protocol::McpServerFailedEvent {
                        server,
                        error,
                        will_retry,
                    },
                ),
                McpLifecycleEvent::Stopped { server: _ } => {
                    // v0.3 不发 protocol event;reload task 已经把反注册事件喂回 caller。
                    continue;
                }
                McpLifecycleEvent::ToolsChanged { server, tools } => {
                    // 服务端主动改了工具清单:注册新增、反注册消失的。
                    // 工具注册表是 LLM 可见面的唯一真相 —— 不同步就会让模型
                    // 看见已下线的工具(调用报错)或看不见新工具。
                    //
                    // 「消失了哪些」按**注册表现状**求差集(事件里不带
                    // removed):刷新与启动注册的先后不可预知,注册表才是权威面。
                    let registry = registry_for_task.clone();
                    let prefix = format!("mcp__{server}__");
                    let new_names: std::collections::HashSet<String> = tools
                        .iter()
                        .map(|descriptor| descriptor.full_name.clone())
                        .collect();
                    let removed: Vec<String> = registry
                        .list_with_source()
                        .into_iter()
                        .map(|(name, _)| name)
                        .filter(|name| name.starts_with(&prefix))
                        .filter(|name| !new_names.contains(name))
                        .collect();
                    for name in &removed {
                        if registry.unregister(name) {
                            tracing::info!(server = %server, tool = %name, "MCP 工具已下线,反注册");
                        }
                    }
                    // 新工具必须绑到该 server 的**活连接**上(不是新建 peer)。
                    let Some((client, timeout)) = manager_for_tools.server_client(&server).await
                    else {
                        tracing::warn!(server = %server, "工具清单刷新时找不到活连接,跳过注册");
                        continue;
                    };
                    for descriptor in &tools {
                        let adapter = zhuye_mcp::McpToolAdapter::from_descriptor(
                            client.clone(),
                            descriptor,
                            &server,
                            timeout,
                            Some(event_tx_clone.clone()),
                        );
                        let arc: Arc<dyn zhuye_tools::Tool> = Arc::new(adapter);
                        registry.register_with_source(zhuye_tools::ToolSource::Mcp, arc);
                    }
                    tracing::info!(
                        server = %server,
                        current = tools.len(),
                        removed = removed.len(),
                        "MCP 工具清单已刷新"
                    );
                    continue;
                }
                McpLifecycleEvent::Elicitation { event, respond } => {
                    // 顺序关键:先把 waiter 登记进会话级等待表,再发事件 ——
                    // 反过来的话,宿主可能在登记完成前就回执,回执会被当作
                    // 「无对应 waiter」丢弃,rmcp 请求只能等 TTL 才解绑。
                    let request_id = event.request_id.clone();
                    let server = event.server.clone();
                    elicitations.lock().insert(request_id.clone(), respond);
                    let ev = zhuye_protocol::Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        zhuye_protocol::EventMsg::McpElicitation(event),
                    );
                    if event_tx_clone.send(ev).await.is_err() {
                        // 宿主事件通道已关闭(会话退出中):立即按 cancel 了结,
                        // 不等 TTL,避免 MCP 子进程里挂着一个永远不会答的请求。
                        if let Some(tx) = elicitations.lock().remove(&request_id) {
                            let _ = tx.send(zhuye_protocol::McpElicitationResponse {
                                id: request_id.clone(),
                                action: "cancel".into(),
                                content: None,
                            });
                        }
                        break;
                    }
                    // 绝对死线兜底:与审批门同口径的 fail-closed —— 无人应答 /
                    // 客户端失联时统一按 cancel 了结,请求不会永久挂起。
                    let waiters = elicitations.clone();
                    let ttl = mcp_elicitation_ttl();
                    tokio::spawn(async move {
                        tokio::time::sleep(ttl).await;
                        if let Some(tx) = waiters.lock().remove(&request_id) {
                            tracing::warn!(
                                server = %server,
                                request_id = %request_id,
                                "MCP elicitation 未在 TTL 内获宿主裁决;按 cancel 了结"
                            );
                            let _ = tx.send(zhuye_protocol::McpElicitationResponse {
                                id: request_id.clone(),
                                action: "cancel".into(),
                                content: None,
                            });
                        }
                    });
                    continue;
                }
            };
            if event_tx_clone
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    msg,
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // 并发启动每个 server —— stdio spawn + initialize 网络 I/O 受限于
    // server 数通常 <10,tokio::spawn 足够轻量;每个 task 拿到 manager
    // 句柄直接注册 tool 到共享 ToolRegistry。
    let tools = registry;
    for cfg_shape in &configs {
        let cfg: McpServerConfig = McpServerConfig::from(cfg_shape.clone());
        let manager_clone = manager.clone();
        let tools_clone = tools.clone();
        // adapter 调用完成后 emit `McpToolInvoked`,与生命周期事件走同一
        // JSONL drainer 到 stdout(TUI / headless 消费者按 call_id 配对)。
        let invoked_tx = event_tx.clone();
        tokio::spawn(async move {
            match manager_clone.start_server(cfg.clone()).await {
                Ok(handle) => {
                    // 用**当前快照**而不是启动时那次列表的结果:工具列表刷新
                    // 可能与启动注册交错,快照才是最新清单。
                    let descriptors = manager_clone
                        .server_tool_snapshot(&cfg.name)
                        .await
                        .unwrap_or_else(|| handle.tools.clone());
                    for desc in &descriptors {
                        let adapter = McpToolAdapter::from_descriptor(
                            handle.inner.clone(),
                            desc,
                            &cfg.name,
                            cfg.timeout,
                            Some(invoked_tx.clone()),
                        );
                        let arc: Arc<dyn zhuye_tools::Tool> = Arc::new(adapter);
                        // v1.3:MCP 工具改走 `ToolSource::Mcp` + 安全 floor。
                        if !tools_clone
                            .register_if_absent_with_floor(zhuye_tools::ToolSource::Mcp, arc)
                        {
                            tracing::warn!(
                                tool = %desc.full_name,
                                "MCP tool name collision, skipped"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        server = %cfg.name,
                        error = %e,
                        "MCP server failed to start"
                    );
                }
            }
        });
    }
    tracing::info!(
        mcp_servers = configs.len(),
        "MCP bootstrap: spawning start tasks"
    );
    Some(manager)
}

/// `zhuye_mcp::McpTransport` → `zhuye_protocol::McpTransportMirror`。
pub(crate) fn transport_mirror_from_runtime(
    t: zhuye_mcp::McpTransport,
) -> zhuye_protocol::McpTransportMirror {
    match t {
        zhuye_mcp::McpTransport::Stdio => zhuye_protocol::McpTransportMirror::Stdio,
        zhuye_mcp::McpTransport::Http => zhuye_protocol::McpTransportMirror::Http,
        zhuye_mcp::McpTransport::Sse => zhuye_protocol::McpTransportMirror::Sse,
    }
}

/// v0.5: 启动 LSP server 集合并注册 `lsp` 工具。
///
/// 流程(完全镜像 `bootstrap_m6`):
/// 0. `lsp_plugin_disabled` = lsp 门控插件显式禁用(`[plugins]
///    .disabled_plugins` 含 "lsp")→ 整体关闭(见函数体注释)。
/// 1. 校验 `[lsp_servers]` 配置,失败 → warn + 整段跳过。
/// 2. 构造 `LspConnectionManager` + 内置 mpsc channel `internal_tx` →
///    `LspLifecycleEvent`,由后台 task 转成
///    `EventMsg::LspServerStarted/Failed` 推到 `event_tx`。
/// 3. 单例注册 `LspTool` 到 `ToolRegistry::Runtime`(`lsp` 走 single tool
///    + `action` enum 分派,不需要 per-method 注册)。
/// 4. 返回 `Arc<LspConnectionManager>`,给 reload task 用于 diff 重启(Phase B)。
///
/// 单 server 启动失败仅 warn,不阻塞其它 server 与 agent 启动。
pub(crate) async fn bootstrap_lsp(
    initial_cfg: &zhuye_config::ZhuyeConfig,
    event_tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    tools: Arc<ToolRegistry>,
    lsp_plugin_disabled: bool,
) -> Option<Arc<LspConnectionManager>> {
    // lsp 门控插件(默认关):激活始终需要 `[lsp_servers]` 定义(config
    // 路径,语义不变);插件承载**粗粒度开关** —— 显式禁用
    // (`[plugins].disabled_plugins` 含 "lsp")时即使有配置也整体关闭
    // (lsp 工具不注册、server 不启动)。插件启用是无独立效果的显式
    // 表态(无 [lsp_servers] 定义时本函数同样因空配置返回 None)。
    if lsp_plugin_disabled {
        tracing::info!("lsp plugin explicitly disabled; skipping LSP bootstrap");
        return None;
    }
    let configs = match initial_cfg.lsp_server_configs() {
        Ok(c) if c.is_empty() => return None,
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "LSP config invalid; skipping all LSP servers");
            return None;
        }
    };
    let (internal_tx, mut internal_rx) = tokio::sync::mpsc::channel::<LspLifecycleEvent>(32);
    let manager = Arc::new(LspConnectionManager::new(internal_tx));

    // 后台 task:internal event → protocol Event → event_tx。
    let event_tx_clone = event_tx;
    tokio::spawn(async move {
        while let Some(evt) = internal_rx.recv().await {
            let msg = match evt {
                LspLifecycleEvent::Started {
                    server,
                    methods,
                    language_ids,
                } => zhuye_protocol::EventMsg::LspServerStarted(
                    zhuye_protocol::LspServerStartedEvent {
                        server,
                        methods,
                        language_ids,
                    },
                ),
                LspLifecycleEvent::Failed {
                    server,
                    error,
                    will_retry,
                } => zhuye_protocol::EventMsg::LspServerFailed(
                    zhuye_protocol::LspServerFailedEvent {
                        server,
                        error,
                        will_retry,
                    },
                ),
                LspLifecycleEvent::Stopped { server: _ } => continue,
            };
            if event_tx_clone
                .send(zhuye_protocol::Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    msg,
                ))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // 单例 LspTool 注册(对照 exec/lib.rs:794 的 register_if_absent 调用)。
    let tool = Arc::new(LspTool::new(manager.clone()));
    // v1.3:走 `register_runtime_tool` 应用 Runtime 源安全 floor。
    tools.register_runtime_tool(tool);

    // 并发启动每个 server。
    for cfg_shape in &configs {
        let cfg: zhuye_lsp::LspServerConfig = match cfg_shape.clone().try_into() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "LSP config shape→strong-type conversion failed");
                continue;
            }
        };
        let mgr = manager.clone();
        tokio::spawn(async move {
            if let Err(e) = mgr.start_server(cfg).await {
                tracing::warn!(error = %e, "LSP server failed to start");
            }
        });
    }
    tracing::info!(
        lsp_servers = configs.len(),
        "LSP bootstrap: spawning start tasks"
    );
    Some(manager)
}

/// 读取先前 session 的 JSONL,重建适用于 `AgentThread` 继续运行的初始
/// 消息列表(工具调用对忠实重建,语义见 `zhuye_core::resume`)。
/// 返回(可能为空的)消息列表与匹配的 `ThreadId`。
pub(crate) async fn bootstrap_resume(thread_id_str: &str) -> anyhow::Result<ResumeBundle> {
    let parsed = uuid::Uuid::parse_str(thread_id_str)
        .map_err(|e| anyhow::anyhow!("invalid thread id '{thread_id_str}': {e}"))?;
    let tid = ThreadId(parsed);
    let base = zhuye_rollout::path::default_base();
    let records = zhuye_rollout::reader::replay(&base, tid).await?;

    // v1.x:记录 → ChatMessage 的映射抽到 `zhuye_core::resume`
    // (GUI 等非 exec 宿主复用同一语义;exec 只保留 uuid 解析 + replay 外壳)。
    let messages = zhuye_core::resume::records_to_preload(&records);
    // v1.x:提取 Prompt Snapshot(resume 恢复源;model 匹配校验在
    // bootstrap_resumed 激活槽时做)。
    let prompt_snapshot = zhuye_core::resume::last_prompt_snapshot(&records);
    // v1.x:输入守恒对账 —— 崩溃窗口里未完成 turn 的 user 输入。
    let unsettled_inputs = zhuye_core::resume::unsettled_input_turns(&records);
    let unsettled_tools = zhuye_core::resume::unsettled_tool_executions(&records);
    Ok(ResumeBundle {
        thread_id: tid,
        initial_messages: messages,
        prompt_snapshot,
        unsettled_inputs,
        unsettled_tools,
    })
}

/// [`bootstrap_resume`] 的结果:匹配的 `ThreadId` 与重建出的初始消息。
pub struct ResumeBundle {
    pub thread_id: ThreadId,
    pub initial_messages: Vec<zhuye_llm::ChatMessage>,
    /// v1.x:最后一条 Prompt Snapshot(`(model, system_json)`);无快照
    /// 为 `None`。激活条件(model 匹配 + 代际)由消费方判定。
    pub prompt_snapshot: Option<(String, serde_json::Value)>,
    /// v1.x:输入守恒对账 —— 崩溃窗口里未完成 turn 的 id(≤5 条)。
    /// 消费方据此显式告知「上次有输入未完成」,**永不自动重放**。
    pub unsettled_inputs: Vec<String>,
    /// 上次进程退出时尚未结清的工具执行。
    pub unsettled_tools: Vec<zhuye_protocol::ToolExecutionUncertainEvent>,
}

/// 无可用 LLM 客户端时使用的 fallback summarizer。始终报错,让
/// compactor 退回 smart_prune。
pub(crate) struct NoopSummarizer;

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

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::{ContentBlock, MessageRole, RolloutRecord, ThreadId, TurnId};

    /// `apply_active_tool_filter` 的三种组合语义。
    #[test]
    fn active_tool_filter_intersect_union_and_noop() {
        // 全空 → 原样返回(向后兼容)。
        let cfg = zhuye_config::ZhuyeConfig::default();
        let def = AgentDefinition::default();
        let out = apply_active_tool_filter(def, &cfg);
        assert!(out.tools.is_empty() && out.disallowed_tools.is_empty());

        // 白名单:定义层为空 → 直接采用。
        let mut cfg = zhuye_config::ZhuyeConfig::default();
        cfg.active.tools = vec!["get_weather".into(), "read".into()];
        let out = apply_active_tool_filter(AgentDefinition::default(), &cfg);
        assert_eq!(
            out.tools,
            vec!["get_weather".to_string(), "read".to_string()]
        );

        // 白名单:定义层已有 → 求交(取更严格者)。
        let def = AgentDefinition {
            tools: vec!["read".into(), "bash".into()],
            ..Default::default()
        };
        let out = apply_active_tool_filter(def, &cfg);
        assert_eq!(out.tools, vec!["read".to_string()]);

        // 黑名单:并集叠加,不重复。
        let cfg2 = zhuye_config::ZhuyeConfig {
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

    /// 构造一个临时 HOME,在其下 `.zhuye/sessions/<今天>/<tid>.jsonl` 写入
    /// 给定 records,返回 tid 字符串。`bootstrap_resume` 通过 `default_base()`
    /// 读 `$HOME/.zhuye/sessions`,因此临时 HOME 能隔离测试。
    fn write_session(records: &[RolloutRecord]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        // 找出 SessionMeta 拿 tid;若无则造一个。
        let tid = records
            .iter()
            .find_map(|r| match r {
                RolloutRecord::SessionMeta { session_id, .. } => Some(*session_id),
                _ => None,
            })
            .unwrap_or_else(ThreadId::new);
        let base = dir.path().join(".zhuye").join("sessions");
        let path = zhuye_rollout::path::session_path_at(&base, tid, chrono::Utc::now());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        for r in records {
            writeln!(f, "{}", serde_json::to_string(r).unwrap()).unwrap();
        }
        (dir, tid.0.to_string())
    }

    /// v1.2 P2:旧格式(Value::String)向后兼容 —— resume 仍能还原纯文本消息。
    #[tokio::test]
    async fn resume_legacy_string_format() {
        let tid = ThreadId::new();
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::Value::String("hi".into()),
            ),
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::Value::String("hello".into()),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            assert_eq!(bundle.initial_messages.len(), 2);
            // User → Text block
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::User(uc) => {
                    assert_eq!(uc.blocks.len(), 1);
                    match &uc.blocks[0] {
                        zhuye_llm::ContentBlock::Text { text } => assert_eq!(text, "hi"),
                        other => panic!("expected Text block, got {other:?}"),
                    }
                }
                other => panic!("expected User, got {other:?}"),
            }
            // Assistant → text field
            match &bundle.initial_messages[1] {
                zhuye_llm::ChatMessage::Assistant(ac) => {
                    assert_eq!(ac.text.as_deref(), Some("hello"));
                }
                other => panic!("expected Assistant, got {other:?}"),
            }
        })
        .await;
    }

    /// v1.2 P2:新格式(Value::Array ContentBlocks)—— user 消息完整还原。
    #[tokio::test]
    async fn resume_new_format_user_blocks() {
        let tid = ThreadId::new();
        let user_blocks = vec![ContentBlock::Text {
            text: "what is 2+2?".into(),
        }];
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::to_value(&user_blocks).unwrap(),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            assert_eq!(bundle.initial_messages.len(), 1);
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::User(uc) => {
                    assert_eq!(uc.blocks.len(), 1);
                    match &uc.blocks[0] {
                        zhuye_llm::ContentBlock::Text { text } => {
                            assert_eq!(text, "what is 2+2?")
                        }
                        other => panic!("expected Text block, got {other:?}"),
                    }
                }
                other => panic!("expected User, got {other:?}"),
            }
        })
        .await;
    }

    /// v1.2 P2:新格式 assistant —— Text + ToolUse + ToolResult 完整还原,
    /// 且 ToolResult 拆成独立 ChatMessage::Tool(provider 要求交替)。
    #[tokio::test]
    async fn resume_new_format_assistant_with_tool_calls() {
        let tid = ThreadId::new();
        let assistant_blocks = vec![
            ContentBlock::Text {
                text: "let me check".into(),
            },
            ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                args: serde_json::json!({"path": "/tmp/x"}),
            },
            ContentBlock::ToolResult {
                call_id: "call_1".into(),
                output: zhuye_protocol::ToolOutput {
                    content: vec![ContentBlock::Text {
                        text: "file contents".into(),
                    }],
                    is_error: false,
                    metadata: serde_json::Value::Null,
                    elapsed_ms: 0,
                },
            },
        ];
        let records = vec![
            RolloutRecord::SessionMeta {
                session_id: tid,
                model: "m".into(),
                parent_session_id: None,
                started_at: chrono::Utc::now(),
                workspace: None,
            },
            RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::to_value(&assistant_blocks).unwrap(),
            ),
        ];
        let (_guard, id) = write_session(&records);
        let home = _guard.path().to_path_buf();
        with_isolated_home(&home, || async move {
            let bundle = bootstrap_resume(&id).await.unwrap();
            // ToolResult 拆出独立 Tool 消息,所以是 2 条:Assistant(含 tool_calls) + Tool
            assert_eq!(
                bundle.initial_messages.len(),
                2,
                "got {:?}",
                bundle.initial_messages
            );
            // 第一条:Assistant,含 text + tool_calls
            match &bundle.initial_messages[0] {
                zhuye_llm::ChatMessage::Assistant(ac) => {
                    assert_eq!(ac.text.as_deref(), Some("let me check"));
                    assert_eq!(ac.tool_calls.len(), 1);
                    assert_eq!(ac.tool_calls[0].id, "call_1");
                    assert_eq!(ac.tool_calls[0].name, "read_file");
                }
                other => panic!("expected Assistant, got {other:?}"),
            }
            // 第二条:Tool(ToolResult),call_id 配对
            match &bundle.initial_messages[1] {
                zhuye_llm::ChatMessage::Tool(tr) => {
                    assert_eq!(tr.call_id, "call_1");
                    assert!(!tr.is_error);
                }
                other => panic!("expected Tool, got {other:?}"),
            }
        })
        .await;
    }

    /// resume 测试改写全局 `HOME` 隔离 session 目录,并行执行会互相踩
    /// (`bootstrap_resume` 读到别的测试的临时 HOME → 0 条消息)。
    /// 互斥锁把这三个测试串行化;结束时还原原 HOME。用 tokio Mutex:
    /// 锁要横跨测试体的 await 点,std Mutex 会触发
    /// `clippy::await_holding_lock`。
    static HOME_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn with_isolated_home<F, Fut>(home: &std::path::Path, f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lock = HOME_MUTEX.lock().await;
        let orig = std::env::var("HOME").ok();
        let orig_zhuye = std::env::var("ZHUYE_HOME").ok();
        // SAFETY: 已持锁串行化;测试 runtime 为 current_thread,
        // 无其他线程在本测试改写 HOME 期间读取。
        // rollout 默认目录优先读 ZHUYE_HOME。只改 HOME 时,CI 若已设
        // ZHUYE_HOME,resume 会读到另一个空目录,消息变成空列表。
        unsafe {
            std::env::set_var("HOME", home);
            std::env::remove_var("ZHUYE_HOME");
        }
        f().await;
        // SAFETY: 同上,仍持锁。
        unsafe {
            match orig {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match orig_zhuye {
                Some(h) => std::env::set_var("ZHUYE_HOME", h),
                None => std::env::remove_var("ZHUYE_HOME"),
            }
        }
    }
}
