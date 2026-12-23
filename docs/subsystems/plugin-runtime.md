# Plugin v2 双轨运行时、门控与热重载

本参考描述磁盘/市场声明式插件、进程内 `RuntimePlugin`（默认主路径 16 项实例：15 项基础 + 条件追加 `background-watch`）、门控工具开关（24 项 `BUNDLED_PLUGIN_DEFAULTS`）在 `plugin`、`config`、`session`、`core`、`exec`、`facade` 之间的统一装配与热重载链路。

## 职责与源码事实源

| 环节 | 核心职责与不变式 | 源码 |
|---|---|---|
| Manifest 与能力模型 | `PluginManifest` 定义唯一权威；`PluginUiHints` 权威定义在协议层（此处 re-export）；未知键静默忽略（无 `deny_unknown_fields`） | [`manifest.rs`](../../crates/resources/plugin/src/manifest.rs)、[`plugins.rs`](../../crates/protocol/protocol/src/event_msg/plugins.rs) |
| 门控插件唯一清单 | `BUNDLED_PLUGIN_DEFAULTS`（24 项）与 `bundled_tool_gates_with_profile` | [`bundled.rs`](../../crates/resources/plugin/src/bundled.rs) |
| 轨道一进程内 SPI | `RuntimePlugin`、`PromptSectionContributor`、`LlmTrafficTransform`、`PluginOpHandler` 等契约 | [`native.rs`](../../crates/resources/plugin/src/native.rs) |
| 双轨托管与代际隔离 | `try_bootstrap_plugins_v2`（生产 fail-closed）/ `bootstrap_plugins_v2`（测试/兼容）、`reload_plugins_v2`、`dir_checksum_sha256` 加载期校验与 `PluginReloadMode::DeferredForActiveSessions` | [`runtime.rs`](../../crates/resources/plugin/src/runtime.rs)、[`integrity.rs`](../../crates/resources/plugin/src/integrity.rs) |
| 配置校验与解析 | `resolve_plugin_config` 注入默认值并透传至 MCP / ShellHook / WASM / `RuntimePlugin` | [`config_resolver.rs`](../../crates/resources/plugin/src/config_resolver.rs) |
| 默认内建插件工厂 | `default_runtime_plugins` 与 `reload_runtime_plugins` 统一清单，同步/异步入口共用 | [`plugins.rs`](../../crates/runtime/session/src/plugins.rs) |
| 共享会话扩展挂载 | `mount_sync_bundled_plugins*`、`wire_goal_queue_plugin_with_profile`、`register_session_m4_tools` | [`extensions.rs`](../../crates/runtime/session/src/extensions.rs) |
| 内置工具门控注册 | `BundledToolGates` 包裹 `web_search` / `notebook_edit` / `deferred_call` | [`builtin_tools.rs`](../../crates/abilities/tools/src/builtin_tools.rs) |
| 配置热重载覆盖层 | `ConfigWatcher::spawn_with_overlay` 保留 CLI `--disable-plugin` 等参数不被磁盘配置冲掉 | [`watch.rs`](../../crates/resources/config/src/watch.rs) |

## 主运行路径

- **启动装配**：[`headless.rs`](../../crates/runtime/exec/src/headless.rs)（`exec`/`serve`）与 [`builder.rs`](../../crates/runtime/facade/src/builder.rs)（`ZhuyeBuilder::build`/`build_async`）共用 `zhuye_session` 构造 `BundledToolGates`、调用 `default_runtime_plugins` 并经 `try_bootstrap_plugins_v2` 挂载到 `AgentThread` 各类共享 sink；`serve` 在 `SessionConfigured` 前广播 `PluginsConfigured`。
- **热重载路径**：[`reload.rs`](../../crates/runtime/exec/src/reload.rs) 接收带着 CLI 覆盖层的 `ZhuyeConfig` 差集（含 `[routing]`/`[prompts]`/`[sanitize]` config-hash 变更），经 `reload_runtime_plugins` 重建受影响插件并交 `PluginRuntime` 在在途回合收敛后切换代际。
- **安装与缓存模型**：[`loader.rs`](../../crates/resources/plugin/src/loader.rs) 仅执行注册与反挂；本地安装走缓存目录完整复制，源码修改需重新安装才生效。

## 硬约束与故障语义

- **`build` / `build_async` / `exec` 严禁各自手写清单**：扩展内建插件与门控逻辑集中于 `zhuye_session` 与 `zhuye_plugin::bundled`，否则同步/异步 Builder 或 CLI 立即出现工具面漂移。
- **`--plan-mode` 与禁用冲突 fail-closed**：启用 `plan_mode` 同时禁用 `plan-mode`（或设 `PluginProfile::Pure` 未白名单）时，启动期直接拒绝并返回 `BuilderError::PlanModePluginDisabled` / CLI 错误。
- **门控型工具与 Hook 配置顺序**：[`crates/abilities/hooks/src/config.rs`](../../crates/abilities/hooks/src/config.rs) 的 `verify-hooks` 注入必须在 `serve` 的 `hooks_explicit_only` 收紧之后执行，确保显式启用仍生效。

## 验证命令

```bash
cargo test -p plugin -p session -p facade
cargo test -p facade --test it default_plugins
```
