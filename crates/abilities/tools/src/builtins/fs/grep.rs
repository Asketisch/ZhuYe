//! `grep` —— 全 workspace 正则搜索。
//!
//! 详见 `docs/specs/tools-and-hooks.md §2.5`。M3 v0 用 `ignore::WalkBuilder`
//! 遍历 workspace(遵守 `.gitignore`);结果按 `path:line:match` 行格式输出。
//!
//! v1.1.0 P1 `bm25-search`:`rank=bm25` 时对 `pattern` 做 BM25 相关性排序,
//! 替代默认的正则首次命中顺序。

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::Value;

use crate::bm25::{CorpusStats, tokenize};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const DEFAULT_MAX_RESULTS: usize = 100;
const MAX_RESULTS_CAP: usize = 1000;
const MAX_GREP_LINE_BYTES: usize = 4096;
const MAX_GREP_TOTAL_BYTES: usize = 256 * 1024;
const MAX_SEARCH_LINE_BYTES: u64 = 32 * 1024 * 1024;
const IGNORE_DIRS: &[&str] = &["target", "node_modules", ".git"];
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// 限制单条 grep 输出行字节长度（按 UTF-8 字符边界截断），避免 minified 单行撑爆内存与上下文。
fn cap_grep_line(line: String) -> String {
    if line.len() <= MAX_GREP_LINE_BYTES {
        return line;
    }
    let mut s = zhuye_protocol::truncate_str(&line, MAX_GREP_LINE_BYTES).to_string();
    s.push_str(" ...[line truncated]");
    s
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.grep")
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regex pattern, or BM25 query terms when rank=bm25"},
                "path": {"type": "string", "description": "Search root (default: workspace)"},
                "include": {"type": "string", "description": "Glob to include (e.g. '*.rs')"},
                "max_results": {"type": "integer", "minimum": 0, "description": "Max matches (default 100)"},
                "rank": {
                    "type": "string",
                    "enum": ["regex", "bm25"],
                    "description": "Result ordering: regex (default) or bm25 relevance ranking"
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // 修复原因:同步遍历占住运行时线程时超时和取消无法及时生效。
        let cancel = ctx.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || execute_search(ctx, args, cancel))
            .await
            .map_err(|e| ToolError::Execution(format!("搜索任务失败: {e}")))?
    }
}

fn execute_search(
    ctx: ToolContext,
    args: Value,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs {
            message: "missing 'pattern'".into(),
        })?;
    let include_glob = args
        .get("include")
        .and_then(|v| v.as_str())
        .map(String::from);
    // 修复原因/依据：clamp max_results 并按 try_from 防 32 位截断，防止超大值诱发内存耗尽。
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .map_or(DEFAULT_MAX_RESULTS, |n| {
            usize::try_from(n).unwrap_or(MAX_RESULTS_CAP)
        })
        .min(MAX_RESULTS_CAP);
    // 0.6:`path` 此前未做任何 workspace 包含校验,直接喂给
    // `WalkBuilder::new(root)` —— `{"pattern": "x", "path": "/"}`
    // 会遍历整个文件系统并把匹配行内容(含绝对路径)吐给模型。
    // 现在与 read / write / edit 一样过沙箱;输出也改成相对路径。
    let root: PathBuf = match args.get("path").and_then(|v| v.as_str()) {
        Some(p) => crate::sandbox::resolve_readable_dir(&ctx.workspace_path(), Path::new(p))?,
        None => ctx.workspace_path(),
    };
    let use_bm25 = args
        .get("rank")
        .and_then(|v| v.as_str())
        .is_some_and(|r| r.eq_ignore_ascii_case("bm25"));

    let include_matcher = compile_include_matcher(include_glob.as_deref())?;

    if use_bm25 {
        return execute_bm25(
            &root,
            pattern,
            include_matcher.as_ref(),
            max_results,
            &ctx.workspace_path(),
            &cancel,
        );
    }

    let re = Regex::new(pattern).map_err(|e| ToolError::InvalidArgs {
        message: format!("bad regex: {e}"),
    })?;

    let mut out_lines: Vec<String> = Vec::new();
    let mut retained_bytes: usize = 0;
    let mut total_matches: usize = 0;
    let mut truncated = false;
    let workspace = ctx.workspace_path();
    let walker = build_walker(&root);
    for entry in walker.flatten() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if !path_matches_include(entry.path(), &root, include_matcher.as_ref()) {
            continue;
        }
        let path = entry.path();
        scan_lines(path, &cancel, |line_no, line| {
            if re.is_match(line) {
                total_matches += 1;
                if out_lines.len() < max_results && retained_bytes < MAX_GREP_TOTAL_BYTES {
                    let display = crate::sandbox::display_path_relative(path, &workspace);
                    let formatted = cap_grep_line(format!("{display}:{line_no}:{line}"));
                    let next_bytes = retained_bytes.saturating_add(formatted.len());
                    if out_lines.is_empty() || next_bytes <= MAX_GREP_TOTAL_BYTES {
                        retained_bytes = next_bytes;
                        out_lines.push(formatted);
                    } else {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        })?;
    }

    Ok(format_grep_output(
        out_lines,
        total_matches,
        truncated,
        "regex",
    ))
}

/// 有界逐行扫描,超长单行显式失败而不截断匹配内容。
fn scan_lines(
    path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
    mut visit: impl FnMut(usize, &str),
) -> Result<(), ToolError> {
    let Ok(file) = fs::File::open(path) else {
        return Ok(());
    };
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    let mut line_no = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        bytes.clear();
        // 修复原因:单行也可能大于内存预算;限制单行并避免整文件驻留。
        let n = match reader
            .by_ref()
            .take(MAX_SEARCH_LINE_BYTES + 1)
            .read_until(b'\n', &mut bytes)
        {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        if n as u64 > MAX_SEARCH_LINE_BYTES {
            return Err(ToolError::Execution(format!(
                "搜索行超过 {MAX_SEARCH_LINE_BYTES} 字节: {}",
                path.display()
            )));
        }
        line_no += 1;
        let Ok(line) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        visit(line_no, line);
    }
    Ok(())
}

fn build_walker(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .standard_filters(true)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if IGNORE_DIRS.iter().any(|d| name == *d) {
                return false;
            }
            // 修复原因/依据：搜索父目录（如 `~` / `/home`）时根目录本身可通过 resolve_readable_dir，
            // 必须在遍历每项时剔除 `~/.ssh` 等敏感凭证路径。
            crate::sandbox::sensitive_read_match(e.path()).is_none()
        })
        .build()
}

enum IncludeMatcher {
    FileName(globset::GlobMatcher),
    RelPath(globset::GlobMatcher),
}

/// 编译 `include` glob 过滤规则:
/// - 无 `/` 时匹配文件名本身(如 `*.rs`、`foo*.rs` 均可匹配任意目录深度下文件);
/// - 含 `/` 时按搜索根相对路径匹配(以 `/` 为分隔符,与 globset 约定一致)。
fn compile_include_matcher(
    include_glob: Option<&str>,
) -> Result<Option<IncludeMatcher>, ToolError> {
    let Some(raw) = include_glob.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let pat = raw.trim_start_matches("./");
    // 修复原因/依据:此前用 `trim_start_matches("*.")` + `ends_with` 做后缀比较,
    // `*.rs` 会误放行 `bars` 而 `foo*.rs` 会漏掉 `foo.rs`;改用真实 glob 编译匹配。
    let has_sep = pat.contains('/') || pat.contains('\\');
    let glob = globset::GlobBuilder::new(pat)
        .literal_separator(true)
        .build()
        .map_err(|e| ToolError::InvalidArgs {
            message: format!("invalid include glob '{raw}': {e}"),
        })?
        .compile_matcher();
    Ok(Some(if has_sep {
        IncludeMatcher::RelPath(glob)
    } else {
        IncludeMatcher::FileName(glob)
    }))
}

fn path_matches_include(path: &Path, root: &Path, matcher: Option<&IncludeMatcher>) -> bool {
    let Some(matcher) = matcher else {
        return true;
    };
    match matcher {
        IncludeMatcher::FileName(m) => path
            .file_name()
            .is_some_and(|name| m.is_match(Path::new(name))),
        IncludeMatcher::RelPath(m) => {
            let rel = path.strip_prefix(root).unwrap_or(path);
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            m.is_match(rel_slash.as_str())
        }
    }
}

/// BM25 模式:收集含任一 query term 的行,按相关性降序返回。
///
/// 0.6:`workspace` 参数仅用于把输出路径转成相对路径。
fn execute_bm25(
    root: &Path,
    query: &str,
    include_matcher: Option<&IncludeMatcher>,
    max_results: usize,
    workspace: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let query_terms = tokenize(query);
    if query_terms.is_empty() {
        return Err(ToolError::InvalidArgs {
            message: "BM25 query has no searchable terms".into(),
        });
    }

    // (score, 格式化行)。score 单独存,不从输出字符串 re-parse —— 原实现
    // 用 `split_whitespace().next().parse::<f64>()` 把分数从 `"{score}
    // {path}:{line}: {text}"` 里抠出来排序,一旦格式调整(或路径含特殊
    // 字符)排序就静默失真。
    let mut hits: Vec<(f64, String)> = Vec::new();
    let mut total_matches: usize = 0;
    let mut truncated = false;
    let walker = build_walker(root);

    for entry in walker.flatten() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if !path_matches_include(entry.path(), root, include_matcher) {
            continue;
        }
        let path = entry.path();
        // 两遍扫描保持每文件语料评分,避免把全部候选行和分词结果留在内存。
        let mut stats = CorpusStats::new(&query_terms);
        scan_lines(path, cancel, |_, line| {
            stats.observe(&zhuye_bm25::tokenize_document(line, &query_terms));
        })?;
        let display = crate::sandbox::display_path_relative(path, workspace);
        scan_lines(path, cancel, |line_no, line| {
            let tokens = zhuye_bm25::tokenize_document(line, &query_terms);
            let score = stats.score(&tokens, BM25_K1, BM25_B);
            if score > 0.0 {
                total_matches += 1;
                let formatted = cap_grep_line(format!("{score:.3} {display}:{line_no}: {line}"));
                retain_top_hit(&mut hits, (score, formatted), max_results);
                truncated = total_matches > max_results;
            }
        })?;
    }

    // 跨文件全局按 BM25 分数降序。`partial_cmp` 对 NaN 返回 None
    // (分数不可能是 NaN,但 rank_lines 是外部输入)→ Equal 兜底。
    hits.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out_lines: Vec<String> = Vec::new();
    let mut retained_bytes: usize = 0;
    for (_, line) in hits {
        if out_lines.len() >= max_results {
            truncated = true;
            break;
        }
        let next_bytes = retained_bytes.saturating_add(line.len());
        if out_lines.is_empty() || next_bytes <= MAX_GREP_TOTAL_BYTES {
            retained_bytes = next_bytes;
            out_lines.push(line);
        } else {
            truncated = true;
            break;
        }
    }

    Ok(format_grep_output(
        out_lines,
        total_matches,
        truncated,
        "bm25",
    ))
}

fn retain_top_hit(hits: &mut Vec<(f64, String)>, hit: (f64, String), limit: usize) {
    if limit == 0 {
        return;
    }
    if hits.len() < limit {
        hits.push(hit);
    } else if let Some((index, lowest)) = hits
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.0.total_cmp(&b.1.0))
        && hit.0 > lowest.0
    {
        // 修复原因:先截断再排序会丢失后续文件中的高分结果。
        hits[index] = hit;
    }
}

fn format_grep_output(
    out_lines: Vec<String>,
    total_matches: usize,
    truncated: bool,
    rank_mode: &str,
) -> ToolOutput {
    let mut body = out_lines.join("\n");
    if truncated {
        body.push_str(&format!(
            "\n[... {} matches omitted ...]",
            total_matches.saturating_sub(out_lines.len())
        ));
    }

    ToolOutput {
        content: vec![zhuye_protocol::ContentBlock::text(body)],
        is_error: false,
        metadata: serde_json::json!({
            "total_matches": total_matches,
            "shown": out_lines.len(),
            "truncated": truncated,
            "rank": rank_mode,
        }),
        elapsed_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)] // pre-M5
    use std::fs;

    #[test]
    fn cancelled_search_stops_before_scanning() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "match").unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            execute_search(
                make_ctx(&ws),
                serde_json::json!({"pattern": "match"}),
                cancel
            ),
            Err(ToolError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn regex_searches_file_larger_than_line_limit() {
        use std::io::Write;
        let ws = tmp_workspace();
        let mut file = std::fs::File::create(ws.join("large.txt")).unwrap();
        let block = "ordinary line\n".repeat(4096);
        for _ in 0..600 {
            file.write_all(block.as_bytes()).unwrap();
        }
        writeln!(file, "last-needle").unwrap();
        drop(file);
        let result = GrepTool
            .execute(make_ctx(&ws), serde_json::json!({"pattern": "last-needle"}))
            .await
            .unwrap();
        assert_eq!(result.metadata["total_matches"], 1);
        assert!(
            matches!(&result.content[0], zhuye_protocol::ContentBlock::Text { text } if text.contains("last-needle"))
        );
    }

    #[test]
    fn later_high_score_replaces_lowest_hit() {
        let mut hits = Vec::new();
        retain_top_hit(&mut hits, (1.0, "first".into()), 1);
        retain_top_hit(&mut hits, (2.0, "later".into()), 1);
        assert_eq!(hits, vec![(2.0, "later".into())]);
        retain_top_hit(&mut hits, (3.0, "ignored".into()), 0);
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn make_ctx(workspace: &std::path::Path) -> ToolContext {
        ToolContext::for_workspace(workspace)
    }

    fn tmp_workspace() -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zhuye_grep_test_{}_{}", std::process::id(), n));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).ok();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn finds_matching_lines() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "alpha\nbeta\ngamma").unwrap();
        std::fs::write(ws.join("b.txt"), "alpha\nother").unwrap();
        let t = GrepTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"pattern": "alpha"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("a.txt:1:alpha"));
                assert!(text.contains("b.txt:1:alpha"));
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn bm25_ranks_by_relevance() {
        let ws = tmp_workspace();
        std::fs::write(
            ws.join("a.rs"),
            "fn helper() {}\nasync fn main() {}\nasync fn main() { work().await; }\n",
        )
        .unwrap();
        let t = GrepTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({
                    "pattern": "async fn main",
                    "rank": "bm25",
                    "include": "*.rs"
                }),
            )
            .await
            .unwrap();
        assert_eq!(out.metadata["rank"], "bm25");
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("a.rs:"));
                assert!(text.contains("async fn main"));
                // 分数前缀应存在
                assert!(text.chars().next().is_some_and(|c| c.is_ascii_digit()));
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn bm25_rejects_empty_query() {
        let ws = tmp_workspace();
        let t = GrepTool;
        let err = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"pattern": "!!!", "rank": "bm25"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn max_results_truncates() {
        let ws = tmp_workspace();
        let body: String = (0..50)
            .map(|i| format!("match{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(ws.join("a.txt"), &body).unwrap();
        let t = GrepTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"pattern": "match", "max_results": 5}),
            )
            .await
            .unwrap();
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("[... 45 matches omitted ...]"));
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn ignores_target_dir() {
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.join("target")).unwrap();
        std::fs::write(ws.join("a.txt"), "TODO").unwrap();
        std::fs::write(ws.join("target/b.txt"), "TODO").unwrap();
        let t = GrepTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"pattern": "TODO"}))
            .await
            .unwrap();
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("a.txt"));
                assert!(!text.contains("target/b.txt"));
            }
            _ => panic!("expected text"),
        }
    }

    // ── 0.6 回归:path 参数沙箱化 ─────────────────────────────────

    /// 回归(0.6 → workspace-write):`path` 搜索根解析经过沙箱。
    /// 修复前 grep 的 `path` 直接喂给 `WalkBuilder::new(root)`,
    /// `{"pattern": "x", "path": "/"}` 会不加区分地遍历整个文件系统;
    /// 现在全盘可读但凭证目录拒绝。
    #[tokio::test]
    async fn searches_path_outside_workspace_but_denies_credentials() {
        // workspace-write 口径:搜索根不再限 workspace(全盘可读),
        // 但凭证目录拒绝。
        let ws = tmp_workspace();
        let outside = ws.parent().unwrap().join("zhuye_grep_outside_probe");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "SUPER_SECRET_TOKEN\n").unwrap();
        let t = GrepTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"pattern": "SECRET", "path": outside.to_string_lossy()}),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "workspace 外的搜索根应放行: {out:?}");
        // 相对穿越同样放行(解析后仍是可读路径)。
        let out2 = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"pattern": "SECRET", "path": "../zhuye_grep_outside_probe"}),
            )
            .await
            .unwrap();
        assert!(!out2.is_error);

        // 凭证目录:PermissionDenied。
        let ssh_dir = std::env::var("HOME")
            .map(std::path::PathBuf::from)
            .ok()
            .filter(|home| home.join(".ssh").is_dir())
            .map(|home| home.join(".ssh"));
        if let Some(ssh_dir) = ssh_dir {
            let err = t
                .execute(
                    make_ctx(&ws),
                    serde_json::json!({"pattern": "ANY", "path": ssh_dir.to_string_lossy()}),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::PermissionDenied { .. }),
                "凭证目录必须拒绝: {err:?}"
            );
        }
    }

    /// 回归(0.6):workspace 内的子目录 path 仍须放行。
    #[tokio::test]
    async fn allows_subdir_path_inside_workspace() {
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.txt"), "needle\n").unwrap();
        std::fs::write(ws.join("b.txt"), "needle\n").unwrap();
        let t = GrepTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"pattern": "needle", "path": "src"}),
            )
            .await
            .unwrap();
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("a.txt"), "应搜到子目录内文件: {text}");
                assert!(!text.contains("b.txt"), "不应越过 path 根: {text}");
            }
            _ => panic!("expected text"),
        }
    }

    /// 回归(0.6):输出应为相对 workspace 的路径。
    #[tokio::test]
    async fn output_paths_are_relative() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "needle\n").unwrap();
        let t = GrepTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                let line = text.lines().next().unwrap_or("");
                assert!(line.starts_with("a.txt:"), "应输出相对路径,得到: {line:?}");
                assert!(
                    !line.contains(&ws.to_string_lossy().to_string()),
                    "不应含绝对 workspace 前缀: {line:?}"
                );
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_regex() {
        let ws = tmp_workspace();
        let t = GrepTool;
        let err = t
            .execute(make_ctx(&ws), serde_json::json!({"pattern": "("}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn include_uses_real_glob_matching() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("foo.rs"), "needle one\n").unwrap();
        std::fs::write(ws.join("bars"), "needle two\n").unwrap();
        let t = GrepTool;

        for rank in ["regex", "bm25"] {
            let out_star = t
                .execute(
                    make_ctx(&ws),
                    serde_json::json!({"pattern": "needle", "include": "*.rs", "rank": rank}),
                )
                .await
                .unwrap();
            let txt_star = match &out_star.content[0] {
                zhuye_protocol::ContentBlock::Text { text } => text.clone(),
                _ => panic!("text"),
            };
            assert!(txt_star.contains("foo.rs"), "{rank}: {txt_star}");
            assert!(!txt_star.contains("bars"), "{rank}: {txt_star}");

            let out_prefix = t
                .execute(
                    make_ctx(&ws),
                    serde_json::json!({"pattern": "needle", "include": "foo*.rs", "rank": rank}),
                )
                .await
                .unwrap();
            let txt_prefix = match &out_prefix.content[0] {
                zhuye_protocol::ContentBlock::Text { text } => text.clone(),
                _ => panic!("text"),
            };
            assert!(txt_prefix.contains("foo.rs"), "{rank}: {txt_prefix}");
            assert!(!txt_prefix.contains("bars"), "{rank}: {txt_prefix}");
        }
    }
}
