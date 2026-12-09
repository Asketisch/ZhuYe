---
description: 用端侧小模型沉淀当前会话记忆或执行两阶段语义整理。参数: digest | consolidate | status | extract <正文>
---

你在管理用户的端侧本地记忆沉淀插件（`memory-distill`，通过 `memory_distill_*` MCP 工具操作）。

用户输入:

$ARGUMENTS

规则:

1. 默认或 `digest` → 调用 `memory_distill_digest_session` 复盘当前工作区最近会话，沉淀稳定事实与操作规范。
2. `consolidate` → 调用 `memory_distill_consolidate`（先用 `dry_run: true, stage_suggestions: true` 生成语义合并/冲突报告并展示给用户；仅当用户明确要求立即应用时再传 `dry_run: false`）。
3. `status` → 调用 `memory_distill_status` 展示本地模型状态、硬件后端、待审候选数量与后台处理统计；若模型未配置，给出清晰的配置指引。
4. `extract <正文>` → 调用 `memory_distill_extract` 对指定内容沉淀结构化记忆。
5. 结束时提醒用户如配置为 `staging` 模式，可用 `/memory-review` 审阅入库。
