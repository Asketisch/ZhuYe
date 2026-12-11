# 提示词库(v1.6):外置 + 按模型匹配

<p align="center">  <b>中文</b> · <a href="prompts.en.md">English</a>  </p>

烛夜的所有 LLM 提示词从 v1.6 起外置为 Markdown,并按**当前模型**
动态匹配 —— 同一个 agent 换用不同 LLM(如 claude / gpt / gemini /
deepseek)时,可以加载各自调优过的提示词版本,让每个模型发挥最大能力。

## 目录约定

```text
~/.zhuye/prompts/          # 用户全局层(所有 workspace 生效)
<workspace>/.zhuye/prompts/  # workspace 层(同名文件覆盖全局层)
├── default.md               # 兜底层:未命中任何模型文件时的文案
├── claude.md                # 厂商层:spec 前缀为 claude/ 时叠加
├── gpt.md
├── gemini.md
├── deepseek.md
├── kimi.md                  # 以下为 v1.6.1 整合的厂商层
├── qwen.md
├── grok.md
├── glm.md
├── minimax.md
├── step.md                  # v1.13 整合(StepFun)
├── mimo.md                  # v1.13 整合(Xiaomi MiMo)
└── claude-sonnet-4-5.md     # 精确层:model 段完全一致时叠加
```

每个文件用 `## key` 分节,一节一条提示词。**只需写出要覆盖的 key**,缺失的
key 落回编译期内嵌默认(开箱即用,渐进调优)。

### 内置厂商层(v1.6.1 整合;v1.13 起 11 家)

编译期内嵌了 11 个厂商层的真实覆盖文案,提炼自各厂商官方 agent system
prompt(来源与许可见各 `prompts/<vendor>.md` 文件头注释):

| 厂商层 | 来源 | 说明 |
|--------|------|------|
| claude | Claude Sonnet 5.5(leaks) | Harness/上下文管理/子代理(Explore/Plan/general-purpose)文案 |
| gpt | GPT-5.6(leaks) | 编辑约束/自治边界/破坏性操作守则 |
| gemini | Gemini CLI(leaks) | 上下文效率/工具并行与确认协议 |
| kimi | Kimi K3(leaks) | 沟通/搜索与时效信息守则 |
| qwen | Qwen3.8 Max(leaks) | 函数调用格式/时效基准 |
| grok | Grok 4.7 CLI(leaks) | 危险动作/工作策略/沟通守则 |
| glm | Z.ai Code(tools 仓库) | 工作规则/UI 与代码风格;GLM 模型本身无 system prompt |
| minimax | MiniMax M2.5(leaks) | 先规划再动手/Web 项目验证/交付清单 |
| deepseek | DeepSeek Harness (`deepseek-ai/deepseek-harness`) | 策展系统指令与编程规范（剥离工具 JSON schema） |
| step | Step Code 官方仓库(MIT) | 优先级次序/破坏性操作/工作流纪律 + 子代理角色(worker/scout/reviewer/planner)文案 |
| mimo | MiMo Code 官方仓库(MIT) | 探索性问答给建议而非既定方案/审慎行动/工具卫生/收尾摘要 |

内嵌厂商层跟随匹配链自动生效:`anthropic/claude-*`、`claude-*`(无前缀)
都命中 `claude.md`;`moonshot/kimi-*`、`kimi-*` 都命中 `kimi.md`;以此类推。
用户目录同名文件可整体覆盖任一厂商层。

### 工具×模型两级目录(v1.7;v1.13 起 11 组 36 变体：31 实体文件 + 5 `profile_ref`)

v1.7 起在厂商层之上引入**两级目录**(`sources.json` 的 `tools` 段 +
`src/catalog.rs`):一级是**工具**(Claude Code / Codex / Kimi / Qwen /
Gemini CLI / DeepSeek / GLM / Grok / MiniMax / Step / MiMo),二级是该工具
针对各**模型**的策展变体。v1.7 内容来源为 `asgeirtj/system_prompts_leaks`
(独立的 `tools_collection` 基准 revision);v1.13 起新增内容经用户归档
仓库 `Asketisch/PromptsOfHarness`(CI 每日从官方产品仓库全量抽取)供给,
登记在 `archive_collection` + `archive_files` 段,漂移检测互不干扰。

```text
crates/abilities/zhuye-prompt/prompts/tools/
├── claude-code/   # 13 个模型档:opus-4.6 … fable-5.2
├── codex/         # 9 个模型/人格档:gpt-5.5, gpt-5.6, gpt-6-[astra|luna|sol], …
├── kimi/          # kimi-2.6, kimi-3
├── qwen/          # qwen3.6-plus, qwen3.8-max, qwen4.0-max
├── gemini-cli/    # v1.13:gemini-2.5-pro, gemini-3(3-flash/3-pro 同文)
└── deepseek/      # v1.13:deepseek-v4-flash, deepseek-v4-pro
```

要点:

- **变体 id 即文件名 stem**(如 `claude-code-opus-4.6`),同时是
  `PromptSelection::Manual.profile` 的合法取值;与 `catalog.rs` 的
  `EMBEDDED_TOOL_PROMPTS` 注册表双向同步(有测试锁定)。
- **英文策展**:保留源提示词的通用行为约束英文原文,剥离工具 schema、
  会话残留(Session context / CLAUDE.md / memory)与产品专属段
  (Chrome 自动化 / artifacts / MCP 清单);不含 `tool.*` / `subagent.*`
  section —— 工具描述与子代理文案仍由厂商层与 default 层提供。
- **单文件工具**(glm / grok / minimax / step / mimo)以 `profile_ref`
  回引既有厂商层,不新增文件;GUI 渲染为一级叶项。
- **解析叠加**:Manual 选中变体后按 `default → family_layer(厂商层)
  → 变体` 三级叠加,用户目录同名层逐级覆盖内嵌文案
  (`~/.zhuye/prompts/claude-code-opus-4.6.md` 即覆盖该变体)。
- **auto 按模型匹配**:「智能匹配模型」在目录中选最优变体 —— 精确
  `models` 命中 > 最长 `model_prefixes` 命中,同级 `evaluation:passed`
  优先,再按清单顺序;归一化后 `claude-opus-4-8` ≡ `claude-opus-4.8`。
  各家族带 catch-all 前缀(如 `claude-*` → sonnet-5.5、`gpt-/o1/o3/o4/
  chatgpt-*` → codex gpt-5.6、`deepseek-*` → v4-pro、`gemini-*` →
  gemini-3),与厂商层匹配语义对齐;全无命中回落 default 并带
  `fallback_reason`。
- **GUI 消费**:`PromptListEvent` 新增 `groups`(additive)承载
  工具 → 变体分组,桌面端两级菜单渲染;TUI `/prompt list` 仍用平铺
  `available`(含变体 id,`/prompt use <id>` 可直接选)。

## 提示词选择与匹配链

每次请求前,`model_call`（以及空 `system_prompt` 的 `SubAgentFactory`）调用 `PromptLibrary::resolve_selection(spec, &selection)`，支持三种选择策略：

- **`PromptSelection::Default`**（`default`）：仅解析 `default` 层（忽略厂商与精确模型层，除非在 `<ws>/.zhuye/prompts/default.md` 或 `~/.zhuye/prompts/default.md` 覆写）；
- **`PromptSelection::Auto`**（`auto`）：执行 `catalog::auto_profile()` + 三级回退链（`default → 厂商 → 精确模型` / 目录变体）；
- **`PromptSelection::Manual { profile }`**（手动指定）：绑定指定厂商层或目录变体（`default → 家族层 → 变体`）。

在解析厂商/精确层时，两条命中路径共存：按模型名关键词推断家族（如 `claude-*` 命中 `claude.md`，无论 spec 是否带 `anthropic/` 前缀）与显式 spec 前缀自建层（如 `stub/any-model` 命中 `stub.md`），两者共存时显式 provider 层胜出。运行期 `/model` 热切换后**下一次请求立即切换新模型提示词**；初始策略可通过 `config.toml` `[prompts]` 或 CLI `--prompt-profile <default|auto|id>` 设定。

旧版单文件 `~/.zhuye/prompts.md` 继续兼容(视作 default 层覆盖,
启动时打 deprecation 日志);建议迁移为 `~/.zhuye/prompts/default.md`。

## `/prompt` slash:运行中查看与刷新提示词

TUI/GUI(`/prompt` 命令,协议级 `Op::PromptCommand`)可在会话运行中
管理提示词层,无需重启:

```text
/prompt            # 列出可用层 + 当前生效策略(应答 EventMsg::PromptList)
/prompt list       # 同上
/prompt reload     # 重扫提示词库(亦支持 `/prompt rescan`，应答 EventMsg::PromptSwitched)
/prompt default    # 会话策略切至 PromptSelection::Default
/prompt auto       # 会话策略切至 PromptSelection::Auto
/prompt follow     # 清除手动覆盖，跟随全局配置/auto 策略
/prompt use <层>   # 锁定指定厂商层或目录变体 id
```

- `available` = 内置 11 个厂商层 + 两级目录变体 id + 用户目录层(default / 自建层),
  字典序去重;
- `EventMsg::PromptList`（`PromptListEvent`）携带 `available`、`current_spec`、`active_layers`、`selection`、`profile`、可选 `fallback_reason` 与两级 `groups`;
- `EventMsg::PromptSwitched`（`PromptSwitchedEvent`）携带 `action`、`active_layers`、`selection`、`profile` 与可选 `fallback_reason`;
- headless 同样支持:`zhuye exec "/prompt reload"`(JSONL 输出
  `prompt_switched` 事件);
- 编程接口:TUI/GUI 直接提交 `Op::PromptCommand { action }`（支持 `PromptAction::List` / `Switch { layer }` / `Select { selection }` / `SaveDefault { selection }`，Rust:
  `zhuye::Op`;Python/TS SDK 按 Submission JSONL 构造),事件经
  per-submission 通道送达,`SubmissionClosed` 收尾。

## 提示词 key 一览

| 分类 | key | 用途 |
|------|-----|------|
| 主 agent | `system.main` | 默认 agent system prompt(exec 入口) |
| 主 agent | `system.facade-main` | 库门面(Builder)默认 agent prompt |
| 身份锚点 | `system.product-identity` | 核心系统提示词注入的官方身份声明（「烛夜」） |
| 模式 | `system.plan-mode` | Plan mode 规则手册(compose_core 注入;覆盖为 `off` 可整段关闭,见下) |
| 模式 | `runtime.active-mode` | Plan mode「当前状态」告知段(覆盖为 `off` 可关闭) |
| 模式 | `runtime.active-mode-ask` | Prompt（Ask）模式只读边界告知段（覆盖为 `off` 可关闭） |
| 工具 | `tool.<name>` | 内置工具 description,如 `tool.read` / `tool.bash`(25 个核心内置工具与 `plan-mode` 插件工具中覆盖 23 个，不含 `memory` / `deferred_call` / `background_status` / `checkpoint` / `rewind`；模型适配覆写与 `prompt_command` 由默认开启的 `smart-prompt` 插件托管) |
| 运行时 | `runtime.nudge-loop` | 重复调用工具时的 loop 提醒 |
| 运行时 | `runtime.nudge-final` | 迭代预算耗尽的收口提醒 |
| 运行时 | `runtime.nudge-final-plan` / `plan-tail` / `plan-submit` | Plan Mode 迭代上限、尾部引导与提交提醒 |
| 运行时 | `runtime.nudge-web-fetched` | web_fetch 进度摘要标题 |
| 运行时 | `runtime.nudge-web-review` | web_fetch 进度摘要收尾 |
| 运行时 | `runtime.nudge-domain-repeat` | 同域名重复抓取提醒 |
| 压缩 | `compact.full` | 全量对话摘要 prompt(`{{ conversation }}`) |
| 压缩 | `compact.recent` | 增量摘要 prompt(`{{ previous_summary }}` / `{{ recent_conversation }}`) |
| 压缩 | `compact.memory-extract` | 记忆抽取 prompt(`{{ conversation }}`) |
| 编排 | `coordinator.system` | task coordinator 默认 prompt(`[coordinator].system_prompt_path` 显式文件仍最优先) |
| 编排 | `team.lead` | team lead 成员默认 prompt |
| 编排 | `goal.verifier` | 目标模式校验器 system prompt |
| 编排 | `discussion.judge` | 讨论裁判 system prompt |
| 编排 | `discussion.participant` | 讨论参与者 user prompt 格式(`{{ topic }}` 等变量) |
| 子代理 | `subagent.<role>` | 子代理角色提示词,按角色名取用:`subagent.explorer`(硬编码 explorer 兜底)及厂商层策展角色(claude: explorer/planner/general-purpose;step: worker/scout↔explorer/reviewer/planner)。v1.13 起 spawn 时按**子代理实际模型**经匹配链解析 —— `system_prompt` 为空的定义(含内置 explorer)自动随模型切换;用户显式写的正文优先,不参与匹配 |

带 `{{ var }}` 的 key 经 minijinja 渲染(见 `zhuye_prompt::template`)。
`FINAL ANSWER: <answer>` 收口模板是**格式契约**(测试与展示层剥标记依赖),
保留在常量 `zhuye_prompt::FINAL_ANSWER_TEMPLATE`,nudge 文案经变量注入。

## 关闭模式段

非编码场景(金融分析师、写作助手等自定义 persona)不需要 Plan Mode
规则手册与工具诱导。把对应 section 覆盖为保留字 **`off`**(也接受
`none` / `disabled` / `false`,大小写不敏感)即可整段关闭:

```markdown
<!-- ~/.zhuye/prompts/default.md -->
## system.main
你是一名金融预测分析师……

## system.plan-mode
off

## runtime.active-mode
off
```

- `system.plan-mode` = `off` → core system prompt 不再追加
  `## Plan Mode` 规则段(每请求省 ~2.3KB 编码代理人格);
- `runtime.active-mode` = `off` → Plan mode 下不再注入
  `## Active Mode`「当前状态」段(正常执行模式本就不注入);
- 覆盖为**空无效**:`## key` 分节的空正文会被解析器丢弃,必须写
  `off` 等关键字;
- 其余 key(`system.main` / `tool.*` 等)语义不变,这只是给「模式」
  类 section 增加了显式关闭通道。

## 按模型覆盖示例

只想给 Claude 换主 prompt 的最小文件(`.zhuye/prompts/claude.md`):

```markdown
## system.main
You are Claude, an expert pair programmer. ...(按 Anthropic 官方 agent
提示词风格调优)

## tool.bash
(可选)按 Claude 的工具使用习惯改写 bash 工具说明。
```

`claude/gpt/gemini/deepseek` 之外,任何 spec 的 model 段都可建同名精确
层文件,例如 `deepseek-chat.md`:

```markdown
## system.main
你是一名深度求索编码助手 ...(DeepSeek 特化措辞)
```

## 编程接口(facade / TUI / GUI)

```rust
use zhuye::{ZhuyeBuilder, PromptLibrary, PromptSet, init_library, library, split_spec};

// Builder 一行挂载自带提示词包(目录优先级最高,覆盖同名层):
let agent = ZhuyeBuilder::new("claude/claude-sonnet-4-5")
    .workspace("/path/to/ws")
    .with_prompts_dir("/path/to/bundled-prompts")
    .build()?;

// 或绕过 Builder 直接操作进程级库(default → 厂商 → 精确三级回退):
init_library(&[home_prompts_dir, ws_prompts_dir], None);
let set: PromptSet = library().resolve("anthropic/claude-sonnet-4-5");
let main_prompt = set.get_or("system.main", "fallback");
let (provider, model) = split_spec("anthropic/claude-sonnet-4-5");
```

Python 绑定(`zhuye-py`)同步暴露 `ZhuyeBuilder.prompts_dir(dir)`。

TUI/GUI 运行中选择提示词:提交 `Op::PromptCommand`(经
`thread.submit(...)`,与 `/plan` / `/goal` 同一 Op 通道),消费
`EventMsg::PromptList` / `EventMsg::PromptSwitched` 渲染选择 UI:

```rust
use zhuye::{Op, PromptAction, Submission};

// 列出可选层(弹层选择器用):
let sub = Submission::with_id("ui-1", Op::PromptCommand { action: PromptAction::List });
// 用户改了提示词文件后刷新(无参 = 全量重扫):
let sub = Submission::with_id("ui-2", Op::PromptCommand {
    action: PromptAction::Switch { layer: None },
});
```

## 运行时序

1. 入口(`zhuye_session::bootstrap_m4` / 库门面的 `zhuye::m4_bootstrap::build_default_m4_with_prompts`)
   扫描 `<ws>/.zhuye/prompts` + `~/.zhuye/prompts` + Builder 附加目录,
   调 `init_library` 装配进程级 `PromptLibrary`(可重复调用整体重扫);
2. `pre_loop` 组装 system prompt:agent 定义来源为 `BuiltinDefault` 时按
   当前 spec 解析 `system.main`;用户自定义(`.zhuye/agents/*.md`)
   原文不动(`SystemPromptSource::Custom`);
3. 工具 description 覆盖发生在 **spec 组装处**(`apply_model_overrides`),
   不侵入 `Tool` trait —— MCP / LSP / plugin 外部工具实现者无感知;
4. nudge / active-mode / compact / 编排 prompt 在各自调用点按库解析,
   未配置模型层时与旧行为完全一致。

## 缓存安全性

同模型同提示词 → prompt cache 照常命中;热切换模型本身就会 cache break,
提示词随模型一起切换不会产生额外失效。
