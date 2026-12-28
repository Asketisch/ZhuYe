//! DAG 工作流统一执行器与 JSON Checkpoint 断点续跑。
//!
//! 整合 [`FlowSpec`]（条件边）、[`levels_from_topo`]（层级并发调度）与
//! [`RunJournal`] / [`Checkpoint`]（先写后做审计与断点恢复）。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::Write;
use std::path::Path;

use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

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

/// 判断单步失败输出是否允许继续重试（命中 `non_retryable_errors` 任一子串即 fail-closed 立即中止）。
pub fn is_retryable_outcome(outcome: &FlowStepOutcome, policy: &NodePolicy) -> bool {
    if outcome.success {
        return false;
    }
    let Some(err) = outcome.error.as_deref() else {
        return true;
    };
    let lower = err.to_ascii_lowercase();
    !policy
        .non_retryable_errors
        .iter()
        .any(|needle| !needle.trim().is_empty() && lower.contains(&needle.to_ascii_lowercase()))
}

/// 基于 `(node_name, attempt)` 的确定性 FNV-1a 抖动指数退避（`0.8x + 0.2x*unit`，防浮点转整溢出）。
///
/// 修复原因/依据：此前 `flow_runner.rs` 使用裸 `yield_now()` 紧循环重试，易瞬时打爆限流下游；
/// 同时参考 Temporal 溢出警示，在指数计算全链路使用饱和乘法避免睡 292 年或回绕负数。
pub fn deterministic_retry_backoff_ms(node_name: &str, attempt: u32, policy: &NodePolicy) -> u64 {
    let initial = policy.retry_initial_ms.unwrap_or(100).max(1);
    let max_ms = policy.retry_max_ms.unwrap_or(30_000).max(initial);
    let exp = attempt.min(20);
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    let base = initial.saturating_mul(factor).min(max_ms);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in node_name.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for b in attempt.to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let jitter_pct = hash % 201; // 0..=200 -> 0.0%..=20.0%
    // 修复原因/依据：此前先除后乘（base / 10 * 8）在 base < 10 时会截断为 0ms，改为先饱和乘后除。
    let floor_part = base.saturating_mul(8) / 10;
    let jitter_part = base.saturating_mul(jitter_pct) / 1000;
    let delay = floor_part.saturating_add(jitter_part).min(max_ms);
    delay.max(1)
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
        if outcome.success
            || attempt == policy.max_retries
            || !is_retryable_outcome(&outcome, policy)
        {
            return outcome;
        }
        last_outcome = outcome;
        let delay_ms = deterministic_retry_backoff_ms(node_name, attempt, policy);
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    last_outcome
}

async fn execute_flow_node<F, Fut>(
    node_name: &str,
    node: Option<&FlowNode>,
    upstream: serde_json::Value,
    in_cycle: bool,
    cycle_pass: usize,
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
    // 修复原因/依据：位于反向反馈边周期内的 Times/While 已由外层 'dag_pass 按 max_iterations
    // 控制次数，跳过局部循环避免 N×N 放大；ForEach 在周期内按 cycle_pass 单步取值执行，
    // 保留 _loop.{item,index,total} 且避免每轮外层循环都重跑全部 items 导致 N×N 放大。
    match loop_spec {
        LoopSpec::Times { count: 0 } => {
            return FlowStepOutcome {
                success: true,
                output_text: String::new(),
                output_json: serde_json::json!({ "iterations": 0 }),
                error: None,
            };
        }
        LoopSpec::While { max: 0 } => {
            return FlowStepOutcome {
                success: false,
                output_text: String::new(),
                output_json: serde_json::Value::Null,
                error: Some(format!("node '{node_name}': While loop max must be > 0")),
            };
        }
        LoopSpec::ForEach { items } if items.is_empty() => {
            return FlowStepOutcome {
                success: true,
                output_text: String::new(),
                output_json: serde_json::json!({ "items": [], "iterations": 0 }),
                error: None,
            };
        }
        LoopSpec::Times { .. } | LoopSpec::While { .. } if in_cycle => {
            return execute_attempt_with_policy(node_name, &policy, upstream, runner).await;
        }
        LoopSpec::ForEach { items } if in_cycle => {
            let Some(item) = items.get(cycle_pass) else {
                return FlowStepOutcome {
                    success: true,
                    output_text: String::new(),
                    output_json: serde_json::json!({
                        "skipped": "foreach_exhausted",
                        "index": cycle_pass,
                        "total": items.len(),
                    }),
                    error: None,
                };
            };
            let input = inject_loop_meta(
                &upstream,
                serde_json::json!({
                    "item": item,
                    "index": cycle_pass,
                    "total": items.len(),
                }),
            );
            return execute_attempt_with_policy(node_name, &policy, input, runner).await;
        }
        _ => {}
    }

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

/// 写回并 `sync_all()` fsync 工作流断点 JSON 文件（`StepStarted` 先写后做 + 波次落盘通用）。
pub fn save_checkpoint_file(path: &Path, state: &FlowCheckpointState) -> Result<(), PipelineError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PipelineError::Config(e.to_string()))?;
    }
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| PipelineError::Config(e.to_string()))?;
    // 修复原因/依据：固定 `.json.tmp` 在并发写同一断点文件时会互相截断覆盖；改为 pid+序号唯一临时文件。
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), seq));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(PipelineError::Config(e.to_string()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PipelineError::Config(e.to_string()));
    }
    Ok(())
}

/// 恢复未声明幂等的在途步骤（`RecoveryAction::Uncertain`）时的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UncertainStepPolicy {
    /// 失败关闭：拒绝自动重放，返回 [`PipelineError::UncertainSteps`] 由人工或上游门控确认。
    #[default]
    Fail,
    /// 调用方/门控已显式确认可安全重放。
    Replay,
    /// 将未决在途步骤视作跳过，继续后续波次。
    Skip,
}

/// 可选工作流执行配置（支持取消令牌、模板输入、受控环路与 Uncertain 恢复策略）。
#[derive(Debug, Clone, Default)]
pub struct FlowRunOptions {
    /// 外部取消令牌；触发时立即中止在途 worker 并落盘中断状态。
    pub cancel: Option<CancellationToken>,
    /// 供 `{{input.<key>}}` 模板渲染使用的工作流级输入变量。
    pub inputs: HashMap<String, String>,
    /// 供 `{{topic}}` 模板渲染使用的主题串。
    pub topic: String,
    /// 面对非幂等崩溃遗留步骤时的恢复策略（默认 fail-closed）。
    pub uncertain_policy: UncertainStepPolicy,
}

/// 将步骤结果映射为供 `crate::template::render` / `render_json` 使用的上游上下文表。
pub fn outcomes_to_template_map(
    outcomes: &HashMap<String, FlowStepOutcome>,
) -> HashMap<String, serde_json::Value> {
    outcomes
        .iter()
        .map(|(k, o)| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "text".into(),
                serde_json::Value::String(o.output_text.clone()),
            );
            obj.insert("output".into(), o.output_json.clone());
            obj.insert("success".into(), serde_json::Value::Bool(o.success));
            if let Some(map) = o.output_json.as_object() {
                for (fk, fv) in map {
                    obj.entry(fk.clone()).or_insert_with(|| fv.clone());
                }
            }
            (k.clone(), serde_json::Value::Object(obj))
        })
        .collect()
}

type EdgePair = (String, String);

fn decompose_forward_and_back_edges(spec: &FlowSpec) -> (Vec<EdgePair>, Vec<EdgePair>) {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in &spec.edges {
        adj.entry(edge.from.as_str())
            .or_default()
            .push(edge.to.as_str());
    }
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut forward = Vec::new();
    let mut back = Vec::new();

    fn dfs<'a>(
        u: &'a str,
        adj: &HashMap<&'a str, Vec<&'a str>>,
        state: &mut HashMap<&'a str, u8>,
        forward: &mut Vec<(String, String)>,
        back: &mut Vec<(String, String)>,
    ) {
        state.insert(u, 1);
        if let Some(nbrs) = adj.get(u) {
            for &v in nbrs {
                match state.get(v).copied().unwrap_or(0) {
                    1 => back.push((u.to_string(), v.to_string())),
                    0 => {
                        forward.push((u.to_string(), v.to_string()));
                        dfs(v, adj, state, forward, back);
                    }
                    _ => forward.push((u.to_string(), v.to_string())),
                }
            }
        }
        state.insert(u, 2);
    }

    let mut roots: Vec<&str> = Vec::new();
    if let Some(entry) = spec.entry.as_deref() {
        roots.push(entry);
    }
    for n in &spec.nodes {
        if !spec.edges.iter().any(|e| e.to == n.name) && !roots.contains(&n.name.as_str()) {
            roots.push(n.name.as_str());
        }
    }
    for n in &spec.nodes {
        if !roots.contains(&n.name.as_str()) {
            roots.push(n.name.as_str());
        }
    }
    for root in roots {
        if state.get(root).copied().unwrap_or(0) == 0 {
            dfs(root, &adj, &mut state, &mut forward, &mut back);
        }
    }
    (forward, back)
}

fn cycle_body_between(
    start: &str,
    end: &str,
    forward_edges: &[(String, String)],
) -> HashSet<String> {
    let mut reachable_from_start = HashSet::new();
    let mut stack = vec![start.to_string()];
    while let Some(cur) = stack.pop() {
        if !reachable_from_start.insert(cur.clone()) {
            continue;
        }
        for (u, v) in forward_edges {
            if u == &cur {
                stack.push(v.clone());
            }
        }
    }
    let mut can_reach_end = HashSet::new();
    let mut rstack = vec![end.to_string()];
    while let Some(cur) = rstack.pop() {
        if !can_reach_end.insert(cur.clone()) {
            continue;
        }
        for (u, v) in forward_edges {
            if v == &cur {
                rstack.push(u.clone());
            }
        }
    }
    reachable_from_start
        .intersection(&can_reach_end)
        .cloned()
        .collect()
}

async fn next_or_cancel<T, Fut: Future<Output = T>>(
    fut: Fut,
    cancel: Option<&CancellationToken>,
) -> Result<T, PipelineError> {
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => Err(PipelineError::Cancelled),
            out = fut => Ok(out),
        },
        None => Ok(fut.await),
    }
}

/// 加载工作流断点 JSON 文件。
pub fn load_checkpoint_file(path: &Path) -> Result<FlowCheckpointState, PipelineError> {
    let raw = std::fs::read_to_string(path).map_err(|e| PipelineError::Config(e.to_string()))?;
    serde_json::from_str(&raw).map_err(|e| PipelineError::Config(e.to_string()))
}

/// 按 [`FlowSpec`] 执行或从 [`FlowCheckpointState`] 断点恢复工作流 DAG（使用默认选项）。
///
/// - `StepStarted` 在任何步骤 future 执行前写入并 `sync_all()` fsync 落盘；
/// - 基于 `RunJournal::recovery_plan` 自动跳过已完成节点，非幂等在途步骤默认 fail-closed。
pub async fn execute_flow_with_checkpoint<F, Fut>(
    state: &mut FlowCheckpointState,
    checkpoint_path: Option<&Path>,
    runner: F,
) -> Result<FlowRunReport, PipelineError>
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: Future<Output = FlowStepOutcome> + Send,
{
    execute_flow_with_options(state, checkpoint_path, &FlowRunOptions::default(), runner).await
}

/// 支持取消令牌、受控周期反馈边（SCC `LoopSpec`）与非幂等恢复策略的工作流执行入口。
pub async fn execute_flow_with_options<F, Fut>(
    state: &mut FlowCheckpointState,
    checkpoint_path: Option<&Path>,
    options: &FlowRunOptions,
    runner: F,
) -> Result<FlowRunReport, PipelineError>
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
    Fut: Future<Output = FlowStepOutcome> + Send,
{
    validate_flow(&state.spec).map_err(|e| PipelineError::Config(e.to_string()))?;

    let (forward_edges, back_edges) = decompose_forward_and_back_edges(&state.spec);
    // 修复原因/依据：收集参与任意反向反馈边周期的节点集合，避免节点内 Times/While 与外层周期叠加。
    let mut cycle_nodes: HashSet<String> = HashSet::new();
    for (from, to) in &back_edges {
        cycle_nodes.extend(cycle_body_between(to, from, &forward_edges));
    }
    let mut graph = DiGraph::new();
    for node in &state.spec.nodes {
        graph.add_node(&node.name)?;
    }
    for (from, to) in &forward_edges {
        graph.add_edge(from, to)?;
    }
    let topo = graph.topo_sort()?;
    let waves = levels_from_topo(&topo, &graph)?;

    let idempotent_steps: Vec<String> = state
        .spec
        .nodes
        .iter()
        .filter(|n| n.policy.cacheable)
        .map(|n| n.name.clone())
        .collect();
    let recovery = state.journal.recovery_plan(&topo, &idempotent_steps);
    let uncertain: Vec<String> = recovery
        .uncertain_steps()
        .into_iter()
        .map(str::to_string)
        .collect();
    if !uncertain.is_empty() && options.uncertain_policy == UncertainStepPolicy::Fail {
        return Err(PipelineError::UncertainSteps(uncertain));
    }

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
    let mut completed_skip_set: HashSet<String> = topo
        .iter()
        .filter(|n| {
            let act = recovery.actions.get(*n);
            (act == Some(&RecoveryAction::Skip) && state.outcomes.contains_key(*n))
                || (act == Some(&RecoveryAction::Uncertain)
                    && options.uncertain_policy == UncertainStepPolicy::Skip)
        })
        .cloned()
        .collect();

    let mut feedback_counts: HashMap<(String, String), u32> = HashMap::new();
    let mut cycle_reentry_targets: HashSet<String> = HashSet::new();
    let mut node_cycle_pass: HashMap<String, usize> = HashMap::new();

    'dag_pass: loop {
        for wave in &waves {
            if options
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(PipelineError::Cancelled);
            }
            let mut to_run = Vec::new();
            for node_name in wave {
                if aborted {
                    if !completed_skip_set.contains(node_name) && !skipped.contains(node_name) {
                        skipped.push(node_name.clone());
                    }
                    continue;
                }
                if completed_skip_set.contains(node_name) {
                    continue;
                }
                if is_skipped_by_won_parallel_race(
                    &state.spec.parallel,
                    &race_won_groups,
                    node_name,
                ) {
                    if !skipped.contains(node_name) {
                        skipped.push(node_name.clone());
                    }
                    continue;
                }
                let is_cycle_entry = cycle_reentry_targets.remove(node_name);
                // 判断入边条件：若存在前向入边，至少一条前向入边条件成立才执行，否则跳过该分支。
                let incoming: Vec<&crate::flow::FlowEdge> = state
                    .spec
                    .edges
                    .iter()
                    .filter(|e| {
                        e.to == *node_name
                            && !back_edges
                                .iter()
                                .any(|(bf, bt)| bf == &e.from && bt == &e.to)
                    })
                    .collect();
                if !is_cycle_entry && !incoming.is_empty() {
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
                        if !skipped.contains(node_name) {
                            skipped.push(node_name.clone());
                        }
                        continue;
                    }
                }
                skipped.retain(|s| s != node_name);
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
            // 先写后做：`StepStarted` 在任何步骤 future 执行前 fsync 落盘，确保崩溃窗口可观测。
            if let Some(path) = checkpoint_path {
                state.checkpoint = Checkpoint::from_journal(&state.journal, ts);
                save_checkpoint_file(path, state)?;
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
                    let in_cycle = cycle_nodes.contains(&name_owned);
                    let cycle_pass = node_cycle_pass.get(&name_owned).copied().unwrap_or(0);
                    let runner_ref = &runner;
                    futs.push(async move {
                        let out = execute_flow_node(
                            &name_owned,
                            node_ref,
                            snap,
                            in_cycle,
                            cycle_pass,
                            runner_ref,
                        )
                        .await;
                        (name_owned, out)
                    });
                }
                let mut finished_names = HashSet::new();
                loop {
                    let next_opt = match next_or_cancel(futs.next(), options.cancel.as_ref()).await
                    {
                        Ok(opt) => opt,
                        Err(err) => {
                            drop(futs);
                            if let Some(path) = checkpoint_path {
                                let _ = save_checkpoint_file(path, state);
                            }
                            return Err(err);
                        }
                    };
                    let Some((name, outcome)) = next_opt else {
                        break;
                    };
                    finished_names.insert(name.clone());
                    let won = outcome.success;
                    wave_results.push((name, outcome));
                    if won {
                        race_won_groups.insert(group_idx);
                        drop(futs);
                        let settle_ts = now_epoch_secs();
                        for remaining in &group_members {
                            if !finished_names.contains(remaining) {
                                // 修复原因/依据：竞速胜出后未完成分支在进入前已写 StepStarted，
                                // 必须落盘终态避免断点恢复时误判为崩溃中断步骤并重复执行。
                                state.journal.append(JournalRecord::StepFailed {
                                    step: remaining.clone(),
                                    at: settle_ts,
                                    error: "race_lost_cancelled".into(),
                                });
                                skipped.push(remaining.clone());
                            }
                        }
                        break;
                    }
                }
            }

            if !normal_nodes.is_empty() {
                let mut futs = FuturesUnordered::new();
                for name in &normal_nodes {
                    let node_ref = node_map.get(name).copied();
                    let snap = upstream_snapshot.clone();
                    let name_owned = name.clone();
                    let in_cycle = cycle_nodes.contains(&name_owned);
                    let cycle_pass = node_cycle_pass.get(&name_owned).copied().unwrap_or(0);
                    let runner_ref = &runner;
                    futs.push(async move {
                        let out = execute_flow_node(
                            &name_owned,
                            node_ref,
                            snap,
                            in_cycle,
                            cycle_pass,
                            runner_ref,
                        )
                        .await;
                        (name_owned, out)
                    });
                }
                loop {
                    let next_opt = match next_or_cancel(futs.next(), options.cancel.as_ref()).await
                    {
                        Ok(opt) => opt,
                        Err(err) => {
                            drop(futs);
                            if let Some(path) = checkpoint_path {
                                let _ = save_checkpoint_file(path, state);
                            }
                            return Err(err);
                        }
                    };
                    let Some(item) = next_opt else {
                        break;
                    };
                    wave_results.push(item);
                }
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
                            // 修复原因/依据：竞速组已有其他分支胜出时，先败分支不得再触发 Abort 中止整条流水线。
                            let in_won_race =
                                state.spec.parallel.iter().enumerate().any(|(idx, p)| {
                                    !p.require_all
                                        && race_won_groups.contains(&idx)
                                        && p.branches.iter().any(|b| b == &name)
                                });
                            if !has_failure_branch && !in_won_race {
                                wave_abort = true;
                            }
                        }
                        NodeErrorPolicy::Continue | NodeErrorPolicy::ErrorBranch => {
                            // `Continue` 与 `ErrorBranch` 不中止整条流水线：前者放行下游，
                            // 后者仅激活匹配的 `OnFailure` 分支。
                        }
                    }
                }
                completed_skip_set.insert(name.clone());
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

        let mut cycle_restarted = false;
        if !aborted && !back_edges.is_empty() {
            for (from, to) in &back_edges {
                let satisfied = state.spec.edges.iter().any(|edge| {
                    edge.from == *from
                        && edge.to == *to
                        && state
                            .outcomes
                            .get(from)
                            .is_some_and(|out| edge_condition_satisfied(&edge.condition, out))
                });
                if !satisfied {
                    continue;
                }
                let subset = cycle_body_between(to, from, &forward_edges);
                let max_iters = subset
                    .iter()
                    .filter_map(|n| {
                        node_map
                            .get(n)
                            .and_then(|node| node.loop_spec.as_ref())
                            .map(LoopSpec::max_iterations)
                    })
                    .max()
                    .unwrap_or(1);
                let count = feedback_counts
                    .entry((from.clone(), to.clone()))
                    .or_insert(0);
                if *count + 1 < max_iters {
                    *count += 1;
                    for member in &subset {
                        completed_skip_set.remove(member);
                        *node_cycle_pass.entry(member.clone()).or_insert(0) += 1;
                    }
                    // 修复原因/依据：反馈环重入时必须清除涉及环体的竞速胜出记录，
                    // 防止第 2 轮起整个竞速组被跳过并复用第 1 轮陈旧结果。
                    race_won_groups.retain(|idx| {
                        !state
                            .spec
                            .parallel
                            .get(*idx)
                            .is_some_and(|p| p.branches.iter().any(|b| subset.contains(b)))
                    });
                    cycle_reentry_targets.insert(to.clone());
                    cycle_restarted = true;
                    break;
                }
            }
        }
        if cycle_restarted {
            continue 'dag_pass;
        }
        break;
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
                ..Default::default()
            }))
            .add_node(FlowNode::new("soft_fail", "agent").with_policy(NodePolicy {
                max_retries: 0,
                timeout_secs: None,
                cacheable: false,
                on_error: NodeErrorPolicy::Continue,
                ..Default::default()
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
                ..Default::default()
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

    #[tokio::test]
    async fn controlled_cycle_uncertain_recovery_and_cancel_work() {
        use crate::flow::{FlowEdge, FlowNode};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        // 1. SCC 受控环路：draft -> review -> draft (OnFailure, LoopSpec::While{max:3}) -> publish (OnSuccess)
        let spec = FlowSpec::new()
            .add_node(FlowNode::new("draft", "agent"))
            .add_node(FlowNode::new("review", "agent").with_loop(LoopSpec::While { max: 3 }))
            .add_node(FlowNode::new("publish", "agent"))
            .add_edge(FlowEdge::new("draft", "review"))
            .add_edge(FlowEdge::new("review", "draft").when(EdgeCondition::OnFailure))
            .add_edge(FlowEdge::new("review", "publish").when(EdgeCondition::OnSuccess));
        let mut st = FlowCheckpointState {
            run_id: "cyc-1".into(),
            spec,
            ..Default::default()
        };
        let rev_calls = Arc::new(AtomicU32::new(0));
        let rep = execute_flow_with_checkpoint(&mut st, None, {
            let rev_calls = Arc::clone(&rev_calls);
            move |node, _up| {
                let rev_calls = Arc::clone(&rev_calls);
                async move {
                    match node.as_str() {
                        "review" => {
                            let c = rev_calls.fetch_add(1, Ordering::SeqCst);
                            FlowStepOutcome {
                                success: c >= 1,
                                output_text: format!("rev-{c}"),
                                ..Default::default()
                            }
                        }
                        _ => FlowStepOutcome {
                            success: true,
                            output_text: node,
                            ..Default::default()
                        },
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(rev_calls.load(Ordering::SeqCst), 2);
        assert!(rep.outcomes.get("publish").is_some_and(|o| o.success));
        assert!(rep.skipped.is_empty());

        // 2. Pre-exec StepStarted 崩溃门控：非幂等节点挂在 StepStarted 时默认 UncertainSteps，允许 Replay 后恢复
        let dir = tempfile::tempdir().unwrap();
        let cp = dir.path().join("crash.json");
        let crash_spec = FlowSpec::new()
            .add_node(FlowNode::new("risky", "shell"))
            .add_node(FlowNode::new("after", "echo"))
            .add_edge(FlowEdge::new("risky", "after"));
        let mut crash_state = FlowCheckpointState {
            run_id: "crash-1".into(),
            spec: crash_spec,
            ..Default::default()
        };
        crash_state.journal.append(JournalRecord::StepStarted {
            step: "risky".into(),
            at: 100,
        });
        save_checkpoint_file(&cp, &crash_state).unwrap();
        let mut loaded = load_checkpoint_file(&cp).unwrap();
        let err = execute_flow_with_checkpoint(&mut loaded, Some(&cp), |_, _| async move {
            FlowStepOutcome::default()
        })
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::UncertainSteps(ref v) if v == &vec!["risky".to_string()])
        );

        let opts_replay = FlowRunOptions {
            uncertain_policy: UncertainStepPolicy::Replay,
            ..Default::default()
        };
        let rep2 =
            execute_flow_with_options(&mut loaded, Some(&cp), &opts_replay, |n, _| async move {
                FlowStepOutcome {
                    success: true,
                    output_text: n,
                    ..Default::default()
                }
            })
            .await
            .unwrap();
        assert_eq!(rep2.status, "success");

        // 3. CancellationToken 立即取消在途步骤
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let slow_spec = FlowSpec::new().add_node(FlowNode::new("hang", "shell"));
        let mut slow_state = FlowCheckpointState {
            run_id: "cancel-1".into(),
            spec: slow_spec,
            ..Default::default()
        };
        let opts_cancel = FlowRunOptions {
            cancel: Some(cancel),
            ..Default::default()
        };
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            cancel_trigger.cancel();
        });
        let cancel_err =
            execute_flow_with_options(&mut slow_state, None, &opts_cancel, |_, _| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                FlowStepOutcome::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(cancel_err, PipelineError::Cancelled));
    }

    /// 反向反馈边周期内的节点带 `Times { count: 3 }` 时，总执行次数应为 3 而非 3×3=9。
    #[tokio::test]
    async fn cycle_times_does_not_multiply_iterations() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = Arc::new(AtomicU32::new(0));
        let spec = FlowSpec::new()
            .add_node(FlowNode::new("a", "echo"))
            .add_node(FlowNode::new("b", "echo").with_loop(LoopSpec::Times { count: 3 }))
            .add_edge(FlowEdge::new("a", "b"))
            .add_edge(FlowEdge::new("b", "a").when(EdgeCondition::OnFailure));
        let mut state = FlowCheckpointState {
            run_id: "cycle-times-1".into(),
            spec,
            ..Default::default()
        };
        let calls_ref = Arc::clone(&calls);
        let report = execute_flow_with_options(
            &mut state,
            None,
            &FlowRunOptions::default(),
            move |name, _| {
                let c = Arc::clone(&calls_ref);
                async move {
                    if name == "b" {
                        c.fetch_add(1, Ordering::SeqCst);
                        return FlowStepOutcome {
                            success: false,
                            output_text: "retry".into(),
                            ..Default::default()
                        };
                    }
                    FlowStepOutcome {
                        success: true,
                        output_text: "ok".into(),
                        ..Default::default()
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(report.status, "partial");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn deterministic_backoff_and_non_retryable_error_short_circuit() {
        let policy = NodePolicy {
            max_retries: 3,
            retry_initial_ms: Some(100),
            retry_max_ms: Some(500),
            non_retryable_errors: vec!["permission denied".into()],
            ..Default::default()
        };
        let d0 = deterministic_retry_backoff_ms("node_a", 0, &policy);
        let d0_again = deterministic_retry_backoff_ms("node_a", 0, &policy);
        assert_eq!(d0, d0_again, "同节点同 attempt 退避应确定性一致");
        assert!((80..=100).contains(&d0), "d0={d0}");
        let d_huge = deterministic_retry_backoff_ms("node_a", 50, &policy);
        assert!(d_huge <= 500, "指数退避必须封顶不得溢出: {d_huge}");

        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = Arc::new(AtomicU32::new(0));
        let calls_ref = Arc::clone(&calls);
        let out =
            execute_attempt_with_policy("node_a", &policy, serde_json::json!({}), &move |_, _| {
                let c = Arc::clone(&calls_ref);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    FlowStepOutcome {
                        success: false,
                        error: Some("fatal: Permission Denied on target".into()),
                        ..Default::default()
                    }
                }
            })
            .await;
        assert!(!out.success);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "不可重试错误必须立即中止不浪费重试"
        );
    }

    #[tokio::test]
    async fn race_losing_branch_does_not_abort_when_another_branch_wins() {
        let mut spec = FlowSpec::new()
            .add_node(FlowNode::new("fast_fail", "echo"))
            .add_node(FlowNode::new("winner", "echo"))
            .add_node(FlowNode::new("after", "echo"))
            .add_edge(FlowEdge::new("winner", "after").when(EdgeCondition::OnSuccess));
        spec.parallel = vec![crate::flow::ParallelSpec {
            branches: vec!["fast_fail".into(), "winner".into()],
            require_all: false,
        }];
        let mut state = FlowCheckpointState {
            run_id: "race-win-1".into(),
            spec,
            ..Default::default()
        };
        let report = execute_flow_with_options(
            &mut state,
            None,
            &FlowRunOptions::default(),
            |name, _| async move {
                match name.as_str() {
                    "fast_fail" => FlowStepOutcome {
                        success: false,
                        error: Some("lost".into()),
                        ..Default::default()
                    },
                    "winner" => {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        FlowStepOutcome {
                            success: true,
                            output_text: "ok".into(),
                            ..Default::default()
                        }
                    }
                    _ => FlowStepOutcome {
                        success: true,
                        output_text: "done".into(),
                        ..Default::default()
                    },
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            report.status, "partial",
            "竞速先败分支应记入失败而不触发 Abort（status=partial，非 failed）"
        );
        assert!(report.executed.contains(&"after".to_string()));
    }

    #[tokio::test]
    async fn foreach_inside_cycle_executes_n_times_not_n_squared() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let spec = FlowSpec::new()
            .add_node(FlowNode::new("a", "echo").with_loop(LoopSpec::ForEach {
                items: vec!["x1".into(), "x2".into(), "x3".into()],
            }))
            .add_node(FlowNode::new("b", "echo"))
            .add_edge(FlowEdge::new("a", "b").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("b", "a").when(EdgeCondition::OnSuccess));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::<serde_json::Value>::new()));
        let calls = Arc::new(AtomicU32::new(0));
        let seen_c = Arc::clone(&seen);
        let calls_c = Arc::clone(&calls);
        let mut state = FlowCheckpointState {
            run_id: "cyclic-foreach-1".into(),
            spec,
            ..Default::default()
        };
        let _ = execute_flow_with_options(
            &mut state,
            None,
            &FlowRunOptions::default(),
            move |name, input| {
                let s = Arc::clone(&seen_c);
                let c = Arc::clone(&calls_c);
                async move {
                    if name == "a" {
                        c.fetch_add(1, Ordering::SeqCst);
                        s.lock().push(input["_loop"]["item"].clone());
                    }
                    FlowStepOutcome {
                        success: true,
                        output_json: serde_json::json!({"ok": true}),
                        ..Default::default()
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "周期内 ForEach 应仅执行 N 次"
        );
        assert_eq!(
            *seen.lock(),
            vec![
                serde_json::json!("x1"),
                serde_json::json!("x2"),
                serde_json::json!("x3"),
            ]
        );
    }

    #[tokio::test]
    async fn race_won_groups_reset_on_cycle_restart() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let mut spec = FlowSpec::new()
            .add_node(FlowNode::new("r1", "echo").with_loop(LoopSpec::Times { count: 2 }))
            .add_node(FlowNode::new("r2", "echo"))
            .add_node(FlowNode::new("tail", "echo"))
            .add_edge(FlowEdge::new("r1", "tail").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("r2", "tail").when(EdgeCondition::OnSuccess))
            .add_edge(FlowEdge::new("tail", "r1").when(EdgeCondition::OnSuccess));
        spec.entry = Some("r1".into());
        spec.parallel = vec![crate::flow::ParallelSpec {
            branches: vec!["r1".into(), "r2".into()],
            require_all: false,
        }];
        let race_hits = Arc::new(AtomicU32::new(0));
        let rh = Arc::clone(&race_hits);
        let mut state = FlowCheckpointState {
            run_id: "cyclic-race-1".into(),
            spec,
            ..Default::default()
        };
        let _ = execute_flow_with_options(
            &mut state,
            None,
            &FlowRunOptions::default(),
            move |name, _| {
                let h = Arc::clone(&rh);
                async move {
                    if name == "r1" {
                        h.fetch_add(1, Ordering::SeqCst);
                    }
                    if name == "r2" {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    FlowStepOutcome {
                        success: true,
                        ..Default::default()
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            race_hits.load(Ordering::SeqCst),
            2,
            "第 2 轮反馈重入时竞速组必须重新执行"
        );
    }
}
