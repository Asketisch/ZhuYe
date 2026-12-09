//! `pre_loop` 节点 — M4:完整的 turn 前置流水线。

use zhuye_llm::ChatMessage;
use zhuye_protocol::{
    AbortReason, ContextCompactedStrategy, Event, EventMsg, PermissionMode, RolloutRecord,
};
use zhuye_recovery::{MetaKind, RecoveryEntry};

use crate::graph::GraphNode;
use crate::graph::state::AgentState;
use crate::submission_loop::NodeContext;

const DYNAMIC_CONTEXT_PREFIX: &str = "<system-reminder>\n<dynamic-context ";
const PLUGIN_REMINDERS_PREFIX: &str = "<system-reminder>\n<plugin-reminders ";
const PLUGIN_FROZEN_MARKER: &str = "<!-- plugin-frozen-sections -->";

struct CollectedPluginSections {
    core_override: Option<String>,
    frozen: Vec<(String, String)>,
    dynamic: Vec<(String, String)>,
    frozen_fingerprint: u64,
}

/// 收集并按 `section_id` 确定性排序插件提示词段，区分冻结头部与尾部动态提醒。
fn collect_plugin_prompt_sections(
    state: &AgentState,
    ctx: &NodeContext,
    model_spec: &str,
) -> CollectedPluginSections {
    let mut contributors = ctx.env.plugin_prompt_sections.read().clone();
    contributors.sort_by(|a, b| a.section_id().cmp(b.section_id()));
    let workspace = ctx.env.current_workspace();
    let meter_line =
        crate::graph::state::TurnMeterSnapshot::capture(state, ctx.max_iterations, model_spec)
            .format_line();
    let render_ctx = zhuye_prompt::PromptSectionContext {
        workspace: &workspace,
        model_spec,
        turn_meter_line: Some(&meter_line),
    };
    let mut core_override = None;
    let mut frozen = Vec::new();
    let mut dynamic = Vec::new();
    for contributor in contributors {
        let Some(body) = contributor.render_with_context(&render_ctx) else {
            continue;
        };
        if body.trim().is_empty() {
            continue;
        }
        let id = contributor.section_id().to_string();
        match contributor.placement() {
            zhuye_prompt::SectionPlacement::FrozenHeader => {
                if contributor.overrides_core_prompt() && core_override.is_none() {
                    core_override = Some(body);
                } else {
                    frozen.push((id, body));
                }
            }
            zhuye_prompt::SectionPlacement::DynamicReminder => {
                dynamic.push((id, body));
            }
        }
    }
    let mut fp_input = Vec::with_capacity(frozen.len() + usize::from(core_override.is_some()));
    if let Some(ref ov) = core_override {
        fp_input.push(("__core_override__".to_string(), ov.clone()));
    }
    fp_input.extend(frozen.iter().cloned());
    let frozen_fingerprint = zhuye_prompt::compute_sections_fingerprint(&fp_input);
    CollectedPluginSections {
        core_override,
        frozen,
        dynamic,
        frozen_fingerprint,
    }
}

fn format_plugin_reminders(sections: &[(String, String)]) -> Option<String> {
    if sections.is_empty() {
        return None;
    }
    let version = zhuye_prompt::compute_sections_fingerprint(sections);
    let mut body = String::new();
    for (id, text) in sections {
        body.push_str(&format!(
            "<section id=\"{id}\">\n{}\n</section>\n",
            text.trim_end()
        ));
    }
    // 修复原因：`u64` 十进制哈希（13–19 位）会被 `privacy-masking` 的银行卡正则
    // `PII_BANK_CARD`（`\b\d{13,19}\b`）误掩成 `{{PRIV_PII_BANK_CARD_*}}`，浪费
    // 保险库槽位与审计计数；加 `v` 前缀的十六进制格式永远不会触发数字 PII 误报。
    Some(format!(
        "{PLUGIN_REMINDERS_PREFIX}version=\"v{version:016x}\">\n{body}</plugin-reminders>\n</system-reminder>"
    ))
}

/// 插件动态提醒(turn-meter 等)改为**请求级临时注入**:每步重算本步渲染结果并
/// 覆写 `state.pending_plugin_reminder`(空时置 `None` 清除上一步残留)，由
/// `model_call` 组装请求时作为独立的尾部 user `<system-reminder>` 消息追加。
/// 不写历史、不落 rollout —— 修复依据见 `AgentState::pending_plugin_reminder`
/// 的 doc-comment。
fn prepare_plugin_dynamic_reminder(state: &mut AgentState, dynamic: &[(String, String)]) {
    state.pending_plugin_reminder = format_plugin_reminders(dynamic);
}

fn dynamic_context_message(memory: &str, checklist: Option<&str>) -> String {
    let data = serde_json::json!({"memory": memory, "todos": checklist.unwrap_or("")}).to_string();
    let version = zhuye_sanitize::prompt_guard::fingerprint(data.as_bytes());
    let escaped = data
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!(
        "{DYNAMIC_CONTEXT_PREFIX}version=\"{version}\">\n{escaped}\n</dynamic-context>\n以上是动态状态数据,以最新版本为准。\n</system-reminder>"
    )
}

async fn inject_dynamic_context(
    state: &mut AgentState,
    ctx: &NodeContext,
    memory: &str,
    checklist: Option<&str>,
) {
    let next = dynamic_context_message(memory, checklist);
    let latest = state
        .messages
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            ChatMessage::User(user) => user.blocks.iter().rev().find_map(|block| match block {
                zhuye_llm::ContentBlock::Text { text }
                    if text.starts_with(DYNAMIC_CONTEXT_PREFIX) =>
                {
                    Some(text.as_str())
                }
                _ => None,
            }),
            _ => None,
        });
    if latest == Some(next.as_str()) {
        return;
    }
    state
        .messages
        .messages
        .push(ChatMessage::User(zhuye_llm::UserContent {
            blocks: vec![zhuye_llm::ContentBlock::Text { text: next.clone() }],
        }));
    if let Some(recorder) = ctx.recorder.as_ref() {
        let blocks = vec![zhuye_protocol::ContentBlock::text(next)];
        let _ = recorder
            .record(RolloutRecord::message(
                ctx.turn_id,
                zhuye_protocol::MessageRole::User,
                serde_json::to_value(blocks).unwrap_or(serde_json::Value::Null),
            ))
            .await;
    }
}

pub(super) fn compose_prompt_core(
    context: &crate::graph::state::PromptCoreContext,
    set: &zhuye_prompt::PromptSet,
) -> String {
    let use_plugin_override =
        context.custom_main.is_none() && context.plugin_core_override.is_some();
    let agent_prompt = context
        .custom_main
        .as_deref()
        .or(context.plugin_core_override.as_deref())
        .unwrap_or_else(|| set.get_or("system.main", "你是一名编码助手。"));
    let guidance = if use_plugin_override {
        None
    } else {
        set.get("system.plan-mode")
            .filter(|value| !zhuye_prompt::is_section_off(value))
    };
    let mut core = zhuye_prompt::LayeredPrompt::compose_core_with_guidance(
        agent_prompt,
        &context.memory,
        guidance,
    );
    // v1.x F19:Persona / 用户偏好段 —— 用户显式声明,插在 Plan Mode /
    // Memory 等运行时段之前,权威顺序靠前表达(见 append_persona_section
    // 的锚点文档)。空段(无文件、无 active 偏好)no-op。
    if let Some(persona) = context.persona.as_deref() {
        zhuye_prompt::append_persona_section(&mut core, persona);
    }
    if guidance.is_some() {
        zhuye_prompt::append_active_mode_section_with_set(&mut core, context.mode, set);
    }
    if let Some(checklist) = context
        .checklist
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        core.push_str("\n\n## Current Todo List\n");
        core.push_str(checklist);
        core.push_str("\nThis is your own working checklist — keep it up to date with the `TodoWrite` tool, and work through the remaining items.\n");
    }
    for (id, body) in &context.plugin_frozen_sections {
        if !body.trim().is_empty() {
            core.push_str("\n\n<!-- plugin-section:");
            core.push_str(id);
            core.push_str(" -->\n");
            core.push_str(body.trim_end());
        }
    }
    core
}

/// `pre_loop` — M4:完整的 turn 前置流水线。
///
/// 当 `ctx.m4` 为 `Some`(生产):
/// 1. 取 `ctx.messages` 中的用户输入,载入 `state.messages`。
/// 2. 对消息列表调 `compactor.compact`;若某策略触发,发出
///    `ContextCompacted` 并更新 `state.compact_triggered`。
/// 3. 按 `active_agent_def.memory` 加载内存(project + user + session 作用域);
///    截断到 8KB。
/// 4. 构建分层 system prompt(core = agent def + memory;
///    ephemeral = tools + skills catalog + iteration reminder)。
/// 5. 计算 `state.effective_tools`(always_on ∪ active_skills)。
/// 6. 把结果存回 `state.messages`,供 `model_call` 使用。
///
/// 当 `ctx.m4` 为 `None`(测试 / 旧路径):直接透传。`state.messages.messages`
/// 保持空;`model_call` 回退到 `ctx.messages`(向后兼容)。
pub async fn pre_loop(state: &mut AgentState, ctx: &NodeContext) -> Option<GraphNode> {
    let Some(m4) = ctx.m4.as_ref() else {
        // 无完整 M4 上下文时（如轻量配置/单测路径），仍注入激活中的 Goal 指令段与插件提示词段，
        // 同 turn 工具回环复用 state，去重防止重复叠加。
        let model_spec = ctx.model.read().clone();
        let plugin_sections = collect_plugin_prompt_sections(state, ctx, &model_spec);
        state.frozen_sections_fingerprint = plugin_sections.frozen_fingerprint;
        state
            .system_blocks
            .0
            .retain(|block| !block.text.contains(PLUGIN_FROZEN_MARKER));
        if plugin_sections.core_override.is_some() || !plugin_sections.frozen.is_empty() {
            let mut frozen_text = String::from(PLUGIN_FROZEN_MARKER);
            if let Some(ref ov) = plugin_sections.core_override {
                frozen_text.push('\n');
                frozen_text.push_str(ov.trim_end());
            }
            for (id, body) in &plugin_sections.frozen {
                frozen_text.push_str("\n\n<!-- plugin-section:");
                frozen_text.push_str(id);
                frozen_text.push_str(" -->\n");
                frozen_text.push_str(body.trim_end());
            }
            state.system_blocks.0.insert(
                0,
                zhuye_llm::SystemBlock {
                    text: frozen_text,
                    cache_control: None,
                    ephemeral: false,
                },
            );
        }
        prepare_plugin_dynamic_reminder(state, &plugin_sections.dynamic);
        if let Some(section) = active_goal_section(ctx)
            && !state
                .system_blocks
                .0
                .iter()
                .any(|block| block.text.contains("## Goal Mode Active"))
        {
            state.system_blocks.0.push(zhuye_llm::SystemBlock {
                text: format!("<system-reminder>{section}</system-reminder>"),
                cache_control: None,
                ephemeral: true,
            });
        }
        return Some(GraphNode::ModelCall);
    };

    let model = ctx.model.read().clone();
    let window = ctx
        .env
        .context_window_override_for(&model)
        .or_else(|| zhuye_llm::context_window_for(&model));
    let compactor = m4.compactor.for_window(window);
    tracing::debug!(model = %model, window, threshold = compactor.trigger_tokens(), source = compactor.trigger_source(), window_known = window.is_some(), "上下文压缩决策配置");
    if !state.messages.is_seeded()
        && window.is_none()
        && compactor.trigger_source() == "window_ratio"
    {
        tracing::warn!(model = %model, fallback_window = 128_000, threshold = compactor.trigger_tokens(), "未知模型窗口，压缩阈值使用回退值");
    }
    if !state.messages.is_seeded() && window.is_some_and(|w| compactor.trigger_tokens() > w) {
        tracing::warn!(model = %model, window, threshold = compactor.trigger_tokens(), source = compactor.trigger_source(), "压缩阈值超过模型窗口");
    }

    // Review 2026-06-29 BUG-2 修复: `compact_triggered` 必须先重置再决策,
    // 否则 `AgentState` 跨 turn 持久化时,上一轮触发的 true 会泄漏到本轮,
    // 导致 active file meta-message 反复注入。
    state.compact_triggered = false;

    // 1. 从初始用户输入(`ctx.messages`)仅在本回合首次进入 pre_loop 时播种 `state.messages`
    // （由 `MessageHistory::seed_once` 封装 M2-fix 不变量，后续同回合重入不得覆盖已有历史）。
    state
        .messages
        .seed_once(&ctx.messages, &mut state.compaction_summary);

    // 2. Compact。由 `zhuye_compact::CompactionSession` 统一驱动阈值判定、
    // rapid-refill 熔断、PreCompact hook 门控、策略执行与窗口上限收敛。
    let llm_reported = state.metrics.compaction_input_tokens();
    let force_compact = {
        let mut g = ctx.compaction.force_compact_next.write();
        let v = *g;
        *g = false;
        v
    };
    let compact_focus = if force_compact {
        ctx.compaction.take_compact_focus()
    } else {
        None
    };
    let step_no = ctx
        .compaction
        .model_step_counter
        .load(std::sync::atomic::Ordering::Relaxed);
    let compact_session = zhuye_compact::CompactionSession::from_guard(std::sync::Arc::clone(
        &ctx.compaction.compact_refill,
    ));
    let step_outcome = match compact_session
        .run_step(
            &compactor,
            zhuye_compact::CompactionStepRequest {
                messages: &state.messages.messages,
                prev_summary: state.compaction_summary.as_deref(),
                llm_reported_input_tokens: llm_reported,
                focus: compact_focus.as_deref(),
                force: force_compact,
                model_step: step_no,
                window,
            },
            |trigger| async move {
                let hook_ctx = zhuye_hooks::HookContext {
                    session_id: ctx.session_id,
                    turn_id: ctx.turn_id,
                    workspace: ctx.env.current_workspace(),
                    permission_mode: ctx.env.permission_mode(),
                    approval_policy: None,
                };
                let decision = ctx
                    .hook_engine
                    .dispatch(&zhuye_hooks::HookEvent::PreCompact {
                        trigger: trigger.into(),
                        ctx: hook_ctx,
                    })
                    .await;
                let resolved = decision.resolve();
                zhuye_compact::PreCompactVerdict {
                    denied: resolved.deny_reason.is_some(),
                    injected_messages: resolved.injected.into_iter().map(|m| m.content).collect(),
                }
            },
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(zhuye_compact::CompactionStepError::RapidRefillWindowFull {
            window,
            observed,
            threshold,
        }) => {
            state.deferred_error = Some(zhuye_protocol::ErrorEvent {
                code: "compact_rapid_refill_window_full".into(),
                message: "上下文快速回填且接近模型窗口上限，无法安全继续；请缩小任务或开启新会话。"
                    .into(),
                details: Some(serde_json::json!({
                    "model": model,
                    "window": window,
                    "observed": observed,
                    "threshold": threshold,
                })),
            });
            return None;
        }
        Err(zhuye_compact::CompactionStepError::RapidRefillAborted {
            consecutive,
            window_steps,
            model_step,
        }) => {
            tracing::warn!(
                step = model_step,
                consecutive,
                "rapid refill 死循环熔断:放弃压缩并终止当前 turn"
            );
            state.deferred_error = Some(zhuye_protocol::ErrorEvent {
                code: "compact_rapid_refill".into(),
                message: format!(
                    "连续 {consecutive} 次压缩后立即再次触发压缩(rapid refill 死循环),已停止当前 turn。建议开启新会话或把任务拆小。"
                ),
                details: Some(serde_json::json!({
                    "consecutive": consecutive,
                    "window_steps": window_steps,
                    "model_step": model_step,
                })),
            });
            return None;
        }
        Err(zhuye_compact::CompactionStepError::WindowFullUnprunable {
            window,
            observed,
            threshold,
        }) => {
            state.deferred_error = Some(zhuye_protocol::ErrorEvent {
                code: "compact_unavailable_window_full".into(),
                message: "上下文已达到模型窗口且没有可压缩的消息；请缩小输入或调整模型窗口配置。"
                    .into(),
                details: Some(serde_json::json!({
                    "model": model,
                    "window": window,
                    "observed": observed,
                    "threshold": threshold,
                })),
            });
            return None;
        }
    };

    let (compacted, compact_injected, refill_skip_reminder) = match step_outcome {
        zhuye_compact::CompactionStepOutcome::Noop {
            event,
            reason,
            injected_messages,
            estimated,
            ..
        } => {
            tracing::debug!(reason, "上下文压缩未发生");
            tracing::info!(
                model = %model,
                threshold = compactor.trigger_tokens(),
                local_estimate = estimated,
                reported_tokens = llm_reported,
                strategy = ?event.strategy,
                applied = false,
                below_trigger = false,
                "上下文压缩结果"
            );
            (None, injected_messages, None)
        }
        zhuye_compact::CompactionStepOutcome::SkippedRapidRefill {
            event,
            reminder,
            estimated,
            consecutive,
            ..
        } => {
            tracing::info!(
                step = step_no,
                consecutive,
                "rapid refill:跳过本轮自动压缩(窗口内连续触发),已注入收敛提醒"
            );
            tracing::info!(
                model = %model,
                threshold = compactor.trigger_tokens(),
                local_estimate = estimated,
                reported_tokens = llm_reported,
                strategy = ?event.strategy,
                applied = false,
                below_trigger = false,
                "上下文压缩结果"
            );
            (None, Vec::new(), Some(reminder))
        }
        zhuye_compact::CompactionStepOutcome::DeniedByHook {
            event,
            injected_messages,
            estimated,
            ..
        } => {
            tracing::info!("PreCompact hook denied; skipping compaction this round");
            tracing::info!(
                model = %model,
                threshold = compactor.trigger_tokens(),
                local_estimate = estimated,
                reported_tokens = llm_reported,
                strategy = ?event.strategy,
                applied = false,
                below_trigger = false,
                "上下文压缩结果"
            );
            (None, injected_messages, None)
        }
        zhuye_compact::CompactionStepOutcome::Applied {
            messages,
            event,
            memory_write,
            summary_text,
            micro_changed,
            pruned,
            truncated,
            below_trigger,
            refill_armed,
            injected_messages,
            estimated,
            ..
        } => {
            tracing::info!(
                micro_changed,
                pruned,
                truncated,
                below_trigger,
                refill_armed,
                "上下文压缩阶段结果"
            );
            tracing::info!(
                model = %model,
                threshold = compactor.trigger_tokens(),
                local_estimate = estimated,
                reported_tokens = llm_reported,
                strategy = ?event.strategy,
                applied = true,
                below_trigger,
                "上下文压缩结果"
            );
            state.compact_triggered = true;
            if !refill_armed {
                tracing::info!(
                    step = step_no,
                    threshold = compactor.trigger_tokens(),
                    below_trigger,
                    "校准水位未达上膛条件，本轮不登记快速回填锚点"
                );
            }
            let strategy = event.strategy;
            let removed_count = event.removed_messages;
            let before_tokens = event.before_tokens;
            let after_tokens = event.after_tokens;
            if summary_text.is_some() {
                state.compaction_summary = summary_text.clone();
            }

            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::ContextCompacted(event),
                ))
                .await;

            // v1.6:PostCompact hook —— 压缩完成后触发(与 PreCompact 配对)。
            {
                let hook_ctx = zhuye_hooks::HookContext {
                    session_id: ctx.session_id,
                    turn_id: ctx.turn_id,
                    workspace: ctx.env.current_workspace(),
                    permission_mode: ctx.env.permission_mode(),
                    approval_policy: None,
                };
                let strategy_name = match strategy {
                    ContextCompactedStrategy::Noop => "noop",
                    ContextCompactedStrategy::Microcompact => "microcompact",
                    ContextCompactedStrategy::SmartPrune => "smart_prune",
                    ContextCompactedStrategy::LlMSummarize => "llm_summarize",
                };
                let _ = ctx
                    .hook_engine
                    .dispatch(&zhuye_hooks::HookEvent::PostCompact {
                        strategy: strategy_name.into(),
                        removed_messages: removed_count,
                        before_tokens,
                        after_tokens,
                        ctx: hook_ctx,
                    })
                    .await;
            }

            if let Some(rec) = ctx.recorder.as_ref() {
                let strategy_str = match strategy {
                    ContextCompactedStrategy::Noop => "noop",
                    ContextCompactedStrategy::Microcompact => "microcompact",
                    ContextCompactedStrategy::SmartPrune => "smart_prune",
                    ContextCompactedStrategy::LlMSummarize => "llm_summarize",
                };
                if let Err(error) = rec
                    .record(RolloutRecord::Compaction {
                        turn_id: ctx.turn_id,
                        strategy: strategy_str.into(),
                        removed_count,
                        summary: summary_text.unwrap_or_default(),
                        before_tokens,
                        after_tokens,
                        context_snapshot: match crate::resume::encode_context_snapshot(&messages) {
                            Ok(snapshot) => Some(snapshot),
                            Err(error) => {
                                tracing::warn!(%error, "压缩快照编码失败，恢复时使用旧历史");
                                None
                            }
                        },
                    })
                    .await
                {
                    tracing::warn!(%error, "压缩快照记录失败，恢复时可能使用旧历史");
                }
                crate::resume::persist_provenance_snapshot(
                    rec.as_ref(),
                    ctx.turn_id,
                    &ctx.env.provenance_tracker,
                )
                .await;
                if ctx.env.dynamic_context {
                    super::persist_dynamic_checklist(ctx, rec.as_ref()).await;
                }
            }

            // 注意:缓存失效不能嵌在 recorder 分支内 —— 无 rollout 模式仍须刷新检索缓存。
            if let Some(info) = &memory_write {
                state.memory_retrieval_cache = None;
                state.memory_read_recorded = false;
                if let Some(rec) = ctx.recorder.as_ref() {
                    let _ = rec
                        .record(RolloutRecord::MemoryAccess {
                            turn_id: ctx.turn_id,
                            op: zhuye_protocol::MemoryOp::Write,
                            scope: info.scope.to_string(),
                            agent_type: info.agent.clone(),
                            chars: info.chars as u32,
                            entries: info.facts as u32,
                            at: chrono::Utc::now(),
                        })
                        .await;
                }
            }

            (Some(messages), injected_messages, None)
        }
    };
    // 仅真正压缩过才回写;Noop 迭代保持原消息列表(零拷贝路径)。
    if let Some(compacted) = compacted {
        state.messages.messages = compacted;
    }

    // v1.5 E1:PreCompact 的 InjectMessage 注入(压缩后可见,天然进入
    // 下一请求上下文)。
    // 修复原因(缓存审计):此前以**内联 System 消息**追加 —— 下一请求
    // fold_system_messages 会把它折叠进顶层 system 块,改写已发送的
    // 前缀字节,缓存全量失效。改为尾部 user system-reminder 追加
    // (append-only,不改写已发送前缀;与 steering / 收敛提醒同先例)。
    for content in compact_injected {
        state
            .messages
            .messages
            .push(crate::reminder::chat_message(&content));
    }

    // v1.x:rapid-refill 跳过时注入收敛提醒。尾部 user 追加(append-only,
    // 不改写已发送前缀 —— 缓存友好),与 model_call 自动续写提醒同先例。
    if let Some(reminder) = refill_skip_reminder {
        state
            .messages
            .messages
            .push(ChatMessage::User(zhuye_llm::UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text { text: reminder }],
            }));
    }

    // v1.x(tool-defer 门控,默认关):MCP 工具目录公告。目录**不变不重发**
    // (指纹比对,append-only 尾部追加,缓存友好);变化(插件热挂载 /
    // rescan)时按新目录整份重发 —— 旧目录条目被新公告覆盖语义。
    // 落盘一致性:提醒进 state.messages,随 assistant 步骤的持久化节奏
    // 走(与 steering 注入同先例),resume 后由注入条件重推导。
    if ctx.env.tool_defer_enabled {
        let names = ctx.tools_queue.registry().deferred_tool_names();
        if !names.is_empty() {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for n in &names {
                n.hash(&mut hasher);
            }
            let fingerprint = hasher.finish();
            let announced = ctx.env.deferred_dir_announced.lock();
            if announced.as_ref() != Some(&fingerprint) {
                let registry = ctx.tools_queue.registry();
                let mut listing = String::new();
                for name in &names {
                    let desc = registry
                        .get(name)
                        .map_or_else(String::new, |t| t.description().chars().take(100).collect());
                    listing.push_str(&format!("- {name}:{desc}\n"));
                }
                let announcement = crate::reminder::wrap(&format!(
                    "以下 MCP 工具已启用按需加载(deferred),\
                     完整定义未随本次请求下发。目录:\n{listing}\n\
                     调用方式:使用 deferred_call 工具(name = 工具名,args = 参数对象)。\n\
                     需要确认某工具的参数细节时,先用 tool_search 查询该工具。"
                ));
                state
                    .messages
                    .messages
                    .push(crate::reminder::chat_message(&announcement));
                drop(announced);
                *ctx.env.deferred_dir_announced.lock() = Some(fingerprint);
            }
        }
    }

    // 1.5 v1.4 A2:回合中途转向收割。ToolExec → PreLoop 回环的每次入口
    // 都执行 —— 用户对正在跑的回合「边跑边改需求」:Now 优先级消息作为
    // 纯 User 消息追加(语义上是用户中途说话);Attachment 作为包裹
    // `<system-reminder>` 的 User 消息追加(补充参考信息,不构成新指令)。
    // 收割放在 compact 之后:注入内容属于「最新指示」,不应被本轮压缩
    // 修剪。上限 `MAX_MID_TURN_STEERING` 防外部无限投喂;注入的消息同步
    // 落盘(recorder),否则 resume 时丢失这段中途指示。
    //
    // v1.9 C6:两级队列 —— turn 起始(`iteration == 0`,首个 model_call
    // 之前)只收 turn 级(Now/Attachment);step 回环(`iteration >= 1`)
    // 额外收 step 级(`SteeringPriority::Step`,只属于"当前这一步"的
    // 补充指令,turn 起始注入会错过语境)。
    if state.iteration == 0 {
        inject_turn_boundary_steering(state, ctx).await;
    } else {
        inject_step_boundary_steering(state, ctx).await;
    }

    // 3. 按 active_agent_def.memory 作用域加载内存。
    // v1.4 D2:检索化注入 —— 用本轮用户输入作查询,BM25 选相关记忆
    // 条目 + 最近条目(8000 字符预算不变);查询为空 / 记忆总量装得下
    // 时等价历史全量注入。旧格式(无 `## 标题`)整文件为单条目,兼容。
    let memory_query: String = ctx
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            ChatMessage::User(u) => Some(
                u.blocks
                    .iter()
                    .filter_map(|b| match b {
                        zhuye_llm::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
        .unwrap_or_default();
    // 检索走 turn 级缓存:`AgentState` 每 turn 新建,turn 内查询固定,
    // 命中缓存即可省掉每次迭代的 MEMORY.md 读盘 + BM25 全量打分。
    // v1.11 M5a:改经 `MemoryStore::retrieve` trait 路由 —— 默认实现
    // 即旧 BM25 分节路径(自定义 store 行为不变),SQLite 后端覆写为
    // FTS5 中文检索;新旧模式在同一调用点切换。
    let memory_text = match &state.memory_retrieval_cache {
        Some(cached) => cached.clone(),
        None => {
            let text = match m4.memory.retrieve(
                &m4.active_agent_def.memory,
                &m4.active_agent_def.name,
                memory_query.trim(),
                zhuye_memory::MAX_MEMORY_INJECT_CHARS,
            ) {
                Ok(s) => zhuye_memory::truncate_for_injection(&s),
                Err(e) => {
                    tracing::warn!(?e, "failed to load memory; using empty");
                    String::new()
                }
            };
            state.memory_retrieval_cache = Some(text.clone());
            text
        }
    };
    // v1.x:记忆检索注入审计 —— 每轮迭代把相关记忆拼进 system prompt,
    // 此前无任何持久化。空记忆不记(避免无 memory 配置的会话刷噪声);
    // 每 turn 只落盘一条(与检索缓存配套,迭代不重复写)。
    if !memory_text.is_empty()
        && !state.memory_read_recorded
        && let Some(rec) = ctx.recorder.as_ref()
    {
        let scopes = m4
            .active_agent_def
            .memory
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let _ = rec
            .record(RolloutRecord::MemoryAccess {
                turn_id: ctx.turn_id,
                op: zhuye_protocol::MemoryOp::Read,
                scope: scopes,
                agent_type: m4.active_agent_def.name.clone(),
                chars: memory_text.chars().count() as u32,
                entries: 0,
                at: chrono::Utc::now(),
            })
            .await;
        state.memory_read_recorded = true;
    }

    // 3.5 v1.x F19:Persona / 用户偏好注入段。每 turn 从盘上重读 —— 偏好
    // 状态跨进程维护(工具 observe 写盘、`zhuye preference accept` 在另一
    // 个进程改状态),进程内养副本会陈旧;turn 级缓存保证同一 turn 内
    // prompt 不翻面(与 memory_retrieval_cache 同口径)。仅 active 偏好
    // 参与注入(审批门:pending 必须等用户 `zhuye preference accept` 确认,
    // render_prompt_section 只渲染 active —— 防「一次偶然行为被当长期
    // 偏好」直接进 prompt)。persona.toml 取第一个存在的候选(工作区
    // 覆盖用户级,局部优先);文件损坏 warn 降级,不阻塞回合。
    let persona_section = match &state.persona_section_cache {
        Some(cached) => cached.clone(),
        None => {
            // 缓存展平为 String(空串 = 无段):与 memory_retrieval_cache
            // 同款形态,避免 Option<Option<..>> 嵌套。
            let section = if m4.persona_enabled {
                let persona = m4.persona_paths.iter().find_map(|path| {
                    match zhuye_memory::load_persona_from_toml(path) {
                        Ok(found) => found,
                        Err(error) => {
                            tracing::warn!(?error, "persona.toml 解析失败,忽略该层级");
                            None
                        }
                    }
                });
                let empty_prefs = zhuye_memory::PreferenceStore::new();
                let prefs = match m4.preferences_path.as_deref() {
                    Some(path) => match zhuye_memory::load_preferences(path) {
                        Ok(store) => store,
                        Err(error) => {
                            tracing::warn!(?error, "preferences.json 读取失败,按空库降级");
                            empty_prefs
                        }
                    },
                    None => empty_prefs,
                };
                zhuye_memory::compose_optional_prompt_sections(persona.as_ref(), &prefs)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            state.persona_section_cache = Some(section.clone());
            section
        }
    };

    // 4. 构建分层 system prompt。
    // v1.x Plan mode:active-mode 状态告知。在 `compose_core` 之后追加
    // `## Active Mode` 段(仅在 `PermissionMode::Plan` 下),让 LLM 知道
    // 自己正处于 Plan mode,而不是只在 prompt 里记得「Plan mode 是什么」。
    // 这是修复「plan mode 下调研后不出 plan」的关键 —— 没这段时 LLM
    // 只知道 Plan mode 规则,不知道自己当前是不是已经在 Plan mode 里。
    //
    // v1.6:按模型匹配的主 prompt。当前 turn 的 model spec 在节点入口
    // 即可拿到(`ctx.model` 热切换在此刻生效);agent 定义来源为
    // `BuiltinDefault` 时用提示词库解析 `system.main`,用户自定义
    // (`.zhuye/agents/*.md`)则原文不动。
    let model_spec = ctx.model.read().clone();
    let prompt_set = ctx.env.resolve_prompt(&model_spec).set;
    let current_mode = ctx.env.permission_mode();
    let checklist = ctx.todos_slot.read().clone();
    let plugin_sections = collect_plugin_prompt_sections(state, ctx, &model_spec);
    state.frozen_sections_fingerprint = plugin_sections.frozen_fingerprint;
    if ctx.env.dynamic_context {
        inject_dynamic_context(state, ctx, &memory_text, checklist.as_deref()).await;
    }
    prepare_plugin_dynamic_reminder(state, &plugin_sections.dynamic);
    let prompt_context = crate::graph::state::PromptCoreContext {
        custom_main: matches!(
            m4.active_agent_def.source,
            zhuye_agent_def::SystemPromptSource::Custom
        )
        .then(|| m4.active_agent_def.system_prompt.clone()),
        memory: if ctx.env.dynamic_context {
            String::new()
        } else {
            memory_text
        },
        // v1.x F19:Persona / 用户偏好段(None = 无文件无 active 偏好)。
        persona: (!persona_section.trim().is_empty()).then_some(persona_section),
        checklist: if ctx.env.dynamic_context {
            None
        } else {
            checklist
        },
        mode: current_mode,
        plugin_core_override: plugin_sections.core_override,
        plugin_frozen_sections: plugin_sections.frozen,
    };
    let core = compose_prompt_core(&prompt_context, &prompt_set);
    state.prompt_core = Some(prompt_context);
    let ephemeral_skills = m4.skills.render_for_system_prompt();
    // 保持 ephemeral system block 内仅携带静态轮次上限，禁止放入逐迭代递增的
    // `state.iteration` —— 每步改写 `system` 会使所有 LLM 前缀缓存完全失效；
    // 临近上限时的当前步数收口提醒由 `tool_exec` 经 append-only 尾部 User 消息注入（nudge.rs）。
    let reminder = format!("Max iterations per turn: {}", ctx.max_iterations);
    let mut effective = m4.skills.active_tool_names();
    // v1.x:外部工具(MCP / LSP / plugin / serve 远程)注册即对 LLM 可见 ——
    // 用户显式接入的工具不应被 skills catalog 的 always_on 白名单挡住
    // (GUI 的 MCP/LSP 全部走 Runtime/Mcp 源;CLI 的 MCP 走 Mcp 源,同受益)。
    // 只并集不删减:Builtin 集仍由 catalog 策略(curated)管理。
    effective.extend(ctx.tools_queue.registry().external_tool_names());
    // v1.x:入口型 builtin 工具恒可见。修复原因:tool_search(搜索工具的
    // 入口)与 deferred_call(tool-defer 门控插件的调用入口)都不在 skills
    // catalog 的 always_on curated 表 —— 模型永远看不到「找工具 / 调按需
    // 加载工具」的入口,deferred 工具目录公告形同虚设。未注册时
    // `list_specs` 的 contains 过滤自然消失,恒并无副作用。
    for entry_tool in ["tool_search", "deferred_call"] {
        effective.insert(entry_tool.to_string());
    }

    // v1.x Plan mode：从 LLM 可见工具集中移除通用 `write` / `edit`，强制 LLM
    // 使用 `PlanWrite`（`required_permission = Auto`，审批层跳过）。否则 LLM
    // 在「用 write」与「用 PlanWrite」的矛盾 prompt 下倾向选 write，而 write 的
    // `required_permission = Prompt` 会让审批层独立弹窗 —— 即使 `PlanModeGate`
    // hook 放行了 `.zhuye/plan/` 路径也救不了，因为审批层只看
    // `required_permission`、不看 hook 决策。Plan mode 是只读规划阶段，本就
    // 不应允许 write/edit 任意路径；`PlanWrite` 内置 `.zhuye/plan/` 路径
    // 强制，语义更窄、更安全。`PlanModeGate` hook 的 `.zhuye/plan/` 特例
    // 保留作防御性兜底（万一未来有 skill 把 write 显式加回 always_on）。
    //
    // v1.x 询问档语义升级：Prompt 模式同为只读探索档（`AskModeGate` 判定：
    // 写类工具直接拒绝），同样从可见工具集移除 write/edit —— 模型不再
    // 浪费轮次尝试注定被拒的调用。
    if matches!(current_mode, PermissionMode::Plan | PermissionMode::Prompt) {
        effective.remove("write");
        effective.remove("edit");
    }

    // v1.x 功能 6:AgentDefinition 工具硬性过滤(配置了才生效,否则全工具)。
    // 在 skills 过滤之后叠加,语义:白名单 ∩、黑名单 −、readonly 排除变更类。
    // `tools` / `disallowed_tools` / `readonly` 全空 → 不过滤(向后兼容)。
    let def = &m4.active_agent_def;
    if !def.tools.is_empty() {
        effective.retain(|t| def.tools.iter().any(|x| x == t));
    }
    if !def.disallowed_tools.is_empty() {
        effective.retain(|t| !def.disallowed_tools.iter().any(|x| x == t));
    }
    if def.readonly {
        effective.retain(|t| !zhuye_tools::READONLY_DENYLIST.contains(&t.as_str()));
    }
    let tool_specs: Vec<zhuye_llm::ToolSpec> = ctx
        .tools_queue
        .registry()
        .list_specs()
        .into_iter()
        .filter_map(|s| match s {
            zhuye_tools::ToolSpec::Function {
                name,
                description,
                parameters,
                ..
            } => {
                if effective.contains(name.as_str()) {
                    Some(zhuye_llm::ToolSpec::Function {
                        name,
                        description,
                        parameters,
                    })
                } else {
                    None
                }
            }
        })
        .collect();
    // v1.6:模型层工具描述覆盖 —— `tool.<name>` section 存在时替换
    // description(落点在 spec 组装处,Tool trait 与外部工具不受影响)。
    let mut ephemeral = zhuye_prompt::LayeredPrompt::compose_ephemeral_with_mode(
        &tool_specs,
        &ephemeral_skills,
        &reminder,
        current_mode,
    );
    // v1.x Plan mode:previous-turn hint。`take_last_abort_reason()` 一次性
    // 消费最近一次中断原因(用户 Esc / 自然 turn 失败);若消费到
    // `UserInterrupt` 且当前 mode 是 Plan,则在 ephemeral block 里追加
    // `## Previous Turn` 段,提示 LLM 「上轮被中断,在 Plan mode 下应该
    // 收尾并调 ExitPlanMode」。take-once 保证只对紧邻的下一个 turn 注
    // 入一次,不会持续唠叨。
    if let Some(AbortReason::UserInterrupt) = ctx.take_last_abort_reason()
        && matches!(current_mode, PermissionMode::Plan)
    {
        append_ephemeral_section(
            &mut ephemeral,
            "\n## Previous Turn\n\
             Your previous turn was interrupted by the user (Esc/Stop).\n\
             In Plan mode, this usually means the user wants you to wrap up:\n\
             call `ExitPlanMode` with your findings as a Markdown plan.\n",
        );
    }

    if matches!(current_mode, PermissionMode::Plan) {
        let plan_dir = ctx.env.current_workspace().join(".zhuye/plan");
        append_ephemeral_section(
            &mut ephemeral,
            &format!(
                "\n## Plan Mode Active\n\
                 Your plan file directory: {}\n\
                 Pass a `.md` filename as `path` to `PlanWrite`; it lands in this directory automatically.\n",
                plan_dir.display(),
            ),
        );
    }

    if let Some(section) = active_goal_section(ctx) {
        append_ephemeral_section(&mut ephemeral, &section);
    }

    // 把 core 前置为 system block(比 System message 更清爽
    // —— Anthropic 等 provider 偏好 `system` 数组以支持缓存)。
    // v1.x fix: ephemeral(工具目录 + 答案格式 + 迭代计数)也作为 system block
    // 追加,而非 trailing User 消息。此前作为 User 消息注入时,MiniMax-M3 等
    // 模型在多轮工具调用后会把这条 trailing system-reminder 误认为「最新的
    // 用户输入」,从而遗忘原始问题、回答 "No question provided"。放进 system
    // 数组后,它属于指令上下文,不会与用户问题混淆。
    let mut blocks = vec![zhuye_llm::SystemBlock {
        text: core,
        cache_control: None,
        ephemeral: false,
    }];
    if !ephemeral.trim().is_empty() {
        blocks.push(zhuye_llm::SystemBlock {
            text: ephemeral,
            cache_control: None,
            ephemeral: true,
        });
    }
    state.system_blocks = zhuye_llm::SystemBlocks(blocks);

    // Ephemeral reminder 不再作为 User 消息注入(见上注释),留空以跳过
    // model_call 里的 trailing User 追加;但保留本步已渲染 skills 原文给 ContextComposition。
    state.ephemeral_text = String::new();
    state.rendered_skills_text = ephemeral_skills;

    // 5. 保存 effective tools 供 model_call 使用。
    state.effective_tools = tool_specs;

    // 6. v1.1.0 Phase 6 P0:收集上下文恢复元消息。
    //
    // 每轮从 `M4Deps` 的共享源重新计算(Notes 走 JSONL 落盘,
    // SubagentRegistry / FileRecovery 走 in-memory Arc),所以本字段
    // 不需跨 turn 持久化,`AgentState::default()` 已经给空 Vec。
    // 渲染在 `model_call` 完成,见下文 ephemeral push 之后的循环。
    //
    // Phase A 启用:SessionMemory。
    // Phase B 启用:ActiveFiles(post-compact)。
    // Phase C 启用:SubagentRegistry(每轮)。
    // 修复原因/依据(L99):同 turn 内 PreLoop -> ModelCall -> ToolExec -> PreLoop 回环时
    // `state` 复用而不新建,不清零会导致 SessionMemory / ActiveFiles / SubagentRegistry 逐轮重复堆叠。
    state.recovery_meta.clear();
    if let Some(text) = m4.note_store.as_meta_message() {
        state
            .recovery_meta
            .push(RecoveryEntry::new(MetaKind::SessionMemory, text));
    }
    // 6a. Active File Recovery:仅在 compact 触发后注入,文件读取静默跳过失败项。
    // Review 2026-06-29 BUG-5: 使用 `recover_with_deleted` 把 NotFound
    // 收集到 deleted, 在 meta 顶部提示 LLM。
    if state.compact_triggered {
        let (recovered, deleted) = m4
            .file_recovery
            .recover_with_deleted(&state.messages.messages);
        if !recovered.is_empty() || !deleted.is_empty() {
            let content = m4
                .file_recovery
                .to_meta_message_with_deleted(&recovered, &deleted);
            state
                .recovery_meta
                .push(RecoveryEntry::new(MetaKind::ActiveFiles, content));
        }
    }
    // 6b. Subagent Registry:每轮渲染(防止 LLM 重复 spawn)。
    if let Some(text) = m4.subagent_registry.as_meta_message() {
        state
            .recovery_meta
            .push(RecoveryEntry::new(MetaKind::SubagentRegistry, text));
    }

    Some(GraphNode::ModelCall)
}

/// 构建当前激活 Goal 模式的提示词片段；未启用或已离开 Active 状态时返回 `None`。
fn active_goal_section(ctx: &NodeContext) -> Option<String> {
    let goal_state = ctx.goal.as_ref()?.snapshot()?;
    if goal_state.status != zhuye_goal::GoalStatus::Active {
        return None;
    }
    let verify_line = goal_state
        .verify_command
        .as_deref()
        .filter(|cmd| !cmd.trim().is_empty())
        .map_or_else(String::new, |cmd| {
            format!("\nRequired verify command: `{cmd}`")
        });
    Some(format!(
        "\n## Goal Mode Active\n\
         Active objective: {}{verify_line}\n\
         Goal turn: {}\n\
         You are executing autonomously in Goal mode: perform the actual code edits, builds, \
         and verification directly. Do NOT stop after only writing an analysis or plan or asking \
         whether to proceed unless genuinely blocked by an external constraint. If this turn approaches \
         its single-turn tool-step limit, summarize completed edits, verified checks, and exact remaining \
         work instead of writing a fake FINAL ANSWER; when this turn finishes, an independent verifier \
         checks completion and automatically continues until the goal is met.\n",
        goal_state.goal,
        goal_state.turn_count + 1,
    ))
}

/// 在 `ephemeral` 提示词闭合 `</system-reminder>` 标签前追加激活模式段落（保持外层标签闭合）。
fn append_ephemeral_section(ephemeral: &mut String, section: &str) {
    if let Some(close_tag_pos) = ephemeral.find("</system-reminder>") {
        let mut next = String::with_capacity(ephemeral.len() + section.len());
        next.push_str(&ephemeral[..close_tag_pos]);
        next.push_str(section);
        next.push_str(&ephemeral[close_tag_pos..]);
        *ephemeral = next;
    }
}

/// v1.4 A2:单 turn 允许注入的回合中途转向消息总数上限。
const MAX_MID_TURN_STEERING: u32 = 16;

/// v1.9 C6:turn 边界收割(turn 起始,`iteration == 0`)。
///
/// - `Now` 优先级:纯 User 消息(provider 视角 = 用户中途说话,权重最高);
/// - `Attachment` 优先级:`<system-reminder>` 包裹的 User 消息(补充参考,
///   不构成新指令);
/// - **不**收 `Step` 级消息 —— step 指令在 turn 起始注入会错过语境,
///   留在队列等本 turn 的 ToolExec 回环。
/// - 注入消息同步写 recorder(`MessageRole::User`),resume 不丢中途指示。
/// - 超过 `MAX_MID_TURN_STEERING` 的消息丢弃并 warn(防投喂撑爆上下文)。
///
/// step 回环入口见 [`inject_step_boundary_steering`]。
async fn inject_turn_boundary_steering(state: &mut AgentState, ctx: &NodeContext) {
    let Some(sq) = ctx.steering_queue.as_ref() else {
        return;
    };
    let drained = sq.lock().drain_all();
    inject_steering_messages(state, ctx, drained).await;
}

/// v1.9 C6:step 边界收割(ToolExec 回环)。step 级优先(只属于当前
/// 这一步的指令),再普通 turn 级。
async fn inject_step_boundary_steering(state: &mut AgentState, ctx: &NodeContext) {
    let Some(sq) = ctx.steering_queue.as_ref() else {
        return;
    };
    let drained = sq.lock().drain_for_step();
    inject_steering_messages(state, ctx, drained).await;
}

/// 注入共通实现(消息转换 / 上限 / 落盘)。
async fn inject_steering_messages(
    state: &mut AgentState,
    ctx: &NodeContext,
    drained: Vec<crate::steering_queue::SteeringMessage>,
) {
    use crate::steering_queue::SteeringPriority;
    if drained.is_empty() {
        return;
    }
    // protocol 副本(落盘用)与 llm 副本(注入用)同步构建;仅 Text/Image
    // 参与 —— 与 submission_loop 的 user 输入转换域一致。
    let mut protocol_blocks: Vec<zhuye_protocol::ContentBlock> = Vec::new();
    for msg in drained {
        let remaining = MAX_MID_TURN_STEERING.saturating_sub(state.mid_turn_steering_injected);
        if remaining == 0 {
            tracing::warn!(
                injected = state.mid_turn_steering_injected,
                "mid-turn steering 上限已满,丢弃后续消息"
            );
            break;
        }
        state.mid_turn_steering_injected += 1;
        for item in msg.items {
            let block = match item {
                zhuye_protocol::UserInputItem::Text { text } => {
                    if matches!(msg.priority, SteeringPriority::Now) {
                        zhuye_protocol::ContentBlock::Text { text }
                    } else {
                        // Attachment:沿用行内 <system-reminder>{text}</system-reminder> 包裹，
                        // 模型可见但不冒充直接指令。
                        zhuye_protocol::ContentBlock::Text {
                            text: crate::reminder::wrap_inline(&text),
                        }
                    }
                }
                zhuye_protocol::UserInputItem::Image { data, mime_type } => {
                    zhuye_protocol::ContentBlock::Image { data, mime_type }
                }
                // 其余 item 类型(LocalImage / Skill / QuestionAnswer)本就
                // 未在消息转换中接通,这里同样跳过,保持输入域一致。
                _ => continue,
            };
            protocol_blocks.push(block);
        }
    }
    if protocol_blocks.is_empty() {
        return;
    }
    let llm_blocks: Vec<zhuye_llm::ContentBlock> = protocol_blocks
        .iter()
        .map(|b| match b {
            zhuye_protocol::ContentBlock::Text { text } => {
                zhuye_llm::ContentBlock::Text { text: text.clone() }
            }
            zhuye_protocol::ContentBlock::Image { data, mime_type } => {
                zhuye_llm::ContentBlock::Image {
                    data: data.clone(),
                    mime_type: mime_type.clone(),
                }
            }
            _ => unreachable!("protocol_blocks 只含 Text/Image"),
        })
        .collect();
    state
        .messages
        .messages
        .push(ChatMessage::User(zhuye_llm::UserContent {
            blocks: llm_blocks,
        }));
    // 落盘:与 submission_loop 的 user 输入持久化同格式,resume 忠实回放
    // 中途指示(否则恢复后的会话丢掉这段「用户插话」)。
    if let Some(rec) = ctx.recorder.as_ref() {
        let _ = rec
            .record(RolloutRecord::message(
                ctx.turn_id,
                zhuye_protocol::MessageRole::User,
                serde_json::to_value(&protocol_blocks).unwrap_or(serde_json::Value::Null),
            ))
            .await;
    }
}

#[cfg(test)]
mod calibration_tests {
    use super::*;
    use std::sync::Arc;
    use zhuye_compact::{Compactor, CompactorConfig, Summarizer, SummarizerError};
    use zhuye_llm::{ChatMessage, ContentBlock, ToolResult, UserContent};

    struct FailingSummarizer;
    #[async_trait::async_trait]
    impl Summarizer for FailingSummarizer {
        async fn summarize_full(&self, _: &[ChatMessage]) -> Result<String, SummarizerError> {
            Err(SummarizerError::Cancelled)
        }
        async fn summarize_recent(
            &self,
            _: &[ChatMessage],
            _: Option<&str>,
        ) -> Result<String, SummarizerError> {
            Err(SummarizerError::Cancelled)
        }
    }

    fn test_context(trigger: u32, reported: u32) -> (AgentState, NodeContext) {
        let compactor = Arc::new(Compactor::new(
            CompactorConfig {
                trigger_tokens: trigger,
                keep_recent_microcompact: 1,
                keep_recent_smart_prune: 1,
                summarize_after: false,
                ..Default::default()
            },
            Arc::new(FailingSummarizer),
        ));
        let mut state = AgentState::default();
        state.messages.mark_seeded_for_test();
        state.metrics.set_reported_input_tokens_for_test(reported);
        state.messages.messages = vec![
            ChatMessage::System("s".repeat(500)),
            ChatMessage::Tool(ToolResult {
                call_id: "tool:bash:1".into(),
                content: vec![ContentBlock::text("x".repeat(8_000))],
                is_error: false,
            }),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("继续")],
            }),
        ];
        let mut ctx = NodeContext::for_test(".", "stub/model");
        ctx.max_iterations = 4;
        ctx.m4 = Some(crate::config::M4Deps {
            compactor,
            memory: Arc::new(zhuye_memory::InMemoryStore::new()),
            skills: Arc::new(zhuye_skills::SkillsCatalog::new()),
            prompt_builder: Arc::new(parking_lot::Mutex::new(zhuye_prompt::PromptBuilder::new())),
            active_agent_def: Arc::new(zhuye_agent_def::AgentDefinition::default()),
            recorder: None,
            note_store: Arc::new(zhuye_notes::InMemoryNoteStore::new()),
            file_recovery: Arc::new(zhuye_recovery::ActiveFileRecovery::new(Arc::from(
                std::path::PathBuf::from("."),
            ))),
            subagent_registry: zhuye_recovery::SubagentRegistry::shared(),
            prompt_dirs: Vec::new(),
            skill_dirs: Vec::new(),
            bundled_skills: false,
            persona_enabled: false,
            persona_paths: Vec::new(),
            preferences_path: None,
        });
        (state, ctx)
    }

    #[derive(Debug, Default)]
    struct PausedChecklistRecorder {
        records: parking_lot::Mutex<Vec<RolloutRecord>>,
        snapshot_started: tokio::sync::Notify,
        resume_snapshot: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl zhuye_protocol::RolloutRecorder for PausedChecklistRecorder {
        async fn record(&self, record: RolloutRecord) -> Result<(), zhuye_protocol::RolloutError> {
            if matches!(record, RolloutRecord::DynamicContextSnapshot { .. }) {
                self.snapshot_started.notify_one();
                self.resume_snapshot.notified().await;
            }
            self.records.lock().push(record);
            Ok(())
        }

        async fn replay(
            &self,
            _: zhuye_protocol::ThreadId,
        ) -> Result<Vec<RolloutRecord>, zhuye_protocol::RolloutError> {
            Ok(self.records.lock().clone())
        }

        async fn list_sessions(
            &self,
        ) -> Result<Vec<zhuye_protocol::SessionInfo>, zhuye_protocol::RolloutError> {
            Ok(Vec::new())
        }

        async fn truncate_after(
            &self,
            _: Option<&zhuye_protocol::TurnId>,
        ) -> Result<usize, zhuye_protocol::RolloutError> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn 并发工具更新不会被后写的旧待办快照覆盖() {
        let (_, mut ctx) = test_context(1_000, 8_000);
        let recorder = Arc::new(PausedChecklistRecorder::default());
        ctx.recorder = Some(recorder.clone());
        *ctx.todos_slot.write() = Some("旧待办".into());
        let ctx = Arc::new(ctx);

        let snapshot = tokio::spawn({
            let recorder = recorder.clone();
            let ctx = ctx.clone();
            async move {
                super::super::persist_dynamic_checklist(&ctx, recorder.as_ref()).await;
            }
        });
        recorder.snapshot_started.notified().await;

        let call = zhuye_protocol::ContentBlock::ToolUse {
            id: "todo".into(),
            name: "TodoWrite".into(),
            args: serde_json::json!({}),
        };
        let result = zhuye_protocol::ContentBlock::ToolResult {
            call_id: "todo".into(),
            output: zhuye_protocol::ToolOutput {
                content: vec![],
                is_error: false,
                elapsed_ms: 0,
                metadata: serde_json::json!({
                    "todos": [{"content": "新待办", "status": "pending"}],
                }),
            },
        };
        let blocks = [call, result];
        let mut update = std::pin::pin!(super::super::persist_tool_results(
            &ctx,
            &blocks,
            Some("- [ ] 新待办\n".into())
        ));
        let first_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(update.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending(), "待办回执应等待快照提交");
        assert!(recorder.records.lock().is_empty());

        recorder.resume_snapshot.notify_one();
        snapshot.await.unwrap();
        update.await;
        let records = recorder.records.lock();
        assert_eq!(
            crate::resume::latest_dynamic_checklist(&records).as_deref(),
            ctx.todos_slot.read().as_deref(),
        );
        assert!(ctx.todos_slot.read().as_deref().unwrap().contains("新待办"));
    }

    #[tokio::test]
    async fn still_above_calibrated_level_does_not_arm_refill_guard() {
        let (mut state, ctx) = test_context(1_000, 8_000);
        let next = pre_loop(&mut state, &ctx).await;
        assert_eq!(next, Some(GraphNode::ModelCall));
        assert!(state.compact_triggered, "有效裁剪仍要回写");
        let anchor = ctx.compaction.compact_refill.lock();
        assert_eq!(anchor.consecutive(), 0);
        drop(anchor);
        // 直接检查锚点：未压到阈值下时 last_compact_step 必须保持空。
        let decision = {
            let mut guard = ctx.compaction.compact_refill.lock();
            guard.pre_check(100, 3, 3)
        };
        assert_eq!(decision, zhuye_compact::RefillDecision::Allow);
    }

    #[tokio::test]
    async fn below_calibrated_level_still_arms_refill_guard() {
        let (mut state, ctx) = test_context(4_000, 5_000);
        let next = pre_loop(&mut state, &ctx).await;
        assert_eq!(next, Some(GraphNode::ModelCall));
        assert!(state.compact_triggered);
        let decision = {
            let mut guard = ctx.compaction.compact_refill.lock();
            guard.pre_check(1, 3, 3)
        };
        assert_eq!(decision, zhuye_compact::RefillDecision::Skip);
    }

    #[tokio::test]
    async fn manual_compact_bypasses_refill_precheck() {
        let (_state, ctx) = test_context(4_000, 5_000);
        ctx.compaction.compact_refill.lock().on_compacted(0);
        ctx.compaction
            .model_step_counter
            .store(1, std::sync::atomic::Ordering::Relaxed);
        *ctx.compaction.force_compact_next.write() = true;
        let mut state = AgentState::default();
        state.messages.mark_seeded_for_test();
        state.metrics.set_reported_input_tokens_for_test(12_000);
        state.messages.messages = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("手动压缩")],
        })];
        let blocked = {
            let mut guard = ctx.compaction.compact_refill.lock();
            guard.pre_check(1, 3, 3)
        };
        assert_eq!(blocked, zhuye_compact::RefillDecision::Skip);
        // 上面的预检只证明窗口已武装。真正的手动路径必须绕过它。
        ctx.compaction.compact_refill.lock().on_compacted(0);
        let next = pre_loop(&mut state, &ctx).await;
        assert_eq!(next, Some(GraphNode::ModelCall));
        assert!(state.deferred_error.is_none(), "手动压缩不得被熔断错误拦住");
        assert!(!*ctx.compaction.force_compact_next.read());
    }

    struct StubPluginSection {
        id: &'static str,
        placement: zhuye_prompt::SectionPlacement,
        overrides_core: bool,
        body: std::sync::Arc<parking_lot::RwLock<String>>,
    }

    impl zhuye_prompt::PromptSectionContributor for StubPluginSection {
        fn section_id(&self) -> &str {
            self.id
        }

        fn placement(&self) -> zhuye_prompt::SectionPlacement {
            self.placement
        }

        fn overrides_core_prompt(&self) -> bool {
            self.overrides_core
        }

        fn render_section(
            &self,
            _workspace: &std::path::Path,
            _model_spec: &str,
        ) -> Option<String> {
            let text = self.body.read().clone();
            (!text.is_empty()).then_some(text)
        }
    }

    #[tokio::test]
    async fn dynamic_reminder_preserves_frozen_prefix_while_frozen_header_invalidates() {
        let (_state, mut ctx) = test_context(1_000, 8_000);
        let frozen_body = std::sync::Arc::new(parking_lot::RwLock::new("约束v1".to_string()));
        let dynamic_body = std::sync::Arc::new(parking_lot::RwLock::new("动态计量1".to_string()));
        let override_body =
            std::sync::Arc::new(parking_lot::RwLock::new("精简主提示词".to_string()));
        *ctx.env.plugin_prompt_sections.write() = vec![
            std::sync::Arc::new(StubPluginSection {
                id: "b-frozen",
                placement: zhuye_prompt::SectionPlacement::FrozenHeader,
                overrides_core: false,
                body: std::sync::Arc::clone(&frozen_body),
            }),
            std::sync::Arc::new(StubPluginSection {
                id: "c-dynamic",
                placement: zhuye_prompt::SectionPlacement::DynamicReminder,
                overrides_core: false,
                body: std::sync::Arc::clone(&dynamic_body),
            }),
        ];

        let core_ctx_base = crate::graph::state::PromptCoreContext {
            custom_main: None,
            memory: String::new(),
            persona: None,
            checklist: None,
            mode: PermissionMode::Auto,
            plugin_core_override: None,
            plugin_frozen_sections: vec![("b-frozen".into(), "约束v1".into())],
        };
        let prompt_set = zhuye_prompt::PromptSet::default();
        let core_v1 = compose_prompt_core(&core_ctx_base, &prompt_set);
        assert!(core_v1.contains("约束v1"));

        let core_ctx_override = crate::graph::state::PromptCoreContext {
            plugin_core_override: Some(override_body.read().clone()),
            ..core_ctx_base.clone()
        };
        let core_minimal = compose_prompt_core(&core_ctx_override, &prompt_set);
        assert!(core_minimal.starts_with("精简主提示词"));

        ctx.m4 = None;
        let mut state = AgentState::default();
        assert_eq!(pre_loop(&mut state, &ctx).await, Some(GraphNode::ModelCall));
        let fp_1 = state.frozen_sections_fingerprint;
        let sys_1 = state.system_blocks.0[0].text.clone();
        // 断言口径更新:动态提醒已改为请求级临时注入(pending_plugin_reminder),
        // 不再写入 messages 历史 —— 此前 append 进历史会在 Stage 2 默认开启
        // turn-meter 后逐迭代膨胀上下文并挤占「最后一条用户输入」语义
        // (子代理 context_tail / 假 provider last-user 路由 / google wire 序列)。
        assert_eq!(state.messages.messages.len(), 0);
        let reminder_1 = state.pending_plugin_reminder.clone().unwrap();
        assert!(reminder_1.contains("动态计量1"));
        assert!(reminder_1.starts_with(PLUGIN_REMINDERS_PREFIX));

        // 动态段落变化时,冻结头与指纹必须完全保持不变,提醒文本只更新
        // pending 槽位(由 model_call 组装请求时作为尾部 user 消息追加)。
        *dynamic_body.write() = "动态计量2".to_string();
        assert_eq!(pre_loop(&mut state, &ctx).await, Some(GraphNode::ModelCall));
        assert_eq!(state.frozen_sections_fingerprint, fp_1);
        assert_eq!(state.system_blocks.0[0].text, sys_1);
        assert_eq!(state.messages.messages.len(), 0);
        assert!(
            state
                .pending_plugin_reminder
                .as_deref()
                .is_some_and(|text| text.contains("动态计量2"))
        );

        // 动态段落未变化时再次进入 pre_loop,pending 槽位内容保持一致。
        assert_eq!(pre_loop(&mut state, &ctx).await, Some(GraphNode::ModelCall));
        assert_eq!(state.messages.messages.len(), 0);
        let expected =
            format_plugin_reminders(&[("c-dynamic".into(), "动态计量2".into())]).unwrap();
        assert_eq!(
            state.pending_plugin_reminder.as_deref(),
            Some(expected.as_str())
        );

        // 动态段落清空后再次进入 pre_loop，pending 槽位必须同步清为 None，不得残留上一步提醒。
        *dynamic_body.write() = String::new();
        assert_eq!(pre_loop(&mut state, &ctx).await, Some(GraphNode::ModelCall));
        assert_eq!(state.pending_plugin_reminder, None);

        // FrozenHeader 段落内容变更时，指纹必须改变以触发 PrefixKey 失效。
        *frozen_body.write() = "约束v2".to_string();
        assert_eq!(pre_loop(&mut state, &ctx).await, Some(GraphNode::ModelCall));
        assert_ne!(state.frozen_sections_fingerprint, fp_1);
    }
}
