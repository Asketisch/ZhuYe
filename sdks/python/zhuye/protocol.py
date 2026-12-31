"""ZhuYe 协议 v0 —— SDK 与 `zhuye serve` 之间的 wire 格式。

协议冻结;Rust 核心新增变体属 non-breaking addition。本模块手工定义
协议类型(代替 pydantic / dataclasses-json 之类运行时依赖),用最小
成本让 SDK 在纯 stdlib 上跑起来。事件类型用 `TypedDict` 描述以便静态
检查与 IDE 自动补全。
"""

from __future__ import annotations

from typing import Any, Literal, TypedDict, Union

# ── 常量 ─────────────────────────────────────────────────────────────────

EVENT_ID_NONE = ""

# 可选字段通过 total=False 基类声明,兼容 Python 3.10 且无需 typing_extensions。

# ── Submission / Op ──────────────────────────────────────────────────────


class TextItem(TypedDict):
    type: Literal["text"]
    text: str


class ImageItem(TypedDict):
    type: Literal["image"]
    data: list[int]
    mime_type: str


class LocalImageItem(TypedDict):
    """按路径引用的本地图片输入项。"""

    type: Literal["local_image"]
    path: str


class _SkillItemOptionalFields(TypedDict, total=False):
    args: Any


class SkillItem(_SkillItemOptionalFields):
    """显式激活的技能输入项。"""

    type: Literal["skill"]
    name: str


class FileRange(TypedDict):
    """1-indexed 闭区间文件行号范围。"""

    start_line: int
    end_line: int


class _FileItemOptionalFields(TypedDict, total=False):
    range: FileRange | None


class FileItem(_FileItemOptionalFields):
    """工作区文件路径引用输入项。"""

    type: Literal["file"]
    path: str


class QuestionAnswerItem(TypedDict):
    """`ask_user_question` 的结构化用户回答输入项。"""

    type: Literal["question_answer"]
    request_id: str
    answers: AskUserAnswer


UserInputItem = Union[
    TextItem,
    ImageItem,
    LocalImageItem,
    SkillItem,
    FileItem,
    QuestionAnswerItem,
]

ReasoningEffort = Literal["low", "medium", "high", "xhigh", "max", "ultra"]


class ResponseFormatText(TypedDict):
    """显式纯文本输出格式。"""

    kind: Literal["text"]


class ResponseFormatJsonObject(TypedDict):
    """约束输出合法 JSON 对象。"""

    kind: Literal["json_object"]


class _ResponseFormatJsonSchemaOptionalFields(TypedDict, total=False):
    strict: bool


class ResponseFormatJsonSchema(_ResponseFormatJsonSchemaOptionalFields):
    """按 JSON Schema 约束输出结构。"""

    kind: Literal["json_schema"]
    name: str
    schema: dict[str, Any]


ResponseFormat = Union[
    ResponseFormatText,
    ResponseFormatJsonObject,
    ResponseFormatJsonSchema,
]


class ThreadSettings(TypedDict, total=False):
    # 旧字段为兼容保留;服务端不读取,请改用对应的独立 Op。
    effort: ReasoningEffort | None
    permission_mode: str | None
    model: str | None
    approval_policy: Literal["auto", "prompt", "deny", "auto_approve", "full_access"] | None
    sandbox_policy: Literal["workspace_only", "os_sandbox", "full_access"] | None
    max_tool_concurrency: int | None
    response_format: ResponseFormat | None


class _UserInputOpOptionalFields(TypedDict, total=False):
    thread_settings: ThreadSettings


class UserInputOp(_UserInputOpOptionalFields):
    type: Literal["user_input"]
    items: list[UserInputItem]


class _CompactOpOptionalFields(TypedDict, total=False):
    instructions: str | None


class CompactOp(_CompactOpOptionalFields):
    """触发对话历史压缩。"""

    type: Literal["compact"]


class _InterruptOpOptionalFields(TypedDict, total=False):
    child_id: str | None


class InterruptOp(_InterruptOpOptionalFields):
    type: Literal["interrupt"]


class _RewindOpOptionalFields(TypedDict, total=False):
    to_turn_id: str | None


class RewindOp(_RewindOpOptionalFields):
    type: Literal["rewind"]


class ShutdownOp(TypedDict):
    type: Literal["shutdown"]


class ReviewDecisionDenyReason(TypedDict):
    reason: str


class ReviewDecisionDeny(TypedDict):
    deny: ReviewDecisionDenyReason


class ReviewDecisionApproveEditedBody(TypedDict):
    edited_args: dict[str, Any]


class ReviewDecisionApproveEdited(TypedDict):
    approve_edited: ReviewDecisionApproveEditedBody


class ReviewDecisionRejectForSessionBody(TypedDict):
    reason: str


class ReviewDecisionRejectForSession(TypedDict):
    reject_for_session: ReviewDecisionRejectForSessionBody


ReviewDecisionApprove = Literal["approve", "approve_for_session"]
ReviewDecision = Union[
    ReviewDecisionApprove,
    ReviewDecisionDeny,
    ReviewDecisionApproveEdited,
    ReviewDecisionRejectForSession,
]


class ToolApprovalOp(TypedDict):
    type: Literal["tool_approval"]
    id: str
    decision: ReviewDecision


class HookApprovalOp(TypedDict):
    type: Literal["hook_approval"]
    id: str
    decision: ReviewDecision


class EnterPlanModeOp(TypedDict):
    type: Literal["enter_plan_mode"]
    task: str


class ExitPlanModeOp(TypedDict):
    type: Literal["exit_plan_mode"]


class PlanApprovalOp(TypedDict):
    type: Literal["plan_approval"]
    id: str
    choice: Literal["auto_mode", "manual_approve", "revise"]


class SetEffortOp(TypedDict):
    type: Literal["set_effort"]
    # v1.10+ 扩展档位:xhigh / max / ultra(不同模型族上限不同,由引擎按模型钳制)
    effort: ReasoningEffort


class Answer(TypedDict, total=False):
    selected: list[int]
    custom: str | None


class AskUserAnswer(TypedDict):
    answers: list[Answer]


class AskUserQuestionResponseOp(TypedDict):
    type: Literal["ask_user_question_response"]
    id: str
    answers: AskUserAnswer


class AskUserInputResponseOp(TypedDict):
    type: Literal["ask_user_input_response"]
    id: str
    text: str


class McpElicitationResponseOp(TypedDict, total=False):
    """MCP server 交互请求(`mcp_elicitation`)的回执。

    `action` 取 `"accept"` / `"decline"` / `"cancel"`;`content` 是表单值对象
    (键名取服务端 schema 的字段名),`link` 形态可省略。
    """

    type: Literal["mcp_elicitation_response"]
    id: str
    action: Literal["accept", "decline", "cancel"]
    content: dict[str, Any] | None


class SetPermissionModeOp(TypedDict):
    type: Literal["set_permission_mode"]
    mode: Literal["auto", "prompt", "plan", "deny", "bubble"]


class CyclePermissionModeOp(TypedDict):
    type: Literal["cycle_permission_mode"]


class _EnterGoalModeOpOptionalFields(TypedDict, total=False):
    verify_command: str | None
    token_budget: int | None


class EnterGoalModeOp(_EnterGoalModeOpOptionalFields):
    type: Literal["enter_goal_mode"]
    goal: str


class ExitGoalModeOp(TypedDict):
    type: Literal["exit_goal_mode"]


class DefaultPromptSelection(TypedDict):
    mode: Literal["default", "auto"]


class ManualPromptSelection(TypedDict):
    mode: Literal["manual"]
    profile: str


PromptSelection = Union[DefaultPromptSelection, ManualPromptSelection]


class PromptListAction(TypedDict):
    type: Literal["list"]


class PromptReloadAction(TypedDict):
    type: Literal["switch"]
    layer: str | None


class PromptSelectAction(TypedDict):
    type: Literal["select"]
    selection: PromptSelection | None


class PromptSaveDefaultAction(TypedDict):
    type: Literal["save_default"]
    selection: PromptSelection


class PromptCommandOp(TypedDict):
    """查询、重扫或选择当前会话的提示词方案。"""

    type: Literal["prompt_command"]
    action: Union[PromptListAction, PromptReloadAction, PromptSelectAction, PromptSaveDefaultAction]


class RescanExtensionsOp(TypedDict):
    """v1.x:运行时重扫扩展目录(skills 已接线;commands 位回执恒 false)。"""

    type: Literal["rescan_extensions"]
    skills: bool
    commands: bool


class QueryGuardStatsOp(TypedDict):
    """F01:查询 prompt_guard 裁决统计(应答 guard_stats 事件)。"""

    type: Literal["query_guard_stats"]


class _SteerOpOptionalFields(TypedDict, total=False):
    # 缺省 attachment:以 <system-reminder> 包裹注入,不冒充直接指令
    priority: Literal["now", "attachment", "step"]


class SteerOp(_SteerOpOptionalFields):
    """v1.4 A2:回合中途转向 —— 不打断在飞 turn,下一个安全点注入。"""

    type: Literal["steer"]
    items: list[UserInputItem]


class QuerySubagentsOp(TypedDict, total=False):
    """v1.4 C1:查询子代理状态快照;应答 subagent_status 事件。"""

    type: Literal["query_subagents"]
    child_id: str  # 缺省 = 查询全部


class StartSideChannelOp(TypedDict):
    """v1.x:启动 side-channel agent(用户驱动的并发独立 agent)。"""

    type: Literal["start_side_channel"]
    agent: str
    prompt: str


class CancelSideChannelOp(TypedDict):
    """v1.x:取消 side-channel(未知 / 已终态 id 为 noop,不回错误)。"""

    type: Literal["cancel_side_channel"]
    id: str


class QuerySideChannelsOp(TypedDict, total=False):
    """v1.x:查询 side-channel 快照;应答 side_channel_status 事件。"""

    type: Literal["query_side_channels"]
    id: str  # 缺省 = 列出全部


class RemoteToolSpec(TypedDict):
    """v1.3 SDK:客户端自定义工具声明。"""

    name: str
    description: str
    parameters: dict[str, Any]


class RegisterToolsOp(TypedDict):
    type: Literal["register_tools"]
    tools: list[RemoteToolSpec]


class ToolExecutionResponseOp(TypedDict):
    """v1.3 SDK:对 `EventMsg::ToolExecutionRequest` 的回执。"""

    type: Literal["tool_execution_response"]
    call_id: str
    output: dict[str, Any]  # ToolOutput wire dict(见下)


class KillBackgroundTaskOp(TypedDict):
    """主动终止后台命令/进程任务,并禁止后续无意义自动唤醒。"""

    type: Literal["kill_background_task"]
    task_id: str


class QueryPluginsOp(TypedDict):
    """查询当前会话已激活与禁用的插件状态快照(应答 `plugin_state`)。"""

    type: Literal["query_plugins"]


class RenameSessionOp(TypedDict):
    """显式重命名当前会话标题，并持久化与广播 `session_title_updated`。"""

    type: Literal["rename_session"]
    title: str


class QueryPendingInteractionsOp(TypedDict):
    """查询当前会话仍在等待人机应答的全部挂起交互快照(应答 `pending_interactions`)。"""

    type: Literal["query_pending_interactions"]


class _ForkAtTurnOpOptionalFields(TypedDict, total=False):
    to_turn_id: str | None
    restore_files: bool
    label: str | None


class ForkAtTurnOp(_ForkAtTurnOpOptionalFields):
    """从历史回合边界分叉创建独立子会话（可选联动恢复工作区快照），应答 `session_forked`。"""

    type: Literal["fork_at_turn"]


class UnregisterToolsOp(TypedDict):
    """动态移除客户端注册的远程工具。"""

    type: Literal["unregister_tools"]
    names: list[str]


class _ToolExecutionOutputDeltaOptionalFields(TypedDict, total=False):
    stream: str


class ToolExecutionOutputDeltaOp(_ToolExecutionOutputDeltaOptionalFields):
    """远程工具执行期间实时推送的输出分片。"""

    type: Literal["tool_execution_output_delta"]
    call_id: str
    chunk: str


class _RemoteHookSpecOptionalFields(TypedDict, total=False):
    matcher: Optional[str]


class RemoteHookSpec(_RemoteHookSpecOptionalFields):
    """客户端注册远程钩子时的声明结构。"""

    name: str
    events: list[str]


class RegisterHooksOp(TypedDict):
    """向宿主引擎注册客户端托管的远程生命周期钩子。"""

    type: Literal["register_hooks"]
    hooks: list[RemoteHookSpec]


class UnregisterHooksOp(TypedDict):
    """移除此前注册的远程钩子。"""

    type: Literal["unregister_hooks"]
    names: list[str]


class HookInvocationResponseOp(TypedDict):
    """对 `hook_invocation_request` 的 JSON 决策回执。"""

    type: Literal["hook_invocation_response"]
    invocation_id: str
    decision: dict[str, Any]


class _CustomOpOptionalFields(TypedDict, total=False):
    payload: Any


class CustomOp(_CustomOpOptionalFields):
    """开放定制控制面 Op（按 `custom:<kind>` 分发插件或透传回 `custom` 事件）。"""

    type: Literal["custom"]
    kind: str


class SetPluginEnabledOp(TypedDict):
    """动态启用或禁用指定插件（serve-local 控制面）。"""

    type: Literal["set_plugin_enabled"]
    plugin_id: str
    enabled: bool


class _UpdatePluginConfigOpOptionalFields(TypedDict, total=False):
    replace: bool


class UpdatePluginConfigOp(_UpdatePluginConfigOpOptionalFields):
    """动态更新或合并指定插件的配置对象（serve-local 控制面）。"""

    type: Literal["update_plugin_config"]
    plugin_name: str
    config: dict[str, Any]


class _ReloadPluginsOpOptionalFields(TypedDict, total=False):
    immediate: bool


class ReloadPluginsOp(_ReloadPluginsOpOptionalFields):
    """触发一次插件运行时热重载（serve-local 控制面）。"""

    type: Literal["reload_plugins"]


class _RegisterPromptSectionOpOptionalFields(TypedDict, total=False):
    placement: str


class RegisterPromptSectionOp(_RegisterPromptSectionOpOptionalFields):
    """注入或更新一条远程受控提示词段落（serve-local）。"""

    type: Literal["register_prompt_section"]
    section_id: str
    content: str


class UnregisterPromptSectionOp(TypedDict):
    """移除本会话客户端注入的远程提示词段落（serve-local）。"""

    type: Literal["unregister_prompt_section"]
    section_id: str


class _RemoteCommandSpecOptionalFields(TypedDict, total=False):
    description: str


class RemoteCommandSpec(_RemoteCommandSpecOptionalFields):
    """SDK 客户端注册的纯内存 slash 命令声明。"""

    name: str
    body: str


class RegisterCommandsOp(TypedDict):
    """注册纯内存 slash 命令模板（serve-local）。"""

    type: Literal["register_commands"]
    commands: list[RemoteCommandSpec]


class UnregisterCommandsOp(TypedDict):
    """移除本会话客户端注册的纯内存 slash 命令（serve-local）。"""

    type: Literal["unregister_commands"]
    names: list[str]


Op = Union[
    UserInputOp,
    CompactOp,
    InterruptOp,
    RewindOp,
    ShutdownOp,
    ToolApprovalOp,
    HookApprovalOp,
    EnterPlanModeOp,
    ExitPlanModeOp,
    PlanApprovalOp,
    SetEffortOp,
    AskUserQuestionResponseOp,
    AskUserInputResponseOp,
    McpElicitationResponseOp,
    SetPermissionModeOp,
    CyclePermissionModeOp,
    EnterGoalModeOp,
    ExitGoalModeOp,
    PromptCommandOp,
    RescanExtensionsOp,
    QueryGuardStatsOp,
    SteerOp,
    QuerySubagentsOp,
    StartSideChannelOp,
    CancelSideChannelOp,
    QuerySideChannelsOp,
    RegisterToolsOp,
    ToolExecutionResponseOp,
    KillBackgroundTaskOp,
    QueryPluginsOp,
    RenameSessionOp,
    QueryPendingInteractionsOp,
    ForkAtTurnOp,
    UnregisterToolsOp,
    ToolExecutionOutputDeltaOp,
    RegisterHooksOp,
    UnregisterHooksOp,
    HookInvocationResponseOp,
    CustomOp,
    SetPluginEnabledOp,
    UpdatePluginConfigOp,
    ReloadPluginsOp,
    RegisterPromptSectionOp,
    UnregisterPromptSectionOp,
    RegisterCommandsOp,
    UnregisterCommandsOp,
]


class _SubmissionOptionalFields(TypedDict, total=False):
    client_user_message_id: str


class Submission(_SubmissionOptionalFields):
    id: str
    op: dict[str, Any]  # 宽化为 dict 便于 unknown op 透传


# ── EventMsg ──────────────────────────────────────────────────────────────


class _ContentBlockOptionalFields(TypedDict, total=False):
    text: str
    data: list[int]
    mime_type: str
    unified_diff: str
    id: str
    name: str
    args: Any
    call_id: str
    output: ToolOutput


class ContentBlock(_ContentBlockOptionalFields):
    type: Literal["text", "image", "diff", "tool_use", "tool_result"]


class TokenUsage(TypedDict, total=False):
    input_tokens: int
    output_tokens: int
    cached_tokens: int
    cache_write_tokens: int
    total_tokens: int


class _SessionConfiguredOptionalFields(TypedDict, total=False):
    context_window_size: int | None
    protocol_version: int
    capabilities: list[str]


class SessionConfigured(_SessionConfiguredOptionalFields):
    type: Literal["session_configured"]
    session_id: str
    model: str
    provider: str
    approval_policy: Literal["auto", "prompt", "deny", "auto_approve", "full_access"]
    sandbox_policy: Literal["workspace_only", "os_sandbox", "full_access"]


class _TurnStartedOptionalFields(TypedDict, total=False):
    user_message_id: str | None


class TurnStarted(_TurnStartedOptionalFields):
    type: Literal["turn_started"]
    turn_id: str


class _TurnCompleteOptional(TypedDict, total=False):
    has_pending_continuation: bool


class TurnComplete(_TurnCompleteOptional):
    type: Literal["turn_complete"]
    turn_id: str
    status: Literal["success", "max_iterations", "stopped", "token_budget_exceeded"]
    usage: TokenUsage


class AbortReasonSimple(TypedDict):
    type: Literal["user_interrupt", "shutdown"]


class AbortReasonError(TypedDict):
    type: Literal["error"]
    code: str
    message: str


AbortReason = Union[AbortReasonSimple, AbortReasonError]


class TurnAborted(TypedDict):
    type: Literal["turn_aborted"]
    turn_id: str
    reason: AbortReason


class TurnRewound(TypedDict):
    type: Literal["turn_rewound"]
    to_turn_id: str | None
    truncated_after: int


class ShutdownComplete(TypedDict):
    type: Literal["shutdown_complete"]


class SubmissionClosed(TypedDict):
    """v1.3 SDK:某条 submission 的 per-turn 通道已排空(该 submission 在
    core 处理完毕,不会再有任何事件)。`Event.id` 携带对应 submission id。

    serve 在 drain task 结束时发出;非 turn 操作(compact / rewind /
    权限模式切换 / goal 等)没有 `turn_complete` 之类的终态事件,
    `submit()` 迭代器靠本事件收尾,否则会永久挂起。
    """

    type: Literal["submission_closed"]


class AgentMessage(TypedDict):
    type: Literal["agent_message"]
    text: str


class AgentMessageDelta(TypedDict):
    type: Literal["agent_message_delta"]
    delta: str


class AgentMessageReset(TypedDict):
    """v1.10:本 turn 流式 assistant 输出被重置 —— 模型调用失败将自动
    重试,客户端应清空该 turn 正在流式生成的消息缓冲(文本 / thinking /
    未完成的工具调用),等待重试的全新输出,防止两次输出拼接。"""

    type: Literal["agent_message_reset"]
    reason_code: str
    retry_in_ms: int


class _ThinkingDeltaOptionalFields(TypedDict, total=False):
    kind: Literal["raw", "summary"]


class ThinkingDelta(_ThinkingDeltaOptionalFields):
    type: Literal["thinking_delta"]
    delta: str


class TokenCount(TypedDict, total=False):
    type: Literal["token_count"]
    input_tokens: int
    output_tokens: int
    cached_tokens: int
    cache_write_tokens: int
    total_tokens: int
    provider: str
    credential_label: str
    model: str | None
    cost_usd: float | None
    # True = 本回合累计(引擎回合收尾补发);缺省 = 单次调用。
    # 两者不可一并累计,否则会话总量与费用翻倍。
    turn_total: bool


class _ToolCallBeginOptionalFields(TypedDict, total=False):
    child_id: str | None


class ToolCallBegin(_ToolCallBeginOptionalFields):
    type: Literal["tool_call_begin"]
    call_id: str
    tool_name: str
    args: dict[str, Any]


class ToolCallArgsDelta(TypedDict):
    """v1.5:模型生成工具参数期间的原始 JSON 片段(逐段转发)。

    与 `tool_call_begin` 的 `call_id` 对应同一通调用;客户端把各片段按
    到达顺序拼接即得完整参数 JSON。additive 变体 —— 老客户端按未知
    `type` 忽略即可。
    """

    type: Literal["tool_call_args_delta"]
    call_id: str
    delta: str


class ToolCallOutputDelta(TypedDict):
    """工具执行期间的输出预览,最终结果以 tool_call_end 为准。"""

    type: Literal["tool_call_output_delta"]
    call_id: str
    delta: str
    is_stderr: bool


class _ToolCallEndOptionalFields(TypedDict, total=False):
    child_id: str | None
    args: dict[str, Any] | None
    tool_name: str | None


class ToolCallEnd(_ToolCallEndOptionalFields):
    type: Literal["tool_call_end"]
    call_id: str
    output: dict[str, Any]
    is_error: bool
    elapsed_ms: int


class ToolExecutionUncertain(TypedDict):
    """恢复时工具执行结果未知;调用可能已产生副作用。"""

    type: Literal["tool_execution_uncertain"]
    session_id: str
    turn_id: str
    call_id: str
    tool_name: str


class TaskBudgetSnapshot(TypedDict):
    """任务树预算的时点快照,同一 task_id 的快照不可相加。"""

    type: Literal["task_budget_snapshot"]
    task_id: str
    turn_id: str
    estimated_tokens: int
    actual_tokens: int
    reserved_tokens: int
    unknown_estimated_tokens: int
    unknown_calls: int
    estimate_overrun_tokens: int
    dispatched_subagents: int


class _BackgroundTaskUpdatedOptionalFields(TypedDict, total=False):
    exit_code: int | None       # 尚未退出或被信号中断时缺席
    output_preview: str | None  # 输出尾部截断摘要
    auto_wake: bool             # 终态是否触发空闲期自动唤醒 LLM 续跑


class BackgroundTaskUpdated(_BackgroundTaskUpdatedOptionalFields):
    """后台进程状态变化:启动 / 完成 / 失败 / 被终止。"""

    type: Literal["background_task_updated"]
    task_id: str
    kind: str
    command: str
    status: Literal["pending", "running", "completed", "failed", "killed"]
    elapsed_ms: int


class ToolExecutionRequest(TypedDict):
    """v1.3 SDK:请求客户端执行其注册的远程工具。"""

    type: Literal["tool_execution_request"]
    call_id: str
    tool: str
    args: dict[str, Any]


class ToolApprovalKind(TypedDict):
    type: Literal["tool"]
    tool_name: str
    args: dict[str, Any]


class HookApprovalKind(TypedDict):
    type: Literal["hook"]
    hook_name: str
    decision_preview: str


class PlanApprovalKind(TypedDict):
    """计划审批请求负载。"""

    type: Literal["plan"]
    plan_id: str
    summary: str


ApprovalKind = Union[ToolApprovalKind, HookApprovalKind, PlanApprovalKind]


class _ApprovalRequestOptional(TypedDict, total=False):
    source_role: str
    source_session_id: str


class ApprovalRequest(_ApprovalRequestOptional):
    type: Literal["approval_request"]
    request_id: str
    kind: ApprovalKind
    risk: Literal["low", "medium", "high"]


class QuestionOption(TypedDict, total=False):
    label: str
    description: str
    preview: str


class Question(TypedDict, total=False):
    header: str
    question: str
    options: list[QuestionOption]
    multi_select: bool


class AskUserQuestion(TypedDict):
    type: Literal["ask_user_question"]
    request_id: str
    questions: list[Question]


class _AskUserInputOptionalFields(TypedDict, total=False):
    secret: bool
    placeholder: str | None


class AskUserInput(_AskUserInputOptionalFields):
    type: Literal["ask_user_input"]
    request_id: str
    prompt: str


class _PermissionBubbleOptionalFields(TypedDict, total=False):
    args_preview: str | None


class PermissionBubble(_PermissionBubbleOptionalFields):
    type: Literal["permission_bubble"]
    tool_name: str
    risk: Literal["low", "medium", "high"]


class _ContextCompactedOptionalFields(TypedDict, total=False):
    removed_messages: int
    before_tokens: int
    after_tokens: int


class ContextCompacted(_ContextCompactedOptionalFields):
    type: Literal["context_compacted"]
    strategy: Literal["noop", "microcompact", "smart_prune", "ll_m_summarize"]


class _ErrorEventOptionalFields(TypedDict, total=False):
    details: dict[str, Any]


class ErrorEvent(_ErrorEventOptionalFields):
    type: Literal["error"]
    code: str
    message: str


class TriedCredential(TypedDict):
    label: str
    outcome: str


class _StreamErrorOptionalFields(TypedDict, total=False):
    provider: str | None
    credential_label: str | None
    tried: list[TriedCredential]


class StreamError(_StreamErrorOptionalFields):
    type: Literal["stream_error"]
    code: str
    message: str
    retry_in_ms: int


class ConfigReloaded(TypedDict):
    type: Literal["config_reloaded"]
    path: str
    sections_changed: list[str]
    at: int


class _ExtensionsRescannedOptionalFields(TypedDict, total=False):
    skills: int
    commands: bool


class ExtensionsRescanned(_ExtensionsRescannedOptionalFields):
    type: Literal["extensions_rescanned"]


class GuardStats(TypedDict):
    """F01:`query_guard_stats` 的应答 —— prompt_guard 裁决统计快照。"""

    type: Literal["guard_stats"]
    enabled: bool
    definitions_blocked: int
    definitions_reviewed: int
    outputs_blocked: int
    outputs_reviewed: int


class _StreamRecoveryOptionalFields(TypedDict, total=False):
    transient: str
    anchor: str
    discarded_text_chars: int
    discarded_thinking_chars: int
    retry_in_ms: int


class StreamRecovery(_StreamRecoveryOptionalFields):
    """v1.x:流锚点恢复事件族(四个变体共享载荷,type 区分)——
    started / anchor_selected / tail_discarded / retry_started。
    可观察诊断事件,不改变 stream_error / agent_message_reset 语义;
    tail_discarded 的丢弃留痕落 rollout(resume 不回放)。"""

    type: Literal[
        "stream_recovery_started",
        "stream_recovery_anchor_selected",
        "stream_recovery_tail_discarded",
        "stream_recovery_retry_started",
    ]
    attempt: int
    reason_code: str


class _CacheWarmingOptionalFields(TypedDict, total=False):
    reason: str
    prompt_tokens: int
    warm_cached_tokens: int
    warm_cost_usd: float
    expected_savings_usd: float
    model: str


class CacheWarming(_CacheWarmingOptionalFields):
    """v1.x:prompt cache 保温(cache warming)状态事件 —— 引擎主动推,
    无对应 Op(镜像 context_composition 形态)。action ∈ scheduled /
    executed / skipped / cancelled;phase ∈ turn / idle;reason ∈
    no_economics / no_cache_hits / below_threshold / window_exhausted /
    stale / replay_failed 等。默认关闭([cache_warming] enabled),开启后
    可用 warm_cached_tokens 与后续 token_count.cached_tokens 对照验证
    保温收益。at 为 UNIX 秒。"""

    type: Literal["cache_warming"]
    action: str
    phase: str
    at: int


class CollabStarted(TypedDict):
    type: Literal["collab_started"]
    id: str
    participants: list[str]
    mode: str


_CollabMessageBase = TypedDict(
    "_CollabMessageBase",
    {
        "type": Literal["collab_message"],
        "id": str,
        "from": str,
        "kind": str,
        "content": str,
        "round": int,
    },
)


class CollabMessage(_CollabMessageBase, total=False):
    token_usage: TokenUsage | None


class CollabFinished(TypedDict):
    type: Literal["collab_finished"]
    id: str
    outcome: str
    rounds: int


class _McpServerStartedOptionalFields(TypedDict, total=False):
    tool_names: list[str]
    transport: str


class McpServerStarted(_McpServerStartedOptionalFields):
    type: Literal["mcp_server_started"]
    server: str
    tool_count: int


class McpServerFailed(TypedDict):
    type: Literal["mcp_server_failed"]
    server: str
    error: str
    will_retry: bool


class McpToolInvoked(TypedDict):
    type: Literal["mcp_tool_invoked"]
    server: str
    tool: str
    call_id: str


class McpElicitationFieldKindText(TypedDict):
    type: Literal["text"]
    secret: bool


class McpElicitationFieldKindNumber(TypedDict):
    type: Literal["number"]
    integer: bool


class McpElicitationFieldKindBoolean(TypedDict):
    type: Literal["boolean"]


class McpElicitationFieldKindEnum(TypedDict):
    type: Literal["enum"]
    options: list[str]
    multi: bool


McpElicitationFieldKind = Union[
    McpElicitationFieldKindText,
    McpElicitationFieldKindNumber,
    McpElicitationFieldKindBoolean,
    McpElicitationFieldKindEnum,
]


class McpElicitationField(TypedDict, total=False):
    """MCP 表单字段:键名 / 标题 / 说明 / 是否必填 / 输入类型。"""

    name: str
    title: str | None
    description: str | None
    required: bool
    kind: McpElicitationFieldKind


class McpElicitationForm(TypedDict):
    type: Literal["form"]
    fields: list[McpElicitationField]


class McpElicitationLink(TypedDict):
    type: Literal["link"]
    url: str


McpElicitationKind = Union[McpElicitationForm, McpElicitationLink]


class McpElicitation(TypedDict):
    """MCP server 向宿主请求用户输入;用 `mcp_elicitation_response` 回执。"""

    type: Literal["mcp_elicitation"]
    request_id: str
    server: str
    message: str
    kind: McpElicitationKind


class LspServerStarted(TypedDict):
    type: Literal["lsp_server_started"]
    server: str
    methods: list[str]
    language_ids: list[str]


class LspServerFailed(TypedDict):
    type: Literal["lsp_server_failed"]
    server: str
    error: str
    will_retry: bool


class PlanRequest(TypedDict):
    type: Literal["plan_request"]
    plan_id: str
    task: str


class _PlanReadyOptionalFields(TypedDict, total=False):
    path: str | None


class PlanReady(_PlanReadyOptionalFields):
    type: Literal["plan_ready"]
    plan_id: str
    markdown: str


class PlanApproved(TypedDict):
    type: Literal["plan_approved"]
    plan_id: str


class _PlanRejectedOptionalFields(TypedDict, total=False):
    reason: str | None


class PlanRejected(_PlanRejectedOptionalFields):
    type: Literal["plan_rejected"]
    plan_id: str


PermissionModeChanged = TypedDict(
    "PermissionModeChanged",
    {
        "type": Literal["permission_mode_changed"],
        "from": str,
        "to": str,
    },
)


class _PlanDraftUpdatedOptionalFields(TypedDict, total=False):
    path: str | None


class PlanDraftUpdated(_PlanDraftUpdatedOptionalFields):
    type: Literal["plan_draft_updated"]
    draft_id: str
    markdown: str


class _PlanStepOptionalFields(TypedDict, total=False):
    title: str | None


class PlanStep(_PlanStepOptionalFields):
    type: Literal["plan_step"]
    plan_id: str
    index: int
    total: int
    status: Literal["pending", "in_progress", "done", "skipped"]


class PluginLoaded(TypedDict):
    type: Literal["plugin_loaded"]
    plugin: str
    scope: str
    version: str
    skill_count: int
    command_count: int


class QuotaExhausted(TypedDict):
    type: Literal["quota_exhausted"]
    provider: str
    label: str
    used_tokens: int
    max_tokens: int
    window_ends_secs: int


class _RoutingOptionalFields(TypedDict, total=False):
    from_credential: str | None
    to_credential: str | None
    cooldown_until_ms: int | None


class Routing(_RoutingOptionalFields):
    type: Literal["routing"]
    kind: Literal[
        "switched",
        "failed_over",
        "cooldown_started",
        "cooldown_cleared",
        "spec_fallback",
        "group_drained",
    ]
    role: str
    reason: str


class PromptVariantRef(TypedDict):
    """两级提示词菜单的一个模型变体。"""

    id: str
    label: str


class _PromptGroupOptionalFields(TypedDict, total=False):
    family_layer: str


class PromptGroup(_PromptGroupOptionalFields):
    """两级提示词目录的工具分组。"""

    id: str
    label: str
    variants: list[PromptVariantRef]


class _PromptStatusOptionalFields(TypedDict, total=False):
    selection: PromptSelection
    profile: str
    fallback_reason: str


class _PromptListOptionalFields(_PromptStatusOptionalFields, total=False):
    groups: list[PromptGroup]


class PromptList(_PromptListOptionalFields):
    type: Literal["prompt_list"]
    available: list[str]
    current_spec: str
    active_layers: list[str]


class PromptSwitched(_PromptStatusOptionalFields):
    type: Literal["prompt_switched"]
    action: str
    active_layers: list[str]


class _WorkspaceChangeFileOptionalFields(TypedDict, total=False):
    diff_preview: str | None


class WorkspaceChangeFile(_WorkspaceChangeFileOptionalFields):
    path: str
    kind: Literal["added", "modified", "deleted", "renamed"]
    added_lines: int
    deleted_lines: int
    presented: bool


class _WorkspaceChangesOptionalFields(TypedDict, total=False):
    presented_files: list[str]


class WorkspaceChanges(_WorkspaceChangesOptionalFields):
    type: Literal["workspace_changes"]
    turn_id: str
    workspace: str
    files: list[WorkspaceChangeFile]
    total_added: int
    total_deleted: int


PluginProfile = Literal["standard", "pure"]


class BundledPluginStatus(TypedDict):
    """单个内置插件的当前启用态。"""

    name: str
    default_enabled: bool
    enabled: bool
    disabled_explicitly: bool


PluginUiSlot = Literal[
    "extension_center",
    "composer_menu",
    "telemetry_tab",
    "sidebar_panel",
    "status_bar",
    "command_palette",
    "tool_result_card",
    "settings_panel",
]


class _PluginUiHintEntryOptionalFields(TypedDict, total=False):
    description: Optional[str]
    command: Optional[str]


class PluginUiHintEntry(_PluginUiHintEntryOptionalFields):
    """单个受控 UI 插槽条目声明。"""

    id: str
    slot: PluginUiSlot
    label: str


class PluginUiHintContribution(TypedDict):
    """单个插件上报的一组受控 UI 插槽提示。"""

    plugin: str
    entries: list[PluginUiHintEntry]


class _PluginsConfiguredOptionalFields(TypedDict, total=False):
    bundled_plugins: list[BundledPluginStatus]
    ui_hints: list[PluginUiHintContribution]


class PluginsConfigured(_PluginsConfiguredOptionalFields):
    type: Literal["plugins_configured"]
    profile: str
    active_plugins: list[str]
    disabled_plugins: list[str]


class PluginState(_PluginsConfiguredOptionalFields):
    type: Literal["plugin_state"]
    profile: str
    active_plugins: list[str]
    disabled_plugins: list[str]


class ContextCompositionCategory(TypedDict):
    """单类上下文 token 占比项。"""

    id: str
    tokens: int


class ContextComposition(TypedDict):
    """本轮模型上下文构成快照。"""

    type: Literal["context_composition"]
    categories: list[ContextCompositionCategory]


class ToolInteractionKind(TypedDict):
    type: Literal["tool"]
    tool_name: str


class HookInteractionKind(TypedDict):
    type: Literal["hook"]
    hook_name: str


class QuestionInteractionKind(TypedDict):
    type: Literal["question"]


class AskUserInteractionKind(TypedDict):
    type: Literal["ask_user"]


class PlanInteractionKind(TypedDict):
    type: Literal["plan"]
    plan_id: str


InteractionKind = Union[
    ToolInteractionKind,
    HookInteractionKind,
    QuestionInteractionKind,
    AskUserInteractionKind,
    PlanInteractionKind,
]

InteractionOutcome = Literal[
    "answered",
    "expired",
    "cancelled",
    "interrupted",
    "channel_closed",
]


class InteractionResolved(TypedDict):
    """交互请求了结通知。"""

    type: Literal["interaction_resolved"]
    request_id: str
    kind: InteractionKind
    outcome: InteractionOutcome


class _PendingInteractionOptionalFields(TypedDict, total=False):
    expires_at_ms: int
    payload: Any


class PendingInteraction(_PendingInteractionOptionalFields):
    """单条挂起人机交互快照。"""

    request_id: str
    kind: InteractionKind
    summary: str
    created_at_ms: int


class PendingInteractions(TypedDict):
    """`Op::QueryPendingInteractions` 的应答快照。"""

    type: Literal["pending_interactions"]
    session_id: str
    interactions: list[PendingInteraction]


class HookStarted(TypedDict):
    """单个激活钩子开始执行事件。"""

    type: Literal["hook_started"]
    call_id: str
    hook_name: str
    event_kind: str
    at_ms: int


class _HookFinishedOptionalFields(TypedDict, total=False):
    reason: str | None


class HookFinished(_HookFinishedOptionalFields):
    """单个钩子执行结束事件。"""

    type: Literal["hook_finished"]
    call_id: str
    hook_name: str
    event_kind: str
    elapsed_ms: int
    outcome: str


class SteerQueued(TypedDict):
    """引导消息入队事件。"""

    type: Literal["steer_queued"]
    priority: Literal["now", "attachment", "step"]
    item_count: int
    queue_depth: int


class _SteerDrainedOptionalFields(TypedDict, total=False):
    dropped_count: int


class SteerDrained(_SteerDrainedOptionalFields):
    """引导队列在回合边界或步骤边界排空注入事件。"""

    type: Literal["steer_drained"]
    turn_id: str
    boundary: Literal["turn_boundary", "step_boundary"]
    drained_count: int


class SessionTitleUpdated(TypedDict):
    """会话标题已更新事件。"""

    type: Literal["session_title_updated"]
    session_id: str
    title: str
    source: Literal["user", "auto_generated", "plugin"]


class _SessionForkedOptionalFields(TypedDict, total=False):
    fork_turn_id: str | None
    branch_name: str | None
    git_commit_sha: str | None
    restored_files: int


class SessionForked(_SessionForkedOptionalFields):
    """会话分叉完成事件（`Op::ForkAtTurn` 应答）。"""

    type: Literal["session_forked"]
    parent_session_id: str
    child_session_id: str


class _ToolExecutionCancelOptionalFields(TypedDict, total=False):
    reason: Optional[str]


class ToolExecutionCancel(_ToolExecutionCancelOptionalFields):
    """宿主通知取消进行中的远程工具调用。"""

    type: Literal["tool_execution_cancel"]
    call_id: str


class HookInvocationRequest(TypedDict):
    """宿主触发远程钩子的异步回调请求。"""

    type: Literal["hook_invocation_request"]
    invocation_id: str
    hook_name: str
    event_kind: str
    payload: dict[str, Any]


class CustomEvent(TypedDict):
    """开放定制控制面/插件事件。"""

    type: Literal["custom"]
    kind: str
    payload: Any


class SideChannelStarted(TypedDict):
    """side-channel 启动事件。"""

    type: Literal["side_channel_started"]
    kind: Literal["started"]
    id: str
    agent_name: str
    prompt: str
    started_at_ms: int


class _SideChannelFinishedDoneOptionalFields(TypedDict, total=False):
    summary: str | None


class SideChannelFinishedDone(_SideChannelFinishedDoneOptionalFields):
    """side-channel 正常完成形态。"""

    type: Literal["side_channel_finished"]
    kind: Literal["done"]
    id: str
    finished_at_ms: int


class SideChannelFinishedCancelled(TypedDict):
    """side-channel 取消终态。"""

    type: Literal["side_channel_finished"]
    kind: Literal["cancelled"]
    id: str
    finished_at_ms: int


class SideChannelFinishedError(TypedDict):
    """side-channel 错误终态。"""

    type: Literal["side_channel_finished"]
    kind: Literal["error"]
    id: str
    finished_at_ms: int
    message: str


SideChannelFinished = Union[
    SideChannelFinishedDone,
    SideChannelFinishedCancelled,
    SideChannelFinishedError,
]


class SideChannelInfo(TypedDict):
    """side-channel 公开状态条目(camelCase wire 字段)。"""

    id: str
    agentName: str
    prompt: str
    startedAtMs: int
    status: Literal["running", "done", "cancelled", "error"]
    durationMs: int | None


class SideChannelStatus(TypedDict):
    """`query_side_channels` 应答快照。"""

    type: Literal["side_channel_status"]
    channels: list[SideChannelInfo]


class _SubagentProgressOptionalFields(TypedDict, total=False):
    call_id: str | None


class SubagentProgress(_SubagentProgressOptionalFields):
    """子代理运行增量事件。"""

    type: Literal["subagent_progress"]
    child_id: str
    role: str
    kind: Literal["message", "tool_begin", "tool_end"]
    text: str


class _SubagentStatusEntryOptionalFields(TypedDict, total=False):
    finished_at: str | None
    current_tool: str | None
    last_event: str | None


class SubagentStatusEntry(_SubagentStatusEntryOptionalFields):
    """单个子代理状态项。"""

    child_id: str
    role: str
    state: Literal["running", "completed", "failed", "cancelled"]
    started_at: str
    iteration: int
    total_tokens: int


class SubagentStatus(TypedDict):
    """子代理状态快照事件。"""

    type: Literal["subagent_status"]
    children: list[SubagentStatusEntry]


class UnknownEventMsg(TypedDict):
    """协议未识别的 EventMsg 降级形态。"""

    type: str  # type: ignore[misc]


EventMsg = Union[
    SessionConfigured,
    TurnStarted,
    TurnComplete,
    TurnAborted,
    TurnRewound,
    ShutdownComplete,
    SubmissionClosed,
    AgentMessage,
    AgentMessageDelta,
    AgentMessageReset,
    ThinkingDelta,
    TokenCount,
    ToolCallBegin,
    ToolCallArgsDelta,
    ToolCallOutputDelta,
    ToolCallEnd,
    ToolExecutionUncertain,
    TaskBudgetSnapshot,
    BackgroundTaskUpdated,
    ContextComposition,
    InteractionResolved,
    SideChannelStarted,
    SideChannelFinished,
    SideChannelStatus,
    SubagentProgress,
    SubagentStatus,
    ToolExecutionRequest,
    ApprovalRequest,
    AskUserQuestion,
    AskUserInput,
    PermissionBubble,
    ContextCompacted,
    ErrorEvent,
    StreamError,
    ConfigReloaded,
    PromptList,
    PromptSwitched,
    ExtensionsRescanned,
    GuardStats,
    CacheWarming,
    StreamRecovery,
    CollabStarted,
    CollabMessage,
    CollabFinished,
    McpServerStarted,
    McpServerFailed,
    McpToolInvoked,
    McpElicitation,
    LspServerStarted,
    LspServerFailed,
    PlanRequest,
    PlanReady,
    PlanApproved,
    PlanRejected,
    PermissionModeChanged,
    PlanDraftUpdated,
    PlanStep,
    PluginLoaded,
    PluginsConfigured,
    PluginState,
    HookStarted,
    HookFinished,
    SteerQueued,
    SteerDrained,
    SessionTitleUpdated,
    PendingInteractions,
    SessionForked,
    ToolExecutionCancel,
    HookInvocationRequest,
    CustomEvent,
    QuotaExhausted,
    Routing,
    WorkspaceChanges,
    UnknownEventMsg,
]


class Event(TypedDict):
    id: str
    msg: dict[str, Any]


class ToolOutput(TypedDict):
    """工具回执的 wire 格式(`Op::ToolExecutionResponse.output`);四项全部必填。"""

    content: list[ContentBlock]
    is_error: bool
    metadata: dict[str, Any]
    elapsed_ms: int
