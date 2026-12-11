//! `code-mode` 进程内 `RuntimePlugin` —— 受限多步工具脚本与键值存储编排。
//!
//! 基于 `zhuye_tools::execution::code_mode` 的有界 VM（`ScriptProgram` / `CallPlan` /
//! `CodeModeStore`），并将全部嵌套工具调用经由 [`zhuye_tools::NestedToolExecutor`]（或同源
//! `ToolExecutionQueue`）走完整权限/审批/OS沙箱/脱敏/审计链路。

use std::sync::Arc;

use async_trait::async_trait;
use zhuye_hooks::HookEngine;
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::execution::code_mode::{CodeModeStore, ScriptProgram, execute_script};
use zhuye_tools::{
    NestedToolExecutor, Tool, ToolCallRequest, ToolContext, ToolExecutionQueue, ToolRegistry,
};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

fn build_sub_caller(
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    fallback_tools: Arc<ToolRegistry>,
    fallback_hooks: Arc<HookEngine>,
    caller_ctx: ToolContext,
) -> Arc<dyn NestedToolExecutor> {
    if let Some(exec) = nested_executor {
        return exec;
    }
    Arc::new(ToolExecutionQueue::with_defaults(
        fallback_tools,
        fallback_hooks,
        caller_ctx,
    ))
}

async fn run_nested_tool(
    executor: Arc<dyn NestedToolExecutor>,
    caller_ctx: Arc<ToolContext>,
    idx: usize,
    tool: String,
    args: serde_json::Value,
) -> (String, bool) {
    let call = ToolCallRequest {
        id: format!("{}-cm-{idx}", caller_ctx.call_id),
        name: tool,
        args,
    };
    let res = executor.execute_nested(call, &caller_ctx).await;
    let text = res
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, res.is_error)
}

struct CodeExecuteTool {
    store: Arc<CodeModeStore>,
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    fallback_tools: Arc<ToolRegistry>,
    fallback_hooks: Arc<HookEngine>,
}

#[async_trait]
impl Tool for CodeExecuteTool {
    fn name(&self) -> &str {
        "code_execute"
    }

    fn description(&self) -> &str {
        "解析并执行受限多步工具脚本或 CallPlan（支持 let/call/if/foreach/store/load/return），每步子调用走完整权限与沙箱链路。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "受限脚本 DSL 或 JSON 格式 ScriptProgram / CallPlan 字符串。"
                }
            },
            "required": ["source"],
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
        let source = args
            .get("source")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 source 字符串".into(),
            })?;
        let program = ScriptProgram::parse_source(source).map_err(|e| ToolError::InvalidArgs {
            message: e.to_string(),
        })?;

        let executor = build_sub_caller(
            self.nested_executor.clone(),
            Arc::clone(&self.fallback_tools),
            Arc::clone(&self.fallback_hooks),
            ctx.clone(),
        );
        let shared_ctx = Arc::new(ctx);
        let step_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = Arc::clone(&self.store);

        let receipt = execute_script(&program, &store, move |tool, call_args| {
            let ex = Arc::clone(&executor);
            let sc = Arc::clone(&shared_ctx);
            let seq = step_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move { run_nested_tool(ex, sc, seq, tool, call_args).await }
        })
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?;

        let meta = serde_json::to_value(&receipt).unwrap_or_default();
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: receipt.any_error,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

struct CodeStoreTool {
    store: Arc<CodeModeStore>,
}

#[async_trait]
impl Tool for CodeStoreTool {
    fn name(&self) -> &str {
        "code_store"
    }

    fn description(&self) -> &str {
        "读取、写入或列出 code-mode 会话内中间数据键（get / set / list）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["get", "set", "list"] },
                "key": { "type": "string" },
                "value": {}
            },
            "required": ["action"],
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
        _ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 action".into(),
            })?;
        match action {
            "list" => {
                let keys = self.store.keys();
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(
                        serde_json::to_string_pretty(&keys).unwrap_or_else(|_| "[]".into()),
                    )],
                    is_error: false,
                    metadata: serde_json::json!({"keys": keys}),
                    elapsed_ms: 0,
                })
            }
            "get" => {
                let key = args
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ToolError::InvalidArgs {
                        message: "get 缺少 key".into(),
                    })?;
                let val = self.store.load(key);
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| "null".into()),
                    )],
                    is_error: false,
                    metadata: serde_json::json!({"key": key, "value": val}),
                    elapsed_ms: 0,
                })
            }
            "set" => {
                let key = args
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ToolError::InvalidArgs {
                        message: "set 缺少 key".into(),
                    })?;
                let value = args
                    .get("value")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                self.store
                    .store(key.to_string(), value)
                    .map_err(|e| ToolError::InvalidArgs { message: e })?;
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(format!("stored `{key}`"))],
                    is_error: false,
                    metadata: serde_json::json!({"key": key}),
                    elapsed_ms: 0,
                })
            }
            other => Err(ToolError::InvalidArgs {
                message: format!("不支持的 action `{other}`（仅 get | set | list）"),
            }),
        }
    }
}

/// `code-mode` 进程内默认开启插件。
#[derive(Default)]
pub struct CodeModePlugin {
    nested_executor: Option<Arc<dyn NestedToolExecutor>>,
    store: Arc<CodeModeStore>,
}

impl CodeModePlugin {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_executor(nested_executor: Option<Arc<dyn NestedToolExecutor>>) -> Self {
        Self {
            nested_executor,
            store: Arc::new(CodeModeStore::default()),
        }
    }
}

#[async_trait]
impl RuntimePlugin for CodeModePlugin {
    fn name(&self) -> &str {
        "code-mode"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "code-mode-scripts".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "Code Mode 多步脚本".into(),
                description: Some("受限有界多步工具编排与中间键值状态存储".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let exec_tool: Arc<dyn Tool> = Arc::new(CodeExecuteTool {
            store: Arc::clone(&self.store),
            nested_executor: self.nested_executor.clone(),
            fallback_tools: Arc::clone(&ctx.tools),
            fallback_hooks: Arc::clone(&ctx.hooks),
        });
        let store_tool: Arc<dyn Tool> = Arc::new(CodeStoreTool {
            store: Arc::clone(&self.store),
        });
        Ok(PluginContributions {
            tools: vec![
                (PluginToolTrust::Builtin, exec_tool),
                (PluginToolTrust::Builtin, store_tool),
            ],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyEcho;
    #[async_trait]
    impl Tool for DummyEcho {
        fn name(&self) -> &str {
            "dummy_echo"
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
                    args["v"].as_str().unwrap_or("").to_string(),
                )],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 0,
            })
        }
    }

    #[tokio::test]
    async fn code_execute_runs_script_and_blocks_recursion() {
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(DummyEcho));
        let hooks = Arc::new(HookEngine::new());
        let queue = Arc::new(ToolExecutionQueue::with_defaults(
            Arc::clone(&tools),
            Arc::clone(&hooks),
            ToolContext::default(),
        ));
        let tool = CodeExecuteTool {
            store: Arc::new(CodeModeStore::default()),
            nested_executor: Some(Arc::clone(&queue) as Arc<dyn NestedToolExecutor>),
            fallback_tools: tools,
            fallback_hooks: hooks,
        };
        let out = tool
            .execute(
                ToolContext::default(),
                serde_json::json!({
                    "source": "a = call dummy_echo {\"v\":\"hi\"}\nstore saved $a\nb = load \"saved\"\nreturn $b"
                }),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.metadata["return_value"], serde_json::json!("hi"));

        let rec = tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"source": "call code_execute {\"source\":\"return 1\"}"}),
            )
            .await
            .unwrap();
        assert!(rec.is_error, "禁止通过嵌套执行递归重入 code_execute");
    }
}
