//! `zhuye mcp-serve` —— 将 Zhuye 只读检索 / 图谱 / 任务能力作为真实 MCP server 通过 stdio 暴露。
//!
//! 构建在 [`super::server_mode`] 的策略模型（只读默认、显式 `--allow-write` + token、
//! 工具白名单）与 `rmcp::ServerHandler` 之上，把工作区能力以标准 MCP `tools/list` /
//! `tools/call` 协议暴露给外部 MCP 客户端（IDE / 桌面宿主 / 其它 Agent）。

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult,
    ContentBlock as McpContent, ErrorData as RmcpError, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig as RmcpServerConfig, Tool as RmcpTool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer, ServiceExt};
use zhuye_protocol::ContentBlock as ZhuyeContentBlock;
use zhuye_tools::{ToolContext, ToolRegistry};

use super::server_mode::{ExposedTool, ServerConfig, ServerError};
use crate::McpError;

/// 将 Zhuye 能力暴露为标准 MCP Server 的运行时适配器（实现 `rmcp::ServerHandler`）。
#[derive(Clone)]
pub struct ZhuyeMcpServer {
    config: ServerConfig,
    workspace: PathBuf,
    tools: Arc<ToolRegistry>,
}

impl ZhuyeMcpServer {
    /// 构造并校验 MCP server 实例。
    ///
    /// 启动前强制执行 [`ServerConfig::validate`]（回环限制、可写必带 token 等安全不变量）。
    pub fn new(
        config: ServerConfig,
        workspace: PathBuf,
        tools: Arc<ToolRegistry>,
    ) -> Result<Self, ServerError> {
        config.validate()?;
        Ok(Self {
            config,
            workspace,
            tools,
        })
    }

    /// 访问生效配置。
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// 通过标准 stdio（stdin/stdout JSON-RPC framing）运行 MCP server 直至对端 EOF。
    pub async fn serve_stdio(self) -> Result<(), McpError> {
        self.serve_transport((tokio::io::stdin(), tokio::io::stdout()))
            .await
    }

    /// 在任意符合 `rmcp::transport::IntoTransport` 的双工流上启动 MCP server 并等待结束。
    pub async fn serve_transport<T, E, A>(self, transport: T) -> Result<(), McpError>
    where
        T: rmcp::transport::IntoTransport<RoleServer, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let running = ServiceExt::serve(self, transport)
            .await
            .map_err(|e| McpError::Initialize(format!("mcp-serve handshake failed: {e}")))?;
        running
            .waiting()
            .await
            .map_err(|e| McpError::Call(format!("mcp-serve exited with error: {e}")))?;
        Ok(())
    }

    fn allowed_specs(&self) -> Vec<ExposedTool> {
        self.config.effective_tools()
    }
}

fn to_rmcp_tool(spec: &ExposedTool) -> RmcpTool {
    let schema_map = spec.input_schema.as_object().cloned().unwrap_or_default();
    RmcpTool::new_with_raw(
        spec.name.clone(),
        Some(Cow::Owned(spec.description.clone())),
        Arc::new(schema_map),
    )
    .annotate(
        ToolAnnotations::new()
            .read_only(spec.read_only)
            .destructive(!spec.read_only),
    )
}

fn zhuye_block_to_mcp(block: ZhuyeContentBlock) -> McpContent {
    match block {
        ZhuyeContentBlock::Text { text } => McpContent::text(text),
        ZhuyeContentBlock::Image { data, mime_type } => McpContent::image(
            base64::engine::general_purpose::STANDARD.encode(data),
            mime_type,
        ),
        other => McpContent::text(serde_json::to_string(&other).unwrap_or_default()),
    }
}

impl ServerHandler for ZhuyeMcpServer {
    fn get_info(&self) -> RmcpServerConfig {
        RmcpServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("zhuye", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "ZhuYe MCP server exposing scoped workspace search, code graph, memory, LSP, and task inspection tools.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, RmcpError> {
        let tools = self.allowed_specs().iter().map(to_rmcp_tool).collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, RmcpError> {
        let Some(spec) = self
            .allowed_specs()
            .into_iter()
            .find(|t| t.name == request.name.as_ref())
        else {
            return Err(RmcpError::method_not_found::<CallToolRequestMethod>());
        };
        // 修复原因/依据：即使外部绕过列表或动态注入写工具，仍在此处依据 allow_write 二次 fail-closed。
        if !spec.read_only && !self.config.allow_write {
            return Err(RmcpError::invalid_request(
                format!("tool '{}' requires allow_write=true", spec.name),
                None,
            ));
        }
        let Some(tool) = self.tools.get(&spec.name) else {
            return Ok(CallToolResult::error(vec![McpContent::text(format!(
                "MCP exposed tool '{}' has no runtime backend registered",
                spec.name
            ))])
            .into());
        };
        let ctx = ToolContext::default();
        ctx.set_workspace(self.workspace.clone());
        let args = serde_json::Value::Object(request.arguments.unwrap_or_default());
        match tool.execute(ctx, args).await {
            Ok(out) => {
                let structured = out.metadata.get("structured_content").cloned();
                let blocks: Vec<McpContent> =
                    out.content.into_iter().map(zhuye_block_to_mcp).collect();
                let mut res = if out.is_error {
                    CallToolResult::error(blocks)
                } else {
                    CallToolResult::success(blocks)
                };
                res.structured_content = structured;
                Ok(res.into())
            }
            Err(err) => Ok(CallToolResult::error(vec![McpContent::text(err.to_string())]).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rmcp::model::CallToolRequestParams;
    use zhuye_tools::{Tool, ToolError, ToolOutput};

    struct MockAstTool;

    #[async_trait]
    impl Tool for MockAstTool {
        fn name(&self) -> &str {
            "ast_search"
        }
        fn description(&self) -> &str {
            "mock ast search"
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
            let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let ws = ctx.workspace.read().display().to_string();
            Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(format!(
                    "hit:{pattern}@{ws}"
                ))],
                is_error: false,
                metadata: serde_json::json!({
                    "structured_content": { "pattern": pattern, "matches": 1 }
                }),
                elapsed_ms: 1,
            })
        }
    }

    #[tokio::test]
    async fn zhuye_mcp_server_duplex_list_call_and_whitelist_enforcement() {
        let cfg = ServerConfig {
            allowed_tools: vec!["ast_search".to_string()],
            ..Default::default()
        };
        let registry = Arc::new(ToolRegistry::default());
        registry.register(Arc::new(MockAstTool));

        let server = ZhuyeMcpServer::new(cfg, PathBuf::from("/tmp/ws-test"), registry)
            .expect("valid loopback readonly config");

        let (server_io, client_io) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move { server.serve_transport(server_io).await });
        let client = ServiceExt::serve((), client_io)
            .await
            .expect("client handshake");

        let listed = client.peer().list_all_tools().await.expect("list_tools");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name.as_ref(), "ast_search");

        let ok_res = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("ast_search").with_arguments(
                    serde_json::json!({"pattern": "fn main"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .expect("ast_search call ok");
        assert!(!ok_res.is_error.unwrap_or(false));
        assert_eq!(ok_res.structured_content.as_ref().unwrap()["matches"], 1);
        let text = serde_json::to_string(&ok_res.content).unwrap();
        assert!(text.contains("hit:fn main@/tmp/ws-test"), "got: {text}");

        // 未加入白名单的工具必须拒绝（METHOD_NOT_FOUND）
        let blocked = client
            .peer()
            .call_tool(CallToolRequestParams::new("task_list"))
            .await;
        assert!(blocked.is_err(), "unlisted tool must be rejected");

        drop(client);
        let _ = server_task.await;
    }
}
