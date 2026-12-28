//! # 批量评测 runner(F20)
//!
//! 对一个 eval set 逐条跑:先断言(确定性),全通过才进 judge(模型)。
//! 汇总成 [`EvalReport`],支持按 tag 分组统计。
//!
//! ## 执行顺序的硬约束
//!
//! `断言失败 → 不进 judge`。这不是优化,是**正确性**:judge 对明显
//! 错误的输出也可能给 pass(模型宽容),让断言兜底才是可靠的。报告里
//! `judge_skipped` 计数让"省了多少次调用"可见。
//!
//! ## 分组统计
//!
//! 每个 case 可带 tags(`["compaction", "regression"]`)。报告按 tag
//! 聚合通过率 —— 回归时能直接看出"这次改动只打坏了 compaction 那组"。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::EvalError;
use crate::assertion::{Assertion, AssertionResult};
use crate::judge::{JudgeOutcome, LlmJudge};

/// 一个评测用例。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCase {
    /// 用例名(报告里的行标识)。
    pub name: String,
    /// 用户任务(喂给 agent;judge 也用它判断"是否回答了").
    pub task: String,
    /// 期望要点(judge 参考;可为空)。
    #[serde(default)]
    pub expected: Option<String>,
    /// 确定性断言(全部通过才进 judge)。
    #[serde(default)]
    pub assertions: Vec<Assertion>,
    /// 分组标签。
    #[serde(default)]
    pub tags: Vec<String>,
}

impl EvalCase {
    pub fn new(name: impl Into<String>, task: impl Into<String>) -> EvalCase {
        EvalCase {
            name: name.into(),
            task: task.into(),
            expected: None,
            assertions: Vec::new(),
            tags: Vec::new(),
        }
    }

    pub fn with_expected(mut self, expected: impl Into<String>) -> EvalCase {
        self.expected = Some(expected.into());
        self
    }

    pub fn with_assertions(mut self, assertions: Vec<Assertion>) -> EvalCase {
        self.assertions = assertions;
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> EvalCase {
        self.tags = tags;
        self
    }

    /// 构造期校验。
    pub fn validate(&self) -> Result<(), EvalError> {
        if self.name.trim().is_empty() {
            return Err(EvalError::InvalidEvalSet("case name 不能为空".into()));
        }
        for a in &self.assertions {
            a.validate()?;
        }
        Ok(())
    }
}

/// 单条用例的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseOutcome {
    pub name: String,
    pub tags: Vec<String>,
    /// 断言结果(按声明顺序)。
    pub assertions: Vec<AssertionResult>,
    /// judge 结果(`None` = 未跑:断言失败 / 未配置 judge)。
    pub judge: Option<JudgeOutcome>,
    /// 最终是否通过。
    pub passed: bool,
}

impl CaseOutcome {
    /// 断言是否全通过。
    pub fn assertions_passed(&self) -> bool {
        self.assertions.iter().all(|a| a.passed)
    }

    /// 失败的断言(报告明细用)。
    pub fn failed_assertions(&self) -> Vec<&AssertionResult> {
        self.assertions.iter().filter(|a| !a.passed).collect()
    }
}

/// 一次 eval set 的汇总报告。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    /// 因断言失败而跳过 judge 的次数。
    pub judge_skipped: usize,
    /// 实际跑 judge 的次数。
    pub judge_calls: usize,
    /// 逐用例结果。
    pub cases: Vec<CaseOutcome>,
    /// 按 tag 的通过率(`tag -> (passed, total)`)。
    pub by_tag: BTreeMap<String, (usize, usize)>,
}

impl EvalReport {
    /// 总通过率(0.0–1.0)。空集视为 1.0(没有失败)。
    pub fn pass_rate(&self) -> f64 {
        if self.total == 0 {
            return 1.0;
        }
        self.passed as f64 / self.total as f64
    }

    /// 是否全绿。
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }

    /// 某 tag 的通过率。
    pub fn tag_pass_rate(&self, tag: &str) -> Option<f64> {
        self.by_tag
            .get(tag)
            .map(|(p, t)| if *t == 0 { 1.0 } else { *p as f64 / *t as f64 })
    }

    /// 失败用例名列表(CI 输出用)。
    pub fn failed_names(&self) -> Vec<&str> {
        self.cases
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.name.as_str())
            .collect()
    }

    /// 一条人读摘要。
    pub fn summary(&self) -> String {
        format!(
            "{}/{} 通过({:.1}%)· judge {}/{} · 跳过 {}",
            self.passed,
            self.total,
            self.pass_rate() * 100.0,
            self.judge_calls,
            self.judge_calls + self.judge_skipped,
            self.judge_skipped
        )
    }
}

/// 计算无偏 pass@k（Chen et al.）：在 `n` 次独立采样中有 `c` 次通过时，任取 `k` 次至少有一次通过的概率。
pub fn pass_at_k(n: usize, c: usize, k: usize) -> f64 {
    if k == 0 || n == 0 || c == 0 {
        return 0.0;
    }
    let eff_k = k.min(n);
    if n.saturating_sub(c) < eff_k {
        return 1.0;
    }
    let mut prob_all_fail = 1.0f64;
    for i in 0..eff_k {
        prob_all_fail *= (n - c - i) as f64 / (n - i) as f64;
    }
    (1.0 - prob_all_fail).clamp(0.0, 1.0)
}

/// 计算 pass^k（稳定性指标）：连续 `k` 次独立采样全部通过的估计概率 `(c / n)^k`。
pub fn pass_power_k(n: usize, c: usize, k: usize) -> f64 {
    if k == 0 || n == 0 || c == 0 {
        return 0.0;
    }
    (c as f64 / n as f64).powi(k.min(i32::MAX as usize) as i32)
}

/// 单个评测用例在 `n` 次独立试验中的 pass@k / pass^k 统计结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrialCaseStats {
    pub name: String,
    pub trials: usize,
    pub passed: usize,
    pub pass_at_k: f64,
    pub pass_power_k: f64,
    pub k: usize,
}

/// 多试验（pass@k / pass^k）评测汇总报告。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PassAtKReport {
    pub k: usize,
    pub total_cases: usize,
    pub mean_pass_at_k: f64,
    pub mean_pass_power_k: f64,
    pub cases: Vec<TrialCaseStats>,
}

/// 批量 runner。
pub struct EvalRunner {
    /// 可选的 judge(`None` = 只跑确定性断言)。
    judge: Option<LlmJudge>,
}

impl EvalRunner {
    /// 只跑断言,不跑 judge。
    pub fn deterministic_only() -> EvalRunner {
        EvalRunner { judge: None }
    }

    /// 断言 + judge。
    pub fn with_judge(judge: LlmJudge) -> EvalRunner {
        EvalRunner { judge: Some(judge) }
    }

    /// 跑一个用例。
    ///
    /// `actual` 是 agent 的输出,`tools` 是工具调用序列。
    pub fn run_case(
        &self,
        case: &EvalCase,
        actual: &str,
        tools: &[String],
    ) -> Result<CaseOutcome, EvalError> {
        case.validate()?;
        let assertions: Vec<AssertionResult> = case
            .assertions
            .iter()
            .map(|a| a.evaluate(actual, tools))
            .collect();
        let assertions_ok = assertions.iter().all(|a| a.passed);

        let mut judge_outcome = None;
        let mut passed = assertions_ok;
        if assertions_ok && let Some(judge) = &self.judge {
            let out = judge.evaluate(&case.task, case.expected.as_deref(), actual)?;
            passed = out.verdict.is_pass();
            judge_outcome = Some(out);
        }

        Ok(CaseOutcome {
            name: case.name.clone(),
            tags: case.tags.clone(),
            assertions,
            judge: judge_outcome,
            passed,
        })
    }

    /// 跑整个 eval set。
    ///
    /// `outputs` 提供每条用例的实际输出(`name -> (text, tools)`)。缺失的
    /// 用例记为失败(不能因为"没跑"而算通过)。
    pub fn run_set(
        &self,
        cases: &[EvalCase],
        outputs: &BTreeMap<String, (String, Vec<String>)>,
    ) -> Result<EvalReport, EvalError> {
        let mut report = EvalReport::default();
        for case in cases {
            let Some((text, tools)) = outputs.get(&case.name) else {
                // 缺输出 = 没跑 = 失败(缺省通过会让 CI 假绿)。
                report.total += 1;
                report.failed += 1;
                report.cases.push(CaseOutcome {
                    name: case.name.clone(),
                    tags: case.tags.clone(),
                    assertions: vec![AssertionResult {
                        kind: "output_present".to_string(),
                        passed: false,
                        detail: "该用例没有产生输出(未执行)".to_string(),
                    }],
                    judge: None,
                    passed: false,
                });
                for tag in &case.tags {
                    let e = report.by_tag.entry(tag.clone()).or_insert((0, 0));
                    e.1 += 1;
                }
                continue;
            };
            let outcome = self.run_case(case, text, tools)?;
            report.total += 1;
            if outcome.passed {
                report.passed += 1;
            } else {
                report.failed += 1;
            }
            if outcome.judge.is_some() {
                report.judge_calls += 1;
            } else if !outcome.assertions_passed() {
                report.judge_skipped += 1;
            }
            for tag in &case.tags {
                let e = report.by_tag.entry(tag.clone()).or_insert((0, 0));
                e.1 += 1;
                if outcome.passed {
                    e.0 += 1;
                }
            }
            report.cases.push(outcome);
        }
        Ok(report)
    }

    /// 带提前止损策略的批量评测：连续失败或累计失败率超阈值时立即停跑后续用例并标注 `stopped_early`。
    pub fn run_set_with_early_stop(
        &self,
        cases: &[EvalCase],
        outputs: &BTreeMap<String, (String, Vec<String>)>,
        stopper: &EarlyStopper,
    ) -> Result<(EvalReport, bool), EvalError> {
        let mut report = EvalReport::default();
        let mut consecutive_failures = 0usize;
        for case in cases {
            let single = self.run_set(std::slice::from_ref(case), outputs)?;
            let outcome = single
                .cases
                .into_iter()
                .next()
                .expect("single case outcome");
            report.total += single.total;
            report.passed += single.passed;
            report.failed += single.failed;
            report.judge_calls += single.judge_calls;
            report.judge_skipped += single.judge_skipped;
            for (tag, (p, t)) in single.by_tag {
                let e = report.by_tag.entry(tag).or_insert((0, 0));
                e.0 += p;
                e.1 += t;
            }
            if outcome.passed {
                consecutive_failures = 0;
            } else {
                consecutive_failures += 1;
            }
            report.cases.push(outcome);
            if stopper.should_stop(report.total, report.failed, consecutive_failures) {
                return Ok((report, true));
            }
        }
        Ok((report, false))
    }

    /// 运行多样本试验评测并计算各用例与均值 `pass@k` / `pass^k` 指标。
    pub fn run_trials(
        &self,
        cases: &[EvalCase],
        trials: &BTreeMap<String, Vec<(String, Vec<String>)>>,
        k: usize,
    ) -> Result<PassAtKReport, EvalError> {
        let mut out_cases = Vec::with_capacity(cases.len());
        let mut sum_at_k = 0.0;
        let mut sum_pow_k = 0.0;
        for case in cases {
            let samples: &[(String, Vec<String>)] =
                trials.get(&case.name).map_or(&[], Vec::as_slice);
            let mut passed = 0usize;
            for (text, tools) in samples {
                if self.run_case(case, text, tools)?.passed {
                    passed += 1;
                }
            }
            let n = samples.len();
            let p_at_k = pass_at_k(n, passed, k);
            let p_pow_k = pass_power_k(n, passed, k);
            sum_at_k += p_at_k;
            sum_pow_k += p_pow_k;
            out_cases.push(TrialCaseStats {
                name: case.name.clone(),
                trials: n,
                passed,
                pass_at_k: p_at_k,
                pass_power_k: p_pow_k,
                k,
            });
        }
        let total = out_cases.len();
        Ok(PassAtKReport {
            k,
            total_cases: total,
            mean_pass_at_k: if total == 0 {
                1.0
            } else {
                sum_at_k / total as f64
            },
            mean_pass_power_k: if total == 0 {
                1.0
            } else {
                sum_pow_k / total as f64
            },
            cases: out_cases,
        })
    }
}

/// 批量评测提前止损策略（连续失败或累计失败率超阈值即刻终止）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EarlyStopper {
    pub max_consecutive_failures: Option<usize>,
    pub max_failure_rate: Option<f64>,
    pub min_samples_for_rate: usize,
}

impl EarlyStopper {
    pub fn new(max_consecutive_failures: Option<usize>, max_failure_rate: Option<f64>) -> Self {
        Self {
            max_consecutive_failures,
            max_failure_rate,
            min_samples_for_rate: 1,
        }
    }

    pub fn should_stop(&self, total: usize, failed: usize, consecutive_failures: usize) -> bool {
        if let Some(limit) = self.max_consecutive_failures
            && limit > 0
            && consecutive_failures >= limit
        {
            return true;
        }
        if let Some(rate_cap) = self.max_failure_rate
            && total >= self.min_samples_for_rate.max(1)
            && (failed as f64 / total as f64) > rate_cap
        {
            return true;
        }
        false
    }
}

/// 评测基线回归门禁配置。
#[derive(Debug, Clone, PartialEq)]
pub struct RegressionGate {
    pub max_pass_rate_drop: f64,
    pub fail_on_new_failure: bool,
    /// 冻结锚点标签：命中任一标签的用例若在候选集中失败，无视通过率容差直接判定回退。
    pub anchor_tags: Vec<String>,
}

impl Default for RegressionGate {
    fn default() -> Self {
        Self {
            max_pass_rate_drop: 0.0,
            fail_on_new_failure: true,
            anchor_tags: Vec::new(),
        }
    }
}

/// 基线 vs 候选评测对比结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegressionReport {
    pub regressed: bool,
    pub baseline_pass_rate: f64,
    pub candidate_pass_rate: f64,
    pub pass_rate_delta: f64,
    pub newly_failed: Vec<String>,
    pub regressed_tags: Vec<String>,
    #[serde(default)]
    pub broken_anchors: Vec<String>,
}

impl RegressionGate {
    /// 对比基线与候选评测报告，检测总通过率回退、新增失败用例、按 tag 退化与冻结锚点破损。
    pub fn compare(&self, baseline: &EvalReport, candidate: &EvalReport) -> RegressionReport {
        let base_rate = baseline.pass_rate();
        let cand_rate = candidate.pass_rate();
        let delta = cand_rate - base_rate;

        let base_pass: std::collections::BTreeSet<&str> = baseline
            .cases
            .iter()
            .filter(|c| c.passed)
            .map(|c| c.name.as_str())
            .collect();
        let newly_failed: Vec<String> = candidate
            .cases
            .iter()
            .filter(|c| !c.passed && base_pass.contains(c.name.as_str()))
            .map(|c| c.name.clone())
            .collect();

        // 修复/防指标刷分依据：被冻结的锚点用例在候选集中失败或缺失即视为硬回归，
        // 且必须以 baseline 的 anchor tag 为准，禁止通过摘除候选用例 tag 绕过门禁。
        let anchor_set: std::collections::BTreeSet<&str> =
            self.anchor_tags.iter().map(String::as_str).collect();
        let mut broken_anchors: Vec<String> = Vec::new();
        if !anchor_set.is_empty() {
            let mut cand_by_name = std::collections::BTreeMap::new();
            for c in &candidate.cases {
                cand_by_name.insert(c.name.as_str(), c);
                if !c.passed && c.tags.iter().any(|t| anchor_set.contains(t.as_str())) {
                    broken_anchors.push(c.name.clone());
                }
            }
            for base_case in &baseline.cases {
                if base_case
                    .tags
                    .iter()
                    .any(|t| anchor_set.contains(t.as_str()))
                {
                    let failed_or_missing = cand_by_name
                        .get(base_case.name.as_str())
                        .is_none_or(|c| !c.passed);
                    if failed_or_missing && !broken_anchors.contains(&base_case.name) {
                        broken_anchors.push(base_case.name.clone());
                    }
                }
            }
        }

        let mut regressed_tags = Vec::new();
        for tag in baseline.by_tag.keys() {
            match (baseline.tag_pass_rate(tag), candidate.tag_pass_rate(tag)) {
                (Some(b), Some(c)) if (b - c) > self.max_pass_rate_drop + 1e-12 => {
                    regressed_tags.push(tag.clone());
                }
                (Some(_), None) => {
                    regressed_tags.push(tag.clone());
                }
                _ => {}
            }
        }

        let rate_regressed = (base_rate - cand_rate) > self.max_pass_rate_drop + 1e-12;
        let case_regressed = self.fail_on_new_failure && !newly_failed.is_empty();
        let anchor_regressed = !broken_anchors.is_empty();
        RegressionReport {
            regressed: rate_regressed
                || case_regressed
                || anchor_regressed
                || !regressed_tags.is_empty(),
            baseline_pass_rate: base_rate,
            candidate_pass_rate: cand_rate,
            pass_rate_delta: delta,
            newly_failed,
            regressed_tags,
            broken_anchors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{JudgePrompt, JudgeVerdict};

    fn map(entries: &[(&str, &str, &[&str])]) -> BTreeMap<String, (String, Vec<String>)> {
        entries
            .iter()
            .map(|(name, text, tools)| {
                (
                    name.to_string(),
                    (
                        text.to_string(),
                        tools.iter().map(|s| s.to_string()).collect(),
                    ),
                )
            })
            .collect()
    }

    #[test]
    fn deterministic_pass_and_fail() {
        let cases = vec![
            EvalCase::new("c1", "t")
                .with_assertions(vec![Assertion::Contains { text: "Ok".into() }]),
            EvalCase::new("c2", "t").with_assertions(vec![Assertion::Contains {
                text: "missing".into(),
            }]),
        ];
        let outputs = map(&[("c1", "Result::Ok", &[]), ("c2", "nope", &[])]);
        let report = EvalRunner::deterministic_only()
            .run_set(&cases, &outputs)
            .expect("run");
        assert_eq!(report.total, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.failed_names(), vec!["c2"]);
        assert_eq!(report.judge_calls, 0);
    }

    #[test]
    fn missing_output_counts_as_failure() {
        let cases = vec![EvalCase::new("c1", "t")];
        let report = EvalRunner::deterministic_only()
            .run_set(&cases, &BTreeMap::new())
            .expect("run");
        assert_eq!(report.failed, 1, "缺输出必须算失败,不能假绿");
        assert!(!report.all_passed());
    }

    #[test]
    fn judge_skipped_when_assertions_fail() {
        let cases = vec![
            EvalCase::new("c1", "t").with_assertions(vec![Assertion::Contains {
                text: "required".into(),
            }]),
        ];
        let outputs = map(&[("c1", "missing it", &[])]);
        let judge = LlmJudge::new(Box::new(|_| panic!("断言失败时不应调用 judge")));
        let report = EvalRunner::with_judge(judge)
            .run_set(&cases, &outputs)
            .expect("run");
        assert_eq!(report.judge_skipped, 1);
        assert_eq!(report.judge_calls, 0);
    }

    #[test]
    fn judge_runs_when_assertions_pass() {
        let cases = vec![
            EvalCase::new("c1", "explain X")
                .with_expected("mentions Y")
                .with_assertions(vec![Assertion::Contains { text: "X".into() }]),
        ];
        let outputs = map(&[("c1", "X is because Y", &[])]);
        let judge = LlmJudge::new(Box::new(|prompt| {
            assert!(prompt.contains("explain X"));
            Ok((JudgeVerdict::Pass, "answered".to_string()))
        }));
        let report = EvalRunner::with_judge(judge)
            .run_set(&cases, &outputs)
            .expect("run");
        assert_eq!(report.judge_calls, 1);
        assert_eq!(report.passed, 1);
    }

    #[test]
    fn judge_fail_marks_case_failed() {
        let cases = vec![EvalCase::new("c1", "t")];
        let outputs = map(&[("c1", "some answer", &[])]);
        let judge = LlmJudge::new(Box::new(|_| {
            Ok((JudgeVerdict::Fail, "did not answer".to_string()))
        }));
        let report = EvalRunner::with_judge(judge)
            .run_set(&cases, &outputs)
            .expect("run");
        assert_eq!(report.failed, 1);
        assert_eq!(
            report.cases[0].judge.as_ref().map(|j| j.verdict),
            Some(JudgeVerdict::Fail)
        );
    }

    #[test]
    fn by_tag_aggregation() {
        let cases = vec![
            EvalCase::new("c1", "t")
                .with_tags(vec!["compaction".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
            EvalCase::new("c2", "t")
                .with_tags(vec!["compaction".into()])
                .with_assertions(vec![Assertion::Contains {
                    text: "missing".into(),
                }]),
            EvalCase::new("c3", "t")
                .with_tags(vec!["other".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let outputs = map(&[("c1", "ok", &[]), ("c2", "nope", &[]), ("c3", "ok", &[])]);
        let report = EvalRunner::deterministic_only()
            .run_set(&cases, &outputs)
            .expect("run");
        assert_eq!(report.by_tag["compaction"], (1, 2));
        assert_eq!(report.by_tag["other"], (1, 1));
        assert!((report.tag_pass_rate("compaction").unwrap() - 0.5).abs() < 1e-9);
        assert!((report.tag_pass_rate("other").unwrap() - 1.0).abs() < 1e-9);
        assert!(report.tag_pass_rate("nope").is_none());
    }

    #[test]
    fn empty_set_is_all_passed() {
        let report = EvalRunner::deterministic_only()
            .run_set(&[], &BTreeMap::new())
            .expect("run");
        assert!(report.all_passed());
        assert_eq!(report.pass_rate(), 1.0);
    }

    #[test]
    fn case_validation_rejects_empty_name() {
        let bad = EvalCase::new("", "t");
        assert!(bad.validate().is_err());
    }

    #[test]
    fn case_validation_propagates_assertion_errors() {
        let bad = EvalCase::new("c", "t").with_assertions(vec![Assertion::Matches {
            pattern: String::new(),
        }]);
        assert!(bad.validate().is_err());
    }

    #[test]
    fn report_summary_is_readable() {
        let cases = vec![EvalCase::new("c1", "t")];
        let outputs = map(&[("c1", "anything", &[])]);
        let report = EvalRunner::deterministic_only()
            .run_set(&cases, &outputs)
            .expect("run");
        let s = report.summary();
        assert!(s.contains("1/1"), "{s}");
        assert!(s.contains("100.0%"), "{s}");
    }

    #[test]
    fn custom_judge_prompt_is_used() {
        let cases = vec![EvalCase::new("c1", "t")];
        let outputs = map(&[("c1", "ans", &[])]);
        let judge = LlmJudge::new(Box::new(|prompt| {
            assert!(prompt.contains("必须提到性能"), "自定义标准未生效:{prompt}");
            Ok((JudgeVerdict::Pass, "ok".to_string()))
        }))
        .with_prompt(JudgePrompt::with_criteria("必须提到性能"));
        let report = EvalRunner::with_judge(judge)
            .run_set(&cases, &outputs)
            .expect("run");
        assert!(report.all_passed());
    }

    #[test]
    fn pass_at_k_and_pass_power_k_aggregate_correctly() {
        assert!((pass_at_k(4, 2, 2) - (1.0 - 1.0 / 6.0)).abs() < 1e-9);
        assert!((pass_power_k(4, 2, 2) - 0.25).abs() < 1e-9);

        let cases = vec![
            EvalCase::new("c1", "t")
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let mut trials = BTreeMap::new();
        trials.insert(
            "c1".into(),
            vec![
                ("ok".into(), vec![]),
                ("fail".into(), vec![]),
                ("ok".into(), vec![]),
                ("fail".into(), vec![]),
            ],
        );
        let report = EvalRunner::deterministic_only()
            .run_trials(&cases, &trials, 2)
            .unwrap();
        assert_eq!(report.total_cases, 1);
        assert!((report.mean_pass_at_k - (1.0 - 1.0 / 6.0)).abs() < 1e-9);
        assert!((report.mean_pass_power_k - 0.25).abs() < 1e-9);
    }

    #[test]
    fn early_stopper_halts_on_consecutive_or_rate() {
        let cases = vec![
            EvalCase::new("c1", "t")
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
            EvalCase::new("c2", "t")
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
            EvalCase::new("c3", "t")
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let outputs = map(&[("c1", "bad", &[]), ("c2", "bad", &[]), ("c3", "ok", &[])]);
        let stopper = EarlyStopper::new(Some(2), None);
        let (report, stopped) = EvalRunner::deterministic_only()
            .run_set_with_early_stop(&cases, &outputs, &stopper)
            .unwrap();
        assert!(stopped);
        assert_eq!(report.total, 2);
        assert_eq!(report.failed, 2);

        let rate_stopper = EarlyStopper {
            max_consecutive_failures: None,
            max_failure_rate: Some(0.4),
            min_samples_for_rate: 2,
        };
        let (report2, stopped2) = EvalRunner::deterministic_only()
            .run_set_with_early_stop(&cases, &outputs, &rate_stopper)
            .unwrap();
        assert!(stopped2);
        assert_eq!(report2.total, 2);
    }

    #[test]
    fn regression_gate_detects_pass_rate_and_case_regressions() {
        let cases = vec![
            EvalCase::new("c1", "t")
                .with_tags(vec!["core".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
            EvalCase::new("c2", "t")
                .with_tags(vec!["core".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let base_out = map(&[("c1", "ok", &[]), ("c2", "ok", &[])]);
        let cand_out = map(&[("c1", "ok", &[]), ("c2", "bad", &[])]);
        let runner = EvalRunner::deterministic_only();
        let baseline = runner.run_set(&cases, &base_out).unwrap();
        let candidate = runner.run_set(&cases, &cand_out).unwrap();

        let gate = RegressionGate {
            max_pass_rate_drop: 0.1,
            fail_on_new_failure: true,
            anchor_tags: Vec::new(),
        };
        let cmp = gate.compare(&baseline, &candidate);
        assert!(cmp.regressed);
        assert_eq!(cmp.newly_failed, vec!["c2"]);
        assert!((cmp.pass_rate_delta + 0.5).abs() < 1e-9);
        assert_eq!(cmp.regressed_tags, vec!["core"]);
        assert!(cmp.broken_anchors.is_empty());
    }

    #[test]
    fn regression_gate_blocks_broken_anchor_tags_regardless_of_tolerance() {
        let cases = vec![
            EvalCase::new("anchor_1", "a")
                .with_tags(vec!["anchor".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
            EvalCase::new("other_1", "o")
                .with_tags(vec!["general".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let base_out = map(&[("anchor_1", "ok", &[]), ("other_1", "ok", &[])]);
        let cand_out = map(&[("anchor_1", "bad", &[]), ("other_1", "ok", &[])]);
        let runner = EvalRunner::deterministic_only();
        let baseline = runner.run_set(&cases, &base_out).unwrap();
        let candidate = runner.run_set(&cases, &cand_out).unwrap();

        let gate = RegressionGate {
            max_pass_rate_drop: 1.0,
            fail_on_new_failure: false,
            anchor_tags: vec!["anchor".into()],
        };
        let cmp = gate.compare(&baseline, &candidate);
        assert!(cmp.regressed, "命中冻结锚点失败时应无视容差判定回退");
        assert_eq!(cmp.broken_anchors, vec!["anchor_1"]);
    }

    #[test]
    fn regression_gate_catches_anchor_whose_tag_was_stripped_in_candidate() {
        let base_cases = vec![
            EvalCase::new("anchor_1", "a")
                .with_tags(vec!["anchor".into()])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        // 候选集摘除了 anchor tag 且执行失败
        let cand_cases = vec![
            EvalCase::new("anchor_1", "a")
                .with_tags(vec![])
                .with_assertions(vec![Assertion::Contains { text: "ok".into() }]),
        ];
        let runner = EvalRunner::deterministic_only();
        let baseline = runner
            .run_set(&base_cases, &map(&[("anchor_1", "ok", &[])]))
            .unwrap();
        let candidate = runner
            .run_set(&cand_cases, &map(&[("anchor_1", "bad", &[])]))
            .unwrap();
        let gate = RegressionGate {
            max_pass_rate_drop: 1.0,
            fail_on_new_failure: false,
            anchor_tags: vec!["anchor".into()],
        };
        let cmp = gate.compare(&baseline, &candidate);
        assert!(
            cmp.regressed,
            "摘除候选用例 anchor tag 不得绕过冻结锚点门禁"
        );
        assert_eq!(cmp.broken_anchors, vec!["anchor_1"]);
    }
}
