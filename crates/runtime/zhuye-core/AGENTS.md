# zhuye-core AGENTS.md

> **何时读我**：改 `AgentThread` / StateGraph 引擎、回合级上下文（`NodeContext`）、节点实现、side-channel 旁路 agent 或会话恢复逻辑时，读本篇。

## 模块概述

运行时引擎本体：`AgentThread` 持有 submission 通道，`submission_loop` 消费 `Submission` 并驱动 4 节点 StateGraph 跑完一轮 turn，全程经协议层发事件。

## 核心文件导航

| 文件 | 一句话职责 |
|------|-----------|
| `src/graph/mod.rs` | `GraphNode` 四节点枚举与 `next` 转移表，`StateGraph::run` 主循环 |
| `src/graph/nodes/` | 四个节点的实现：`pre_loop` / `model_call` / `tool_exec` / `check_stop`；`nudge` / `retry` 是节点内复用的子例程模块，**不是**图节点 |
| `src/graph/state.rs` | `AgentState` 回合状态载体，节点间传递（`MessageHistory::seed_once` / `TurnMetrics::record_model_usage` / `TurnMeterSnapshot` 只读计量快照封装不变式） |
| `src/submission_loop/` | 分模块事件循环：`mod.rs`（`SessionShared`/`LoopState` 主循环 + SPI 调度：`OpHandler` / `PromptCacheInvalidator`）/ `turn_runner.rs`（`NodeContext`、单轮运行与 `finalize_turn` 回合结算）/ `input.rs` / `session_ops.rs` / `prompt_ops.rs` / `side_channel.rs` / `approval_ops.rs` |
| `src/ledger.rs` | 会话恢复水合单一账本 `SessionLedger`（单次遍历 rollout、`mutable_memory`/`mutable_persona` 恢复与 `handle_rewind` 污染/待办/缓存同步） |
| `src/prompt_cache.rs` | 系统提示词前缀缓存单一事实源 `PromptPrefixCache` / `PrefixKey`、原子 `invalidate()` 与有界 `patch_todo_section` |
| `src/reminder.rs` | `SystemReminderEnvelope` 系统提醒统一信封（块式 `wrap` / 内联 `wrap_inline` / 消息包装） |
| `src/plan/`（已迁至 `zhuye-session`） | Plan / Goal / SmartPrompt 已通过 `InteractionSource` / `GoalSnapshotSource` / `OpHandler` SPI 抽入 `zhuye-session::bundled_plugins/`；`AgentThread` 保留只读 `goal_snapshot()` 与 `pending_interactions()` |
| `src/session_io.rs` | 会话广播序号（`SessionSeq`）、双路扇出（`fan_out_session*`）、best-effort rollout 落盘与权限模式变更通告 |
| `src/config/` | 会话配置中心：`AgentConfig`、`InheritablePolicy`（子代理策略继承单一入口）与 `handles.rs` 窄化子视图（`NodeRuntimeEnv` / `CompactionHandles` / `CacheHandles`） |
| `src/agent_thread.rs` | `AgentThread`：持有 submission 通道、`session_event_sender()` 与每 turn / 每 session 的事件分发 |
| `src/cache_warming.rs` | v1.x prompt cache 保温调度器:候选槽 / 单飞 / 代际失效 / 事件出口 |
| `src/side_channel/` | side-channel 旁路 agent 的注册表与驱动（并发旁路） |
| `src/resume.rs` | `RolloutRecord` → `ChatMessage` 的纯映射，恢复历史用 |
| `src/steering_queue.rs` | 下一轮 steer 输入队列 |
| `src/misc/` | (`#[cfg(feature = "experimental")]` 门控) 引擎杂项三组：`f63`(干跑预览 / 回合截止 / 迟到审批)、`f64`(sudo 凭据 / 通知投递栈 / 系统权限引导)、`f65`(ADR / 错误人话化 / CLI↔GUI 行为差异) |

## 本地契约与同步点

- 显式工具限制产生的空集是有效过滤结果；未配置限制时保留旧注册表回退，计划模式强制收尾也须保留 agent 限制。

- **StateGraph 是手写 `enum` + `match`**，转移表集中在 `src/graph/mod.rs` 的 `GraphNode::next`；本 crate 的 `Cargo.toml` 不依赖 petgraph 等图算法库，换成库实现属于架构级改动。
- **节点提前终止有三态**：自然结束（`CheckStop` 终止且**回合令牌未触发**时置 `state.completed_normally`，判定在 `GraphNode::is_natural_stop`）、取消（`CancellationToken` 触发）、错误（`model_call` / `tool_exec` 返回 `None`）。只有自然结束算正常完成，取消与错误都不置该标记 —— `CheckStop` 在等待异步子代理时被取消同样返回 `None`，不算自然完成。
- **`NodeContext` 是回合级依赖的唯一装配点**：定义与组装都在 `src/submission_loop/turn_runner.rs`（`crate::submission_loop::NodeContext` 公开路径保持兼容）。它携带 model spec、路由策略、model registry、`HookEngine`、工具执行队列、事件通道、取消令牌、审批 gate、在飞异步子代理登记表（`pending_subagents`），并通过 `NodeRuntimeEnv`、`CompactionHandles`、`CacheHandles` 窄化子视图与 `InteractionSource` / `GoalSnapshotSource` / `PromptCacheInvalidator` SPI 注入策略与句柄，不再整颗透传 65+ 字段的 `AgentConfig`，亦不直接耦合 `PlanCoordinator` / `GoalController` / `PromptLibrary`（模型配额与路由由 `model_call` 派发 `BeforeModelCall` / `OnModelPoolExhausted` / `AfterModelCall` 钩子交由插件承载）。
- **Plan / Goal / SmartPrompt 通过纯核 SPI 挂接**：核心在禁用对应默认插件或置为 `Pure` profile 时可无损剥离上述三者；启用时由 `zhuye-session::bundled_plugins/{plan_mode,goal_mode,smart_prompt}` 注册工具、gate/stop hook、`OpHandler`（`EnterPlanMode` / `PlanApproval` / `EnterGoalMode` / `ExitGoalMode` / `PromptCommand`）、`InteractionSource`（归并 `pending_interactions()`）与 `GoalSnapshotSource`（归并 `goal_snapshot()`），禁用状态下对应 `Op` 返回单次 `Error(code = "plugin_disabled")` + `SubmissionClosed`。
- **核心 `model_call` 的纯净单模型边界**：核心循环仅负责根据单个有效 `model_spec` 从对应 `CredentialPool` 选取凭据发起请求与同池重试；`effort_model_routes`、`SpecSlot.fallbacks`、`TierRouter` 与配额冷却逻辑全部由外部/内置插件（`model-routing`）通过 `HookEngine` 驱动，`SwitchModel` 时核心同步更新 `request.model`、提示词层与工具描述覆盖。出站前串行执行 `LlmTrafficTransform` 管道（fail-closed 拦截错误），流式消费循环对 UI 增量通道实时还原占位符同时保持历史记录与 rollout 处于脱敏态；`ToolExecutionQueue` 在会话内存中还原工具参数并二次校权后再派发执行。
- **Stop hook 否决续跑、Goal 回合内结算与共享工具守卫**：
  - `src/graph/nodes/check_stop.rs` 派发 `HookEvent::Stop`，被否决时累加尝试计数、经 `reminder::SystemReminderEnvelope` 投递提醒并回 `PreLoop` 强制续作；
  - `src/submission_loop/turn_runner.rs` 的 `finalize_turn` 在发射 `EventMsg::TurnComplete` **之前** 经 `TurnSettled`（`ScheduleNextTurn` / `InjectMessage` / `EmitEvent` 决策）与 `GoalModePlugin` 推进目标结算并透传扩展 `EventMsg` 到事件流，保证协议完成事件即携带已结算的目标状态与交付物/遥测事件；
  - `PreLoop` 压缩决策统一委托 `zhuye_compact::CompactionSession::run_step`（统一 `[0.7x, 1.0x)` 窗口与 rapid-refill）；
  - `tool_exec` 统一消费 `ToolExecutionQueue` 返回的 `post_hook_reminders`、经 `zhuye_tools::limit_model_content` 执行模型侧结果预算截断落盘，并共享 `ToolContext.loop_guard`（不再内置第二份循环签名守卫）；
  - `src/misc` 由 `#[cfg(feature = "experimental")]` 门控（`SystemReminderEnvelope` 已晋升至常驻模块 `src/reminder.rs`）。
- Stop 派发同时携带当前回合上下文；外部命令式 hook 的 `workspace` 必须随 worktree 切换变化。
- **异步子代理的挂起 / 激活**同样落在 `src/graph/nodes/check_stop.rs`：节点先查 `ctx.pending_subagents`（在飞异步子代理登记表，`zhuye_tools::PendingSubagentRegistry`）。有在飞项说明模型只是**还没拿到结果**，回合应挂起等待而非结束 —— `wait_any` 拿到结果后把结果作为尾部 user `<system-reminder>` 注入 `state.messages`，再回 `PreLoop` **在同一轮内**续跑。五条要点：①顺序上**先等子代理、再判 Stop hook**（让模型先看到结果再决定是否收尾）；②注入的结果**要落盘**（`role=user` 记录，与 steering 插话同格式、同回合）—— 引擎每轮从 rollout 重建历史，不落盘的结果下一轮就只剩「已派发」占位回执；正文走 `tool_exec::limit_model_tool_output`，与同步工具回执同一套上下文预算；③等待被取消时直接返回 `None`，不要为了绕开「`CheckStop` 的 `None` = 自然完成」而返回 `PreLoop` —— 那会让已取消的回合完整跑一遍前置流水线（hook / 压缩 / steering 收割），自然完成的判定已由 `is_natural_stop` 挡住；④**异步子代理不跨越派发它的回合**：回合任务在 `graph.run()` 返回后调 `pending_subagents.abandon_turn(&turn_cancel)`，放弃本回合仍登记在表的条目（正常收尾为空操作）。不做这一步，被打断的回合的子代理会继续跑完，结果被之后某个回合当成待回填结果注入；卡在审批上的子代理还会让此后每个回合收尾都为它挂起；⑤等待与取走**按回合令牌筛选**（`wait_any_for(&ctx.cancel, …)`）—— 登记表是每线程一份，同线程可能并发跑多个回合，无差别等待会让 A 回合的子代理结果注入 B 回合的上下文。
- **SessionMeta 落盘前的通告不持久化**（`src/submission_loop/mod.rs` + `src/session_io.rs`）：权限模式切换 / plan 派发发生在会话头未写（`meta_written=false`）时只广播内存事件，待会话头落地后按需补记 —— 保证 JSONL 物理首行是 `SessionMeta`，rollout 索引依赖此前置（索引侧的恢复兜底见 resources 层篇 `zhuye-rollout` 条目）。
- **assistant 内容按步骤增量落盘**：`graph/nodes/mod.rs::persist_assistant_step` 在每次 `model_call` 产出（文本 + 工具调用）和每批 `tool_exec` 结果后立即写一条同 `turn_id` 的 assistant 记录。回合收尾不再整体重写，否则回填会把历史读两遍。流被取消时，已流出的半截文本由 `preserve_interrupted_text` 就地落盘。消费端 `RolloutRecord::coalesce_turn_messages` 按回合同角色把数组内容拼回一条，块顺序与旧的整体记录一致。
- **缺失工具回执的恢复**：恢复时为未配对调用合成错误结果,说明执行结果未知且可能已有副作用;不得断言工具未执行或自动重放。
- **执行记录回合身份**：每批 forwarder 注入当前 session / turn 和 recorder;恢复后的未知执行仅在首个实际用户回合通知宿主并写入尾部提醒。
- **串行回合**：`AgentConfig.serial_turns` 默认关闭;开启后按 FIFO 调度,使用任务退出通知而非活动表判定上一轮已结束。问答先分流,中断或关闭要为每个排队输入发中止终态;无 recorder 或回放失败时用进程内历史兜底。成功回放的空历史仍是权威结果,显式回退删除历史后即作废旧兜底副本。
- **历史快照边界**：每个回合写 `HistorySnapshot` 记录所读取的回放条数和最后消息所属回合;这是当次读取边界而非全局序号,并发回合可能共享工作区。
- **任务树预算**：根回合创建账本,子代理显式继承;模型尝试和缓存保温在发起前原子预留,摘要在任务作用域内使用同一账本。空闲保温在根回合结束后仍受截止时间约束,结算后向会话发布带原任务及回合标识的快照。未知用量保守按估算独立记账;`TaskBudgetSnapshot` 为时点快照,不得累计。
- **子代理续派**：子会话串行并以内存中的完整历史续派,保留首轮未写入子日志的父上下文;每次派工前通过会话预算槽注入当前根任务账本。模型在工具结果后的独立提醒中获得会话 ID,原结果正文保持不变。
- **来源与动态上下文**：工具结果来源及污染状态写入结果元数据,并在工具批次后追加独立说明,避免改写结构化正文。说明作为一条尾部消息,随选中的工具回执传给子代理。压缩时记录污染快照,恢复时重建。`dynamic_context` 默认关闭;开启时记忆和待办不进入稳定核心提示词,版本变更时追加尾部状态,恢复时从结构化快照和同回合 TodoWrite 成功回执重建最新清单,用户文本中的同形信封不能更新待办;待办更新与压缩快照共用异步写入锁,防止旧快照覆盖已落盘的新待办;回退成功后从保留记录重建独立的待办槽。
- **工具输出上下文预算**：`tool_exec` 先向宿主发原始工具结果，再对全部来源的模型文本按至多 12 KiB 门槛处理；`tool_results` 可设更小门槛、预览字符数与是否落盘。默认保留最多 8 KiB 头尾预览、标记原文偏移，并将提示计入预算后安全溢出到工作区供 read 读回；该回执同时进入模型与 rollout，保证恢复一致。图片块保持原样。
- **压缩动作判定**：压缩器返回修改后的消息列表时，即使只截断而删除数为零，也须发送事件并记录审计；Noop 不回写、不登记。快速回填守卫上膛有两个条件，缺一不可：①**校准水位降到触发阈值下**（`below_trigger`）②**本地估算可信**（校准比例未撞上限 3.0 —— 模型上报的 token 数远大于引擎自己的估算时，「水位降了」可能只是估算偏差的产物）。此外守卫判定 `Skip`（跳过本轮压缩）时**也推进窗口锚点** —— 跳过的轮次消耗的模型步数照样计入窗口，不推进会让熔断窗口提前过期、连续计数被清零，死循环得以反复喘息。
- **手动强制压缩（`Op::Compact`）的 force 语义必须穿透到压缩阶段**：`compact_outcome` 的 `force` 参数会一路传进 microcompact / smart_prune —— 两阶段各自用自己的本地估算再判一次阈值，force 不穿透就会被整段跳过（手动强制压缩静默失效）。force 时 smart_prune 的裁剪目标降到 0（按 trigger 推导的目标会让裁剪循环一次都不执行），且 microcompact 之后不因「水位低于阈值」提前返回（microcompact 只替换工具结果正文、不删消息，提前返回会让 force 只压缩工具结果就收工）。
- **压缩恢复与阈值**：每次决策读取当前模型及窗口并固定阈值快照；新压缩记录含消息快照，恢复时从该边界继续，旧记录仍按摘要兼容回放。
- **后台 shell 生命周期**：复用工具层独立进程组，会话取消或任务丢弃时先终止 Unix 同组后代，再回收直接子进程；自行脱组的后代不在保证范围。
- **失败任务的排空语义**（`src/background_tasks.rs::drain_undelivered_finished`）：`include_failed=false` 时 failed 任务不得从队列移除，只跳过投递、留在队列供 `background_status` 查询原始退出码。此前无条件 drain 全部终态任务再过滤会静默丢弃 failed 任务（v0.1.19 的 T29 回归）；改动此函数必须同时保住「不投递」与「可查询」两种口径。
- **side-channel 并发上限**由 `src/side_channel/registry.rs` 的 `MAX_CONCURRENT` 约束，它与子代理工厂的在途上限是两套独立计数器。side-channel 的三条不变式：①取消令牌**独立于主令牌**（非 `cfg.cancel` 子级，registry.start 显式声明）；②事件**不进主历史**——终态经 `fan_out_session` 扇出仅供观察，rollout 由工厂以 `recorder=None` 承诺不落盘；③审批/问答经 approval_bridge 回注原 thread 的 submission sender，**不得**在 side-channel 内绕过主会话审批门。
- **prompt cache 保温(`src/cache_warming.rs`)有四条不变式**,改动调度器或其钩子点前必读:
  1. **候选 = wire 请求逐字节克隆**:重放只允许改 `max_tokens=1` 与 `warm_replay` 标记,其余一律不动;且必须用 `model_call` 成功那次的同一 client(同凭据同缓存),不经 `ModelRegistry` 轮询。
  2. **零污染**:保温重放不写 rollout、不触发 hook、不进 `session_usage`、不发 `TokenCount`、不喂 `CacheBreakDetector`(旁路 `model_call` 天然成立);花费只进 quota_tracker、`WarmingStats` 与 `CacheWarming` 事件 —— 从 TokenCount 流算命中率 / 成本的口径不得被扰动。
  3. **代际失效**:`AgentConfig::cache_generation` 在 rewind / compact / model / effort / tools / prompt 切换 / 配置重载 / `RegisterTools`(serve)处 bump;任何新增「改变下一请求 wire 前缀」的变更点**必须**同步 bump,否则保温会刷新过期前缀。
  4. **决策在 zhuye-llm**:本模块只管调度;`evaluate` / TTL / 延时全部来自 `zhuye_llm::cache_warming` 纯函数,不得在本模块复刻算式。
- **缓存前缀稳定性纪律(5.3 审计结论)**:一切 turn 边界注入必须走**尾部 user `<system-reminder>` 追加**(append-only),禁止内联 `ChatMessage::System`(fold_system_messages 会折叠进 system 块,改写已发送前缀 → 缓存全量失效;实例修复:PreCompact InjectMessage)。默认模式仍影响前缀的动态点(启用 dynamic_context 时移入尾部):①todos checklist 注入 `compose_prompt_core`(todo 变更即改写 system 首块);②memory 检索结果注入 system 首块(演化/整合时变化);③子代理登记 / 恢复注入(已走 `<system-reminder>` 追加 ✓)。**Prompt Snapshot 只定格稳定 core**:①checklist 回放时按当前值拼回;②memory / persona 注入段纳入快照新鲜度校验(`PromptSnapshotSlot.mutable_memory` / `mutable_persona`,内容变化即本轮重渲染并发请求、随后按新前缀重捕获 —— 会话内写入的记忆 / CLI accept 的偏好不会被首次调用的冻结字节顶掉);③ephemeral 块(Active Tools / skills `(active)` / 固定迭代上限)回放时按本轮新渲染覆盖;当前迭代数只经尾部提醒传递,避免逐次调用改写前缀。改动这条链要同步 live 场景 `memory_write_recall_roundtrip` / `persona_profile_and_prefs` / `skills_activate_toolset`。
- **插件 `DynamicReminder` 段是请求级临时内容,不是对话历史**:插件提示词段的 `FrozenHeader` 进 system 块,`DynamicReminder`(如 turn-meter)由 `pre_loop` 渲染进 `AgentState.pending_plugin_reminder`,`model_call` 组装请求时作为**尾部** user `<system-reminder>` 消息追加(与 `ephemeral_text` 同型;提醒逐迭代变化,必须保持在尾部,落前缀段会使已发送前缀失效)—— 不写 `state.messages`、不落 rollout。修复原因:曾作为独立 user 消息 append 进持久化历史,Stage 2 默认开启 turn-meter 后逐迭代追加一条(turn_meter 行每次迭代都变,去重永不命中),导致长工具回路上下文膨胀触发 rapid-refill 误熔断,且提醒消息占据请求尾部 user 槽位、破坏「最后一条用户输入」语义(子代理 `context_tail` 窗口、假 provider 按 last-user 路由、google wire contents 角色序列)。改动这条链要同步 `pre_loop` 的 `dynamic_reminder_preserves_frozen_prefix_*` 测试与按 last-user 路由的测试网关(`tests/live/conftest.py` `_route`、`sc_schedule.py` cron router —— 它们须跳过 `<system-reminder>` user 消息)。
- 改了节点行为或事件发射顺序，要同步 `tests/functional/` 下对应的能力用例（断言到字段级），并按根 `AGENTS.md` 的验证矩阵跑 `./tests/run_all.sh functional`。
- **`TokenCount` 有两种语义，必须用 `turn_total` 区分**：`model_call` 每次成功调用发一条**单次调用快照**（`turn_total = false`）；回合收尾时 `submission_loop/turn_runner.rs` 另发一条**回合累计**（`turn_total = true`，数字 = 本回合逐次调用的累计，`provider` / `credential_label` / `model` 均为 `None`）。消费方把两者**一并累计**会让会话总量与费用翻倍 —— GUI 的 `sessionTotal` / `sessionCost` 因此只累计 `turn_total = false` 的事件。

## 禁止事项

1. 不要引入 petgraph 或其他图算法库——四节点转移是手写 `enum` + `match`。
2. 不要在节点里直接写 stdout / 网络；事件一律经 `ctx.event_tx` 走协议层。
3. 不要把 `NodeContext` 的字段拆到别的模块——它是回合依赖的单一装配点，热重载与审批都依赖这份结构。
4. 不要绕过 `ToolExecutionQueue` 直接执行工具调用。
5. 不要在 `src/graph/nodes/` 之外新增节点实现；节点集合与转移表是本 crate 的对外契约。
6. 不要在本 crate 引用 `zhuye-exec` / `zhuye-cli` / `zhuye` / `zhuye-py`。

## 注意事项

- `NodeContext` 里的 model spec 是 `Arc<RwLock<String>>` 共享副本，`zhuye-exec` 的配置热重载靠它切模型；改这个字段的类型会波及热重载路径。
- `src/resume.rs` 是纯映射，不碰 IO；恢复流程的落盘侧在 `zhuye-rollout`。
- 审批 gate 在 headless 免确认路径下是 `None`，不要假设它一定存在。
- 注释与文档一律中文；库 crate 用 `thiserror`。

## 深入阅读

- [docs/architecture/architecture.md](../../../docs/architecture/architecture.md) —— §4 一轮执行与状态转移、§5 节点上下文与能力装配
