# ZhuYe Serve Wire Protocol(v0 + SDK 扩展)

<p align="center">  <b>中文</b> · <a href="PROTOCOL.en.md">English</a>  </p>

`zhuye serve` 是常驻 stdio JSONL 会话服务:一个进程 = 一个常驻 AgentThread,
多轮对话共享内存状态。Python / TypeScript SDK 都构建在该协议之上 —— 本文档
是两套 SDK 的共同实现依据,也可供任何语言手写集成。

- **stdin**:每行一个 `Submission` JSON 对象(UTF-8,`\n` 分隔)。
- **stdout**:每行一个 `Event` JSON 对象。
- **stderr**:tracing 日志(人类可读,非协议数据;SDK 直接透传或丢弃)。

所有枚举判别符为 serde `snake_case` 字符串(协议 v0 已冻结:新增变体属
non-breaking,客户端必须容忍未知 `"type"`)。

---

## 0. 协议面与版本策略

### 0.1 三个协议面

| 面 | 载体 | 定义位置 |
|---|---|---|
| Submission(Op) | 客户端 → AgentThread 的 mpsc 通道;`zhuye serve` 上为 stdin 每行一个 JSON | `crates/protocol/protocol/src/op.rs` |
| Event(EventMsg) | AgentThread → 客户端;serve 上为 stdout 每行一个 JSON | `crates/protocol/protocol/src/event_msg/` |
| RolloutRecord | 持久化 JSONL(`~/.zhuye/sessions/YYYY/MM/DD/<thread>.jsonl`) | `crates/protocol/protocol/src/recorder.rs` |

三者共享 `ThreadId` / `TurnId` newtype 与 `ContentBlock` / `ToolError`
等基础类型(`item.rs`)。

### 0.2 版本策略

- 判别符 serde `snake_case`;未知变体容忍是**客户端义务**;
- 语义化承诺:Op / EventMsg 只增不改;如需字段演进,新增变体而非
  复用旧名;
- 改动既有变体字段属 breaking,禁止;
- serve 的 SDK 扩展(如 `submission_closed`)在本文单独标注引入版本;
- `RolloutRecord` 的持久化形态见 `crates/protocol/protocol/src/recorder.rs`:
  `SessionMeta`(首条)/ `Message` / `Compaction`(可选 `context_snapshot` 用于恢复压缩后的模型消息；旧记录无此字段时兼容回放)/
  `Fork`(分叉标记)/ `Checkpoint` / `DiscussionTranscript` /
  `TokenCount`(token / 成本索引)。文件 256 KiB 轮转 ×3,单条 16 KiB
  截断 + 密钥脱敏(见 [docs/specs/sanitize.md](../docs/specs/sanitize.md));
  `truncate_after` 支持 rewind 物理截断(先写 `.bak`)。
- `tool_execution` 记录含 `session_id`、`turn_id`、`call_id`、
  `tool_name`、`phase` 和可选 `is_error`;独立 `.tool-journal` 账本
  不随会话轮转或 rewind 删除。旧 reader 会跳过未知变体,不能展示本账本;
  新 reader 同时读取账本和会话记录,按调用身份对账。
- `history_snapshot` 记录回合读取历史时的 `turn_id`、`replay_record_count`、
  `last_message_turn_id` 和 `visible_messages`,不含消息正文;计数表示当次
  replay 返回的记录数,不是跨轮转的文件偏移。旧版本可能跳过未知记录,
  不能展示该边界;第三方严格反序列化器需要升级后才能读取新增变体。
- `provenance_snapshot` 在压缩边界或子代理结果写入历史前保存已观察与已污染来源键;
  工具结果的 `metadata.provenance` 含 `source`、`source_key`、`tainted`。
  旧版严格解码器需更新以读取新记录;来源标签不构成权限或沙箱决策。
- `dynamic_context_snapshot` 记录可选动态上下文中的待办状态,用于压缩后恢复;
  它是新增记录,旧版严格解码器需更新。

---

## 1. 启动与握手

```
zhuye serve [--resume <uuid> | -c | -r <N>] [--agent <name>] [--plan-mode] [--plugin <id>]... [--disable-plugin <id>]... [--plugin-profile <standard|pure>]
```

进程就绪后**主动**向 stdout 写两条握手期全局事件（按顺序先 `plugins_configured`，随后 `session_configured`，此时 stdin 还没有任何输入）：

```json
{"id": "", "msg": {"type": "plugins_configured", "profile": "standard", "active_plugins": ["plan-mode", "goal-mode", "smart-prompt", "..."], "disabled_plugins": []}}
{"id": "", "msg": {"type": "session_configured", "session_id": "<uuid>", "model": "...", "provider": "...", "approval_policy": "auto", "sandbox_policy": "workspace_only"}}
```

客户端以收到 `session_configured` 视为握手完成（建议超时 30s），`SessionConfiguredEvent` 原有字段保持不变；`plugins_configured` 属 additive 握手广播，公式化 SDK 会将其缓存在会话句柄上而**不**改变 `next_global_event` 首条事件为 `session_configured` 的约定。
`id == ""` 表示全局事件(不隶属于任何 submission)。

离线测试:`ZHUYE_MODEL=mock`(可选 `ZHUYE_MOCK_SCRIPT=<JSONL 路径>`)
启动内置 mock provider,免 API key、无网络。

## 2. Submission 输入(stdin)

```json
{"id": "<client-uuid>", "op": {"type": "user_input", "items": [{"type": "text", "text": "你好"}]}}
```

- `id` 由客户端生成(建议 uuid);该 submission 产生的所有 turn 事件都以
  同一 `id` 回到 stdout —— 这是客户端路由事件的关联键。
- 不带 turn 语义的 Op(如 `register_tools`)也走 Submission 信封,`id`
  可以为任意值(其错误回报用全局 `id=""`)。
- **坏行不终止会话**:JSON 解析失败时 serve emit `id=""` 的
  `error` 事件(`code: "invalid_submission"`),继续读下一行。

常用 Op(完整定义见 `crates/protocol/protocol/src/op.rs`):

| op.type | 字段 | 说明 |
|---|---|---|
| `user_input` | `items: [{type:"text", text} | {type:"image", data, mime_type} | {type:"file", path, range?} | {type:"local_image", path} | {type:"skill", name, args?} | {type:"question_answer", request_id, answers}]`, 可选 `thread_settings` | 提交一轮对话。`local_image` 按路径读盘转内联图片;`skill` 注入正文;`question_answer` 解除挂起的 `ask_user_question` gate(与 `ask_user_question_response` 同语义),不进对话内容 |
| `interrupt` | 可选 `child_id` | 打断当前 turn |
| `tool_approval` | `id`, `decision` | 响应审批请求。`decision` 是 `ReviewDecision`(serde snake_case):字符串 `"approve"` / `"approve_for_session"`,或对象 `{"approve_edited":{"edited_args":{...}}}` / `{"deny":{"reason":"..."}}` / `{"reject_for_session":{"reason":"..."}}` |
| `register_tools` | `tools: [{name, description, parameters}]` | **serve-local**,注册客户端自定义工具 |
| `tool_execution_response` | `call_id`, `output` | **serve-local**,远程工具执行回执 |
| `shutdown` | — | 优雅退出(见 §6) |
| `rescan_extensions` | `skills: bool`, `commands: bool` | **v1.x 新增(additive)**:运行时重扫扩展目录(skills 按启动目录序替换文件型技能,插件注入与内置包不受影响);不开 turn,应答 `extensions_rescanned` 后 `submission_closed` 收尾。`commands` 位当前恒回 `false`(命令正文实时读盘) |
| `query_guard_stats` | — | **F01 新增(additive)**:查询 prompt_guard 裁决统计(定义侧拦截/标注 + 输出侧拦截/标注四计数)。不开 turn,应答 `guard_stats` 后 `submission_closed` 收尾;guard 未启用时 `enabled=false` 且计数恒 0 |
| `mcp_elicitation_response` | `id`, `action`, 可选 `content` | **新增(additive)**:响应 MCP server 发起的用户交互请求(`mcp_elicitation` 事件)。`id` 配对事件的 `request_id`;`action ∈ accept/decline/cancel`;`content` 是表单值对象,键名取事件 `kind.fields[].name`(服务端 schema 属性名,不得改写),`link` 形态可省略。不回执时引擎按 TTL(默认 300s,`ZHUYE_MCP_ELICITATION_TTL_SECS` 可调)以 `cancel` 了结该请求(fail-closed) |
| `kill_background_task` | `task_id` | **新增(additive)**:主动终止一个正在运行的后台命令/进程任务(如长构建),并禁止该任务终态触发空闲期自动唤醒;未知 task_id 为 noop |
| `query_plugins` | — | **新增(additive)**:查询当前会话生效插件预设与开关快照；不开 turn，应答 `plugin_state` 后 `submission_closed` 收尾 |
| `rename_session` | `title` | **新增(additive)**:显式重命名会话标题，保证首行 `SessionMeta` 先落地后写入标题记录，广播 `session_title_updated` 后 `submission_closed` 收尾 |
| `query_pending_interactions` | — | **新增(additive)**:查询当前会话仍在等待人机应答的所有挂起交互快照；应答 `pending_interactions` 后 `submission_closed` 收尾 |
| `fork_at_turn` | `to_turn_id?`, `restore_files?`, `label?` | **新增(additive)**:从历史回合分叉出独立子会话（可选还原关联工作区 Git Checkpoint），应答 `session_forked` 后 `submission_closed` 收尾 |
| `unregister_tools` / `tool_execution_output_delta` | `names` / `call_id`, `stream?`, `chunk` | **新增(additive)**:动态卸载远程工具；以及在远程工具运行期向宿主实时流式转发 stdout/stderr 分片 |
| `register_hooks` / `unregister_hooks` / `hook_invocation_response` | `hooks[]` / `names` / `invocation_id`, `decision` | **新增(additive)**:注册/卸载客户端远程钩子，并对 `hook_invocation_request` 回传决策 JSON（超时或异常一律 fail-closed 拒绝） |
| `custom` | `kind`, `payload?` | **新增(additive)**:开放定制控制面通道，按 `custom:<kind>` / `custom` 交插件处理或广播回 `custom` 事件 |
| `set_plugin_enabled` | `plugin_id`, `enabled` | **新增(additive, serve-local)**:动态启用/禁用插件并回发最新 `plugin_state` |
| `update_plugin_config` | `plugin_name`, `config`, `replace?` | **新增(additive, serve-local)**:运行期合并或替换插件配置并热重挂 |
| `reload_plugins` | `immediate?` | **新增(additive, serve-local)**:触发一次插件热重载（默认延后至在途回合收敛） |
| `register_prompt_section` / `unregister_prompt_section` | `section_id`, `placement?`, `content` / `section_id` | **新增(additive, serve-local)**:动态注入/移除受控提示词段落 |
| `register_commands` / `unregister_commands` | `commands[]` / `names` | **新增(additive, serve-local)**:动态注册/移除纯内存 slash 命令模板 |

Fail-closed 契约：若宿主通过 `--disable-plugin`、`[plugins].disabled_plugins` 或 `--plugin-profile pure` 禁用了 `plan-mode`、`goal-mode` 或 `smart-prompt`，向对应通道提交交互 Op（`enter_plan_mode` / `plan_approval` / `enter_goal_mode` / `exit_goal_mode` / `prompt_command`）不会静默忽略，而是以该 submission `id` 返回 `error`（`code: "plugin_disabled"`）并以 `submission_closed` 收尾（不会触发重复 `error` 事件）。

`thread_settings` 支持 `model`、`approval_policy`(`auto` / `prompt` / `deny` / `auto_approve` / `full_access`)、
`sandbox_policy`(`workspace_only` / `os_sandbox` / `full_access`)、`max_tool_concurrency` 与
`response_format`(`text` / `json_object` / `json_schema`)。旧 SDK 类型中的 `effort` 与 `permission_mode` 不被该
对象读取,应分别通过 `set_effort`、`set_permission_mode` 提交。

`register_tools` / `tool_execution_response` 由 serve 进程在 stdin 循环里就地
处理,**不进** core 的 submission loop。注册失败的两种情况以全局 `error` 事件
回报,工具被跳过:

- `code: "tool_name_invalid"` —— 空工具名;
- `code: "tool_name_conflict"` —— 与内置或已注册工具撞名(不覆盖,客户端换名重试)。

注册成功没有回执事件(静默接受)。

## 3. Event 输出(stdout)

`prompt_command` 的 `select` 动作接受 `selection`，其值为
`{"mode":"default"}`、`{"mode":"auto"}`、
`{"mode":"manual","profile":"claude"}` 或 `null`。`null` 令会话跟随
共享默认。`save_default` 接受非空 `selection` 并保存为共享默认。
`prompt_list` 和 `prompt_switched` 包含 `selection`、`profile` 和可选的
`fallback_reason`，`active_layers` 继续表示实际命中的用户文件层。
不存在的手动方案产生 `PROMPT_PROFILE_NOT_FOUND` 错误。

```json
{"id": "<submission-id>", "msg": {"type": "agent_message_delta", "delta": "你"}}
```

turn 事件(带 submission `id`)按时间序输出,典型一轮:

```
turn_started → [thinking_delta | agent_message_delta | agent_message]*
             → [tool_call_begin → tool_call_args_delta* → tool_execution_request? → tool_call_end]*
             → [approval_request?] → turn_complete
```

SDK 关心的核心变体(完整列表见 `event_msg/mod.rs`):

| msg.type | 关键字段 | 说明 |
|---|---|---|
| `plugins_configured` | `profile`, `active_plugins`, `disabled_plugins`, `ui_hints?` | **新增(additive)**:握手期（位于 `session_configured` 之前）广播当前生效插件 profile（`standard` / `pure`）、启用/禁用插件列表与受控 `ui_hints` 汇总 |
| `plugin_state` | `profile`, `active_plugins`, `disabled_plugins`, `ui_hints?` | **新增(additive)**:`query_plugins` 的应答，返回与 `plugins_configured` 同结构的插件快照，并以 `submission_closed` 收尾 |
| `session_configured` | `session_id`, `model`, `provider`, `protocol_version?`, `capabilities?` | 握手完成(全局)；新端声明 `protocol_version` 与支持的能力列表 |
| `hook_started` / `hook_finished` | `call_id`, `hook_name`, `event_kind`, `at_ms`/`elapsed_ms`, `outcome`, `reason?` | **新增(additive)**:单个钩子执行的起止可观测事件 |
| `steer_queued` / `steer_drained` | `priority`, `item_count`, `queue_depth` / `turn_id`, `boundary`, `drained_count` | **新增(additive)**:`steer`(支持 `step` 优先级)入队确认与在 `turn_boundary`/`step_boundary` 排空注入的通知 |
| `session_title_updated` | `session_id`, `title`, `source` | **新增(additive)**:会话标题更新事件(`source ∈ user/auto_generated/plugin`) |
| `pending_interactions` | `session_id`, `interactions[]` | **新增(additive)**:`query_pending_interactions` 的快照应答 |
| `session_forked` | `parent_session_id`, `child_session_id`, `fork_turn_id?`, `branch_name?`, `git_commit_sha?`, `restored_files` | **新增(additive)**:`fork_at_turn` 创建分叉子会话的结果事件 |
| `tool_execution_cancel` | `call_id`, `reason?` | **新增(additive)**:宿主回合取消或远程调用超时时通知客户端中止对应 `call_id` 执行 |
| `hook_invocation_request` | `invocation_id`, `hook_name`, `event_kind`, `payload` | **新增(additive)**:宿主向客户端派发远程钩子回调，要求以 `hook_invocation_response` 回执 |
| `custom` | `kind`, `payload` | **新增(additive)**:开放定制控制面或插件发射的扩展事件 |
| `turn_started` | `turn_id` | turn 开始 |
| `agent_message_delta` | `delta` | 增量文本 |
| `agent_message` | `text` | 完整消息(非流式 provider) |
| `agent_message_reset` | `reason_code`, `retry_in_ms` | **v1.10 新增(additive)**:模型流式调用失败将自动重试,本 turn 的半成品输出(文本 / thinking / 未完成工具调用)作废;客户端应清空对应流式缓冲,等待重试的全新输出,防止两次输出拼接。老客户端按未知 `type` 忽略即可(代价是重试输出与旧输出拼接) |
| `tool_call_args_delta` | `call_id`, `delta` | **v1.5 新增(additive)**:模型生成工具参数的原始 JSON 片段;按 `call_id` 和到达顺序拼接得到完整参数。老客户端按未知 `type` 忽略即可 |
| `tool_call_begin` / `tool_call_end` | `call_id`, `tool_name`（end 为可选）, `output`, `is_error`, `elapsed_ms` | 内置工具调用 |
| `tool_execution_uncertain` | `session_id`, `turn_id`, `call_id`, `tool_name` | 恢复时工具执行结果未知,可能已产生副作用,不会自动重试 |
| `task_budget_snapshot` | `task_id`, `turn_id`, `estimated_tokens`, `actual_tokens`, `reserved_tokens`, `unknown_estimated_tokens`, `unknown_calls`, `estimate_overrun_tokens`, `dispatched_subagents` | 任务树共享预算的时点快照。空闲保温结算后通过全局事件追加原任务和回合的快照。估算含后来取消的预留，同一 `task_id` 的快照不可累加 |
| `background_task_updated` | `task_id`, `kind`, `command`, `status`, `elapsed_ms`, 可选 `exit_code` / `output_preview` / `auto_wake` | **新增(additive)**:后台进程状态变化(启动 / 完成 / 失败 / 被终止),`status ∈ pending/running/completed/failed/killed`;`exit_code` 在尚未退出或被信号中断时缺席,`output_preview` 是截断的输出尾部摘要,`auto_wake` 表示该终态是否会触发空闲期自动唤醒 LLM 续跑(缺省 false)。老客户端按未知 `type` 忽略即可 |
| `workspace_changes` | `turn_id`, `workspace`, `files`, `total_added`, `total_deleted`, 可选 `presented_files` | **新增(additive)**:回合收尾工作区变更交付物汇总(`files[]` 含 `path` / `kind` / `added_lines` / `deleted_lines` / `presented` / 可选 `diff_preview`),在 `turn_complete` 前发出。老客户端按未知 `type` 忽略即可 |
| `tool_execution_request` | `call_id`, `tool`, `args` | **远程工具**:请求客户端本地执行(见 §5) |
| `approval_request` | `request_id`, `kind`, `risk` | 等待 `tool_approval` 回执 |
| `error` | `code`, `message`, `details?` | 会话级或单条 submission 级错误。新增 code:`plugin_disabled`(调用已禁用内置插件对应 Op)、`compact_rapid_refill`(压缩→立即填满死循环熔断,连续 3 次后收口当前 turn)、`suspicious_empty_model_result`(模型正常结束但零产出,details 含 `raw_finish_reason` / `provider`)、`steer_input_too_large`(转向输入超 200KB,details 含 `payload_bytes` / `max_bytes`)、`per_turn_input_tokens_exceeded`(单次请求估算输入 token 超 `[token_budget].per_turn_input_tokens`) |
| `turn_complete` | `turn_id`, `status`, `usage`, 可选 `has_pending_continuation` | turn 终态(`success` / `max_iterations` / `stopped` / `token_budget_exceeded`)；`has_pending_continuation` 为 `true` 时表示引擎已排入自动续跑回合或尚有未投递的自动唤醒后台任务（仅在 `true` 时输出） |
| `turn_aborted` | `turn_id`, `reason` | turn 被打断(终态) |
| `shutdown_complete` | — | 会话收尾完成(终态,见 §6) |
| `submission_closed` | — | 该 submission 的 per-turn 通道已排空(终态,见下) |
| `extensions_rescanned` | `skills: usize`, `commands: bool` | **v1.x 新增(additive)**:`rescan_extensions` 的应答 —— skills 目录重扫后的条目总数;`commands` 当前恒 `false`。事件经 per-turn 通道 + 会话扇出双路送达(客户端按 submission id 去重) |
| `guard_stats` | `enabled`, `definitions_blocked`, `definitions_reviewed`, `outputs_blocked`, `outputs_reviewed` | **F01 新增(additive)**:`query_guard_stats` 的应答 —— prompt_guard 裁决统计快照(会话累计)。双路送达同上 |
| `mcp_elicitation` | `request_id`, `server`, `message`, `kind` | **新增(additive)**:MCP server 请求用户输入。`kind.type` 为 `form`(带 `fields[]`:字段名 / 标题 / 说明 / 是否必填 / 输入类型)或 `link`(带 `url`)。全局事件(`id=""`),用 `mcp_elicitation_response` 回执 |
| `cache_warming` | `action`, `phase`, `reason?`, `prompt_tokens?`, `warm_cached_tokens?`, `warm_cost_usd?`, `expected_savings_usd?`, `model?`, `at` | **v1.x 新增(additive)**:prompt cache 保温状态(引擎主动推,无对应 Op;`[cache_warming] enabled` 开启)。`action ∈ scheduled/executed/skipped/cancelled`,`phase ∈ turn/idle`;`warm_cached_tokens` 与后续 `token_count.cached_tokens` 同语义,可对照验证保温收益。经会话扇出送达(id 为空) |
| `stream_recovery_started` / `stream_recovery_anchor_selected` / `stream_recovery_tail_discarded` / `stream_recovery_retry_started` | `attempt`, `reason_code`, `transient?`, `anchor?`, `discarded_text_chars?`, `discarded_thinking_chars?`, `retry_in_ms?` | **v1.x 新增(additive)**:流锚点恢复事件族 —— 可重试流错误 + 已有可见增量时,从安全锚点重开流;`tail_discarded` 的丢弃留痕落 rollout(resume 不回放,永不回流模型上下文)。与 `stream_error` / `agent_message_reset` 并存:后两者管客户端缓冲清理,本族管恢复过程可观察性 |


成功启动的前台 `bash` 在 `tool_call_end.output.metadata.network_restriction`
报告本次子进程实际网络限制:`blocked_sockets`(Linux seccomp)、
`local_only`(macOS Seatbelt 允许本机及 Unix socket)或 `unrestricted`。
启动失败走工具错误，不产生成功安装限制的声明；其他工具不保证该字段。

`ReadMcpResource` 的 `output.content` 按服务端顺序保留文本与二进制资源。
二进制项以包含 `uri`、`blob`(base64)及可选 `mimeType` 的 JSON 文本块传递；
`metadata.content_descriptors` 按相同顺序给出 `uri`、`mime_type`、`kind`，
二进制项另带 `encoding: "base64"`。MCP 工具返回的嵌入资源和资源链接
也以 JSON 文本传递，宿主应处理未知字段。

MCP 服务的 `timeout_ms` 也适用于连接握手及首次列工具；超时通过
`mcp_server_failed` 的 `server`、`error` 和 `will_retry` 字段报告；当前启动路径不自动重试，`will_retry` 为 `false`。

MCP 交互请求(`mcp_elicitation`):MCP server 在工具执行途中向宿主要输入。
引擎把它转成全局事件 `mcp_elicitation`,宿主回 `mcp_elicitation_response`
(`action` 与 `content` 原样透传给服务端)。表单形态的 `content` 必须满足
服务端 schema —— 键名就是 `kind.fields[].name`,引擎不改写字段名。宿主不回执
时,引擎在 TTL(默认 300s)到期后按 `cancel` 了结该请求并把 `cancel` 上送服务端,
不会让 MCP 调用永久挂起。

OpenAI 兼容流、Responses 与 Anthropic 的并行工具参数可能交错到达。
首个工具的参数增量实时转发,其余工具的参数在该次模型输出结束时按调用顺序转发,
确保每个 `call_id` 的参数片段不会混入其他工具。

Anthropic 的流内错误和 Responses 的失败终态会进入错误或故障切换路径;
Responses 达到输出上限时会尝试续写,未完成的工具调用不会执行。
尚未产生可见输出时,流中断可自动重试或切换凭证;一旦文本、思考或工具
调用事件已发出,流错误会结束本轮并发出 `error`,已输出的文本在该
错误事件前尝试写入会话记录,调用方可提交新一轮继续。

终态语义:turn 事件流以 `turn_complete` / `turn_aborted` 收尾。注意
`shutdown_complete` **携带 shutdown 那条 submission 的 id**(不是全局
`id=""`),订阅该 id 的消费者以此终结。

`submission_closed`(v1.3 新增,additive 非破坏)serve 在每条 submission
的 per-turn 通道排空后发出,**携带该 submission 的 id**。它让非 turn
操作(`compact` / `rewind` / `set_permission_mode` / `cycle_permission_mode`
/ goal / plan 等——这些操作没有 `turn_complete` 终态事件)的
`submit()` 迭代器也能确定性收尾;客户端把 `submission_closed` 与
`turn_complete` / `turn_aborted` 同等视为迭代器末尾。turn 类 submission
先被 `turn_complete` / `turn_aborted` 终结,其 `submission_closed` 到达时
监听者已摘除,被无害丢弃。

## 3.1 hooks 默认行为(serve 特有)

serve 是 SDK 嵌入入口,内置 hook(`verification` / `search_budget` /
`test_runner` / `plan_completion` / `langfuse_tracker`)**默认不启用**,
仅在 `~/.zhuye/config.toml [hooks].enabled` 显式列出时生效。exec / TUI
不受影响(未配置 = 全部启用)。这一差异的理由:`verification` 之类 Stop
hook 会在宿主 cwd 执行 `cargo test` 并否决 turn 完成,对嵌入方既慢又不
可预期。

## 4. 并发与顺序

- 允许上一个 turn 未结束就提交下一个 submission;core 默认并发执行,
  各 submission 的事件以各自 `id` 路由。显式配置 `[turn_scheduling]`
  的 `serial = true` 后,用户回合按接收顺序排队,审批和问答响应仍立即处理;
  中断或关闭时排队输入收到 `turn_aborted`。并发回合仍可能共享工作区。
- 所有事件经单一 writer task 串行写 stdout,**全局顺序有保证**。
- 不带 `child_id` 的 `interrupt` 会打断所有在飞 turn,并取消这些 turn
  正在等待的子代理;被打断的 turn 以 `turn_aborted` 收尾。指定
  `child_id` 时只取消该子代理,父回合可继续处理结果。
- 子代理必须收到 `turn_complete` 且提取到结果才作为成功工具结果返回;中途错误和不完整回复
  会作为工具失败交给父代理,状态查询区分 `failed` 与 `cancelled`。
- 子代理需要批准的工具调用会把 `approval_request` 转发到父 submission;
  `tool_approval` / hook 审批通过会话共享 waiter 唤醒对应子代理。
- `ask_user_input` / `ask_user_question` 同样转发到父 submission;
  对应 response Op 由共享 waiter 路由回子代理。
- 子代理继承父会话的 permission resolver、permission mode、YOLO 分类和
  沙箱配置;父级显式拒绝的工具不能被子代理改走审批绕过。
- 默认结果提取只返回子代理最后一个工具步骤后的助手文本;工具调用前的
  过程文本可通过 `subagent_progress` 观察,不会拼入最终结果。
- 调用 `call_<role>` 时可用 `context_tail` 传递父会话末尾消息;
  默认 `0` 不传历史。截断落在工具结果时会向前补齐该批调用和结果,
  正在执行的委派调用不会传给子代理。
- `call_<role>` 的 `mode` 选择派发方式:缺省 `sync`,父回合阻塞等子代理结束;
  `async` 立即返回占位回执(`tool_call_end` 的 `output.metadata` 带 `async`、
  `pending` 与 `child_id`),子代理在后台运行。回合在模型没有后续动作时
  挂起等待,结果作为 user `<system-reminder>` 注入当前回合并写入会话记录,
  随后同轮续跑(全程只有一次 `turn_complete`)。异步子代理不跨越派发它的
  回合 —— 打断父回合同样取消在途的异步子代理。
- 模型流中已发送的文本在 `turn_aborted` 前尝试写入会话记录,后续回合可恢复。
- TypeScript `prompt` 的可选本地超时不发送 `interrupt`;服务端已经接收的
  turn 仍可能运行,调用方可按需显式中断。

## 5. 远程工具执行流(自定义工具)

```
客户端                                zhuye serve
   │ ── submission: register_tools ──▶ │ (静默注册 RemoteTool)
   │ ◀──── tool_execution_request ──── │ 远程请求(call_id=r1)
   │ 本地执行 handler(args)            │ (oneshot 等待,默认 120s 超时)
   │ ── submission: ─────────────────▶ │
   │    tool_execution_response        │
   │    {call_id: r1, output}          │
   │ ◀──── tool_call_end (模型调用 id) ─ │ LLM 拿到结果继续生成
```

- `tool_execution_request` 以**全局事件**(`id=""`)下发 —— 它属于工具调用,
  不隶属于任何 submission。
- 请求中的 `call_id` 是远程桥生成的回执 id,与模型事件
  `tool_call_begin` / `tool_call_end` 的调用 id 不是同一个 id。
- `output` 为 `ToolOutput` wire 对象:`{content: [{type:"text", text}],
  is_error: bool, metadata: {}, elapsed_ms: int}`。SDK 内 handler 抛异常时
  应转成 `is_error=true` 的文本回执(让 LLM 看到错误而不是挂死)。
- 超时(env `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS`,默认 120s)未收到回执时,
  core 以错误 output 结束该工具调用,turn 继续但工具结果为错误文本。
- 模型给出的工具参数若不是有效 JSON,服务端不会执行该工具或调用宿主
  handler;相应 `tool_call_end` 为错误,模型收到该工具错误后可继续。
- 中断回合会取消服务端等待并清理回执匹配;客户端已经开始的 handler
  不会被强制停止,它的迟到回执会被忽略,副作用由客户端自行管理。

## 6. 退出语义

优雅路径:客户端发 `shutdown` → serve 触发 core 取消并 emit
`shutdown_complete`(携带该 shutdown submission 的 id)→ 进程 exit 0。
若 shutdown 时仍有 turn 在跑,该 turn 以 `turn_aborted` 收尾。

- **stdin EOF** 等价于 shutdown(适合管道场景:关掉 stdin 即收尾)。
- 客户端 close 流程建议:写 `shutdown` → 关 stdin → 限时(约 2s)等进程退出
  → 超时 kill。
- 进程异常退出时,客户端应把所有挂起的 submission 消费者以错误终结。

## 7. 错误格式

```json
{"id": "", "msg": {"type": "error", "code": "invalid_submission", "message": "...", "details": {"line": "<截断预览>"}}}
```

`code` 现有值:`invalid_submission` / `tool_name_invalid` / `tool_name_conflict` / `plugin_disabled` / `plugin_control_failed` / `plugin_runtime_unavailable`;
其余为 core 既有错误码(见 `ErrorEvent`)。错误事件不终止会话,客户端决定
是否重试或关闭。

- **stdin 单行长度上限**：`zhuye serve` 默认限制单条 JSONL 输入行为 `16 MiB`（可通过环境变量 `ZHUYE_SERVE_MAX_LINE_BYTES` 调整）。超限时停止累积缓冲并丢弃该行剩余字节直到 `\n`/EOF，发射 `code: "invalid_submission"` 错误事件后继续处理后续请求，避免单行撑爆内存。
- **嵌套枚举兼容性**：Protocol v0 仅保证顶层 `Op` / `EventMsg` 变体非破坏追加；若事件载荷内的**嵌套枚举**（例如 `PluginUiSlot`）新增变体，仍钉扎旧版强类型定义的客户端在解码整帧时会失败（`WireEventMsg` 会将其降级为 `Unknown`）。因此下游客户端应与引擎同步升级或对嵌套字段采用容错解码。
