# 架构详解

<p align="center">  <b>中文</b> · <a href="architecture.en.md">English</a>  </p>

> 本文是烛夜(ZhuYe)的架构参考:框架边界与入口、workspace 六层分层、协议与
> 会话生命周期、一轮执行的状态转移、节点上下文与能力装配、关键设计决策。
> README 讲用法,本文面向需要理解内部实现或二次开发的读者。更细的 wire
> 语义见 [sdks/PROTOCOL.md](../../sdks/PROTOCOL.md);工具与 hook 的字段级规范见
> [tools-and-hooks.md](../specs/tools-and-hooks.md)。

## 1. 框架边界与入口

烛夜是 **Rust 编写的 AI agent 运行时框架**,不是终端里的编程助手。它的
消费方式有几种,主接口与边界如下:

- **库门面(`zhuye` crate)** —— 二次开发的主入口。`Zhuye::builder(model)`
  是唯一构造器,链式装配 workspace / 审批 / 插件 / 提示词库 / 遥测 /
  rollout 等,产出可进程内驱动一个 `AgentThread` 的 handle;`zhuye` 库把
  各层 crate 的关键类型平铺 re-export 出去(百余个公开名),宿主进程直接
  依赖它即可。
- **headless CLI(`zhuye exec`)** —— 薄 CLI 入口,由 `cli` crate 产出
  单一 `zhuye` 二进制。**不含 `tui` 子命令**(独立终端与桌面客户端见
  [ZhuYe-CLI](https://github.com/Asketisch/ZhuYe-CLI) 与
  [ZhuYe-Desktop](https://github.com/Asketisch/ZhuYe-Desktop))。跑一轮就退出:
  事件以 JSONL 流写 stdout,tracing 日志走 stderr,`zhuye exec | jq` 不被
  日志污染。
- **serve 协议入口(`zhuye serve`)** —— 常驻 stdio JSONL 会话服务,一个进程
  = 一个常驻 `AgentThread`,多轮共享内存状态。Python / TypeScript SDK 都
  构建在这套协议之上(见 [sdks/PROTOCOL.md](../../sdks/PROTOCOL.md))。
- **PyO3 绑定(`py` crate)** —— 走独立 crate,不进 `zhuye` 库门面,供
  Python 宿主直接链接。
- **WASM 插件宿主 / 扩展插件本体** —— `wasm` 位于 `resources` 层提供进程内
  组件宿主;`model-routing` 位于 `integrations` 层作为内置 `RuntimePlugin`
  挂载(不进 SDK facade);可独立分发的二进制插件(`kms` / `shell` /
  `git-tools` / `computer-use` / `browser` / `memory-distill` / `code-search`)
  源码与发版已迁至 [Asketisch/ZhuYe-Plugins](https://github.com/Asketisch/ZhuYe-Plugins)。

一句话:引擎是库,二进制只是它的一个薄壳。

## 2. Workspace 六层分层

workspace 共 **42 个 crate**,按 6 层分组于 `crates/<layer>/<crate>/`,
依赖方向**自上而下**(上层依赖下层;`protocol` 是所有层的公共契约,被所有
层依赖)。完整成员清单以根目录 [Cargo.toml](../../Cargo.toml) 的 `members` 段
为唯一事实源;下表与其逐行对应。

| 层 | Crate | 职责 |
|----|-------|------|
| `protocol/` | `protocol` | `Submission` / `Op` / `Event` / `EventMsg` / `Item` 基础类型 + `RolloutRecorder` trait。所有层的公共契约 |
| `abilities/` | `llm`, `tools`, `bm25`, `hooks`, `skills`, `memory`, `agent-def`, `prompt`, `compact`, `recovery`, `notes`, `sanitize`, `eval` | 能力原语:`ModelClient` trait + providers(含 `ProviderCircuitRegistry` 自适应熔断)、`Tool` trait + 内置工具(`execution::code_mode` 有界脚本编排模块供 `CodeModePlugin` 挂载)、BM25 相关性排序、`HookEngine`(16 事件/13 变体决策)、skills 目录与候选隔离区、跨会话记忆、Agent 定义、`PromptSectionContributor` 与提示词库、压缩 escalation、断点恢复、会话笔记、单向与 `LlmTrafficTransform` 双向脱敏、评测体系 |
| `resources/` | `config`, `permissions`, `plugin`, `rollout`, `telemetry`, `sandbox`, `audit`, `secrets`, `fs`, `git`, `ast`, `wasm` | 配置热重载、权限规则、插件 lifecycle(含 `PluginUiHints` 与代际隔离热重载)、JSONL 持久化、可观测性遥测、OS 沙箱(macOS Seatbelt / Linux Landlock 与 seccomp + 出站域名白名单与严格网络门控)、审计日志、密钥加密存储、共享文件原语(原子写)、git 能力族(checkpoint/branch/指令解析)、tree-sitter AST 搜索、WASM 组件插件宿主 |
| `orchestration/` | `subagent`, `discussion`, `task`, `pipeline`, `goal` | 多 agent 编排:子代理工厂(并发在途 ≤16)、角色讨论、任务/团队/squad 委派、DAG 流水线(含 `flow_runner` 条件流执行)、目标模式 |
| `integrations/` | `mcp`, `lsp`, `integration`, `stream`, `model-routing` | MCP 客户端(stdio / streamable-http 含 PKCE OAuth)、LSP、外部集成(安全扫描 / Webhook)、流式会话后端(含 cron / autopilot / 队列)、自动切换模型内置 `RuntimePlugin` 本体 |
| `runtime/` | `core`, `session`, `exec`, `cli`, `zhuye`, `py` | `AgentThread` + `StateGraph`(core)、共享会话装配(session 托管 `default_runtime_plugins` 与会话审计)、headless + serve(exec)、CLI 入口(cli)、库门面 + Builder(zhuye)、PyO3 绑定(py) |

分层规则:理想依赖只允许从上往下流动。`protocol` 在最底,任何层都可以依赖它;
`runtime` 在最顶,聚合所有层对外暴露入口。`orchestration` 与 `integrations`
同处中上层,通常互不依赖,只共同依赖 `abilities` / `resources` / `protocol`。
当前仓库按 crate 维度存在以下**已知且无环的跨层依赖例外**（以各 `Cargo.toml` 为准）：
- `abilities` → `resources`:能力原语复用配置、文件、权限、沙箱、git、审计、持久化与遥测底座（`compact`→`telemetry`、`hooks`→`{config,permissions}`、`llm`/`memory`/`skills`→`fs`、`notes`/`prompt`→`config`、`recovery`→`git`、`tools`→`{fs,permissions,sandbox,audit,git,rollout}`）；
- `resources` → `abilities` / `orchestration` / `integrations`:`ast`→`tools`、`audit`/`rollout`/`telemetry`→`sanitize`、`config`→`llm`、`wasm`→`{hooks,tools}`，`plugin` 为插件加载聚合点依赖 `{tools,hooks,skills,llm,prompt,sanitize,mcp,subagent}`（因此 `tools`/`hooks` 不得反向依赖 `ast`/`wasm`/`plugin`）；
- `orchestration` → `runtime`:`subagent` 与 `discussion` 依赖 `core` 以复用 `AgentThread` 执行引擎。

## 3. 协议与会话生命周期

客户端与引擎之间只有一套契约,定义在 `protocol` 层,贯穿 exec / serve /
lib 门面 / SDK:

- **`Submission` / `Op`** —— 客户端 → 引擎。一个 `Submission` 携带一个
  `Op`(用户输入、工具审批回执、compact、rewind、set_permission_mode、
  query_guard_stats 等)。serve 模式下 stdin 每行一个 `Submission` JSON。
- **`Event` / `EventMsg`** —— 引擎 → 客户端。每个 `Event` 带一个
  `msg: EventMsg` 变体(turn_started / agent_message_delta /
  tool_call_begin / tool_execution_request / approval_request /
  turn_complete / …)。serve 模式下 stdout 每行一个 `Event` JSON。
- **`Item` 基础类型** —— `ContentBlock` / `ToolError` / `ChatMessage`
  等共享数据结构(`item.rs`)。`Item` 是这些类型的模块概称,没有同名公开
  类型。
- **`RolloutRecorder` trait + `RolloutRecord`** —— 持久化。JSONL
  落盘(`~/.zhuye/sessions/YYYY/MM/DD/<thread>.jsonl`),记录
  `SessionMeta` / `Message` / `Compaction` / `Fork` / `Checkpoint` /
  `DiscussionTranscript` / `TokenCount` 等。

### v0 冻结与 additive 规则

**Protocol v0 已冻结**:新增 `Op` / `EventMsg` 变体属 non-breaking,
**不可改动既有变体**(改字段 = breaking,禁止)。wire 稳定性是所有客户端
(TUI / exec / serve / SDK)共同的前提;判别符为 serde `snake_case`,
**容忍未知 `"type"` 是客户端义务**。

近期的 additive 例子(只增不改):

- `QueryGuardStats` / `GuardStats`(prompt injection guard 裁决统计快照);
- `ToolCallEndEvent` 新增可选 `args` 字段(带出工具调用参数);
- `tool_call_args_delta`(流式工具参数增量);
- `submission_closed`(非 turn 操作确定性收尾)；
- `workspace_changes`（`WorkspaceChangesEvent`，回合收敛交付物与工作区 git diff 汇总）；
- `QueryPlugins` / `PluginsConfigured` / `PluginState`（46 个 `Op` / 76 个 `EventMsg` 变体；握手广播与实时查询当前生效插件与 `PluginProfile` 快照）；
- `ReviewDecision::ApproveEdited`（工具审批前修改参数并重跑门禁检验）。

完整 wire 语义、握手、并发顺序、远程工具执行流、退出与错误格式见
[sdks/PROTOCOL.md](../../sdks/PROTOCOL.md);hooks 在 serve 上的默认行为(内置
hook 默认不启用)见该文档 §3.1。

## 4. 一轮执行与状态转移

引擎的处理没有黑魔法。`AgentThread`(`core`)持有 `Submission` 的
`mpsc` 通道并 `tokio::spawn` 启动 `submission_loop`;`submission_loop` 循环
接收 `Submission` 分派 `Op`,其中 `UserInput` 分支构造并运行 4 节点
`StateGraph`(`crates/runtime/core/src/agent_thread.rs`、`AgentThread::new`
与 `submission_loop/{mod.rs, turn_runner.rs, session_ops.rs, approval_ops.rs,
input.rs, prompt_ops.rs, side_channel.rs}`)。

`StateGraph` 走 **4 节点**:`PreLoop → ModelCall → (ToolExec → PreLoop)* →
CheckStop`。转移由 `GraphNode::next(has_tool_calls)` 用枚举 + match 手写,
不引入 petgraph(`crates/runtime/core/src/graph/mod.rs`):

- `PreLoop` → `ModelCall`(无条件)
- `ModelCall` 有工具调用 → `ToolExec`;无工具调用 → `CheckStop`
- `ToolExec` → `PreLoop`(工具结果回灌模型,继续多步推理)
- `CheckStop` 允许 → 结束 turn;发现在飞异步子代理 → 挂起等待,结果落盘
  并注入后回 `PreLoop`(同轮续跑,见 `graph/nodes/check_stop.rs`);
- `CheckStop` 计划收尾守卫 → Plan 模式下若已写入 `.zhuye/plan/` 草稿但
  未调用 `ExitPlanMode`,`PlanTurnState::try_veto_text_completion` 否决纯文本
  收尾并注入提醒回到 `PreLoop`(最多 2 次);
- `CheckStop` Stop hook 否决 → 反馈追加历史后回 `PreLoop`(强制续跑,见
  `graph/nodes/check_stop.rs`)。

```
PreLoop ──▶ ModelCall ──▶ ToolExec ─┐
   ▲            │  ▲               │
   │            ▼  │               │
   │         CheckStop◀────────────┘
   │            │
   │   (Stop hook 否决 → 回 PreLoop)
   │            │
   └────────────┘   (允许 → turn 结束)
```

各节点职责:

| 节点 | 职责 |
|------|------|
| PreLoop | 压缩 escalation 判定(按同一次模型上报校准后的水位逐级升级)、hooks 前置处理、history 组装、转向队列收割 |
| ModelCall | 经 `RoutingPolicy` 解析主模型后调用 `ModelClient`(SSE 流式),产出文本/思考增量与工具调用 |
| ToolExec | 审批 gate 检查 → 经 `ToolExecutionQueue` 执行工具(内置 / MCP / 远程)→ 结果回填 history;Plan mode 在此切换 |
| CheckStop | 模型无新工具调用时判定回合结束;有在飞异步子代理时先挂起等待并把结果注入上下文;分发 Stop hook,可否决强制续跑 |

Stop hook 否决时,`check_stop` 按决策叶子的 `deny_reason` 判定否决,把 hook
注入的提醒(如失败测试输出)以 `<system-reminder>` User 消息追加进历史,然后
回到 `PreLoop` 让模型看到否决原因并续作;`stop_hook_attempts` 计数,
max-iteration 安全阀兜底防止无限续跑。

异步子代理(`call_<role>` 的 `mode="async"`)的挂起 / 激活也在 `CheckStop`:
模型不再发工具调用但仍有子代理在飞时,节点先挂起等待,把结果(走与工具回执
相同的上下文预算)作为尾部 user `<system-reminder>` 注入并写入会话记录,再回
`PreLoop` 在同一轮内续跑。异步子代理**不跨越派发它的回合**:父回合收尾时
`submission_loop` 调 `PendingSubagentRegistry::abandon_turn` 放弃仍在表的
条目,后台任务随之取消子代理 —— 打断父回合即级联取消,与同步模式一致。

异常与取消:`model_call` / `tool_exec` 因错误或 `CancellationToken` 触发而
返回 `None` 时,turn 为**异常结束**,不标记 `completed_normally`;只有
`CheckStop` 自然终止**且回合令牌未触发**才置位(`GraphNode::is_natural_stop`
—— 等待异步子代理时被取消的 `CheckStop` 同样返回 `None`,不算自然完成)。
取消来自用户中断、超时或预算耗尽,`TurnHandle` 随之关闭。

### 编排、路由、恢复的实际消费点

- **目标续作。** 启用默认插件 `goal-mode` 并经 `EnterGoalMode` 启动后,每轮 `finalize_turn` 在发射 `EventMsg::TurnComplete` **之前**通过 `GoalSnapshotSource` / `GoalModePlugin` 挂钩推进 `GoalController::on_turn_end_with_signals` 完成回合内结算与遥测上报。未完成时续作文本推进
  `steering_queue`:队列驱动模式(`__queue_goal_driver__`)等待宿主/队列投递下一条 `UserInput`;
  独立直连 `/goal` 模式则设置 `wake_standalone_goal`,由 `submission_loop` 自动提交下一轮
  `goal-cont-*` 续作回合(受 `MAX_STANDALONE_GOAL_TURNS = 16` 或 `[goal].max_turns` 安全上限保护)。
- **流水线失败策略。** `Abort` 与 `ContinueCollect` 都不提前结束循环。
  失败节点的下游一律 `skipped`,没有依赖的旁支照跑。总状态分别是
  `failed` 和 `partial`。
- **路由与摘要。** `model_call` 消费 `Role::Main` 的 primary,并与默认挂载的
  `ModelRoutingPlugin`(`BeforeModelCall` / `OnModelPoolExhausted` / `AfterModelCall` 生命周期 hook)
  协同完成分级、跨模型 `fallbacks` 与凭据 `QuotaTracker` 冷却。构造摘要器(`compact::LlmSummarizer`)时把
  `Role::Compact` 的 primary 拷进 `model_name`,只对该单 spec 调用而不读取 compact 的 fallbacks。
  子代理用启动时的主模型,或 `[subagent_models]` 的独立 registry。
- **上下文恢复与防毒化。** 活跃文件只在 `compact_triggered`(任意非 Noop 压缩)时重读;
  `SessionLedger` 统一负责从 JSONL 恢复水合可见消息;子代理登记与会话笔记每个 `pre_loop` 注入;
  `PromptPrefixCache` 协调系统提示词前缀缓存与原子失效;`PoisonDetector`、`ReasonCode`/`ContinuityNotice`
  与 `SystemReminderEnvelope` 负责防毒化检测与结构化提醒注入。

## 5. 节点上下文与能力装配

`NodeContext` 是一个**可廉价克隆**的回合级依赖包(`submission_loop/turn_runner.rs`),
每个 `StateGraph` 节点持其 clone。字段按职责分组:

- **身份与回合**:`turn_id`、`session_id`(M5,跨 turn 稳定,供 rollout
  recorder 标记同 session)、`sub_id`。
- **模型与路由**:`model`(`Arc<RwLock<String>>`,热重载切 model 下一请求立刻
  生效)、`policy`(`RoutingPolicy`,角色 → spec slot)、`registry`
  (`SharedModelRegistry`,凭据池内自动切下一个)、`effort`(会话级 reasoning
  effort,`/effort` 切换影响下一轮)。
- **hooks 与工具**:`hook_engine`(`HookEngine`)、`tools_queue`
  (`ToolExecutionQueue`,内置 / MCP / 远程统一入口,内挂审批、流预算与脱敏)、
  `strict_tool_journal`(工具执行账本严格模式)。
- **事件与取消**:`event_tx`(`mpsc::Sender<Event>`)、`cancel`
  (`CancellationToken`)、`approval_gate`(回合级审批 gate,headless 免确
  认时为 None)、`last_abort_reason`。
- **预算与用量**:`max_iterations`、`session_usage`(会话累计 token)、
  `token_budget`(硬上限,累计超阈值 `model_call` 提前返回 None)。
- **压缩、缓存与环境**:`env`(`NodeRuntimeEnv`,轻量运行时环境视图,替代整颗
  `AgentConfig`)、`compaction`(`CompactionHandles`,内含 `force_compact_next`
  与 rapid-refill 锚点)、`cache`(`CacheHandles`,前缀缓存与保温句柄)、
  `steering_queue`、`todos_slot`、`todo_persistence`。
- **可观测、子代理与交互状态**:`telemetry`(`TelemetrySink`,None = 关闭)、`goal_snapshot_source`(`Option<Arc<dyn GoalSnapshotSource>>`,由 `GoalModePlugin` 注册供 `AgentThread::goal_snapshot()` 只读查询)、`interaction_source`(`Option<Arc<dyn InteractionSource>>`,供 `PlanModePlugin` 聚合挂起规划审批)、`recorder`(`RolloutRecorder`)、`pending_subagents`、`subagent_status`。
- **Plan mode 与 Prompt SPI**:规划工具 / `PlanModeGate` / `PlanCoordinator` 与 `PlanModeOpHandler` 由 `PlanModePlugin` 托管;提示词库、模型策略与工具描述覆写通过 `PromptSectionContributor` / `SmartPromptOpHandler` / `PromptCacheInvalidator` 由 `SmartPromptPlugin` 托管(三者默认开启,`profile = "pure"` 或 `disabled_plugins` 时可完整剥离)。
- **沙箱与策略**:`sandbox_override`(OS 沙箱策略)、`allow_git_write`、
  `approval_policy`、`sandbox_policy`(每 turn 覆盖并透传给子代理)。

能力装配:`AgentThread::new` 与 `zhuye_session::default_runtime_plugins` 协同将 sanitizer(输出密钥脱敏)、`HookEngine`(含 builtin + 插件 hook)、prompt injection guard、`prompt_sections_sink`、`traffic_transforms_sink`、`open_session_audit_log`、会话级 permission_mode 句柄与 permission resolver 注入 `ToolExecutionQueue` 与 `NodeContext`;默认装配包含 `plan-mode`、`goal-mode`、`smart-prompt`、`model-routing`、`background-watch`、`privacy-masking` 等 16 个进程内 `RuntimePlugin`(及 `smart-switch` 门控编排),并受 `[plugins].profile`（`standard` / `pure`）与 `[plugins].disabled_plugins` 控制,支持热重载时按需平滑更新。工具面裁剪见下节。

### 工具面裁剪(发给 LLM 的 schema)

发给 LLM 的工具 schema 由 `ToolRegistry::list_specs()` 产出后再经 PreLoop
过滤 —— 未注册或被裁剪的工具**根本不进 prompt**。核心内置工具共 **25 个**
(`BUILTIN_TOOL_COUNT`)= 22 无条件 + 3 门控插件工具(`web_search` /
`notebook_edit` 默认开,`deferred_call` 默认关;可经 `[plugins]` 的
enabled / disabled 列表与 `profile` 控制,禁用后不进注册表)
(`builtin_tools.rs`,三条路径 exec / serve / lib facade 共用这一份注册
清单):`echo`、`bash`、`background_status`、`read`、`write`、`edit`、
`delete_file`、`grep`、`glob`、`EnterWorktree`、`ExitWorktree`、`ast`、
`web_fetch`、`web_search`、`ask_user_question`、`ask_user`、
`request_human_input`、`tool_search`、`image_view`、`notebook_edit`、
`deferred_call`、`brief`、`get_context_remaining`、`checkpoint`、
`rewind`(`EnterPlanMode` / `ExitPlanMode` / `PlanWrite` 已随 `PlanModePlugin` 注册，`goal` 随 `GoalModePlugin` 注册)。注意:这是核心注册清单,**不是全集** —— 编排、cron、插件可再注册其他工具。

裁剪有三层入口,按"面向谁"划分:

1. **Agent 定义层(Markdown frontmatter,主入口)**。放在
   `.zhuye/agents/`(workspace)或 `~/.zhuye/agents/`(home;同名时 home 覆
   盖 workspace),`zhuye exec --agent <name>` 激活。语义为**白名单 ∩、黑名
   单 −、`readonly` 排除变更类**;三字段全空则不过滤(向后兼容)。在
   `PermissionMode::Plan` 与 `PermissionMode::Prompt` 模式下,`pre_loop`
   还会强制移除 `write` / `edit`(Plan 模式下 LLM 只能使用路径受限的
   `PlanWrite`)。
2. **子代理层(config.toml / Markdown)**。`[[subagents]]` 的
   `allowed_tools` 白名单决定子代理工具面;spawn 时为子代理构造**仅含白名
   单工具**的过滤后 registry。来源合并优先级(后者覆盖同名):
   `~/.zhuye/subagents/*.md` → workspace `.zhuye/subagents/*.md` →
   config.toml `[[subagents]]`。
3. **代码层(ToolRegistry API)**。库用户经 `agent.thread().tools()` 拿
   registry 直接增删;`register_except` 签名带 source 首参:
   `registry.register_except(source, tools, excluded)`。

## 6. 设计决策

- **Protocol v0 已冻结**:新增 `Op` / `EventMsg` 变体 = non-breaking,不可
  改动既有变体。wire 稳定性是所有客户端共同的前提。
- **StateGraph 用 enum + match 手写转移**:4 节点固定结构,不引入 petgraph ——
  控制流显式、可审计,这是框架相对黑盒 agent 循环的核心差异之一。
- **`ToolError` 定义在 `protocol` 层**(`item.rs`):打破
  `tools ↔ hooks` 循环依赖(让 `HookEvent::PostToolUseFailure` 能携带它),
  错误类型下沉到公共契约层。
- **错误处理**:`thiserror` / `anyhow` 是约定而非排他规则 —— 库 crate 用
  `thiserror`(错误类型显式),应用层(exec/cli)用 `anyhow`(错误链传
  播);core 两者都用。
- **MSRV 与 edition**:Rust stable,**MSRV 1.89**、`edition = "2024"`(安全
  依赖面要求,见根 Cargo.toml `workspace.package`)。
- **JSONL stdout,日志 stderr**:`zhuye exec | jq` 不破坏 —— 事件流与诊断
  日志严格分流,管道消费方永远拿到纯 JSONL。
- **serve 是嵌入入口,不是开发助手**:内置 hook 默认不启用(exec / TUI 保持
  "未配置 = 全启用"),避免 verification 之类 Stop hook 在宿主 cwd 跑测试。
  serve 的宿主是 SDK 使用者的进程,而非开发者本人。
- **profile 策略**:`[profile.release]` 用 thin LTO 供发布分发;
  `[profile.release-fast]` 无 LTO、高并行度(opt-level 2、关闭 incremental),供
  本地快速迭代;`[profile.dev]` 开启 `incremental = true` 与 `debug = "line-tables-only"`（外部依赖 `debug = 0` 走 `sccache`），`[profile.test]` 关闭 incremental 省磁盘（见根 Cargo.toml 注释）。
## 门面映射

`zhuye` 库门面(`crates/runtime/facade/src/lib.rs`)向上汇聚了各底层 crate 的核心类型,宿主只依赖 `zhuye` 即可直接导入:

| 门面模块 / 导出组 | 来源 crate | 核心导出举例 |
|---|---|---|
| 构建器与核心线程 | `core`、`zhuye` | `Zhuye`、`ZhuyeBuilder`、`AgentThread`、`AgentConfig`、`TurnHandle`、`SideChannelDriver` |
| 协议契约 | `protocol` | `Submission`、`Op`、`Event`、`EventMsg`、`PermissionMode`、`ReviewDecision` |
| 模型与任务预算 | `llm` | `ModelClient`、`ModelRegistry`、`ProviderKind`、`RateCard`、`TaskBudget` |
| 工具与 Hooks | `tools`、`hooks` | `Tool`、`ToolRegistry`、`ToolOutput`、`ProvenanceMode`、`HookEngine`、`HookDecision` |
| 上下文与记忆 / 提示词 | `memory`、`skills`、`prompt`、`compact`、`agent-def` | `MemoryStore`、`SkillsCatalog`、`PromptLibrary`、`Compactor`、`AgentDefinition` |
| 持久化、遥测与审计 | `rollout`、`telemetry` | `JsonlRolloutWriter`、`replay`、`TelemetrySink`、`ActivityLogger` |
| 编排与调度 | `subagent`、`discussion`、`task`、`stream` | `SubAgentFactory`、`DiscussionOrchestrator`、`TaskManager`、`CronScheduler`、`QueueScheduler` |

- **facade 导出数量不写死**:`zhuye` 库门面的 re-export 数量随版本持续变
  化,上表只作结构映射;`stream` 的 cron / autopilot / 队列类型已通过
  facade re-export(`crates/runtime/facade/src/lib.rs`)。
