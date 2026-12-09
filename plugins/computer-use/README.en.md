# computer-use —— the screen and input plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

xcap (screenshot) + enigo (mouse and keyboard). MCP tools carry the
`Prompt` permission floor by nature; every call pops the host
approval.

## Install (CLI & desktop)

### Option A: Download standalone plugin release archive (recommended)

Download the `.tar.gz` matching your OS/architecture from GitHub Releases (published as a standalone asset with `--features real` enabled alongside `v*` and `plugin-computer-use-v*` tags across 5 targets, plus `.zip` on Windows and `-universal.tar.gz` for multi-host shared `~/.zhuye`) and install directly:

```bash
zhuye plugin install ./zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable computer-use@inline
```

### Option B: Build from source

```bash
./scripts/build_computer_use_plugin.sh             # enables --features real, writes plugins/computer-use/bin/<triple>/
zhuye plugin install plugins/computer-use --scope user
zhuye plugin enable computer-use@inline
```

Optional flags: `--fast`, `--target <triple>`, `--package`, `--package-universal`.

## Permissions & system dependencies

- **macOS**: System Settings → Privacy & Security → **Screen Recording** (screenshot) + **Accessibility** (keyboard and mouse).
- **Linux**: Building `--features real` from source requires `pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev libpipewire-0.3-dev libwayland-dev libegl-dev`; running the prebuilt binary requires a desktop session and matching runtime shared libraries (X11 / Wayland / PipeWire / D-Bus).
- **Graceful fallback**: Not authorized / headless environments without a display / builds without `--features real` uniformly return `Unavailable` (an `isError` message, no panic or crash).

## MCP tools (full name `mcp__plugin:computer-use@inline:computer__<tool>`)

| Tool | Description |
|---|---|
| `computer_screenshot` | screenshot of the main display, returns a PNG image |
| `computer_click` | click at absolute coordinates (button optional) |
| `computer_type` | type text |
| `computer_key` | key combination (`ctrl+c`) |
| `computer_scroll` | scroll wheel (dx/dy) |

## slash command

`/computer <action description>` —— see `commands/computer.md`.
