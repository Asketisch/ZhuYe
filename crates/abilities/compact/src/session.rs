//! 上下文压缩单步状态机（CompactionSession）。
//!
//! 将 `micro_threshold`（约 0.7x）触发判定、`trigger_tokens`（1.0x）触发判定、
//! [`RapidRefillGuard`] 熔断、`PreCompact` hook 门控、[`Compactor`] 策略执行
//! 与模型窗口上限错误收敛统一收口在同一状态机中。
//!
//! 解决的核心缺陷：此前调用方在 `pre_loop` 外散落拼接布尔变量，导致
//! `[micro_threshold, trigger_tokens)` 区间绕过 `PreCompact` hook 且软压缩
//! 误将 `RapidRefillGuard` 上膛，进而误杀后续首次正常压缩。

use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;
use zhuye_llm::ChatMessage;
use zhuye_protocol::{ContextCompactedEvent, ContextCompactedStrategy};

use crate::refill::{
    RAPID_REFILL_MAX_CONSECUTIVE, RAPID_REFILL_WINDOW_STEPS, RapidRefillGuard, RefillDecision,
};
use crate::strategy::{CompactionOutcome, Compactor, MemoryWriteInfo};
use crate::tokens::estimate_messages;

/// `PreCompact` hook 的抽象裁决结果。
#[derive(Debug, Clone, Default)]
pub struct PreCompactVerdict {
    /// 为 true 时跳过本轮压缩（同时拦截 microcompact 与完整压缩）。
    pub denied: bool,
    /// hook 附带注入给模型的提醒正文（未包裹 `<system-reminder>`）。
    pub injected_messages: Vec<String>,
}

/// 单步上下文压缩状态机输入。
pub struct CompactionStepRequest<'a> {
    /// 当前会话消息列表（按借用传入，未实际压缩时不克隆）。
    pub messages: &'a [ChatMessage],
    /// 上一次 LLM 生成的摘要正文，供增量摘要复用。
    pub prev_summary: Option<&'a str>,
    /// 最近一次 LLM 返回上报的输入 token 数。
    pub llm_reported_input_tokens: Option<u32>,
    /// 用户通过 `/compact <focus>` 指定的压缩焦点提示。
    pub focus: Option<&'a str>,
    /// 是否强制压缩（如 `Op::Compact`）：穿透阈值与 rapid-refill 预检。
    pub force: bool,
    /// 会话级单调模型步号，供 rapid-refill 窗口计数。
    pub model_step: u64,
    /// 当前模型上下文窗口上限（用于不可压缩窗口满与 95% 阈值收敛报错）。
    pub window: Option<u32>,
}

/// 压缩状态机要求中止当前 turn 的错误语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionStepError {
    /// 上下文达到或超过模型窗口上限且没有任何可压缩内容。
    WindowFullUnprunable {
        window: u32,
        observed: u32,
        threshold: u32,
    },
    /// 处于 rapid-refill 跳过阶段且上下文已达模型窗口 95%，继续运行极可能触发 400 循环。
    RapidRefillWindowFull {
        window: u32,
        observed: u32,
        threshold: u32,
    },
    /// rapid-refill 连续触发达到熔断上限。
    RapidRefillAborted {
        consecutive: u32,
        window_steps: u64,
        model_step: u64,
    },
}

/// 单步上下文压缩执行结果。
#[derive(Debug, Clone)]
pub enum CompactionStepOutcome {
    /// 无需压缩（低于 `micro_threshold` 或策略判定无可压缩消息）。
    Noop {
        event: ContextCompactedEvent,
        reason: &'static str,
        injected_messages: Vec<String>,
        estimated: u32,
        observed: u32,
    },
    /// 触发 rapid-refill `Skip`：跳过本轮压缩并推进窗口锚点，返回收敛提醒。
    SkippedRapidRefill {
        event: ContextCompactedEvent,
        reminder: String,
        estimated: u32,
        observed: u32,
        consecutive: u32,
    },
    /// 被 `PreCompact` hook 拒绝：跳过压缩且不上膛 rapid-refill 守卫。
    DeniedByHook {
        event: ContextCompactedEvent,
        injected_messages: Vec<String>,
        estimated: u32,
        observed: u32,
    },
    /// 实际执行压缩并产生更新后的消息序列。
    Applied {
        messages: Vec<ChatMessage>,
        event: ContextCompactedEvent,
        memory_write: Option<MemoryWriteInfo>,
        summary_text: Option<String>,
        micro_changed: usize,
        pruned: usize,
        truncated: usize,
        below_trigger: bool,
        /// 压缩后是否已将 rapid-refill 守卫上膛（登记本步锚点）。
        refill_armed: bool,
        injected_messages: Vec<String>,
        estimated: u32,
        observed: u32,
    },
}

/// 会话级上下文压缩状态机，持有共享 [`RapidRefillGuard`] 并统一全部进入与收口规则。
#[derive(Clone, Default)]
pub struct CompactionSession {
    refill_guard: Arc<Mutex<RapidRefillGuard>>,
}

impl CompactionSession {
    /// 创建独立的新压缩会话状态机。
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定外部共享的 [`RapidRefillGuard`]（用于兼容现有配置句柄）。
    pub fn from_guard(refill_guard: Arc<Mutex<RapidRefillGuard>>) -> Self {
        Self { refill_guard }
    }

    /// 执行单步压缩状态机转移。
    ///
    /// - 低于 `micro_threshold` 且非 `force`：直接返回 `Noop`（不触发 `PreCompact` hook，
    ///   不查询或修改 `RapidRefillGuard`）；若此时窗口本身已满（误配小窗口）仍返回
    ///   [`CompactionStepError::WindowFullUnprunable`]。
    /// - 达到 `trigger_tokens` 且非 `force`：先走 `RapidRefillGuard::pre_check`，
    ///   `Skip`（窗口 ≥ 95% 时报错，否则推进锚点并返回收敛提醒）与 `Abort` 直接拦截。
    /// - 只要进入任何压缩尝试（`force || observed >= micro_threshold`），均先经 `PreCompact`
    ///   hook 门控，防止 `[micro_threshold, trigger_tokens)` 窗口绕过 hook。
    /// - 仅当 `refill_armed && (force || observed >= trigger_tokens)` 时才在 `Applied` 后
    ///   登记 rapid-refill 窗口锚点，防止 `[0.7x, 1.0x)` 的温和 microcompact 误触后续熔断。
    pub async fn run_step<F, Fut>(
        &self,
        compactor: &Compactor,
        req: CompactionStepRequest<'_>,
        pre_compact: F,
    ) -> Result<CompactionStepOutcome, CompactionStepError>
    where
        F: FnOnce(&'static str) -> Fut,
        Fut: Future<Output = PreCompactVerdict>,
    {
        self.run_step_with_policy(compactor, req, &[], None, pre_compact)
            .await
    }

    /// 携带动态保留工具集与可选外置落盘回调的 [`run_step`](Self::run_step) 变体。
    pub async fn run_step_with_policy<F, Fut>(
        &self,
        compactor: &Compactor,
        req: CompactionStepRequest<'_>,
        extra_preserve_tools: &[String],
        offload: Option<crate::microcompact::MicrocompactOffloadFn<'_>>,
        pre_compact: F,
    ) -> Result<CompactionStepOutcome, CompactionStepError>
    where
        F: FnOnce(&'static str) -> Fut,
        Fut: Future<Output = PreCompactVerdict>,
    {
        let estimated = estimate_messages(req.messages);
        // 修复原因/依据：手动 `/compact` 协议契约要求 `ContextCompactedEvent.before_tokens`
        // 报告 `u32::MAX`（见功能测试 `test_plan_reentry.py` 与 `sc_compact.py`），此处统一构造。
        let effective_reported = if req.force {
            Some(u32::MAX)
        } else {
            req.llm_reported_input_tokens
        };
        let observed = effective_reported.unwrap_or(0).max(estimated);
        let micro_threshold = compactor.micro_threshold_tokens();
        let trigger_tokens = compactor.trigger_tokens();

        // 1. 低于 micro_threshold 且非强制压缩：零拷贝直通，不扰动 hook 与 rapid-refill 守卫。
        if !req.force && observed < micro_threshold {
            if let Some(window) = req.window.filter(|w| observed >= *w) {
                return Err(CompactionStepError::WindowFullUnprunable {
                    window,
                    observed,
                    threshold: trigger_tokens,
                });
            }
            return Ok(CompactionStepOutcome::Noop {
                event: noop_event(observed),
                reason: "below_threshold",
                injected_messages: Vec::new(),
                estimated,
                observed,
            });
        }

        // 2. 达到完整触发阈值且非强制时：检查 rapid-refill 熔断预检。
        let full_threshold_reached = observed >= trigger_tokens;
        if !req.force && full_threshold_reached {
            let decision = {
                let mut guard = self.refill_guard.lock();
                guard.pre_check(
                    req.model_step,
                    RAPID_REFILL_WINDOW_STEPS,
                    RAPID_REFILL_MAX_CONSECUTIVE,
                )
            };
            match decision {
                RefillDecision::Allow => {}
                RefillDecision::Skip => {
                    if let Some(window) = req
                        .window
                        .filter(|w| u64::from(observed) * 100 >= u64::from(*w) * 95)
                    {
                        return Err(CompactionStepError::RapidRefillWindowFull {
                            window,
                            observed,
                            threshold: trigger_tokens,
                        });
                    }
                    let consecutive = {
                        let mut guard = self.refill_guard.lock();
                        // 修复原因/依据：Skip 分支也必须前推窗口锚点，否则跳过的步数会耗尽
                        // 窗口导致连续计数在死循环里清零。
                        guard.on_compacted(req.model_step);
                        guard.consecutive()
                    };
                    let reminder = format!(
                        "<system-reminder>\n上下文刚压缩过又在很短的几步内再次逼近阈值\
                         (rapid refill,连续第 {consecutive} 次)。为避免无限压缩循环,本次已跳过\
                         自动压缩。请立即收敛:减少产出规模、不要再次读取大文件、\
                         尽快完成任务并给出最终答复。\n</system-reminder>"
                    );
                    return Ok(CompactionStepOutcome::SkippedRapidRefill {
                        event: noop_event(0),
                        reminder,
                        estimated,
                        observed,
                        consecutive,
                    });
                }
                RefillDecision::Abort => {
                    let consecutive = self.refill_guard.lock().consecutive();
                    return Err(CompactionStepError::RapidRefillAborted {
                        consecutive,
                        window_steps: RAPID_REFILL_WINDOW_STEPS,
                        model_step: req.model_step,
                    });
                }
            }
        }

        // 3. 任何真实进入压缩路径（force 或 >= micro_threshold）的迭代均须通过 PreCompact 门控。
        let trigger = if req.force { "manual" } else { "threshold" };
        let verdict = pre_compact(trigger).await;
        if verdict.denied {
            return Ok(CompactionStepOutcome::DeniedByHook {
                event: noop_event(0),
                injected_messages: verdict.injected_messages,
                estimated,
                observed,
            });
        }

        // 4. 调用底层策略执行压缩，并按结果更新 rapid-refill 锚点。
        match compactor
            .compact_outcome_with_policy(
                req.messages,
                req.prev_summary,
                effective_reported,
                req.focus,
                req.force,
                extra_preserve_tools,
                offload,
            )
            .await
        {
            CompactionOutcome::Noop { event, reason } => {
                if !req.force
                    && let Some(window) = req.window.filter(|w| observed >= *w)
                {
                    return Err(CompactionStepError::WindowFullUnprunable {
                        window,
                        observed,
                        threshold: trigger_tokens,
                    });
                }
                Ok(CompactionStepOutcome::Noop {
                    event,
                    reason,
                    injected_messages: verdict.injected_messages,
                    estimated,
                    observed,
                })
            }
            CompactionOutcome::Applied {
                messages,
                event,
                memory_write,
                micro_changed,
                pruned,
                truncated,
                below_trigger,
                refill_armed,
                summary_text,
            } => {
                // 修复原因/依据：仅完整触发阈值或手动强制触发的压缩才允许登记 rapid-refill 锚点，
                // 避免 `[0.7x, 1.0x)` 的温和 microcompact 提前埋下锚点导致后续首次正常压缩被 Skip。
                let armed_and_recorded = refill_armed && (req.force || full_threshold_reached);
                if armed_and_recorded {
                    self.refill_guard.lock().on_compacted(req.model_step);
                }
                Ok(CompactionStepOutcome::Applied {
                    messages,
                    event,
                    memory_write,
                    summary_text,
                    micro_changed,
                    pruned,
                    truncated,
                    below_trigger,
                    refill_armed: armed_and_recorded,
                    injected_messages: verdict.injected_messages,
                    estimated,
                    observed,
                })
            }
        }
    }
}

fn noop_event(tokens: u32) -> ContextCompactedEvent {
    ContextCompactedEvent {
        strategy: ContextCompactedStrategy::Noop,
        removed_messages: 0,
        before_tokens: tokens,
        after_tokens: tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zhuye_llm::{ContentBlock, ToolResult, UserContent};

    use crate::strategy::CompactorConfig;
    use crate::summarizer::{Summarizer, SummarizerError};

    struct NoopSummarizer;

    #[async_trait::async_trait]
    impl Summarizer for NoopSummarizer {
        async fn summarize_full(&self, _msgs: &[ChatMessage]) -> Result<String, SummarizerError> {
            Err(SummarizerError::Llm("noop".into()))
        }

        async fn summarize_recent(
            &self,
            _msgs: &[ChatMessage],
            _previous_summary: Option<&str>,
        ) -> Result<String, SummarizerError> {
            Err(SummarizerError::Llm("noop".into()))
        }
    }

    fn test_compactor(trigger_tokens: u32) -> Compactor {
        Compactor::new(
            CompactorConfig {
                trigger_tokens,
                keep_recent_microcompact: 1,
                keep_recent_smart_prune: 1,
                summarize_after: false,
                ..Default::default()
            },
            Arc::new(NoopSummarizer),
        )
    }

    fn large_tool_messages(tool_chars: usize) -> Vec<ChatMessage> {
        vec![
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("请读取日志并总结")],
            }),
            ChatMessage::Tool(ToolResult {
                call_id: "tool:read:1".into(),
                content: vec![ContentBlock::text("x".repeat(tool_chars))],
                is_error: false,
            }),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("继续")],
            }),
        ]
    }

    #[tokio::test]
    async fn below_micro_threshold_skips_hook_and_guard() {
        let session = CompactionSession::new();
        let compactor = test_compactor(10_000);
        let hook_calls = AtomicUsize::new(0);
        let msgs = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("短消息")],
        })];

        let out = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: None,
                    focus: None,
                    force: false,
                    model_step: 1,
                    window: Some(128_000),
                },
                |_| {
                    hook_calls.fetch_add(1, Ordering::Relaxed);
                    async { PreCompactVerdict::default() }
                },
            )
            .await
            .unwrap();

        assert!(matches!(out, CompactionStepOutcome::Noop { .. }));
        assert_eq!(hook_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn zero_point_seven_to_one_window_gates_precompact_and_does_not_arm_refill() {
        let compactor = test_compactor(1_000);
        // micro_threshold = 700, 构造估算落在 [700, 1000) 区间的消息，或用 llm_reported = 750。
        let msgs = large_tool_messages(2_000);
        let hook_calls = AtomicUsize::new(0);
        let session = CompactionSession::new();

        // 1) PreCompact 拒绝时应直接拦截 `[0.7x, 1.0x)` 内的 microcompact。
        let denied = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(750),
                    focus: None,
                    force: false,
                    model_step: 5,
                    window: Some(128_000),
                },
                |trigger| {
                    hook_calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(trigger, "threshold");
                    async {
                        PreCompactVerdict {
                            denied: true,
                            injected_messages: vec![],
                        }
                    }
                },
            )
            .await
            .unwrap();
        assert!(matches!(denied, CompactionStepOutcome::DeniedByHook { .. }));
        assert_eq!(hook_calls.load(Ordering::Relaxed), 1);

        // 2) 允许执行 microcompact 后（仍在 `[0.7x, 1.0x)` 区间），不应登记 rapid-refill 锚点。
        let msgs_small_for_750 = large_tool_messages(1_800);
        let est = estimate_messages(&msgs_small_for_750);
        assert!(est < 1_000, "夹具本地估算应低于 trigger_tokens: {est}");
        let applied = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs_small_for_750,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(800),
                    focus: None,
                    force: false,
                    model_step: 6,
                    window: Some(128_000),
                },
                |_| async { PreCompactVerdict::default() },
            )
            .await
            .unwrap();
        match applied {
            CompactionStepOutcome::Applied { refill_armed, .. } => {
                assert!(
                    !refill_armed,
                    "[0.7x, 1.0x) 软压缩不得上膛 rapid-refill 守卫"
                );
            }
            other => panic!("期望 Applied，实际 {other:?}"),
        }

        // 紧接着第 7 步首次触达 trigger_tokens=1000 时，不应因上一步软压缩被误 Skip。
        let next_full = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs_small_for_750,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(1_050),
                    focus: None,
                    force: false,
                    model_step: 7,
                    window: Some(128_000),
                },
                |_| async { PreCompactVerdict::default() },
            )
            .await
            .unwrap();
        assert!(
            matches!(next_full, CompactionStepOutcome::Applied { .. }),
            "首次触达完整阈值不得被软压缩锚点误判 Skip"
        );
    }

    #[tokio::test]
    async fn rapid_refill_escalates_skip_to_abort_and_force_penetrates() {
        let session = CompactionSession::new();
        let compactor = test_compactor(500);
        let msgs = large_tool_messages(3_000);

        // step 10：首次达阈触发压缩并上膛。
        let first = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(800),
                    focus: None,
                    force: false,
                    model_step: 10,
                    window: Some(128_000),
                },
                |_| async { PreCompactVerdict::default() },
            )
            .await
            .unwrap();
        assert!(matches!(
            first,
            CompactionStepOutcome::Applied {
                refill_armed: true,
                ..
            }
        ));

        // step 11, 12：窗口内 Skip 且推进锚点。
        for (step, expected_consecutive) in [(11, 1), (12, 2)] {
            let hook_called = AtomicUsize::new(0);
            let out = session
                .run_step(
                    &compactor,
                    CompactionStepRequest {
                        messages: &msgs,
                        prev_summary: None,
                        llm_reported_input_tokens: Some(800),
                        focus: None,
                        force: false,
                        model_step: step,
                        window: Some(128_000),
                    },
                    |_| {
                        hook_called.fetch_add(1, Ordering::Relaxed);
                        async { PreCompactVerdict::default() }
                    },
                )
                .await
                .unwrap();
            match out {
                CompactionStepOutcome::SkippedRapidRefill {
                    consecutive,
                    reminder,
                    ..
                } => {
                    assert_eq!(consecutive, expected_consecutive);
                    assert!(reminder.contains("<system-reminder>"));
                }
                other => panic!("期望 SkippedRapidRefill，实际 {other:?}"),
            }
            assert_eq!(hook_called.load(Ordering::Relaxed), 0);
        }

        // 但手动 force=true 在同一步必须穿透守卫，并且事件 before_tokens == u32::MAX。
        let forced = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: None,
                    focus: Some("保留错误行"),
                    force: true,
                    model_step: 12,
                    window: Some(128_000),
                },
                |trigger| {
                    assert_eq!(trigger, "manual");
                    async { PreCompactVerdict::default() }
                },
            )
            .await
            .unwrap();
        match forced {
            CompactionStepOutcome::Applied { event, .. } => {
                assert_eq!(event.before_tokens, u32::MAX);
            }
            other => panic!("期望 force Applied，实际 {other:?}"),
        }

        // step 13：第 3 次（window=3）触发 Abort。
        let err = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(800),
                    focus: None,
                    force: false,
                    model_step: 13,
                    window: Some(128_000),
                },
                |_| async { PreCompactVerdict::default() },
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CompactionStepError::RapidRefillAborted {
                consecutive: 3,
                window_steps: RAPID_REFILL_WINDOW_STEPS,
                model_step: 13,
            }
        );
    }

    #[tokio::test]
    async fn window_full_unprunable_returns_error() {
        let session = CompactionSession::new();
        let compactor = test_compactor(500);
        let msgs = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("一条极长但位于首条固定保留区的用户消息")],
        })];

        let err = session
            .run_step(
                &compactor,
                CompactionStepRequest {
                    messages: &msgs,
                    prev_summary: None,
                    llm_reported_input_tokens: Some(2_000),
                    focus: None,
                    force: false,
                    model_step: 1,
                    window: Some(1_500),
                },
                |_| async { PreCompactVerdict::default() },
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CompactionStepError::WindowFullUnprunable {
                window: 1_500,
                observed: 2_000,
                threshold: 500,
            }
        );
    }
}
