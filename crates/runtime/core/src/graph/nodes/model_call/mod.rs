//! `model_call` 节点 —— 调用 LLM 并流式接收其响应。
//!
//! 拆分子模块:
//! - [`stream`] — tokio::select! 流式消费循环
//!
//! 重试决策逻辑(需要 mutable `exclude`)保留在 mod.rs 的 loop 内。

mod stream;

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;
use zhuye_hooks::{HookContext, HookEvent};
use zhuye_llm::{AssistantContent, ChatMessage, ChatRequest, CooldownReason, LlmError, Role};
use zhuye_protocol::{
    AgentMessageResetEvent, CompositionCategory, CompositionCategoryId, ContentBlock,
    ContextCompositionEvent, ErrorEvent, Event, EventMsg, QuotaExhaustedEvent, RolloutRecord,
    RoutingEvent, RoutingEventKind, StreamErrorEvent, StreamRecoveryEvent, TokenCountEvent,
    TriedCredential,
};

use super::nudge::{MAX_AUTO_CONTINUATIONS, MAX_ITERATIONS_REMAINING_THRESHOLD};
use super::retry::{
    RetryAction, build_cooldown_reason, classify_action, classify_error_kind, error_code,
    isolated_server_retry_base_ms, outcome_code, retry_backoff_with_jitter_ms, runtime_jitter_seed,
};
use crate::graph::GraphNode;
use crate::graph::nodes::persist_assistant_step;
use crate::graph::state::AgentState;
use crate::submission_loop::NodeContext;
use zhuye_recovery::recovery_meta_to_messages;

use crate::graph::nodes::model_call::stream::{MidstreamFailure, process_stream_events};

/// 单次 `model_call` 跨全部重试的总时长预算(20 分钟，覆盖 10 × 120s 读空闲超时或长断流重试)。
///
/// 与 `RoutingPolicy::max_attempts`(默认 10 次)互补:既让真正的 10 次
/// 读超时/断流/5xx 重试能够完整走完，又防止配置了超大 timeout_secs 的
/// 死端点无限空转。超过本预算后以 `RETRY_BUDGET_EXHAUSTED` 收场。
const RETRY_TOTAL_BUDGET: Duration = Duration::from_secs(1200);
/// 结构化 JSON 输出校验失败后允许的最大修复重试次数。
const MAX_STRUCTURED_OUTPUT_REPAIRS: u32 = 2;
/// 收到上下文超限 HTTP 400 后允许的最大紧急压缩重试次数。
const MAX_CONTEXT_OVERFLOW_RETRIES: u32 = 2;

/// 是否已超出重试总时长预算(抽成纯函数便于单测)。
fn retry_budget_exhausted(elapsed: Duration) -> bool {
    elapsed > RETRY_TOTAL_BUDGET
}

/// `model_call` —— 调用 LLM 并流式返回响应。
pub async fn model_call(state: &mut AgentState, ctx: &NodeContext) -> Option<GraphNode> {
    // 修复原因/依据：恢复会话或上回合已触发 token/USD 预算上限后，必须在步号推进和 LLM 请求前直接熔断，
    // 防止每次 `--resume` 仍白白发送一轮模型调用。
    if crate::config::is_token_budget_exceeded(
        &ctx.session_usage,
        &ctx.session_total_tokens_u64,
        &ctx.token_budget,
    ) || crate::config::is_cost_budget_exceeded(&ctx.spend_ledger, &ctx.max_cost_usd)
    {
        state.budget_exceeded = true;
        return None;
    }

    state.iteration = state.iteration.saturating_add(1);
    // v1.x:会话级模型步号 +1 —— rapid-refill 熔断器等跨 turn 机制的单调时间轴。
    ctx.compaction
        .model_step_counter
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if ctx.max_iterations > 0 && state.iteration > ctx.max_iterations {
        if state.force_final_answer {
            state.completed_normally = true;
            state.hit_max_iterations = true;
            return None;
        }
        state.force_final_answer = true;
        state.hit_max_iterations = true;
        state.iteration = ctx.max_iterations;
        tracing::info!(
            iteration = state.iteration,
            max_iterations = ctx.max_iterations,
            "max_iterations reached; forcing wrap-up flow"
        );
    }

    let model = ctx.model.read().clone();
    let initial_spec = ctx.policy.resolve(Role::Main).primary.clone();
    // 修复原因/依据：逐回合 `thread_settings.model` 属于显式单次覆盖；此前 `model_call`
    // 无条件优先采用 `policy.main.primary`（启动时由 `routing_policy_with` 填入默认模型），
    // 导致 `thread_settings.model` 被静默遮蔽。现将显式 `model_override` 设为最高优。
    let mut spec = if let Some(ref ov) = ctx.model_override {
        ov.clone()
    } else if initial_spec.is_empty() {
        model.clone()
    } else {
        initial_spec
    };
    let mut current_effort = *ctx.effort.read();

    let mut messages = if !state.messages.messages.is_empty() {
        state.messages.messages.clone()
    } else {
        ctx.messages.clone()
    };
    // 记录基础会话历史长度，供上下文超限紧急压缩时剥离尾部临时提醒消息。
    let mut base_msg_len = messages.len();
    let last_user_text = extract_last_user_text(&messages);
    // 插件动态提醒(turn-meter 等)请求级注入:**尾部** user `<system-reminder>`
    // 消息(与 ephemeral_text 同型)——不写入 state.messages、不落 rollout,
    // 也不拼入已有 user 消息(修复依据见 `AgentState::pending_plugin_reminder`
    // doc-comment)。必须在 `extract_last_user_text` 之后:BeforeModelCall hook
    // 的 last_user_text 等判定只应看到用户真实输入,不应被提醒文本污染。
    // 位置必须在尾部:提醒内容逐迭代变化,若落在前缀段(如拼进先前的 user
    // 消息)会使已发送前缀失效,违反缓存前缀稳定性纪律。
    if let Some(reminder) = state.pending_plugin_reminder.as_deref()
        && !reminder.trim().is_empty()
    {
        messages.push(crate::reminder::chat_message(reminder));
    }
    if !state.ephemeral_text.trim().is_empty() {
        messages.push(crate::reminder::chat_message(&state.ephemeral_text));
    }
    messages.extend(recovery_meta_to_messages(&state.recovery_meta));

    // Plugin v2:模型调用前钩子(effort 复杂度映射 / TierRouter 自动分级选模 / 外部选模均由此接入,
    // 核心层自身不再硬编码切模策略)。
    let effective_tools_ready = !state.effective_tools.is_empty()
        || ctx.m4.as_ref().is_some_and(|m4| {
            let def = &m4.active_agent_def;
            !def.tools.is_empty()
                || !def.disallowed_tools.is_empty()
                || def.readonly
                || matches!(
                    *ctx.env.permission_mode.read(),
                    zhuye_protocol::PermissionMode::Plan | zhuye_protocol::PermissionMode::Prompt
                )
        });
    let visible_tools: Vec<String> = if effective_tools_ready {
        state
            .effective_tools
            .iter()
            .map(|t| t.name().to_string())
            .collect()
    } else {
        ctx.tools_queue.registry().list()
    };
    let needs_tools = !state.force_final_answer && !visible_tools.is_empty();
    let prompt_chars = estimate_prompt_chars(&messages);
    let before_decision = ctx
        .hook_engine
        .dispatch(&HookEvent::BeforeModelCall {
            model_spec: spec.clone(),
            effort: current_effort,
            iteration: state.iteration.saturating_sub(1),
            prompt_chars,
            last_user_text,
            needs_tools,
            recent_failures: state.consecutive_llm_failures,
            visible_tools,
            max_iterations: ctx.max_iterations,
            force_final_answer: state.force_final_answer,
            ctx: build_hook_ctx(ctx),
        })
        .await
        .resolve();
    if let Some(reason) = before_decision.deny_reason {
        tracing::warn!(%spec, %reason, "model_call denied by BeforeModelCall hook");
        failed(
            Vec::new(),
            ctx,
            state,
            &FailedCall {
                code: "HOOK_DENIED",
                model: &spec,
                provider: None,
                attempt: 0,
                started: std::time::Instant::now(),
            },
        )
        .await;
        return None;
    }
    if let Some(sw) = before_decision.switched_model {
        let next_spec = sw.model_spec.trim();
        if !next_spec.is_empty() && next_spec != spec {
            let previous = spec.clone();
            spec = next_spec.to_string();
            ctx.cache.invalidate();
            tracing::info!(
                from = %previous,
                to = %spec,
                reason = %sw.reason,
                "model_call: switched model via BeforeModelCall hook"
            );
            let _ = ctx
                .event_tx
                .send(Event::new(
                    ctx.sub_id.clone(),
                    EventMsg::Routing(RoutingEvent {
                        kind: RoutingEventKind::Switched,
                        role: "main".into(),
                        from_credential: Some(previous),
                        to_credential: Some(spec.clone()),
                        reason: sw.reason,
                        cooldown_until_ms: None,
                    }),
                ))
                .await;
        }
        if let Some(new_effort) = sw.effort {
            *ctx.effort.write() = new_effort;
            ctx.effort_explicit
                .store(true, std::sync::atomic::Ordering::Release);
            current_effort = new_effort;
        }
    }
    for text in state.pending_after_model_reminders.drain(..) {
        if !text.trim().is_empty() {
            messages.push(ChatMessage::User(zhuye_llm::UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text {
                    text: format!("<system-reminder>\n{text}\n</system-reminder>"),
                }],
            }));
        }
    }
    for msg in &before_decision.injected {
        if !msg.content.trim().is_empty() {
            messages.push(ChatMessage::User(zhuye_llm::UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text {
                    text: format!("<system-reminder>\n{}\n</system-reminder>", msg.content),
                }],
            }));
        }
    }
    // 迭代预算与强制收尾提醒：若扩展钩子未接管收尾文案（如 `plan-mode` / `goal-mode`），
    // 核心路径再按默认模式注入收尾提醒，防止模型在插件模式下收到冲突的 `FINAL ANSWER:` 指令。
    let structured_json_active = zhuye_llm::is_structured_format(ctx.response_format.as_ref());
    if !before_decision.preserve_tools_on_wrapup && before_decision.injected.is_empty() {
        if state.force_final_answer {
            let default_wrapup = if structured_json_active {
                "You have reached the maximum number of tool-use steps for this task. \
                 You can no longer use any tools. Based ONLY on the information you have \
                 already gathered, respond right now with a single valid raw JSON value \
                 matching the required schema. Do NOT wrap the output in markdown code \
                 fences or add any prose outside the JSON."
                    .to_string()
            } else {
                format!(
                    "You have reached the maximum number of \
                       tool-use steps for this task. You can no longer use any tools. Based \
                       ONLY on the information you have already gathered, give your final \
                       answer right now using the template: {}. Do not say you cannot answer \
                       — provide your best answer.",
                    zhuye_prompt::FINAL_ANSWER_TEMPLATE
                )
            };
            messages.push(crate::reminder::chat_message(&default_wrapup));
        } else if state.iteration > 1
            && state.turn_tool_calls > 0
            && ctx.max_iterations > 0
            && ctx
                .max_iterations
                .saturating_sub(state.iteration.saturating_sub(1))
                <= MAX_ITERATIONS_REMAINING_THRESHOLD
        {
            let prev_step = state.iteration.saturating_sub(1);
            let text = if structured_json_active {
                format!(
                    "You are on iteration {prev_step}/{} and are about to run out of turns. \
                     Stop calling tools NOW. Give your final answer immediately as a single \
                     valid raw JSON value matching the required schema. Do NOT wrap in markdown \
                     code fences or add any prose. Base it on the information you already have \
                     — do not attempt any further tool calls.",
                    ctx.max_iterations
                )
            } else {
                let vars = serde_json::json!({
                    "iteration": prev_step,
                    "max_iterations": ctx.max_iterations,
                    "final_answer_template": zhuye_prompt::FINAL_ANSWER_TEMPLATE,
                });
                let set = zhuye_prompt::PromptSet::embedded_default();
                let tpl = set.get_or(
                    "runtime.nudge-final",
                    "You are on iteration {{ iteration }}/{{ max_iterations }} and are about to run out of turns. \
                     Stop calling tools NOW. Give your final answer immediately using the \
                     template: {{ final_answer_template }}. Base it on the information you \
                     already have — do not attempt any further tool calls.",
                );
                zhuye_prompt::render(tpl, &vars).unwrap_or_else(|_| tpl.to_string())
            };
            // 修复原因/依据：收尾催促仅应作用于当前请求，若写入 state.messages.messages 会永久污染后续回合历史。
            // 同时记录标记：模型若因该强指令停止工具调用，终态仍须诚实结算为 MaxIterations。
            state.nudge_final_sent = true;
            let msg = crate::reminder::chat_message(&text);
            messages.push(msg);
        }
    }

    // 记录本次 model_call 已尝试过的全部 model_spec,防止 OnModelPoolExhausted 插件切换成环。
    let mut tried_specs: Vec<String> = vec![spec.clone()];
    let mut last_error_code: Option<String> = None;
    let current_mode = ctx.env.permission_mode();
    let mut tools: Vec<zhuye_llm::ToolSpec> = if state.force_final_answer {
        // 收尾阶段：若插件通过 `FilterTools::preserve_on_wrapup` 声明保留工具，则按全量注册表兜底（如 Plan 提交 ExitPlanMode）。
        if before_decision.preserve_tools_on_wrapup {
            ctx.tools_queue
                .registry()
                .list_specs()
                .into_iter()
                .map(|s| match s {
                    zhuye_tools::ToolSpec::Function {
                        name,
                        description,
                        parameters,
                        ..
                    } => zhuye_llm::ToolSpec::Function {
                        name,
                        description,
                        parameters,
                    },
                })
                .collect()
        } else {
            Vec::new()
        }
    // 修复原因：显式限制后的空集是有效结果，不能回退到完整注册表；
    // 未配置限制的旧入口仍保留注册表回退，以兼容自定义工具场景。
    } else if effective_tools_ready {
        state.effective_tools.clone()
    } else {
        ctx.tools_queue
            .registry()
            .list_specs()
            .into_iter()
            .map(|s| match s {
                zhuye_tools::ToolSpec::Function {
                    name,
                    description,
                    parameters,
                    ..
                } => zhuye_llm::ToolSpec::Function {
                    name,
                    description,
                    parameters,
                },
            })
            .collect()
    };
    if !before_decision.hidden_tools.is_empty() {
        let hidden: std::collections::HashSet<&str> = before_decision
            .hidden_tools
            .iter()
            .map(String::as_str)
            .collect();
        tools.retain(|tool| !hidden.contains(tool.name()));
    }
    if state.force_final_answer
        && before_decision.preserve_tools_on_wrapup
        && let Some(m4) = &ctx.m4
    {
        // 强制收尾虽扩大工具目录，也必须保留用户配置的硬性限制。
        let def = &m4.active_agent_def;
        tools.retain(|tool| {
            let name = tool.name();
            (def.tools.is_empty() || def.tools.iter().any(|allowed| allowed == name))
                && !def.disallowed_tools.iter().any(|denied| denied == name)
                && (!def.readonly || !zhuye_tools::READONLY_DENYLIST.contains(&name))
        });
    }
    // v1.x(tool-defer 门控,默认关):开启后 MCP source 工具不下发完整
    // schema —— 从请求工具清单里移除(它们仍在注册表里,queue 派发前把
    // `deferred_call` 展开成真实调用,审批照走)。目录公告由 pre_loop 在
    // turn 边界注入(append-only 尾部追加)。
    if ctx.env.tool_defer_enabled {
        let activated: std::collections::HashSet<String> = ctx
            .env
            .activated_deferred_tools
            .read()
            .iter()
            .cloned()
            .collect();
        let deferred: std::collections::HashSet<String> = ctx
            .tools_queue
            .registry()
            .deferred_tool_names()
            .into_iter()
            .filter(|n| !activated.contains(n))
            .collect();
        if !deferred.is_empty() {
            tools.retain(|t| !deferred.contains(t.name()));
        }
    }
    // v1.6:兜底路径(pre_loop 未写入 effective_tools)也应用模型层
    // 工具描述覆盖;正常路径已在 pre_loop 应用过,这里是防御性对齐。
    // resolved_spec 已含 provider/model 拆分,直接复用。
    let base_tools = tools.clone();
    let builtin_names: std::collections::HashSet<String> = ctx
        .tools_queue
        .registry()
        .list_with_source()
        .into_iter()
        .filter_map(|(name, source)| (source == zhuye_tools::ToolSource::Builtin).then_some(name))
        .collect();
    let base_system = state.system_blocks.clone();
    let prompt_core = state.prompt_core.clone();
    // v1.x 修复:可变注入段(memory / persona)的当前值 —— 快照新鲜度
    // 校验用(见 PromptSnapshotSlot.mutable_memory 的修复说明)。
    let cur_memory = prompt_core
        .as_ref()
        .map_or_else(String::new, |c| c.memory.clone());
    let cur_persona = prompt_core
        .as_ref()
        .and_then(|c| c.persona.clone())
        .unwrap_or_default();
    let prompt_transforms = ctx.env.plugin_prompt_transforms.clone();
    let tool_spec_transforms = ctx.env.plugin_tool_spec_transforms.clone();
    let current_ws = ctx.env.current_workspace();
    let base_prompt_set = zhuye_prompt::PromptSet::embedded_default();
    let resolve_for_request =
        |spec: &str, tools: &mut Vec<zhuye_llm::ToolSpec>, system: &mut zhuye_llm::SystemBlocks| {
            *tools = base_tools.clone();
            {
                let mut tfs = tool_spec_transforms.read().clone();
                tfs.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
                for tf in tfs {
                    let owned = std::mem::take(tools);
                    *tools = tf.transform_tool_specs(spec, owned);
                }
            }
            *system = base_system.clone();
            if let Some(context) = prompt_core.as_ref()
                && let Some(block) = system.0.first_mut()
            {
                let has_custom_agent_prompt =
                    context.custom_main.is_some() || context.plugin_core_override.is_some();
                let base_main_prompt = base_prompt_set.get_or("system.main", "你是一名编码助手。");
                let mut text = super::pre_loop::compose_prompt_core(context, &base_prompt_set);
                let mut ptfs = prompt_transforms.read().clone();
                ptfs.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
                if !ptfs.is_empty() {
                    let tctx = zhuye_prompt::PromptTransformContext {
                        workspace: &current_ws,
                        model_spec: spec,
                        permission_mode: current_mode,
                        is_facade_main: false,
                        has_custom_agent_prompt,
                        base_main_prompt,
                    };
                    for tf in ptfs {
                        text = tf.transform_system_prompt(&tctx, text);
                    }
                }
                block.text = text;
            }
        };
    let mut system = base_system.clone();
    resolve_for_request(&spec, &mut tools, &mut system);

    let initial_prefix_key = crate::prompt_cache::PrefixKey {
        model: spec.clone(),
        generation: ctx.cache.current_generation(),
        permission_mode: current_mode,
        tools_fingerprint: crate::prompt_cache::PromptPrefixCache::compute_tools_fingerprint(
            &tools,
        ),
        mutable_memory: cur_memory.clone(),
        mutable_persona: cur_persona.clone(),
        frozen_sections_fingerprint: state.frozen_sections_fingerprint,
    };
    let checklist = state
        .prompt_core
        .as_ref()
        .and_then(|c| c.checklist.as_deref());
    if let Some(cached_system) =
        ctx.cache
            .prefix_cache
            .resolve_cached_system(&initial_prefix_key, &base_system, checklist)
    {
        system = cached_system;
    }
    let thinking = resolve_thinking_for_spec(ctx, &spec, current_effort);
    let mut request = ChatRequest {
        model: spec
            .split_once('/')
            .map_or(spec.as_str(), |(_, m)| m)
            .to_string(),
        messages,
        tools,
        system,
        thinking: Some(thinking),
        response_format: ctx.response_format.clone(),
        ..Default::default()
    };
    // v1.12:上下文组成计量(六类估算分解)—— 对标同类 agent 的 context
    // composition:system_prompt / memory / skills(临时层) /
    // tool_schemas(内置)/ mcp_tools(外部)/ messages。复用 compact 的
    // 全局估算器,估算值非精确计量;组成指纹无变化时省略不发。
    emit_context_composition_if_changed(ctx, state, &request, &builtin_names).await;
    // OpenAI 兼容 / Ollama / Responses 要求 system 只能出现在 messages 开头,
    // 严格的网关对「中途 system」直接返回 400(System message must be at the
    // beginning.);Anthropic 则会静默丢弃内联 System。压缩摘要(PreCompact
    // hook 注入、resume 回放的 summary)都以内联 System 落在 messages 里,
    // 统一在发请求前折叠进 system 块。
    //
    // 必须在 `inject_cache_control` **之前**折叠:缓存断点按消息下标记录,
    // 先折叠才能保证下标与 provider 实际发出的数组一致。
    // 修复原因/依据：保存 fold_system_messages 与出站流量变换之前的原始消息列表，
    // 供 OnModelPoolExhausted 跨模型 fallback 重建请求时保留内联 System 消息、
    // 避免对已脱敏消息重复执行 transform_outbound，并隔离各模型独立的降级档位。
    let mut raw_messages_before_fold = request.messages.clone();
    let mut local_structured_downgrade = state.structured_output_downgrade;
    let mut overflow_retries: u32 = 0;
    request.fold_system_messages();
    let mut structured_tail_reminder_active = prepare_structured_request(
        &mut request,
        ctx.response_format.as_ref(),
        local_structured_downgrade,
        ctx.registry
            .peek_client(&spec)
            .is_none_or(|c| c.capabilities().json_mode),
        false,
    );

    if let Some(limit) = *ctx.env.per_turn_input_tokens.read() {
        let estimated_input = zhuye_llm::output_budget::estimate_input_tokens(&request);
        if estimated_input > limit {
            tracing::warn!(
                estimated_input,
                limit,
                model = %spec,
                "per_turn_input_tokens exceeded before model call"
            );
            // 修复原因/依据：此处在发起 LLM 请求前拦截，仅写 deferred_error 不置 budget_exceeded，
            // 否则 turn_runner 会先发 TurnComplete 再发 Error/TurnAborted，导致 serve 客户端提前结束收流。
            state.deferred_error = Some(ErrorEvent {
                code: "per_turn_input_tokens_exceeded".into(),
                message: format!(
                    "单次 LLM 请求估算输入 token ({estimated_input}) 超过 [token_budget].per_turn_input_tokens 上限 ({limit})"
                ),
                details: Some(serde_json::json!({
                    "estimated_input_tokens": estimated_input,
                    "per_turn_input_tokens": limit,
                    "model": spec,
                })),
            });
            return None;
        }
    }

    // TTFT 拆解：记录 prepare 段（spec 解析、消息/工具组装与缓存注入）耗时，first_byte 由流循环回填。
    let prepare_started = std::time::Instant::now();
    let llm_call_started = std::time::Instant::now();

    // 出站双向流量变换（如隐私脱敏）：必须 fail-closed，任意变换错误立即阻止发送且不触网。
    if let Err(err) = apply_outbound_traffic_transforms(ctx, &spec, &mut request) {
        record_failed_model_call(
            ctx,
            &spec,
            None,
            0,
            &err.code,
            &Vec::new(),
            llm_call_started,
        );
        state.deferred_error = Some(ErrorEvent {
            code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
            message: format!(
                "出站流量安全变换拦截了本次请求（{}）：{}",
                err.code, err.message
            ),
            details: Some(serde_json::json!({
                "transform_error_code": err.code,
                "model": spec,
            })),
        });
        return None;
    }

    // M4:注入 cache_control 断点
    if let Some(m4) = ctx.m4.as_ref() {
        let caps = ctx
            .registry
            .peek_client(&spec)
            .map_or_else(|| Default::default(), |c| c.capabilities());
        // 指纹只由 system/工具/模型名构成(不含 messages)。修复:观测
        // 必须用**实际请求**的 system 块 —— 此前传空 LayeredPrompt,指纹
        // 退化为 tools+model,真实 system(memory / skills / reminder
        // 注入,miss 主驱动)不参与观测。request.system 此时已 final
        // (resolve_for_request 组装 + fold 完成;下方 inject 只补
        // cache_control 字段,不参与指纹)。
        let mut builder = m4.prompt_builder.lock();
        let _ = builder.observe_system(&request.system, &request.tools, &request.model);
        if caps.prompt_caching {
            let _ = zhuye_prompt::inject_cache_control(&mut request, &caps);
        }
    }

    // 多 Provider 路由：凭据池轮询重试循环。
    let mut exclude: Vec<Arc<dyn zhuye_llm::ModelClient>> = Vec::new();
    let mut tried: Vec<TriedCredential> = Vec::new();
    let mut per_cred_attempts: HashMap<usize, u32> = HashMap::new();
    let mut last_transient_pool: Option<String> = None;
    let mut attempt: u32 = 0;
    let max_attempts = ctx.policy.max_attempts;
    let default_cooldown_rate_limited = ctx.policy.default_cooldown_rate_limited;
    // 首字节到达耗时（每次尝试覆盖，最终取成功尝试的观测值）。
    let mut first_byte_ms: Option<u64> = None;

    let (stream_out, success_client) = loop {
        // 重试总时长预算：`max_attempts` 限制次数，本预算限制总等待时长，避免失效端点长期空转。
        // 仅约束重试路径，单次合法长流不受影响。
        if attempt > 0 && retry_budget_exhausted(llm_call_started.elapsed()) {
            if let Some(ref transient_pool) = last_transient_pool {
                ctx.registry
                    .record_provider_transient_failure(transient_pool);
            }
            tried.push(TriedCredential {
                label: "retry_budget".into(),
                outcome: "retry_budget_exhausted".into(),
            });
            failed(
                tried.clone(),
                ctx,
                state,
                &FailedCall {
                    code: "RETRY_BUDGET_EXHAUSTED",
                    model: &spec,
                    provider: None,
                    attempt,
                    started: llm_call_started,
                },
            )
            .await;
            return None;
        }
        let next_client = match ctx.registry.next_for(&spec, &exclude) {
            Some(nc) => nc,
            None => {
                // 当前 spec 的池已无可用凭据 —— 派发 `OnModelPoolExhausted` 钩子询问
                // 路由插件(如 `model-routing` 的 fallbacks)是否切换到下一个备选模型。
                if let Some(sw) = dispatch_pool_exhausted(
                    ctx,
                    &spec,
                    attempt,
                    &tried_specs,
                    last_error_code.clone(),
                )
                .await
                {
                    if let Err(err) = apply_pool_fallback_switch(
                        ctx,
                        &mut spec,
                        &mut tried_specs,
                        &mut request,
                        &raw_messages_before_fold,
                        &mut local_structured_downgrade,
                        &mut structured_tail_reminder_active,
                        &mut exclude,
                        &resolve_for_request,
                        state.force_final_answer && !before_decision.preserve_tools_on_wrapup,
                        sw,
                    )
                    .await
                    {
                        record_failed_model_call(
                            ctx,
                            &spec,
                            None,
                            attempt,
                            &err.code,
                            &tried,
                            llm_call_started,
                        );
                        state.deferred_error = Some(ErrorEvent {
                            code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
                            message: format!(
                                "切换备选模型后出站流量变换拦截请求（{}）：{}",
                                err.code, err.message
                            ),
                            details: Some(serde_json::json!({
                                "transform_error_code": err.code,
                                "model": spec,
                            })),
                        });
                        return None;
                    }
                    last_error_code = None;
                    continue;
                }
                // 无可用 client 且无插件切换 —— provider 未知(这正是耗尽的表现),
                // span 的 provider 字段留空。
                if let Some(ref transient_pool) = last_transient_pool {
                    ctx.registry
                        .record_provider_transient_failure(transient_pool);
                }
                failed(
                    tried.clone(),
                    ctx,
                    state,
                    &FailedCall {
                        code: "ALL_CREDENTIALS_EXHAUSTED",
                        model: &spec,
                        provider: None,
                        attempt,
                        started: llm_call_started,
                    },
                )
                .await;
                return None;
            }
        };
        let client: Arc<dyn zhuye_llm::ModelClient> = next_client.client.clone();
        let label: String = next_client.label.clone();
        let provider_name: String = client.name().to_string();
        // 路由池名由模型 spec 决定,可能与客户端名称不同(如
        // openai 池中的 openai-responses 客户端)。
        let pool_name = spec
            .split_once('/')
            .map_or(spec.as_str(), |(provider, _)| provider)
            .to_string();
        let cred_ptr = Arc::as_ptr(&client) as *const () as usize;

        attempt += 1;
        if attempt > max_attempts {
            if let Some(ref transient_pool) = last_transient_pool {
                ctx.registry
                    .record_provider_transient_failure(transient_pool);
            }
            tried.push(TriedCredential {
                label: label.clone(),
                outcome: "max_attempts".into(),
            });
            failed(
                tried.clone(),
                ctx,
                state,
                &FailedCall {
                    code: "MAX_ATTEMPTS",
                    model: &spec,
                    provider: Some(&provider_name),
                    attempt,
                    started: llm_call_started,
                },
            )
            .await;
            return None;
        }
        let cred_attempt = per_cred_attempts.entry(cred_ptr).or_insert(0);
        *cred_attempt += 1;

        // 若经 pool fallback 切换到不支持 json_mode 的 client，立即在请求级改用纯提示词 schema 兜底。
        if !client.capabilities().json_mode && request.response_format.is_some() {
            // 修复原因/依据：prepare_structured_request 可能新注入 schema 文本；先经 resolve_for_request
            // 重置 system/tools 再从原始快照 fold 并重跑出站变换，避免重复折叠、重复脱敏或未脱敏文本外泄。
            request.messages = raw_messages_before_fold.to_vec();
            resolve_for_request(&spec, &mut request.tools, &mut request.system);
            if state.force_final_answer && !before_decision.preserve_tools_on_wrapup {
                request.tools.clear();
            }
            request.fold_system_messages();
            structured_tail_reminder_active = prepare_structured_request(
                &mut request,
                ctx.response_format.as_ref(),
                local_structured_downgrade,
                false,
                false,
            );
            if let Err(err) = apply_outbound_traffic_transforms(ctx, &spec, &mut request) {
                record_failed_model_call(
                    ctx,
                    &spec,
                    Some(&provider_name),
                    attempt,
                    &err.code,
                    &tried,
                    llm_call_started,
                );
                state.deferred_error = Some(ErrorEvent {
                    code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
                    message: format!(
                        "出站流量安全变换拦截了本次请求（{}）：{}",
                        err.code, err.message
                    ),
                    details: Some(serde_json::json!({
                        "transform_error_code": err.code,
                        "model": spec,
                    })),
                });
                return None;
            }
        }

        // provider 可能在收到响应头之前一直等待网络;取消必须覆盖建流阶段。
        let task_budget = zhuye_llm::task_budget::current_task_budget();
        let stream_result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return None,
            result = async {
                if let Some(budget) = task_budget.as_ref() {
                    let mut result = zhuye_llm::task_budget::stream_with_task_budget(
                        client.as_ref(), request.clone(), ctx.cancel.clone(), budget, 4096, state.force_final_answer,
                    ).await;
                    if matches!(result, Err(zhuye_llm::task_budget::BudgetedCallError::Budget(zhuye_llm::task_budget::TaskBudgetError::Tokens)))
                        && !state.force_final_answer
                    {
                        // 修复原因:普通调用不得占用收口额度,但直接结束会使
                        // 预留的最终答复额度永远无法使用。仅在还有输入和至少
                        // 一个输出 token 的空间时改为无工具收口请求。
                        let input = u64::from(zhuye_llm::output_budget::estimate_input_tokens(&request));
                        let available = budget.available_tokens(true).unwrap_or(u64::MAX);
                        let output = available.saturating_sub(input).min(u64::from(request.max_tokens.unwrap_or(4096))).min(u64::from(u32::MAX));
                        if output > 0 {
                            request.tools.clear();
                            request.max_tokens = Some(output as u32);
                            state.force_final_answer = true;
                            result = zhuye_llm::task_budget::stream_with_task_budget(
                                client.as_ref(), request.clone(), ctx.cancel.clone(), budget, 4096, true,
                            ).await;
                        }
                    }
                    result
                } else {
                    client.stream(request.clone(), ctx.cancel.clone()).await
                        .map_err(zhuye_llm::task_budget::BudgetedCallError::Model)
                }
            } => result,
        };
        let mut s = match stream_result {
            Ok(s) => {
                let model_id = zhuye_llm::ModelRegistry::model_name(&spec);
                ctx.registry
                    .clear_model_cooldown(&pool_name, &label, model_id);
                std::pin::pin!(s)
            }
            Err(zhuye_llm::task_budget::BudgetedCallError::Budget(error)) => {
                state.budget_exceeded = true;
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::Error(ErrorEvent {
                            code: "task_budget_exceeded".into(),
                            message: error.to_string(),
                            details: task_budget.as_ref().map(|budget| {
                                let snapshot = budget.snapshot();
                                serde_json::json!({ "estimated_tokens": snapshot.estimated_tokens,
                                    "actual_tokens": snapshot.actual_tokens,
                            "reserved_tokens": snapshot.reserved_tokens,
                            "unknown_estimated_tokens": snapshot.unknown_estimated_tokens,
                            "estimate_overrun_tokens": snapshot.estimate_overrun_tokens })
                            }),
                        }),
                    ))
                    .await;
                return None;
            }
            Err(zhuye_llm::task_budget::BudgetedCallError::Model(e)) => {
                // 修复原因/依据：部分兼容网关（DeepSeek/Qwen/GLM/vLLM/OneAPI）拒绝
                // `json_schema`、`strict: true` 或 `text.format` 返回 HTTP 400；精准识别后
                // 按 `strict:false -> JsonObject -> 纯提示词` 逐档降级重试，不冷却凭据，也不消耗重试配额。
                if let LlmError::InvalidRequest { ref message } = e
                    && request.response_format.is_some()
                    && zhuye_llm::is_response_format_unsupported_error(message)
                    && let Some(next_level) = next_response_format_downgrade(
                        request.response_format.as_ref(),
                        local_structured_downgrade,
                    )
                {
                    local_structured_downgrade = next_level;
                    attempt = attempt.saturating_sub(1);
                    if let Some(ca) = per_cred_attempts.get_mut(&cred_ptr) {
                        *ca = ca.saturating_sub(1);
                    }
                    tracing::warn!(
                        model = %spec,
                        provider = %provider_name,
                        downgrade_level = next_level,
                        error = %message,
                        "model_call: provider rejected response_format; downgrading and retrying"
                    );
                    tried.push(TriedCredential {
                        label: label.clone(),
                        outcome: format!("response_format_downgrade_l{next_level}"),
                    });
                    // 修复原因/依据：降级到纯提示词时会注入 schema 文本，从原始消息重建并重跑
                    // 出站流量变换（fail-closed），确保新增内容经过脱敏且不重复折叠/脱敏旧消息。
                    request.messages = raw_messages_before_fold.to_vec();
                    resolve_for_request(&spec, &mut request.tools, &mut request.system);
                    if state.force_final_answer && !before_decision.preserve_tools_on_wrapup {
                        request.tools.clear();
                    }
                    request.fold_system_messages();
                    structured_tail_reminder_active = prepare_structured_request(
                        &mut request,
                        ctx.response_format.as_ref(),
                        local_structured_downgrade,
                        client.capabilities().json_mode,
                        false,
                    );
                    if let Err(err) = apply_outbound_traffic_transforms(ctx, &spec, &mut request) {
                        record_failed_model_call(
                            ctx,
                            &spec,
                            Some(&provider_name),
                            attempt,
                            &err.code,
                            &tried,
                            llm_call_started,
                        );
                        state.deferred_error = Some(ErrorEvent {
                            code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
                            message: format!(
                                "出站流量安全变换拦截了本次请求（{}）：{}",
                                err.code, err.message
                            ),
                            details: Some(serde_json::json!({
                                "transform_error_code": err.code,
                                "model": spec,
                            })),
                        });
                        return None;
                    }
                    continue;
                }
                // 修复原因/依据：切模型后若目标端点的真实窗口小于估算/静态表（如 Anthropic
                // prompt too long、OpenAI context_length_exceeded 或高水位 MiniMax 2013），
                // 原地触发有界强制压缩并重建请求重试，避免连续回合直接报 400 中断任务。
                if let LlmError::InvalidRequest { ref message } = e {
                    let estimated_input = zhuye_llm::output_budget::estimate_input_tokens(&request);
                    if zhuye_llm::is_context_overflow_or_likely_2013(message, estimated_input) {
                        let recover_res = if overflow_retries < MAX_CONTEXT_OVERFLOW_RETRIES {
                            overflow_retries += 1;
                            attempt = attempt.saturating_sub(1);
                            if let Some(ca) = per_cred_attempts.get_mut(&cred_ptr) {
                                *ca = ca.saturating_sub(1);
                            }
                            tried.push(TriedCredential {
                                label: label.clone(),
                                outcome: format!("context_overflow_compact_{overflow_retries}"),
                            });
                            try_recover_context_overflow(
                                ctx,
                                state,
                                &spec,
                                &mut request,
                                &mut raw_messages_before_fold,
                                &mut base_msg_len,
                                local_structured_downgrade,
                                &mut structured_tail_reminder_active,
                                &resolve_for_request,
                                before_decision.preserve_tools_on_wrapup,
                            )
                            .await
                        } else {
                            Err(format!(
                                "已达上下文超限自动压缩重试上限（{MAX_CONTEXT_OVERFLOW_RETRIES} 次）"
                            ))
                        };
                        match recover_res {
                            Ok(()) => {
                                tracing::warn!(
                                    model = %spec,
                                    provider = %provider_name,
                                    overflow_retries,
                                    estimated_input,
                                    "model_call: context overflow 400 recovered via emergency compaction; retrying"
                                );
                                continue;
                            }
                            Err(reason) => {
                                record_failed_model_call(
                                    ctx,
                                    &spec,
                                    Some(&provider_name),
                                    attempt,
                                    "CONTEXT_WINDOW_EXCEEDED",
                                    &tried,
                                    llm_call_started,
                                );
                                state.deferred_error = Some(ErrorEvent {
                                    code: "CONTEXT_WINDOW_EXCEEDED".into(),
                                    message: format!(
                                        "请求上下文疑似超出模型 {spec} 的实际窗口上限（估算约 {estimated_input} token）：{reason}。建议执行 /compact 或在 [context_windows] 中为该模型配置实际窗口大小。原始错误：{message}"
                                    ),
                                    details: Some(serde_json::json!({
                                        "model": spec,
                                        "provider": provider_name,
                                        "estimated_input_tokens": estimated_input,
                                        "overflow_retries": overflow_retries,
                                        "raw_error": message,
                                    })),
                                });
                                return None;
                            }
                        }
                    }
                }
                let action = classify_action(&e, default_cooldown_rate_limited);
                let mut loop_ctx = RetryLoopState {
                    spec: &mut spec,
                    tried_specs: &mut tried_specs,
                    tried: &mut tried,
                    request: &mut request,
                    raw_messages_before_fold: &raw_messages_before_fold,
                    local_structured_downgrade: &mut local_structured_downgrade,
                    structured_tail_reminder_active: &mut structured_tail_reminder_active,
                    exclude: &mut exclude,
                    per_cred_attempts: &mut per_cred_attempts,
                    last_error_code: &mut last_error_code,
                    last_transient_pool: &mut last_transient_pool,
                    resolve_for_request: &resolve_for_request,
                    preserve_tools_on_wrapup: before_decision.preserve_tools_on_wrapup,
                    attempt,
                    llm_call_started,
                };
                match handle_retry_or_cooldown(
                    ctx,
                    state,
                    &mut loop_ctx,
                    &client,
                    cred_ptr,
                    &provider_name,
                    &pool_name,
                    &label,
                    action,
                    Some(e),
                    false,
                    true,
                )
                .await
                {
                    ControlFlow::Continue(()) => continue,
                    ControlFlow::Break(()) => return None,
                }
            }
        };

        match process_stream_events(
            &mut *s,
            &mut tried,
            &stream::AttemptCtx {
                provider_name: &provider_name,
                label: &label,
                attempt,
            },
            state,
            ctx,
            default_cooldown_rate_limited,
            &mut first_byte_ms,
        )
        .await
        {
            Ok(out) => {
                state.structured_output_downgrade = local_structured_downgrade;
                let success_pool = zhuye_llm::ModelRegistry::provider_name(&spec).unwrap_or(&spec);
                ctx.registry.record_provider_success(success_pool);
                break (out, client.clone());
            }
            Err(MidstreamFailure {
                action,
                error,
                had_visible_output,
            }) => {
                // 修复原因/依据：流中途失败（含 AgentMessageReset / 故障切换）会丢弃本轮半成品工具调用，
                // 必须清空 parse_tool_args 写入的 invalid_tool_args，防止污染重试或后续回合的 tool_exec。
                state.invalid_tool_args.clear();
                let mut loop_ctx = RetryLoopState {
                    spec: &mut spec,
                    tried_specs: &mut tried_specs,
                    tried: &mut tried,
                    request: &mut request,
                    raw_messages_before_fold: &raw_messages_before_fold,
                    local_structured_downgrade: &mut local_structured_downgrade,
                    structured_tail_reminder_active: &mut structured_tail_reminder_active,
                    exclude: &mut exclude,
                    per_cred_attempts: &mut per_cred_attempts,
                    last_error_code: &mut last_error_code,
                    last_transient_pool: &mut last_transient_pool,
                    resolve_for_request: &resolve_for_request,
                    preserve_tools_on_wrapup: before_decision.preserve_tools_on_wrapup,
                    attempt,
                    llm_call_started,
                };
                match handle_retry_or_cooldown(
                    ctx,
                    state,
                    &mut loop_ctx,
                    &client,
                    cred_ptr,
                    &provider_name,
                    &pool_name,
                    &label,
                    action,
                    error,
                    had_visible_output,
                    false,
                )
                .await
                {
                    ControlFlow::Continue(()) => continue,
                    ControlFlow::Break(()) => return None,
                }
            }
        }
    };
    let crate::graph::nodes::model_call::stream::StreamOutput {
        text: text_buf,
        tool_calls,
        usage,
        provider: success_provider,
        label: success_label,
        truncated,
        thinking: thinking_buf,
        thinking_signature,
        redacted_thinking,
    } = stream_out;

    // v1.x:空结果三连防护(借鉴同类 agent 的 suspicious-empty 检查)—— 模型
    // 正常结束(MessageStop,非截断)却**什么都没产出**(无文本 / 无工具
    // 调用 / 无思考),几乎必然是内容过滤或 provider 异常,静默放行会让
    // 下游把「空」当合法回复无限空转。分类后以结构化错误收口当前 turn,
    // details 持久化 provider 原始归因(raw_finish_reason),冷恢复可查。
    // 注意:reasoning-only(thinking 有内容)不在此列 —— 部分模型合法
    // 返回纯思考轮;截断路径由下方 auto-continue 接管。**且**要求 usage
    // 回执满足「input > 0 且 output == 0」才判可疑 —— 双零是 eval 框架
    // 空脚本形态的合法收尾(mock 恒报 output=4、input=0),input>0 证明
    // 真实 provider 处理过请求,output==0 = provider 自证「什么都没生成」。
    // 真实内容过滤响应恰好落在这个特征上,误报面最小。
    if text_buf.is_empty()
        && tool_calls.is_empty()
        && thinking_buf.is_empty()
        && thinking_signature.is_none()
        && redacted_thinking.is_none()
        && !truncated
        && usage.input_tokens > 0
        && usage.output_tokens == 0
    {
        let raw_finish_reason = "stop";
        tracing::warn!(
            provider = %success_provider,
            model = %spec,
            input_tokens = usage.input_tokens,
            "模型正常结束但产出为空,判为可疑空结果并终止当前 turn"
        );
        record_failed_model_call(
            ctx,
            &spec,
            Some(&success_provider),
            0,
            "suspicious empty model result",
            &tried,
            llm_call_started,
        );
        state.deferred_error = Some(ErrorEvent {
            code: "suspicious_empty_model_result".into(),
            message: "模型正常结束但未产出任何内容(可能被内容过滤或 provider \
                      异常);已终止当前 turn,可重试或更换模型。"
                .into(),
            details: Some(serde_json::json!({
                "raw_finish_reason": raw_finish_reason,
                "provider": success_provider,
                "credential_label": success_label,
                "input_tokens": usage.input_tokens,
                "output_tokens": usage.output_tokens,
            })),
        });
        return None;
    }

    // 每步调用已通过 `persist_assistant_step` 增量持久化，此处只需清空准备接纳本步输出。
    state.latest_content.clear();
    let continuation_prefix = if tool_calls.is_empty() {
        state.structured_continuation_prefix.take()
    } else {
        state.structured_continuation_prefix.take();
        None
    };
    let raw_step_text = text_buf.clone();
    let assembled_text = match continuation_prefix {
        Some(prefix) => format!("{prefix}{text_buf}"),
        None => text_buf,
    };
    // 完整 assistant 文本快照:供 telemetry、截断续写与引擎侧 JSON Schema 校验使用。
    let text_for_telemetry = assembled_text.clone();
    if !assembled_text.is_empty() {
        state.latest_content.push(ContentBlock::Text {
            text: assembled_text,
        });
    }
    for (id, name, args) in &tool_calls {
        state.latest_content.push(ContentBlock::ToolUse {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        });
    }
    // 增量落盘:续写步骤仅落盘本步增量 raw_step_text，使 `coalesce_turn_messages`
    // 归并后恰好等于完整 JSON（避免前缀重复）。
    if raw_step_text != text_for_telemetry {
        let mut step_blocks = Vec::new();
        if !raw_step_text.is_empty() {
            step_blocks.push(ContentBlock::Text {
                text: raw_step_text.clone(),
            });
        }
        for (id, name, args) in &tool_calls {
            step_blocks.push(ContentBlock::ToolUse {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
            });
        }
        persist_assistant_step(ctx, &step_blocks).await;
    } else {
        persist_assistant_step(ctx, &state.latest_content).await;
    }
    // 原子更新回合累计用量与最近一次 LLM 输入水位（修复 cached_tokens 误累加 cache_write_tokens
    // 及 M8 误用累计值触发幽灵压缩的双重问题）。
    state.metrics.record_model_usage(&usage);
    // 修复原因/依据(L159):把本次单次请求真实上下文 input_tokens 同步到共享槽,
    // 使 `get_context_remaining` 按当前上下文占用而非累计 session_usage 计算窗口剩余。
    *ctx.cache.last_context_tokens.write() = Some(usage.input_tokens);
    crate::config::accumulate_token_usage(&mut ctx.session_usage.write(), &usage);
    ctx.session_total_tokens_u64.fetch_add(
        u64::from(usage.total_tokens),
        std::sync::atomic::Ordering::AcqRel,
    );
    // 单次模型调用成功，重置连续失败计数。
    state.consecutive_llm_failures = 0;
    // Plugin v2:模型单次流式调用完成钩子(配额统计/耗尽冷却与观测插件均由钩子执行)。
    let after_decision = ctx
        .hook_engine
        .dispatch(&HookEvent::AfterModelCall {
            model_spec: spec.clone(),
            provider: success_provider.clone(),
            credential_label: success_label.clone(),
            usage: usage.clone(),
            truncated,
            has_tool_calls: !tool_calls.is_empty(),
            elapsed_ms: llm_call_started.elapsed().as_millis() as u64,
            ctx: build_hook_ctx(ctx),
        })
        .await
        .resolve();
    for msg in after_decision.injected {
        if !msg.content.trim().is_empty() {
            // 修复原因/依据：此处尚未 push Assistant 消息，且若有 tool_calls 下一步必须是 ToolResult；
            // 暂存到 `pending_after_model_reminders` 于下一次 `model_call` 请求级尾部注入，保持消息配对与前缀缓存稳定。
            state.pending_after_model_reminders.push(msg.content);
        }
    }
    for payload in after_decision.emitted_events {
        match serde_json::from_value::<EventMsg>(payload) {
            Ok(msg) => {
                let _ = ctx.event_tx.send(Event::new(ctx.sub_id.clone(), msg)).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "AfterModelCall 插件发出的 EventMsg 反序列化失败，已忽略");
            }
        }
    }
    for cd in after_decision.cooldowns {
        let dur = Duration::from_millis(cd.duration_ms);
        let reason = match &cd.quota_notice {
            Some(q) => CooldownReason::QuotaExhausted {
                window_ends_secs: q.window_ends_secs,
            },
            None => CooldownReason::Overloaded,
        };
        ctx.registry
            .mark_cooldown(&cd.provider, &cd.label, dur, reason);
        if let Some(q) = cd.quota_notice {
            tracing::info!(
                provider = %cd.provider,
                label = %cd.label,
                used = q.used_tokens,
                window_ends_secs = q.window_ends_secs,
                "after_model_call hook: token plan quota exhausted; switching to next credential"
            );
            let _ = ctx
                .event_tx
                .send(Event::new(
                    zhuye_protocol::EVENT_ID_NONE,
                    EventMsg::QuotaExhausted(QuotaExhaustedEvent {
                        provider: cd.provider,
                        label: cd.label,
                        used_tokens: q.used_tokens,
                        max_tokens: q.max_tokens,
                        window_ends_secs: q.window_ends_secs,
                    }),
                ))
                .await;
        }
    }
    let cost_usd = zhuye_llm::providers::price(&spec, &usage);
    if let Some(usd) = cost_usd {
        let mut ledger = ctx.spend_ledger.lock();
        ledger.settle(
            0.0,
            zhuye_llm::SpendEntry {
                attribution: format!("step:{}:{}", ctx.turn_id, spec),
                usd,
                input_tokens: u64::from(usage.input_tokens),
                output_tokens: u64::from(usage.output_tokens),
                cached: usage.cached_tokens > 0,
            },
        );
        let check = ledger.check(0.0);
        if check.warn && !check.reason.is_empty() {
            tracing::warn!(model = %spec, usd, reason = %check.reason, "SpendLedger budget notice");
        }
        drop(ledger);
        if let Some(tb) = zhuye_llm::task_budget::current_task_budget()
            && let Err(err) = tb.record_cost(usd)
        {
            tracing::warn!(model = %spec, usd, error = %err, "TaskBudget max_cost_usd reached");
        }
    }
    let budget_exceeded =
        crate::config::is_token_budget_exceeded(
            &ctx.session_usage,
            &ctx.session_total_tokens_u64,
            &ctx.token_budget,
        ) || crate::config::is_cost_budget_exceeded(&ctx.spend_ledger, &ctx.max_cost_usd);
    // 修复原因/依据(L100):line 1088 已完成本步助手内容增量落盘;此前超预算分支在发 TokenCount
    // 与写遥测前就重复 persist 并提前 return None,导致超预算那一步丢失计费/TokenCount/telemetry。
    // 统一先完成事件、rollout 记账和 telemetry 记录后再检查 `budget_exceeded` 退出。
    let bare_model = spec.split_once('/').map_or(spec.as_str(), |(_, m)| m);
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::TokenCount(TokenCountEvent {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                total_tokens: usage.total_tokens,
                cost_usd,
                provider: Some(success_provider.clone()),
                credential_label: Some(success_label.clone()),
                // v1.x 模型级统计:使用实际命中的 `spec`,确保 BeforeModelCall/OnModelPoolExhausted
                // 切模后用量账本与 TokenCount 归属到真实消费模型。
                model: Some(spec.clone()),
                // v1.x:本条是**单次调用**的快照(回合累计由回合收尾处
                // 另发一条 `turn_total = true` 的事件)。
                turn_total: false,
            }),
        ))
        .await;

    // v1.x: 追加持久化 record —— 让 CLI 跨进程可见累计。
    // 复用已计算好的 `usage` 与 `cost_usd`(不重新调 `price()`,避免两次调用
    // 对未在 pricing 表的 model 行为不一致)。best-effort:`record()` 失败仅
    // warn,不 abort 当前 turn —— model_call 不能因落盘失败中断主流程。
    // `model` / `provider` 供 `session_stats` 按模型分组聚合(旧 JSONL 无
    // 这两字段,聚合方回退 SessionMeta.model)。
    if let Some(recorder) = ctx.recorder.clone() {
        recorder
            .record(RolloutRecord::TokenCount {
                turn_id: ctx.turn_id,
                usage: usage.clone(),
                cost_usd,
                model: Some(spec.clone()),
                provider: Some(success_provider.clone()),
                at: chrono::Utc::now(),
            })
            .await
            .unwrap_or_else(|e| tracing::warn!("rollout: TokenCount record failed: {e}"));
    }
    if let Some(sink) = ctx.telemetry.as_ref()
        && sink.enabled()
    {
        let model_ref = zhuye_telemetry::ModelRef {
            model_id: bare_model.to_string(),
            provider_id: Some(success_provider.clone()),
            role: Some("main".into()),
            source: Some("main_turn".into()),
        };
        // 完整记录本次调用的请求与响应,便于离线分析与 /traces 详情展示。
        // 体积由 `serialize_redacted` 的 16 KiB 字段截断 + 密钥脱敏兜底,
        // 文件按 session 隔离 + 256 KiB×3 轮转,无膨胀失控风险。
        let resp_record = serde_json::json!({
            "finish_reason": if tool_calls.is_empty() { "stop" } else { "tool-calls" },
            // v1.x:TTFT 拆解(毫秒)—— prepare = spec 解析到请求发出;
            // first_byte = 请求发出到首个流事件。
            "stage_ms": {
                "prepare": prepare_started.elapsed().as_millis() as u64,
                "first_byte": first_byte_ms,
            },
            "text": text_for_telemetry,
            "tool_calls": tool_calls.iter().map(|(id, name, args)| serde_json::json!({
                "id": id,
                "name": name,
                "arguments": args,
            })).collect::<Vec<_>>(),
        });
        // req_record:完整 messages + system + thinking + cache_control + tool 名;
        // 工具默认只留名避免存完整 ToolSpec 体量过大;v1.x:
        // `[telemetry].record_tool_schemas = true` 时额外记完整 schema
        // (name + description + parameters JSON Schema)。
        let mut req_record = serde_json::json!({
            "model": spec,
            "attempt": attempt,
            "provider": success_provider,
            "credential_label": success_label,
            "messages": serde_json::to_value(&request.messages).unwrap_or(serde_json::Value::Null),
            "system": serde_json::to_value(&request.system).unwrap_or(serde_json::Value::Null),
            "tool_names": request.tools.iter().map(|t| t.name().to_string()).collect::<Vec<_>>(),
            "thinking": serde_json::to_value(&request.thinking).unwrap_or(serde_json::Value::Null),
            "cache_control": serde_json::to_value(&request.cache_control).unwrap_or(serde_json::Value::Null),
        });
        if sink.record_tool_schemas() {
            req_record["tool_schemas"] =
                serde_json::to_value(&request.tools).unwrap_or(serde_json::Value::Null);
        }
        if ctx.response_format.is_some() {
            req_record["response_format"] =
                serde_json::to_value(&request.response_format).unwrap_or(serde_json::Value::Null);
            req_record["response_format_downgrade"] =
                serde_json::json!(state.structured_output_downgrade);
        }
        let model_span_id = sink.record_model_call_with_span(
            ctx.telemetry_turn_span_id.as_deref(),
            Some(&ctx.turn_id.to_string()),
            model_ref,
            req_record,
            resp_record,
            zhuye_telemetry::UsageSnapshot {
                input_tokens: usage.input_tokens as u64,
                output_tokens: usage.output_tokens as u64,
                cached_tokens: usage.cached_tokens as u64,
                cache_write_tokens: usage.cache_write_tokens as u64,
                total_tokens: usage.total_tokens as u64,
                cost_usd,
            },
            llm_call_started.elapsed().as_millis() as u64,
            attempt,
            zhuye_telemetry::SpanStatus::Completed,
            "main_turn",
        );
        state.active_model_span_id = (!model_span_id.is_empty()).then_some(model_span_id);
    }
    if budget_exceeded {
        state.budget_exceeded = true;
        return None;
    }

    // M2-fix: 把本轮 assistant 输出(text + tool_use)提交到会话历史
    {
        let assistant_text: Option<String> = (!raw_step_text.is_empty()).then_some(raw_step_text);
        let assistant_tool_calls: Vec<zhuye_llm::ToolCallRequest> = state
            .latest_content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, name, args } => Some(zhuye_llm::ToolCallRequest {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: args.clone(),
                }),
                _ => None,
            })
            .collect();
        if assistant_text.is_some()
            || !assistant_tool_calls.is_empty()
            || thinking_signature.is_some()
            || redacted_thinking.is_some()
        {
            state
                .messages
                .messages
                .push(ChatMessage::Assistant(AssistantContent {
                    text: assistant_text,
                    tool_calls: assistant_tool_calls,
                    // 持久化本轮 thinking、signature 与 redacted_thinking，使其在多轮上下文中往返。
                    // Anthropic/Responses/Google provider 按签名或加密密文段还原思维块。
                    thinking: (!thinking_buf.is_empty()).then_some(thinking_buf),
                    thinking_signature,
                    redacted_thinking,
                }));
        }
    }

    // v1.x prompt cache 保温:成功调用后把本请求登记为保温候选,并在
    // 「下一步还有模型调用」(产生了工具调用)时排程回合内保温。
    // 候选 = 本次 wire 请求(已 fold + 注入断点)逐字节克隆 + 同一凭据
    // 的 client 句柄 —— 重放仅改 max_tokens=1 与 warm_replay 标记,
    // 前缀字节一致(见 crate::cache_warming 零污染不变式)。
    // v1.x:更新 compact 主前缀槽(摘要请求命中主前缀缓存)。指纹
    // (system 块数 + 首块长度 + 工具数)未变则跳过,避免每步深拷贝。
    {
        let fingerprint = (
            request.system.0.len(),
            request.system.0.first().map_or(0, |b| b.text.len()),
            request.tools.len(),
        );
        let needs_update = ctx
            .compaction
            .compact_main_prefix
            .read()
            .as_ref()
            .is_none_or(|(sys, tools)| {
                (
                    sys.0.len(),
                    sys.0.first().map_or(0, |b| b.text.len()),
                    tools.len(),
                ) != fingerprint
            });
        if needs_update {
            *ctx.compaction.compact_main_prefix.write() =
                Some((request.system.clone(), request.tools.clone()));
        }
    }
    // v1.x:Prompt Snapshot 捕获 —— 本进程内首个成功调用(或代际失效
    // 后的首次成功)按当前 system 定格;有 recorder 时同步落盘(resume
    // 恢复源)。快照激活中(校验通过)则不重复捕获。
    {
        let capture_key = crate::prompt_cache::PrefixKey {
            model: spec.clone(),
            generation: ctx.cache.current_generation(),
            permission_mode: current_mode,
            tools_fingerprint: crate::prompt_cache::PromptPrefixCache::compute_tools_fingerprint(
                &request.tools,
            ),
            mutable_memory: cur_memory.clone(),
            mutable_persona: cur_persona.clone(),
            frozen_sections_fingerprint: state.frozen_sections_fingerprint,
        };
        if let Some(system_json) = ctx
            .cache
            .prefix_cache
            .capture_if_stale(&capture_key, &request.system)
            && let Some(rec) = ctx.recorder.as_ref()
        {
            let _ = rec
                .record(zhuye_protocol::RolloutRecord::PromptSnapshot {
                    model: spec.clone(),
                    system_json,
                    at: chrono::Utc::now(),
                })
                .await;
        }
    }
    if ctx.cache.warming.settings().enabled {
        let warming = &ctx.cache.warming;
        let replayable = success_client.warming_replayable(&request);
        warming.record_candidate(crate::cache_warming::WarmCandidate {
            request: request.clone(),
            model_spec: spec.clone(),
            prompt_tokens: usage.input_tokens,
            observation: zhuye_llm::CacheObservation {
                cached_tokens: usage.cached_tokens,
                cache_write_tokens: usage.cache_write_tokens,
            },
            client: Arc::clone(&success_client),
            credential_label: success_label.clone(),
            generation: ctx.cache.current_generation(),
            created_at: std::time::Instant::now(),
            replayable,
            task_budget: zhuye_llm::task_budget::current_task_budget(),
            turn_id: ctx.turn_id,
        });
        // 显式 thinking(Anthropic Enabled)不可重放:不排程,不发事件
        // (每步工具后都走这里,发事件是噪声;枚举值保留供防御分支)。
        if !tool_calls.is_empty() && replayable {
            warming.schedule(zhuye_llm::WarmingPhase::Turn);
        }
    }

    if state.force_final_answer {
        // 插件若通过 `FilterTools::preserve_on_wrapup` 声明受控收尾期保留工具，则路由至 `ToolExec` 真执行；
        // 否则维持安全阀「不再执行新工具调用」并进入收口校验/CheckStop。
        if before_decision.preserve_tools_on_wrapup && !tool_calls.is_empty() {
            return Some(GraphNode::ToolExec);
        }
        if structured_json_active
            && let Some(rf) = ctx.response_format.as_ref()
            && let Err(reason) = zhuye_llm::validate_response_json(&text_for_telemetry, rf)
        {
            state.deferred_error = Some(ErrorEvent {
                code: "STRUCTURED_OUTPUT_INVALID".into(),
                message: format!("强制收尾后的结构化 JSON 输出校验失败：{reason}"),
                details: Some(serde_json::json!({
                    "reason": reason,
                    "repairs": state.structured_output_repairs,
                    "truncated": truncated,
                    "response_format_downgrade": state.structured_output_downgrade,
                })),
            });
            return None;
        }
        return Some(GraphNode::CheckStop);
    }

    if tool_calls.is_empty() {
        if truncated && state.auto_continue_count < MAX_AUTO_CONTINUATIONS {
            state.auto_continue_count = state.auto_continue_count.saturating_add(1);
            tracing::info!(
                iteration = state.iteration,
                auto_continue = state.auto_continue_count,
                structured_json = structured_json_active,
                "output truncated by max_tokens; auto-continuing",
            );
            let continuation_msg = if structured_json_active {
                // 修复原因/依据：此前截断续写要求输出 `FINAL ANSWER:` 且下轮清空 latest_content，
                // 直接破坏 JSON 语法并丢失前半段内容。
                state.structured_continuation_prefix = Some(text_for_telemetry);
                "Your previous JSON response was cut off because it reached the output length \
                 limit. Continue outputting the remaining raw JSON verbatim, picking up at the \
                 exact next character after your previous output. Do NOT repeat what you already \
                 wrote, do NOT wrap in markdown code fences, and do NOT add any prose."
                    .to_string()
            } else {
                format!(
                    "Your previous response was cut off \
                     because it reached the output length limit. Continue and complete \
                     your answer. Pick up exactly where your previous message left \
                     off — do not repeat what you already wrote. When you have enough \
                     to answer, finish with: {}.",
                    zhuye_prompt::FINAL_ANSWER_TEMPLATE
                )
            };
            state
                .messages
                .messages
                .push(crate::reminder::chat_message(&continuation_msg));
            return Some(GraphNode::PreLoop);
        }
        if structured_json_active
            && let Some(rf) = ctx.response_format.as_ref()
            && let Err(reason) = zhuye_llm::validate_response_json(&text_for_telemetry, rf)
        {
            if state.structured_output_repairs < MAX_STRUCTURED_OUTPUT_REPAIRS {
                state.structured_output_repairs = state.structured_output_repairs.saturating_add(1);
                tracing::warn!(
                    iteration = state.iteration,
                    attempt = state.structured_output_repairs,
                    %reason,
                    "structured JSON validation failed; scheduling repair retry"
                );
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::AgentMessageReset(AgentMessageResetEvent {
                            reason_code: "STRUCTURED_OUTPUT_REPAIR".into(),
                            retry_in_ms: 0,
                        }),
                    ))
                    .await;
                state
                    .messages
                    .messages
                    .push(crate::reminder::chat_message(&format!(
                        "Your previous response failed structured JSON validation: {reason}. \
                     Respond again with ONLY a single complete, valid raw JSON value matching \
                     the required schema. Do NOT wrap the output in markdown code fences (```) \
                     or add any prose outside the JSON."
                    )));
                return Some(GraphNode::PreLoop);
            }
            tracing::warn!(
                iteration = state.iteration,
                repairs = state.structured_output_repairs,
                %reason,
                "structured JSON validation exhausted repair retries"
            );
            state.deferred_error = Some(ErrorEvent {
                code: "STRUCTURED_OUTPUT_INVALID".into(),
                message: format!(
                    "结构化 JSON 输出校验失败（已重试 {} 次）：{reason}",
                    state.structured_output_repairs
                ),
                details: Some(serde_json::json!({
                    "reason": reason,
                    "repairs": state.structured_output_repairs,
                    "truncated": truncated,
                    "response_format_downgrade": state.structured_output_downgrade,
                })),
            });
            return None;
        }
        if state.nudge_final_sent {
            state.hit_max_iterations = true;
        }
        Some(GraphNode::CheckStop)
    } else {
        Some(GraphNode::ToolExec)
    }
}

/// 重试退避期间仍响应回合取消。
async fn retry_cancelled(cancel: &tokio_util::sync::CancellationToken, delay_ms: u64) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = sleep(Duration::from_millis(delay_ms)) => false,
    }
}

/// 按运行环境的测试上界（若有）裁剪实际 sleep 时长，并保留事件展示的真实退避毫秒数。
async fn retry_backoff_sleep(ctx: &NodeContext, delay_ms: u64) -> bool {
    let effective_ms = match ctx.env.retry_backoff_cap_ms {
        Some(cap) => delay_ms.min(cap),
        None => delay_ms,
    };
    retry_cancelled(&ctx.cancel, effective_ms).await
}

/// 按降级阶梯计算当前请求应发往 wire 的有效 `ResponseFormat`。
///
/// - `0`：保持原始配置；
/// - `1`：`JsonSchema { strict: true }` 降为 `strict: false`；
/// - `2`：`JsonSchema` 降为 `JsonObject`；
/// - `>= 3`：清空 wire `response_format`，完全依赖请求级提示词 + 引擎侧校验。
fn apply_response_format_downgrade(
    base: Option<&zhuye_llm::ResponseFormat>,
    level: u8,
) -> Option<zhuye_llm::ResponseFormat> {
    use zhuye_llm::ResponseFormat;
    let base = base?;
    match (base, level) {
        (ResponseFormat::Text, _) => Some(ResponseFormat::Text),
        (_, 0) => Some(base.clone()),
        (
            ResponseFormat::JsonSchema {
                name,
                schema,
                strict: true,
            },
            1,
        ) => Some(ResponseFormat::JsonSchema {
            name: name.clone(),
            schema: schema.clone(),
            strict: false,
        }),
        (ResponseFormat::JsonSchema { .. }, 1 | 2) | (ResponseFormat::JsonObject, 1 | 2) => {
            Some(ResponseFormat::JsonObject)
        }
        _ => None,
    }
}

/// 根据当前实际发送的 `ResponseFormat` 与已降级档位，计算下一档有效降级目标（不重复发送同一形态）。
fn next_response_format_downgrade(
    current: Option<&zhuye_llm::ResponseFormat>,
    current_level: u8,
) -> Option<u8> {
    use zhuye_llm::ResponseFormat;
    match current {
        Some(ResponseFormat::JsonSchema { strict: true, .. }) if current_level < 1 => Some(1),
        Some(ResponseFormat::JsonSchema { .. }) if current_level < 2 => Some(2),
        Some(ResponseFormat::JsonObject) if current_level < 3 => Some(3),
        _ => None,
    }
}

/// 应用有效 `response_format` 并在请求尾部按需注入 `<system-reminder>` 结构化提示。
///
/// 纪律：绝不改写冻结的 `request.system` 前缀块或持久化 `state.messages` / rollout。
/// 返回本次调用后请求尾部是否挂着由本函数写入的结构化提醒（便于降级重试时原位替换）。
fn prepare_structured_request(
    request: &mut ChatRequest,
    base_rf: Option<&zhuye_llm::ResponseFormat>,
    downgrade: u8,
    json_mode_supported: bool,
    had_tail_reminder: bool,
) -> bool {
    use zhuye_llm::ResponseFormat;
    if had_tail_reminder {
        request.messages.pop();
    }
    let Some(base) = base_rf else {
        request.response_format = None;
        return false;
    };
    if matches!(base, ResponseFormat::Text) {
        request.response_format = Some(ResponseFormat::Text);
        return false;
    }

    let effective = if json_mode_supported {
        apply_response_format_downgrade(Some(base), downgrade)
    } else {
        None
    };
    let reminder_text = match effective.as_ref() {
        None => zhuye_llm::format_schema_prompt_instruction(base, "", true),
        Some(ResponseFormat::JsonObject) => {
            if matches!(base, ResponseFormat::JsonSchema { .. }) {
                // 网关不支持 json_schema 已降为 json_object，必须把完整 schema 补进尾部提示。
                zhuye_llm::format_schema_prompt_instruction(base, "", true)
            } else if !zhuye_llm::has_json_keyword(&request.system, &request.messages) {
                zhuye_llm::format_schema_prompt_instruction(base, "", false)
            } else {
                String::new()
            }
        }
        Some(ResponseFormat::JsonSchema { schema, strict, .. }) => {
            if *strict {
                let folded = zhuye_llm::fold_schema_with_strict(schema, true);
                if !folded.notes.is_empty() {
                    zhuye_llm::format_schema_prompt_instruction(base, &folded.notes, false)
                } else {
                    String::new()
                }
            } else if downgrade >= 1 {
                zhuye_llm::format_schema_prompt_instruction(base, "", true)
            } else {
                String::new()
            }
        }
        Some(ResponseFormat::Text) => String::new(),
    };

    request.response_format = effective;
    if reminder_text.is_empty() {
        false
    } else {
        request
            .messages
            .push(crate::reminder::chat_message(&reminder_text));
        true
    }
}

fn build_hook_ctx(ctx: &NodeContext) -> HookContext {
    HookContext {
        session_id: ctx.session_id,
        turn_id: ctx.turn_id,
        workspace: ctx.env.current_workspace(),
        permission_mode: ctx.env.permission_mode(),
        approval_policy: None,
    }
}

fn extract_last_user_text(messages: &[ChatMessage]) -> String {
    for msg in messages.iter().rev() {
        if let ChatMessage::User(uc) = msg {
            let mut text = String::new();
            for block in &uc.blocks {
                if let zhuye_llm::ContentBlock::Text { text: t } = block {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() && !crate::reminder::is_reminder_text(trimmed) {
                return text;
            }
        }
    }
    String::new()
}

fn estimate_prompt_chars(messages: &[ChatMessage]) -> usize {
    fn blocks_chars(blocks: &[zhuye_llm::ContentBlock]) -> usize {
        blocks
            .iter()
            .map(|b| match b {
                zhuye_llm::ContentBlock::Text { text } => text.chars().count(),
                zhuye_llm::ContentBlock::Image { data, .. }
                | zhuye_llm::ContentBlock::Audio { data, .. } => data.len(),
                zhuye_llm::ContentBlock::Document {
                    data,
                    extracted_text,
                    ..
                } => extracted_text
                    .as_deref()
                    .map_or(data.len(), |t| t.chars().count()),
            })
            .sum()
    }

    messages
        .iter()
        .map(|m| match m {
            ChatMessage::User(uc) => blocks_chars(&uc.blocks),
            ChatMessage::Assistant(ac) => {
                ac.text.as_ref().map_or(0, |t| t.chars().count())
                    + ac.thinking.as_ref().map_or(0, |t| t.chars().count())
                    + ac.tool_calls
                        .iter()
                        .map(|tc| tc.name.len() + tc.arguments.to_string().len())
                        .sum::<usize>()
            }
            ChatMessage::Tool(tr) => blocks_chars(&tr.content),
            ChatMessage::System(s) => s.chars().count(),
        })
        .sum()
}

struct PoolFallbackSwitch {
    new_spec: String,
    new_effort: Option<zhuye_protocol::ReasoningEffortMirror>,
    reason: String,
}

async fn dispatch_pool_exhausted(
    ctx: &NodeContext,
    current_spec: &str,
    attempt: u32,
    tried_specs: &[String],
    last_error_code: Option<String>,
) -> Option<PoolFallbackSwitch> {
    let resolved = ctx
        .hook_engine
        .dispatch(&HookEvent::OnModelPoolExhausted {
            current_spec: current_spec.to_string(),
            role: "main".to_string(),
            attempt,
            tried_specs: tried_specs.to_vec(),
            last_error_code,
            ctx: build_hook_ctx(ctx),
        })
        .await
        .resolve();
    let sw = resolved.switched_model?;
    let next_spec = sw.model_spec.trim().to_string();
    if next_spec.is_empty() || tried_specs.iter().any(|s| s == &next_spec) {
        return None;
    }
    Some(PoolFallbackSwitch {
        new_spec: next_spec,
        new_effort: sw.effort,
        reason: if sw.reason.trim().is_empty() {
            "all_credentials_exhausted".to_string()
        } else {
            sw.reason
        },
    })
}

/// 收到上下文超限 HTTP 400 后执行一次强制压缩，若确实压小则原地重建出站请求。
#[allow(clippy::too_many_arguments)]
async fn try_recover_context_overflow<F>(
    ctx: &NodeContext,
    state: &mut AgentState,
    spec: &str,
    request: &mut ChatRequest,
    raw_messages_before_fold: &mut Vec<ChatMessage>,
    base_msg_len: &mut usize,
    local_structured_downgrade: u8,
    structured_tail_reminder_active: &mut bool,
    resolve_for_request: &F,
    strip_tools: bool,
) -> Result<(), String>
where
    F: Fn(&str, &mut Vec<zhuye_llm::ToolSpec>, &mut zhuye_llm::SystemBlocks),
{
    let Some(m4) = ctx.m4.as_ref() else {
        return Err("当前会话未挂载上下文压缩器".to_string());
    };
    let safe_base_len = (*base_msg_len).min(raw_messages_before_fold.len());
    let base_slice = &raw_messages_before_fold[..safe_base_len];
    let before_est = zhuye_compact::tokens::estimate_messages(base_slice);
    let preserve_tools = ctx.tools_queue.registry().preserve_tool_names();
    let outcome = m4
        .compactor
        .compact_outcome_with_policy(
            base_slice,
            state.compaction_summary.as_deref(),
            Some(u32::MAX),
            None,
            true,
            &preserve_tools,
            None,
        )
        .await;
    let zhuye_compact::CompactionOutcome::Applied {
        messages: compacted,
        event,
        summary_text,
        ..
    } = outcome
    else {
        return Err("紧急压缩未产生可移除内容".to_string());
    };
    let after_est = zhuye_compact::tokens::estimate_messages(&compacted);
    if after_est >= before_est {
        return Err(format!(
            "紧急压缩未能降低估算水位（{before_est} -> {after_est} token）"
        ));
    }

    state.messages.messages = compacted.clone();
    if summary_text.is_some() {
        state.compaction_summary = summary_text.clone();
    }
    state.compact_triggered = true;
    let strategy_str = match event.strategy {
        zhuye_protocol::event_msg::ContextCompactedStrategy::Noop => "noop",
        zhuye_protocol::event_msg::ContextCompactedStrategy::Microcompact => "microcompact",
        zhuye_protocol::event_msg::ContextCompactedStrategy::SmartPrune => "smart_prune",
        zhuye_protocol::event_msg::ContextCompactedStrategy::LlMSummarize => "llm_summarize",
    };
    let removed_count = event.removed_messages;
    let before_tokens = event.before_tokens;
    let after_tokens = event.after_tokens;
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::ContextCompacted(event),
        ))
        .await;
    if let Some(rec) = ctx.recorder.as_ref() {
        let context_snapshot = crate::resume::encode_context_snapshot(&compacted).ok();
        let _ = rec
            .record(RolloutRecord::Compaction {
                turn_id: ctx.turn_id,
                strategy: strategy_str.into(),
                removed_count,
                summary: summary_text.unwrap_or_default(),
                before_tokens,
                after_tokens,
                context_snapshot,
            })
            .await;
    }

    // 保留尾部临时提醒消息并重建请求，避免重复折叠/脱敏旧消息。
    let tail = raw_messages_before_fold[safe_base_len..].to_vec();
    let mut rebuilt = compacted;
    *base_msg_len = rebuilt.len();
    rebuilt.extend(tail);
    *raw_messages_before_fold = rebuilt.clone();
    request.messages = rebuilt;
    resolve_for_request(spec, &mut request.tools, &mut request.system);
    if strip_tools {
        request.tools.clear();
    }
    request.fold_system_messages();
    *structured_tail_reminder_active = prepare_structured_request(
        request,
        ctx.response_format.as_ref(),
        local_structured_downgrade,
        ctx.registry
            .peek_client(spec)
            .is_none_or(|c| c.capabilities().json_mode),
        false,
    );
    apply_outbound_traffic_transforms(ctx, spec, request).map_err(|err| {
        format!(
            "重建请求后被出站安全变换拦截（{}）：{}",
            err.code, err.message
        )
    })?;
    if let Some(caps) = ctx.registry.peek_client(spec).map(|c| c.capabilities())
        && caps.prompt_caching
    {
        let _ = zhuye_prompt::inject_cache_control(request, &caps);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_pool_fallback_switch<F>(
    ctx: &NodeContext,
    spec: &mut String,
    tried_specs: &mut Vec<String>,
    request: &mut ChatRequest,
    raw_messages_before_fold: &[ChatMessage],
    local_structured_downgrade: &mut u8,
    structured_tail_reminder_active: &mut bool,
    exclude: &mut Vec<Arc<dyn zhuye_llm::ModelClient>>,
    resolve_for_request: &F,
    strip_tools: bool,
    sw: PoolFallbackSwitch,
) -> Result<(), zhuye_sanitize::traffic::TrafficTransformError>
where
    F: Fn(&str, &mut Vec<zhuye_llm::ToolSpec>, &mut zhuye_llm::SystemBlocks),
{
    let previous_spec = spec.clone();
    *spec = sw.new_spec;
    tried_specs.push(spec.clone());
    request.model = spec
        .split_once('/')
        .map_or(spec.as_str(), |(_, m)| m)
        .to_string();
    if let Some(new_effort) = sw.new_effort {
        *ctx.effort.write() = new_effort;
        ctx.effort_explicit
            .store(true, std::sync::atomic::Ordering::Release);
        request.thinking = Some(resolve_thinking_for_spec(ctx, spec, new_effort));
    } else {
        let eff = *ctx.effort.read();
        request.thinking = Some(resolve_thinking_for_spec(ctx, spec, eff));
    }
    // 修复原因/依据：从 fold_system_messages 和出站脱敏前的原始消息快照重建请求，
    // 保证内联 System 消息不丢失、不重复执行出站脱敏、且旧模型的 response_format 降级档位不泄漏至新模型。
    request.messages = raw_messages_before_fold.to_vec();
    *local_structured_downgrade = 0;
    *structured_tail_reminder_active = false;
    resolve_for_request(spec, &mut request.tools, &mut request.system);
    // 修复原因/依据：task budget 收口分支可能在 resolve_for_request 构造后将 state.force_final_answer 置真；
    // 跨池 fallback 重建工具列表时仍须保持清空（除非策略允许保留收尾工具）。
    if strip_tools {
        request.tools.clear();
    }
    request.fold_system_messages();
    *structured_tail_reminder_active = prepare_structured_request(
        request,
        ctx.response_format.as_ref(),
        *local_structured_downgrade,
        ctx.registry
            .peek_client(spec)
            .is_none_or(|c| c.capabilities().json_mode),
        false,
    );
    apply_outbound_traffic_transforms(ctx, spec, request)?;
    if let Some(caps) = ctx.registry.peek_client(spec).map(|c| c.capabilities())
        && caps.prompt_caching
    {
        let _ = zhuye_prompt::inject_cache_control(request, &caps);
    }
    // 排除集按 client 指针比对,跨池不复用 —— 清空后新池全池重新参与派位。
    exclude.clear();
    tracing::info!(
        from = %previous_spec,
        to = %spec,
        reason = %sw.reason,
        "model_call: credential pool exhausted; switching via OnModelPoolExhausted hook"
    );
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::Routing(RoutingEvent {
                kind: RoutingEventKind::SpecFallback,
                role: "main".into(),
                from_credential: Some(previous_spec),
                to_credential: Some(spec.clone()),
                reason: sw.reason,
                cooldown_until_ms: None,
            }),
        ))
        .await;
    Ok(())
}

/// 按目标模型与 `effort` 显式状态推导 `ThinkingConfig`：
/// Anthropic / Google 在显式配置或 `effort > Low` 时映射为 `ThinkingConfig::Enabled { budget_tokens }`，
/// 默认未显式设 effort 时保留 `OpenAIReasoning` 以维持 1-token cache warming 可重放契约。
fn resolve_thinking_for_spec(
    ctx: &NodeContext,
    spec: &str,
    effort: zhuye_protocol::ReasoningEffortMirror,
) -> zhuye_llm::ThinkingConfig {
    use std::sync::atomic::Ordering;
    use zhuye_llm::{ProviderKind, ReasoningEffort, ThinkingConfig};

    let is_anthropic_or_google = ctx.registry.peek_client(spec).is_some_and(|c| {
        matches!(
            c.provider_kind(),
            ProviderKind::Anthropic | ProviderKind::Google
        )
    });
    if is_anthropic_or_google
        && (ctx.effort_explicit.load(Ordering::Acquire)
            || effort != zhuye_protocol::ReasoningEffortMirror::Low)
    {
        let clamped = zhuye_llm::clamp_effort_for_model(effort.into(), spec);
        let budget_tokens = match clamped {
            ReasoningEffort::Low => 1024,
            ReasoningEffort::Medium => 4096,
            ReasoningEffort::High => 8192,
            ReasoningEffort::XHigh => 16384,
            ReasoningEffort::Max | ReasoningEffort::Ultra => 24576,
        };
        ThinkingConfig::Enabled { budget_tokens }
    } else {
        ThinkingConfig::OpenAIReasoning {
            effort: effort.into(),
        }
    }
}

/// 执行插件注册的出站流量变换管道；任意插件返回 `Err` 均必须触发 fail-closed 拦截发送。
fn apply_outbound_traffic_transforms(
    ctx: &NodeContext,
    spec: &str,
    request: &mut ChatRequest,
) -> Result<(), zhuye_sanitize::traffic::TrafficTransformError> {
    let mut transforms = ctx.env.plugin_traffic_transforms.read().clone();
    if transforms.is_empty() {
        return Ok(());
    }
    transforms.sort_by(|a, b| a.transform_id().cmp(b.transform_id()));
    let session_id_str = ctx.session_id.to_string();
    let turn_id_str = ctx.turn_id.to_string();
    let provider = spec.split_once('/').map_or("", |(p, _)| p);

    for transform in transforms {
        let mut texts: Vec<&mut String> = Vec::new();
        for block in &mut request.system.0 {
            texts.push(&mut block.text);
        }
        let mut tool_args: Vec<&mut serde_json::Value> = Vec::new();
        for msg in &mut request.messages {
            match msg {
                ChatMessage::System(s) => texts.push(s),
                ChatMessage::User(uc) => {
                    for b in &mut uc.blocks {
                        if let zhuye_llm::ContentBlock::Text { text } = b {
                            texts.push(text);
                        }
                    }
                }
                ChatMessage::Assistant(ac) => {
                    if let Some(ref mut t) = ac.text {
                        texts.push(t);
                    }
                    if let Some(ref mut th) = ac.thinking {
                        texts.push(th);
                    }
                    for tc in &mut ac.tool_calls {
                        tool_args.push(&mut tc.arguments);
                    }
                }
                ChatMessage::Tool(tr) => {
                    for b in &mut tr.content {
                        if let zhuye_llm::ContentBlock::Text { text } = b {
                            texts.push(text);
                        }
                    }
                }
            }
        }
        let mut batch = zhuye_sanitize::traffic::OutboundTextBatch {
            session_id: &session_id_str,
            turn_id: &turn_id_str,
            model: spec,
            provider,
            texts,
            tool_args,
        };
        transform.transform_outbound(&mut batch)?;
    }
    Ok(())
}

/// 单次失败尝试进入 `handle_retry_or_cooldown` 所需的可变循环状态。
struct RetryLoopState<'a, F> {
    spec: &'a mut String,
    tried_specs: &'a mut Vec<String>,
    tried: &'a mut Vec<TriedCredential>,
    request: &'a mut ChatRequest,
    raw_messages_before_fold: &'a [ChatMessage],
    local_structured_downgrade: &'a mut u8,
    structured_tail_reminder_active: &'a mut bool,
    exclude: &'a mut Vec<Arc<dyn zhuye_llm::ModelClient>>,
    per_cred_attempts: &'a mut HashMap<usize, u32>,
    last_error_code: &'a mut Option<String>,
    last_transient_pool: &'a mut Option<String>,
    resolve_for_request: &'a F,
    preserve_tools_on_wrapup: bool,
    attempt: u32,
    llm_call_started: std::time::Instant,
}

/// 统一处理建流阶段与流消费阶段的所有失败（`RetrySame` / `CooldownAndFailover` / `QuotaExhausted` / `Failover` / `GiveUp`），
/// 并在单凭据无 fallback 的服务端 5xx/Overloaded 超时场景下保底走满 `max_attempts` 次退避重试。
#[allow(clippy::too_many_arguments)]
async fn handle_retry_or_cooldown<F>(
    ctx: &NodeContext,
    state: &mut AgentState,
    loop_state: &mut RetryLoopState<'_, F>,
    client: &Arc<dyn zhuye_llm::ModelClient>,
    cred_ptr: usize,
    provider_name: &str,
    pool_name: &str,
    label: &str,
    action: RetryAction,
    error: Option<LlmError>,
    had_visible_output: bool,
    exclude_on_init_retry_same_alt: bool,
) -> ControlFlow<()>
where
    F: Fn(&str, &mut Vec<zhuye_llm::ToolSpec>, &mut zhuye_llm::SystemBlocks),
{
    match action {
        RetryAction::GiveUp => {
            *loop_state.last_transient_pool = None;
            if matches!(error, Some(LlmError::Cancelled)) {
                // 用户取消或父回合中断不是上游模型失败，不写入 deferred_error 或 model.request.failed。
                tracing::debug!(
                    provider = provider_name,
                    credential_label = label,
                    "model call cancelled during stream"
                );
                return ControlFlow::Break(());
            }
            if let Some(e) = error {
                let outcome = outcome_code(&e).to_string();
                loop_state.tried.push(TriedCredential {
                    label: label.to_string(),
                    outcome,
                });
                if state.deferred_error.is_none() {
                    state.deferred_error = Some(ErrorEvent {
                        code: error_code(&e).into(),
                        message: e.to_string(),
                        details: Some(serde_json::json!({
                            "provider": provider_name,
                            "credential_label": label,
                            "tried": loop_state.tried.clone(),
                        })),
                    });
                }
                record_failed_model_call(
                    ctx,
                    loop_state.spec,
                    Some(provider_name),
                    loop_state.attempt,
                    &e.to_string(),
                    loop_state.tried,
                    loop_state.llm_call_started,
                );
            } else {
                record_failed_model_call(
                    ctx,
                    loop_state.spec,
                    Some(provider_name),
                    loop_state.attempt,
                    "stream error (give up)",
                    loop_state.tried,
                    loop_state.llm_call_started,
                );
            }
            ControlFlow::Break(())
        }
        RetryAction::Failover => {
            if let Some(e) = error {
                let outcome = outcome_code(&e).to_string();
                *loop_state.last_error_code = Some(outcome.clone());
                loop_state.tried.push(TriedCredential {
                    label: label.to_string(),
                    outcome: outcome.clone(),
                });
                emit_retry_stream_error(
                    ctx,
                    &e,
                    provider_name,
                    label,
                    loop_state.attempt,
                    0,
                    had_visible_output,
                    loop_state.tried,
                )
                .await;
                emit_routing_switched(ctx, label, outcome, None).await;
            } else {
                *loop_state.last_error_code = Some("failover".to_string());
            }
            loop_state.exclude.push(client.clone());
            ControlFlow::Continue(())
        }
        RetryAction::RetrySame { delay_ms } => {
            let backoff = retry_backoff_with_jitter_ms(
                delay_ms,
                loop_state.attempt,
                runtime_jitter_seed(loop_state.attempt),
            );
            let outcome = error
                .as_ref()
                .map_or_else(|| "retry_same".to_string(), |e| outcome_code(e).to_string());
            *loop_state.last_error_code = Some(outcome.clone());
            *loop_state.last_transient_pool = error.as_ref().and_then(|err| {
                (classify_error_kind(err) == zhuye_llm::CooldownErrorKind::Transient)
                    .then(|| pool_name.to_string())
            });
            if let Some(e) = error.as_ref() {
                loop_state.tried.push(TriedCredential {
                    label: label.to_string(),
                    outcome: outcome.clone(),
                });
                emit_retry_stream_error(
                    ctx,
                    e,
                    provider_name,
                    label,
                    loop_state.attempt,
                    backoff,
                    had_visible_output,
                    loop_state.tried,
                )
                .await;
            }
            let exhausted_same_cred = loop_state
                .per_cred_attempts
                .get(&cred_ptr)
                .copied()
                .is_some_and(|ca| ca >= 2);
            let same_pool_alt =
                has_same_pool_alternative(ctx, loop_state.spec, loop_state.exclude, client);
            if same_pool_alt {
                if exclude_on_init_retry_same_alt {
                    // 修复原因/依据：同池存在健康备选凭据时应立即切换尝试，避免先无意义退避睡眠拖慢故障转移。
                    if exhausted_same_cred {
                        emit_routing_switched(ctx, label, "retry_same_exhausted".into(), None)
                            .await;
                    }
                    loop_state.exclude.push(client.clone());
                    return ControlFlow::Continue(());
                }
                if exhausted_same_cred {
                    emit_routing_switched(ctx, label, "retry_same_exhausted".into(), None).await;
                    loop_state.exclude.push(client.clone());
                    return ControlFlow::Continue(());
                }
                if retry_backoff_sleep(ctx, backoff).await {
                    return ControlFlow::Break(());
                }
                return ControlFlow::Continue(());
            }
            if exhausted_same_cred {
                if retry_backoff_sleep(ctx, backoff).await {
                    return ControlFlow::Break(());
                }
                let fallback_reason = if exclude_on_init_retry_same_alt {
                    outcome
                } else {
                    "retry_same_exhausted".to_string()
                };
                if let Some(sw) = dispatch_pool_exhausted(
                    ctx,
                    loop_state.spec,
                    loop_state.attempt,
                    loop_state.tried_specs,
                    Some(fallback_reason),
                )
                .await
                {
                    if let Err(err) = apply_pool_fallback_switch(
                        ctx,
                        loop_state.spec,
                        loop_state.tried_specs,
                        loop_state.request,
                        loop_state.raw_messages_before_fold,
                        loop_state.local_structured_downgrade,
                        loop_state.structured_tail_reminder_active,
                        loop_state.exclude,
                        loop_state.resolve_for_request,
                        state.force_final_answer && !loop_state.preserve_tools_on_wrapup,
                        sw,
                    )
                    .await
                    {
                        record_failed_model_call(
                            ctx,
                            loop_state.spec,
                            None,
                            loop_state.attempt,
                            &err.code,
                            loop_state.tried,
                            loop_state.llm_call_started,
                        );
                        state.deferred_error = Some(ErrorEvent {
                            code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
                            message: format!(
                                "切换备选模型后出站流量变换拦截请求（{}）：{}",
                                err.code, err.message
                            ),
                            details: Some(serde_json::json!({
                                "transform_error_code": err.code,
                                "model": loop_state.spec,
                            })),
                        });
                        return ControlFlow::Break(());
                    }
                    *loop_state.last_error_code = None;
                    return ControlFlow::Continue(());
                }
                // 单凭据且无跨模型 fallback：重置 per-cred 计数继续原地重试，直到耗尽 max_attempts
                if let Some(ca) = loop_state.per_cred_attempts.get_mut(&cred_ptr) {
                    *ca = 0;
                }
                return ControlFlow::Continue(());
            }
            if retry_backoff_sleep(ctx, backoff).await {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
        RetryAction::CooldownAndFailover { cooldown }
        | RetryAction::QuotaExhausted { cooldown } => {
            let Some(e) = error else {
                *loop_state.last_error_code = Some("cooldown_and_failover".to_string());
                return ControlFlow::Continue(());
            };
            let outcome = outcome_code(&e).to_string();
            *loop_state.last_error_code = Some(outcome.clone());
            *loop_state.last_transient_pool = (classify_error_kind(&e)
                == zhuye_llm::CooldownErrorKind::Transient)
                .then(|| pool_name.to_string());
            let same_pool_alt =
                has_same_pool_alternative(ctx, loop_state.spec, loop_state.exclude, client);
            let is_quota = matches!(action, RetryAction::QuotaExhausted { .. });

            // 单凭据且无备用池时：对于 5xx（含 502/504 网关超时）和 529 Overloaded，先查询是否有
            // fallback 模型可接管；无 fallback 则走原地退避重试（烧满 max_attempts=10），绝不在第 1 次就冷却打死。
            if !is_quota
                && !same_pool_alt
                && let Some(base_ms) = isolated_server_retry_base_ms(&e)
            {
                if let Some(sw) = dispatch_pool_exhausted(
                    ctx,
                    loop_state.spec,
                    loop_state.attempt,
                    loop_state.tried_specs,
                    Some(outcome.clone()),
                )
                .await
                {
                    let model_id = zhuye_llm::ModelRegistry::model_name(loop_state.spec);
                    mark_cooldown_and_emit(
                        ctx,
                        CooldownMark {
                            pool_name,
                            label,
                            model_id,
                            cooldown,
                            reason: build_cooldown_reason(&e),
                            is_quota: false,
                            whole_credential: false,
                            outcome: &outcome,
                        },
                    )
                    .await;
                    loop_state.tried.push(TriedCredential {
                        label: label.to_string(),
                        outcome,
                    });
                    emit_retry_stream_error(
                        ctx,
                        &e,
                        provider_name,
                        label,
                        loop_state.attempt,
                        cooldown.as_millis() as u64,
                        had_visible_output,
                        loop_state.tried,
                    )
                    .await;
                    if let Err(err) = apply_pool_fallback_switch(
                        ctx,
                        loop_state.spec,
                        loop_state.tried_specs,
                        loop_state.request,
                        loop_state.raw_messages_before_fold,
                        loop_state.local_structured_downgrade,
                        loop_state.structured_tail_reminder_active,
                        loop_state.exclude,
                        loop_state.resolve_for_request,
                        state.force_final_answer && !loop_state.preserve_tools_on_wrapup,
                        sw,
                    )
                    .await
                    {
                        record_failed_model_call(
                            ctx,
                            loop_state.spec,
                            Some(provider_name),
                            loop_state.attempt,
                            &err.code,
                            loop_state.tried,
                            loop_state.llm_call_started,
                        );
                        state.deferred_error = Some(ErrorEvent {
                            code: "TRAFFIC_TRANSFORM_BLOCKED".into(),
                            message: format!(
                                "切换备选模型后出站流量变换拦截请求（{}）：{}",
                                err.code, err.message
                            ),
                            details: Some(serde_json::json!({
                                "transform_error_code": err.code,
                                "model": loop_state.spec,
                            })),
                        });
                        return ControlFlow::Break(());
                    }
                    *loop_state.last_error_code = None;
                    return ControlFlow::Continue(());
                }

                let backoff = retry_backoff_with_jitter_ms(
                    base_ms,
                    loop_state.attempt,
                    runtime_jitter_seed(loop_state.attempt),
                );
                loop_state.tried.push(TriedCredential {
                    label: label.to_string(),
                    outcome,
                });
                emit_retry_stream_error(
                    ctx,
                    &e,
                    provider_name,
                    label,
                    loop_state.attempt,
                    backoff,
                    had_visible_output,
                    loop_state.tried,
                )
                .await;
                if let Some(ca) = loop_state.per_cred_attempts.get_mut(&cred_ptr) {
                    *ca = 0;
                }
                if retry_backoff_sleep(ctx, backoff).await {
                    return ControlFlow::Break(());
                }
                return ControlFlow::Continue(());
            }

            let reason = if is_quota {
                CooldownReason::QuotaExhausted {
                    window_ends_secs: cooldown.as_secs(),
                }
            } else {
                build_cooldown_reason(&e)
            };
            let whole_credential = is_quota && is_wallet_exhaustion(&e);
            let model_id = zhuye_llm::ModelRegistry::model_name(loop_state.spec);
            mark_cooldown_and_emit(
                ctx,
                CooldownMark {
                    pool_name,
                    label,
                    model_id,
                    cooldown,
                    reason,
                    is_quota,
                    whole_credential,
                    outcome: &outcome,
                },
            )
            .await;
            loop_state.tried.push(TriedCredential {
                label: label.to_string(),
                outcome: outcome.clone(),
            });
            let retry_in_ms = cooldown.as_millis() as u64;
            emit_retry_stream_error(
                ctx,
                &e,
                provider_name,
                label,
                loop_state.attempt,
                retry_in_ms,
                had_visible_output,
                loop_state.tried,
            )
            .await;
            // 修复原因/依据：流中故障触发 CooldownAndFailover/QuotaExhausted 时同样必须排除当前凭据并发出切换事件。
            loop_state.exclude.push(client.clone());
            emit_routing_switched(ctx, label, outcome, Some(retry_in_ms)).await;
            ControlFlow::Continue(())
        }
    }
}

/// 判定是否为账户/钱包级耗尽（余额为 0 / 欠费等），此类耗尽应冷却整张凭据而非单一模型。
fn is_wallet_exhaustion(e: &LlmError) -> bool {
    match e {
        LlmError::Provider { status, message } => {
            zhuye_llm::classify_exhaustion(*status, message)
                == Some(zhuye_llm::ExhaustionKind::Wallet)
        }
        LlmError::InvalidRequest { message } => {
            zhuye_llm::classify_exhaustion(400, message) == Some(zhuye_llm::ExhaustionKind::Wallet)
        }
        _ => false,
    }
}

struct CooldownMark<'a> {
    pool_name: &'a str,
    label: &'a str,
    model_id: &'a str,
    cooldown: Duration,
    reason: CooldownReason,
    is_quota: bool,
    whole_credential: bool,
    outcome: &'a str,
}

async fn mark_cooldown_and_emit(ctx: &NodeContext, mark: CooldownMark<'_>) {
    let CooldownMark {
        pool_name,
        label,
        model_id,
        cooldown,
        reason,
        is_quota,
        whole_credential,
        outcome,
    } = mark;
    // 鉴权失败（401）、钱包级余额耗尽与无模型 ID 时冷却整个凭据；限流/过载/单模型故障隔离为三元组冷却。
    if matches!(reason, CooldownReason::Auth) || whole_credential || model_id.is_empty() {
        ctx.registry
            .mark_cooldown(pool_name, label, cooldown, reason);
    } else {
        ctx.registry
            .mark_model_cooldown(pool_name, label, model_id, cooldown, reason);
    }
    if is_quota {
        let _ = ctx
            .event_tx
            .send(Event::new(
                ctx.sub_id.clone(),
                EventMsg::QuotaExhausted(QuotaExhaustedEvent {
                    provider: pool_name.to_string(),
                    label: label.to_string(),
                    used_tokens: 0,
                    max_tokens: 0,
                    window_ends_secs: cooldown.as_secs(),
                }),
            ))
            .await;
    }
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::Routing(RoutingEvent {
                kind: RoutingEventKind::CooldownStarted,
                role: "main".into(),
                from_credential: Some(label.to_string()),
                to_credential: None,
                reason: outcome.to_string(),
                cooldown_until_ms: Some(cooldown.as_millis() as u64),
            }),
        ))
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn emit_retry_stream_error(
    ctx: &NodeContext,
    e: &LlmError,
    provider_name: &str,
    label: &str,
    attempt: u32,
    retry_in_ms: u64,
    had_visible_output: bool,
    tried: &[TriedCredential],
) {
    let code = error_code(e);
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::StreamError(StreamErrorEvent {
                code: code.into(),
                message: e.to_string(),
                retry_in_ms,
                provider: Some(provider_name.to_string()),
                credential_label: Some(label.to_string()),
                tried: Some(tried.to_vec()),
            }),
        ))
        .await;
    if had_visible_output {
        let _ = ctx
            .event_tx
            .send(Event::new(
                ctx.sub_id.clone(),
                EventMsg::AgentMessageReset(AgentMessageResetEvent {
                    reason_code: code.into(),
                    retry_in_ms,
                }),
            ))
            .await;
        let _ = ctx
            .event_tx
            .send(Event::new(
                ctx.sub_id.clone(),
                EventMsg::StreamRecoveryRetryStarted(StreamRecoveryEvent {
                    attempt,
                    reason_code: code.into(),
                    transient: None,
                    anchor: Some("previous_message".into()),
                    discarded_text_chars: None,
                    discarded_thinking_chars: None,
                    retry_in_ms: Some(retry_in_ms),
                }),
            ))
            .await;
    }
}

async fn emit_routing_switched(
    ctx: &NodeContext,
    label: &str,
    reason: String,
    cooldown_until_ms: Option<u64>,
) {
    let _ = ctx
        .event_tx
        .send(Event::new(
            ctx.sub_id.clone(),
            EventMsg::Routing(RoutingEvent {
                kind: RoutingEventKind::Switched,
                role: "main".into(),
                from_credential: Some(label.to_string()),
                to_credential: None,
                reason,
                cooldown_until_ms,
            }),
        ))
        .await;
}

/// 判断排除当前凭据后同 `spec` 池内是否还有其他可用凭据。
fn has_same_pool_alternative(
    ctx: &NodeContext,
    spec: &str,
    exclude: &[Arc<dyn zhuye_llm::ModelClient>],
    current: &Arc<dyn zhuye_llm::ModelClient>,
) -> bool {
    let mut probe = exclude.to_vec();
    probe.push(current.clone());
    ctx.registry.next_for(spec, &probe).is_some()
}

/// 单次失败调用的上报信息(错误码 / 模型 spec / provider / 尝试序号 / 起始时刻)。
struct FailedCall<'a> {
    code: &'static str,
    model: &'a str,
    provider: Option<&'a str>,
    attempt: u32,
    started: std::time::Instant,
}

/// v1.0 多 Provider 路由:`model_call` 全部 candidate 失败时的收尾路径。
///
/// v1.x:收尾时补一条 `model.request.failed` span —— 此前 4 个失败路径
/// 全部直接 `return None`,`record_model_call` 的调用点又全部硬编码
/// `Completed`,导致失败调用在 telemetry 里完全不可见。
///
/// v1.10:失败不再在此处直接发 `Error` —— 统一写 `state.deferred_error`,
/// 由 submission loop 收尾时发「Error + TurnAborted(AbortReason::Error)」。
/// 否则失败回合没有任何 turn 终态事件,客户端 turn 永远停在 streaming
/// (停止按钮恒显、点击后配对不到 id 而静默失效)。
async fn failed(
    tried: Vec<TriedCredential>,
    ctx: &NodeContext,
    state: &mut AgentState,
    call: &FailedCall<'_>,
) {
    state.consecutive_llm_failures = state.consecutive_llm_failures.saturating_add(1);
    let FailedCall {
        code,
        model,
        provider,
        attempt,
        started,
    } = *call;
    record_failed_model_call(ctx, model, provider, attempt, code, &tried, started);
    if state.deferred_error.is_none() {
        let elapsed_secs = started.elapsed().as_secs();
        state.deferred_error = Some(ErrorEvent {
            code: code.into(),
            message: match code {
                "MAX_ATTEMPTS" => {
                    format!("模型调用重试预算已耗尽(共尝试 {attempt} 次);请检查网络 / 端点可用性")
                }
                "RETRY_BUDGET_EXHAUSTED" => format!(
                    "模型调用重试总时长已超限(共尝试 {attempt} 次,耗时 {elapsed_secs}s);\
                     端点可能不可达或长时间无响应"
                ),
                _ => {
                    // 修复原因/依据：此前消息仅输出数量，丢弃了 tried[].outcome（如 auth/quota_exhausted），
                    // 导致嵌入宿主（如 ZhuYe-Flow）无法区分不可重试错误而空转重试，并遮蔽真实根因。
                    if tried.is_empty() {
                        "all credentials exhausted (0 tried)".to_string()
                    } else {
                        let summary = tried
                            .iter()
                            .map(|t| format!("{}={}", t.label, t.outcome))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "all credentials exhausted ({} tried: {summary})",
                            tried.len()
                        )
                    }
                }
            },
            details: Some(serde_json::json!({ "tried": tried, "attempts": attempt })),
        });
    }
}

/// v1.x:LLM 调用彻底失败时补一条 failed span(带 attempt / duration /
/// 错误摘要)。usage 全 0 —— 流未完成,本就没有权威 usage;model-io 记录
/// 的 response 带 error 摘要,便于离线分析失败原因。
fn record_failed_model_call(
    ctx: &NodeContext,
    model: &str,
    provider: Option<&str>,
    attempt: u32,
    error: &str,
    tried: &[TriedCredential],
    started: std::time::Instant,
) {
    tracing::warn!(
        session_id = %ctx.session_id,
        turn_id = %ctx.turn_id,
        model = %model,
        provider = ?provider,
        attempt,
        error = %error,
        ?tried,
        "model_call: 模型调用失败"
    );
    let Some(sink) = ctx.telemetry.as_ref() else {
        return;
    };
    if !sink.enabled() {
        return;
    }
    let bare_model = model.split_once('/').map_or(model, |(_, m)| m);
    let model_ref = zhuye_telemetry::ModelRef {
        model_id: bare_model.to_string(),
        provider_id: provider.map(|s| s.to_string()),
        role: Some("main".into()),
        source: Some("main_turn".into()),
    };
    sink.record_model_call(
        ctx.telemetry_turn_span_id.as_deref(),
        Some(&ctx.turn_id.to_string()),
        model_ref,
        serde_json::json!({ "model": model, "attempt": attempt }),
        serde_json::json!({ "error": error, "tried": tried }),
        zhuye_telemetry::UsageSnapshot::default(),
        started.elapsed().as_millis() as u64,
        attempt,
        zhuye_telemetry::SpanStatus::Failed,
        "main_turn",
    );
}

#[cfg(test)]
mod cancellation_tests {
    use super::retry_cancelled;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn 重试退避期间取消无需等完整延迟() {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = started.send(());
            retry_cancelled(&child, 30_000).await
        });
        ready.await.expect("重试任务启动");
        cancel.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("取消应及时完成")
                .expect("任务不应 panic")
        );
    }
}

/// v1.12:上下文组成计量 + `ContextComposition` 事件发射(指纹去重)。
///
/// 六类分解(对齐 context composition 形态,按烛夜组装段归并):
/// - `system_prompt`:system 块 core 文本扣除记忆与 checklist 注入段
/// - `memory`:pre_loop 检索注入的记忆文本
/// - `skills`:ephemeral `<system-reminder>` 块(技能目录 + 工具目录
///   文本 + 迭代提醒 + mode hint —— 工具目录文本与 schema 属不同层面)
/// - `tool_schemas`:内置工具(`ToolSource::Builtin`)的 JSON schema
/// - `mcp_tools`:外部工具(MCP / LSP / 插件 / 远程注册)的 JSON schema
/// - `messages`:对话消息历史
///
/// 复用 compact 的全局估算器(`estimate_text` / `estimate_messages`),
/// 各类别独立计量,**不保证求和等于 provider 上报的 input_tokens**。
/// 组成指纹(类别序 + token 值)与上次相同则不发 —— 组成在同一 turn 的
/// 多次迭代间通常不变,去重避免高频事件淹没通道。
async fn emit_context_composition_if_changed(
    ctx: &NodeContext,
    state: &mut AgentState,
    request: &ChatRequest,
    builtin_names: &std::collections::HashSet<String>,
) {
    use std::hash::{Hash, Hasher};

    // map_or_else 形式:满足 clippy 新的 map_unwrap_or 默认 lint(1.100 起)。
    let core_text = state
        .system_blocks
        .0
        .first()
        .map_or_else(String::new, |b| b.text.clone());
    let skills_text = if state.rendered_skills_text.is_empty() {
        &state.ephemeral_text
    } else {
        &state.rendered_skills_text
    };
    let memory_text = state
        .prompt_core
        .as_ref()
        .map_or_else(String::new, |c| c.memory.clone());
    let checklist_text = state
        .prompt_core
        .as_ref()
        .and_then(|c| c.checklist.clone())
        .unwrap_or_default();

    let mut builtin_json = String::new();
    let mut external_json = String::new();
    for spec in &request.tools {
        let wire = serde_json::to_string(spec).unwrap_or_default();
        let is_builtin = match spec {
            zhuye_llm::ToolSpec::Function { name, .. } => builtin_names.contains(name),
        };
        if is_builtin {
            builtin_json.push_str(&wire);
        } else {
            external_json.push_str(&wire);
        }
    }

    // system_prompt = core 总量 − 记忆 − checklist(saturating,防估计
    // 噪声把差值顶成负数)。
    let memory_tokens = zhuye_compact::tokens::estimate_text(&memory_text);
    let checklist_tokens = zhuye_compact::tokens::estimate_text(&checklist_text);
    let system_tokens = zhuye_compact::tokens::estimate_text(&core_text)
        .saturating_sub(memory_tokens)
        .saturating_sub(checklist_tokens);
    let categories = vec![
        CompositionCategory {
            id: CompositionCategoryId::SystemPrompt,
            tokens: system_tokens,
        },
        CompositionCategory {
            id: CompositionCategoryId::Memory,
            tokens: memory_tokens,
        },
        CompositionCategory {
            id: CompositionCategoryId::Skills,
            tokens: zhuye_compact::tokens::estimate_text(skills_text),
        },
        CompositionCategory {
            id: CompositionCategoryId::ToolSchemas,
            tokens: zhuye_compact::tokens::estimate_text(&builtin_json),
        },
        CompositionCategory {
            id: CompositionCategoryId::McpTools,
            tokens: zhuye_compact::tokens::estimate_text(&external_json),
        },
        CompositionCategory {
            id: CompositionCategoryId::Messages,
            tokens: zhuye_compact::tokens::estimate_messages(&request.messages),
        },
    ];

    // 指纹:类别 id + token 值序列哈希。无变化 → 省略。
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for cat in &categories {
        cat.id.hash(&mut hasher);
        cat.tokens.hash(&mut hasher);
    }
    let fingerprint = hasher.finish();
    if state.composition_fingerprint == Some(fingerprint) {
        return;
    }
    state.composition_fingerprint = Some(fingerprint);

    let ev = Event::new(
        ctx.sub_id.clone(),
        EventMsg::ContextComposition(ContextCompositionEvent { categories }),
    );
    let _ = ctx.event_tx.send(ev).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_budget_boundary() {
        // 预算内继续重试;超预算放弃(避免死端点空转几十分钟)。
        assert!(!retry_budget_exhausted(Duration::from_secs(0)));
        assert!(!retry_budget_exhausted(RETRY_TOTAL_BUDGET));
        assert!(retry_budget_exhausted(
            RETRY_TOTAL_BUDGET + Duration::from_millis(1)
        ));
        assert!(retry_budget_exhausted(Duration::from_secs(3600)));
    }

    struct StubNoopUnmasker(zhuye_sanitize::traffic::DelimitedPlaceholderBuffer);

    impl zhuye_sanitize::traffic::StreamDeltaUnmasker for StubNoopUnmasker {
        fn push_chunk(
            &mut self,
            chunk: &str,
        ) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(self.0.push_with(chunk, |_| None))
        }

        fn finish(&mut self) -> Result<String, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(self.0.finish_with(|_| None))
        }
    }

    struct BlockingOutboundTransform;

    impl zhuye_sanitize::traffic::LlmTrafficTransform for BlockingOutboundTransform {
        fn transform_id(&self) -> &str {
            "blocking-test"
        }

        fn transform_outbound(
            &self,
            _batch: &mut zhuye_sanitize::traffic::OutboundTextBatch<'_>,
        ) -> Result<(), zhuye_sanitize::traffic::TrafficTransformError> {
            Err(zhuye_sanitize::traffic::TrafficTransformError::new(
                "privacy_masking_blocked",
                "触发预设 fail-closed 拦截",
            ))
        }

        fn new_stream_unmasker(
            &self,
            _session_id: &str,
        ) -> Box<dyn zhuye_sanitize::traffic::StreamDeltaUnmasker> {
            Box::new(StubNoopUnmasker(
                zhuye_sanitize::traffic::DelimitedPlaceholderBuffer::new("{{", "}}", 64),
            ))
        }

        fn unmask_tool_args(
            &self,
            _session_id: &str,
            _tool_name: &str,
            args: &serde_json::Value,
        ) -> Result<serde_json::Value, zhuye_sanitize::traffic::TrafficTransformError> {
            Ok(args.clone())
        }
    }

    #[tokio::test]
    async fn outbound_traffic_transform_fails_closed_before_model_call() {
        let mut ctx = NodeContext::for_test("/tmp", "stub/model");
        *ctx.env.plugin_traffic_transforms.write() =
            vec![std::sync::Arc::new(BlockingOutboundTransform)];
        ctx.messages.push(ChatMessage::User(zhuye_llm::UserContent {
            blocks: vec![zhuye_llm::ContentBlock::Text {
                text: "请发送密钥 sk-secret".into(),
            }],
        }));
        let mut state = AgentState::default();
        let next = model_call(&mut state, &ctx).await;
        assert_eq!(next, None, "出站变换失败必须立即拦截，不得继续执行模型调用");
        let err = state.deferred_error.expect("必须写入 fail-closed 错误");
        assert_eq!(err.code, "TRAFFIC_TRANSFORM_BLOCKED");
    }

    #[test]
    fn structured_output_downgrade_ladder_and_tail_reminder_preserve_prefix() {
        use zhuye_llm::{ResponseFormat, SystemBlock, SystemBlocks, UserContent};

        let schema_rf = ResponseFormat::JsonSchema {
            name: "cfg".into(),
            schema: serde_json::json!({
                "type": "object",
                "required": ["port"],
                "properties": {
                    "port": {"type": "integer", "minimum": 1},
                    "note": {"type": "string"}
                }
            }),
            strict: true,
        };

        assert_eq!(next_response_format_downgrade(Some(&schema_rf), 0), Some(1));
        let l1 = apply_response_format_downgrade(Some(&schema_rf), 1).expect("l1");
        assert!(matches!(
            l1,
            ResponseFormat::JsonSchema { strict: false, .. }
        ));
        assert_eq!(next_response_format_downgrade(Some(&l1), 1), Some(2));
        let l2 = apply_response_format_downgrade(Some(&schema_rf), 2).expect("l2");
        assert_eq!(l2, ResponseFormat::JsonObject);
        assert_eq!(next_response_format_downgrade(Some(&l2), 2), Some(3));
        assert_eq!(apply_response_format_downgrade(Some(&schema_rf), 3), None);
        assert_eq!(next_response_format_downgrade(None, 3), None);

        let frozen_system = SystemBlocks(vec![SystemBlock {
            text: "FROZEN_SYSTEM_PREFIX".into(),
            cache_control: None,
            ephemeral: false,
        }]);
        let mut req = ChatRequest {
            system: frozen_system.clone(),
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![zhuye_llm::ContentBlock::text("请输出配置")],
            })],
            ..Default::default()
        };

        let assert_system_unchanged = |sys: &SystemBlocks| {
            assert_eq!(sys.0.len(), 1);
            assert_eq!(sys.0[0].text, "FROZEN_SYSTEM_PREFIX");
        };

        // 档位 0 + json_mode=true：strict 折叠出 minimum 与可选字段说明，写入尾部提醒但不改 system。
        let had_tail = prepare_structured_request(&mut req, Some(&schema_rf), 0, true, false);
        assert!(had_tail);
        assert_system_unchanged(&req.system);
        assert_eq!(req.messages.len(), 2);
        let tail_0 = format!("{:?}", req.messages[1]);
        assert!(
            tail_0.contains("minimum") && tail_0.contains("null"),
            "{tail_0}"
        );

        // 降级到档位 2（JsonObject）并原位替换提醒：消息数不增长，且注入完整 schema。
        let had_tail = prepare_structured_request(&mut req, Some(&schema_rf), 2, true, had_tail);
        assert!(had_tail);
        assert_eq!(req.response_format, Some(ResponseFormat::JsonObject));
        assert_eq!(req.messages.len(), 2);
        let tail_2 = format!("{:?}", req.messages[1]);
        assert!(tail_2.contains("Required JSON Schema"), "{tail_2}");

        // 不支持 json_mode 时清空 wire response_format 并注入完整 schema。
        let had_tail = prepare_structured_request(&mut req, Some(&schema_rf), 0, false, had_tail);
        assert!(had_tail);
        assert_eq!(req.response_format, None);
        assert_system_unchanged(&req.system);
        assert_eq!(req.messages.len(), 2);
        let tail_no_json = format!("{:?}", req.messages[1]);
        assert!(
            tail_no_json.contains("Required JSON Schema"),
            "{tail_no_json}"
        );

        // JsonObject 若上下文无 json 关键字则注入提醒，已有则不注入。
        let mut req_obj = ChatRequest {
            system: frozen_system,
            messages: vec![ChatMessage::User(UserContent {
                blocks: vec![zhuye_llm::ContentBlock::text("你好")],
            })],
            ..Default::default()
        };
        assert!(prepare_structured_request(
            &mut req_obj,
            Some(&ResponseFormat::JsonObject),
            0,
            true,
            false
        ));
        assert_system_unchanged(&req_obj.system);
        req_obj.messages.truncate(1);
        req_obj.messages[0] = ChatMessage::User(UserContent {
            blocks: vec![zhuye_llm::ContentBlock::text("请返回 JSON")],
        });
        assert!(!prepare_structured_request(
            &mut req_obj,
            Some(&ResponseFormat::JsonObject),
            0,
            true,
            false
        ));
    }

    #[tokio::test]
    async fn handle_retry_or_cooldown_ignores_cancelled_without_deferred_error() {
        let ctx = NodeContext::for_test(".", "stub/m1");
        let mut state = AgentState::default();
        let mut spec = "stub/m1".to_string();
        let mut tried_specs = Vec::new();
        let mut tried = Vec::new();
        let mut request = ChatRequest::default();
        let mut local_downgrade = 0u8;
        let mut tail_active = false;
        let mut exclude = Vec::new();
        let mut per_cred_attempts = HashMap::new();
        let mut last_error_code = None;
        let mut last_transient_pool = None;
        let resolve =
            |_s: &str, _t: &mut Vec<zhuye_llm::ToolSpec>, _sys: &mut zhuye_llm::SystemBlocks| {};
        let client: Arc<dyn zhuye_llm::ModelClient> = Arc::new(DummyClient);
        let mut loop_state = RetryLoopState {
            spec: &mut spec,
            tried_specs: &mut tried_specs,
            tried: &mut tried,
            request: &mut request,
            raw_messages_before_fold: &[],
            local_structured_downgrade: &mut local_downgrade,
            structured_tail_reminder_active: &mut tail_active,
            exclude: &mut exclude,
            per_cred_attempts: &mut per_cred_attempts,
            last_error_code: &mut last_error_code,
            last_transient_pool: &mut last_transient_pool,
            resolve_for_request: &resolve,
            preserve_tools_on_wrapup: false,
            attempt: 1,
            llm_call_started: std::time::Instant::now(),
        };
        let flow = handle_retry_or_cooldown(
            &ctx,
            &mut state,
            &mut loop_state,
            &client,
            0,
            "openai",
            "openai",
            "default",
            RetryAction::GiveUp,
            Some(LlmError::Cancelled),
            false,
            false,
        )
        .await;
        assert!(matches!(flow, ControlFlow::Break(())));
        assert!(
            state.deferred_error.is_none(),
            "LlmError::Cancelled 不得写入 deferred_error"
        );
        assert!(tried.is_empty(), "LlmError::Cancelled 不得记为凭据失败");
    }

    #[tokio::test]
    async fn context_overflow_2013_compacts_and_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zhuye_llm::{
            AssistantContent, ChatEvent, ContentBlock, CredentialPool, PoolEntry, ToolCallRequest,
            ToolResult, UserContent,
        };

        struct OverflowThenOkClient {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl zhuye_llm::ModelClient for OverflowThenOkClient {
            fn name(&self) -> &str {
                "stub"
            }
            fn capabilities(&self) -> zhuye_llm::Capabilities {
                zhuye_llm::Capabilities::default()
            }
            async fn stream(
                &self,
                _req: ChatRequest,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> Result<
                std::pin::Pin<Box<dyn futures::Stream<Item = Result<ChatEvent, LlmError>> + Send>>,
                LlmError,
            > {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(LlmError::InvalidRequest {
                        message: "invalid_request_error: invalid params, 400 (2013)".into(),
                    })
                } else {
                    let events = vec![
                        Ok(ChatEvent::MessageStart {
                            id: "resp-2".into(),
                            model: "m1".into(),
                        }),
                        Ok(ChatEvent::ContentDelta("recovered".into())),
                        Ok(ChatEvent::MessageStop),
                    ];
                    Ok(Box::pin(futures::stream::iter(events)))
                }
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut ctx = NodeContext::for_test("/tmp", "stub/m1");
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        ctx.event_tx = event_tx;
        ctx.m4 = Some(crate::config::default_m4_deps("test"));
        ctx.registry.register_pool(
            "stub",
            CredentialPool {
                entries: vec![PoolEntry {
                    client: Arc::new(OverflowThenOkClient {
                        calls: Arc::clone(&calls),
                    }),
                    label: "primary".into(),
                    weight: 1,
                }],
            },
        );

        let mut msgs = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("分析以下大量工具输出")],
        })];
        // 构造超过 MINIMAX_2013_OVERFLOW_MIN_TOKENS(64k) 的可压缩历史，触发强制压缩。
        let huge = "x".repeat(40_000);
        for i in 0..10 {
            let call_id = format!("c-{i}");
            msgs.push(ChatMessage::Assistant(AssistantContent {
                text: None,
                tool_calls: vec![ToolCallRequest {
                    id: call_id.clone(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": format!("f{i}.txt") }),
                }],
                thinking: None,
                thinking_signature: None,
                redacted_thinking: None,
            }));
            msgs.push(ChatMessage::Tool(ToolResult {
                call_id,
                content: vec![ContentBlock::text(huge.clone())],
                is_error: false,
            }));
        }
        ctx.messages = msgs;
        let mut state = AgentState::default();

        let next = model_call(&mut state, &ctx).await;
        assert!(
            next.is_some(),
            "紧急压缩重试后应正常继续图流程: {:?}",
            state.deferred_error
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "应在 2013 强制压缩后重试恰好一次"
        );
        assert!(state.compact_triggered, "必须标记已触发压缩");
        assert!(state.deferred_error.is_none());

        let mut saw_compacted = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev.msg, EventMsg::ContextCompacted(_)) {
                saw_compacted = true;
            }
        }
        assert!(saw_compacted, "必须发射 ContextCompacted 事件");
    }

    struct DummyClient;
    #[async_trait::async_trait]
    impl zhuye_llm::ModelClient for DummyClient {
        fn name(&self) -> &str {
            "stub"
        }
        fn capabilities(&self) -> zhuye_llm::Capabilities {
            zhuye_llm::Capabilities::default()
        }
        async fn stream(
            &self,
            _req: ChatRequest,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> Result<
            std::pin::Pin<
                Box<dyn futures::Stream<Item = Result<zhuye_llm::ChatEvent, LlmError>> + Send>,
            >,
            LlmError,
        > {
            Err(LlmError::Cancelled)
        }
    }
}
