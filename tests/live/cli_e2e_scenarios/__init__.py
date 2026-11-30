"""cli_e2e 场景注册表(共 19 组、87 个端到端场景)。

每个场景模块导出若干 `lib.Scenario`,这里汇总成 `SCENARIOS`。新增场景:
写模块 → 在此登记 → 在 cli_e2e.example.toml 的 [scenarios.<name>] 补
带中文注释的参数说明。

场景分组:
- plan          —— plan 模式(出 plan / 打回修订 / 只读门控 / PlanWrite 草稿与动态进出);
- tools         —— 内置工具全集(fs+search / AST+notebook / git worktree+checkpoint / 多模态+元工具 / web+结果预算落盘 / 交互输入+延迟工具);
- compact       —— 上下文压缩(阈值自动 / 手动强制 / 摘要 / 熔断 / 窗口占满 / 自定义指示与活跃文件恢复);
- goal          —— 目标模式(自校验续作 / 预算熔断 / goal-queue 插件 / blocked 终态 / 多目标队列推进);
- orchestration —— 多代理编排(异步子代理+resume / 嵌套深度+取消 / 子代理审批+沙箱 / 协调者 worktree / side-channel / 任务团队清单 / 讨论与流水线);
- schedule      —— 定时与续航(cron 持久化触发 / autopilot 空闲续跑);
- cache         —— prompt cache(保温 / 命中读取 / 写入分段);
- interact      —— 交互(中断 / 转向 / 提问 / 审批 / 完全托管气泡 / attachment 转向+优雅关机);
- session       —— 会话(续作 / 回退 / 迭代上限 / token 预算);
- ext           —— 扩展(子代理 / 文件式子代理 spec / 后台任务 / 远程工具 / 管理面 Op);
- guard         —— 边界与策略(OS 沙箱越界 / read_before_edit / 回合级审批 / 提示注入拦截与 PII+密钥脱敏);
- reliability   —— 可靠性与治理(路由故障转移+自动降级 / 复杂度路由+三方言+Responses API / SSE 断流锚点恢复 / 严格工具日志+策略治理 / 热重载+OTLP 遥测);
- persona       —— 个性化(AGENTS.md / Persona 档案 / 偏好审批门);
- memory        —— 记忆(双作用域注入 / 写读回流 / 多主题整理合并 / SQLite FTS5 / 会话笔记提取与跨轮召回);
- hooks         —— 钩子(PreToolUse deny / Stop 否决 / UserPromptSubmit 门控 / fail-closed / PreToolUse ask+PostToolUse/Failure+搜索预算);
- skills        —— 技能(索引与激活 / 附属资源);
- mcp_lsp       —— 外部协议集成(stdio MCP 全能力 / 动态增删+Elicitation / Streamable HTTP+OAuth PKCE / LSP 代码导航+写入门控);
- plugins       —— 插件生态(agents+skills / WASM hook+斜杠命令 / 门控插件与校验钩子 / kms+shell 真二进制 / git-tools 真二进制 / computer-use+browser 真二进制);
- cli           —— 单轮 `zhuye exec` 全模式与全部 21 个顶层 CLI 子命令。
"""

from __future__ import annotations

import cli_e2e_lib as lib
from . import (sc_cache, sc_cli, sc_compact, sc_ext, sc_goal, sc_guard,
               sc_hooks, sc_interact, sc_mcp_lsp, sc_memory, sc_orchestration,
               sc_persona, sc_plan, sc_plugins, sc_reliability, sc_schedule,
               sc_session, sc_skills, sc_tools)

_ALL = (
    # plan
    sc_plan.PLAN_DEV_COMMIT,
    sc_plan.PLAN_REVISE,
    sc_plan.PLAN_READONLY,
    sc_plan.PLAN_DRAFT_DYNAMIC,
    # tools
    sc_tools.TOOLS_FS_SEARCH,
    sc_tools.TOOLS_AST_NOTEBOOK,
    sc_tools.TOOLS_GIT_WORKTREE_CHECKPOINT,
    sc_tools.TOOLS_MULTIMODAL_META,
    sc_tools.TOOLS_WEB_SPILL,
    sc_tools.TOOLS_HUMAN_INPUT_DEFER,
    # compact
    sc_compact.COMPACT_AUTO,
    sc_compact.COMPACT_MANUAL,
    sc_compact.COMPACT_SUMMARIZE,
    sc_compact.COMPACT_REFILL_GUARD,
    sc_compact.COMPACT_WINDOW_FULL,
    sc_compact.COMPACT_INSTRUCTIONS_RECOVERY,
    # goal
    sc_goal.GOAL_MET,
    sc_goal.GOAL_UNMET,
    sc_goal.GOAL_BUDGET,
    sc_goal.GOAL_PLUGIN,
    sc_goal.GOAL_BLOCKED_EXIT,
    sc_goal.GOAL_QUEUE_MULTI,
    # orchestration
    sc_orchestration.SUBAGENT_ASYNC_RESUME,
    sc_orchestration.SUBAGENT_NESTED_CANCEL,
    sc_orchestration.SUBAGENT_APPROVAL_SANDBOX,
    sc_orchestration.COORDINATOR_WORKTREE,
    sc_orchestration.SIDE_CHANNEL_LIFECYCLE,
    sc_orchestration.TASK_TEAM_TODOS,
    sc_orchestration.DISCUSSION_PIPELINE,
    # schedule
    sc_schedule.CRON_SCHEDULE_FIRE,
    sc_schedule.AUTOPILOT_FIRE_SETTLE,
    # cache
    sc_cache.CACHE_WARMING,
    sc_cache.CACHE_HIT,
    sc_cache.CACHE_WRITE,
    # interact
    sc_interact.INTERRUPT,
    sc_interact.STEER,
    sc_interact.ASK_USER,
    sc_interact.APPROVAL,
    sc_interact.APPROVAL_DENY,
    sc_interact.FULL_AUTO_BUBBLE,
    sc_interact.STEER_ATTACHMENT_SHUTDOWN,
    # session
    sc_session.RESUME,
    sc_session.REWIND,
    sc_session.MAX_ITERATIONS,
    sc_session.TOKEN_BUDGET,
    # ext
    sc_ext.SUBAGENT,
    sc_ext.SUBAGENT_SPEC,
    sc_ext.BACKGROUND,
    sc_ext.REMOTE_TOOL,
    sc_ext.ADMIN_OPS,
    # guard
    sc_guard.SANDBOX_ESCAPE,
    sc_guard.READ_BEFORE_EDIT,
    sc_guard.PERMISSION_POLICY,
    sc_guard.GUARD_INJECTION_SANITIZE,
    # reliability
    sc_reliability.ROUTING_FAILOVER_FALLBACK,
    sc_reliability.ROUTING_COMPLEXITY_DIALECTS,
    sc_reliability.STREAM_ANCHOR_RECOVERY,
    sc_reliability.STRICT_JOURNAL_GOVERNANCE,
    sc_reliability.CONFIG_HOT_RELOAD_TELEMETRY,
    # persona
    sc_persona.PERSONA_AGENTS_MD,
    sc_persona.PERSONA_PROFILE,
    # memory
    sc_memory.MEMORY_SCOPES,
    sc_memory.MEMORY_WRITE_RECALL,
    sc_memory.MEMORY_TOPICS_CONSOLIDATE,
    sc_memory.MEMORY_SQLITE_FTS5,
    sc_memory.SESSION_NOTES_RECALL,
    # hooks
    sc_hooks.PRETOOLUSE_DENY,
    sc_hooks.STOP_VETO,
    sc_hooks.PROMPT_GATE,
    sc_hooks.FAILCLOSED,
    sc_hooks.ASK_POSTTOOL_SEARCH_BUDGET,
    # skills
    sc_skills.ACTIVATE,
    sc_skills.RESOURCE,
    # mcp & lsp
    sc_mcp_lsp.MCP_STDIO_FULL,
    sc_mcp_lsp.MCP_DYNAMIC_ELICITATION,
    sc_mcp_lsp.MCP_HTTP_OAUTH,
    sc_mcp_lsp.LSP_NAVIGATION_GATE,
    # plugins
    sc_plugins.PLUGIN_CAPS,
    sc_plugins.PLUGIN_DEMO_WASM_SLASH,
    sc_plugins.PLUGIN_GATED_VERIFY,
    sc_plugins.PLUGIN_KMS_SHELL,
    sc_plugins.PLUGIN_GIT_TOOLS,
    sc_plugins.PLUGIN_COMPUTER_BROWSER,
    # cli
    sc_cli.CLI_EXEC_HEADLESS,
    sc_cli.CLI_SESSION_AND_TRACES,
    sc_cli.CLI_CONFIG_SECRETS_AND_DOCTOR,
    sc_cli.CLI_ECOSYSTEM_AND_OPS,
)

SCENARIOS: dict[str, lib.Scenario] = {s.name: s for s in _ALL}
