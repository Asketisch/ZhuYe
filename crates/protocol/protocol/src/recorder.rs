//! Rollout 录制契约(M5)。
//!
//! `core` 在每个值得记录的事件上 emit `RolloutRecord`,由某个
//! `RolloutRecorder` 实现负责持久化。trait 放在 `protocol`,这样
//! `core` 可持有 `Option<Arc<dyn RolloutRecorder>>` 而无需依赖
//! `rollout`(否则会引入 `core ↔ rollout` 循环依赖)。
//!
//! 具体的 `JsonlRolloutWriter` 实现位于 `rollout` crate;
//! 测试与短期运行可使用 `NullRecorder`。

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::TokenUsage;
use crate::item::{PermissionMode, PlanId, ThreadId, TurnId};

/// 标识持久化消息来自对话的哪一方。
///
/// 故意保持最小化 —— `content` 负载以 `serde_json::Value` 承载实际数据,
/// 更丰富的结构体留在 `core` 中。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// 系统消息。
    System,
    /// 用户输入。
    User,
    /// 助手(模型)输出。
    Assistant,
    /// 工具结果。
    Tool,
}

/// v1.x:记忆访问操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOp {
    /// 检索注入(pre_loop 每轮迭代把相关记忆拼进 system prompt)。
    Read,
    /// 固化写入(compact 的 LLM 摘要成功后把提取的事实 append 进
    /// MEMORY.md)。
    Write,
}

/// 工具执行记录的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionPhase {
    /// 工具实际执行前已写入开始记录。
    Started,
    /// 工具已返回;是否报错由记录的 `is_error` 指示。
    Completed,
    /// 等待超时,无法确认工具副作用的最终状态。
    Unknown,
}

/// CLI `resume` 流与会话索引用到的轻量会话元数据。`message_count` 在每条
/// 记录写入时延迟更新。
///
/// v1.x: 新增 `input_tokens` / `output_tokens` / `total_tokens` /
/// `cost_usd` 四个字段,从每条 `RolloutRecord::TokenCount` 聚合。
/// 因 `cost_usd: Option<f64>` 而 `f64` 不实现 `Eq`,这里不再 derive
/// `Eq`(保留 `PartialEq`,足以满足 `assert_eq!`)。本类型从不作为
/// `HashMap` / `HashSet` 的 key(只作 value),移除 `Eq` 不影响任何调用方。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// 会话 ID(同 `SessionMeta.session_id`)。
    pub session_id: ThreadId,
    /// 会话级模型 spec(同 `SessionMeta.model`,如 `"openai/gpt-4o"`)。
    pub model: String,
    /// 会话开始时间(UTC,同 `SessionMeta.started_at`)。
    pub started_at: DateTime<Utc>,
    /// 记录条数:JSONL 非空行数扣除 `SessionMeta` 行(计全部记录类型,
    /// 不限于 `Message`)。
    pub message_count: usize,
    /// v1.x:会话标题(从首条 User 消息预览生成,见
    /// [`derive_title`])。`None` = 无首条 user 文本(空会话 / 旧文件)。
    /// 用户 `/rename` 的自定义名优先级更高 —— 展示标题请用
    /// `zhuye_rollout::index::resolve_display_title`(框架侧统一合并
    /// `_names/<id>.name` 与本字段,客户端不再各自实现)。
    /// `#[serde(default)]` 保证旧 JSONL / 旧 reader 反序列化不破。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// v1.x: 整 session 累计 input tokens(聚合自 `RolloutRecord::TokenCount`)。
    /// 旧 session jsonl 中无 TokenCount 记录 → 反序列化为 0。
    #[serde(default)]
    pub input_tokens: u64,
    /// v1.x: 整 session 累计 output tokens。
    #[serde(default)]
    pub output_tokens: u64,
    /// v1.x: 整 session 累计 total tokens(= input + output;cached /
    /// cache_write 是 input 子集,刻意不重复加)。`u64` 防长会话溢出。
    #[serde(default)]
    pub total_tokens: u64,
    /// v1.x: 整 session 累计 USD cost(从每条 TokenCount 的 cost_usd 求和)。
    /// `None` = 没有 TokenCount 记录,或 model 不在 pricing 表里。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// v1.x: 会话归属工作区(绝对路径)。`None` = 旧 session / CLI 创建未指定。
    /// 旧 JSONL 反序列化为 `None`(#[serde(default)]),前端按 "未归属" 展示
    /// 且不进入任何工作区视图。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// v1.12:子代理会话的父会话 ID;`None` = 主会话。桌面侧栏据它把
    /// 子会话挂在父会话下缩进展示,不进顶层列表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<ThreadId>,
}

/// 一条在线程 JSONL rollout 中持久化的事件。
///
/// 以 serde tagged union 形式序列化(`{"type": "...", ...}`),
/// 让外部工具可直接用 `jq` 处理文件而无需解析完整 Rust 枚举。
///
/// v1.x: 新增 `TokenCount` 变体携带 `cost_usd: Option<f64>`,导致 `f64`
/// 进入该 enum,故不再 derive `Eq`(保留 `PartialEq` 已足够)。本枚举从不
/// 作为 map/set key,移除 `Eq` 不破坏任何调用方。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RolloutRecord {
    /// 会话提示词选择覆盖；空值表示跟随共享默认。
    PromptSelectionChanged {
        /// 用户指定的会话覆盖。
        selection: Option<crate::PromptSelection>,
    },
    /// 每个线程恰好发送一次,先于所有其它记录。
    SessionMeta {
        /// 会话 ID;与 `SessionConfigured.session_id` 及 JSONL 文件名一致。
        session_id: ThreadId,
        /// 会话启动时的模型 spec(如 `"openai/gpt-4o"`)。
        model: String,
        /// 会话开始时间(UTC)。
        started_at: DateTime<Utc>,
        /// v1.x: 会话归属工作区(绝对路径)。`None` = 旧文件 / CLI 创建未指定。
        /// 旧 JSONL 反序列化为 `None`(#[serde(default)])。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        /// v1.12:子代理会话的父会话 ID。`None` = 主会话(默认)。
        /// 子代理落盘后,列表/侧栏据它把子会话挂在父会话下缩进展示,
        /// 不作为独立顶层会话(避免一次对话产生多个顶层 session)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<ThreadId>,
    },
    /// 一条持久化对话回合。`content` 是对 JSON 不透明的负载,让 recorder
    /// 既能携带 `ContentBlock`,也能携带纯文本或工具 payload。
    Message {
        /// 消息所属 turn。
        turn_id: TurnId,
        /// 消息来源方。
        role: MessageRole,
        /// 消息内容:新格式为序列化的 `Vec<ContentBlock>`(JSON 数组),
        /// 旧格式为纯文本字符串。
        content: serde_json::Value,
    },
    /// 由 `pre_loop` 在 `Compactor::compact` 执行完且策略不为 `Noop` 时发出。
    /// `summary` 是替换被丢弃切片的那条合成 `<summary>` System 消息正文。
    ///
    /// v1.x:`before_tokens` / `after_tokens` 记录压缩前后的上下文 token
    /// 估算(源自 `ContextCompactedEvent`)—— 此前这两个值只在内存事件流
    /// 里,落盘即丢,导致会话统计无法回答「压缩省了多少 token」。
    /// `#[serde(default)]` 保证旧 JSONL(无这两字段)反序列化为 0。
    Compaction {
        /// 发生压缩的 turn。
        turn_id: TurnId,
        /// 生效的压缩策略名(snake_case,如 `"microcompact"` /
        /// `"smart_prune"` / `"llm_summarize"`)。
        strategy: String,
        /// 本次压缩移除的消息条数。
        removed_count: usize,
        /// 合成 `<summary>` System 消息的正文;压缩后上下文中无摘要时为空串。
        summary: String,
        /// 压缩前上下文 token 估算;旧 JSONL 缺省为 0。
        #[serde(default)]
        before_tokens: u32,
        /// 压缩后上下文 token 估算;旧 JSONL 缺省为 0。
        #[serde(default)]
        after_tokens: u32,
        /// 压缩后的模型消息快照；旧记录缺省，按旧语义恢复。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_snapshot: Option<serde_json::Value>,
    },
    /// v1.x:流锚点恢复时**丢弃的尾部输出**留痕(审计用,不参与 resume
    /// 回放)。流式输出中途遇可重试错误时,已累积的半成品文本 / 思考被
    /// 丢弃并从锚点重开 —— 此前这些字节就地蒸发,命中率排查与审计均无
    /// 从下手。独立变体而非 `Message` + metadata:resume 回放跳过本变体,
    /// 丢弃内容**永不**回到模型上下文。
    StreamRecoveryDiscarded {
        /// 发生恢复的 turn。
        turn_id: TurnId,
        /// 失败原因码(与 `stream_error.code` 同源)。
        reason_code: String,
        /// 丢弃的文本字符数。
        text_chars: u64,
        /// 丢弃的思考字符数。
        thinking_chars: u64,
        /// 丢弃文本的前 200 字符预览(审计可读;全量不落盘)。
        preview: String,
        /// 发生时间。
        at: chrono::DateTime<chrono::Utc>,
    },
    /// v1.x:Prompt Snapshot —— 会话级 system 前缀字节快照(借鉴同类 agent
    /// 的 prompt-snapshot 做法:跨重启 / 跨升级保持已发送前缀字节不变,prompt
    /// cache 不因重新渲染而全量失效)。首个成功模型调用后写入;压缩 /
    /// 工具集变更 / prompt 切换等代际失效由内存槽管理(见 core),
    /// 本记录是**恢复源**:resume 时取最后一条、model 匹配当前模型才激活。
    /// system_json = `Vec<SystemBlock>` 的序列化(serde 直存)。
    PromptSnapshot {
        /// 快照适用的完整 model spec(如 `"anthropic/claude-sonnet-4-latest"`)。
        model: String,
        /// system 块数组(`zhuye_llm::SystemBlocks` 序列化)。
        system_json: serde_json::Value,
        /// 快照时间。
        at: chrono::DateTime<chrono::Utc>,
    },
    /// v1.x:输入守恒 ledger(借鉴同类 agent 的 session_input ledger)—— 每个进入
    /// 引擎的 turn 的**终态处置**显式落盘。与 turn 的 Message 记录配对:
    /// 有 Message 而无对应 InputDisposition = 崩溃窗口(引擎在 turn 进行
    /// 中被杀),resume 对账据此显式告知「该输入未完成」,**永不静默重放**
    /// (是否重发由用户决定)。
    InputDisposition {
        /// 处置的 turn。
        turn_id: TurnId,
        /// 处置结果:`promoted`(turn 正常完成)/ `aborted`(用户中断 /
        /// 会话关闭)/ `failed`(turn 内部错误)/ `discarded`
        /// (`session_resumed`:重启对账判定为崩溃遗留)。
        disposition: String,
        /// 细分原因(如 `user_interrupt` / `shutdown` / `error:<code>`)。
        reason: String,
        /// 处置时间。
        at: chrono::DateTime<chrono::Utc>,
    },
    /// 由 `SubAgentFactory::fork` 发出,标记一个分支会话。
    Fork {
        /// 父会话 ID(派生子代理的会话)。
        parent_session_id: ThreadId,
        /// 分支名,当前取子代理角色名(`SubAgentSpec.role`,如 `"explorer"`)。
        branch_name: String,
        /// v1.12:子会话 ID(spawn 时子代理落独立 JSONL 后回填)。
        /// `None` = 旧记录 / 子代理未落盘(内存即丢)。桌面侧栏据它把
        /// 子会话挂在父会话下缩进展示。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_session_id: Option<ThreadId>,
    },
    /// v1.2 P0-3:`CheckpointTool` 在 `git_auto_commit` 后发出,记录工作区
    /// 的 git 快照 sha。`rewind` 工具据此把工作区 `git reset --hard` 回该
    /// sha。append-only:不截断历史,只追加 marker。`checkpoint_id` 是
    /// 工具返回给 LLM 的稳定标识(此处 = sha,但保留独立字段以便未来用
    /// uuid 而 sha 仅作恢复目标)。
    Checkpoint {
        /// 创建 checkpoint 时所在 turn;`rewind` 的 conversation 作用域以此
        /// 为截断边界。
        turn_id: TurnId,
        /// 工作区 git 快照的 commit sha(`git rev-parse HEAD`)。
        sha: String,
        /// 给人 / LLM 的标签(可选)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// checkpoint 创建时间(UTC)。
        created_at: DateTime<Utc>,
    },
    /// v1.2 P0-3:`RewindTool` 在 `git_reset_hard` 后发出,记录回退到的
    /// 目标 checkpoint。append-only:会话历史保留,仅工作区文件回退。
    Rewind {
        /// 执行回退时所在 turn。
        turn_id: TurnId,
        /// 回退到的目标 checkpoint 的 sha。
        target_sha: String,
        /// 回退前的 HEAD sha(便于审计 / 再次前进)。
        from_sha: String,
        /// 回退执行时间(UTC)。
        at: DateTime<Utc>,
    },
    /// M9: `DiscussionOrchestrator` 在讨论结束(达成共识 / 主动结束 /
    /// 达到最大轮数)时 emit 一份完整讨论 transcript。transcript payload
    /// 采用不透明 JSON,让 `protocol` 不依赖 `discussion`
    /// (避免 `core ↔ discussion` 循环依赖)。`rollout::redact`
    /// 仍对其施加 16 KiB 的内容截断上限。
    ///
    /// v0.2.4:整段讨论 transcript 对应 `agent_id = None`,每个 spawn 后
    /// 由 `prompt_for_closure` 产生的 per-agent 切片对应
    /// `Some(agent_id)`。`#[serde(default, skip_serializing_if)]` 保持
    /// 与 M9 记录的 wire 兼容(M9 记录无此字段)。
    DiscussionTranscript {
        /// 讨论 ID(`DiscussionId` 内含的 v4 UUID)。
        discussion_id: Uuid,
        /// 讨论执行模式(`"sequential"` / `"concurrent"`)。
        mode: String,
        /// 参与讨论的 agent 标识列表(即各 `SubAgentSpec.role`)。
        participants: Vec<String>,
        /// per-agent 切片对应的 agent 标识;`None` = 整场讨论的 transcript。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
        /// 讨论 transcript 负载(不透明 JSON,由讨论总线序列化而来)。
        transcript: serde_json::Value,
    },
    /// v1.x: 每次 LLM 调用后的 per-turn usage 快照。
    /// 派生来源是 `EventMsg::TokenCount` —— 这里只把已 emit 的事件
    /// 持久化一遍,确保进程退出后 CLI `zhuye session ls/show` 仍能看到累计。
    /// `cost_usd` 在 emit 当时已由 `model_call` 调用
    /// `zhuye_llm::providers::price()` 算好;此处直接复用,不重新计算。
    ///
    /// v1.x 模型级统计:`model` / `provider` 记录本次调用实际命中的模型
    /// spec(如 `"openai/gpt-4o"`)与 provider 名,供 `session_stats` 按模型
    /// 分组聚合。`#[serde(default, skip_serializing_if)]` 与 `cost_usd`
    /// 同一兼容模式 —— 旧 JSONL 无这两字段时反序列化为 `None`,聚合方
    /// 回退到会话级 `SessionMeta.model`。
    TokenCount {
        /// 发起该次 LLM 调用的 turn。
        turn_id: TurnId,
        /// 标准 5 段 usage: input / output / cached / cache_write / total。
        /// `cached` 与 `cache_write` 是 `input` 的子集,刻意不进 `total`。
        usage: TokenUsage,
        /// 本次调用的 USD 费用;`None` = 模型不在 pricing 表。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        /// 实际命中的完整模型 spec(如 `"openai/gpt-4o"`);旧 JSONL 缺省为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// 实际命中的 provider 名(如 `"openai"`);旧 JSONL 缺省为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// 记录时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.x Plan mode:agent 请求进入 Plan mode。镜像 `PlanRequestEvent`,
    /// 但带上 `plan_id`(dispatch 时生成)与 `at`,让 session JSONL 能独立
    /// 还原 plan 生命周期,不依赖内存事件。
    PlanRequest {
        /// 本次进入请求的 plan ID(dispatch 时生成,即 `Op::PlanApproval.id`
        /// 回传的值)。
        plan_id: PlanId,
        /// 规划目标描述(同 `PlanRequestEvent.task`)。
        task: String,
        /// 请求发出时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.x Plan mode:agent 调研完成,plan markdown 已生成。**双写**:
    /// markdown 全文进 JSONL(session 完整可还原、`/export` 可导出),
    /// `path` 指向 `.zhuye/plan/<plan_id>.md`(LLM `cat` 引用、
    /// `PlanReadyEvent.path` 契约不破)。两者用途不同,互不替代。
    PlanReady {
        /// 本次 plan 审批的 ID(同 `PlanReadyEvent.plan_id`)。
        plan_id: PlanId,
        /// plan markdown 全文。
        markdown: String,
        /// plan 落盘路径(`<workspace>/.zhuye/plan/<plan_id>.md`);写盘失败
        /// 时为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// plan 就绪时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.x Plan mode:用户拒绝 / 要求 revise。镜像 `PlanRejectedEvent`,
    /// 与 `PlanReady` 同 `plan_id` 配对。
    PlanRejected {
        /// 被拒绝的 plan ID(用户选择 revise 时与对应 `PlanReady.plan_id` 相同)。
        plan_id: PlanId,
        /// 拒绝原因 / 用户反馈;`None` = 未提供。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// 拒绝时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.x:PermissionMode 状态机切换通知。覆盖 plan 进入/退出、
    /// `/mode` slash、`Bypass → Prompt` 降级等所有路径。与
    /// `PermissionModeChangedEvent` 同构,但持久化到 JSONL 后让
    /// session 记录里可见完整的权限状态轨迹。
    PermissionModeChanged {
        /// 切换前的权限模式。
        from: PermissionMode,
        /// 切换后的权限模式。
        to: PermissionMode,
        /// 切换时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.x:记忆访问审计。读 = pre_loop 检索注入(每轮迭代);写 = compact
    /// 固化(LLM 摘要成功后 append 进 MEMORY.md)。此前两者只有 tracing
    /// 日志,无持久化 —— 用户无法回答「这个会话注入了哪些记忆 / 固化
    /// 了什么」。审计轨迹,不参与 `resume` 回放(与 TokenCount 同类)。
    MemoryAccess {
        /// 发生记忆访问的 turn。
        turn_id: TurnId,
        /// 访问类型(读 = 检索注入;写 = 固化)。
        op: MemoryOp,
        /// 记忆作用域。读 = agent 配置的 scope 列表(逗号 join,如
        /// `"project,user"`);写 = 实际写入的单一 scope。
        scope: String,
        /// agent 类型名(记忆按 agent 分文件存储)。
        agent_type: String,
        /// 读 = 注入 system prompt 的记忆字符数;写 = 追加内容的字符数。
        chars: u32,
        /// 写 = 固化的记忆条目数;读 = 0(检索结果不拆条计数)。
        entries: u32,
        /// 访问时间(UTC)。
        at: DateTime<Utc>,
    },
    /// v1.12:一次挂起人机交互(审批 / 问答 / 询问 / plan)的注册审计。
    /// 由 `ApprovalGate` / `PlanApprovalGate` 在注册 waiter 时写入。
    /// 审计轨迹,不参与 `resume` 回放 —— 回放**不重发**未决交互:进程
    /// 重启后原回合已不存在,重发只会造出「无人接听的幽灵弹窗」;活进程
    /// 内的未决交互由 `AgentThread::pending_interactions()` 查询,持久化
    /// 面向的是审计与未来跨进程应答。`kind` 是
    /// [`crate::event_msg::InteractionKind`](snake_case JSON)。
    InteractionRequest {
        /// 交互唯一 id(与 `Op::ToolApproval` 等回执配对)。
        request_id: String,
        /// 交互类别(snake_case JSON,同 `PendingInteraction.kind`)。
        kind: crate::event_msg::InteractionKind,
        /// 人类可读摘要(工具命令预览 / 询问正文截断,长度有界)。
        summary: String,
        /// 注册时刻(unix 毫秒)。
        created_at_ms: u64,
        /// 预期过期时刻(unix 毫秒);`None` = 未启用 TTL。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<u64>,
        /// 类别专属原始事件载荷(同 `PendingInteraction.payload`);
        /// `Null` = 未携带(旧 producer)。
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        payload: serde_json::Value,
    },
    /// v1.12:一次挂起人机交互的了结审计。与 [`RolloutRecord::InteractionRequest`]
    /// 按 `request_id` 配对;`outcome` 是 [`crate::event_msg::InteractionOutcome`]
    /// (snake_case,应答 / 过期 / 取消 / 中断 / 通道关闭)。审计轨迹,
    /// 不参与 `resume` 回放。
    InteractionResolution {
        /// 了结的交互 id。
        request_id: String,
        /// 了结路径(snake_case JSON)。
        outcome: crate::event_msg::InteractionOutcome,
        /// 了结时间(UTC)。
        at: DateTime<Utc>,
    },
    /// 工具执行的审计记录。只记录身份和阶段,不保存参数或工具输出。
    ToolExecution {
        /// 会话标识。
        session_id: ThreadId,
        /// 触发工具的回合。
        turn_id: TurnId,
        /// 模型工具调用标识。
        call_id: String,
        /// 执行的真实工具名称。
        tool_name: String,
        /// 开始、完成或结果未知。
        phase: ToolExecutionPhase,
        /// 完成时的错误标志,其他阶段为空。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        /// 写入时间。
        at: DateTime<Utc>,
    },
    /// 回合构造历史时读取到的回放边界,不包含当前用户输入。
    HistorySnapshot {
        /// 使用该历史的回合。
        turn_id: TurnId,
        /// 本次回放读到的记录数;回放失败或无 recorder 时为空。
        replay_record_count: Option<usize>,
        /// 回放中最后一条对话消息的回合标识。
        last_message_turn_id: Option<TurnId>,
        /// 送入本回合之前的历史消息数。
        visible_messages: usize,
    },
    /// 压缩或子代理结果交接的来源快照,仅包含摘要后的来源键。
    ProvenanceSnapshot {
        /// 快照所属的回合。
        turn_id: TurnId,
        /// 已观察到的来源键。
        #[serde(default)]
        sources: Vec<String>,
        /// 已污染来源的稳定键。
        tainted_sources: Vec<String>,
    },
    /// 动态待办的恢复快照。
    DynamicContextSnapshot {
        /// 状态所属回合。
        turn_id: TurnId,
        /// 当前待办清单;空字符串表示清空。
        checklist: String,
    },
    /// 显式重命名或自动生成的会话标题记录，覆盖索引推导的默认标题。
    SessionTitle {
        /// 规范化后的会话标题。
        title: String,
        /// 标题更新来源。
        source: crate::event_msg::SessionTitleSource,
        /// 记录写入时间（UTC）。
        at: DateTime<Utc>,
    },
    /// 时间旅行分叉记录（保留分叉源回合与关联工作区 Git SHA，构建分支树视图）。
    SessionForked {
        /// 原父会话标识。
        parent_session_id: ThreadId,
        /// 分叉创建出的子会话标识。
        child_session_id: ThreadId,
        /// 分叉截止回合标识；`None` 表示基于全量历史分叉。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_turn_id: Option<TurnId>,
        /// 分支标签或名称。
        branch_name: String,
        /// 分叉点对应的 Git checkpoint SHA（若有）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_commit_sha: Option<String>,
        /// 分叉时刻（UTC）。
        at: DateTime<Utc>,
    },
}

impl RolloutRecord {
    /// `Message` 变体的便捷构造函数。
    pub fn message(turn_id: TurnId, role: MessageRole, content: serde_json::Value) -> Self {
        RolloutRecord::Message {
            turn_id,
            role,
            content,
        }
    }

    /// 把同一次回合的增量 assistant 记录归并成一条。
    ///
    /// assistant 内容按步骤增量落盘,同一次回合会有多条数组内容的
    /// `Message`(文本 + 工具调用一条,工具结果再一条)。内容按写入顺序
    /// 拼回该回合第一条 assistant 记录,与「回合结束时整体写一条」的
    /// 旧格式逐块相同。中间的审计记录(token 计数、压缩)不打断归并,
    /// 并保持原位。
    ///
    /// 只归并 assistant。用户消息会关闭该回合当前的归并头:steer 插话
    /// 与它后面的工具结果同属一个回合,但插话在结果之前,把结果拼回去
    /// 会颠倒顺序。插话之后的 assistant 分片另起一条。整段字符串的旧
    /// 记录不参与归并。
    pub fn coalesce_turn_messages(records: &[Self]) -> Vec<Self> {
        let mut out: Vec<Self> = Vec::with_capacity(records.len());
        let mut heads: std::collections::HashMap<TurnId, usize> = std::collections::HashMap::new();
        for record in records {
            match record {
                Self::Compaction {
                    context_snapshot: Some(_),
                    ..
                } => {
                    heads.clear();
                    out.push(record.clone());
                }
                Self::Message {
                    turn_id,
                    role: MessageRole::User,
                    ..
                } => {
                    heads.remove(turn_id);
                    out.push(record.clone());
                }
                Self::Message {
                    turn_id,
                    role: MessageRole::Assistant,
                    content: serde_json::Value::Array(extra),
                } => {
                    if let Some(&index) = heads.get(turn_id) {
                        let Self::Message {
                            content: serde_json::Value::Array(base),
                            ..
                        } = &mut out[index]
                        else {
                            unreachable!("登记的归并头一定是数组内容的 assistant 消息");
                        };
                        base.extend(extra.iter().cloned());
                    } else {
                        heads.insert(*turn_id, out.len());
                        out.push(record.clone());
                    }
                }
                _ => out.push(record.clone()),
            }
        }
        out
    }

    /// `SessionMeta` 的便捷构造函数。
    pub fn session_meta(session_id: ThreadId, model: impl Into<String>) -> Self {
        RolloutRecord::SessionMeta {
            session_id,
            model: model.into(),
            started_at: Utc::now(),
            workspace: None,
            parent_session_id: None,
        }
    }
}

/// v1.x:从一段原始文本(通常是会话首条 user 消息)派生一个简短标题。
///
/// 规则:
/// - 折叠连续空白(含换行)为单个空格,去掉首尾空白;
/// - 按 **字符**(非字节)截到 [`TITLE_MAX_CHARS`] 个,超出加省略号 `…`;
/// - 空文本(只含空白)返回 `None`(调用方据此保持 `title = None`)。
///
/// 不调 LLM、即时、幂等 —— 适合在 `list_sessions` 扫描时对每个文件即时
/// 生成。用户 `/rename` 的自定义名在 TUI 层优先于本派生值。
pub fn derive_title(text: &str) -> Option<String> {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= TITLE_MAX_CHARS {
        return Some(trimmed.to_string());
    }
    let head: String = chars.into_iter().take(TITLE_MAX_CHARS).collect();
    Some(format!("{head}…"))
}

/// [`derive_title`] 的最大字符数(视觉宽度,非字节)。
pub const TITLE_MAX_CHARS: usize = 48;

/// Rollout 持久化错误。
///
/// JSONL 实现的失败来源:文件 I/O 与行级 JSON 解析。`record` 走
/// best-effort 语义(实现方吞错误记日志,不打断进行中的 turn),本错误
/// 主要出现在 `replay` / `list_sessions` / `truncate_after` 的调用方。
#[derive(Debug, thiserror::Error)]
pub enum RolloutError {
    /// 文件系统 I/O 失败(读写、目录遍历、备份写入)。
    #[error("rollout io error: {0}")]
    Io(#[from] std::io::Error),
    /// 记录行不是合法 JSON 或不符合 `RolloutRecord` 结构。replay 语义
    /// 要求格式错误的行以 `tracing::warn!` 跳过,只有不可恢复的解析
    /// 失败才返回本错误。
    #[error("rollout serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    /// 目标会话没有已落盘的 rollout 文件可操作(如尚未写过任何记录)。
    #[error("rollout: no active rollout file")]
    NoActiveFile,
    /// 持久化引擎（SQLite / BlobStore 等）底层存储操作失败。
    #[error("rollout storage error: {0}")]
    Storage(String),
}

/// [`RolloutRecord`] 的可插拔持久化后端。
///
/// `Send + Sync` 使其可挂在 `NodeContext` 上;`Debug` 使其在错误路径中
/// 可被 `{:?}` 美化打印。使用 `async_trait` 是为了 dyn 兼容性
/// (Rust 2024 stable 的 trait 中 `async fn` 尚不具备 dyn 兼容性)。
#[async_trait]
pub trait RolloutRecorder: Send + Sync + std::fmt::Debug {
    /// 追加一条记录到底层存储。实现应当遵循 best-effort:写入失败仅
    /// 记录日志并继续,避免磁盘满等错误中断正在进行的 turn。
    async fn record(&self, r: RolloutRecord) -> Result<(), RolloutError>;

    /// 是否支持严格工具执行记录:成功返回前须将记录刷出进程缓冲区,
    /// 且写入错误不得吞掉。此保证不包含断电持久性。
    /// 旧实现缺省不支持,避免将空 recorder 误当作可靠后端。
    fn supports_strict_tool_journal(&self) -> bool {
        false
    }

    /// 重放 `session_id` 的全部记录。格式错误的行应以 `tracing::warn!`
    /// 跳过,不应中断整体 replay。
    async fn replay(&self, session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError>;

    /// 列出全部已持久化的会话,按时间倒序。开销低(只读每个文件的第一行)。
    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError>;

    /// 破坏性回退:丢弃 `to_turn_id`(含)及其之后的所有记录,只保留
    /// 出现在该 turn *之前* 的记录。`to_turn_id = None` 表示丢弃最后一轮
    /// (最近的 turn 边界)。
    ///
    /// 返回被丢弃的 `Message` 记录数(便于引擎在 `TurnRewoundEvent` 中
    /// 暴露 `truncated_after`)。当 turn id 不存在时返回 `0`(no-op)。
    /// 无法实现回退的实现(`NullRecorder`、桩、内存测试替身)返回 `Ok(0)`。
    ///
    /// 安全性:JSONL 实现会在截断前先写一个 `.bak` 兄弟文件,因此被丢弃
    /// 的 turn 仍可在磁盘上恢复。
    async fn truncate_after(&self, to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError>;

    /// 将仍在缓冲区的持久化数据刷写到底层存储（`flush` + `sync`），供线程关机前优雅收敛使用。
    async fn flush(&self) -> Result<(), RolloutError> {
        Ok(())
    }

    /// 增量回放：`after_seq` 为上一次返回的游标，返回 `(新增记录, 最新游标)`。
    async fn replay_since(
        &self,
        session_id: ThreadId,
        after_seq: u64,
    ) -> Result<(Vec<RolloutRecord>, u64), RolloutError> {
        let all = self.replay(session_id).await?;
        let total = all.len() as u64;
        let offset = (after_seq as usize).min(all.len());
        Ok((all.into_iter().skip(offset).collect(), total))
    }

    /// 保存 StateGraph 回合/节点检查点，供崩溃后精准续跑（含挂起交互点）。
    async fn save_graph_checkpoint(
        &self,
        _turn_id: TurnId,
        _node: &str,
        _state: serde_json::Value,
    ) -> Result<(), RolloutError> {
        Ok(())
    }

    /// 读取最近一次尚未结算的 StateGraph 检查点 `(turn_id, node, state_json)`。
    async fn load_latest_graph_checkpoint(
        &self,
        _session_id: ThreadId,
    ) -> Result<Option<(TurnId, String, serde_json::Value)>, RolloutError> {
        Ok(None)
    }

    /// 持久化登记一条正在等待人机应答的挂起交互（供进程崩溃重启后在 `--resume` 原地复活）。
    async fn save_pending_interaction(
        &self,
        _interaction: &crate::PendingInteraction,
        _turn_id: Option<TurnId>,
    ) -> Result<(), RolloutError> {
        Ok(())
    }

    /// 将持久化挂起交互标记为已了结（应答/取消/过期/中断）。
    async fn mark_interaction_resolved(
        &self,
        _request_id: &str,
        _outcome: crate::InteractionOutcome,
    ) -> Result<(), RolloutError> {
        Ok(())
    }

    /// 加载指定会话所有仍处于 `pending` 状态的挂起交互快照。
    async fn load_pending_interactions(
        &self,
        _session_id: ThreadId,
    ) -> Result<Vec<crate::PendingInteraction>, RolloutError> {
        Ok(Vec::new())
    }

    /// 从源会话截止到 `up_to_turn_id` 的历史分叉到新会话 `target_session_id`，返回复制的记录条数。
    async fn fork_session(
        &self,
        source_session_id: ThreadId,
        target_session_id: ThreadId,
        up_to_turn_id: Option<TurnId>,
        branch_name: &str,
        git_commit_sha: Option<&str>,
    ) -> Result<usize, RolloutError> {
        let _ = (
            source_session_id,
            target_session_id,
            up_to_turn_id,
            branch_name,
            git_commit_sha,
        );
        Err(RolloutError::Storage(
            "当前 rollout 后端不支持原生会话分叉".into(),
        ))
    }
}

/// 空操作的 recorder。供不关心持久化的测试使用,也用于 `AgentConfig::default`,
/// 确保缺失 recorder 时不会 panic。
#[derive(Debug, Default, Clone, Copy)]
pub struct NullRecorder;

#[async_trait]
impl RolloutRecorder for NullRecorder {
    async fn record(&self, _r: RolloutRecord) -> Result<(), RolloutError> {
        Ok(())
    }

    async fn replay(&self, _session_id: ThreadId) -> Result<Vec<RolloutRecord>, RolloutError> {
        Ok(Vec::new())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, RolloutError> {
        Ok(Vec::new())
    }

    async fn truncate_after(&self, _to_turn_id: Option<&TurnId>) -> Result<usize, RolloutError> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollout_record_session_meta_serde() {
        let sid = ThreadId::new();
        let r = RolloutRecord::session_meta(sid, "openai/gpt-4o");
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"session_meta""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_message_serde() {
        let tid = TurnId::new();
        let r = RolloutRecord::message(tid, MessageRole::User, serde_json::json!("hi"));
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"message""#));
        assert!(j.contains(r#""role":"user""#));
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_compaction_serde() {
        let tid = TurnId::new();
        let r = RolloutRecord::Compaction {
            turn_id: tid,
            strategy: "microcompact".into(),
            removed_count: 12,
            summary: "<summary>...</summary>".into(),
            before_tokens: 9_000,
            after_tokens: 2_000,
            context_snapshot: None,
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"compaction""#));
        assert!(j.contains(r#""strategy":"microcompact""#));
        // v1.x:压缩前后 token 随记录序列化。
        assert!(j.contains(r#""before_tokens":9000"#), "got: {j}");
        assert!(j.contains(r#""after_tokens":2000"#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_memory_access_serde() {
        // v1.x:MemoryAccess 读/写两个 op 的 roundtrip。
        for op in [MemoryOp::Read, MemoryOp::Write] {
            let r = RolloutRecord::MemoryAccess {
                turn_id: TurnId::new(),
                op,
                scope: "project,user".into(),
                agent_type: "coder".into(),
                chars: 1234,
                entries: if matches!(op, MemoryOp::Write) { 3 } else { 0 },
                at: Utc::now(),
            };
            let j = serde_json::to_string(&r).unwrap();
            assert!(j.contains(r#""type":"memory_access""#), "got: {j}");
            let expected_op = match op {
                MemoryOp::Read => "read",
                MemoryOp::Write => "write",
            };
            assert!(j.contains(&format!(r#""op":"{expected_op}""#)), "got: {j}");
            let back: RolloutRecord = serde_json::from_str(&j).unwrap();
            match back {
                RolloutRecord::MemoryAccess {
                    op: back_op,
                    scope,
                    agent_type,
                    chars,
                    entries,
                    ..
                } => {
                    assert_eq!(back_op, op);
                    assert_eq!(scope, "project,user");
                    assert_eq!(agent_type, "coder");
                    assert_eq!(chars, 1234);
                    assert_eq!(entries, if matches!(op, MemoryOp::Write) { 3 } else { 0 });
                }
                other => panic!("wrong variant: {other:?}"),
            }
        }
    }

    #[test]
    fn rollout_record_compaction_tokens_backward_compat() {
        // 旧 JSONL 的 Compaction 无 before/after 字段 → 反序列化为 0。
        let j = format!(
            r#"{{"type":"compaction","turn_id":"{}","strategy":"microcompact","removed_count":3,"summary":""}}"#,
            TurnId::new()
        );
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::Compaction {
                before_tokens,
                after_tokens,
                ..
            } => {
                assert_eq!(before_tokens, 0);
                assert_eq!(after_tokens, 0);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_fork_serde() {
        let parent = ThreadId::new();
        let r = RolloutRecord::Fork {
            parent_session_id: parent,
            branch_name: "explorer-branch".into(),
            child_session_id: None,
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"fork""#));
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_checkpoint_serde() {
        let tid = TurnId::new();
        let r = RolloutRecord::Checkpoint {
            turn_id: tid,
            sha: "abc123".into(),
            label: Some("before-refactor".into()),
            created_at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"checkpoint""#));
        assert!(j.contains(r#""sha":"abc123""#));
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_checkpoint_label_optional() {
        // label 缺省(None)必须能 round-trip(skip_serializing_if)。
        let j = r#"{"type":"checkpoint","turn_id":"00000000-0000-0000-0000-000000000001","sha":"def","created_at":"2026-07-02T00:00:00Z"}"#;
        let back: RolloutRecord = serde_json::from_str(j).unwrap();
        match back {
            RolloutRecord::Checkpoint { sha, label, .. } => {
                assert_eq!(sha, "def");
                assert_eq!(label, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_rewind_serde() {
        let tid = TurnId::new();
        let r = RolloutRecord::Rewind {
            turn_id: tid,
            target_sha: "abc123".into(),
            from_sha: "fff999".into(),
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"rewind""#));
        assert!(j.contains(r#""target_sha":"abc123""#));
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_discussion_transcript_serde() {
        // M9: DiscussionTranscript 携带不透明 JSON payload,让 protocol crate
        // 与 discussion 的具体类型解耦。
        // v0.2.4: 同时携带可选 `agent_id` 用于 per-agent 切片;
        // None 分支必须通过 `skip_serializing_if` 完成 roundtrip。
        let did = Uuid::new_v4();
        let payload = serde_json::json!([
            {"id": 0, "from": "a", "kind": "utterance", "content": "hi"},
            {"id": 1, "from": "b", "kind": "consensus", "content": "agreed"},
        ]);
        let r = RolloutRecord::DiscussionTranscript {
            discussion_id: did,
            mode: "concurrent".into(),
            participants: vec!["a".into(), "b".into()],
            agent_id: None,
            transcript: payload.clone(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"discussion_transcript""#), "got: {j}");
        assert!(j.contains(r#""mode":"concurrent""#), "got: {j}");
        assert!(
            !j.contains("agent_id"),
            "None agent_id must be skipped via skip_serializing_if, got: {j}"
        );
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::DiscussionTranscript {
                discussion_id,
                mode,
                participants,
                agent_id,
                transcript,
            } => {
                assert_eq!(discussion_id, did);
                assert_eq!(mode, "concurrent");
                assert_eq!(participants, vec!["a", "b"]);
                assert_eq!(agent_id, None);
                assert_eq!(transcript, payload);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn discussion_transcript_with_agent_id_roundtrip() {
        // v0.2.4: per-agent transcript 切片。`Some(agent_id)` 必须能序列化
        // 并完成 round-trip。
        let did = Uuid::new_v4();
        let payload = serde_json::json!([
            {"id": 0, "from": "advocate", "kind": "utterance", "content": "I disagree"},
        ]);
        let r = RolloutRecord::DiscussionTranscript {
            discussion_id: did,
            mode: "sequential".into(),
            participants: vec!["advocate".into(), "skeptic".into()],
            agent_id: Some("advocate".into()),
            transcript: payload,
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""agent_id":"advocate""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::DiscussionTranscript {
                discussion_id,
                agent_id,
                ..
            } => {
                assert_eq!(discussion_id, did);
                assert_eq!(agent_id.as_deref(), Some("advocate"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn discussion_transcript_backward_compat_with_m9_wire() {
        // M9 wire 形态:`{"type":"discussion_transcript", ...}` 不含 `agent_id`。
        // M9 producer 不会写入该字段;v0.2.4 consumer 必须将其解码为 `None`。
        let did = Uuid::new_v4();
        let j = format!(
            r#"{{"type":"discussion_transcript","discussion_id":"{did}","mode":"sequential","participants":["a"],"transcript":[]}}"#
        );
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::DiscussionTranscript {
                discussion_id,
                agent_id,
                ..
            } => {
                assert_eq!(discussion_id, did);
                assert_eq!(
                    agent_id, None,
                    "missing agent_id in M9 wire must decode as None"
                );
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn message_role_serde_uses_snake_case() {
        for (role, expected) in [
            (MessageRole::System, "\"system\""),
            (MessageRole::User, "\"user\""),
            (MessageRole::Assistant, "\"assistant\""),
            (MessageRole::Tool, "\"tool\""),
        ] {
            assert_eq!(serde_json::to_string(&role).unwrap(), expected);
        }
    }

    // ── v1.x:TokenCount 变体 serde ──────────────────────────────────

    #[test]
    fn rollout_record_token_count_serde() {
        let tid = TurnId::new();
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 200,
            cached_tokens: 50,
            cache_write_tokens: 0,
            total_tokens: 1200,
        };
        let r = RolloutRecord::TokenCount {
            turn_id: tid,
            usage: usage.clone(),
            cost_usd: Some(0.0234),
            model: Some("openai/gpt-4o".into()),
            provider: Some("openai".into()),
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"token_count""#), "got: {j}");
        assert!(j.contains(r#""input_tokens":1000"#), "got: {j}");
        assert!(j.contains(r#""total_tokens":1200"#), "got: {j}");
        assert!(j.contains(r#""cost_usd":0.0234"#), "got: {j}");
        // v1.x:模型级统计字段随记录序列化。
        assert!(j.contains(r#""model":"openai/gpt-4o""#), "got: {j}");
        assert!(j.contains(r#""provider":"openai""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::TokenCount {
                turn_id,
                usage: u,
                cost_usd,
                model,
                provider,
                ..
            } => {
                assert_eq!(turn_id, tid);
                assert_eq!(u, usage);
                assert_eq!(cost_usd, Some(0.0234));
                assert_eq!(model.as_deref(), Some("openai/gpt-4o"));
                assert_eq!(provider.as_deref(), Some("openai"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_token_count_cost_optional() {
        // cost_usd 缺省(None)必须能 round-trip(skip_serializing_if)。
        let j = r#"{"type":"token_count","turn_id":"00000000-0000-0000-0000-000000000002","usage":{"input_tokens":10,"output_tokens":5,"cached_tokens":0,"cache_write_tokens":0,"total_tokens":15},"at":"2026-07-31T00:00:00Z"}"#;
        let back: RolloutRecord = serde_json::from_str(j).unwrap();
        match back {
            RolloutRecord::TokenCount {
                usage,
                cost_usd,
                model,
                provider,
                ..
            } => {
                assert_eq!(usage.total_tokens, 15);
                assert_eq!(cost_usd, None);
                // v1.x:旧 JSONL 无 model / provider → None(聚合方回退
                // SessionMeta.model)。
                assert_eq!(model, None);
                assert_eq!(provider, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn session_info_token_fields_backward_compat() {
        // 旧 JSONL 不含 token 字段 → 反序列化应得到 0 / None。
        let sid = ThreadId::new();
        let old_json = format!(
            r#"{{"session_id":"{sid}","model":"m","started_at":"2026-07-14T00:00:00Z","message_count":3}}"#
        );
        let info: SessionInfo = serde_json::from_str(&old_json).unwrap();
        assert_eq!(info.session_id, sid);
        assert_eq!(info.input_tokens, 0, "missing field → default 0");
        assert_eq!(info.output_tokens, 0);
        assert_eq!(info.total_tokens, 0);
        assert_eq!(info.cost_usd, None, "missing cost_usd → None");
    }

    #[test]
    fn coalesce_turn_messages_joins_same_turn_array_content_in_order() {
        let turn = TurnId::new();
        let other = TurnId::new();
        let records = vec![
            RolloutRecord::message(
                turn,
                MessageRole::Assistant,
                serde_json::json!([{"type":"text","text":"先查"},{"type":"tool_use","id":"c1","name":"grep","args":{}}]),
            ),
            RolloutRecord::TokenCount {
                turn_id: turn,
                usage: Default::default(),
                cost_usd: None,
                model: None,
                provider: None,
                at: Utc::now(),
            },
            RolloutRecord::message(
                turn,
                MessageRole::Assistant,
                serde_json::json!([{"type":"tool_result","call_id":"c1","output":{"content":[],"is_error":false,"metadata":{},"elapsed_ms":1}}]),
            ),
            RolloutRecord::message(other, MessageRole::User, serde_json::json!("下一问")),
        ];
        let merged = RolloutRecord::coalesce_turn_messages(&records);
        assert_eq!(merged.len(), 3, "审计记录隔开后仍归并,下一条用户消息独立");
        let steered = vec![
            RolloutRecord::message(
                turn,
                MessageRole::Assistant,
                serde_json::json!([{"type":"tool_use","id":"c2","name":"bash","args":{}}]),
            ),
            RolloutRecord::message(
                turn,
                MessageRole::User,
                serde_json::json!([{"type":"text","text":"先别跑"}]),
            ),
            RolloutRecord::message(
                turn,
                MessageRole::Assistant,
                serde_json::json!([{"type":"tool_result","call_id":"c2","output":{"content":[],"is_error":false,"metadata":{},"elapsed_ms":1}}]),
            ),
        ];
        assert_eq!(
            RolloutRecord::coalesce_turn_messages(&steered).len(),
            3,
            "用户插话之后的 assistant 记录不能拼回插话之前,否则工具结果会跑到插话前面"
        );
        match &merged[0] {
            RolloutRecord::Message { content, .. } => {
                let blocks = content.as_array().expect("归并后仍是数组");
                assert_eq!(blocks.len(), 3);
                assert_eq!(blocks[0]["text"], "先查");
                assert_eq!(blocks[1]["type"], "tool_use");
                assert_eq!(blocks[2]["type"], "tool_result");
            }
            other => panic!("expected message, got {other:?}"),
        }
    }

    #[test]
    fn coalesce_turn_messages_keeps_legacy_string_records_separate() {
        let turn = TurnId::new();
        let records = vec![
            RolloutRecord::message(turn, MessageRole::Assistant, serde_json::json!("第一段")),
            RolloutRecord::message(turn, MessageRole::Assistant, serde_json::json!("第二段")),
        ];
        assert_eq!(
            RolloutRecord::coalesce_turn_messages(&records).len(),
            2,
            "旧的整段字符串记录不能被拼在一起"
        );
    }

    #[tokio::test]
    async fn null_recorder_is_noop() {
        let r = NullRecorder;
        let sid = ThreadId::new();
        r.record(RolloutRecord::session_meta(sid, "m"))
            .await
            .unwrap();
        assert!(r.replay(sid).await.unwrap().is_empty());
        assert!(r.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn null_recorder_truncate_after_is_zero() {
        // 批次二十二:truncate_after 在 NullRecorder 上是 no-op,返回 0。
        let r = NullRecorder;
        assert_eq!(r.truncate_after(None).await.unwrap(), 0);
        let tid = TurnId::new();
        assert_eq!(r.truncate_after(Some(&tid)).await.unwrap(), 0);
    }

    // ── v1.x:derive_title 单元测试 ──────────────────────────────────

    #[test]
    fn derive_title_short_text_kept_verbatim() {
        assert_eq!(
            derive_title("修复编译错误").as_deref(),
            Some("修复编译错误")
        );
    }

    #[test]
    fn derive_title_collapses_whitespace() {
        assert_eq!(
            derive_title("  修复\n\n编译\t错误  ").as_deref(),
            Some("修复 编译 错误")
        );
    }

    #[test]
    fn derive_title_long_text_truncated_with_ellipsis() {
        let long = "一".repeat(100);
        let t = derive_title(&long).expect("non-empty → Some");
        assert!(t.ends_with('…'));
        // 截到 TITLE_MAX_CHARS 个字符 + 1 个省略号。
        assert_eq!(t.chars().count(), TITLE_MAX_CHARS + 1);
    }

    #[test]
    fn derive_title_empty_returns_none() {
        assert_eq!(derive_title(""), None);
        assert_eq!(derive_title("   \n\t  "), None);
    }

    #[test]
    fn session_info_title_serde_backward_compat() {
        // 旧 JSONL 不含 title 字段 → 反序列化应得到 title = None。
        let sid = ThreadId::new();
        let old_json = format!(
            r#"{{"session_id":"{sid}","model":"m","started_at":"2026-07-14T00:00:00Z","message_count":3}}"#
        );
        let info: SessionInfo = serde_json::from_str(&old_json).unwrap();
        assert_eq!(info.session_id, sid);
        assert_eq!(info.title, None, "missing title field → None");
    }

    // ── v1.x:Plan / PermissionMode 变体 serde ────────────────────────

    #[test]
    fn rollout_record_plan_request_serde() {
        let pid = PlanId::new();
        let r = RolloutRecord::PlanRequest {
            plan_id: pid,
            task: "refactor auth module".into(),
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"plan_request""#), "got: {j}");
        assert!(j.contains(r#""task":"refactor auth module""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::PlanRequest { plan_id, task, .. } => {
                assert_eq!(plan_id, pid);
                assert_eq!(task, "refactor auth module");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_plan_ready_with_path_serde() {
        let pid = PlanId::new();
        let r = RolloutRecord::PlanReady {
            plan_id: pid,
            markdown: "## Plan\n- step 1".into(),
            path: Some(PathBuf::from("/ws/.zhuye/plan/abc.md")),
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"plan_ready""#), "got: {j}");
        assert!(j.contains(r#""path":"/ws/.zhuye/plan/abc.md""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::PlanReady {
                plan_id,
                markdown,
                path,
                ..
            } => {
                assert_eq!(plan_id, pid);
                assert_eq!(markdown, "## Plan\n- step 1");
                assert_eq!(
                    path.as_deref(),
                    Some(std::path::Path::new("/ws/.zhuye/plan/abc.md"))
                );
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_plan_ready_path_optional() {
        // path=None 必须 round-trip(skip_serializing_if)。
        // 用转义字符串而非 raw literal,避免 markdown 里的 `##` 与 `r#"..."#`
        // 终止符冲突(Edition 2024 reserved multi-hash token)。
        let j = "{\"type\":\"plan_ready\",\"plan_id\":\"00000000-0000-0000-0000-000000000003\",\"markdown\":\"## Plan\",\"at\":\"2026-08-05T00:00:00Z\"}";
        let back: RolloutRecord = serde_json::from_str(j).unwrap();
        match back {
            RolloutRecord::PlanReady { markdown, path, .. } => {
                assert_eq!(markdown, "## Plan");
                assert_eq!(path, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_plan_rejected_serde() {
        let pid = PlanId::new();
        let r = RolloutRecord::PlanRejected {
            plan_id: pid,
            reason: Some("user wants to revise".into()),
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"plan_rejected""#), "got: {j}");
        assert!(j.contains(r#""reason":"user wants to revise""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::PlanRejected {
                plan_id, reason, ..
            } => {
                assert_eq!(plan_id, pid);
                assert_eq!(reason.as_deref(), Some("user wants to revise"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_plan_rejected_reason_optional() {
        // reason=None 必须 round-trip(skip_serializing_if)。
        let j = r#"{"type":"plan_rejected","plan_id":"00000000-0000-0000-0000-000000000004","at":"2026-08-05T00:00:00Z"}"#;
        let back: RolloutRecord = serde_json::from_str(j).unwrap();
        match back {
            RolloutRecord::PlanRejected { reason, .. } => {
                assert_eq!(reason, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_permission_mode_changed_serde() {
        let r = RolloutRecord::PermissionModeChanged {
            from: PermissionMode::Prompt,
            to: PermissionMode::Plan,
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(
            j.contains(r#""type":"permission_mode_changed""#),
            "got: {j}"
        );
        assert!(j.contains(r#""from":"prompt""#), "got: {j}");
        assert!(j.contains(r#""to":"plan""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        match back {
            RolloutRecord::PermissionModeChanged { from, to, .. } => {
                assert_eq!(from, PermissionMode::Prompt);
                assert_eq!(to, PermissionMode::Plan);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    // ── v1.12:InteractionRequest / InteractionResolution 变体 serde ──

    #[test]
    fn rollout_record_interaction_request_serde() {
        let r = RolloutRecord::InteractionRequest {
            request_id: "req-42".into(),
            kind: crate::event_msg::InteractionKind::Tool {
                tool_name: "bash".into(),
            },
            summary: "bash: git status".into(),
            created_at_ms: 1_700_000_000_000,
            expires_at_ms: Some(1_700_000_300_000),
            payload: serde_json::json!({"tool_name": "bash", "args": {"cmd": "git status"}}),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"interaction_request""#), "got: {j}");
        assert!(j.contains(r#""request_id":"req-42""#), "got: {j}");
        assert!(j.contains(r#""kind":{"type":"tool""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rollout_record_interaction_request_optional_expiry() {
        // expires_at_ms = None 必须 round-trip(skip_serializing_if)。
        let j = r#"{"type":"interaction_request","request_id":"r","kind":{"type":"question"},"summary":"问一句","created_at_ms":1700000000000}"#;
        let back: RolloutRecord = serde_json::from_str(j).unwrap();
        match back {
            RolloutRecord::InteractionRequest {
                kind,
                expires_at_ms,
                ..
            } => {
                assert_eq!(kind, crate::event_msg::InteractionKind::Question);
                assert_eq!(expires_at_ms, None, "缺省必须反序列化为 None");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rollout_record_interaction_resolution_serde() {
        let r = RolloutRecord::InteractionResolution {
            request_id: "req-42".into(),
            outcome: crate::event_msg::InteractionOutcome::Expired,
            at: Utc::now(),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains(r#""type":"interaction_resolution""#), "got: {j}");
        assert!(j.contains(r#""outcome":"expired""#), "got: {j}");
        let back: RolloutRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, r);
    }
}
