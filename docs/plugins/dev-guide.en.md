# ZhuYe Plugin Development Guide (for the community)

<p align="center">  <a href="dev-guide.md">中文</a> · <b>English</b>  </p>

> This guide is for **every developer who wants to build plugins for
> ZhuYe**; familiarity with ZhuYe internals is not required. Start from
> zero, get a first plugin running, then dive into the individual
> capabilities and WASM components as needed. For the user perspective
> (install / enable / built-in plugins / troubleshooting) see
> [`overview.en.md`](overview.en.md); for publishing to a marketplace see
> [`marketplace.en.md`](marketplace.en.md). This doc focuses on
> "how to do it".

---

## 0. What a plugin is (30 seconds)

A ZhuYe plugin = one directory containing a `plugin.toml` manifest plus a
number of **capability declarations** (slash commands / sub-agents /
skills / hooks / MCP servers / WASM components). Once installed into
ZhuYe, these capabilities are mounted into the engine:

- slash commands become `/commands` the user can type;
- sub-agents become tools the model can call;
- skills enter the progressive-disclosure directory (the model
  `load_skill`s them on demand);
- hooks guard or inject at event points such as tool calls;
- MCP server tools merge into the model-visible tool set;
- WASM components provide the same hooks / tools **in-process** (zero
  subprocesses).

Enabling / disabling a plugin mid-run **requires no restart** (the
`[plugins]` config section is hot-reloaded).

---

## 1. Quick start: get your first plugin running in 5 minutes

### 1.1 Write the manifest and one command

```bash
mkdir -p my-first-plugin/commands
cd my-first-plugin

cat > plugin.toml <<'EOF'
name = "my-first"
version = "0.1.0"
description = "My first ZhuYe plugin"
commands = "./commands"
EOF

cat > commands/hello.md <<'EOF'
---
description: Say hello
---
Hello, $ARGUMENTS! This message comes from a plugin.
EOF
```

### 1.2 Install, enable, verify

```bash
# install (copied into ~/.zhuye/plugins/cache and registered; a local directory installs as my-first@inline)
zhuye plugin install /path/to/my-first-plugin

# enable (written into [plugins].enabled_plugins in ~/.zhuye/config.toml)
zhuye plugin enable my-first@inline

# verify
zhuye plugin list
zhuye exec "/my-first:hello ZhuYe"     # → Hello, ZhuYe! This message comes from a plugin.
```

> **Important**: a local install **copies the entire plugin directory**
> into `~/.zhuye/plugins/cache`; after installation it is decoupled from
> the working directory. The full development-iteration workflow is in
> §5.3.

### 1.3 Manifest Fields (`plugin.toml`) & Placeholders

Full top-level manifest schema (`crates/resources/plugin/src/manifest.rs`):

| Field | Type | Description |
|---|---|---|
| `name` | string | Plugin name (lowercased in `<name>@<marketplace>` plugin ids) |
| `version` | string | Semver version string (optional; defaults empty if omitted) |
| `description` / `license` / `homepage` / `keywords` | string / list | Metadata displayed by `zhuye plugin info` |
| `author` / `repository` | table | `{ name, email?, url? }` and `{ url?, ref?, sha? }` |
| `commands` / `agents` / `skills` | path or list | Relative directory / path entries for markdown capabilities |
| `hooks` | path, inline object, or list | Hook declaration(s), e.g. `"./hooks/hooks.json"` |
| `mcp_servers` | path or inline table | MCP server config path (e.g. `"./.mcp.json"`) or inline map |
| `wasm_tools` | array of tables | `[[wasm_tools]]` with `path`, `name`, optional `description` |
| `dependencies` | list of strings | `"plugin"`, `"plugin@marketplace"` (version suffixes `@^1.0` are stripped) |
| `ui_hints` | table | `[ui_hints]` with `entries = [{ id, slot, label, description?, command? }]` |
| `user_config` | table of tables | `[user_config.<key>]` options (`type`, `title`, `description`, `default`, `sensitive`, `min`, `max`, `multiple`) |

> Note: serde currently has no `deny_unknown_fields` on `plugin.toml` (top-level or nested) — misspelled keys are silently ignored at parse time.

Supported path/command placeholders in plugin hooks, MCP commands, and capability paths: `${PLUGIN_ROOT}`, `${PLUGIN_TARGET}` (Rust target triple), `${PLUGIN_PLATFORM}` (`darwin-arm64`, `linux-x64`, `win32-x64`, etc.), `${PLUGIN_OS}`, `${PLUGIN_ARCH}`, and `${PLUGIN_EXE}` (`.exe` on Windows, empty elsewhere). When declaring `${PLUGIN_ROOT}/bin/<name>`, the runtime probes `bin/<triple>/`, `bin/<platform>/`, and flat `bin/` automatically.

### 1.4 Hot reload

While a session is in progress, editing `[plugins].enabled_plugins` /
`disabled_plugins` or `[plugins.config.<name>]` diff-syncs regular
plugins without restart. (Updating `enabled_plugins` for gated bundled
plugins or `smart-switch` requires a restart; see §8 for generation
reload behavior.)

---

## 2. Choosing a capability: decision table

| What you want to do | Which capability | Notes |
|---|---|---|
| Give users a `/command` shortcut (prompt template) | **commands** | simplest; the "user-level commands directory" also works without a plugin (§3.1) |
| Give the model a callable **sub-agent** (isolated context) | **agents** | one md defines the role; a `call_<role>` tool is generated automatically |
| Give the model **on-demand reference material / operating manuals** | **skills** | activated by the model via `load_skill`; `tools` annotations supported |
| **Guard / audit / inject around tool calls** | **hooks** | shell scripts or WASM components; fail-closed |
| Give the model **new tools** (needs external process / network service) | **mcp_servers** | any MCP server, stdio / HTTP |
| Give the model **new tools** (pure computation, any language, in-process) | **wasm_tools** | WASM components, deterministic timeout + sandbox (§4) |

Rule of thumb: **if a file can solve it, don't write code** (commands /
skills / agents are all pure declarations); when you need execution
logic, prefer a shell hook or an MCP server; reach for WASM when you want
simple distribution, cross-language, in-process performance.

---

## 3. Tutorials per capability

### 3.1 commands —— slash commands

**Directory convention**: any-depth `*.md` under `commands/`. The command
name = `<plugin-name>:<relative path segments>`, e.g. `my-first:hello`.

```markdown
---
description: Generate a project skeleton by language
---
Create a project skeleton for $1. Extra arguments: $ARGUMENTS
```

- `$ARGUMENTS` = everything after the command name; `$1`..`$9` =
  positional arguments one by one.
- User input: `/my-first:skeleton rust extra`.
- The frontmatter `description` is shown in the command list.

**Don't want to write a plugin?** The user-level commands directory is
simpler: drop `*.md` into `<workspace>/.zhuye/commands/` or
`~/.zhuye/commands/` (recursive subdirectories are scanned, but each
command is registered by its bare **file stem**, e.g. `/review args` —
avoid duplicate filenames across subdirectories). Command indexes are
mounted at startup (`Op::RescanExtensions { commands: true }` does not
yet rescan command indexes; use `skills: true` for skill rescans),
while command Markdown bodies are read from disk on each expansion so
edits to existing command files take effect immediately.

### 3.2 agents —— sub-agents

`agents/<name>.md` (frontmatter + body = system prompt):

```markdown
---
name: Code Reviewer
description: Strictly review the current diff and list blockers and suggestions
model: anthropic/claude-sonnet-4-5
tools: [read, grep]
---

You are a senior reviewer. Split output into two sections: ## Blockers, ## Suggestions.
```

Once mounted the model gets a `call_<role>` tool, where `role` is
derived from `<plugin_name>:<stem>` (replacing `:` with `_`, keeping
ASCII letters/digits/`_`/`-` including case, turning other chars into
`_`, capped at 32 chars). `tools` is an **allowlist**: the sub-agent
can only use the listed parent-level tools; empty = a text-only
sub-agent.

### 3.3 skills —— skills

`skills/<name>/SKILL.md`:

```markdown
---
name: zhuye-release
description: ZhuYe SDK dual-package release procedure
tools: [bash]
when: ["**/package.json"]
---

Release steps: ... (the body enters model context once load_skill is called)
```

- The frontmatter requires both **`name`** and **`description`**;
  `triggers` (trigger keywords), `tools` (tools appended on
  activation), `mcp_collections`, `when` (YAML key mapped internally to
  `when_paths` workspace globs), and `version` are optional.
- **Non-conformant plugin `SKILL.md` files are degraded** (only manifest
  metadata used, no `tools` / `triggers` / `when_paths`) with a warning —
  verify format before publishing.
- User-level skills directories `<workspace>/.zhuye/skills/` and
  `~/.zhuye/skills/` need no plugin; just drop the directory there.

### 3.4 hooks —— event guards

`hooks.json` (external-agent style):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "bash",
        "hooks": [
          { "type": "command", "command": "./guard.sh", "timeout": 10,
            "env": ["MY_POLICY_URL"] }
        ]
      }
    ]
  }
}
```

**Execution protocol** (authoritative definition:
`crates/abilities/hooks/src/shell.rs`):

- the event JSON (containing `kind` / tool name / args / result) is
  written to the subprocess's **stdin**;
- the subprocess returns a decision JSON on **stdout**, with a
  `decision` field:

| decision | Effect |
|---|---|
| `allow` / `ok` / missing `decision` in JSON object / empty stdout / non-JSON (exit 0) | pass through (informational output does not block) |
| `deny` (alias `block`) | reject, `reason` is shown to the user |
| `ask` | escalate to human confirmation, `reason` is the question |
| `inject` (alias `message`) | inject a system reminder (`reason` is the content) |
| `modify_args` (WASM hooks only) | rewrite tool arguments (`args` JSON object; not parsed by shell hooks) |
| `switch_model` | switch model during `BeforeModelCall` / `OnModelPoolExhausted` with `model_spec`, optional `effort`, and `reason` |
| `cooldown_credential` | cool down a credential (`AfterModelCall`) with `provider` / `label` / `duration_ms` and optional `quota_notice` |

> Internal Rust `RuntimePlugin` hooks (e.g. `deliverables`) may also return `HookDecision::emit_event(...)`; that variant is not parsed from shell-hook or WASM decision JSON.

- **Plugin config passthrough**: when `[user_config.<key>]` is declared in the manifest and configured under `[plugins.config.<name>]`, the host fills defaults, validates types/bounds, and exports the JSON via `ZHUYE_PLUGIN_CONFIG_JSON` (note: `[user_config]` fields marked `sensitive = true` are passed unredacted inside `ZHUYE_PLUGIN_CONFIG_JSON` so scripts/MCP servers can read their credentials).
- **Lifecycle event names**: `hooks.json` accepts both CamelCase (`BeforeModelCall`, `OnModelPoolExhausted`, `AfterModelCall`, `TurnSettled`, etc.) and lowercase underscored names (`before_model_call`, `on_model_pool_exhausted`, `after_model_call`, `turn_settled`).

- **fail-closed**: timeout / non-zero exit → `Deny` (if a shell guard fails or times out, execution is blocked).
- `matcher` applies to `PreToolUse`, `PostToolUse`, and `PostToolUseFailure`; supports `*` / `?` wildcards.
- **Environment-variable hygiene**: `ShellHook` inherits all **non-secret** parent environment variables; variables whose names contain secret patterns (`API_KEY`, `APIKEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`, `PRIVATE_KEY`, `ACCESS_KEY`, `SESSION_KEY`, `AUTH`) are stripped by default, and can be explicitly passed through in `hooks.json` `env`.

### 3.5 mcp_servers —— MCP servers

`.mcp.json` or an inline `[mcp_servers]` declaration in `plugin.toml` (both support stdio and HTTP servers):

```json
{
  "my-tools": {
    "command": "${PLUGIN_ROOT}/bin/my-server",
    "args": ["--mode", "strict"],
    "timeout_secs": 60
  }
}
```

- MCP tool full names are normalized to `^[A-Za-z0-9_-]{1,64}$` before being injected into the model-visible set: the internal scoped key stays `plugin:<plugin-id>:<server>`, while the wire name is generated by `mcp_tool_full_name` (illegal characters such as `:`/`@` become `_`; overlong segments are truncated with a hash suffix, e.g. `mcp__plugin_xxx_<hash>__<tool>`).
- **Permission floor**: MCP tools are raised to `Prompt` even if
  declared `Auto` (approval required before a call). Plugin MCP servers
  run with `oauth: None` (remote OAuth PKCE requires configuring
  `[mcp_servers.<name>.oauth]` in `config.toml`).
- **Process isolation**: stdio subprocesses clear ambient secrets and
  only receive `HOME` / `PATH`, explicitly declared `env`, plus
  host-injected `ZHUYE_PLUGIN_CONFIG_JSON` (when configured),
  `ZHUYE_HOME`, `ZHUYE_MEMORY_BACKEND`, and `ZHUYE_ROLLOUT_BASE`.
- Editing `[plugins.config.<name>]` reloads plugin config on `[plugins]`
  sync; editing `[mcp_servers]` in `config.toml` triggers diff-based
  hot reload.

---

## 4. WASM components (multi-language plugins)

WASM is the community-facing **in-process plugin form**: any language
produces a single `.wasm` file against one contract, and the host
instantiates it in-process — zero subprocesses, zero JSON-RPC boilerplate,
deterministic timeouts, a pure-computation sandbox with no filesystem /
no network / no environment variables.

### 4.1 Two worlds & versioning policy

[`crates/resources/wasm/wit/plugin.wit`](../../crates/resources/wasm/wit/plugin.wit) (`package zhuye:plugin@0.1.0`) and [`crates/resources/wasm/wit/v0.2.0/plugin.wit`](../../crates/resources/wasm/wit/v0.2.0/plugin.wit) (`package zhuye:plugin@0.2.0`) define the two worlds (host instantiates adaptively; `@0.2.0` is recommended for new components):

- **`zhuye-hook`**: `handle(event) -> result<string, string>` — event JSON in, decision JSON out (supports `action` or shell-compatible `decision`, plus WASM-only `modify_args` with `args`);
- **`zhuye-tool`**: `describe() -> string` (returns the tool declaration JSON) + `invoke(args) -> result<string, string>` (returns JSON `ToolOutput` with `content` and `is_error`; `metadata` defaults to `{}` and `elapsed_ms` is timed by the host if omitted);
- **`@0.2.0` stateful `host-context`**: additionally imports `get-config()` (reads merged defaults + validated `[plugins.config.<name>]` JSON, with `sensitive` fields unredacted) and `state-get` / `state-set` / `state-delete` (bounded in-memory cross-turn KV up to 64 keys / 64 KiB shared between hooks and tools in the same plugin).

**Versioning policy**:
- During `@0.x`, additive evolution is allowed (new worlds / new optional exports); breaking changes bump the major version while keeping old world files coexisting;
- `@0.1.0` stateless components remain seamlessly backward compatible; unknown major versions fail with an explicit error (no panic, no silent downgrade);
- Sandbox constraints stay unchanged: beyond `@0.2.0` `host-context` (`get-config` and in-memory KV), components have **no filesystem, no network, and no environment variable** access.

The ABI deliberately picks **JSON strings**: dynamic-language authors need not generate strongly typed bindings.

### 4.2 Minimal Rust component

```
my-wasm-plugin/
├── Cargo.toml          # standalone project (add an empty [workspace] table to keep out of the main workspace by accident)
└── src/lib.rs
```

```toml
[package]
name = "my-hook"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = "0.40"

[workspace]
```

```rust
wit_bindgen::generate!({
    // path points to the repository's WIT contract directory (crates/resources/wasm/wit or its v0.2.0 subdir); copy the same structure for standalone distribution
    path: "path/to/crates/resources/wasm/wit",
    world: "zhuye:plugin/zhuye-hook@0.1.0",
});

struct MyHook;

impl Guest for MyHook {
    fn handle(event: String) -> Result<String, String> {
        Ok("{\"decision\":\"deny\",\"reason\":\"Weekend writes are blocked\"}".to_string())
    }
}

export!(MyHook);
```

Build and declare:

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
# artifact target/wasm32-wasip2/release/my-hook.wasm → drop it into the plugin's bin/
```

```toml
# plugin.toml
[[wasm_tools]]
path = "bin/my-tool.wasm"
name = "my_tool"
```

```json
// hooks.json entry (in a command object, use the wasm field instead of command)
{ "type": "wasm", "wasm": "${PLUGIN_ROOT}/bin/my-hook.wasm", "timeout": 10 }
```

### 4.3 Other languages

| Language | Toolchain | Maturity |
|---|---|---|
| Rust | wit-bindgen 0.40 (`wasm32-wasip2` target, pinned below) | production-ready (verified by this repo) |
| TypeScript / JS | jco (componentize-js) | interface-compatible, not verified by this repo |
| Python | componentize-py | interface-compatible, not verified by this repo |
| Go | tinygo + wasm-tools | interface-compatible, not verified by this repo |

The contract is language-agnostic — any language that can produce a **component-model `.wasm`** can participate; `zhuye plugin new` scaffolding is not implemented yet, so build manually with `wasm32-wasip2` per §4.2.

### 4.4 Security, timeouts & toolchain matrix (must understand)

- **Deterministic timeouts**: each exported call defaults to 30s (epoch interrupt force-truncates, overridable via `timeout` in hooks.json); timeout → hook **Deny** / tool `is_error = true` (fail-closed).
- **Sandbox boundary**: components get no filesystem, no network, no environment variables, and no host capabilities beyond the clock and `@0.2.0` `host-context` config/in-memory KV (for IO use an MCP server or a shell hook).
- **Permission baseline**: WASM tools share the MCP baseline — declaring `Auto` has no effect; everything is `Prompt` (user approval required before a call).
- **Decision fail-closed**: component returns `Err` / trap / timeout / invalid JSON / non-object JSON → **Deny** (valid JSON objects omitting `action` / `decision` default to **`Allow`**).
- **Pinned toolchain matrix**: host `wasmtime 36.0.24` (`wasmtime-wasi 36.0.24`) ↔ guest `wit-bindgen 0.40` (producing `wasi 0.2.3` components). The component model's WASI interface minor versions must match exactly; upgrades require host and component together.

---

## 5. Debugging

### 5.1 Plugin not taking effect?

Check in order:

1. `zhuye plugin list` — is the id listed, is `enabled` true;
2. does `[plugins].enabled_plugins` in `~/.zhuye/config.toml` contain the
   full `name@marketplace` name;
3. search stderr for `plugin`-related warnings (a single capability
   failure does not block the others);
4. the `<name>` part of the plugin id comes from the manifest's `name`
   field; the directory name may differ (precedent: directory `plugin-demo`
   has manifest `name = "demo"`, enable with `demo@inline`); declared paths
   must exist (reserved paths warn without blocking);
5. WASM: built by `scripts/build_plugin_demo_wasm.sh` in `ZhuYe-Plugins` into
   `bin/`; a load failure reports an explicit
   RegisterError.

### 5.2 Common errors quick reference

| Symptom | Cause |
|---|---|
| Typing `/demo:hello` expands nothing | the command name is missing the plugin prefix; or the plugin is not enabled |
| a hook Denies every time but the script looks fine | non-JSON / non-zero exit is fail-closed; run the script by hand first and check output and exit code |
| MCP tools don't appear | the server failed to start (stdio init timeout / command not found); check stderr warnings |
| a WASM tool fails to load | not a zhuye world / toolchain matrix mismatch / corrupt file; explicit error at mount time |
| a SKILL.md is degraded | the frontmatter is missing `name` / `description` |

### 5.3 Local development workflow (install is a cache copy)

A local install **copies** the plugin directory into
`~/.zhuye/plugins/cache/inline/<name>/<version>/`; after installation it
is decoupled from the working directory — editing files in the source
directory does **not** take effect automatically. Two iteration styles:

```bash
# Style A (recommended): reinstall after every change, uninstall the old one first, then install the new
zhuye plugin uninstall my-first@inline --yes
zhuye plugin install ./my-first-plugin

# Style B (fast): edit files in the cache directly; command bodies are read from disk on every expansion
vi ~/.zhuye/plugins/cache/inline/my-first/0.1.0/commands/hello.md
```

Note: repeating `install` for the same `id@scope` reports "already
installed"; uninstall first, or bump the `version` / change the scope and
install again. Changes to `plugin.toml`, `hooks.json`, and capability
directory structure must go through Style A to reinstall (editing files
inside the cache directly only works for pure body content).

---

## 6. Publishing to a Marketplace

A marketplace = a `.claude-plugin/marketplace.json` (JSON) in one repo,
listing multiple plugin entries and their sources:

```json
{
  "name": "my-tools",
  "owner": { "name": "me", "url": "https://example.com" },
  "plugins": [
    {
      "name": "my-formatter",
      "description": "Formatting plugin",
      "source": { "source": "github", "repo": "me/my-formatter", "ref": "v1" },
      "category": "devtools"
    }
  ]
}
```

On the user side:

```bash
zhuye plugin marketplace add my-tools --from github --repo me/my-tools
zhuye plugin install my-formatter@my-tools
zhuye plugin enable my-formatter@my-tools
```

Sources support five kinds: `github` / `git` / `url` / `file` /
`directory` (removing a `directory` marketplace clears registered cache
metadata and preserves your source directory; see
[`marketplace.en.md`](marketplace.en.md)).

### 6.1 Standalone plugins shipped from `ZhuYe-Plugins`: direct install

Standalone plugins (`shell`, `kms`, `git-tools`, `computer-use`, `memory-distill`, `code-search`, `browser`, `plugin-demo`, plus Desktop-only `remote-connect`) live in [**Asketisch/ZhuYe-Plugins**](https://github.com/Asketisch/ZhuYe-Plugins). They are packaged by `scripts/package_plugin.sh` in `ZhuYe-Plugins` as `zhuye-plugin-<name>-<ver>-<triple>.tar.gz` (or `any` for platform-independent WASM/declarative plugins), released independently per `<plugin>-v<ver>` tag with `SHA256SUMS.txt`, and indexed by the floating `catalog` release's `plugins-index.json`. Users do not have to pass `--repo` or pick platform files by hand:

```bash
zhuye plugin install-release shell                                  # defaults to Asketisch/ZhuYe-Plugins catalog index
zhuye plugin install-release shell --tag shell-v0.1.0 --triple x86_64-unknown-linux-gnu
```

Asset selection, host compatibility filtering (CLI rejects Desktop-only packages whose `hosts` exclude `"cli"`), download, and verification live in the engine crate (`zhuye_plugin::release`): stable releases win over prereleases, and the archive **must** verify against `SHA256SUMS.txt` of the same Release.

---

## 7. Testing advice (for plugin authors)

For the Rust part of a plugin repo:

- use **property-based tests** (`proptest`) for pure functions (argument
  substitution, state machines, parsers) to explore the blind spots of
  hand-written cases — `protocol` / `tools` /
  `compact` in this repo each have ready-made examples
  (`mod proptests`);
- coverage via `cargo llvm-cov --summary-only` (baseline 80%+);
- write **positive and negative cases** per the §3.4 decision-field
  table for hook decision JSON (invalid JSON / non-zero exit / timeout →
  fail-closed `Deny`; valid JSON object without `decision` defaults to
  `Allow`).

## 8. Version compatibility notes

- **Wire protocol v0 is frozen**: only additive evolution between the
  engine and SDKs / clients; old plugins and old clients are not broken
  by new capabilities.
- **Plugin manifests are backward compatible**: older ZhuYe silently
  ignores new fields (e.g. `[[wasm_tools]]`); your plugin is safe on
  both old and new versions.
- **Pinned WASM toolchain matrix** (`wasmtime 36.0.24` ↔ `wit-bindgen 0.40`, see §4.4): host upgrades are declared in sync; build your components against the pinned versions.
- **`user_config`**: declared config is injected by the host via
  `[plugins.config.<name>]` (ShellHook and plugin MCP servers through
  `ZHUYE_PLUGIN_CONFIG_JSON`; `@0.2.0` WASM components through
  `get-config()`), with field type / bounds validated by the host;
  unset keys fall back to `default` (note `sensitive = true` values are
  passed unredacted to these plugin handlers).
- **Controlled UI slots (`[ui_hints]`)**: `plugin.toml` (or `RuntimePlugin::ui_hints()`) may declare `[[ui_hints.entries]]` bound strictly to predefined host desktop slots (`slot = "extension_center"` / `"composer_menu"` / `"telemetry_tab"`), specifying `id`, `slot`, `label`, and optional `description` / `command`. Arbitrary UI injection is not permitted.
- **Generation-isolated hot reload**: `reload_plugins_v2` defaults to `PluginReloadMode::DeferredForActiveSessions` with `SessionGenerationState` staging in `plugin`. The core session loop calls `begin_session_turn` / `finish_session_turn` at turn start / finish through `SessionTurnLifecycle` (`PluginTurnLifecycleHook` in `session`): a session mid-turn stays pinned to its old generation, and a pending hot reload is applied only once that session has no turn in flight and all sessions are idle.
- **In-process `RuntimePlugin` extensions**: alongside tools, hooks, and background tasks, `PluginContributions` also supports `PromptSectionContributor` (frozen/dynamic system prompt sections), `LlmTrafficTransform` (bidirectional outbound/stream transforms with `StreamDeltaUnmasker`), `InteractionSource` (pending interaction hydration, e.g. `PlanModePlugin`), `GoalSnapshotSource` (read-only goal snapshot, e.g. `GoalModePlugin`), protocol `OpHandler` hooks, and `PromptCacheInvalidator` / `prompt_tool_descriptions`; `bundled_plugin_enabled_with_profile` evaluates enablement uniformly across `[plugins].profile` (`standard` / `pure`).

---

## 9. References and samples

- Reference manual (field level): [`overview.en.md`](overview.en.md)
- Marketplace publishing: [`marketplace.en.md`](marketplace.en.md)
- Complete sample plugin: [Asketisch/ZhuYe-Plugins `plugin-demo`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/plugins/plugin-demo) (five directory-declared
  capabilities + a WASM component, built via `scripts/build_plugin_demo_wasm.sh` in `ZhuYe-Plugins`)
- WASM contract: [`@0.1.0 plugin.wit`](../../crates/resources/wasm/wit/plugin.wit) · [`@0.2.0 plugin.wit`](../../crates/resources/wasm/wit/v0.2.0/plugin.wit) (spec and versioning policy in §4 above)
- Authoritative hook decision protocol: [`crates/abilities/hooks/src/shell.rs`](../../crates/abilities/hooks/src/shell.rs)
