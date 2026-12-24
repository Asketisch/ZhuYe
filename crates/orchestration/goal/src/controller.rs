//! `GoalController` —— 每轮 turn 结束后的校验编排核心。
//!
//! 流程(轮次续作机制):
//! 1. 跑 LLM 自校验(+ 可选 verify_command AND 条件)。
//! 2. 更新 `tokens_used` / `turn_count`,check budget → BudgetLimited。
//! 3. 应用 3-strike 规则:verdict=blocked 时 `consecutive_blocked_turns += 1`,
//!    达 BLOCKED_THRESHOLD 才允许 status=Blocked。
//! 4. verdict=met 且命令通过 → status=Complete,退出目标模式。
//! 5. 仍 Active → 生成 continuation prompt。引擎把它推进 steering 队列,
//!    等下一条用户输入合并,不自行提交新回合。
//!
//! controller 持 `Arc<RwLock<Option<GoalState>>>` + verifier LLM client +
//! telemetry sink(写 goal.turn.verified 等事件)。

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;
use zhuye_protocol::UserInputItem;

use crate::state::{GoalState, GoalStatus, GoalStopReason, GoalTurnRecord, GoalVerdict};
use crate::verifier::{
    CommandVerifyOutcome, DefaultGoalVerifier, GoalVerifier, GoalVerifyRequest, VerifyError,
};

/// 引擎在 turn 结束后调用,返回是否需要续作 + 续作 prompt。
pub struct TurnResult {
    /// 续作文本。`Some` 时引擎推进 steering 队列,等下一条用户输入合并;
    /// `None` 表示本轮不再产生续作文本。
    pub continuation_prompt: Option<String>,
    /// 本轮状态变化后的快照(TUI / telemetry 用)。
    pub status: GoalStatus,
    /// 本轮 verdict(met/unmet/blocked)。
    pub verdict: GoalVerdict,
    /// 完成本轮校验后的累计 Goal 轮次（从 1 开始；若已退出则返回 0）。
    pub turn_count: u32,
    /// 本轮累计后的有效 token 用量。
    pub tokens_used: u64,
    /// 进入非成功终止态时的细分停机原因。
    pub stop_reason: Option<GoalStopReason>,
}

/// 目标控制器(一个 session 一个,`NodeContext.goal` 持 `Option<Arc<Self>>`)。
pub struct GoalController {
    state: Arc<RwLock<Option<GoalState>>>,
    /// v1.11 基建#6:最近一次终态(Complete/Blocked/BudgetLimited)。
    /// `on_turn_end` 终止时 state 会被 clear(`snapshot()` 回 `None`),
    /// 外部观察者(队列 goal 探针)无从区分「met 完成」与「从未进入」;
    /// 此槽在 clear 前记下终态,`Op::ExitGoalMode` 的 `clear()` 一并清空。
    last_outcome: RwLock<Option<GoalStatus>>,
    /// 最近一次 `verify()` 失败原因 —— 运行时队列驱动器据此在校验报错时立即结清失败，
    /// 避免保持 `Active` 并盲推最多 16 轮无上下文续跑。
    last_verify_error: RwLock<Option<String>>,
    /// 校验用目标验证器（默认 [`DefaultGoalVerifier`]，可由宿主注入自定义实现）。
    verifier: Arc<dyn GoalVerifier>,
    /// 校验命令与工作区检查的工作目录；默认取构造期当前目录，运行期可随 worktree 热更新。
    workspace: RwLock<PathBuf>,
    /// 最近一次命令式校验详细输出（供观测与测试读取）。
    last_command_outcome: RwLock<Option<CommandVerifyOutcome>>,
    /// 校验 LLM 请求携带的 API model id（剥离模型组前缀）；`None` 仅用于向后兼容测试。
    model: Option<String>,
    /// 是否由外部队列驱动器（`queue_driver`）接管多轮续跑；直连 `/goal` 为 `false`。
    externally_driven: bool,
    /// 可选校验命令超时覆盖（`[goal].verify_timeout_seconds`）；`None` 走 verifier 默认 300s。
    verify_timeout: Option<std::time::Duration>,
    /// 状态代际计数：每次 clear/enter/终态写入递增，防止并发 `verify_turn().await` 写回陈旧快照或复活已清除目标。
    generation: std::sync::atomic::AtomicU64,
    cancel: CancellationToken,
}

impl GoalController {
    pub fn new(
        goal: &str,
        verify_command: Option<String>,
        token_budget: Option<u64>,
        client: Arc<dyn zhuye_llm::client::ModelClient>,
        cancel: CancellationToken,
        telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    ) -> Self {
        Self::from_parts(
            GoalState::new(goal, verify_command, token_budget),
            client,
            cancel,
            telemetry,
        )
    }

    /// 从持久化的 [`GoalState`] 恢复控制器（用于切模型热重绑或冷重启断点续跑）。
    ///
    /// - 强制将恢复后的状态设为 [`GoalStatus::Active`]；
    /// - `reset_stop_counters == true` 时重置连续阻塞/无进展熔断计数（手动点击恢复时给模型全新尝试机会），
    ///   否则保留历史计数（配置热重载无感保活时延续防死循环熔断边界）。
    pub fn from_state(
        mut state: GoalState,
        reset_stop_counters: bool,
        client: Arc<dyn zhuye_llm::client::ModelClient>,
        cancel: CancellationToken,
        telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    ) -> Self {
        state.status = GoalStatus::Active;
        if reset_stop_counters {
            state.consecutive_blocked_turns = 0;
            state.last_blocker_reason = None;
            state.consecutive_no_progress_turns = 0;
        }
        Self::from_parts(state, client, cancel, telemetry)
    }

    fn from_parts(
        state: GoalState,
        client: Arc<dyn zhuye_llm::client::ModelClient>,
        cancel: CancellationToken,
        telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    ) -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            state: Arc::new(RwLock::new(Some(state))),
            last_outcome: RwLock::new(None),
            last_verify_error: RwLock::new(None),
            verifier: Arc::new(DefaultGoalVerifier::new(client, telemetry)),
            workspace: RwLock::new(workspace),
            last_command_outcome: RwLock::new(None),
            model: None,
            externally_driven: false,
            verify_timeout: None,
            generation: std::sync::atomic::AtomicU64::new(0),
            cancel,
        }
    }

    /// 注入自定义 [`GoalVerifier`] 实现。
    pub fn with_verifier(mut self, verifier: Arc<dyn GoalVerifier>) -> Self {
        self.verifier = verifier;
        self
    }

    /// 设定校验命令工作目录（构造期调用）。
    pub fn with_workspace(self, workspace: impl Into<PathBuf>) -> Self {
        *self.workspace.write() = workspace.into();
        self
    }

    /// 运行期更新校验命令工作目录（如会话切入 Git worktree 后）。
    pub fn set_workspace(&self, workspace: impl Into<PathBuf>) {
        *self.workspace.write() = workspace.into();
    }

    /// 最近一次 `verify_command` 的详细输出快照。
    pub fn last_command_outcome(&self) -> Option<CommandVerifyOutcome> {
        self.last_command_outcome.read().clone()
    }

    /// 绑定目标自校验使用的非空模型名（如 `minimax-code/MiniMax-M3.1-Flash`）。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let trimmed = model.into().trim().to_string();
        self.model = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// 配置校验命令超时时间（`[goal].verify_timeout_seconds`）。
    pub fn with_verify_timeout(mut self, timeout: std::time::Duration) -> Self {
        if !timeout.is_zero() {
            self.verify_timeout = Some(timeout);
        }
        self
    }

    /// 读取已配置的校验命令超时覆盖。
    pub fn verify_timeout(&self) -> Option<std::time::Duration> {
        self.verify_timeout
    }

    /// 标记是否由外部队列驱动器接管续跑。
    pub fn with_external_driver(mut self, external: bool) -> Self {
        self.externally_driven = external;
        self
    }

    /// 获取绑定的校验模型名。
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// 当前目标是否由外部队列驱动器接管（`true` 时引擎不再另行自动拉起下一轮）。
    pub fn is_externally_driven(&self) -> bool {
        self.externally_driven
    }

    pub fn is_active(&self) -> bool {
        self.state
            .read()
            .as_ref()
            .is_some_and(|s| s.status == GoalStatus::Active)
    }

    /// 当前目标状态快照 —— GUI / TUI 读「跑到第几轮、被什么卡住」。
    ///
    /// 此前 `GoalState` 的字段全是 `pub`,但**没有任何读取口** ——
    /// controller 只暴露 `is_active()` / `clear()`,于是 GUI 只能知道
    /// 「目标模式是否活跃」,答不出「跑到第几轮 / LM 判定是什么 / 累计多少
    /// token / 被什么卡住」。本方法补上这个缺口。
    ///
    /// 返回 `None` = 没有活跃目标(未进目标模式,或已退出 / 已到终态被清空)。
    pub fn snapshot(&self) -> Option<GoalState> {
        self.state.read().clone()
    }

    pub fn clear(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *self.state.write() = None;
        // 连带清空终态记忆与校验错误:clear 之后 outcome() 也归 None,
        // 「已退出目标模式」与「从未进入」对外不可区分(既有语义)。
        *self.last_outcome.write() = None;
        *self.last_verify_error.write() = None;
    }

    /// v1.11 基建#6:最近一次终态。`snapshot()` 因终态 clear 回 `None`
    /// 时,外部观察者用它区分 met / blocked / 预算尽。
    /// `None` = 无终态记忆(活跃中 / 从未进入 / 已被 `clear()`)。
    pub fn outcome(&self) -> Option<GoalStatus> {
        *self.last_outcome.read()
    }

    /// 最近一次回合校验失败的错误信息；成功校验或 `clear()` 时清空。
    pub fn last_verify_error(&self) -> Option<String> {
        self.last_verify_error.read().clone()
    }

    /// 引擎在 turn 结束后调用(work_context = 本轮 assistant 的最后文本,
    /// tokens_this_turn = 本轮有效消耗 token)。兼容调用不校验无工具熔断。
    pub async fn on_turn_end(
        &self,
        work_context: &str,
        tokens_this_turn: u64,
    ) -> Result<TurnResult, VerifyError> {
        self.on_turn_end_with_signals(work_context, tokens_this_turn, None)
            .await
    }

    /// 引擎在 turn 结束后调用，附带本轮工具调用次数用于无进展停滞熔断。
    pub async fn on_turn_end_with_signals(
        &self,
        work_context: &str,
        tokens_this_turn: u64,
        tool_calls_this_turn: Option<u32>,
    ) -> Result<TurnResult, VerifyError> {
        // 取出 state 副本与代际(持锁时间短),若已被 clear 返回无续作。
        let (mut state, start_gen) = {
            let g = self.state.read();
            match g.as_ref() {
                Some(s) => (
                    s.clone(),
                    self.generation.load(std::sync::atomic::Ordering::Acquire),
                ),
                None => {
                    return Ok(TurnResult {
                        continuation_prompt: None,
                        status: GoalStatus::Complete,
                        verdict: GoalVerdict::Met { evidence: vec![] },
                        turn_count: 0,
                        tokens_used: 0,
                        stop_reason: None,
                    });
                }
            }
        };
        if state.status != GoalStatus::Active {
            // 非活跃(paused/blocked/etc)→ 不续作。
            return Ok(TurnResult {
                continuation_prompt: None,
                status: state.status,
                verdict: GoalVerdict::Met { evidence: vec![] },
                turn_count: state.turn_count,
                tokens_used: state.tokens_used,
                stop_reason: None,
            });
        }

        // 1+2. 交由可插拔 `GoalVerifier` 完成自校验与可选命令校验（工作目录与失败输出完整回传）。
        let req = GoalVerifyRequest {
            goal: state.goal.clone(),
            work_context: work_context.to_string(),
            verify_command: state.verify_command.clone(),
            workspace: self.workspace.read().clone(),
            model: self.model.clone(),
            verify_timeout: self.verify_timeout,
        };
        let (verdict, command_outcome) = match self.verifier.verify_turn(&req, &self.cancel).await {
            Ok(out) => {
                if self.generation.load(std::sync::atomic::Ordering::Acquire) == start_gen {
                    *self.last_verify_error.write() = None;
                    *self.last_command_outcome.write() = out.command_outcome.clone();
                }
                (out.verdict, out.command_outcome)
            }
            Err(error) => {
                if self.generation.load(std::sync::atomic::Ordering::Acquire) == start_gen {
                    *self.last_verify_error.write() = Some(error.to_string());
                    let mut budget_hit = false;
                    {
                        let mut g = self.state.write();
                        if let Some(s) = g.as_mut() {
                            s.turn_count += 1;
                            s.tokens_used = s.tokens_used.saturating_add(tokens_this_turn);
                            if s.token_budget.is_some_and(|b| s.tokens_used >= b) {
                                budget_hit = true;
                            }
                        }
                    }
                    if budget_hit {
                        self.generation
                            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        *self.last_outcome.write() = Some(GoalStatus::BudgetLimited);
                        *self.state.write() = None;
                    }
                }
                return Err(error);
            }
        };
        let command_passed = command_outcome.as_ref().map(|c| c.passed);

        // 3. 更新累计 token + turn count。
        state.turn_count += 1;
        state.tokens_used = state.tokens_used.saturating_add(tokens_this_turn);

        // 4. 状态转移：达成目标且校验命令通过优先于预算上限；仅在显式配置 token_budget 时判 BudgetLimited。
        let (new_status, stop_reason) = if verdict.is_met() && command_passed.unwrap_or(true) {
            (GoalStatus::Complete, None)
        } else if state
            .token_budget
            .is_some_and(|budget| state.tokens_used >= budget)
        {
            (
                GoalStatus::BudgetLimited,
                Some(GoalStopReason::BudgetLimited),
            )
        } else if let GoalVerdict::Blocked { reason } = &verdict {
            // 修复原因/依据(L109):3-strike 规则约束"相同 blocker 连续 ≥ 3 次才标 Blocked";
            // 此前仅自增计数器,连续出现 3 个不同阻碍原因也被误判为 Blocked。
            state.consecutive_no_progress_turns = 0;
            let norm = reason.trim();
            if state.last_blocker_reason.as_deref() == Some(norm) {
                state.consecutive_blocked_turns += 1;
            } else {
                state.consecutive_blocked_turns = 1;
                state.last_blocker_reason = Some(norm.to_string());
            }
            if state.should_block() {
                (GoalStatus::Blocked, Some(GoalStopReason::RepeatedBlocker))
            } else {
                (GoalStatus::Active, None) // 继续尝试(3-strike 未达)
            }
        } else {
            // unmet 或命令校验未通过 → 重置 blocked 计数，检测是否连续无工具进展。
            state.consecutive_blocked_turns = 0;
            state.last_blocker_reason = None;
            if tool_calls_this_turn == Some(0) {
                state.consecutive_no_progress_turns =
                    state.consecutive_no_progress_turns.saturating_add(1);
            } else {
                state.consecutive_no_progress_turns = 0;
            }
            if state.should_stop_no_progress() {
                (GoalStatus::Blocked, Some(GoalStopReason::NoProgress))
            } else {
                (GoalStatus::Active, None)
            }
        };

        let should_continue = new_status == GoalStatus::Active;
        let continuation_prompt = if should_continue {
            Some(build_continuation_prompt(
                &state,
                &verdict,
                command_outcome.as_ref(),
            ))
        } else {
            None
        };

        // 记历史。
        state.turns.push(GoalTurnRecord {
            turn_index: state.turn_count,
            status_after: new_status,
            verdict: verdict.clone(),
            command_passed,
            tokens_used_this_turn: tokens_this_turn,
            at: chrono::Utc::now(),
        });

        let result = TurnResult {
            continuation_prompt,
            status: new_status,
            verdict,
            turn_count: state.turn_count,
            tokens_used: state.tokens_used,
            stop_reason,
        };

        // 修复原因/依据：await verify_turn 期间若已 clear/退出，代际已递增，禁止将陈旧副本写回复活目标。
        if self.generation.load(std::sync::atomic::Ordering::Acquire) == start_gen {
            if new_status.is_terminal() {
                self.generation
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                *self.last_outcome.write() = Some(new_status);
                *self.state.write() = None;
            } else {
                state.status = new_status;
                *self.state.write() = Some(state);
            }
        }

        Ok(result)
    }
}

/// 生成续作 prompt(含 `verify_command` 失败输出片段以提供直接修错线索)。
fn build_continuation_prompt(
    state: &GoalState,
    verdict: &GoalVerdict,
    command_outcome: Option<&CommandVerifyOutcome>,
) -> String {
    let mut parts = Vec::new();
    parts.push("Continue working toward the active goal.".to_string());
    parts.push(format!("<objective>{}</objective>", state.goal));
    if let Some(budget) = state.token_budget {
        let remaining = budget.saturating_sub(state.tokens_used);
        parts.push(format!(
            "Token budget: {remaining} tokens remaining (used {}/{budget}).",
            state.tokens_used
        ));
    }
    match verdict {
        GoalVerdict::Met { .. } => {
            if let Some(cmd) = command_outcome
                && !cmd.passed
            {
                let status_note = if cmd.timed_out {
                    "timed out".to_string()
                } else if let Some(code) = cmd.exit_code {
                    format!("exited with status {code}")
                } else {
                    "failed".to_string()
                };
                let cmd_str = state.verify_command.as_deref().unwrap_or("");
                let mut msg = format!("Verification command `{cmd_str}` {status_note}.");
                if !cmd.output_excerpt.is_empty() {
                    msg.push_str(&format!("\n\nOutput excerpt:\n{}", cmd.output_excerpt));
                }
                parts.push(msg);
            } else {
                // 不应发生(met → 终止),但兜底。
                parts.push("Goal appears complete — do a final check.".into());
            }
        }
        GoalVerdict::Unmet { remaining } => {
            parts.push(format!(
                "Previous verification found these requirements still unmet:\n{}",
                remaining
                    .iter()
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            parts.push(
                "Work from evidence: inspect actual state before relying on prior claims.".into(),
            );
        }
        GoalVerdict::Blocked { reason } => {
            parts.push(format!("Previous attempt blocked: {reason}"));
            parts.push(format!(
                "Blocked attempts: {}/{} before giving up — try a different approach.",
                state.consecutive_blocked_turns,
                crate::state::BLOCKED_THRESHOLD
            ));
        }
    }
    parts.join("\n\n")
}

/// 把 continuation prompt 转成 steering queue 的 items(供引擎推入)。
pub fn continuation_to_items(prompt: &str) -> Vec<UserInputItem> {
    vec![UserInputItem::Text {
        text: format!("[goal continuation] {prompt}"),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_prompt_unmet_lists_remaining() {
        let state = GoalState::new("test goal", None, Some(100_000));
        let verdict = GoalVerdict::Unmet {
            remaining: vec!["fix bug A".into(), "add test B".into()],
        };
        let prompt = build_continuation_prompt(&state, &verdict, None);
        assert!(prompt.contains("Continue working"));
        assert!(prompt.contains("test goal"));
        assert!(prompt.contains("fix bug A"));
        assert!(prompt.contains("add test B"));
    }

    #[test]
    fn continuation_prompt_blocked_shows_strikes() {
        let mut state = GoalState::new("test", None, None);
        state.consecutive_blocked_turns = 2;
        let verdict = GoalVerdict::Blocked {
            reason: "no DB".into(),
        };
        let prompt = build_continuation_prompt(&state, &verdict, None);
        assert!(prompt.contains("no DB"));
        assert!(prompt.contains("2/3"));
    }

    /// `snapshot()` —— GUI 读「跑到第几轮 / 判定 / token」的读口。
    /// 此前 `GoalState` 的字段全是 `pub` 但**没有任何读取口**,GUI 只能
    /// 知道「目标模式是否活跃」。
    #[test]
    fn snapshot_exposes_goal_state() {
        let controller = GoalController::new(
            "ship the feature",
            Some("cargo test".into()),
            Some(50_000),
            Arc::new(zhuye_llm::providers::mock::MockClient::from_env()),
            CancellationToken::new(),
            None,
        );
        let snap = controller.snapshot().expect("刚构造的 controller 应有状态");
        assert_eq!(snap.goal, "ship the feature");
        assert_eq!(snap.verify_command.as_deref(), Some("cargo test"));
        assert_eq!(snap.token_budget, Some(50_000));
        assert_eq!(snap.status, GoalStatus::Active);
        assert_eq!(snap.turn_count, 0);
        assert_eq!(snap.tokens_used, 0);
        assert!(controller.is_active());

        // clear 后没有活跃目标 —— 快照为 None。
        controller.clear();
        assert!(controller.snapshot().is_none());
        assert!(!controller.is_active());
    }

    /// 回归测试(L109):3 个不同阻碍原因连续出现不应触发 Blocked,只有同一原因连续 3 次才进入 Blocked。
    #[tokio::test]
    async fn distinct_blockers_reset_streak_and_only_identical_3x_blocks() {
        let controller = Arc::new(GoalController::new(
            "ship",
            None,
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"blocker-1"}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"blocker-2"}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"blocker-3"}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"blocker-3"}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"blocker-3"}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        ));
        // 前 3 次原因各不相同 → 每次重置为 1,仍保持 Active。
        for _ in 0..3 {
            let outcome = controller.on_turn_end("done", 10).await.unwrap();
            assert_eq!(outcome.status, GoalStatus::Active);
            assert_eq!(controller.snapshot().unwrap().consecutive_blocked_turns, 1);
        }
        // 第 4 次(同一原因第 2 次)→ 仍 Active,连续计数为 2。
        let fourth = controller.on_turn_end("done", 10).await.unwrap();
        assert_eq!(fourth.status, GoalStatus::Active);
        assert_eq!(controller.snapshot().unwrap().consecutive_blocked_turns, 2);
        // 第 5 次(同一原因第 3 次)→ 进入 Blocked。
        let fifth = controller.on_turn_end("done", 10).await.unwrap();
        assert_eq!(fifth.status, GoalStatus::Blocked);
    }

    /// 回归测试(2026-12-05 CI 事故):verdict 解析失败(校验 LLM 输出非法
    /// JSON)时 `on_turn_end` 返回 Err,但 turn_count / tokens_used 必须照常
    /// 推进 —— 否则队列 driver 的 wait_goal_settled 轮询「turn_count >=
    /// 已观察终态数」永不满足,每轮空等满 SETTLE_TIMEOUT(120s),goal
    /// 任务卡 Running。
    #[tokio::test]
    async fn verify_failure_still_advances_turn_count() {
        let controller = GoalController::new(
            "ship",
            None,
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                // 非 JSON 回复 → verdict parse error。
                zhuye_llm::MockReply::Text {
                    text: "答案就是 42".into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        let outcome = controller.on_turn_end("work done", 123).await;
        assert!(outcome.is_err(), "非法 verdict 应返回 Err");
        let snap = controller.snapshot().expect("校验失败不应清空 goal 状态");
        assert_eq!(snap.turn_count, 1, "校验失败也必须推进 turn_count");
        assert_eq!(snap.tokens_used, 123, "校验失败也必须累计 tokens");
        assert_eq!(snap.status, GoalStatus::Active);
    }

    /// 回归测试：未设 `token_budget`（`None`）时，即便累计百万级 token 也不应误判 `BudgetLimited`；
    /// 最后一轮同时达成 `Met` 且踩到显式预算线时，应优先判 `Complete`。
    #[tokio::test]
    async fn unbounded_goal_survives_large_usage_and_met_beats_budget_cap() {
        let unbounded = GoalController::new(
            "large refactor",
            None,
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["remaining step"]}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        let r1 = unbounded
            .on_turn_end_with_signals("fixed 5/12", 1_500_000, Some(10))
            .await
            .unwrap();
        assert_eq!(r1.status, GoalStatus::Active);
        assert_eq!(r1.turn_count, 1);
        assert_eq!(r1.stop_reason, None);
        assert!(r1.continuation_prompt.is_some());

        let capped = GoalController::new(
            "finish on budget",
            None,
            Some(1_000),
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"met","evidence":["all checks pass"]}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        let r_met = capped
            .on_turn_end_with_signals("done", 2_000, Some(2))
            .await
            .unwrap();
        assert_eq!(r_met.status, GoalStatus::Complete);
        assert_eq!(r_met.stop_reason, None);
    }

    /// 回归测试：连续 3 轮未调用工具且仍 `unmet` 时触发无进展停滞熔断；中途有工具调用则清零计数。
    #[tokio::test]
    async fn no_progress_breaker_trips_only_after_three_toolless_unmet_turns() {
        let controller = GoalController::new(
            "ship",
            None,
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["a"]}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["a"]}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["a"]}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["a"]}"#.into(),
                },
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"unmet","remaining":["a"]}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        assert_eq!(
            controller
                .on_turn_end_with_signals("idle 1", 10, Some(0))
                .await
                .unwrap()
                .status,
            GoalStatus::Active
        );
        // 有工具调用时归零计数
        assert_eq!(
            controller
                .on_turn_end_with_signals("edited file", 10, Some(1))
                .await
                .unwrap()
                .status,
            GoalStatus::Active
        );
        assert_eq!(
            controller.snapshot().unwrap().consecutive_no_progress_turns,
            0
        );
        assert_eq!(
            controller
                .on_turn_end_with_signals("idle 2", 10, Some(0))
                .await
                .unwrap()
                .status,
            GoalStatus::Active
        );
        assert_eq!(
            controller
                .on_turn_end_with_signals("idle 3", 10, Some(0))
                .await
                .unwrap()
                .status,
            GoalStatus::Active
        );
        let tripped = controller
            .on_turn_end_with_signals("idle 4", 10, Some(0))
            .await
            .unwrap();
        assert_eq!(tripped.status, GoalStatus::Blocked);
        assert_eq!(tripped.stop_reason, Some(GoalStopReason::NoProgress));
    }

    #[tokio::test]
    async fn with_verify_timeout_enforces_command_deadline() {
        let controller = GoalController::new(
            "run quick verify",
            Some("sleep 5".into()),
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"met","evidence":["done"]}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        )
        .with_verify_timeout(std::time::Duration::from_millis(80));
        assert_eq!(
            controller.verify_timeout(),
            Some(std::time::Duration::from_millis(80))
        );
        let res = controller.on_turn_end("done", 10).await.unwrap();
        assert_eq!(
            res.status,
            GoalStatus::Active,
            "verify_command 超时失败时不应误判目标完成"
        );
    }

    #[tokio::test]
    async fn custom_goal_verifier_and_workspace_failure_output_injection() {
        let dir = std::env::temp_dir().join(format!(
            "zhuye-goal-ws-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("goal_marker.txt"), "present\n").unwrap();

        let controller = GoalController::new(
            "verify workspace and error output",
            Some("test -f goal_marker.txt && echo 'failed stderr detail' >&2 && exit 42".into()),
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"met","evidence":["checked"]}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        )
        .with_workspace(&dir);

        let res = controller.on_turn_end("claimed done", 10).await.unwrap();
        assert_eq!(res.status, GoalStatus::Active);
        let outcome = controller.last_command_outcome().expect("应保留命令输出");
        assert!(!outcome.passed);
        assert_eq!(
            outcome.exit_code,
            Some(42),
            "workspace 内 marker 文件存在故应执行到 exit 42"
        );
        assert!(outcome.output_excerpt.contains("failed stderr detail"));
        let cont = res.continuation_prompt.expect("应生成续跑提示");
        assert!(cont.contains("42"));
        assert!(cont.contains("failed stderr detail"));

        // 验证自定义 GoalVerifier 抽象可直接接管校验流程。
        struct AlwaysPassVerifier;
        #[async_trait::async_trait]
        impl GoalVerifier for AlwaysPassVerifier {
            async fn verify_turn(
                &self,
                _req: &GoalVerifyRequest,
                _cancel: &CancellationToken,
            ) -> Result<crate::verifier::GoalVerifyOutput, VerifyError> {
                Ok(crate::verifier::GoalVerifyOutput {
                    verdict: GoalVerdict::Met {
                        evidence: vec!["custom verifier ok".into()],
                    },
                    command_outcome: Some(CommandVerifyOutcome {
                        passed: true,
                        exit_code: Some(0),
                        timed_out: false,
                        output_excerpt: String::new(),
                    }),
                })
            }
        }
        let custom_ctl = GoalController::new(
            "custom verifier",
            None,
            None,
            Arc::new(zhuye_llm::providers::mock::MockClient::from_env()),
            CancellationToken::new(),
            None,
        )
        .with_verifier(Arc::new(AlwaysPassVerifier));
        let custom_res = custom_ctl.on_turn_end("done", 10).await.unwrap();
        assert_eq!(custom_res.status, GoalStatus::Complete);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn from_state_restores_active_and_respects_stop_counter_reset_flag() {
        let mut base_state = GoalState::new("resume goal", None, Some(5_000));
        base_state.status = GoalStatus::Blocked;
        base_state.turn_count = 3;
        base_state.tokens_used = 420;
        base_state.consecutive_blocked_turns = 2;
        base_state.last_blocker_reason = Some("missing key".into());
        base_state.consecutive_no_progress_turns = 2;

        // 1) reset_stop_counters == true：强制切回 Active 并清零阻塞/无进展计数，同时保留累计进度。
        let reset_ctl = GoalController::from_state(
            base_state.clone(),
            true,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"missing key"}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        let reset_snap = reset_ctl.snapshot().expect("恢复后应有活跃快照");
        assert_eq!(reset_snap.status, GoalStatus::Active);
        assert_eq!(reset_snap.turn_count, 3);
        assert_eq!(reset_snap.tokens_used, 420);
        assert_eq!(reset_snap.consecutive_blocked_turns, 0);
        assert_eq!(reset_snap.last_blocker_reason, None);
        assert_eq!(reset_snap.consecutive_no_progress_turns, 0);
        let r1 = reset_ctl.on_turn_end("retry", 10).await.unwrap();
        assert_eq!(
            r1.status,
            GoalStatus::Active,
            "清零计数后首次遇到相同阻塞应保持 Active（1/3）"
        );
        assert_eq!(reset_ctl.snapshot().unwrap().consecutive_blocked_turns, 1);

        // 2) reset_stop_counters == false：保留历史阻塞计数，第 3 次相同阻塞立即熔断为 Blocked。
        let keep_ctl = GoalController::from_state(
            base_state,
            false,
            Arc::new(zhuye_llm::providers::mock::MockClient::with_script(vec![
                zhuye_llm::MockReply::Text {
                    text: r#"{"verdict":"blocked","reason":"missing key"}"#.into(),
                },
            ])),
            CancellationToken::new(),
            None,
        );
        let keep_snap = keep_ctl.snapshot().expect("保活恢复后应有活跃快照");
        assert_eq!(keep_snap.status, GoalStatus::Active);
        assert_eq!(keep_snap.consecutive_blocked_turns, 2);
        assert_eq!(keep_snap.consecutive_no_progress_turns, 2);
        let r2 = keep_ctl.on_turn_end("still blocked", 10).await.unwrap();
        assert_eq!(
            r2.status,
            GoalStatus::Blocked,
            "保留计数时第 3 次相同阻塞应立即触发 Blocked 熔断"
        );
        assert_eq!(r2.stop_reason, Some(GoalStopReason::RepeatedBlocker));
    }
}
