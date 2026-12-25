**何时读我**:你要新增 / 修改插件 manifest 字段、插件安装与卸载流程、插件能力(命令 / agent / hook / skill / MCP / WASM)的扫描与挂载时,先读本篇。

# plugin —— 插件 manifest、lifecycle 与能力 loader

## 本 crate 是什么

插件全生命周期:manifest 解析与校验、安装与卸载、状态记账、能力扫描与挂载、marketplace 拉取、以及 Plugin v2 双轨运行时托管(`RuntimePlugin` 进程内有状态插件、`user_config` 默认值与约束解析、`PromptSectionContributor` 冻结/动态段、`LlmTrafficTransform` 双向流量管道、`PluginUiHints` 受控插槽与 `SessionPluginGeneration` 会话代际隔离热重载)。
运行时装配入口在 `src/runtime.rs`(`bootstrap_plugins_v2` / 兼容旧 `bootstrap_plugins` 启动期挂载,`reload_plugins_v2` / `reload_plugins` 配置变更与禁启用 diff 热重载),exec / serve / 门面 Builder / Python 绑定共用这一套入口。

## 本地契约

### 1. manifest schema 的唯一权威在 `src/manifest.rs`

- manifest 字段与嵌套结构(`PluginManifest`、`PluginDependency`、`McpServerSpec`、`SkillSpec`、`WasmToolSpec`、`UserConfigOption`、`PluginUiHints`)都在 `src/manifest.rs` 定义;新增字段在此加,并同步 `docs/plugins/dev-guide.md`。
- **未知字段当前不校验**:本 crate 没有启用 `deny_unknown_fields`,顶层与嵌套对象(`userConfig` / `mcpServers` 等)的未知键都会被 serde 静默丢弃,键名写错不报错、只会**静默失效**(manifest 模块头已按此真值书写,写文档时不要把它写成「嵌套 strict、设计如此」。)
- 依赖声明 `dependencies` 支持三种字面量形态,版本后缀会被剥离;解析与环检测由 `dependency.rs` 负责。
- `user_config` 已由 `src/config_resolver.rs` 打通:`resolve_plugin_config` 按清单声明为 `[plugins.config.<name>]` 注入 `default`、校验 `required`/`type`/`min`/`max`/`multiple` 并透过 `loader::register_with_config` 传给 MCP Server(`ZHUYE_PLUGIN_CONFIG_JSON`)、`ShellHook`(`ZHUYE_PLUGIN_CONFIG_JSON`)、WASM `@0.2.0`/`@0.3.0`(`host-context::get-config`)与 `RuntimePlugin::mount`；WASM 签名校验(`trust_mode`)、受控 `host-http` 域名交集与可选原子持久化 KV 由 `WasmHostPolicy`（来源 `[plugins.wasm]`）统一注入 `LoaderRegistries`，同时支持挂载 `[[prompt_contributors]]` 贡献器。
- `PluginManifest::validate_dir` / `validate_fields` 提供严格静态校验（识别未知键、越界路径、重复 `ui_hints` id 与默认值越界），配合 `zhuye plugin validate` 与 `zhuye plugin new` 脚手架使用（运行时反序列化仍保持宽容兼容）。
- 进程内有状态插件统一接口在 `src/native.rs`(`RuntimePlugin`、`RuntimePluginMetadata`、`PluginMountContext`、`PluginContributions`、`PluginToolTrust`、`PromptSectionContributor`、`LlmTrafficTransform`、`InteractionSource`、`GoalSnapshotSource`、`PromptCacheInvalidator`、`SessionTurnListener` 与 `OpHandler`),支持 `version()`/`description()`/`dependencies()` 拓扑序挂载与 `config_schema()` 校验，以及托管 `commands`（含 `inline_body`）/ `skills` / `subagents` 自动清理。
- `PluginRuntime` 维护 `SessionPluginGeneration` 会话代际状态：存在在途回合且使用 `PluginReloadMode::DeferredForActiveSessions` 时延后热重载至全员空闲后原子切换，`unmount_runtime_plugin` 时同步清理提示词工具描述覆写并触发 `PromptCacheInvalidator`，并通过 `SharedPromptSectionsSink` / `SharedTrafficTransformsSink` / `SharedOpHandlersSink` / `SharedTurnListenersSink` 同步挂载结果到 `core`。

### 2. 安装模型 = 缓存复制,不是链接也不是增量同步

- `install_local` 的流程:若传入 `.tar.gz`/`.tgz` 压缩归档，先防 zip-slip / 拒绝软硬链接安全解包并恢复 `bin/` 可执行位，再定位唯一插件根目录 → 找 manifest → 解析 → 构造 id 与版本 → 检查已装 → `copy_dir_all` 复制到 cache 目录(`<root>/cache/<marketplace>/<plugin>/<version>/`)→ 写 `installed_plugins.json` 条目。
- 插件二进制命令解析（`capabilities::resolve_plugin_bin_command`）：展开 `${PLUGIN_ROOT}` / `${PLUGIN_TARGET}` / `${PLUGIN_PLATFORM}` / `${PLUGIN_EXE}` 后，当声明为 `${PLUGIN_ROOT}/bin/<name>` 时优先按宿主 `bin/<target-triple>/`、其次 `bin/<platform-slug>/` 探测可执行文件，再回退扁平 `bin/`（自动补齐 Windows `.exe`），支持单包与多架构聚合包共存；`build_mcp_server_config` 并在未显式设 `ZHUYE_HOME` 时注入宿主 `zhuye_fs::data_dir()` 防止 Windows MCP 子进程落到 `%TEMP%`。
- 插件版本只能是安全的单一路径段；安装和卸载都拒绝沿缓存符号链接或异常状态路径操作用户目录。
- **装完就是一份独立副本**:改源目录不会反映到已装的插件上,**迭代插件必须 reinstall**。
- 同 `(id, scope)` 重复安装 → `PluginError::AlreadyInstalled`(报错文案「插件已安装」);cache 目录已存在 → `PluginError::InstallDirConflict`。
- marketplace 的 git fetcher 在目标目录已存在时先删后 clone(简化 reinstall 路径);远端参数会校验,拒绝以 `-` 开头的值(否则会被 git 当成选项执行任意命令)。
- 插件状态三文件的关系(装了什么 / 启用什么 / 企业 pin)见 [crates/resources/AGENTS.md](../AGENTS.md)。

### 3. 扫描与挂载分离

- `capabilities::scan_all` 是纯函数:只扫不挂,返回 `LoadedPlugin`(按类别分组)与一组 `CapabilityError`;其中 `agents` 会保留 frontmatter 后的 Markdown 正文供 `parse_agent_frontmatter` 优先作为 `system_prompt`(正文为空时才回退 `description`)。
- `runtime::sync_v2` 合并工作区 `.zhuye/settings.toml` `[plugins]` 后统一驱动磁盘插件与进程内 `RuntimePlugin`，且只把真正 `enable_one` 成功的插件登记进 `enabled`,失败项不写入集合以免同配置重载无法重试;`DepResolver::resolve_node` 在任意前置依赖缺失、循环或安装失败时拒绝继续安装父插件。
- `loader::register` / `loader::unregister` 负责真接到各 registry(工具 / hook / MCP / 技能 / 子代理 / 命令表)。WASM hook 路径允许加载时展开的插件根内绝对路径与相对路径，挂载前仍校验根目录边界并拒绝回溯与软链越界。
- 能力类别共六类:五个 loader 文件(`capabilities/agents.rs`、`commands.rs`、`hooks.rs`、`mcp.rs`、`skills.rs`)+ WASM 组件工具(manifest `[[wasm_tools]]`,扫描在 `capabilities/mod.rs`,进程内实例化在 `loader.rs`;未启用 `wasm` feature 时跳过并告警)。

### 4. 门控型与内置默认 bundled 插件的判定单一事实源在 `src/bundled.rs`

- 门控型(根 AGENTS.md 形态判断决策矩阵第三行):能力本体留引擎 crate,注册与否由插件启用状态决定 —— 用于「默认开启且必须保持原工具名 / 审批 / 行为」的能力(外部用法零影响)。
- `bundled_plugin_enabled_with_profile(name, profile, enabled, disabled)`(兼容旧封装 `bundled_plugin_enabled`):显式禁用 > 显式启用 > `PluginProfile::Pure` 关闭非白名单默认插件 > `BUNDLED_PLUGIN_DEFAULTS`(共 24 项，含默认开启的 `plan-mode`、`goal-mode`、`smart-prompt` 与 `notes-recall`) 默认开关;`bundled_tool_gates_with_profile(profile, enabled, disabled)` 是「插件名 → builtin 工具门」映射的**唯一维护处**,新增门控插件时同步默认表与该函数。
- 判定不依赖插件安装(纯名字比对，支持 bare 名与 `@builtin` 后缀)；门控工具门不热重载，`RuntimePlugin` 支持 `[plugins]` 热重挂。

### 5. 远程插件安装必须经过校验和

- `release::install_from_release` 是 Release 直装的唯一入口（默认指向 `Asketisch/ZhuYe-Plugins`）。未显式传 `--tag` 时优先查询 `catalog` Release 中的 `plugins-index.json`，校对 `hosts` 含 `"cli"`、将目录名（如 `plugin-demo`）规范化为 manifest `name`（`demo`）并拒绝 `release_tag` 为空的内置占位（提示改用 `zhuye plugin enable`）或未收录条目，仅在远端无 `catalog` 时回退 `/releases/latest`。资产名按 `zhuye-plugin-<name>-<ver>-<triple>.tar.gz` 解析(`parse_plugin_asset` 以已知架构段或 `"any"` 定位 triple 起点,版本段可含 `-beta.1`),有正式版时只在正式版里择优;附件流式落临时文件(`MAX_ASSET_BYTES` 限长),**必须**对照同一 Release 的 `SHA256SUMS.txt` 校验,缺清单 / 缺条目 / 摘要不一致一律拒绝,且不触碰插件缓存与 `installed_plugins.json`。摘要不一致返回结构化 `PluginError::ChecksumMismatch`,CLI 据此补可行动指引。
- 校验通过的归档摘要经 `PluginManager::record_checksum` 写入 `InstallationEntry.checksum_sha256`（provenance），同时经 `integrity::compute_plugin_dir_sha256` + `record_dir_checksum` 写入解包目录确定性摘要 `dir_checksum_sha256`；本地安装（`install_local_dir`）同样写入 `dir_checksum_sha256`（`checksum_sha256` 保持 `None`）。`enable_one` 加载期重算比对 `dir_checksum_sha256`，不一致或含符号链接即 fail-closed 拒绝启用；历史无摘要条目首次加载时 TOFU 回填基线摘要并打 `warn` 日志，此后篡改即拒载。安装与加载期额外调用 `PluginManifest::warn_issues_from_path` 输出未知键/静态问题告警（非阻断）。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/manifest.rs` | manifest schema 唯一权威 |
| `src/identifier.rs` | `PluginId` / `MarketplaceName` 标识符 |
| `src/release.rs` | GitHub Release 插件资产直装:资产名解析与择优(正式版优先)、限长下载、按 `SHA256SUMS.txt` 强制校验、摘要经 `PluginManager::record_checksum` 入账 |
| `src/bundled.rs` | 门控型 / 默认开关 bundled 插件判定与工具门构造(单一事实源,含 `model-routing` / `smart-switch` / `background-watch` / 扩展内建插件套件默认开启) |
| `src/privacy_masking.rs` | `privacy-masking` 默认插件（可逆密钥/PII 出站脱敏 + 流式与工具参数还原 + 审计计数;`safe_markers` 承载 `[sanitize].marker`,自定义标记不被二次掩码) |
| `src/spill_locator.rs` | `spill-locator` 默认插件（`fetch_artifact` 按线程作用域读取溢出工件） |
| `src/skill_curator.rs` | `skill-curator` 默认插件（`skills-candidates/` 隔离区暂存与审批晋升） |
| `src/turn_meter.rs` | `turn-meter` 默认插件（`DynamicReminder` 回合上下文计量提醒） |
| `src/harness_profile.rs` | `harness-profile` 默认插件（`balanced` / `minimal` 核心覆盖 / `strict` 工具门控） |
| `src/code_mode.rs` | `code-mode` 默认插件（受限脚本 VM 与会话 KV 编排，走完整工具执行队列） |
| `src/config_resolver.rs` | `user_config` 默认值注入、类型/范围校验与敏感字段脱敏 |
| `src/native.rs` | 轨道一 `RuntimePlugin` / `PromptSectionContributor` / `LlmTrafficTransform` / `PluginToolTrust` 契约 |
| `src/manager/mod.rs` | 安装 / 卸载与状态记账 |
| `src/state.rs` | 持久化状态模型与 scope |
| `src/capabilities/` | 五类能力的纯函数扫描器 |
| `src/commands_registry.rs` | 插件与用户级 slash 命令注册表(`register_user_dirs` 按目录顺序去重合并、前置优先)与展开 |
| `src/loader.rs` | 扫描结果 → 各 registry 的挂载 / 反挂(`register_with_config` 注入配置与共享 KV) |
| `src/runtime.rs` | 启动期装配(`bootstrap_plugins_v2`)、热重挂(`reload_plugins_v2`)与后台协程取消 |
| `src/marketplace/` | marketplace 拉取(多种 source) |

## 禁止事项

- 不得新增 manifest 字段到别处 —— 只在 `src/manifest.rs` 定义。
- 不得假设未知字段会报错(当前会被静默丢弃)。
- 不得在安装流程里引入符号链接或增量同步语义 —— 安装就是缓存复制。
- 不得让 loader 直接调用各 registry —— 扫描归扫描,挂载归 `loader::register`。

## 深入阅读

- [docs/plugins/dev-guide.md](../../../docs/plugins/dev-guide.md) —— manifest 字段表、目录布局、hook / 命令 / agent 写法
- [docs/plugins/overview.md](../../../docs/plugins/overview.md) —— 插件体系总览与生命周期
- [docs/plugins/marketplace.md](../../../docs/plugins/marketplace.md) —— marketplace 清单与拉取
- [crates/resources/AGENTS.md](../AGENTS.md) —— 资源层的定位与本层通用规则
