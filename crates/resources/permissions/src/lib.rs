//! `permissions` —— 持久化工具权限规则 + 审批 resolver(v1.x S5a)。
//!
//! 三块组件,各司其职:
//!
//! - [`rules`]:纯数据结构 `PermissionRule { tool, action }` + `RuleMatch`
//!   枚举(Allow / Deny / Ask / NoMatch) + `evaluate(rules, tool)` 求值函数。
//!   不碰 IO,易测。
//! - [`store`]:trait `PermissionStore`(list / add / remove)+ 两个实现
//!   ——`FilePermissionStore` 走用户数据目录的 `permissions.toml`(TOML 格式,
//!   可手编辑 + `tracing` 友好);`InMemoryPermissionStore` 给测试用。
//! - [`resolver`]:trait `PermissionResolver::resolve(tool) -> RuleMatch` +
//!   `StorePermissionResolver` 实现,封装 store + 策略评估；规则列表
//!   无法读取时返回 `Deny`,避免拒绝规则因存储错误失效。
//!
//! v1.x 简化:
//! - ~~`tool` 字段精确匹配(无 glob)~~(P2 `permission-rules` 已补:
//!   `matcher` 模块支持 `tool_glob`(如 `Web*`)与 bash 专用
//!   `shell_pattern` 的上下文感知匹配);scope(session/user/project)
//!   留 v2。
//! - 没有 rule precedence 概念 —— 第一条匹配即返回(用户 add 的顺序
//!   隐式定 precedence)。
//! - 用户级数据目录优先取非空 `$ZHUYE_HOME`,否则使用 `$HOME/.zhuye`。
//!
//! ApprovalGate 集成点在 `tools::approval::ApprovalGate` —— 启动
//! 期把 `Arc<dyn PermissionResolver>` 灌进 gate,`ask_tool` 短路
//! Allow/Deny(详见 S5a.2 commit)。

pub mod command_semantics;
pub mod matcher;
pub mod policy;
/// F04:命令只读语义分类(由 `command_semantics` 统一承载)。
pub mod readonly;
pub mod resolver;
pub mod rules;
/// F12:live policy 热切换 / 一次性提权票据 / 子代理只读降级。
#[cfg(feature = "experimental")]
pub mod safety;
pub mod store;
pub mod yolo;

pub use command_semantics::{
    BashCommandClass, CommandSemantics, CommandVerdict, classify_command, classify_shell_access,
};
pub use matcher::{evaluate_full, evaluate_with_context};
pub use policy::{
    BANNED_PREFIX_SUGGESTIONS, Decision, DecisionReason, PolicyConfig, PolicyEngine, Precedence,
    RiskLabel, UnspecifiedDefault, canonical_trust_scope_len, effective_rule_priority,
    is_banned_prefix_suggestion, is_control_plane_tool, sanitize_url_rule_site,
};
pub use readonly::{AccessKind, classify_access};
pub use resolver::{PermissionResolver, StorePermissionResolver};
pub use rules::{PermissionAction, PermissionRule, RuleMatch, evaluate};
#[cfg(feature = "experimental")]
pub use safety::{EscalationTickets, LivePolicy, SubagentReadonly};
pub use store::{
    ChainedPermissionStore, FilePermissionStore, InMemoryPermissionStore, PermissionStore,
    PermissionsError,
};
pub use yolo::{
    AsyncYoloClassifier, HeuristicYoloClassifier, RiskAwareYoloClassifier, RiskWindowConfig,
    YoloClassification, YoloClassifier, YoloSuggestion, contains_sensitive_path_hint,
};
