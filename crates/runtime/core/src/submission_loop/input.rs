//! 用户输入前置分流、后台唤醒项构造与转向（Steer）入队。

use tokio::sync::mpsc;
use zhuye_llm::ChatMessage;
use zhuye_protocol::{Event, EventMsg, Submission, UserInputItem};
use zhuye_tools::complete_ask_user_question;

use super::{LoopState, SessionShared};
use crate::background_tasks::{BackgroundTask, BackgroundTaskStatus};
use crate::steering_queue::SteeringPriority;

/// `Op::UserInput` 入队前的分流结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreprocessOutcome {
    /// 仅为挂起问答的回执且当前处于串行模式：直接消费，不开启新回合。
    Consumed,
    /// 当前串行回合仍在运行：压入 `pending` 队列等待上一轮释放。
    Queue,
    /// 允许立即分派给本轮处理器。
    Proceed,
}

/// 从 `Op::UserInput` 中前置剥离 `QuestionAnswer`（解除当前在途回合阻塞），再按串行策略决定是否排队。
pub(super) async fn preprocess_user_input(
    shared: &SessionShared,
    state: &mut LoopState,
    sub: &mut Submission,
) -> PreprocessOutcome {
    let zhuye_protocol::Op::UserInput { items, .. } = &mut sub.op else {
        return PreprocessOutcome::Proceed;
    };
    let mut rest = Vec::new();
    let mut answered = false;
    for item in std::mem::take(items) {
        if let UserInputItem::QuestionAnswer {
            request_id,
            answers,
        } = item
        {
            answered = true;
            let mut resolved =
                complete_ask_user_question(&shared.question_waiters, &request_id, answers.clone());
            if !resolved && let Some(driver) = shared.cfg.side_channel_driver.as_ref() {
                resolved = driver.resolve_question(&request_id, answers).await;
            }
            if !resolved {
                tracing::debug!(request_id = %request_id, "inline question_answer arrived but no waiter; dropping");
            }
        } else {
            rest.push(item);
        }
    }
    *items = rest;
    if shared.cfg.serial_turns && answered && items.is_empty() {
        return PreprocessOutcome::Consumed;
    }
    if shared.cfg.serial_turns && state.serial_running {
        return PreprocessOutcome::Queue;
    }
    PreprocessOutcome::Proceed
}

/// v1.4 A2:回合中途转向入口，带 UTF-8 字节上限校验。
pub(super) async fn handle_steer(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    priority: zhuye_protocol::SteeringPriorityMirror,
    items: Vec<UserInputItem>,
) {
    // v1.x 保温:新指令将在下一 turn 边界合入 → 取消在飞保温。
    shared.cfg.cache_warming.cancel_active();
    // v1.x:转向输入字节上限(按 UTF-8 实测)—— 防止一条巨型 steer 把下一轮上下文一次性撑爆。
    let payload_bytes = serde_json::to_vec(&items).map_or(0usize, |v| v.len());
    if payload_bytes > zhuye_protocol::MAX_STEER_INPUT_BYTES {
        let ev = Event::new(
            sub_id,
            EventMsg::Error(zhuye_protocol::ErrorEvent {
                code: "steer_input_too_large".into(),
                message: format!(
                    "转向输入过大:{payload_bytes} 字节 > 上限 \
                     {} 字节;请拆分后分批发送。",
                    zhuye_protocol::MAX_STEER_INPUT_BYTES
                ),
                details: Some(serde_json::json!({
                    "payload_bytes": payload_bytes,
                    "max_bytes": zhuye_protocol::MAX_STEER_INPUT_BYTES,
                    "items": items.len(),
                })),
            }),
        );
        shared.emit_both(turn_tx, ev).await;
        return;
    }
    let p = match priority {
        zhuye_protocol::SteeringPriorityMirror::Now => SteeringPriority::Now,
        zhuye_protocol::SteeringPriorityMirror::Attachment => SteeringPriority::Attachment,
    };
    tracing::info!(
        priority = ?p,
        items = items.len(),
        payload_bytes,
        "steer: mid-turn steering queued"
    );
    shared.steering_queue.lock().push(p, items);
}

/// 把已结束的后台任务摘要包装为可注入回合输入的文本项。
pub(super) fn format_background_task_items(tasks: Vec<BackgroundTask>) -> Vec<UserInputItem> {
    tasks
        .into_iter()
        .filter_map(|task| {
            let body = task.result?;
            let status_word = match task.status {
                BackgroundTaskStatus::Failed => "failed",
                _ => "completed",
            };
            let exit_note = task
                .exit_code
                .map_or_default(|code| format!(" exit_code={code}"));
            Some(UserInputItem::Text {
                text: format!(
                    "<system-reminder>[background task {} ({}) {}{}]\ncmd: {}\n{}</system-reminder>",
                    task.id, task.kind, status_word, exit_note, task.payload, body
                ),
            })
        })
        .collect()
}

/// 当有未投递的已完成后台任务时构造自动唤醒 `Submission`。
pub(super) fn build_background_wake_submission(
    tasks: Vec<BackgroundTask>,
    workspace: Option<String>,
    thread_settings: zhuye_protocol::ThreadSettingsOverrides,
) -> Option<Submission> {
    let items = format_background_task_items(tasks);
    if items.is_empty() {
        return None;
    }
    Some(Submission {
        id: format!("bg-wake-{}", uuid::Uuid::new_v4()),
        op: zhuye_protocol::Op::UserInput {
            items,
            thread_settings,
        },
        trace: None,
        source_command: Some("__background_task__".to_string()),
        workspace,
        client_user_message_id: None,
    })
}

/// 构造由扩展钩子 (`TurnSettled` / `wake_turn`) 触发的自动续跑 `Submission`。
pub(super) fn build_scheduled_turn_submission(
    directive: zhuye_hooks::ScheduledTurnDirective,
    workspace: Option<String>,
    thread_settings: zhuye_protocol::ThreadSettingsOverrides,
) -> Submission {
    let reason = directive.reason.trim();
    let is_goal = reason.starts_with("goal-cont");
    let prefix = if reason.is_empty() {
        "sched"
    } else if is_goal {
        "goal-cont"
    } else {
        reason
    };
    let source_command = if is_goal {
        super::GOAL_AUTO_CONTINUE_SOURCE.to_string()
    } else {
        format!("__{prefix}__")
    };
    let items = if directive.input.trim().is_empty() {
        Vec::new()
    } else {
        vec![UserInputItem::Text {
            // 内部自动续跑指令必须包裹在 <system-reminder> 中，避免回放/标题被误认作用户发言
            text: crate::reminder::wrap_inline(&directive.input),
        }]
    };
    Submission {
        id: format!("{prefix}-{}", uuid::Uuid::new_v4()),
        op: zhuye_protocol::Op::UserInput {
            items,
            thread_settings,
        },
        trace: None,
        source_command: Some(source_command),
        workspace,
        client_user_message_id: None,
    }
}

/// 异步上下文入口：当输入含本地文件读取型 item 时移交 blocking 池，避免阻塞 Tokio worker。
pub(super) async fn resolve_user_input_items(
    items: Vec<UserInputItem>,
    workspace: std::path::PathBuf,
) -> Vec<ChatMessage> {
    let has_fs_io = items.iter().any(|i| {
        matches!(
            i,
            UserInputItem::LocalImage { .. } | UserInputItem::Skill { .. }
        )
    });
    if !has_fs_io {
        return user_input_items_to_messages(items, &workspace);
    }
    tokio::task::spawn_blocking(move || user_input_items_to_messages(items, &workspace))
        .await
        .unwrap_or_default()
}

/// v1.2 P0:把一批 `UserInputItem` 转成原子化的用户消息。
pub(super) fn user_input_items_to_messages(
    items: Vec<UserInputItem>,
    workspace: &std::path::Path,
) -> Vec<ChatMessage> {
    let blocks: Vec<zhuye_llm::ContentBlock> = items
        .into_iter()
        .filter_map(|item| match item {
            UserInputItem::Text { text } => Some(zhuye_llm::ContentBlock::Text { text }),
            UserInputItem::Image { data, mime_type } => {
                Some(zhuye_llm::ContentBlock::Image { data, mime_type })
            }
            UserInputItem::File { path, range } => {
                let annotation = match range {
                    Some(r) => format!("@{}:L{}-L{}", path, r.start_line, r.end_line),
                    None => format!("@{}", path),
                };
                Some(zhuye_llm::ContentBlock::Text { text: annotation })
            }
            UserInputItem::LocalImage { path } => {
                let resolved = if path.is_absolute() {
                    path
                } else {
                    workspace.join(&path)
                };
                let Some(mime) = image_mime_of(resolved.extension().and_then(|e| e.to_str()))
                else {
                    tracing::warn!(
                        path = %resolved.display(),
                        "local_image: 不认识的图片扩展名,跳过该 item"
                    );
                    return None;
                };
                match read_safe_local_image(&resolved) {
                    Ok(data) => Some(zhuye_llm::ContentBlock::Image {
                        data,
                        mime_type: mime.to_string(),
                    }),
                    Err(e) => {
                        tracing::warn!(
                            path = %resolved.display(),
                            error = %e,
                            "local_image: 图片读取拒绝或失败,跳过该 item"
                        );
                        None
                    }
                }
            }
            UserInputItem::Skill { name, .. } => match load_skill_body(workspace, &name) {
                Some(body) => Some(zhuye_llm::ContentBlock::Text {
                    text: format!("<skill name=\"{name}\">\n{body}\n</skill>"),
                }),
                None => Some(zhuye_llm::ContentBlock::Text {
                    text: format!("[skill not found: {name}]"),
                }),
            },
            UserInputItem::QuestionAnswer { .. } => None,
        })
        .collect();
    if blocks.is_empty() {
        Vec::new()
    } else {
        vec![ChatMessage::User(zhuye_llm::UserContent { blocks })]
    }
}

/// 由扩展名推断图片 MIME;不认识的扩展名返回 `None`(调用方跳过)。
fn image_mime_of(ext: Option<&str>) -> Option<&'static str> {
    let lower = ext?.to_ascii_lowercase();
    match lower.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// 单张本地图片上限（32 MiB），防超大文件导致 OOM。
const MAX_LOCAL_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// 校验本地图片路径（规范路径不在敏感凭据目录、常规文件、体积 <= 32 MiB）并有界读取。
fn read_safe_local_image(resolved: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let canon = resolved.canonicalize()?;
    for home in zhuye_sandbox::candidate_homes() {
        for suffix in zhuye_sandbox::SENSITIVE_READ_SUFFIXES {
            if canon.starts_with(home.join(suffix)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing image read from sensitive credential directory",
                ));
            }
        }
    }
    let file = std::fs::File::open(&canon)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "local_image path is not a regular file",
        ));
    }
    if meta.len() > MAX_LOCAL_IMAGE_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("local_image exceeds {MAX_LOCAL_IMAGE_BYTES} bytes limit"),
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_LOCAL_IMAGE_BYTES));
    std::io::Read::take(file, (MAX_LOCAL_IMAGE_BYTES + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > MAX_LOCAL_IMAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("local_image exceeds {MAX_LOCAL_IMAGE_BYTES} bytes limit"),
        ));
    }
    Ok(buf)
}

/// 就地 skill 激活的正文解析:校验单段名称防路径穿越，依次找 workspace 与用户目录下的
/// `<dir>/skills/<name>/SKILL.md`,返回 frontmatter 之后的正文。
fn load_skill_body(workspace: &std::path::Path, name: &str) -> Option<String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
    {
        tracing::warn!(skill = %name, "skill name 含非法路径字符,已拒绝");
        return None;
    }
    let mut candidates = vec![
        workspace
            .join(".zhuye")
            .join("skills")
            .join(name)
            .join("SKILL.md"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(
            std::path::PathBuf::from(home)
                .join(".zhuye")
                .join("skills")
                .join(name)
                .join("SKILL.md"),
        );
    }
    for path in candidates {
        if let Ok(meta) = zhuye_skills::loader::parse_skill_file(&path) {
            return Some(meta.body);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_of_strips_model_name() {
        assert_eq!(
            zhuye_llm::ModelRegistry::provider_name("openai/gpt-4o").unwrap_or("unknown"),
            "openai"
        );
        assert_eq!(
            zhuye_llm::ModelRegistry::provider_name("claude-3").unwrap_or("unknown"),
            "unknown"
        );
    }

    #[test]
    fn user_input_text_remains_single_user_text_block() {
        let messages = user_input_items_to_messages(
            vec![UserInputItem::Text {
                text: "hello".into(),
            }],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 1);
                match &content.blocks[0] {
                    zhuye_llm::ContentBlock::Text { text } => assert_eq!(text, "hello"),
                    other => panic!("expected text block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn user_input_text_and_image_become_ordered_blocks() {
        let png = vec![0x89, 0x50, 0x4e, 0x47];
        let messages = user_input_items_to_messages(
            vec![
                UserInputItem::Text {
                    text: "describe this".into(),
                },
                UserInputItem::Image {
                    data: png.clone(),
                    mime_type: "image/png".into(),
                },
            ],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 2);
                assert!(matches!(
                    &content.blocks[0],
                    zhuye_llm::ContentBlock::Text { text } if text == "describe this"
                ));
                match &content.blocks[1] {
                    zhuye_llm::ContentBlock::Image { data, mime_type } => {
                        assert_eq!(data, &png);
                        assert_eq!(mime_type, "image/png");
                    }
                    other => panic!("expected image block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn image_only_input_becomes_user_image_message() {
        let messages = user_input_items_to_messages(
            vec![UserInputItem::Image {
                data: vec![1, 2, 3],
                mime_type: "image/jpeg".into(),
            }],
            std::path::Path::new("."),
        );
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => assert!(matches!(
                &content.blocks[0],
                zhuye_llm::ContentBlock::Image { mime_type, .. } if mime_type == "image/jpeg"
            )),
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_items_alone_produce_no_messages() {
        let messages = user_input_items_to_messages(
            vec![UserInputItem::LocalImage {
                path: std::path::PathBuf::from("x.png"),
            }],
            std::path::Path::new("."),
        );
        assert!(messages.is_empty());
    }

    #[test]
    fn local_image_file_becomes_inline_image_block() {
        let dir = std::env::temp_dir().join(format!("zhuye-li-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("pic.PNG");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        let messages = user_input_items_to_messages(
            vec![UserInputItem::LocalImage { path: img }],
            std::path::Path::new("."),
        );
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => match &content.blocks[0] {
                zhuye_llm::ContentBlock::Image { data, mime_type } => {
                    assert_eq!(data, &b"\x89PNG\r\n\x1a\n".to_vec());
                    assert_eq!(mime_type, "image/png");
                }
                other => panic!("expected image block, got {other:?}"),
            },
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[test]
    fn skill_item_injects_body_and_notfound_note() {
        let dir = std::env::temp_dir().join(format!("zhuye-skill-{}", std::process::id()));
        let skill_dir = dir.join(".zhuye").join("skills").join("inline-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: inline-skill\ndescription: d\n---\nINLINE_SKILL_BODY",
        )
        .unwrap();
        let messages = user_input_items_to_messages(
            vec![
                UserInputItem::Skill {
                    name: "inline-skill".into(),
                    args: None,
                },
                UserInputItem::Skill {
                    name: "nope".into(),
                    args: None,
                },
            ],
            &dir,
        );
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ChatMessage::User(content) => {
                assert_eq!(content.blocks.len(), 2);
                match &content.blocks[0] {
                    zhuye_llm::ContentBlock::Text { text } => {
                        assert!(text.contains("<skill name=\"inline-skill\">"), "{text}");
                        assert!(text.contains("INLINE_SKILL_BODY"), "{text}");
                    }
                    other => panic!("expected text block, got {other:?}"),
                }
                match &content.blocks[1] {
                    zhuye_llm::ContentBlock::Text { text } => {
                        assert_eq!(text, "[skill not found: nope]");
                    }
                    other => panic!("expected text block, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn question_answer_bypasses_serial_turns_queue_and_resolves_waiter() {
        let mut cfg = crate::config::AgentConfig::new("openai/gpt-4o", ".");
        cfg.serial_turns = true;
        let (shared, mut state, _, _, _) =
            crate::submission_loop::test_support::new_harness_with(cfg);
        state.serial_running = true;

        let (tx, rx) = tokio::sync::oneshot::channel();
        shared.question_waiters.lock().insert("q-1".into(), tx);

        let mut sub = Submission {
            id: "sub-qa".into(),
            op: zhuye_protocol::Op::UserInput {
                items: vec![UserInputItem::QuestionAnswer {
                    request_id: "q-1".into(),
                    answers: Default::default(),
                }],
                thread_settings: zhuye_protocol::ThreadSettingsOverrides::default(),
            },
            trace: None,
            source_command: None,
            workspace: None,
            client_user_message_id: None,
        };

        let outcome = preprocess_user_input(&shared, &mut state, &mut sub).await;
        assert_eq!(outcome, PreprocessOutcome::Consumed);
        assert!(rx.await.is_ok());

        let mut regular = Submission {
            id: "sub-text".into(),
            op: zhuye_protocol::Op::UserInput {
                items: vec![UserInputItem::Text {
                    text: "next".into(),
                }],
                thread_settings: zhuye_protocol::ThreadSettingsOverrides::default(),
            },
            trace: None,
            source_command: None,
            workspace: None,
            client_user_message_id: None,
        };
        assert_eq!(
            preprocess_user_input(&shared, &mut state, &mut regular).await,
            PreprocessOutcome::Queue
        );
    }

    #[tokio::test]
    async fn steer_over_byte_cap_emits_error_without_queuing() {
        let (shared, _, turn_tx, mut turn_rx, _) =
            crate::submission_loop::test_support::new_harness(".");
        let oversized = vec![UserInputItem::Text {
            text: "a".repeat(zhuye_protocol::MAX_STEER_INPUT_BYTES + 128),
        }];
        handle_steer(
            &shared,
            "sub-steer".into(),
            &turn_tx,
            zhuye_protocol::SteeringPriorityMirror::Now,
            oversized,
        )
        .await;
        let ev = turn_rx.recv().await.expect("steer error event");
        assert!(matches!(
            ev.msg,
            EventMsg::Error(e) if e.code == "steer_input_too_large"
        ));
        assert!(shared.steering_queue.lock().drain_all().is_empty());

        handle_steer(
            &shared,
            "sub-steer-ok".into(),
            &turn_tx,
            zhuye_protocol::SteeringPriorityMirror::Attachment,
            vec![UserInputItem::Text { text: "ok".into() }],
        )
        .await;
        assert_eq!(shared.steering_queue.lock().drain_all().len(), 1);
    }
}
