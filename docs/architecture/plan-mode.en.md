# Plan Mode Design

<p align="center">  <a href="plan-mode.md">中文</a> · <b>English</b>  </p>

> This document describes the Plan mode protocol and implementation
> contract of ZhuYe. Related source:
> `crates/abilities/tools/src/builtins/plan/{enter_plan_mode,exit_plan_mode,plan_write}.rs`,
> `crates/abilities/hooks/src/builtins/plan_mode_gate.rs`,
> `crates/protocol/protocol/src/event_msg/plan.rs`,
> `crates/runtime/session/src/bundled_plugins/plan_mode.rs` (`PlanModePlugin` hosting tools, gate hooks, coordinator, draft guard, and `OpHandler`), plus `core` SPI (`InteractionSource` / read-only enforcement).

## 1. Purpose

When a task is complex or wide-impact, the agent first performs
**read-only research** and produces a structured plan; only after user
approval does it enter execution. Plan mode is the runtime
presentation of `PermissionMode::Plan`: mutating tools are stripped or
blocked, and the agent can only read, search, clarify requirements with
the user, and write the plan file itself.

## 2. Entry Paths (Three, Converging to the Same State)

| Path | Trigger | Behavior |
|---|---|---|
| Tool `EnterPlanMode` | Agent's own judgment | Only **requests**: emits `EventMsg::PlanRequest { plan_id, task }` without switching modes; once approved (`auto_mode` / `manual_approve`), `PlanCoordinator` switches the permission mode to `Plan` |
| `zhuye exec --plan-mode` / `zhuye serve --plan-mode` | CLI flag | Starts directly in `PermissionMode::Plan` (mutually exclusive with `--full-auto` / `--yolo`) |
| Client `/plan` / `Op::EnterPlanMode` | User / host | Uses the same protocol channel to request or start a read-only planning session |

Defensive constraint: while already in Plan mode, `PlanModeGate` denies
`EnterPlanMode` (a repeat call would only produce a pointless modal);
the `tool_exec` node also checks Plan mode state and skips dispatching
duplicate `PlanRequest` events.

## 3. Tool Surface in Plan Mode

`PlanModeGate` (a `PreToolUse` hook) uses a **conservative allowlist**
plus targeted exceptions:

- Default allowlist (`default_read_only_allowlist()`, **16 tools**):
  - Read & lookup: `read`, `grep`, `glob`, `echo`, `web_search`, `web_fetch`, `image_view`, `background_status`, `background_wait`, `read_skill_resource`, `tool_search`
  - User clarification (no external state mutation): `ask_user_question`, `ask_user`, `request_human_input`
  - Plan control plane: `ExitPlanMode`, `PlanWrite`
- **Targeted rules**:
  - `ast`: allows only read-only actions `list_languages` and `search`; denies mutations;
  - `bash`: allows `Safe` read-only commands via `classify_command`, or all `bash` when the turn's `approval_policy == FullAccess`;
  - `write` / `edit`: the hook permits paths under `<workspace>/.zhuye/plan/` as defense-in-depth, while `pre_loop` forcibly strips `write` and `edit` from LLM-visible schemas in both `Plan` and `Prompt` modes — so the model uses `PlanWrite`.
- **`EnterPlanMode` is deliberately NOT on the allowlist** — calling it
  while in Plan mode is denied (the reason notes Plan mode is already active);
- Everything else (including `deferred_call`) is denied, with `Deny.reason`
  carrying the tool name (observable so the agent can adapt);
- A custom allowlist can be injected via `PlanModeGate::with_allowlist` for tests or advanced hosts.

## 4. The Plan Body and the Approval Protocol

- `PlanWrite`: takes `{ path, content }` (Markdown written under `<workspace>/.zhuye/plan/`), triggering `tool_exec` to emit **`EventMsg::PlanDraftUpdated`** (streaming/overwriting draft preview; does **not** block or trigger the approval modal, and does not emit `PlanStep`);
- `PlanTurnState::try_veto_text_completion`: inside `CheckStop`, if a draft was written via `PlanWrite` in Plan mode but the model finishes with plain text without calling `ExitPlanMode`, the engine vetoes completion and injects a reminder to call `ExitPlanMode` (at most 2 vetoes);
- `ExitPlanMode`: agent-side closer; declares the plan ready at `.zhuye/plan/<plan_id>.md`, emits `EventMsg::PlanReady { plan_id, markdown, path }`, and blocks awaiting user approval;
- `PlanCompletionHook` is a separate **Stop hook**: before allowing a turn to end with `AgentDecision`, it checks for explicit verification (under strict mode, injects a reminder and Denies, up to 3 times) — it is **not** a plan-step-completion tracker;
- User decisions go through `Op::PlanApproval { id, choice }`, paired with `PlanRequestEvent.plan_id` / `PlanReadyEvent.plan_id` in the waiter. `PlanApprovalChoice` has **3 variants** (there is no option `3 = abort`):
  - `auto_mode`: approve (`Enter` → switch to `Plan`; `Exit` → switch back to the default `PermissionMode::Auto`; `accept_edits` is deprecated);
  - `manual_approve`: approve (`Enter` → switch to `Plan`; `Exit` → switch to `PermissionMode::Prompt`);
  - `revise`: reject / request revision (`Enter` → remain unchanged; `Exit` → stay in `Plan` and emit `EventMsg::PlanRejected` so the agent revises the plan).
- If the user interrupts a Plan mode turn via `Op::Interrupt`, the next `pre_loop` injects a `## Previous Turn` continuity hint.

## 5. Headless Semantics (`zhuye exec --plan-mode`)

In single-turn headless runs without an interactive modal, the agent
completes read-only research in Plan mode and **must call `ExitPlanMode`**
to emit `PlanReady` / `PlanApproved`:

- When `zhuye exec` receives `EventMsg::PlanReady`, it automatically submits `Op::PlanApproval { choice: manual_approve }` followed by `Op::Interrupt` and exits with code **`0`**;
- If the turn ends without calling `ExitPlanMode` (e.g., plain text output only or failure before emitting a plan), the process exits with **`122`** (`PLAN_MODE_EXIT_CODE`, see `ExecArgs::plan_mode`) for scripted callers to detect and retry.

## 6. Plan Mode vs `PermissionMode::Plan`

The enforcement of `--plan-mode` comes from `PlanModeGate` (`PreToolUse`
blanket-denying non-allowlisted tools) and `pre_loop` stripping `write`/`edit`
from the LLM schema, **not** from `PermissionMode::Plan` alone — the latter
only signals the active mode to approvals and orchestration. All entry points
configure both together:

| Entry point | permission mode | PlanModeGate (hosted by default-ON `plan-mode` bundled plugin) |
|---|---|---|
| `zhuye exec` / `serve` | `headless::bootstrap_session` (`bootstrap_normal` / `bootstrap_resumed`) | `zhuye_session::default_runtime_plugins` → `PlanModePlugin` (on by default; `--plan-mode` fails closed at startup if `plan-mode` is disabled or stripped by `profile = "pure"`, and runtime `Op::EnterPlanMode`/`PlanApproval` return `Error(code = "plugin_disabled")` + `submission_closed`) |
| `ZhuyeBuilder::plan_mode(true)` / `zhuye-py` | `zhuye::builder` / `zhuye_py` (delegating to `build_async`) | same as above (returns `BuilderError::PlanModePluginDisabled` on conflict) |

## 7. Design Principles (Why It Is Cut This Way)

- **Request and switch are separated**: `EnterPlanMode` only emits an
  event; the transition is driven by user approval — both tightening
  and loosening permissions require human confirmation, so an agent
  never grants itself privileges;
- **Hook + schema trimming rather than special-case flags**: tool-surface
  enforcement lives in `PlanModeGate` and `pre_loop`, keeping
  `PermissionMode` pure data so other modes (`PermissionMode::Prompt`, etc.)
  share the same mechanism;
- **Protocol pairing**: `PlanRequestEvent.plan_id` / `PlanReadyEvent.plan_id`
  ↔ `Op::PlanApproval.id` via `PlanCoordinator` is isomorphic to
  `ask_user_question` / approval gates, adding zero new client concepts.
