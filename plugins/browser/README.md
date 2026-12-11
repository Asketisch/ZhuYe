# browser —— 浏览器控制接口插件（接口与发现契约）

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

本插件为烛夜提供**浏览器控制接口层**，主仓不再捆绑第三方浏览器实现：

- **直接使用桌面端扩展**：桌面端应用（`ZhuYe-Desktop`）已基于 **CEF** 实现精准的浏览器控制扩展，可直接在桌面端使用；
- **自定义或外部后端接入**：开发者可基于 `crates/integrations/zhuye-browser` 中的 `BrowserBackend` trait 自行扩展，或通过 `zhuye-browser-server`（MCP stdio shim）接入外部兼容浏览器 MCP 服务。

## 架构与发现契约

```
宿主 (zhuye-mcp 客户端, 工具名 mcp__plugin:browser:*)
  └─ stdio: bin/zhuye-browser-server (接口 shim)
       ├─ ① 发现 / 确保实例: 读 $ZHUYE_HOME/browser-profile/DevToolsActivePort
       │    attach 已运行实例（与桌面端 CEF / browser_backend 共享契约：谁先启动谁持有）；
       │    无实例时按需探测本机 Chrome/Edge/Chromium 并以隔离 profile 启动
       ├─ ② 定位外部兼容后端: ZHUYE_BROWSER_MCP_BIN → ZHUYE_AGENT_BROWSER →
       │    同目录可执行文件 → PATH
       └─ ③ 若已接入外部后端：spawn 并将 AGENT_BROWSER_CDP / AGENT_BROWSER_SESSION
            注入 env 后做 stdio 行代理；若未接入后端：返回结构化 isError 接入指引
```

- **发现契约**：`$ZHUYE_HOME/browser-profile/DevToolsActivePort`（首行端口、次行 browser ws 路径）是桌面端与本接口插件共享的发现契约，可用 `ZHUYE_BROWSER_EXECUTABLE` 覆盖浏览器路径。
- **Rust 接口**：库集成方可直接依赖 `zhuye-browser` 中的 `BrowserBackend` trait、`BrowserCapability`、`BrowserStatus` 与 `UnavailableBrowserBackend`。

## 构建与安装（接口 shim）

```bash
./scripts/build_browser_plugin.sh
zhuye plugin install plugins/browser --scope user
zhuye plugin enable browser@inline
```

接入外部兼容 MCP 后端的任一方式：

1. 直接使用桌面端应用（`ZhuYe-Desktop`）提供的 CEF 浏览器控制扩展；
2. 设置 `ZHUYE_BROWSER_MCP_BIN=<外部兼容浏览器 MCP server 路径>`（向后兼容 `ZHUYE_AGENT_BROWSER`）；
3. 将外部兼容后端（如自行安装的 `agent-browser`）置于 `PATH` 或插件 `bin/` 目录。

## 安全边界

- **仅回环 + 隔离 profile**：拉起本地浏览器时使用 `$ZHUYE_HOME/browser-profile`（`--remote-debugging-address=127.0.0.1 --disable-extensions`），不触碰用户主 profile。
- **权限下限**：MCP 工具天然为 `Prompt` 级，调用前走宿主审批，不静默放行。
- **降级不 panic**：未接入外部后端或本机浏览器不可用时，shim 自答 MCP，工具调用返回 `isError` 与清晰接入指引。
