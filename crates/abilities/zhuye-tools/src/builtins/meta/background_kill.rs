//! `background_kill` —— 主动终止指定的后台 bash 任务并禁止其后无意义自动唤醒。

use async_trait::async_trait;

use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

/// 停止指定后台进程任务的内置工具（由 `background-watch` 插件按需挂载）。
pub struct BackgroundKillTool;

#[async_trait]
impl Tool for BackgroundKillTool {
    fn name(&self) -> &str {
        "background_kill"
    }

    fn description(&self) -> &str {
        "Terminate a running background task by task_id and suppress automatic wake-up for it."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task id returned by bash(run_in_background=true)."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let task_id = args
            .get("task_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "background_kill requires non-empty string 'task_id'".into(),
            })?;
        let Some(spawner) = ctx.background.as_ref() else {
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(
                    "本线程未接入后台任务(无后台任务生成器)",
                )],
                is_error: false,
                metadata: serde_json::json!({ "supported": false, "killed": false }),
                elapsed_ms: 0,
            });
        };
        let killed = spawner.kill_background(task_id).await?;
        let text = if killed {
            format!("后台任务 {task_id} 已停止。")
        } else {
            format!("未找到活跃的后台任务 {task_id}（可能已结束或不存在）。")
        };
        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text(text)],
            is_error: false,
            metadata: serde_json::json!({ "task_id": task_id, "killed": killed }),
            elapsed_ms: 0,
        })
    }
}
