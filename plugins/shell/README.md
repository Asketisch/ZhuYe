# shell —— 常驻 shell 会话插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

与内置 `bash`(一次性)互补:后台启动进程 → 增量读输出 → 写 stdin →
kill。适合 REPL / dev server / watch / 需要中途停止的长任务。PTY
(resize / raw mode)不做(与桌面端共同的缺口)。

## 安装（CLI 与桌面端通用）

### 方式 A：下载独立插件发布包（推荐）

从 GitHub Releases（随主版本 `v*` 与插件独立版本 `plugin-shell-v*` 作为独立附件发布）按平台下载对应 `.tar.gz`（支持 6 目标，Windows 亦提供 `.zip`），**可直接用归档直装**：

<!-- BEGIN:PLUGIN_DOWNLOADS_ZH -->
| 平台 | 架构 | 格式 | 下载链接（当前版本 `v0.1.0`） |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_ZH -->

```bash
zhuye plugin install ./zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable shell@inline
```

Windows 下若 `PATH` 中有 `sh` 则走 `sh -c`，否则自动回退 `%ComSpec% /D /S /C`。

### 方式 B：从源码自行构建

```bash
./scripts/plugins/build_shell_plugin.sh                     # 构建二进制到 plugins/shell/bin/<triple>/
zhuye plugin install plugins/shell --scope user
zhuye plugin enable shell@inline
```

可选参数：`--fast`、`--target <triple>`、`--package`。

## 隔离

会话进程 `env_clear` 后只注入 HOME / PATH —— 宿主的 API key 等凭据
不传给子进程。cwd 由 `shell_run` 参数指定(默认临时目录)。

## MCP 工具(全名 `mcp__plugin:shell@inline:shell__<tool>`)

| 工具 | 说明 |
|---|---|
| `shell_run` | 启动会话,立即返回 session_id |
| `shell_read` | 自上次调用的增量输出 + 退出状态 |
| `shell_write` | 写 stdin |
| `shell_close_stdin` | 发 EOF |
| `shell_kill` | 终止(SIGKILL)并移除;Unix 上同时终止同一进程组的子进程 |
| `shell_list` | 列活跃会话 |

stdout 和 stderr 各保留最多 1 MiB 未读输出。输出过快时丢弃较早的未读内容，下一次 `shell_read` 会报告各流丢弃的字节数。

## slash 命令

`/shell <命令>` —— 见 `commands/shell.md`。
