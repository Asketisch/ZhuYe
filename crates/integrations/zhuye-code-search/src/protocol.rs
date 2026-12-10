//! MCP JSON-RPC 2.0 协议契约、工具表定义与降级态应答器。
//!
//! 统一收口 `code-search` 在 Remote / Local / Degraded 三种运行态下暴露的
//! 工具清单与 schema，避免各模式各自维护工具描述引发漂移；并统一经
//! `zhuye_protocol::truncate_str` 保证所有文本响应按 UTF-8 字符边界安全截断。

use serde_json::{Value, json};
use zhuye_protocol::truncate_str;

use crate::config::DegradeReason;

/// 宿主 `zhuye-mcp` 协商的 MCP 协议版本。
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// 本插件上报的 MCP server 名称。
pub const SERVER_NAME: &str = "zhuye-code-search";
/// 单个工具结果文本硬上限（128 KiB），防止大仓库命中或整文件读取撑爆模型上下文。
pub const MAX_OUTPUT_BYTES: usize = 128 * 1024;
/// 读文件默认单次返回字节上限（64 KiB）。
pub const DEFAULT_READ_MAX_BYTES: usize = 64 * 1024;
/// 读文件单次允许请求的最大字节数（256 KiB）。
pub const MAX_READ_BYTES_CAP: usize = 256 * 1024;
/// 搜索单页默认返回文件数。
pub const DEFAULT_SEARCH_LIMIT: usize = 30;
/// 搜索单页允许请求的最大文件数。
pub const MAX_SEARCH_LIMIT: usize = 100;
/// 目录列举默认上限。
pub const DEFAULT_LIST_LIMIT: usize = 200;
/// 目录列举硬上限。
pub const MAX_LIST_LIMIT: usize = 500;

/// 标准暴露工具名常量（Remote / Local / Degraded 共用同一清单）。
pub const TOOL_SEARCH: &str = "code_search";
pub const TOOL_SYMBOL_SEARCH: &str = "code_symbol_search";
pub const TOOL_READ_FILE: &str = "code_read_file";
pub const TOOL_LIST_FILES: &str = "code_list_files";
pub const TOOL_LIST_REPOS: &str = "code_list_repos";
pub const TOOL_LIST_BRANCHES: &str = "code_list_branches";
pub const TOOL_STATUS: &str = "code_status";
pub const TOOL_INDEX_REPO: &str = "code_index_repo";

/// 构造 `initialize` 响应体。
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "serverInfo": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        }
    })
}

/// 构造规范化工具清单（`include_index_repo = false` 时隐藏远程模式不可用的本地建库工具）。
///
/// 所有只读检索工具显式携带 `annotations.readOnlyHint = true`，让宿主
/// `zhuye-mcp::McpToolAdapter` 识别并发安全，避免多路代码检索在工具队列里被串行化。
pub fn tools_list_result(include_index_repo: bool) -> Value {
    let mut tools = vec![
        json!({
            "name": TOOL_SEARCH,
            "description": "使用持久化 trigram 索引极速搜索代码（支持布尔 AND/OR/NOT、正则、sym:/lang:/file:/repo:/branch:/case: 过滤与分页）。适合大型仓库、多仓库与多分支检索；若需核对本地刚修改但未重索引的文件请改用 grep/read。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "检索表达式，如 'lang:rust fn main'、'file:\\.rs$ (auth OR token)'、'case:yes HttpError'。"
                    },
                    "repo": {
                        "type": "string",
                        "description": "可选精确仓库名（如 group/repo）。未填且查询无 repo: 时使用插件默认仓库。"
                    },
                    "branch": {
                        "type": "string",
                        "description": "可选分支名（如 main/develop）。未填且查询无 branch: 时使用插件默认分支。"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": DEFAULT_SEARCH_LIMIT,
                        "description": "每页最多返回匹配文件数。"
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "分页偏移量（与响应 page.next_offset 配合翻页）。"
                    },
                    "context_lines": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10,
                        "default": 2,
                        "description": "Remote 模式下每条命中附带的上下文行数。"
                    }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": TOOL_SYMBOL_SEARCH,
            "description": "基于 Tree-sitter 索引检索函数/类/结构体/接口等符号定义（等价 sym:<pattern>）。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "符号名或正则模式。" },
                    "repo": { "type": "string", "description": "可选精确仓库名。" },
                    "branch": { "type": "string", "description": "可选分支名。" },
                    "lang": { "type": "string", "description": "可选语言过滤，如 rust / go / python / typescript。" },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": DEFAULT_SEARCH_LIMIT
                    },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 }
                },
                "required": ["pattern"]
            }
        }),
        json!({
            "name": TOOL_READ_FILE,
            "description": "从索引中按仓库/分支/路径读取文件内容（支持按行区间 line..line_end 或字节 offset/max_bytes 分页，禁止一次吞读超大文件）。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "仓库内相对文件路径。" },
                    "repo": { "type": "string", "description": "仓库名；配置了 default_repo 时可省略。" },
                    "branch": { "type": "string", "description": "可选分支或 commit SHA。" },
                    "line": { "type": "integer", "minimum": 1, "description": "起始行号（1-based）。" },
                    "line_end": { "type": "integer", "minimum": 1, "description": "结束行号（需与 line 配合）。" },
                    "offset": { "type": "integer", "minimum": 0, "description": "字节偏移（与 max_bytes 配合续读）。" },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_BYTES_CAP,
                        "default": DEFAULT_READ_MAX_BYTES,
                        "description": "最大返回字节数（默认 64 KiB）。"
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": TOOL_LIST_FILES,
            "description": "列举已索引仓库某分支及目录前缀下的子目录与文件（推荐 depth=1 逐层浏览大仓）。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "仓库名；配置了 default_repo 时可省略。" },
                    "branch": { "type": "string", "description": "可选分支名。" },
                    "dir": { "type": "string", "description": "目录前缀，空字符串表示仓库根目录。" },
                    "depth": { "type": "integer", "enum": [1], "description": "传入 1 仅列当前直接子目录与文件。" },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIST_LIMIT,
                        "default": DEFAULT_LIST_LIMIT
                    }
                }
            }
        }),
        json!({
            "name": TOOL_LIST_REPOS,
            "description": "列出索引服务中当前可用的全部代码仓库及基础统计信息。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": TOOL_LIST_BRANCHES,
            "description": "列出索引仓库跟踪的分支及其已索引 commit 状态（Remote 模式需配置 admin_token）。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "可选仓库名过滤；不传时按默认仓库或列全部。" }
                }
            }
        }),
        json!({
            "name": TOOL_STATUS,
            "description": "查看 code-search 插件当前运行模式（remote/local/degraded）、索引健康度、分片/文档统计与生效配置摘要。",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
    ];

    if include_index_repo {
        tools.push(json!({
            "name": TOOL_INDEX_REPO,
            "description": "将本机指定目录构建或刷新写入本地 trigram 索引并热重载分片（仅 Local 模式可用）。",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string", "description": "本机待索引代码目录的绝对或相对路径。" },
                    "name": { "type": "string", "description": "可选仓库名称（缺省使用目录名）。" }
                },
                "required": ["dir"]
            }
        }));
    }

    json!({ "tools": tools })
}

/// 按 UTF-8 字符边界截断工具输出文本，防止切在多字节字符中间导致异常。
pub fn truncate_for_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let prefix = truncate_str(text, max_bytes);
    format!(
        "{prefix}\n\n[已截断：原始输出共 {} 字节，已按 {} 字节上限安全保留前缀；请缩小查询范围、调小 limit 或改用分页]",
        text.len(),
        max_bytes
    )
}

/// 构造成功的 MCP 工具文本内容响应（自动执行输出字节上限保护）。
pub fn tool_text_ok(text: &str) -> Value {
    let bounded = truncate_for_output(text, MAX_OUTPUT_BYTES);
    json!({
        "content": [{ "type": "text", "text": bounded }],
        "isError": false
    })
}

/// 构造失败的 MCP 工具响应（`isError: true`）。
pub fn tool_text_error(text: &str) -> Value {
    let bounded = truncate_for_output(text, MAX_OUTPUT_BYTES);
    json!({
        "content": [{ "type": "text", "text": bounded }],
        "isError": true
    })
}

/// 构造 JSON-RPC 2.0 成功信封。
pub fn jsonrpc_result(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

/// 构造 JSON-RPC 2.0 错误信封。
pub fn jsonrpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// 降级态统一请求分发（沿用 `zhuye-browser` 同款静态协议模式）。
pub fn degraded_response(method: &str, params: &Value, reason: &DegradeReason) -> Value {
    match method {
        "initialize" => initialize_result(),
        "tools/list" => tools_list_result(true),
        "tools/call" => {
            let tool = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            if tool == TOOL_STATUS {
                return tool_text_error(&format!(
                    "mode: degraded\nstatus: unavailable\ndetail: {}",
                    reason.message()
                ));
            }
            tool_text_error(&format!("[{tool}] {}", reason.message()))
        }
        "ping" => json!({}),
        other => tool_text_error(&format!("method not implemented: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_sets_readonly_annotations_accurately() {
        let remote_tools = tools_list_result(false);
        let arr = remote_tools["tools"].as_array().unwrap();
        assert_eq!(arr.len(), 7);
        for tool in arr {
            assert_eq!(tool["annotations"]["readOnlyHint"], json!(true));
            assert_eq!(tool["inputSchema"]["type"], json!("object"));
        }

        let local_tools = tools_list_result(true);
        let arr_local = local_tools["tools"].as_array().unwrap();
        assert_eq!(arr_local.len(), 8);
        let index_tool = arr_local
            .iter()
            .find(|t| t["name"] == TOOL_INDEX_REPO)
            .unwrap();
        assert_eq!(index_tool["annotations"]["readOnlyHint"], json!(false));
    }

    #[test]
    fn truncate_for_output_preserves_multibyte_utf8_boundaries() {
        let s = "中文检索结果".repeat(20);
        let out = truncate_for_output(&s, 20);
        assert!(out.contains("[已截断："));
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn degraded_mode_exposes_tools_and_actionable_errors() {
        let reason = DegradeReason::RemoteUrlMissing;
        let init = degraded_response("initialize", &Value::Null, &reason);
        assert_eq!(init["protocolVersion"], json!(PROTOCOL_VERSION));
        assert_eq!(init["serverInfo"]["name"], json!(SERVER_NAME));

        let call = degraded_response(
            "tools/call",
            &json!({"name": TOOL_SEARCH, "arguments": {"query": "main"}}),
            &reason,
        );
        assert_eq!(call["isError"], json!(true));
        let text = call["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("base_url"));
    }
}
