# Development Guide

<p align="center">  <a href="development.md">中文</a> · <b>English</b>  </p>

> Building, checking, testing, and end-to-end gates. Project conventions
> (layering, comment rules, capability-coverage checklist) are in
> [AGENTS.md](../AGENTS.md); test layering and the coverage matrix are in
> [tests/COVERAGE.md](../tests/COVERAGE.md).

## Common Commands

```bash
make check                                            # cargo check --workspace
make check-fast C=zhuye-core                          # single-crate fast type check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                # or make test-fast + make test-doc (parallel via nextest)
./tests/run_all.sh functional                         # capability coverage layer
./scripts/e2e.sh                                      # end-to-end smoke
```

Examples and e2e both run on the offline `ZHUYE_MODEL=mock` model — no
API key needed.

## Supported Build & Test Platforms

| Dimension | Supported Scope | Notes |
|---|---|---|
| **Core toolchain** | Rust stable **1.89+** (edition 2024) | Workspace MSRV; single codebase compiles across all targets |
| **SDK dev/runtime floors** | Python **≥ 3.10** / Node.js **≥ 18** | Zero runtime third-party dependencies in either SDK |
| **Release/build targets** | `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | On macOS cross-compile Intel via `./scripts/build.sh --dist --target=x86_64-apple-darwin`; on Windows run build/packaging scripts under Git Bash + MSVC |
| **CI regression matrix** | `ubuntu-latest` (full check / fmt / clippy / nextest / docs / SDKs) + `cross-platform-tests` (`macos-latest`, `windows-latest`, `windows-11-arm`) | Configured in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) |

## Build Caching & Disk Cleanup

- **Lightweight debuginfo**: The root `Cargo.toml` sets `debug = 0` for external dependencies and `debug = "line-tables-only"` for workspace crates under `dev`/`test` (preserving accurate panic `file:line` traces with smaller `.rlib`s and faster linking); pass `CARGO_PROFILE_DEV_DEBUG=2` temporarily whenever variable-level `lldb` debugging is needed.
- **Global `sccache` (recommended across repos)**: Because `dev` and `test` disable `incremental = false`, configuring `[build] rustc-wrapper = "sccache"` and `[env] SCCACHE_CACHE_SIZE = "15G"` in your user-level `~/.cargo/config.toml` shares cache objects across sibling repos without polluting tracked `.cargo/config.toml` files.
- **Formatting**: CI enforces `cargo fmt --all -- --check` (~1–2s workspace-wide); avoid style-altering formatters.
- **Automated & manual cleanup**: Cargo 1.100+ stores build units under `target/*/build/<crate>/<hash>/`. Run `make gc` (`GC_DAYS=7` by default) or `make gc-deep` when needed; configure `[cache] auto-clean-frequency = "3 days"` in `~/.cargo/config.toml` for global registry GC, and optionally schedule `~/.local/bin/zhuye-cargo-gc` to enforce a hard disk budget automatically.

## More Entry Points

| Entry | Contents |
|------|------|
| [AGENTS.md](../AGENTS.md) | project overview, dev-flow checklist, verification matrix, conventions |
| [tests/COVERAGE.md](../tests/COVERAGE.md) | "capability × coverage layer" mapping matrix |
| [tests/live/README.md](../tests/live/README.md) | free-model configuration, model discovery, and live practice guide |
| [docs/release.md](release.md) | SDK release process (PyPI / npm) |
| [scripts/](../scripts/) | bench / full_link / discussion_smoke and other helper scripts |
