# 能力总览

<p align="center">  <b>中文</b> · <a href="features.en.md">English</a>  </p>

> 本文是烛夜(ZhuYe)的能力说明与已知边界,按「默认启用 / 需配置 / 需插件」
> 逐条标注。快速上手见根目录 [README](../../README.md);引擎内部怎么搭见
> [architecture.md](architecture.md);工具与 hook 的字段级规范见
> [tools-and-hooks.md](../specs/tools-and-hooks.md)。

## 嵌入的三种用法(默认)

同一套 Rust 引擎有三种用法,全部**默认可用**,选哪种取决于你的宿主:

| 用法 | 入口 | 说明 |
|------|------|------|
| 进程内链接 | `zhuye` 库门面 | `Zhuye::builder(model).workspace(".").build()?` + `Submission::user_input`,在宿主进程里直接驱动,适合把 agent 当模块嵌入 |
| headless 单轮 | `zhuye exec` | 跑一轮就退出;事件 JSONL 走 stdout、tracing 走 stderr,`zhuye exec \| jq` 不被日志污染 |
| 常驻会话 | `zhuye serve` | stdio JSONL 协议入口;Python / TypeScript SDK 都构建在它上面,支持多轮共享状态、远程工具回执、审批等交互 |

离线开发时,examples 与 e2e 用 `ZHUYE_MODEL=mock` 跳过真实 LLM 网络调用,
不配 API key 也能跑。

## 工具留在你自己的进程里(默认)

你在 Python 或 TypeScript 里写的函数不用改写成 Rust。注册一个名字和参数
格式,模型要用的时候引擎把请求经 serve 协议发回你的进程,函数跑完把结果回
执;内置 / MCP / 远程工具都走同一个 `ToolExecutionQueue`。

## 核心内置工具(默认)

引擎自带 **22 个无条件核心内置工具 + 3 个门控插件工具**(`zhuye-tools`
的单一注册清单,exec / serve / lib 门面三条路径共用):

无条件注册(22):

`echo`、`bash`、`background_status`、`read`、`write`、`edit`、`delete_file`、
`grep`、`glob`、`EnterWorktree`、`ExitWorktree`、`ast`、`web_fetch`、
`ask_user_question`、`ask_user`、`request_human_input`、`tool_search`、
`image_view`、`brief`、`get_context_remaining`、
`checkpoint`、`rewind`（原规划三件 `EnterPlanMode` / `ExitPlanMode` / `PlanWrite` 已抽入默认开启的 `plan-mode` 内置插件，可用 `[plugins].disabled_plugins` 或 `--plugin-profile pure` 关闭）。

门控插件工具(默认开关见下,可整体禁用,见下方「三层工具管控」):

- `web_search` —— `web-search` 插件(Brave Search API;`[web_search]` 段配
  key,审批 Auto;默认开);
- `notebook_edit` —— `notebook` 插件(Jupyter cell 级编辑,与
  read_before_edit hook 联动;默认开);
- `deferred_call` —— `tool-defer` 插件(MCP 工具的目录公告 + 按需转发,
  queue 在派发前展开成真实调用;默认关)。

注意:这是**核心注册清单,不是全集** —— 编排、cron、插件可再注册其他工具。
发给 LLM 的工具 schema 会经 PreLoop 裁剪(见 architecture.md §5),未注册
或被裁剪的工具不进 prompt。`bash` 默认跑在系统沙箱里(见「安全闸门」)。

## 三层工具管控

工具的「关」有三个正交入口,粒度从粗到细:

| 层 | 入口 | 效果 |
|---|---|---|
| 装配期·注册门控 | `[plugins].disabled_plugins`(插件级) | 工具**不进注册表**:`tool_search` 搜不到、调用 tool not found;默认开的门控插件(web-search / notebook)关闭走这里 |
| 定义期·可见性过滤 | `[active] tools` / `[active].disallowed_tools`(工具名级) | 工具已注册,仅 **LLM 不可见**(白名单 ∩ / 黑名单 ∪,可与 agent 文件 frontmatter 组合) |
| 执行期·审批 | 权限规则 / floor(操作级) | 决定能否执行;`bash` 默认 Prompt,`web_search` 默认 Auto |

门控与捆绑插件的默认开关表(`BUNDLED_PLUGIN_DEFAULTS` 共 **23 项** / `bundled_plugin_enabled_with_profile` 判定优先级:显式禁用 > 显式启用 > `profile == Pure` 关闭非白名单 > 默认开关)定义在 `zhuye-plugin`。其中 `[plugins].profile` 可选 `"standard"`(默认全开套件)或 `"pure"`(纯基座内核:仅保留核心 Agent Loop + 基础工具 + skill + MCP + hook,并剥离未入白名单的默认插件)。纯工具/Hook 门控(如 `web-search`、`notebook`、`goal-queue`、`verify-hooks`、`lsp`、`tool-defer`)变更后需**重启会话生效**;进程内 `RuntimePlugin`(包括 `plan-mode`、`goal-mode`、`smart-prompt`、`model-routing`、`background-watch`、`privacy-masking` 等 16 项)支持通过 `reload_plugins_v2` 对 `[plugins]` 与 `[plugins.config.<name>]` 热重载(`smart-switch` 随 `model-routing` / `[routing]` 变更重载)。

## 形态判断(主循环 vs 插件)

根 [AGENTS.md](../../AGENTS.md) 开发流程检查表第 1 条的完整口径收录在本节:
**所有功能开发**(新能力、既有能力的扩展 / 行为变更、bug 修复引入新行为)
动手实现前,必须先回答两问,答案写进 commit message 或 PR 描述:

- **第一问:是否属于主循环?** 该能力是否为 Submission 消费 →
  StateGraph(PreLoop → ModelCall → ToolExec → CheckStop)流转必需的
  引擎机制(协议 Op/EventMsg/Item、状态转移、审批与权限、持久化回放、
  上下文治理、ToolExecutionQueue)?非主循环而允许内置的例外仅两类:
  SDK 门面必需的原语、性能关键的通用工具(先例:多 agent 编排,见上文
  「编排五原语」);
- **第二问:能否以插件形式存在?** 插件能力槽:commands / 子代理 /
  hooks / skills / MCP servers / WASM 工具(manifest 权威在
  `crates/resources/zhuye-plugin/src/manifest.rs`,开发指南见
  [dev-guide.md](../plugins/dev-guide.md))。

决策矩阵:

| 第一问(主循环?) | 第二问(槽可承载?) | 形态 |
|---|---|---|
| 是(或属两类内置例外) | — | 内置,理由写进 commit / PR |
| 否 | 能 | **必须插件**(外部接入 / 领域特定 / 可启停 / 第三方可定制);先例:`zhuye-computer-use` / `zhuye-shell` / `zhuye-git-tools` / `zhuye-kms` 作为 `plugins/*` 能力本体挂载、不进 SDK facade |
| 否 | 能,但须保持原工具名 / 审批 / 默认行为(外部用法零影响) | **门控型插件**:能力本体留引擎 crate,注册由插件启用状态门控(判定单一事实源 `zhuye-plugin::bundled_plugin_enabled`,默认开关表 `BUNDLED_PLUGIN_DEFAULTS`);先例:`goal-queue`、`web-search`、`notebook`、`verify-hooks`、`lsp` |
| 否 | 不能(需引擎内部状态) | goal-queue 式引擎侧特例装配,或先扩展插件系统再承载;理由必须写明 |

拿不准时先做插件。

工具批次顺序、执行对账、回合调度、任务树预算和上下文来源属于主循环
的通用执行保证,必须与队列、持久化和取消流程原子配合,插件不能独立保证;
领域任务与业务验收仍由宿主、hook 或插件提供。串行回合、严格记录、任务树
预算和动态上下文均可通过配置关闭或移除对应段回滚;来源治理可设为 `off`。
显式配置隔离而创建失败时始终拒绝派发,撤销隔离配置才回到共享工作区。

子代理续派是内置多 agent 编排原语:主代理可向同一个 `call_<role>` 工具
传入已完成子会话的 `session_id` 和新 `prompt`,沿用该会话的上下文与工作区;
并发续派或角色不匹配会被拒绝。会话在当前进程和父工厂内保留,最多 64 个,
淘汰后或进程重启后不可续派。每次续派计入当前任务树预算。

**门控型与三层过滤的关系**:注册门控(插件级,`[plugins].disabled_plugins`,
工具不进注册表)→ 可见性过滤(工具名级,`[active] tools` / `disallowed_tools`,
LLM 不可见)→ 执行期审批(权限规则 / floor);三层正交,不要混用入口,
细节见上文「三层工具管控」。

## 形态判断结论(不插件化清单)

按上文「形态判断(主循环 vs 插件)」铁律逐项过审后,**保留内置**
的能力与理由:

- 文件族 / bash 族 / ask_user 族 / `tool_search` /
  `get_context_remaining` —— 主循环必需(StateGraph 流转、审批 side-channel、
  上下文治理直接依赖;Plan mode 三件套、Goal 自驱循环与模型提示词层已抽入默认开启的 `plan-mode` / `goal-mode` / `smart-prompt` 内置插件,可在保留默认体验的同时按需关闭);
- `checkpoint` / `rewind` / worktree 工具 —— 依赖引擎 recorder 与 rollout
  截断(经 ToolContext 的引擎内部状态),且 workspace 侧快照已由 git-tools
  插件提供,内置版承载「会话回退」语义,二者不混;
- `brief` / `image_view` —— 纯本地通用便利工具(`image_view` 返回多模态
  ContentBlock,插件工具输出无法承载);
- `ast` —— tree-sitter 重依赖,现内置支持结构化检索与 `CodeGraph` 依赖图 / `RenamePlan` 重构校验,后续按 feature-gate 演进而非插件化;
- 厂商 quota provider(13 个实现:Aihubmix / DeepSeek / Kimi / Minimax / Moonshot / Newapi / Novita / OpenRouter / SiliconFlow / StepFun / Zenmux / ZhipuBalance / Zhipu)—— `ModelRegistry` / `QuotaTracker` 进程内机制,供 SDK 门面 re-export;
- `langfuse_tracker` hook —— 插件 hook 槽(shell / WASM)无法承载 OTLP/HTTP 上报,需先扩展插件 hook 形态(列路线图);
- `zhuye-eval` —— 独立评测工具(`zhuye-eval-score` 二进制),非 agent 运行时能力,不插件化。
- Persona / 用户偏好(F19,`persona.toml` + `preferences.json` +
  `preference` 工具 + `zhuye preference` 子命令)—— 注入点在 StateGraph
  PreLoop 的 system prompt 组装;插件 hook 只能注入 user 消息,做不了
  system prompt 段;偏好库需跨会话持久化 + 用户确认管理面(与内置
  hooks 启停同型),故保留内置并走主循环。

## 多 LLM provider(默认)

原生实现 **Anthropic、OpenAI(Chat Completions & Responses)、Ollama、Google AI(Gemini)、`endpoint = "cursor"`**（`CursorClient`）以及离线 `mock`(不配 key 也能跑)。OpenAI 兼容接口可以服务其他厂商(通过 `base_url` 指向任意兼容网关),不必为每家写独立原生客户端。提示词库按配置或模型切换([prompts.md](../specs/prompts.md)),并可配合 `model-routing` / `smart-switch` 插件实现分级与 fallback 候选链。

## 编排五原语(默认)

多 agent 编排是引擎自带的能力,不是插件。五个原语各自独立成 crate:

| 原语 | crate | 说明 |
|------|-------|------|
| 子代理 | `zhuye-subagent` | 子代理工厂,并发在途 ≤16;可用独立模型 registry |
| 角色讨论 | `zhuye-discussion` | 多角色讨论编排,消息总线 + 收敛判定 |
| 任务/团队 | `zhuye-task` | 声明式任务、团队 / squad 委派 |
| 流水线 | `zhuye-pipeline` | DAG 流水线;`Abort` / `ContinueCollect` 失败策略 |
| 目标模式 | `zhuye-goal` | `EnterGoalMode` 后每轮 `on_turn_end` 自校验 + 续作 |

子代理的 `call_<role>` 支持两种派发模式:`mode="sync"`(默认)父回合阻塞
等子代理结束并直接拿到结果;`mode="async"` 立即返回占位回执,子代理在后台
继续跑 —— 父 agent 期间可以推进别的事,等「没有别的任务」时回合**挂起**
等待子代理;子代理结束后其结果被注入回本轮上下文(与工具回执走同一套
上下文预算,并写入会话记录供后续回合查看),主 agent 在**同一个回合内**
被激活续跑。异步子代理不跨越派发它的回合:打断父回合会一并取消在途的
异步子代理,与同步模式一致。

未启用 worktree 隔离时,子代理使用父会话当前工作区。CLI 和异步 Rust Builder
启用 coordinator 后均通过 Git worktree 隔离 worker。找不到 Git 根目录或无法创建
worktree 时,派发返回具体错误。异步 Builder 的插件子代理继承父会话的工具记录策略,
开启 rollout 时在同一根目录各自落盘。

side-channel 让用户发起的并发 agent 与主轮次并行互不干扰(由 `zhuye-core`
承接)。

## 上下文管理(默认)

快到上下文上限时先在本地裁剪(逐级 escalation),实在压不下去才调用摘要
模型重写一遍;压缩完再把还活跃的文件读回来。相关原语:

- **压缩 escalation**(`zhuye-compact`)—— 按输入 token 阈值逐级升级策略;
- **跨会话记忆**(`zhuye-memory`)—— `memory` 工具让模型把经验写进跨会话
  记忆,按 scope 隔离;
- **skills 目录**(`zhuye-skills`)—— 可复用的技能包;
- **会话笔记**(`zhuye-notes`)—— 每轮 `pre_loop` 注入,`model_call` 追加进
  消息;
- **BM25 相关性排序**(`zhuye-bm25`)—— 本地检索排序,不依赖模型;
- **提示词库外置**(`zhuye-prompt`)—— 提示词按选择策略外置与匹配,见
  [prompts.md](../specs/prompts.md);除主 agent system prompt 与工具描述外,
  **子代理角色提示词**(`subagent.<role>`,硬编码 explorer 及未写正文的
  自定义角色)在启用模型匹配(`auto` / `manual`)时同样按子代理实际模型解析。

## 个性化:Persona / 用户偏好(默认)

`zhuye-memory` 的 F19 接线:两条互补的「用户声明 → system prompt」通道,
都注入 core prompt(pre_loop 组装,插在 `## Plan Mode` / `## Agent Memory`
之前;用户显式声明靠前表达权威顺序):

- **Persona 档案**(用户写给 agent 的显式声明):`<workspace>/.zhuye/persona.toml`
  或 `$ZHUYE_HOME/persona.toml`(工作区优先,局部覆盖全局),字段
  `name` / `voice` / `principles` / `soul`,渲染为 `## Persona` 段;
- **用户偏好**(agent 从使用中学到的,带审批门):模型经 `preference` 工具
  记录到 `$ZHUYE_HOME/preferences.json` 的偏好默认 `pending`,**不注入**
  —— 防止一次偶然行为被当成长期偏好;用户 `zhuye preference accept <key>`
  确认后转 `active`,**下一 turn 起**渲染为 `## 用户偏好(从使用中学习,
  已确认)` 段。`reject` 之后该 key 不再学习;偏好值变化自动退回 pending
  (旧确认不再适用)。accept / reject / forget 只有 CLI 能做,模型不能
  自我确认审批门。

开关 `[active].persona`(默认开;显式 `false` 关闭):两个文件都不存在 /
偏好库为空时零变化。注入文本参与 prompt snapshot 的新鲜度校验 —— 会话
内写入的记忆 / CLI accept 后的偏好不会被首次调用的冻结字节顶掉,内容
变化时下一轮按新值重渲染一次再定格。AGENTS.md(项目规范,`AgentsMdHook`
首轮注入 user 消息)与记忆注入是另外两条独立通道,互不替代。

## Prompt cache 保温(需配置)

空闲期 / 回合内以一条廉价重放请求(`max_tokens=1`)刷新 provider prompt
cache 的 TTL,让交互间隙(读输出、跑验证)之后的第一条真实消息命中缓存。
决策是纯函数(`zhuye-llm::cache_warming`,与 pi 同构):期望节省
`= 延续概率 × miss成本 − 保温成本 ≥ 阈值` 才发,ZhuYe 用**真实命中回执**
(`cached_tokens` 观测)做门控与成本精化。默认关闭 —— 保温是引擎自发
花钱的行为,`[cache_warming] enabled = true` 显式开启。调度在
`zhuye-core::cache_warming`:同凭据重放、代际失效(rewind / compact /
model / effort / tools / prompt 切换任一变更即弃)、零污染不变式(不写
rollout、不进 session_usage、不发 TokenCount、不喂 CacheBreakDetector)。
状态经 `cache_warming` 事件可见,`warm_cached_tokens` 可与后续
`token_count.cached_tokens` 对照验证收益。详见
[configuration.md](../guides/configuration.md) 的 `[cache_warming]` 段。

## 可靠性与可观测性增强(v1.x)

- **流锚点恢复** —— 可重试流错误(断流 / 网络 / 5xx)已有可见增量时,
  从安全锚点重开而非整段重来;丢弃的尾部以 `StreamRecoveryDiscarded`
  留痕(resume 不回放),恢复过程经 `stream_recovery_*` 四事件可观察;
- **压缩 rapid-refill 熔断与核心稳健性** —— 只有校准水位降到触发阈值以下才登记锚点。「压缩 → 立即填满」连续 3 次即收口(`compact_rapid_refill`)；配合 `SessionLedger`（统一水合历史）、`PromptPrefixCache`（前缀缓存与原子失效）、`PoisonDetector`（病态循环探测）、工具端 `arg_repair` / `LoopGuard` / `web_guard`、以及 `zhuye-llm` 的 `TaskBudget` / `output_budget` / `schema_fold` 保障复杂会话稳定性；
- **Office 文档提取**(`zhuye-tools::execution::office`) —— 提供 `DocumentKind` / `ExtractionPlan` 解析办公文档结构;
- **空结果防护** —— provider 自证零产出的正常结束判为可疑
  (`suspicious_empty_model_result`),details 持久化原始归因;
- **工具结果预算** —— 宿主接收原始输出,模型上下文超限时按配置截断或在工作区落盘供读回;
- **stop_turn 级联** —— 工具可请求结算后收口当前 turn;
- **输入守恒** —— 每个进入引擎的 turn 终态显式落盘
  (`InputDisposition`),崩溃窗口在 resume 时显式告知,**永不自动重放**;
- **TTFT 拆解** —— telemetry 记录 prepare / first_byte 毫秒;
- **models.dev 目录后台刷新**(默认启用 `model-routing` 插件)—— 通过进程内 `RuntimePlugin` 按 24h TTL 后台刷新
  (mock / `ZHUYE_MODELS_DEV_REFRESH=0` / 禁用 `model-routing` 插件时跳过);
- **自动切换模型插件(`model-routing`,默认启用)** —— 封装启发式分级与迟滞防抖(`TierRouter`)、`effort` 映射、`fallbacks` 跨模型降级、策略调度(`sticky` / `rotate` / `usage` / `expiry_first`)、轻量意图路由(`intent_routing`)、`[model_discovery].tos_avoid` 避险过滤、自适应熔断(`ProviderCircuitRegistry`)与 `QuotaTracker` 配额冷却,支持 `[plugins.config.model-routing]` 配置并兼容存量 `[routing.main]`,可在 `[plugins].disabled_plugins` 热禁用以回归纯核心单模型直连;
- **智能切换(`smart-switch`,门控默认启用)** —— 对声明了 `check_via` 的凭据按 5 分钟周期主动轮询余额/套餐 API,提前冷却耗尽凭据并在充值后自动解除;
- **默认进程内扩展 `RuntimePlugin` 套件（`zhuye_session::default_runtime_plugins`）** —— 共 16 个默认启用插件：除 `model-routing`、`background-watch`（`background_wait`/`background_kill`、防轮询钩子与空闲完成自动唤醒）与新抽出的 `plan-mode`（`EnterPlanMode`/`ExitPlanMode`/`PlanWrite` + `PlanModeGate` + `PlanCoordinator` + `PlanModeOpHandler`）、`goal-mode`（`goal` + `GoalController` 自验证续作 + `GoalModeOpHandler`）、`smart-prompt`（`SmartPromptOpHandler` + 工具/模型级提示词层覆写与缓存失效钩子）外，还装配 `privacy-masking`（双向可逆脱敏 + `privacy_status`）、`deliverables`（`TurnSettled` → `WorkspaceChanges` + `present`）、`btw`（旁白只读侧通道）、`arena`（多模型并行盲测对比）、`spill-locator`（`fetch_artifact` 线程作用域按字节分页读）、`memory-curator`（并发租约巩固）、`skill-curator`（`.zhuye/skills-candidates/` 隔离审批晋升）、`turn-meter`（动态提醒槽计量）、`harness-profile`（`balanced`/`minimal`/`strict` 档位）、`code-mode`（`code_execute`/`code_store` 有界脚本编排）、`workflow-dag`（条件分支/并行 DAG 执行）；支持 `PromptSectionContributor`、`LlmTrafficTransform`、`PluginUiHints`、`InteractionSource`、`GoalSnapshotSource` 与协议 `OpHandler`。
  可通过 `[plugins].profile = "pure"` 或 `--plugin-profile pure` 一键退回纯基座内核。

## 安全闸门(默认)

三层闸门叠加,默认全部生效:

- **权限模式**(`zhuye-permissions`)—— 决定哪些操作要问、哪些直接放行、
  哪些直接禁止;`bash` 默认 Prompt 权限,`web_search` 默认 Auto;审批支持 `ApproveEdited` 参数修改再授权与 `RejectForSession`;
- **hooks**(`zhuye-hooks`)—— 16 类事件、12 类具体动作 + `Combined` 决策(共 13 变体),能在工具执行前后、回合收敛结算(`TurnSettled`)以及模型调用前/池耗尽/调用后改参数、切模型、冷却凭据、附带协议事件(`EmitEvent`)、隐藏工具(`FilterTools`)、改写工具输出(`RewriteToolOutput`)、调度续跑(`ScheduleNextTurn`)、拦调用、插话、否决 turn 完成;
- **OS 沙箱**(`zhuye-sandbox`)—— macOS 用 Seatbelt、Linux 用 Landlock
  限写和 seccomp 限网;支持 `[sandbox].network_allowlist` 出站域名白名单、`strict_network` 严格网络门控、`[sandbox].protect_git` 保护 `.git` 与 `UntrustedGate` 不可信来源门禁;Linux 沙箱启用时,限制无法安装即失败关闭。
  macOS 断网仍放行本机与 Unix socket;Linux 默认阻止创建和连接套接字。

另有 **prompt injection guard**(F01 起默认开启)与**单向/双向脱敏**
(`zhuye-sanitize` + 默认挂载的 `privacy-masking` 插件,见 [sanitize.md](../specs/sanitize.md)),对工具输出、落盘 rollout 与离机 LLM 请求/流式响应做密钥与 PII 防护（命中高危明文泄漏时 fail-closed 拦截）。**审计**(`zhuye-audit`)与**密钥加密存储**(`zhuye-secrets`,AES-256-GCM
+ machine key)提供不可绕过的审计记录与密钥落盘保护。注意:审计可按
`[telemetry].activity` 配置关闭,不是无条件每轮必落。字段级说明见
[tools-and-hooks.md](../specs/tools-and-hooks.md)。

## 集成(需配置)

- **MCP 客户端**(`zhuye-mcp`)—— stdio / streamable-http 两种传输;
  http 传输支持客户端侧 OAuth(`[mcp_servers.<name>.oauth]`:静态 token /
  `token_env` / 客户端凭据 / `refresh_token` / `authorization_code` PKCE S256 + `LoopbackAuthServer` 回环回调与 `zhuye-secrets` 加密持久化和自动续期,token 端点缺省时按 RFC 9728 / RFC 8414 自动发现),服务端要求授权而无可用凭据时明确上报 `McpError::AuthRequired`;
  服务端增删工具( `notifications/tools/list_changed`)时工具注册表同步刷新;
- **LSP**(`zhuye-lsp`)—— 语言服务器集成;激活由 `[lsp_servers]` 配置驱动
  (语义不变),另有 `lsp` 门控插件承载**粗粒度开关**(显式禁用即整体
  关闭,见 [plugins/lsp/](../../plugins/lsp/));
- **受控浏览器接口**(`zhuye-browser`)—— 提供 `BrowserBackend` trait、`DevToolsActivePort` 跨仓发现契约与外部 MCP 代理 shim,配合桌面端 CEF 扩展或自研后端使用([plugins/browser/](../../plugins/browser/));
- **代码索引检索**(`zhuye-code-search`)—— 兼容 `coidx` 的 Remote HTTP / Local stdio 代码索引检索插件([plugins/code-search/](../../plugins/code-search/));
- **本地 Markdown 知识库**(`zhuye-kms`)—— 多 wiki 分页、grep 检索与 dream 洞见固化,随 6 平台预编译独立插件分发([plugins/kms/](../../plugins/kms/));
- **computer-use**(`zhuye-computer-use`)—— 截屏 / 键鼠,`real` feature
  门控(默认 mock,真实操作需显式启用 feature);
- **git 能力族**(`zhuye-git` / `zhuye-git-tools`)—— checkpoint / rewind(打
  tag 的快照,回退之后依然可达)+ 分支 / PR 探测;
- **端侧 GGUF 记忆沉淀**(`zhuye-memory-distill`)—— `local-llm` feature 门控 `llama-cpp-2`,以独立插件 `plugins/memory-distill` 分发(不随主二进制发版),负责 `TurnSettled` 后台事实沉淀、写时检索关键词富化与 BM25+小模型两阶段语义整理;
- **WASM 组件插件宿主**(`zhuye-wasm`)—— Wasmtime 组件模型,多语言插件运行
  时;30s deadline,无 fs / 网络 / env 继承;
- **校验双 hook**(`verification` / `test_runner`)—— 默认关;启用走双路径
  (等价):config `[hooks] enabled` 显式列出,或安装启用 `verify-hooks`
  门控插件(见 [plugins/verify-hooks/](../../plugins/verify-hooks/))。

## 持久化与恢复(默认)

全过程写成 JSONL rollout(`~/.zhuye/sessions/YYYY/MM/DD/<thread>.jsonl`),支
持按 ID、最近会话或序号恢复:`--resume <uuid>` / `-c`(续最近一次)/ `-r N`
(按序号,1-indexed newest first),三者互斥。可回看、接着跑、分叉出新分
支、跨会话搜索,还能导出成带用量统计的 Markdown。

## 常驻 shell 会话池(需配置)

`zhuye-shell` 维护一组常驻 shell 会话,避免每条 `bash` 调用都新建进程,适
合频繁短命令的场景。

## cron / autopilot(需配置)

`zhuye-stream` 提供真实定时调度(cron,5 字段表达式解析)与 autopilot(自动
推进);任务跨重启持久化。仅在 serve 上配置 cron 表达式 / autopilot 策略后
生效。

## Plan Mode(默认)

进入 Plan mode 与 Prompt mode 后,`write` / `edit` 会从发给模型的工具 schema 中移除,Plan 模式下 LLM 只能使用路径受限的 `PlanWrite`;审批经 `PlanCoordinator` 与会话级扇出协同。设计见 [plan-mode.md](plan-mode.md)。

## 边界与限制

### 平台与架构支持对比

| 操作系统 | CPU 架构 | 预编译 CLI / SDK | 预编译二进制插件 | OS 级进程沙箱现状 |
|---|---|---|---|---|
| **macOS** | `arm64`（Apple Silicon）/ `x86_64`（Intel） | 全支持（`.dmg` + Wheel + npm 子包） | 全部 5 个（`memory-distill` `arm64` 含 Metal、`x86_64` 为 CPU 版） | **Seatbelt** 完整支持（含可写根内敏感子路径只读 deny） |
| **Linux** | `x86_64` / `aarch64`（`arm64`） | 全支持（`.tar.gz` + Wheel + npm 子包；`x86_64` CLI/SDK 为 glibc ≥ 2.35，`aarch64` 与 `computer-use` 为 glibc ≥ 2.39） | 全部 5 个 | **Landlock ABI v3 + seccomp**（支持 `x86_64` / `aarch64`；敏感读与嵌套只读见下方说明） |
| **Windows** | `x86_64` / `arm64` | 全支持（`.zip` + `win_amd64` / `win_arm64` Wheel + npm 子包） | `kms` / `shell` / `git-tools` / `computer-use` 均支持；`memory-distill` 当前仅含 `x86_64`（`arm64` 处于第二阶段验证） | 原生执行；**OS 文件/网络沙箱暂未接入 `bash`**（见下方说明） |
| **其它（如 Linux `musl`）** | 视工具链而定 | 从源码编译（Rust 1.89+），SDK 通过 `ZHUYE_BIN` / `PATH` 回退 | 从源码按目标构建 | 依赖宿主内核能力 |

### 已知边界

- 这个仓库的二进制没有 TUI 子命令。独立终端与桌面端交互产品见
  [ZhuYe-CLI](https://github.com/Asketisch/ZhuYe-CLI) 与
  [ZhuYe-Desktop](https://github.com/Asketisch/ZhuYe-Desktop)。
- Linux 的 Landlock 当前不限制敏感读取；**可写根内的嵌套敏感路径也无法
  强制只读** —— Landlock 的规则按位合并,父级可写根授予的写权会传播到
  其下的嵌套路径,内核没有按路径撤销(deny)规则的能力(已在 Linux
  容器实测:`allowed_access = 0` 的规则被内核以 `ENOMSG` 拒绝,嵌套规则
  与父规则按位或)。因此这类路径在 Linux 上以「报告 + 按需失败关闭」
  处理:bash 输出的 `metadata.path_protection` 逐条列出已强制与无法
  强制的路径;宿主要求某路径必须只读时(`OsSandbox::with_protected_paths`
  + `strict_paths`,或 `ZHUYE_SANDBOX_STRICT_PATHS=1`),Linux 会因无法
  强制而拒绝执行,而不是假装保护已生效。macOS Seatbelt 支持 deny 规则,
  可写根内的 `.git` / `.agents` / `.aws` 真正只读。
- 默认 seccomp 禁止创建和连接套接字,但允许供子进程内部通信的
  `socketpair`。断网过滤当前支持 x86_64 / aarch64,并要求 Landlock ABI v3；
  不支持或无法安装时拒绝执行。
- **Windows 属未验证平台**:Job Object(进程树 kill-on-close)+ AppContainer
  后端已实现,但尚未接入 bash 的 spawn 路径 —— Windows 上命令当前**不受**
  文件 / 网络约束,且这些行为**未在真机验证**。`status_line()` 与工具
  metadata 如实报告这一点;需要强隔离的平台请用 macOS / Linux。
- 同一个会话里同时在途的子代理最多 16 个,子任务结束就释放名额。
- 协议 v0 已冻结:新增 `Op` / `EventMsg` 变体属 non-breaking,但**不可改动
  既有变体**;客户端必须容忍未知 `"type"`(详见
  [sdks/PROTOCOL.md](../../sdks/PROTOCOL.md))。
