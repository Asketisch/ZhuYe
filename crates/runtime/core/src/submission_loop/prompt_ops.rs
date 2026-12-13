//! 扩展重扫与 Guard 统计查询操作（`/prompt` 模型层控制面已迁至 `smart-prompt` 插件）。

use tokio::sync::mpsc;
use zhuye_protocol::{Event, EventMsg, ExtensionsRescannedEvent, GuardStatsEvent};

use super::SessionShared;

/// v1.x:`Op::RescanExtensions` 的引擎端 —— 运行时重扫扩展目录。
pub(super) async fn handle_rescan_extensions(
    shared: &SessionShared,
    sub_id: String,
    turn_tx: &mpsc::Sender<Event>,
    skills: bool,
    commands: bool,
) {
    // skills / 工具集可能变化 → 原子失效全部前缀缓存面。
    shared.cfg.invalidate_prompt_cache();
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
    let mut commands_rescanned = false;
    if commands {
        let rescanner = shared.cfg.commands_rescanner.read().clone();
        if let Some(rescanner) = rescanner {
            let ws = shared.cfg.current_workspace();
            let count = tokio::task::spawn_blocking(move || rescanner.rescan_commands(&ws))
                .await
                .unwrap_or(0);
            commands_rescanned = true;
            tracing::info!(commands = count, "extensions rescan: commands");
        } else {
            tracing::debug!("extensions rescan: commands requested but no CommandsRescanner wired");
        }
    }
    let ev = Event::new(
        sub_id,
        EventMsg::ExtensionsRescanned(ExtensionsRescannedEvent {
            skills: skills_count,
            commands: commands_rescanned,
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

    #[tokio::test]
    async fn query_guard_stats_emits_disabled_default() {
        let (shared, _state, turn_tx, mut turn_rx, _) = new_harness(".");
        handle_query_guard_stats(&shared, "sub-3".into(), &turn_tx).await;
        let guard_ev = turn_rx.recv().await.expect("GuardStats");
        assert!(matches!(guard_ev.msg, EventMsg::GuardStats(s) if !s.enabled));
    }

    #[tokio::test]
    async fn rescan_extensions_invokes_commands_rescanner_when_requested() {
        struct StubRescanner;
        impl crate::config::CommandsRescanner for StubRescanner {
            fn rescan_commands(&self, _ws: &std::path::Path) -> usize {
                3
            }
        }
        let (shared, _state, turn_tx, mut turn_rx, _) = new_harness(".");
        *shared.cfg.commands_rescanner.write() = Some(std::sync::Arc::new(StubRescanner));
        handle_rescan_extensions(&shared, "sub-cmd".into(), &turn_tx, false, true).await;
        let ev = turn_rx.recv().await.expect("ExtensionsRescanned");
        assert!(matches!(
            ev.msg,
            EventMsg::ExtensionsRescanned(e) if e.commands && e.skills == 0
        ));
    }
}
