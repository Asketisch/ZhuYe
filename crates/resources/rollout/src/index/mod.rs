//! `list_sessions` 会遍历 base 目录下的日期目录树,为每个 JSONL
//! 文件返回一条 [`SessionInfo`]。
//!
//! 每个文件的第一行预期是 `SessionMeta` record;若不是(例如
//! writer 在 flush 前崩溃),该文件会被记 warn 并跳过。
//!
//! v0.2.4 新增 [`list_sessions_with_discussion`]:只列出 JSONL 文件中
//! 包含指定 `discussion_id` 的 `RolloutRecord::DiscussionTranscript`
//! 记录的 session。
//!
//! v1.x 新增 [`stats`] 子模块:`session_stats` / `all_model_usage`
//! 全量扫描(活跃 + 轮转文件)按模型聚合 token 用量。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::Utc;
use zhuye_protocol::{MessageRole, RolloutRecord, SessionInfo, ThreadId, TurnId};

mod stats;

pub use stats::{all_model_usage, session_stats};

/// 扫描 `<base>/**/*.jsonl`,为每个 **session** 返回一条
/// [`SessionInfo`](按 `session_id` 去重)。开销低:每个文件只读首行。
///
/// ## 为什么要去重
///
/// 由于 writer 在轮转时会重写 `SessionMeta`(见 `writer.rs` 模块 doc),
/// 每份轮转副本 `<id>.N.jsonl` 也都以 `SessionMeta` 开头。若不去重,
/// 同一个 session 会在每个文件里各出现一次。我们对每个 `session_id`
/// 只保留一条,优先选用活跃文件(无 `.N` 后缀的 `<id>.jsonl` ——
/// 它的正文最新)并使用其 `message_count`。
/// 并列(无活跃文件,只剩轮转副本)时保留 index 最大的那份轮转副本。
pub fn list_sessions(base: &Path) -> std::io::Result<Vec<SessionInfo>> {
    let mut raw: Vec<(SessionInfo, std::path::PathBuf)> = Vec::new();
    if !base.exists() {
        return Ok(Vec::new());
    }
    walk(base, &mut raw)?;
    // 按 session_id 分组,优先选活跃(非轮转)文件。
    let mut by_id: HashMap<ThreadId, (SessionInfo, usize)> = HashMap::new();
    for (info, path) in raw {
        // 优先级:活跃文件(suffix_rank 0)> .N 副本(rank N)。
        // 对轮转副本,值越大越优,这样退回到最近的轮转。
        let rank = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s: &str| {
                let stem = s.strip_suffix(".jsonl")?;
                stem.rsplit_once('.')
                    .and_then(|(_, n): (&str, &str)| n.parse::<usize>().ok())
            })
            .unwrap_or(0);
        let active_rank = usize::MAX;
        let effective_rank = if rank == 0 { active_rank } else { rank };
        by_id
            .entry(info.session_id)
            .and_modify(|(prev, prev_rank)| {
                if effective_rank > *prev_rank {
                    *prev = info.clone();
                    *prev_rank = effective_rank;
                }
            })
            .or_insert((info, effective_rank));
    }
    let mut out: Vec<SessionInfo> = by_id.into_values().map(|(info, _)| info).collect();
    // 按 started_at 倒序,最新在前。
    out.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    Ok(out)
}

/// 列出归属于指定 workspace 的 session(`SessionMeta.workspace` 精确匹配)。
///
/// 旧 session(`workspace` 为 `None`)在 workspace 过滤下**不返回** ——
/// 归属在创建时确定,未归属的会话只出现在全量(不过滤)列表里,
/// 避免把历史会话误归到任何项目视图。
pub fn list_sessions_in_workspace(
    base: &Path,
    workspace: &str,
) -> std::io::Result<Vec<SessionInfo>> {
    let all = list_sessions(base)?;
    Ok(all
        .into_iter()
        .filter(|s| s.workspace.as_deref() == Some(workspace))
        .collect())
}

/// v0.4: 把 `-c` / `-r N` 旗标解析成具体 `ThreadId`。
///
/// - `continue_last == true`:返回 `list_sessions` 最新一条;若列表为空 → Err。
/// - `resume_by = Some(n)`:返回第 `n` 条(1-indexed);越界 → Err 含具体计数。
/// - 两者都为 `None` / 互斥 → Err(交给 caller 决定是否要报错)。
///
/// 列表**在调用时立即冻结**:返回的 `ThreadId` 在调用瞬间确定,不随后续新
/// session 写入而漂移。这样调用方可以安全地把 `ThreadId` 灌给 `bootstrap_resume`,
/// 不会因为启动过程中 session 列表变化而错位。
pub fn resolve_session_index(
    base: &Path,
    continue_last: bool,
    resume_by: Option<usize>,
) -> anyhow::Result<ThreadId> {
    // 互斥校验(虽然 clap 已经强制,这里再 defense-in-depth 一层)。
    if continue_last && resume_by.is_some() {
        return Err(anyhow::anyhow!(
            "continue_last and resume_by are mutually exclusive"
        ));
    }
    if !continue_last && resume_by.is_none() {
        return Err(anyhow::anyhow!(
            "resolve_session_index called without -c / -r"
        ));
    }
    let sessions = list_sessions(base)?;
    if sessions.is_empty() {
        return Err(anyhow::anyhow!(
            "no sessions found under {}; nothing to resume",
            base.display()
        ));
    }
    if continue_last {
        return Ok(sessions[0].session_id);
    }
    // resume_by:从 1 开始计数。
    let n = resume_by.expect("validated above");
    if n == 0 {
        return Err(anyhow::anyhow!(
            "resume index must be >= 1 (use -c to pick newest)"
        ));
    }
    if n > sessions.len() {
        return Err(anyhow::anyhow!(
            "no session at index {n}; only {} sessions available",
            sessions.len()
        ));
    }
    Ok(sessions[n - 1].session_id)
}

/// 轻量解析文件**首行** `SessionMeta` 里的内部 `session_id`(不读全文件)。
///
/// 文件名是 thread id,与文件内 `SessionMeta.session_id` 可能不同
/// (双 ID 设计),按内部 id 定位文件时必须逐文件比对首行。
pub fn first_line_session_id(path: &Path) -> Option<ThreadId> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return None;
    };
    let mut reader = std::io::BufReader::new(&mut f);
    let mut line = String::new();
    use std::io::BufRead;
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    match serde_json::from_str::<RolloutRecord>(line.trim()).ok()? {
        RolloutRecord::SessionMeta { session_id, .. } => Some(session_id),
        _ => None,
    }
}

/// 按文件**内部** `session_id`(首行 SessionMeta)全盘查找 session 文件。
///
/// 修复 `session show <内部 id / 内部 id 前缀>` 无法定位文件的问题:
/// 文件名是 thread id,`session_path_at` / `find_session_file` 都按
/// 文件名找,内部 id 拼出的路径必然不存在。命中多份(轮转 `.N` 副本)
/// 时优先返回活跃文件(文件名无 `.N` 后缀)。
pub fn find_file_by_session_id(
    base: &Path,
    session_id: &ThreadId,
) -> std::io::Result<Option<PathBuf>> {
    let mut found: Option<PathBuf> = None;
    if base.exists() {
        fn scan(dir: &Path, target: &ThreadId, found: &mut Option<PathBuf>) -> std::io::Result<()> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let Ok(ty) = entry.file_type() else {
                    continue;
                };
                if ty.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if ty.is_dir() {
                    scan(&path, target, found)?;
                } else if ty.is_file()
                    && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                    && first_line_session_id(&path).as_ref() == Some(target)
                {
                    // 活跃文件(stem 无 `.N` 轮转后缀)直接替换,副本仅兜底。
                    let active = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_suffix(".jsonl"))
                        .is_some_and(|stem| !stem.contains('.'));
                    if active || found.is_none() {
                        *found = Some(path);
                    }
                }
            }
            Ok(())
        }
        scan(base, session_id, &mut found)?;
    }
    Ok(found)
}

/// 按**文件名**(thread id)前缀查找 session 文件,返回全部命中。
///
/// 供 `session show <thread id 前 N 字符>` 使用;调用方按文件内部
/// `session_id` 去重后判定唯一性(轮转副本与不同 session 都可能命中)。
pub fn find_files_by_name_prefix(base: &Path, prefix: &str) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if !base.exists() {
        return Ok(out);
    }
    fn scan(dir: &Path, prefix: &str, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(ty) = entry.file_type() else {
                continue;
            };
            if ty.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ty.is_dir() {
                scan(&path, prefix, out)?;
            } else if ty.is_file()
                && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && let Some(stem) = name.strip_suffix(".jsonl")
                && stem.starts_with(prefix)
            {
                out.push(path);
            }
        }
        Ok(())
    }
    scan(base, prefix, &mut out)?;
    out.sort();
    Ok(out)
}

/// v0.2.4:列出包含指定 `discussion_id` 的 `DiscussionTranscript`
/// 记录的 session。
///
/// 实现:遍历 `<base>/**/*.jsonl` 文件,对每个文件逐行扫描 JSONL record,
/// 一旦匹配 `RolloutRecord::DiscussionTranscript { discussion_id, .. } == given_id`,
/// 即将该文件的 SessionInfo 加入结果。文件可能很大,但 DiscussionTranscript
/// 通常出现在文件尾部,所以这里采取折中策略:一次读整个文件
/// (简单实现,未来可以优化成只读尾部 16 KiB)。
///
/// `discussion_id` 是 UUID 字符串(匹配时 `Uuid::parse_str` 后比较)。
pub fn list_sessions_with_discussion(
    base: &Path,
    discussion_id: &str,
) -> std::io::Result<Vec<SessionInfo>> {
    let mut out = Vec::new();
    if !base.exists() {
        return Ok(out);
    }
    let target = match uuid::Uuid::parse_str(discussion_id) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(error = %e, "invalid discussion_id uuid");
            return Ok(out);
        }
    };
    walk_with_discussion(base, &target, &mut out)?;
    out.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<(SessionInfo, std::path::PathBuf)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if ty.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ty.is_dir() {
            walk(&path, out)?;
        } else if ty.is_file()
            && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
            && let Some(info) = parse_first_session_meta(&path)
        {
            out.push((info, path));
        }
    }
    Ok(())
}

fn walk_with_discussion(
    dir: &Path,
    target: &uuid::Uuid,
    out: &mut Vec<SessionInfo>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if ty.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ty.is_dir() {
            walk_with_discussion(&path, target, out)?;
        } else if ty.is_file()
            && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
            && session_contains_discussion(&path, target)
            && let Some(info) = parse_first_session_meta(&path)
        {
            out.push(info);
        }
    }
    Ok(())
}

/// 过滤合成上下文信封（`<system-reminder>` / `<environment_context>` / `<dynamic-context>` 等）与 `/goal` 续跑提示前缀，
/// 避免模型或前端从合成包裹块中误提取会话标题。
pub fn strip_synthetic_prompt_wrappers(raw: &str) -> String {
    let mut text = raw.to_string();
    for (open_tag, close_tag, require_boundary) in [
        ("<system-reminder>", "</system-reminder>", false),
        ("<environment_context>", "</environment_context>", false),
        ("<dynamic-context", "</dynamic-context>", true),
    ] {
        let mut cursor = 0;
        while let Some(rel) = text[cursor..].find(open_tag) {
            let start = cursor + rel;
            if require_boundary {
                let next_ch = text[start + open_tag.len()..].chars().next();
                if !matches!(next_ch, Some('>' | ' ' | '\t' | '\r' | '\n')) {
                    cursor = start + open_tag.len();
                    continue;
                }
            }
            if let Some(rel_end) = text[start..].find(close_tag) {
                let end = start + rel_end + close_tag.len();
                text.replace_range(start..end, " ");
                cursor = start + 1;
            } else {
                text.truncate(start);
                break;
            }
        }
    }
    let trimmed = text.trim();
    // 若消息以 `/goal` 自动续跑模板开头，丢弃该合成段落或剥离模板前缀，防止其污染标题。
    for synthetic_prefix in [
        "[goal-mode]",
        "Continue working toward the goal",
        "Goal not yet achieved",
    ] {
        if trimmed.starts_with(synthetic_prefix) {
            return String::new();
        }
    }
    trimmed.to_string()
}

/// 增量扫描 rollout 记录以派生会话标题的状态机（单源供 `rollout::index`、`CLI` 与 `Desktop` 共用）。
///
/// 规则：
/// - 跳过 `<system-reminder>` / `<environment_context>` / `/goal` 续跑模板等合成注入内容；
/// - `derive_title` 在 O(1) 截断上限内取首条真实用户输入；
/// - 显式重命名或模型生成标题优先级高于自动派生标题。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleScanState {
    derived: Option<String>,
    explicit: Option<String>,
}

impl TitleScanState {
    /// 构造空的标题扫描状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条 `MessageRole::User` 文本；仅在尚未捕获真实派生标题时尝试派生。
    pub fn observe_user_text(&mut self, text: &str) {
        if self.derived.is_some() {
            return;
        }
        let cleaned = strip_synthetic_prompt_wrappers(text);
        if cleaned.is_empty() {
            return;
        }
        if let Some(t) = zhuye_protocol::derive_title(&cleaned) {
            self.derived = Some(t);
        }
    }

    /// 设置显式标题（用户 `/rename` 或 `RolloutRecord::SessionTitle`）。
    pub fn set_explicit_title(&mut self, title: &str) {
        if let Some(clean) = zhuye_protocol::derive_title(title) {
            self.explicit = Some(clean);
        }
    }

    /// 喂入单条 [`RolloutRecord`] 增量更新标题状态。
    pub fn push_record(&mut self, record: &RolloutRecord) {
        match record {
            RolloutRecord::Message {
                role: MessageRole::User,
                content,
                ..
            } => {
                self.observe_user_text(&extract_message_text(content));
            }
            RolloutRecord::SessionTitle { title, .. } => {
                self.set_explicit_title(title);
            }
            _ => {}
        }
    }

    /// 返回当前生效的派生或显式标题（显式优先）。
    pub fn title(&self) -> Option<&str> {
        self.explicit.as_deref().or(self.derived.as_deref())
    }

    /// 消费状态机并返回最终标题。
    pub fn into_title(self) -> Option<String> {
        self.explicit.or(self.derived)
    }
}

/// 单次解析同时统计消息、标题和用量,避免长会话被重复反序列化。
#[derive(Default)]
struct SessionSummary {
    non_blank_lines: usize,
    continuation_lines: usize,
    title: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    cost_usd: Option<f64>,
}

fn summarize_session(body: &str) -> SessionSummary {
    let mut summary = SessionSummary::default();
    let mut open_turns = std::collections::HashSet::new();
    let mut title_state = TitleScanState::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        summary.non_blank_lines += 1;
        let Ok(record) = serde_json::from_str::<RolloutRecord>(trimmed) else {
            continue;
        };
        match record {
            RolloutRecord::Message {
                turn_id,
                role: MessageRole::User,
                content,
            } => {
                open_turns.remove(&turn_id);
                title_state.observe_user_text(&extract_message_text(&content));
            }
            RolloutRecord::Message {
                turn_id,
                role: MessageRole::Assistant,
                content,
            } if content.is_array() => {
                if !open_turns.insert(turn_id) {
                    summary.continuation_lines += 1;
                }
            }
            RolloutRecord::TokenCount {
                usage, cost_usd, ..
            } => {
                summary.input_tokens = summary
                    .input_tokens
                    .saturating_add(usage.input_tokens as u64);
                summary.output_tokens = summary
                    .output_tokens
                    .saturating_add(usage.output_tokens as u64);
                summary.total_tokens = summary
                    .total_tokens
                    .saturating_add(usage.total_tokens as u64);
                if let Some(cost) = cost_usd {
                    *summary.cost_usd.get_or_insert(0.0) += cost;
                }
            }
            RolloutRecord::SessionTitle { title, .. } => {
                title_state.set_explicit_title(&title);
            }
            _ => {}
        }
    }
    summary.title = title_state.into_title();
    summary
}

fn parse_first_session_meta(path: &Path) -> Option<SessionInfo> {
    let body = std::fs::read_to_string(path).ok()?;
    let first = body.lines().next()?;
    let SessionSummary {
        non_blank_lines,
        continuation_lines,
        title,
        input_tokens,
        output_tokens,
        total_tokens,
        cost_usd,
    } = summarize_session(&body);

    // Happy path:首行本身就是 SessionMeta。`message_count` 把这一行 meta 减 1。
    if let Ok(record) = serde_json::from_str::<RolloutRecord>(first)
        && let RolloutRecord::SessionMeta {
            session_id,
            model,
            parent_session_id,
            started_at,
            workspace,
        } = record
    {
        return Some(SessionInfo {
            session_id,
            model,
            started_at,
            message_count: non_blank_lines
                .saturating_sub(1)
                .saturating_sub(continuation_lines),
            title,
            input_tokens,
            output_tokens,
            total_tokens,
            cost_usd,
            workspace,
            parent_session_id,
        });
    }

    // v1.x 修复:前缀窗口扫描。首行不是 SessionMeta 时,先在**前几条非空行**
    // 内找 SessionMeta —— 历史版本会在首条 UserInput 之前落盘
    // PermissionModeChanged(v1.x 起写路径已加「SessionMeta 未写不落盘」守卫),
    // 这些存量文件的第 2 行就是 SessionMeta。磁盘实测同一目录下可达 ~1/4
    // 文件受影响。窗口取 8 覆盖多条前置记录的极端情况;扫到即恢复,
    // `message_count` 与 happy path 同口径(meta 行本身减 1)。
    const META_SCAN_WINDOW: usize = 8;
    let mut scanned = 0usize;
    for line in body.lines().filter(|l| !l.trim().is_empty()).skip(1) {
        scanned += 1;
        if scanned > META_SCAN_WINDOW {
            break;
        }
        if let Ok(record) = serde_json::from_str::<RolloutRecord>(line)
            && let RolloutRecord::SessionMeta {
                session_id,
                model,
                parent_session_id,
                started_at,
                workspace,
            } = record
        {
            return Some(SessionInfo {
                session_id,
                model,
                started_at,
                message_count: non_blank_lines
                    .saturating_sub(1)
                    .saturating_sub(continuation_lines),
                title,
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                workspace,
                parent_session_id,
            });
        }
    }

    // Recovery path:本文件首行不是 SessionMeta。这种情况发生在:
    // 较早的 rollout 文件(writer 还没有在轮转时重写 SessionMeta),
    // 或者文件本身就是某份轮转的 `.N` 副本。此时去扫描同级轮转副本
    // (`<stem>.<n>.jsonl`，`n >= 1`；当前为全分片无损保留) —— 它们之中
    // 至少有一份的首行带原 SessionMeta。不这么做的话,轮转后的
    // 活跃文件缺乏 SessionMeta,整个 session 就会从 `/session` 中消失。
    // 这里 *本* 文件没有 meta 行,所以每条非空行都是消息 —— 不减 1。
    //
    // 注意:此处 token 聚合只取当前文件。rotated sibling 通常不含 TokenCount
    // (TokenCount 是 append-only 在新文件追加,meta 旋到旧文件),
    // 故不复用 sibling 的累计 —— 保留当前文件的聚合值即可。
    if let Some(meta) = session_meta_from_rotated_sibling(path) {
        return Some(SessionInfo {
            session_id: meta.session_id,
            model: meta.model,
            started_at: meta.started_at,
            message_count: non_blank_lines.saturating_sub(continuation_lines),
            parent_session_id: meta.parent_session_id,
            title,
            input_tokens,
            output_tokens,
            total_tokens,
            cost_usd,
            workspace: meta.workspace,
        });
    }

    tracing::warn!("rollout: {} has no SessionMeta first line", path.display());
    None
}

/// v1.x:扫描 JSONL body,找第一条 `RolloutRecord::Message { role: User, .. }`
/// 的文本内容,用 [`zhuye_protocol::derive_title`] 派生标题。
///
/// 实现细节:
/// - `body` 已由调用方读入内存,本函数仅迭代行,无额外 I/O。
/// - `content: serde_json::Value` 的形态提取走 [`extract_message_text`]:
///   字符串直用;block 数组(`[{"type":"text",...}]`,user 消息的新格式)
///   拼接所有 text 块;其它(数字 / 对象)回退 `to_string()` 去引号。
/// - 解析失败的行静默跳过(与 `replay` 一致,不刷屏)。
/// - 找到首条即返回(短路与);无任何 User 消息 → `None`。
fn first_user_message_title(body: &str) -> Option<String> {
    let mut state = TitleScanState::new();
    for line in body.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<RolloutRecord>(line) else {
            continue;
        };
        state.push_record(&record);
    }
    state.into_title()
}

/// [`first_user_message_title`] 的公开版 —— 供已持有 body 的调用方
/// (如 `zhuye session show`)复用同一派生口径,不必再扫一遍列表。
pub fn derive_title_from_body(body: &str) -> Option<String> {
    first_user_message_title(body)
}

/// 从 `RolloutRecord::Message.content`(`serde_json::Value`)提取纯文本。
///
/// 三种形态:
/// - `String` —— 旧格式 user 消息,原样返回;
/// - `Array` —— 新格式 block 数组,取所有 `{"type":"text","text":..}` 块
///   按序拼接(换行分隔,后续 `derive_title` 会折叠空白)。此前这里走
///   `to_string()` 把整段 JSON 序列化结果当标题,列表里满屏
///   `[{"type":"text"...`;
/// - 其它(数字 / 对象)—— 保持旧回退:`to_string()` 去掉首尾引号。
pub(crate) fn extract_message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => {
            let mut parts: Vec<&str> = Vec::new();
            for block in blocks {
                if block.get("type").and_then(|t| t.as_str()) == Some("text")
                    && let Some(text) = block.get("text").and_then(|t| t.as_str())
                {
                    parts.push(text);
                }
            }
            if parts.is_empty() {
                // 数组里没有 text 块(纯图片 / 工具结果)—— 回退序列化串,
                // 与旧行为一致(至少不返回空标题)。
                return content.to_string();
            }
            parts.join("\n")
        }
        other => {
            // 非字符串:去掉 serde_json::to_string 加的引号。
            let raw = other.to_string();
            raw.trim_matches('"').to_string()
        }
    }
}

/// 解析 session 的**展示标题**:用户 `/rename` 自定义名优先,回退派生标题。
///
/// 收编前各客户端(TUI / 桌面端)各自实现"先读 `_names/<id>.name` 再回退
/// `SessionInfo.title`"的合并逻辑,口径漂移(空文件算不算命名、读失败
/// 是否阻断列表)。本函数定为框架侧唯一口径:
/// - `.name` 存在且非空 → 自定义名;
/// - 否则 → `derived`(通常是 [`SessionInfo::title`](zhuye_protocol::SessionInfo::title),
///   或 [`derive_title_from_body`] 对单文件的结果);
/// - `.name` 读取 IO 失败 → 只记 debug 日志,回退派生标题(列表不阻断)。
///
/// 返回 `None` = 既未命名也无首条 user 文本(空会话 / 旧文件),调用方
/// 自行决定回落(如显示 thread id 短前缀)。
pub fn resolve_display_title(
    base: &Path,
    session_id: ThreadId,
    derived: Option<String>,
) -> Option<String> {
    match read_session_name(base, session_id) {
        Ok(Some(name)) if !name.is_empty() => Some(name),
        Ok(_) => derived,
        Err(e) => {
            tracing::debug!(
                session = %session_id,
                error = %e,
                "read session name failed; falling back to derived title"
            );
            derived
        }
    }
}

/// 扫描 `path` 的同级轮转副本（`<stem>.<n>.jsonl`，`n >= 1`），
/// 返回第一份带 SessionMeta 的内容。每份轮转文件只检查首行，首个命中
/// 即胜出。若没有同级文件首行是 SessionMeta（或 `path` 没有 stem），
/// 返回 `None`。
fn session_meta_from_rotated_sibling(path: &Path) -> Option<SessionMetaFields> {
    let stem = path.file_name()?.to_str()?;
    let stem = stem.strip_suffix(".jsonl")?;
    let parent = path.parent()?;
    let prefix = format!("{stem}.");
    let mut siblings: Vec<(usize, std::path::PathBuf)> = std::fs::read_dir(parent)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let num = s
                .strip_prefix(&prefix)?
                .strip_suffix(".jsonl")?
                .parse::<usize>()
                .ok()?;
            (num >= 1).then(|| (num, e.path()))
        })
        .collect();
    siblings.sort_by_key(|(n, _)| *n);
    for (_, sibling) in siblings {
        let Ok(mut f) = std::fs::File::open(&sibling) else {
            continue;
        };
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(&mut f);
        // 修复原因/依据：旧实现使用 `read_line(...).ok()?`，当某一分片首行含非法 UTF-8
        // 或读取失败时会提前中止整条扫描链；改为逐行读字节并在异常时跳过该分片继续向后查找。
        let mut first_line = Vec::new();
        if !matches!(reader.read_until(b'\n', &mut first_line), Ok(n) if n > 0) {
            continue;
        }
        let first_str = String::from_utf8_lossy(&first_line);
        if let Ok(record) = serde_json::from_str::<RolloutRecord>(first_str.trim())
            && let RolloutRecord::SessionMeta {
                session_id,
                model,
                parent_session_id,
                started_at,
                workspace,
            } = record
        {
            return Some(SessionMetaFields {
                session_id,
                model,
                started_at,
                workspace,
                parent_session_id,
            });
        }
    }
    None
}

/// 由 [`session_meta_from_rotated_sibling`] 抽取的扁平字段。
struct SessionMetaFields {
    session_id: ThreadId,
    model: String,
    started_at: chrono::DateTime<chrono::Utc>,
    workspace: Option<String>,
    parent_session_id: Option<ThreadId>,
}

fn session_contains_discussion(path: &Path, target: &uuid::Uuid) -> bool {
    let body = match std::fs::read_to_string(path) {
        Ok(b) => b,
        Err(_) => return false,
    };
    for line in body.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(RolloutRecord::DiscussionTranscript { discussion_id, .. }) =
            serde_json::from_str::<RolloutRecord>(line)
            && &discussion_id == target
        {
            return true;
        }
    }
    false
}

// ── S5b:rename / fork 真实化 API ────────────────────────────────────────
//
// 存储约定:session 的人可读 name 写到 `<base>/_names/<id>.name`
// (`_names` 是下划线前缀的隐藏子目录,`walk` 只挑选 `.jsonl`,
// 自动忽略)。Fork record 直接 append 到 parent session JSONL 末尾
// (对齐 `replay` 的 append-only 假设)。

/// 递归扫描 `base` 找到 `id` 对应的 JSONL 文件路径。文件第一行必须是
/// `SessionMeta { session_id: id, .. }`,否则跳过(防御错位文件)。
///
/// `Some(path)` 找到,`None` 找不到(包括 base 不存在)。
/// **不**缓存结果 —— TUI 启动后 session 文件可能新增,
/// 因此每次调用都重新 walk。
pub fn find_session_path(base: &Path, id: ThreadId) -> Option<std::path::PathBuf> {
    find_session_path_inner(base, id)
}

/// 会话级对话回退:按 `session_id` 汇聚全部 JSONL 文件(`.N.jsonl` 轮转副本到活跃 `.jsonl`),
/// 截断到 `to_turn_id`(含)之前(`None` = 丢弃最后一个 turn)。
///
/// 用途:`rewind` 工具的 `conversation` / `both` 作用域 —— 引擎每轮
/// 从 rollout 回放重建历史,文件截断后下一个 turn 自然从更短的
/// 历史回放。返回被丢弃的 `Message` 记录数;session 不存在或目标
/// turn 未命中时返回 `Ok(0)`(no-op,调用方可据此提示)。
pub fn truncate_session_after_turn(
    base: &Path,
    session_id: ThreadId,
    to_turn_id: Option<&TurnId>,
) -> Result<usize, zhuye_protocol::RolloutError> {
    let paths = crate::reader::session_files(base, session_id)?;
    crate::writer::truncate_session_files(&paths, to_turn_id)
}

/// 递归查找 `id` 对应 session 的文件,**优先返回活跃文件**(文件名 stem
/// 无 `.N` 轮转后缀),轮转副本仅作兜底。
///
/// 0.10:原实现只看 `extension() == "jsonl"` 就返回第一个命中,而轮转文件
/// `<id>.1.jsonl` / `.2.jsonl` / `.3.jsonl` 的 extension 同样是 `jsonl`,
/// 首行 `SessionMeta` 里 `session_id` 也相同 —— `read_dir` 顺序不定,
/// 于是可能返回轮转副本。连带影响:
/// - `truncate_session_after_turn`(rewind 的 conversation 作用域):截断
///   轮转副本而不是活跃文件 → rewind 静默失效;
/// - `write_fork_record` / `fork_with_history`:fork 标记写到副本,或从
///   副本拷历史(丢掉轮转点之后的全部记录);
/// - `write_checkpoint_record` / `write_rewind_record` / `list_checkpoints`。
///
/// 与 `find_file_by_session_id`(本文件上方)同一套"活跃优先"规则,两处
/// 保持一致。
fn find_session_path_inner(dir: &Path, id: ThreadId) -> Option<std::path::PathBuf> {
    // (候选, 是否活跃)。扫完后优先活跃文件;没有活跃文件才退回副本。
    let mut best: Option<(std::path::PathBuf, bool)> = None;
    fn scan(dir: &Path, id: ThreadId, best: &mut Option<(std::path::PathBuf, bool)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan(&path, id, best);
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(info) = parse_first_session_meta(&path) else {
                continue;
            };
            if info.session_id != id {
                continue;
            }
            // 活跃文件:文件名形如 `<id>.jsonl`,stem 去掉 `.jsonl` 后不含
            //  `.`(轮转副本是 `<id>.N.jsonl`,stem 去掉后是 `<id>.N`)。
            let active = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".jsonl"))
                .is_some_and(|stem| !stem.contains('.'));
            match best {
                // 已拿到活跃文件 → 不需要再找。
                Some((_, true)) => {}
                // 新候选是活跃文件,或当前只是轮转副本 → 替换。
                Some(slot) if active || !slot.1 => *slot = (path, active),
                Some(_) => {}
                None => *best = Some((path, active)),
            }
        }
    }
    scan(dir, id, &mut best);
    best.map(|(p, _)| p)
}

/// 把 `id` 对应 session 改名为 `new_name`。存储到 `<base>/_names/<id>.name`
/// 的 plain text 文件(UTF-8)。重复调用即覆盖(支持"再改一次")。
///
/// `new_name.trim().is_empty()` → `Err(InvalidInput)`,避免写出空文件
/// 让后续 read 误判为"未命名"。
pub fn rename_session(base: &Path, id: ThreadId, new_name: &str) -> std::io::Result<()> {
    if new_name.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "rename: new name cannot be empty",
        ));
    }
    write_session_sidecar(base, id, "name", new_name.as_bytes())
}

/// 读取 `id` 的已命名 session 名。`None` = 未命名(无 .name 文件);
/// `Some(name)` = 已命名。trim 去除尾随换行(`std::fs::write` 不会加
/// `\n`,但 `read_to_string` 也不会;trim 是 defense-in-depth)。
pub fn read_session_name(base: &Path, id: ThreadId) -> std::io::Result<Option<String>> {
    let path = base.join("_names").join(format!("{id}.name"));
    reject_sidecar_link(&path)?;
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 写 `_names`/`_titles` sidecar。目录和目标都不得是符号链接；Unix 用
/// 目录句柄 + `O_NOFOLLOW` 临时文件 + inode 校验，消除桌面端预检后的
/// TOCTOU 窗口。
pub fn write_session_sidecar(
    base: &Path,
    id: ThreadId,
    kind: &str,
    content: &[u8],
) -> std::io::Result<()> {
    if !matches!(kind, "name" | "title") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid sidecar kind",
        ));
    }
    let sidecar_dir = base.join(format!("_{kind}s"));
    match std::fs::symlink_metadata(&sidecar_dir) {
        Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "session sidecar directory is not a plain directory",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Err(error) = std::fs::create_dir(&sidecar_dir) {
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
                let metadata = std::fs::symlink_metadata(&sidecar_dir)?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "session sidecar directory is not a plain directory",
                    ));
                }
            }
        }
        Err(error) => return Err(error),
    }

    #[cfg(unix)]
    {
        use rustix::fs::{self, AtFlags, Mode, OFlags};
        use std::ffi::OsString;
        use std::io::Write;

        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let dir = std::fs::File::from(fs::open(&sidecar_dir, dir_flags, Mode::empty())?);
        let target = OsString::from(format!("{id}.{kind}"));
        let temp = format!(".zhuye-{}.tmp", uuid::Uuid::new_v4());
        let temp_flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut file = std::fs::File::from(fs::openat(
            &dir,
            temp.as_str(),
            temp_flags,
            Mode::from_raw_mode(0o666),
        )?);
        let identity = fs::fstat(&file)?;
        let result = (|| {
            file.write_all(content)?;
            file.sync_all()?;
            let entry = fs::statat(&dir, temp.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            if entry.st_dev != identity.st_dev || entry.st_ino != identity.st_ino {
                return Err(std::io::Error::other("sidecar temporary file was replaced"));
            }
            fs::renameat(&dir, temp.as_str(), &dir, &target).map_err(std::io::Error::other)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
        }
        result
    }

    #[cfg(not(unix))]
    {
        let path = sidecar_dir.join(format!("{id}.{kind}"));
        reject_sidecar_link(&path)?;
        zhuye_fs::write_atomic(&path, content).map_err(std::io::Error::other)
    }
}

fn reject_sidecar_link(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "session sidecar directory is a symlink",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "session sidecar path is a symlink",
        ));
    }
    Ok(())
}

/// 把 `RolloutRecord::Fork` 写到 `parent_id` 对应 session 的 JSONL 末尾,
/// 返回新 session 的 ThreadId。
///
/// 行为细节:
/// - 找不到 parent 文件 → `Err(NotFound)`,错误信息含 UUID,
///   方便 TUI Pill 报错。
/// - `branch_name` 直接写入 record 字段(`Vec<String>` 的
///   participants 留给 v2.x)。
/// - 用 `OpenOptions::create(true).append(true)` —— JSONL 是
///   append-only,重复 fork 不会相互覆盖。
/// - 失败时不回滚已写入的字节(JSONL 单行写入要么完整成功,
///   要么是 NotFound,不存在中间态)。
pub fn write_fork_record(
    base: &Path,
    parent_id: ThreadId,
    branch_name: &str,
) -> std::io::Result<ThreadId> {
    use std::io::Write;

    let parent_path = find_session_path(base, parent_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "parent session {parent_id} not found under {}",
                base.display()
            ),
        )
    })?;
    let new_id = ThreadId::new();
    let record = RolloutRecord::Fork {
        parent_session_id: parent_id,
        branch_name: branch_name.to_string(),
        child_session_id: None,
    };
    let line = crate::redact::serialize_redacted(&record).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&parent_path)?;
    writeln!(f, "{line}")?;
    Ok(new_id)
}

/// v1.2 P2:把父会话「截止 fork 点」的完整历史**原样复制**进一个新建的
/// 子会话 JSONL,并在父子两端标记 `Fork` 关系。返回子 `ThreadId`。
///
/// 与 [`write_fork_record`] 的区别:`write_fork_record` 只往父 JSONL append
/// 一条 marker、返回一个**没有文件**的新 id;`fork_with_history` 真正创建
/// 子 JSONL 并把历史写进去,使得 `zhuye --resume <child_id>` 能在子会话里
/// 看到 fork 点之前的完整对话。
///
/// ## v1.2 P2 改造要点(原样复制)
///
/// 旧版签名要求调用方传入
/// `up_to_messages: &[(MessageRole, String)]`,只能表达纯文本,
/// 会丢失 ToolUse / ToolResult / Image 等结构化块;且 user 消息
/// 从未落盘,调用方只能从内存 history 拼凑 —— 实际并不能正确工作。
///
/// 新版直接从父 JSONL 读取原始 `RolloutRecord` 列表,
/// **逐行原样复制**(保留原 `turn_id` + 完整 content),不再做任何
/// 格式转换。这样:
/// - user 消息(v1.2 P2 已落盘)、assistant 完整 ContentBlocks、Compaction
///   摘要、Checkpoint / Rewind marker 全部无损继承;
/// - 与 `bootstrap_resume` 的回放逻辑完全对称(读同样的 records)。
///
/// ## 设计要点
/// - **子文件首行必须是 `SessionMeta { session_id: child_id, .. }`**,
///   否则 `find_session_path` 找不到子文件。父的 SessionMeta 被跳过,
///   用 child 的新 id + 从父 SessionMeta 继承的 model 替换。
/// - `up_to_turn_id`:`None` = 截至父文件末尾全量复制;
///   `Some(tid)` = 截至该 turn(含)。截断按 `Message` / `Compaction`
///   等 record 携带的 `turn_id` 字段判断 —— 遇到 turn_id 匹配的 record
///   后,该 record 及之前的全部保留,之后的丢弃。
/// - **父 JSONL 也 append 一条 `Fork` marker**(血缘追踪)。
/// - 同步读 + 同步写(不依赖 tokio reactor),CLI 可直接调用。
pub fn fork_with_history(
    base: &Path,
    parent_id: ThreadId,
    branch_name: &str,
    up_to_turn_id: Option<&TurnId>,
) -> std::io::Result<ThreadId> {
    fork_session_with_id_up_to(base, parent_id, ThreadId::new(), branch_name, up_to_turn_id)
}

/// 按给定子会话 ID 从父会话截取至 `up_to_turn_id` 的历史并落盘为兼容 JSONL 分叉副本。
pub fn fork_session_with_id_up_to(
    base: &Path,
    parent_id: ThreadId,
    child_id: ThreadId,
    branch_name: &str,
    up_to_turn_id: Option<&TurnId>,
) -> std::io::Result<ThreadId> {
    use std::io::Write;

    // 1) 校验父会话存在并按时间序读取全部保留文件(含已轮转 `.N.jsonl` 副本与活跃文件,
    //    与 `reader::replay` 同口径;空行跳过,畸形行 skip 不 panic)。
    let parent_paths = crate::reader::session_files(base, parent_id)?;
    if parent_paths.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "parent session {parent_id} not found under {}",
                base.display()
            ),
        ));
    }
    let parent_active_path =
        find_session_path(base, parent_id).unwrap_or_else(|| parent_paths.last().unwrap().clone());
    let mut parent_records: Vec<RolloutRecord> = Vec::new();
    for path in &parent_paths {
        let content = std::fs::read_to_string(path)?;
        parent_records.extend(
            content
                .lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str::<RolloutRecord>(l).ok()),
        );
    }

    // 2) 从父 SessionMeta 提取 model 与 workspace（子会话继承父模型、工作区与父会话血缘）。
    let (parent_model, parent_workspace): (String, Option<String>) = parent_records
        .iter()
        .find_map(|r| match r {
            RolloutRecord::SessionMeta {
                model, workspace, ..
            } => Some((model.clone(), workspace.clone())),
            _ => None,
        })
        .unwrap_or_default();

    // 3) 按传入子会话 ID 计算子文件路径(按当前 UTC 日期分桶)。
    let child_path = crate::path::session_path_at(base, child_id, Utc::now());
    if let Some(parent_dir) = child_path.parent() {
        std::fs::create_dir_all(parent_dir)?;
    }

    // 序列化辅助:经 serialize_redacted 统一做密钥脱敏与大字段截断。
    let to_line =
        |r: &RolloutRecord| crate::redact::serialize_redacted(r).map_err(std::io::Error::other);

    // 4) 先在内存中组装子会话完整内容，最后原子写入文件，避免半写残片。
    let mut child_buf = String::new();

    // 4a) 首行:子会话自己的 SessionMeta(携带 parent_session_id 与继承的 model/workspace)。
    child_buf.push_str(&to_line(&RolloutRecord::SessionMeta {
        session_id: child_id,
        model: parent_model,
        started_at: Utc::now(),
        parent_session_id: Some(parent_id),
        workspace: parent_workspace,
    })?);
    child_buf.push('\n');

    // 4b) 原样遍历父 records,复制到子文件。
    //     - 跳过父 SessionMeta(已用 child_id 重写首行)。
    //     - 跳过父 Fork marker(避免血缘混乱,子文件末尾会写自己的 Fork)。
    //     - up_to_turn_id 截断:命中目标 turn 后,继续复制**同 turn_id**
    //       的后续 records(同一 turn 可能有多条:User + Assistant +
    //       TokenCount),直到 turn_id 变化才停止。
    let mut hit_target = false;
    for r in &parent_records {
        match r {
            RolloutRecord::SessionMeta { .. } | RolloutRecord::Fork { .. } => continue,
            _ => {}
        }
        // 提取该 record 携带的 turn_id(若有)。
        let record_turn_id: Option<&TurnId> = match r {
            RolloutRecord::Message { turn_id, .. }
            | RolloutRecord::Compaction { turn_id, .. }
            | RolloutRecord::Checkpoint { turn_id, .. }
            | RolloutRecord::Rewind { turn_id, .. }
            | RolloutRecord::TokenCount { turn_id, .. }
            | RolloutRecord::HistorySnapshot { turn_id, .. }
            | RolloutRecord::ProvenanceSnapshot { turn_id, .. }
            | RolloutRecord::DynamicContextSnapshot { turn_id, .. }
            | RolloutRecord::ToolExecution { turn_id, .. } => Some(turn_id),
            // v1.x:PlanRequest / PlanReady / PlanRejected / PermissionModeChanged(均为 enum 变体名)
            // 不绑定 turn(plan 生命周期跨 turn),走 None → 不参与 up_to_turn_id
            // 截断,原样复制到子会话。`_` 兜底已覆盖,此处仅为显式说明意图。
            _ => None,
        };
        // 截断判断:若已命中目标 turn 且当前 record 属于不同 turn → 停止。
        if let (Some(target), Some(rt), true) = (up_to_turn_id, record_turn_id, hit_target)
            && rt != target
        {
            break;
        }
        child_buf.push_str(&to_line(r)?);
        child_buf.push('\n');
        // 标记命中:当前 record 的 turn_id == 目标 → 后续同 turn 继续复制。
        if let (Some(target), Some(rt)) = (up_to_turn_id, record_turn_id)
            && rt == target
        {
            hit_target = true;
        }
    }

    // 4c) 子文件末尾:Fork 标记(指向 parent)。
    child_buf.push_str(&to_line(&RolloutRecord::Fork {
        parent_session_id: parent_id,
        branch_name: branch_name.to_string(),
        child_session_id: None,
    })?);
    child_buf.push('\n');
    zhuye_fs::write_atomic(&child_path, child_buf.as_bytes()).map_err(std::io::Error::other)?;

    // 5) 父文件 append 一条 Fork marker(血缘追踪,镜像 `write_fork_record`)。
    let fork_line = to_line(&RolloutRecord::Fork {
        parent_session_id: parent_id,
        branch_name: branch_name.to_string(),
        child_session_id: None,
    })?;
    let mut parent_f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&parent_active_path)?;
    writeln!(parent_f, "{fork_line}")?;

    Ok(child_id)
}

/// v1.2 P0-3:把一条 `Checkpoint` 记录 append 到 `session_id` 的 JSONL。
///
/// 镜像 [`write_fork_record`] 的 append-only 写法:`find_session_path`
/// 定位文件 → `serde_json` 序列化 → append 一行。失败时返回 `io::Error`
/// (NotFound 表示 session 不存在)。
///
/// `sha` 是 `git_auto_commit` 后的 HEAD sha;`label` 可选。返回写入的
/// `Checkpoint` 记录(供 `CheckpointTool` 返回给 LLM)。
pub fn write_checkpoint_record(
    base: &Path,
    session_id: ThreadId,
    turn_id: TurnId,
    sha: &str,
    label: Option<&str>,
) -> std::io::Result<RolloutRecord> {
    use std::io::Write;
    let path = find_session_path(base, session_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session {session_id} not found under {}", base.display()),
        )
    })?;
    let record = RolloutRecord::Checkpoint {
        turn_id,
        sha: sha.to_string(),
        label: label.map(|s| s.to_string()),
        created_at: Utc::now(),
    };
    let line = crate::redact::serialize_redacted(&record).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{line}")?;
    Ok(record)
}

/// v1.2 P0-3:把一条 `Rewind` 记录 append 到 `session_id` 的 JSONL。
///
/// `target_sha` 是回退到的 checkpoint sha;`from_sha` 是回退前的 HEAD
/// sha(便于审计 / 再次前进)。返回写入的 `Rewind` 记录。
pub fn write_rewind_record(
    base: &Path,
    session_id: ThreadId,
    turn_id: TurnId,
    target_sha: &str,
    from_sha: &str,
) -> std::io::Result<RolloutRecord> {
    use std::io::Write;
    let path = find_session_path(base, session_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session {session_id} not found under {}", base.display()),
        )
    })?;
    let record = RolloutRecord::Rewind {
        turn_id,
        target_sha: target_sha.to_string(),
        from_sha: from_sha.to_string(),
        at: Utc::now(),
    };
    let line = crate::redact::serialize_redacted(&record).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{line}")?;
    Ok(record)
}

/// v1.2 P0-3:读 `session_id` 全部 JSONL 文件（含已轮转 `.N.jsonl` 副本与活跃 `.jsonl`）,
/// 返回所有 `Checkpoint` 记录(按 created_at 升序)。`CheckpointTool` 的 `list` action 与
/// `find_checkpoint_for_turn` 共用。
pub fn list_checkpoints(base: &Path, session_id: ThreadId) -> std::io::Result<Vec<RolloutRecord>> {
    let paths = crate::reader::session_files(base, session_id)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for path in paths {
        let body = std::fs::read_to_string(&path)?;
        for line in body.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<RolloutRecord>(line)
                && matches!(rec, RolloutRecord::Checkpoint { .. })
            {
                out.push(rec);
            }
        }
    }
    Ok(out)
}

/// A3:`/rewind-files` —— 读 `session_id` 的 JSONL,找到 `turn_id`
/// 对应 checkpoint 的 sha。匹配规则:
/// - 若存在 `Checkpoint.turn_id == target` 的精确记录,返回其 sha;
/// - 否则返回 `created_at` 最大的(即最近的)checkpoint 的 sha
///   —— 作为「回退到最近一次快照」的合理默认。
///   若没有任何 checkpoint → `None`。
pub fn find_checkpoint_for_turn(
    base: &Path,
    session_id: ThreadId,
    target: &zhuye_protocol::TurnId,
) -> Option<String> {
    let records = list_checkpoints(base, session_id).ok()?;
    let exact = records.iter().rev().find_map(|r| match r {
        RolloutRecord::Checkpoint { turn_id, sha, .. } if turn_id == target => Some(sha.clone()),
        _ => None,
    });
    if exact.is_some() {
        return exact;
    }
    // 兜底:最近的 checkpoint(list_checkpoints 按 created_at 升序)。
    records.iter().rev().find_map(|r| match r {
        RolloutRecord::Checkpoint { sha, .. } => Some(sha.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod title_scan_tests {
    use super::*;

    #[test]
    fn title_scan_state_skips_system_reminders_and_goal_continuation() {
        let mut state = TitleScanState::new();
        state.observe_user_text("<system-reminder>injected context</system-reminder>");
        assert!(state.title().is_none());
        state.observe_user_text("[goal-mode] verification failed");
        assert!(state.title().is_none());
        state.observe_user_text(
            "<system-reminder>AGENTS rules</system-reminder>\n修复认证中间件的超时重试 bug",
        );
        assert_eq!(state.title(), Some("修复认证中间件的超时重试 bug"));
    }
}
