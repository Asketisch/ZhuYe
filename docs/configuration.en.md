# Configuration & Environment

<p align="center">  <a href="configuration.md">中文</a> · <b>English</b>  </p>

> Configuration files, hot reload, and environment variables. Field
> definitions for the full config schema live in
> [`zhuye-config`](../crates/resources/zhuye-config/src/schema/mod.rs).

## Configuration File

Tool execution journaling is best-effort by default. Set
`[tool_journal]` `strict = true` to require a supported recorder and a successful
start record before tools that are not explicitly read-only execute. A successful
write flushes the process buffer but does not guarantee durability after power loss.
On recovery, `tool_execution_uncertain` reports unresolved executions; they are
not automatically retried. Side channels do not write session records, so strict
mode rejects their tools unless they explicitly declare themselves read-only.

Config lives in `~/.zhuye/config.toml`; `ZHUYE_HOME` relocates the whole
directory:

```toml
[active]
group = "openai"                   # active model group id (the id in the model group array)

[[model_group]]                    # model groups — the only model entry point
id = "openai"                       # group id = model spec prefix (<id>/<model>) and
                                   # the credential pool name. Required, unique, must not
                                   # contain '/', and must not collide with the reserved
                                   # name `mock` — violating groups are skipped with a
                                   # warning instead of breaking the rest of the config
label = "OpenAI"                    # display name (defaults to the id)
endpoint = "openai"                 # wire format: openai | anthropic | ollama | google
api_key = ""                        # endpoints without auth can stay empty
base_url = "https://api.kilo.ai/api/gateway"
model = "free"                      # free model: one is picked from the catalog at runtime
temperature = 0.3
max_tokens = 4096
timeout_secs = 300                  # HTTP timeout: connect + **read-idle** two-layer
                                    # (reset on every byte). Not the total request
                                    # duration — a legitimate long stream is not cut
                                    # short; only a connection with no bytes for that
                                    # long is dropped

[routing]
max_attempts = 10                   # total attempt ceiling for one model call
                                    # (default 10 = 1 initial + up to 9 automatic
                                    # retries). Transient errors (network /
                                    # SSE disconnect / 5xx / 429) retry inside
                                    # the engine until the budget burns out
strategy = "sticky"                 # credential/model scheduling: sticky | rotate | usage | expiry_first
intent_routing = false              # true = lightweight intent tiering on the first turn input

[model]
context_window = 128000             # max context length of the model (tokens); the
                                    # adaptive output budget and compaction
                                    # thresholds follow it. Private endpoints /
                                    # new models can also be configured per-model
                                    # via the [context_windows] table:
                                    # [context_windows]
                                    # "MiniMax-M3" = 1000000
reasoning_effort = "high"           # thinking effort: low|medium|high|max|ultra.
                                    # It is clamped per model family before hitting
                                    # the wire — qwen up to high, deepseek up to
                                    # max, OpenAI (gpt-5 / o series) up to ultra
```

Groups with `endpoint = "anthropic"` also support keyless local gateways
(`api_key = ""` plus an explicit `base_url`, e.g. LM Studio). Groups with
`endpoint = "google"` speak the Google AI (Gemini) wire format
(`streamGenerateContent`): the official endpoint authenticates via
`x-goog-api-key`, third-party Gemini-compatible gateways (explicit
`base_url`) via Bearer. Groups with `endpoint = "ollama"` additionally
accept the local-inference-only fields `keep_alive_secs` / `num_ctx` /
`num_gpu`.

## Persona / user preferences (`[active].persona`)

`[active].persona` (default on; explicit `false` disables it) controls the
personalization injection:

```toml
[active]
persona = true                   # false = do not read persona.toml / preferences.json
```

A **persona profile** (the user's explicit declaration written for the agent)
lives in `<workspace>/.zhuye/persona.toml` or `~/.zhuye/persona.toml`
(workspace first; the local scope overrides the global one):

```toml
name = "ZhuYe"
voice = "concise and direct"
principles = ["never fabricate facts"]
soul = "free-form extra body"
```

It is injected as the `## Persona` system-prompt section (before
`## Plan Mode` / `## Agent Memory`).

**User preferences** are learned by the model through the built-in
`preference` tool and stored in `$ZHUYE_HOME/preferences.json`
(`{"prefs": {"<key>": {value, observations, status, evidence}}}`). A learned
preference stays `pending` and is **not injected** until the user confirms it
with `zhuye preference accept <key>`; from the next turn on it is injected as
the `## 用户偏好(从使用中学习,已确认)` section. `reject` stops learning that
key; `forget` deletes it; a changed value automatically returns to pending.
The injection side re-reads the files every turn (cross-process CLI changes
are visible immediately) and participates in prompt-snapshot freshness
checks, so session-written memory / accepted preferences are never masked by
the bytes frozen at the first call.

## Prompt cache warming (`[cache_warming]`)

During idle periods / within a turn, a cheap replay refreshes the provider
prompt cache TTL (off by default — warming is the engine spending money on its
own initiative, so it must be opted into). All fields are optional and fall
back to engine defaults:

```toml
[cache_warming]
enabled = true                   # default false
min_expected_savings_usd = 0.05  # skip warming when expected savings (USD) is below this
idle_probability = 0.15          # idle continuation probability (always 1.0 within a turn)
ttl_secs = 300                   # cache TTL override; defaults to the minimum
                                 # TTL across the request's breakpoints
                                 # (default config = 1h, ZHUYE_CACHE_TTL adjustable)
min_context_tokens = 1024        # skip warming below this size
refresh_margin_secs = 10         # trigger at TTL - margin (≈ 90% of TTL)
max_idle_window_secs = 1800      # longest idle warming window (30 minutes)
max_turn_window_secs = 3600      # longest in-turn warming window (60 minutes)
# force = true                   # test escape hatch: skip pricing/hit-observation
                                 # gating (with the mock provider; do not enable in production)
```

Semantics: the decision consumes the **real hit receipt** of the previous
request (skipped automatically when the provider has no cache behavior); the
state is visible via the `cache_warming` event (`warm_cached_tokens` can be
checked against later `token_count.cached_tokens` to verify the benefit);
warming spend counts toward the quota window and telemetry (synthetic marker)
but not the session token budget, and is not written to rollout. Requests with
explicit Anthropic thinking (`budget_tokens`) cannot be replayed for warming
(the API requires `max_tokens > budget_tokens`). Hot reload: editing this
section takes effect immediately (disabling cancels in-flight warming).

## Tool result budget ([tool_results])

The host event keeps the tool's raw result; the text entering the model and
the session record is capped at 12 KiB, with the overflow saved to the
workspace spill directory by default and a `read` path provided. The config
can set a lower inline threshold and preview size; with `persist = false` the
full text is not saved — head and tail are kept and the middle truncated.

```toml
[tool_results]
max_inline_bytes = 8000
preview_chars = 2000
persist = true
emit_locator = true              # attach thread-scoped SpillLocator handles for fetch_artifact ranged reads
```

## Tool execution journaling ([tool_journal])

By default tool execution start and terminal states are written to the
session record best-effort. Set `strict = true` to require tools that are not
explicitly read-only to persist a successful start record before executing; a
missing recorder or a failed write rejects execution. A record is only
guaranteed flushed from the process buffer after a successful write, not
durable against power loss. On recovery, unresolved executions are reported
via the `tool_execution_uncertain` event and never retried automatically.
Side channels do not write session records by design, so strict mode rejects
their non-read-only tools.

```toml
[tool_journal]
strict = true
```

## Sandbox & Outbound Network Control ([sandbox])

Applies to both OS-level process sandboxing (macOS Seatbelt / Linux Landlock) and in-process network tools:

```toml
[sandbox]
# os_level = true                 # unset inherits host/CLI baseline; false = explicitly disable
writable_dirs = []                # extra writable paths outside the workspace
allow_network = false             # network access disabled by default
network_allowlist = []            # when allow_network = true and non-empty, enforce allowed outbound domains
strict_network = false            # true = fail-closed on bash if OS sandbox cannot enforce domain allowlists natively
# protect_git = true              # None allows writes under FullAccess; Some(true) always keeps existing .git read-only
```

## Model Catalog Discovery ([model_discovery])

Controls dynamic `model = "free"` selection and compliance filtering:

```toml
[model_discovery]
enabled = true
timeout_secs = 20
prefer = "code"                   # substring preference (soft preference, not a hard filter)
always_free = ["union-alpha", "big-pickle"]
free_id_patterns = ["-free", ":free", "/free"]
tos_avoid = false                 # true = filter out free pools whose ToS permit training/review on inputs
```

## MCP Servers & PKCE OAuth ([mcp_servers.<name>])

Remote HTTP / SSE MCP servers support automatic OAuth metadata discovery and browser-based PKCE login:

```toml
[mcp_servers.my-http]
type = "http"
url = "https://mcp.example.com/mcp"

[mcp_servers.my-http.oauth]
# token = "..."                   # highest-priority static bearer token
# token_env = "MY_MCP_TOKEN"      # load bearer token from an environment variable
grant_type = "authorization_code" # client_credentials (default) | refresh_token | authorization_code
client_id = "<client-id>"
scope = "mcp:tools"
# When authorization_url / token_url are omitted, endpoints are discovered via RFC 9728 and RFC 8414
```

`authorization_code` uses PKCE S256, `LoopbackAuthServer` (ephemeral `127.0.0.1:0` listener), and `zhuye-secrets` encrypted token persistence with refresh write-back; the host application launches the browser UI.

## Plugin v2 plugin configuration ([plugins.config.<name>])

All plugins (including built-in in-process `RuntimePlugin`s and external
directory / WASM `@0.2.0` plugins) take parameters in
`[plugins.config.<plugin_name>]`, injected by the host combining the manifest
`[user_config]` defaults and validation rules; disable any default-on plugin
via `[plugins].disabled_plugins`:

```toml
[plugins]
disabled_plugins = [] # e.g. ["model-routing"] to turn off auto model switching and models.dev refresh entirely

[plugins.config.model-routing]
auto_tier = true
hysteresis = 2
fallbacks = ["anthropic/claude-sonnet-4"]
quota_tracking = true
models_dev_refresh = true

[plugins.config.model-routing.tiers]
cheap = "openai/gpt-4o-mini"
standard = "openai/gpt-5"
flagship = "anthropic/claude-opus-4"
```

The legacy `[routing.main]` (`fallbacks` / `complexity`) is bridged
automatically as the `model-routing` base; explicit
`[plugins.config.model-routing]` fields take precedence. The other default
in-process `RuntimePlugin`s also accept `[plugins.config.<name>]` settings
(and any of them can be unloaded via `[plugins].disabled_plugins`):

```toml
[plugins.config.privacy-masking]
enabled = true
mask_secrets = true
mask_pii = true
ignore_loopback_ip = true         # keep 127.0.0.1 / 0.0.0.0 loopback URLs unmasked
block_unmasked_leak = true        # fail-closed block if unmasked high-risk secrets remain outbound
allowlist = []

[plugins.config.deliverables]
include_diff_preview = true
max_files = 64
max_preview_bytes = 2048

[plugins.config.turn-meter]
warn_ratio = 0.80
show_always = true

[plugins.config.harness-profile]
profile = "balanced"              # balanced (default) | minimal | strict

[plugins.config.background-watch]
auto_wake_on_finish = true
include_failed = true
default_wait_timeout_ms = 120000
kill_tool_enabled = true

[plugins.config.arena]
default_models = []               # default candidate models for arena_compare
```

## Migrating from v1 configs

The v1 fixed sections `[anthropic]` / `[openai]` / `[ollama]` are **still
readable** — loading migrates them into equivalent model groups, and writing
back emits only the new format:

| Old config | New config |
|---|---|
| `[anthropic]` | model group `id = "anthropic"` / `endpoint = "anthropic"` |
| `[openai]` | model group `id = "openai"` / `endpoint = "openai"` |
| `[ollama]` | model group `id = "ollama"` / `endpoint = "ollama"` |
| `[active].provider` | `[active].group` |
| `[[<section>.credentials]]` | in-group `[[model_group.credentials]]` |

`api_key` / `base_url` / `model` / `temperature` / `max_tokens` /
`timeout_secs` / `credentials` carry over unchanged; `[openai].responses_api`
and `[ollama].keep_alive_secs` / `num_ctx` / `num_gpu` land on the group with
the same names.

The sub-agent endpoint section is renamed in step: `[subagent_providers]` →
`[subagent_models]` (the old section name is still readable; writing emits
only the new name).

The migration is **idempotent**: a config already in the new format loads
without any change (no duplicate groups are appended, and an existing group
with the same id is never overwritten — the group wins). Legacy section data
never shows up in the written output.

## Turn scheduling ([turn_scheduling])

Turns in a session run concurrently by default and may share a workspace. Set
`serial = true` to queue user inputs in arrival order and rebuild history after
the previous turn exits. Approval and question responses remain responsive;
interrupt and shutdown abort queued inputs. This setting applies to new
sessions. Remove it or set it to `false` to restore concurrent scheduling.

```toml
[turn_scheduling]
serial = true
```

## Task-tree budget ([task_budget])

Disabled unless configured. Each root turn creates a ledger shared by its
subagents. Model attempts, summaries and cache warming reserve estimated tokens
before dispatch and settle reported usage afterward. A request without a usage
receipt is recorded separately using its estimate. Estimates can be inaccurate,
so a single call may exceed the limit; this is not an exact billing cap.
`final_answer_tokens` reserves capacity for a final answer, provided there is
also enough room for its input. The deadline starts at the root turn, and the
dispatch limit counts successful subagent launches. Costs are statistics only.
`task_budget_snapshot` events are point-in-time views of the shared ledger;
do not sum snapshots with the same `task_id`.

```toml
[task_budget]
total_tokens = 100000
deadline_seconds = 1800
subagent_dispatches = 8
final_answer_tokens = 8000
```

## Provenance and dynamic context

Tool results identify workspace, external, subagent or tool-output origins; the
source key is hashed rather than exposing paths or addresses. The default
`observe` mode tracks taint without changing existing prompt-guard decisions.
`enforce` can block later suspicious output from a tainted source; `off`
disables tracking. The CLI and Rust builder reject session startup when an explicit
mode is unknown. Rust hosts can set `AgentConfig.provenance_mode` with the facade's
`ProvenanceMode` enum. Provenance does not replace permissions, approval or sandboxing.

With `[dynamic_context] enabled = true`, memory and todos are removed from the
stable system prefix and appended as versioned context. An update is added only
when content changes or compaction removes it; recovery restores the latest
todo state. This remains disabled by default pending real-task evaluation.

```toml
[provenance]
mode = "observe"

[dynamic_context]
enabled = false
```

## How the active group is resolved

1. env `ZHUYE_PROVIDER` (explicit override, kept for compatibility);
2. env `ZHUYE_MODEL` shaped like `mock` / `mock/...` (offline mock special case);
3. TOML `[active].group`;
4. the prefix of env `ZHUYE_MODEL`, when it is a **known group id**;
5. the first group that has usable credentials;
6. none → no model configured.

Model-name prefixes are stripped only for group ids declared in the config
plus `mock` — real model names (e.g. `spark-2/qwen3.8-27b-nvfp4`) are kept
verbatim.

Env fallbacks are kept for the fixed group ids only: `ANTHROPIC_API_KEY`
for `anthropic`, `OPENAI_API_KEY` for `openai`, `OLLAMA_HOST` +
`OLLAMA_API_KEY` for `ollama`, and `GEMINI_API_KEY` (falling back to
`GOOGLE_API_KEY`) for `google`. Other groups never read env — a third-party
gateway swallowing `OPENAI_API_KEY` is harder to diagnose than a missing key.

Hot reload, cooldown failover, `model = "free"` catalog discovery and
`zhuye models list --provider <group-id>` all work on model groups.
Anthropic-format endpoints (including gateways) support catalog fetching
(`GET {base}/v1/models`).

No process restart after edits — the config watcher hot-reloads.

## Tool Control (three layers)

There are three orthogonal "off" entries, from coarse to fine (see
[features.md](features.md) "Three-Layer Tool Control" for details):

```toml
[plugins]
enabled_plugins  = ["git-tools@inline"]   # authoritative enable list (name@marketplace)
disabled_plugins = ["web-search@inline"]  # explicit disable of gated plugins (see below)

[active]
tools             = []                    # allowlist: non-empty intersects the LLM-visible set
disallowed_tools  = ["web_search"]        # blocklist: excludes from the LLM-visible set
```

| Layer | Entry | Effect |
|---|---|---|
| Assembly · registration gate | `[plugins].disabled_plugins` | **Plugin-level**: gated-plugin tools (web-search / notebook, on by default) are **not registered** — `tool_search` cannot find them, calls get tool not found. Equivalent command: `zhuye plugin disable <id>` |
| Definition · visibility filter | `[active] tools` / `disallowed_tools` | **Tool-name-level**: the tool stays registered but is invisible to the LLM (composable with `.zhuye/agents/*.md` frontmatter) |
| Execution · approval | permission rules / floors | **Operation-level**: decides whether a call may run |

The gated-plugin enable judgment is **not hot-reloaded** (unlike plugin
mounting); restart the session after changing it.

## Environment Variables

| Variable | Purpose |
|------|--------|
| `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` | credential fallback (only for the `openai` / `anthropic` groups) |
| `OLLAMA_HOST` / `OLLAMA_API_KEY` | credential fallback (only for the `ollama` group) |
| `GEMINI_API_KEY` / `GOOGLE_API_KEY` | credential fallback (only for the `google` group; the former wins) |
| `ZHUYE_MODEL` | overrides the model spec; `=mock` for offline runs |
| `ZHUYE_PROVIDER` | overrides the active model group id |
| `ZHUYE_HOME` | data directory, defaults to `~/.zhuye` |
| `ZHUYE_BIN` | where the SDKs find the `zhuye` binary (resolution order: `options.bin` → `ZHUYE_BIN` → bundled binary → PATH, see [sdk.md](sdk.md)) |
| `ZHUYE_MEMORY_BACKEND` | memory backend: default `markdown` (MEMORY.md file + BM25 section search); `=sqlite` enables the entry version store (`memory.db` + FTS5, MEMORY.md degrades to an editable projection; first open auto-imports existing content idempotently). In sqlite mode, compaction solidification and background file tidy are disabled for now (automatic writes pending M5b via the persistent queue); new notes carry workspace ownership, and legacy unowned notes stop participating in cross-project recall |
| `ZHUYE_MODELS_DEV_REFRESH` | models.dev community catalog background refresh switch: on by default (exec/serve refresh it in the background on a 24h TTL at startup, detached); `=0` disables. Mock models always skip it (offline, zero network) |
| `RUST_LOG` | log filter, default `warn,zhuye=info` |

Other environment variables are scattered across crates; search the
source for the `ZHUYE_` prefix.
