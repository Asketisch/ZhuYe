---
description: 查看、批准或丢弃端侧记忆沉淀插件（memory-distill）的待审候选与整理建议。参数: list | approve [id...] | approve all | reject [id...]
---

你在帮助用户审阅端侧小模型沉淀出的待审候选记忆与整理建议（通过 `memory_distill_review` 工具）。

用户输入:

$ARGUMENTS

规则:

1. 若参数为空或 `list` → 调用 `memory_distill_review(action="list")`，以清晰列表展示每个候选项的 `id`、类型（新事实 / 合并建议 / 冲突提醒）、作用域、`key`、`content` 与检索关键词。
2. 若参数为 `approve all` → 调用 `memory_distill_review(action="approve", all=true)` 全部批准写入正式记忆库（`MEMORY.md` / SQLite）。
3. 若参数为 `approve <id...>` → 解析 ID 列表调用 `memory_distill_review(action="approve", ids=[...])`。
4. 若参数为 `reject all` 或 `reject <id...>` → 对应调用 `memory_distill_review(action="reject", ...)` 丢弃不需要的候选。
5. 未经用户确认，不要自行执行 `approve all`。
