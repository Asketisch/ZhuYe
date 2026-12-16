# SDK Release Guide (PyPI / npm)

<p align="center">  <a href="release.md">中文</a> · <b>English</b>  </p>

The Python SDK and the TS SDK are published automatically by
`.github/workflows/release-sdks.yml`: **tag `v*` driven + OIDC Trusted
Publishing (no tokens stored in repo secrets)**. The CLI binary release and standalone multi-arch plugin archives for five external binary plugins (`memory-distill`, `kms`, `shell`, `git-tools`, and `computer-use`; `browser` and `code-search` stay local interface/extension shims) in `release.yml` → GitHub Release (with a unified `SHA256SUMS.txt`) are triggered by the same tag with isolated build matrices (`release-plugin-memory-distill.yml` handles `plugin-memory-distill-v*` and keeps Windows ARM64 opt-in via manual `workflow_dispatch` `include_windows_arm64` until validated on `windows-11-arm`, while the other four ship 6 targets including Windows ARM64 and share parameterized `.github/workflows/release-plugin.yml` for `plugin-<name>-v*` out-of-band releases or `workflow_dispatch` dry-runs).

Versions are managed in **four places** (one version number across the
Rust workspace / Python pyproject / Python `__version__` / TS
package.json) via `scripts/release/release_sdk.sh`:

```bash
./scripts/release/release_sdk.sh check        # version consistency + check_docs + build both packages locally (no publish)
./scripts/release/release_sdk.sh check_docs   # check protocol Op coverage in both SDK READMEs and protocol layers
./scripts/release/release_sdk.sh bump 0.2.0   # sync the bump in all four places (idempotent); commit the change
./scripts/release/release_sdk.sh tag 0.2.0    # real release: creates & pushes tag v0.2.0 (omit `v`; ⚠️ triggers both pipelines below)
```

## Pipeline Structure

`release-sdks.yml` has 8 jobs:

| job | what it does |
|---|---|
| `dispatch-guard` | trigger guard (only main / tags may trigger) |
| `gate` | four-place version consistency check + offline tests for both SDKs (mock, no network); on failure, all later jobs are skipped |
| `binaries` | compile `cli` release binaries for 6 platforms |
| `npm-platform` | assemble the 6 platform sub-packages (binary + generated manifest) |
| `pypi` | 6 platform wheels (maturin auto platform tags, embedded binary) |
| `pypi-sdist` | pure source sdist + `twine check` |
| `pypi-publish` | upload all wheels / sdist to PyPI |
| `npm` | publish the main `zhuye` package (dynamically injects pinned `optionalDependencies` for the 6 platform sub-packages before publish, then runs post-publish registry install check) |

The platform matrix is 6: `darwin-arm64` / `darwin-x64` / `linux-x64` /
`linux-arm64` / `win32-x64` / `win32-arm64`.

### Cross-Pipeline Platform, Runner & Artifact Matrix

| OS + Architecture | Target Triple / SDK Slug | Main CLI (`release.yml`) | Python & TS SDKs (`release-sdks.yml`) | Core & GUI Plugins (`kms` / `shell` / `git-tools` / `computer-use`) | `memory-distill` Plugin | Runner & Libc Baseline |
|---|---|---|---|---|---|---|
| macOS `arm64` | `aarch64-apple-darwin` / `darwin-arm64` | `.dmg` | wheel + `zhuye-darwin-arm64` | `.tar.gz` | `.tar.gz` (`--metal`) | `macos-15` (native) |
| macOS `x86_64` | `x86_64-apple-darwin` / `darwin-x64` | `.dmg` | wheel + `zhuye-darwin-x64` | `.tar.gz` | `.tar.gz` (`--cpu-only`) | `macos-15` (cross-compile) |
| Linux `x86_64` | `x86_64-unknown-linux-gnu` / `linux-x64` | `.tar.gz` | wheel + `zhuye-linux-x64` | `.tar.gz` | `.tar.gz` (`--cpu-only --static-stdcxx`) | `ubuntu-22.04` (glibc ≥ 2.35) for CLI/SDK/core/`memory-distill`; `ubuntu-24.04` (glibc ≥ 2.39) for `computer-use` |
| Linux `arm64` | `aarch64-unknown-linux-gnu` / `linux-arm64` | `.tar.gz` | wheel + `zhuye-linux-arm64` | `.tar.gz` | `.tar.gz` (`--cpu-only --static-stdcxx`) | `ubuntu-24.04-arm` (glibc ≥ 2.39) |
| Windows `x86_64` | `x86_64-pc-windows-msvc` / `win32-x64` | `.zip` | `win_amd64` wheel + `zhuye-win32-x64` | `.tar.gz` + `.zip` | `.tar.gz` + `.zip` (`--cpu-only`) | `windows-latest` |
| Windows `arm64` | `aarch64-pc-windows-msvc` / `win32-arm64` | `.zip` | `win_arm64` wheel + `zhuye-win32-arm64` | `.tar.gz` + `.zip` | Phase 2 deferred (manual `include_windows_arm64` validation in `release-plugin-memory-distill.yml`) | `windows-11-arm` |

Five artifact classes are produced: `binary-<slug>` /
`npm-platform-<slug>` / `pypi-wheel-<slug>` / `pypi-sdist` / `npm-pack`.

The npm side publishes **7 packages** in total: the main `zhuye` plus 6
platform sub-packages `zhuye-<os>-<arch>`
(`zhuye-darwin-arm64` / `zhuye-darwin-x64` / `zhuye-linux-x64` /
`zhuye-linux-arm64` / `zhuye-win32-x64` / `zhuye-win32-arm64`); the main
package pins them per
platform via `optionalDependencies`. **Every sub-package must be
registered as a Trusted Publisher separately** — registering only the
main package is not enough.

## Release Rehearsal (nightly schedule + manual, no publish)

Both release pipelines also run in rehearsal mode, using the same workflow
files as the real tag release — so a green rehearsal means the tag release
will not get stuck on building or packaging. Triggers (since 2026-12-14):

- **Nightly schedule**: `release` at 19:00 UTC, `release-sdks` at 19:45 UTC,
  both on `main`;
- **Manual dispatch** (main only): Actions → workflow → Run workflow; keep
  `dry_run = true` on `release-sdks`;
- **Branch pushes (including `main`) no longer trigger a rehearsal**. They
  used to run on every non-docs push to main: roughly 190 runner minutes per
  push, with the two rehearsals competing for macOS runners (queue times of
  up to 12 minutes).

| workflow | runs in the rehearsal | tag-only steps |
|---|---|---|
| `release` | 6-target main distribution packaging + 6-target independent plugin archives (`kms` / `shell` / `git-tools` / `computer-use`) + 5-target `memory-distill` archives + artifact upload + `SHA256SUMS.txt` verification & `gen_release_notes.py` asset-completeness check | attach to GitHub Release (`softprops/action-gh-release`) |
| `release-sdks` | gate, 6-platform binaries, wheels / sdist, sub-package assembly, `npm publish --dry-run`, `twine check`, pre-publish install smoke tests | the three publish steps (PyPI upload, npm sub-packages and main package) and npm post-publish install verification |

- **The rehearsal never publishes**: every publish step requires the ref
  to be a `v*` tag, so it is always skipped when the rehearsal runs on
  `main`.
- Only one run per ref at a time, and a running one is never cancelled
  (`concurrency`). Rehearsal artifacts are kept for 3 days, tag release
  artifacts for 30 days.
- On a commit whose version is already published (e.g. main right after a
  release) `npm publish --dry-run` reports "cannot publish over"; the
  pipeline treats that as a pass (idempotent re-run semantics).
- The `cli` release build is shared between the two rehearsals through one
  Actions cache (`shared-key: release-cli`), which is why `release-sdks` is
  scheduled after `release`. The plugin legs use no cache, leaving the
  10 GB repository-wide cache budget to CI.

**Before pushing a tag, trigger both rehearsals manually and make sure they
are green** (about 20–30 minutes when run in parallel). The overnight
rehearsal validated the commit that was on `main` at the time, not the one
you are about to release — the v0.1.19 DMG packaging failure was exactly the
kind of problem that only surfaced at tag-release time.

## Pre-Release Dry-Run Verification

Before configuring PyPI Pending Publisher / npm Trusted Publisher or before cutting a `v*` tag, verify the dry-run path end-to-end without touching any registry:

1. Run `./scripts/release/release_sdk.sh check_docs` and `./scripts/release/release_sdk.sh check` locally to confirm protocol docs and package builds pass;
2. Trigger **Actions → release-sdks → Run workflow** manually with `dry_run = true`;
3. Inspect the downloaded `pypi-wheel-<slug>`, `pypi-sdist`, `npm-pack`, and `npm-platform-<slug>` artifacts before tagging a real `v*` release.

## Release Checklist (package name settled as `zhuye`)

### Step 0: Package Name

**`zhuye`** on both PyPI / npm (both confirmed unoccupied). The
published name matches the Python import name (`import zhuye`) and the
npm import name (`import { ZhuyeAgent } from 'zhuye'`).

### Step 1: PyPI Side (Pending Publisher)

1. Register a [pypi.org](https://pypi.org) account;
2. Account settings → Publishing → add a **Pending Publisher** (the
   project may not exist yet; the first publish creates it
   automatically). The five-tuple must match the workflow exactly:
   - PyPI project name: `zhuye`
   - Owner: `Asketisch` / Repository: `ZhuYe`
   - Workflow filename: `release-sdks.yml`
   - Environment: `pypi`

### Step 2: npm Side (Trusted Publisher)

npm's Trusted Publisher registration lives in the **package detail
page** settings and requires the package to exist, so the first
version must be published manually once (everything after that goes
through CI):

```bash
cd sdks/typescript && npm whoami   # npm ≥ 11.5.1; run npm login first
npm publish                        # publish the first version manually
```

Then register on the npmjs.com package settings page → Trusted
Publisher (after saving, **a successful publish must complete within
2 days** or the registration expires and must be recreated): Owner
`Asketisch` / Repository `ZhuYe` / Workflow `release-sdks.yml` /
Environment `npm`. **Each of the 6 platform sub-packages
`zhuye-<os>-<arch>` must be registered separately** (including `zhuye-win32-arm64`).

### Step 3: Two-Stage Release (Recommended: Verify Same SHA Before Tagging)

Keep daily development lightweight without extra local rebuilds, and run the two-stage release workflow so the exact verified commit SHA is the one tagged and published:

```bash
# Stage 1: local preflight + 4-place version bump + Cargo.lock refresh + push main + trigger 6-platform rehearsals (no tag yet)
./scripts/release/create_tag.sh --prepare X.Y.Z --dispatch

# Check whether HEAD is green across CI, docs-gate, release, and release-sdks
./scripts/release/create_tag.sh --status X.Y.Z

# Stage 2: once all 4 workflows are green on HEAD, tag & push in-place
./scripts/release/create_tag.sh --tag X.Y.Z
```

- Add `--full` on Stage 1 when shipping core runtime/protocol changes to include `functional` and `e2e-gateway` gates locally;
- Install the tag-only `pre-push` hook via `./scripts/release/git_pre_push_tag_gate.sh --install` (branch pushes pass through immediately; only `v*` / `plugin-*` tag pushes are gated on fast local checks + remote green runs);
- `./scripts/release/release_sdk.sh tag X.Y.Z` enforces the same gate (`--skip-remote-check` for emergencies).

After pushing the tag, watch the two workflows on the Actions page:
`release` (CLI → GitHub Release) and `release-sdks` (SDK → PyPI / npm).
If a publish to either registry fails, fix it and re-run only the
corresponding job of `release-sdks` (the tag does not need to be
re-created).

## Rename Checklist

The package name is settled as `zhuye`; this section is only for a
future rename. When the package / repository name changes, the places
to update (pipelines and scripts do not hard-code the name, so no
changes are needed there):

| Place | file / action |
|---|---|
| PyPI package name | `[project] name` in `sdks/python/pyproject.toml` |
| npm main package name | `name` in `sdks/typescript/package.json` |
| npm platform sub-package names | the `zhuye-${slug}` generation logic in the `npm-platform` job + the main package's `optionalDependencies` |
| repository URL (three places) | root `Cargo.toml` `[workspace.package] repository`, `pyproject.toml` `[project.urls]`, `package.json` `repository`/`homepage`/`bugs` |
| Python package import name (if it changes) | `sdks/python/zhuye/` directory name + `pyproject.toml` `[tool.setuptools]` include |
| this document | the names used in the Step 1/2 registrations above |
| platform side | re-register PyPI Pending Publisher / npm Trusted Publisher under the new names |

Note: once a name is published to real PyPI / npm it is **occupied**;
renaming means abandoning the old name (npm allows unpublish within 72
hours to release it; PyPI does not).

## Install Smoke Tests Built into the Pipeline

Beyond the build checks, `release-sdks.yml` has two layers of
install verification to catch "built but won't install / missing files /
entry import failure" class issues:

- **Before publish (runs on dry-run too)**: Python does a clean-venv
  install of the local wheel, asserting `import zhuye` + **the embedded
  binary resolves and runs `--version`**; npm installs the real packed
  tgz into a clean directory, asserts the ESM `import('zhuye')` exports
  `ZhuyeAgent`, and — when the platform sub-package is already
  resolvable — additionally runs the embedded binary's `--version`
  (on dry-run the sub-package is not yet published, so that assertion
  is skipped and left to post-publish verification);
- **After publish (npm job only)**: installs
  `zhuye@<tag version>` directly from the npm registry with retries to
  guard against CDN propagation lag (`pypi-publish` validates artifacts
  via `twine check` + file count before upload and has no separate
  post-publish registry install job). On failure, re-run only the
  corresponding job on the Actions page — the tag does not need to be
  re-created.

## Plugin Release Download Matrix & Catalog Sync

As the number of prebuilt binary plugins grows, main `v*` GitHub Releases render a structured **CLI & Plugin Download Matrix** at the top of the release body (generated by `scripts/release/gen_release_notes.py` from actual staged archives and [`plugins/catalog.toml`](../../plugins/catalog.toml), placed above GitHub's auto-generated PR list), and standalone plugin workflows reuse the same generator:

1. **Protecting `/releases/latest`**: Standalone plugin workflows (`release-plugin.yml` and `release-plugin-memory-distill.yml`) explicitly set `make_latest: 'false'`, while main `v*` releases keep `make_latest: 'true'` so `/releases/latest` never shifts away from the main release.
2. **Adding or bumping a prebuilt plugin (3-step sync)**:
   - Update `version` in `plugins/<dir>/plugin.toml` (and register new plugins in `plugins/catalog.toml`);
   - If publishing an out-of-band `plugin-<name>-vX.Y.Z` hotfix ahead of the next main `v*` release, temporarily set `release_tag = "plugin-<name>-vX.Y.Z"` in `plugins/catalog.toml` so README download links point to that tag instead of 404ing under `/releases/latest`, and reset it to `"latest"` before cutting the next main `v*` tag (enforced by `scripts/release/create_tag.sh` and `scripts/release/release_sdk.sh tag` via `--require-latest`);
   - Run `python3 scripts/release/sync_plugin_tables.py` to refresh the bilingual README and plugin catalog tables and commit (enforced in CI via `--check` in the `docs-gate` workflow).
