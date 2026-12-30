//! `AgentConfig` — `AgentThread` 的运行时配置。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;
use zhuye_llm::{RoutingPolicy, SharedQuotaTracker};
use zhuye_protocol::{
    AbortReason, ApprovalPolicy, PermissionMode, ReasoningEffortMirror, ThreadId,
};
use zhuye_tools::{ApprovalContext, SessionWorktreeState};

use super::env::DEFAULT_MAX_ITERATIONS;
use super::m4::M4Deps;

/// 回合生命周期扩展回调（由 `PluginRuntime` 等插件宿主实现，通知回合开始与收敛完成，
/// 以协调 `DeferredForActiveSessions` 代际切换时机）。
#[async_trait::async_trait]
pub trait SessionTurnLifecycle: Send + Sync {
    /// 回合进入执行前触发。
    async fn on_turn_start(&self, session_id: ThreadId);

    /// 回合结束（含正常完成、取消或钩子拒止退出）后触发。
    async fn on_turn_finish(&self, session_id: ThreadId);
}

/// 命令目录热重扫器（由 `session` / `PluginRuntime` 挂载，响应 `Op::RescanExtensions.commands`）。
pub trait CommandsRescanner: Send + Sync {
    /// 重新扫描工作区与全局命令目录，返回有效命令总数。
    fn rescan_commands(&self, workspace: &std::path::Path) -> usize;
}

/// `AgentThread` 的运行时配置。
#[derive(Clone)]
pub struct AgentConfig {
    /// 默认 model spec(如 `"openai/gpt-4o"`、`"anthropic/claude-3-5-sonnet-latest"`)。
    ///
    /// v0.2.2 起改为 `Arc<RwLock<String>>`:`exec` 的热重载 task 会在
    /// `~/.zhuye/config.toml` 变更时调 `set_model()` 写入新值,后续 turn
    /// 通过 [`Self::current_model`] 读到最新 spec。`Clone` 走 `Arc`,所有
    /// 副本共享同一把锁 —— 见 `submission_loop` 把 `cfg` 移到 `AgentThread`
    /// 之后多处持有 `cfg.clone()` 的语义不变。
    pub model: Arc<RwLock<String>>,
    /// v1.x Plan mode:会话级 `PermissionMode` 状态机。
    ///
    /// 同样用 `Arc<RwLock<…>>` 镜像 `model` 的热重载 pattern:`/plan`
    /// slash 或 `EnterPlanModeTool` 触发后由 `submission_loop` 调
    /// [`Self::set_permission_mode`] 写入新值,所有 hook 引擎(包括
    /// `PlanModeGate`)和 tool queue 通过 [`Self::permission_mode`]
    /// 读到最新 mode。默认 `PermissionMode::Auto`(普通执行模式)。
    pub permission_mode: Arc<RwLock<PermissionMode>>,
    /// 会话级固定的审批策略（`None` = 未固定，沿用回合覆盖与 `permission_mode` 默认门控）。
    /// 由桌面端在切换/绑定/提交会话时固定，保证 `goal-cont-*`、`bg-wake-*`、`queue_driver`
    /// 与后续回合权限一致。
    pub approval_policy: Arc<RwLock<Option<ApprovalPolicy>>>,
    /// 侧通道审批仅读取父会话模式,不允许侧通道修改父会话状态。
    pub inherited_approval_mode: Option<Arc<RwLock<PermissionMode>>>,
    /// 工作区根路径 —— 各工具相对该路径操作。
    ///
    /// v1.x Git worktree:`EnterWorktreeTool` / `ExitWorktreeTool` 通过
    /// [`Self::set_workspace`] 热切换;`ToolContext.workspace` 持有同一把
    /// `RwLock`,后续 tool 调用立刻读到新路径。
    pub workspace: Arc<RwLock<PathBuf>>,
    /// 当前 worktree 隔离会话;`None` 表示未进入 worktree。
    pub worktree: Arc<RwLock<Option<SessionWorktreeState>>>,
    /// 协作式取消令牌(Ctrl-C、`Op::Interrupt` 等)。
    pub cancel: CancellationToken,
    /// M4 依赖。测试中全为 `None`;`exec` 在启动时填充。
    /// 为 `None` 时 submission loop 回退到 no-op / 空实现,
    /// 保证既有测试继续可用。
    pub m4: Option<M4Deps>,
    /// 要求有副作用工具在执行前写入受支持的工具执行记录。
    pub strict_tool_journal: bool,
    /// 同一会话的用户回合按到达顺序串行执行。
    pub serial_turns: bool,
    /// 进程内串行历史作为子会话续派的权威上下文。
    pub in_memory_history_authoritative: bool,
    /// 根任务的预算参数;缺省时不启用任务树预算。
    pub task_budget_limits: Option<zhuye_llm::task_budget::TaskBudgetLimits>,
    /// 子代理继承的当前根任务账本。
    pub inherited_task_budget: Option<Arc<zhuye_llm::task_budget::TaskBudget>>,
    /// 串行子会话每次续派时注入当前根任务账本。
    pub inherited_task_budget_slot:
        Option<Arc<RwLock<Option<Arc<zhuye_llm::task_budget::TaskBudget>>>>>,
    /// 来源污染状态由会话及其子代理共享。
    pub provenance_tracker: Arc<zhuye_tools::sanitize::provenance::TaintTracker>,
    /// 来源治理默认只观察。
    pub provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode,
    /// 将动态记忆和待办从稳定提示词移到版本化尾部上下文。
    pub dynamic_context: bool,
    /// 恢复时尚未告知宿主的未知工具执行。
    pub recovered_tool_executions:
        Arc<parking_lot::Mutex<Vec<zhuye_protocol::ToolExecutionUncertainEvent>>>,
    /// M6:安装回合级 `ApprovalGate`,让 `Prompt` 权限工具走
    /// `EventMsg::ApprovalRequest`。headless `exec` 的 JSONL
    /// 路径默认 `false`;TUI / lib facade 构造线程时打开。
    /// 高级用法还可通过 `ZHUYE_APPROVALS=1` 环境变量启用。
    pub approvals: bool,
    /// 会话及子代理共享的审批 waiter / session allow 状态。
    pub approval_context: ApprovalContext,
    /// 本线程是否处于子代理作用域(由子代理 factory 在构造子 cfg 时置位)。
    /// 经 `shared_tool_context()` 传入每个 `ToolContext`,写类工具据此对
    /// 越界写保持 `PathEscape` 硬拒 —— 父级的权限放行只扩大审批面,不扩大
    /// 子代理的文件系统沙箱。主线程(`AgentConfig::new` 默认)恒为 `false`。
    pub subagent_scope: bool,
    /// v1.0 多 Provider 路由:角色 → spec slot 的路由策略。
    ///
    /// `model_call` 入口用 `policy.resolve(Role::Main)` 拿到 spec,失败
    /// 时由 `ModelRegistry::next_for` 在 pool 内自动切下一个 credential。
    /// 默认 `Arc::new(RwLock::new(Arc::new(RoutingPolicy::default())))`;`exec::bootstrap_m4`
    /// 在读到 `[routing]` 段后调 [`Self::with_policy`] 或 [`Self::set_policy`] 替换为实际策略。
    pub policy: Arc<RwLock<Arc<RoutingPolicy>>>,
    /// v1.x S4:`/effort low|medium|high` 透传槽。`model_call` 入口读
    /// 当前值构造 `ChatRequest::thinking`,下一轮 LLM 调用立刻生效。
    ///
    /// 与 `permission_mode` 同 pattern:`submission_loop` 在收到
    /// `Op::SetEffort` 后调 [`Self::set_effort`] 写入;`Clone` 后多副本
    /// 共享同一把 `RwLock`。默认 `Low`,与 OpenAI 默认 reasoning 强度一致。
    pub effort: Arc<RwLock<ReasoningEffortMirror>>,
    /// 标记是否通过 `[model].reasoning_effort`、`Op::SetEffort` 或路由钩子显式设置过
    /// thinking 档位。仅当显式设置或档位高于 `Low` 时，才为 Anthropic/Google 映射为
    /// `ThinkingConfig::Enabled { budget_tokens }`，避免破坏未配置思考时的保温重放契约。
    pub effort_explicit: Arc<AtomicBool>,
    /// S5a:可选 permission resolver,注入 `ApprovalGate::with_state`。
    /// TUI / exec 从 `FilePermissionStore` 构造;测试 / headless
    /// 默认 `None`(modal-only 行为)。
    pub permission_resolver: Option<Arc<dyn zhuye_permissions::PermissionResolver>>,
    /// P2 `yolo-classifier`:Auto 模式下的启发式审批分类器,注入
    /// `ApprovalGate`(经 `submission_loop` per-turn 设置)。`None` = Auto
    /// 模式落到 modal(向后兼容)。
    pub yolo_classifier: Option<Arc<dyn zhuye_permissions::YoloClassifier>>,
    /// 异步 YOLO 审批分类器（如 [`super::LlmYoloClassifier`]），未配置时回退同步 `yolo_classifier`。
    pub async_yolo_classifier: Option<Arc<dyn zhuye_permissions::AsyncYoloClassifier>>,
    /// YOLO 自动批准的置信度阈值(>= 此值才信任 Allow 建议)。默认 0.8。
    pub yolo_threshold: f32,
    /// v1.2 P1-12:会话级累计 token 用量(跨所有 turn 累加,镜像 `model` /
    /// `effort` 的 `Arc<RwLock<…>>` 共享模式)。`model_call` 每次调用后
    /// 累加 `_usage`;`get_context_remaining` 工具 / 预算检查都读这把锁。
    /// 与 `AgentState.total_usage`(单 turn 累加、每 turn reset)正交。
    pub session_usage: Arc<RwLock<zhuye_protocol::TokenUsage>>,
    /// 会话级 64 位精确累计总 token（与 `session_usage` 同源原子累加，防止超长会话突破 `u32` 上限后失真）。
    pub session_total_tokens_u64: Arc<std::sync::atomic::AtomicU64>,
    /// v1.2 P1-12:会话级 token 预算硬上限。`None` = 仅靠 `max_iterations`;
    /// `Some(n)` = `session_usage.total_tokens >= n` 时终止当前 turn
    /// (`TurnStatus::TokenBudgetExceeded`)。`exec` 启动期从
    /// `[token_budget].session_total_tokens` / env 解析填入。用 `Arc<RwLock>`
    /// 包裹(同 `model` / `effort` pattern),让 `handle_reload` 热重载后
    /// 下一轮 `model_call` 通过共享句柄读到新值。
    pub token_budget: Arc<RwLock<Option<u64>>>,
    /// `[token_budget].per_turn_input_tokens` 单次 LLM 请求估算输入 token 硬上限（`None` = 不限制）。
    pub per_turn_input_tokens: Arc<RwLock<Option<u32>>>,
    /// `[token_budget].max_cost_usd` 会话累计美元支出上限（`None` = 不限制）。
    pub max_cost_usd: Arc<RwLock<Option<f64>>>,
    /// 会话与子代理共享的美元开销账本（支撑 pre-check 熔断、跨 `--resume` 水合与归因统计）。
    pub spend_ledger: Arc<parking_lot::Mutex<zhuye_llm::SpendLedger>>,
    /// `[ask_user_question].default_timeout_secs` 覆盖（`None` = 使用 ApprovalGate 默认 900s）。
    pub ask_user_question_timeout_secs: Arc<RwLock<Option<u64>>>,
    /// agent 主循环全局迭代上限(`model_call` 进入次数)。默认
    /// [`DEFAULT_MAX_ITERATIONS`] (0 = 无上限，参考 Codex / Antigravity 交互式策略)。`exec`
    /// 启动期从 env `ZHUYE_MAX_ITERATIONS` / TOML
    /// `active.max_iterations` 解析填入。用 `Arc<RwLock>` 包裹(同
    /// `model` / `token_budget` pattern),让 `handle_reload` 热重载后下一轮
    /// `submission_loop` 通过共享句柄读到新值。可被 `AgentDefinition.max_turns`
    /// / `SubAgentSpec.max_turns` 进一步收紧(全局为 0 时仍尊重子代理上限)。
    pub max_iterations: Arc<RwLock<u32>>,
    /// v1.2 P1-12:当前 model 的上下文窗口大小(token)。引擎在
    /// `SessionConfigured` 时用 `zhuye_llm::context_window_for` 算出后写入
    /// (热重载切 model 后刷新)。`get_context_remaining` 工具读它做分母。
    pub context_window_size: Arc<RwLock<Option<u32>>>,
    /// 最近一次 LLM 调用的当前上下文 `input_tokens`,共享给 `ToolContext` 以
    /// 供 `get_context_remaining` 计算本轮真实窗口余量。
    pub last_context_tokens: Arc<RwLock<Option<u32>>>,
    /// Per-model 上下文窗口覆盖表(从 config.toml `[context_windows]` 段读入,
    /// 优先于内置 `context_window_for` 静态回退表,让私端/新模型无需改代码)。
    /// submission_loop 在 `SessionConfigured` 时先查这个 map,再走回退表。
    pub context_window_overrides: Arc<RwLock<HashMap<String, u32>>>,
    /// v1.2 P1-12(已有-B):`/compact` 手动触发标志。`Op::Compact` 设置
    /// `true`,下一个 turn 的 `pre_loop` 据此强制运行 compactor(无视
    /// trigger_tokens 阈值),压缩后清零。共享 `Arc<RwLock>` 让
    /// `submission_loop` 的 `Op::Compact` 分支与 `pre_loop` 节点通信。
    pub force_compact_next: Arc<RwLock<bool>>,
    /// v1.x:`/compact <指示>` 的用户附加指示槽。`Op::Compact` 写入,
    /// 下一个 turn 的 `pre_loop` 取出并清零,注入摘要 prompt
    /// (「## 用户附加指示」段)。`None` = 无附加指示。
    pub compact_focus: Arc<RwLock<Option<String>>>,
    /// v1.2 P1:本地 Langfuse 式日志 sink。由 `exec` /
    /// `zhuye-tui` 在 bootstrap 时按 `[telemetry]` 配置构造。
    /// `None` = telemetry 关闭(测试 / 旧调用方)。
    pub telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    /// 会话级「当前 todo 清单」槽 —— 渲染好的紧凑文本(注入给模型)。
    ///
    /// `TodoWrite` 把清单写进 `ToolOutput.metadata.todos` —— 那是**输出
    /// 通道**:GUI 能展示,但没有任何组件把它**回灌进模型上下文**,于是
    /// 清单「只出不进」,LLM 写完即忘。
    ///
    /// 本槽(`Arc` → 跨 `AgentConfig` 的 clone 共享,跨回合存活)由
    /// `tool_exec` 写、`pre_loop` 读并注入进 core prompt。
    pub todos_slot: Arc<RwLock<Option<String>>>,
    /// 配额追踪器载体(主要供 `CacheWarmingScheduler` 与 `model-routing` 插件读取;
    /// 核心 `model_call` 不再直接消费)。
    pub quota_tracker: Option<SharedQuotaTracker>,
    /// 工具级环境变量(从 `config.toml` 的 `[web_search]` 等段注入)。
    /// `shared_tool_context()` 把它 clone 到每个 `ToolContext.env`,
    /// 让 `web_search` 等工具读到 `BRAVE_API_KEY` 等密钥。缺省空 map。
    pub tool_env: HashMap<String, String>,
    /// v1.x:可选的 session id。`None`(默认)= `submission_loop` 内部
    /// `ThreadId::new()` 自行分配(历史行为);`Some(id)` = 外部预分配,
    /// 让 recorder 文件名、`SessionMeta.session_id`、`SessionConfigured`
    /// 报告的 id 三者一致。TUI / 需要持久化的调用方在构造 recorder 前
    /// 预分配 id 并通过 [`Self::with_session_id`] 注入,避免"文件名 id
    /// 与 JSONL 内 SessionMeta id 不一致"的漂移。
    pub session_id: Option<ThreadId>,
    /// v1.x resume:`--resume` / `-c` 续作时,从历史 JSONL 回放出的
    /// 先前对话消息。submission_loop 在**首个 turn** 把这些消息**前置**
    /// 到当前用户输入之前,让 `pre_loop` 把它们 seed 进
    /// `state.messages`,恢复的 agent 因此记得历史上下文。
    ///
    /// 此前 resume 分支只用了 `bundle.initial_messages.len()` 拼一条
    /// system-reminder,真正的历史被丢弃 —— 恢复后的 agent 毫无记忆。
    /// 普通路径(non-resume)留空,行为不变。
    ///
    /// 关键:只在首个 turn 消费一次。`Arc<RwLock<Vec>>` 让
    /// submission_loop 消费后清空,避免后续跨提交 turn 再次前置造成
    /// 历史重复(`[old, resume, reply, old, new]` —— 历史 echo)。
    pub preload_messages: Arc<RwLock<Vec<zhuye_llm::ChatMessage>>>,
    /// v1.x Plan mode:`submission_loop` 在 `Op::Interrupt` / 自然 turn
    /// 失败路径写入最近一次 abort 原因,下一次 turn 的 `pre_loop` 用
    /// `take_last_abort_reason()` 一次性消费后注入 ephemeral system
    /// block,提醒 LLM「上轮被中断,在 Plan mode 下应当收尾并调
    /// `ExitPlanMode`」。
    ///
    /// 走 take-once 语义(`take` 而非 `get`)保证:
    /// 1. 中断信号只对「紧邻的下一个 turn」生效,不会被多 turn 重复消费
    ///    造成持续唠叨。
    /// 2. 普通 turn 失败(`TurnAborted` 但不是用户主动中断)同样会被记
    ///    录 —— `pre_loop` 自己决定是否要在 Plan mode 下提示。
    ///
    /// 默认 `None`;`Clone` 共享同一把 `RwLock`,与 `permission_mode`
    /// 镜像。
    pub last_abort_reason: Arc<RwLock<Option<AbortReason>>>,
    /// v1.4 A1:子代理运行注册表(在飞子代理的取消令牌表)。
    ///
    /// `None`(默认)= 本线程不追踪子代理(测试 / 纯库使用),
    /// `Op::Interrupt { child_id }` 定向分支在此情况下退化为 warn;
    /// `Some` = 注册表由调用方创建后同时注入本配置与 `SubAgentFactory`
    /// (两者共享同一 `Arc`),`spawn` 登记、`SpawnedChild` 终态注销。
    /// `Clone` 走 `Arc`,所有副本共享同一张表。
    pub subagent_runtime: Option<Arc<crate::subagent_registry::SubagentRuntimeRegistry>>,
    /// v1.4 C1:本线程自己的子代理状态槽(仅当本线程是某个父会话 spawn
    /// 的子代理时为 `Some`,由工厂在 spawn 时注入)。子代理的
    /// submission_loop / tool_exec 在关键节点(回合结束、工具开始/结束)
    /// 向槽写快照,父会话经状态中心查询 —— 读取方永不阻塞子代理。
    /// `None` = 主会话 / 测试(不自报告)。
    pub subagent_status: Option<Arc<crate::subagent_registry::SubagentStatusSlot>>,
    /// 在飞异步子代理登记表(异步派发 + 回合挂起激活的共享状态)。
    ///
    /// `AgentConfig::new` 为**每个线程**新建一份 —— 子代理 factory 用
    /// `AgentConfig::new` 构造子配置,子代理线程因此天然拿到自己的表,
    /// 孙代理的完成不会误唤醒父回合。`Clone` 走 `Arc`,同线程内的
    /// 多份配置副本共享同一张表。
    ///
    /// 工具侧经 `ToolContext.pending_subagents` 写(登记 / 回填终态),
    /// 引擎侧经 `NodeContext.pending_subagents` 读(回合收尾前挂起等待)。
    pub pending_subagents: Arc<zhuye_tools::PendingSubagentRegistry>,
    /// v1.x:`[sandbox]` 段解析出的 OS 沙箱默认开关。
    /// `None` = 配置未表态 → 每 turn 的 `sandbox_policy` 未指定时跟随
    /// env(`OsSandbox::from_env`);`Some(b)` = 配置表态,Op 未覆盖时生效。
    /// 修复 `os_level = Some(false)` 此前不生效的缺口(headless 曾用
    /// `unsafe set_var` 桥接,且只桥接 `Some(true)`)。
    /// v1.x:side-channel driver(用户驱动的并发 agent)。`None` =
    /// 未配置(库路径默认),`Op::StartSideChannel` 以 Error 事件应答。
    pub side_channel_driver: Option<crate::side_channel::SideChannelDriver>,
    /// v1.x:输入侧提示注入检测(prompt injection guard)。`Some` 时
    /// 工具输出在进入模型上下文前被扫描:`Block` 替换为 guard 错误,
    /// `Review` 在 metadata 标注。F01 起默认开启;headless 按
    /// `[prompt_guard] enabled = false` / `ZHUYE_PROMPT_GUARD=0` 关闭。
    pub prompt_guard: Option<Arc<zhuye_sanitize::prompt_guard::PromptGuard>>,
    /// F01:guard 裁决统计(定义侧在 `ToolRegistry`、输出侧在
    /// `ToolExecutionQueue`,共享同一实例)。`None` = guard 未启用。
    pub guard_stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    pub sandbox_default: Option<bool>,
    /// v1.x:`[sandbox].writable_dirs` 透传(workspace 之外额外可写目录)。
    pub sandbox_writable: Vec<PathBuf>,
    /// v1.x:`[sandbox].allow_network` 透传。
    pub sandbox_network: Option<bool>,
    /// `[sandbox].network_allowlist` 出站域名白名单透传。
    pub sandbox_network_allowlist: Vec<String>,
    /// `[sandbox].strict_network` 严格出站白名单策略透传。
    pub sandbox_strict_network: bool,
    /// 会话级 `.git` 归属快照(见 `zhuye_sandbox::GitProtectionSnapshot`)。
    /// `AgentConfig::new` 创建,整条会话(含子代理)共享同一份判定;
    /// 经 `tool_context()` 透传到每个 `ToolContext`。
    pub git_protection: Option<zhuye_sandbox::GitProtectionSnapshot>,
    /// `[sandbox].protect_git` 配置透传：`None` = 默认保护（`FullAccess` 回合放开），
    /// `Some(true)` = 始终只读保护 `.git`，`Some(false)` = 允许写入工作区 `.git`。
    pub sandbox_protect_git: Option<bool>,
    /// v1.11 桌面#3:复杂度分级路由 —— effort 档位 → 模型 spec 映射
    /// (config `[routing.main.complexity]`,bootstrap / 热重载装配;
    /// core 不读 config)。`model_call` 在 effort 档位命中映射时覆盖
    /// initial spec(「简单任务用快模型、复杂任务用旗舰模型」);空表 =
    /// 不启用(纯 effort 档位,模型不变)。
    pub effort_model_routes: Arc<RwLock<HashMap<ReasoningEffortMirror, String>>>,
    /// v1.x:prompt cache 保温(cache warming)调度器。常驻(默认
    /// disabled,全部行为 no-op);`config.toml` `[cache_warming]
    /// enabled = true` / `AgentConfig::enable_cache_warming` 开启。
    /// 候选槽由 `model_call` 喂,turn 边界排程 —— 见
    /// [`crate::cache_warming`] 模块文档(零污染不变式)。
    pub cache_warming: Arc<crate::cache_warming::CacheWarmingScheduler>,
    /// v1.x:缓存代际计数器。任何改变下一请求 wire 前缀的变更
    /// (rewind / compact / model / effort / tools / prompt 切换 /
    /// 配置重载 / 远程工具注册)都 [`Self::bump_cache_generation`]
    /// 一次;保温调度器 fire 时比对候选代际,不一致即视为前缀过期。
    pub cache_generation: Arc<std::sync::atomic::AtomicU64>,
    /// v1.x:会话级模型步号计数器(每次 `model_call` 入口 +1)。供
    /// rapid-refill 熔断器(见 [`Self::compact_refill`])等需要跨 turn
    /// 单调步号的机制取值。
    pub model_step_counter: Arc<std::sync::atomic::AtomicU64>,
    /// v1.x:工具结果预算(超长输出落盘 + 信封替换)。`None`(默认,
    /// 未接线)= 历史 no-op;exec bootstrap 按 `[tool_results]` 配置注入。
    /// 工具执行节点在发送宿主事件后应用于模型上下文。
    pub result_budget: Option<Arc<zhuye_tools::result_budget::ResultBudget>>,
    /// v1.x(tool-defer 门控插件,默认关):MCP 工具按需加载。开启后
    /// MCP source 工具不下发完整 schema,只以目录公告进入上下文,模型
    /// 经 `deferred_call` 调用(queue 派发前展开成真实调用,审批照走)。
    pub tool_defer_enabled: bool,
    /// v1.x:compact 摘要请求的主循环前缀槽(最近一次成功请求的
    /// system + 工具目录)。compact 运行在 pre_loop,摘要器读本槽使
    /// 摘要请求命中主前缀缓存(带 cache_skip_write)。`None` = 尚无
    /// 成功请求(摘要器回落历史形态)。
    pub compact_main_prefix: CompactPrefixSlot,
    /// v1.x:Prompt Snapshot 激活槽(借鉴同类 agent 的 prompt-snapshot 做法)。`Some`
    /// 且校验通过(model 一致 + 代际一致)时,`model_call` 的 system 按
    /// 快照字节发送 —— 跨重启 / 跨升级已发送前缀字节不变,缓存不因重新
    /// 渲染而失效。捕获:本进程首个成功模型调用后;失效:代际 bump
    /// (压缩 / 工具集 / prompt 切换等)或模型切换 → 下一成功调用重捕获。
    /// **冻结语义(诚实标注)**:快照冻结了 system 内的记忆 / todo 注入,
    /// 激活期间的新演化在快照失效后可见(resume 会话的已知折衷)。
    pub prompt_snapshot: Arc<parking_lot::RwLock<Option<crate::config::agent::PromptSnapshotSlot>>>,
    /// v1.x(tool-defer):目录公告指纹 —— 目录(名字集合)变化才重新
    /// 公告(append-only 尾部追加;缓存友好)。`None` = 尚未公告过。
    pub deferred_dir_announced: Arc<parking_lot::Mutex<Option<u64>>>,
    /// 已通过 `tool_search` 按需激活的延迟工具列表（按首次发现顺序稳定追加，不打乱已发工具前缀）。
    pub activated_deferred_tools: Arc<RwLock<Vec<String>>>,
    /// v1.x:压缩 rapid-refill 熔断守卫(会话级,跨 turn 共享)。
    /// 压缩后 ≤3 个模型步内再次触发压缩视为 refill,连续 3 次 → 收口
    /// 当前 turn(结构化错误 `compact_rapid_refill`);窗口内的前几次
    /// 跳过压缩并注入提醒。手动 `/compact`(force)绕过守卫。
    pub compact_refill: Arc<parking_lot::Mutex<zhuye_compact::RapidRefillGuard>>,
    /// 由上层 `bootstrap_resumed` 预水合好的会话投影，供 `SessionLedger::open` 直接复用以消除重复 `replay()`。
    #[doc(hidden)]
    pub pre_hydrated: Arc<parking_lot::Mutex<Option<crate::ledger::HydratedSession>>>,
    /// 会话级循环失控守卫，注入每个 `ToolContext` 由 `ToolExecutionQueue` 统一执行
    /// 重复调用与无进展检测（替代原先 `tool_exec` 中的朴素重复检测副本）。
    pub loop_guard: Arc<std::sync::Mutex<zhuye_tools::LoopGuard>>,
    /// Plugin v2 挂载的提示词段贡献器集合（由 `PluginRuntime` 同步写入，`pre_loop` 按位置策略消费）。
    pub plugin_prompt_sections: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>>>>,
    /// Plugin v2 挂载的 LLM 双向流量变换管道（`model_call` 与 `ToolExecutionQueue` 共享）。
    pub plugin_traffic_transforms:
        Arc<RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>>,
    /// Plugin v2 挂载的系统提示词冻结前缀变换器集合（如 `smart-prompt`）。
    pub plugin_prompt_transforms: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::PromptTransform>>>>,
    /// Plugin v2 挂载的工具规格列表变换器集合（如 `smart-prompt`）。
    pub plugin_tool_spec_transforms: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::ToolSpecTransform>>>>,
    /// Plugin v2 挂载的工具结算拦截器集合（在 `ToolCallEnd` 发出与历史落库之前运行）。
    pub plugin_post_tool_settlements:
        Arc<RwLock<Vec<Arc<dyn zhuye_tools::extension::PostToolSettlement>>>>,
    /// Plugin v2 挂载的控制面 `Op` 处理器映射（按 `Op::discriminant()` 路由）。
    pub plugin_op_handlers:
        Arc<RwLock<HashMap<String, Arc<dyn zhuye_tools::extension::PluginOpHandler>>>>,
    /// Plugin v2 挂载的扩展只读状态快照提供者映射（按 `extension_id` 索引，供 `AgentThread::goal_snapshot` 等读取）。
    pub plugin_state_snapshots:
        Arc<RwLock<HashMap<String, Arc<dyn zhuye_tools::extension::ExtensionSnapshotProvider>>>>,
    /// Plugin v2 挂载的权限模式切换监听器集合。
    pub plugin_mode_listeners:
        Arc<RwLock<Vec<Arc<dyn zhuye_tools::extension::PermissionModeListener>>>>,
    /// Plugin v2 挂载的会话中断监听器集合（由 `Op::Interrupt` 触发）。
    pub plugin_interrupt_listeners:
        Arc<RwLock<Vec<Arc<dyn zhuye_tools::extension::SessionInterruptListener>>>>,
    /// Plugin v2 挂载的回合起止监听器集合（供交付物插件在回合开始前采集工作区基线）。
    pub plugin_turn_listeners:
        Arc<RwLock<Vec<Arc<dyn zhuye_tools::extension::SessionTurnListener>>>>,
    /// 当前会话生效的插件能力快照（由 `PluginRuntime` 写入，供握手广播与 `Op::QueryPlugins` 返回）。
    pub plugin_capabilities: Arc<RwLock<zhuye_protocol::PluginsConfiguredEvent>>,
    /// 回合生命周期监听器集合（用于同步插件宿主在途回合状态）。
    pub turn_lifecycle_hooks: Arc<RwLock<Vec<Arc<dyn SessionTurnLifecycle>>>>,
    /// 可选用户命令目录热重扫器（`Op::RescanExtensions.commands == true` 时触发）。
    pub commands_rescanner: Arc<RwLock<Option<Arc<dyn CommandsRescanner>>>>,
    /// 会话级不可绕过审计日志（用于记录审批改参、凭据访问与关键系统变更）。
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
    /// 对话历史 / 默认结构化输出格式（可通过 `ThreadSettingsOverrides.response_format` 按回合覆盖）。
    pub default_response_format: Arc<RwLock<Option<zhuye_llm::ResponseFormat>>>,
    /// 仅测试用于压缩重试指数退避等待上界（毫秒）；`None` 表示沿用默认退避，
    /// 避免测试侧引入 `tokio/test-util` 导致全仓特征分裂与双份编译。
    #[doc(hidden)]
    pub retry_backoff_cap_ms: Option<u64>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self::new("", "")
    }
}

/// v1.x:compact 主前缀槽类型(摘要请求命中主前缀缓存)。
pub type CompactPrefixSlot =
    Arc<parking_lot::RwLock<Option<(zhuye_llm::SystemBlocks, Vec<zhuye_llm::ToolSpec>)>>>;

/// v1.x:Prompt Snapshot 激活槽内容。`generation` 为捕获时的缓存代际,
/// 与 [`AgentConfig::current_cache_generation`] 比对判定失效。
#[derive(Debug, Clone)]
pub struct PromptSnapshotSlot {
    /// 快照适用的完整 model spec。
    pub model: String,
    /// system 块数组(`zhuye_llm::SystemBlocks` 序列化)。
    pub system_json: serde_json::Value,
    /// 捕获时的缓存代际。
    pub generation: u64,
    /// v1.x 修复:捕获时的会话记忆注入文本(`PromptCoreContext.memory`)。
    /// 记忆是**会话期可变注入**(memory 工具写入 / 后台整理都会改
    /// MEMORY.md),旧槽位只按 model + 代际判新鲜 —— 会话内写入的记忆
    /// 永远进不了 system prompt(快照把首次成功调用的 system 逐字冻结,
    /// 写后检索出的新内容被旧字节顶掉;live 场景
    /// memory_write_recall_roundtrip 实测暴露)。快照校验 / 重捕获把
    /// 本字段与当前值比对:内容变了 → 本轮按新值重渲染并发请求,下一
    /// 轮起按新前缀重定格(一次 re-render 是可变内容变化的必要代价,
    /// 稳定期仍享受逐字节回放)。
    pub mutable_memory: String,
    /// v1.x 修复:捕获时的 Persona / 用户偏好注入段
    /// (`PromptCoreContext.persona`,同 `mutable_memory` 口径 —— CLI
    /// `zhuye preference accept` 跨进程改状态后,下一 turn 必须可见)。
    pub mutable_persona: String,
    /// 捕获该快照时的权限模式（`None` = 磁盘恢复旧记录，经段头校验兼容）。
    pub permission_mode: Option<PermissionMode>,
    /// 捕获该快照时的可用工具集合指纹（`None` = 磁盘恢复旧记录，首次命中后按实时值重捕获）。
    pub tools_fingerprint: Option<u64>,
    /// 捕获该快照时的插件 `FrozenHeader` 提示词段落指纹（默认 0，`None` 兼容旧记录）。
    pub frozen_sections_fingerprint: Option<u64>,
}

/// 由父 `AgentThread` 传向子代理 / 派生线程的统一可继承策略快照。
///
/// 子代理仍保留自己的工作区、M4 依赖、rollout recorder、串口历史及状态槽，
/// 仅继承安全、工具环境、预算与路由相关策略。
#[derive(Clone)]
pub struct InheritablePolicy {
    pub strict_tool_journal: bool,
    pub provenance_tracker: Arc<zhuye_tools::sanitize::provenance::TaintTracker>,
    pub provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode,
    pub dynamic_context: bool,
    pub approvals: bool,
    pub approval_context: ApprovalContext,
    pub permission_mode: Arc<RwLock<PermissionMode>>,
    pub inherited_approval_mode: Option<Arc<RwLock<PermissionMode>>>,
    pub permission_resolver: Option<Arc<dyn zhuye_permissions::PermissionResolver>>,
    pub yolo_classifier: Option<Arc<dyn zhuye_permissions::YoloClassifier>>,
    pub async_yolo_classifier: Option<Arc<dyn zhuye_permissions::AsyncYoloClassifier>>,
    pub yolo_threshold: f32,
    pub sandbox_default: Option<bool>,
    pub sandbox_writable: Vec<PathBuf>,
    pub sandbox_network: Option<bool>,
    pub sandbox_network_allowlist: Vec<String>,
    pub sandbox_strict_network: bool,
    pub git_protection: Option<zhuye_sandbox::GitProtectionSnapshot>,
    pub sandbox_protect_git: Option<bool>,
    pub tool_env: HashMap<String, String>,
    pub prompt_guard: Option<Arc<zhuye_sanitize::prompt_guard::PromptGuard>>,
    pub guard_stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    pub context_window_overrides: Arc<RwLock<HashMap<String, u32>>>,
    pub result_budget: Option<Arc<zhuye_tools::result_budget::ResultBudget>>,
    pub tool_defer_enabled: bool,
    pub effort: ReasoningEffortMirror,
    pub effort_explicit: bool,
    pub effort_model_routes: Arc<RwLock<HashMap<ReasoningEffortMirror, String>>>,
    pub policy: Arc<RoutingPolicy>,
    pub quota_tracker: Option<SharedQuotaTracker>,
    pub compactor: Option<Arc<zhuye_compact::Compactor>>,
    pub plugin_traffic_transforms:
        Arc<RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>>,
    pub plugin_prompt_transforms: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::PromptTransform>>>>,
    pub plugin_tool_spec_transforms: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::ToolSpecTransform>>>>,
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
    pub max_cost_usd: Arc<RwLock<Option<f64>>>,
    pub spend_ledger: Arc<parking_lot::Mutex<zhuye_llm::SpendLedger>>,
}

impl AgentConfig {
    pub fn new(model: impl Into<String>, workspace: impl Into<PathBuf>) -> Self {
        // 缓存代际与保温调度器共享同一 Arc(bump 与比对永不分叉);
        // 调度器默认 disabled,父令牌与 cancel 字段同一实例(Shutdown
        // 级联取消保温任务)。
        let cancel = CancellationToken::new();
        let cache_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache_warming = Arc::new(crate::cache_warming::CacheWarmingScheduler::new(
            zhuye_llm::CacheWarmingSettings::default(),
            cancel.clone(),
            Arc::clone(&cache_generation),
        ));
        let model_step_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let compact_refill = Arc::new(parking_lot::Mutex::new(
            zhuye_compact::RapidRefillGuard::new(),
        ));
        Self {
            model: Arc::new(RwLock::new(model.into())),
            permission_mode: Arc::new(RwLock::new(PermissionMode::Auto)),
            approval_policy: Arc::new(RwLock::new(None)),
            inherited_approval_mode: None,
            workspace: Arc::new(RwLock::new(workspace.into())),
            worktree: Arc::new(RwLock::new(None)),
            cancel,
            m4: None,
            strict_tool_journal: false,
            serial_turns: false,
            in_memory_history_authoritative: false,
            task_budget_limits: None,
            inherited_task_budget: None,
            inherited_task_budget_slot: None,
            provenance_tracker: Arc::new(zhuye_tools::sanitize::provenance::TaintTracker::new()),
            provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode::Observe,
            dynamic_context: false,
            recovered_tool_executions: Arc::new(parking_lot::Mutex::new(Vec::new())),
            approvals: false,
            approval_context: ApprovalContext::default(),
            subagent_scope: false,
            policy: Arc::new(RwLock::new(Arc::new(RoutingPolicy::default()))),
            effort: Arc::new(RwLock::new(ReasoningEffortMirror::Low)),
            effort_explicit: Arc::new(AtomicBool::new(false)),
            permission_resolver: None,
            yolo_classifier: None,
            async_yolo_classifier: None,
            yolo_threshold: 0.8,
            session_usage: Arc::new(RwLock::new(zhuye_protocol::TokenUsage::default())),
            session_total_tokens_u64: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            token_budget: Arc::new(RwLock::new(None)),
            per_turn_input_tokens: Arc::new(RwLock::new(None)),
            max_cost_usd: Arc::new(RwLock::new(None)),
            spend_ledger: Arc::new(parking_lot::Mutex::new(zhuye_llm::SpendLedger::new())),
            ask_user_question_timeout_secs: Arc::new(RwLock::new(None)),
            max_iterations: Arc::new(RwLock::new(DEFAULT_MAX_ITERATIONS)),
            context_window_size: Arc::new(RwLock::new(None)),
            last_context_tokens: Arc::new(RwLock::new(None)),
            context_window_overrides: Arc::new(RwLock::new(HashMap::new())),
            force_compact_next: Arc::new(RwLock::new(false)),
            compact_focus: Arc::new(RwLock::new(None)),
            telemetry: None,
            todos_slot: Arc::new(RwLock::new(None)),
            quota_tracker: None,
            tool_env: HashMap::new(),
            session_id: None,
            preload_messages: Arc::new(RwLock::new(Vec::new())),
            last_abort_reason: Arc::new(RwLock::new(None)),
            subagent_runtime: None,
            subagent_status: None,
            pending_subagents: Arc::new(zhuye_tools::PendingSubagentRegistry::new()),
            side_channel_driver: None,
            prompt_guard: None,
            guard_stats: None,
            sandbox_default: None,
            sandbox_writable: Vec::new(),
            sandbox_network: None,
            sandbox_network_allowlist: Vec::new(),
            sandbox_strict_network: false,
            git_protection: Some(zhuye_sandbox::GitProtectionSnapshot::new()),
            sandbox_protect_git: None,
            effort_model_routes: Arc::new(RwLock::new(HashMap::new())),
            cache_generation,
            cache_warming,
            model_step_counter,
            compact_refill,
            result_budget: None,
            tool_defer_enabled: false,
            deferred_dir_announced: Arc::new(parking_lot::Mutex::new(None)),
            activated_deferred_tools: Arc::new(RwLock::new(Vec::new())),
            prompt_snapshot: Arc::new(parking_lot::RwLock::new(None)),
            compact_main_prefix: Arc::new(parking_lot::RwLock::new(None)),
            pre_hydrated: Arc::new(parking_lot::Mutex::new(None)),
            loop_guard: Arc::new(std::sync::Mutex::new(
                zhuye_tools::LoopGuard::with_defaults(),
            )),
            plugin_prompt_sections: Arc::new(RwLock::new(Vec::new())),
            plugin_traffic_transforms: Arc::new(RwLock::new(Vec::new())),
            plugin_prompt_transforms: Arc::new(RwLock::new(Vec::new())),
            plugin_tool_spec_transforms: Arc::new(RwLock::new(Vec::new())),
            plugin_post_tool_settlements: Arc::new(RwLock::new(Vec::new())),
            plugin_op_handlers: Arc::new(RwLock::new(HashMap::new())),
            plugin_state_snapshots: Arc::new(RwLock::new(HashMap::new())),
            plugin_mode_listeners: Arc::new(RwLock::new(Vec::new())),
            plugin_interrupt_listeners: Arc::new(RwLock::new(Vec::new())),
            plugin_turn_listeners: Arc::new(RwLock::new(Vec::new())),
            plugin_capabilities: Arc::new(RwLock::new(
                zhuye_protocol::PluginsConfiguredEvent::default(),
            )),
            turn_lifecycle_hooks: Arc::new(RwLock::new(Vec::new())),
            commands_rescanner: Arc::new(RwLock::new(None)),
            audit_log: None,
            default_response_format: Arc::new(RwLock::new(None)),
            retry_backoff_cap_ms: None,
        }
    }

    /// 设置会话默认结构化输出格式（可被单回合 `ThreadSettingsOverrides.response_format` 覆盖）。
    pub fn with_response_format(
        self,
        format: impl Into<Option<zhuye_llm::ResponseFormat>>,
    ) -> Self {
        *self.default_response_format.write() = format.into();
        self
    }

    /// 运行期更新会话默认结构化输出格式。
    pub fn set_response_format(&self, format: impl Into<Option<zhuye_llm::ResponseFormat>>) {
        *self.default_response_format.write() = format.into();
    }

    /// 测试专用：限制重试退避实际 sleep 上界（毫秒），不影响上报给事件的 `retry_in_ms`。
    #[doc(hidden)]
    pub fn with_retry_backoff_cap_ms(mut self, cap_ms: u64) -> Self {
        self.retry_backoff_cap_ms = Some(cap_ms);
        self
    }

    /// 绑定不可绕过会话审计日志句柄。
    pub fn with_audit_log(mut self, audit_log: Option<Arc<zhuye_audit::AuditLog>>) -> Self {
        self.audit_log = audit_log;
        self
    }

    /// 注入预水合好的会话账本投影，避免 `submission_loop` 启动时重复全量 `replay()`。
    pub fn with_pre_hydrated(self, hydrated: crate::ledger::HydratedSession) -> Self {
        *self.pre_hydrated.lock() = Some(hydrated);
        self
    }

    /// 一次性取出预水合投影（供 `SessionLedger::open` 消费）。
    pub(crate) fn take_pre_hydrated(&self) -> Option<crate::ledger::HydratedSession> {
        self.pre_hydrated.lock().take()
    }

    /// 当前激活的 model spec 快照(读 `RwLock` 后 clone)。读侧唯一入口;
    /// `pre_loop` / `model_call` / 提交循环等都在这里取最新值,以便
    /// 热重载后下一个 turn 立刻用上新 model。
    pub fn current_model(&self) -> String {
        self.model.read().clone()
    }

    /// 写入新 model spec。仅供 `exec::handle_reload` 在 TOML 热重载
    /// 检测到 model 变更时调用 —— 库用户想在会话内切 model 也走这条
    /// `config` reload 路径,直接调用会绕过 diff / event 通知。
    pub fn set_model(&self, new_spec: impl Into<String>) {
        let new_spec = new_spec.into();
        *self.model.write() = new_spec.clone();
        // 修复原因/依据：热重载或库调用方切模型后，`policy.main.primary` 仍可能保留启动期的
        // 旧模型 spec，而 `model_call` 优先读取 `policy.main.primary`；若不同步更新会导致
        // 切模后实际请求仍打向旧模型。这里按 copy-on-write 更新主槽并保留其余路由配置。
        let mut updated = (**self.policy.read()).clone();
        updated.main.primary = new_spec;
        *self.policy.write() = Arc::new(updated);
    }

    /// 获取当前生效的 `RoutingPolicy` 快照。
    pub fn current_policy(&self) -> Arc<RoutingPolicy> {
        Arc::clone(&self.policy.read())
    }

    /// 热重载或运行时更新 `RoutingPolicy`；所有共享同一 `AgentConfig` 锁的副本立即可见。
    pub fn set_policy(&self, policy: Arc<RoutingPolicy>) {
        *self.policy.write() = policy;
    }

    /// v1.x:缓存代际 +1,返回新代际值并原子失效全部前缀缓存面。
    /// 任何改变下一请求 wire 前缀的变更(rewind / compact / model / effort /
    /// tools / permission_mode / prompt 切换 / 配置重载 / 远程工具注册)均通过同一入口失效。
    pub fn bump_cache_generation(&self) -> u64 {
        self.invalidate_prompt_cache()
    }

    /// 原子失效本会话的系统提示词前缀缓存：取消在飞保温、递增代际、清空快照与压缩主前缀。
    pub fn invalidate_prompt_cache(&self) -> u64 {
        crate::prompt_cache::PromptPrefixCache::from_config(self).invalidate()
    }

    /// 抽取父会话应由子代理统一继承的安全、提示词、路由与预算策略快照，
    /// 避免在 `SubAgentFactory` 中逐字段手工拷贝而遗漏上下文窗口覆盖、
    /// 结果预算、延后加载开关、推理档位与路由策略。
    pub fn inheritable_policy(&self) -> InheritablePolicy {
        InheritablePolicy {
            strict_tool_journal: self.strict_tool_journal,
            provenance_tracker: self.provenance_tracker.clone(),
            provenance_mode: self.provenance_mode,
            dynamic_context: self.dynamic_context,
            approvals: self.approvals,
            approval_context: self.approval_context.clone(),
            permission_mode: self.permission_mode.clone(),
            inherited_approval_mode: self.inherited_approval_mode.clone(),
            permission_resolver: self.permission_resolver.clone(),
            yolo_classifier: self.yolo_classifier.clone(),
            async_yolo_classifier: self.async_yolo_classifier.clone(),
            yolo_threshold: self.yolo_threshold,
            sandbox_default: self.sandbox_default,
            sandbox_writable: self.sandbox_writable.clone(),
            sandbox_network: self.sandbox_network,
            sandbox_network_allowlist: self.sandbox_network_allowlist.clone(),
            sandbox_strict_network: self.sandbox_strict_network,
            git_protection: self.git_protection.clone(),
            sandbox_protect_git: self.sandbox_protect_git,
            tool_env: self.tool_env.clone(),
            prompt_guard: self.prompt_guard.clone(),
            guard_stats: self.guard_stats.clone(),
            context_window_overrides: self.context_window_overrides.clone(),
            result_budget: self.result_budget.clone(),
            tool_defer_enabled: self.tool_defer_enabled,
            effort: self.current_effort(),
            effort_explicit: self.effort_explicit.load(Ordering::Acquire),
            effort_model_routes: self.effort_model_routes.clone(),
            policy: self.current_policy(),
            quota_tracker: self.quota_tracker.clone(),
            compactor: self.m4.as_ref().map(|m4| Arc::clone(&m4.compactor)),
            plugin_traffic_transforms: Arc::clone(&self.plugin_traffic_transforms),
            plugin_prompt_transforms: Arc::clone(&self.plugin_prompt_transforms),
            plugin_tool_spec_transforms: Arc::clone(&self.plugin_tool_spec_transforms),
            audit_log: self.audit_log.clone(),
            max_cost_usd: Arc::clone(&self.max_cost_usd),
            spend_ledger: Arc::clone(&self.spend_ledger),
        }
    }

    /// 将 [`InheritablePolicy`] 一次性应用到子代理 `AgentConfig`。
    pub fn apply_inheritable_policy(&mut self, inherited: InheritablePolicy) {
        self.strict_tool_journal = inherited.strict_tool_journal;
        self.provenance_tracker = inherited.provenance_tracker;
        self.provenance_mode = inherited.provenance_mode;
        self.dynamic_context = inherited.dynamic_context;
        self.approvals = inherited.approvals;
        self.approval_context = inherited.approval_context;
        self.permission_mode = inherited.permission_mode;
        self.inherited_approval_mode = inherited.inherited_approval_mode;
        self.permission_resolver = inherited.permission_resolver;
        self.yolo_classifier = inherited.yolo_classifier;
        self.async_yolo_classifier = inherited.async_yolo_classifier;
        self.yolo_threshold = inherited.yolo_threshold;
        self.sandbox_default = inherited.sandbox_default;
        self.sandbox_writable = inherited.sandbox_writable;
        self.sandbox_network = inherited.sandbox_network;
        self.sandbox_network_allowlist = inherited.sandbox_network_allowlist;
        self.sandbox_strict_network = inherited.sandbox_strict_network;
        self.git_protection = inherited.git_protection;
        self.sandbox_protect_git = inherited.sandbox_protect_git;
        self.tool_env = inherited.tool_env;
        self.prompt_guard = inherited.prompt_guard;
        self.guard_stats = inherited.guard_stats;
        self.context_window_overrides = inherited.context_window_overrides;
        self.result_budget = inherited.result_budget;
        self.tool_defer_enabled = inherited.tool_defer_enabled;
        self.effort = Arc::new(RwLock::new(inherited.effort));
        self.effort_explicit = Arc::new(AtomicBool::new(inherited.effort_explicit));
        self.effort_model_routes = inherited.effort_model_routes;
        self.policy = Arc::new(RwLock::new(inherited.policy));
        self.quota_tracker = inherited.quota_tracker;
        self.plugin_traffic_transforms = inherited.plugin_traffic_transforms;
        self.plugin_prompt_transforms = inherited.plugin_prompt_transforms;
        self.plugin_tool_spec_transforms = inherited.plugin_tool_spec_transforms;
        self.audit_log = inherited.audit_log;
        self.max_cost_usd = inherited.max_cost_usd;
        self.spend_ledger = inherited.spend_ledger;
        if let (Some(compactor), Some(m4)) = (inherited.compactor, self.m4.as_mut()) {
            m4.compactor = compactor;
        }
    }

    /// v1.x:当前缓存代际快照。
    pub fn current_cache_generation(&self) -> u64 {
        self.cache_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// v1.x:以外部槽替换 compact 主前缀槽(exec bootstrap 在 m4 构建
    /// 时创建槽并在此共享,使摘要器与引擎读写同一份)。
    pub fn with_compact_main_prefix_slot(mut self, slot: CompactPrefixSlot) -> Self {
        self.compact_main_prefix = slot;
        self
    }

    /// v1.x:开启 / 更新 prompt cache 保温设置。`quota_tracker` /
    /// `telemetry` 若已装配则一并挂到调度器(保温花费计同一配额窗口、
    /// model-io 落 synthetic 标记记录)。`enabled = false` 即关闭
    /// (同时取消在飞保温任务)。
    pub fn enable_cache_warming(&self, settings: zhuye_llm::CacheWarmingSettings) {
        self.cache_warming.update_settings(settings);
        if let Some(q) = &self.quota_tracker {
            self.cache_warming.set_quota(Arc::clone(q));
        }
        if let Some(t) = &self.telemetry {
            self.cache_warming.set_telemetry(Arc::clone(t));
        }
    }

    /// 当前会话的 `PermissionMode` 快照。
    ///
    /// 默认 `PermissionMode::Auto`(普通执行模式);TUI `/plan` slash 或
    /// `EnterPlanModeTool` 触发后由 `submission_loop` 切到 `Plan`,
    /// 期间 `PlanModeGate` hook 会 blanket-deny 写工具。
    pub fn permission_mode(&self) -> PermissionMode {
        *self.permission_mode.read()
    }

    /// 写入新 `PermissionMode`。仅供 `submission_loop` 在用户批准
    /// `EnterPlanModeTool` / `ExitPlanModeTool` 后调用;直接调用会
    /// 绕过 `EventMsg::PermissionModeChanged` 通知路径。
    pub fn set_permission_mode(&self, new_mode: PermissionMode) {
        *self.permission_mode.write() = new_mode;
    }

    /// v1.x Plan mode:写入最近一次 abort 原因。
    ///
    /// 仅供 `submission_loop` 在发出 `TurnAborted` 事件时调用(用户
    /// Esc / Stop,或 turn 因 token 预算 / 内部错误结束)。
    /// `pre_loop` 用 [`Self::take_last_abort_reason`] 一次性消费 —— 这
    /// 里只覆盖式写入,不清空。
    pub fn set_last_abort_reason(&self, reason: AbortReason) {
        *self.last_abort_reason.write() = Some(reason);
    }

    /// v1.x Plan mode:消费最近一次 abort 原因。
    ///
    /// `take` 语义:读后立即清空,保证只对下一个 turn 注入一次 ephemeral
    /// 提醒。若没有待消费的 abort,返回 `None`。
    pub fn take_last_abort_reason(&self) -> Option<AbortReason> {
        self.last_abort_reason.write().take()
    }

    /// v1.x S4:当前会话的 `ReasoningEffortMirror` 快照。
    ///
    /// 默认 `Low`;`submission_loop` 在收到 `Op::SetEffort` 后调
    /// [`Self::set_effort`] 写入新值,`model_call` 在构造 `ChatRequest`
    /// 时调 [`Self::current_effort`] 取最新值。
    pub fn current_effort(&self) -> ReasoningEffortMirror {
        *self.effort.read()
    }

    /// v1.x S4:写入新 reasoning effort。仅供 `submission_loop` 在收到
    /// `Op::SetEffort` 后调用;直接调用会绕过 `tracing::info!` 审计行。
    pub fn set_effort(&self, new_effort: ReasoningEffortMirror) {
        *self.effort.write() = new_effort;
        self.effort_explicit.store(true, Ordering::Release);
    }

    /// 当前 workspace 根路径快照。
    pub fn current_workspace(&self) -> PathBuf {
        self.workspace.read().clone()
    }

    /// 热切换 workspace。`EnterWorktreeTool` / `ExitWorktreeTool` 在
    /// 用户审批通过后调用;与 `ToolContext` 共享 `Arc<RwLock<…>>`。
    pub fn set_workspace(&self, path: impl Into<PathBuf>) {
        *self.workspace.write() = path.into();
    }

    /// 当前会话的插件能力配置快照。
    pub fn plugin_capabilities_snapshot(&self) -> zhuye_protocol::PluginsConfiguredEvent {
        self.plugin_capabilities.read().clone()
    }

    /// 是否由插件宿主注入了有效的插件能力状态（用于区分裸 `AgentThread::new` 单测与完整会话挂载）。
    pub fn has_plugin_capabilities(&self) -> bool {
        let cap = self.plugin_capabilities.read();
        !cap.bundled_plugins.is_empty()
            || !cap.active_plugins.is_empty()
            || !cap.disabled_plugins.is_empty()
    }

    /// 读取 worktree 会话状态。
    pub fn worktree_state(&self) -> Option<SessionWorktreeState> {
        self.worktree.read().clone()
    }

    /// 写入 worktree 会话状态。
    pub fn set_worktree_state(&self, state: Option<SessionWorktreeState>) {
        *self.worktree.write() = state;
    }

    /// 构造 `ToolContext` 时共享 workspace / worktree / session_usage /
    /// token_budget 句柄。
    pub fn shared_tool_context(&self) -> zhuye_tools::ToolContext {
        let mut ctx = zhuye_tools::ToolContext::with_shared(
            Arc::clone(&self.workspace),
            Arc::clone(&self.worktree),
        );
        ctx.session_id = self.session_id.unwrap_or_default();
        // v1.2 P1-12:共享会话用量 / 预算 / 上下文窗口句柄,让
        // `get_context_remaining` 工具读到 `model_call` 实时累加的值
        // (同 `workspace` 共享 pattern)。
        ctx.session_usage = Arc::clone(&self.session_usage);
        ctx.token_budget = Arc::clone(&self.token_budget);
        ctx.context_window_size = Arc::clone(&self.context_window_size);
        ctx.last_context_tokens = Arc::clone(&self.last_context_tokens);
        // 工具级 env(如 BRAVE_API_KEY)从 TOML 段注入到每个 ToolContext。
        ctx.env = self.tool_env.clone();
        // v1.x:`[sandbox]` 段的 writable_dirs / allow_network 透传到每个
        // ToolContext —— BashTool 据此构造 OsSandbox(此前这两个字段在
        // 框架内无任何消费方,只有桌面端自己解析)。
        ctx.os_sandbox_writable = self.sandbox_writable.clone();
        ctx.os_sandbox_network = self.sandbox_network;
        ctx.os_sandbox_network_allowlist = self.sandbox_network_allowlist.clone();
        ctx.os_sandbox_strict_network = self.sandbox_strict_network;
        ctx.audit_log = self.audit_log.clone();
        ctx.git_protection = self.git_protection.clone();
        ctx.allow_git_write = self.sandbox_protect_git.map(|protect| !protect);
        // 在飞异步子代理登记表:工具侧(`call_<role>` 的 mode="async")
        // 登记 / 回填终态,引擎侧(`check_stop`)挂起等待。基座 context 是
        // 每线程一份,所以这里注入的是**本线程**的表 —— 嵌套场景下子代理
        // 用自己的表,不会把孙代理的完成误记到父会话。
        ctx.pending_subagents = Some(Arc::clone(&self.pending_subagents));
        // 子代理作用域标记:写类工具对越界写按硬边界处理(见 ToolContext
        // .subagent_scope 文档)。主线程恒为 false,零行为变化。
        ctx.subagent_scope = self.subagent_scope;
        ctx.loop_guard = Some(Arc::clone(&self.loop_guard));
        ctx.activated_deferred_tools = Some(Arc::clone(&self.activated_deferred_tools));
        ctx
    }

    /// 设置 M4 依赖。由 `exec` 启动时调用。
    pub fn with_m4(mut self, m4: M4Deps) -> Self {
        self.m4 = Some(m4);
        self
    }

    /// v1.x:注入 `[sandbox]` 解析出的 OS 沙箱默认开关(见
    /// [`Self::sandbox_default`])。
    pub fn with_sandbox_default(mut self, on: Option<bool>) -> Self {
        self.sandbox_default = on;
        self
    }

    /// v1.x:注入 `[sandbox].writable_dirs`。
    pub fn with_sandbox_writable(mut self, dirs: Vec<PathBuf>) -> Self {
        self.sandbox_writable = dirs;
        self
    }

    /// v1.x:注入 side-channel driver(见 `side_channel_driver` 字段)。
    pub fn with_side_channel_driver(
        mut self,
        driver: crate::side_channel::SideChannelDriver,
    ) -> Self {
        self.side_channel_driver = Some(driver);
        self
    }

    /// v1.x:注入 `[sandbox].allow_network`。
    pub fn with_sandbox_network(mut self, allow: Option<bool>) -> Self {
        self.sandbox_network = allow;
        self
    }

    /// 注入 `[sandbox].network_allowlist` 与 `strict_network`。
    pub fn with_sandbox_network_allowlist(
        mut self,
        allowlist: Vec<String>,
        strict_network: bool,
    ) -> Self {
        self.sandbox_network_allowlist = allowlist;
        self.sandbox_strict_network = strict_network;
        self
    }

    /// 注入 `[sandbox].protect_git` 配置表态。
    pub fn with_sandbox_protect_git(mut self, protect: Option<bool>) -> Self {
        self.sandbox_protect_git = protect;
        self
    }

    /// v1.x:注入预分配的 `ThreadId` 作为本会话 id(见 `session_id` 字段
    /// 文档)。调用方应先 `ThreadId::new()` 再把同一 id 传给 recorder 构造
    /// 与本方法,保证 `recorder 文件名 / SessionMeta.session_id /
    /// SessionConfigured.session_id` 三者一致。
    pub fn with_session_id(mut self, id: ThreadId) -> Self {
        self.session_id = Some(id);
        self
    }

    /// v1.x resume:把回放出的历史消息设为 preload 历史。submission_loop
    /// 会在首个 turn 把它们前置到当前用户输入之前,恢复的 agent 因此记得
    /// 之前的对话。普通路径不调用此方法(留空)。
    pub fn with_preload_messages(mut self, messages: Vec<zhuye_llm::ChatMessage>) -> Self {
        self.preload_messages = Arc::new(RwLock::new(messages));
        self
    }

    /// 启用每 turn 的 `ApprovalGate`。TUI / lib 调用此方法;
    /// headless exec driver 保持关闭。
    pub fn with_approvals(mut self, on: bool) -> Self {
        self.approvals = on;
        self
    }

    /// 让父会话与子代理共享同一组审批路由状态。
    pub fn with_approval_context(mut self, context: ApprovalContext) -> Self {
        self.approval_context = context;
        self
    }

    /// v1.x Plan mode:在构造时设置初始 `PermissionMode`(用于 `--plan-mode` CLI 旗标)。
    pub fn with_initial_permission_mode(self, mode: PermissionMode) -> Self {
        *self.permission_mode.write() = mode;
        self
    }

    /// 构造时注入会话级固定审批策略（`Clone` 后多副本共享同一把锁）。
    pub fn with_approval_policy(self, policy: Option<ApprovalPolicy>) -> Self {
        *self.approval_policy.write() = policy;
        self
    }

    /// 运行时动态更新会话级固定审批策略（供桌面切换权限/热同步立即生效）。
    pub fn set_approval_policy(&self, policy: Option<ApprovalPolicy>) {
        *self.approval_policy.write() = policy;
    }

    /// 读取当前固定的会话级审批策略。
    pub fn current_approval_policy(&self) -> Option<ApprovalPolicy> {
        *self.approval_policy.read()
    }

    /// S5a:挂载 `StorePermissionResolver`(与 TUI `/permissions` 同源 store)。
    pub fn with_permission_resolver(
        mut self,
        resolver: Arc<dyn zhuye_permissions::PermissionResolver>,
    ) -> Self {
        self.permission_resolver = Some(resolver);
        self
    }

    /// 用外部 `CancellationToken` 替换默认 token —— 集成测试共享 cancel
    /// 用。生产代码不需要这条路径 (`exec` 自己 wire Ctrl-C)。
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        // 修复原因/依据(L89):此前 with_cancel 只换了 `self.cancel`,
        // `cache_warming` 仍从构造期旧 token 派生 child token,外部 cancel
        // 不会停掉已布防的保温任务。同步重绑调度器父令牌。
        self.cache_warming.rebind_parent_cancel(cancel.clone());
        self.cancel = cancel;
        self
    }

    /// v1.4 A1:注入子代理运行注册表。调用方(exec bootstrap)创建一个
    /// `Arc<SubagentRuntimeRegistry>` 后,同时传给本方法与
    /// `SubAgentFactory::set_runtime_registry`,让 `Op::Interrupt
    /// { child_id }` 能定向路由到在飞子代理。
    pub fn with_subagent_runtime(
        mut self,
        registry: Arc<crate::subagent_registry::SubagentRuntimeRegistry>,
    ) -> Self {
        self.subagent_runtime = Some(registry);
        self
    }

    /// 按当前配置与模型信息构建 [`zhuye_protocol::SessionConfiguredEvent`]，
    /// 并同步刷新 `context_window_size` 共享槽（供 `turn_runner`、`serve` 与 `reload` 共用）。
    pub fn session_configured_event(
        &self,
        model: impl Into<String>,
        provider: impl Into<String>,
    ) -> zhuye_protocol::SessionConfiguredEvent {
        let model = model.into();
        let mut sc = zhuye_protocol::SessionConfiguredEvent::new(model, provider);
        if let Some(id) = self.session_id {
            sc.session_id = id;
        }
        let override_hit = self.context_window_override_for(&sc.model);
        sc.context_window_size = override_hit.or_else(|| zhuye_llm::context_window_for(&sc.model));
        *self.context_window_size.write() = sc.context_window_size;
        if let Some(ap) = self.current_approval_policy() {
            sc.approval_policy = ap;
        } else if !matches!(self.permission_mode(), PermissionMode::Auto) {
            sc.approval_policy = ApprovalPolicy::Prompt;
        }
        if let Some(sb) = self.sandbox_default {
            sc.sandbox_policy = if sb {
                zhuye_protocol::SandboxPolicy::OsSandbox
            } else {
                zhuye_protocol::SandboxPolicy::WorkspaceOnly
            };
        }
        sc
    }

    /// 构造时注入 `RoutingPolicy`（给 `bootstrap_m4` 启动期用；运行时热重载可调 [`Self::set_policy`]）。
    pub fn with_policy(self, policy: Arc<RoutingPolicy>) -> Self {
        *self.policy.write() = policy;
        self
    }

    /// v1.2 P1-12:构造时设置会话 token 预算上限。
    pub fn with_token_budget(self, budget: Option<u64>) -> Self {
        *self.token_budget.write() = budget;
        self
    }

    /// 构造时注入 per-model 上下文窗口覆盖表(从 config.toml
    /// `[context_windows]` 段读入)。`submission_loop` 在每次
    /// `SessionConfigured` 时先查这个 map(归一化后精确/前缀匹配),再走
    /// `zhuye_llm::context_window_for` 静态回退表。
    pub fn with_context_window_overrides(self, overrides: HashMap<String, u32>) -> Self {
        *self.context_window_overrides.write() = overrides;
        self
    }

    /// v1.10 功能4:构造时设置会话**初始**思考强度(来自 config.toml
    /// `[model].reasoning_effort`)。与 [`Self::set_effort`] 的区别:不写
    /// 审计日志(bootstrap 不是用户操作)。`None` = 保持默认 `Low`。
    /// 运行时仍可经 `Op::SetEffort` 覆盖;发 wire 前由
    /// `zhuye_llm::reasoning_effort` 按模型族钳制(qwen→high /
    /// deepseek→max / OpenAI→ultra / 未知→high)。
    pub fn with_initial_effort(self, effort: Option<ReasoningEffortMirror>) -> Self {
        if let Some(e) = effort {
            *self.effort.write() = e;
            self.effort_explicit.store(true, Ordering::Release);
        }
        self
    }

    /// v1.2 P1:注入本地 Langfuse 式日志 sink。由 `exec` /
    /// `zhuye-tui` 在 bootstrap 时按 `[telemetry]` 配置构造后注入。
    /// `None` = telemetry 关闭。
    pub fn with_telemetry(mut self, sink: Option<Arc<zhuye_telemetry::TelemetrySink>>) -> Self {
        self.telemetry = sink;
        self
    }

    /// v1.x 功能 7:注入 token plan 配额追踪器。由 `exec` bootstrap
    /// 在解析 config(收集所有声明了 `quota` 的 credential)后构造注入。
    /// `None` = 不追踪配额(无 credential 声明 / 测试)。
    pub fn with_quota_tracker(mut self, tracker: Option<SharedQuotaTracker>) -> Self {
        self.quota_tracker = tracker;
        self
    }

    /// 构造时注入工具级环境变量(从 `[web_search].api_key` 等 TOML 段
    /// 读取)。`shared_tool_context()` 会把这份 map clone 到每个
    /// `ToolContext.env`,让 `web_search` 读到 `BRAVE_API_KEY`。
    pub fn with_tool_env(mut self, env: HashMap<String, String>) -> Self {
        self.tool_env = env;
        self
    }

    /// v1.2 P1-12:热重载时更新会话 token 预算上限。`handle_reload`
    /// 在检测到 `[token_budget]` 段变更时调用;`Clone` 后多副本共享
    /// 同一把 RwLock,下一轮 `model_call` 读最新值(与 `set_model` /
    /// `set_effort` 同 pattern)。
    pub fn set_token_budget(&self, budget: Option<u64>) {
        *self.token_budget.write() = budget;
    }

    /// 热重载 `with_context_window_overrides` 副本:覆盖 `submission_loop`
    /// 下一次 `SessionConfigured` 时的优先表。后续切换 model 自动查最新值。
    pub fn set_context_window_overrides(&self, overrides: HashMap<String, u32>) {
        *self.context_window_overrides.write() = overrides;
    }

    /// v1.10 功能3:按模型查覆盖表 —— 归一化(去 provider 前缀 / ollama
    /// tag、小写)后先精确匹配、再前缀匹配(与 `[context_windows]` 段
    /// `lookup()` / `zhuye_llm` 全局表同语义)。此前 submission_loop 用
    /// 原始模型串做精确 `get`,`"MiniMax-M3"` 这类大小写 / 前缀写法永远
    /// 命不中。
    pub fn context_window_override_for(&self, model_spec: &str) -> Option<u32> {
        let map = self.context_window_overrides.read();
        super::handles::lookup_context_window_override(&map, model_spec)
    }

    /// 当前覆盖表快照,用于测试 / 诊断。
    pub fn current_context_window_overrides(&self) -> HashMap<String, u32> {
        self.context_window_overrides.read().clone()
    }

    /// v1.2 P1-12:会话 token 预算快照(`None` = 无上限)。
    pub fn current_token_budget(&self) -> Option<u64> {
        *self.token_budget.read()
    }

    /// v1.x:构造时设置 agent 主循环全局迭代上限。给 `bootstrap`
    /// 启动期用(`max_iterations_from_env` 解析的结果注入)。
    pub fn with_max_iterations(self, max_iterations: u32) -> Self {
        *self.max_iterations.write() = max_iterations;
        self
    }

    /// 设置 `[token_budget].per_turn_input_tokens` 单次请求输入上限（builder 链式装配用）。
    pub fn with_per_turn_input_tokens(self, limit: Option<u32>) -> Self {
        *self.per_turn_input_tokens.write() = limit;
        self
    }

    /// 热重载更新单次请求输入 token 上限（`Clone` 副本共享同一把锁）。
    pub fn set_per_turn_input_tokens(&self, limit: Option<u32>) {
        *self.per_turn_input_tokens.write() = limit;
    }

    /// 读取当前 `[token_budget].per_turn_input_tokens` 上限。
    pub fn current_per_turn_input_tokens(&self) -> Option<u32> {
        *self.per_turn_input_tokens.read()
    }

    /// 设置会话最大美元预算（同步更新 [`SpendLedger`] Session 上限）。
    pub fn with_max_cost_usd(self, limit: Option<f64>) -> Self {
        self.set_max_cost_usd(limit);
        self
    }

    /// 热重载更新会话最大美元预算（同步更新 [`SpendLedger`] Session 上限）。
    pub fn set_max_cost_usd(&self, limit: Option<f64>) {
        *self.max_cost_usd.write() = limit;
        self.spend_ledger
            .lock()
            .set_limit(zhuye_llm::BudgetScope::Session, limit);
    }

    /// 读取当前会话累计美元费用（来自共享 [`SpendLedger`]）。
    pub fn current_spent_usd(&self) -> f64 {
        self.spend_ledger.lock().total_spent()
    }

    /// 设置 `ask_user_question` 等待超时的覆盖秒数（`None` 保持默认 900s）。
    pub fn with_ask_user_question_timeout_secs(self, secs: Option<u64>) -> Self {
        *self.ask_user_question_timeout_secs.write() = secs;
        self
    }

    /// 热重载更新 `ask_user_question` 默认等待超时（秒）。
    pub fn set_ask_user_question_timeout_secs(&self, secs: Option<u64>) {
        *self.ask_user_question_timeout_secs.write() = secs;
    }

    /// v1.11 桌面#3:写入复杂度路由映射(bootstrap / 热重载;空表 = 关闭)。
    pub fn set_effort_model_routes(&self, routes: HashMap<ReasoningEffortMirror, String>) {
        *self.effort_model_routes.write() = routes;
    }

    /// v1.11 桌面#3:builder 形态(bootstrap 链式装配用)。
    pub fn with_effort_model_routes(self, routes: HashMap<ReasoningEffortMirror, String>) -> Self {
        *self.effort_model_routes.write() = routes;
        self
    }

    /// v1.11 桌面#3:查当前 effort 档位的映射模型。
    /// 未启用 / 档位未配置 → `None`(model_call 回退既有 spec 解析)。
    pub fn effort_model_route(&self, effort: ReasoningEffortMirror) -> Option<String> {
        self.effort_model_routes.read().get(&effort).cloned()
    }

    /// v1.x:热重载时更新全局迭代上限。`handle_reload` 在检测到
    /// `active.max_iterations` 段变更时调用;`Clone` 后多副本共享同一把
    /// RwLock,下一轮 `submission_loop` 读最新值(与 `set_token_budget`
    /// 同 pattern)。
    pub fn set_max_iterations(&self, max_iterations: u32) {
        *self.max_iterations.write() = max_iterations;
    }

    /// v1.x:全局迭代上限快照(`submission_loop` 构造 `NodeContext` 时读)。
    pub fn current_max_iterations(&self) -> u32 {
        *self.max_iterations.read()
    }

    /// v1.2 P1-12(已有-B):设置 `/compact` 强制标志(由 `Op::Compact` 调)。
    pub fn request_force_compact(&self) {
        *self.force_compact_next.write() = true;
    }

    /// v1.2 P1-12(已有-B):读 + 清零强制标志(由 `pre_loop` 调,返回是否该
    /// 强制压缩本轮)。
    pub fn take_force_compact(&self) -> bool {
        let mut g = self.force_compact_next.write();
        let v = *g;
        *g = false;
        v
    }

    /// v1.x:设置 `/compact` 附加指示(由 `Op::Compact` 调,与
    /// [`Self::request_force_compact`] 配对)。
    pub fn set_compact_focus(&self, instructions: Option<String>) {
        *self.compact_focus.write() = instructions.filter(|s| !s.trim().is_empty());
    }

    /// v1.x:读 + 清零附加指示(由 `pre_loop` 调,注入摘要 prompt)。
    pub fn take_compact_focus(&self) -> Option<String> {
        self.compact_focus.write().take()
    }

    /// v1.2 P1-12:会话级累计 token 用量快照(读 `RwLock` 后 clone)。
    /// `get_context_remaining` 工具与预算检查的读侧入口。
    pub fn current_session_usage(&self) -> zhuye_protocol::TokenUsage {
        self.session_usage.read().clone()
    }

    /// v1.2 P1-12:把单次 model_call 的 `_usage` 累加进会话级总量。
    /// `model_call` 每次调用后调;`Clone` 后多副本共享同一把 RwLock,
    /// 与单 turn 的 `AgentState.total_usage`(每 turn reset)正交。
    pub fn add_session_usage(&self, delta: &zhuye_protocol::TokenUsage) {
        accumulate_token_usage(&mut self.session_usage.write(), delta);
        self.session_total_tokens_u64.fetch_add(
            u64::from(delta.total_tokens),
            std::sync::atomic::Ordering::AcqRel,
        );
    }

    /// v1.2 P1-12:会话预算是否已耗尽（涵盖 token 与 USD 成本上限）。`None` budget 永不耗尽。
    pub fn session_budget_exceeded(&self) -> bool {
        is_token_budget_exceeded(
            &self.session_usage,
            &self.session_total_tokens_u64,
            &self.token_budget,
        ) || is_cost_budget_exceeded(&self.spend_ledger, &self.max_cost_usd)
    }
}

/// 累加单次模型调用用量到目标 `TokenUsage`（统一饱和加法，避免各处手写遗漏字段）。
pub(crate) fn accumulate_token_usage(
    dst: &mut zhuye_protocol::TokenUsage,
    delta: &zhuye_protocol::TokenUsage,
) {
    dst.input_tokens = dst.input_tokens.saturating_add(delta.input_tokens);
    dst.output_tokens = dst.output_tokens.saturating_add(delta.output_tokens);
    dst.cached_tokens = dst.cached_tokens.saturating_add(delta.cached_tokens);
    dst.cache_write_tokens = dst
        .cache_write_tokens
        .saturating_add(delta.cache_write_tokens);
    dst.total_tokens = dst.total_tokens.saturating_add(delta.total_tokens);
}

/// 判断累计会话用量是否已达到 `token_budget` 硬上限（同时兼容 `u64` 累加器与测试直接写入 `session_usage` 的场景）。
pub(crate) fn is_token_budget_exceeded(
    usage: &RwLock<zhuye_protocol::TokenUsage>,
    total_u64: &std::sync::atomic::AtomicU64,
    budget: &RwLock<Option<u64>>,
) -> bool {
    let spent = total_u64
        .load(std::sync::atomic::Ordering::Acquire)
        .max(u64::from(usage.read().total_tokens));
    budget.read().is_some_and(|limit| spent >= limit)
}

/// 判断累计美元费用是否已达到 `[token_budget].max_cost_usd` 或 `SpendLedger` 任一档位上限。
pub(crate) fn is_cost_budget_exceeded(
    ledger: &parking_lot::Mutex<zhuye_llm::SpendLedger>,
    max_cost_usd: &RwLock<Option<f64>>,
) -> bool {
    let limit = *max_cost_usd.read();
    let ledger_guard = ledger.lock();
    if let Some(max_usd) = limit
        && max_usd.is_finite()
        && (max_usd <= 0.0 || ledger_guard.total_spent() >= max_usd)
    {
        return true;
    }
    !ledger_guard.check(0.0).allowed
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("model", &self.current_model())
            .field("permission_mode", &self.permission_mode())
            .field("workspace", &self.current_workspace())
            .field("worktree", &self.worktree_state())
            .field("approvals", &self.approvals)
            .field(
                "permission_resolver",
                &self
                    .permission_resolver
                    .as_ref()
                    .map(|_| "<dyn PermissionResolver>"),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── v0.2.2 热重载切 model ──────────────────────────────────────────

    /// `current_model` 读初始值。
    #[test]
    fn agent_config_current_model_returns_initial_value() {
        let cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
        assert_eq!(cfg.current_model(), "anthropic/claude-3-5-sonnet-latest");
    }

    /// `set_model` 写入新值,`current_model` 立刻读到。
    #[test]
    fn agent_config_set_model_updates_current_model() {
        let cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
        cfg.set_model("openai/gpt-4o");
        assert_eq!(cfg.current_model(), "openai/gpt-4o");
    }

    /// `Clone` 后两副本共享同一把 RwLock —— 写其中一个,另一个也看见。
    /// 这是热重载能贯穿 `submission_loop` 多处 `cfg.clone()` 的基础。
    #[test]
    fn agent_config_clone_shares_rwlock() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_model("openai/gpt-4o");
        assert_eq!(
            cfg2.current_model(),
            "openai/gpt-4o",
            "clone must observe writes via shared RwLock"
        );
    }

    /// `Debug` 输出包含 model spec —— `ZhuyeBuilder` 的 Debug 用例和
    /// snapshot 测试都依赖这一行。
    #[test]
    fn agent_config_debug_includes_model_spec() {
        let cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
        let dbg = format!("{cfg:?}");
        assert!(
            dbg.contains("anthropic/claude-3-5-sonnet-latest"),
            "Debug must include model spec, got: {dbg}"
        );
    }

    // ── v1.x Plan mode: permission_mode 热重载 ─────────────────────────────

    /// 默认 `permission_mode` 必须是 `Auto`(普通执行模式)。
    #[test]
    fn agent_config_permission_mode_defaults_to_auto() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert_eq!(cfg.permission_mode(), PermissionMode::Auto);
    }

    /// `set_permission_mode` 写入新值,`permission_mode()` 立即读到。
    #[test]
    fn agent_config_set_permission_mode_updates_current() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        cfg.set_permission_mode(PermissionMode::Plan);
        assert_eq!(cfg.permission_mode(), PermissionMode::Plan);
        cfg.set_permission_mode(PermissionMode::Prompt);
        assert_eq!(cfg.permission_mode(), PermissionMode::Prompt);
    }

    /// `Clone` 后两副本共享同一把 RwLock —— 镜像 model 的 pattern,
    /// 让 `submission_loop` 多处持有 `cfg.clone()` 后,Plan 模式切换对所有
    /// 副本都可见。
    #[test]
    fn agent_config_clone_shares_permission_mode_rwlock() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_permission_mode(PermissionMode::Plan);
        assert_eq!(
            cfg2.permission_mode(),
            PermissionMode::Plan,
            "clone 必须能观察到 permission_mode 写入"
        );
    }

    /// `with_initial_permission_mode` 构造器便捷设置(给 `--plan-mode` CLI 旗标用)。
    #[test]
    fn agent_config_with_initial_permission_mode() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp")
            .with_initial_permission_mode(PermissionMode::Plan);
        assert_eq!(cfg.permission_mode(), PermissionMode::Plan);
        // v1.11 基建#11:`--full-auto` 走同一构造器路径 → Bubble(通知式
        // 自动批准;不用 Bypass —— 它被 v1.3 安全基线降级拦截)。
        let cfg = AgentConfig::new("anthropic/x", "/tmp")
            .with_initial_permission_mode(PermissionMode::Bubble);
        assert_eq!(cfg.permission_mode(), PermissionMode::Bubble);
    }

    #[test]
    fn agent_config_approval_policy_defaults_none_and_shares_via_clone() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert_eq!(cfg.current_approval_policy(), None);
        let cfg2 = cfg.clone();
        cfg.set_approval_policy(Some(ApprovalPolicy::FullAccess));
        assert_eq!(
            cfg2.current_approval_policy(),
            Some(ApprovalPolicy::FullAccess)
        );
        let cfg3 = AgentConfig::new("anthropic/x", "/tmp")
            .with_approval_policy(Some(ApprovalPolicy::Prompt));
        assert_eq!(cfg3.current_approval_policy(), Some(ApprovalPolicy::Prompt));
    }

    /// v1.11 桌面#3:复杂度路由查表 —— 配置档位命中返回映射模型;未配置
    /// 档位与空表都返回 `None`(model_call 回退既有 spec 解析)。热重载
    /// `set_effort_model_routes` 写入后,Clone 副本(共享 RwLock)可见。
    #[test]
    fn agent_config_effort_model_routes_lookup() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        // 空表:所有档位 None。
        assert_eq!(cfg.effort_model_route(ReasoningEffortMirror::Ultra), None);
        let routes = HashMap::from([
            (
                ReasoningEffortMirror::High,
                "anthropic/claude-x".to_string(),
            ),
            (ReasoningEffortMirror::Max, "deepseek/r1".to_string()),
        ]);
        let cfg = cfg.with_effort_model_routes(routes);
        assert_eq!(
            cfg.effort_model_route(ReasoningEffortMirror::High)
                .as_deref(),
            Some("anthropic/claude-x")
        );
        assert_eq!(
            cfg.effort_model_route(ReasoningEffortMirror::Max)
                .as_deref(),
            Some("deepseek/r1")
        );
        // 未配置档位:None(model_call 回退主 spec)。
        assert_eq!(cfg.effort_model_route(ReasoningEffortMirror::Ultra), None);
        // Clone 共享 RwLock:set 后旧副本读到最新表(热重载语义)。
        let cfg2 = cfg.clone();
        cfg.set_effort_model_routes(HashMap::from([(
            ReasoningEffortMirror::Ultra,
            "openai/gpt-x".to_string(),
        )]));
        assert_eq!(
            cfg2.effort_model_route(ReasoningEffortMirror::Ultra)
                .as_deref(),
            Some("openai/gpt-x")
        );
    }

    // ── v1.x Plan mode:last_abort_reason take-once 语义 ────────────────

    /// 默认 `last_abort_reason` 必须是 `None`(没有任何中断历史)。
    #[test]
    fn agent_config_last_abort_reason_defaults_to_none() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert_eq!(cfg.take_last_abort_reason(), None);
    }

    /// `set_last_abort_reason` 写入后,`take_last_abort_reason` 读到一次
    /// 后自动清空 —— 这是防止「下一轮 turn 之后再次被 pre_loop 消费、
    /// 持续唠叨上轮中断」的关键不变量。
    #[test]
    fn agent_config_take_last_abort_reason_consumes_once() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        cfg.set_last_abort_reason(AbortReason::UserInterrupt);
        // 第一次 take:读到值。
        assert_eq!(
            cfg.take_last_abort_reason(),
            Some(AbortReason::UserInterrupt)
        );
        // 第二次 take:已经清空,返回 None。
        assert_eq!(cfg.take_last_abort_reason(), None);
    }

    /// `Clone` 后两副本共享同一把 RwLock —— `submission_loop` 在一个
    /// 副本上调 `set_last_abort_reason`,另一个副本能观察到。
    #[test]
    fn agent_config_clone_shares_last_abort_reason_rwlock() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_last_abort_reason(AbortReason::UserInterrupt);
        assert_eq!(
            cfg2.take_last_abort_reason(),
            Some(AbortReason::UserInterrupt),
            "clone 必须能观察到 last_abort_reason 写入"
        );
    }

    // ── v1.x S4:effort 热重载 ──────────────────────────────────────

    /// 默认 effort = Low(Anthropic / OpenAI 默认 reasoning 强度)。
    #[test]
    fn agent_config_effort_defaults_to_low() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert_eq!(cfg.current_effort(), ReasoningEffortMirror::Low);
    }

    /// `set_effort` 写入新值,`current_effort()` 立即读到。
    #[test]
    fn agent_config_set_effort_updates_current() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        cfg.set_effort(ReasoningEffortMirror::High);
        assert_eq!(cfg.current_effort(), ReasoningEffortMirror::High);
        cfg.set_effort(ReasoningEffortMirror::Medium);
        assert_eq!(cfg.current_effort(), ReasoningEffortMirror::Medium);
    }

    /// `Clone` 后两副本共享同一把 RwLock —— 镜像 model / permission_mode
    /// 的 pattern,让 `submission_loop` 多处持有 `cfg.clone()` 后,
    /// `/effort` 切换对所有副本都可见。
    #[test]
    fn agent_config_clone_shares_effort_rwlock() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_effort(ReasoningEffortMirror::High);
        assert_eq!(
            cfg2.current_effort(),
            ReasoningEffortMirror::High,
            "clone 必须能观察到 effort 写入"
        );
    }

    /// `Clone` 后两副本共享 workspace RwLock —— worktree 热切换对所有
    /// `cfg.clone()` 持有者可见。
    #[test]
    fn agent_config_clone_shares_workspace_rwlock() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp/a");
        let cfg2 = cfg.clone();
        cfg.set_workspace("/tmp/b");
        assert_eq!(cfg2.current_workspace(), PathBuf::from("/tmp/b"));
    }

    /// worktree 状态默认可为空。
    #[test]
    fn agent_config_worktree_defaults_to_none() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert!(cfg.worktree_state().is_none());
    }

    // ── v1.2 P1-12: token budget ───────────────────────────────────────

    /// `AgentConfig::with_token_budget` 设置后 `current_token_budget` 读到。
    #[test]
    fn agent_config_with_token_budget_roundtrips() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp").with_token_budget(Some(42));
        assert_eq!(cfg.current_token_budget(), Some(42));
        let cfg2 = AgentConfig::new("anthropic/x", "/tmp").with_token_budget(None);
        assert_eq!(cfg2.current_token_budget(), None);
    }

    /// `set_token_budget` 热重载路径,Clone 后副本共享同一把 RwLock。
    #[test]
    fn agent_config_set_token_budget_shared_via_clone() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_token_budget(Some(100));
        assert_eq!(
            cfg2.current_token_budget(),
            Some(100),
            "clone 必须能观察到 token_budget 写入"
        );
    }

    /// `session_budget_exceeded`:无预算永不超过;有预算按总量判定。
    #[test]
    fn agent_config_session_budget_exceeded_logic() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        // 无预算:即使累计很大也不过。
        cfg.add_session_usage(&zhuye_protocol::TokenUsage {
            total_tokens: 1_000_000,
            ..Default::default()
        });
        assert!(!cfg.session_budget_exceeded());
        // 设预算 500,累计 1_000_000 → 超过。
        cfg.set_token_budget(Some(500));
        assert!(cfg.session_budget_exceeded());
    }

    /// `add_session_usage`:累加 input/output/total;saturating 防溢出。
    #[test]
    fn agent_config_add_session_usage_accumulates() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        cfg.add_session_usage(&zhuye_protocol::TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 120,
            ..Default::default()
        });
        cfg.add_session_usage(&zhuye_protocol::TokenUsage {
            input_tokens: 50,
            output_tokens: 10,
            total_tokens: 60,
            ..Default::default()
        });
        let u = cfg.current_session_usage();
        assert_eq!(u.input_tokens, 150);
        assert_eq!(u.output_tokens, 30);
        assert_eq!(u.total_tokens, 180);
    }

    /// `shared_tool_context` 把 session_usage / token_budget /
    /// context_window_size 句柄共享给 `ToolContext`(get_context_remaining 工具读)。
    #[test]
    fn agent_config_shared_tool_context_shares_usage_handles() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp").with_token_budget(Some(1_000));
        *cfg.context_window_size.write() = Some(200_000);
        let ctx = cfg.shared_tool_context();
        // 写 cfg 的 session_usage,ctx 的句柄能读到(同一把锁)。
        cfg.add_session_usage(&zhuye_protocol::TokenUsage {
            total_tokens: 77,
            ..Default::default()
        });
        assert_eq!(ctx.session_usage.read().total_tokens, 77);
        assert_eq!(*ctx.token_budget.read(), Some(1_000));
        assert_eq!(*ctx.context_window_size.read(), Some(200_000));
    }

    // ── v1.2 P1-12(已有-B): force_compact 标志 ───────────────────────

    /// 默认不强制压缩。
    #[test]
    fn force_compact_defaults_false() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert!(!cfg.take_force_compact());
    }

    /// `request_force_compact` 置 true,`take_force_compact` 读到并清零。
    #[test]
    fn force_compact_request_then_take_clears() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        cfg.request_force_compact();
        assert!(cfg.take_force_compact(), "should read true after request");
        assert!(
            !cfg.take_force_compact(),
            "take should clear the flag (second read is false)"
        );
    }

    /// Clone 后两副本共享同一把 RwLock(`/compact` 在 submission_loop 写,
    /// pre_loop 在 NodeContext 读)。
    #[test]
    fn force_compact_shared_via_clone() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.request_force_compact();
        assert!(
            cfg2.take_force_compact(),
            "clone must observe the force_compact write"
        );
    }

    // ── v1.x: max_iterations ─────────────────────────────────────────

    /// `AgentConfig::current_max_iterations` 默认 0（无上限）。
    #[test]
    fn agent_config_max_iterations_defaults_to_unlimited() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert_eq!(cfg.current_max_iterations(), 0);
    }

    /// `with_max_iterations` 构造器 + `current_max_iterations` 读。
    #[test]
    fn agent_config_with_max_iterations_roundtrips() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp").with_max_iterations(16);
        assert_eq!(cfg.current_max_iterations(), 16);
    }

    /// `set_max_iterations` 热重载路径,Clone 后副本共享同一把 RwLock。
    #[test]
    fn agent_config_set_max_iterations_shared_via_clone() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        let cfg2 = cfg.clone();
        cfg.set_max_iterations(5);
        assert_eq!(
            cfg2.current_max_iterations(),
            5,
            "clone 必须能观察到 max_iterations 写入"
        );
    }

    // ── v1.x:session_id 注入(让 TUI / 持久化 caller 预分配 id) ──────

    #[test]
    fn agent_config_session_id_defaults_to_none() {
        let cfg = AgentConfig::new("anthropic/x", "/tmp");
        assert!(cfg.session_id.is_none(), "默认不注入 session_id");
    }

    #[test]
    fn agent_config_with_session_id_roundtrips() {
        let id = ThreadId::new();
        let cfg = AgentConfig::new("anthropic/x", "/tmp").with_session_id(id);
        assert_eq!(cfg.session_id, Some(id), "with_session_id 应注入 id");
    }

    #[test]
    fn context_window_override_longest_prefix_and_case_insensitive() {
        let mut windows = HashMap::new();
        windows.insert("gpt-4".into(), 8_192);
        windows.insert("gpt-4o".into(), 128_000);
        windows.insert("gpt-4o-mini-2026".into(), 200_000);
        let cfg = AgentConfig::new("openai/gpt-4o", "/tmp").with_context_window_overrides(windows);
        assert_eq!(
            cfg.context_window_override_for("OPENAI/GPT-4O-MINI"),
            Some(128_000),
            "应命中 normalized 最长前缀 gpt-4o 而非短前缀 gpt-4"
        );
        assert_eq!(
            cfg.context_window_override_for("gpt-4"),
            Some(8_192),
            "精确短键应命中自身"
        );
        assert_eq!(
            cfg.context_window_override_for("gpt"),
            None,
            "反向子串不应误命中更长 override 键"
        );
    }

    #[test]
    fn inheritable_policy_preserves_overrides_budget_defer_effort_and_routing() {
        let mut policy = RoutingPolicy::default();
        policy.main.primary = "anthropic/claude-sonnet".into();
        let mut parent = AgentConfig::new("openai/gpt-4o", "/tmp/ws")
            .with_initial_effort(Some(ReasoningEffortMirror::High))
            .with_context_window_overrides(HashMap::from([("gpt-4o".into(), 64_000)]))
            .with_sandbox_protect_git(Some(false))
            .with_policy(Arc::new(policy));
        parent.tool_defer_enabled = true;
        parent.result_budget = Some(Arc::new(zhuye_tools::result_budget::ResultBudget {
            enabled: true,
            max_inline_bytes: 1234,
            preview_chars: 256,
            persist: true,
            emit_locator: true,
        }));

        let mut child = AgentConfig::new("mock/sub", "/tmp/sub");
        child.apply_inheritable_policy(parent.inheritable_policy());

        assert_eq!(child.sandbox_protect_git, Some(false));
        assert_eq!(child.context_window_override_for("gpt-4o"), Some(64_000));
        assert!(child.tool_defer_enabled);
        assert_eq!(
            child.result_budget.as_ref().map(|b| b.max_inline_bytes),
            Some(1234)
        );
        assert_eq!(child.current_effort(), ReasoningEffortMirror::High);
        assert_eq!(
            child
                .current_policy()
                .resolve(zhuye_llm::Role::Main)
                .primary,
            "anthropic/claude-sonnet"
        );
    }

    #[test]
    fn inheritable_policy_propagates_parent_compactor() {
        let mut parent = AgentConfig::new("mock/main", "/tmp/ws")
            .with_m4(crate::config::m4::subagent_m4_deps("main", None));
        let mut child = AgentConfig::new("mock/sub", "/tmp/sub")
            .with_m4(crate::config::m4::default_m4_deps("sub"));

        let inherited = parent.inheritable_policy();
        assert!(
            inherited.compactor.is_some(),
            "父配置带 m4 时应导出 compactor"
        );
        let parent_ptr = Arc::as_ptr(&parent.m4.as_ref().unwrap().compactor);
        assert_eq!(
            Arc::as_ptr(inherited.compactor.as_ref().unwrap()),
            parent_ptr
        );

        child.apply_inheritable_policy(inherited);
        assert_eq!(
            Arc::as_ptr(&child.m4.as_ref().unwrap().compactor),
            parent_ptr,
            "子配置应继承父 compactor 实例而非保留 10k 测试默认实例"
        );
        // 清理测试中未使用的变量引用警告
        parent.tool_defer_enabled = false;
    }
}
