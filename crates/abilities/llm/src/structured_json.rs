//! 结构化 JSON 输出统一原语 —— 名称清洗、平衡括号提取、Schema 校验与降级判定。
//!
//! 纯函数、零 I/O，作为 `llm`、`core`、`goal`、`discussion` 等模块的单一事实源，
//! 消除各处散落的 `find('{')..rfind('}')` 脆弱提取逻辑，并落实
//! `schema_fold.rs` 承诺的「引擎侧校验器强制约束」（按**原始未折叠** schema 校验）。

use std::collections::HashSet;

use serde_json::Value;

use crate::request::{ChatMessage, ContentBlock, ResponseFormat, SystemBlocks};

/// `json_schema.name` 缺省回退名称。
pub const DEFAULT_SCHEMA_NAME: &str = "structured_output";
/// OpenAI `json_schema.name` 最大长度上限。
const MAX_SCHEMA_NAME_LEN: usize = 64;
/// JSON Schema `$ref` 递归校验最大深度（防循环引用或构造性深嵌套导致栈溢出）。
const MAX_VALIDATE_DEPTH: usize = 32;

/// 判断 `ResponseFormat` 是否要求 JSON 结构化输出（`Text` 与 `None` 均为纯文本）。
pub fn is_structured_format(rf: Option<&ResponseFormat>) -> bool {
    matches!(
        rf,
        Some(ResponseFormat::JsonObject | ResponseFormat::JsonSchema { .. })
    )
}

/// 将任意 schema 名称清洗为 OpenAI 兼容的 `^[a-zA-Z0-9_-]{1,64}$`。
///
/// 修复原因/依据：OpenAI Chat Completions / Responses 对含中文、空格、点号或
/// 超过 64 字符的 `json_schema.name` 直接返回 HTTP 400。
pub fn sanitize_schema_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_SCHEMA_NAME_LEN));
    for ch in name.chars() {
        if out.len() >= MAX_SCHEMA_NAME_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        DEFAULT_SCHEMA_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 剥离成对的 `<think>...</think>` 思考块（大小写不敏感）。
///
/// 修复原因/依据：部分 OpenAI 兼容网关（如 DeepSeek-R1 / Qwen 思考模型代理）
/// 会把思考过程混入 `delta.content` 而非 `delta.reasoning_content`，直接解析必败。
fn strip_think_blocks(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel_start) = lower[cursor..].find("<think>") {
        let start = cursor + rel_start;
        out.push_str(&text[cursor..start]);
        let after_open = start + "<think>".len();
        if let Some(rel_end) = lower[after_open..].find("</think>") {
            cursor = after_open + rel_end + "</think>".len();
        } else {
            // 未闭合的 `<think>` 视为整段思考未收尾，保留余下内容交给后续校验诚实报错。
            out.push_str(&text[start..]);
            return out;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// 收集文本中的 Markdown 代码围栏块（优先返回标注 `json` 的块，忽略语言标签大小写）。
fn fenced_code_blocks(text: &str) -> Vec<&str> {
    let mut json_blocks = Vec::new();
    let mut other_blocks = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = text[cursor..].find("```") {
        let open = cursor + rel_open;
        let body_start_search = open + 3;
        let Some(rel_nl) = text[body_start_search..].find('\n') else {
            break;
        };
        let lang = text[body_start_search..body_start_search + rel_nl]
            .trim()
            .to_ascii_lowercase();
        let body_start = body_start_search + rel_nl + 1;
        let Some(rel_close) = text[body_start..].find("```") else {
            break;
        };
        let body = text[body_start..body_start + rel_close].trim();
        if !body.is_empty() {
            if lang == "json" {
                json_blocks.push(body);
            } else {
                other_blocks.push(body);
            }
        }
        cursor = body_start + rel_close + 3;
    }
    json_blocks.extend(other_blocks);
    json_blocks
}

/// 使用字符串/转义感知的平衡括号扫描器，按顺序提取候选 JSON 对象或数组切片。
///
/// 修复原因/依据：此前多处用 `find('{')..rfind('}')`，一旦前置/后置散文含 `{` 或 `}`
/// （例如 `"参考 {goal} 结论:\n{...}\n备注: {x}"`）就会截出非法片段导致解析失败。
fn scan_balanced_json_candidates(text: &str, objects_only: bool) -> Vec<&str> {
    let mut candidates = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        let is_start = ch == b'{' || (!objects_only && ch == b'[');
        if !is_start {
            i += 1;
            continue;
        }
        if let Some(end) = find_balanced_end(bytes, i) {
            let slice = &text[i..=end];
            if serde_json::from_str::<Value>(slice).is_ok() {
                candidates.push(slice);
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    candidates
}

/// 从 `start` 处（`{` 或 `[`）扫描对应的闭合括号位置，正确跳过 JSON 字符串与转义序列。
fn find_balanced_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut stack: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' => {
                if stack.pop() != Some(b) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// 从可能含 `<think>` 块、Markdown 围栏或前后散文的文本中宽容提取首个合法 JSON 对象文本。
///
/// 供 `goal` / `discussion` / `yolo_llm` 等内部判定器使用；主会话 `ResponseFormat`
/// 严格校验应调用 [`validate_response_json`]（要求输出本身是裸 JSON）。
pub fn extract_json_object(text: &str) -> Option<String> {
    extract_json_inner(text, true)
}

/// 与 [`extract_json_object`] 同源，但允许顶层数组/标量等任意合法 JSON 值。
pub fn extract_json_value(text: &str) -> Option<String> {
    extract_json_inner(text, false)
}

fn extract_json_inner(text: &str, objects_only: bool) -> Option<String> {
    let cleaned = strip_think_blocks(text);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && (!objects_only || val.is_object())
    {
        return Some(trimmed.to_string());
    }
    for block in fenced_code_blocks(trimmed) {
        if let Ok(val) = serde_json::from_str::<Value>(block)
            && (!objects_only || val.is_object())
        {
            return Some(block.to_string());
        }
        if let Some(found) = scan_balanced_json_candidates(block, objects_only).first() {
            return Some((*found).to_string());
        }
    }
    scan_balanced_json_candidates(trimmed, objects_only)
        .first()
        .map(|s| (*s).to_string())
}

/// 严格校验模型最终输出文本是否满足 `ResponseFormat` 契约。
///
/// - `Text` 始终放行；
/// - `JsonObject` 要求 `raw.trim()` 本身就是合法 JSON 对象（拒绝围栏/前后散文）；
/// - `JsonSchema` 要求 `raw.trim()` 本身是合法 JSON 值并通过**原始未折叠** schema 校验。
pub fn validate_response_json(raw: &str, format: &ResponseFormat) -> Result<(), String> {
    match format {
        ResponseFormat::Text => Ok(()),
        ResponseFormat::JsonObject => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("输出为空，期望单个合法 JSON 对象".to_string());
            }
            let val: Value =
                serde_json::from_str(trimmed).map_err(|e| format!("输出不是合法裸 JSON: {e}"))?;
            if !val.is_object() {
                return Err("期望 JSON 对象（{...}），但实际顶层不是对象".to_string());
            }
            Ok(())
        }
        ResponseFormat::JsonSchema { schema, strict, .. } => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("输出为空，期望符合 JSON Schema 的裸 JSON".to_string());
            }
            let val: Value =
                serde_json::from_str(trimmed).map_err(|e| format!("输出不是合法裸 JSON: {e}"))?;
            // 修复原因/依据：strict 折叠会把原可选字段转为允许 `null` 的必填项；
            // 引擎侧校验器若不放行原可选字段的 `null`，会拒绝模型按 strict 约束合法返回的响应。
            validate_json_schema_inner(&val, schema, schema, "$", 0, *strict)
        }
    }
}

/// 纯 Rust JSON Schema 校验器（覆盖 `type` 数组、组合子、`additionalProperties`、`pattern`、`uniqueItems`、`multipleOf`、本地 `$ref`）。
pub fn validate_json_schema(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    validate_json_schema_inner(value, schema, schema, path, 0, false)
}

fn validate_json_schema_inner(
    value: &Value,
    schema: &Value,
    root: &Value,
    path: &str,
    depth: usize,
    allow_null_for_optional: bool,
) -> Result<(), String> {
    if depth > MAX_VALIDATE_DEPTH {
        return Err(format!("{path}: Schema 嵌套或 $ref 递归超过上限"));
    }
    if let Some(b) = schema.as_bool() {
        return if b {
            Ok(())
        } else {
            Err(format!("{path}: Schema 禁止此值（false）"))
        };
    }
    let Some(obj) = schema.as_object() else {
        return Err(format!("{path}: schema 不是对象"));
    };

    // 先解析本地 JSON Pointer `$ref`（如 `#/$defs/Item` 或 `#/definitions/Item`）。
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str)
        && let Some(pointer) = ref_str.strip_prefix('#')
    {
        let target = if pointer.is_empty() {
            root
        } else {
            root.pointer(pointer)
                .ok_or_else(|| format!("{path}: 无法解析 $ref `{ref_str}`"))?
        };
        validate_json_schema_inner(
            value,
            target,
            root,
            path,
            depth + 1,
            allow_null_for_optional,
        )?;
    }

    if let Some(type_val) = obj.get("type") {
        let matched = match type_val {
            Value::String(expected) => matches_json_type(value, expected)?,
            Value::Array(types) => {
                let mut ok = false;
                for item in types {
                    if let Some(expected) = item.as_str()
                        && matches_json_type(value, expected)?
                    {
                        ok = true;
                        break;
                    }
                }
                ok
            }
            _ => return Err(format!("{path}: schema type 字段形态非法")),
        };
        if !matched {
            return Err(format!("{path}: 期望类型 {type_val}"));
        }
    }

    if let Some(expected_const) = obj.get("const")
        && !json_values_equal(value, expected_const)
    {
        return Err(format!("{path}: 必须等于常量 {expected_const}"));
    }

    if let Some(variants) = obj.get("enum").and_then(Value::as_array)
        && !variants.iter().any(|v| json_values_equal(value, v))
    {
        return Err(format!("{path}: 值不在枚举集合内"));
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_json_schema_inner(value, sub, root, path, depth + 1, allow_null_for_optional)?;
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array)
        && !any_of.iter().any(|sub| {
            validate_json_schema_inner(value, sub, root, path, depth + 1, allow_null_for_optional)
                .is_ok()
        })
    {
        return Err(format!("{path}: 未满足 anyOf 中任一分支"));
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|sub| {
                validate_json_schema_inner(
                    value,
                    sub,
                    root,
                    path,
                    depth + 1,
                    allow_null_for_optional,
                )
                .is_ok()
            })
            .count();
        if matches != 1 {
            return Err(format!(
                "{path}: 必须恰好满足 oneOf 的一个分支，实际匹配 {matches} 个"
            ));
        }
    }
    if let Some(not_schema) = obj.get("not")
        && validate_json_schema_inner(
            value,
            not_schema,
            root,
            path,
            depth + 1,
            allow_null_for_optional,
        )
        .is_ok()
    {
        return Err(format!("{path}: 命中了被 not 禁止的分支"));
    }

    if let Some(s) = value.as_str() {
        let len = s.chars().count() as u64;
        if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64)
            && len < min_len
        {
            return Err(format!("{path}: 字符串长度 {len} 小于 minLength {min_len}"));
        }
        if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64)
            && len > max_len
        {
            return Err(format!("{path}: 字符串长度 {len} 超过 maxLength {max_len}"));
        }
        if let Some(pattern) = obj.get("pattern").and_then(Value::as_str) {
            let re = regex::Regex::new(pattern)
                .map_err(|e| format!("{path}: 非法 pattern `{pattern}`: {e}"))?;
            if !re.is_match(s) {
                return Err(format!("{path}: 字符串不匹配 pattern `{pattern}`"));
            }
        }
    }

    if let Some(num) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && num < min
        {
            return Err(format!("{path}: 数值 {num} 小于 minimum {min}"));
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64)
            && num <= ex_min
        {
            return Err(format!(
                "{path}: 数值 {num} 必须严格大于 exclusiveMinimum {ex_min}"
            ));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && num > max
        {
            return Err(format!("{path}: 数值 {num} 大于 maximum {max}"));
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64)
            && num >= ex_max
        {
            return Err(format!(
                "{path}: 数值 {num} 必须严格小于 exclusiveMaximum {ex_max}"
            ));
        }
        if let Some(mult) = obj.get("multipleOf").and_then(Value::as_f64)
            && mult > 0.0
        {
            let ratio = num / mult;
            if (ratio - ratio.round()).abs() > 1e-9 {
                return Err(format!("{path}: 数值 {num} 不是 {mult} 的整数倍"));
            }
        }
    }

    if let Some(map) = value.as_object() {
        let orig_required: HashSet<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .map_or_else(HashSet::new, |reqs| {
                reqs.iter().filter_map(Value::as_str).collect()
            });
        for key in &orig_required {
            if !map.contains_key(*key) {
                return Err(format!("{path}: 缺少必需字段 `{key}`"));
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(props_map) = props {
            for (k, sub_schema) in props_map {
                if let Some(sub_val) = map.get(k) {
                    if allow_null_for_optional
                        && sub_val.is_null()
                        && !orig_required.contains(k.as_str())
                    {
                        continue;
                    }
                    validate_json_schema_inner(
                        sub_val,
                        sub_schema,
                        root,
                        &format!("{path}.{k}"),
                        depth + 1,
                        allow_null_for_optional,
                    )?;
                }
            }
        }
        if let Some(add_prop) = obj.get("additionalProperties") {
            match add_prop {
                Value::Bool(false) => {
                    for key in map.keys() {
                        let allowed = props.is_some_and(|p| p.contains_key(key));
                        if !allowed {
                            return Err(format!("{path}: 不允许额外字段 `{key}`"));
                        }
                    }
                }
                Value::Bool(true) => {}
                sub_schema => {
                    for (key, sub_val) in map {
                        if props.is_some_and(|p| p.contains_key(key)) {
                            continue;
                        }
                        validate_json_schema_inner(
                            sub_val,
                            sub_schema,
                            root,
                            &format!("{path}.{key}"),
                            depth + 1,
                            allow_null_for_optional,
                        )?;
                    }
                }
            }
        }
    }

    if let Some(arr) = value.as_array() {
        let len = arr.len() as u64;
        if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64)
            && len < min_items
        {
            return Err(format!("{path}: 数组长度 {len} 小于 minItems {min_items}"));
        }
        if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64)
            && len > max_items
        {
            return Err(format!("{path}: 数组长度 {len} 超过 maxItems {max_items}"));
        }
        if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            let mut seen = HashSet::with_capacity(arr.len());
            for elem in arr {
                let key = canonical_json_key(elem);
                if !seen.insert(key) {
                    return Err(format!("{path}: uniqueItems 要求数组元素互不相同"));
                }
            }
        }
        if let Some(items_schema) = obj.get("items") {
            match items_schema {
                Value::Array(tuple_schemas) => {
                    for (i, sub_schema) in tuple_schemas.iter().enumerate() {
                        if let Some(elem) = arr.get(i) {
                            validate_json_schema_inner(
                                elem,
                                sub_schema,
                                root,
                                &format!("{path}[{i}]"),
                                depth + 1,
                                allow_null_for_optional,
                            )?;
                        }
                    }
                }
                _ => {
                    for (i, elem) in arr.iter().enumerate() {
                        validate_json_schema_inner(
                            elem,
                            items_schema,
                            root,
                            &format!("{path}[{i}]"),
                            depth + 1,
                            allow_null_for_optional,
                        )?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn matches_json_type(value: &Value, expected: &str) -> Result<bool, String> {
    match expected {
        "object" => Ok(value.is_object()),
        "array" => Ok(value.is_array()),
        "string" => Ok(value.is_string()),
        "number" => Ok(value.is_number()),
        "integer" => Ok(value.as_i64().is_some()
            || value.as_u64().is_some()
            || value
                .as_f64()
                .is_some_and(|f| f.is_finite() && f.fract() == 0.0)),
        "boolean" => Ok(value.is_boolean()),
        "null" => Ok(value.is_null()),
        other => Err(format!("不支持的 schema type `{other}`")),
    }
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) {
                fa == fb
            } else {
                na == nb
            }
        }
        _ => a == b,
    }
}

fn canonical_json_key(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json_key(&map[*k]));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (idx, elem) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_key(elem));
            }
            out.push(']');
            out
        }
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                format!("num:{f}")
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// 检查 system 与 messages 中是否已出现大小写不敏感的 `"json"` 字样。
///
/// 修复原因/依据：OpenAI `response_format: {"type":"json_object"}` 要求消息里必须
/// 出现 `"json"`，否则必报 HTTP 400；Ollama `format: "json"` 缺该词时易产生空白循环。
pub fn has_json_keyword(system: &SystemBlocks, messages: &[ChatMessage]) -> bool {
    let contains_json = |s: &str| s.to_ascii_lowercase().contains("json");
    if system.0.iter().any(|b| contains_json(&b.text)) {
        return true;
    }
    messages.iter().any(|m| match m {
        ChatMessage::System(s) => contains_json(s),
        ChatMessage::User(u) => u
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if contains_json(text))),
        ChatMessage::Assistant(a) => a.text.as_deref().is_some_and(contains_json),
        ChatMessage::Tool(t) => t
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if contains_json(text))),
    })
}

/// 构造请求级尾部结构化输出指令（不改写冻结 system 前缀）。
pub fn format_schema_prompt_instruction(
    format: &ResponseFormat,
    folded_notes: &str,
    include_full_schema: bool,
) -> String {
    match format {
        ResponseFormat::Text => String::new(),
        ResponseFormat::JsonObject => {
            "Respond with a single valid raw JSON object ONLY. \
             Do NOT wrap the output in markdown code fences (```) or add any prose outside the JSON."
                .to_string()
        }
        ResponseFormat::JsonSchema { name, schema, .. } => {
            let mut out = String::new();
            if include_full_schema {
                let schema_str = serde_json::to_string(schema).unwrap_or_else(|_| "{}".into());
                out.push_str(&format!(
                    "Respond with a single valid raw JSON value matching schema `{name}` ONLY. \
                     Do NOT wrap the output in markdown code fences (```) or add any prose outside the JSON.\n\
                     Required JSON Schema:\n{schema_str}"
                ));
            } else {
                out.push_str(&format!(
                    "Respond with a single valid raw JSON value matching schema `{name}` ONLY. \
                     Do NOT wrap the output in markdown code fences (```) or add any prose outside the JSON."
                ));
            }
            if !folded_notes.trim().is_empty() {
                out.push_str(folded_notes);
            }
            out
        }
    }
}

/// 判定上游 HTTP 400 错误消息是否明确因不支持 `response_format` / `json_schema` / `strict` 导致。
///
/// 修复原因/依据：DeepSeek / Qwen / GLM / vLLM / OneAPI 等兼容网关常对 `json_schema`、
/// `strict: true` 或 `text.format` 返回 400；必须精准匹配关键字再降级，防止误吞其他 400。
pub fn is_response_format_unsupported_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "response_format",
        "json_schema",
        "text.format",
        "structured output",
        "structured_output",
        "responsejsonschema",
        "responsemimetype",
        "strict",
        "additionalproperties",
        "invalid schema",
        "unsupported format",
        "grammar",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_schema_name_handles_invalid_chars_and_length() {
        assert_eq!(sanitize_schema_name("my.schema v1!"), "my_schema_v1");
        assert_eq!(sanitize_schema_name("中文名称"), DEFAULT_SCHEMA_NAME);
        assert_eq!(sanitize_schema_name("   "), DEFAULT_SCHEMA_NAME);
        let long = "a".repeat(80);
        assert_eq!(sanitize_schema_name(&long).len(), 64);
    }

    #[test]
    fn extract_json_object_handles_prose_braces_upper_fence_escapes_and_think() {
        let with_noise_braces =
            "参考 {goal} 要求:\n{\"verdict\":\"met\",\"evidence\":[\"ok {a}\"]}\n备注: {done}";
        assert_eq!(
            extract_json_object(with_noise_braces).as_deref(),
            Some(r#"{"verdict":"met","evidence":["ok {a}"]}"#)
        );

        let with_upper_fence = "<think>先分析 {draft}</think>\n说明:\n```JSON\n{\"agreed\":true,\"summary\":\"ok\"}\n```\n结束 {x}";
        assert_eq!(
            extract_json_object(with_upper_fence).as_deref(),
            Some(r#"{"agreed":true,"summary":"ok"}"#)
        );

        let with_escaped_quote = r#"前文 {"msg":"hi \"}\" end","ok":true} 后文"#;
        assert_eq!(
            extract_json_object(with_escaped_quote).as_deref(),
            Some(r#"{"msg":"hi \"}\" end","ok":true}"#)
        );
    }

    #[test]
    fn validate_response_json_rejects_fenced_and_checks_original_constraints() {
        let rf = ResponseFormat::JsonSchema {
            name: "profile".into(),
            schema: json!({
                "type": "object",
                "required": ["code", "age", "tags"],
                "additionalProperties": false,
                "properties": {
                    "code": {"type": "string", "pattern": "^[A-Z]{3}$"},
                    "age": {"type": "integer", "minimum": 18, "exclusiveMaximum": 120},
                    "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true}
                }
            }),
            strict: true,
        };
        assert!(validate_response_json(r#"{"code":"ABC","age":20,"tags":["a","b"]}"#, &rf).is_ok());
        assert!(validate_response_json("```json\n{\"code\":\"ABC\"}\n```", &rf).is_err());
        assert!(
            validate_response_json(r#"{"code":"abc","age":20,"tags":["a"]}"#, &rf)
                .unwrap_err()
                .contains("pattern")
        );
        assert!(
            validate_response_json(r#"{"code":"ABC","age":17,"tags":["a"]}"#, &rf)
                .unwrap_err()
                .contains("minimum")
        );
        assert!(
            validate_response_json(r#"{"code":"ABC","age":20,"tags":["a","a"]}"#, &rf)
                .unwrap_err()
                .contains("uniqueItems")
        );
        assert!(
            validate_response_json(r#"{"code":"ABC","age":20,"tags":["a"],"extra":1}"#, &rf)
                .unwrap_err()
                .contains("extra")
        );
    }

    #[test]
    fn validate_json_schema_supports_type_array_combinators_and_local_ref() {
        let schema = json!({
            "$defs": {
                "Node": {
                    "type": "object",
                    "required": ["value"],
                    "properties": {
                        "value": {"type": ["string", "null"]},
                        "next": {"anyOf": [{"$ref": "#/$defs/Node"}, {"type": "null"}]}
                    }
                }
            },
            "$ref": "#/$defs/Node"
        });
        assert!(
            validate_json_schema(
                &json!({"value": null, "next": {"value": "hi"}}),
                &schema,
                "$"
            )
            .is_ok()
        );
        assert!(validate_json_schema(&json!({"value": 42}), &schema, "$").is_err());
    }

    #[test]
    fn response_format_error_detection_is_targeted() {
        assert!(is_response_format_unsupported_error(
            "Invalid parameter: response_format json_schema is not supported"
        ));
        assert!(is_response_format_unsupported_error(
            "schema strict mode requires additionalProperties: false"
        ));
        assert!(!is_response_format_unsupported_error(
            "messages must contain at least one element"
        ));
    }

    #[test]
    fn validate_response_json_allows_null_for_optional_only_in_strict_mode() {
        let strict_rf = ResponseFormat::JsonSchema {
            name: "verdict".into(),
            schema: json!({
                "type": "object",
                "required": ["verdict"],
                "additionalProperties": false,
                "properties": {
                    "verdict": {"type": "string", "enum": ["met", "unmet"]},
                    "reason": {"type": "string"}
                }
            }),
            strict: true,
        };
        assert!(validate_response_json(r#"{"verdict":"met","reason":null}"#, &strict_rf).is_ok());
        assert!(validate_response_json(r#"{"verdict":null,"reason":"x"}"#, &strict_rf).is_err());

        let non_strict_rf = ResponseFormat::JsonSchema {
            name: "verdict".into(),
            schema: json!({
                "type": "object",
                "required": ["verdict"],
                "properties": {
                    "verdict": {"type": "string"},
                    "reason": {"type": "string"}
                }
            }),
            strict: false,
        };
        assert!(
            validate_response_json(r#"{"verdict":"met","reason":null}"#, &non_strict_rf).is_err()
        );
    }
}
