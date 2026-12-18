# 配置与环境变量

<p align="center">  <b>中文</b> · <a href="configuration.en.md">English</a>  </p>

> 配置文件、热重载与环境变量。完整配置项的字段定义见
> [`config`](../../crates/resources/config/src/schema/mod.rs)。

## 配置文件

配置在 `~/.zhuye/config.toml`，`ZHUYE_HOME` 可以把整个目录挪走：

```toml
[active]
group = "openai"                   # 活跃模型组 id(= 模型组数组里的 id)

[[model_group]]                    # 模型组数组 —— 唯一的模型接入单元
id = "openai"                       # 组 id = 模型 spec 前缀(<id>/<model>),
                                   # 也是凭证池名。必填、唯一、不含 '/';
                                   # 不得与保留名 mock 冲突 —— 违例时跳过
                                   # 该组并 warn,不阻断其余配置
label = "OpenAI"                    # 展示名(缺省用 id)
endpoint = "openai"                 # 线格式:openai | anthropic | ollama | google | cursor
api_key = ""                        # 免 key 的端点可以留空
base_url = "https://api.kilo.ai/api/gateway"
model = "free"                      # 免费模型：运行时从清单里挑一个
temperature = 0.3
max_tokens = 4096
timeout_secs = 300                  # HTTP 超时:建连 + **读空闲**双层
                                    # (读到数据即重置),默认 300。注意不是
                                    # 整请求总时长 —— 合法长流不会因总时长
                                    # 被腰斩;只有连接无字节超过该值才断

[routing]
max_attempts = 10                   # 单次模型调用的总尝试上限(默认 10,
                                    # 即初始 1 次 + 最多 9 次自动重试)。
                                    # 网络 / SSE 中断 / 5xx / 429 等瞬时
                                    # 错误在引擎内自动重试,烧满才报错
strategy = "sticky"                 # 多凭据调度策略: sticky | rotate | usage | expiry_first
intent_routing = false              # true = 基于首轮输入轻量意图分级选模

[model]
context_window = 128000             # 模型上下文最大长度(token);自适应输出
                                    # 预算与压缩阈值都会跟着走。私端/新模型
                                    # 也可用 [context_windows] 表按模型配:
                                    # [context_windows]
                                    # "MiniMax-M3" = 1000000
reasoning_effort = "high"           # 思考强度:low|medium|high|max|ultra。
                                    # 实际上 wire 前会按模型族钳制 ——
                                    # qwen 系最高 high、deepseek 到 max、
                                    # OpenAI(gpt-5/o 系)到 ultra
```

`endpoint = "anthropic"` 的组同样支持免 key 本地网关（`api_key = ""` + 显式
`base_url`，如 LM Studio）；`endpoint = "google"` 的组走 Google AI
（Gemini）线格式（`streamGenerateContent`），官方端点用 `x-goog-api-key`
认证，第三方 Gemini 兼容网关（显式 `base_url`）用 Bearer；
`endpoint = "ollama"` 的组还支持 `keep_alive_secs` / `num_ctx` /
`num_gpu` 三个本地推理专属字段，默认 `timeout_secs = 120`（高于标准 HTTP
组的 60 秒）。`endpoint = "cursor"` 的组走原生 `CursorClient`。

多账号与 OAuth 登录可使用 `[[model_group.credentials]]` 数组（凭据非空时优先使用该数组）：支持可选 `label`、`weight`、`api_key = "secret://<key>"`（从 `secrets` 加密密库解析）、`auth_mode`（`oauth_openai` / `oauth_copilot` / `oauth_minimax` / `oauth_mimo` / `oauth_cursor` / `api_key_secret`）及自定义 `extra_headers`（如智谱团队版 `Bigmodel-Organization` / `Bigmodel-Project`）。可用 `[active].credential = "<label>"` 钉住主条目（仅 cooldown 时 failover；组级隐式 `api_key` 的 label 固定为 `"default"`）。

## Persona / 用户偏好([active].persona)

`[active].persona`(默认开;显式 `false` 关闭)控制个性化注入:

```toml
[active]
persona = true                   # false = 不读 persona.toml / preferences.json
```

**Persona 档案**(用户写给 agent 的显式声明)放
`<workspace>/.zhuye/persona.toml` 或 `~/.zhuye/persona.toml`(工作区优先,
局部覆盖全局),TOML 直落档案结构:

```toml
name = "烛夜"
voice = "简洁直接"
principles = ["不编造事实"]
soul = "自由格式的补充正文"
```

注入为 system prompt 的 `## Persona` 段(在 `## Plan Mode` /
`## Agent Memory` 之前)。

**用户偏好**是模型经内置 `preference` 工具从会话中学到的,存
`$ZHUYE_HOME/preferences.json`(`{"prefs": {"<key>": {value, observations,
status, evidence}}}`)。学到的偏好默认 `pending`、**不注入**;用户
`zhuye preference accept <key>` 确认后转 `active`,下一 turn 起注入
`## 用户偏好(从使用中学习,已确认)` 段;`reject` 之后该 key 不再学习;
`forget` 删除。偏好值变化会自动退回 pending(旧确认不再适用)。注入侧
每 turn 从盘上重读(跨进程 CLI 改动即时可见),并参与 prompt snapshot
的新鲜度校验 —— 会话内写入的记忆 / accept 后的偏好不会被首次调用的
冻结字节顶掉。

## Prompt cache 保温([cache_warming])

空闲期 / 回合内以廉价重放刷新 provider prompt cache 的 TTL(默认关闭,
保温是引擎自发花钱的行为,必须显式开启)。全部字段可选,缺省回落引擎
默认:

```toml
[cache_warming]
enabled = true                   # 默认 false
min_expected_savings_usd = 0.05  # 期望节省低于此值(USD)不保温
idle_probability = 0.15          # 空闲期延续概率(回合内恒为 1.0)
ttl_secs = 300                   # 缓存 TTL 覆盖;缺省取请求各断点 TTL 的
                                 # 最小值(默认配置 = 1h,ZHUYE_CACHE_TTL 可调)
min_context_tokens = 1024        # 低于此规模不保温
refresh_margin_secs = 10         # 在 TTL-边际 处触发(约 90% TTL)
max_idle_window_secs = 1800      # 空闲保温最长窗口(30 分钟)
max_turn_window_secs = 3600      # 回合内保温最长窗口(60 分钟)
# force = true                   # 测试逃生门:跳过定价/命中观测门控
                                 # (配合 mock provider;生产勿开)
```

语义要点:决策消费上次请求的**真实命中回执**(provider 没有缓存行为时
自动跳过);状态经 `cache_warming` 事件可见(`warm_cached_tokens` 可与
后续 `token_count.cached_tokens` 对照验证收益);保温花费计入配额窗口与
telemetry(synthetic 标记),但不进会话 token 预算、不写 rollout。Anthropic
显式 thinking(`budget_tokens`)的请求不可保温重放(API 要求
`max_tokens > budget_tokens`)。热重载支持:改本段即生效(关闭即取消
在飞保温)。

## 工具结果预算([tool_results])

宿主事件保留工具的原始结果；`ToolExecutionQueue` 通过 `ResultBudget`（`config` 默认值：`max_inline_bytes = 100_000`、`preview_chars = 2_000`、`persist = true`、`emit_locator = true`）调用 `apply_with_locator` 溢出落盘到 `$ZHUYE_HOME/artifacts/<call_id>.txt`，在 `emit_locator = true` 时登记按线程隔离的 `SpillLocator` 句柄供 `fetch_artifact` 分段读取。在模型边界（`tool_exec` / `check_stop`）处，`limit_model_content` 另将送入模型上下文与会话记录的文本统一控制在 `min(max_inline_bytes, 12 KiB)` 以内，超限写往工作区 `.zhuye/spill/` 并交由 `read` 按字节分页读回（该模型边界路径不使用 `emit_locator`）。`persist = false` 时不保存全文，改为保留首尾并截断中间。

```toml
[tool_results]
max_inline_bytes = 8000
preview_chars = 2000
persist = true
emit_locator = true              # 作用在 ToolExecutionQueue 溢出路径的 SpillLocator 句柄开关
```

## 工具执行记录([tool_journal])

默认尽力将工具执行开始与终态写入会话记录。显式设置 `strict = true`
时,未声明只读的工具必须先成功写入开始记录才能执行;无支持的 recorder 或
写入失败时拒绝执行。记录仅保证成功写入后刷出进程缓冲区,不保证断电持久性。
恢复时未结清的执行以 `tool_execution_uncertain` 事件告知宿主,不会自动重试。
侧通道按设计不写会话记录,因此严格模式下侧通道的非只读工具会被拒绝。

```toml
[tool_journal]
strict = true
```

## 沙箱与网络控制([sandbox])

系统级进程沙箱（macOS Seatbelt / Linux Landlock）及进程内网络工具共享该配置段：

```toml
[sandbox]
# os_level = true                 # 未显式设置时遵循宿主/CLI 基线; false = 显式关闭
writable_dirs = []                # 除工作区外的额外可写目录白名单
allow_network = false             # 默认禁止子进程与网络工具访问外网
network_allowlist = []            # allow_network = true 且非空时强制限域出站域名（如 ["docs.rs", "*.github.com"]）
strict_network = false            # true = 当内核级子进程沙箱无法独立校验域名白名单时 fail-closed 拦截 bash
# protect_git = true              # None = FullAccess 时放开已有 .git 写权限; Some(true) 始终只读保护
```

## 模型清单发现([model_discovery])

控制 `model = "free"` 的动态模型挑选与合规避险规则：

```toml
[model_discovery]
enabled = true
timeout_secs = 20
prefer = "code"                   # id 子串偏好（非硬过滤）
always_free = ["union-alpha", "big-pickle", "space-bunny-free"]
free_id_patterns = ["-free", ":free", "/free"]
tos_avoid = false                 # true = 过滤条款声明可能将输入用于训练/审计的免费池
```

## MCP 服务器与 PKCE OAuth([mcp_servers.<name>])

HTTP / SSE 远程 MCP server 除静态头外，还支持客户端 OAuth 自动发现与浏览器 PKCE 登录：

```toml
[mcp_servers.my-http]
type = "http"
url = "https://mcp.example.com/mcp"

[mcp_servers.my-http.oauth]
# token = "..."                   # 静态 bearer token（优先级最高）
# token_env = "MY_MCP_TOKEN"      # 从环境变量读取 bearer token
grant_type = "authorization_code" # 可选: client_credentials（默认）| refresh_token | authorization_code
client_id = "<client-id>"
scope = "mcp:tools"
# authorization_url / token_url 缺省时按 RFC 9728（受保护资源元数据）与 RFC 8414（授权服务器元数据）自动发现
```

`authorization_code` 流程内置 PKCE S256、`LoopbackAuthServer`（临时监听 `127.0.0.1:0`）及 `secrets` 加密缓存与自动续期回写；浏览器打开与系统弹窗由宿主发起。

## 回合调度([turn_scheduling])

默认同一会话的用户回合并发执行,各回合读取启动时的历史,并可能共享工作区。
设置 `serial = true` 后,用户输入按到达顺序排队,上一回合退出后才构造下一轮
历史;审批与问答响应仍立即处理。中断或关闭会为排队输入发送 `turn_aborted`。
配置在创建会话时生效;关闭该选项或移除配置可恢复默认并发行为。

```toml
[turn_scheduling]
serial = true
```

## 任务树预算([task_budget])

缺省不启用。每个根回合创建独立账本,子代理共享该账本;主模型、重试、摘要
和缓存保温都先预留估算用量,有用量回执时按实际值结算。`final_answer_tokens`
为最终答复保留额度,不足以容纳输入时仍可能无法收口。`deadline_seconds` 从
根任务开始计算,到期取消回合;`subagent_dispatches` 限制整个任务树的成功派发数。
无回执的请求在释放在途预留后单独按估算值保守记账。估算可能低于真实用量,
所以单次调用可能超出上限;该设置不是精确计费硬上限。金额仅作统计,没有金额硬限制。
回合结束前的 `task_budget_snapshot` 报告共享账本的时点快照,同一 `task_id`
的多个快照不能相加。

```toml
[task_budget]
total_tokens = 100000
deadline_seconds = 1800
subagent_dispatches = 8
final_answer_tokens = 8000
```

## 来源与动态上下文

工具结果会标注工作区、外部内容、子代理或工具输出来源,来源键使用摘要而不
暴露路径或地址。默认 `observe` 追踪污染状态,不改变既有提示注入守卫的裁决;
`enforce` 可将已污染来源的后续可疑结果升级拦截,`off` 关闭来源追踪。
显式设置未知模式会导致配置校验失败,CLI 和 Rust Builder 会拒绝启动会话。
Rust 宿主可通过门面导出的 `ProvenanceMode` 设置 `AgentConfig.provenance_mode`。
来源标识不替代权限、审批或沙箱。

`[dynamic_context].enabled = true` 会把记忆和待办移出稳定 system 前缀,
作为版本化的尾部状态注入;仅在内容变化或压缩移除该状态后再次注入。
恢复时从状态或工具记录重建待办。此选项默认关闭,需真实任务评测验证缓存
收益及状态新鲜度后再考虑更改默认值。

```toml
[provenance]
mode = "observe"

[dynamic_context]
enabled = false
```

## Plugin v2 插件配置([plugins.config.<name>])

所有插件(包括内置进程内 `RuntimePlugin` 与外部目录 / WASM `@0.2.0` 插件)
统一在 `[plugins.config.<plugin_name>]` 配置参数,由宿主结合 manifest
`[user_config]` 默认值与校验规则注入;禁用任何默认开插件写入 `[plugins].disabled_plugins`:

```toml
[plugins]
profile = "standard"  # "standard"(默认,开启全量默认/门控套件) | "pure"(仅核心基座+基础工具+skill+mcp+hook)
disabled_plugins = [] # 例如 ["plan-mode", "goal-mode", "smart-prompt", "model-routing"] 按需禁用任一默认插件

[plugins.config.model-routing]
auto_tier = true
hysteresis = 2
fallbacks = ["anthropic/claude-sonnet-4"]
quota_tracking = true
models_dev_refresh = true

[plugins.config.model-routing.tiers]
cheap = "openai/gpt-4o-mini"
standard = "openai/gpt-5"
flagship = "anthropic/claude-opus-4"
```

存量 `[routing.main]` (`fallbacks` / `complexity`) 会自动桥接为 `model-routing`
基底,显式 `[plugins.config.model-routing]` 字段优先覆盖。其余默认进程内
`RuntimePlugin` 同样支持 `[plugins.config.<name>]`（均可写入
`[plugins].disabled_plugins` 整体停用）：

```toml
[plugins.config.privacy-masking]
enabled = true
mask_secrets = true
mask_pii = true
ignore_loopback_ip = true         # 保留 127.0.0.1 / 0.0.0.0 本地端点不脱敏
block_unmasked_leak = true        # 出站二次复检命中未屏蔽密钥时 fail-closed 阻断请求
allowlist = []
safe_markers = []                 # 自定义 [sanitize].marker 列表，避免被二次掩码

[plugins.config.deliverables]
include_diff_preview = true
max_files = 64
max_preview_bytes = 2048

[plugins.config.turn-meter]
warn_ratio = 0.80
show_always = true

[plugins.config.harness-profile]
profile = "balanced"              # balanced（默认）| minimal（极简提示词）| strict（高影响工具强制审批）

[plugins.config.background-watch]
auto_wake_on_finish = true
include_failed = true
default_wait_timeout_ms = 120000
kill_tool_enabled = true

[plugins.config.arena]
default_models = []               # /arena 与 arena_compare 未显式传 models 时的默认候选模型列表

[plugins.config.skill-curator]
candidates_dir = ""               # 留空默认使用 default_skill_candidates_dir（skills-candidates/）

# 外部插件（经 `zhuye plugin install-release <name>` 从 Asketisch/ZhuYe-Plugins 或本地目录安装后生效）：
# [plugins.config.memory-distill] # model_path, write_mode ("staging"|"auto"), auto_distill_on_turn, enrich_keywords, auto_consolidate_every, min_confidence
# [plugins.config.code-search]    # mode ("auto"|"remote"|"local"), base_url, default_repo, default_branch, index_dir, bin_dir, timeout_secs
```

## 其余顶层配置段

`ZhuyeConfig` 共定义了 39 个顶层 `ConfigSection`（`ConfigSection::ALL`）：

- **运行时与模型**：`[prompts]`（激活提示词方案：`default` / `auto` / 手动指定）、`[model]`（`reasoning_effort` 支持 `"low"` / `"medium"` / `"high"` / `"xhigh"` / `"max"` / `"ultra"`，及 `context_window`）、`[context_windows]`（按模型覆盖窗口）、`[routing]`（`[routing.main.complexity]` 分档路由与 `fallbacks`，自动桥接至 `model-routing`）、`[compact]`、`[token_budget]`。
- **代理、编排与交互**：`[subagent_models]`（子代理独立凭据/模型注册表）、`[[subagents]]`、`[coordinator]`、`[goal]`、`[ask_user_question]`。
- **安全、钩子与集成**：`[hooks]`（`enabled` / `disabled` 及 `search_budget` / `test_runner` / `plan_completion` / `verification` / `langfuse_tracker` / `read_before_edit`）、`[lsp_servers.<name>]`、`[sanitize]`（含 `pii` = `"off"` | `"observe"` | `"enforce"`）、`[prompt_guard]`（`enabled`，默认 `true`）、`[permissions]`、`[web_search]`（含 `api_key`）、`[plugins.marketplaces.*]`。
- **遥测与预留扩展段**：`[telemetry]`、`[analytics]`、`[notifications]`；面向外部宿主/实验能力预留的 schema 段：`[postgres_session]`、`[sse_redis]`、`[bridge]`、`[voice]`、`[dap]`、`[acp]`。

## 从旧配置迁移（v1 → v2）

v1 的固定接入段 `[anthropic]` / `[openai]` / `[ollama]` **仍可读入** ——
加载时自动迁移成等价模型组，写回时只输出新格式：

| 旧配置 | 新配置 |
|---|---|
| `[anthropic]` | 模型组 `id = "anthropic"` / `endpoint = "anthropic"` |
| `[openai]` | 模型组 `id = "openai"` / `endpoint = "openai"` |
| `[ollama]` | 模型组 `id = "ollama"` / `endpoint = "ollama"` |
| `[active].provider` | `[active].group` |
| `[[<段>.credentials]]` | 组内 `[[model_group.credentials]]` |

`api_key` / `base_url` / `model` / `temperature` / `max_tokens` /
`timeout_secs` / `credentials` 原样下沉；`[openai].responses_api` 与
`[ollama].keep_alive_secs` / `num_ctx` / `num_gpu` 落到组级同名字段。

子代理的独立端点段同步改名：`[subagent_providers]` → `[subagent_models]`
（旧段名仍能读入，写回只写新名）。

迁移**幂等**：已是新格式的配置读入后不产生任何变化（不重复追加组，也不
覆盖已有的同名模型组 —— 同名时以模型组现状为准）。旧段数据不会出现在
写回结果里。

## 活跃组的解析顺序

1. env `ZHUYE_PROVIDER`（显式覆盖，兼容面保留）；
2. env `ZHUYE_MODEL` 形如 `mock` / `mock/...`（离线 mock 特判）；
3. TOML `[active].group`；
4. env `ZHUYE_MODEL` 的前缀（是**已知组 id** 时）；
5. 第一个有凭据的组；
6. 都没有 → 未配置模型。

模型名上的前缀只剥「配置里声明过的组 id」与 `mock` —— 用户真实模型名
（如 `spark-2/qwen3.8-27b-nvfp4`）原样保留。

组 id 为 `anthropic` / `openai` / `ollama` / `google` 时保留 env 兜底：
`ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `OLLAMA_HOST` + `OLLAMA_API_KEY` /
`GEMINI_API_KEY`（缺省回落 `GOOGLE_API_KEY`）。
其余组一律不读 env（第三方网关误吞 `OPENAI_API_KEY` 比缺 key 更难诊断）。

热重载、冷却 failover、`model = "free"` 清单发现、
`zhuye models list --provider <组id>` 全部对模型组生效。anthropic 格式的
端点（含网关）在引擎内同样支持模型清单拉取（`GET {base}/v1/models`）。

## 热重载范围

编辑 `config.toml` 会触发 `ConfigWatcher` 重载并下发 `ConfigReloaded { sections_changed }`，但 **39 个 `ConfigSection` 中只有 16 个支持运行时无重启热生效**：

- **已接入热重载（16 段）**：`prompts`、`active`（活跃组变更重建 `ModelRegistry`，其余字段仅实时更新 `max_iterations`）、`model_group`、`compact`、`token_budget`（`session_total_tokens` 与 `per_turn_input_tokens`）、`hooks`、`mcp_servers`、`lsp_servers`、`plugins`、`routing`、`subagent_models`、`coordinator`、`model`、`context_windows`、`model_discovery`、`cache_warming`（另 `ask_user_question.default_timeout_secs` 亦实时更新，题目/选项数量上限随工具注册表需重启生效）。
- **需重启会话生效（其余 23 段）**：包括 `sandbox`、`tool_results`、`tool_journal`、`turn_scheduling`、`task_budget`、`sanitize`、`prompt_guard`、`provenance`、`dynamic_context`、`ask_user_question`（题数/选项上限）、`goal`、`telemetry`、`analytics`、`notifications`、`web_search`、`permissions`、`subagents` 与预留扩展段 — 修改时仅推送事件并记日志，下一会话生效。

## 工具管控(三层)

工具的「关」有三个正交入口,粒度从粗到细(详见
[features.md](../architecture/features.md)「三层工具管控」):

```toml
[plugins]
profile          = "standard"             # "standard"(默认全开) | "pure"(剥离非白名单默认插件)
enabled_plugins  = ["git-tools@inline"]   # 启用权威表(name@marketplace 全名;Pure 下也作白名单)
disabled_plugins = ["web-search@inline"]  # 内置/门控插件显式禁用(优先级高于 enabled_plugins)

[active]
tools             = []                    # 工具白名单:非空时 LLM 可见工具集 ∩
disallowed_tools  = ["web_search"]        # 工具黑名单:LLM 可见工具集排除 ∪
```

| 层 | 入口 | 效果 |
|---|---|---|
| 装配期·预设与注册门控 | `[plugins].profile` / `disabled_plugins` | **插件级**:设 `profile = "pure"` 或把插件加入 `disabled_plugins`(如 `plan-mode` / `goal-mode` / `smart-prompt` / `web-search` / `notebook`),工具与规则挂钩均不注入注册表 —— `tool_search` 搜不到、调用报 tool not found 或 `plugin_disabled`。等价命令:`zhuye plugin disable <id>` |
| 定义期·可见性过滤 | `[active] tools` / `disallowed_tools` | **工具名级**:工具已注册,仅 LLM 不可见(可与 `.zhuye/agents/*.md` frontmatter 组合) |
| 执行期·审批 | 权限规则 / floor | **操作级**:决定能否执行 |

门控插件的启用判定**不热重载**(与插件挂载的热重载不同),变更后重启
会话生效。

## 环境变量

| 变量 | 干什么 |
|------|--------|
| `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` | 凭据兜底（仅 `openai` / `anthropic` 组） |
| `OLLAMA_HOST` / `OLLAMA_API_KEY` | 凭据兜底（仅 `ollama` 组） |
| `GEMINI_API_KEY` / `GOOGLE_API_KEY` | 凭据兜底（仅 `google` 组，前者优先） |
| `ZHUYE_MODEL` | 覆盖模型规格，`=mock` 供离线运行 |
| `ZHUYE_PROVIDER` | 覆盖活跃模型组 id |
| `ZHUYE_HOME` | 数据目录，默认 `~/.zhuye` |
| `ZHUYE_BIN` | SDK 去哪找 `zhuye` 二进制(查找顺序:`options.bin` → `ZHUYE_BIN` → 包内二进制 → PATH,见 [sdk.md](sdk.md)) |
| `ZHUYE_MEMORY_BACKEND` | 记忆后端：默认 `markdown`（MEMORY.md 文件 + BM25 分节检索）；`=sqlite` 启用条目版本库（`memory.db` + FTS5 中文检索，MEMORY.md 退化为可编辑投影；首次打开自动幂等导入既有内容）。 |
| `ZHUYE_MODELS_DEV_REFRESH` | models.dev 社区目录后台刷新开关:默认开启(exec/serve 启动时后台按 24h TTL 刷新,detached 不阻塞);`=0` 关闭。mock 模型恒跳过(离线零网络) |
| `ZHUYE_SANDBOX_OS_LEVEL` / `ZHUYE_SANDBOX_STRICT` / `ZHUYE_SANDBOX_STRICT_PATHS` / `ZHUYE_SANDBOX_WRITABLE` | OS 沙箱级别(`0` 关闭)、严格网络模式、受保护路径 fail-closed、额外可写目录 |
| `ZHUYE_COORDINATOR_MODE` / `ZHUYE_COORDINATOR_MAX_WORKERS` | coordinator 模式开关与 worker 并发上限 |
| `ZHUYE_TOKEN_BUDGET` / `ZHUYE_MAX_ITERATIONS` / `ZHUYE_AUTO_COMPACT_INPUT_TOKENS` | 会话 token 预算、最大迭代次数、自动压缩输入阈值 |
| `ZHUYE_APPROVALS` / `ZHUYE_PROMPT_GUARD` | 全局审批开关与提示注入守卫覆盖开关(`1` / `0`) |
| `ZHUYE_MEMORY_CONSOLIDATION` / `ZHUYE_MEMORY_CONSOLIDATE_SECS` | 定期记忆巩固开关与间隔秒数 |
| `ZHUYE_CRON_TICK_SECS` / `ZHUYE_AUTOPILOT_TICK_SECS` | cron 调度与 autopilot 轮询周期 |
| `ZHUYE_MAIN_MODEL` / `ZHUYE_COMPACT_MODEL` / `ZHUYE_SUBAGENT_MODEL` | 分角色模型 spec 覆盖 |
| `ZHUYE_CACHE_TTL` / `ZHUYE_MOCK_SCRIPT` | prompt cache TTL 覆盖;离线 JSONL mock 脚本路径 |
| `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS` / `ZHUYE_MCP_ELICITATION_TTL_SECS` / `ZHUYE_HUMAN_INPUT_DIR` | 远程工具回执超时(默认 120s)、MCP elicitation 超时(默认 300s)、人机输入回退目录 |
| `ZHUYE_ROLLOUT_BASE` / `ZHUYE_QUOTA_STATE` / `ZHUYE_GITHUB_TOKEN` | rollout 根目录、配额状态文件、marketplace/发现 GitHub token |
| `ZHUYE_BROWSER_EXECUTABLE` / `ZHUYE_BROWSER_MCP_BIN` | 浏览器可执行文件与外部 browser MCP 服务路径 |
| `ZHUYE_COIDX_BIN_DIR` / `ZHUYE_COIDX_INDEX_DIR` / `ZHUYE_COIDX_URL` | `code-search` 插件二进制目录、本地索引目录、远程 coidx 服务地址 |
| `ZHUYE_MEMORY_DISTILL_MODEL_PATH` / `ZHUYE_MEMORY_DISTILL_WRITE_MODE` / `ZHUYE_MEMORY_DISTILL_AUTO_ON_TURN` / `ZHUYE_MEMORY_DISTILL_AGENT_TYPE` | `memory-distill` 插件 GGUF 路径、写入模式、TurnSettled 自动沉淀与归属 Agent 类型 |
| `BRAVE_API_KEY` | Brave Search API key(`web_search`;`[web_search].api_key` 亦映射至此) |
| `EDITOR` | `zhuye config edit` 调用的编辑器(回退 `vi`) |
| `RUST_LOG` | 日志过滤，默认 `warn,zhuye=info` |

其余环境变量散落在各 crate 里，源码里搜 `ZHUYE_` 前缀即可。
