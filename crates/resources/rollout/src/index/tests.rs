//! 模块测试。从原始文件内联的 `#[cfg(test)] mod tests` 迁移而来。

use super::*;
use chrono::{TimeZone, Utc};
use tempfile::tempdir;
use zhuye_protocol::{MessageRole, ThreadId, TurnId};

fn write_session(dir: &Path, day: &str, sid: ThreadId) -> std::io::Result<()> {
    let day_dir = dir.join(day);
    std::fs::create_dir_all(&day_dir)?;
    let path = day_dir.join(format!("{sid}.jsonl"));
    let mut s = String::new();
    s.push_str(&serde_json::to_string(&RolloutRecord::session_meta(sid, "openai/gpt-4o")).unwrap());
    s.push('\n');
    for i in 0..3 {
        s.push_str(
            &serde_json::to_string(&RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::json!(i),
            ))
            .unwrap(),
        );
        s.push('\n');
    }
    std::fs::write(path, s)
}

#[test]
fn lists_session_dirs() {
    let dir = tempdir().unwrap();
    let sid_a = ThreadId::new();
    let sid_b = ThreadId::new();
    write_session(dir.path(), "2026/06/17", sid_a).unwrap();
    write_session(dir.path(), "2026/06/18", sid_b).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 2);
    let ids: Vec<_> = sessions.iter().map(|s| s.session_id).collect();
    assert!(ids.contains(&sid_a));
    assert!(ids.contains(&sid_b));
    // 每个 session 含 3 条 message + 1 条 session_meta => 合计 4 条,3 条 message。
    for s in &sessions {
        assert_eq!(s.message_count, 3);
    }
}

/// 同回合同角色的增量落盘分片不另计消息。
#[test]
fn list_sessions_counts_incremental_assistant_records_as_one_message() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let turn = TurnId::new();
    let step = |content: serde_json::Value| {
        serde_json::to_string(&RolloutRecord::message(
            turn,
            MessageRole::Assistant,
            content,
        ))
        .unwrap()
    };
    let body = format!(
        "{}\n{}\n{}\n",
        serde_json::to_string(&RolloutRecord::session_meta(sid, "m")).unwrap(),
        step(
            serde_json::json!([{"type":"text","text":"先查"},{"type":"tool_use","id":"c","name":"grep","args":{}}])
        ),
        step(
            serde_json::json!([{"type":"tool_result","call_id":"c","output":{"content":[],"is_error":false,"metadata":{},"elapsed_ms":1}}])
        ),
    );
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].message_count, 1,
        "一次回合的两片 assistant 记录只计一条消息"
    );
}

/// v1.x:`list_sessions` 应从首条 User 消息派生 `title`。`write_session`
/// 写的 user 内容是 `json!(i)`(数字),`first_user_message_title` 对非
/// 字符串走 `to_string().trim_matches('"')`,所以首条 `0` → title "0"。
#[test]
fn list_sessions_derives_title_from_first_user_message() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let body = format!(
        "{}\n{}\n",
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "m".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
        serde_json::to_string(&RolloutRecord::message(
            TurnId::new(),
            MessageRole::User,
            serde_json::json!(
                "帮我修复这个 Rust 编译错误,它在 submission_loop 里报 session_id 未定义"
            ),
        ))
        .unwrap(),
    );
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    let title = sessions[0].title.as_ref().expect("title should be derived");
    // 截断到 TITLE_MAX_CHARS(48)并加省略号。
    assert!(
        title.ends_with('…'),
        "long title should be truncated: {title}"
    );
    assert!(title.chars().count() == 49, "48 chars + ellipsis: {title}"); // 48 + 1
}

/// 无 User 消息的会话 → `title = None`(空会话 / 只有 SessionMeta)。
#[test]
fn list_sessions_no_title_when_no_user_message() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    // 只有 SessionMeta,没有任何 User 消息。
    let body = serde_json::to_string(&RolloutRecord::SessionMeta {
        session_id: sid,
        model: "m".into(),
        started_at: chrono::Utc::now(),
        parent_session_id: None,
        workspace: None,
    })
    .unwrap();
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0].title.is_none(), "empty session has no title");
}

/// v1.x:user 消息的 block 数组格式(`[{"type":"text","text":..}]`)必须
/// 提取 text 块文本派生标题 —— 此前走 `to_string()` 会把整段 JSON
/// 序列化结果当标题,列表里满屏 `[{"type":"text"...`。
#[test]
fn list_sessions_derives_title_from_block_array_content() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let body = format!(
        "{}\n{}\n",
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "m".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
        serde_json::to_string(&RolloutRecord::message(
            TurnId::new(),
            MessageRole::User,
            // 新格式:block 数组。混入一个 image 块验证只取 text 块。
            serde_json::json!([
                {"type": "text", "text": "帮我把 checkpoint 的 tag 方案移植进框架"},
                {"type": "image", "data": [1, 2, 3], "mime_type": "image/png"},
            ]),
        ))
        .unwrap(),
    );
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    let title = sessions[0].title.as_deref().unwrap_or_default();
    assert_eq!(title, "帮我把 checkpoint 的 tag 方案移植进框架");
    assert!(
        !title.contains("type") && !title.contains("mime_type"),
        "block array must not leak JSON keys into title: {title}"
    );
}

/// `extract_message_text` 的三态直测:字符串 / block 数组 / 数字回退。
#[test]
fn extract_message_text_covers_three_shapes() {
    // 旧格式:纯字符串。
    assert_eq!(
        extract_message_text(&serde_json::json!("plain text")),
        "plain text"
    );
    // 新格式:多 text 块按序拼接(derive_title 后续会折叠空白)。
    assert_eq!(
        extract_message_text(&serde_json::json!([
            {"type": "text", "text": "first"},
            {"type": "text", "text": "second"},
        ])),
        "first\nsecond"
    );
    // 数组里没有 text 块 → 回退序列化串(至少不返回空)。
    assert!(
        extract_message_text(&serde_json::json!([
            {"type": "image", "data": [], "mime_type": "image/png"}
        ]))
        .contains("image")
    );
    // 数字 / 对象:旧回退口径不变(去首尾引号)。
    assert_eq!(extract_message_text(&serde_json::json!(42)), "42");
}

/// `resolve_display_title` 口径:自定义名 > 派生标题;未命名回落 derived;
/// `.name` 为空文件按未命名处理。
#[test]
fn resolve_display_title_prefers_custom_name() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let derived = Some("derived".to_string());

    // 未命名 → 派生标题。
    assert_eq!(
        resolve_display_title(dir.path(), sid, derived.clone()).as_deref(),
        Some("derived")
    );

    // 命名后 → 自定义名优先。
    rename_session(dir.path(), sid, "my session").unwrap();
    assert_eq!(
        resolve_display_title(dir.path(), sid, derived.clone()).as_deref(),
        Some("my session")
    );

    // 空 .name 文件(手写产生)→ 按未命名,回退派生标题。
    let names_dir = dir.path().join("_names");
    std::fs::create_dir_all(&names_dir).unwrap();
    std::fs::write(names_dir.join(format!("{sid}.name")), "  \n").unwrap();
    assert_eq!(
        resolve_display_title(dir.path(), sid, derived).as_deref(),
        Some("derived")
    );

    // 两者皆无 → None(调用方自行回落,如显示 thread id)。
    let unnamed = ThreadId::new();
    assert_eq!(resolve_display_title(dir.path(), unnamed, None), None);
}

#[test]
fn missing_base_returns_empty() {
    let dir = tempdir().unwrap();
    let sessions = list_sessions(&dir.path().join("does/not/exist")).unwrap();
    assert!(sessions.is_empty());
}

#[test]
fn skips_files_without_session_meta() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let bogus = day_dir.join("bogus.jsonl");
    std::fs::write(bogus, "not json\n").unwrap();
    let sessions = list_sessions(dir.path()).unwrap();
    assert!(sessions.is_empty(), "should skip bogus file");
}

/// v1.x 修复:首条 UserInput 前落盘的 `PermissionModeChanged` 占据物理首行
/// (写路径已加守卫,此处覆盖存量坏文件)。前缀窗口扫描应从第 2 条非空行
/// 恢复 SessionMeta —— 会话重新出现在列表里且 workspace 归属不丢。
#[test]
fn recovers_meta_within_prefix_window_when_leading_mode_change() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();

    let mode_line = serde_json::to_string(&RolloutRecord::PermissionModeChanged {
        from: zhuye_protocol::PermissionMode::Auto,
        to: zhuye_protocol::PermissionMode::Plan,
        at: Utc::now(),
    })
    .unwrap();
    let meta_line = serde_json::to_string(&RolloutRecord::SessionMeta {
        session_id: sid,
        model: "openai/gpt-4o".into(),
        started_at: Utc::now(),
        parent_session_id: None,
        workspace: Some("/tmp/proj".into()),
    })
    .unwrap();
    let msg_line = serde_json::to_string(&RolloutRecord::message(
        TurnId::new(),
        MessageRole::User,
        serde_json::json!("帮我规划官网"),
    ))
    .unwrap();
    let path = day_dir.join(format!("{sid}.jsonl"));
    std::fs::write(path, format!("{mode_line}\n{meta_line}\n{msg_line}\n")).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1, "meta on line 2 should be recovered");
    let s = &sessions[0];
    assert_eq!(s.session_id, sid);
    assert_eq!(s.workspace.as_deref(), Some("/tmp/proj"));
    // 3 条非空行(1 mode + 1 meta + 1 message),meta 行减 1 → 2。
    assert_eq!(s.message_count, 2);
}

/// 窗口边界:SessionMeta 之后的无 meta 文件不因窗口扫描而复活;meta 排在
/// 窗口(8 条非空行)之外时同样放弃 —— 真正的 meta 首行文件不应有 8 条以上
/// 前置记录,超出即数据异常,维持跳过 + warn 的保守行为。
#[test]
fn prefix_window_scan_gives_up_out_of_window() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();

    // 10 条 message 前置 + meta 在第 11 行(超出窗口)。
    let mut body = String::new();
    for i in 0..10 {
        body.push_str(
            &serde_json::to_string(&RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::json!(format!("m{i}")),
            ))
            .unwrap(),
        );
        body.push('\n');
    }
    body.push_str(
        &serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "m".into(),
            started_at: Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    );
    body.push('\n');
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert!(
        sessions.is_empty(),
        "meta beyond window should stay skipped"
    );
}

/// 恢复路径:当活动 `<id>.jsonl` 的第一行不是 `SessionMeta`(rotated
/// session 在修复前的 orphan 状态)时,索引回退到同辈 rotated 文件
/// (`.1.jsonl`) 以恢复 meta,使该 session 仍出现在 `/session` 列表中。
#[test]
fn recovers_meta_from_rotated_sibling() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let started = Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap();

    // `.1.jsonl` 在第一行携带原始 SessionMeta。
    let rotated = day_dir.join(format!("{sid}.1.jsonl"));
    let meta_line = serde_json::to_string(&RolloutRecord::SessionMeta {
        session_id: sid,
        model: "openai/gpt-4o".into(),
        started_at: started,
        parent_session_id: None,
        workspace: None,
    })
    .unwrap();
    std::fs::write(
        &rotated,
        format!(
            "{meta_line}\n{}\n",
            serde_json::to_string(&RolloutRecord::message(
                TurnId::new(),
                MessageRole::User,
                serde_json::json!("old"),
            ))
            .unwrap()
        ),
    )
    .unwrap();

    // 活动文件:以 Message 开头(orphan 状态),2 条消息行。
    let active = day_dir.join(format!("{sid}.jsonl"));
    let msg = serde_json::to_string(&RolloutRecord::message(
        TurnId::new(),
        MessageRole::User,
        serde_json::json!("recent"),
    ))
    .unwrap();
    std::fs::write(&active, format!("{msg}\n{msg}\n")).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1, "should recover the orphaned session");
    assert_eq!(sessions[0].session_id, sid);
    assert_eq!(sessions[0].model, "openai/gpt-4o");
    // message_count 取自活动文件(2 行,均为消息)。
    assert_eq!(sessions[0].message_count, 2);
}

/// 当较新的轮转分片（`.1.jsonl`）首行含非法 UTF-8 导致读行失败时，不得用 `.ok()?`
/// 提前终止扫描，应继续尝试 `.2.jsonl` 并成功恢复 `SessionMeta`。
#[test]
fn recovers_meta_from_later_rotated_sibling_when_earlier_shard_has_invalid_utf8() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let started = Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap();

    // `.1.jsonl` 首行损坏（非 UTF-8 字节），触发 BufRead::read_line Err。
    std::fs::write(day_dir.join(format!("{sid}.1.jsonl")), b"\xff\xfe\nbad\n").unwrap();

    // `.2.jsonl` 仍完整保存原始 SessionMeta。
    let meta_line = serde_json::to_string(&RolloutRecord::SessionMeta {
        session_id: sid,
        model: "anthropic/claude-sonnet".into(),
        started_at: started,
        parent_session_id: None,
        workspace: None,
    })
    .unwrap();
    std::fs::write(
        day_dir.join(format!("{sid}.2.jsonl")),
        format!("{meta_line}\n"),
    )
    .unwrap();

    let active = day_dir.join(format!("{sid}.jsonl"));
    let msg = serde_json::to_string(&RolloutRecord::message(
        TurnId::new(),
        MessageRole::User,
        serde_json::json!("recent"),
    ))
    .unwrap();
    std::fs::write(&active, format!("{msg}\n")).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "应跳过首行损坏的分片并从 .2.jsonl 恢复会话"
    );
    assert_eq!(sessions[0].session_id, sid);
    assert_eq!(sessions[0].model, "anthropic/claude-sonnet");
    assert_eq!(
        sessions[0].message_count, 1,
        "必须经 active 文件的 rotated sibling 恢复而非丢失 active 消息计数"
    );
    assert_eq!(sessions[0].title.as_deref(), Some("recent"));
}

/// v0.2.4: `list_sessions_with_discussion` 只列出包含指定 `discussion_id`
/// 的 `DiscussionTranscript` record 的 session。
#[test]
fn list_sessions_with_discussion_filters_by_id() {
    use uuid::Uuid;
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();

    let target_disc = Uuid::new_v4();
    let other_disc = Uuid::new_v4();

    // Session 1: 包含 target discussion_id 的 transcript
    let sid_a = ThreadId::new();
    let path_a = day_dir.join(format!("{sid_a}.jsonl"));
    let body_a = format!(
        "{}\n{}\n",
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid_a,
            model: "openai/gpt-4o".into(),
            started_at: Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
        serde_json::to_string(&RolloutRecord::DiscussionTranscript {
            discussion_id: target_disc,
            mode: "sequential".into(),
            participants: vec!["a".into(), "b".into()],
            agent_id: None,
            transcript: serde_json::json!([{"id":0,"from":"a","kind":"utterance","content":"hi"}]),
        })
        .unwrap(),
    );
    std::fs::write(&path_a, body_a).unwrap();

    // Session 2: 不包含 target,只有 other discussion_id
    let sid_b = ThreadId::new();
    let path_b = day_dir.join(format!("{sid_b}.jsonl"));
    let body_b = format!(
        "{}\n{}\n",
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid_b,
            model: "anthropic/claude".into(),
            started_at: Utc.with_ymd_and_hms(2026, 6, 18, 13, 0, 0).unwrap(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
        serde_json::to_string(&RolloutRecord::DiscussionTranscript {
            discussion_id: other_disc,
            mode: "concurrent".into(),
            participants: vec!["x".into()],
            agent_id: None,
            transcript: serde_json::json!([]),
        })
        .unwrap(),
    );
    std::fs::write(&path_b, body_b).unwrap();

    // target_disc 应只命中 sid_a
    let filtered = list_sessions_with_discussion(dir.path(), &target_disc.to_string()).unwrap();
    assert_eq!(filtered.len(), 1, "should match only sid_a");
    assert_eq!(filtered[0].session_id, sid_a);

    // other_disc 应只命中 sid_b
    let filtered = list_sessions_with_discussion(dir.path(), &other_disc.to_string()).unwrap();
    assert_eq!(filtered.len(), 1, "should match only sid_b");
    assert_eq!(filtered[0].session_id, sid_b);

    // 不存在的 uuid → 空
    let unknown = Uuid::new_v4();
    let filtered = list_sessions_with_discussion(dir.path(), &unknown.to_string()).unwrap();
    assert!(filtered.is_empty());

    // 无效的 uuid 字符串 → 静默空(trace warn)
    let filtered = list_sessions_with_discussion(dir.path(), "not-a-uuid").unwrap();
    assert!(filtered.is_empty());
}

#[test]
fn newest_first_ordering() {
    let dir = tempdir().unwrap();
    let older = Utc.with_ymd_and_hms(2026, 6, 17, 12, 0, 0).unwrap();
    let newer = Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap();
    let sid_old = ThreadId::new();
    let sid_new = ThreadId::new();

    // 通过 session_path_at 直接写入,显式控制 started_at。
    let path_old = crate::path::session_path_at(dir.path(), sid_old, older);
    let path_new = crate::path::session_path_at(dir.path(), sid_new, newer);
    std::fs::create_dir_all(path_old.parent().unwrap()).unwrap();
    std::fs::create_dir_all(path_new.parent().unwrap()).unwrap();
    std::fs::write(
        &path_old,
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid_old,
            model: "m".into(),
            started_at: older,
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &path_new,
        serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid_new,
            model: "m".into(),
            started_at: newer,
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    )
    .unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].session_id, sid_new, "newest first");
    assert_eq!(sessions[1].session_id, sid_old);
}

/// v1.x workspace 归属:`list_sessions_in_workspace` 只返回 `SessionMeta.workspace`
/// 精确匹配的 session;`workspace = None` 的旧 session 在过滤下**不返回**
/// (归属在创建时确定,未归属会话只出现在全量列表里)。
#[test]
fn list_sessions_in_workspace_filters_by_exact_match() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/06/18");
    std::fs::create_dir_all(&day_dir).unwrap();

    // 写 3 条 session:proj-a、proj-b、未归属(workspace = None)。
    let sid_a = ThreadId::new();
    let sid_b = ThreadId::new();
    let sid_none = ThreadId::new();
    let bodies: [(&ThreadId, Option<String>); 3] = [
        (&sid_a, Some("/tmp/proj-a".into())),
        (&sid_b, Some("/tmp/proj-b".into())),
        (&sid_none, None),
    ];
    for (sid, workspace) in &bodies {
        std::fs::write(
            day_dir.join(format!("{sid}.jsonl")),
            serde_json::to_string(&RolloutRecord::SessionMeta {
                session_id: **sid,
                model: "m".into(),
                started_at: chrono::Utc::now(),
                parent_session_id: None,
                workspace: workspace.clone(),
            })
            .unwrap(),
        )
        .unwrap();
    }

    // 全量列表仍含 3 条(兼容既有行为)。
    let all = list_sessions(dir.path()).unwrap();
    assert_eq!(all.len(), 3);

    // 过滤 proj-a → 只有 sid_a。
    let in_a = list_sessions_in_workspace(dir.path(), "/tmp/proj-a").unwrap();
    assert_eq!(in_a.len(), 1);
    assert_eq!(in_a[0].session_id, sid_a);
    assert_eq!(in_a[0].workspace.as_deref(), Some("/tmp/proj-a"));

    // 过滤 proj-b → 只有 sid_b。
    let in_b = list_sessions_in_workspace(dir.path(), "/tmp/proj-b").unwrap();
    assert_eq!(in_b.len(), 1);
    assert_eq!(in_b[0].session_id, sid_b);

    // 未归属 session 在过滤下不可见 —— 精确匹配保证 None != Some(ws)。
    let in_none = list_sessions_in_workspace(dir.path(), "/tmp/other").unwrap();
    assert!(in_none.iter().all(|s| s.session_id != sid_none));
}

// ── v0.4: resolve_session_index ──

/// 准备一个含 N 条 session 的 tmpdir,返回 (dir, ids_newest_to_oldest)。
fn prepare_n_sessions(n: usize) -> (tempfile::TempDir, Vec<ThreadId>) {
    let dir = tempdir().unwrap();
    let mut ids = Vec::new();
    for i in 0..n {
        let sid = ThreadId::new();
        let started = Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, i as u32).unwrap();
        let path = crate::path::session_path_at(dir.path(), sid, started);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string(&RolloutRecord::SessionMeta {
                session_id: sid,
                model: "m".into(),
                started_at: started,
                parent_session_id: None,
                workspace: None,
            })
            .unwrap(),
        )
        .unwrap();
        ids.push(sid);
    }
    // newest first(对应 `list_sessions` 排序)
    ids.reverse();
    (dir, ids)
}

/// `-c` 选最新一条(list_sessions 已排序 newest first → [0])。
#[test]
fn resolve_session_index_continue_last_picks_newest() {
    let (dir, ids) = prepare_n_sessions(3);
    let picked = resolve_session_index(dir.path(), true, None).unwrap();
    assert_eq!(picked, ids[0]);
}

/// `-r 1` 等价 `-c`(都是最新)。
#[test]
fn resolve_session_index_resume_by_one_picks_newest() {
    let (dir, ids) = prepare_n_sessions(3);
    let picked = resolve_session_index(dir.path(), false, Some(1)).unwrap();
    assert_eq!(picked, ids[0]);
}

/// `-r 2` 选次新。
#[test]
fn resolve_session_index_resume_by_two_picks_second_newest() {
    let (dir, ids) = prepare_n_sessions(3);
    let picked = resolve_session_index(dir.path(), false, Some(2)).unwrap();
    assert_eq!(picked, ids[1]);
}

/// `-r 99` 越界 → Err(包含 "only N sessions")。
#[test]
fn resolve_session_index_resume_by_out_of_range_errors() {
    let (dir, _ids) = prepare_n_sessions(2);
    let r = resolve_session_index(dir.path(), false, Some(99));
    assert!(r.is_err());
    let msg = format!("{:#}", r.unwrap_err());
    assert!(msg.contains("only 2 sessions"), "got: {msg}");
}

/// `-r 0` → 报错(序号必须 ≥ 1)。
#[test]
fn resolve_session_index_resume_by_zero_rejected() {
    let (dir, _ids) = prepare_n_sessions(2);
    let r = resolve_session_index(dir.path(), false, Some(0));
    assert!(r.is_err());
}

/// 列表为空 → Err。
#[test]
fn resolve_session_index_empty_dir_errors() {
    let dir = tempdir().unwrap();
    let r = resolve_session_index(dir.path(), true, None);
    assert!(r.is_err());
    assert!(format!("{:#}", r.unwrap_err()).contains("no sessions found"));
}

/// 同时传 `-c` 和 `-r` → Err(互斥)。
#[test]
fn resolve_session_index_continue_last_and_resume_by_mutually_exclusive() {
    let (dir, _ids) = prepare_n_sessions(2);
    let r = resolve_session_index(dir.path(), true, Some(1));
    assert!(r.is_err());
}

/// 两者都为 None → Err(交给 caller 决定 fallback)。
#[test]
fn resolve_session_index_neither_flag_errors() {
    let (dir, _ids) = prepare_n_sessions(2);
    let r = resolve_session_index(dir.path(), false, None);
    assert!(r.is_err());
}

// ── S5b:find_session_path / rename_session / read_session_name / write_fork_record ─

/// `find_session_path` 找到 prepare_n_sessions 写下的 JSONL,SessionMeta 匹配。
#[test]
fn find_session_path_resolves_to_existing_jsonl() {
    let (dir, ids) = prepare_n_sessions(3);
    let p = find_session_path(dir.path(), ids[0]).expect("should find");
    assert!(
        p.ends_with(format!("{}.jsonl", ids[0]).as_str()),
        "got: {p:?}"
    );
    assert!(p.is_file());
}

/// 回归(0.10):轮转副本与活跃文件同时存在时,`find_session_path` 必须
/// 返回**活跃文件**。
///
/// 修复前只看 `extension() == "jsonl"` 就返回 `read_dir` 顺序里的第一个
/// 命中,而 `<id>.1.jsonl` 的 extension 同样是 `jsonl`、首行 SessionMeta
/// 里 session_id 也相同 —— 于是可能返回轮转副本。连带 rewind / fork /
/// checkpoint 写全部落到副本上,对活跃会话静默失效。
#[test]
fn find_session_path_prefers_active_over_rotated() {
    let (dir, ids) = prepare_n_sessions(1);
    let id = ids[0];
    // session 文件按日期分目录存放,先定位真正的活跃文件。
    let active = find_session_path(dir.path(), id).expect("先定位活跃文件");
    let parent = active.parent().unwrap().to_path_buf();

    // 在同一目录造 3 个轮转副本(用真实 RolloutRecord 保证 SessionMeta
    // 字段与解析器一致)。
    let meta = || RolloutRecord::SessionMeta {
        session_id: id,
        model: "m".into(),
        started_at: chrono::Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap(),
        parent_session_id: None,
        workspace: None,
    };
    for n in 1..=3 {
        let rotated = parent.join(format!("{id}.{n}.jsonl"));
        std::fs::write(&rotated, serde_json::to_string(&meta()).unwrap()).unwrap();
        assert!(rotated.is_file());
    }

    let p = find_session_path(dir.path(), id).expect("should find");
    assert_eq!(p, active, "必须优先返回活跃文件而非轮转副本,得到: {p:?}");
}

/// 回归(0.10):只有轮转副本时(活跃文件丢失)应退回副本而不是 None。
/// 这保证崩溃 / 误删后的降级路径仍能定位到数据。
#[test]
fn find_session_path_falls_back_to_rotated() {
    let (dir, ids) = prepare_n_sessions(1);
    let id = ids[0];
    let active = find_session_path(dir.path(), id).expect("先定位活跃文件");
    let parent = active.parent().unwrap().to_path_buf();
    // 删掉活跃文件,只留一个轮转副本。
    std::fs::remove_file(&active).unwrap();
    let rotated = parent.join(format!("{id}.2.jsonl"));
    let meta = RolloutRecord::SessionMeta {
        session_id: id,
        model: "m".into(),
        started_at: chrono::Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap(),
        parent_session_id: None,
        workspace: None,
    };
    std::fs::write(&rotated, serde_json::to_string(&meta).unwrap()).unwrap();

    let p = find_session_path(dir.path(), id).expect("应退回轮转副本");
    assert_eq!(p, rotated);
}

/// `find_session_path` 找不到随机 UUID → None(不 panic)。
#[test]
fn find_session_path_returns_none_for_unknown_id() {
    let (dir, _ids) = prepare_n_sessions(2);
    let bogus = ThreadId::new();
    assert!(find_session_path(dir.path(), bogus).is_none());
}

/// `rename_session` + `read_session_name` round-trip:写后能读回,
/// 重复写(再 rename)覆盖前值。
#[test]
fn rename_session_round_trip() {
    let (dir, ids) = prepare_n_sessions(1);
    let id = ids[0];
    // 初始未命名 → read 返回 None。
    assert_eq!(read_session_name(dir.path(), id).unwrap(), None);
    // 第一次 rename。
    rename_session(dir.path(), id, "my-debug").unwrap();
    assert_eq!(
        read_session_name(dir.path(), id).unwrap().as_deref(),
        Some("my-debug")
    );
    // 第二次 rename 覆盖。
    rename_session(dir.path(), id, "production").unwrap();
    assert_eq!(
        read_session_name(dir.path(), id).unwrap().as_deref(),
        Some("production")
    );
}

#[cfg(unix)]
#[test]
fn rename_session_replaces_sidecar_links_without_following_them() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("protected");
    std::fs::write(&victim, "original").unwrap();

    let names = dir.path().join("_names");
    symlink(&victim, &names).unwrap();
    assert!(rename_session(dir.path(), ThreadId::new(), "name").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
    std::fs::remove_file(&names).unwrap();

    std::fs::create_dir(&names).unwrap();
    let target = names.join(format!("{}.name", ThreadId::new()));
    symlink(&victim, &target).unwrap();
    let id = target.file_stem().unwrap().to_str().unwrap();
    let id = ThreadId::parse_str(id).unwrap();
    rename_session(dir.path(), id, "name").unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
    assert!(
        !std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn session_sidecar_writer_replaces_links_without_following_them() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("protected");
    std::fs::write(&victim, "original").unwrap();
    let titles = dir.path().join("_titles");
    std::fs::create_dir(&titles).unwrap();
    let id = ThreadId::new();
    symlink(&victim, titles.join(format!("{id}.title"))).unwrap();

    crate::index::write_session_sidecar(dir.path(), id, "title", b"generated").unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
    assert_eq!(
        std::fs::read_to_string(titles.join(format!("{id}.title"))).unwrap(),
        "generated"
    );
}

/// `rename_session` 拒空名字 —— 避免写出空文件让 read 误判。
#[test]
fn rename_session_rejects_empty_name() {
    let (dir, ids) = prepare_n_sessions(1);
    assert!(rename_session(dir.path(), ids[0], "").is_err());
    assert!(rename_session(dir.path(), ids[0], "   \t  ").is_err());
    // 拒空后 _names/ 目录不应被创建(或创建了但没 .name 文件)。
    let names_dir = dir.path().join("_names");
    let entries: Vec<_> = std::fs::read_dir(&names_dir).map_or_else(
        |_| Default::default(),
        |rd| rd.filter_map(|e| e.ok()).collect(),
    );
    for e in &entries {
        assert!(e.path().extension().and_then(|s| s.to_str()) == Some("name"));
    }
}

/// `write_fork_record` 写一条 Fork record 到 parent JSONL 末尾,
/// 返回新 ThreadId 且新 id 与 parent 不同。
#[test]
fn write_fork_record_appends_to_parent() {
    // 手工写一个**带换行**的 SessionMeta 文件;`prepare_n_sessions`
    // 不带换行,会让 fork 写入后 SessionMeta 与 fork 黏成一行,
    // `parse_first_session_meta` 失灵。
    let dir = tempdir().unwrap();
    let parent = ThreadId::new();
    let started = Utc.with_ymd_and_hms(2026, 6, 18, 12, 0, 0).unwrap();
    let path = crate::path::session_path_at(dir.path(), parent, started);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = String::new();
    body.push_str(
        &serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: parent,
            model: "m".into(),
            started_at: started,
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    );
    body.push('\n');
    std::fs::write(&path, body).unwrap();

    let new_id = write_fork_record(dir.path(), parent, "explorer").unwrap();
    assert_ne!(new_id, parent);

    // 读回文件,扫所有 line 找 Fork record。
    let body = std::fs::read_to_string(&path).unwrap();
    let mut found_fork = false;
    for line in body.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(RolloutRecord::Fork {
            parent_session_id,
            branch_name,
            child_session_id: _,
        }) = serde_json::from_str::<RolloutRecord>(line)
        {
            assert_eq!(parent_session_id, parent);
            assert_eq!(branch_name, "explorer");
            found_fork = true;
        }
    }
    assert!(found_fork, "no Fork record found in body: {body}");
}

/// `write_fork_record` parent 不存在 → Err(NotFound) 含 UUID 字符串,
/// 让 TUI Pill 友好显示。
#[test]
fn write_fork_record_errors_on_missing_parent() {
    let (dir, _ids) = prepare_n_sessions(1);
    let bogus = ThreadId::new();
    let r = write_fork_record(dir.path(), bogus, "any");
    assert!(r.is_err());
    let err = r.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    let msg = format!("{err}");
    assert!(msg.contains(&bogus.to_string()), "err msg: {msg}");
}

/// A3:`find_checkpoint_for_turn` 精确匹配 turn_id → 返回对应 sha;
/// 未匹配 → 兜底返回最近的 checkpoint sha;无 checkpoint → None。
#[test]
fn find_checkpoint_for_turn_exact_and_fallback() {
    let (dir, ids) = prepare_n_sessions(1);
    let sid = ids[0];
    // prepare_n_sessions 写下 SessionMeta 时末尾不带换行,
    // 这里补一个换行,让后续 append 的 Checkpoint 行落到新行。
    if let Some(p) = find_session_path(dir.path(), sid) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f).unwrap();
    }
    let turn_a = TurnId::new();
    let turn_b = TurnId::new();
    let r1 = write_checkpoint_record(dir.path(), sid, turn_a, "shaAAA", None);
    assert!(r1.is_ok(), "first write failed: {r1:?}");
    let r2 = write_checkpoint_record(dir.path(), sid, turn_b, "shaBBB", None);
    assert!(r2.is_ok(), "second write failed: {r2:?}");

    let got = find_checkpoint_for_turn(dir.path(), sid, &turn_a).unwrap();
    assert_eq!(got, "shaAAA");
    let got = find_checkpoint_for_turn(dir.path(), sid, &turn_b).unwrap();
    assert_eq!(got, "shaBBB");
    let unknown = TurnId::new();
    let got = find_checkpoint_for_turn(dir.path(), sid, &unknown).unwrap();
    assert_eq!(got, "shaBBB");
}

#[test]
fn find_checkpoint_for_turn_none_when_no_checkpoints() {
    let (dir, ids) = prepare_n_sessions(1);
    let sid = ids[0];
    let t = TurnId::new();
    assert_eq!(find_checkpoint_for_turn(dir.path(), sid, &t), None);
}

// ── truncate_session_after_turn(rewind 工具 conversation 作用域的核心)──

#[test]
fn truncate_session_after_turn_drops_target_turn_and_after() {
    let (dir, ids) = prepare_n_sessions(1);
    let sid = ids[0];
    let path = find_session_path(dir.path(), sid).unwrap();

    // 追加两个 turn 的 Message:turn_a 一条、turn_b 两条。
    // prepare_n_sessions 写 SessionMeta 时末尾不带换行,先补一个。
    let turn_a = TurnId::new();
    let turn_b = TurnId::new();
    let mut extra = String::from("\n");
    for (tid, n) in [(turn_a, 1usize), (turn_b, 2usize)] {
        for i in 0..n {
            extra.push_str(
                &serde_json::to_string(&RolloutRecord::message(
                    tid,
                    MessageRole::Assistant,
                    serde_json::json!({ "i": i }),
                ))
                .unwrap(),
            );
            extra.push('\n');
        }
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(f, "{extra}").unwrap();

    // 截断到 turn_b(含)之前 → 丢弃 turn_b 的 2 条 Message。
    let dropped = truncate_session_after_turn(dir.path(), sid, Some(&turn_b)).unwrap();
    assert_eq!(dropped, 2);

    // 文件只剩 SessionMeta + turn_a 的 1 条 Message;`.bak` 备份已生成。
    let body = std::fs::read_to_string(&path).unwrap();
    let non_empty = body.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(non_empty, 2, "body after truncate: {body}");
    assert!(body.contains(&turn_a.to_string()));
    assert!(!body.contains(&turn_b.to_string()));
    let has_backup = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().ends_with(".bak"));
    assert!(has_backup, "rewind backup must be kept");

    // 目标 turn 不存在 → no-op 返回 0(文件不变)。
    let before = std::fs::read_to_string(&path).unwrap();
    let dropped = truncate_session_after_turn(dir.path(), sid, Some(&TurnId::new())).unwrap();
    assert_eq!(dropped, 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

    // session 不存在 → Ok(0),不报错。
    let dropped = truncate_session_after_turn(dir.path(), ThreadId::new(), None).unwrap();
    assert_eq!(dropped, 0);
}

#[test]
fn truncate_session_after_turn_none_drops_last_turn() {
    let (dir, ids) = prepare_n_sessions(1);
    let sid = ids[0];
    let path = find_session_path(dir.path(), sid).unwrap();
    let turn_a = TurnId::new();
    let turn_b = TurnId::new();
    let mut extra = String::from("\n");
    for tid in [turn_a, turn_b] {
        extra.push_str(
            &serde_json::to_string(&RolloutRecord::message(
                tid,
                MessageRole::Assistant,
                serde_json::json!("x"),
            ))
            .unwrap(),
        );
        extra.push('\n');
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(f, "{extra}").unwrap();

    // None = 丢弃最后一个 turn(turn_b)。
    let dropped = truncate_session_after_turn(dir.path(), sid, None).unwrap();
    assert_eq!(dropped, 1);
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(body.contains(&turn_a.to_string()));
    assert!(!body.contains(&turn_b.to_string()));
}

// ── v1.x:TokenCount 聚合测试 ────────────────────────────────────────

use zhuye_protocol::TokenUsage;

/// 写一条 `RolloutRecord::TokenCount` 单行 JSONL。
/// v1.x:`model` / `provider` 可选(模型级统计字段;旧记录为 None)。
fn token_count_line(usage: TokenUsage, cost_usd: Option<f64>) -> String {
    serde_json::to_string(&RolloutRecord::TokenCount {
        turn_id: TurnId::new(),
        usage,
        cost_usd,
        model: None,
        provider: None,
        at: chrono::Utc::now(),
    })
    .unwrap()
}

/// v1.x:`list_sessions` 应从每条 `TokenCount` 记录聚合 input / output /
/// total 三项(`saturating_add` 累加)。
#[test]
fn list_sessions_aggregates_token_count_from_records() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/07/31");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();

    let mut body = String::new();
    body.push_str(
        &serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "openai/gpt-4o".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    );
    body.push('\n');
    // 3 条 TokenCount:input 1000/200/300,output 200/50/100,total 1200/250/400。
    for (i, o, t) in [(1000u32, 200u32, 1200u32), (200, 50, 250), (300, 100, 400)] {
        body.push_str(&token_count_line(
            TokenUsage {
                input_tokens: i,
                output_tokens: o,
                cached_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: t,
            },
            None,
        ));
        body.push('\n');
    }
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!(s.input_tokens, 1500, "1000+200+300");
    assert_eq!(s.output_tokens, 350, "200+50+100");
    assert_eq!(s.total_tokens, 1850, "1200+250+400");
    assert_eq!(s.cost_usd, None, "no cost_usd on any record → None");
}

/// v1.x:每条 `TokenCount` 带 `cost_usd` → `SessionInfo.cost_usd` 为求和。
#[test]
fn list_sessions_sums_cost_usd_across_turns() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/07/31");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();

    let mut body = String::new();
    body.push_str(
        &serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "openai/gpt-4o".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    );
    body.push('\n');
    for c in [0.01f64, 0.008, 0.0054] {
        body.push_str(&token_count_line(
            TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                cached_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 120,
            },
            Some(c),
        ));
        body.push('\n');
    }
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    let cost = sessions[0].cost_usd.expect("cost should be present");
    // 0.01 + 0.008 + 0.0054 = 0.0234;f64 精度比较用 approx epsilon。
    assert!((cost - 0.0234).abs() < 1e-9, "cost sum mismatch: {cost}");
}

/// v1.x:旧 session(jsonl 无任何 TokenCount 记录)→ 4 个新字段为 0 / None,
/// 向后兼容。
#[test]
fn list_sessions_token_count_zero_for_old_rollouts() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/07/31");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();

    let mut body = String::new();
    body.push_str(
        &serde_json::to_string(&RolloutRecord::SessionMeta {
            session_id: sid,
            model: "m".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: None,
            workspace: None,
        })
        .unwrap(),
    );
    body.push('\n');
    // 只写 Message 记录(无 TokenCount),模拟 v1.x 之前的 session。
    body.push_str(
        &serde_json::to_string(&RolloutRecord::message(
            TurnId::new(),
            MessageRole::User,
            serde_json::json!("hello"),
        ))
        .unwrap(),
    );
    body.push('\n');
    std::fs::write(day_dir.join(format!("{sid}.jsonl")), body).unwrap();

    let sessions = list_sessions(dir.path()).unwrap();
    let s = &sessions[0];
    assert_eq!(s.input_tokens, 0);
    assert_eq!(s.output_tokens, 0);
    assert_eq!(s.total_tokens, 0);
    assert_eq!(s.cost_usd, None);
}

#[test]
fn fork_with_history_includes_rotated_files() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026/07/31");
    std::fs::create_dir_all(&day_dir).unwrap();
    let parent_id = ThreadId::new();
    let t1 = TurnId::new();
    let t2 = TurnId::new();

    let meta = serde_json::to_string(&RolloutRecord::SessionMeta {
        session_id: parent_id,
        model: "openai/gpt-5".into(),
        started_at: chrono::Utc::now(),
        parent_session_id: None,
        workspace: None,
    })
    .unwrap();
    let old_msg = serde_json::to_string(&RolloutRecord::message(
        t1,
        MessageRole::User,
        serde_json::json!("from-rotated"),
    ))
    .unwrap();
    let new_msg = serde_json::to_string(&RolloutRecord::message(
        t2,
        MessageRole::User,
        serde_json::json!("from-active"),
    ))
    .unwrap();

    // 较旧的记录落在 `.1.jsonl`,较新的在活跃 `.jsonl`。
    std::fs::write(
        day_dir.join(format!("{parent_id}.1.jsonl")),
        format!("{meta}\n{old_msg}\n"),
    )
    .unwrap();
    std::fs::write(
        day_dir.join(format!("{parent_id}.jsonl")),
        format!("{meta}\n{new_msg}\n"),
    )
    .unwrap();

    let child_id = fork_with_history(dir.path(), parent_id, "branch-rot", None).unwrap();
    let child_path = find_session_path(dir.path(), child_id).unwrap();
    let child_body = std::fs::read_to_string(child_path).unwrap();
    assert!(
        child_body.contains("openai/gpt-5"),
        "应继承模型:{child_body}"
    );
    assert!(
        child_body.contains("from-rotated"),
        "缺少轮转历史:{child_body}"
    );
    assert!(
        child_body.contains("from-active"),
        "缺少活跃历史:{child_body}"
    );
}

#[test]
fn list_checkpoints_reads_rotated_files_in_order() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026").join("01").join("01");
    std::fs::create_dir_all(&day_dir).unwrap();
    let sid = ThreadId::new();
    let t1 = zhuye_protocol::TurnId::new();
    let t2 = zhuye_protocol::TurnId::new();

    let meta = serde_json::to_string(&RolloutRecord::session_meta(sid, "mock/model")).unwrap();
    let cp1 = serde_json::to_string(&RolloutRecord::Checkpoint {
        turn_id: t1,
        sha: "sha-old".into(),
        label: Some("old".into()),
        created_at: chrono::DateTime::from_timestamp(100, 0).unwrap(),
    })
    .unwrap();
    let cp2 = serde_json::to_string(&RolloutRecord::Checkpoint {
        turn_id: t2,
        sha: "sha-new".into(),
        label: Some("new".into()),
        created_at: chrono::DateTime::from_timestamp(200, 0).unwrap(),
    })
    .unwrap();

    std::fs::write(
        day_dir.join(format!("{sid}.1.jsonl")),
        format!("{meta}\n{cp1}\n"),
    )
    .unwrap();
    std::fs::write(
        day_dir.join(format!("{sid}.jsonl")),
        format!("{meta}\n{cp2}\n"),
    )
    .unwrap();

    let cps = list_checkpoints(dir.path(), sid).unwrap();
    let shas: Vec<_> = cps
        .iter()
        .filter_map(|r| match r {
            RolloutRecord::Checkpoint { sha, .. } => Some(sha.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(shas, vec!["sha-old", "sha-new"]);
}

#[test]
fn fork_with_history_preserves_parent_session_id_and_workspace() {
    let dir = tempdir().unwrap();
    let day_dir = dir.path().join("2026").join("01").join("02");
    std::fs::create_dir_all(&day_dir).unwrap();
    let parent_id = ThreadId::new();
    let grand_parent = ThreadId::new();
    let mut meta = RolloutRecord::session_meta(parent_id, "anthropic/claude-sonnet-4-6");
    if let RolloutRecord::SessionMeta {
        ref mut parent_session_id,
        ref mut workspace,
        ..
    } = meta
    {
        *parent_session_id = Some(grand_parent);
        *workspace = Some("/tmp/ws-parent".into());
    }
    let meta_line = serde_json::to_string(&meta).unwrap();
    std::fs::write(
        day_dir.join(format!("{parent_id}.jsonl")),
        format!("{meta_line}\n"),
    )
    .unwrap();

    let child_id = fork_with_history(dir.path(), parent_id, "branch-meta", None).unwrap();
    let child_path = find_session_path(dir.path(), child_id).unwrap();
    let first_line = std::fs::read_to_string(child_path)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let child_meta: RolloutRecord = serde_json::from_str(&first_line).unwrap();
    match child_meta {
        RolloutRecord::SessionMeta {
            parent_session_id,
            workspace,
            ..
        } => {
            assert_eq!(parent_session_id, Some(parent_id));
            assert_eq!(workspace.as_deref(), Some("/tmp/ws-parent"));
        }
        other => panic!("expected SessionMeta, got {other:?}"),
    }
}
