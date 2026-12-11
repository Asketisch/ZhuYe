# plugins/ —— 烛夜插件统一存放目录

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

仓库自带的全部插件集中在此,便于管理、审阅与分发。每个子目录是一个
完整插件(以 `plugin.toml` 清单为入口),可直接安装:

```bash
# 从仓库路径安装(user 作用域,装到 ~/.zhuye/plugins/cache/)
zhuye plugin install plugins/<目录名> --scope user

# 启用(写进 ~/.zhuye/config.toml 的 [plugins].enabled_plugins;
# 注意 id 的 <name> 部分取清单的 name,不是目录名)
zhuye plugin enable <清单名>@inline
```

插件开发与作者规范(manifest 字段、六类 capability、`${PLUGIN_ROOT}` 展开、WASM/WIT 契约)
见 [`docs/plugins/dev-guide.md`](../docs/plugins/dev-guide.md);安装 / 启用 / marketplace /
排障等使用向内容见 [`docs/plugins/overview.md`](../docs/plugins/overview.md)。

## 支持的平台与架构（预编译插件）

| 操作系统 | CPU 架构 | Target Triple | 归档格式 | 覆盖插件与说明 |
|---|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.tar.gz` | 全部 5 个预编译插件（`memory-distill` 含 Metal 加速） |
| macOS | Intel (`x86_64`) | `x86_64-apple-darwin` | `.tar.gz` | 全部 5 个预编译插件（`memory-distill` 为 CPU 版） |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz` | 全部 5 个（常规插件 glibc ≥ 2.35；`computer-use` 基于 `ubuntu-24.04` 需 glibc ≥ 2.39） |
| Linux | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz` | 全部 5 个（基于 `ubuntu-24.04-arm`，glibc ≥ 2.39） |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.tar.gz` / `.zip` | 全部 5 个 |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.tar.gz` / `.zip` | `kms` / `shell` / `git-tools` / `computer-use`（`memory-distill` 暂处于第二阶段验证，可从源码构建） |

## 现有插件

<!-- BEGIN:PLUGIN_CATALOG_ZH -->
仓库共含 **16** 个插件目录，按分发与运行形态分为三类：

### 1. 预编译独立分发插件（GitHub Release 直装）

| 插件目录 (id) | 源码实现 | 版本 | macOS | Linux | Windows | 独立发布 | 定位 |
|---|---|---|---|---|---|---|---|
| [`kms/`](kms/) (`kms@inline`) | [`crates/integrations/zhuye-kms`](../crates/integrations/zhuye-kms) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | [独立版](https://github.com/Asketisch/ZhuYe/releases?q=plugin-kms-v) | 本地 Markdown 知识库:多 wiki 分页 + grep 检索 + dream 固化(独立 6 平台插件包发布,或从源码构建) |
| [`shell/`](shell/) (`shell@inline`) | [`crates/integrations/zhuye-shell`](../crates/integrations/zhuye-shell) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | [独立版](https://github.com/Asketisch/ZhuYe/releases?q=plugin-shell-v) | 常驻 shell 会话池:后台启动进程、增量读输出、写 stdin、kill,适合 REPL / dev server(独立 6 平台插件包发布,或从源码构建) |
| [`git-tools/`](git-tools/) (`git-tools@inline`) | [`crates/integrations/zhuye-git-tools`](../crates/integrations/zhuye-git-tools) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | [独立版](https://github.com/Asketisch/ZhuYe/releases?q=plugin-git-tools-v) | git 工作流:分支 / PR / diff 探测 + checkpoint 快照 + Stop 自动 checkpoint(独立 6 平台插件包发布,或从源码构建) |
| [`computer-use/`](computer-use/) (`computer-use@inline`) | [`crates/integrations/zhuye-computer-use`](../crates/integrations/zhuye-computer-use) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | [独立版](https://github.com/Asketisch/ZhuYe/releases?q=plugin-computer-use-v) | 屏幕 / 鼠标 / 键盘操作(`--features real`: xcap + enigo,独立 6 平台插件包发布或从源码构建;macOS 需授予屏幕录制与辅助功能权限) |
| [`memory-distill/`](memory-distill/) (`memory-distill@inline`) | [`crates/integrations/zhuye-memory-distill`](../crates/integrations/zhuye-memory-distill) | `0.1.0` | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | [独立版](https://github.com/Asketisch/ZhuYe/releases?q=plugin-memory-distill-v) | 端侧 GGUF 小模型写侧记忆沉淀与两阶段语义整理(`llama-cpp-2` 可选 feature 独立发版,推荐 `LFM2.5-350M-GGUF`;需构建或下载独立插件包) |

### 2. 本地构建与示例插件

| 目录 | 清单名 (id) | 源码实现 | 构建脚本 | 定位 |
|---|---|---|---|---|
| [`browser/`](browser/) | `browser` | [`crates/integrations/zhuye-browser`](../crates/integrations/zhuye-browser) | [`build_browser_plugin.sh`](../scripts/build_browser_plugin.sh) | 受控浏览器接口:提供 `BrowserBackend` trait、`DevToolsActivePort` 跨仓发现契约与外部 MCP 接入 shim(页面能力由桌面端 CEF 扩展或外部自研后端承载,需先构建 shim 二进制) |
| [`code-search/`](code-search/) | `code-search` | [`crates/integrations/zhuye-code-search`](../crates/integrations/zhuye-code-search) | [`build_code_search_plugin.sh`](../scripts/build_code_search_plugin.sh) | 持久化代码索引检索增强（兼容 coidx）:支持 Remote HTTP 与 Local stdio 双模式、布尔/正则/Tree-sitter 符号与多仓库多分支检索（需先构建 shim 二进制） |
| [`plugin-demo/`](plugin-demo/) | `demo` | [`plugins/plugin-demo/wasm`](../plugins/plugin-demo/wasm) | [`build_plugin_demo_wasm.sh`](../scripts/build_plugin_demo_wasm.sh) | 全能力示例:六类 capability(commands / 子代理 / 技能 / hook / MCP / WASM)各配一个最小可运行样例(目录名 `plugin-demo`,清单名 `demo`) |

### 3. 门控型与进程内运行时插件

| 目录 | 清单名 (id) | 源码实现 | 形态 / 默认 | 定位 |
|---|---|---|---|---|
| [`web-search/`](web-search/) | `web-search` | [`crates/abilities/zhuye-tools/src/builtins/web/web_search.rs`](../crates/abilities/zhuye-tools/src/builtins/web/web_search.rs) | 门控型（**默认开**） | `web_search` 工具(Brave API)。**门控型,默认开**;disable 即工具不注册(区别于 `[active].disallowed_tools` 仅隐藏) |
| [`notebook/`](notebook/) | `notebook` | [`crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs`](../crates/abilities/zhuye-tools/src/builtins/fs/notebook_edit.rs) | 门控型（**默认开**） | `notebook_edit` 工具(Jupyter cell 级编辑)。**门控型,默认开** |
| [`smart-switch/`](smart-switch/) | `smart-switch` | [`crates/abilities/zhuye-llm/src/smart_switch.rs`](../crates/abilities/zhuye-llm/src/smart_switch.rs) | 门控型（**默认开**） | 智能切换编排器:对声明 `check_via` 的凭据周期轮询余额/套餐 API(默认 5 分钟),耗尽提前冷却、充值恢复解除,组级耗尽发 `Routing{group_drained}`。**门控型,默认开** |
| [`goal-queue/`](goal-queue/) | `goal-queue` | [`crates/orchestration/zhuye-goal`](../crates/orchestration/zhuye-goal) | 门控型（默认关） | FIFO 队列模式:启用后注册 `queue` 工具并启动队列 driver(**门控型,默认关**;常规自验证目标循环已由默认开启的 `goal-mode` 内置插件提供) |
| [`verify-hooks/`](verify-hooks/) | `verify-hooks` | [`crates/abilities/zhuye-hooks/src/builtins`](../crates/abilities/zhuye-hooks/src/builtins) | 门控型（默认关） | `verification` / `test_runner` 校验双 hook 的插件启用路径。**门控型,默认关**(双路径:与 config `[hooks] enabled` 等价) |
| [`lsp/`](lsp/) | `lsp` | [`crates/integrations/zhuye-lsp`](../crates/integrations/zhuye-lsp) | 门控型（默认关） | LSP 集成的**粗粒度开关**与文档载体:激活始终由 `[lsp_servers]` 配置驱动;disable 即整体关闭。**门控型** |
| [`model-routing/`](model-routing/) | `model-routing` | [`crates/integrations/zhuye-model-routing`](../crates/integrations/zhuye-model-routing) | 进程内 `RuntimePlugin`（**默认开**） | 自动切换模型插件:`TierRouter` 启发式分级与迟滞防抖、`effort` 映射、`fallbacks` 降级、配额冷却与 `models.dev` 后台刷新(**进程内 RuntimePlugin,默认开,支持热重载**) |
| [`background-watch/`](background-watch/) | `background-watch` | [`crates/resources/zhuye-plugin/src/background_watch.rs`](../crates/resources/zhuye-plugin/src/background_watch.rs) | 进程内 `RuntimePlugin`（**默认开**） | 后台进程完成事件监听插件:事件驱动 `background_wait` / `background_kill` 工具、防轮询提示钩子与空闲期自动唤醒续跑(**进程内 RuntimePlugin,默认开,支持热重载**) |

> 其余仅随引擎内置、无独立 `plugins/` 子目录的 `RuntimePlugin` 套件（如 `privacy-masking` / `deliverables` / `btw` / `arena` / `code-mode` 等）与完整开关列表见 [`docs/plugins/overview.md`](../docs/plugins/overview.md)。
<!-- END:PLUGIN_CATALOG_ZH -->

⚠️ **目录名与清单名不必相同**:manifest 的 `name` 必填,并用于构成
插件 id(`name@marketplace` 的 `<name>` 部分)。以 `plugin-demo` 为例,
目录名是 `plugin-demo`、清单名是 `demo`,启用时写
`zhuye plugin enable demo@inline`。

## 约定

- **目录索引单一事实源**：新增 / 删除插件或调整源码路径后，同步更新 [`catalog.toml`](catalog.toml) 并运行 `python3 scripts/sync_plugin_tables.py` 刷新双语表格（CI 会运行 `--check` 校验）。
- 二进制类插件把可执行文件放 `bin/<triple>/`(或兼容 `bin/`),`.mcp.json` / hooks 用
  `${PLUGIN_ROOT}/bin/<name>` 引用(加载时自动按当前平台/架构解析),`bin/` 内容由构建脚本生成、不入库;除 `browser`（纯接口与扩展接入 shim）与 `code-search` 外,`memory-distill` / `kms` / `shell` / `git-tools` / `computer-use` 均在 GitHub Release 提供独立多平台 `.tar.gz`/`.zip` 附件（其中 `kms` / `shell` / `git-tools` / `computer-use` 支持 6 目标含 Windows ARM64，`memory-distill` 支持 5 目标）,可用 `zhuye plugin install <archive>.tar.gz` 直装。
- 纯声明资源(commands / skills / agents / hooks)直接放对应子目录。
