//! 钱包余额类厂商 quota 适配器(v1.12 智能切换)。
//!
//! 与 [`super::quota`] 的套餐窗口类(5 小时 / 周窗口百分比)不同,本模块
//! 适配**按量付费钱包**:查询账户剩余金额,`balance <= 0` 判耗尽。端点
//! 与解析对齐开源用量仪表盘 QuotaHub(lib/services/quota_service.dart),
//! 九家:DeepSeek / Moonshot(Kimi) / SiliconFlow / StepFun / OpenRouter /
//! Novita / 智谱账户余额 / AiHubMix / new-api 中转站。
//!
//! 设计约定与套餐类一致:网络/超时 → `Err`(瞬时,回退本地统计);
//! 鉴权/解析失败 → `Ok(snapshot.success=false)`(确定性)。
//! 国内 / 国际站差异通过 credential `base_url` 的 host 判定。

use async_trait::async_trait;
use serde_json::Value;

use super::quota::{
    QuotaError, QuotaProvider, QuotaSnapshot, extract_reset_time, failed_snapshot, fetch_get,
    parse_f64,
};

// ── 通用辅助 ─────────────────────────────────────────────────────

/// 从 JSON 值取数字字段(兼容数字 / 字符串)。
fn num_field(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(parse_f64)
}

/// 从对象字段里取数字(嵌套一层,如 `data.available_balance`)。
fn num_in(v: &Value, container: &str, key: &str) -> Option<f64> {
    v.get(container).and_then(|d| num_field(d, key))
}

/// 构造「查询成功」的钱包快照。
fn wallet_snapshot(balance: f64, currency: &str) -> QuotaSnapshot {
    QuotaSnapshot {
        success: true,
        error: None,
        utilization: None,
        resets_at: None, // 钱包余额无窗口重置概念
        remaining_tokens: None,
        max_tokens: None,
        balance: Some(balance),
        currency: Some(currency.to_string()),
    }
}

/// 通用:非 2xx 响应归一为确定性失败(401/403 单独标鉴权)。
fn snapshot_for_status(status: reqwest::StatusCode) -> QuotaSnapshot {
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        failed_snapshot(format!("Authentication failed (HTTP {status})"))
    } else {
        failed_snapshot(format!("API error (HTTP {status})"))
    }
}

// ── DeepSeek ─────────────────────────────────────────────────────

/// DeepSeek 余额(`GET https://api.deepseek.com/user/balance`,Bearer)。
///
/// 响应:`{ balance_infos: [{ currency, total_balance }], is_available }` ——
/// 多币种钱包(CNY/USD),取**第一条非零**余额(全零时取第一条报耗尽)。
pub struct DeepseekQuotaProvider;

#[async_trait]
impl QuotaProvider for DeepseekQuotaProvider {
    async fn query(&self, _base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let url = "https://api.deepseek.com/user/balance";
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let infos = match v.get("balance_infos").and_then(|x| x.as_array()) {
            Some(a) if !a.is_empty() => a,
            _ => return Ok(failed_snapshot("No balance_infos in DeepSeek response")),
        };
        // 双币种钱包:优先报非零条目;全零取第一条(is_exhausted 同样成立)。
        let mut fallback: Option<QuotaSnapshot> = None;
        for info in infos {
            let Some(total) = num_field(info, "total_balance") else {
                continue;
            };
            let currency = info
                .get("currency")
                .and_then(|x| x.as_str())
                .unwrap_or("CNY");
            let snap = wallet_snapshot(total, currency);
            if total > 0.0 {
                return Ok(snap);
            }
            if fallback.is_none() {
                fallback = Some(snap);
            }
        }
        match fallback {
            Some(snap) => Ok(snap),
            None => Ok(failed_snapshot(
                "No usable balance entry in DeepSeek response",
            )),
        }
    }
}

// ── Moonshot(Kimi 开放平台)───────────────────────────────────────

/// Moonshot 余额(`GET {api.moonshot.cn|.ai}/v1/users/me/balance`,Bearer)。
///
/// 响应:`{ data: { available_balance } }` —— 国内站 CNY,国际站(`.ai`)USD。
pub struct MoonshotQuotaProvider;

#[async_trait]
impl QuotaProvider for MoonshotQuotaProvider {
    async fn query(&self, base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let host = if base_url.to_lowercase().contains("moonshot.ai") {
            "api.moonshot.ai"
        } else {
            "api.moonshot.cn"
        };
        let url = format!("https://{host}/v1/users/me/balance");
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(available) = num_in(&v, "data", "available_balance") else {
            return Ok(failed_snapshot("No available_balance in Moonshot response"));
        };
        let currency = if host == "api.moonshot.ai" {
            "USD"
        } else {
            "CNY"
        };
        Ok(wallet_snapshot(available, currency))
    }
}

// ── SiliconFlow(硅基流动)─────────────────────────────────────────

/// 硅基流动余额(`GET {api.siliconflow.cn|.com}/v1/user/info`,Bearer)。
///
/// 响应:`{ data: { totalBalance } }` —— 国内站 CNY,国际站(`.com`)USD。
pub struct SiliconflowQuotaProvider;

#[async_trait]
impl QuotaProvider for SiliconflowQuotaProvider {
    async fn query(&self, base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let host = if base_url.to_lowercase().contains("siliconflow.com") {
            "api.siliconflow.com"
        } else {
            "api.siliconflow.cn"
        };
        let url = format!("https://{host}/v1/user/info");
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(total) = num_in(&v, "data", "totalBalance") else {
            return Ok(failed_snapshot("No totalBalance in SiliconFlow response"));
        };
        let currency = if host == "api.siliconflow.com" {
            "USD"
        } else {
            "CNY"
        };
        Ok(wallet_snapshot(total, currency))
    }
}

// ── StepFun(阶跃星辰)─────────────────────────────────────────────

/// StepFun 余额与 Step Plan 套餐窗口查询。
///
/// - 当 `base_url` 包含 `step_plan` 时，优先查询 `GET https://{host}/step_plan/v1/usage`；
/// - 否则查询按量钱包余额 `GET https://{host}/v1/accounts`（`.com` CNY，`.ai` USD）。
pub struct StepfunQuotaProvider;

#[async_trait]
impl QuotaProvider for StepfunQuotaProvider {
    async fn query(&self, base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let lower = base_url.to_lowercase();
        let host = if lower.contains("stepfun.ai") {
            "api.stepfun.ai"
        } else {
            "api.stepfun.com"
        };
        let auth = format!("Bearer {api_key}");

        if lower.contains("step_plan") {
            let plan_url = format!("https://{host}/step_plan/v1/usage");
            let (status, body) = fetch_get(
                &plan_url,
                &[
                    ("Authorization", &auth),
                    ("Accept", "application/json"),
                    ("User-Agent", "StepCode/1.0.1"),
                ],
            )
            .await?;
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Ok(snapshot_for_status(status));
            }
            if status.is_success()
                && let Ok(v) = serde_json::from_slice::<Value>(&body)
            {
                let windows = v
                    .get("quota")
                    .and_then(|q| q.get("windows"))
                    .and_then(Value::as_array);
                if let Some(win) = windows.and_then(|arr| arr.first()) {
                    let util = win
                        .get("used_percent")
                        .and_then(parse_f64)
                        .or_else(|| {
                            let tot = win.get("total").and_then(parse_f64)?;
                            let rem = win.get("remaining").and_then(parse_f64)?;
                            (tot > 0.0).then_some(((tot - rem) / tot) * 100.0)
                        })
                        .map(|u| u.clamp(0.0, 100.0));
                    let resets_at = win.get("resets_at_ms").and_then(extract_reset_time);
                    if util.is_some() {
                        return Ok(QuotaSnapshot {
                            success: true,
                            error: None,
                            utilization: util,
                            resets_at,
                            remaining_tokens: None,
                            max_tokens: None,
                            balance: None,
                            currency: None,
                        });
                    }
                }
            }
        }

        let url = format!("https://{host}/v1/accounts");
        let (status, body) = fetch_get(
            &url,
            &[("Authorization", &auth), ("User-Agent", "StepCode/1.0.1")],
        )
        .await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(balance) = num_field(&v, "balance") else {
            return Ok(failed_snapshot("No balance in StepFun response"));
        };
        let currency = if host == "api.stepfun.ai" {
            "USD"
        } else {
            "CNY"
        };
        Ok(wallet_snapshot(balance, currency))
    }
}

// ── OpenRouter ───────────────────────────────────────────────────

/// OpenRouter 余额(`GET https://openrouter.ai/api/v1/credits`,Bearer)。
///
/// 响应:`{ data: { total_credits, total_usage } }`,余额 = 两者之差,USD。
pub struct OpenrouterQuotaProvider;

#[async_trait]
impl QuotaProvider for OpenrouterQuotaProvider {
    async fn query(&self, _base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let url = "https://openrouter.ai/api/v1/credits";
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(credits) = num_in(&v, "data", "total_credits") else {
            return Ok(failed_snapshot("No total_credits in OpenRouter response"));
        };
        let usage = num_in(&v, "data", "total_usage").unwrap_or(0.0);
        Ok(wallet_snapshot(credits - usage, "USD"))
    }
}

// ── Novita AI ────────────────────────────────────────────────────

/// Novita 余额(`GET https://api.novita.ai/v3/user/balance`,Bearer)。
///
/// 响应:`{ data: { availableBalance } }`,金额单位 0.0001 USD(÷10000)。
pub struct NovitaQuotaProvider;

#[async_trait]
impl QuotaProvider for NovitaQuotaProvider {
    async fn query(&self, _base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let url = "https://api.novita.ai/v3/user/balance";
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(raw) = num_in(&v, "data", "availableBalance") else {
            return Ok(failed_snapshot("No availableBalance in Novita response"));
        };
        Ok(wallet_snapshot(raw / 10_000.0, "USD"))
    }
}

// ── 智谱账户余额(与套餐窗口 ZhipuQuotaProvider 互补)───────────────

/// 智谱账户余额(`GET {open.bigmodel.cn|api.z.ai}/api/biz/account/
/// query-customer-account-report`,Authorization **裸 key 无 Bearer**)。
///
/// 响应:`{ success, data: { availableBalance | balance } }` ——
/// `open.bigmodel.cn` CNY,`api.z.ai` USD。
pub struct ZhipuBalanceQuotaProvider;

#[async_trait]
impl QuotaProvider for ZhipuBalanceQuotaProvider {
    async fn query(&self, base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let host = if base_url.to_lowercase().contains("bigmodel.cn") {
            "https://open.bigmodel.cn"
        } else {
            "https://api.z.ai"
        };
        let url = format!("{host}/api/biz/account/query-customer-account-report");
        // 智谱鉴权不带 Bearer 前缀(与套餐窗口查询同款)。
        let (status, body) = fetch_get(
            &url,
            &[("Authorization", api_key), ("Accept-Language", "en-US,en")],
        )
        .await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        if v.get("success").and_then(|x| x.as_bool()) == Some(false) {
            let msg = v
                .get("msg")
                .and_then(|x| x.as_str())
                .unwrap_or("Unknown error");
            return Ok(failed_snapshot(format!("API error: {msg}")));
        }
        let available =
            num_in(&v, "data", "availableBalance").or_else(|| num_in(&v, "data", "balance"));
        let Some(available) = available else {
            return Ok(failed_snapshot(
                "No balance field in Zhipu account response",
            ));
        };
        let currency = if host.contains("bigmodel.cn") {
            "CNY"
        } else {
            "USD"
        };
        Ok(wallet_snapshot(available, currency))
    }
}

// ── AiHubMix ─────────────────────────────────────────────────────

/// AiHubMix 余额(`GET https://aihubmix.com/api/user/self`,Bearer)。
///
/// 响应:`{ success, data: { quota } }`,500000 quota = 1 USD。
pub struct AihubmixQuotaProvider;

#[async_trait]
impl QuotaProvider for AihubmixQuotaProvider {
    async fn query(&self, _base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let url = "https://aihubmix.com/api/user/self";
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        if v.get("success").and_then(|x| x.as_bool()) == Some(false) {
            let msg = v
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("AccessToken invalid");
            return Ok(failed_snapshot(format!("API error: {msg}")));
        }
        let Some(quota) = num_in(&v, "data", "quota") else {
            return Ok(failed_snapshot("No quota in AiHubMix response"));
        };
        Ok(wallet_snapshot(quota / 500_000.0, "USD"))
    }
}

// ── new-api / one-api 中转站 ─────────────────────────────────────

/// new-api / one-api 中转站余额(`GET {site}/api/usage/token`,Bearer)。
///
/// 响应:`{ success, data: { total_available } }`,500000 = 1 USD。
/// `base_url` 是中转站站点地址(无固定域名 —— 这是唯一以用户 base_url
/// 直接拼端点的钱包查询,站点须装 new-api/one-api 面板)。
pub struct NewapiQuotaProvider;

#[async_trait]
impl QuotaProvider for NewapiQuotaProvider {
    async fn query(&self, base_url: &str, api_key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let site = base_url.trim().trim_end_matches('/');
        if site.is_empty() {
            return Ok(failed_snapshot(
                "base_url is empty for new-api balance query",
            ));
        }
        let url = format!("{site}/api/usage/token");
        let auth = format!("Bearer {api_key}");
        let (status, body) = fetch_get(&url, &[("Authorization", &auth)]).await?;
        if !status.is_success() {
            return Ok(snapshot_for_status(status));
        }
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(failed_snapshot(format!("Failed to parse response: {e}"))),
        };
        let Some(available) = num_in(&v, "data", "total_available") else {
            return Ok(failed_snapshot("No total_available in new-api response"));
        };
        Ok(wallet_snapshot(available / 500_000.0, "USD"))
    }
}

/// 按厂商 host 自动识别钱包余额查询端点(供 GUI「试查」与后续
/// smart-switch 编排器的无 check_via 预判使用)。
///
/// 返回 `None` = 无法从 base_url 识别钱包来源(调用方回退
/// `quota.check_via` 显式声明 / 本地统计)。
pub fn detect_wallet_provider(base_url: &str) -> Option<&'static dyn QuotaProvider> {
    let u = base_url.to_lowercase();
    let host = u
        .split_once("://")
        .map_or(u.as_str(), |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or("");
    // 惰性静态实例(detect 只做路由,查询本体都是无状态 unit struct)。
    static DEEPSEEK: DeepseekQuotaProvider = DeepseekQuotaProvider;
    static MOONSHOT: MoonshotQuotaProvider = MoonshotQuotaProvider;
    static SILICONFLOW: SiliconflowQuotaProvider = SiliconflowQuotaProvider;
    static STEPFUN: StepfunQuotaProvider = StepfunQuotaProvider;
    static OPENROUTER: OpenrouterQuotaProvider = OpenrouterQuotaProvider;
    static NOVITA: NovitaQuotaProvider = NovitaQuotaProvider;
    static ZHIPU: ZhipuBalanceQuotaProvider = ZhipuBalanceQuotaProvider;
    static AIHUBMIX: AihubmixQuotaProvider = AihubmixQuotaProvider;
    match host {
        "api.deepseek.com" => Some(&DEEPSEEK),
        "api.moonshot.cn" | "api.moonshot.ai" => Some(&MOONSHOT),
        "api.siliconflow.cn" | "api.siliconflow.com" => Some(&SILICONFLOW),
        "api.stepfun.com" | "api.stepfun.ai" => Some(&STEPFUN),
        "openrouter.ai" => Some(&OPENROUTER),
        "api.novita.ai" => Some(&NOVITA),
        "open.bigmodel.cn" | "api.z.ai" => Some(&ZHIPU),
        "aihubmix.com" => Some(&AIHUBMIX),
        // new-api / one-api 中转站是任意域名,不能凭 host 自动识别 ——
        // 走凭据上显式 `check_via = "newapi"` 声明。
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 端点路由表:九家钱包厂商的 host → provider 判定。
    #[test]
    fn detect_routes_by_host() {
        assert!(detect_wallet_provider("https://api.deepseek.com").is_some());
        assert!(detect_wallet_provider("https://api.moonshot.cn/v1").is_some());
        assert!(detect_wallet_provider("https://api.moonshot.ai/v1").is_some());
        assert!(detect_wallet_provider("https://api.siliconflow.cn/v1").is_some());
        assert!(detect_wallet_provider("https://api.siliconflow.com/v1").is_some());
        assert!(detect_wallet_provider("https://api.stepfun.com/v1").is_some());
        assert!(detect_wallet_provider("https://api.stepfun.ai/v1").is_some());
        assert!(detect_wallet_provider("https://openrouter.ai/api/v1").is_some());
        assert!(detect_wallet_provider("https://api.novita.ai/v3").is_some());
        assert!(detect_wallet_provider("https://open.bigmodel.cn/api/paas/v4").is_some());
        assert!(detect_wallet_provider("https://api.z.ai/api/paas/v4").is_some());
        assert!(detect_wallet_provider("https://aihubmix.com/v1").is_some());
        // 不可识别:OpenAI 官方(无公开余额 API)/ 任意域名。
        assert!(detect_wallet_provider("https://api.openai.com/v1").is_none());
        assert!(detect_wallet_provider("https://my-relay.example.com/v1").is_none());
    }

    // ── 解析器单测(不发起网络请求,直接喂样本 JSON)──────────────────

    /// DeepSeek 双币种:优先报非零条目,全零报第一条。
    #[test]
    fn deepseek_prefers_nonzero_wallet() {
        let v: Value = serde_json::json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "0.00"},
                {"currency": "USD", "total_balance": "12.34"}
            ]
        });
        // 模拟 query 内的选取逻辑:非零优先。
        let infos = v.get("balance_infos").unwrap().as_array().unwrap();
        let picked = infos
            .iter()
            .find(|i| num_field(i, "total_balance").is_some_and(|b| b > 0.0))
            .unwrap();
        assert_eq!(num_field(picked, "total_balance"), Some(12.34));
        assert_eq!(picked.get("currency").and_then(|x| x.as_str()), Some("USD"));
    }

    /// Novita 单位换算:availableBalance ÷ 10000。
    #[test]
    fn novita_unit_scaling() {
        let raw = 123_500.0_f64;
        assert!((raw / 10_000.0 - 12.35).abs() < 1e-9);
    }

    /// AiHubMix / new-api 配额换算:500000 quota = 1 USD。
    #[test]
    fn quota_units_scale_to_usd() {
        assert!((5_000_000.0_f64 / 500_000.0 - 10.0).abs() < 1e-9);
        assert!((250_000.0_f64 / 500_000.0 - 0.5).abs() < 1e-9);
    }
}
