## 项目概览

烛夜（ZhuYe）— Rust 编写的 AI agent 运行时**框架**：4 节点 StateGraph 引擎、内置工具 + hooks、多 LLM provider、MCP/LSP 集成、JSONL rollout 持久化。本仓库是**纯框架层**：主接口为 `zhuye` 库门面（Builder + re-exports）与 Rust / Python 集成入口；`cli` 只是薄 headless CLI 入口（单一 `zhuye` 二进制，**不含** `tui` 子命令）。

- Rust stable，`edition = "2024"`，MSRV 1.89（安全依赖面要求）
- 49 crate workspace，按 6 层分组于 `crates/<layer>/<crate>/`
- **命名约定**：目录名 = Cargo 包名 = 功能名（`crates/abilities/llm` → `cargo build -p llm`），不带品牌前缀；每个 crate 的 `[lib] name` 固定为 `zhuye_<功能>`（如 `core` → `zhuye_core`），门面 `facade` 的 lib 名为 `zhuye`。**新增 crate 必须显式写 `[lib] name`**（防 `core` 等撞名）。详见 [docs/development/development.md](docs/development/development.md)

## AGENTS.md 体系导航

本体系按**渐进式披露**组织：根篇常驻上下文，层篇、crate 篇与横向子系统参考按需展开。**修改任何目录前，先读对应 `AGENTS.md`、命中的 [docs/subsystems/](docs/subsystems/README.md)、[LESSONS.md](LESSONS.md) 与 [docs/code-standards.md](docs/code-standards.md)。**

| 想了解什么 | 读哪个文档 |
|---|---|
| 错题本 / 永久验收规范 | [LESSONS.md](LESSONS.md) · [code-standards.md](docs/code-standards.md) |
| 横向子系统（缓存压缩 / 插件 / 沙箱 / 编排） | [docs/subsystems/README.md](docs/subsystems/README.md) |
| 协议契约：`Op` / `EventMsg` / `Item` / `Submission` | [crates/protocol/](crates/protocol/AGENTS.md) · [protocol/](crates/protocol/protocol/AGENTS.md) |
| 能力原语：模型 / 工具 / hook / 提示词 / 检索 | [crates/abilities/](crates/abilities/AGENTS.md) · [llm/](crates/abilities/llm/AGENTS.md) · [tools/](crates/abilities/tools/AGENTS.md) · [hooks/](crates/abilities/hooks/AGENTS.md) |
| 资源层：配置 / 权限 / 插件 / 持久化 / 文件 | [crates/resources/](crates/resources/AGENTS.md) · [plugin/](crates/resources/plugin/AGENTS.md) |
| 多 agent 编排：子代理 / 讨论 / 任务 / 流水线 / 目标 | [crates/orchestration/](crates/orchestration/AGENTS.md) |
| 外部集成：MCP / LSP / computer-use / browser / shell / git | [crates/integrations/](crates/integrations/AGENTS.md) |
| 运行时与入口：StateGraph / session / headless / CLI / PyO3 | [crates/runtime/](crates/runtime/AGENTS.md) · [core/](crates/runtime/core/AGENTS.md) · [session/](crates/runtime/session/AGENTS.md) · [exec/](crates/runtime/exec/AGENTS.md) · [cli/](crates/runtime/cli/AGENTS.md) |
| 构建 · 发布 · 冒烟 · 插件打包脚本 | [scripts/](scripts/AGENTS.md) |
| 跨平台 Docker CI 容器底座 | [docker/](docker/AGENTS.md) |
| 双 SDK：Python / TypeScript | [sdks/](sdks/AGENTS.md) |
| 测试分层与覆盖矩阵 | [tests/](tests/AGENTS.md) |
| 插件与 WASM 宿主 | [plugins/README.md](plugins/README.md) · [wasm/wit/](crates/resources/wasm/wit/plugin.wit) |
| 正式文档与架构总览 | [docs/](docs/AGENTS.md) · [architecture.md](docs/architecture/architecture.md) · [features.md](docs/architecture/features.md) · [dev-guide.md](docs/plugins/dev-guide.md) · [README.md](README.md) |

## 常用命令

```bash
# 构建与快查（dev / release；离线冒烟用 ZHUYE_MODEL=mock）
cargo build -p cli                  # 产出 target/debug/zhuye（make build 走 release）
make check                          # cargo check --workspace --exclude py --tests --bins（单一依赖图）
make check-all                      # cargo check --workspace --all-targets（CI 对齐）
make check-fast C=core              # 单 crate 快查

# 测试与功能门禁
cargo test --workspace              # 全量（CI 用 --all-targets；make test-fast / test-core / test-changed）
make test-doc                       # 全 workspace 文档测试
./tests/run_all.sh functional       # 功能覆盖门禁（能力覆盖层 + Rust 参数面 + 双 SDK；单跑加 functional-layer）

# Lint / 格式 / 文档 / 冒烟 / 基准 / 磁盘治理 / SDK 校验
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo doc --no-deps
./scripts/e2e.sh                    # 12 步冒烟（./scripts/bench.sh 基准；./scripts/discussion_smoke.sh 讨论）
make dist                           # DMG / tar.gz / zip 到 dist/（make gc 清理过期构建单元）
./scripts/release_sdk.sh check      # 版本一致性 + 双包构建检查（check_docs 校验 Op 同步）
```

## 架构与核心数据流

| 层 | Crate | 职责 |
|---|---|---|
| `protocol/` | `protocol` | `Submission` / `Op` / `EventMsg` / `Item` + `RolloutRecorder` trait，全仓公共契约 |
| `abilities/` | `llm`, `tools`, `bm25`, `hooks`, `skills`, `memory`, `agent-def`, `prompt`, `compact`, `recovery`, `notes`, `sanitize`, `eval` | 能力原语：`ModelClient`（自适应熔断）、`Tool` + 内置工具（`code_mode` 批沙箱）、BM25、`HookEngine`（16 事件 / 13 决策）、压缩、双向脱敏、评测 |
| `resources/` | `config`, `permissions`, `plugin`, `rollout`, `telemetry`, `sandbox`, `audit`, `secrets`, `ast`, `fs`, `git`, `wasm` | 配置热重载、权限规则、插件 lifecycle（代际热重载）、JSONL 持久化、OS 沙箱与出站白名单、AST、审计、密钥、文件/git 原语、WASM 宿主 |
| `orchestration/` | `subagent`, `discussion`, `task`, `pipeline`, `goal` | 多 agent 编排：子代理（在途≤16）、讨论、任务/squad、DAG 流水线（`flow_runner`）、目标模式 |
| `integrations/` | `mcp`, `lsp`, `integration`, `stream`, `computer-use`, `browser`, `shell`, `git-tools`, `kms`, `model-routing`, `memory-distill`, `code-search` | MCP（stdio/HTTP+PKCE OAuth）、LSP、流式后端（cron/autopilot）、Computer Use、浏览器 shim、shell 池、git/kms/路由/端侧记忆/代码检索插件本体（后 8 者不进 SDK facade） |
| `runtime/` | `core`, `session`, `exec`, `cli`, `zhuye`, `py` | `AgentThread` + 4 节点 StateGraph、`session`（托管 16 项默认内置插件与 `PluginProfile`）、headless/serve、CLI、lib 门面、PyO3 |

- **执行循环**：`AgentThread`（`core`）消费 `Submission` 驱动 4 节点 `StateGraph`：**PreLoop → ModelCall → (ToolExec → PreLoop)\* → CheckStop**（手写 `enum` + `match`，不引 petgraph）；无新工具调用时经 `CheckStop` 结算并结束（Stop hook 可否决续跑）。
- **协议与错误边界**：`Event` 在 headless/serve 走 JSONL stdout、日志走 stderr（`zhuye exec | jq` 不受污染）；Protocol v0 已冻结（只允许 additive 变体）；`ToolError` 在 `protocol`（破 `tools ↔ hooks` 循环）；库用 `thiserror`，应用层（`exec`/`cli`）用 `anyhow`。

## 开发流程检查表与代码改动映射

提交**新功能**或 **bug 修复**前，按顺序核对（验收细则见 [docs/code-standards.md](docs/code-standards.md)）：

1. **形态判断（主循环 vs 插件）**：过 [docs/architecture/features.md](docs/architecture/features.md)「形态判断」决策矩阵并写进 commit/PR；拿不准先做插件。
2. **品牌名规范（手动，非门禁）**：不得出现其它产品归属表述或私有格式耦合（不限制厂商 API/模型 id 与外部生态格式符）；手动扫描 `python3 scripts/check_brand_names.py`（豁免须窄到具体字面量）。
3. **能力覆盖与覆盖矩阵同步**：改了协议/工具/审批/编排/持久化/恢复/CLI 能力面 → 在 `tests/functional/` 补字段级断言（非 SDK 测试；`tests/rust/` 只保留 CLI 参数面），并同步 [tests/COVERAGE.md](tests/COVERAGE.md)。
4. **SDK 与发布文档同步**：协议或公开 API 变更需同步双 SDK 实现、`sdks/python/zhuye/protocol.py`、`sdks/typescript/src/protocol.ts`、`sdks/python/README.md`、`sdks/typescript/README.md` 与 `sdks/PROTOCOL.md`，并过 `./scripts/release_sdk.sh check_docs`（校验 `Op` 与 `EventMsg` 全集）。
5. **反假绿验证、中文注释与留痕**：按验证矩阵跑全对应命令；所有注释与 commit（`type(scope): 描述`）一律中文；非显然的守卫/熔断/兜底路径必须留「修复原因/依据」中文注释。

| 代码改动 | 同步更新 |
|---|---|
| `Cargo.toml` / `crates/protocol/**` | [crates/protocol/](crates/protocol/AGENTS.md) · [protocol/](crates/protocol/protocol/AGENTS.md) |
| `crates/abilities/**` | [crates/abilities/](crates/abilities/AGENTS.md) · [llm/](crates/abilities/llm/AGENTS.md) · [tools/](crates/abilities/tools/AGENTS.md) · [hooks/](crates/abilities/hooks/AGENTS.md) |
| `crates/resources/**` | [crates/resources/](crates/resources/AGENTS.md) · [plugin/](crates/resources/plugin/AGENTS.md) |
| `crates/orchestration/**` | [crates/orchestration/](crates/orchestration/AGENTS.md) · [task/](crates/orchestration/task/AGENTS.md) |
| `crates/integrations/**` | [crates/integrations/](crates/integrations/AGENTS.md) |
| `crates/runtime/**` | [crates/runtime/](crates/runtime/AGENTS.md) · [core/](crates/runtime/core/AGENTS.md) · [session/](crates/runtime/session/AGENTS.md) · [exec/](crates/runtime/exec/AGENTS.md) · [cli/](crates/runtime/cli/AGENTS.md) |
| `scripts/**` | [scripts/](scripts/AGENTS.md) |
| `docker/**` | [docker/](docker/AGENTS.md) |
| `sdks/**` | [sdks/](sdks/AGENTS.md) |
| `tests/**` | [tests/](tests/AGENTS.md) |
| `docs/**` | [docs/](docs/AGENTS.md) |

## 自主约束与进化协议

1. **改前读图**：修改代码前先按导航表只读命中的目录 `AGENTS.md`、对应 [docs/subsystems/](docs/subsystems/README.md) 契约，以及 [LESSONS.md](LESSONS.md) 与 [docs/code-standards.md](docs/code-standards.md)。
2. **反假绿验收**：修复 Bug 必须用旧代码或破坏改动验证新测试真实 `FAIL` 再恢复跑绿；不以「main 上也挂」或「只跑单个测试」跳过所属包与守卫测试；汇报写明已跑完命令、结果与未跑项。
3. **契约同步**：变更公开面、目录边界或子系统行为时，同轮更新对应 `AGENTS.md` / `docs/subsystems/` 最小差异并校验链接有效。
4. **错题沉淀与下沉**：发生返工、revert 或纠错时，将「规则 + 真实 commit/现象证据 + `Seen N× (日期)`」记入 [LESSONS.md](LESSONS.md)；同类教训在 ≥3 个不同日期复现即晋升 [docs/code-standards.md](docs/code-standards.md)，能机器判定的优先下沉为自动化守卫测试（含 Twin Guard）。

## 验证矩阵（按改动范围选跑）

| 改动范围 | 必跑命令 |
|---|---|
| 任何改动 | `cargo fmt --all` + `cargo clippy --workspace --all-targets -- -D warnings` |
| Rust 核心 / crate | `cargo test --workspace`（可选覆盖率：`cargo llvm-cov --workspace --lib --summary-only`） |
| serve 协议 / 事件 / 工具 / 编排 / 持久化 / 恢复 | `./tests/run_all.sh functional` |
| 仅 SDK 绑定 / 发布文档 | `./tests/run_all.sh sdk-python` + `./tests/run_all.sh sdk-ts` + `./scripts/release_sdk.sh check_docs` |
| CLI 子命令参数面 / 品牌名检查 | `./tests/run_all.sh rust` / `python3 scripts/check_brand_names.py`（手动） |

## 约定

- **强制：注释与修复字条一律中文**：行注释、doc-comment、测试说明与 commit message 均用中文；防御性代码（守卫/熔断/降级/兜底）必须注明「修复原因/依据」。
- **工作区 Clippy 统一收口**：根 `Cargo.toml` `[workspace.lints.clippy]` 显式 `deny` `all`、`redundant_clone`、`needless_collect`、`map_unwrap_or`（`clippy.toml` 设 `avoid-breaking-exported-api = false`），各 crate 通过 `[lints] workspace = true` 继承。
- **构建与缓存 profile**：`[profile.dev]` 开启 `incremental = true`（外部依赖走 `sccache`，勿强设 `CARGO_INCREMENTAL=1`）与 `debug = "line-tables-only"`（外部依赖 `debug = 0`）；`[profile.test]` 与 `[profile.release-fast]` 关闭 `incremental`；发布分发走默认 release（thin LTO）。
