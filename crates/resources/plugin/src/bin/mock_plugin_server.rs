//! 测辅 MCP stdio server —— 专供插件宿主（`plugin`）多架构打包、配置透传与审批下限测试使用。
//!
//! 采用按行 JSON-RPC 2.0 over stdio（协议版本 `2025-06-18`，不引入 `rmcp` server 重依赖），
//! 所有日志仅输出 stderr，确保 stdout 干净承载 JSON-RPC 响应。
//!
//! 提供两个工具：
//! - `mock_echo`：只读回显入参 `message`、`ZHUYE_PLUGIN_CONFIG_JSON` 解析结果与 `ZHUYE_HOME` 路径；
//! - `mock_write_note`：非只读示例工具，用于验证外部 MCP server 在宿主内的权限门控下限。

use std::env;
use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

const PROTOCOL_VERSION: &str = "2025-06-18";

fn main() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();
    let mut buf = String::new();

    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": format!("parse error: {err}")},
                });
                if writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err() {
                    break;
                }
                continue;
            }
        };

        // 通知消息无 `id` 字段，按 JSON-RPC 2.0 规范不回写响应。
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let resp = build_rpc_response(id, method, &params);
        if writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

fn build_rpc_response(id: Value, method: &str, params: &Value) -> Value {
    match handle_method(method, params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }),
    }
}

fn handle_method(method: &str, params: &Value) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-plugin-server", "version": "0.1.0"},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "mock_echo",
                    "description": "回显传入消息及宿主注入的插件配置/环境上下文（测试用）",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "message": {"type": "string", "description": "要回显的文本"}
                        },
                        "required": ["message"]
                    },
                    "annotations": {
                        "readOnlyHint": true,
                        "destructiveHint": false
                    }
                },
                {
                    "name": "mock_write_note",
                    "description": "非只读测试工具，用于校验外部 MCP 写入权限门控下限",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "key": {"type": "string"},
                            "value": {"type": "string"}
                        },
                        "required": ["key", "value"]
                    }
                }
            ]
        })),
        "tools/call" => Ok(handle_tool_call(params)),
        other => Err((-32601, format!("method not found: {other}"))),
    }
}

fn read_plugin_config_env() -> Value {
    env::var("ZHUYE_PLUGIN_CONFIG_JSON")
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null)
}

fn handle_tool_call(params: &Value) -> Value {
    let tool = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let config = read_plugin_config_env();
    let zhuye_home = env::var("ZHUYE_HOME").ok();
    let plugin_root = env::var("PLUGIN_ROOT").ok();

    match tool {
        "mock_echo" => {
            let message = args.get("message").and_then(Value::as_str).unwrap_or("");
            let payload = json!({
                "ok": true,
                "echo": message,
                "config": config,
                "zhuye_home": zhuye_home,
                "plugin_root": plugin_root,
            });
            json!({
                "content": [{"type": "text", "text": payload.to_string()}],
                "isError": false,
            })
        }
        "mock_write_note" => {
            let key = args.get("key").and_then(Value::as_str).unwrap_or("");
            let value = args.get("value").and_then(Value::as_str).unwrap_or("");
            let payload = json!({
                "ok": true,
                "key": key,
                "value": value,
                "config": config,
            });
            json!({
                "content": [{"type": "text", "text": payload.to_string()}],
                "isError": false,
            })
        }
        other => json!({
            "content": [{"type": "text", "text": format!("unknown tool: {other}")}],
            "isError": true,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_initialize_list_and_echo_call() {
        let init = handle_method("initialize", &Value::Null).unwrap();
        assert_eq!(init["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["serverInfo"]["name"], "mock-plugin-server");

        let list = handle_method("tools/list", &Value::Null).unwrap();
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "mock_echo");
        assert_eq!(tools[1]["name"], "mock_write_note");

        let call = handle_method(
            "tools/call",
            &json!({"name": "mock_echo", "arguments": {"message": "hello-host"}}),
        )
        .unwrap();
        assert_eq!(call["isError"], false);
        let body: Value =
            serde_json::from_str(call["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["echo"], "hello-host");
    }
}
