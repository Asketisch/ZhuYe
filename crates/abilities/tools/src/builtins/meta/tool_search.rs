//! `tool_search` — 基于 BM25 相关性检索 `ToolRegistry` 工具并返回精简参数 Schema，同时触发延迟工具激活。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::registry::{ToolRegistry, ToolSource};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
const MAX_ACTIVATED_DEFERRED: usize = 64;

struct SearchCandidate {
    name: String,
    description: String,
    source: ToolSource,
    parameters: Value,
    tokens: Vec<String>,
}

/// 持有 registry 引用,基于 BM25 与名称匹配排序，返回精简 schema 并激活延迟工具。
pub struct ToolSearchTool {
    registry: Arc<ToolRegistry>,
}

impl ToolSearchTool {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }

    /// 结合 `zhuye_bm25` 词项评分与精确/子串加权检索工具，附带精简参数 schema。
    fn search(&self, query: &str, limit: usize) -> Vec<(String, String, ToolSource, Value)> {
        let q_raw = query.trim();
        if q_raw.is_empty() {
            return Vec::new();
        }
        let q_lower = q_raw.to_lowercase();
        let query_terms = zhuye_bm25::tokenize(q_raw);
        let entries = self.registry.list_with_source();
        let mut candidates = Vec::with_capacity(entries.len());
        let mut corpus = zhuye_bm25::CorpusStats::new(&query_terms);

        for (name, source) in entries {
            let Some(tool) = self.registry.get(&name) else {
                continue;
            };
            let description = tool.description().to_string();
            let parameters = compact_parameters_schema(&tool.parameters_schema());
            let param_names = collect_param_names(&parameters);
            // 构造多语种检索引擎文档：名称权重更高（重复拼接一次）+ 描述 + 参数名。
            let doc_text = format!("{name} {name} {description} {param_names}");
            let tokens = zhuye_bm25::tokenize(&doc_text);
            corpus.observe(&tokens);
            candidates.push(SearchCandidate {
                name,
                description,
                source,
                parameters,
                tokens,
            });
        }

        let mut scored: Vec<(f64, SearchCandidate)> = candidates
            .into_iter()
            .filter_map(|c| {
                let bm25_score = corpus.score(&c.tokens, 1.5, 0.75);
                let name_lower = c.name.to_lowercase();
                let desc_lower = c.description.to_lowercase();
                let exact_bonus = if name_lower == q_lower {
                    10.0
                } else if name_lower.contains(&q_lower) {
                    4.0
                } else if desc_lower.contains(&q_lower) {
                    1.5
                } else {
                    0.0
                };
                let total = bm25_score + exact_bonus;
                (total > 0.0).then_some((total, c))
            })
            .collect();

        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(_, c)| (c.name, c.description, c.source, c.parameters))
            .collect()
    }
}

fn collect_param_names(schema: &Value) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    props
        .iter()
        .map(|(k, v)| {
            let desc = v.get("description").and_then(Value::as_str).unwrap_or("");
            format!("{k} {desc}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 精简参数 Schema，保留 `type`、`required` 与顶层 `properties` 摘要以控制上下文体积。
pub(crate) fn compact_parameters_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };
    let mut out = Map::new();
    if let Some(t) = obj.get("type") {
        out.insert("type".into(), t.clone());
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let mut compact_props = Map::new();
        for (k, v) in props {
            if let Some(po) = v.as_object() {
                let mut entry = Map::new();
                if let Some(pt) = po.get("type") {
                    entry.insert("type".into(), pt.clone());
                }
                if let Some(en) = po.get("enum") {
                    entry.insert("enum".into(), en.clone());
                }
                if let Some(desc) = po.get("description").and_then(Value::as_str) {
                    let short: String = desc.chars().take(80).collect();
                    let formatted = if desc.chars().count() > 80 {
                        format!("{short}…")
                    } else {
                        short
                    };
                    entry.insert("description".into(), Value::String(formatted));
                }
                compact_props.insert(k.clone(), Value::Object(entry));
            } else {
                compact_props.insert(k.clone(), v.clone());
            }
        }
        out.insert("properties".into(), Value::Object(compact_props));
    }
    if let Some(req) = obj.get("required") {
        out.insert("required".into(), req.clone());
    }
    Value::Object(out)
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.tool_search")
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keyword or phrase to search tool names, descriptions, and parameters"
                },
                "limit": {
                    "type": "number",
                    "description": "Max results (default 20, max 100)"
                }
            },
            "required": ["query"]
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let query =
            args.get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "missing 'query'".into(),
                })?;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map_or(DEFAULT_LIMIT, |n| n as usize)
            .clamp(1, MAX_LIMIT);

        let hits = self.search(query, limit);
        if hits.is_empty() {
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(format!(
                    "No tools matched query '{query}'"
                ))],
                is_error: false,
                metadata: serde_json::json!({"query": query, "count": 0}),
                elapsed_ms: 0,
            });
        }

        // 将命中的延迟工具按发现顺序登记进会话激活列表，供 PreLoop 稳定注入后续请求。
        let mut newly_activated = Vec::new();
        if let Some(slot) = ctx.activated_deferred_tools.as_ref() {
            let mut active = slot.write();
            for (name, _, _, _) in &hits {
                if active.len() >= MAX_ACTIVATED_DEFERRED {
                    break;
                }
                if self.registry.is_deferred_tool(name) && !active.iter().any(|x| x == name) {
                    active.push(name.clone());
                    newly_activated.push(name.clone());
                }
            }
        }

        let mut lines = Vec::with_capacity(hits.len());
        let mut match_details = Vec::with_capacity(hits.len());
        for (name, desc, source, params) in &hits {
            let src = match source {
                ToolSource::Builtin => "builtin",
                ToolSource::Runtime => "runtime",
                ToolSource::Plugin(_) => "plugin",
                ToolSource::Mcp => "mcp",
                ToolSource::Remote => "remote",
            };
            lines.push(format!("{name} [{src}]: {desc}\n  params: {params}"));
            match_details.push(serde_json::json!({
                "name": name,
                "source": src,
                "description": desc,
                "parameters": params,
            }));
        }
        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text(lines.join("\n"))],
            is_error: false,
            metadata: serde_json::json!({
                "query": query,
                "count": hits.len(),
                "tools": hits.iter().map(|(n, _, _, _)| n).collect::<Vec<_>>(),
                "matches": match_details,
                "activated": newly_activated,
            }),
            elapsed_ms: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::ReadTool;

    #[tokio::test]
    async fn search_finds_by_name_and_description() {
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(ReadTool));
        reg.register(Arc::new(ToolSearchTool::new(reg.clone())));

        let slot = Arc::new(parking_lot::RwLock::new(Vec::new()));
        let ctx = ToolContext {
            activated_deferred_tools: Some(slot),
            ..Default::default()
        };

        let tool = ToolSearchTool::new(reg.clone());
        let out = tool
            .execute(ctx, serde_json::json!({"query": "read file"}))
            .await
            .unwrap();
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("read"));
        assert!(text.contains("params:"), "搜索结果必须附带精简参数 schema");
        assert!(
            out.metadata["matches"][0]["parameters"]["properties"].is_object(),
            "metadata.matches 必须包含 parameters schema: {:?}",
            out.metadata
        );
    }

    #[tokio::test]
    async fn search_uses_bm25_and_activates_deferred_mcp_tools() {
        struct MockMcpSearchTool;
        #[async_trait]
        impl Tool for MockMcpSearchTool {
            fn name(&self) -> &str {
                "github_issue_create"
            }
            fn description(&self) -> &str {
                "Open a new repository issue with labels and milestone tracking"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repo": {"type": "string", "description": "Owner/name slug"},
                        "title": {"type": "string", "description": "Issue headline"}
                    },
                    "required": ["repo", "title"]
                })
            }
            async fn execute(&self, _: ToolContext, _: Value) -> Result<ToolOutput, ToolError> {
                unreachable!()
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(ReadTool));
        reg.register_with_source(ToolSource::Mcp, Arc::new(MockMcpSearchTool));
        let slot = Arc::new(parking_lot::RwLock::new(Vec::new()));
        let ctx = ToolContext {
            activated_deferred_tools: Some(slot.clone()),
            ..Default::default()
        };

        let tool = ToolSearchTool::new(reg);
        let out = tool
            .execute(
                ctx,
                serde_json::json!({"query": "milestone repository labels"}),
            )
            .await
            .unwrap();
        assert_eq!(out.metadata["tools"][0], "github_issue_create");
        assert_eq!(*slot.read(), vec!["github_issue_create".to_string()]);
        assert_eq!(out.metadata["activated"][0], "github_issue_create");
    }

    #[test]
    fn empty_query_returns_no_hits() {
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(ReadTool));
        let tool = ToolSearchTool::new(reg);
        assert!(tool.search("   ", 10).is_empty());
    }
}
