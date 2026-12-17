---
description: 查看 code-search 索引状态，或在 Local 模式下将指定本地目录写入/更新到 code-search 索引
---

你在协助用户管理或查看 `code-search` 代码索引。

用户输入参数：

$ARGUMENTS

执行规则：

1. 首先调用 `code_status` 查看当前生效模式（`remote` / `local` / `degraded`）及分片/仓库现状。
2. 若处于 `remote` 模式：向用户报告远程服务健康度、分片/文档/仓库数（调用 `code_list_repos` 列出仓库），并说明远程模式下索引由服务端统一构建维护。
3. 若处于 `local` 模式且用户提供了要索引的目录（或明确要求索引当前工作区）：调用 `code_index_repo(dir=..., name=...)` 构建或刷新分片；若用户未指定路径，询问或确认是否索引当前工作区根目录。
4. 若处于 `degraded` 模式：完整转述 `code_status` 中的可操作配置步骤，引导用户配置远程 `base_url` 或本机 `coidx` 二进制。
