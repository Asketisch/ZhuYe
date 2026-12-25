//! MCP Resources 工具 —— `ListMcpResources` / `ReadMcpResource`。
//!
//! v1.2.0 接线:此前仅返回 stub 字符串。现在真正调用 rmcp peer 的
//! `list_all_resources()` / `read_resource()`,把每个连接 server 暴露的
//! resources 拉回给 agent。未连接任何 server 时返回空(而非错误)。

use std::sync::Arc;

use async_trait::async_trait;
use rmcp::model::ResourceContents;
use zhuye_tools::{Tool, ToolContext, ToolError, ToolOutput};

use crate::client::manager::McpConnectionManager;

/// 列出所有已连接 MCP server 暴露的资源。
///
/// 逐个 server 调 `Peer::list_all_resources()`,失败按 server 聚合为告警
/// (不中断其余 server)。返回每行 `server: name <uri>` 的文本清单。
pub struct ListMcpResourcesTool {
    manager: Arc<McpConnectionManager>,
}

impl ListMcpResourcesTool {
    pub fn new(manager: Arc<McpConnectionManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ListMcpResourcesTool {
    fn name(&self) -> &str {
        "ListMcpResources"
    }

    fn description(&self) -> &str {
        "List MCP resources exposed by all connected MCP servers (resources/list). \
         Returns each resource's server, name and URI."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let peers = self.manager.server_peers_with_timeout().await;
        let server_count = peers.len();
        let mut lines: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut errors: Vec<String> = Vec::new();

        for (server, peer, timeout) in peers {
            // 修复原因/依据：补充 per-server 超时，避免远端 MCP server 无响应时无限挂起。
            let result = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                res = tokio::time::timeout(timeout, peer.list_all_resources()) => res,
            };
            match result {
                Ok(Ok(resources)) => {
                    for r in resources {
                        total += 1;
                        lines.push(format!("{}: {} <{}>", server, r.name, r.uri));
                    }
                }
                Ok(Err(e)) => errors.push(format!("{server}: {e}")),
                Err(_) => errors.push(format!(
                    "{server}: resources/list timed out after {}s",
                    timeout.as_secs()
                )),
            }
        }

        let mut body = if total == 0 {
            format!("No MCP resources reported by {server_count} connected server(s).\n")
        } else {
            let mut s = format!("MCP resources ({total}):\n");
            s.push_str(&lines.join("\n"));
            s.push('\n');
            s
        };
        if !errors.is_empty() {
            body.push_str(&format!("\nlisting errors:\n{}\n", errors.join("\n")));
        }

        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text(body)],
            is_error: false,
            metadata: serde_json::json!({
                "servers": server_count,
                "resources": total,
                "errors": errors.len(),
            }),
            elapsed_ms: 0,
        })
    }
}

/// 读取指定 MCP 资源。
///
/// 参数:`server`(目标 server 名)、`uri`(资源 URI)。逐个匹配的 server
/// 调 `Peer::read_resource()`;命中即返回内容(text / blob),找不到则报错。
pub struct ReadMcpResourceTool {
    manager: Arc<McpConnectionManager>,
}

impl ReadMcpResourceTool {
    pub fn new(manager: Arc<McpConnectionManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ReadMcpResourceTool {
    fn name(&self) -> &str {
        "ReadMcpResource"
    }

    fn description(&self) -> &str {
        "Read an MCP resource by URI from a named server (resources/read). \
         Pass `server` (MCP server name) and `uri`."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "server": {
                    "type": "string",
                    "description": "MCP server name (as shown by ListMcpResources)"
                },
                "uri": { "type": "string", "description": "Resource URI to read" },
                "subscribe": {
                    "type": "boolean",
                    "description": "Subscribe to future notifications/resources/updated for this URI"
                },
                "unsubscribe": {
                    "type": "boolean",
                    "description": "Unsubscribe from notifications/resources/updated for this URI"
                }
            },
            "required": ["server", "uri"]
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let server =
            args.get("server")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "ReadMcpResource: missing 'server'".into(),
                })?;
        let uri =
            args.get("uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "ReadMcpResource: missing 'uri'".into(),
                })?;

        let peers = self.manager.server_peers_with_timeout().await;
        let (peer, timeout) = peers
            .iter()
            .find(|(name, _, _)| name == server)
            .map(|(_, p, t)| (Arc::clone(p), *t))
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "ReadMcpResource: server '{server}' not connected (have: {})",
                    peers
                        .iter()
                        .map(|(n, _, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;

        let unsubscribe = args
            .get("unsubscribe")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let subscribe = args
            .get("subscribe")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if unsubscribe {
            self.manager
                .unsubscribe_resource(server, uri)
                .await
                .map_err(|e| ToolError::Execution(format!("ReadMcpResource: {e}")))?;
        }

        let params = rmcp::model::ReadResourceRequestParams::new(uri);
        // 修复原因/依据：与 ListMcpResources 一致，按 server 超时终止挂起的 read_resource。
        let result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = tokio::time::timeout(timeout, peer.read_resource(params)) => res,
        }
        .map_err(|_| {
            ToolError::Execution(format!(
                "ReadMcpResource: server '{server}' timed out after {}s",
                timeout.as_secs()
            ))
        })?
        .map_err(|e| ToolError::Execution(format!("ReadMcpResource: rmcp error: {e}")))?;

        if subscribe {
            self.manager
                .subscribe_resource(server, uri)
                .await
                .map_err(|e| ToolError::Execution(format!("ReadMcpResource: {e}")))?;
        }

        // 按原顺序保留所有内容；非文本资源使用带 URI、MIME 的 JSON 和 base64。
        let mut content = Vec::new();
        let mut descriptors = Vec::new();
        for c in &result.contents {
            match c {
                ResourceContents::TextResourceContents {
                    uri,
                    mime_type,
                    text,
                    ..
                } => {
                    content.push(zhuye_protocol::ContentBlock::text(text.clone()));
                    descriptors.push(
                        serde_json::json!({"uri": uri, "mime_type": mime_type, "kind": "text"}),
                    );
                }
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => {
                    let serialized = serde_json::to_string(c).map_err(|e| {
                        ToolError::Execution(format!("ReadMcpResource: 序列化资源失败: {e}"))
                    })?;
                    content.push(zhuye_protocol::ContentBlock::text(format!(
                        "MCP resource: {serialized}"
                    )));
                    descriptors.push(serde_json::json!({"uri": uri, "mime_type": mime_type, "kind": "blob", "encoding": "base64"}));
                }
                _ => {
                    return Err(ToolError::Execution(
                        "ReadMcpResource: 不支持的资源内容类型".into(),
                    ));
                }
            }
        }
        if content.is_empty() {
            content.push(zhuye_protocol::ContentBlock::text(format!(
                "resource <{uri}>: empty contents"
            )));
        }

        Ok(ToolOutput {
            content,
            is_error: false,
            metadata: serde_json::json!({
                "server": server,
                "uri": uri,
                "contents": result.contents.len(),
                "content_descriptors": descriptors,
                "is_ui_resource": uri.starts_with("ui://"),
                "subscribed": subscribe,
                "unsubscribed": unsubscribe,
            }),
            elapsed_ms: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_tools::Tool;

    /// 无 server 连接时,ListMcpResources 返回空清单(而非错误)。
    #[tokio::test]
    async fn list_mcp_resources_empty_when_no_servers() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::McpLifecycleEvent>(4);
        let mgr = Arc::new(McpConnectionManager::new(tx));
        let tool = ListMcpResourcesTool::new(mgr);
        let out = tool
            .execute(ToolContext::default(), serde_json::json!({}))
            .await
            .expect("list ok");
        assert!(!out.is_error);
        assert_eq!(out.metadata["servers"], 0);
        assert_eq!(out.metadata["resources"], 0);
    }

    /// 缺 server / uri 参数时,ReadMcpResource 返回 InvalidArgs。
    #[tokio::test]
    async fn read_mcp_resource_requires_server_and_uri() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::McpLifecycleEvent>(4);
        let mgr = Arc::new(McpConnectionManager::new(tx));
        let tool = ReadMcpResourceTool::new(mgr);

        let err = tool
            .execute(ToolContext::default(), serde_json::json!({"uri": "x"}))
            .await;
        assert!(matches!(err, Err(ToolError::InvalidArgs { .. })));

        let err = tool
            .execute(ToolContext::default(), serde_json::json!({"server": "s"}))
            .await;
        assert!(matches!(err, Err(ToolError::InvalidArgs { .. })));
    }

    /// server 不存在时,ReadMcpResource 返回 Execution 错误并提示已连接清单。
    #[tokio::test]
    async fn read_mcp_resource_unknown_server_errors() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::McpLifecycleEvent>(4);
        let mgr = Arc::new(McpConnectionManager::new(tx));
        let tool = ReadMcpResourceTool::new(mgr);
        let err = tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"server": "ghost", "uri": "file:///x"}),
            )
            .await
            .expect_err("unknown server");
        match err {
            ToolError::Execution(msg) => assert!(msg.contains("not connected")),
            other => panic!("expected Execution, got {other:?}"),
        }
    }
}
