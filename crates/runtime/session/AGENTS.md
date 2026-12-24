# session AGENTS.md

> **何时读我**：改动 `ZhuyeConfig → AgentConfig` 映射、M4/扩展工具装配、共享默认 `RuntimePlugin` 清单、Coordinator、队列驱动或密钥审计接线时，读本篇。

## 本 crate 是什么

`exec`（headless / serve）与 `zhuye`（同步/异步库门面 `ZhuyeBuilder`）的**共享会话装配层**：将两入口原本各自手写的配置投影、权限与沙箱装配、M4 引导、扩展工具与 16 项内置 `RuntimePlugin` 挂载收敛为单一事实源，消除路径漂移。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/lib.rs` | 门面出口：聚合暴露共享装配函数、扩展工具与安全/观测辅助 |
| `src/config_map.rs` | `apply_zhuye_config` / `apply_permission_layers` / `apply_sandbox_config`、`default_tool_registry*` 与 `resolve_prompt_guard` |
| `src/plugins.rs` | `default_runtime_plugins`（16 项默认插件唯一清单）、`goal_mode_plugin_from_config`、`reload_runtime_plugins` 与 `thread_runtime_plugin_extras*` |
| `src/extensions.rs` | `register_session_m4_tools`、`wire_cron_scheduler`、`wire_goal_queue_plugin*`、`mount_sync_bundled_plugins*` |
| `src/bundled_plugins/` | 8 个默认内建有状态插件实现：`plan_mode` / `goal_mode` / `smart_prompt` / `deliverables`（经 `SessionTurnListener` 记录回合起始 git 基线并在 `TurnSettled` 做差异对比）/ `btw` / `arena` / `memory_curator` / `workflow_dag` |
| `src/hooks.rs` | `build_hook_engine`、`AgentsMdHook`（首轮注入用户级 + 项目级 `AGENTS.md`，单文件上限 32 KiB）与 `CrossSessionRecallHook` |
| `src/m4.rs` | `bootstrap_m4`：装配 `AgentDefinition`、`PromptBuilder`、skills、memory/notes、compactor 与 rollout |
| `src/queue_driver.rs` | `start_queue_driver`：事件驱动多轮 FIFO + Goal 推进（经 `goal-mode:driver` 快照 SPI，无轮询） |
| `src/coordinator.rs` | `apply_coordinator_from_config`、`bootstrap_m5` 与 `configure_plugin_subagents`（worktree 隔离校验） |
| `src/security.rs` | `try_open_session_audit_log`（持久化会话 fail-closed）、遗留 `open_session_audit_log`（仅测试/兼容）与 `resolve_secret_reference`（`secret://` 解析并强制写入脱敏 `AuditKind::SecretAccess` 记录） |
| `src/observability.rs` | `build_sanitizer`、`build_telemetry_sink` 与 `maybe_spawn_activity_logger` |
| `src/side_channel.rs` | `build_side_channel_driver` 与 `SideChannelSecurity` |
| `src/tools/` | 会话扩展工具实现：`CronTool` / `GoalTool` / `MemoryTool` / `PreferenceTool` / `QueueTool` |

## 本地契约与同步点

- **单源装配消除 `build` / `build_async` / `exec` 漂移**：所有入口均须通过 `extensions` 与 `default_runtime_plugins` 挂载工具与内置插件（包括 `mount_sync_bundled_plugins_with_selection` 同步分支）；新增默认插件必须同时在此登记，并在 `facade` 的 `default_plugins` 集成测试断言覆盖。
- **仅承载交集，不引入单侧依赖**：本 crate 依赖 `core` 及其下层，绝不反向引用 `exec` / `facade` / `cli` / `py`，也不引入仅属于某单一入口的存储或 UI 依赖。
- **Coordinator 隔离失败即拒派发**：`apply_coordinator_from_config` 探测 `git_root` 失败时登记 `set_worktree_isolation_error`，禁止静默回退共享工作区。
- **密钥与审计同源**：`resolve_secret_reference` 绝不输出密钥明文；持久化会话入口（`exec`/`serve` 与 `rollout_enabled=true` 的 `Builder`）必须使用 `try_open_session_audit_log`，打开审计目录失败时 fail-closed 拒启（遗留 `open_session_audit_log` 仅保留测试/兼容）。
- **挂载不无条件清空恢复前缀**：`SmartPromptPlugin::mount` 依赖 `model_call` 的 `capture_if_stale` 按键校验，不得在挂载期无条件 `invalidate_prompt_cache()`。

## 禁止事项

1. 不要在 `exec` 或 `facade` 中绕过本 crate 私自拼装第二个默认插件或工具注册列表。
2. 不要在本 crate 引用 `exec`、`facade`、`cli` 或 `py`。
3. 不要在 `AgentsMdHook` 等上下文注入中改变单文件 32 KiB 截断与 `UserPromptSubmit` 首轮只注一次的语义。

## 深入阅读

- [crates/runtime/AGENTS.md](../AGENTS.md) —— 运行时层定位与入口边界
- [docs/subsystems/plugin-runtime.md](../../../docs/subsystems/plugin-runtime.md) —— Plugin v2 双轨运行时与热重载全链路
- [docs/subsystems/subagent-and-orchestration.md](../../../docs/subsystems/subagent-and-orchestration.md) —— Coordinator、Goal 结算与队列驱动
