//! 共享 side-channel 线程工厂与驱动构造。

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;
use zhuye_config::ZhuyeConfig;
use zhuye_core::side_channel::{
    InheritedPlanGate, SideChannelContext, SideChannelDriver, SideChannelRegistry,
    SideContextThreadFactory,
};
use zhuye_core::{AgentConfig, AgentThread};
use zhuye_llm::SharedModelRegistry;
use zhuye_permissions::{AsyncYoloClassifier, PermissionResolver, YoloClassifier};
use zhuye_protocol::{PermissionMode, ThreadId};
use zhuye_telemetry::TelemetrySink;
use zhuye_tools::ToolRegistry;

use crate::config_map::{AgentConfigOptions, apply_zhuye_config};
use crate::m4::{M4BootstrapOptions, M4BootstrapOutput, bootstrap_m4};
use crate::observability::build_sanitizer;

/// 侧通道继承主会话的安全与审批策略快照。
#[derive(Clone)]
pub struct SideChannelSecurity {
    pub permission_resolver: Option<Arc<dyn PermissionResolver>>,
    pub yolo_classifier: Option<Arc<dyn YoloClassifier>>,
    pub async_yolo_classifier: Option<Arc<dyn AsyncYoloClassifier>>,
    pub yolo_threshold: f32,
    pub parent_mode: Arc<RwLock<PermissionMode>>,
    pub approvals: bool,
    pub prompt_guard: Option<Arc<zhuye_sanitize::prompt_guard::PromptGuard>>,
    pub guard_stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    pub audit_log: Option<Arc<zhuye_audit::AuditLog>>,
    pub provenance_tracker: Option<Arc<zhuye_tools::sanitize::provenance::TaintTracker>>,
    pub provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode,
    pub git_protection: Option<zhuye_sandbox::GitProtectionSnapshot>,
    pub sandbox_protect_git: Option<bool>,
    pub spend_ledger: Option<Arc<parking_lot::Mutex<zhuye_llm::SpendLedger>>>,
    pub max_cost_usd: Option<Arc<RwLock<Option<f64>>>>,
}

impl Default for SideChannelSecurity {
    fn default() -> Self {
        Self {
            permission_resolver: None,
            yolo_classifier: None,
            async_yolo_classifier: None,
            yolo_threshold: 0.8,
            parent_mode: Arc::new(RwLock::new(PermissionMode::Auto)),
            approvals: false,
            prompt_guard: None,
            guard_stats: None,
            audit_log: None,
            provenance_tracker: None,
            provenance_mode: zhuye_tools::sanitize::provenance::ProvenanceMode::default(),
            git_protection: None,
            sandbox_protect_git: None,
            spend_ledger: None,
            max_cost_usd: None,
        }
    }
}

/// 可选的侧通道 M4 后置工具注入回调（例如 exec 层按需注册 `MemoryTool`/`PreferenceTool`）。
pub type SideChannelPostM4Hook =
    Arc<dyn Fn(&ToolRegistry, &M4BootstrapOutput, &str, ThreadId) + Send + Sync>;

/// 从既有主 `AgentConfig` 与配置构造完整 `SideChannelDriver`。
pub fn build_side_channel_driver(
    parent_cfg: &AgentConfig,
    registry: SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    cfg: ZhuyeConfig,
    telemetry: Option<Arc<TelemetrySink>>,
    post_m4_hook: Option<SideChannelPostM4Hook>,
) -> SideChannelDriver {
    // 修复原因/依据：侧通道必须继承主会话的提示注入守卫、审计日志、污点追踪、Git 写保护与费用账本，
    // 防止通过具名侧通道绕过安全治理与预算控制。
    let security = SideChannelSecurity {
        permission_resolver: parent_cfg.permission_resolver.clone(),
        yolo_classifier: parent_cfg.yolo_classifier.clone(),
        async_yolo_classifier: parent_cfg.async_yolo_classifier.clone(),
        yolo_threshold: parent_cfg.yolo_threshold,
        parent_mode: parent_cfg.permission_mode.clone(),
        approvals: parent_cfg.approvals,
        prompt_guard: parent_cfg.prompt_guard.clone(),
        guard_stats: parent_cfg.guard_stats.clone(),
        audit_log: parent_cfg.audit_log.clone(),
        provenance_tracker: Some(parent_cfg.provenance_tracker.clone()),
        provenance_mode: parent_cfg.provenance_mode,
        git_protection: parent_cfg.git_protection.clone(),
        sandbox_protect_git: parent_cfg.sandbox_protect_git,
        spend_ledger: Some(parent_cfg.spend_ledger.clone()),
        max_cost_usd: Some(parent_cfg.max_cost_usd.clone()),
    };
    let factory =
        build_side_channel_factory(registry, tools, cfg, telemetry, security, post_m4_hook);
    SideChannelDriver::new_with_context(
        SideChannelRegistry::new(),
        parent_cfg.workspace.clone(),
        parent_cfg.model.clone(),
        factory,
    )
}

/// 构造按 agent 名生成独立 `AgentThread` 的 side-channel 线程工厂。
///
/// 不变量：
/// - 独立复制主会话工具注册表，防止侧通道修改污染主工具集；
/// - `recorder = None`（事件不进入主会话 rollout 历史）；
/// - 继承父会话 `InheritedPlanGate`、sandbox、sanitizer、permission_resolver、守卫/审计/污点/预算与 YOLO 策略。
pub fn build_side_channel_factory(
    registry: SharedModelRegistry,
    tools: Arc<ToolRegistry>,
    cfg: ZhuyeConfig,
    telemetry: Option<Arc<TelemetrySink>>,
    security: SideChannelSecurity,
    post_m4_hook: Option<SideChannelPostM4Hook>,
) -> SideContextThreadFactory {
    Arc::new(
        move |agent_name: &str, cancel: CancellationToken, context: SideChannelContext| {
            let workspace: PathBuf = context.workspace;
            let model: String = context.model;
            let side_tools = Arc::new(ToolRegistry::new());
            for (name, source) in tools.list_with_source() {
                if let Some(tool) = tools.get(&name) {
                    side_tools.register_with_source(source, tool);
                }
            }
            let thread_id = ThreadId::new();
            let mut m4_out = bootstrap_m4(M4BootstrapOptions {
                workspace: &workspace,
                agent_name,
                model: &model,
                registry: &registry,
                thread_id,
                cfg: &cfg,
                extra_prompt_dirs: &[],
                extra_skill_dirs: &[],
                rollout_base: None,
                // 不写主历史：侧通道禁止挂 rollout writer。
                rollout_enabled: false,
                toml_trigger_tokens: cfg.compact.trigger_tokens,
                telemetry: telemetry.clone(),
                compact_prefix_slot: Some(Arc::new(RwLock::new(None))),
                tools: Some(&side_tools),
                isolate_skills: false,
            });
            if let Some(hook) = &post_m4_hook {
                hook(&side_tools, &m4_out, agent_name, thread_id);
            }
            m4_out.deps.recorder = None;

            let mut thread_cfg = apply_zhuye_config(
                AgentConfig::new(model.clone(), workspace),
                &cfg,
                AgentConfigOptions {
                    approvals: Some(security.approvals),
                    cancel: Some(cancel),
                    policy: Some(Arc::new(cfg.routing_policy_with(&model))),
                    m4: Some(m4_out.deps),
                    telemetry: telemetry.clone(),
                    apply_permissions: false,
                    ..Default::default()
                },
            );
            thread_cfg.inherited_approval_mode = Some(security.parent_mode.clone());
            thread_cfg.yolo_classifier = security.yolo_classifier.clone();
            thread_cfg.async_yolo_classifier = security.async_yolo_classifier.clone();
            thread_cfg.yolo_threshold = security.yolo_threshold;
            thread_cfg.prompt_guard = security.prompt_guard.clone();
            thread_cfg.guard_stats = security.guard_stats.clone();
            thread_cfg.audit_log = security.audit_log.clone();
            if let Some(tracker) = &security.provenance_tracker {
                thread_cfg.provenance_tracker = tracker.clone();
            }
            thread_cfg.provenance_mode = security.provenance_mode;
            if security.git_protection.is_some() {
                thread_cfg.git_protection = security.git_protection.clone();
            }
            if security.sandbox_protect_git.is_some() {
                thread_cfg.sandbox_protect_git = security.sandbox_protect_git;
            }
            if let Some(ledger) = &security.spend_ledger {
                thread_cfg.spend_ledger = ledger.clone();
            }
            if let Some(max_cost) = &security.max_cost_usd {
                thread_cfg.max_cost_usd = max_cost.clone();
            }
            if let Some(resolver) = &security.permission_resolver {
                thread_cfg = thread_cfg.with_permission_resolver(resolver.clone());
            }

            let thread = AgentThread::new(
                thread_cfg,
                registry.clone(),
                side_tools,
                Some(build_sanitizer(cfg.sanitize.as_ref())),
                None,
            );
            crate::extensions::mount_side_channel_plugins(&thread, &cfg, &model, &registry);
            thread.register_hook(InheritedPlanGate::new(security.parent_mode.clone()));
            Ok(thread)
        },
    )
}
