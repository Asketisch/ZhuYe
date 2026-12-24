//! 运行时扩展 SPI 契约（供 `core`、`plugin` 与 `session` 共享，无循环依赖）。
//!
//! 本模块与 [`crate::Tool`] / [`crate::ApprovalContext`] 同处于中间稳定层：
//! `core` 与 `plugin` 均单向依赖 `tools`，因此扩展协议（Op 路由、
//! PostTool 结果结算拦截、状态快照查询、权限模式变更监听与宿主桥接）定义于此，
//! 让上层模式（`plan-mode`、`goal-mode`、`smart-prompt` 等）彻底与 `core` 解耦。

use std::any::Any;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use zhuye_protocol::{
    Event, Op, PermissionMode, PlanApprovalChoice, RolloutRecorder, ThreadId, TurnId,
};

use crate::queue::ToolResult;

/// 跨 trait 边界使用的异步 boxed future 类型别名。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 插件运行期调用宿主会话能力（读写模式、广播事件、持久化、转向入队与自动唤醒）的统一桥接接口。
///
/// 由 `core` 的会话装配层实现，并通过 `PluginMountContext` 注入到支持宿主交互的插件中。
pub trait ExtensionHostBridge: Send + Sync {
    /// 返回当前会话线程标识。
    fn session_id(&self) -> ThreadId;

    /// 读取当前有效工作区根目录。
    fn current_workspace(&self) -> PathBuf;

    /// 读取当前活跃模型 spec（如 `"openai/gpt-4o"`）。
    fn current_model(&self) -> String;

    /// 按路由策略解析主角色首选模型 spec；无策略覆盖时回落 `current_model()`。
    fn main_model_spec(&self) -> String;

    /// 读取当前会话权限模式。
    fn permission_mode(&self) -> PermissionMode;

    /// 切换会话权限模式、按需写入持久化记录、失效前缀缓存并广播 `PermissionModeChanged`。
    fn set_permission_mode<'a>(
        &'a self,
        target: PermissionMode,
        sub_id: Option<&'a str>,
        persist_rollout: bool,
    ) -> BoxFuture<'a, ()>;

    /// 主动失效所有模型的提示词前缀缓存（例如模式/提示词方案切换后）。
    fn invalidate_prompt_cache(&self);

    /// 获取当前会话的 rollout 记录器（只读句柄，可能为 `None`）。
    fn recorder(&self) -> Option<Arc<dyn RolloutRecorder>>;

    /// 是否已打开并持久化当前会话。
    fn has_persisted_session(&self) -> bool;

    /// 仅向会话级订阅者广播事件（如 `PermissionModeChanged` / `PlanApproved` / `PluginsConfigured`）。
    fn emit_session_event(&self, event: Event);

    /// 可靠向全部会话订阅者广播关键状态事件（等待通道容量而非静默丢帧，用于 `PlanApproved` / `PlanRejected` 等）。
    fn emit_session_event_reliable<'a>(&'a self, event: Event) -> BoxFuture<'a, ()>;

    /// 同时向指定回合通道与会话订阅者发送事件（用于双路送达应答，如 `PromptList` / `Error`）。
    fn emit_turn_and_session<'a>(
        &'a self,
        turn_tx: &'a mpsc::Sender<Event>,
        event: Event,
    ) -> BoxFuture<'a, ()>;

    /// 返回当前配置挂载的外置提示词扫描目录列表。
    fn prompt_dirs(&self) -> Vec<PathBuf>;

    /// 返回会话级取消令牌。
    fn cancel_token(&self) -> CancellationToken;

    /// 向下一安全点转向队列投喂文本消息（由目标/工作流等扩展在回合间隙续跑使用）。
    fn push_steering_text(&self, text: String, source_command: Option<String>);

    /// 请求主事件循环检查扩展续跑并唤醒下一回合。
    fn wake_turn(&self, source: &str);

    /// 将未在主会话命中 waiter 的 `Op::PlanApproval` 尝试转发给并发 side-channel 驱动。
    fn resolve_side_channel_plan<'a>(
        &'a self,
        plan_id: &'a str,
        choice: PlanApprovalChoice,
    ) -> BoxFuture<'a, bool>;

    /// 获取当前会话的遥测接收端（类型擦除以避免 `tools` 反向依赖 `telemetry`）。
    fn telemetry_sink_any(&self) -> Option<Arc<dyn Any + Send + Sync>>;

    /// 返回当前正在执行中的回合 ID 列表（供模式插件识别回合中途进入目标等边界场景）。
    fn active_turn_ids(&self) -> Vec<TurnId> {
        Vec::new()
    }

    /// 获取宿主提交通道发送端（供 `GoalTool` 等需在工具执行期向事件循环投递控制 `Op` 的插件使用）。
    fn submission_sender(&self) -> Option<mpsc::Sender<zhuye_protocol::Submission>> {
        None
    }

    /// 读取当前会话生效的推理强度（effort）档位。
    fn current_effort(&self) -> zhuye_protocol::ReasoningEffortMirror {
        zhuye_protocol::ReasoningEffortMirror::Medium
    }

    /// 读取当前会话生效的审批策略覆盖（若未设置则为 `None`）。
    fn current_approval_policy(&self) -> Option<zhuye_protocol::ApprovalPolicy> {
        None
    }

    /// 读取会话级累计 token 用量快照。
    fn session_usage(&self) -> zhuye_protocol::TokenUsage {
        zhuye_protocol::TokenUsage::default()
    }

    /// 读取会话 token 总预算硬上限（`None` 表示不限）。
    fn token_budget(&self) -> Option<u64> {
        None
    }

    /// 读取当前模型上下文窗口大小（token；未知时为 `None`）。
    fn context_window_size(&self) -> Option<u32> {
        None
    }

    /// 读取最近一次 LLM 请求的上下文 token 数（`input_tokens`）。
    fn last_context_tokens(&self) -> Option<u32> {
        None
    }

    /// 切换当前会话默认模型 spec 并主动失效提示词前缀缓存。
    fn set_model(&self, _model_spec: &str) {}

    /// 切换当前会话推理强度档位。
    fn set_effort(&self, _effort: zhuye_protocol::ReasoningEffortMirror) {}

    /// 枚举当前会话工具注册表中的所有工具声明（按名称稳定排序）。
    fn list_tool_specs(&self) -> Vec<crate::spec::ToolSpec> {
        Vec::new()
    }

    /// 通过完整工具执行队列（含审批、权限下限、沙箱与 Hook 管线）受控调用一个工具。
    fn invoke_tool<'a>(
        &'a self,
        _name: &'a str,
        _args: serde_json::Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<ToolResult, String>> {
        Box::pin(async { Err("host bridge does not support invoke_tool".to_string()) })
    }
}

/// 插件处理控制面 `Op` 时收到的回合与会话上下文。
pub struct PluginOpContext {
    /// 客户端请求信封关联 ID（回传对应 `Event.id` 时使用）。
    pub sub_id: String,
    /// 可选提交来源命令标识（如队列驱动器提交时携带 `"__queue_goal_driver__"`）。
    pub source_command: Option<String>,
    /// 当前是否已经启动持久化会话记录。
    pub has_persisted_session: bool,
    /// 当前 `submission` 的直连事件通道。
    pub turn_tx: mpsc::Sender<Event>,
    /// 宿主会话能力桥接接口。
    pub host: Arc<dyn ExtensionHostBridge>,
}

/// 扩展控制面 `Op` 路由器（由 `PlanModePlugin` / `GoalModePlugin` / `SmartPromptPlugin` 等实现）。
#[async_trait]
pub trait PluginOpHandler: Send + Sync {
    /// 稳定处理器标识（用于热卸载按插件精准移除）。
    fn handler_id(&self) -> &str;

    /// 声明接管的 `Op::discriminant()` 字符串列表（如 `["enter_plan_mode", "exit_plan_mode", "plan_approval"]`）。
    fn op_kinds(&self) -> &[&'static str];

    /// 处理匹配的 `Op`。返回 `Err` 时由事件循环将其转为结构化 `ErrorEvent`。
    async fn handle_op(&self, op: &Op, ctx: &PluginOpContext) -> Result<(), String>;
}

/// `tool_exec` 在工具执行完成、发出 `ToolCallEnd` 之前触发的扩展结算上下文。
pub struct PostToolSettlementContext<'a> {
    /// 当前回合 ID。
    pub turn_id: TurnId,
    /// 当前会话线程 ID。
    pub session_id: ThreadId,
    /// 当前请求提交 ID。
    pub sub_id: &'a str,
    /// 刚完成执行的工具名称。
    pub tool_name: &'a str,
    /// 工具调用最终有效参数。
    pub args: &'a serde_json::Value,
    /// 当前步助手文本输出块快照（供缺省 markdown 时回退提取方案文本）。
    pub assistant_text_blocks: &'a [String],
    /// 当前有效工作区根目录。
    pub workspace: &'a Path,
    /// 当前回合事件通道。
    pub turn_tx: &'a mpsc::Sender<Event>,
    /// 当前回合取消令牌（支持在等待人类审批期间响应 `Op::Interrupt`）。
    pub turn_cancel: &'a CancellationToken,
    /// 当前是否已启用持久化 rollout。
    pub has_persisted_session: bool,
}

/// 工具结果结算拦截器（在工具执行完成、`ToolCallEnd` 发出与 `state.messages.push` 之前执行）。
///
/// 典型用途：`plan-mode` 在此拦截 `EnterPlanMode`/`ExitPlanMode` 发送 `PlanRequest`/`PlanReady`
/// 并阻塞等待人类审批回执，随后原地改写返回给模型下一推理步的 `ToolResult` 文案。
#[async_trait]
pub trait PostToolSettlement: Send + Sync {
    /// 稳定拦截器标识。
    fn settlement_id(&self) -> &str;

    /// 处理或按需原地修改刚结算的工具结果。
    async fn settle_tool_result(
        &self,
        ctx: &PostToolSettlementContext<'_>,
        result: &mut ToolResult,
    );
}

/// 插件对外暴露的只读状态快照提供者（例如供 `AgentThread::goal_snapshot` 与前端面板查询）。
pub trait ExtensionSnapshotProvider: Send + Sync {
    /// 唯一扩展状态标识（如 `"goal-mode"`）。
    fn extension_id(&self) -> &str;

    /// 返回类型擦除的当前快照（由调用方 downcast 为约定协议 DTO，如 `zhuye_protocol::GoalState`）。
    fn snapshot_any(&self) -> Option<Arc<dyn Any + Send + Sync>>;

    /// 返回 JSON 形态状态快照，供无强类型场景调试与诊断输出。
    fn snapshot_json(&self) -> Option<serde_json::Value>;
}

/// 权限模式变更监听器（例如用户显式切模式时作废挂起中的方案审批 waiter）。
pub trait PermissionModeListener: Send + Sync {
    /// 唯一监听器标识。
    fn listener_id(&self) -> &str;

    /// 即将把会话权限模式从 `from` 切换为 `to` 时通知扩展清理在途挂起状态。
    fn on_permission_mode_changing(&self, from: PermissionMode, to: PermissionMode);
}

/// 会话中断监听器（例如收到 `Op::Interrupt` 时清理未由外部队列接管的在途状态）。
pub trait SessionInterruptListener: Send + Sync {
    /// 唯一监听器标识。
    fn listener_id(&self) -> &str;

    /// 当用户发起中断时通知扩展；`child_id` 为 `None` 表示整会话级中断。
    fn on_interrupt(&self, child_id: Option<&str>);
}

/// 会话回合起止监听器（供插件在回合开始前采集工作区基线、结束后回收临时状态）。
#[async_trait]
pub trait SessionTurnListener: Send + Sync {
    /// 唯一监听器标识。
    fn listener_id(&self) -> &str;

    /// 回合开始前触发（携带本回合 `turn_id` 与当前有效工作区根目录）。
    async fn on_turn_start(&self, _turn_id: TurnId, _workspace: &Path) {}

    /// 回合结束（含正常完成、取消、错误或早退）后触发。
    async fn on_turn_finish(&self, _turn_id: TurnId) {}
}
