# 异步/同步子代理、Goal 结算与队列驱动

本参考描述父子会话策略继承、在飞异步子代理登记表、回合收尾 `CheckStop` / `finalize_turn` 结算以及事件驱动队列推进的跨模块协作。

## 职责与源码事实源

| 环节 | 核心职责与不变式 | 源码 |
|---|---|---|
| 子代理工厂与策略继承 | `SubAgentFactory`、`SpawnThreadOverrides` 与 `subagent_m4_deps` | [`crates/orchestration/subagent/src/factory/mod.rs`](../../crates/orchestration/subagent/src/factory/mod.rs) |
| 子代理调用工具 | `CallSubAgentTool`（`sync` 阻塞 / `async` 注册并交出 `SpawnedChild`） | [`crates/orchestration/subagent/src/tools/mod.rs`](../../crates/orchestration/subagent/src/tools/mod.rs) |
| 在飞异步子代理登记表 | `PendingSubagentRegistry` 按线程建表、按派发回合令牌隔离、`abandon_turn` | [`pending_subagent.rs`](../../crates/abilities/tools/src/interaction/pending_subagent.rs) |
| 会话级可继承策略 | `AgentConfig` 与 `InheritablePolicy`（窗口覆盖 / 预算 / 路由 / 配额 / 压缩器） | [`agent.rs`](../../crates/runtime/core/src/config/agent.rs) |
| 回合收尾与挂起等待 | `check_stop`：先 `wait_any_for` 异步子代理，再判 Plan 收尾守卫与 `Stop` hook | [`check_stop.rs`](../../crates/runtime/core/src/graph/nodes/check_stop.rs) |
| 回合内结算与预算 | `finalize_turn` 于 `TurnComplete` 前经 `TurnSettled` 结算目标并回收 `abandon_turn` | [`turn_runner.rs`](../../crates/runtime/core/src/submission_loop/turn_runner.rs) |
| 恢复账本与 Goal 控制器 | `SessionLedger` 水合与 rewind 同步；`GoalController` 自校验与续作 | [`ledger.rs`](../../crates/runtime/core/src/ledger.rs)、[`controller.rs`](../../crates/orchestration/goal/src/controller.rs) |
| Goal / Plan 插件适配器 | `GoalModePlugin`、`PlanModePlugin` 通过 SPI 注入 `OpHandler` 与快照 | [`goal_mode.rs`](../../crates/runtime/session/src/bundled_plugins/goal_mode.rs)、[`plan_mode.rs`](../../crates/runtime/session/src/bundled_plugins/plan_mode.rs) |
| Coordinator 与队列驱动 | `apply_coordinator_from_config` 与事件驱动 `start_queue_driver` | [`coordinator.rs`](../../crates/runtime/session/src/coordinator.rs)、[`queue_driver.rs`](../../crates/runtime/session/src/queue_driver.rs) |
| 持久 FIFO 队列存储 | `QueueScheduler` 纯持久化认领/结清与 `wake_handle`（无跨层轮询） | [`queue.rs`](../../crates/integrations/stream/src/queue.rs) |

## 主运行路径

- **同步与异步子代理**：`call_<role>` 继承 `InheritablePolicy` 与每回合 `approval_policy`/`sandbox_policy`；`async` 将 `SpawnedChild` 移交后台任务并登记 `PendingSubagentRegistry`，`check_stop` 挂起等待结果后落盘并作为 `<system-reminder>` user 消息注入同一轮续跑，回合结束调 `abandon_turn` 级联取消未结清后台项。
- **Goal 回合内结算与队列推进**：[`plan_mode.rs`](../../crates/runtime/session/src/bundled_plugins/plan_mode.rs) / `GoalModePlugin` 挂接 `TurnSettled`，`finalize_turn` 在发射 `TurnComplete` 前同步结算目标（[`verifier.rs`](../../crates/orchestration/goal/src/verifier.rs)）；队列模式由 `start_queue_driver` 监听 `wake_handle` 与 `watch_turn_terminal` 推进下一条任务，独立 `/goal` 由 `submission_loop` 自动提交 `goal-cont-*`。
- **Coordinator worktree 隔离**：[`coordinator.rs`](../../crates/runtime/session/src/coordinator.rs) 探测 `git_root` 失败时直接记录隔离错误并拒绝派发 worker，不回退共享工作区；[`ledger.rs`](../../crates/runtime/core/src/ledger.rs) 在 rewind 时同步清理污染与待办缓存。

## 硬约束与故障语义

- **异步子代理不跨回合存活**：丢弃 `SpawnedChild` 或中断父回合必须连带取消后台任务，且 `wait_any_for` 按回合取消令牌筛选，避免 A 回合子代理结果注入 B 回合。
- **`CheckStop` 被取消直接返回 `None`**：等待异步子代理时取消不得跳回 `PreLoop`，否则已取消回合会空转整套前置流水线并误置 `completed_normally`。

## 验证命令

```bash
cargo test -p subagent -p goal -p core -p session
```
