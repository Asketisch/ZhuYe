//! Tool trait 及其伴随类型。
//!
//! `ToolError` 与 `ToolOutput` 定义在 `protocol`,目的是打破
//! `tools` ↔ `hooks` 之间的循环依赖。`Tool` trait
//! 与内建工具的实现保留在本 crate。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;

use zhuye_protocol::{PermissionMode, RiskLevel, ThreadId, TurnId};

use crate::approval::ApprovalGate;
use crate::checkpoint::worktree::SessionWorktreeState;

pub use zhuye_protocol::ToolError;
pub use zhuye_protocol::ToolOutput;

/// 工具队列默认单次执行超时上限（未设置自定义上限且工具未另行声明时生效）。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// 工具参数提取出的权限资源标识，用于在规则引擎中区分路径规范化与纯字面量匹配。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionTarget<'a> {
    /// 文件系统路径参数（解析时会展开逻辑路径、物理路径与工作区符号链接别名）。
    Path(&'a str),
    /// 非路径类字面量资源（如 URL），直接按原字符串参与规则匹配。
    Literal(&'a str),
}

/// 模型可调用的一项能力。无状态(状态在 `ToolRegistry` 里)。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 稳定的工具名(如 `"bash"`)。
    fn name(&self) -> &str;

    /// 人 / 模型可读的描述,会发给模型。
    fn description(&self) -> &str;

    /// 描述入参的 JSON Schema。
    fn parameters_schema(&self) -> serde_json::Value;

    /// 该工具是否声明为无需激活 skill 即可始终向模型暴露 schema（例如核心基础工具或模式控制面工具）。
    fn always_visible(&self) -> bool {
        false
    }

    /// 该工具是否声明为按需延迟加载（开启 `tool_defer` 后先进入目录公告、由 `tool_search` 或 `deferred_call` 激活）。
    fn is_deferred(&self) -> bool {
        false
    }

    /// 若该工具的多次调用(以及与其他 concurrency-safe 工具)能安全并行
    /// 执行则返回 `true`。只读工具返回 `true`;有副作用的工具(文件变更、
    /// 网络、执行命令)返回 `false`。
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    /// 是否明确保证本次工具的所有调用均无外部副作用。
    /// 未知或可写工具必须保守返回 false;并发安全不代表只读。
    fn is_read_only(&self) -> bool {
        false
    }

    /// 本次调用可读取的父会话历史条数。`None` 表示需要完整历史,
    /// 默认 0 跳过无谓父历史快照克隆与 JSON 序列化;仅显式覆写本方法的工具才会按需接收。
    fn parent_context_limit(&self, _args: &serde_json::Value) -> Option<usize> {
        Some(0)
    }

    /// 调用该工具所需的权限。默认 `Auto` —— 不弹审批直接执行。有副作用
    /// 的工具(`bash`、`write`、`edit`)应当重写为 `Prompt`,使
    /// `ToolExecutionQueue` 走 M6 的 `ApprovalGate` 审批流程。
    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    /// Per-action 权限路由(v1.0.0-rc1+):多 action 单 tool(如 `ast`
    /// / `lsp`)用这个方法按具体 action 决定 `Auto` vs `Prompt`,避免
    /// 整体 tool 走 Prompt 阻塞 LLM 试探(`lsp` 的 read action 应该 Auto,
    /// `ast` 的 `search` 应该 Auto,但 `ast` 的 `replace` 应该 Prompt)。
    ///
    /// 默认 fallback 到 [`required_permission`](Self::required_permission)
    /// —— 单 action 工具不需要覆盖这个方法。
    fn action_permission(&self, _args: &serde_json::Value) -> PermissionMode {
        self.required_permission()
    }

    /// 结合当前会话 [`PermissionMode`] 的按动作权限路由。默认回落到 [`action_permission`](Self::action_permission)；
    /// 若具体工具在特定模式下有合法例外（如 `bash` 在 `Plan` 模式下对只读命令免二次审批），
    /// 应由该工具自身实现，不在执行队列中按工具名硬编码特判。
    fn action_permission_in_mode(
        &self,
        _mode: PermissionMode,
        args: &serde_json::Value,
    ) -> PermissionMode {
        self.action_permission(args)
    }

    /// 该工具输出在上下文微压缩（microcompact）阶段的保留策略。默认可被安全裁剪。
    fn compaction_policy(&self) -> CompactionPolicy {
        CompactionPolicy::Truncatable
    }

    /// 评估本次调用的审批风险等级（默认 `Medium`）。队列与 `ApprovalGate` 据此执行
    /// 高危强制显式审批及会话白名单放行策略，`RiskLevel::High` 适用于任意工具。
    fn risk_level(&self, _args: &serde_json::Value) -> RiskLevel {
        RiskLevel::Medium
    }

    /// 提取供权限规则引擎匹配 `"<tool>(<cmd>)"` 规则的命令文本（默认 `None`）。
    fn permission_command<'a>(&self, _args: &'a serde_json::Value) -> Option<&'a str> {
        None
    }

    /// 提取供权限规则引擎匹配的资源目标；默认兼容提取常用 `path` / `file_path` / `url` 字段。
    fn permission_target<'a>(&self, args: &'a serde_json::Value) -> Option<PermissionTarget<'a>> {
        ["path", "file_path"]
            .iter()
            .find_map(|key| args.get(key).and_then(serde_json::Value::as_str))
            .map(PermissionTarget::Path)
            .or_else(|| {
                args.get("url")
                    .and_then(serde_json::Value::as_str)
                    .map(PermissionTarget::Literal)
            })
    }

    /// 工具单次执行的超时建议（在 `PreToolUse` / 参数修复后按最终参数评估）。
    ///
    /// 返回 `None` 时沿用队列默认超时（120s）；当调用方使用默认 `ctx.timeout`（或 0）
    /// 时采用本上限，而调用方显式指定更短阈值（如单测或流水线限制）仍严格优先。
    fn execution_timeout(&self, _args: &serde_json::Value) -> Option<Duration> {
        None
    }

    /// 执行该工具。`elapsed_ms` 由 queue 在返回的 `ToolOutput` 上填入
    /// (M2+);M1 工具返回 0。
    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError>;
}

/// 已通过执行前授权校验并规范化的可写路径凭证（内部字段私有，外部不可伪造）。
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreauthorizedWrite {
    pub(crate) raw_path: String,
    pub(crate) resolved_path: PathBuf,
}

/// 每次工具调用都会收到的上下文。
///
/// `ToolContext` **不**携带 `HookEngine` —— 引擎由 `ToolExecutionQueue`
/// 自己持有。需要感知 hook 状态的工具请读 `ToolContext::metadata`
/// (queue 在 `execute` 之前会把 `InjectMessage` 形式的提醒塞到该字段)。
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// 工作区根路径 —— 与 `AgentConfig.workspace` 共享同一把 `RwLock`,
    /// `EnterWorktreeTool` 可在会话内热切换。
    pub workspace: Arc<RwLock<PathBuf>>,
    /// 当前 worktree 会话状态;`None` 表示在主 workspace。
    pub worktree: Arc<RwLock<Option<SessionWorktreeState>>>,
    pub cancel: CancellationToken,
    pub timeout: Duration,
    pub call_id: String,
    /// 稳定的 session id(M3+)。
    pub session_id: ThreadId,
    /// 单 turn id(M3+)。
    pub turn_id: TurnId,
    /// 注入的环境变量(M3+;供 subagent 使用)。
    pub env: HashMap<String, String>,
    /// 本次调用生效的权限模式(M3+;可被 `HookDecision::PermissionOverride` 改写)。
    pub permission_mode: PermissionMode,
    /// 单次调用的临时元数据(M3+;hook 注入的 reminder 会塞到 `system_reminder` 键下)。
    pub metadata: serde_json::Value,
    /// v1.0.0-rc1+:可选的 approval gate 句柄,由 `ToolExecutionQueue`
    /// 在 `execute_single` 入口注入 `Some(Arc<ApprovalGate>)`,工具内
    /// 可以走 `gate.ask_tool(name, args, ...)` 主动触发 prompt-permission
    /// modal(典型场景:per-action 权限决策 —— 同 tool 不同 action 走不同
    /// approval 路径)。`None` 意味着 headless 模式(无 TUI),不主动 prompt。
    pub approval: Option<Arc<ApprovalGate>>,
    /// v1.2 P1-12:会话级累计 token 用量(跨 turn 累加)。与 `AgentConfig`
    /// / `NodeContext` 共享同一把 `Arc<RwLock<TokenUsage>>`。`model_call`
    /// 每次调用后累加;`get_context_remaining` 工具读它算剩余预算。
    /// `Arc::new(RwLock::new(TokenUsage::default()))` 默认值让无引擎上下文
    /// 的测试 / 单次调用也能工作(读到全零)。
    pub session_usage: Arc<RwLock<zhuye_protocol::TokenUsage>>,
    /// v1.2 P1-12:会话 token 预算硬上限(共享句柄)。`get_context_remaining`
    /// 用它报告预算剩余。`None` = 无预算上限。
    pub token_budget: Arc<RwLock<Option<u64>>>,
    /// v1.2 P1-12:当前 model 的上下文窗口大小(token),引擎在
    /// `SessionConfigured` 时用 `zhuye_llm::context_window_for` 算出后
    /// 写入(共享句柄,热重载切 model 后刷新)。`get_context_remaining`
    /// 用它做「已用 / 总量」的分母。`None` = 未知 model。
    pub context_window_size: Arc<RwLock<Option<u32>>>,
    /// 最近一次 LLM 请求的当前上下文大小(`input_tokens`);由引擎在
    /// `model_call` 成功后实时刷新,`get_context_remaining` 据此计算单轮
    /// 上下文窗口剩余而非误减多轮累计总量。
    pub last_context_tokens: Arc<RwLock<Option<u32>>>,
    /// v1.4 A3:工具输出流式增量回调。`None`(默认)= 工具不上报增量
    /// (零开销,所有既有工具行为不变);`Some` 时长时间运行的工具
    /// (bash 等)在执行期间逐段上报输出,由 `ToolExecutionQueue` 转发为
    /// `EventMsg::ToolCallOutputDelta`。回调参数:`(is_stderr, delta)`。
    pub progress: Option<ProgressSink>,
    /// v1.4 C1:工具事件转发器(subagent 编排用)。`None`(默认)= 无
    /// 转发(零开销);`Some` 时由 `tool_exec` 注入,`CallSubAgentTool`
    /// 把子代理中间事件包装为 `SubagentProgress` 事件经它发出。
    pub event_forwarder: Option<Arc<ToolEventForwarder>>,
    /// v1.5 R1:OS 沙箱覆盖(`ThreadSettingsOverrides.sandbox_policy` 每
    /// turn 下发)。`None` = 跟随 env(`OsSandbox::from_env`,默认);
    /// `Some(true)` = 强制启用 OS 沙箱;`Some(false)` = 本 turn 关闭 OS
    /// 层(路径沙箱仍由各文件工具自身的 workspace 校验承担)。
    pub os_sandbox: Option<bool>,
    /// v1.x:`[sandbox].writable_dirs` 透传(workspace 之外额外可写目录)。
    /// 空 = 用 `OsSandbox` 自带的 env 派生(`ZHUYE_SANDBOX_WRITABLE`)。
    pub os_sandbox_writable: Vec<PathBuf>,
    /// v1.x:`[sandbox].allow_network` 透传。`None` = 不覆盖
    /// `OsSandbox` 默认(false = 禁出站)。
    pub os_sandbox_network: Option<bool>,
    /// `[sandbox].network_allowlist` 出站域名白名单透传（进程内网络工具强制拦截）。
    pub os_sandbox_network_allowlist: Vec<String>,
    /// `[sandbox].strict_network` 严格模式透传。
    pub os_sandbox_strict_network: bool,
    /// 可选会话审计日志句柄（记录编辑参数批准等关键决策）。
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
    /// 会话级 `.git` 归属快照(见 `zhuye_sandbox::GitProtectionSnapshot`)。
    /// 会话内 agent `git init` 的空仓库全程可写,用户已有仓库只读;
    /// `None` = 无会话上下文,`.git` 恒受保护(历史口径)。
    pub git_protection: Option<zhuye_sandbox::GitProtectionSnapshot>,
    /// 本轮是否显式放行工作区及可写根内的 `.git` 写入（例如
    /// `ApprovalPolicy::FullAccess` 回合或 `[sandbox].protect_git = false`）。
    /// `None` 等价于 `false`（走默认 `.git` 只读保护与 `git_protection` 快照）。
    pub allow_git_write: Option<bool>,
    /// 本回合有效的审批策略（`ThreadSettingsOverrides.approval_policy`），
    /// 供 `call_<role>` 等工具下传子代理以保持父子权限策略一致。
    pub approval_policy: Option<zhuye_protocol::ApprovalPolicy>,
    /// 本回合有效的沙箱策略（`ThreadSettingsOverrides.sandbox_policy`），
    /// 供 `call_<role>` 下传子代理精确保留 `FullAccess` / `WorkspaceOnly` / `OsSandbox`。
    pub sandbox_policy: Option<zhuye_protocol::SandboxPolicy>,
    /// v1.9 S2:本次调用命令文本的来源(authorship)。`None` = 默认
    /// `ModelAuthored`(harness 里 bash 工具的命令几乎都是模型产出)。
    /// 不可信来源经 `zhuye_sandbox::UntrustedGate` 强制沙箱 —— 全局
    /// 沙箱关闭开关对其无效。宿主如果代用户执行亲笔命令(如 GUI 终端),
    /// 显式传 `Some(UserAuthored)`。
    pub command_origin: Option<zhuye_sandbox::CommandOrigin>,
    /// v1.9 C1/C2:循环失控守卫(会话级共享)。`None`(默认)= 不检测;
    /// `Some` 时 `ToolExecutionQueue::execute_single` 在每次工具执行前
    /// 记账并裁决:软档 advisory 前插提醒文本,硬档(重复+无进展)直接
    /// 阻断返回错误。执行后由 queue 登记输出指纹作进度证据。
    pub loop_guard: Option<Arc<std::sync::Mutex<crate::guards::loop_guard::LoopGuard>>>,
    /// v1.5 R2:后台任务生成器(宿主实现)。`None`(默认)= 工具不支持
    /// 后台执行;`Some` 时 bash 的 `run_in_background` 参数可用。
    pub background: Option<Arc<dyn TaskSpawner>>,
    /// v1.5 E2:人工输入持久化存储。`None`(默认)= `request_human_input`
    /// 维持旧行为(仅 TUI gate 等待);`Some` 时支持挂起文件 + 外部进程
    /// 应答文件(跨进程/跨重启闭环)。
    pub human_input: Option<Arc<crate::interaction::human_input::HumanInputStore>>,
    /// 父会话历史快照,由 `tool_exec` 注入并按工具声明分别限制。
    /// 元素是 llm 层 `ChatMessage` 的 JSON 形态,避免反向依赖。
    pub parent_tail_json: Arc<Vec<serde_json::Value>>,
    /// 在飞异步子代理登记表。`None`(默认)= 本线程不支持异步子代理
    /// 派发(纯库用法 / 测试),`call_<role>` 的 `mode="async"` 会降级为
    /// 同步派发而非报错。
    ///
    /// `Some` 时由引擎在 `AgentThread::new` 注入 —— 它是**每线程一份**
    /// (基座 context 按 `AgentConfig` 构造),因此嵌套场景天然隔离:
    /// 子代理线程用自己的表,孙代理的完成不会误唤醒父回合。
    pub pending_subagents:
        Option<Arc<crate::interaction::pending_subagent::PendingSubagentRegistry>>,
    /// 本线程是否处于子代理作用域(subagent / discussion worker / task worker
    /// 等被父会话派生的线程)。写类工具用它收紧越界写语义:子代理的文件
    /// 系统沙箱是硬边界 —— 父级的权限放行只扩大审批面,不扩大子代理沙箱,
    /// 越界写保持 `PathEscape` 硬拒、不走强制审批(强制询问会被父级权限
    /// 规则短路直通,给子代理留下逃逸向量)。`false`(默认)= 主线程。
    pub subagent_scope: bool,
    /// 执行前由 `ToolAuthorizer` 预先完成规范化路径与越界写授权后的句柄。
    #[doc(hidden)]
    pub preauthorized_write: Option<PreauthorizedWrite>,
    /// 标记是否已通过 `ToolAuthorizer` 完成前置审批门仲裁，防止 `rewind` 等自带
    /// 审批逻辑的复合工具在经队列调度时向用户重复弹窗两次。
    #[doc(hidden)]
    pub preauthorized_by_authorizer: bool,
    /// 按线程隔离的工具结果溢出定位注册表（供 `spill-locator` 等插件安全读取超长输出）。
    pub spill_registry: Option<Arc<crate::guards::result_budget::SpillRegistry>>,
    /// 已通过 `tool_search` 激活的延迟工具名列表（由 `AgentConfig` 共享，在 `PreLoop` 稳定追加到 tools 列表）。
    pub activated_deferred_tools: Option<Arc<RwLock<Vec<String>>>>,
}

/// v1.4 C1:工具 → 引擎事件通道的转发器。`tool_exec` 在每批执行前构造
/// (持有 sub_id、event_tx 与父历史尾部快照),`execute_single` 注入每个
/// 调用的 `ToolContext`;工具用它发出自定义协议事件(子代理进度等)。
/// `try_send` 满则丢帧 —— 事件是观测性增益,不阻塞工具执行。
#[derive(Clone)]
pub struct ToolEventForwarder {
    /// 事件归属的 submission id(`Event.id`)。
    pub sub_id: String,
    tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
    /// 父会话历史尾部快照(`state.messages` 最近若干条的 JSON 形态)。
    /// 每批构造时冻结一次,队列按工具声明裁剪后注入每次调用。
    pub parent_tail_json: Arc<Vec<serde_json::Value>>,
    /// v1.5 R1:本批执行生效的 OS 沙箱覆盖(每 turn 可变)。
    pub os_sandbox: Option<bool>,
    /// 本批执行是否放行工作区内的 `.git` 写入（每 turn 可变）。
    pub allow_git_write: Option<bool>,
    /// 本批所属回合的有效审批策略（`ThreadSettingsOverrides.approval_policy`）。
    pub approval_policy: Option<zhuye_protocol::ApprovalPolicy>,
    /// 本批所属回合的有效沙箱策略（`ThreadSettingsOverrides.sandbox_policy`）。
    pub sandbox_policy: Option<zhuye_protocol::SandboxPolicy>,
    /// 本批所属回合的取消令牌;为空时沿用队列的基础上下文。
    pub turn_cancel: Option<CancellationToken>,
    /// 本批回合与会话标识;未设置时保留基础上下文。
    pub turn_id: Option<TurnId>,
    /// 本批所属会话标识。
    pub session_id: Option<ThreadId>,
    /// 当前回合的可选记录器。
    pub recorder: Option<Arc<dyn zhuye_protocol::RolloutRecorder>>,
    /// 是否要求有副作用工具在执行前可靠记录。
    pub strict_tool_journal: bool,
}

impl std::fmt::Debug for ToolEventForwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolEventForwarder")
            .field("sub_id", &self.sub_id)
            .finish_non_exhaustive()
    }
}

impl ToolEventForwarder {
    pub fn new(
        sub_id: impl Into<String>,
        tx: tokio::sync::mpsc::Sender<zhuye_protocol::Event>,
        parent_tail_json: Vec<serde_json::Value>,
    ) -> Self {
        Self {
            sub_id: sub_id.into(),
            tx,
            parent_tail_json: Arc::new(parent_tail_json),
            os_sandbox: None,
            allow_git_write: None,
            approval_policy: None,
            sandbox_policy: None,
            turn_cancel: None,
            turn_id: None,
            session_id: None,
            recorder: None,
            strict_tool_journal: false,
        }
    }

    /// 发出一条协议事件(非阻塞;通道满则丢弃)。
    pub fn forward(&self, msg: zhuye_protocol::EventMsg) {
        let _ = self
            .tx
            .try_send(zhuye_protocol::Event::new(self.sub_id.clone(), msg));
    }

    /// 底层通道句柄(输出增量等 `EVENT_ID_NONE` 事件直发用)。
    pub fn raw_sender(&self) -> tokio::sync::mpsc::Sender<zhuye_protocol::Event> {
        self.tx.clone()
    }
}

/// v1.4 A3:进度回调句柄。newtype 包裹 `Arc<dyn Fn>` —— 让
/// `ToolContext` 的 `Debug` / `Clone` derive 保持可用(裸 trait 对象
/// 两者都不可派生)。
#[derive(Clone)]
pub struct ProgressSink(pub Arc<dyn ToolProgressFn>);

/// 进度回调的函数对象形态:`(is_stderr, delta) -> ()`。
/// 单独定义 trait alias 形态,避免 clippy type_complexity。
pub trait ToolProgressFn: Fn(bool, &str) + Send + Sync {}
impl<T: Fn(bool, &str) + Send + Sync> ToolProgressFn for T {}

impl std::fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProgressSink(..)")
    }
}

impl ProgressSink {
    /// 构造一个进度回调句柄(便捷:`Arc<dyn Fn>` 自动满足 `ToolProgressFn`)。
    pub fn new(f: impl Fn(bool, &str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// 上报一段增量。`is_stderr` 区分标准错误流;`delta` 为原始分片。
    pub fn emit(&self, is_stderr: bool, delta: &str) {
        (self.0)(is_stderr, delta);
    }
}

/// v1.5 R2:后台任务信息快照(状态查询工具渲染用)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackgroundTaskInfo {
    pub id: String,
    /// 任务命令或负载摘要。
    pub command: String,
    /// pending / running / completed / failed / killed
    pub status: String,
    /// 进程退出码（尚未退出或被中断时可能为 `None`）。
    pub exit_code: Option<i32>,
    /// 自启动起累计耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 完成时的输出(截断后);未完成为 `None`。
    pub result: Option<String>,
}

/// 后台阻塞等待返回的单条任务快照。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackgroundWaitEntry {
    pub id: String,
    pub command: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub result: Option<String>,
}

/// `TaskSpawner::wait_background` 的等待结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackgroundWaitReport {
    pub timed_out: bool,
    pub cancelled: bool,
    pub finished: Vec<BackgroundWaitEntry>,
    pub still_running: Vec<BackgroundTaskInfo>,
}

/// 插件层（`BackgroundWatchPlugin`）与核心循环（`submission_loop`）共享的原子策略句柄。
#[derive(Debug)]
pub struct BackgroundWatchPolicy {
    auto_wake_on_finish: AtomicBool,
    include_failed: AtomicBool,
    default_wait_timeout_ms: AtomicU64,
}

impl Default for BackgroundWatchPolicy {
    fn default() -> Self {
        Self {
            auto_wake_on_finish: AtomicBool::new(false),
            include_failed: AtomicBool::new(true),
            default_wait_timeout_ms: AtomicU64::new(120_000),
        }
    }
}

impl BackgroundWatchPolicy {
    /// 从插件配置应用监听策略开关。
    pub fn apply(&self, auto_wake: bool, include_failed: bool, default_wait_timeout_ms: u64) {
        self.auto_wake_on_finish.store(auto_wake, Ordering::Release);
        self.include_failed.store(include_failed, Ordering::Release);
        self.default_wait_timeout_ms.store(
            default_wait_timeout_ms.clamp(1_000, 600_000),
            Ordering::Release,
        );
    }

    /// 插件卸载时复位自动唤醒开关，保持最小内核零额外唤醒开销。
    pub fn reset(&self) {
        self.auto_wake_on_finish.store(false, Ordering::Release);
    }

    pub fn auto_wake_on_finish(&self) -> bool {
        self.auto_wake_on_finish.load(Ordering::Acquire)
    }

    pub fn include_failed(&self) -> bool {
        self.include_failed.load(Ordering::Acquire)
    }

    pub fn default_wait_timeout_ms(&self) -> u64 {
        self.default_wait_timeout_ms.load(Ordering::Acquire)
    }
}

/// 后台 bash 的沙箱上下文 —— 前台 BashTool 消费的同源配置切片。
///
/// 此前 `spawn_bash` 只拿到 `os_sandbox` 布尔,可写目录与网络开关
/// 传不进来:后台 bash 恒为「env 派生目录 + 禁网」,与前台不一致。
#[derive(Debug, Clone, Default)]
pub struct BackgroundBashSandbox {
    /// 每 turn 的 OS 沙箱覆盖(`ToolContext.os_sandbox`)。
    pub os_sandbox: Option<bool>,
    /// 额外可写目录(`[sandbox].writable_dirs` + 工作区附加目录)。
    pub writable_dirs: Vec<PathBuf>,
    /// 出站网络开关(`[sandbox].allow_network`);`None` = 跟随 env。
    pub network: Option<bool>,
    /// 出站域名白名单(`[sandbox].network_allowlist`),与前台 bash 同源。
    pub network_allowlist: Vec<String>,
    /// 是否在子进程沙箱无法内核级强制域名白名单时 fail-closed,与前台 bash 同源。
    pub strict_network: bool,
    /// 会话级 `.git` 归属快照(`ToolContext.git_protection`),与前台
    /// bash 同源 —— 后台任务同样要能 commit agent 自建的仓库。
    pub git_protection: Option<zhuye_sandbox::GitProtectionSnapshot>,
    /// 是否显式放行 `.git` 写入（与前台 bash 同源）。
    pub allow_git_write: Option<bool>,
    /// 显式完全访问放行（`ApprovalPolicy::FullAccess` + `SandboxPolicy::FullAccess`），
    /// 允许保留 SSH/凭据环境用于 `git push` 等需本机认证的命令。
    pub full_access_bare: bool,
    /// 命令来源（`ToolContext.command_origin`），用于 `UntrustedGate` 不可信来源强制沙箱闸门。
    pub command_origin: Option<zhuye_sandbox::CommandOrigin>,
}

impl BackgroundBashSandbox {
    /// 从工具上下文切出后台 bash 所需的沙箱配置。
    pub fn from_context(ctx: &ToolContext) -> Self {
        Self {
            os_sandbox: ctx.os_sandbox,
            writable_dirs: ctx.os_sandbox_writable.clone(),
            network: ctx.os_sandbox_network,
            network_allowlist: ctx.os_sandbox_network_allowlist.clone(),
            strict_network: ctx.os_sandbox_strict_network,
            git_protection: ctx.git_protection.clone(),
            allow_git_write: ctx.allow_git_write,
            full_access_bare: ctx.is_explicit_full_access_bare(),
            command_origin: ctx.command_origin,
        }
    }

    /// 统一装配并校验前后台 bash 的 OS 沙箱策略（单一事实源）：
    /// 1. 应用上下文覆盖与 env 基线；
    /// 2. 非显式 `FullAccess` 时经过 `UntrustedGate`（防全局关闭绕过沙箱）；
    /// 3. 执行 `enforce_or_fail` 与 `enforce_protected_paths` fail-closed 检查。
    pub fn prepare_os_sandbox(
        &self,
        workspace: &std::path::Path,
    ) -> Result<zhuye_sandbox::OsSandbox, ToolError> {
        let mut sandbox = match self.os_sandbox {
            Some(on) => zhuye_sandbox::OsSandbox::with_enabled(on),
            None => zhuye_sandbox::OsSandbox::from_env(),
        };
        if !self.writable_dirs.is_empty() {
            sandbox.writable_dirs = self.writable_dirs.clone();
        }
        if let Some(net) = self.network {
            sandbox.allow_network = net;
        }
        sandbox.network_allowlist = self.network_allowlist.clone();
        sandbox.strict_network = self.strict_network;
        sandbox.git_snapshot = self.git_protection.clone();
        sandbox.allow_git_write = self.allow_git_write.unwrap_or(false);

        if self.full_access_bare {
            tracing::debug!(
                "explicit FullAccess + SandboxPolicy::FullAccess: running without OS sandbox"
            );
            sandbox.enabled = false;
            sandbox.strict = false;
            sandbox.strict_paths = false;
        } else {
            // 修复原因/依据：此前后台 bash 未经过 UntrustedGate 与 enforce_protected_paths，
            // 全局关闭沙箱或开启 strict_paths 时可借 run_in_background 走更弱隔离路径。
            let origin = self
                .command_origin
                .unwrap_or(zhuye_sandbox::CommandOrigin::ModelAuthored);
            let gate = zhuye_sandbox::UntrustedGate::from_env();
            match gate.decide(origin) {
                zhuye_sandbox::GateDecision::ForceSandbox => {
                    if !sandbox.is_active() {
                        tracing::warn!(
                            origin = ?origin,
                            "untrusted gate: forcing sandbox despite global off-switch"
                        );
                        let mut forced = zhuye_sandbox::OsSandbox::enabled(std::mem::take(
                            &mut sandbox.writable_dirs,
                        ));
                        forced.allow_network = sandbox.allow_network;
                        forced.network_allowlist = std::mem::take(&mut sandbox.network_allowlist);
                        forced.strict_network = sandbox.strict_network;
                        forced.protected_paths = std::mem::take(&mut sandbox.protected_paths);
                        forced.strict_paths = sandbox.strict_paths;
                        forced.git_snapshot = sandbox.git_snapshot.clone();
                        forced.allow_git_write = sandbox.allow_git_write;
                        sandbox = forced;
                    }
                    // 即使沙箱原本已启用，初始化失败也不能降级为裸执行。
                    sandbox.strict = true;
                }
                zhuye_sandbox::GateDecision::Reject { reason } => {
                    tracing::warn!(origin = ?origin, "untrusted gate: rejecting bare exec");
                    return Err(ToolError::SandboxUnavailable { reason });
                }
                zhuye_sandbox::GateDecision::BareByOverride => {
                    tracing::warn!(
                        origin = ?origin,
                        "untrusted gate: ZHUYE_UNTRUSTED_ALLOW_BARE=1 explicit override, running bare"
                    );
                }
                _ => {}
            }
        }
        if let Err(reason) = sandbox.enforce_or_fail() {
            tracing::warn!(error = %reason, "sandbox fail-closed; refusing bare exec");
            return Err(ToolError::SandboxUnavailable { reason });
        }
        if let Err(reason) = sandbox.enforce_protected_paths(workspace) {
            tracing::warn!(error = %reason, "sandbox protected-path fail-closed; refusing bare exec");
            return Err(ToolError::SandboxUnavailable { reason });
        }
        Ok(sandbox)
    }
}

/// v1.5 R2:后台任务生成器 —— 由宿主(core)实现,工具侧只发请求。
/// 实现方负责:进程生命周期、输出捕获(限量)、结果投递(turn 边界
/// 注入 / 状态查询)。会话级取消令牌由实现方持有(后台任务存活期
/// 跨越单个 turn,不跟随工具调用的取消令牌)。
pub trait TaskSpawner: Send + Sync + std::fmt::Debug {
    /// 后台执行一条 shell 命令,立即返回任务 id。
    ///
    /// `sandbox` 为每 turn 的 OS 沙箱覆盖与配置切片
    /// (`BackgroundBashSandbox::from_context`)。实现方必须与前台
    /// BashTool 同等对待 —— 沙箱启用且严格时 fail-closed,可写目录与
    /// 网络与前台同源,否则后台路径会成为绕过 OS 沙箱的逃逸口
    /// (review 修复)。
    fn spawn_bash(
        &self,
        cmd: &str,
        cwd: &std::path::Path,
        sandbox: &BackgroundBashSandbox,
    ) -> Result<String, ToolError>;

    /// 全部任务快照。
    fn snapshot(&self) -> Vec<BackgroundTaskInfo>;

    /// 事件驱动阻塞等待后台任务进入终态（零轮询；超时不终止任务）。
    fn wait_background<'a>(
        &'a self,
        _task_id: Option<&'a str>,
        _wait_all: bool,
        _timeout_ms: u64,
        _cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<BackgroundWaitReport, ToolError>> + Send + 'a>> {
        Box::pin(async {
            Err(ToolError::Execution(
                "background_wait is not supported by this TaskSpawner".into(),
            ))
        })
    }

    /// 主动终止指定后台任务（设置不再触发自动唤醒），返回是否命中活跃任务。
    fn kill_background<'a>(
        &'a self,
        _task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ToolError>> + Send + 'a>> {
        Box::pin(async { Ok(false) })
    }
}

impl ToolContext {
    /// 从路径构造 `ToolContext`(测试 / 单次调用用)。
    pub fn for_workspace(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: Arc::new(RwLock::new(workspace.into())),
            ..Default::default()
        }
    }

    /// 与 `AgentConfig` 共享 workspace / worktree 句柄(bootstrap 用)。
    pub fn with_shared(
        workspace: Arc<RwLock<PathBuf>>,
        worktree: Arc<RwLock<Option<SessionWorktreeState>>>,
    ) -> Self {
        Self {
            workspace,
            worktree,
            ..Default::default()
        }
    }

    /// 当前 workspace 快照。
    pub fn workspace_path(&self) -> PathBuf {
        self.workspace.read().clone()
    }

    /// 热切换 workspace(与 `AgentConfig::set_workspace` 写同一把锁)。
    pub fn set_workspace(&self, path: PathBuf) {
        *self.workspace.write() = path;
    }

    /// 读取 worktree 会话状态快照。
    pub fn worktree_state(&self) -> Option<SessionWorktreeState> {
        self.worktree.read().clone()
    }

    /// 写入 worktree 会话状态。
    pub fn set_worktree_state(&self, state: Option<SessionWorktreeState>) {
        *self.worktree.write() = state;
    }

    /// 仅当请求层明确以 `ApprovalPolicy::FullAccess` + `SandboxPolicy::FullAccess`
    /// （`os_sandbox == Some(false)`）且未开启 `.git` 强制只读保护（`allow_git_write != Some(false)`）、
    /// 非子代理作用域（`!subagent_scope`）时，允许跳过 `UntrustedGate` 并透传 SSH/Git 认证环境。
    ///
    /// 修复原因/依据：防止 `[sandbox].protect_git = true` 或受限子代理借助协议下发的
    /// `SandboxPolicy::FullAccess` 绕开 OS 沙箱只读边界。
    pub fn is_explicit_full_access_bare(&self) -> bool {
        self.os_sandbox == Some(false)
            && self.sandbox_policy == Some(zhuye_protocol::SandboxPolicy::FullAccess)
            && self.approval_policy == Some(zhuye_protocol::ApprovalPolicy::FullAccess)
            && self.allow_git_write != Some(false)
            && !self.subagent_scope
    }
}

impl Default for ToolContext {
    fn default() -> Self {
        Self {
            workspace: Arc::new(RwLock::new(PathBuf::new())),
            worktree: Arc::new(RwLock::new(None)),
            cancel: CancellationToken::new(),
            timeout: DEFAULT_TOOL_TIMEOUT,
            call_id: String::new(),
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            env: HashMap::new(),
            permission_mode: PermissionMode::Auto,
            metadata: serde_json::json!({}),
            approval: None,
            session_usage: Arc::new(RwLock::new(zhuye_protocol::TokenUsage::default())),
            token_budget: Arc::new(RwLock::new(None)),
            context_window_size: Arc::new(RwLock::new(None)),
            last_context_tokens: Arc::new(RwLock::new(None)),
            progress: None,
            event_forwarder: None,
            os_sandbox: None,
            background: None,
            human_input: None,
            parent_tail_json: Arc::new(Vec::new()),
            os_sandbox_writable: Vec::new(),
            os_sandbox_network: None,
            os_sandbox_network_allowlist: Vec::new(),
            os_sandbox_strict_network: false,
            audit_log: None,
            git_protection: None,
            allow_git_write: None,
            approval_policy: None,
            sandbox_policy: None,
            command_origin: None,
            loop_guard: None,
            pending_subagents: None,
            subagent_scope: false,
            preauthorized_write: None,
            preauthorized_by_authorizer: false,
            spill_registry: None,
            activated_deferred_tools: None,
        }
    }
}

/// 工具输出在上下文微压缩（microcompact）阶段的保留策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionPolicy {
    /// 结果绝不裁剪或替换（如写回执、任务状态变更信号）。
    Preserve,
    /// 超出窗口后允许替换为占位符或外置存储引用（默认）。
    #[default]
    Truncatable,
    /// 高密度只读输出：允许摘要或紧凑外置。
    CompactSummary,
}

/// 嵌套工具执行器抽象：供 `code-mode` / `workflow-dag` 等受控编排插件在已持有外层
/// 并发槽位的工具内部派发子工具调用，继承工作区、权限、审批、审计与沙箱策略且不死锁。
#[async_trait::async_trait]
pub trait NestedToolExecutor: Send + Sync {
    /// 执行单个嵌套工具调用，返回完整脱敏与预算处理后的 [`crate::ToolResult`]。
    async fn execute_nested(
        &self,
        call: crate::queue::ToolCallRequest,
        caller_ctx: &ToolContext,
    ) -> crate::queue::ToolResult;
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    struct Dummy;
    #[async_trait]
    impl Tool for Dummy {
        fn name(&self) -> &str {
            "dummy"
        }
        fn description(&self) -> &str {
            "no-op"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn is_concurrency_safe(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _: ToolContext,
            _: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: vec![],
                is_error: false,
                metadata: serde_json::Value::Null,
                elapsed_ms: 0,
            })
        }
    }

    #[test]
    fn default_ctx_has_two_minute_timeout() {
        let c = ToolContext::default();
        assert_eq!(c.timeout, Duration::from_secs(120));
    }

    #[test]
    fn dummy_says_concurrency_safe() {
        assert!(Dummy.is_concurrency_safe());
    }

    #[test]
    fn default_ctx_starts_in_auto_mode() {
        let c = ToolContext::default();
        assert_eq!(c.permission_mode, PermissionMode::Auto);
    }
}
