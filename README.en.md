# ZhuYe

<p align="center"><img src="res/logo.png" alt="Official ZhuYe logo" width="180"></p>

<p align="center">“折烛夜一花，倾与二君子尝。”<br><sub>——《纂异记·嵩岳嫁女》</sub></p>

<p align="center">
  <a href="README.md">中文</a> · <b>English</b>
</p>

ZhuYe is an AI agent runtime framework written in Rust. You embed it into your own product, and the agent runs inside your product: reading code, editing files, calling tools, calling models, spawning sub-agents.

It is not a coding assistant for the terminal — for that kind of product, off-the-shelf options are plenty. ZhuYe is the chassis for building agents: a finished product is the house, and ZhuYe is the framework it was built with.

## Core Features

- **Model-aware prompts** — In auto mode, match a built-in variant by exact model name or longest prefix, falling back to the default prompt when unmatched. Select a profile manually or override sections with global or workspace Markdown. Matching applies to the default main agent prompt, built-in tool descriptions, and sub-agent roles without explicit prompt text; custom agent text is preserved. Default mode uses the default prompt; switching profiles in a session invalidates the system prompt snapshot so subsequent requests use the new profile. [Prompts](docs/prompts.en.md) · [Matching code](crates/abilities/zhuye-prompt/src/catalog.rs)
- **Quota-aware switching** — With multiple credentials and fallback models configured, exhausted credentials can be cooled down while other credentials or configured fallback models are tried. The default-enabled `smart-switch` periodically checks supported `check_via` credentials in new, long-running `serve` sessions, cooling exhausted credentials ahead of requests and returning them to rotation after recovery. It emits an event when a group is drained; the host handles any persistent group change. Failed quota checks and responses without quota data preserve an existing exhaustion cooldown. [Smart switch](plugins/smart-switch/README.md)
- **Task-aware model routing** — The default-enabled `model-routing` plugin supports configured reasoning-effort mappings and fallback chains, plus heuristic tier selection based on input complexity, tool needs, and failures. Downgrade hysteresis reduces switching; automatic tiering requires configured tiers and models, and changes to `[routing]` / `[subagent_models]` hot-reload into the mounted routing plugin and subagent registries. [Model routing](plugins/model-routing/README.md)
- **Cost-aware cache warming** — Optional prompt-cache warming uses observed cache usage, built-in model rates, and expected savings to decide whether to replay a short request with the original credential. A changed prompt prefix invalidates the old candidate, and replacing the session cancellation token rebinds cache-warming cancellation accordingly. Warming makes additional model calls and can incur costs; it is disabled by default. [Decision code](crates/abilities/zhuye-llm/src/cache_warming.rs) · [Scheduler](crates/runtime/zhuye-core/src/cache_warming.rs)
- **Composable plugin extensions** — A declarative plugin can combine commands, sub-agents, skills, hooks, MCP servers, and WASM tools. In-process stateful plugins can also contribute tools, hooks, prompt sections, and background tasks. Declarative and in-process plugins support hot reload. Plugin subagents load the Markdown body as their system prompt (falling back to the frontmatter description when the body is empty). Browser control, persistent shell sessions, and desktop interaction are available as plugins. WASM components require the corresponding build feature. Removing a directory-backed plugin marketplace preserves its original directory. [Plugin guide](docs/plugins.en.md)
- **Searchable, manageable long-term memory** — Project and user memories are isolated by agent and stored as Markdown entries and topic files by default. Configure an agent's memory scopes to select content based on the current input and budget; without topic files, the default backend injects all memory when it is small enough. An optional SQLite backend adds FTS5 retrieval, entry versions, and deletion tombstones; subsequent reads and writes first merge detected manual `MEMORY.md` edits. Preferences are stored separately and injected only after user confirmation. [Backend setup](crates/abilities/zhuye-memory/src/backend.rs) · [Retrieval and injection](crates/runtime/zhuye-core/src/graph/nodes/pre_loop.rs)
- **Progressive context management** — Near the context budget, the engine first prunes locally and escalates to model summarization when needed. Session notes are stored as JSONL and injected into later turns; the headless entry point also uses BM25 to recall relevant notes from other sessions. Cross-session recall is not filtered by project with the default Markdown backend; the SQLite backend applies that filter. Large tool results can be truncated or written to disk for later access. [Features and boundaries](docs/features.en.md)
- **Embeddable and orchestrated** — The Rust library, headless CLI, and Python / TypeScript SDKs share an engine; host-language functions can be registered as model tools. An asynchronous sub-agent returns a receipt immediately; its result is injected into the current turn and, when a recorder is configured, recorded on a best-effort basis. Interrupting the parent turn cancels it. User-driven side channels run in independent sessions with separate cancellation and concurrency limits, without writing to the main session history. Role discussions, teams, DAG pipelines, and goal mode are also available. [SDK](docs/sdk.en.md) · [Turn completion code](crates/runtime/zhuye-core/src/graph/nodes/check_stop.rs) · [Side-channel driver](crates/runtime/zhuye-core/src/side_channel/driver.rs)

## How Long-Term Memory Works

- **Separate scopes**: Project memory lives under `.zhuye/agent-memory/<agent>/` in the workspace, so project conventions can be versioned. User memory lives in ZhuYe's user data directory and can be used across projects. Both are separated by agent name; `MEMORY.md` holds entries and `topics/` can hold longer subjects.
- **Recall for the current input**: After configuring an agent's memory scopes, the engine searches with the latest user input in the turn. The default backend ranks relevant entries with BM25 and prioritizes later entries among non-matches, with an 8,000-character injection limit; retrieval is cached within the turn. Without topic files, the default backend injects all memory when it fits. [Retrieval code](crates/abilities/zhuye-memory/src/retrieval/sections.rs)
- **Agent-managed entries**: The `memory` tool can list, read, write, and remove entries and topics, and consolidate entries. Entry writes support create-only and optimistic locking against an expected value. Read actions request `Auto` permission and writes request `Prompt` permission; the host's policy determines the actual approval. [Tool code](crates/runtime/zhuye-exec/src/tools/memory.rs)
- **Confirmed preferences**: An agent can record observed preference candidates, but they are injected into later sessions only after user confirmation. Cross-process locking and snapshot checks prevent concurrent observations from overwriting a user's rejection. The optional SQLite backend adds FTS5, versions, and deletion tombstones, and merges detected manual projection edits. [Preference tool](crates/runtime/zhuye-exec/src/tools/preference.rs) · [SQLite backend](crates/abilities/zhuye-memory/src/sqlite/mod.rs)
- **Observable memory access**: With a session recorder configured, non-empty memory injection and some writes can record access summaries on a best-effort basis. Session statistics and Markdown exports can report read and write counts; these records are not a complete audit log. [Recording](crates/runtime/zhuye-core/src/graph/nodes/pre_loop.rs) · [Statistics](crates/resources/zhuye-rollout/src/index/stats.rs)

## Quick Start

The engine requires Rust 1.89 (edition 2024). First build the binary:

```bash
cargo build -p zhuye-cli
ZHUYE_MODEL=mock ./target/debug/zhuye exec "hello"
```

`ZHUYE_MODEL=mock` is an explicit offline model — it runs without an API key, and will not be silently swapped for another provider. To use a real model, set `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`. Events flow as JSONL on stdout, tracing logs go to stderr (`zhuye exec | jq` stays free of log noise).

## Real-Model Tests

The two real-model scripts solve different problems and do not replace each other. Both call a real provider; check cost and quota before running them.

**`tests/eval/run_quality.sh`** — paired quality evaluation over a fixed task set. It compares a baseline binary with a candidate binary, validates external artifacts, and reports success rate, latency, token usage, tool calls, and cache metrics:

```bash
export ZHUYE_EVAL_BASELINE=/path/to/baseline-zhuye
export ZHUYE_EVAL_CANDIDATE=/path/to/candidate-zhuye
export ZHUYE_EVAL_MODEL=<provider-model-id>
export ZHUYE_EVAL_BASE_URL=<openai-compatible-endpoint>
export ZHUYE_EVAL_API_KEY=<api-key>
export ZHUYE_EVAL_REPETITIONS=3
bash tests/eval/run_quality.sh
```

The report is written to `target/eval-quality/report.json`, and the gate decision to `target/eval-quality/gate.json`. The default `observe` mode records results without changing the exit code for insufficient samples or regressions.

**`tests/live/run.sh`** — the live-model exercise layer. It checks protocol shape, event order, terminal states, usage, and tool-call pairing against real streaming responses; it does not use model answer text as acceptance criteria:

```bash
ZHUYE_LIVE=1 \
ZHUYE_LIVE_BASE_URL=<provider-endpoint> \
ZHUYE_LIVE_API_KEY=<api-key> \
ZHUYE_LIVE_MODELS=<model-id-1,model-id-2> \
bash tests/live/run.sh
```

Without `ZHUYE_LIVE=1`, the suite skips and makes no requests. Model discovery, retries, and budget variables are documented in [tests/live/README.md](tests/live/README.md).

## Three Ways to Use It

**In-process linking (Rust)** — the engine is a library, link it directly into your process:

```rust
use zhuye::{Submission, Zhuye};

let agent = Zhuye::builder("mock").workspace(".").build()?;
let mut stream = agent.submit(Submission::user_input("hello")).await;
while let Some(event) = stream.next().await {
    let _ = event;
}
```

**Headless single turn** — run one turn and exit; the JSONL event stream is ideal for scripts and CI:

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "refactor this module"
```

**Long-running session (Python / TypeScript SDK)** — `zhuye serve` provides a stdio JSONL session service, and the official SDKs wrap it; a function in the host language becomes callable by the model just by registering a name, no rewriting to Rust (inference lives in the Rust engine, business logic stays in your process):

```python
from zhuye import ZhuyeAgent, ToolOutput, ContentBlock

agent = ZhuyeAgent.spawn()
agent.register_tool(
    "get_weather", "查询城市天气",
    {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
    lambda args: ToolOutput(
        content=[ContentBlock(type="text", text=f"{args['city']} 晴")],
        is_error=False, metadata={}, elapsed_ms=0,
    ),
)
for ev in agent.submit("北京天气如何?"):
    if ev["msg"]["type"] == "turn_complete":
        break
agent.close()
```

## SDK Distribution

- **Python** (PyPI): [`pip install zhuye`](https://pypi.org/project/zhuye/) — pure standard library, zero runtime dependencies
- **TypeScript** (npm): [`npm install zhuye`](https://www.npmjs.com/package/zhuye) — isomorphic API

Integration details: [docs/sdk.md](docs/sdk.md).

## Documentation

| Document | Contents |
|------|------|
| [docs/architecture.md](docs/architecture.md) | Architecture: layering, protocol, state transitions, design decisions |
| [docs/features.md](docs/features.md) | Feature list and boundaries |
| [docs/cli.md](docs/cli.md) | CLI reference: subcommands |
| [docs/sdk.md](docs/sdk.md) | SDK and usage guide (Python / TS) |
| [docs/plugins.md](docs/plugins.md) | Plugin usage (manifest, security model, WASM) |
| [docs/plugin-dev-guide.md](docs/plugin-dev-guide.md) | Plugin development guide |
| [docs/configuration.md](docs/configuration.md) | Configuration & environment variables |
| [docs/development.md](docs/development.md) | Development and release process |
| [docs/eval-baseline.md](docs/eval-baseline.md) | Real-task evaluation baseline and before/after comparison |
| [SECURITY.md](SECURITY.md) | Security policy |

## License

The engine and CLI are [Apache-2.0](LICENSE); the Python SDK and the TypeScript SDK each carry MIT in their respective package manifests. Repository: <https://github.com/Asketisch/ZhuYe>.
