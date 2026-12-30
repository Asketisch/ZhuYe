//! `AgentState` — 4 节点 StateGraph 的状态(M2)。
//!
//! 承载每轮的状态(messages、迭代计数、工具调用等)。M1 不使用它,
//! 由 `submission_loop` 隐式持有状态;M2 把状态迁入 `AgentState` 并
//! 沿节点链向下传递。

use std::collections::HashMap;
use zhuye_llm::{ChatMessage, SystemBlocks, ToolSpec};
use zhuye_protocol::{ContentBlock, ErrorEvent, TokenUsage};
use zhuye_recovery::RecoveryEntry;

/// 完整对话消息历史（system + user + assistant + tool）与单回合首次播种守卫。
#[derive(Debug, Default)]
pub struct MessageHistory {
    pub messages: Vec<ChatMessage>,
    /// v1.x M2-fix：本回合内 `pre_loop` 一旦已用初始用户输入填充过 `messages` 即为 `true`。
    /// 后续同回合 `PreLoop` 重入不得清空 `messages`，否则已提交的助手工具调用与结果会丢失。
    seeded: bool,
}

impl MessageHistory {
    /// 是否已完成本回合首次历史播种。
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// 从回合初始输入播种一次历史，并提取回放历史中的增量压缩 `<summary>`（若尚未持有）。
    ///
    /// 返回 `true` 表示本次确实执行了首次播种；同回合再次调用直接返回 `false` 且保留既有消息。
    pub fn seed_once(
        &mut self,
        initial: &[ChatMessage],
        compaction_summary: &mut Option<String>,
    ) -> bool {
        if self.seeded {
            return false;
        }
        self.messages.clear();
        self.messages.extend(initial.iter().cloned());
        if compaction_summary.is_none() {
            *compaction_summary = self.messages.iter().rev().find_map(|m| match m {
                ChatMessage::System(s)
                    if s.trim_start().starts_with("<summary>") && s.contains("</summary>") =>
                {
                    Some(s.clone())
                }
                _ => None,
            });
        }
        self.seeded = true;
        true
    }

    /// 回合收尾时构造供串行会话内存重放的历史快照：
    /// 若本回合已完整播种，`self.messages` 即规范全量；否则把增量消息拼接在 `seed` 之后。
    pub fn replay_snapshot(&self, mut seed: Vec<ChatMessage>) -> Vec<ChatMessage> {
        if self.seeded {
            self.messages.clone()
        } else {
            seed.extend(self.messages.iter().cloned());
            seed
        }
    }

    /// 测试夹具：直接将历史标记为已播种（跳过初始上下文重放步骤）。
    #[cfg(test)]
    pub(crate) fn mark_seeded_for_test(&mut self) {
        self.seeded = true;
    }
}

/// 单回合 token 用量与上下文水位计量。
///
/// 修复原因/依据(M8)：`pre_loop` 压缩阈值判定必须读取最近一次 LLM 调用上报的
/// 权威上下文大小（`last_llm_input_tokens`），而绝不能误读多步累加的
/// `total_usage.input_tokens` —— 否则长回合会在每次迭代都触发幽灵压缩死循环。
/// 两字段同时经 [`Self::record_model_usage`] 原子更新，防止漏更新或 `cached_tokens` 错加。
#[derive(Debug, Default, Clone)]
pub struct TurnMetrics {
    total_usage: TokenUsage,
    last_llm_input_tokens: Option<u32>,
    started_at: Option<std::time::Instant>,
}

impl TurnMetrics {
    /// 标记回合启动时间（供 [`TurnMeterSnapshot`] 计算单回合耗时）。
    pub fn mark_started(&mut self) {
        if self.started_at.is_none() {
            self.started_at = Some(std::time::Instant::now());
        }
    }

    /// 返回自本回合启动以来的已用毫秒数；未启动时为 `0`。
    pub fn elapsed_ms(&self) -> u64 {
        self.started_at
            .map_or(0, |started| started.elapsed().as_millis() as u64)
    }

    /// 原子登记单次模型调用返回的用量：累加回合总用量（全字段 `saturating_add`）并刷新最新上下文水位。
    pub fn record_model_usage(&mut self, usage: &TokenUsage) {
        self.total_usage = TokenUsage {
            input_tokens: self
                .total_usage
                .input_tokens
                .saturating_add(usage.input_tokens),
            output_tokens: self
                .total_usage
                .output_tokens
                .saturating_add(usage.output_tokens),
            cached_tokens: self
                .total_usage
                .cached_tokens
                .saturating_add(usage.cached_tokens),
            cache_write_tokens: self
                .total_usage
                .cache_write_tokens
                .saturating_add(usage.cache_write_tokens),
            total_tokens: self
                .total_usage
                .total_tokens
                .saturating_add(usage.total_tokens),
        };
        self.last_llm_input_tokens = Some(usage.input_tokens);
    }

    /// 读取供 `pre_loop` 压缩器使用的权威单次请求输入 token（忽略 0 占位值）。
    pub fn compaction_input_tokens(&self) -> Option<u32> {
        self.last_llm_input_tokens.filter(|n| *n > 0)
    }

    /// 当前回合累计 token 用量只读视图。
    pub fn total_usage(&self) -> &TokenUsage {
        &self.total_usage
    }

    /// 回合结束时取出累计用量送入 `TurnCompleteEvent`。
    pub fn into_total_usage(self) -> TokenUsage {
        self.total_usage
    }

    /// 测试夹具：设定模拟的最近一次 LLM 输入 token 上报值。
    #[cfg(test)]
    pub(crate) fn set_reported_input_tokens_for_test(&mut self, tokens: u32) {
        self.last_llm_input_tokens = Some(tokens);
    }
}

/// 回合计量表只读快照（汇总 token、缓存命中率、估算费用与迭代进度）。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnMeterSnapshot {
    pub model_spec: String,
    pub iteration: u32,
    pub max_iterations: u32,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cached_tokens: u32,
    pub cache_hit_rate_pct: Option<f64>,
    pub estimated_cost_usd: f64,
    pub elapsed_ms: u64,
}

impl TurnMeterSnapshot {
    /// 从当前回合状态生成只读计量快照。
    pub fn capture(state: &AgentState, max_iterations: u32, model_spec: &str) -> Self {
        let usage = state.metrics.total_usage();
        let cache_hit_rate_pct = if usage.input_tokens > 0 {
            Some(((usage.cached_tokens as f64 / usage.input_tokens as f64) * 100.0).min(100.0))
        } else {
            None
        };
        let estimated_cost_usd = zhuye_llm::price(model_spec, usage).unwrap_or(0.0);
        Self {
            model_spec: model_spec.to_string(),
            iteration: state.iteration,
            max_iterations,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_tokens: usage.cached_tokens,
            cache_hit_rate_pct,
            estimated_cost_usd,
            elapsed_ms: state.metrics.elapsed_ms(),
        }
    }

    /// 格式化为单行紧凑状态串，供 [`zhuye_prompt::PromptSectionContext::turn_meter_line`] 注入。
    pub fn format_line(&self) -> String {
        let cache_str = self
            .cache_hit_rate_pct
            .map_or_else(|| "n/a".to_string(), |pct| format!("{pct:.1}%"));
        let max_str = if self.max_iterations == 0 {
            "unlimited".to_string()
        } else {
            self.max_iterations.to_string()
        };
        format!(
            "model={} iter={}/{} in={} out={} cached={} ({}) est_cost=${:.4} elapsed={}ms",
            self.model_spec,
            self.iteration,
            max_str,
            self.input_tokens,
            self.output_tokens,
            self.cached_tokens,
            cache_str,
            self.estimated_cost_usd,
            self.elapsed_ms
        )
    }
}

/// 每轮可变状态。
#[derive(Debug, Default)]
pub struct AgentState {
    /// 完整对话历史与首次播种守卫。
    pub messages: MessageHistory,
    /// 当前迭代计数(自 session 起始的 model_call 计数)。
    pub iteration: u32,
    /// 本 turn 内 Stop hook 否决完成的次数。
    pub stop_hook_attempts: u32,
    /// 本 turn 是否已触发 compaction。
    pub compact_triggered: bool,
    /// 本 turn 累计 token 用量与单次权威上下文水位。
    pub metrics: TurnMetrics,
    /// LLM 近期输出的 content blocks(文本 + 工具调用)。
    pub latest_content: Vec<ContentBlock>,
    /// 已向客户端输出部分内容后发生的错误,由回合收尾先落盘再发送。
    pub deferred_error: Option<ErrorEvent>,
    /// 本次模型输出中 JSON 无效的工具参数,按调用 ID 保存错误而不执行工具。
    pub invalid_tool_args: HashMap<String, String>,
    /// v1.x progress-nudge:本 turn 已发起的 web_fetch URL 序列(最近优先,
    /// 容量 `WEB_HISTORY_CAP`)。`tool_exec` 用它检测「同域名反复抓取」并
    /// 注入结构化事实摘要,对抗 step-3.7-flash 类模型在多源检索中无法收敛
    /// 的问题。
    pub web_fetch_history: Vec<WebFetchEntry>,
    /// v1.x progress-nudge:同 turn 内按域名计的 web_fetch 次数(用于快速
    /// 判断「google.com × 3」式循环)。
    pub web_domain_counts: HashMap<String, u32>,
    /// `StateGraph::run` 未发生致命错误而正常结束时置 `true`。
    /// `submission_loop` 据此决定是否 emit `TurnComplete`。
    pub completed_normally: bool,
    /// v1.2 P1-12:`model_call` 因会话级 token 预算耗尽而提前返回时置
    /// `true`。与 `completed_normally`(自然经 `CheckStop` 结束)区分,
    /// 让 `submission_loop` 能 emit 带 `TurnStatus::TokenBudgetExceeded`
    /// 的 `TurnComplete`,而不是静默丢弃回合。每回合经
    /// `AgentState::default` 重置。
    pub budget_exceeded: bool,
    /// `model_call` 触到 `max_iterations` 安全阀时置 `true`。
    /// `submission_loop` 据此把 turn 状态判为 `TurnStatus::MaxIterations`。
    /// 此前用 `iteration > 32` 硬编码判断,当配置上限 < 32(如 GAIA 的
    /// `ZHUYE_MAX_ITERATIONS=20`)时会把"用尽迭代未作答"误报为 `Success`,
    /// 既掩盖真因、又丢失诊断信号。由 `model_call` 触发上限时置位。
    pub hit_max_iterations: bool,
    /// `model_call` 已向模型下发强制收口提醒（`runtime.nudge-final`）时置位。
    /// 若模型据此提前停止而未再超硬上限，收尾时仍须结算为 `TurnStatus::MaxIterations`，
    /// 防止未完成回合被误报为 `Success`。每 turn 重置，Plan 批准切换阶段时同步清零。
    pub nudge_final_sent: bool,
    /// GAIA-fix:`model_call` 触顶 `max_iterations` 后进入"强制收口作答"
    /// 阶段时置 `true`。首次触顶时置位,并退回发一次
    /// **无工具**的收口调用(模型只能写文本,必然产出 `FINAL ANSWER:`);
    /// 下次再进 `model_call` 入口安全阀时据此**真正终止**。一次性 flag,
    /// 保证不会无限续作。由 `AgentState::default` 每 turn 重置。
    pub force_final_answer: bool,
    /// M4:本回合 LLM 可见的工具,按 `always_on ∪ active_skills` 过滤。
    /// 由 `pre_loop` 设置、`model_call` 读取。未配置 M4 依赖时为空。
    pub effective_tools: Vec<ToolSpec>,
    /// M4:system prompt 块(core + append),由 `pre_loop` 构造。
    /// `model_call` 读取它填充 `ChatRequest::system`。
    pub system_blocks: SystemBlocks,
    /// 前置阶段收集的核心提示词上下文，供模型路由后重新组装。
    pub prompt_core: Option<PromptCoreContext>,
    /// 本步插件 `FrozenHeader` 提示词段落的稳定哈希指纹（用于 `PrefixKey` 缓存失效判定）。
    pub frozen_sections_fingerprint: u64,
    /// 插件 `DynamicReminder` 段（如 turn-meter）本步渲染出的提醒文本。
    /// **请求级临时内容**：由 `pre_loop` 设置，`model_call` 组装请求时作为
    /// **尾部** user `<system-reminder>` 消息追加（内容逐迭代变化，必须保持
    /// 在尾部 —— 落在前缀段会使已发送前缀失效）；不写入 `messages` 历史、
    /// 不落 rollout。修复原因：此前作为独立 user 消息 append 进持久化历史，
    /// Stage 2 默认开启 turn-meter 后每次迭代新增一条 —— 长工具回路上下文
    /// 逐迭代膨胀（压缩后立即再触发压缩，误触发 rapid-refill 熔断），且提醒
    /// 消息占据请求尾部 user 槽位，破坏「最后一条用户输入」语义（子代理
    /// `context_tail` 窗口、假 provider 按 last-user 路由的测试网关、google
    /// wire contents 角色序列）。
    pub pending_plugin_reminder: Option<String>,
    /// M4:临时提醒文本(以带 `<system-reminder>` 标签的 `User` 消息
    /// 渲染)。由 `pre_loop` 设置。
    pub ephemeral_text: String,
    /// 本步实际渲染出的可用 skills 文本(用于 `ContextComposition` 统计 Skills 类别;
    /// 修复 L159:此前直接读取已被置空的 `ephemeral_text` 导致 Skills 统计恒为 0)。
    pub rendered_skills_text: String,
    /// v1.12:上次发出的 ContextComposition 指纹(六类估算分解的哈希)。
    /// `model_call` 每次组装请求后计量一次,与上次指纹相同则**省略不发**
    /// (组成无变化时避免高频重复事件)。每 turn 经 `AgentState::default`
    /// 重置。
    pub composition_fingerprint: Option<u64>,
    /// M5:本会话内 compactor 最近一次产出的 LLM 摘要(若有)。下一次
    /// compaction 时喂给 `summarize_recent`,让 LLM 能做增量更新,
    /// 而不是从头重新总结整个对话。
    pub compaction_summary: Option<String>,
    /// v1.1.0 Phase 6 P0:本轮 pre_loop 收集到的"上下文恢复"元消息
    /// (active files / subagent registry / session memory notes)。
    /// `model_call` 在 ephemeral 推送之后再渲染成 `<system-reminder>`
    /// User 块,确保 LLM 看到的关键事实跨 turn / 跨 compact 一致。
    /// 每轮从 `M4Deps` 的共享源(`NoteStore` / `SubagentRegistry` /
    /// `ActiveFileRecovery`)重新计算,所以本字段不需跨 turn 持久化。
    pub recovery_meta: Vec<RecoveryEntry>,
    /// v1.x auto-continue:本 turn 因「输出被 provider 的 `max_tokens`
    /// 截断」而自动续作的次数。每次续作都把一条 User "请继续并收口"
    /// 消息追加进历史,然后回到 `PreLoop` 让模型补完上一次中断的作答。
    /// 受 `MAX_AUTO_CONTINUATIONS` 上限保护,避免无限续作;同时每次续作都
    /// 让 `iteration` +1,天然受 `max_iterations` 安全阀约束。每 turn 重置。
    pub auto_continue_count: u32,
    /// `tool_exec` 在本步消费的 `tool_call` 上级 `model.request` span id（若本步来自 LLM 调用）。
    pub active_model_span_id: Option<String>,
    /// 本 turn 已注入的回合中途转向消息条数(Now + Attachment)。
    /// `pre_loop` 每次入口收割时累加,受 `MAX_MID_TURN_STEERING` 上限
    /// 保护(超限丢弃并 warn)—— 防止外部无限投喂把上下文撑爆。
    /// 每 turn 经 `AgentState::default` 重置。
    pub mid_turn_steering_injected: u32,
    /// v1.9 C3:本 turn 工具调用总数(tool_exec 在结果循环里累加;
    /// `AgentState` 每 turn 新建,天然 turn 作用域)。
    pub turn_tool_calls: u32,
    /// v1.9 C3:本 turn 工具错误数(`ToolResult.is_error`)。
    pub turn_tool_errors: u32,
    /// v1.9 C3:本 turn 工具超时数(结果 metadata 带 `timeout_ms`)。
    pub turn_tool_timeouts: u32,
    /// 当前回合内连续 LLM 调用失败计数（成功调用后归零，供 `BeforeModelCall.recent_failures` 路由/熔断插件读取）。
    pub consecutive_llm_failures: u32,
    /// `AfterModelCall` 钩子产出的待注入提醒（留待下一次 `model_call` 的请求级尾部追加，避免破坏 `Assistant(tool_use) -> ToolResult` 消息顺序与冻结前缀）。
    pub pending_after_model_reminders: Vec<String>,
    /// 本回合已结算的工具名序列（供 `TurnSettled` 等插件判定进展）。
    pub executed_tools: Vec<String>,
    /// v1.x:记忆检索的 turn 级缓存(截断后的注入文本)。`AgentState` 每
    /// turn 新建,天然 turn 作用域:turn 内查询固定(`ctx.messages` 不变),
    /// BM25 检索 + MEMORY.md 读盘每 turn 一次即可,不为每次 model_call
    /// 迭代重复付磁盘 IO。压缩固化(consolidation append MEMORY.md)发生
    /// 时置回 `None` 失效。`None` = 本 turn 尚未检索过。
    pub memory_retrieval_cache: Option<String>,
    /// v1.x:本 turn 是否已落盘过 `MemoryAccess::Read` 审计(与缓存配套:
    /// 审计每 turn 一条,而非每迭代一条)。
    pub memory_read_recorded: bool,
    /// v1.x F19:Persona / 用户偏好注入段的 turn 级缓存(组装后的整段文本,
    /// 含段头)。`None` = 本 turn 尚未加载。turn 内固定:同一 turn 的
    /// prompt 不因盘上文件中途变化而翻面(与 memory_retrieval_cache 同
    /// 口径);跨 turn 每次重读 —— 偏好状态跨进程维护(工具 observe 写盘、
    /// `zhuye preference accept` 在另一进程改状态),进程内养副本会陈旧。
    pub persona_section_cache: Option<String>,
    /// 本 turn 结构化 JSON 校验失败后的修复重试次数（每 turn 重置）。
    pub structured_output_repairs: u32,
    /// 本 turn 针对网关 HTTP 400 的 `response_format` 降级阶梯：
    /// `0`=原始，`1`=`strict: false`，`2`=`JsonObject`，`3`=纯提示词兜底（每 turn 重置）。
    pub structured_output_downgrade: u8,
    /// 结构化 JSON 输出因 `max_tokens` 截断自动续写时暂存的已生成前缀（每 turn 重置）。
    pub structured_continuation_prefix: Option<String>,
}

/// 核心提示词中与模型选择无关的会话上下文。
#[derive(Debug, Clone)]
pub struct PromptCoreContext {
    /// 显式 agent 人格；内置人格由目标模型的方案解析。
    pub custom_main: Option<String>,
    /// 已检索的会话记忆。
    pub memory: String,
    /// v1.x F19:Persona / 用户偏好注入段(`zhuye_memory::
    /// compose_prompt_sections` 的输出,含段头)。`None` / 空 = 无 persona
    /// 文件且无 active 偏好,不注入空段(默认部署零变化)。
    pub persona: Option<String>,
    /// 当前待办清单。
    pub checklist: Option<String>,
    /// 前置阶段的权限模式。
    pub mode: zhuye_protocol::PermissionMode,
    /// 若插件（如 `harness-profile` `minimal` 档）贡献了覆盖核心提示词的 `FrozenHeader`，则替换默认 `system.main`。
    pub plugin_core_override: Option<String>,
    /// 除核心覆盖外由插件贡献的其余 `FrozenHeader` 段落（按 `section_id` 确定性排序）。
    pub plugin_frozen_sections: Vec<(String, String)>,
}

/// v1.x progress-nudge:每条 web_fetch 的 URL + 200 字符片段摘要,供
/// `tool_exec` 在「同域名反复抓取 / 已收集事实充分」时构建结构化提示。
#[derive(Debug, Clone, Default)]
pub struct WebFetchEntry {
    pub url: String,
    /// 来自工具 content 第一个 text block 的前 240 字符(去尾空白)。
    pub snippet: String,
    pub bytes: u64,
}

/// `StateGraph` 步骤或暂停边界落盘的可序列化断点快照。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GraphCheckpointSnapshot {
    /// 完成或暂停所在的图节点名（如 `tool_exec` / `check_stop` / `model_call`）。
    pub node: String,
    /// 当前迭代计数。
    pub iteration: u32,
    /// 是否处于强收尾标记。
    pub force_final_answer: bool,
    /// Stop hook 累计拦截次数。
    pub stop_hook_attempts: u32,
    /// 本回合累计工具调用数。
    pub turn_tool_calls: u32,
    /// 已结算的工具名列表。
    pub executed_tools: Vec<String>,
    /// 本回合当前是否正常完成。
    pub completed_normally: bool,
    /// 最近一次压缩摘要文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_summary: Option<String>,
}

impl AgentState {
    pub fn has_tool_calls(&self) -> bool {
        self.latest_content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    }

    /// 生成供持久化检查点表写入的状态快照。
    pub fn checkpoint_snapshot(&self, node: impl Into<String>) -> GraphCheckpointSnapshot {
        GraphCheckpointSnapshot {
            node: node.into(),
            iteration: self.iteration,
            force_final_answer: self.force_final_answer,
            stop_hook_attempts: self.stop_hook_attempts,
            turn_tool_calls: self.turn_tool_calls,
            executed_tools: self.executed_tools.clone(),
            completed_normally: self.completed_normally,
            compaction_summary: self.compaction_summary.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::{AssistantContent, UserContent};

    #[test]
    fn message_history_seed_once_preserves_accumulated_turns_on_reentry() {
        let mut history = MessageHistory::default();
        let mut summary = None;
        let initial = vec![
            ChatMessage::System("<summary>prior</summary>".into()),
            ChatMessage::User(UserContent {
                blocks: vec![zhuye_llm::ContentBlock::Text {
                    text: "task".into(),
                }],
            }),
        ];
        assert!(history.seed_once(&initial, &mut summary));
        assert!(history.is_seeded());
        assert_eq!(summary.as_deref(), Some("<summary>prior</summary>"));

        // 模拟 model_call / tool_exec 往历史里追加了一轮助手与工具交互。
        history
            .messages
            .push(ChatMessage::Assistant(AssistantContent {
                text: Some("working".into()),
                tool_calls: Vec::new(),
                thinking: None,
                ..Default::default()
            }));

        // 同回合二次进 PreLoop：不得覆盖已有历史或重洗 summary。
        assert!(!history.seed_once(&initial, &mut summary));
        assert_eq!(history.messages.len(), 3);
    }

    #[test]
    fn turn_metrics_separates_cumulative_total_from_compaction_window_signal() {
        let mut metrics = TurnMetrics::default();
        metrics.record_model_usage(&TokenUsage {
            input_tokens: 4_000,
            output_tokens: 200,
            cached_tokens: 1_000,
            cache_write_tokens: 500,
            total_tokens: 4_200,
        });
        metrics.record_model_usage(&TokenUsage {
            input_tokens: 4_500,
            output_tokens: 300,
            cached_tokens: 2_000,
            cache_write_tokens: 0,
            total_tokens: 4_800,
        });

        // 累计总量为两轮之和（cached_tokens 不得混加 cache_write_tokens）。
        assert_eq!(metrics.total_usage().input_tokens, 8_500);
        assert_eq!(metrics.total_usage().cached_tokens, 3_000);
        assert_eq!(metrics.total_usage().total_tokens, 9_000);
        // 压缩器看到的上下文水位必须是单次最新上报（4_500），而非累计值（8_500）。
        assert_eq!(metrics.compaction_input_tokens(), Some(4_500));
    }

    #[test]
    fn turn_meter_snapshot_calculates_cache_hit_rate_and_formats_line() {
        let mut state = AgentState {
            iteration: 2,
            ..Default::default()
        };
        state.metrics.mark_started();
        state.metrics.record_model_usage(&TokenUsage {
            input_tokens: 2_000,
            output_tokens: 150,
            cached_tokens: 1_000,
            cache_write_tokens: 0,
            total_tokens: 2_150,
        });
        let snap = TurnMeterSnapshot::capture(&state, 20, "mock/test-model");
        assert_eq!(snap.iteration, 2);
        assert_eq!(snap.max_iterations, 20);
        assert_eq!(snap.input_tokens, 2_000);
        assert_eq!(snap.cached_tokens, 1_000);
        assert_eq!(snap.cache_hit_rate_pct, Some(50.0));
        let line = snap.format_line();
        assert!(line.contains("iter=2/20"));
        assert!(line.contains("50.0%"));
        assert!(line.contains("in=2000"));
    }
}
