//! DAG 工作流统一执行器与 JSON Checkpoint 断点续跑。
//!
//! 整合 [`FlowSpec`]（条件边）、[`levels_from_topo`]（层级并发调度）与
//! [`RunJournal`] / [`Checkpoint`]（先写后做审计与断点恢复）。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;

use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};

use crate::dag::levels_from_topo;
use crate::durable::{Checkpoint, JournalRecord, RecoveryAction, RunJournal};
use crate::error::PipelineError;
use crate::flow::{
    EdgeCondition, FlowNode, FlowSpec, LoopSpec, NodeErrorPolicy, NodePolicy, validate_flow,
};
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

fn is_skipped_by_won_parallel_race(
    parallel: &[crate::flow::ParallelSpec],
    won_groups: &HashSet<usize>,
    node_name: &str,
) -> bool {
    won_groups.iter().any(|&idx| {
        parallel
            .get(idx)
            .is_some_and(|p| p.branches.iter().any(|b| b == node_name))
    })
}

fn inject_loop_meta(base: &serde_json::Value, meta: serde_json::Value) -> serde_json::Value {
    match base {
        serde_json::Value::Object(map) => {
            let mut next = map.clone();
            next.insert("_loop".to_string(), meta);
            serde_json::Value::Object(next)
        }
        other => serde_json::json!({
            "upstream": other,
            "_loop": meta,
        }),
    }
}

async fn execute_attempt_with_policy<F, Fut>(
    node_name: &str,
    policy: &NodePolicy,
    upstream: serde_json::Value,
    runner: &F,
) -> FlowStepOutcome
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: Future<Output = FlowStepOutcome> + Send,
{
    let mut last_outcome = FlowStepOutcome::default();
    for attempt in 0..=policy.max_retries {
        let fut = runner(node_name.to_string(), upstream.clone());
        let outcome = match policy.timeout_secs {
            Some(secs) => {
                match tokio::time::timeout(std::time::Duration::from_secs(secs), fut).await {
                    Ok(out) => out,
                    Err(_) => FlowStepOutcome {
                        success: false,
                        output_text: String::new(),
                        output_json: serde_json::json!({ "timeout_secs": secs }),
                        error: Some(format!("node '{node_name}' timed out after {secs}s")),
                    },
                }
            }
            None => fut.await,
        };
        if outcome.success || attempt == policy.max_retries {
            return outcome;
        }
        last_outcome = outcome;
        tokio::task::yield_now().await;
    }
    last_outcome
}

async fn execute_flow_node<F, Fut>(
    node_name: &str,
    node: Option<&FlowNode>,
    upstream: serde_json::Value,
    runner: &F,
) -> FlowStepOutcome
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: Future<Output = FlowStepOutcome> + Send,
{
    let policy = node.map(|n| &n.policy).cloned().unwrap_or_default();
    let Some(loop_spec) = node.and_then(|n| n.loop_spec.as_ref()) else {
        return execute_attempt_with_policy(node_name, &policy, upstream, runner).await;
    };

    match loop_spec {
        LoopSpec::Times { count } => {
            if *count == 0 {
                return FlowStepOutcome {
                    success: true,
                    output_text: String::new(),
                    output_json: serde_json::json!({ "iterations": 0 }),
                    error: None,
                };
            }
            let mut last = FlowStepOutcome::default();
            for i in 0..*count {
                let input = inject_loop_meta(
                    &upstream,
                    serde_json::json!({ "iteration": i, "total": count }),
                );
                last = execute_attempt_with_policy(node_name, &policy, input, runner).await;
                if !last.success {
                    return last;
                }
            }
            last
        }
        LoopSpec::While { max } => {
            if *max == 0 {
                return FlowStepOutcome {
                    success: false,
                    output_text: String::new(),
                    output_json: serde_json::Value::Null,
                    error: Some(format!("node '{node_name}': While loop max must be > 0")),
                };
            }
            let mut last = FlowStepOutcome::default();
            for i in 0..*max {
                let input = inject_loop_meta(
                    &upstream,
                    serde_json::json!({
                        "iteration": i,
                        "max": max,
                        "prev": last.output_json,
                    }),
                );
                last = execute_attempt_with_policy(node_name, &policy, input, runner).await;
                let explicit_continue = last
                    .output_json
                    .get("should_loop")
                    .or_else(|| last.output_json.get("continue"))
                    .and_then(|v| v.as_bool());
                let keep_going = explicit_continue.unwrap_or(!last.success);
                if !keep_going {
                    return last;
                }
            }
            last
        }
        LoopSpec::ForEach { items } => {
            let mut results = Vec::with_capacity(items.len());
            let mut texts = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let input = inject_loop_meta(
                    &upstream,
                    serde_json::json!({
                        "item": item,
                        "index": idx,
                        "total": items.len(),
                    }),
                );
                let out = execute_attempt_with_policy(node_name, &policy, input, runner).await;
                if !out.success {
                    return out;
                }
                if !out.output_text.is_empty() {
                    texts.push(out.output_text.clone());
                }
                results.push(out.output_json);
            }
            FlowStepOutcome {
                success: true,
                output_text: texts.join("\n"),
                output_json: serde_json::json!({ "items": results }),
                error: None,
            }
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
    // 记录在 `ParallelSpec { require_all: false }` 竞速组中已被赢家终结的组索引，
    // 防止同组其余未完成/后续波次分支继续执行。
    let mut race_won_groups: HashSet<usize> = HashSet::new();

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
            if is_skipped_by_won_parallel_race(&state.spec.parallel, &race_won_groups, node_name) {
                skipped.push(node_name.clone());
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
                    state.outcomes.get(&edge.from).is_some_and(|out| {
                        if !out.success && edge.condition == EdgeCondition::Always {
                            // `ErrorBranch` 下失败节点只应沿 `OnFailure` 分支流转；
                            // 仅 `Continue` 策略允许无条件 `Always` 边继续向下游执行。
                            node_map
                                .get(&edge.from)
                                .is_some_and(|n| n.policy.on_error == NodeErrorPolicy::Continue)
                        } else {
                            edge_condition_satisfied(&edge.condition, out)
                        }
                    })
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

        // 将本波次节点按 `ParallelSpec(require_all=false)` 竞速组与普通节点切分调度。
        let upstream_snapshot = serde_json::to_value(&state.outcomes).unwrap_or_default();
        let mut race_batches: Vec<(usize, Vec<String>)> = Vec::new();
        let mut normal_nodes: Vec<String> = Vec::new();
        for name in &to_run {
            if let Some(group_idx) = state
                .spec
                .parallel
                .iter()
                .position(|p| !p.require_all && p.branches.iter().any(|b| b == name))
            {
                if let Some((_, members)) =
                    race_batches.iter_mut().find(|(idx, _)| *idx == group_idx)
                {
                    members.push(name.clone());
                } else {
                    race_batches.push((group_idx, vec![name.clone()]));
                }
            } else {
                normal_nodes.push(name.clone());
            }
        }

        let mut wave_results: Vec<(String, FlowStepOutcome)> = Vec::new();
        for (group_idx, group_members) in race_batches {
            let mut futs = FuturesUnordered::new();
            for name in &group_members {
                let node_ref = node_map.get(name).copied();
                let snap = upstream_snapshot.clone();
                let name_owned = name.clone();
                let runner_ref = &runner;
                futs.push(async move {
                    let out = execute_flow_node(&name_owned, node_ref, snap, runner_ref).await;
                    (name_owned, out)
                });
            }
            let mut finished_names = HashSet::new();
            while let Some((name, outcome)) = futs.next().await {
                finished_names.insert(name.clone());
                let won = outcome.success;
                wave_results.push((name, outcome));
                if won {
                    race_won_groups.insert(group_idx);
                    // 竞速组已有分支成功：直接丢弃未完成分支 future 并标为 skipped。
                    drop(futs);
                    for remaining in &group_members {
                        if !finished_names.contains(remaining) {
                            skipped.push(remaining.clone());
                        }
                    }
                    break;
                }
            }
        }

        if !normal_nodes.is_empty() {
            let futs = normal_nodes.iter().map(|name| {
                let node_ref = node_map.get(name).copied();
                let snap = upstream_snapshot.clone();
                let name_owned = name.clone();
                let runner_ref = &runner;
                async move {
                    let out = execute_flow_node(&name_owned, node_ref, snap, runner_ref).await;
                    (name_owned, out)
                }
            });
            wave_results.extend(futures::future::join_all(futs).await);
        }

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
                match policy {
                    NodeErrorPolicy::Abort => {
                        let has_failure_branch = state.spec.edges.iter().any(|e| {
                            e.from == name && matches!(e.condition, EdgeCondition::OnFailure)
                        });
                        if !has_failure_branch {
                            wave_abort = true;
                        }
                    }
                    NodeErrorPolicy::Continue | NodeErrorPolicy::ErrorBranch => {
                        // `Continue` 与 `ErrorBranch` 不中止整条流水线：前者放行下游，
                        // 后者仅激活匹配的 `OnFailure` 分支。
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

    #[tokio::test]
    async fn flow_runner_enforces_retries_timeout_continue_loop_and_race() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let mut spec = FlowSpec::new()
            .add_node(FlowNode::new("flaky", "agent").with_policy(NodePolicy {
                max_retries: 2,
                timeout_secs: Some(2),
                cacheable: false,
                on_error: NodeErrorPolicy::Abort,
            }))
            .add_node(FlowNode::new("soft_fail", "agent").with_policy(NodePolicy {
                max_retries: 0,
                timeout_secs: None,
                cacheable: false,
                on_error: NodeErrorPolicy::Continue,
            }))
            .add_node(
                FlowNode::new("loop_counter", "agent").with_loop(LoopSpec::Times { count: 3 }),
            )
            .add_node(FlowNode::new("race_fast", "agent"))
            .add_node(FlowNode::new("race_slow", "agent"))
            .add_edge(FlowEdge::new("flaky", "soft_fail").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("soft_fail", "loop_counter").when(EdgeCondition::Always))
            .add_edge(FlowEdge::new("loop_counter", "race_fast").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("loop_counter", "race_slow").when(EdgeCondition::OnSuccess));
        spec.parallel.push(crate::flow::ParallelSpec {
            branches: vec!["race_fast".into(), "race_slow".into()],
            require_all: false,
        });

        let flaky_calls = Arc::new(AtomicU32::new(0));
        let loop_calls = Arc::new(AtomicU32::new(0));
        let mut state = FlowCheckpointState {
            run_id: "run-7b".into(),
            spec,
            ..Default::default()
        };
        let cp_path = dir.path().join("flow7b.json");
        let report = execute_flow_with_checkpoint(&mut state, Some(&cp_path), {
            let flaky_calls = Arc::clone(&flaky_calls);
            let loop_calls = Arc::clone(&loop_calls);
            move |node, _upstream| {
                let flaky_calls = Arc::clone(&flaky_calls);
                let loop_calls = Arc::clone(&loop_calls);
                async move {
                    match node.as_str() {
                        "flaky" => {
                            let n = flaky_calls.fetch_add(1, Ordering::SeqCst);
                            if n < 2 {
                                FlowStepOutcome {
                                    success: false,
                                    error: Some("transient".into()),
                                    ..Default::default()
                                }
                            } else {
                                FlowStepOutcome {
                                    success: true,
                                    output_text: "recovered".into(),
                                    output_json: serde_json::json!({"attempts": n + 1}),
                                    error: None,
                                }
                            }
                        }
                        "soft_fail" => FlowStepOutcome {
                            success: false,
                            error: Some("non-fatal".into()),
                            ..Default::default()
                        },
                        "loop_counter" => {
                            let n = loop_calls.fetch_add(1, Ordering::SeqCst) + 1;
                            FlowStepOutcome {
                                success: true,
                                output_text: format!("iter {n}"),
                                output_json: serde_json::json!({"iters": n}),
                                error: None,
                            }
                        }
                        "race_fast" => FlowStepOutcome {
                            success: true,
                            output_text: "fast won".into(),
                            output_json: serde_json::json!({"winner": "fast"}),
                            error: None,
                        },
                        "race_slow" => {
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            FlowStepOutcome {
                                success: true,
                                output_text: "slow".into(),
                                ..Default::default()
                            }
                        }
                        other => panic!("unexpected node: {other}"),
                    }
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(
            flaky_calls.load(Ordering::SeqCst),
            3,
            "flaky 应重试至第 3 次成功"
        );
        assert_eq!(
            loop_calls.load(Ordering::SeqCst),
            3,
            "Times=3 应循环执行 3 次"
        );
        assert!(report.executed.contains(&"loop_counter".to_string()));
        assert!(report.executed.contains(&"race_fast".to_string()));
        assert!(report.skipped.contains(&"race_slow".to_string()));
        assert_eq!(
            report.status, "partial",
            "Continue 软失败 + 竞速跳过应产出 partial"
        );
    }

    #[tokio::test]
    async fn flow_runner_timeout_fails_after_deadline() {
        let spec =
            FlowSpec::new().add_node(FlowNode::new("slow", "agent").with_policy(NodePolicy {
                max_retries: 0,
                timeout_secs: Some(0),
                cacheable: false,
                on_error: NodeErrorPolicy::Abort,
            }));
        let mut state = FlowCheckpointState {
            run_id: "run-timeout".into(),
            spec,
            ..Default::default()
        };
        let report = execute_flow_with_checkpoint(&mut state, None, |_n, _| async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            FlowStepOutcome {
                success: true,
                ..Default::default()
            }
        })
        .await
        .unwrap();
        assert_eq!(report.status, "failed");
        assert!(
            state.outcomes["slow"]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("timed out")
        );
    }
}
