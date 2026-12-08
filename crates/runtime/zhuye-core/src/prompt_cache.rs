//! 请求级系统提示词前缀缓存与原子失效协调器（PromptPrefixCache）。
//!
//! 将原本散落在 `model_call/mod.rs`、`session_ops.rs`、`prompt_ops.rs`、
//! `session_io.rs` 与 `plan/coordinator.rs` 的快照新鲜度校验、待办段落拼接、
//! `compact_main_prefix` 清理、`cache_warming` 取消及代际递增收敛为唯一抽象：
//! - 以 [`PrefixKey`]（含 `PermissionMode` 与工具集合指纹）防止权限模式切换
//!   （如 `Auto -> Plan`）或工具增删后继续回放陈旧 `## Active Mode` / 工具列表；
//! - 结构化增删 `## Current Todo List` 段，彻底消除脆弱的 `pos..` 尾截拼接及
//!   待办清空后旧清单残留；
//! - 单一 [`PromptPrefixCache::invalidate`] 原语同时完成停保温、代际 +1、清空
//!   `prompt_snapshot` 与清空 `compact_main_prefix`，消灭部分失效导致的跨组件状态分叉。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;
use zhuye_llm::{SystemBlock, SystemBlocks, ToolSpec};
use zhuye_protocol::PermissionMode;

use crate::cache_warming::CacheWarmingScheduler;
use crate::config::{AgentConfig, CompactPrefixSlot, PromptSnapshotSlot};

const TODO_SECTION_HEADER: &str = "\n\n## Current Todo List\n";
const TODO_SECTION_FOOTER: &str = "\nThis is your own working checklist — keep it up to date with the `TodoWrite` tool, and work through the remaining items.\n";

/// 决定系统提示词前缀字节完全一致的结构化缓存键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixKey {
    pub model: String,
    pub generation: u64,
    pub permission_mode: PermissionMode,
    pub tools_fingerprint: u64,
    pub mutable_memory: String,
    pub mutable_persona: String,
    pub frozen_sections_fingerprint: u64,
}

/// 统一托管前缀代际、Prompt Snapshot、压缩主前缀槽与缓存保温调度器。
#[derive(Clone)]
pub struct PromptPrefixCache {
    generation: Arc<AtomicU64>,
    prompt_snapshot: Arc<RwLock<Option<PromptSnapshotSlot>>>,
    compact_main_prefix: CompactPrefixSlot,
    warming: Arc<CacheWarmingScheduler>,
}

impl PromptPrefixCache {
    /// 从现有共享字段装配前缀缓存句柄（零分配共享同一批 `Arc`）。
    pub fn new(
        generation: Arc<AtomicU64>,
        prompt_snapshot: Arc<RwLock<Option<PromptSnapshotSlot>>>,
        compact_main_prefix: CompactPrefixSlot,
        warming: Arc<CacheWarmingScheduler>,
    ) -> Self {
        Self {
            generation,
            prompt_snapshot,
            compact_main_prefix,
            warming,
        }
    }

    /// 从 [`AgentConfig`] 共享句柄构建 [`PromptPrefixCache`]。
    pub fn from_config(cfg: &AgentConfig) -> Self {
        Self::new(
            Arc::clone(&cfg.cache_generation),
            Arc::clone(&cfg.prompt_snapshot),
            Arc::clone(&cfg.compact_main_prefix),
            Arc::clone(&cfg.cache_warming),
        )
    }

    /// 读取当前缓存代际版本号。
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// 原子失效全部前缀缓存面：取消在飞保温任务、递增代际、清空 `prompt_snapshot` 与 `compact_main_prefix`。
    pub fn invalidate(&self) -> u64 {
        self.warming.cancel_active();
        let next = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.prompt_snapshot.write() = None;
        *self.compact_main_prefix.write() = None;
        next
    }

    /// 计算模型可见工具集合的稳定指纹（覆盖顺序、名称、描述与 JSON schema）。
    pub fn compute_tools_fingerprint(tools: &[ToolSpec]) -> u64 {
        let mut h = DefaultHasher::new();
        tools.len().hash(&mut h);
        for spec in tools {
            match spec {
                ToolSpec::Function {
                    name,
                    description,
                    parameters,
                } => {
                    name.hash(&mut h);
                    description.hash(&mut h);
                    if let Ok(raw) = serde_json::to_string(parameters) {
                        raw.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    /// 尝试命中与 `key` 完整匹配的前缀快照，按最新待办清单与 ephemeral 块组装 `SystemBlocks`。
    pub fn resolve_cached_system(
        &self,
        key: &PrefixKey,
        base_system: &SystemBlocks,
        checklist: Option<&str>,
    ) -> Option<SystemBlocks> {
        let blocks_json = {
            let guard = self.prompt_snapshot.read();
            let snap = guard.as_ref()?;
            if !snapshot_matches_key(snap, key) {
                return None;
            }
            snap.system_json.clone()
        };
        let mut blocks = serde_json::from_value::<SystemBlocks>(blocks_json).ok()?;
        if let Some(first) = blocks.0.first_mut() {
            patch_todo_section(&mut first.text, checklist);
        }
        let current_ephemeral: Vec<SystemBlock> = base_system
            .0
            .iter()
            .filter(|b| b.ephemeral)
            .cloned()
            .collect();
        if !current_ephemeral.is_empty() {
            blocks.0.retain(|b| !b.ephemeral);
            blocks.0.extend(current_ephemeral);
        }
        Some(blocks)
    }

    /// 若当前无有效快照或 `key` 发生漂移，则捕获最新 `system` 并返回待持久化的 JSON 值。
    pub fn capture_if_stale(
        &self,
        key: &PrefixKey,
        system: &SystemBlocks,
    ) -> Option<serde_json::Value> {
        let needs_capture = {
            let guard = self.prompt_snapshot.read();
            guard
                .as_ref()
                .is_none_or(|snap| !snapshot_matches_key(snap, key))
        };
        if !needs_capture {
            return None;
        }
        let system_json = serde_json::to_value(system).unwrap_or(serde_json::Value::Null);
        *self.prompt_snapshot.write() = Some(PromptSnapshotSlot {
            model: key.model.clone(),
            system_json: system_json.clone(),
            generation: key.generation,
            mutable_memory: key.mutable_memory.clone(),
            mutable_persona: key.mutable_persona.clone(),
            permission_mode: Some(key.permission_mode),
            tools_fingerprint: Some(key.tools_fingerprint),
            frozen_sections_fingerprint: Some(key.frozen_sections_fingerprint),
        });
        Some(system_json)
    }
}

/// 检查快照是否与当前请求键兼容（支持旧版恢复快照的通配与模式边界检验）。
fn snapshot_matches_key(snap: &PromptSnapshotSlot, key: &PrefixKey) -> bool {
    if snap.model != key.model
        || snap.generation != key.generation
        || snap.mutable_memory.trim() != key.mutable_memory.trim()
        || snap.mutable_persona.trim() != key.mutable_persona.trim()
    {
        return false;
    }
    let mode_ok = match snap.permission_mode {
        Some(saved_mode) => saved_mode == key.permission_mode,
        None => restored_snapshot_compatible_with_mode(&snap.system_json, key.permission_mode),
    };
    if !mode_ok {
        return false;
    }
    if !snap
        .tools_fingerprint
        .is_none_or(|saved_fp| saved_fp == key.tools_fingerprint)
    {
        return false;
    }
    snap.frozen_sections_fingerprint
        .is_none_or(|saved_fp| saved_fp == key.frozen_sections_fingerprint)
}

/// 当快照来自磁盘旧版 `RolloutRecord::PromptSnapshot`（未单独落盘 `permission_mode` 字段）时，
/// 通过解析其 `## Active Mode` 段落特征，拦截与当前权限模式明显冲突的快照复用。
fn restored_snapshot_compatible_with_mode(
    system_json: &serde_json::Value,
    target_mode: PermissionMode,
) -> bool {
    let Ok(blocks) = serde_json::from_value::<SystemBlocks>(system_json.clone()) else {
        return true;
    };
    let Some(core_text) = blocks.0.first().map(|b| b.text.as_str()) else {
        return true;
    };
    let has_active_mode = core_text.contains("## Active Mode");
    match target_mode {
        PermissionMode::Plan => has_active_mode && !core_text.contains("Ask mode"),
        PermissionMode::Prompt => has_active_mode && core_text.contains("Ask mode"),
        _ => !has_active_mode,
    }
}

/// 结构化替换或移除 core system 文本内的 `## Current Todo List` 段落：
/// 有界定位至固定尾句或下一个一级二级标题，避免 `pos..` 盲删或清空待办后残余陈旧清单。
pub fn patch_todo_section(core_text: &mut String, checklist: Option<&str>) {
    let clean_checklist = checklist.map(str::trim).filter(|s| !s.is_empty());
    let existing_span = core_text.find(TODO_SECTION_HEADER).map(|start| {
        let after_header = &core_text[start + TODO_SECTION_HEADER.len()..];
        let end = if let Some(footer_pos) = after_header.find(TODO_SECTION_FOOTER) {
            start + TODO_SECTION_HEADER.len() + footer_pos + TODO_SECTION_FOOTER.len()
        } else if let Some(next_hdr) = after_header.find("\n\n## ") {
            start + TODO_SECTION_HEADER.len() + next_hdr
        } else {
            core_text.len()
        };
        start..end
    });

    match (existing_span, clean_checklist) {
        (Some(span), Some(items)) => {
            let section = format!("{TODO_SECTION_HEADER}{items}{TODO_SECTION_FOOTER}");
            core_text.replace_range(span, &section);
        }
        (Some(span), None) => {
            core_text.replace_range(span, "");
        }
        (None, Some(items)) => {
            core_text.push_str(TODO_SECTION_HEADER);
            core_text.push_str(items);
            core_text.push_str(TODO_SECTION_FOOTER);
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::RwLock;

    fn make_cache() -> PromptPrefixCache {
        let generation = Arc::new(AtomicU64::new(1));
        let warming = Arc::new(CacheWarmingScheduler::new(
            zhuye_llm::CacheWarmingSettings::default(),
            tokio_util::sync::CancellationToken::new(),
            Arc::clone(&generation),
        ));
        PromptPrefixCache::new(
            generation,
            Arc::new(RwLock::new(None)),
            Arc::new(RwLock::new(None)),
            warming,
        )
    }

    #[test]
    fn mode_and_tool_changes_invalidate_prefix_lookup() {
        let cache = make_cache();
        let tools_a = vec![ToolSpec::Function {
            name: "read".into(),
            description: "read".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let tools_b = vec![
            tools_a[0].clone(),
            ToolSpec::Function {
                name: "PlanWrite".into(),
                description: "write plan".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        ];

        let key_auto = PrefixKey {
            model: "mock/m".into(),
            generation: 1,
            permission_mode: PermissionMode::Auto,
            tools_fingerprint: PromptPrefixCache::compute_tools_fingerprint(&tools_a),
            mutable_memory: String::new(),
            mutable_persona: String::new(),
            frozen_sections_fingerprint: 0,
        };
        let system_auto = SystemBlocks(vec![SystemBlock {
            text: "base system".into(),
            ephemeral: false,
            cache_control: None,
        }]);
        assert!(cache.capture_if_stale(&key_auto, &system_auto).is_some());
        assert!(
            cache
                .resolve_cached_system(&key_auto, &system_auto, None)
                .is_some()
        );

        // 切到 Plan 模式但未手动递增代际时，PrefixKey.permission_mode 仍须立即阻止误命中。
        let key_plan = PrefixKey {
            permission_mode: PermissionMode::Plan,
            ..key_auto.clone()
        };
        assert!(
            cache
                .resolve_cached_system(&key_plan, &system_auto, None)
                .is_none(),
            "Auto -> Plan 权限模式变更后绝不能继续命中旧快照"
        );

        // 工具清单变更后同样必须错失。
        let key_tools_b = PrefixKey {
            tools_fingerprint: PromptPrefixCache::compute_tools_fingerprint(&tools_b),
            ..key_auto.clone()
        };
        assert!(
            cache
                .resolve_cached_system(&key_tools_b, &system_auto, None)
                .is_none()
        );

        // FrozenHeader 插件前缀段指纹变更后，PrefixKey 必须立即使快照失效。
        let key_frozen_changed = PrefixKey {
            frozen_sections_fingerprint: 42,
            ..key_auto
        };
        assert!(
            cache
                .resolve_cached_system(&key_frozen_changed, &system_auto, None)
                .is_none(),
            "FrozenHeader 插件段指纹变更后绝不能继续命中旧快照"
        );

        // invalidate 必须原子递增代际并清空两张前缀槽位。
        *cache.compact_main_prefix.write() = Some((system_auto, tools_a));
        let next_gen = cache.invalidate();
        assert_eq!(next_gen, 2);
        assert!(cache.prompt_snapshot.read().is_none());
        assert!(cache.compact_main_prefix.read().is_none());
    }

    #[test]
    fn patch_todo_section_updates_and_removes_cleanly_preserving_tail() {
        let mut core = format!(
            "base prompt{TODO_SECTION_HEADER}- [ ] old{TODO_SECTION_FOOTER}\n## Tail Section\nkeep"
        );
        patch_todo_section(&mut core, Some("- [x] done"));
        assert!(core.contains("- [x] done"));
        assert!(!core.contains("- [ ] old"));
        assert!(core.contains("## Tail Section\nkeep"));

        // 清空 todo 时完整摘除该段，但保留其后章节。
        patch_todo_section(&mut core, None);
        assert!(!core.contains("Current Todo List"));
        assert!(core.contains("## Tail Section\nkeep"));
    }
}
