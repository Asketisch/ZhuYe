//! `model_call` 节点 —— 调用 LLM 并流式接收其响应。
//!
//! 拆分子模块:
//! - [`stream`] — tokio::select! 流式消费循环
//!
//! 重试决策逻辑(需要 mutable `exclude`)保留在 mod.rs 的 loop 内。

mod stream;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;
use zhuye_hooks::{HookContext, HookEvent};
use zhuye_llm::{AssistantContent, ChatMessage, ChatRequest, CooldownReason, LlmError, Role};
use zhuye_protocol::{
    CompositionCategory, CompositionCategoryId, ContentBlock, ContextCompositionEvent, ErrorEvent,
    Event, EventMsg, QuotaExhaustedEvent, RolloutRecord, RoutingEvent, RoutingEventKind,
    StreamErrorEvent, TokenCountEvent, TokenUsage, TriedCredential,
};

use super::nudge::MAX_AUTO_CONTINUATIONS;
use super::retry::{RetryAction, classify_action, error_code, outcome_code, retry_backoff_ms};
use crate::graph::GraphNode;
use crate::graph::nodes::persist_assistant_step;
use crate::graph::state::AgentState;
use crate::submission_loop::NodeContext;
use zhuye_recovery::recovery_meta_to_messages;

use crate::graph::nodes::model_call::stream::process_stream_events;

/// 单次 `model_call` 跨全部重试的总时长预算(5 分钟)。
///
/// 与 `RoutingPolicy::max_attempts`(次数上限)互补:次数限不住
/// 「每次都要等满超时」的死端点(建连 / 读空闲超时 × 10 次可达
/// 几十分钟)。超过本预算立即放弃并报 `RETRY_BUDGET_EXHAUSTED`,
/// 保证用户能在可接受的时间内拿到明确失败。
const RETRY_TOTAL_BUDGET: Duration = Duration::from_secs(300);

/// 是否已超出重试总时长预算(抽成纯函数便于单测)。
fn retry_budget_exhausted(elapsed: Duration) -> bool {
    elapsed > RETRY_TOTAL_BUDGET
}

/// `model_call` —— 调用 LLM 并流式返回响应。
pub async fn model_call(state: &mut AgentState, ctx: &NodeContext) -> Option<GraphNode> {
    state.iteration = state.iteration.saturating_add(1);
    // v1.x:会话级模型步号 +1 —— rapid-refill 熔断器等跨 turn 机制的
    // 单调时间轴(见 AgentConfig::compact_refill)。
    ctx.cfg
        .model_step_counter
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if state.iteration > ctx.max_iterations {
        if state.force_final_answer {
            state.completed_normally = true;
            state.hit_max_iterations = true;
            return None;
        }
        state.force_final_answer = true;
        state.hit_max_iterations = true;
        state.iteration = ctx.max_iterations;
        // v1.x:提醒文案按模式选择 —— Plan 模式的收口动作是 ExitPlanMode
        // (且本轮保留该工具可执行,见下方 force_final_answer 分支);其余
        // 模式维持「无工具 + FINAL ANSWER 模板」。Plan 模式仍发全量工具
        // (plan 文件可能还没写,模型需要 PlanWrite)。
        let plan_mode = *ctx.cfg.permission_mode.read() == zhuye_protocol::PermissionMode::Plan;
        let reminder = if plan_mode {
            "<system-reminder>\nYou have reached the maximum number of tool-use steps \
             for this task. Finish the planning flow NOW: if the plan file has been \
             written with PlanWrite, call ExitPlanMode immediately to submit it for \
             approval; otherwise write a concise plan with PlanWrite first and then \
             call ExitPlanMode. Do NOT answer with a text summary.\n</system-reminder>"
                .to_string()
        } else {
            format!(
                "<system-reminder>\nYou have reached the maximum number of \
                   tool-use steps for this task. You can no longer use any tools. Based \
                   ONLY on the information you have already gathered, give your final \
                   answer right now using the template: {}. Do not say you cannot answer \
                   — provide your best answer.\n</system-reminder>",
                zhuye_prompt::FINAL_ANSWER_TEMPLATE
            )
        };
        state
            .messages
            .messages
            .push(ChatMessage::User(zhuye_llm::UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text { text: reminder }],
            }));
        tracing::info!(
            iteration = state.iteration,
            max_iterations = ctx.max_iterations,
            plan_mode,
            "max_iterations reached; forcing final flow"
        );
    }

    let model = ctx.model.read().clone();
    let initial_spec = ctx.policy.resolve(Role::Main).primary.clone();
    let mut spec = if initial_spec.is_empty() {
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
    let last_user_text = extract_last_user_text(&messages);
    if !state.ephemeral_text.trim().is_empty() {
        messages.push(ChatMessage::User(zhuye_llm::UserContent {
            blocks: vec![zhuye_llm::ContentBlock::Text {
                text: format!(
                    "<system-reminder>\n{}\n</system-reminder>",
                    state.ephemeral_text
                ),
            }],
        }));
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
                    *ctx.cfg.permission_mode.read(),
                    zhuye_protocol::PermissionMode::Plan | zhuye_protocol::PermissionMode::Prompt
                )
        });
    let needs_tools = !state.force_final_answer
        && if effective_tools_ready {
            !state.effective_tools.is_empty()
        } else {
            !ctx.tools_queue.registry().list().is_empty()
        };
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
            recent_failures: 0,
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
            ctx.cfg.bump_cache_generation();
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
            current_effort = new_effort;
        }
    }
    for msg in before_decision.injected {
        if !msg.content.trim().is_empty() {
            messages.push(ChatMessage::User(zhuye_llm::UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text {
                    text: format!("<system-reminder>\n{}\n</system-reminder>", msg.content),
                }],
            }));
        }
    }

    // 记录本次 model_call 已尝试过的全部 model_spec,防止 OnModelPoolExhausted 插件切换成环。
    let mut tried_specs: Vec<String> = vec![spec.clone()];
    let mut last_error_code: Option<String> = None;
    let plan_mode = *ctx.cfg.permission_mode.read() == zhuye_protocol::PermissionMode::Plan;
    let mut tools: Vec<zhuye_llm::ToolSpec> = if state.force_final_answer {
        // v1.x 修复:Plan 模式下保留 ExitPlanMode。最后一轮清空全部工具会
        // 把唯一的计划提交出口也清掉 —— 调研耗尽迭代预算的 plan 永远无法
        // 经 PlanReady 提交,只能纯文本收尾(违背 plan 收尾指引)。
        //
        // v1.x 再修复:plan 文件可能还没写(只有 ExitPlanMode 时模型无法
        // 满足「先写后交」前置),因此 Plan 模式强制收尾轮发**全量工具**,
        // 且下方把 force_final_answer 的工具调用路由进 ToolExec —— 此前
        // 直接 `CheckStop`,ExitPlanMode 调用只进历史永不执行,
        // 「保留 ExitPlanMode」是死功能。
        if plan_mode {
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
    if state.force_final_answer
        && plan_mode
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
    if ctx.cfg.tool_defer_enabled {
        let deferred: std::collections::HashSet<String> = ctx
            .tools_queue
            .registry()
            .deferred_tool_names()
            .into_iter()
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
    let prompt_library = ctx.cfg.prompt_library.read().clone();
    let selection = ctx.cfg.current_prompt_selection();
    let resolve_for_request =
        |spec: &str, tools: &mut Vec<zhuye_llm::ToolSpec>, system: &mut zhuye_llm::SystemBlocks| {
            let resolved = prompt_library.resolve_selection(spec, &selection);
            *tools = base_tools.clone();
            for tool in tools.iter_mut() {
                let zhuye_llm::ToolSpec::Function { name, .. } = &*tool;
                if builtin_names.contains(name) {
                    zhuye_prompt::apply_model_overrides(std::slice::from_mut(tool), &resolved.set);
                }
            }
            *system = base_system.clone();
            if let Some(context) = prompt_core.as_ref()
                && let Some(block) = system.0.first_mut()
            {
                block.text = super::pre_loop::compose_prompt_core(context, &resolved.set);
            }
        };
    let mut system = base_system.clone();
    resolve_for_request(&spec, &mut tools, &mut system);

    // v1.x:Prompt Snapshot(借鉴同类 agent 的 prompt-snapshot 做法)—— resume /
    // 升级后按快照字节发送 system,已发送前缀不因重新渲染而全量失效。
    // 校验:model 一致 + 代际一致(压缩 / 工具集 / prompt 切换即失效,
    // 下一成功调用按新前缀重捕获)。冻结语义的诚实标注见
    // AgentConfig::prompt_snapshot 文档。
    let snapshot_generation = ctx.cfg.current_cache_generation();
    let snapshot_active = {
        let snap = ctx.cfg.prompt_snapshot.read();
        snap.as_ref().is_some_and(|s| {
            s.model == spec
                && s.generation == snapshot_generation
                // v1.x 修复:会话期可变注入段(memory / persona)内容变化
                // 时快照判失效 —— 否则写后检索出的记忆 / CLI accept 后的
                // 偏好被首次调用的冻结字节顶掉,永远到不了模型。
                && s.mutable_memory == cur_memory
                && s.mutable_persona == cur_persona
        })
    };
    if snapshot_active {
        let blocks_json = ctx
            .cfg
            .prompt_snapshot
            .read()
            .as_ref()
            .map(|s| s.system_json.clone());
        if let Some(blocks_json) = blocks_json
            && let Ok(mut blocks) = serde_json::from_value::<zhuye_llm::SystemBlocks>(blocks_json)
        {
            // todos 拼回:清单随 TodoWrite 每 turn 变化,快照应用时把当前
            // 清单替换回「## Current Todo List」段(清单**变化才**破缓存
            // —— 与无快照行为一致;不变则字节稳定)。清单在 compose 中
            // 恒为 core 块末段,从标记替换到块尾。
            if let Some(first) = blocks.0.first_mut()
                && let Some(checklist) = state
                    .prompt_core
                    .as_ref()
                    .and_then(|c| c.checklist.clone())
                    .filter(|t| !t.trim().is_empty())
            {
                let section = format!(
                    "\n\n## Current Todo List\n{checklist}\nThis is your own \
                     working checklist — keep it up to date with the `TodoWrite` \
                     tool, and work through the remaining items.\n"
                );
                let text = &mut first.text;
                match text.find("\n\n## Current Todo List\n") {
                    Some(pos) => text.replace_range(pos.., &section),
                    None => text.push_str(&section),
                }
            }
            system = blocks;
            // v1.x 修复:ephemeral 块包含工具列表与 skills `(active)` 标记等，
            // 回放时用本轮新渲染的 ephemeral 覆盖快照里的旧 ephemeral（若工具集或
            // 激活技能未变化，其字节与上一轮一致，不破坏前缀缓存；Iteration
            // 只在 ephemeral 保留静态上限）。
            let current_ephemeral: Vec<zhuye_llm::SystemBlock> = base_system
                .0
                .iter()
                .filter(|b| b.ephemeral)
                .cloned()
                .collect();
            if !current_ephemeral.is_empty() {
                system.0.retain(|b| !b.ephemeral);
                system.0.extend(current_ephemeral);
            }
        }
    }
    let mut request = ChatRequest {
        model: spec
            .split_once('/')
            .map_or(spec.as_str(), |(_, m)| m)
            .to_string(),
        messages,
        tools,
        system,
        thinking: Some(zhuye_llm::ThinkingConfig::OpenAIReasoning {
            effort: current_effort.into(),
        }),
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
    request.fold_system_messages();

    // M4:注入 cache_control 断点
    if let Some(m4) = ctx.m4.as_ref() {
        let caps = ctx
            .registry
            .resolve(&spec)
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

    // v1.x:TTFT 拆解 —— prepare 段(spec 解析 → 消息/工具组装 → 缓存
    // 注入)耗时;first_byte 由流循环回填。二者随 telemetry 落库。
    let prepare_started = std::time::Instant::now();
    // v1.0 多 Provider 路由:池轮询 retry loop。
    let mut exclude: Vec<Arc<dyn zhuye_llm::ModelClient>> = Vec::new();
    let mut tried: Vec<TriedCredential> = Vec::new();
    let mut per_cred_attempts: HashMap<usize, u32> = HashMap::new();
    let mut attempt: u32 = 0;
    let max_attempts = ctx.policy.max_attempts;
    let default_cooldown_rate_limited = ctx.policy.default_cooldown_rate_limited;
    let llm_call_started = std::time::Instant::now();
    // v1.x:TTFT 出参(每次尝试覆盖;resp_record 取成功尝试的值)。
    let mut first_byte_ms: Option<u64> = None;

    let (
        text_buf,
        tool_calls,
        usage,
        success_provider,
        success_label,
        truncated,
        thinking_buf,
        success_client,
    ) = loop {
        // v1.10:重试总时长预算 —— `max_attempts` 限制次数,本预算限制
        // 时间。死端点(建连超时 / 读空闲超时)下 10 次重试可空转几十
        // 分钟,用户会误以为程序卡死;超预算即以
        // `RETRY_BUDGET_EXHAUSTED` 收场。仅约束「重试」路径:单次合法
        // 长流成功后直接 break,不受此预算影响。
        if attempt > 0 && retry_budget_exhausted(llm_call_started.elapsed()) {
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
                    apply_pool_fallback_switch(
                        ctx,
                        &mut spec,
                        &mut tried_specs,
                        &mut request,
                        &mut exclude,
                        &resolve_for_request,
                        sw,
                    )
                    .await;
                    last_error_code = None;
                    continue;
                }
                // 无可用 client 且无插件切换 —— provider 未知(这正是耗尽的表现),
                // span 的 provider 字段留空。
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
                ctx.registry.clear_cooldown(&pool_name, &label);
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
                let action = classify_action(&e, default_cooldown_rate_limited);
                let outcome = outcome_code(&e).to_string();
                last_error_code = Some(outcome.clone());
                // v1.10:单凭证且无 fallback 模型时,RetrySame 不把当前
                // 凭证排除出候选 —— 排除等于直接 ALL_CREDENTIALS_EXHAUSTED,
                // 「默认自动重试 10 次」在单凭证配置下永远不可达。
                let mut keep_client_for_retry = false;
                match action {
                    RetryAction::CooldownAndFailover { cooldown } => {
                        let reason = match &e {
                            LlmError::RateLimited { .. } => {
                                CooldownReason::RateLimited { retry_after_ms: 0 }
                            }
                            LlmError::Overloaded { .. } => CooldownReason::Overloaded,
                            LlmError::Provider { status, .. } => {
                                CooldownReason::Provider5xx { status: *status }
                            }
                            LlmError::Auth => CooldownReason::Auth,
                            _ => CooldownReason::Auth,
                        };
                        ctx.registry
                            .mark_cooldown(&pool_name, &label, cooldown, reason);
                        let cooldown_until_ms = Some(cooldown.as_millis() as u64);
                        let _ = ctx
                            .event_tx
                            .send(Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::Routing(RoutingEvent {
                                    kind: RoutingEventKind::CooldownStarted,
                                    role: "main".into(),
                                    from_credential: Some(label.clone()),
                                    to_credential: None,
                                    reason: outcome.clone(),
                                    cooldown_until_ms,
                                }),
                            ))
                            .await;
                    }
                    RetryAction::QuotaExhausted { cooldown } => {
                        // v1.12 智能切换:错误体分类出的额度耗尽。与
                        // quota_tracker 判定的窗口耗尽(成功调用后检查,
                        // 下方 AfterModelCall 钩子处)共用同一套事件契约 ——
                        // 凭据按 QuotaExhausted 长冷却 + 广播 QuotaExhausted
                        // 事件,宿主余额 UI / 智能切换依赖此信号。
                        // used/max 未知(错误体不带统计),填 0。
                        let window_ends_secs = cooldown.as_secs();
                        ctx.registry.mark_cooldown(
                            &pool_name,
                            &label,
                            cooldown,
                            CooldownReason::QuotaExhausted { window_ends_secs },
                        );
                        let _ = ctx
                            .event_tx
                            .send(Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::QuotaExhausted(zhuye_protocol::QuotaExhaustedEvent {
                                    provider: pool_name.clone(),
                                    label: label.clone(),
                                    used_tokens: 0,
                                    max_tokens: 0,
                                    window_ends_secs,
                                }),
                            ))
                            .await;
                        let cooldown_until_ms = Some(cooldown.as_millis() as u64);
                        let _ = ctx
                            .event_tx
                            .send(Event::new(
                                ctx.sub_id.clone(),
                                EventMsg::Routing(RoutingEvent {
                                    kind: RoutingEventKind::CooldownStarted,
                                    role: "main".into(),
                                    from_credential: Some(label.clone()),
                                    to_credential: None,
                                    reason: outcome.clone(),
                                    cooldown_until_ms,
                                }),
                            ))
                            .await;
                    }
                    RetryAction::RetrySame { delay_ms } => {
                        let backoff = retry_backoff_ms(delay_ms, attempt);
                        let exhausted_same_cred = per_cred_attempts
                            .get(&cred_ptr)
                            .copied()
                            .is_some_and(|ca| ca >= 2);
                        let same_pool_alt =
                            has_same_pool_alternative(ctx, &spec, &exclude, &client);
                        if same_pool_alt {
                            if retry_cancelled(&ctx.cancel, backoff).await {
                                return None;
                            }
                            if exhausted_same_cred {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::new(
                                        ctx.sub_id.clone(),
                                        EventMsg::Routing(RoutingEvent {
                                            kind: RoutingEventKind::Switched,
                                            role: "main".into(),
                                            from_credential: Some(label.clone()),
                                            to_credential: None,
                                            reason: "retry_same_exhausted".into(),
                                            cooldown_until_ms: None,
                                        }),
                                    ))
                                    .await;
                            }
                        } else if exhausted_same_cred {
                            if retry_cancelled(&ctx.cancel, backoff).await {
                                return None;
                            }
                            if let Some(sw) = dispatch_pool_exhausted(
                                ctx,
                                &spec,
                                attempt,
                                &tried_specs,
                                Some(outcome.clone()),
                            )
                            .await
                            {
                                tried.push(TriedCredential {
                                    label: label.clone(),
                                    outcome: outcome.clone(),
                                });
                                apply_pool_fallback_switch(
                                    ctx,
                                    &mut spec,
                                    &mut tried_specs,
                                    &mut request,
                                    &mut exclude,
                                    &resolve_for_request,
                                    sw,
                                )
                                .await;
                                last_error_code = None;
                                continue;
                            }
                            // 单凭证且无可用跨模型 fallback:重置计数继续同凭证退避重试,
                            // 直到烧满 max_attempts。
                            if let Some(ca) = per_cred_attempts.get_mut(&cred_ptr) {
                                *ca = 0;
                            }
                            keep_client_for_retry = true;
                        } else {
                            // 单凭证首次瞬时失败:保留当前凭据与计数等待下次确认,避免
                            // 一次瞬时抖动即丢弃或跨模型破缓存。
                            keep_client_for_retry = true;
                            if retry_cancelled(&ctx.cancel, backoff).await {
                                return None;
                            }
                        }
                    }
                    RetryAction::GiveUp => {
                        tried.push(TriedCredential {
                            label: label.clone(),
                            outcome: outcome.clone(),
                        });
                        // v1.10:不在此处直接发 Error —— 写 deferred_error 让
                        // submission loop 统一发「Error + TurnAborted」,保证
                        // 失败回合必有 turn 终态(否则客户端 turn 卡在 streaming)。
                        if state.deferred_error.is_none() {
                            state.deferred_error = Some(ErrorEvent {
                                code: error_code(&e).into(),
                                message: e.to_string(),
                                details: Some(serde_json::json!({
                                    "provider": provider_name,
                                    "credential_label": label,
                                    "tried": tried.clone(),
                                })),
                            });
                        }
                        // v1.x:补一条 failed span(此前失败调用在 telemetry
                        // 里完全不可见)。
                        record_failed_model_call(
                            ctx,
                            &spec,
                            Some(&provider_name),
                            attempt,
                            &e.to_string(),
                            llm_call_started,
                        );
                        return None;
                    }
                    RetryAction::Failover => {}
                }
                tried.push(TriedCredential {
                    label: label.clone(),
                    outcome: outcome.clone(),
                });
                let _ = ctx
                    .event_tx
                    .send(Event::new(
                        ctx.sub_id.clone(),
                        EventMsg::StreamError(StreamErrorEvent {
                            code: error_code(&e).into(),
                            message: e.to_string(),
                            retry_in_ms: match action {
                                RetryAction::CooldownAndFailover { cooldown }
                                | RetryAction::QuotaExhausted { cooldown } => {
                                    cooldown.as_millis() as u64
                                }
                                // 与实际 sleep 同公式(指数退避),UI 展示
                                // 的等待时长与真实等待一致。
                                RetryAction::RetrySame { delay_ms } => {
                                    retry_backoff_ms(delay_ms, attempt)
                                }
                                _ => 0,
                            },
                            provider: Some(provider_name.clone()),
                            credential_label: Some(label.clone()),
                            tried: Some(tried.clone()),
                        }),
                    ))
                    .await;
                // v1.10:单凭证 RetrySame 保留当前凭证不排除(见上方
                // keep_client_for_retry);其余路径照旧排除。
                if !keep_client_for_retry {
                    exclude.push(client.clone());
                }
                if !matches!(action, RetryAction::RetrySame { .. }) {
                    let _ = ctx
                        .event_tx
                        .send(Event::new(
                            ctx.sub_id.clone(),
                            EventMsg::Routing(RoutingEvent {
                                kind: RoutingEventKind::Switched,
                                role: "main".into(),
                                from_credential: Some(label.clone()),
                                to_credential: None,
                                reason: outcome,
                                cooldown_until_ms: match action {
                                    RetryAction::CooldownAndFailover { cooldown }
                                    | RetryAction::QuotaExhausted { cooldown } => {
                                        Some(cooldown.as_millis() as u64)
                                    }
                                    _ => None,
                                },
                            }),
                        ))
                        .await;
                }
                continue;
            }
        };

        match process_stream_events(
            &mut *s,
            &mut tried,
            &stream::AttemptCtx {
                provider_name: &provider_name,
                pool_name: &pool_name,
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
            Ok((tb, tc, usg, prov, lbl, trunc, think)) => {
                break (tb, tc, usg, prov, lbl, trunc, think, client.clone());
            }
            Err(action) => {
                last_error_code = Some(match &action {
                    RetryAction::RetrySame { .. } => "retry_same".to_string(),
                    RetryAction::Failover => "failover".to_string(),
                    RetryAction::CooldownAndFailover { .. } => "cooldown_and_failover".to_string(),
                    RetryAction::QuotaExhausted { .. } => "quota_exhausted".to_string(),
                    RetryAction::GiveUp => "give_up".to_string(),
                });
                match action {
                    RetryAction::RetrySame { delay_ms } => {
                        let backoff = retry_backoff_ms(delay_ms, attempt);
                        let exhausted_same_cred = per_cred_attempts
                            .get(&cred_ptr)
                            .copied()
                            .is_some_and(|ca| ca >= 2);
                        let same_pool_alt =
                            has_same_pool_alternative(ctx, &spec, &exclude, &client);
                        if exhausted_same_cred {
                            if same_pool_alt {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::new(
                                        ctx.sub_id.clone(),
                                        EventMsg::Routing(RoutingEvent {
                                            kind: RoutingEventKind::Switched,
                                            role: "main".into(),
                                            from_credential: Some(label.clone()),
                                            to_credential: None,
                                            reason: "retry_same_exhausted".into(),
                                            cooldown_until_ms: None,
                                        }),
                                    ))
                                    .await;
                                exclude.push(client.clone());
                                continue;
                            }
                            if let Some(sw) = dispatch_pool_exhausted(
                                ctx,
                                &spec,
                                attempt,
                                &tried_specs,
                                Some("retry_same_exhausted".into()),
                            )
                            .await
                            {
                                apply_pool_fallback_switch(
                                    ctx,
                                    &mut spec,
                                    &mut tried_specs,
                                    &mut request,
                                    &mut exclude,
                                    &resolve_for_request,
                                    sw,
                                )
                                .await;
                                last_error_code = None;
                                continue;
                            }
                            if let Some(ca) = per_cred_attempts.get_mut(&cred_ptr) {
                                *ca = 0;
                            }
                        }
                        if retry_cancelled(&ctx.cancel, backoff).await {
                            return None;
                        }
                        continue;
                    }
                    RetryAction::Failover => {
                        exclude.push(client.clone());
                        continue;
                    }
                    // 冷却类动作已由上方分支登记冷却(next_for 的冷却过滤
                    // 会跳过该凭据),无需再 exclude —— 直接进入下一轮派位。
                    RetryAction::CooldownAndFailover { .. }
                    | RetryAction::QuotaExhausted { .. } => continue,
                    RetryAction::GiveUp => {
                        // v1.x:mid-stream 错误彻底放弃时补一条 failed span
                        // (错误详情已由 process_stream_events 发 StreamError
                        // 事件,这里只记 span 骨架)。
                        record_failed_model_call(
                            ctx,
                            &spec,
                            Some(&provider_name),
                            attempt,
                            "stream error (give up)",
                            llm_call_started,
                        );
                        return None;
                    }
                }
            }
        }
    };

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

    // 构造 latest_content:text + tool_use 块。
    // v1.5 持久化保真:上一轮步骤的 content(text + tool_use + tool_result)
    // 移入 turn_content 累加器 —— 若直接 clear,这些块在 turn 结束后的
    // rollout 记录里彻底丢失,只有最后一次 model_call 的内容会落盘
    // (实战测试实证:mock 调 write 工具后,rollout 里查不到工具调用)。
    state.turn_content.append(&mut state.latest_content);
    // 完整 assistant 文本快照:此时 text_buf 尚未被 move 进 latest_content,
    // 先 clone 一份供 telemetry 落库用(下方 push 会消费 text_buf 所有权)。
    let text_for_telemetry = text_buf.clone();
    if !text_buf.is_empty() {
        state
            .latest_content
            .push(ContentBlock::Text { text: text_buf });
    }
    for (id, name, args) in &tool_calls {
        state.latest_content.push(ContentBlock::ToolUse {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        });
    }
    // 增量落盘:本步(文本 + 工具调用)立刻进 rollout,不等回合结束。
    // 回合未结束(plan 审批阻塞 / 中断)时,解析 session 文件也能复现
    // 助手历史。同 turn 的后续步骤继续追加,消费端按 turn 归并。
    persist_assistant_step(ctx, &state.latest_content).await;
    // 注意:此前 `cached_tokens` 误累加了 `cache_write_tokens`(复制粘贴 bug),
    // 与下方 `session_usage` 正确使用的 `usage.cached_tokens` 分叉 —— 导致
    // `TurnComplete.usage`(走 total_usage)与预算统计(session_usage)的
    // 缓存读 token 数长期不一致。这里对齐为 `cached_tokens`,并把全部字段
    // 改为 `saturating_add`(与 session_usage 一致),避免长会话累加溢出回绕。
    state.total_usage = TokenUsage {
        input_tokens: state
            .total_usage
            .input_tokens
            .saturating_add(usage.input_tokens),
        output_tokens: state
            .total_usage
            .output_tokens
            .saturating_add(usage.output_tokens),
        cached_tokens: state
            .total_usage
            .cached_tokens
            .saturating_add(usage.cached_tokens),
        cache_write_tokens: state
            .total_usage
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens),
        total_tokens: state
            .total_usage
            .total_tokens
            .saturating_add(usage.total_tokens),
    };
    // M8:记录本次调用的输入 token 数,供下一次 pre_loop 的 compaction
    // 触发判定使用(权威上下文大小,区别于 turn 级累计的 total_usage)。
    state.last_llm_input_tokens = Some(usage.input_tokens);
    // 修复原因/依据(L159):把本次单次请求真实上下文 input_tokens 同步到共享槽,
    // 使 `get_context_remaining` 按当前上下文占用而非累计 session_usage 计算窗口剩余。
    *ctx.cfg.last_context_tokens.write() = Some(usage.input_tokens);
    {
        let mut su = ctx.session_usage.write();
        su.input_tokens = su.input_tokens.saturating_add(usage.input_tokens);
        su.output_tokens = su.output_tokens.saturating_add(usage.output_tokens);
        su.cached_tokens = su.cached_tokens.saturating_add(usage.cached_tokens);
        su.cache_write_tokens = su
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
        su.total_tokens = su.total_tokens.saturating_add(usage.total_tokens);
    }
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
    let budget_exceeded = ctx
        .token_budget
        .read()
        .is_some_and(|limit| ctx.session_usage.read().total_tokens as u64 >= limit);
    // 修复原因/依据(L100):line 1088 已完成本步助手内容增量落盘;此前超预算分支在发 TokenCount
    // 与写遥测前就重复 persist 并提前 return None,导致超预算那一步丢失计费/TokenCount/telemetry。
    // 统一先完成事件、rollout 记账和 telemetry 记录后再检查 `budget_exceeded` 退出。
    let bare_model = spec.split_once('/').map_or(spec.as_str(), |(_, m)| m);
    let cost_usd = zhuye_llm::providers::price(bare_model, &usage);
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
        sink.record_model_call(
            None,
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
    }
    if budget_exceeded {
        state.budget_exceeded = true;
        return None;
    }

    // M2-fix: 把本轮 assistant 输出(text + tool_use)提交到会话历史
    {
        let assistant_text: Option<String> = state
            .latest_content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .filter(|s| !s.is_empty());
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
        if assistant_text.is_some() || !assistant_tool_calls.is_empty() {
            state
                .messages
                .messages
                .push(ChatMessage::Assistant(AssistantContent {
                    text: assistant_text,
                    tool_calls: assistant_tool_calls,
                    // 持久化本轮 thinking,使其在多轮上下文中随 assistant 消息往返。
                    // Anthropic provider 序列化时会发回 `{"type":"thinking"}` 块;
                    // OpenAI/Responses provider 忽略该字段(安全)。
                    thinking: (!thinking_buf.is_empty()).then_some(thinking_buf),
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
        let needs_update =
            ctx.cfg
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
            *ctx.cfg.compact_main_prefix.write() =
                Some((request.system.clone(), request.tools.clone()));
        }
    }
    // v1.x:Prompt Snapshot 捕获 —— 本进程内首个成功调用(或代际失效
    // 后的首次成功)按当前 system 定格;有 recorder 时同步落盘(resume
    // 恢复源)。快照激活中(校验通过)则不重复捕获。
    {
        let snapshot_generation = ctx.cfg.current_cache_generation();
        let needs_capture = {
            let snap = ctx.cfg.prompt_snapshot.read();
            snap.as_ref().is_none_or(|s| {
                s.model != spec
                    || s.generation != snapshot_generation
                    // v1.x 修复:可变注入段变化 → 按新 system 重捕获(下一
                    // 轮起按新前缀回放)。
                    || s.mutable_memory != cur_memory
                    || s.mutable_persona != cur_persona
            })
        };
        if needs_capture {
            let system_json =
                serde_json::to_value(&request.system).unwrap_or(serde_json::Value::Null);
            *ctx.cfg.prompt_snapshot.write() = Some(crate::config::PromptSnapshotSlot {
                model: spec.clone(),
                system_json: system_json.clone(),
                generation: snapshot_generation,
                mutable_memory: cur_memory.clone(),
                mutable_persona: cur_persona.clone(),
            });
            if let Some(rec) = ctx.recorder.as_ref() {
                let _ = rec
                    .record(zhuye_protocol::RolloutRecord::PromptSnapshot {
                        model: spec.clone(),
                        system_json,
                        at: chrono::Utc::now(),
                    })
                    .await;
            }
        }
    }
    if ctx.cfg.cache_warming.settings().enabled {
        let warming = &ctx.cfg.cache_warming;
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
            generation: ctx.cfg.current_cache_generation(),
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
        // v1.x:Plan 模式下强制收尾轮的工具调用要真执行(ExitPlanMode →
        // PlanReady → 审批);其余模式维持「调用即终止」(安全阀兜底)。
        // `iteration` 已被入口安全阀钳在 max_iterations,不会再触发下一轮
        // 强制收尾的提醒叠加。
        if plan_mode && !tool_calls.is_empty() {
            return Some(GraphNode::ToolExec);
        }
        return Some(GraphNode::CheckStop);
    }

    if tool_calls.is_empty() {
        if truncated && state.auto_continue_count < MAX_AUTO_CONTINUATIONS {
            state.auto_continue_count = state.auto_continue_count.saturating_add(1);
            tracing::info!(
                iteration = state.iteration,
                auto_continue = state.auto_continue_count,
                "output truncated by max_tokens; auto-continuing",
            );
            state
                .messages
                .messages
                .push(ChatMessage::User(zhuye_llm::UserContent {
                    blocks: vec![zhuye_llm::ContentBlock::Text {
                        text: format!(
                            "<system-reminder>\nYour previous response was cut off \
                               because it reached the output length limit. Continue and complete \
                               your answer. Pick up exactly where your previous message left \
                               off — do not repeat what you already wrote. When you have enough \
                               to answer, finish with: {}.\n</system-reminder>",
                            zhuye_prompt::FINAL_ANSWER_TEMPLATE
                        ),
                    }],
                }));
            return Some(GraphNode::PreLoop);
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

fn build_hook_ctx(ctx: &NodeContext) -> HookContext {
    HookContext {
        session_id: ctx.session_id,
        turn_id: ctx.turn_id,
        workspace: ctx.cfg.current_workspace(),
        permission_mode: ctx.cfg.permission_mode(),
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
            if !trimmed.is_empty() && !trimmed.starts_with("<system-reminder>") {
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
                zhuye_llm::ContentBlock::Image { data, .. } => data.len(),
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

async fn apply_pool_fallback_switch<F>(
    ctx: &NodeContext,
    spec: &mut String,
    tried_specs: &mut Vec<String>,
    request: &mut ChatRequest,
    exclude: &mut Vec<Arc<dyn zhuye_llm::ModelClient>>,
    resolve_for_request: &F,
    sw: PoolFallbackSwitch,
) where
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
        request.thinking = Some(zhuye_llm::ThinkingConfig::OpenAIReasoning {
            effort: new_effort.into(),
        });
    }
    resolve_for_request(spec, &mut request.tools, &mut request.system);
    request.fold_system_messages();
    if let Some(caps) = ctx.registry.resolve(spec).map(|c| c.capabilities())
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
    let FailedCall {
        code,
        model,
        provider,
        attempt,
        started,
    } = *call;
    record_failed_model_call(ctx, model, provider, attempt, code, started);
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
                _ => format!("all credentials exhausted ({} tried)", tried.len()),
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
    started: std::time::Instant,
) {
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
        None,
        Some(&ctx.turn_id.to_string()),
        model_ref,
        serde_json::json!({ "model": model, "attempt": attempt }),
        serde_json::json!({ "error": error }),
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
}
