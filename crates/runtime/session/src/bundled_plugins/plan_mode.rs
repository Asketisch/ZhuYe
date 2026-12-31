//! 内嵌 `plan-mode` 运行时插件（默认开启，可通过 `[plugins].disabled_plugins` 或 `--plugin-profile pure` 关闭）。
//!
//! 将原硬编码在 `core` / `tools` / `session/hooks` 的整套 Plan 模式能力收敛为可热插拔插件：
//! 1. **工具面**：注册 `EnterPlanMode` / `ExitPlanMode` / `PlanWrite`（均为 `always_visible = true`）；
//! 2. **只读门控**：注册 [`PlanModeGate`]（禁止在 `PermissionMode::Plan` 下执行写操作）；
//! 3. **模型前置与收尾守卫**：`BeforeModelCall` 在 Plan 模式下隐藏 `write`/`edit`、保护预算收尾工具，
//!    `Stop` 在写出草稿却未调用 `ExitPlanMode` 时最多否决 2 次；
//! 4. **工具后置结算**：[`PostToolSettlement`] 在 `ToolCallEnd` 发送之后拦截 `EnterPlanMode`/`ExitPlanMode`
//!    阻塞等待人类审批并原地重写 `ToolResult` 文案，并在草稿写入 `.zhuye/plan/` 后广播 `PlanDraftUpdated`；
//! 5. **控制面 Op 路由**：接管 `Op::EnterPlanMode` / `Op::ExitPlanMode` / `Op::PlanApproval`；
//! 6. **提示词注入**：按策略在冻结头与模式提示中注入 Plan 规则与 `## Active Mode` / `## Previous Turn`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use zhuye_hooks::builtins::PlanModeGate;
use zhuye_hooks::{
    Hook, HookContext, HookDecision, HookError, HookEvent, HookEventKind, SystemMessage,
};
use zhuye_plugin::native::{
    ExtensionHostBridge, PermissionModeListener, PluginContributions, PluginMountContext,
    PluginOpContext, PluginOpHandler, PluginToolTrust, PostToolSettlement,
    PostToolSettlementContext, PromptSectionContext, PromptSectionContributor, RuntimePlugin,
    SectionPlacement,
};
use zhuye_prompt::{PLAN_MODE_HEADER, PromptLibrary};
use zhuye_protocol::{
    AbortReason, ContentBlock, Event, EventMsg, InteractionOutcome, InteractionResolvedEvent, Op,
    PermissionMode, PlanApprovalChoice, PlanApprovedEvent, PlanDraftUpdatedEvent, PlanId,
    PlanReadyEvent, PlanRejectedEvent, PlanRequestEvent, PlanStepEvent, PlanStepStatus,
    RolloutRecord, RolloutRecorder, Submission, ThreadId, ThreadSettingsOverrides, TurnId,
    UserInputItem,
};
use zhuye_tools::approval::{AskUserQuestionWaiters, PendingRegistry, pending_resolve};
use zhuye_tools::builtins::{EnterPlanModeTool, ExitPlanModeTool, PlanWriteTool};
use zhuye_tools::{PlanApprovalGate, ToolResult};

/// `Op::ExitPlanMode` 与 `ExitPlanModeTool` 省略 markdown 时的确定性安全回退。
pub const FALLBACK_PLAN_MARKDOWN: &str = "(plan markdown not provided — pass `markdown` to ExitPlanModeTool or supply plan content in your prior assistant turn)";

/// Plan markdown 落盘目录，相对于工作区根（`<workspace>/.zhuye/plan/`）。
pub const DEFAULT_PLAN_DIR: &str = ".zhuye/plan";

const DEFAULT_ACTIVE_MODE_PLAN: &str = "## Active Mode\n\
    You are currently in Plan mode (read-only — `write` / `edit` are hidden from your tool list). \
    Research the codebase, then use the `PlanWrite` tool to write your complete plan as full Markdown \
    to the plan file (path shown in the per-turn reminder below). Once the plan file is written, \
    you MUST end the turn by calling `ExitPlanMode` to request user approval — it reads the plan \
    from the file. Do not end the turn with a text summary and do NOT use the FINAL ANSWER template \
    after PlanWrite succeeds. Do not call `ExitPlanMode` before writing the plan file. Do not keep \
    researching once you can articulate the plan. Do NOT call `EnterPlanMode` — you are already in \
    Plan mode; calling it again will trigger a redundant confirmation popup and a tool-denied error.\n";

const DEFAULT_NUDGE_PLAN_SUBMIT: &str = "The plan file has been written with PlanWrite but ExitPlanMode has NOT been called yet. \
     Call ExitPlanMode NOW to submit the plan for user approval. Do not output any other content.";

const DEFAULT_NUDGE_FINAL_PLAN: &str = "You are on iteration {{ iteration }}/{{ max_iterations }} and are about to run \
     out of turns. Stop researching NOW. If you have already written the plan file \
     with PlanWrite, call ExitPlanMode immediately to submit it for approval. If \
     you have not, write a concise plan with PlanWrite first, then call \
     ExitPlanMode. Do NOT answer with a text summary.";

const WRAPUP_PLAN_REMINDER: &str = "You have reached the maximum number of tool-use steps for this task. Finish the planning \
     flow NOW: if the plan file has been written with PlanWrite, call ExitPlanMode immediately \
     to submit it for approval; otherwise write a concise plan with PlanWrite first and then \
     call ExitPlanMode. Do NOT answer with a text summary.";

/// Plan 审批方向，决定同一个 [`PlanApprovalChoice`] 落入哪个目标权限模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDirection {
    /// `ExitPlanMode`：离开 Plan 模式进入执行（`AutoMode` -> `Auto`，`ManualApprove` -> `Prompt`）。
    Exit,
    /// `EnterPlanMode`：进入 `PermissionMode::Plan`。
    Enter,
}

/// 单回合 Plan 收尾守卫的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanLifecycle {
    /// 本回合尚未写出 Plan 草稿。
    #[default]
    Idle,
    /// 本回合已写出（或更新）Plan 草稿，但尚未通过 `ExitPlanMode` 提交审批。
    DraftWritten,
    /// 本回合已派发 `ExitPlanMode`（批准退出或等待外层收口），允许文本收尾。
    AwaitingOrDispatched,
    /// 用户在 `ExitPlanMode` 审批中选择 `Revise`：退回待修订态。
    ReviseRequested,
}

/// 封装 Plan 模式在一回合内的收尾防死锁守卫状态。
#[derive(Debug, Default, Clone)]
pub struct PlanTurnState {
    phase: PlanLifecycle,
    stop_guard_attempts: u32,
}

impl PlanTurnState {
    /// 单回合允许否决纯文本收尾的最大次数（防死循环，触顶放行给用户接管）。
    pub const MAX_STOP_GUARD_ATTEMPTS: u32 = 2;

    /// 当前生命周期阶段。
    pub fn phase(&self) -> PlanLifecycle {
        self.phase
    }

    /// 已触发收尾否决的次数。
    pub fn stop_guard_attempts(&self) -> u32 {
        self.stop_guard_attempts
    }

    /// 检测到 Plan 草稿成功写入 `.zhuye/plan/` 后调用。
    pub fn on_draft_written(&mut self) {
        if !matches!(self.phase, PlanLifecycle::AwaitingOrDispatched) {
            self.phase = PlanLifecycle::DraftWritten;
        }
    }

    /// 在 `ExitPlanMode` 分支开始派发 `PlanReady` 前调用。
    pub fn on_ready_dispatched(&mut self) {
        self.phase = PlanLifecycle::AwaitingOrDispatched;
    }

    /// 用户在 `ExitPlanMode` 审批中选择 `Revise` 时调用，解除 `AwaitingOrDispatched` 锁定，
    /// 使下一次 `on_draft_written` 能够重新武装收尾守卫。
    pub fn on_revise_requested(&mut self) {
        self.phase = PlanLifecycle::ReviseRequested;
    }

    /// `Stop` 钩子询问是否应否决本次纯文本收尾并逼模型调用 `ExitPlanMode`。
    pub fn try_veto_text_completion(&mut self, mode: PermissionMode) -> Option<u32> {
        if mode != PermissionMode::Plan {
            return None;
        }
        if self.phase != PlanLifecycle::DraftWritten {
            return None;
        }
        if self.stop_guard_attempts >= Self::MAX_STOP_GUARD_ATTEMPTS {
            return None;
        }
        self.stop_guard_attempts = self.stop_guard_attempts.saturating_add(1);
        Some(self.stop_guard_attempts)
    }
}

/// 返回指定会话专属的 plan 目录：`<workspace>/.zhuye/plan/sessions/<session_id>/`。
pub fn session_plan_dir(workspace: &Path, session_id: ThreadId) -> PathBuf {
    workspace
        .join(DEFAULT_PLAN_DIR)
        .join("sessions")
        .join(session_id.to_string())
}

/// 把 plan markdown 落盘到 `<workspace>/.zhuye/plan/<plan_id>.md`。
pub fn persist_plan_markdown(workspace: &Path, plan_id: PlanId, markdown: &str) -> Option<PathBuf> {
    let dir = workspace.join(DEFAULT_PLAN_DIR);
    let path = dir.join(format!("{plan_id}.md"));
    match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, markdown)) {
        Ok(()) => {
            tracing::info!(plan_id = %plan_id, path = %path.display(), "plan markdown persisted");
            Some(path)
        }
        Err(e) => {
            tracing::warn!(plan_id = %plan_id, error = %e, "failed to persist plan markdown");
            None
        }
    }
}

/// 把 plan markdown 落盘到当前会话专属目录 `<workspace>/.zhuye/plan/sessions/<session_id>/<plan_id>.md`。
pub fn persist_plan_markdown_for_session(
    workspace: &Path,
    session_id: ThreadId,
    plan_id: PlanId,
    markdown: &str,
) -> Option<PathBuf> {
    let dir = session_plan_dir(workspace, session_id);
    let path = dir.join(format!("{plan_id}.md"));
    match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, markdown)) {
        Ok(()) => {
            tracing::info!(
                session_id = %session_id,
                plan_id = %plan_id,
                path = %path.display(),
                "session-scoped plan markdown persisted"
            );
            Some(path)
        }
        Err(e) => {
            tracing::warn!(
                session_id = %session_id,
                plan_id = %plan_id,
                error = %e,
                "failed to persist session-scoped plan markdown"
            );
            None
        }
    }
}

/// 递归扫描指定目录，返回最新修改的非空 `.md` 文件正文。
pub fn read_latest_plan_file_in(dir: &Path) -> Option<String> {
    fn collect_newest(dir: &Path, best: &mut Option<(std::time::SystemTime, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                collect_newest(&path, best);
                continue;
            }
            if ft.is_file()
                && path.extension().is_some_and(|ext| ext == "md")
                && let Ok(meta) = entry.metadata()
                && let Ok(modified) = meta.modified()
            {
                let replace = best.as_ref().is_none_or(|(prev, _)| modified > *prev);
                if replace {
                    *best = Some((modified, path));
                }
            }
        }
    }

    let mut best = None;
    collect_newest(dir, &mut best);
    let (_, latest) = best?;
    let content = std::fs::read_to_string(&latest).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 仅当 `<workspace>/.zhuye/plan/sessions/` 下不存在其他会话目录冲突时，读取根目录遗留 `.md` 草稿。
fn read_legacy_root_plan_file_if_uncontested(
    workspace: &Path,
    current_session_id: Option<ThreadId>,
) -> Option<String> {
    let plan_dir = workspace.join(DEFAULT_PLAN_DIR);
    let sessions_dir = plan_dir.join("sessions");
    if let Ok(rd) = std::fs::read_dir(&sessions_dir) {
        let current_name = current_session_id.map(|id| id.to_string());
        for entry in rd.filter_map(|e| e.ok()) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| current_name.as_deref() != Some(name))
            {
                return None;
            }
        }
    }
    let rd = std::fs::read_dir(&plan_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in rd.filter_map(|e| e.ok()) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "md")
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && best.as_ref().is_none_or(|(prev, _)| modified > *prev)
        {
            best = Some((modified, path));
        }
    }
    let (_, latest) = best?;
    let content = std::fs::read_to_string(&latest).ok()?;
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 递归扫描 `<workspace>/.zhuye/plan/` 目录，返回最新修改的非空 `.md` 文件正文。
pub fn read_latest_plan_file(workspace: &Path) -> Option<String> {
    read_latest_plan_file_in(&workspace.join(DEFAULT_PLAN_DIR))
}

/// 解析 `ExitPlanMode` 提交时应展示给用户的计划正文（参数 -> 助手文本块 -> 确定性回退）。
pub fn resolve_plan_markdown_from_texts(
    args: &serde_json::Value,
    assistant_text_blocks: &[String],
) -> String {
    if let Some(s) = args.get("markdown").and_then(|v| v.as_str()) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    for text in assistant_text_blocks.iter().rev() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    FALLBACK_PLAN_MARKDOWN.to_string()
}

/// 判断工具调用是否写入了 `<workspace>/.zhuye/plan/` 下，若是则返回 canonical 绝对路径。
pub fn resolve_plan_draft_path(
    tool_name: &str,
    args: &serde_json::Value,
    workspace: &Path,
) -> Option<PathBuf> {
    let plan_dir = workspace.join(DEFAULT_PLAN_DIR);
    let plan_dir_canon = plan_dir.canonicalize().ok()?;

    let raw = args.get("path").and_then(|v| v.as_str())?.trim();
    if raw.is_empty() {
        return None;
    }

    let candidate = match tool_name {
        "PlanWrite" => plan_dir.join(raw),
        "write" | "edit" => {
            let p = Path::new(raw);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                workspace.join(p)
            }
        }
        _ => return None,
    };

    let canon = candidate.canonicalize().ok()?;
    canon.starts_with(&plan_dir_canon).then_some(canon)
}

/// 若工具调用成功落盘 plan 草稿，读出正文并发送不阻塞的 `PlanDraftUpdated` 预览事件，返回规范化路径。
pub async fn maybe_emit_plan_draft_updated_path(
    tool_name: &str,
    args: &serde_json::Value,
    workspace: &Path,
    event_tx: &mpsc::Sender<Event>,
    sub_id: &str,
) -> Option<PathBuf> {
    let path = resolve_plan_draft_path(tool_name, args, workspace)?;
    let markdown = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "plan_draft_updated: failed to read plan file after tool write"
            );
            return None;
        }
    };
    let trimmed = markdown.trim();
    if trimmed.is_empty() {
        return None;
    }

    let draft_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("draft")
        .to_string();

    tracing::info!(
        draft_id = %draft_id,
        path = %path.display(),
        len = trimmed.len(),
        "emitting PlanDraftUpdated for in-flight plan preview"
    );

    let _ = event_tx
        .send(Event::new(
            sub_id,
            EventMsg::PlanDraftUpdated(PlanDraftUpdatedEvent {
                draft_id,
                markdown: trimmed.to_string(),
                path: Some(path.clone()),
            }),
        ))
        .await;
    Some(path)
}

/// 若工具调用成功落盘 plan 草稿，读出正文并发送不阻塞的 `PlanDraftUpdated` 预览事件。
pub async fn maybe_emit_plan_draft_updated(
    tool_name: &str,
    args: &serde_json::Value,
    workspace: &Path,
    event_tx: &mpsc::Sender<Event>,
    sub_id: &str,
) -> bool {
    maybe_emit_plan_draft_updated_path(tool_name, args, workspace, event_tx, sub_id)
        .await
        .is_some()
}

/// 从 Plan Markdown 中抽取清单/有序步骤标题，用于在 `PlanReady` / `TodoWrite` 期间发送 `PlanStep`。
fn extract_plan_steps(markdown: &str) -> Vec<(String, PlanStepStatus)> {
    let mut steps = Vec::new();
    let mut in_fence = false;
    for raw_line in markdown.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("* [ ] "))
        {
            let title = rest.trim();
            if !title.is_empty() {
                steps.push((title.to_string(), PlanStepStatus::Pending));
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("- [x] ")
            .or_else(|| line.strip_prefix("- [X] "))
            .or_else(|| line.strip_prefix("* [x] "))
        {
            let title = rest.trim();
            if !title.is_empty() {
                steps.push((title.to_string(), PlanStepStatus::Done));
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("- [~] ")
            .or_else(|| line.strip_prefix("* [~] "))
        {
            let title = rest.trim();
            if !title.is_empty() {
                steps.push((title.to_string(), PlanStepStatus::InProgress));
            }
            continue;
        }
        if let Some(dot_pos) = line.find(". ")
            && dot_pos > 0
            && line[..dot_pos].chars().all(|c| c.is_ascii_digit())
        {
            let title = line[dot_pos + 2..].trim();
            if !title.is_empty() {
                steps.push((title.to_string(), PlanStepStatus::Pending));
            }
        }
    }
    steps
}

#[derive(Clone)]
struct ActivePlanSteps {
    plan_id: PlanId,
    steps: Vec<(String, PlanStepStatus)>,
}

struct PlanPluginRuntimeState {
    gate: Arc<PlanApprovalGate>,
    host: Option<Arc<dyn ExtensionHostBridge>>,
    fallback_permission_mode: Option<Arc<RwLock<PermissionMode>>>,
    fallback_workspace: PathBuf,
    prompt_library: Arc<RwLock<Arc<PromptLibrary>>>,
    turn_states: Mutex<HashMap<TurnId, PlanTurnState>>,
    active_plan: Arc<Mutex<Option<ActivePlanSteps>>>,
    last_draft_path: Arc<Mutex<Option<PathBuf>>>,
    question_waiters: Option<AskUserQuestionWaiters>,
    pending_registry: Option<PendingRegistry>,
}

impl PlanPluginRuntimeState {
    fn session_plan_dir(&self, workspace: &Path) -> PathBuf {
        match self.host.as_ref() {
            Some(host) => session_plan_dir(workspace, host.session_id()),
            None => workspace.join(DEFAULT_PLAN_DIR),
        }
    }

    fn read_last_draft(&self) -> Option<String> {
        let path = self.last_draft_path.lock().clone()?;
        let content = std::fs::read_to_string(&path).ok()?;
        let trimmed = content.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn cancel_pending_questions(&self, sub_id: &str) -> usize {
        let Some(waiters) = self.question_waiters.as_ref() else {
            return 0;
        };
        let drained: Vec<(String, _)> = waiters.lock().drain().collect();
        if drained.is_empty() {
            return 0;
        }
        let mut resolved_entries = Vec::new();
        if let Some(registry) = self.pending_registry.as_ref() {
            for (req_id, _) in &drained {
                if let Some(entry) = pending_resolve(registry, req_id) {
                    resolved_entries.push(entry);
                }
            }
        }
        let count = drained.len();
        drop(drained);
        if !resolved_entries.is_empty() && tokio::runtime::Handle::try_current().is_ok() {
            let host = self.host.clone();
            let sub_id = sub_id.to_string();
            tokio::spawn(async move {
                let Some(host) = host else {
                    return;
                };
                let recorder = host.recorder();
                for entry in resolved_entries {
                    host.emit_session_event_reliable(Event::new(
                        sub_id.clone(),
                        EventMsg::InteractionResolved(InteractionResolvedEvent {
                            request_id: entry.request_id.clone(),
                            kind: entry.kind,
                            outcome: InteractionOutcome::Expired,
                        }),
                    ))
                    .await;
                    if let Some(rec) = recorder.as_ref() {
                        let _ = rec
                            .mark_interaction_resolved(
                                &entry.request_id,
                                InteractionOutcome::Expired,
                            )
                            .await;
                        let _ = rec
                            .record(RolloutRecord::InteractionResolution {
                                request_id: entry.request_id,
                                outcome: InteractionOutcome::Expired,
                                at: chrono::Utc::now(),
                            })
                            .await;
                    }
                }
            });
        }
        tracing::info!(
            expired_questions = count,
            "plan exit cancelled stale ask_user_question waiters"
        );
        count
    }

    fn permission_mode(&self) -> PermissionMode {
        if let Some(host) = &self.host {
            return host.permission_mode();
        }
        if let Some(lock) = &self.fallback_permission_mode {
            return *lock.read();
        }
        PermissionMode::Auto
    }

    fn current_workspace(&self) -> PathBuf {
        self.host.as_ref().map_or_else(
            || self.fallback_workspace.clone(),
            |h| h.current_workspace(),
        )
    }

    fn recorder(&self) -> Option<Arc<dyn RolloutRecorder>> {
        self.host.as_ref().and_then(|h| h.recorder())
    }

    fn persist_rollout<F>(&self, build: F)
    where
        F: FnOnce() -> RolloutRecord,
    {
        if let Some(rec) = self.recorder() {
            let record = build();
            tokio::spawn(async move {
                if let Err(e) = rec.record(record).await {
                    tracing::warn!(error = %e, "plan-mode: failed to persist rollout record");
                }
            });
        }
    }

    fn resolved_prompt_set(&self, model_spec: &str) -> zhuye_prompt::PromptSet {
        self.prompt_library.read().resolve(model_spec)
    }

    async fn apply_approval_choice(
        &self,
        choice: PlanApprovalChoice,
        plan_id: PlanId,
        direction: PlanDirection,
        sub_id: &str,
    ) {
        match choice {
            PlanApprovalChoice::AutoMode | PlanApprovalChoice::ManualApprove => {
                if matches!(direction, PlanDirection::Exit) {
                    self.cancel_pending_questions(sub_id);
                }
                let target_mode = match direction {
                    PlanDirection::Exit => match choice {
                        // 「use auto mode」落到默认档:`AcceptEdits` 已弃用且语义并入 `Auto`。
                        PlanApprovalChoice::AutoMode => PermissionMode::Auto,
                        PlanApprovalChoice::ManualApprove => PermissionMode::Prompt,
                        PlanApprovalChoice::Revise => unreachable!(),
                    },
                    PlanDirection::Enter => PermissionMode::Plan,
                };
                let from = self.permission_mode();
                if from == target_mode {
                    if matches!(direction, PlanDirection::Exit)
                        && let Some(host) = &self.host
                    {
                        host.emit_session_event_reliable(Event::new(
                            sub_id,
                            EventMsg::PlanApproved(PlanApprovedEvent { plan_id }),
                        ))
                        .await;
                    }
                    return;
                }
                if let Some(host) = &self.host {
                    host.set_permission_mode(target_mode, Some(sub_id), true)
                        .await;
                    if matches!(direction, PlanDirection::Exit) {
                        host.emit_session_event_reliable(Event::new(
                            sub_id,
                            EventMsg::PlanApproved(PlanApprovedEvent { plan_id }),
                        ))
                        .await;
                    }
                } else if let Some(lock) = &self.fallback_permission_mode {
                    *lock.write() = target_mode;
                }
                tracing::info!(plan_id = %plan_id, ?from, ?target_mode, "plan mode transition committed");
            }
            PlanApprovalChoice::Revise => match direction {
                PlanDirection::Exit => {
                    tracing::info!(plan_id = %plan_id, "plan approval: user chose to revise");
                    let reject_reason = Some("user wants to revise the plan".to_string());
                    self.persist_rollout(|| RolloutRecord::PlanRejected {
                        plan_id,
                        reason: reject_reason.clone(),
                        at: chrono::Utc::now(),
                    });
                    if let Some(host) = &self.host {
                        host.emit_session_event_reliable(Event::new(
                            sub_id,
                            EventMsg::PlanRejected(PlanRejectedEvent {
                                plan_id,
                                reason: reject_reason,
                            }),
                        ))
                        .await;
                    }
                }
                PlanDirection::Enter => {
                    tracing::info!(plan_id = %plan_id, "plan enter: user declined");
                }
            },
        }
    }

    async fn emit_plan_rejected(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        reason: String,
    ) {
        let plan_id = PlanId::new();
        self.persist_rollout(|| RolloutRecord::PlanRejected {
            plan_id,
            reason: Some(reason.clone()),
            at: chrono::Utc::now(),
        });
        let _ = turn_tx
            .send(Event::new(
                sub_id,
                EventMsg::PlanRejected(PlanRejectedEvent {
                    plan_id,
                    reason: Some(reason),
                }),
            ))
            .await;
    }

    async fn dispatch_request_async(
        &self,
        turn_tx: mpsc::Sender<Event>,
        sub_id: String,
        task: String,
        meta_written: bool,
    ) {
        if self.permission_mode() == PermissionMode::Plan {
            tracing::info!(%task, "EnterPlanMode requested but already in Plan mode; skipping PlanRequest");
            return;
        }
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            task.clone(),
            serde_json::json!({ "task": task }),
        );
        if meta_written {
            self.persist_rollout(|| RolloutRecord::PlanRequest {
                plan_id,
                task: task.clone(),
                at: chrono::Utc::now(),
            });
        }
        if turn_tx
            .send(Event::new(
                sub_id.clone(),
                EventMsg::PlanRequest(PlanRequestEvent {
                    plan_id,
                    task: task.clone(),
                }),
            ))
            .await
            .is_err()
        {
            tracing::warn!(plan_id = %plan_id, "turn_tx dropped before PlanRequest delivered");
            let _ = self.gate.cancel(plan_id);
            return;
        }
        tracing::info!(plan_id = %plan_id, %task, "plan request emitted");
        let gate = Arc::clone(&self.gate);
        let host = self.host.clone();
        let fallback_mode = self.fallback_permission_mode.clone();
        tokio::spawn(async move {
            let Ok(choice) = rx.await else {
                let _ = gate.cancel(plan_id);
                return;
            };
            let temp = PlanPluginRuntimeState {
                gate,
                host,
                fallback_permission_mode: fallback_mode,
                fallback_workspace: PathBuf::new(),
                prompt_library: Arc::new(RwLock::new(Arc::new(PromptLibrary::embedded()))),
                turn_states: Mutex::new(HashMap::new()),
                active_plan: Arc::new(Mutex::new(None)),
                last_draft_path: Arc::new(Mutex::new(None)),
                question_waiters: None,
                pending_registry: None,
            };
            temp.apply_approval_choice(choice, plan_id, PlanDirection::Enter, &sub_id)
                .await;
        });
    }

    async fn dispatch_ready_async(
        &self,
        turn_tx: mpsc::Sender<Event>,
        sub_id: String,
        markdown: String,
        meta_written: bool,
    ) {
        self.cancel_pending_questions(&sub_id);
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            markdown.chars().take(120).collect::<String>(),
            serde_json::json!({ "markdown": markdown }),
        );
        let plan_path = match self.host.as_ref() {
            Some(host) => persist_plan_markdown_for_session(
                &self.current_workspace(),
                host.session_id(),
                plan_id,
                &markdown,
            ),
            None => persist_plan_markdown(&self.current_workspace(), plan_id, &markdown),
        };
        if meta_written {
            let ready_path = plan_path.clone();
            let ready_md = markdown.clone();
            self.persist_rollout(|| RolloutRecord::PlanReady {
                plan_id,
                markdown: ready_md,
                path: ready_path,
                at: chrono::Utc::now(),
            });
        }
        if turn_tx
            .send(Event::new(
                sub_id.clone(),
                EventMsg::PlanReady(PlanReadyEvent {
                    plan_id,
                    markdown: markdown.clone(),
                    path: plan_path.clone(),
                }),
            ))
            .await
            .is_err()
        {
            tracing::warn!(plan_id = %plan_id, "turn_tx dropped before PlanReady delivered");
            let _ = self.gate.cancel(plan_id);
            return;
        }
        self.emit_initial_plan_steps(&turn_tx, &sub_id, plan_id, &markdown)
            .await;
        tracing::info!(plan_id = %plan_id, markdown_chars = markdown.len(), "plan ready emitted");
        let gate = Arc::clone(&self.gate);
        let host = self.host.clone();
        let fallback_mode = self.fallback_permission_mode.clone();
        let active_plan = Arc::clone(&self.active_plan);
        let last_draft_path = Arc::clone(&self.last_draft_path);
        let question_waiters = self.question_waiters.clone();
        let pending_registry = self.pending_registry.clone();
        let approved_plan_path = plan_path;
        tokio::spawn(async move {
            let Ok(choice) = rx.await else {
                let _ = gate.cancel(plan_id);
                return;
            };
            let temp = PlanPluginRuntimeState {
                gate,
                host,
                fallback_permission_mode: fallback_mode,
                fallback_workspace: PathBuf::new(),
                prompt_library: Arc::new(RwLock::new(Arc::new(PromptLibrary::embedded()))),
                turn_states: Mutex::new(HashMap::new()),
                active_plan,
                last_draft_path,
                question_waiters,
                pending_registry,
            };
            temp.apply_approval_choice(choice, plan_id, PlanDirection::Exit, &sub_id)
                .await;
            // 无活跃回合的 Op::ExitPlanMode 批准后自动启动实施回合；Revise 不派发。
            if matches!(
                choice,
                PlanApprovalChoice::AutoMode | PlanApprovalChoice::ManualApprove
            ) && let Some(host) = &temp.host
                && host.active_turn_ids().is_empty()
            {
                dispatch_plan_execution_turn(host.as_ref(), plan_id, approved_plan_path.as_deref())
                    .await;
            }
        });
    }

    async fn await_blocking_decision(
        &self,
        rx: oneshot::Receiver<PlanApprovalChoice>,
        plan_id: PlanId,
        direction: PlanDirection,
        sub_id: &str,
        turn_cancel: &CancellationToken,
    ) -> Option<PlanApprovalChoice> {
        tokio::select! {
            c = rx => match c {
                Ok(choice) => {
                    self.apply_approval_choice(choice, plan_id, direction, sub_id).await;
                    Some(choice)
                }
                Err(_) => {
                    let _ = self.gate.cancel(plan_id);
                    None
                }
            },
            _ = turn_cancel.cancelled() => {
                let _ = self.gate.cancel(plan_id);
                tracing::info!(plan_id = %plan_id, "turn cancelled while awaiting plan approval");
                None
            }
        }
    }

    async fn dispatch_request_blocking(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        task: String,
        turn_cancel: &CancellationToken,
    ) -> Option<PlanApprovalChoice> {
        if self.permission_mode() == PermissionMode::Plan {
            return None;
        }
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            task.clone(),
            serde_json::json!({ "task": task }),
        );
        self.persist_rollout(|| RolloutRecord::PlanRequest {
            plan_id,
            task: task.clone(),
            at: chrono::Utc::now(),
        });
        if turn_tx
            .send(Event::new(
                sub_id,
                EventMsg::PlanRequest(PlanRequestEvent {
                    plan_id,
                    task: task.clone(),
                }),
            ))
            .await
            .is_err()
        {
            let _ = self.gate.cancel(plan_id);
            return None;
        }
        self.await_blocking_decision(rx, plan_id, PlanDirection::Enter, sub_id, turn_cancel)
            .await
    }

    async fn dispatch_ready_blocking(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        markdown: String,
        turn_cancel: &CancellationToken,
    ) -> Option<PlanApprovalChoice> {
        self.cancel_pending_questions(sub_id);
        let plan_id = PlanId::new();
        let rx = self.gate.register_with_summary(
            plan_id,
            markdown.chars().take(120).collect::<String>(),
            serde_json::json!({ "markdown": markdown }),
        );
        let plan_path = match self.host.as_ref() {
            Some(host) => persist_plan_markdown_for_session(
                &self.current_workspace(),
                host.session_id(),
                plan_id,
                &markdown,
            ),
            None => persist_plan_markdown(&self.current_workspace(), plan_id, &markdown),
        };
        let ready_path = plan_path.clone();
        let ready_md = markdown.clone();
        self.persist_rollout(|| RolloutRecord::PlanReady {
            plan_id,
            markdown: ready_md,
            path: ready_path,
            at: chrono::Utc::now(),
        });
        if turn_tx
            .send(Event::new(
                sub_id,
                EventMsg::PlanReady(PlanReadyEvent {
                    plan_id,
                    markdown: markdown.clone(),
                    path: plan_path,
                }),
            ))
            .await
            .is_err()
        {
            let _ = self.gate.cancel(plan_id);
            return None;
        }
        self.emit_initial_plan_steps(turn_tx, sub_id, plan_id, &markdown)
            .await;
        self.await_blocking_decision(rx, plan_id, PlanDirection::Exit, sub_id, turn_cancel)
            .await
    }

    async fn emit_initial_plan_steps(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        plan_id: PlanId,
        markdown: &str,
    ) {
        let steps = extract_plan_steps(markdown);
        if steps.is_empty() {
            *self.active_plan.lock() = None;
            return;
        }
        let total = steps.len();
        *self.active_plan.lock() = Some(ActivePlanSteps {
            plan_id,
            steps: steps.clone(),
        });
        for (index, (title, status)) in steps.into_iter().enumerate() {
            let _ = turn_tx
                .send(Event::new(
                    sub_id,
                    EventMsg::PlanStep(PlanStepEvent {
                        plan_id,
                        index,
                        total,
                        status,
                        title: Some(title),
                    }),
                ))
                .await;
        }
    }

    async fn sync_todo_write_to_plan_steps(
        &self,
        turn_tx: &mpsc::Sender<Event>,
        sub_id: &str,
        metadata: &serde_json::Value,
    ) {
        let Some(todos) = metadata.get("todos").and_then(|v| v.as_array()) else {
            return;
        };
        let events_to_send = {
            let mut guard = self.active_plan.lock();
            let Some(active) = guard.as_mut() else {
                return;
            };
            let mut parsed = Vec::new();
            for item in todos {
                let title = item
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("")
                    .to_string();
                if title.is_empty() {
                    continue;
                }
                let status = match item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pending")
                {
                    "completed" => PlanStepStatus::Done,
                    "in_progress" => PlanStepStatus::InProgress,
                    "skipped" => PlanStepStatus::Skipped,
                    _ => PlanStepStatus::Pending,
                };
                parsed.push((title, status));
            }
            if parsed.is_empty() {
                return;
            }
            let total = parsed.len();
            let mut out = Vec::new();
            for (index, (title, status)) in parsed.iter().enumerate() {
                let changed = active
                    .steps
                    .get(index)
                    .is_none_or(|(prev_t, prev_s)| prev_t != title || *prev_s != *status);
                if changed {
                    out.push(PlanStepEvent {
                        plan_id: active.plan_id,
                        index,
                        total,
                        status: *status,
                        title: Some(title.clone()),
                    });
                }
            }
            active.steps = parsed;
            out
        };
        for ev in events_to_send {
            let _ = turn_tx
                .send(Event::new(sub_id, EventMsg::PlanStep(ev)))
                .await;
        }
    }
}

/// 在无活跃回合的 `Op::ExitPlanMode` 获批后自动派发一条实施续跑回合。
async fn dispatch_plan_execution_turn(
    host: &dyn ExtensionHostBridge,
    plan_id: PlanId,
    plan_path: Option<&Path>,
) {
    let prompt = match plan_path {
        Some(path) => format!(
            "Plan approved (plan_id={plan_id}). The approved plan file is at `{}`. \
             Execute the plan now: carry out the planned steps in order and report the result.",
            path.display()
        ),
        None => format!(
            "Plan approved (plan_id={plan_id}). \
             Execute the approved plan now: carry out the planned steps in order and report the result."
        ),
    };
    if let Some(sub_tx) = host.submission_sender() {
        let ws = host.current_workspace();
        let sub = Submission {
            id: format!("plan-exec-{plan_id}"),
            op: Op::UserInput {
                items: vec![UserInputItem::Text {
                    text: prompt.clone(),
                }],
                thread_settings: ThreadSettingsOverrides::default(),
            },
            trace: None,
            source_command: Some("__plan_approved__".to_string()),
            workspace: (!ws.as_os_str().is_empty()).then(|| ws.to_string_lossy().into_owned()),
            client_user_message_id: None,
        };
        if sub_tx.send(sub).await.is_ok() {
            tracing::info!(plan_id = %plan_id, "dispatched implementation turn after plan approval");
            return;
        }
        tracing::warn!(plan_id = %plan_id, "submission channel closed; falling back to wake_turn");
    }
    host.push_steering_text(prompt, Some("plan_approved".to_string()));
    host.wake_turn("plan_approved");
    tracing::info!(plan_id = %plan_id, "woke implementation turn via steering fallback after plan approval");
}

fn rewrite_first_text_block(r: &mut ToolResult, text: &str) {
    if let Some(ContentBlock::Text { text: t }) = r
        .content
        .iter_mut()
        .find(|b| matches!(b, ContentBlock::Text { .. }))
    {
        *t = text.to_string();
    } else {
        r.content.push(ContentBlock::Text {
            text: text.to_string(),
        });
    }
}

fn summarize_tool_error(r: &ToolResult) -> String {
    r.content
        .iter()
        .find_map(|b| match b {
            ContentBlock::Text { text } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.chars().take(200).collect::<String>())
            }
            _ => None,
        })
        .unwrap_or_else(|| "(no detail)".to_string())
}

struct PlanToolSettlement {
    state: Arc<PlanPluginRuntimeState>,
}

#[async_trait]
impl PostToolSettlement for PlanToolSettlement {
    fn settlement_id(&self) -> &str {
        "plan-mode:settlement"
    }

    async fn settle_tool_result(
        &self,
        ctx: &PostToolSettlementContext<'_>,
        result: &mut ToolResult,
    ) {
        match ctx.tool_name {
            "EnterPlanMode" => {
                if self.state.permission_mode() == PermissionMode::Plan {
                    tracing::info!(
                        tool_call_id = %result.call_id,
                        "EnterPlanMode called but already in Plan mode; skipping PlanRequest dispatch"
                    );
                } else if result.is_error {
                    self.state
                        .emit_plan_rejected(
                            ctx.turn_tx,
                            ctx.sub_id,
                            format!(
                                "EnterPlanMode tool failed: {}",
                                summarize_tool_error(result)
                            ),
                        )
                        .await;
                } else {
                    let task = ctx
                        .args
                        .get("task")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if task.is_empty() {
                        self.state
                            .emit_plan_rejected(
                                ctx.turn_tx,
                                ctx.sub_id,
                                "EnterPlanMode tool returned empty 'task'".to_string(),
                            )
                            .await;
                    } else {
                        let _ = self
                            .state
                            .dispatch_request_blocking(
                                ctx.turn_tx,
                                ctx.sub_id,
                                task,
                                ctx.turn_cancel,
                            )
                            .await;
                    }
                }
            }
            "ExitPlanMode" => {
                if result.is_error {
                    self.state
                        .emit_plan_rejected(
                            ctx.turn_tx,
                            ctx.sub_id,
                            format!("ExitPlanMode tool failed: {}", summarize_tool_error(result)),
                        )
                        .await;
                } else {
                    let workspace = if ctx.workspace.as_os_str().is_empty() {
                        self.state.current_workspace()
                    } else {
                        ctx.workspace.to_path_buf()
                    };
                    let markdown = {
                        let explicit = ctx
                            .args
                            .get("markdown")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if let Some(md) = explicit {
                            md
                        } else if let Some(draft) = self.state.read_last_draft() {
                            draft
                        } else if let Some(host) = self.state.host.as_ref()
                            && let Some(md) = read_latest_plan_file_in(&session_plan_dir(
                                &workspace,
                                host.session_id(),
                            ))
                        {
                            md
                        } else {
                            resolve_plan_markdown_from_texts(ctx.args, ctx.assistant_text_blocks)
                        }
                    };
                    {
                        let mut map = self.state.turn_states.lock();
                        map.entry(ctx.turn_id).or_default().on_ready_dispatched();
                    }
                    if let Some(choice) = self
                        .state
                        .dispatch_ready_blocking(ctx.turn_tx, ctx.sub_id, markdown, ctx.turn_cancel)
                        .await
                    {
                        match choice {
                            PlanApprovalChoice::AutoMode | PlanApprovalChoice::ManualApprove => {
                                rewrite_first_text_block(
                                    result,
                                    "Plan approved. The user approved this \
                                     plan and the permission mode has been \
                                     switched accordingly. Execute the plan \
                                     now: perform the planned steps and \
                                     report the result.",
                                );
                                // 批准进入执行阶段时通知核心图重置本阶段迭代计数与调研期抓取历史，
                                // 避免规划步数挤占执行预算或把调研期网页提醒带入编码阶段。
                                if !result.metadata.is_object() {
                                    result.metadata = serde_json::json!({});
                                }
                                if let Some(obj) = result.metadata.as_object_mut() {
                                    obj.insert(
                                        "reset_phase_budget".to_string(),
                                        serde_json::Value::Bool(true),
                                    );
                                }
                            }
                            PlanApprovalChoice::Revise => {
                                {
                                    let mut map = self.state.turn_states.lock();
                                    map.entry(ctx.turn_id).or_default().on_revise_requested();
                                }
                                rewrite_first_text_block(
                                    result,
                                    "The user requested changes to the plan. \
                                     Stay in Plan mode: refine the plan \
                                     according to the user's feedback, update \
                                     it with PlanWrite, then call ExitPlanMode \
                                     again to request approval.",
                                );
                            }
                        }
                    }
                }
            }
            "TodoWrite" if !result.is_error => {
                self.state
                    .sync_todo_write_to_plan_steps(ctx.turn_tx, ctx.sub_id, &result.metadata)
                    .await;
            }
            _ => {}
        }

        if !result.is_error {
            let workspace = if ctx.workspace.as_os_str().is_empty() {
                self.state.current_workspace()
            } else {
                ctx.workspace.to_path_buf()
            };
            if let Some(path) = maybe_emit_plan_draft_updated_path(
                ctx.tool_name,
                ctx.args,
                &workspace,
                ctx.turn_tx,
                ctx.sub_id,
            )
            .await
            {
                *self.state.last_draft_path.lock() = Some(path);
                let mut map = self.state.turn_states.lock();
                map.entry(ctx.turn_id).or_default().on_draft_written();
            }
        }
    }
}

/// 根据持久化 `PendingInteraction.payload` 判定跨 `--resume` 复活的 Plan 审批方向。
///
/// 修复原因/依据(CI run 50721557838):`dispatch_ready_*` 写入 `{"markdown": ...}`、
/// `dispatch_request_*` 写入 `{"task": ...}`；旧代码误查不存在的 `"plan"` 键，
/// 会把 Exit 审批一律误判为 Enter 并把已切到 Auto 的会话拉回 Plan 模式。
fn resurrected_plan_direction(payload: &serde_json::Value) -> Option<PlanDirection> {
    if payload.get("markdown").is_some() {
        Some(PlanDirection::Exit)
    } else if payload.get("task").is_some() {
        Some(PlanDirection::Enter)
    } else {
        None
    }
}

struct PlanOpHandler {
    state: Arc<PlanPluginRuntimeState>,
}

#[async_trait]
impl PluginOpHandler for PlanOpHandler {
    fn handler_id(&self) -> &str {
        "plan-mode:op-handler"
    }

    fn op_kinds(&self) -> &[&'static str] {
        &["enter_plan_mode", "exit_plan_mode", "plan_approval"]
    }

    async fn handle_op(&self, op: &Op, ctx: &PluginOpContext) -> Result<(), String> {
        match op {
            Op::EnterPlanMode { task } => {
                self.state
                    .dispatch_request_async(
                        ctx.turn_tx.clone(),
                        ctx.sub_id.clone(),
                        task.clone(),
                        ctx.has_persisted_session,
                    )
                    .await;
                Ok(())
            }
            Op::ExitPlanMode => {
                let ws = ctx.host.current_workspace();
                let session_id = ctx.host.session_id();
                let markdown = self
                    .state
                    .read_last_draft()
                    .or_else(|| read_latest_plan_file_in(&session_plan_dir(&ws, session_id)))
                    .or_else(|| read_legacy_root_plan_file_if_uncontested(&ws, Some(session_id)))
                    .unwrap_or_else(|| FALLBACK_PLAN_MARKDOWN.to_string());
                self.state
                    .dispatch_ready_async(
                        ctx.turn_tx.clone(),
                        ctx.sub_id.clone(),
                        markdown,
                        ctx.has_persisted_session,
                    )
                    .await;
                Ok(())
            }
            Op::PlanApproval { id, choice } => {
                match id.parse::<PlanId>() {
                    Ok(plan_id) => {
                        let mut resolved = self.state.gate.complete(plan_id, *choice);
                        if !resolved {
                            resolved = ctx.host.resolve_side_channel_plan(id, *choice).await;
                        }
                        // 支持跨 `--resume` 复活的 Plan 审批：原进程 waiter 已销毁，若注册表/持久化仍存在则就地结算并切换模式。
                        // 修复原因/依据(CI run 50721557838):本进程已结算/取消的 `plan_id` 不得进入复活分支，
                        // 防止重复 `plan_approval` 在异步落盘滞后窗口内二次触发状态切换。
                        if !resolved
                            && !self.state.gate.is_resolved(plan_id)
                            && let Some(rec) = ctx.host.recorder()
                            && let Ok(pending) =
                                rec.load_pending_interactions(ctx.host.session_id()).await
                            && let Some(entry) = pending.into_iter().find(|p| p.request_id == *id)
                        {
                            let Some(direction) = resurrected_plan_direction(&entry.payload) else {
                                tracing::warn!(
                                    plan_id = %plan_id,
                                    payload = %entry.payload,
                                    "resurrected plan interaction missing markdown/task marker; ignoring"
                                );
                                return Err(format!(
                                    "持久化计划审批记录缺少方向标记（plan_id={plan_id}），无法继续处理"
                                ));
                            };
                            // 先在内存原子认领，避免并发重复回执同时穿过 await；此处下方已直接 await 落盘，不再重复 spawn。
                            if !self.state.gate.mark_resolved(plan_id) {
                                tracing::debug!(plan_id = %plan_id, "plan approval resurrection already claimed; dropping");
                                return Err(format!(
                                    "计划审批已被其他回执认领处理（plan_id={plan_id}）"
                                ));
                            }
                            let _ = rec
                                .mark_interaction_resolved(
                                    id,
                                    zhuye_protocol::InteractionOutcome::Answered,
                                )
                                .await;
                            let _ = rec
                                .record(zhuye_protocol::RolloutRecord::InteractionResolution {
                                    request_id: id.clone(),
                                    outcome: zhuye_protocol::InteractionOutcome::Answered,
                                    at: chrono::Utc::now(),
                                })
                                .await;
                            self.state
                                .apply_approval_choice(*choice, plan_id, direction, &ctx.sub_id)
                                .await;
                            let resolved_ev = Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::InteractionResolved(
                                    zhuye_protocol::InteractionResolvedEvent {
                                        request_id: id.clone(),
                                        kind: entry.kind,
                                        outcome: zhuye_protocol::InteractionOutcome::Answered,
                                    },
                                ),
                            );
                            ctx.host.emit_session_event_reliable(resolved_ev).await;
                            resolved = true;
                        }
                        if !resolved {
                            let reason = if self.state.gate.is_resolved(plan_id) {
                                format!(
                                    "该计划审批已结算或已取消（plan_id={plan_id}），请勿重复提交"
                                )
                            } else {
                                format!(
                                    "计划审批回执未命中任何活动 waiter 或持久化挂起记录（plan_id={plan_id}），可能已过期或会话未持久化"
                                )
                            };
                            tracing::warn!(plan_id = %plan_id, %reason, "plan approval reply unmatched");
                            return Err(reason);
                        }
                        Ok(())
                    }
                    Err(e) => {
                        tracing::warn!(plan_id = %id, error = %e, "malformed plan_id in Op::PlanApproval");
                        Err(format!("非法的 plan_id：{id}（{e}）"))
                    }
                }
            }
            _ => Ok(()),
        }
    }
}

struct PlanLifecycleHook {
    state: Arc<PlanPluginRuntimeState>,
}

#[async_trait]
impl Hook for PlanLifecycleHook {
    fn name(&self) -> &str {
        "plan-mode:lifecycle"
    }

    fn events(&self) -> &[HookEventKind] {
        &[
            HookEventKind::BeforeModelCall,
            HookEventKind::Stop,
            HookEventKind::TurnSettled,
            HookEventKind::SessionEnd,
        ]
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, HookError> {
        if let HookEvent::Stop { .. } = event {
            let Some(ctx) = context else {
                return Ok(HookDecision::Allow);
            };
            let attempt = {
                let mut map = self.state.turn_states.lock();
                map.entry(ctx.turn_id)
                    .or_default()
                    .try_veto_text_completion(ctx.permission_mode)
            };
            let Some(attempt) = attempt else {
                return Ok(HookDecision::Allow);
            };
            tracing::warn!(
                attempt,
                "plan stop guard: plan written but ExitPlanMode not called; vetoing text completion"
            );
            let model = self
                .state
                .host
                .as_ref()
                .map_or_default(|h| h.current_model());
            let set = self.state.resolved_prompt_set(&model);
            let nudge = set.get_or("runtime.nudge-plan-submit", DEFAULT_NUDGE_PLAN_SUBMIT);
            return Ok(HookDecision::Combined(vec![
                HookDecision::InjectMessage(SystemMessage::new(nudge)),
                HookDecision::Deny {
                    reason: "plan written without ExitPlanMode".to_string(),
                },
            ]));
        }
        self.handle(event).await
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
                if ctx.permission_mode != PermissionMode::Plan {
                    return Ok(HookDecision::Allow);
                }
                let mut decisions = vec![HookDecision::FilterTools {
                    hide: vec!["write".to_string(), "edit".to_string()],
                    preserve_on_wrapup: true,
                }];
                if *force_final_answer {
                    decisions.push(HookDecision::InjectMessage(SystemMessage::new(
                        WRAPUP_PLAN_REMINDER,
                    )));
                } else if *iteration > 0 && *max_iterations > 0 {
                    // 注意 `BeforeModelCall.iteration` 从 0 起算，首步 (`iteration == 0`) 不提前催促；
                    // `iteration > 0` 后检查剩余迭代数，及时把收口动作拉回 `PlanWrite` + `ExitPlanMode`。
                    let step = iteration.saturating_add(1);
                    let remaining = max_iterations.saturating_sub(step);
                    if remaining <= 2 {
                        let set = self.state.resolved_prompt_set(model_spec);
                        let template =
                            set.get_or("runtime.nudge-final-plan", DEFAULT_NUDGE_PLAN_SUBMIT);
                        let vars = serde_json::json!({
                            "iteration": step,
                            "max_iterations": max_iterations,
                        });
                        let text = zhuye_prompt::render(template, &vars)
                            .unwrap_or_else(|_| DEFAULT_NUDGE_FINAL_PLAN.to_string());
                        decisions.push(HookDecision::InjectMessage(SystemMessage::new(text)));
                    }
                }
                Ok(if decisions.len() == 1 {
                    decisions.into_iter().next().unwrap()
                } else {
                    HookDecision::Combined(decisions)
                })
            }
            HookEvent::TurnSettled { turn_id, .. } => {
                self.state.turn_states.lock().remove(turn_id);
                Ok(HookDecision::Allow)
            }
            HookEvent::SessionEnd { .. } => {
                self.state.turn_states.lock().clear();
                self.state.gate.cancel_all();
                Ok(HookDecision::Allow)
            }
            _ => Ok(HookDecision::Allow),
        }
    }
}

struct PlanPromptContributor {
    state: Arc<PlanPluginRuntimeState>,
}

impl PromptSectionContributor for PlanPromptContributor {
    fn section_id(&self) -> &str {
        "plan-mode:instructions"
    }

    fn placement(&self) -> SectionPlacement {
        SectionPlacement::FrozenHeader
    }

    fn suppresses_default_final_ephemeral(&self, ctx: &PromptSectionContext<'_>) -> bool {
        ctx.permission_mode == PermissionMode::Plan
    }

    fn render_with_context(&self, ctx: &PromptSectionContext<'_>) -> Option<String> {
        let set = self.state.resolved_prompt_set(ctx.model_spec);
        let mut out = String::new();
        if let Some(guidance) = set
            .get("system.plan-mode")
            .filter(|v| !zhuye_prompt::is_section_off(v))
        {
            out.push_str(PLAN_MODE_HEADER);
            out.push('\n');
            out.push_str(guidance.trim_end());
            out.push('\n');
        }
        if ctx.permission_mode == PermissionMode::Plan {
            let active = set.get("runtime.active-mode");
            if !active.is_some_and(zhuye_prompt::is_section_off) {
                let text = active.unwrap_or(DEFAULT_ACTIVE_MODE_PLAN);
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.trim_end());
                out.push('\n');
            }
            let plan_dir = self.state.session_plan_dir(ctx.workspace);
            let write_hint = match self.state.host.as_ref() {
                Some(host) => format!(
                    "Pass `sessions/{}/<name>.md` as `path` to `PlanWrite`; it lands in this session-isolated directory automatically.\n",
                    host.session_id()
                ),
                None => "Pass a `.md` filename as `path` to `PlanWrite`; it lands in this directory automatically.\n".to_string(),
            };
            out.push_str(&format!(
                "\n## Plan Mode Active\n\
                 Your plan file directory: {}\n\
                 {write_hint}",
                plan_dir.display(),
            ));
            out.push_str(
                "\n## Important\n\
                 You are in Plan mode. Once you have researched enough, use the `PlanWrite` tool \
                 to write your complete plan as full Markdown to the plan file, then call `ExitPlanMode` \
                 to request user approval. Do NOT output a plain-text answer in place of a plan, and \
                 do NOT use the \"FINAL ANSWER:\" template — the plan file is the deliverable. Do not \
                 keep researching once you can articulate the plan.\n",
            );
            if matches!(ctx.previous_abort_reason, Some(AbortReason::UserInterrupt)) {
                out.push_str(
                    "\n## Previous Turn\n\
                     Your previous turn was interrupted by the user (Esc/Stop).\n\
                     In Plan mode, this usually means the user wants you to wrap up:\n\
                     call `ExitPlanMode` with your findings as a Markdown plan.\n",
                );
            }
        }
        (!out.trim().is_empty()).then_some(out)
    }

    fn render_section(&self, workspace: &Path, model_spec: &str) -> Option<String> {
        let ctx = PromptSectionContext::minimal(workspace, model_spec);
        self.render_with_context(&ctx)
    }
}

struct PlanModeChangeListener {
    gate: Arc<PlanApprovalGate>,
}

impl PermissionModeListener for PlanModeChangeListener {
    fn listener_id(&self) -> &str {
        "plan-mode:mode-listener"
    }

    fn on_permission_mode_changing(&self, from: PermissionMode, to: PermissionMode) {
        if from != to {
            self.gate.cancel_all();
        }
    }
}

/// 内嵌 `plan-mode` 运行时插件（默认启用）。
#[derive(Default)]
pub struct PlanModePlugin;

impl PlanModePlugin {
    /// 创建 `plan-mode` 插件实例。
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl RuntimePlugin for PlanModePlugin {
    fn name(&self) -> &str {
        "plan-mode"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let recorder = ctx.host_bridge.as_ref().and_then(|h| h.recorder());
        let (question_waiters, pending_registry, gate) = match &ctx.approval_context {
            Some(ac) => (
                Some(ac.question_waiters.clone()),
                Some(ac.pending.clone()),
                Arc::new(
                    PlanApprovalGate::new()
                        .with_pending_registry(ac.pending.clone())
                        .with_recorder(recorder),
                ),
            ),
            None => (
                None,
                None,
                Arc::new(PlanApprovalGate::new().with_recorder(recorder)),
            ),
        };
        let prompt_lib = if ctx.extra_prompt_dirs.is_empty() {
            zhuye_prompt::library()
        } else {
            let dir_refs: Vec<&Path> = ctx.extra_prompt_dirs.iter().map(PathBuf::as_path).collect();
            Arc::new(PromptLibrary::scan_dirs(&dir_refs))
        };
        let state = Arc::new(PlanPluginRuntimeState {
            gate: Arc::clone(&gate),
            host: ctx.host_bridge,
            fallback_permission_mode: ctx.permission_mode,
            fallback_workspace: ctx.workspace,
            prompt_library: Arc::new(RwLock::new(prompt_lib)),
            turn_states: Mutex::new(HashMap::new()),
            active_plan: Arc::new(Mutex::new(None)),
            last_draft_path: Arc::new(Mutex::new(None)),
            question_waiters,
            pending_registry,
        });

        Ok(PluginContributions {
            hooks: vec![
                Arc::new(PlanModeGate::default_mode()),
                Arc::new(PlanLifecycleHook {
                    state: Arc::clone(&state),
                }),
            ],
            tools: vec![
                (PluginToolTrust::Builtin, Arc::new(EnterPlanModeTool)),
                (PluginToolTrust::Builtin, Arc::new(ExitPlanModeTool)),
                (PluginToolTrust::Builtin, Arc::new(PlanWriteTool)),
            ],
            prompt_sections: vec![Arc::new(PlanPromptContributor {
                state: Arc::clone(&state),
            })],
            post_tool_settlements: vec![Arc::new(PlanToolSettlement {
                state: Arc::clone(&state),
            })],
            op_handlers: vec![Arc::new(PlanOpHandler {
                state: Arc::clone(&state),
            })],
            mode_listeners: vec![Arc::new(PlanModeChangeListener { gate })],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_state_idle_and_non_plan_mode_never_veto() {
        let mut s = PlanTurnState::default();
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        s.on_draft_written();
        assert_eq!(s.phase(), PlanLifecycle::DraftWritten);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Auto), None);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Prompt), None);
        assert_eq!(s.stop_guard_attempts(), 0);
    }

    #[test]
    fn turn_state_vetoes_up_to_cap_then_rearms_after_revise() {
        let mut capped = PlanTurnState::default();
        capped.on_draft_written();
        assert_eq!(
            capped.try_veto_text_completion(PermissionMode::Plan),
            Some(1)
        );
        assert_eq!(
            capped.try_veto_text_completion(PermissionMode::Plan),
            Some(2)
        );
        assert_eq!(capped.try_veto_text_completion(PermissionMode::Plan), None);

        let mut s = PlanTurnState::default();
        s.on_draft_written();
        s.on_ready_dispatched();
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        s.on_revise_requested();
        assert_eq!(s.phase(), PlanLifecycle::ReviseRequested);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        s.on_draft_written();
        assert_eq!(s.phase(), PlanLifecycle::DraftWritten);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), Some(1));
    }

    #[test]
    fn resolve_plan_markdown_fallback_chain() {
        let args = serde_json::json!({ "markdown": "  # Final Plan  " });
        assert_eq!(
            resolve_plan_markdown_from_texts(&args, &["fallback".into()]),
            "# Final Plan"
        );
        let empty = serde_json::json!({});
        assert_eq!(
            resolve_plan_markdown_from_texts(&empty, &["  plan from msg  ".into()]),
            "plan from msg"
        );
        assert_eq!(
            resolve_plan_markdown_from_texts(&empty, &[]),
            FALLBACK_PLAN_MARKDOWN
        );
    }

    /// 回归:计划批准的「use auto mode」必须切到默认档 `Auto`,而不是已弃用的 `AcceptEdits`。
    ///
    /// 修复原因/依据:`AcceptEdits` 仅保留线/rollout 兼容,语义已并入 `Auto`
    /// (见 `PermissionMode::auto_approves_tool`);引擎自己切到弃用档,会让
    /// 客户端在计划批准后看到 `[accept_edits]`,被迫在写入入口做归一化。
    #[tokio::test]
    async fn 计划批准_use_auto_mode_切到默认档而非弃用档() {
        let mode = Arc::new(RwLock::new(PermissionMode::Plan));
        let state = PlanPluginRuntimeState {
            gate: Arc::new(PlanApprovalGate::new()),
            host: None,
            fallback_permission_mode: Some(Arc::clone(&mode)),
            fallback_workspace: PathBuf::from("."),
            prompt_library: Arc::new(RwLock::new(zhuye_prompt::library())),
            turn_states: Mutex::new(HashMap::new()),
            active_plan: Arc::new(Mutex::new(None)),
            last_draft_path: Arc::new(Mutex::new(None)),
            question_waiters: None,
            pending_registry: None,
        };
        state
            .apply_approval_choice(
                PlanApprovalChoice::AutoMode,
                PlanId::new(),
                PlanDirection::Exit,
                "sub-auto",
            )
            .await;
        assert_eq!(
            *mode.read(),
            PermissionMode::Auto,
            "「use auto mode」必须落到默认档 Auto"
        );

        // 「manually approve edits」的目标档不受影响。
        *mode.write() = PermissionMode::Plan;
        state
            .apply_approval_choice(
                PlanApprovalChoice::ManualApprove,
                PlanId::new(),
                PlanDirection::Exit,
                "sub-manual",
            )
            .await;
        assert_eq!(*mode.read(), PermissionMode::Prompt);
    }

    #[test]
    fn resurrected_plan_direction_maps_markdown_and_task_payloads() {
        assert_eq!(
            resurrected_plan_direction(&serde_json::json!({ "markdown": "# p" })),
            Some(PlanDirection::Exit)
        );
        assert_eq!(
            resurrected_plan_direction(&serde_json::json!({ "task": "design" })),
            Some(PlanDirection::Enter)
        );
        assert_eq!(resurrected_plan_direction(&serde_json::json!({})), None);
        assert_eq!(
            resurrected_plan_direction(&serde_json::json!({ "plan": "legacy" })),
            None
        );
    }

    struct MockPlanHost {
        sid: ThreadId,
        ws: PathBuf,
        mode: RwLock<PermissionMode>,
        sub_tx: mpsc::Sender<Submission>,
        events: Arc<Mutex<Vec<EventMsg>>>,
    }

    impl ExtensionHostBridge for MockPlanHost {
        fn session_id(&self) -> ThreadId {
            self.sid
        }
        fn current_workspace(&self) -> PathBuf {
            self.ws.clone()
        }
        fn current_model(&self) -> String {
            "mock/model".into()
        }
        fn main_model_spec(&self) -> String {
            "mock/model".into()
        }
        fn permission_mode(&self) -> PermissionMode {
            *self.mode.read()
        }
        fn set_permission_mode<'a>(
            &'a self,
            target: PermissionMode,
            _sub_id: Option<&'a str>,
            _persist_rollout: bool,
        ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
            *self.mode.write() = target;
            Box::pin(async {})
        }
        fn invalidate_prompt_cache(&self) {}
        fn recorder(&self) -> Option<Arc<dyn RolloutRecorder>> {
            None
        }
        fn has_persisted_session(&self) -> bool {
            false
        }
        fn emit_session_event(&self, event: Event) {
            self.events.lock().push(event.msg);
        }
        fn emit_session_event_reliable<'a>(
            &'a self,
            event: Event,
        ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
            self.events.lock().push(event.msg);
            Box::pin(async {})
        }
        fn emit_turn_and_session<'a>(
            &'a self,
            _turn_tx: &'a mpsc::Sender<Event>,
            event: Event,
        ) -> zhuye_tools::extension::BoxFuture<'a, ()> {
            self.events.lock().push(event.msg);
            Box::pin(async {})
        }
        fn prompt_dirs(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn cancel_token(&self) -> CancellationToken {
            CancellationToken::new()
        }
        fn push_steering_text(&self, _text: String, _source_command: Option<String>) {}
        fn wake_turn(&self, _source: &str) {}
        fn resolve_side_channel_plan<'a>(
            &'a self,
            _plan_id: &'a str,
            _choice: PlanApprovalChoice,
        ) -> zhuye_tools::extension::BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn telemetry_sink_any(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
            None
        }
        fn submission_sender(&self) -> Option<mpsc::Sender<Submission>> {
            Some(self.sub_tx.clone())
        }
    }

    #[tokio::test]
    async fn dispatch_ready_async_auto_starts_turn_on_approve_not_revise() {
        let dir = tempfile::tempdir().unwrap();
        let (sub_tx, mut sub_rx) = mpsc::channel(8);
        let events = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(MockPlanHost {
            sid: ThreadId::new(),
            ws: dir.path().to_path_buf(),
            mode: RwLock::new(PermissionMode::Plan),
            sub_tx,
            events: Arc::clone(&events),
        });
        let gate = Arc::new(PlanApprovalGate::new());
        let state = PlanPluginRuntimeState {
            gate: Arc::clone(&gate),
            host: Some(host),
            fallback_permission_mode: None,
            fallback_workspace: dir.path().to_path_buf(),
            prompt_library: Arc::new(RwLock::new(zhuye_prompt::library())),
            turn_states: Mutex::new(HashMap::new()),
            active_plan: Arc::new(Mutex::new(None)),
            last_draft_path: Arc::new(Mutex::new(None)),
            question_waiters: None,
            pending_registry: None,
        };

        // 批准后必须派发实施回合。
        let (tx, mut rx) = mpsc::channel(8);
        state
            .dispatch_ready_async(tx, "sub-1".into(), "# Ship it".into(), false)
            .await;
        let plan_id = loop {
            match rx.recv().await.unwrap().msg {
                EventMsg::PlanReady(ev) => break ev.plan_id,
                _ => continue,
            }
        };
        assert!(gate.complete(plan_id, PlanApprovalChoice::AutoMode));
        let sub = tokio::time::timeout(std::time::Duration::from_secs(2), sub_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sub.source_command.as_deref(), Some("__plan_approved__"));
        match sub.op {
            Op::UserInput { items, .. } => {
                let text = format!("{items:?}");
                assert!(text.contains(&plan_id.to_string()));
                assert!(text.contains(".md"));
            }
            other => panic!("expected UserInput, got {other:?}"),
        }

        // Revise 不得派发实施回合。
        let (tx2, mut rx2) = mpsc::channel(8);
        state
            .dispatch_ready_async(tx2, "sub-2".into(), "# Revise me".into(), false)
            .await;
        let plan_id2 = loop {
            match rx2.recv().await.unwrap().msg {
                EventMsg::PlanReady(ev) => break ev.plan_id,
                _ => continue,
            }
        };
        assert!(gate.complete(plan_id2, PlanApprovalChoice::Revise));
        let none = tokio::time::timeout(std::time::Duration::from_millis(120), sub_rx.recv()).await;
        assert!(none.is_err(), "Revise 不得自动启动实施回合");
    }

    #[test]
    fn legacy_root_plan_fallback_blocks_when_other_session_exists() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let root_plan = ws.join(DEFAULT_PLAN_DIR);
        std::fs::create_dir_all(&root_plan).unwrap();
        std::fs::write(root_plan.join("legacy.md"), "# legacy").unwrap();

        let s1 = ThreadId::new();
        let s2 = ThreadId::new();
        assert_eq!(
            read_legacy_root_plan_file_if_uncontested(ws, Some(s1)).as_deref(),
            Some("# legacy")
        );

        let other_dir = session_plan_dir(ws, s2);
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(other_dir.join("other.md"), "# other").unwrap();
        assert_eq!(
            read_legacy_root_plan_file_if_uncontested(ws, Some(s1)),
            None
        );
        assert_eq!(
            read_latest_plan_file_in(&session_plan_dir(ws, s2)).as_deref(),
            Some("# other")
        );
    }

    #[tokio::test]
    async fn plan_approval_unmatched_returns_error_and_cancels_stale_questions() {
        let dir = tempfile::tempdir().unwrap();
        let (sub_tx, _sub_rx) = mpsc::channel(4);
        let events = Arc::new(Mutex::new(Vec::new()));
        let host: Arc<dyn ExtensionHostBridge> = Arc::new(MockPlanHost {
            sid: ThreadId::new(),
            ws: dir.path().to_path_buf(),
            mode: RwLock::new(PermissionMode::Plan),
            sub_tx,
            events: Arc::clone(&events),
        });
        let q_waiters: AskUserQuestionWaiters = Arc::new(Mutex::new(HashMap::new()));
        let pending = zhuye_tools::approval::new_pending_registry();
        let (q_tx, _q_rx) = oneshot::channel();
        q_waiters.lock().insert("q-1".into(), q_tx);
        zhuye_tools::approval::pending_register(
            &pending,
            zhuye_protocol::PendingInteraction {
                request_id: "q-1".into(),
                kind: zhuye_protocol::InteractionKind::Question,
                summary: "scope?".into(),
                created_at_ms: 1,
                expires_at_ms: None,
                payload: serde_json::Value::Null,
            },
        );
        let state = Arc::new(PlanPluginRuntimeState {
            gate: Arc::new(PlanApprovalGate::new()),
            host: Some(Arc::clone(&host)),
            fallback_permission_mode: None,
            fallback_workspace: dir.path().to_path_buf(),
            prompt_library: Arc::new(RwLock::new(zhuye_prompt::library())),
            turn_states: Mutex::new(HashMap::new()),
            active_plan: Arc::new(Mutex::new(None)),
            last_draft_path: Arc::new(Mutex::new(None)),
            question_waiters: Some(Arc::clone(&q_waiters)),
            pending_registry: Some(Arc::clone(&pending)),
        });

        assert_eq!(state.cancel_pending_questions("sub-q"), 1);
        assert!(q_waiters.lock().is_empty());
        assert!(zhuye_tools::approval::pending_snapshot(&pending).is_empty());

        let (turn_tx, _turn_rx) = mpsc::channel(4);
        let op_handler = PlanOpHandler { state };
        let ctx = PluginOpContext {
            sub_id: "sub-err".into(),
            source_command: None,
            has_persisted_session: false,
            turn_tx,
            host,
        };
        let err = op_handler
            .handle_op(
                &Op::PlanApproval {
                    id: PlanId::new().to_string(),
                    choice: PlanApprovalChoice::AutoMode,
                },
                &ctx,
            )
            .await
            .expect_err("未命中任何 waiter/持久化记录的审批回执必须显式报错");
        assert!(err.contains("未命中"));
    }
}
