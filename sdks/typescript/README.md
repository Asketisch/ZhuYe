# zhuye (TypeScript SDK)

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

让 Node.js / TypeScript 项目直接驱动 [ZhuYe Agent](https://github.com/Asketisch/ZhuYe)
的官方 SDK,API 与 [Python 版](../python/README.md)同构。底层 spawn
`zhuye serve` 子进程、走 JSONL stdio 协议:**安装即用**(按平台自动安装
内嵌二进制的平台子包)、**零运行时依赖**(dev 依赖仅构建/测试工具)、
**协议 v0 冻结**(Rust 核心新增变体自动降级为 `UnknownEventMsg`,不断旧客户端)。

- Node ≥ 18,纯 ESM(`import`),开箱带 `.d.ts` 类型
- 常驻会话:一个进程 = 一个 AgentThread,多轮共享上下文
- 宿主函数直接注册为 LLM 可调用的工具(远程工具协议)
- 流式输出、审批、打断、全局事件、权限模式、计划 / 目标模式、
  skills 目录运行时重扫(`rescan_extensions`)

## 安装

```bash
npm install zhuye
```

安装即用:主包通过 optional dependencies 自动安装当前平台的平台子包
(`zhuye-darwin-arm64` / `zhuye-darwin-x64` / `zhuye-linux-x64` /
`zhuye-linux-arm64` / `zhuye-win32-x64` / `zhuye-win32-arm64`),内嵌对应平台的 `zhuye` 二进制,
SDK 优先解析它 —— 无需自装二进制、无需配环境变量。
用 `npm ls zhuye-darwin-arm64`(按平台)可确认子包已落地。

### 支持平台与架构

| 操作系统 | CPU 架构 | `process.platform` / `arch` | 可选平台子包 | 基线说明 |
|---|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `darwin` / `arm64` | `zhuye-darwin-arm64` | 内嵌 `zhuye` |
| macOS | Intel (`x86_64`) | `darwin` / `x64` | `zhuye-darwin-x64` | 内嵌 `zhuye` |
| Linux | `x86_64` | `linux` / `x64` | `zhuye-linux-x64` | glibc ≥ 2.35 |
| Linux | `arm64` (`aarch64`) | `linux` / `arm64` | `zhuye-linux-arm64` | glibc ≥ 2.39 |
| Windows | `x86_64` | `win32` / `x64` | `zhuye-win32-x64` | 内嵌 `zhuye.exe` |
| Windows | `arm64` | `win32` / `arm64` | `zhuye-win32-arm64` | 内嵌 `zhuye.exe` |

**二进制解析优先级**(双官方 SDK 一致):

```
options.bin  →  ZHUYE_BIN  →  平台子包内嵌二进制  →  PATH 上的 zhuye
```

当前平台不在支持矩阵(如 musl/Alpine)时回退 PATH:从
[GitHub Releases](https://github.com/Asketisch/ZhuYe/releases) 下载安装包,
或从源码 `make build` 产出 `target/release/zhuye` 后以 `ZHUYE_BIN` 指向。

SDK 启动的引擎会校验 `[provenance].mode`。显式配置仅接受 `off`、`observe`、`enforce`，未知值会使会话启动失败。

## 快速开始

```ts
import { ZhuyeAgent } from 'zhuye';

const agent = await ZhuyeAgent.spawn();   // 等 session_configured 握手完成
console.log(await agent.prompt('用一句话介绍你自己'));
await agent.close();                      // 幂等:Shutdown → 等退出 → 强杀兜底
```

离线体验用 mock 模型:`ZhuyeAgent.spawn({ env: { ZHUYE_MODEL: 'mock' } })`。

## 核心概念

```
Node 进程                                  zhuye serve 子进程
┌─────────────────────┐    JSONL stdio    ┌──────────────────────┐
│ ZhuyeAgent          │ ── Submission ──▶ │ AgentThread          │
│  后台 stdout 消费    │ ◀──── Event ───── │  (StateGraph 回合)   │
│  ├ id="" 全局队列    │                   │                      │
│  └ 按 submission id ─                   │                      │
│    路由到迭代器      │                   │                      │
└─────────────────────┘                   └──────────────────────┘
```

- **常驻会话**:`spawn()` 拉起的 serve 进程在 `close()` 前一直存活,
  多轮 `submit()` 共享完整对话上下文。
- **事件双通道**:
  - *submission 事件*:挂在提交 id 上,由 `submit()` 返回的
    `AsyncIterable` 独占消费(流式 delta、turn_complete、tool_call_end 等);
  - *全局事件*(`id=""`):token_count、permission_mode_changed、握手
    session_configured 等,由 `nextGlobalEvent()` 读取。
  两通道互不混入。远程工具请求(`tool_execution_request`)虽在 wire 上
  是全局事件,但 SDK 内部拦截并调用本地 handler,不会进入任何一个队列。
- **迭代器收尾**:`turn_complete` / `turn_aborted` / `shutdown_complete` /
  `submission_closed` 为终态事件,`for await` 在其后自然结束;连接断开
  - v1.x 新增 `side_channel_started` / `side_channel_finished` /
    `side_channel_status`(side-channel agent,协议 v0 冻结下按 additive
    变体透传,旧客户端自动降级)
  (EOF)也会唤醒并结束所有迭代器,不会永久挂起。

## 使用指南

### 流式输出(submit + for await)

```ts
import { ZhuyeAgent } from 'zhuye';

const agent = await ZhuyeAgent.spawn();
for await (const ev of await agent.submit('讲个笑话')) {
  const msg = ev.msg;
  if (msg.type === 'agent_message_delta') process.stdout.write(msg.delta);
  else if (msg.type === 'turn_complete') console.log('\n[turn 结束]', msg.usage);
}
await agent.close();
```

`submit(text)` 内部把文本包成 `user_input` Op,返回**该次提交专属**的
事件 `AsyncIterable`;也可直接 `submit(op)` 发任意协议 Op(见下)。

### 一步拿全文(prompt)

```ts
const answer = await agent.prompt('北京天气如何?', { timeoutMs: 30_000 });
```

聚合所有 delta;`turn_complete` 正常返回,`turn_aborted` / `error` 事件
抛 `Error`(部分文本不会被当作完整答案静默返回)。
可选 `timeoutMs` 从调用开始计时,包括握手、写入和等待回复;超时抛错并
清理本地监听,但服务端已收到的回合仍可能运行。需要中断时可显式调用
`interrupt()`,其影响范围见协议。超时值须为 0 到 2,147,483,647 毫秒的有限数。
模型流发生错误时,若已发出文本、思考或工具调用事件,本轮不会自动
重试;已发出的文本会在错误事件前尝试写入会话记录,可在下一轮继续。

### 自定义工具(宿主函数 → LLM 工具)

```ts
import { ZhuyeAgent } from 'zhuye';

const agent = await ZhuyeAgent.spawn();
await agent.registerTool(
  'get_weather',
  '查询指定城市的天气',
  {                                  // JSON Schema
    type: 'object',
    properties: { city: { type: 'string' } },
    required: ['city'],
  },
  async ({ city }) => ({
    content: [{ type: 'text', text: `${city} 晴 26℃` }],
    is_error: false,
    metadata: {},
    elapsed_ms: 0,
  }),
);
console.log(await agent.prompt('上海天气怎么样?'));
```

行为约定(协议 §5):

- 模型调用工具时,serve 下发 `tool_execution_request`,SDK 异步执行
  handler 并回执;stdout 消费不阻塞,handler 里可以再调 `prompt()` /
  `submit()`。
- handler 抛异常(含同步抛)→ SDK 自动转成 `is_error=true` 的文本回执,
  LLM 看到错误信息,turn 不挂死。
- 未注册的工具被调用 → 回执错误文本(同样不挂死)。
- 等待回执上限由环境变量 `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS` 控制(默认 120s),
  超时以错误收尾。

### 多轮与并发

```ts
// 多轮共享上下文
await agent.prompt('我叫小明');
await agent.prompt('我叫什么?');       // 模型能答出"小明"

// 并发提交:每次 submit 独立 id 与 AsyncIterable,可同时消费
await Promise.all([
  (async () => { for await (const e of await agent.submit('问题一')) console.log(e.msg.type); })(),
  (async () => { for await (const e of await agent.submit('问题二')) console.log(e.msg.type); })(),
]);
```

### 打断与审批

打断父回合会取消其在途子代理和服务端对远程工具的等待,但不会强制停止已经运行的宿主
handler;迟到回执会被忽略,handler 的副作用需由客户端自行管理。
模型流中已经发出的文本会在中断终态之前尝试写入会话记录,供后续回合恢复。
子代理中途失败会作为工具错误返回父代理,状态查询显示 `failed`;中断
显示 `cancelled`。`call_<role>` 的 `context_tail` 默认不传父历史,
设置后传递尾部消息,并在工具调用边界补齐配对。`mode="async"` 派发立即
返回占位回执,子代理在后台运行;回合在模型没有后续动作时挂起等待,结果
注入当前回合并写入会话记录。打断父回合同样取消在途的异步子代理。
子代理内部需要审批的工具会向父会话发送 `approval_request`;同一会话的
`tool_approval` 回执会唤醒子代理工具调用,批准与拒绝均按实际结果返回。
子代理的自由文本提问和结构化选择题也进入父会话事件流,使用标准
`ask_user_input_response` / `ask_user_question_response` 回执。
子代理继承父会话的权限规则、权限模式、YOLO 分类和沙箱配置;显式拒绝
的工具不会因为跨入子代理而变成可审批执行。
子代理工具步骤前的过程文本可由 `subagent_progress` 观察,最终结果
只包含最后工具步骤后的助手回复。

```ts
// 打断当前 turn(随后该 turn 以 turn_aborted 收尾)
await agent.interrupt();

// 审批:收到全局事件 approval_request 后回决策
const event = await agent.nextGlobalEvent({ timeoutMs: 30_000 });
if (event?.msg.type === 'approval_request') {
  await agent.approve(event.msg.request_id, 'approve');          // 或 'approve_for_session'
  // 拒绝:await agent.approve(event.msg.request_id, { deny: { reason: '太危险' } });
}
```

`decision` 透传 wire 形态,不做形状转换:`'approve'` /
`'approve_for_session'`,或 `{ approve_edited: { edited_args: {...} } }` /
`{ deny: { reason: '...' } }` / `{ reject_for_session: { reason: '...' } }`
(旧版 `{type:'approve'}` 无法被服务端反序列化,勿用)。Hook 审批使用同一
decision 形态(serve 按事件种类自行分发)。

### 全局事件

```ts
const event = await agent.nextGlobalEvent({ timeoutMs: 5_000 });  // 无事件时抛超时错误
```

- 握手 `session_configured` 本身也在全局队列里,通常第一条就是它;
- stdout EOF / `close()` 后返回 `null`,重复调用安全;
- 与 submission 迭代器完全独立,未知变体原样返回。

### 会话控制 Op(submit(op))

`submit(op)` 发任意协议 Op 并返回事件 `AsyncIterable`(非 turn Op 以
`submission_closed` 收尾;可 `{ submissionId }` 显式指定 id)。Op 全集
(与 Rust 协议一一对应,类型见 `zhuye` 包内 `Op`):

| 类别 | Op | 关键字段 |
|---|---|---|
| 对话 | `user_input` | `items`(text/image)、可选 `thread_settings{model, approval_policy, sandbox_policy, max_tool_concurrency, response_format}` |
| 对话 | `compact` / `rewind` | rewind 可选 `to_turn_id` |
| 控制 | `interrupt` / `shutdown` | interrupt 可选 `child_id` |
| 审批 | `tool_approval` / `hook_approval` | `id` + `decision` |
| 计划 | `enter_plan_mode` / `exit_plan_mode` / `plan_approval` | `plan_approval.choice ∈ auto_mode/manual_approve/revise` |
| 交互 | `ask_user_question_response` / `ask_user_input_response` | 回应全局事件 ask_user_question / ask_user_input |
| MCP 交互 | `mcp_elicitation_response` | 回应全局事件 `mcp_elicitation`(MCP server 请用户补信息);`action ∈ accept/decline/cancel`,`content` 为表单值对象(键名取 `kind.fields[].name`) |
| 状态 | `set_effort` / `set_permission_mode` / `cycle_permission_mode` | mode ∈ auto/prompt/plan/deny/bubble |
| 提示词 | `prompt_command` | `action{type: 'list'\|'switch'\|'select'\|'save_default'}`;查询、重扫、选择会话方案或保存默认,应答 `prompt_list` / `prompt_switched` |
| 转向 | `steer` | `items`(可选 `priority ∈ 'now'\|'attachment'\|'step'`,缺省 attachment);回合中途投喂,不打断在飞 turn |
| 子代理 | `query_subagents` | 可选 `child_id`;应答 `subagent_status` 状态快照 |
| side-channel | `start_side_channel` / `cancel_side_channel` / `query_side_channels` | 用户驱动的并发 agent:start(`agent`+`prompt`)/ cancel(`id`)/ query(可选 `id`,回 `side_channel_status` 快照) |
| 后台任务 | `kill_background_task` | **新增(additive)**:`task_id`(如 `bg-...`);主动终止后台命令并禁止后续无意义自动唤醒 |
| 目标 | `enter_goal_mode` / `exit_goal_mode` | goal + 可选 verify_command / token_budget |
| 工具 | `register_tools` / `unregister_tools` / `tool_execution_output_delta` / `tool_execution_response` | 远程工具注册、动态卸除与执行中流式增量上报（通常经 `registerTool()` 封装） |
| 钩子 | `register_hooks` / `unregister_hooks` / `hook_invocation_response` | **新增(additive)**:注册客户端托管远程钩子，并对 `hook_invocation_request` 回传 JSON 裁决 |
| 定制 | `custom` | **新增(additive)**:开放定制 `Op::Custom`（由插件处理或回传 `custom` 事件） |
| 插件管控 | `set_plugin_enabled` / `update_plugin_config` / `reload_plugins` | **新增(additive, serve-local)**:运行期启停插件、热更新配置与触发重载 |
| 远程提示词与命令 | `register_prompt_section` / `unregister_prompt_section` / `register_commands` / `unregister_commands` | **新增(additive, serve-local)**:客户端动态注入提示词段落与纯内存 slash 命令 |
| 扩展 | `rescan_extensions` | **v1.x 新增**:运行时重扫 skills 目录(`.zhuye/skills`,workspace + 用户级;插件注入不受影响);回 `extensions_rescanned`(skills 计数,commands 恒 false) |
| 安全 | `query_guard_stats` | **F01 新增**:查询 prompt_guard 裁决统计(定义侧/输出侧的 block 与 review 四计数);回 `guard_stats` |
| 插件 | `query_plugins` | **新增(additive)**:查询当前会话生效 `profile`、`active_plugins` 与 `disabled_plugins`;回 `plugin_state` 并以 `submission_closed` 收尾 |
| 会话 | `rename_session` / `query_pending_interactions` / `fork_at_turn` | **新增(additive)**:`rename_session(title)` 显式重命名会话并持久化(回 `session_title_updated`);`query_pending_interactions` 查询当前仍在等待人机应答的挂起交互快照(回 `pending_interactions`);`fork_at_turn` 从历史回合点分叉子会话（回 `session_forked`） |

示例:切计划模式、带 thread_settings 提交

```ts
// side-channel 查询(非 turn Op,以 submission_closed 收尾)
for await (const e of await agent.submit({ type: 'query_side_channels' })) {
  if (e.msg.type === 'side_channel_status') console.log(e.msg.channels);
}
for await (const e of await agent.submit({ type: 'set_permission_mode', mode: 'plan' })) {}
for await (const e of await agent.submit({
  type: 'user_input',
  items: [{ type: 'text', text: '调研一下' }],
  thread_settings: { approval_policy: 'deny' },
})) {}
```

审批策略 `approval_policy` 支持 `prompt`（请求批准）、`auto_approve`（一般操作自动批准，高风险仍询问）与 `full_access`（自动批准工具调用）；它与 Plan 模式独立，显式拒绝规则仍然生效。

`thread_settings` 里的旧字段 `effort`、`permission_mode` 保留类型兼容,
但服务端不读取;请分别使用 `set_effort` 和 `set_permission_mode` Op。

## API 参考

### `ZhuyeAgent`

| 成员 | 说明 |
|---|---|
| `ZhuyeAgent.spawn(options?): Promise<ZhuyeAgent>` | 拉起 `zhuye serve`,等握手完成;二进制找不到(经 `await` 后首个调用暴露)/ 握手超时抛 `Error` |
| `ZhuyeAgent.fromStdio(stdin, stdout, handshakeTimeoutMs?)` | 测试注入:用现成 duplex 流代替 spawn |
| `registerTool(name, description, parameters, handler): Promise<void>` | 注册远程工具,任意时刻可调;静默接受,错误异步以 error 事件回报 |
| `submit(text): Promise<AsyncIterable<Event>>` | 提交用户文本,返回该提交的事件流;关闭或断线后抛错 |
| `submit(op, opts?): Promise<AsyncIterable<Event>>` | 提交任意 Op;`opts.submissionId` 可显式指定 id |
| `prompt(text, opts?): Promise<string>` | 聚合 delta 返回全文;`timeoutMs` 可限制本地等待,中断、错误或终态前断线抛 `Error` |
| `interrupt(childId?): Promise<void>` | 打断在飞 turn |
| `approve(approvalId, decision): Promise<void>` | 回审批决策(wire 形态透传) |
| `nextGlobalEvent(opts?): Promise<Event \| null>` | 读全局事件;`timeoutMs` 到点抛错,EOF 后返回 `null` |
| `waitReady(): Promise<void>` | 等待握手完成（不改变 `spawn()` 首次调用才抛握手错误的契约） |
| `pluginsConfigured` (getter) | 握手阶段广播的插件 preset 与生效/禁用列表快照(不改变 `nextGlobalEvent()` 首条仍为 `session_configured`) |
| `queryPlugins(): Promise<PluginState>` | 主动发 `query_plugins` Op 查询当前会话生效插件快照 |
| `renameSession(title): Promise<SessionTitleUpdated>` | 显式重命名会话标题并持久化 |
| `queryPendingInteractions(): Promise<PendingInteractions>` | 查询当前仍在等待人机应答的挂起交互快照 |
| `close(): Promise<void>` | 幂等关闭:Shutdown → 等 2s → 强杀;后续公开写入报错,迭代器收尾 |
| `childProcess` (getter) | 暴露 serve 子进程句柄(测试/诊断用) |

未读取的全局事件暂存在私有临时文件中并按序返回；队列排空后删除文件，临时存储写入失败会在读取时报告。

### `ZhuyeAgentOptions`

| 字段 | 默认 | 说明 |
|---|---|---|
| `bin` | `undefined` | 二进制路径;缺省走解析优先级(见安装) |
| `cwd` | `undefined` | serve 进程工作目录 |
| `env` | `undefined` | 追加环境变量(**在 `process.env` 上合并**,如 `ZHUYE_MODEL=mock`) |
| `handshakeTimeoutMs` | `30000` | `session_configured` 握手超时 |
| `plugins` | `undefined` | 显式启用插件列表(展开为 `--plugin <id>`,覆盖 `[plugins].enabled_plugins`) |
| `disabledPlugins` | `undefined` | 显式禁用内置/外部插件列表(展开为 `--disable-plugin <id>`) |
| `pluginProfile` | `undefined` | 插件预设(`'standard'` 默认全开启套件 / `'pure'` 纯基座内核,展开为 `--plugin-profile <profile>`) |

### 工具函数(同样从包根导出)

- `resolveBundledBinary(): string \| null` —— 解析平台子包内嵌二进制路径;
  未落地返回 `null`。
- `platformPackageName(platform?, arch?): string \| null` —— 当前平台对应的
  子包名(如 `zhuye-darwin-arm64`);不在支持矩阵返回 `null`。

### 数据类型(均从包根导出)

- `ToolOutput`:工具回执 `{content: ContentBlock[], is_error, metadata, elapsed_ms}`。类型与服务端均要求四项全部必填。
- 前台 `bash` 成功启动后,`metadata.network_restriction` 为 `blocked_sockets`、`local_only` 或 `unrestricted`;启动失败不会声称限制已安装。
- `ReadMcpResource` 按顺序返回资源正文；二进制资源以含 `uri`、`blob`(base64)及可选 `mimeType` 的 JSON 文本块返回，`metadata.content_descriptors` 描述每项。
- MCP 连接握手和首次工具列表受 `timeout_ms` 约束；当前启动失败事件的 `will_retry` 为 `false`。
- `ContentBlock`:`{type: 'text', text: string}`。
- `RemoteToolSpec`:`{name, description, parameters(JSON Schema)}`。
- `Event`:`{id: string, msg: EventMsg}`;`id === ''` 为全局事件。
- `Op` / `EventMsg` / `UnknownEventMsg` / `Submission` / `ReviewDecision` /
  `EVENT_ID_NONE`:协议类型(见下),全部带精确字面量类型。

## 事件参考

`ev.msg.type` 的完整变体(类型定义见 `src/protocol.ts`,与 Rust
`EventMsg` 一一对应):

| 变体 | 通道 | 说明 |
|---|---|---|
| `plugins_configured` | 全局(缓存在 `agent.pluginsConfigured`) | **新增(additive)**:握手时早于 `session_configured` 下发的插件 preset 与 `active_plugins` / `disabled_plugins` / `bundled_plugins` / `ui_hints` 快照 |
| `plugin_state` | submission | **新增(additive)**:`query_plugins` / `agent.queryPlugins()` 的应答（含受控 `ui_hints`），以 `submission_closed` 收尾 |
| `session_title_updated` | submission / 全局 | **新增(additive)**:`rename_session` 生效后的标题同步事件(`session_id` / `title` / `source`) |
| `pending_interactions` | submission | **新增(additive)**:`query_pending_interactions` 返回的当前挂起交互快照列表 |
| `session_forked` | submission | **新增(additive)**:`fork_at_turn` 分叉创建子会话完成事件(`parent_session_id` / `child_session_id` / `fork_turn_id?` / `branch_name?` / `git_commit_sha?`) |
| `tool_execution_cancel` | 全局 | **新增(additive)**:宿主中止/超时时下发的远程工具取消通知 |
| `hook_invocation_request` | 全局(SDK 回调) | **新增(additive)**:宿主派发给客户端的远程钩子执行请求 |
| `custom` | submission / 全局 | **新增(additive)**:开放定制控制面或插件发射的扩展事件 |
| `hook_started` / `hook_finished` | 全局 | **新增(additive)**:单次钩子执行的起止事件(`call_id` / `hook_name` / `event_kind` / `elapsed_ms` / `outcome` / `reason?`) |
| `steer_queued` / `steer_drained` | submission / 全局 | **新增(additive)**:引导队列入队(`queue_depth` / `priority`)与回合/步骤边界排空注入(`boundary` / `drained_count` / `dropped_count?`) |
| `session_configured` | 全局 | 握手(session_id / model / provider / 策略) |
| `turn_started` / `turn_complete` | submission | 回合起止;complete 带 `status` 与 `usage` |
| `turn_aborted` | submission | 回合被打断,`reason ∈ user_interrupt/shutdown/error` |
| `agent_message` / `agent_message_delta` | submission | 最终文本 / 流式增量 |
| `agent_message_reset` | submission | **v1.10 新增**:模型调用失败将自动重试,清空本 turn 半成品输出缓冲(防两次输出拼接) |
| `thinking_delta` | submission | 思考流增量 |
| `token_count` / `context_composition` | 全局 / submission | 用量统计与上下文组成估算快照 |
| `tool_call_begin` / `tool_call_args_delta` / `tool_call_output_delta` / `tool_call_end` | submission | 内置工具调用四件套;end 带 `is_error` 与最终 output |
| `tool_execution_uncertain` | submission | 恢复时报告结果未知的工具执行,携带原 session、turn、call 和工具名 |
| `task_budget_snapshot` | submission 或全局 | 任务树预算时点快照。空闲保温结算后发送全局快照，同一 `task_id` 以最新读数为准 |
| `background_task_updated` | 全局 | **新增(additive)**:后台进程状态变化(启动 / 完成 / 失败 / 终止)。`task_id` / `kind` / `command` / `status ∈ 'pending'\|'running'\|'completed'\|'failed'\|'killed'` / `elapsed_ms`;可选 `exit_code`、`output_preview`;终态 `auto_wake` 表示是否触发空闲期自动唤醒 LLM 续跑 |
| `workspace_changes` | submission | **新增(additive)**:回合收尾工作区变更与交付物汇总(`turn_id` / `workspace` / `files[]` / `total_added` / `total_deleted` / `presented_files?`),在 `turn_complete` 前发出 |
| `tool_execution_request` | (SDK 内部拦截) | 远程工具请求 → 本地 handler |
| `approval_request` / `permission_bubble` / `interaction_resolved` | 全局 | 需要审批 → `approve()` 回应；`interaction_resolved` 通知客户端按 `request_id` 清理挂起交互 |
| `ask_user_question` / `ask_user_input` | 全局 | 需要用户作答 → `submit()` 回应对应 response Op |
| `mcp_elicitation` | 全局 | MCP server 请求用户输入 → `submit_op` 回 `mcp_elicitation_response`(不回则 TTL 后按 cancel 了结) |
| `permission_mode_changed` | 全局 | 权限模式切换结果 |
| `context_compacted` | submission | 压缩完成 |
| `plan_request` / `plan_ready` / `plan_approved` / `plan_rejected` / `plan_draft_updated` / `plan_step` | submission / 全局 | 计划模式事件 |
| `error` / `stream_error` | submission | 错误(`error` 会被 `prompt()` 转为异常) |
| `shutdown_complete` | submission | 关闭完成 |
| `submission_closed` | submission | 该提交通道排空(非 turn Op 的收尾标记) |
| `prompt_list` / `prompt_switched` | `selection`, `profile`, `fallback_reason` | 提示词选择结果，包含生效方案和回落原因 |
| `turn_rewound` / `config_reloaded` / `collab_started` / `collab_message` / `collab_finished` / `mcp_server_started` / `mcp_server_failed` / `mcp_tool_invoked` / `lsp_server_started` / `lsp_server_failed` / `plugin_loaded` / `quota_exhausted` / `routing` / `extensions_rescanned` / `guard_stats` / `subagent_progress` / `subagent_status` | — | 其余变体见 `src/protocol.ts` |
| `cache_warming` | 全局 | **v1.x 新增(additive)**:prompt cache 保温状态(`[cache_warming] enabled` 开启,默认关)。`action ∈ scheduled/executed/skipped/cancelled`,`phase ∈ turn/idle`;`warm_cached_tokens` 可与后续 `token_count.cached_tokens` 对照验证保温收益 |
| `stream_recovery_started` / `stream_recovery_anchor_selected` / `stream_recovery_tail_discarded` / `stream_recovery_retry_started` | 全局 | **v1.x 新增(additive)**:流锚点恢复事件族(可重试流错误 + 已有可见增量时从安全锚点重开);`tail_discarded` 的丢弃留痕落 rollout 且 resume 不回放。与 `stream_error` / `agent_message_reset` 并存,后两者管客户端缓冲清理 |
| `UnknownEventMsg` 形态 | 任意 | 未识别变体降级(`type` 保留原值),保证前向兼容 |

OpenAI 兼容流、Responses 和 Anthropic 的并行工具参数按 `call_id` 归属;首个工具实时发送增量,
其余工具的增量在该次模型输出结束时按调用顺序发送。
Anthropic 流内错误和 Responses 失败终态会走错误或凭证切换路径;
Responses 输出达到上限时尝试续写,未完成的工具调用不会执行。
工具参数不是有效 JSON 时,SDK 的宿主 handler 不会被调用;模型会收到
工具错误并可继续处理。

## 错误处理速查

| 场景 | 表现 |
|---|---|
| 找不到二进制(spawn ENOENT) | 首个 `await`(submit/registerTool)抛 `zhuye serve failed to start: ...`,不会以 uncaught exception 打爆宿主 |
| 握手超时 | 抛 `zhuye serve handshake timed out after ...ms` |
| 模型返回 error 事件 | `prompt()` 抛 `Error: zhuye error: <code>: <message>`;`submit()` 流里自行处理 |
| turn 被打断 | `prompt()` 抛 `Error: zhuye turn aborted: ...`;`submit()` 流里见 `turn_aborted` |
| 回合完成前断线 | `prompt()` 抛 `Error: zhuye stream ended before turn_complete`,不返回不完整的文本 |
| 全局事件读超时 | `nextGlobalEvent` 抛 `zhuye nextGlobalEvent timed out ...` |
| handler 抛异常 | 自动转 `is_error=true` 回执,不影响 turn;不影响 SDK |
| `close()` 后写入 | 静默丢弃(回执无处可去,不炸宿主) |

## 环境变量

| 变量 | 作用 |
|------|------|
| `ZHUYE_BIN` | `zhuye` 二进制路径。优先级低于 `ZhuyeAgentOptions.bin`(显式传入最高),高于平台子包内嵌二进制与 PATH。 |
| `ZHUYE_MODEL` | 模型 spec(`mock/mock-1` 用于离线测试)。 |
| `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS` | 远程工具等待客户端回执的上限,默认 120s。 |

## 测试

```bash
npm install
npm run typecheck    # tsc --noEmit
npm test             # 协议层 vitest(mock serve,离线)
```

> 本地跑测试需 Node ≥ 20.19(`vite` 7 的 engines 下限;CI 的 Node 20 / 22 / 24
> 均可)。SDK 本身对使用者的 Node 要求不变(`engines: >=18`)。

mock serve 进程由测试内嵌脚本直接跑在 Node 上,不依赖真 `zhuye` 二进制 ——
完全离线,不需要网络/API key。覆盖:握手、prompt 聚合、远程工具、未知
事件降级、`side_channel_*` 新变体透传与查询 Op(`query_side_channels` →
status 快照 + `submission_closed` 收尾)。

端到端测试(`tests/sdk-ts/real-bin.test.mjs`,K1–K10 真二进制绑定层 ——
K10 即 side-channel 查询 Op 的真 serve 应答)在仓库 CI 里跑:构建二进制后
执行 `./tests/run_all.sh sdk-ts`(本地可 `ZHUYE_BIN=... node --test
tests/sdk-ts/real-bin.test.mjs` 直接驱动)。

## 协议与版本兼容

- SDK 与 `zhuye serve` 之间的 wire 协议见 [`../PROTOCOL.md`](../PROTOCOL.md)
  (线上:[GitHub](https://github.com/Asketisch/ZhuYe/blob/main/sdks/PROTOCOL.md))。
- 协议 v0 已冻结:Rust 核心新增 Op / EventMsg 变体属 additive 扩展,SDK
  遇到未识别变体降级为 `UnknownEventMsg` 原样透传,不会崩。
- SDK 版本与 Rust workspace 版本统一管理(release 流水线保证四处一致)。

## 更多文档

SDK 用法之外,仓库内还有完整的文档集(下列为 GitHub 绝对链接 ——
npm 页面不解析仓库内相对路径):

| 文档 | 内容 |
|---|---|
| [能力总览与边界](https://github.com/Asketisch/ZhuYe/blob/main/docs/architecture/features.md) | 引擎能做什么 / 不能做什么 |
| [配置与环境变量](https://github.com/Asketisch/ZhuYe/blob/main/docs/guides/configuration.md) | `config.toml` 全项、热重载、env 清单 |
| [SDK 接入详解](https://github.com/Asketisch/ZhuYe/blob/main/docs/guides/sdk.md) | 会话服务、远程工具协议、离线联调 |
| [工具与 hooks](https://github.com/Asketisch/ZhuYe/blob/main/docs/specs/tools-and-hooks.md) | 内置工具、hook 事件、权限模式、沙箱 |
| [wire 协议](https://github.com/Asketisch/ZhuYe/blob/main/sdks/PROTOCOL.md) | serve 的 JSONL 协议定义(冻结 v0) |

## 许可证

[Apache-2.0](https://github.com/Asketisch/ZhuYe/blob/main/LICENSE)。仓库:<https://github.com/Asketisch/ZhuYe>。
