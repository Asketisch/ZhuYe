# CLI Reference

<p align="center">  <a href="cli.md">中文</a> · <b>English</b>  </p>

> Full list and usage of the subcommands of the `zhuye` binary. The
> single `zhuye` binary is produced by the `cli` crate and has
> 26 top-level subcommands, **no `tui` subcommand** (the TUI has been
> split out into the separate repository
> [ZhuYe-CLI](https://github.com/Demon1019/ZhuYe-CLI) / [ZhuYe-Desktop](https://github.com/Demon1019/ZhuYe-Desktop)), and **no
> `import` subcommand either**. For the complete parameter list of each
> command,
> use `zhuye <command> --help`.

## Installation & Supported Platforms

Prebuilt `zhuye` CLI archives ship with every `v*` release on [GitHub Releases](https://github.com/Asketisch/ZhuYe/releases), are bundled in the Python / TypeScript SDKs (`pip install zhuye` / `npm install zhuye`), and can also be built from source (**Rust 1.89+**, edition 2024):

| OS | CPU Architecture | Target Triple | GitHub Release Archive | Baseline & Build Runner |
|---|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.dmg` (Finder drag or `install.sh`) | Native on `macos-15` |
| macOS | Intel (`x86_64`) | `x86_64-apple-darwin` | `.dmg` (Finder drag or `install.sh`) | Cross-compiled on `macos-15` |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz` | `ubuntu-22.04` (glibc ≥ 2.35) |
| Linux | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz` | `ubuntu-24.04-arm` (glibc ≥ 2.39) |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.zip` | `windows-latest` (MSVC) |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.zip` | `windows-11-arm` (MSVC) |

- Other targets (such as Linux `musl` / Alpine): build from source with `cargo build --release -p cli` or `./scripts/dist/build.sh --dist`.

## Overview

| Command | What it does |
|---------|--------------|
| `exec` | run one headless turn and exit; events written to stdout as JSONL |
| `serve` | persistent stdio JSONL session server (the protocol entry point for the Python / TS SDKs) |
| `mcp-serve` | expose workspace search / graph / memory / task read-only tools as a standard stdio MCP server |
| `discussion` | run a multi-agent discussion from a TOML config file |
| `task` | structured tasks + team management (TaskCreate / TaskList / TeamCreate, etc.) |
| `pipeline` | run a DAG pipeline (team-plan → team-prd → team-exec → team-verify) |
| `plugin` | install / list / enable / disable / uninstall plugins + marketplace management |
| `mcp` | list / add / remove / test / OAuth login / show MCP server configuration |
| `lsp` | list / view LSP server configuration |
| `hooks` | built-in hook on/off management (state persisted in `[hooks].disabled`) |
| `preference` | user-preference review and confirmation (personalization approval gate; state persisted in `preferences.json`) |
| `skill` | Skill marketplace & integrity: `install` from GitHub, `lock` (`skills.lock.json`), `verify-lock` |
| `config` | view or edit `~/.zhuye/config.toml` (show / set / unset / edit / ls) |
| `session` | list / view / delete persisted sessions |
| `traces` | view local LLM call records (`~/.zhuye/traces/model-io/`) |
| `login` | configure provider credentials (written to `~/.zhuye/config.toml`) |
| `models` | list / pick the models currently available on a provider (the list is fetched live from the API) |
| `eval` | offline scoring (`score`), isolated scenario replay (`scenario`), and VCR cassette check (`vcr-check`) |
| `secrets` | encrypted key store (set / get / list / delete; AES-256-GCM + machine key) |
| `security` | security scan (`audit`) and audit log hash-chain verification (`audit-verify`) |
| `workspace` | git clone / sync of workspaces |
| `doctor` | environment self-check (config / rollout / mcp / rustc; `--dump-config` prints a snapshot of the effective configuration) |
| `update` | print upgrade notes (offline) |
| `init` | generate an AGENTS.md project description in the current directory (agent context anchor) |
| `version` | print the version number and exit |
| `capabilities` | print this binary's protocol capability manifest (the full set of `Op` / `EventMsg` / `RolloutRecord` wire variants, generated at compile time from protocol sources; `--json` for scripts and downstream consumers) |

## exec — headless single turn

Run one turn and exit. The positional `prompt` argument is optional
(when `--resume` / `-c` / `-r` is given, the prompt is ignored and
resume takes precedence).

| Parameter | Description |
|-----------|-------------|
| `prompt` | user input to run (optional) |
| `--resume <UUID>` | resume a historical session by thread id (replays Message and Compaction records) |
| `-c` / `--continue` | continue the most recent session |
| `-r <N>` | resume by ordinal (1-indexed, newest first) |
| `--agent <NAME>` | agent definition name (`~/.zhuye/agents/` and `{workspace}/.zhuye/agents/`, default `default`) |
| `--prompt-profile <PROFILE>` | prompt profile selection for this session: `default` (ZhuYe default copy) / `auto` (model-matched catalog variant) / explicit layer profile id (e.g. `claude`), equivalent to `/prompt select`; see [prompts.en.md](../specs/prompts.en.md) |
| `--plan-mode` | start in Plan mode (read-only; mutually exclusive with `--full-auto`; fails closed at startup if `plan-mode` is disabled or stripped by `--plugin-profile pure` without whitelist) |
| `--disable-plugin <ID>` | explicitly disable a bundled, gated, or installed plugin (repeatable, e.g. `--disable-plugin smart-prompt`) |
| `--plugin-profile <PROFILE>` | plugin profile preset: `standard` (default-ON suite) / `pure` (pure core base only; alias `--profile`) |
| `--full-auto` / `--yolo` | fully delegated: starts with `PermissionMode::Bubble`, non-high-risk tools are approved automatically, high-risk tools still require manual confirmation |
| `--ephemeral-tasks` | tasks are not persisted (in-memory store) |
| `--ephemeral-teams` | teams are not persisted (in-memory store) |
| `--auto-root` | walk up from cwd to detect the project root (the first directory containing `.git` / `Cargo.toml` / `.zhuye/`) |
| `--image <PATH>` | image attachment, may be passed multiple times (png/jpeg/gif/webp/bmp, single file ≤ 10MiB; mutually exclusive with the resume parameters) |

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "重构这个模块"
./target/debug/zhuye exec --resume <UUID> "继续"
./target/debug/zhuye exec -c          # continue the most recent
```

## serve — persistent session (SDK protocol entry point)

Reads `Submission` line by line from stdin, writes `Event` line by
line to stdout, stderr is logging; multiple turns share the same
session. The Python / TS SDKs both wrap this (see
[sdk.en.md](sdk.en.md)).

| Parameter | Description |
|-----------|-------------|
| `--agent <NAME>` | same as exec |
| `--resume` / `-c` / `-r` | the three resume options, same as exec |
| `--full-auto` / `--yolo`, `--plan-mode` | same as exec; the two are mutually exclusive |
| `--ephemeral-tasks` / `--ephemeral-teams` / `--auto-root` | same as exec |
| `--plugin <ID>` | plugin id to enable explicitly, may be given multiple times; when passed, **overrides** the config's `[plugins].enabled_plugins`, so SDK embedders load precisely (also acts as whitelist under `--plugin-profile pure`) |
| `--disable-plugin <ID>` | plugin id to disable explicitly (repeatable) |
| `--plugin-profile <PROFILE>` | plugin preset: `standard` (default) / `pure` (pure core base; alias `--profile`) |

Difference from `exec`: `serve` has **no** prompt positional argument,
no `--image`, and no `--prompt-profile` (switch prompt profiles over
the live session via `Op::PromptCommand`).

## plugin / marketplace

`zhuye plugin install <path or name@marketplace>` (`--scope` supports
`user` / `project` / `local` / `managed`; local path installs get id
`name@inline`), `list`, `info <id>`, `enable <id>`, `disable <id>`,
`uninstall <id> [--scope ...] --yes`, `show <id>`. All **23** bundled and gated entries in `BUNDLED_PLUGIN_DEFAULTS` (`plan-mode`, `goal-mode`, `smart-prompt`, `web-search`, `notebook`, etc.) support `list` (tagged `[builtin]`), `info`, `enable`, and `disable` directly without a prior `install`.

`zhuye plugin install-release <name> [--repo <owner/repo>] [--tag <tag>] [--triple <triple>]
[--api-base <url>] [--scope ...]` installs a platform package straight from a GitHub
Release (`--repo` defaults to `Asketisch/ZhuYe-Plugins`, or `$ZHUYE_PLUGIN_REPO`): when
`--tag` is omitted, it queries the `catalog` release's `plugins-index.json`, verifies that
`hosts` allows `"cli"`, resolves the per-plugin release tag (e.g. `kms-v0.1.0`), picks
`zhuye-plugin-<name>-<ver>-<triple>.tar.gz` for the host triple (or explicit `--triple` or
arch-independent `any`; stable releases win over prereleases), streams it to disk and
**must** verify it against the `SHA256SUMS.txt` published in the same Release — a missing
manifest or a digest mismatch aborts without touching state. The verified digest is
recorded as `checksum_sha256` in `installed_plugins.json`; the id is `name@inline`, same
as a local install.

`zhuye plugin marketplace` manages plugin marketplaces: `add <name>
--from <github|git|url|file|directory>` (`--repo`, `--url`, `--ref`,
`--sha`, `--path`), `ls`, `refresh [--name <name>]`, `discover
[--topic zhuye-plugin] [--limit 20]`, `remove <name>`. Removing a
`directory` marketplace deletes the registered cache metadata and
**preserves** the original source directory. For full usage and
publishing see [overview.en.md](../plugins/overview.en.md) and
[marketplace.en.md](../plugins/marketplace.en.md).

## Remaining subcommands

- **discussion**: `run -c <TOML> [-o <FILE>]` runs a multi-agent
  discussion from config, and `ls [--discussion-id <UUID>]` lists
  recorded discussions; see the orchestration section of
  [features.en.md](../architecture/features.en.md).
- **task / pipeline**: `task` (`ls` / `show` / `create` / `update` /
  `stop` / `purge`, plus `task team ls|show|create|delete|sync`) and
  `pipeline` (`run -c <TOML> --topic <TEXT> [--failure-policy
  abort|continue_collect] [-o <JSON>] [--input KEY=VALUE]`, `team
  <NAME> --topic <TEXT>`), persisted in `~/.zhuye/tasks/`,
  `~/.zhuye/teams/` (`--ephemeral-*` switches to in-memory).
- **mcp**: `ls` / `add <name>` (`--command` `--args` for stdio and
  `--url` `--header` for http are mutually exclusive; `--timeout-ms`,
  default `30000`) / `remove <name>` / `registry ls|show` / `test
  <name>` (3s timeout) / `auth <name>` (OAuth PKCE login persisted to
  secrets) / `show <name>`; configuration lives in
  `[mcp_servers]`.
- **lsp**: `list` / `status <name>` to view configured LSP servers.
- **hooks**: `ls` / `enable <name>` / `disable <name>`; state
  persisted in `[hooks].disabled`.
- **preference**: `ls` / `accept <key>` / `reject <key>` / `forget <key>` —
  the user side of the personalization approval gate. Preferences the model
  records via the `preference` tool start as `pending` (not injected);
  `accept` moves one to `active`, which from the next turn on is injected as
  the `## 用户偏好` system-prompt section; `reject` stops learning that key.
  State lives in `$ZHUYE_HOME/preferences.json` and is shared with the
  runtime (see the Persona / user preferences section of
  [configuration.en.md](configuration.en.md)).
- **skill install <repo>**: install a skill from a GitHub repository
  (root containing `SKILL.md`) into the user-level
  `~/.zhuye/skills/` (`--dir` to change it).
- **config**: `show [--reveal]` / `set <key> <value>` / `unset <key>` /
  `edit` (opens `$EDITOR`, falling back to `vi`) / `ls`,
  operating on `~/.zhuye/config.toml` (16 of 39 sections hot-reload at
  runtime; see [configuration.en.md](configuration.en.md)).
- **session** / **traces**: `session` (`ls [-n] [--model]` / `show` /
  `rm [--yes]` / `fork [--branch]` / `rename` / `export [-o]` /
  `search [-n] [--json]` / `stats [--workspace]`) and `traces`
  (`ls [-n]` / `show <id>`) for inspecting persisted sessions and
  model-I/O JSONL records.
- **login**: configure provider credentials (`anthropic` /
  `openai` / `ollama` / `google` (`gemini`); `local` is an alias for
  `ollama`); `--api-key` passes the key directly, `--force` skips the
  short-key warning.
- **models**: `list [--provider] [--free-only] [--json]
  [--timeout-secs]` and `pick [--provider] [--free-only] [--prefer]
  [--timeout-secs]` fetch the live catalog from the provider API (exit
  codes: `0` = success, `2` = listing unsupported / unconfigured
  provider, `3` = no matching model).
- **secrets**: `set` (plaintext read from stdin; no key in argv) /
  `get` / `list` / `delete --yes`; AES-256-GCM + machine key.
- **security**: `audit [--path <DIR>]` runs `cargo audit`.
- **workspace**: `ls` / `clone <URL> -d <DEST> [-b <BRANCH>]
  [--depth <N>]`.
- **doctor**: checks config readability, credentials, workspace,
  persistence, and provider status; `--check-network` performs a 3s TCP
  connectivity + `GET /models` metadata probe (not a completion token
  probe); `--dump-config` prints a JSON snapshot of the effective
  configuration (keys show label only).
- **update**: `--check-only` only prints check notes, offline.
- **init**: `--force` overwrites an existing `AGENTS.md` (skipped by
  default).

## Standalone binaries & Exit Codes

- **ZhuYe-CLI / ZhuYe-Desktop**: interactive interfaces live in the
  separate [ZhuYe-CLI](https://github.com/Demon1019/ZhuYe-CLI) and
  [ZhuYe-Desktop](https://github.com/Demon1019/ZhuYe-Desktop)
  repositories; the `zhuye` binary in this framework repo has no `tui`
  subcommand.
- **`exec` exit codes**: `0` = success (also `0` when headless Plan
  Mode reaches `ExitPlanMode` with `ManualApprove` or ends cleanly via
  `Op::Interrupt`); `1` = execution / turn error; `122` = headless Plan
  Mode blocked (plain-text exit without calling `ExitPlanMode`, or
  `Revise` rejection; see [plan-mode.en.md](../architecture/plan-mode.en.md)).

## Global parameters & environment

- `-C` / `--cwd <DIR>`: switch the working directory (available on
  all subcommands).
- Common environment variables: `ZHUYE_MODEL` (model spec;
  `mock` is offline), `ZHUYE_PROVIDER` (active model group override),
  `ZHUYE_BIN` (SDK binary path; resolution priority in
  [sdk.en.md](sdk.en.md)), `ZHUYE_MOCK_SCRIPT` (scripted mock
  replies), `ZHUYE_HOME` (data directory redirect),
  `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS` (remote tool receipt limit,
  default 120s), `EDITOR` (editor used by `zhuye config edit`). The
  full list is in [configuration.en.md](configuration.en.md).
