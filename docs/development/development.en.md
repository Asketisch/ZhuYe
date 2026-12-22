# Development Guide

<p align="center">  <a href="development.md">中文</a> · <b>English</b>  </p>

> Building, checking, testing, and end-to-end gates. Project conventions
> (layering, comment rules, capability-coverage checklist) are in
> [AGENTS.md](../../AGENTS.md); test layering and the coverage matrix are in
> [tests/COVERAGE.md](../../tests/COVERAGE.md).

## Common Commands

```bash
make check                                            # cargo check --workspace --exclude py --tests --bins (shared dep graph, skipping py & examples)
make check-all                                        # cargo check --workspace --all-targets (CI parity)
make check-fast C=core                          # single-crate fast type check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                # or make test-fast + make test-doc (parallel via nextest) / make test-core
./tests/run_all.sh functional                         # capability coverage layer
./scripts/smoke/e2e.sh                                      # end-to-end smoke
```

Examples and e2e both run on the offline `ZHUYE_MODEL=mock` model — no
API key needed.

`Makefile` shortcuts: `build` (release), `build-cranelift` (optional nightly Cranelift fast debug build), `run`, `headless`, `check`, `check-all`, `check-fast C=<crate>`, `test`, `test-core`, `test-fast`, `test-doc`, `test-changed`, `dist`, `dist-dry`, `dmg`, `gc`, `gc-deep` (note: `make install` invokes `scripts/dist/build.sh` without `--install`; run `./scripts/dist/build.sh --install` directly to install the binary).

## Crate naming convention

Crate directory = Cargo package name = capability name, with no brand prefix. Each crate pins `[lib] name` to `zhuye_<capability>` (the facade package `facade` uses lib name `zhuye`), so Rust sources such as `use zhuye_core::…` / `use zhuye::…` are unaffected by package names. New crates must set `[lib] name` explicitly (bare package names like `core` collide with the standard library, so the default lib name would conflict). Binary names (`zhuye`, the eval scorer `zhuye-eval-score`, and `mock_*_server` / `mock_plugin_hook` test-helper binaries) and the Python distribution `zhuye-py` / module `zhuye_py` are unchanged.

## Supported Build & Test Platforms

| Dimension | Supported Scope | Notes |
|---|---|---|
| **Core toolchain** | Rust stable **1.89+** (edition 2024) | Workspace MSRV; single codebase compiles across all targets |
| **SDK dev/runtime floors** | Python **≥ 3.10** / Node.js **≥ 18** | Zero runtime third-party dependencies in either SDK |
| **Release/build targets** | `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | On macOS cross-compile Intel via `./scripts/dist/build.sh --dist --target=x86_64-apple-darwin`; on Windows run build/packaging scripts under Git Bash + MSVC |
| **CI regression matrix** | [`ci.yml`](../../.github/workflows/ci.yml) (`paths-ignore: ['**.md', 'docs/**']`: `ubuntu-latest` check / fmt / clippy / test (incl. `--doc`) / SDKs + `cross-platform-tests` on `macos-latest`, `windows-latest`, `windows-11-arm`); [`docs-gate.yml`](../../.github/workflows/docs-gate.yml) (always runs for doc/plugin tables, release catalog, coverage count, SDK doc sync, and stale-phrase gates) | Configured under `.github/workflows/` |

## Build Caching & Disk Cleanup

- **Lightweight debuginfo**: The root `Cargo.toml` sets `debug = 0` for external dependencies and `debug = "line-tables-only"` for workspace crates under `dev`/`test` (preserving accurate panic `file:line` traces with smaller `.rlib`s and faster linking); pass `CARGO_PROFILE_DEV_DEBUG=2` temporarily whenever variable-level `lldb` debugging is needed.
- **Hybrid incremental + global `sccache` (recommended across repos)**: `[profile.dev]` enables `incremental = true` for workspace iteration while `[profile.test]` and `[profile.release-fast]` disable `incremental` to prevent incremental directory bloat across test targets and release builds (upstream workspace libs remain incremental under `[profile.dev]`), and per-crate integration tests are consolidated into `tests/it/main.rs` single link units. Cargo only enables incremental compilation for workspace crates, so third-party crates.io dependencies still get full `[build] rustc-wrapper = "sccache"` caching (`SCCACHE_CACHE_SIZE = "15G"` in `~/.cargo/config.toml`). Do **not** export `CARGO_INCREMENTAL=1` in your shell (`sccache` rejects the env var, whereas `incremental = true` in `Cargo.toml` passes through seamlessly). Never put `sccache` in tracked `.cargo/config.toml`.
- **Formatting**: CI enforces `cargo fmt --all -- --check` (~1–2s workspace-wide); avoid style-altering formatters.
- **Bounded automated & manual cleanup**: Cargo 1.100+ stores build units under `target/*/build/<crate>/<hash>/`. Run `make gc` (`GC_DAYS=3` by default; keeps only the newest hot `incremental` session per active crate, prunes cold sessions/examples/tmp and expired build units) or `make gc-deep` when needed, and configure `[cache] auto-clean-frequency = "3 days"` in `~/.cargo/config.toml` for global registry GC.

## More Entry Points

| Entry | Contents |
|------|------|
| [AGENTS.md](../../AGENTS.md) | project overview, dev-flow checklist, verification matrix, conventions |
| [tests/COVERAGE.md](../../tests/COVERAGE.md) | "capability × coverage layer" mapping matrix |
| [tests/live/README.md](../../tests/live/README.md) | free-model configuration, model discovery, and live practice guide |
| [release.en.md](release.en.md) | SDK release process (PyPI / npm) |
| [eval-baseline.en.md](eval-baseline.en.md) | evaluation baseline, offline/gateway suites, and regression gate |
| [scripts/](../../scripts/) | `build.sh` / `bench.sh` / `check_brand_names.py` / `release_sdk.sh` / `discussion_smoke.sh` / `e2e.sh` and other helper scripts |
