//! `workflow-dag` 进程内 `RuntimePlugin` —— 条件分支与并行波次工作流 DAG 编排器。
//!
//! 基于 `zhuye_pipeline::flow_runner` 的层级并发拓扑执行与先写后做 Checkpoint 恢复机制：
//! 1. `workflow_run_dag`：执行带条件边（Always / OnSuccess / OnFailure / WhenContains /
//!    WhenGreaterThan）的节点图，工具型节点经 [`zhuye_tools::NestedToolExecutor`] 走完整
//!    权限/审批/OS沙箱链路；
//! 2. `workflow_resume_dag`：按 `run_id` 加载 `<workspace>/.zhuye/workflows/<run_id>.json`
//!    断点文件并自动跳过已完成波次继续执行新增或未完成分支。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zhuye_hooks::HookEngine;
use zhuye_pipeline::flow::{FlowEdge, FlowNode, FlowSpec, LoopSpec, NodePolicy};
use zhuye_pipeline::flow_runner::{
    FlowCheckpointState, FlowRunOptions, FlowStepOutcome, UncertainStepPolicy,
    execute_flow_with_options, outcomes_to_template_map,
};
use zhuye_pipeline::template::{render as render_tpl, render_json as render_json_tpl};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin,
};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{
    NestedToolExecutor, Tool, ToolCallRequest, ToolContext, ToolExecutionQueue, ToolRegistry,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DagNodeAction {
    Tool {
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    Echo {
        #[serde(default)]
        output_text: String,
        #[serde(default)]
        output_json: serde_json::Value,
        #[serde(default = "default_true")]
        success: bool,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DagNodeDef {
    name: String,
    #[serde(default = "default_node_kind")]
    kind: String,
    #[serde(default)]
    policy: NodePolicy,
    #[serde(default)]
    loop_spec: Option<LoopSpec>,
    action: DagNodeAction,
}

fn default_node_kind() -> String {
    "tool".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDagRun {
    state: FlowCheckpointState,
    actions: HashMap<String, DagNodeAction>,
    #[serde(default)]
    inputs: HashMap<String, String>,
}

fn validate_run_id(run_id: &str) -> Result<&str, ToolError> {
    let trimmed = run_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ToolError::InvalidArgs {
            message: format!("非法 workflow run_id `{run_id}`：仅允许字母数字、'-' 与 '_'"),
        });
    }
    Ok(trimmed)
}

fn workflow_paths(workspace: &Path, run_id: &str) -> (PathBuf, PathBuf) {
    let dir = workspace.join(".zhuye").join("workflows");
    let cp_path = dir.join(format!("{run_id}.checkpoint.json"));
    let bundle_path = dir.join(format!("{run_id}.json"));
    (cp_path, bundle_path)
}

async fn run_dag_with_actions(
    state: &mut FlowCheckpointState,
    actions: &HashMap<String, DagNodeAction>,
    inputs: &HashMap<String, String>,
    cp_path: &Path,
    executor: Arc<dyn NestedToolExecutor>,
    caller_ctx: Arc<ToolContext>,
    confirm_uncertain: bool,
) -> Result<zhuye_pipeline::FlowRunReport, ToolError> {
    let call_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let topic = state.run_id.clone();
    let opts = FlowRunOptions {
        cancel: Some(caller_ctx.cancel.clone()),
        inputs: inputs.clone(),
        topic: topic.clone(),
        uncertain_policy: if confirm_uncertain {
            UncertainStepPolicy::Replay
        } else {
            UncertainStepPolicy::Fail
        },
    };
    let inputs_arc = Arc::new(inputs.clone());
    execute_flow_with_options(state, Some(cp_path), &opts, move |node_name, upstream| {
        let action = actions.get(&node_name).cloned();
        let ex = Arc::clone(&executor);
        let sc = Arc::clone(&caller_ctx);
        let inputs_ref = Arc::clone(&inputs_arc);
        let topic_ref = topic.clone();
        let seq = call_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        async move {
            let outcomes_map: HashMap<String, FlowStepOutcome> =
                serde_json::from_value(upstream).unwrap_or_default();
            let tpl_map = outcomes_to_template_map(&outcomes_map);
            match action {
                Some(DagNodeAction::Tool { tool, args }) => {
                    let rendered_args =
                        match render_json_tpl(&args, &topic_ref, &inputs_ref, &tpl_map) {
                            Ok(v) => v,
                            Err(e) => {
                                return FlowStepOutcome {
                                    success: false,
                                    output_text: String::new(),
                                    output_json: serde_json::json!({}),
                                    error: Some(format!("模板渲染失败: {e}")),
                                };
                            }
                        };
                    let call = ToolCallRequest {
                        id: format!("{}-dag-{seq}", sc.call_id),
                        name: tool,
                        args: rendered_args,
                    };
                    let res = ex.execute_nested(call, &sc).await;
                    let text = res
                        .content
                        .iter()
                        .filter_map(|c| match c {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    FlowStepOutcome {
                        success: !res.is_error,
                        output_text: text,
                        output_json: res.metadata,
                        error: res.is_error.then(|| "tool step failed".into()),
                    }
                }
                Some(DagNodeAction::Echo {
                    output_text,
                    output_json,
                    success,
                }) => {
                    let rendered_text =
                        match render_tpl(&output_text, &topic_ref, &inputs_ref, &tpl_map) {
                            Ok(t) => t,
                            Err(e) => {
                                return FlowStepOutcome {
                                    success: false,
                                    output_text: String::new(),
                                    output_json: serde_json::json!({}),
                                    error: Some(format!("模板渲染失败: {e}")),
                                };
                            }
                        };
                    let rendered_json =
                        match render_json_tpl(&output_json, &topic_ref, &inputs_ref, &tpl_map) {
                            Ok(j) => j,
                            Err(e) => {
                                return FlowStepOutcome {
                                    success: false,
                                    output_text: rendered_text,
                                    output_json: serde_json::json!({}),
                                    error: Some(format!("模板渲染失败: {e}")),
                                };
                            }
                        };
                    FlowStepOutcome {
                        success,
                        output_text: rendered_text,
                        output_json: rendered_json,
                        error: (!success).then(|| "echo step marked failed".into()),
                    }
                }
                None => FlowStepOutcome {
                    success: false,
                    output_text: String::new(),
                    output_json: serde_json::json!({}),
                    error: Some(format!("缺少节点 `{node_name}` 动作定义")),
                },
            }
        }
    })
    .await
    .map_err(|e| ToolError::Execution(e.to_string()))
}

struct WorkflowRunDagTool {
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    fallback_tools: Arc<ToolRegistry>,
    fallback_hooks: Arc<HookEngine>,
}

#[async_trait]
impl Tool for WorkflowRunDagTool {
    fn name(&self) -> &str {
        "workflow_run_dag"
    }

    fn description(&self) -> &str {
        "声明并运行支持并行波次与条件边分支的工作流 DAG，并落盘 JSON 断点文件以便断点续跑。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "run_id": { "type": "string" },
                "nodes": {
                    "type": "array",
                    "items": { "type": "object" }
                },
                "edges": {
                    "type": "array",
                    "items": { "type": "object" }
                },
                "inputs": {
                    "type": "object",
                    "additionalProperties": { "type": "string" }
                }
            },
            "required": ["run_id", "nodes"],
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let run_id = validate_run_id(
            args.get("run_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "缺少 run_id".into(),
                })?,
        )?
        .to_string();
        let node_defs: Vec<DagNodeDef> =
            serde_json::from_value(args.get("nodes").cloned().ok_or_else(|| {
                ToolError::InvalidArgs {
                    message: "缺少 nodes 数组".into(),
                }
            })?)
            .map_err(|e| ToolError::InvalidArgs {
                message: format!("nodes 解析失败: {e}"),
            })?;
        let edges: Vec<FlowEdge> = args
            .get("edges")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| ToolError::InvalidArgs {
                message: format!("edges 解析失败: {e}"),
            })?
            .unwrap_or_default();

        let inputs: HashMap<String, String> = args
            .get("inputs")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| ToolError::InvalidArgs {
                message: format!("inputs 解析失败: {e}"),
            })?
            .unwrap_or_default();

        let mut spec = FlowSpec::new();
        let mut actions = HashMap::new();
        for nd in node_defs {
            let mut node = FlowNode::new(&nd.name, &nd.kind);
            node.policy = nd.policy;
            node.loop_spec = nd.loop_spec;
            spec = spec.add_node(node);
            actions.insert(nd.name, nd.action);
        }
        for edge in edges {
            spec = spec.add_edge(edge);
        }

        let ws = ctx.workspace_path();
        let (cp_path, bundle_path) = workflow_paths(&ws, &run_id);
        let mut state = FlowCheckpointState {
            run_id,
            spec,
            ..Default::default()
        };
        let executor = self.nested_executor.clone().unwrap_or_else(|| {
            Arc::new(ToolExecutionQueue::with_defaults(
                Arc::clone(&self.fallback_tools),
                Arc::clone(&self.fallback_hooks),
                ctx.clone(),
            ))
        });

        let report = run_dag_with_actions(
            &mut state,
            &actions,
            &inputs,
            &cp_path,
            executor,
            Arc::new(ctx),
            false,
        )
        .await?;
        if let Some(parent) = bundle_path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            tracing::warn!(path = %parent.display(), error = %err, "workflow_dag 创建持久化目录失败");
        }
        let persisted = PersistedDagRun {
            state,
            actions,
            inputs,
        };
        match serde_json::to_vec_pretty(&persisted) {
            Ok(bytes) => {
                if let Err(err) = std::fs::write(&bundle_path, bytes) {
                    tracing::warn!(path = %bundle_path.display(), error = %err, "workflow_dag 写入持久化快照失败");
                }
            }
            Err(err) => {
                tracing::warn!(path = %bundle_path.display(), error = %err, "workflow_dag 序列化持久化快照失败");
            }
        }

        let meta = serde_json::to_value(&report).unwrap_or_default();
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: report.status == "failed",
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

struct WorkflowResumeDagTool {
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    fallback_tools: Arc<ToolRegistry>,
    fallback_hooks: Arc<HookEngine>,
}

#[async_trait]
impl Tool for WorkflowResumeDagTool {
    fn name(&self) -> &str {
        "workflow_resume_dag"
    }

    fn description(&self) -> &str {
        "按 run_id 从工作区断点文件恢复工作流 DAG 执行，自动跳过已完成节点并继续运行新追加或挂起节点。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "run_id": { "type": "string" },
                "append_nodes": { "type": "array", "items": { "type": "object" } },
                "append_edges": { "type": "array", "items": { "type": "object" } },
                "confirm_uncertain": { "type": "boolean" }
            },
            "required": ["run_id"],
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let run_id = validate_run_id(
            args.get("run_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "缺少 run_id".into(),
                })?,
        )?
        .to_string();
        let ws = ctx.workspace_path();
        let (cp_path, bundle_path) = workflow_paths(&ws, &run_id);
        let raw = std::fs::read_to_string(&bundle_path).map_err(|e| {
            ToolError::Execution(format!(
                "加载工作流断点失败 ({}): {e}",
                bundle_path.display()
            ))
        })?;
        let mut persisted: PersistedDagRun =
            serde_json::from_str(&raw).map_err(|e| ToolError::Execution(e.to_string()))?;

        let confirm_uncertain = args
            .get("confirm_uncertain")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        // 若 `.checkpoint.json` 含崩溃前的最新 StepStarted/Wave 日志，合并较新的 journal/outcomes。
        if cp_path.is_file()
            && let Ok(disk_cp) = zhuye_pipeline::flow_runner::load_checkpoint_file(&cp_path)
            && disk_cp.journal.len() > persisted.state.journal.len()
        {
            persisted.state.journal = disk_cp.journal;
            persisted.state.outcomes = disk_cp.outcomes;
            persisted.state.checkpoint = disk_cp.checkpoint;
        }
        if let Some(nodes_val) = args.get("append_nodes") {
            let extra: Vec<DagNodeDef> =
                serde_json::from_value(nodes_val.clone()).map_err(|e| ToolError::InvalidArgs {
                    message: format!("append_nodes 解析失败: {e}"),
                })?;
            for nd in extra {
                let mut node = FlowNode::new(&nd.name, &nd.kind);
                node.policy = nd.policy;
                node.loop_spec = nd.loop_spec;
                persisted.state.spec = persisted.state.spec.add_node(node);
                persisted.actions.insert(nd.name, nd.action);
            }
        }
        if let Some(edges_val) = args.get("append_edges") {
            let extra_edges: Vec<FlowEdge> =
                serde_json::from_value(edges_val.clone()).map_err(|e| ToolError::InvalidArgs {
                    message: format!("append_edges 解析失败: {e}"),
                })?;
            for edge in extra_edges {
                persisted.state.spec = persisted.state.spec.add_edge(edge);
            }
        }

        let executor = self.nested_executor.clone().unwrap_or_else(|| {
            Arc::new(ToolExecutionQueue::with_defaults(
                Arc::clone(&self.fallback_tools),
                Arc::clone(&self.fallback_hooks),
                ctx.clone(),
            ))
        });

        let report = run_dag_with_actions(
            &mut persisted.state,
            &persisted.actions,
            &persisted.inputs,
            &cp_path,
            executor,
            Arc::new(ctx),
            confirm_uncertain,
        )
        .await?;
        match serde_json::to_vec_pretty(&persisted) {
            Ok(bytes) => {
                if let Err(err) = std::fs::write(&bundle_path, bytes) {
                    tracing::warn!(path = %bundle_path.display(), error = %err, "workflow_dag 续跑后写回持久化快照失败");
                }
            }
            Err(err) => {
                tracing::warn!(path = %bundle_path.display(), error = %err, "workflow_dag 续跑后序列化快照失败");
            }
        }

        let meta = serde_json::to_value(&report).unwrap_or_default();
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: report.status == "failed",
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

/// `workflow-dag` 进程内默认开启插件。
#[derive(Default)]
pub struct WorkflowDagPlugin {
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
}

impl WorkflowDagPlugin {
    pub fn new(nested_executor: Option<Arc<dyn NestedToolExecutor>>) -> Self {
        Self { nested_executor }
    }
}

#[async_trait]
impl RuntimePlugin for WorkflowDagPlugin {
    fn name(&self) -> &str {
        "workflow-dag"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "workflow-dag-runner".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "条件工作流 DAG 编排".into(),
                description: Some("并行波次拓扑执行、条件边路由与 JSON Checkpoint 断点续跑".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        Ok(PluginContributions {
            tools: vec![
                (
                    PluginToolTrust::Builtin,
                    Arc::new(WorkflowRunDagTool {
                        nested_executor: self.nested_executor.clone(),
                        fallback_tools: Arc::clone(&ctx.tools),
                        fallback_hooks: Arc::clone(&ctx.hooks),
                    }),
                ),
                (
                    PluginToolTrust::Builtin,
                    Arc::new(WorkflowResumeDagTool {
                        nested_executor: self.nested_executor.clone(),
                        fallback_tools: ctx.tools,
                        fallback_hooks: ctx.hooks,
                    }),
                ),
            ],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEchoTool;
    #[async_trait]
    impl Tool for TestEchoTool {
        fn name(&self) -> &str {
            "dag_echo"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn is_concurrency_safe(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _ctx: ToolContext,
            args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: vec![ContentBlock::text(
                    args["msg"].as_str().unwrap_or("").to_string(),
                )],
                is_error: false,
                metadata: serde_json::json!({"ok": true}),
                elapsed_ms: 0,
            })
        }
    }

    #[tokio::test]
    async fn workflow_dag_runs_branches_and_resumes_from_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Arc::new(parking_lot::RwLock::new(dir.path().to_path_buf()));
        let ctx = ToolContext {
            workspace: ws,
            ..Default::default()
        };
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(TestEchoTool));
        let hooks = Arc::new(HookEngine::new());
        let queue = Arc::new(ToolExecutionQueue::with_defaults(
            Arc::clone(&tools),
            Arc::clone(&hooks),
            ctx.clone(),
        ));

        let run_tool = WorkflowRunDagTool {
            nested_executor: Some(Arc::clone(&queue) as Arc<dyn NestedToolExecutor>),
            fallback_tools: Arc::clone(&tools),
            fallback_hooks: Arc::clone(&hooks),
        };
        let res1 = run_tool
            .execute(
                ctx.clone(),
                serde_json::json!({
                    "run_id": "wf-1",
                    "nodes": [
                        { "name": "start", "kind": "tool", "action": { "type": "tool", "tool": "dag_echo", "args": {"msg": "alpha"} } },
                        { "name": "ok_step", "kind": "echo", "action": { "type": "echo", "output_text": "done_ok" } },
                        { "name": "fail_step", "kind": "echo", "action": { "type": "echo", "output_text": "never" } }
                    ],
                    "edges": [
                        { "from": "start", "to": "ok_step", "condition": { "kind": "on_success" } },
                        { "from": "start", "to": "fail_step", "condition": { "kind": "on_failure" } }
                    ]
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            res1.metadata["executed"],
            serde_json::json!(["start", "ok_step"])
        );
        assert_eq!(res1.metadata["skipped"], serde_json::json!(["fail_step"]));

        let resume_tool = WorkflowResumeDagTool {
            nested_executor: Some(queue),
            fallback_tools: tools,
            fallback_hooks: hooks,
        };
        let res2 = resume_tool
            .execute(
                ctx,
                serde_json::json!({
                    "run_id": "wf-1",
                    "append_nodes": [
                        { "name": "finish", "kind": "echo", "action": { "type": "echo", "output_text": "joined" } }
                    ],
                    "append_edges": [
                        { "from": "ok_step", "to": "finish", "condition": { "kind": "on_success" } }
                    ]
                }),
            )
            .await
            .unwrap();
        assert_eq!(res2.metadata["executed"], serde_json::json!(["finish"]));
    }

    #[tokio::test]
    async fn workflow_dag_interpolates_steps_handles_loops_and_gates_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Arc::new(parking_lot::RwLock::new(dir.path().to_path_buf()));
        let ctx = ToolContext {
            workspace: ws.clone(),
            ..Default::default()
        };
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(TestEchoTool));
        let hooks = Arc::new(HookEngine::new());
        let queue = Arc::new(ToolExecutionQueue::with_defaults(
            Arc::clone(&tools),
            Arc::clone(&hooks),
            ctx.clone(),
        ));
        let run_tool = WorkflowRunDagTool {
            nested_executor: Some(Arc::clone(&queue) as Arc<dyn NestedToolExecutor>),
            fallback_tools: Arc::clone(&tools),
            fallback_hooks: Arc::clone(&hooks),
        };
        let resume_tool = WorkflowResumeDagTool {
            nested_executor: Some(Arc::clone(&queue) as Arc<dyn NestedToolExecutor>),
            fallback_tools: Arc::clone(&tools),
            fallback_hooks: Arc::clone(&hooks),
        };

        // 1. 模板变量传递：{{steps.prep.output}} + {{input.tag}} -> dag_echo
        let r = run_tool
            .execute(
                ctx.clone(),
                serde_json::json!({
                    "run_id": "wf-tpl",
                    "inputs": { "tag": "v2" },
                    "nodes": [
                        { "name": "prep", "kind": "echo", "action": { "type": "echo", "output_text": "alpha" } },
                        { "name": "use_step", "kind": "tool", "action": { "type": "tool", "tool": "dag_echo", "args": { "msg": "{{steps.prep.output}}-{{input.tag}}" } } }
                    ],
                    "edges": [
                        { "from": "prep", "to": "use_step", "condition": { "kind": "on_success" } }
                    ]
                }),
            )
            .await
            .unwrap();
        assert_eq!(r.metadata["status"], "success");
        assert_eq!(
            r.metadata["outcomes"]["use_step"]["output_text"],
            "alpha-v2"
        );

        // 2. 写入带 StepStarted 崩溃窗口的 checkpoint -> 默认拒绝 UncertainSteps，confirm_uncertain=true 放行
        let (cp_path, bundle_path) = workflow_paths(&ws.read(), "wf-tpl");
        let mut cp = zhuye_pipeline::flow_runner::load_checkpoint_file(&cp_path).unwrap();
        cp.journal
            .append(zhuye_pipeline::durable::JournalRecord::StepStarted {
                step: "use_step".into(),
                at: 999,
            });
        zhuye_pipeline::flow_runner::save_checkpoint_file(&cp_path, &cp).unwrap();
        assert!(bundle_path.is_file());

        let err = resume_tool
            .execute(ctx.clone(), serde_json::json!({ "run_id": "wf-tpl" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("uncertain"));

        let ok = resume_tool
            .execute(
                ctx,
                serde_json::json!({ "run_id": "wf-tpl", "confirm_uncertain": true }),
            )
            .await
            .unwrap();
        assert_eq!(ok.metadata["status"], "success");
    }
}
