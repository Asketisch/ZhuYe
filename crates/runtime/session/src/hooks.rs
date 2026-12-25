//! 共享 `HookEngine` 构造与核心保护/上下文注入钩子。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use zhuye_config::ZhuyeConfig;
use zhuye_core::AgentThread;
use zhuye_hooks::builtins::build_read_before_edit;
use zhuye_hooks::{
    Hook, HookContext, HookDecision, HookEngine, HookError, HookEvent, HookEventKind, SystemMessage,
};
use zhuye_protocol::ThreadId;

/// 单文件 `AGENTS.md` 注入字符上限。
#[doc(hidden)]
pub const AGENTS_MD_MAX_CHARS: usize = 32 * 1024;

/// 读取单个 `AGENTS.md` 文件并加来源标注；超长截断。
#[doc(hidden)]
pub fn read_capped(path: &Path) -> Option<String> {
    use std::io::Read;
    // 修复原因/依据：原 read_to_string 无上限读取可能被超大 AGENTS.md 耗尽内存；
    // 按最大字符数的 UTF-8 最坏 4 字节/字符 + 1 字节哨兵做有界读取，并在截断时回退到合法 UTF-8 边界。
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let byte_cap = AGENTS_MD_MAX_CHARS.saturating_mul(4).saturating_add(1);
    let mut buf = Vec::new();
    file.take(byte_cap as u64).read_to_end(&mut buf).ok()?;
    let byte_truncated = buf.len() >= byte_cap;
    if byte_truncated {
        buf.truncate(byte_cap - 1);
    }
    let raw_owned = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(err) if byte_truncated && err.utf8_error().error_len().is_none() => {
            let valid_up_to = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid_up_to);
            String::from_utf8(bytes).ok()?
        }
        Err(_) => return None,
    };
    let raw = raw_owned.trim();
    if raw.is_empty() {
        return None;
    }
    let mut out = format!("Source: {}\n\n", path.display());
    if byte_truncated || raw.chars().count() > AGENTS_MD_MAX_CHARS {
        out.push_str(&raw.chars().take(AGENTS_MD_MAX_CHARS).collect::<String>());
        out.push_str("\n\n[AGENTS.md 超长已截断,完整内容请用 read 工具查看该文件]");
    } else {
        out.push_str(raw);
    }
    Some(out)
}

/// 合并用户级（`<data_dir>/AGENTS.md`）与项目级（`<workspace>/AGENTS.md`）。
#[doc(hidden)]
pub fn read_agents_md_merged(workspace: &Path, user_data_dir: Option<PathBuf>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(dir) = user_data_dir
        && let Some(text) = read_capped(&dir.join("AGENTS.md"))
    {
        parts.push(text);
    }
    if let Some(text) = read_capped(&workspace.join("AGENTS.md")) {
        parts.push(text);
    }
    parts.join("\n\n---\n\n")
}

/// `AGENTS.md` 会话首轮注入 hook（供 `exec` 与 `ZhuyeBuilder` 共用）。
pub struct AgentsMdHook {
    workspace: PathBuf,
    user_data_dir: Option<PathBuf>,
    injected: AtomicBool,
    injected_turn: std::sync::Mutex<Option<zhuye_protocol::TurnId>>,
}

impl AgentsMdHook {
    /// 构造首轮 `AGENTS.md` 注入钩子。
    pub fn new(workspace: impl Into<PathBuf>, user_data_dir: Option<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            user_data_dir,
            injected: AtomicBool::new(false),
            injected_turn: std::sync::Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl Hook for AgentsMdHook {
    fn name(&self) -> &str {
        "agents-md-inject"
    }

    fn description(&self) -> &str {
        "会话首轮把 AGENTS.md(用户级 + 项目级)注入模型上下文"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::UserPromptSubmit]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        if self.injected.swap(true, Ordering::AcqRel) {
            return Ok(HookDecision::Allow);
        }
        let turn_id = match event {
            HookEvent::UserPromptSubmit { ctx, .. } => Some(ctx.turn_id),
            _ => None,
        };
        if let Ok(mut g) = self.injected_turn.lock() {
            *g = turn_id;
        }
        let content = read_agents_md_merged(&self.workspace, self.user_data_dir.clone());
        if content.trim().is_empty() {
            return Ok(HookDecision::Allow);
        }
        let mut core = String::new();
        zhuye_prompt::append_agents_md_section(&mut core, &content);
        Ok(HookDecision::InjectMessage(SystemMessage::new(core)))
    }

    fn rollback_prompt_submit(&self, ctx: &HookContext) {
        if let Ok(mut g) = self.injected_turn.lock()
            && *g == Some(ctx.turn_id)
        {
            *g = None;
            self.injected.store(false, Ordering::Release);
        }
    }
}

/// 跨会话笔记召回 hook（BM25 top-k，排除当前会话自身笔记）。
pub struct CrossSessionRecallHook {
    current_thread: String,
    notes_home: Option<PathBuf>,
    workspace_filter: Option<String>,
}

impl CrossSessionRecallHook {
    /// 构造跨会话笔记召回钩子。
    pub fn new(current_thread: impl Into<String>) -> Self {
        Self {
            current_thread: current_thread.into(),
            notes_home: None,
            workspace_filter: None,
        }
    }

    /// 指定笔记根目录（`session-notes/*.jsonl`）。
    pub fn with_notes_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.notes_home = Some(home.into());
        self
    }

    /// 限定召回归属 workspace（SQLite 记忆后端装配用）。
    pub fn with_workspace_filter(mut self, workspace: impl Into<String>) -> Self {
        self.workspace_filter = Some(workspace.into());
        self
    }
}

#[async_trait::async_trait]
impl Hook for CrossSessionRecallHook {
    fn name(&self) -> &str {
        "cross-session-recall"
    }

    fn description(&self) -> &str {
        "按查询相关度召回其他会话的笔记(BM25 top-k,零相关不注入)"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::UserPromptSubmit]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        let HookEvent::UserPromptSubmit { text, .. } = event else {
            return Ok(HookDecision::Allow);
        };
        let query = text.trim();
        if query.is_empty() {
            return Ok(HookDecision::Allow);
        }
        let Some(home) = self
            .notes_home
            .clone()
            .or_else(zhuye_notes::resolve_notes_home)
        else {
            return Ok(HookDecision::Allow);
        };
        let current_thread = self.current_thread.clone();
        let query_owned = query.to_string();
        let workspace_filter = self.workspace_filter.clone();
        // 修复原因/依据：recall_cross_session_scoped 执行同步磁盘扫描与 BM25 检索，
        // 移入 spawn_blocking 避免阻塞 tokio 异步工作线程。
        let hits = tokio::task::spawn_blocking(move || {
            zhuye_notes::recall_cross_session_scoped(
                &home,
                &current_thread,
                &query_owned,
                zhuye_notes::RECALL_LIMIT,
                workspace_filter.as_deref(),
            )
        })
        .await
        .unwrap_or_default();
        if hits.is_empty() {
            return Ok(HookDecision::Allow);
        }
        let mut body = String::from("来自其他会话的相关笔记(BM25 召回,供参考;不保证仍有效):\n");
        for (i, n) in hits.iter().enumerate() {
            let at = n
                .created_at
                .map_or_else(|| "未知时间".to_string(), |t| t.to_rfc3339());
            body.push_str(&format!(
                "{}. [{at} 会话 {}] {}\n",
                i + 1,
                n.thread_id,
                n.text
            ));
        }
        Ok(HookDecision::InjectMessage(SystemMessage::new(body)))
    }
}

/// 按 `[hooks]` 配置与门控开关构建 [`HookEngine`]，并注入调用方自定义 hook。
///
/// `explicit_only = true` 时（serve 与库门面嵌入场景）将未配置的内置 hook 收紧为空白名单，
/// 避免在宿主工作区意外执行 `verification` 等外部命令；`verify-hooks` 插件启用时显式
/// 注入 `verification` 与 `test_runner`。
pub fn build_hook_engine(
    cfg: &ZhuyeConfig,
    explicit_only: bool,
    enabled_plugins: &[String],
    disabled_plugins: &[String],
    extra_hooks: &[Arc<dyn Hook>],
) -> Arc<HookEngine> {
    let mut hooks_cfg = zhuye_hooks::config::HooksConfig::from_zhuye_section(&cfg.hooks);
    if explicit_only && hooks_cfg.enabled.is_none() {
        hooks_cfg.enabled = Some(Vec::new());
    }
    if zhuye_plugin::bundled_plugin_enabled_with_profile(
        "verify-hooks",
        cfg.plugins.profile,
        enabled_plugins,
        disabled_plugins,
    ) {
        hooks_cfg.enable_hook_names(&["verification", "test_runner"]);
    }
    let engine = Arc::new(hooks_cfg.build_engine());
    for h in extra_hooks {
        engine.register_dyn(Arc::clone(h));
    }
    engine
}

/// 在 `AgentThread` 上注册核心防护 hook（`read_before_edit`）；
/// `PlanModeGate` 已迁入默认开启的 [`crate::bundled_plugins::PlanModePlugin`]，不再硬编码注册。
pub fn register_plan_and_edit_hooks(thread: &AgentThread, cfg: &ZhuyeConfig) {
    let rbe_section = cfg.hooks.read_before_edit.as_ref();
    let (_rbe_state, rbe_hook) = build_read_before_edit(
        rbe_section.and_then(|s| s.enabled),
        rbe_section.and_then(|s| s.mtime_drift_tolerance_ms),
    );
    thread.register_hook(rbe_hook);
}

/// 注册会话上下文注入钩子（`AgentsMdHook` + `CrossSessionRecallHook`），供 `exec` 与门面共享。
///
/// 跨会话召回受门控插件 `notes-recall`（默认开）管控：`disabled_plugins` 显式禁用
/// 或 `Pure` 档位未白名单时完全不挂载；`AgentsMdHook` 属核心基座，不参与门控。
pub fn register_context_injection_hooks(
    thread: &AgentThread,
    cfg: &ZhuyeConfig,
    workspace: &Path,
    thread_id: ThreadId,
    enabled_plugins: &[String],
    disabled_plugins: &[String],
) {
    if cfg.active.agents_md.unwrap_or(true) {
        let user_data_dir = zhuye_config::data_path_or_relative(&[]);
        thread.register_hook(AgentsMdHook::new(
            workspace.to_path_buf(),
            Some(user_data_dir),
        ));
    }
    if zhuye_plugin::bundled_plugin_enabled_with_profile(
        "notes-recall",
        cfg.plugins.profile,
        enabled_plugins,
        disabled_plugins,
    ) {
        let recall_hook = CrossSessionRecallHook::new(thread_id.to_string());
        let recall_hook = if zhuye_memory::backend_from_env() == zhuye_memory::MemoryBackend::Sqlite
        {
            recall_hook.with_workspace_filter(workspace.display().to_string())
        } else {
            recall_hook
        };
        thread.register_hook(recall_hook);
    }
}

/// 可选环境上下文首轮注入钩子（在首次 `UserPromptSubmit` 时注入 OS / workspace 概览，单源供宿主按需挂接）。
pub struct EnvContextHook {
    workspace: PathBuf,
    injected: AtomicBool,
}

impl EnvContextHook {
    /// 构造工作区环境上下文首轮注入钩子。
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            injected: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl Hook for EnvContextHook {
    fn name(&self) -> &str {
        "env-context-inject"
    }

    fn description(&self) -> &str {
        "会话首轮向模型提供工作区路径与运行平台环境概览"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::UserPromptSubmit]
    }

    async fn handle(&self, _event: &HookEvent) -> Result<HookDecision, HookError> {
        if self.injected.swap(true, Ordering::AcqRel) {
            return Ok(HookDecision::Allow);
        }
        let body = format!(
            "<environment_context>\nworkspace: {}\nos: {} ({})\n</environment_context>",
            self.workspace.display(),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        Ok(HookDecision::InjectMessage(SystemMessage::new(body)))
    }
}

/// 解析后台记忆整理周期（读 `ZHUYE_MEMORY_CONSOLIDATE_SECS`，0=关闭，默认 300s，上限 86400s）。
pub fn memory_consolidate_interval_secs() -> u64 {
    const DEFAULT: u64 = 300;
    match std::env::var("ZHUYE_MEMORY_CONSOLIDATE_SECS") {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT).min(86_400),
        Err(_) => DEFAULT,
    }
}

/// 启动后台记忆整理循环（仅在非 sqlite 后端且周期 > 0 时激活，随 `cancel` 优雅退出）。
///
/// 由 `exec`、库门面与外部宿主共同复用，避免多端各自维护调度循环与 sqlite 排除逻辑。
pub fn spawn_memory_consolidation_task(
    workspace: &Path,
    agent_name: &str,
    cancel: tokio_util::sync::CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if zhuye_memory::backend_from_env() == zhuye_memory::MemoryBackend::Sqlite {
        tracing::info!("sqlite 记忆后端:后台文件整理任务禁用(条目唯一性由写入路径保证)");
        return None;
    }
    let secs = memory_consolidate_interval_secs();
    if secs == 0 {
        return None;
    }
    let user_data_dir = zhuye_config::data_path_or_relative(&[]);
    let consolidator = Arc::new(zhuye_memory::Consolidator::new(
        Arc::new(zhuye_memory::FileMemoryStore::with_user_data_dir(
            workspace,
            &user_data_dir,
        )),
        agent_name,
    ));
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let c = Arc::clone(&consolidator);
                    let _ = tokio::task::spawn_blocking(move || c.run()).await;
                }
            }
        }
    });
    tracing::info!(secs, agent = %agent_name, "memory consolidation task spawned");
    Some(handle)
}
