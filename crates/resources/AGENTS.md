**何时读我**:你要改动本层的任何 crate(配置 / 权限 / 插件 / 持久化 / 审计 / 密钥 / 文件原语 / 代码搜索 / WASM 宿主),或要弄清「用户数据目录、配置文件、插件状态分别由谁定义」时,先读本篇;改单个 crate 前再进入该 crate 的独立篇。

# crates/resources —— 资源层

## 本层是什么

资源层:提供**宿主环境相关的落地能力** —— 读配置、管权限、装插件、持久化 rollout、记审计与遥测、加密密钥、操作文件、跑 git 能力、跑 tree-sitter 代码搜索、托管 WASM 组件。
本层不决定「何时调用」这些能力,调用时机由 `crates/runtime/` 与 `crates/orchestration/` 负责。

## crate 速览

| crate | 一句话职责 | 本地契约在哪 |
|---|---|---|
| `config` | 统一 TOML 配置加载与热重载 | 并入本篇 |
| `permissions` | 持久化工具权限规则、审批 resolver 与命令语义分类(`CommandSemantics`) | 并入本篇 |
| `plugin` | 插件 manifest、lifecycle 与能力 loader | [plugin/](plugin/AGENTS.md) |
| `rollout` | SQLite WAL + BlobStore 无损持久化与 JSONL 兼容全分片无损轮转 / 脱敏 | 并入本篇 |
| `telemetry` | 本地 Langfuse 式日志(两层 JSONL) | 并入本篇 |
| `sandbox` | OS 级沙箱(Seatbelt / Landlock) | 并入本篇 |
| `audit` | 审计语义日志(区别于可观测性) | 并入本篇 |
| `secrets` | 密钥加密存储 | 并入本篇 |
| `fs` | 共享文件原语(原子写等) | 并入本篇 |
| `git` | git 能力族(checkpoint / 探测 / 有界命令) | 并入本篇 |
| `ast` | tree-sitter 代码搜索与重写工具 | 并入本篇 |
| `wasm` | WASM 组件插件宿主(wasmtime 组件模型) | 并入本篇 |

「并入本篇」= 该 crate 规模不足以独立成篇,它的本地契约留在本篇(见下方通用规则)。

## 层内依赖方向

- `fs` 是本层最底座,无层内依赖;`permissions`、`rollout` 依赖它。
- `config` 依赖 `fs` 与 `permissions`;`telemetry` 依赖 `config`。
- `sandbox`、`secrets`、`git` 无层内依赖,是可直接被上层调用的独立能力。
- 跨层依赖是**允许且已知**的:`ast` 依赖 `tools`、`wasm` 依赖 `hooks` 与 `tools`、`plugin` 依赖工具 / hook / 技能 / 子代理等能力 crate;同时 abilities 层的多个 crate 也依赖本层(配置解析与文件原语)。**两个方向都存在,成环要按 crate 对判断** —— 见下方「跨层边界」。

## 跨层边界

- 本层不定义公共协议:`Submission` / `Op` / `EventMsg` / `Item` 一律在 `protocol`。
- 本层不编排会话:工具调用顺序、hook 派发时机由 `crates/runtime/` 决定。
- **跨层方向不是单向的**:abilities 层也依赖本层的 `config` / `fs` / `git` / `permissions` / `rollout` / `sandbox`。所以成环风险**必须按 crate 对判断,不能按层判断**:
  - `ast` 依赖 `tools` → **`tools` 不得依赖 `ast`**;AST 工具以调用方注入方式进入工具层。
  - `plugin` 依赖 `tools` / `hooks` → **`tools` 与 `hooks` 不得依赖 `plugin`**。
  - `wasm` 依赖 `tools` / `hooks` → 同上约束。
- macOS Seatbelt profile 以随机路径独占创建,避免强杀残留与重用的 PID 冲突;写入失败由临时文件句柄清理,成功后由执行方清理。
- `[tool_journal].strict` 默认关闭；`JsonlRolloutWriter`、`SqliteRolloutRecorder` 与默认 `HybridRolloutRecorder` 均实现 `supports_strict_tool_journal()`（返回前分别刷出不轮转 `.tool-journal` 或提交 SQLite WAL 事务），可用于严格开始记录，不承诺断电持久性；账本随 rewind 截断或重放跳过损坏 UTF-8 行，主文件与账本续写时补齐尾行分隔符。
- `JsonlRolloutWriter` 现已完整实现 `save_pending_interaction` / `mark_interaction_resolved` / `load_pending_interactions`（通过回放 JSONL `InteractionRequest` 与 `InteractionResolution` 记录折叠得出未决集合），消除与 `SqliteRolloutRecorder` 的挂起交互能力差异。
- `telemetry` `MAX_ROTATED_FILES` 为 `10`；`list_model_io_files` 剔除 `.<digits>` 轮转后缀并按真实 `session_id` 聚合去重，`read_session_model_io` 汇总全部分片与活跃文件；`ActivityEvent` 携带可选 `call_id` 与 `tool_name` 成对关联 `ToolCallBegin` / `ToolCallEnd`。
- 会话搜索逐行扫描并在达到命中上限后停止;大小写转换后的匹配偏移须映射回原文字符边界,避免 Unicode 扩展导致摘要错位或崩溃。
- JSONL recorder 的增量回放只在会话路径集合不变、文件长度不减、已缓存字节前缀哈希一致时复用记录;rewind、轮转或外部改写会回退到全量回放。
- `[turn_scheduling].serial` 默认关闭,由会话创建入口读取;变更只影响新建会话。
- `[task_budget]` 默认缺席,由入口转换为每个根回合的任务树预算参数。
- 遥测远程导出与本地日志使用同一脱敏和截断配置；审批活动摘要不记录工具参数或审批预览。
- 插件安装版本必须是单一路径段，卸载只清理受管理的预期缓存路径。
- checkpoint 回退前核对目标树与忽略文件，发现文件或目录冲突时拒绝 reset，避免覆盖快照未保护的数据。
- CoW 路径判断拒绝父目录段，解析现存祖先和符号链接；根不存在或路径无法解析时拒绝。该快照判断不能代替使用固定句柄安全打开文件；两侧新增同路径也应报告合并冲突。
- 命令凭据 provider 区分未找到与命令失败，删除链尝试所有来源后报告失败；需要模板的写入预设通过 stdin 传递密钥，不在进程参数中暴露。
- `secrets` 测试模块里凡 spawn 子进程的用例全程持有进程内 `SPAWN_LOCK`(`provider.rs` tests,入口 `spawn_guard()`):Linux 上并发 spawn 会在 clone 瞬间复制 fd 表,「写脚本 → 执行」类用例并行时会偶发 `ETXTBSY`,命令被误判为不可用(v0.1.19 的 Linux CI 曾因此红)。新增 spawn 类用例必须取这把锁,否则与持锁用例之间仍留有竞争窗口。
- `[provenance].mode` 默认 observe,显式值只接受 off / observe / enforce,会话启动遇到未知值时拒绝加载;`[dynamic_context].enabled` 默认 false,均由会话创建入口读取。

## 本层通用规则

1. **数据目录只有一个解析点** —— 用户数据目录由 `zhuye_fs::data_dir()` 解析:优先取环境变量 `ZHUYE_HOME`(非空),否则取 `HOME`,再兜底为 `~/.zhuye`;解析逻辑集中在 `resolve_data_dir` 一个函数里。新增需要落盘的资源一律用它取根目录,**不要在别处自己拼 `~/.zhuye`**。(fs 无独立篇,故留在本篇)
2. **写文件走原子替换** —— 需要「完整内容替换式写入」的地方统一走 `fs` 的原子写:先写同目录临时文件再 rename,写入任一步失败保留原文件、临时文件不残留;目标是 symlink 时写它指向的真实目标而非替换链接本身,只读目标直接拒绝。**不要引入第二份「原子写」实现**。
3. **配置 schema 只有一个定义处** —— 配置字段结构集中在 `config` 的 `schema/` 子模块;新增或改动配置段时,schema 与 `docs/guides/configuration.md` 同步更新,不要在消费 crate 里另写一份解析逻辑。(config 无独立篇,故留在本篇)
4. **插件状态三文件各司其职** —— `installed_plugins.json` 描述「装了什么」(插件 cache 目录内),`~/.zhuye/config.toml` 的 `enabled_plugins` 描述「启用什么」,`~/.zhuye/managed-settings.json` 由企业策略 pin 住不可改的 managed 插件;三者不一致时报配置漂移。插件自身契约见 [plugin/](plugin/AGENTS.md)。
5. **skill 扫描目录清单只有一个定义处** —— `config/src/paths.rs::default_skill_dirs` 是 skill 目录链(`.zhuye/skills` ×2 + 业界通用 `.agents/skills` ×2,顺序即同名优先级)的唯一出口:两处 bootstrap(exec / m4)与 GUI 列表命令都消费它,不要在消费方自拼 skill 目录名。`.agents/skills` 是外部生态通用目录(非烛夜私有),故不走 `ZHUYE_HOME` 重定向；隔离候选区目录由 `default_skill_candidates_dir` 返回(`skills-candidates/`)，严禁纳入 `default_skill_dirs` 自动激活。
6. **shell 放行规则不能解释动态语法** —— `permissions` 的 shell glob 命中含展开、重定向或其他未解析语法的命令时,将 Allow 降为 Ask;默认策略仍使 Deny 优先。不得将 glob 命中当作 shell 语义解析。
7. **只读命令分类必须保守** —— 支持脚本执行、网络写入或文件输出的程序与参数不得自动放行；`find`、`sort`、`rg`、`diff`、Git 和接口请求的副作用选项必须按具体参数检查。

8. **实验特性门控** —— `permissions` (`safety`)、`rollout` (`artifacts`/`session_store`)、`config` (`flags`)、`sandbox` (`cow`) 的零调用方前瞻模块统一收敛在 `#[cfg(feature = "experimental")]` 下,默认构建保持精简,改动时需同步跑 `--features experimental`。（`sandbox` 的 `egress`/`windows`/`windows_ffi` 已作为常驻模块导出）。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `fs/src/lib.rs` | 数据目录解析与原子写实现 |
| `permissions/src/command_semantics.rs` | Bash 命令分类单一事实源(`CommandSemantics`:只读/风险/重定向/子命令解析,`hooks` 与 `tools` 共用) |
| `config/src/schema/mod.rs` | 配置数据结构定义处（配套 `config/src/schema/diff.rs` 的全量枚举 `ConfigSection` / `ConfigDiff` 与 `ZhuyeConfig::diff`；`config/src/schema/provider.rs` 的配额构造直接委托 `zhuye_llm::QuotaConfig`） |
| `config/src/schema/model_group.rs` | 模型组(`[[model_group]]`)schema:**唯一的模型接入单元**,组 id 即模型 spec 前缀与池名;`endpoint` 支持 openai / anthropic / ollama / google / cursor |
| `config/src/schema/legacy.rs` | v1 固定接入段(`[anthropic]` / `[openai]` / `[ollama]`)schema:仅用于读入旧配置并迁移,不参与序列化 |
| `config/src/load.rs` | 配置加载 + **v1→v2 迁移**(旧固定段 → 等价模型组,幂等;`load_from_str` / `load_from_file` / `load_default` 全跑迁移) |
| `config/src/watch.rs` | 配置热重载监听(`spawn_with_overlay` 把 CLI 覆盖如 `--disable-plugin` 叠加到重载结果,防被磁盘配置冲掉) |
| `config/src/builder/` | 配置 → ModelRegistry 的装配(只认模型组,池名 = 组 id;`pools.rs` 建池含 `CursorClient`、`oauth_resolver.rs` + `oauth_providers.rs` 解析 `secret://` / OpenAI ChatGPT / Copilot / MiniMax / 小米 MiMo / Cursor 凭据 + `shapes.rs` MCP/LSP 形状;非法/重复组 id warn 跳过) |
| `secrets/src/oauth.rs` | OAuth 凭据加密负载(`OAuthSecretPayload` / `OAuthSecretKind`)与 `secret://<key>` URI 存取、跨进程锁命名与删除 |
| `config/src/migration.rs` | v1→v2 迁移:旧固定段(`[anthropic]`/`[openai]`/`[ollama]`)→ 等价模型组,`[active].provider` → `[active].group`,`[subagent_providers]` → `[subagent_models]`;幂等 |
| `plugin/src/manager/mod.rs` | 插件安装 / 卸载与状态记账 |
| `rollout/src/sqlite_store.rs` | `HybridRolloutRecorder` 默认双写（SQLite WAL + `BlobStore` 大载荷外置 + JSONL 兼容镜像与轮转） |
| `rollout/src/index/mod.rs` | 会话索引:`list_sessions` 读取每文件并单次解析聚合标题、用量和消息数,按 session 去重;首行非 SessionMeta 时在前缀窗口与轮转副本中恢复。`message_count` 把同回合同角色的增量落盘分片计为一条消息 |
| `rollout/src/index/stats.rs` | 会话统计聚合(总量 + 按模型拆分 + 缓存分段)。聚合 `TokenCount` 时用 `TokenUsage::repair_unfolded_cache_segments` 兼容旧口径记录(未折入缓存分段 → 补齐并重算 total;幂等),保证缓存命中率不 > 100% |
| `sandbox/src/os_sandbox.rs` | OS 沙箱(Seatbelt / Landlock):Seatbelt 限写并拒绝敏感读,关网时仍放行 localhost 与 Unix socket;Linux Landlock ABI v3 限写和截断但不限制敏感读,默认经 seccomp 禁止套接字连接,只要沙箱启用安装失败即拒绝执行(不受 strict 和网络开关影响)。状态报告须区分后端及不可用情况 |
| `sandbox/src/os_sandbox.rs`(敏感路径) | `path_protection_report()` 逐条给出受保护路径是否**真的**只读:可写根外 = 默认拒绝(`EnforcedByDefault`);可写根内 = macOS Seatbelt deny 规则(`Enforced`)/ Linux Landlock 无法撤销(`Unsupported` —— 规则按位合并,内核拒绝空掩码)。`strict_paths`(= `ZHUYE_SANDBOX_STRICT_PATHS=1`)时不可强制的显式要求会让 bash 失败关闭 |
| `sandbox/src/ip_safety.rs` | 跨 crate 复用的 SSRF IP/主机黑名单原语（含 NAT64 `64:ff9b::/96` 元数据地址检测），由 `egress_proxy` 与上层 `tools::builtins::web::url_safety` 共用 |
| `ast/src/lib.rs` | tree-sitter 代码搜索工具入口 |
| `wasm/src/lib.rs` | WASM 组件宿主入口（WIT 契约定义在 `wasm/wit/` 下 `@0.1.0`、`v0.2.0/` 与 `v0.3.0/` 含 KV/受控出站） |

## 深入阅读

- [docs/guides/configuration.md](../../docs/guides/configuration.md) —— 配置段与环境变量的完整说明
- [docs/plugins/overview.md](../../docs/plugins/overview.md) —— 插件体系总览
- [docs/plugins/dev-guide.md](../../docs/plugins/dev-guide.md) —— 插件开发指南
- [docs/subsystems/sandbox-and-permissions.md](../../docs/subsystems/sandbox-and-permissions.md) —— OS 沙箱、路径守卫与审批管线
- [docs/subsystems/plugin-runtime.md](../../docs/subsystems/plugin-runtime.md) —— Plugin v2 双轨运行时与热重载
- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) —— 全局分层与数据流
