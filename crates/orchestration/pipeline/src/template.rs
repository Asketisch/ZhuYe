//! 极简字符串模板渲染 —— `{{input.X}}` / `{{nodes.X.outputs.Y}}` /
//! `{{topic}}` 占位符。
//!
//! 不引入 `minijinja` / `handlebars`,原因:
//! - 模板语法极简(单层变量查找 + 一层字段访问),无逻辑结构(if / for / filter)。
//! - `prompt` 用 `minijinja` 是 prompt 段落级别,语义不同。
//! - 引入反射依赖会让 `pipeline` 编译开销 + ~50KB,得不偿失。
//!
//! # 语法
//!
//! ```text
//! {{topic}}                          // pipeline 主题
//! {{input.<key>}}                    // runner 自己注入的 input map(key = 字符串)
//! {{nodes.<label>.outputs.<field>}}  // 上游节点 outputs 字段(整型 / 字符串 / 对象都支持)
//! ```
//!
//! # 错误
//!
//! - 未知占位符(`{{foo.bar}}` 但 `foo` 不存在)→ `Render("unknown placeholder: foo")`。
//! - 字段不存在(节点 `prd` 没有 `outputs.result`)→
//!   `Render("missing field 'outputs.result' on node 'prd'")`。
//!
//! 设计上**不**做"静默通过"(默认空串),防止拼错占位符导致 prompt 出现意外空白。

use std::collections::HashMap;

use serde_json::Value;

use crate::error::PipelineError;

/// 渲染模板,替换所有 `{{...}}` 占位符。
///
/// `inputs` = runner 自定义输入(如 plan 节点的 `topic`)。
/// `node_outputs` = 上游节点 outputs(label → outputs Value)。
pub fn render(
    template: &str,
    topic: &str,
    inputs: &HashMap<String, String>,
    node_outputs: &HashMap<String, Value>,
) -> Result<String, PipelineError> {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            // 找到匹配的 `}}`
            if let Some(end_rel) = find_close(template, i + 2) {
                let path = template[i + 2..i + 2 + end_rel].trim();
                let resolved = resolve(path, topic, inputs, node_outputs)?;
                out.push_str(&resolved);
                i = i + 2 + end_rel + 2;
                continue;
            }
        }
        // 普通字符:按 UTF-8 字符边界追加,避免 `bytes[i]` 切割多字节字符。
        let ch_end = next_char_boundary(template, i);
        out.push_str(&template[i..ch_end]);
        i = ch_end;
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    Normal,
    Single,
    Double,
}

/// 面向 shell 命令的模板渲染：根据占位符所在引号上下文自动对插入值转义/单引号包裹，防止命令注入。
pub fn render_shell(
    template: &str,
    topic: &str,
    inputs: &HashMap<String, String>,
    node_outputs: &HashMap<String, Value>,
) -> Result<String, PipelineError> {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut state = QuoteState::Normal;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            if let Some(end_rel) = find_close(template, i + 2) {
                // 修复原因/依据：若占位符前紧邻未转义反斜杠，`Normal` 态 `\'` 会破坏单引号包裹、
                // `Double` 态 `\\"` 会提前闭合双引号，均会导致 POSIX Shell 命令注入。
                if escaped && matches!(state, QuoteState::Normal | QuoteState::Double) {
                    return Err(PipelineError::Render(
                        "placeholder immediately preceded by unescaped backslash is forbidden in shell template".to_string(),
                    ));
                }
                let path = template[i + 2..i + 2 + end_rel].trim();
                let resolved = resolve(path, topic, inputs, node_outputs)?;
                match state {
                    QuoteState::Normal => push_shell_safe_arg(&mut out, &resolved),
                    QuoteState::Single => out.push_str(&resolved.replace('\'', "'\\''")),
                    QuoteState::Double => {
                        for ch in resolved.chars() {
                            if matches!(ch, '\\' | '"' | '$' | '`') {
                                out.push('\\');
                            }
                            out.push(ch);
                        }
                    }
                }
                i = i + 2 + end_rel + 2;
                escaped = false;
                continue;
            }
        }
        let ch_end = next_char_boundary(template, i);
        let seg = &template[i..ch_end];
        out.push_str(seg);
        if seg.len() == 1 {
            let b = seg.as_bytes()[0];
            if escaped {
                escaped = false;
            } else {
                match (state, b) {
                    (QuoteState::Normal, b'\\') | (QuoteState::Double, b'\\') => escaped = true,
                    (QuoteState::Normal, b'\'') => state = QuoteState::Single,
                    (QuoteState::Single, b'\'') => state = QuoteState::Normal,
                    (QuoteState::Normal, b'"') => state = QuoteState::Double,
                    (QuoteState::Double, b'"') => state = QuoteState::Normal,
                    _ => {}
                }
            }
        } else {
            escaped = false;
        }
        i = ch_end;
    }
    Ok(out)
}

fn push_shell_safe_arg(out: &mut String, val: &str) {
    if !val.is_empty()
        && val.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'=')
        })
    {
        out.push_str(val);
    } else {
        out.push('\'');
        for ch in val.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
    }
}

/// 在 `template[start..]` 中找第一个 `}}`,返回相对 start 的偏移。
/// 未找到返回 `None`。
fn find_close(template: &str, start: usize) -> Option<usize> {
    let bytes = template.as_bytes();
    let mut i = start;
    while i + 1 < bytes.len() {
        if bytes[i] == b'}' && bytes[i + 1] == b'}' {
            return Some(i - start);
        }
        i = next_char_boundary(template, i);
    }
    None
}

/// 下一个 UTF-8 字符边界。
fn next_char_boundary(s: &str, i: usize) -> usize {
    let mut j = i + 1;
    while j < s.len() && !s.is_char_boundary(j) {
        j += 1;
    }
    j
}

/// 解析一个路径字符串(`topic` / `input.X` / `nodes.X.outputs.Y`)。
fn resolve(
    path: &str,
    topic: &str,
    inputs: &HashMap<String, String>,
    node_outputs: &HashMap<String, Value>,
) -> Result<String, PipelineError> {
    if path.is_empty() {
        return Err(PipelineError::Render("empty placeholder `{{}}`".into()));
    }
    let segments: Vec<&str> = path.split('.').collect();
    match segments[0] {
        "topic" => {
            // `{{topic}}` 走主题;`{{topic.foo}}` 不允许。
            if segments.len() != 1 {
                return Err(PipelineError::Render(format!(
                    "'topic' takes no subfield, got '{}'",
                    path
                )));
            }
            Ok(topic.to_string())
        }
        "input" => {
            // `{{input.<key>}}` 一层字段。
            if segments.len() != 2 {
                return Err(PipelineError::Render(format!(
                    "'input' requires exactly one key, got '{}'",
                    path
                )));
            }
            inputs
                .get(segments[1])
                .cloned()
                .ok_or_else(|| PipelineError::Render(format!("unknown input '{}'", segments[1])))
        }
        "nodes" => {
            // `{{nodes.<label>.outputs.<field>}}` 或 `{{nodes.<label>.outputs}}`
            // (整段 outputs 序列化为 JSON)。
            if segments.len() < 3 || segments[2] != "outputs" {
                return Err(PipelineError::Render(format!(
                    "expected 'nodes.<label>.outputs[.<field>]', got '{}'",
                    path
                )));
            }
            let label = segments[1];
            let outputs = node_outputs
                .get(label)
                .ok_or_else(|| PipelineError::Render(format!("unknown upstream node '{label}'")))?;
            if segments.len() == 3 {
                // 整段 outputs 序列化为 JSON 字符串。
                Ok(serde_json::to_string_pretty(outputs)
                    .map_err(|e| PipelineError::Render(e.to_string()))?)
            } else if segments.len() == 4 {
                let field = segments[3];
                value_to_string(outputs, field)
            } else {
                Err(PipelineError::Render(format!(
                    "deep path '{}' not supported (max 'nodes.<label>.outputs.<field>')",
                    path
                )))
            }
        }
        "steps" => {
            // 支持 `{{steps.<id>.output}}` / `{{steps.<id>.output.<field>...}}` /
            // `{{steps.<id>.text}}` / `{{steps.<id>.outputs[.<field>...]}}`。
            if segments.len() < 3 {
                return Err(PipelineError::Render(format!(
                    "expected 'steps.<id>.output[.<field>]' or 'steps.<id>.text', got '{}'",
                    path
                )));
            }
            let step_id = segments[1];
            let step_val = node_outputs.get(step_id).ok_or_else(|| {
                PipelineError::Render(format!("unknown upstream step '{step_id}'"))
            })?;
            match segments[2] {
                "text" => {
                    if segments.len() != 3 {
                        return Err(PipelineError::Render(format!(
                            "'steps.{step_id}.text' takes no subfield, got '{}'",
                            path
                        )));
                    }
                    let txt = step_val.get("text").unwrap_or(step_val);
                    json_leaf_to_string(txt, "text")
                }
                "output" | "outputs" => {
                    let base = step_val.get("output").unwrap_or(step_val);
                    if segments.len() == 3 {
                        match base {
                            Value::String(s) => Ok(s.clone()),
                            Value::Null => step_val
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .ok_or_else(|| {
                                    PipelineError::Render(format!(
                                        "step '{step_id}' has empty output"
                                    ))
                                }),
                            Value::Object(obj) if obj.is_empty() => {
                                if let Some(txt) = step_val.get("text").and_then(Value::as_str) {
                                    Ok(txt.to_string())
                                } else {
                                    Ok("{}".to_string())
                                }
                            }
                            other => Ok(serde_json::to_string_pretty(other)
                                .map_err(|e| PipelineError::Render(e.to_string()))?),
                        }
                    } else {
                        let mut cur = base;
                        for (idx, key) in segments[3..].iter().enumerate() {
                            if idx == 0
                                && cur.get(*key).is_none()
                                && let Some(fallback) = step_val.get(*key)
                            {
                                cur = fallback;
                                continue;
                            }
                            cur = cur.get(*key).ok_or_else(|| {
                                PipelineError::Render(format!(
                                    "missing field '{key}' on step '{step_id}' output"
                                ))
                            })?;
                        }
                        json_leaf_to_string(cur, &segments[3..].join("."))
                    }
                }
                other => Err(PipelineError::Render(format!(
                    "expected 'output' or 'text' after 'steps.{step_id}', got '{other}'"
                ))),
            }
        }
        other => Err(PipelineError::Render(format!(
            "unknown placeholder root '{other}' (expected topic / input / nodes / steps)"
        ))),
    }
}

/// 递归渲染 JSON 值中的所有字符串字面量（保留数组与对象结构），支持 `{{steps.<id>.output}}` 与 `{{input.<k>}}`。
pub fn render_json(
    value: &Value,
    topic: &str,
    inputs: &HashMap<String, String>,
    node_outputs: &HashMap<String, Value>,
) -> Result<Value, PipelineError> {
    match value {
        Value::String(s) => Ok(Value::String(render(s, topic, inputs, node_outputs)?)),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(render_json(item, topic, inputs, node_outputs)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), render_json(v, topic, inputs, node_outputs)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn json_leaf_to_string(v: &Value, field: &str) -> Result<String, PipelineError> {
    match v {
        Value::Null => Err(PipelineError::Render(format!("field '{field}' is null"))),
        Value::String(s) => Ok(s.clone()),
        Value::Object(_) | Value::Array(_) => {
            serde_json::to_string_pretty(v).map_err(|e| PipelineError::Render(e.to_string()))
        }
        other => Ok(other.to_string()),
    }
}

/// 在 `outputs` Value 上找 `field`,转换为字符串。
/// - `Value::String(s)` → 原样。
/// - `Value::Null` / 不存在 → 报错(不允许静默通过)。
/// - 其他 JSON 值 → `to_string()` 序列化。
fn value_to_string(outputs: &Value, field: &str) -> Result<String, PipelineError> {
    let v = outputs.get(field).ok_or_else(|| {
        PipelineError::Render(format!(
            "missing field '{field}' on outputs (available: {:?})",
            outputs
                .as_object()
                .map_or_else(|| Default::default(), |o| o.keys().collect::<Vec<_>>())
        ))
    })?;
    match v {
        Value::Null => Err(PipelineError::Render(format!("field '{field}' is null"))),
        Value::String(s) => Ok(s.clone()),
        other => Ok(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_inputs() -> HashMap<String, String> {
        HashMap::new()
    }

    fn empty_outputs() -> HashMap<String, Value> {
        HashMap::new()
    }

    #[test]
    fn no_placeholders_returns_verbatim() {
        let out = render("hello world", "topic-x", &empty_inputs(), &empty_outputs()).unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn renders_topic_placeholder() {
        let out = render(
            "Plan for: {{topic}}",
            "build CLI",
            &empty_inputs(),
            &empty_outputs(),
        )
        .unwrap();
        assert_eq!(out, "Plan for: build CLI");
    }

    #[test]
    fn renders_input_placeholder() {
        let mut inputs = HashMap::new();
        inputs.insert("audience".into(), "engineers".into());
        let out = render(
            "Audience: {{input.audience}}",
            "x",
            &inputs,
            &empty_outputs(),
        )
        .unwrap();
        assert_eq!(out, "Audience: engineers");
    }

    #[test]
    fn renders_node_outputs_field() {
        let mut outs = HashMap::new();
        outs.insert(
            "plan".into(),
            serde_json::json!({ "result": "Use petgraph for 5 nodes" }),
        );
        let out = render(
            "Based on: {{nodes.plan.outputs.result}}",
            "x",
            &empty_inputs(),
            &outs,
        )
        .unwrap();
        assert_eq!(out, "Based on: Use petgraph for 5 nodes");
    }

    #[test]
    fn renders_node_outputs_whole_as_json() {
        let mut outs = HashMap::new();
        outs.insert(
            "plan".into(),
            serde_json::json!({ "result": "x", "metadata": { "a": 1 } }),
        );
        let out = render("Full: {{nodes.plan.outputs}}", "x", &empty_inputs(), &outs).unwrap();
        assert!(out.contains("\"result\""));
        assert!(out.contains("\"x\""));
        assert!(out.contains("\"a\""));
        assert!(out.contains("1"));
    }

    #[test]
    fn unknown_placeholder_root_errors() {
        let err = render("{{foo.bar}}", "t", &empty_inputs(), &empty_outputs()).unwrap_err();
        match err {
            PipelineError::Render(msg) => assert!(msg.contains("foo")),
            other => panic!("expected Render, got {other:?}"),
        }
    }

    #[test]
    fn missing_input_key_errors() {
        let err = render("{{input.ghost}}", "t", &empty_inputs(), &empty_outputs()).unwrap_err();
        match err {
            PipelineError::Render(msg) => assert!(msg.contains("ghost")),
            other => panic!("expected Render, got {other:?}"),
        }
    }

    #[test]
    fn missing_node_outputs_field_errors() {
        let mut outs = HashMap::new();
        outs.insert("plan".into(), serde_json::json!({ "result": "x" }));
        let err = render("{{nodes.plan.outputs.ghost}}", "t", &empty_inputs(), &outs).unwrap_err();
        match err {
            PipelineError::Render(msg) => {
                assert!(msg.contains("ghost"));
                assert!(
                    msg.contains("result"),
                    "should list available fields: {msg}"
                );
            }
            other => panic!("expected Render, got {other:?}"),
        }
    }

    #[test]
    fn empty_placeholder_errors() {
        let err = render("{{}}", "t", &empty_inputs(), &empty_outputs()).unwrap_err();
        assert!(matches!(err, PipelineError::Render(_)));
    }

    #[test]
    fn multiple_placeholders_in_one_template() {
        let mut outs = HashMap::new();
        outs.insert("plan".into(), serde_json::json!({ "result": "use A" }));
        let out = render(
            "Topic={{topic}} Plan={{nodes.plan.outputs.result}}",
            "build X",
            &empty_inputs(),
            &outs,
        )
        .unwrap();
        assert_eq!(out, "Topic=build X Plan=use A");
    }

    #[test]
    fn non_ascii_template_preserves_utf8() {
        // 模板含中文,UTF-8 多字节字符不应被 `next_char_boundary` 切碎。
        let out = render(
            "主题:{{topic}}",
            "构建 CLI",
            &empty_inputs(),
            &empty_outputs(),
        )
        .unwrap();
        assert_eq!(out, "主题:构建 CLI");
    }

    #[test]
    fn renders_steps_output_and_json_recursively() {
        let mut outs = HashMap::new();
        outs.insert(
            "fetch".into(),
            serde_json::json!({
                "text": "ok-text",
                "output": { "nested": { "count": 42 } }
            }),
        );
        outs.insert(
            "plain".into(),
            serde_json::json!({ "text": "hello-plain", "output": {} }),
        );
        let mut inputs = HashMap::new();
        inputs.insert("env".into(), "staging".into());

        let v = serde_json::json!({
            "msg": "{{steps.fetch.output.nested.count}}@{{input.env}}",
            "plain": "{{steps.plain.output}}",
            "raw_text": "{{steps.fetch.text}}",
            "items": ["{{steps.plain.text}}", 7]
        });
        let rendered = render_json(&v, "t", &inputs, &outs).unwrap();
        assert_eq!(rendered["msg"], "42@staging");
        assert_eq!(rendered["plain"], "hello-plain");
        assert_eq!(rendered["raw_text"], "ok-text");
        assert_eq!(rendered["items"], serde_json::json!(["hello-plain", 7]));
    }

    #[test]
    fn render_shell_rejects_placeholder_after_unescaped_backslash() {
        let mut inputs = HashMap::new();
        inputs.insert("x".into(), "$(echo PWN)'".into());
        assert!(render_shell(r"echo \{{input.x}}", "t", &inputs, &empty_outputs()).is_err());
        assert!(render_shell(r#"echo "\{{input.x}}""#, "t", &inputs, &empty_outputs()).is_err());
        // 偶次反斜杠表示字面反斜杠，未处于转义态，应正常渲染。
        assert!(render_shell(r"echo \\{{input.x}}", "t", &inputs, &empty_outputs()).is_ok());
    }
}
