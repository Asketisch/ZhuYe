**何时读我**:你要在 `scripts/` 下新增、修改或删除脚本,或要跑构建打包 / 冒烟 / 发版流程时,先读本篇。

# scripts —— 构建、冒烟、发布与插件打包脚本

## 本目录是什么

仓库的**自动化入口层**:把构建分发、插件打包、端到端冒烟、SDK 发布、基准采样、网关启停这些动作固化成脚本,让 CI 与本地用同一套命令。
脚本本身不实现产品能力 —— 产品能力在 `crates/`;脚本只负责编排、校验与打包。

> **字条:本目录刻意保持平铺** —— 全部脚本用 `dirname $0/..` 解析仓库根,子目录化会破坏根解析;逻辑分组由下方速览表承载。

## 脚本速览

本目录下的可执行脚本与工具型 Python 脚本**全部登记在下表**;新增脚本必须同时在此登记。每族表后的条目是该族本地契约,只写速览表放不下的约束。

### 构建与分发

| 脚本 | 一句话职责 |
|---|---|
| `build.sh` | 跨平台构建 CLI 二进制,`--dist` 时按平台分发打包到 `dist/` |
| `build-dmg.sh` / `build-targz.sh` / `build-zip.sh` | 分别打包 macOS DMG / Linux·macOS tar.gz / Windows zip 分发包 |

- `make dist` → `build.sh --dist` → 按平台转调上面三个打包脚本,产物落 `dist/`;`--dist` 强制 release profile(分发要小体积),不带 `--dist` 用 `release-fast` 本地快速迭代。
- `build-dmg.sh` 对会新生成镜像文件的 `hdiutil create` / `convert` 各带最多 6 次退避重试(3→48s):GitHub 托管 macOS runner 上后台安全扫描会短暂锁住新生成的镜像,报 `Resource busy`(已知偶发,v0.1.19 的 macos-arm64 发版构建曾编译成功后死在这一步)。重试前只卸载**本脚本临时镜像**的残留挂载(按 `hdiutil info` 的 image-path 认,不碰用户自己挂载的同名 DMG)并清掉半成品 —— `convert` 目标已存在会直接报「文件已经存在」;读操作(`verify`)不重试,失败即真问题。

### 插件打包

| 脚本 | 一句话职责 |
|---|---|
| `package_plugin.sh` | 外部二进制插件统一构建、多架构落盘(`plugins/<name>/bin/<triple>/`)与单平台包(`.tar.gz`/`.zip`)打包核心(`--from-target-dir` 支持 CI 共编后拆包) |
| `build_computer_use_plugin.sh` / `build_git_tools_plugin.sh` / `build_kms_plugin.sh` / `build_shell_plugin.sh` | 调用 `package_plugin.sh` 构建对应插件(`computer-use` 固定开启 `--features real`),透传 `--fast` / `--target` / `--package` |
| `build_memory_distill_plugin.sh` | 构建 `memory-distill` 插件二进制(含 `cmake`/`llama-cpp-2` GPU 特性、Linux `--static-stdcxx`、多架构 `bin/<triple>/` 与 `--package`) |
| `build_browser_plugin.sh` | 构建受控浏览器接口插件 shim 二进制（`zhuye-browser-server`，不含第三方实现） |
| `build_code_search_plugin.sh` | 构建代码索引检索 shim 二进制(`zhuye-code-search-server`),支持 `--coidx-bin-dir` 原子捆绑本机 `coidx` 工具链 |
| `download_lfm_model.sh` | 按需显式下载推荐 `LFM2.5-350M-GGUF` 权重到 `~/.zhuye/models/` 并打印许可提醒与配置片段 |
| `build_plugin_demo_wasm.sh` | 构建 plugin-demo 的 Rust WASM 组件样例 |

- `kms` / `shell` / `git-tools` / `computer-use` / `memory-distill` 的二进制按目标写入 `plugins/<name>/bin/<triple>/`,其余未迁移脚本写到 `plugins/<name>/bin/`;改插件源码后必须**重跑构建脚本并 reinstall**,否则装出去的仍是旧副本(「安装是缓存复制」模型)。
- WASM 样例是独立 cargo 项目(不进主 workspace 构建面),需先 `rustup target add wasm32-wasip2`。
- `build_browser_plugin.sh` 只构建本仓的 `zhuye-browser-server` 接口 shim 二进制并原子拷入 `plugins/browser/bin/`（不再捆绑第三方浏览器实现）。
- **外部二进制拷贝必须原子替换**(临时名 + `mv`,见 `build_browser_plugin.sh` 的 `install_copy`):macOS 对 ad-hoc 签名二进制,运行期间被 `cp` 原地覆写会使旧 inode 签名判定失效,之后从该路径执行一律 SIGKILL(残留 daemon 未退出时重建插件曾踩此坑);`mv` 换目录项则互不影响。

### 冒烟与端到端

| 脚本 | 一句话职责 |
|---|---|
| `e2e.sh` | 端到端冒烟:构建 + 文档 + examples + headless + 全量测试 + clippy/fmt(引擎步骤跑一次性 `ZHUYE_HOME` 沙箱) |
| `sdk_smoke.sh` | Python / TypeScript SDK 对真实 `zhuye serve` 二进制的离线冒烟(整体 `ZHUYE_HOME` 沙箱) |
| `full_link.sh` | 全链路集成测试(只 mock LLM,贯通引擎完整链路;整脚本 `ZHUYE_HOME` 沙箱) |
| `discussion_smoke.sh` | 真实 LLM 的 discussion 编排冒烟(用真实数据目录读配置,**不隔离**) |

- `e2e.sh`、`sdk_smoke.sh`、`full_link.sh` 走离线 mock 模型(不需要真实 API key);`discussion_smoke.sh` **例外**:要求真实 provider key,跑一次完整 discussion 验证编排,不能用 mock 结论冒充通过。
- `e2e.sh` 的步骤数以脚本内 `step "N/12 ..."` 为准,增删步骤时同步改这个计数。
**数据目录隔离契约**:凡会跑引擎进程(example / `exec` / `serve` / discussion)的
mock 冒烟,必须把 `ZHUYE_HOME` 指向一次性临时目录(`mktemp -d` + trap 清理;
`ZHUYE_HOME` 优先级高于 `$HOME/.zhuye`,见 `config::paths`)—— 引擎默认
recorder 落 `$HOME/.zhuye/sessions/`,mock 会话会在真实数据目录留下「只有 meta、
无用户消息」的壳会话,污染桌面端(TUI / GUI)的会话列表(实测 2026-11:一天 8 个
8 位 ID 空条目)。例外:`discussion_smoke.sh` 走真实 provider 配置,隔离会破坏
鉴权;`bench.py` 已自带隔离。不能全局 export 的反例见 `e2e.sh` 头注(workspace
测试含断言 `$HOME/.zhuye/sessions` 形态的用例)。

### 发布

| 脚本 | 一句话职责 |
|---|---|
| `release_sdk.sh` | SDK 发布辅助:`check` / `check_docs` / `bump` / `tag` |
| `create_tag.sh` | 一站式发版:校验 + 四处版本 bump + 提交 + 打 tag + 推送 |
| `gen_release_notes.py` | 扫描待上传资产与 `plugins/catalog.toml` 生成 GitHub Release 分类下载矩阵正文(`main` / `plugin` 双模式,缺包 fail-closed) |
| `sync_plugin_tables.py` | 以 `plugins/catalog.toml` + `plugins/*/plugin.toml` 为 SSOT 同步/校验 16 个锚点块:`README(.en).md`(根 README 块为「速查表 + `<details>` 折叠完整矩阵」结构,其余均为完整表格)、`plugins/README(.en).md`、`docs/plugins/overview(.en).md` 与 5 个预编译插件各自 `plugins/<dir>/README(.en).md` 的下载块(`--check` / `--require-latest`) |

- 版本四处同步:`Cargo.toml`(workspace package 版本)/ `sdks/python/pyproject.toml` / `sdks/python/zhuye/__init__.py`(`__version__`)/ `sdks/typescript/package.json`。
- `check_docs` 从 `protocol` 源码提取 Op 全集,校验双 SDK README 与类型层收录齐全;解析口径以 [crates/protocol/protocol/AGENTS.md](../crates/protocol/protocol/AGENTS.md) 为准,本篇不重复。
- `release_sdk.sh tag` 要求:本地版本已等于目标版本、工作区干净、当前分支是 main;推送 `v*` tag 触发两条流水线(`release.yml` 发 CLI、`release-sdks.yml` 发双 SDK),**公开发布且不可撤回**。
- 两条发版流水线(`release.yml` / `release-sdks.yml`)以演练模式完整跑一遍(构建 + 打包 + dry-run 校验 + 安装冒烟)的触发方式是**每晚定时**(UTC 19:00 / 19:45)+ **手动 dispatch**(仅 main);分支推送(含 main)不触发演练(2026-12-14 起,此前每次非文档推送都全量演练,一次推送约 190 runner 分钟)。发布步骤一律以 ref 是 `v*` tag 为条件,演练不发布;同一 ref 上的运行不互相取消(`concurrency`)。打 tag 前先手动触发两条演练并确认全绿。两条演练的 `cli` release 编译共用一份 Actions 缓存(`shared-key: release-cli`),插件腿不挂缓存 —— 仓库级缓存上限 10 GB,改缓存配置前先看 `ci.yml` 的「缓存预算」注释。
- `create_tag.sh` 是更前置的一站式脚本(自己做校验 + bump + 提交),`release_sdk.sh tag` 只管「版本已就绪」之后的打 tag 与推送;两者触发同样的两条流水线。**测试阶段只跑 `check` / `bump`,不跑 `tag`,也不跑 `create_tag.sh`。**

### 基准

| 脚本 | 一句话职责 |
|---|---|
| `bench.sh` | 性能基线采样入口(薄包装,转调 `bench.py`,指标口径一致:冷启动 / 首事件 / RSS) |
| `bench.py` | 采集隔离 mock 会话的启动、首事件、首文本、耗时与峰值内存 |

- 改基准实现或采集口径时,要给出与既有基线数值的对比说明,而不是只贴新数字。

### 网关与演练

| 脚本 | 一句话职责 |
|---|---|
| `ofm_gateway.sh` | 本地免费模型网关的启停与状态查询助手(**不执行 `npm install`**) |
| `free_model_practice.sh` | 免费模型横向对比演练,跑真实模型输出 Markdown 对比表(**真模型专用**:衡量模型能力,不走本地假 provider 网关后端) |

- `ofm_gateway.sh` 不装依赖:安装依赖会修改宿主状态,必须由用户显式触发 —— 这是本目录「脚本不碰宿主状态」边界的样板。

### 提示词来源维护

| 脚本 | 一句话职责 |
|---|---|
| `check_prompt_sources.py` | 对比提示词方案固定版与上游分支(`prompt/prompts/sources.json` 登记来源),产出维护者审核报告 |

- 以 `python3 scripts/check_prompt_sources.py` 运行,依赖 `gh` CLI;由 CI `.github/workflows/prompt-sources.yml` 定期调用,**只产出报告不自动改文件** —— 是否跟随上游由维护者决定,更新文案时同步 `sources.json` 的 sha256(见 abilities 层篇 `prompt` 条目)。

### 门禁

| 脚本 | 一句话职责 |
|---|---|
| `check_brand_names.py` | 品牌名扫描(手动工具,非门禁):工作树与提交信息命中其它产品品牌名即失败(豁免只限外部生态格式标识符与厂商 API 名 / 模型 id) |
| `check_stale_doc_phrases.py` | 作废说法门禁:现状文档命中已作废表述即失败 |

- 两者均以 `python3 scripts/<name>.py` 运行;`check_brand_names.py` 还要扫描提交信息,需完整克隆(`git fetch --unshallow`)。品牌名登记表在 `BRAND_PATTERNS`,豁免字面量在 `EXEMPT_PATTERNS` —— **豁免必须窄到具体字面量**,不得放宽成整类。品牌名检测已移出 CI 与 `e2e.sh`(2026-12-13:存量命中使强制门禁不可落地),仅作手动扫描。
- 另有**路径限定豁免** `EXEMPT_SCOPED_PATTERNS`(路径前缀 + 字面量):同一批字面量只在登记路径内不作数,作用域外照旧拦下。当前只登记提示词两级目录(`crates/abilities/prompt/`、协议 config 文档注释与 `docs/specs/prompts*.md`)—— 那里出现的是上游公开数据集的目录名 / 展示名与**发给模型的策展正文**(格式标识符,非归属表述)。新增路径限定豁免必须写明依据,并确认作用域外的同名品牌仍会被拦下。

### 模型目录快照

| 脚本 | 一句话职责 |
|---|---|
| `fetch-models-dev.sh` | 拉取 models.dev api.json 生成 llm 内嵌快照(`assets/api.json.gz` + `.meta` 抓取时刻) |

- 产物是**原始 api.json 的 gzip**(不做字段裁剪),与运行时拉取零格式漂移 —— 聚合 / 投票都在 Rust 加载期完成(`llm/src/models_dev.rs`);快照明显过期(新模型上线 / 发版前)时手动跑,只写 crate `assets/` 不碰宿主状态。
- `.meta`(unix 秒)参与「磁盘缓存 vs 内嵌快照取新」判定,删了它等价于把快照视为远古。

### 开发辅助(非脚本)

| 路径 | 一句话职责 |
|---|---|
| `dev/ime-test/` | 独立 Rust 小程序(不在主 workspace 构建面),隔离排查中文 IME 引发的终端 panic |

## 禁止事项

- **不新增会改宿主状态的隐式操作**(如 `npm install`、`cargo install`、写全局配置)。这类动作必须由用户显式触发,脚本最多提示,不得代劳 —— 参照 `ofm_gateway.sh` 的既有边界。
- **新增脚本必须在本速览表登记**,否则目录里的脚本集合与本篇脱节,评审与排障都会失真。
- 不在测试 / 验证阶段跑 `release_sdk.sh tag` 或 `create_tag.sh`(会推送 tag 并触发公开发布);不把构建产物提交进仓库(`dist/`、插件 `bin/` 产物按各自约定处理)。
- 不改动冒烟脚本的断言口径来「让门禁变绿」—— 门禁红是真问题。

## 深入阅读

- [docs/development/release.md](../docs/development/release.md) —— SDK 发布流程、流水线与正式发布清单
- [docs/development/development.md](../docs/development/development.md) —— 开发流程与验证矩阵
- [docs/plugins/dev-guide.md](../docs/plugins/dev-guide.md) —— 插件构建产物与安装模型
- [docs/guides/cli.md](../docs/guides/cli.md) —— CLI 参数面
