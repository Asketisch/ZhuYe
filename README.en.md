# ZhuYe

<p align="center"><img src="res/logo.png" alt="Official ZhuYe logo" width="180"></p>

<p align="center">“折烛夜一花，倾与二君子尝。”<br><sub>——《纂异记·嵩岳嫁女》</sub></p>

<p align="center">
  <a href="README.md">中文</a> · <b>English</b>
</p>

<p align="center">
  <a href="https://github.com/Asketisch/ZhuYe/actions/workflows/ci.yml"><img src="https://github.com/Asketisch/ZhuYe/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square" alt="License: Apache-2.0"></a>
  <a href="#supported-platforms--architectures"><img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-2ea44f?style=flat-square" alt="Supported platforms"></a>
  <a href="#supported-platforms--architectures"><img src="https://img.shields.io/badge/arch-x86_64%20%7C%20arm64-2ea44f?style=flat-square" alt="Supported architectures"></a>
  <a href="https://pepy.tech/projects/zhuye"><img src="https://static.pepy.tech/personalized-badge/zhuye?period=total&units=international_system&left_color=grey&right_color=brightgreen&left_text=PyPI%20installs" alt="PyPI installs"></a>
  <a href="https://www.npmjs.com/package/zhuye"><img src="https://img.shields.io/npm/dt/zhuye?style=flat-square&label=npm%20installs" alt="npm installs"></a>
  <a href="https://github.com/Asketisch/ZhuYe/releases/latest"><img src="https://img.shields.io/github/downloads/Asketisch/ZhuYe/total?style=flat-square&label=release%20downloads" alt="Release total downloads"></a>
  <a href="https://github.com/Asketisch/ZhuYe/stargazers"><img src="https://img.shields.io/github/stars/Asketisch/ZhuYe?style=flat-square&label=stars" alt="GitHub Stars"></a>
</p>

ZhuYe is an **AI agent runtime framework** written in **Rust**. Embed it into your own product, and agents run natively inside your app — reading code, editing files, calling tools, orchestrating models, and collaborating on complex tasks.

It is not a ready-made terminal coding assistant — a finished product is the house, and ZhuYe is the framework chassis for building it.

## Core Capabilities

| Capability | What It Does | Details |
|---|---|---|
| **One Engine, Three Modes** | Embed directly as a Rust library, run single turns via CLI, or drive long-running sessions via Python / TypeScript SDKs; host-language functions become LLM-callable tools on registration | [SDK Guide](docs/guides/sdk.en.md) |
| **Multi-Model & Smart Routing** | Native support for Anthropic, OpenAI, Ollama, Google AI (Gemini), and OpenAI-compatible gateways; picks model-tuned prompts, supports routing strategies (`sticky` / `rotate` / `usage` / `expiry_first`), intent tiering, and adaptive circuit breaking, and swaps exhausted credentials/fallbacks | [Prompts](docs/specs/prompts.en.md) · [Model Routing](plugins/model-routing/README.md) · [Smart Switch](plugins/smart-switch/README.md) |
| **Context & Cost Control** | Prunes locally near the context limit and escalates to model summarization only when needed; truncates or offloads large tool outputs with byte-ranged retrieval (`spill-locator`); optional prompt-cache warming driven by expected cost savings | [Features & Boundaries](docs/architecture/features.en.md) · [Configuration](docs/guides/configuration.en.md) |
| **Long-Term Memory & Preferences** | Isolates project and user memories per agent, recalls relevant entries per turn, and coordinates lease-based consolidation (`memory-curator`); learned user preferences stay pending until confirmed | [How Memory Works](#how-long-term-memory-works) |
| **Multi-Agent Orchestration** | Built-in sync/async sub-agents, isolated concurrent side channels (including read-only `/btw` aside Q&A and blind multi-model comparison `arena`), role discussions, team tasks, conditional/parallel DAG pipelines, and goal mode | [Architecture](docs/architecture/architecture.en.md) |
| **Composable Plugin System** | Bundle commands, sub-agents, skills, hooks, MCP servers (with PKCE S256 OAuth over HTTP), and WASM tools in one hot-reloadable plugin; includes default-on bundled runtime plugins for reversible privacy masking, deliverables, aside Q&A, blind comparison, skill curation, turn metering, and bounded script orchestration | [Plugin Guide](docs/plugins/overview.en.md) |
| **Three-Layer Safety Gates** | Permission approvals (including parameter-edit re-authorization `ApproveEdited`) + hooks (16 event types, 9 action decisions + `Combined`) + OS-level sandboxing (macOS Seatbelt / Linux Landlock with outbound domain allowlist & strict network mode), paired with prompt-injection guards, reversible outbound/stream masking, and audit logs | [Tools & Hooks](docs/specs/tools-and-hooks.en.md) · [Sanitization](docs/specs/sanitize.en.md) |
| **Session Resume & Stable Protocol** | Full JSONL session logs with resume/fork by ID, latest session, or ordinal; frozen Protocol v0 evolves additively so SDKs handle new events gracefully | [CLI Reference](docs/guides/cli.en.md) · [Protocol Spec](sdks/PROTOCOL.en.md) |

## Family Projects

| Project | Description | Repository |
|---|---|---|
| ZhuYe-CLI | A ZhuYe harness that runs inside the terminal | https://github.com/Asketisch/ZhuYe-CLI |
| ZhuYe-Desktop | A cross-platform desktop ZhuYe harness | https://github.com/Asketisch/ZhuYe-Desktop |

## Supported Platforms & Architectures

| Platform | Standalone CLI ([Releases](https://github.com/Asketisch/ZhuYe/releases)) | Python / TS SDK | Sandbox & Minimum Runtime |
|---|---|---|---|
| **macOS** Apple Silicon (`arm64`) | `.dmg` | Wheel (`arm64`) · `zhuye-darwin-arm64` | Full **Seatbelt** sandbox |
| **macOS** Intel (`x86_64`) | `.dmg` | Wheel (`x86_64`) · `zhuye-darwin-x64` | Full **Seatbelt** sandbox |
| **Linux** `x86_64` | `.tar.gz` | Wheel (`x86_64`) · `zhuye-linux-x64` | **Landlock ABI v3 + seccomp**; glibc ≥ 2.35 |
| **Linux** `arm64` | `.tar.gz` | Wheel (`aarch64`) · `zhuye-linux-arm64` | **Landlock ABI v3 + seccomp**; glibc ≥ 2.39 |
| **Windows** `x86_64` | `.zip` | Wheel (`win_amd64`) · `zhuye-win32-x64` | Native execution; **bash OS file/network sandbox not yet wired** |
| **Windows** `arm64` | `.zip` | Wheel (`win_arm64`) · `zhuye-win32-arm64` | Native execution; **bash OS file/network sandbox not yet wired** |

<details>
<summary>Full matrix (Target Triple · prebuilt plugin coverage · build notes · sandbox details)</summary>

| OS | CPU Architecture | Target Triple | Standalone CLI | Python / TS SDK | Prebuilt Plugins | Runtime & OS Sandbox Notes |
|---|---|---|---|---|---|---|
| **macOS** | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.dmg` | Wheel (`arm64`) · `zhuye-darwin-arm64` | All 5 (`memory-distill` with Metal) | Full **Seatbelt** sandbox support (including nested deny rules) |
| **macOS** | Intel (`x86_64`) | `x86_64-apple-darwin` | `.dmg` (`macos-15` cross-build) | Wheel (`x86_64`) · `zhuye-darwin-x64` | All 5 (`memory-distill` `--cpu-only`) | Full **Seatbelt** sandbox support |
| **Linux** | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz` (glibc ≥ 2.35) | Wheel (`x86_64`) · `zhuye-linux-x64` | All 5 (`computer-use` requires glibc ≥ 2.39) | **Landlock ABI v3 + seccomp** sandbox (no nested path deny; `strict_paths` fail-closed available) |
| **Linux** | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz` (glibc ≥ 2.39) | Wheel (`aarch64`) · `zhuye-linux-arm64` | All 5 (glibc ≥ 2.39) | **Landlock ABI v3 + seccomp** sandbox |
| **Windows** | `x86_64` | `x86_64-pc-windows-msvc` | `.zip` | `win_amd64` Wheel · `zhuye-win32-x64` | All 5 (`.tar.gz` + `.zip`) | Native execution; **bash OS file/network sandbox not yet wired** (use macOS / Linux for hard isolation) |
| **Windows** | `arm64` | `aarch64-pc-windows-msvc` | `.zip` (`windows-11-arm`) | `win_arm64` Wheel · `zhuye-win32-arm64` | `kms` / `shell` / `git-tools` / `computer-use` (`.tar.gz` + `.zip`); `memory-distill` in Phase 2 validation | Native execution; **bash OS file/network sandbox not yet wired** |

</details>

- **Other targets (e.g., Linux `musl` / Alpine)**: Build from source with **Rust 1.89+** (edition 2024) via `make build` or `scripts/dist/build.sh --release`; when no bundled binary exists, both SDKs fall back along `options.bin` → `ZHUYE_BIN` → `zhuye` on `PATH`.
- **SDK host runtimes**: **Python ≥ 3.10** (Python SDK) and **Node.js ≥ 18** (TypeScript SDK). See [docs/guides/cli.en.md](docs/guides/cli.en.md), [docs/guides/sdk.en.md](docs/guides/sdk.en.md), and [docs/architecture/features.en.md](docs/architecture/features.en.md) for details.

## Prebuilt Plugins & Extensions

The standalone binary plugins below ship with every GitHub Release as per-platform/per-architecture archives (directly installable via `zhuye plugin install <archive>.tar.gz --scope user`; extract Windows `.zip` archives before installing); direct links for all platforms and source paths are in the collapsible matrix below, or the plugins can be built directly from source:

<!-- BEGIN:PLUGIN_PREBUILT_EN -->
| Plugin | Version | Description | Quick Download |
|---|---|---|---|
| [**kms**](plugins/kms/README.en.md) | `0.1.0` | Local Markdown knowledge base (multi-wiki pagination, grep search, dream) | [tar.gz (macOS arm64)](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**shell**](plugins/shell/README.en.md) | `0.1.0` | Resident shell session pool (background processes, incremental output, stdin, kill) | [tar.gz (macOS arm64)](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**git-tools**](plugins/git-tools/README.en.md) | `0.1.0` | Git workflow helpers (branch/PR/diff probing, checkpoint snapshots, auto-checkpoint) | [tar.gz (macOS arm64)](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**computer-use**](plugins/computer-use/README.en.md) | `0.1.0` | Screen capture, mouse, and keyboard control (xcap + enigo) | [tar.gz (macOS arm64)](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**memory-distill**](plugins/memory-distill/README.en.md) | `0.1.0` | On-device GGUF memory distillation and two-stage semantic consolidation | [tar.gz (macOS arm64)](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) |

<details>
<summary>Full download matrix (source paths · macOS / Linux / Windows)</summary>

| Plugin | Version | Source | macOS | Linux | Windows | Description |
|---|---|---|---|---|---|---|
| [**kms**](plugins/kms/README.en.md) | `0.1.0` | [`plugins/kms/`](plugins/kms/) · [`kms`](crates/integrations/kms) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | Local Markdown knowledge base (multi-wiki pagination, grep search, dream) |
| [**shell**](plugins/shell/README.en.md) | `0.1.0` | [`plugins/shell/`](plugins/shell/) · [`shell`](crates/integrations/shell) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | Resident shell session pool (background processes, incremental output, stdin, kill) |
| [**git-tools**](plugins/git-tools/README.en.md) | `0.1.0` | [`plugins/git-tools/`](plugins/git-tools/) · [`git-tools`](crates/integrations/git-tools) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | Git workflow helpers (branch/PR/diff probing, checkpoint snapshots, auto-checkpoint) |
| [**computer-use**](plugins/computer-use/README.en.md) | `0.1.0` | [`plugins/computer-use/`](plugins/computer-use/) · [`computer-use`](crates/integrations/computer-use) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | Screen capture, mouse, and keyboard control (xcap + enigo) |
| [**memory-distill**](plugins/memory-distill/README.en.md) | `0.1.0` | [`plugins/memory-distill/`](plugins/memory-distill/) · [`memory-distill`](crates/integrations/memory-distill) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | On-device GGUF memory distillation and two-stage semantic consolidation |

</details>

> The repository includes **16** plugin directories in total (the 5 prebuilt standalone plugins above plus local-build `browser`, `code-search`, `plugin-demo`, and 8 gated/in-process plugins). See [plugins/README.en.md](plugins/README.en.md) and [docs/plugins/overview.en.md](docs/plugins/overview.en.md) for the complete catalog.
<!-- END:PLUGIN_PREBUILT_EN -->

## Quick Start & Three Usage Modes

> Requirements: Building from source requires **Rust 1.89+** (edition 2024). If you only need the Python or TypeScript SDK, install the package directly (pre-built binaries are bundled).

### 1. One-Minute Offline Run

Build the CLI and run one turn using the built-in offline `mock` model (no network, no quota consumed):

```bash
cargo build -p cli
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

See [docs/guides/sdk.en.md](docs/guides/sdk.en.md) for complete SDK integration details.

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
| `./scripts/release/workflow.sh` | Interactive sequential test workbench (single-digit `[1-9]` menu) | No | Unified menu for selective checks or pre-tag multi-OS sequential verification (not required for routine dev edits) |
| `./scripts/release/verify_all.sh` | Pre-tag multi-OS GitHub Actions sequential verification | No | Sequentially runs static/docs, `host-rust`, `host-e2e`, macOS dual-arch packaging, Docker Linux x64 / Windows xwin packaging, offline Nightly quality, and artifact/checksum checks (logs under `target/verify-all/`) |
| `./scripts/release/release_preflight.sh` | Local fast static (`--fast`) or full (`--full`) preflight | No | Supports `--docker` for Kiri cross-platform checks |
| `./tests/run_all.sh functional` | Functional coverage & Python/TS SDK bindings | No (`mock` model, zero cost) | Mandatory CI functional gate |
| `tests/live/run.sh` | Protocol shape, event order, usage, and tool-call pairing on real streams | Yes (requires key & quota) | Skips without `ZHUYE_LIVE=1`; see [Live Tests README](tests/live/README.md) |
| `tests/eval/run_quality.sh` | Paired quality and cost evaluation of baseline vs. candidate binaries on a fixed task set | Yes (requires key & quota) | Writes `target/eval-quality/report.json` & `gate.json` (defaults to `observe`, which only records and never fails) |

**Pre-tag full sequential verification (recommended before cutting a new release tag; not needed on every dev change):**

```bash
./scripts/release/workflow.sh             # Direct [1-9] menu ([1] run all & summarize, [6] resume from stage)
./scripts/release/verify_all.sh           # Or run all offline stages sequentially (--ci-only / --from / --keep-going)
```

See [docs/development/release.en.md](docs/development/release.en.md) (`./scripts/release/create_tag.sh`) for the tag-driven release pipeline.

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
| Usage | [docs/guides/cli.en.md](docs/guides/cli.en.md) | CLI subcommands and flags |
| Usage | [docs/guides/sdk.en.md](docs/guides/sdk.en.md) | Python / TypeScript SDKs, PyO3, and remote tool protocol |
| Usage | [docs/guides/configuration.en.md](docs/guides/configuration.en.md) | `config.toml`, hot reload, and environment variables |
| Features | [docs/architecture/features.en.md](docs/architecture/features.en.md) | Full capability list, defaults, and known boundaries |
| Features | [docs/specs/tools-and-hooks.en.md](docs/specs/tools-and-hooks.en.md) | Built-in tools, permissions, and hook specifications |
| Features | [docs/specs/prompts.en.md](docs/specs/prompts.en.md) | Model-aware prompt matching and overrides |
| Architecture | [docs/architecture/architecture.en.md](docs/architecture/architecture.en.md) | 6-layer workspace, protocol contracts, and state graph |
| Architecture | [docs/architecture/plan-mode.en.md](docs/architecture/plan-mode.en.md) | Plan mode protocol and read-only gate design |
| Plugins | [docs/plugins/overview.en.md](docs/plugins/overview.en.md) | Built-in plugins, state model, and troubleshooting |
| Plugins | [docs/plugins/dev-guide.en.md](docs/plugins/dev-guide.en.md) | Plugin development guide (manifest & WASM/WIT specs) |
| Plugins | [docs/plugins/marketplace.en.md](docs/plugins/marketplace.en.md) | Plugin marketplace format and distribution |
| Security | [docs/specs/sanitize.en.md](docs/specs/sanitize.en.md) | Secret/PII redaction, Prompt Guard, and privacy masking |
| Security | [SECURITY.en.md](SECURITY.en.md) | Security policy and vulnerability reporting |
| Development | [docs/development/development.en.md](docs/development/development.en.md) | Development, testing, and toolchain environments |
| Development | [docs/development/release.en.md](docs/development/release.en.md) | Release pipeline for CLI, plugins, and SDKs (PyPI / npm) |
| Development | [docs/development/eval-baseline.en.md](docs/development/eval-baseline.en.md) | Real-task evaluation baseline and comparison |

## License

This project (including the engine, CLI, and Python / TypeScript SDKs) is licensed under [Apache-2.0](LICENSE). Repository: <https://github.com/Asketisch/ZhuYe>.

## Contact & Security

- **Email**: `song.jobmail@gmail.com`
- **Vulnerability Disclosure**: Please do not report security issues in public Issues/PRs; see [SECURITY.en.md](SECURITY.en.md)
