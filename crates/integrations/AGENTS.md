**何时读我:** 当你要改动 MCP 客户端、LSP 客户端、流式会话后端(定时 / 自动驾驶 / 队列)、Computer Use、浏览器控制、常驻 shell 会话池、git 工作流 MCP server、本地知识库 wiki、端侧记忆沉淀、代码索引检索 shim 或安全扫描/通知时读本篇 —— 本层 12 个 crate 中 `zhuye-mcp` / `zhuye-lsp` / `zhuye-kms` / `zhuye-memory-distill` 已有独立篇(见速览表链接),其余 8 个 crate 的本地契约以本篇为准。

# crates/integrations/ —— 外部系统接入层

## 层定位

integrations 是六层分层中的**外部系统接入层**:把本机子进程、远端 HTTP 端点与外部会话文件包装成框架内可用的能力(工具、调度器、导入器)。依赖方向自上而下 —— 本层向下依赖 `protocol` / `abilities` / `resources`,由上方 `runtime` 层消费;`orchestration` 与本层互不依赖。分层与依赖方向的全貌见 [docs/architecture/architecture.md](../../docs/architecture/architecture.md)。

## crate 职责速览表

本层 12 个 crate 中 `zhuye-mcp` / `zhuye-lsp` / `zhuye-kms` / `zhuye-memory-distill` 有独立篇(见链接),其余 8 个 crate **没有独立篇**,下表只定位,细则见后续小节。

| crate | 一句话职责 | 本地契约在哪 |
|---|---|---|
| `zhuye-mcp` | MCP 客户端:把外部 MCP server 的 tool / resource / prompt 接入工具注册表 | [zhuye-mcp/](zhuye-mcp/AGENTS.md) |
| `zhuye-lsp` | LSP 客户端:以单一 `lsp` 工具承载 definition / references / hover | [zhuye-lsp/](zhuye-lsp/AGENTS.md) |
| `zhuye-integration` | 安全扫描(cargo audit 包装)与 Webhook 通知 | 外部集成 |
| `zhuye-stream` | 流式会话后端:cron 定时 / autopilot 自动驾驶 / FIFO 队列 / 工作区同步 | 流式后端 |
| `zhuye-computer-use` | Computer Use:截屏与键鼠输入,含 a11y 寻址与动作后验 | Computer Use |
| `zhuye-browser` | 浏览器控制接口与扩展接入 shim：`BrowserBackend` trait + `DevToolsActivePort` 发现契约 + 外部 MCP 代理 | 浏览器控制 |
| `zhuye-shell` | 常驻 shell 会话池:启动进程 / 增量读 / 写 stdin / kill | 常驻 shell |
| `zhuye-git-tools` | git 工作流 MCP server 协议层:分支摘要 / checkpoint 快照 | git 工作流 |
| `zhuye-kms` | 本地知识库 wiki(grep 检索 + dream 固化),`plugins/kms` 的能力本体 | [zhuye-kms/](zhuye-kms/AGENTS.md) |
| `zhuye-model-routing` | 自动切换模型插件(`plugins/model-routing` 本体):`TierRouter` 启发式分级与迟滞防抖、`effort` 映射、`fallbacks` 降级、`QuotaTracker` 冷却、`SmartSwitchController` 轮询与 `models.dev` 后台刷新 | `plugins/model-routing/` + `RuntimePlugin` |
| `zhuye-memory-distill` | 端侧 GGUF 小模型写侧记忆沉淀与两阶段语义整理(`plugins/memory-distill` 本体,`local-llm` feature 门控 `llama-cpp-2`) | [zhuye-memory-distill/](zhuye-memory-distill/AGENTS.md) |
| `zhuye-code-search` | 代码索引检索 shim(`plugins/code-search` 本体):Remote HTTP 检索与 Local stdio `coidx-mcp-server` 代理 | 代码索引检索 |

## 本层本地契约

> 本篇正文里的文件路径一律相对仓库根目录。

### MCP 客户端(`zhuye-mcp`)

- transport 三态:`McpTransport::Stdio`(默认)/ `Http`(别名 `streamable-http`)/ `Sse`(legacy 兼容别名,实现上委托 streamable-http 客户端)。落点:`crates/integrations/zhuye-mcp/src/config.rs`、`crates/integrations/zhuye-mcp/src/client/transport.rs`。
- 协议版本由常量 `PROTOCOL_VERSION` 固定(`crates/integrations/zhuye-mcp/src/protocol/version.rs`),判断 wire 兼容性先看它。
- 工具全名强制 `mcp__<server>__<tool>` 前缀(`crates/integrations/zhuye-mcp/src/client/tool.rs`),不得与内置工具重名;工具调用完成/失败的事件派发(`emit_invoked_event`)先 `try_send` 再带取消与短超时 `select!`,避免事件通道背压阻塞结果返回。
- 配置走 `[mcp_servers.<name>]` TOML 表;热重载(`entry_unchanged`)同时比较 `timeout` 与 `oauth`,变更即重建连接。
- `timeout_ms` 同时约束连接握手、首次 `tools/list` 和单次工具调用；初始化超时上报 `McpServerFailed` 并清理连接。
- stdio 子进程 env 用 `env_clear()` 隔离,只注入 `HOME` / `PATH` + 用户显式 env(`crates/integrations/zhuye-mcp/src/client/transport.rs` 的 `inject_safe_env`)。
- MCP 连接主动关闭或对端断开时必须取消共享 token 并结束后台任务；握手后工具列表获取失败也必须关闭连接，不能遗留子进程。
- MCP 资源读取按服务端顺序保留文本、二进制及来源信息；二进制以 base64 JSON 文本传递，嵌入资源和链接也不得丢失；资源列表与读取响应宿主取消并向服务端发送取消通知。
- 自暴露 MCP server(`crates/integrations/zhuye-mcp/src/protocol_ext/server_mode.rs`)默认只读、随机 token 鉴权、仅回环监听、工具白名单。
- **客户端侧 OAuth(http 传输)**:`[mcp_servers.<name>.oauth]` 支持 `token` / `token_env` / `client_credentials` / `refresh_token` / `authorization_code`(PKCE S256 + `127.0.0.1:0` 临时回环回调 + `zhuye-secrets` 加密缓存与刷新回写);token 端点缺省时按受保护资源元数据(RFC 9728)与授权服务器元数据(RFC 8414)发现。服务端要求授权而无可用凭据时,启动失败并上报 `McpError::AuthRequired`(含可执行提示),**不**含糊报「握手失败」。
- **工具列表动态刷新与运行时同步**:服务端发 `notifications/tools/list_changed` → 重新 `tools/list` → 新工具注册、下线工具反注册(注册表是 LLM 可见面的唯一真相)。刷新与启动注册的先后不可预知,故以**版本化快照 + 注册表现状求差集**收口。接入 `McpConnectionManager::with_runtime_sync` 后，由内部 `Weak` 后台 actor + `sync_lock` 串行同步 `ToolRegistry` 并直接经 `host_event_tx` 透传宿主生命周期事件。
- **Elicitation(server→client `elicitation/create`)**:`HostClientHandler` 把请求转成 `McpLifecycleEvent::Elicitation`,由宿主经 `Op::McpElicitationResponse` 裁决;`form` 形态按服务端 schema 逐字段还原,字段名不得改写;`link` 形态只带 URL。客户端**不声明 sampling 能力**(未实现),服务端不得依赖它。
- 未实现能力(Sampling)登记在 `crates/integrations/zhuye-mcp/src/lib.rs` 头部清单,新增实现要同步改那处清单。

### LSP 客户端(`zhuye-lsp`)

- 只暴露**一个**工具 `lsp`(`crates/integrations/zhuye-lsp/src/tool.rs`):`action` 决定 method,`file_path` 决定路由到哪个 server;`action_permission` 与 `is_concurrency_safe` 与只读 action 定义保持一致(Auto / 并发安全)。
- transport 仅 stdio;方法集为只读 MVP(`textDocument/definition` / `references` / `hover`);`stop_server` 超时终止时同时取消 `client.cancel` 与 `client.peer.cancel`,防止外部持有句柄时子进程驻留。
- JSON-RPC framing 严格按 `Content-Length: N\r\n\r\n` + N 字节 body(`crates/integrations/zhuye-lsp/src/transport.rs`),漏字节会直接断连。
- 配置走 `[lsp_servers.<name>]` TOML 表;env 隔离与 MCP 同口径。

### 外部集成(`zhuye-integration`)

- 模块:`notifications`(Webhook 通知)、`security_scan`(cargo audit 包装);消费方是 `zhuye-cli`(`security` 子命令 / `doctor` 探测)。
- 历史上的 stub 模块(F45 gateway / F36 issues / F41 voice / F66-68 ide_and_local / F60 security_scan_v2)零调用方已删除;需要时按「形态判断」以插件形态重新承载,不要回填 stub。
- 本 crate 不依赖任何 `zhuye-*` 内部 crate,只吃 serde / tokio;新增子能力按模块切开,不要堆进 `lib.rs`。

### 流式后端(`zhuye-stream`)

- 模块:`cron`、`autopilot`、`queue`、`workspace_sync`，以及由 `#[cfg(feature = "experimental")]` 门控的 `postgres_session` / `sse_redis`。
- `queue` 是 session 级纯持久 FIFO 队列存储(`QueueScheduler`:`claim_next_task`、`settle_durably`、`wake_handle`、`watch_turn_terminal`、`QueueDriverHandle::from_join_handle`),不再持有跨层 `GoalProbe` 轮询；事件驱动多轮推进与目标模式收敛由 `runtime` 层 `zhuye_session::start_queue_driver` 承担。`cron` / `autopilot` / `queue` 的类型由 `zhuye` 门面再导出(`crates/runtime/zhuye/src/lib.rs`)。
- 队列变更先持久化候选状态再更新内存，失败返回错误；派发前须落盘 Running，终态落盘失败时重试并阻止后续派发。`enqueue`、`enqueue_goal`、`clear`、`set_running` 和结清方法均返回 `Result`。
- 依赖 `zhuye-protocol` / `zhuye-config` / `zhuye-fs`;持久化路径沿用 `zhuye-config` 的运行时目录约定。

### Computer Use(`zhuye-computer-use`)

- 工具面:`computer_screenshot` / `computer_click` / `computer_type` / `computer_key` / `computer_scroll`。
- 平台重依赖(xcap 截屏 + enigo 输入)走 `real` feature 且默认关闭;关闭时统一返回 `MediaError::Unavailable`,**不 panic**(`crates/integrations/zhuye-computer-use/src/backend.rs`、`crates/integrations/zhuye-computer-use/src/types.rs`)。
- 权限下限为 `Prompt`(宿主审批),不得降级为静默放行。
- `crates/integrations/zhuye-computer-use/src/a11y.rs` 负责 a11y 树寻址、快照绑定与动作后验(`ElementDisappears` 须先存在于 `before`、`ValueBecomes` 校验 `(role, name)` 身份连续性、`diff_snapshots` 按角色名多重集比对);改动作语义要同步改这里的绑定与校验。

### 浏览器控制(`zhuye-browser`)

- 定位:**纯接口与外部扩展接入层** —— 不捆绑第三方页面实现。对外提供两层接入面：
  1. Rust 接口（`src/backend.rs`）：`BrowserBackend` trait、`BrowserCapability`、`BrowserStatus` 与默认降级实现 `UnavailableBrowserBackend`；
  2. MCP stdio 接口 shim（`src/shim.rs` + `src/bin/zhuye-browser-server.rs`）：供 `plugins/browser` 接入桌面端（`ZhuYe-Desktop`）CEF 扩展、自研兼容 MCP 后端或外部 PATH 安装的 `agent-browser`。
- 三步接入流程不得拆散（`src/shim.rs` + `src/bin/zhuye-browser-server.rs`）：
  ① 确保本机浏览器（attach `$ZHUYE_HOME/browser-profile/DevToolsActivePort` 残留实例 → 死端口则启动新实例，隔离 profile + 仅回环）；② 定位外部后端（`ZHUYE_BROWSER_MCP_BIN` → `ZHUYE_AGENT_BROWSER` → 同目录可执行文件 → `PATH`）；③ spawn 外部 MCP 并做 stdio 双向行代理。
- **attach 端点与 session 必须走 env**（`AGENT_BROWSER_CDP` / `AGENT_BROWSER_SESSION`），不得搬上 argv；session 用 `zhuye-p<pid>-t<secs>` 独立命名，防残留 daemon 把已回收旧实例发给新会话。
- **不下载浏览器**：本 crate 与脚本均不得引入浏览器发行版下载路径。
- 外部后端缺失 / 浏览器不可用时降级应答（静态 `tools/list` + `isError` 可操作接入指引，含桌面端 CEF 扩展、`ZHUYE_BROWSER_MCP_BIN` / `ZHUYE_AGENT_BROWSER` 与 PATH 路径），**不 panic**。
- `DevToolsActivePort` 是与桌面端（`ZhuYe-Desktop` CEF / `browser_backend`）跨仓共享的发现契约；attach 到桌面端拉起的实例时 shim 持空壳句柄，Drop 不回收。
- 权限下限为 `Prompt`（宿主审批），不得降级为静默放行。F39 快照绑定模型仅服务 `zhuye-computer-use` 的 OS 通道。

### 常驻 shell(`zhuye-shell`)

- 与内置 `bash` 工具的分工:bash 是一次性命令,本 crate 是可交互长驻会话(启动 → 增量读 → 写 stdin → kill)。
- 四条正确性细节不得回退:有界分块读取并容错解码(非 UTF-8 不能让 reader 提前退出而堵死管道,跨块 UTF-8 须保留);锁不跨 await(等待退出用 `try_wait` 轮询);输出序号在拿锁后分配,保证 stdout / stderr / exit 序号与写入顺序一致;Unix `pgid` 与 Windows `JobHandle` 脱离 `Option<Child>` 单独持久化,保证直接 shell 退出后 `kill` / `remove_with_status` 仍可回收遗留后台子进程树。每流最多缓存 1 MiB,丢弃未读旧内容时在下次读取中报告字节数。
- PTY(resize / raw mode)明确不做,不要顺手加。

### git 工作流(`zhuye-git-tools`)

- 派发逻辑放 lib(可单测);`crates/integrations/zhuye-git-tools/src/bin/zhuye-git-tools-server.rs` 只做 stdio I/O,`crates/integrations/zhuye-git-tools/src/bin/zhuye-cp-hook.rs` 是 Stop hook 入口(永远退出 0,失败只写 stderr,不拦截 turn)。
- 自动 checkpoint 只使用 Stop 事件显式提供的工作区；没有工作区时跳过，不使用进程当前目录。
- 工具清单与 schema 由 `tools_json()` 统一产出;新增工具只改这一处。
- 协议版本同样用常量 `PROTOCOL_VERSION` 声明。

### KMS 知识库(`zhuye-kms`)

- 本地 Markdown 知识库 wiki:grep 检索(`search`)+ dream 固化(`dream`);数据落 `~/.zhuye/kms/`。
- 交付形态是独立二进制 `zhuye-kms-server`(MCP stdio),由 `plugins/kms` 挂载;不进 SDK facade(与其他 plugins/* 能力本体同款)。
- 自 abilities 层归位而来(2026-11):crate 定位与 computer-use / shell / git-tools 一致 —— integrations 层的能力本体 crate。

### 端侧记忆沉淀与整理(`zhuye-memory-distill`)

- 专职写侧沉淀(`TurnSettled` 后台入队 + rollout 读取 + GBNF 约束抽取 + 写时关键词富化)与两阶段语义整理(`zhuye-bm25` 预聚簇 + 350M 合并/冲突裁决),读侧仍走既有 BM25 / FTS5,零新增在线延迟。
- 重依赖 `llama-cpp-2` 由 `local-llm` feature 门控(默认关闭),`zhuye-memory-distill-server` + `zhuye-memory-distill-hook` 由 `plugins/memory-distill` 独立打包发版,CLI 与桌面端共用,不进 SDK facade。

### 代码索引检索(`zhuye-code-search`)

- 作为独立插件 `plugins/code-search` 的能力本体，提供轻量级 MCP stdio shim `zhuye-code-search-server`，不引入重型索引内核编译依赖，不进 SDK facade。
- 支持三种运行态：`Remote`（调用远程 `coidx-http-server` REST API，全平台可用）、`Local`（自动创建 `$ZHUYE_HOME/code-search/index` 并双向代理本机 `coidx-mcp-server`，同时自动注入 `annotations.readOnlyHint`、隐藏无 `gitserver` 的 `file_log`/`diff`、括号包裹默认 `repo`/`branch` 过滤）与 `Degraded`（返回标准 `isError: true` + 可操作修复指引，不阻断宿主启动）。
- 显式 `mode = "remote"` 缺 `base_url` 或显式 `bin_dir` 找不到二进制时必须报对应错误进降级态，不得静默切换或回退路径；URL 禁止内嵌 `user:pass@` 明文凭据，`admin_token` 仅向 `/api/admin/*` 携带并在日志与报错文本中脱敏。

## 层内依赖约定

- 本层 crate 原则上**互不依赖**:要组合能力由上层(runtime)接线,不要在层内互相 import。已知例外(复用安全基线,不引入业务耦合):`zhuye-git-tools` → `zhuye-git`(resources 层能力族)。(`zhuye-browser` → `zhuye-computer-use` 的旧例外已随 v0.2 shim 化移除 —— browser 不再做 AX 映射,`BrowserSecurity` 约束收进 shim 自身逻辑。)
- 统一向下依赖:`zhuye-protocol`(协议类型)、`zhuye-config`(配置与运行目录)、`zhuye-tools`(工具注册表),以及按需的 `zhuye-fs` / `zhuye-git` / `zhuye-rollout`。
- 依赖只允许从上往下流;本层不得依赖 `runtime` 层的任何 crate(含 `zhuye` 门面与 `zhuye-cli`)。
- `orchestration` 与本层互不依赖,只共同依赖 `abilities` / `resources` / `protocol`。

## 跨层边界

- wire 变体只在 `crates/protocol/zhuye-protocol` 定义;本层不得自定义协议变体,需要新能力先在协议层加变体。
- 对外暴露的能力走 `Tool` trait 并注册进工具注册表,不要绕过注册表直接调用。
- `zhuye-computer-use` / `zhuye-browser` / `zhuye-shell` / `zhuye-git-tools` / `zhuye-kms` / `zhuye-model-routing` / `zhuye-memory-distill` / `zhuye-code-search` 是 `plugins/*` 的能力本体:按插件形态挂载,不进 SDK facade。
- `zhuye-stream` 的 `cron` / `autopilot` / `queue` 属引擎内建能力(由 `zhuye` 门面再导出),与插件形态分开处理。

## 本层通用规则

1. 子进程 env 一律 `env_clear()` 隔离,只放行 `HOME` / `PATH` + 用户显式 env;Windows 另透传运行时候选变量。改任一 transport 的 env 逻辑时与 `zhuye-lsp::transport::inject_safe_env` 同口径。
2. 新增工具名必须遵守本层既定命名(见上各小节),避免与内置工具冲突。
3. 第三方库的错误类型不外泄到本层公开 API:在 crate 内收敛为带上下文的错误变体再上抛。
4. crate 头部注释里的「已实现 / 未实现」清单是范围声明,增删能力时同步维护,不要让清单与实现漂移。
5. 改动本层能力面时,按根 `AGENTS.md` 的开发流程检查表同步能力覆盖用例与覆盖矩阵。
6. **新增外部集成默认走插件形态** —— 接入新的外部系统时,先按根 `AGENTS.md` 检查表第 1 步做形态判断:默认路径是独立二进制或 MCP server + `plugins/*` 挂载(先例见「跨层边界」一节的 computer-use / shell / git-tools);只有判断确认内置(进 SDK facade / 全用户必需)才直接新增 integrations crate。

## 深入阅读

- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) —— 六层分层、依赖方向与本层职责
- [docs/plugins/overview.md](../../docs/plugins/overview.md) —— 插件机制:本层能力本体如何挂载
- [docs/guides/cli.md](../../docs/guides/cli.md) —— CLI 子命令边界与独立二进制
- [crates/protocol/zhuye-protocol/src/op.rs](../../crates/protocol/zhuye-protocol/src/op.rs) —— wire 变体的唯一定义处
