//! 角色 → spec slot 路由策略。
//!
//! `RoutingPolicy` 按角色放 spec 槽。真正被消费的是 `Role::Main`:
//! `model_call` 用它的 primary 做起点,凭据失败后 `next_for` 在池内
//! cooldown 切换,池耗尽再走该槽的 `fallbacks`。
//!
//! `Role::Compact` 的 primary 在构造 `LlmSummarizer` 时拷进 `model_name`。
//! 摘要调用只对这一个 spec 做 `next_for`,不读 compact 槽的 `fallbacks`。
//! `Role::Subagent` 只有 `resolve` 的匹配臂,没有任何调用方传入;
//! 子代理用启动时的主模型,或 `[subagent_models]` 的独立 registry。
//!
//! `max_attempts` 限制单次 LLM 调用的总尝试次数(含同凭证重试 / 冷却 /
//! failover),默认 10 —— 即「初始 1 次 + 最多 9 次自动重试」;瞬时错误
//! (网络 / SSE 中断 / 5xx / 429)在引擎内自动重试,烧满 10 次才向
//! 客户端报错。
//!
//! v1.0 Phase 3:从 `ZhuyeConfig.routing` TOML 段构建;v1.0 Phase 1
//! 暂用 `RoutingPolicy::default()`,`main.primary` 为空时由 caller
//! 用 `cfg.resolve_model(provider)` 兜底。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 多账号/多模型调度策略（供 `[routing].strategy` 与 `model-routing` 消费）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    /// 粘性优先：锁定当前可用凭据/模型直至冷却或耗尽，最大化 KV-Cache 命中率。
    #[default]
    Sticky,
    /// 加权轮询均衡分摊负载。
    Rotate,
    /// 优先选用当前剩余配额比例最高的凭据。
    Usage,
    /// 优先消化距离窗口重置最近的限时额度（expiry-first）。
    ExpiryFirst,
}

/// 跨角色共享的路由策略。`Clone` 便宜(单 String + 几个 `Vec`)。
/// `model_call` 读 `main`;摘要器构造时读 `compact.primary`。
/// `subagent` 槽会被配置填上,运行路径不读它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingPolicy {
    /// 主对话 turn 的 spec 槽位。
    pub main: SpecSlot,
    /// 压缩模型槽。构造摘要器时只拷贝 `primary`;`fallbacks` 不被摘要器读取。
    pub compact: SpecSlot,
    /// 子代理兜底配置槽位（配置写入与 `doctor` 诊断可见）。
    pub subagent: SpecSlot,
    /// 单次 LLM 调用的最大尝试次数(含同凭证重试 / cooldown / failover)。
    /// 默认 10:「初始 1 次 + 最多 9 次自动重试」,瞬时错误烧满 10 次
    /// 才对客户端报错(v1.10 前默认 16)。
    pub max_attempts: u32,
    /// 429 全局默认 cooldown(credential 级 `cooldown_override` 优先)。
    pub default_cooldown_rate_limited: Duration,
    /// 多凭据/多模型调度策略。
    pub strategy: RoutingStrategy,
    /// 是否启用轻量用户意图分类辅助选模。
    pub intent_routing: bool,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            main: SpecSlot::default(),
            compact: SpecSlot::default(),
            subagent: SpecSlot::default(),
            max_attempts: 10,
            default_cooldown_rate_limited: Duration::from_secs(60),
            strategy: RoutingStrategy::Sticky,
            intent_routing: false,
        }
    }
}

/// 单角色的 spec 列表:`primary` 优先,失败后依次试 `fallbacks`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpecSlot {
    /// `"provider/model"` 形式 spec,如 `"anthropic/claude-3-5-sonnet-latest"`。
    pub primary: String,
    /// fallback spec 列表;`weights` 等长,默认全 1。
    pub fallbacks: Vec<String>,
    /// 与 `fallbacks` 一一对应的 round-robin 权重。
    pub weights: Vec<u32>,
}

impl SpecSlot {
    /// 给定 slot primary 起点(由 `resolve_model` 算出),构造仅含 primary
    /// 的 slot。常用于 `RoutingPolicy::default()` 后由 `bootstrap_m4`
    /// 注入实际 spec。
    pub fn with_primary(primary: impl Into<String>) -> Self {
        Self {
            primary: primary.into(),
            fallbacks: Vec::new(),
            weights: Vec::new(),
        }
    }
}

/// 三种角色:`Main`(主对话 turn)、`Compact`(压缩阶段)、
/// `Subagent(name)`(子 agent;`name` 来自 `SubAgentSpec.name`)。
///
/// v1.0 Phase 3 时 `Subagent` 仍共享 `policy.subagent` slot;
/// Phase 4 之后可扩展为每个 subagent 一个独立 slot。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    Main,
    Compact,
    Subagent(String),
}

impl RoutingPolicy {
    /// 给定角色返回对应 slot 引用。`Subagent(_)` 映射到 `self.subagent`,
    /// 但当前没有任何调用方传入 `Role::Subagent`。
    pub fn resolve(&self, role: Role) -> &SpecSlot {
        match role {
            Role::Main => &self.main,
            Role::Compact => &self.compact,
            Role::Subagent(_) => &self.subagent,
        }
    }
}
