//! Provider implementations.

pub mod anthropic;
pub mod context_window;
pub mod cursor;
pub mod cursor_pb;
pub mod cursor_wire;
pub mod google;
pub mod mock;
pub mod ollama;
pub mod openai;
pub mod pricing;
pub mod quota;
pub mod quota_wallet;
pub mod responses;

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;

use crate::error::LlmError;
use crate::request::ChatRequest;

// ── provider 共享的端点拼接与 SSE 响应校验 ─────────────────────────

/// 建连超时上限:即使 provider 段配了更长的 `timeout_secs`,建连阶段
/// 也不该等几分钟 —— 端点不可达(丢包 / 防火墙静默丢弃)时尽快失败,
/// 让自动重试与用户反馈都能及时到来。LLM 端点(含内网 vLLM)正常建连
/// 远快于 10s,超过即视为路径不通。
const CONNECT_TIMEOUT_CAP: Duration = Duration::from_secs(10);
/// 流式 HTTP 默认读空闲超时（120 秒）：仅在连接完全无字节回吐时触发断开，
/// 配合上层 `max_attempts = 10` 与 `RETRY_TOTAL_BUDGET = 1200s` 让超时和断流场景均能跑满重试次数。
pub(crate) const DEFAULT_STREAM_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// 构建流式 provider 共用的 HTTP client(建连 + 读空闲双层超时)。
///
/// **不要**在这里挂 `ClientBuilder::timeout` —— reqwest 的 total timeout
/// 覆盖「建连 → 响应体读完」的全程,而流式 LLM 响应(长规划输出、
/// 推理模型思考)单次跑几分钟完全正常;total deadline 会把合法长流
/// 在固定时长处腰斩,`bytes_stream` 以 Decode 错误终止,表现为
/// `SSE_PARSE_ERROR: Transport error: error decoding response body`
/// (实战:内网 vLLM 端点 60s 整点断流,短请求全部成功)。
///
/// 正确语义是两层:
/// - `connect_timeout`:仅 TCP/TLS 建连阶段,封顶 [`CONNECT_TIMEOUT_CAP`],
///   防端点不可达时久挂;
/// - `read_timeout`:**读空闲**超时 —— 每次读到数据即重置计时,流只要
///   还在吐字节就永不超时,只在连接真正挂死(无字节窗口超时)才断。
///   默认 120s（`DEFAULT_STREAM_READ_TIMEOUT`）兼顾深度推理模型 prefill/思考期
///   无字节窗口，并与上层 `max_attempts = 10` 协同控制在 `1200s` 总预算内。
pub(crate) fn stream_http_client(timeout: Duration) -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(timeout.min(CONNECT_TIMEOUT_CAP))
        .read_timeout(timeout)
        .build()
        .map_err(LlmError::from)
}

/// 把 base_url 与 API path 拼成完整端点。
///
/// base 的最后一段已是版本段(形如 `v1` / `v4`,仅含数字后缀)时
/// **不再追加 `/v1`**,直接接 path;否则补 `/v1`。三种实测形态:
/// - `https://api.openai.com` → `…/v1/chat/completions`(原行为);
/// - `https://gw.example.com/v1` → `…/v1/chat/completions`(修复:原来
///   拼成 `/v1/v1/…` 直接 404);
/// - `https://open.bigmodel.cn/api/paas/v4` → `…/v4/chat/completions`
///   (修复:版本段不是 v1 的网关原来无法表达)。
pub(crate) fn join_versioned_endpoint(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let last = base.rsplit('/').next().unwrap_or("");
    let is_version_segment =
        last.len() >= 2 && last.starts_with('v') && last[1..].chars().all(|c| c.is_ascii_digit());
    if is_version_segment {
        format!("{base}{path}")
    } else {
        format!("{base}/v1{path}")
    }
}

/// 校验「流式请求」的成功响应确实是 `text/event-stream`。
///
/// 引擎以 `stream=true` 发请求,但部分网关对不支持流式的模型会返回
/// 普通 JSON(HTTP 200)。此前该响应交给 SSE 解析器,一条事件也解析
/// 不出来 → 流以「成功但零内容」收场,`prompt()` 返回空串、无任何
/// 错误信号 —— 协议层故障被伪装成「模型没说话」。现在显式返回
/// `LlmError::Provider`(GiveUp 路径,不无谓重试),错误消息带
/// content-type 与响应体预览,引擎发 `EventMsg::Error`、SDK 升为异常。
pub(crate) async fn ensure_sse_response(
    response: reqwest::Response,
    endpoint: &str,
) -> Result<reqwest::Response, LlmError> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/event-stream") {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    let preview: String = body.chars().take(512).collect();
    Err(LlmError::Provider {
        status,
        message: format!(
            "流式请求收到非 SSE 响应(content-type: '{}');端点 {endpoint} 可能不支持 \
             stream=true,或把错误载荷当 200 返回了。响应体预览: {preview}",
            if content_type.is_empty() {
                "缺失"
            } else {
                &content_type
            }
        ),
    })
}

/// 把 provider 段配置的 temperature / max_tokens 作为**默认值**
/// 合入请求(请求侧显式值优先)。`ChatRequest` 是各 provider 共用的
/// 入参形态,在 `stream()` 入口统一做一次默认值回填,比在各
/// `XxxRequest::from` 里分散处理更不易漏。
/// v1.9 C8 文档见函数体;`apply_request_param_defaults` 在「请求侧与
/// provider 段配置都未给 max_tokens」时按模型上下文窗口自适应推
/// 输出预算(见 `crate::output_budget`);模型窗口或最大输出未知时维持
/// `None`,沿用 provider 原有默认行为。
pub(crate) fn apply_request_param_defaults(
    request: &mut ChatRequest,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
) {
    if request.temperature.is_none() {
        request.temperature = temperature;
    }
    if request.max_tokens.is_none() {
        request.max_tokens = max_tokens;
    }
    // v1.9 C8:两级默认都缺席 → 自适应预算兜底。
    if request.max_tokens.is_none() {
        request.max_tokens = crate::output_budget::adaptive_max_tokens(request);
    }
}

/// 将二进制字节流编码为标准 Base64 字符串（供多模态图片/音频/文档线格式复用）。
pub(crate) fn encode_base64(input: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(input)
}

/// 从 HTTP 响应头解析 `Retry-After`（兼容整数/浮点秒数与 RFC-2822 日期格式）并返回毫秒延迟。
pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some((secs * 1000.0).ceil().min(3_600_000.0) as u64);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let now = chrono::Utc::now();
        let delta_ms = dt.signed_duration_since(now).num_milliseconds();
        return Some(if delta_ms > 0 {
            (delta_ms as u64).min(3_600_000)
        } else {
            0
        });
    }
    None
}

pub use self::anthropic::{AnthropicClient, AnthropicConfig};
pub use self::context_window::{
    context_window_for, context_window_override_for, normalize_model_spec,
    set_context_window_overrides,
};
pub use self::cursor::{CursorClient, CursorConfig};
pub use self::google::{GoogleClient, GoogleConfig};
pub use self::mock::{
    DEFAULT_MOCK_MODEL, DEFAULT_MOCK_REPLY, ENV_MOCK_SCRIPT, MockClient, MockReply,
};
pub use self::ollama::{OllamaClient, OllamaConfig};
pub use self::openai::{OpenAIClient, OpenAIConfig};
pub use self::pricing::{
    ModelPricing, RateCard, ResolvedPricing, WarmingPrices, cumulative_cost_usd, is_priced, price,
    pricing_for, pricing_table, rate_card, rate_cards, resolve_pricing,
    set_model_pricing_overrides, warming_prices,
};
pub use self::quota::{
    KimiQuotaProvider, MinimaxQuotaProvider, QuotaError, QuotaProvider, QuotaSnapshot,
    ZenmuxQuotaProvider, ZhipuQuotaProvider,
};
pub use self::quota_wallet::{
    AihubmixQuotaProvider, DeepseekQuotaProvider, MoonshotQuotaProvider, NewapiQuotaProvider,
    NovitaQuotaProvider, OpenrouterQuotaProvider, SiliconflowQuotaProvider, StepfunQuotaProvider,
    ZhipuBalanceQuotaProvider, detect_wallet_provider,
};
pub use self::responses::{OpenAIResponsesClient, OpenAIResponsesConfig};

/// UTF-8 BOM 的字节前缀。
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// 字节块包装：常规块零拷贝透传，只有首部判定区使用自有缓冲。
pub(crate) enum BomChunk<B> {
    Raw(B),
    Owned(Vec<u8>),
}

impl<B: AsRef<[u8]>> AsRef<[u8]> for BomChunk<B> {
    fn as_ref(&self) -> &[u8] {
        match self {
            BomChunk::Raw(raw) => raw.as_ref(),
            BomChunk::Owned(buf) => buf.as_slice(),
        }
    }
}

/// 剥离字节流首部 UTF-8 BOM 的流包装。
///
/// eventsource-stream 0.2.3 在首个 chunk 以 U+FEFF 开头时用 `&string[1..]`
/// 切在 3 字节字符内部触发 panic（RUSTSEC-2026-0733，上游尚无修复版本）。
/// 这里在字节层面剥离 BOM，兼容 BOM 跨多个 chunk 边界拆分的情况；非 BOM 数据
/// 原样透传，首部不足 3 字节且流已结束时按原样放行。
///
/// 内层流以 `Pin<Box<_>>` 持有，保证本类型恒为 `Unpin`（eventsource-stream
/// 的 `EventStream` 要求底层流可 `Unpin`）。
pub(crate) struct BomStripStream<S> {
    inner: Pin<Box<S>>,
    /// 尚未判定是否为 BOM 的首部字节。
    head: Vec<u8>,
    /// 判定完成后仍需回放的首部剩余字节。
    leftover: Option<Vec<u8>>,
    /// 是否已完成首部判定。
    decided: bool,
    /// 内层流是否已结束。
    eof: bool,
}

impl<S, B, E> Stream for BomStripStream<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    type Item = Result<BomChunk<B>, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if this.decided {
                if let Some(rest) = this.leftover.take() {
                    if !rest.is_empty() {
                        return Poll::Ready(Some(Ok(BomChunk::Owned(rest))));
                    }
                }
                if this.eof {
                    return Poll::Ready(None);
                }
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Err(err))) => {
                    this.decided = true;
                    this.eof = true;
                    return Poll::Ready(Some(Err(err)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if this.decided {
                        return Poll::Ready(Some(Ok(BomChunk::Raw(chunk))));
                    }
                    this.head.extend_from_slice(chunk.as_ref());
                    if this.head.len() < UTF8_BOM.len() {
                        // 首部不足 3 字节：继续等下一块再判定。
                        continue;
                    }
                    let mut rest = std::mem::take(&mut this.head);
                    if rest.starts_with(&UTF8_BOM) {
                        rest.drain(..UTF8_BOM.len());
                    }
                    this.decided = true;
                    this.leftover = Some(rest);
                }
                Poll::Ready(None) => {
                    this.eof = true;
                    this.decided = true;
                    // 流在判定前结束：首部字节按原样放行（BOM 前缀残片不被吞掉）。
                    if !this.head.is_empty() {
                        this.leftover = Some(std::mem::take(&mut this.head));
                    }
                }
            }
        }
    }
}

/// 构造剥离首部 UTF-8 BOM 的字节流包装。
pub(crate) fn strip_sse_bom<S, B, E>(stream: S) -> BomStripStream<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    BomStripStream {
        inner: Box::pin(stream),
        head: Vec::new(),
        leftover: None,
        decided: false,
        eof: false,
    }
}

#[cfg(test)]
mod shared_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    #[test]
    fn parse_retry_after_handles_int_float_and_http_date() {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("3"));
        assert_eq!(parse_retry_after_ms(&h), Some(3000));

        h.insert(RETRY_AFTER, HeaderValue::from_static("1.25"));
        assert_eq!(parse_retry_after_ms(&h), Some(1250));

        let future = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc2822();
        h.insert(RETRY_AFTER, HeaderValue::from_str(&future).unwrap());
        let ms = parse_retry_after_ms(&h).unwrap();
        assert!((2500..=6000).contains(&ms), "unexpected delta ms: {ms}");
    }

    #[tokio::test]
    async fn strip_sse_bom_removes_bom_before_event_stream() {
        use eventsource_stream::EventStream;
        use futures::StreamExt;

        // BOM 跨 chunk 边界拆开，随后跟一条完整 SSE 事件。
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> = vec![
            Ok(vec![0xEF]),
            Ok(vec![0xBB, 0xBF]),
            Ok(b"data: ok\n\n".to_vec()),
        ];
        let sse = EventStream::new(strip_sse_bom(futures::stream::iter(chunks)));
        let events: Vec<_> = sse
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|item| item.expect("首部 BOM 不应导致解析 panic/错误"))
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    #[tokio::test]
    async fn strip_sse_bom_keeps_regular_stream_and_partial_bom_at_eof() {
        use futures::StreamExt;

        async fn collect_bytes(chunks: Vec<Result<Vec<u8>, std::io::Error>>) -> Vec<u8> {
            let mut out = Vec::new();
            let mut stream = strip_sse_bom(futures::stream::iter(chunks));
            while let Some(item) = stream.next().await {
                let chunk = item.expect("字节流不应出错");
                out.extend_from_slice(chunk.as_ref());
            }
            out
        }

        let regular = collect_bytes(vec![
            Ok(b"data: hello\n\n".to_vec()),
            Ok(b"data: world\n\n".to_vec()),
        ])
        .await;
        assert_eq!(regular, b"data: hello\n\ndata: world\n\n");

        // 流在 BOM 前缀中途结束：尾巴原样吐出，不能被静默吞掉。
        let partial = collect_bytes(vec![Ok(vec![0xEF, 0xBB])]).await;
        assert_eq!(partial, vec![0xEF, 0xBB]);
    }
}
