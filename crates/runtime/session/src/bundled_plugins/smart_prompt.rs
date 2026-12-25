//! 内嵌 `smart-prompt` 运行时插件（默认开启，可通过 `[plugins].disabled_plugins` 或 `--plugin-profile pure` 关闭）。
//!
//! 将原硬编码在 `core` 的「按模型自适应提示词库、工具描述覆写与 `/prompt` 控制面」整体迁出为插件：
//! 1. **提示词库加载与解析**：扫描配置工作区 / 用户级 `.zhuye/prompts/*.md` 与旧版 `prompts.md`，
//!    叠加内嵌默认层 + 11 厂商层 + 31 变体目录，按 `PromptSelection`（`Default` / `Auto` / `Manual`）解析；
//! 2. **冻结前缀变换**（[`PromptTransform`]）：非自定义 agent 场景下按实时 `model_spec` 与 `PromptSelection`
//!    置换主提示词首段 `system.main`（并在 `Prompt` Ask 模式下同步 `runtime.active-mode-ask`）；
//! 3. **工具规格变换**（[`ToolSpecTransform`]）：对内置工具（`ToolSource::Builtin`）应用当前模型层 `tool.<name>`
//!    描述覆写，保持 MCP / 外部插件工具原描述不受影响；
//! 4. **控制面 `Op` 路由**（[`PluginOpHandler`]）：接管 `Op::PromptCommand`（`List` / `Switch` / `Select` / `SaveDefault`），
//!    写回 `RolloutRecord::PromptSelectionChanged` 并触发宿主的 `invalidate_prompt_cache()`；
//! 5. **只读策略快照**（[`ExtensionSnapshotProvider`] `"smart-prompt"`）：向 `subagent` 暴露
//!    [`ActivePromptPolicySnapshot`]，使子代理模型提示词切换受插件统一门控；
//! 6. **首回合持久化**（[`HookEventKind::UserPromptSubmit`]）：在持久化会话的首条用户输入到达且尚未写回时
//!    记录初始 `PromptSelectionChanged`，对齐恢复回放契约。

use std::any::Any;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use parking_lot::RwLock;
use zhuye_hooks::{Hook, HookDecision, HookError, HookEvent, HookEventKind};
use zhuye_llm::ToolSpec;
use zhuye_plugin::native::{
    ActivePromptPolicySnapshot, ExtensionHostBridge, ExtensionSnapshotProvider,
    PluginContributions, PluginMountContext, PluginOpContext, PluginOpHandler, PromptTransform,
    PromptTransformContext, RuntimePlugin, ToolSpecTransform,
};
use zhuye_prompt::{
    PromptLibrary, PromptResolution, append_active_mode_section_with_set, apply_model_overrides,
    tool_catalog,
};
use zhuye_protocol::{
    ErrorEvent, Event, EventMsg, Op, PermissionMode, PromptAction, PromptListEvent,
    PromptSelection, PromptSwitchedEvent, RolloutRecord,
};
use zhuye_tools::{ToolRegistry, ToolSource};

struct SmartPromptRuntimeState {
    library: Arc<RwLock<Arc<PromptLibrary>>>,
    session_selection: Arc<RwLock<Option<PromptSelection>>>,
    default_selection: Arc<RwLock<PromptSelection>>,
    prompt_dirs: Vec<PathBuf>,
    tools: Arc<ToolRegistry>,
    host: Option<Arc<dyn ExtensionHostBridge>>,
    initial_persisted: AtomicBool,
}

impl SmartPromptRuntimeState {
    fn current_selection(&self) -> PromptSelection {
        self.session_selection
            .read()
            .clone()
            .unwrap_or_else(|| self.default_selection.read().clone())
    }

    fn resolve_for_model(&self, model_spec: &str) -> PromptResolution {
        let sel = self.current_selection();
        self.library.read().resolve_selection(model_spec, &sel)
    }

    fn scan_library(dirs: &[PathBuf]) -> Arc<PromptLibrary> {
        let legacy = zhuye_config::data_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("prompts.md")).ok());
        let dir_refs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        Arc::new(PromptLibrary::scan_dirs(&dir_refs).with_legacy_overrides(legacy.as_deref()))
    }
}

struct SmartPromptTransform {
    state: Arc<SmartPromptRuntimeState>,
}

impl PromptTransform for SmartPromptTransform {
    fn transform_id(&self) -> &str {
        "smart-prompt:system-main"
    }

    fn transform_system_prompt(&self, ctx: &PromptTransformContext<'_>, current: String) -> String {
        if ctx.has_custom_agent_prompt {
            return current;
        }
        let resolved = self.state.resolve_for_model(ctx.model_spec);
        let Some(next_main) = resolved.set.get("system.main") else {
            return current;
        };
        let mut out = if !ctx.base_main_prompt.is_empty()
            && let Some(rest) = current.strip_prefix(ctx.base_main_prompt)
        {
            // 修复原因/依据：不同模型层的 `system.main` 末尾换行数可能与基础默认层相差 1 个 `\n`；
            // 统一规范化主体与 `## Product` / `## Memory` 之间的双换行边界，避免拼接错位。
            let next_trimmed = next_main.trim_end_matches('\n');
            let rest_trimmed = rest.trim_start_matches('\n');
            if rest_trimmed.is_empty() {
                next_trimmed.to_string()
            } else {
                format!("{next_trimmed}\n\n{rest_trimmed}")
            }
        } else {
            current
        };

        // 若模型层覆写了 `runtime.active-mode-ask`，先剔除旧的 `## Active Mode` 段再写入，避免重复段落。
        if ctx.permission_mode == PermissionMode::Prompt
            && resolved.set.contains("runtime.active-mode-ask")
        {
            out = strip_active_mode_section(&out);
            append_active_mode_section_with_set(&mut out, PermissionMode::Prompt, &resolved.set);
        }
        out
    }
}

/// 移除已有 `## Active Mode` 段落（截至下一个二级标题、插件注释锚点或文本末尾）。
fn strip_active_mode_section(text: &str) -> String {
    let marker = "## Active Mode\n";
    let start = if text.starts_with(marker) {
        Some(0)
    } else {
        text.find("\n\n## Active Mode\n").map(|i| i + 2)
    };
    let Some(start) = start else {
        return text.to_string();
    };
    let body_start = start + marker.len();
    let rest = &text[body_start..];
    let end = rest
        .find("\n\n## ")
        .into_iter()
        .chain(rest.find("\n\n<!-- plugin-section:"))
        .min()
        .map_or(text.len(), |rel| body_start + rel + 2);
    let prefix = text[..start].trim_end_matches('\n');
    let suffix = text[end..].trim_start_matches('\n');
    match (prefix.is_empty(), suffix.is_empty()) {
        (true, true) => String::new(),
        (true, false) => suffix.to_string(),
        (false, true) => prefix.to_string(),
        (false, false) => format!("{prefix}\n\n{suffix}"),
    }
}

struct SmartToolSpecTransform {
    state: Arc<SmartPromptRuntimeState>,
}

impl ToolSpecTransform for SmartToolSpecTransform {
    fn transform_id(&self) -> &str {
        "smart-prompt:tool-specs"
    }

    fn transform_tool_specs(&self, model_spec: &str, mut specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
        let resolved = self.state.resolve_for_model(model_spec);
        for spec in &mut specs {
            let ToolSpec::Function { name, .. } = &*spec;
            if self.state.tools.source_of(name) == Some(ToolSource::Builtin) {
                apply_model_overrides(std::slice::from_mut(spec), &resolved.set);
            }
        }
        specs
    }
}

struct SmartPromptOpHandler {
    state: Arc<SmartPromptRuntimeState>,
}

#[async_trait]
impl PluginOpHandler for SmartPromptOpHandler {
    fn handler_id(&self) -> &str {
        "smart-prompt:op-handler"
    }

    fn op_kinds(&self) -> &[&'static str] {
        &["prompt_command"]
    }

    async fn handle_op(&self, op: &Op, ctx: &PluginOpContext) -> Result<(), String> {
        let Op::PromptCommand { action } = op else {
            return Ok(());
        };
        let current_model = ctx.host.current_model();
        match action {
            PromptAction::List => {
                let lib = self.state.library.read().clone();
                let resolved = self.state.resolve_for_model(&current_model);
                let ev = Event::new(
                    &ctx.sub_id,
                    EventMsg::PromptList(PromptListEvent {
                        available: lib.available_layers(),
                        current_spec: current_model,
                        active_layers: resolved.set.layers,
                        selection: self.state.current_selection(),
                        profile: resolved.profile,
                        fallback_reason: resolved.fallback_reason,
                        groups: tool_catalog(),
                    }),
                );
                ctx.host.emit_turn_and_session(&ctx.turn_tx, ev).await;
            }
            PromptAction::Switch { layer } => {
                ctx.host.invalidate_prompt_cache();
                let mut dirs = self.state.prompt_dirs.clone();
                if dirs.is_empty() {
                    dirs = ctx.host.prompt_dirs();
                }
                let lib = SmartPromptRuntimeState::scan_library(&dirs);
                *self.state.library.write() = lib;
                let resolved = self.state.resolve_for_model(&current_model);
                tracing::info!(
                    dirs = dirs.len(),
                    layers = ?resolved.set.layers,
                    "/prompt: smart-prompt library rescanned"
                );
                let ev = Event::new(
                    &ctx.sub_id,
                    EventMsg::PromptSwitched(PromptSwitchedEvent {
                        action: layer.clone().unwrap_or_else(|| "reload".into()),
                        active_layers: resolved.set.layers,
                        selection: self.state.current_selection(),
                        profile: resolved.profile,
                        fallback_reason: resolved.fallback_reason,
                    }),
                );
                ctx.host.emit_turn_and_session(&ctx.turn_tx, ev).await;
            }
            PromptAction::Select { selection } => {
                let missing = match selection {
                    Some(PromptSelection::Manual { profile }) => !self
                        .state
                        .library
                        .read()
                        .available_layers()
                        .contains(profile),
                    _ => false,
                };
                let persist_error = if !missing && ctx.has_persisted_session {
                    if let Some(recorder) = ctx.host.recorder() {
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
                    EventMsg::Error(ErrorEvent {
                        code: "PROMPT_PROFILE_NOT_FOUND".into(),
                        message: "提示词方案不存在".into(),
                        details: None,
                    })
                } else if let Some(error) = persist_error {
                    EventMsg::Error(ErrorEvent {
                        code: "PROMPT_PERSIST_FAILED".into(),
                        message: format!("无法保存提示词选择: {error}"),
                        details: None,
                    })
                } else {
                    *self.state.session_selection.write() = selection.clone();
                    self.state.initial_persisted.store(true, Ordering::Release);
                    ctx.host.invalidate_prompt_cache();
                    let resolved = self.state.resolve_for_model(&current_model);
                    EventMsg::PromptSwitched(PromptSwitchedEvent {
                        action: "select".into(),
                        active_layers: resolved.set.layers,
                        selection: self.state.current_selection(),
                        profile: resolved.profile,
                        fallback_reason: resolved.fallback_reason,
                    })
                };
                ctx.host
                    .emit_turn_and_session(&ctx.turn_tx, Event::new(&ctx.sub_id, msg))
                    .await;
            }
            PromptAction::SaveDefault { selection } => {
                let missing = match selection {
                    PromptSelection::Manual { profile } => !self
                        .state
                        .library
                        .read()
                        .available_layers()
                        .contains(profile),
                    _ => false,
                };
                let result = if missing {
                    Err("提示词方案不存在".to_string())
                } else if let Some(path) = zhuye_config::default_config_path() {
                    zhuye_config::save_prompt_selection(&path, selection)
                        .map_err(|error| error.to_string())
                } else {
                    Err("无法定位配置文件".to_string())
                };
                let msg = match result {
                    Ok(()) => {
                        *self.state.default_selection.write() = selection.clone();
                        *self.state.session_selection.write() = None;
                        self.state.initial_persisted.store(true, Ordering::Release);
                        ctx.host.invalidate_prompt_cache();
                        if ctx.has_persisted_session
                            && let Some(recorder) = ctx.host.recorder()
                            && let Err(error) = recorder
                                .record(RolloutRecord::PromptSelectionChanged { selection: None })
                                .await
                        {
                            tracing::warn!(%error, "无法保存提示词会话状态");
                        }
                        let resolved = self.state.resolve_for_model(&current_model);
                        EventMsg::PromptSwitched(PromptSwitchedEvent {
                            action: "save_default".into(),
                            active_layers: resolved.set.layers,
                            selection: self.state.current_selection(),
                            profile: resolved.profile,
                            fallback_reason: resolved.fallback_reason,
                        })
                    }
                    Err(message) => EventMsg::Error(ErrorEvent {
                        code: "PROMPT_SAVE_FAILED".into(),
                        message,
                        details: None,
                    }),
                };
                ctx.host
                    .emit_turn_and_session(&ctx.turn_tx, Event::new(&ctx.sub_id, msg))
                    .await;
            }
        }
        Ok(())
    }
}

struct SmartPromptSnapshotProvider {
    state: Arc<SmartPromptRuntimeState>,
}

impl ExtensionSnapshotProvider for SmartPromptSnapshotProvider {
    fn extension_id(&self) -> &str {
        "smart-prompt"
    }

    fn snapshot_any(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        let snap = ActivePromptPolicySnapshot {
            library: self.state.library.read().clone(),
            selection: self.state.current_selection(),
        };
        Some(Arc::new(snap) as Arc<dyn Any + Send + Sync>)
    }

    fn snapshot_json(&self) -> Option<serde_json::Value> {
        let lib = self.state.library.read().clone();
        let selection = self.state.current_selection();
        Some(serde_json::json!({
            "selection": selection,
            "available": lib.available_layers(),
        }))
    }
}

struct SmartPromptSessionHook {
    state: Arc<SmartPromptRuntimeState>,
}

#[async_trait]
impl Hook for SmartPromptSessionHook {
    fn name(&self) -> &str {
        "smart-prompt:session-sync"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::UserPromptSubmit]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        if matches!(event, HookEvent::UserPromptSubmit { .. })
            && let Some(host) = &self.state.host
            && host.has_persisted_session()
            && !self.state.initial_persisted.swap(true, Ordering::AcqRel)
            && let Some(recorder) = host.recorder()
        {
            let selection = self.state.session_selection.read().clone();
            let _ = recorder
                .record(RolloutRecord::PromptSelectionChanged { selection })
                .await;
        }
        Ok(HookDecision::Allow)
    }
}

/// 内嵌 `smart-prompt` 运行时插件（默认启用）。
#[derive(Default)]
pub struct SmartPromptPlugin {
    default_selection: PromptSelection,
    initial_selection: Option<PromptSelection>,
}

impl SmartPromptPlugin {
    /// 创建 `smart-prompt` 插件实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入来自全局配置 `[prompts]` 段的默认提示词选择策略。
    pub fn with_default_selection(mut self, selection: PromptSelection) -> Self {
        self.default_selection = selection;
        self
    }

    /// 注入会话启动/恢复期显式指定的初始提示词选择策略。
    pub fn with_initial_selection(mut self, selection: Option<PromptSelection>) -> Self {
        self.initial_selection = selection;
        self
    }
}

#[async_trait]
impl RuntimePlugin for SmartPromptPlugin {
    fn name(&self) -> &str {
        "smart-prompt"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        serde_json::to_string(&self.default_selection)
            .unwrap_or_default()
            .hash(&mut h);
        serde_json::to_string(&self.initial_selection)
            .unwrap_or_default()
            .hash(&mut h);
        h.finish()
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut prompt_dirs = ctx.extra_prompt_dirs.clone();
        if prompt_dirs.is_empty()
            && let Some(host) = &ctx.host_bridge
        {
            prompt_dirs = host.prompt_dirs();
        }
        let library = SmartPromptRuntimeState::scan_library(&prompt_dirs);

        let config_default = ctx
            .config
            .get("selection")
            .and_then(|v| serde_json::from_value::<PromptSelection>(v.clone()).ok())
            .unwrap_or_else(|| self.default_selection.clone());

        let initial_selection = ctx
            .initial_prompt_selection
            .clone()
            .or_else(|| self.initial_selection.clone());

        let state = Arc::new(SmartPromptRuntimeState {
            library: Arc::new(RwLock::new(library)),
            session_selection: Arc::new(RwLock::new(initial_selection)),
            default_selection: Arc::new(RwLock::new(config_default)),
            prompt_dirs,
            tools: ctx.tools,
            host: ctx.host_bridge.clone(),
            initial_persisted: AtomicBool::new(false),
        });
        // 修复原因/依据:挂载时不再无条件失效前缀缓存。此前 mount 一进来就
        // `invalidate_prompt_cache()`,会把 `--resume` 刚从 rollout 恢复的
        // PromptSnapshot 清空,恢复会话首轮模型调用便重新捕获并多写一条
        // `prompt_snapshot` 记录,与已发布版本产生 rollout 序列语义漂移
        // (2026-12-13 nightly published differential 的 crash_resume 首现)。
        // 快照新鲜度已由 model_call 每请求的 `capture_if_stale` /
        // `snapshot_matches_key` 按键(模型/代际/权限模式/工具指纹/可变段)
        // 校验兜底:选择或提示词库真漂移时自然重捕获,挂载无需整体失效;
        // 真正的选择变更路径(`/prompt switch|select|save-default`)各自显式失效。

        Ok(PluginContributions {
            hooks: vec![Arc::new(SmartPromptSessionHook {
                state: Arc::clone(&state),
            })],
            prompt_transforms: vec![Arc::new(SmartPromptTransform {
                state: Arc::clone(&state),
            })],
            tool_spec_transforms: vec![Arc::new(SmartToolSpecTransform {
                state: Arc::clone(&state),
            })],
            op_handlers: vec![Arc::new(SmartPromptOpHandler {
                state: Arc::clone(&state),
            })],
            state_snapshots: vec![Arc::new(SmartPromptSnapshotProvider { state })],
            ..Default::default()
        })
    }
}
