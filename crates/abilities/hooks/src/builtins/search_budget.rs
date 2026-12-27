//! `search_budget` —— PreToolUse hook,限制每 turn 内搜索类工具的调用
//! 次数(默认 20)。
//!
//! 参见 `docs/specs/tools-and-hooks.md §5.1`。

use std::collections::HashSet;
use std::sync::Mutex;

use async_trait::async_trait;
use zhuye_protocol::TurnId;

use crate::decision::HookDecision;
use crate::event::{HookEvent, HookEventKind};
use crate::hook::Hook;

/// PreToolUse 钩子,在 `search_tools` 中的任一工具累计调用达 `max_calls` 次后拒绝执行。
///
/// 按 `ctx.turn_id` 计费:进入新 turn 时自动清零计数器。
pub struct SearchBudgetHook {
    max_calls: u32,
    state: Mutex<(Option<TurnId>, u32)>,
    search_tools: HashSet<String>,
}

impl SearchBudgetHook {
    /// Default: 20 calls, {grep, glob, read}.
    #[allow(clippy::should_implement_trait)] // pre-M5: kept for back-compat
    pub fn default() -> Self {
        Self::new(
            20,
            ["grep", "glob", "read"]
                .into_iter()
                .map(String::from)
                .collect(),
        )
    }

    pub fn new(max_calls: u32, search_tools: HashSet<String>) -> Self {
        Self {
            max_calls,
            state: Mutex::new((None, 0)),
            search_tools,
        }
    }

    /// 重置计数器(测试辅助 / turn 结束钩子用)。
    pub fn reset(&self) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = (None, 0);
    }

    /// Current count (test helper).
    pub fn count(&self) -> u32 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

#[async_trait]
impl Hook for SearchBudgetHook {
    fn name(&self) -> &str {
        "search_budget"
    }

    fn description(&self) -> &str {
        "PreToolUse 钩子：限制单回合检索类工具累计调用次数"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::PreToolUse]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, crate::hook::HookError> {
        if let HookEvent::PreToolUse { tool, ctx, .. } = event
            && self.search_tools.contains(tool)
        {
            // 修复原因/依据:搜索预算是每 turn 上限,但此前单个原子计数器跨 turn
            // 累计且从未按 turn_id 重置,导致第 1 个 turn 耗尽额度后第 2 个 turn 被误拒。
            let n = {
                // 修复原因/依据：防锁毒化导致 PreToolUse 钩子级联 panic。
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if g.0 != Some(ctx.turn_id) {
                    g.0 = Some(ctx.turn_id);
                    g.1 = 0;
                }
                let prev = g.1;
                g.1 = g.1.saturating_add(1);
                prev
            };
            if n >= self.max_calls {
                return Ok(HookDecision::Deny {
                    reason: format!(
                        "Search budget exceeded ({}/{}). Stop searching and use existing information.",
                        n + 1,
                        self.max_calls
                    ),
                });
            }
        }
        Ok(HookDecision::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{HookContext, StopReason};
    use std::path::PathBuf;
    use zhuye_protocol::{PermissionMode, ThreadId, TurnId};

    fn pre_event_for(tool: &str, turn_id: TurnId) -> HookEvent {
        HookEvent::PreToolUse {
            tool: tool.into(),
            args: serde_json::json!({}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id,
                workspace: PathBuf::from("/"),
                permission_mode: PermissionMode::Auto,
                approval_policy: None,
            },
        }
    }

    fn pre_event(tool: &str) -> HookEvent {
        static TURN: std::sync::OnceLock<TurnId> = std::sync::OnceLock::new();
        pre_event_for(tool, *TURN.get_or_init(TurnId::new))
    }

    #[tokio::test]
    async fn resets_budget_on_new_turn() {
        let h = SearchBudgetHook::new(1, ["grep".into()].into_iter().collect());
        let t1 = TurnId::new();
        let t2 = TurnId::new();
        assert_eq!(
            h.handle(&pre_event_for("grep", t1)).await.unwrap(),
            HookDecision::Allow
        );
        assert!(matches!(
            h.handle(&pre_event_for("grep", t1)).await.unwrap(),
            HookDecision::Deny { .. }
        ));
        assert_eq!(
            h.handle(&pre_event_for("grep", t2)).await.unwrap(),
            HookDecision::Allow
        );
    }

    #[tokio::test]
    async fn allows_below_budget() {
        let h = SearchBudgetHook::new(3, ["grep".into()].into_iter().collect());
        assert_eq!(
            h.handle(&pre_event("grep")).await.unwrap(),
            HookDecision::Allow
        );
        assert_eq!(
            h.handle(&pre_event("grep")).await.unwrap(),
            HookDecision::Allow
        );
    }

    #[tokio::test]
    async fn denies_at_budget() {
        let h = SearchBudgetHook::new(2, ["grep".into()].into_iter().collect());
        let _ = h.handle(&pre_event("grep")).await.unwrap();
        let _ = h.handle(&pre_event("grep")).await.unwrap();
        let d = h.handle(&pre_event("grep")).await.unwrap();
        match d {
            HookDecision::Deny { reason } => assert!(reason.contains("budget")),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ignores_non_search_tools() {
        let h = SearchBudgetHook::new(1, ["grep".into()].into_iter().collect());
        for _ in 0..5 {
            assert_eq!(
                h.handle(&pre_event("bash")).await.unwrap(),
                HookDecision::Allow
            );
        }
        assert_eq!(h.count(), 0);
    }

    #[tokio::test]
    async fn ignores_non_pre_tool_use_events() {
        let h = SearchBudgetHook::new(1, ["grep".into()].into_iter().collect());
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }
}
