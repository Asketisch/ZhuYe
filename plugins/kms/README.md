# kms —— 本地知识库插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

多 wiki Markdown 知识管理:`~/.zhuye/kms/<wiki>/{index.md,pages/*.md}`。
unix 下目录操作走 `openat` 语义(rustix),防 TOCTOU / 目录替换攻击。

## 安装（CLI 与桌面端通用）

### 方式 A：下载独立插件发布包（推荐）

从 GitHub Releases（随主版本 `v*` 与插件独立版本 `plugin-kms-v*` 作为独立附件发布）按平台下载对应 `.tar.gz`（支持 6 目标，Windows 亦提供 `.zip`），**可直接用归档直装**：

<!-- BEGIN:PLUGIN_DOWNLOADS_ZH -->
| 平台 | 架构 | 格式 | 下载链接（当前版本 `v0.1.0`） |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_ZH -->

```bash
zhuye plugin install ./zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable kms@inline
```

### 方式 B：从源码自行构建

```bash
./scripts/plugins/build_kms_plugin.sh                       # 构建二进制到 plugins/kms/bin/<triple>/
zhuye plugin install plugins/kms --scope user       # 复制进插件 cache
zhuye plugin enable kms@inline                      # 写 config.toml#plugins.enabled_plugins
```

可选参数：`--fast`（快速编译）、`--target <triple>`（交叉/指定目标）、`--package`（生成单平台包到 `dist/`）。

## MCP 工具(全名 `mcp__plugin:kms@inline:kms__<tool>`)

| 工具 | 说明 |
|---|---|
| `kms_list_wikis` | 列全部知识库 |
| `kms_list_pages` | 列某库全部页面 |
| `kms_get_page` | 读页面全文 |
| `kms_search` | 跨库子串检索 |
| `kms_create_wiki` | 建库 |
| `kms_save_page` | 建 / 覆盖页面(`create_only` 可选) |
| `kms_delete_wiki` | 删库 |
| `kms_dream` | 洞见固化(`dream-insights` 库) |

## slash 命令

`/kms <查询>` 或 `/kms save <wiki> <page> <要点>` —— 见 `commands/kms.md`。
