## 项目概览

烛夜（ZhuYe）— Rust 编写的 AI agent 运行时**框架**:4 节点 StateGraph 引擎、内置工具 + hooks、
多 LLM provider、MCP/LSP 集成、JSONL rollout 持久化。本仓库是**纯框架层**:
主接口为 `zhuye` 库门面(Builder + 130+ re-exports)与 Rust / Python 集成入口;
`cli` 只是附带产出的薄 headless CLI 入口(单一 `zhuye` 二进制,
**不含** `tui` 子命令)。

- Rust stable,edition 2024,MSRV 1.89(安全依赖面要求)
- 49 crate workspace,按 6 层分组于 `crates/<layer>/<crate>/`
- **命名约定**:目录名 = Cargo 包名 = 功能名(`crates/abilities/llm` → `cargo build -p llm`),不带品牌前缀;
  每个 crate 的 `[lib] name` 固定为 `zhuye_<功能>`(如包 `core` → `use zhuye_core::…`),门面包 `facade` 的
  lib 名为 `zhuye`(`use zhuye::…`)。**新增 crate 必须显式写 `[lib] name`**(裸包名 `core` 等与标准库 /
  常见 crate 同名,默认 lib 名会冲突)。详见 [docs/development/development.md](docs/development/development.md)

## AGENTS.md 体系导航

本体系按**渐进式披露**组织:根篇常驻上下文,层篇与 crate 篇按需展开,系统级说明在 `docs/`。
**修改任何 crate / 顶层目录前,先读该目录(或其所在层)的 AGENTS.md。**

| 想了解什么 | 读哪个 AGENTS.md |
|---|---|
| 协议契约:Op / EventMsg / Item / Submission | [crates/protocol/](crates/protocol/AGENTS.md) · [protocol/](crates/protocol/protocol/AGENTS.md) |
| 能力原语:模型 / 工具 / hook / 提示词 / 检索 | [crates/abilities/](crates/abilities/AGENTS.md) · [llm/](crates/abilities/llm/AGENTS.md) · [tools/](crates/abilities/tools/AGENTS.md) · [hooks/](crates/abilities/hooks/AGENTS.md) |
| 资源层:配置 / 权限 / 插件 / 持久化 / 文件 | [crates/resources/](crates/resources/AGENTS.md) · [plugin/](crates/resources/plugin/AGENTS.md) |
| 多 agent 编排:子代理 / 讨论 / 任务 / 流水线 / 目标 | [crates/orchestration/](crates/orchestration/AGENTS.md) |
| 外部集成:MCP / LSP / computer-use / browser / shell / git | [crates/integrations/](crates/integrations/AGENTS.md) |
| 运行时与入口:StateGraph / headless / CLI / facade / PyO3 | [crates/runtime/](crates/runtime/AGENTS.md) · [core/](crates/runtime/core/AGENTS.md) · [exec/](crates/runtime/exec/AGENTS.md) · [cli/](crates/runtime/cli/AGENTS.md) |
| 构建 · 发布 · 冒烟 · 插件打包脚本 | [scripts/](scripts/AGENTS.md) |
| 双 SDK:Python / TypeScript | [sdks/](sdks/AGENTS.md) |
| 测试分层与覆盖矩阵 | [tests/](tests/AGENTS.md) |
| 插件与 WASM 宿主 | [plugins/README.md](plugins/README.md)(外链) · [wasm/wit/](crates/resources/wasm/wit/plugin.wit) |
| 架构与系统说明 / 正式文档 | [docs/](docs/AGENTS.md) · [architecture.md](docs/architecture/architecture.md) · [features.md](docs/architecture/features.md) · [dev-guide.md](docs/plugins/dev-guide.md)(含 WASM/WIT 规范) · [README 文档表](README.md)(外链) |

## 常用命令

```bash
# 构建(dev / release)
cargo build -p cli                # 产出 target/debug/zhuye
make build                                # release 等价:cargo build --release -p cli

# 类型检查
make check                                # cargo check --workspace --exclude py --tests --bins（共用单一依赖图）
make check-all                            # cargo check --workspace --all-targets（CI 对齐）
make check-fast C=core            # 单 crate 快查

# 测试
cargo test --workspace                    # 全量(CI 用 --all-targets)
make test-core                            # nextest 快速跑核心运行时与工具链
make test-fast                            # cargo nextest --all-targets(需已安装 cargo-nextest)
make test-doc                             # 全 workspace 文档测试(与 test-fast 互补)
make test-changed                         # nextest 只跑自 HEAD 起受变更影响的测试
cargo test -p core <test_name>    # 单个测试
cargo test -p tools -p hooks    # 多 crate
./tests/run_all.sh functional             # 功能覆盖门禁(能力覆盖层 + Rust 参数面 + 双 SDK 绑定层)
./tests/run_all.sh functional-layer       # 只跑能力覆盖层(Python 打真二进制,原始 wire)

# Lint / 格式(CI 强制,-D warnings)
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all

# 文档
cargo doc --no-deps

# 端到端 / 基准
./scripts/e2e.sh                          # 12 步冒烟:构建+doc+examples+headless+test+clippy
./scripts/bench.sh                        # 性能基线(冷启动/首事件/RSS)
./scripts/discussion_smoke.sh             # discussion 编排冒烟

# 打包分发 / 磁盘治理
make dist                                 # DMG / tar.gz / zip 到 dist/
make gc                                   # 保留热增量,清理冷会话/examples/tmp 与 >3 天过期构建单元(Cargo 1.100 v2 build-dir)

# SDK 发布(PyPI / npm,详见 docs/development/release.md)
./scripts/release_sdk.sh check            # 版本一致性 + 双包构建检查(dry-run,不发布)
```

离线开发:examples 与 e2e 用 `ZHUYE_MODEL=mock` 跳过真实 LLM 网络调用。

## 架构

### Workspace 分层(依赖方向自上而下)

| 层 | Crate | 职责 |
|----|-------|------|
| `protocol/` | protocol | Submission / Op / EventMsg / Item + RolloutRecorder trait。所有层的公共契约 |
| `abilities/` | llm, tools, bm25, hooks, skills, memory, agent-def, prompt, compact, recovery, notes, sanitize, eval | 能力原语:ModelClient trait + providers(含自适应熔断)、Tool trait + 内置工具(`code_mode` 批执行沙箱)、BM25 检索、HookEngine(16 事件 / 13 变体决策)、压缩 escalation、出站与流式可逆脱敏、评测等 |
| `resources/` | config, permissions, plugin, rollout, telemetry, sandbox, audit, secrets, ast, fs, git, wasm | 配置热重载(含路由策略)、权限规则、插件 lifecycle(含 UI hints 与代际热重载)、JSONL 持久化、系统沙箱(含出站域名白名单与严格网络门控)、tree-sitter 代码搜索、审计、加密密钥存储、共享文件原语、git 能力族、WASM 组件插件宿主 |
| `orchestration/` | subagent, discussion, task, pipeline, goal | 多 agent 编排:子代理工厂(并发在途≤16)、讨论编排、任务/团队/squad、DAG 流水线(含 `flow_runner` 静态流图执行)、目标模式、side-channel(core) |
| `integrations/` | mcp, lsp, integration, stream, computer-use, browser, shell, git-tools, kms, model-routing, memory-distill, code-search | MCP 客户端(stdio/streamable-http 含 PKCE OAuth)、LSP、流式会话后端(含 cron / autopilot)、Computer Use、浏览器控制接口与发现 shim、常驻 shell 会话池、git 工作流 MCP server、本地知识库 wiki、自动切换模型插件本体、端侧 GGUF 记忆沉淀与语义整理插件本体、代码索引检索 shim(后八者是 `plugins/*` 的能力核心,不进 SDK facade) |
| `runtime/` | core, session, exec, cli, zhuye, py | AgentThread + StateGraph（纯核 SPI）、共享会话装配(含 `default_runtime_plugins` 托管 `plan-mode`/`goal-mode`/`smart-prompt` 等 16 项默认开启内置插件与 `PluginProfile`)、headless、CLI 入口、lib facade(百余个 re-exports + Builder)、PyO3 绑定 |

### 核心数据流

- `AgentThread`(core)消费 `Submission`(mpsc 通道),`submission_loop` 驱动
  4 节点 `StateGraph`:**PreLoop → ModelCall → (ToolExec → PreLoop)\* → CheckStop**。
  模型不再发工具调用时经 CheckStop 结束 turn(Stop hook 可否决强制续跑)。
- `NodeContext` 携带回合级依赖:model registry、RoutingPolicy、HookEngine、
  ToolExecutionQueue、event 通道、CancellationToken、approval gates。
- 客户端(TUI / exec / lib)统一通过 Submission/Event 协议通信;headless 模式
  Event 以 JSONL 流写 stdout、tracing 日志走 stderr(`zhuye exec | jq` 不被破坏)。
- 关键设计决策:
  - **Protocol v0 已冻结**:新增 Op/EventMsg 变体 = non-breaking,不可改动既有变体
  - `ToolError` 定义在 protocol,用于打破 tools ↔ hooks 循环依赖
  - StateGraph 用 enum + match 手写转移,不引入 petgraph
  - 错误处理:库 crate 用 `thiserror`,应用层(exec/cli)用 `anyhow`

## 开发流程检查表(改任何代码前必读)

**新功能**或 **bug 修复**提交前,必须逐条走完:

1. **形态判断(主循环 vs 插件)** —— 所有功能开发(新能力、扩展 / 行为变更、
   bug 修复引入新行为)动手前先回答两问(是否主循环?能否插件承载?)并过
   决策矩阵,细则与决策矩阵见 [docs/architecture/features.md](docs/architecture/features.md)
   「形态判断(主循环 vs 插件)」一节;答案写进 commit message 或 PR 描述,
   拿不准时先做插件。判断口径与 features.md 的「默认启用 / 需配置 / 需插件」三段结构对齐。
2. **品牌名规范(手动扫描,非门禁)** —— 仓库内(代码 / 文档 / 配置 / **提交信息**)
   不得出现其它产品的品牌名:
   - **禁**:归属表述(「借鉴某产品的某机制」)与功能性引用(依赖别家私有
     存储格式 / 凭据 / 会话格式的能力)—— 前者误导读者以为本项目与那些产品
     有隶属关系,后者在对方一次格式迭代即断裂;
   - **不处理**:厂商 API 名与模型 id(anthropic / openai / gemini / qwen /
     deepseek / kimi / grok / minimax / glm、`claude-sonnet-*` / `gpt-*` 等),
     以及外部生态的**格式标识符**(目录名 / 环境变量 / 上游数据集路径);
   - **手动扫描**:`python3 scripts/check_brand_names.py`(扫工作树 + 全部可达
     提交信息);豁免字面量登记在脚本的 `EXEMPT_PATTERNS`,**必须窄到具体
     字面量**。2026-12-13 起该检测移出 CI / e2e 冒烟(仓库存量命中使强制
     门禁不可落地),脚本保留为手动工具,触及品牌名相关改动时建议自跑。
3. **能力覆盖脚本同步** —— 判断本次改动是否需要新增 / 更新能力覆盖用例:
   - 改了 agent 能力(serve 协议 Op / EventMsg / 内置工具 / 审批 / 编排 /
     持久化 / 重连恢复 / CLI 能力面)
     → 必须在 `tests/functional/` 有对应用例,断言到**字段级**
       (不接受"退出码 0"或"不抛错"作为能力断言);
   - 已有相关用例 → 检查是否需要**更新**(断言口径变了 / 新增字段 / 语义变化);
   - 能力覆盖用例**只写在 `tests/functional/`** —— 不要在 SDK 测试里重复写
     协议/能力断言;`tests/rust/*.sh` 是 CLI **参数面**的老套件,新增能力
     不往里加(能力面统一用 Python 写)。
4. **SDK 测试与发布文档同步** —— 改了协议 / SDK 公开行为 / 事件形状时,**两个 SDK
   都要看**:
   - Python SDK:`sdks/python/tests/`(纯逻辑,mock serve)与
     `tests/sdk-python/`(真二进制绑定层);
   - TS SDK:`sdks/typescript/tests/`(纯逻辑,mock serve)与
     `tests/sdk-ts/`(真二进制绑定层);
   - 协议变更是 additive 也必须同步 —— SDK 遇到未知变体要能降级不崩;
   - **发布文档同步**:`sdks/python/README.md` 与 `sdks/typescript/README.md`
     是 PyPI / npm 页面渲染的正式文档 —— Op / EventMsg 参考表、API 参考
     必须随协议与公开行为一起更新(additive 新变体也要进表);wire 语义
     变化同步改 `sdks/PROTOCOL.md`;
   - **文档门禁**:`./scripts/release_sdk.sh check_docs` 从 `protocol`
     源码提取 Op 全集,自动校验双 README 与双类型层(`zhuye/protocol.py` /
     `src/protocol.ts`)收录齐全 —— 文档落后协议会在 `check` / `tag`
     发布前直接失败。
5. **覆盖矩阵同步** —— `tests/COVERAGE.md` 的「能力 × 覆盖层」映射表随改动
   更新:新增能力补一行;移除能力移到「未覆盖项」并写明原因;发现的 SDK 缺陷
   记入「已知缺陷」。
6. **AGENTS.md 分层索引同步** —— 修改或新增代码时,对应的 AGENTS.md(该 crate 篇、
   其所在层篇、根导航表)必须同步更新;契约 / 同步点 / 禁止事项变化即改对应篇,
   导航目标增删即改根表。按下表定位:

   | 代码改动 | 同步更新 |
   |---|---|
   | 新增 / 移除 crate 或层 | 新建 / 删除该篇 + 更新所在层篇速览表 + 更新根导航表 |
   | 协议 Op / EventMsg / 变体 | `crates/protocol/` + `protocol/` |
   | 内置工具 / provider / mock / hook 事件与决策 | `crates/abilities/` + `tools/` `llm/` `hooks/` |
   | 插件 manifest / 能力 / 安装模型 | `crates/resources/` + `plugin/` |
   | StateGraph / NodeContext / side-channel | `crates/runtime/` + `core/` |
   | exec/serve 参数 / 退出码 / 恢复 | `crates/runtime/` + `exec/` |
   | CLI 子命令 / 参数面 | `crates/runtime/` + `cli/` |
   | 编排原语(子代理 / 讨论 / 流水线 / 任务 / 目标) | `crates/orchestration/`(+ 对应 crate 篇若有) |
   | 外部集成(MCP / LSP / computer-use / browser / shell / git) | `crates/integrations/`(+ 对应 crate 篇若有) |
   | 脚本新增 / 移除 / 行为变更 | `scripts/` 速览表 |
   | SDK 公开 API / wire 语义 | `sdks/` |
   | 测试分层 / 覆盖矩阵结构 | `tests/` |

   拿不准改哪篇时,至少更新该改动所在层篇与根导航表,确保索引不失真。
7. **验证** —— 按下方「验证矩阵」跑对应命令,全绿再提交。
8. **注释与提交信息** —— 注释一律中文;commit 用 `type(scope): 描述`
   conventional 风格。

## 验证矩阵(按改动范围选跑)

| 改动范围 | 必跑命令 |
|---|---|
| 任何改动 | `cargo fmt --all` + `cargo clippy --workspace --all-targets -- -D warnings` |
| 触及品牌名 / 归属表述 / 外部生态互操作(可选手动) | `python3 scripts/check_brand_names.py`(工作树 + 提交信息;非门禁) |
| Rust 核心 / crate | `cargo test --workspace` |
| serve 协议 / 事件 / 持久化 / 工具 / 编排 / 重连 | `./tests/run_all.sh functional`(能力覆盖层 + Rust 参数面 + 双 SDK 绑定层) |
| 仅 SDK 绑定逻辑 | `./tests/run_all.sh sdk-python` + `./tests/run_all.sh sdk-ts` |
| SDK 发布文档(PyPI/npm README / 协议表) | `./scripts/release_sdk.sh check_docs`(文档落后协议直接失败) |
| CLI 子命令参数面 | `./tests/run_all.sh rust` |
| 文档 / 注释 | 无需跑测试,自查链接与命令是否仍有效 |
| 覆盖率检查(可选) | `cargo llvm-cov --workspace --lib --summary-only`(基线 83% 行覆盖;纯函数不变式另有 proptest) |

## 约定

- **强制:注释一律使用中文** —— 新增或修改代码时,行注释(`//`)、doc-comment
  (`///`、`//!`)、测试说明等必须用中文书写,不得使用英文注释;commit message
  亦用中文,遵循 `type(scope): 描述` conventional 风格
- **强制:修复必须留字条** —— 非显然的防御性代码(守卫、熔断、降级、兜底
  路径、反直觉常量)必须用中文注明「修复原因/依据」:当初怎么坏的(触发
  场景)、现在的机制为什么能防住。让人能靠搜索定位历史缺陷,不当无字据
  的暗知识
- 约一半 lib.rs 顶部有 `#![allow(clippy::...)]` 宽松头(clippy.toml 中
  `avoid-breaking-exported-api = false`);新代码仍以 `-D warnings` 全绿为门槛
- `[profile.dev]` 开启 `incremental = true` 加速工作区日常迭代（外部 crates.io 依赖仍走 `sccache`，切勿在 shell 强制设 `CARGO_INCREMENTAL=1`），`[profile.test]` 与 `[profile.release-fast]` 关闭 `incremental` 节省磁盘（测试保留 `codegen-units = 256` 并行，上游工作区 lib 仍走 `[profile.dev]` 增量）；默认工作区 `debug = "line-tables-only"`、外部依赖 `debug = 0`（单步查变量可临时设 `CARGO_PROFILE_DEV_DEBUG=2`），发布分发用默认 release（thin LTO）
  (见根 Cargo.toml 注释)
