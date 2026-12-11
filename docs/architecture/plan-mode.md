# Plan Mode 设计

<p align="center">  <b>中文</b> · <a href="plan-mode.en.md">English</a>  </p>

> 本文描述烛夜的 Plan mode(计划模式)协议与实现契约。
> 相关源码:`crates/abilities/zhuye-tools/src/builtins/plan/{enter_plan_mode,exit_plan_mode,plan_write}.rs`、
> `crates/abilities/zhuye-hooks/src/builtins/plan_mode_gate.rs`、
> `crates/protocol/zhuye-protocol/src/event_msg/plan.rs`、
> `crates/runtime/zhuye-session/src/bundled_plugins/plan_mode.rs`（`PlanModePlugin` 承载工具注册、门控 hook、审批协调、草稿状态与 `OpHandler`）与 `zhuye-core` SPI（`InteractionSource` / `StateGraph` 只读边界）。

## 1. 目的

任务复杂 / 影响面大时,agent 先**只读调研**并产出结构化计划,经用户
审批后再进入执行阶段。Plan mode 是 `PermissionMode::Plan` 的运行时
呈现:该模式下写类工具被剥离与拦阻,agent 只能读、搜、询问用户以及写计划文件本体。

## 2. 进入路径(三条,殊途同归)

| 路径 | 触发方 | 行为 |
|---|---|---|
| 工具 `EnterPlanMode` | agent 自主判断 | 仅**发起请求**:发出 `EventMsg::PlanRequest { plan_id, task }`,不直接切模式;用户批准(`auto_mode` / `manual_approve`)后 `PlanCoordinator` 把权限模式切到 `Plan` |
| `zhuye exec --plan-mode` / `zhuye serve --plan-mode` | CLI flag | 启动即进入 `PermissionMode::Plan`(与 `--full-auto` / `--yolo` 互斥) |
| 外部客户端 `/plan` / `Op::EnterPlanMode` | 用户 / 宿主 | 走同一协议通道发起或开启只读规划会话 |

防御性约束:已在 Plan 模式时,`PlanModeGate` deny `EnterPlanMode`
(重复调用只会造成无意义弹窗);`tool_exec` 节点另有兜底 —— 检测到
已处于 Plan 模式则跳过 `PlanRequest` 派发。

## 3. Plan 模式下的工具面

`PlanModeGate`(PreToolUse hook)采用**保守白名单** + 特判放行:

- 默认白名单(`default_read_only_allowlist()`,共 **16 个工具**):
  - 读与检索:`read`、`grep`、`glob`、`echo`、`web_search`、`web_fetch`、`image_view`、`background_status`、`background_wait`、`read_skill_resource`、`tool_search`
  - 澄清用户需求(零外部副作用):`ask_user_question`、`ask_user`、`request_human_input`
  - Plan 控制面:`ExitPlanMode`、`PlanWrite`
- **特判工具**:
  - `ast`:仅放行只读子动作 `list_languages` 与 `search`,拒绝修改类操作;
  - `bash`:经 `classify_command` 放行 `Safe` 只读命令;若本回合 `approval_policy == FullAccess` 则放行全部 `bash`;
  - `write` / `edit`:hook 层仅允许写入 `<workspace>/.zhuye/plan/` 下文件作纵深兜底;同时 `pre_loop` 在 `Plan` 与 `Prompt` 模式下都会强制从发给模型的工具 schema 中剥离 `write` 与 `edit`,因此模型应通过 `PlanWrite` 落盘计划。
- **`EnterPlanMode` 刻意不在白名单内** —— 已在 Plan 模式时调用它会被 deny(reason 提示已在 Plan 模式);
- 其余工具(含 `deferred_call` 等有副作用工具)一律 deny,`Deny.reason` 携带工具名(可观测,agent 能自行调整);
- 白名单可注入自定义(测试 / 高级场景,`PlanModeGate::with_allowlist`)。

## 4. 计划本体与审批协议

- `PlanWrite`:入参为 `{ path, content }`,将计划 Markdown 写入 `<workspace>/.zhuye/plan/` 后,由 `tool_exec` 发出 **`EventMsg::PlanDraftUpdated`**(覆写式预览流,**不触发**审批 modal,也不由 `PlanWrite` 发出 `PlanStep`);
- `PlanTurnState::try_veto_text_completion`:在 `CheckStop` 节点中,若模型在 Plan 模式下已通过 `PlanWrite` 写入草稿却未调用 `ExitPlanMode` 就直接用纯文本结束,引擎会否决该完成并注入提醒要求调用 `ExitPlanMode`(最多否决 2 次,避免死循环);
- `ExitPlanMode`:agent 侧的收口工具,声明计划已写入 `.zhuye/plan/<plan_id>.md` 并发出 `EventMsg::PlanReady { plan_id, markdown, path }`,阻塞等待用户审批;
- `PlanCompletionHook` 是独立的 **Stop hook**:在允许 turn 以 `AgentDecision` 原因结束前要求显式验证(`strict` 时注入提醒并 Deny,最多 3 次),**不是**计划步骤完成度跟踪器;
- 用户决策走 `Op::PlanApproval { id, choice }`,与 `PlanRequestEvent.plan_id` / `PlanReadyEvent.plan_id` 配对回送 waiter。`PlanApprovalChoice` 共 **3 个枚举变体**(无「3 = 中止」):
  - `auto_mode`:批准(`Enter` 切入 `Plan`;`Exit` 切回 `PermissionMode::AcceptEdits`);
  - `manual_approve`:批准(`Enter` 切入 `Plan`;`Exit` 切回 `PermissionMode::Prompt`);
  - `revise`:拒绝/修订(`Enter` 保持原模式;`Exit` 保持 `Plan` 并发出 `EventMsg::PlanRejected`,让 agent 继续修改计划)。
- 若用户在 Plan 模式下通过 `Op::Interrupt` 打断回合,下一轮 `pre_loop` 会注入 `## Previous Turn` 提示帮助模型恢复上下文。

## 5. headless 语义(`zhuye exec --plan-mode`)

单 turn 无交互 modal:agent 在 Plan 模式下完成只读调研后**必须调用 `ExitPlanMode`** 产出 `PlanReady` / `PlanApproved` 事件:

- `zhuye exec` 收到 `EventMsg::PlanReady` 后,自动提交 `Op::PlanApproval { choice: manual_approve }` 并补发 `Op::Interrupt` 优雅收尾,进程退出码 **`0`**;
- 若模型未调用 `ExitPlanMode`（例如只输出普通文本即收尾、或中途出错未产出计划）,进程以约定退出码 **`122`**(`PLAN_MODE_EXIT_CODE`,见 `ExecArgs::plan_mode`)退出,供脚本化调用方判定重试。

## 6. Plan mode 与 `PermissionMode::Plan` 的区别

`--plan-mode` 的强制力来自 `PlanModeGate`(PreToolUse hook 把白名单外工具 blanket-deny)与 `pre_loop` 对 `write`/`edit` schema 的裁剪,**不是** `PermissionMode::Plan` 本身 —— 后者只让审批层与编排层识别当前状态。所有入口都会同时配置模式并注册 `PlanModeGate`:

| 入口 | permission mode | PlanModeGate（来自 `plan-mode` 默认开启内置插件） |
|---|---|---|
| `zhuye exec` / `serve` | `headless::bootstrap_session`(`bootstrap_normal` / `bootstrap_resumed`) | `zhuye_session::default_runtime_plugins` → `PlanModePlugin`(默认启用;若禁用或设 `profile = "pure"` 且同时传入 `--plan-mode` 则启动即 fail-closed 报错，运行时 `Op::EnterPlanMode`/`PlanApproval` 返回 `Error(code = "plugin_disabled")` + `submission_closed`) |
| `ZhuyeBuilder::plan_mode(true)` / `zhuye-py` | `zhuye::builder` / `zhuye_py`(转调 `build_async`) | 同上(冲突时返回 `BuilderError::PlanModePluginDisabled`) |

## 7. 设计原则(为什么这样切)

- **请求与切换分离**:`EnterPlanMode` 只发事件,切换由用户审批驱动 ——
  权限收紧与放宽都必须由人确认,agent 不能自我提权;
- **hook + schema 裁剪分层治理**:工具面约束放在 `PlanModeGate` 与 `pre_loop`,权限
  模式本身保持纯数据 —— 其他模式(`PermissionMode::Prompt` 等)可复用同一机制;
- **协议配对**:`PlanRequestEvent.plan_id` / `PlanReadyEvent.plan_id` ↔ `Op::PlanApproval.id` 的 waiter
  机制(`PlanCoordinator`)与 `ask_user_question` / 审批门同构,客户端实现零新增概念。
