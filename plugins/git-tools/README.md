# git-tools —— git 工作流插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

复用框架 `git` 能力族(分支/PR 探测 + tag 化 checkpoint)。

## 安装（CLI 与桌面端通用）

### 方式 A：下载独立插件发布包（推荐）

从 GitHub Releases（随主版本 `v*` 与插件独立版本 `plugin-git-tools-v*` 作为独立附件发布）按平台下载对应 `.tar.gz`（支持 6 目标，Windows 亦提供 `.zip`），**可直接用归档直装**：

<!-- BEGIN:PLUGIN_DOWNLOADS_ZH -->
| 平台 | 架构 | 格式 | 下载链接（当前版本 `v0.1.0`） |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_ZH -->

```bash
zhuye plugin install ./zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable git-tools@inline
```

### 方式 B：从源码自行构建

```bash
./scripts/plugins/build_git_tools_plugin.sh                 # 构建二进制到 plugins/git-tools/bin/<triple>/
zhuye plugin install plugins/git-tools --scope user
zhuye plugin enable git-tools@inline
```

可选参数：`--fast`、`--target <triple>`、`--package`。

## MCP 工具(全名 `mcp__plugin:git-tools@inline:git__<tool>`)

| 工具 | 说明 |
|---|---|
| `git_branch_summary` | 分支 + 与默认分支的 diff 统计 + 打开的 PR(gh;尽力而为) |
| `git_checkpoint_create` | 打 tag 快照(可 rewind;无改动返回 no-changes) |

## Stop 自动 checkpoint(可选)

`hooks/hooks.json` 挂了 Stop hook(`zhuye-cp-hook`):每轮 turn 结束自动
打快照。hook **永远退出 0** —— 外部 hook fail-closed(非零 = Deny),
而 Stop 的 Deny 语义是强制续跑;checkpoint 失败不能拦截 turn。不需要
自动快照时在 `zhuye plugin` 管理里去掉 hooks 能力即可。

## slash 命令

- `/git-summary [cwd]` —— 探测汇总;
- `/checkpoint [标签]` —— 显式快照。
