# 横向子系统参考索引（Subsystems）

本目录沉淀跨越 ≥3 个 crate / 目录的端到端运行路径、状态转换与跨模块不变式，与按目录树组织的纵向 `AGENTS.md` 正交互补。
工具（`sync-plan` / `pulse` / `ci-check`）会自动提取各篇指向仓内源码的相对链接；任一被链接源码变动时自动路由到对应参考，仅在职责、接口、状态机或失败契约变化时做最小同步。

| 子系统 | 覆盖跨度 | 参考文档 |
|---|---|---|
| Prompt 缓存、动态提醒与上下文压缩 | `prompt` / `compact` / `llm` / `tools` / `core` / `session` | [prompt-cache-and-compaction.md](prompt-cache-and-compaction.md) |
| Plugin v2 双轨运行时、门控与热重载 | `plugin` / `config` / `tools` / `hooks` / `session` / `exec` / `facade` | [plugin-runtime.md](plugin-runtime.md) |
| OS 沙箱、路径守卫与审批管线 | `sandbox` / `permissions` / `tools` / `hooks` / `core` / `session` | [sandbox-and-permissions.md](sandbox-and-permissions.md) |
| 异步/同步子代理、Goal 结算与队列驱动 | `subagent` / `goal` / `tools` / `stream` / `core` / `session` | [subagent-and-orchestration.md](subagent-and-orchestration.md) |

## 维护与评审约定

1. **一事实一处**：跨 crate 状态流写在本目录，单 crate 内部约束留在对应 `AGENTS.md`，避免两处复制漂移。
2. **源码链接优先**：表格与正文直接链接具体源码文件与稳定符号名（少写行号），保持反向路由准确。
3. **语义变更同步**：改动上述路径的契约、边界条件或兼容规则时，同轮更新对应文档并校验链接有效。
