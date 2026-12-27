//! 会话账本与水合状态唯一事实源（SessionLedger）。
//!
//! 将此前分散在 `exec::bootstrap_resume`、`headless.rs`、`submission_loop::mod.rs`、
//! `turn_runner.rs` 与 `session_ops.rs` 的多次重复 `replay()` 与零散状态修复收拢到单一模块：
//! - 单次重放（或消费上游预水合结果 `pre_hydrated`）完成消息历史、Prompt Snapshot、
//!   可变注入段（`mutable_memory` / `mutable_persona`）、来源污染（taint）、动态待办、
//!   提示词选择与未结清输入/工具执行记录的水合，覆盖 `exec` / `serve` / `ZhuyeBuilder` 全部宿主；
//! - `Op::Rewind` 时按保留记录原子重置 `provenance_tracker`、`todos_slot`（同时同步 `state`
//!   与 `shared.cfg`）、`prompt_snapshot`、`prompt_selection` 与 `serial_history`。

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use zhuye_llm::ChatMessage;
use zhuye_protocol::{
    PromptSelection, RolloutError, RolloutRecord, RolloutRecorder, ThreadId,
    ToolExecutionUncertainEvent, TurnId,
};

use crate::config::{AgentConfig, PromptSnapshotSlot};
use crate::resume;

const PERSONA_PREFS_HEADER: &str = "## 用户偏好(从使用中学习,已确认)";
const ACTIVE_MODE_HEADER: &str = "## Active Mode";
const TODO_LIST_HEADER: &str = "## Current Todo List";

/// 单次重放派生出的完整会话初始/恢复投影。
#[derive(Debug, Clone)]
pub struct HydratedSession {
    pub thread_id: ThreadId,
    pub record_count: usize,
    pub last_message_turn_id: Option<TurnId>,
    pub initial_messages: Vec<ChatMessage>,
    pub prompt_snapshot: Option<(String, serde_json::Value)>,
    pub mutable_memory: String,
    pub mutable_persona: String,
    pub unsettled_inputs: Vec<String>,
    pub unsettled_tools: Vec<ToolExecutionUncertainEvent>,
    pub dynamic_checklist: Option<String>,
    pub prompt_selection: Option<Option<PromptSelection>>,
    pub existing_session: bool,
    pub provenance_sources: Vec<String>,
    pub provenance_tainted: Vec<String>,
    /// 历史 `TokenCount` 记录聚合后的会话累计用量。
    pub session_usage: zhuye_protocol::TokenUsage,
    /// 64 位精确累计总 token（防止超长会话超过 `u32::MAX` 后饱和失真）。
    pub session_total_tokens_u64: u64,
    /// 历史 `TokenCount` 记录聚合后的累计美元花费（用于 `--resume` 恢复成本预算）。
    pub session_cost_usd: f64,
    /// 进程退出时仍未了结的人机交互挂起请求（按时间升序）。
    pub pending_interactions: Vec<zhuye_protocol::PendingInteraction>,
    /// 最近一次落盘的 StateGraph 断点（turn_id, node_name, state_json）。
    pub last_graph_checkpoint: Option<(TurnId, String, serde_json::Value)>,
}

impl HydratedSession {
    /// 并入权威持久化后端（如 SQLite `pending_interactions` 表）中的活跃挂起交互（按 request_id 去重）。
    pub fn merge_pending_interactions(
        &mut self,
        authoritative: Vec<zhuye_protocol::PendingInteraction>,
    ) {
        let mut by_id: std::collections::HashMap<String, zhuye_protocol::PendingInteraction> = self
            .pending_interactions
            .drain(..)
            .map(|p| (p.request_id.clone(), p))
            .collect();
        for p in authoritative {
            by_id.insert(p.request_id.clone(), p);
        }
        let mut merged: Vec<_> = by_id.into_values().collect();
        merged.sort_by_key(|p| (p.created_at_ms, p.request_id.clone()));
        self.pending_interactions = merged;
    }
}

/// 回合启动时的历史基底切片（来自持久化重放或内存串行历史）。
#[derive(Debug, Clone)]
pub struct TurnHistoryBasis {
    pub messages: Vec<ChatMessage>,
    pub replay_record_count: Option<usize>,
    pub last_message_turn_id: Option<TurnId>,
}

/// 无状态协调器：围绕 `AgentConfig` 与 `RolloutRecorder` 驱动开库水合、回合基线与回退重置。
pub struct SessionLedger;

impl SessionLedger {
    /// 单次扫描 JSONL 记录切片，派生全量会话水合状态。
    pub fn hydrate_from_records(thread_id: ThreadId, records: &[RolloutRecord]) -> HydratedSession {
        let initial_messages = resume::records_to_preload(records);
        let prompt_snapshot = resume::last_prompt_snapshot(records);
        let (mutable_memory, mutable_persona) = prompt_snapshot
            .as_ref()
            .map_or_default(|(_, json)| extract_mutable_sections_from_system_json(json));
        let unsettled_inputs = resume::unsettled_input_turns(records);
        let unsettled_tools = resume::unsettled_tool_executions(records);
        let pending_interactions = resume::pending_interactions_from_records(records);
        let dynamic_checklist = resume::latest_dynamic_checklist(records);

        let temp_tracker = zhuye_tools::sanitize::provenance::TaintTracker::new();
        resume::restore_tainted_sources(records, &temp_tracker);

        let prompt_selection = records.iter().rev().find_map(|record| match record {
            RolloutRecord::PromptSelectionChanged { selection } => Some(selection.clone()),
            _ => None,
        });
        let existing_session = records
            .iter()
            .any(|record| matches!(record, RolloutRecord::SessionMeta { .. }));
        let last_message_turn_id = records.iter().rev().find_map(|record| match record {
            RolloutRecord::Message { turn_id, .. } => Some(*turn_id),
            _ => None,
        });

        let mut session_usage = zhuye_protocol::TokenUsage::default();
        let mut session_total_tokens_u64 = 0u64;
        let mut session_cost_usd = 0.0f64;
        for record in records {
            if let RolloutRecord::TokenCount {
                usage,
                cost_usd,
                model,
                ..
            } = record
            {
                let repaired = usage.repair_unfolded_cache_segments();
                crate::config::accumulate_token_usage(&mut session_usage, &repaired);
                session_total_tokens_u64 =
                    session_total_tokens_u64.saturating_add(u64::from(repaired.total_tokens));
                if let Some(c) = cost_usd.filter(|v| v.is_finite() && *v > 0.0).or_else(|| {
                    model
                        .as_deref()
                        .and_then(|m| zhuye_llm::providers::price(m, &repaired))
                }) {
                    session_cost_usd += c;
                }
            }
        }

        HydratedSession {
            thread_id,
            record_count: records.len(),
            last_message_turn_id,
            initial_messages,
            prompt_snapshot,
            mutable_memory,
            mutable_persona,
            unsettled_inputs,
            unsettled_tools,
            dynamic_checklist,
            prompt_selection,
            existing_session,
            provenance_sources: temp_tracker.sources(),
            provenance_tainted: temp_tracker.tainted_sources(),
            session_usage,
            session_total_tokens_u64,
            session_cost_usd,
            pending_interactions,
            last_graph_checkpoint: None,
        }
    }

    /// 通过指定 `RolloutRecorder` 读取一次并构造 [`HydratedSession`]。
    pub async fn replay_and_hydrate(
        recorder: &dyn RolloutRecorder,
        thread_id: ThreadId,
    ) -> Result<HydratedSession, RolloutError> {
        let records = recorder.replay(thread_id).await?;
        Ok(Self::hydrate_from_records(thread_id, &records))
    }

    /// 会话启动水合入口：优先消费上游（如 `bootstrap_resumed`）已注入的 `pre_hydrated`，
    /// 否则当存在持久化 `recorder` 与显式 `session_id` 时重放一次 JSONL，并将恢复出的
    /// taint、待办、Prompt Snapshot、未结清工具执行与提示词选择统一写入 `cfg`。
    pub async fn open(cfg: &AgentConfig) -> Option<HydratedSession> {
        if let Some(pre) = cfg.take_pre_hydrated() {
            Self::apply_hydrated_to_config(&pre, cfg, false);
            return Some(pre);
        }
        let recorder = cfg.m4.as_ref().and_then(|m| m.recorder.as_ref())?;
        let session_id = cfg.session_id?;
        let records = recorder.replay(session_id).await.ok()?;
        let mut hydrated = Self::hydrate_from_records(session_id, &records);
        if let Ok(db_pending) = recorder.load_pending_interactions(session_id).await
            && !db_pending.is_empty()
        {
            hydrated.merge_pending_interactions(db_pending);
        }
        if let Ok(Some(cp)) = recorder.load_latest_graph_checkpoint(session_id).await {
            hydrated.last_graph_checkpoint = Some(cp);
        }
        Self::apply_hydrated_to_config(&hydrated, cfg, false);
        Some(hydrated)
    }

    /// 把水合结果同步写入 [`AgentConfig`] 各共享槽位。
    ///
    /// `reset_taint = true` 用于 `Op::Rewind`：必须先清空已被回退回合遗留的污点集合再按保留记录重建。
    pub fn apply_hydrated_to_config(
        hydrated: &HydratedSession,
        cfg: &AgentConfig,
        reset_taint: bool,
    ) {
        if reset_taint {
            cfg.provenance_tracker.clear();
        }
        for interaction in &hydrated.pending_interactions {
            zhuye_tools::approval::pending_register(
                &cfg.approval_context.pending,
                interaction.clone(),
            );
        }
        for key in &hydrated.provenance_sources {
            cfg.provenance_tracker.observe(key);
        }
        for key in &hydrated.provenance_tainted {
            cfg.provenance_tracker.mark(key);
        }
        if cfg.dynamic_context
            && let Some(checklist) = hydrated.dynamic_checklist.as_ref()
        {
            *cfg.todos_slot.write() = Some(checklist.clone());
        }
        let model = cfg.current_model();
        if let Some((snap_model, snap_system)) = &hydrated.prompt_snapshot
            && *snap_model == model
            && cfg.prompt_snapshot.read().is_none()
        {
            restore_prompt_snapshot_slot(
                &cfg,
                snap_model,
                snap_system,
                hydrated.mutable_memory.clone(),
                hydrated.mutable_persona.clone(),
            );
            tracing::info!(model = %snap_model, "SessionLedger: prompt snapshot 已从恢复快照激活");
        }
        if !hydrated.unsettled_tools.is_empty() && cfg.recovered_tool_executions.lock().is_empty() {
            *cfg.recovered_tool_executions.lock() = hydrated.unsettled_tools.clone();
        }
        if !hydrated.initial_messages.is_empty() && cfg.preload_messages.read().is_empty() {
            *cfg.preload_messages.write() = hydrated.initial_messages.clone();
        }
        // 修复原因/依据：此前 `--resume` 恢复会话时漏掉历史 `TokenCount` 回填，导致重启后
        // `[token_budget]` 重新归零计算。仅在非 rewind（`!reset_taint`）恢复时写入，
        // 避免 rewind 截断历史时把已真实消费的 API 配额回退。
        if !reset_taint
            && (hydrated.session_total_tokens_u64 > 0
                || hydrated.session_usage != zhuye_protocol::TokenUsage::default())
        {
            *cfg.session_usage.write() = hydrated.session_usage.clone();
            cfg.session_total_tokens_u64.store(
                hydrated.session_total_tokens_u64,
                std::sync::atomic::Ordering::Release,
            );
        }
        if !reset_taint && hydrated.session_cost_usd > 0.0 {
            let mut ledger = cfg.spend_ledger.lock();
            if ledger.total_spent() == 0.0 {
                ledger.settle(
                    0.0,
                    zhuye_llm::SpendEntry {
                        attribution: "resume:hydrated".into(),
                        usd: hydrated.session_cost_usd,
                        input_tokens: u64::from(hydrated.session_usage.input_tokens),
                        output_tokens: u64::from(hydrated.session_usage.output_tokens),
                        cached: hydrated.session_usage.cached_tokens > 0,
                    },
                );
            }
        }
    }

    /// 构造本回合的初始历史基线，避免启动期首轮对刚重放过的 session 做二次重复重放。
    pub async fn load_turn_history_basis(
        cfg: &AgentConfig,
        session_id: ThreadId,
        serial_history: &Mutex<Vec<ChatMessage>>,
        boot_cache: &mut Option<HydratedSession>,
    ) -> TurnHistoryBasis {
        let retained_history = cfg
            .in_memory_history_authoritative
            .then(|| serial_history.lock().clone())
            .filter(|history| !history.is_empty());
        if let Some(history) = retained_history {
            return TurnHistoryBasis {
                messages: history,
                replay_record_count: None,
                last_message_turn_id: None,
            };
        }

        // 修复原因/依据：此前 `headless::bootstrap_resumed`、`submission_loop::open` 与
        // `turn_runner::build_initial_messages` 对同一次 resume 执行 3 次全量 `replay()`。
        // 若启动水合缓存已有历史记录，首轮直接复用该投影并清空缓存供后续 turn 按实盘重放。
        if let Some(cached) = boot_cache.take()
            && (cached.existing_session || !cached.initial_messages.is_empty())
        {
            let mut base = cached.initial_messages;
            if base.is_empty() {
                base = std::mem::take(&mut *cfg.preload_messages.write());
            } else {
                cfg.preload_messages.write().clear();
            }
            return TurnHistoryBasis {
                messages: base,
                replay_record_count: Some(cached.record_count),
                last_message_turn_id: cached.last_message_turn_id,
            };
        }

        if let Some(rec) = cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()) {
            match rec.replay(session_id).await {
                Ok(records) => {
                    let replay_record_count = Some(records.len());
                    let last_message_turn_id = records.iter().rev().find_map(|record| {
                        if let RolloutRecord::Message { turn_id, .. } = record {
                            Some(*turn_id)
                        } else {
                            None
                        }
                    });
                    let mut base = resume::records_to_preload(&records);
                    if base.is_empty() {
                        base = std::mem::take(&mut *cfg.preload_messages.write());
                    }
                    return TurnHistoryBasis {
                        messages: base,
                        replay_record_count,
                        last_message_turn_id,
                    };
                }
                Err(e) => {
                    tracing::warn!("rollout replay 回填失败,退化为无历史轮: {e:#}");
                    let fallback = if cfg.serial_turns {
                        serial_history.lock().clone()
                    } else {
                        Vec::new()
                    };
                    return TurnHistoryBasis {
                        messages: fallback,
                        replay_record_count: None,
                        last_message_turn_id: None,
                    };
                }
            }
        }

        let history = serial_history.lock().clone();
        let messages = if cfg.serial_turns && !history.is_empty() {
            history
        } else {
            std::mem::take(&mut *cfg.preload_messages.write())
        };
        TurnHistoryBasis {
            messages,
            replay_record_count: None,
            last_message_turn_id: None,
        }
    }

    /// 处理 `Op::Rewind`：持久化截断 rollout 后，原子重绑/同步待办槽、来源污点追踪、
    /// 提示词选择、Prompt Snapshot、保温任务与串行历史槽。
    pub async fn rewind(
        cfg: &AgentConfig,
        session_id: ThreadId,
        target_turn: Option<&TurnId>,
        todos_slot: &mut Arc<RwLock<Option<String>>>,
        todo_persistence: &mut Arc<tokio::sync::Mutex<()>>,
        serial_history: &mut Arc<Mutex<Vec<ChatMessage>>>,
        boot_cache: &mut Option<HydratedSession>,
    ) -> usize {
        cfg.invalidate_prompt_cache();

        let dropped = if let Some(rec) = cfg.m4.as_ref().and_then(|m| m.recorder.as_ref()) {
            let dropped = rec
                .truncate_after(target_turn)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "历史截断失败,仅返回回退事件");
                    0
                });
            if dropped > 0 {
                *boot_cache = None;
                cfg.preload_messages.write().clear();
                match Self::replay_and_hydrate(rec.as_ref(), session_id).await {
                    Ok(hydrated) => {
                        Self::apply_hydrated_to_config(&hydrated, cfg, true);
                        if cfg.dynamic_context {
                            let checklist = hydrated.dynamic_checklist;
                            *cfg.todos_slot.write() = checklist.clone();
                            // 修复原因/依据：通过替换新 Arc 隔离仍在跑的旧任务持有陈旧待办引用，
                            // 同时同步更新 `cfg.todos_slot` 保持配置读面一致。
                            *todos_slot = Arc::new(RwLock::new(checklist));
                            *todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "回退后账本重放失败,清空旧状态");
                        cfg.provenance_tracker.clear();
                        if cfg.dynamic_context {
                            *cfg.todos_slot.write() = None;
                            *todos_slot = Arc::new(RwLock::new(None));
                            *todo_persistence = Arc::new(tokio::sync::Mutex::new(()));
                        }
                    }
                }
            }
            dropped
        } else {
            0
        };

        if cfg.serial_turns && dropped > 0 {
            *serial_history = Arc::new(Mutex::new(Vec::new()));
        }
        dropped
    }
}

/// 将恢复会话的 `PromptSnapshot` 写入 `cfg.prompt_snapshot` 槽位（供 `ledger` 与 `headless` 复用）。
pub fn restore_prompt_snapshot_slot(
    cfg: &AgentConfig,
    snap_model: &str,
    snap_system: &serde_json::Value,
    mutable_memory: String,
    mutable_persona: String,
) {
    cfg.prompt_snapshot.write().replace(PromptSnapshotSlot {
        model: snap_model.to_string(),
        system_json: snap_system.clone(),
        generation: cfg.current_cache_generation(),
        mutable_memory,
        mutable_persona,
        permission_mode: None,
        tools_fingerprint: None,
        frozen_sections_fingerprint: None,
    });
}

/// 从 `RolloutRecord::PromptSnapshot.system_json` 还原渲染时的 `mutable_memory` 与 `mutable_persona`。
///
/// 修复原因/依据：此前 `headless.rs` 从 snapshot 恢复 `PromptSnapshotSlot` 时将两字段
/// 硬编码为空串 `""`，只要会话曾经注入过记忆或偏好，恢复后首轮即因内容不等而被判失效，
/// 无法真正命中跨重启前缀缓存。按段标题锚点解析还原后即可在首轮精准对齐。
pub fn extract_mutable_sections_from_system_json(
    system_json: &serde_json::Value,
) -> (String, String) {
    let Ok(blocks) = serde_json::from_value::<zhuye_llm::SystemBlocks>(system_json.clone()) else {
        return (String::new(), String::new());
    };
    let Some(core_text) = blocks.0.first().map(|b| b.text.as_str()) else {
        return (String::new(), String::new());
    };

    let memory = extract_section_between(
        core_text,
        zhuye_prompt::builder::MEMORY_HEADER,
        &[
            zhuye_prompt::builder::AGENTS_MD_HEADER,
            ACTIVE_MODE_HEADER,
            TODO_LIST_HEADER,
        ],
    );

    let persona_start = [zhuye_prompt::builder::PERSONA_HEADER, PERSONA_PREFS_HEADER]
        .into_iter()
        .filter_map(|hdr| find_header_start(core_text, hdr).map(|pos| (pos, hdr)))
        .min_by_key(|(pos, _)| *pos);

    let persona = match persona_start {
        Some((start_pos, _)) => {
            let after_start = &core_text[start_pos..];
            let end_rel = [
                zhuye_prompt::builder::AGENTS_MD_HEADER,
                zhuye_prompt::builder::PLAN_MODE_HEADER,
                zhuye_prompt::builder::MEMORY_HEADER,
                ACTIVE_MODE_HEADER,
                TODO_LIST_HEADER,
            ]
            .into_iter()
            .filter_map(|anchor| find_header_start(after_start, anchor))
            .min()
            .unwrap_or(after_start.len());
            after_start[..end_rel].trim().to_string()
        }
        None => String::new(),
    };

    (memory, persona)
}

fn find_header_start(haystack: &str, header: &str) -> Option<usize> {
    if haystack.starts_with(header) {
        return Some(0);
    }
    let prefixed = format!("\n{header}");
    haystack.find(&prefixed).map(|pos| pos + 1)
}

fn extract_section_between(haystack: &str, header: &str, end_anchors: &[&str]) -> String {
    let Some(hdr_pos) = find_header_start(haystack, header) else {
        return String::new();
    };
    let rest = &haystack[hdr_pos + header.len()..];
    let body = rest.strip_prefix('\n').unwrap_or(rest);
    let end_rel = end_anchors
        .iter()
        .filter_map(|anchor| find_header_start(body, anchor))
        .min()
        .unwrap_or(body.len());
    body[..end_rel].trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::{SystemBlock, SystemBlocks};

    #[test]
    fn extracts_memory_and_persona_from_system_json_snapshot() {
        let mut core = zhuye_prompt::LayeredPrompt::compose_core_with_guidance(
            "base prompt",
            "fact-1\nfact-2",
            Some("plan rules"),
        );
        let persona_text = "## Persona\n名字:烛夜\n\n## 用户偏好(从使用中学习,已确认)\n- 使用中文";
        zhuye_prompt::append_persona_section(&mut core, persona_text);
        zhuye_prompt::append_active_mode_section_with_set(
            &mut core,
            zhuye_protocol::PermissionMode::Plan,
            &zhuye_prompt::library().resolve("mock/mock-1"),
        );

        let system_json = serde_json::to_value(SystemBlocks(vec![SystemBlock {
            text: core,
            ephemeral: false,
            cache_control: None,
        }]))
        .unwrap();

        let (mem, persona) = extract_mutable_sections_from_system_json(&system_json);
        assert_eq!(mem, "fact-1\nfact-2");
        assert_eq!(persona, persona_text);
    }

    #[test]
    fn hydrate_accumulates_token_counts_without_u32_overflow() {
        let tid = ThreadId::new();
        let records = vec![
            RolloutRecord::TokenCount {
                turn_id: TurnId::new(),
                usage: zhuye_protocol::TokenUsage {
                    input_tokens: u32::MAX - 10,
                    output_tokens: 10,
                    cached_tokens: 0,
                    cache_write_tokens: 0,
                    total_tokens: u32::MAX,
                },
                cost_usd: None,
                model: None,
                provider: None,
                at: chrono::Utc::now(),
            },
            RolloutRecord::TokenCount {
                turn_id: TurnId::new(),
                usage: zhuye_protocol::TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    cached_tokens: 0,
                    cache_write_tokens: 0,
                    total_tokens: 150,
                },
                cost_usd: None,
                model: None,
                provider: None,
                at: chrono::Utc::now(),
            },
        ];

        let hydrated = SessionLedger::hydrate_from_records(tid, &records);
        assert_eq!(
            hydrated.session_total_tokens_u64,
            u64::from(u32::MAX) + 150,
            "64 位累计总量不得因 u32 饱和而丢失超出部分"
        );

        let cfg =
            AgentConfig::new("mock/m1", ".").with_token_budget(Some(u64::from(u32::MAX) + 100));
        SessionLedger::apply_hydrated_to_config(&hydrated, &cfg, false);
        assert!(
            cfg.session_budget_exceeded(),
            "超过 u32::MAX 的预算上限也应精确判超"
        );
    }
}
