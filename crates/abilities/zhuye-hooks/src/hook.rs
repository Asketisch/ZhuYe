//! `Hook` trait + `HookError`。

use async_trait::async_trait;
use thiserror::Error;

use crate::decision::HookDecision;
use crate::event::{HookContext, HookEvent, HookEventKind};

/// agent 循环中用户可扩展的拦截点。
#[async_trait]
pub trait Hook: Send + Sync {
    /// 稳定标识(用于 tracing 与 `HookEngine` 调试输出)。
    fn name(&self) -> &str;

    /// 单行人类可读描述(供 `/hooks ls` TUI pill、插件 manifest、
    /// `/doctor` 诊断输出使用)。默认返回空串 —— 简单的内置 hook
    /// 即便没有描述也能注册。
    fn description(&self) -> &str {
        ""
    }

    /// 该 hook 关心的事件类型。引擎会跳过那些 `events()` 不包含
    /// 当前事件种类的 hook。
    fn events(&self) -> &[HookEventKind];

    /// 处理事件。默认返回 `Allow`。
    async fn handle(&self, _event: &HookEvent) -> Result<HookDecision, HookError> {
        Ok(HookDecision::Allow)
    }

    /// 为不带上下文的旧事件额外提供当前回合上下文；旧实现继续调用 handle。
    async fn handle_with_context(
        &self,
        event: &HookEvent,
        _context: Option<&HookContext>,
    ) -> Result<HookDecision, HookError> {
        self.handle(event).await
    }

    /// 回滚一次未能进入模型的 `UserPromptSubmit` 状态变更(如后续 hook 拒稿或
    /// 回合在进模型前被中断),保证"仅首轮注入"的 hook 不会误丢机会。
    fn rollback_prompt_submit(&self, _ctx: &HookContext) {}
}

/// hook 级别错误。引擎默认将 hook 错误视为 `Deny`(fail-closed,
/// 详见 `docs/specs/tools-and-hooks.md` 验收准则)。
#[derive(Debug, Error)]
pub enum HookError {
    #[error("{0}")]
    Other(String),
}

impl From<String> for HookError {
    fn from(s: String) -> Self {
        HookError::Other(s)
    }
}

impl From<&str> for HookError {
    fn from(s: &str) -> Self {
        HookError::Other(s.to_string())
    }
}
