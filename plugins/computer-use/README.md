# computer-use —— 屏幕与输入插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

xcap(截屏)+ enigo(鼠标键盘)。MCP 工具天然 `Prompt` 权限下限,
每次调用弹宿主审批。

## 安装（CLI 与桌面端通用）

### 方式 A：下载独立插件发布包（推荐）

从 GitHub Releases（随主版本 `v*` 与插件独立版本 `plugin-computer-use-v*` 作为独立附件发布，默认启用 `real` feature：`xcap` + `enigo`）按平台下载对应 `.tar.gz`（支持 6 目标，Windows 亦提供 `.zip`），**可直接用归档直装**：

<!-- BEGIN:PLUGIN_DOWNLOADS_ZH -->
| 平台 | 架构 | 格式 | 下载链接（当前版本 `v0.1.0`） |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_ZH -->

```bash
zhuye plugin install ./zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable computer-use@inline
```

### 方式 B：从源码自行构建

```bash
./scripts/plugins/build_computer_use_plugin.sh             # 默认 --features real，落盘 plugins/computer-use/bin/<triple>/
zhuye plugin install plugins/computer-use --scope user
zhuye plugin enable computer-use@inline
```

可选参数：`--fast`、`--target <triple>`、`--package`。

## 权限与系统依赖

- **macOS**：系统设置 → 隐私与安全 → **屏幕录制**（截图）+ **辅助功能**（键鼠）。
- **Linux**：从源码编译 `real` feature 需开发包（`pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev libpipewire-0.3-dev libwayland-dev libegl-dev`）；预编发布包运行时需桌面会话及对应共享库（X11 / Wayland / PipeWire / D-Bus）。
- **优雅降级**：未授权 / 无图形界面的 headless 环境 / 未开 `real` feature 构建时，工具统一返回 `Unavailable`（`isError` 结构化错误，不 panic / 不崩溃）。

## MCP 工具(全名 `mcp__plugin:computer-use@inline:computer__<tool>`)

| 工具 | 说明 |
|---|---|
| `computer_screenshot` | 截主屏并返回 PNG 图片 |
| `computer_click` | 绝对坐标点击(button 可选) |
| `computer_type` | 键入文本 |
| `computer_key` | 组合键(`ctrl+c`) |
| `computer_scroll` | 滚轮(dx/dy) |

## slash 命令

`/computer <动作描述>` —— 见 `commands/computer.md`。
