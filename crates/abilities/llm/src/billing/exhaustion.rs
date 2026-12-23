//! 额度/余额耗尽错误分类 —— 从状态码与响应体识别「这个凭据用完了」。
//!
//! 背景:v1.12 智能切换(smart-switch)之前,4xx 一律 GiveUp(默认
//! 「请求写错才会 4xx」),429 一律 RateLimited(60s 短冷却)。但余额/
//! 配额类错误恰恰以 4xx(DeepSeek 402、聚合站 400 额度不足)和带耗尽
//! 文案的 429(OpenAI `insufficient_quota`、Google `RESOURCE_EXHAUSTED`)
//! 为主 —— 它们不是请求错误,是「凭据耗尽」,应长冷却 + failover 而非
//! 终止回合。
//!
//! 词表分两层:
//! - **强特征码**:厂商明确的错误码 / 错误短语,命中即判耗尽,优先级
//!   最高(429 + `RESOURCE_EXHAUSTED` 也在此识别,不受限流负向词影响);
//! - **模糊词**:中英余额/配额词,仅对 4xx(非 429)生效,且会被每分钟
//!   限流负向词一票否决(「too many requests」类文案是限流不是耗尽)。
//!
//! 词表来源:开源网关 magpie 的 vendor 错误分类词表(creditWords /
//! brokeWords / usedUpWords / quotaCodes)与各厂商公开错误码文档。
//! 上游单一来源:`core` 的 `classify_action` 与各 provider 的
//! 429 分流都复用本模块,不重复维护词表。

/// 耗尽的细分种类(事件 reason 标注与后续策略用;当前不影响冷却时长)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExhaustionKind {
    /// 钱包余额用尽(402 / insufficient_balance / 欠费类)—— 充值后恢复。
    Wallet,
    /// 套餐/配额窗口用尽(usage limit / RESOURCE_EXHAUSTED 类)—— 窗口重置后恢复。
    PlanWindow,
}

/// 每分钟限流负向词:命中则否决模糊词判定(强特征码不受影响)。
const RATE_LIMIT_NEGATIVE: &[&str] = &[
    "too many requests",
    "requests per minute",
    "per-minute",
    "throttl",
    "请求过于频繁",
    "每分钟",
    "限流",
];

/// 强特征码 → 种类:厂商明确的耗尽错误码 / 错误短语(小写匹配)。
const STRONG_CODES: &[(&str, ExhaustionKind)] = &[
    // —— 钱包余额类 ——
    ("insufficient_quota", ExhaustionKind::Wallet), // OpenAI:配额/余额用尽
    ("insufficient_balance", ExhaustionKind::Wallet), // DeepSeek 402
    ("credit_balance_too_low", ExhaustionKind::Wallet), // Anthropic
    ("credit_balance_exhausted", ExhaustionKind::Wallet),
    ("exceeded your current quota", ExhaustionKind::Wallet), // OpenAI 文案
    ("arrears", ExhaustionKind::Wallet),                     // 火山方舟欠费
    ("欠费", ExhaustionKind::Wallet),
    ("余额不足", ExhaustionKind::Wallet),
    ("余额已用尽", ExhaustionKind::Wallet),
    ("余额用尽", ExhaustionKind::Wallet),
    ("请充值", ExhaustionKind::Wallet),
    // —— 套餐 / 配额窗口类 ——
    ("resource_exhausted", ExhaustionKind::PlanWindow), // Google 429(JSON status 字段)
    ("resource has been exhausted", ExhaustionKind::PlanWindow), // Google 429(人类可读文案)
    ("usage_limit_reached", ExhaustionKind::PlanWindow), // Anthropic 订阅
    ("quota_exceeded", ExhaustionKind::PlanWindow),
    ("quota exhausted", ExhaustionKind::PlanWindow),
    ("usage limit", ExhaustionKind::PlanWindow), // Claude 订阅 usage limit
    ("额度已用完", ExhaustionKind::PlanWindow),
    ("额度用尽", ExhaustionKind::PlanWindow),
    ("配额已用尽", ExhaustionKind::PlanWindow),
    ("配额超限", ExhaustionKind::PlanWindow),
    ("套餐用量已达上限", ExhaustionKind::PlanWindow),
    ("限额已用完", ExhaustionKind::PlanWindow),
    ("用量已达上限", ExhaustionKind::PlanWindow),
];

/// 模糊词 → 种类:仅对 4xx(非 429)生效,被限流负向词一票否决。
const FUZZY_WORDS: &[(&str, ExhaustionKind)] = &[
    ("insufficient funds", ExhaustionKind::Wallet),
    ("insufficient credit", ExhaustionKind::Wallet),
    ("insufficient credits", ExhaustionKind::Wallet),
    ("余额", ExhaustionKind::Wallet),
    ("充值", ExhaustionKind::Wallet),
    ("额度", ExhaustionKind::PlanWindow),
    ("配额", ExhaustionKind::PlanWindow),
];

/// 从 HTTP 状态码 + 响应体识别「额度/余额耗尽」。
///
/// - `402` Payment Required:余额语义的专属状态码,不看 body 直接判定;
/// - 强特征码:任意状态码(含 429)命中即判耗尽;
/// - 模糊词:仅 4xx(非 429)参与,限流文案一票否决;
/// - 其余(纯 429 限流、无耗尽词的 4xx)→ `None`。
pub fn classify_exhaustion(status: u16, message: &str) -> Option<ExhaustionKind> {
    if status == 402 {
        return Some(ExhaustionKind::Wallet);
    }
    let m = message.to_lowercase();
    if let Some((_, kind)) = STRONG_CODES.iter().find(|(w, _)| m.contains(w)) {
        return Some(*kind);
    }
    // 模糊词只对 4xx 生效:429 没有强特征码就是纯限流(「limit reached」
    // 类字样在 429 下歧义太大,宁短冷却勿误长冷却);5xx/其他状态不判。
    if status == 429 || !(400..500).contains(&status) {
        return None;
    }
    if RATE_LIMIT_NEGATIVE.iter().any(|w| m.contains(w)) {
        return None;
    }
    FUZZY_WORDS
        .iter()
        .find(|(w, _)| m.contains(w))
        .map(|(_, kind)| *kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 402 一律钱包耗尽,无需看 body。
    #[test]
    fn status_402_is_wallet() {
        assert_eq!(
            classify_exhaustion(402, "any body"),
            Some(ExhaustionKind::Wallet)
        );
        assert_eq!(classify_exhaustion(402, ""), Some(ExhaustionKind::Wallet));
    }

    /// 强特征码:各厂商错误码在任意状态码下命中(含 429)。
    #[test]
    fn strong_codes_match_across_statuses() {
        // OpenAI 429 + insufficient_quota → 钱包耗尽(不被限流判定吞掉)。
        assert_eq!(
            classify_exhaustion(
                429,
                r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#
            ),
            Some(ExhaustionKind::Wallet)
        );
        // Google 429 + RESOURCE_EXHAUSTED → 套餐窗口耗尽。
        assert_eq!(
            classify_exhaustion(429, "Resource has been exhausted (e.g. check quota)"),
            Some(ExhaustionKind::PlanWindow)
        );
        // DeepSeek 402 body / Anthropic credit 类。
        assert_eq!(
            classify_exhaustion(403, r#"{"error":{"code":"credit_balance_too_low"}}"#),
            Some(ExhaustionKind::Wallet)
        );
        // Anthropic 订阅 usage limit。
        assert_eq!(
            classify_exhaustion(429, "You have reached your usage limit"),
            Some(ExhaustionKind::PlanWindow)
        );
        // 中文钱包 / 套餐词。
        assert_eq!(
            classify_exhaustion(400, "账户余额不足,请充值后重试"),
            Some(ExhaustionKind::Wallet)
        );
        assert_eq!(
            classify_exhaustion(400, "套餐额度已用完"),
            Some(ExhaustionKind::PlanWindow)
        );
    }

    /// 纯限流(429 无强特征码)不算耗尽 —— 引擎按 60s 短冷却轮换。
    #[test]
    fn plain_rate_limit_is_not_exhaustion() {
        assert_eq!(
            classify_exhaustion(
                429,
                "Number of request tokens has exceeded your per-minute rate limit"
            ),
            None
        );
        assert_eq!(
            classify_exhaustion(429, "Too many requests, please slow down"),
            None
        );
    }

    /// 模糊词仅 4xx 生效且被限流负向词否决。
    #[test]
    fn fuzzy_words_are_4xx_only_and_vetoable() {
        // 4xx + 模糊词命中。
        assert_eq!(
            classify_exhaustion(400, "account 额度不足"),
            Some(ExhaustionKind::PlanWindow)
        );
        // 同样文案出现在 429 → 不判(无强特征码即纯限流)。
        assert_eq!(classify_exhaustion(429, "额度不足"), None);
        // 限流负向词一票否决模糊词。
        assert_eq!(
            classify_exhaustion(400, "too many requests, quota parameter invalid"),
            None
        );
        // 5xx 不做模糊判定(强特征码跨状态码生效 —— 中文网关有用 500
        // 承载计费错误的先例,但 classify_action 的 5xx 分支先于耗尽
        // 分支命中,该返回值仅影响 provider 层 429 分流,无副作用)。
        assert_eq!(classify_exhaustion(500, "rate limit exceeded"), None);
        assert_eq!(
            classify_exhaustion(500, "余额不足"),
            Some(ExhaustionKind::Wallet)
        );
        // 无任何词 → None。
        assert_eq!(classify_exhaustion(400, "invalid max_tokens value"), None);
    }

    /// 权限/上下文/作用域类 insufficient 不得误判为钱包耗尽长冷却。
    #[test]
    fn non_billing_insufficient_does_not_trigger_exhaustion() {
        assert_eq!(
            classify_exhaustion(403, "insufficient permissions for this resource"),
            None
        );
        assert_eq!(classify_exhaustion(403, "insufficient scope"), None);
        assert_eq!(
            classify_exhaustion(400, "insufficient context window for request"),
            None
        );
        assert_eq!(
            classify_exhaustion(400, "insufficient funds in account"),
            Some(ExhaustionKind::Wallet)
        );
        assert_eq!(
            classify_exhaustion(402, "insufficient credit"),
            Some(ExhaustionKind::Wallet)
        );
    }
}
