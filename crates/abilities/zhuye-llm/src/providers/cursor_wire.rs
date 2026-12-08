//! Cursor Connect+Protobuf 请求转换、KV Blob 映射与错误分类。

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::cursor_pb::{
    PbField, PbWriter, decode_fields, decode_pb_value, encode_pb_value, pb_field, pb_num, pb_str,
};
use crate::error::LlmError;
use crate::request::{ChatMessage, ChatRequest, ContentBlock, ToolSpec};

pub(crate) const NS_TOOLS: &str = "tools";
const CALL_DYNAMIC_TOOL: &str = "CallDynamicTool";
const NO_TOOL_RESULT: &str = "Tool use was interrupted and did not produce a result.";

pub(crate) struct BuiltCursorRun {
    pub first_client_message: Vec<u8>,
    pub blobs: HashMap<String, Vec<u8>>,
    pub mcp_srv_reply: Vec<u8>,
    pub env_reply: Vec<u8>,
}

/// 生成十六进制小写字符串（用于 SHA-256 与 BidiAppend hex 负载）。
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn sha256_bytes(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).as_slice().to_vec()
}

fn call_id_wire(id: &str) -> String {
    if id.starts_with("call_") {
        id.replacen("__fc_", "\nfc_", 1)
    } else {
        id.to_string()
    }
}

pub(crate) fn bare_tool_name(s: &str) -> &str {
    s.strip_prefix("tools-").unwrap_or(s)
}

fn tool_def_bytes(name: &str, description: &str, schema: &Value) -> Vec<u8> {
    let schema_text = serde_json::to_string(schema).unwrap_or_else(|_| "{}".into());
    let mut d = PbWriter::new();
    d.str(1, name);
    if !description.is_empty() {
        d.str(2, description);
    }
    d.bytes(3, &encode_pb_value(schema));
    d.str(4, NS_TOOLS).str(5, name).str(6, &schema_text);
    d.into_bytes()
}

fn build_env_bytes() -> Vec<u8> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let tmp = std::env::temp_dir().to_string_lossy().into_owned();
    let mut w = PbWriter::new();
    w.str(1, os).str(2, &tmp).str(10, "UTC");
    w.into_bytes()
}

fn tool_catalog_prompt(tools: &[(String, String, Value, String)]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "\n\n<dynamic_tool_catalog>\nThe MCP namespace \"{NS_TOOLS}\" has the tools below. They are reached only through `{CALL_DYNAMIC_TOOL}`, never as tools of their own. Each entry is the exact call to make; its arguments must match the schema given. The schemas are complete, so there is no need to call `GetDynamicTools` first.\n"
    );
    for (name, desc, _, schema_text) in tools {
        s.push_str(&format!(
            "<call>{CALL_DYNAMIC_TOOL}({{\"namespace\":\"{NS_TOOLS}\",\"toolName\":\"{name}\",\"arguments\":{{...}}}})\n{desc}\narguments schema: {schema_text}\n</call>\n"
        ));
    }
    s.push_str("</dynamic_tool_catalog>");
    s
}

/// 将通用 [`ChatRequest`] 转换为 Cursor AgentRunRequest 与内容寻址 JSON Blobs。
pub(crate) fn build_cursor_run(req: &ChatRequest) -> BuiltCursorRun {
    let mut req = req.clone();
    req.fold_system_messages();

    let tools: Vec<(String, String, Value, String)> = req
        .tools
        .iter()
        .map(|t| match t {
            ToolSpec::Function {
                name,
                description,
                parameters,
            } => {
                let schema_text = serde_json::to_string(parameters).unwrap_or_else(|_| "{}".into());
                (
                    name.clone(),
                    description.clone(),
                    parameters.clone(),
                    schema_text,
                )
            }
        })
        .collect();

    let mut json_msgs: Vec<Vec<u8>> = Vec::new();
    let sys_text = req.system.as_single_string().unwrap_or_default();
    let full_sys = format!("{sys_text}{}", tool_catalog_prompt(&tools));
    if !full_sys.trim().is_empty() {
        json_msgs.push(
            serde_json::to_vec(&json!({ "role": "system", "content": full_sys }))
                .unwrap_or_default(),
        );
    }

    let mut pending_calls: Vec<String> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();
    let mut last_user = ".".to_string();

    let flush_results = |pending: &mut Vec<String>,
                         results: &mut Vec<Value>,
                         out: &mut Vec<Vec<u8>>| {
        for call_id in pending.drain(..) {
            results.push(json!({
                "type": "tool-result",
                "toolCallId": call_id_wire(&call_id),
                "toolName": CALL_DYNAMIC_TOOL,
                "result": NO_TOOL_RESULT,
                "experimental_content": [{ "type": "text", "text": NO_TOOL_RESULT }],
                "isError": true,
            }));
        }
        if !results.is_empty() {
            let arr = std::mem::take(results);
            out.push(
                serde_json::to_vec(&json!({ "role": "tool", "content": arr })).unwrap_or_default(),
            );
        }
    };

    for msg in &req.messages {
        match msg {
            ChatMessage::System(_) => {}
            ChatMessage::Tool(tr) => {
                if let Some(pos) = pending_calls.iter().position(|id| id == &tr.call_id) {
                    pending_calls.remove(pos);
                    let raw_text = tr.content_as_text();
                    let parsed_result: Value = serde_json::from_str(&raw_text)
                        .unwrap_or_else(|_| Value::String(raw_text.clone()));
                    let mut obj = json!({
                        "type": "tool-result",
                        "toolCallId": call_id_wire(&tr.call_id),
                        "toolName": CALL_DYNAMIC_TOOL,
                        "result": parsed_result,
                        "experimental_content": [{ "type": "text", "text": raw_text }],
                    });
                    if tr.is_error {
                        obj["isError"] = Value::Bool(true);
                    }
                    tool_results.push(obj);
                }
            }
            ChatMessage::Assistant(asst) => {
                flush_results(&mut pending_calls, &mut tool_results, &mut json_msgs);
                let mut content = Vec::new();
                if let Some(thinking) = asst.thinking.as_deref().filter(|s| !s.trim().is_empty()) {
                    content.push(json!({ "type": "reasoning", "text": thinking }));
                }
                if let Some(text) = asst.text.as_deref().filter(|s| !s.is_empty()) {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for tc in &asst.tool_calls {
                    content.push(json!({
                        "type": "tool-call",
                        "toolCallId": call_id_wire(&tc.id),
                        "toolName": CALL_DYNAMIC_TOOL,
                        "args": {
                            "namespace": NS_TOOLS,
                            "toolName": tc.name,
                            "arguments": tc.arguments,
                        }
                    }));
                    pending_calls.push(tc.id.clone());
                }
                if !content.is_empty() {
                    json_msgs.push(
                        serde_json::to_vec(&json!({ "role": "assistant", "content": content }))
                            .unwrap_or_default(),
                    );
                }
            }
            ChatMessage::User(uc) => {
                flush_results(&mut pending_calls, &mut tool_results, &mut json_msgs);
                let mut content = Vec::new();
                let mut first_txt = String::new();
                for block in &uc.blocks {
                    match block {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            if first_txt.is_empty() {
                                first_txt = text.clone();
                            }
                            content.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::Image { data, mime_type } => {
                            let _b64_unused = base64::engine::general_purpose::STANDARD;
                            content.push(json!({
                                "type": "image",
                                "mimeType": mime_type,
                                "image": { "__type": "Uint8Array", "hex": hex_encode(data) }
                            }));
                        }
                        _ => {}
                    }
                }
                if !first_txt.is_empty() {
                    last_user = first_txt;
                }
                if !content.is_empty() {
                    json_msgs.push(
                        serde_json::to_vec(&json!({ "role": "user", "content": content }))
                            .unwrap_or_default(),
                    );
                }
            }
        }
    }
    flush_results(&mut pending_calls, &mut tool_results, &mut json_msgs);

    let mut blobs = HashMap::new();
    let mut put_blob = |bytes: Vec<u8>| -> Vec<u8> {
        let hash = sha256_bytes(&bytes);
        blobs.insert(hex_encode(&hash), bytes);
        hash
    };

    let mut state = PbWriter::new();
    for msg in json_msgs {
        let id = put_blob(msg);
        state.bytes(1, &id);
    }

    let mid = Uuid::new_v4().to_string();
    let mut user_pb = PbWriter::new();
    user_pb.str(1, &last_user).str(2, &mid).varint(4, 1);
    let user_blob_id = put_blob(user_pb.into_bytes());

    let mut turn_inner = PbWriter::new();
    turn_inner.bytes(1, &user_blob_id).str(10, &mid);
    let mut turn = PbWriter::new();
    turn.bytes(1, &turn_inner.into_bytes());
    let turn_blob_id = put_blob(turn.into_bytes());

    state.bytes(8, &turn_blob_id).varint(10, 1).str(22, "cli");

    let env_bytes = build_env_bytes();
    let mut rc = PbWriter::new();
    rc.bytes(4, &env_bytes);
    let mut mcp = PbWriter::new();
    let mut mcp_srv = PbWriter::new();
    mcp_srv
        .str(1, NS_TOOLS)
        .str(2, NS_TOOLS)
        .str(7, "connected");

    for (name, desc, schema, _) in &tools {
        let def = tool_def_bytes(name, desc, schema);
        rc.bytes(7, &def);
        mcp.bytes(1, &def);
        mcp_srv.bytes(5, &def);
    }

    let mut action_inner = PbWriter::new();
    action_inner.bytes(2, &rc.into_bytes());
    let mut action = PbWriter::new();
    action.bytes(2, &action_inner.into_bytes());

    let model = req.model.trim();
    let mut details = PbWriter::new();
    details.str(1, model).str(3, model).str(4, model);
    let mut requested = PbWriter::new();
    requested.str(1, model);

    let conv_id = Uuid::new_v4().to_string();
    let mut rr = PbWriter::new();
    rr.bytes(1, &state.into_bytes())
        .bytes(2, &action.into_bytes())
        .bytes(3, &details.into_bytes())
        .bytes(4, &mcp.into_bytes())
        .str(5, &conv_id)
        .bytes(9, &requested.into_bytes())
        .varint(19, 1)
        .varint(37, 1);

    let mut first = PbWriter::new();
    first.bytes(1, &rr.into_bytes());

    BuiltCursorRun {
        first_client_message: first.into_bytes(),
        blobs,
        mcp_srv_reply: mcp_srv.into_bytes(),
        env_reply: env_bytes,
    }
}

pub(crate) fn encode_bidi_append(msg: &[u8], run_id: &str, seq: u64) -> Vec<u8> {
    let mut rid = PbWriter::new();
    rid.str(1, run_id);
    let mut w = PbWriter::new();
    w.str(1, &hex_encode(msg))
        .bytes(2, &rid.into_bytes())
        .varint(3, seq);
    w.into_bytes()
}

pub(crate) fn encode_kv_blob_reply(kv_id: u64, blob: Option<&[u8]>) -> Vec<u8> {
    let mut res = PbWriter::new();
    if let Some(b) = blob {
        res.bytes(1, b);
    } else {
        let mut err = PbWriter::new();
        err.str(1, "blob not found");
        res.bytes(2, &err.into_bytes());
    }
    let mut kv = PbWriter::new();
    kv.varint(1, kv_id).bytes(2, &res.into_bytes());
    let mut client_msg = PbWriter::new();
    client_msg.bytes(3, &kv.into_bytes());
    client_msg.into_bytes()
}

pub(crate) fn encode_kv_empty_ack(kv_id: u64) -> Vec<u8> {
    let mut kv = PbWriter::new();
    kv.varint(1, kv_id).bytes(3, &[]);
    let mut client_msg = PbWriter::new();
    client_msg.bytes(3, &kv.into_bytes());
    client_msg.into_bytes()
}

pub(crate) fn encode_exec_reply(
    exec_id_num: u64,
    exec_id_str: &str,
    field_num: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut inner = PbWriter::new();
    inner.bytes(1, payload);
    let mut wrap = PbWriter::new();
    wrap.bytes(1, &inner.into_bytes());
    let mut msg = PbWriter::new();
    msg.varint(1, exec_id_num)
        .str(15, exec_id_str)
        .varint(39, 1)
        .bytes(field_num, &wrap.into_bytes());
    let mut client_msg = PbWriter::new();
    client_msg.bytes(2, &msg.into_bytes());
    client_msg.into_bytes()
}

pub(crate) fn encode_exec_refuse(exec_id_num: u64) -> Vec<u8> {
    let mut throw = PbWriter::new();
    throw.varint(1, exec_id_num).str(2, "not available");
    let mut ctl = PbWriter::new();
    ctl.bytes(2, &throw.into_bytes());
    let mut client_msg = PbWriter::new();
    client_msg.bytes(5, &ctl.into_bytes());
    client_msg.into_bytes()
}

pub(crate) fn encode_exec_close(exec_id_num: u64) -> Vec<u8> {
    let mut complete = PbWriter::new();
    complete.varint(1, exec_id_num);
    let mut ctl = PbWriter::new();
    ctl.bytes(1, &complete.into_bytes());
    let mut client_msg = PbWriter::new();
    client_msg.bytes(5, &ctl.into_bytes());
    client_msg.into_bytes()
}

/// 解析 `mcp_args`（ExecServerMessage 字段 11）的工具调用名、call_id 与 JSON 参数。
pub(crate) fn decode_mcp_call(data: &[u8]) -> (String, String, String) {
    let a = decode_fields(data);
    let mut map = Map::new();
    for kv_f in &a {
        if kv_f.num != 2 {
            continue;
        }
        let ef = decode_fields(kv_f.data);
        let key = pb_str(&ef, 1);
        let val = pb_field(&ef, 2)
            .map(|vf| decode_pb_value(vf.data))
            .unwrap_or(Value::Null);
        map.insert(key, val);
    }
    let explicit_name = pb_str(&a, 5);
    let name = if !explicit_name.is_empty() {
        explicit_name
    } else {
        bare_tool_name(&pb_str(&a, 1)).to_string()
    };
    let raw_cid = pb_str(&a, 3).replace('\n', "__");
    let cid = if !raw_cid.is_empty() {
        raw_cid
    } else {
        format!("call_{}", &Uuid::new_v4().simple().to_string()[..12])
    };
    let args_json = serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".into());
    (cid, name, args_json)
}

/// 从 `TurnEndedUpdate`（shift=0）或 `ModelCallCompletedUpdate`（shift=1）提取 Token 用量。
pub(crate) fn decode_usage(uf: &[PbField<'_>], shift: u32) -> (u32, u32, u32, u32) {
    let inp = pb_num(uf, 1 + shift) as u32;
    let out = pb_num(uf, 2 + shift) as u32;
    let cached = pb_num(uf, 3 + shift) as u32;
    let cache_write = pb_num(uf, 4 + shift) as u32;
    (inp, out, cached, cache_write)
}

/// 将 Connect / HTTP 错误响应映射为结构化 `LlmError`。
pub(crate) fn parse_connect_error(status: u16, raw: &[u8]) -> Option<LlmError> {
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        let obj = v.get("error").unwrap_or(&v);
        let code = obj.get("code").and_then(Value::as_str).unwrap_or("");
        let mut msg = obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(details) = obj.get("details").and_then(Value::as_array) {
            for d in details {
                if let Some(dbg) = d.get("debug").and_then(|x| x.get("details")) {
                    let t = dbg.get("title").and_then(Value::as_str).unwrap_or("");
                    let dt = dbg.get("detail").and_then(Value::as_str).unwrap_or("");
                    let combined = format!("{t}: {dt}").trim_matches([':', ' ']).to_string();
                    if !combined.is_empty() {
                        msg = combined;
                    }
                }
            }
        }
        if code.is_empty() && (200..300).contains(&status) {
            return None;
        }
        let eff_msg = if msg.is_empty() || msg == "Error" {
            if code.is_empty() {
                format!("Cursor HTTP {status}")
            } else {
                code.to_string()
            }
        } else {
            msg
        };
        return Some(classify_connect_error(status, code, &eff_msg));
    }
    if (200..300).contains(&status) {
        return None;
    }
    Some(classify_connect_error(status, "", trimmed))
}

fn classify_connect_error(status: u16, code: &str, msg: &str) -> LlmError {
    let low = msg.to_ascii_lowercase();
    if code == "unauthenticated" || status == 401 || low.contains("expired") {
        let _ = msg;
        return LlmError::Auth;
    }
    if code == "permission_denied"
        || status == 403
        || low.contains("region")
        || low.contains("data retention")
    {
        return LlmError::Provider {
            status: 403,
            message: msg.to_string(),
        };
    }
    if code == "resource_exhausted" || status == 429 || low.contains("quota") {
        return LlmError::RateLimited {
            retry_after_ms: 30_000,
        };
    }
    let now_status = if (200..300).contains(&status) {
        if code == "invalid_argument" { 400 } else { 502 }
    } else {
        status
    };
    let _ = SystemTime::now().duration_since(UNIX_EPOCH);
    LlmError::Provider {
        status: now_status,
        message: msg.to_string(),
    }
}
