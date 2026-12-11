# 插件使用

<p align="center">  <b>中文</b> · <a href="overview.en.md">English</a>  </p>

> 本文面向**使用者**:仓库内置了哪些插件、如何安装与启用、marketplace
> 怎么管、状态文件在哪、出了问题怎么排查。manifest 字段、capability
> 声明与安全模型等**作者向**内容见 [dev-guide.md](dev-guide.md);
> marketplace 的发布侧见 [marketplace.md](marketplace.md)。

## 插件是什么(30 秒)

插件是一个**目录**,入口是 `plugin.toml` manifest(同时兼容
`.claude-plugin/plugin.json` 的 Claude Code 格式)。manifest 声明该插件
向引擎挂载哪一类或多类能力,六类如下:

| 能力 | 声明字段 | 形态 |
|---|---|---|
| slash 命令 | `commands` | `commands/*.md` prompt 模板 |
| 子代理 | `agents` | `agents/*.md`,注册 `call_<role>` 工具 |
| 技能 | `skills` | `skills/<name>/SKILL.md`,`load_skill` 按需激活 |
| hooks | `hooks` | 外部 agent 风格 `hooks.json`(shell 子进程或 WASM 组件) |
| MCP server | `mcp_servers` | `.mcp.json`,stdio / streamable-http 工具注入 |
| WASM 组件工具 | `wasm_tools` | 实现 `zhuye:plugin` WIT 世界的 `.wasm` 文件 |

一个插件可以只挂载其中一类,也可以全部挂载(示例插件
[`plugins/plugin-demo/`](../../plugins/plugin-demo/) 六类都有)。

安装与启用是两个独立动作:**install 把插件目录复制到
`~/.zhuye/plugins/cache` 并登记,enable 把插件 id 写进启用列表**;
引擎启动(或运行中热重载)时按启用列表挂载 —— 装了不等于生效,
必须 enable。

## 仓库内置插件

<!-- BEGIN:DOCS_PLUGINS_ZH -->
仓库自带 **16** 个插件目录,集中在 [`plugins/`](../../plugins/) 目录(约定见其 README)。下表中的「id」是启用 / 卸载时用的 `name@marketplace` 全名;本地安装时 marketplace 固定为 `inline`:

| 目录 | 清单名 | id | 源码实现 | 分发 / 获取 | 定位 |
|---|---|---|---|---|---|
| [`kms/`](../../plugins/kms/) | `kms` | `kms@inline` | [`zhuye-kms`](../../crates/integrations/zhuye-kms) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | 本地 Markdown 知识库:多 wiki 分页 + grep 检索 + dream 固化(独立 6 平台插件包发布,或从源码构建) |
| [`shell/`](../../plugins/shell/) | `shell` | `shell@inline` | [`zhuye-shell`](../../crates/integrations/zhuye-shell) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | 常驻 shell 会话池:后台启动进程、增量读输出、写 stdin、kill,适合 REPL / dev server(独立 6 平台插件包发布,或从源码构建) |
| [`git-tools/`](../../plugins/git-tools/) | `git-tools` | `git-tools@inline` | [`zhuye-git-tools`](../../crates/integrations/zhuye-git-tools) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | git 工作流:分支 / PR / diff 探测 + checkpoint 快照 + Stop 自动 checkpoint(独立 6 平台插件包发布,或从源码构建) |
| [`computer-use/`](../../plugins/computer-use/) | `computer-use` | `computer-use@inline` | [`zhuye-computer-use`](../../crates/integrations/zhuye-computer-use) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | 屏幕 / 鼠标 / 键盘操作(`--features real`: xcap + enigo,独立 6 平台插件包发布或从源码构建;macOS 需授予屏幕录制与辅助功能权限) |
| [`memory-distill/`](../../plugins/memory-distill/) | `memory-distill` | `memory-distill@inline` | [`zhuye-memory-distill`](../../crates/integrations/zhuye-memory-distill) | macOS: [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) / Linux: [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) / Win: x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | 端侧 GGUF 小模型写侧记忆沉淀与两阶段语义整理(`llama-cpp-2` 可选 feature 独立发版,推荐 `LFM2.5-350M-GGUF`;需构建或下载独立插件包) |
| [`browser/`](../../plugins/browser/) | `browser` | `browser@inline` | [`zhuye-browser`](../../crates/integrations/zhuye-browser) | 本地构建 ([`build_browser_plugin.sh`](../../scripts/build_browser_plugin.sh)) | 受控浏览器接口:提供 `BrowserBackend` trait、`DevToolsActivePort` 跨仓发现契约与外部 MCP 接入 shim(页面能力由桌面端 CEF 扩展或外部自研后端承载,需先构建 shim 二进制) |
| [`code-search/`](../../plugins/code-search/) | `code-search` | `code-search@inline` | [`zhuye-code-search`](../../crates/integrations/zhuye-code-search) | 本地构建 ([`build_code_search_plugin.sh`](../../scripts/build_code_search_plugin.sh)) | 持久化代码索引检索增强（兼容 coidx）:支持 Remote HTTP 与 Local stdio 双模式、布尔/正则/Tree-sitter 符号与多仓库多分支检索（需先构建 shim 二进制） |
| [`plugin-demo/`](../../plugins/plugin-demo/) | `demo` | `demo@inline` | [`wasm`](../../plugins/plugin-demo/wasm) | 仓库内置示例 | 全能力示例:六类 capability(commands / 子代理 / 技能 / hook / MCP / WASM)各配一个最小可运行样例(目录名 `plugin-demo`,清单名 `demo`) |
| [`web-search/`](../../plugins/web-search/) | `web-search` | `web-search@inline` | [`web_search.rs`](../../crates/abilities/zhuye-tools/src/builtins/web/web_search.rs) | 门控型（**默认开**） | `web_search` 工具(Brave API)。**门控型,默认开**;disable 即工具不注册(区别于 `[active].disallowed_tools` 仅隐藏) |
| [`notebook/`](../../plugins/notebook/) | `notebook` | `notebook@inline` | [`notebook_edit.rs`](../../crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs) | 门控型（**默认开**） | `notebook_edit` 工具(Jupyter cell 级编辑)。**门控型,默认开** |
| [`smart-switch/`](../../plugins/smart-switch/) | `smart-switch` | `smart-switch@inline` | [`smart_switch.rs`](../../crates/abilities/zhuye-llm/src/smart_switch.rs) | 门控型（**默认开**） | 智能切换编排器:对声明 `check_via` 的凭据周期轮询余额/套餐 API(默认 5 分钟),耗尽提前冷却、充值恢复解除,组级耗尽发 `Routing{group_drained}`。**门控型,默认开** |
| [`goal-queue/`](../../plugins/goal-queue/) | `goal-queue` | `goal-queue@inline` | [`zhuye-goal`](../../crates/orchestration/zhuye-goal) | 门控型（默认关） | FIFO 队列模式:启用后注册 `queue` 工具并启动队列 driver(**门控型,默认关**;常规自验证目标循环已由默认开启的 `goal-mode` 内置插件提供) |
| [`verify-hooks/`](../../plugins/verify-hooks/) | `verify-hooks` | `verify-hooks@inline` | [`builtins`](../../crates/abilities/zhuye-hooks/src/builtins) | 门控型（默认关） | `verification` / `test_runner` 校验双 hook 的插件启用路径。**门控型,默认关**(双路径:与 config `[hooks] enabled` 等价) |
| [`lsp/`](../../plugins/lsp/) | `lsp` | `lsp@inline` | [`zhuye-lsp`](../../crates/integrations/zhuye-lsp) | 门控型（默认关） | LSP 集成的**粗粒度开关**与文档载体:激活始终由 `[lsp_servers]` 配置驱动;disable 即整体关闭。**门控型** |
| [`model-routing/`](../../plugins/model-routing/) | `model-routing` | `model-routing@inline` | [`zhuye-model-routing`](../../crates/integrations/zhuye-model-routing) | 进程内 `RuntimePlugin`（**默认开**） | 自动切换模型插件:`TierRouter` 启发式分级与迟滞防抖、`effort` 映射、`fallbacks` 降级、配额冷却与 `models.dev` 后台刷新(**进程内 RuntimePlugin,默认开,支持热重载**) |
| [`background-watch/`](../../plugins/background-watch/) | `background-watch` | `background-watch@inline` | [`background_watch.rs`](../../crates/resources/zhuye-plugin/src/background_watch.rs) | 进程内 `RuntimePlugin`（**默认开**） | 后台进程完成事件监听插件:事件驱动 `background_wait` / `background_kill` 工具、防轮询提示钩子与空闲期自动唤醒续跑(**进程内 RuntimePlugin,默认开,支持热重载**) |
<!-- END:DOCS_PLUGINS_ZH -->

### 预编译插件平台与架构覆盖

上述 **5 个预编译独立插件**均按「`bin/<target-triple>/` 多架构共存」规范打包（纯声明或 WASM 插件与宿主 OS/架构无关）：

| 操作系统 | 架构 | Target Triple | 归档格式 | 插件覆盖与系统基线 |
|---|---|---|---|---|
| macOS | `arm64` / `x86_64` | `aarch64-apple-darwin` / `x86_64-apple-darwin` | `.tar.gz` | 全部 5 个（`memory-distill` `arm64` 含 Metal） |
| Linux | `x86_64` / `aarch64` | `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu` | `.tar.gz` | 全部 5 个（`x86_64` 常规插件 glibc ≥ 2.35；`aarch64` 与 `computer-use` 需 glibc ≥ 2.39） |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.tar.gz` / `.zip` | 全部 5 个 |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.tar.gz` / `.zip` | `kms` / `shell` / `git-tools` / `computer-use`（`memory-distill` 暂未纳入 Release 正式矩阵，可源码构建） |

### 门控型与进程内 RuntimePlugin 插件

`BUNDLED_PLUGIN_DEFAULTS`（定义于 `crates/resources/zhuye-plugin/src/bundled.rs`，共 **23 项**）统一管理所有门控型插件与内置进程内 `RuntimePlugin` 的默认开关；可通过 `[plugins].profile`（`"standard"` 默认全开启 / `"pure"` 纯基座内核）、`[plugins].disabled_plugins`、CLI 旗标 `--plugin-profile` / `--disable-plugin` 或 `zhuye plugin disable <name>` 关闭（内置插件无需预先 `install` 即可直接 `list` / `info` / `enable` / `disable`）：

- **默认开（门控型）**：`web-search`、`notebook`、`smart-switch`（可配置余额/套餐主动轮询；无 quota 声明时零开销）。
- **默认关（门控型）**：`goal-queue`（FIFO `queue` 队列与 driver，与常规 `goal-mode` 分离）、`verify-hooks`、`lsp`、`tool-defer`（`BUNDLED_PLUGIN_DEFAULTS` 进程内门控项，无独立 `plugins/tool-defer/` 目录；`enable` 后按需启用对应工具或挂接）。
- **默认开（进程内 `RuntimePlugin` 套件，由 `zhuye_session::default_runtime_plugins` 统一装配并支持配置热重载，共 16 项）**：

| 插件名 | 能力与暴露工具 | 说明 |
|---|---|---|
| `model-routing` | 路由 hook、配额冷却与 `models.dev` 刷新 | 自动分级与跨模型 fallback |
| `plan-mode` | `EnterPlanMode` / `ExitPlanMode` / `PlanWrite`、`PlanModeGate` / `PlanCompletionHook`、`PlanCoordinator` 与 `PlanModeOpHandler` | 只读规划模式闭环与审批协调；禁用后 `--plan-mode` 启动 fail-closed、`Op::EnterPlanMode`/`PlanApproval` 返回 `plugin_disabled` |
| `goal-mode` | `goal`、`GoalModeOpHandler` 与回合结算/停止验证挂钩 | 自验证长期目标循环（3-strike 与预算封顶）；禁用后 `Op::EnterGoalMode`/`ExitGoalMode` 返回 `plugin_disabled` |
| `smart-prompt` | `SmartPromptOpHandler` 与工具/模型 prompt 层选择覆写 | 按模型适配的提示词版本选择、`tool.*` 描述覆写与提示词缓存失效联动；禁用时回退内置默认文案且 `Op::PromptCommand` 返回 `plugin_disabled` |
| `background-watch` | 后台防轮询引导 hook 与空闲完成唤醒 | 与 `[plugins.config.background-watch]` 联动 |
| `privacy-masking` | `privacy_status` 与 `LlmTrafficTransform` | 出站可逆密钥/PII 替换、SSE 流式还原与二次防漏阻断 |
| `deliverables` | `present`、`TurnSettled` → `WorkspaceChanges` | 收集工作区 git 变更与显式交付清单 |
| `btw` | `btw`（`ComposerMenu` UI 槽位） | 基于 side-channel 的并发旁白只读问答，不污染主历史 |
| `arena` | `arena_compare`、`arena_vote`（`ExtensionCenter` / `TelemetryTab`） | 多模型并行匿名盲测对比与胜率统计 |
| `spill-locator` | `fetch_artifact` | 按线程与字节偏移安全读取超长工具结果溢出落盘文件（默认每次 8192 字节，上限 65536 字节） |
| `memory-curator` | `memory_curator_stats`、`memory_consolidate` | 记忆访问热度统计、租约并发锁与自动巩固策展 |
| `skill-curator` | `skill_candidate_list` / `stage` / `review` | 维护 `.zhuye/skills-candidates/` 隔离区、供应链扫描与审批晋升到 `.zhuye/skills/` |
| `turn-meter` | `TurnMeterSection`（`DynamicReminder`） | 回合级上下文计量与压缩压力提醒 |
| `harness-profile` | `harness_profile_status`（`ExtensionCenter`） | 运行时切换 `balanced`（默认）/ `minimal` / `strict` 档位 |
| `code-mode` | `code_execute`、`code_store` | 有界 VM 多步工具脚本与键值存储编排（子调用走完整审批与沙箱链路） |
| `workflow-dag` | `workflow_run_dag`、`workflow_resume_dag` | 条件分支与并行波次工作流 DAG 断点执行引擎 |

上述 12 个声明了受控 UI 提示（`PluginUiHints`）的默认插件（上表除 `plan-mode`、`goal-mode`、`smart-prompt`、`background-watch` 外的默认 `RuntimePlugin`）可在宿主桌面端预定义槽位（扩展中心 `ExtensionCenter` / 输入框菜单 `ComposerMenu` / 观测页签 `TelemetryTab`）渲染安全入口；所有内置插件均支持在 `[plugins.config.<name>]` 下调优或写入 `[plugins].disabled_plugins` 完整卸载。

- **插件预设档位（`[plugins].profile`）**：`"standard"`（默认）开启所有默认内置与门控插件；`"pure"`（纯粹基座内核）将非 `[plugins].enabled_plugins` / `--plugin` 显式白名单内的默认 `RuntimePlugin` 与默认门控插件（如 `web-search` / `notebook` / `smart-switch` / `plan-mode` / `goal-mode` / `smart-prompt`）统一置为关闭，仅保留纯 Agent Loop + 基础核心工具 + Skill + MCP + Hook。
- 纯工具门控型插件与 `smart-switch` 的 `enabled_plugins` 开关变更需重启会话；进程内 `RuntimePlugin` 与磁盘声明式插件支持在 `[plugins]` / `[plugins.config.<name>]` 变更时热重载。注意 `PluginRuntime` 虽实现了 `PluginReloadMode::DeferredForActiveSessions` 状态机，但核心会话循环尚未接入 `begin_session_turn` / `finish_session_turn`，当前热重载会在变更后立即切换。

⚠️ 注意 `plugin-demo` 的目录名是 `plugin-demo`,但 manifest 的
`name = "demo"` —— **目录名与清单名可以不同,插件 id 以清单
`name` 为准**,所以启用时写 `zhuye plugin enable demo@inline` 而不是
`plugin-demo@inline`。

## 安装与启用

完整命令面(`zhuye plugin` 共 7 条子命令 + `marketplace` 5 条,
定义见 `crates/runtime/zhuye-cli/src/main.rs`):

| 命令 | 参数 / 旗标 | 作用 |
|---|---|---|
| `install` | `<路径 / .tar.gz 归档 / name@marketplace>` `--scope <managed\|user\|project\|local>` | 安装。本地目录或 `.tar.gz`/`.tgz` 独立插件归档解包校验后复制到 cache 并登记(默认 `user` scope,本地安装的 id 为 `name@inline`);含 `@` 的 id 走已注册 marketplace 路径(含依赖闭包) |
| `enable` | `<id>` | 把 id 加入启用列表(要求**先安装**;未装报 `NotInstalled`);若此前在 `disabled_plugins` 里会一并移除 |
| `disable` | `<id>` | 从启用列表移除并写入 `disabled_plugins`(不删安装文件)—— 对默认开的门控插件(web-search / notebook)这是唯一有效关闭方式 |
| `uninstall` | `<id>` `--scope` `--yes` | 从 `installed_plugins.json`、启用列表与 `disabled_plugins` 移除;默认 y/N 交互确认,`--yes` 跳过;`--scope` 须与安装时一致;managed scope 拒绝卸载(企业 pin) |
| `list` | — | 表格列出已装插件,联表启用状态(`enabled` / `installed`) |
| `info` | `<id>` | 单插件元数据:scope / version / install_path / 时间戳 / 启用状态 |
| `show` | `<id>` | 打印该插件安装目录里的 `plugin.toml` 原文（目前仅读取 `plugin.toml`） |

```bash
# 1. 安装:本地目录(或从已注册 marketplace 装 name@marketplace)
zhuye plugin install plugins/plugin-demo          # 本地安装,id 为 name@inline
zhuye plugin install plugins/plugin-demo --scope local   # 指定作用域(默认 user)
zhuye plugin install formatter@my-tools           # 从已注册 marketplace 装(含依赖闭包)

# 2. 启用:写进 ~/.zhuye/config.toml 的 [plugins].enabled_plugins
zhuye plugin enable demo@inline

# 3. 查看
zhuye plugin list                                  # 表格:id / scope / version / status
zhuye plugin info demo@inline                      # 单插件元数据
zhuye plugin show demo@inline                      # manifest 原文

# 4. 停用 / 卸载
zhuye plugin disable demo@inline                   # 只移除启用,保留安装
zhuye plugin uninstall demo@inline --yes           # 彻底删除(--scope 须与安装时一致)
```

启用状态的**权威源**是 `~/.zhuye/config.toml` 的
`[plugins].enabled_plugins`(条目为 `name@marketplace` 全名):
启动装配与运行中热重载都只读它。`enable` / `disable` 只是改写
该列表的便捷入口,直接编辑文件等价生效。

### scope(安装作用域)

| scope | 语义 |
|---|---|
| `managed` | 企业统一下发 pin;`disable` / `uninstall` 被拒(`ManagedLocked`) |
| `user` | 用户级,**默认**(`~/.zhuye/plugins/cache`) |
| `project` | 项目级(⚠️ v0 暂不支持,CLI 可传但语义未闭合) |
| `local` | 本机持久化最高优先级作用域（写入 `installed_plugins.json`，而非临时会话；临时注入请用 `serve --plugin`） |

同一 id 可在多个 scope 下共存;查找 / 挂载的优先级
`local > project > user > managed`(取最高优先级的那份安装)。
设置非空 `ZHUYE_HOME` 时,上述所有路径都改落在 `ZHUYE_HOME` 下。

## 市场(marketplace)

`zhuye plugin marketplace` 共 5 条子命令:

```bash
# 注册一个 marketplace 源(五种 source 类型,均真接通)
zhuye plugin marketplace add my-tools --from github --repo me/zhuye-plugins
zhuye plugin marketplace add local-mkt --from directory --path /path/to/mkt

# 列出 / 刷新 / 发现 / 删除
zhuye plugin marketplace ls
zhuye plugin marketplace refresh --name my-tools   # 不传 --name = 刷全部 auto_update 的
zhuye plugin marketplace discover --limit 20       # 按 GitHub topic(默认 zhuye-plugin)发现仓库
zhuye plugin marketplace remove local-mkt
```

注册后即可用 `zhuye plugin install <name>@<marketplace>` 安装其中的
插件(含依赖闭包)。manifest 格式、source 类型细节与发布流程深入
[marketplace.md](marketplace.md)。

> ℹ️ **`directory` 源移除说明**：`directory` 类型的 marketplace 直接以源目录作为清单路径（不复制），执行 `zhuye plugin marketplace remove` 时仅清理已登记的 marketplace 元数据索引，**保留你的原始源目录**。

## 状态文件与热重载

```
~/.zhuye/
├── config.toml
│   └── [plugins].enabled_plugins = ["demo@inline", ...]   ← 启用权威表
└── plugins/
    ├── installed_plugins.json      ← 安装事实表:id → 各 scope 条目(路径 / 版本 / scope)
    ├── marketplaces.json           ← 已知 marketplace(name / source / install_location)
    └── cache/<marketplace>/<plugin>/<version>/   ← 插件实体文件
```

两表独立维护:**install 管「装了什么」,enable 管「启用什么」**。

- **启动挂载**:进程启动时按 `enabled_plugins` 列表逐个读 cache 里的
  manifest 并挂载;挂载成功的插件在 JSONL 事件流里产出
  `plugin_loaded`(`msg.type == "plugin_loaded"`,带插件 id)——
  没有这条事件 = 没挂上,去「排障」查。
- **运行中热重载**:exec / serve 会话内改动 `config.toml` 的
  `[plugins]` 段会 diff 同步 —— 新启用的挂载、移除的反注册,无需重启。
  注意 CLI(`zhuye plugin ...`)自身**不**触发已在跑进程的重载,
  改完需重启 `zhuye exec`(命令末尾有提示);`serve --plugin X`
  旗标只作用于本次启动,不回写 config。
- **部分成功语义**:单类能力失败只 warn 并跳过,不阻断其他能力;
  单插件失败不影响其他插件。

## 排障

插件「装了但没生效」的常见原因,按命中率排:

1. **没 enable** —— 安装只登记不挂载。确认 `~/.zhuye/config.toml` 的
   `[plugins].enabled_plugins` 里有该 id;`zhuye plugin list` 的
   status 列应为 `enabled`(而非 `installed`)。
2. **装到了别的 scope** —— 同 id 多 scope 共存时按
   `local > project > user > managed` 取最高者,且 `uninstall` 的
   `--scope` 须与安装时一致。`zhuye plugin info <id>` 查实际 scope。
3. **manifest name 与期望 id 不符** —— 插件 id 的 `<name>` 部分取
   manifest 的 `name` 字段,**不是目录名**(见「仓库内置插件」的
   `plugin-demo` / `demo` 例子)。enable / uninstall 写错 id 会报
   `NotInstalled`。
4. **manifest 字段写错** —— 当前 schema 无论顶层还是嵌套对象均未启用
   `deny_unknown_fields`:拼错的键会被 serde 静默丢弃,不报错、只是不生效。
   可用 `zhuye plugin show <id>` 查看 `plugin.toml` 原文,必要时回
   [dev-guide.md](dev-guide.md) 查 manifest 字段表。

进一步排查:① JSONL 事件流找 `plugin_loaded`(没有 = 挂载失败);
② stderr 日志 —— 单插件 / 单能力失败只 `tracing::warn!`
(如 hook 未知事件名、缺 command、MCP server 启动失败都在这里);
③ 二进制 / 外部运行时类插件(`computer-use` / `git-tools` / `shell` /
`kms` / `memory-distill` / `code-search`)确认已跑对应构建脚本
(`./scripts/build_*_plugin.sh`；其中 `memory-distill` 还需本地 `.gguf`
模型，`code-search` 需远程服务或本机 `coidx` 索引器),否则
`${PLUGIN_ROOT}/bin/...` 指向缺失文件;④ CLI 改完 enable / disable
后重启 `zhuye exec`(CLI 不跨进程热重载)。

## 延伸阅读

| 文档 | 内容 |
|---|---|
| [marketplace.md](marketplace.md) | marketplace:manifest 格式、来源类型、发布与刷新流程 |
| [dev-guide.md](dev-guide.md) | 插件开发:manifest 字段、capability 声明、安全模型、WASM 多语言 |
| [architecture.md](../architecture/architecture.md) | 六层架构与 `zhuye-plugin` 定位 |
| [plugins/README.md](../../plugins/README.md) | 仓库自带插件目录与约定 |
