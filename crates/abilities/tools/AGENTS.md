**何时读我**:你要新增 / 修改 / 移除内置工具,或改动工具注册表、工具执行队列、审批门、路径沙箱时,先读本篇;改了工具清单或工具输出上限,必须按下方同步点走完。

# tools —— 内置工具与工具执行

## 本 crate 是什么

`Tool` trait 与全部内置工具的实现所在，外加工具注册表、执行队列、审批门与路径沙箱。`ToolError` / `ToolOutput` 定义在 `protocol`（见 `tool.rs` 模块头）以打破 `tools ↔ hooks` 循环依赖；PII 脱敏核已迁入 `zhuye_sanitize::pii`，`src/sanitize/` 保留工具侧来源与封装入口。

## 本地契约

- IPv4 映射 IPv6 的 web 地址复用 IPv4 内网过滤；切换 PII 档位不改变密钥脱敏规则；密钥赋值脱敏保留 JSON 引号与基本类型的合法结构，并与 `zhuye_sanitize` 及隐私掩码捕获组保持一致；Notebook 编辑保留未修改单元格字段与根级扩展数据。
- **执行队列与记录**：同批按输入顺序切分连续安全区间并发，非安全工具作串行屏障；严格工具记录在审批/hook 放行后、执行前写开始项，只读能力缺省 `false`（并发安全 ≠ 无副作用），终态写失败向宿主报告并保留开始项对账。
- **文件与进程安全**：`grep` BM25 按每文件语料评分且两模式逐行扫描（单行 >32 MiB 显式报错），`grep`/`glob` 在线程池执行并响应取消；`sandbox::open_readonly` / `open_append` 固定句柄防符号链接；`read` 分页返回 mtime（`byte_offset`/`byte_limit` 最大 4096 字节不与行分页混用）；`bash` 丢弃分别标注 stdout/stderr，含未解析语法退回审批，Unix 共用 `child_process::GroupedChild` 先杀独立进程组再回收。
- **`ToolRegistry::list_specs`** 按工具名稳定排序，避免注册顺序差异破坏模型前缀缓存。

### 1. 内置工具清单必须三处同步

| 同步点 | 落点 |
|---|---|
| 计数常量 | `src/builtin_tools.rs` 的 `BUILTIN_TOOL_COUNT`（全开 25）与 `UNGATED_BUILTIN_TOOL_COUNT`（无条件 22） |
| 计数断言 | 同文件 `tests` 的 `registers_the_full_builtin_set` / `gates_off_skip_plugin_tools_only` |
| 权威清单 | `docs/specs/tools-and-hooks.md` §2「内置工具契约」名称与用途表 |

- `register_builtin_tools_with_gates` 统一注册核心内置工具（`web_search` / `notebook_edit` 默认开，`deferred_call` 默认关；门由 `zhuye_plugin::bundled_tool_gates` 构造，关闭 = 不进注册表）。`ast` 反向依赖本 crate，故 `AstTool` 由调用方注入，严禁在 `Cargo.toml` 反向依赖 `ast`。

### 2. 工具输出上限与文档同源

- 各工具保持各自截断上限（16 KiB 是 rollout JSONL 单字段落盘上限，非工具统一截断）；模型侧文本上下文预算统一走 `guards/result_budget.rs::limit_model_content`（不改宿主原始结果，溢出文本由 `sandbox::write_spill_text` 写安全工作区目录）。
- 按字节截断必须走 `zhuye_protocol::truncate_str` / `truncate_string_in_place` 对齐 UTF-8 字符边界。**改动任一工具输出上限须同步 `docs/specs/tools-and-hooks.md` §2。**

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/tool.rs` | `Tool` trait、权限/风险路由方法（`action_permission_in_mode` / `risk_level` / `permission_command` / `permission_target`）与 `PermissionTarget` |
| `src/registry.rs` | name → 工具注册表（带 source 标记与 `FloorEnforcingTool` 夹紧代理，复制/派发用 `get_with_source`） |
| `src/builtin_tools.rs` | 内置工具统一注册入口与计数常量 |
| `src/queue.rs` | 工具执行队列（串并行分组、委托 `ToolAuthorizer` 与 `approval/gate.rs`，返回 `post_hook_reminders`） |
| `src/sandbox.rs` | 路径沙箱（读全盘+凭证拒；写经 `resolve_writable_path_with_approval` 限允许根 + 保护 `.git`/`.agents`/`.aws` + `.zhuye` `PROTECTED_ZHUYE_CHILDREN`；越界改走 `ask_tool_forced`，但 `ToolContext.subagent_scope=true` 硬拒 `PathEscape`） |
| `src/approval/` | `authorizer.rs`（`ToolAuthorizer` + `dispatch_post_tool_hooks` / `forward_emitted_hook_events`）、`gate.rs`（审批决策路由）与 `ApprovalContext` waiter 表族 |
| `src/builtins/` | 六簇内置工具实现（fs/web/human/plan/exec/meta）；对外平铺路径契约见 [builtins/AGENTS.md](src/builtins/AGENTS.md) |
| `src/guards/` | `arg_repair` / `loop_guard` / `result_budget`（`limit_model_content` + `SpillLocator` / `SpillRegistry`） / `web_guard` |
| `src/checkpoint/` | `snapshot`（下沉 git） / `checkpoint_tool` / `worktree` |
| `src/interaction/` | `human_input` / `plan_approval` / `pending_subagent`（在飞异步子代理登记表） |
| `src/execution/` | `code_mode`（`experimental` 门控）/ `child_process`（进程组隔离）/ `remote` / `office` |
| `src/extension.rs` | 运行时插件扩展 trait（含回合起始/结束监听 `SessionTurnListener`） |

## 在飞异步子代理登记表（`src/interaction/pending_subagent.rs`）

`PendingSubagentRegistry` 由工具侧（`ToolContext.pending_subagents`）与 `core` 引擎侧（`NodeContext.pending_subagents`）共用，下沉本 crate 是 `subagent → core → tools` 依赖方向的必然：
1. **每线程一份，按回合令牌隔离**：`AgentConfig::new` 每线程建表，但同线程可并发多回合，故等待与取走必须用 `has_pending_for` / `wait_any_for` / `take_completed_for` 按 `owner` 令牌筛选。
2. **异步子代理不跨回合**：后台任务须同时监听放弃句柄与父回合令牌，任一触发即丢弃 `SpawnedChild`；回合结束由 `core` 调 `abandon_turn(&turn_cancel)`。
3. **终态首个为准，迟到/已弃忽略**：`complete` 幂等，`take_completed` 或 `abandon_turn` 后不再重建条目；`PendingCompletionGuard` 仅在后台任务意外中止时兜底。

## v1.x 关键机制

- **来源追踪**：队列写入来源类别、摘要键与污染状态，关闭时清除自报保留字段；仅 `enforce` 将已污染来源的后续 Review 升为 Block，不代替权限/沙箱。
- **`deferred_call`**（`tool-defer` 插件，默认关）：仅入口已注册且目标为 MCP 或声明 `is_deferred()` 时在派发前展开，按真实工具走审批/hook/floor，禁止直接执行与嵌套转发；`registry.deferred_tool_names()` 供公告与按需激活。
- **声明式权限与 `stop_turn`**：`Tool` 声明权限与风险并受 `FloorEnforcingTool` 夹紧，`Auto` 模式下 `PermissionMode::Deny` 直接拒绝；`metadata["stop_turn"]=true` 结算后置 `force_final_answer` 收口回合。

## 禁止事项

- 不得与 `hooks` 另造错误类型（复用 `protocol::ToolError`），也不得反向依赖 `ast`。
- 不得跳过「清单三处同步」，或改用统一输出截断值/绕过 UTF-8 字符边界切片。

## 深入阅读

- [docs/specs/tools-and-hooks.md](../../../docs/specs/tools-and-hooks.md) · [docs/subsystems/sandbox-and-permissions.md](../../../docs/subsystems/sandbox-and-permissions.md) · [docs/subsystems/subagent-and-orchestration.md](../../../docs/subsystems/subagent-and-orchestration.md) · [docs/architecture/architecture.md](../../../docs/architecture/architecture.md)
