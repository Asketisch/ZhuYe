# shell —— the resident shell session plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

Complements the built-in `bash` (one-shot): launch a process in the
background → read output incrementally → write to stdin → kill. Good
for REPL / dev servers / watch / long tasks that need to be stopped
mid-way. PTY (resize / raw mode) is not done (a shared gap with the
desktop client).

## Install (CLI & desktop)

### Option A: Download standalone plugin release archive (recommended)

Download the `.tar.gz` matching your OS/architecture from GitHub Releases (published as a standalone asset alongside `v*` and `plugin-shell-v*` tags across 6 targets, plus `.zip` on Windows) and install directly from the archive:

<!-- BEGIN:PLUGIN_DOWNLOADS_EN -->
| OS | Architecture | Format | Download (`v0.1.0`) |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_EN -->

```bash
zhuye plugin install ./zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable shell@inline
```

On Windows, `shell_run` uses `sh -c` if `sh` is on `PATH`, or falls back to `%ComSpec% /D /S /C` (`cmd.exe`).

### Option B: Build from source

```bash
./scripts/plugins/build_shell_plugin.sh                     # build binary into plugins/shell/bin/<triple>/
zhuye plugin install plugins/shell --scope user
zhuye plugin enable shell@inline
```

Optional flags: `--fast`, `--target <triple>`, `--package`.

## Isolation

The session process has its env cleared, then only HOME / PATH are
injected — the host's API keys and other credentials are not passed to
the subprocess. cwd is specified by the `shell_run` argument (default a
temp directory).

## MCP tools (full name `mcp__plugin:shell@inline:shell__<tool>`)

| Tool | Description |
|---|---|
| `shell_run` | start a session, returns the session_id immediately |
| `shell_read` | incremental output since the last call + exit status |
| `shell_write` | write to stdin |
| `shell_close_stdin` | send EOF |
| `shell_kill` | terminate (SIGKILL) and remove; on Unix also terminates the child processes in the same process group |
| `shell_list` | list active sessions |

Each stream retains up to 1 MiB of unread output. If older unread output is discarded, the next `shell_read` reports the discarded byte count for that stream.

## slash command

`/shell <command>` —— see `commands/shell.md`.
