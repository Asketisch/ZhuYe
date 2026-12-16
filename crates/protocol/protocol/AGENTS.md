# protocol AGENTS.md

> **何时读我**：要改 `Op` / `EventMsg` / `Submission` / `Item` 等对外数据类型、加新协议变体、或排查 SDK 与协议不一致时，读本篇。

## 模块概述

全仓库唯一定契约层的实现 crate：定义客户端与引擎之间的全部数据类型与 `RolloutRecorder` trait，不含任何运行时行为，也不依赖仓库内其他 crate。

## 核心文件导航

| 文件 | 一句话职责 |
|------|-----------|
| `src/op.rs` | `Op` 操作枚举（客户端 → 引擎，39 变体含 `QueryPlugins`），serde 以 `type` 标签（snake_case）编码 |
| `src/op_prompt.rs` | `Op::PromptCommand`（`/prompt`）的 `PromptAction` 与 `PromptSelection` 三态选择策略（default / auto / manual） |
| `src/event_msg/mod.rs` | `EventMsg` 事件枚举本体（76 变体含 `PluginsConfigured` / `PluginState`）；同目录按「一域一文件」（21 个域模块 + `mod.rs`）平铺拆载并在本模块统一 re-export |
| `src/event_msg/plugins.rs` | `PluginProfile` / `BundledPluginStatus` / `PluginsConfiguredEvent`（插件预设与启停快照）；另在 `src/item.rs` 导出 `GoalState` / `GoalStatus` / `GoalTurnRecord` DTO |
| `src/event_msg/workspace.rs` | `WorkspaceChangesEvent` / `WorkspaceChangeFile` / `WorkspaceChangeKind`（回合收敛交付物与工作区 git 变更汇总） |
| `src/event.rs` | `Event` 外壳：事件 id + 消息体 |
| `src/submission.rs` | `Submission` 提交信封，一次提交的请求单元 |
| `src/item.rs` | 会话与输入项数据类型，`ToolError` 与 `ReviewDecision`（含参数修改再授权 `ApproveEdited`）定义在此 |
| `src/recorder.rs` | `RolloutRecorder` trait 与 `RolloutRecord` 持久化记录 |
| `src/error.rs` | `ProtocolError` 协议层错误类型 |
| `src/lib.rs` | 模块声明与对外 re-export 汇总；`wire` 模块收录编译期生成的线名常量 |
| `build.rs` | 零依赖构建脚本：从三组线格式枚举源码提取变体 wire 名，生成 `wire::{OP,EVENT_MSG,ROLLOUT_RECORD}_WIRE_NAMES` |

## 本地契约与同步点

- **`Op` / `EventMsg` 枚举形态是发布门禁的解析输入**：`scripts/release/release_sdk.sh` 的 `check_docs` 从 `src/op.rs` 与 `src/event_msg/mod.rs` 读入，以「列 0 的 `}`」判定枚举边界，再用 `^    ([A-Z][A-Za-z0-9]+)\s*(?:\{|,|\(|$)` 提取变体名（struct / tuple 变体与单行变体都要能命中；只认 `{|,}` 会漏 tuple 变体）；边界解析不到或低于底线计数，脚本直接 FAIL。
- **新增 `Op` 变体的同步链路**：`src/op.rs` → `sdks/python/README.md` 与 `sdks/typescript/README.md` 的 Op 参考表 → `sdks/python/zhuye/protocol.py` 的 `Literal["..."]` → `sdks/typescript/src/protocol.ts` 的 `type: '...'` → （wire 语义变化时）`sdks/PROTOCOL.md`。
- **新增 `EventMsg` 变体的同步链路**：枚举本体加在 `src/event_msg/mod.rs`，负载类型放同目录子模块；随后同步双 README 的 EventMsg 参考表与双 SDK 类型层（`check_docs` 同时校验 `Op` 与 `EventMsg` 全集在四处的显式收录）。
- **带 action 载荷的 `Op` 变体拆独立模块**：`PromptCommand` 的 `PromptAction` / `PromptSelection` 定义在 `src/op_prompt.rs`，应答事件体（`PromptList` / `PromptSwitched`）在 `event_msg` 域 —— 既守住「枚举体外定义」的禁止事项，也让 `check_docs` 不误判变体。新增同类变体照此办理。
- **门禁命令**：`./scripts/release/release_sdk.sh check_docs`。协议文档落后于源码，会在 `check` / `tag` 发布前直接失败。
- **线名清单是编译期产物，不是手抄表**：`build.rs` 按与 `check_docs` 相同的口径（枚举体内 4 空格缩进的大写标识符行 + serde snake_case）从 `op.rs` / `event_msg/mod.rs` / `recorder.rs` 生成 `zhuye_protocol::wire::*_WIRE_NAMES`，`zhuye capabilities --json` 原样输出。变体上出现 `rename` 属性或非预期行形态时 `build.rs` 直接 panic（清单失真比编译失败代价高）。健全性由 `tests/it/event_contract.rs` 把守：生成的每个名字必须是真实 serde tag，且与测试侧独立解析、`discriminant_covers_all_variants` 的手工穷举三者集合相等。
- **形状冻结守卫（`scripts/checks/protocol_shape.py`，进 `docs-gate.yml`）**：`tests/contracts/protocol_shape.json` 记录三组枚举及其可达载荷（132 个类型）的逐字段形状。改动协议后跑 `python3 scripts/checks/protocol_shape.py --write` 刷新快照并随改动一并提交；`--check` 对删变体 / 删改字段 / 改类型 / 可选变必填 / 新增必填字段判「破坏」并必红，确属有意的须在快照的 `approved_breaking` 登记键与理由（刷新后审批即被消费）。下方禁止事项 1 / 4 由该守卫与 `every_generated_wire_name_is_a_real_serde_tag` 机器强制。
- **跨版本接线差异**：下游升级 `zhuye-agent` 前跑 `python3 scripts/checks/protocol_shape.py diff <旧版本> <新版本>`，得到「需新接的变体 / 字段」与破坏性清单（`--json` 供脚本消费）。
- **覆盖矩阵**：新增或移除协议能力时同步 `tests/COVERAGE.md` 的「能力 × 覆盖层」映射表。
- `RolloutRecord::Compaction.context_snapshot` 为可选恢复快照，缺失时保留旧记录语义；快照分隔同一回合的 assistant 增量归并。
- `ToolExecution` 按 session / turn / call 关联开始与终态;超时为未知。`ToolExecutionUncertain` 在恢复时通知宿主,严格 recorder 的能力声明默认 false。
- `HistorySnapshot` 标识构造回合历史时的回放记录数、最后消息所属回合与可见消息数;它仅供审计,不注入恢复上下文。
- `TaskBudgetSnapshot` 是共享任务树账本的时点快照;相同 `task_id` 的事件不可累计,未知用量以估算单独报告。
- `ProvenanceSnapshot` 保存已观察与已污染来源摘要键,用于压缩或子代理结果交接后的恢复;不属于模型消息。
- `McpServerFailedEvent.will_retry` 只能报告实际的自动重试；当前各传输启动失败均不自动重试。
- **`TokenUsage` 的不变式**（`src/event_msg/turn.rs`）：`input_tokens` 是「本次 prompt 的全部输入」，`cached_tokens` / `cache_write_tokens` 都是它的**子集**，`total_tokens = input_tokens + output_tokens`。Anthropic 线缆的 `input_tokens` 不含缓存分段，由 provider 适配层在上报前折入（`TokenUsage::fold_cache_segments`）。读取历史 rollout 时用 `TokenUsage::repair_unfolded_cache_segments` 兼容未折入的旧记录（特征：缓存分段之和 > `input_tokens`；幂等）。改动任何 usage 字段语义前，先确认 `llm` 的适配器、`rollout` 的聚合器与 `pricing::price` 三处口径一致。
- **同一事件变体不得承载两种语义**：`TokenCount` 既发「单次调用快照」又发「回合累计」，靠 `turn_total: bool`（`src/event_msg/agent.rs`）区分 —— 缺省 `false` = 单次调用，单次调用时序列化省略该字段（wire 与引入前逐字节一致）。新增这类「同型不同义」的事件时必须给出显式判据字段，否则消费方只能靠「哪些字段为空」猜，猜错即静默双计。

## 禁止事项

1. 不要改动既有变体的字段名、字段类型或 wire 名——它们是已发布的对外契约。
2. 不要在 `Op` 枚举体内部再定义 enum / struct——`check_docs` 会把它们误当成新 Op 变体（`PlanApprovalChoice` / `UserInputItem` 因此定义在枚举体之外）。
3. 不要改变 `Op` 枚举体的收尾形态（列 0 的 `}`）——门禁脚本靠它判定枚举边界。
4. 不要把新变体插在既有变体中间；新变体追加到枚举末尾，保持既有变体的相对顺序不变。
5. 不要在本 crate 引入仓库内其他 crate 的依赖，也不要在此塞入运行时行为（IO、事件循环、配置读取）。
6. 不要用「退出码 0」「不抛错」代替能力断言——协议层改动的断言必须到字段级。

## 注意事项

- serde 采用 `tag = "type"` + `rename_all = "snake_case"`；协议冻结的前提就是客户端必须容忍未知 `type`，改标签方式等同于破坏冻结。
- 既有变体的可选字段用 `#[serde(default)]` / `skip_serializing_if` 处理，调整字段时要保持同样的可选性语义。
- `src/text.rs` 的截断函数按字符边界切分（多字节安全），改动会影响 wire 上文本的可见长度。
- 注释与文档一律中文；库 crate 用 `thiserror`。

## 深入阅读

- [docs/architecture/architecture.md](../../../docs/architecture/architecture.md) —— §3 协议与会话生命周期、§3 的 v0 冻结与 additive 规则
- [sdks/PROTOCOL.md](../../../sdks/PROTOCOL.md) —— wire 语义与双 SDK 的对应关系
