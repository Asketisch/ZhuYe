//! `deliverables` 进程内 `RuntimePlugin` —— 回合交付物摘要（`WorkspaceChanges`）与 `present` 工具。
//!
//! 1. 挂载 `present` 工具，允许模型显式标记核心交付物相对路径；
//! 2. 监听 [`HookEvent::TurnSettled`]，执行有界只读 `git status --porcelain=v1 -z` 与
//!    `git diff --numstat`，仅当存在真实工作区变更或显式交付路径时，通过
//!    [`HookDecision::EmitEvent`] 发送 [`EventMsg::WorkspaceChanges`]。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::RwLock;
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin,
};
use zhuye_protocol::{
    ContentBlock, EventMsg, PermissionMode, ToolError, ToolOutput, WorkspaceChangeFile,
    WorkspaceChangeKind, WorkspaceChangesEvent,
};
use zhuye_tools::{Tool, ToolContext};

#[derive(Debug, Clone)]
struct DeliverablesConfig {
    include_diff_preview: bool,
    max_files: usize,
    max_preview_bytes: usize,
}

impl Default for DeliverablesConfig {
    fn default() -> Self {
        Self {
            include_diff_preview: true,
            max_files: 64,
            max_preview_bytes: 2048,
        }
    }
}

impl DeliverablesConfig {
    fn apply_json(&mut self, v: &serde_json::Value) {
        let Some(obj) = v.as_object() else {
            return;
        };
        if let Some(b) = obj
            .get("include_diff_preview")
            .and_then(serde_json::Value::as_bool)
        {
            self.include_diff_preview = b;
        }
        if let Some(n) = obj
            .get("max_files")
            .and_then(serde_json::Value::as_u64)
            .and_then(|x| usize::try_from(x).ok())
        {
            self.max_files = n.clamp(1, 512);
        }
        if let Some(n) = obj
            .get("max_preview_bytes")
            .and_then(serde_json::Value::as_u64)
            .and_then(|x| usize::try_from(x).ok())
        {
            self.max_preview_bytes = n.clamp(256, 16_384);
        }
    }
}

fn normalize_relative_deliverable_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return Err(format!("交付路径 `{raw}` 必须为工作区相对路径"));
    }
    let mut parts = Vec::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("交付路径 `{raw}` 包含越界段"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("交付路径 `{raw}` 无效"));
    }
    Ok(parts.join("/"))
}

struct PresentDeliverablesTool {
    presented: Arc<RwLock<HashSet<String>>>,
}

#[async_trait]
impl Tool for PresentDeliverablesTool {
    fn name(&self) -> &str {
        "present"
    }

    fn description(&self) -> &str {
        "声明本回合产出或重点修改的工作区相对文件路径，作为最终交付物清单展示给用户。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "相对工作区根目录的交付物路径列表。"
                },
                "summary": {
                    "type": "string",
                    "description": "可选交付物简短说明。"
                }
            },
            "required": ["paths"],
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
        _ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let arr = args
            .get("paths")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "缺少 paths 字符串数组".into(),
            })?;
        let mut normalized = Vec::with_capacity(arr.len());
        for item in arr {
            let raw = item.as_str().ok_or_else(|| ToolError::InvalidArgs {
                message: "paths 元素必须为字符串".into(),
            })?;
            normalized.push(
                normalize_relative_deliverable_path(raw)
                    .map_err(|msg| ToolError::InvalidArgs { message: msg })?,
            );
        }
        {
            let mut guard = self.presented.write();
            for p in &normalized {
                guard.insert(p.clone());
            }
        }
        let summary = args
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let meta = serde_json::json!({
            "presented": normalized,
            "summary": summary,
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(format!(
                "已登记 {} 项核心交付物",
                meta["presented"].as_array().map_or(0, Vec::len)
            ))],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

async fn run_git_bounded(workspace: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args).current_dir(workspace);
    let fut = cmd.output();
    let out = tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_porcelain_z(raw: &str) -> Vec<(String, WorkspaceChangeKind)> {
    let mut out = Vec::new();
    let mut entries = raw.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = entries.next() {
        let (Some(status), Some(raw_path)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        let path = raw_path.to_string();
        let kind = if status.contains('R') || status.contains('C') {
            // porcelain -z 在 R / C 记录后会额外跟一个源路径 NUL 项，消费掉保持对齐。
            let _ = entries.next();
            if status.contains('R') {
                WorkspaceChangeKind::Renamed
            } else {
                WorkspaceChangeKind::Added
            }
        } else if status.contains('D') {
            WorkspaceChangeKind::Deleted
        } else if status.contains('A') || status == "??" {
            WorkspaceChangeKind::Added
        } else {
            WorkspaceChangeKind::Modified
        };
        out.push((path.replace('\\', "/"), kind));
    }
    out
}

fn parse_numstat(raw: &str) -> HashMap<String, (u32, u32)> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let mut cols = line.splitn(3, '\t');
        let added = cols.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let deleted = cols.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let Some(path) = cols.next() else {
            continue;
        };
        map.insert(path.trim().replace('\\', "/"), (added, deleted));
    }
    map
}

fn split_batched_git_diff(raw: &str, max_preview_bytes: usize) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut cur_path: Option<String> = None;
    let mut cur_buf = String::new();
    let flush = |path: Option<String>, mut buf: String, out: &mut HashMap<String, String>| {
        if let Some(p) = path
            && !buf.is_empty()
        {
            if buf.len() > max_preview_bytes {
                let mut end = max_preview_bytes;
                while end > 0 && !buf.is_char_boundary(end) {
                    end -= 1;
                }
                buf.truncate(end);
                buf.push_str("\n…(truncated)");
            }
            out.insert(p, buf);
        }
    };
    for line in raw.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(cur_path.take(), std::mem::take(&mut cur_buf), &mut map);
            if let Some((_, b_part)) = rest.trim_end().rsplit_once(" b/") {
                cur_path = Some(b_part.trim_end_matches('"').replace('\\', "/"));
            }
        }
        cur_buf.push_str(line);
    }
    flush(cur_path, cur_buf, &mut map);
    map
}

fn count_file_lines_bounded(path: &Path) -> u32 {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    if meta.len() > 512 * 1024 {
        return 0;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if std::io::Read::take(file, 512 * 1024 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > 512 * 1024
        || bytes.contains(&0)
    {
        return 0;
    }
    bytes.iter().filter(|b| **b == b'\n').count() as u32
}

struct DeliverablesTurnHook {
    cfg: DeliverablesConfig,
    presented: Arc<RwLock<HashSet<String>>>,
}

#[async_trait]
impl Hook for DeliverablesTurnHook {
    fn name(&self) -> &str {
        "deliverables:turn_settled"
    }

    fn description(&self) -> &str {
        "TurnSettled 时收集工作区 git 变更与 present 清单并发送 WorkspaceChanges 事件"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::TurnSettled]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        let HookEvent::TurnSettled {
            turn_id, workspace, ..
        } = event
        else {
            return Ok(HookDecision::Allow);
        };
        let mut presented_set: Vec<String> = {
            let mut guard = self.presented.write();
            let list: Vec<String> = guard.iter().cloned().collect();
            guard.clear();
            list
        };
        presented_set.sort();

        let status_entries =
            match run_git_bounded(workspace, &["status", "--porcelain=v1", "-z"]).await {
                Some(raw) => parse_porcelain_z(&raw),
                None => Vec::new(),
            };

        if status_entries.is_empty() && presented_set.is_empty() {
            return Ok(HookDecision::Allow);
        }

        let numstat_raw = match run_git_bounded(workspace, &["diff", "--numstat", "HEAD"]).await {
            Some(s) => s,
            None => run_git_bounded(workspace, &["diff", "--cached", "--numstat"])
                .await
                .unwrap_or_default(),
        };
        let stats = parse_numstat(&numstat_raw);

        let capped_entries: Vec<(String, WorkspaceChangeKind)> = status_entries
            .into_iter()
            .take(self.cfg.max_files)
            .collect();
        // 单次批量执行 `git diff --no-color -- <paths>`，消除原先每文件一次的串行子进程开销。
        let mut diff_map = if self.cfg.include_diff_preview {
            let diff_paths: Vec<&str> = capped_entries
                .iter()
                .filter(|(_, kind)| !matches!(kind, WorkspaceChangeKind::Deleted))
                .map(|(rel, _)| rel.as_str())
                .collect();
            if diff_paths.is_empty() {
                HashMap::new()
            } else {
                let mut args = vec!["diff", "--no-color", "--"];
                args.extend(diff_paths);
                run_git_bounded(workspace, &args)
                    .await
                    .map_or_default(|raw| split_batched_git_diff(&raw, self.cfg.max_preview_bytes))
            }
        } else {
            HashMap::new()
        };

        let mut files = Vec::new();
        let mut total_added = 0u32;
        let mut total_deleted = 0u32;
        let mut seen = HashSet::new();

        for (rel, kind) in capped_entries {
            let (mut added_lines, deleted_lines) = stats.get(&rel).copied().unwrap_or((0, 0));
            if matches!(kind, WorkspaceChangeKind::Added) && added_lines == 0 {
                added_lines = count_file_lines_bounded(&workspace.join(&rel));
            }
            total_added = total_added.saturating_add(added_lines);
            total_deleted = total_deleted.saturating_add(deleted_lines);
            let is_presented = presented_set.iter().any(|p| p == &rel);
            let diff_preview = diff_map.remove(&rel);
            seen.insert(rel.clone());
            files.push(WorkspaceChangeFile {
                path: rel,
                kind,
                added_lines,
                deleted_lines,
                presented: is_presented,
                diff_preview,
            });
        }

        for p in &presented_set {
            if seen.contains(p) || files.len() >= self.cfg.max_files {
                continue;
            }
            files.push(WorkspaceChangeFile {
                path: p.clone(),
                kind: WorkspaceChangeKind::Modified,
                added_lines: 0,
                deleted_lines: 0,
                presented: true,
                diff_preview: None,
            });
        }

        let payload = EventMsg::WorkspaceChanges(WorkspaceChangesEvent {
            turn_id: *turn_id,
            workspace: workspace.display().to_string(),
            files,
            total_added,
            total_deleted,
            presented_files: presented_set,
        });
        let value = serde_json::to_value(payload)
            .map_err(|e| HookError::Other(format!("序列化 WorkspaceChanges 失败: {e}")))?;
        Ok(HookDecision::EmitEvent(value))
    }
}

/// `deliverables` 进程内默认开启插件。
#[derive(Default)]
pub struct DeliverablesPlugin {
    presented: Arc<RwLock<HashSet<String>>>,
}

impl DeliverablesPlugin {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RuntimePlugin for DeliverablesPlugin {
    fn name(&self) -> &str {
        "deliverables"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "deliverables-panel".into(),
                slot: PluginUiSlot::ExtensionCenter,
                label: "回合交付物与变更预览".into(),
                description: Some("展示每回合 git diff 改动明细与显式声明的核心交付物".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut cfg = DeliverablesConfig::default();
        cfg.apply_json(&ctx.config);
        Ok(PluginContributions {
            hooks: vec![Arc::new(DeliverablesTurnHook {
                cfg,
                presented: Arc::clone(&self.presented),
            })],
            tools: vec![(
                PluginToolTrust::Builtin,
                Arc::new(PresentDeliverablesTool {
                    presented: Arc::clone(&self.presented),
                }),
            )],
            ..Default::default()
        })
    }
}

/// 辅助供构造外部测试工作区或同步装配时清理。
pub fn is_valid_git_repo(workspace: &Path) -> bool {
    zhuye_git::is_repo(&PathBuf::from(workspace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn turn_settled_emits_workspace_changes_with_presented_file() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(status.status.success());
        std::fs::write(dir.path().join("hello.txt"), "line1\nline2\n").unwrap();

        let presented = Arc::new(RwLock::new(HashSet::new()));
        let present_tool = PresentDeliverablesTool {
            presented: Arc::clone(&presented),
        };
        present_tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"paths": ["./hello.txt"]}),
            )
            .await
            .unwrap();

        let hook = DeliverablesTurnHook {
            cfg: DeliverablesConfig::default(),
            presented,
        };
        let tid = zhuye_protocol::TurnId::new();
        let decision = hook
            .handle(&HookEvent::TurnSettled {
                turn_id: tid,
                workspace: dir.path().to_path_buf(),
                summary: "done".into(),
                tool_calls: 1,
                termination_reason: String::new(),
                total_tokens: 0,
                had_error: false,
                final_assistant_text: String::new(),
                executed_tools: Vec::new(),
                ctx: zhuye_hooks::HookContext {
                    session_id: zhuye_protocol::ThreadId::new(),
                    turn_id: tid,
                    workspace: dir.path().to_path_buf(),
                    permission_mode: PermissionMode::Auto,
                    approval_policy: None,
                },
            })
            .await
            .unwrap();

        match decision {
            HookDecision::EmitEvent(val) => {
                let parsed: EventMsg = serde_json::from_value(val).unwrap();
                match parsed {
                    EventMsg::WorkspaceChanges(ev) => {
                        assert_eq!(ev.presented_files, vec!["hello.txt"]);
                        assert!(
                            ev.files
                                .iter()
                                .any(|f| f.path == "hello.txt" && f.presented)
                        );
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            other => panic!("期望 EmitEvent(WorkspaceChanges)，实际 {other:?}"),
        }
    }
}
