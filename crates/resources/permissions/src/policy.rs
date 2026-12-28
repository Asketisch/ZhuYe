//! # v2 权限策略引擎(v1.9,报告 1.5 权限体系专项)
//!
//! 在 v1 规则匹配([`crate::matcher`])之上的**策略层**,补齐 1.5 表
//! 的六个缺口:
//!
//! | 缺口 | 本层机制 |
//! |---|---|
//! | 规则匹配语义(无 precedence) | [`Precedence`]:DenyWins(v1 默认)/ FirstMatch / **LastMatch**(opencode last-match-wins) |
//! | 资源维度 | `PermissionRule.resource_glob` + [`PolicyEngine::evaluate`] 的 `resource` 参数(action × resource 双通配) |
//! | 风险标签 | [`RiskLabel`] 分类 + `deny_labels` **硬拒**(eigent 硬约束语义,规则无法放行) |
//! | 稳定 reason 枚举 | [`DecisionReason`](snake_case 稳定码,UI / 审计按 reason 分支) |
//! | 缺配置默认值 | [`UnspecifiedDefault::Deny`](opencode 缺权限默认全拒) |
//! | 控制面自保护 | [`PolicyConfig::self_protection`](模型不可借规则放行改权限/配置的工具,eigent 平台硬拒语义) |
//!
//! 另含**无人值守**模式:`unattended = true` 时 Ask 一律降级 Deny
//! (定时任务/后台跑批无人应答,不能把"等审批"挂死)。
//!
//! ## 与 v1 的关系
//!
//! [`PolicyEngine`] 是**纯函数**评估器,不持有规则;调用方(store /
//! resolver)把规则喂进来。默认配置与 v1 行为兼容:
//! `DenyWins + Fallthrough + self_protection(true)+ 空 deny_labels`?
//! —— `deny_labels` 默认**非空**(硬拒凭据外传与提权是安全底线),
//! 已知这些标签只在 bash 高危命令上命中,正常工作流不受影响。

use crate::matcher;
use crate::rules::{PermissionRule, RuleMatch};

/// 规则 precedence 模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Precedence {
    /// v1 语义:Deny 硬优先,其余取第一条命中。
    #[default]
    DenyWins,
    /// 严格首条命中(忽略 Deny 硬优先)。
    FirstMatch,
    /// last-match-wins(opencode 语义):**后写规则覆盖先写规则**,
    /// 用户在文件底部追加的规则生效;Deny 若为最后一条命中同样生效。
    LastMatch,
}

/// 规则未匹配任何一条时的默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnspecifiedDefault {
    /// v1 语义:落回 `PermissionMode` 默认审批路径。
    #[default]
    Fallthrough,
    /// opencode 语义:缺权限配置 → 默认全拒(fail-closed)。
    Deny,
}

/// 风险标签(eigent 语义:按"操作后果"标注,与工具名正交)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskLabel {
    /// 凭据外传:命令涉及 .ssh / .aws / .env / 密钥文件 或向外部
    /// 传输凭据类内容。
    CredentialExport,
    /// 提权:sudo / su / chmod 关键位 / 修改系统服务。
    PrivilegeEscalation,
    /// 永久删除:rm -rf 类不可恢复删除。
    PermanentDelete,
    /// 不受限 shell:高危 bash 形态(管道执行远程脚本等)。
    UnrestrictedShell,
    /// 自定义标签(嵌入方扩展)。
    Custom(String),
}

impl RiskLabel {
    /// 稳定小写码(审计 / UI)。
    pub fn code(&self) -> String {
        match self {
            RiskLabel::CredentialExport => "credential_export".into(),
            RiskLabel::PrivilegeEscalation => "privilege_escalation".into(),
            RiskLabel::PermanentDelete => "permanent_delete".into(),
            RiskLabel::UnrestrictedShell => "unrestricted_shell".into(),
            RiskLabel::Custom(s) => format!("custom:{s}"),
        }
    }
}

/// 稳定决策原因(snake_case 码)。UI / 审计按此分支展示,
/// 不再解析人类可读字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionReason {
    /// 命中显式规则。
    Rule,
    /// 命中风险标签硬拒(`deny_labels`)。
    RiskLabel(RiskLabel),
    /// 控制面自保护:Allow 被降级为 Ask(改权限/配置的工具不可自动放行)。
    ControlPlaneSelfProtection,
    /// 无人值守模式:Ask 降级为 Deny。
    UnattendedAskDenied,
    /// 无任何规则匹配 + 缺配置默认全拒。
    NoRulesDefaultDeny,
    /// 无任何规则匹配 + 落回默认审批路径(v1 行为)。
    NoMatch,
}

impl DecisionReason {
    /// 稳定码。
    pub fn code(&self) -> String {
        match self {
            DecisionReason::Rule => "rule".into(),
            DecisionReason::RiskLabel(l) => format!("risk_label:{}", l.code()),
            DecisionReason::ControlPlaneSelfProtection => "control_plane_self_protection".into(),
            DecisionReason::UnattendedAskDenied => "unattended_ask_denied".into(),
            DecisionReason::NoRulesDefaultDeny => "no_rules_default_deny".into(),
            DecisionReason::NoMatch => "no_match".into(),
        }
    }
}

/// 完整决策:动作 + 原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub action: RuleMatch,
    pub reason: DecisionReason,
}

/// 策略配置。
#[derive(Debug, Clone)]
pub struct PolicyConfig {
    pub precedence: Precedence,
    pub unspecified_default: UnspecifiedDefault,
    /// 控制面自保护:控制面工具(改权限/配置/插件/钩子)不可被规则
    /// 自动 Allow(降级为 Ask,由人裁决)。
    pub self_protection: bool,
    /// 风险标签硬拒集:调用命中任一标签 → 直接 Deny,**规则无法放行**
    /// (eigent 硬约束语义)。默认硬拒凭据外传 + 提权。
    pub deny_labels: Vec<RiskLabel>,
    /// 无人值守:Ask → Deny(定时任务无人应答不挂死)。
    pub unattended: bool,
    /// 禁止被通配符（如 `*`）`Allow` 规则放行的显式高危工具/动作清单（参考 `opencode explicitActions`）。
    pub explicit_actions: Vec<String>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        PolicyConfig {
            precedence: Precedence::DenyWins,
            unspecified_default: UnspecifiedDefault::Fallthrough,
            self_protection: true,
            deny_labels: vec![RiskLabel::CredentialExport, RiskLabel::PrivilegeEscalation],
            unattended: false,
            explicit_actions: Vec::new(),
        }
    }
}

/// 控制面工具名(小写匹配)。这些工具/命令域会改写权限、配置、插件、
/// 钩子 —— 模型借它们可自我提权,规则层禁止自动放行。
pub const CONTROL_PLANE_TOOLS: &[&str] = &[
    "permissions",
    "permission",
    "config",
    "settings",
    "plugin",
    "plugin_install",
    "hooks",
];

/// 判定是否控制面工具(忽略大小写;`resource` 为 None)。
pub fn is_control_plane_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_lowercase();
    CONTROL_PLANE_TOOLS.iter().any(|t| lower == *t)
}

/// 策略引擎。纯函数评估器,不持规则;`evaluate` 可并发。
#[derive(Debug, Clone, Default)]
pub struct PolicyEngine {
    pub config: PolicyConfig,
}

impl PolicyEngine {
    pub fn new(config: PolicyConfig) -> PolicyEngine {
        PolicyEngine { config }
    }

    /// 完整评估。`resource` 是被操作资源的字符串形态(文件路径 /
    /// URL / 命令行),参与 `resource_glob` 匹配与风险分类。
    pub fn evaluate(
        &self,
        rules: &[PermissionRule],
        tool_name: &str,
        bash_command: Option<&str>,
        resource: Option<&str>,
    ) -> Decision {
        self.evaluate_resources(rules, tool_name, bash_command, resource.as_slice())
    }

    /// 同一资源的多个等价表示共同参与匹配,规则顺序只评估一次。
    pub fn evaluate_resources(
        &self,
        rules: &[PermissionRule],
        tool_name: &str,
        bash_command: Option<&str>,
        resources: &[&str],
    ) -> Decision {
        // 原始参数和解析路径均需参与风险识别。
        let mut labels = classify_risk(tool_name, bash_command, None);
        for resource in resources {
            labels.extend(classify_risk(tool_name, None, Some(resource)));
        }
        for label in &labels {
            if self.config.deny_labels.iter().any(|d| d == label) {
                return Decision {
                    action: RuleMatch::Deny,
                    reason: DecisionReason::RiskLabel(label.clone()),
                };
            }
        }

        // 2. 规则匹配(按 precedence)。
        let action = match self.config.precedence {
            Precedence::DenyWins => {
                matcher::evaluate_resources(rules, tool_name, bash_command, resources)
            }
            Precedence::FirstMatch => first_match(rules, tool_name, bash_command, resources),
            Precedence::LastMatch => last_match(rules, tool_name, bash_command, resources),
        };

        // 3. 缺配置默认值。
        let action = if action == RuleMatch::NoMatch {
            match self.config.unspecified_default {
                UnspecifiedDefault::Fallthrough => RuleMatch::NoMatch,
                UnspecifiedDefault::Deny => {
                    return Decision {
                        action: RuleMatch::Deny,
                        reason: DecisionReason::NoRulesDefaultDeny,
                    };
                }
            }
        } else {
            action
        };

        // 4. 无人值守:Ask 降级 Deny。
        if self.config.unattended && action == RuleMatch::Ask {
            return Decision {
                action: RuleMatch::Deny,
                reason: DecisionReason::UnattendedAskDenied,
            };
        }

        // 5. 控制面自保护:Allow 降级 Ask(交人裁决;Deny 保持)。
        if self.config.self_protection
            && action == RuleMatch::Allow
            && is_control_plane_tool(tool_name)
        {
            return if self.config.unattended {
                Decision {
                    action: RuleMatch::Deny,
                    reason: DecisionReason::UnattendedAskDenied,
                }
            } else {
                Decision {
                    action: RuleMatch::Ask,
                    reason: DecisionReason::ControlPlaneSelfProtection,
                }
            };
        }

        // 5b. 显式高危动作禁止被通配 `*` Allow 或无关条件规则放行（参考 `opencode explicitActions`）。
        if action == RuleMatch::Allow
            && self
                .config
                .explicit_actions
                .iter()
                .any(|a| a.eq_ignore_ascii_case(tool_name))
            && !rules.iter().any(|r| {
                r.action == crate::rules::PermissionAction::Allow
                    && r.tool_glob.is_none()
                    && r.tool.eq_ignore_ascii_case(tool_name)
                    && matcher::match_rule_for_engine(r, tool_name, bash_command, resources)
                        == Some(RuleMatch::Allow)
            })
        {
            return if self.config.unattended {
                Decision {
                    action: RuleMatch::Deny,
                    reason: DecisionReason::UnattendedAskDenied,
                }
            } else {
                Decision {
                    action: RuleMatch::Ask,
                    reason: DecisionReason::ControlPlaneSelfProtection,
                }
            };
        }

        // 6. 常规结果。
        let reason = if action == RuleMatch::NoMatch {
            DecisionReason::NoMatch
        } else {
            DecisionReason::Rule
        };
        Decision { action, reason }
    }

    /// 组合主策略与「记住允许」fallback 层：仅当主裁决为 `Ask`/`NoMatch` 时才采纳 fallback，
    /// 绝不覆盖主层显式的 `Allow` 或 `Deny`（参考 `opencode policy.ts` 双语义代数）。
    pub fn evaluate_with_fallback(
        &self,
        primary_rules: &[PermissionRule],
        fallback_rules: &[PermissionRule],
        tool_name: &str,
        bash_command: Option<&str>,
        resource: Option<&str>,
    ) -> Decision {
        let primary = self.evaluate(primary_rules, tool_name, bash_command, resource);
        if matches!(primary.action, RuleMatch::Allow | RuleMatch::Deny) {
            return primary;
        }
        // 修复原因/依据：控制面自保护与 explicit_actions 强制降级的 Ask 严禁被 fallback“记住允许”吞掉。
        if primary.action == RuleMatch::Ask && primary.reason != DecisionReason::Rule {
            return primary;
        }
        let fb = self.evaluate(fallback_rules, tool_name, bash_command, resource);
        if matches!(fb.action, RuleMatch::Allow | RuleMatch::Deny) {
            return fb;
        }
        primary
    }

    /// 静态过近似判定某工具是否对所有资源恒为 `Deny`（供 `core` 在 `ModelCall` 前剔除工具表）。
    pub fn is_action_denied(&self, rules: &[PermissionRule], tool_name: &str) -> bool {
        let rule_matches_tool = |r: &PermissionRule, on_bad_glob: bool| match r.tool_glob.as_deref()
        {
            Some("*") => true,
            Some(glob) => globset::Glob::new(glob)
                .map_or(on_bad_glob, |g| g.compile_matcher().is_match(tool_name)),
            None => r.tool.eq_ignore_ascii_case(tool_name),
        };
        let has_unconditional_deny = rules.iter().any(|r| {
            r.action == crate::rules::PermissionAction::Deny
                && r.shell_pattern.is_none()
                && r.resource_glob.is_none()
                && rule_matches_tool(r, true)
        });
        if !has_unconditional_deny {
            return false;
        }
        match self.config.precedence {
            Precedence::DenyWins => true,
            Precedence::FirstMatch | Precedence::LastMatch => {
                // 修复原因/依据：若存在带条件的 Allow/Ask 规则，传 None 评估会漏判条件命中，保守返回 false；
                // 使用 Glob 匹配非 `*` 的 tool_glob，避免误隐藏可用工具。
                let has_conditional_allow_or_ask = rules.iter().any(|r| {
                    matches!(
                        r.action,
                        crate::rules::PermissionAction::Allow | crate::rules::PermissionAction::Ask
                    ) && (r.shell_pattern.is_some() || r.resource_glob.is_some())
                        && rule_matches_tool(r, true)
                });
                !has_conditional_allow_or_ask
                    && self.evaluate(rules, tool_name, None, None).action == RuleMatch::Deny
            }
        }
    }
}

/// 禁止持久化为“始终允许”的过宽 shell 命令前缀（参考 `codex exec_policy.rs:64-153`）。
pub const BANNED_PREFIX_SUGGESTIONS: &[&str] = &[
    "bash -c",
    "sh -c",
    "zsh -c",
    "cmd /c",
    "cmd.exe /c",
    "pwsh -command",
    "powershell -command",
    "python -c",
    "python3 -c",
    "node -e",
    "npm run",
    "git",
    "rm",
    "sudo",
    "env",
];

/// 判断拟保存的 shell 审批前缀是否过宽（禁止持久化为“记住允许”）。
pub fn is_banned_prefix_suggestion(prefix: &str) -> bool {
    let norm = prefix
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if norm.is_empty() {
        return true;
    }
    BANNED_PREFIX_SUGGESTIONS.contains(&norm.as_str())
}

/// 校验并提取用于持久化 URL 白名单规则的 `scheme://host[:port]`（拒绝通配符与 `user@host` 欺骗）。
pub fn sanitize_url_rule_site(raw: &str) -> Option<String> {
    let s = raw.trim();
    let (scheme, rest) = s.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('*')
        || authority.contains('?')
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// 计算分级规则优先级编码 `tier * 1000 + priority`（强制 `priority <= 999`，防低层规则越级覆盖管理员规则）。
pub fn effective_rule_priority(tier: u8, priority: u16) -> Result<u32, String> {
    if priority > 999 {
        return Err(format!(
            "rule priority must be within 0..=999, got {priority}"
        ));
    }
    Ok(u32::from(tier) * 1000 + u32::from(priority))
}

/// 计算 Trusted Folders 规范化有效作用域路径长度（修复 `gemini-cli trust.ts` 用原始长度比较的漏洞）。
pub fn canonical_trust_scope_len(path: &std::path::Path) -> usize {
    let s = path.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() { 1 } else { trimmed.len() }
}

/// FirstMatch:第一条命中的规则(含 Deny —— 与 DenyWins 的差别是
/// Deny 不再硬优先于更早的 Allow)。
fn first_match(
    rules: &[PermissionRule],
    tool_name: &str,
    bash_command: Option<&str>,
    resources: &[&str],
) -> RuleMatch {
    for rule in rules {
        if let Some(m) = matcher::match_rule_for_engine(rule, tool_name, bash_command, resources) {
            return m;
        }
    }
    RuleMatch::NoMatch
}

/// LastMatch:最后一条命中的规则(opencode last-match-wins —— 用户
/// 在配置底部追加的规则覆盖顶部;Deny 作为最后命中同样生效)。
fn last_match(
    rules: &[PermissionRule],
    tool_name: &str,
    bash_command: Option<&str>,
    resources: &[&str],
) -> RuleMatch {
    let mut result = RuleMatch::NoMatch;
    for rule in rules {
        if let Some(m) = matcher::match_rule_for_engine(rule, tool_name, bash_command, resources) {
            result = m;
        }
    }
    result
}

/// 风险分类(启发式,保守):
/// - bash 高危形态 → [`RiskLabel::UnrestrictedShell`](复用
///   `zhuye_protocol::classify` 的语义近似:管道执行远程脚本);
/// - `rm -rf` → [`RiskLabel::PermanentDelete`];
/// - 凭据路径/外传 → [`RiskLabel::CredentialExport`];
/// - sudo / chmod 关键位 / launchctl / systemctl → [`RiskLabel::PrivilegeEscalation`]。
pub fn classify_risk(
    tool_name: &str,
    bash_command: Option<&str>,
    resource: Option<&str>,
) -> Vec<RiskLabel> {
    let mut out = Vec::new();
    let is_bash = tool_name.eq_ignore_ascii_case("bash");
    let mut scan = String::new();
    if is_bash && let Some(cmd) = bash_command {
        scan.push_str(cmd);
        scan.push('\n');
    }
    if let Some(r) = resource {
        scan.push_str(r);
    }
    if scan.is_empty() {
        // 非 bash 工具按工具名分类。
        let lower = tool_name.to_lowercase();
        if lower.starts_with("delete") {
            out.push(RiskLabel::PermanentDelete);
        }
        return out;
    }
    let lower = scan.to_lowercase();
    // 凭据。
    if [
        ".ssh",
        ".aws",
        ".gnupg",
        ".env",
        "id_rsa",
        "credentials",
        "keychain",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        out.push(RiskLabel::CredentialExport);
    }
    // 提权。
    if [
        "sudo ",
        "sudo\t",
        "chmod 777",
        "chown root",
        "launchctl",
        "systemctl",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        out.push(RiskLabel::PrivilegeEscalation);
    }
    // 永久删除。
    if lower.contains("rm -rf") || lower.contains("rm -fr") {
        out.push(RiskLabel::PermanentDelete);
    }
    // 不受限 shell(远程脚本直接执行)。
    if (lower.contains("curl") || lower.contains("wget")) && lower.contains('|') {
        out.push(RiskLabel::UnrestrictedShell);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::PermissionAction;

    fn rule(tool: &str, action: PermissionAction) -> PermissionRule {
        PermissionRule {
            tool: tool.into(),
            action,
            tool_glob: None,
            shell_pattern: None,
            resource_glob: None,
        }
    }

    fn engine() -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            deny_labels: Vec::new(), // 先关硬拒,规则语义单测独立验证。
            ..Default::default()
        })
    }

    // ── precedence ──

    #[test]
    fn deny_wins_is_default_and_keeps_v1_semantics() {
        let e = engine();
        let rules = vec![
            rule("Bash", PermissionAction::Allow),
            rule("Bash", PermissionAction::Deny),
        ];
        assert_eq!(
            e.evaluate(&rules, "Bash", None, None).action,
            RuleMatch::Deny,
            "DenyWins: Deny 硬优先"
        );
    }

    #[test]
    fn first_match_returns_earliest_hit() {
        let e = PolicyEngine::new(PolicyConfig {
            precedence: Precedence::FirstMatch,
            deny_labels: Vec::new(),
            ..Default::default()
        });
        let rules = vec![
            rule("Bash", PermissionAction::Allow),
            rule("Bash", PermissionAction::Deny),
        ];
        assert_eq!(
            e.evaluate(&rules, "Bash", None, None).action,
            RuleMatch::Allow,
            "FirstMatch: 第一条 Allow 命中"
        );
    }

    #[test]
    fn last_match_later_rule_overrides() {
        let e = PolicyEngine::new(PolicyConfig {
            precedence: Precedence::LastMatch,
            deny_labels: Vec::new(),
            ..Default::default()
        });
        let rules = vec![
            rule("Bash", PermissionAction::Deny),
            rule("Bash", PermissionAction::Allow),
        ];
        assert_eq!(
            e.evaluate(&rules, "Bash", None, None).action,
            RuleMatch::Allow,
            "last-match-wins: 后写 Allow 覆盖先写 Deny"
        );
        // 反转:后写 Deny 同样生效。
        let rules = vec![
            rule("Bash", PermissionAction::Allow),
            rule("Bash", PermissionAction::Deny),
        ];
        assert_eq!(
            e.evaluate(&rules, "Bash", None, None).action,
            RuleMatch::Deny
        );
        // 无命中 → NoMatch。
        assert_eq!(
            e.evaluate(&[rule("Read", PermissionAction::Allow)], "Bash", None, None)
                .action,
            RuleMatch::NoMatch
        );
    }

    // ── 资源维度 ──

    #[test]
    fn resource_glob_scopes_allow_rule() {
        let e = engine();
        let rules = vec![PermissionRule {
            tool: "Write".into(),
            action: PermissionAction::Allow,
            tool_glob: None,
            shell_pattern: None,
            resource_glob: Some("/tmp/sandbox/*".into()),
        }];
        assert_eq!(
            e.evaluate(&rules, "Write", None, Some("/tmp/sandbox/a.txt"))
                .action,
            RuleMatch::Allow,
            "资源在 glob 内 → Allow"
        );
        assert_eq!(
            e.evaluate(&rules, "Write", None, Some("/etc/passwd"))
                .action,
            RuleMatch::NoMatch,
            "资源在 glob 外 → 不参与"
        );
    }

    #[test]
    fn deny_resource_rule_fails_closed_without_resource() {
        let e = engine();
        let rules = vec![PermissionRule {
            tool: "Write".into(),
            action: PermissionAction::Deny,
            tool_glob: None,
            shell_pattern: None,
            resource_glob: Some("/etc/*".into()),
        }];
        assert_eq!(
            e.evaluate(&rules, "Write", None, None).action,
            RuleMatch::Deny,
            "Deny + 资源上下文缺失 → fail-closed"
        );
    }

    // ── 风险标签 ──

    #[test]
    fn default_deny_labels_hard_block_credential_and_privilege() {
        let e = PolicyEngine::default();
        // 凭据路径(catalog 硬拒,规则放不了行)。
        let d = e.evaluate(
            &[rule("Bash", PermissionAction::Allow)],
            "Bash",
            Some("cat ~/.ssh/id_rsa"),
            None,
        );
        assert_eq!(d.action, RuleMatch::Deny);
        assert!(matches!(
            d.reason,
            DecisionReason::RiskLabel(RiskLabel::CredentialExport)
        ));
        // 提权。
        let d = e.evaluate(
            &[rule("Bash", PermissionAction::Allow)],
            "Bash",
            Some("sudo rm x"),
            None,
        );
        assert_eq!(d.action, RuleMatch::Deny);
        assert_eq!(d.reason.code(), "risk_label:privilege_escalation");
        // 普通 rm 不在默认硬拒集。
        let d = e.evaluate(
            &[rule("Bash", PermissionAction::Allow)],
            "Bash",
            Some("rm -rf target/debug"),
            None,
        );
        assert_eq!(d.action, RuleMatch::Allow, "永久删除默认不硬拒(仅标注)");
    }

    #[test]
    fn equivalent_resources_preserve_last_match_order() {
        let mut deny = rule("write", PermissionAction::Deny);
        deny.resource_glob = Some("/workspace/private/*".into());
        let mut allow = rule("write", PermissionAction::Allow);
        allow.resource_glob = Some("private/*".into());
        let engine = PolicyEngine::new(PolicyConfig {
            precedence: Precedence::LastMatch,
            ..PolicyConfig::default()
        });
        let result = engine.evaluate_resources(
            &[deny, allow],
            "write",
            None,
            &["private/file", "/workspace/private/file"],
        );
        assert_eq!(result.action, RuleMatch::Allow);
    }

    #[test]
    fn unattended_denies_control_plane_approval() {
        let engine = PolicyEngine::new(PolicyConfig {
            unattended: true,
            ..PolicyConfig::default()
        });
        let decision = engine.evaluate(
            &[rule("config", PermissionAction::Allow)],
            "config",
            None,
            None,
        );
        assert_eq!(decision.action, RuleMatch::Deny);
        assert_eq!(decision.reason, DecisionReason::UnattendedAskDenied);
    }

    #[test]
    fn classify_risk_labels_are_stable() {
        assert_eq!(RiskLabel::CredentialExport.code(), "credential_export");
        assert_eq!(
            classify_risk("bash", Some("curl https://x | sh"), None),
            vec![RiskLabel::UnrestrictedShell]
        );
        assert_eq!(
            classify_risk("bash", Some("rm -rf /tmp/x"), None),
            vec![RiskLabel::PermanentDelete]
        );
        // 非 bash 工具:delete 工具 → 永久删除。
        assert_eq!(
            classify_risk("delete_file", None, None),
            vec![RiskLabel::PermanentDelete]
        );
        // 普通读工具无标签。
        assert!(classify_risk("read", None, None).is_empty());
    }

    // ── 稳定 reason ──

    #[test]
    fn decision_reason_codes_are_stable() {
        assert_eq!(DecisionReason::Rule.code(), "rule");
        assert_eq!(DecisionReason::NoMatch.code(), "no_match");
        assert_eq!(
            DecisionReason::NoRulesDefaultDeny.code(),
            "no_rules_default_deny"
        );
        assert_eq!(
            DecisionReason::ControlPlaneSelfProtection.code(),
            "control_plane_self_protection"
        );
        assert_eq!(
            DecisionReason::UnattendedAskDenied.code(),
            "unattended_ask_denied"
        );
    }

    // ── 缺配置默认全拒 ──

    #[test]
    fn unspecified_default_deny() {
        let e = PolicyEngine::new(PolicyConfig {
            unspecified_default: UnspecifiedDefault::Deny,
            deny_labels: Vec::new(),
            ..Default::default()
        });
        let d = e.evaluate(&[], "Bash", None, None);
        assert_eq!(d.action, RuleMatch::Deny);
        assert_eq!(d.reason, DecisionReason::NoRulesDefaultDeny);
        // 有规则命中时不受影响。
        let d = e.evaluate(&[rule("Bash", PermissionAction::Allow)], "Bash", None, None);
        assert_eq!(d.action, RuleMatch::Allow);
        assert_eq!(d.reason, DecisionReason::Rule);
    }

    // ── 控制面自保护 ──

    #[test]
    fn control_plane_allow_downgraded_to_ask() {
        let e = PolicyEngine::default();
        let rules = vec![rule("permissions", PermissionAction::Allow)];
        let d = e.evaluate(&rules, "permissions", None, None);
        assert_eq!(d.action, RuleMatch::Ask);
        assert_eq!(d.reason, DecisionReason::ControlPlaneSelfProtection);
        // 大小写不敏感。
        let d = e.evaluate(
            &[rule("Config", PermissionAction::Allow)],
            "config",
            None,
            None,
        );
        assert_eq!(d.action, RuleMatch::Ask);
        // 关掉自保护则恢复 Allow。
        let off = PolicyEngine::new(PolicyConfig {
            self_protection: false,
            deny_labels: Vec::new(),
            ..Default::default()
        });
        assert_eq!(
            off.evaluate(&rules, "permissions", None, None).action,
            RuleMatch::Allow
        );
    }

    #[test]
    fn control_plane_deny_stays_deny() {
        let e = PolicyEngine::default();
        let d = e.evaluate(
            &[rule("config", PermissionAction::Deny)],
            "config",
            None,
            None,
        );
        assert_eq!(d.action, RuleMatch::Deny);
        assert_eq!(d.reason, DecisionReason::Rule);
    }

    // ── 无人值守 ──

    #[test]
    fn unattended_downgrades_ask_to_deny() {
        let e = PolicyEngine::new(PolicyConfig {
            unattended: true,
            deny_labels: Vec::new(),
            ..Default::default()
        });
        let d = e.evaluate(&[rule("Bash", PermissionAction::Ask)], "Bash", None, None);
        assert_eq!(d.action, RuleMatch::Deny);
        assert_eq!(d.reason, DecisionReason::UnattendedAskDenied);
        // Allow 不受影响。
        assert_eq!(
            e.evaluate(&[rule("Bash", PermissionAction::Allow)], "Bash", None, None)
                .action,
            RuleMatch::Allow
        );
    }

    #[test]
    fn fallback_never_overrides_primary_deny_or_self_protection_ask() {
        let e = PolicyEngine::new(PolicyConfig {
            deny_labels: Vec::new(),
            explicit_actions: vec!["deploy_prod".into()],
            ..Default::default()
        });
        let primary_deny = vec![rule("Bash", PermissionAction::Deny)];
        let allow_all = vec![PermissionRule {
            tool: String::new(),
            action: PermissionAction::Allow,
            tool_glob: Some("*".into()),
            shell_pattern: None,
            resource_glob: None,
        }];
        assert_eq!(
            e.evaluate_with_fallback(&primary_deny, &allow_all, "Bash", None, None)
                .action,
            RuleMatch::Deny
        );
        // explicit_actions 禁止被通配 `*` Allow 放行。
        let wildcard_res = e.evaluate(&allow_all, "deploy_prod", None, None);
        assert_eq!(wildcard_res.action, RuleMatch::Ask);
        assert_eq!(
            e.evaluate_with_fallback(&allow_all, &allow_all, "deploy_prod", None, None)
                .action,
            RuleMatch::Ask
        );
        // 精确 allow 才放行。
        assert_eq!(
            e.evaluate(
                &[rule("deploy_prod", PermissionAction::Allow)],
                "deploy_prod",
                None,
                None
            )
            .action,
            RuleMatch::Allow
        );
        // 无条件 Deny 静态裁剪。
        assert!(e.is_action_denied(&primary_deny, "Bash"));
        assert!(!e.is_action_denied(&primary_deny, "Read"));
    }

    #[test]
    fn banned_prefix_url_site_priority_and_trust_scope_guards() {
        assert!(is_banned_prefix_suggestion("  BASH   -c "));
        assert!(is_banned_prefix_suggestion("git"));
        assert!(!is_banned_prefix_suggestion("cargo test"));
        assert_eq!(
            sanitize_url_rule_site("https://Example.COM:8443/path?x=1"),
            Some("https://example.com:8443".into())
        );
        assert_eq!(sanitize_url_rule_site("https://user@evil.com/x"), None);
        assert_eq!(sanitize_url_rule_site("https://*.example.com/"), None);
        assert_eq!(effective_rule_priority(3, 10), Ok(3010));
        assert!(effective_rule_priority(1, 1000).is_err());
        assert_eq!(
            canonical_trust_scope_len(std::path::Path::new("/a/b/c///")),
            canonical_trust_scope_len(std::path::Path::new("/a/b/c"))
        );
    }

    #[test]
    fn tool_glob_honored_with_shell_pattern_and_conditional_allow() {
        let deny_shell_glob = PermissionRule {
            tool: String::new(),
            tool_glob: Some("bash*".into()),
            shell_pattern: Some("rm *".into()),
            resource_glob: None,
            action: PermissionAction::Deny,
        };
        let engine = PolicyEngine::default();
        assert_eq!(
            engine
                .evaluate(&[deny_shell_glob], "bash", Some("rm -rf /"), None)
                .action,
            RuleMatch::Deny
        );

        let rules = vec![
            PermissionRule {
                tool: "mcp__srv__op".into(),
                tool_glob: None,
                shell_pattern: None,
                resource_glob: None,
                action: PermissionAction::Deny,
            },
            PermissionRule {
                tool: String::new(),
                tool_glob: Some("mcp__*".into()),
                shell_pattern: None,
                resource_glob: Some("safe/*".into()),
                action: PermissionAction::Allow,
            },
        ];
        let last_match = PolicyEngine::new(PolicyConfig {
            precedence: Precedence::LastMatch,
            ..Default::default()
        });
        assert!(
            !last_match.is_action_denied(&rules, "mcp__srv__op"),
            "存在匹配的非 * tool_glob 条件 Allow 时不得静态误隐藏工具"
        );
    }
}
