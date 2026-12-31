**何时读我:** 当你要新增 / 修改测试用例、调整测试分层口径、同步覆盖矩阵或运行测试套件时读本篇 —— 本篇说明各分区测什么、断言写在哪一层、入口有哪些子命令。

# tests/ —— 全仓测试套件

## 目录职责与评测基线

本目录是仓库统一测试入口，分层覆盖 Rust 框架与双 SDK，确定性套件全程离线（隔离 HOME + mock/假网关）。真实任务评测集与质量门禁在 `tests/eval/`（操作手册见 [docs/development/eval-baseline.md](../docs/development/eval-baseline.md)）：`bash tests/eval/run_offline.sh` 已并入 `functional` 套件只验流水线可用，真实基线必须走 `tests/eval/run_quality.sh`。

> 本篇正文里的文件路径一律相对仓库根目录。

## 分区速览表

| 分区 | 一句话职责 |
|---|---|
| `tests/functional/` | 能力覆盖层（主）：Python 驱动真二进制走原始 JSONL wire，字段级断言 |
| `tests/rust/` | CLI 参数面的老 bash 套件（参数矩阵与输出契约） |
| `tests/sdk-python/`、`tests/sdk-ts/` | 双 SDK 真二进制绑定层：只测两个客户端自己的行为 |
| `tests/native-python/` | 原生 Python 绑定：安装实际构建的 PyO3 wheel 并验证 |
| `tests/live/` | 实模型演练层：真实模型下引擎行为，默认 SKIP；亦支持网关后端 |
| `tests/e2e_gateway/` | 真实 LLM 调用路径的网关门禁入口（`cli_e2e` + `live` + `eval` 三段，零 token） |
| `tests/contracts/` | 协议契约样本（EventMsg 全变体线格式）与协议形状快照 `protocol_shape.json`（`Op` / `EventMsg` / `RolloutRecord` 及可达载荷的逐字段形状，由 `scripts/checks/protocol_shape.py --write` 生成） |
| `tests/eval/` | 评测用例与质量跑批 |
| `tests/verification/` | 事故回放与核心语义差分；Protocol v0 加变体走 `event:<TYPE>` / `rollout:<TYPE>` 逐条批准 |
| `tests/run_all.sh`、`tests/lib.sh` | 套件入口与公共助手（隔离环境 / 断言助手 / 超时） |
| `tests/runner.py`、`tests/test_registry.py`、`tests/test_cross_platform_guards.py`、`tests/test_workflow_guards.py` | 按 `tests/PLAN.md` 调度测试、跨平台源码与 workflow 过滤器 / 包名 / 资产匹配的 L2 守卫（`ci.yml` `runner-tests` 运行） |
| `tests/test_dependency_mirror.py` | workspace 依赖镜像导出与下游奇偶校验的 L2 自测（合成清单 + 真实根清单自洽；`ci.yml` `runner-tests` 运行） |
| `tests/test_protocol_contract.py` | 协议形状解析器与冻结判定的 L2 自测（合成源码 + 真实快照 ↔ `events.json` 样本表；`docs-gate.yml` 运行） |
| `tests/test_plugin_path_guards.py` | 插件夹具路径 L2 守卫：仓库根 `plugins/` 死路径拦截 + 被引用夹具目录存在性校验（`ci.yml` `runner-tests` 运行） |

## 各分区本地契约

### 能力断言落点与共享假 LLM 网关

- **能力断言只落 `tests/functional/`**：直接起 `zhuye serve` 走原始 wire 并断言到**字段级**（不用「退出码 0」「不抛错」）；`tests/rust/` 不再追加新能力；双 SDK 行为测在 `tests/sdk-python/` 与 `tests/sdk-ts/`，纯逻辑 mock 测试在 `sdks/python/tests/` 与 `sdks/typescript/tests/`。
- **共享网关 `tests/functional/gateway.py`**：需要 HTTP/SSE wire 时用 `ScriptedGateway`（conftest `fake_llm` fixture 自动配 `[[model_group]]`，组 id 用 `stub` 勿用 `fake` 避免被归一成 mock 别名），不再手写 `BaseHTTPRequestHandler`；条目词表与 `ZHUYE_MOCK_SCRIPT` 一致并含 `status`/`raw`/`in_stream_error` 逃生舱，三方言由 `[[model_group]].endpoint` 决定（google 下 `tool_call_delta` 降级为整块参数）。
- **后台任务脚本隔离**：用固定脚本队列且启动后台任务时，必须在隔离 HOME 配 `[plugins.config.background-watch]` 的 `auto_wake_on_finish = false` / `include_failed = false`，避免自动唤醒偷走脚本行或排空 failed 任务。

### plan / goal / resume 场景写法（`tests/functional/plan_harness.py`）

- **反馈先 steer 后 revise**：`PlanApprovalChoice::Revise` 不带文本，修改意见走 `Op::Steer` 于随后 `pre_loop` 收割；plan 事件经 turn 与 session 双路送达，驱动器按 `(kind, plan_id)` 去重（计数用 timeline）；`plan_rejected` 可能晚于 `submission_closed`，用 `wait_any` 轮询全量事件。
- **纯文本回复即收尾**（`latest_content` 每 turn 重置）；`--plan-mode` 启动补发初始模式通告（`auto→plan`）；`PermissionMode::Prompt` 只读拒绝需 `ZHUYE_APPROVALS=1`。
- **goal 与 resume**：goal 校验器每轮结束消耗一次模型调用（解析见 `crates/orchestration/goal/src/verifier.rs` `parse_verdict`），脚本需留占位行；自动续跑回合（`goal-cont-*`）的**首轮** `turn_complete` 带 `has_pending_continuation=true`，只等它会与续跑竞速，须等 `has_pending_continuation=false` 的续跑回合收尾（目标收敛）后再发下一条用户输入；续作文本以 `<system-reminder>[goal continuation]` 注入并留在会话历史里，断言「未再注入」只查本轮新增消息，不查整段历史回显；`resume` 各进程从头独立消耗脚本，强杀前等目标记录落盘。

### 入口子命令（`./tests/run_all.sh` 共 9 项）

| 子命令 | 覆盖范围 |
|---|---|
| `functional` / `functional-layer` | CI 门禁入口（能力层 + Rust 参数面 + 双 SDK + 原生 Python）/ 仅能力覆盖层 |
| `rust` / `sdk-python` / `sdk-ts` / `native-python` | 分别跑 Rust 参数面、Python SDK、TS SDK、PyO3 wheel 绑定 |
| `live` / `eval-offline` / `e2e-gateway` | 实模型演练（需 `ZHUYE_LIVE=1`）/ 评测离线自检 / 本地网关 HTTP/SSE 门禁 |

- `ZHUYE_FUNCTIONAL_DELEGATED`（CI 设为 `examples env-stress native-python`）声明委托给其它 CI job 的环节，未登记名直接报错；**不要把重编译环节塞回能力覆盖层同机并行**（实测拖慢 332s→494s 并超时），委托项必须在 `ci.yml` 有对应 job。
- **每个 CI 作业都要写 `timeout-minutes`**（按实测耗时 2–3 倍取值）：脚本内死循环会让作业挂满默认 6 小时、整轮白占 runner（2026-12-30 run `52690397798` 的 `examples smoke` 独占 runner 4 小时 17 分，见 [docs/LESSONS.md](../docs/LESSONS.md)）。脚本内跑长耗时子进程用 `tests/lib.sh` 的 `run_with_timeout` 包一层，超时（124）单独报成「超时疑似死循环」。
### 网关门禁 vs 实模型演练

- `./tests/run_all.sh e2e-gateway`（`tests/e2e_gateway/run.sh`）串联三段零 token HTTP/SSE 链路：`ZHUYE_E2E_GATEWAY=1 bash tests/live/cli_e2e.sh`（19 组 85 场景全 CLI/serve 矩阵，`stage_repo_plugin` 隔离插件产物）、`ZHUYE_LIVE=1 ZHUYE_LIVE_GATEWAY=1 python3 -m pytest tests/live`（16 条协议形状硬断言）与 `python3 tests/eval/run.py --gateway …`。
- **网关不可替代真模型**：`tests/eval/run_quality.sh`、`scripts/models/free_model_practice.sh`、上游限流/断流延迟及真实 prompt cache 命中必须使用真模型；确定性套件缺必需依赖直接失败不 skip。

### 覆盖矩阵同步（`tests/COVERAGE.md`）

- 增删 `tests/functional/` 用例或能力变更必须同步 `tests/COVERAGE.md` 并刷新计数——`tests/update_coverage_count.py --check` 常驻 CI `docs-gate` 门禁。

## 禁止事项

- 不用「退出码 0」/「不抛错」充当能力断言；不在 SDK 测试写协议断言；不向 `tests/rust/` 加新能力用例；不在确定性套件依赖真实 HOME/外网/API key；不把实模型层当 CI 门禁。

## 深入阅读

- [COVERAGE.md](COVERAGE.md) · [README.md](README.md) · [SCENARIOS.md](SCENARIOS.md) · [run_all.sh](run_all.sh)
