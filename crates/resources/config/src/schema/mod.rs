//! 配置数据结构。所有字段 `Option<>` / `Default`，未知 TOML 键不报错。
//!
//! ## 子模块拆分
//!
//! - [`model_group`] —— 模型组(`[[model_group]]`)**唯一的模型接入单元**
//! - [`provider`] —— 共享类型(`CredentialConfig` / `QuotaConfig` / `QuotaSource`)
//! - [`legacy`] —— v1 固定接入段(仅读入旧配置用,迁移后即丢弃)
//! - [`agent`] —— 路由 / 子代理 / 协调器 / 压缩 / token 预算
//! - [`discovery`] —— 模型清单发现(`[model_discovery]` 段)
//! - [`notifications`] —— 通知 / 遥测 / 分析
//! - [`integrations`] —— MCP / LSP / PostgreSQL / Redis / Bridge / Voice / DAP / ACP / 网络搜索
//! - [`plugins`] —— 插件市场配置 / 插件段
//!
//! 所有子模块类型通过 `pub use` 重导出,外部代码仍走 `crate::schema::XxxSection`。

pub mod agent;
pub mod diff;
pub mod discovery;
pub mod integrations;
pub mod legacy;
pub mod model_group;
pub mod notifications;
pub mod permission_syntax;
pub mod plugins;
pub mod provider;

pub use diff::{ConfigDiff, ConfigSection};
pub use integrations::ACP_DEFAULT_BIND;

pub use agent::{
    AnthropicSubagentSection, CompactSection, CoordinatorSection, OllamaSubagentSection,
    OpenAISubagentSection, RoutingSection, SpecSlotConfig, SubagentModelsSection,
    SubagentSpecConfig, TokenBudgetSection,
};
pub use discovery::ModelDiscoverySection;
pub use integrations::{
    AcpSection, BridgeSection, DapSection, LspFilePattern, LspServerEntry, LspServersSection,
    McpOAuthEntry, McpServerEntry, McpServersSection, McpTransport, PostgresSessionSection,
    SseRedisSection, VoiceSection, WebSearchSection,
};
pub use model_group::ModelGroupSection;
pub use notifications::{
    AnalyticsSection, NotificationChannel, NotificationsSection, TelemetrySection,
    TuiNotificationsSection,
};
pub use permission_syntax::parse_permission_entry;
pub use plugins::{
    PluginMarketplaceConfig, PluginMarketplaceKind, PluginProfile, PluginWasmConfig,
    PluginsSection, WasmTrustMode,
};
pub use provider::{CredentialConfig, QuotaConfig, QuotaSource};

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ── 顶层配置 ──────────────────────────────────────────────────

/// 顶层配置 —— 对应 `~/.zhuye/config.toml` 的根表。
///
/// 注:不再 derive `Eq` —— 模型组的 `temperature: Option<f32>`
/// 不实现 `Eq`;`PartialEq` 已覆盖所有既有用法(断言比较)。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ZhuyeConfig {
    #[serde(default)]
    pub active: ActiveSection,
    /// 新会话使用的提示词选择策略。
    #[serde(default)]
    pub prompts: zhuye_protocol::PromptSelection,
    /// 模型组(`[[model_group]]`)**唯一的模型接入单元**:命名端点条目,
    /// 组 id 即模型 spec 前缀(`<id>/<model>`),组 id 直接注册为 registry
    /// 池名。
    ///
    /// v1 的固定段(`[anthropic]` / `[openai]` / `[ollama]`)不再是运行期
    /// 概念 —— 旧配置读入后由 v1→v2 迁移就地转成等价模型组(见
    /// [`crate::load`]),写回时只输出本字段的新格式。
    #[serde(default)]
    pub model_group: Vec<ModelGroupSection>,
    #[serde(default)]
    pub compact: CompactSection,
    #[serde(default)]
    pub token_budget: Option<TokenBudgetSection>,
    /// 每个根任务独立、与子代理共享的预算。
    #[serde(default)]
    pub task_budget: Option<TaskBudgetSection>,
    #[serde(default)]
    pub sandbox: SandboxSection,
    #[serde(default)]
    pub hooks: HooksSection,
    #[serde(default)]
    pub mcp_servers: McpServersSection,
    #[serde(default)]
    pub lsp_servers: LspServersSection,
    #[serde(default)]
    pub plugins: PluginsSection,
    #[serde(default)]
    pub routing: Option<RoutingSection>,
    #[serde(default)]
    /// 子代理专用的模型端点段(TOML `[subagent_models]`)。
    ///
    /// v1 的段名是 `[subagent_providers]` —— 旧段名仍能读入(由 v1→v2
    /// 迁移接管),写回只写 `[subagent_models]`。
    pub subagent_models: Option<SubagentModelsSection>,
    #[serde(default)]
    pub coordinator: Option<CoordinatorSection>,
    #[serde(default)]
    pub sanitize: Option<SanitizeSection>,
    #[serde(default)]
    pub prompt_guard: Option<PromptGuardSection>,
    /// 来源与污染状态策略,缺省为只观察。
    #[serde(default)]
    pub provenance: Option<ProvenanceSection>,
    /// 可选的动态上下文尾部更新。
    #[serde(default)]
    pub dynamic_context: Option<DynamicContextSection>,
    #[serde(default)]
    pub ask_user_question: Option<AskUserQuestionSection>,
    #[serde(default)]
    pub model: Option<ModelSection>,
    /// 按模型覆盖上下文窗口(TOML:`[context_windows]`)。
    /// 优先于 `context_window_for` 静态回退表 —— 用来支持未被识别的
    /// 私端/新模型。
    /// 例子:
    /// ```toml
    /// [context_windows]        # 段名
    /// "MiniMax-M3" = 1000000   # 模型名 → 上下文 token 数
    /// "qwen36-1m"  = 1000000   # 模型名 → 上下文 token 数
    /// ```
    #[serde(default)]
    pub context_windows: Option<ContextWindowsSection>,
    /// 模型清单发现配置(TOML:`[model_discovery]`)。
    ///
    /// 段缺省时用内置默认(发现能力开启 + 内置免费判定规则)。
    #[serde(default)]
    pub model_discovery: Option<ModelDiscoverySection>,
    #[serde(default)]
    pub goal: Option<GoalSection>,
    /// v1.x:prompt cache 保温(cache warming)。默认关闭 —— 保温是引擎
    /// 自发花钱的行为,必须显式 opt-in。见 `CacheWarmingSection`。
    #[serde(default)]
    pub cache_warming: Option<CacheWarmingSection>,
    /// v1.x:工具结果预算(TOML:`[tool_results]`)。缺省 = 引擎默认
    /// (启用,100KB 内联预算,超限落盘 artifacts)。
    #[serde(default)]
    pub tool_results: Option<ToolResultsSection>,
    /// 工具执行记录策略;默认尽力写入。
    #[serde(default)]
    pub tool_journal: Option<ToolJournalSection>,
    /// 回合调度策略;缺省时保留并发执行。
    #[serde(default)]
    pub turn_scheduling: Option<TurnSchedulingSection>,
    #[serde(default)]
    pub telemetry: Option<TelemetrySection>,
    #[serde(default)]
    pub analytics: Option<AnalyticsSection>,
    #[serde(default)]
    pub notifications: Option<NotificationsSection>,
    #[serde(default)]
    pub postgres_session: Option<PostgresSessionSection>,
    #[serde(default)]
    pub sse_redis: Option<SseRedisSection>,
    #[serde(default)]
    pub bridge: Option<BridgeSection>,
    #[serde(default)]
    pub voice: Option<VoiceSection>,
    #[serde(default)]
    pub dap: Option<DapSection>,
    #[serde(default)]
    pub acp: Option<AcpSection>,
    #[serde(default)]
    pub web_search: Option<WebSearchSection>,
    /// 密钥存储后端选择（`[secrets]`：`file` / `keychain` / `chain`）。
    #[serde(default)]
    pub secrets: Option<SecretsSection>,
    /// Rollout 持久化存储配置（`[rollout]`：`hybrid` / `sqlite` / `jsonl`）。
    #[serde(default)]
    pub rollout: Option<RolloutSection>,
    /// 工具权限白名单 / 黑名单规则。加载时合并进 permission store(与
    /// `~/.zhuye/permissions.toml` 并存,config 规则优先)。示例:
    /// ```toml
    /// [[permissions.rule]]        # 权限规则数组
    /// tool = "Bash"                 # 工具名
    /// action = "allow"              # 动作:allow / deny / ask
    /// shell_pattern = "git *"       # 仅 Bash,命令 glob(修复后生效)
    /// ```
    #[serde(default)]
    pub permissions: Option<PermissionsSection>,
    #[serde(default)]
    pub subagents: Vec<SubagentSpecConfig>,
    #[serde(default = "default_config_version")]
    pub config_version: u32,
}

/// 当前配置版本号。
///
/// - v1 —— 固定接入段(`[anthropic]` / `[openai]` / `[ollama]`)+
///   `[[provider_group]]` 模型组并存。
/// - v2 —— 只剩模型组(`[[model_group]]`);固定段读入后自动迁移。
pub const CURRENT_CONFIG_VERSION: u32 = 2;

/// 配置文件里**缺省** `config_version` 字段时填的版本号。
///
/// 刻意保持 `1` —— v1 配置文件根本没有这个字段,若缺省就填 2,
/// 迁移框架会认为「已是最新」而跳过 v1→v2 的旧段迁移,老用户的
/// api_key 会静默丢失。缺失 = v1 = 需要迁移。
fn default_config_version() -> u32 {
    1
}

impl ZhuyeConfig {
    /// v1.10 功能3:`[context_windows]` 表的原始条目(未合并
    /// `[model].context_window`)。供 `apply_to_registry` 同步进
    /// `zhuye_llm` 进程级全局覆盖表。
    pub fn context_window_override_entries(&self) -> HashMap<String, u32> {
        self.context_windows
            .as_ref()
            .map_or_else(|| Default::default(), |c| c.entries.clone())
    }

    /// v1.10 功能3:合并后的上下文窗口覆盖表 —— `[context_windows]`
    /// per-model 条目 + `[model].context_window`(全局值作用于**当前
    /// 活跃模型**,per-model 条目优先),**所有键统一归一化**(去 provider
    /// 前缀 / ollama tag、小写),消费方(`AgentConfig` 侧查询 /
    /// `zhuye_llm` 全局表)用同一口径即可命中。exec bootstrap / serve 用
    /// 它装配 `AgentConfig::context_window_overrides`,让 `[model]` 段的
    /// 窗口真正进引擎(此前该字段解析后无消费方)。
    pub fn effective_context_window_overrides(&self, active_model: &str) -> HashMap<String, u32> {
        // 先把原始表条目按键归一化重排(同键冲突时保留后者,与 lookup
        // 的「首个命中」语义可能略有出入 —— 配置里给同一模型写两行本身
        // 就是错误状态)。
        let mut map: HashMap<String, u32> = self
            .context_window_override_entries()
            .into_iter()
            .map(|(k, v)| (zhuye_llm::normalize_model_spec(&k), v))
            .filter(|(k, _)| !k.is_empty())
            .collect();
        if let Some(w) = self.model.as_ref().and_then(|m| m.context_window) {
            let key = zhuye_llm::normalize_model_spec(active_model);
            if !key.is_empty() {
                // per-model 条目已「覆盖」该模型就不插入 —— 覆盖判定必须
                // 与消费方的查找规则同口径(精确 → **单向前缀**,见
                // `ContextWindowsSection::lookup`):查询名以配置键为
                // 前缀才算命中;表里写 "Mock" 而活跃模型是 "mock/mock-1"
                // 这种命中会让 per-model 条目(更具体)保持优先。
                let covered = map.keys().any(|k| *k == key || key.starts_with(k.as_str()));
                if !covered {
                    map.insert(key, w);
                }
            }
        }
        map
    }

    /// v1.10 功能3:查某模型**被用户显式配置**的上下文窗口(不含
    /// `context_window_for` 静态回退表):`[context_windows]` 表 lookup
    /// 优先;`[model].context_window` 只作用于调用方传入的(活跃)模型。
    /// `None` = 未配置。消费方:`exec::bootstrap_m4` 的窗口感知
    /// 压缩阈值(`compactor_config_with_window`)。
    pub fn configured_context_window_for(&self, model_spec: &str) -> Option<u32> {
        if let Some(v) = self
            .context_windows
            .as_ref()
            .and_then(|cw| cw.lookup(model_spec))
        {
            return Some(v);
        }
        // `[model].context_window` 是「活跃模型」的字段;调用方传的就是
        // 当前模型 spec,直接生效。
        self.model.as_ref().and_then(|m| m.context_window)
    }

    /// v1.10 功能4:`[model].reasoning_effort` 的解析结果(大小写不敏感;
    /// `None` = 未配置或值非法)。返回协议层镜像枚举,由 exec bootstrap
    /// 写入 `AgentConfig::effort` 作为会话初始档位;运行时仍可用
    /// `Op::SetEffort` 覆盖。非法值在这里吞掉 —— 配置加载是宽松口径,
    /// 坏档位不该让整份 config 失效(调用方负责 warn)。
    pub fn resolve_reasoning_effort(&self) -> Option<zhuye_protocol::ReasoningEffortMirror> {
        let raw = self.model.as_ref()?.reasoning_effort.as_deref()?;
        raw.parse().ok()
    }

    /// v1.11 桌面#3:解析 `[routing.main.complexity]` 的 effort → 模型
    /// 映射(供 bootstrap / 热重载装配 `AgentConfig.effort_model_routes`;
    /// core 不读 config)。未配置 / 空表 → 空 map。
    pub fn effort_model_routes(
        &self,
    ) -> std::collections::HashMap<zhuye_protocol::ReasoningEffortMirror, String> {
        let mut out = std::collections::HashMap::new();
        let Some(routes) = self
            .routing
            .as_ref()
            .and_then(|r| r.main.complexity.as_ref())
        else {
            return out;
        };
        // 逐档取非空 spec;解析失败的档位丢弃(宽松容忍,配置笔误不炸启动)。
        let mut insert = |raw: Option<&str>, effort| {
            if let Some(spec) = raw.filter(|s| !s.trim().is_empty()) {
                out.insert(effort, spec.trim().to_string());
            }
        };
        insert(
            routes.low.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::Low,
        );
        insert(
            routes.medium.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::Medium,
        );
        insert(
            routes.high.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::High,
        );
        insert(
            routes.xhigh.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::XHigh,
        );
        insert(
            routes.max.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::Max,
        );
        insert(
            routes.ultra.as_deref(),
            zhuye_protocol::ReasoningEffortMirror::Ultra,
        );
        out
    }
}

impl Default for ZhuyeConfig {
    fn default() -> Self {
        Self {
            active: ActiveSection::default(),
            prompts: zhuye_protocol::PromptSelection::default(),
            model_group: Vec::new(),
            compact: CompactSection::default(),
            token_budget: None,
            task_budget: None,
            sandbox: SandboxSection::default(),
            hooks: HooksSection::default(),
            mcp_servers: McpServersSection::default(),
            lsp_servers: LspServersSection::default(),
            plugins: PluginsSection::default(),
            routing: None,
            context_windows: None,
            model_discovery: None,
            subagent_models: None,
            coordinator: None,
            sanitize: None,
            prompt_guard: None,
            provenance: None,
            dynamic_context: None,
            ask_user_question: None,
            model: None,
            goal: None,
            cache_warming: None,
            tool_results: None,
            tool_journal: None,
            turn_scheduling: None,
            telemetry: None,
            analytics: None,
            notifications: None,
            postgres_session: None,
            sse_redis: None,
            bridge: None,
            voice: None,
            dap: None,
            acp: None,
            web_search: None,
            secrets: None,
            rollout: None,
            permissions: None,
            subagents: Vec::new(),
            config_version: CURRENT_CONFIG_VERSION,
        }
    }
}

// ── Active / 通用 Section ──────────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ActiveSection {
    /// 活跃模型组 id(TOML `[active].group`)。
    ///
    /// 值必须是已声明的模型组 id —— 运行时按「`[active].group` → env
    /// `ZHUYE_MODEL` 前缀 → 第一个有凭据的组」顺序解析;指向不存在的组
    /// 会被忽略并继续往下兜底。
    ///
    /// v1 的 `[active].provider` **不**用 serde alias 读入 —— alias 在
    /// 「`provider` 与 `group` 同时存在」时会报 duplicate field,让整份
    /// 配置解析失败(用户手改配置常见的半迁移状态)。旧键由
    /// [`crate::load`] 的 v1→v2 迁移从 legacy 侧读入并落到本字段,
    /// 写回只写 `group`。
    #[serde(default)]
    pub group: Option<String>,
    /// 钉住该模型组凭证池中的某个条目(`[[<组>.credentials]]` 的
    /// `label`)。`Some` 且命中池内条目时,该条目健康则始终优先派位,其余
    /// 条目仅在其 cooldown 时作为 failover;`None` = 不钉住,全池加权
    /// round-robin。组级 `api_key` 隐式条目的 label 固定为
    /// `"default"`,钉它就显式写 `credential = "default"`。
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// 主 agent 工具白名单(`[active] tools`)。非空时 LLM 可见
    /// 工具集与该名单**求交** —— 与 `.zhuye/agents/*.md` frontmatter 的
    /// `tools` 语义一致,只是作用在配置层,让 serve / SDK 接入方无需
    /// 写 agent 文件即可裁掉 16 个内置工具(bash / write / web_search
    /// 等)。空 = 不过滤(向后兼容)。客户端注册的远程工具同样受此
    /// 名单约束(想保留就要显式列出)。
    #[serde(default)]
    pub tools: Vec<String>,
    /// 主 agent 工具黑名单(`[active] disallowed_tools`)。与
    /// agent 定义层的同名列表**取并集**后过滤。空 = 无额外排除。
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    /// 内置 skill 包开关(`[active] bundled_skills`)。**默认 false(关闭)**:
    /// 框架层不为会话注入 15 个编码向内置 skill(code-review / commit-helper
    /// 等),ephemeral 块因此不再每 turn 携带 ~1.4KB 的目录死文本 —— 本仓库
    /// 定位纯框架层,内置技能属应用层偏好,交由使用者显式开启。写
    /// `[active] bundled_skills = true` 恢复合入;workspace / home 的文件
    /// skill(`.zhuye/skills/`)与插件 skill 不受此开关影响,同名时仍以
    /// 文件目录扫描结果优先。
    #[serde(default)]
    pub bundled_skills: bool,
    /// 项目指令文件默认加载开关(`[active] agents_md`)。
    ///
    /// **`Option<bool>` 而不是 `bool`** —— 与 `[sandbox].os_level` 同理,
    /// 解析后要能区分「用户没写」与「用户写了 false」:
    /// - `None` = 用户**未表态** → **默认开启**:pre_loop 每轮把
    ///   `<workspace>/AGENTS.md` 与 `~/.zhuye/AGENTS.md`(用户级,可选)
    ///   注入 core system prompt 的 `## Project Instructions` 段;
    /// - `Some(false)` = 用户**显式关闭** → 不读取不注入(等价旧行为)。
    ///
    /// 与记忆(MEMORY.md)、`.zhuye/agents/*.md` 的加载互不冲突:AGENTS.md
    /// 是**项目规范文档**(给人也给 agent 看),system prompt 注入让 agent
    /// 默认遵守项目约定,无需用户手动在 `system_prompt_path` 里引用。
    #[serde(default)]
    pub agents_md: Option<bool>,
    /// Persona / 用户偏好注入开关(`[active] persona`)。
    ///
    /// **`Option<bool>`** 与 `agents_md` 同口径:`None` = 用户未表态 →
    /// **默认开启**(persona 文件 / 偏好库不存在时零变化,开关只决定
    /// 「文件存在要不要注入」);`Some(false)` = 显式关闭,不读
    /// `<workspace>/.zhuye/persona.toml`、`~/.zhuye/persona.toml` 与
    /// `$ZHUYE_HOME/preferences.json`。语义见
    /// `zhuye_memory::insight::persona`(F19):Persona 是用户写给 agent
    /// 的人格档案;用户偏好是模型经 `preference` 工具学到的,须过
    /// `zhuye preference accept` 审批门(仅 active 参与)。
    #[serde(default)]
    pub persona: Option<bool>,
}

// ── 沙箱 / 提问 / 模型 / 特性开关 / 目标 ────

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SandboxSection {
    /// `[sandbox].os_level` —— OS 级沙箱(Seatbelt / Landlock)开关。
    ///
    /// **`Option<bool>` 而不是 `bool`** —— 解析后必须能区分「用户没写」
    /// 与「用户写了 false」:
    /// - `None` = 用户**未表态** → 走调用方的基线(核心 CLI 的基线是
    ///   「默认要求 OS sandbox」,`OsSandbox::default()` = enabled + strict);
    /// - `Some(false)` = 用户**显式关闭** → 尊重表态。
    ///
    /// 此前是 `bool` + `#[serde(default)]`,两者解析后不可区分 —— 想表达
    /// 「未表态但要按基线走」的一方只能去**重新解析原始 TOML** 找 key
    /// 是否存在(桌面端 `app-core/src/sandbox.rs` 此前就是这么绕的)。
    /// 改成 `Option<bool>` 后,「未表态」的语义由 schema 直接承载。
    #[serde(default)]
    pub os_level: Option<bool>,
    #[serde(default)]
    pub writable_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub allow_network: bool,
    /// `[sandbox].network_allowlist` —— 出站域名白名单（非空且 `allow_network = true` 时生效）。
    #[serde(default)]
    pub network_allowlist: Vec<String>,
    /// `[sandbox].strict_network` —— 当子进程沙箱无法在内核层强制域名白名单时是否 fail-closed。
    #[serde(default)]
    pub strict_network: bool,
    /// `[sandbox].protect_git` —— 是否强制只读保护已有仓库的 `.git` 目录。
    ///
    /// 三态语义（与 `os_level` 同源）：
    /// - `None`（未表态）= 默认保护已有仓库 `.git`，但在「完全访问（`ApprovalPolicy::FullAccess`）」回合放开写权限；
    /// - `Some(true)` = 始终强制只读保护 `.git`（即便处于 `FullAccess` 回合也不放行）；
    /// - `Some(false)` = 允许写入工作区内的 `.git` 目录（`.agents`/`.aws`/`.zhuye` 提权面仍受保护）。
    #[serde(default)]
    pub protect_git: Option<bool>,
}

/// `[secrets]` 段 —— 密钥存储与检索后端路由配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretsBackendKind {
    /// 仅本地加密文件库（默认，AES-256-GCM + machine key）。
    #[default]
    File,
    /// 仅系统原生态钥匙串/凭据管理器（macOS Keychain / Linux secret-tool / Windows CredMan）。
    Keychain,
    /// 级联回退：进程 env -> 系统原生态钥匙串 -> 本地加密文件库。
    Chain,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SecretsSection {
    /// 解析 `secret://` 引用时使用的后端模式（`file` / `keychain` / `chain`）。
    #[serde(default)]
    pub backend: SecretsBackendKind,
    /// `chain` 模式下 `EnvProvider` 读取环境变量时的前缀（可选）。
    #[serde(default)]
    pub env_prefix: Option<String>,
    /// 可选覆写文件密库目录。
    #[serde(default)]
    pub dir: Option<String>,
}

/// `[rollout]` 持久化存储后端选择。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutBackendKind {
    /// SQLite WAL + BlobStore 无损主库，并同步最佳努力写入兼容 JSONL（推荐默认）。
    #[default]
    Hybrid,
    /// 纯 SQLite WAL + SHA-256 BlobStore 无损存储。
    Sqlite,
    /// 仅写传统 JSONL（受 256 KiB×3 轮转与 16 KiB 字段截断限制）。
    Jsonl,
}

/// `[rollout]` 段：控制会话历史与检查点持久化后端。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RolloutSection {
    /// 持久化后端（`hybrid` / `sqlite` / `jsonl`）。
    #[serde(default)]
    pub backend: RolloutBackendKind,
    /// 超过该字节数的 JSON 记录外置写入 SHA-256 BlobStore（缺省 64 KiB）。
    #[serde(default)]
    pub blob_threshold_bytes: Option<usize>,
}

/// `[permissions]` 段 —— 工具权限规则,直接复用 `zhuye_permissions::PermissionRule`
///(`~/.zhuye/permissions.toml` 的同一数据结构)。加载时合并进 permission store,
/// config 规则优先于 file 规则(first-match-wins)。
///
/// 支持两种写法,可并存:
///
/// 1. 显式 `[[permissions.rule]]`(与 `permissions.toml` 一致,字段最全):
///    ```toml
///    [[permissions.rule]]       # 权限规则数组
///    tool = "Bash"               # 工具名
///    action = "allow"            # 动作:allow / deny / ask
///    shell_pattern = "git *"     # 命令 glob 模式
///    ```
///
/// 2. 紧凑数组式([`allow`] / [`deny`]),适合批量放行/拒绝:
///    ```toml
///    [permissions]               # 权限段
///    allow = ["Bash", "Edit", "Write", "Read", "Bash(git:*)", "Bash(npm:*)"]   # 放行列表
///    deny  = ["Bash(curl:*)", "Bash(wget:*)"]                                  # 拒绝列表
///    ```
///    `Bash(git:*)` 会解析为 `shell_pattern = "git*"`(见
///    [`permission_syntax::parse_permission_entry`])。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PermissionsSection {
    /// 权限规则列表。`rename = "rule"` 与 `permissions.toml` 的 `[[rule]]` 对齐。
    #[serde(default, rename = "rule")]
    pub rules: Vec<zhuye_permissions::PermissionRule>,
    /// 紧凑写法放行列表。加载时经 [`Self::expanded_rules`] 展平为
    /// `PermissionRule`(action = `Allow`),与 `rules` 合并。
    #[serde(default)]
    pub allow: Vec<String>,
    /// 紧凑写法拒绝列表。加载时展平为 `PermissionRule`(action = `Deny`)。
    /// matcher 对 deny 做全局短路,故展开时置于 allow 之前以确保拒绝优先。
    #[serde(default)]
    pub deny: Vec<String>,
    /// v2 策略引擎规则优先级：`deny_wins`（默认）/ `first_match` / `last_match`。
    #[serde(default)]
    pub precedence: Option<String>,
    /// 未命中任何显式规则时的默认动作：`fallthrough`（默认）/ `deny`。
    #[serde(default)]
    pub unspecified_default: Option<String>,
    /// 控制面工具自保护开关（默认 `true`，禁止规则自动放行改权限/配置/插件等控制面工具）。
    #[serde(default)]
    pub self_protection: Option<bool>,
    /// 硬拒风险标签列表（默认 `["credential_export", "privilege_escalation"]`；设 `[]` 可显式清空）。
    #[serde(default)]
    pub deny_labels: Option<Vec<String>>,
    /// 无人值守模式（`true` 时将 `Ask` 自动降级为 `Deny`，防止无交互场景挂死）。
    #[serde(default)]
    pub unattended: Option<bool>,
}

impl PermissionsSection {
    /// 映射为 [`zhuye_permissions::PolicyConfig`]（未配置字段保留默认安全策略底线）。
    pub fn policy_config(&self) -> zhuye_permissions::PolicyConfig {
        use zhuye_permissions::{PolicyConfig, Precedence, RiskLabel, UnspecifiedDefault};
        let mut cfg = PolicyConfig::default();
        if let Some(raw) = self.precedence.as_deref() {
            cfg.precedence = match raw.trim().to_ascii_lowercase().as_str() {
                "deny_wins" => Precedence::DenyWins,
                "first_match" => Precedence::FirstMatch,
                "last_match" => Precedence::LastMatch,
                other => {
                    tracing::warn!(
                        precedence = %other,
                        "未知 [permissions].precedence 配置，回退 deny_wins"
                    );
                    Precedence::DenyWins
                }
            };
        }
        if let Some(raw) = self.unspecified_default.as_deref() {
            cfg.unspecified_default = match raw.trim().to_ascii_lowercase().as_str() {
                "fallthrough" => UnspecifiedDefault::Fallthrough,
                "deny" => UnspecifiedDefault::Deny,
                other => {
                    tracing::warn!(
                        unspecified_default = %other,
                        "未知 [permissions].unspecified_default 配置，回退 fallthrough"
                    );
                    UnspecifiedDefault::Fallthrough
                }
            };
        }
        if let Some(sp) = self.self_protection {
            cfg.self_protection = sp;
        }
        if let Some(labels) = &self.deny_labels {
            cfg.deny_labels = labels
                .iter()
                .filter_map(|raw| {
                    let s = raw.trim();
                    if s.is_empty() {
                        return None;
                    }
                    let lower = s.to_ascii_lowercase();
                    Some(match lower.as_str() {
                        "credential_export" => RiskLabel::CredentialExport,
                        "privilege_escalation" => RiskLabel::PrivilegeEscalation,
                        "permanent_delete" => RiskLabel::PermanentDelete,
                        "unrestricted_shell" => RiskLabel::UnrestrictedShell,
                        _ => RiskLabel::Custom(s.strip_prefix("custom:").unwrap_or(s).to_string()),
                    })
                })
                .collect();
        }
        if let Some(unattended) = self.unattended {
            cfg.unattended = unattended;
        }
        cfg
    }
    /// 把 `deny` + `allow` 紧凑字符串与显式 `rules` 合并成统一的规则列表。
    ///
    /// 展开顺序:**deny → allow → 显式 rules**。
    /// - deny 置于最前:matcher 的「deny 全局短路」(`evaluate_with_context`
    ///   见 `permissions/src/matcher.rs`)确保拒绝优先,不受后续 allow 覆盖。
    /// - 显式 `rules` 置于最后:它字段最全(含 `tool_glob` / `shell_pattern`),
    ///   放后面能被 allow/deny 的同工具规则先行短路,但 deny 已在前兜底,
    ///   实际表现为「deny 最强,其余 first-match-wins」。
    ///
    /// 无 `allow` / `deny` 时(向后兼容),返回值等价于原 `rules` 的克隆。
    pub fn expanded_rules(&self) -> Vec<zhuye_permissions::PermissionRule> {
        use zhuye_permissions::PermissionAction;
        let mut out = Vec::with_capacity(self.deny.len() + self.allow.len() + self.rules.len());
        for s in &self.deny {
            if let Some(r) = permission_syntax::parse_permission_entry(s, PermissionAction::Deny) {
                out.push(r);
            }
        }
        for s in &self.allow {
            if let Some(r) = permission_syntax::parse_permission_entry(s, PermissionAction::Allow) {
                out.push(r);
            }
        }
        out.extend(self.rules.iter().cloned());
        out
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AskUserQuestionSection {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub max_questions: Option<u8>,
    #[serde(default)]
    pub max_options: Option<u8>,
    #[serde(default)]
    pub default_timeout_secs: Option<u64>,
}

impl AskUserQuestionSection {
    pub fn resolved(&self) -> Option<ResolvedAskUserQuestion> {
        if !self.enabled.unwrap_or(true) {
            return None;
        }
        Some(ResolvedAskUserQuestion {
            max_questions: self.max_questions.unwrap_or(4).clamp(1, 4),
            max_options: self.max_options.unwrap_or(4).clamp(1, 4),
            default_timeout_secs: self.default_timeout_secs.unwrap_or(900),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedAskUserQuestion {
    pub max_questions: u8,
    pub max_options: u8,
    pub default_timeout_secs: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelSection {
    /// 活跃模型的上下文窗口(token)。作用等同于在 `[context_windows]`
    /// 表里给当前模型写一行 —— v1.10 功能3起由 exec bootstrap 合并进
    /// 引擎覆盖表(此前解析后无消费方,是死配置)。
    #[serde(default)]
    pub context_window: Option<u32>,
    /// v1.10 功能4:思考强度默认档(`low` / `medium` / `high` / `max` /
    /// `ultra`)。存原始字符串、加载期不校验(坏值仅 warn 后忽略,不让
    /// 整份配置反序列化失败);消费方(exec bootstrap → `AgentConfig
    /// .set_effort`)用 `ReasoningEffortMirror::from_str` 大小写不敏感解析。
    /// 实际发 wire 前由 `zhuye_llm::reasoning_effort` 按模型族钳制
    /// (qwen→high / deepseek→max / OpenAI→ultra / 未知→high)。
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub input_price_micro_usd_per_mtok: Option<u64>,
    #[serde(default)]
    pub output_price_micro_usd_per_mtok: Option<u64>,
}

impl ModelSection {
    pub fn input_price_usd_per_mtok(&self) -> Option<f64> {
        self.input_price_micro_usd_per_mtok
            .map(|v| v as f64 / 1_000_000.0)
    }
    pub fn output_price_usd_per_mtok(&self) -> Option<f64> {
        self.output_price_micro_usd_per_mtok
            .map(|v| v as f64 / 1_000_000.0)
    }
}

/// `[context_windows]` 段:per-model 上下文窗口覆盖表。
///
/// 优先级:该表 > 内置 `context_window_for` 静态回退表 > `None`。
/// key 不区分大小写(TOML 解析后 `ZhuyeConfig::context_window_overrides` 会 lowercase)。
///
/// 支持两种 TOML 写法:
/// 1. 扁平 key/value(推荐):
///    ```toml
///    [context_windows]        # 段名
///    "MiniMax-M3" = 1000000   # 模型名 → 上下文 token 数
///    "qwen36-1m" = 1000000    # 模型名 → 上下文 token 数
///    ```
/// 2. 嵌套 `entries` 子段:
///    ```toml
///    [context_windows.entries]   # 嵌套子段
///    "MiniMax-M3" = 1000000   # 模型名 → 上下文 token 数
///    ```
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ContextWindowsSection {
    pub entries: HashMap<String, u32>,
}

impl<'de> Deserialize<'de> for ContextWindowsSection {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 先反序列化为 raw HashMap;允许多种形态,最后归并到 `entries`。
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            Flat(HashMap<String, u32>),
            Nested {
                #[serde(default)]
                entries: HashMap<String, u32>,
            },
        }
        let raw = Either::deserialize(deserializer)?;
        let entries = match raw {
            Either::Flat(m) => m,
            Either::Nested { entries } => entries,
        };
        Ok(ContextWindowsSection { entries })
    }
}

impl ContextWindowsSection {
    /// 取归一化(去 provider/ollama-tag,小写化)后的窗口大小。
    /// key 完全匹配(归一化后优先)→ **单向前缀**匹配(查询名以配置键
    /// 为前缀;多候选取最长配置键,不随 HashMap 迭代序漂移)→ 首个命中。
    ///
    /// 反方向(配置键比查询名更具体)不匹配:否则查询 `gpt-4` 会命中
    /// 配置 `gpt-4o` 的窗口,把长型号的窗口配给短名模型,自适应输出
    /// 预算按错误窗口放大即超窗。与 `zhuye_llm::context_window_override_for`
    /// 同口径。
    pub fn lookup(&self, model_spec: &str) -> Option<u32> {
        let key = zhuye_llm::normalize_model_spec(model_spec);
        if key.is_empty() {
            return None;
        }
        // 精确匹配(归一化后):先查原始键命中(零分配快路径),再对配置条目键统一
        // 归一化比对,避免 `"MiniMax-M3"` 这类混合大小写键漏掉精确命中并被较短
        // 小写通用键(如 `"minimax"`)覆盖。多条碰撞时按归一化前原键字典序稳定取胜。
        if let Some(v) = self.entries.get(&key) {
            return Some(*v);
        }
        if let Some((_, v)) = self
            .entries
            .iter()
            .filter(|(k, _)| zhuye_llm::normalize_model_spec(k) == key)
            .min_by(|(a, _), (b, _)| a.cmp(b))
        {
            return Some(*v);
        }
        // 单向前缀匹配,同样对配置键归一化后取最长规范键(长度相等按原键字典序确定)。
        self.entries
            .iter()
            .filter_map(|(k, v)| {
                let norm = zhuye_llm::normalize_model_spec(k);
                (!norm.is_empty() && key.starts_with(norm.as_str())).then_some((norm.len(), k, *v))
            })
            .max_by(|(la, ka, _), (lb, kb, _)| la.cmp(lb).then_with(|| kb.cmp(ka)))
            .map(|(_, _, v)| v)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct GoalSection {
    pub max_turns: Option<u32>,
    pub verification_model: Option<String>,
    pub verify_timeout_seconds: Option<u64>,
}

/// v1.x:模型侧工具结果预算配置,宿主事件保留原始结果。
/// ```toml
/// [tool_results]
/// max_inline_bytes = 8000     # 文本字节上限,最多为引擎的 12 KiB 上限
/// preview_chars = 2000        # 落盘回执的预览字符数
/// persist = true              # false = 不落盘,超限走中间截断
/// ```
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
pub struct ToolResultsSection {
    /// 文本字节上限(超限落盘 / 截断)。
    pub max_inline_bytes: Option<usize>,
    /// 信封内预览字符数。
    pub preview_chars: Option<usize>,
    /// 是否落盘全文;false = 中间截断不写文件。
    pub persist: Option<bool>,
    /// 超限落盘后是否生成按线程隔离的 Artifact 定位句柄（`SpillLocator`）。
    #[serde(default)]
    pub emit_locator: Option<bool>,
}

/// 工具执行记录配置。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ToolJournalSection {
    /// 开启后,有副作用工具必须先成功记录才能执行。
    #[serde(default)]
    pub strict: bool,
}

/// 同一会话的回合调度策略。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct TurnSchedulingSection {
    /// 启用后用户输入按顺序排队。
    #[serde(default)]
    pub serial: bool,
}

/// 任务树共享预算配置。
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
pub struct TaskBudgetSection {
    /// 任务树 token 估算上限。
    pub total_tokens: Option<u64>,
    /// 从根任务开始计算的截止时间,单位为秒。
    pub deadline_seconds: Option<u64>,
    /// 根任务及其子代理可派发的子代理总数。
    pub subagent_dispatches: Option<u64>,
    /// 为最终答复保留的 token 额度。
    #[serde(default)]
    pub final_answer_tokens: u64,
    /// 任务树最大 USD 费用上限。
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
}

impl TaskBudgetSection {
    /// 转为引擎账本参数。
    pub fn limits(&self) -> zhuye_llm::task_budget::TaskBudgetLimits {
        zhuye_llm::task_budget::TaskBudgetLimits {
            total_tokens: self.total_tokens,
            duration: self.deadline_seconds.map(std::time::Duration::from_secs),
            subagent_dispatches: self.subagent_dispatches,
            final_answer_tokens: self.final_answer_tokens,
            max_cost_usd: self.max_cost_usd,
        }
    }
}

/// 归一化后的预算设置(引擎无关的镜像结构 —— config 不依赖
/// tools,tools→hooks→config 的依赖环由本结构规避;exec bootstrap
/// 负责转换成 `zhuye_tools::result_budget::ResultBudget`)。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultsSettings {
    pub max_inline_bytes: usize,
    pub preview_chars: usize,
    pub persist: bool,
    pub emit_locator: bool,
}

impl ToolResultsSection {
    /// 归一化:逐字段回落默认(`Some` 才覆盖)。
    pub fn resolved(&self) -> ToolResultsSettings {
        let (max_inline, preview) = zhuye_tools_defaults();
        ToolResultsSettings {
            max_inline_bytes: self.max_inline_bytes.unwrap_or(max_inline),
            preview_chars: self.preview_chars.unwrap_or(preview),
            persist: self.persist.unwrap_or(true),
            emit_locator: self.emit_locator.unwrap_or(true),
        }
    }
}

/// 引擎默认值镜像(与 `zhuye_tools::result_budget::ResultBudget::default`
/// 对齐;此处字面量与该 Default 保持同步,测试锁定)。
pub fn zhuye_tools_defaults() -> (usize, usize) {
    (100_000, 2_000)
}

/// v1.x:prompt cache 保温(cache warming)配置。全部字段可选,
/// 缺省回落引擎默认(`zhuye_llm::CacheWarmingSettings::default()`)。
///
/// ```toml
/// [cache_warming]
/// enabled = true                  # 默认 false —— 自发花钱,必须显式开启
/// min_expected_savings_usd = 0.05 # 期望节省低于此值不保温
/// idle_probability = 0.15         # 空闲期延续概率
/// ttl_secs = 300                  # 缓存 TTL 覆盖(缺省按断点推导:5m/1h)
/// min_context_tokens = 1024       # 低于此规模不保温
/// max_idle_window_secs = 1800     # 空闲保温最长窗口
/// max_turn_window_secs = 3600     # 回合内保温最长窗口
/// force = false                   # 测试逃生门:跳过定价/命中观测门控
/// ```
///
/// 注意:含 `f64` 字段,故只 derive `PartialEq`(热重载 diff 依赖)。
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
pub struct CacheWarmingSection {
    /// 总开关,默认 false。
    pub enabled: Option<bool>,
    /// 期望节省阈值(USD)。
    pub min_expected_savings_usd: Option<f64>,
    /// 空闲期延续概率(0.0-1.0)。
    pub idle_probability: Option<f64>,
    /// TTL 显式覆盖(秒);缺省取请求各断点 TTL 的最小值(默认配置 1h)。
    pub ttl_secs: Option<u64>,
    /// prompt 规模门槛(token)。
    pub min_context_tokens: Option<u32>,
    /// 刷新安全边际(秒)。
    pub refresh_margin_secs: Option<u64>,
    /// 空闲保温最长窗口(秒)。
    pub max_idle_window_secs: Option<u64>,
    /// 回合内保温最长窗口(秒)。
    pub max_turn_window_secs: Option<u64>,
    /// 测试逃生门:跳过定价 / 命中观测 / 规模门控(配合 mock provider
    /// 的端到端测试)。生产配置不应开启。
    pub force: Option<bool>,
}

impl CacheWarmingSection {
    /// 归一化为引擎设置:逐字段回落默认(`Some` 才覆盖)。
    pub fn resolved(&self) -> zhuye_llm::CacheWarmingSettings {
        let mut s = zhuye_llm::CacheWarmingSettings::default();
        if let Some(v) = self.enabled {
            s.enabled = v;
        }
        if let Some(v) = self.min_expected_savings_usd {
            s.min_expected_savings_usd = v;
        }
        if let Some(v) = self.idle_probability {
            s.idle_continuation_probability = v;
        }
        if let Some(v) = self.ttl_secs {
            s.ttl_secs = Some(v);
        }
        if let Some(v) = self.min_context_tokens {
            s.min_context_tokens = v;
        }
        if let Some(v) = self.refresh_margin_secs {
            s.refresh_margin_secs = v;
        }
        if let Some(v) = self.max_idle_window_secs {
            s.max_idle_window_secs = v;
        }
        if let Some(v) = self.max_turn_window_secs {
            s.max_turn_window_secs = v;
        }
        if let Some(v) = self.force {
            s.force = v;
        }
        s
    }
}

// ── 脱敏 / 钩子 ──────────────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SanitizeSection {
    pub enabled: Option<bool>,
    pub marker: Option<String>,
    pub disable_default_patterns: Option<bool>,
    pub extra_patterns: Option<Vec<String>>,
    /// F03:PII 脱敏档位 —— `"off"` / `"observe"`(默认,只统计)/
    /// `"enforce"`(改写正文)。覆盖手机号 / 身份证 / 邮箱 / 银行卡 / IPv4。
    pub pii: Option<String>,
}

/// v1.x:输入侧提示注入检测(`[prompt_guard]`)。F01 起**默认开启**;
/// 工具输出进入模型上下文前被扫描(`Block` 裁决拦截输出,`Review`
/// 在 metadata 标注),外部工具(MCP/plugin/runtime)注册时扫描
/// name+description,`Block` 拒绝注册。`enabled = false` 显式关闭;
/// env `ZHUYE_PROMPT_GUARD=1/0` 压开/压关(优先于 config)。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PromptGuardSection {
    pub enabled: Option<bool>,
}

/// 来源治理配置。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProvenanceSection {
    /// `observe`(默认)、`enforce` 或 `off`。
    pub mode: Option<String>,
}

/// 动态上下文配置。
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DynamicContextSection {
    /// 将记忆和待办作为版本化尾部上下文注入;默认关闭。
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HooksSection {
    pub enabled: Option<Vec<String>>,
    /// v1.x:显式禁用的 hook 名(持久化 `HookEngine::disable` 状态)。
    /// 名称即注册名:内置 hook 用短名(`search_budget` 等),插件 hook 用
    /// `plugin:<插件id>:<事件>#<序号>`。注册后统一 apply,先注册后禁用
    /// 的顺序由 `build_engine` 保证。
    #[serde(default)]
    pub disabled: Option<Vec<String>>,
    #[serde(default)]
    pub search_budget: Option<SearchBudgetSection>,
    #[serde(default)]
    pub test_runner: Option<TestRunnerSection>,
    #[serde(default)]
    pub plan_completion: Option<PlanCompletionSection>,
    #[serde(default)]
    pub verification: Option<VerificationSection>,
    #[serde(default)]
    pub langfuse_tracker: Option<LangfuseSection>,
    #[serde(default)]
    pub read_before_edit: Option<ReadBeforeEditSection>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchBudgetSection {
    pub max_calls: Option<u32>,
    pub search_tools: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct TestRunnerSection {
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PlanCompletionSection {
    pub strict: Option<bool>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct VerificationSection {
    pub run_on_stop: Option<bool>,
    pub test_command: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LangfuseSection {
    pub enabled: Option<bool>,
    pub endpoint: Option<String>,
    pub public_key: Option<String>,
    pub secret_key: Option<String>,
    pub export_mode: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReadBeforeEditSection {
    pub enabled: Option<bool>,
    pub mtime_drift_tolerance_ms: Option<u64>,
}

// ── 测试 ─────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
