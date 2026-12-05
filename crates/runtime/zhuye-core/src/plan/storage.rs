//! Plan Markdown 的落盘存储、递归检索与草稿预览广播。

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use zhuye_protocol::{ContentBlock, Event, EventMsg, PlanDraftUpdatedEvent, PlanId};

/// `Op::ExitPlanMode` 与 `ExitPlanModeTool` 省略 markdown 时的确定性安全回退。
///
/// 不使用非确定性 placeholder 文案，便于前端与集成测试稳定断言。
pub const FALLBACK_PLAN_MARKDOWN: &str = "(plan markdown not provided — pass `markdown` to ExitPlanModeTool or supply plan content in your prior assistant turn)";

/// plan markdown 落盘目录，相对于工作区根（`<workspace>/.zhuye/plan/`）。
pub const DEFAULT_PLAN_DIR: &str = ".zhuye/plan";

/// 把 plan markdown 落盘到 `<workspace>/.zhuye/plan/<plan_id>.md`。
///
/// 最优努力：写盘失败仅记 `warn` 日志并返回 `None`，不阻断 `PlanReady` 事件发送。
pub fn persist_plan_markdown(workspace: &Path, plan_id: PlanId, markdown: &str) -> Option<PathBuf> {
    let dir = workspace.join(DEFAULT_PLAN_DIR);
    let path = dir.join(format!("{plan_id}.md"));
    match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, markdown)) {
        Ok(()) => {
            tracing::info!(plan_id = %plan_id, path = %path.display(), "plan markdown persisted");
            Some(path)
        }
        Err(e) => {
            tracing::warn!(plan_id = %plan_id, error = %e, "failed to persist plan markdown");
            None
        }
    }
}

/// 递归扫描 `<workspace>/.zhuye/plan/` 目录，返回最新修改的非空 `.md` 文件正文。
///
/// 修复原因/依据(L104)：此前仅扫描 `.zhuye/plan/` 顶层，子目录（如 `.zhuye/plan/v2/auth.md`）
/// 中的计划无法被 `ExitPlanMode` 识别；现递归遍历并显式跳过符号链接防环，按修改时间选取最新。
pub fn read_latest_plan_file(workspace: &Path) -> Option<String> {
    fn collect_newest(dir: &Path, best: &mut Option<(std::time::SystemTime, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                collect_newest(&path, best);
                continue;
            }
            if ft.is_file()
                && path.extension().is_some_and(|ext| ext == "md")
                && let Ok(meta) = entry.metadata()
                && let Ok(modified) = meta.modified()
            {
                let replace = best.as_ref().is_none_or(|(prev, _)| modified > *prev);
                if replace {
                    *best = Some((modified, path));
                }
            }
        }
    }

    let plan_dir = workspace.join(DEFAULT_PLAN_DIR);
    let mut best = None;
    collect_newest(&plan_dir, &mut best);
    let (_, latest) = best?;
    let content = std::fs::read_to_string(&latest).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 解析 `ExitPlanMode` 提交时应展示给用户的计划正文：
/// 1. `args["markdown"]` 非空白；
/// 2. `latest_content` 中最近一段非空 assistant `Text` block；
/// 3. 确定性回退 [`FALLBACK_PLAN_MARKDOWN`]。
pub fn resolve_plan_markdown(args: &serde_json::Value, latest_content: &[ContentBlock]) -> String {
    if let Some(s) = args.get("markdown").and_then(|v| v.as_str()) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    for block in latest_content.iter().rev() {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    FALLBACK_PLAN_MARKDOWN.to_string()
}

/// 判断工具调用是否写入了 `<workspace>/.zhuye/plan/` 下，若是则返回 canonical 绝对路径。
pub fn resolve_plan_draft_path(
    tool_name: &str,
    args: &serde_json::Value,
    workspace: &Path,
) -> Option<PathBuf> {
    let plan_dir = workspace.join(DEFAULT_PLAN_DIR);
    let plan_dir_canon = plan_dir.canonicalize().ok()?;

    let raw = args.get("path").and_then(|v| v.as_str())?.trim();
    if raw.is_empty() {
        return None;
    }

    let candidate = match tool_name {
        "PlanWrite" => plan_dir.join(raw),
        "write" | "edit" => {
            let p = Path::new(raw);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                workspace.join(p)
            }
        }
        _ => return None,
    };

    let canon = candidate.canonicalize().ok()?;
    canon.starts_with(&plan_dir_canon).then_some(canon)
}

/// 若工具调用成功落盘 plan 草稿，读出正文并发送不阻塞的 `PlanDraftUpdated` 预览事件。
///
/// 返回 `true` 表示确实发出了有效非空草稿事件（供 `PlanTurnState::on_draft_written` 使用）。
pub async fn maybe_emit_plan_draft_updated(
    tool_name: &str,
    args: &serde_json::Value,
    workspace: &Path,
    event_tx: &mpsc::Sender<Event>,
    sub_id: &str,
) -> bool {
    let Some(path) = resolve_plan_draft_path(tool_name, args, workspace) else {
        return false;
    };
    let markdown = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "plan_draft_updated: failed to read plan file after tool write"
            );
            return false;
        }
    };
    let trimmed = markdown.trim();
    if trimmed.is_empty() {
        return false;
    }

    let draft_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("draft")
        .to_string();

    tracing::info!(
        draft_id = %draft_id,
        path = %path.display(),
        len = trimmed.len(),
        "emitting PlanDraftUpdated for in-flight plan preview"
    );

    let _ = event_tx
        .send(Event::new(
            sub_id,
            EventMsg::PlanDraftUpdated(PlanDraftUpdatedEvent {
                draft_id,
                markdown: trimmed.to_string(),
                path: Some(path),
            }),
        ))
        .await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn text(s: &str) -> ContentBlock {
        ContentBlock::Text {
            text: s.to_string(),
        }
    }

    #[test]
    fn resolve_plan_markdown_uses_explicit_args_markdown_when_present() {
        let args = serde_json::json!({"markdown": "## Plan\n- step1"});
        let out = resolve_plan_markdown(&args, &[]);
        assert_eq!(out, "## Plan\n- step1");
    }

    #[test]
    fn resolve_plan_markdown_ignores_whitespace_only_args_markdown() {
        let args = serde_json::json!({"markdown": "   \n\t  "});
        let latest = vec![text("## Plan from assistant\n- step2")];
        let out = resolve_plan_markdown(&args, &latest);
        assert_eq!(out, "## Plan from assistant\n- step2");
    }

    #[test]
    fn resolve_plan_markdown_falls_back_to_latest_assistant_text() {
        let args = serde_json::json!({});
        let latest = vec![
            text("thinking..."),
            text("## Plan\n1. read foo.rs\n2. edit bar.rs"),
            ContentBlock::ToolUse {
                id: "x".into(),
                name: "ExitPlanMode".into(),
                args: serde_json::json!({}),
            },
        ];
        let out = resolve_plan_markdown(&args, &latest);
        assert!(out.contains("## Plan"));
        assert!(out.contains("read foo.rs"));
    }

    #[test]
    fn resolve_plan_markdown_falls_back_when_latest_content_empty() {
        let args = serde_json::json!({});
        let out = resolve_plan_markdown(&args, &[]);
        assert_eq!(out, FALLBACK_PLAN_MARKDOWN);
        assert!(!out.contains("placeholder"));
    }

    #[test]
    fn resolve_plan_markdown_skips_blank_assistant_text_blocks() {
        let args = serde_json::json!({});
        let latest = vec![text("   \n"), text(""), text("## Plan\n- real")];
        let out = resolve_plan_markdown(&args, &latest);
        assert_eq!(out, "## Plan\n- real");
    }

    #[test]
    fn fallback_plan_markdown_is_not_placeholder() {
        assert!(!FALLBACK_PLAN_MARKDOWN.contains("placeholder"));
        assert!(!FALLBACK_PLAN_MARKDOWN.contains("Phase"));
        assert!(!FALLBACK_PLAN_MARKDOWN.is_empty());
    }

    struct TempWorkspace {
        ws: PathBuf,
    }
    impl TempWorkspace {
        fn new() -> Self {
            let ws = std::env::temp_dir().join(format!(
                "zhuye-plan-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(ws.join(DEFAULT_PLAN_DIR)).unwrap();
            Self { ws }
        }
        fn write_plan(&self, name: &str, content: &str) -> PathBuf {
            let p = self.ws.join(DEFAULT_PLAN_DIR).join(name);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
            p
        }
    }
    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.ws);
        }
    }

    #[test]
    fn resolve_plan_draft_path_recognizes_planwrite() {
        let tws = TempWorkspace::new();
        tws.write_plan("refactor.md", "## Plan\n- step");
        let args = serde_json::json!({"path": "refactor.md", "content": "## Plan\n- step"});
        let resolved = resolve_plan_draft_path("PlanWrite", &args, &tws.ws);
        assert!(resolved.is_some(), "PlanWrite 应识别为 plan 草稿");
        assert!(resolved.unwrap().ends_with("refactor.md"));
    }

    #[test]
    fn resolve_plan_draft_path_recognizes_write_into_plan_dir() {
        let tws = TempWorkspace::new();
        tws.write_plan("foo.md", "draft");
        let abs = tws.ws.join(".zhuye/plan/foo.md");
        let args = serde_json::json!({"path": abs.to_string_lossy(), "content": "draft"});
        let resolved = resolve_plan_draft_path("write", &args, &tws.ws);
        assert!(resolved.is_some(), "write 到 .zhuye/plan/ 应识别");
    }

    #[test]
    fn resolve_plan_draft_path_rejects_write_outside_plan_dir() {
        let tws = TempWorkspace::new();
        let outside = tws.ws.join("README.md");
        fs::write(&outside, "readme").unwrap();
        let args = serde_json::json!({"path": outside.to_string_lossy(), "content": "readme"});
        let resolved = resolve_plan_draft_path("write", &args, &tws.ws);
        assert!(resolved.is_none(), "写到 plan_dir 外不应识别为草稿");
    }

    #[test]
    fn resolve_plan_draft_path_rejects_unknown_tool() {
        let tws = TempWorkspace::new();
        tws.write_plan("x.md", "x");
        let args = serde_json::json!({"path": "x.md"});
        let resolved = resolve_plan_draft_path("read", &args, &tws.ws);
        assert!(resolved.is_none(), "非 write/edit/PlanWrite 不应识别");
    }

    #[test]
    fn resolve_plan_draft_path_rejects_missing_path_arg() {
        let tws = TempWorkspace::new();
        let args = serde_json::json!({"content": "x"});
        let resolved = resolve_plan_draft_path("PlanWrite", &args, &tws.ws);
        assert!(resolved.is_none(), "缺 path 参数应返回 None");
    }

    #[test]
    fn resolve_plan_draft_path_rejects_nonexistent_plan_dir() {
        let ws = std::env::temp_dir().join(format!(
            "zhuye-plan-empty-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&ws).unwrap();
        let args = serde_json::json!({"path": "x.md", "content": "x"});
        let resolved = resolve_plan_draft_path("PlanWrite", &args, &ws);
        assert!(resolved.is_none(), "plan_dir 不存在时应当返回 None");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn read_latest_plan_file_finds_nested_markdown() {
        let tws = TempWorkspace::new();
        tws.write_plan(
            "nested/team/architecture.md",
            "# Nested Plan\n- nested step",
        );
        let got = read_latest_plan_file(&tws.ws);
        assert_eq!(
            got.as_deref(),
            Some("# Nested Plan\n- nested step"),
            "子目录下的 plan.md 也应被递归读取"
        );
    }

    #[test]
    fn persist_plan_markdown_writes_file_under_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let pid = PlanId::new();
        let md = "## Plan\n1. read auth.rs\n2. edit token validation";

        let path = persist_plan_markdown(tmp.path(), pid, md);

        let path = path.expect("落盘成功应返回 Some(path)");
        assert!(path.starts_with(tmp.path().join(DEFAULT_PLAN_DIR)));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(format!("{pid}.md").as_str()),
        );
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), md);
    }

    #[test]
    fn persist_plan_markdown_creates_missing_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let plan_dir = tmp.path().join(DEFAULT_PLAN_DIR);
        assert!(!plan_dir.exists());

        let path = persist_plan_markdown(tmp.path(), PlanId::new(), "# plan");

        assert!(path.is_some());
        assert!(plan_dir.exists());
        assert!(plan_dir.is_dir());
    }

    #[test]
    fn persist_plan_markdown_returns_none_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let file_as_ws = tmp.path().join("not-a-dir");
        std::fs::write(&file_as_ws, b"x").unwrap();

        let path = persist_plan_markdown(&file_as_ws, PlanId::new(), "# plan");

        assert!(path.is_none());
    }
}
