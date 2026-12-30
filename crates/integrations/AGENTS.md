**何时读我:** 当你要改动 MCP 客户端、LSP 客户端、流式会话后端（定时 / 自动驾驶 / 队列）、自动模型路由 `RuntimePlugin` 或安全扫描/Webhook 通知时读本篇 —— `mcp` / `lsp` 另有独立篇，其余 3 个 crate 的本地契约以本篇为准。

# crates/integrations/ —— 外部系统接入层

## 层定位

本层把本机子进程、远端 HTTP 端点与外部存储包装成框架可用能力（工具、调度器、内置 `RuntimePlugin`），向下依赖 `protocol` / `abilities` / `resources`，由 `runtime` 消费；与 `orchestration` 互不依赖（全貌见 [docs/architecture/architecture.md](../../docs/architecture/architecture.md)）。原 7 个可独立分发的插件 crate（`kms`、`shell`、`git-tools`、`computer-use`、`browser`、`memory-distill`、`code-search`）已彻底迁至 [**Asketisch/ZhuYe-Plugins**](https://github.com/Asketisch/ZhuYe-Plugins)。

## crate 职责速览表

| crate | 一句话职责 | 本地契约在哪 |
|---|---|---|
| `mcp` | MCP 客户端：将外部 MCP server 的 tool / resource / prompt 接入注册表 | [mcp/](mcp/AGENTS.md) |
| `lsp` | LSP 客户端：以单一 `lsp` 工具承载 definition / references / hover | [lsp/](lsp/AGENTS.md) |
| `integration` | 安全扫描（cargo audit 包装）与 Webhook 通知 | 本篇「外部集成」 |
| `stream` | 流式会话后端：cron 定时 / autopilot 自动驾驶 / FIFO 队列 / 工作区同步 | 本篇「流式后端」 |
| `model-routing` | 自动切换模型内置 `RuntimePlugin`：`TierRouter`、`effort` 映射、`fallbacks`、`QuotaTracker`、`SmartSwitchController` 与 `models.dev` 刷新 | 进程内 `RuntimePlugin` |

## 本层本地契约

> 本篇正文里的文件路径一律相对仓库根目录。

### MCP 客户端（`mcp`）

- transport 三态：`McpTransport::Stdio`（默认）/ `Http`（`streamable-http`）/ `Sse`（legacy 委托 streamable-http），落点 `crates/integrations/mcp/src/config.rs` 与 `crates/integrations/mcp/src/client/transport.rs`；协议版本由 `crates/integrations/mcp/src/protocol/version.rs` 的 `PROTOCOL_VERSION` 固定。
- 工具全名强制 `mcp__<server>__<tool>` 前缀并规整为 `^[A-Za-z0-9_-]{1,64}$`（`crates/integrations/mcp/src/client/tool.rs` 的 `mcp_tool_full_name` / `mcp_tool_prefix`，非法字符替换 `_`、超长截断带散列后缀），`emit_invoked_event` 先 `try_send` 再短超时 `select!` 防通道背压阻塞；热重载 `entry_unchanged` 同时比对 `timeout` 与 `oauth`；`timeout_ms` 覆盖握手、首次 `tools/list` 与单次调用，超时报 `McpServerFailed` 并清理连接；断开或列表失败必须取消共享 token 防遗留子进程。
- stdio env 用 `env_clear()` 仅放行 `HOME` / `PATH` + 显式 env（`inject_safe_env`）；资源按服务端顺序保留文本/二进制（base64 JSON）、`resources/subscribe` 变更订阅（转 `EventMsg::Custom("mcp.resource_updated")`）及嵌入/链接，透传 `structured_content` 与 `_meta.ui`/`ui://` MCP App 元数据；`progressToken`（`ProgressSink`）与请求取消、`roots/list` 自动通告工作区均已接入；自暴露 server（HTTP `crates/integrations/mcp/src/protocol_ext/server_mode.rs` 与 stdio `crates/integrations/mcp/src/protocol_ext/server_runtime.rs` `zhuye mcp-serve`）默认只读、支持 `--tool` 白名单与 `--allow-write --token` 鉴权。
- OAuth（`[mcp_servers.<name>.oauth]`）支持静态/env/`client_credentials`/`refresh_token`/`authorization_code`（PKCE S256 + `127.0.0.1:0` 回环 + `secrets` 缓存），缺端点走 RFC 9728 / RFC 8414 发现，无凭据报 `McpError::AuthRequired`；`with_runtime_sync` 用 `Weak` actor + `sync_lock` 处理 `list_changed` 并透传 `HostClientHandler` 的 `Elicitation`（form 按 schema 还原、link 只带 URL）与 `Sampling`（`SamplingPolicy` + `DenyAllSamplingApprover` 默认 fail-closed，仅白名单 server 开放 `.enable_sampling()`）。

### LSP 客户端（`lsp`）

- 只暴露单一工具 `lsp`（`crates/integrations/lsp/src/tool.rs`）：仅 stdio 传输与只读 MVP，只读 action 为 Auto / 并发安全；`stop_server` 超时同时取消 `client.cancel` 与 `client.peer.cancel`；JSON-RPC framing 严格按 `Content-Length: N\r\n\r\n`（`crates/integrations/lsp/src/transport.rs`）；配置走 `[lsp_servers.<name>]`，env 隔离同 MCP。

### 外部集成（`integration`）与流式后端（`stream`）

- `integration` 含 `notifications`（Webhook）与 `security_scan`（cargo audit 包装），不依赖任何 `zhuye-*` 内部 crate；已移除历史 stub 模块，不回填 stub。
- `stream` 含 `cron`、`autopilot`、`queue`、`workspace_sync`（及 `experimental` 门控的 `postgres_session`/`sse_redis`）；`QueueScheduler` 纯持久化 FIFO 存储先落盘再更新内存，`enqueue`/`enqueue_goal`/`clear`/`set_running`/结清均返回 `Result`，由 `zhuye_session::start_queue_driver` 承担事件驱动多轮推进；核心类型经 `crates/runtime/facade/src/lib.rs` 再导出。`workspace_sync` 接受本地路径、`file://` 与常见远程 Git 协议，并拒绝选项注入和远程助手语法，克隆时显式禁用 `ext` 协议。

## 层内与跨层边界

- 层内 crate 互不依赖，统一向下依赖 `protocol`/`config`/`tools` 等；严禁依赖 `runtime` 层，与 `orchestration` 互不依赖。
- wire 变体只在 `crates/protocol/protocol` 定义；`model-routing` 作为默认内置 `RuntimePlugin` 挂载，**不进 SDK facade**（`stream` 进 facade）；外部独立二进制插件源码统一留在 `Asketisch/ZhuYe-Plugins`。
- 通用纪律：子进程 `env_clear()` 隔离；不外泄第三方库错误类型；维护 crate 头部「已实现/未实现」清单；新增外部集成先做形态判断并优先插件化；能力变更同步 `tests/functional/` 与 `tests/COVERAGE.md`。

## 深入阅读

- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) · [docs/plugins/overview.md](../../docs/plugins/overview.md) · [docs/guides/cli.md](../../docs/guides/cli.md) · [crates/protocol/protocol/src/op.rs](../../crates/protocol/protocol/src/op.rs)
