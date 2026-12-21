//! `RemoteHook` —— SDK 客户端经 `zhuye serve` 注册的远程生命周期钩子。
//!
//! 当客户端发送 `Op::RegisterHooks` 后，宿主持有 [`RemoteHook`] 适配器：
//! 触发匹配钩子事件时，经 [`RemoteHookBridge`] 发出 `EventMsg::HookInvocationRequest`，
//! 并等待客户端回执 `Op::HookInvocationResponse`；超时、取消或非对象决策一律 fail-closed Deny。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use zhuye_protocol::{EVENT_ID_NONE, Event, EventMsg, HookInvocationRequestEvent};

use crate::decision::{DecisionParseOptions, HookDecision, parse_decision_json_value};
use crate::event::{HookContext, HookEvent, HookEventKind};
use crate::hook::{Hook, HookError};
use crate::shell::wildcard_match;

/// 远程钩子单次等待客户端裁决的默认上限。
pub const DEFAULT_REMOTE_HOOK_TIMEOUT: Duration = Duration::from_secs(30);

static NEXT_INVOCATION_SEQ: AtomicU64 = AtomicU64::new(1);

type HookWaiters = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

struct HookWaiterGuard {
    waiters: HookWaiters,
    invocation_id: String,
}

impl Drop for HookWaiterGuard {
    fn drop(&mut self) {
        self.waiters.lock().remove(&self.invocation_id);
    }
}

/// 远程钩子事件桥：串联宿主与 `zhuye serve` 客户端。
pub struct RemoteHookBridge {
    event_tx: mpsc::Sender<Event>,
    waiters: HookWaiters,
}

impl RemoteHookBridge {
    /// 构造桥并返回 `(Arc<RemoteHookBridge>, 事件接收端)`。
    pub fn new(channel_capacity: usize) -> (Arc<Self>, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(channel_capacity);
        (
            Arc::new(Self {
                event_tx: tx,
                waiters: Arc::new(Mutex::new(HashMap::new())),
            }),
            rx,
        )
    }

    /// 发起一次远程钩子调用并等待客户端回执（任何超时 / 通道关闭 / 非法裁决一律 fail-closed）。
    pub async fn invoke(
        &self,
        hook_name: &str,
        event: &HookEvent,
        timeout: Duration,
    ) -> HookDecision {
        self.invoke_with_context(hook_name, event, None, timeout)
            .await
    }

    /// 携带可选 [`HookContext`] 发起远程钩子调用（在缺乏顶层 `workspace` 的事件上补齐当前会话工作区）。
    pub async fn invoke_with_context(
        &self,
        hook_name: &str,
        event: &HookEvent,
        context: Option<&HookContext>,
        timeout: Duration,
    ) -> HookDecision {
        let seq = NEXT_INVOCATION_SEQ.fetch_add(1, Ordering::Relaxed);
        let invocation_id = format!("rhook-{seq}");
        let (tx, rx) = oneshot::channel::<Value>();
        self.waiters.lock().insert(invocation_id.clone(), tx);
        let _guard = HookWaiterGuard {
            waiters: Arc::clone(&self.waiters),
            invocation_id: invocation_id.clone(),
        };

        let mut payload = serde_json::to_value(event).unwrap_or(Value::Null);
        if let Some(ctx) = context
            && let Some(obj) = payload.as_object_mut()
        {
            // 修复原因/依据:此前 `RemoteHook` 未覆盖 `handle_with_context`，
            // Stop / PostToolUse 等事件到达 SDK 客户端时缺失 `workspace` 字段。
            obj.entry("workspace".to_string())
                .or_insert_with(|| serde_json::json!(ctx.workspace));
        }
        let ev = Event::new(
            EVENT_ID_NONE,
            EventMsg::HookInvocationRequest(HookInvocationRequestEvent {
                invocation_id,
                hook_name: hook_name.to_string(),
                event_kind: event.kind().as_str().to_string(),
                payload,
            }),
        );

        let send_fut = self.event_tx.send(ev);
        let send_ok = if timeout.is_zero() {
            send_fut.await.is_ok()
        } else {
            matches!(tokio::time::timeout(timeout, send_fut).await, Ok(Ok(())))
        };
        if !send_ok {
            return HookDecision::Deny {
                reason: format!(
                    "remote hook '{hook_name}': 事件通道已关闭或发送超时（fail-closed）"
                ),
            };
        }

        let resp_val = if timeout.is_zero() {
            rx.await.ok()
        } else {
            tokio::time::timeout(timeout, rx)
                .await
                .ok()
                .and_then(Result::ok)
        };
        let Some(decision_json) = resp_val else {
            return HookDecision::Deny {
                reason: format!(
                    "remote hook '{hook_name}': 客户端裁决超时或失联（>{}ms，fail-closed）",
                    timeout.as_millis()
                ),
            };
        };

        if !decision_json.is_object() {
            return HookDecision::Deny {
                reason: format!(
                    "remote hook '{hook_name}': 客户端裁决必须为 JSON 对象（fail-closed）"
                ),
            };
        }

        parse_decision_json_value(
            &decision_json,
            DecisionParseOptions {
                hook_name,
                source_label: "remote hook",
                strict_modify_args: true,
                raw_fallback: None,
            },
        )
    }

    /// 投递客户端回执（serve 收到 `Op::HookInvocationResponse` 时调用）。
    pub fn complete(&self, invocation_id: &str, decision: Value) -> bool {
        match self.waiters.lock().remove(invocation_id) {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}

/// 远程钩子适配器：实现 [`Hook`] 并委托 [`RemoteHookBridge`]。
pub struct RemoteHook {
    name: String,
    events: Vec<HookEventKind>,
    matcher: Option<String>,
    bridge: Arc<RemoteHookBridge>,
    timeout: Duration,
}

impl RemoteHook {
    /// 构造远程钩子实例。
    pub fn new(
        name: impl Into<String>,
        events: Vec<HookEventKind>,
        matcher: Option<String>,
        bridge: Arc<RemoteHookBridge>,
        timeout: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            events,
            matcher,
            bridge,
            timeout,
        }
    }
}

#[async_trait]
impl Hook for RemoteHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn events(&self) -> &[HookEventKind] {
        &self.events
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        self.handle_with_context(event, None).await
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, HookError> {
        if let Some(pat) = &self.matcher {
            let tool_name = match event {
                HookEvent::PreToolUse { tool, .. }
                | HookEvent::PostToolUse { tool, .. }
                | HookEvent::PostToolUseFailure { tool, .. } => Some(tool.as_str()),
                _ => None,
            };
            if let Some(name) = tool_name
                && !wildcard_match(pat, name)
            {
                return Ok(HookDecision::Allow);
            }
        }
        Ok(self
            .bridge
            .invoke_with_context(&self.name, event, context, self.timeout)
            .await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{HookContext, StopReason};
    use std::path::PathBuf;
    use zhuye_protocol::{PermissionMode, ThreadId, TurnId};

    #[tokio::test]
    async fn remote_hook_roundtrip_and_timeout_fail_closed() {
        let (bridge, mut rx) = RemoteHookBridge::new(8);
        let hook = RemoteHook::new(
            "sdk.guard",
            vec![HookEventKind::PreToolUse],
            Some("bash".into()),
            bridge.clone(),
            Duration::from_secs(2),
        );
        let ev = HookEvent::PreToolUse {
            tool: "bash".into(),
            args: serde_json::json!({"cmd": "ls"}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id: TurnId::new(),
                workspace: PathBuf::from("/tmp"),
                permission_mode: PermissionMode::Auto,
                approval_policy: None,
            },
        };
        let b2 = bridge.clone();
        let responder = tokio::spawn(async move {
            let msg = rx.recv().await.unwrap();
            if let EventMsg::HookInvocationRequest(req) = msg.msg {
                assert_eq!(req.hook_name, "sdk.guard");
                assert_eq!(req.event_kind, "PreToolUse");
                assert!(b2.complete(&req.invocation_id, serde_json::json!({"decision":"allow"})));
            } else {
                panic!("expected HookInvocationRequest");
            }
        });
        let dec = hook.handle(&ev).await.unwrap();
        responder.await.unwrap();
        assert_eq!(dec, HookDecision::Allow);

        // 非匹配 matcher 工具名不触发远端呼出直接 Allow。
        let read_ev = HookEvent::PreToolUse {
            tool: "read".into(),
            args: serde_json::json!({}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id: TurnId::new(),
                workspace: PathBuf::from("/tmp"),
                permission_mode: PermissionMode::Auto,
                approval_policy: None,
            },
        };
        assert_eq!(hook.handle(&read_ev).await.unwrap(), HookDecision::Allow);

        // 超时后强制 fail-closed Deny。
        let short_hook = RemoteHook::new(
            "sdk.timeout",
            vec![HookEventKind::Stop],
            None,
            bridge,
            Duration::from_millis(20),
        );
        let stop_ev = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        let deny = short_hook.handle(&stop_ev).await.unwrap();
        assert!(matches!(deny, HookDecision::Deny { .. }), "got {deny:?}");
    }

    #[tokio::test]
    async fn remote_hook_handle_with_context_injects_workspace() {
        let (bridge, mut rx) = RemoteHookBridge::new(4);
        let hook = RemoteHook::new(
            "sdk.stop",
            vec![HookEventKind::Stop],
            None,
            bridge.clone(),
            Duration::from_secs(2),
        );
        let ev = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        let ctx = HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp/remote-ws"),
            permission_mode: PermissionMode::Auto,
            approval_policy: None,
        };
        let responder = tokio::spawn(async move {
            let msg = rx.recv().await.unwrap();
            if let EventMsg::HookInvocationRequest(req) = msg.msg {
                assert_eq!(req.payload["workspace"], "/tmp/remote-ws");
                assert!(
                    bridge.complete(&req.invocation_id, serde_json::json!({"decision":"allow"}))
                );
            } else {
                panic!("expected HookInvocationRequest");
            }
        });
        let dec = hook.handle_with_context(&ev, Some(&ctx)).await.unwrap();
        responder.await.unwrap();
        assert_eq!(dec, HookDecision::Allow);
    }
}
