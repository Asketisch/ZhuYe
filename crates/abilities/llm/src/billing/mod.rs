//! 计费与用量记账 —— 账号池、配额窗口、成本账本与凭证冷却。
//!
//! 这五件模块共享同一条生命周期：一次 LLM 调用消耗 token、可能触发
//! 限流、最终计入成本账本。
//!
//! - [`accounts`]：OAuth 登录与多账号轮换池（F31）。
//! - [`circuit_breaker`]：Provider 级三态熔断器（`Closed` / `Open` / `HalfOpen`）。
//! - [`credential`]：单个 API 凭证及其权重 / 冷却覆盖。
//! - [`quota`]：token plan 的本地配额窗口追踪。
//! - [`cooldown`]：credential 的冷却状态与指数退避。
//! - [`spend`]：USD 预算账本与成本归因（F44 / F55）。
//! - [`exhaustion`]：额度/余额耗尽错误分类（v1.12 智能切换的判定底座）。
//! - [`context_overflow`]：上下文窗口超限错误分类（含高水位 MiniMax `2013` 兜底）。

pub mod accounts;
pub mod circuit_breaker;
pub mod context_overflow;
pub mod cooldown;
pub mod credential;
pub mod exhaustion;
pub mod quota;
pub mod spend;
