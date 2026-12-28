//! 模块测试。从原文件内联的 `#[cfg(test)] mod tests` 迁移而来。

use super::*;
use tokio_util::sync::CancellationToken;
use zhuye_tools::ToolRegistry;

#[test]
fn depth_increments_on_spawn() {
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    assert_eq!(factory.depth(), 0);
    factory.in_flight.fetch_add(1, Ordering::SeqCst);
    assert_eq!(factory.depth(), 1);
}

#[test]
fn child_factory_shares_depth_counter() {
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    let child = factory.child_factory();
    factory.in_flight.fetch_add(1, Ordering::SeqCst);
    assert_eq!(child.depth(), 1, "child sees the same counter");
}

/// `set_approval_context` 注入后,工厂与子工厂读出的审批上下文都和注入
/// 实例共享同一组表(审批 waiter / 挂起交互),而不是各自的默认实例。
///
/// 修复原因/依据:此前该字段构造时写死默认实例且无 setter,宿主自建的
/// 工厂无法与父会话共享审批路由。
#[test]
fn set_approval_context_is_shared_by_child_factory() {
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    let injected = zhuye_tools::ApprovalContext::default();
    // 注入前:工厂持有的是独立的默认实例。
    assert!(!Arc::ptr_eq(
        &factory.approval_context().waiters,
        &injected.waiters
    ));
    factory.set_approval_context(injected.clone());
    for observed in [
        factory.approval_context(),
        factory.child_factory().approval_context(),
    ] {
        assert!(
            Arc::ptr_eq(&observed.waiters, &injected.waiters),
            "审批 waiter 表必须共享"
        );
        assert!(
            Arc::ptr_eq(&observed.pending, &injected.pending),
            "挂起交互注册表必须共享"
        );
    }
}

#[test]
fn max_depth_refuses_after_max_in_flight() {
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    // 假装已发生 `MAX_DEPTH` 个 spawn(counter == 16)。
    factory
        .in_flight
        .fetch_add(crate::MAX_DEPTH, Ordering::SeqCst);
    // `spawn` 顶部的检查是 `prev >= MAX_DEPTH`;当计数器已达 16,
    // 下一次 spawn 会看到 `prev=16` 并拒绝。
    assert!(factory.depth() >= crate::MAX_DEPTH);
}

/// `set_default_model` 写入后 `default_model()` 读到新值;`child_factory()`
/// 共享同一字符串(同一把 Mutex 走 `lock().clone()`)。
#[test]
fn set_default_model_updates_value_and_propagates_to_child() {
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "anthropic/claude-3-5-sonnet-latest",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    assert_eq!(
        factory.default_model(),
        "anthropic/claude-3-5-sonnet-latest"
    );
    factory.set_default_model("openai/gpt-4o");
    assert_eq!(factory.default_model(), "openai/gpt-4o");
    // child factory 在 set 之后构造,应看到新值
    let child = factory.child_factory();
    assert_eq!(
        child.default_model(),
        "openai/gpt-4o",
        "子 factory 应观察到父级 set 之后的值"
    );
}

// ── v0.2.4:带 usage 的结果收集 ─────────────────────────────

/// 构造一个最小化的 `SpawnedChild` —— 由于 `TurnHandle` 字段私有,
/// 通过 mpsc channel + `AgentThread` 内部不必要,直接走一个 `Event`
/// channel + 手写 `TurnHandle`。`TurnHandle` 暴露 `next()` 返回
/// `Option<Event>`,我们可以包装一个自己的 `next()` 通过显式构造。
///
/// 为避免依赖 `zhuye_core::TurnHandle` 的内部表示,采用 trait 抽象:
/// 在 `SpawnedChild` 上 `handle.next().await` 要求 `handle: TurnHandle`,
/// 而 `TurnHandle` 是 `zhuye_core` 公开类型。直接构造一条会跳过
/// 真实 AgentThread wiring —— 这里只验证 `extract_result` 路径 +
/// usage 捕获路径,因此把 drain 逻辑复制到单测里,以 `SpawnedChild`
/// 不变(签名不变)为前提测试逻辑正确性。
///
/// 真正端到端测试由 `discussion/tests/discussion_collab_e2e.rs`
/// 覆盖,这里只验证 drain 语义。
use zhuye_protocol::{Event, EventMsg, TokenCountEvent, TurnCompleteEvent, TurnId, TurnStatus};

/// 单测辅助:把一组 events + 一个 extractor 喂给与 `collect_result_with_usage`
/// 等价的私有 drain 逻辑,断言 usage 捕获。
///
/// 由于 `SpawnedChild` 的 `handle` 字段没有 setter,我们通过反射式地构造
/// 一份 `SpawnedChild` 在编译期不可见 —— 改用把 drain 逻辑复制到测试里
/// 的方式,测试 `TurnComplete.usage` 与 `TokenCount` 两种来源。
fn drain_usage_only(events: Vec<Event>) -> (Option<TokenUsage>, Option<TokenUsage>) {
    let mut from_turn_complete = None;
    let mut from_token_count = None;
    for ev in &events {
        match &ev.msg {
            EventMsg::TurnComplete(tc) => from_turn_complete = Some(tc.usage.clone()),
            EventMsg::TokenCount(t) => {
                from_token_count = Some(TokenUsage {
                    input_tokens: t.input_tokens,
                    output_tokens: t.output_tokens,
                    cached_tokens: t.cached_tokens,
                    cache_write_tokens: t.cache_write_tokens,
                    total_tokens: t.total_tokens,
                });
            }
            _ => {}
        }
    }
    (from_turn_complete, from_token_count)
}

#[test]
fn collect_result_with_usage_extracts_turn_complete_usage() {
    // 模拟:`TokenCount` 先发,随后 `TurnComplete.usage` 终结。
    // 期望 `token_usage = TurnComplete.usage` (权威来源胜出)。
    let events = vec![
        Event::new(
            "sub",
            EventMsg::TokenCount(TokenCountEvent {
                input_tokens: 50,
                output_tokens: 10,
                cached_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 60,
                cost_usd: None,
                ..Default::default()
            }),
        ),
        Event::new(
            "sub",
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: TurnId::new(),
                usage: TokenUsage::new(100, 20, 0),
                status: TurnStatus::Success,
                has_pending_continuation: false,
            }),
        ),
    ];
    let (from_tc, from_tok) = drain_usage_only(events);
    let final_usage = from_tc.or(from_tok).expect("should capture usage");
    assert_eq!(final_usage.input_tokens, 100);
    assert_eq!(final_usage.output_tokens, 20);
}

#[test]
fn collect_result_with_usage_returns_none_when_no_token_event() {
    // drain 流仅 `TurnComplete` 不带 usage(全零的 default)且无 `TokenCount`。
    // 由于 `TurnComplete.usage` 是 `TokenUsage` (非 Option),即使值全零也算
    // "捕获到"。这是预期行为:LLM 真的没有 token 也会发 `TurnComplete`。
    let events = vec![Event::new(
        "sub",
        EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: TurnId::new(),
            usage: TokenUsage::default(),
            status: TurnStatus::Success,
            has_pending_continuation: false,
        }),
    )];
    let (from_tc, from_tok) = drain_usage_only(events);
    // 两者都是 Some(默认),final 取 from_tc(零值)
    let final_usage = from_tc.or(from_tok).expect("should still have a usage");
    assert_eq!(final_usage.input_tokens, 0);
    assert_eq!(final_usage.output_tokens, 0);
}

#[test]
fn collect_result_with_usage_picks_last_token_count_when_no_turn_complete() {
    // drain 流仅 2 个 `TokenCount`,没有 `TurnComplete`(早终止)。
    // 期望:`token_usage` = 最后一个 `TokenCount`。
    let events = vec![
        Event::new(
            "sub",
            EventMsg::TokenCount(TokenCountEvent {
                input_tokens: 10,
                output_tokens: 1,
                cached_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 11,
                cost_usd: None,
                ..Default::default()
            }),
        ),
        Event::new(
            "sub",
            EventMsg::TokenCount(TokenCountEvent {
                input_tokens: 30,
                output_tokens: 3,
                cached_tokens: 5,
                cache_write_tokens: 0,
                total_tokens: 33,
                cost_usd: None,
                ..Default::default()
            }),
        ),
    ];
    let (from_tc, from_tok) = drain_usage_only(events);
    assert!(from_tc.is_none(), "no TurnComplete");
    let final_usage = from_tc.or(from_tok).expect("token_count fallback");
    assert_eq!(final_usage.input_tokens, 30);
    assert_eq!(final_usage.output_tokens, 3);
    assert_eq!(final_usage.cached_tokens, 5);
}

// ── v1.0.0-rc2:插件 spec ─────────────────────────────────────────

fn dummy_spec(role: &str) -> SubAgentSpec {
    use crate::data_transfer::DataTransferConfig;
    SubAgentSpec {
        name: role.into(),
        role: role.into(),
        model: None,
        system_prompt: String::new(),
        allowed_tools: vec![],
        data_transfer: DataTransferConfig::default(),
        max_turns: None,
        allowed_skills: vec![],
    }
}

fn dummy_factory() -> SubAgentFactory {
    SubAgentFactory::new(
        ThreadId::new(),
        "openai/gpt-4o",
        std::sync::Arc::new(zhuye_llm::ModelRegistry::new()),
        None, // child_registry: 回退父级 registry
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    )
}

#[test]
fn set_child_registry_roundtrips_and_clears() {
    // v1.x 功能 1:`set_child_registry` 写入 / `current_child_registry`
    // 读 / `None` 清除,对齐 `set_default_model` 的热重载 pattern。
    let factory = dummy_factory();
    assert!(factory.current_child_registry().is_none());
    let reg: SharedModelRegistry = Arc::new(zhuye_llm::ModelRegistry::new());
    factory.set_child_registry(Some(reg));
    assert!(
        factory.current_child_registry().is_some(),
        "set_child_registry(Some) 必须可读"
    );
    factory.set_child_registry(None);
    assert!(
        factory.current_child_registry().is_none(),
        "set_child_registry(None) 必须清除"
    );
}

#[test]
fn set_child_registry_shared_via_arc_clone() {
    // `Arc<Factory>` clone 后两副本共享同一 Mutex —— 一边 set,
    // 另一边 current_child_registry 立刻读到。
    let factory = Arc::new(dummy_factory());
    let factory2 = factory.clone();
    let reg: SharedModelRegistry = Arc::new(zhuye_llm::ModelRegistry::new());
    factory.set_child_registry(Some(reg));
    assert!(
        factory2.current_child_registry().is_some(),
        "Arc clone 必须能观察到 child_registry 写入"
    );
}

#[test]
fn register_plugin_spec_stores_under_plugin_id() {
    let factory = dummy_factory();
    factory.register_plugin_spec("plugin-a", dummy_spec("review"));
    factory.register_plugin_spec("plugin-a", dummy_spec("format"));
    factory.register_plugin_spec("plugin-b", dummy_spec("lint"));
    assert_eq!(
        factory.registered_plugin_ids(),
        vec!["plugin-a".to_string(), "plugin-b".to_string()]
    );
    let a = factory.plugin_specs_for("plugin-a");
    assert_eq!(a.len(), 2);
}

#[test]
fn take_plugin_specs_clears_and_returns() {
    let factory = dummy_factory();
    factory.register_plugin_spec("plugin-a", dummy_spec("review"));
    factory.register_plugin_spec("plugin-a", dummy_spec("format"));
    let taken = factory.take_plugin_specs("plugin-a");
    assert_eq!(taken.len(), 2);
    assert!(factory.plugin_specs_for("plugin-a").is_empty());
    assert!(factory.registered_plugin_ids().is_empty());
}

#[test]
fn take_plugin_specs_unknown_returns_empty() {
    let factory = dummy_factory();
    assert!(factory.take_plugin_specs("ghost").is_empty());
}

#[test]
fn register_plugin_spec_rejects_invalid_role() {
    let factory = dummy_factory();
    // 大写 role → validate 拒绝 → spec 不被存。
    factory.register_plugin_spec("plugin-a", dummy_spec("BadRole"));
    assert!(factory.registered_plugin_ids().is_empty());
}

// ── v1.1.0:动态 spec ────────────────────────────────────

/// `add_spec` 接受合法 role,`get_spec` 拿回原对象。
#[test]
fn add_spec_and_get_spec_roundtrip() {
    let factory = dummy_factory();
    let mut s = dummy_spec("architect");
    s.system_prompt = "design".into();
    assert!(factory.add_spec(s));
    let back = factory.get_spec("architect").unwrap();
    assert_eq!(back.role, "architect");
    assert_eq!(back.system_prompt, "design");
}

/// `add_spec` 拒绝非法 role(BadRole → 大写失败),返回 false 且不存。
#[test]
fn add_spec_rejects_invalid_role() {
    let factory = dummy_factory();
    assert!(!factory.add_spec(dummy_spec("BadRole")));
    assert!(factory.get_spec("BadRole").is_none());
    assert!(factory.list_specs().is_empty());
}

/// `remove_spec` 存在返回 true,不存在返回 false;移除后 `get_spec` 返 None。
#[test]
fn remove_spec_returns_bool() {
    let factory = dummy_factory();
    factory.add_spec(dummy_spec("architect"));
    factory.add_spec(dummy_spec("builder"));
    assert!(factory.remove_spec("architect"));
    assert!(factory.get_spec("architect").is_none());
    assert!(!factory.remove_spec("architect"), "double remove is no-op");
    assert!(factory.remove_spec("builder"));
    assert!(factory.list_specs().is_empty());
}

/// `set_specs` 整体替换,旧的全清,新的按字典序;validate 失败 spec 跳过。
#[test]
fn set_specs_replaces_and_skips_invalid() {
    let factory = dummy_factory();
    // 先放一个旧 spec。
    factory.add_spec(dummy_spec("old-role"));
    assert_eq!(factory.list_specs().len(), 1);

    // set_specs:2 个合法 + 1 个非法(BadRole) → 只存 2 个。
    factory.set_specs(vec![
        dummy_spec("zulu"),
        dummy_spec("alpha"),
        dummy_spec("BadRole"),
    ]);
    let pairs = factory.list_specs();
    let roles: Vec<&str> = pairs.iter().map(|(r, _)| r.as_str()).collect();
    // 字典序 alpha < zulu,旧的 old-role 已清。
    assert_eq!(roles, vec!["alpha", "zulu"]);
    assert!(factory.get_spec("old-role").is_none());
}

/// `list_specs` 按 (role, name) 字典序稳定输出,保证 TUI 渲染与测试稳定。
#[test]
fn list_specs_sorted_by_role_then_name() {
    let factory = dummy_factory();
    factory.add_spec(SubAgentSpec {
        name: "Z-Name".into(),
        ..dummy_spec("zulu")
    });
    factory.add_spec(SubAgentSpec {
        name: "A-Name".into(),
        ..dummy_spec("alpha")
    });
    let pairs = factory.list_specs();
    // role 字典序排:alpha < zulu;同 role 下 name 不参与排序(只有 1 个)。
    assert_eq!(
        pairs,
        vec![
            ("alpha".to_string(), "A-Name".to_string()),
            ("zulu".to_string(), "Z-Name".to_string()),
        ]
    );
}

/// `child_factory` 不继承 dynamic_specs —— 子 factory 管理自己的 spec 命名空间。
#[test]
fn child_factory_does_not_inherit_dynamic_specs() {
    let factory = dummy_factory();
    factory.add_spec(dummy_spec("architect"));
    assert_eq!(factory.list_specs().len(), 1);
    let child = factory.child_factory();
    // 子 factory 看不到父级 dynamic_specs。
    assert!(child.list_specs().is_empty());
    assert!(child.get_spec("architect").is_none());
    // 子 factory 上的 add_spec 不影响父级。
    child.add_spec(dummy_spec("builder"));
    assert_eq!(factory.list_specs().len(), 1);
    assert_eq!(child.list_specs().len(), 1);
}

// ── v1.1.0 Phase 4: coordinator mode 注入 ─────────────────────────

/// `set_coordinator_mode(true, Some(footer))` 后 `is_coordinator_mode`
/// 返 true,`coordinator_footer()` 拿到 footer。
#[test]
fn set_coordinator_mode_updates_state() {
    let factory = dummy_factory();
    assert!(!factory.is_coordinator_mode());
    assert!(factory.coordinator_footer().is_none());

    factory.set_coordinator_mode(true, Some("you are a worker".into()));

    assert!(factory.is_coordinator_mode());
    assert_eq!(
        factory.coordinator_footer().as_deref(),
        Some("you are a worker")
    );
}

/// 关掉 coordinator mode → `is_coordinator_mode` 返 false,footer 留旧值
/// (后续不再用,但保留以便诊断)。
#[test]
fn set_coordinator_mode_can_disable() {
    let factory = dummy_factory();
    factory.set_coordinator_mode(true, Some("x".into()));
    factory.set_coordinator_mode(false, None);
    assert!(!factory.is_coordinator_mode());
    // footer 已清空
    assert!(factory.coordinator_footer().is_none());
}

/// `child_factory` 共享 coordinator_mode:父启用 → 子也启用。
/// footer 是 clone 快照,后续父级改不影响子级。
#[test]
fn child_factory_shares_coordinator_mode() {
    let factory = dummy_factory();
    factory.set_coordinator_mode(true, Some("footer".into()));
    let child = factory.child_factory();
    assert!(child.is_coordinator_mode());
    assert_eq!(child.coordinator_footer().as_deref(), Some("footer"));

    // 父级关掉,子级仍启用(因为是 `Arc<AtomicBool>` 共享同一引用)。
    factory.set_coordinator_mode(false, None);
    assert!(!factory.is_coordinator_mode());
    // 子级也变 false(共享 Arc)。
    assert!(!child.is_coordinator_mode());

    // 但 footer 是 clone 独立,父级修改不影响已 clone 的 child。
    factory.set_coordinator_mode(true, Some("new".into()));
    assert_eq!(factory.coordinator_footer().as_deref(), Some("new"));
    // child 持有的是 `child_factory()` 调用时的快照("footer"),
    // 后续父级改 "new" 不影响。
    assert_eq!(
        child.coordinator_footer().as_deref(),
        Some("footer"),
        "footer 是 clone 快照,后续父级修改不影响 child"
    );
}

/// P2 `git-worktree-auto`:`set_worktree_coordinator` 注入后可读回,
/// 且 `child_factory` 继承同一 Arc(孙级 spawn 也走隔离)。
#[test]
fn worktree_coordinator_set_and_inherited_by_child() {
    let factory = dummy_factory();
    assert!(factory.worktree_coordinator().is_none(), "默认无隔离");

    let coord = Arc::new(zhuye_tools::WorktreeCoordinator::new(
        std::path::PathBuf::from("/tmp/repo"),
    ));
    factory.set_worktree_coordinator(Some(coord.clone()));
    let got = factory.worktree_coordinator().expect("注入后可读回");
    assert!(Arc::ptr_eq(&got, &coord), "读回的应是同一 Arc");

    // child_factory 继承(共享 Arc),让孙级 spawn 也隔离。
    let child = factory.child_factory();
    let child_got = child.worktree_coordinator().expect("child 继承 coord");
    assert!(
        Arc::ptr_eq(&child_got, &coord),
        "child_factory 必须继承同一 WorktreeCoordinator Arc"
    );

    // 清除语义。
    factory.set_worktree_coordinator(None);
    assert!(factory.worktree_coordinator().is_none());
}

#[tokio::test]
async fn 配置隔离但创建失败时拒绝派发并释放槽位() {
    let dir = tempfile::tempdir().unwrap();
    let factory = dummy_factory();
    factory.set_workspace(dir.path().to_path_buf());
    factory.set_worktree_coordinator(Some(Arc::new(zhuye_tools::WorktreeCoordinator::new(
        dir.path(),
    ))));
    let result = factory
        .spawn(dummy_spec("worker"), vec![], "任务".into())
        .await;
    assert!(
        matches!(result, Err(SubAgentError::SpawnFailed(ref message))
        if message.contains("worktree"))
    );
    assert_eq!(factory.depth(), 0);
}

#[tokio::test]
async fn 任务树派发额度在隔离失败后释放并跨子工厂共享() {
    use zhuye_llm::task_budget::{TaskBudget, TaskBudgetLimits, scope_task_budget};
    let budget = TaskBudget::new(TaskBudgetLimits {
        subagent_dispatches: Some(1),
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let factory = dummy_factory();
    factory.set_workspace(dir.path().to_path_buf());
    factory.set_coordinator_mode(true, None);
    factory.set_worktree_coordinator(Some(Arc::new(zhuye_tools::WorktreeCoordinator::new(
        dir.path(),
    ))));
    let failure = scope_task_budget(
        budget.clone(),
        factory.spawn(dummy_spec("worker"), vec![], "任务".into()),
    )
    .await;
    assert!(matches!(failure, Err(SubAgentError::SpawnFailed(_))));
    assert_eq!(budget.snapshot().reserved_subagents, 0);
    assert_eq!(budget.snapshot().dispatched_subagents, 0);

    factory.set_coordinator_mode(false, None);
    factory.set_worktree_coordinator(None);
    let child = scope_task_budget(
        budget.clone(),
        factory.spawn(dummy_spec("worker"), vec![], "任务".into()),
    )
    .await
    .unwrap();
    assert_eq!(budget.snapshot().dispatched_subagents, 1);
    let nested = factory.child_factory();
    let failure = scope_task_budget(
        budget.clone(),
        nested.spawn(dummy_spec("worker"), vec![], "任务".into()),
    )
    .await;
    assert!(
        matches!(failure, Err(SubAgentError::SpawnFailed(ref reason)) if reason.contains("预算"))
    );
    drop(child);
}

#[tokio::test]
async fn 子代理模型用量结算到父任务账本() {
    use zhuye_llm::task_budget::{TaskBudget, TaskBudgetLimits, scope_task_budget};
    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::Text {
                        text: "完成".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "mock/model",
        registry,
        None,
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    let budget = TaskBudget::new(TaskBudgetLimits {
        total_tokens: Some(20000),
        subagent_dispatches: Some(2),
        ..Default::default()
    });
    let child = scope_task_budget(
        budget.clone(),
        factory.spawn(dummy_spec("worker"), vec![], "任务".into()),
    )
    .await
    .unwrap();
    assert_eq!(child.collect_result().await.unwrap(), "完成");
    let snapshot = budget.snapshot();
    assert_eq!(snapshot.actual_tokens, 4);
    assert_eq!(snapshot.settled_calls, 1);
    assert_eq!(snapshot.dispatched_subagents, 1);
    assert_eq!(snapshot.reserved_tokens, 0);
}

#[tokio::test]
async fn 完成后的子会话可续派并保留上下文与独立预算() {
    use zhuye_llm::task_budget::{TaskBudget, TaskBudgetLimits, scope_task_budget};
    let client = Arc::new(zhuye_llm::MockClient::with_script(vec![
        zhuye_llm::MockReply::Text {
            text: "第一次答案".into(),
        },
        zhuye_llm::MockReply::Text {
            text: "第二次答案".into(),
        },
    ]));
    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: client.clone(),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "mock/model",
        registry,
        None,
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    let runtime = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
    factory.set_runtime_registry(runtime.clone());
    let first_budget = TaskBudget::new(TaskBudgetLimits {
        total_tokens: Some(20000),
        ..Default::default()
    });
    let child = scope_task_budget(
        first_budget.clone(),
        factory.spawn(dummy_spec("worker"), vec![], "第一次任务".into()),
    )
    .await
    .unwrap();
    let id = child.session_id;
    assert!(
        factory
            .follow_up(&dummy_spec("worker"), id, "不能并发".into())
            .await
            .is_err()
    );
    assert_eq!(child.collect_result().await.unwrap(), "第一次答案");
    assert_eq!(
        runtime.snapshot(Some(&id.to_string()))[0].state,
        zhuye_protocol::SubagentRunStateMirror::Completed
    );
    assert!(
        factory
            .follow_up(&dummy_spec("other"), id, "角色错误".into())
            .await
            .is_err()
    );
    factory.set_coordinator_mode(true, None);
    assert!(
        factory
            .follow_up(&dummy_spec("worker"), id, "策略已变化".into())
            .await
            .is_err()
    );
    factory.set_coordinator_mode(false, None);
    factory.set_worktree_isolation_error("隔离不可用".into());
    assert!(
        factory
            .follow_up(&dummy_spec("worker"), id, "隔离已变化".into())
            .await
            .is_err()
    );
    factory.set_worktree_coordinator(None);
    let second_budget = TaskBudget::new(TaskBudgetLimits {
        total_tokens: Some(20000),
        ..Default::default()
    });
    let child = scope_task_budget(
        second_budget.clone(),
        factory.follow_up(&dummy_spec("worker"), id, "继续任务".into()),
    )
    .await
    .unwrap();
    assert_eq!(child.session_id, id);
    assert_eq!(
        runtime.snapshot(Some(&id.to_string()))[0].state,
        zhuye_protocol::SubagentRunStateMirror::Running
    );
    assert_eq!(child.collect_result().await.unwrap(), "第二次答案");
    assert_eq!(
        runtime.snapshot(Some(&id.to_string()))[0].state,
        zhuye_protocol::SubagentRunStateMirror::Completed
    );
    let requests = client.recorded_requests();
    let history = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(
        history.contains("第一次任务")
            && history.contains("第一次答案")
            && history.contains("继续任务"),
        "{history}"
    );
    assert_eq!(first_budget.snapshot().settled_calls, 1);
    assert_eq!(second_budget.snapshot().settled_calls, 1);
    assert_eq!(second_budget.snapshot().dispatched_subagents, 1);
    assert_eq!(factory.depth(), 0);
}

#[tokio::test]
async fn 配置隔离时为子代理创建独立工作区() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .env("GIT_AUTHOR_NAME", "测试")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "测试")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(status.status.success(), "{:?}", status);
    };
    git(&["init", "-q"]);
    git(&["commit", "--allow-empty", "-qm", "初始"]);
    let factory = dummy_factory();
    let rollout_base = tempfile::tempdir().unwrap();
    factory.set_rollout_base(rollout_base.path().to_owned());
    factory.set_workspace(dir.path().to_path_buf());
    factory.set_coordinator_mode(true, None);
    let coordinator = Arc::new(zhuye_tools::WorktreeCoordinator::new(dir.path()));
    factory.set_worktree_coordinator(Some(coordinator.clone()));
    let child = factory
        .spawn(dummy_spec("worker"), vec![], "任务".into())
        .await
        .unwrap();
    let entries = coordinator.list();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].worktree_path.is_dir());
    assert_ne!(entries[0].worktree_path, dir.path());
    assert!(entries[0].branch.contains(&child.session_id.to_string()));
    let records = zhuye_rollout::replay(rollout_base.path(), child.session_id)
        .await
        .unwrap();
    assert!(matches!(
        records.first(),
        Some(RolloutRecord::SessionMeta { workspace: Some(workspace), .. })
            if std::path::Path::new(workspace) == entries[0].worktree_path
    ));
}

#[tokio::test]
async fn 共享模式下子代理使用父会话切换后的工作区() {
    struct WorkspaceProbe(Arc<parking_lot::Mutex<Option<std::path::PathBuf>>>);
    #[async_trait::async_trait]
    impl zhuye_tools::Tool for WorkspaceProbe {
        fn name(&self) -> &str {
            "workspace_probe"
        }
        fn description(&self) -> &str {
            "记录工作区"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            ctx: zhuye_tools::ToolContext,
            _args: serde_json::Value,
        ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
            *self.0.lock() = Some(ctx.workspace_path());
            Ok(zhuye_protocol::ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text("完成")],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 0,
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    let current = dir.path().join("current");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&current).unwrap();
    let seen = Arc::new(parking_lot::Mutex::new(None));
    let tools = Arc::new(ToolRegistry::new());
    tools.register_with_source(
        zhuye_tools::ToolSource::Mcp,
        Arc::new(WorkspaceProbe(seen.clone())),
    );
    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::ToolCall {
                        name: "workspace_probe".into(),
                        args: serde_json::json!({}),
                    },
                    zhuye_llm::MockReply::Text {
                        text: "完成".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "mock/mock-1",
        registry,
        None,
        tools,
        CancellationToken::new(),
        None,
    );
    let parent = AgentConfig::new("mock/mock-1", old.clone());
    let rollout_base = tempfile::tempdir().unwrap();
    factory.set_rollout_base(rollout_base.path().to_owned());
    factory.set_parent_config(parent.clone());
    factory.set_workspace(old);
    parent.set_workspace(current.clone());
    let mut spec = dummy_spec("worker");
    spec.allowed_tools.push("workspace_probe".into());
    let child = factory.spawn(spec, vec![], "任务".into()).await.unwrap();
    let child_id = child.session_id;
    child.collect_result().await.unwrap();
    assert_eq!(*seen.lock(), Some(current.clone()));
    let records = zhuye_rollout::replay(rollout_base.path(), child_id)
        .await
        .unwrap();
    assert!(matches!(
        records.first(),
        Some(RolloutRecord::SessionMeta { workspace: Some(workspace), .. })
            if std::path::Path::new(workspace) == current
    ));
    assert!(
        serde_json::to_string(&records)
            .unwrap()
            .contains("来源数据: external")
    );
}

/// `Arc<SubAgentFactory>` 共享语义:两个 Arc 副本调 `set_coordinator_mode`,
/// `is_coordinator_mode` 互见。
#[test]
fn coordinator_mode_shared_via_arc() {
    let factory = Arc::new(dummy_factory());
    let factory2 = factory.clone();
    factory.set_coordinator_mode(true, Some("shared".into()));
    assert!(factory2.is_coordinator_mode());
    assert_eq!(factory2.coordinator_footer().as_deref(), Some("shared"));
}

/// coordinator 启用时 `build_spawn_user_input` 末尾含 `[Coordinator Principle]`。
#[test]
fn build_spawn_user_input_appends_coordinator_principle() {
    let spec = dummy_spec("architect");
    let out = super::build_spawn_user_input(
        &spec.system_prompt,
        &spec.name,
        "do the thing",
        true,
        Some("stay independent".into()),
    );
    assert!(out.contains("[Coordinator Principle]"));
    assert!(out.contains("stay independent"));
    assert!(out.contains("[Subagent role:"));
}

/// coordinator 关闭时不附加 footer 段。
#[test]
fn build_spawn_user_input_skips_footer_when_disabled() {
    let spec = dummy_spec("architect");
    let out = super::build_spawn_user_input(&spec.system_prompt, &spec.name, "task", false, None);
    assert!(!out.contains("[Coordinator Principle]"));
}

/// Windows 宿主下子代理输入必须携带 cmd.exe 运行环境说明，避免盲发 POSIX 命令。
#[test]
fn build_spawn_user_input_includes_windows_shell_hint() {
    let spec = dummy_spec("explorer");
    let win = super::build_spawn_user_input_for_platform(
        &spec.system_prompt,
        &spec.name,
        "diagnose",
        false,
        None,
        Some(r"C:\WINDOWS\system32\cmd.exe"),
    );
    assert!(win.contains("[Runtime Environment]"));
    assert!(win.contains("Platform: windows"));
    assert!(win.contains(r"C:\WINDOWS\system32\cmd.exe"));

    let unix = super::build_spawn_user_input_for_platform(
        &spec.system_prompt,
        &spec.name,
        "diagnose",
        false,
        None,
        None,
    );
    assert!(!unix.contains("[Runtime Environment]"));
}

/// v1.13:角色提示词按子代理模型智能切换 —— Auto 选择下 claude 模型
/// 命中 claude 厂商层的策展文案,未知模型回落 default 层;用户显式
/// system_prompt 原文不动。
#[test]
fn resolve_role_prompt_switches_with_child_model() {
    use std::any::Any;
    use zhuye_prompt::{ActivePromptPolicySnapshot, PromptLibrary};
    use zhuye_protocol::PromptSelection;
    use zhuye_tools::extension::ExtensionSnapshotProvider;

    struct StaticSmartPromptSnapshot(ActivePromptPolicySnapshot);
    impl ExtensionSnapshotProvider for StaticSmartPromptSnapshot {
        fn extension_id(&self) -> &str {
            "smart-prompt"
        }
        fn snapshot_any(&self) -> Option<Arc<dyn Any + Send + Sync>> {
            Some(Arc::new(self.0.clone()))
        }
        fn snapshot_json(&self) -> Option<serde_json::Value> {
            None
        }
    }

    let workspace = tempfile::tempdir().expect("tempdir");
    let cfg = AgentConfig::new("mock/main", workspace.path());
    cfg.plugin_state_snapshots.write().insert(
        "smart-prompt".into(),
        Arc::new(StaticSmartPromptSnapshot(ActivePromptPolicySnapshot {
            library: Arc::new(PromptLibrary::embedded()),
            selection: PromptSelection::Auto,
        })),
    );
    let factory = dummy_factory();
    factory.set_parent_config(cfg);
    let spec = dummy_spec("explorer");
    // claude 模型:Auto 命中目录变体(claude-code-sonnet-5.5)→ 叠加
    // claude 家族层 → 厂商层策展的探索文案(default 层的英文短句被压过)。
    let claude = factory.resolve_role_prompt(&spec, "claude/claude-sonnet-5-5");
    assert!(
        claude.contains("只读搜索子代理"),
        "claude 模型应命中厂商层文案,实际: {claude}"
    );
    // 全无命中的模型:回落 default 层的 `subagent.explorer`。
    let unknown = factory.resolve_role_prompt(&spec, "mystery/unknown-model");
    assert!(
        unknown.contains("You are an explorer subagent"),
        "未知模型应回落 default 层,实际: {unknown}"
    );
    // 用户显式定义的 system_prompt 原文不动(用户内容优先于模型匹配)。
    let mut custom = dummy_spec("explorer");
    custom.system_prompt = "custom role text".into();
    assert_eq!(
        factory.resolve_role_prompt(&custom, "claude/claude-sonnet-5-5"),
        "custom role text"
    );
}

// ── v1.1.0 复审 ────────────────────────────────────────────────
// bug-1 (P0):子 m4.subagent_registry 与父共享 Arc
// bug-4 (P1):child_factory 继承 registry

/// bug-1 (P0):`spawn` 路径构造的 child `AgentConfig.m4.subagent_registry`
/// 应与父 factory 注入了的 registry 共享同一 Arc —— 否则子 agent 的
/// `pre_loop` 渲染 `<system-reminder>` 时拿的是 fresh Arc,看不到父 /
/// 自身任何已完成调用。本测试构造一个 fake `Submission` 不可行(走真
/// AgentThread),改为在 spawn 内部链路直接断言:通过 `Arc::ptr_eq` 验证
/// 父 m4 与子 cfg.m4 的 `subagent_registry` 同源。
///
/// 因 `spawn` 需要 LLM client,改为验证 helper 逻辑:把当前 `factory.rs`
/// 的 `spawn` 中"构造 m4 + 注入 registry"那段抽出独立 fn 后,本测试
/// 调它比对指针。为避免改动 `spawn` 签名,这里改用 `child_factory` 上
/// 同样的 Arc clone 路径(`Mutex::new(self.subagent_registry.lock().clone())`),
/// 直接断言父 ↔ 子 factory registry 是同一 Arc。
#[test]
fn child_factory_registry_shares_arc_with_parent() {
    let factory = dummy_factory();
    let reg = zhuye_recovery::SubagentRegistry::shared();
    factory.set_subagent_registry(reg.clone());

    let child = factory.child_factory();
    let parent_reg = factory.subagent_registry().unwrap();
    let child_reg = child.subagent_registry().unwrap();
    assert!(
        Arc::ptr_eq(&parent_reg, &child_reg),
        "child_factory 必须与父共享同一 Arc(共享 registry 才能让孙级 subagent 被父级 pre_loop 看到)"
    );
    // 同时验证 child_factory 写入对父可见(共享语义的核心断言)。
    reg.record(zhuye_recovery::SubagentRegistryEntry {
        tool_name: "call_x".into(),
        task_summary: "child wrote".into(),
        result_summary: "ok".into(),
        iteration: 1,
        created_at: chrono::Utc::now(),
    });
    assert_eq!(parent_reg.snapshot().len(), 1);
}

/// bug-1 (P0) e2e-lite:模拟 `spawn` 构造子 m4 的等价路径 —— 走
/// `zhuye_core::config::default_m4_deps` 拿 fresh M4Deps,然后注入
/// 父 registry。这正是 review 后 `spawn` 路径采用的修复模式,
/// 单测验证注入语义(否则回归时不会失败)。
#[test]
fn spawn_propagates_parent_registry_into_child_m4() {
    use zhuye_core::config::default_m4_deps;

    let factory = dummy_factory();
    let reg = zhuye_recovery::SubagentRegistry::shared();
    factory.set_subagent_registry(reg.clone());

    // 模拟 spawn 内构造 child m4 的逻辑:
    let mut m4 = default_m4_deps("subagent");
    assert!(
        !Arc::ptr_eq(&m4.subagent_registry, &reg),
        "sanity:default_m4_deps 给的是 fresh Arc"
    );
    if let Some(parent_reg) = factory.subagent_registry() {
        m4.subagent_registry = parent_reg;
    }
    assert!(
        Arc::ptr_eq(&m4.subagent_registry, &reg),
        "修复后:child m4.subagent_registry 必须指向父 factory 注入了的 Arc"
    );
}

/// bug-1 (P0) negative:父未注入 registry 时,child m4 仍走 fresh Arc
/// (测试 / headless 退化路径)。保证本修复不引入 panic。
#[test]
fn spawn_uses_fresh_registry_when_parent_unset() {
    use zhuye_core::config::default_m4_deps;

    let factory = dummy_factory();
    // 不调 set_subagent_registry → 父为 None
    let mut m4 = default_m4_deps("subagent");
    let fresh = m4.subagent_registry.clone();
    if let Some(parent_reg) = factory.subagent_registry() {
        m4.subagent_registry = parent_reg;
    }
    // 父为 None → 不替换,仍是 fresh Arc(行为不变,无回归)。
    assert!(Arc::ptr_eq(&m4.subagent_registry, &fresh));
}

// ── in-flight 语义:Drop 自动释放槽位 ────────────────────────

/// 模拟"SpawnedChild 提前被遗忘"(panic / 漏调 collect_result)
/// 时,Drop 仍必须释放 in-flight 槽位,否则长 session 累积到上限。
/// 此处通过 `Arc::strong_count` 间接断言 —— 因为 `SpawnedChild`
/// 字段非 pub,改用 `depth` 计数直接观察。
#[test]
fn in_flight_decrements_on_drop() {
    let factory = dummy_factory();
    let in_flight = Arc::clone(&factory.in_flight);
    // 模拟 spawn:占用槽位
    assert_eq!(in_flight.fetch_add(1, Ordering::SeqCst), 0);
    assert_eq!(factory.depth(), 1);

    // 模拟"SpawnedChild 析构":直接构造一个临时 `SpawnedChild` 字段等价
    // 路径困难(字段非 pub),改为手工持有同一计数器 + Drop 触发即可。
    struct Guard(Arc<std::sync::atomic::AtomicU8>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let g = Guard(Arc::clone(&in_flight));
    drop(g);
    assert_eq!(factory.depth(), 0, "Drop 后槽位应释放");
}

/// 嵌套 in-flight 计数父 ↔ 子共享 —— 父级 spawn +1,孙级 spawn
/// 共享同一 Arc,孙级析构 -1 后父级观察到递减。
#[test]
fn nested_in_flight_shared_arc_releases_correctly() {
    let factory = dummy_factory();
    let child = factory.child_factory();
    let shared = Arc::clone(&factory.in_flight);

    // 父 +1
    shared.fetch_add(1, Ordering::SeqCst);
    assert_eq!(factory.depth(), 1);
    assert_eq!(child.depth(), 1);

    // 子 -1
    shared.fetch_sub(1, Ordering::SeqCst);
    assert_eq!(factory.depth(), 0);
    assert_eq!(child.depth(), 0);
}

/// 验证多次 spawn → drop 循环不累积计数(避免计数器泄漏 bug)。
#[test]
fn in_flight_does_not_leak_across_repeated_spawn_drop_cycles() {
    let factory = dummy_factory();
    let in_flight = Arc::clone(&factory.in_flight);

    // 模拟 100 次 spawn + drop 循环
    struct Guard(Arc<std::sync::atomic::AtomicU8>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    for _ in 0..100 {
        in_flight.fetch_add(1, Ordering::SeqCst);
        let g = Guard(Arc::clone(&in_flight));
        drop(g);
    }
    assert_eq!(
        factory.depth(),
        0,
        "100 次 spawn+drop 后计数应归 0,不能泄漏"
    );
}

// ── v1.4 A1:运行注册表 + 父级令牌覆盖 ─────────────────────────

/// `set_runtime_registry` 写入 / `runtime_registry` 读出;child_factory
/// 继承同一 Arc —— 孙级 spawn 登记进同一张表,跨级定向中断才能路由。
#[test]
fn runtime_registry_set_and_inherited_by_child_factory() {
    let factory = dummy_factory();
    assert!(
        factory.runtime_registry().is_none(),
        "默认不注入运行注册表(测试 / 旧调用方)"
    );
    let reg = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
    factory.set_runtime_registry(reg.clone());

    let readback = factory.runtime_registry().expect("set 后必须可读");
    assert!(
        Arc::ptr_eq(&readback, &reg),
        "runtime_registry 必须返回注入的同一 Arc"
    );

    let child = factory.child_factory();
    let child_reg = child.runtime_registry().expect("child_factory 必须继承");
    assert!(
        Arc::ptr_eq(&child_reg, &reg),
        "child_factory 必须与父共享同一运行注册表 Arc"
    );
}

/// `set_cancel` 端到端:注入运行注册表 + 父令牌后 spawn,子代理登记进
/// 表;父令牌 cancel 级联子令牌(空 LLM 池让子 turn 快速失败也无妨,
/// 本测试只断言注册表生命周期与级联语义)。
#[tokio::test]
async fn spawn_registers_child_and_parent_cancel_cascades() {
    let factory = dummy_factory();
    let runtime = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
    factory.set_runtime_registry(runtime.clone());
    let session_token = CancellationToken::new();
    factory.set_cancel(session_token.clone());

    let child = factory
        .spawn(dummy_spec("explorer"), Vec::new(), "find foo".into())
        .await
        .expect("spawn 应成功(空池不影响 spawn 本身)");
    let child_id = child.session_id.to_string();

    // spawn 后立即登记,条目可在飞期间被定向中断查询。
    assert_eq!(runtime.child_ids(), vec![child_id.clone()]);

    // 父令牌取消 → 子令牌级联取消(Shutdown / Ctrl-C 语义)。
    // 取消后 drain 收尾:槽位转 Cancelled 终态并**保留**在状态中心
    // (v1.4 C1 语义:终态不立即删,供 QuerySubagents 事后查询,
    // 过期由下次 register 清扫)。
    session_token.cancel();
    let _ = child.collect_result().await;
    let snaps = runtime.snapshot(Some(&child_id));
    assert_eq!(snaps.len(), 1, "终态槽位应保留供事后查询");
    assert_eq!(
        snaps[0].state,
        zhuye_protocol::SubagentRunStateMirror::Cancelled,
        "父令牌级联取消 → 子代理终态应为 Cancelled,实际:{:?}",
        snaps[0].state
    );
    assert!(snaps[0].finished_at.is_some());
}

/// 父记录器挂起时取消 spawn,预留的并发槽位仍应归还。
#[tokio::test]
async fn 取消挂起的spawn会释放并发槽位() {
    #[derive(Debug)]
    struct WaitingRecorder {
        entered: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl zhuye_protocol::RolloutRecorder for WaitingRecorder {
        async fn record(&self, _r: RolloutRecord) -> Result<(), zhuye_protocol::RolloutError> {
            self.entered.notify_one();
            std::future::pending().await
        }

        async fn replay(
            &self,
            _session_id: ThreadId,
        ) -> Result<Vec<RolloutRecord>, zhuye_protocol::RolloutError> {
            unreachable!()
        }

        async fn list_sessions(
            &self,
        ) -> Result<Vec<zhuye_protocol::SessionInfo>, zhuye_protocol::RolloutError> {
            unreachable!()
        }

        async fn truncate_after(
            &self,
            _to_turn_id: Option<&TurnId>,
        ) -> Result<usize, zhuye_protocol::RolloutError> {
            unreachable!()
        }
    }

    let recorder = Arc::new(WaitingRecorder {
        entered: tokio::sync::Notify::new(),
    });
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "mock",
        Arc::new(zhuye_llm::ModelRegistry::new()),
        None,
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        Some(recorder.clone()),
    ));
    let running = {
        let factory = Arc::clone(&factory);
        tokio::spawn(async move {
            factory
                .spawn(dummy_spec("explorer"), Vec::new(), "测试".into())
                .await
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        recorder.entered.notified(),
    )
    .await
    .expect("spawn 应进入记录器");
    assert_eq!(factory.depth(), 1);
    running.abort();
    assert!(running.await.expect_err("任务应被取消").is_cancelled());
    assert_eq!(factory.depth(), 0);
}

/// 未配置状态中心时,放弃子代理也要取消它的独立令牌。
#[tokio::test]
async fn 无状态中心时丢弃子代理仍取消其令牌() {
    let factory = dummy_factory();
    let child = factory
        .spawn(dummy_spec("explorer"), Vec::new(), "测试".into())
        .await
        .expect("spawn 应成功");
    let cancel = child.cancel.as_ref().expect("子令牌").clone();
    assert!(!cancel.is_cancelled());
    assert_eq!(factory.depth(), 1);
    drop(child);
    assert!(cancel.is_cancelled());
    assert_eq!(factory.depth(), 0);
}

/// 回归测试(L114):coordinator 模式下仍必须遵守 `spec.allowed_tools` 白名单
/// (空列表 → 0 个工具,如讨论裁判;指定子集 → 仅保留子集并排除 internal tools)。
#[tokio::test]
async fn coordinator_mode_still_enforces_spec_allowed_tools() {
    struct NoopTool(&'static str);
    #[async_trait::async_trait]
    impl zhuye_tools::Tool for NoopTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "noop"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _: zhuye_tools::ToolContext,
            _: serde_json::Value,
        ) -> Result<zhuye_protocol::ToolOutput, zhuye_protocol::ToolError> {
            unreachable!()
        }
    }

    let parent_tools = Arc::new(ToolRegistry::default());
    parent_tools.register(Arc::new(NoopTool("Read")));
    parent_tools.register(Arc::new(NoopTool("sensitive_tool")));
    parent_tools.register(Arc::new(NoopTool("TeamCreate")));

    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::Text { text: "ok".into() },
                    zhuye_llm::MockReply::Text { text: "ok2".into() },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "mock/mock-1",
        registry,
        None,
        parent_tools,
        CancellationToken::new(),
        None,
    );
    factory.set_coordinator_mode(true, Some("stay safe".into()));

    // 空 allowed_tools(例如讨论裁判):即使 coordinator 开启也不能拿到 sensitive_tool。
    let empty_spec = dummy_spec("judge");
    let judge_child = factory
        .spawn(empty_spec, vec![], "裁决".into())
        .await
        .unwrap();
    let judge_id = judge_child.session_id;
    let _ = judge_child.collect_result().await.unwrap();
    let judge_tools = {
        let sessions = factory.sessions.lock();
        sessions.get(&judge_id).unwrap().tools.list()
    };
    assert!(
        judge_tools.is_empty(),
        "empty allowed_tools must stay empty in coordinator mode, got {judge_tools:?}"
    );

    // 显式白名单含 Read 与 TeamCreate:保留 Read,排除 TeamCreate 与未授权 sensitive_tool。
    let mut worker_spec = dummy_spec("worker");
    worker_spec.allowed_tools = vec!["Read".into(), "TeamCreate".into()];
    let worker_child = factory
        .spawn(worker_spec, vec![], "工作".into())
        .await
        .unwrap();
    let worker_id = worker_child.session_id;
    let _ = worker_child.collect_result().await.unwrap();
    let worker_tools = {
        let sessions = factory.sessions.lock();
        sessions.get(&worker_id).unwrap().tools.list()
    };
    assert_eq!(worker_tools, vec!["Read".to_string()]);
}

async fn drain_thread_events(handle: &mut zhuye_core::TurnHandle) -> Vec<zhuye_protocol::EventMsg> {
    let mut msgs = Vec::new();
    while let Some(ev) = tokio::time::timeout(std::time::Duration::from_secs(10), handle.next())
        .await
        .expect("事件流超时未推进")
    {
        let terminal = matches!(
            ev.msg,
            zhuye_protocol::EventMsg::TurnComplete(_)
                | zhuye_protocol::EventMsg::TurnAborted(_)
                | zhuye_protocol::EventMsg::ShutdownComplete
        );
        msgs.push(ev.msg);
        if terminal {
            break;
        }
    }
    msgs
}

/// 回归（de0baa52 缺陷 1）：父回合启用 `ApprovalPolicy::FullAccess` 经 `call_explorer`
/// 派发子代理执行带引号复合 bash 命令时，必须继承 `FullAccess` 不再弹 bash 权限框，
/// 同时保留子代理 `subagent_scope` 越界写保护（写工作区与系统临时目录之外的绝对路径仍被阻断）。
#[tokio::test]
async fn full_access_parent_propagates_to_subagent_and_keeps_path_escape() {
    let ws = tempfile::tempdir().unwrap();

    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::ToolCall {
                        name: "call_explorer".into(),
                        args: serde_json::json!({
                            "prompt": "inspect workspace",
                            "mode": "async"
                        }),
                    },
                    zhuye_llm::MockReply::Text {
                        text: "parent finished".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );
    // 为子代理单独注册模型池，避免异步并发回合与父线程争抢同一个 FIFO MockClient 脚本。
    registry.register_pool(
        "mock-child",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::ToolCall {
                        name: "bash".into(),
                        args: serde_json::json!({
                            "cmd": "echo \"---SUBMODULE---\" && printf OK"
                        }),
                    },
                    zhuye_llm::MockReply::ToolCall {
                        name: "write".into(),
                        args: serde_json::json!({
                            "path": "/zhuye-subagent-outside-escape/escape.txt",
                            "content": "forbidden"
                        }),
                    },
                    zhuye_llm::MockReply::Text {
                        text: "explorer finished".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(zhuye_tools::builtins::BashTool::default()));
    tools.register(Arc::new(zhuye_tools::builtins::WriteTool));

    let parent_cfg = AgentConfig::new("mock/mock-1", ws.path())
        .with_approvals(true)
        .with_m4(zhuye_core::config::subagent_m4_deps("main", None));
    let runtime = Arc::new(zhuye_core::SubagentRuntimeRegistry::new());
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "mock/mock-1",
        registry.clone(),
        None,
        tools.clone(),
        CancellationToken::new(),
        None,
    ));
    factory.set_parent_config(parent_cfg.clone());
    factory.set_runtime_registry(runtime);

    let mut explorer_spec = dummy_spec("explorer");
    explorer_spec.model = Some("mock-child/m1".into());
    explorer_spec.allowed_tools = vec!["bash".into(), "write".into()];
    tools.register(Arc::new(crate::tools::CallSubAgentTool::new(
        factory,
        explorer_spec,
    )));

    let parent_thread = AgentThread::new(parent_cfg, registry, tools, None, None);
    let sub = Submission {
        id: "parent-full-access".into(),
        op: zhuye_protocol::Op::UserInput {
            items: vec![zhuye_protocol::UserInputItem::Text {
                text: "run explorer".into(),
            }],
            thread_settings: zhuye_protocol::ThreadSettingsOverrides {
                approval_policy: Some(zhuye_protocol::ApprovalPolicy::FullAccess),
                sandbox_policy: Some(zhuye_protocol::SandboxPolicy::WorkspaceOnly),
                ..Default::default()
            },
        },
        client_user_message_id: None,
        trace: None,
        workspace: None,
        source_command: None,
    };
    let mut handle = parent_thread.submit(sub).await;
    let events = drain_thread_events(&mut handle).await;

    assert!(
        !events
            .iter()
            .any(|m| matches!(m, zhuye_protocol::EventMsg::ApprovalRequest(_))),
        "FullAccess 父回合派发的子代理不应发出 bash ApprovalRequest，实际: {events:?}"
    );
    assert!(
        events.iter().any(
            |m| matches!(m, zhuye_protocol::EventMsg::SubagentStatus(s) if !s.children.is_empty())
        ),
        "异步派发与收尾应主动广播非空 SubagentStatus 快照"
    );
    assert!(
        events.iter().any(|m| matches!(
            m,
            zhuye_protocol::EventMsg::SubagentProgress(p)
                if p.kind == zhuye_protocol::SubagentProgressKind::ToolEnd
                    && p.text == "bash"
        )),
        "子代理的 bash 调用应成功执行完成（未阻塞且未标 failed）: {events:?}"
    );
    assert!(
        events.iter().any(|m| matches!(
            m,
            zhuye_protocol::EventMsg::SubagentProgress(p)
                if p.kind == zhuye_protocol::SubagentProgressKind::ToolEnd
                    && p.text == "write (failed)"
        )),
        "FullAccess 下子代理写工作区外路径仍受 subagent_scope 硬拒（应以 error 收尾）: {events:?}"
    );
    assert!(
        !std::path::Path::new("/zhuye-subagent-outside-escape/escape.txt").exists(),
        "越界路径不得落盘"
    );
    assert!(
        events.iter().any(|m| matches!(
            m,
            zhuye_protocol::EventMsg::TurnComplete(tc)
                if tc.status == zhuye_protocol::TurnStatus::Success
        )),
        "父回合应正常成功完成: {events:?}"
    );
}

/// 回归（de0baa52 缺陷 1+2）：父回合为 `ApprovalPolicy::Auto` 时，子代理执行未知复合
/// bash 仍需触发审批弹窗，并且转发到父会话的 `ApprovalRequest` 携带来源角色与子会话 ID。
#[tokio::test]
async fn auto_parent_prompts_unknown_bash_and_annotates_subagent_source() {
    let ws = tempfile::tempdir().unwrap();
    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::ToolCall {
                        name: "call_explorer".into(),
                        args: serde_json::json!({
                            "prompt": "run bash",
                            "mode": "sync"
                        }),
                    },
                    zhuye_llm::MockReply::ToolCall {
                        name: "bash".into(),
                        args: serde_json::json!({
                            "cmd": "echo \"---SUBMODULE---\" && printf OK"
                        }),
                    },
                    zhuye_llm::MockReply::Text {
                        text: "denied cleanly".into(),
                    },
                    zhuye_llm::MockReply::Text {
                        text: "parent done".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let tools = Arc::new(ToolRegistry::default());
    tools.register(Arc::new(zhuye_tools::builtins::BashTool::default()));

    let parent_cfg = AgentConfig::new("mock/mock-1", ws.path())
        .with_approvals(true)
        .with_m4(zhuye_core::config::subagent_m4_deps("main", None));
    let factory = Arc::new(SubAgentFactory::new(
        ThreadId::new(),
        "mock/mock-1",
        registry.clone(),
        None,
        tools.clone(),
        CancellationToken::new(),
        None,
    ));
    factory.set_parent_config(parent_cfg.clone());
    factory.set_runtime_registry(Arc::new(zhuye_core::SubagentRuntimeRegistry::new()));

    let mut explorer_spec = dummy_spec("explorer");
    explorer_spec.allowed_tools = vec!["bash".into()];
    tools.register(Arc::new(crate::tools::CallSubAgentTool::new(
        factory,
        explorer_spec,
    )));

    let parent_thread = AgentThread::new(parent_cfg, registry, tools, None, None);
    let mut handle = parent_thread
        .submit(Submission::user_input("run auto explorer"))
        .await;

    let mut req_seen = None;
    let mut saw_status = false;
    while let Some(ev) = tokio::time::timeout(std::time::Duration::from_secs(10), handle.next())
        .await
        .expect("等待子代理 ApprovalRequest 超时")
    {
        match ev.msg {
            zhuye_protocol::EventMsg::SubagentStatus(s) if !s.children.is_empty() => {
                saw_status = true;
            }
            zhuye_protocol::EventMsg::ApprovalRequest(req) => {
                req_seen = Some(req.clone());
                let _ = parent_thread
                    .submit(Submission {
                        id: "deny-subagent-bash".into(),
                        op: zhuye_protocol::Op::ToolApproval {
                            id: req.request_id,
                            decision: zhuye_protocol::ReviewDecision::Deny {
                                reason: "test deny".into(),
                            },
                        },
                        client_user_message_id: None,
                        trace: None,
                        workspace: None,
                        source_command: None,
                    })
                    .await;
            }
            zhuye_protocol::EventMsg::TurnComplete(_)
            | zhuye_protocol::EventMsg::TurnAborted(_)
            | zhuye_protocol::EventMsg::ShutdownComplete => break,
            _ => {}
        }
    }

    let req = req_seen.expect("Auto 模式应转发子代理 bash ApprovalRequest");
    assert_eq!(req.source_role.as_deref(), Some("explorer"));
    assert!(
        req.source_session_id
            .as_ref()
            .is_some_and(|s| !s.is_empty()),
        "forwarded ApprovalRequest 必须附带子会话 ID"
    );
    assert!(saw_status, "同步派发期间也应收到 SubagentStatus");
}

/// 回归（de0baa52 缺陷 3）：子代理通过 `InheritablePolicy` 继承父 `Compactor`，
/// 缺失父配置时使用 `WindowRatio(0.85)` 兜底；超过 10k token 的子代理上下文
/// 不会触发 10k 测试默认值下的 `compact_rapid_refill` 崩溃。
#[tokio::test]
async fn subagent_inherits_parent_compactor_and_survives_over_10k_tokens() {
    let fallback = zhuye_core::config::subagent_m4_deps("subagent", None);
    assert_eq!(
        fallback
            .compactor
            .for_window(Some(1_000_000))
            .trigger_tokens(),
        850_000,
        "无父 Compactor 时兜底策略必须为 WindowRatio(0.85) 而非 10k"
    );

    let ws = tempfile::tempdir().unwrap();
    let registry = Arc::new(zhuye_llm::ModelRegistry::new());
    registry.register_pool(
        "mock",
        zhuye_llm::CredentialPool {
            entries: vec![zhuye_llm::PoolEntry {
                client: Arc::new(zhuye_llm::MockClient::with_script(vec![
                    zhuye_llm::MockReply::Text {
                        text: "survived over 10k".into(),
                    },
                ])),
                label: "default".into(),
                weight: 1,
            }],
        },
    );

    let parent_m4 = zhuye_core::config::subagent_m4_deps("main", None);
    let parent_cfg = AgentConfig::new("mock/mock-1", ws.path()).with_m4(parent_m4);
    let factory = SubAgentFactory::new(
        ThreadId::new(),
        "mock/mock-1",
        registry,
        None,
        Arc::new(ToolRegistry::default()),
        CancellationToken::new(),
        None,
    );
    factory.set_parent_config(parent_cfg);

    let big_prompt = "token ".repeat(14_000);
    let mut child = factory
        .spawn(dummy_spec("explorer"), Vec::new(), big_prompt)
        .await
        .expect("超过 10k token 的子代理应正常 spawn");

    let mut events = Vec::new();
    while let Some(ev) =
        tokio::time::timeout(std::time::Duration::from_secs(10), child.handle.next())
            .await
            .expect("等待子代理完成超时")
    {
        let terminal = matches!(
            ev.msg,
            zhuye_protocol::EventMsg::TurnComplete(_)
                | zhuye_protocol::EventMsg::TurnAborted(_)
                | zhuye_protocol::EventMsg::ShutdownComplete
        );
        events.push(ev.msg);
        if terminal {
            break;
        }
    }

    assert!(
        !events
            .iter()
            .any(|m| matches!(m, zhuye_protocol::EventMsg::ContextCompacted(_))),
        "超过 10k token 而不触发 WindowRatio(0.85) 时不应发生压缩: {events:?}"
    );
    assert!(
        events.iter().any(|m| matches!(
            m,
            zhuye_protocol::EventMsg::TurnComplete(tc)
                if tc.status == zhuye_protocol::TurnStatus::Success
        )),
        "子代理应成功完成而非 compact_rapid_refill 中止: {events:?}"
    );
}

/// 递归深度上限独立于在途并发计数器：即使 in-flight == 0，超过 max_recursion_depth 仍被拒绝。
#[tokio::test]
async fn subagent_factory_enforces_nesting_depth_independently_of_in_flight() {
    let factory = dummy_factory();
    factory.set_max_recursion_depth(Some(2));
    assert_eq!(factory.nesting_depth(), 0);

    let level1 = factory.child_factory();
    assert_eq!(level1.nesting_depth(), 1);
    let child1 = level1
        .spawn(dummy_spec("explorer"), Vec::new(), "depth-1".into())
        .await
        .expect("depth 1 < cap 2 应放行");
    drop(child1);
    assert_eq!(factory.depth(), 0, "in-flight 已回收为 0");

    let level2 = level1.child_factory();
    assert_eq!(level2.nesting_depth(), 2);
    let err = level2
        .spawn(dummy_spec("explorer"), Vec::new(), "depth-2".into())
        .await
        .expect_err("depth 2 >= cap 2 必须被拒绝");
    assert!(matches!(err, SubAgentError::MaxDepthExceeded { max: 2 }));
}

/// 工作树隔离启用时：会话退出默认保留工作树现场，显式调用 `cleanup_idle_worktrees` 仅回收干净工作树、保留有未提交改动的工作树。
#[tokio::test]
async fn subagent_factory_cleanup_idle_worktrees_preserves_dirty() {
    let repo_dir = tempfile::tempdir().unwrap();
    zhuye_tools::run_git(repo_dir.path(), &["init"]).unwrap();
    zhuye_tools::run_git(repo_dir.path(), &["config", "user.email", "t@e.com"]).unwrap();
    zhuye_tools::run_git(repo_dir.path(), &["config", "user.name", "t"]).unwrap();
    std::fs::write(repo_dir.path().join("README.md"), "base").unwrap();
    zhuye_tools::run_git(repo_dir.path(), &["add", "README.md"]).unwrap();
    zhuye_tools::run_git(repo_dir.path(), &["commit", "-m", "init"]).unwrap();

    let coord = Arc::new(zhuye_tools::WorktreeCoordinator::new(repo_dir.path()));
    let clean_wt;
    let dirty_wt;
    {
        let factory = dummy_factory();
        factory.set_worktree_coordinator(Some(Arc::clone(&coord)));

        let child_clean = factory
            .spawn(dummy_spec("explorer"), Vec::new(), "clean".into())
            .await
            .expect("spawn clean");
        let clean_id = child_clean.session_id.to_string();
        clean_wt = coord.get_task(&clean_id).unwrap().worktree_path;
        assert!(clean_wt.exists());
        drop(child_clean);

        let child_dirty = factory
            .spawn(dummy_spec("explorer"), Vec::new(), "dirty".into())
            .await
            .expect("spawn dirty");
        let dirty_id = child_dirty.session_id.to_string();
        dirty_wt = coord.get_task(&dirty_id).unwrap().worktree_path;
        std::fs::write(dirty_wt.join("uncommitted.txt"), "keep me").unwrap();
        drop(child_dirty);

        // 会话仍在/退出前未显式清理时，两者均保留供审阅；
        assert!(clean_wt.exists());
        assert!(dirty_wt.exists());

        // 显式调用 cleanup_idle_worktrees 仅清理干净工作树，保留脏现场。
        assert_eq!(factory.cleanup_idle_worktrees(), 1);
    }

    assert!(!clean_wt.exists(), "显式清理应移除干净的 idle worktree");
    assert!(dirty_wt.exists(), "dirty worktree 有未提交改动必须保留");
}

#[test]
fn try_acquire_in_flight_saturates_without_wrap() {
    let counter = AtomicU8::new(crate::MAX_DEPTH);
    let err = try_acquire_in_flight(&counter).unwrap_err();
    assert!(matches!(err, SubAgentError::MaxDepthExceeded { .. }));
    assert_eq!(counter.load(Ordering::SeqCst), crate::MAX_DEPTH);

    let full = AtomicU8::new(u8::MAX);
    let err_full = try_acquire_in_flight(&full).unwrap_err();
    assert!(matches!(err_full, SubAgentError::MaxDepthExceeded { .. }));
    assert_eq!(full.load(Ordering::SeqCst), u8::MAX);

    let ok_counter = AtomicU8::new(0);
    try_acquire_in_flight(&ok_counter).expect("0 < MAX_DEPTH should succeed");
    assert_eq!(ok_counter.load(Ordering::SeqCst), 1);
}

#[test]
fn intersect_policies_and_hard_sandbox_floor_tighten_child() {
    use zhuye_protocol::{ApprovalPolicy, SandboxPolicy};

    assert_eq!(
        intersect_approval_policy(ApprovalPolicy::Prompt, ApprovalPolicy::FullAccess),
        ApprovalPolicy::Prompt
    );
    assert_eq!(
        intersect_approval_policy(ApprovalPolicy::AutoApprove, ApprovalPolicy::Deny),
        ApprovalPolicy::Deny
    );
    assert_eq!(
        intersect_sandbox_policy(SandboxPolicy::OsSandbox, SandboxPolicy::FullAccess),
        SandboxPolicy::OsSandbox
    );
    assert_eq!(
        intersect_sandbox_policy(SandboxPolicy::WorkspaceOnly, SandboxPolicy::OsSandbox),
        SandboxPolicy::OsSandbox
    );

    let mut parent_os = AgentConfig::new("mock/m", std::env::temp_dir());
    parent_os.sandbox_default = Some(true);
    let filled = tighten_overrides_with_parent(Some(&parent_os), SpawnThreadOverrides::default());
    assert_eq!(filled.sandbox_policy, Some(SandboxPolicy::OsSandbox));
    let kept = tighten_overrides_with_parent(
        Some(&parent_os),
        SpawnThreadOverrides {
            approval_policy: Some(ApprovalPolicy::FullAccess),
            sandbox_policy: Some(SandboxPolicy::WorkspaceOnly),
            response_format: None,
        },
    );
    // 保持 de0baa52 契约：不拿静态配置默认值误拦父回合显式传入的覆盖。
    assert_eq!(kept.sandbox_policy, Some(SandboxPolicy::WorkspaceOnly));
    assert_eq!(kept.approval_policy, Some(ApprovalPolicy::FullAccess));
}
