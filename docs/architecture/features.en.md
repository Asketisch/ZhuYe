# Capabilities

<p align="center">  <a href="features.md">中文</a> · <b>English</b>  </p>

> This document is ZhuYe's capability overview and known boundaries, with
> every item annotated by "enabled by default / requires configuration /
> requires a plugin". For quick start, see the root
> [README.en.md](../../README.en.md); for how the engine is built internally, see
> [architecture.en.md](architecture.en.md); for field-level specs of tools and
> hooks, see [tools-and-hooks.en.md](../specs/tools-and-hooks.en.md).

## Three Ways to Embed (default)

The same Rust engine has three usage modes, all **available by default**; which one you pick depends on
your host:

| Mode | Entry | Notes |
|------|-------|------|
| In-process linking | `zhuye` library facade | `Zhuye::builder(model).workspace(".").build()?` + `Submission::user_input`, driving it directly inside the host process; suitable for embedding the agent as a module |
| Headless single turn | `zhuye exec` | Runs one turn and exits; events as JSONL on stdout, tracing on stderr, so `zhuye exec | jq` stays free of log noise |
| Long-running session | `zhuye serve` | stdio JSONL protocol entry; the Python / TypeScript SDKs are both built on it, supporting multi-turn shared state, remote tool replies, approval interactions, and more |

For offline development, the examples and e2e use `ZHUYE_MODEL=mock` to skip real LLM network calls, so
it runs without an API key.

## Tools Stay in Your Own Process (default)

Functions you write in Python or TypeScript do not need to be rewritten in Rust. Register a name and an
argument schema, and when the model wants to use it, the engine sends the request back to your process
via the serve protocol; after the function runs, the result is sent back. Built-in / MCP / remote tools
all go through the same `ToolExecutionQueue`.

## Core Built-in Tools (default)

The engine ships with **22 unconditional core built-in tools plus 3 gated plugin tools** (a single
registration list in `zhuye-tools`, shared by the exec / serve / lib facade paths):

Unconditional (22):

`echo`, `bash`, `background_status`, `read`, `write`, `edit`, `delete_file`, `grep`, `glob`,
`EnterWorktree`, `ExitWorktree`, `ast`, `web_fetch`,
`ask_user_question`, `ask_user`, `request_human_input`, `tool_search`, `image_view`,
`brief`, `get_context_remaining`, `checkpoint`, `rewind` (`EnterPlanMode`, `ExitPlanMode`, and `PlanWrite` moved into the default-ON `plan-mode` bundled plugin and can be disabled via `[plugins].disabled_plugins` or `--plugin-profile pure`).

Gated plugin tools (default state noted below; can be disabled wholesale — see "Three-Layer Tool
Control" below):

- `web_search` — the `web-search` plugin (Brave Search API; key via the `[web_search]` section,
  Auto approval; on by default);
- `notebook_edit` — the `notebook` plugin (Jupyter cell-level editing, integrated with the
  read_before_edit hook; on by default);
- `deferred_call` — the `tool-defer` plugin (directory announcement + on-demand forwarding for MCP
  tools; the queue expands it into the real call before dispatch; off by default).

Note: this is the **core registration list, not the full set** — orchestration, cron, and plugins can
register more tools. The tool schema sent to the LLM is trimmed by PreLoop (see architecture.md §5);
unregistered or trimmed tools never enter the prompt. `bash` runs in the OS sandbox by default (see
"Security Gates").

## Three-Layer Tool Control

There are three orthogonal "off" entries, from coarse to fine:

| Layer | Entry | Effect |
|---|---|---|
| Assembly · registration gate | `[plugins].disabled_plugins` (plugin-level) | The tool is **not registered**: `tool_search` cannot find it, calls get tool not found; this is how the default-on gated plugins (web-search / notebook) are turned off |
| Definition · visibility filter | `[active] tools` / `[active].disallowed_tools` (tool-name-level) | The tool stays registered but is **invisible to the LLM** (allowlist ∩ / blocklist ∪, composable with agent-file frontmatter) |
| Execution · approval | permission rules / floors (operation-level) | Decides whether a call may run; `bash` defaults to Prompt, `web_search` to Auto |

The gated/bundled plugin enable judgment and default table (`BUNDLED_PLUGIN_DEFAULTS`, **23 entries** total; `bundled_plugin_enabled_with_profile`: explicit disable > explicit enable > `profile == Pure` disables non-whitelisted defaults > default) live in `zhuye-plugin`. Setting `[plugins].profile = "pure"` (or CLI `--plugin-profile pure`) strips default non-base plugins cleanly back to core loop + core tools + skills + MCP + hooks unless explicitly listed in `enabled_plugins` / `--plugin`. Switching gated tool/hook plugins requires a session restart, whereas the **16** default in-process `RuntimePlugin`s (including `plan-mode`, `goal-mode`, and `smart-prompt`) hot-reload via `reload_plugins_v2`.

## Form Judgment (main loop vs plugin)

The full rubric referenced by item 1 of the root [AGENTS.md](../../AGENTS.md) development checklist
lives in this section: **before implementing any feature work** (new capability, extension /
behavior change of an existing capability, or a bug fix that introduces new behavior), you must
answer two questions first and record the answers in the commit message or PR description:

- **Question 1: is it part of the main loop?** Is the capability an engine mechanism required by
  the Submission consumption → StateGraph (PreLoop → ModelCall → ToolExec → CheckStop) flow
  (protocol Op/EventMsg/Item, state transitions, approval and permissions, persistence replay,
  context governance, ToolExecutionQueue)? The only two exceptions allowed to be built-in outside
  the main loop are: primitives required by the SDK facade, and performance-critical generic tools
  (precedent: multi-agent orchestration, see "Five Orchestration Primitives" below);
- **Question 2: can it live in a plugin?** Plugin capability slots: commands / sub-agents /
  hooks / skills / MCP servers / WASM tools (manifest authority in
  `crates/resources/zhuye-plugin/src/manifest.rs`; see
  [dev-guide.en.md](../plugins/dev-guide.en.md) for the dev guide).

Decision matrix:

| Q1 (main loop?) | Q2 (slot can carry it?) | Form |
|---|---|---|
| Yes (or one of the two built-in exceptions) | — | Built-in, rationale in the commit / PR |
| No | Yes | **Must be a plugin** (external integration / domain-specific / toggleable / third-party customizable); precedent: `zhuye-computer-use` / `zhuye-shell` / `zhuye-git-tools` / `zhuye-kms` mounted as `plugins/*` capability cores, not in the SDK facade |
| No | Yes, but the original tool name / approval / default behavior must be preserved (zero impact on external usage) | **Gated plugin**: capability core stays in an engine crate, registration gated by the plugin's enabled state (single source of truth `zhuye-plugin::bundled_plugin_enabled`, default table `BUNDLED_PLUGIN_DEFAULTS`); precedent: `goal-queue`, `web-search`, `notebook`, `verify-hooks`, `lsp` |
| No | No (needs engine-internal state) | goal-queue-style engine-side special assembly, or extend the plugin system first; the rationale must be stated |

When in doubt, build a plugin first.

## Form Judgment Conclusions (Non-Pluginized Capabilities)

Tool-batch ordering, execution journaling, turn scheduling, task-tree budgets
and context provenance are general execution guarantees that must coordinate
with the runtime queue, persistence and cancellation. Domain tasks and business
acceptance remain with hosts, hooks or plugins. Serial turns, strict journaling,
task budgets and dynamic context can be disabled through configuration;
provenance can be set to `off`. Explicitly configured isolation fails closed;
removing isolation configuration restores the shared workspace.

Sub-agent continuation is a built-in orchestration primitive: pass a completed
session's `session_id` and a new `prompt` to the same `call_<role>` tool to
retain its history and workspace. Concurrent follow-ups and role mismatches are
rejected. Sessions live in the parent factory's process, with at most 64 retained;
evicted sessions and sessions from an earlier process cannot be continued. Each
follow-up is charged to the current task-tree budget.

Per the root AGENTS.md "form judgment (main loop vs plugin)" iron rule, the
capabilities **kept built-in** and why:

- File family / bash family / ask_user family / `tool_search` /
  `get_context_remaining` — main-loop essentials (StateGraph flow, approval
  side-channel, context governance depend on them directly; the Plan-mode trio, Goal self-verified loop, and smart prompt selection have been extracted into the default-ON `plan-mode`, `goal-mode`, and `smart-prompt` plugins);
- `checkpoint` / `rewind` / worktree tools — depend on the engine recorder and
  rollout truncation (engine-internal state via ToolContext); the workspace-side
  snapshot already ships in the git-tools plugin — the builtin pair carries the
  conversation-rewind semantics, and the two do not mix;
- `brief` / `image_view` — pure-local generic conveniences (`image_view` returns
  a multimodal ContentBlock, which plugin tool output cannot carry);
- `ast` — heavy tree-sitter dependency; evolves via a feature gate rather than
  pluginization;
- vendor quota providers (13 built-in implementations: Aihubmix / DeepSeek / Kimi / Minimax / Moonshot / Newapi / Novita / OpenRouter / SiliconFlow / StepFun / Zenmux / ZhipuBalance / Zhipu) — in-process
  `ModelRegistry` / `QuotaTracker` machinery re-exported by the SDK facade;
- the `langfuse_tracker` hook — the plugin hook slots (shell / WASM) cannot
  carry OTLP/HTTP export; requires extending the plugin hook form first
  (on the roadmap);
- `zhuye-eval` — a standalone evaluation tool (the `zhuye-eval-score` binary),
  not an agent-runtime capability; not pluginized.

## Multiple LLM Providers (default)

Native implementations for **Anthropic, OpenAI, OpenAI Responses, Ollama, Google AI (Gemini), and `endpoint = "cursor"`** (`CursorClient`), plus an
offline `mock` (runs without a key), OAuth/multi-account credential routing, and 13 built-in quota providers. The OpenAI-compatible
interface can serve other vendors (point `base_url` at any compatible gateway), so you do not have to
write a separate native client for each one. Prompts support `default` (`PromptSelection::Default`)
or catalog-matched `auto` (`PromptSelection::Auto`) selection;
you can also configure a fallback candidate chain, so if one provider goes down it automatically
switches to the next.

## Five Orchestration Primitives (default)

Multi-agent orchestration is a built-in capability of the engine, not a plugin. Each of the five
primitives is its own crate:

| Primitive | Crate | Notes |
|------|-------|------|
| Sub-agent | `zhuye-subagent` | Sub-agent factory, concurrent in-flight ≤ 16; can use an independent model registry |
| Role discussion | `zhuye-discussion` | Multi-role discussion orchestration, message bus + convergence decision |
| Task/team | `zhuye-task` | Declarative tasks, team / squad delegation |
| Pipeline | `zhuye-pipeline` | DAG pipeline; `Abort` / `ContinueCollect` failure policies |
| Goal mode | `zhuye-goal` | After `EnterGoalMode`, each turn's `on_turn_end` self-check + continuation |

A sub-agent's `call_<role>` supports two dispatch modes. `mode="sync"` (default) blocks the
parent turn until the sub-agent finishes and returns its result directly. `mode="async"` returns
a placeholder receipt immediately while the sub-agent keeps running in the background: the parent
agent can make progress on other work, and once it has nothing else to do the turn **suspends**
waiting for the sub-agent. When the sub-agent finishes, its result is injected back into the
current turn's context (under the same context budget as tool results, and written to the session
record so later turns can still see it) and the main agent is resumed **within the same turn**.
An async sub-agent never outlives the turn that dispatched it: interrupting the parent turn also
cancels its in-flight async sub-agents, exactly as in sync mode.

Without worktree isolation, a sub-agent uses the parent session's current workspace.
Enabling the coordinator in the CLI or async Rust builder requires Git worktree
isolation. Dispatch reports an error if Git root discovery or worktree creation
fails. Plugin sub-agents inherit their parent session’s tool journaling policy and
write separate session records under the same root when rollout is enabled.

The side-channel lets user-initiated concurrent agents run in parallel with the main turn without
interfering with each other (carried by `zhuye-core`).

## Context Management (default)

Approaching the context limit, it first trims locally (step-by-step escalation); only when it really
cannot be squeezed does it call the summarization model to rewrite; after compaction, still-active files
are read back in. Related primitives:

- **Compaction escalation** (`zhuye-compact`) — upgrades the strategy
by the level calibrated from the same model report; trimming that stays at or above the trigger is not a successful compaction;
- **Cross-session memory** (`zhuye-memory`) — the `memory` tool lets
the model write experience into cross-session memory, isolated by scope;
- **Skills directory** (`zhuye-skills`) — reusable skill packs;
- **Session notes** (`zhuye-notes`) — injected on every
`pre_loop`, appended into the message by `model_call`;
- **BM25 relevance ranking** (`zhuye-bm25`) — local retrieval ranking,
no model dependency;
- **External prompt library** (`zhuye-prompt`) — prompts externalized
  and matched per model, see [docs/specs/prompts.en.md](../specs/prompts.en.md); besides the main agent system prompt and
  tool descriptions, **sub-agent role prompts** (`subagent.<role>`, hard-coded explorer and custom
  roles without dedicated copy) follow the active prompt selection strategy too (`default` vs `auto` across 11 groups / 36 catalog variants) — resolved at spawn
  time based on the sub-agent's actual model.

## Personalization: Persona / User Preferences (default)

F19 wiring of `zhuye-memory`: two complementary "user statement → system prompt" channels, both
injected into the core prompt (assembled in pre_loop, inserted before `## Plan Mode` /
`## Agent Memory`; explicit user statements come first to express authority order):

- **Persona profile** (explicit statement written by the user for the agent):
  `<workspace>/.zhuye/persona.toml` or `$ZHUYE_HOME/persona.toml` (workspace wins; local overrides
  global), fields `name` / `voice` / `principles` / `soul`, rendered as the `## Persona` section;
- **User preferences** (learned by the agent from usage, with an approval gate): preferences the
  model records via the `preference` tool into `$ZHUYE_HOME/preferences.json` default to `pending`
  and are **not injected** — preventing a one-off behavior from being taken as a long-term
  preference; after the user confirms with `zhuye preference accept <key>` it becomes `active` and
  from the **next turn** renders as the `## 用户偏好 (learned from usage, confirmed)` section.
  `reject` stops learning that key; a changed preference value falls back to pending (the old
  confirmation no longer applies). accept / reject / forget are CLI-only — the model can never
  confirm its own approval gate.

The switch `[active].persona` (on by default; explicit `false` turns it off): when neither file
exists / the preference store is empty, nothing changes. Injected text participates in the prompt
snapshot freshness check — memories written during a session / preferences accepted via CLI are not
clobbered by the frozen bytes of the first call; on content change the next turn re-renders once
with the new values and then freezes. AGENTS.md (project rules, injected as a user message on the
first turn by `AgentsMdHook`) and memory injection are two other independent channels; none replaces
another.

## Prompt Cache Warming (requires configuration)

During idle periods / within a turn, a cheap replay request (`max_tokens=1`) refreshes the provider
prompt cache TTL so the first real message after an interactive gap (reading output, running
verification) hits the cache. The decision is a pure function (`zhuye-llm::cache_warming`):
expected savings `= continuation probability × miss cost − warming cost ≥ threshold` before sending,
with ZhuYe using **real hit receipts** (`cached_tokens` observation) for gating and cost refinement.
Off by default — warming is the engine spending money on its own initiative;
`[cache_warming] enabled = true` opts in explicitly. Scheduling lives in
`zhuye-core::cache_warming`: same-credential replay, generation invalidation (rewind / compact /
model / effort / tools / prompt switch — any change discards), zero-pollution invariant (no rollout
writes, not in session_usage, no TokenCount, does not feed CacheBreakDetector). Status is visible
via the `cache_warming` event; `warm_cached_tokens` can be checked against later
`token_count.cached_tokens` to verify the benefit. See the `[cache_warming]` section of
[docs/guides/configuration.en.md](../guides/configuration.en.md).

## Reliability and Observability Enhancements (v1.x)

- **Stream anchor recovery** — on retryable stream errors (disconnect / network / 5xx) with
  visible deltas already received, restart from a safe anchor instead of redoing the whole span;
  the discarded tail is recorded as `StreamRecoveryDiscarded` (not replayed on resume), and the
  recovery is observable via four `stream_recovery_*` events;
- **Compaction rapid-refill breaker** — an anchor is registered only when the calibrated watermark
  drops below the trigger threshold. "Compact → instantly full" three times in a row trips the
  breaker (`compact_rapid_refill`); earlier attempts within the window are skipped with a
  convergence reminder injected;
- **Empty-result guard** — a normal end that the provider itself attests produced zero output is
  treated as suspicious (`suspicious_empty_model_result`), details persist the original attribution;
- **Poison turn / session ledger / prompt prefix cache** — `PoisonDetector` flags poisoned turns before re-using broken context, `SessionLedger` tracks session-level token/turn accounting across continuations, and `PromptPrefixCache` fingerprints stable prompt/tool prefixes across rounds;
- **Tool execution guards & office/AST helpers** — `arg_repair` fixes malformed JSON tool arguments, `LoopGuard` breaks repetitive same-call loops, `web_guard` enforces SSRF/network checks, `office` provides document extraction/conversion, and `ast` provides `CodeGraph` call/reference graphs and multi-file `RenamePlan` refactoring;
- **Tool result budget** — the host receives raw output; when the model context would overflow, it
  is truncated per config or spilled to a workspace file for read-back;
- **stop_turn cascade** — a tool can request the current turn to wrap up after settling;
- **Input conservation** — the terminal disposition of every turn entering the engine is persisted
  explicitly (`InputDisposition`); a crash window is reported explicitly on resume and **never
  auto-replayed**;
- **TTFT breakdown** — telemetry records prepare / first_byte milliseconds;
- **models.dev catalog background refresh** (`model-routing` plugin on by default) — refreshed in
  the background via an in-process `RuntimePlugin` on a 24h TTL (skipped for mock /
  `ZHUYE_MODELS_DEV_REFRESH=0` / when the `model-routing` plugin is disabled);
- **Model auto-routing plugin (`model-routing`, on by default)** — packages heuristic tiering with
  hysteresis (`TierRouter`), `effort` mapping, `fallbacks` cross-model downgrade, scheduling strategies (`sticky` / `rotate` / `usage` / `expiry_first`), lightweight `intent_routing`, `[model_discovery].tos_avoid` compliance filtering, adaptive circuit breaking (`ProviderCircuitRegistry`), and `QuotaTracker` quota cooldown; configurable via `[plugins.config.model-routing]` with legacy `[routing.main]` compatibility, and hot-disableable via `[plugins].disabled_plugins`;
- **Default in-process `RuntimePlugin` suite (`zhuye_session::default_runtime_plugins`, 16 plugins)** — alongside `plan-mode` (`EnterPlanMode`/`ExitPlanMode`/`PlanWrite`, `PlanModeGate`, `PlanCoordinator`, `PlanModeOpHandler`), `goal-mode` (`goal`, `GoalController` self-verified continuation, `GoalModeOpHandler`), `smart-prompt` (`SmartPromptOpHandler`, per-model prompt overrides & cache invalidation), and `model-routing` / `background-watch`, mounts `privacy-masking` (bidirectional masking), `deliverables` (`TurnSettled` → `WorkspaceChanges` + `present`), `btw` (read-only side-channel aside Q&A), `arena` (parallel blind multi-model comparison), `spill-locator` (`fetch_artifact`), `memory-curator` (lease-locked memory consolidation), `skill-curator` (`.zhuye/skills-candidates/` quarantine & review promotion), `turn-meter` (`DynamicReminder` turn meter), `harness-profile` (`balanced` / `minimal` / `strict`), `code-mode` (bounded script orchestration), `workflow-dag` (conditional/parallel DAG checkpoints), and `smart-switch` (polling / credential cooldown), with `PromptSectionContributor`, `LlmTrafficTransform`, `PluginUiHints`, `InteractionSource`, `GoalSnapshotSource`, and `PluginReloadMode::DeferredForActiveSessions` generation-isolated hot reload. Switch to `--plugin-profile pure` / `[plugins].profile = "pure"` to strip back to pure core base.

## Security Gates (default)

Three layers of gates stacked, all active by default:

- **Permission modes** (`zhuye-permissions`) — decide which operations
to ask about, which to let through, and which to forbid outright; `bash` defaults to Prompt permission,
`web_search` defaults to Auto; approval supports `ApproveEdited` parameter-edit re-authorization;
- **Hooks** (`zhuye-hooks`) — 16 event types, 12 action decisions + `Combined` (13 variants total); can
modify arguments before/after tool execution, filter tools (`FilterTools`), rewrite tool outputs (`RewriteToolOutput`), schedule next turns (`ScheduleNextTurn`), aggregate read-only deliverables on `TurnSettled`, emit auxiliary events (`EmitEvent`), and around model calls switch models, cool down credentials, block calls, interject, and veto turn completion;
- **OS sandbox** (`zhuye-sandbox`) — Seatbelt on macOS; Landlock for
filesystem writes and seccomp for networking on Linux; supports `[sandbox].network_allowlist` outbound domain rules and `strict_network` fail-closed gating. When Linux sandboxing is
enabled, installation failures fail closed. macOS
still allows local and Unix sockets; Linux blocks socket creation and connection by default.

In addition, there is a **prompt injection guard** (enabled by default since F01) and **one-way + bidirectional
sanitization** (`zhuye-sanitize` + default-on `privacy-masking`, see [docs/specs/sanitize.en.md](../specs/sanitize.en.md)), protecting tool outputs, rollout logs, and outbound/streaming LLM traffic with fail-closed leak checks.
**Audit** (`zhuye-audit`) and **encrypted key storage** (`zhuye-secrets`, AES-256-GCM + machine key)
provide un-bypassable audit records and at-rest key protection. Note: auditing can be turned off via the
`[telemetry].activity` setting; it is not an unconditional per-turn record. Field-level details are in
[tools-and-hooks.en.md](../specs/tools-and-hooks.en.md).

## Integrations (requires configuration)

- **MCP client** (`zhuye-mcp`) — stdio / streamable-http transports;
  the http transport supports client-side OAuth
  (`[mcp_servers.<name>.oauth]`: static token / `token_env` / client
  credentials / `refresh_token` / `authorization_code` PKCE S256 with `LoopbackAuthServer` and `zhuye-secrets` encrypted persistence, discovering endpoints via RFC 9728 & RFC 8414 when unset), reports `McpError::AuthRequired`
  explicitly when a server demands auth without usable credentials, and
  keeps the tool registry in sync when a server changes its tool list
  (`notifications/tools/list_changed`);
- **LSP** (`zhuye-lsp`) — language server integration; activation is driven by
  `[lsp_servers]` config (semantics unchanged), with the `lsp` gated plugin
  carrying a **coarse switch** (explicit disable turns it fully off — see
  [plugins/lsp/](../../plugins/lsp/));
- **Computer-use** (`zhuye-computer-use`) — screenshot / keyboard-mouse,
gated by the `real` feature (default is mock; real operations require explicitly enabling the feature);
- **Git capability family** (`zhuye-git` / `zhuye-git-tools`) —
checkpoint / rewind (tag-based snapshots, still reachable after rewinding) + branch / PR probing;
- **On-device GGUF memory distillation** (`zhuye-memory-distill`) — gates `llama-cpp-2` behind the `local-llm` feature and distributes independently via `plugins/memory-distill` (not bundled into the main runtime binary), providing background `TurnSettled` fact extraction, write-time keyword enrichment for BM25/FTS5, and two-stage semantic consolidation;
- **Local wiki knowledge base** (`zhuye-kms`) — distributes via `plugins/kms` as an independent plugin MCP server + REST/WebSocket wiki knowledge base;
- **Browser control & code search shims** (`zhuye-browser` / `zhuye-code-search`) — `zhuye-browser` preserves the browser control interface/discovery shim so external desktop or extension hosts can plug in directly, while `zhuye-code-search` + `plugins/code-search` integrate local code-index search;
- **WASM component plugin host** (`zhuye-wasm`) — Wasmtime component
model, multi-language plugin runtime; 30s deadline, no fs / network / env inheritance;
- **Verification hook pair** (`verification` / `test_runner`) — off by default;
  enable via either equivalent path: list them explicitly in config `[hooks]
  enabled`, or install and enable the `verify-hooks` gated plugin (see
  [plugins/verify-hooks/](../../plugins/verify-hooks/)).

## Persistence and Recovery (default)

The whole process is written as a JSONL rollout (`~/.zhuye/sessions/YYYY/MM/DD/<thread>.jsonl`),
supporting recovery by ID, most recent session, or ordinal: `--resume <uuid>` / `-c` (continue the most
recent) / `-r N` (by ordinal, 1-indexed, newest first); the three are mutually exclusive. You can look
back, keep running, fork a new branch, search across sessions, and export to Markdown with usage
statistics.

## Resident Shell Session Pool (requires configuration)

`zhuye-shell` maintains a pool of resident shell sessions, avoiding creating a new process for every
`bash` call; suitable for frequent short-command scenarios.

## cron / autopilot (requires configuration)

`zhuye-stream` provides real scheduled cron (5-field expression parsing) and autopilot (automatic
advancement); tasks persist across restarts. Only takes effect after a cron expression / autopilot policy
is configured on serve.

## Plan Mode (default)

Once Plan mode is entered (`Plan | Prompt` permission rule checks via `PlanCoordinator`), `write` / `edit` are forcibly removed and the LLM can only use the
path-restricted `PlanWrite`; approval goes through `PlanApprovalGate` and session-level fan-out.
Design in [docs/architecture/plan-mode.en.md](plan-mode.en.md).

## Boundaries and Limitations

### Platform & Architecture Support

| OS | CPU Architecture | Prebuilt CLI / SDK | Prebuilt Binary Plugins | OS Sandbox Status |
|---|---|---|---|---|
| **macOS** | `arm64` (Apple Silicon) / `x86_64` (Intel) | Supported (`.dmg` + Wheel + npm sub-package) | All 5 (`memory-distill` ships Metal on `arm64`, CPU-only on `x86_64`) | Full **Seatbelt** isolation (including nested read-only deny rules) |
| **Linux** | `x86_64` / `aarch64` (`arm64`) | Supported (`.tar.gz` + Wheel + npm sub-package; `x86_64` CLI/SDK targets glibc ≥ 2.35, `aarch64` & `computer-use` target glibc ≥ 2.39) | All 5 | **Landlock ABI v3 + seccomp** (`x86_64` / `aarch64`; see nested-path caveat below) |
| **Windows** | `x86_64` / `arm64` | Supported (`.zip` + `win_amd64` / `win_arm64` Wheel + npm sub-package) | `kms` / `shell` / `git-tools` / `computer-use` on both; `memory-distill` ships `x86_64` only (`arm64` in Phase 2 validation) | Native execution; **OS file/network sandbox not yet wired into `bash`** (see below) |
| **Other (e.g. Linux `musl`)** | Toolchain-dependent | Build from source (Rust 1.89+); SDKs fall back via `ZHUYE_BIN` / `PATH` | Build from source | Depends on host kernel support |

### Known Boundaries

- This repository's binary has no TUI subcommand. The interactive
interface lives in the [ZhuYe-CLI](https://github.com/Demon1019/ZhuYe-CLI) / [ZhuYe-Desktop](https://github.com/Demon1019/ZhuYe-Desktop) repository.
- Linux Landlock does not protect sensitive reads, and it cannot force nested
  sensitive paths inside a writable root to be read-only — Landlock merges
  rules bitwise, so write rights granted on a parent propagate to the nested
  paths, and the kernel rejects an empty access mask (`ENOMSG`); both were
  verified in a Linux container. Such paths are therefore handled as
  "report + fail closed on demand" on Linux: the bash tool's
  `metadata.path_protection` lists every path as enforced or unsupported, and
  when a host requires a path to be read-only
  (`OsSandbox::with_protected_paths` + `strict_paths`, or
  `ZHUYE_SANDBOX_STRICT_PATHS=1`) Linux refuses to execute instead of
  pretending the protection is active. macOS Seatbelt supports deny rules, so
  `.git` / `.agents` / `.aws` inside a writable root really are read-only.
- The default seccomp network filter supports x86_64 and
  aarch64, allows local `socketpair`, requires Landlock ABI v3, and fails closed
  if unavailable.
- **Windows is an unverified platform**: the Job Object (process-tree
  kill-on-close) + AppContainer backend is implemented but is not wired into
  the bash spawn path, so commands on Windows are currently **not** confined
  for files or networking, and the behaviour has **not** been verified on a
  real Windows machine. `status_line()` and the tool metadata report this
  honestly; use macOS / Linux when you need hard isolation.
- At most 16 sub-agents can be in flight in the same session at once;
slots are released as sub-tasks finish.
- Protocol v0 is frozen: adding `Op` / `EventMsg` variants is
non-breaking, but **existing variants must not be changed**; clients must tolerate unknown `"type"`
values (see [sdks/PROTOCOL.en.md](../../sdks/PROTOCOL.en.md) for details).
