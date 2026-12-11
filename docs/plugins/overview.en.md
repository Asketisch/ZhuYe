# Using Plugins

<p align="center">  <a href="overview.md">中文</a> · <b>English</b>  </p>

> This page is aimed at **users**: which plugins ship with the repo, how to
> install and enable them, how marketplaces are managed, where the state files
> live, and how to troubleshoot. Author-oriented content — manifest fields,
> capability declarations, the security model — is in
> [dev-guide.en.md](dev-guide.en.md); the publishing side of
> marketplaces is in [marketplace.en.md](marketplace.en.md).

## What a plugin is (30 seconds)

A plugin is a **directory** whose entry point is a `plugin.toml` manifest
(the Claude Code `.claude-plugin/plugin.json` format is also compatible).
The manifest declares which category (or categories) of capability the
plugin mounts into the engine; there are six:

| Capability | Declaration field | Form |
|---|---|---|
| slash commands | `commands` | `commands/*.md` prompt templates |
| sub-agents | `agents` | `agents/*.md`, registering `call_<role>` tools |
| skills | `skills` | `skills/<name>/SKILL.md`, activated on demand via `load_skill` |
| hooks | `hooks` | External-agent-style `hooks.json` (shell subprocesses or WASM components) |
| MCP server | `mcp_servers` | `.mcp.json`, stdio / streamable-http tool injection |
| WASM component tools | `wasm_tools` | `.wasm` files implementing the `zhuye:plugin` WIT world |

A plugin may mount just one of these categories, or all of them (the
sample plugin [`plugins/plugin-demo/`](../../plugins/plugin-demo/) has all
six).

Installing and enabling are two independent actions: **install copies the
plugin directory into `~/.zhuye/plugins/cache` and registers it, while
enable writes the plugin id into the enabled list**. The engine (or the
runtime hot-reload) mounts plugins according to the enabled list —
installed does not mean active; you must enable.

## Plugins bundled in the repo

<!-- BEGIN:DOCS_PLUGINS_EN -->
The repo ships **16** plugin directories under [`plugins/`](../../plugins/) (conventions in its README). The "id" column below is the full `name@marketplace` name used for enabling / uninstalling; for local installs the marketplace is always `inline`:

| Directory | Manifest name | id | Source | Distribution | Purpose |
|---|---|---|---|---|---|
| [`kms/`](../../plugins/kms/) | `kms` | `kms@inline` | [`zhuye-kms`](../../crates/integrations/zhuye-kms) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | Local Markdown knowledge base: multi-wiki pagination + grep search + insight consolidation (dream) (standalone 6-target plugin archives or build from source) |
| [`shell/`](../../plugins/shell/) | `shell` | `shell@inline` | [`zhuye-shell`](../../crates/integrations/zhuye-shell) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | Resident shell session pool: launch background processes, read output incrementally, write stdin, kill — good for REPL / dev servers (standalone 6-target plugin archives or build from source) |
| [`git-tools/`](../../plugins/git-tools/) | `git-tools` | `git-tools@inline` | [`zhuye-git-tools`](../../crates/integrations/zhuye-git-tools) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | git workflow: branch / PR / diff probing + checkpoint snapshots + Stop auto-checkpoint (standalone 6-target plugin archives or build from source) |
| [`computer-use/`](../../plugins/computer-use/) | `computer-use` | `computer-use@inline` | [`zhuye-computer-use`](../../crates/integrations/zhuye-computer-use) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | Screen / mouse / keyboard control (`--features real`: xcap + enigo; standalone 6-target plugin archives or build from source; on macOS grant Screen Recording and Accessibility permissions) |
| [`memory-distill/`](../../plugins/memory-distill/) | `memory-distill` | `memory-distill@inline` | [`zhuye-memory-distill`](../../crates/integrations/zhuye-memory-distill) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | On-device GGUF write-side memory distillation & two-stage semantic consolidation (`llama-cpp-2` optional feature, independently packaged, recommended `LFM2.5-350M-GGUF`; build or download plugin archive first) |
| [`browser/`](../../plugins/browser/) | `browser` | `browser@inline` | [`zhuye-browser`](../../crates/integrations/zhuye-browser) | Local build ([`build_browser_plugin.sh`](../../scripts/build_browser_plugin.sh)) | Controlled browser interface: `BrowserBackend` trait, cross-repo `DevToolsActivePort` discovery contract, and external MCP proxy shim (actual page control is provided by desktop CEF extension or user backend; build the shim binary first) |
| [`code-search/`](../../plugins/code-search/) | `code-search` | `code-search@inline` | [`zhuye-code-search`](../../crates/integrations/zhuye-code-search) | Local build ([`build_code_search_plugin.sh`](../../scripts/build_code_search_plugin.sh)) | Persistent code index search enhancement (coidx-compatible): Remote HTTP + Local stdio dual-mode trigram/Tree-sitter symbol, multi-repo, and multi-branch search (build the shim binary first) |
| [`plugin-demo/`](../../plugins/plugin-demo/) | `demo` | `demo@inline` | [`wasm`](../../plugins/plugin-demo/wasm) | Bundled example | Full-capability demo: one minimal runnable sample for each of the six capability types (directory `plugin-demo`, manifest `demo`) |
| [`web-search/`](../../plugins/web-search/) | `web-search` | `web-search@inline` | [`web_search.rs`](../../crates/abilities/zhuye-tools/src/builtins/web/web_search.rs) | Gated (**on by default**) | The `web_search` tool (Brave API). **Gated, on by default**; disable removes the tool from the registry (unlike `[active].disallowed_tools`, which only hides it) |
| [`notebook/`](../../plugins/notebook/) | `notebook` | `notebook@inline` | [`notebook_edit.rs`](../../crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs) | Gated (**on by default**) | The `notebook_edit` tool (Jupyter cell editing). **Gated, on by default** |
| [`smart-switch/`](../../plugins/smart-switch/) | `smart-switch` | `smart-switch@inline` | [`smart_switch.rs`](../../crates/abilities/zhuye-llm/src/smart_switch.rs) | Gated (**on by default**) | Smart-switch orchestrator: periodically polls balance/plan APIs for credentials declaring `check_via` (default 5 min), proactively cools down exhausted credentials, clears cooldown on top-up recovery, and emits `Routing{group_drained}` when a group drains. **Gated, on by default** |
| [`goal-queue/`](../../plugins/goal-queue/) | `goal-queue` | `goal-queue@inline` | [`zhuye-goal`](../../crates/orchestration/zhuye-goal) | Gated (off by default) | FIFO queue mode: enabling registers the `queue` tool and starts the queue driver (**gated, off by default**; standard self-verified goal loop lives in the default-ON `goal-mode` plugin) |
| [`verify-hooks/`](../../plugins/verify-hooks/) | `verify-hooks` | `verify-hooks@inline` | [`builtins`](../../crates/abilities/zhuye-hooks/src/builtins) | Gated (off by default) | Plugin enable path for the `verification` / `test_runner` hook pair. **Gated, off by default** (dual path: equivalent to listing them in config `[hooks] enabled`) |
| [`lsp/`](../../plugins/lsp/) | `lsp` | `lsp@inline` | [`zhuye-lsp`](../../crates/integrations/zhuye-lsp) | Gated (off by default) | **Coarse switch** and docs for the LSP integration: activation is always driven by `[lsp_servers]` config; disable turns it fully off. **Gated** |
| [`model-routing/`](../../plugins/model-routing/) | `model-routing` | `model-routing@inline` | [`zhuye-model-routing`](../../crates/integrations/zhuye-model-routing) | In-process `RuntimePlugin` (**on by default**) | Model auto-routing plugin: `TierRouter` heuristic tiering with hysteresis, `effort` mapping, `fallbacks` downgrade, quota cooldown and `models.dev` background refresh (**in-process RuntimePlugin, on by default, hot-reloadable**) |
| [`background-watch/`](../../plugins/background-watch/) | `background-watch` | `background-watch@inline` | [`background_watch.rs`](../../crates/resources/zhuye-plugin/src/background_watch.rs) | In-process `RuntimePlugin` (**on by default**) | Event-driven background process watcher: `background_wait` / `background_kill` tools, anti-polling hook, and idle completion auto-wake (**in-process RuntimePlugin, on by default, hot-reloadable**) |
<!-- END:DOCS_PLUGINS_EN -->

### Prebuilt Plugin Platform & Architecture Coverage

The **5 prebuilt standalone plugins** above package executables under `bin/<target-triple>/` so multi-arch archives can share one directory cleanly (declarative and WASM capabilities are platform-independent):

| OS | Architecture | Target Triple | Formats | Coverage & Baseline |
|---|---|---|---|---|
| macOS | `arm64` / `x86_64` | `aarch64-apple-darwin` / `x86_64-apple-darwin` | `.tar.gz` | All 5 (`memory-distill` ships Metal on `arm64`) |
| Linux | `x86_64` / `aarch64` | `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu` | `.tar.gz` | All 5 (`x86_64` core/memory plugins target glibc ≥ 2.35; `aarch64` and `computer-use` target glibc ≥ 2.39) |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.tar.gz` / `.zip` | All 5 |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.tar.gz` / `.zip` | `kms` / `shell` / `git-tools` / `computer-use` (`memory-distill` deferred in Phase 1; build from source if needed) |

### Gated and in-process RuntimePlugin plugins

`BUNDLED_PLUGIN_DEFAULTS` (in `crates/resources/zhuye-plugin/src/bundled.rs`, **23 entries** total) defines the default on/off state for every gated and in-process bundled plugin. Any default-on entry can be disabled via `[plugins].profile` (`"standard"` default-on suite vs `"pure"` pure core base), `[plugins].disabled_plugins`, CLI flags `--plugin-profile` / `--disable-plugin`, or `zhuye plugin disable <name>` (bundled plugins support `list` / `info` / `enable` / `disable` directly without a prior `install`):

- **On by default (gated)**: `web-search`, `notebook`, `smart-switch` (active quota polling when credentials declare `check_via`; zero overhead otherwise).
- **Off by default (gated)**: `goal-queue` (FIFO `queue` tool + queue driver, separate from `goal-mode`), `verify-hooks`, `lsp`, `tool-defer` (in-process `BUNDLED_PLUGIN_DEFAULTS` entry with no standalone `plugins/tool-defer/` directory).
- **On by default (in-process `RuntimePlugin` suite, 16 plugins assembled via `zhuye_session::default_runtime_plugins` with hot-reload support)**:

| Plugin | Capabilities & Exposed Tools | Role |
|---|---|---|
| `model-routing` | Routing hooks, quota cooldown & `models.dev` refresh | Tiered routing & cross-model fallback |
| `plan-mode` | `EnterPlanMode` / `ExitPlanMode` / `PlanWrite`, `PlanModeGate` / `PlanCompletionHook`, `PlanCoordinator`, `PlanModeOpHandler` | Read-only planning loop & approval coordination; when disabled, `--plan-mode` fails closed at startup and `Op::EnterPlanMode`/`PlanApproval` return `plugin_disabled` |
| `goal-mode` | `goal`, `GoalModeOpHandler`, turn-settlement & stop-verification hooks | Self-verified multi-turn goal loop (`3-strike` & budget cap); when disabled, `Op::EnterGoalMode`/`ExitGoalMode` return `plugin_disabled` |
| `smart-prompt` | `SmartPromptOpHandler` & model/tool prompt overrides | Model-matched prompt profile selection, `tool.*` description overrides, and prompt cache invalidation; falls back to embedded defaults when disabled and returns `plugin_disabled` on `Op::PromptCommand` |
| `background-watch` | Anti-polling watch hooks & idle completion wake | Configured under `[plugins.config.background-watch]` |
| `privacy-masking` | `privacy_status` & `LlmTrafficTransform` | Outbound reversible secret/PII masking, streaming unmask & fail-closed leak recheck |
| `deliverables` | `present`, `TurnSettled` → `WorkspaceChanges` | Summarizes git workspace changes and explicit deliverables |
| `btw` | `btw` (`ComposerMenu` UI slot) | Concurrent read-only aside Q&A via side channel without polluting main history |
| `arena` | `arena_compare`, `arena_vote` (`ExtensionCenter` / `TelemetryTab`) | Parallel multi-model blind comparison and win-rate tallying |
| `spill-locator` | `fetch_artifact` | Thread-scoped, byte-offset retrieval of spilled large tool outputs (default 8192 bytes per read, max 65536 bytes) |
| `memory-curator` | `memory_curator_stats`, `memory_consolidate` | Access-heat tracking, lease locking & memory consolidation |
| `skill-curator` | `skill_candidate_list` / `stage` / `review` | Isolates `.zhuye/skills-candidates/`, scans supply-chain/secrets & promotes after approval |
| `turn-meter` | `TurnMeterSection` (`DynamicReminder`) | Per-turn context metering and compaction pressure reminders |
| `harness-profile` | `harness_profile_status` (`ExtensionCenter`) | Switches `balanced` (default), `minimal`, or `strict` runtime harness modes |
| `code-mode` | `code_execute`, `code_store` | Bounded VM multi-step tool scripting with full permission/sandbox enforcement |
| `workflow-dag` | `workflow_run_dag`, `workflow_resume_dag` | Conditional branching and parallel-wave DAG workflow execution with checkpoint resume |

All 12 UI-annotated default `RuntimePlugin`s (`PluginUiHints`, every default runtime plugin above except `plan-mode`, `goal-mode`, `smart-prompt`, and `background-watch`) populate predefined host desktop slots (`ExtensionCenter`, `ComposerMenu`, `TelemetryTab`).

- **Plugin profile presets (`[plugins].profile`)**: `"standard"` (default) enables all default-ON runtime and gated plugins; `"pure"` strips all default bundled/gated capabilities not explicitly listed in `[plugins].enabled_plugins` / `--plugin`, leaving pure Agent Loop + unconditional core tools + skills + MCP + hooks.
- Pure tool-gated flags and `smart-switch` `enabled_plugins` changes require a session restart, whereas in-process `RuntimePlugin`s and disk plugins hot-reload on `[plugins]` / `[plugins.config.<name>]` edits. (While `PluginRuntime` implements `PluginReloadMode::DeferredForActiveSessions`, session turn hooks `begin_session_turn` / `finish_session_turn` are not yet wired into the core loop, so reloads swap immediately.)

⚠️ Note that `plugin-demo`'s directory name is `plugin-demo`, but its
manifest says `name = "demo"` — **the directory name and the manifest name
may differ; the plugin id uses the manifest `name`** — so enable it with
`zhuye plugin enable demo@inline`, not `plugin-demo@inline`.

## Installing and enabling

The full command surface (`zhuye plugin` has 7 subcommands + `marketplace`
has 5; definitions in `crates/runtime/zhuye-cli/src/main.rs`):

| Command | Arguments / flags | Effect |
|---|---|---|
| `install` | `<path / .tar.gz archive / name@marketplace>` `--scope <managed\|user\|project\|local>` | Install. A local directory or `.tar.gz`/`.tgz` standalone plugin archive is validated, unpacked, copied into the cache and registered (default `user` scope; locally installed ids are `name@inline`); ids containing `@` go through a registered marketplace path (including the dependency closure) |
| `enable` | `<id>` | Add the id to the enabled list (requires it to be **installed** first; otherwise `NotInstalled` is reported); also removes it from `disabled_plugins` if previously disabled |
| `disable` | `<id>` | Remove from the enabled list and write into `disabled_plugins` (installed files are not deleted) — for default-on gated plugins (web-search / notebook) this is the only effective way to turn them off |
| `uninstall` | `<id>` `--scope` `--yes` | Remove from `installed_plugins.json`, `enabled_plugins`, and `disabled_plugins`; default y/N prompt (`--yes` skips); `--scope` must match the install scope; `managed` refuses uninstall (enterprise pin) |
| `list` | — | Table of installed plugins, joined with enabled state (`enabled` / `installed`) |
| `info` | `<id>` | Single-plugin metadata: scope / version / install_path / timestamps / enabled state |
| `show` | `<id>` | Print the raw `plugin.toml` from the plugin's install directory (currently reads `plugin.toml` only) |

```bash
# 1. Install: local directory (or install name@marketplace from a registered marketplace)
zhuye plugin install plugins/plugin-demo          # local install, id is name@inline
zhuye plugin install plugins/plugin-demo --scope local   # pick the scope (default user)
zhuye plugin install formatter@my-tools           # install from a registered marketplace (with dependency closure)

# 2. Enable: written into [plugins].enabled_plugins in ~/.zhuye/config.toml
zhuye plugin enable demo@inline

# 3. Inspect
zhuye plugin list                                  # table: id / scope / version / status
zhuye plugin info demo@inline                      # single-plugin metadata
zhuye plugin show demo@inline                      # raw manifest

# 4. Disable / uninstall
zhuye plugin disable demo@inline                   # only remove from enabled, keep the install
zhuye plugin uninstall demo@inline --yes           # full removal (--scope must match the install scope)
```

The **authoritative source** of the enabled state is
`[plugins].enabled_plugins` in `~/.zhuye/config.toml` (entries are full
`name@marketplace` names): both the startup assembly and the runtime
hot-reload only read it. `enable` / `disable` are just convenience
wrappers around rewriting that list; editing the file directly is
equally effective.

### scope (install scope)

| scope | Semantics |
|---|---|
| `managed` | Enterprise-distributed pin; `disable` / `uninstall` are refused (`ManagedLocked`) |
| `user` | User-level, the **default** (`~/.zhuye/plugins/cache`) |
| `project` | Project-level (⚠️ not yet supported in v0; the CLI accepts it but the semantics are not closed) |
| `local` | Local persisted scope (`installed_plugins.json`, highest precedence); ephemeral per-session loading uses `serve --plugin` |

The same id can coexist under multiple scopes; lookup / mount priority
is `local > project > user > managed` (the highest-priority install wins).
If a non-empty `ZHUYE_HOME` is set, all of the paths above fall under
`ZHUYE_HOME` instead.

## Marketplaces

`zhuye plugin marketplace` has 5 subcommands:

```bash
# Register a marketplace source (five source types, all fully wired)
zhuye plugin marketplace add my-tools --from github --repo me/zhuye-plugins
zhuye plugin marketplace add local-mkt --from directory --path /path/to/mkt

# List / refresh / discover / remove
zhuye plugin marketplace ls
zhuye plugin marketplace refresh --name my-tools   # omitting --name refreshes all auto_update ones
zhuye plugin marketplace discover --limit 20       # discover repos by GitHub topic (default zhuye-plugin)
zhuye plugin marketplace remove local-mkt
```

Once registered, `zhuye plugin install <name>@<marketplace>` can install
plugins from it (including the dependency closure). For the manifest
format, source-type details, and the publishing flow, dig into
[marketplace.en.md](marketplace.en.md).

> ℹ️ **`directory` source removal behavior**: registering a `directory`
> marketplace points the entry at your local source directory without
> copying files; `zhuye plugin marketplace remove` deletes only the
> registered metadata entry and **preserves your original directory**.

## State files and hot-reload

```
~/.zhuye/
├── config.toml
│   └── [plugins].enabled_plugins = ["demo@inline", ...]   ← authoritative enabled list
└── plugins/
    ├── installed_plugins.json      ← install facts: id → per-scope entries (path / version / scope)
    ├── marketplaces.json           ← known marketplaces (name / source / install_location)
    └── cache/<marketplace>/<plugin>/<version>/   ← plugin files themselves
```

The two tables are maintained independently: **install tracks "what is
installed", enable tracks "what is enabled"**.

- **Startup mounting**: at process start, the `enabled_plugins` list is
  read entry by entry from the cache's manifests and mounted; plugins that
  mount successfully emit a `plugin_loaded` event in the JSONL event
  stream (`msg.type == "plugin_loaded"`, with the plugin id) — no such
  event = not mounted, see "Troubleshooting".
- **Runtime hot-reload**: editing the `[plugins]` section of
  `config.toml` inside an exec / serve session is diff-synced — newly
  enabled plugins mount, removed ones un-register, no restart needed.
  Note that the CLI (`zhuye plugin ...`) itself does **not** trigger a
  reload in an already-running process; after changes you must restart
  `zhuye exec` (there is a hint at the end of the command); the
  `serve --plugin X` flag only affects that one startup and is not written
  back to config.
- **Partial-success semantics**: a failure in one capability category
  only warns and skips, never blocking the other categories; one
  plugin's failure does not affect other plugins.

## Troubleshooting

Common reasons a plugin is "installed but not active", in order of hit
rate:

1. **Not enabled** — installing only registers, it does not mount. Check
   that the id is in `[plugins].enabled_plugins` in
   `~/.zhuye/config.toml`; the status column of `zhuye plugin list`
   should be `enabled` (not `installed`).
2. **Installed under a different scope** — when the same id coexists in
   multiple scopes, the highest of `local > project > user > managed`
   wins, and `uninstall`'s `--scope` must match the install scope. Use
   `zhuye plugin info <id>` to see the actual scope.
3. **Manifest name does not match the expected id** — the `<name>` part of
   the plugin id comes from the manifest's `name` field, **not the
   directory name** (see the `plugin-demo` / `demo` example under
   "Plugins bundled in the repo"). A wrong id on enable / uninstall
   reports `NotInstalled`.
4. **A manifest field is misspelled** — the current schema does not
   validate unknown fields (`plugin.toml` currently has no
   `deny_unknown_fields` at top level or nested tables): unknown keys
   are silently dropped without raising an error, they just do not take
   effect. Use `zhuye plugin show <id>` (reads `plugin.toml` only) and
   refer back to [dev-guide.en.md](dev-guide.en.md)'s manifest field
   table when in doubt.

Deeper investigation: ① find `plugin_loaded` in the JSONL event stream
(missing = mount failure); ② stderr logs — a single plugin / capability
failure only `tracing::warn!`s (unknown hook event names, missing
commands, MCP server start failures all land here); ③ for binary /
external-runtime plugins (`computer-use` / `git-tools` / `shell` / `kms`
/ `memory-distill` / `code-search`), make sure the corresponding build
script (`./scripts/build_*_plugin.sh`) has been run (and for `code-search` /
`memory-distill`, ensure `coidx` or a local `.gguf` model is configured),
otherwise `${PLUGIN_ROOT}/bin/...` points at a missing binary; ④ note
`zhuye plugin uninstall` cleans both `enabled_plugins` and
`disabled_plugins`; ⑤ after changing enable / disable via the CLI,
restart `zhuye exec` (the CLI does not hot-reload across processes).

## Further reading

| Doc | Content |
|---|---|
| [marketplace.en.md](marketplace.en.md) | marketplaces: manifest format, source types, publishing and refresh flow |
| [dev-guide.en.md](dev-guide.en.md) | plugin development: manifest fields, capability declarations, security model, multi-language WASM |
| [architecture.en.md](../architecture/architecture.en.md) | the six-layer architecture and where `zhuye-plugin` sits |
| [plugins/README.en.md](../../plugins/README.en.md) | the repo's built-in plugin directory and conventions |
