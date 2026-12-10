---
name: code-search
description: 大型仓库、跨仓库、多分支与跨文件符号的持久化 trigram 索引检索工作流（coidx 兼容）。在需要全仓符号定位、复杂布尔/正则/语言组合搜索、或浏览其他分支与跨仓库代码时优先使用，并遵守与实时工作树核验的边界。
triggers:
  - code-search
  - coidx
  - trigram
  - 索引搜索
  - 跨仓库搜索
  - 符号搜索
---

# Code Search（索引检索增强技能）

你已接入持久化 trigram + Tree-sitter 索引检索工具族（位于 `mcp__plugin:code-search@inline:code-search__*` 命名空间下的 `code_search` / `code_symbol_search` / `code_read_file` / `code_list_files` / `code_list_repos` / `code_list_branches` / `code_status` / `code_index_repo`）。

## 1. 选型边界：什么时候用索引 vs 内置实时工具

| 场景 | 推荐工具 | 原因 |
|---|---|---|
| 大型单仓、Monorepo 全仓关键词/正则/布尔查询 | `code_search` | 毫秒级 trigram 倒排索引，避免全盘遍历 |
| 跨文件定位函数/结构体/类/Trait 定义 | `code_symbol_search` | 索引期 Tree-sitter 符号提取，免配置 LSP |
| 查询**其他分支**或**其他远程仓库**的代码 | `code_search` / `code_read_file` / `code_list_files` | 无需本地 `git checkout` 或克隆整个仓库 |
| 刚刚本地编辑过、尚未重新建库的文件 | 内置 `grep` / `read` | **索引是快照**：未重索引的本地改动不会出现在索引结果里 |
| 准备执行 `edit` 修改目标文件前 | 先索引定位，**必须**再用内置 `read` 核对工作区最新内容 | 确保行号与代码行与磁盘工作树 100% 一致 |

## 2. 防上下文爆炸工作流（强制遵守）

1. **先确认状态与仓库**：首次使用或报错时先调 `code_status` 与 `code_list_repos` 确认可用模式与精确仓库名。
2. **先搜后读、分页收敛**：
   - `code_search` 优先传入小 `limit`（默认 20~30）和精确过滤器；若结果很多，利用响应提示的 `offset` 翻页或收窄 `lang:` / `file:` / `repo:`。
3. **小读切片、禁止整文件吞读**：
   - 已知命中行号时，用 `code_read_file(path=..., line=..., line_end=...)` 精确切片；
   - 未知行号探读大文件时，使用 `max_bytes <= 65536`，超长时看响应中的 `offset` 续读。
4. **目录逐层浏览**：用 `code_list_files(dir=..., depth=1)` 展开单层目录，避免一次拉取全仓上千个路径。

## 3. 查询语法速查

- **多词与短语**：无引号多词默认 **AND**；精确短语用双引号 `"fn main("`。
- **布尔逻辑与括号**：支持 `AND` / `OR` / `NOT`（或 `-term`）及括号分组，如 `lang:rust (Router OR Middleware) -test`。
- **过滤器**：
  - `repo:<正则>`：限定仓库（如 `repo:^org/app$`）
  - `branch:<分支>`：限定分支或 commit（如 `branch:develop`）
  - `lang:<语言>`：按语言过滤（如 `lang:rust`、`lang:typescript`、`lang:go`、`lang:python`）
  - `file:<正则>`：按文件路径过滤（如 `file:src/api/.*\.rs$`）
  - `sym:<正则>`：按符号定义过滤（`code_symbol_search` 会自动包装为 `sym:`）
  - `case:yes`：默认大小写不敏感，需要严格区分大小写时加上 `case:yes`

## 4. 本地索引刷新（仅 Local 模式）

当你在 Local 模式下对本机仓库做了大量改动并需要同步索引时，先确认用户意图再调用 `code_index_repo(dir=..., name=...)` 刷新该目录分片（分片会自动热重载）。Remote 模式下索引由服务端统一更新，不从客户端触发建库。
