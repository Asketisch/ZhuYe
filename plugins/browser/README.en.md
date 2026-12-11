# browser — Controlled Browser Interface Plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

This plugin provides the **browser control interface layer** for ZhuYe. The core framework does not bundle a third-party browser automation repository:

- **Use the Desktop CEF Extension**: The companion desktop application (`ZhuYe-Desktop`) ships a precision CEF-based browser control extension.
- **Build or Connect Your Own Backend**: Implement the `BrowserBackend` trait in `crates/integrations/zhuye-browser`, or point the `zhuye-browser-server` MCP stdio shim to an external compatible browser MCP server.

## Architecture & Discovery Contract

```
Host (zhuye-mcp client, tool names mcp__plugin:browser:*)
  └─ stdio: bin/zhuye-browser-server (interface shim)
       ├─ 1. Discovery / local browser: read $ZHUYE_HOME/browser-profile/DevToolsActivePort
       │     to attach a running instance (shared cross-repo contract with desktop CEF /
       │     browser_backend: first launcher owns lifecycle), or launch local Chrome/Edge
       │     with an isolated profile
       ├─ 2. Resolve external backend: ZHUYE_BROWSER_MCP_BIN -> ZHUYE_AGENT_BROWSER ->
       │     sibling binary -> PATH
       └─ 3. Proxy stdio line-by-line with AGENT_BROWSER_CDP / AGENT_BROWSER_SESSION
             env vars, or return structured isError setup guidance if unconfigured
```

- **Shared discovery contract**: `$ZHUYE_HOME/browser-profile/DevToolsActivePort` (line 1: port, line 2: browser ws path) is shared between `ZhuYe-Desktop` and this plugin. Override browser discovery via `ZHUYE_BROWSER_EXECUTABLE`.
- **Rust interface**: Library integrators can implement `zhuye_browser::BrowserBackend` directly (`BrowserCapability`, `BrowserStatus`, `UnavailableBrowserBackend`).

## Build & Install (Interface Shim)

```bash
./scripts/build_browser_plugin.sh
zhuye plugin install plugins/browser --scope user
zhuye plugin enable browser@inline
```

To attach a browser automation backend, choose one of:

1. Use the built-in CEF browser extension in `ZhuYe-Desktop`;
2. Set `ZHUYE_BROWSER_MCP_BIN=<path-to-compatible-mcp-server>` (backward compatible with `ZHUYE_AGENT_BROWSER`);
3. Install an external compatible backend (such as `agent-browser`) on `PATH` or alongside `zhuye-browser-server` in `bin/`.

## Security Boundaries

- **Loopback only + isolated profile**: Local browser launches use `$ZHUYE_HOME/browser-profile` (`--remote-debugging-address=127.0.0.1 --disable-extensions`) and never touch the user's primary profile.
- **Permission floor**: MCP tools enforce `Prompt` permission level so every browser call goes through host approval.
- **Graceful degradation**: When no external backend or local browser is available, the shim responds to MCP requests with `isError: true` and actionable instructions instead of panicking.
