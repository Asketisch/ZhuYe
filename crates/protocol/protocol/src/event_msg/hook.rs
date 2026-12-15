//! Hook 单次执行生命周期事件载荷。

use serde::{Deserialize, Serialize};

/// 钩子开始执行通知（实时发送给会话事件流）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookStartedEvent {
    /// 单次钩子调用唯一标识，用于与 [`HookFinishedEvent`] 配对。
    pub call_id: String,
    /// 触发执行的钩子名称。
    pub hook_name: String,
    /// 触发钩子的事件点名称（如 `"PreToolUse"`、`Stop`）。
    pub event_kind: String,
    /// 开始时刻（Unix 毫秒时间戳）。
    pub at_ms: u64,
}

/// 钩子执行结束通知。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookFinishedEvent {
    /// 与对应 [`HookStartedEvent`] 配对的调用标识。
    pub call_id: String,
    /// 钩子名称。
    pub hook_name: String,
    /// 触发钩子的事件点名称。
    pub event_kind: String,
    /// 钩子执行耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 裁决摘要（`"allow"` / `"deny"` / `"ask"` / `"modify_args"` / `"inject"` / `"error"` 等）。
    pub outcome: String,
    /// 拒绝、询问或失败时的原因说明；无附加说明时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_msg::EventMsg;

    #[test]
    fn hook_lifecycle_events_roundtrip() {
        let start = EventMsg::HookStarted(HookStartedEvent {
            call_id: "hook-1".into(),
            hook_name: "guard".into(),
            event_kind: "PreToolUse".into(),
            at_ms: 1_700_000_000_000,
        });
        let j1 = serde_json::to_string(&start).unwrap();
        assert!(j1.contains(r#""type":"hook_started""#), "got: {j1}");
        assert!(matches!(
            serde_json::from_str::<EventMsg>(&j1).unwrap(),
            EventMsg::HookStarted(ref e) if e.call_id == "hook-1"
        ));

        let finish = EventMsg::HookFinished(HookFinishedEvent {
            call_id: "hook-1".into(),
            hook_name: "guard".into(),
            event_kind: "PreToolUse".into(),
            elapsed_ms: 7,
            outcome: "deny".into(),
            reason: Some("blocked".into()),
        });
        let j2 = serde_json::to_string(&finish).unwrap();
        assert!(j2.contains(r#""type":"hook_finished""#), "got: {j2}");
        assert!(matches!(
            serde_json::from_str::<EventMsg>(&j2).unwrap(),
            EventMsg::HookFinished(ref e) if e.elapsed_ms == 7 && e.reason.as_deref() == Some("blocked")
        ));
    }
}
