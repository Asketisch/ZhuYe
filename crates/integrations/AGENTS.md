**何时读我:** 当你要改动 MCP 客户端、LSP 客户端、流式会话后端(定时 / 自动驾驶 / 队列)、Computer Use、浏览器控制、常驻 shell 会话池、git 工作流 MCP server、本地知识库 wiki、自动路由、端侧记忆沉淀、代码索引检索 shim 或安全扫描/通知时读本篇 —— `mcp` / `lsp` / `kms` / `memory-distill` 另有独立篇，其余 8 个 crate 的本地契约以本篇为准。

# crates/integrations/ —— 外部系统接入层

## 层定位

本层把本机子进程、远端 HTTP 端点与外部存储包装成框架可用能力（工具、调度器、插件本体），向下依赖 `protocol` / `abilities` / `resources`，由 `runtime` 消费；与 `orchestration` 互不依赖（全貌见 [docs/architecture/architecture.md](../../docs/architecture/architecture.md)）。

## crate 职责速览表

| crate | 一句话职责 | 本地契约在哪 |
|---|---|---|
| `mcp` | MCP 客户端：将外部 MCP server 的 tool / resource / prompt 接入注册表 | [mcp/](mcp/AGENTS.md) |
| `lsp` | LSP 客户端：以单一 `lsp` 工具承载 definition / references / hover | [lsp/](lsp/AGENTS.md) |
| `integration` | 安全扫描（cargo audit 包装）与 Webhook 通知 | 本篇「外部集成」 |
| `stream` | 流式会话后端：cron 定时 / autopilot 自动驾驶 / FIFO 队列 / 工作区同步 | 本篇「流式后端」 |
| `computer-use` | Computer Use：截屏与键鼠输入，含 a11y 寻址与动作后验 | 本篇「Computer Use」 |
| `browser` | 浏览器接口与扩展 shim：`BrowserBackend` trait + `DevToolsActivePort` 发现 + 外部 MCP 代理 | 本篇「浏览器控制」 |
| `shell` | 常驻 shell 会话池：启动进程 / 增量读 / 写 stdin / kill | 本篇「常驻 shell」 |
| `git-tools` | git 工作流 MCP server 协议层：分支摘要 / checkpoint 快照 | 本篇「git 工作流」 |
| `kms` | 本地知识库 wiki（grep 检索 + dream 固化），`plugins/kms` 本体 | [kms/](kms/AGENTS.md) |
| `model-routing` | 自动切换模型插件本体：`TierRouter`、`effort` 映射、`fallbacks`、`QuotaTracker`、`SmartSwitchController` 与 `models.dev` 刷新 | `plugins/model-routing/` + `RuntimePlugin` |
| `memory-distill` | 端侧 GGUF 小模型写侧沉淀与两阶段整理（`local-llm` feature 门控 `llama-cpp-2`） | [memory-distill/](memory-distill/AGENTS.md) |
| `code-search` | 代码索引检索 shim（`plugins/code-search` 本体）：Remote HTTP 与 Local stdio `coidx-mcp-server` 代理 | 本篇「代码索引检索」 |

## 本层本地契约

> 本篇正文里的文件路径一律相对仓库根目录。

### MCP 客户端（`mcp`）

- transport 三态：`McpTransport::Stdio`（默认）/ `Http`（`streamable-http`）/ `Sse`（legacy 委托 streamable-http），落点 `crates/integrations/mcp/src/config.rs` 与 `crates/integrations/mcp/src/client/transport.rs`；协议版本由 `crates/integrations/mcp/src/protocol/version.rs` 的 `PROTOCOL_VERSION` 固定。
- 工具全名强制 `mcp__<server>__<tool>` 前缀（`crates/integrations/mcp/src/client/tool.rs`），`emit_invoked_event` 先 `try_send` 再短超时 `select!` 防通道背压阻塞；热重载 `entry_unchanged` 同时比对 `timeout` 与 `oauth`；`timeout_ms` 覆盖握手、首次 `tools/list` 与单次调用，超时报 `McpServerFailed` 并清理连接；断开或列表失败必须取消共享 token 防遗留子进程。
- stdio env 用 `env_clear()` 仅放行 `HOME` / `PATH` + 显式 env（`inject_safe_env`）；资源按服务端顺序保留文本/二进制（base64 JSON）、`resources/subscribe` 变更订阅（转 `EventMsg::Custom("mcp.resource_updated")`）及嵌入/链接，透传 `structured_content` 与 `_meta.ui`/`ui://` MCP App 元数据；`progressToken`（`ProgressSink`）与请求取消、`roots/list` 自动通告工作区均已接入；自暴露 server（HTTP `crates/integrations/mcp/src/protocol_ext/server_mode.rs` 与 stdio `crates/integrations/mcp/src/protocol_ext/server_runtime.rs` `zhuye mcp-serve`）默认只读、支持 `--tool` 白名单与 `--allow-write --token` 鉴权。
- OAuth（`[mcp_servers.<name>.oauth]`）支持静态/env/`client_credentials`/`refresh_token`/`authorization_code`（PKCE S256 + `127.0.0.1:0` 回环 + `secrets` 缓存），缺端点走 RFC 9728 / RFC 8414 发现，无凭据报 `McpError::AuthRequired`；`with_runtime_sync` 用 `Weak` actor + `sync_lock` 处理 `list_changed` 并透传 `HostClientHandler` 的 `Elicitation`（form 按 schema 还原、link 只带 URL）与 `Sampling`（`SamplingPolicy` + `DenyAllSamplingApprover` 默认 fail-closed，仅白名单 server 开放 `.enable_sampling()`）。

### LSP 客户端（`lsp`）

- 只暴露单一工具 `lsp`（`crates/integrations/lsp/src/tool.rs`）：仅 stdio 传输与只读 MVP，只读 action 为 Auto / 并发安全；`stop_server` 超时同时取消 `client.cancel` 与 `client.peer.cancel`；JSON-RPC framing 严格按 `Content-Length: N\r\n\r\n`（`crates/integrations/lsp/src/transport.rs`）；配置走 `[lsp_servers.<name>]`，env 隔离同 MCP。

### 外部集成（`integration`）与流式后端（`stream`）

- `integration` 含 `notifications`（Webhook）与 `security_scan`（cargo audit 包装），不依赖任何 `zhuye-*` 内部 crate；已移除历史 stub 模块，不回填 stub。
- `stream` 含 `cron`、`autopilot`、`queue`、`workspace_sync`（及 `experimental` 门控的 `postgres_session`/`sse_redis`）；`QueueScheduler` 纯持久化 FIFO 存储先落盘再更新内存，`enqueue`/`enqueue_goal`/`clear`/`set_running`/结清均返回 `Result`，由 `zhuye_session::start_queue_driver` 承担事件驱动多轮推进；核心类型经 `crates/runtime/facade/src/lib.rs` 再导出。

### Computer Use（`computer-use`）与浏览器控制（`browser`）

- `computer-use`（`computer_*` 五工具）的 `xcap`/`enigo` 走默认关闭的 `real` feature，关闭返回 `MediaError::Unavailable` 不 panic（`crates/integrations/computer-use/src/backend.rs`、`types.rs`）；权限下限 `Prompt`；`crates/integrations/computer-use/src/a11y.rs` 负责 a11y 寻址与后验。
- `browser` 是纯接口与外部扩展 shim（**不下载浏览器**，权限下限 `Prompt`）：`crates/integrations/browser/src/backend.rs` 定义 `BrowserBackend`/`UnavailableBrowserBackend`，`crates/integrations/browser/src/shim.rs` + `crates/integrations/browser/src/bin/zhuye-browser-server.rs` 按「① attach `$ZHUYE_HOME/browser-profile/DevToolsActivePort` 或隔离启动 → ② 定位 `ZHUYE_BROWSER_MCP_BIN` / `ZHUYE_AGENT_BROWSER` / 同目录 / `PATH` → ③ env 传 `AGENT_BROWSER_CDP`/`AGENT_BROWSER_SESSION`（`zhuye-p<pid>-t<secs>`，不走 argv）并 stdio 双向代理」接入；外部不可用时返回降级指引不 panic。

### 常驻 shell（`shell`）、git 工作流（`git-tools`）、KMS / 记忆沉淀 / 代码索引

- `shell`：可交互长驻会话（不做 PTY），须保住四条细节：有界分块 + 跨块 UTF-8 容错、锁不跨 await、拿锁后分配序号、Unix `pgid`/Windows `JobHandle` 独立持久化（每流缓存 1 MiB）。
- `git-tools`：派发在 lib，`crates/integrations/git-tools/src/bin/zhuye-git-tools-server.rs` 只做 stdio，`crates/integrations/git-tools/src/bin/zhuye-cp-hook.rs` 为 Stop hook 永远 `exit 0` 且只用事件显式工作区；工具清单统一由 `tools_json()` 产出，版本用 `PROTOCOL_VERSION`。
- `kms`（`zhuye-kms-server`）与 `memory-distill`（`local-llm` 门控）契约见各自独立篇。
- `code-search`（`zhuye-code-search-server`）支持 `Remote`（REST）、`Local`（`$ZHUYE_HOME/code-search/index` 双向代理 `coidx-mcp-server` 并注入只读注解/过滤）与 `Degraded`（返回 `isError: true` 不阻断启动）；显式 `mode="remote"` 缺 `base_url` 或 `bin_dir` 缺失必须降级报错，URL 禁明文凭据且 `admin_token` 脱敏。

## 层内与跨层边界

- 层内 crate 互不依赖（唯一允许例外：`git-tools` → `git`），统一向下依赖 `protocol`/`config`/`tools` 等；严禁依赖 `runtime` 层，与 `orchestration` 互不依赖。
- wire 变体只在 `crates/protocol/protocol` 定义；`computer-use` / `browser` / `shell` / `git-tools` / `kms` / `model-routing` / `memory-distill` / `code-search` 按插件挂载，**不进 SDK facade**（`stream` 进 facade）。
- 通用纪律：子进程 `env_clear()` 隔离；不外泄第三方库错误类型；维护 crate 头部「已实现/未实现」清单；新增外部集成先做形态判断并优先插件化；能力变更同步 `tests/functional/` 与 `tests/COVERAGE.md`。

## 深入阅读

- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) · [docs/plugins/overview.md](../../docs/plugins/overview.md) · [docs/guides/cli.md](../../docs/guides/cli.md) · [crates/protocol/protocol/src/op.rs](../../crates/protocol/protocol/src/op.rs)
