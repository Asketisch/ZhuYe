//! 端到端测试:写入全部 4 种记录类型,经 writer 的
//! `replay()` 方法回放,断言重建的历史与原始一致。

use tempfile::tempdir;
use zhuye_protocol::{MessageRole, RolloutRecord, RolloutRecorder, ThreadId, TurnId};
use zhuye_rollout::JsonlRolloutWriter;

#[tokio::test]
async fn roundtrips_all_four_record_types() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);

    let tid = TurnId::new();
    let records = vec![
        RolloutRecord::session_meta(sid, "anthropic/claude-3-5-sonnet-latest"),
        RolloutRecord::message(tid, MessageRole::User, serde_json::json!("hi")),
        RolloutRecord::message(tid, MessageRole::Assistant, serde_json::json!("hello")),
        RolloutRecord::Compaction {
            turn_id: tid,
            strategy: "microcompact".into(),
            removed_count: 8,
            summary: "<summary>...</summary>".into(),
            before_tokens: 0,
            after_tokens: 0,
            context_snapshot: None,
        },
        RolloutRecord::Fork {
            child_session_id: None,
            parent_session_id: sid,
            branch_name: "explorer".into(),
        },
    ];
    for r in &records {
        writer.record(r.clone()).await.unwrap();
    }

    let back = writer.replay(sid).await.unwrap();
    assert_eq!(back.len(), records.len());
    for (a, b) in records.iter().zip(back.iter()) {
        assert_eq!(a, b, "mismatch for {a:?} vs {b:?}");
    }
}

#[tokio::test]
async fn empty_writer_replay_returns_empty() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);
    let back = writer.replay(sid).await.unwrap();
    assert!(back.is_empty());
}

/// 旧日期会话及轮转副本必须按原始消息顺序回放,恢复后继续写原文件。
#[tokio::test]
async fn resumes_old_rotated_session_by_both_ids() {
    let dir = tempdir().unwrap();
    let thread_id = ThreadId::new();
    let session_id = ThreadId::new();
    let day = dir.path().join("2020/01/02");
    std::fs::create_dir_all(&day).unwrap();
    let meta = RolloutRecord::session_meta(session_id, "mock");
    let mut expected = Vec::new();
    for (suffix, text) in [(".3", "oldest"), (".1", "middle"), ("", "newest")] {
        let message =
            RolloutRecord::message(TurnId::new(), MessageRole::User, serde_json::json!(text));
        std::fs::write(
            day.join(format!("{thread_id}{suffix}.jsonl")),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&meta).unwrap(),
                serde_json::to_string(&message).unwrap()
            ),
        )
        .unwrap();
        expected.extend([meta.clone(), message]);
    }
    for id in [thread_id, session_id] {
        assert_eq!(
            zhuye_rollout::replay(dir.path(), id).await.unwrap(),
            expected
        );
    }
    let writer = JsonlRolloutWriter::new(dir.path(), session_id);
    assert_eq!(writer.replay(session_id).await.unwrap(), expected);
    let added = RolloutRecord::message(
        TurnId::new(),
        MessageRole::Assistant,
        serde_json::json!("continued"),
    );
    writer.record(added.clone()).await.unwrap();
    expected.push(added);
    assert_eq!(writer.replay(session_id).await.unwrap(), expected);
    let active = std::fs::read_to_string(day.join(format!("{thread_id}.jsonl"))).unwrap();
    assert!(active.contains("continued"));
    assert_eq!(
        zhuye_rollout::index::find_files_by_name_prefix(dir.path(), &session_id.to_string())
            .unwrap()
            .len(),
        0
    );
}

/// 写入触发真实轮转后,回放不能只剩活跃文件的尾部消息。
#[tokio::test]
async fn replay_retains_messages_after_rotation() {
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);
    writer
        .record(RolloutRecord::session_meta(sid, "mock"))
        .await
        .unwrap();
    let mut expected = Vec::new();
    for i in 0..200 {
        let message = RolloutRecord::message(
            TurnId::new(),
            MessageRole::Assistant,
            serde_json::json!({"i": i, "blob": "x".repeat(2048)}),
        );
        writer.record(message.clone()).await.unwrap();
        expected.push(message);
    }
    let messages: Vec<_> = writer
        .replay(sid)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| matches!(r, RolloutRecord::Message { .. }))
        .collect();
    assert_eq!(messages, expected);
}

/// 只读日期目录下新建 writer 必须显式失败,已有会话文件保持原样。
#[cfg(unix)]
#[tokio::test]
async fn record_fails_on_read_only_directory_without_corrupting_existing_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    let writer = JsonlRolloutWriter::new(dir.path(), sid);
    writer
        .record(RolloutRecord::session_meta(sid, "mock"))
        .await
        .expect("初始会话写入失败");

    let files = zhuye_rollout::index::find_files_by_name_prefix(dir.path(), &sid.to_string())
        .expect("查询会话文件失败");
    assert_eq!(files.len(), 1, "应有一份活跃会话文件");
    let path = files[0].clone();
    let before = std::fs::read(&path).expect("读取初始会话失败");
    let day = path.parent().expect("会话文件缺少日期目录");
    let original_mode = std::fs::metadata(day).unwrap().permissions().mode();
    std::fs::set_permissions(day, std::fs::Permissions::from_mode(0o555))
        .expect("设置只读目录失败");

    let sid2 = ThreadId::new();
    let other = JsonlRolloutWriter::new(dir.path(), sid2);
    let result = other
        .record(RolloutRecord::session_meta(sid2, "mock"))
        .await;
    std::fs::set_permissions(day, std::fs::Permissions::from_mode(original_mode))
        .expect("恢复目录权限失败");

    assert!(result.is_err(), "只读目录写入应返回错误");
    assert_eq!(
        std::fs::read(&path).expect("读取已有会话失败"),
        before,
        "写入失败不得破坏已有会话文件"
    );
}

/// 磁盘满(真实 ENOSPC)写入必须返回错误,不能 panic 或伪装成功。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn record_fails_on_disk_full_device_without_panicking() {
    use std::path::Path;
    let dir = tempdir().unwrap();
    let sid = ThreadId::new();
    // 索引扫描会跳过符号链接（安全加固），故障注入必须放在 writer 默认选中的
    // 当日路径上，才能覆盖「打开既有目标并写入 /dev/full」的真实 ENOSPC 路径。
    let target = zhuye_rollout::path::session_path_at(dir.path(), sid, chrono::Utc::now());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::os::unix::fs::symlink("/dev/full", &target).unwrap();

    let writer = JsonlRolloutWriter::new(dir.path(), sid);
    let result = writer
        .record(RolloutRecord::session_meta(sid, "mock"))
        .await;
    assert!(
        matches!(&result, Err(zhuye_protocol::RolloutError::Io(err)) if err.raw_os_error() == Some(28)),
        "写入 /dev/full 应返回 ENOSPC,实际:{result:?}"
    );
    assert!(
        target
            .read_link()
            .is_ok_and(|path| path == Path::new("/dev/full")),
        "故障注入目标不应被移动或覆盖"
    );
}
