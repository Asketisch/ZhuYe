//! # Code Mode:批量工具调用执行器(F21)
//!
//! 模型不必「一次喊一个工具」,可以提交一段**工具调用计划**,由引擎批量
//! 执行。省 token(一次往返代替 N 次)、省上下文(结果可聚合)。
//!
//! ## 设计取舍:为什么是「计划」而不是「任意代码」
//!
//! 真 Code Mode 让模型写 Python/JS 直接调工具。代价是**沙箱与权限面**
//! 急剧放大:任意代码意味着任意文件读写、任意网络、任意子进程 —— 每个
//! 都要重新证明权限继承正确。
//!
//! 本实现走 **受限计划**([`CallPlan`]):一串 `(tool, args)`,按顺序执行,
//! 支持 `on_error` 策略与结果引用(`$0.result`)。它拿到 Code Mode 的
//! 主要收益(批量 + 结果串联),而**每一步仍走既有权限/审批链路** ——
//! 不需要为"代码执行"重新论证安全边界。
//!
//! 需要真解释器时,`python_repl` / `node_repl` 作为**独立工具**接入
//! (各自有自己的沙箱判定),不混进本执行器。
//!
//! ## 权限
//!
//! 计划本身不执行任何工具 —— 它只是"把 N 次调用打包提交"。真正的
//! 审批发生在每个工具调用时(由 `ToolExecutionQueue` 走正常链路)。
//! 因此本模块**不引入新的权限绕过面**。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// 单条计划步骤。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    /// 工具名。
    pub tool: String,
    /// 参数。字符串值支持引用前序结果:`"$0.result"` / `"$1.output.text"`。
    #[serde(default)]
    pub args: serde_json::Value,
    /// 该步骤的别名,供后续 `$name.field` 引用。
    #[serde(default)]
    pub bind: Option<String>,
}

/// 出错时的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// 中止后续步骤(默认;保守)。
    #[default]
    Abort,
    /// 跳过失败步骤,继续执行后续(失败结果仍记录)。
    Continue,
}

/// 批量调用计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallPlan {
    #[serde(default)]
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub on_error: OnError,
    /// 最多执行多少步(防模型生成超长计划打爆预算)。
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
}

/// 单计划步数硬顶，防止调用方把 max_steps 设得过大击穿预算或 VM 限制。
pub const MAX_PLAN_STEPS_CAP: usize = 64;

fn default_max_steps() -> usize {
    32
}

impl CallPlan {
    pub fn new(steps: Vec<PlanStep>) -> CallPlan {
        CallPlan {
            steps,
            on_error: OnError::Abort,
            max_steps: default_max_steps(),
        }
    }

    /// 构造期校验。
    pub fn validate(&self) -> Result<(), PlanError> {
        if self.steps.is_empty() {
            return Err(PlanError::Empty);
        }
        let effective_max = self.max_steps.clamp(1, MAX_PLAN_STEPS_CAP);
        if self.steps.len() > effective_max {
            return Err(PlanError::TooManySteps {
                got: self.steps.len(),
                max: effective_max,
            });
        }
        for (i, step) in self.steps.iter().enumerate() {
            if step.tool.trim().is_empty() {
                return Err(PlanError::EmptyToolName { index: i });
            }
            // 引用必须指向**已出现**的步骤(防前向引用造成执行顺序歧义)。
            for r in collect_refs(&step.args) {
                // 仅**实际存在且指向未来**的步骤算前向引用;越界索引
                // (如 $9)由 resolve 阶段报 UnresolvedReference —— 这样
                // 错误信息更准确。
                if let Some(target) = r.step_index()
                    && target >= i
                    && target < self.steps.len()
                {
                    return Err(PlanError::ForwardReference { index: i, target });
                }
            }
        }
        Ok(())
    }
}

/// 计划错误。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlanError {
    #[error("plan has no steps")]
    Empty,
    #[error("plan has {got} steps, exceeding max {max}")]
    TooManySteps { got: usize, max: usize },
    #[error("step {index}: tool name is empty")]
    EmptyToolName { index: usize },
    #[error("step {index} references future step {target}")]
    ForwardReference { index: usize, target: usize },
    #[error("unresolved reference in step {index}: {reference}")]
    UnresolvedReference { index: usize, reference: String },
}

/// 一次步骤执行的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepResult {
    pub index: usize,
    pub tool: String,
    /// 文本输出(聚合后的 content text)。
    pub text: String,
    pub is_error: bool,
    /// 是否因前序失败被跳过。
    pub skipped: bool,
}

/// 批量执行回执。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReceipt {
    pub results: Vec<StepResult>,
    /// 是否有任一步失败。
    pub any_error: bool,
    /// 实际执行(非跳过)的步数。
    pub executed: usize,
    /// 因中止/跳过而未执行的步数。
    pub skipped: usize,
}

impl PlanReceipt {
    /// 人读摘要(进工具输出)。
    pub fn summary(&self) -> String {
        let ok = self
            .results
            .iter()
            .filter(|r| !r.is_error && !r.skipped)
            .count();
        let failed = self.results.iter().filter(|r| r.is_error).count();
        let skipped = self.skipped;
        format!(
            "code_mode: {ok} ok · {failed} failed · {skipped} skipped ({} steps)",
            self.results.len()
        )
    }
}

/// 一条引用(`$0.result` / `$alias.field`)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// 步骤序号或别名。
    pub target: RefTarget,
    /// 字段路径(`result` / `output.text` …)。
    pub field: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefTarget {
    Index(usize),
    Alias(String),
}

impl Ref {
    fn step_index(&self) -> Option<usize> {
        match &self.target {
            RefTarget::Index(i) => Some(*i),
            RefTarget::Alias(_) => None,
        }
    }
}

/// 从 args 里收集所有 `$...` 引用。
fn collect_refs(value: &serde_json::Value) -> Vec<Ref> {
    let mut out = Vec::new();
    walk_refs(value, &mut out);
    out
}

fn walk_refs(value: &serde_json::Value, out: &mut Vec<Ref>) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(r) = parse_ref(s) {
                out.push(r);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                walk_refs(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                walk_refs(v, out);
            }
        }
        _ => {}
    }
}

/// 解析 `$0.result` / `$name.output.text` 形态的引用。
fn parse_ref(s: &str) -> Option<Ref> {
    let body = s.strip_prefix('$')?;
    let (target_part, field) = body.split_once('.')?;
    if field.is_empty() {
        return None;
    }
    let target = if let Ok(idx) = target_part.parse::<usize>() {
        RefTarget::Index(idx)
    } else if target_part.is_empty() {
        return None;
    } else {
        RefTarget::Alias(target_part.to_string())
    };
    Some(Ref {
        target,
        field: field.to_string(),
    })
}

/// 解析 args 中的引用为实际值。
///
/// `results` 是已执行步骤的结果(`index -> StepResult`),`aliases` 是
/// `bind` 名到索引的映射。解析失败返回错误(不静默替换成空串)。
pub fn resolve_args(
    args: &serde_json::Value,
    step_index: usize,
    results: &HashMap<usize, StepResult>,
    aliases: &HashMap<String, usize>,
) -> Result<serde_json::Value, PlanError> {
    resolve_value(args, step_index, results, aliases)
}

fn resolve_value(
    value: &serde_json::Value,
    step_index: usize,
    results: &HashMap<usize, StepResult>,
    aliases: &HashMap<String, usize>,
) -> Result<serde_json::Value, PlanError> {
    use serde_json::Value;
    Ok(match value {
        Value::String(s) => {
            let Some(r) = parse_ref(s) else {
                return Ok(Value::String(s.clone()));
            };
            let target_idx = match &r.target {
                RefTarget::Index(i) => *i,
                RefTarget::Alias(name) => {
                    *aliases
                        .get(name)
                        .ok_or_else(|| PlanError::UnresolvedReference {
                            index: step_index,
                            reference: s.clone(),
                        })?
                }
            };
            let result =
                results
                    .get(&target_idx)
                    .ok_or_else(|| PlanError::UnresolvedReference {
                        index: step_index,
                        reference: s.clone(),
                    })?;
            // 目前支持两种字段:`result` / `text`(整段文本)与 `is_error`。
            match r.field.as_str() {
                "result" | "text" | "output.text" => Value::String(result.text.clone()),
                "is_error" | "output.is_error" => Value::Bool(result.is_error),
                "tool" | "output.tool" => Value::String(result.tool.clone()),
                _ => {
                    return Err(PlanError::UnresolvedReference {
                        index: step_index,
                        reference: s.clone(),
                    });
                }
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve_value(v, step_index, results, aliases))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), resolve_value(v, step_index, results, aliases)?);
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(tool: &str, args: serde_json::Value) -> PlanStep {
        PlanStep {
            tool: tool.to_string(),
            args,
            bind: None,
        }
    }

    fn ok_result(index: usize, tool: &str, text: &str) -> StepResult {
        StepResult {
            index,
            tool: tool.to_string(),
            text: text.to_string(),
            is_error: false,
            skipped: false,
        }
    }

    #[test]
    fn validate_rejects_empty_plan() {
        let plan = CallPlan::new(vec![]);
        assert_eq!(plan.validate(), Err(PlanError::Empty));
    }

    #[test]
    fn validate_rejects_too_many_steps() {
        let steps: Vec<PlanStep> = (0..40)
            .map(|i| step("echo", serde_json::json!({"text": i.to_string()})))
            .collect();
        let mut plan = CallPlan::new(steps);
        plan.max_steps = 32;
        assert!(matches!(
            plan.validate(),
            Err(PlanError::TooManySteps { .. })
        ));
    }

    #[test]
    fn validate_rejects_empty_tool_name() {
        let plan = CallPlan::new(vec![step("", serde_json::json!({}))]);
        assert_eq!(plan.validate(), Err(PlanError::EmptyToolName { index: 0 }));
    }

    #[test]
    fn validate_rejects_forward_reference() {
        let plan = CallPlan::new(vec![
            step("echo", serde_json::json!({"text": "$1.result"})),
            step("echo", serde_json::json!({"text": "x"})),
        ]);
        assert_eq!(
            plan.validate(),
            Err(PlanError::ForwardReference {
                index: 0,
                target: 1
            })
        );
    }

    #[test]
    fn validate_accepts_backward_reference() {
        let plan = CallPlan::new(vec![
            step("echo", serde_json::json!({"text": "hello"})),
            step("echo", serde_json::json!({"text": "$0.result"})),
        ]);
        assert!(plan.validate().is_ok());
    }

    #[test]
    fn parse_ref_index_and_alias() {
        let r = parse_ref("$0.result").expect("parse");
        assert_eq!(r.target, RefTarget::Index(0));
        assert_eq!(r.field, "result");

        let r = parse_ref("$first.output.text").expect("parse");
        assert_eq!(r.target, RefTarget::Alias("first".into()));
        assert_eq!(r.field, "output.text");

        assert!(parse_ref("not-a-ref").is_none());
        assert!(parse_ref("$0").is_none(), "缺字段不算引用");
        assert!(parse_ref("$.result").is_none(), "空目标不算引用");
    }

    #[test]
    fn resolve_args_substitutes_indexed_result() {
        let mut results = HashMap::new();
        results.insert(0, ok_result(0, "echo", "hello world"));
        let aliases = HashMap::new();
        let args = serde_json::json!({"text": "$0.result"});
        let resolved = resolve_args(&args, 1, &results, &aliases).expect("resolve");
        assert_eq!(resolved["text"], "hello world");
    }

    #[test]
    fn resolve_args_substitutes_alias() {
        let mut results = HashMap::new();
        results.insert(0, ok_result(0, "echo", "aliased"));
        let mut aliases = HashMap::new();
        aliases.insert("first".to_string(), 0usize);
        let args = serde_json::json!({"text": "$first.text"});
        let resolved = resolve_args(&args, 1, &results, &aliases).expect("resolve");
        assert_eq!(resolved["text"], "aliased");
    }

    #[test]
    fn resolve_args_nested_objects_and_arrays() {
        let mut results = HashMap::new();
        results.insert(0, ok_result(0, "echo", "deep"));
        let args = serde_json::json!({
            "list": ["$0.result", "literal"],
            "nested": {"inner": "$0.text"}
        });
        let resolved = resolve_args(&args, 1, &results, &HashMap::new()).expect("resolve");
        assert_eq!(resolved["list"][0], "deep");
        assert_eq!(resolved["list"][1], "literal");
        assert_eq!(resolved["nested"]["inner"], "deep");
    }

    #[test]
    fn resolve_args_unresolved_errors() {
        let args = serde_json::json!({"text": "$5.result"});
        let err = resolve_args(&args, 1, &HashMap::new(), &HashMap::new());
        assert!(matches!(err, Err(PlanError::UnresolvedReference { .. })));
    }

    #[test]
    fn resolve_args_unknown_alias_errors() {
        let args = serde_json::json!({"text": "$ghost.result"});
        let err = resolve_args(&args, 1, &HashMap::new(), &HashMap::new());
        assert!(matches!(err, Err(PlanError::UnresolvedReference { .. })));
    }

    #[test]
    fn resolve_args_unknown_field_errors() {
        let mut results = HashMap::new();
        results.insert(0, ok_result(0, "echo", "x"));
        let args = serde_json::json!({"text": "$0.nonsense"});
        assert!(resolve_args(&args, 1, &results, &HashMap::new()).is_err());
    }

    #[test]
    fn resolve_args_leaves_plain_strings_untouched() {
        let args = serde_json::json!({"text": "no refs here", "n": 42});
        let resolved = resolve_args(&args, 0, &HashMap::new(), &HashMap::new()).expect("resolve");
        assert_eq!(resolved["text"], "no refs here");
        assert_eq!(resolved["n"], 42);
    }

    #[test]
    fn receipt_summary_counts() {
        let receipt = PlanReceipt {
            results: vec![
                ok_result(0, "echo", "a"),
                StepResult {
                    index: 1,
                    tool: "echo".into(),
                    text: "boom".into(),
                    is_error: true,
                    skipped: false,
                },
                StepResult {
                    index: 2,
                    tool: "echo".into(),
                    text: String::new(),
                    is_error: false,
                    skipped: true,
                },
            ],
            any_error: true,
            executed: 2,
            skipped: 1,
        };
        let s = receipt.summary();
        assert!(s.contains("1 ok"), "{s}");
        assert!(s.contains("1 failed"), "{s}");
        assert!(s.contains("1 skipped"), "{s}");
    }

    #[test]
    fn on_error_defaults_to_abort() {
        let plan = CallPlan::new(vec![step("echo", serde_json::json!({}))]);
        assert_eq!(plan.on_error, OnError::Abort);
    }

    #[test]
    fn plan_serializes() {
        let plan = CallPlan::new(vec![step("echo", serde_json::json!({"text": "x"}))]);
        let json = serde_json::to_string(&plan).expect("serialize");
        let back: CallPlan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, plan);
    }
}

// ── 执行器 ────────────────────────────────────────────────────────────────

/// 执行一个计划。
///
/// `execute` 是「执行单个工具调用」的回调 —— 由调用方(通常是
/// `ToolExecutionQueue`)提供,从而**每一步都走既有权限/审批链路**,
/// 本执行器不持有 registry、也不绕过任何门禁。
///
/// 返回回执;执行器自身不 panic(工具错误记录在 `StepResult.is_error`)。
pub async fn execute_plan<F, Fut>(plan: &CallPlan, execute: F) -> Result<PlanReceipt, PlanError>
where
    F: Fn(String, serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = (String, bool)>,
{
    plan.validate()?;
    let mut results: HashMap<usize, StepResult> = HashMap::new();
    let mut aliases: HashMap<String, usize> = HashMap::new();
    let mut receipt = PlanReceipt::default();
    let mut aborted = false;

    for (index, step) in plan.steps.iter().enumerate() {
        if aborted {
            // 中止后剩余步骤全部记为 skipped(保留顺序,便于报告)。
            receipt.results.push(StepResult {
                index,
                tool: step.tool.clone(),
                text: String::new(),
                is_error: false,
                skipped: true,
            });
            receipt.skipped += 1;
            continue;
        }
        let resolved = match resolve_args(&step.args, index, &results, &aliases) {
            Ok(v) => v,
            Err(e) => {
                // 引用解析失败:记为失败步骤,按 on_error 决定是否中止。
                receipt.results.push(StepResult {
                    index,
                    tool: step.tool.clone(),
                    text: format!("{e}"),
                    is_error: true,
                    skipped: false,
                });
                receipt.any_error = true;
                receipt.executed += 1;
                if plan.on_error == OnError::Abort {
                    aborted = true;
                }
                continue;
            }
        };

        let (text, is_error) = execute(step.tool.clone(), resolved).await;
        let result = StepResult {
            index,
            tool: step.tool.clone(),
            text,
            is_error,
            skipped: false,
        };
        receipt.executed += 1;
        if is_error {
            receipt.any_error = true;
            if plan.on_error == OnError::Abort {
                aborted = true;
            }
        }
        if let Some(bind) = &step.bind {
            aliases.insert(bind.clone(), index);
        }
        results.insert(index, result.clone());
        receipt.results.push(result);
    }

    Ok(receipt)
}

#[cfg(test)]
mod executor_tests {
    use super::*;

    #[tokio::test]
    async fn executes_in_order_and_chains_results() {
        let plan = CallPlan::new(vec![
            PlanStep {
                tool: "echo".into(),
                args: serde_json::json!({"text": "hello"}),
                bind: Some("first".into()),
            },
            PlanStep {
                tool: "echo".into(),
                args: serde_json::json!({"text": "$first.result"}),
                bind: None,
            },
        ]);
        let receipt = execute_plan(&plan, |_tool, args| async move {
            (args["text"].as_str().unwrap_or("").to_string(), false)
        })
        .await
        .expect("execute");
        assert_eq!(receipt.executed, 2);
        assert!(!receipt.any_error);
        assert_eq!(
            receipt.results[1].text, "hello",
            "第二步入参应解析为第一步结果"
        );
    }

    #[tokio::test]
    async fn abort_stops_after_first_error() {
        let plan = CallPlan::new(vec![
            PlanStep {
                tool: "fail".into(),
                args: serde_json::json!({}),
                bind: None,
            },
            PlanStep {
                tool: "echo".into(),
                args: serde_json::json!({"text": "never"}),
                bind: None,
            },
        ]);
        let receipt = execute_plan(&plan, |tool, _args| async move {
            if tool == "fail" {
                ("boom".to_string(), true)
            } else {
                ("ran".to_string(), false)
            }
        })
        .await
        .expect("execute");
        assert_eq!(receipt.executed, 1);
        assert_eq!(receipt.skipped, 1);
        assert!(receipt.any_error);
        assert!(receipt.results[1].skipped, "后续步骤应被跳过");
    }

    #[tokio::test]
    async fn continue_mode_keeps_going() {
        let mut plan = CallPlan::new(vec![
            PlanStep {
                tool: "fail".into(),
                args: serde_json::json!({}),
                bind: None,
            },
            PlanStep {
                tool: "echo".into(),
                args: serde_json::json!({"text": "after"}),
                bind: None,
            },
        ]);
        plan.on_error = OnError::Continue;
        let receipt = execute_plan(&plan, |tool, _args| async move {
            if tool == "fail" {
                ("boom".to_string(), true)
            } else {
                ("ran".to_string(), false)
            }
        })
        .await
        .expect("execute");
        assert_eq!(receipt.executed, 2);
        assert_eq!(receipt.skipped, 0);
        assert_eq!(receipt.results[1].text, "ran");
    }

    #[tokio::test]
    async fn unresolved_reference_fails_step() {
        let plan = CallPlan::new(vec![PlanStep {
            tool: "echo".into(),
            args: serde_json::json!({"text": "$9.result"}),
            bind: None,
        }]);
        let err = execute_plan(&plan, |_t, _a| async { ("x".to_string(), false) })
            .await
            .expect("execute");
        assert!(err.results[0].is_error);
        assert!(err.any_error);
    }
}

// ── 受限 PTC 脚本运行时与会话 KV 存储 ─────────────────────────────────────

/// 会话级 KV 键值存储（供 PTC 脚本在多次调用间复用中间态；不持久化密钥）。
#[derive(Debug, Clone, Default)]
pub struct CodeModeStore {
    inner: std::sync::Arc<parking_lot::RwLock<HashMap<String, serde_json::Value>>>,
}

impl CodeModeStore {
    /// 单实例最多允许保存的键数量。
    pub const MAX_KEYS: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn store(&self, key: impl Into<String>, value: serde_json::Value) -> Result<(), String> {
        let key = key.into();
        if key.trim().is_empty() || key.len() > 128 {
            return Err("store key 不能为空且长度不得超过 128 字节".to_string());
        }
        let mut map = self.inner.write();
        if !map.contains_key(&key) && map.len() >= Self::MAX_KEYS {
            return Err(format!("CodeModeStore 键数量超出上限 ({})", Self::MAX_KEYS));
        }
        map.insert(key, value);
        Ok(())
    }

    pub fn load(&self, key: &str) -> Option<serde_json::Value> {
        self.inner.read().get(key).cloned()
    }

    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.inner.read().keys().cloned().collect();
        keys.sort();
        keys
    }
}

/// 受限 PTC 脚本运行预算（防无限循环与超额工具调用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptBudget {
    /// 允许执行的总工具调用次数上限（默认 32）。
    #[serde(default = "default_max_steps")]
    pub max_calls: usize,
    /// 允许执行的总语句步数上限（默认 128）。
    #[serde(default = "default_max_vm_steps")]
    pub max_steps: usize,
}

fn default_max_vm_steps() -> usize {
    128
}

/// 单个 PTC 脚本步骤数硬顶（防超大 `max_steps` 绕过有界控制）。
pub const MAX_SCRIPT_STEPS_CAP: usize = 512;

/// 受限 AST 控制流块最大嵌套深度（防畸形深层 `ForEach`/`IfContains` 栈溢出）。
pub const MAX_SCRIPT_NESTING_DEPTH: usize = 16;

impl Default for ScriptBudget {
    fn default() -> Self {
        Self {
            max_calls: default_max_steps(),
            max_steps: default_max_vm_steps(),
        }
    }
}

/// 受限 PTC 脚本 AST 语句（严禁文件系统 / 网络 / 环境变量直接原语；全部副作用必须经过 `call`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScriptStmt {
    /// 调用已注册工具（路由至 `ToolExecutionQueue`，受权限与沙箱完整约束）。
    Call {
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
        #[serde(default)]
        bind: Option<String>,
    },
    /// 写入会话 KV 缓存 `store(key, value)`。
    Store {
        key: String,
        value: serde_json::Value,
    },
    /// 读取会话 KV 缓存 `load(key)` 到局部变量。
    Load { key: String, bind: String },
    /// 绑定局部变量。
    Set {
        var: String,
        value: serde_json::Value,
    },
    /// 条件分支：当变量文本包含 `needle` 时走 `then_body`，否则走 `else_body`。
    IfContains {
        var: String,
        needle: String,
        #[serde(default)]
        then_body: Vec<ScriptStmt>,
        #[serde(default)]
        else_body: Vec<ScriptStmt>,
    },
    /// 有界集合遍历（遍历字面数组或由变量引用的 JSON 数组）。
    ForEach {
        var: String,
        items: serde_json::Value,
        #[serde(default)]
        body: Vec<ScriptStmt>,
    },
    /// 结束脚本并返回结果表达式。
    Return { value: serde_json::Value },
}

/// 受限 PTC 脚本程序体。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ScriptProgram {
    #[serde(default)]
    pub statements: Vec<ScriptStmt>,
    #[serde(default)]
    pub budget: ScriptBudget,
}

/// PTC 脚本执行回执。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptReceipt {
    pub tool_calls: usize,
    pub steps_executed: usize,
    pub return_value: Option<serde_json::Value>,
    pub step_results: Vec<StepResult>,
    pub any_error: bool,
}

impl ScriptProgram {
    /// 从 JSON（`ScriptProgram` 或 `CallPlan`）或受限脚本 DSL 解析程序。
    pub fn parse_source(source: &str) -> Result<Self, PlanError> {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return Err(PlanError::Empty);
        }
        if trimmed.starts_with('{') {
            if let Ok(prog) = serde_json::from_str::<ScriptProgram>(trimmed)
                && !prog.statements.is_empty()
            {
                return Ok(prog);
            }
            if let Ok(plan) = serde_json::from_str::<CallPlan>(trimmed) {
                plan.validate()?;
                let stmts = plan
                    .steps
                    .into_iter()
                    .map(|s| ScriptStmt::Call {
                        tool: s.tool,
                        args: s.args,
                        bind: s.bind,
                    })
                    .collect();
                return Ok(ScriptProgram {
                    statements: stmts,
                    budget: ScriptBudget {
                        max_calls: plan.max_steps,
                        max_steps: plan.max_steps.saturating_mul(4).max(32),
                    },
                });
            }
        }
        parse_dsl_lines(trimmed)
    }
}

fn parse_dsl_lines(src: &str) -> Result<ScriptProgram, PlanError> {
    let mut statements = Vec::new();
    for (idx, raw_line) in src.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("return ") {
            let val = parse_dsl_value(rest.trim());
            statements.push(ScriptStmt::Return { value: val });
            continue;
        }
        if let Some(rest) = line.strip_prefix("store ") {
            let (key, val_str) = split_key_value_token(rest.trim()).ok_or_else(|| {
                PlanError::UnresolvedReference {
                    index: idx,
                    reference: format!("invalid store syntax: {line}"),
                }
            })?;
            statements.push(ScriptStmt::Store {
                key,
                value: parse_dsl_value(val_str),
            });
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=')
            && !lhs.trim().contains(' ')
            && !lhs.trim().starts_with('{')
        {
            let var = lhs.trim().strip_prefix("let ").unwrap_or(lhs.trim()).trim();
            let rhs = rhs.trim();
            if let Some(load_arg) = rhs.strip_prefix("load ") {
                let key = unquote_token(load_arg.trim()).to_string();
                statements.push(ScriptStmt::Load {
                    key,
                    bind: var.to_string(),
                });
                continue;
            }
            if let Some(call_rest) = rhs.strip_prefix("call ") {
                let (tool, args) = parse_dsl_call(call_rest.trim(), idx)?;
                statements.push(ScriptStmt::Call {
                    tool,
                    args,
                    bind: Some(var.to_string()),
                });
                continue;
            }
            statements.push(ScriptStmt::Set {
                var: var.to_string(),
                value: parse_dsl_value(rhs),
            });
            continue;
        }
        if let Some(call_rest) = line.strip_prefix("call ") {
            let (tool, args) = parse_dsl_call(call_rest.trim(), idx)?;
            statements.push(ScriptStmt::Call {
                tool,
                args,
                bind: None,
            });
            continue;
        }
        return Err(PlanError::UnresolvedReference {
            index: idx,
            reference: format!("unsupported restricted script statement: {line}"),
        });
    }
    if statements.is_empty() {
        return Err(PlanError::Empty);
    }
    Ok(ScriptProgram {
        statements,
        budget: ScriptBudget::default(),
    })
}

fn unquote_token(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(s)
}

fn parse_dsl_value(s: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(s)
        .unwrap_or_else(|_| serde_json::Value::String(unquote_token(s).to_string()))
}

fn split_key_value_token(s: &str) -> Option<(String, &str)> {
    if let Some(after_q) = s.strip_prefix('"')
        && let Some(end_q) = after_q.find('"')
    {
        let key = after_q[..end_q].to_string();
        let rest = after_q[end_q + 1..].trim();
        return (!rest.is_empty()).then_some((key, rest));
    }
    s.split_once(char::is_whitespace)
        .map(|(k, v)| (k.trim().to_string(), v.trim()))
}

fn parse_dsl_call(rest: &str, idx: usize) -> Result<(String, serde_json::Value), PlanError> {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let tool = parts.next().unwrap_or("").trim().to_string();
    if tool.is_empty() {
        return Err(PlanError::EmptyToolName { index: idx });
    }
    let args = match parts.next().map(str::trim).filter(|s| !s.is_empty()) {
        Some(json_str) => serde_json::from_str::<serde_json::Value>(json_str).map_err(|e| {
            PlanError::UnresolvedReference {
                index: idx,
                reference: format!("invalid call JSON args ({e}): {json_str}"),
            }
        })?,
        None => serde_json::json!({}),
    };
    Ok((tool, args))
}

struct ScriptVm<'a, F> {
    store: &'a CodeModeStore,
    budget: ScriptBudget,
    vars: HashMap<String, serde_json::Value>,
    step_results: Vec<StepResult>,
    tool_calls: usize,
    steps_executed: usize,
    any_error: bool,
    return_value: Option<serde_json::Value>,
    execute: F,
}

impl<'a, F, Fut> ScriptVm<'a, F>
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = (String, bool)> + Send,
{
    fn resolve_var_or_json(&self, val: &serde_json::Value) -> serde_json::Value {
        match val {
            serde_json::Value::String(s) => {
                if let Some(var_ref) = s.strip_prefix('$') {
                    if let Some((root, field)) = var_ref.split_once('.') {
                        if let Some(bound) = self.vars.get(root) {
                            return match field {
                                "result" | "text" | "value" => bound.clone(),
                                _ => bound.get(field).cloned().unwrap_or(serde_json::Value::Null),
                            };
                        }
                    } else if let Some(bound) = self.vars.get(var_ref) {
                        return bound.clone();
                    }
                }
                serde_json::Value::String(s.clone())
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(|v| self.resolve_var_or_json(v)).collect())
            }
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.resolve_var_or_json(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn exec_block<'b>(
        &'b mut self,
        stmts: &'b [ScriptStmt],
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, PlanError>> + Send + 'b>>
    {
        Box::pin(async move {
            if depth > MAX_SCRIPT_NESTING_DEPTH {
                return Err(PlanError::TooManySteps {
                    got: depth,
                    max: MAX_SCRIPT_NESTING_DEPTH,
                });
            }
            for stmt in stmts {
                if self.return_value.is_some() {
                    return Ok(true);
                }
                if self.steps_executed >= self.budget.max_steps {
                    return Err(PlanError::TooManySteps {
                        got: self.steps_executed + 1,
                        max: self.budget.max_steps,
                    });
                }
                self.steps_executed += 1;

                match stmt {
                    ScriptStmt::Call { tool, args, bind } => {
                        if tool.trim().is_empty() {
                            return Err(PlanError::EmptyToolName {
                                index: self.step_results.len(),
                            });
                        }
                        if self.tool_calls >= self.budget.max_calls {
                            return Err(PlanError::TooManySteps {
                                got: self.tool_calls + 1,
                                max: self.budget.max_calls,
                            });
                        }
                        self.tool_calls += 1;
                        let resolved_args = self.resolve_var_or_json(args);
                        let (text, is_error) = (self.execute)(tool.clone(), resolved_args).await;
                        if is_error {
                            self.any_error = true;
                        }
                        let idx = self.step_results.len();
                        if let Some(name) = bind {
                            self.vars
                                .insert(name.clone(), serde_json::Value::String(text.clone()));
                        }
                        self.vars
                            .insert(idx.to_string(), serde_json::Value::String(text.clone()));
                        self.step_results.push(StepResult {
                            index: idx,
                            tool: tool.clone(),
                            text,
                            is_error,
                            skipped: false,
                        });
                    }
                    ScriptStmt::Store { key, value } => {
                        let resolved = self.resolve_var_or_json(value);
                        self.store.store(key, resolved).map_err(|e| {
                            PlanError::UnresolvedReference {
                                index: self.steps_executed,
                                reference: e,
                            }
                        })?;
                    }
                    ScriptStmt::Load { key, bind } => {
                        let val = self.store.load(key).unwrap_or(serde_json::Value::Null);
                        self.vars.insert(bind.clone(), val);
                    }
                    ScriptStmt::Set { var, value } => {
                        let resolved = self.resolve_var_or_json(value);
                        self.vars.insert(var.clone(), resolved);
                    }
                    ScriptStmt::IfContains {
                        var,
                        needle,
                        then_body,
                        else_body,
                    } => {
                        let haystack = match self.vars.get(var) {
                            Some(serde_json::Value::String(s)) => s.clone(),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        let branch = if haystack.contains(needle) {
                            then_body
                        } else {
                            else_body
                        };
                        if self.exec_block(branch, depth + 1).await? {
                            return Ok(true);
                        }
                    }
                    ScriptStmt::ForEach { var, items, body } => {
                        let resolved_items = self.resolve_var_or_json(items);
                        let list = match resolved_items {
                            serde_json::Value::Array(arr) => arr,
                            serde_json::Value::String(s) => s
                                .lines()
                                .filter(|l| !l.trim().is_empty())
                                .map(|l| serde_json::Value::String(l.to_string()))
                                .collect(),
                            _ => Vec::new(),
                        };
                        for item in list {
                            // 修复原因/依据：空循环体时 exec_block 立即返回，若此处不计步会绕过 max_steps 预算。
                            if self.steps_executed >= self.budget.max_steps {
                                return Err(PlanError::TooManySteps {
                                    got: self.steps_executed + 1,
                                    max: self.budget.max_steps,
                                });
                            }
                            self.steps_executed += 1;
                            self.vars.insert(var.clone(), item);
                            if self.exec_block(body, depth + 1).await? {
                                return Ok(true);
                            }
                        }
                    }
                    ScriptStmt::Return { value } => {
                        let resolved = self.resolve_var_or_json(value);
                        self.return_value = Some(resolved);
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
    }
}

/// 在受限 PTC 虚拟机内执行 [`ScriptProgram`]：
/// - 所有工具调用必须经 `execute` 回调（由宿主对接 `ToolExecutionQueue`）；
/// - 无任何直接文件系统 / 网络 / 子进程接口；
/// - 共享 [`CodeModeStore`] 实现跨调用 `store` / `load`。
pub async fn execute_script<F, Fut>(
    program: &ScriptProgram,
    store: &CodeModeStore,
    execute: F,
) -> Result<ScriptReceipt, PlanError>
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = (String, bool)> + Send,
{
    if program.statements.is_empty() {
        return Err(PlanError::Empty);
    }
    let mut clamped_budget = program.budget;
    clamped_budget.max_calls = clamped_budget.max_calls.clamp(1, MAX_PLAN_STEPS_CAP);
    clamped_budget.max_steps = clamped_budget.max_steps.clamp(1, MAX_SCRIPT_STEPS_CAP);
    let mut vm = ScriptVm {
        store,
        budget: clamped_budget,
        vars: HashMap::new(),
        step_results: Vec::new(),
        tool_calls: 0,
        steps_executed: 0,
        any_error: false,
        return_value: None,
        execute,
    };
    vm.exec_block(&program.statements, 0).await?;
    Ok(ScriptReceipt {
        tool_calls: vm.tool_calls,
        steps_executed: vm.steps_executed,
        return_value: vm.return_value,
        step_results: vm.step_results,
        any_error: vm.any_error,
    })
}

#[cfg(test)]
mod script_runtime_tests {
    use super::*;

    #[tokio::test]
    async fn restricted_script_dsl_dispatches_and_persists_kv() {
        let store = CodeModeStore::new();
        let src = r#"
# 第一轮调用并存入 KV
a = call echo {"text": "hello-ptc"}
store "last_msg" $a
return $a
"#;
        let prog = ScriptProgram::parse_source(src).unwrap();
        let receipt = execute_script(&prog, &store, |_tool, args| async move {
            (args["text"].as_str().unwrap_or("").to_string(), false)
        })
        .await
        .unwrap();
        assert_eq!(receipt.tool_calls, 1);
        assert_eq!(
            receipt.return_value,
            Some(serde_json::Value::String("hello-ptc".into()))
        );

        // 第二轮跨调用从 KV load
        let prog2 = ScriptProgram::parse_source(
            r#"
prev = load "last_msg"
b = call echo {"text": "$prev"}
return $b
"#,
        )
        .unwrap();
        let receipt2 = execute_script(&prog2, &store, |_tool, args| async move {
            (args["text"].as_str().unwrap_or("").to_string(), false)
        })
        .await
        .unwrap();
        assert_eq!(
            receipt2.return_value,
            Some(serde_json::Value::String("hello-ptc".into()))
        );
    }

    #[tokio::test]
    async fn restricted_script_enforces_loop_and_budget_bounds() {
        let store = CodeModeStore::new();
        let prog = ScriptProgram {
            statements: vec![ScriptStmt::ForEach {
                var: "item".into(),
                items: serde_json::json!(["a", "b", "c", "d", "e"]),
                body: vec![ScriptStmt::Call {
                    tool: "echo".into(),
                    args: serde_json::json!({"text": "$item"}),
                    bind: None,
                }],
            }],
            budget: ScriptBudget {
                max_calls: 2,
                max_steps: 20,
            },
        };
        let err = execute_script(&prog, &store, |_t, a| async move {
            (a["text"].as_str().unwrap_or("").to_string(), false)
        })
        .await
        .unwrap_err();
        assert!(matches!(err, PlanError::TooManySteps { max: 2, .. }));
    }

    #[tokio::test]
    async fn restricted_script_rejects_excessive_nesting_and_clamps_huge_budget() {
        let store = CodeModeStore::new();
        let mut inner = vec![ScriptStmt::Call {
            tool: "echo".into(),
            args: serde_json::json!({}),
            bind: None,
        }];
        for _ in 0..=MAX_SCRIPT_NESTING_DEPTH {
            inner = vec![ScriptStmt::IfContains {
                var: "missing".into(),
                needle: "never".into(),
                then_body: vec![],
                else_body: inner,
            }];
        }
        let prog = ScriptProgram {
            statements: inner,
            budget: ScriptBudget {
                max_calls: usize::MAX,
                max_steps: usize::MAX,
            },
        };
        let err = execute_script(&prog, &store, |_t, _a| async { ("".into(), false) })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PlanError::TooManySteps {
                max: MAX_SCRIPT_NESTING_DEPTH,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn empty_foreach_body_respects_max_steps() {
        let store = CodeModeStore::new();
        let prog = ScriptProgram {
            statements: vec![ScriptStmt::ForEach {
                var: "item".into(),
                items: serde_json::json!(["a", "b", "c", "d", "e"]),
                body: vec![],
            }],
            budget: ScriptBudget {
                max_calls: 10,
                max_steps: 3,
            },
        };
        let err = execute_script(&prog, &store, |_t, _a| async { ("".into(), false) })
            .await
            .expect_err("空体 ForEach 超出 max_steps 应返回 TooManySteps");
        assert!(matches!(err, PlanError::TooManySteps { max: 3, .. }));
    }
}
