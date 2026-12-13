//! `background_wait` —— 基于事件信号零轮询等待后台 bash 任务完成或失败。

use std::sync::Arc;

use async_trait::async_trait;

use crate::tool::{BackgroundWatchPolicy, Tool, ToolContext, ToolError, ToolOutput};

/// 事件驱动等待后台任务的内置工具（由 `background-watch` 插件按需挂载）。
pub struct BackgroundWaitTool {
    policy: Option<Arc<BackgroundWatchPolicy>>,
}

impl Default for BackgroundWaitTool {
    fn default() -> Self {
        Self { policy: None }
    }
}

impl BackgroundWaitTool {
    pub fn with_policy(policy: Option<Arc<BackgroundWatchPolicy>>) -> Self {
        Self { policy }
    }

    fn resolved_timeout_ms(&self, args: &serde_json::Value) -> u64 {
        let default_timeout = self
            .policy
            .as_ref()
            .map_or(120_000, |p| p.default_wait_timeout_ms());
        args.get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(default_timeout)
            .clamp(100, 600_000)
    }
}

#[async_trait]
impl Tool for BackgroundWaitTool {
    fn name(&self) -> &str {
        "background_wait"
    }

    fn description(&self) -> &str {
        "Block without polling until a background task (or all running background tasks) finishes or the timeout expires. Never sleep-loop with background_status; use background_wait or finish your turn to receive automatic completion wake-up."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Specific background task id returned by bash(run_in_background=true). Omit to wait for the next finishing task (or all if wait_all=true)."
                },
                "wait_all": {
                    "type": "boolean",
                    "description": "Wait until all active background tasks finish before returning (default: false)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 600000,
                    "description": "Maximum wait duration in milliseconds before returning a non-error timeout status (task keeps running)."
                }
            },
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execution_timeout(&self, args: &serde_json::Value) -> Option<std::time::Duration> {
        let timeout_ms = self.resolved_timeout_ms(args);
        let default_ms =
            u64::try_from(crate::tool::DEFAULT_TOOL_TIMEOUT.as_millis()).unwrap_or(120_000);
        // 留出 5s 宽限，确保到期时工具能先于外层队列返回结构化“仍在运行”的非错误状态。
        (timeout_ms.saturating_add(5_000) > default_ms)
            .then(|| std::time::Duration::from_millis(timeout_ms.saturating_add(5_000)))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let Some(spawner) = ctx.background.as_ref() else {
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(
                    "本线程未接入后台任务(无后台任务生成器)",
                )],
                is_error: false,
                metadata: serde_json::json!({ "supported": false }),
                elapsed_ms: 0,
            });
        };
        let task_id = args.get("task_id").and_then(|v| v.as_str());
        let wait_all = args
            .get("wait_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let timeout_ms = self.resolved_timeout_ms(&args);

        let started = std::time::Instant::now();
        let report = spawner
            .wait_background(task_id, wait_all, timeout_ms, &ctx.cancel)
            .await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut sections = Vec::new();
        if report.cancelled {
            sections.push("等待已被当前回合取消（后台进程仍在运行，可通过 background_status / 后续回合接收结果）。".to_string());
        } else if report.timed_out {
            sections.push(format!(
                "等待超时 ({timeout_ms} ms)，后台任务仍在执行中（未终止）；可再次调用 background_wait 继续等待，或直接结束本回合由完成事件自动唤醒。"
            ));
        }

        for entry in &report.finished {
            let code = entry
                .exit_code
                .map_or_default(|c| format!(" exit_code={c}"));
            let head = format!(
                "[{}] {}{} ({} ms)\ncmd: {}",
                entry.id, entry.status, code, entry.elapsed_ms, entry.command
            );
            let body = entry.result.as_deref().map_or_default(|r| {
                if r.len() > 16_000 {
                    let mut cut = zhuye_protocol::truncate_str(r, 16_000).to_string();
                    cut.push_str("\n... [truncated]");
                    cut
                } else {
                    r.to_string()
                }
            });
            if body.is_empty() {
                sections.push(head);
            } else {
                sections.push(format!("{head}\n{body}"));
            }
        }

        if !report.still_running.is_empty() {
            let active_lines: Vec<String> = report
                .still_running
                .iter()
                .map(|t| {
                    format!(
                        "- [{}] {} ({} ms): {}",
                        t.id, t.status, t.elapsed_ms, t.command
                    )
                })
                .collect();
            sections.push(format!("仍在运行的后台任务:\n{}", active_lines.join("\n")));
        }

        if sections.is_empty() {
            sections.push("(当前没有匹配或等待中的后台任务)".to_string());
        }

        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text(sections.join("\n\n"))],
            is_error: false,
            metadata: serde_json::json!({
                "timed_out": report.timed_out,
                "cancelled": report.cancelled,
                "finished_count": report.finished.len(),
                "still_running_count": report.still_running.len(),
                "finished": report.finished,
            }),
            elapsed_ms,
        })
    }
}
