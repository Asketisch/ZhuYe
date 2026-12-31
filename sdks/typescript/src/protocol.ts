//! ZhuYe 协议 v0 —— SDK 与 `zhuye serve` 子命令之间的 wire 格式。
//!
//! 协议冻结,新增变体属 non-breaking addition;SDK 解析未知事件时
//! 退到 `UnknownEventMsg` 不抛错,让 Rust 核心升级不破坏下游。

/**
 * Submission 是 client → serve 的一条命令。`id` 用于把随之产生的事件
 * (`Event.id`)关联回原始 Submission。
 */
export interface Submission {
  id: string;
  op: Op;
  client_user_message_id?: string;
}

/** 会话使用的提示词选择策略。 */
export type PromptSelection =
  | { mode: 'default' }
  | { mode: 'auto' }
  | { mode: 'manual'; profile: string };

/**
 * Op —— 客户端可向 core 提交的操作。`type` 字段是判别符,与 Rust
 * `#[serde(tag = "type", rename_all = "snake_case")]` 一致。
 */
export type Op =
  | { type: 'user_input'; items: UserInputItem[]; thread_settings?: ThreadSettings }
  | { type: 'compact'; instructions?: string | null }
  | { type: 'interrupt'; child_id?: string | null }
  | { type: 'rewind'; to_turn_id?: string | null }
  | { type: 'shutdown' }
  | { type: 'tool_approval'; id: string; decision: ReviewDecision }
  | { type: 'hook_approval'; id: string; decision: ReviewDecision }
  | { type: 'enter_plan_mode'; task: string }
  | { type: 'exit_plan_mode' }
  | { type: 'plan_approval'; id: string; choice: PlanApprovalChoice }
  | { type: 'set_effort'; effort: ReasoningEffort }
  | {
      type: 'ask_user_question_response';
      id: string;
      answers: AskUserAnswer;
    }
  | { type: 'ask_user_input_response'; id: string; text: string }
  /** MCP server 交互请求的回执;`content` 的键名取服务端 schema 字段名。 */
  | {
      type: 'mcp_elicitation_response';
      id: string;
      action: 'accept' | 'decline' | 'cancel';
      content?: Record<string, unknown> | null;
    }
  | { type: 'set_permission_mode'; mode: PermissionMode }
  | { type: 'cycle_permission_mode' }
  | { type: 'enter_goal_mode'; goal: string; verify_command?: string | null; token_budget?: number | null }
  | { type: 'exit_goal_mode' }
  /** v1.3 SDK:注册客户端自定义工具(实现留在客户端进程)。 */
  | { type: 'register_tools'; tools: RemoteToolSpec[] }
  /** v1.3 SDK:对 `EventMsg::ToolExecutionRequest` 的回执。 */
  | { type: 'tool_execution_response'; call_id: string; output: ToolOutput }
  /** v1.6.1:提示词层管理(list 查询 / switch 重扫 `.zhuye/prompts`)。 */
  | {
      type: 'prompt_command';
      action: { type: 'list' } | { type: 'switch'; layer?: string | null }
        | { type: 'select'; selection: PromptSelection | null }
        | { type: 'save_default'; selection: PromptSelection };
    }
  /** v1.x:运行时重扫扩展目录(skills 已接线;commands 位回执恒 false)。 */
  | { type: 'rescan_extensions'; skills: boolean; commands: boolean }
  /** F01:查询 prompt_guard 裁决统计(应答 guard_stats)。 */
  | { type: 'query_guard_stats' }
  /** v1.4 A2:回合中途转向 —— 不打断在飞 turn,下一个安全点注入。 */
  | { type: 'steer'; priority?: 'now' | 'attachment' | 'step'; items: UserInputItem[] }
  /** v1.4 C1:查询子代理状态快照(应答 subagent_status)。 */
  | { type: 'query_subagents'; child_id?: string }
  /** v1.x:启动 side-channel agent(用户驱动的并发独立 agent)。 */
  | { type: 'start_side_channel'; agent: string; prompt: string }
  /** v1.x:取消 side-channel(未知 / 已终态 id 为 noop,不回错误)。 */
  | { type: 'cancel_side_channel'; id: string }
  /** v1.x:查询 side-channel 快照(应答 side_channel_status)。 */
  | { type: 'query_side_channels'; id?: string }
  /** 主动终止后台命令/进程任务,并禁止后续无意义自动唤醒。 */
  | { type: 'kill_background_task'; task_id: string }
  /** 查询当前会话生效插件与 profile 快照(应答 plugin_state)。 */
  | { type: 'query_plugins' }
  /** 显式重命名当前会话标题，并持久化与广播 `session_title_updated`。 */
  | { type: 'rename_session'; title: string }
  /** 查询当前会话仍在等待人机应答的全部挂起交互快照(应答 pending_interactions)。 */
  | { type: 'query_pending_interactions' }
  /** 从历史某一回合边界分叉出独立子会话（可选恢复文件快照），应答 `session_forked`。 */
  | { type: 'fork_at_turn'; to_turn_id?: string | null; restore_files?: boolean; label?: string | null }
  /** 动态移除客户端注册的远程自定义工具。 */
  | { type: 'unregister_tools'; names: string[] }
  /** 远程工具运行期间实时上报流式 stdout/stderr 片段。 */
  | { type: 'tool_execution_output_delta'; call_id: string; stream?: 'stdout' | 'stderr' | string; chunk: string }
  /** 客户端注册远程生命周期钩子（实现留在 SDK，宿主发 `hook_invocation_request` 回调）。 */
  | { type: 'register_hooks'; hooks: RemoteHookSpec[] }
  /** 客户端移除此前通过 `register_hooks` 注册的远程钩子。 */
  | { type: 'unregister_hooks'; names: string[] }
  /** 客户端对 `hook_invocation_request` 的 JSON 裁决回执。 */
  | { type: 'hook_invocation_response'; invocation_id: string; decision: Record<string, unknown> }
  /** 开放定制控制面 Op（由插件认领或广播回 `custom` 事件）。 */
  | { type: 'custom'; kind: string; payload?: unknown }
  /** 动态启用或禁用指定插件并广播最新 `plugin_state`（serve-local）。 */
  | { type: 'set_plugin_enabled'; plugin_id: string; enabled: boolean }
  /** 动态更新或合并指定插件的配置对象并热重挂（serve-local）。 */
  | { type: 'update_plugin_config'; plugin_name: string; config: Record<string, unknown>; replace?: boolean }
  /** 主动触发一次插件运行时热重载（serve-local）。 */
  | { type: 'reload_plugins'; immediate?: boolean }
  /** 由客户端注入或更新受控提示词段落（serve-local）。 */
  | { type: 'register_prompt_section'; section_id: string; placement?: 'frozen_header' | 'dynamic_reminder' | string; content: string }
  /** 移除本会话客户端注入的远程提示词段落（serve-local）。 */
  | { type: 'unregister_prompt_section'; section_id: string }
  /** 由客户端注册纯内存 slash 命令模板（serve-local）。 */
  | { type: 'register_commands'; commands: RemoteCommandSpec[] }
  /** 移除本会话客户端注册的纯内存 slash 命令（serve-local）。 */
  | { type: 'unregister_commands'; names: string[] };

export interface RemoteCommandSpec {
  name: string;
  description?: string | null;
  body: string;
}

export interface RemoteHookSpec {
  name: string;
  events: string[];
  matcher?: string | null;
}

export interface FileRange {
  start_line: number;
  end_line: number;
}

export type UserInputItem =
  | { type: 'text'; text: string }
  | { type: 'image'; data: number[] | string; mime_type: string }
  | { type: 'local_image'; path: string }
  | { type: 'skill'; name: string; args?: unknown }
  | { type: 'file'; path: string; range?: FileRange | null }
  | { type: 'question_answer'; request_id: string; answers: AskUserAnswer };

export type ResponseFormat =
  | { kind: 'text' }
  | { kind: 'json_object' }
  | {
      kind: 'json_schema';
      name: string;
      schema: Record<string, unknown>;
      strict?: boolean;
    };

export interface ThreadSettings {
  /** @deprecated 服务端不读取此字段;请使用 set_effort Op。 */
  effort?: ReasoningEffort | null;
  /** @deprecated 服务端不读取此字段;请使用 set_permission_mode Op。 */
  permission_mode?: PermissionMode | null;
  model?: string | null;
  approval_policy?: 'auto' | 'prompt' | 'deny' | 'auto_approve' | 'full_access' | null;
  sandbox_policy?: 'workspace_only' | 'os_sandbox' | 'full_access' | null;
  max_tool_concurrency?: number | null;
  response_format?: ResponseFormat | null;
}

// v1.10+ 思考强度档位:xhigh / max / ultra(不同模型族上限不同,由引擎按模型钳制)
export type ReasoningEffort = 'low' | 'medium' | 'high' | 'xhigh' | 'max' | 'ultra';

export type PermissionMode = 'auto' | 'prompt' | 'plan' | 'deny' | 'bubble';

export type PlanApprovalChoice =
  | 'auto_mode'
  | 'manual_approve'
  | 'revise';

/**
 * `ReviewDecision` 的 wire 形态(serde snake_case)。
 *
 * 注意是**扁平**结构而非 tagged 对象:`Approve` / `ApproveForSession`
 * 序列化为裸字符串 `"approve"` / `"approve_for_session"`,
 * `ApproveEdited` / `Deny` / `RejectForSession` 序列化为
 * `{"approve_edited":{"edited_args":...}}` / `{"deny":{"reason":...}}` /
 * `{"reject_for_session":{"reason":...}}`。旧版误写成
 * `{type:'approve'}`,服务端无法反序列化,审批会永久挂起(v1.3 修复)。
 */
export type ReviewDecision =
  | 'approve'
  | 'approve_for_session'
  | { approve_edited: { edited_args: Record<string, unknown> } }
  | { deny: { reason: string } }
  | { reject_for_session: { reason: string } };

export interface AskUserAnswer {
  answers: Answer[];
}
export interface Answer {
  selected: number[];
  custom?: string | null;
}

/** v1.3 SDK:客户端自定义工具声明。 */
export interface RemoteToolSpec {
  name: string;
  description: string;
  /** JSON Schema 对象。 */
  parameters: Record<string, unknown>;
}

/** v1.3 SDK:远程工具执行结果(回执 wire 格式;四项全部必填)。 */
export interface ToolOutput {
  content: ContentBlock[];
  is_error: boolean;
  metadata: Record<string, unknown>;
  elapsed_ms: number;
}

export type ContentBlock =
  | { type: 'text'; text: string }
  | { type: 'image'; data: number[]; mime_type: string }
  | { type: 'diff'; unified_diff: string }
  | { type: 'tool_use'; id: string; name: string; args: unknown }
  | { type: 'tool_result'; call_id: string; output: ToolOutput };

/**
 * Event —— core → client 的状态单元。`id` 与 `Submission.id` 对齐;
 * 不绑定 Submission 时(如 `session_configured` / `shutdown_complete`)
 * 取 `EVENT_ID_NONE`(空字符串)。
 */
export interface Event {
  id: string;
  msg: EventMsg;
}

export const EVENT_ID_NONE = '';

/**
 * 已知 EventMsg 变体的联合。未知变体降为 `UnknownEventMsg`(让 Rust
 * 核心新增变体时下游仍能解析)。
 */
export type EventMsg =
  | SessionConfigured
  | TurnStarted
  | TurnComplete
  | TurnAborted
  | TurnRewound
  | ShutdownComplete
  | SubmissionClosed
  | AgentMessage
  | AgentMessageDelta
  | AgentMessageReset
  | ThinkingDelta
  | TokenCount
  | ToolCallBegin
  | ToolCallArgsDelta
  | ToolCallOutputDelta
  | ToolCallEnd
  | ToolExecutionUncertain
  | TaskBudgetSnapshot
  | BackgroundTaskUpdated
  | ContextComposition
  | InteractionResolved
  | SideChannelStarted
  | SideChannelFinished
  | SideChannelStatus
  | SubagentProgress
  | SubagentStatus
  | ToolExecutionRequest
  | ApprovalRequest
  | AskUserQuestion
  | AskUserInput
  | PermissionBubble
  | ContextCompacted
  | ErrorEvent
  | StreamError
  | ConfigReloaded
  | PromptList
  | PromptSwitched
  | ExtensionsRescanned
  | GuardStats
  | CacheWarming
  | StreamRecovery
  | CollabStarted
  | CollabMessage
  | CollabFinished
  | McpServerStarted
  | McpServerFailed
  | McpToolInvoked
  | McpElicitation
  | LspServerStarted
  | LspServerFailed
  | PlanRequest
  | PlanReady
  | PlanApproved
  | PlanRejected
  | PermissionModeChanged
  | PlanDraftUpdated
  | PlanStep
  | PluginLoaded
  | PluginsConfigured
  | PluginState
  | HookStarted
  | HookFinished
  | SteerQueued
  | SteerDrained
  | SessionTitleUpdated
  | PendingInteractions
  | SessionForked
  | ToolExecutionCancel
  | HookInvocationRequest
  | CustomEvent
  | QuotaExhausted
  | Routing
  | WorkspaceChanges
  | UnknownEventMsg;

export interface SessionConfigured {
  type: 'session_configured';
  session_id: string;
  model: string;
  provider: string;
  approval_policy: 'auto' | 'prompt' | 'deny' | 'auto_approve' | 'full_access';
  sandbox_policy: 'workspace_only' | 'os_sandbox' | 'full_access';
  context_window_size?: number | null;
  protocol_version?: number;
  capabilities?: string[];
}

export interface TurnStarted {
  type: 'turn_started';
  turn_id: string;
  user_message_id?: string | null;
}

export interface TurnComplete {
  type: 'turn_complete';
  turn_id: string;
  status: 'success' | 'max_iterations' | 'stopped' | 'token_budget_exceeded';
  usage: TokenUsage;
  has_pending_continuation?: boolean;
}

export interface TurnAborted {
  type: 'turn_aborted';
  turn_id: string;
  reason: AbortReason;
}

export type AbortReason =
  | { type: 'user_interrupt' }
  | { type: 'shutdown' }
  | { type: 'error'; code: string; message: string };

export interface TurnRewound {
  type: 'turn_rewound';
  to_turn_id: string | null;
  truncated_after: number;
}

export interface ShutdownComplete {
  type: 'shutdown_complete';
}

/**
 * v1.3 SDK:某条 submission 的 per-turn 通道已排空(该 submission 在
 * core 处理完毕,不会再有任何事件)。`Event.id` 携带对应 submission id。
 * serve 在 drain task 结束时发出;非 turn 操作(compact / rewind / 权限
 * 模式切换 / goal 等)没有 `turn_complete` 之类的终态事件,`submit()`
 * 迭代器靠本事件收尾,否则会永久挂起。
 */
export interface SubmissionClosed {
  type: 'submission_closed';
}

export interface AgentMessage {
  type: 'agent_message';
  text: string;
}

export interface AgentMessageDelta {
  type: 'agent_message_delta';
  delta: string;
}

/**
 * v1.10:本 turn 流式 assistant 输出被重置 —— 模型调用失败将自动重试,
 * 客户端应清空该 turn 正在流式生成的消息缓冲(文本 / thinking / 未
 * 完成的工具调用),等待重试的全新输出,防止两次输出拼接。
 */
export interface AgentMessageReset {
  type: 'agent_message_reset';
  reason_code: string;
  retry_in_ms: number;
}

export interface ThinkingDelta {
  type: 'thinking_delta';
  delta: string;
  kind?: 'raw' | 'summary';
}

export interface TokenCount {
  type: 'token_count';
  input_tokens: number;
  output_tokens: number;
  cached_tokens?: number;
  cache_write_tokens?: number;
  total_tokens?: number;
  provider?: string;
  credential_label?: string;
  model?: string | null;
  cost_usd?: number | null;
  /**
   * True = 本回合累计(引擎回合收尾补发);缺省 = 单次调用。
   * 两者不可一并累计,否则会话总量与费用翻倍。
   */
  turn_total?: boolean;
}

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  cached_tokens?: number;
  cache_write_tokens?: number;
  total_tokens: number;
}

export interface ToolCallBegin {
  type: 'tool_call_begin';
  call_id: string;
  tool_name: string;
  args: Record<string, unknown>;
  child_id?: string | null;
}

/**
 * v1.5:模型生成工具参数期间的原始 JSON 片段(逐段转发)。
 *
 * 与 `tool_call_begin` 的 `call_id` 对应同一通调用;客户端把各片段按
 * 到达顺序拼接即得完整参数 JSON。additive 变体 —— 老客户端按未知
 * `type` 忽略即可。
 */
export interface ToolCallArgsDelta {
  type: 'tool_call_args_delta';
  call_id: string;
  delta: string;
}

/** 工具执行期间的输出预览,最终结果以 tool_call_end 为准。 */
export interface ToolCallOutputDelta {
  type: 'tool_call_output_delta';
  call_id: string;
  delta: string;
  is_stderr: boolean;
}

export interface ToolCallEnd {
  type: 'tool_call_end';
  call_id: string;
  output: ToolOutput;
  is_error: boolean;
  elapsed_ms: number;
  child_id?: string | null;
  args?: Record<string, unknown> | null;
  tool_name?: string | null;
}

/** 恢复时工具执行结果未知;调用可能已产生副作用。 */
export interface ToolExecutionUncertain {
  type: 'tool_execution_uncertain';
  session_id: string;
  turn_id: string;
  call_id: string;
  tool_name: string;
}

/** 任务树预算的时点快照;同一 task_id 的快照不可相加。 */
export interface TaskBudgetSnapshot {
  type: 'task_budget_snapshot';
  task_id: string;
  turn_id: string;
  estimated_tokens: number;
  actual_tokens: number;
  reserved_tokens: number;
  unknown_estimated_tokens: number;
  unknown_calls: number;
  estimate_overrun_tokens: number;
  dispatched_subagents: number;
}

/** 后台进程状态变化:启动 / 完成 / 失败 / 被终止。 */
export interface BackgroundTaskUpdated {
  type: 'background_task_updated';
  task_id: string;
  kind: string;
  command: string;
  status: 'pending' | 'running' | 'completed' | 'failed' | 'killed';
  /** 尚未退出或被信号中断时缺席。 */
  exit_code?: number;
  elapsed_ms: number;
  /** 输出尾部截断摘要。 */
  output_preview?: string;
  /** 终态是否触发空闲期自动唤醒 LLM 续跑;缺省 false。 */
  auto_wake?: boolean;
}

/** v1.3 SDK:请求客户端执行其注册的远程工具。 */
export interface ToolExecutionRequest {
  type: 'tool_execution_request';
  call_id: string;
  tool: string;
  args: Record<string, unknown>;
}

export interface ApprovalRequest {
  type: 'approval_request';
  request_id: string;
  kind: ApprovalKind;
  risk: 'low' | 'medium' | 'high';
  source_role?: string;
  source_session_id?: string;
}

export type ApprovalKind =
  | { type: 'tool'; tool_name: string; args: Record<string, unknown> }
  | { type: 'hook'; hook_name: string; decision_preview: string }
  | { type: 'plan'; plan_id: string; summary: string };

export interface AskUserQuestion {
  type: 'ask_user_question';
  request_id: string;
  questions: Question[];
}

export interface Question {
  header: string;
  question: string;
  options: QuestionOption[];
  multi_select?: boolean;
}

export interface QuestionOption {
  label: string;
  description: string;
  preview?: string;
}

export interface AskUserInput {
  type: 'ask_user_input';
  request_id: string;
  prompt: string;
  secret?: boolean;
  placeholder?: string | null;
}

export interface PermissionBubble {
  type: 'permission_bubble';
  tool_name: string;
  args_preview?: string | null;
  risk: 'low' | 'medium' | 'high';
}

export interface ContextCompacted {
  type: 'context_compacted';
  strategy: 'noop' | 'microcompact' | 'smart_prune' | 'll_m_summarize';
  removed_messages?: number;
  before_tokens?: number;
  after_tokens?: number;
}

export interface ErrorEvent {
  type: 'error';
  code: string;
  message: string;
  details?: Record<string, unknown>;
}

export interface TriedCredential {
  label: string;
  outcome: string;
}

export interface StreamError {
  type: 'stream_error';
  code: string;
  message: string;
  retry_in_ms: number;
  provider?: string | null;
  credential_label?: string | null;
  tried?: TriedCredential[];
}

export interface ConfigReloaded {
  type: 'config_reloaded';
  path: string;
  sections_changed: string[];
  at: number;
}

export interface ExtensionsRescanned {
  type: 'extensions_rescanned';
  skills?: number;
  commands?: boolean;
}

/** F01:`query_guard_stats` 的应答 —— prompt_guard 裁决统计快照。 */
export interface GuardStats {
  type: 'guard_stats';
  enabled: boolean;
  definitions_blocked: number;
  definitions_reviewed: number;
  outputs_blocked: number;
  outputs_reviewed: number;
}

/** v1.x:prompt cache 保温(cache warming)状态事件 —— 引擎主动推,无对应
 * Op(镜像 context_composition 形态)。默认关闭([cache_warming] enabled),
 * 开启后可用 warm_cached_tokens 与后续 token_count.cached_tokens 对照验证
 * 保温收益。reason ∈ no_economics / no_cache_hits / below_threshold /
 * window_exhausted / stale / replay_failed 等。 */
export interface CacheWarming {
  type: 'cache_warming';
  action: 'scheduled' | 'executed' | 'skipped' | 'cancelled';
  phase: 'turn' | 'idle';
  reason?: string;
  prompt_tokens?: number;
  warm_cached_tokens?: number;
  warm_cost_usd?: number;
  expected_savings_usd?: number;
  model?: string;
  /** UNIX 秒。 */
  at: number;
}

/** v1.x:流锚点恢复事件族(四个变体共享载荷,type 区分)——
 * started / anchor_selected / tail_discarded / retry_started。
 * 可观察诊断事件,不改变 stream_error / agent_message_reset 语义。 */
export interface StreamRecovery {
  type:
    | 'stream_recovery_started'
    | 'stream_recovery_anchor_selected'
    | 'stream_recovery_tail_discarded'
    | 'stream_recovery_retry_started';
  attempt: number;
  reason_code: string;
  transient?: string;
  anchor?: string;
  discarded_text_chars?: number;
  discarded_thinking_chars?: number;
  retry_in_ms?: number;
}

export interface CollabStarted {
  type: 'collab_started';
  id: string;
  participants: string[];
  mode: string;
}

export interface CollabMessage {
  type: 'collab_message';
  id: string;
  from: string;
  kind: string;
  content: string;
  round: number;
  token_usage?: TokenUsage | null;
}

export interface CollabFinished {
  type: 'collab_finished';
  id: string;
  outcome: string;
  rounds: number;
}

export interface McpServerStarted {
  type: 'mcp_server_started';
  server: string;
  tool_count: number;
  tool_names?: string[];
  transport?: string;
}

export interface McpServerFailed {
  type: 'mcp_server_failed';
  server: string;
  error: string;
  will_retry: boolean;
}

export interface McpToolInvoked {
  type: 'mcp_tool_invoked';
  server: string;
  tool: string;
  call_id: string;
}

export type McpElicitationFieldKind =
  | { type: 'text'; secret: boolean }
  | { type: 'number'; integer: boolean }
  | { type: 'boolean' }
  | { type: 'enum'; options: string[]; multi: boolean };

export interface McpElicitationField {
  /** 回执 `content` 里使用的键名(服务端 schema 属性名)。 */
  name: string;
  title?: string;
  description?: string;
  required: boolean;
  kind: McpElicitationFieldKind;
}

export type McpElicitationKind =
  | { type: 'form'; fields: McpElicitationField[] }
  | { type: 'link'; url: string };

/** MCP server 向宿主请求用户输入;用 `mcp_elicitation_response` 回执。 */
export interface McpElicitation {
  type: 'mcp_elicitation';
  request_id: string;
  server: string;
  message: string;
  kind: McpElicitationKind;
}

export interface LspServerStarted {
  type: 'lsp_server_started';
  server: string;
  methods: string[];
  language_ids: string[];
}

export interface LspServerFailed {
  type: 'lsp_server_failed';
  server: string;
  error: string;
  will_retry: boolean;
}

export interface PlanRequest {
  type: 'plan_request';
  plan_id: string;
  task: string;
}

export interface PlanReady {
  type: 'plan_ready';
  plan_id: string;
  markdown: string;
  path?: string | null;
}

export interface PlanApproved {
  type: 'plan_approved';
  plan_id: string;
}

export interface PlanRejected {
  type: 'plan_rejected';
  plan_id: string;
  reason?: string | null;
}

export interface PermissionModeChanged {
  type: 'permission_mode_changed';
  from: PermissionMode;
  to: PermissionMode;
}

export interface PlanDraftUpdated {
  type: 'plan_draft_updated';
  draft_id: string;
  markdown: string;
  path?: string | null;
}

export interface PlanStep {
  type: 'plan_step';
  plan_id: string;
  index: number;
  total: number;
  status: 'pending' | 'in_progress' | 'done' | 'skipped';
  title?: string | null;
}

/** 插件装配预设档位。 */
export type PluginProfile = 'standard' | 'pure';

/** 单个内置插件的当前启用状态。 */
export interface BundledPluginStatus {
  name: string;
  default_enabled: boolean;
  enabled: boolean;
  disabled_explicitly: boolean;
}

/** 桌面端受控插件 UI 槽位类型。 */
export type PluginUiSlot =
  | 'extension_center'
  | 'composer_menu'
  | 'telemetry_tab'
  | 'sidebar_panel'
  | 'status_bar'
  | 'command_palette'
  | 'tool_result_card'
  | 'settings_panel';

/** 单个受控 UI 槽位条目声明。 */
export interface PluginUiHintEntry {
  id: string;
  slot: PluginUiSlot;
  label: string;
  description?: string;
  command?: string;
}

/** 单个插件上报的一组受控 UI 槽位提示。 */
export interface PluginUiHintContribution {
  plugin: string;
  entries: PluginUiHintEntry[];
}

/** 会话握手阶段广播的插件能力与 profile 快照。 */
export interface PluginsConfigured {
  type: 'plugins_configured';
  profile: string;
  active_plugins: string[];
  disabled_plugins: string[];
  bundled_plugins?: BundledPluginStatus[];
  ui_hints?: PluginUiHintContribution[];
}

/** 响应 `Op::QueryPlugins` 返回的插件状态快照。 */
export interface PluginState {
  type: 'plugin_state';
  profile: string;
  active_plugins: string[];
  disabled_plugins: string[];
  bundled_plugins?: BundledPluginStatus[];
  ui_hints?: PluginUiHintContribution[];
}

export interface PluginLoaded {
  type: 'plugin_loaded';
  plugin: string;
  scope: string;
  version: string;
  skill_count: number;
  command_count: number;
}

export interface QuotaExhausted {
  type: 'quota_exhausted';
  provider: string;
  label: string;
  used_tokens: number;
  max_tokens: number;
  window_ends_secs: number;
}

export interface Routing {
  type: 'routing';
  kind:
    | 'switched'
    | 'failed_over'
    | 'cooldown_started'
    | 'cooldown_cleared'
    | 'spec_fallback'
    | 'group_drained';
  role: string;
  from_credential?: string | null;
  to_credential?: string | null;
  reason: string;
  cooldown_until_ms?: number | null;
}

export interface ContextCompositionCategory {
  id: string;
  tokens: number;
}

export interface ContextComposition {
  type: 'context_composition';
  categories: ContextCompositionCategory[];
}

export type InteractionKind =
  | { type: 'tool'; tool_name: string }
  | { type: 'hook'; hook_name: string }
  | { type: 'question' }
  | { type: 'ask_user' }
  | { type: 'plan'; plan_id: string };

export type InteractionOutcome =
  | 'answered'
  | 'expired'
  | 'cancelled'
  | 'interrupted'
  | 'channel_closed';

export interface InteractionResolved {
  type: 'interaction_resolved';
  request_id: string;
  kind: InteractionKind;
  outcome: InteractionOutcome;
}

export interface PendingInteraction {
  request_id: string;
  kind: InteractionKind;
  summary: string;
  created_at_ms: number;
  expires_at_ms?: number | null;
  payload?: unknown;
}

export interface PendingInteractions {
  type: 'pending_interactions';
  session_id: string;
  interactions: PendingInteraction[];
}

export interface HookStarted {
  type: 'hook_started';
  call_id: string;
  hook_name: string;
  event_kind: string;
  at_ms: number;
}

export interface HookFinished {
  type: 'hook_finished';
  call_id: string;
  hook_name: string;
  event_kind: string;
  elapsed_ms: number;
  outcome: string;
  reason?: string | null;
}

export interface SteerQueued {
  type: 'steer_queued';
  priority: 'now' | 'attachment' | 'step';
  item_count: number;
  queue_depth: number;
}

export interface SteerDrained {
  type: 'steer_drained';
  turn_id: string;
  boundary: 'turn_boundary' | 'step_boundary';
  drained_count: number;
  dropped_count?: number;
}

export interface SessionTitleUpdated {
  type: 'session_title_updated';
  session_id: string;
  title: string;
  source: 'user' | 'auto_generated' | 'plugin';
}

export interface SessionForked {
  type: 'session_forked';
  parent_session_id: string;
  child_session_id: string;
  fork_turn_id?: string | null;
  branch_name?: string | null;
  git_commit_sha?: string | null;
  restored_files?: number;
}

export interface ToolExecutionCancel {
  type: 'tool_execution_cancel';
  call_id: string;
  reason?: string | null;
}

export interface HookInvocationRequest {
  type: 'hook_invocation_request';
  invocation_id: string;
  hook_name: string;
  event_kind: string;
  payload: Record<string, unknown>;
}

export interface CustomEvent {
  type: 'custom';
  kind: string;
  payload: unknown;
}

export interface SideChannelStarted {
  type: 'side_channel_started';
  kind: 'started';
  id: string;
  agent_name: string;
  prompt: string;
  started_at_ms: number;
}

export type SideChannelFinished =
  | {
      type: 'side_channel_finished';
      kind: 'done';
      id: string;
      finished_at_ms: number;
      summary?: string | null;
    }
  | {
      type: 'side_channel_finished';
      kind: 'cancelled';
      id: string;
      finished_at_ms: number;
    }
  | {
      type: 'side_channel_finished';
      kind: 'error';
      id: string;
      finished_at_ms: number;
      message: string;
    };

export interface SideChannelInfo {
  id: string;
  agentName: string;
  prompt: string;
  startedAtMs: number;
  status: 'running' | 'done' | 'cancelled' | 'error';
  durationMs: number | null;
}

export interface SideChannelStatus {
  type: 'side_channel_status';
  channels: SideChannelInfo[];
}

export interface SubagentProgress {
  type: 'subagent_progress';
  child_id: string;
  role: string;
  kind: 'message' | 'tool_begin' | 'tool_end';
  text: string;
  call_id?: string | null;
}

export interface SubagentStatusEntry {
  child_id: string;
  role: string;
  state: 'running' | 'completed' | 'failed' | 'cancelled';
  started_at: string;
  finished_at?: string | null;
  iteration: number;
  current_tool?: string | null;
  total_tokens: number;
  last_event?: string | null;
}

export interface SubagentStatus {
  type: 'subagent_status';
  children: SubagentStatusEntry[];
}

export interface UnknownEventMsg {
  type: string;
  [k: string]: unknown;
}

export interface PromptVariantRef {
  id: string;
  label: string;
}

export interface PromptGroup {
  id: string;
  label: string;
  family_layer?: string;
  variants: PromptVariantRef[];
}

/** 提示词选择查询结果。 */
export interface PromptList {
  type: 'prompt_list';
  available: string[];
  current_spec: string;
  active_layers: string[];
  selection?: PromptSelection;
  profile?: string;
  fallback_reason?: string;
  groups?: PromptGroup[];
}

/** 提示词重扫或选择结果。 */
export interface PromptSwitched {
  type: 'prompt_switched';
  action: string;
  active_layers: string[];
  selection?: PromptSelection;
  profile?: string;
  fallback_reason?: string;
}

export interface WorkspaceChangeFile {
  path: string;
  kind: 'added' | 'modified' | 'deleted' | 'renamed';
  added_lines: number;
  deleted_lines: number;
  presented: boolean;
  diff_preview?: string | null;
}

/** 回合收尾的工作区变更与显式交付物摘要。 */
export interface WorkspaceChanges {
  type: 'workspace_changes';
  turn_id: string;
  workspace: string;
  files: WorkspaceChangeFile[];
  total_added: number;
  total_deleted: number;
  presented_files?: string[];
}
