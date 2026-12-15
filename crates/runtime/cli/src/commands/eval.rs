//! `zhuye eval` —— 离线确定性评分、多试验 pass@k 汇总、端到端场景回放与 VCR 磁带校验。

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use zhuye_eval::{EvalCase, EvalRunner};

#[derive(Deserialize)]
#[serde(untagged)]
enum ScoreInput {
    SingleBundle {
        cases: Vec<EvalCase>,
        outputs: BTreeMap<String, (String, Vec<String>)>,
    },
    TrialsBundle {
        cases: Vec<EvalCase>,
        trials: BTreeMap<String, Vec<(String, Vec<String>)>>,
    },
}

/// 对确定性用例集及输出执行打分（或按 `--k` 计算 pass@k / pass^k）。
pub(crate) fn run_score(
    suite_path: &Path,
    outputs_path: Option<&Path>,
    k: Option<usize>,
    json_out: bool,
) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(suite_path)
        .map_err(|e| anyhow::anyhow!("读取评测集 {}: {e}", suite_path.display()))?;

    let runner = EvalRunner::deterministic_only();
    if let Some(out_file) = outputs_path {
        let cases: Vec<EvalCase> = serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("解析 EvalCase 列表 {}: {e}", suite_path.display()))?;
        let out_raw = std::fs::read_to_string(out_file)
            .map_err(|e| anyhow::anyhow!("读取输出文件 {}: {e}", out_file.display()))?;
        if let Some(k_val) = k {
            let trials: BTreeMap<String, Vec<(String, Vec<String>)>> =
                serde_json::from_str(&out_raw)?;
            let report = runner.run_trials(&cases, &trials, k_val.max(1))?;
            return emit_trials_report(&report, json_out);
        }
        let outputs: BTreeMap<String, (String, Vec<String>)> = serde_json::from_str(&out_raw)?;
        let report = runner.run_set(&cases, &outputs)?;
        return emit_eval_report(&report, json_out);
    }

    let parsed: ScoreInput = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("解析评测输入包 {}: {e}", suite_path.display()))?;
    match parsed {
        ScoreInput::SingleBundle { cases, outputs } => {
            if let Some(k_val) = k {
                let trials = outputs
                    .into_iter()
                    .map(|(name, sample)| (name, vec![sample]))
                    .collect();
                let report = runner.run_trials(&cases, &trials, k_val.max(1))?;
                emit_trials_report(&report, json_out)
            } else {
                let report = runner.run_set(&cases, &outputs)?;
                emit_eval_report(&report, json_out)
            }
        }
        ScoreInput::TrialsBundle { cases, trials } => {
            let report = runner.run_trials(&cases, &trials, k.unwrap_or(1).max(1))?;
            emit_trials_report(&report, json_out)
        }
    }
}

fn emit_eval_report(report: &zhuye_eval::EvalReport, json_out: bool) -> anyhow::Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        println!("评测结果: {}", report.summary());
        for c in &report.cases {
            let status = if c.passed { "PASS" } else { "FAIL" };
            println!("  [{status}] {}", c.name);
        }
    }
    if !report.all_passed() {
        anyhow::bail!(
            "评测存在 {} 个失败用例: {:?}",
            report.failed,
            report.failed_names()
        );
    }
    Ok(())
}

fn emit_trials_report(report: &zhuye_eval::PassAtKReport, json_out: bool) -> anyhow::Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        println!(
            "pass@{} = {:.3}, pass^{} = {:.3} (cases={})",
            report.k, report.mean_pass_at_k, report.k, report.mean_pass_power_k, report.total_cases
        );
    }
    Ok(())
}

struct TempWorkspace(std::path::PathBuf);

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 基于 `zhuye_core::eval::EvalScenario` 在临时工作区执行全链路离线场景回放验证。
pub(crate) async fn run_scenario(path: &Path, json_out: bool) -> anyhow::Result<()> {
    let scenario =
        zhuye_core::eval::EvalScenario::from_json_file(path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let ws_path = std::env::temp_dir().join(format!("zhuye-eval-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws_path).map_err(|e| anyhow::anyhow!("创建临时工作区失败: {e}"))?;
    let ws = TempWorkspace(ws_path);
    let report = zhuye_core::eval::run_scenario(&scenario, &ws.0).await;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.passed {
        println!(
            "[PASS] scenario `{}` (model_calls={}, duration={}ms)",
            report.name, report.model_calls, report.duration_ms
        );
    } else {
        println!("[FAIL] scenario `{}`:", report.name);
        for f in &report.failures {
            println!("  - {f}");
        }
    }
    if !report.passed {
        anyhow::bail!("场景回放失败: {:?}", report.failures);
    }
    Ok(())
}

/// 校验 VCR 磁带 JSON 完整性并打印条目摘要。
pub(crate) fn check_vcr_cassette(path: &Path, json_out: bool) -> anyhow::Result<()> {
    if !path.exists() {
        anyhow::bail!("VCR 磁带不存在: {}", path.display());
    }
    let cassette = zhuye_llm::VcrCassette::load(path)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&cassette)?);
    } else {
        println!(
            "VCR v{}: {} 条录制条目（{}）",
            cassette.version,
            cassette.entries.len(),
            path.display()
        );
        for (i, entry) in cassette.entries.iter().enumerate() {
            println!(
                "  #{i} model={} fp={} events={}",
                entry.model,
                &entry.request_fingerprint[..12.min(entry.request_fingerprint.len())],
                entry.events.len()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_score_passes_and_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let suite = dir.path().join("suite.json");
        std::fs::write(
            &suite,
            r#"{
              "cases": [{
                "name": "regex_and_schema",
                "task": "return structured ok",
                "assertions": [
                  { "kind": "matches", "pattern": "\"ok\":true" },
                  { "kind": "json_schema", "schema": { "type": "object", "required": ["ok"] } }
                ]
              }],
              "outputs": {
                "regex_and_schema": ["{\"ok\":true}", []]
              }
            }"#,
        )
        .unwrap();
        run_score(&suite, None, None, true).unwrap();
    }

    #[tokio::test]
    async fn eval_scenario_executes_mock_script_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let scen = dir.path().join("scenario.json");
        std::fs::write(
            &scen,
            r#"{
              "name": "cli-eval-smoke",
              "ops": [{ "user_input": { "text": "say ok" } }],
              "script": [[{ "text": { "text": "all ok" } }]],
              "expect": {
                "event_order": ["turn_started", "turn_complete"],
                "final_status": "success"
              }
            }"#,
        )
        .unwrap();
        run_scenario(&scen, false).await.unwrap();
    }

    #[test]
    fn vcr_check_validates_cassette_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cassette.json");
        let mut c = zhuye_llm::VcrCassette::new();
        c.entries.push(zhuye_llm::VcrEntry {
            request_fingerprint: "0123456789abcdef0123456789abcdef".into(),
            model: "mock/test".into(),
            events: vec![zhuye_llm::ChatEvent::MessageStop],
        });
        c.save(&p).unwrap();
        check_vcr_cassette(&p, true).unwrap();
    }
}
