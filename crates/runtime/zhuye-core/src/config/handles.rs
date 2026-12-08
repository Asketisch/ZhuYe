//! 图节点按职责收窄后的 scoped 上下文句柄。
//!
//! 将原本整颗 [`AgentConfig`](crate::config::AgentConfig)（65+ 字段）拆分为三组
//! 只读/受控共享句柄注入 [`NodeContext`](crate::submission_loop::NodeContext)：
//! - [`NodeRuntimeEnv`] —— 工作区、权限模式、提示词库、来源治理与预算策略；
//! - [`CompactionHandles`] —— 手动压缩标志、焦点指示、rapid-refill 熔断守卫与模型步号；
//! - [`CacheHandles`] —— Prompt 缓存代际、保温调度器、Prompt Snapshot 与上下文 token 观测槽。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use zhuye_protocol::{PermissionMode, PromptSelection};

use super::agent::{AgentConfig, CompactPrefixSlot, PromptSnapshotSlot};

/// 解析外置提示词库的单源实现（[`AgentConfig`] 与 [`NodeRuntimeEnv`] 共用）。
pub(crate) fn resolve_prompt_with(
    library: &RwLock<Arc<zhuye_prompt::PromptLibrary>>,
    selection: &RwLock<Option<PromptSelection>>,
    default_selection: &RwLock<PromptSelection>,
    spec: &str,
) -> zhuye_prompt::PromptResolution {
    let resolved_selection = selection
        .read()
        .clone()
        .unwrap_or_else(|| default_selection.read().clone());
    library.read().resolve_selection(spec, &resolved_selection)
}

/// 按归一化最长前缀规则匹配上下文窗口覆盖表（[`AgentConfig`] 与 [`NodeRuntimeEnv`] 共用）。
pub(crate) fn lookup_context_window_override(
    map: &HashMap<String, u32>,
    model_spec: &str,
) -> Option<u32> {
    let key = zhuye_llm::normalize_model_spec(model_spec);
    if key.is_empty() {
        return None;
    }
    // 修复原因/依据(L88):此前使用双向 `k.starts_with(&key) || key.starts_with(k)` 且未
    // 归一化映射键、未按最长前缀优先,同组下短前缀 `"gpt-4"` 与具体名或混合大小写键可能
    // 错位覆盖。改为先归一化键精确匹配,再按"输入以归一化键为前缀"取最长键(同长按字典序确定性平手)。
    if let Some(v) = map.get(&key) {
        return Some(*v);
    }
    if let Some((_, v)) = map
        .iter()
        .filter(|(k, _)| zhuye_llm::normalize_model_spec(k) == key)
        .min_by(|(ka, _), (kb, _)| ka.cmp(kb))
    {
        return Some(*v);
    }
    map.iter()
        .filter_map(|(k, v)| {
            let norm = zhuye_llm::normalize_model_spec(k);
            (!norm.is_empty() && key.starts_with(&norm)).then_some((norm, *v))
        })
        .max_by(|(ka, _), (kb, _)| ka.len().cmp(&kb.len()).then_with(|| kb.cmp(ka)))
        .map(|(_, v)| v)
}

/// 图节点可见的运行时环境与策略只读/受控视图（不暴露会话启停、审批总闸等外层配置）。
#[derive(Clone)]
pub struct NodeRuntimeEnv {
    pub workspace: Arc<RwLock<PathBuf>>,
    pub permission_mode: Arc<RwLock<PermissionMode>>,
    pub prompt_library: Arc<RwLock<Arc<zhuye_prompt::PromptLibrary>>>,
    pub prompt_selection: Arc<RwLock<Option<PromptSelection>>>,
    pub prompt_default: Arc<RwLock<PromptSelection>>,
    pub dynamic_context: bool,
    pub tool_defer_enabled: bool,
    pub deferred_dir_announced: Arc<Mutex<Option<u64>>>,
    pub provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode,
    pub provenance_tracker: Arc<zhuye_tools::sanitize::provenance::TaintTracker>,
    pub prompt_guard: Option<Arc<zhuye_sanitize::prompt_guard::PromptGuard>>,
    pub result_budget: Option<Arc<zhuye_tools::result_budget::ResultBudget>>,
    pub context_window_overrides: Arc<RwLock<HashMap<String, u32>>>,
    pub plugin_prompt_sections: Arc<RwLock<Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>>>>,
    pub plugin_traffic_transforms:
        Arc<RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>>,
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
}

impl NodeRuntimeEnv {
    /// 从会话级 [`AgentConfig`] 提取节点运行所需的最小环境句柄集。
    pub fn from_config(cfg: &AgentConfig) -> Self {
        Self {
            workspace: Arc::clone(&cfg.workspace),
            permission_mode: Arc::clone(&cfg.permission_mode),
            prompt_library: Arc::clone(&cfg.prompt_library),
            prompt_selection: Arc::clone(&cfg.prompt_selection),
            prompt_default: Arc::clone(&cfg.prompt_default),
            dynamic_context: cfg.dynamic_context,
            tool_defer_enabled: cfg.tool_defer_enabled,
            deferred_dir_announced: Arc::clone(&cfg.deferred_dir_announced),
            provenance_mode: cfg.provenance_mode,
            provenance_tracker: Arc::clone(&cfg.provenance_tracker),
            prompt_guard: cfg.prompt_guard.clone(),
            result_budget: cfg.result_budget.clone(),
            context_window_overrides: Arc::clone(&cfg.context_window_overrides),
            plugin_prompt_sections: Arc::clone(&cfg.plugin_prompt_sections),
            plugin_traffic_transforms: Arc::clone(&cfg.plugin_traffic_transforms),
            audit_log: cfg.audit_log.clone(),
        }
    }

    /// 当前工作区根路径快照。
    pub fn current_workspace(&self) -> PathBuf {
        self.workspace.read().clone()
    }

    /// 当前会话权限模式快照。
    pub fn permission_mode(&self) -> PermissionMode {
        *self.permission_mode.read()
    }

    /// 解析当前生效的提示词选择方案。
    pub fn current_prompt_selection(&self) -> PromptSelection {
        self.prompt_selection
            .read()
            .clone()
            .unwrap_or_else(|| self.prompt_default.read().clone())
    }

    /// 按模型 spec 解析外置提示词库，并与当前会话 [`PromptSelection`] 对齐。
    pub fn resolve_prompt(&self, spec: &str) -> zhuye_prompt::PromptResolution {
        resolve_prompt_with(
            &self.prompt_library,
            &self.prompt_selection,
            &self.prompt_default,
            spec,
        )
    }

    /// 按归一化最长前缀规则查找模型的自定义上下文窗口覆盖值。
    pub fn context_window_override_for(&self, model_spec: &str) -> Option<u32> {
        let map = self.context_window_overrides.read();
        lookup_context_window_override(&map, model_spec)
    }
}

/// 压缩与快速回填（rapid-refill）熔断相关共享句柄。
#[derive(Clone)]
pub struct CompactionHandles {
    pub force_compact_next: Arc<RwLock<bool>>,
    pub compact_focus: Arc<RwLock<Option<String>>>,
    pub compact_refill: Arc<Mutex<zhuye_compact::RapidRefillGuard>>,
    pub compact_main_prefix: CompactPrefixSlot,
    pub model_step_counter: Arc<AtomicU64>,
}

impl CompactionHandles {
    /// 从 [`AgentConfig`] 共享引用构建压缩子句柄。
    pub fn from_config(cfg: &AgentConfig) -> Self {
        Self {
            force_compact_next: Arc::clone(&cfg.force_compact_next),
            compact_focus: Arc::clone(&cfg.compact_focus),
            compact_refill: Arc::clone(&cfg.compact_refill),
            compact_main_prefix: Arc::clone(&cfg.compact_main_prefix),
            model_step_counter: Arc::clone(&cfg.model_step_counter),
        }
    }

    /// 一次性取出 `/compact <焦点指示>` 附加文本。
    pub fn take_compact_focus(&self) -> Option<String> {
        self.compact_focus.write().take()
    }
}

/// Prompt 缓存代际、Prompt Snapshot 与 cache warming 子句柄。
#[derive(Clone)]
pub struct CacheHandles {
    pub generation: Arc<AtomicU64>,
    pub prompt_snapshot: Arc<RwLock<Option<PromptSnapshotSlot>>>,
    pub warming: Arc<crate::cache_warming::CacheWarmingScheduler>,
    pub last_context_tokens: Arc<RwLock<Option<u32>>>,
    pub prefix_cache: crate::prompt_cache::PromptPrefixCache,
}

impl CacheHandles {
    /// 从 [`AgentConfig`] 提取缓存与快照子句柄。
    pub fn from_config(cfg: &AgentConfig) -> Self {
        Self {
            generation: Arc::clone(&cfg.cache_generation),
            prompt_snapshot: Arc::clone(&cfg.prompt_snapshot),
            warming: Arc::clone(&cfg.cache_warming),
            last_context_tokens: Arc::clone(&cfg.last_context_tokens),
            prefix_cache: crate::prompt_cache::PromptPrefixCache::from_config(cfg),
        }
    }

    /// 读取当前缓存代际版本号。
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// 递增缓存代际并原子失效全部前缀缓存面（保温取消 + 清空快照与压缩前缀）。
    pub fn bump_generation(&self) {
        self.invalidate();
    }

    /// 原子失效全部前缀缓存面。
    pub fn invalidate(&self) -> u64 {
        self.prefix_cache.invalidate()
    }
}
