//! `SubAgentFactory` —— 在父上下文中 spawn 子 `AgentThread`。
//!
//! 以 `Arc<SubAgentFactory>` 形式挂在 `NodeContext` 上,这样任意工具都能
//! 提交子 `Submission`,无需直接访问父级的 submission channel。
//!
//! 并发上限在此处执行:factory 持有一个 `AtomicU8` 计数器表示当前
//! in-flight(同时存活)的 spawn 数,每次 `spawn()` 递增,达到
//! [`crate::MAX_DEPTH`] 时拒绝 spawn。`SpawnedChild` 析构或
//! `collect_result` 终态时递减,保证长 session 不会累积到上限。
//! 计数器与子 factory 共享,这样嵌套的孙级 subagent 也共用同一深度预算。
//!
//! v0.2.2 起 `default_model` 用 `parking_lot::Mutex<String>` 包裹,允许
//! `exec::handle_reload` 在用户编辑 `~/.zhuye/config.toml` 时
//! 通过 `set_default_model` 实时更新 —— 已 spawn 的子 agent 通过共享
//! `Arc<ModelRegistry>` 自动跟随 client 切换;**新 spawn 的子 agent**
//! 拿新 default。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Instant;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use zhuye_core::AgentThread;
use zhuye_core::config::AgentConfig;
use zhuye_llm::{ChatMessage, SharedModelRegistry};
use zhuye_protocol::{RolloutRecord, Submission, ThreadId, TokenUsage};
use zhuye_recovery::SubagentRegistry;
use zhuye_tools::ToolRegistry;

use crate::data_transfer::DataTransferConfig;
use crate::error::SubAgentError;
use crate::spec::SubAgentSpec;
use crate::worker_registry::build_worker_tool_registry;

const MAX_CONTINUABLE_SESSIONS: usize = 64;
type BudgetSlot = Arc<parking_lot::RwLock<Option<Arc<zhuye_llm::task_budget::TaskBudget>>>>;
type Sessions = Arc<Mutex<HashMap<ThreadId, ContinuableSession>>>;

/// 父回合向子代理线程透传的每回合运行时覆盖（`ThreadSettingsOverrides` 子集）。
/// 由 [`SubAgentFactory::spawn_with_overrides`] 与 [`SubAgentFactory::follow_up_with_overrides`]
/// 写入子会话首条 `Op::UserInput.thread_settings`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnThreadOverrides {
    pub approval_policy: Option<zhuye_protocol::ApprovalPolicy>,
    pub sandbox_policy: Option<zhuye_protocol::SandboxPolicy>,
    /// 本回合结构化输出格式约束（例如讨论裁判子代理下发 JSON Schema）。
    pub response_format: Option<zhuye_protocol::ResponseFormat>,
}

fn approval_strictness(p: zhuye_protocol::ApprovalPolicy) -> u8 {
    use zhuye_protocol::ApprovalPolicy;
    match p {
        ApprovalPolicy::FullAccess => 0,
        ApprovalPolicy::AutoApprove => 1,
        ApprovalPolicy::Auto => 2,
        ApprovalPolicy::Prompt => 3,
        ApprovalPolicy::Deny => 4,
    }
}

fn sandbox_strictness(p: zhuye_protocol::SandboxPolicy) -> u8 {
    use zhuye_protocol::SandboxPolicy;
    match p {
        SandboxPolicy::FullAccess => 0,
        SandboxPolicy::WorkspaceOnly => 1,
        SandboxPolicy::OsSandbox => 2,
    }
}

/// 取父级与子代理审批策略的交集（严格度更高者生效），防止子代理放宽权限。
pub fn intersect_approval_policy(
    parent_effective: zhuye_protocol::ApprovalPolicy,
    requested: zhuye_protocol::ApprovalPolicy,
) -> zhuye_protocol::ApprovalPolicy {
    if approval_strictness(requested) < approval_strictness(parent_effective) {
        parent_effective
    } else {
        requested
    }
}

/// 取父级与子代理沙箱策略的交集（严格度更高者生效），防止子代理逃逸 OS 沙箱。
pub fn intersect_sandbox_policy(
    parent_effective: zhuye_protocol::SandboxPolicy,
    requested: zhuye_protocol::SandboxPolicy,
) -> zhuye_protocol::SandboxPolicy {
    if sandbox_strictness(requested) < sandbox_strictness(parent_effective) {
        parent_effective
    } else {
        requested
    }
}

/// 对每回合子代理覆盖补齐父级默认沙箱（仅在 `overrides.sandbox_policy` 未显式指定时生效，
/// 避免用静态配置默认值误覆父回合显式下发的 `WorkspaceOnly` 或 `FullAccess` 覆盖，保持 de0baa52 契约；
/// 需要跨会话/策略对象严格取交集时请显式调用 [`intersect_approval_policy`] / [`intersect_sandbox_policy`]）。
fn tighten_overrides_with_parent(
    parent_cfg: Option<&AgentConfig>,
    mut overrides: SpawnThreadOverrides,
) -> SpawnThreadOverrides {
    let Some(parent) = parent_cfg else {
        return overrides;
    };
    if overrides.sandbox_policy.is_none() && parent.sandbox_default == Some(true) {
        overrides.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::OsSandbox);
    }
    overrides
}

fn make_user_input_submission(text: String, overrides: &SpawnThreadOverrides) -> Submission {
    let mut sub = Submission::user_input(text);
    if overrides.approval_policy.is_some()
        || overrides.sandbox_policy.is_some()
        || overrides.response_format.is_some()
    {
        if let zhuye_protocol::Op::UserInput {
            thread_settings, ..
        } = &mut sub.op
        {
            *thread_settings = zhuye_protocol::ThreadSettingsOverrides {
                approval_policy: overrides.approval_policy,
                sandbox_policy: overrides.sandbox_policy,
                response_format: overrides.response_format.clone(),
                ..Default::default()
            };
        }
    }
    sub
}

struct ContinuableSession {
    spec: SubAgentSpec,
    tools: Arc<ToolRegistry>,
    coordinator: bool,
    isolation: Option<Arc<zhuye_tools::WorktreeCoordinator>>,
    thread: Arc<AgentThread>,
    cancel: CancellationToken,
    status: Option<Arc<zhuye_core::subagent_registry::SubagentStatusSlot>>,
    budget: BudgetSlot,
    data_transfer: DataTransferConfig,
    busy: bool,
    updated: Instant,
}

impl Drop for ContinuableSession {
    fn drop(&mut self) {
        self.cancel.cancel();
        // 修复原因/依据：子代理工作树在会话结束或进程退出（SubAgentFactory 析构）时需保留现场
        // 供宿主/父代理或测试审阅其 `.git` 状态与改动；显式清理统一由
        // `SubAgentFactory::cleanup_idle_worktrees` 或 `WorktreeCoordinator::merge_task` 触发，
        // 不得在 `Drop` 阶段静默删除。
    }
}

struct ContinuationLease {
    sessions: Sessions,
    id: ThreadId,
    completed: bool,
}

impl Drop for ContinuationLease {
    fn drop(&mut self) {
        let mut sessions = self.sessions.lock();
        if self.completed {
            if let Some(session) = sessions.get_mut(&self.id) {
                session.busy = false;
                session.updated = Instant::now();
            }
        } else {
            // 修复原因:中断或失败后上下文可能不完整,不能静默续用该会话。
            sessions.remove(&self.id);
        }
    }
}

/// 共享 factory:克隆成本低,所有克隆体共享同一并发计数器。
pub struct SubAgentFactory {
    sessions: Sessions,
    /// 共享的并发 in-flight 计数器;每次 `spawn()` 递增,`SpawnedChild`
    /// 析构或 `collect_result` 完成时递减。达到 [`crate::MAX_DEPTH`]
    /// 时 `spawn` 拒绝。
    in_flight: Arc<AtomicU8>,
    /// 当前工厂所处的真实父→子→孙嵌套深度（根工厂为 0，`child_factory` 逐层 +1）。
    nesting_depth: u8,
    /// 允许的最大递归嵌套深度（默认 `crate::MAX_DEPTH`，可通过 `set_max_recursion_depth` 收紧）。
    max_recursion_depth: Arc<AtomicU8>,
    /// 父 thread id(用于 `RolloutRecord::Fork` 的 `parent_session_id`)。
    parent_session_id: ThreadId,
    /// 父级模型规格 —— `spec.model` 为 `None` 时用作默认值。
    /// v0.2.2: `Mutex<String>` 让 `handle_reload` 可写;`spawn` 时克隆
    /// 当前值快照进子 `AgentConfig.model`。
    default_model: Mutex<String>,
    /// 父级 registry(与子 agent 共享,使之能复用 API client)。
    registry: SharedModelRegistry,
    /// 子 agent 专用 registry(可选)。
    /// `Some` 时,子 agent 用此 registry 而非父级 registry,
    /// 允许 subagent 拥有独立的 base_url + api_key + model。
    /// `Mutex` 包裹让 `set_child_registry` 走 `&self`(对齐 `set_default_model`
    /// 模式),`Arc<Factory>` clone 后所有副本都看到同一份 registry;
    /// `exec::handle_reload` 热重载 `[subagent_models]` 时替换。
    child_registry: Mutex<Option<SharedModelRegistry>>,
    /// v1.x 功能 6:父 agent 的 skills catalog(可选)。`None` 时 child 用
    /// 空 catalog(向后兼容,M5 v0 行为);`Some` 时注入到 child 的 M4,
    /// 让 subagent 也能 LoadSkill / 使用 skill 工具。`spawn` 时若
    /// `spec.allowed_skills` 非空,会克隆一份独立 catalog 并设置白名单
    /// (避免共享 catalog 的白名单在并发 spawn 间互相污染)。
    parent_skills: Mutex<Option<Arc<zhuye_skills::SkillsCatalog>>>,
    /// 父级 tool registry —— 子 agent 接收其过滤后的视图。
    parent_tools: Arc<ToolRegistry>,
    /// review 修复:按 role 覆盖子代理的工具来源。同名工具(如 discussion
    /// 的 `send_message`,每个 participant 实例携带不同 `self_id`)无法共存
    /// 于单一 registry(map 按 name 覆盖,后注册者吞掉先注册者,所有子代理
    /// 共用最后一个身份)。`Some` 时 `spawn` 按 `spec.role` 从对应 registry
    /// 过滤,而非 `parent_tools`。
    role_tools: Mutex<HashMap<String, Arc<ToolRegistry>>>,
    /// 父级 cancel token —— 子 agent 继承它。
    /// v1.4 A1:`Mutex` 包裹让 `set_cancel` 能走 `&self`(生产装配在
    /// `SubAgentFactory::new` 之后把主会话的 Ctrl-C 令牌覆盖进来,
    /// spawn 派生的 child_token 因此挂在会话令牌下,级联取消生效)。
    cancel: Mutex<CancellationToken>,
    /// 父级 recorder(可选),用于写入 `Fork` 记录 + 创建子 agent JSONL 文件。
    recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    /// v1.12:父会话工作区(装配点传入)。子会话 SessionMeta.workspace
    /// 继承它 —— 否则子会话落"未归属"组,与父会话在侧栏错位。
    workspace: Mutex<Option<std::path::PathBuf>>,
    /// v1.12:rollout 根目录。`Some` 时子代理 spawn 落**独立 JSONL**
    /// (`<base>/<child_id>.jsonl`,SessionMeta 带 parent_session_id),
    /// 桌面侧栏可把子会话挂在父会话下展示;`None` = 维持旧行为
    /// (内存即丢,只在父 rollout 记 Fork 血缘)。
    rollout_base: Mutex<Option<std::path::PathBuf>>,
    /// M5 v0:子 agent 仅获得一份最小 `AgentConfig`(无 M4 依赖)。若日后
    /// 需要子 agent 共享父级的 compactor / memory / skills,
    /// 在此处添加 `parent_m4: Option<M4Deps>` 并向下传递到子 agent。
    _no_parent_m4: (),
    /// v1.0.0-rc2: plugin 提供的 sub-agent spec —— key 是 plugin id,
    /// value 是该 plugin 注册的所有 spec。`PluginManager::load` 调
    /// `register_plugin_spec`;`unload` 调 `take_plugin_specs` 反注册。
    plugin_specs: Mutex<HashMap<String, Vec<SubAgentSpec>>>,
    /// v1.1.0: 运行时由 `TaskManager::sync_team_specs` 注入的动态 spec —— key 是
    /// `role`,value 是 spec。**不**被 `child_factory` 继承,与 `plugin_specs`
    /// 同语义(子 factory 仅继承 spawn 自身需要的 spec,不在自己身上管理)。
    ///
    /// 用途:Phase 3 起 `TeamCreate` 把团队成员的 `TeamMemberSpec` 转
    /// `SubAgentSpec` 注入到本字段,后续 `call_<role>` 即可 spawn。Phase 6
    /// TUI 任务面板直接消费 `list_specs` 渲染团队成员列表。
    dynamic_specs: Mutex<HashMap<String, SubAgentSpec>>,
    /// v1.1.0 Phase 6 P0:跨 turn 共享的子代理调用注册表。
    /// `None` 表示未接入(默认 / 单测);`exec::bootstrap_m5`
    /// 通过 `set_subagent_registry` 注入 `M4Deps` 的同一 Arc,
    /// `CallSubAgentTool::execute` 写,`pre_loop` 读 + 渲染成
    /// `<system-reminder>`。`Mutex` 包裹让 `set_subagent_registry`
    /// 走 `&self`(对齐 `set_default_model` 模式),`Arc<Factory>` clone
    /// 后所有副本都看到同一份 registry。
    subagent_registry: Mutex<Option<Arc<SubagentRegistry>>>,
    /// v1.1.0 Phase 4:coordinator 模式开关。`true` 时 `spawn` 在应用
    /// `spec.allowed_tools` 过滤后的结果基础上再经
    /// `build_worker_tool_registry` 剔除 `INTERNAL_WORKER_TOOLS`,
    /// 保证 spec 允许白名单与 coordinator 隔离策略同时生效。
    /// `AtomicBool` 而非 `Mutex<bool>`:spawn 热路径只读,reload 偶写,无锁竞争。
    coordinator_mode: Arc<AtomicBool>,
    /// v1.1.0 Phase 4:coordinator 模式启用时,spawn 时附加到子 agent
    /// user input 末尾的「Coordinator Principle」reminder 文本。`None`
    /// 时不附加。`Mutex<Option<String>>` 让 `set_coordinator_mode` 走 `&self`
    /// (对齐 `set_default_model` 模式),子 factory 通过 clone 共享。
    coordinator_footer: Mutex<Option<String>>,
    /// P2 `git-worktree-auto`:coordinator 模式下 per-worker worktree 规划器。
    /// `None`(默认)= worker 不隔离,沿用父工作区;`Some` 时
    /// spawn 走 `ensure_for_task(child_session_id)` 给每个 worker 建独立 worktree,
    /// 子 `AgentConfig.workspace` 指向该 worktree 路径。
    worktree_coordinator: Mutex<Result<Option<Arc<zhuye_tools::WorktreeCoordinator>>, String>>,
    /// v1.2 P1:父 agent 的 telemetry sink(可选)。`None`(默认)= 子 agent
    /// 不落库(向后兼容);`Some` 时 `spawn` 把它 clone 进子 `AgentConfig.telemetry`,
    /// 让子 agent 内的 `model_call` 自动复用 core 既有落库逻辑
    /// (`query_source = "main_turn"`)。对齐 `parent_skills` / `subagent_registry`
    /// 的 `Mutex<Option<Arc<_>>>` + setter 模式。
    telemetry: Mutex<Option<Arc<zhuye_telemetry::TelemetrySink>>>,
    /// v1.4 A1:子代理运行注册表(在飞子代理取消令牌表,注意与
    /// `subagent_registry` 的「已完成调用记录缓存」区分)。`None`(默认)=
    /// spawn 不登记(测试 / 旧调用方);`Some` = spawn 把子会话号 + 子
    /// cancel 令牌登记进去,`Op::Interrupt { child_id }` 经父
    /// `AgentConfig.subagent_runtime` 路由到同一张表实现定向中断。
    /// exec bootstrap 创建一个 `Arc` 同时注入父配置与本工厂。
    runtime_registry: Mutex<Option<Arc<zhuye_core::SubagentRuntimeRegistry>>>,
    /// 父会话的审批 waiter / session allow;子代理共享后才能把审批回执
    /// 路由回真正等待的 gate。`Mutex` + setter:宿主常在构造工厂之后才拿到
    /// 父配置(桌面 / 插件宿主先建工厂再装配),与 `set_parent_config` 同一模式。
    approval_context: Mutex<zhuye_tools::ApprovalContext>,
    /// 父会话权限/沙箱策略模板。仅继承安全相关字段,子代理仍保留自己的
    /// 工作区、M4、recorder 和状态槽。
    parent_config: Mutex<Option<AgentConfig>>,
}

impl std::fmt::Debug for SubAgentFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubAgentFactory")
            .field("parent_session_id", &self.parent_session_id)
            .field("default_model", &self.default_model.lock().clone())
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .finish()
    }
}

impl SubAgentFactory {
    /// 在给定父 thread 下构造一个 factory。
    pub fn new(
        parent_session_id: ThreadId,
        default_model: impl Into<String>,
        registry: SharedModelRegistry,
        child_registry: Option<SharedModelRegistry>,
        parent_tools: Arc<ToolRegistry>,
        cancel: CancellationToken,
        recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    ) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(AtomicU8::new(0)),
            nesting_depth: 0,
            max_recursion_depth: Arc::new(AtomicU8::new(crate::MAX_DEPTH)),
            parent_session_id,
            default_model: Mutex::new(default_model.into()),
            registry,
            child_registry: Mutex::new(child_registry),
            parent_skills: Mutex::new(None),
            parent_tools,
            role_tools: Mutex::new(HashMap::new()),
            cancel: Mutex::new(cancel),
            workspace: Mutex::new(None),
            rollout_base: Mutex::new(None),
            recorder,
            _no_parent_m4: (),
            plugin_specs: Mutex::new(HashMap::new()),
            dynamic_specs: Mutex::new(HashMap::new()),
            subagent_registry: Mutex::new(None),
            coordinator_mode: Arc::new(AtomicBool::new(false)),
            coordinator_footer: Mutex::new(None),
            worktree_coordinator: Mutex::new(Ok(None)),
            telemetry: Mutex::new(None),
            runtime_registry: Mutex::new(None),
            approval_context: Mutex::new(zhuye_tools::ApprovalContext::default()),
            parent_config: Mutex::new(None),
        }
    }

    /// 当前并发 in-flight 数(父级为 0,每次 spawn +1,
    /// `SpawnedChild` 析构 / `collect_result` 完成时 -1)。
    pub fn depth(&self) -> u8 {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// 当前工厂所处的递归嵌套层级（根工厂为 0）。
    pub fn nesting_depth(&self) -> u8 {
        self.nesting_depth
    }

    /// 设置允许的最大父→子→孙嵌套深度；`None` 恢复为 `crate::MAX_DEPTH`。
    pub fn set_max_recursion_depth(&self, limit: Option<u8>) {
        self.max_recursion_depth
            .store(limit.unwrap_or(crate::MAX_DEPTH).max(1), Ordering::SeqCst);
    }

    /// 主动清扫所有未修改的空闲隔离工作树（不删除存在未提交改动的 worktree）。
    pub fn cleanup_idle_worktrees(&self) -> usize {
        self.worktree_coordinator()
            .map_or(0, |coord| coord.cleanup_clean_tasks())
    }

    /// 父 session 的 thread id —— coordinator scratchpad 路径与 reload 复用。
    pub fn parent_session_id(&self) -> ThreadId {
        self.parent_session_id
    }

    /// 读当前 default model spec。`spawn` 时和测试窥探都用。
    pub fn default_model(&self) -> String {
        self.default_model.lock().clone()
    }

    /// 写入新 default model spec。仅供 `exec::handle_reload` 在
    /// 检测到 `~/.zhuye/config.toml` 变更后调用 —— 已 spawn 子 agent
    /// 不受影响(它们已经快照);后续 `spawn()` 拿新值。
    pub fn set_default_model(&self, new_spec: impl Into<String>) {
        *self.default_model.lock() = new_spec.into();
    }

    // ── v1.x: child registry 热重载(独立 base_url + api_key) ──────────

    /// 写入/替换 child 专用 registry。仅供 `exec::handle_reload`
    /// 在检测到 `[subagent_providers]` 段变更后调用 —— 重建独立 registry
    /// 并替换;后续 `spawn()` 拿新 registry。`None` 清除 → 回退父共享
    /// registry(向后兼容)。对齐 `set_default_model` 的 `&self` 模式。
    pub fn set_child_registry(&self, registry: Option<SharedModelRegistry>) {
        *self.child_registry.lock() = registry;
    }

    /// 读当前 child registry 快照(若有)。`spawn` 与测试窥探用。
    pub fn current_child_registry(&self) -> Option<SharedModelRegistry> {
        self.child_registry.lock().clone()
    }

    // ── review 修复: per-role 工具注册表(同名工具多身份共存) ──────────

    /// 为指定 `role` 注入专属工具注册表。`spawn` 时若该 role 有覆盖,
    /// 子代理的 `allowed_tools` 过滤从该 registry 选取,而非共享的
    /// `parent_tools`。适用于"同名工具、不同实例"的场景(典型:
    /// discussion 每个 participant 的 `send_message` 携带不同 `self_id`)。
    pub fn set_role_tools(&self, role: &str, registry: Arc<ToolRegistry>) {
        self.role_tools.lock().insert(role.to_string(), registry);
    }

    /// 读取指定 role 的工具注册表覆盖(若有)。
    pub fn role_tools(&self, role: &str) -> Option<Arc<ToolRegistry>> {
        self.role_tools.lock().get(role).cloned()
    }

    // ── v1.x 功能 6: parent skills 注入(subagent 支持 skill) ──────────

    /// 注入父 agent 的 skills catalog。仅供 `exec::bootstrap_m5`
    /// 在 M4Deps 构造后调一次 —— factory 与父 M4 持有同一 Arc,subagent
    /// spawn 时把它放进 child 的 M4,让子 agent 也能 LoadSkill / 使用 skill。
    pub fn set_parent_skills(&self, catalog: Arc<zhuye_skills::SkillsCatalog>) {
        *self.parent_skills.lock() = Some(catalog);
    }

    // ── v1.2 P1: telemetry sink 注入(子 agent 落库) ─────────────────────

    /// 注入父 agent 的 telemetry sink。仅供 `exec::bootstrap_m5`
    /// 在 sink 构造后调一次 —— `spawn` 时把它 clone 进子 `AgentConfig.telemetry`,
    /// 让子 agent 内的 `model_call` 复用 core 既有落库逻辑。
    /// `None`(默认)= 子 agent 不落库(向后兼容)。对齐 `set_parent_skills`
    /// 的 `&self` 模式,`Arc<Factory>` clone 后所有副本共享同一 sink。
    pub fn set_telemetry(&self, sink: Option<Arc<zhuye_telemetry::TelemetrySink>>) {
        *self.telemetry.lock() = sink;
    }

    /// 读当前 telemetry sink 快照(若有)。`spawn` 用。
    pub fn current_telemetry(&self) -> Option<Arc<zhuye_telemetry::TelemetrySink>> {
        self.telemetry.lock().clone()
    }

    // ── v1.1.0 Phase 6 P0: subagent registry 共享 ───────────────────────

    /// 注入跨 turn 共享的子代理注册表。仅供 `exec::bootstrap_m5`
    /// 在 `M4Deps` 构造后调一次 —— factory 与 M4Deps 持有同一 Arc,
    /// `CallSubAgentTool::execute` 写,`pre_loop` 读。
    pub fn set_subagent_registry(&self, registry: Arc<SubagentRegistry>) {
        *self.subagent_registry.lock() = Some(registry);
    }

    /// 读当前注册表(若有)。给 `CallSubAgentTool::execute` 用。
    pub fn subagent_registry(&self) -> Option<Arc<SubagentRegistry>> {
        self.subagent_registry.lock().clone()
    }

    // ── v1.4 A1: 子代理运行注册表(定向中断) ─────────────────────────

    /// 注入子代理运行注册表。仅供 `exec` bootstrap 调一次 ——
    /// 同一 `Arc` 同时注入父 `AgentConfig::subagent_runtime`(Interrupt
    /// 路由侧)与本工厂(spawn 登记侧)。子 factory 经 `child_factory`
    /// 继承同一 Arc,孙级 spawn 登记进同一张表。
    pub fn set_runtime_registry(&self, registry: Arc<zhuye_core::SubagentRuntimeRegistry>) {
        *self.runtime_registry.lock() = Some(registry);
    }

    /// 读当前运行注册表(若有)。
    pub fn runtime_registry(&self) -> Option<Arc<zhuye_core::SubagentRuntimeRegistry>> {
        self.runtime_registry.lock().clone()
    }

    /// 返回与父会话共享的审批路由状态。
    pub fn approval_context(&self) -> zhuye_tools::ApprovalContext {
        self.approval_context.lock().clone()
    }

    /// 注入父会话的审批路由状态。修复原因/依据:此前该字段构造时写死
    /// 默认实例且无 setter,宿主自建的工厂(如桌面 / 插件宿主)只能靠
    /// `set_parent_config` 在 spawn 时间接继承,`approval_context()` 读到的
    /// 仍是另一张表;显式共享后两条路径指向同一组 waiter 与挂起交互表。
    pub fn set_approval_context(&self, context: zhuye_tools::ApprovalContext) {
        *self.approval_context.lock() = context;
    }

    /// v1.12:设置父会话工作区(子会话 SessionMeta.workspace 继承)。
    pub fn set_workspace(&self, ws: std::path::PathBuf) {
        *self.workspace.lock() = Some(ws);
    }

    /// v1.12:设置 rollout 根目录 —— 开启子代理会话落盘。装配点(exec
    /// bootstrap / 桌面线程工厂)传 `zhuye_rollout::path::default_base()`。
    pub fn set_rollout_base(&self, base: std::path::PathBuf) {
        *self.rollout_base.lock() = Some(base);
    }

    /// 设置子代理继承的父会话安全策略。
    pub fn set_parent_config(&self, config: AgentConfig) {
        *self.parent_config.lock() = Some(config);
    }

    /// 角色提示词按子代理模型解析(v1.13)。
    ///
    /// `spec.system_prompt` 非空(用户在 `.zhuye/subagents/*.md` 或 TOML
    /// 显式定义)时原文不动 —— 用户内容优先;为空(硬编码 explorer /
    /// 未写正文的定义)时从提示词库按 `child_model` 解析
    /// `subagent.<role>` section。与主线程 system prompt / 工具描述走
    /// 同一条匹配链(default → 厂商层 → 目录变体,Auto 时按模型智能
    /// 匹配,Manual 固定方案,Default 落 default 层),选择策略继承父
    /// 会话。修复原因:此前 bootstrap 用 `resolve("")` 把 default 层
    /// 文案在启动时焊死进 spec —— 换模型后 explorer 角色提示词不跟随,
    /// 与「提示词按模型匹配」的整体语义脱节。
    fn resolve_role_prompt(&self, spec: &SubAgentSpec, child_model: &str) -> String {
        if !spec.system_prompt.trim().is_empty() {
            return spec.system_prompt.clone();
        }
        let key = format!("subagent.{}", spec.role);
        let plugin_policy = self
            .parent_config
            .lock()
            .as_ref()
            .and_then(|parent| {
                parent
                    .plugin_state_snapshots
                    .read()
                    .get("smart-prompt")
                    .cloned()
            })
            .and_then(|provider| provider.snapshot_any())
            .and_then(|any| {
                any.downcast_ref::<zhuye_prompt::ActivePromptPolicySnapshot>()
                    .cloned()
            });
        if let Some(policy) = plugin_policy {
            return policy
                .library
                .resolve_selection(child_model, &policy.selection)
                .set
                .get_or(&key, SUBAGENT_PROMPT_FALLBACK)
                .to_string();
        }
        // `smart-prompt` 插件未挂载时，使用纯静态基础默认文案（不按子模型厂商自适应）。
        zhuye_prompt::PromptSet::embedded_default()
            .get_or(&key, SUBAGENT_PROMPT_FALLBACK)
            .to_string()
    }

    /// v1.4 A1:替换父级 cancel 令牌。`SubAgentFactory::new` 的 cancel 参数
    /// 供测试 / 旧调用方传独立令牌;生产装配(bootstrap_m5)随后用本方法
    /// 把**主会话**的 Ctrl-C 令牌覆盖进来,使 spawn 派生的 child_token
    /// 挂在会话令牌之下 —— `Op::Shutdown` / Ctrl-C 能级联取消所有在飞
    /// 子代理。`CancellationToken` 是共享句柄,clone 廉价。
    pub fn set_cancel(&self, cancel: CancellationToken) {
        *self.cancel.lock() = cancel;
    }

    // ── v1.1.0 Phase 4: coordinator mode 注入 ─────────────────────────

    /// 设置 coordinator 模式开关与 footer 文本。仅供
    /// `exec::bootstrap_m4` 在 `coord_cfg.enabled` 时调一次。
    ///
    /// - `enabled = true` → `spawn` 先按 `spec.allowed_tools` 收窄工具集合,再经
    ///   `build_worker_tool_registry` 剔除 `INTERNAL_WORKER_TOOLS`(`TeamCreate` / `TeamDelete` /
    ///   `send_message`),确保只读 worker 不会拿到未授权工具或协调者专用工具。
    /// - `enabled = false` → 只按 `spec.allowed_tools` 过滤。
    /// - `footer = Some(text)` → spawn 时把 `[Coordinator Principle]` 段附加
    ///   到 `combined_user_input` 末尾,提醒 worker 独立综合结果。
    ///
    /// 子 factory 通过 `child_factory` 共享同一 `Arc<AtomicBool>` + clone
    /// 当前 footer,与 `subagent_registry` 模式一致。
    pub fn set_coordinator_mode(&self, enabled: bool, footer: Option<String>) {
        self.coordinator_mode.store(enabled, Ordering::SeqCst);
        *self.coordinator_footer.lock() = footer;
    }

    /// 当前 coordinator 模式开关(供测试与诊断)。
    pub fn is_coordinator_mode(&self) -> bool {
        self.coordinator_mode.load(Ordering::SeqCst)
    }

    /// 当前 coordinator footer 文本(供测试与诊断)。
    pub fn coordinator_footer(&self) -> Option<String> {
        self.coordinator_footer.lock().clone()
    }

    /// P2 `git-worktree-auto`:注入 per-worker worktree 规划器。
    /// 设置后 `spawn` 会给每个子会话建独立 worktree 并把子工作区指向它。
    /// `None` 恢复共享工作区。
    pub fn set_worktree_coordinator(&self, c: Option<Arc<zhuye_tools::WorktreeCoordinator>>) {
        *self.worktree_coordinator.lock() = Ok(c);
    }

    /// 隔离已启用但装配失败:记下原因,后续子会话派发必须拒绝。
    pub fn set_worktree_isolation_error(&self, error: String) {
        *self.worktree_coordinator.lock() = Err(error);
    }

    /// 当前 worktree 规划器(供测试与诊断)。
    pub fn worktree_coordinator(&self) -> Option<Arc<zhuye_tools::WorktreeCoordinator>> {
        self.worktree_coordinator
            .lock()
            .as_ref()
            .ok()
            .and_then(Clone::clone)
    }

    // ── v1.0.0-rc2: plugin sub-agent 注册 ────────────────────────────

    /// 注册一个 plugin 提供的 sub-agent spec。
    ///
    /// `PluginManager::load` 在 plugin load 时调此方法,把 spec 存到
    /// factory 的 plugin 命名空间下;后续 `PluginManager` 还会构造对应的
    /// `CallSubAgentTool` 实例并 `tools.register_plugin_tool()` 挂到
    /// `ToolRegistry`。`spawn` 本身不查这个表 —— 它通过 `CallSubAgentTool`
    /// 持有 spec 的引用直接 spawn,避免一次额外查表。
    ///
    /// 反注册:`take_plugin_specs(plugin_id)` 在 `PluginManager::unload`
    /// 时拿回所有 spec,反注册对应的 `CallSubAgentTool`。
    pub fn register_plugin_spec(&self, plugin_id: &str, spec: SubAgentSpec) {
        if let Err(e) = spec.validate() {
            tracing::warn!(
                plugin = %plugin_id,
                role = %spec.role,
                error = %e,
                "plugin agent spec 校验失败,跳过"
            );
            return;
        }
        let mut map = self.plugin_specs.lock();
        map.entry(plugin_id.to_string()).or_default().push(spec);
    }

    /// 取出并移除某个 plugin 的所有 spec。返回被移除的 specs,给 caller
    /// 反注册对应的 `CallSubAgentTool`(`ToolRegistry::unregister(name)`)。
    pub fn take_plugin_specs(&self, plugin_id: &str) -> Vec<SubAgentSpec> {
        self.plugin_specs
            .lock()
            .remove(plugin_id)
            .unwrap_or_default()
    }

    /// 只读列出某个 plugin 注册的 specs(不消耗)—— 给 UI / 测试用。
    pub fn plugin_specs_for(&self, plugin_id: &str) -> Vec<SubAgentSpec> {
        self.plugin_specs
            .lock()
            .get(plugin_id)
            .cloned()
            .unwrap_or_default()
    }

    /// 列出所有已注册 plugin id —— 字典序,保证测试与 UI 渲染稳定。
    pub fn registered_plugin_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.plugin_specs.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    // ── v1.1.0: dynamic specs (TeamCreate / CLI / 运行时注入) ────────

    /// 替换全部 dynamic specs —— 由 `TaskManager::sync_team_specs` 在每次
    /// 团队成员变更后调用。`specs` 中 `validate` 失败的项跳过 + `warn`,
    /// 与 `register_plugin_spec` 风格一致,保证失败的 spec 不污染 factory。
    pub fn set_specs(&self, specs: Vec<SubAgentSpec>) {
        let mut map = self.dynamic_specs.lock();
        map.clear();
        for spec in specs {
            if let Err(e) = spec.validate() {
                warn!(
                    role = %spec.role,
                    error = %e,
                    "sync_team_specs: spec validate 失败,跳过"
                );
                continue;
            }
            map.insert(spec.role.clone(), spec);
        }
    }

    /// 追加单个 spec。返回 `true` = 成功;`false` = `validate` 失败(spec
    /// 未被注入)。给 CLI `zhuye task team-sync` 子命令用。
    pub fn add_spec(&self, spec: SubAgentSpec) -> bool {
        if let Err(e) = spec.validate() {
            warn!(role = %spec.role, error = %e, "add_spec: spec validate 失败");
            return false;
        }
        self.dynamic_specs.lock().insert(spec.role.clone(), spec);
        true
    }

    /// 按 role 移除 spec。返回 `true` = 有移除,`false` = 不存在。
    pub fn remove_spec(&self, role: &str) -> bool {
        self.dynamic_specs.lock().remove(role).is_some()
    }

    /// 列出全部 dynamic specs —— 按 `(role, name)` 字典序对,供 Phase 6
    /// TUI 任务面板渲染团队成员列表,以及 CLI `zhuye task team-sync --list`。
    pub fn list_specs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = self
            .dynamic_specs
            .lock()
            .values()
            .map(|s| (s.role.clone(), s.name.clone()))
            .collect();
        pairs.sort();
        pairs
    }

    /// 按 role 取单个 spec 副本。
    pub fn get_spec(&self, role: &str) -> Option<SubAgentSpec> {
        self.dynamic_specs.lock().get(role).cloned()
    }

    /// 为子 thread 构造一个共享本 factory 深度计数器的 factory。
    /// 由 [`spawn`] 使用 —— 让子 agent 拥有相同深度预算,从而其 spawn 也被计入。
    pub fn child_factory(&self) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::clone(&self.in_flight),
            nesting_depth: self.nesting_depth.saturating_add(1),
            max_recursion_depth: Arc::clone(&self.max_recursion_depth),
            parent_session_id: self.parent_session_id,
            default_model: Mutex::new(self.default_model.lock().clone()),
            registry: self.registry.clone(),
            // 子 factory 继承父级的 child_registry —— 孙级 subagent 也走独立凭证。
            // 取父级当前快照(独立 Mutex,后续父子互不影响热重载)。
            child_registry: Mutex::new(self.child_registry.lock().clone()),
            // 子 factory 继承父级 parent_skills —— 孙级也能用 skill。
            parent_skills: Mutex::new(self.parent_skills.lock().clone()),
            parent_tools: self.parent_tools.clone(),
            // per-role 工具注册表同样父子共享 —— 孙级 spawn 的身份路由
            // 语义与父级一致(discussion 场景下子代理可能再 spawn)。
            role_tools: Mutex::new(self.role_tools.lock().clone()),
            cancel: Mutex::new(self.cancel.lock().clone()),
            workspace: Mutex::new(self.workspace.lock().clone()),
            rollout_base: Mutex::new(self.rollout_base.lock().clone()),
            recorder: self.recorder.clone(),
            _no_parent_m4: (),
            // 子 factory 不继承 plugin_specs —— 子 agent 不需要管理
            // 父级 plugin;`PluginManager` 直接在父 factory 上操作。
            plugin_specs: Mutex::new(HashMap::new()),
            // dynamic_specs 同样不继承 —— spawn 时由调用方把需要的 spec
            // 显式 `add_spec` 到子 factory,避免子 agent 误用父级团队成员。
            dynamic_specs: Mutex::new(HashMap::new()),
            // registry 在父子间共享同一 Arc(若父注入了),保证孙级
            // 子代理也能被父级 pre_loop 看到。
            subagent_registry: Mutex::new(self.subagent_registry.lock().clone()),
            // coordinator 模式在父子间共享 —— 父启用时,子 spawn 出的孙级
            // 也走 worker tool 白名单;`Arc<AtomicBool>` 多读单写无锁竞争。
            coordinator_mode: self.coordinator_mode.clone(),
            // footer 走 clone 当前值快照(子 factory 后可独立更新)。
            coordinator_footer: Mutex::new(self.coordinator_footer.lock().clone()),
            // worktree 规划器在父子间共享同一 Arc(若父注入了),让孙级
            // spawn 也走 worktree 隔离。
            worktree_coordinator: Mutex::new(self.worktree_coordinator.lock().clone()),
            // v1.2 P1:telemetry sink 在父子间共享 —— 孙级 subagent 也复用
            // 父级同一 sink(同一 session_id,落库记录连续)。
            telemetry: Mutex::new(self.telemetry.lock().clone()),
            // v1.4 A1:运行注册表在父子间共享同一 Arc —— 孙级 spawn 也登记
            // 进同一张表,`Op::Interrupt { child_id }` 可跨级定向路由。
            runtime_registry: Mutex::new(self.runtime_registry.lock().clone()),
            approval_context: Mutex::new(self.approval_context.lock().clone()),
            parent_config: Mutex::new(self.parent_config.lock().clone()),
        }
    }

    /// 为 `spec` spawn 一个子 thread。返回子 agent 的 `TurnHandle`、
    /// 新的子 `ThreadId`,以及一个子 factory 用于进一步嵌套。
    /// 若达到深度上限,在任何 `Submission` 入队**之前**返回
    /// [`SubAgentError::MaxDepthExceeded`]。
    pub async fn spawn(
        &self,
        spec: SubAgentSpec,
        parent_tail: Vec<ChatMessage>,
        user_prompt: String,
    ) -> Result<SpawnedChild, SubAgentError> {
        self.spawn_with_overrides(
            spec,
            parent_tail,
            user_prompt,
            SpawnThreadOverrides::default(),
        )
        .await
    }

    /// 携带父回合 `approval_policy` / `sandbox_policy` 等每回合覆盖 spawn 子 thread。
    pub async fn spawn_with_overrides(
        &self,
        spec: SubAgentSpec,
        parent_tail: Vec<ChatMessage>,
        user_prompt: String,
        overrides: SpawnThreadOverrides,
    ) -> Result<SpawnedChild, SubAgentError> {
        spec.validate().map_err(SubAgentError::SpecInvalid)?;

        // 修复原因/依据：递归嵌套深度与并发槽位（in_flight）是两个维度，必须先检查
        // nesting_depth 上限，否则 4~5 层深嵌套在并发数为 1 时仍能无限套娃。
        let recursion_cap = self.max_recursion_depth.load(Ordering::SeqCst);
        if self.nesting_depth >= recursion_cap {
            return Err(SubAgentError::MaxDepthExceeded { max: recursion_cap });
        }

        let task_budget = zhuye_llm::task_budget::current_task_budget();
        let budget_reservation = task_budget
            .as_ref()
            .map(|budget| budget.reserve_subagent())
            .transpose()
            .map_err(|error| SubAgentError::SpawnFailed(error.to_string()))?;

        try_acquire_in_flight(&self.in_flight)?;
        // 从占位起就由 guard 管理,spawn 在任何 await 处被取消都释放槽位。
        let mut reservation = CleanupGuard {
            in_flight: Some(Arc::clone(&self.in_flight)),
            status_slot: None,
            cancel: None,
            lease: None,
        };

        // 构造子 session —— 新的 `ThreadId` 用于血缘追踪。
        //
        // v1.12:宿主装配了 `rollout_base` 时,子代理落**独立 JSONL**
        // (`SessionMeta.parent_session_id` 指回父会话)—— 桌面侧栏据血缘把
        // 子会话挂在父会话下缩进展示(minimax code 形态),不污染顶层列表。
        // 未装配时维持旧行为:内存即丢,只在父 rollout 记 Fork 血缘。
        let child_thread_id = ThreadId::new();
        // 修复原因:隔离失败后静默回退共享目录会让并发 worker 互相覆盖。
        // 在写入会话记录之前建立工作区,失败时直接拒绝并释放并发槽位。
        let isolation = self.worktree_coordinator.lock().clone();
        let isolation = isolation
            .map_err(|error| SubAgentError::SpawnFailed(format!("worktree 隔离失败: {error}")))?;
        let workspace = match isolation.as_ref() {
            Some(coordinator) => coordinator
                .ensure_for_task(&child_thread_id.to_string(), true)
                .map(|state| state.worktree_path)
                .map_err(|e| SubAgentError::SpawnFailed(format!("worktree 隔离失败: {e}")))?,
            None => self
                .parent_config
                .lock()
                .as_ref()
                .map(AgentConfig::current_workspace)
                .or_else(|| self.workspace.lock().clone())
                .map_or_else(std::env::current_dir, Ok)
                .map_err(|e| SubAgentError::SpawnFailed(format!("无法确定父工作区: {e}")))?,
        };
        let child_recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>> = {
            let base = self.rollout_base.lock().clone();
            base.map(|base| {
                Arc::new(zhuye_rollout::JsonlRolloutWriter::new(
                    base,
                    child_thread_id,
                )) as Arc<dyn zhuye_protocol::RolloutRecorder>
            })
        };
        if let Some(child_rec) = child_recorder.as_ref() {
            let _ = child_rec
                .record(RolloutRecord::SessionMeta {
                    session_id: child_thread_id,
                    model: spec
                        .model
                        .clone()
                        .unwrap_or_else(|| self.default_model.lock().clone()),
                    started_at: chrono::Utc::now(),
                    // 恢复以会话元数据定位工作区,必须与实际执行目录一致。
                    workspace: Some(workspace.to_string_lossy().into_owned()),
                    parent_session_id: Some(self.parent_session_id),
                })
                .await;
        }

        // 向父 recorder(若有)写入 `Fork` 记录,这样恢复时可查询父子关系。
        if let Some(rec) = self.recorder.as_ref() {
            let _ = rec
                .record(RolloutRecord::Fork {
                    parent_session_id: self.parent_session_id,
                    branch_name: spec.role.clone(),
                    child_session_id: Some(child_thread_id),
                })
                .await;
        }

        // 构造仅包含 `allowed_tools` 的过滤后 tool registry。
        //
        // 修复原因/依据(L114):此前 `coordinator_mode = true` 时直接无视 `spec.allowed_tools`
        // 将全部非 internal 工具挂给子代理,导致明确要求无工具的讨论裁判(`allowed_tools: []`)
        // 在 coordinator 模式下也能看到敏感工具。现先按原有白名单筛选,再在 coordinator
        // 模式下叠加 `build_worker_tool_registry` 排除 `INTERNAL_WORKER_TOOLS`。
        let role_registry = self.role_tools(&spec.role);
        let tool_source: &ToolRegistry = role_registry.as_deref().unwrap_or(&self.parent_tools);
        let coordinator_mode = self.coordinator_mode.load(Ordering::SeqCst);
        let filtered = {
            // 修复原因:用 register 复制会抹掉来源标签,使子会话把
            // 外部工具当成内置工具。保留父级已经完成的来源与权限包装。
            let registry = ToolRegistry::default();
            for name in &spec.allowed_tools {
                if let Some((source, tool)) = tool_source.get_with_source(name) {
                    registry.register_with_source(source, tool);
                }
            }
            registry
        };
        let child_tools = Arc::new(if coordinator_mode {
            build_worker_tool_registry(&filtered)
        } else {
            filtered
        });

        // 构造子 `AgentConfig` + thread。在 spawn 入口处快照 `default_model` —— reload 写锁不会和这里的读锁竞争(锁粒度 String 几纳秒)。
        // 在 spawn 入口取 —— reload 写锁不会和这里读锁竞争(锁粒度 String
        // 几纳秒)。
        let child_model = spec
            .model
            .clone()
            .unwrap_or_else(|| self.default_model.lock().clone());
        // 角色提示词按子代理实际模型解析(v1.13:`subagent.<role>` 随模型
        // 智能切换,与主线程 system prompt / 工具描述同一匹配链)。在
        // `child_model` 被 `AgentConfig::new` 消耗前计算。
        let role_prompt = self.resolve_role_prompt(&spec, &child_model);
        let history = zhuye_core::resume::repair_orphan_tool_calls(parent_tail);
        // 修复原因:子会话记录器使用 child_thread_id 作文件名,若引擎
        // 再随机分配会话号,工具执行账本和历史回放会指向不同会话。
        let mut cfg = AgentConfig::new(child_model, workspace)
            .with_session_id(child_thread_id)
            .with_preload_messages(history)
            .with_approval_context(self.approval_context.lock().clone());
        // 子代理的文件系统沙箱是硬边界:写类工具对越界写保持 PathEscape
        // 硬拒,不走强制审批(ask_tool_forced 会被父级权限规则短路直通,
        // 让子代理模型输出逃逸出写根)。主线程的「越界写经审批」语义不变。
        cfg.subagent_scope = true;
        let budget_slot = Arc::new(parking_lot::RwLock::new(task_budget));
        cfg.inherited_task_budget_slot = Some(budget_slot.clone());
        let inherited_compactor = if let Some(parent) = self.parent_config.lock().clone() {
            let policy = parent.inheritable_policy();
            let compactor = policy.compactor.clone();
            cfg.apply_inheritable_policy(policy);
            compactor
        } else {
            None
        };
        // 修复原因:无 recorder 的子会话需要串行历史才能在续派时保留上下文。
        cfg.serial_turns = true;
        // 修复原因:首轮的父上下文只预载而不落子会话日志;后续仅回放
        // 日志会丢失子代理已经看到的内容,因此续派使用进程内完整历史。
        cfg.in_memory_history_authoritative = true;

        // v1.x 功能 6:child M4 构造。即便没有 recorder,也构造一份 m4
        // (注入 skills catalog + subagent registry),让 subagent 拥有
        // skill 能力 + 完成记录 reminder。优先继承父会话 Compactor（无则
        // 退化为 WindowRatio(0.85) 自适应压缩），避免回落到 10k 测试默认值。
        let parent_skills = self.parent_skills.lock().clone();
        let mut m4 = zhuye_core::config::subagent_m4_deps("subagent", inherited_compactor);
        // v1.1.0 review bug-1 (P0):注入父 factory 的同一 subagent registry Arc。
        if let Some(reg) = self.subagent_registry() {
            m4.subagent_registry = reg;
        }
        if let Some(rec) = child_recorder.clone() {
            m4.recorder = Some(rec);
        }
        // v1.x 功能 6:注入 skills。`spec.allowed_skills` 非空时,克隆一份
        // 独立 catalog 并设置白名单(避免共享 catalog 并发污染);
        // 空时直接共享父 catalog Arc(子 agent 继承全部 skill)。
        if let Some(parent_cat) = parent_skills {
            if spec.allowed_skills.is_empty() {
                m4.skills = parent_cat;
            } else {
                let allow: HashSet<String> = spec.allowed_skills.iter().cloned().collect();
                let cloned = clone_catalog_subset(&parent_cat, &allow);
                m4.skills = Arc::new(cloned);
            }
        }
        cfg.m4 = Some(m4);
        // v1.2 P1:注入父 telemetry sink,让子 agent 的 model_call 自动落库
        // (复用 core 既有逻辑,query_source 仍为 "main_turn")。
        if let Some(sink) = self.current_telemetry() {
            cfg.telemetry = Some(sink);
        }
        // 若配置了 child registry(独立的 subagent 凭证),则使用它;否则回退到父级共享 registry。
        let target_registry = self
            .child_registry
            .lock()
            .clone()
            .unwrap_or_else(|| self.registry.clone());
        // per-subagent 迭代上限：参考 Antigravity 子代理限步策略，
        // 当全局 `max_iterations == 0`（主代理无上限）时，子代理仍遵守自身 `spec.max_turns`，
        // 未指定时回退默认安全上限 32，避免递归子代理失控消耗配额。
        const DEFAULT_SUBAGENT_MAX_ITERATIONS: u32 = 32;
        let global_max = cfg.current_max_iterations();
        let child_max = match (spec.max_turns, global_max) {
            (Some(n), 0) => n,
            (Some(n), g) => n.min(g),
            (None, 0) => DEFAULT_SUBAGENT_MAX_ITERATIONS,
            (None, g) => g,
        };
        cfg.set_max_iterations(child_max);
        // v1.4 A1:子 cancel 令牌从 factory 的父级令牌派生(child_token)
        // —— 父会话 `Op::Shutdown` / Ctrl-C 经父令牌自动级联取消所有在飞
        // 子代理(此前子 cfg 用 `AgentConfig::new` 内部的新令牌,父关闭对子
        // 无效,detached 子任务成孤儿空转);`Op::Interrupt { child_id }`
        // 则只 cancel 本令牌,粒度细化到单个子代理。
        let child_cancel = self.cancel.lock().child_token();
        reservation.cancel = Some(child_cancel.clone());
        cfg.cancel = child_cancel.clone();
        // v1.4 C1:登记状态中心(若注入)—— 槽位带角色名,子 cfg 持有
        // 自己的槽(submission_loop / tool_exec 自报告迭代 / 工具 /
        // token),父会话 QuerySubagents 读快照。collect 完成 / Drop 放弃
        // 时槽位转终态并保留一段保留期供事后查询。
        let status_slot = self.runtime_registry().map(|reg| {
            reg.register(
                child_thread_id.to_string(),
                spec.role.clone(),
                child_cancel.clone(),
            )
        });
        reservation.status_slot = status_slot.clone();
        if let Some(slot) = &status_slot {
            cfg.subagent_status = Some(slot.clone());
        }
        let child_thread = Arc::new(AgentThread::new(
            cfg,
            target_registry,
            child_tools.clone(),
            None,
            None,
        ));
        // 仅当父会话未显式禁用 `plan-mode` 插件时为子代理挂载只读门控（无插件能力快照的单测默认保留兼容）。
        let plan_mode_disabled = self.parent_config.lock().as_ref().is_some_and(|p| {
            p.has_plugin_capabilities()
                && p.plugin_capabilities
                    .read()
                    .disabled_plugins
                    .iter()
                    .any(|d| d == "plan-mode")
        });
        if !plan_mode_disabled {
            child_thread.register_hook(zhuye_hooks::builtins::PlanModeGate::default_mode());
        }

        // 子 agent 以单条 User 消息接收 system prompt + role 标签 + user prompt;
        // 筛选出的父级历史由 preload 前置。
        let combined_user_input = build_spawn_user_input(
            &role_prompt,
            &spec.name,
            &user_prompt,
            self.coordinator_mode.load(Ordering::SeqCst),
            self.coordinator_footer.lock().clone(),
        );
        let overrides =
            tighten_overrides_with_parent(self.parent_config.lock().as_ref(), overrides);
        let sub = make_user_input_submission(combined_user_input, &overrides);
        let handle = child_thread.submit(sub).await;
        {
            let mut sessions = self.sessions.lock();
            if sessions.len() >= MAX_CONTINUABLE_SESSIONS
                && let Some(oldest) = sessions
                    .iter()
                    .filter(|(_, session)| !session.busy)
                    .min_by_key(|(_, session)| session.updated)
                    .map(|(id, _)| *id)
            {
                sessions.remove(&oldest);
            }
            sessions.insert(
                child_thread_id,
                ContinuableSession {
                    spec: spec.clone(),
                    tools: child_tools,
                    coordinator: coordinator_mode,
                    isolation,
                    thread: child_thread,
                    cancel: child_cancel,
                    status: status_slot,
                    budget: budget_slot,
                    data_transfer: spec.data_transfer.clone(),
                    busy: true,
                    updated: Instant::now(),
                },
            );
        }
        // 修复原因:子工具可能反向持有工厂,父会话关闭时必须主动清表,
        // 避免工厂与空闲子线程通过工具注册表形成引用环。
        let sessions_weak = Arc::downgrade(&self.sessions);
        if let Some(session_cancel) = reservation.cancel.clone() {
            tokio::spawn(async move {
                session_cancel.cancelled().await;
                if let Some(sessions) = sessions_weak.upgrade() {
                    sessions.lock().remove(&child_thread_id);
                }
            });
        }
        if let Some(budget_reservation) = budget_reservation {
            budget_reservation.commit();
        }
        Ok(SpawnedChild {
            session_id: child_thread_id,
            handle,
            data_transfer: spec.data_transfer,
            in_flight: reservation.in_flight.take(),
            status_slot: reservation.status_slot.take(),
            cancel: reservation.cancel.take(),
            lease: Some(ContinuationLease {
                sessions: self.sessions.clone(),
                id: child_thread_id,
                completed: false,
            }),
        })
    }

    /// 向本工厂已完成的同角色子会话派发新任务,保留其上下文与工作区。
    pub async fn follow_up(
        &self,
        spec: &SubAgentSpec,
        session_id: ThreadId,
        prompt: String,
    ) -> Result<SpawnedChild, SubAgentError> {
        self.follow_up_with_overrides(spec, session_id, prompt, SpawnThreadOverrides::default())
            .await
    }

    /// 向已完成的同角色子会话续派任务，并透传父回合 `approval_policy` / `sandbox_policy`。
    pub async fn follow_up_with_overrides(
        &self,
        spec: &SubAgentSpec,
        session_id: ThreadId,
        prompt: String,
        overrides: SpawnThreadOverrides,
    ) -> Result<SpawnedChild, SubAgentError> {
        let budget = zhuye_llm::task_budget::current_task_budget();
        let dispatch = budget
            .as_ref()
            .map(|b| b.reserve_subagent())
            .transpose()
            .map_err(|e| SubAgentError::SpawnFailed(e.to_string()))?;
        try_acquire_in_flight(&self.in_flight)?;
        let mut reservation = CleanupGuard {
            in_flight: Some(self.in_flight.clone()),
            status_slot: None,
            cancel: None,
            lease: None,
        };
        let (thread, status, cancel, transfer) = {
            let mut sessions = self.sessions.lock();
            let session = sessions
                .get_mut(&session_id)
                .ok_or_else(|| SubAgentError::SpawnFailed("子会话不存在或已过期".into()))?;
            if session.spec != *spec {
                // 修复原因:同名角色被重载或替换后,不能沿用旧工具权限与身份。
                return Err(SubAgentError::SpawnFailed("子会话角色或配置不匹配".into()));
            }
            // 修复原因:续用旧工具或共享工作区会绕过热重载后的撤权与隔离策略。
            let isolation = self.worktree_coordinator.lock();
            let isolation_matches = match (&*isolation, &session.isolation) {
                (Ok(None), None) => true,
                (Ok(Some(current)), Some(original)) => Arc::ptr_eq(current, original),
                _ => false,
            };
            let role_tools = self.role_tools(&spec.role);
            let source = role_tools.as_deref().unwrap_or(&self.parent_tools);
            let tools_match = session.tools.list().into_iter().all(|name| {
                match (
                    session.tools.get_with_source(&name),
                    source.get_with_source(&name),
                ) {
                    (Some((old_source, old)), Some((new_source, new))) => {
                        old_source == new_source && Arc::ptr_eq(&old, &new)
                    }
                    _ => false,
                }
            });
            if !isolation_matches
                || session.coordinator != self.coordinator_mode.load(Ordering::SeqCst)
                || !tools_match
            {
                return Err(SubAgentError::SpawnFailed(
                    "子会话安全策略或工具已变化,请重新派发".into(),
                ));
            }
            if session.busy || session.cancel.is_cancelled() {
                return Err(SubAgentError::SpawnFailed("子会话正在运行或已关闭".into()));
            }
            session.busy = true;
            *session.budget.write() = budget;
            (
                session.thread.clone(),
                session.status.clone(),
                session.cancel.clone(),
                session.data_transfer.clone(),
            )
        };
        reservation.lease = Some(ContinuationLease {
            sessions: self.sessions.clone(),
            id: session_id,
            completed: false,
        });
        reservation.cancel = Some(cancel);
        if let Some(slot) = status.as_ref() {
            slot.restart();
            if let Some(registry) = self.runtime_registry() {
                registry.restore_slot(slot.clone());
            }
        }
        reservation.status_slot = status;
        let overrides =
            tighten_overrides_with_parent(self.parent_config.lock().as_ref(), overrides);
        let handle = thread
            .submit(make_user_input_submission(prompt, &overrides))
            .await;
        if let Some(dispatch) = dispatch {
            dispatch.commit();
        }
        Ok(SpawnedChild {
            session_id,
            handle,
            data_transfer: transfer,
            in_flight: reservation.in_flight.take(),
            status_slot: reservation.status_slot.take(),
            cancel: reservation.cancel.take(),
            lease: reservation.lease.take(),
        })
    }
}

/// 角色提示词兜底句:提示词库缺失 `subagent.<role>` section 时使用
/// (库被用户裁剪 / default.md 缺该节)。正常路径不会走到 —— 内嵌
/// default.md 恒含 `subagent.explorer`。
const SUBAGENT_PROMPT_FALLBACK: &str =
    "You are a subagent. Complete the delegated task and return a concise summary.";

/// 构造 spawn 时发给子 agent 的合并 user input。
/// coordinator 启用且 footer 非空时附加 `[Coordinator Principle]` 段；
/// Windows 宿主上附带 `[Runtime Environment]` 提示子代理当前 `bash` 工具实际通过 `cmd.exe` 执行。
pub(crate) fn build_spawn_user_input(
    system_prompt: &str,
    role_name: &str,
    user_prompt: &str,
    coordinator_enabled: bool,
    footer: Option<String>,
) -> String {
    build_spawn_user_input_for_platform(
        system_prompt,
        role_name,
        user_prompt,
        coordinator_enabled,
        footer,
        runtime_windows_shell().as_deref(),
    )
}

fn runtime_windows_shell() -> Option<String> {
    #[cfg(windows)]
    {
        Some(std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub(crate) fn build_spawn_user_input_for_platform(
    system_prompt: &str,
    role_name: &str,
    user_prompt: &str,
    coordinator_enabled: bool,
    footer: Option<String>,
    windows_shell: Option<&str>,
) -> String {
    let mut combined = format!(
        "{}\n\n[Subagent role: {}]\n\n{}",
        system_prompt, role_name, user_prompt
    );
    if let Some(shell) = windows_shell {
        combined.push_str(&format!(
            "\n\n[Runtime Environment]\n- Platform: windows\n- Shell: {shell} (despite the tool name `bash`, commands execute via Windows cmd.exe; prefer `cd`, `where`, `dir` instead of POSIX-only `pwd` or `command -v`)\n"
        ));
    }
    if coordinator_enabled {
        if let Some(footer) = footer {
            if !footer.trim().is_empty() {
                combined.push_str("\n\n[Coordinator Principle]\n");
                combined.push_str(footer.trim());
                combined.push('\n');
            }
        }
    }
    combined
}

/// [`SubAgentFactory::spawn`] 返回的句柄 —— 调用方从 `handle` 排空事件,
/// 并将其传给 [`crate::data_transfer::extract_result`]。
///
/// 析构时自动递减 factory 的 in-flight 计数器(即便调用方忘记
/// `collect_result` 也保证释放槽位),同时 `collect_result_with_usage`
/// 在终态主动释放作为冗余保护。
pub struct SpawnedChild {
    pub session_id: ThreadId,
    pub handle: zhuye_core::TurnHandle,
    pub data_transfer: DataTransferConfig,
    /// 父 factory 的并发计数器句柄。`Drop` 中释放,确保长 session
    /// 即便漏调 `collect_result` 也不会累积到 [`crate::MAX_DEPTH`]。
    ///
    /// 用 `Option<Arc<...>>` 而非裸 `Arc<...>`:让 `collect_result_with_usage`
    /// 可以通过 `Option::take` 安全地把所有权从 `self` 移走,避免
    /// `ManuallyDrop + ptr::read` 的内存泄漏风险;`Drop` 检查 `Some`
    /// 才 fetch_sub,已被 `take` 的句柄不会重复减。
    in_flight: Option<Arc<AtomicU8>>,
    /// v1.4 C1:子代理状态槽。`None` = 未注入状态中心(spawn 侧没
    /// wire);collect 完成路径按终态事件标记 Completed/Cancelled/Failed,
    /// `Drop` 提前放弃路径标记 Cancelled 并 cancel 子令牌(防 detached
    /// 子任务空转)。终态槽位保留在状态中心直至保留期过期被清扫。
    status_slot: Option<Arc<zhuye_core::subagent_registry::SubagentStatusSlot>>,
    /// 即使没有注入状态中心,放弃子代理时也必须取消子任务。
    cancel: Option<CancellationToken>,
    lease: Option<ContinuationLease>,
}

impl std::fmt::Debug for SpawnedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnedChild")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

/// 修复原因/依据：原 fetch_add(1) 在并发尖峰下可能使 AtomicU8 回绕到 0 绕过上限；
/// 用 compare_exchange_weak 循环替代 fetch_update（兼顾 MSRV 1.89 与新版 rustc 弃用检查），
/// 达到 `MAX_DEPTH` 即拒绝写入。
fn try_acquire_in_flight(in_flight: &AtomicU8) -> Result<(), SubAgentError> {
    let mut cur = in_flight.load(Ordering::SeqCst);
    loop {
        if cur >= crate::MAX_DEPTH {
            return Err(SubAgentError::MaxDepthExceeded {
                max: crate::MAX_DEPTH,
            });
        }
        match in_flight.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(()),
            Err(actual) => cur = actual,
        }
    }
}

/// v1.4 A1:collect 路径的终态清理 guard。
///
/// `collect_result_with_usage` 用 `ManuallyDrop` 拆解 `SpawnedChild` 后,
/// 无论走哪条返回路径(extract 失败的提前 `?`、drain 中途错误、正常
/// 完成),guard drop 时都统一执行:in-flight 槽位 fetch_sub、运行注册表
/// 注销、子令牌 cancel(正常完成的子代理已终态,cancel 幂等无害)。
/// 此前的手动释放只在函数末尾,提前 `?` 会造成槽位泄漏与注册表残留。
struct CleanupGuard {
    in_flight: Option<Arc<AtomicU8>>,
    status_slot: Option<Arc<zhuye_core::subagent_registry::SubagentStatusSlot>>,
    cancel: Option<CancellationToken>,
    lease: Option<ContinuationLease>,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some(arc) = self.in_flight.take() {
            arc.fetch_sub(1, Ordering::SeqCst);
        }
        // v1.4 C1:collect 结束仍处 Running = 异常路径(channel 提前
        // 关闭 / panic)—— 标 Cancelled + cancel 子令牌兜底。正常路径
        // 已在 drain 循环内按终态事件标记,finish 的「首个终态为准」
        // 语义让这里的调用成为幂等 no-op。
        if let Some(slot) = self.status_slot.take() {
            if slot.is_running() {
                slot.finish(zhuye_protocol::SubagentRunStateMirror::Cancelled);
            }
        }
        if let Some(cancel) = self.cancel.take() {
            if !self.lease.as_ref().is_some_and(|lease| lease.completed) {
                cancel.cancel();
            }
        }
    }
}

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        if let Some(arc) = self.in_flight.take() {
            // `fetch_sub` 自然下溢到 0 是合法的 u8 —— 但若有代码 bug 让
            // 计数器减到 0 以下会静默 wrap,这里 saturating 防御。
            //
            // 新版 stable 起 `fetch_update` 被弃用(改名 `try_update`),
            // 但 `try_update` 不存在于 MSRV 1.85(实测 1.85.0 报 E0599),
            // 直接改名会破坏声明的 MSRV。保留旧名 + 定点 allow,三者
            // 兼顾:1.85 / 本地 stable / CI 最新 stable。stdlib 的弃用
            // 不等于移除(参照 `compare_and_swap`:1.50 弃用至今仍在),
            // MSRV 提升后可改名 `try_update` 并移除本属性。
            #[allow(deprecated)]
            let prev = arc.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_sub(1))
            });
            if let Ok(prev) = prev {
                debug_assert!(prev > 0, "in_flight underflow: counter already 0");
            }
        }
        // v1.4 Drop/C1:父级提前放弃(未 collect 或 collect 中途丢弃)
        // → 槽位标 Cancelled(仍在状态中心保留至过期)+ cancel 子令牌让
        // detached 子线程尽快收尾。已被 collect 路径 `take` 走的句柄为
        // `None`,跳过(终态已由 collect 标记)。
        if let Some(slot) = self.status_slot.take() {
            slot.finish(zhuye_protocol::SubagentRunStateMirror::Cancelled);
        }
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl SpawnedChild {
    /// 排空事件直至 `TurnComplete`(或 channel 关闭),并用
    /// `data_transfer.result_extractor` 提取最终回答。
    /// 围绕 [`Self::collect_result_with_usage`] 的薄封装,保留 M5/M6 的签名。
    pub async fn collect_result(self) -> Result<String, SubAgentError> {
        self.collect_result_with_usage().await.map(|r| r.text)
    }

    /// v0.2.4: 同 [`Self::collect_result`] 的 drain 流程,额外捕获 LLM 上报的
    /// token usage 与 elapsed 毫秒数,供 `DiscussionOrchestrator` 把 usage
    /// 注入出站 `DiscussionMessage`(`M9 已知限制 #3`)。
    ///
    /// usage 捕获优先级:
    /// 1. `TurnComplete.usage` —— 终结事件携带的最权威 usage
    /// 2. 最后一个 `TokenCount` 事件 —— 当 `TurnComplete` 没 emit(早终止 /
    ///    channel 关闭)的兜底
    ///
    /// 都不存在时 `token_usage = None`,调用方应当 fallback 到 `Default`。
    pub async fn collect_result_with_usage(self) -> Result<SpawnedResult, SubAgentError> {
        self.collect_result_with_progress(None).await
    }

    /// v1.4 C1:同 [`Self::collect_result_with_usage`],但把 drain 过程中
    /// 的中间事件(助手文本 / 工具开始 / 工具结束)回调给调用方 ——
    /// `CallSubAgentTool` 借此把它们包装为 `SubagentProgress` 事件转发。
    /// 逐字增量(AgentMessageDelta / ThinkingDelta)不回调,避免刷屏。
    pub async fn collect_result_with_progress(
        self,
        on_event: Option<&(dyn Fn(&zhuye_protocol::Event) + Send + Sync)>,
    ) -> Result<SpawnedResult, SubAgentError> {
        // `SpawnedChild` 实现了 `Drop`,Rust 不允许部分 move。我们用
        // `Option::take` 安全地移走 `in_flight` Arc,然后用 `ManuallyDrop`
        // + `ptr::read` 拆出剩余字段(handle / data_transfer / session_id)。
        // 这样:
        // 1. in_flight Arc 的所有权被显式接管,函数末尾 drop(fetch_sub)。
        // 2. ManuallyDrop 包裹下,`SpawnedChild::drop` 不会被自动调,避免
        //    双重 fetch_sub —— 因为 in_flight 已被 Option::take 走了,
        //    即使 Drop 真跑了,`Some` 检查会跳过。
        // v1.4 C1:状态槽 take 走,由下方 CleanupGuard 在任何返回路径
        // 统一处理终态标记。
        use std::mem::ManuallyDrop;
        let mut me = ManuallyDrop::new(self);
        // 安全:Option::take 把 Some 替换为 None,后续字段单独 read。
        let in_flight_arc = me.in_flight.take(); // Option<Arc<AtomicU8>> → None
        let status_slot = me.status_slot.take();
        let cancel = me.cancel.take();
        let lease = me.lease.take();
        let mut handle = unsafe { std::ptr::read(&me.handle) };
        let data_transfer = unsafe { std::ptr::read(&me.data_transfer) };
        let _session_id = unsafe { std::ptr::read(&me.session_id) };
        // v1.4 A1:终态清理 guard —— 无论 collect 走哪条返回路径
        // (extract 失败提前 `?` / 正常完成 / drain 中途 Err),都保证
        // in-flight 槽位释放 + 状态槽终态标记。此前 extract 失败的 `?`
        // 会跳过末尾的手动释放,造成槽位泄漏(正常完成路径的子代理已
        // 终态,再 cancel 是无害幂等)。
        // v1.4 C1:终态标记用的槽位克隆先建(drain 循环内只读;
        // status_slot 本体 move 进 CleanupGuard);text_buf 累积子代理
        // 文本增量,供 MessageStop 时合成完整 AgentMessage 回调。
        let cleanup_slot = status_slot.clone();
        let mut text_buf = String::new();
        let mut cleanup = CleanupGuard {
            in_flight: in_flight_arc,
            status_slot,
            cancel,
            lease,
        };
        let started_at = Instant::now();
        let mut events = Vec::new();
        // 跟踪当前见过最权威的 usage 来源。
        let mut usage_from_turn_complete: Option<TokenUsage> = None;
        let mut usage_from_token_count: Option<TokenUsage> = None;
        // 只有收到正常回合终态才能把提取到的文本当作成功结果。
        let mut completed = false;
        let mut continuable = false;
        // 最后一个错误事件的摘要 —— 失败时**带上根因**。
        //
        // 此前失败只报「no result extractable」:调用方(流水线 / 讨论编排)
        // 看到的是一句无信息量的话,真正的病因(上游 429 / 鉴权失败 /
        // 地区门)被吞掉了 —— 排查时只能去翻日志。
        let mut last_error: Option<String> = None;
        while let Some(ev) = handle.next().await {
            // v1.4 C1:进度回调(终态事件不转发,终态由返回值承载)。
            // v1.4 C1:进度回调。子代理文本走 AgentMessageDelta(core 的
            // 流式路径不发 AgentMessage,协议层也没有消息边界事件),这里
            // 累积增量,在「阶段边界」(子代理发起工具调用 / 回合终态)把
            // 累积文本合成一条完整 AgentMessage 回调 —— 保持「不逐字刷屏」
            // 的契约,同时保证父级能收到子代理的回答文本。
            if let Some(cb) = on_event {
                // 边界前冲刷:阶段切换(发起工具)或终态时,先交付已累积文本。
                let flush_text = matches!(
                    ev.msg,
                    zhuye_protocol::EventMsg::ToolCallBegin(_)
                        | zhuye_protocol::EventMsg::ToolCallEnd(_)
                        | zhuye_protocol::EventMsg::TurnComplete(_)
                        | zhuye_protocol::EventMsg::TurnAborted(_)
                        | zhuye_protocol::EventMsg::Error(_)
                        | zhuye_protocol::EventMsg::ShutdownComplete
                );
                if flush_text && !text_buf.is_empty() {
                    let synthetic = zhuye_protocol::Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        zhuye_protocol::EventMsg::AgentMessage(zhuye_protocol::AgentMessage {
                            text: std::mem::take(&mut text_buf),
                        }),
                    );
                    cb(&synthetic);
                }
                match &ev.msg {
                    zhuye_protocol::EventMsg::AgentMessageDelta(d) => {
                        text_buf.push_str(&d.delta);
                    }
                    // 修复原因/依据(L105):进度回调转发路径下收到 AgentMessageReset
                    // 时必须清空未冲刷的 text_buf,并转发 Reset 让父级感知。
                    zhuye_protocol::EventMsg::AgentMessageReset(_) => {
                        text_buf.clear();
                        cb(&ev);
                    }
                    // InteractionResolved 与提问/审批请求配对转发(同步 drain
                    // 路径与上方 async 进度回调同口径):子代理挂起交互了结
                    // 后,父会话侧才能按 request_id 清理本地挂起态。
                    zhuye_protocol::EventMsg::ToolCallBegin(_)
                    | zhuye_protocol::EventMsg::ToolCallEnd(_)
                    | zhuye_protocol::EventMsg::ApprovalRequest(_)
                    | zhuye_protocol::EventMsg::AskUserQuestion(_)
                    | zhuye_protocol::EventMsg::AskUserInput(_)
                    | zhuye_protocol::EventMsg::PermissionBubble(_)
                    | zhuye_protocol::EventMsg::InteractionResolved(_) => {
                        cb(&ev);
                    }
                    _ => {}
                }
            }
            match &ev.msg {
                zhuye_protocol::EventMsg::TurnComplete(tc) => {
                    usage_from_turn_complete = Some(tc.usage.clone());
                    completed = true;
                    continuable = tc.status == zhuye_protocol::TurnStatus::Success;
                }
                zhuye_protocol::EventMsg::Error(e) => {
                    last_error = Some(format!("{}: {}", e.code, e.message));
                }
                zhuye_protocol::EventMsg::StreamError(e) => {
                    last_error = Some(format!("{}: {}", e.code, e.message));
                }
                zhuye_protocol::EventMsg::TokenCount(tc) => {
                    usage_from_token_count = Some(TokenUsage {
                        input_tokens: tc.input_tokens,
                        output_tokens: tc.output_tokens,
                        cached_tokens: tc.cached_tokens,
                        cache_write_tokens: tc.cache_write_tokens,
                        total_tokens: tc.total_tokens,
                    });
                }
                zhuye_protocol::EventMsg::TurnAborted(a) => {
                    last_error = Some(match &a.reason {
                        zhuye_protocol::AbortReason::Error { code, message } => {
                            format!("{code}: {message}")
                        }
                        zhuye_protocol::AbortReason::UserInterrupt => "子代理被中断".into(),
                        zhuye_protocol::AbortReason::Shutdown => "子代理已关闭".into(),
                    });
                }
                zhuye_protocol::EventMsg::ShutdownComplete => {
                    last_error = Some("子代理已关闭".into());
                }
                _ => {}
            }
            let is_terminal = matches!(
                ev.msg,
                zhuye_protocol::EventMsg::TurnComplete(_)
                    | zhuye_protocol::EventMsg::TurnAborted(_)
                    | zhuye_protocol::EventMsg::ShutdownComplete
            );
            // 成功状态留到结果提取后再标记;中断原因中的错误属于失败。
            if let Some(slot) = cleanup_slot.as_ref() {
                match &ev.msg {
                    zhuye_protocol::EventMsg::TurnAborted(a) => {
                        let status =
                            if matches!(a.reason, zhuye_protocol::AbortReason::Error { .. }) {
                                zhuye_protocol::SubagentRunStateMirror::Failed
                            } else {
                                zhuye_protocol::SubagentRunStateMirror::Cancelled
                            };
                        slot.finish(status);
                    }
                    zhuye_protocol::EventMsg::ShutdownComplete => {
                        slot.finish(zhuye_protocol::SubagentRunStateMirror::Cancelled);
                    }
                    _ => {}
                }
            }
            events.push(ev);
            if is_terminal {
                break;
            }
        }
        // 流错误或断线后即使已有文本,也不能把部分结果当作成功返回。
        if !completed {
            if let Some(slot) = cleanup_slot.as_ref() {
                slot.finish(zhuye_protocol::SubagentRunStateMirror::Failed);
            }
            return Err(SubAgentError::SpawnFailed(match last_error {
                Some(error) => format!("子代理未正常完成: {error}"),
                None => "子代理在终态前断开".into(),
            }));
        }
        // 槽位释放由 `_cleanup` guard 统一负责(任何返回路径都 fetch_sub)。
        let text = crate::data_transfer::extract_result(&events, &data_transfer.result_extractor)
            .ok_or_else(|| {
            if let Some(slot) = cleanup_slot.as_ref() {
                slot.finish(zhuye_protocol::SubagentRunStateMirror::Failed);
            }
            SubAgentError::SpawnFailed(match last_error {
                Some(e) => format!("no result extractable (last error: {e})"),
                None => "no result extractable".into(),
            })
        })?;
        if let Some(slot) = cleanup_slot.as_ref() {
            slot.finish(zhuye_protocol::SubagentRunStateMirror::Completed);
        }
        if let Some(lease) = cleanup.lease.as_mut() {
            // 修复原因:预算或迭代耗尽的部分结果不能当作完整上下文续派。
            lease.completed = continuable;
        }
        let token_usage = usage_from_turn_complete.or(usage_from_token_count);
        // v1.4 A1:终态释放已交给 `_cleanup` guard(见函数开头),它在本
        // 函数任何路径返回时 drop,统一执行 fetch_sub + 注销 + cancel。
        Ok(SpawnedResult {
            text,
            token_usage,
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        })
    }
}

/// v0.2.4: 一次 subagent spawn 的完整结果。
///
/// `text` 是按 `data_transfer.result_extractor` 抽出的最终回答文本;
/// `token_usage` 是 LLM 上报的 token 用量(优先取 `TurnComplete.usage`,
/// 兜底取最后一个 `TokenCount` 事件);`elapsed_ms` 是 drain 流的总耗时。
#[derive(Debug, Clone)]
pub struct SpawnedResult {
    pub text: String,
    pub token_usage: Option<TokenUsage>,
    pub elapsed_ms: u64,
}

// 内部 helper 已移除 —— 子 agent 的 AgentConfig 在上面直接填充。

/// v1.x 功能 6:从父 `SkillsCatalog` 克隆一份独立 catalog,只包含 `allow`
/// 白名单内的 skill。新 catalog 的 `activated` / `always_on` 复用父级语义
/// (always_on 基础工具集不变;activated 留空,让子 agent 自行 LoadSkill)。
/// 避免共享 catalog 的白名单在并发 spawn 间互相污染。
fn clone_catalog_subset(
    parent: &zhuye_skills::SkillsCatalog,
    allow: &HashSet<String>,
) -> zhuye_skills::SkillsCatalog {
    use zhuye_skills::SkillsCatalog;
    let cloned = SkillsCatalog::new();
    for name in parent.names() {
        if allow.contains(&name) {
            if let Some(meta) = parent.get(&name) {
                cloned.insert(meta);
            }
        }
    }
    cloned
}

#[cfg(test)]
mod tests;
