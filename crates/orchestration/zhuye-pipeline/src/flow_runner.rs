//! DAG 工作流统一执行器与 JSON Checkpoint 断点续跑（S4.3）。
//!
//! 整合 [`FlowSpec`]（条件边）、[`levels_from_topo`]（层级并发调度）与
//! [`RunJournal`] / [`Checkpoint`]（先写后做审计与断点恢复）。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::dag::levels_from_topo;
use crate::durable::{Checkpoint, JournalRecord, RecoveryAction, RunJournal};
use crate::error::PipelineError;
use crate::flow::{EdgeCondition, FlowSpec, NodeErrorPolicy, validate_flow};
use crate::graph::DiGraph;

/// 节点执行的统一返回输出。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowStepOutcome {
    pub success: bool,
    pub output_text: String,
    #[serde(default)]
    pub output_json: serde_json::Value,
    #[serde(default)]
    pub error: Option<String>,
}

/// 可持久化到 JSON 的工作流断点状态。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowCheckpointState {
    pub run_id: String,
    pub spec: FlowSpec,
    pub journal: RunJournal,
    pub checkpoint: Checkpoint,
    pub outcomes: HashMap<String, FlowStepOutcome>,
}

/// 工作流执行报告。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowRunReport {
    pub run_id: String,
    /// `success` | `partial` | `failed`
    pub status: String,
    pub waves: Vec<Vec<String>>,
    pub executed: Vec<String>,
    pub skipped: Vec<String>,
    pub outcomes: HashMap<String, FlowStepOutcome>,
    pub checkpoint: Checkpoint,
}

fn edge_condition_satisfied(condition: &EdgeCondition, outcome: &FlowStepOutcome) -> bool {
    match condition {
        EdgeCondition::Always => true,
        EdgeCondition::OnSuccess => outcome.success,
        EdgeCondition::OnFailure => !outcome.success,
        EdgeCondition::WhenContains { text } => {
            outcome.success && outcome.output_text.contains(text)
        }
        EdgeCondition::WhenGreaterThan { field, value } => {
            outcome.success
                && outcome
                    .output_json
                    .get(field)
                    .and_then(|v| v.as_f64())
                    .is_some_and(|n| n > *value)
        }
    }
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 保存工作流断点 JSON 文件（父目录自动创建）。
pub fn save_checkpoint_file(path: &Path, state: &FlowCheckpointState) -> Result<(), PipelineError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PipelineError::Config(e.to_string()))?;
    }
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| PipelineError::Config(e.to_string()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| PipelineError::Config(e.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|e| PipelineError::Config(e.to_string()))?;
    Ok(())
}

/// 加载工作流断点 JSON 文件。
pub fn load_checkpoint_file(path: &Path) -> Result<FlowCheckpointState, PipelineError> {
    let raw = std::fs::read_to_string(path).map_err(|e| PipelineError::Config(e.to_string()))?;
    serde_json::from_str(&raw).map_err(|e| PipelineError::Config(e.to_string()))
}

/// 按 [`FlowSpec`] 执行或从 [`FlowCheckpointState`] 断点恢复工作流 DAG。
///
/// - 先校验 [`validate_flow`] 与 [`DiGraph`] 拓扑波次；
/// - 对已完整完成的节点按 [`RunJournal`] 恢复计划自动跳过并复用历史结果；
/// - 同一无依赖波次内节点并行执行，失败后按节点 `NodeErrorPolicy` 与条件边决定下游是否触发或跳过；
/// - 若提供 `checkpoint_path`，每步完成/失败即持久化断点。
pub async fn execute_flow_with_checkpoint<F, Fut>(
    state: &mut FlowCheckpointState,
    checkpoint_path: Option<&Path>,
    runner: F,
) -> Result<FlowRunReport, PipelineError>
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: Future<Output = FlowStepOutcome> + Send,
{
    validate_flow(&state.spec).map_err(|e| PipelineError::Config(e.to_string()))?;

    let mut graph = DiGraph::new();
    for node in &state.spec.nodes {
        graph.add_node(&node.name)?;
    }
    for edge in &state.spec.edges {
        graph.add_edge(&edge.from, &edge.to)?;
    }
    let topo = graph.topo_sort()?;
    let waves = levels_from_topo(&topo, &graph)?;

    let recovery = state.journal.recovery_plan(&topo, &[]);
    let node_map: HashMap<String, &crate::flow::FlowNode> = state
        .spec
        .nodes
        .iter()
        .map(|n| (n.name.clone(), n))
        .collect();

    let mut executed = Vec::new();
    let mut skipped = Vec::new();
    let mut aborted = false;

    for wave in &waves {
        let mut to_run = Vec::new();
        for node_name in wave {
            if aborted {
                skipped.push(node_name.clone());
                continue;
            }
            if recovery.actions.get(node_name) == Some(&RecoveryAction::Skip)
                && state.outcomes.contains_key(node_name)
            {
                continue;
            }
            // 判断入边条件：若存在入边，至少一条入边条件成立才执行，否则跳过该分支。
            let incoming: Vec<&crate::flow::FlowEdge> = state
                .spec
                .edges
                .iter()
                .filter(|e| e.to == *node_name)
                .collect();
            if !incoming.is_empty() {
                let any_satisfied = incoming.iter().any(|edge| {
                    state
                        .outcomes
                        .get(&edge.from)
                        .is_some_and(|out| edge_condition_satisfied(&edge.condition, out))
                });
                if !any_satisfied {
                    skipped.push(node_name.clone());
                    continue;
                }
            }
            to_run.push(node_name.clone());
        }

        if to_run.is_empty() {
            continue;
        }

        let ts = now_epoch_secs();
        for name in &to_run {
            state.journal.append(JournalRecord::StepStarted {
                step: name.clone(),
                at: ts,
            });
        }

        // 同波次节点并发执行，收集输出后按顺序更新账本。
        let upstream_snapshot = serde_json::to_value(&state.outcomes).unwrap_or_default();
        let futs = to_run.iter().map(|name| {
            let fut = runner(name.clone(), upstream_snapshot.clone());
            async move { (name.clone(), fut.await) }
        });
        let wave_results = futures::future::join_all(futs).await;

        let settle_ts = now_epoch_secs();
        let mut wave_abort = false;
        for (name, outcome) in wave_results {
            executed.push(name.clone());
            if outcome.success {
                state.journal.append(JournalRecord::StepCompleted {
                    step: name.clone(),
                    at: settle_ts,
                    result: outcome.output_json.clone(),
                });
            } else {
                state.journal.append(JournalRecord::StepFailed {
                    step: name.clone(),
                    at: settle_ts,
                    error: outcome
                        .error
                        .clone()
                        .unwrap_or_else(|| "step failed".to_string()),
                });
                let policy = node_map
                    .get(&name)
                    .map_or(NodeErrorPolicy::Abort, |n| n.policy.on_error);
                if policy == NodeErrorPolicy::Abort {
                    let has_failure_branch =
                        state.spec.edges.iter().any(|e| {
                            e.from == name && matches!(e.condition, EdgeCondition::OnFailure)
                        });
                    if !has_failure_branch {
                        wave_abort = true;
                    }
                }
            }
            state.outcomes.insert(name, outcome);
        }
        state.checkpoint = Checkpoint::from_journal(&state.journal, settle_ts);
        if let Some(path) = checkpoint_path {
            save_checkpoint_file(path, state)?;
        }
        if wave_abort {
            aborted = true;
        }
    }

    let failed_any = state.outcomes.values().any(|o| !o.success);
    let skipped_set: HashSet<&String> = skipped.iter().collect();
    let status = if aborted {
        "failed"
    } else if failed_any || !skipped_set.is_empty() {
        "partial"
    } else {
        "success"
    };

    Ok(FlowRunReport {
        run_id: state.run_id.clone(),
        status: status.to_string(),
        waves,
        executed,
        skipped,
        outcomes: state.outcomes.clone(),
        checkpoint: state.checkpoint.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{FlowEdge, FlowNode};

    #[tokio::test]
    async fn parallel_dag_branching_and_checkpoint_resume_work() {
        let dir = tempfile::tempdir().unwrap();
        let cp_path = dir.path().join("flow-cp.json");

        // 构造菱形/条件工作流：plan -> (ok_branch[OnSuccess], err_branch[OnFailure])
        let spec = FlowSpec::new()
            .add_node(FlowNode::new("plan", "agent"))
            .add_node(FlowNode::new("ok_branch", "shell"))
            .add_node(FlowNode::new("err_branch", "shell"))
            .add_edge(FlowEdge::new("plan", "ok_branch").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("plan", "err_branch").when(EdgeCondition::OnFailure));

        let mut state = FlowCheckpointState {
            run_id: "run-dag-1".into(),
            spec: spec.clone(),
            ..Default::default()
        };

        let report =
            execute_flow_with_checkpoint(&mut state, Some(&cp_path), |node, _ctx| async move {
                match node.as_str() {
                    "plan" => FlowStepOutcome {
                        success: true,
                        output_text: "planned".into(),
                        output_json: serde_json::json!({"ok": true}),
                        error: None,
                    },
                    "ok_branch" => FlowStepOutcome {
                        success: true,
                        output_text: "applied".into(),
                        output_json: serde_json::json!({"ok": true}),
                        error: None,
                    },
                    other => panic!("unexpected branch executed: {other}"),
                }
            })
            .await
            .unwrap();

        assert_eq!(report.executed, vec!["plan", "ok_branch"]);
        assert_eq!(report.skipped, vec!["err_branch"]);
        assert_eq!(report.status, "partial");
        assert!(cp_path.is_file());

        // 从断点加载并续跑（新增后续节点 join 依赖 ok_branch）：plan 和 ok_branch 必须跳过不再重跑
        let mut resumed = load_checkpoint_file(&cp_path).unwrap();
        resumed.spec = resumed
            .spec
            .add_node(FlowNode::new("join", "agent"))
            .add_edge(FlowEdge::new("ok_branch", "join").when(EdgeCondition::OnSuccess));

        let report2 =
            execute_flow_with_checkpoint(&mut resumed, Some(&cp_path), |node, _ctx| async move {
                assert_eq!(node, "join", "已完成节点必须跳过，只运行新后续节点");
                FlowStepOutcome {
                    success: true,
                    output_text: "joined".into(),
                    output_json: serde_json::json!({}),
                    error: None,
                }
            })
            .await
            .unwrap();

        assert_eq!(report2.executed, vec!["join"]);
    }
}
