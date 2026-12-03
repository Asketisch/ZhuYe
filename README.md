# 烛夜

<p align="center"><img src="res/logo.png" alt="烛夜官方 logo" width="180"></p>

<p align="center">“折烛夜一花，倾与二君子尝。”<br><sub>——《纂异记·嵩岳嫁女》</sub></p>

<p align="center">
  <b>中文</b> · <a href="README.en.md">English</a>
</p>


烛夜是一个 AI agent 运行时框架,用 Rust 编写。你把它嵌进自己的产品,agent 就在你的产品里跑起来:读代码、改文件、调工具、调模型、开子代理。

它不是终端里的编程助手——那种产品用现成的就够了。烛夜是造 agent 的底盘:装好的产品是房子,烛夜是盖房子的那套框架。

## 核心特性

- **随模型切换的智能提示词** —— 选择自动模式后,按模型名精确匹配或最长前缀匹配内置变体,未命中回落默认提示词;也可手动选方案并用全局或工作区 Markdown 覆盖。匹配作用于默认主 agent 提示词、内置工具描述和未写正文的子代理角色;自定义 agent 正文保留原样。默认模式使用默认提示词;切换会话方案后会立即失效系统提示词快照并在后续请求应用新方案。[提示词说明](docs/prompts.md) · [匹配实现](crates/abilities/zhuye-prompt/src/catalog.rs)
- **额度感知与自动切换** —— 配置多个凭据和 fallback 模型后,遇到额度耗尽可冷却凭据、尝试其他凭据或备选模型。默认启用的 `smart-switch` 在常驻 `serve` 新会话中,对配置了受支持 `check_via` 的凭据周期查询余额或套餐,提前冷却耗尽的凭据,恢复后重新加入轮换;整组耗尽时发事件供宿主处理,不会自行持久化切换组。查询失败或未取得额度数据时,保留已有的耗尽冷却。[智能切换](plugins/smart-switch/README.md)
- **按任务路由模型** —— 默认启用的 `model-routing` 插件支持配置思考档位映射、备选模型链,以及按输入复杂度、工具需求和失败情况启发式升降档;降档迟滞减少频繁切换。自动分级需要配置档位和模型,并支持 `[routing]` / `[subagent_models]` 配置热重载更新已挂载的路由插件。[模型路由](plugins/model-routing/README.md)
- **按收益决定缓存保温** —— 可显式开启提示词缓存保温:根据真实缓存用量回执、内置模型费率和预期节省判断是否重放,并使用原凭据发送短请求;提示词等前缀发生变更时放弃旧候选,替换会话取消令牌时同步重绑缓存保温的父取消信号。保温会产生额外模型调用与费用,默认关闭。[决策实现](crates/abilities/zhuye-llm/src/cache_warming.rs) · [调度实现](crates/runtime/zhuye-core/src/cache_warming.rs)
- **可组合的插件扩展** —— 一个声明式插件可组合命令、子代理、技能、hooks、MCP server 和 WASM 工具;也支持进程内有状态插件,挂载工具、hook、提示词段和后台任务。声明式插件与进程内插件支持热重载;插件子代理优先加载 Markdown 正文作为系统提示词(正文为空时回退 frontmatter 描述)。浏览器、常驻 shell、桌面操作等按需接入,WASM 组件需要构建时启用相应 feature。移除目录来源的插件市场时会保留用户原目录。[插件指南](docs/plugins.md)
- **可检索、可管理的长期记忆** —— 项目和用户记忆按 agent 隔离,默认以 Markdown 条目和主题文件保存;配置 agent 的记忆作用域后,引擎按当前输入和预算选取记忆注入,无主题文件且内容较少时默认后端会全量注入。可显式启用 SQLite 后端,以 FTS5 检索、条目版本和删除墓碑管理记忆;后续读写会先合并检测到的 `MEMORY.md` 人工编辑。偏好单独记录,需用户确认后才注入。[存储装配](crates/abilities/zhuye-memory/src/backend.rs) · [检索注入](crates/runtime/zhuye-core/src/graph/nodes/pre_loop.rs)
- **长会话的渐进式上下文管理** —— 接近上下文预算时先做本地裁剪,不足时再升级到模型摘要;会话笔记以 JSONL 保存并在后续回合注入;headless 入口还会按输入通过 BM25 召回其他会话的相关笔记。默认 Markdown 后端的跨会话召回不按项目过滤,SQLite 后端则按项目过滤。大工具结果可按预算截断或落盘供后续读取。[能力与边界](docs/features.md)
- **可嵌入、可编排** —— Rust 库、headless CLI 和 Python / TypeScript SDK 共用引擎;宿主语言函数可注册为模型工具。异步子代理立即返回回执,完成后结果注入当前回合,配置记录器时会尽力写入会话记录,父回合中断时级联取消。用户驱动的侧通道则使用独立会话、取消令牌和并发额度,不写入主会话历史;还提供角色讨论、团队、DAG 流水线和目标模式。[SDK](docs/sdk.md) · [回合收尾实现](crates/runtime/zhuye-core/src/graph/nodes/check_stop.rs) · [侧通道实现](crates/runtime/zhuye-core/src/side_channel/driver.rs)

## 长期记忆如何工作

- **按用途分层**:项目记忆位于工作区的 `.zhuye/agent-memory/<agent>/`,适合保存项目约定并纳入版本管理;用户记忆位于烛夜用户数据目录下,适合跨项目使用。两者按 agent 名称区分,`MEMORY.md` 存条目,`topics/` 可存较长的主题内容。
- **按当前问题召回**:为 agent 配置记忆作用域后,引擎用本轮最近的用户输入检索,默认后端按 BM25 排序相关条目,无匹配的条目优先选择排列靠后的内容;注入上限为 8,000 字符,同一回合内复用检索结果。无主题文件且内容足够小时,默认后端直接注入全部记忆。[检索实现](crates/abilities/zhuye-memory/src/retrieval/sections.rs)
- **可由 agent 管理**:`memory` 工具支持列出、读取、写入和删除条目与主题,也可整理条目;条目写入支持仅新建和基于预期旧值的乐观锁。读操作请求 `Auto` 权限,写操作请求 `Prompt` 权限,实际审批取决于宿主策略。[工具实现](crates/runtime/zhuye-exec/src/tools/memory.rs)
- **偏好需要确认**:agent 可以观察并记录偏好候选,用户确认后才会注入后续会话;偏好更新采用跨进程锁和快照校验,避免并发观察覆盖用户的拒绝。可选 SQLite 后端提供 FTS5、版本和删除墓碑,并在检测到投影被修改时合并人工编辑。[偏好工具](crates/runtime/zhuye-exec/src/tools/preference.rs) · [SQLite 后端](crates/abilities/zhuye-memory/src/sqlite/mod.rs)
- **可观察记忆访问**:配置会话记录器后,非空记忆注入及部分记忆写入会尽力记录访问摘要;会话统计和 Markdown 导出可汇总读写次数。记录为 best-effort,不能视为完整审计日志。[记录实现](crates/runtime/zhuye-core/src/graph/nodes/pre_loop.rs) · [统计实现](crates/resources/zhuye-rollout/src/index/stats.rs)

## 快速开始

引擎要求 Rust 1.89(edition 2024)。先编出二进制:

```bash
cargo build -p zhuye-cli
ZHUYE_MODEL=mock ./target/debug/zhuye exec "hello"
```

`ZHUYE_MODEL=mock` 是显式的离线模型——不配 API key 也能跑,且不会被静默替换成别的 provider。想用真模型就设 `OPENAI_API_KEY` 或 `ANTHROPIC_API_KEY`。事件以 JSONL 走 stdout,tracing 日志走 stderr(`zhuye exec | jq` 不被日志污染)。

## 真实模型测试

两个真实模型脚本解决的问题不同,不能互相替代。它们都会调用真实 provider,请确认成本和配额后再运行。

**`tests/eval/run_quality.sh`** —— 固定任务集的成对质量评测。它比较基线二进制和候选二进制,用外部产物验收结果,并输出成功率、耗时、token、工具调用和缓存指标:

```bash
export ZHUYE_EVAL_BASELINE=/path/to/baseline-zhuye
export ZHUYE_EVAL_CANDIDATE=/path/to/candidate-zhuye
export ZHUYE_EVAL_MODEL=<provider-model-id>
export ZHUYE_EVAL_BASE_URL=<openai-compatible-endpoint>
export ZHUYE_EVAL_API_KEY=<api-key>
export ZHUYE_EVAL_REPETITIONS=3
bash tests/eval/run_quality.sh
```

报告写入 `target/eval-quality/report.json`,门禁判定写入 `target/eval-quality/gate.json`。默认是 `observe` 模式,只记录结果,不因样本不足或质量回退改变退出码。

**`tests/live/run.sh`** —— 实模型演练层。它检查真实流式响应下的协议形状、事件序、终态、usage 和工具调用配对,不把模型回答文本当作验收标准:

```bash
ZHUYE_LIVE=1 \
ZHUYE_LIVE_BASE_URL=<provider-endpoint> \
ZHUYE_LIVE_API_KEY=<api-key> \
ZHUYE_LIVE_MODELS=<model-id-1,model-id-2> \
bash tests/live/run.sh
```

不设置 `ZHUYE_LIVE=1` 时会跳过且不发起请求。更多模型发现、重试和预算变量见 [tests/live/README.md](tests/live/README.md)。

## 三种用法

**进程内链接(Rust)** —— 引擎是库,直接连进你的进程:

```rust
use zhuye::{Submission, Zhuye};

let agent = Zhuye::builder("mock").workspace(".").build()?;
let mut stream = agent.submit(Submission::user_input("hello")).await;
while let Some(event) = stream.next().await {
    let _ = event;
}
```

**headless 单轮** —— 跑一轮就退,事件 JSONL 流适合脚本与 CI:

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "重构这个模块"
```

**常驻会话(Python / TypeScript SDK)** —— `zhuye serve` 提供 stdio JSONL 会话服务,官方 SDK 在其上封装;宿主语言的函数注册个名字就能被模型调用,不用改写成 Rust(推理在 Rust 引擎,业务逻辑留在你的进程):

```python
from zhuye import ZhuyeAgent, ToolOutput, ContentBlock

agent = ZhuyeAgent.spawn()
agent.register_tool(
    "get_weather", "查询城市天气",
    {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
    lambda args: ToolOutput(
        content=[ContentBlock(type="text", text=f"{args['city']} 晴")],
        is_error=False, metadata={}, elapsed_ms=0,
    ),
)
for ev in agent.submit("北京天气如何?"):
    if ev["msg"]["type"] == "turn_complete":
        break
agent.close()
```

## SDK 分发

- **Python**(PyPI):[`pip install zhuye`](https://pypi.org/project/zhuye/) —— 纯标准库,零运行时依赖
- **TypeScript**(npm):[`npm install zhuye`](https://www.npmjs.com/package/zhuye) —— API 同构

接入细节见 [docs/sdk.md](docs/sdk.md)。

## 文档

| 文档 | 内容 |
|------|------|
| [docs/architecture.md](docs/architecture.md) | 架构:分层、协议、状态转移、设计决策 |
| [docs/features.md](docs/features.md) | 特性列表与边界 |
| [docs/cli.md](docs/cli.md) | CLI 参考:子命令 |
| [docs/sdk.md](docs/sdk.md) | SDK 与使用说明(Python / TS) |
| [docs/plugins.md](docs/plugins.md) | 插件使用(manifest、安全模型、WASM) |
| [docs/plugin-dev-guide.md](docs/plugin-dev-guide.md) | 插件开发指南 |
| [docs/configuration.md](docs/configuration.md) | 配置与环境变量 |
| [docs/development.md](docs/development.md) | 开发与发布流程 |
| [docs/eval-baseline.md](docs/eval-baseline.md) | 真实任务评测基线与前后对比 |
| [SECURITY.md](SECURITY.md) | 安全说明 |

## 许可

引擎与 CLI 是 [Apache-2.0](LICENSE),Python SDK 与 TypeScript SDK 各自的包清单为 MIT。仓库:<https://github.com/Asketisch/ZhuYe>。
