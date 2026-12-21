//! Op —— 客户端可向 core 提交的操作。

use serde::{Deserialize, Serialize};

use crate::event_msg::McpElicitationResponse;
use crate::item::{
    PlanApprovalChoice, ReasoningEffortMirror, ReviewDecision, ThreadSettingsOverrides, ToolOutput,
    UserInputItem,
};
use crate::op_prompt::PromptAction;
use crate::question::AskUserAnswer;

/// 用户或系统发起的操作。
///
/// v0 有 6 个 variant;v1.x 加 `EnterPlanMode` / `ExitPlanMode` 两个
/// 共 8 个;v1.x S4 加 `SetEffort` 共 9 个。按协议 §7,新增 variant
/// 是 non-breaking addition。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    /// 用户文本/图像输入,驱动新一轮对话。
    UserInput {
        /// 本轮用户输入项(文本 / 图像 / 技能激活 / 文件引用等)。
        items: Vec<UserInputItem>,
        /// 本轮线程设置覆盖(模型 / 审批策略 / 沙箱策略 / 工具并发上限);
        /// 缺省为全空,即沿用会话配置。
        #[serde(default)]
        thread_settings: ThreadSettingsOverrides,
    },

    /// 手动触发上下文压缩。
    ///
    /// v1.x:`instructions` 为可选的用户附加指示 —— 随本轮强制压缩注入
    /// 摘要 prompt(「## 用户附加指示」段),让 `/compact <focus>` 把摘要
    /// 引向用户关心的部分。`None` = 普通压缩,行为不变(wire 兼容:旧
    /// 客户端 `{"type":"compact"}` 反序列化出 `None`)。
    Compact {
        /// 压缩摘要的附加指示;`None` = 无。
        #[serde(default)]
        instructions: Option<String>,
    },

    /// 中断当前 turn(保留状态,丢弃进行中的流)。
    ///
    /// B3:`child_id = Some(...)` 请求中断特定子 agent(引擎端需
    /// SubagentRuntimeRegistry 支持);`None`(默认) = 中断整个会话(既有行为)。
    Interrupt {
        /// 定向中断的子代理会话号(同 `SubagentStatusSnapshot.child_id`);
        /// `None` = 中断本会话全部在飞 turn。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_id: Option<String>,
    },

    /// 批次十九:回退对话到指定节点(原地回滚)。`to_turn_id = None` 表示回退
    /// 到最近一条 user turn(最常用的「编辑并重发上一条」)。submission_loop
    /// 收到后:**截断 rollout 记录器**(删除该 turn 之后的所有记录,持久化),
    /// 并 emit `TurnRewound` 事件让 TUI 同步裁剪显示。
    Rewind {
        /// 回退目标 turn 的 `TurnId` 字符串,该 turn(含)之后的记录被截断;
        /// `None`(或无法解析为 `TurnId`)= 回退最近一个 turn。
        #[serde(default)]
        to_turn_id: Option<String>,
    },

    /// 优雅关闭线程。
    Shutdown,

    /// 响应之前发出的 ToolApprovalRequest。
    ToolApproval {
        /// 被回复的审批请求 id(即 `ApprovalRequestEvent.request_id`)。
        id: String,
        /// 用户裁决(批准 / 本会话内批准 / 拒绝并附原因)。
        decision: ReviewDecision,
    },

    /// 响应之前发出的 HookApprovalRequest。
    HookApproval {
        /// 被回复的审批请求 id(即 `ApprovalRequestEvent.request_id`)。
        id: String,
        /// 用户裁决(批准 / 本会话内批准 / 拒绝并附原因)。
        decision: ReviewDecision,
    },

    /// v1.x Plan mode:请求进入只读规划阶段。
    ///
    /// 注意这是**请求**而非立即切换——submission loop 收到后
    /// 会 emit `EventMsg::PlanRequest { task }`,等用户在 TUI 弹窗确认
    /// 后才真正把 `PermissionMode` 切到 `Plan`。
    EnterPlanMode {
        /// 规划目标描述(如 `"refactor auth module"`),透传为
        /// `PlanRequestEvent.task` 供用户确认。
        task: String,
    },

    /// v1.x Plan mode:请求退出规划阶段。
    ///
    /// 由 `ExitPlanModeTool` 或 `/exit-plan` slash 触发;submission loop
    /// 会 emit `EventMsg::PlanReady { plan_id, markdown }` 给用户审批,
    /// 审批通过后 `PermissionMode` 切回 `Prompt`,写工具解锁。
    ExitPlanMode,

    /// v1.x Plan mode:TUI 在 plan approval modal 上按 Y/N/A 后回执,
    /// 投递用户决策到对应 `PlanId` 的 waiter。
    ///
    /// `id` 是 `PlanId` 的字符串形式(与 `PlanRequestEvent.task` /
    /// `PlanReadyEvent.plan_id` 一致),由 TUI 从 emit 的 event 中取出后
    /// 回填。
    PlanApproval {
        /// 待审批 plan 的 `PlanId` 字符串(取自 `PlanRequestEvent.plan_id` /
        /// `PlanReadyEvent.plan_id`);无法解析时该回执被丢弃。
        id: String,
        /// 用户审批选择,决定批准后切换到的 `PermissionMode`
        /// (见 [`PlanApprovalChoice`])。
        choice: PlanApprovalChoice,
    },

    /// v1.x S4:切换思考 / reasoning 深度。`submission_loop` 收到后写入
    /// `AgentConfig.effort` 槽,下一轮 `model_call` 构造 `ChatRequest`
    /// 时按当前 effort 选 `ThinkingConfig::OpenAIReasoning { effort }`。
    ///
    /// **设计取舍**:不放在 `Op::UserInput.thread_settings.effort`,因为
    /// `/effort low` slash 不需要等下一条 user prompt 就能切(用户跑了
    /// 5 轮后想调高推理深度,不必再输一句 prompt)。独立 Op 让
    /// `submission_loop` 单点处理 + 立即写入 slot。
    SetEffort {
        /// 目标推理深度档位;下一次 `model_call` 起生效,超出目标模型支持
        /// 上限时由 `zhuye_llm` 能力表在发送前钳制。
        effort: ReasoningEffortMirror,
    },

    /// v1.1.0 P1 #14:用户对 LLM 主动询问(`EventMsg::AskUserQuestion`)的
    /// 结构化回答。`id` 与 `AskUserQuestionEvent.request_id` 配对;
    /// `answers.answers.len() == event.questions.len()`,每题一个 `Answer`
    /// 槽。用户按 Esc 取消时 `answers.answers` 用空 `Answer` 填充,让
    /// LLM 知道"用户没回答"。
    AskUserQuestionResponse {
        /// 与 `AskUserQuestionEvent.request_id` 配对的请求 id。
        id: String,
        /// 结构化答案,每题一个 `Answer` 槽;取消时以空 `Answer` 填充。
        answers: AskUserAnswer,
    },

    /// v1.1.0 P1 #15:用户对 `ask_user` 自由文本询问的回执。`id` 与
    /// `AskUserInputEvent.request_id` 配对;`text` 为用户输入(空字符串
    /// 表示 Esc 取消或未填)。
    AskUserInputResponse {
        /// 与 `AskUserInputEvent.request_id` 配对的请求 id。
        id: String,
        /// 用户输入的明文文本;空串表示 Esc 取消或未填。
        text: String,
    },

    /// MCP server elicitation 回执。`action` 使用服务器协议值
    /// `accept` / `decline` / `cancel`，`content` 仅在 accept 时有值。
    McpElicitationResponse(McpElicitationResponse),

    /// v1.1.0 P1:切换会话级 `PermissionMode`(TUI `/mode` / Shift+Tab)。
    /// `submission_loop` 写入 `AgentConfig.permission_mode` 并 emit
    /// `EventMsg::PermissionModeChanged`。
    SetPermissionMode {
        /// 目标权限模式;旧版 `Bypass` 按 v1.3 安全基线降级为 `Prompt`。
        mode: crate::item::PermissionMode,
    },

    /// v1.1.0 P1:循环切换 `PermissionMode`(TUI 快捷操作)。等价于
    /// `SetPermissionMode { mode: current.next_in_ui_cycle() }`。
    CyclePermissionMode,

    /// v1.2 P1:目标模式。设定目标 + 可选命令校验 + token 预算。
    /// submission_loop 收到后构造 `GoalController` 放入 `NodeContext.goal`,
    /// 后续每轮 turn 结束由 controller 自校验(LM judge)+ 可选命令。
    /// 未完成则把续作文本推进 steering 队列,等下一条 `UserInput` 合并,
    /// 不自行提交新回合。完成则退出。
    EnterGoalMode {
        /// 目标描述(自然语言);每轮结束后交 LLM 自校验是否达成。
        goal: String,
        /// 可选校验命令(经 `sh -c` 执行):LLM 判定达成后还须该命令退出码
        /// 为 0 才算完成。`None` = 仅凭 LLM 自校验。
        #[serde(default)]
        verify_command: Option<String>,
        /// 目标模式累计有效 token 预算（按非缓存输入 + 输出计量），用尽即以
        /// `BudgetLimited` 终止；`None` 表示不设 token 上限（仅受最大轮次、
        /// 3 次重复阻塞与连续无进度熔断保护）。
        #[serde(default)]
        token_budget: Option<u64>,
    },

    /// v1.2 P1:退出目标模式(`/goal clear`)。submission_loop 收到后清空
    /// `NodeContext.goal`,不再产生续作文本。
    ExitGoalMode,

    /// v1.6.1:提示词层管理(`/prompt` slash,TUI/GUI 选择提示词)。
    ///
    /// `action = List` 查询当前可用层与生效层,应答为
    /// `EventMsg::PromptList`;`action = Switch` 运行中重扫提示词库
    /// (用户改了 `.zhuye/prompts/*.md` 后让改动即时生效),应答为
    /// `EventMsg::PromptSwitched`。两者都只动进程级提示词库,不改
    /// model spec —— 提示词按模型自动匹配,刷新的是「层文件集」。
    PromptCommand {
        /// 子命令动作(`List` 查询 / `Switch` 重扫)。
        action: PromptAction,
    },

    /// v1.x:运行时重扫扩展目录。skills / 用户级 commands 此前只能重启
    /// 加载;本 Op 让 `.zhuye/skills/` 的新增 / 修改不重启即生效。
    /// 不开 turn —— 应答 `EventMsg::ExtensionsRescanned` 经
    /// per-submission 通道 + 会话扇出双路送达,与 `PromptCommand` 同款。
    RescanExtensions {
        /// 是否重扫 skills 目录(`.zhuye/skills`,workspace + 用户级;
        /// 插件注入的 skills 不受影响)。
        skills: bool,
        /// 是否重扫用户级 commands 目录（已通过 `CommandsRescanner` 接线）。
        commands: bool,
    },

    /// F01:查询 prompt_guard 裁决统计。不开 turn —— 应答
    /// `EventMsg::GuardStats` 经 per-submission 通道 + 会话扇出双路
    /// 送达,与 `RescanExtensions` 同款。统计含定义侧(外部工具注册
    /// 扫描)与输出侧(工具输出扫描)合并计数;guard 未启用时
    /// `enabled = false` 且计数恒 0。
    QueryGuardStats,

    /// v1.3 SDK:客户端(serve 模式)注册跨语言自定义工具。
    ///
    /// 工具的**实现留在客户端进程**(Python / TS 函数):core 侧为每个
    /// spec 注册一个 `RemoteTool`,LLM 调用时 core emit
    /// `EventMsg::ToolExecutionRequest`,客户端本地执行后以
    /// `Op::ToolExecutionResponse` 回执。serve 进程在 stdin 循环里就地
    /// 处理本 Op(不进 submission_loop)。
    RegisterTools {
        /// 待注册的工具声明;空名或与已有工具撞名的条目被跳过,并以全局
        /// `error` 事件(`tool_name_invalid` / `tool_name_conflict`)回报。
        tools: Vec<RemoteToolSpec>,
    },

    /// v1.3 SDK:客户端对 `EventMsg::ToolExecutionRequest` 的回执,
    /// `call_id` 与请求配对,`output` 为本地执行结果。
    ToolExecutionResponse {
        /// 与 `ToolExecutionRequestEvent.call_id` 配对的调用 id。
        call_id: String,
        /// 客户端本地执行结果;handler 失败时应置 `is_error = true` 回执。
        output: ToolOutput,
    },

    /// v1.4 A2:回合中途转向 —— 对正在跑的回合投喂补充指示或参考资料,
    /// 引擎把它 push 进会话转向队列,由下一次 `pre_loop`(通常是
    /// ToolExec → PreLoop 回环入口)收割注入为用户消息。
    ///
    /// 与 `UserInput` 的区别:`UserInput` 开新 turn;`Steer` 不打断当前
    /// turn,消息在「下一个安全点」进入模型上下文 —— 实现「边跑边改
    /// 需求」。`Now` 优先级是用户中途说话(纯文本直入);`Attachment`
    /// 是参考资料(以 `<system-reminder>` 包裹注入,不冒充直接指令)。
    /// 无在飞 turn 时消息留在队列,下一个 `UserInput` turn 边界合并
    /// (既有行为)。
    Steer {
        /// 转向优先级;缺省为 `Attachment`(按参考资料注入)。
        #[serde(default)]
        priority: crate::item::SteeringPriorityMirror,
        /// 要投喂的输入项(文本 / 图像等),在下一个安全点注入为用户消息。
        items: Vec<UserInputItem>,
    },

    /// v1.4 C1:查询子代理状态(状态中心快照)。`child_id = None` 列出
    /// 全部在飞 + 近期终态子代理;`Some(id)` 只查指定子代理(未知 id 返回
    /// 空列表)。应答为 `EventMsg::SubagentStatus`(per-turn 通道 + 会话
    /// 扇出双路送达)。
    QuerySubagents {
        /// 目标子代理会话号;`None` = 查询全部。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_id: Option<String>,
    },

    /// v1.x:启动 side-channel agent(用户驱动、与主 agent 并发的独立
    /// agent 运行)。引擎经 `SideChannelDriver` 注册并注入 prompt,应答
    /// 为 `EventMsg::SideChannelStarted`(per-turn 通道 + 会话扇出)。
    ///
    /// 与 `Task` 工具的区别:side-channel 由**用户**触发、不阻塞主
    /// 轮次、独立取消令牌、事件不进主历史。driver 未配置(库路径默认)
    /// 时返回 `SideChannelError`。
    StartSideChannel {
        /// agent 定义名(workspace + home agents 目录解析)。
        agent: String,
        /// 初始 prompt。
        prompt: String,
    },

    /// v1.x:取消 side-channel(只触发该 id 的独立令牌,不影响主 agent
    /// 与其它 side-channel)。未知 / 已终态 id → noop(不回错误)。
    CancelSideChannel {
        /// 要取消的 side-channel id(取自 `SideChannelEvent::Started.id`)。
        id: String,
    },

    /// v1.x:查询 side-channel 快照。`id = None` 列出全部;
    /// `Some(id)` 只查指定(未知 id 返回空列表)。应答为
    /// `EventMsg::SideChannelStatus`。
    QuerySideChannels {
        /// 目标 side-channel id;`None` = 列出全部。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },

    /// 主动终止一个正在运行的后台命令/进程任务（如构建长任务），并禁止后续无意义自动唤醒。
    KillBackgroundTask {
        /// 要终止的后台任务 id（如 `bg-...`）。
        task_id: String,
    },

    /// 查询当前会话的插件启用状态与 profile 配置（应答为 `EventMsg::PluginState`）。
    QueryPlugins,

    /// 显式重命名当前会话标题，并写入会话持久化与广播 `EventMsg::SessionTitleUpdated`。
    RenameSession {
        /// 目标会话标题（非空）。
        title: String,
    },

    /// 查询当前会话尚未了结的全部挂起人机交互快照（应答为 `EventMsg::PendingInteractions`）。
    QueryPendingInteractions,

    /// 从历史某一回合边界分叉出独立子会话（可选联动恢复工作区文件快照，应答为 `EventMsg::SessionForked`）。
    ForkAtTurn {
        /// 目标分叉截止的 turn id（含该 turn 全部记录）；`None` 表示从最近一次边界全量分叉。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_turn_id: Option<String>,
        /// 是否同步恢复对应 checkpoint / Git 文件快照到工作区。
        #[serde(default)]
        restore_files: bool,
        /// 可选分叉分支标签（缺省使用时间戳或自动命名）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },

    /// 客户端动态反注册此前注册的远程自定义工具。
    UnregisterTools {
        /// 待反注册的工具名列表（仅允许移除 Remote 源工具）。
        names: Vec<String>,
    },

    /// 远程工具运行期间流式推送的 stdout / stderr 增量片段。
    ToolExecutionOutputDelta {
        /// 配对中的远程工具调用标识 (`call_id`)。
        call_id: String,
        /// 流名称（`"stdout"` 或 `"stderr"`）。
        #[serde(default)]
        stream: String,
        /// 增量文本片段。
        chunk: String,
    },

    /// 客户端注册远程生命周期钩子（实现留在 SDK 客户端，经 `HookInvocationRequest` 异步回呼）。
    RegisterHooks {
        /// 待注册钩子声明列表。
        hooks: Vec<RemoteHookSpec>,
    },

    /// 客户端反注册此前通过 `RegisterHooks` 注册的远程钩子。
    UnregisterHooks {
        /// 待移除的远程钩子名列表。
        names: Vec<String>,
    },

    /// 客户端对 `EventMsg::HookInvocationRequest` 的裁决回执（失败/超时则引擎 fail-closed 拒绝）。
    HookInvocationResponse {
        /// 与 `HookInvocationRequestEvent.invocation_id` 配对的唯一请求标识。
        invocation_id: String,
        /// 与 shell / WASM hook 同口径的 JSON 决策对象（如 `{"decision":"allow"}` / `{"decision":"deny","reason":...}`）。
        decision: serde_json::Value,
    },

    /// 开放定制控制面 Op：按 `custom:<kind>` 或 `custom` 路由到已挂载插件，未认领则广播 `EventMsg::Custom`。
    Custom {
        /// 自定义操作标识（建议 `<namespace>.<action>`）。
        kind: String,
        /// 任意结构化 JSON 载荷。
        #[serde(default)]
        payload: serde_json::Value,
    },

    /// 动态启用或禁用指定插件并刷新 `EventMsg::PluginState`（serve-local 控制面）。
    SetPluginEnabled {
        /// 插件名称或 `<name>@<marketplace>`。
        plugin_id: String,
        /// `true` 启用，`false` 禁用。
        enabled: bool,
    },

    /// 动态更新指定插件的运行期配置对象并热重挂（serve-local 控制面）。
    UpdatePluginConfig {
        /// 目标插件短名或完整 id。
        plugin_name: String,
        /// 配置 JSON 对象。
        config: serde_json::Value,
        /// `true` 整体替换，`false`（默认）按顶层键合并。
        #[serde(default)]
        replace: bool,
    },

    /// 主动触发一次插件运行时热重载（serve-local 控制面）。
    ReloadPlugins {
        /// `true` 立即切换代际，`false`（默认）等待在途回合完成后切换。
        #[serde(default)]
        immediate: bool,
    },

    /// 由 SDK 客户端动态注入或更新一条受控提示词段落（serve-local）。
    RegisterPromptSection {
        /// 唯一段落标识。
        section_id: String,
        /// 注入位置：`"frozen_header"`（默认）或 `"dynamic_reminder"`。
        #[serde(default)]
        placement: String,
        /// 渲染正文。
        content: String,
    },

    /// 移除此前由本会话客户端通过 `RegisterPromptSection` 注入的段落（serve-local）。
    UnregisterPromptSection {
        /// 目标段落标识。
        section_id: String,
    },

    /// 由 SDK 客户端注册纯内存 slash 命令模板（serve-local）。
    RegisterCommands {
        /// 待注册命令声明列表。
        commands: Vec<RemoteCommandSpec>,
    },

    /// 移除此前由本会话客户端通过 `RegisterCommands` 注册的命令（serve-local）。
    UnregisterCommands {
        /// 待移除命令名列表。
        names: Vec<String>,
    },
}

/// SDK 客户端注册的纯内存 slash 命令声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCommandSpec {
    /// 命令名（建议 `<namespace>:<name>` 避免撞名）。
    pub name: String,
    /// 可选单行说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 命令模板正文（支持 `$ARGUMENTS` 与 `$1`..`$9`）。
    pub body: String,
}

/// v1.3 SDK:客户端注册的自定义工具声明(spec 由客户端提供,
/// 实现也在客户端 —— core 侧只持有 `RemoteTool` 适配器)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToolSpec {
    /// 工具名(LLM 看到的调用名;建议 snake_case,避免与内置工具撞名)。
    pub name: String,
    /// 人 / 模型可读的用途描述。
    pub description: String,
    /// 入参 JSON Schema(原样透传给 LLM)。
    pub parameters: serde_json::Value,
}

/// SDK 客户端注册的远程钩子声明。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteHookSpec {
    /// 钩子名称（同进程唯一，建议 `<sdk>.<name>`）。
    pub name: String,
    /// 订阅的钩子事件名清单（如 `["PreToolUse", "Stop"]` 或 `["pre_tool_use"]`）。
    pub events: Vec<String>,
    /// 可选工具名通配符（对工具类事件生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
}

impl Op {
    /// 单文本 UserInput 的便捷构造器。
    pub fn user_input_text(text: impl Into<String>) -> Self {
        Op::UserInput {
            items: vec![UserInputItem::Text { text: text.into() }],
            thread_settings: ThreadSettingsOverrides::default(),
        }
    }

    /// 稳定的字符串判别器(用于测试和日志)。
    pub fn discriminant(&self) -> &'static str {
        match self {
            Op::UserInput { .. } => "user_input",
            Op::Compact { .. } => "compact",
            Op::Interrupt { .. } => "interrupt",
            Op::Rewind { .. } => "rewind",
            Op::Shutdown => "shutdown",
            Op::ToolApproval { .. } => "tool_approval",
            Op::HookApproval { .. } => "hook_approval",
            Op::EnterPlanMode { .. } => "enter_plan_mode",
            Op::ExitPlanMode => "exit_plan_mode",
            Op::PlanApproval { .. } => "plan_approval",
            Op::SetEffort { .. } => "set_effort",
            Op::AskUserQuestionResponse { .. } => "ask_user_question_response",
            Op::AskUserInputResponse { .. } => "ask_user_input_response",
            Op::McpElicitationResponse { .. } => "mcp_elicitation_response",
            Op::SetPermissionMode { .. } => "set_permission_mode",
            Op::CyclePermissionMode => "cycle_permission_mode",
            Op::EnterGoalMode { .. } => "enter_goal_mode",
            Op::ExitGoalMode => "exit_goal_mode",
            Op::PromptCommand { .. } => "prompt_command",
            Op::RescanExtensions { .. } => "rescan_extensions",
            Op::QueryGuardStats => "query_guard_stats",
            Op::RegisterTools { .. } => "register_tools",
            Op::ToolExecutionResponse { .. } => "tool_execution_response",
            Op::Steer { .. } => "steer",
            Op::QuerySubagents { .. } => "query_subagents",
            Op::StartSideChannel { .. } => "start_side_channel",
            Op::CancelSideChannel { .. } => "cancel_side_channel",
            Op::QuerySideChannels { .. } => "query_side_channels",
            Op::KillBackgroundTask { .. } => "kill_background_task",
            Op::QueryPlugins => "query_plugins",
            Op::RenameSession { .. } => "rename_session",
            Op::QueryPendingInteractions => "query_pending_interactions",
            Op::ForkAtTurn { .. } => "fork_at_turn",
            Op::UnregisterTools { .. } => "unregister_tools",
            Op::ToolExecutionOutputDelta { .. } => "tool_execution_output_delta",
            Op::RegisterHooks { .. } => "register_hooks",
            Op::UnregisterHooks { .. } => "unregister_hooks",
            Op::HookInvocationResponse { .. } => "hook_invocation_response",
            Op::Custom { .. } => "custom",
            Op::SetPluginEnabled { .. } => "set_plugin_enabled",
            Op::UpdatePluginConfig { .. } => "update_plugin_config",
            Op::ReloadPlugins { .. } => "reload_plugins",
            Op::RegisterPromptSection { .. } => "register_prompt_section",
            Op::UnregisterPromptSection { .. } => "unregister_prompt_section",
            Op::RegisterCommands { .. } => "register_commands",
            Op::UnregisterCommands { .. } => "unregister_commands",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{ReviewDecision, ThreadSettingsOverrides, UserInputItem};

    #[test]
    fn discriminant_is_stable() {
        assert_eq!(Op::Compact { instructions: None }.discriminant(), "compact");
        assert_eq!(Op::Interrupt { child_id: None }.discriminant(), "interrupt");
        assert_eq!(Op::Shutdown.discriminant(), "shutdown");
        // 批次十九:Op::Rewind discriminant。
        assert_eq!(Op::Rewind { to_turn_id: None }.discriminant(), "rewind");
        assert_eq!(
            Op::Rewind {
                to_turn_id: Some("turn-42".into())
            }
            .discriminant(),
            "rewind"
        );
    }

    #[test]
    fn rewind_serde_roundtrip() {
        let op = Op::Rewind {
            to_turn_id: Some("turn-7".into()),
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: Op = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(back, Op::Rewind { ref to_turn_id } if to_turn_id.as_deref() == Some("turn-7"))
        );
    }

    #[test]
    fn rewind_serde_default_to_turn_id() {
        // `#[serde(default)]` 让缺 to_turn_id 的 JSON 反序列化为 None。
        // Op 是默认 externally-tagged serde,故 Rewind 的 JSON 是
        // {"Rewind":{"to_turn_id":null}} 或省略 → None。
        let op = Op::Rewind { to_turn_id: None };
        let json = serde_json::to_string(&op).unwrap();
        let back: Op = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Op::Rewind { to_turn_id: None }));
    }

    #[test]
    fn serde_roundtrip_user_input() {
        let op = Op::UserInput {
            items: vec![UserInputItem::Text { text: "hi".into() }],
            thread_settings: ThreadSettingsOverrides::default(),
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"user_input""#));
        let back: Op = serde_json::from_str(&json).unwrap();
        assert_eq!(back.discriminant(), "user_input");
    }

    #[test]
    fn serde_roundtrip_tool_approval() {
        let op = Op::ToolApproval {
            id: "abc".into(),
            decision: ReviewDecision::Deny {
                reason: "no".into(),
            },
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: Op = serde_json::from_str(&json).unwrap();
        assert_eq!(back.discriminant(), "tool_approval");
    }

    #[test]
    fn serde_roundtrip_enter_plan_mode() {
        // v1.x: EnterPlanMode { task } 必须能被 serde 识别。
        let op = Op::EnterPlanMode {
            task: "refactor the auth module".into(),
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"enter_plan_mode""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        match back {
            Op::EnterPlanMode { task } => assert_eq!(task, "refactor the auth module"),
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(op.discriminant(), "enter_plan_mode");
    }

    #[test]
    fn serde_roundtrip_exit_plan_mode() {
        // v1.x: ExitPlanMode 是无字段 variant。
        let op = Op::ExitPlanMode;
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"exit_plan_mode""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Op::ExitPlanMode));
        assert_eq!(op.discriminant(), "exit_plan_mode");
    }

    #[test]
    fn serde_roundtrip_plan_approval() {
        // v1.x: Op::PlanApproval { id, choice } —— TUI modal 在 1/2/3
        // 选择后回执的载体(choice 决定批准后的目标 PermissionMode)。
        let op = Op::PlanApproval {
            id: "plan-uuid".into(),
            choice: PlanApprovalChoice::AutoMode,
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"plan_approval""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        assert_eq!(back.discriminant(), "plan_approval");
    }

    #[test]
    fn serde_roundtrip_set_effort() {
        // v1.x S4:Op::SetEffort { effort } —— `/effort low|medium|high`
        // slash 命令的协议载体。所有 3 个 enum variant 都覆盖。
        for effort in [
            crate::item::ReasoningEffortMirror::Low,
            crate::item::ReasoningEffortMirror::Medium,
            crate::item::ReasoningEffortMirror::High,
        ] {
            let op = Op::SetEffort { effort };
            let json = serde_json::to_string(&op).unwrap();
            assert!(json.contains(r#""type":"set_effort""#), "got: {json}");
            let back: Op = serde_json::from_str(&json).unwrap();
            match back {
                Op::SetEffort { effort: e } => assert_eq!(e, effort),
                _ => panic!("wrong variant"),
            }
            assert_eq!(op.discriminant(), "set_effort");
        }
    }

    #[test]
    fn serde_roundtrip_prompt_command() {
        // v1.6.1:Op::PromptCommand { action } —— `/prompt` slash 的协议
        // 载体。List 与 Switch 两个变体都要覆盖。
        for (action, tag) in [
            (crate::op_prompt::PromptAction::List, "list"),
            (
                crate::op_prompt::PromptAction::Switch { layer: None },
                "switch",
            ),
        ] {
            let op = Op::PromptCommand { action };
            let json = serde_json::to_string(&op).unwrap();
            assert!(json.contains(r#""type":"prompt_command""#), "got: {json}");
            assert!(json.contains(tag), "got: {json}");
            let back: Op = serde_json::from_str(&json).unwrap();
            assert_eq!(back.discriminant(), "prompt_command");
        }
    }

    #[test]
    fn serde_roundtrip_ask_user_question_response() {
        // v1.1.0 P1 #14: TUI 在 question modal 上提交答案后,submission
        // loop 收到 `Op::AskUserQuestionResponse { id, answers }`,
        // ApprovalGate 据 `id` 找到 waiter,把 `answers` 发给
        // `AskUserQuestionTool::execute`。
        use crate::question::{Answer, AskUserAnswer};
        let op = Op::AskUserQuestionResponse {
            id: "q-uuid-1".into(),
            answers: AskUserAnswer {
                answers: vec![
                    Answer::single(0).with_custom("prefer async"),
                    Answer::multi(vec![1, 2]),
                ],
            },
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(
            json.contains(r#""type":"ask_user_question_response""#),
            "got: {json}"
        );
        let back: Op = serde_json::from_str(&json).unwrap();
        match back {
            Op::AskUserQuestionResponse { id, answers } => {
                assert_eq!(id, "q-uuid-1");
                assert_eq!(answers.answers.len(), 2);
                assert_eq!(answers.answers[0].selected, vec![0]);
                assert_eq!(answers.answers[0].custom.as_deref(), Some("prefer async"));
                assert_eq!(answers.answers[1].selected, vec![1, 2]);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(op.discriminant(), "ask_user_question_response");
    }

    #[test]
    fn serde_roundtrip_ask_user_question_response_empty() {
        // 用户按 Esc 取消时,answers 用空 Answer 填充。
        use crate::question::AskUserAnswer;
        let op = Op::AskUserQuestionResponse {
            id: "q-cancelled".into(),
            answers: AskUserAnswer::empty(3),
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: Op = serde_json::from_str(&json).unwrap();
        if let Op::AskUserQuestionResponse { id, answers } = back {
            assert_eq!(id, "q-cancelled");
            assert_eq!(answers.answers.len(), 3);
            for a in &answers.answers {
                assert!(a.selected.is_empty());
                assert!(a.custom.is_none());
            }
        } else {
            panic!("wrong variant");
        }
    }

    #[test]
    fn serde_roundtrip_enter_goal_mode() {
        // v1.2 P1:EnterGoalMode { goal, verify_command, token_budget } 来回序列化测试。
        let op = Op::EnterGoalMode {
            goal: "make all tests pass".into(),
            verify_command: Some("cargo test".into()),
            token_budget: Some(100_000),
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"enter_goal_mode""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        match back {
            Op::EnterGoalMode {
                goal,
                verify_command,
                token_budget,
            } => {
                assert_eq!(goal, "make all tests pass");
                assert_eq!(verify_command.as_deref(), Some("cargo test"));
                assert_eq!(token_budget, Some(100_000));
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(op.discriminant(), "enter_goal_mode");
    }

    #[test]
    fn serde_roundtrip_exit_goal_mode() {
        // v1.2 P1: ExitGoalMode 无字段 variant。
        let op = Op::ExitGoalMode;
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"exit_goal_mode""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Op::ExitGoalMode));
        assert_eq!(op.discriminant(), "exit_goal_mode");
    }

    #[test]
    fn serde_roundtrip_register_tools() {
        // v1.3 SDK:RegisterTools 携带 RemoteToolSpec 列表,往返序列化测试。
        let op = Op::RegisterTools {
            tools: vec![RemoteToolSpec {
                name: "get_weather".into(),
                description: "查询城市天气".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"]
                }),
            }],
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"register_tools""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        match back {
            Op::RegisterTools { tools } => {
                assert_eq!(tools.len(), 1);
                assert_eq!(tools[0].name, "get_weather");
                assert_eq!(tools[0].parameters["required"][0], "city");
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(op.discriminant(), "register_tools");
    }

    #[test]
    fn serde_roundtrip_tool_execution_response() {
        // v1.3 SDK:回执携带完整 ToolOutput(与 ToolCallEndEvent.output 同构)。
        let op = Op::ToolExecutionResponse {
            call_id: "call-42".into(),
            output: ToolOutput {
                content: vec![crate::item::ContentBlock::text("sunny")],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 3,
            },
        };
        let json = serde_json::to_string(&op).unwrap();
        assert!(
            json.contains(r#""type":"tool_execution_response""#),
            "got: {json}"
        );
        let back: Op = serde_json::from_str(&json).unwrap();
        match back {
            Op::ToolExecutionResponse { call_id, output } => {
                assert_eq!(call_id, "call-42");
                assert!(!output.is_error);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(op.discriminant(), "tool_execution_response");
    }

    #[test]
    fn enter_goal_mode_defaults_optional_fields() {
        // verify_command / token_budget 缺省 → None(serde default)。
        let j = r#"{"type":"enter_goal_mode","goal":"hi"}"#;
        let back: Op = serde_json::from_str(j).unwrap();
        match back {
            Op::EnterGoalMode {
                verify_command,
                token_budget,
                ..
            } => {
                assert_eq!(verify_command, None);
                assert_eq!(token_budget, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// v1.4 C1:QuerySubagents serde —— child_id 缺省 → None。
    #[test]
    fn serde_roundtrip_query_subagents() {
        let op = Op::QuerySubagents { child_id: None };
        let json = serde_json::to_string(&op).unwrap();
        assert!(json.contains(r#""type":"query_subagents""#), "got: {json}");
        let back: Op = serde_json::from_str(&json).unwrap();
        assert_eq!(back.discriminant(), "query_subagents");

        let op2 = Op::QuerySubagents {
            child_id: Some("c-9".into()),
        };
        let json2 = serde_json::to_string(&op2).unwrap();
        let back2: Op = serde_json::from_str(&json2).unwrap();
        match back2 {
            Op::QuerySubagents { child_id } => assert_eq!(child_id.as_deref(), Some("c-9")),
            other => panic!("wrong variant: {other:?}"),
        }
    }
}

#[cfg(test)]
mod rescan_serde_tests {
    use super::*;

    /// wire 形状锁定:tag=type + 两个 bool 字段,additive 变体不得漂移。
    #[test]
    fn rescan_extensions_serde_roundtrip() {
        let j = r#"{"type":"rescan_extensions","skills":true,"commands":false}"#;
        let op: Op = serde_json::from_str(j).expect("反序列化失败");
        assert!(matches!(
            op,
            Op::RescanExtensions {
                skills: true,
                commands: false
            }
        ));
        let back = serde_json::to_string(&op).unwrap();
        let v: serde_json::Value = serde_json::from_str(&back).unwrap();
        assert_eq!(v["type"], "rescan_extensions");
        assert_eq!(v["skills"], true);
        assert_eq!(v["commands"], false);
    }
}
