# kms —— the local knowledge base plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

Multi-wiki Markdown knowledge management:
`~/.zhuye/kms/<wiki>/{index.md,pages/*.md}`. On unix, directory
operations use `openat` semantics (rustix) to prevent TOCTOU /
directory-substitution attacks.

## Install (CLI & desktop)

### Option A: Download standalone plugin release archive (recommended)

Download the `.tar.gz` matching your OS/architecture from GitHub Releases (published as a standalone asset alongside `v*` and `plugin-kms-v*` tags across 6 targets, plus `.zip` on Windows) and install directly from the archive:

<!-- BEGIN:PLUGIN_DOWNLOADS_EN -->
| OS | Architecture | Format | Download (`v0.1.0`) |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_EN -->

```bash
zhuye plugin install ./zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable kms@inline
```

### Option B: Build from source

```bash
./scripts/plugins/build_kms_plugin.sh                       # build binary into plugins/kms/bin/<triple>/
zhuye plugin install plugins/kms --scope user       # copy into the plugin cache
zhuye plugin enable kms@inline                      # write config.toml#plugins.enabled_plugins
```

Optional flags: `--fast`, `--target <triple>`, `--package` (write per-platform archive to `dist/`).

## MCP tools (full name `mcp__plugin:kms@inline:kms__<tool>`)

| Tool | Description |
|---|---|
| `kms_list_wikis` | list all knowledge bases |
| `kms_list_pages` | list all pages of a base |
| `kms_get_page` | read a page's full text |
| `kms_search` | substring search across bases |
| `kms_create_wiki` | create a base |
| `kms_save_page` | create / overwrite a page (`create_only` optional) |
| `kms_delete_wiki` | delete a base |
| `kms_dream` | insight consolidation (the `dream-insights` base) |

## slash command

`/kms <query>` or `/kms save <wiki> <page> <key points>` —— see
`commands/kms.md`.
