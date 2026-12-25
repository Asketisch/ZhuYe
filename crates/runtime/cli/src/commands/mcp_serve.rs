//! `zhuye mcp serve` / `zhuye mcp-serve` —— 自暴露只读工作区能力 MCP Server。
//!
//! 将工作区内的只读能力（`ast_search` / `code_graph` / `memory_search` / `task_list` /
//! `lsp_query`）挂载到一个受 [`zhuye_mcp::ServerConfig`] 约束的隔离 [`ToolRegistry`]，并通过
//! [`zhuye_mcp::ZhuyeMcpServer`] 走 stdio JSON-RPC 向外部 MCP 客户端暴露。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use zhuye_ast::{CodeGraph, CompiledPattern, LanguageGrid, search_text, search_tree_files};
use zhuye_memory::{FileMemoryStore, MemoryScope, MemoryStore};
use zhuye_protocol::{ContentBlock, ToolError, ToolOutput};
use zhuye_task::{FileTaskStore, TaskStore};
use zhuye_tools::{Tool, ToolContext, ToolRegistry};

/// 构建绑定到工作区与本地存储的 `ZhuyeMcpServer` 实例（与 CLI 入口共用，便于集成测试）。
pub(crate) fn build_mcp_server(
    workspace: &Path,
    allow_write: bool,
    token: Option<String>,
    allowed_tools: Vec<String>,
) -> anyhow::Result<zhuye_mcp::ZhuyeMcpServer> {
    let config = zhuye_mcp::ServerConfig {
        allow_write,
        token,
        allowed_tools,
        ..Default::default()
    };
    let registry = Arc::new(ToolRegistry::default());
    registry.register(Arc::new(ExposedAstSearchTool));
    registry.register(Arc::new(ExposedCodeGraphTool));
    registry.register(Arc::new(ExposedMemorySearchTool));
    registry.register(Arc::new(ExposedTaskListTool));
    registry.register(Arc::new(ExposedLspQueryTool::new()));
    zhuye_mcp::ZhuyeMcpServer::new(config, workspace.to_path_buf(), registry)
        .map_err(|e| anyhow::anyhow!("MCP server config invalid: {e}"))
}

/// 运行 `zhuye mcp serve` / `zhuye mcp-serve` 主循环（stdio 传输）。
pub(crate) async fn run(
    allow_write: bool,
    token: Option<String>,
    allowed_tools: Vec<String>,
) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    let server = build_mcp_server(&workspace, allow_write, token, allowed_tools)?;
    server
        .serve_stdio()
        .await
        .map_err(|e| anyhow::anyhow!("zhuye mcp-serve failed: {e}"))
}

fn resolve_scoped_path(workspace: &Path, rel: Option<&str>) -> Result<PathBuf, ToolError> {
    let ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let candidate = match rel.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) if Path::new(p).is_absolute() => PathBuf::from(p),
        Some(p) => ws.join(p),
        None => return Ok(ws),
    };
    // 修复原因/依据：目标不存在时 canonicalize 失败并原样保留 `..`，直接 starts_with(&ws) 会放行逃逸路径。
    let resolved = match std::fs::canonicalize(&candidate) {
        Ok(p) => p,
        Err(_) => {
            let mut norm = PathBuf::new();
            for comp in candidate.components() {
                match comp {
                    std::path::Component::ParentDir => {
                        norm.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => norm.push(other.as_os_str()),
                }
            }
            norm
        }
    };
    if !resolved.starts_with(&ws) {
        return Err(ToolError::PermissionDenied {
            reason: format!("path '{}' escapes workspace boundary", resolved.display()),
        });
    }
    Ok(resolved)
}

struct ExposedAstSearchTool;

#[async_trait]
impl Tool for ExposedAstSearchTool {
    fn name(&self) -> &str {
        "ast_search"
    }
    fn description(&self) -> &str {
        "Search codebase using AST pattern (kind:/regex:/query:/text:)."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let raw_pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "ast_search requires non-empty `pattern`".into(),
            })?;
        let ws = ctx.workspace.read().clone();
        let target = resolve_scoped_path(&ws, args.get("path").and_then(|v| v.as_str()))?;
        let normalized = if ["kind:", "regex:", "query:", "text:"]
            .iter()
            .any(|p| raw_pattern.starts_with(p))
        {
            raw_pattern.to_string()
        } else {
            format!("text:{raw_pattern}")
        };
        let pattern =
            CompiledPattern::compile(&normalized).map_err(|e| ToolError::InvalidArgs {
                message: e.to_string(),
            })?;
        let hits = match pattern {
            CompiledPattern::Text(needle) => search_text(&target, &needle, None, 100),
            ref pat => {
                let grid = LanguageGrid::with_defaults();
                search_tree_files(&grid, &target, pat, None, 100)
            }
        }
        .map_err(|e| ToolError::Execution(format!("ast_search failed: {e}")))?;

        let rendered = if hits.is_empty() {
            "No matches found.".to_string()
        } else {
            hits.iter()
                .map(|h| format!("{}:{}:{}: {}", h.file, h.line, h.col, h.text))
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(ToolOutput {
            content: vec![ContentBlock::text(rendered)],
            is_error: false,
            metadata: serde_json::json!({
                "structured_content": {
                    "match_count": hits.len(),
                    "hits": hits,
                }
            }),
            elapsed_ms: 0,
        })
    }
}

struct ExposedCodeGraphTool;

#[async_trait]
impl Tool for ExposedCodeGraphTool {
    fn name(&self) -> &str {
        "code_graph"
    }
    fn description(&self) -> &str {
        "Query workspace code symbol definitions, references, or impact."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let symbol = args
            .get("symbol")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "code_graph requires non-empty `symbol`".into(),
            })?;
        let kind = args
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("definitions");
        let ws = ctx.workspace.read().clone();
        let grid = LanguageGrid::with_defaults();
        let mut graph = CodeGraph::default();
        index_workspace_bounded(&ws, &grid, &mut graph, 400);

        let payload = match kind {
            "definitions" => {
                let defs = graph.find_definitions(symbol);
                serde_json::json!({ "kind": "definitions", "symbol": symbol, "items": defs })
            }
            "references" => {
                let refs = graph.find_references(symbol);
                serde_json::json!({ "kind": "references", "symbol": symbol, "items": refs })
            }
            "impact" => {
                let report = graph.impact_of(symbol);
                serde_json::json!({ "kind": "impact", "symbol": symbol, "report": report })
            }
            other => {
                return Err(ToolError::InvalidArgs {
                    message: format!("unknown code_graph kind '{other}'"),
                });
            }
        };
        let rendered = serde_json::to_string_pretty(&payload).unwrap_or_default();
        Ok(ToolOutput {
            content: vec![ContentBlock::text(rendered)],
            is_error: false,
            metadata: serde_json::json!({ "structured_content": payload }),
            elapsed_ms: 0,
        })
    }
}

fn index_workspace_bounded(
    root: &Path,
    grid: &LanguageGrid,
    graph: &mut CodeGraph,
    max_files: usize,
) {
    let mut stack = vec![root.to_path_buf()];
    let mut indexed = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if indexed >= max_files {
                return;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s == ".git" || name_s == "target" || name_s == "node_modules" {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // 修复原因/依据：path.is_dir() 会跟随符号链接导致索引越出工作区或陷入目录环。
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if grid.for_ext(&path).is_none() {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(&path) else {
                continue;
            };
            if src.len() > 256 * 1024 {
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if graph.index_file(&rel, &src, grid).is_ok() {
                indexed += 1;
            }
        }
    }
}

struct ExposedMemorySearchTool;

#[async_trait]
impl Tool for ExposedMemorySearchTool {
    fn name(&self) -> &str {
        "memory_search"
    }
    fn description(&self) -> &str {
        "Search project and user persistent agent memory."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "memory_search requires non-empty `query`".into(),
            })?;
        let scope_arg = args.get("scope").and_then(|v| v.as_str()).unwrap_or("all");
        let scopes: Vec<MemoryScope> = match scope_arg {
            "project" => vec![MemoryScope::Project],
            "user" => vec![MemoryScope::User],
            _ => vec![MemoryScope::Project, MemoryScope::User],
        };
        let ws = ctx.workspace.read().clone();
        let data_dir = zhuye_config::data_dir().unwrap_or_else(|| ws.join(".zhuye"));
        let store = FileMemoryStore::with_user_data_dir(&ws, data_dir);
        let q_lower = query.to_ascii_lowercase();
        let mut hits = Vec::new();
        for scope in scopes {
            let agents = store.list_agent_types(scope).unwrap_or_default();
            for agent in agents {
                if let Ok(body) = store.load(scope, &agent) {
                    for (idx, line) in body.lines().enumerate() {
                        if line.to_ascii_lowercase().contains(&q_lower) {
                            hits.push(serde_json::json!({
                                "scope": format!("{scope:?}"),
                                "agent": agent,
                                "line": idx + 1,
                                "text": line.trim(),
                            }));
                        }
                    }
                }
            }
        }
        let payload = serde_json::json!({ "query": query, "hits": hits });
        let rendered = if hits.is_empty() {
            format!("No memory matches for '{query}'.")
        } else {
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        };
        Ok(ToolOutput {
            content: vec![ContentBlock::text(rendered)],
            is_error: false,
            metadata: serde_json::json!({ "structured_content": payload }),
            elapsed_ms: 0,
        })
    }
}

struct ExposedTaskListTool;

#[async_trait]
impl Tool for ExposedTaskListTool {
    fn name(&self) -> &str {
        "task_list"
    }
    fn description(&self) -> &str {
        "List tasks stored under the given task list ID (defaults to 'default')."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let list_id = args
            .get("list_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_string();
        let store = FileTaskStore::with_default_home()
            .map_err(|e| ToolError::Execution(format!("task store init failed: {e}")))?;
        let tasks = store
            .list(&list_id)
            .await
            .map_err(|e| ToolError::Execution(format!("task_list failed: {e}")))?;
        let payload = serde_json::json!({ "list_id": list_id, "tasks": tasks });
        let rendered = if tasks.is_empty() {
            format!("Task list '{list_id}' is empty.")
        } else {
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        };
        Ok(ToolOutput {
            content: vec![ContentBlock::text(rendered)],
            is_error: false,
            metadata: serde_json::json!({ "structured_content": payload }),
            elapsed_ms: 0,
        })
    }
}

struct ExposedLspQueryTool {
    manager: tokio::sync::OnceCell<Arc<zhuye_lsp::LspConnectionManager>>,
}

impl ExposedLspQueryTool {
    fn new() -> Self {
        Self {
            manager: tokio::sync::OnceCell::new(),
        }
    }
}

#[async_trait]
impl Tool for ExposedLspQueryTool {
    fn name(&self) -> &str {
        "lsp_query"
    }
    fn description(&self) -> &str {
        "Query configured LSP servers for definition, references, hover, or diagnostics."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let file = args
            .get("file")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "lsp_query requires non-empty `file`".into(),
            })?;
        let op = args
            .get("op")
            .and_then(|v| v.as_str())
            .unwrap_or("diagnostics");
        let cfg = zhuye_config::load_default();
        if cfg.lsp_servers.servers.is_empty() {
            return Ok(ToolOutput {
                content: vec![ContentBlock::text(format!(
                    "No [lsp_servers] configured for '{op}' on '{file}'. Add `[lsp_servers.<name>]` in config.toml."
                ))],
                is_error: true,
                metadata: serde_json::json!({ "configured_servers": 0 }),
                elapsed_ms: 0,
            });
        }
        let ws = ctx.workspace.read().clone();
        let target = resolve_scoped_path(&ws, Some(file))?;
        // 修复原因/依据：此前每次 lsp_query 都新建并 shutdown 全部 LSP 进程，延迟极高且丢失索引缓存；
        // 改为 OnceCell 惰性初始化并在 mcp-serve 生命周期内复用连接管理器。
        let mgr = self
            .manager
            .get_or_init(|| async {
                let (tx, _rx) = tokio::sync::mpsc::channel(8);
                let mgr = Arc::new(zhuye_lsp::LspConnectionManager::new(tx));
                if let Ok(shapes) = cfg.lsp_server_configs() {
                    for shape in shapes {
                        if let Ok(server_cfg) = zhuye_lsp::LspServerConfig::try_from(shape) {
                            let _ = mgr.start_server(server_cfg).await;
                        }
                    }
                }
                mgr
            })
            .await;
        let tool = zhuye_lsp::LspTool::new(Arc::clone(mgr));
        let line = args.get("line").and_then(|v| v.as_u64()).unwrap_or(1);
        let col = args.get("col").and_then(|v| v.as_u64()).unwrap_or(1);
        let delegated_args = serde_json::json!({
            "action": op,
            "file_path": target.display().to_string(),
            "line": line,
            "character": col,
        });
        tool.execute(ctx, delegated_args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolRequestParams;
    use rmcp::service::ServiceExt;

    #[tokio::test]
    async fn mcp_serve_ast_search_and_code_graph_over_duplex() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("lib.rs"),
            "pub fn hello_zhuye() -> i32 { 42 }\npub fn caller() -> i32 { hello_zhuye() }\n",
        )
        .unwrap();

        let server =
            build_mcp_server(dir.path(), false, None, vec![]).expect("default readonly server");
        let (server_io, client_io) = tokio::io::duplex(32 * 1024);
        let server_task = tokio::spawn(async move { server.serve_transport(server_io).await });
        let client = ServiceExt::serve((), client_io)
            .await
            .expect("client handshake");

        let tools = client.peer().list_all_tools().await.unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(names.contains(&"ast_search"));
        assert!(names.contains(&"code_graph"));
        assert!(names.contains(&"memory_search"));
        assert!(names.contains(&"task_list"));
        assert!(names.contains(&"lsp_query"));

        let res = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("ast_search").with_arguments(
                    serde_json::json!({ "pattern": "hello_zhuye" })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap();
        let sc = res.structured_content.expect("structured content");
        assert!(sc["match_count"].as_u64().unwrap() >= 2);

        let graph_res = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("code_graph").with_arguments(
                    serde_json::json!({ "symbol": "hello_zhuye", "kind": "definitions" })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap();
        let g_sc = graph_res.structured_content.expect("graph structured");
        assert!(!g_sc["items"].as_array().unwrap().is_empty());

        drop(client);
        let _ = server_task.await;
    }
}
