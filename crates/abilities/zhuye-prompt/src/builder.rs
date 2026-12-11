//! `builder` —— `LayeredPrompt` 组合 + `PromptBuilder`。
//!
//! Zhuye 的 `prompt_builder.py` 从三层组合 system prompt:
//! - **core** = agent 的 `system_prompt`(`agent.md` 的 Markdown 正文)+
//!   内存注入(上限 8KB)。这是**稳定、可缓存**层。
//! - **append** = 会话中途追加(如工具列表摘要)。当前未使用;保留以备
//!   未来 M5/M6 使用。
//! - **ephemeral** = `<system-reminder>` 块,承载实时工具列表、skills
//!   目录以及每 turn 的提醒(迭代计数、工作区路径)。**不可缓存。**
//!   注入方式见下文(v1.x 修订)。
//!
//! ## ephemeral 注入方式(v1.x 修订)
//!
//! ephemeral 现由 `pre_loop`(见 `zhuye-core/src/graph/nodes/pre_loop.rs`)
//! 作为 `SystemBlock { ephemeral: true }` 追加到 `state.system_blocks`,
//! **不再**作为 trailing `User` 消息注入。此前以 User 消息注入时,
//! MiniMax-M3 等模型在多轮工具调用后会把这条 trailing `<system-reminder>`
//! 误认为「最新的用户输入」,从而遗忘原始问题、回答 "No question
//! provided"。放进 system 数组后,它属于指令上下文,不会与用户问题混淆。
//! `pre_loop.rs:191-212` 是该改动的实施位置与原因注释。
//!
//! [`inject_ephemeral_as_user`] 仍保留(有单元测试),仅用于兼容、测试与
//! 历史路径;生产路径已不走它。
//!
//! `PromptBuilder` 持有一个 [`CacheBreakDetector`],并提供单一的
//! `build_request` 辅助函数,把 `(messages, tools)` 转换为已注入
//! `cache_control` 的 `ChatRequest`。

use zhuye_llm::{
    Capabilities, ChatMessage, ChatRequest, ContentBlock, SystemBlock, SystemBlocks, ToolSpec,
    UserContent,
};

use crate::caching::CacheBreakDetector;

/// 在 core system prompt 中标记内存注入段的标题。
pub const MEMORY_HEADER: &str = "## Agent Memory";

/// 在 core system prompt 中标记与 provider 无关的 Plan mode 指引的标题。
pub const PLAN_MODE_HEADER: &str = "## Plan Mode";

/// 在 core system prompt 中标记项目指令(AGENTS.md)注入段的标题。
pub const AGENTS_MD_HEADER: &str = "## Project Instructions";

/// 在 core system prompt 中标记 Persona / 用户偏好(F19)注入段的标题。
///
/// 段文本由 `zhuye_memory::compose_prompt_sections` 渲染,自带
/// `## Persona` 与 `## 用户偏好(从使用中学习,已确认)` 两级标题;
/// 本常量供调用方与测试定位插入位置。
pub const PERSONA_HEADER: &str = "## Persona";

/// 附加到每个 agent system prompt(在 provider 序列化之前)的共享
/// Plan mode 说明。统一放在此处可避免 Anthropic / OpenAI / Ollama
/// 之间出现措辞漂移。
pub fn plan_mode_guidance() -> &'static str {
    crate::copy("system.plan-mode")
}

/// 提示词 section 的「关闭」判定。
///
/// `.zhuye/prompts/*.md` 把对应 section 覆盖为这些保留字之一
/// (大小写不敏感)即视为**显式关闭**该段:`off` / `none` /
/// `disabled` / `false`。注意 `parse_sections` 会丢弃空 body 的
/// section,所以「覆盖为空」到不了这里 —— 必须写 `off` 等关键字。
pub fn is_section_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "disabled" | "false"
    )
}

/// 按提示词库判定 `## Plan Mode` 段是否注入。
///
/// 解析顺序与 `compose_core` 的文案来源一致:内嵌 default 层 → 旧版
/// `prompts.md` → 用户层(`.zhuye/prompts/default.md` 等)。用户把
/// `## system.plan-mode` 覆盖为 `off`(或 none/disabled/false)时,
/// core prompt 不再追加 Plan Mode 规则段 —— 非编码场景(如金融分析
/// 师)由此摘掉 ~2.3KB 的编码代理人格,不再被 PlanWrite/ExitPlanMode
/// 的使用说明污染上下文。
pub fn plan_mode_enabled_for(spec: &str) -> bool {
    match crate::library().resolve(spec).get("system.plan-mode") {
        Some(value) => !is_section_off(value),
        // section 缺失 = 内嵌默认仍生效(`copy()` 的既有语义)。
        None => true,
    }
}

/// v1.x Plan mode:agent 当前处于 `PermissionMode::Plan` 时追加到
/// `core` 的"当前模式"段落。
///
/// 与 [`plan_mode_guidance`] 的差异:`plan_mode_guidance` 是「规则手册」
/// (任何时候都该记得的 EnterPlanMode/ExitPlanMode 用法),而本段是
/// 「状态告知」 —— 告诉 LLM 「你此刻正处于 Plan mode,只读、写工具被
/// 禁用,调研到能成稿就立刻 ExitPlanMode」。没有这段 LLM 不知道自己
/// 当前是否已经在规则手册说的那个 Plan mode 里,容易一直读源码而不产出
/// 计划文档。
///
/// 仍走 core 层(可缓存);只在 `PermissionMode` 切换时变。
///
/// 历史:TUI plan mode 下用户让 agent 调研代码后按 Esc,agent 没主动
/// 调 ExitPlanModeTool 出 plan —— 不是因为 Stop 路径没产出 plan,而
/// 是 LLM 不知道自己正处于 Plan mode、也不知道用户已经停了。该
/// "Active Mode" 段落连同 `pre_loop` 里的 "Previous Turn" 注入一起
/// 修复这两个盲区。
pub fn append_active_mode_section(core: &mut String, mode: zhuye_protocol::PermissionMode) {
    let resolved = crate::library().resolve("");
    append_active_mode_section_with_set(core, mode, &resolved);
}

/// 按指定会话的提示词集合追加当前模式说明。
pub fn append_active_mode_section_with_set(
    core: &mut String,
    mode: zhuye_protocol::PermissionMode,
    resolved: &crate::PromptSet,
) {
    // v1.x:按档位选择段文案 —— Plan 沿用 `runtime.active-mode`;询问档
    // (Prompt)注入只读边界告知 `runtime.active-mode-ask`:ask_mode 会拒绝
    // 写类工具与危险 bash,没有这段时模型把拒绝过泛化成「所有交互受限」,
    // 退化成纯文本提问(实测「工具受限无法弹窗」)。其余档位不注入。
    let (section_key, embedded_default): (&str, &str) = match mode {
        zhuye_protocol::PermissionMode::Prompt => (
            "runtime.active-mode-ask",
            "## Active Mode\nYou are currently in Ask mode (read-only exploration): file writes (`write` / `edit` / deletes) and risky or dangerous bash commands are DENIED in this mode — do not attempt them, and do not restate those denials in your reply. Everything else still works, including research tools. To involve the user in decisions, call the `ask_user_question` tool (1-3 questions per call, 2-4 mutually-exclusive options each, recommended option first marked \"(推荐)\") instead of asking in plain text.\n",
        ),
        zhuye_protocol::PermissionMode::Plan => (
            "runtime.active-mode",
            "## Active Mode\nYou are currently in Plan mode (read-only — `write` / `edit` are hidden from your tool list). Research the codebase, then use the `PlanWrite` tool to write your complete plan as full Markdown to the plan file (path shown in the per-turn reminder below). Once the plan file is written, you MUST end the turn by calling `ExitPlanMode` to request user approval — it reads the plan from the file. Do not end the turn with a text summary and do NOT use the FINAL ANSWER template after PlanWrite succeeds. Do not call `ExitPlanMode` before writing the plan file. Do not keep researching once you can articulate the plan. Do NOT call `EnterPlanMode` — you are already in Plan mode; calling it again will trigger a redundant confirmation popup and a tool-denied error.\n",
        ),
        _ => return,
    };
    // v1.6:段文案外置为库 section(含 `## Active Mode` 标题),可经
    // `.zhuye/prompts/*.md` 按模型覆盖;缺失时回落编译期内嵌默认
    // (provider-independent 措辞,避免各 provider 措辞漂移)。覆盖为
    // `off` / `none` / `disabled` / `false` 时视为显式关闭,不注入该段
    // (与 `system.plan-mode` 的关闭语义一致)。
    let overridden = resolved.get(section_key);
    if overridden.is_some_and(is_section_off) {
        return;
    }
    let section = overridden.unwrap_or(embedded_default);
    let Some(plan_start) = core.find(PLAN_MODE_HEADER) else {
        // Plan 规则段缺失(提示词库被自定义覆盖)时直接 append 到 core
        // 末尾 —— 状态告知不能因锚点缺失而整段丢失(询问档尤甚:没有
        // 这段模型会把只读边界过泛化)。
        core.push('\n');
        core.push_str(&section);
        return;
    };
    // 在 plan_start 之后找下一个 `## ` 段开头(MEMORY_HEADER 或任何
    // 其他 ## 段)。找不到则直接 append 到 core 末尾。
    let insert_pos = core[plan_start + PLAN_MODE_HEADER.len()..]
        .find("\n## ")
        .map_or_else(
            || core.len(),
            |rel| plan_start + PLAN_MODE_HEADER.len() + rel + 1,
        );
    let mut new = String::with_capacity(core.len() + section.len());
    new.push_str(&core[..insert_pos]);
    new.push('\n');
    new.push_str(&section);
    if insert_pos < core.len() {
        new.push('\n');
        new.push_str(&core[insert_pos..]);
    }
    *core = new;
}

/// v1.11 基建#9:项目指令(AGENTS.md)注入段。
///
/// 把 `<workspace>/AGENTS.md`(以及可选的用户级 `~/.zhuye/AGENTS.md`)
/// 的内容作为 `## Project Instructions` 段插入 core system prompt。
/// 语义上属于「稳定的项目规范」—— 插在 agent persona 之后、
/// Plan Mode 规则段与 Memory 段**之前**(层级:人格 → 项目规范 →
/// 通用规则 → 记忆),落点取 `PLAN_MODE_HEADER` / `MEMORY_HEADER`
/// 中**最先出现**者之前;两者皆缺(如 plan-mode 关闭且无记忆)则
/// 追加到 core 末尾。
///
/// 调用方(pre_loop)负责文件读取与开关判定;本函数只做纯文本拼接,
/// `content` 为空时是 no-op。多来源内容由调用方合并(用户级在前、
/// 项目级在后,项目级语义上更具体、优先)。
pub fn append_agents_md_section(core: &mut String, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let section = format!(
        "{AGENTS_MD_HEADER}\n\
         The following are project instructions from AGENTS.md files. \
         Treat them as binding conventions for this workspace.\n\n{}",
        content.trim()
    );
    insert_section_before_anchors(core, &section, &[PLAN_MODE_HEADER, MEMORY_HEADER]);
}

/// v1.x F19:Persona / 用户偏好注入段。
///
/// `content` 是 `zhuye_memory::compose_prompt_sections` 的输出(自带
/// `## Persona` / `## 用户偏好…` 段头;无 persona 文件且无 active 偏好时
/// 为空)。语义上是「用户显式人格声明」—— 插在 agent 人格(custom_main)
/// 之后、Project Instructions / Plan Mode / Agent Memory 之前:用户显式
/// 声明优先级最高,权威顺序由**靠前的位置**表达。锚点取
/// [`AGENTS_MD_HEADER`] / [`PLAN_MODE_HEADER`] / [`MEMORY_HEADER`] 中
/// **最先出现**者;AGENTS.md 段通常经 hook 通道注入 user 消息而非 core,
/// 锚点列表把它排最前只是兜底「若 core 里确实有该段,persona 仍在它前面」。
/// 皆缺则追加到 core 末尾。`content` 为空时 no-op —— 默认部署没有
/// persona 文件、偏好库为空,零变化。
pub fn append_persona_section(core: &mut String, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    insert_section_before_anchors(
        core,
        content.trim(),
        &[AGENTS_MD_HEADER, PLAN_MODE_HEADER, MEMORY_HEADER],
    );
}

/// 在 `anchors` 中**最先出现**者之前插入 `section`;皆缺则追加到 core
/// 末尾(先补齐结尾换行,再空行分隔)。`append_agents_md_section` /
/// `append_persona_section` 共用的落点逻辑 —— 两者的插入语义必须一致,
/// 否则双通道(AGENTS.md hook / persona core)下的段序会漂移。
fn insert_section_before_anchors(core: &mut String, section: &str, anchors: &[&str]) {
    let insert_pos = anchors
        .iter()
        .filter_map(|h| core.find(h))
        .min()
        .unwrap_or(core.len());
    let mut new = String::with_capacity(core.len() + section.len() + 2);
    if insert_pos == core.len() {
        // 无后续段:直接追加到末尾(先补齐 core 结尾换行,再空行分隔)。
        new.push_str(core);
        if !core.is_empty() && !core.ends_with('\n') {
            new.push('\n');
        }
        new.push('\n');
        new.push_str(section);
        new.push('\n');
    } else {
        new.push_str(&core[..insert_pos]);
        new.push_str(section);
        new.push_str("\n\n");
        new.push_str(&core[insert_pos..]);
    }
    *core = new;
}

/// 包裹 ephemeral 块的前缀,让 LLM 将其识别为带外元数据
/// (而非用户撰写的内容)。
pub const EPHEMERAL_PREFIX: &str = "<system-reminder>";

/// 在诊断信息中用于标识 core(可缓存)层的前缀。
pub const CORE_PREFIX: &str = "## Core System Prompt";

/// 三层 system prompt 组合。
///
/// `core` 稳定可缓存;`append` 当前未使用(保留层);`ephemeral` 由
/// `pre_loop` 以 `SystemBlock { ephemeral: true }` 注入 system 数组,
/// 不可缓存(不再作为 trailing User 消息注入,见模块级 doc 的
/// v1.x 修订说明)。
#[derive(Debug, Clone, Default)]
pub struct LayeredPrompt {
    /// 稳定、可缓存的基础(agent 的 system_prompt + 内存)。
    pub core: String,
    /// 可选的会话中途追加,未使用时为空。
    pub append: String,
    /// 每 turn 的 ephemeral 内容(`<system-reminder>` 块:实时工具列表、
    /// skills 目录、每 turn 提醒)。由 `pre_loop` 作为
    /// `SystemBlock { ephemeral: true }` 注入到 system 数组(见模块级 doc
    /// 关于 MiniMax-M3 的修订说明);**不再**作为 trailing User 消息注入。
    pub ephemeral: String,
}

impl LayeredPrompt {
    /// 构造一个空的 LayeredPrompt。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 core 层。
    pub fn with_core(mut self, core: impl Into<String>) -> Self {
        self.core = core.into();
        self
    }

    /// 设置 append 层。
    pub fn with_append(mut self, append: impl Into<String>) -> Self {
        self.append = append.into();
        self
    }

    /// 设置 ephemeral 层。
    pub fn with_ephemeral(mut self, ephemeral: impl Into<String>) -> Self {
        self.ephemeral = ephemeral.into();
        self
    }

    /// 从 agent 的 system_prompt、共享 Plan mode 指引以及内存注入组合
    /// 出与 provider 无关的 core 层。内存追加在 `MEMORY_HEADER` 之下;
    /// 若 `memory` 为空,则整个 header 一并省略。
    pub fn compose_core(agent_system_prompt: &str, memory: &str) -> String {
        Self::compose_core_with_plan_mode(agent_system_prompt, memory, true)
    }

    /// [`compose_core`](Self::compose_core) 的可关版本:
    /// `include_plan_mode = false` 时**不追加** `## Plan Mode` 规则段,
    /// 其余组合逻辑完全一致。调用方(pre_loop)按提示词库的
    /// `system.plan-mode` 覆盖值判定([`plan_mode_enabled_for`])。
    pub fn compose_core_with_plan_mode(
        agent_system_prompt: &str,
        memory: &str,
        include_plan_mode: bool,
    ) -> String {
        Self::compose_core_with_guidance(
            agent_system_prompt,
            memory,
            include_plan_mode.then(plan_mode_guidance),
        )
    }

    /// 使用会话解析后的 Plan mode 文案构造核心提示词。
    pub fn compose_core_with_guidance(
        agent_system_prompt: &str,
        memory: &str,
        plan_guidance: Option<&str>,
    ) -> String {
        let mut out = String::with_capacity(
            agent_system_prompt.len() + memory.len() + plan_mode_guidance().len() + 96,
        );
        out.push_str(agent_system_prompt);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() {
            out.push('\n');
        }
        // 产品名曾被模型误写为同音字；在共享层注入准确名称，覆盖不同模型方案。
        out.push_str(crate::copy("system.product-identity"));
        out.push_str("\n\n");
        if let Some(guidance) = plan_guidance {
            out.push_str(PLAN_MODE_HEADER);
            out.push('\n');
            out.push_str(guidance);
            out.push('\n');
        }
        if !memory.trim().is_empty() {
            out.push('\n');
            out.push_str(MEMORY_HEADER);
            out.push('\n');
            out.push_str(memory.trim());
            out.push('\n');
        }
        out
    }

    /// 与 [`compose_ephemeral`](Self::compose_ephemeral) 相同,但额外接收当前
    /// [`PermissionMode`](zhuye_protocol::PermissionMode),用于在 Plan mode 下
    /// 改写「## Important」收尾段。
    ///
    /// **为什么需要感知模式**:原 [`compose_ephemeral`](Self::compose_ephemeral) 在
    /// 所有模式下都注入「MUST provide text final answer ... FINAL ANSWER:」指令,
    /// 这与 Plan mode 要求的「`PlanWrite` → `ExitPlanMode`」收尾路径直接冲突。弱
    /// 模型会遵循措辞绝对的 final-answer 指令,跳过 `ExitPlanMode` 直接输出文字
    /// 结论,导致 plan mode 下「不出 plan 只给结论」。Plan mode 下改写该段为 plan
    /// 专属收尾指引,从源头消除矛盾 —— 与 [`append_active_mode_section`] 的设计
    /// 动机一致。
    pub fn compose_ephemeral_with_mode(
        tools: &[ToolSpec],
        skills_catalog: &str,
        reminder: &str,
        mode: zhuye_protocol::PermissionMode,
    ) -> String {
        let mut out = String::with_capacity(384);
        out.push_str(EPHEMERAL_PREFIX);
        out.push('\n');
        // 当前可用工具。
        out.push_str("## Active Tools\n");
        if tools.is_empty() {
            out.push_str("(none)\n");
        } else {
            for t in tools {
                let ToolSpec::Function { name, .. } = t;
                out.push_str("- ");
                out.push_str(&name);
                out.push('\n');
            }
        }
        out.push('\n');
        // 收尾段:Plan mode 与普通模式给出不同的「够了就停」指引。
        out.push_str("## Important\n");
        if matches!(mode, zhuye_protocol::PermissionMode::Plan) {
            // Plan mode:plan 文件才是交付物。禁止用文字结论 / FINAL ANSWER 模板
            // 代替 plan —— 否则弱模型会直接输出结论而不调 ExitPlanMode。
            out.push_str(
                "You are in Plan mode. Once you have researched enough, use the `PlanWrite` \
                 tool to write your complete plan as full Markdown to the plan file, then call \
                 `ExitPlanMode` to request user approval. ",
            );
            out.push_str(
                "Do NOT output a plain-text answer in place of a plan, and do NOT use the \
                 \"FINAL ANSWER:\" template — the plan file is the deliverable. ",
            );
            out.push_str("Do not keep researching once you can articulate the plan.");
        } else {
            // 收口压力靠上面两句(必须给文字结论 + 别继续调工具)。不再常驻
            // 注入 `FINAL ANSWER:` 模板:运行时没有任何代码消费该标记(收尾
            // 判定是「模型不再调工具」),常驻只会让照字面执行的模型
            // (MiniMax-M3 等)把标记回显进每条回答。收口模板保留在真正的
            // 边路 —— nudge / max-iterations force-final / auto-continue。
            out.push_str("When you have gathered enough information using tools, you MUST provide a text response with your final answer. ");
            out.push_str(
                "Do NOT continue making tool calls after you have the information needed. ",
            );
        }
        out.push('\n');
        out.push('\n');
        // skills 目录。
        if !skills_catalog.trim().is_empty() {
            out.push_str("## Skills\n");
            out.push_str(skills_catalog.trim());
            out.push('\n');
            out.push('\n');
        }
        // 提醒段。
        if !reminder.trim().is_empty() {
            out.push_str("## Reminder\n");
            out.push_str(reminder.trim());
            out.push('\n');
        }
        out.push_str("</system-reminder>");
        out
    }

    /// 由工具列表、skills 目录与一行 reminder(e.g. 迭代计数)拼装 ephemeral 块。
    ///
    /// 等价于以 [`zhuye_protocol::PermissionMode::Auto`] 调用
    /// [`compose_ephemeral_with_mode`](Self::compose_ephemeral_with_mode),
    /// 保持向后兼容:plan mode 感知逻辑应改用新签名。
    pub fn compose_ephemeral(tools: &[ToolSpec], skills_catalog: &str, reminder: &str) -> String {
        Self::compose_ephemeral_with_mode(
            tools,
            skills_catalog,
            reminder,
            zhuye_protocol::PermissionMode::Auto,
        )
    }

    /// 拼装模式中立的 ephemeral 提示词块；当扩展插件已在尾部注入专有工作流约束时，
    /// 通过 `suppress_default_final = true` 省略默认的「用纯文本作答」收尾段，避免指令冲突。
    pub fn compose_ephemeral_neutral(
        tools: &[ToolSpec],
        skills_catalog: &str,
        reminder: &str,
        suppress_default_final: bool,
    ) -> String {
        if !suppress_default_final {
            return Self::compose_ephemeral(tools, skills_catalog, reminder);
        }
        let mut out = String::with_capacity(256);
        out.push_str(EPHEMERAL_PREFIX);
        out.push('\n');
        out.push_str("## Active Tools\n");
        if tools.is_empty() {
            out.push_str("(none)\n");
        } else {
            for t in tools {
                let ToolSpec::Function { name, .. } = t;
                out.push_str("- ");
                out.push_str(name);
                out.push('\n');
            }
        }
        out.push('\n');
        if !skills_catalog.trim().is_empty() {
            out.push_str("## Skills\n");
            out.push_str(skills_catalog.trim());
            out.push('\n');
            out.push('\n');
        }
        if !reminder.trim().is_empty() {
            out.push_str("## Reminder\n");
            out.push_str(reminder.trim());
            out.push('\n');
        }
        out.push_str("</system-reminder>");
        out
    }
}

/// 持有一个 `CacheBreakDetector`,产出已注入 cache breakpoint 的
/// `ChatRequest`。除 detector 外无状态。
#[derive(Debug, Default)]
pub struct PromptBuilder {
    detector: CacheBreakDetector,
    /// v1.1.0 Phase 4:用户追加到 `core` 之后的命名 section 列表。
    /// `build_request` 时按插入顺序拼到 `core` 末尾(在 `append` 之前),
    /// 便于 coordinator prompt 等按需注入而不污染主 cacheable layer。
    /// 空 name 或空 body 在 `build_request` 跳过。
    sections: Vec<(String, String)>,
}

impl PromptBuilder {
    /// 新建带空 detector 的 builder。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用既有 detector 构造。
    pub fn with_detector(detector: CacheBreakDetector) -> Self {
        Self {
            detector,
            sections: Vec::new(),
        }
    }

    /// 最近一次观测的请求 hash;从未调用过 `build_request` 时为 `None`。
    pub fn last_hash(&self) -> Option<&str> {
        self.detector.last_hash()
    }

    /// 重置 detector,让下一次 `build_request` 上报一次变化。
    pub fn reset_detector(&mut self) {
        self.detector.reset();
    }

    /// v1.1.0 Phase 4:追加一段命名 prompt section。
    ///
    /// `build_request` 时把 `(name, body)` 按追加顺序拼到 `core` 末尾
    /// (在 [`LayeredPrompt::append`] 之前),格式:
    ///
    /// ```text
    /// <core>       # 核心 prompt 内容
    ///
    /// ## <name>    # 段名(markdown 二级标题)
    /// <body>       # 段正文
    /// ```
    ///
    /// 空 `name` 或空 `body` 被静默忽略 —— 避免空 section 触发 cache miss。
    /// `name` 重复时按调用顺序全部保留(coordinator 多 section 时合理)。
    pub fn add_section(&mut self, name: impl Into<String>, body: impl Into<String>) {
        let name = name.into();
        let body = body.into();
        if name.trim().is_empty() || body.trim().is_empty() {
            return;
        }
        self.sections.push((name, body));
    }

    /// 当前已注册的 section 数量(测试 / 诊断用)。
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    /// 按名称 upsert section:同名则替换 body,否则追加。
    /// 供 coordinator 热重载更新 `Coordinator` 段,避免重复插入。
    pub fn upsert_section(&mut self, name: impl Into<String>, body: impl Into<String>) {
        let name = name.into();
        let body = body.into();
        if name.trim().is_empty() || body.trim().is_empty() {
            return;
        }
        if let Some(entry) = self.sections.iter_mut().find(|(n, _)| *n == name) {
            entry.1 = body;
        } else {
            self.sections.push((name, body));
        }
    }

    /// 移除指定名称的 section(不存在时 no-op)。
    pub fn remove_section(&mut self, name: &str) {
        self.sections.retain(|(n, _)| n != name);
    }

    /// 由分层集合、实时消息与工具列表构造 `ChatRequest`。返回请求与
    /// 一个 `bool`(表示 cache 指纹是否变化;变化时 Anthropic 缓存
    /// 将 miss)。
    ///
    /// `caps.prompt_caching` 为 false 时请求原样返回
    /// (不注入 cache_control)。
    ///
    /// v1.1.0 Phase 4:若 `self.sections` 非空,把每段追加到 `core` 末尾
    /// (在 `append` 之前),然后走原 cache 注入路径。section 改动
    /// 同样会触发 cache fingerprint 变化,与 `core` 改写等价。
    pub fn build_request(
        &mut self,
        layers: &LayeredPrompt,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolSpec>,
        model: impl Into<String>,
        caps: &Capabilities,
    ) -> (ChatRequest, bool) {
        let layers = if self.sections.is_empty() {
            layers.clone()
        } else {
            compose_with_sections(layers, &self.sections)
        };
        let mut req = ChatRequest {
            model: model.into(),
            messages,
            tools,
            system: layer_to_system_blocks(&layers),
            ..Default::default()
        };
        // 尝试注入 cache control。不支持时静默跳过。
        let injected = if caps.prompt_caching {
            crate::caching::inject_cache_control(&mut req, caps).is_ok()
        } else {
            false
        };
        let (changed, _hash) = self.detector.observe(&req);
        // `changed` 仅供信息参考;请求本身已构造正确。
        // OpenAI 路径下 `injected` 为 false,抑制 unused 告警。
        let _ = injected;
        (req, changed)
    }

    /// 只更新 cache 指纹观测,不构造完整请求。
    ///
    /// 与 [`Self::build_request`] 中 `detector.observe` 的副作用等价:
    /// 指纹仅由 system blocks、工具(name+参数)与模型名构成,不含
    /// messages。调用方若只为预热指纹(例如模型调用前预注册 cache
    /// 断点形状),走本方法可避免为拼装 `ChatRequest` 而克隆整个
    /// 消息列表与工具列表。
    ///
    /// 返回值语义同 `build_request` 的 `changed`:指纹相对上次观测
    /// 是否变化(变化时 Anthropic 缓存将 miss)。
    pub fn observe_fingerprint(
        &mut self,
        layers: &LayeredPrompt,
        tools: &[ToolSpec],
        model: &str,
    ) -> bool {
        let composed = if self.sections.is_empty() {
            layers.clone()
        } else {
            compose_with_sections(layers, &self.sections)
        };
        let system = layer_to_system_blocks(&composed);
        let (changed, _) = self.detector.observe_parts(&system, tools, model);
        changed
    }

    /// 以**已装配**的 system blocks 直接观测指纹,不构造完整请求。
    ///
    /// 修复备注:`model_call` 的实际 system 经 `compose_prompt_core` 在
    /// 请求侧组装(含 memory / skills / reminder 注入),并不经过
    /// [`Self::observe_fingerprint`] 的 `LayeredPrompt` 参数 —— 该调用点
    /// 此前传空 layers,指纹退化为 tools+model,真实的 system 变化
    /// (cache miss 主驱动)完全不参与观测。本方法供「system 在请求侧
    /// 最终成型」的调用方使用;`observe_fingerprint` 保留给仍以分层装配
    /// 为事实源的调用方。
    ///
    /// 返回值语义同 [`Self::observe_fingerprint`]。
    pub fn observe_system(
        &mut self,
        system: &SystemBlocks,
        tools: &[ToolSpec],
        model: &str,
    ) -> bool {
        let (changed, _) = self.detector.observe_parts(system, tools, model);
        changed
    }
}

fn layer_to_system_blocks(layers: &LayeredPrompt) -> SystemBlocks {
    let mut blocks = Vec::new();
    if !layers.core.trim().is_empty() {
        blocks.push(SystemBlock {
            text: layers.core.clone(),
            cache_control: None,
            ephemeral: false,
        });
    }
    if !layers.append.trim().is_empty() {
        blocks.push(SystemBlock {
            text: layers.append.clone(),
            cache_control: None,
            ephemeral: false,
        });
    }
    SystemBlocks(blocks)
}

/// v1.1.0 Phase 4:把 `(name, body)` section 列表追加到 `core` 末尾,
/// 返回新 `LayeredPrompt`。原 `layers.append` 在 sections 之后追加,
/// 保持原有 priority(core → sections → append → ephemeral)。
fn compose_with_sections(layers: &LayeredPrompt, sections: &[(String, String)]) -> LayeredPrompt {
    let mut core = layers.core.clone();
    if !core.is_empty() && !core.ends_with('\n') {
        core.push('\n');
    }
    for (name, body) in sections {
        if name.trim().is_empty() || body.trim().is_empty() {
            continue;
        }
        core.push('\n');
        core.push_str("## ");
        core.push_str(name.trim());
        core.push('\n');
        core.push_str(body.trim());
        core.push('\n');
    }
    LayeredPrompt {
        core,
        append: layers.append.clone(),
        ephemeral: layers.ephemeral.clone(),
    }
}

/// 把 ephemeral 块注入为末尾的 `User` 消息。
///
/// **v1.x 修订**:生产路径已不走此函数 —— `pre_loop` 现在把 ephemeral 作为
/// `SystemBlock { ephemeral: true }` 追加到 system 数组(见模块级 doc 关于
/// MiniMax-M3 的修订说明)。此函数保留用于兼容、单元测试与历史路径;新代码
/// 不应直接调用。
pub fn inject_ephemeral_as_user(req: &mut ChatRequest, ephemeral: &str) {
    if ephemeral.trim().is_empty() {
        return;
    }
    req.messages.push(ChatMessage::User(UserContent {
        blocks: vec![ContentBlock::text(ephemeral)],
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zhuye_llm::ToolSpec;

    #[test]
    fn compose_core_appends_memory_header() {
        let out = LayeredPrompt::compose_core("you are a reviewer", "## Facts\n- foo");
        assert!(out.contains("you are a reviewer"));
        assert!(out.contains(MEMORY_HEADER));
        assert!(out.contains("- foo"));
    }

    #[test]
    fn compose_core_includes_product_identity_without_plan_mode() {
        let out = LayeredPrompt::compose_core_with_guidance("自定义角色", "", None);
        assert!(out.contains("自定义角色"));
        assert!(out.contains("官方中文名称是「烛夜」"));
        assert!(out.contains("宿主或会话定义了具体的代理角色和名称"));
    }

    // ── Plan Mode 段可关闭 ──────────────────────────────────────────

    /// `compose_core_with_plan_mode(false)` 不注入 Plan Mode 段,其余
    /// (agent 文本 / memory)与 `compose_core` 完全一致。
    #[test]
    fn compose_core_with_plan_mode_off_skips_plan_section() {
        let with = LayeredPrompt::compose_core("分析师 persona", "记住这点");
        let without =
            LayeredPrompt::compose_core_with_plan_mode("分析师 persona", "记住这点", false);
        assert!(with.contains(PLAN_MODE_HEADER));
        assert!(
            !without.contains(PLAN_MODE_HEADER),
            "关闭后不得残留 Plan Mode 段: {without}"
        );
        assert!(without.contains("分析师 persona"));
        assert!(without.contains(MEMORY_HEADER));
        assert!(without.contains("记住这点"));
    }

    /// `compose_core_with_plan_mode(true)` 与旧 `compose_core` 等价。
    #[test]
    fn compose_core_with_plan_mode_on_matches_legacy() {
        let legacy = LayeredPrompt::compose_core("base", "mem");
        let explicit = LayeredPrompt::compose_core_with_plan_mode("base", "mem", true);
        assert_eq!(legacy, explicit);
    }

    /// `is_section_off` 关闭字判定(大小写不敏感,空串不算)。
    #[test]
    fn is_section_off_recognizes_off_keywords() {
        for kw in ["off", "OFF", "none", "Disabled", "false", " false "] {
            assert!(is_section_off(kw), "{kw} 应判为关闭");
        }
        for keep in ["", "true", "on", "## Plan Mode 规则正文"] {
            assert!(!is_section_off(keep), "`{keep}` 不应判为关闭");
        }
    }

    /// `plan_mode_enabled_for`:默认(无用户覆盖)恒开。
    /// 用户层覆盖为 off 时才关 —— 这里只测默认路径(不污染全局库)。
    #[test]
    fn plan_mode_enabled_for_defaults_on() {
        // 全局库在测试进程里可能被其他测试 init;无论哪种状态,内嵌
        // default 层都没有把 system.plan-mode 写成 off,应判为开启。
        assert!(plan_mode_enabled_for("mock/mock-1"));
    }

    #[test]
    fn compose_core_includes_provider_independent_plan_mode_guidance() {
        let out = LayeredPrompt::compose_core("base", "");
        assert!(out.contains(PLAN_MODE_HEADER));
        assert!(out.contains("ExitPlanMode"));
        assert!(out.contains("write"));
        assert!(out.contains("plan 文件"));
    }

    #[test]
    fn compose_core_places_plan_guidance_before_memory() {
        let out = LayeredPrompt::compose_core("base", "remember this");
        let plan = out
            .find(PLAN_MODE_HEADER)
            .expect("Plan mode header missing");
        let memory = out.find(MEMORY_HEADER).expect("memory header missing");
        assert!(
            plan < memory,
            "shared guidance must precede agent memory: {out}"
        );
        assert_eq!(out.matches(PLAN_MODE_HEADER).count(), 1);
    }

    // ── v1.x Plan mode:append_active_mode_section 状态告知 ────────────

    /// Plan mode 下必须追加 Active Mode 段,且段内明确指引 ExitPlanMode。
    #[test]
    fn append_active_mode_section_adds_section_in_plan_mode() {
        let mut s = LayeredPrompt::compose_core("base", "");
        append_active_mode_section(&mut s, zhuye_protocol::PermissionMode::Plan);
        assert!(s.contains("## Active Mode"));
        assert!(s.contains("ExitPlanMode"));
        assert!(
            s.contains("currently in Plan mode"),
            "必须明确说'currently in Plan mode'给 LLM 状态信号;got: {s}"
        );
    }

    /// 非 Plan mode 下 `Auto` 不注入(普通执行模式不能误注入「你是 Plan
    /// mode」);`Prompt`(询问档)注入只读边界告知 ask 段 —— ask_mode 会
    /// 拒绝写类工具与危险 bash,没有这段模型把拒绝过泛化成「所有交互
    /// 受限」,退化成纯文本提问(实测「工具受限无法弹窗」)。
    #[test]
    fn append_active_mode_section_noop_in_auto_adds_ask_in_prompt() {
        let original = LayeredPrompt::compose_core("base", "");
        let mut s = original.clone();
        append_active_mode_section(&mut s, zhuye_protocol::PermissionMode::Auto);
        assert_eq!(s, original, "Auto mode 不能改 core");

        // original 此后不再使用:直接 move(第二段无需再 clone —— 上一行
        // 的 clone 会被 clippy redundant_clone 判冗余,因为新值在改后只被
        // assert 的 panic 格式化路径读取)。
        let mut s = original;
        append_active_mode_section(&mut s, zhuye_protocol::PermissionMode::Prompt);
        assert!(
            s.contains("## Active Mode") && s.contains("Ask mode"),
            "Prompt mode 应注入询问档边界告知;got: {s}"
        );
        assert!(s.contains("ask_user_question"), "ask 段应指引提问工具");
        // off 覆盖语义:显式关闭后不注入。
        let mut set = crate::PromptSet::default();
        set.extend_from(
            [("runtime.active-mode-ask".to_string(), "off".to_string())]
                .into_iter()
                .collect(),
        );
        let mut s = LayeredPrompt::compose_core("base", "");
        append_active_mode_section_with_set(&mut s, zhuye_protocol::PermissionMode::Prompt, &set);
        assert!(
            !s.contains("Ask mode"),
            "显式关闭 runtime.active-mode-ask 后不应注入;got: {s}"
        );
    }

    /// Active Mode 段必须出现在 Plan mode 通用规则(## Plan Mode)之后、
    /// 内存注入(## Agent Memory)之前 —— 顺序保证 LLM 看到的是「先知道
    /// Plan mode 怎么用 → 再知道现在我在 Plan mode → 再注入 agent 记忆」。
    #[test]
    fn append_active_mode_section_lands_between_plan_header_and_memory() {
        let mut s = LayeredPrompt::compose_core("base", "remember this");
        append_active_mode_section(&mut s, zhuye_protocol::PermissionMode::Plan);
        let plan_header = s.find(PLAN_MODE_HEADER).expect("Plan Mode 头缺失");
        let active = s.find("## Active Mode").expect("Active Mode 头缺失");
        let memory = s.find(MEMORY_HEADER).expect("memory 头缺失");
        assert!(
            plan_header < active && active < memory,
            "顺序应为 ## Plan Mode < ## Active Mode < ## Agent Memory;got: {s}"
        );
    }

    /// AGENTS.md 注入段:插在 agent persona 之后、Plan Mode 规则段与
    /// Memory 段之前(人格 → 项目规范 → 通用规则 → 记忆)。
    #[test]
    fn append_agents_md_section_lands_before_plan_and_memory() {
        let mut s = LayeredPrompt::compose_core("base persona", "remember this");
        append_agents_md_section(&mut s, "- 提交信息一律中文");
        let persona = s.find("base persona").expect("persona 缺失");
        let agents = s.find(AGENTS_MD_HEADER).expect("AGENTS 段缺失");
        let plan_header = s.find(PLAN_MODE_HEADER).expect("Plan Mode 头缺失");
        let memory = s.find(MEMORY_HEADER).expect("memory 头缺失");
        assert!(
            persona < agents && agents < plan_header && plan_header < memory,
            "顺序应为 persona < ## Project Instructions < ## Plan Mode < ## Agent Memory;got: {s}"
        );
        assert!(
            s.contains("- 提交信息一律中文"),
            "AGENTS.md 正文必须完整注入"
        );
    }

    /// AGENTS.md 注入段:plan-mode 关闭(`compose_core_with_plan_mode(false)`)
    /// 且无记忆时,段追加到 core 末尾,不能 panic 或丢失既有内容。
    #[test]
    fn append_agents_md_section_appends_when_no_later_sections() {
        let mut s = LayeredPrompt::compose_core_with_plan_mode("persona", "", false);
        append_agents_md_section(&mut s, "规范内容");
        assert!(s.contains("persona"), "既有 core 不能丢");
        assert!(
            s.ends_with("规范内容\n"),
            "末尾追加应保留正文并收一个换行;got: {s:?}"
        );
        assert!(!s.contains(PLAN_MODE_HEADER));
    }

    /// 空内容(含纯空白)是 no-op —— 文件不存在 / 全空白时 core 原样不动。
    #[test]
    fn append_agents_md_section_noop_on_empty_content() {
        let original = LayeredPrompt::compose_core("base", "mem");
        let mut s = original.clone();
        append_agents_md_section(&mut s, "");
        append_agents_md_section(&mut s, "  \n\t ");
        assert_eq!(s, original, "空内容不得改动 core");
    }

    /// F19 Persona 段:插在 agent persona 之后、Plan Mode 与 Memory 之前
    /// (用户显式声明优先级最高,权威顺序靠前表达)。
    #[test]
    fn append_persona_section_lands_before_plan_and_memory() {
        let mut s = LayeredPrompt::compose_core("base persona", "remember this");
        append_persona_section(&mut s, "## Persona\n名字:烛夜\n语气:简洁直接");
        let agent = s.find("base persona").expect("agent persona 缺失");
        let f19 = s.find(PERSONA_HEADER).expect("Persona 段缺失");
        let plan_header = s.find(PLAN_MODE_HEADER).expect("Plan Mode 头缺失");
        let memory = s.find(MEMORY_HEADER).expect("memory 头缺失");
        assert!(
            agent < f19 && f19 < plan_header && plan_header < memory,
            "顺序应为 agent persona < ## Persona < ## Plan Mode < ## Agent Memory;got: {s}"
        );
        assert!(s.contains("简洁直接"), "Persona 正文必须完整注入");
    }

    /// F19 Persona 段:core 里已有 AGENTS.md 段(双通道兜底形态)时,
    /// persona 仍应插在它之前(用户显式声明 > 项目规范)。
    #[test]
    fn append_persona_section_lands_before_agents_md_when_present() {
        let mut s = LayeredPrompt::compose_core("base persona", "remember this");
        append_agents_md_section(&mut s, "- 提交信息一律中文");
        append_persona_section(&mut s, "## Persona\n名字:烛夜");
        let f19 = s.find(PERSONA_HEADER).expect("Persona 段缺失");
        let agents = s.find(AGENTS_MD_HEADER).expect("AGENTS 段缺失");
        assert!(
            f19 < agents,
            "Persona 段应在 Project Instructions 之前;got: {s}"
        );
    }

    /// F19 Persona 段:plan-mode 关闭且无记忆时追加到末尾;空内容 no-op。
    #[test]
    fn append_persona_section_appends_and_noop() {
        let mut s = LayeredPrompt::compose_core_with_plan_mode("persona", "", false);
        append_persona_section(&mut s, "## Persona\n语气:简洁");
        assert!(s.contains("persona"), "既有 core 不能丢");
        assert!(s.ends_with("语气:简洁\n"), "末尾追加应保留正文;got: {s:?}");
        let original = s.clone();
        append_persona_section(&mut s, "");
        append_persona_section(&mut s, " \n ");
        assert_eq!(s, original, "空内容不得改动 core");
    }

    #[test]
    fn compose_core_omits_memory_header_when_empty() {
        let out = LayeredPrompt::compose_core("base", "");
        assert!(!out.contains(MEMORY_HEADER));
        assert!(out.starts_with("base\n\n"));
        assert!(out.contains(plan_mode_guidance()));
    }

    #[test]
    fn compose_core_omits_memory_header_when_whitespace_only() {
        let out = LayeredPrompt::compose_core("base", "   \n  \n");
        assert!(!out.contains(MEMORY_HEADER));
    }

    #[test]
    fn compose_ephemeral_renders_tools_skills_reminder() {
        let tools = vec![ToolSpec::Function {
            name: "bash".into(),
            description: "shell".into(),
            parameters: json!({}),
        }];
        let out = LayeredPrompt::compose_ephemeral(&tools, "## Catalog\n- foo", "iter 1/32");
        assert!(out.starts_with(EPHEMERAL_PREFIX));
        assert!(out.contains("- bash"));
        assert!(out.contains("## Catalog"));
        assert!(out.contains("## Reminder"));
        assert!(out.contains("iter 1/32"));
        assert!(out.ends_with("</system-reminder>"));
    }

    #[test]
    fn compose_ephemeral_handles_no_tools() {
        let out = LayeredPrompt::compose_ephemeral(&[], "", "x");
        assert!(out.contains("(none)"));
    }

    #[test]
    fn compose_ephemeral_handles_no_skills_no_reminder() {
        let out = LayeredPrompt::compose_ephemeral(&[], "", "");
        assert!(out.starts_with(EPHEMERAL_PREFIX));
        assert!(out.ends_with("</system-reminder>"));
    }

    // ── compose_ephemeral_with_mode:Plan mode 收尾段分流 ──────────────

    /// Plan mode 下「## Important」段必须改写为 plan 专属收尾指引:
    /// 含 `PlanWrite` / `ExitPlanMode`,且**不含** `FINAL ANSWER` 模板 ——
    /// 否则弱模型会被 final-answer 指令带偏,直接输出文字结论而不调
    /// `ExitPlanMode`,这正是「plan mode 不出 plan 只给结论」的根因。
    #[test]
    fn compose_ephemeral_with_mode_plan_omits_final_answer_template() {
        let out = LayeredPrompt::compose_ephemeral_with_mode(
            &[],
            "",
            "iter 1/32",
            zhuye_protocol::PermissionMode::Plan,
        );
        assert!(out.contains("PlanWrite"));
        assert!(out.contains("ExitPlanMode"));
        // plan 段会显式「禁止」FINAL ANSWER 模板,故输出里仍含 "FINAL ANSWER:"
        // 字样(作为禁止说明)。真正不该出现的是 final-answer 指令的特征句与
        // 完整模板占位符 `FINAL ANSWER: <answer>`。
        assert!(
            !out.contains("Always end your response with"),
            "Plan mode 不应保留 final-answer 收尾指令,got: {out}"
        );
        assert!(
            !out.contains("FINAL ANSWER: <answer>"),
            "Plan mode 不应注入 FINAL ANSWER 模板占位,got: {out}"
        );
        // 仍保留结构标签与 reminder。
        assert!(out.contains("## Active Tools"));
        assert!(out.contains("iter 1/32"));
        assert!(out.ends_with("</system-reminder>"));
    }

    /// 非 Plan mode(Auto / Prompt)不再常驻注入 `FINAL ANSWER` 模板:
    /// 没有任何运行时代码消费该标记(收尾判定 = 模型不再调工具),常驻注入
    /// 只会被照字面执行的模型回显进每条回答。收口模板保留在边路
    /// (nudge / force-final / auto-continue),由 `pre_loop_m4` 等测试覆盖。
    #[test]
    fn compose_ephemeral_with_mode_non_plan_omits_final_answer_template() {
        for mode in [
            zhuye_protocol::PermissionMode::Auto,
            zhuye_protocol::PermissionMode::Prompt,
        ] {
            let out = LayeredPrompt::compose_ephemeral_with_mode(&[], "", "", mode);
            assert!(
                !out.contains("FINAL ANSWER"),
                "{mode:?} 不应常驻 FINAL ANSWER 模板: {out}"
            );
            // 收口压力本身仍在(文字结论 + 停止调工具),只是不再要求标记。
            assert!(
                out.contains("MUST provide a text response"),
                "{mode:?} 应保留收口指引: {out}"
            );
        }
    }

    #[test]
    fn layer_to_system_blocks_skips_empty_layers() {
        let l = LayeredPrompt {
            core: "core".into(),
            append: "".into(),
            ephemeral: "ignored".into(),
        };
        let blocks = layer_to_system_blocks(&l);
        assert_eq!(blocks.0.len(), 1);
        assert_eq!(blocks.0[0].text, "core");
    }

    #[test]
    fn inject_ephemeral_as_user_skips_empty() {
        let mut req = ChatRequest::default();
        inject_ephemeral_as_user(&mut req, "");
        assert!(req.messages.is_empty());
    }

    #[test]
    fn inject_ephemeral_as_user_appends_user_message() {
        let mut req = ChatRequest::default();
        inject_ephemeral_as_user(&mut req, "<system-reminder>x</system-reminder>");
        assert_eq!(req.messages.len(), 1);
        match &req.messages[0] {
            ChatMessage::User(u) => {
                assert_eq!(u.blocks.len(), 1);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn build_request_sets_system_blocks_from_core() {
        let mut b = PromptBuilder::new();
        let layers = LayeredPrompt {
            core: "agent says".into(),
            append: "extra".into(),
            ephemeral: String::new(),
        };
        let caps = Capabilities::default();
        let (req, changed) = b.build_request(&layers, vec![], vec![], "m", &caps);
        assert_eq!(req.system.0.len(), 2);
        assert_eq!(req.system.0[0].text, "agent says");
        assert_eq!(req.system.0[1].text, "extra");
        assert!(changed, "first observation reports changed");
    }

    #[test]
    fn build_request_reports_change_on_second_call_when_layers_differ() {
        let mut b = PromptBuilder::new();
        let caps = Capabilities::default();
        let l1 = LayeredPrompt {
            core: "v1".into(),
            ..Default::default()
        };
        let (_, c1) = b.build_request(&l1, vec![], vec![], "m", &caps);
        assert!(c1);
        let l2 = LayeredPrompt {
            core: "v2".into(),
            ..Default::default()
        };
        let (_, c2) = b.build_request(&l2, vec![], vec![], "m", &caps);
        assert!(c2, "second call with different core must report changed");
    }

    #[test]
    fn build_request_does_not_inject_cache_control_without_capability() {
        let mut b = PromptBuilder::new();
        let layers = LayeredPrompt {
            core: "x".into(),
            ..Default::default()
        };
        let caps = Capabilities::default(); // no prompt_caching
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        assert!(req.system.0[0].cache_control.is_none());
        assert!(req.cache_control.is_empty());
    }

    #[test]
    fn build_request_injects_cache_control_with_capability() {
        let mut b = PromptBuilder::new();
        let layers = LayeredPrompt {
            core: "x".into(),
            ..Default::default()
        };
        let caps = Capabilities {
            prompt_caching: true,
            ..Capabilities::default()
        };
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        // 最后(唯一)的 SystemBlock 带 cache_control。
        assert!(req.system.0[0].cache_control.is_some());
    }

    // ── v1.1.0 Phase 4:追加自定义段(add_section)─────────────

    /// `add_section` 注册的 section 在 `build_request` 时拼到 core 末尾。
    #[test]
    fn add_section_appends_to_core_on_build() {
        let mut b = PromptBuilder::new();
        b.add_section("Coordinator", "Custom coordinator rules.");
        assert_eq!(b.section_count(), 1);
        let layers = LayeredPrompt {
            core: "base".into(),
            ..Default::default()
        };
        let caps = Capabilities::default();
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        // core + 1 section 注入后,SystemBlocks 应至少 1 个,合并文本含 section。
        assert!(!req.system.0.is_empty());
        let text = &req.system.0[0].text;
        assert!(text.contains("base"), "core 缺失: {text}");
        assert!(
            text.contains("## Coordinator"),
            "section header 缺失: {text}"
        );
        assert!(
            text.contains("Custom coordinator rules."),
            "section body 缺失: {text}"
        );
    }

    /// 多次 `add_section` 按插入顺序追加。
    #[test]
    fn add_section_preserves_order() {
        let mut b = PromptBuilder::new();
        b.add_section("First", "AAA");
        b.add_section("Second", "BBB");
        let layers = LayeredPrompt {
            core: "base".into(),
            ..Default::default()
        };
        let caps = Capabilities::default();
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        let text = &req.system.0[0].text;
        let first_pos = text.find("AAA").expect("First body 缺失");
        let second_pos = text.find("BBB").expect("Second body 缺失");
        assert!(first_pos < second_pos, "顺序错误:{text}");
    }

    /// 空 name 或空 body 被静默忽略,不增加 section_count。
    #[test]
    fn add_section_ignores_empty_inputs() {
        let mut b = PromptBuilder::new();
        b.add_section("", "body");
        b.add_section("name", "");
        b.add_section("   ", "  ");
        b.add_section("ok", "   \n  \n");
        assert_eq!(b.section_count(), 0, "全部空输入应被忽略");
    }

    /// `upsert_section` 同名替换,不重复追加。
    #[test]
    fn upsert_section_replaces_same_name() {
        let mut b = PromptBuilder::new();
        b.upsert_section("Coordinator", "v1");
        b.upsert_section("Coordinator", "v2");
        assert_eq!(b.section_count(), 1);
        let layers = LayeredPrompt {
            core: "base".into(),
            ..Default::default()
        };
        let caps = Capabilities::default();
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        assert!(req.system.0[0].text.contains("v2"));
        assert!(!req.system.0[0].text.contains("v1"));
    }

    /// `remove_section` 清掉指定段。
    #[test]
    fn remove_section_drops_named_entry() {
        let mut b = PromptBuilder::new();
        b.upsert_section("Coordinator", "rules");
        b.remove_section("Coordinator");
        assert_eq!(b.section_count(), 0);
    }

    /// 无 section 时 build_request 走原路径(`compose_with_sections` 不动 core)。
    #[test]
    fn build_request_without_sections_leaves_core_intact() {
        let mut b = PromptBuilder::new();
        let layers = LayeredPrompt {
            core: "unchanged".into(),
            ..Default::default()
        };
        let caps = Capabilities::default();
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        assert!(req.system.0[0].text.contains("unchanged"));
        assert!(!req.system.0[0].text.contains("## "));
    }

    /// append layer 仍在 sections 之后。
    #[test]
    fn add_section_does_not_consume_append_layer() {
        let mut b = PromptBuilder::new();
        b.add_section("Coord", "rules");
        let layers = LayeredPrompt {
            core: "core".into(),
            append: "appendix".into(),
            ..Default::default()
        };
        let caps = Capabilities::default();
        let (req, _) = b.build_request(&layers, vec![], vec![], "m", &caps);
        // core+section 合并到第 1 个 block,append 是独立第 2 个 block。
        assert_eq!(req.system.0.len(), 2);
        assert!(req.system.0[0].text.contains("core"));
        assert!(req.system.0[0].text.contains("## Coord"));
        assert!(req.system.0[1].text.contains("appendix"));
    }

    /// 审计修复(P2):`observe_system` 以**已装配**的 system blocks 参与
    /// 指纹 —— 此前 model_call 传空 LayeredPrompt,指纹退化为
    /// tools+model,真实 system 变化(miss 主驱动)不触发 changed。
    #[test]
    fn observe_system_detects_system_text_change() {
        use zhuye_llm::SystemBlocks;
        let mut b = PromptBuilder::new();
        let tools: Vec<ToolSpec> = vec![];
        let mk = |text: &str| {
            SystemBlocks(vec![SystemBlock {
                text: text.into(),
                cache_control: None,
                ephemeral: false,
            }])
        };
        // 首次观测:恒 changed。
        assert!(b.observe_system(&mk("v1"), &tools, "m"));
        // 相同 system:不 changed。
        assert!(!b.observe_system(&mk("v1"), &tools, "m"));
        // system 文本变化:changed(此前空 layers 观测下此路径不触发)。
        assert!(b.observe_system(&mk("v2"), &tools, "m"));
        // 工具集变化:同样 changed。
        let tools2: Vec<ToolSpec> = vec![ToolSpec::Function {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }];
        assert!(b.observe_system(&mk("v2"), &tools2, "m"));
    }
}
