# ZhuYe

<p align="center"><img src="res/logo.png" alt="Official ZhuYe logo" width="180"></p>

<p align="center">“折烛夜一花，倾与二君子尝。”<br><sub>——《纂异记·嵩岳嫁女》</sub></p>

<p align="center">
  <a href="README.md">中文</a> · <b>English</b>
</p>

ZhuYe is an **AI agent runtime framework** written in **Rust**. Embed it into your own product, and agents run natively inside your app — reading code, editing files, calling tools, orchestrating models, and collaborating on complex tasks.

It is not a ready-made terminal coding assistant — a finished product is the house, and ZhuYe is the framework chassis for building it.

## Core Capabilities

| Capability | What It Does | Details |
|---|---|---|
| **One Engine, Three Modes** | Embed directly as a Rust library, run single turns via CLI, or drive long-running sessions via Python / TypeScript SDKs; host-language functions become LLM-callable tools on registration | [SDK Guide](docs/sdk.en.md) |
| **Multi-Model & Smart Routing** | Native support for Anthropic, OpenAI, Ollama, Google AI (Gemini), and OpenAI-compatible gateways; picks model-tuned prompts, supports routing strategies (`sticky` / `rotate` / `usage` / `expiry_first`), intent tiering, and adaptive circuit breaking, and swaps exhausted credentials/fallbacks | [Prompts](docs/prompts.en.md) · [Model Routing](plugins/model-routing/README.md) · [Smart Switch](plugins/smart-switch/README.md) |
| **Context & Cost Control** | Prunes locally near the context limit and escalates to model summarization only when needed; truncates or offloads large tool outputs with line-ranged retrieval (`spill-locator`); optional prompt-cache warming driven by expected cost savings | [Features & Boundaries](docs/features.en.md) · [Configuration](docs/configuration.en.md) |
| **Long-Term Memory & Preferences** | Isolates project and user memories per agent, recalls relevant entries per turn, and coordinates lease-based consolidation (`memory-curator`); learned user preferences stay pending until confirmed | [How Memory Works](#how-long-term-memory-works) |
| **Multi-Agent Orchestration** | Built-in sync/async sub-agents, isolated concurrent side channels (including read-only `/btw` aside Q&A and blind multi-model comparison `arena`), role discussions, team tasks, conditional/parallel DAG pipelines, and goal mode | [Architecture](docs/architecture.en.md) |
| **Composable Plugin System** | Bundle commands, sub-agents, skills, hooks, MCP servers (with PKCE S256 OAuth over HTTP), and WASM tools in one hot-reloadable plugin; includes default-on bundled runtime plugins for reversible privacy masking, deliverables, aside Q&A, blind comparison, skill curation, turn metering, and bounded script orchestration | [Plugin Guide](docs/plugins.en.md) |
| **Three-Layer Safety Gates** | Permission approvals (including parameter-edit re-authorization `ApproveEdited`) + hooks (16 event types, 9 action decisions + `Combined`) + OS-level sandboxing (macOS Seatbelt / Linux Landlock with outbound domain allowlist & strict network mode), paired with prompt-injection guards, reversible outbound/stream masking, and audit logs | [Tools & Hooks](docs/tools-and-hooks.en.md) · [Sanitization](docs/sanitize.en.md) |
| **Session Resume & Stable Protocol** | Full JSONL session logs with resume/fork by ID, latest session, or ordinal; frozen Protocol v0 evolves additively so SDKs handle new events gracefully | [CLI Reference](docs/cli.en.md) · [Protocol Spec](sdks/PROTOCOL.md) |

## Family Projects

| Project | Description | Repository |
|---|---|---|
| ZhuYe-CLI | A ZhuYe harness that runs inside the terminal | https://github.com/Asketisch/ZhuYe-CLI |
| ZhuYe-Desktop | A cross-platform desktop ZhuYe harness | https://github.com/Asketisch/ZhuYe-Desktop |

## Prebuilt Plugins & Extensions

The standalone binary plugins below ship with every GitHub Release across 5 targets plus a multi-arch `-universal.tar.gz` archive (directly installable via `zhuye plugin install <archive>.tar.gz --scope user`), or can be built directly from source:

<!-- BEGIN:PLUGIN_PREBUILT_EN -->
| Plugin | Version | Source | Prebuilt Package (Release) | Description |
|---|---|---|---|---|
| [**kms**](plugins/kms/README.en.md) | `0.1.0` | [`plugins/kms/`](plugins/kms/) · [`zhuye-kms`](crates/integrations/zhuye-kms) | [📦 Universal](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-universal.tar.gz) · [All Targets](https://github.com/Asketisch/ZhuYe/releases/latest) | Local Markdown knowledge base (multi-wiki pagination, grep search, dream) |
| [**shell**](plugins/shell/README.en.md) | `0.1.0` | [`plugins/shell/`](plugins/shell/) · [`zhuye-shell`](crates/integrations/zhuye-shell) | [📦 Universal](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-universal.tar.gz) · [All Targets](https://github.com/Asketisch/ZhuYe/releases/latest) | Resident shell session pool (background processes, incremental output, stdin, kill) |
| [**git-tools**](plugins/git-tools/README.en.md) | `0.1.0` | [`plugins/git-tools/`](plugins/git-tools/) · [`zhuye-git-tools`](crates/integrations/zhuye-git-tools) | [📦 Universal](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-universal.tar.gz) · [All Targets](https://github.com/Asketisch/ZhuYe/releases/latest) | Git workflow helpers (branch/PR/diff probing, checkpoint snapshots, auto-checkpoint) |
| [**computer-use**](plugins/computer-use/README.en.md) | `0.1.0` | [`plugins/computer-use/`](plugins/computer-use/) · [`zhuye-computer-use`](crates/integrations/zhuye-computer-use) | [📦 Universal](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-universal.tar.gz) · [All Targets](https://github.com/Asketisch/ZhuYe/releases/latest) | Screen capture, mouse, and keyboard control (xcap + enigo) |
| [**memory-distill**](plugins/memory-distill/README.en.md) | `0.1.0` | [`plugins/memory-distill/`](plugins/memory-distill/) · [`zhuye-memory-distill`](crates/integrations/zhuye-memory-distill) | [📦 Universal](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-universal.tar.gz) · [All Targets](https://github.com/Asketisch/ZhuYe/releases/latest) | On-device GGUF memory distillation and two-stage semantic consolidation |

> The repository includes **15** plugin directories in total (the 5 prebuilt standalone plugins above plus local-build `browser`, `plugin-demo`, and 8 gated/in-process plugins). See [plugins/README.en.md](plugins/README.en.md) and [docs/plugins.en.md](docs/plugins.en.md) for the complete catalog.
<!-- END:PLUGIN_PREBUILT_EN -->

## Quick Start & Three Usage Modes

> Requirements: Building from source requires **Rust 1.89+** (edition 2024). If you only need the Python or TypeScript SDK, install the package directly (pre-built binaries are bundled).

### 1. One-Minute Offline Run

Build the CLI and run one turn using the built-in offline `mock` model (no network, no quota consumed):

```bash
cargo build -p zhuye-cli
ZHUYE_MODEL=mock ./target/debug/zhuye exec "hello"
```

To use a real model, set `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` (or configure model groups in `~/.zhuye/config.toml`). Events stream as pure JSONL to `stdout`, while logs go to `stderr` (`zhuye exec | jq` stays clean).

### 2. Choose Your Integration Mode

| Mode | Best For | Entry Point / Install |
|---|---|---|
| **In-Process Library (Rust)** | Rust applications that want zero subprocess overhead | `zhuye` crate (`Zhuye::builder(...)`) |
| **Headless Single Turn (CLI)** | Scripts, CI jobs, or automation consuming JSONL output per turn | `zhuye exec "..."` |
| **Long-Running Session (Python / TS SDK)** | Embedding into Python or Node.js apps with shared multi-turn state and host-language tools | Python: [`pip install zhuye`](https://pypi.org/project/zhuye/) (stdlib only)<br>TS: [`npm install zhuye`](https://www.npmjs.com/package/zhuye) (isomorphic API) |

### 3. Minimal Examples

**In-Process Library (Rust)**

```rust
use zhuye::{Submission, Zhuye};

let agent = Zhuye::builder("mock").workspace(".").build()?;
let mut stream = agent.submit(Submission::user_input("hello")).await;
while let Some(event) = stream.next().await {
    let _ = event;
}
```

**Headless Single Turn (CLI)**

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "refactor this module"
```

**Long-Running Session & Host Tool (Python SDK, isomorphic in TypeScript)**

```python
from zhuye import ZhuyeAgent, ToolOutput, ContentBlock

agent = ZhuyeAgent.spawn()
agent.register_tool(
    "get_weather", "Query city weather",
    {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
    lambda args: ToolOutput(
        content=[ContentBlock(type="text", text=f"{args['city']} Sunny")],
        is_error=False, metadata={}, elapsed_ms=0,
    ),
)
for ev in agent.submit("How is the weather in Beijing?"):
    if ev["msg"]["type"] == "turn_complete":
        break
agent.close()
```

See [docs/sdk.en.md](docs/sdk.en.md) for complete SDK integration details.

## How Long-Term Memory Works

| Aspect | How It Works |
|---|---|
| **Scoped Storage** | **Project memory** lives in `.zhuye/agent-memory/<agent>/` (shareable in Git); **user memory** lives in ZhuYe's user data directory (shared across projects). Both are isolated per agent with `MEMORY.md` and optional `topics/` files |
| **On-Demand Recall** | Once memory scopes are enabled, each turn retrieves the most relevant entries for the current user prompt (up to 8,000 characters); small memories without topic files are injected in full |
| **Agent-Managed** | Agents can read, write, and organize memories via the built-in `memory` tool (reads auto-approved, writes request permission); manual edits to `MEMORY.md` are also supported |
| **Preference Gate** | Learned preference candidates start as pending and are injected into future sessions only after explicit user confirmation (`zhuye preference accept <key>`) |
| **Backends & Stats** | Uses plain Markdown files by default, with an optional SQLite backend (FTS5 search and versioning); session recorders log read/write counts on a best-effort basis |

## Testing & Evaluation

| Script | What It Verifies | Calls Real Models? | Notes & Output |
|---|---|---|---|
| `./tests/run_all.sh functional` | Functional coverage & Python/TS SDK bindings | No (`mock` model, zero cost) | Mandatory CI functional gate |
| `tests/live/run.sh` | Protocol shape, event order, usage, and tool-call pairing on real streams | Yes (requires key & quota) | Skips without `ZHUYE_LIVE=1`; see [Live Tests README](tests/live/README.md) |
| `tests/eval/run_quality.sh` | Paired quality and cost evaluation of baseline vs. candidate binaries on a fixed task set | Yes (requires key & quota) | Writes `target/eval-quality/report.json` & `gate.json` (defaults to `observe`, which only records and never fails) |

**Run live-model protocol checks:**

```bash
ZHUYE_LIVE=1 \
ZHUYE_LIVE_BASE_URL=<provider-endpoint> \
ZHUYE_LIVE_API_KEY=<api-key> \
ZHUYE_LIVE_MODELS=<model-id-1,model-id-2> \
bash tests/live/run.sh
```

**Run paired quality evaluation:**

```bash
export ZHUYE_EVAL_BASELINE=/path/to/baseline-zhuye
export ZHUYE_EVAL_CANDIDATE=/path/to/candidate-zhuye
export ZHUYE_EVAL_MODEL=<provider-model-id>
export ZHUYE_EVAL_BASE_URL=<openai-compatible-endpoint>
export ZHUYE_EVAL_API_KEY=<api-key>
export ZHUYE_EVAL_REPETITIONS=3
bash tests/eval/run_quality.sh
```

## Documentation

| Category | Document | Contents |
|---|---|---|
| Usage | [docs/cli.en.md](docs/cli.en.md) | CLI subcommands and flags |
| Usage | [docs/sdk.en.md](docs/sdk.en.md) | Python / TypeScript SDKs and remote tool protocol |
| Usage | [docs/configuration.en.md](docs/configuration.en.md) | `config.toml`, hot reload, and environment variables |
| Features | [docs/features.en.md](docs/features.en.md) | Full capability list, defaults, and known boundaries |
| Features | [docs/tools-and-hooks.en.md](docs/tools-and-hooks.en.md) | Built-in tools, permissions, and hook specifications |
| Features | [docs/prompts.en.md](docs/prompts.en.md) | Model-aware prompt matching and overrides |
| Features | [docs/plugins.en.md](docs/plugins.en.md) | Built-in plugins, manifests, and WASM sandboxing |
| Features | [docs/plugin-dev-guide.en.md](docs/plugin-dev-guide.en.md) | Plugin development guide |
| Architecture | [docs/architecture.en.md](docs/architecture.en.md) | 6-layer workspace, protocol contracts, and state graph |
| Security | [docs/sanitize.en.md](docs/sanitize.en.md) | Secret redaction rules for tool outputs |
| Security | [SECURITY.en.md](SECURITY.en.md) | Security policy and vulnerability reporting |
| Development | [docs/development.en.md](docs/development.en.md) | Development and release workflow |
| Development | [docs/eval-baseline.md](docs/eval-baseline.md) | Real-task evaluation baseline and comparison (Chinese) |

## License

This project (including the engine, CLI, and Python / TypeScript SDKs) is licensed under [Apache-2.0](LICENSE). Repository: <https://github.com/Asketisch/ZhuYe>.
