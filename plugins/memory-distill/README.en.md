# memory-distill — Local GGUF Memory Distillation & Semantic Consolidation Plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

An independently distributed plugin (not bundled into the main `zhuye` runtime binary), shared across both the CLI and Desktop app. It pairs `llama-cpp-2` with a small local GGUF model (recommended: `LiquidAI/LFM2.5-350M-GGUF`, ~209 MiB) to asynchronously distill durable facts after turns settle, enrich entries with bilingual search keywords at write time, and run two-stage BM25 + LLM semantic deduplication/conflict detection.

**Zero read-path latency**: online retrieval remains deterministic via ZhuYe's built-in `bm25` / SQLite FTS5 engine, directly benefiting from the keyword anchors added at write time.

## Installation (CLI & Desktop Shared)

Plugins install into `~/.zhuye/plugins/cache/` and read `[plugins.config.memory-distill]` from `~/.zhuye/config.toml`, so one setup works across both CLI and Desktop.

### Option A: Prebuilt Standalone Plugin Archive (Recommended)

Download the standalone release asset matching your OS/architecture from GitHub Releases (published alongside main `v*` releases and standalone `plugin-memory-distill-v*` releases for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and `x86_64-pc-windows-msvc`; Windows also ships a `.zip`), and install directly from the `.tar.gz` archive:

<!-- BEGIN:PLUGIN_DOWNLOADS_EN -->
| OS | Architecture | Format | Download (`v0.1.0`) |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 Download](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_EN -->

> Note: Windows `arm64` (`aarch64-pc-windows-msvc`) is in Phase 2 validation (tested via manual `workflow_dispatch` `include_windows_arm64` in [`.github/workflows/release-plugin-memory-distill.yml`](../../.github/workflows/release-plugin-memory-distill.yml)) and is not yet included in official Release assets; on Windows ARM64, please follow Option B (Build from Source) below.

```bash
zhuye plugin install ./zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable memory-distill@inline
```

To merge multiple platforms into one shared plugin directory (e.g., macOS host + Linux container), extract multiple platform archives into the same `memory-distill/` directory — binaries live under `bin/<target-triple>/` without overwriting each other and are auto-selected by host OS/arch at load time.

### Option B: Build from Source

Requires `cmake` and a C++17 toolchain (`--mock` builds without `llama-cpp-2`):

```bash
./scripts/plugins/build_memory_distill_plugin.sh
zhuye plugin install plugins/memory-distill --scope user
zhuye plugin enable memory-distill@inline
```

Flags: `--fast`, `--target <triple>`, `--cuda`, `--vulkan`, `--cpu-only`, `--static-stdcxx`, `--mock`, `--package` (produces standalone archives under `dist/`).

## Model Setup & Configuration

```bash
./scripts/models/download_lfm_model.sh    # Downloads LFM2.5-350M-QAD-Q4_0.gguf (~209 MiB) to ~/.zhuye/models/
```

Add to `~/.zhuye/config.toml` (or configure via Desktop Extension Center):

```toml
[plugins.config.memory-distill]
model_path = "~/.zhuye/models/LFM2.5-350M-QAD-Q4_0.gguf"
write_mode = "staging"
auto_distill_on_turn = true
enrich_keywords = true
auto_consolidate_every = 10
```

> [!WARNING]
> **Model License Notice**: The plugin code is `Apache-2.0`, while `LiquidAI/LFM2.5-350M-GGUF` uses **`LFM Open License v1.0`** (restricts commercial use for entities with annual revenue ≥ \$10,000,000 USD). For unrestricted commercial deployments, point `model_path` to an Apache-2.0 / MIT licensed GGUF model.
