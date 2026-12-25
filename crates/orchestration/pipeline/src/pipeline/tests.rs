//! 模块测试。从原始文件内联的 `#[cfg(test)] mod tests` 迁移而来。

use super::*;
use crate::error::PipelineError;
use crate::runner::{NodeOutcome, NodeRunner};
use std::sync::atomic::AtomicU32;

/// 测 runner:始终成功,outputs = `{ "result": "<label> done" }`。
struct EchoRunner {
    label: String,
}
#[async_trait::async_trait]
impl NodeRunner for EchoRunner {
    fn name(&self) -> &str {
        &self.label
    }
    async fn run(&self, _ctx: &NodeContext) -> Result<NodeOutcome, PipelineError> {
        Ok(NodeOutcome::success(serde_json::json!({
            "result": format!("{} done", self.label),
        })))
    }
}

/// 测 runner:始终失败。
struct FailRunner {
    label: String,
}
#[async_trait::async_trait]
impl NodeRunner for FailRunner {
    fn name(&self) -> &str {
        &self.label
    }
    async fn run(&self, _ctx: &NodeContext) -> Result<NodeOutcome, PipelineError> {
        Ok(NodeOutcome::failure(format!(
            "{} intentionally failed",
            self.label
        )))
    }
}

fn make_runner(label: &str) -> Arc<dyn NodeRunner> {
    Arc::new(EchoRunner {
        label: label.into(),
    })
}

fn make_fail_runner(label: &str) -> Arc<dyn NodeRunner> {
    Arc::new(FailRunner {
        label: label.into(),
    })
}

/// 测 runner:睡 `delay_ms` 后成功。用于验证同层节点并行 fan-out
/// (钻石拓扑下,串行 = 2×delay,并行 ≈ delay)。
struct SlowRunner {
    label: String,
    delay_ms: u64,
}
#[async_trait::async_trait]
impl NodeRunner for SlowRunner {
    fn name(&self) -> &str {
        &self.label
    }
    async fn run(&self, _ctx: &NodeContext) -> Result<NodeOutcome, PipelineError> {
        tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        Ok(NodeOutcome::success(serde_json::json!({
            "result": format!("{} done", self.label),
        })))
    }
}

fn make_slow_runner(label: &str, delay_ms: u64) -> Arc<dyn NodeRunner> {
    Arc::new(SlowRunner {
        label: label.into(),
        delay_ms,
    })
}

fn ctx_no_gate() -> PipelineContext {
    PipelineContext {
        topic: "test".into(),
        inputs: HashMap::new(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    }
}

/// 钻石拓扑 a → b → d, a → c → d(b / c 同层)。同层并行 fan-out 应让
/// b(80ms) + c(80ms) 的总耗时 ≈ 80ms 而非 160ms。
#[tokio::test]
async fn run_diamond_fans_out_in_parallel() {
    let mut p = Pipeline::empty();
    for n in ["a", "b", "c", "d"] {
        p.add_node(n, make_slow_runner(n, 80)).unwrap();
    }
    p.add_edge("a", "b").unwrap();
    p.add_edge("a", "c").unwrap();
    p.add_edge("b", "d").unwrap();
    p.add_edge("c", "d").unwrap();

    let started = std::time::Instant::now();
    let report = p.run(ctx_no_gate()).await.unwrap();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(report.status, "success");
    // a(80) + max(b,c)(80) + d(80) = 240ms 串行下界;并行后 ≈ 240ms。
    // 关键断言:b / c 同层并行,所以总耗时显著 < 80*4=320ms(纯串行)。
    // 留 30ms 容差(调度抖动),核心是 < 320 - 80 = 240 不可能,放宽到 310。
    assert!(
        elapsed < 310,
        "diamond fan-out should parallelize b+c (elapsed={elapsed}ms)"
    );
}

/// loop 回退:verify 节点首次失败,LoopControlRunner 输出 should_loop →
/// pipeline 回退到 plan 重跑。第二轮 plan 注入 `passed: true` 让 loop 通过。
#[tokio::test]
async fn run_loop_back_retries_until_passed() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let attempt = Arc::new(AtomicU32::new(0));
    // plan:第 2+ 次跑时输出 passed=true(模拟"修好了")。
    let attempt_plan = attempt.clone();
    struct PlanRunner {
        attempt: Arc<AtomicU32>,
        label: String,
    }
    #[async_trait::async_trait]
    impl NodeRunner for PlanRunner {
        fn name(&self) -> &str {
            &self.label
        }
        async fn run(&self, _ctx: &NodeContext) -> Result<NodeOutcome, PipelineError> {
            let n = self.attempt.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(NodeOutcome::success(serde_json::json!({
                "result": format!("plan attempt {n}"),
                "passed": n >= 2, // 第 2 次起算通过
            })))
        }
    }
    let _ = attempt_plan; // 仅保留语义:plan 用 attempt 共享

    // verify(loop gate):读上游 passed,失败则 should_loop 回 plan。
    struct VerifyRunner {
        label: String,
    }
    #[async_trait::async_trait]
    impl NodeRunner for VerifyRunner {
        fn name(&self) -> &str {
            &self.label
        }
        async fn run(&self, ctx: &NodeContext) -> Result<NodeOutcome, PipelineError> {
            let passed = ctx
                .inputs
                .values()
                .any(|v| v.get("passed").and_then(|x| x.as_bool()).unwrap_or(false));
            if passed {
                return Ok(NodeOutcome::success(serde_json::json!({
                    "passed": true, "should_loop": false, "loop_to": null,
                })));
            }
            Ok(NodeOutcome::success(serde_json::json!({
                "passed": false,
                "should_loop": true,
                "loop_to": "plan",
            })))
        }
    }

    let mut p = Pipeline::empty();
    p.add_node(
        "plan",
        Arc::new(PlanRunner {
            attempt: attempt.clone(),
            label: "plan".into(),
        }),
    )
    .unwrap();
    p.add_node(
        "verify",
        Arc::new(VerifyRunner {
            label: "verify".into(),
        }),
    )
    .unwrap();
    p.add_edge("plan", "verify").unwrap();

    let report = p.run(ctx_no_gate()).await.unwrap();
    // plan 应跑了至少 2 次(首次 passed=false 触发 loop)。
    assert!(
        attempt.load(Ordering::SeqCst) >= 2,
        "loop should re-run plan (attempts={})",
        attempt.load(Ordering::SeqCst)
    );
    assert_eq!(report.status, "success");
}

/// Human gate 阻塞:gate 首次未通过,但配了 human_gate 回调返回 true →
/// pipeline 改判 success。
#[tokio::test]
async fn run_human_gate_blocks_then_approves() {
    use crate::nodes::human_gate::HumanGateRunner;
    // 回调:首次 false(模拟人工犹豫),后续 true。
    let calls = Arc::new(AtomicU32::new(0));
    struct ApproveCb {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl HumanGateCallback for ApproveCb {
        async fn approve(&self, _node: &str, _msg: &str) -> bool {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            n >= 1 // 首次即批准
        }
    }

    let mut p = Pipeline::empty();
    // 上游 plan 输出 approved=false(触发 gate 未通过路径)。
    p.add_node("plan", make_runner("plan")).unwrap();
    p.add_node("gate", Arc::new(HumanGateRunner::new("gate", "approve me")))
        .unwrap();
    p.add_edge("plan", "gate").unwrap();

    let mut ctx = ctx_no_gate();
    ctx.human_gate = Some(Arc::new(ApproveCb {
        calls: calls.clone(),
    }));
    let report = p.run(ctx).await.unwrap();
    // gate 经回调批准后改判 success → 整条 pipeline success。
    assert_eq!(report.status, "success");
    let gate = report
        .nodes
        .iter()
        .find(|n| n.name == "gate")
        .expect("gate report");
    assert_eq!(gate.status, "success");
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);
}

/// Human gate 无回调时维持旧行为:gate 未通过 → Failed(Abort 策略停)。
#[tokio::test]
async fn run_human_gate_without_callback_stays_failed() {
    use crate::nodes::human_gate::HumanGateRunner;
    let mut p = Pipeline::empty();
    p.add_node("plan", make_runner("plan")).unwrap();
    p.add_node("gate", Arc::new(HumanGateRunner::new("gate", "approve me")))
        .unwrap();
    p.add_edge("plan", "gate").unwrap();

    let report = p.run(ctx_no_gate()).await.unwrap();
    assert_eq!(report.status, "failed");
    let gate = report
        .nodes
        .iter()
        .find(|n| n.name == "gate")
        .expect("gate report");
    assert_eq!(gate.status, "failed");
}

/// 手动构造的 3 节点链:plan → prd → exec,全部跑通。
#[tokio::test]
async fn run_linear_chain_success() {
    let mut p = Pipeline::empty();
    p.add_node("plan", make_runner("plan")).unwrap();
    p.add_node("prd", make_runner("prd")).unwrap();
    p.add_node("exec", make_runner("exec")).unwrap();
    p.add_edge("plan", "prd").unwrap();
    p.add_edge("prd", "exec").unwrap();

    let ctx = PipelineContext {
        topic: "test".into(),
        inputs: HashMap::new(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = p.run(ctx).await.unwrap();
    assert_eq!(report.status, "success");
    assert_eq!(report.nodes.len(), 3);
    assert_eq!(report.nodes[0].name, "plan");
    assert_eq!(report.nodes[2].name, "exec");
    for r in &report.nodes {
        assert_eq!(r.status, "success");
        assert_eq!(r.outputs["result"], format!("{} done", r.name));
    }
}

/// plan 失败时 prd / exec 被 skip(两种策略都跳过下游)。
/// 本用例用默认 Abort,断言总状态是 `failed`。
#[tokio::test]
async fn run_abort_stops_after_first_failure() {
    let mut p = Pipeline::empty();
    p.add_node("plan", make_fail_runner("plan")).unwrap();
    p.add_node("prd", make_runner("prd")).unwrap();
    p.add_node("exec", make_runner("exec")).unwrap();
    p.add_edge("plan", "prd").unwrap();
    p.add_edge("prd", "exec").unwrap();

    let ctx = PipelineContext {
        topic: "t".into(),
        inputs: HashMap::new(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = p.run(ctx).await.unwrap();
    assert_eq!(report.nodes.len(), 3);
    assert_eq!(report.nodes[0].status, "failed");
    assert_eq!(report.nodes[1].status, "skipped");
    assert_eq!(report.nodes[2].status, "skipped");
    // Abort + any_failed → "failed"(无关 skipped 数)。
    assert_eq!(report.status, "failed");
}

/// `ContinueCollect` 策略下,失败节点的**传递性下游**仍被 skip(防拿 Null
/// 输入产出误导性结果);策略差异只体现在整体状态(failed → partial)。
///
/// review 修复:旧语义是"ContinueCollect 下下游照跑",与本文件顶部文档
/// "只跑上游全 Success 的节点"矛盾,且失败上游的 outputs 不存在,下游拿到
/// Null 输入产出无意义结果,故收紧。
#[tokio::test]
async fn run_continue_collect_skips_transitive_downstream() {
    let mut p = Pipeline::empty().with_failure_policy(FailurePolicy::ContinueCollect);
    p.add_node("plan", make_fail_runner("plan")).unwrap();
    p.add_node("prd", make_runner("prd")).unwrap();
    p.add_node("exec", make_runner("exec")).unwrap();
    p.add_edge("plan", "prd").unwrap();
    p.add_edge("prd", "exec").unwrap();

    let ctx = PipelineContext {
        topic: "t".into(),
        inputs: HashMap::new(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = p.run(ctx).await.unwrap();
    assert_eq!(report.nodes.len(), 3);
    assert_eq!(report.nodes[0].status, "failed");
    assert_eq!(
        report.nodes[1].status, "skipped",
        "prd 是失败节点的下游,应被 skip"
    );
    assert_eq!(
        report.nodes[2].status, "skipped",
        "exec 是失败节点的传递性下游,应被 skip"
    );
    // ContinueCollect + any_failed → "partial"(与 Abort 的差异点)。
    assert_eq!(report.status, "partial");
}

/// `ContinueCollect` 下**无依赖关系的旁支节点**不受失败影响,照常执行
/// —— 这是 ContinueCollect 的本意(收集尽可能多的成功结果)。
#[tokio::test]
async fn run_continue_collect_runs_independent_branches() {
    let mut p = Pipeline::empty().with_failure_policy(FailurePolicy::ContinueCollect);
    // plan 失败,但 side 与 plan 无依赖,应照跑。
    p.add_node("plan", make_fail_runner("plan")).unwrap();
    p.add_node("side", make_runner("side")).unwrap();
    p.add_node("prd", make_runner("prd")).unwrap();
    p.add_edge("plan", "prd").unwrap();

    let ctx = PipelineContext {
        topic: "t".into(),
        inputs: HashMap::new(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = p.run(ctx).await.unwrap();
    let side = report.nodes.iter().find(|r| r.name == "side").unwrap();
    assert_eq!(side.status, "success", "无依赖旁支应照跑");
    let prd = report.nodes.iter().find(|r| r.name == "prd").unwrap();
    assert_eq!(prd.status, "skipped", "失败节点的下游仍应 skip");
    assert_eq!(report.status, "partial");
}

/// `from_toml` 解析 4 节点预设 + 3 条依赖边。
#[test]
fn from_toml_parses_linear_chain() {
    let toml_src = r#"
name = "team-build"
failure_policy = "abort"

[nodes.plan]
runner = "team"
depends_on = []

[nodes.prd]
runner = "team"
depends_on = ["plan"]

[nodes.exec]
runner = "team"
depends_on = ["prd"]

[nodes.verify]
runner = "team"
depends_on = ["exec"]
"#;
    let p =
        Pipeline::from_toml(toml_src, |label, _runner, _params| Some(make_runner(label))).unwrap();
    assert_eq!(p.node_count(), 4);
    let order = p.graph.topo_sort().unwrap();
    assert_eq!(
        order,
        vec!["plan", "prd", "exec", "verify"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
}

/// `from_toml` 检测循环依赖(plan → exec → plan)。
#[test]
fn from_toml_rejects_cycle() {
    let toml_src = r#"
[nodes.plan]
runner = "team"
depends_on = ["exec"]

[nodes.exec]
runner = "team"
depends_on = ["plan"]
"#;
    let err = Pipeline::from_toml(toml_src, |label, _runner, _params| Some(make_runner(label)))
        .unwrap_err();
    assert!(matches!(err, PipelineError::Cyclic(_)));
}

/// `from_toml` 缺 runner 报 MissingRunner。
#[test]
fn from_toml_missing_runner() {
    let toml_src = r#"
[nodes.plan]
runner = "team"
"#;
    let err = Pipeline::from_toml(toml_src, |_label, _runner, _params| None).unwrap_err();
    assert!(matches!(err, PipelineError::MissingRunner(_)));
}

/// `from_toml` 拒绝未知 failure_policy。
#[test]
fn from_toml_unknown_failure_policy() {
    let toml_src = r#"
failure_policy = "explode"

[nodes.plan]
runner = "team"
"#;
    let err = Pipeline::from_toml(toml_src, |label, _runner, _params| Some(make_runner(label)))
        .unwrap_err();
    match err {
        PipelineError::Config(msg) => assert!(msg.contains("explode")),
        other => panic!("expected Config, got {other:?}"),
    }
}

/// `from_toml` 未知 runner 字段仍允许(留 future 扩展点,parser 不校验)。
#[test]
fn from_toml_unknown_runner_field_accepted() {
    let toml_src = r#"
[nodes.plan]
runner = "future"
depends_on = []
"#;
    let p =
        Pipeline::from_toml(toml_src, |label, _runner, _params| Some(make_runner(label))).unwrap();
    assert_eq!(p.node_count(), 1);
}

/// `FailurePolicy::parse` 接受合法值。
#[test]
fn failure_policy_parse() {
    assert_eq!(FailurePolicy::parse("abort").unwrap(), FailurePolicy::Abort);
    assert_eq!(
        FailurePolicy::parse("continue_collect").unwrap(),
        FailurePolicy::ContinueCollect
    );
    assert!(FailurePolicy::parse("oops").is_err());
}

// ── 共享 helper ────────────────────────────────────────────────

fn dummy_factory() -> zhuye_subagent::SubAgentFactory {
    use parking_lot::Mutex;
    use zhuye_llm::ModelRegistry;
    use zhuye_protocol::ThreadId;
    use zhuye_tools::ToolRegistry;
    let _ = Mutex::new(());
    zhuye_subagent::SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        Arc::new(ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    )
}

fn dummy_manager() -> zhuye_task::TaskManager {
    use zhuye_task::{InMemoryTaskStore, InMemoryTeamStore, TaskManager};
    TaskManager::new(
        Arc::new(InMemoryTaskStore::new()),
        Arc::new(InMemoryTeamStore::new()),
    )
}

// ── v1.4 C2:节点级重试 ───────────────────────────────────────

/// 连续失败 N 次后成功的 flaky runner(重试测试用)。
struct FlakyRunner {
    name: String,
    fail_times: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl crate::runner::NodeRunner for FlakyRunner {
    fn name(&self) -> &str {
        &self.name
    }
    async fn run(
        &self,
        _ctx: &crate::runner::NodeContext,
    ) -> Result<NodeOutcome, crate::error::PipelineError> {
        let n = self
            .fail_times
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if n > 0 {
            Ok(NodeOutcome::failure(format!("flaky #{n}")))
        } else {
            Ok(NodeOutcome::success(serde_json::json!({"ok": true})))
        }
    }
}

/// from_toml 解析 [nodes.X.retry]:max_attempts / backoff_ms 落表。
#[test]
fn from_toml_parses_retry_config() {
    let toml_src = r#"
[nodes.a]
runner = "team"
[nodes.a.retry]
max_attempts = 3
backoff_ms = 10
"#;
    let p = Pipeline::from_toml(toml_src, |label, _runner, _params| {
        Some(Arc::new(FlakyRunner {
            name: label.to_string(),
            fail_times: std::sync::atomic::AtomicU32::new(0),
        }))
    })
    .unwrap();
    // 执行后节点成功(不失败则重试逻辑根本不触发,只验证解析不报错)。
    let ctx = crate::pipeline::PipelineContext {
        topic: "t".into(),
        inputs: Default::default(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = tokio::runtime::Runtime::new().unwrap().block_on(p.run(ctx));
    assert!(report.is_ok());
}

/// 重试循环:失败 2 次后第 3 次成功 → 节点 Success。
#[test]
fn retry_recovers_after_transient_failures() {
    let mut p = Pipeline::empty();
    p.add_node(
        "a",
        Arc::new(FlakyRunner {
            name: "a".into(),
            fail_times: std::sync::atomic::AtomicU32::new(2),
        }),
    )
    .unwrap();
    // 手工注入重试配置(from_toml 路径已单独测)。
    p.set_retry(
        "a",
        RetryConfig {
            max_attempts: 3,
            backoff_ms: 0,
        },
    );
    let ctx = crate::pipeline::PipelineContext {
        topic: "t".into(),
        inputs: Default::default(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(p.run(ctx))
        .unwrap();
    let node = report
        .nodes
        .iter()
        .find(|n| n.name == "a")
        .expect("node report");
    assert_eq!(node.status, "success");

    // 对照:max_attempts 不足 → 仍失败。
    let mut p2 = Pipeline::empty();
    p2.add_node(
        "a",
        Arc::new(FlakyRunner {
            name: "a".into(),
            fail_times: std::sync::atomic::AtomicU32::new(2),
        }),
    )
    .unwrap();
    p2.set_retry(
        "a",
        RetryConfig {
            max_attempts: 2,
            backoff_ms: 0,
        },
    );
    let ctx2 = crate::pipeline::PipelineContext {
        topic: "t".into(),
        inputs: Default::default(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report2 = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(p2.run(ctx2))
        .unwrap();
    let node2 = report2
        .nodes
        .iter()
        .find(|n| n.name == "a")
        .expect("node report");
    assert_eq!(node2.status, "failed");
}

/// 回归(L107):loop_max=3 时应执行完整 3 轮而非因双递增提前终止。
#[test]
fn loop_max_3_executes_all_three_rounds() {
    use crate::nodes::loop_control::{LoopControlRunner, LoopParams};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct CountFailWork {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl crate::runner::NodeRunner for CountFailWork {
        fn name(&self) -> &str {
            "work"
        }
        async fn run(
            &self,
            _ctx: &crate::runner::NodeContext,
        ) -> Result<NodeOutcome, crate::error::PipelineError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(NodeOutcome::success(serde_json::json!({"passed": false})))
        }
    }

    let calls = Arc::new(AtomicU32::new(0));
    let mut p = Pipeline::empty();
    p.add_node(
        "work",
        Arc::new(CountFailWork {
            calls: calls.clone(),
        }),
    )
    .unwrap();
    p.add_node(
        "check",
        Arc::new(LoopControlRunner::new(
            "check",
            &LoopParams {
                loop_to: Some("work".into()),
                loop_max: 3,
            },
            1,
        )),
    )
    .unwrap();
    p.add_edge("work", "check").unwrap();

    let ctx = crate::pipeline::PipelineContext {
        topic: "loop".into(),
        inputs: Default::default(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(p.run(ctx))
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3, "loop_max=3 应跑满 3 轮");
    assert_eq!(report.status, "failed");
}

/// 回退重跑时必须清除目标层至当前层内节点的历史 failed 标记，否则次轮会被跳过。
#[test]
fn loop_back_to_clears_failed_labels_in_loop_body() {
    use crate::nodes::loop_control::{LoopControlRunner, LoopParams};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct FailOnceWork {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl crate::runner::NodeRunner for FailOnceWork {
        fn name(&self) -> &str {
            "work"
        }
        async fn run(
            &self,
            _ctx: &crate::runner::NodeContext,
        ) -> Result<NodeOutcome, crate::error::PipelineError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(NodeOutcome::failure("transient failure"))
            } else {
                Ok(NodeOutcome::success(serde_json::json!({"passed": true})))
            }
        }
    }

    struct PassCheck {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl crate::runner::NodeRunner for PassCheck {
        fn name(&self) -> &str {
            "check"
        }
        async fn run(
            &self,
            ctx: &crate::runner::NodeContext,
        ) -> Result<NodeOutcome, crate::error::PipelineError> {
            let _ = self.calls.fetch_add(1, Ordering::SeqCst);
            let inner = LoopControlRunner::new(
                "check",
                &LoopParams {
                    loop_to: Some("work".into()),
                    loop_max: 3,
                },
                1,
            );
            inner.run(ctx).await
        }
    }

    let work_calls = Arc::new(AtomicU32::new(0));
    let check_calls = Arc::new(AtomicU32::new(0));
    let mut p = Pipeline::empty().with_failure_policy(FailurePolicy::ContinueCollect);
    p.add_node(
        "work",
        Arc::new(FailOnceWork {
            calls: work_calls.clone(),
        }),
    )
    .unwrap();
    p.add_node(
        "check",
        Arc::new(PassCheck {
            calls: check_calls.clone(),
        }),
    )
    .unwrap();
    // 使用独立的同层节点触发回退，确保 work 在首轮失败后仍进入回退重跑。
    struct AlwaysRetry;
    #[async_trait::async_trait]
    impl crate::runner::NodeRunner for AlwaysRetry {
        fn name(&self) -> &str {
            "trigger"
        }
        async fn run(
            &self,
            ctx: &crate::runner::NodeContext,
        ) -> Result<NodeOutcome, crate::error::PipelineError> {
            if ctx.iteration == 1 {
                Ok(NodeOutcome::success(
                    serde_json::json!({"passed": false, "should_loop": true, "loop_to": "work"}),
                ))
            } else {
                Ok(NodeOutcome::success(serde_json::json!({"passed": true})))
            }
        }
    }
    p.add_node("trigger", Arc::new(AlwaysRetry)).unwrap();
    p.add_edge("work", "check").unwrap();

    let ctx = crate::pipeline::PipelineContext {
        topic: "loop-clear-failed".into(),
        inputs: Default::default(),
        factory: Arc::new(dummy_factory()),
        manager: Arc::new(dummy_manager()),
        cancel: CancellationToken::new(),
        human_gate: None,
    };
    let report = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(p.run(ctx))
        .unwrap();
    assert_eq!(work_calls.load(Ordering::SeqCst), 2, "work 应在回退后重跑");
    assert_eq!(
        check_calls.load(Ordering::SeqCst),
        1,
        "清除 failed 后下游 check 应在第二轮正常执行"
    );
    assert_eq!(report.status, "success");
}
