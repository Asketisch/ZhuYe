//! `deliverables` 进程内 `RuntimePlugin` —— 回合交付物摘要（`WorkspaceChanges`）与 `present` 工具。
//!
//! 1. 挂载 `present` 工具，允许模型显式标记核心交付物相对路径；
//! 2. 监听 [`HookEvent::TurnSettled`]，执行有界只读 `git status --porcelain=v1 -z` 与
//!    `git diff --numstat`，仅当存在真实工作区变更或显式交付路径时，通过
//!    [`HookDecision::EmitEvent`] 发送 [`EventMsg::WorkspaceChanges`]。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin, SessionTurnListener,
};
use zhuye_protocol::{
    ContentBlock, EventMsg, PermissionMode, ToolError, ToolOutput, TurnId, WorkspaceChangeFile,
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
    // 修复原因/依据：外层 timeout 丢弃 output() future 时若不设 kill_on_drop，
    // 卡住的 git 子进程会在后台继续运行并泄漏。
    cmd.args(args).current_dir(workspace).kill_on_drop(true);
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

fn parse_porcelain_z_with_status(raw: &str) -> Vec<(String, String, WorkspaceChangeKind)> {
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
        out.push((path.replace('\\', "/"), status.to_string(), kind));
    }
    out
}

/// 确定性 64 位 FNV-1a 摘要，用于进程内回合起始/结算基线指纹对比。
fn fnv1a_hash(chunks: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for chunk in chunks {
        for &b in *chunk {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

fn fingerprint_worktree_entry(path: &Path) -> u64 {
    use std::io::Read;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return fnv1a_hash(&[b"missing"]);
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_or_default(|p| p.to_string_lossy().into_owned());
        return fnv1a_hash(&[b"symlink:", target.as_bytes()]);
    }
    if !meta.file_type().is_file() {
        return fnv1a_hash(&[b"other"]);
    }
    const MAX_HASH_BYTES: u64 = 512 * 1024;
    if meta.len() > MAX_HASH_BYTES {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_nanos());
        return fnv1a_hash(&[b"large:", &meta.len().to_le_bytes(), &mtime.to_le_bytes()]);
    }
    let Ok(file) = std::fs::File::open(path) else {
        return fnv1a_hash(&[b"unreadable"]);
    };
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if std::io::Read::take(file, MAX_HASH_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return fnv1a_hash(&[b"read_err"]);
    }
    fnv1a_hash(&[b"file:", &bytes])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BaselineEntry {
    status: String,
    fingerprint: u64,
}

type GitBaseline = HashMap<String, BaselineEntry>;

const MAX_TRACKED_BASELINES: usize = 32;

#[derive(Default)]
struct BaselineStore {
    order: VecDeque<TurnId>,
    entries: HashMap<TurnId, Option<GitBaseline>>,
}

impl BaselineStore {
    fn insert(&mut self, turn_id: TurnId, snapshot: Option<GitBaseline>) {
        if !self.entries.contains_key(&turn_id) {
            self.order.push_back(turn_id);
        }
        self.entries.insert(turn_id, snapshot);
        while self.order.len() > MAX_TRACKED_BASELINES {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }

    fn take(&mut self, turn_id: &TurnId) -> Option<Option<GitBaseline>> {
        self.order.retain(|id| id != turn_id);
        self.entries.remove(turn_id)
    }

    fn remove(&mut self, turn_id: &TurnId) {
        self.take(turn_id);
    }
}

async fn capture_git_snapshot(
    workspace: &Path,
) -> Option<(Vec<(String, WorkspaceChangeKind)>, GitBaseline)> {
    let raw = run_git_bounded(workspace, &["status", "--porcelain=v1", "-z"]).await?;
    let parsed = parse_porcelain_z_with_status(&raw);
    let staged_paths: Vec<&str> = parsed
        .iter()
        .filter(|(_, st, _)| {
            let mut chars = st.chars();
            matches!(chars.next(), Some(c) if c != ' ' && c != '?')
        })
        .map(|(rel, _, _)| rel.as_str())
        .collect();
    let staged_diffs = if staged_paths.is_empty() {
        HashMap::new()
    } else {
        let mut args = vec!["diff", "--cached", "--no-color", "--"];
        args.extend(staged_paths);
        run_git_bounded(workspace, &args)
            .await
            .map_or_default(|d| split_batched_git_diff(&d, 64 * 1024))
    };
    let mut map = HashMap::with_capacity(parsed.len());
    let mut entries = Vec::with_capacity(parsed.len());
    for (rel, status, kind) in parsed {
        let wt_hash = fingerprint_worktree_entry(&workspace.join(&rel));
        let fingerprint = match staged_diffs.get(&rel) {
            Some(diff) => fnv1a_hash(&[&wt_hash.to_le_bytes(), b"|idx:", diff.as_bytes()]),
            None => wt_hash,
        };
        map.insert(
            rel.clone(),
            BaselineEntry {
                status,
                fingerprint,
            },
        );
        entries.push((rel, kind));
    }
    Some((entries, map))
}

fn diff_entries_against_baseline(
    current_entries: Vec<(String, WorkspaceChangeKind)>,
    current_map: &GitBaseline,
    baseline: Option<&GitBaseline>,
) -> Vec<(String, WorkspaceChangeKind)> {
    // 修复原因/依据:缺失基线或回合起始采集超时时，不能把工作区既有脏文件误归因给本轮。
    let Some(base) = baseline else {
        return Vec::new();
    };
    current_entries
        .into_iter()
        .filter(|(rel, _)| match (base.get(rel), current_map.get(rel)) {
            (Some(b), Some(c)) => b != c,
            (None, Some(_)) => true,
            _ => false,
        })
        .collect()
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

struct DeliverablesTurnListener {
    baselines: Arc<Mutex<BaselineStore>>,
}

#[async_trait]
impl SessionTurnListener for DeliverablesTurnListener {
    fn listener_id(&self) -> &str {
        "deliverables:baseline"
    }

    async fn on_turn_start(&self, turn_id: TurnId, workspace: &Path) {
        let snapshot = capture_git_snapshot(workspace).await.map(|(_, map)| map);
        self.baselines.lock().insert(turn_id, snapshot);
    }

    async fn on_turn_finish(&self, turn_id: TurnId) {
        self.baselines.lock().remove(&turn_id);
    }
}

struct DeliverablesTurnHook {
    cfg: DeliverablesConfig,
    presented: Arc<RwLock<HashSet<String>>>,
    baselines: Arc<Mutex<BaselineStore>>,
}

#[async_trait]
impl Hook for DeliverablesTurnHook {
    fn name(&self) -> &str {
        "deliverables:turn_settled"
    }

    fn description(&self) -> &str {
        "TurnSettled 时对照回合起始基线收集本轮新增/变更文件与 present 清单并发送 WorkspaceChanges 事件"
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

        let baseline = self.baselines.lock().take(turn_id).flatten();
        let status_entries = match capture_git_snapshot(workspace).await {
            Some((entries, current_map)) => {
                diff_entries_against_baseline(entries, &current_map, baseline.as_ref())
            }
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
    baselines: Arc<Mutex<BaselineStore>>,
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
                baselines: Arc::clone(&self.baselines),
            })],
            tools: vec![(
                PluginToolTrust::Builtin,
                Arc::new(PresentDeliverablesTool {
                    presented: Arc::clone(&self.presented),
                }),
            )],
            turn_listeners: vec![Arc::new(DeliverablesTurnListener {
                baselines: Arc::clone(&self.baselines),
            })],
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

    fn init_repo_with_commit(dir: &Path) {
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?} failed");
        }
        std::fs::write(dir.join("readme.txt"), "alpha\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?} failed");
        }
    }

    fn make_settled_event(tid: zhuye_protocol::TurnId, dir: &Path) -> HookEvent {
        HookEvent::TurnSettled {
            turn_id: tid,
            workspace: dir.to_path_buf(),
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
                workspace: dir.to_path_buf(),
                permission_mode: PermissionMode::Auto,
                approval_policy: None,
            },
        }
    }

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
        let baselines = Arc::new(Mutex::new(BaselineStore::default()));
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
            baselines,
        };
        let tid = zhuye_protocol::TurnId::new();
        let decision = hook
            .handle(&make_settled_event(tid, dir.path()))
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

    #[tokio::test]
    async fn read_only_turn_ignores_preexisting_dirty_files_and_detects_real_edits() {
        let dir = tempfile::tempdir().unwrap();
        init_repo_with_commit(dir.path());
        // 预存未跟踪文件与已修改跟踪文件。
        std::fs::write(dir.path().join("cap-live.txt"), "old\n").unwrap();
        std::fs::write(dir.path().join("readme.txt"), "alpha\nbeta\n").unwrap();

        let presented = Arc::new(RwLock::new(HashSet::new()));
        let baselines = Arc::new(Mutex::new(BaselineStore::default()));
        let listener = DeliverablesTurnListener {
            baselines: Arc::clone(&baselines),
        };
        let hook = DeliverablesTurnHook {
            cfg: DeliverablesConfig::default(),
            presented,
            baselines: Arc::clone(&baselines),
        };

        // 1. 只读回合：无新增变更，不应发射 WorkspaceChanges。
        let t_read = TurnId::new();
        listener.on_turn_start(t_read, dir.path()).await;
        let dec = hook
            .handle(&make_settled_event(t_read, dir.path()))
            .await
            .unwrap();
        assert!(matches!(dec, HookDecision::Allow), "只读回合不应误报改动");
        listener.on_turn_finish(t_read).await;

        // 2. 本轮新增一个文件并进一步编辑原本已脏的 readme.txt：两者都应上报，未变的 cap-live.txt 不应上报。
        let t_edit = TurnId::new();
        listener.on_turn_start(t_edit, dir.path()).await;
        std::fs::write(dir.path().join("new-turn.txt"), "created\n").unwrap();
        std::fs::write(dir.path().join("readme.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let dec_edit = hook
            .handle(&make_settled_event(t_edit, dir.path()))
            .await
            .unwrap();
        match dec_edit {
            HookDecision::EmitEvent(val) => {
                let EventMsg::WorkspaceChanges(ev) = serde_json::from_value(val).unwrap() else {
                    panic!("expected WorkspaceChanges");
                };
                let paths: Vec<&str> = ev.files.iter().map(|f| f.path.as_str()).collect();
                assert!(paths.contains(&"new-turn.txt"), "应包含新建文件: {paths:?}");
                assert!(
                    paths.contains(&"readme.txt"),
                    "应包含二次修改文件: {paths:?}"
                );
                assert!(
                    !paths.contains(&"cap-live.txt"),
                    "不应包含预存未动文件: {paths:?}"
                );
            }
            other => panic!("期望 EmitEvent，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_baseline_does_not_attribute_dirty_tree_to_turn() {
        let dir = tempfile::tempdir().unwrap();
        init_repo_with_commit(dir.path());
        std::fs::write(dir.path().join("dirty.txt"), "preexisting\n").unwrap();

        let hook = DeliverablesTurnHook {
            cfg: DeliverablesConfig::default(),
            presented: Arc::new(RwLock::new(HashSet::new())),
            baselines: Arc::new(Mutex::new(BaselineStore::default())),
        };
        let dec = hook
            .handle(&make_settled_event(TurnId::new(), dir.path()))
            .await
            .unwrap();
        assert!(
            matches!(dec, HookDecision::Allow),
            "无基线时不得把预存脏文件归因给本轮"
        );
    }
}
