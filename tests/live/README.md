# 实模型演练层(`tests/live/`)

这一层用**真实模型**跑烛夜的完整 agent 链路,补上 mock provider
永远测不到的行为:真实 SSE 帧、真实工具调用、真实限流(429)、真实
截断续作、真实思考过程。

## 与能力覆盖层的边界

| | 能力覆盖层 `tests/functional/` | 实模型层 `tests/live/` |
|---|---|---|
| 模型 | mock(`ZHUYE_MODEL=mock`) | 真实模型(清单接口实时拉取) |
| 断言 | 字段级、可逐字 | **协议形状级**,不断言回答文本 |
| 网络 | 全程离线 | 需要外网 + 免费额度 |
| 门禁 | **CI 强制**(`run_all.sh functional`) | 可选(`run_all.sh live`),默认 SKIP |

⚠️ **能力断言仍然只写在 `tests/functional/`** —— 本层只断言协议形状与
运行时行为,不重复能力覆盖。两层不重叠、不互相替代。

## 为什么需要它

能力覆盖层用 mock provider —— 确定性、离线、是 CI 门禁。但 mock 永远
测不到:真实 SSE 帧的形状、真实模型的工具调用质量、真实的 429 限流、
真实思考过程、真实的截断续作。

免费模型池让这些**零成本**地跑起来。

## 两条车道

| 车道 | 端点 | 凭据 | 前置条件 |
|---|---|---|---|
| **Kilo 免费池**(默认) | `https://api.kilo.ai/api/gateway` | 免 Key | 无 |
| **OpenCode inference** | `https://opencode.ai/inference/v1` | `Bearer public` | 必须经 dsh 网关 |

Kilo 车道**零外部依赖** —— 只改 `config.toml` 就能用。

OpenCode 车道有 **v2 客户端指纹门**:UA 必须是 `opencode/latest/2.0.26/cli`、
四个会话头、铸造形状的 session id、**逐字**的 `read` / `shell` 工具定义、
且绝不能下发 `tool_choice: none`。这些由 dsh-our-free-model 的本地网关
补齐(它还会把与官方定义不同的同名工具改名并在响应侧还原 —— 烛夜 自带
一个名为 `read` 的内置工具,走这条车道时会被改名再还原)。

```bash
# 启停网关(不自动 npm install —— 装依赖会改宿主状态,需显式触发)
cd ../dsh-our-free-model && npm install
scripts/models/ofm_gateway.sh start
scripts/models/ofm_gateway.sh status
```

## 模型从哪来(不写死)

免费模型集合由**上游**决定,随时可能增删 —— **写死模型 id 必然腐烂**。
烛夜 因此内置了**模型发现能力**:

```bash
zhuye models list --free-only          # 人看
zhuye models list --free-only --json   # 脚本消费
zhuye models pick --free-only          # 只打印一个 model id
```

「免费」的判定走**规则**(`zhuye_llm::FreeModelRules`),三通道:

1. **provider 显式标记** —— Kilo 的 `isFree: true`(权威);
2. **白名单** —— 不带 free 标记但确实免费的 id(默认三个,可配置);
3. **id 模式** —— 默认 `["-free", ":free", "/free"]`。

规则**不包含模型清单** —— 模型本身永远来自 provider 的清单端点。

配置里可以直接写 `model = "free"`:运行时查清单 → 按规则挑一个 →
写进运行时配置。事件流里看到的是**真实 model id**,不是占位符。

演练层的模型选取顺序:

1. `ZHUYE_LIVE_MODELS` 给了 → 用它;
2. 否则调 `zhuye models list --free-only --json` → 拿 provider 的实时清单;
3. 逐个做**能力探测**(带 `tools` 的最小请求)→ 不支持 tools 的模型标为
   **跳过**而不是失败;
4. 取前 N 个(`ZHUYE_LIVE_MODEL_COUNT`)。

```toml
[model_discovery]
enabled = true                    # 关掉则 model = "free" 直接报错
timeout_secs = 20
prefer = "code"                   # id 子串偏好(可空)
always_free = ["union-alpha", "big-pickle", "space-bunny-free"]
free_id_patterns = ["-free", ":free", "/free"]
```

## 配置模板

### Kilo 车道(默认,免 Key)

```toml
# ~/.zhuye/config.toml
[hooks]
enabled = []                      # 演练时关掉内置 hook(只验引擎行为)

[active]
group = "openai"

[[model_group]]
id = "openai"                     # 组 id = 模型 spec 前缀(也是池名)
endpoint = "openai"
api_key = ""                      # 免 Key —— 空 key 不发 Authorization 头
base_url = "https://api.kilo.ai/api/gateway"
timeout_secs = 300                # ⚠️ 见下方「已知限制」
model = "free"                    # 运行时从清单里挑

[[model_group.credentials]]
label = "kilo-free"
api_key = ""
base_url = "https://api.kilo.ai/api/gateway"
model = "free"

[routing]
max_attempts = 8
[routing.main]
primary = "openai/free"
fallbacks = ["openai/cohere/north-mini-code:free"]
```

### dsh 网关车道(OpenCode 车道)

```toml
[[model_group]]
id = "openai"
endpoint = "openai"
api_key = "<forwardKey>"           # ~/.our-free-model/settings.json
base_url = "http://127.0.0.1:18900"
timeout_secs = 300
model = "free"
```

### 跨模型降级链

`[routing].fallbacks` 是**跨模型**降级链:当前模型的凭据池全不可用
(全冷却 / 全被排除)时,自动切到链上的下一个模型继续本轮。

```toml
[routing.main]
primary = "openai/cohere/north-mini-code:free"
fallbacks = [
  "openai/nvidia/nemotron-3.5-lightning:free",
  "openai/minimax/minimax-m3.1-flash:free",
]
```

⚠️ `fallbacks` 里写 `"openai/free"` **不会**自动挑不同模型 —— `free`
每次都解析成同一个。真正降级要写具体 id(或用脚本按清单生成)。

切换时引擎会发 `routing(kind="spec_fallback")` 事件,`from_credential` /
`to_credential` 装的是 `"provider/model"` 形式的 spec。

## 跑法

```bash
# 默认跳过(不发起任何网络请求,退出码 0)
./tests/run_all.sh live

# 真跑
ZHUYE_LIVE=1 ./tests/run_all.sh live

# 指定车道(默认 Kilo 免费池:免 Key、无客户端指纹门)
ZHUYE_LIVE=1 \
ZHUYE_LIVE_BASE_URL=https://api.kilo.ai/api/gateway \
ZHUYE_LIVE_API_KEY= \
./tests/run_all.sh live

# 指定模型(逗号分隔);不指定则从清单里取
ZHUYE_LIVE=1 ZHUYE_LIVE_MODELS=cohere/north-mini-code:free ./tests/run_all.sh live
```

单轮手动跑:

```bash
zhuye exec "用一句话回答:1+1 等于几?"
zhuye models list --free-only
zhuye doctor --check-network          # 自检(含模型清单检查)
```

### 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `ZHUYE_LIVE` | 空 | 设 `1` 才真跑(否则 SKIP) |
| `ZHUYE_LIVE_BASE_URL` | `https://api.kilo.ai/api/gateway` | provider 端点 |
| `ZHUYE_LIVE_API_KEY` | 空 | 免 Key 端点留空;dsh 网关填 `forwardKey` |
| `ZHUYE_LIVE_MODELS` | 空 | 逗号分隔模型 id;空则从清单取 |
| `ZHUYE_LIVE_MODEL_COUNT` | `3` | 从清单取几个 |
| `ZHUYE_LIVE_RETRIES` | `2` | 单个用例重试次数(限流是常态) |
| `ZHUYE_LIVE_RETRY_DELAY` | `5` | 重试间隔(秒) |
| `ZHUYE_LIVE_DRAIN_TIMEOUT` | `180` | 事件流等待预算(秒) |
| `ZHUYE_LIVE_TOKEN_BUDGET` | — | 预留:token 预算护栏 |

### 横向对比演练

```bash
scripts/models/free_model_practice.sh --count 3
scripts/models/free_model_practice.sh --models cohere/north-mini-code:free --out report.md
```

输出 Markdown 对比表(终态 / 耗时 / token / 工具调用数 / 错误分类)。
**不是门禁** —— 退出码只反映脚本自身错误。

## 断言口径

只断言**协议形状**:

- 事件序:`turn_started` → delta → `token_count` → `turn_complete`;
- `turn_id` 首尾一致;
- `usage` 四字段齐全且 `total_tokens > 0`;
- 工具调用成对(`tool_call_begin` / `tool_call_end` 数量相等);
- `turn_complete.status == "success"`。

**不断言具体回答文本** —— 真实模型的输出不确定,逐字断言只会制造假失败。
内容类需求一律用宽松判定或直接跳过。

上游限流(429)判为**跳过**而不是失败 —— 测的是代码,不是配额。

## 已知限制

| 限制 | 说明 | 缓解 |
|---|---|---|
| **配额是全局的** | 免费池 429 常见(OpenCode 车道按会话计额度,`retry-after` 可达 12h) | 用例自带重试;429 判为跳过;**矩阵必须串行** |
| **地区门 403** | 免费车道按出口 IP 判地区 | 换出口后重跑 |
| **模型集合随时变** | 上游随时下架某个 id | 清单每次实时拉取;fallback 链兜底 |
| **慢首字 / 思考静默** | 实测首字 >30s、思考阶段可静默 60~70s | v1.10 起超时语义为「建连 + **读空闲**」双层(默认 300s):流只要还在吐字节就不会超时,合法长流不再被总时长腰斩;仅无字节静默超过 300s 才需调大 |
| **思考过程字段名不一** | 多数端点用 `delta.reasoning_content`,免费池用 `delta.reasoning` | 烛夜 两个都认(`reasoning_content` 优先) |
| **usage 可能在结束原因之后** | 部分端点把 usage 放在尾部额外 chunk | 烛夜 收到结束原因后会在有界窗口内继续读 usage |
| **部分模型不支持 tools** | provider 直接 400 | 能力探测识别并跳过 |
| **prompt 可能被上游记录** | Kilo 模型卡明示 | **只用合成数据**,不要喂真实仓库内容 / 凭据 |
| **`context_window` 可能不披露** | OpenCode 原生车道只给 id | 用 `[context_windows]` 段显式声明 |

## `cli_e2e` —— 全量端到端场景套件(双轨架构:真模型 + 本地模型数据网关)

与上面的 pytest 用例(16 条协议形状断言)**同层双车道**:pytest 用例打的是「模型 + 协议形状」,而 `cli_e2e` 覆盖**全部会话能力、内置与外部工具、多代理编排、插件生态、多方言路由治理与全部 21 个顶层 CLI 子命令**(共 **19 组、87 个场景**)。

套件已彻底移除进程内 `MockClient`(`ZHUYE_E2E_MOCK`),统一收敛为**双轨真实 Wire 架构**:

### 两种运行轨道

```bash
# 轨道一 · 真模型:走 cli_e2e.toml 里的真实外部端点(本地/准发布演练,需网络与额度)
# 注:标记为 gateway_only=True 的纯基础设施故障注入场景(小窗口压缩阈值/429/SSE断流等)自动 SKIP
ZHUYE_LIVE=1 bash tests/live/cli_e2e.sh

# 轨道二 · 本地模型数据网关:真实 Rust Provider + reqwest HTTP/SSE wire + ScriptedGateway 预置响应数据
# 零外网、零 token、100% 确定性,直接作为 CI 强制门禁运行全部 87 个场景
ZHUYE_E2E_GATEWAY=1 bash tests/live/cli_e2e.sh

# CI 完整网关门禁入口(三段:cli_e2e 87 场景 + 实模型层 pytest 16 条 + 评测流水线 18×2):
./tests/run_all.sh e2e-gateway
```

可选宿主真环境增强开关(默认不启用,无 GUI / 浏览器环境下走真实插件二进制握手 + 审批门下限 + 优雅降级断言):
- `ZHUYE_E2E_REAL_GUI=1`:在具备桌面截屏权限的宿主机上执行 `computer-use` 真实截屏;
- `ZHUYE_E2E_REAL_BROWSER=1`:在已构建上游浏览器驱动的环境下执行真实页面导航与快照。

### 双轨模型来源的分工

| 轨道 | 模型来源 | HTTP/SSE Wire | usage 缓存分段 | 覆盖定位 |
|---|---|---|---|---|
| **网关(`ZHUYE_E2E_GATEWAY=1`)** | `tests/functional/gateway.py` (`ScriptedGateway`) | 真实 `reqwest` + OpenAI/Anthropic/Google/Responses SSE | 可精确注入 | CI 强制门禁:全状态机 + 真 Wire + 多方言 + 故障注入 + 压缩摘要 |
| **真模型(`ZHUYE_LIVE=1`)** | 真实外部 LLM provider(`cli_e2e.toml`) | 真实 `reqwest` | 取决于上游 | 本地/夜间演练:真实推理、工具选择质量与上游真实行为 |

### 文件布局

| 文件 | 职责 |
|---|---|
| `cli_e2e.sh` | 套件入口:逐场景起独立进程,每个检查项折成一条 tcase |
| `cli_e2e_run.py` | 单场景执行器(一场景一进程,崩溃/超时互不牵连;`gateway_only` 在真模型轨自动 SKIP) |
| `cli_e2e_lib.py` | 共享库:配置解析、隔离环境、多方言/多凭据网关装配、`serve`/`run_cli` 驱动、隔离插件暂存(`stage_repo_plugin`) |
| `cli_e2e_scenarios/` | 19 个按域拆分的场景模块(`sc_*.py`) + 注册表 `__init__.py`(共 87 个场景) |
| `cli_e2e.example.toml` | 配置模板(全中文注释,收录全部 87 个场景配置段);真实 `cli_e2e.toml` 已 gitignore |

### 场景分组(19 组 · 87 场景)

| 组 | 模块 | 场景数 | 覆盖范围 |
|---|---|---|---|
| plan | `sc_plan.py` | 4 | 出 plan → 批准开发提交、打回修订、只读门控、`PlanWrite` 草稿事件与 `EnterPlanMode` 动态进入 |
| tools | `sc_tools.py` | 6 | `ls`/`glob`/`grep`/`find_symbol`/`multi_edit`/`apply_patch`/`delete_file`、AST 搜索改写 + Notebook、Git worktree + checkpoint/rollback、`image_view`/`pdf_read`/`sleep`/`echo`/`preference`/`list_agents`、本地 HTTP `web_fetch`/`web_search` + 结果预算 `spill_read`、`confirm`/`select` + `tool_search` 延迟激活 |
| compact | `sc_compact.py` | 6 | 阈值自动压缩、手动强制、LLM 摘要、rapid-refill 熔断、窗口占满收口、自定义 `instructions` 与压缩后活跃文件自动重读恢复 |
| goal | `sc_goal.py` | 6 | 自校验闭环、未达成续作注入、token 预算熔断、`goal-queue` 插件、`blocked` 终态阻断退出、多目标队列串行推进 |
| orchestration | `sc_orchestration.py` | 7 | 异步子代理通知与 `resume` 续派、嵌套深度上限与 `CancelSubagent`、子代理审批/提问冒泡与越界硬拒、协调者 worktree 隔离、Side-Channel 生命周期、`Task*`/`Team*`/`SendMessage`/`Todo*`、`zhuye discussion run` 与 `zhuye pipeline run` |
| schedule | `sc_schedule.py` | 2 | Cron 创建列出持久化与分钟触发自动起回合、Autopilot 空闲续航触发与 `SETTLED` 收口 |
| cache | `sc_cache.py` | 3 | 空闲期保温、缓存命中读取(`cached_tokens`)、缓存写入分段(`cache_write_tokens`) |
| interact | `sc_interact.py` | 7 | 中断、转向(`now`/`attachment`)、结构化与自由提问、工具审批放行/拒绝、`--full-auto` 气泡通知与高危强审、`Op::Shutdown` 优雅关机 |
| session | `sc_session.py` | 4 | 续作回放、回退截断、迭代上限、会话级 token 预算 |
| ext | `sc_ext.py` | 5 | 子代理、文件式子代理 spec、后台 bash 任务、客户端远程工具、管理面查询 Op |
| guard | `sc_guard.py` | 4 | OS 沙箱越界拦截、`read_before_edit` 门控、回合级审批策略、PromptGuard 输入注入拦截/复核 + PII Enforce 掩码 + API 密钥擦除 |
| reliability | `sc_reliability.py` | 5 | 429/502 退避重试与主备组 `model_fallback`、复杂度路由 + Anthropic/Google 原生方言 + OpenAI Responses API、SSE 半截断锚点恢复与 `max_tokens` 续写、`strict_tool_journal` 崩溃对账 + `disallowed_tools` + 策略热更新、`config.toml` 热重载 + OTLP spans/metrics 上报 |
| persona | `sc_persona.py` | 2 | 双级 `AGENTS.md` 注入顺序与来源标注、`persona.toml` 注入与偏好审批门闭环 |
| memory | `sc_memory.py` | 5 | 双作用域注入与读审计、写读回流、多主题写入与 `consolidate` 合并、SQLite FTS5 中文检索召回、会话笔记异步提取与跨轮 `recall_notes` |
| hooks | `sc_hooks.py` | 5 | `PreToolUse` deny、`Stop` 否决续作、`UserPromptSubmit` 门控、非零退出/超时 fail-closed、`PreToolUse(ask->HookApproval)` + `PostToolUse`/`PostToolUseFailure` 载荷 + `search_budget` |
| skills | `sc_skills.py` | 2 | 技能索引渐进披露与激活、`read_skill_resource` 三态与逃逸拦截 |
| mcp_lsp | `sc_mcp_lsp.py` | 4 | Stdio MCP(Tools/Resources/Prompts)、动态 `AddMcp`/`RemoveMcp`/`ReloadMcp` + Elicitation、Streamable HTTP + OAuth 2.0 PKCE、LSP 代码导航五操作与写门控 |
| plugins | `sc_plugins.py` | 6 | 插件 agents+skills、`plugin-demo` 真 WASM 钩子 + 斜杠命令、门控插件开关、`kms` + `shell` 真二进制、`git-tools` 真二进制、`computer-use` + `browser` 真二进制握手与降级 |
| cli | `sc_cli.py` | 4 | `zhuye exec` 全模式(`--image`/`--full-auto`/`--auto-root`/`--plan-mode` 122&0/恢复三选一)与全部 21 个顶层 CLI 子命令 |

### 三条约束

1. **字段级断言协议形状与副作用产物,不断言自由文本** —— 网关轨下全部检查均为确定性硬断言;真模型轨下对依赖特定工具调用顺序的检查按实际触发情况校验或显式 skip;
2. **每个场景完全隔离** —— 独立假 `HOME`(`ZHUYE_HOME`)+ 独立配置 + 独立工作区,绝不触碰真实 `~/.zhuye`;
3. **插件工作树零污染** —— 测试夹具插件一律经 `stage_repo_plugin` 拷入场景临时目录注入二进制后再安装,禁止向工作树 `tests/fixtures/plugins/*/bin/` 直接写文件(同时规避 macOS ad-hoc 签名缓存覆写 `SIGKILL`)。

## 排障

**`no model configured for the active provider`**
→ 配置里没写 model。写具体 id,或写 `model = "free"`(需 `[model_discovery]
enabled = true`)。

**`cannot fetch model list` / `provider 不支持模型清单`**
→ 该 provider 没有清单端点。显式配置具体 model id。

**`auth failed`(401)**
→ 请求打到了**付费**模型上,或 key 无效。检查 model id 拼写;确认
`base_url` 指向免费池。

**`ALL_CREDENTIALS_EXHAUSTED`**
→ 池内凭据全不可用(常见于 429 全冷却)。配多个 credential,或用
`[routing].fallbacks` 做跨模型降级。

**思考过程看不到**
→ 端点用了第三种字段名(`delta.reasoning_details[]`),当前不解析 ——
见「已知限制」。

**`SSE_PARSE_ERROR: Transport error: error decoding response body`**
→ v1.10 起 provider 超时是「建连 + 读空闲」双层语义(默认 300s),合法长流
不会被总时长掐断;mid-stream 可重试错误也会自动重试至 `[routing] max_attempts`
(默认 10)耗尽。若仍出现,说明连接真的挂死超过 300s(期间零字节)——
调大该 provider 段的 `timeout_secs`。
