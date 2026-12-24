//! `HookEngine` —— 持有已注册 hook、派发事件、合并决策。
//!
//! 合并优先级参见 `docs/specs/tools-and-hooks.md §4.3`。
//!
//! 实现要点:hook 以 `Arc<dyn Hook>` 形式存储。派发时在读锁内抓取相关
//! hook 快照、随即释放锁,然后在锁外 `await` 各 hook 的 `handle`,
//! 以避免在 `.await` 期间持有与 `Send` 不兼容的 guard。

use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::abort::HookAbortSignal;
use crate::decision::{HookDecision, SystemMessage};
use crate::event::{HookContext, HookEvent, HookEventKind};
use crate::hook::Hook;

static HOOK_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

/// 钩子单次执行生命周期观察者：供核心运行时转发 `HookStarted` / `HookFinished` 协议事件。
pub trait HookLifecycleObserver: Send + Sync {
    /// 单个已激活钩子即将执行时回调。
    fn on_hook_started(&self, call_id: &str, hook_name: &str, event_kind: HookEventKind);

    /// 单个钩子执行完毕（成功或 fail-closed 出错）后回调。
    fn on_hook_finished(
        &self,
        call_id: &str,
        hook_name: &str,
        event_kind: HookEventKind,
        elapsed_ms: u64,
        outcome: &str,
        reason: Option<&str>,
    );
}

fn summarize_hook_decision(d: &HookDecision) -> (&'static str, Option<String>) {
    let resolved = d.resolve();
    if let Some(reason) = resolved.deny_reason {
        return ("deny", Some(reason));
    }
    if let Some(reason) = resolved.ask_reason {
        return ("ask", Some(reason));
    }
    if resolved.modified_args.is_some() {
        return ("modify_args", None);
    }
    if !resolved.injected.is_empty() {
        return ("inject", None);
    }
    ("allow", None)
}

/// 钩子派发详情：保留合并决策与首个产生 `Deny` 的 hook 名，便于运行时诊断日志归属。
#[derive(Debug, Clone, PartialEq)]
pub struct HookDispatchOutcome {
    /// 合并后的最终决策。
    pub decision: HookDecision,
    /// 首个产生 `Deny`（含 `Combined` 嵌套及 fail-closed 错误）的 hook 名；未拒绝时为 `None`。
    pub deny_hook: Option<String>,
}

/// 已注册 hook 的完整元数据快照（供 `zhuye hooks ls` 等诊断输出使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSummary {
    /// hook 注册名。
    pub name: String,
    /// hook 订阅的事件种类列表。
    pub events: Vec<HookEventKind>,
    /// 单行人类可读描述（未覆写时为空串）。
    pub description: String,
    /// 当前是否处于禁用态。
    pub disabled: bool,
}

/// 线程安全的 `Hook` 注册表 + 分发器。
pub struct HookEngine {
    hooks: RwLock<Vec<Arc<dyn Hook>>>,
    /// 被 `disable(name)` 标记但未 `unregister` 的 hook —— 仍在 vec
    /// 中,但 `dispatch` 时跳过。`PluginManager::disable` 走此路径而
    /// 不 `unregister`,保证可以原地 `enable` 复活。
    disabled: RwLock<HashSet<String>>,
    /// 可选生命周期观察者，实时通告每次钩子运行的起止状态。
    observer: RwLock<Option<Arc<dyn HookLifecycleObserver>>>,
}

impl Default for HookEngine {
    fn default() -> Self {
        Self {
            hooks: RwLock::new(Vec::new()),
            disabled: RwLock::new(HashSet::new()),
            observer: RwLock::new(None),
        }
    }
}

impl HookEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定或替换钩子执行生命周期观察者。
    pub fn set_lifecycle_observer(&self, observer: Option<Arc<dyn HookLifecycleObserver>>) {
        *self.observer.write() = observer;
    }

    /// 注册 hook。顺序对 `ModifyArgs`(后写覆盖)与
    /// `InjectMessage`(按注册顺序拼接)有意义。
    pub fn register<H: Hook + 'static>(&self, hook: H) {
        let name = hook.name().to_string();
        self.hooks.write().push(Arc::new(hook));
        // 新注册 hook 默认 enabled;如果它之前在 disabled set 中,
        // (例如 reload 后重新注册)保持之前的 disabled 状态 —— 调用方
        // 需要显式 `enable(name)` 复活。这是 hook hot reload 时的
        // 关键不变量:清掉 + 重建后,disabled 集合保留,避免热重载期间
        // 被禁用的 hook 短暂地"复活"。
        if self.disabled.read().contains(&name) {
            tracing::debug!(name = %name, "hook re-registered while disabled; remains disabled");
        }
    }

    /// 动态(dyn)注册入口:嵌入方持有 `Arc<dyn Hook>` 时使用(泛型
    /// `register` 需要 concrete 类型)。语义与 [`Self::register`] 一致:
    /// 新注册默认 enabled;若同名曾 disabled,保持禁用(热重载不变量)。
    pub fn register_dyn(&self, hook: Arc<dyn Hook>) {
        let name = hook.name().to_string();
        self.hooks.write().push(hook);
        if self.disabled.read().contains(&name) {
            tracing::debug!(name = %name, "hook re-registered while disabled; remains disabled");
        }
    }

    /// 反注册指定名字的 hook。返回 `true` 表示真删了,`false` 表示
    /// 没找到。重复调用幂等。
    ///
    /// v1.0.0-rc2 起为 plugin 卸载提供 API。**注意:`disabled` set
    /// 中的条目不会被清理** —— 这是热重载关键不变量:`unregister + register`
    /// 之后,hook 的 disabled 状态保持不变(若用户曾 `disable("foo")`,
    /// reload 后 `foo` 仍 disabled)。悬挂条目无害,等 hook 真正永久消失
    /// 时(进程退出)随 `HookEngine` 一起 GC。
    pub fn unregister(&self, name: &str) -> bool {
        let mut hooks = self.hooks.write();
        let before = hooks.len();
        hooks.retain(|h| h.name() != name);
        before != hooks.len()
    }

    /// 判断是否已存在同名钩子（用于拦截远程钩子冒名覆盖/注销内置安全钩子）。
    pub fn contains(&self, name: &str) -> bool {
        self.hooks.read().iter().any(|h| h.name() == name)
    }

    /// v1.5 R3:按名字前缀批量注销(插件作用域清理)。返回移除数量。
    /// 与 `unregister` 相同的 `disabled` set 语义:悬挂条目无害。
    pub fn unregister_by_prefix(&self, prefix: &str) -> usize {
        let mut hooks = self.hooks.write();
        let before = hooks.len();
        hooks.retain(|h| !h.name().starts_with(prefix));
        before - hooks.len()
    }

    /// 标记指定名字的 hook 为 disabled —— dispatch 时跳过,但 hook
    /// 仍在 vec 中。返回 `true` 表示之前是 enabled,`false` 表示已是
    /// disabled 或不存在。
    pub fn disable(&self, name: &str) -> bool {
        // 先确认 hook 真的存在;否则视为 no-op。
        if !self.hooks.read().iter().any(|h| h.name() == name) {
            return false;
        }
        self.disabled.write().insert(name.to_string())
    }

    /// 保存尚未注册的插件 hook 的持久化禁用状态。
    pub(crate) fn disable_on_registration(&self, name: &str) {
        self.disabled.write().insert(name.to_string());
    }

    /// 把 disabled 的 hook 复活。返回 `true` 表示之前是 disabled,`false`
    /// 表示已是 enabled 或不存在。
    pub fn enable(&self, name: &str) -> bool {
        if !self.hooks.read().iter().any(|h| h.name() == name) {
            return false;
        }
        self.disabled.write().remove(name)
    }

    /// hook 当前是否被禁用。
    pub fn is_disabled(&self, name: &str) -> bool {
        self.disabled.read().contains(name)
    }

    /// hook 是否已注册且处于激活状态（未被禁用）。
    pub fn has_active_hook(&self, name: &str) -> bool {
        self.hooks.read().iter().any(|h| h.name() == name) && !self.disabled.read().contains(name)
    }

    /// 列出所有已注册 hook 的名字 —— 用于 UI / 测试。
    /// 顺序按注册序,与 `register` 调用次序一致。
    pub fn hook_names(&self) -> Vec<String> {
        self.hooks
            .read()
            .iter()
            .map(|h| h.name().to_string())
            .collect()
    }

    /// 列出 `(name, description)` 元组 —— 供 `/hooks ls` TUI pill 渲染。
    /// 顺序按注册序。`description` 来自 `Hook::description()`(默认空串)。
    /// disabled 状态保留(显示时由调用方按需加 `[disabled]` 标记)。
    pub fn hook_summaries(&self) -> Vec<(String, String)> {
        self.hooks
            .read()
            .iter()
            .map(|h| (h.name().to_string(), h.description().to_string()))
            .collect()
    }

    /// 列出已注册 hook 的完整摘要（名称、订阅事件、描述与禁用态），按注册序返回。
    /// 在同一读锁内同时读取 hooks 与 disabled，避免与启停操作竞态。
    pub fn hook_details(&self) -> Vec<HookSummary> {
        let hooks = self.hooks.read();
        let disabled = self.disabled.read();
        hooks
            .iter()
            .map(|h| {
                let name = h.name().to_string();
                let is_disabled = disabled.contains(&name);
                HookSummary {
                    name,
                    events: h.events().to_vec(),
                    description: h.description().to_string(),
                    disabled: is_disabled,
                }
            })
            .collect()
    }

    /// 已注册 hook 数(仅测试用)。
    #[cfg(test)]
    #[allow(clippy::len_without_is_empty)] // pre-M5: test-only helper
    pub fn len(&self) -> usize {
        self.hooks.read().len()
    }

    /// 把 `event` 分发给每个相关 hook 并合并结果。
    /// 不检查 abort 信号 —— 可取消的循环请用
    /// [`dispatch_with_abort`](Self::dispatch_with_abort)。
    pub async fn dispatch(&self, event: &HookEvent) -> HookDecision {
        self.dispatch_with_context(event, None).await
    }

    /// 为旧事件的处理器附带回合上下文，不改变事件枚举的公开形态。
    pub async fn dispatch_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> HookDecision {
        self.dispatch_with_context_detailed(event, context)
            .await
            .decision
    }

    /// 派发事件并返回合并决策及首个产生 `Deny` 的 hook 名，用于诊断日志与归属定位。
    pub async fn dispatch_with_context_detailed(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> HookDispatchOutcome {
        let kind = event.kind();
        // 锁内做快照,await 之前先释放 guard。
        // disabled set 也在同一 read guard 内读,避免 TOCTOU。
        let snapshot: Vec<Arc<dyn Hook>> = {
            // 在同一 read guard 内同时读 hooks 和 disabled 集合,
            // 避免两次 lock 之间的 TOCTOU。
            let hooks = self.hooks.read();
            let disabled = self.disabled.read();
            hooks
                .iter()
                .filter(|h| h.events().contains(&kind) && !disabled.contains(h.name()))
                .cloned()
                .collect()
        };
        let observer = self.observer.read().clone();
        let mut decisions: Vec<HookDecision> = Vec::new();
        let mut deny_hook: Option<String> = None;
        for hook in &snapshot {
            let call_id = format!("hook-{}", HOOK_CALL_SEQ.fetch_add(1, Ordering::Relaxed));
            let started = Instant::now();
            if let Some(ref obs) = observer {
                obs.on_hook_started(&call_id, hook.name(), kind);
            }
            match hook.handle_with_context(event, context).await {
                Ok(d) => {
                    if let Some(ref obs) = observer {
                        let (outcome, reason) = summarize_hook_decision(&d);
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        obs.on_hook_finished(
                            &call_id,
                            hook.name(),
                            kind,
                            elapsed_ms,
                            outcome,
                            reason.as_deref(),
                        );
                    }
                    // 修复原因/依据：merge 仅保留首个 Deny，同步记录首个含 Deny 叶子
                    // 的来源 hook 名（含 Combined 嵌套），避免诊断日志只打 reason 而漏掉归属。
                    if deny_hook.is_none() && d.resolve().deny_reason.is_some() {
                        deny_hook = Some(hook.name().to_string());
                    }
                    decisions.push(d);
                }
                Err(e) => {
                    tracing::error!(hook = hook.name(), error = %e, "hook failed (fail-closed)");
                    let reason = format!("hook '{}' failed: {e}", hook.name());
                    if let Some(ref obs) = observer {
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        obs.on_hook_finished(
                            &call_id,
                            hook.name(),
                            kind,
                            elapsed_ms,
                            "error",
                            Some(&reason),
                        );
                    }
                    if deny_hook.is_none() {
                        deny_hook = Some(hook.name().to_string());
                    }
                    decisions.push(HookDecision::Deny { reason });
                }
            }
        }
        let decision = Self::merge(decisions);
        // 修复原因/依据(L84):若 `UserPromptSubmit` 链路上某 hook 拒绝该回合(可能包在 `Combined`
        // 中,需通过 `resolve().deny_reason` 判断),回滚前面已执行 hook(如 AgentsMdHook)在
        // 本 turn 做的"已注入"标记,避免后续合法首轮误判为已注入而永久丢失 AGENTS.md。
        if let HookEvent::UserPromptSubmit { ctx, .. } = event
            && decision.resolve().deny_reason.is_some()
        {
            for hook in &snapshot {
                hook.rollback_prompt_submit(ctx);
            }
        }
        HookDispatchOutcome {
            decision,
            deny_hook,
        }
    }

    /// 显式回滚尚未进入模型的 `UserPromptSubmit`(例如调度阶段在派发 hook 时被中断)。
    pub fn rollback_prompt_submit(&self, ctx: &HookContext) {
        let snapshot: Vec<Arc<dyn Hook>> = {
            let hooks = self.hooks.read();
            let disabled = self.disabled.read();
            hooks
                .iter()
                .filter(|h| {
                    h.events()
                        .contains(&crate::event::HookEventKind::UserPromptSubmit)
                        && !disabled.contains(h.name())
                })
                .cloned()
                .collect()
        };
        for hook in snapshot {
            hook.rollback_prompt_submit(ctx);
        }
    }

    /// 类似 [`dispatch`](Self::dispatch),但 abort 信号触发时
    /// 返回 `Deny { "cancelled" }`。
    pub async fn dispatch_with_abort(
        &self,
        event: &HookEvent,
        abort: &HookAbortSignal,
    ) -> HookDecision {
        if abort.is_triggered() {
            return HookDecision::Deny {
                reason: "cancelled by user".into(),
            };
        }
        self.dispatch(event).await
    }

    /// 把一组 hook 决策合并为一个。优先级
    /// `Deny > Ask > ModifyArgs > InjectMessage > Allow`。
    /// 失败(错误)在调用点转为 `Deny`,不在此处处理。
    pub fn merge(decisions: Vec<HookDecision>) -> HookDecision {
        if decisions.is_empty() {
            return HookDecision::Allow;
        }
        // 修复原因：只展开一层会丢掉更深层的 Deny，递归保留叶子顺序。
        fn collect_leaves(decision: HookDecision, out: &mut Vec<HookDecision>) {
            match decision {
                HookDecision::Combined(inner) => {
                    for item in inner {
                        collect_leaves(item, out);
                    }
                }
                other => out.push(other),
            }
        }
        let mut flat = Vec::new();
        for decision in decisions {
            collect_leaves(decision, &mut flat);
        }

        let mut deny_reason: Option<String> = None;
        let mut ask_reason: Option<String> = None;
        let mut modified: Option<serde_json::Value> = None;
        let mut injected: Vec<SystemMessage> = Vec::new();
        let mut switched_model: Option<HookDecision> = None;
        let mut cooldowns: Vec<HookDecision> = Vec::new();
        let mut emitted_events: Vec<HookDecision> = Vec::new();
        let mut hidden_tools: Vec<String> = Vec::new();
        let mut preserve_on_wrapup = false;
        let mut rewritten_output: Option<HookDecision> = None;
        let mut scheduled_turns: Vec<HookDecision> = Vec::new();
        let mut permission_override = None;

        for d in flat {
            match d {
                HookDecision::Deny { reason } => {
                    if deny_reason.is_none() {
                        deny_reason = Some(reason);
                    }
                }
                HookDecision::Ask { reason } => {
                    if ask_reason.is_none() {
                        ask_reason = Some(reason);
                    }
                }
                HookDecision::ModifyArgs(v) => {
                    modified = Some(v);
                }
                HookDecision::InjectMessage(m) => {
                    injected.push(m);
                }
                HookDecision::SwitchModel { .. } => {
                    switched_model = Some(d);
                }
                HookDecision::CooldownCredential { .. } => {
                    cooldowns.push(d);
                }
                HookDecision::EmitEvent(_) => {
                    emitted_events.push(d);
                }
                HookDecision::FilterTools {
                    hide,
                    preserve_on_wrapup: preserve,
                } => {
                    for name in hide {
                        if !hidden_tools.iter().any(|existing| existing == &name) {
                            hidden_tools.push(name);
                        }
                    }
                    preserve_on_wrapup |= preserve;
                }
                HookDecision::RewriteToolOutput { .. } => {
                    rewritten_output = Some(d);
                }
                HookDecision::ScheduleNextTurn { .. } => {
                    scheduled_turns.push(d);
                }
                // 修复原因：调用方依赖合并结果应用权限覆盖，丢弃会使限制失效。
                HookDecision::PermissionOverride(mode) => permission_override = Some(mode),
                HookDecision::Allow | HookDecision::Combined(_) => {}
            }
        }

        let append_side_effects = |parts: &mut Vec<HookDecision>,
                                   switched_model: Option<HookDecision>,
                                   modified: Option<serde_json::Value>,
                                   permission_override: Option<zhuye_protocol::PermissionMode>,
                                   cooldowns: Vec<HookDecision>,
                                   emitted_events: Vec<HookDecision>,
                                   hidden_tools: Vec<String>,
                                   preserve_on_wrapup: bool,
                                   rewritten_output: Option<HookDecision>,
                                   scheduled_turns: Vec<HookDecision>,
                                   injected: Vec<SystemMessage>| {
            if let Some(sw) = switched_model {
                parts.push(sw);
            }
            if let Some(v) = modified {
                parts.push(HookDecision::ModifyArgs(v));
            }
            if let Some(mode) = permission_override {
                parts.push(HookDecision::PermissionOverride(mode));
            }
            parts.extend(cooldowns);
            parts.extend(emitted_events);
            if !hidden_tools.is_empty() || preserve_on_wrapup {
                parts.push(HookDecision::FilterTools {
                    hide: hidden_tools,
                    preserve_on_wrapup,
                });
            }
            if let Some(rw) = rewritten_output {
                parts.push(rw);
            }
            parts.extend(scheduled_turns);
            for m in injected {
                parts.push(HookDecision::InjectMessage(m));
            }
        };

        // 优先级 1:Deny 直接胜出；其余副作用变体仍按序保留，防止并行 hook 的事件/冷却等信号被静默丢弃。
        if let Some(reason) = deny_reason {
            let mut parts: Vec<HookDecision> = vec![HookDecision::Deny { reason }];
            append_side_effects(
                &mut parts,
                switched_model,
                modified,
                permission_override,
                cooldowns,
                emitted_events,
                hidden_tools,
                preserve_on_wrapup,
                rewritten_output,
                scheduled_turns,
                injected,
            );
            return if parts.len() == 1 {
                parts.remove(0)
            } else {
                HookDecision::Combined(parts)
            };
        }

        // 优先级 2:Ask 优先于副作用,但次于 Deny。
        if let Some(reason) = ask_reason {
            let mut parts: Vec<HookDecision> = vec![HookDecision::Ask { reason }];
            append_side_effects(
                &mut parts,
                switched_model,
                modified,
                permission_override,
                cooldowns,
                emitted_events,
                hidden_tools,
                preserve_on_wrapup,
                rewritten_output,
                scheduled_turns,
                injected,
            );
            return if parts.len() == 1 {
                parts.remove(0)
            } else {
                HookDecision::Combined(parts)
            };
        }

        // 优先级 3:按确定性顺序合并副作用(SwitchModel > ModifyArgs > CooldownCredential > InjectMessage)。
        let mut parts: Vec<HookDecision> = Vec::new();
        append_side_effects(
            &mut parts,
            switched_model,
            modified,
            permission_override,
            cooldowns,
            emitted_events,
            hidden_tools,
            preserve_on_wrapup,
            rewritten_output,
            scheduled_turns,
            injected,
        );
        if parts.is_empty() {
            HookDecision::Allow
        } else if parts.len() == 1 {
            parts.remove(0)
        } else {
            HookDecision::Combined(parts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{HookContext, HookEventKind, StopReason};
    use crate::hook::{Hook, HookError};
    use async_trait::async_trait;
    use std::path::PathBuf;
    use zhuye_protocol::{PermissionMode, ThreadId, TurnId};

    struct AllowHook;
    #[async_trait]
    impl Hook for AllowHook {
        fn name(&self) -> &str {
            "allow"
        }
        fn events(&self) -> &[HookEventKind] {
            &[HookEventKind::PreToolUse]
        }
    }

    struct DenyHook(&'static str);
    #[async_trait]
    impl Hook for DenyHook {
        fn name(&self) -> &str {
            "deny"
        }
        fn events(&self) -> &[HookEventKind] {
            &[HookEventKind::PreToolUse]
        }
        async fn handle(&self, _: &HookEvent) -> Result<HookDecision, HookError> {
            Ok(HookDecision::Deny {
                reason: self.0.into(),
            })
        }
    }

    fn make_session_start() -> HookEvent {
        HookEvent::SessionStart {
            session_id: ThreadId::new(),
            config: serde_json::json!({}),
        }
    }

    fn make_pre_tool_use() -> HookEvent {
        HookEvent::PreToolUse {
            tool: "bash".into(),
            args: serde_json::json!({}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id: TurnId::new(),
                workspace: PathBuf::from("/"),
                permission_mode: PermissionMode::Auto,
                approval_policy: None,
            },
        }
    }

    #[test]
    fn merge_empty_is_allow() {
        assert_eq!(HookEngine::merge(vec![]), HookDecision::Allow);
    }

    #[test]
    fn merge_preserves_nested_deny_and_permission_override() {
        let nested =
            HookDecision::Combined(vec![HookDecision::Combined(vec![HookDecision::Deny {
                reason: "nested denial".into(),
            }])]);
        assert_eq!(
            HookEngine::merge(vec![nested])
                .resolve()
                .deny_reason
                .as_deref(),
            Some("nested denial")
        );
        let permission =
            HookEngine::merge(vec![HookDecision::PermissionOverride(PermissionMode::Deny)]);
        assert_eq!(
            permission.resolve().permission_override,
            Some(PermissionMode::Deny)
        );
    }

    #[test]
    fn merge_single_allow() {
        assert_eq!(
            HookEngine::merge(vec![HookDecision::Allow]),
            HookDecision::Allow
        );
    }

    #[test]
    fn merge_deny_wins() {
        let merged = HookEngine::merge(vec![
            HookDecision::Allow,
            HookDecision::Deny { reason: "x".into() },
        ]);
        match merged {
            HookDecision::Deny { reason } => assert_eq!(reason, "x"),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn merge_modify_args_takes_last() {
        let merged = HookEngine::merge(vec![
            HookDecision::ModifyArgs(serde_json::json!({"a": 1})),
            HookDecision::ModifyArgs(serde_json::json!({"b": 2})),
        ]);
        match merged {
            HookDecision::ModifyArgs(v) => assert_eq!(v, serde_json::json!({"b": 2})),
            other => panic!("expected modify, got {other:?}"),
        }
    }

    #[test]
    fn merge_inject_message_combines() {
        let merged = HookEngine::merge(vec![
            HookDecision::InjectMessage(SystemMessage::new("a")),
            HookDecision::InjectMessage(SystemMessage::new("b")),
        ]);
        match merged {
            HookDecision::Combined(parts) => assert_eq!(parts.len(), 2),
            other => panic!("expected combined, got {other:?}"),
        }
    }

    #[test]
    fn merge_deny_plus_modify_keeps_both() {
        let merged = HookEngine::merge(vec![
            HookDecision::ModifyArgs(serde_json::json!({"x": 1})),
            HookDecision::Deny {
                reason: "no".into(),
            },
        ]);
        match merged {
            HookDecision::Combined(parts) => {
                assert_eq!(parts.len(), 2);
                assert!(matches!(parts[0], HookDecision::Deny { .. }));
                assert!(matches!(parts[1], HookDecision::ModifyArgs(_)));
            }
            other => panic!("expected combined, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_with_no_hooks_allows() {
        let engine = HookEngine::new();
        assert_eq!(
            engine.dispatch(&make_session_start()).await,
            HookDecision::Allow
        );
    }

    #[tokio::test]
    async fn dispatch_with_allow_hook_allows() {
        let engine = HookEngine::new();
        engine.register(AllowHook);
        assert_eq!(
            engine.dispatch(&make_pre_tool_use()).await,
            HookDecision::Allow
        );
    }

    #[tokio::test]
    async fn dispatch_with_deny_hook_denies() {
        let engine = HookEngine::new();
        engine.register(DenyHook("blocked"));
        // DenyHook 仅订阅 PreToolUse,所以派发 PreToolUse 事件
        // 应产生 Deny。
        let d = engine.dispatch(&make_pre_tool_use()).await;
        match d {
            HookDecision::Deny { reason } => assert_eq!(reason, "blocked"),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_filters_unrelated_hooks() {
        let engine = HookEngine::new();
        engine.register(DenyHook("blocked")); // PreToolUse only
        // 派发 Stop 事件 —— DenyHook 应被过滤掉。
        let d = engine
            .dispatch(&HookEvent::Stop {
                reason: StopReason::AgentDecision,
                attempt: 0,
            })
            .await;
        assert_eq!(d, HookDecision::Allow);
    }

    #[tokio::test]
    async fn abort_signal_dispatch_returns_cancel_deny() {
        let engine = HookEngine::new();
        engine.register(AllowHook);
        let abort = HookAbortSignal::new();
        abort.trigger();
        let d = engine
            .dispatch_with_abort(&make_session_start(), &abort)
            .await;
        match d {
            HookDecision::Deny { reason } => assert!(reason.contains("cancel")),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hook_error_fails_closed() {
        struct BadHook;
        #[async_trait]
        impl Hook for BadHook {
            fn name(&self) -> &str {
                "bad"
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::SessionStart]
            }
            async fn handle(&self, _: &HookEvent) -> Result<HookDecision, HookError> {
                Err(HookError::Other("boom".into()))
            }
        }
        let engine = HookEngine::new();
        engine.register(BadHook);
        let d = engine.dispatch(&make_session_start()).await;
        match d {
            HookDecision::Deny { reason } => assert!(reason.contains("boom")),
            other => panic!("expected fail-closed deny, got {other:?}"),
        }
    }

    // ── v1.0.0-rc2 lifecycle API 测试 ────────────────────────────────

    /// `unregister(name)` 移除 hook;不存在返回 false;幂等。
    #[test]
    fn unregister_removes_named_hook() {
        let engine = HookEngine::new();
        engine.register(AllowHook); // name = "allow"
        assert!(engine.unregister("allow"));
        assert!(!engine.unregister("allow"));
        assert!(!engine.unregister("never_existed"));
        assert_eq!(engine.len(), 0);
    }

    /// `disable` 跳过 dispatch,但 hook 仍在 vec 中;`enable` 复活。
    #[tokio::test]
    async fn disable_then_enable_round_trip() {
        let engine = HookEngine::new();
        engine.register(DenyHook("blocked")); // name = "deny"
        assert!(engine.disable("deny"));
        // disabled 时 dispatch 不命中 deny hook。
        assert_eq!(
            engine.dispatch(&make_pre_tool_use()).await,
            HookDecision::Allow
        );
        // 二次 disable 返回 false。
        assert!(!engine.disable("deny"));
        // enable 后复活。
        assert!(engine.enable("deny"));
        let d = engine.dispatch(&make_pre_tool_use()).await;
        assert!(matches!(d, HookDecision::Deny { .. }));
    }

    /// `disable` 不存在的 hook 返回 false(no-op,不报错)。
    #[test]
    fn disable_missing_is_noop() {
        let engine = HookEngine::new();
        assert!(!engine.disable("ghost"));
    }

    /// 重新 register 已 disabled 的 hook 仍然 disabled —— 热重载关键不变量。
    #[tokio::test]
    async fn reregister_preserves_disabled_state() {
        let engine = HookEngine::new();
        engine.register(DenyHook("v1"));
        engine.disable("deny");
        // unregister 后重新注册(模拟 reload 流程)。
        assert!(engine.unregister("deny"));
        engine.register(DenyHook("v2"));
        // 重新 register 后仍是 disabled —— 热重载期间不会被短暂复活。
        assert!(engine.is_disabled("deny"));
        assert_eq!(
            engine.dispatch(&make_pre_tool_use()).await,
            HookDecision::Allow
        );
    }

    /// `unregister` **不**清 disabled set —— 重新 register 同名 hook
    /// 后仍是 disabled(热重载关键不变量)。但如果不再 register,
    /// disabled set 里的悬挂条目无害,等 `HookEngine` 析构时一起 GC。
    #[test]
    fn unregister_preserves_disabled_for_later_reregister() {
        let engine = HookEngine::new();
        engine.register(AllowHook);
        engine.disable("allow");
        assert!(engine.is_disabled("allow"));
        engine.unregister("allow");
        // 悬挂条目无害保留 —— 这样如果用户 reload 同名 hook,会直接
        // 命中 disabled 状态而不被短暂复活。
        assert!(engine.is_disabled("allow"));
    }

    /// `hook_names()` 按注册序返回。
    #[test]
    fn hook_names_in_registration_order() {
        let engine = HookEngine::new();
        engine.register(AllowHook);
        engine.register(DenyHook("x"));
        assert_eq!(engine.hook_names(), vec!["allow", "deny"]);
    }

    /// `hook_summaries()` 返回 `(name, description)` 元组,按注册序。
    #[test]
    fn hook_summaries_registration_order() {
        let engine = HookEngine::new();
        engine.register(AllowHook); // description 默认 ""
        engine.register(DenyHook("blocked"));
        let sums = engine.hook_summaries();
        assert_eq!(sums.len(), 2);
        assert_eq!(sums[0].0, "allow");
        assert_eq!(sums[0].1, "");
        assert_eq!(sums[1].0, "deny");
        assert_eq!(sums[1].1, "");
    }

    /// `description()` 可由 hook 实现覆盖 —— `DenyHook` 测试替身。
    #[test]
    fn hook_summaries_returns_custom_description() {
        struct DescribedHook;
        #[async_trait]
        impl Hook for DescribedHook {
            fn name(&self) -> &str {
                "audit-logger"
            }
            fn description(&self) -> &str {
                "writes every PreToolUse to ~/.zhuye/audit.jsonl"
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::PreToolUse]
            }
        }
        let engine = HookEngine::new();
        engine.register(DescribedHook);
        let sums = engine.hook_summaries();
        assert_eq!(sums.len(), 1);
        assert_eq!(sums[0].0, "audit-logger");
        assert!(sums[0].1.contains("PreToolUse"));
    }

    /// 空 engine → 空 summaries。
    #[test]
    fn hook_summaries_empty() {
        let engine = HookEngine::new();
        assert!(engine.hook_summaries().is_empty());
    }

    /// `merge` 对 `SwitchModel`(后者胜)与 `CooldownCredential`(全保留)及 `Deny` 优先级的合成行为。
    #[test]
    fn merge_preserves_switch_model_and_cooldown_and_respects_deny() {
        let merged = HookEngine::merge(vec![
            HookDecision::SwitchModel {
                model_spec: "stub/a".into(),
                effort: None,
                reason: "r1".into(),
            },
            HookDecision::CooldownCredential {
                provider: "stub".into(),
                label: "p1".into(),
                duration_ms: 1_000,
                reason: "quota".into(),
                quota_notice: None,
            },
            HookDecision::SwitchModel {
                model_spec: "stub/b".into(),
                effort: Some(zhuye_protocol::ReasoningEffortMirror::Max),
                reason: "r2".into(),
            },
            HookDecision::InjectMessage(SystemMessage {
                content: "note".into(),
            }),
        ]);
        let resolved = merged.resolve();
        assert_eq!(
            resolved
                .switched_model
                .as_ref()
                .map(|s| s.model_spec.as_str()),
            Some("stub/b")
        );
        assert_eq!(resolved.cooldowns.len(), 1);
        assert_eq!(resolved.injected.len(), 1);

        let denied = HookEngine::merge(vec![
            HookDecision::SwitchModel {
                model_spec: "stub/b".into(),
                effort: None,
                reason: "r2".into(),
            },
            HookDecision::Deny {
                reason: "policy stop".into(),
            },
        ]);
        // 修复原因/依据:Deny 获胜同时保留 SwitchModel 等正交副作用变体，统一通过 resolve() 验证。
        let denied_resolved = denied.resolve();
        assert_eq!(denied_resolved.deny_reason.as_deref(), Some("policy stop"));
        assert_eq!(
            denied_resolved
                .switched_model
                .as_ref()
                .map(|s| s.model_spec.as_str()),
            Some("stub/b")
        );
    }

    #[tokio::test]
    async fn dispatch_detailed_reports_first_deny_hook_across_shapes() {
        struct NamedCombinedDeny(&'static str, &'static str);
        #[async_trait]
        impl Hook for NamedCombinedDeny {
            fn name(&self) -> &str {
                self.0
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::Stop]
            }
            async fn handle(&self, _: &HookEvent) -> Result<HookDecision, HookError> {
                Ok(HookDecision::Combined(vec![
                    HookDecision::InjectMessage(SystemMessage::new("note")),
                    HookDecision::Combined(vec![HookDecision::Deny {
                        reason: self.1.into(),
                    }]),
                ]))
            }
        }
        struct NamedErrHook(&'static str);
        #[async_trait]
        impl Hook for NamedErrHook {
            fn name(&self) -> &str {
                self.0
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::Stop]
            }
            async fn handle(&self, _: &HookEvent) -> Result<HookDecision, HookError> {
                Err(HookError::Other("boom".into()))
            }
        }
        let stop = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };

        // 无拒绝时 deny_hook 为 None。
        let empty = HookEngine::new();
        let outcome = empty.dispatch_with_context_detailed(&stop, None).await;
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert_eq!(outcome.deny_hook, None);

        // 多个 hook 同时拒绝时（含嵌套 Combined），记录首个否决 hook 名。
        let engine = HookEngine::new();
        engine.register(NamedCombinedDeny("first-veto", "r1"));
        engine.register(NamedCombinedDeny("second-veto", "r2"));
        let outcome = engine.dispatch_with_context_detailed(&stop, None).await;
        assert_eq!(outcome.deny_hook.as_deref(), Some("first-veto"));
        assert_eq!(
            outcome.decision.resolve().deny_reason.as_deref(),
            Some("r1")
        );

        // 禁用首个后，第二个成为 deny_hook。
        assert!(engine.disable("first-veto"));
        let outcome = engine.dispatch_with_context_detailed(&stop, None).await;
        assert_eq!(outcome.deny_hook.as_deref(), Some("second-veto"));
        assert_eq!(
            outcome.decision.resolve().deny_reason.as_deref(),
            Some("r2")
        );

        // fail-closed 错误转 Deny 时同样记录来源 hook 名。
        let err_engine = HookEngine::new();
        err_engine.register(NamedErrHook("broken-stop"));
        let outcome = err_engine.dispatch_with_context_detailed(&stop, None).await;
        assert_eq!(outcome.deny_hook.as_deref(), Some("broken-stop"));
        assert!(
            outcome
                .decision
                .resolve()
                .deny_reason
                .as_deref()
                .is_some_and(|r| r.contains("broken-stop"))
        );
    }

    #[test]
    fn hook_details_reports_events_description_and_disabled_state() {
        struct DescribedStopHook;
        #[async_trait]
        impl Hook for DescribedStopHook {
            fn name(&self) -> &str {
                "stop-guard"
            }
            fn description(&self) -> &str {
                "Stop 守卫"
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::Stop, HookEventKind::SessionStart]
            }
        }
        let engine = HookEngine::new();
        engine.register(AllowHook);
        engine.register(DescribedStopHook);
        assert!(engine.disable("stop-guard"));

        let details = engine.hook_details();
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].name, "allow");
        assert_eq!(details[0].events, vec![HookEventKind::PreToolUse]);
        assert_eq!(details[0].description, "");
        assert!(!details[0].disabled);
        assert_eq!(details[1].name, "stop-guard");
        assert_eq!(
            details[1].events,
            vec![HookEventKind::Stop, HookEventKind::SessionStart]
        );
        assert_eq!(details[1].description, "Stop 守卫");
        assert!(details[1].disabled);
    }
}
