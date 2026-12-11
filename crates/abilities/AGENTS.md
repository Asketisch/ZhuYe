**何时读我**:你要改动本层的任何 crate(模型客户端 / 内置工具 / hooks / 提示词 / 检索 / 记忆),或要判断「工具、hook、模型之间谁可以依赖谁」时,先读本篇;改单个 crate 前再进入该 crate 的独立篇。

# crates/abilities —— 能力原语层

## 本层是什么

能力原语层:提供**可被上层组合的原子能力** —— 模型调用、工具执行、hook 拦截、提示词装配、检索、记忆、压缩、评测。
本层不含会话编排、不含 CLI 入口、不含持久化落盘策略;这些分别由 `crates/orchestration/` 与 `crates/runtime/` 承担。
Unix 前后台 shell 共用 `zhuye-tools::child_process` 管理独立进程组的取消与丢弃清理。
脱敏快速路径与规则均忽略 bearer 大小写；切换 PII 档位必须保留自定义规则。Hook 合并递归保留否决与权限覆盖。
偏好记录以跨进程事务更新并拒绝过期快照，用户拒绝不会被并发观察覆盖。
文件记忆检索包含合法主题，并跳过非法主题文件名。
SQLite 记忆在操作前对账外部编辑，导出时校验投影基线并保留冲突文件。
Notebook 编辑保留扩展字段；额度查询失败或无数据不得解除已有耗尽冷却。
编辑前检查与文件工具使用一致的路径解析，字节分页读回 mtime；Stop 的命令式 hook 接收当前工作区。

## crate 速览

| crate | 一句话职责 | 本地契约在哪 |
|---|---|---|
| `zhuye-llm` | `ModelClient` trait、多 provider 实现、路由与凭据池 | [zhuye-llm/](zhuye-llm/AGENTS.md) |
| `zhuye-tools` | `Tool` trait、内置工具注册表、工具执行队列 | [zhuye-tools/](zhuye-tools/AGENTS.md) |
| `zhuye-hooks` | `HookEngine`、hook 事件与决策协议、shell hook | [zhuye-hooks/](zhuye-hooks/AGENTS.md) |
| `zhuye-bm25` | BM25 相关性排序内核 | 并入本篇 |
| `zhuye-skills` | SKILL.md 扫描、加载与技能激活;skill 市场安装(GitHub 单仓 + skills.sh 目录生态 tarball 整目录)与 skills.sh 目录索引/本地搜索 | [zhuye-skills/](zhuye-skills/AGENTS.md) |
| `zhuye-memory` | 三 scope 持久记忆与检索;F19 Persona / 用户偏好(审批门)注入源 | [zhuye-memory/](zhuye-memory/AGENTS.md) |
| `zhuye-agent-def` | Markdown + frontmatter 的 agent 定义解析 | 并入本篇 |
| `zhuye-prompt` | 提示词模板装配、provider 提示词资源、三态方案选择（default / auto / manual）与上游来源维护；v1.7 起两级目录（工具 → 模型变体，`catalog.rs`）与 auto 按模型匹配 | 并入本篇 |
| `zhuye-compact` | 上下文压缩策略、`CompactionSession` 状态机(`session.rs`:`[0.7x, 1.0x)` 窗口与校准统一推进)与 rapid-refill 熔断器(`refill.rs`) | 并入本篇 |
| `zhuye-recovery` | 上下文恢复(元消息收集与回填) | 并入本篇 |
| `zhuye-notes` | 会话级增量笔记 | 并入本篇 |
| `zhuye-sanitize` | 密钥脱敏叶 crate | 并入本篇 |
| `zhuye-eval` | 固定评测集与自动打分 | 并入本篇 |

「并入本篇」= 该 crate 规模不足以独立成篇,它的本地契约留在本篇(见下方通用规则)。

## 层内依赖方向

- 叶 crate 不依赖任何其他能力 crate:`zhuye-bm25`(仅 `rankfns`)、`zhuye-sanitize`(仅 `regex` / `serde` / `sha2` / `once_cell` 等基础依赖)。
- `zhuye-bm25` 被 `zhuye-tools`、`zhuye-memory`、`zhuye-notes` 三方共用 —— **检索能力全层只此一份**。
- 模型工具规范按名称稳定排序;兼容 provider 的缓存读取与写入用量统一为输入 token 的子集。
- 提示词前缀缓存锚点(`zhuye-prompt::caching::find_prefix_anchor`)跳过 `System`、`Tool` 以及仅包含 `<system-reminder>` 的临时提醒 User 消息(`turn-meter` / `recovery_meta` 等),确保消息级 `cache_control` 断点落在稳定对话历史而非每轮变化的尾部尾注上。
- grep 的 BM25 模式按每文件语料计算分数,跨文件保留最高分的有限结果,不能在排序前按遍历顺序截断。
- grep / glob 的目录遍历在线程池执行,并检查取消令牌,避免阻塞异步运行时。
- grep 两种模式逐行扫描,单行超过 32 MiB 时显式报错;BM25 两遍扫描统计和评分。
- `zhuye-tools` → `zhuye-hooks` 是**单向依赖**;`zhuye-hooks` 不得反向依赖 `zhuye-tools` —— hook 事件不携带 `ToolContext`,因此能绕开成环。
- `zhuye-prompt` 处在依赖链上游:`zhuye-tools` 依赖它,它自身依赖 `zhuye-llm` 与 `zhuye-config` 做 provider 相关的提示词装配。
- 共享核心提示词注明运行时官方名称「烛夜」,与宿主自定义代理角色区分;文案位于 `prompts/default.md` 的 `system.product-identity`。

## 跨层边界

- 本层的公共契约一律取自 `zhuye-protocol`;本层不定义协议类型。
- 本层向 resources 层取**少量、方向明确**的依赖:配置解析(`zhuye-config`:hooks / notes / prompt)与文件原语(`zhuye-fs`:llm / memory / tools),以及 `zhuye-tools` 用到的 `zhuye-git` / `zhuye-permissions` / `zhuye-rollout` / `zhuye-sandbox`。
- 反向(resources → abilities)只出现在少数特例:`zhuye-ast`、`zhuye-wasm`、`zhuye-plugin` 分别依赖 `zhuye-tools` / `zhuye-hooks`。**因此本层不得反向依赖这三个 crate**,否则成环 —— 已知反依赖约束见 [zhuye-tools/](zhuye-tools/AGENTS.md)。
- 本层不感知 runtime / orchestration:编排顺序、headless 生命周期、CLI 参数面都在上层。
- 压缩管线汇总 microcompact 与 smart-prune 的实际修改；已清除的工具占位符不得重复计作修改，所有阶段均未改动时返回 Noop。
- 有同一次模型上报时，阶段升级和快速回填登记使用「上报值 / 本地估算」校准水位，比例限制在 1–3；没有上报时比例为 1。校准后仍不低于触发阈值的裁剪可以回写，但不登记快速回填锚点。**比例撞上限 3.0 时（模型上报远大于引擎估算）本地估算不可信**，此时即使校准水位降到阈值下也不登记锚点 —— 「水位降了」可能只是估算偏差的产物。
- 工具结果的单行超长内容（minified JS / 单行 JSON / base64）必须按字符预算截断：`keep_head_tail_lines` 在行数不足以体现头尾结构时**不能原样返回**，否则 read 一个超长单行文件完全绕过 `MAX_TOOL_RESULT_CHARS`，工具结果可无限膨胀占满上下文窗口 → 压缩器判定「无可裁剪」→ 快速回填守卫拿不到锚点 → 熔断永不触发。
- `Op::Compact` 的 force 语义必须穿透到 microcompact / smart_prune 两个阶段（两阶段各自用自己的本地估算再判一次阈值，不穿透则手动强制压缩静默失效）；force 时 smart_prune 的裁剪目标降到 0，且 microcompact 之后不因「水位低于阈值」提前返回 —— microcompact 只替换工具结果正文、不删消息。
- 工具图片与用户图片共用同一个可替换估算器。默认固定图片成本只用于压缩触发，不是 provider 的精确计费值。
- 任务树预算的模型流预留与结算共用 `zhuye-llm::task_budget`;摘要调用继承当前任务作用域,未知用量单独按估算记录。
- 工作区文件、外部内容与子代理结果均按不可信数据标记来源;来源追踪默认观察,不替代权限门禁;队列从同一注册快照读取工具和来源。
- 近期大结果由压缩的最近消息窗口保留，并扩展窗口以保持工具调用与结果配对；更早的大结果落盘或替换占位。

## 本层通用规则

1. **错误类型统一在协议层** —— `ToolError` / `ToolOutput` 定义在 `zhuye-protocol`,目的就是打破 tools ↔ hooks 的循环依赖。tools 与 hooks 之间新增能力时直接复用协议层类型,不要在两个 crate 之间另造错误类型,也不要新开一条依赖边。
2. **提示词文案外置** —— 面向模型的文案不写死在 Rust 代码里:按 provider 拆成 `crates/abilities/zhuye-prompt/prompts/` 下的 Markdown 文件;v1.7 起工具×模型变体在其 `prompts/tools/<tool>/<variant>.md` 子树(英文策展,与 `catalog.rs` 的 `EMBEDDED_TOOL_PROMPTS` 注册表双向同步 —— 有测试锁定)。改文案改文件,不动逻辑;新增 provider 提示词同时在该目录补文件。上游来源与固定版本登记在同目录 `sources.json`(repository / revision / sha256 / 适配模型;工具目录用独立的 `tools_collection` 基准;v1.13 起经用户归档仓库供给的文件用 `archive_collection` + `archive_files` 段,变体 `source` 内的 repository/revision 可按条目覆盖基准);`scripts/check_prompt_sources.py` 对比固定版与上游分支并产出审核报告(profiles + tools + archive 三段),由 CI `.github/workflows/prompt-sources.yml` 调用 —— 更新文案时同步登记来源,否则审核报告会出现指纹漂移。
3. **检索只此一份** —— BM25 相关性排序由 `zhuye-bm25` 提供,`zhuye-tools`(grep 的 `rank=bm25`)、`zhuye-memory`、`zhuye-notes` 共用。新增消费方直接依赖它,不要在消费方另写一套打分逻辑。
4. **记忆存储契约** —— 持久记忆分 project / user / session 三 scope,三 scope 路径解析、注入上限 `MAX_MEMORY_INJECT_CHARS` 等细则以 [zhuye-memory/](zhuye-memory/AGENTS.md) 为准,本篇不重复;改存储位置或 scope 语义要同步调用方。
5. **新能力先过形态判断** —— 向本层新增工具 / hook / 能力原语前,先走根 `AGENTS.md` 开发流程检查表第 1 步「形态判断(内置 vs 插件)」:能用插件槽承载的(MCP server / WASM 工具 / skill / command / hook)不加进本层,本层只收引擎必需的原子能力。
6. **溢出文本的读写** —— 工具层提供安全的工作区溢出文件写入与 `read` 的 UTF-8 字节分页；模型上下文预算由运行时执行，不覆盖各工具对宿主的输出上限；bash 对源输出丢弃分别标注 stdout 和 stderr。
7. **按需工具转发必须保留门控和审批** —— `deferred_call` 仅在入口已注册时展开 MCP 目标,目标权限与 hook 按真实工具执行;禁止嵌套转发及绕过队列的直接转发。
8. **工具批次屏障** —— 只并发连续的安全调用,非安全调用等待之前的调用完成并阻止后续调用提前开始;结果保持输入顺序。
9. **工具执行记录** —— 严格模式下未声明只读的工具执行前必须持久化开始记录;并发安全与无副作用是不同声明。
10. **实验特性门控** —— `zhuye-compact` (`context_gov`)、`zhuye-hooks` (`extended`/`reviewer`)、`zhuye-memory` (`longtail`/`evolution`/`extract`/`hybrid`)、`zhuye-prompt` (`mentions`/`rules`) 与 `zhuye-llm` (`RoleBinding`/`CapabilitySlots`) 统一经 `[features] experimental` 门控;变动需同步跑默认与 `--features experimental` 检查。（`zhuye-tools::execution::code_mode` 已作为常驻模块导出）。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `zhuye-tools/src/lib.rs` | `Tool` trait 与内置工具注册入口 |
| `zhuye-llm/src/lib.rs` | `ModelClient` 与 provider 注册入口 |
| `zhuye-hooks/src/lib.rs` | `HookEngine` 与事件 / 决策类型导出 |
| `zhuye-prompt/src/lib.rs` | 提示词模板装配入口 |
| `zhuye-prompt/src/catalog.rs` | v1.7:工具×模型两级目录解析 + 变体内嵌注册表(`EMBEDDED_TOOL_PROMPTS`)+ auto 按模型匹配 |
| `zhuye-prompt/prompts/sources.json` | 提示词方案的上游来源登记(revision + sha256;v1.7 起含 `tools` 目录段 + 独立 `tools_collection` 基准),`check_prompt_sources.py` 的解析输入 |
| `zhuye-memory/src/storage/scope.rs` | 三 scope 路径解析 |
| `zhuye-bm25/src/lib.rs` | BM25 检索内核 |
| `zhuye-sanitize/src/lib.rs` | 脱敏规则与提示词守卫 |

## 深入阅读

- [docs/specs/tools-and-hooks.md](../../docs/specs/tools-and-hooks.md) —— 工具与 hook 的完整系统说明(内置工具契约、事件 / 决策协议、队列模型)
- [docs/specs/prompts.md](../../docs/specs/prompts.md) —— 提示词体系与外置资源
- [docs/guides/configuration.md](../../docs/guides/configuration.md) —— 与本层能力相关的配置段
- [docs/architecture/architecture.md](../../docs/architecture/architecture.md) —— 全局分层与数据流
