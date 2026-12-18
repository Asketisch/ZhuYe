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
complete sample plugin in
[Asketisch/ZhuYe-Plugins `plugin-demo`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/plugins/plugin-demo)
has all six).

Installing and enabling are two independent actions: **install copies the
plugin directory into `~/.zhuye/plugins/cache` and registers it, while
enable writes the plugin id into the enabled list**. The engine (or the
runtime hot-reload) mounts plugins according to the enabled list —
installed does not mean active; you must enable.

## Standalone Plugins & In-Repo Source Crates

<!-- BEGIN:DOCS_PLUGINS_EN -->
All distributable standalone plugins (both manifests and Rust crate sources) now live in [**Asketisch/ZhuYe-Plugins**](https://github.com/Asketisch/ZhuYe-Plugins), where each plugin is built and released independently on `<plugin>-v<version>` tags with explicit host targeting (`hosts`). This repository retains only the core runtime framework and built-in/in-process plugins:

| Plugin | id | Host scope (`hosts`) | Source location | Distribution | Purpose |
|---|---|---|---|---|---|
| `kms` | `kms@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/kms`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/kms) | `zhuye plugin install-release kms` | Local Markdown knowledge base: multi-wiki pagination + grep search + insight consolidation (`dream`) |
| `shell` | `shell@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/shell`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/shell) | `zhuye plugin install-release shell` | Resident shell session pool: background processes, incremental output, stdin, kill |
| `git-tools` | `git-tools@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/git-tools`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/git-tools) | `zhuye plugin install-release git-tools` | Git workflow: branch / PR / diff probing + checkpoint snapshots + Stop auto-checkpoint |
| `computer-use` | `computer-use@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/computer-use`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/computer-use) | `zhuye plugin install-release computer-use` | Screen / mouse / keyboard control (`xcap` + `enigo`; macOS Screen Recording & Accessibility permissions required) |
| `memory-distill` | `memory-distill@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/memory-distill`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/memory-distill) | `zhuye plugin install-release memory-distill` | On-device GGUF write-side memory distillation & two-stage semantic consolidation (`LFM2.5-350M-GGUF`) |
| `code-search` | `code-search@inline` | `cli`, `desktop` | [`ZhuYe-Plugins/crates/code-search`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/code-search) | `zhuye plugin install-release code-search` | Persistent code index search (`coidx`-compatible Remote HTTP + Local stdio dual-mode) |
| `browser` | `browser@inline` | `cli` (CLI-only) | [`ZhuYe-Plugins/crates/browser`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/crates/browser) | `zhuye plugin install-release browser` | Controlled browser MCP / `DevToolsActivePort` discovery shim (Desktop bundles CEF natively and excludes this plugin) |
| `demo` (`plugin-demo`) | `demo@inline` | `cli`, `desktop` | [`wasm`](../../crates/resources/wasm) · [`plugin-demo`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/plugins/plugin-demo) | `zhuye plugin install-release plugin-demo` | Full-capability sample (commands, agents, skills, hooks, MCP, WASM; architecture-independent `any` archive) |
| `remote-connect` | `remote-connect@inline` | `desktop` (Desktop-only) | [`ZhuYe-Plugins/plugins/remote-connect`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/plugins/remote-connect) | `ZhuYe-Desktop` / `ZhuYe-Plugins` | GUI SSH / remote-session daemon bundle; `zhuye plugin install-release` rejects it on CLI because `hosts` excludes `"cli"` |
| `web-search` | `web-search@builtin` | Built-in gated (**on by default**) | [`web_search.rs`](../../crates/abilities/tools/src/builtins/web/web_search.rs) | Built in | `web_search` tool (Brave API). Disable removes registration completely |
| `notebook` | `notebook@builtin` | Built-in gated (**on by default**) | [`notebook_edit.rs`](../../crates/abilities/tools/src/builtins/fs/notebook_edit.rs) | Built in | `notebook_edit` tool (Jupyter cell editing) |
| `smart-switch` | `smart-switch@builtin` | Built-in gated (**on by default**) | [`smart_switch.rs`](../../crates/abilities/llm/src/smart_switch.rs) | Built in | Smart-switch orchestrator polling `check_via` credentials and managing proactive cooldowns |
| `goal-queue` | `goal-queue@builtin` | Built-in gated (off by default) | [`goal`](../../crates/orchestration/goal) | Built in | FIFO queue mode (`queue` tool + driver) |
| `verify-hooks` | `verify-hooks@builtin` | Built-in gated (off by default) | [`builtins`](../../crates/abilities/hooks/src/builtins) | Built in | Plugin enable path for `verification` / `test_runner` hook pair |
| `lsp` | `lsp@builtin` | Built-in gated (off by default) | [`lsp`](../../crates/integrations/lsp) | Built in | Coarse toggle for LSP integration (`[lsp_servers]` drives activation) |
| `model-routing` | `model-routing@builtin` | In-process `RuntimePlugin` (**on by default**) | [`model-routing`](../../crates/integrations/model-routing) | Built in (hot-reloadable) | Tiered routing, effort mapping, fallbacks, quota cooldowns & `models.dev` refresh |
| `background-watch` | `background-watch@builtin` | In-process `RuntimePlugin` (**on by default**) | [`background_watch.rs`](../../crates/resources/plugin/src/background_watch.rs) | Built in (hot-reloadable) | Event-driven background watcher (`background_wait` / `background_kill`, anti-polling hook, idle wake) |
<!-- END:DOCS_PLUGINS_EN -->

### Prebuilt Plugin Platform & Architecture Coverage

Prebuilt binary plugins in `Asketisch/ZhuYe-Plugins` package binaries under `bin/<target-triple>/` (declarative/WASM plugins use the OS-independent `any` target):

| OS | Architecture | Target Triple | Formats | Notes |
|---|---|---|---|---|
| macOS | `arm64` / `x86_64` | `aarch64-apple-darwin` / `x86_64-apple-darwin` | `.tar.gz` | Covers all CLI / Desktop binary plugins (`memory-distill` ships Metal on `arm64`) |
| Linux | `x86_64` / `aarch64` | `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu` | `.tar.gz` | glibc ≥ 2.35 (`aarch64` and `computer-use` target glibc ≥ 2.39) |
| Windows | `x86_64` / `arm64` | `x86_64-pc-windows-msvc` / `aarch64-pc-windows-msvc` | `.tar.gz` / `.zip` | Independently released per plugin tag on `Asketisch/ZhuYe-Plugins` |

### Gated and in-process RuntimePlugin plugins

`BUNDLED_PLUGIN_DEFAULTS` (in `crates/resources/plugin/src/bundled.rs`, **24 entries** total) defines the default on/off state for every gated and in-process bundled plugin. Any default-on entry can be disabled via `[plugins].profile` (`"standard"` default-on suite vs `"pure"` pure core base), `[plugins].disabled_plugins`, CLI flags `--plugin-profile` / `--disable-plugin`, or `zhuye plugin disable <name>` (bundled plugins support `list` / `info` / `enable` / `disable` directly without a prior `install`):

- **On by default (gated)**: `web-search`, `notebook`, `smart-switch` (active quota polling when credentials declare `check_via`; zero overhead otherwise), `notes-recall` (cross-session note-recall hook; disabling removes the UserPromptSubmit injection entirely).
- **Off by default (gated)**: `goal-queue` (FIFO `queue` tool + queue driver, separate from `goal-mode`), `verify-hooks`, `lsp`, `tool-defer` (in-process `BUNDLED_PLUGIN_DEFAULTS` entry).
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
- Pure tool-gated flags and `smart-switch` `enabled_plugins` changes require a session restart, whereas in-process `RuntimePlugin`s and disk plugins hot-reload on `[plugins]` / `[plugins.config.<name>]` edits. (The `PluginReloadMode::DeferredForActiveSessions` state machine in `PluginRuntime` is wired into the core session loop through `SessionTurnLifecycle`: a session mid-turn stays pinned to its old generation, and a pending reload is applied once no session has a turn in flight.)

⚠️ Note that `plugin-demo`'s directory name is `plugin-demo`, but its
manifest says `name = "demo"` — **the directory name and the manifest name
may differ; the plugin id uses the manifest `name`** — so enable it with
`zhuye plugin enable demo@inline`, not `plugin-demo@inline`.

## Installing and enabling

The full command surface (`zhuye plugin` has 7 subcommands + `marketplace`
has 5; definitions in `crates/runtime/cli/src/main.rs`):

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
# 1. Install: directly from Asketisch/ZhuYe-Plugins releases, local path, or marketplace
zhuye plugin install-release kms                   # queries Asketisch/ZhuYe-Plugins catalog index & verifies SHA256SUMS.txt
zhuye plugin install ./my-local-plugin             # local install, id is name@inline
zhuye plugin install ./my-local-plugin --scope local   # pick the scope (default user)
zhuye plugin install formatter@my-tools            # install from a registered marketplace (with dependency closure)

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
/ `memory-distill` / `code-search`), ensure you installed the platform archive from `Asketisch/ZhuYe-Plugins` (or built the binary locally, and for `code-search` /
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
| [architecture.en.md](../architecture/architecture.en.md) | the six-layer architecture and where `plugin` sits |
| [Asketisch/ZhuYe-Plugins](https://github.com/Asketisch/ZhuYe-Plugins) | standalone plugin distribution repository and CLI/Desktop host matrix |
