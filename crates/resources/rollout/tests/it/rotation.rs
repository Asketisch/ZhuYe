//! 端到端测试:写足够多的记录触发轮转,然后验证轮转文件存在,且当前文件缩回小体积。

use tempfile::tempdir;
use zhuye_protocol::{MessageRole, RolloutRecord, RolloutRecorder, ThreadId, TurnId};
use zhuye_rollout::JsonlRolloutWriter;

#[tokio::test]
async fn rotates_at_256kb_and_retains_all_rotated_shards() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);

    writer
        .record(RolloutRecord::session_meta(sid, "mock/model"))
        .await
        .unwrap();

    // 每条记录约 2 KiB；1000 条 => ~2 MiB => 触发 ≥ 4 次轮转，验证全分片无损保留。
    let total_msgs = 5 * 200;
    for i in 0..total_msgs {
        writer
            .record(RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::json!({"i": i, "blob": "x".repeat(2048)}),
            ))
            .await
            .unwrap();
    }

    let mut found_one = false;
    let mut found_four = false;
    walk(dir.path(), &mut |path| {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.ends_with(".1.jsonl") {
            found_one = true;
        }
        if name.ends_with(".4.jsonl") {
            found_four = true;
        }
    });
    assert!(found_one, "应存在 .1.jsonl 轮转文件");
    assert!(found_four, "无损轮转应保留 .4.jsonl 及更早分片");

    let replayed = writer.replay(sid).await.unwrap();
    let msg_count = replayed
        .iter()
        .filter(|r| matches!(r, RolloutRecord::Message { .. }))
        .count();
    assert_eq!(
        msg_count, total_msgs,
        "多次轮转后全量回放不得丢失任何历史消息"
    );
}

#[tokio::test]
async fn current_file_is_small_after_rotation() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);

    // 强制多次轮转。
    for i in 0..(5 * 200) {
        writer
            .record(RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::json!({"i": i, "blob": "x".repeat(2048)}),
            ))
            .await
            .unwrap();
    }

    // 当前(未轮转)文件应远小于 256 KiB。
    let mut sizes = Vec::new();
    let sid_str = sid.to_string();
    walk(dir.path(), &mut |path| {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        // 当前文件是 `<sid>.jsonl`;轮转文件是 `<sid>.<n>.jsonl`。
        if name == format!("{sid_str}.jsonl") {
            sizes.push(std::fs::metadata(path).unwrap().len());
        }
    });
    assert!(!sizes.is_empty(), "应存在当前文件");
    let cur = *sizes.iter().max().unwrap();
    assert!(cur < 256 * 1024, "轮转后当前文件应 < 256 KiB,实际 {cur}");
}

#[tokio::test]
async fn rotation_preserves_parent_session_id_in_new_active_file() {
    let dir = tempdir().unwrap();
    let parent_sid = ThreadId::new();
    let child_sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), child_sid);

    writer
        .record(RolloutRecord::SessionMeta {
            session_id: child_sid,
            model: "relay/model".into(),
            started_at: chrono::Utc::now(),
            parent_session_id: Some(parent_sid),
            workspace: Some("/tmp/ws".into()),
        })
        .await
        .unwrap();

    for i in 0..160 {
        writer
            .record(RolloutRecord::message(
                TurnId::new(),
                MessageRole::Assistant,
                serde_json::json!({"i": i, "blob": "y".repeat(2048)}),
            ))
            .await
            .unwrap();
    }

    let child_file_name = format!("{child_sid}.jsonl");
    let mut active_path = None;
    walk(dir.path(), &mut |path| {
        if path.file_name().and_then(|s| s.to_str()) == Some(child_file_name.as_str()) {
            active_path = Some(path.to_path_buf());
        }
    });
    let active_path = active_path.expect("轮转后应存在子会话当前活动 jsonl 文件");
    let first_line = std::fs::read_to_string(&active_path)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let rec: RolloutRecord = serde_json::from_str(&first_line).unwrap();
    match rec {
        RolloutRecord::SessionMeta {
            parent_session_id,
            workspace,
            ..
        } => {
            assert_eq!(parent_session_id, Some(parent_sid));
            assert_eq!(workspace.as_deref(), Some("/tmp/ws"));
        }
        other => panic!("新片首行应为 SessionMeta，实际: {other:?}"),
    }
}

fn walk<F: FnMut(&std::path::Path)>(root: &std::path::Path, f: &mut F) {
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, f);
            } else {
                f(&p);
            }
        }
    }
}
