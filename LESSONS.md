<!-- reviewed-through: 2256a31 (2026-12-14 14:43 +0800) -->
# 工程错题本（Lessons Learned）

修改代码前先核对本文件与 [docs/code-standards.md](docs/code-standards.md)：记录已发生过的真实回归、返工簇与 CI 红灯根因。
每条必须绑定真实 commit / 事故证据与防呆验证动作；同类规则在 **≥ 3 个不同日期** 复现即晋升至 [docs/code-standards.md](docs/code-standards.md) 并收拢至 [已晋升至永久规范](#已晋升至永久规范)，能机器判定的优先下沉为自动化守卫测试。

## 构建、CI 与测试探针同步

**重构测试布局或 release 归档命名时，同步更新 `.github/workflows/` 过滤器与匹配模式。**
- 证据：`dc8c38b`（2026-12-12，nightly 下载发布基线仅按前缀匹配误取独立插件包）、`2256a31`（2026-12-14，集成测试并入 `tests/it` 后 `ci.yml` nightly 过滤参数含空格未加引号触发 YAML 解析错误致零 job 启动）。
- 检查动作：改动 `tests/`、`plugins/` 打包命名或 `scripts/` 后，执行 YAML 校验并核对 `.github/workflows/ci.yml` 与 `release*.yml` 中的 `--exact`/模块过滤与包名通配符。
- Seen 2× (2026-12-12, 2026-12-14).

**放宽或重定义生产 fail-closed 触发条件时，同轮排查以旧条件为故障探针的测试。**
- 证据：`109d5fa`（2026-12-13，`41fb600` 使 `prepare_paths` 按设计跳过不存在的额外可写目录后，3 处仍以「缺失可写根」作为沙箱无法建立探针的测试在 Linux CI 连续报红，需拆分为新契约用例 + `unopenable_workspace` 真 fail-closed 探针）。
- 检查动作：修改错误边界或降级条件前，`git grep` 原错误分支名与对应测试探针，确保不变量测试仍指向真实可触发的失败路径。
- Seen 1× (2026-12-13).

## 已晋升至永久规范

- **跨平台假设不得泄漏进生产代码与测试**（2026-11-30, 2026-12-03, 2026-12-10, 2026-12-11, 2026-12-13）：`9d7def3`、`95307a8`、`f7b4861`、`3d52376`、`4994c67`、`bb11837`。已晋升至 [docs/code-standards.md](docs/code-standards.md#跨平台与编译门禁)。
- **保持 Prompt 前缀缓存稳定与动态提醒尾注隔离**（2026-12-02, 2026-12-09, 2026-12-13）：`d79b2d8`、`0bfcc2e`、`bb48931`、`e1dcba5`（Twin Guard：`dynamic_reminder_preserves_frozen_prefix_*`、`test_v1x_恢复会话不重复落盘prompt_snapshot`）。已晋升至 [docs/code-standards.md](docs/code-standards.md#项目特定规则与守卫)。
- **多入口（`build` / `build_async` / `exec` / `reload` / `subagent`）共享唯一装配源并保留策略覆盖层**（2026-12-07, 2026-12-09, 2026-12-11, 2026-12-13）：`2ab9ff2`、`6933840`、`c4fee41`、`8a77f40`、`41fb600`（Twin Guard：`default_runtime_plugins_mount_all_capabilities_and_support_hot_disable`）。已晋升至 [docs/code-standards.md](docs/code-standards.md#项目特定规则与守卫)。
- **测试隔离进程竞态、使用宽裕超时并等待异步落盘后再断言**（2026-12-03, 2026-12-08, 2026-12-10, 2026-12-13）：`5b91ca9`、`049b237`、`e790f44`、`6b452e1`、`4355f85`（Twin Guard：`SPAWN_LOCK` / `SANDBOX_ENV_LOCK`）。已晋升至 [docs/code-standards.md](docs/code-standards.md#测试纪律)。
- **严格遵守工作区 Clippy 性能纪律与合并前全量格式化**（2026-12-04, 2026-12-08, 2026-12-09, 2026-12-13）：`dd46857`、`1c4a4a7`、`f2ef87b`、`9fb6d81`、`a8c10f3`、`4994c67`。已晋升至 [docs/code-standards.md](docs/code-standards.md#跨平台与编译门禁)。

## 已归档 / 已接管（Retired / Superseded）

- **文档计数 / 表格 / 协议 Op 全集 / 作废措辞同步漂移**（retired 2026-12-14）：已由 `.github/workflows/docs-gate.yml` 中 `scripts/sync_plugin_tables.py --check`、`tests/update_coverage_count.py --check`、`scripts/release_sdk.sh check_docs` 与 `scripts/check_stale_doc_phrases.py` 自动化门禁强制接管（历史凭证：`049b237`、`ae1f0ce`、`cd21df9`、`5745371`）。
