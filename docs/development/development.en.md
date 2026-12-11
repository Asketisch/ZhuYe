# Development Guide

<p align="center">  <a href="development.md">中文</a> · <b>English</b>  </p>

> Building, checking, testing, and end-to-end gates. Project conventions
> (layering, comment rules, capability-coverage checklist) are in
> [AGENTS.md](../../AGENTS.md); test layering and the coverage matrix are in
> [tests/COVERAGE.md](../../tests/COVERAGE.md).

## Common Commands

```bash
make check                                            # cargo check --workspace
make check-fast C=core                          # single-crate fast type check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                # or make test-fast + make test-doc (parallel via nextest)
./tests/run_all.sh functional                         # capability coverage layer
./scripts/e2e.sh                                      # end-to-end smoke
```

Examples and e2e both run on the offline `ZHUYE_MODEL=mock` model — no
API key needed.

`Makefile` shortcuts: `build` (release), `run`, `headless`, `check`, `check-fast C=<crate>`, `test`, `test-fast`, `test-doc`, `test-changed`, `dist`, `dist-dry`, `dmg`, `gc`, `gc-deep` (note: `make install` invokes `scripts/build.sh` without `--install`; run `./scripts/build.sh --install` directly to install the binary).

## Crate naming and old-path mapping

Crate directory = Cargo package name = capability name, with no brand prefix. Each crate pins `[lib] name` to `zhuye_<capability>` (the facade package `facade` uses lib name `zhuye`), so Rust sources such as `use zhuye_core::…` / `use zhuye::…` are unaffected by package names. New crates must set `[lib] name` explicitly (bare package names like `core` collide with the standard library, so the default lib name would conflict). Binary names (`zhuye`, `zhuye-*-server`, …) and the Python distribution `zhuye-py` / module `zhuye_py` are unchanged.

| Old directory | New directory | Package | Lib name (unchanged) |
|---|---|---|---|
| `crates/protocol/zhuye-protocol` | `crates/protocol/protocol` | `zhuye-protocol` → `protocol` | `zhuye_protocol` |
| `crates/abilities/zhuye-agent-def` | `crates/abilities/agent-def` | `zhuye-agent-def` → `agent-def` | `zhuye_agent_def` |
| `crates/abilities/zhuye-bm25` | `crates/abilities/bm25` | `zhuye-bm25` → `bm25` | `zhuye_bm25` |
| `crates/abilities/zhuye-compact` | `crates/abilities/compact` | `zhuye-compact` → `compact` | `zhuye_compact` |
| `crates/abilities/zhuye-eval` | `crates/abilities/eval` | `zhuye-eval` → `eval` | `zhuye_eval` |
| `crates/abilities/zhuye-hooks` | `crates/abilities/hooks` | `zhuye-hooks` → `hooks` | `zhuye_hooks` |
| `crates/abilities/zhuye-llm` | `crates/abilities/llm` | `zhuye-llm` → `llm` | `zhuye_llm` |
| `crates/abilities/zhuye-memory` | `crates/abilities/memory` | `zhuye-memory` → `memory` | `zhuye_memory` |
| `crates/abilities/zhuye-notes` | `crates/abilities/notes` | `zhuye-notes` → `notes` | `zhuye_notes` |
| `crates/abilities/zhuye-prompt` | `crates/abilities/prompt` | `zhuye-prompt` → `prompt` | `zhuye_prompt` |
| `crates/abilities/zhuye-recovery` | `crates/abilities/recovery` | `zhuye-recovery` → `recovery` | `zhuye_recovery` |
| `crates/abilities/zhuye-sanitize` | `crates/abilities/sanitize` | `zhuye-sanitize` → `sanitize` | `zhuye_sanitize` |
| `crates/abilities/zhuye-skills` | `crates/abilities/skills` | `zhuye-skills` → `skills` | `zhuye_skills` |
| `crates/abilities/zhuye-tools` | `crates/abilities/tools` | `zhuye-tools` → `tools` | `zhuye_tools` |
| `crates/resources/zhuye-ast` | `crates/resources/ast` | `zhuye-ast` → `ast` | `zhuye_ast` |
| `crates/resources/zhuye-audit` | `crates/resources/audit` | `zhuye-audit` → `audit` | `zhuye_audit` |
| `crates/resources/zhuye-config` | `crates/resources/config` | `zhuye-config` → `config` | `zhuye_config` |
| `crates/resources/zhuye-fs` | `crates/resources/fs` | `zhuye-fs` → `fs` | `zhuye_fs` |
| `crates/resources/zhuye-git` | `crates/resources/git` | `zhuye-git` → `git` | `zhuye_git` |
| `crates/resources/zhuye-permissions` | `crates/resources/permissions` | `zhuye-permissions` → `permissions` | `zhuye_permissions` |
| `crates/resources/zhuye-plugin` | `crates/resources/plugin` | `zhuye-plugin` → `plugin` | `zhuye_plugin` |
| `crates/resources/zhuye-rollout` | `crates/resources/rollout` | `zhuye-rollout` → `rollout` | `zhuye_rollout` |
| `crates/resources/zhuye-sandbox` | `crates/resources/sandbox` | `zhuye-sandbox` → `sandbox` | `zhuye_sandbox` |
| `crates/resources/zhuye-secrets` | `crates/resources/secrets` | `zhuye-secrets` → `secrets` | `zhuye_secrets` |
| `crates/resources/zhuye-telemetry` | `crates/resources/telemetry` | `zhuye-telemetry` → `telemetry` | `zhuye_telemetry` |
| `crates/resources/zhuye-wasm` | `crates/resources/wasm` | `zhuye-wasm` → `wasm` | `zhuye_wasm` |
| `crates/orchestration/zhuye-discussion` | `crates/orchestration/discussion` | `zhuye-discussion` → `discussion` | `zhuye_discussion` |
| `crates/orchestration/zhuye-goal` | `crates/orchestration/goal` | `zhuye-goal` → `goal` | `zhuye_goal` |
| `crates/orchestration/zhuye-pipeline` | `crates/orchestration/pipeline` | `zhuye-pipeline` → `pipeline` | `zhuye_pipeline` |
| `crates/orchestration/zhuye-subagent` | `crates/orchestration/subagent` | `zhuye-subagent` → `subagent` | `zhuye_subagent` |
| `crates/orchestration/zhuye-task` | `crates/orchestration/task` | `zhuye-task` → `task` | `zhuye_task` |
| `crates/integrations/zhuye-browser` | `crates/integrations/browser` | `zhuye-browser` → `browser` | `zhuye_browser` |
| `crates/integrations/zhuye-code-search` | `crates/integrations/code-search` | `zhuye-code-search` → `code-search` | `zhuye_code_search` |
| `crates/integrations/zhuye-computer-use` | `crates/integrations/computer-use` | `zhuye-computer-use` → `computer-use` | `zhuye_computer_use` |
| `crates/integrations/zhuye-git-tools` | `crates/integrations/git-tools` | `zhuye-git-tools` → `git-tools` | `zhuye_git_tools` |
| `crates/integrations/zhuye-integration` | `crates/integrations/integration` | `zhuye-integration` → `integration` | `zhuye_integration` |
| `crates/integrations/zhuye-kms` | `crates/integrations/kms` | `zhuye-kms` → `kms` | `zhuye_kms` |
| `crates/integrations/zhuye-lsp` | `crates/integrations/lsp` | `zhuye-lsp` → `lsp` | `zhuye_lsp` |
| `crates/integrations/zhuye-mcp` | `crates/integrations/mcp` | `zhuye-mcp` → `mcp` | `zhuye_mcp` |
| `crates/integrations/zhuye-memory-distill` | `crates/integrations/memory-distill` | `zhuye-memory-distill` → `memory-distill` | `zhuye_memory_distill` |
| `crates/integrations/zhuye-model-routing` | `crates/integrations/model-routing` | `zhuye-model-routing` → `model-routing` | `zhuye_model_routing` |
| `crates/integrations/zhuye-shell` | `crates/integrations/shell` | `zhuye-shell` → `shell` | `zhuye_shell` |
| `crates/integrations/zhuye-stream` | `crates/integrations/stream` | `zhuye-stream` → `stream` | `zhuye_stream` |
| `crates/runtime/zhuye-cli` | `crates/runtime/cli` | `zhuye-cli` → `cli` | `zhuye_cli` |
| `crates/runtime/zhuye-core` | `crates/runtime/core` | `zhuye-core` → `core` | `zhuye_core` |
| `crates/runtime/zhuye-exec` | `crates/runtime/exec` | `zhuye-exec` → `exec` | `zhuye_exec` |
| `crates/runtime/zhuye` | `crates/runtime/facade` | `zhuye` → `facade` | `zhuye` |
| `crates/runtime/zhuye-py` | `crates/runtime/py` | `zhuye-py` → `py` | `zhuye_py` |
| `crates/runtime/zhuye-session` | `crates/runtime/session` | `zhuye-session` → `session` | `zhuye_session` |

Downstream projects that depend on this repo through the `zhuye-agent` submodule only need to change root `Cargo.toml` when bumping the submodule pointer; no Rust source changes. Cargo has no nested workspaces, and the crates in this repo inherit dependencies from the **downstream root** `[workspace.dependencies]` through bare package-name keys such as `llm = { workspace = true }`. So every crate needs two entries: the downstream's own old key (add `package`, swap the path) plus a bare package-name key for internal inheritance (same path, same features):

```toml
# old
zhuye-llm = { path = "zhuye-agent/crates/abilities/zhuye-llm", features = ["experimental"] }
# new: keep the old key, extern identifier stays zhuye_llm
zhuye-llm = { package = "llm", path = "zhuye-agent/crates/abilities/llm", features = ["experimental"] }
# new: bare package-name key for crates inside zhuye-agent
llm       = { path = "zhuye-agent/crates/abilities/llm", features = ["experimental"] }
# facade: lib name is still zhuye
zhuye     = { package = "facade", path = "zhuye-agent/crates/runtime/facade" }
facade    = { path = "zhuye-agent/crates/runtime/facade" }
```

Run `python3 scripts/migrate_downstream_paths.py --check <downstream repo>` to preview, then drop `--check` to apply the bulk rewrite.

## Supported Build & Test Platforms

| Dimension | Supported Scope | Notes |
|---|---|---|
| **Core toolchain** | Rust stable **1.89+** (edition 2024) | Workspace MSRV; single codebase compiles across all targets |
| **SDK dev/runtime floors** | Python **≥ 3.10** / Node.js **≥ 18** | Zero runtime third-party dependencies in either SDK |
| **Release/build targets** | `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | On macOS cross-compile Intel via `./scripts/build.sh --dist --target=x86_64-apple-darwin`; on Windows run build/packaging scripts under Git Bash + MSVC |
| **CI regression matrix** | [`ci.yml`](../../.github/workflows/ci.yml) (`paths-ignore: ['**.md', 'docs/**']`: `ubuntu-latest` check / fmt / clippy / test / docs / SDKs + `cross-platform-tests` on `macos-latest`, `windows-latest`, `windows-11-arm`); [`docs-gate.yml`](../../.github/workflows/docs-gate.yml) (always runs for doc/plugin tables, release catalog, coverage count, SDK doc sync, and stale-phrase gates) | Configured under `.github/workflows/` |

## Build Caching & Disk Cleanup

- **Lightweight debuginfo**: The root `Cargo.toml` sets `debug = 0` for external dependencies and `debug = "line-tables-only"` for workspace crates under `dev`/`test` (preserving accurate panic `file:line` traces with smaller `.rlib`s and faster linking); pass `CARGO_PROFILE_DEV_DEBUG=2` temporarily whenever variable-level `lldb` debugging is needed.
- **Global `sccache` (recommended across repos)**: Because `[profile.dev]` sets `incremental = false` (`[profile.release-fast]` keeps `incremental = true`), configuring `[build] rustc-wrapper = "sccache"` and `[env] SCCACHE_CACHE_SIZE = "15G"` in your user-level `~/.cargo/config.toml` shares cache objects across sibling repos without polluting tracked `.cargo/config.toml` files.
- **Formatting**: CI enforces `cargo fmt --all -- --check` (~1–2s workspace-wide); avoid style-altering formatters.
- **Automated & manual cleanup**: Cargo 1.100+ stores build units under `target/*/build/<crate>/<hash>/`. Run `make gc` (`GC_DAYS=7` by default) or `make gc-deep` when needed, and configure `[cache] auto-clean-frequency = "3 days"` in `~/.cargo/config.toml` for global registry GC.

## More Entry Points

| Entry | Contents |
|------|------|
| [AGENTS.md](../../AGENTS.md) | project overview, dev-flow checklist, verification matrix, conventions |
| [tests/COVERAGE.md](../../tests/COVERAGE.md) | "capability × coverage layer" mapping matrix |
| [tests/live/README.md](../../tests/live/README.md) | free-model configuration, model discovery, and live practice guide |
| [release.en.md](release.en.md) | SDK release process (PyPI / npm) |
| [eval-baseline.en.md](eval-baseline.en.md) | evaluation baseline, offline/gateway suites, and regression gate |
| [scripts/](../../scripts/) | `bench.sh` / `package_plugin.sh` / `check_brand_names.py` / `release_sdk.sh` / `discussion_smoke.sh` / `e2e.sh` and other helper scripts |
