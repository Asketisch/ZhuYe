# 代码与验收规范（Code Standards）

本规范沉淀烛夜（ZhuYe）仓库长期有效的工程、测试、审查与提交纪律。
跨模块子系统的设计边界与运行路径见 [docs/subsystems/README.md](subsystems/README.md)；近期事故与教训见 [LESSONS.md](LESSONS.md)。

## 变更范围与契约纪律

| 规则 | 审查核对点 |
|---|---|
| 单一事实源与兄弟点位同查 | 修改共享行为、枚举变体或工具/插件清单时，`git grep` 排查所有调用方、分支与平台实现 |
| 读取/解析失败即「未知」 | 配置、权限与沙箱路径校验不得将读取/解析失败静默当作「空/无限制」；安全门禁必须 fail-closed |
| 协议 v0 只增不改 | `crates/protocol/protocol` 既有 `Op` / `EventMsg` / `Item` 变体字段与 wire 名称不可改动；新变体追加末尾且客户端容忍未知 `type` |
| 先形态判断，再落代码 | 新能力先过 [docs/architecture/features.md](architecture/features.md)「形态判断（主循环 vs 插件）」决策矩阵，能用插件槽承载的不塞进核心循环 |
| 注释与修复留痕 | 代码注释、doc-comment 与 commit message 一律中文；非显然的守卫/熔断/兜底路径必须留「修复原因/依据」注释 |

## 跨平台与编译门禁

| 规则 | 审查核对点 |
|---|---|
| 禁止平台专属假设泄漏 | 生产与测试禁止硬编码 `/tmp`、裸调 `sh -c` 或假设 Unix 专属能力（如 spill 落盘）全平台成立；`#[cfg(unix)]`/`#[cfg(windows)]` 优先门控在元素/模块边界而非留空 `mut` 变量（`9d7def3`、`95307a8`、`f7b4861`、`3d52376`、`4994c67`、`bb11837`；L2 守卫：`tests/test_cross_platform_guards.py`） |
| 平台门控代码的依赖边须同查 | 依赖裁剪/rename 后须以 cargo check --target <windows> 或 L2 守卫(test_windows_gated_crate_refs_have_dep_edges)核对 #[cfg(windows)]/#[cfg(unix)] 块内引用边,防 Unix 绿、Windows 红(0b4f36d、run 49243086420) |
| 托管 runner 事件按平台故障处理 | 发布演练遇到无 runner 且无 step 的排队取消，或 runner 失联时，检查工作流并发与重跑失败任务；演练共用仓库级并发组，发布构建配置超时。证据：run `50179777848`、`50402539189`、`51202380512`。 |
| 严格遵循工作区 Clippy 与 fmt | 根 `Cargo.toml` `[workspace.lints.clippy]` 显式 `deny` `all`、`redundant_clone`、`needless_collect`、`map_unwrap_or`；大错误变体（如 `AuthorizationOutcome::Blocked`）按需 `Box` 避免 `result_large_err`；提交前必跑 `cargo fmt --all` 与 `cargo clippy --workspace --all-targets -- -D warnings`（`dd46857`、`1c4a4a7`、`a8c10f3`、`4994c67`） |

## 测试纪律

| 规则 | 审查核对点 |
|---|---|
| 反「假绿」验收（Red-before-Green） | 修复 Bug 时，在旧代码或临时破坏修复逻辑下验证新测试打出真实 `FAIL`（编译错与 skip 不算数），再恢复跑绿 |
| 字段级能力断言 | 新增 `zhuye serve` / 协议 / 工具 / 编排能力覆盖必须落 `tests/functional/`，断言到字段级；不接受「退出码 0」充当能力断言 |
| 环境隔离与退出清理 | 测试禁用真实 `$HOME`、真实凭据与外网（用隔离 `ZHUYE_HOME`、`ZHUYE_MODEL=mock` 或 `tests/functional/gateway.py`）；启动的子进程与后台任务必须在返回前退出回收 |
| 锁序、宽裕超时与异步落盘 | 并发改环境变量或 Linux `write -> exec` 用例须持 `SANDBOX_ENV_LOCK` / `SPAWN_LOCK` 避免 `ETXTBSY`；CI 超时留足慢机余量；强杀恢复测试前等待终态 ledger 落盘（`5b91ca9`、`6b452e1`、`e790f44`、`4355f85`） |
| 不逃避全量与守卫 | 禁止以「main 上也挂」「只跑单个 `-run`」「结果回头补」跳过所属包与 `docs-gate` 检查；跑测试保留完整日志再检索 |
| 契约放宽后同轮排查旧契约探针 | 生产行为、默认值或参数面变更（如必选改可选、错误分支改名），以及**目录 / 夹具迁移**（如插件夹具从仓库根 `plugins/` 移到 `tests/fixtures/plugins/`）时，`git grep` 以旧行为/旧路径为断言的测试探针（shell / functional / Rust）并同轮更新；探针不得保留真实网络路径 —— 需要失败路径时用离线桩（如不可达 `--api-base http://127.0.0.1:9`），CI 不提供网络隔离兜底（`109d5fa`、`cac2495`、`ef496a76` 后 cli_core.sh 旧断言、`c3972f9e` 后 test_goal_queue.py 残留 `plugins/goal-queue`）；迁移类改动须下沉路径守卫（`tests/test_plugin_path_guards.py`） |

## 验收与提交记录

1. **格式与静态门禁**：执行 `cargo fmt --all` 与 `cargo clippy --workspace --all-targets -- -D warnings`。
2. **Rust 与功能验证**：按根 [AGENTS.md](../AGENTS.md) 验证矩阵跑 `cargo test --workspace`（或相关 crate + `tests/functional/`、`tests/rust/`、双 SDK 套件），记录**实际已跑完命令与结果**及**未运行项**。
3. **文档与门禁对齐**：同步所属 `AGENTS.md` / `docs/subsystems/`，并跑通 `docs-gate` 全部脚本与 `check_agents_docs.sh --structure .`。
4. **单提交单目标**：遵循 `type(scope): 描述` conventional 风格；涉及功能/行为变化在 commit body 说明形态判断结论。

## 项目特定规则与守卫

- **Prompt 前缀缓存稳定性**（`Seen 3×` 晋升：`d79b2d8`、`0bfcc2e`、`bb48931`、`e1dcba5`）：
  - 逐迭代变化的 `DynamicReminder`（如 `turn-meter`）与 turn 边界注入只以**请求级尾部** `<system-reminder>` user 消息追加，严禁写入 `state.messages` / rollout 或塞入系统前缀块；`SmartPromptPlugin::mount` 不得在挂载时无条件清空已恢复的 `PromptSnapshot`；详见 [docs/subsystems/prompt-cache-and-compaction.md](subsystems/prompt-cache-and-compaction.md)。
  - **活体守卫（Twin Guard）**：`crates/runtime/core` `dynamic_reminder_preserves_frozen_prefix_*`、`tests/functional/runtime/test_v1x_reliability.py::test_v1x_恢复会话不重复落盘prompt_snapshot`。
- **多入口与子代理装配同源**（`Seen 4×` 晋升：`2ab9ff2`、`6933840`、`c4fee41`、`8a77f40`、`41fb600`）：
  - 同步/异步 `ZhuyeBuilder`、`exec`/`serve` 与 `reload` 必须共用 `zhuye_session` 装配与 `ConfigWatcher::spawn_with_overlay`（保留 CLI `--disable-plugin` 覆盖）；子代理策略统一走 `zhuye_core::InheritablePolicy` 与 `subagent_m4_deps`；详见 [docs/subsystems/plugin-runtime.md](subsystems/plugin-runtime.md) 与 [docs/subsystems/subagent-and-orchestration.md](subsystems/subagent-and-orchestration.md)。
  - **活体守卫（Twin Guard）**：`crates/runtime/facade/tests/it/default_plugins.rs::default_runtime_plugins_mount_all_capabilities_and_support_hot_disable`、`crates/runtime/core` `approval_flow` / `subagent_status`。
- **文档与协议门禁（L2/L3）**：
  - `.github/workflows/docs-gate.yml` 强制执行 `scripts/release/sync_plugin_tables.py --check`、`tests/update_coverage_count.py --check`、`scripts/release/release_sdk.sh check_docs`（`Op` 与 `EventMsg` 全集）、`scripts/checks/check_stale_doc_phrases.py` 与 `scripts/checks/check_agents_map.py`。
