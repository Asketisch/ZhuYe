//! `zhuye-pipeline` — DAG 驱动的多阶段流水线运行时。
//!
//! v1.1.0 Phase 5 落地。4 阶段预设(planner → prd → executor → verifier),把 `zhuye-task::TeamNodeRunner`
//! 的 `SubAgentFactory::spawn` 能力串成可声明的 DAG。
//!
//! ## 设计动机
//!
//! 既有 `zhuye-discussion::DiscussionOrchestrator` 的状态机(顺序 / 并发 +
//! 共识)与 DAG 引擎语义不同:discussion 是 round-based 多 agent 对话,
//! pipeline 是任意拓扑的阶段执行。把 DAG 引擎放在独立 crate,避免
//! `zhuye-discussion` 变成 god-crate,同时让 Phase 4 的 coordinator
//! worker 模式能复用 `TeamNodeRunner` 模板(无需动 `zhuye-discussion`)。
//!
//! ## 模块组织
//!
//! - [`error`] — `PipelineError` 统一错误类型。
//! - [`graph`] — 极简 `DiGraph` 实现 + 拓扑排序 + 循环检测。
//! - [`runner`] — `NodeRunner` trait + `NodeContext` + `NodeOutcome` + `NodeStatus`。
//! - [`template`] — `{{input.X}}` / `{{nodes.X.outputs.Y}}` 字符串渲染。
//! - [`pipeline`] — `Pipeline` 结构 + `Pipeline::from_toml` + `Pipeline::run` + `PipelineReport`。
//! - [`nodes`] — `TeamNodeRunner`(把 TeamFile 喂给 SubAgentFactory)+ 4 阶段预设。
//!
//! ## 设计原则
//!
//! - **DAG 自实现,不引入 petgraph**:Phase 5 plan 评估时优先考虑 petgraph,
//!   但本 crate 仅需 `add_node` / `add_edge` / `topo_sort` / `cycle_detect` 四件套,
//!   自实现 ~120 行足够,且零外部依赖(`Cargo.lock` 不会多一个 crate)。
//! - **失败策略不提前停循环**:失败节点的下游在 `Abort` 与 `ContinueCollect`
//!   下都标 `skipped`,没有依赖的旁支照跑。差别只在总状态:
//!   `Abort` → `failed`,`ContinueCollect` → `partial`。
//! - **`TeamNodeRunner` 走 `SubAgentFactory::spawn` + drain**:与
//!   `zhuye-subagent` 的 `SpawnedChild::collect_result_with_usage` 同源,
//!   不重复实现 LLM 集成层。
//! - **模板渲染自实现**:模板语法极简(`{{var}}` 与 `{{var.field}}`),不引入
//!   `minijinja`(已存在但属 prompt 模块)或 `handlebars`,避免反射依赖。

pub mod dag;
pub mod error;
pub mod graph;
pub mod nodes;
pub mod pipeline;
pub mod runner;
pub mod team_preset;
pub mod template;

pub use team_preset::{
    TEAM_PIPELINE_TOML, TeamPipelineExt, run_team_pipeline, run_team_pipeline_with_team,
};

pub use dag::levels_from_topo;
/// F33:Durable execution(run 级 journal + 断点续跑 + checkpoint)。
pub mod durable;
/// F32:动态工作流控制流(条件边 / 循环 / 并行竞速 / 节点策略)。
pub mod flow;
/// DAG 工作流统一执行与 JSON Checkpoint 断点恢复。
pub mod flow_runner;
pub use durable::{Checkpoint, JournalRecord, RecoveryAction, RecoveryPlan, RunJournal};
pub use error::PipelineError;
pub use flow::{
    EdgeCondition, FlowEdge, FlowError, FlowNode, FlowSpec, LoopSpec, NodeErrorPolicy, NodePolicy,
    ParallelSpec, validate_flow, worst_case_iterations,
};
pub use flow_runner::{
    FlowCheckpointState, FlowRunReport, FlowStepOutcome, execute_flow_with_checkpoint,
    load_checkpoint_file, save_checkpoint_file,
};
pub use graph::DiGraph;
pub use nodes::{
    PRESET_EXECUTOR_NAME, PRESET_PLANNER_NAME, PRESET_PRD_NAME, PRESET_VERIFIER_NAME,
    TeamNodeRunner, executor_node,
    human_gate::{HumanGateParams, HumanGateRunner},
    join::JoinNodeRunner,
    loop_control::{LoopControlRunner, LoopParams},
    planner_node, prd_node, verifier_node,
};
pub use pipeline::{FailurePolicy, NodeReport, Pipeline, PipelineContext, PipelineReport};
pub use runner::{NodeContext, NodeOutcome, NodeRunner, NodeStatus};
