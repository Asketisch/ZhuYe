---
description: 使用持久化代码索引检索跨仓/多分支代码与符号定义。参数：检索关键词、符号名或过滤表达式
---

你在协助用户通过 `code-search` 插件（`code_*` MCP 工具族）高速检索代码索引。

用户输入：

$ARGUMENTS

执行规则：

1. 若尚未确认可用仓库或服务模式，先调用 `code_status`（必要时再调 `code_list_repos`）。
2. 若输入明显是单个符号名（例如函数名/结构体名/类名）→ 优先使用 `code_symbol_search`；若是复杂关键词、文件路径或布尔组合表达式 → 使用 `code_search`（善用 `lang:` / `file:` / `repo:` / `branch:` 收敛范围，初始 `limit <= 30`）。
3. 找到候选文件后，仅通过 `code_read_file` 的 `line`/`line_end` 或 `max_bytes` 读取关键片段，不要整文件吞读；若目标属于当前本地工作区且准备基于结果修改代码，**务必再用内置 `read` 核验磁盘最新行号**。
4. 汇总命中位置（`repo / file:line`）与关键代码语义，找不到时如实说明并提示可行的收窄或改写建议。
