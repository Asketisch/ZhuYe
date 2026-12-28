//! 内嵌 `goal-mode` 运行时插件（默认开启，可通过 `[plugins].disabled_plugins` 或 `--plugin-profile pure` 关闭）。
//!
//! 将原硬编码在 `core` / `session::extensions` 的目标自驱能力完整收敛为插件：
//! 1. **工具面**：注册 `goal` 工具（`PluginToolTrust::Builtin`）；
//! 2. **控制面 `Op` 路由**：接管 `Op::EnterGoalMode` 与 `Op::ExitGoalMode`，识别外部队列驱动来源标记
//!    `"__queue_goal_driver__"` 及回合中途进入边界（避免误校验已在执行的回合）；
//! 3. **模型前/后生命周期**：
//!    - `BeforeModelCall`：在到达迭代阈值或强制收尾步时注入 Goal 检查点引导，屏蔽误导性的 `FINAL ANSWER` 模板；
//!    - `TurnSettled`：调用 `GoalController::on_turn_end_with_signals` 执行 LLM + 命令双校验，
//!      未达成且为直连 `/goal` 时压入 `[goal continuation]` 转向队列并通过 `ScheduleNextTurn(reason = "goal-cont")`
//!      触发自驱续跑；触达轮次/预算/阻塞/无进展/校验失败阈值时发送对应 `GOAL_*` 结构化错误并收口；
//!    - `SessionEnd`：清理控制器状态；
//! 4. **提示词段**：`SectionPlacement::FrozenHeader` 在 Goal 激活首段渲染 `## Goal Mode Active`，并在激活期间抑制默认 `FINAL ANSWER` 尾巴；
//! 5. **状态快照**：注册 `"goal-mode"`（供 `AgentThread::goal_snapshot` 投影 `zhuye_protocol::GoalState`）
//!    与 `"goal-mode:driver"`（供 `queue_driver` 同步读取活跃/终态与校验错误）。

use std::any::Any;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use zhuye_goal::{
    GoalController, GoalState, GoalStatus, GoalStopReason, GoalVerdict, NO_PROGRESS_THRESHOLD,
    TurnResult,
};
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind, SystemMessage};
use zhuye_llm::SharedModelRegistry;
use zhuye_plugin::native::{
    ExtensionHostBridge, ExtensionSnapshotProvider, PluginContributions, PluginMountContext,
    PluginOpContext, PluginOpHandler, PluginToolTrust, PromptSectionContext,
    PromptSectionContributor, RuntimePlugin, SectionPlacement, SessionInterruptListener,
};
use zhuye_prompt::{FINAL_ANSWER_TEMPLATE, PromptLibrary, PromptSet};
use zhuye_protocol::{ErrorEvent, Event, EventMsg, Op, TurnId};

use crate::tools::GoalTool;

/// 直连 `/goal` 单会话连续自动续跑默认安全轮次上限（与预算 / 3-strike / Esc 中断共同防失控）。
pub const DEFAULT_MAX_STANDALONE_GOAL_TURNS: u32 = 16;

/// 队列驱动器提交 `Op::EnterGoalMode` 携带的来源标记，标示由外部驱动多轮续跑而非插件自驱。
const QUEUE_GOAL_DRIVER_SOURCE: &str = "__queue_goal_driver__";

/// 供 `session::queue_driver` 读取的 Goal 控制器只读运行态快照。
#[derive(Debug, Clone, Default)]
pub struct GoalDriverSnapshot {
    /// 活跃中的 Goal 状态（若已进入终态或尚未进入则为 `None`）。
    pub state: Option<GoalState>,
    /// 控制器最近一次结算终态（仅外部队列驱动路径保留至 `ExitGoalMode`）。
    pub outcome: Option<GoalStatus>,
    /// 最近一次校验失败信息（队列驱动器据此立即结清失败，避免盲推续跑）。
    pub last_verify_error: Option<String>,
}

struct GoalPluginRuntimeState {
    controller: Arc<RwLock<Option<Arc<GoalController>>>>,
    /// 在 `EnterGoalMode` 抵达瞬间已在飞行的回合集合；这些回合结清时不得回溯触发 Goal 校验。
    ///
    /// 修复原因/依据：队列 driver 在 `queue start` 工具执行期立即投递 `Op::EnterGoalMode`，
    /// 若不做回合起点边界隔离，当前主回合收尾会被误当作 Goal Turn 1 校验消费掉预设脚本。
    skip_turns: Mutex<HashSet<TurnId>>,
    model_registry: SharedModelRegistry,
    host: Option<Arc<dyn ExtensionHostBridge>>,
    prompt_library: Arc<RwLock<Arc<PromptLibrary>>>,
    goal_max_turns: u32,
    goal_verification_model: Option<String>,
    goal_verify_timeout_secs: Option<u64>,
    turn_baseline: AtomicU32,
}

static GOAL_RESTORE_SEQ: AtomicU64 = AtomicU64::new(1);

fn resolve_goal_client(
    registry: &SharedModelRegistry,
    main_spec: &str,
    configured: Option<&str>,
) -> Option<(String, zhuye_llm::NextClient)> {
    match configured {
        Some(configured) => {
            let pool_candidate = (!configured.contains('/')).then(|| {
                main_spec
                    .split_once('/')
                    .map(|(pool, _)| format!("{pool}/{configured}"))
            });
            if let Some(found) = registry.next_for(configured, &[]) {
                Some((configured.to_string(), found))
            } else if let Some(Some(joined)) = pool_candidate
                && let Some(found) = registry.next_for(&joined, &[])
            {
                Some((joined, found))
            } else if let Some(fallback) = registry.next_for(main_spec, &[]) {
                tracing::warn!(
                    verification_model = %configured,
                    fallback_model = %main_spec,
                    "goal-mode: [goal].verification_model 未命中已注册模型，回退主模型"
                );
                Some((main_spec.to_string(), fallback))
            } else {
                None
            }
        }
        None => registry
            .next_for(main_spec, &[])
            .map(|nc| (main_spec.to_string(), nc)),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_goal_controller_common(
    spec: &str,
    nc: &zhuye_llm::NextClient,
    workspace: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
    telemetry: Option<Arc<zhuye_telemetry::TelemetrySink>>,
    verify_timeout_secs: Option<u64>,
    externally_driven: bool,
    source: GoalControllerSource<'_>,
) -> Arc<GoalController> {
    let verify_model = spec.split_once('/').map_or(spec, |(_, m)| m).to_string();
    let mut builder = match source {
        GoalControllerSource::Fresh {
            goal,
            verify_command,
            token_budget,
        } => GoalController::new(
            goal,
            verify_command,
            token_budget,
            nc.client.clone(),
            cancel,
            telemetry,
        ),
        GoalControllerSource::Restored {
            state,
            reset_stop_counters,
        } => GoalController::from_state(
            state.clone(),
            reset_stop_counters,
            nc.client.clone(),
            cancel,
            telemetry,
        ),
    }
    .with_workspace(workspace)
    .with_model(verify_model)
    .with_external_driver(externally_driven);
    if let Some(secs) = verify_timeout_secs
        && secs > 0
    {
        builder = builder.with_verify_timeout(std::time::Duration::from_secs(secs));
    }
    Arc::new(builder)
}

enum GoalControllerSource<'a> {
    Fresh {
        goal: &'a str,
        verify_command: Option<String>,
        token_budget: Option<u64>,
    },
    Restored {
        state: &'a GoalState,
        reset_stop_counters: bool,
    },
}

impl GoalPluginRuntimeState {
    fn active_state_for_turn(&self, turn_id: Option<TurnId>) -> Option<GoalState> {
        if let Some(tid) = turn_id
            && self.skip_turns.lock().contains(&tid)
        {
            return None;
        }
        let guard = self.controller.read();
        let ctrl = guard.as_ref()?;
        let state = ctrl.snapshot()?;
        (state.status == GoalStatus::Active).then_some(state)
    }

    fn resolved_prompt_set(&self, model_spec: &str) -> PromptSet {
        self.prompt_library.read().resolve(model_spec)
    }

    fn clear_all(&self) {
        self.skip_turns.lock().clear();
        if let Some(c) = self.controller.write().take() {
            c.clear();
        }
    }
}

struct GoalOpHandler {
    state: Arc<GoalPluginRuntimeState>,
}

#[async_trait]
impl PluginOpHandler for GoalOpHandler {
    fn handler_id(&self) -> &str {
        "goal-mode:op-handler"
    }

    fn op_kinds(&self) -> &[&'static str] {
        &["enter_goal_mode", "exit_goal_mode"]
    }

    async fn handle_op(&self, op: &Op, ctx: &PluginOpContext) -> Result<(), String> {
        match op {
            Op::EnterGoalMode {
                goal,
                verify_command,
                token_budget,
            } => {
                let main_spec = ctx.host.main_model_spec();
                let Some((spec, nc)) = resolve_goal_client(
                    &self.state.model_registry,
                    &main_spec,
                    self.state.goal_verification_model.as_deref(),
                ) else {
                    tracing::warn!("goal-mode: no LLM client available for verification");
                    let ev = Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        EventMsg::Error(ErrorEvent {
                            code: "GOAL_NO_CLIENT".into(),
                            message:
                                "目标模式未开启:没有可用的 LLM 客户端(检查 provider / api_key 配置)"
                                    .into(),
                            details: None,
                        }),
                    );
                    ctx.host.emit_turn_and_session(&ctx.turn_tx, ev).await;
                    return Ok(());
                };
                let externally_driven =
                    ctx.source_command.as_deref() == Some(QUEUE_GOAL_DRIVER_SOURCE);
                let telemetry = ctx
                    .host
                    .telemetry_sink_any()
                    .and_then(|any| any.downcast::<zhuye_telemetry::TelemetrySink>().ok());
                let in_flight = ctx.host.active_turn_ids();
                {
                    let mut skip = self.state.skip_turns.lock();
                    skip.clear();
                    skip.extend(in_flight);
                }
                self.state.turn_baseline.store(0, Ordering::Release);
                let controller = build_goal_controller_common(
                    &spec,
                    &nc,
                    ctx.host.current_workspace(),
                    ctx.host.cancel_token(),
                    telemetry,
                    self.state.goal_verify_timeout_secs,
                    externally_driven,
                    GoalControllerSource::Fresh {
                        goal,
                        verify_command: verify_command.clone(),
                        token_budget: *token_budget,
                    },
                );
                *self.state.controller.write() = Some(controller);
                ctx.host.invalidate_prompt_cache();
                tracing::info!(goal = %goal, externally_driven, "goal-mode entered");
                Ok(())
            }
            Op::ExitGoalMode => {
                self.state.clear_all();
                ctx.host.invalidate_prompt_cache();
                tracing::info!("goal-mode exited");
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

struct GoalPromptContributor {
    state: Arc<GoalPluginRuntimeState>,
}

impl PromptSectionContributor for GoalPromptContributor {
    fn section_id(&self) -> &str {
        "goal-mode:active"
    }

    fn placement(&self) -> SectionPlacement {
        SectionPlacement::FrozenHeader
    }

    fn suppresses_default_final_ephemeral(&self, ctx: &PromptSectionContext<'_>) -> bool {
        self.state.active_state_for_turn(ctx.turn_id).is_some()
    }

    fn render_with_context(&self, ctx: &PromptSectionContext<'_>) -> Option<String> {
        let goal_state = self.state.active_state_for_turn(ctx.turn_id)?;
        let verify_line = goal_state
            .verify_command
            .as_deref()
            .filter(|cmd| !cmd.trim().is_empty())
            .map_or_else(String::new, |cmd| {
                format!("\nRequired verify command: `{cmd}`")
            });
        Some(format!(
            "\n## Goal Mode Active\n\
             Active objective: {}{verify_line}\n\
             Goal turn: {}\n\
             You are executing autonomously in Goal mode: perform the actual code edits, builds, \
             and verification directly. Do NOT stop after only writing an analysis or plan or asking \
             whether to proceed unless genuinely blocked by an external constraint. If this turn approaches \
             its single-turn tool-step limit, summarize completed edits, verified checks, and exact remaining \
             work instead of writing a fake FINAL ANSWER; when this turn finishes, an independent verifier \
             checks completion and automatically continues until the goal is met.\n",
            goal_state.goal,
            goal_state.turn_count + 1,
        ))
    }

    fn render_section(&self, workspace: &Path, model_spec: &str) -> Option<String> {
        let ctx = PromptSectionContext::minimal(workspace, model_spec);
        self.render_with_context(&ctx)
    }
}

struct GoalLifecycleHook {
    state: Arc<GoalPluginRuntimeState>,
}

#[async_trait]
impl Hook for GoalLifecycleHook {
    fn name(&self) -> &str {
        "goal-mode:lifecycle"
    }

    fn events(&self) -> &[HookEventKind] {
        &[
            HookEventKind::BeforeModelCall,
            HookEventKind::TurnSettled,
            HookEventKind::SessionEnd,
        ]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        match event {
            HookEvent::BeforeModelCall {
                model_spec,
                iteration,
                max_iterations,
                force_final_answer,
                ctx,
                ..
            } => {
                if self
                    .state
                    .active_state_for_turn(Some(ctx.turn_id))
                    .is_none()
                {
                    return Ok(HookDecision::Allow);
                }
                if *force_final_answer {
                    // 注意：`model_call` 的强制收尾轮不沿用单回合 `ToolExec` 历史或会在外部跳过默认文本；
                    // 此处显式带上两句约定提示词，使模型收口为进度检查点总结而非输出假 `FINAL ANSWER:`。
                    return Ok(HookDecision::InjectMessage(SystemMessage::new(
                        "You have reached the tool-step limit for this single turn. Tools are paused \
                         for this turn-boundary wrap-up; do NOT output a FINAL ANSWER stub or claim completion \
                         if items remain. Concretely summarize what edits/verifications succeeded and list \
                         exact remaining items so Goal mode can verify and continue in the next turn. \
                         Goal mode will automatically verify and continue in the next turn.",
                    )));
                }
                if *iteration > 0 && *max_iterations > 0 {
                    let remaining = max_iterations.saturating_sub(*iteration);
                    if remaining <= 2 {
                        let set = self.state.resolved_prompt_set(model_spec);
                        let tpl = set.get_or(
                            "runtime.nudge-final-goal",
                            "You are on iteration {{ iteration }}/{{ max_iterations }} of this turn. Finish \
                             any immediate verification and write a clear checkpoint summary of what was \
                             completed, what was verified, and what remains — Goal mode will automatically \
                             verify and continue in the next turn. Do NOT use {{ final_answer_template }} or \
                             claim completion if work remains.",
                        );
                        let vars = serde_json::json!({
                            "iteration": *iteration,
                            "max_iterations": *max_iterations,
                            "final_answer_template": FINAL_ANSWER_TEMPLATE,
                        });
                        let text =
                            zhuye_prompt::render(tpl, &vars).unwrap_or_else(|_| tpl.to_string());
                        return Ok(HookDecision::InjectMessage(SystemMessage::new(text)));
                    }
                }
                Ok(HookDecision::Allow)
            }
            HookEvent::TurnSettled {
                turn_id,
                tool_calls,
                total_tokens,
                termination_reason,
                final_assistant_text,
                ..
            } => {
                if self.state.skip_turns.lock().remove(turn_id) {
                    return Ok(HookDecision::Allow);
                }
                let Some(goal) = self.state.controller.read().clone() else {
                    return Ok(HookDecision::Allow);
                };
                if let Some(host) = &self.state.host {
                    goal.set_workspace(host.current_workspace());
                }
                if goal.snapshot().is_none() {
                    return Ok(HookDecision::Allow);
                }
                let goal_token_budget = goal.snapshot().and_then(|s| s.token_budget);
                let budget_exceeded = termination_reason == "token_budget_exceeded";
                let work_context = if final_assistant_text.trim().is_empty() {
                    format!("(本轮未生成正文总结；共执行 {tool_calls} 次工具调用)")
                } else {
                    final_assistant_text.clone()
                };
                let telemetry = self
                    .state
                    .host
                    .as_ref()
                    .and_then(|h| h.telemetry_sink_any())
                    .and_then(|any| any.downcast::<zhuye_telemetry::TelemetrySink>().ok());

                let mut decisions: Vec<HookDecision> = Vec::new();
                match goal
                    .on_turn_end_with_signals(&work_context, *total_tokens, Some(*tool_calls))
                    .await
                {
                    Ok(tr) => {
                        if let Some(prompt) = tr.continuation_prompt.as_ref() {
                            let cancel_requested = self
                                .state
                                .host
                                .as_ref()
                                .is_some_and(|h| h.cancel_token().is_cancelled());
                            let externally_driven = goal.is_externally_driven();
                            let standalone_still_armed = !externally_driven
                                && !budget_exceeded
                                && !cancel_requested
                                && self.state.controller.read().is_some();
                            if standalone_still_armed {
                                let baseline = self.state.turn_baseline.load(Ordering::Acquire);
                                let turns_done = tr.turn_count.saturating_sub(baseline);
                                let cap = self.state.goal_max_turns;
                                if turns_done >= cap {
                                    if let Some(c) = self.state.controller.write().take() {
                                        c.clear();
                                    }
                                    if let Some(host) = &self.state.host {
                                        host.invalidate_prompt_cache();
                                    }
                                    if let Ok(payload) = serde_json::to_value(EventMsg::Error(
                                        ErrorEvent {
                                            code: "GOAL_TURN_CAP".into(),
                                            message: format!(
                                                "Goal 已达自动续跑轮次上限 ({cap} 轮) 并停止，请检查当前结果或手动继续"
                                            ),
                                            details: Some(serde_json::json!({
                                                "turns_done": turns_done,
                                                "cap": cap,
                                                "tokens_used": tr.tokens_used,
                                            })),
                                        },
                                    )) {
                                        decisions.push(HookDecision::EmitEvent(payload));
                                    }
                                } else {
                                    // 修复原因/依据：仅在真正调度续跑时注入 steering 文本，避免达到轮次上限或取消后残留幽灵续跑提示污染下次用户输入。
                                    if let Some(host) = &self.state.host {
                                        host.push_steering_text(
                                            format!("[goal continuation] {prompt}"),
                                            None,
                                        );
                                    }
                                    decisions.push(HookDecision::ScheduleNextTurn {
                                        input: String::new(),
                                        reason: "goal-cont".to_string(),
                                        emit_wake: true,
                                    });
                                }
                            } else if !externally_driven
                                && budget_exceeded
                                && !cancel_requested
                                && self.state.controller.read().is_some()
                            {
                                // 修复原因/依据：会话 token 预算耗尽导致无法继续排程续跑时，若不清理控制器并发射
                                // GOAL_BUDGET_EXCEEDED，前端会滞留在 Active 无续跑假死态且无法展示恢复/播放入口。
                                if let Some(c) = self.state.controller.write().take() {
                                    c.clear();
                                }
                                if let Some(host) = &self.state.host {
                                    host.invalidate_prompt_cache();
                                }
                                let err = goal_stop_error_event(
                                    GoalStopReason::BudgetLimited,
                                    &tr,
                                    goal_token_budget,
                                );
                                if let Ok(payload) = serde_json::to_value(EventMsg::Error(err)) {
                                    decisions.push(HookDecision::EmitEvent(payload));
                                }
                            } else if externally_driven && !cancel_requested && !budget_exceeded {
                                if let Some(host) = &self.state.host {
                                    host.push_steering_text(
                                        format!("[goal continuation] {prompt}"),
                                        None,
                                    );
                                }
                            }
                        } else if !goal.is_externally_driven() {
                            self.state.controller.write().take();
                            if let Some(host) = &self.state.host {
                                host.invalidate_prompt_cache();
                            }
                            if let Some(stop_reason) = tr.stop_reason {
                                let err =
                                    goal_stop_error_event(stop_reason, &tr, goal_token_budget);
                                if let Ok(payload) = serde_json::to_value(EventMsg::Error(err)) {
                                    decisions.push(HookDecision::EmitEvent(payload));
                                }
                            }
                        }
                        if let Some(sink) = &telemetry {
                            sink.record_goal_event(
                                Some(&turn_id.to_string()),
                                "goal.turn.verified",
                                zhuye_telemetry::Level::Info,
                                serde_json::json!({
                                    "verdict": match &tr.verdict {
                                        GoalVerdict::Met { .. } => "met",
                                        GoalVerdict::Unmet { .. } => "unmet",
                                        GoalVerdict::Blocked { .. } => "blocked",
                                    },
                                    "status": tr.status.as_str(),
                                    "goal_turn": tr.turn_count,
                                    "tool_calls": tool_calls,
                                    "tokens_used": total_tokens,
                                    "goal_tokens_total": tr.tokens_used,
                                }),
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "goal verification failed; stopping auto continuation");
                        let turns_done = goal.snapshot().map_or(0, |s| s.turn_count);
                        if !goal.is_externally_driven() {
                            if let Some(c) = self.state.controller.write().take() {
                                c.clear();
                            }
                            if let Some(host) = &self.state.host {
                                host.invalidate_prompt_cache();
                            }
                        }
                        if let Ok(payload) = serde_json::to_value(EventMsg::Error(ErrorEvent {
                            code: "GOAL_VERIFY_FAILED".into(),
                            message: format!("Goal 自动校验失败，已停止自动续跑: {e}"),
                            details: None,
                        })) {
                            decisions.push(HookDecision::EmitEvent(payload));
                        }
                        if let Some(sink) = &telemetry {
                            sink.record_goal_event(
                                Some(&turn_id.to_string()),
                                "goal.turn.verify_error",
                                zhuye_telemetry::Level::Warn,
                                serde_json::json!({
                                    "error": e.to_string(),
                                    "goal_turn": turns_done,
                                    "tool_calls": tool_calls,
                                    "tokens_used": total_tokens,
                                }),
                            );
                        }
                    }
                }

                Ok(match decisions.len() {
                    0 => HookDecision::Allow,
                    1 => decisions.into_iter().next().unwrap(),
                    _ => HookDecision::Combined(decisions),
                })
            }
            HookEvent::SessionEnd { .. } => {
                self.state.clear_all();
                Ok(HookDecision::Allow)
            }
            _ => Ok(HookDecision::Allow),
        }
    }
}

struct GoalInterruptListener {
    state: Arc<GoalPluginRuntimeState>,
}

impl SessionInterruptListener for GoalInterruptListener {
    fn listener_id(&self) -> &str {
        "goal-mode:interrupt-listener"
    }

    fn on_interrupt(&self, child_id: Option<&str>) {
        if child_id.is_some() {
            return;
        }
        // 用户按 Esc 主动中断时清空直连 `/goal`（避免后续正常对话被当成 Goal 回合续跑校验）；
        // 外部队列驱动路径由 `queue_driver` 自行侦听中断与退场。
        let should_clear = self
            .state
            .controller
            .read()
            .as_ref()
            .is_some_and(|c| !c.is_externally_driven());
        if should_clear {
            self.state.clear_all();
            if let Some(host) = &self.state.host {
                host.invalidate_prompt_cache();
            }
        }
    }
}

struct GoalSnapshotProvider {
    controller: Arc<RwLock<Option<Arc<GoalController>>>>,
}

impl ExtensionSnapshotProvider for GoalSnapshotProvider {
    fn extension_id(&self) -> &str {
        "goal-mode"
    }

    fn snapshot_any(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.controller
            .read()
            .as_ref()
            .and_then(|c| c.snapshot())
            .map(|state| Arc::new(state) as Arc<dyn Any + Send + Sync>)
    }

    fn snapshot_json(&self) -> Option<serde_json::Value> {
        self.controller
            .read()
            .as_ref()
            .and_then(|c| c.snapshot())
            .and_then(|state| serde_json::to_value(state).ok())
    }
}

struct GoalDriverSnapshotProvider {
    controller: Arc<RwLock<Option<Arc<GoalController>>>>,
}

impl ExtensionSnapshotProvider for GoalDriverSnapshotProvider {
    fn extension_id(&self) -> &str {
        "goal-mode:driver"
    }

    fn snapshot_any(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        let guard = self.controller.read();
        let snap = match guard.as_ref() {
            Some(c) => GoalDriverSnapshot {
                state: c.snapshot(),
                outcome: c.outcome(),
                last_verify_error: c.last_verify_error(),
            },
            None => GoalDriverSnapshot::default(),
        };
        Some(Arc::new(snap) as Arc<dyn Any + Send + Sync>)
    }

    fn snapshot_json(&self) -> Option<serde_json::Value> {
        let guard = self.controller.read();
        let c = guard.as_ref()?;
        Some(serde_json::json!({
            "active": c.snapshot(),
            "outcome": c.outcome().map(|o| o.as_str()),
            "last_verify_error": c.last_verify_error(),
        }))
    }
}

/// 为非 Complete 的 Goal 终止态构造明确的结构化错误事件。
fn goal_stop_error_event(
    reason: GoalStopReason,
    tr: &TurnResult,
    token_budget: Option<u64>,
) -> ErrorEvent {
    let remaining: Vec<String> = match &tr.verdict {
        GoalVerdict::Unmet { remaining } => remaining.clone(),
        _ => Vec::new(),
    };
    let remaining_suffix = if remaining.is_empty() {
        String::new()
    } else {
        format!("；未完成项：{}", remaining.join("；"))
    };
    match reason {
        GoalStopReason::BudgetLimited => ErrorEvent {
            code: "GOAL_BUDGET_EXCEEDED".into(),
            message: format!(
                "Goal 有效 token 消耗已达预算上限（{} / {}），已停止自动续跑{}",
                tr.tokens_used,
                token_budget.map_or_else(|| "?".into(), |b| b.to_string()),
                remaining_suffix,
            ),
            details: Some(serde_json::json!({
                "tokens_used": tr.tokens_used,
                "token_budget": token_budget,
                "turn_count": tr.turn_count,
                "remaining": remaining,
            })),
        },
        GoalStopReason::RepeatedBlocker => {
            let blocker = match &tr.verdict {
                GoalVerdict::Blocked { reason } => reason.as_str(),
                _ => "未知阻塞原因",
            };
            ErrorEvent {
                code: "GOAL_BLOCKED".into(),
                message: format!("Goal 连续多次遇到相同阻塞，已停止自动续跑：{blocker}"),
                details: Some(serde_json::json!({
                    "reason": blocker,
                    "turn_count": tr.turn_count,
                    "tokens_used": tr.tokens_used,
                })),
            }
        }
        GoalStopReason::NoProgress => ErrorEvent {
            code: "GOAL_NO_PROGRESS".into(),
            message: format!(
                "Goal 连续 {} 轮未执行工具且未达成目标，已停止自动续跑（避免无工具空转）{}",
                NO_PROGRESS_THRESHOLD, remaining_suffix,
            ),
            details: Some(serde_json::json!({
                "no_progress_threshold": NO_PROGRESS_THRESHOLD,
                "turn_count": tr.turn_count,
                "tokens_used": tr.tokens_used,
                "remaining": remaining,
            })),
        },
    }
}

/// 内嵌 `goal-mode` 运行时插件（默认启用）。
#[derive(Default)]
pub struct GoalModePlugin {
    default_max_turns: Option<u32>,
    default_verification_model: Option<String>,
    default_verify_timeout_secs: Option<u64>,
    initial_state: Option<(GoalState, bool)>,
    initial_restore_tag: u64,
}

impl GoalModePlugin {
    /// 创建 `goal-mode` 插件实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入来自 `[goal].max_turns` 等外部配置段的默认最大自动续跑轮次。
    pub fn with_default_max_turns(mut self, max_turns: Option<u32>) -> Self {
        self.default_max_turns = max_turns.filter(|n| *n > 0);
        self
    }

    /// 注入来自 `[goal].verification_model` 的自校验模型 spec（缺省回退主模型）。
    pub fn with_default_verification_model(mut self, model: Option<String>) -> Self {
        self.default_verification_model = model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    /// 注入来自 `[goal].verify_timeout_seconds` 的校验命令超时秒数。
    pub fn with_default_verify_timeout_seconds(mut self, secs: Option<u64>) -> Self {
        self.default_verify_timeout_secs = secs.filter(|s| *s > 0);
        self
    }

    /// 注入需随线程构造/热重载恢复挂载的 `GoalState` 与停机计数器重置标识。
    pub fn with_initial_state(mut self, initial: Option<(GoalState, bool)>) -> Self {
        self.initial_restore_tag = match &initial {
            Some((st, reset)) => {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                st.goal.hash(&mut h);
                st.turn_count.hash(&mut h);
                st.tokens_used.hash(&mut h);
                reset.hash(&mut h);
                GOAL_RESTORE_SEQ
                    .fetch_add(1, Ordering::Relaxed)
                    .hash(&mut h);
                h.finish() | 1
            }
            None => 0,
        };
        self.initial_state = initial;
        self
    }
}

#[async_trait]
impl RuntimePlugin for GoalModePlugin {
    fn name(&self) -> &str {
        "goal-mode"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_fingerprint(&self) -> u64 {
        let mut h = u64::from(self.default_max_turns.unwrap_or(0));
        if let Some(secs) = self.default_verify_timeout_secs {
            h ^= secs.rotate_left(17);
        }
        if let Some(m) = &self.default_verification_model {
            for b in m.as_bytes() {
                h = h.wrapping_mul(131).wrapping_add(u64::from(*b));
            }
        }
        h ^= self.initial_restore_tag.rotate_left(7);
        h
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let controller: Arc<RwLock<Option<Arc<GoalController>>>> = Arc::new(RwLock::new(None));
        let prompt_lib = if ctx.extra_prompt_dirs.is_empty() {
            zhuye_prompt::library()
        } else {
            let dir_refs: Vec<&Path> = ctx.extra_prompt_dirs.iter().map(PathBuf::as_path).collect();
            Arc::new(PromptLibrary::scan_dirs(&dir_refs))
        };
        let config_max_turns = ctx
            .config
            .get("max_turns")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0);
        let goal_max_turns = config_max_turns
            .or(self.default_max_turns)
            .unwrap_or(DEFAULT_MAX_STANDALONE_GOAL_TURNS);
        let config_verification_model = ctx
            .config
            .get("verification_model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let goal_verification_model =
            config_verification_model.or_else(|| self.default_verification_model.clone());
        let config_verify_timeout = ctx
            .config
            .get("verify_timeout_seconds")
            .and_then(|v| v.as_u64())
            .filter(|s| *s > 0);
        let goal_verify_timeout_secs = config_verify_timeout.or(self.default_verify_timeout_secs);

        let mut initial_turn_baseline = 0u32;
        if let Some((ref initial_goal, reset_stop_counters)) = self.initial_state {
            let main_spec = ctx
                .host_bridge
                .as_ref()
                .map_or(Default::default(), |h| h.main_model_spec());
            if let Some((spec, nc)) = resolve_goal_client(
                &ctx.model_registry,
                &main_spec,
                goal_verification_model.as_deref(),
            ) {
                let workspace = ctx
                    .host_bridge
                    .as_ref()
                    .map_or_else(|| ctx.workspace.clone(), |h| h.current_workspace());
                let cancel = ctx
                    .host_bridge
                    .as_ref()
                    .map_or_else(|| ctx.cancel.clone(), |h| h.cancel_token());
                let telemetry = ctx
                    .host_bridge
                    .as_ref()
                    .and_then(|h| h.telemetry_sink_any())
                    .and_then(|any| any.downcast::<zhuye_telemetry::TelemetrySink>().ok());
                let restored = build_goal_controller_common(
                    &spec,
                    &nc,
                    workspace,
                    cancel,
                    telemetry,
                    goal_verify_timeout_secs,
                    false,
                    GoalControllerSource::Restored {
                        state: initial_goal,
                        reset_stop_counters,
                    },
                );
                *controller.write() = Some(restored);
                initial_turn_baseline = initial_goal.turn_count;
                if let Some(host) = &ctx.host_bridge {
                    host.invalidate_prompt_cache();
                }
            } else {
                tracing::warn!(
                    main_spec = %main_spec,
                    "goal-mode mount: 无法解析自校验 LLM 客户端，跳过初始 GoalState 恢复"
                );
            }
        }

        let state = Arc::new(GoalPluginRuntimeState {
            controller: Arc::clone(&controller),
            skip_turns: Mutex::new(HashSet::new()),
            model_registry: ctx.model_registry,
            host: ctx.host_bridge.clone(),
            prompt_library: Arc::new(RwLock::new(prompt_lib)),
            goal_max_turns,
            goal_verification_model,
            goal_verify_timeout_secs,
            turn_baseline: AtomicU32::new(initial_turn_baseline),
        });

        let mut tools: Vec<(PluginToolTrust, Arc<dyn zhuye_tools::Tool>)> = Vec::new();
        if let Some(sub_tx) = ctx.host_bridge.as_ref().and_then(|h| h.submission_sender()) {
            tools.push((
                PluginToolTrust::Builtin,
                Arc::new(GoalTool::new(sub_tx, Arc::clone(&controller))),
            ));
        }

        Ok(PluginContributions {
            hooks: vec![Arc::new(GoalLifecycleHook {
                state: Arc::clone(&state),
            })],
            tools,
            prompt_sections: vec![Arc::new(GoalPromptContributor {
                state: Arc::clone(&state),
            })],
            op_handlers: vec![Arc::new(GoalOpHandler {
                state: Arc::clone(&state),
            })],
            state_snapshots: vec![
                Arc::new(GoalSnapshotProvider {
                    controller: Arc::clone(&controller),
                }),
                Arc::new(GoalDriverSnapshotProvider { controller }),
            ],
            interrupt_listeners: vec![Arc::new(GoalInterruptListener { state })],
            ..Default::default()
        })
    }
}
