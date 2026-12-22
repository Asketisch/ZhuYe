//! Strict schema 折叠 —— 把任意 JSON Schema 折进 provider 的 strict 子集。
//!
//! 修复背景(借鉴同类 agent 的 strict-tool-schema 折衷哲学):strict /
//! 结构化输出只支持 JSON Schema 的一个子集;此前不支持的关键字(pattern、
//! minimum、format……)只有两条路 —— 要么原样发送(provider 拒绝或静默
//! 忽略,约束丢失),要么整个放弃 strict。折衷:**支持的关键字保留在
//! schema 里;不支持的关键字从 schema 中移除,但把约束以自然语言写进
//! 补充说明** —— "模型仍读得到,引擎侧校验器仍强制"。
//!
//! 纯函数,零 I/O。折不掉的形态(根节点非 object、任意位置的
//! anyOf/oneOf/not)整体返回 `None`,调用方回退为原样发送(诚实降级,
//! 不编造)。

use std::collections::HashSet;

use serde_json::{Map, Value};

/// 折叠产出:safe schema + 需要以自然语言补充给模型的约束说明。
#[derive(Debug, Clone, PartialEq)]
pub struct FoldedSchema {
    /// 折叠后的 schema(只含 strict 子集关键字;`additionalProperties`
    /// 已按 strict 语义收紧)。
    pub schema: Value,
    /// 被移除约束的自然语言说明(逐条;调用方拼进工具 description /
    /// 请求级尾部补充说明)。
    pub folded_notes: Vec<String>,
}

/// 面向请求线协议的结构化折叠结果（显式携带诚实的 `effective_strict`）。
#[derive(Debug, Clone, PartialEq)]
pub struct FoldedRequestSchema {
    /// 可直接发往 provider 的 JSON Schema。
    pub schema: Value,
    /// 被移除约束及可选字段可空化的自然语言说明（已格式化，空串表示无补充）。
    pub notes: String,
    /// 最终应发送给 provider 的 `strict` 标志（折不掉时诚实降级为 `false`）。
    pub effective_strict: bool,
}

/// 折叠为 strict 子集。根节点必须是 object 且全程不含不可折组合子/$ref,
/// 否则 `None`(调用方必须诚实降级为 `strict = false`,不编造)。
pub fn fold_to_strict(schema: &Value) -> Option<FoldedSchema> {
    // 结构化输出的 strict 形态要求根节点是 object(非 object 根折叠无
    // 意义 —— 直接诚实降级)。
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    let mut notes = Vec::new();
    let folded = fold_node("", schema, &mut notes, 0)?;
    Some(FoldedSchema {
        schema: folded,
        folded_notes: notes,
    })
}

/// 判断节点是否是纯 `{"type": "null"}` 分支（供可空 `anyOf`/`oneOf` 折叠复用）。
fn is_null_branch(node: &Value) -> bool {
    node.as_object()
        .is_some_and(|obj| obj.get("type").and_then(Value::as_str) == Some("null"))
}

/// 若节点是 2 分支且恰有一支为 `null` 的 `anyOf`/`oneOf`，返回非空分支。
fn unwrap_nullable_combinator<'a>(obj: &'a Map<String, Value>) -> Option<&'a Value> {
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = obj.get(key).and_then(Value::as_array)
            && branches.len() == 2
        {
            if is_null_branch(&branches[0]) && !is_null_branch(&branches[1]) {
                return Some(&branches[1]);
            }
            if is_null_branch(&branches[1]) && !is_null_branch(&branches[0]) {
                return Some(&branches[0]);
            }
        }
    }
    None
}

/// 解析节点的 `type` 字段：支持单字符串与可空二元数组（如 `["string", "null"]`）。
/// 返回 `(基础非空类型或 "null", 是否原本允许 null)`。
fn parse_node_type(obj: &Map<String, Value>) -> Option<(&str, bool)> {
    match obj.get("type")? {
        Value::String(s) => Some((s.as_str(), s == "null")),
        Value::Array(arr) => {
            let mut non_null: Option<&str> = None;
            let mut nullable = false;
            for item in arr {
                let s = item.as_str()?;
                if s == "null" {
                    nullable = true;
                } else if non_null.is_none() {
                    non_null = Some(s);
                } else {
                    // 多于一种非空类型的联合无法折进简单 strict 类型。
                    return None;
                }
            }
            match (non_null, nullable) {
                (Some(base), n) => Some((base, n)),
                (None, true) => Some(("null", true)),
                (None, false) => None,
            }
        }
        _ => None,
    }
}

/// 将已折叠属性收紧为可空形态（保持 strict 语义下原可选字段无需编造伪值）。
fn make_folded_node_nullable(node: &mut Value) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    match obj.get("type").cloned() {
        Some(Value::String(t)) if t != "null" => {
            obj.insert(
                "type".into(),
                Value::Array(vec![Value::String(t), Value::String("null".into())]),
            );
        }
        Some(Value::Array(mut arr)) => {
            if !arr.iter().any(|v| v.as_str() == Some("null")) {
                arr.push(Value::String("null".into()));
            }
            obj.insert("type".into(), Value::Array(arr));
        }
        _ => {}
    }
    if let Some(Value::Array(en)) = obj.get_mut("enum")
        && !en.iter().any(Value::is_null)
    {
        en.push(Value::Null);
    }
    if let Some(c) = obj.get("const").cloned()
        && !c.is_null()
    {
        obj.remove("const");
        obj.insert("enum".into(), Value::Array(vec![c, Value::Null]));
    }
}

/// 递归折叠单个节点。`path` 为 JSON Pointer 风格字段路径(_notes 用)。
fn fold_node(path: &str, node: &Value, notes: &mut Vec<String>, depth: usize) -> Option<Value> {
    if depth > 16 {
        // 防御性深度上限(对抗构造性深嵌套;超出视为折不掉)。
        return None;
    }
    let obj = node.as_object()?;
    // 修复原因/依据：此前 `allOf` / `$ref` / `$defs` / `definitions` 会被当成
    // 普通关键字剥离却仍发送 `strict: true`，直接造成 schema 语义丢失或上游 400。
    if obj.contains_key("allOf")
        || obj.contains_key("not")
        || obj.contains_key("$ref")
        || obj.contains_key("$defs")
        || obj.contains_key("definitions")
    {
        return None;
    }
    // 常见现实 schema（Pydantic v2 / Zod `.nullable()`）会把可选字段表示为
    // `anyOf: [T, {"type": "null"}]`；支持 2 分支可空解包，其余组合子诚实放弃。
    let mut nullable_from_combinator = false;
    let effective_obj = if obj.contains_key("anyOf") || obj.contains_key("oneOf") {
        let inner = unwrap_nullable_combinator(obj)?;
        nullable_from_combinator = true;
        inner.as_object()?
    } else {
        obj
    };
    if effective_obj.contains_key("anyOf")
        || effective_obj.contains_key("oneOf")
        || effective_obj.contains_key("allOf")
        || effective_obj.contains_key("not")
        || effective_obj.contains_key("$ref")
    {
        return None;
    }

    let (schema_type, already_nullable) = parse_node_type(effective_obj)?;
    let mut out = Map::new();
    let desc = obj
        .get("description")
        .or_else(|| effective_obj.get("description"))
        .and_then(Value::as_str);
    if let Some(desc) = desc {
        out.insert("description".into(), Value::String(desc.to_string()));
    }
    if nullable_from_combinator || (already_nullable && schema_type != "null") {
        out.insert(
            "type".into(),
            Value::Array(vec![
                Value::String(schema_type.to_string()),
                Value::String("null".into()),
            ]),
        );
    } else {
        out.insert("type".into(), Value::String(schema_type.to_string()));
    }
    match schema_type {
        "object" => {
            let props = effective_obj.get("properties").and_then(Value::as_object)?;
            let orig_required: HashSet<&str> = effective_obj
                .get("required")
                .and_then(Value::as_array)
                .map_or_else(HashSet::new, |arr| {
                    arr.iter().filter_map(Value::as_str).collect()
                });
            let mut new_props = Map::new();
            for (key, sub) in props {
                let sub_path = format!("{path}/{key}");
                let mut folded_sub = fold_node(&sub_path, sub, notes, depth + 1)?;
                // 修复原因/依据：strict 要求 required 覆盖全部属性，原可选字段若不改为
                // nullable 会迫使模型编造伪值；转为可空并在 notes 明确标注。
                if !orig_required.contains(key.as_str()) {
                    make_folded_node_nullable(&mut folded_sub);
                    notes.push(format!(
                        "可选字段(路径 `{sub_path}`): strict 模式下设为必填且允许 null；无值时传 null"
                    ));
                }
                new_props.insert(key.clone(), folded_sub);
            }
            // strict 语义:additionalProperties=false + required 覆盖全部属性。
            out.insert("properties".into(), Value::Object(new_props));
            out.insert("additionalProperties".into(), Value::Bool(false));
            let required: Vec<Value> = props.keys().map(|k| Value::String(k.clone())).collect();
            out.insert("required".into(), Value::Array(required));
        }
        "array" => {
            let items = effective_obj.get("items")?;
            let item_path = format!("{path}[]");
            out.insert(
                "items".into(),
                fold_node(&item_path, items, notes, depth + 1)?,
            );
        }
        "string" | "number" | "integer" | "boolean" | "null" => {}
        _ => return None,
    }
    // 枚举与常量受支持:直接保留（若同时因可选/combinator 可空，补充 null）。
    if let Some(en) = effective_obj.get("enum") {
        let mut en_val = en.clone();
        if (nullable_from_combinator || already_nullable)
            && let Some(arr) = en_val.as_array_mut()
            && !arr.iter().any(Value::is_null)
        {
            arr.push(Value::Null);
        }
        out.insert("enum".into(), en_val);
    }
    if let Some(c) = effective_obj.get("const") {
        if (nullable_from_combinator || already_nullable) && !c.is_null() {
            out.insert("enum".into(), Value::Array(vec![c.clone(), Value::Null]));
        } else {
            out.insert("const".into(), c.clone());
        }
    }
    // 其余关键字:strict 不支持 → 记入说明并移除。
    const SUPPORTED: &[&str] = &[
        "type",
        "description",
        "properties",
        "additionalProperties",
        "required",
        "items",
        "enum",
        "const",
        "anyOf",
        "oneOf",
    ];
    for (key, v) in effective_obj {
        if SUPPORTED.contains(&key.as_str()) {
            continue;
        }
        notes.push(format!(
            "`{}`(路径 `{}`):{} = {}",
            pretty_keyword(key),
            if path.is_empty() { "(root)" } else { path },
            keyword_constraint_text(key),
            compact_value(v)
        ));
    }
    if nullable_from_combinator {
        for (key, v) in obj {
            if SUPPORTED.contains(&key.as_str()) {
                continue;
            }
            notes.push(format!(
                "`{}`(路径 `{}`):{} = {}",
                pretty_keyword(key),
                if path.is_empty() { "(root)" } else { path },
                keyword_constraint_text(key),
                compact_value(v)
            ));
        }
    }
    Some(Value::Object(out))
}

/// 关键字的人类可读约束语义(拼说明用)。
fn keyword_constraint_text(key: &str) -> &'static str {
    match key {
        "pattern" => "必须匹配正则",
        "format" => "必须是格式",
        "minimum" | "exclusiveMinimum" => "最小值",
        "maximum" | "exclusiveMaximum" => "最大值",
        "minLength" => "最小长度",
        "maxLength" => "最大长度",
        "minItems" => "最少元素数",
        "maxItems" => "最多元素数",
        "uniqueItems" => "元素必须唯一",
        "multipleOf" => "必须是倍数",
        _ => "约束",
    }
}

/// 关键字的展示名。
fn pretty_keyword(key: &str) -> &str {
    key
}

/// 值的紧凑序列化(说明用;超 80 字符截断)。
fn compact_value(v: &Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 80 {
        let head: String = s.chars().take(80).collect();
        format!("{head}…")
    } else {
        s
    }
}

/// 把折叠说明拼成一段可附在工具 description 末尾的文本。
pub fn notes_to_description(notes: &[String]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n补充约束(strict 折叠自 JSON Schema,必须遵守):\n");
    for n in notes {
        out.push_str(&format!("- {n}\n"));
    }
    out
}

/// 统一按 provider strict 需求折叠 JSON Schema，并返回诚实的 `effective_strict`。
///
/// 修复原因/依据：此前 `fold_to_strict` 返回 `None` 时仍由调用方发送 `"strict": true`，
/// 导致含 `anyOf`/`oneOf`/`$ref`/非 object 根的 schema 在 OpenAI 与兼容网关必报 HTTP 400。
pub fn fold_schema_with_strict(schema: &Value, strict: bool) -> FoldedRequestSchema {
    fold_schema_with_strict_opts(schema, strict, true)
}

/// 与 [`fold_schema_with_strict`] 同源，允许控制是否把说明合并进根 `description`
/// （Anthropic 将说明放进工具 `description`，避免两处双写浪费 token）。
pub fn fold_schema_with_strict_opts(
    schema: &Value,
    strict: bool,
    merge_notes_into_description: bool,
) -> FoldedRequestSchema {
    if !strict {
        return FoldedRequestSchema {
            schema: schema.clone(),
            notes: String::new(),
            effective_strict: false,
        };
    }
    let Some(mut folded) = fold_to_strict(schema) else {
        return FoldedRequestSchema {
            schema: schema.clone(),
            notes: String::new(),
            effective_strict: false,
        };
    };
    let note = notes_to_description(&folded.folded_notes);
    if merge_notes_into_description
        && !note.is_empty()
        && let Some(obj) = folded.schema.as_object_mut()
    {
        let merged = match obj.get("description").and_then(Value::as_str) {
            Some(existing) if !existing.trim().is_empty() => format!("{existing}{note}"),
            _ => note.trim_start().to_string(),
        };
        obj.insert("description".into(), Value::String(merged));
    }
    FoldedRequestSchema {
        schema: folded.schema,
        notes: note,
        effective_strict: true,
    }
}

/// 统一按 provider strict 需求折叠 JSON Schema（向后兼容旧签名，内部委托 [`fold_schema_with_strict`]）。
pub fn fold_schema_for_provider(schema: &Value, strict: bool) -> (Value, String) {
    let folded = fold_schema_with_strict(schema, strict);
    (folded.schema, folded.notes)
}

/// 为工具定义计算 strict 折叠后的 `(description, parameters, strict)`。
///
/// 不可折叠为 strict 子集时诚实降级为 `strict = false` 并保留原始 schema，
/// 避免直接拒发或触发上游 400。
pub fn fold_tool_parameters(
    description: &str,
    parameters: &Value,
    strict: bool,
) -> (String, Value, bool) {
    if !strict {
        return (description.to_string(), parameters.clone(), false);
    }
    match fold_to_strict(parameters) {
        Some(folded) => {
            let note = notes_to_description(&folded.folded_notes);
            let merged_desc = if note.is_empty() {
                description.to_string()
            } else {
                format!("{description}{note}")
            };
            (merged_desc, folded.schema, true)
        }
        None => (description.to_string(), parameters.clone(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 保留支持的关键字_移除并记录约束() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 3},
                "port": {"type": "integer", "minimum": 1, "maximum": 65535},
                "role": {"type": "string", "enum": ["a", "b"]}
            },
            "required": ["name"]
        });
        let folded = fold_to_strict(&schema).expect("应可折叠");
        // additionalProperties 收紧 + required 覆盖全部属性(strict 语义)。
        assert_eq!(folded.schema["additionalProperties"], json!(false));
        assert_eq!(folded.schema["required"], json!(["name", "port", "role"]));
        // 原可选字段应转为可空并记录说明，避免模型被迫编造假值。
        assert_eq!(
            folded.schema["properties"]["port"]["type"],
            json!(["integer", "null"])
        );
        assert_eq!(
            folded.schema["properties"]["role"]["enum"],
            json!(["a", "b", null])
        );
        assert_eq!(
            folded.schema["properties"]["name"]["type"],
            json!("string"),
            "原 required 字段不应被改为 nullable"
        );
        // 不支持的关键字已移除。
        assert!(
            folded.schema["properties"]["name"]
                .get("minLength")
                .is_none()
        );
        assert!(folded.schema["properties"]["port"].get("minimum").is_none());
        // 说明逐条覆盖被移除的约束与可选字段说明。
        let joined = folded.folded_notes.join("\n");
        assert!(joined.contains("minLength"), "{joined}");
        assert!(joined.contains("minimum"), "{joined}");
        assert!(joined.contains("maximum"), "{joined}");
        assert!(joined.contains("可选字段"), "{joined}");
        let desc = notes_to_description(&folded.folded_notes);
        assert!(desc.contains("补充约束"));
    }

    #[test]
    fn 支持可空type数组与二分支nullable_anyof() {
        let schema = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": {"type": ["string", "null"], "minLength": 1},
                "b": {"anyOf": [{"type": "integer", "minimum": 0}, {"type": "null"}]}
            }
        });
        let folded = fold_to_strict(&schema).expect("nullable 形态应可折叠");
        assert_eq!(
            folded.schema["properties"]["a"]["type"],
            json!(["string", "null"])
        );
        assert_eq!(
            folded.schema["properties"]["b"]["type"],
            json!(["integer", "null"])
        );
        let joined = folded.folded_notes.join("\n");
        assert!(joined.contains("minLength"));
        assert!(joined.contains("minimum"));
    }

    #[test]
    fn 根节点非object返回none且严格标志诚实降级() {
        let str_schema = json!({"type": "string"});
        assert!(fold_to_strict(&str_schema).is_none());
        let res = fold_schema_with_strict(&str_schema, true);
        assert!(
            !res.effective_strict,
            "不可折叠 schema 必须诚实降级 strict=false"
        );
        assert_eq!(res.schema, str_schema);
    }

    #[test]
    fn 复杂组合子与ref诚实降级为非strict() {
        for schema in [
            json!({
                "type": "object",
                "properties": {"x": {"anyOf": [{"type": "string"}, {"type": "number"}]}}
            }),
            json!({"type": "object", "not": {"type": "string"}}),
            json!({"type": "object", "allOf": [{"properties": {"a": {"type": "string"}}}]}),
            json!({"type": "object", "properties": {"n": {"$ref": "#/$defs/Node"}}}),
        ] {
            let res = fold_schema_with_strict(&schema, true);
            assert!(
                !res.effective_strict,
                "schema 应降级 strict=false: {schema}"
            );
        }
    }

    #[test]
    fn 嵌套object与array递归折叠且标注数组路径() {
        let schema = json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "items": {"type": "string", "pattern": "^a"},
                    "maxItems": 10
                }
            }
        });
        let folded = fold_to_strict(&schema).expect("应可折叠");
        let item_schema = &folded.schema["properties"]["items"]["items"];
        assert!(item_schema.get("pattern").is_none(), "嵌套层约束同样移除");
        assert!(
            folded.schema["properties"]["items"]
                .get("maxItems")
                .is_none()
        );
        let joined = folded.folded_notes.join("\n");
        assert!(joined.contains("/items[]"), "数组元素路径应含 []: {joined}");
    }
}
