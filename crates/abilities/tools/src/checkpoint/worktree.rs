//! Git worktree 会话状态与辅助函数。
//!
//! `EnterWorktreeTool` / `ExitWorktreeTool` 通过 `ToolContext` 与
//! `AgentConfig` 共享的 `Arc<RwLock<…>>` 热切换 workspace,并在
//! `SessionWorktreeState` 里记录原始路径以便退出时恢复。

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::tool::ToolError;

/// 单次 worktree 隔离会话的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWorktreeState {
    /// 进入 worktree 前的 workspace(通常是主仓库根或子目录)。
    pub original_workspace: PathBuf,
    /// `git worktree add` 创建的工作树路径。
    pub worktree_path: PathBuf,
    /// 临时分支名。
    pub branch: String,
}

/// 在 `cwd` 下执行 git 子命令,失败时映射为 `ToolError::Execution`。
pub fn run_git(cwd: &Path, args: &[&str]) -> Result<String, ToolError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| ToolError::Execution(format!("failed to spawn git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(ToolError::Execution(format!(
            "git {} failed (exit {}): {}{}",
            args.join(" "),
            output.status,
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" | stdout: {}", stdout.trim())
            }
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// 解析 git 仓库根目录。
pub fn git_root(cwd: &Path) -> Result<PathBuf, ToolError> {
    let root = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(root))
}

/// 当前 HEAD 的短 ref(用于默认 base)。
pub fn git_head_ref(cwd: &Path) -> Result<String, ToolError> {
    run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
}

/// 工作树是否有未提交变更(`git status --porcelain` 非空)。
pub fn worktree_dirty(path: &Path) -> Result<bool, ToolError> {
    let out = run_git(path, &["status", "--porcelain"])?;
    Ok(!out.trim().is_empty())
}

/// 生成分支名:优先用用户输入,否则 `zhuye/wt-{8 hex}`。
pub fn sanitize_branch_name(raw: Option<&str>) -> String {
    if let Some(name) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    format!("zhuye/wt-{}", &uuid::Uuid::new_v4().to_string()[..8])
}

/// 默认 worktree 目录:`{git_root}/.zhuye/worktrees/{branch_sanitized}`。
///
/// 修复原因/依据:此前直接将非字母数字字符折叠为 `-`,不同分支/任务名(如 `a/b` 与
/// `a-b`)会碰撞到同一路径;当发生清洗或存在分隔符时附加分支名 SHA-256 短摘要保持单射。
pub fn default_worktree_path(git_root: &Path, branch: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let slug = branch
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let slug = if slug.is_empty() { "wt".into() } else { slug };
    let needs_disambiguation =
        !branch.is_empty() && !branch.chars().all(|c| c.is_ascii_alphanumeric());
    let dir_name = if needs_disambiguation {
        let digest = Sha256::digest(branch.as_bytes());
        let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
        format!("{slug}-{suffix}")
    } else {
        slug
    };
    git_root.join(".zhuye").join("worktrees").join(dir_name)
}

/// 创建 worktree 并返回 `(worktree_path, branch)`。
pub fn create_worktree(
    git_root: &Path,
    branch: &str,
    worktree_path: &Path,
    base_ref: Option<&str>,
) -> Result<(), ToolError> {
    std::fs::create_dir_all(
        worktree_path
            .parent()
            .ok_or_else(|| ToolError::Execution("invalid worktree parent path".into()))?,
    )
    .map_err(|e| ToolError::Io(e.to_string()))?;

    let base = base_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD");
    run_git(
        git_root,
        &[
            "worktree",
            "add",
            "-b",
            branch,
            worktree_path
                .to_str()
                .ok_or_else(|| ToolError::Execution("worktree path is not valid UTF-8".into()))?,
            base,
        ],
    )?;
    Ok(())
}

/// 退出 worktree:`keep=false` 时强制清理 worktree 并删除分支;
/// `keep=true` 时仅断开 agent 关联,worktree 保留在磁盘上。
pub fn detach_worktree(
    git_root: &Path,
    state: &SessionWorktreeState,
    keep: bool,
) -> Result<(), ToolError> {
    if keep {
        return Ok(());
    }
    let _ = run_git(&state.worktree_path, &["reset", "--hard"]);
    let _ = run_git(&state.worktree_path, &["clean", "-fd"]);
    let path_str = state
        .worktree_path
        .to_str()
        .ok_or_else(|| ToolError::Execution("worktree path is not valid UTF-8".into()))?;
    run_git(git_root, &["worktree", "remove", "--force", path_str])?;
    let _ = run_git(git_root, &["branch", "-D", &state.branch]);
    Ok(())
}

/// 测试 / teardown 用:无论 `keep` 都删除 worktree。
pub fn remove_worktree(
    git_root: &Path,
    state: &SessionWorktreeState,
    keep: bool,
) -> Result<(), ToolError> {
    detach_worktree(git_root, state, keep)?;
    if keep {
        let path_str = state
            .worktree_path
            .to_str()
            .ok_or_else(|| ToolError::Execution("worktree path is not valid UTF-8".into()))?;
        run_git(git_root, &["worktree", "remove", path_str])?;
    }
    Ok(())
}

/// 工作树合并回主分支的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorktreeMergeStrategy {
    /// 保留合并提交（`git merge --no-ff --no-edit`）。
    #[default]
    MergeNoFf,
    /// 仅快进合并（`git merge --ff-only`）。
    FastForwardOnly,
    /// 压缩为单条提交（`git merge --squash` + `git commit`）。
    Squash,
}

/// 采集工作树相对于当前基准的分支提交 diff 与工作区未提交 diff。
pub fn worktree_diff(git_root: &Path, state: &SessionWorktreeState) -> Result<String, ToolError> {
    let range = format!("HEAD...{}", state.branch);
    let committed = run_git(git_root, &["diff", "--patch", &range]).unwrap_or_default();
    let (status, unstaged) = if state.worktree_path.exists() {
        (
            run_git(&state.worktree_path, &["status", "--short"]).unwrap_or_default(),
            run_git(&state.worktree_path, &["diff", "--patch"]).unwrap_or_default(),
        )
    } else {
        (String::new(), String::new())
    };
    let mut sections = Vec::new();
    if !committed.trim().is_empty() {
        sections.push(format!("=== branch diff ({range}) ===\n{committed}"));
    }
    if !status.trim().is_empty() {
        sections.push(format!("=== working tree status ===\n{status}"));
    }
    if !unstaged.trim().is_empty() {
        sections.push(format!("=== unstaged diff ===\n{unstaged}"));
    }
    Ok(sections.join("\n\n"))
}

/// 将干净已提交的工作树分支合并回主仓库当前分支；若 `cleanup_after = true` 则成功后自动回收 worktree 与临时分支。
pub fn worktree_merge(
    git_root: &Path,
    state: &SessionWorktreeState,
    strategy: WorktreeMergeStrategy,
    cleanup_after: bool,
) -> Result<String, ToolError> {
    // 修复原因/依据：合并前若 worker 工作树仍有未提交变更或主仓库脏状态，
    // 直接合并会丢弃未提交工作或导致冲突难以回滚，故显式 fail-closed 报错。
    if state.worktree_path.exists() && worktree_dirty(&state.worktree_path)? {
        return Err(ToolError::Execution(format!(
            "worktree '{}' has uncommitted changes; commit or discard before merge",
            state.worktree_path.display()
        )));
    }
    // 修复原因/依据：worktree 默认位于 `{git_root}/.zhuye/worktrees/`，未加到 `.gitignore` 时
    // `git status --porcelain` 会列出 `?? .zhuye/`；合并检查须忽略内部 `.zhuye/` 目录本身，
    // 但若 `.zhuye/worktrees/` 中仅是当前 worktree 状态仍放行，真实用户文件未提交则拒收。
    let root_status = run_git(git_root, &["status", "--porcelain"])?;
    let has_user_dirty = root_status.lines().any(|line| {
        let t = line.trim();
        if t.is_empty() {
            return false;
        }
        let path_part = t
            .split_once(char::is_whitespace)
            .map_or(t, |(_, p)| p.trim());
        !(path_part == ".zhuye"
            || path_part == ".zhuye/"
            || path_part.starts_with(".zhuye/")
            || path_part.starts_with(".zhuye\\"))
    });
    if has_user_dirty {
        return Err(ToolError::Execution(format!(
            "target repository '{}' has uncommitted changes; refusing dirty merge",
            git_root.display()
        )));
    }
    let out = match strategy {
        WorktreeMergeStrategy::MergeNoFf => {
            run_git(git_root, &["merge", "--no-ff", "--no-edit", &state.branch])?
        }
        WorktreeMergeStrategy::FastForwardOnly => {
            run_git(git_root, &["merge", "--ff-only", &state.branch])?
        }
        WorktreeMergeStrategy::Squash => {
            let squash_out = run_git(git_root, &["merge", "--squash", &state.branch])?;
            let staged = run_git(git_root, &["diff", "--cached", "--name-only"])?;
            if staged.trim().is_empty() {
                squash_out
            } else {
                let msg = format!("chore(worktree): merge {}", state.branch);
                run_git(git_root, &["commit", "-m", &msg])?
            }
        }
    };
    if cleanup_after && state.worktree_path.exists() {
        detach_worktree(git_root, state, false)?;
    } else if cleanup_after {
        let _ = run_git(git_root, &["branch", "-D", &state.branch]);
    }
    Ok(out)
}

// ── P2 git-worktree-auto: Coordinator 自动 worktree ─────────────────────

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug)]
struct CoordinatorEntry {
    state: SessionWorktreeState,
    materialized: bool,
}

/// Coordinator 模式下 per-task worktree 规划(stub:路径规划,可选真实 git)。
#[derive(Debug)]
pub struct WorktreeCoordinator {
    git_root: PathBuf,
    entries: Mutex<HashMap<String, CoordinatorEntry>>,
}

impl WorktreeCoordinator {
    pub fn new(git_root: impl Into<PathBuf>) -> Self {
        Self {
            git_root: git_root.into(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, CoordinatorEntry>> {
        // 修复原因/依据：锁毒化不应导致后续任务协调调用级联 panic；释放后仅读/写内存映射表，
        // 不变量不受其他线程在外部 git 步骤中的 panic 破坏。
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 为 worker task 确保 worktree;`create_git=false` 时仅返回规划路径。
    pub fn ensure_for_task(
        &self,
        task_id: &str,
        create_git: bool,
    ) -> Result<SessionWorktreeState, ToolError> {
        // 修复原因/依据：避免持 std::sync::Mutex 执行外部 git 子进程 I/O 阻塞其他任务的查询与操作。
        let pending_state = {
            let g = self.lock_entries();
            if let Some(existing) = g.get(task_id) {
                if !create_git || (existing.materialized && existing.state.worktree_path.exists()) {
                    return Ok(existing.state.clone());
                }
                // 修复原因/依据:此前 `create_git=false` 的规划条目会缓存并在后续
                // `create_git=true` 时直接命中返回,跳过真实 git worktree 创建。
                existing.state.clone()
            } else {
                let branch = format!("zhuye/task-{task_id}");
                let worktree_path = default_worktree_path(&self.git_root, &branch);
                SessionWorktreeState {
                    original_workspace: self.git_root.clone(),
                    worktree_path,
                    branch,
                }
            }
        };
        if create_git && !pending_state.worktree_path.exists() {
            create_worktree(
                &self.git_root,
                &pending_state.branch,
                &pending_state.worktree_path,
                None,
            )?;
        }
        let mut g = self.lock_entries();
        if let Some(existing) = g.get_mut(task_id) {
            if create_git {
                existing.materialized = true;
            }
            return Ok(existing.state.clone());
        }
        g.insert(
            task_id.to_string(),
            CoordinatorEntry {
                state: pending_state.clone(),
                materialized: create_git,
            },
        );
        Ok(pending_state)
    }

    pub fn remove_task(&self, task_id: &str, keep: bool) -> Result<bool, ToolError> {
        let entry = self.lock_entries().remove(task_id);
        if let Some(entry) = entry {
            if entry.state.worktree_path.exists() {
                detach_worktree(&self.git_root, &entry.state, keep)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// 查询指定任务的 worktree 状态快照（不触发创建）。
    pub fn get_task(&self, task_id: &str) -> Option<SessionWorktreeState> {
        self.lock_entries().get(task_id).map(|e| e.state.clone())
    }

    /// 采集指定任务对应工作树的 diff 报告。
    pub fn diff_task(&self, task_id: &str) -> Result<String, ToolError> {
        let state = self.get_task(task_id).ok_or_else(|| {
            ToolError::Execution(format!("worktree task '{task_id}' not registered"))
        })?;
        worktree_diff(&self.git_root, &state)
    }

    /// 按策略把指定任务工作树分支合并回主仓库；可选在合并成功后清理临时工作树。
    pub fn merge_task(
        &self,
        task_id: &str,
        strategy: WorktreeMergeStrategy,
        cleanup_after: bool,
    ) -> Result<String, ToolError> {
        let state = self.get_task(task_id).ok_or_else(|| {
            ToolError::Execution(format!("worktree task '{task_id}' not registered"))
        })?;
        let out = worktree_merge(&self.git_root, &state, strategy, cleanup_after)?;
        if cleanup_after {
            self.lock_entries().remove(task_id);
        }
        Ok(out)
    }

    /// 仅当工作树干净无未提交变更时清理并移除任务条目的工作树；脏工作树保留现场返回 `false`。
    pub fn cleanup_task_if_clean(&self, task_id: &str) -> Result<bool, ToolError> {
        let Some(entry_state) = self
            .lock_entries()
            .get(task_id)
            .map(|e| (e.state.clone(), e.materialized))
        else {
            return Ok(false);
        };
        let (state, materialized) = entry_state;
        if materialized && state.worktree_path.exists() && worktree_dirty(&state.worktree_path)? {
            return Ok(false);
        }
        self.lock_entries().remove(task_id);
        if materialized && state.worktree_path.exists() {
            detach_worktree(&self.git_root, &state, false)?;
        }
        Ok(true)
    }

    /// 批量清理当前规划表中所有干净且无未提交修改的 worktree，返回实际回收数量。
    pub fn cleanup_clean_tasks(&self) -> usize {
        let ids: Vec<String> = self.lock_entries().keys().cloned().collect();
        let mut cleaned = 0usize;
        for id in ids {
            if matches!(self.cleanup_task_if_clean(&id), Ok(true)) {
                cleaned += 1;
            }
        }
        cleaned
    }

    pub fn list(&self) -> Vec<SessionWorktreeState> {
        let mut v: Vec<_> = self
            .lock_entries()
            .values()
            .map(|e| e.state.clone())
            .collect();
        v.sort_by(|a, b| a.branch.cmp(&b.branch));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command as StdCommand;

    fn init_git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init"]).expect("git init");
        run_git(dir, &["config", "user.email", "test@example.com"]).unwrap();
        run_git(dir, &["config", "user.name", "test"]).unwrap();
        fs::write(dir.join("README.md"), "hello").unwrap();
        run_git(dir, &["add", "README.md"]).unwrap();
        run_git(dir, &["commit", "-m", "init"]).unwrap();
    }

    #[test]
    fn sanitize_branch_name_defaults_to_zhuye_prefix() {
        let name = sanitize_branch_name(None);
        assert!(name.starts_with("zhuye/wt-"));
    }

    #[test]
    fn default_worktree_path_uses_zhuye_subdir() {
        let root = PathBuf::from("/tmp/repo");
        let p = default_worktree_path(&root, "feature/foo");
        assert!(p.starts_with(root.join(".zhuye/worktrees")));
    }

    #[test]
    fn create_and_remove_worktree_roundtrip() {
        let dir = std::env::temp_dir().join(format!("zhuye_wt_test_{}", uuid::Uuid::new_v4()));
        if dir.exists() {
            fs::remove_dir_all(&dir).ok();
        }
        init_git_repo(&dir);
        let root = git_root(&dir).unwrap();
        let branch = "zhuye/test-branch";
        let wt_path = default_worktree_path(&root, branch);
        create_worktree(&root, branch, &wt_path, None).unwrap();
        assert!(wt_path.join("README.md").exists());

        let state = SessionWorktreeState {
            original_workspace: dir.clone(),
            worktree_path: wt_path.clone(),
            branch: branch.to_string(),
        };
        remove_worktree(&root, &state, true).unwrap();
        assert!(!wt_path.exists());

        let _ = StdCommand::new("rm").arg("-rf").arg(&dir).status();
    }

    #[test]
    fn coordinator_plans_path_without_git() {
        let dir = std::env::temp_dir().join(format!("zhuye_wt_coord_{}", uuid::Uuid::new_v4()));
        init_git_repo(&dir);
        let root = git_root(&dir).unwrap();
        let c = WorktreeCoordinator::new(root.clone());
        let state = c.ensure_for_task("99", false).unwrap();
        assert!(state.branch.contains("99"));
        assert!(
            state
                .worktree_path
                .starts_with(root.join(".zhuye/worktrees"))
        );
        assert!(!state.worktree_path.exists());

        // 先 plan(false) 再 materialize(true) 时必须创建真实工作树目录。
        let materialized = c.ensure_for_task("99", true).unwrap();
        assert_eq!(materialized.worktree_path, state.worktree_path);
        assert!(materialized.worktree_path.exists());

        // 不同分隔符的任务 id 不得映射到同一目录。
        let p_slash = c.ensure_for_task("a/b", false).unwrap().worktree_path;
        let p_dash = c.ensure_for_task("a-b", false).unwrap().worktree_path;
        assert_ne!(p_slash, p_dash);

        let _ = StdCommand::new("rm").arg("-rf").arg(&dir).status();
    }

    #[test]
    fn coordinator_diff_merge_and_cleanup_clean_lifecycle() {
        let dir = std::env::temp_dir().join(format!("zhuye_wt_merge_{}", uuid::Uuid::new_v4()));
        init_git_repo(&dir);
        let root = git_root(&dir).unwrap();
        let coord = WorktreeCoordinator::new(root.clone());

        // 1. 干净未修改的 worktree 允许被 cleanup_task_if_clean 回收，防泄漏
        let clean = coord.ensure_for_task("clean-1", true).unwrap();
        assert!(clean.worktree_path.exists());
        assert!(coord.cleanup_task_if_clean("clean-1").unwrap());
        assert!(!clean.worktree_path.exists());

        // 2. 存在未提交改动时 cleanup_task_if_clean 保现场拒绝删除；提交后允许 diff + squash 合并回收
        let work = coord.ensure_for_task("feat-1", true).unwrap();
        fs::write(work.worktree_path.join("feature.txt"), "new-feature\n").unwrap();
        assert!(
            !coord.cleanup_task_if_clean("feat-1").unwrap(),
            "有未提交改动的工作树不得静默清理"
        );
        assert!(
            coord
                .merge_task("feat-1", WorktreeMergeStrategy::Squash, true)
                .is_err(),
            "存在未提交改动时禁止 merge"
        );

        run_git(&work.worktree_path, &["add", "feature.txt"]).unwrap();
        run_git(&work.worktree_path, &["commit", "-m", "feat: add file"]).unwrap();

        let diff = coord.diff_task("feat-1").unwrap();
        assert!(diff.contains("feature.txt"), "diff={diff}");
        assert!(diff.contains("new-feature"), "diff={diff}");

        coord
            .merge_task("feat-1", WorktreeMergeStrategy::Squash, true)
            .expect("squash merge succeeds");
        assert!(root.join("feature.txt").exists());
        assert!(!work.worktree_path.exists(), "合并后工作树应已自动回收");

        let _ = StdCommand::new("rm").arg("-rf").arg(&dir).status();
    }
}
