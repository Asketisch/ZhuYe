**何时读我:** 当你要新增 / 修改测试用例、调整测试分层口径、同步覆盖矩阵或运行测试套件时读本篇 —— 本篇说明各分区测什么、断言写在哪一层、入口有哪些子命令。

# tests/ —— 全仓测试套件

## 评测基线

真实任务评测的固定任务集 / 运行器 / 质量门禁在 `tests/eval/`;
报告同时按用例和类别聚合成功率、耗时、成本与缓存统计;
基线与前后对比的操作手册见 [docs/development/eval-baseline.md](../docs/development/eval-baseline.md)。
离线自检(`bash tests/eval/run_offline.sh`,已并入 `functional` 套件)用 mock
provider 验证流水线可用 —— **不衡量模型能力**,真实基线必须走
`tests/eval/run_quality.sh`(真模型 + 凭据)。

## 目录职责

本目录是仓库的统一测试入口:用分层的方式覆盖 Rust 框架层与 Python / TypeScript 两个 SDK 的行为,确定性套件全程离线(隔离 HOME + mock 模型),不依赖外网与 API key。

> 本篇正文里的文件路径一律相对仓库根目录。

## 分区速览表

| 分区 | 一句话职责 |
|---|---|
| `tests/functional/` | 能力覆盖层(主):Python 驱动真二进制走原始 JSONL wire,字段级断言 |
| `tests/rust/` | CLI 参数面的老 bash 套件(参数矩阵与输出契约) |
| `tests/sdk-python/`、`tests/sdk-ts/` | 双 SDK 真二进制绑定层:只测两个客户端自己的行为 |
| `tests/native-python/` | 原生 Python 绑定:安装实际构建的 PyO3 wheel 并验证 |
| `tests/live/` | 实模型演练层:真实模型下的引擎行为,默认 SKIP;亦支持网关后端(离线可跑) |
| `tests/e2e_gateway/` | 真实 LLM 调用路径的网关门禁入口(cli_e2e + live + eval 三段,零 token) |
| `tests/contracts/` | 协议契约样本(EventMsg 全变体线格式) |
| `tests/eval/` | 评测用例与质量跑批 |
| `tests/verification/` | 事故回放与核心语义差分:新旧二进制在同一确定性输入上对比语义投影;Protocol v0 加变体走 `event:<TYPE>` / `rollout:<TYPE>` 逐条批准 |
| `tests/run_all.sh`、`tests/lib.sh` | 套件入口与公共助手(隔离环境 / 断言助手 / 超时) |
| `tests/runner.py`、`tests/test_registry.py` | 按 `tests/PLAN.md` 登记任务到测试入口的统一调度器 |

## 各分区本地契约

### 能力断言的唯一去处

- 新增能力断言只落 `tests/functional/`,断言要到**字段级**(事件字段、落盘内容、工具成对);不接受「退出码 0」「不抛错」充当能力断言。
- `tests/functional/` 不经任何 SDK:直接起 `zhuye serve` 子进程、走原始 wire,避免 SDK 自身的 bug 遮住 Rust 的 bug。

### 假 LLM 网关(共享设施)

- 需要「真实 HTTP/SSE wire + 确定性回复」的用例优先用共享网关
  `tests/functional/gateway.py`(`ScriptedGateway`,conftest 的
  `fake_llm` fixture 自动写好指向它的 `[[model_group]]` 配置),
  **不要**再在用例文件里手写 `BaseHTTPRequestHandler` 内联网关;
  存量内联网关按需渐进迁移,不强制一次性替换。
- 脚本队列是「每条 = 一次 POST 响应」,语义条目词汇表与进程内 mock
  (`ZHUYE_MOCK_SCRIPT`)一致(text / agent_message / tool_call /
  tool_batch / tool_call_delta / request_echo),另有 wire 级逃生舱
  (status / raw / in_stream_error)覆盖 HTTP 状态码、流内错误帧、
  非 SSE 响应等场景;三方言(openai / anthropic / google)由
  `[[model_group]].endpoint` 决定 —— google 方言下 `tool_call_delta`
  按原生 wire 语义降级为整块参数(Gemini 无参数分片),分片聚合路径
  由 openai / anthropic 方言覆盖。
- 同一 JSONL 脚本文件既能喂进程内 mock 也能喂网关(`--script`),
  也可 standalone 运行(`python3 tests/functional/gateway.py`)供手动
  演练;`gateway.requests` / `request_meta` 记录收到的请求供
  第二轮 payload 断言。
- 组 id 勿用 `fake` —— builder 的 canonical_group 会把它归一成 mock
  别名,流量被进程内 mock 截走(fixture 默认已用 `stub`)。
- 用固定脚本队列的用例(进程内 `ZHUYE_MOCK_SCRIPT` 或共享网关)若会启动
  后台任务,必须显式关掉 `background-watch` 的空闲自动唤醒与失败任务
  注入:插件默认 `auto_wake_on_finish=true` / `include_failed=true`,合成
  回合会在用户回合之间偷走脚本行,失败任务也会被排空导致
  `background_status` 查不到(v0.1.19 的 T29 与 e2e 多模态场景曾因此红)。
  配置写在隔离 HOME 的 `[plugins.config.background-watch]` 下
  (`auto_wake_on_finish = false` / `include_failed = false`);本场景被测
  能力不是自动唤醒时不要靠改脚本或删断言来适配。

### plan 会话场景写法(tests/functional/plan_harness.py)

plan 场景(`test_plan_*.py`)共享 `plan_harness.py`:分镜构造
(`plan_write` / `exit_plan` / `enter_plan` / `echo` / `script`)、用户侧
审批驱动器(`drive_plan_turn`)、事件提取器(`wait_any` / `echo_json` /
`mode_changes`)。写 plan 用例必须遵守以下实测口径:

- **反馈先 steer 后 revise**:`PlanApprovalChoice::Revise` 不带文本,
  修改意见走 `Op::Steer`,在 revise 之后那次 pre_loop 入口收割;反序
  反馈并入下一回合(不丢失,但不在本次修订请求里)。
- **plan 事件双路送达**:plan_ready 等事件经 turn 通道与 session 扇出
  各来一份(serve 只对 session_configured / shutdown_complete 去重)——
  驱动器已按 (kind, plan_id) 去重;用例里数事件用 timeline,别数裸事件。
- **纯文本回复即收尾**:mock 的 `text` 回复没有工具调用,回合立刻结束;
  「上一回合的 assistant 文本」进不了下一回合的 markdown 回退链
  (latest_content 每 turn 重置)。
- **plan_rejected 可能晚于所在 submission 的 submission_closed 到达**:
  用 `wait_any` 轮询全量事件,不要 collect 单条 submission。
- **goal 校验器每个回合结束消耗一次模型调用**(判定 JSON 见
  `goal/src/verifier.rs` 的 parse_verdict),脚本要预留占位行。
- **resume 的 mock 脚本独立从头消耗**,跨进程场景每个进程写各自脚本;
  强杀前要等目标记录确实落盘(持久化并发,事件先于记录)。
- 执行前已被证伪的假设不要复活:permission mode `prompt` 的只读拒绝
  需要 `ZHUYE_APPROVALS=1`;`plan_rejected` 带的是 turn(工具路径)或
  对应 op 的 sub id,不是全局;`--plan-mode` 启动会补发一条初始模式
  通告(auto→plan),断言「无模式切换」要排除它。

### CLI 参数面不再加新能力

- `tests/rust/` 里是 CLI **参数面**的老 bash 套件(如 `tests/rust/run.sh`);新能力面统一用 Python 写,不要往这里加能力用例。
- 判定口径:断言「服务端发什么 / 落盘什么」→ 能力覆盖层;断言「某个 CLI 参数组合的输出契约」→ bash 参数面。

### SDK 行为断言的归属

- 两个客户端自己的行为(迭代器收尾、handler 调度、回执形状、close 语义)落 `tests/sdk-python/` 与 `tests/sdk-ts/`。
- SDK 纯逻辑测试(mock serve)落 `sdks/python/tests/` 与 `sdks/typescript/tests/`,随包发布。
- 协议 / 能力断言不在 SDK 测试里重复写。

### 入口子命令

`./tests/run_all.sh` 接受 9 个子命令:

| 子命令 | 覆盖范围 |
|---|---|
| `functional` | CI 门禁入口:能力层 + Rust 参数面 + 双 SDK + 原生 Python |
| `functional-layer` | 只跑能力覆盖层 |
| `rust` | 只跑 Rust 侧 |
| `sdk-python` | 只跑 Python SDK 绑定层 |
| `sdk-ts` | 只跑 TS SDK 绑定层 |
| `native-python` | 构建并安装 wheel,验证原生 Python 绑定 |
| `live` | 实模型演练层(真实模型;默认 SKIP,需 `ZHUYE_LIVE=1`) |
| `eval-offline` | 评测流水线离线自检(mock provider,无费用) |
| `e2e-gateway` | 真实 LLM 调用路径的网关门禁(本地假 provider,真实 wire,零 token) |

- `functional` 跳过 cargo test / clippy / fmt / doc(那部分由既有 CI job 覆盖),并对 Rust 参数面设置 `ZHUYE_SKIP_WORKSPACE=1`。
- 拼错套件名会在触发构建前直接报错退出。
- `ZHUYE_FUNCTIONAL_DELEGATED` 声明 `functional` 中由 CI 其它 job 承担、本入口不重复执行的环节(可选值:`examples` / `env-stress` 为 Rust 参数面内部的两步,`native-python` / `sdk-python` / `sdk-ts` / `eval` 为整个子套件);名字没登记直接报错退出,防止改名后静默漏跑。CI 的 `functional test suite` 设为 `examples env-stress native-python`:examples 冒烟(带 LTO 的 release 编译)与原生 Python 绑定(maturin 的 debug 编译)各占一台 runner(独立的 job),env 竞态压测由 `cargo test` job 紧跟 nextest 执行。**不要把这些重编译环节挪回能力覆盖层所在的 job 同机并行**:4 核 runner 会被编译挤满,实测能力覆盖层从 332s 拖到 494s 并出现时序用例超时。把某个环节标成委托时,必须同时在 ci.yml 里有对应 job 在跑它。

### 网关门禁:真实 LLM 调用路径的离线形态

仓库里真正向模型发请求的有三处:cli_e2e 场景套件(`tests/live/cli_e2e.sh`)、
实模型演练层(`tests/live/`)、评测流水线(`tests/eval/run.py`)。三者都支持
**网关后端** —— 模型调用由能力覆盖层的共享假 provider
(`tests/functional/gateway.py`)应答,走完整 HTTP/SSE wire 但零 token:

| 模式 | 模型来源 | wire | usage 缓存分段 | 用途 |
|---|---|---|---|---|
| mock(进程内) | `MockClient` | 无 | 恒 0 | 引擎状态机 |
| 网关 | `ScriptedGateway` | 真 HTTP | 可配置 | 状态机 + wire + 缓存 + 压缩摘要 |
| 真模型 | 真实 provider | 真 HTTP | 取决于上游 | 上游真实行为 |

- `ZHUYE_E2E_GATEWAY=1 bash tests/live/cli_e2e.sh` —— 19 组 87 个端到端场景走真实 HTTP/SSE wire;
- `ZHUYE_LIVE=1 ZHUYE_LIVE_GATEWAY=1 python3 -m pytest tests/live` ——
  16 条协议形状断言,网关后端下「模型没按预期调工具就 skip」的分支不再
  触发,工具类断言成为硬断言;
- `python3 tests/eval/run.py --gateway …` —— 评测流水线走真实 wire,压缩
  摘要路径真实执行(摘要调用由 router 单独应答,不消耗主流程脚本行)。

三者合起来是 `./tests/run_all.sh e2e-gateway`(CI 门禁入口,
`tests/e2e_gateway/run.sh`)。

**网关模式不能替代真模型的场景**(别误用):

- `tests/eval/run_quality.sh`(真实模型质量基线)与
  `scripts/free_model_practice.sh`(免费模型横向对比)按设计就是真模型
  专用 —— 它们衡量的是**模型能力**,网关的确定性脚本没有能力可言;
- 上游真实行为(真实限流 / 断流 / 延迟 / 模型工具选择)只有实模型层能测;
- prompt cache 的**真实命中**依赖上游前缀缓存策略,网关侧是确定性注入
  的 usage 分段 —— 验证的是「引擎正确采集与上报分段」,不是「上游会命中」。

### 离线与隔离

- `tests/lib.sh` 统一提供:mktemp 隔离 HOME、`ZHUYE_MODEL=mock` 的 mock provider 环境、断言助手(`assert_ok` / `assert_fail` / `assert_contains` / `assert_json`)、便携超时与失败汇总。
- 能力层缺必需产物(导入器 / 插件服务二进制 / mock MCP server / git)时**直接失败**,不允许以跳过冒充覆盖。

### 实模型演练层不是能力覆盖

- `tests/live/` 断言协议形状与运行时行为(事件序 / 终态 / usage 字段 / 工具成对),**不断言具体回答文本**。
- 它需要外网与额度,默认 SKIP,不得当作 CI 门禁,也不与能力覆盖层互相替代。
- `cli_e2e.sh`(双轨架构:真模型 `ZHUYE_LIVE=1` 本地演练 + 网关 `ZHUYE_E2E_GATEWAY=1` 进 CI 门禁 `e2e-gateway`;已移除进程内 `ZHUYE_E2E_MOCK`):覆盖 `zhuye serve` 全会话能力与 `zhuye exec` + 全部 21 个顶层 CLI 子命令的**端到端场景套件** —— 共 19 组、87 个场景(plan / tools / compact / goal / orchestration / schedule / cache / interact / session / ext / guard / reliability / persona / memory / hooks / skills / mcp_lsp / plugins / cli);一场景一进程(崩溃互不牵连),每个检查项折成一条 tcase。隔离假 HOME + 独立工作区,仓库插件经 `stage_repo_plugin` 复制到临时目录注入二进制再安装(保持工作树 `plugins/*/bin/` 干净),配置模板 `cli_e2e.example.toml`(含全部 87 个场景中文注释),真实 toml 已 gitignore。场景清单与断言口径见 `live/README.md`。

### 覆盖矩阵同步

- `tests/COVERAGE.md` 的「能力 × 覆盖层」矩阵随改动同步:新增能力补一行;移除能力移到「未覆盖项」并写明原因;发现的 SDK 缺陷记入「已知缺陷」。
- 用例计数有门禁:`tests/update_coverage_count.py --check` 校验 COVERAGE.md
  中的计数与 pytest 实际收集数一致(常驻于 CI `docs-gate`),增删
  `tests/functional/` 用例后必须同步刷新计数,否则门禁红。
- 该文件第 0 节给出「谁测什么」的分层口径与规模,本篇不重复其数字。

## 禁止事项

- 不用「退出码 0」或「不抛错」充当能力断言。
- 不在 SDK 测试里重复写协议 / 能力断言。
- 不向 `tests/rust/` 追加新能力用例。
- 不在确定性套件里依赖真实 HOME、外网或真实 API key。
- 不把实模型层当能力覆盖门禁。

## 深入阅读

- [COVERAGE.md](COVERAGE.md) —— 能力 × 覆盖层矩阵、分层口径与未覆盖项
- [README.md](README.md) —— 快速开始、前置依赖与四层分工
- [SCENARIOS.md](SCENARIOS.md) —— 按用户任务串联的场景与下一批缺口
- [run_all.sh](run_all.sh) —— 套件入口与子命令定义
