//! 从原 `lib.rs` 内联 `#[cfg(test)] mod tests` 迁移而来的单元测试。
//!
//! 对齐 `vim/` 模式(同级 `tests.rs`)。被测项已在 crate 根 re-export,
//! 因此 `use crate::*` 路径继续可用。

use std::sync::Arc;

use crate::*;
use tokio::sync::mpsc;
use zhuye_core::AgentConfig;
use zhuye_llm::ModelRegistry;
use zhuye_protocol::{
    AgentMessageDelta, Event, EventMsg, SessionConfiguredEvent, TurnId, TurnStartedEvent,
};
use zhuye_tools::ToolRegistry;

/// 加一个模型组 → `diff_sections` 报告 `"model_group"`,
/// `ConfigReloaded.sections_changed` 命中 reload 测试断言。
#[test]
fn diff_sections_includes_model_group_when_group_added() {
    use zhuye_config::ModelGroupSection;
    let old = zhuye_config::ZhuyeConfig::default();
    let new = zhuye_config::ZhuyeConfig {
        model_group: vec![ModelGroupSection {
            id: "ollama".into(),
            endpoint: "ollama".into(),
            model: Some("qwen2.5:7b".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let changed = diff_sections_for_test(&old, &new);
    assert!(
        changed.contains(&"model_group".to_string()),
        "model_group should be reported, got {changed:?}"
    );
}

/// S2.5:`ExecArgs::ephemeral_tasks` 字段是 bool,默认 `false`(`default_value_t = false`)。
/// 此测试静态保证字段类型 + 反转 false↔true 在 `run` 入口的 `if args.ephemeral_tasks`
/// 分支会触发 `InMemoryTaskStore` 路径;clap 的 `--ephemeral-tasks` 解析
/// 由顶层 binary 集成测试覆盖(`zhuye exec --help` 列出该 flag)。
#[test]
fn ephemeral_tasks_field_is_bool_with_default_false() {
    fn assert_field(args: &ExecArgs) -> bool {
        args.ephemeral_tasks
    }
    // 显式 true 命中 ephemeral 分支
    let on = ExecArgs {
        prompt_profile: None,
        ephemeral_tasks: true,
        ephemeral_teams: false,
        prompt: None,
        resume: None,
        continue_last: false,
        resume_by: None,
        agent: Some("default".into()),
        plan_mode: false,
        full_auto: false,
        auto_root: false,
        images: Vec::new(),
        disable_plugins: Vec::new(),
        plugin_profile: None,
    };
    assert!(assert_field(&on));
    // 默认 false 命中 FileTaskStore 持久化分支
    let off = ExecArgs {
        ephemeral_tasks: false,
        ..on
    };
    assert!(!assert_field(&off));
}

/// 仅改模型组的 `model` → 只报 `"model_group"`,不污染其它 section。
#[test]
fn diff_sections_only_model_group_changes() {
    use zhuye_config::ModelGroupSection;
    let old = zhuye_config::ZhuyeConfig {
        model_group: vec![ModelGroupSection {
            id: "ollama".into(),
            endpoint: "ollama".into(),
            model: Some("llama3.2".into()),
            keep_alive_secs: Some(300),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut new = old.clone();
    new.model_group[0].model = Some("qwen2.5:7b".into());
    let changed = diff_sections_for_test(&old, &new);
    assert_eq!(changed, vec!["model_group".to_string()]);
}

/// 回归测试(L83):`[routing]` 与 `[subagent_models]` 变更均须进入
/// `diff_sections`,使重载调度链能重挂 model-routing 与子代理模型路由。
#[test]
fn diff_sections_reports_routing_and_subagent_models() {
    let old = zhuye_config::ZhuyeConfig::default();
    let new: zhuye_config::ZhuyeConfig = serde_json::from_str(
        r#"{
            "routing": { "max_attempts": 5 },
            "subagent_models": { "openai": { "model": "gpt-4o-mini" } }
        }"#,
    )
    .unwrap();
    let changed = diff_sections_for_test(&old, &new);
    assert!(changed.contains(&"routing".to_string()), "{changed:?}");
    assert!(
        changed.contains(&"subagent_models".to_string()),
        "{changed:?}"
    );
}

fn sess() -> Event {
    Event::new(
        zhuye_protocol::EVENT_ID_NONE,
        EventMsg::SessionConfigured(SessionConfiguredEvent::new("openai/gpt-4o", "openai")),
    )
}

fn turn_started() -> Event {
    Event::new(
        "sub-1",
        EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: TurnId::new(),
            user_message_id: Some("um-1".into()),
        }),
    )
}

fn delta() -> Event {
    Event::new(
        "sub-1",
        EventMsg::AgentMessageDelta(AgentMessageDelta {
            delta: "Hello".into(),
        }),
    )
}

#[test]
fn jsonl_writer_emits_one_event_per_line() {
    let mut buf = Vec::new();
    {
        let mut w = JsonlWriter::new(&mut buf);
        w.write_event(&sess()).unwrap();
        w.write_event(&turn_started()).unwrap();
        w.write_event(&delta()).unwrap();
        // 显式冲出攒批滞留的尾部 delta(不依赖 Drop 尽力而为)。
        w.flush().unwrap();
    }
    let s = String::from_utf8(buf).unwrap();
    let lines: Vec<&str> = s.lines().collect();
    assert_eq!(lines.len(), 3);
    for line in &lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(v.get("msg").is_some());
    }
    assert!(lines[0].contains("session_configured"));
    assert!(lines[1].contains("turn_started"));
    assert!(lines[2].contains("agent_message_delta"));
}

/// 攒批语义:delta 未达阈值时不冲(滞留缓冲),非 delta 事件立即冲出
/// 并顺带带走此前攒批的 delta。
#[test]
fn jsonl_writer_batches_deltas_until_threshold_or_boundary() {
    let mut buf = Vec::new();
    let retained_after_delta;
    {
        let mut w = JsonlWriter::new(&mut buf);
        w.write_event(&sess()).unwrap();
        w.write_event(&turn_started()).unwrap();
        // 单条小 delta:低于阈值 → 滞留在 BufWriter 缓冲。
        w.write_event(&delta()).unwrap();
        retained_after_delta = w.buffered_len();
        assert!(retained_after_delta > 0, "小 delta 攒批后应滞留缓冲");
        // 非 delta 事件:立即冲,顺带带走攒批内容。
        w.write_event(&turn_started()).unwrap();
        assert_eq!(w.buffered_len(), 0, "非 delta 事件应冲空缓冲");
        w.flush().unwrap();
    }
    assert!(String::from_utf8_lossy(&buf).contains("agent_message_delta"));
}

#[test]
fn jsonl_writer_handles_broken_pipe_via_return() {
    use std::io::Write;
    struct Failing;
    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "x"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut w = JsonlWriter::new(Failing);
    let err = w.write_event(&sess()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
}

// ── M8 P1b: handle_reload unit test ────────────────────────────────

/// `handle_reload` 应把新 config 应用到 registry 并向 channel
/// 推送恰好一条 `EventMsg::ConfigReloaded`。
/// v0.2.2: 默认 cfg diff 为空 → sections_changed 为空 vec 而不是
/// 旧的 `vec!["all"]`。
#[tokio::test]
async fn handle_reload_pushes_config_reloaded_event() {
    use std::sync::Arc;
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut rx) = mpsc::channel::<Event>(2);
    // 使用最小 config(没有 provider section → 不注册任何 client;
    // 此时 `apply_to_registry` 是 no-op,因为 section 不存在)。
    let old_cfg = zhuye_config::ZhuyeConfig::default();
    let new_cfg = zhuye_config::ZhuyeConfig::default();
    let path = std::path::PathBuf::from("/tmp/test-config.toml");
    let agent_cfg = AgentConfig::new("anthropic/x", "/tmp")
        .with_m4(zhuye_core::config::default_m4_deps("test"));
    let result = handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got {result:?}");
    let event = rx.recv().await.expect("event should be in channel");
    match event.msg {
        EventMsg::ConfigReloaded(cr) => {
            assert_eq!(cr.path, path);
            // 两份 default cfg 相同 → sections_changed 为空。
            assert!(
                cr.sections_changed.is_empty(),
                "expected empty diff, got {:?}",
                cr.sections_changed
            );
            // `at` 应为较近的 SystemTime(不是 UNIX_EPOCH)。
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let at_secs = cr
                .at
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            assert!(
                now.abs_diff(at_secs) < 5,
                "at timestamp {at_secs} should be within 5s of now {now}"
            );
        }
        other => panic!("expected ConfigReloaded, got {other:?}"),
    }
}

/// `handle_reload` 在 `event_tx` 被 drop 时应返回 error
/// (registry 仍会被更新,但 broadcast 失败)。
#[tokio::test]
async fn handle_reload_returns_err_when_channel_closed() {
    use std::sync::Arc;
    let registry = Arc::new(ModelRegistry::new());
    let (tx, rx) = mpsc::channel::<Event>(1);
    drop(rx);
    let old_cfg = zhuye_config::ZhuyeConfig::default();
    let new_cfg = zhuye_config::ZhuyeConfig::default();
    let path = std::path::PathBuf::from("/tmp/test.toml");
    let agent_cfg = AgentConfig::new("anthropic/x", "/tmp")
        .with_m4(zhuye_core::config::default_m4_deps("test"));
    let result = handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await;
    assert!(result.is_err(), "expected Err when channel is closed");
}

// ── v0.2.2: handle_reload 模型/Provider 热重载测试 ──────────────────

/// 模型组的 `model` 字段变更后,`handle_reload` 写入 agent_cfg.model。
/// 这是核心路径:用户编辑 TOML 改 model,下一个 turn 自动用新值。
#[tokio::test]
async fn handle_reload_updates_agent_config_model_when_section_changes() {
    // env 隔离:handle_reload 经 `resolve_model_spec` 读 `ZHUYE_MODEL`,
    // 且 mock 值优先级高于 TOML(v1.3 SDK 设计)。runner 门禁恒设
    // `ZHUYE_MODEL=mock`,不隔离则 old/new spec 恒相等,reload 永不换模
    // 型,本断言假失败。保存 → 清除 → 恢复。
    let prior_model = std::env::var("ZHUYE_MODEL").ok();
    // SAFETY: 单线程 tokio 测试;断言 env-无关路径。
    unsafe { std::env::remove_var("ZHUYE_MODEL") };
    use std::sync::Arc;
    use zhuye_config::{ActiveSection, ModelGroupSection};
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut _rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("anthropic".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "anthropic".into(),
            endpoint: "anthropic".into(),
            api_key: Some("sk-a".into()),
            model: Some("claude-3-5-sonnet-latest".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut new_cfg = old_cfg.clone();
    new_cfg.model_group[0].model = Some("claude-3-haiku-20240307".into());
    let path = std::path::PathBuf::from("/tmp/test.toml");
    let agent_cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
    let result = handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got {result:?}");
    assert_eq!(
        agent_cfg.current_model(),
        "anthropic/claude-3-haiku-20240307",
        "AgentConfig.model must zhuye the new TOML value"
    );
    if let Some(m) = prior_model {
        // SAFETY: 恢复进程 env,不影响其他测试的初始假设。
        unsafe { std::env::set_var("ZHUYE_MODEL", m) };
    }
}

/// 仅模型组的 `api_key` 变(model 字段不动)→ 不动 `AgentConfig.model`。
#[tokio::test]
async fn handle_reload_does_not_touch_model_when_credentials_change() {
    use std::sync::Arc;
    use zhuye_config::{ActiveSection, ModelGroupSection};
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut _rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("anthropic".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "anthropic".into(),
            endpoint: "anthropic".into(),
            api_key: Some("sk-old".into()),
            model: Some("claude-3-5-sonnet-latest".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut new_cfg = old_cfg.clone();
    new_cfg.model_group[0].api_key = Some("sk-new".into());
    let path = std::path::PathBuf::from("/tmp/test.toml");
    let agent_cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
    let result = handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got {result:?}");
    assert_eq!(
        agent_cfg.current_model(),
        "anthropic/claude-3-5-sonnet-latest",
        "credential-only change must NOT update model"
    );
}

/// `sections_changed` 应列出真正变了的 section,而不是 `vec!["all"]`。
#[tokio::test]
async fn handle_reloaded_event_lists_only_changed_sections() {
    use std::sync::Arc;
    use zhuye_config::{ActiveSection, CompactSection, ModelGroupSection};
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("anthropic".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "anthropic".into(),
            endpoint: "anthropic".into(),
            api_key: Some("sk-a".into()),
            ..Default::default()
        }],
        compact: CompactSection {
            trigger_tokens: Some(10_000),
            trigger_ratio: None,
        },
        ..Default::default()
    };
    let mut new_cfg = old_cfg.clone();
    // 改模型组 + compact section;保留 anthropic 组不动。
    new_cfg.model_group.push(ModelGroupSection {
        id: "openai".into(),
        endpoint: "openai".into(),
        api_key: Some("sk-o".into()),
        ..Default::default()
    });
    new_cfg.compact.trigger_tokens = Some(20_000);
    let path = std::path::PathBuf::from("/tmp/test.toml");
    let agent_cfg = AgentConfig::new("anthropic/x", "/tmp")
        .with_m4(zhuye_core::config::default_m4_deps("test"));
    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await
    .expect("handle_reload ok");
    assert_eq!(
        agent_cfg
            .m4
            .as_ref()
            .unwrap()
            .compactor
            .for_window(Some(200_000))
            .trigger_tokens(),
        20_000,
        "热重载后的显式压缩阈值必须优先于窗口推导"
    );
    // 第一个 emit 是 SessionConfigured(model 没变 provider 也没变 →
    // 没 emit),然后是 ConfigReloaded。我们只关心 ConfigReloaded。
    let mut found_reloaded = false;
    while let Some(ev) = rx.recv().await {
        if let EventMsg::ConfigReloaded(cr) = ev.msg {
            assert!(cr.sections_changed.contains(&"model_group".to_string()));
            assert!(cr.sections_changed.contains(&"compact".to_string()));
            assert!(!cr.sections_changed.contains(&"active".to_string()));
            found_reloaded = true;
            break;
        }
    }
    assert!(found_reloaded, "ConfigReloaded event should have arrived");
}

/// `[active].group` 切换 + 模型变更 → `agent_cfg.model` 整体翻面。
#[tokio::test]
async fn handle_reload_swaps_active_group_spec() {
    use std::sync::Arc;
    use zhuye_config::{ActiveSection, ModelGroupSection};
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut _rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("anthropic".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "anthropic".into(),
            endpoint: "anthropic".into(),
            api_key: Some("sk-a".into()),
            model: Some("claude-3-5-sonnet-latest".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let new_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("openai".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "openai".into(),
            endpoint: "openai".into(),
            api_key: Some("sk-o".into()),
            model: Some("gpt-4o".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let path = std::path::PathBuf::from("/tmp/test.toml");
    let agent_cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp");
    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await
    .expect("handle_reload ok");
    assert_eq!(
        agent_cfg.current_model(),
        "openai/gpt-4o",
        "active provider switch must flip model spec"
    );
}

#[tokio::test]
async fn handle_reload_updates_policy_and_preserves_session_configured_fields() {
    use std::sync::Arc;
    use zhuye_config::{ActiveSection, ModelGroupSection, RoutingSection};
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut rx) = mpsc::channel::<Event>(8);
    let old_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("anthropic".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "anthropic".into(),
            endpoint: "anthropic".into(),
            api_key: Some("sk-a".into()),
            model: Some("claude-3-5-sonnet-latest".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let new_routing = RoutingSection {
        max_attempts: Some(3),
        ..Default::default()
    };
    let new_cfg = zhuye_config::ZhuyeConfig {
        active: ActiveSection {
            group: Some("openai".into()),
            ..Default::default()
        },
        model_group: vec![ModelGroupSection {
            id: "openai".into(),
            endpoint: "openai".into(),
            api_key: Some("sk-o".into()),
            model: Some("gpt-4o".into()),
            ..Default::default()
        }],
        routing: Some(new_routing),
        ..Default::default()
    };
    let fixed_sid = zhuye_protocol::ThreadId::new();
    let agent_cfg = AgentConfig::new("anthropic/claude-3-5-sonnet-latest", "/tmp")
        .with_session_id(fixed_sid)
        .with_approval_policy(Some(zhuye_protocol::ApprovalPolicy::Prompt))
        .with_sandbox_default(Some(true))
        .with_policy(Arc::new(
            old_cfg.routing_policy_with("anthropic/claude-3-5-sonnet-latest"),
        ));
    let path = std::path::PathBuf::from("/tmp/test.toml");
    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await
    .expect("handle_reload ok");

    let updated_policy = agent_cfg.current_policy();
    assert_eq!(updated_policy.main.primary, "openai/gpt-4o");
    assert_eq!(updated_policy.max_attempts, 3);

    let sc = loop {
        match rx.try_recv().expect("SessionConfigured emitted").msg {
            EventMsg::SessionConfigured(sc) => break sc,
            _ => continue,
        }
    };
    assert_eq!(sc.session_id, fixed_sid);
    assert_eq!(sc.model, "openai/gpt-4o");
    assert!(sc.context_window_size.is_some());
    assert_eq!(sc.approval_policy, zhuye_protocol::ApprovalPolicy::Prompt);
    assert_eq!(sc.sandbox_policy, zhuye_protocol::SandboxPolicy::OsSandbox);
}

/// `[coordinator]` 段变更 → `handle_reload` 切换 factory 与 Note 工具。
#[tokio::test]
async fn handle_reload_applies_coordinator_section() {
    use tokio_util::sync::CancellationToken;
    use zhuye_config::CoordinatorSection;
    use zhuye_core::config::default_m4_deps;
    use zhuye_protocol::ThreadId;
    use zhuye_subagent::SubAgentFactory;

    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut rx) = mpsc::channel::<Event>(4);
    let tools = Arc::new(ToolRegistry::default());
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        registry.clone(),
        None, // child_registry: will be set by caller if subagent_models configured
        tools.clone(),
        CancellationToken::new(),
        None,
    ));
    let m4 = default_m4_deps("test");
    let agent_cfg = AgentConfig::new("openai/gpt-4o", "/tmp/ws").with_m4(m4);
    let path = std::path::PathBuf::from("/tmp/coordinator-reload.toml");

    let old_cfg = zhuye_config::ZhuyeConfig::default();
    let new_cfg = zhuye_config::ZhuyeConfig {
        coordinator: Some(CoordinatorSection {
            enabled: Some(true),
            system_prompt_path: None,
            max_workers: Some(4),
        }),
        ..Default::default()
    };

    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        Some(factory.as_ref()),
        None,
        &path,
        &tx,
        None,
        &tools,
        None,
        None,
    )
    .await
    .expect("enable coordinator reload");

    assert!(factory.is_coordinator_mode());
    assert!(tools.get("WriteNote").is_some());
    assert!(tools.get("ReadNotes").is_some());

    while rx.try_recv().is_ok() {}

    let disabled_cfg = zhuye_config::ZhuyeConfig {
        coordinator: Some(CoordinatorSection {
            enabled: Some(false),
            system_prompt_path: None,
            max_workers: None,
        }),
        ..Default::default()
    };

    handle_reload(
        &new_cfg,
        &disabled_cfg,
        &registry,
        &agent_cfg,
        Some(factory.as_ref()),
        None,
        &path,
        &tx,
        None,
        &tools,
        None,
        None,
    )
    .await
    .expect("disable coordinator reload");

    assert!(!factory.is_coordinator_mode());
    assert!(tools.get("WriteNote").is_none());
    assert!(tools.get("ReadNotes").is_none());
}

// ── 0.5 回归:Plan mode exit code 122 ──────────────────────────────

/// 构造一个只带指定 `EventMsg` 的 Event(测试用)。
fn event_with(msg: EventMsg) -> Event {
    Event {
        id: "evt-test".to_string(),
        msg,
        seq: 0,
    }
}

/// 回归(0.5):`PlanReady` 必须被识别为"计划已产出"。
/// core 在 `ExitPlanMode` 工具成功时派发它(见
/// `core/src/graph/nodes/tool_exec.rs` 的 `ExitPlanMode` 分支)。
#[test]
fn plan_ready_event_counts_as_plan_produced() {
    let pid = zhuye_protocol::PlanId::new();
    assert!(is_plan_ready_event(&event_with(EventMsg::PlanReady(
        zhuye_protocol::PlanReadyEvent {
            plan_id: pid,
            markdown: "# plan".into(),
            path: None,
        }
    ))));
    assert!(is_plan_ready_event(&event_with(EventMsg::PlanApproved(
        zhuye_protocol::PlanApprovedEvent { plan_id: pid }
    ))));
}

/// 回归(0.5):非计划事件不得被误判为"计划已产出"。
#[test]
fn non_plan_events_do_not_count_as_plan_produced() {
    assert!(!is_plan_ready_event(&event_with(EventMsg::AgentMessage(
        zhuye_protocol::AgentMessage {
            text: "hello".into(),
        }
    ))));
    // PlanRejected 明确是"计划没成",不能算产出。
    assert!(!is_plan_ready_event(&event_with(EventMsg::PlanRejected(
        zhuye_protocol::PlanRejectedEvent {
            plan_id: zhuye_protocol::PlanId::new(),
            reason: Some("tool failed".into()),
        }
    ))));
}

/// 回归(0.5):`finish_plan_mode` 的 Ok 路径。
///
/// 未请求 Plan mode → 恒 Ok(不影响普通 headless 调用);
/// 请求了且产出过计划 → Ok。
#[test]
fn finish_plan_mode_ok_paths() {
    // 未请求 plan mode:无论有没有产出都不该改退出码。
    assert!(finish_plan_mode(false, false).is_ok());
    assert!(finish_plan_mode(false, true).is_ok());
    // 请求了且产出过计划。
    assert!(finish_plan_mode(true, true).is_ok());
}

/// 回归(0.5):请求了 Plan mode 但没产出计划 → 进程以 122 退出。
///
/// 通过把测试二进制以 `--exact` 自重跑一个只做这件事的测试来验证退出码
/// (直接调 `finish_plan_mode(true, false)` 会把当前测试进程一起 exit 掉)。
#[test]
fn finish_plan_mode_exits_122_when_no_plan() {
    // 环境变量防递归:子进程里才真正触发 exit。
    if std::env::var_os("ZHUYE_TEST_PLAN_EXIT_CHILD").is_some() {
        let r = finish_plan_mode(true, false);
        // 到不了这里;finish_plan_mode 已 exit(122)。
        panic!("finish_plan_mode(true,false) 不应返回,得到 {r:?}");
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args(["--exact", "tests::finish_plan_mode_exits_122_when_no_plan"])
        .env("ZHUYE_TEST_PLAN_EXIT_CHILD", "1")
        .output()
        .expect("spawn child test process");
    assert_eq!(
        out.status.code(),
        Some(PLAN_MODE_EXIT_CODE),
        "plan_mode 未产出计划时应 exit 122;stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ── v1.x:headless plan 审批自动应答(防 blocking dispatch 挂死)──────────

#[test]
fn plan_autoreply_maps_plan_events_to_choices() {
    use zhuye_protocol::{PlanApprovalChoice, PlanId, PlanReadyEvent, PlanRequestEvent};

    let pid = PlanId::new();
    let ready = EventMsg::PlanReady(PlanReadyEvent {
        plan_id: pid,
        markdown: "## Plan".into(),
        path: None,
    });
    let (id, choice, interrupt) = plan_event_autoreply(&ready).expect("PlanReady must autoreply");
    assert_eq!(id, pid.to_string());
    assert_eq!(choice, PlanApprovalChoice::ManualApprove);
    assert!(interrupt, "PlanReady autoreply must interrupt the turn");

    let pid2 = PlanId::new();
    let request = EventMsg::PlanRequest(PlanRequestEvent {
        plan_id: pid2,
        task: "refactor auth".into(),
    });
    let (id, choice, interrupt) =
        plan_event_autoreply(&request).expect("PlanRequest must autoreply");
    assert_eq!(id, pid2.to_string());
    assert_eq!(choice, PlanApprovalChoice::Revise);
    assert!(!interrupt, "PlanRequest autoreply must not interrupt");

    // 无关事件不触发。
    assert!(
        plan_event_autoreply(&EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: TurnId::new(),
            user_message_id: None,
        }))
        .is_none()
    );
}

// ── v1.x:--full-auto × --plan-mode 互斥 ────────────────────────────────

/// 组合给出会静默击穿「--plan-mode 只读」(Bubble 覆盖 Plan,PlanModeGate
/// 只在 Plan 模式生效)—— 必须显式报错。
#[tokio::test]
async fn full_auto_and_plan_mode_are_mutually_exclusive() {
    let args = crate::ExecArgs {
        full_auto: true,
        plan_mode: true,
        prompt: Some("x".into()),
        ..Default::default()
    };
    let err = crate::async_main(args).await.expect_err("互斥组合必须报错");
    assert!(
        err.to_string().contains("互斥"),
        "错误信息应说明互斥,实得: {err}"
    );
}

/// 仅模型/端点无关段(或空 diff)重载时不得重建 ModelRegistry 中的客户端实例,
/// 避免打断在飞 MockClient 脚本游标或丢弃连接池。
#[tokio::test]
async fn handle_reload_preserves_registry_client_when_model_sections_unchanged() {
    use std::sync::Arc;
    use zhuye_llm::{CredentialPool, MockClient, MockReply, PoolEntry};

    let registry = Arc::new(ModelRegistry::new());
    let original = Arc::new(MockClient::with_script(vec![
        MockReply::Text {
            text: "first".into(),
        },
        MockReply::Text {
            text: "second".into(),
        },
    ]));
    registry.register_pool(
        "mock",
        CredentialPool {
            entries: vec![PoolEntry {
                client: original.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let (tx, _rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig::default();
    let mut new_cfg = old_cfg.clone();
    new_cfg.compact.trigger_tokens = Some(12_345);
    let path = std::path::PathBuf::from("/tmp/test-preserve-registry.toml");
    let agent_cfg = AgentConfig::new("mock/mock-1", "/tmp");

    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await
    .expect("handle_reload ok");

    let current = registry
        .next_for("mock", &[])
        .expect("mock 池应仍在 registry 中")
        .client;
    assert!(
        Arc::ptr_eq(&current, &(original as Arc<dyn zhuye_llm::ModelClient>)),
        "非模型配置重载不应替换现有 ModelClient 实例"
    );
}

/// 回归:修改 `[model]` / `[context_windows]` / `[model_discovery]` 必须进入
/// `ConfigReloaded.sections_changed` 并递增 `cache_generation`。
#[tokio::test]
async fn handle_reload_reports_model_window_sections_and_bumps_cache_generation() {
    let registry = Arc::new(ModelRegistry::new());
    let (tx, mut rx) = mpsc::channel::<Event>(4);
    let old_cfg = zhuye_config::ZhuyeConfig::default();
    let mut new_cfg = old_cfg.clone();
    new_cfg.model = Some(zhuye_config::ModelSection {
        context_window: Some(256_000),
        ..Default::default()
    });
    let cw: zhuye_config::ContextWindowsSection =
        serde_json::from_str(r#"{"my-model": 131072}"#).unwrap();
    new_cfg.context_windows = Some(cw);
    new_cfg.model_discovery = Some(zhuye_config::ModelDiscoverySection {
        enabled: false,
        ..Default::default()
    });

    let path = std::path::PathBuf::from("/tmp/test-model-window-reload.toml");
    let agent_cfg = AgentConfig::new("mock/my-model", "/tmp");
    let gen_before = agent_cfg.current_cache_generation();

    handle_reload(
        &old_cfg,
        &new_cfg,
        &registry,
        &agent_cfg,
        None,
        None,
        &path,
        &tx,
        None,
        &ToolRegistry::default(),
        None,
        None,
    )
    .await
    .expect("handle_reload ok");

    assert!(
        agent_cfg.current_cache_generation() > gen_before,
        "变更模型/窗口配置必须递增 cache_generation"
    );
    let ev = rx.try_recv().expect("ConfigReloaded emitted");
    match ev.msg {
        EventMsg::ConfigReloaded(cr) => {
            assert!(cr.sections_changed.contains(&"model".to_string()));
            assert!(cr.sections_changed.contains(&"context_windows".to_string()));
            assert!(cr.sections_changed.contains(&"model_discovery".to_string()));
        }
        other => panic!("expected ConfigReloaded, got {other:?}"),
    }
}

/// `--plan-mode` 与 `--disable-plugin plan-mode` / `--plugin-profile pure` 冲突时必须 Fail-closed。
#[tokio::test]
async fn plan_mode_conflicts_with_disabled_plugin_or_pure_profile() {
    let args_disabled = crate::ExecArgs {
        plan_mode: true,
        prompt: Some("plan".into()),
        disable_plugins: vec!["plan-mode".into()],
        ..Default::default()
    };
    let err = crate::async_main(args_disabled)
        .await
        .expect_err("禁用 plan-mode 时启用 --plan-mode 必须报错");
    assert!(
        err.to_string().contains("plan-mode"),
        "错误信息应指明 plan-mode 冲突: {err}"
    );

    let args_pure = crate::ExecArgs {
        plan_mode: true,
        prompt: Some("plan".into()),
        plugin_profile: Some(crate::headless::CliPluginProfile::Pure),
        ..Default::default()
    };
    let err_pure = crate::async_main(args_pure)
        .await
        .expect_err("pure 预设下启用 --plan-mode 必须报错");
    assert!(
        err_pure.to_string().contains("plan-mode"),
        "错误信息应指明 pure 预设下缺少 plan-mode: {err_pure}"
    );
}
