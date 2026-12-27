//! `PathSandbox` —— 路径沙箱(对齐主流 harness 的 workspace-write 取舍)。
//!
//! - **读**:全盘可读(相对路径仍以 workspace 为基)。编译 / 分析常需读
//!   系统头与依赖,限制读会大面积破坏可用性;仅拒绝用户主目录下的
//!   凭证路径(SSH 密钥 / 钥匙串 / 云凭证等,与 OS 沙箱同口径)。
//! - **写 / 改 / 删**:允许根 = workspace ∪ 额外可写目录(`writable_dirs`)
//!   ∪ `/tmp` ∪ `$TMPDIR`;根内的 `.git` / `.agents` / `.aws` 任意层,
//!   以及 `.zhuye` 之下的提权面子集(config / sessions / cron 等,
//!   见 [`PROTECTED_ZHUYE_CHILDREN`] denylist)
//!   元数据目录保持只读(读不受影响)—— 改 hook / 配置是常见提权面。
//! - [`resolve_sandbox_path`](旧的工作区墙)保留给 LSP 等仍按工作区
//!   收敛的集成。
//!
//! 详见 `docs/specs/tools-and-hooks.md §8.1`。

use std::path::{Component, Path, PathBuf};

use tracing::warn;

use zhuye_protocol::ReviewDecision;
use zhuye_sandbox::{
    DEFAULT_PROTECTED_ENTRIES, PROTECTED_ZHUYE_CHILDREN, SENSITIVE_READ_SUFFIXES, candidate_homes,
};

use crate::tool::ToolError;

mod safe_file;
mod safe_write;
pub use safe_file::{PinnedFile, open_append, open_readonly};
pub(crate) use safe_write::PinnedWrite;

/// 将已脱敏的工具文本保存在工作区内，供模型使用 read 工具按需读回。
///
/// 路径逐级固定并拒绝符号链接，避免工作区目录被替换时写到其他位置。
#[cfg(unix)]
pub fn write_spill_text(workspace: &Path, text: &str) -> std::io::Result<std::path::PathBuf> {
    let root = std::fs::canonicalize(workspace)?;
    let path = root
        .join(".zhuye")
        .join("spill")
        .join(format!("tool-{}.txt", uuid::Uuid::new_v4()));
    PinnedWrite::prepare(&path)?.create_private(text.as_bytes())?;
    Ok(path)
}

/// 尚无可验证的私有文件创建方式时，拒绝写出并让调用方报告失败。
#[cfg(not(unix))]
pub fn write_spill_text(_: &Path, _: &str) -> std::io::Result<std::path::PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "private spill is unavailable on this platform",
    ))
}

/// `abs` 落在某个用户主目录的凭证后缀下 → Some(该后缀)。
pub(crate) fn sensitive_read_match(abs: &Path) -> Option<String> {
    for home in candidate_homes() {
        if abs.starts_with(&home) {
            for suffix in SENSITIVE_READ_SUFFIXES {
                if abs.starts_with(home.join(suffix)) {
                    return Some(suffix.to_string());
                }
            }
        }
    }
    None
}

/// 读路径解析:全盘可读,相对路径以 `workspace` 为基。
///
/// 与旧 [`resolve_sandbox_path`] 的差别:不再要求路径落在 workspace 内
/// (对齐主流 harness 的「全盘只读」),但凭证路径拒绝。文件不存在仍是 `Io`
/// (与旧行为一致,调用方靠 open 报错)。
pub fn resolve_readable_path(workspace: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let abs_workspace = workspace
        .canonicalize()
        .map_err(|e| ToolError::Io(e.to_string()))?;
    let abs_path = if path.is_absolute() {
        path.canonicalize()
            .map_err(|e| ToolError::Io(e.to_string()))?
    } else {
        abs_workspace
            .join(path)
            .canonicalize()
            .map_err(|e| ToolError::Io(e.to_string()))?
    };
    if let Some(suffix) = sensitive_read_match(&abs_path) {
        warn!(path = %abs_path.display(), "read: 凭证路径拒绝");
        return Err(ToolError::PermissionDenied {
            reason: format!(
                "拒绝读取敏感凭证路径 ~/{suffix}(SSH 密钥 / 云凭证 / 钥匙串等,\
                 与 OS 沙箱同口径)"
            ),
        });
    }
    Ok(abs_path)
}

/// 把**目录类**路径参数(grep / glob 的 `path`)解析为可读搜索根。
///
/// 与 [`resolve_readable_path`] 的差别只在错误信息:这里的调用场景是
/// "搜索根目录",路径不存在 / 不是目录时应给出可操作的提示,而不是裸
/// Io 错误。默认根(workspace,不传 `path`)不走本函数。
pub fn resolve_readable_dir(workspace: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let resolved = resolve_readable_path(workspace, path).map_err(|e| match e {
        // 规范化失败几乎总是"不存在",给搜索场景一句人话。
        ToolError::Io(_) => ToolError::InvalidArgs {
            message: format!(
                "path 不存在或无法访问: {} (相对 workspace 或任意绝对路径)",
                path.display()
            ),
        },
        other => other,
    })?;
    if !resolved.is_dir() {
        return Err(ToolError::InvalidArgs {
            message: format!("path 不是目录: {}", path.display()),
        });
    }
    Ok(resolved)
}

/// 逐组件解析成绝对路径,允许末尾若干组件不存在(新建文件场景)。
///
/// 已存在的组件或符号链接随时 canonicalize:符号链接一旦指向允许根之外,
/// 后续 `starts_with` 判定立即失败,防止「先建链接再写」逃逸;悬空符号链接
/// 或规范化失败一律 fail-closed 返回错误。绝对路径的 `RootDir` 分量会重置
/// 累积路径,与相对路径同一套循环处理。
fn resolve_components(base: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let mut final_path = base.to_path_buf();
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                final_path.pop();
                continue;
            }
            Component::Prefix(_) => {
                // Windows 盘符前缀单独出现时暂不访问磁盘，等待后续 RootDir 拼齐再规范化。
                final_path.push(component);
                continue;
            }
            Component::RootDir | Component::Normal(_) => {
                final_path.push(component);
            }
        }
        // 修复原因/依据：exists() 会跟随符号链接并把悬空软链误判为不存在，
        // 改用 symlink_metadata() 以检出悬空/循环软链并在 canonicalize 失败时 fail-closed 拒绝。
        match std::fs::symlink_metadata(&final_path) {
            Ok(_) => {
                final_path =
                    final_path
                        .canonicalize()
                        .map_err(|e| ToolError::PermissionDenied {
                            reason: format!(
                                "拒绝写入无法解析的路径或悬空符号链接 {}: {e}",
                                final_path.display()
                            ),
                        })?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 组件尚不存在（新建文件场景），保持原样供后续写根前缀检查。
            }
            Err(e) => {
                return Err(ToolError::PermissionDenied {
                    reason: format!("拒绝写入无法检查元数据的路径 {}: {e}", final_path.display()),
                });
            }
        }
    }
    Ok(final_path)
}

/// 写允许根(全部规范化):workspace ∪ 额外可写目录 ∪ `/tmp` ∪ `/var/tmp`
/// ∪ `$TMPDIR`。macOS 上 `/tmp` 是符号链接,规范化后为 `/private/tmp`,
/// 与经符号链接解析的写入路径同根比较。
fn writable_roots(workspace: &Path, extra_writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = vec![workspace.to_path_buf()];
    roots.extend(extra_writable.iter().cloned());
    #[cfg(unix)]
    {
        roots.push(PathBuf::from("/tmp"));
        roots.push(PathBuf::from("/var/tmp"));
    }
    roots.push(std::env::temp_dir());
    let mut roots: Vec<PathBuf> = roots
        .into_iter()
        .map(|r| r.canonicalize().unwrap_or(r))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// 写路径分类结果(供写类工具走「越界 → 强制审批」的两段式流程)。
pub(crate) enum WritablePathDecision {
    /// 落在写根内:直接放行,携带解析后的绝对路径。
    Allow(PathBuf),
    /// 落在写根之外(非提权面):调用方经审批门强制询问后放行或拒绝。
    AskApproval(PathBuf),
}

/// 写 / 改 / 删路径分类:写根内 → [`WritablePathDecision::Allow`];
/// 写根之外(非提权面)→ [`WritablePathDecision::AskApproval`] —— 调用方
/// (写类工具)应当经审批门强制询问(同类 agent 的 alwaysAsk 口径:
/// 「写到工作区外」是一次高危人工确认,不设路径硬墙);提权面(`.git` / `.agents` /
/// `.aws` 任意层分量,或 `.zhuye` 提权子项 [`PROTECTED_ZHUYE_CHILDREN`])
/// → `Err`(硬拒,不提供审批通道 —— 改 hook / 配置是提权面,不是「多问
/// 一句」能覆盖的风险)。
pub(crate) fn classify_writable_path_with_git(
    workspace: &Path,
    extra_writable: &[PathBuf],
    path: &Path,
    allow_git_write: bool,
) -> Result<WritablePathDecision, ToolError> {
    let canonical_workspace = workspace
        .canonicalize()
        .map_err(|e| ToolError::Io(e.to_string()))?;
    let final_path = resolve_components(&canonical_workspace, path)?;
    if let Some(component) = find_protected_component_with_git(&final_path, allow_git_write) {
        warn!(
            path = %final_path.display(),
            "write: 工作区元数据目录拒绝写入"
        );
        return Err(ToolError::PermissionDenied {
            reason: format!(
                "拒绝写入工作区元数据目录 {component}\
                 (.git/.zhuye/.agents/.aws 保持只读;读不受影响)"
            ),
        });
    }
    let roots = writable_roots(&canonical_workspace, extra_writable);
    if roots.iter().any(|root| final_path.starts_with(root)) {
        Ok(WritablePathDecision::Allow(final_path))
    } else {
        warn!(
            path = %path.display(),
            resolved = %final_path.display(),
            "write: path escapes writable roots"
        );
        Ok(WritablePathDecision::AskApproval(final_path))
    }
}

/// 写 / 改 / 删路径解析(不带审批通道的保守形态)。
///
/// 最终路径(含尚不存在的新建文件)必须落在 [`writable_roots`] 之内,
/// 否则 `PathEscape`;路径任意一层是 `.git` / `.agents` / `.aws` 分量,
/// 或落在 `.zhuye` 的提权子项([`PROTECTED_ZHUYE_CHILDREN`])之下则拒绝
/// (读不受影响)。文件不存在不报错,由调用方的打开 / 创建步骤自行处理。
///
/// 写类工具(write / edit / delete_file / notebook_edit)请改用
/// [`resolve_writable_path_with_approval`] —— 越界走强制审批而非硬拒。
pub fn resolve_writable_path(
    workspace: &Path,
    extra_writable: &[PathBuf],
    path: &Path,
) -> Result<PathBuf, ToolError> {
    match classify_writable_path_with_git(workspace, extra_writable, path, false)? {
        WritablePathDecision::Allow(final_path) => Ok(final_path),
        // 未接入审批流的调用方保持旧行为:越界一律 PathEscape 硬拒。
        WritablePathDecision::AskApproval(_) => Err(ToolError::PathEscape {
            path: path.to_path_buf(),
        }),
    }
}

/// 写类工具统一入口:分类 → 越界经审批门**强制询问** → 放行或结构化拒绝。
///
/// 对齐主流 harness 的「审批管危险操作、不设路径硬墙」:workspace 写根
/// 之外的写入不再直接 `PathEscape`,而是弹一次人工确认(never-auto,
/// 见 `ApprovalGate::ask_tool_forced`)。`ctx.approval` 为 `None`
/// (headless / 单次调用测试)时保持旧行为:越界返回 `PathEscape` 硬拒,
/// 不主动询问。
pub(crate) async fn resolve_writable_path_with_approval(
    ctx: &crate::tool::ToolContext,
    tool_name: &str,
    args: &serde_json::Value,
    path: &Path,
) -> Result<PathBuf, ToolError> {
    // 队列经 `ToolAuthorizer` 完成执行前预授权时直接消费规范化路径，避免工具体内二次重入审批门。
    if let Some(pre) = &ctx.preauthorized_write
        && Path::new(&pre.raw_path) == path
    {
        return Ok(pre.resolved_path.clone());
    }
    let workspace = ctx.workspace_path();
    match classify_writable_path_with_git(
        &workspace,
        &ctx.os_sandbox_writable,
        path,
        ctx.allow_git_write.unwrap_or(false),
    )? {
        WritablePathDecision::Allow(resolved) => Ok(resolved),
        WritablePathDecision::AskApproval(resolved) => {
            // 修复字条:子代理作用域内越界写保持 PathEscape 硬拒,不走强制
            // 审批 —— ask_tool_forced 对权限规则短路放行(RuleMatch::Allow
            // → Approve),父级配置里的 `tool = "write" action = "allow"` 会
            // 把强制询问静默直通,写入直达子代理沙箱外的真实文件系统
            // (曾致 CI 的 test_子代理继承父级放行但仍受沙箱边界限制 失败,
            // 写入实际打到 /etc/hosts)。不变式:父级允许只扩大审批面,
            // 不扩大子代理的文件系统沙箱。
            if ctx.subagent_scope {
                warn!(
                    path = %resolved.display(),
                    "write: subagent scope rejects path outside writable roots (hard boundary)"
                );
                return Err(ToolError::PathEscape {
                    path: path.to_path_buf(),
                });
            }
            let Some(gate) = ctx.approval.as_ref() else {
                return Err(ToolError::PathEscape {
                    path: path.to_path_buf(),
                });
            };
            // 直接调用路径（单元测试等）同样传入规范化展开的资源集合，与队列侧同口径。
            let raw_str = path.to_string_lossy();
            let expanded = crate::queue::permission_resources(
                Some(crate::tool::PermissionTarget::Path(raw_str.as_ref())),
                &workspace,
            );
            let refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
            // 风险档取 Medium:单个文件写入本身可控;「必须人工确认」由
            // 强制询问语义保证,不靠 High 档(High 会连带跳过「本会话
            // 允许」记忆,让审批卡上的「始终允许本会话」失效)。
            match gate
                .ask_tool_forced_with_resources(
                    tool_name,
                    args,
                    zhuye_protocol::RiskLevel::Medium,
                    &ctx.cancel,
                    &refs,
                )
                .await
            {
                ReviewDecision::Approve => Ok(resolved),
                ReviewDecision::ApproveForSession => {
                    // 「本会话始终允许」:登记会话放行,后续同工具的越界写
                    // 免重复询问(gate 的强制询问分支会查会话放行集)。
                    gate.allow_for_session(tool_name);
                    Ok(resolved)
                }
                // RejectForSession 在这里**不**登记会话级拒绝:强制询问只
                // 针对「这一次越界写」,登记成工具级拒绝会连带封掉写根内的
                // 正常写入( disproportionate)。
                ReviewDecision::Deny { reason } | ReviewDecision::RejectForSession { reason } => {
                    warn!(
                        path = %resolved.display(),
                        "write: 用户拒绝写入工作区外路径"
                    );
                    Err(ToolError::PermissionDenied {
                        reason: format!("用户拒绝写入工作区外路径 {}: {reason}", path.display()),
                    })
                }
                ReviewDecision::ApproveEdited { .. } => Err(ToolError::PermissionDenied {
                    reason: format!(
                        "路径写入审批仅支持批准或拒绝，无法在工具体内修订参数: {}",
                        path.display()
                    ),
                }),
            }
        }
    }
}

/// 找出路径中受写保护的元数据分量。
///
/// `.git` / `.agents` / `.aws` 出现在任意一层即拒绝;`.zhuye` 例外 ——
/// 其下的 `worktrees` 子树(side-channel / worktree 任务的工作目录)与
/// `plan` 子树(PlanWrite 草稿)是引擎托管的合法写入目标,不是「改了
/// 就能借宿主身份提权」的元数据,放行。
fn find_protected_component_with_git(final_path: &Path, allow_git_write: bool) -> Option<String> {
    let names: Vec<String> = final_path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for (idx, name) in names.iter().enumerate() {
        // 统一按 ASCII 小写比较，防止 APFS/NTFS 大小写不敏感文件系统上的 `.GIT`/`.ZHUYE` 绕过。
        let lower = name.to_ascii_lowercase();
        if lower != ".zhuye" {
            // `.git` / `.agents` / `.aws` 任意一层出现即拒绝(提权面)。
            // 显式放行 `allow_git_write` 时仅跳过 `.git`，`.agents` / `.aws` 仍硬拒。
            if DEFAULT_PROTECTED_ENTRIES.contains(&lower.as_str())
                && !(allow_git_write && lower == ".git")
            {
                return Some(name.clone());
            }
            continue;
        }
        // `.zhuye` 反转为 denylist:只保护明确的提权面(配置 / 权限 /
        // 会话历史 / 计划任务等),其余子树(spill / plan / worktrees /
        // uploads 等引擎托管的工作数据)放行。枚举式豁免(worktrees /
        // plan)已被证伪 —— spill(v1.11)是第三个被误伤的引擎写入点,
        // 与其追着新工作目录打补丁,不如把保护面收敛到真正的提权清单。
        if let Some(next) = names.get(idx + 1) {
            if PROTECTED_ZHUYE_CHILDREN
                .iter()
                .any(|child| child.eq_ignore_ascii_case(next))
            {
                return Some(format!("{name}/{next}"));
            }
        }
    }
    None
}

/// 把 `path` 解析到 `workspace` 下,确保结果位于 workspace 内。
/// 若越界则返回 `ToolError::PathEscape`。
///
/// 旧的工作区墙,保留给仍按工作区收敛的集成(LSP 等);文件类工具已
/// 迁移到 [`resolve_readable_path`] / [`resolve_writable_path`]。
pub fn resolve_sandbox_path(workspace: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let abs_workspace = workspace
        .canonicalize()
        .map_err(|e| ToolError::Io(e.to_string()))?;
    let abs_path = if path.is_absolute() {
        path.canonicalize()
            .map_err(|e| ToolError::Io(e.to_string()))?
    } else {
        abs_workspace
            .join(path)
            .canonicalize()
            .map_err(|e| ToolError::Io(e.to_string()))?
    };
    if !abs_path.starts_with(&abs_workspace) {
        return Err(ToolError::PathEscape {
            path: path.to_path_buf(),
        });
    }
    Ok(abs_path)
}

/// 把**目录类**路径参数(grep / glob 的 `path`)解析到 workspace 内。
///
/// 0.6:grep 与 glob 的 `path` 参数此前直接喂给 `WalkBuilder::new(root)`,
/// 没有任何 workspace 包含校验 —— `{"pattern": "x", "path": "/"}` 会遍历
/// 整个文件系统,并把匹配行内容(含绝对路径)吐给模型。`read` 虽然还会拒读
/// 这些路径,但内容已经在工具输出里泄露了。
///
/// 与 [`resolve_sandbox_path`] 的差别只在错误信息:这里的调用场景是"搜索
/// 根目录",路径不存在 / 不是目录时应给出可操作的提示,而不是裸 Io 错误。
pub fn resolve_sandbox_dir(workspace: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let resolved = resolve_sandbox_path(workspace, path).map_err(|e| match e {
        ToolError::PathEscape { .. } => e,
        // 规范化失败几乎总是"不存在",给搜索场景一句人话。
        ToolError::Io(_) => ToolError::InvalidArgs {
            message: format!(
                "path 不存在或无法访问: {} (相对 workspace 或 workspace 内的绝对路径)",
                path.display()
            ),
        },
        other => other,
    })?;
    if !resolved.is_dir() {
        return Err(ToolError::InvalidArgs {
            message: format!("path 不是目录: {}", path.display()),
        });
    }
    Ok(resolved)
}

/// 把 workspace 内的绝对路径转成相对 workspace 的显示路径。
///
/// 0.6:grep / glob 的输出此前用 `entry.path().display()`,对 workspace 根
/// 启动的搜索会给出冗长的绝对路径(每一行都带一遍),既烧 token 又不便读。
/// 转不成相对路径时(符号链接指向 workspace 外等)原样返回绝对路径。
pub fn display_path_relative(path: &Path, workspace: &Path) -> String {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    abs.strip_prefix(&workspace)
        .unwrap_or(&abs)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn setup() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zhuye_sandbox_test_{}_{}", std::process::id(), n));
        if dir.exists() {
            fs::remove_dir_all(&dir).ok();
        }
        let inner = dir.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("a.txt"), "hello").unwrap();
        inner
    }

    fn teardown(inner: &Path) {
        let _ = fs::remove_dir_all(inner.parent().unwrap());
    }

    #[test]
    fn relative_path_under_workspace_ok() {
        let inner = setup();
        let canonical_inner = inner.canonicalize().unwrap();
        let resolved = resolve_sandbox_path(&inner, Path::new("a.txt")).unwrap();
        assert!(resolved.starts_with(&canonical_inner));
        teardown(&inner);
    }

    #[test]
    fn absolute_path_under_workspace_ok() {
        let inner = setup();
        let abs = inner.join("a.txt");
        let resolved = resolve_sandbox_path(&inner, &abs).unwrap();
        assert_eq!(resolved, abs.canonicalize().unwrap());
        teardown(&inner);
    }

    #[test]
    fn path_escape_returns_error() {
        let inner = setup();
        // 使用一个不在 inner 内的路径。
        let result = resolve_sandbox_path(&inner, Path::new("../etc/passwd"));
        // 可能是 PathEscape(canonicalize 失败或越界)或 Io(文件不存在) —
        // 两者都视为不安全信号,可接受。
        assert!(result.is_err());
        teardown(&inner);
    }

    #[test]
    fn missing_file_returns_io_error() {
        let inner = setup();
        let result = resolve_sandbox_path(&inner, Path::new("missing.txt"));
        assert!(matches!(result, Err(ToolError::Io(_))));
        teardown(&inner);
    }

    // ── workspace-write 口径:读全盘,写限根 ─────────────────────────

    #[test]
    fn readable_path_outside_workspace_ok() {
        let inner = setup();
        // 系统文件在 workspace 外,读应放行(编译 / 分析需要)。
        let resolved = resolve_readable_path(&inner, Path::new("/etc/hosts"));
        assert!(resolved.is_ok() || matches!(resolved, Err(ToolError::Io(_))));
        if let Ok(abs) = resolved {
            assert!(abs.starts_with("/etc") || abs.starts_with("/private/etc"));
        }
        teardown(&inner);
    }

    #[test]
    fn readable_credential_path_denied() {
        let inner = setup();
        // $HOME/.ssh 是凭证目录:直接以该目录为读目标(存在即触发,
        // 不依赖某个具体的密钥文件存在)。
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("测试需要 HOME 或 USERPROFILE");
        let ssh_dir = Path::new(&home).join(".ssh");
        if ssh_dir.is_dir() {
            let result = resolve_readable_path(&inner, &ssh_dir);
            assert!(
                matches!(result, Err(ToolError::PermissionDenied { .. })),
                "凭证路径必须拒绝: {result:?}"
            );
        }
        teardown(&inner);
    }

    /// 写根之外的探针目录(temp 自身是写根,负例必须用 $HOME)。
    fn probe_outside_roots(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("测试需要 HOME 或 USERPROFILE");
        let dir = Path::new(&home).join(format!(
            ".zhuye_sb_unit_probe_{}_{}",
            tag,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writable_extra_dir_ok_and_outside_denied() {
        let inner = setup();
        let outside = inner.parent().unwrap().join("extra-writable");
        fs::create_dir_all(&outside).unwrap();

        // 附加可写目录内的文件:允许(含尚不存在的新建路径)。
        let target = outside.join("new.txt");
        let resolved =
            resolve_writable_path(&inner, std::slice::from_ref(&outside), &target).unwrap();
        assert!(resolved.starts_with(outside.canonicalize().unwrap()));

        // $HOME 下不在任何允许根内:拒绝。
        let probe = probe_outside_roots("extra");
        let elsewhere = probe.join("f.txt");
        assert!(matches!(
            resolve_writable_path(&inner, &[outside], Path::new(&elsewhere)),
            Err(ToolError::PathEscape { .. })
        ));
        let _ = fs::remove_dir_all(&probe);

        // 相对路径仍以 workspace 为基,workspace 内允许。
        assert!(resolve_writable_path(&inner, &[], Path::new("src/new.rs")).is_ok());
        teardown(&inner);
    }

    #[test]
    fn writable_tmp_ok() {
        let inner = setup();
        let target = std::env::temp_dir().join("zhuye_write_probe.txt");
        assert!(resolve_writable_path(&inner, &[], &target).is_ok());
        teardown(&inner);
    }

    #[test]
    fn writable_git_and_workspace_meta_denied_but_readable_ok() {
        let inner = setup();
        let git_dir = inner.join(".git");
        fs::create_dir_all(git_dir.join("hooks")).unwrap();

        // 写 .git/hooks:拒绝(提权面),读 .git/config:放行。
        assert!(matches!(
            resolve_writable_path(&inner, &[], Path::new(".git/hooks/pre-commit")),
            Err(ToolError::PermissionDenied { .. })
        ));
        assert!(resolve_readable_path(&inner, Path::new(".git")).is_ok());

        // 绝对路径与嵌套分量同样拦。
        let abs = git_dir.canonicalize().unwrap().join("config");
        assert!(matches!(
            resolve_writable_path(&inner, &[], &abs),
            Err(ToolError::PermissionDenied { .. })
        ));
        // .gitignore 不受影响(整名比较,不是前缀)。
        assert!(resolve_writable_path(&inner, &[], Path::new(".gitignore")).is_ok());

        // 显式放行 `.git` 写（如 FullAccess 回合）时，允许 `.git` 分量写入，
        // 但 `.agents` / `.aws` 仍必须被拒绝。
        assert!(matches!(
            classify_writable_path_with_git(&inner, &[], Path::new(".git/index.lock"), true),
            Ok(WritablePathDecision::Allow(_))
        ));
        assert!(matches!(
            classify_writable_path_with_git(&inner, &[], Path::new(".agents/hook.sh"), true),
            Err(ToolError::PermissionDenied { .. })
        ));
        teardown(&inner);
    }

    /// v1.3 回归:`.zhuye` 元数据默认拒写,但其下的 `worktrees`(side-channel
    /// 工作树)与 `plan`(PlanWrite 草稿)是引擎托管的工作数据,必须放行 ——
    /// 否则 A23 side-channel 与 plan 草稿落盘全被沙箱挡掉(CI 实证)。
    /// `sessions` 等其余子树保持拒绝。
    #[test]
    fn zhuye_worktrees_and_plan_writable_but_sessions_denied() {
        let inner = setup();

        // worktrees / plan:放行(新建文件路径,无需真实存在)。
        assert!(
            resolve_writable_path(
                &inner,
                &[],
                Path::new(".zhuye/worktrees/side/side-output.txt")
            )
            .is_ok()
        );
        assert!(resolve_writable_path(&inner, &[], Path::new(".zhuye/plan/draft.md")).is_ok());

        // sessions / 根下散文件:拒绝(会话与配置是提权面)。
        assert!(matches!(
            resolve_writable_path(&inner, &[], Path::new(".zhuye/sessions/2026/x.jsonl")),
            Err(ToolError::PermissionDenied { .. })
        ));
        assert!(matches!(
            resolve_writable_path(&inner, &[], Path::new(".zhuye/config.toml")),
            Err(ToolError::PermissionDenied { .. })
        ));

        // 深层 worktree(多层嵌套)同样放行。
        assert!(
            resolve_writable_path(
                &inner,
                &[],
                Path::new(".zhuye/worktrees/feature-a/deep/nested/file.txt")
            )
            .is_ok()
        );
        teardown(&inner);
    }

    #[test]
    fn writable_symlink_escape_denied() {
        let inner = setup();
        // workspace 内建符号链接指向写根之外($HOME 探针),写入应被
        // 解析后的真实路径拦下。
        let probe = probe_outside_roots("sym");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&probe, inner.join("link")).unwrap();
        #[cfg(unix)]
        assert!(matches!(
            resolve_writable_path(&inner, &[], Path::new("link/pwned.txt")),
            Err(ToolError::PathEscape { .. })
        ));
        let _ = fs::remove_dir_all(&probe);
        teardown(&inner);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_fails_closed() {
        let inner = setup();
        let missing_target = inner.parent().unwrap().join("missing-target.txt");
        let link = inner.join("dangling.txt");
        std::os::unix::fs::symlink(&missing_target, &link).unwrap();
        let err = resolve_writable_path(&inner, &[], Path::new("dangling.txt")).unwrap_err();
        assert!(
            matches!(err, ToolError::PermissionDenied { .. }),
            "悬空符号链接 canonicalize 失败应 fail-closed，实际: {err:?}"
        );
        teardown(&inner);
    }
}
#[cfg(unix)]
#[test]
fn spill_rejects_linked_directory() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), workspace.path().join(".zhuye")).unwrap();
    assert!(write_spill_text(workspace.path(), "秘密").is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn spill_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let path = write_spill_text(workspace.path(), "私有文本").unwrap();
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
