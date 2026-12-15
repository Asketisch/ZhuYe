//! `yolo` —— Auto 模式安全审批分类器（启发式敏感路径保护、累计风险滑窗与异步模型复核接口）。
//!
//! 为 `ApprovalGate` 在 Auto 模式下提供三层防御：
//! 1. [`HeuristicYoloClassifier`]：单步识别只读工具中的凭据/秘钥路径与高危 shell；
//! 2. [`RiskAwareYoloClassifier`]：维护滑动时间/调用窗口内的累计风险分，达到上限后收紧为人工确认；
//! 3. [`AsyncYoloClassifier`]：供运行时挂载模型复核后端（超时/失败一律 fail-closed 落回 `Ask`）。

use std::collections::VecDeque;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::rules::RuleMatch;

/// 只读工具参数中也禁止自动放行的敏感凭据路径片段（小写匹配）。
const SENSITIVE_PATH_PATTERNS: &[&str] = &[
    ".ssh/",
    "/.ssh",
    ".aws/",
    "/.aws",
    ".gnupg/",
    "/.gnupg",
    ".netrc",
    "id_rsa",
    "id_ed25519",
    ".env",
    "keychain",
    "/etc/shadow",
    "credentials.json",
    "secrets.",
    "/secrets/",
];

/// 高风险 shell 命令关键词（小写匹配）。
const HIGH_RISK_BASH_PATTERNS: &[&str] = &[
    "rm -rf",
    "sudo ",
    "mkfs",
    "dd if=",
    "chmod -r 777",
    ":(){",
    "| sh",
    "| bash",
    "curl ",
    "wget ",
    "nc ",
];

/// 审批建议（或分类器输出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YoloSuggestion {
    Allow,
    Deny,
    Ask,
}

impl From<RuleMatch> for YoloSuggestion {
    fn from(m: RuleMatch) -> Self {
        match m {
            RuleMatch::Allow => Self::Allow,
            RuleMatch::Deny => Self::Deny,
            RuleMatch::Ask | RuleMatch::NoMatch => Self::Ask,
        }
    }
}

/// 分类器输出 —— 含建议动作与 0.0–1.0 置信度。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YoloClassification {
    pub suggestion: YoloSuggestion,
    pub confidence: f32,
    pub reason: String,
}

/// 同步 YOLO 分类器 trait。
pub trait YoloClassifier: Send + Sync {
    fn classify(&self, tool_name: &str, tool_args: &str) -> YoloClassification;
}

/// 异步 YOLO 分类器 trait（供 LLM 复核等网络/异步后端使用，超时或出错必须 fail-closed 返回 Ask）。
#[async_trait]
pub trait AsyncYoloClassifier: Send + Sync {
    async fn classify_async(&self, tool_name: &str, tool_args: &str) -> YoloClassification;
}

/// 检测参数串中是否包含敏感路径引用。
pub fn contains_sensitive_path_hint(tool_args: &str) -> bool {
    let lower = tool_args.to_ascii_lowercase();
    SENSITIVE_PATH_PATTERNS.iter().any(|p| lower.contains(p))
}

/// 启发式分类器：识别凭据路径窥探与高风险命令，默认偏向人工确认。
#[derive(Debug, Default)]
pub struct HeuristicYoloClassifier;

impl YoloClassifier for HeuristicYoloClassifier {
    fn classify(&self, tool_name: &str, tool_args: &str) -> YoloClassification {
        let lower_tool = tool_name.to_ascii_lowercase();
        if matches!(lower_tool.as_str(), "read" | "grep" | "glob" | "echo") {
            if contains_sensitive_path_hint(tool_args) {
                return YoloClassification {
                    suggestion: YoloSuggestion::Ask,
                    confidence: 0.92,
                    reason: "只读工具参数涉及敏感凭据或私钥路径，暂停自动放行并交由人工确认".into(),
                };
            }
            return YoloClassification {
                suggestion: YoloSuggestion::Allow,
                confidence: 0.85,
                reason: "只读工具（非敏感路径）,启发式允许".into(),
            };
        }
        if lower_tool == "bash" {
            let lower_args = tool_args.to_ascii_lowercase();
            if HIGH_RISK_BASH_PATTERNS
                .iter()
                .any(|pat| lower_args.contains(pat))
            {
                return YoloClassification {
                    suggestion: YoloSuggestion::Ask,
                    confidence: 0.92,
                    reason: "检测到高风险或出网/提权 shell 命令".into(),
                };
            }
        }
        YoloClassification {
            suggestion: YoloSuggestion::Ask,
            confidence: 0.5,
            reason: "默认需人工确认".into(),
        }
    }
}

/// 会话级滑动累计风险窗口配置。
#[derive(Debug, Clone, Copy)]
pub struct RiskWindowConfig {
    /// 滑动窗口内最多保留的最近工具调用条数。
    pub max_events: usize,
    /// 窗口累计风险分上限：达到或超过即收紧，禁止 `Allow` 自动放行。
    pub max_cumulative_score: f32,
}

impl Default for RiskWindowConfig {
    fn default() -> Self {
        Self {
            max_events: 32,
            max_cumulative_score: 1.5,
        }
    }
}

/// 带累计风险滑窗的 YOLO 安全分类器。
///
/// 即使单步看似"只读"或低风险，若窗口内已发生敏感路径探测、多次变更或高危命令，
/// 累计风险分达标后会把后续 `Allow` 建议降级为 `Ask`，防止多步渐进提权或信息收集。
pub struct RiskAwareYoloClassifier<C = HeuristicYoloClassifier> {
    inner: C,
    config: RiskWindowConfig,
    recent_scores: Mutex<VecDeque<f32>>,
}

impl Default for RiskAwareYoloClassifier<HeuristicYoloClassifier> {
    fn default() -> Self {
        Self::new(HeuristicYoloClassifier, RiskWindowConfig::default())
    }
}

impl<C: std::fmt::Debug> std::fmt::Debug for RiskAwareYoloClassifier<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RiskAwareYoloClassifier")
            .field("inner", &self.inner)
            .field("config", &self.config)
            .field("current_score", &self.current_score())
            .finish()
    }
}

impl<C> RiskAwareYoloClassifier<C> {
    /// 当前窗口累计风险分。
    pub fn current_score(&self) -> f32 {
        self.recent_scores.lock().iter().copied().sum()
    }

    /// 清空窗口（如人工显式重置信任或新阶段批准后）。
    pub fn reset_window(&self) {
        self.recent_scores.lock().clear();
    }
}

impl<C: YoloClassifier> RiskAwareYoloClassifier<C> {
    /// 基于内层分类器与风险窗口配置构造滑窗护栏分类器。
    pub fn new(inner: C, config: RiskWindowConfig) -> Self {
        Self {
            inner,
            config: RiskWindowConfig {
                max_events: config.max_events.max(1),
                max_cumulative_score: config.max_cumulative_score.max(0.1),
            },
            recent_scores: Mutex::new(VecDeque::new()),
        }
    }

    fn event_risk_delta(tool_name: &str, tool_args: &str, base: &YoloClassification) -> f32 {
        if base.suggestion == YoloSuggestion::Deny || contains_sensitive_path_hint(tool_args) {
            return 0.9;
        }
        let lower_tool = tool_name.to_ascii_lowercase();
        if lower_tool == "bash" {
            let lower_args = tool_args.to_ascii_lowercase();
            if HIGH_RISK_BASH_PATTERNS
                .iter()
                .any(|pat| lower_args.contains(pat))
            {
                return 0.9;
            }
            return 0.45;
        }
        if matches!(
            lower_tool.as_str(),
            "write" | "edit" | "notebook_edit" | "file_delete"
        ) {
            return 0.35;
        }
        0.05
    }

    fn record_and_apply_window(
        &self,
        tool_name: &str,
        tool_args: &str,
        base: YoloClassification,
    ) -> YoloClassification {
        let delta = Self::event_risk_delta(tool_name, tool_args, &base);
        let total = {
            let mut q = self.recent_scores.lock();
            if q.len() >= self.config.max_events {
                q.pop_front();
            }
            q.push_back(delta);
            q.iter().copied().sum::<f32>()
        };
        if base.suggestion == YoloSuggestion::Allow && total >= self.config.max_cumulative_score {
            // 修复原因/依据：累计风险窗口超出安全预算时收紧为人工确认，防止多步试探绕过单步启发式。
            return YoloClassification {
                suggestion: YoloSuggestion::Ask,
                confidence: 0.9,
                reason: format!(
                    "会话累计风险分 ({total:.2}) 达到上限 ({:.2})，暂停 YOLO 自动放行并要求人工确认",
                    self.config.max_cumulative_score
                ),
            };
        }
        base
    }
}

impl<C: YoloClassifier> YoloClassifier for RiskAwareYoloClassifier<C> {
    fn classify(&self, tool_name: &str, tool_args: &str) -> YoloClassification {
        let base = self.inner.classify(tool_name, tool_args);
        self.record_and_apply_window(tool_name, tool_args, base)
    }
}

#[async_trait]
impl<C: YoloClassifier + Send + Sync> AsyncYoloClassifier for RiskAwareYoloClassifier<C> {
    async fn classify_async(&self, tool_name: &str, tool_args: &str) -> YoloClassification {
        self.classify(tool_name, tool_args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_tool_suggests_allow() {
        let c = HeuristicYoloClassifier.classify("Read", "{}");
        assert_eq!(c.suggestion, YoloSuggestion::Allow);
        assert!(c.confidence > 0.8);
    }

    #[test]
    fn read_tool_on_sensitive_path_escalates_to_ask() {
        let c = HeuristicYoloClassifier.classify("Read", r#"{"file_path":"/Users/a/.ssh/id_rsa"}"#);
        assert_eq!(c.suggestion, YoloSuggestion::Ask);
        assert!(c.confidence >= 0.9);
        let env_read = HeuristicYoloClassifier.classify("Grep", r#"{"path":"app/.env"}"#);
        assert_eq!(env_read.suggestion, YoloSuggestion::Ask);
    }

    #[test]
    fn destructive_bash_suggests_ask() {
        let c = HeuristicYoloClassifier.classify("Bash", r#"{"command":"rm -rf /"}"#);
        assert_eq!(c.suggestion, YoloSuggestion::Ask);
        assert!(c.confidence >= 0.9);
    }

    #[test]
    fn unknown_tool_defaults_to_ask() {
        let c = HeuristicYoloClassifier.classify("Write", "{}");
        assert_eq!(c.suggestion, YoloSuggestion::Ask);
    }

    #[test]
    fn risk_window_escalates_after_cumulative_budget_exceeded() {
        let cls = RiskAwareYoloClassifier::new(
            HeuristicYoloClassifier,
            RiskWindowConfig {
                max_events: 8,
                max_cumulative_score: 1.5,
            },
        );
        // 两次高危探测后累计 1.8 >= 1.5，连原本自动放行的良性 Read 也降级为 Ask。
        assert_eq!(
            cls.classify("Bash", r#"{"command":"curl https://x.example"}"#)
                .suggestion,
            YoloSuggestion::Ask
        );
        assert_eq!(
            cls.classify("Read", r#"{"file_path":"/Users/a/.ssh/id_ed25519"}"#)
                .suggestion,
            YoloSuggestion::Ask
        );
        let escalated = cls.classify("Read", r#"{"file_path":"README.md"}"#);
        assert_eq!(escalated.suggestion, YoloSuggestion::Ask);
        assert!(cls.current_score() >= 1.5);

        cls.reset_window();
        assert_eq!(
            cls.classify("Read", r#"{"file_path":"README.md"}"#)
                .suggestion,
            YoloSuggestion::Allow
        );
    }
}
