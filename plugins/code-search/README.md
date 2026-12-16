# code-search —— 高性能代码索引检索插件（兼容 coidx）

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

基于持久化 trigram + Tree-sitter 索引的跨仓 / 多分支代码检索插件（兼容 `coidx` HTTP 与 MCP 协议），作为 ZhuYe 内置 `grep` / `glob` / `ast` 的**宏观加速层**使用：

- **Remote 模式**：直连团队或 Docker 部署的 `coidx-http-server`（支持 macOS / Linux / Windows 全平台）；
- **Local 模式**：拉起本机 `coidx-mcp-server`（自动创建索引目录、注入 `readOnlyHint` 解锁并发搜索、隐藏无效 `file_log`/`diff` 工具）；
- **Degraded 降级态**：未配置远程服务且未找到本地二进制时，安全启动并给出可操作修复提示，不阻断主引擎。

## 构建与安装

```bash
# 1. 构建 shim 二进制到 plugins/code-search/bin/<triple>/
./scripts/plugins/build_code_search_plugin.sh

# 若要在 Local 模式下使用本机已编译的 coidx（例如 /path/to/coidx/target/release），
# 可在构建时一并捆绑 coidx-mcp-server 与 coidx-build-index：
./scripts/plugins/build_code_search_plugin.sh --coidx-bin-dir /Users/admin/Code/coidx/target/release

# 2. 安装并启用（安装是缓存复制，重编后请重新 install）
zhuye plugin install plugins/code-search --scope user
zhuye plugin enable code-search@inline
```

> 可选参数：`--fast`（使用 `release-fast` 快速编译）、`--target <triple>`、`--package`（打包单平台压缩归档到 `dist/`）。

## 配置（`~/.zhuye/config.toml`）

### 方案 1：连接远程共享 `coidx-http-server`（全平台推荐）

```toml
[plugins.config.code-search]
mode = "remote"                        # 可选: auto（默认）/ remote / local
base_url = "http://127.0.0.1:43210"    # 远程 coidx-http-server 地址
default_repo = "group/repo"            # 可选：未传 repo 参数时自动限定该仓库
default_branch = "main"                # 可选：未传 branch 参数时自动限定该分支
# admin_token = "..."                  # 可选：仅 code_list_branches 需要管理令牌（只读检索无需配置）
timeout_secs = 30
```

也支持通过环境变量覆写：`ZHUYE_COIDX_URL`（或 `COIDX_BASE_URL`）、`COIDX_ADMIN_TOKEN`、`COIDX_REPO`。

### 方案 2：本机离线索引（macOS / Linux）

```toml
[plugins.config.code-search]
mode = "local"
# index_dir 留空默认使用 $ZHUYE_HOME/code-search/index（自动创建）
# bin_dir 留空按 ZHUYE_COIDX_BIN_DIR → 插件 bin/<triple>/ → PATH 探测
default_repo = "my-repo"
```

## 暴露的 MCP 工具

全名位于 `mcp__plugin:code-search@inline:code-search__<tool>`（注：所有只读工具均带 `readOnlyHint = true` 支持并发执行）：

| 工具名 | 说明 | 只读 | 可用模式 |
|---|---|---|---|
| `code_search` | Trigram 布尔/正则/语言/路径/分支代码搜索（带分页） | 是 | Remote / Local |
| `code_symbol_search` | Tree-sitter 符号定义搜索（自动包装 `sym:` + 可选 `lang:`） | 是 | Remote / Local |
| `code_read_file` | 按仓库/分支/路径切片读文件（`line`/`line_end` 或 `max_bytes`） | 是 | Remote / Local |
| `code_list_files` | 列出仓库/分支下的目录与文件（支持 `depth=1`） | 是 | Remote / Local |
| `code_list_repos` | 列出已索引仓库与提交/文件概览 | 是 | Remote / Local |
| `code_list_branches` | 列出仓库跟踪的分支与已索引状态 | 是 | Remote（需令牌）/ Local |
| `code_status` | 查看运行模式、健康度、分片/文档数与生效配置 | 是 | 全部（含降级态） |
| `code_index_repo` | 将本地目录建入或刷新写入本地索引并热重载 | 否 | Local |

## 推荐权限配置（免去高频只读检索弹窗）

MCP 工具默认以 `Prompt` 审批门限注册。若希望只读检索自动放行、保留本地建库的人工确认，可在 `~/.zhuye/permissions.toml` 中按顺序加入（第一条匹配优先）：

```toml
[[rule]]
tool = "mcp__plugin:code-search@inline:code-search__code_index_repo"
action = "ask"

[[rule]]
tool_glob = "mcp__plugin:code-search@inline:code-search__code_*"
action = "allow"
```

## 内置能力与安全边界

- **Skill**：`skills/code-search/SKILL.md` 引导模型在大仓/跨仓/跨分支场景优先使用索引，并在本地编辑前用内置 `read`/`grep` 核对工作树最新文件；
- **Commands**：`/code-search <查询>`、`/code-index [目录] [仓库名]`；
- **安全边界**：`base_url` 仅允许 `http://` / `https://` 且禁止 URL 内嵌明文凭据；`admin_token` 仅在调用 `/api/admin/branches` 时携带并在日志/错误文本中脱敏。
