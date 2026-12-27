# Architecture

<p align="center">  <a href="architecture.md">中文</a> · <b>English</b>  </p>

> This document is the architecture reference for ZhuYe: framework
> boundaries and entry points, the six-layer workspace structure, protocol
> and session lifecycle, the state transitions of a single turn, node
> context and capability assembly, and the key design decisions. The
> README covers usage; this one is for readers who need to understand the
> internals or do secondary development. For finer wire semantics, see
> [sdks/PROTOCOL.en.md](../../sdks/PROTOCOL.en.md); for field-level specs of tools
> and hooks, see [tools-and-hooks.en.md](../specs/tools-and-hooks.en.md).

## 1. Framework Boundaries and Entry Points

ZhuYe is an **AI agent runtime framework written in Rust**, not a coding assistant for the terminal. It
has several consumption patterns; the main interfaces and boundaries are as follows:

- **Library facade (`zhuye` crate)** — the main entry point for secondary
development. `Zhuye::builder(model)` is the only constructor; it chain-assembles workspace / approvals /
plugins / prompt library / telemetry / rollout and produces a handle that can drive one `AgentThread`
in-process. The `zhuye` library flattens and re-exports the key types of each layer crate (a hundred-plus
public names); a host process just depends on it directly.
- **Headless CLI (`zhuye exec`)** — a thin CLI entry, emitted by the
`cli` crate as a single `zhuye` binary. It **does not include a `tui` subcommand** (standalone terminal and desktop harnesses live in [ZhuYe-CLI](https://github.com/Asketisch/ZhuYe-CLI) and [ZhuYe-Desktop](https://github.com/Asketisch/ZhuYe-Desktop)). It runs
one turn and exits: events are written as a JSONL stream to stdout, tracing logs go to stderr, so `zhuye
exec | jq` is not polluted by logs.
- **Serve protocol entry (`zhuye serve`)** — a resident stdio JSONL
session service; one process = one resident `AgentThread`, with in-memory state shared across multiple
turns. Both the Python / TypeScript SDKs are built on this protocol (see
[sdks/PROTOCOL.en.md](../../sdks/PROTOCOL.en.md)).
- **PyO3 bindings (`py` crate)** — a separate crate, not part of the
`zhuye` library facade, for Python hosts to link directly.
- **WASM plugin host / extension plugin backends** — `wasm` lives in the `resources` layer to provide the in-process component host; `model-routing` lives in `integrations` as a built-in `RuntimePlugin` (not exported via SDK facade); standalone binary plugins (`kms`, `shell`, `git-tools`, `computer-use`, `browser`, `memory-distill`, `code-search`) have moved to [Asketisch/ZhuYe-Plugins](https://github.com/Asketisch/ZhuYe-Plugins).

In one sentence: the engine is a library; the binaries are just a thin shell around it.

## 2. The Six-Layer Workspace Structure

The workspace has **42 crates**, grouped into 6 layers under `crates/<layer>/<crate>/`, with dependencies
flowing **top-down** (upper layers depend on lower ones; `protocol` is the common contract of all layers
and is depended on by every layer). The complete member list in the root [Cargo.toml](../../Cargo.toml)
`members` section is the single source of truth; the table below corresponds to it line by line.

| Layer | Crates | Responsibilities |
|----|-------|------|
| `protocol/` | `protocol` | Base types `Submission` / `Op` / `Event` / `EventMsg` / `Item` + the `RolloutRecorder` trait. The common contract of all layers |
| `abilities/` | `llm`, `tools`, `bm25`, `hooks`, `skills`, `memory`, `agent-def`, `prompt`, `compact`, `recovery`, `notes`, `sanitize`, `eval` | Capability primitives: `ModelClient` trait + providers (with `ProviderCircuitRegistry`), `Tool` trait + built-in tools (including bounded script orchestration in `execution::code_mode` mounted by `CodeModePlugin`), BM25 relevance ranking, `HookEngine` (16 events / 13-variant decisions), skills catalog & candidate quarantine, cross-session memory, agent definitions, `PromptSectionContributor` & prompt library, compaction escalation, checkpoint recovery, session notes, one-way + `LlmTrafficTransform` bidirectional sanitization, evaluation system |
| `resources/` | `config`, `permissions`, `plugin`, `rollout`, `telemetry`, `sandbox`, `audit`, `secrets`, `fs`, `git`, `ast`, `wasm` | Configuration hot-reload, permission rules, plugin lifecycle (`PluginUiHints` & generation-isolated reload), JSONL persistence, observability telemetry, OS sandbox (macOS Seatbelt / Linux Landlock + seccomp with outbound domain allowlist & strict network gating), audit logging, encrypted key storage, shared file primitives (atomic writes), git capability family (checkpoint/branch/instruction parsing), tree-sitter AST search, WASM component plugin host |
| `orchestration/` | `subagent`, `discussion`, `task`, `pipeline`, `goal` | Multi-agent orchestration: sub-agent factory (concurrent in-flight ≤ 16), role discussions, task/team/squad delegation, DAG pipelines (with `flow_runner` conditional flows), goal mode |
| `integrations/` | `mcp`, `lsp`, `integration`, `stream`, `model-routing` | MCP client (stdio / streamable-http with PKCE OAuth), LSP, external integrations (security scan / webhooks), streaming session backend (including cron / autopilot / queue), and built-in model auto-routing `RuntimePlugin` core |
| `runtime/` | `core`, `session`, `exec`, `cli`, `zhuye`, `py` | `AgentThread` + `StateGraph` (core), shared session assembly (`session` with `default_runtime_plugins` & audit helper), headless + serve (exec), CLI entry (cli), library facade + Builder (zhuye), PyO3 bindings (py) |

Layering rule: ideally dependencies flow only from top to bottom. `protocol` sits at the bottom; any layer
may depend on it. `runtime` sits at the top, aggregating all layers and exposing the entry points.
`orchestration` and `integrations` are both in the upper-middle; normally they do not depend on each other,
sharing dependencies on `abilities` / `resources` / `protocol`.
At the crate level, the repository currently has these **known, acyclic cross-layer exceptions** (each `Cargo.toml` is the source of truth):
- `abilities` → `resources`: capability primitives reuse config, fs, permissions, sandbox, git, audit, rollout, and telemetry (`compact`→`telemetry`, `hooks`→`{config,permissions}`, `llm`/`memory`/`skills`→`fs`, `notes`/`prompt`→`config`, `recovery`→`git`, `tools`→`{fs,permissions,sandbox,audit,git,rollout}`);
- `resources` → `abilities` / `orchestration` / `integrations`: `ast`→`tools`, `audit`/`rollout`/`telemetry`→`sanitize`, `config`→`llm`, `wasm`→`{hooks,tools}`, and `plugin` aggregates plugin loading over `{tools,hooks,skills,llm,prompt,sanitize,mcp,subagent}` (so `tools`/`hooks` must never depend back on `ast`/`wasm`/`plugin`);
- `orchestration` → `runtime`: `subagent` and `discussion` depend on `core` to reuse the `AgentThread` execution engine.

## 3. Protocol and Session Lifecycle

There is exactly one contract between clients and the engine, defined in the `protocol` layer, running
through exec / serve / the library facade / SDKs:

- **`Submission` / `Op`** — client → engine. One `Submission` carries
one `Op` (user input, tool approval replies, compact, rewind, set_permission_mode, query_guard_stats,
etc.). In serve mode, each line of stdin is one `Submission` JSON.
- **`Event` / `EventMsg`** — engine → client. Each `Event` carries one
`msg: EventMsg` variant (turn_started / agent_message_delta / tool_call_begin / tool_execution_request /
approval_request / turn_complete / …). In serve mode, each line of stdout is one `Event` JSON.
- **`Item` base types** — shared data structures such as
`ContentBlock` / `ToolError` / `ChatMessage` (`item.rs`). `Item` is the module-level umbrella name for
these types; there is no public type by that name.
- **`RolloutRecorder` trait + `RolloutRecord`** — persistence. JSONL
on disk (`~/.zhuye/sessions/YYYY/MM/DD/<thread>.jsonl`), recording `SessionMeta` / `Message` /
`Compaction` / `Fork` / `Checkpoint` / `DiscussionTranscript` / `TokenCount`, etc.

### v0 Freeze and Additive Rule

**Protocol v0 is frozen**: adding `Op` / `EventMsg` variants is non-breaking; **existing variants must
not be changed** (changing a field is breaking and is forbidden). Wire stability is a shared precondition
of all clients (TUI / exec / serve / SDKs); discriminators are serde `snake_case`, and **tolerating
unknown `"type"` values is the client's obligation**.

Recent additive examples (additions only, no changes):

- `QueryGuardStats` / `GuardStats` (prompt injection guard ruling
statistics snapshot);
- `ToolCallEndEvent` gained an optional `args` field (carrying the
tool call arguments);
- `tool_call_args_delta` (streamed tool argument increments);
- `submission_closed` (deterministic close-out for non-turn
operations);
- `workspace_changes` (`WorkspaceChangesEvent`; settled turn deliverables and git diff summary);
- `QueryPlugins` / `PluginsConfigured` / `PluginState` (46 `Op` / 76 `EventMsg` variants total; handshake snapshot & live query of effective plugins and `PluginProfile`);
- `ReviewDecision::ApproveEdited` (parameter modification before tool execution with gate re-evaluation).

For the complete wire semantics, handshake, concurrency ordering, remote tool execution flow, exit and
error formats, see [sdks/PROTOCOL.en.md](../../sdks/PROTOCOL.en.md); for the default hook behavior on serve
(built-in hooks are disabled by default), see §3.1 of that document.

## 4. A Single Turn and State Transitions

The engine's processing has no black magic. `AgentThread` (`core`) holds the `mpsc` channel of
`Submission` and `tokio::spawn`s the `submission_loop`; `submission_loop` loops receiving `Submission`,
dispatching the `Op`, and the `UserInput` branch constructs and runs the 4-node `StateGraph`
(`crates/runtime/core/src/agent_thread.rs` `AgentThread::new` and
`submission_loop/{mod.rs, turn_runner.rs, session_ops.rs, approval_ops.rs,
input.rs, prompt_ops.rs, side_channel.rs}`).

`StateGraph` runs **4 nodes**: `PreLoop → ModelCall → (ToolExec → PreLoop)* → CheckStop`. Transitions are
hand-written as an enum + match via `GraphNode::next(has_tool_calls)`; no petgraph is introduced
(`crates/runtime/core/src/graph/mod.rs`):

- `PreLoop` → `ModelCall` (unconditional)
- `ModelCall` with tool calls → `ToolExec`; without tool calls →
`CheckStop`
- `ToolExec` → `PreLoop` (tool results feed back into the model,
continuing multi-step reasoning)
- `CheckStop` allows → turn ends; finds in-flight async sub-agents → suspends until they finish, persists and injects
their results, then returns to `PreLoop` (same-turn continuation, see `graph/nodes/check_stop.rs`)
- `CheckStop` plan completion guard → when in Plan mode a draft was written under `.zhuye/plan/` without calling `ExitPlanMode`, `PlanTurnState::try_veto_text_completion` vetoes plain-text completion (up to 2 times) and returns to `PreLoop`
- `CheckStop` Stop hook vetoes → after appending the
feedback to history, return to `PreLoop` (forced continuation, see `graph/nodes/check_stop.rs`)

```
PreLoop ──▶ ModelCall ──▶ ToolExec ─┐
   ▲            │  ▲               │
   │            ▼  │               │
   │         CheckStop◀────────────┘
   │            │
   │   (Stop hook vetoes → back to PreLoop)
   │            │
   └────────────┘   (allowed → turn ends)
```

Responsibilities of each node:

| Node | Responsibility |
|------|------|
| PreLoop | Compaction escalation decisions (upgrading by the level calibrated from the same model report), pre-processing hooks, history assembly, harvesting the steering queue |
| ModelCall | After resolving the primary model via `RoutingPolicy`, call `ModelClient` (SSE streaming), producing text/thinking deltas and tool calls |
| ToolExec | Approval gate check → execute tools (built-in / MCP / remote) via `ToolExecutionQueue` → write results back into history; Plan mode switches here |
| CheckStop | Decides turn end when the model has no new tool calls; suspends for in-flight async sub-agents and injects their results first; dispatches the Stop hook, which may veto and force continuation |

When the Stop hook vetoes, `check_stop` judges the veto by the decision leaf's `deny_reason`, appends the
hook-injected reminder (e.g., failing test output) as a `<system-reminder>` User message into history,
then returns to `PreLoop` so the model sees the veto reason and continues; `stop_hook_attempts` counts
them, and the max-iteration safety valve prevents infinite continuation as a backstop.

Suspending / resuming async sub-agents (`call_<role>` with `mode="async"`) also lives in `CheckStop`:
when the model issues no more tool calls but sub-agents are still in flight, the node suspends until
they finish, then appends their results (subject to the same context budget as tool results) as a
trailing user `<system-reminder>`, writes them to the session record, and returns to `PreLoop` to
continue within the same turn. An async sub-agent **never outlives the turn that dispatched it**: at
turn end `submission_loop` calls `PendingSubagentRegistry::abandon_turn` to drop entries still
registered, and their background tasks cancel the sub-agents — interrupting the parent turn cascades,
exactly as in sync mode.

Errors and cancellation: when `model_call` / `tool_exec` return `None` due to an error or a triggered
`CancellationToken`, the turn is an **abnormal end** and `completed_normally` is not set; only a natural
`CheckStop` termination **with the turn token still live** sets it (`GraphNode::is_natural_stop` — a
`CheckStop` cancelled while waiting for async sub-agents also returns `None` and does not count as a
natural stop). Cancellation comes from user interruption, timeout, or budget
exhaustion, after which the `TurnHandle` closes.

### Real consumption points of orchestration, routing, and recovery

- **Goal continuation.** When the default-ON `goal-mode` plugin is active, after `EnterGoalMode` each `finalize_turn` advances `GoalController::on_turn_end_with_signals` via `GoalModePlugin`'s turn-settlement/stop hooks and `GoalSnapshotSource` **before** emitting `EventMsg::TurnComplete`. When incomplete, continuation text is pushed to `steering_queue`: queue-driven goal mode (`__queue_goal_driver__`) waits for the driver to submit the next `UserInput`, whereas standalone `/goal` sets `wake_standalone_goal` so `submission_loop` **automatically submits continuation turns** (`goal-cont-*`, capped by `MAX_STANDALONE_GOAL_TURNS = 16` or `[goal].max_turns` with `GOAL_TURN_CAP`).
- **Pipeline failure policy.** Neither `Abort` nor `ContinueCollect`
ends the loop early. Downstream of a failed node is uniformly `skipped`; independent branches keep
running. The overall status is `failed` and `partial` respectively.
- **Routing and summarization.** `model_call` consumes `Role::Main` primary and cooperates with the default `ModelRoutingPlugin` lifecycle hooks (`BeforeModelCall`, `OnModelPoolExhausted`, `AfterModelCall`) for tier routing, cross-model `fallbacks`, and `QuotaTracker` credential cooldowns. When building `compact::LlmSummarizer`, `Role::Compact` primary is copied into `model_name` and resolved directly without reading compact's fallbacks. Sub-agents use the startup primary model or the independent `[subagent_models]` registry.
- **Context recovery & poison guarding.** Active files are re-read only on `compact_triggered` (any non-Noop compaction). `SessionLedger` reconstructs visible history cleanly on resume/hydration; sub-agent registration and session notes are injected on every `pre_loop`; `PromptPrefixCache` manages system-prompt prefix caching and atomic invalidation; `PoisonDetector`, `ReasonCode`/`ContinuityNotice`, and `SystemReminderEnvelope` govern loop-poisoning guards and structured reminders.

## 5. Node Context and Capability Assembly

`NodeContext` is a **cheaply clonable** turn-level dependency bundle (`submission_loop/turn_runner.rs`); each
`StateGraph` node holds a clone of it. Fields are grouped by responsibility:

- **Identity and turn**: `turn_id`, `session_id` (M5, stable across
turns, so the rollout recorder can mark the same session), `sub_id`.
- **Model and routing**: `model` (`Arc<RwLock<String>>`, hot-reloaded
model switches take effect on the very next request), `policy` (`RoutingPolicy`, role → spec slot),
`registry` (`SharedModelRegistry`, auto-advance to the next within the credential pool), `effort`
(session-level reasoning effort; the `/effort` switch affects the next turn).
- **Hooks and tools**: `hook_engine` (`HookEngine`), `tools_queue`
(`ToolExecutionQueue`, unified entry for built-in / MCP / remote, with approval, result budget, and sanitization attached inside), `strict_tool_journal`.
- **Events and cancellation**: `event_tx` (`mpsc::Sender<Event>`),
`cancel` (`CancellationToken`), `approval_gate` (turn-level approval gate; None when headless runs
without confirmation), `last_abort_reason`.
- **Budget and usage**: `max_iterations`, `session_usage` (cumulative
session tokens), `token_budget` (hard cap; `model_call` returns None early once the cumulative total
exceeds the threshold).
- **Compaction, caching & runtime env**: `env` (`NodeRuntimeEnv`, compact runtime view replacing the 65+ field `AgentConfig`), `compaction` (`CompactionHandles`, holding `force_compact_next` and rapid-refill anchors), `cache` (`CacheHandles`), `steering_queue`, `todos_slot`, `todo_persistence`.
- **Observability, sub-agents & interaction sources**: `telemetry` (`TelemetrySink`, None = off), `goal_snapshot_source` (`Option<Arc<dyn GoalSnapshotSource>>`, registered by `GoalModePlugin` for `AgentThread::goal_snapshot()`), `interaction_source` (`Option<Arc<dyn InteractionSource>>`, registered by `PlanModePlugin` for `AgentThread::pending_interactions()`), `recorder` (`RolloutRecorder`), `pending_subagents`, `subagent_status`.
- **Plan mode & Prompt SPI**: Plan tools, `PlanModeGate`, `PlanCoordinator`, and `PlanModeOpHandler` are hosted by `PlanModePlugin`; prompt library / selection and tool description overrides are hosted by `SmartPromptPlugin` via `PromptSectionContributor`, `SmartPromptOpHandler`, and `PromptCacheInvalidator` (all three default-ON, strippable via `profile = "pure"` or `disabled_plugins`).
- **Sandbox and policies**: `sandbox_override` (OS sandbox policy), `allow_git_write`, `approval_policy`, `sandbox_policy` (per-turn overrides forwarded to sub-agents).

Capability assembly: `AgentThread::new` works alongside `zhuye_session::default_runtime_plugins` to inject the sanitizer (output key redaction), the `HookEngine` (including built-in + plugin hooks), the prompt injection guard, `prompt_sections_sink`, `traffic_transforms_sink`, `open_session_audit_log`, the session-level permission_mode handle, and the permission resolver into `ToolExecutionQueue` and `NodeContext`, mounting all 16 default in-process `RuntimePlugin`s (`plan-mode`, `goal-mode`, `smart-prompt`, `model-routing`, `background-watch`, `privacy-masking`, etc., plus `smart-switch` polling), governed by `[plugins].profile` (`standard` | `pure`) and `[plugins].disabled_plugins`. Tool surface trimming is covered in the next section.

### Tool Surface Trimming (the schema sent to the LLM)

The tool schema sent to the LLM is produced by `ToolRegistry::list_specs()` and then filtered by PreLoop
— unregistered or trimmed tools **never enter the prompt at all**. The core built-in tools number **25**
(`BUILTIN_TOOL_COUNT`) = 22 unconditional + 3 gated plugin tools (`web_search` / `notebook_edit`
default on, `deferred_call` default off; controlled via `[plugins]` profile and enabled/disabled lists —
disabled tools do not enter the registry) (`builtin_tools.rs`; the three paths exec / serve / lib
facade share this one registration list): `echo`, `bash`, `background_status`, `read`, `write`, `edit`,
`delete_file`, `grep`, `glob`, `EnterWorktree`, `ExitWorktree`, `ast`, `web_fetch`, `web_search`,
`ask_user_question`, `ask_user`, `request_human_input`, `tool_search`, `image_view`, `notebook_edit`,
`deferred_call`, `brief`, `get_context_remaining`, `checkpoint`, `rewind` (`EnterPlanMode`,
`ExitPlanMode`, and `PlanWrite` now register via `PlanModePlugin`; `goal` registers via
`GoalModePlugin`). Note: this is the core registration list, **not the full set** — orchestration,
cron, and plugins can register more tools.

Trimming has three entry points, divided by "who it faces":

1. **Agent definition layer (Markdown frontmatter, the main entry).**
Placed in `.zhuye/agents/` (workspace) or `~/.zhuye/agents/` (home; on name collision, home overrides
workspace), activated via `zhuye exec --agent <name>`. The semantics are **whitelist ∩, blacklist −,
`readonly` excludes mutating tools**; if all three fields are empty, no filtering happens (backward
compatible). Under `PermissionMode::Plan` and `PermissionMode::Prompt`, `pre_loop` forcibly strips `write` / `edit` (in Plan mode the LLM can only use the path-restricted `PlanWrite`).
2. **Sub-agent layer (config.toml / Markdown).** The `allowed_tools`
whitelist of `[[subagents]]` decides the sub-agent tool surface; at spawn time a filtered registry
containing **only the whitelisted tools** is built for the sub-agent. Source merge priority (later
overrides earlier on name collision): `~/.zhuye/subagents/*.md` → workspace `.zhuye/subagents/*.md` →
config.toml `[[subagents]]`.
3. **Code layer (ToolRegistry API).** Library users get the registry via
`agent.thread().tools()` and add or remove tools directly; `register_except`'s signature carries a source
leading parameter: `registry.register_except(source, tools, excluded)`.

## 6. Design Decisions

- **Protocol v0 is frozen**: adding `Op` / `EventMsg` variants is
non-breaking; existing variants must not be changed. Wire stability is a shared precondition of all
clients.
- **StateGraph transitions are hand-written as enum + match**: a fixed 4-node
structure, no petgraph — the control flow is explicit and auditable, one of the core differences between
this framework and black-box agent loops.
- **`ToolError` is defined in the `protocol` layer**
(`item.rs`): it breaks the `tools ↔ hooks` circular dependency (allowing
`HookEvent::PostToolUseFailure` to carry it), sinking the error type down into the common contract layer.
- **Error handling**: `thiserror` / `anyhow` are a convention, not an
exclusive rule — library crates use `thiserror` (explicit error types), the application layer (exec/cli)
uses `anyhow` (error chain propagation); core uses both.
- **MSRV and edition**: Rust stable, **MSRV 1.89**,
`edition = "2024"` (security dependency surface requirement, see `workspace.package` in the root
Cargo.toml).
- **JSONL on stdout, logs on stderr**: `zhuye exec | jq` is not broken —
the event stream and diagnostic logs are strictly separated, so pipe consumers always get pure JSONL.
- **Serve is the embedding entry point, not a development assistant**:
built-in hooks are disabled by default on serve (exec / TUI keep "unconfigured = all enabled"), avoiding
Stop hooks like verification from running tests in the host cwd. The host of serve is the SDK user's
process, not the developer themselves.
- **Profile strategy**: `[profile.release]` uses thin LTO for release
distribution; `[profile.release-fast]` has no LTO and high parallelism (`opt-level = 2`, `incremental = false`) for
fast local iteration; `[profile.dev]` enables `incremental = true` and `debug = "line-tables-only"` (external deps `debug = 0` via `sccache`), while `[profile.test]` disables `incremental` to save disk (see the comments in the root
Cargo.toml).
## Facade Mapping

The `zhuye` library facade (`crates/runtime/facade/src/lib.rs`) re-exports key primitives from every lower layer so Rust hosts only need a single dependency:

| Export group | Source crate(s) | Representative types |
|---|---|---|
| Builder & thread runtime | `core`, `zhuye` | `Zhuye`, `ZhuyeBuilder`, `AgentThread`, `AgentConfig`, `TurnHandle`, `SideChannelDriver` |
| Protocol contracts | `protocol` | `Submission`, `Op`, `Event`, `EventMsg`, `PermissionMode`, `ReviewDecision` |
| Models & task budget | `llm` | `ModelClient`, `ModelRegistry`, `ProviderKind`, `RateCard`, `TaskBudget` |
| Tools & Hooks | `tools`, `hooks` | `Tool`, `ToolRegistry`, `ToolOutput`, `ProvenanceMode`, `HookEngine`, `HookDecision` |
| Context, memory & prompts | `memory`, `skills`, `prompt`, `compact`, `agent-def` | `MemoryStore`, `SkillsCatalog`, `PromptLibrary`, `Compactor`, `AgentDefinition` |
| Rollout, telemetry & audit | `rollout`, `telemetry` | `JsonlRolloutWriter`, `replay`, `TelemetrySink`, `ActivityLogger` |
| Orchestration & scheduling | `subagent`, `discussion`, `task`, `stream` | `SubAgentFactory`, `DiscussionOrchestrator`, `TaskManager`, `CronScheduler`, `QueueScheduler` |

- **The facade export count is not pinned down**: the number of
re-exports in the `zhuye` library facade keeps changing across versions; the table above summarizes the module mapping, and the cron / autopilot / queue types of `stream` are re-exported in `crates/runtime/facade/src/lib.rs`.
