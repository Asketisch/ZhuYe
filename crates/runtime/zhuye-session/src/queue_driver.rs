//! 运行时会话队列与目标模式多轮驱动器（位于 `runtime` 层，取代跨层 `GoalProbe` + 150ms 轮询）。
//!
//! 职责划分：
//! - `zhuye-stream::QueueScheduler` 只负责纯持久化 FIFO 存储与原子认领/结清；
//! - 本模块在 `runtime` 层直接持有 `Arc<AgentThread>`，通过扩展快照 SPI (`goal-mode:driver`)
//!   读取已由 `GoalModePlugin::TurnSettled` 在 `TurnComplete` 前结清的目标状态，
//!   实现事件驱动的串行目标推进与单任务 `ExitGoalMode` 生命周期隔离。

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use zhuye_core::AgentThread;
use zhuye_goal::GoalStatus;
use zhuye_protocol::{EventMsg, Op, Submission};
use zhuye_stream::{
    MAX_GOAL_TURNS_PER_TASK, QueueDriverHandle, QueueScheduler, QueueTask, QueueTaskGoal,
    watch_turn_terminal,
};

use crate::bundled_plugins::GoalDriverSnapshot;

/// 通过 `AgentThread` 扩展快照 SPI 读取当前 Goal 驱动态（未挂载 `goal-mode` 时返回默认空值）。
fn read_driver_goal_snapshot(thread: &AgentThread) -> GoalDriverSnapshot {
    thread
        .plugin_snapshot_provider("goal-mode:driver")
        .and_then(|p| p.snapshot_any())
        .and_then(|any| any.downcast_ref::<GoalDriverSnapshot>().cloned())
        .unwrap_or_default()
}

/// 在 `runtime` 层启动基于真实 `AgentThread` 的 FIFO + 目标多轮队列驱动器。
///
/// 由 `QueueScheduler::wake_handle()` 事件唤醒或按 `tick_secs` 周期兜底尝试出队；
/// 当 `cancel` 触发（会话关闭）时优雅退出。
pub fn start_queue_driver(
    scheduler: Arc<QueueScheduler>,
    thread: Arc<AgentThread>,
    tick_secs: u64,
    cancel: CancellationToken,
) -> QueueDriverHandle {
    let join = tokio::spawn(async move {
        let period = Duration::from_secs(tick_secs.max(1));
        let wake = scheduler.wake_handle();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    tracing::debug!("runtime queue driver cancelled on shutdown");
                    break;
                }
                _ = tokio::time::timeout(period, wake.notified()) => {}
            }
            if cancel.is_cancelled() {
                break;
            }
            while let Some(task) = scheduler.claim_next_task() {
                run_claimed_task(Arc::clone(&scheduler), Arc::clone(&thread), task).await;
                if cancel.is_cancelled() {
                    break;
                }
            }
        }
    });
    QueueDriverHandle::from_join_handle(join)
}

async fn run_claimed_task(
    scheduler: Arc<QueueScheduler>,
    thread: Arc<AgentThread>,
    task: QueueTask,
) {
    let task_id = task.id.clone();
    match task.goal {
        None => {
            let handle = thread.submit(Submission::user_input(task.prompt)).await;
            let (ok, note) = watch_turn_terminal(handle.into_receiver()).await;
            scheduler.settle_durably(&task_id, ok, note).await;
        }
        Some(goal) => {
            run_goal_task(scheduler, thread, task_id, task.prompt, goal).await;
        }
    }
}

async fn run_goal_task(
    scheduler: Arc<QueueScheduler>,
    thread: Arc<AgentThread>,
    task_id: String,
    prompt: String,
    goal: QueueTaskGoal,
) {
    // 1. 进入目标模式并等待控制面 op 完成（若缺模型客户端则立即捕获 GOAL_NO_CLIENT 错误）。
    let enter = Submission::with_id(
        format!("queue-enter-{}", uuid::Uuid::new_v4()),
        Op::EnterGoalMode {
            goal: goal.objective.clone(),
            verify_command: goal.verify_command.clone(),
            token_budget: goal.token_budget,
        },
    )
    .with_source_command("__queue_goal_driver__");
    let mut enter_handle = thread.submit(enter).await;
    while let Some(ev) = enter_handle.next().await {
        if let EventMsg::Error(err) = ev.msg {
            tracing::warn!(task_id = %task_id, code = %err.code, "queue: EnterGoalMode failed");
            scheduler
                .settle_durably(
                    &task_id,
                    false,
                    Some(format!("enter goal failed ({}): {}", err.code, err.message)),
                )
                .await;
            return;
        }
    }

    // 2. 注入首个目标 turn；后续仅当状态保持 Active 且未报错/未超上限时续跑。
    let mut rx = thread
        .submit(Submission::user_input(prompt))
        .await
        .into_receiver();
    let mut turns_seen: u32 = 0;

    loop {
        let (turn_ok, note) = watch_turn_terminal(rx).await;
        if !turn_ok {
            submit_exit_goal(&thread).await;
            scheduler
                .settle_durably(&task_id, false, note.or(Some("goal turn failed".into())))
                .await;
            return;
        }
        turns_seen += 1;

        // `GoalModePlugin::TurnSettled` 已在发送 `TurnComplete` 之前完成 `goal.on_turn_end` 校验，
        // 此处直接通过扩展快照 SPI 读取权威状态，无需跨层探针或轮询等待。
        let snap = read_driver_goal_snapshot(&thread);
        if let Some(err) = snap.last_verify_error {
            // 修复原因/依据：此前校验报错时 GoalController 仍维持 Active，驱动侧盲推最多 16 轮
            // 无上下文续跑；检测到校验错误后立即退出目标模式并结清失败。
            submit_exit_goal(&thread).await;
            scheduler
                .settle_durably(&task_id, false, Some(format!("goal verify failed: {err}")))
                .await;
            return;
        }

        let (status, controller_turns) = match snap.state {
            Some(state) => (Some(state.status), state.turn_count),
            None => (snap.outcome, 0),
        };

        match status {
            Some(GoalStatus::Active) => {
                if turns_seen >= MAX_GOAL_TURNS_PER_TASK
                    || controller_turns >= MAX_GOAL_TURNS_PER_TASK
                {
                    submit_exit_goal(&thread).await;
                    scheduler
                        .settle_durably(
                            &task_id,
                            false,
                            Some(format!(
                                "goal turn cap reached ({MAX_GOAL_TURNS_PER_TASK}); objective: {}",
                                truncate_str(&goal.objective, 60)
                            )),
                        )
                        .await;
                    return;
                }
                let mut cont = Submission::user_input(
                    "<system-reminder>继续推进当前目标(队列 goal 续跑)。</system-reminder>",
                );
                // 队列续跑同样对齐内部自动续跑前缀与来源标记，便于前端识别且不显示为用户消息
                cont.id = format!("goal-cont-{}", uuid::Uuid::new_v4());
                cont.source_command = Some("__goal_auto_continue__".to_string());
                rx = thread.submit(cont).await.into_receiver();
            }
            Some(GoalStatus::Complete) => {
                submit_exit_goal(&thread).await;
                scheduler
                    .settle_durably(&task_id, true, Some("goal complete".into()))
                    .await;
                return;
            }
            Some(other) => {
                submit_exit_goal(&thread).await;
                let label = match other {
                    GoalStatus::Blocked => "goal blocked",
                    GoalStatus::BudgetLimited => "goal budget limited",
                    GoalStatus::Paused => "goal paused",
                    _ => "goal mode inactive",
                };
                scheduler
                    .settle_durably(&task_id, false, Some(label.into()))
                    .await;
                return;
            }
            None => {
                submit_exit_goal(&thread).await;
                scheduler
                    .settle_durably(&task_id, false, Some("goal mode inactive".into()))
                    .await;
                return;
            }
        }
    }
}

async fn submit_exit_goal(thread: &AgentThread) {
    let exit = Submission::with_id(
        format!("queue-exit-{}", uuid::Uuid::new_v4()),
        Op::ExitGoalMode,
    );
    let mut handle = thread.submit(exit).await;
    while handle.next().await.is_some() {}
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_core::AgentConfig;
    use zhuye_llm::providers::mock::MockClient;
    use zhuye_llm::{MockReply, ModelRegistry};
    use zhuye_protocol::ThreadId;
    use zhuye_stream::QueueTaskStatus;
    use zhuye_tools::ToolRegistry;

    fn mount_goal_plugin(thread: &Arc<AgentThread>, registry: Arc<ModelRegistry>) {
        let cfg = zhuye_config::ZhuyeConfig::default();
        let hooks = thread.hook_engine();
        let tools = Arc::clone(thread.tools());
        crate::mount_sync_bundled_plugins(
            &tools,
            &hooks,
            thread,
            &cfg,
            &[],
            "mock/mock-1",
            &registry,
            None,
        );
    }

    fn build_thread(script: Vec<MockReply>) -> Arc<AgentThread> {
        let ws = tempfile::tempdir().unwrap();
        let registry = Arc::new(ModelRegistry::new());
        let client: Arc<dyn zhuye_llm::ModelClient> = Arc::new(MockClient::with_script(script));
        registry.register_pool(
            "mock",
            zhuye_llm::CredentialPool {
                entries: vec![zhuye_llm::PoolEntry {
                    client,
                    label: "default".into(),
                    weight: 1,
                }],
            },
        );
        let cfg = AgentConfig::new("mock/mock-1", ws.keep());
        let thread = Arc::new(AgentThread::new(
            cfg,
            Arc::clone(&registry),
            Arc::new(ToolRegistry::new()),
            None,
            None,
        ));
        mount_goal_plugin(&thread, registry);
        thread
    }

    async fn wait_for(f: impl Fn() -> bool) {
        for _ in 0..400 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(f(), "条件在 4s 内未满足");
    }

    #[tokio::test]
    async fn goal_task_runs_in_turn_verification_and_settles_done() {
        // 1. 首轮主模型输出 → 2. 首轮校验 unmet → 3. 续跑主模型输出 → 4. 次轮校验 met
        let thread = build_thread(vec![
            MockReply::Text {
                text: "先完成一半".into(),
            },
            MockReply::Text {
                text: r#"{"verdict":"unmet","remaining":["补完剩余部分"]}"#.into(),
            },
            MockReply::Text {
                text: "全部补齐完成".into(),
            },
            MockReply::Text {
                text: r#"{"verdict":"met","evidence":["已补齐"]}"#.into(),
            },
        ]);
        let cancel = thread.cancel_token().clone();
        let sched = Arc::new(QueueScheduler::new(
            Some(thread.submission_sender()),
            ThreadId::new(),
        ));
        let _handle =
            start_queue_driver(Arc::clone(&sched), Arc::clone(&thread), 1, cancel.clone());

        sched
            .enqueue_goal("完成目标A", None, Some(10_000), Some("g1".into()))
            .unwrap();
        sched.set_running(true).unwrap();

        wait_for(|| {
            sched.list().first().is_some_and(|t| {
                t.status == QueueTaskStatus::Done && t.note.as_deref() == Some("goal complete")
            })
        })
        .await;
        assert!(
            thread.goal_snapshot().is_none(),
            "goal 任务收尾后应退出 goal 模式"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn multiple_goal_tasks_execute_strictly_serially() {
        let met = r#"{"verdict":"met","evidence":[]}"#;
        let thread = build_thread(vec![
            MockReply::Text {
                text: "甲产物".into(),
            },
            MockReply::Text { text: met.into() },
            MockReply::Text {
                text: "乙产物".into(),
            },
            MockReply::Text { text: met.into() },
        ]);
        let cancel = thread.cancel_token().clone();
        let sched = Arc::new(QueueScheduler::new(
            Some(thread.submission_sender()),
            ThreadId::new(),
        ));
        let _handle =
            start_queue_driver(Arc::clone(&sched), Arc::clone(&thread), 1, cancel.clone());

        sched.enqueue_goal("目标甲", None, None, None).unwrap();
        sched.enqueue_goal("目标乙", None, None, None).unwrap();
        sched.set_running(true).unwrap();

        wait_for(|| {
            let list = sched.list();
            list.len() == 2 && list.iter().all(|t| t.status == QueueTaskStatus::Done)
        })
        .await;
        let list = sched.list();
        assert!(list[0].finished_at <= list[1].started_at);
        cancel.cancel();
    }

    #[tokio::test]
    async fn verify_error_settles_failed_immediately_without_blind_retry() {
        // 首轮主输出合法，但校验输出非法 JSON（verify parse error）→ 应立即失败，不再推送第 2 轮！
        let thread = build_thread(vec![
            MockReply::Text {
                text: "初版输出".into(),
            },
            MockReply::Text {
                text: "不是合法JSON的校验结果".into(),
            },
        ]);
        let cancel = thread.cancel_token().clone();
        let sched = Arc::new(QueueScheduler::new(
            Some(thread.submission_sender()),
            ThreadId::new(),
        ));
        let _handle =
            start_queue_driver(Arc::clone(&sched), Arc::clone(&thread), 1, cancel.clone());

        sched
            .enqueue_goal("校验异常目标", None, None, None)
            .unwrap();
        sched.set_running(true).unwrap();

        wait_for(|| {
            sched.list().first().is_some_and(|t| {
                t.status == QueueTaskStatus::Failed
                    && t.note
                        .as_deref()
                        .is_some_and(|n| n.contains("goal verify failed"))
            })
        })
        .await;
        assert!(
            thread.goal_snapshot().is_none(),
            "校验失败结清后应退出目标模式"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn interrupted_turn_settles_failed_and_exits_goal() {
        // 空 registry → EnterGoalMode 立刻报 GOAL_NO_CLIENT → 直接结清 Failed
        let ws = tempfile::tempdir().unwrap();
        let registry = Arc::new(ModelRegistry::new());
        let cfg = AgentConfig::new("missing/model", ws.keep());
        let thread = Arc::new(AgentThread::new(
            cfg,
            Arc::clone(&registry),
            Arc::new(ToolRegistry::new()),
            None,
            None,
        ));
        mount_goal_plugin(&thread, registry);
        let cancel = thread.cancel_token().clone();
        let sched = Arc::new(QueueScheduler::new(
            Some(thread.submission_sender()),
            ThreadId::new(),
        ));
        let _handle =
            start_queue_driver(Arc::clone(&sched), Arc::clone(&thread), 1, cancel.clone());

        sched
            .enqueue_goal("缺客户端目标", None, None, None)
            .unwrap();
        sched.set_running(true).unwrap();

        wait_for(|| {
            sched.list().first().is_some_and(|t| {
                t.status == QueueTaskStatus::Failed
                    && t.note
                        .as_deref()
                        .is_some_and(|n| n.contains("GOAL_NO_CLIENT"))
            })
        })
        .await;
        cancel.cancel();
    }
}
