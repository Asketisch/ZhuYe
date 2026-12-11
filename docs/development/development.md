# 开发指南

<p align="center">  <b>中文</b> · <a href="development.en.md">English</a>  </p>

> 构建、检查、测试与端到端门禁。项目约定（分层、注释规范、能力覆盖
> 检查表）见 [AGENTS.md](../../AGENTS.md)；测试分层与覆盖矩阵见
> [tests/COVERAGE.md](../../tests/COVERAGE.md)。

## 常用命令

```bash
make check                                            # cargo check --workspace
make check-fast C=core                          # 单 crate 快速类型检查
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                # 或 make test-fast + make test-doc（nextest 并行加速）
./tests/run_all.sh functional                         # 能力覆盖层
./scripts/e2e.sh                                      # 端到端冒烟
```

examples 和 e2e 都走 `ZHUYE_MODEL=mock` 离线模型，不需要 API key。

`Makefile` 常用目标：`build`（release）、`run`、`headless`、`check`、`check-fast C=<crate>`、`test`、`test-fast`、`test-doc`、`test-changed`、`dist`、`dist-dry`、`dmg`、`gc`、`gc-deep`（注意 `make install` 调用 `scripts/build.sh` 时未传 `--install`，安装二进制请直接运行 `./scripts/build.sh --install`）。

## crate 命名与旧路径对照

crate 目录名 = Cargo 包名 = 功能名，不带品牌前缀；每个 crate 的 `[lib] name` 固定为 `zhuye_<功能>`（门面包 `facade` 的 lib 名为 `zhuye`），因此 Rust 源码里的 `use zhuye_core::…` / `use zhuye::…` 不受包名影响。新增 crate 必须显式写 `[lib] name`（裸包名如 `core` 与标准库同名，默认 lib 名会冲突）。二进制名（`zhuye`、`zhuye-*-server` 等）、Python 分发名 `zhuye-py` / 模块 `zhuye_py` 不变。

| 旧目录 | 新目录 | 包名 | lib 名(不变) |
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

下游项目（以 submodule `zhuye-agent` 依赖本仓库）升级指针时，只需改根 `Cargo.toml`，Rust 源码无需改动。Cargo 不支持嵌套 workspace，本仓库各 crate 以 `llm = { workspace = true }` 这样的裸包名键向**下游根**的 `[workspace.dependencies]` 继承依赖，所以每个 crate 要有两条：下游自己用的旧键（补 `package`、换路径）+ 供内部继承的新包名键（同路径、同 features）：

```toml
# 旧
zhuye-llm = { path = "zhuye-agent/crates/abilities/zhuye-llm", features = ["experimental"] }
# 新:旧键保留,extern 标识符仍是 zhuye_llm
zhuye-llm = { package = "llm", path = "zhuye-agent/crates/abilities/llm", features = ["experimental"] }
# 新:裸包名键,供 zhuye-agent 内部 crate 继承
llm       = { path = "zhuye-agent/crates/abilities/llm", features = ["experimental"] }
# 门面:lib 名仍是 zhuye
zhuye     = { package = "facade", path = "zhuye-agent/crates/runtime/facade" }
facade    = { path = "zhuye-agent/crates/runtime/facade" }
```

可用 `python3 scripts/migrate_downstream_paths.py --check <下游仓库路径>` 预览、去掉 `--check` 执行批量改写。

## 支持的构建与测试平台

| 维度 | 支持范围 | 说明 |
|---|---|---|
| **核心工具链** | Rust stable **1.89+**（edition 2024） | workspace MSRV 要求；运行库与 CLI 全平台同源编译 |
| **SDK 运行时与开发门槛** | Python **≥ 3.10** / Node.js **≥ 18** | 双 SDK 均为零第三方运行时依赖 |
| **支持编译与打包的目标** | `aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc` | macOS 可用 `./scripts/build.sh --dist --target=x86_64-apple-darwin` 交叉编译；Windows 通过 Git Bash + MSVC 运行构建/打包脚本 |
| **CI 跨平台回归矩阵** | [`ci.yml`](../../.github/workflows/ci.yml)（配置 `paths-ignore: ['**.md', 'docs/**']`：`ubuntu-latest` check / fmt / clippy / test / docs / SDK + `macos-latest`、`windows-latest`、`windows-11-arm` 跨平台测试）；[`docs-gate.yml`](../../.github/workflows/docs-gate.yml)（文档/插件表、发版目录、覆盖计数、SDK 文档同步与过期表述门禁常驻运行） | 见 `.github/workflows/` |

## 编译缓存与磁盘清理

- **调试符号轻量化**：根 `Cargo.toml` 已将 `dev`/`test` 下外部依赖设为 `debug = 0`，工作区 crate 默认 `debug = "line-tables-only"`（panic 仍保留精确文件与行号，体积与链接明显更轻量）；如需 `lldb` 单步查看局部变量，临时传入 `CARGO_PROFILE_DEV_DEBUG=2 cargo build ...` 即可。
- **全局 `sccache`（推荐，跨仓共享）**：因 `[profile.dev]` 已设置 `incremental = false`（`[profile.release-fast]` 仍保留 `incremental = true`），可在用户全局 `~/.cargo/config.toml` 中设置 `[build] rustc-wrapper = "sccache"` 与 `[env] SCCACHE_CACHE_SIZE = "15G"`，让本仓与关联仓库共享编译缓存（切勿写入受 git 跟踪仓库的 `.cargo/config.toml`）。
- **格式化规范**：CI 门禁执行 `cargo fmt --all -- --check`（全仓约 1–2 秒），请勿使用会改变代码风格的第三方格式化器。
- **自动与手动清理**：Cargo 1.100+ 使用 `target/*/build/<crate>/<hash>/` 布局。日常可执行 `make gc`（清理 `incremental` 与超过 7 天的过期构建单元，可通过 `GC_DAYS=1` 调整），磁盘告警时执行 `make gc-deep`；全局 `~/.cargo` 缓存可在 `~/.cargo/config.toml` 中启用 `[cache] auto-clean-frequency = "3 days"`。

## 更多入口

| 入口 | 内容 |
|------|------|
| [AGENTS.md](../../AGENTS.md) | 项目概览、开发流程检查表、验证矩阵、约定 |
| [tests/COVERAGE.md](../../tests/COVERAGE.md) | 「能力 × 覆盖层」映射矩阵 |
| [tests/live/README.md](../../tests/live/README.md) | 免费模型配置、模型发现与实模型演练说明 |
| [release.md](release.md) | SDK 发版流程（PyPI / npm） |
| [eval-baseline.md](eval-baseline.md) | 评测基线、离线/网关测试与回归门禁 |
| [scripts/](../../scripts/) | `bench.sh` / `package_plugin.sh` / `check_brand_names.py` / `release_sdk.sh` / `discussion_smoke.sh` / `e2e.sh` 等辅助脚本 |
