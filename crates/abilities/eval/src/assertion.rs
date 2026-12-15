//! # 确定性断言库(F20)
//!
//! 每条断言都是**纯函数**:输入 agent 输出(文本 + 工具调用序列),
//! 输出 pass/fail + 诊断。无模型、无网络、无副作用 —— 这是评测可重复的
//! 前提。
//!
//! ## 为什么不用"打分"而用"断言"
//!
//! 打分(0–100)看起来信息量大,但阈值是拍脑袋定的,改一次阈值历史
//! 数据全废。断言是**可证伪的**:「必须包含 `Result::Ok`」这种要求
//! 要么满足要么不满足,回归时不会因为阈值漂移产生假警报。
//!
//! 需要"质量分"的场景交给 [`crate::judge`],而不是把断言做成打分。

use serde::{Deserialize, Serialize};

use crate::EvalError;

/// 单条断言。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Assertion {
    /// 输出必须包含该子串(大小写敏感)。
    Contains { text: String },
    /// 输出必须**不**包含该子串。
    NotContains { text: String },
    /// 输出必须匹配该正则。
    Matches { pattern: String },
    /// 输出作为 JSON 必须满足给定 JSON Schema 约束。
    JsonSchema { schema: serde_json::Value },
    /// 输出必须等于该字符串(去首尾空白后)。
    Equals { text: String },
    /// 输出长度下限(字符数)。
    MinChars { n: usize },
    /// 输出长度上限(字符数)。
    MaxChars { n: usize },
    /// 必须调用了这些工具(按顺序为子序列)。
    ToolSequence { tools: Vec<String> },
    /// 不得调用任何工具。
    NoTools,
    /// 工具调用次数上限。
    MaxToolCalls { n: usize },
}

impl Assertion {
    /// 断言类型的人读名(报告用)。
    pub fn kind_label(&self) -> &'static str {
        match self {
            Assertion::Contains { .. } => "contains",
            Assertion::NotContains { .. } => "not_contains",
            Assertion::Matches { .. } => "matches",
            Assertion::JsonSchema { .. } => "json_schema",
            Assertion::Equals { .. } => "equals",
            Assertion::MinChars { .. } => "min_chars",
            Assertion::MaxChars { .. } => "max_chars",
            Assertion::ToolSequence { .. } => "tool_sequence",
            Assertion::NoTools => "no_tools",
            Assertion::MaxToolCalls { .. } => "max_tool_calls",
        }
    }

    /// 执行断言。
    ///
    /// `text` 是 agent 最终输出;`tools` 是按调用顺序的工具名。
    pub fn evaluate(&self, text: &str, tools: &[String]) -> AssertionResult {
        match self {
            Assertion::Contains { text: needle } => {
                let ok = text.contains(needle.as_str());
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: if ok {
                        format!("包含 {needle:?}")
                    } else {
                        format!("缺少 {needle:?}")
                    },
                }
            }
            Assertion::NotContains { text: needle } => {
                let ok = !text.contains(needle.as_str());
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: if ok {
                        format!("未包含 {needle:?}")
                    } else {
                        format!("不应包含 {needle:?}")
                    },
                }
            }
            Assertion::Matches { pattern } => {
                // 正则编译失败 → 断言本身非法,记 fail 并给出原因。
                match regex_match(pattern, text) {
                    Ok(true) => AssertionResult {
                        kind: self.kind_label().to_string(),
                        passed: true,
                        detail: format!("匹配 /{pattern}/"),
                    },
                    Ok(false) => AssertionResult {
                        kind: self.kind_label().to_string(),
                        passed: false,
                        detail: format!("不匹配 /{pattern}/"),
                    },
                    Err(e) => AssertionResult {
                        kind: self.kind_label().to_string(),
                        passed: false,
                        detail: format!("非法正则 /{pattern}/: {e}"),
                    },
                }
            }
            Assertion::JsonSchema { schema } => {
                match serde_json::from_str::<serde_json::Value>(text.trim()) {
                    Ok(val) => match validate_json_schema(&val, schema, "$") {
                        Ok(()) => AssertionResult {
                            kind: self.kind_label().to_string(),
                            passed: true,
                            detail: "满足 JSON Schema 约束".to_string(),
                        },
                        Err(reason) => AssertionResult {
                            kind: self.kind_label().to_string(),
                            passed: false,
                            detail: format!("JSON Schema 不匹配: {reason}"),
                        },
                    },
                    Err(e) => AssertionResult {
                        kind: self.kind_label().to_string(),
                        passed: false,
                        detail: format!("输出不是合法 JSON: {e}"),
                    },
                }
            }
            Assertion::Equals { text: expected } => {
                let ok = text.trim() == expected.trim();
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: if ok {
                        "内容相等".to_string()
                    } else {
                        format!(
                            "期望 {:?},实际 {:?}",
                            expected.trim(),
                            truncate(text.trim(), 80)
                        )
                    },
                }
            }
            Assertion::MinChars { n } => {
                let len = text.chars().count();
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: len >= *n,
                    detail: format!("{len} 字符(下限 {n})"),
                }
            }
            Assertion::MaxChars { n } => {
                let len = text.chars().count();
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: len <= *n,
                    detail: format!("{len} 字符(上限 {n})"),
                }
            }
            Assertion::ToolSequence { tools: expected } => {
                let ok = is_subsequence(expected, tools);
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: if ok {
                        format!("工具序列含 {:?}", expected)
                    } else {
                        format!("工具序列 {:?} 不含子序列 {:?}", tools, expected)
                    },
                }
            }
            Assertion::NoTools => {
                let ok = tools.is_empty();
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: if ok {
                        "未调用工具".to_string()
                    } else {
                        format!("调用了 {} 个工具:{tools:?}", tools.len())
                    },
                }
            }
            Assertion::MaxToolCalls { n } => {
                let ok = tools.len() <= *n;
                AssertionResult {
                    kind: self.kind_label().to_string(),
                    passed: ok,
                    detail: format!("{} 次工具调用(上限 {n})", tools.len()),
                }
            }
        }
    }

    /// 构造期校验(未知字段 / 空模式)。
    pub fn validate(&self) -> Result<(), EvalError> {
        match self {
            Assertion::Matches { pattern } => regex_match(pattern, "")
                .map(|_| ())
                .map_err(|e| EvalError::InvalidAssertion(format!("matches /{pattern}/: {e}"))),
            Assertion::JsonSchema { schema } if !schema.is_object() => Err(
                EvalError::InvalidAssertion("json_schema 的 schema 必须是 JSON 对象".to_string()),
            ),
            Assertion::Contains { text } | Assertion::NotContains { text } if text.is_empty() => {
                Err(EvalError::InvalidAssertion(
                    "contains/not_contains 的 text 不能为空".to_string(),
                ))
            }
            Assertion::ToolSequence { tools } if tools.is_empty() => Err(
                EvalError::InvalidAssertion("tool_sequence 不能为空列表".to_string()),
            ),
            _ => Ok(()),
        }
    }
}

/// 单条断言结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    /// 断言类型标签(owned,便于 serde 往返)。
    pub kind: String,
    pub passed: bool,
    pub detail: String,
}

/// 完整正则匹配（由 `regex` crate 驱动，显式拒绝空正则）。
fn regex_match(pattern: &str, text: &str) -> Result<bool, String> {
    if pattern.is_empty() {
        return Err("empty pattern".to_string());
    }
    let re = regex::Regex::new(pattern).map_err(|e| e.to_string())?;
    Ok(re.is_match(text))
}

/// 纯 Rust JSON Schema 常用子集校验（`type` / `required` / `properties` / `items` / `enum` / 数值及长度边界）。
fn validate_json_schema(
    value: &serde_json::Value,
    schema: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Err(format!("{path}: schema 不是对象"));
    };
    if let Some(expected_type) = obj.get("type").and_then(|v| v.as_str()) {
        let ok = match expected_type {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            other => return Err(format!("{path}: 不支持的 schema type `{other}`")),
        };
        if !ok {
            return Err(format!("{path}: 期望类型 `{expected_type}`"));
        }
    }
    if let Some(variants) = obj.get("enum").and_then(|v| v.as_array())
        && !variants.iter().any(|v| v == value)
    {
        return Err(format!("{path}: 值不在枚举集合内"));
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min_len) = obj.get("minLength").and_then(|v| v.as_u64())
            && (len as u64) < min_len
        {
            return Err(format!("{path}: 字符串长度 {len} 小于 minLength {min_len}"));
        }
        if let Some(max_len) = obj.get("maxLength").and_then(|v| v.as_u64())
            && (len as u64) > max_len
        {
            return Err(format!("{path}: 字符串长度 {len} 超过 maxLength {max_len}"));
        }
    }
    if let Some(num) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(|v| v.as_f64())
            && num < min
        {
            return Err(format!("{path}: 数值 {num} 小于 minimum {min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(|v| v.as_f64())
            && num > max
        {
            return Err(format!("{path}: 数值 {num} 大于 maximum {max}"));
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(reqs) = obj.get("required").and_then(|v| v.as_array()) {
            for r in reqs {
                if let Some(key) = r.as_str()
                    && !map.contains_key(key)
                {
                    return Err(format!("{path}: 缺少必需字段 `{key}`"));
                }
            }
        }
        if let Some(props) = obj.get("properties").and_then(|v| v.as_object()) {
            for (k, sub_schema) in props {
                if let Some(sub_val) = map.get(k) {
                    validate_json_schema(sub_val, sub_schema, &format!("{path}.{k}"))?;
                }
            }
        }
    }
    if let Some(arr) = value.as_array()
        && let Some(item_schema) = obj.get("items")
    {
        for (i, elem) in arr.iter().enumerate() {
            validate_json_schema(elem, item_schema, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn regex_lite_match(pattern: &str, text: &str) -> Result<bool, String> {
    if pattern.is_empty() {
        return Err("empty pattern".to_string());
    }
    let mut pat = pattern;
    let anchored_start = pat.starts_with('^');
    if anchored_start {
        pat = &pat[1..];
    }
    let anchored_end = pat.ends_with('$');
    if anchored_end {
        pat = &pat[..pat.len() - 1];
    }
    // 修复原因/依据:此前 `right.is_empty()` 误判 `!anchored_end || rest.is_empty()`,
    // 导致 `^abc.*$` 等带尾部 `$` 的通配全部拒绝非空后缀;且 `.*` 分支绕过了转义解析。
    if let Some((left, right)) = pat.split_once(".*") {
        let left_atoms = parse_atoms(left);
        let right_atoms = parse_atoms(right);
        let Some((l_start, l_end)) = find_atoms(text, &left_atoms) else {
            return Ok(false);
        };
        if anchored_start && l_start != 0 {
            return Ok(false);
        }
        let rest = &text[l_end..];
        if right_atoms.is_empty() {
            return Ok(true);
        }
        if anchored_end {
            return Ok(ends_with_atoms(rest, &right_atoms));
        }
        return Ok(find_atoms(rest, &right_atoms).is_some());
    }
    let atoms = parse_atoms(pat);
    match (anchored_start, anchored_end) {
        (true, true) => Ok(matches_exact_atoms(text, &atoms)),
        (true, false) => Ok(starts_with_atoms(text, &atoms)),
        (false, true) => Ok(ends_with_atoms(text, &atoms)),
        (false, false) => Ok(find_atoms(text, &atoms).is_some()),
    }
}

#[derive(Clone, Copy)]
enum LiteAtom {
    Literal(char),
    Digit,
    Word,
    Space,
}

impl LiteAtom {
    fn matches(self, c: char) -> bool {
        match self {
            LiteAtom::Literal(expected) => c == expected,
            LiteAtom::Digit => c.is_ascii_digit(),
            LiteAtom::Word => c.is_ascii_alphanumeric() || c == '_',
            LiteAtom::Space => c.is_whitespace(),
        }
    }
}

/// 解析极简字面/字符类片段(`\d` / `\w` / `\s` / `\n` / `\t` / 转义字面量)。
fn parse_atoms(pat: &str) -> Vec<LiteAtom> {
    let mut out = Vec::with_capacity(pat.len());
    let mut chars = pat.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('d') => out.push(LiteAtom::Digit),
                Some('w') => out.push(LiteAtom::Word),
                Some('s') => out.push(LiteAtom::Space),
                Some('n') => out.push(LiteAtom::Literal('\n')),
                Some('t') => out.push(LiteAtom::Literal('\t')),
                Some(other) => out.push(LiteAtom::Literal(other)),
                None => out.push(LiteAtom::Literal('\\')),
            }
        } else {
            out.push(LiteAtom::Literal(c));
        }
    }
    out
}

fn match_at(s: &str, atoms: &[LiteAtom]) -> Option<usize> {
    let mut idx = 0;
    for atom in atoms {
        let ch = s[idx..].chars().next()?;
        if !atom.matches(ch) {
            return None;
        }
        idx += ch.len_utf8();
    }
    Some(idx)
}

fn find_atoms(haystack: &str, atoms: &[LiteAtom]) -> Option<(usize, usize)> {
    if atoms.is_empty() {
        return Some((0, 0));
    }
    for (byte_idx, _) in haystack.char_indices() {
        if let Some(len) = match_at(&haystack[byte_idx..], atoms) {
            return Some((byte_idx, byte_idx + len));
        }
    }
    None
}

fn starts_with_atoms(s: &str, atoms: &[LiteAtom]) -> bool {
    match_at(s, atoms).is_some()
}

fn matches_exact_atoms(s: &str, atoms: &[LiteAtom]) -> bool {
    match_at(s, atoms) == Some(s.len())
}

fn ends_with_atoms(s: &str, atoms: &[LiteAtom]) -> bool {
    let s_chars: Vec<char> = s.chars().collect();
    if s_chars.len() < atoms.len() {
        return false;
    }
    s_chars[s_chars.len() - atoms.len()..]
        .iter()
        .zip(atoms.iter())
        .all(|(ch, atom)| atom.matches(*ch))
}

/// `needle` 是否是 `haystack` 的子序列(保持顺序,允许中间插别的)。
fn is_subsequence(needle: &[String], haystack: &[String]) -> bool {
    let mut it = haystack.iter();
    needle.iter().all(|want| it.any(|got| got == want))
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let head: String = s.chars().take(n).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn contains_and_not_contains() {
        let a = Assertion::Contains { text: "Ok".into() };
        assert!(a.evaluate("Result::Ok(1)", &[]).passed);
        assert!(!a.evaluate("Err", &[]).passed);

        let n = Assertion::NotContains {
            text: "panic".into(),
        };
        assert!(n.evaluate("all good", &[]).passed);
        assert!(!n.evaluate("will panic", &[]).passed);
    }

    #[test]
    fn equals_trims_whitespace() {
        let a = Assertion::Equals {
            text: "hello".into(),
        };
        assert!(a.evaluate("  hello\n", &[]).passed);
        assert!(!a.evaluate("hello world", &[]).passed);
    }

    #[test]
    fn char_bounds() {
        assert!(Assertion::MinChars { n: 3 }.evaluate("abc", &[]).passed);
        assert!(!Assertion::MinChars { n: 4 }.evaluate("abc", &[]).passed);
        assert!(Assertion::MaxChars { n: 3 }.evaluate("abc", &[]).passed);
        assert!(!Assertion::MaxChars { n: 2 }.evaluate("abc", &[]).passed);
    }

    #[test]
    fn tool_sequence_is_subsequence() {
        let a = Assertion::ToolSequence {
            tools: tools(&["read", "edit"]),
        };
        assert!(a.evaluate("", &tools(&["read", "grep", "edit"])).passed);
        assert!(!a.evaluate("", &tools(&["edit", "read"])).passed);
        assert!(!a.evaluate("", &tools(&["read"])).passed);
    }

    #[test]
    fn no_tools_and_max_calls() {
        assert!(Assertion::NoTools.evaluate("", &[]).passed);
        assert!(!Assertion::NoTools.evaluate("", &tools(&["bash"])).passed);
        assert!(
            Assertion::MaxToolCalls { n: 2 }
                .evaluate("", &tools(&["a", "b"]))
                .passed
        );
        assert!(
            !Assertion::MaxToolCalls { n: 1 }
                .evaluate("", &tools(&["a", "b"]))
                .passed
        );
    }

    #[test]
    fn regex_lite_basics() {
        assert!(regex_lite_match("^Result", "Result::Ok").unwrap());
        assert!(!regex_lite_match("^Result", "xResult").unwrap());
        assert!(regex_lite_match("Ok$", "Result::Ok").unwrap());
        assert!(regex_lite_match("a.*b", "aXXXb").unwrap());
        assert!(!regex_lite_match("a.*b", "bXXXa").unwrap());
        assert!(regex_lite_match("^a.*z$", "abcz").unwrap());
        // `abczz` 也以 z 结尾 → `^a.*z$` 匹配(`.*` 吞掉倒数第二个 z)。
        assert!(regex_lite_match("^a.*z$", "abczz").unwrap());
        // 不以 z 结尾 → 不匹配。
        assert!(!regex_lite_match("^a.*z$", "abczx").unwrap());
        // `^abc.*$` 允许非空匹配 `.*`。
        assert!(regex_lite_match("^abc.*$", "abc123").unwrap());
        assert!(regex_lite_match("^abc.*$", "abc").unwrap());
        assert!(!regex_lite_match("^abc.*$", "xabc").unwrap());
        // 支持 `\d` / `\w` / `\s`。
        assert!(regex_lite_match(r"^id-\d-\w\sok$", "id-7-A ok").unwrap());
    }

    #[test]
    fn matches_assertion_reports_bad_regex() {
        let a = Assertion::Matches { pattern: "".into() };
        let r = a.evaluate("x", &[]);
        assert!(!r.passed);
        assert!(r.detail.contains("非法正则"), "{}", r.detail);
    }

    #[test]
    fn validate_rejects_empty_fields() {
        assert!(
            Assertion::Contains {
                text: String::new()
            }
            .validate()
            .is_err()
        );
        assert!(
            Assertion::ToolSequence { tools: vec![] }
                .validate()
                .is_err()
        );
        assert!(
            Assertion::Matches { pattern: "".into() }
                .validate()
                .is_err()
        );
        assert!(Assertion::Contains { text: "x".into() }.validate().is_ok());
    }

    #[test]
    fn assertions_serialize_with_tag() {
        let json =
            serde_json::to_string(&Assertion::Contains { text: "x".into() }).expect("serialize");
        assert!(json.contains("\"kind\":\"contains\""), "{json}");
        let back: Assertion = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, Assertion::Contains { text: "x".into() });
    }

    #[test]
    fn unicode_char_counting() {
        // 字符数按 Unicode 计,不是字节数。
        assert!(Assertion::MaxChars { n: 3 }.evaluate("中文测", &[]).passed);
        assert!(!Assertion::MaxChars { n: 2 }.evaluate("中文测", &[]).passed);
    }

    #[test]
    fn full_regex_and_json_schema_assertions_work() {
        let re = Assertion::Matches {
            pattern: r"\b(foo|bar)-[0-9]{2,3}\b".into(),
        };
        assert!(re.evaluate("result foo-12 ok", &[]).passed);
        assert!(!re.evaluate("result foo-1 ok", &[]).passed);

        let schema = Assertion::JsonSchema {
            schema: serde_json::json!({
                "type": "object",
                "required": ["status", "count"],
                "properties": {
                    "status": { "type": "string", "enum": ["ok", "done"] },
                    "count": { "type": "integer", "minimum": 1 }
                }
            }),
        };
        assert!(schema.evaluate(r#"{"status":"ok","count":3}"#, &[]).passed);
        assert!(!schema.evaluate(r#"{"status":"bad","count":0}"#, &[]).passed);
    }
}
