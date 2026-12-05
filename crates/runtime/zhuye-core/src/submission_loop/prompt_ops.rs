//! 提示词库、扩展重扫与 Guard 统计查询操作。

use std::sync::Arc;

use tokio::sync::mpsc;
use zhuye_protocol::{Event, EventMsg, ExtensionsRescannedEvent, GuardStatsEvent, RolloutRecord};

use super::{LoopState, SessionShared};

/// v1.6.1:`/prompt` slash 的引擎端。
///
/// 两个动作都不开 turn —— 应答事件经 per-submission 通道 + 会话扇出双路送达
/// (与 SubagentStatus 同款),再靠 `SubmissionClosed` 收尾。
pub(super) async fn handle_prompt_command(
    shared: &SessionShared,
    state: &LoopState,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    action: zhuye_protocol::PromptAction,
) {
    use zhuye_protocol::{PromptAction, PromptListEvent, PromptSwitchedEvent};
    match action {
        PromptAction::List => {
            let lib = shared.cfg.prompt_library.read().clone();
            let resolved = shared.cfg.resolve_prompt(&shared.cfg.current_model());
            let ev = Event::new(
                sub_id,
                EventMsg::PromptList(PromptListEvent {
                    available: lib.available_layers(),
                    current_spec: shared.cfg.current_model(),
                    active_layers: resolved.set.layers,
                    selection: shared.cfg.current_prompt_selection(),
                    profile: resolved.profile,
                    fallback_reason: resolved.fallback_reason,
                    groups: zhuye_prompt::tool_catalog(),
                }),
            );
            shared.emit_both(turn_tx, ev).await;
        }
        PromptAction::Switch { layer } => {
            // v1.x 保温:提示词库切换改写 system prompt →
            // 取消在飞保温 + bump 代际。
            shared.cfg.cache_warming.cancel_active();
            shared.cfg.bump_cache_generation();
            // layer 槽位当前固定走全量重扫;预留未来聚焦切换。
            let dirs = shared
                .cfg
                .m4
                .as_ref()
                .map_or_else(Vec::new, |m| m.prompt_dirs.clone());
            let dir_refs: Vec<&std::path::Path> = dirs.iter().map(|p| p.as_path()).collect();
            let legacy = zhuye_config::data_dir()
                .and_then(|dir| std::fs::read_to_string(dir.join("prompts.md")).ok());
            let lib = zhuye_prompt::PromptLibrary::scan_dirs(&dir_refs)
                .with_legacy_overrides(legacy.as_deref());
            *shared.cfg.prompt_library.write() = Arc::new(lib);
            let resolved = shared.cfg.resolve_prompt(&shared.cfg.current_model());
            tracing::info!(
                dirs = dirs.len(),
                layers = ?resolved.set.layers,
                "/prompt: prompt library rescanned"
            );
            let ev = Event::new(
                sub_id,
                EventMsg::PromptSwitched(PromptSwitchedEvent {
                    action: layer.unwrap_or_else(|| "reload".into()),
                    active_layers: resolved.set.layers,
                    selection: shared.cfg.current_prompt_selection(),
                    profile: resolved.profile,
                    fallback_reason: resolved.fallback_reason,
                }),
            );
            shared.emit_both(turn_tx, ev).await;
        }
        PromptAction::Select { selection } => {
            let missing = match &selection {
                Some(zhuye_protocol::PromptSelection::Manual { profile }) => !shared
                    .cfg
                    .prompt_library
                    .read()
                    .available_layers()
                    .contains(profile),
                _ => false,
            };
            let persist_error = if !missing && shared.has_persisted_session(state) {
                if let Some(recorder) = shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone()) {
                    recorder
                        .record(RolloutRecord::PromptSelectionChanged {
                            selection: selection.clone(),
                        })
                        .await
                        .err()
                } else {
                    None
                }
            } else {
                None
            };
            let msg = if missing {
                EventMsg::Error(zhuye_protocol::ErrorEvent {
                    code: "PROMPT_PROFILE_NOT_FOUND".into(),
                    message: "提示词方案不存在".into(),
                    details: None,
                })
            } else if let Some(error) = persist_error {
                EventMsg::Error(zhuye_protocol::ErrorEvent {
                    code: "PROMPT_PERSIST_FAILED".into(),
                    message: format!("无法保存提示词选择: {error}"),
                    details: None,
                })
            } else {
                *shared.cfg.prompt_selection.write() = selection;
                // 修复原因/依据(L86):切换会话提示词方案改变了系统前缀字节,必须立即
                // 停掉在飞缓存保温并 bump 代际、清空 prompt_snapshot,否则旧方案保温重放/快照复用会读陈旧系统块。
                shared.cfg.cache_warming.cancel_active();
                shared.cfg.bump_cache_generation();
                *shared.cfg.prompt_snapshot.write() = None;
                let resolved = shared.cfg.resolve_prompt(&shared.cfg.current_model());
                EventMsg::PromptSwitched(PromptSwitchedEvent {
                    action: "select".into(),
                    active_layers: resolved.set.layers,
                    selection: shared.cfg.current_prompt_selection(),
                    profile: resolved.profile,
                    fallback_reason: resolved.fallback_reason,
                })
            };
            shared.emit_both(turn_tx, Event::new(sub_id, msg)).await;
        }
        PromptAction::SaveDefault { selection } => {
            let missing = match &selection {
                zhuye_protocol::PromptSelection::Manual { profile } => !shared
                    .cfg
                    .prompt_library
                    .read()
                    .available_layers()
                    .contains(profile),
                _ => false,
            };
            let result = if missing {
                Err("提示词方案不存在".to_string())
            } else if let Some(path) = zhuye_config::default_config_path() {
                zhuye_config::save_prompt_selection(&path, &selection)
                    .map_err(|error| error.to_string())
            } else {
                Err("无法定位配置文件".to_string())
            };
            let msg = match result {
                Ok(()) => {
                    *shared.cfg.prompt_default.write() = selection;
                    *shared.cfg.prompt_selection.write() = None;
                    // 修复原因/依据(L86):保存默认方案同样改变生效提示词,同步失效保温与快照。
                    shared.cfg.cache_warming.cancel_active();
                    shared.cfg.bump_cache_generation();
                    *shared.cfg.prompt_snapshot.write() = None;
                    if shared.has_persisted_session(state)
                        && let Some(recorder) =
                            shared.cfg.m4.as_ref().and_then(|m| m.recorder.clone())
                        && let Err(error) = recorder
                            .record(RolloutRecord::PromptSelectionChanged { selection: None })
                            .await
                    {
                        tracing::warn!(%error, "无法保存提示词会话状态");
                    }
                    let resolved = shared.cfg.resolve_prompt(&shared.cfg.current_model());
                    EventMsg::PromptSwitched(PromptSwitchedEvent {
                        action: "save_default".into(),
                        active_layers: resolved.set.layers,
                        selection: shared.cfg.current_prompt_selection(),
                        profile: resolved.profile,
                        fallback_reason: resolved.fallback_reason,
                    })
                }
                Err(message) => EventMsg::Error(zhuye_protocol::ErrorEvent {
                    code: "PROMPT_SAVE_FAILED".into(),
                    message,
                    details: None,
                }),
            };
            shared.emit_both(turn_tx, Event::new(sub_id, msg)).await;
        }
    }
}

/// v1.x:`Op::RescanExtensions` 的引擎端 —— 运行时重扫扩展目录。
pub(super) async fn handle_rescan_extensions(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    skills: bool,
    commands: bool,
) {
    // v1.x 保温:skills / 工具集可能变化 → 取消在飞保温 + bump 代际。
    shared.cfg.cache_warming.cancel_active();
    shared.cfg.bump_cache_generation();
    let mut skills_count = 0usize;
    if skills && let Some(m4) = shared.cfg.m4.as_ref() {
        // 目录序与 bootstrap 同源(M4Deps.skill_dirs,core 不反推目录);
        // 空序 = rescan 仅保插件型不变。
        let dir_refs: Vec<&std::path::Path> = m4.skill_dirs.iter().map(|p| p.as_path()).collect();
        skills_count = m4.skills.rescan(&dir_refs);
        // bundled 与 bootstrap 同口径:配置开启时补挂(否则 rescan 替换文件型后
        // 内置包整体丢失;merge_bundled 幂等,同名以文件目录扫描结果优先)。
        if m4.bundled_skills {
            zhuye_skills::merge_bundled(&m4.skills);
            skills_count = m4.skills.names().len();
        }
        tracing::info!(skills = skills_count, "extensions rescan: skills");
    }
    if commands {
        tracing::info!("extensions rescan: commands 索引运行时重扫尚未接线(正文实时读盘)");
    }
    let ev = Event::new(
        sub_id,
        EventMsg::ExtensionsRescanned(ExtensionsRescannedEvent {
            skills: skills_count,
            commands: false,
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

/// F01:`Op::QueryGuardStats` 的引擎端 —— prompt_guard 裁决统计快照。
pub(super) async fn handle_query_guard_stats(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
) {
    let ev = Event::new(
        sub_id,
        EventMsg::GuardStats(match shared.tools.guard_stats_snapshot() {
            Some(s) => GuardStatsEvent {
                enabled: true,
                definitions_blocked: s.definitions_blocked,
                definitions_reviewed: s.definitions_reviewed,
                outputs_blocked: s.outputs_blocked,
                outputs_reviewed: s.outputs_reviewed,
            },
            None => GuardStatsEvent::default(),
        }),
    );
    shared.emit_both(turn_tx, ev).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submission_loop::test_support::new_harness;
    use zhuye_protocol::{PromptAction, PromptSelection};

    #[tokio::test]
    async fn prompt_command_list_and_unknown_profile_emit_expected_events() {
        let (shared, state, turn_tx, mut turn_rx, _) = new_harness(".");
        handle_prompt_command(
            &shared,
            &state,
            "sub-1".into(),
            &turn_tx,
            PromptAction::List,
        )
        .await;
        let ev = turn_rx.recv().await.expect("PromptList");
        assert!(matches!(ev.msg, EventMsg::PromptList(_)));

        handle_prompt_command(
            &shared,
            &state,
            "sub-2".into(),
            &turn_tx,
            PromptAction::Select {
                selection: Some(PromptSelection::Manual {
                    profile: "non-existent-layer".into(),
                }),
            },
        )
        .await;
        let err = turn_rx.recv().await.expect("ErrorEvent");
        assert!(matches!(
            err.msg,
            EventMsg::Error(e) if e.code == "PROMPT_PROFILE_NOT_FOUND"
        ));

        handle_query_guard_stats(&shared, "sub-3".into(), &turn_tx).await;
        let guard_ev = turn_rx.recv().await.expect("GuardStats");
        assert!(matches!(guard_ev.msg, EventMsg::GuardStats(s) if !s.enabled));
    }
}
