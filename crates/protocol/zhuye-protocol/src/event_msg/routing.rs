//! v1.0 多 Provider 路由 / cooldown 事件。

use serde::{Deserialize, Serialize};

/// v1.0 多 Provider 路由:failover / cooldown 状态变化事件。TUI
/// 收到后画一行 status(`↻ main switched work → personal (rate_limited)`)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingEvent {
    /// 路由状态变化类别。
    pub kind: RoutingEventKind,
    /// `"main"` / `"compact"` / `"subagent:researcher"`。
    pub role: String,
    /// 切换前(或进入 cooldown)的 credential label;`SpecFallback` 时为原
    /// model spec(`"provider/model"`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_credential: Option<String>,
    /// 切换目标的 credential label(目标尚未选定时为 `None`);`SpecFallback`
    /// 时为新 model spec(`"provider/model"`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_credential: Option<String>,
    /// 同 `TriedCredential.outcome`,描述切换原因。
    pub reason: String,
    /// 距 cooldown 到期的毫秒数(可选)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until_ms: Option<u64>,
}

/// 路由事件类别(`RoutingEvent.kind`)。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingEventKind {
    /// 切到了下一个可用 credential。
    Switched,
    /// 全部 candidate 失败,无路可走。
    FailedOver,
    /// 单 credential 进 cooldown 暂避。
    CooldownStarted,
    /// 成功调用后清除 cooldown(标记恢复)。
    CooldownCleared,
    /// v1.7 R3:当前 spec 的 credential 池全部不可用,切到 fallback spec
    /// (跨模型降级)。
    ///
    /// 与 [`Self::Switched`] 的区别:前者是**同池内**换 credential
    /// (`from_credential` / `to_credential` 都是凭据 label),本变体是
    /// **换模型 spec**(`from_credential` / `to_credential` 装的是
    /// `"provider/model"` 形式的 spec)。
    ///
    /// 新增变体是 Protocol v0 允许的向后兼容扩展 —— 既有变体语义不变,
    /// SDK 遇到未知变体须能降级不崩。
    SpecFallback,
    /// v1.12 智能切换:某模型组的**全部凭据**均处于冷却/耗尽状态(smart-switch
    /// 编排器轮询或请求期冷却登记后汇总)。`from_credential` 装组 id
    /// (= 池名),`to_credential` 留空(下一个可用组由宿主/路由链决定)。
    ///
    /// 与 [`Self::SpecFallback`] 的区别:后者是请求期同回合内已完成的
    /// spec 切换,本变体是编排器的**前瞻信号** —— 宿主可据此把
    /// `[active].group` 持久化迁移到备用组、更新组列表的耗尽标记。
    GroupDrained,
}
