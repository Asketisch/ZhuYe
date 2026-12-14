# Prompt 缓存、动态提醒与上下文压缩

本参考描述跨 `prompt`、`compact`、`llm`、`tools`、`core`、`session` 的请求前缀稳定、缓存保温、工具结果溢出与多级压缩链路。

## 职责与源码事实源

| 环节 | 核心职责与不变式 | 源码 |
|---|---|---|
| 前缀缓存与快照 | `PromptPrefixCache` / `PrefixKey` 锁定 `core_text` 与工具指纹；`patch_todo_section` 局部更新 todo | [`prompt_cache.rs`](../../crates/runtime/core/src/prompt_cache.rs) |
| 提示词锚点与缓存监控 | `find_prefix_anchor` 跳过 `System`/`Tool` 与纯 `<system-reminder>` 消息；`CacheBreakDetector` 监控破损 | [`caching.rs`](../../crates/abilities/prompt/src/caching.rs) |
| 动态提醒尾注 | `SystemReminderEnvelope` 以请求级尾部 user 消息追加，不写入 `state.messages` 与 rollout | [`reminder.rs`](../../crates/runtime/core/src/reminder.rs) |
| 压缩会话状态机 | `CompactionSession::run_step` 统一 `[0.7x, 1.0x)` 校准窗口（比例上限 `3.0`）并推进 `RapidRefillGuard` | [`session.rs`](../../crates/abilities/compact/src/session.rs) |
| 快速回填熔断 | `RapidRefillGuard` 在 `Skip` 时仍推进步数窗口；仅估算可信且降到阈值下才登记锚点 | [`refill.rs`](../../crates/abilities/compact/src/refill.rs) |
| 工具结果上下文预算 | `limit_model_content` 按至多 12 KiB / 8 KiB 预览截断，溢出文本经 `SpillLocator` 写入安全目录 | [`result_budget.rs`](../../crates/abilities/tools/src/guards/result_budget.rs) |
| 线缆折叠与缓存口径 | `fold_system_messages` 折叠内联 `System`；Anthropic 等适配层需折入缓存分段至 `input_tokens` | [`request.rs`](../../crates/abilities/llm/src/request.rs) |
| 保温决策与调度 | 纯函数收益评估在 `llm`，`CacheWarmingScheduler` 在 `core` 保证单飞、代际失效与零污染 | [`cache_warming.rs`](../../crates/runtime/core/src/cache_warming.rs) |

## 主运行路径

- **请求前缀装配**：[`pre_loop.rs`](../../crates/runtime/core/src/graph/nodes/pre_loop.rs) → `PromptPrefixCache::resolve_cached_system` 复用已捕获快照或由 [`crates/runtime/core/src/graph/nodes/model_call/mod.rs`](../../crates/runtime/core/src/graph/nodes/model_call/mod.rs) 调 `capture_if_stale` 重捕获；插件 `FrozenHeader` 进 system 块，`DynamicReminder` 留 `pending_plugin_reminder` 于请求组装时附至尾部。
- **工具结果与压缩升级**：[`tool_exec.rs`](../../crates/runtime/core/src/graph/nodes/tool_exec.rs) 先向宿主发原始结果，再调 `limit_model_content` 截断模型文本并落盘；下轮 `PreLoop` 调 `CompactionSession::run_step` 按 microcompact → smart-prune → LLM 摘要升级，`Op::Compact` 的 `force` 穿透至两阶段且不因 microcompact 后水位下降提前跳过。
- **保温重放**：模型调用成功后记录 `WarmCandidate`（同凭据客户端 + `cache_generation`），到期只改 `max_tokens=1` 与 `METADATA_WARM_REPLAY` 重放，[`crates/abilities/llm/src/cache_warming.rs`](../../crates/abilities/llm/src/cache_warming.rs) 决定收益；不写 rollout、不发 `TokenCount`。

## 硬约束与故障语义

- **动态提醒严禁进入历史**：将 `turn-meter` 等逐迭代变化文本塞入 `state.messages` 会破坏缓存前缀、撑爆上下文触发 rapid-refill 误熔断并干扰按 last-user 路由（参见 [`smart_prompt.rs`](../../crates/runtime/session/src/bundled_plugins/smart_prompt.rs) 与 [`anthropic.rs`](../../crates/abilities/llm/src/providers/anthropic.rs)）。
- **挂载不清空恢复快照**：`SmartPromptPlugin::mount` 不得无条件 `invalidate_prompt_cache()`，避免 `--resume` 恢复的首轮重复重捕获与写多条 `prompt_snapshot`。
- **TokenUsage 子集不变式**：`cached_tokens` 与 `cache_write_tokens` 是 `input_tokens` 子集；Anthropic 上报前必须调用 `TokenUsage::fold_cache_segments`。

## 验证命令

```bash
cargo test -p compact -p prompt -p core -p session
pytest tests/functional/runtime/test_v1x_reliability.py -k prompt_snapshot
```
