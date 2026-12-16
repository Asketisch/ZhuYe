# git-tools —— the git workflow plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

Reuses the framework's `git` capability family (branch / PR
probing + tag-ified checkpoints).

## Install (CLI & desktop)

### Option A: Download standalone plugin release archive (recommended)

Download the `.tar.gz` matching your OS/architecture from GitHub Releases (published as a standalone asset alongside `v*` and `plugin-git-tools-v*` tags across 6 targets, plus `.zip` on Windows) and install directly from the archive:

<!-- BEGIN:PLUGIN_DOWNLOADS_EN -->
| OS | Architecture | Format | Download (`v0.1.0`) |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) |
| Windows | `arm64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_EN -->

```bash
zhuye plugin install ./zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable git-tools@inline
```

### Option B: Build from source

```bash
./scripts/plugins/build_git_tools_plugin.sh                 # build binaries into plugins/git-tools/bin/<triple>/
zhuye plugin install plugins/git-tools --scope user
zhuye plugin enable git-tools@inline
```

Optional flags: `--fast`, `--target <triple>`, `--package`.

## MCP tools (full name `mcp__plugin:git-tools@inline:git__<tool>`)

| Tool | Description |
|---|---|
| `git_branch_summary` | branches + diff stats against the default branch + open PRs (gh; best-effort) |
| `git_checkpoint_create` | take a tag snapshot (rewindable; returns no-changes when there is nothing to commit) |

## Stop auto-checkpoint (optional)

`hooks/hooks.json` mounts a Stop hook (`zhuye-cp-hook`): automatically
takes a snapshot at the end of every turn. The hook **always exits 0** —
external hooks are fail-closed (non-zero = Deny), and a Stop Deny means
forcing the turn to continue; a checkpoint failure must not block the
turn. To skip the auto snapshots, simply drop the hooks capability in
`zhuye plugin` management.

## slash commands

- `/git-summary [cwd]` —— probing summary;
- `/checkpoint [label]` —— explicit snapshot.
