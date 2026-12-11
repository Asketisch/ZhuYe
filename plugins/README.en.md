# plugins/ —— the unified ZhuYe plugin directory

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

All plugins bundled in the repo live here, for easier management,
review, and distribution. Each subdirectory is a complete plugin
(entry point: the `plugin.toml` manifest) and can be installed
directly:

```bash
# Install from the repo path (user scope, into ~/.zhuye/plugins/cache/)
zhuye plugin install plugins/<directory-name> --scope user

# Enable (written into [plugins].enabled_plugins in ~/.zhuye/config.toml;
# note that the <name> part of the id comes from the manifest's name, not the directory name)
zhuye plugin enable <manifest-name>@inline
```

For plugin authoring (manifest format, the six capability types, `${PLUGIN_ROOT}` expansion, WASM/WIT contracts) see
[`docs/plugins/dev-guide.en.md`](../docs/plugins/dev-guide.en.md); for user-oriented content like
install / enable / marketplace / troubleshooting see
[`docs/plugins/overview.en.md`](../docs/plugins/overview.en.md).

## Supported Platforms & Architectures (Prebuilt Plugins)

| OS | CPU Architecture | Target Triple | Archive Formats | Coverage & Notes |
|---|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.tar.gz` | All 5 prebuilt plugins (`memory-distill` includes Metal) |
| macOS | Intel (`x86_64`) | `x86_64-apple-darwin` | `.tar.gz` | All 5 prebuilt plugins (`memory-distill` CPU-only) |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz` | All 5 (`ubuntu-22.04` glibc ≥ 2.35; `computer-use` uses `ubuntu-24.04`, glibc ≥ 2.39) |
| Linux | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz` | All 5 (`ubuntu-24.04-arm`, glibc ≥ 2.39) |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.tar.gz` / `.zip` | All 5 prebuilt plugins |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.tar.gz` / `.zip` | `kms` / `shell` / `git-tools` / `computer-use` (`memory-distill` is in Phase 2 validation; build from source if needed) |

## Existing plugins

<!-- BEGIN:PLUGIN_CATALOG_EN -->
The repository contains **16** plugin directories, grouped by distribution and runtime model:

### 1. Prebuilt Standalone Plugins (GitHub Release)

| Plugin Dir (id) | Source Crate | Version | macOS | Linux | Windows | Standalone | Purpose |
|---|---|---|---|---|---|---|---|
| [`kms/`](kms/) (`kms@inline`) | [`crates/integrations/zhuye-kms`](../crates/integrations/zhuye-kms) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | [Standalone](https://github.com/Asketisch/ZhuYe/releases?q=plugin-kms-v) | Local Markdown knowledge base: multi-wiki pagination + grep search + insight consolidation (dream) (standalone 6-target plugin archives or build from source) |
| [`shell/`](shell/) (`shell@inline`) | [`crates/integrations/zhuye-shell`](../crates/integrations/zhuye-shell) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | [Standalone](https://github.com/Asketisch/ZhuYe/releases?q=plugin-shell-v) | Resident shell session pool: launch background processes, read output incrementally, write stdin, kill — good for REPL / dev servers (standalone 6-target plugin archives or build from source) |
| [`git-tools/`](git-tools/) (`git-tools@inline`) | [`crates/integrations/zhuye-git-tools`](../crates/integrations/zhuye-git-tools) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | [Standalone](https://github.com/Asketisch/ZhuYe/releases?q=plugin-git-tools-v) | git workflow: branch / PR / diff probing + checkpoint snapshots + Stop auto-checkpoint (standalone 6-target plugin archives or build from source) |
| [`computer-use/`](computer-use/) (`computer-use@inline`) | [`crates/integrations/zhuye-computer-use`](../crates/integrations/zhuye-computer-use) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | [Standalone](https://github.com/Asketisch/ZhuYe/releases?q=plugin-computer-use-v) | Screen / mouse / keyboard control (`--features real`: xcap + enigo; standalone 6-target plugin archives or build from source; on macOS grant Screen Recording and Accessibility permissions) |
| [`memory-distill/`](memory-distill/) (`memory-distill@inline`) | [`crates/integrations/zhuye-memory-distill`](../crates/integrations/zhuye-memory-distill) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | [Standalone](https://github.com/Asketisch/ZhuYe/releases?q=plugin-memory-distill-v) | On-device GGUF write-side memory distillation & two-stage semantic consolidation (`llama-cpp-2` optional feature, independently packaged, recommended `LFM2.5-350M-GGUF`; build or download plugin archive first) |

### 2. Local-Build & Example Plugins

| Directory | Manifest (id) | Source Crate | Build Script | Purpose |
|---|---|---|---|---|
| [`browser/`](browser/) | `browser` | [`crates/integrations/zhuye-browser`](../crates/integrations/zhuye-browser) | [`build_browser_plugin.sh`](../scripts/build_browser_plugin.sh) | Controlled browser interface: `BrowserBackend` trait, cross-repo `DevToolsActivePort` discovery contract, and external MCP proxy shim (actual page control is provided by desktop CEF extension or user backend; build the shim binary first) |
| [`code-search/`](code-search/) | `code-search` | [`crates/integrations/zhuye-code-search`](../crates/integrations/zhuye-code-search) | [`build_code_search_plugin.sh`](../scripts/build_code_search_plugin.sh) | Persistent code index search enhancement (coidx-compatible): Remote HTTP + Local stdio dual-mode trigram/Tree-sitter symbol, multi-repo, and multi-branch search (build the shim binary first) |
| [`plugin-demo/`](plugin-demo/) | `demo` | [`plugins/plugin-demo/wasm`](../plugins/plugin-demo/wasm) | [`build_plugin_demo_wasm.sh`](../scripts/build_plugin_demo_wasm.sh) | Full-capability demo: one minimal runnable sample for each of the six capability types (directory `plugin-demo`, manifest `demo`) |

### 3. Gated & In-Process Runtime Plugins

| Directory | Manifest (id) | Source Crate | Kind / Default | Purpose |
|---|---|---|---|---|
| [`web-search/`](web-search/) | `web-search` | [`crates/abilities/zhuye-tools/src/builtins/web/web_search.rs`](../crates/abilities/zhuye-tools/src/builtins/web/web_search.rs) | Gated (**on by default**) | The `web_search` tool (Brave API). **Gated, on by default**; disable removes the tool from the registry (unlike `[active].disallowed_tools`, which only hides it) |
| [`notebook/`](notebook/) | `notebook` | [`crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs`](../crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs) | Gated (**on by default**) | The `notebook_edit` tool (Jupyter cell editing). **Gated, on by default** |
| [`smart-switch/`](smart-switch/) | `smart-switch` | [`crates/abilities/zhuye-llm/src/smart_switch.rs`](../crates/abilities/zhuye-llm/src/smart_switch.rs) | Gated (**on by default**) | Smart-switch orchestrator: periodically polls balance/plan APIs for credentials declaring `check_via` (default 5 min), proactively cools down exhausted credentials, clears cooldown on top-up recovery, and emits `Routing{group_drained}` when a group drains. **Gated, on by default** |
| [`goal-queue/`](goal-queue/) | `goal-queue` | [`crates/orchestration/zhuye-goal`](../crates/orchestration/zhuye-goal) | Gated (off by default) | FIFO queue mode: enabling registers the `queue` tool and starts the queue driver (**gated, off by default**; standard self-verified goal loop lives in the default-ON `goal-mode` plugin) |
| [`verify-hooks/`](verify-hooks/) | `verify-hooks` | [`crates/abilities/zhuye-hooks/src/builtins`](../crates/abilities/zhuye-hooks/src/builtins) | Gated (off by default) | Plugin enable path for the `verification` / `test_runner` hook pair. **Gated, off by default** (dual path: equivalent to listing them in config `[hooks] enabled`) |
| [`lsp/`](lsp/) | `lsp` | [`crates/integrations/zhuye-lsp`](../crates/integrations/zhuye-lsp) | Gated (off by default) | **Coarse switch** and docs for the LSP integration: activation is always driven by `[lsp_servers]` config; disable turns it fully off. **Gated** |
| [`model-routing/`](model-routing/) | `model-routing` | [`crates/integrations/zhuye-model-routing`](../crates/integrations/zhuye-model-routing) | In-process `RuntimePlugin` (**on by default**) | Model auto-routing plugin: `TierRouter` heuristic tiering with hysteresis, `effort` mapping, `fallbacks` downgrade, quota cooldown and `models.dev` background refresh (**in-process RuntimePlugin, on by default, hot-reloadable**) |
| [`background-watch/`](background-watch/) | `background-watch` | [`crates/resources/zhuye-plugin/src/background_watch.rs`](../crates/resources/zhuye-plugin/src/background_watch.rs) | In-process `RuntimePlugin` (**on by default**) | Event-driven background process watcher: `background_wait` / `background_kill` tools, anti-polling hook, and idle completion auto-wake (**in-process RuntimePlugin, on by default, hot-reloadable**) |

> Additional built-in `RuntimePlugin`s compiled directly into the engine without `plugins/` subdirectories (`privacy-masking`, `deliverables`, `btw`, `arena`, `code-mode`, etc.) are documented in [`docs/plugins/overview.en.md`](../docs/plugins/overview.en.md).
<!-- END:PLUGIN_CATALOG_EN -->

⚠️ **The directory name and the manifest name need not be the same**:
the manifest's `name` is required and is used to form the plugin id
(the `<name>` part of `name@marketplace`). Take `plugin-demo` for
example: the directory name is `plugin-demo`, the manifest name is
`demo`, and you enable it with `zhuye plugin enable demo@inline`.

## Conventions

- **Catalog SSOT**: when adding/removing a plugin or changing source paths, update [`catalog.toml`](catalog.toml) and run `python3 scripts/sync_plugin_tables.py` to refresh bilingual tables (checked in CI via `--check`).
- Binary plugins place executables under `bin/<triple>/` (with flat
  `bin/` fallback; `.mcp.json` / hooks reference `${PLUGIN_ROOT}/bin/<name>`
  and the loader resolves the host target automatically); `bin/` contents are
  generated by build scripts and not checked in. Except `browser` (interface/extension shim) and `code-search`, `memory-distill`, `kms`, `shell`, `git-tools`, and `computer-use` ship as standalone multi-target `.tar.gz`/`.zip`
  assets on GitHub Releases (6 targets including Windows ARM64 for `kms` / `shell` / `git-tools` / `computer-use`; 5 targets for `memory-distill`) (`zhuye plugin install <archive>.tar.gz`).
- Purely declarative resources (commands / skills / agents / hooks) go
  directly into their corresponding subdirectories.
