//! Plan 模式单回合状态机。
//!
//! 取代先前分散在 `AgentState` 上靠注释维系契约的三个裸字段
//! （`plan_draft_written` / `plan_ready_dispatched` / `plan_stop_guard_attempts`），
//! 把生产者（`tool_exec`）与消费者（`check_stop`）的不变量收口为显式状态转移。

use zhuye_protocol::PermissionMode;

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
    /// 用户在 `ExitPlanMode` 审批中选择 `Revise`（要求修改）：退回待修订态。
    /// 若模型尚未写出新草稿便以文本追问用户，允许正常结束回合；
    /// 一旦此后再次调用 [`PlanTurnState::on_draft_written`] 写出新草稿，收尾守卫将重新武装，
    /// 防止模型写完修订版却漏调 `ExitPlanMode` 造成死锁。
    ReviseRequested,
}

/// 封装 Plan 模式在一回合内的收尾防死锁守卫状态。
///
/// 实测背景（session 889c3bd0）：模型在 Plan 模式下写完 plan 文件后常直接以
/// 「计划已写入…」纯文本收尾而不调 `ExitPlanMode`，导致前端审批流死锁。
/// 同时修复了此前用户选 `Revise` 后因 `plan_ready_dispatched` 仍为 `true`、
/// 再次写草稿时守卫永久失灵的漏洞：调用 [`Self::on_revise_requested`] 进入
/// [`PlanLifecycle::ReviseRequested`]，允许先纯文本回复确认或追问；若模型
/// 此后再次 [`Self::on_draft_written`] 更新草稿则重新武装守卫（回转至 `DraftWritten`），
/// 且整回合仍受 [`Self::MAX_STOP_GUARD_ATTEMPTS`] 次数上限保护不会死循环。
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

    /// 生产者：`tool_exec` 检测到 Plan 草稿成功写入 `.zhuye/plan/` 后调用。
    ///
    /// 若本批同回合已走过 `ExitPlanMode` 批准（`AwaitingOrDispatched`），保持已派发态；
    /// 从 `Idle` 或 `ReviseRequested` 推进到 `DraftWritten`。
    pub fn on_draft_written(&mut self) {
        if !matches!(self.phase, PlanLifecycle::AwaitingOrDispatched) {
            self.phase = PlanLifecycle::DraftWritten;
        }
    }

    /// 生产者：`tool_exec` 在 `ExitPlanMode` 分支开始派发 `PlanReady` 前调用。
    pub fn on_ready_dispatched(&mut self) {
        self.phase = PlanLifecycle::AwaitingOrDispatched;
    }

    /// 生产者：用户在 `ExitPlanMode` 审批中选择 `Revise` 时调用，解除 `AwaitingOrDispatched` 锁定，
    /// 使下一次 `on_draft_written` 能够重新武装收尾守卫。
    pub fn on_revise_requested(&mut self) {
        self.phase = PlanLifecycle::ReviseRequested;
    }

    /// 消费者：`check_stop` 询问是否应否决本次纯文本收尾并逼模型调用 `ExitPlanMode`。
    ///
    /// 仅当当前权限模式为 [`PermissionMode::Plan`]、本阶段已写出草稿（[`PlanLifecycle::DraftWritten`]）
    /// 且未超出 [`Self::MAX_STOP_GUARD_ATTEMPTS`] 时返回 `Some(第几次尝试)` 并累加计数。
    /// 若仅处于 [`PlanLifecycle::ReviseRequested`]（尚未写出新草稿），放行文本收尾以便模型向用户索取反馈。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_non_plan_mode_never_veto() {
        let mut s = PlanTurnState::default();
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        s.on_draft_written();
        assert_eq!(s.phase(), PlanLifecycle::DraftWritten);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Auto), None);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Prompt), None);
        assert_eq!(s.stop_guard_attempts(), 0);
    }

    #[test]
    fn draft_written_vetoes_up_to_cap_then_allows() {
        let mut s = PlanTurnState::default();
        s.on_draft_written();
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), Some(1));
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), Some(2));
        // 达到上限后放行，避免死循环。
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);
        assert_eq!(
            s.stop_guard_attempts(),
            PlanTurnState::MAX_STOP_GUARD_ATTEMPTS
        );
    }

    #[test]
    fn ready_dispatched_disarms_until_revise_requested() {
        let mut s = PlanTurnState::default();
        s.on_draft_written();
        s.on_ready_dispatched();
        assert_eq!(s.phase(), PlanLifecycle::AwaitingOrDispatched);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        // 用户选 Revise 后：尚未重写草稿前允许纯文本向用户追问；
        // 一旦再次写出新草稿（on_draft_written），收尾守卫立即重新武装。
        s.on_revise_requested();
        assert_eq!(s.phase(), PlanLifecycle::ReviseRequested);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);

        s.on_draft_written();
        assert_eq!(s.phase(), PlanLifecycle::DraftWritten);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), Some(1));
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), Some(2));
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);
    }

    #[test]
    fn draft_written_after_ready_dispatched_preserves_dispatched_phase() {
        let mut s = PlanTurnState::default();
        s.on_ready_dispatched();
        s.on_draft_written();
        assert_eq!(s.phase(), PlanLifecycle::AwaitingOrDispatched);
        assert_eq!(s.try_veto_text_completion(PermissionMode::Plan), None);
    }
}
