//! Token 估算。默认启发式:`len(text) / 3.5` 字符每 token,image 块按
//! 1000 token 计(对应 zhuye 的 `graph.py:_estimate_tokens`)。
//!
//! v1.4 D1:估算器可插拔 —— [`TokenEstimator`] trait + 进程级全局实例
//! (OnceLock,set-once)。默认 [`HeuristicEstimator`] 保持历史行为、
//! 零依赖;开启 `tokenizer` feature 时可用 [`TiktokenEstimator`]
//! (tiktoken-rs,按模型名前缀选 BPE 词表),由 exec bootstrap 注册。
//!
//! 估算值用于触发压缩策略,**不能**作为计费级计数器。

use std::sync::Arc;

use zhuye_llm::{ChatMessage, ContentBlock};

/// 单图块的固定 token 预算。
const IMAGE_TOKENS: u32 = 1000;

/// v1.4 D1:token 估算器抽象。`estimate_text` 是原子入口(分词器只看
/// 文本);`estimate_messages` 走结构化遍历(图片块固定预算、tool_calls
/// 的 JSON 参数计入),内部逐文本段调 `estimate_text`。
pub trait TokenEstimator: Send + Sync {
    /// 估算一段纯文本的 token 数。
    fn estimate_text(&self, text: &str) -> u32;

    /// 估算一组聊天消息的总 token 数。默认实现 = 结构化遍历 + 委托
    /// [`Self::estimate_text`];特殊分词器(如多模态感知的)可覆写。
    fn estimate_messages(&self, messages: &[ChatMessage]) -> u32 {
        messages.iter().map(|m| self.estimate_message(m)).sum()
    }

    /// 估算单条消息。默认实现:结构化遍历。
    fn estimate_message(&self, msg: &ChatMessage) -> u32 {
        match msg {
            ChatMessage::System(s) => self.estimate_text(s),
            ChatMessage::User(u) => u.blocks.iter().map(|b| self.estimate_block(b)).sum(),
            ChatMessage::Assistant(a) => {
                let mut t = 0;
                if let Some(text) = &a.text {
                    t += self.estimate_text(text);
                }
                if let Some(thinking) = &a.thinking {
                    t += self.estimate_text(thinking);
                }
                // tool_calls:每个调用的 JSON 参数均计入。
                for tc in &a.tool_calls {
                    t += self.estimate_text(&tc.arguments.to_string());
                    t += self.estimate_text(&tc.name);
                }
                t
            }
            // Tool 结果逐块累加,免整段展平分配:旧实现经
            // `content_as_text` 把全部块连接成新 String 再估算,长会话
            // 每次重估都复制整段工具输出。单 Text 块(最常见)与旧实现
            // 数值完全一致;多块时**偏大**:每块独立 ceil 与块间 `\n`
            // 分隔符都贡献增量,误差随块数线性累积(2 个 1 字符块旧 1 /
            // 新 3;10 个 1 字符块旧 6 / 新 19)。方向保守 —— `before_tokens`
            // 偏大只会让压缩略早触发。图片走同一个可替换估算器，不能按
            // 短文本占位符估算，否则工具图片的实际模型成本会被严重低估。
            ChatMessage::Tool(r) => {
                let mut t = 0u32;
                let mut first = true;
                for b in &r.content {
                    if !first {
                        t += self.estimate_text("\n");
                    }
                    first = false;
                    match b {
                        ContentBlock::Text { text } => t += self.estimate_text(text),
                        other => t += self.estimate_block(other),
                    }
                }
                t
            }
        }
    }

    /// 估算单个内容块。默认实现:文本委托 `estimate_text`,多媒体按媒体类型与负载估计。
    fn estimate_block(&self, b: &ContentBlock) -> u32 {
        estimate_block_with(b, |text| self.estimate_text(text))
    }
}

/// 统一的内容块 token 估算器（启发式与 Tiktoken 共用，避免匹配逻辑重复）。
fn estimate_block_with<F>(block: &ContentBlock, text_tokens: F) -> u32
where
    F: Fn(&str) -> u32,
{
    match block {
        ContentBlock::Text { text } => text_tokens(text),
        // 在 zhuye 中,图片属于固定大预算块。
        ContentBlock::Image { .. } => IMAGE_TOKENS,
        // 音频与文档：提取出文本时按文本分词计数；未提取文本时按字节体量保守估算。
        ContentBlock::Audio { data, .. } => (data.len() as u32 / 128).clamp(256, 8_192),
        ContentBlock::Document {
            data,
            extracted_text,
            ..
        } => extracted_text
            .as_deref()
            .map_or_else(|| (data.len() as u32 / 128).clamp(512, 16_384), text_tokens),
    }
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3000}'..='\u{303F}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// 默认启发式估算器:ASCII 按 chars / 3.5，CJK 按 ~1.0 tokens/char，向上取整。
///
/// 修复原因/依据:此前曾使用 1.5 token/CJK 字，但现代模型（o200k/Claude/Qwen）
/// 下常用中文约为 0.8~1.0 token/字；1.5 会把 `<system-reminder>` 等框架中文
/// 提示放大约 50%，使无 tiktoken 特性路径下上下文水位虚高、提前触发压缩并影响
/// rapid-refill 锚点回落判定。
pub struct HeuristicEstimator;

impl TokenEstimator for HeuristicEstimator {
    fn estimate_text(&self, text: &str) -> u32 {
        let mut cjk = 0usize;
        let mut other = 0usize;
        for ch in text.chars() {
            if is_cjk_char(ch) {
                cjk += 1;
            } else {
                other += 1;
            }
        }
        ((cjk as f64) + (other as f64) / 3.5).ceil() as u32
    }
}

// ── 进程级全局估算器(set-once) ────────────────────────────────────

static GLOBAL_ESTIMATOR: std::sync::OnceLock<Arc<dyn TokenEstimator>> = std::sync::OnceLock::new();

/// 注册进程级全局估算器。仅首次调用生效(后续调用为 no-op 并返回
/// false)—— exec bootstrap 在启动期调用一次;测试可各建独立实例。
pub fn set_global_estimator(estimator: Arc<dyn TokenEstimator>) -> bool {
    GLOBAL_ESTIMATOR.set(estimator).is_ok()
}

/// 当前全局估算器;未注册时为 [`HeuristicEstimator`]。
pub fn global_estimator() -> Arc<dyn TokenEstimator> {
    GLOBAL_ESTIMATOR
        .get()
        .cloned()
        .unwrap_or_else(|| Arc::new(HeuristicEstimator))
}

// ── 自由函数 API(全部 call site 保持不变) ────────────────────────

/// 估算一段聊天消息的总 token 数(走全局估算器)。纯函数 —— 不调用
/// 任何 LLM。
pub fn estimate_messages(messages: &[ChatMessage]) -> u32 {
    global_estimator().estimate_messages(messages)
}

/// v1.4 D1:估算一段纯文本的 token 数(走全局估算器)。供 memory
/// 注入预算等非消息场景使用。
pub fn estimate_text(text: &str) -> u32 {
    global_estimator().estimate_text(text)
}

/// 用同一次模型上报校准本地估算。没有可用上报时为 1；
/// 上报低于本地估算时不缩小；单次异常偏高时上限为 3。
/// `u32::MAX` 是手动强制压缩的哨兵，不是测量值。
pub fn calibration_scale(local_estimate: u32, reported: Option<u32>) -> f64 {
    let Some(reported) = reported.filter(|n| *n > 0 && *n < u32::MAX) else {
        return 1.0;
    };
    if local_estimate == 0 {
        return 3.0;
    }
    ((reported as f64) / (local_estimate as f64)).clamp(1.0, 3.0)
}

/// 把本地估算换算成校准后的水位。比例为 1 时保持原值。
pub fn scaled_tokens(local: u32, scale: f64) -> u32 {
    if !scale.is_finite() || scale <= 1.0 {
        return local;
    }
    let scaled = f64::from(local) * scale;
    if scaled >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        scaled.ceil() as u32
    }
}

// ── tiktoken 实现(feature = "tokenizer") ──────────────────────────

#[cfg(feature = "tokenizer")]
pub mod tiktoken {
    //! 真实分词器(tiktoken-rs)。按模型名前缀选 BPE 词表:
    //! `gpt-4o*` / `o200k*` → o200k_base;其余(gpt-3.5 / gpt-4 /
    //! claude / gemini / 未知)→ cl100k_base 近似(claude 等非 OpenAI
    //! 模型的原生词表不公开,cl100k 是工程界通用的近似基准)。

    use std::sync::Arc;

    use super::{TokenEstimator, estimate_block_with};

    /// tiktoken 估算器。`CoreBPE` 内部是可变缓存 + `&self` 方法,
    /// 直接 `Arc` 共享并发安全(tiktoken-rs 保证)。
    pub struct TiktokenEstimator {
        o200k: tiktoken_rs::CoreBPE,
        cl100k: tiktoken_rs::CoreBPE,
    }

    impl TiktokenEstimator {
        /// 构造(加载内嵌 BPE 词表;无 I/O)。词表加载失败(理论上不
        /// 发生,内嵌数据)返回错误字符串。
        pub fn new() -> Result<Self, String> {
            let o200k = tiktoken_rs::o200k_base().map_err(|e| e.to_string())?;
            let cl100k = tiktoken_rs::cl100k_base().map_err(|e| e.to_string())?;
            Ok(Self { o200k, cl100k })
        }

        /// 按模型名前缀（兼容 `provider/model` 复合 spec）选 BPE 词表。
        fn bpe_for(&self, model: &str) -> &tiktoken_rs::CoreBPE {
            let bare = model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .to_ascii_lowercase();
            if bare.starts_with("gpt-4o")
                || bare.starts_with("gpt-4.1")
                || bare.starts_with("gpt-5")
                || bare.starts_with("o1")
                || bare.starts_with("o3")
                || bare.starts_with("o4")
            {
                &self.o200k
            } else {
                &self.cl100k
            }
        }

        /// 带模型感知的消息估算:文本按对应词表精确计数,图片/音视频/文档走统一内容块估算。
        pub fn estimate_messages_for_model(
            &self,
            model: &str,
            messages: &[zhuye_llm::ChatMessage],
        ) -> u32 {
            let bpe = self.bpe_for(model);
            messages
                .iter()
                .map(|m| {
                    use zhuye_llm::ChatMessage as CM;
                    match m {
                        CM::System(s) => count(bpe, s),
                        CM::User(u) => u
                            .blocks
                            .iter()
                            .map(|b| estimate_block_with(b, |text| count(bpe, text)))
                            .sum(),
                        CM::Assistant(a) => {
                            let mut t = 0;
                            if let Some(text) = &a.text {
                                t += count(bpe, text);
                            }
                            if let Some(thinking) = &a.thinking {
                                t += count(bpe, thinking);
                            }
                            for tc in &a.tool_calls {
                                t += count(bpe, &tc.arguments.to_string());
                                t += count(bpe, &tc.name);
                            }
                            t
                        }
                        CM::Tool(r) => r
                            .content
                            .iter()
                            .map(|block| estimate_block_with(block, |text| count(bpe, text)))
                            .sum(),
                    }
                })
                .sum()
        }
    }

    fn count(bpe: &tiktoken_rs::CoreBPE, text: &str) -> u32 {
        bpe.encode_ordinary(text).len() as u32
    }

    impl TokenEstimator for TiktokenEstimator {
        /// 无模型上下文的文本估算走 cl100k(通用近似)。
        fn estimate_text(&self, text: &str) -> u32 {
            count(&self.cl100k, text)
        }
    }

    /// 便捷构造 `Arc<dyn TokenEstimator>`(给 `set_global_estimator`)。
    pub fn global_tiktoken_estimator() -> Result<Arc<dyn TokenEstimator>, String> {
        Ok(Arc::new(TiktokenEstimator::new()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::{AssistantContent, ContentBlock, ToolCallRequest, ToolResult, UserContent};

    #[test]
    fn empty_messages_yield_zero() {
        assert_eq!(estimate_messages(&[]), 0);
    }

    #[test]
    fn calibration_scale_uses_one_without_report_and_clamps_high_reports() {
        assert_eq!(calibration_scale(1_000, None), 1.0);
        assert_eq!(calibration_scale(1_000, Some(0)), 1.0);
        assert_eq!(calibration_scale(1_000, Some(u32::MAX)), 1.0);
        assert_eq!(calibration_scale(1_000, Some(500)), 1.0);
        assert_eq!(calibration_scale(1_000, Some(1_000)), 1.0);
        assert_eq!(calibration_scale(1_000, Some(2_000)), 2.0);
        assert_eq!(calibration_scale(1_000, Some(10_000)), 3.0);
        assert_eq!(calibration_scale(0, Some(10)), 3.0);
    }

    #[test]
    fn scaled_tokens_keeps_local_value_at_unit_scale() {
        assert_eq!(scaled_tokens(5_789, 1.0), 5_789);
        assert_eq!(scaled_tokens(5_789, 1.4), 8_105);
    }

    #[test]
    fn short_text_rounds_up() {
        // 4 字符 / 3.5 = 1.14,向上取整 = 2
        let msgs = vec![ChatMessage::System("abcd".into())];
        assert_eq!(estimate_messages(&msgs), 2);
    }

    #[test]
    fn long_text_uses_3_5_ratio() {
        // 35 字符 / 3.5 = 10
        let s: String = "a".repeat(35);
        let msgs = vec![ChatMessage::System(s)];
        assert_eq!(estimate_messages(&msgs), 10);
    }

    #[test]
    fn image_block_equals_1000_tokens() {
        let msgs = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::Image {
                data: vec![0xff; 100],
                mime_type: "image/png".into(),
            }],
        })];
        assert_eq!(estimate_messages(&msgs), 1000);
    }

    #[test]
    fn tool_image_uses_same_estimator_as_user_image() {
        let image = ContentBlock::Image {
            data: vec![1, 2, 3],
            mime_type: "image/png".into(),
        };
        let user = ChatMessage::User(UserContent {
            blocks: vec![image.clone()],
        });
        let tool = ChatMessage::Tool(ToolResult {
            call_id: "img".into(),
            content: vec![image],
            is_error: false,
        });
        assert_eq!(estimate_messages(&[user]), estimate_messages(&[tool]));
    }

    #[test]
    fn assistant_counts_text_thinking_and_tool_calls() {
        let a = AssistantContent {
            text: Some("hello".into()),
            tool_calls: vec![ToolCallRequest {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "/tmp/x"}),
            }],
            thinking: Some("thinking about it".into()),
            ..Default::default()
        };
        let msgs = vec![ChatMessage::Assistant(a)];
        let t = estimate_messages(&msgs);
        // "hello" = ceil(5/3.5)=2;"thinking about it" = ceil(18/3.5)=6;
        // "read" = ceil(4/3.5)=2;args JSON 若干
        assert!(t >= 10);
    }

    #[test]
    fn cjk_and_document_blocks_are_estimated_without_underflow() {
        // 10 个汉字按 1.0 token/字应估算为 10（旧启发式 ceil(10/3.5)=3 严重低估）。
        let cjk = estimate_messages(&[ChatMessage::System("中文词元密度校准十例".into())]);
        assert_eq!(cjk, 10);

        let doc_with_text = estimate_messages(&[ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::Document {
                data: vec![0; 1024],
                mime_type: "application/pdf".into(),
                filename: Some("spec.pdf".into()),
                extracted_text: Some("a".repeat(35)),
            }],
        })]);
        assert_eq!(doc_with_text, 10);

        let audio = estimate_messages(&[ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::Audio {
                data: vec![0; 64_000],
                mime_type: "audio/wav".into(),
            }],
        })]);
        assert_eq!(audio, 500);
    }

    #[test]
    fn tool_result_counts_content() {
        let r = ToolResult {
            call_id: "c1".into(),
            content: vec![ContentBlock::text("ok result")],
            is_error: false,
        };
        let msgs = vec![ChatMessage::Tool(r)];
        let t = estimate_messages(&msgs);
        // "ok result" = ceil(9/3.5) = 3
        assert_eq!(t, 3);
    }

    /// 对拍:单 Text 块的 Tool 结果,逐块累加与旧「整段展平再估算」
    /// 数值完全一致(非分配改造不得改变估算口径)。
    #[test]
    fn tool_single_block_matches_flat_estimate() {
        let text = "x".repeat(1000);
        let flat = estimate_text(&text); // 旧口径:estimate_text(整段串)
        let r = ToolResult {
            call_id: "c1".into(),
            content: vec![ContentBlock::text(text)],
            is_error: false,
        };
        let msgs = vec![ChatMessage::Tool(r)];
        assert_eq!(estimate_messages(&msgs), flat);
    }

    /// 多 Text 块:逐块累加与整段展平仅差块间分隔符的 ceil 边界,
    /// 误差受 ≤ 块数 - 1 约束(每分隔符最多差 1)。
    #[test]
    fn tool_multi_block_within_flat_tolerance() {
        let a = "a".repeat(100);
        let b = "b".repeat(100);
        let flat = estimate_text(&format!("{a}\n{b}"));
        let r = ToolResult {
            call_id: "c1".into(),
            content: vec![ContentBlock::text(a), ContentBlock::text(b)],
            is_error: false,
        };
        let msgs = vec![ChatMessage::Tool(r)];
        let t = estimate_messages(&msgs);
        // 逐块累加 ≥ 展平口径(每块独立 ceil + 块间分隔符,方向保守:
        // 只会让压缩略早触发);误差随块数线性累积,不存在固定 ±N 容差。
        assert!(
            t >= flat && (t - flat) <= 4,
            "两块场景逐块累加 {t} 应略大于等于展平 {flat}(保守方向)"
        );
    }

    /// 多小块场景:误差随块数线性累积(方向偏大、保守),验证不超限。
    #[test]
    fn tool_many_tiny_blocks_estimate_is_conservative() {
        let blocks: Vec<ContentBlock> = (0..10).map(|_| ContentBlock::text("x")).collect();
        let flat = estimate_text(&("x\n".repeat(9) + "x"));
        let r = ToolResult {
            call_id: "c2".into(),
            content: blocks,
            is_error: false,
        };
        let t = estimate_messages(&[ChatMessage::Tool(r)]);
        assert!(t >= flat, "逐块 {t} ≥ 展平 {flat}(保守偏大方向)");
    }

    #[test]
    fn sums_across_messages() {
        let msgs = vec![
            ChatMessage::System("hello".into()),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("world")],
            }),
        ];
        let t = estimate_messages(&msgs);
        // "hello"=2,"world"=2
        assert_eq!(t, 4);
    }

    // ── v1.4 D1:可插拔估算器 ───────────────────────────────────
    //
    // 注意:不在测试里调 `set_global_estimator` —— OnceLock 是进程级
    // set-once,注册自定义估算器会污染同二进制内其他依赖默认启发式
    // 数值的测试。全局注册路径由 exec bootstrap(生产,启动期一次性)
    // 覆盖;这里只直接测各实现。

    #[test]
    fn estimate_text_defaults_to_heuristic_when_unset() {
        // 测试进程未注册全局估算器 → 自由函数走启发式。
        assert_eq!(estimate_text("abcd"), 2);
    }

    #[test]
    fn heuristic_estimator_direct() {
        let e = HeuristicEstimator;
        assert_eq!(e.estimate_text(""), 0);
        assert_eq!(e.estimate_text("abcde"), 2); // ceil(5/3.5)
    }

    #[cfg(feature = "tokenizer")]
    mod tiktoken_tests {
        use super::*;

        /// tiktoken:英文短句的真实 token 数(cl100k 下 "hello world" = 2)。
        #[test]
        fn tiktoken_counts_english() {
            let est = super::super::tiktoken::TiktokenEstimator::new().unwrap();
            assert_eq!(est.estimate_text("hello world"), 2);
        }

        /// o200k 选择:gpt-4o 前缀走 o200k 词表(与 cl100k 计数可能不同,
        /// 这里只验证可运行且非零)。
        #[test]
        fn tiktoken_model_aware_messages() {
            use zhuye_llm::{ChatMessage, UserContent};
            let est = super::super::tiktoken::TiktokenEstimator::new().unwrap();
            let msgs = vec![ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("hello world")],
            })];
            let t = est.estimate_messages_for_model("gpt-4o", &msgs);
            assert!(t > 0 && t < 10);
            let t2 = est.estimate_messages_for_model("claude-3-5-sonnet", &msgs);
            assert_eq!(t2, 2, "cl100k 下 hello world = 2");

            let composite = est.estimate_messages_for_model(
                "openai/gpt-5-codex",
                &[ChatMessage::User(UserContent {
                    blocks: vec![
                        ContentBlock::Document {
                            data: vec![0; 256],
                            mime_type: "application/pdf".into(),
                            filename: Some("a.pdf".into()),
                            extracted_text: Some("hello world".into()),
                        },
                        ContentBlock::Audio {
                            data: vec![0; 64_000],
                            mime_type: "audio/wav".into(),
                        },
                    ],
                })],
            );
            assert_eq!(composite, 2 + 500);
        }
    }
}
