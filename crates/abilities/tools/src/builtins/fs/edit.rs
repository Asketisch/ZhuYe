//! `edit` — find-and-replace edit (unique match required).
//!
//! See `docs/specs/tools-and-hooks.md §2.4`.

use async_trait::async_trait;
use serde_json::Value;
use similar::TextDiff;

use crate::sandbox::PinnedWrite;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
use zhuye_protocol::PermissionMode;

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.edit")
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path relative to workspace, or absolute path under workspace"
                },
                "old_string": {
                    "type": "string",
                    "description": "The exact text to find (must match exactly once in the file; 0 or >1 matches fail)"
                },
                "new_string": {
                    "type": "string",
                    "description": "The replacement text (use empty string to delete)"
                }
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn compaction_policy(&self) -> crate::tool::CompactionPolicy {
        crate::tool::CompactionPolicy::Preserve
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Prompt
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path_str =
            args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "missing 'path'".into(),
                })?;
        let old = args
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "missing 'old_string'".into(),
            })?;
        let new = args
            .get("new_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "missing 'new_string'".into(),
            })?;

        let path = std::path::Path::new(path_str);
        // 写路径:写根内放行;越界经审批门强制询问;`.git` 等元数据拒绝。
        let abs =
            crate::sandbox::resolve_writable_path_with_approval(&ctx, "edit", &args, path).await?;
        // 固定父目录后读取与替换，防止检查后替换目录项或符号链接。
        let target = PinnedWrite::prepare(&abs)
            .map_err(|e| ToolError::Io(format!("prepare {path_str}: {e}")))?;
        let before = target
            .read_existing()
            .map_err(|e| ToolError::Io(format!("read {path_str}: {e}")))?;
        let Some(before) = before else {
            return Err(ToolError::InvalidArgs {
                message: format!("path 不是可编辑文本: {path_str}"),
            });
        };

        let occurrences = before.matches(old).count();
        if occurrences == 0 {
            return Err(ToolError::InvalidArgs {
                message: format!("old_string not found in {path_str}"),
            });
        }
        if occurrences > 1 {
            return Err(ToolError::InvalidArgs {
                message: format!(
                    "old_string matches {occurrences} times in {path_str}; must be unique"
                ),
            });
        }

        let after = before.replacen(old, new, 1);
        let diff = TextDiff::from_lines(&before, &after);
        let unified = format!("{}", diff.unified_diff());

        target
            .replace(after.as_bytes())
            .map_err(|e| ToolError::Io(format!("write {path_str}: {e}")))?;

        let canonical = std::fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
        let mtime_ms = std::fs::metadata(&canonical)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);

        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::Diff {
                unified_diff: unified.clone(),
            }],
            is_error: false,
            metadata: serde_json::json!({
                "path": canonical.to_string_lossy(),
                "path_str": path_str,
                "mtime_ms": mtime_ms,
                "diff": unified,
            }),
            elapsed_ms: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    #[tokio::test]
    async fn non_utf8_target_is_not_treated_as_empty() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("blob.dat"), [0xff_u8, 0xfe, 0x00, 0x90]).unwrap();
        let err = EditTool
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "blob.dat", "old_string": "x", "new_string": "y"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }), "{err:?}");
    }

    fn make_ctx(workspace: &std::path::Path) -> ToolContext {
        ToolContext::for_workspace(workspace)
    }

    fn tmp_workspace() -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zhuye_edit_test_{}_{}", std::process::id(), n));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).ok();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn replaces_unique_string() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "alpha\nbeta\ngamma").unwrap();
        let t = EditTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "a.txt", "old_string": "beta", "new_string": "BETA"}),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "alpha\nBETA\ngamma"
        );
    }

    #[tokio::test]
    async fn rejects_zero_matches() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "alpha\nbeta").unwrap();
        let t = EditTool;
        let err = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "a.txt", "old_string": "missing", "new_string": "x"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn rejects_multiple_matches() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "foo\nfoo\nbar").unwrap();
        let t = EditTool;
        let err = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "a.txt", "old_string": "foo", "new_string": "x"}),
            )
            .await
            .unwrap_err();
        match err {
            ToolError::InvalidArgs { message } => assert!(message.contains("2 times")),
            other => panic!("expected InvalidArgs with count, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_missing_args() {
        let ws = tmp_workspace();
        let t = EditTool;
        let err = t
            .execute(make_ctx(&ws), serde_json::json!({"path": "x"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }
}
