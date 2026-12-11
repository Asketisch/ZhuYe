//! `spill-locator` 进程内 `RuntimePlugin` —— 线程作用域超长工具结果溢出读取。
//!
//! 挂载 `fetch_artifact` 工具，仅能按当前会话的 [`zhuye_tools::SpillRegistry`] 句柄与
//! `artifact_id` 读取对应切片，强制阻断跨会话读取及目录穿越访问。

use std::sync::Arc;

use async_trait::async_trait;
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::SpillRegistry;
use zhuye_tools::{Tool, ToolContext};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, PluginToolTrust, RuntimePlugin};

/// 溢出工件按线程隔离读取工具 `fetch_artifact`。
pub struct FetchArtifactTool {
    fallback_registry: Option<Arc<SpillRegistry>>,
}

impl FetchArtifactTool {
    pub fn new(fallback_registry: Option<Arc<SpillRegistry>>) -> Self {
        Self { fallback_registry }
    }
}

#[async_trait]
impl Tool for FetchArtifactTool {
    fn name(&self) -> &str {
        "fetch_artifact"
    }

    fn description(&self) -> &str {
        "列出或分段读取当前会话因超长预算而溢出到磁盘的原始工具输出工件（只读且严格按会话隔离）。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "artifact_id": {
                    "type": "string",
                    "description": "工具回执中附带的溢出 artifact_id；省略或 list=true 时列出当前会话全部工件。"
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "按字节偏移读取的起点（默认 0）。"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 65536,
                    "description": "本次最多读取的字节数（默认 8192，上限 65536）。"
                },
                "list": {
                    "type": "boolean",
                    "description": "为 true 时列出当前会话所有已登记溢出工件摘要。"
                }
            },
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let Some(registry) = ctx
            .spill_registry
            .as_ref()
            .or(self.fallback_registry.as_ref())
        else {
            return Err(ToolError::Execution(
                "当前执行上下文未挂载 SpillRegistry".into(),
            ));
        };
        let session_id = ctx.session_id.to_string();
        let wants_list = args
            .get("list")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let artifact_id = args
            .get("artifact_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if wants_list || artifact_id.is_none() {
            let items = registry.list_for_session(&session_id);
            let meta = serde_json::json!({ "session_id": session_id, "count": items.len() });
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into());
            return Ok(ToolOutput {
                content: vec![ContentBlock::text(text)],
                is_error: false,
                metadata: meta,
                elapsed_ms: 0,
            });
        }

        let id = artifact_id.expect("checked is_some above");
        let offset = args
            .get("offset")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(8192)
            .clamp(1, 65_536);

        let slice = registry
            .read_slice(&session_id, id, offset, limit)
            .map_err(ToolError::Execution)?;

        let eof = slice.next_byte_offset.is_none();
        let meta = serde_json::json!({
            "artifact_id": slice.artifact_id,
            "byte_offset": slice.byte_offset,
            "next_byte_offset": slice.next_byte_offset,
            "total_bytes": slice.total_bytes,
            "eof": eof,
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(slice.content)],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

/// `spill-locator` 进程内默认开启插件。
#[derive(Default)]
pub struct SpillLocatorPlugin {
    fallback_registry: Option<Arc<SpillRegistry>>,
}

impl SpillLocatorPlugin {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_registry(registry: Arc<SpillRegistry>) -> Self {
        Self {
            fallback_registry: Some(registry),
        }
    }
}

#[async_trait]
impl RuntimePlugin for SpillLocatorPlugin {
    fn name(&self) -> &str {
        "spill-locator"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "spill-artifacts".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "溢出工件定位器".into(),
                description: Some("通过 fetch_artifact 按线程安全读取超长工具溢出文件".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, _ctx: PluginMountContext) -> Result<PluginContributions, String> {
        Ok(PluginContributions {
            tools: vec![(
                PluginToolTrust::Builtin,
                Arc::new(FetchArtifactTool::new(self.fallback_registry.clone())),
            )],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_tools::SpillLocator;

    #[tokio::test]
    async fn fetch_artifact_reads_session_slice_and_blocks_cross_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("art_sess_a");
        std::fs::write(&file, "0123456789ABCDEF").unwrap();

        let reg = Arc::new(SpillRegistry::new());
        let sid_a = zhuye_protocol::ThreadId::new();
        let sid_b = zhuye_protocol::ThreadId::new();
        reg.register(SpillLocator {
            artifact_id: "art_sess_a".into(),
            session_id: sid_a.to_string(),
            tool: "bash".into(),
            call_id: "c1".into(),
            path: file,
            total_bytes: 16,
        });

        let tool = FetchArtifactTool::new(None);
        let ctx_a = ToolContext {
            session_id: sid_a,
            spill_registry: Some(Arc::clone(&reg)),
            ..Default::default()
        };
        let out = tool
            .execute(
                ctx_a,
                serde_json::json!({"artifact_id": "art_sess_a", "offset": 4, "limit": 6}),
            )
            .await
            .unwrap();
        match &out.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "456789"),
            other => panic!("unexpected content block: {other:?}"),
        }

        let ctx_b = ToolContext {
            session_id: sid_b,
            spill_registry: Some(reg),
            ..Default::default()
        };
        assert!(
            tool.execute(ctx_b, serde_json::json!({"artifact_id": "art_sess_a"}))
                .await
                .is_err(),
            "跨会话必须拒绝读取其他线程溢出工件"
        );
    }
}
