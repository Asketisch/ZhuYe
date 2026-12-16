**何时读我**:你要在 `scripts/` 下新增、修改、移动或删除脚本,或要跑构建打包 / 冒烟 / 发版流程时,先读本篇。

# scripts —— 构建、冒烟、发布与插件打包脚本(按用途分子目录)

## 本目录是什么

仓库的**自动化入口层**:把构建分发、插件打包、端到端冒烟、SDK 发布、基准采样与门禁固化成脚本。产品能力在 `crates/`,脚本只负责编排、校验与打包。

> **字条:本目录按用途分子目录** —— 脚本一律放所属子目录,以 `dirname $0/../..`(Python 用 `parents[2]`)解析仓库根;跨子目录互调用 `$ROOT/scripts/<dir>/x` 绝对写法或 `cd "$ROOT"` 后的 `./scripts/<dir>/x`。新增脚本必须登记进所属子目录的表;开新子目录须先在本篇开节。**移动/改名脚本前必读「调用链与耦合契约」。**

## 按使用场景速查

| 场景 | 入口 |
|---|---|
| 日常开发 | `make check` · `dist/build.sh` · `bench/bench.sh` · `smoke/e2e.sh` · `smoke/full_link.sh` |
| 发版前预检 | `release/workflow.sh`(交互菜单)→ `release/verify_all.sh`(9 阶段全量)→ `release/release_preflight.sh` / `release/docker_ci.sh` |
| 正式发版 | `release/create_tag.sh` · `release/release_sdk.sh` · `release/check_release_ready.py` · `release/git_pre_push_tag_gate.sh` · `release/ci_dispatch.sh` |
| CI 门禁 | `checks/` 五件套(docs-gate)+ `checks/check_prompt_sources.py` + `bench/bench.sh`(ci.yml) |
| 冒烟演练 / 免费模型 | `smoke/sdk_smoke.sh` · `smoke/discussion_smoke.sh` · `models/`(网关、横向演练、权重下载) |

### dist/ —— 构建与分发

| 脚本 | 一句话职责 |
|---|---|
| `build.sh` | 跨平台构建 CLI 二进制,`--dist` 时按平台打包到 `dist/` |
| `build-dmg.sh` / `build-targz.sh` / `build-zip.sh` | 分别打包 macOS DMG / Linux·macOS tar.gz / Windows zip 分发包 |

- `make dist` → `dist/build.sh --dist`(`--dist` 强制 release,否则走 `release-fast`)。`build-dmg.sh` 对 `hdiutil create`/`convert` 遇后台安全扫描 `Resource busy` 最多退避重试 6 次(3→48s),重试前只卸载**本脚本临时镜像**挂载并清半成品;`verify` 不重试。

### plugins/ —— 插件打包

| 脚本 | 一句话职责 |
|---|---|
| `package_plugin.sh` | 外部二进制插件统一构建、多架构落盘(`plugins/<name>/bin/<triple>/`)与单平台包打包核心(支持 `--from-target-dir`) |
| `build_computer_use_plugin.sh` / `build_git_tools_plugin.sh` / `build_kms_plugin.sh` / `build_shell_plugin.sh` | 调 `package_plugin.sh` 构建对应插件(`computer-use` 开 `--features real`),透传 `--fast` / `--target` / `--package` |
| `build_memory_distill_plugin.sh` | 构建 `memory-distill` 二进制(`llama-cpp-2` GPU、Linux `--static-stdcxx`、多架构 `bin/<triple>/`) |
| `build_browser_plugin.sh` | 构建浏览器接口 shim(`zhuye-browser-server`,不含第三方实现) |
| `build_code_search_plugin.sh` | 构建代码索引 shim(`zhuye-code-search-server`,支持 `--coidx-bin-dir` 原子捆绑) |
| `build_plugin_demo_wasm.sh` | 构建 `plugins/plugin-demo` 的 Rust WASM 样例(独立项目,需先 `rustup target add wasm32-wasip2`) |

- 改插件源码后必须**重跑构建脚本并 reinstall**(「安装是缓存复制」模型)。**外部二进制拷贝必须原子替换**(临时名 + `mv`,见 `build_browser_plugin.sh` `install_copy`),避免 macOS 原地 `cp` 覆写触发 ad-hoc 签名失效被 SIGKILL。

### release/ —— 发布与预检

| 脚本 | 一句话职责 |
|---|---|
| `release_sdk.sh` | SDK 发布辅助:`check` / `check_docs` / `bump` / `tag`(`tag` 已接入本地与远端全绿门禁) |
| `create_tag.sh` | 两段式严谨发版:`--prepare`(本地终检+bump+推 main,支持 `--dispatch` / `--watch`)/ `--status`(支持 `--watch`)/ `--tag`(同 SHA 演练全绿后打 tag) |
| `workflow.sh` | 直选式顺序测试工作台(选 `[1-9]` 直接执行预设方案,免传参数,支持 `--once` / `--all`),发版打 Tag 走独立 `create_tag.sh` |
| `verify_all.sh` | 多系统 GitHub Actions 本地全量顺序预检:`static` → `host-rust` → `host-e2e` → `macos-pkg` → `linux-x64` → `windows-xwin` → `linux-arm64`(可选) → `nightly` → `artifacts-verify`,支持 `--from` / `--only` / `--skip` / `--ci-only` / `--keep-going` / `--dry-run` |
| `release_preflight.sh` | 发版前本地终检入口(`--fast` 秒级静态 / 默认含 clippy+Windows check / `--full` 含真二进制全量;支持 `--docker` / `--docker-full` 联动跨平台容器检查) |
| `docker_ci.sh` | 本仓跨平台 Docker 容器底座入口(Kiri + `docker/`;`build-image` / `check`(`--mode quick\|full`、`--arch amd64\|arm64`)/ `pkg` / `exec` / `shell` / `gc`) |
| `ci_dispatch.sh` | 手动触发本仓 GitHub Actions 预演(`--ref develop\|main`、`--with-release`、`--watch`、`--timeout`、`--dry-run`)并聚合校验运行结论 |
| `check_release_ready.py` | 校验本地版本与当前 commit 远端 `CI` / `docs-gate` / `release` / `release-sdks` 演练全绿状态 |
| `git_pre_push_tag_gate.sh` | Git `pre-push` 发布 tag 专属守卫(普通分支零开销放行,推发布 tag 时自动拦截未演练提交;`--install` 安装) |
| `gen_release_notes.py` | 扫描资产与 `plugins/catalog.toml` 生成 Release 分类下载矩阵(`main` / `plugin` 双模式,缺包 fail-closed) |
| `sync_plugin_tables.py` | 以 `plugins/catalog.toml` + `plugins/*/plugin.toml` 为 SSOT 同步/校验 16 个锚点块(`--check` / `--require-latest`) |

- **版本四处同步**:`Cargo.toml`、`sdks/python/pyproject.toml`、`sdks/python/zhuye/__init__.py`、`sdks/typescript/package.json`。
- `check_docs` 校验 `Op` 全集同步(规则见 [crates/protocol/protocol/AGENTS.md](../crates/protocol/protocol/AGENTS.md))。`release.yml` 与 `release-sdks.yml` 演练仅每晚定时(UTC 19:00/19:45)及 main 手动触发(共用 `shared-key: release-cli` 缓存,总上限 10 GB),打 `v*` tag 触发公开发布。**测试阶段严禁跑 `release_sdk.sh tag` 或 `create_tag.sh`。**

### smoke/ —— 冒烟与端到端

| 脚本 | 一句话职责 |
|---|---|
| `e2e.sh` | 12 步烟测:构建 + 文档 + examples + headless + 全量测试 + clippy/fmt(步骤计数以脚本内 `step "N/12 ..."` 为准) |
| `sdk_smoke.sh` | Python / TS SDK 对真实 `zhuye serve` 二进制的离线冒烟(整体 `ZHUYE_HOME` 沙箱) |
| `full_link.sh` | 全链路集成测试(mock LLM,贯通完整引擎链路,整脚本 `ZHUYE_HOME` 沙箱) |
| `discussion_smoke.sh` | 真实 LLM 的 discussion 编排冒烟(用真实配置目录鉴权,**不隔离**,严禁冒充 mock 结果) |

- **数据目录隔离契约**:跑 mock 引擎进程(example/`exec`/`serve`)必须将 `ZHUYE_HOME` 指向一次性临时目录(`mktemp -d` + trap 清理),防止向 `$HOME/.zhuye/sessions/` 写入空壳会话污染桌面列表;不能全局 export 时参见 `e2e.sh` 头注。

### models/ —— 免费模型与网关

| 脚本 | 一句话职责 |
|---|---|
| `ofm_gateway.sh` | 本地免费模型网关启停助手(**禁 `npm install`**) |
| `free_model_practice.sh` | 免费模型横向对比演练 |
| `download_lfm_model.sh` | 显式下载推荐 `LFM2.5-350M-GGUF` 权重到 `~/.zhuye/models/` 并打印配置片段 |
| `fetch-models-dev.sh` | 拉取 models.dev 原始 api.json 生成 `crates/abilities/llm/assets/api.json.gz` + `.meta`(聚合由 `crates/abilities/llm/src/models_dev.rs` 加载期完成) |

### checks/ —— 文档、协议与依赖门禁

| 脚本 | 一句话职责 |
|---|---|
| `check_agents_map.py` | AGENTS 地图、治理文档链接、行数预算、路径断言与映射表 CI 门禁(进 `docs-gate.yml`) |
| `check_stale_doc_phrases.py` | 作废说法门禁:扫描现状文档是否残留 `STALE_PHRASES`(进 `docs-gate.yml`) |
| `check_protocol_counts.py` | 协议变体计数门禁:按 `check_docs` 同口径从源码提取 `Op` / `EventMsg` 全集数,核对正式文档里的计数表述(进 `docs-gate.yml`) |
| `protocol_shape.py` | 协议形状快照与冻结守卫:`--write` 生成 / `--check` 校验 `tests/contracts/protocol_shape.json`(删变体 / 删改字段 / 改类型 / 新增必填即红);`diff <旧> <新>` 输出跨版本接线差异(进 `docs-gate.yml`) |
| `check_brand_names.py` | 品牌名手动扫描(工作树 + 提交历史;豁免须窄至 `EXEMPT_PATTERNS` 与 `EXEMPT_SCOPED_PATTERNS`,2026-12-13 起移出 CI/e2e 非门禁) |
| `check_prompt_sources.py` | 对比固定版与上游提示词分支(读取 `crates/abilities/prompt/prompts/sources.json`,由 `.github/workflows/prompt-sources.yml` 定期产出审核报告) |
| `export_dependency_mirror.py` | 嵌套 workspace 依赖镜像:导出可直接粘贴到下游根 `Cargo.toml` 的 `[workspace.dependencies]` / `[workspace.lints]` 块(`--prefix zhuye-agent/` 改写 path);`--check <下游根>` 做语义级奇偶(缺键 / 版本与 features 漂移 / 别名指向 / lints / 被继承的 `workspace.package` 字段),供 CLI / Desktop / Flow 升级 `zhuye-agent` 时统一调用 |

### bench/ —— 性能基准

| 脚本 | 一句话职责 |
|---|---|
| `bench.sh` → `bench.py` | 性能基线采样(隔离 mock 会话的冷启动 / 首事件 / 首文本 / 耗时 / 峰值 RSS;改口径需附基线对比) |

### dev/ —— 开发辅助

| 条目 | 一句话职责 |
|---|---|
| `ime-test/` | 非脚本开发辅助(独立 Rust 小程序,不进 workspace,排查中文 IME 终端 panic) |

## 调用链与耦合契约

- **三层编排链(全图无环)**:`workflow.sh` → `verify_all.sh` → { `release_preflight.sh` · `release_sdk.sh check` · `docker_ci.sh` · `dist/build.sh` · `plugins/` 打包 · `bench/bench.sh` };`release_preflight.sh --docker*` 联动 `docker_ci.sh`;`create_tag.sh` 与 `release_sdk.sh tag` 共用 `release_preflight.sh` + `check_release_ready.py`;pre-push hook → `git_pre_push_tag_gate.sh`。
- **高入边脚本(改动前先查调用方)**:`package_plugin.sh`(7)、`release_preflight.sh`(5)、`sync_plugin_tables.py`(4+docs-gate)、`docker_ci.sh`(3)、`release_sdk.sh`(3+docs-gate)、`check_release_ready.py`(3+`.git/hooks/pre-push`)、`build.sh`(3+Makefile)。
- **docs-gate 五件套三处同步**:checks/ 门禁清单在 `release_preflight.sh`、`docker_ci.sh`(容器内段)与 `.github/workflows/docs-gate.yml` 各有一份等价拷贝,增删门禁脚本须三处同步。
- **外部硬路径(移动/改名前必查)**:Makefile、7 个 workflow、`plugins/catalog.toml` 的 `build_script`、`tests/` 下 `test_verify_scripts.py`(Twin Guard 正则)/`test_release_gate.py`/`test_release_catalog.py`/`test_bench.py`/`test_protocol_contract.py`/`test_dependency_mirror.py`/`test_registry.py`、crates 内用户可见指路文案(code-search / memory-distill / plugin loader / wasm)、`.git/hooks/pre-push`(改后需重装)。
- **cwd 契约**:全部脚本自定位仓库根,任意 cwd 可运行;仅 usage 示例与失败续跑提示假设 cwd=仓库根。

## 禁止事项

- **不新增会改宿主状态的隐式操作**(`npm install`、`cargo install`、写全局配置);**新增脚本必须登记进所属子目录表**。
- **移动 / 改名 / 增删门禁脚本前,必须按「调用链与耦合契约」同步全部调用点、workflow、tests 硬路径与 `catalog.toml`**,改完跑 `release_preflight.sh --fast` 验证。
- 测试阶段严禁跑 `release_sdk.sh tag` / `create_tag.sh`,严禁提交 `dist/` 或通过放宽冒烟断言换绿。

## 深入阅读

- [docs/development/release.md](../docs/development/release.md) · [docs/development/development.md](../docs/development/development.md) · [docs/plugins/dev-guide.md](../docs/plugins/dev-guide.md) · [docs/guides/cli.md](../docs/guides/cli.md)
