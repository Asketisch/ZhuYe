# code-search — Persistent Code Index Search Plugin (coidx-compatible)

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

Persistent trigram + Tree-sitter code search plugin for ZhuYe (compatible with `coidx` HTTP and MCP servers), complementing the built-in `grep` / `glob` / `ast` tools for large monorepos, multi-repo search, and cross-branch navigation:

- **Remote mode**: connects directly to a remote or containerized `coidx-http-server` (cross-platform: macOS / Linux / Windows).
- **Local mode**: manages a local `coidx-mcp-server` subprocess (auto-creates `index_dir`, injects `readOnlyHint` for concurrent tool execution, hides unsupported `file_log`/`diff` tools).
- **Degraded mode**: starts cleanly when unconfigured and reports actionable setup guidance instead of failing host startup.

## Build & Install

```bash
# 1. Build the shim binary into plugins/code-search/bin/<triple>/
./scripts/plugins/build_code_search_plugin.sh

# Optional: bundle prebuilt local coidx-mcp-server / coidx-build-index binaries for Local mode
./scripts/plugins/build_code_search_plugin.sh --coidx-bin-dir /Users/admin/Code/coidx/target/release

# 2. Install and enable (install copies files into plugin cache; reinstall after rebuilds)
zhuye plugin install plugins/code-search --scope user
zhuye plugin enable code-search@inline
```

## Configuration (`~/.zhuye/config.toml`)

### Option 1: Remote `coidx-http-server` (Recommended, Cross-platform)

```toml
[plugins.config.code-search]
mode = "remote"                        # auto (default) / remote / local
base_url = "http://127.0.0.1:43210"
default_repo = "group/repo"            # optional default repository filter
default_branch = "main"                # optional default branch filter
# admin_token = "..."                  # optional: only needed by code_list_branches
timeout_secs = 30
```

Environment variable fallbacks: `ZHUYE_COIDX_URL` (or `COIDX_BASE_URL`), `COIDX_ADMIN_TOKEN`, `COIDX_REPO`.

### Option 2: Local Offline Index (macOS / Linux)

```toml
[plugins.config.code-search]
mode = "local"
# index_dir defaults to $ZHUYE_HOME/code-search/index
# bin_dir probes ZHUYE_COIDX_BIN_DIR -> bundled bin/<triple>/ -> PATH
default_repo = "my-repo"
```

## Exposed MCP Tools

Namespaced as `mcp__plugin:code-search@inline:code-search__<tool>`:

| Tool | Description | Read-only | Availability |
|---|---|---|---|
| `code_search` | Trigram boolean/regex/filter search with paging | Yes | Remote / Local |
| `code_symbol_search` | Tree-sitter symbol definition search (`sym:`) | Yes | Remote / Local |
| `code_read_file` | Line-range or byte-bounded file reader | Yes | Remote / Local |
| `code_list_files` | Directory / file listing (`depth=1` supported) | Yes | Remote / Local |
| `code_list_repos` | List indexed repositories | Yes | Remote / Local |
| `code_list_branches` | List tracked branches and indexed status | Yes | Remote (token) / Local |
| `code_status` | Show mode, health, shard/doc stats, effective config | Yes | All modes |
| `code_index_repo` | Index or refresh a local directory | No | Local |

## Optional Auto-Approve Rule for Read-Only Searches (`~/.zhuye/permissions.toml`)

```toml
[[rule]]
tool = "mcp__plugin:code-search@inline:code-search__code_index_repo"
action = "ask"

[[rule]]
tool_glob = "mcp__plugin:code-search@inline:code-search__code_*"
action = "allow"
```
