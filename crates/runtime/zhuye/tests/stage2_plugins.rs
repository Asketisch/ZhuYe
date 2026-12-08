//! Stage 2 默认开启内建插件套件集成验证。

use std::collections::HashMap;
use std::sync::Arc;

use zhuye_hooks::HookEngine;
use zhuye_llm::{CredentialPool, ModelRegistry, PoolEntry, providers::MockClient};
use zhuye_mcp::McpConnectionManager;
use zhuye_plugin::{
    PluginBootstrapOptions, PluginReloadOptions, SharedPromptSectionsSink,
    SharedTrafficTransformsSink, bootstrap_plugins_v2, reload_plugins_v2,
};
use zhuye_protocol::ThreadId;
use zhuye_skills::SkillsCatalog;
use zhuye_subagent::SubAgentFactory;
use zhuye_tools::ToolRegistry;

#[tokio::test]
async fn stage2_default_plugins_mount_all_capabilities_and_support_hot_disable() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = zhuye_config::ZhuyeConfig::default();
    let tools = Arc::new(ToolRegistry::new());
    let hooks = Arc::new(HookEngine::new());
    let (mcp_tx, _mcp_rx) = tokio::sync::mpsc::channel(4);
    let mcp = Arc::new(McpConnectionManager::new(mcp_tx));
    let skills = Arc::new(SkillsCatalog::new());
    let reg = Arc::new(ModelRegistry::new());
    reg.register_pool(
        "mock",
        CredentialPool {
            entries: vec![PoolEntry {
                client: Arc::new(MockClient::new()),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let sid = ThreadId::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let factory = Arc::new(SubAgentFactory::new(
        sid,
        "mock/test",
        Arc::clone(&reg),
        None,
        Arc::clone(&tools),
        cancel.clone(),
        None,
    ));

    let sections_sink: SharedPromptSectionsSink = Arc::new(parking_lot::RwLock::new(Vec::new()));
    let transforms_sink: SharedTrafficTransformsSink =
        Arc::new(parking_lot::RwLock::new(Vec::new()));
    let policy = Arc::new(zhuye_tools::BackgroundWatchPolicy::default());

    let runtime_plugins =
        zhuye_session::default_runtime_plugins(zhuye_session::DefaultRuntimePluginContext {
            cfg: &cfg,
            model: Some("mock/test"),
            quota_tracker: None,
            enabled_plugins: &[],
            background_watch_policy: Some(policy),
            side_channel_driver: None,
            spill_registry: None,
            nested_executor: None,
            memory_editor: None,
        });

    let shared = bootstrap_plugins_v2(
        Arc::clone(&tools),
        hooks,
        mcp,
        skills,
        factory,
        PluginBootstrapOptions {
            workspace: dir.path().to_path_buf(),
            session_id: sid,
            model_registry: reg,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            plugin_configs: HashMap::new(),
            event_tx: None,
            runtime_plugins,
            prompt_sections_sink: Some(Arc::clone(&sections_sink)),
            traffic_transforms_sink: Some(Arc::clone(&transforms_sink)),
        },
    )
    .await;

    // 默认开启的全部 Stage 2 工具均就位，且未注册已显式排除的 webhook-trigger。
    for expected_tool in [
        "privacy_status",
        "present",
        "btw",
        "arena_compare",
        "arena_vote",
        "fetch_artifact",
        "memory_curator_stats",
        "memory_consolidate",
        "skill_candidate_list",
        "skill_candidate_stage",
        "skill_candidate_review",
        "harness_profile_status",
        "code_execute",
        "code_store",
        "workflow_run_dag",
        "workflow_resume_dag",
        "background_wait",
    ] {
        assert!(
            tools.get(expected_tool).is_some(),
            "默认启用套件应挂载工具 {expected_tool}"
        );
    }

    assert_eq!(transforms_sink.read().len(), 1);
    assert!(
        sections_sink
            .read()
            .iter()
            .any(|s| s.section_id() == "turn_meter")
    );

    let ui_hint_plugins: Vec<String> = {
        let g = shared.lock().await;
        g.as_ref()
            .unwrap()
            .all_ui_hints()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    assert!(ui_hint_plugins.contains(&"privacy-masking".to_string()));
    assert!(ui_hint_plugins.contains(&"btw".to_string()));
    assert!(ui_hint_plugins.contains(&"arena".to_string()));
    assert!(!ui_hint_plugins.contains(&"webhook-trigger".to_string()));

    // 验证运行期禁用 privacy-masking 与 arena 时工具与双向流量变换器立即卸载。
    reload_plugins_v2(
        &shared,
        PluginReloadOptions {
            enabled_plugins: Vec::new(),
            disabled_plugins: vec!["privacy-masking".into(), "arena".into()],
            plugin_configs: HashMap::new(),
            updated_runtime_plugins: Vec::new(),
            ..Default::default()
        },
    )
    .await;
    assert!(tools.get("privacy_status").is_none());
    assert!(tools.get("arena_compare").is_none());
    assert!(transforms_sink.read().is_empty());
}
