**何时读我**:你要新增 hook 事件或决策、改内置 hook、改 shell hook(外部命令式 hook)、或调整 hook 启用策略时,先读本篇。

# zhuye-hooks —— Hook 引擎与事件 / 决策协议

## 本 crate 是什么

`HookEngine`(注册、派发、合并)、hook 的事件与决策类型、内置 hook 实现、以及把 hook 逻辑委托给外部进程的 shell hook。
本 crate **不依赖 `zhuye-tools`**(依赖方向是 `zhuye-tools` → 本 crate,单向):hook 事件不携带 `ToolContext`,需要上下文时只读事件上暴露的精简字段(workspace / session_id / turn_id / permission_mode / approval_policy),完整上下文由工具实现自己在 `Tool::execute` 里拿 —— 这是为了不与 `zhuye-tools` 成环。

## 本地契约

### 1. 事件与决策是对外协议,按 additive 规则演进

- `src/event.rs` 定义事件种类(`HookEventKind`),`src/decision.rs` 定义决策种类(`HookDecision`)。
- 两者都是**对外可观察**的：shell hook 以 JSON 形式收事件、回决策，插件 hook 与 `RuntimePlugin` 也走同一套；因此**既有变体的语义不可改动**，新增只能是 additive（目前已扩至 16 类事件与 13 种变体/`12+Combined` 决策：含模型生命周期三事件 `BeforeModelCall` / `OnModelPoolExhausted` / `AfterModelCall`、回合收敛结算只读事件 `TurnSettled`，以及决策 `SwitchModel` / `CooldownCredential` / `EmitEvent` / `FilterTools` / `RewriteToolOutput` / `ScheduleNextTurn`）。
- 新增变体时同步：`docs/specs/tools-and-hooks.md` §4.1（事件表）与 §4.2（决策表）、以及双 SDK 遇到未知变体时的降级路径（未知变体要能降级不崩）。
- 同一事件下多个 hook 返回的决策由 `HookEngine::merge` 按文档 §4.3 的优先级合并（**Deny > Ask > SwitchModel（后者胜） > ModifyArgs > CooldownCredential（全部收集） > InjectMessage（全部收集） > EmitEvent（全部收集）**）；`Combined` 递归展开，权限覆盖保留最后一项；`PostToolUse` 的 `InjectMessage` 提醒由 `zhuye_tools::ToolAuthorizer` 统一采集并交由 `tool_exec` 注入上下文。
- 实验模块 `extended` / `reviewer` 收敛在 `#[cfg(feature = "experimental")]` 下，改动时需同步验证 `--features experimental`。

### 2. shell hook 的执行协议以本 crate 为准

`src/shell.rs` 是外部命令式 hook 的权威实现,协议要点:

- **方向固定**:事件序列化为 JSON 写进子进程 **stdin**,进程执行后决策经 **stdout** JSON 回传。当 `command` 直接指向磁盘可执行文件路径（含路径分隔符且对应普通文件或 Windows `.exe`）时直接拉起可执行文件，避免 Windows 无 `sh`/路径含空格/反斜杠转义失败；其余命令串在 Unix 走 `sh -c`、Windows 有 `PATH` 内 `sh` 时走 `sh -c` 否则回退 `%ComSpec% /D /S /C`。
- **fail-closed**:命令超时或非零退出 → 判为 `Deny`(原因取 stderr / stdout 摘要)。外部守卫不可用时宁可拒绝执行,**不得改成放行**。
- **env 卫生**:默认剔除名称命中 `SECRET_ENV_PATTERNS` 的环境变量再传给子进程;hook 可在 `hooks.json` 的 `env` 字段显式列名放行(白名单优先于剔除)。
- **matcher**:仅对携带工具名的事件(`PreToolUse` / `PostToolUse` / `PostToolUseFailure`)生效,支持通配与精确名(大小写不敏感);不匹配则直接 Allow,不启动子进程。**不携带工具名的事件(`UserPromptSubmit` / `Stop` / `Session*` / `*Compact`)不受 matcher 约束** —— 配了 matcher(哪怕 `"*"`)也必须执行(修复:此前 `tool=None` 直接跳过,导致类事件 hook 静默失效;回归用例 `shell.rs::matcher_does_not_skip_non_tool_events`;`WasmHook` 遵守完全同一语义)。
- Stop 派发附带回合上下文时，命令式 hook 的 JSON 顶层含当前 `workspace`；旧 Rust 事件形态保持不变。失败摘要按 UTF-8 字符边界截断。

### 3. 内置 hook 与启用语义

- 内置 hook 实现放在 `src/builtins/`;各自的配置段在 `[hooks]` 下(如 `[hooks.search_budget]`),schema 见 `docs/specs/tools-and-hooks.md` §5.5。
- `read_before_edit` 的路径解析与文件工具一致，绝对路径和 `..` 不能被错误拼接；成功读取缺少 mtime 时清除旧记录，分页读取也需报告 mtime。
- **`builtins::ask_mode` 不是 hook**,是询问档(`PermissionMode::Prompt`)的工具判定共享函数(`classify_ask_mode_tool`:只读工具与 Safe bash → Allow,写类工具与 Risky/Dangerous bash → Deny,其余 FallThrough)——消费方是 `zhuye-tools` 审批门的 Prompt 臂,不注册进 HookEngine。
- **`PlanModeGate` 原语**（`src/builtins/plan_mode_gate.rs`）：由上层 `zhuye-session` 的默认开启内置插件 `PlanModePlugin` 装配与启用，不再由核心无条件注册。
- `HooksConfig.enabled` 为 `None` 表示**全部启用**;调用方可收紧这一默认 —— 例如 serve 嵌入场景通过 `hooks_explicit_only`(定义在 `crates/runtime/zhuye-exec/src/headless.rs`)把「未配置 = 全部启用」收紧为「未配置 = 不启用任何内置 hook」,显式列出的照常启用。**这是调用方的选择,不是本 crate 的默认行为**,改默认值前先确认 serve 场景的意图。
- **verify-hooks 门控插件的插件路径**经 `HooksConfig::enable_hook_names` 注入(把 hook 短名并进 `enabled` 列表,幂等;`None` 全启用语义不动):verification / test_runner 的启用是**双路径**(config `[hooks] enabled` 显式列出 OR `verify-hooks` 插件启用,等价),装配层在 explicit-only 收紧**之后**调用注入,保证 serve / 嵌入场景同样生效。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/hook.rs` | `Hook` trait 与 `HookError` |
| `src/event.rs` | hook 事件类型与事件种类 |
| `src/decision.rs` | 决策类型、合并与展平 |
| `src/engine.rs` | `HookEngine`:注册、派发、合并 |
| `src/config.rs` | `[hooks]` 配置段 → `HookEngine` 装配 |
| `src/shell.rs` | 外部命令式 hook 执行协议 |
| `src/builtins/` | 内置 hook 实现 |
| `src/file_read_state.rs` | 会话级「已读过该文件」状态 |

## 禁止事项

- 不得改动既有事件 / 决策变体的语义(协议冻结)。
- 不得让 `HookEvent` 携带 `ToolContext` 或任何来自 `zhuye-tools` 的类型(会成环)。
- 不得把 shell hook 的失败从 fail-closed 改成放行,也不得把完整父环境透传给子进程。
- 不得把内置 hook 的默认启用策略在本 crate 内硬改 —— 收紧策略由调用方通过配置表达。

## 深入阅读

- [docs/specs/tools-and-hooks.md](../../../docs/specs/tools-and-hooks.md) —— hook 事件 / 决策协议、内置 hook 与配置 schema、权限模式、审批门(本 crate 的系统级说明)
- [docs/plugins/dev-guide.md](../../../docs/plugins/dev-guide.md) —— 插件 `hooks.json` 与 shell hook 的写法
- [docs/guides/configuration.md](../../../docs/guides/configuration.md) —— `[hooks]` 配置段与环境变量
