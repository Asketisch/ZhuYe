# runtime 层 AGENTS.md

> **何时读我**：在 `crates/runtime/` 下工作——改 `AgentThread` / StateGraph 引擎、headless 与 serve 的装配、CLI 子命令分发、库门面的 re-export 面、或 PyO3 绑定时，读本篇。

## 层定位

仓库最顶的入口层：把下层的协议、能力、资源、编排、集成装配成**可运行的入口**（库门面 / headless 二进制 / 常驻 serve / CLI）。完整系统说明见 `docs/architecture/architecture.md` §1「框架边界与入口」与 §4「一轮执行与状态转移」。

## crate 速览

| crate | 一句话职责 | 本地契约在哪 |
|-------|-----------|-----------|
| `zhuye-core` | `AgentThread`（含 `nested_tool_executor` / `spill_registry`） + 4 节点 StateGraph 引擎、回合级上下文与事件发射 | [zhuye-core/AGENTS.md](zhuye-core/AGENTS.md) |
| `zhuye-session` | `zhuye` 与 `zhuye-exec` 的共享会话装配层：M4 引导、共享扩展工具(`cron`/`memory`/`preference`/`queue`)、事件驱动 `queue_driver`、Bundled 插件与扩展接线(`extensions` + `plugins::default_runtime_plugins` 唯一 16 项内置插件清单 + `bundled_plugins/` 中的 `plan-mode`/`goal-mode`/`smart-prompt`/`deliverables`/`btw`/`arena`/`memory-curator`/`workflow-dag`)、安全装配(`security`:密钥引用解析与审计落盘)、note/memory/prompt 解析与 side-channel 工厂 | 契约见本篇 |
| `zhuye-exec` | headless 单轮与 serve 常驻会话的共享装配层，产出 JSONL 事件流 | [zhuye-exec/AGENTS.md](zhuye-exec/AGENTS.md) |
| `zhuye-cli` | `zhuye` 二进制的 clap 参数面与子命令分发 | [zhuye-cli/AGENTS.md](zhuye-cli/AGENTS.md) |
| `zhuye` | 库门面：Builder 入口 + 对外扁平 re-export | 契约见本篇 |
| `zhuye-py` | PyO3 绑定，把 Rust 侧能力暴露给 Python | 契约见本篇 |

## 层内依赖约定

- 层内以 `zhuye-core` 为底：`zhuye-session` 位于 `zhuye-core` 之上、`zhuye` 与 `zhuye-exec` 之下（仅承载两者的依赖交集，不得引入单侧专属插件或存储依赖）；`zhuye-exec`、`zhuye`（门面）、`zhuye-py` 都建立在 `zhuye-core` 之上；`zhuye-cli` 建立在 `zhuye-exec` 之上。
- 禁止反向依赖：`zhuye-core` 不得引用 `zhuye-session` / `zhuye-exec` / `zhuye-cli` / `zhuye` / `zhuye-py`；`zhuye-session` 不得引用 `zhuye-exec` / `zhuye` / `zhuye-cli`；`zhuye-exec` 不得引用 `zhuye-cli`。
- `zhuye-cli` 是**薄壳**：子命令的业务逻辑下沉到 `zhuye-exec` 或其它层 crate，CLI 只做参数解析与转发。

## 跨层边界

- 插件市场移除只清理受管理的预期缓存，目录来源和不可信路径必须保留。
- CLI 配置更新遇到不可读或损坏文件时停止，配置展示默认隐藏凭据。
- 模型请求尊重显式工具限制，过滤后为空时不得回退到完整注册表。
- Stop hook 收到当前回合工作区，供命令式 hook 在切换 worktree 后定位目标。
- 队列工具传播持久化错误，内存与磁盘只提交已成功落盘的任务变更。
- 恢复会话与新会话共享 token、迭代和初始权限设置，并向宿主转发生命周期事件。
- 同步库构造须将预分配的会话 ID 与取消令牌传入底层引擎和记录器。

- **headless 输出不变量**：事件以 JSONL 流写 stdout，tracing 日志走 stderr——`zhuye exec | jq` 不能被日志污染。破坏这条会打断所有下游管道消费。
- **参数结构归属**：exec / serve 的参数结构定义在 `zhuye-exec`（`ExecArgs` / `ServeArgs`），`zhuye-cli` 只是 clap 外壳投影，改参数先改 exec 再改 CLI。
- **门面 re-export 面**：`zhuye` 门面的 re-export 集合是 SDK 的公开面，增删条目时同步更新双 SDK 文档与类型层；用「门面上多了一项 / 少了一项」的定性口径描述变更，不要在文档里写死条目数量。
- **来源治理配置**：`zhuye::ProvenanceMode` 可设置 `AgentConfig.provenance_mode`。Builder 与 CLI 共用会话启动校验,显式的未知模式会拒绝启动。
- **PyO3 绑定**：`zhuye-py` 的对外契约与 Rust 侧同名，协议形状变更需同步落到绑定层。
- **模型工具输出**：`zhuye-core` 对各来源结果统一限制模型侧文本并溢出文件；宿主事件保留工具原始结果，恢复历史沿用包含头尾偏移的模型侧回执；完整性仅针对引擎收到的文本。
- **上下文压缩审计**：只截断但未删除消息的有效压缩同样发事件并登记审计；空操作不触发守卫。
- **动态待办恢复**：只接受结构化快照和同回合的 TodoWrite 成功回执,回退读取截断后的记录;同步与异步子代理的共享来源状态在结果写入历史前单独记录。
- **缺失工具回执恢复**：向模型说明执行结果未知及可能的副作用,不自动重放。
- **工具执行对账**：恢复时对开始和终态记录按 session / turn / call 配对,通过事件与尾部提醒告知未结清调用。
- **回合调度**：默认并发;`[turn_scheduling].serial` 使用户输入 FIFO 排队,任务真正退出后才构造下一轮历史,控制消息不排队。成功回放的历史优先于内存兜底,包括回退后的空历史。
- **任务树预算**：`[task_budget]` 可配置根回合与子代理共享的 token、截止时间与派发数额度。开预算时空闲保温结算后补发会话全局快照。
- **嵌入式插件子代理**：异步 Builder 将父配置传给 worker 工厂。父启用 rollout 时,子会话在同一根目录独立记录;启用 coordinator 后 Git 根目录探测或 worktree 创建失败均拒绝派发。
- **子代理续派**：运行时工具结果后向模型单独提示可信子会话 ID,不改写子代理结果正文;子会话串行运行并按每次派工继承当前任务账本。
- **Linux 后台命令**：后台 bash 必须与前台使用同一个 Landlock/seccomp 策略；启用沙箱时任何安装失败均不得重试为裸执行。
- **同回合缓存前缀**：系统提示词中的迭代提醒只包含固定上限，临近上限的动态提醒追加到消息尾部；工具规范按工具名稳定排序。
- **后台命令生命周期**：会话取消或后台执行任务被丢弃时，经工具层进程组封装清理 Unix 同组后代并回收直接子进程；不可声称清理主动脱组的进程。

- **库门面与 exec 能力对齐**：`ZhuyeBuilder::build()` / `build_async()` 与 `zhuye-exec` 共用 `zhuye_session::extensions`（`register_session_m4_tools` / `session_side_channel_post_m4_hook` / `wire_cron_scheduler` / `wire_goal_queue_plugin_with_profile` / `mount_sync_bundled_plugins`）与 `zhuye_session::queue_driver::start_queue_driver`，确保同步构造、异步构造与 headless 入口的能力面同源一致；`ZhuyeBuilder` 与 `ExecArgs` / `ServeArgs` 均支持 `plugin_profile`（`Standard` / `Pure`）与 `disabled_plugins`，且开启 `plan_mode` 但禁用 `plan-mode`（或设 `Pure` 未白名单）时统一 fail-closed 拒启（`BuilderError::PlanModePluginDisabled` / CLI 错误），同时保留 `AgentThread::goal_snapshot()`、`AgentThread::pending_interactions()`、`Zhuye::plugin_capabilities()` 与 `zhuye::{PromptLibrary, PromptSet, init_library, library, split_spec}` 等下游兼容端口。
- **跨层策略继承**：子代理派发经 `zhuye_core::InheritablePolicy` (`apply_inheritable_policy`) 从父 `AgentConfig` 统一继承 `context_window_overrides`、`result_budget`、`tool_defer_enabled`、`effort`、`effort_model_routes`、`policy`、`quota_tracker` 与 `compactor` 等会话策略；子代理 `M4Deps` 通过 `subagent_m4_deps` 优先复用父级 `Compactor`（缺失时以 `WindowRatio(0.85)` 兜底，不沿用 10k 测试默认值），并通过 `NodeContext` → `ToolEventForwarder` → `ToolContext` 透传每回合 `approval_policy` / `sandbox_policy`。
- **单通道 JSONL 事件出口**：`zhuye-exec` 的 `SessionEventBus` 独占 `std::io::stdout()` 的单条写线程，收敛主事件流、`serve` sink、热重载与 MCP/LSP 生命周期事件（见 `zhuye-exec/AGENTS.md`）。

## 本层通用规则

1. 库 crate 用 `thiserror` 表达错误，应用层（exec / cli）用 `anyhow`。
2. 事件发射只经 `zhuye-core` 的事件通道；不要在入口层直接往 stdout 写事件。
3. 新增 CLI 子命令时，参数面与文档总览表要同步——细则见 [zhuye-cli/AGENTS.md](zhuye-cli/AGENTS.md)。
4. 改本层后按根 `AGENTS.md` 的验证矩阵选跑；涉及事件形状或协议时跑 `./tests/run_all.sh functional`。
5. 注释与文档一律中文。

## 深入阅读

- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) —— §1 框架边界与入口、§4 一轮执行与状态转移、§5 节点上下文与能力装配
- [docs/guides/cli.md](../../docs/guides/cli.md) —— `zhuye` 二进制子命令总览
