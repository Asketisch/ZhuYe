**何时读我**:你要新增 / 修改 / 移除内置工具,或改动工具注册表、工具执行队列、审批门、路径沙箱时,先读本篇;改了工具清单或工具输出上限,必须按下方同步点走完。

# zhuye-tools —— 内置工具与工具执行

## 本 crate 是什么

`Tool` trait 与全部内置工具的实现所在,外加工具注册表、执行队列、审批门与路径沙箱。
`ToolError` / `ToolOutput` 定义在 `zhuye-protocol`(见 `tool.rs` 模块头),不在本 crate —— 这是为了打破 tools ↔ hooks 的循环依赖。

## 本地契约

IPv4 映射 IPv6 的 web 地址复用 IPv4 内网过滤；切换 PII 档位不改变密钥脱敏规则。
Notebook 编辑必须保留未修改的单元格字段与根级扩展数据。

同批工具按输入顺序划分连续安全区间,区间内并发;非安全工具是屏障,
必须在前序完成后执行并在后序开始前结束,不可通过结果排序掩盖实际执行重排。
严格工具记录在审批和 hook 放行后、实际执行前写开始项;工具只读能力缺省 false,
不能用并发安全推断无副作用。终态写失败向宿主报告并保留开始项供恢复对账。
grep 的 BM25 模式先按每文件语料评分,跨文件保留最高分命中,不能先按遍历顺序截断。
grep / glob 的目录遍历在线程池执行,并在遍历过程中检查取消令牌。
grep 两种模式逐行扫描,单行超过 32 MiB 时显式报错;BM25 两遍扫描保留逐文件语料评分。

### 1. 内置工具清单必须三处同步

新增或移除内置工具时,以下三处必须同时改到位,缺一即视为未完成:

| 同步点 | 落点 |
|---|---|
| 计数常量 | `src/builtin_tools.rs` 的 `BUILTIN_TOOL_COUNT`(全开门控时的总数)与 `UNGATED_BUILTIN_TOOL_COUNT`(无条件数) |
| 计数断言 | 同文件 `tests` 模块的 `registers_the_full_builtin_set` / `gates_off_skip_plugin_tools_only` |
| 权威清单 | `docs/specs/tools-and-hooks.md` §2「内置工具契约」的名称与用途表 |

注册入口是 `register_builtin_tools`(全开,等价 `register_builtin_tools_with_gates(_, _, _, BundledToolGates::all_on())`),它统一注册 25 个核心内置工具(22 无条件 + 3 门控插件工具;原 `EnterPlanMode`/`ExitPlanMode`/`PlanWrite` 已迁入默认开启的 `PlanModePlugin`);该清单只是**核心注册清单**,不是运行时可见工具的全集(编排 / cron / 插件 / MCP / SDK 远程工具会另外注册)。

**门控型插件工具**:web_search(web-search 插件)/ notebook_edit(notebook 插件)默认开,deferred_call(tool-defer 插件)**默认关**;注册行在 `register_builtin_tools_with_gates` 内由 `BundledToolGates` 包裹 —— 关闭 = 不进注册表(区别于 `[active].disallowed_tools` 的可见性过滤)。判定不来自本 crate:装配层用 `zhuye_plugin::bundled_tool_gates(enabled, disabled)` 构造门(插件名 → 工具的映射只在该函数维护)。

### 2. AST 工具由调用方注入,不得反向依赖

`zhuye-ast` 依赖 `zhuye-tools`(它复用本 crate 的 `Tool` trait),所以 **本 crate 不得依赖 `zhuye-ast`** —— 反向依赖会成环。

因此 `register_builtin_tools` 把 AST 工具作为参数接收,由调用方注入具体实现;测试侧用替身(`FakeAst`)顶替,同样是为了避开成环。新增「需要别的 crate 提供实现」的工具时沿用这一形状:本 crate 只定义 trait 与契约,实现由上层注入。

### 3. 工具输出上限与文档同源

各工具有**各自的**截断上限,没有统一截断值;16 KiB 是 rollout JSONL 单字段的落盘上限,与工具输出无关。
引擎另对发给模型的所有来源工具文本统一经 `guards/result_budget.rs::limit_model_content` (`model_tool_receipt`) 控制上下文预算,不改变工具对宿主的原始结果;溢出文本由本 crate 的 `sandbox::write_spill_text` 安全落盘供 read 读回。

`sandbox::open_readonly` / `open_append` 使用固定句柄打开普通文件并拒绝符号链接或重解析点;追加还拒绝多重硬链接。调用方须先确认文件位于允许的根内。
`read` 的行与字节分页都在 metadata 中返回文件 mtime，供编辑前 hook 检测外部修改。
`read` 支持 `byte_offset` / `byte_limit` 字节分页，最大 4096 字节并返回下个 UTF-8 字符边界；不得与行分页混用。
`bash` 的 stdout / stderr 超出采集上限时分别报告丢弃，落盘仅包含已捕获内容，不保证源输出完整。
`bash` 只读自动放行遇到展开、引号、转义、重定向或其他未解析语法时必须退回审批，包括不带空格的重定向。
Linux 前台 bash 的网络策略必须与后台 bash 同源；只要启用沙箱，安装失败不得裸执行。
Unix 前后台命令共用 `child_process::GroupedChild`：取消、超时或执行任务被丢弃时先终止独立进程组，再回收直接子进程；主动脱组的后代及 Windows 进程树不在此机制保证范围。
按字节截断必须走 `zhuye_protocol::truncate_str` / `truncate_string_in_place` 做 char 边界对齐 —— CJK 一个汉字 3 字节,直接 `String::truncate` / byte-slice 会在非边界处 panic。
**改动任一工具的输出上限时,`docs/specs/tools-and-hooks.md` §2 的上限表必须同步**;两者是同一份口径的两个落点。

- `ToolRegistry::list_specs` 按工具名稳定排序,避免不同注册顺序导致模型请求前缀漂移。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/tool.rs` | `Tool` trait、权限/风险路由方法（`action_permission_in_mode` / `risk_level` / `permission_command` / `permission_target`）与 `PermissionTarget` 伴随类型 |
| `src/registry.rs` | name → 工具的注册表(带 source 标记与 `FloorEnforcingTool` 夹紧代理);复制或派发时用 `get_with_source` 同时读取工具和来源 |
| `src/builtin_tools.rs` | 内置工具注册入口与计数常量 |
| `src/queue.rs` | 工具执行队列(串行 / 并行分组；内部统一委托 `ToolAuthorizer` 与 `approval/gate.rs`，并返回 `post_hook_reminders`) |
| `src/sandbox.rs` | 路径沙箱(workspace-write 口径:读全盘 + 凭证拒绝;写限 `resolve_writable_path` 允许根 + `.git`/`.agents`/`.aws` 元数据只读;`.zhuye` 走提权子项 denylist(`PROTECTED_ZHUYE_CHILDREN`:config/sessions/cron 等),其余子树(spill/plan/worktrees/uploads)放行;`resolve_sandbox_path` 旧工作区墙保留给 LSP)。写类工具(write/edit/delete_file/notebook_edit)经 `resolve_writable_path_with_approval` 接入:写根之外不再 `PathEscape` 硬拒,改走 `ApprovalGate::ask_tool_forced` 强制询问(never-auto:压过回合策略/模式/分类器直通,权限规则与会话拒绝档仍生效;headless 无审批通道维持 PathEscape)。**子代理例外**:`ToolContext.subagent_scope` 为真(factory 派生的子代理线程)时越界写恒为 `PathEscape` 硬拒、不进审批门 —— 强制询问会被父级权限规则短路直通,父级允许只扩大审批面、不扩大子代理文件系统沙箱 |
| `src/approval/` | 统一授权管线 `authorizer.rs`(`ToolAuthorizer` + `collect_post_hook_reminders`)与审批决策路由(`gate.rs`,规范化资源解析);`ApprovalContext`：waiter 表族（审批 / 问答 / 询问 / MCP elicitation）+ 会话放行集 + 挂起交互注册表(`mod.rs`) |
| `src/builtins/` | 各内置工具实现,按能力域分六簇(fs/web/human/plan/exec/meta);对外平铺路径契约见 [builtins/AGENTS.md](src/builtins/AGENTS.md) |
| `src/guards/` | 守卫与预算:`arg_repair`(schema 修参) / `loop_guard`(循环失控) / `result_budget`(`limit_model_content` / `model_tool_receipt` 统一模型侧截断落盘 + 按会话线程隔离的 `SpillLocator` / `SpillRegistry`) / `web_guard`(failover + SSRF) |
| `src/checkpoint/` | git 快照与回退:`snapshot`(原语,实现下沉 zhuye-git) / `checkpoint_tool`(Checkpoint/Rewind 工具) / `worktree`(会话状态) |
| `src/interaction/` | 挂起交互:`human_input`(持久化存储) / `plan_approval`(Plan 审批路由) / `pending_subagent`(在飞异步子代理登记表) |
| `src/execution/` | 执行形态:`code_mode`(`#[cfg(feature = "experimental")]` 门控,批量调用计划) / `child_process`(进程组隔离) / `remote`(跨语言自定义工具) / `office`(文档读取) |

## 在飞异步子代理登记表

`src/interaction/pending_subagent.rs` 的 `PendingSubagentRegistry` 是「异步子代理派发」与
「回合挂起激活」两侧共用的状态:

- **工具侧**(`ToolContext.pending_subagents`):派发时 `register`(带父回合的
  回合级取消令牌 `owner`,返回放弃句柄),子代理终态时 `complete`;
- **引擎侧**(`zhuye-core` 的 `NodeContext.pending_subagents`):回合收尾前
  `wait_any` 挂起等待,拿到结果后注入上下文并续跑本轮;回合结束时
  `abandon_turn` 放弃本回合仍登记在表的条目。

四条不变式:

1. **下沉到本 crate 是依赖方向的必然**:依赖是 `zhuye-subagent → zhuye-core →
   zhuye-tools`,`zhuye-core` 不能反向依赖 `zhuye-subagent`。登记表必须能被
   工具与引擎同时拿到,只能落在两者共同的下游。
2. **每线程一份**:基座 `ToolContext` 在 `AgentThread::new` 里按 `AgentConfig`
   构造,`AgentConfig::new` 为每个线程新建一张表 —— 嵌套场景下子代理用自己
   的表,孙代理的完成不会误唤醒父回合。
   **同线程上可能并发跑着多个回合**(`submission_loop` 每条 UserInput 都 spawn
   一个回合任务),因此表内每条登记都带**派发回合的令牌**(`owner`):等待与取走
   一律按它筛选(`has_pending_for` / `wait_any_for` / `take_completed_for`),
   跨回合无差别版本(`has_pending` / `wait_any` / `take_completed`)只供单测与
   诊断用。否则 A 回合的子代理会被 B 回合等到,并把结果注入 B 的上下文 ——
   B 的模型会看到一份自己没派发过的子代理结果。
3. **异步子代理不跨越派发它的回合**:后台任务必须同时监听条目的放弃句柄与
   父回合令牌(任一触发即丢弃 `SpawnedChild` = 取消子代理)。同步模式下
   「打断父回合 ⇒ 取消在途子代理」是工具 future 被丢弃的副产品,异步的后台
   任务不随工具 future 析构,**不显式接线就不会级联**。`abandon_turn` 按
   `owner` 令牌匹配(同一线程上可能叠着别的回合的条目,不能清空整表)。
4. **终态首个为准,迟到 / 未登记的终态丢弃**:`complete` 幂等(先到者胜);
   条目已被 `take_completed` 取走或被放弃后再写入一律忽略、不重建条目 ——
   否则兜底守卫的补写会让下一回合凭空收到一条「子代理执行失败」。
   `PendingCompletionGuard` 只兜**后台任务意外中止**(runtime 掉线、panic):
   条目不能永远停在「在飞」,否则此后每个回合的 `check_stop` 都为它挂起。

## v1.x 新增能力

- **工具结果预算**(`src/guards/result_budget.rs`):提供独立预算工具及队列可选接口。运行时配置在宿主事件发出后应用于模型上下文；持久化输出写入工作区的安全溢出目录，保持可读回与恢复一致。
- **来源追踪**：队列为工具结果写入来源类别、摘要键和污染状态;默认仅观察,显式 enforce 才将已污染来源的后续 Review 升级为 Block。队列为成功回执及进入模型上下文的工具执行错误签发来源字段;关闭来源追踪时清除工具自报的同名保留字段。来源追踪不代替权限、审批与沙箱。
- **deferred_call**(tool-defer 门控插件,默认关):只有入口已注册且目标来自 MCP 时,queue 才在**派发前**展开调用,审批/hook/floor 按真实工具走;直接执行、嵌套转发和非 MCP 目标均拒绝。`registry.deferred_tool_names()` 供 core 目录公告。
- **工具声明式权限与风险路由**：工具权限动作（`action_permission_in_mode`）、风险等级（`risk_level`）、命令提取（`permission_command`）与资源目标（`permission_target` → `PermissionTarget`）统一收口在 `Tool` trait 默认方法与具体实现（如 `BashTool` 按命令安全分类放行只读命令）上，`FloorEnforcingTool` 在转发时按 `floor` 与 `RiskLevel::Medium` 下限夹紧；执行队列（`src/queue.rs`）不再按 `"bash"` 硬编码特判，且在 `Auto` 模式下对声明为 `PermissionMode::Deny` 的工具直接拒绝执行。
- **stop_turn 级联**:工具以 `metadata["stop_turn"]=true` 请求结算后收口 turn(置 `force_final_answer`,结果仍完整回灌)。

## 禁止事项

- 不得在本 crate 与 `zhuye-hooks` 之间另造错误类型 —— 一律复用 `zhuye-protocol` 的 `ToolError`。
- 不得依赖 `zhuye-ast`(见上文反依赖约束)。
- 不得在新增工具时跳过「清单三处同步」,也不得只改文档不改断言。
- 不得把工具输出改成统一截断值,或绕过 char 边界对齐直接按字节切。

## 深入阅读

- [docs/specs/tools-and-hooks.md](../../../docs/specs/tools-and-hooks.md) —— 内置工具契约、事件与决策协议、队列模型、审批门、沙箱(本 crate 的系统级说明)
- [docs/architecture/architecture.md](../../../docs/architecture/architecture.md) —— 工具在 StateGraph 中的位置
- [docs/development/development.md](../../../docs/development/development.md) —— 改动流程与验证矩阵
