//! 门控型 bundled 插件的统一启用判定与工具注册门构造。
//!
//! 门控型是插件的第三种落地形态(先例 `goal-queue`):能力本体留在
//! 引擎 crate,注册与否由插件启用状态决定 —— 用于「默认开启且必须
//! 保持原工具名 / 审批下限 / 默认行为」的能力(外部用法零影响约束),
//! 区别于 MCP 型的子进程隔离(`mcp__` 前缀 + 插件作用域规整名 + Prompt floor)。
//!
//! 判定语义(泛化并兼容 `goal_queue_plugin_enabled` 的旧口径):
//! 1. `[plugins].disabled_plugins` 显式禁用(条目 `name@marketplace`
//!    或裸 `name`,取 `@` 前比对)→ 关(用户显式意图最强);
//! 2. `[plugins].enabled_plugins` 显式启用 → 开;
//! 3. 否则取 [`BUNDLED_PLUGIN_DEFAULTS`] 表的默认开关。
//!
//! 注意:显式启用/禁用**不热重载**(与 goal-queue 语义一致,变更后需
//! 重启会话);热重载仅作用于插件挂载(`reload_plugins`)。

/// bundled 门控插件清单与默认开关。
///
/// 默认开 = 升级用户行为不变(此前无条件内置注册);默认关 = 原本就
/// 需要显式配置 / 安装才启用。**新增门控插件时同步此表**,并在
/// `bundled_tool_gates` 补对应工具门。
pub const BUNDLED_PLUGIN_DEFAULTS: &[(&str, bool)] = &[
    // web_search 工具(Brave 第三方 API)—— 原无条件内置,默认开。
    ("web-search", true),
    // notebook_edit 工具(Jupyter 域)—— 原无条件内置,默认开。
    ("notebook", true),
    // verification / test_runner hooks —— 原 config [hooks] 显式列出
    // 才启用,默认关(双路径:config 显式列出 OR 插件启用)。
    ("verify-hooks", false),
    // lsp 工具 —— 原 [lsp_servers] 配置门控,默认关(双路径)。
    ("lsp", false),
    // goal / queue 工具 —— 维持 v1.10 手动启用语义。
    ("goal-queue", false),
    // deferred_call 工具(MCP 工具按需加载:目录公告 + 转发调用)——
    // 默认关:改变大 MCP 集的 tools 段下发形态,显式 opt-in。
    ("tool-defer", false),
    // 自动切换模型路由插件(TierRouter 分级、effort 映射、跨模型 fallbacks、
    // 配额探测与 models.dev 后台刷新)—— 默认开;禁用后完全回归核心单模型调用。
    ("model-routing", true),
    // v1.12 智能切换(smart-switch):余额/套餐主动轮询 + 提前冷却 +
    // 恢复解除 + GroupDrained 组级信号。默认开 —— 无 quota 声明时
    // 零开销(轮询只覆盖声明了 check_via 的凭据);周期 5 分钟,
    // 余额 API 压力可控。能力本体在 llm::smart_switch。
    ("smart-switch", true),
    // background-watch 运行时插件:background_wait / background_kill 工具、
    // 后台 bash 防轮询引导钩子与空闲期完成自动唤醒。默认开;禁用即完全卸除。
    ("background-watch", true),
    // ── 默认开启的扩展内建插件套件（均支持 [plugins].disabled_plugins 卸除） ──
    // 出站可逆隐私/密钥双向脱敏、流式占位符还原与审计统计。
    ("privacy-masking", true),
    // TurnSettled 工作区 git diff 交付物摘要与 present 工具。
    ("deliverables", true),
    // /btw 旁白侧通道只读问答（不污染主会话历史）。
    ("btw", true),
    // 多模型并行盲测对比与胜率记录竞技场。
    ("arena", true),
    // 线程作用域超长工具结果溢出定位读取（fetch_artifact）。
    ("spill-locator", true),
    // 记忆租约并发锁、访问热度统计与自动巩固策展。
    ("memory-curator", true),
    // 跨会话笔记召回 hook(UserPromptSubmit 时按 BM25 top-k 注入其他会话的
    // 相关笔记)—— 原先无条件常挂,默认开保持行为不变;禁用即完全卸除召回
    // 注入,`Pure` 档位下需显式白名单才开启(对齐「纯基座」语义)。
    ("notes-recall", true),
    // 候选技能隔离区 staging、供应链扫描与审批晋升工作流。
    ("skill-curator", true),
    // 回合级上下文计量与压缩压力 DynamicReminder。
    ("turn-meter", true),
    // 运行时 Harness 档位切换（balanced 默认 / minimal / strict）。
    ("harness-profile", true),
    // 受限 PTC 脚本与 CallPlan 多步工具编排引擎。
    ("code-mode", true),
    // 条件分支 / 并行波次工作流 DAG 断点执行引擎。
    ("workflow-dag", true),
    // ── Phase 1 从核心抽离的模式与智能适配插件（均默认开启，可配置关闭） ──
    // Plan 只读规划模式：EnterPlanMode/ExitPlanMode/PlanWrite 工具、PlanModeGate、审批协调与停止守卫。
    ("plan-mode", true),
    // Goal 目标自驱模式：Goal 工具、Op::EnterGoalMode/ExitGoalMode、TurnSettled 验真与自动续跑。
    ("goal-mode", true),
    // Smart Prompt 模型提示词适配：多厂商提示词层、模型变体、工具描述覆写与 /prompt 命令路由。
    ("smart-prompt", true),
];

/// 查 bundled 插件的默认开关;未登记的名字一律默认关(保守)。
pub fn bundled_plugin_default_on(name: &str) -> bool {
    BUNDLED_PLUGIN_DEFAULTS
        .iter()
        .find(|(n, _)| *n == name)
        .is_some_and(|(_, on)| *on)
}

/// 该名字是否登记为门控型 bundled 插件。
///
/// CLI `plugin disable` 只对 bundled 插件写 `disabled_plugins`(对
/// marketplace / 第三方插件保持旧语义:仅从 enabled 列表移除,不留
/// 禁用痕迹)—— 否则卸载后的 config dump 会出现无意义的残留条目。
pub fn is_bundled_plugin(name: &str) -> bool {
    BUNDLED_PLUGIN_DEFAULTS.iter().any(|(n, _)| *n == name)
}

/// 门控型与内置插件的统一启用判定（`Standard` 预设，兼容既有调用方）。
///
/// `enabled` / `disabled` 通常来自 `resolve_enabled_plugins` 与
/// `cfg.plugins.disabled_plugins`(`--plugin` 显式覆盖不隐含关闭默认开
/// 插件 —— builtin 行为保持不变,关闭走 disabled 列表)。
pub fn bundled_plugin_enabled(name: &str, enabled: &[String], disabled: &[String]) -> bool {
    bundled_plugin_enabled_with_profile(
        name,
        zhuye_protocol::PluginProfile::Standard,
        enabled,
        disabled,
    )
}

/// 结合 [`zhuye_protocol::PluginProfile`]（`Standard` / `Pure`）的统一内置插件启用判定。
///
/// 判定优先级：`disabled_plugins` > `enabled_plugins` > `profile`（`Pure` 时非白名单默认插件全部关闭）> `BUNDLED_PLUGIN_DEFAULTS`。
pub fn bundled_plugin_enabled_with_profile(
    name: &str,
    profile: zhuye_protocol::PluginProfile,
    enabled: &[String],
    disabled: &[String],
) -> bool {
    if disabled.iter().any(|id| id.split('@').next() == Some(name)) {
        return false;
    }
    if enabled.iter().any(|id| id.split('@').next() == Some(name)) {
        return true;
    }
    match profile {
        zhuye_protocol::PluginProfile::Standard => bundled_plugin_default_on(name),
        zhuye_protocol::PluginProfile::Pure => false,
    }
}

/// 由插件启用/禁用列表构造 builtin 工具注册门(exec / serve / lib
/// facade 三条装配路径共用;插件名 → 工具的映射只在此处维护)。
pub fn bundled_tool_gates(
    enabled: &[String],
    disabled: &[String],
) -> zhuye_tools::BundledToolGates {
    bundled_tool_gates_with_profile(zhuye_protocol::PluginProfile::Standard, enabled, disabled)
}

/// 结合 [`zhuye_protocol::PluginProfile`] 构造 builtin 工具注册门。
pub fn bundled_tool_gates_with_profile(
    profile: zhuye_protocol::PluginProfile,
    enabled: &[String],
    disabled: &[String],
) -> zhuye_tools::BundledToolGates {
    zhuye_tools::BundledToolGates::new()
        .web_search(bundled_plugin_enabled_with_profile(
            "web-search",
            profile,
            enabled,
            disabled,
        ))
        .notebook_edit(bundled_plugin_enabled_with_profile(
            "notebook", profile, enabled, disabled,
        ))
        .tool_defer(bundled_plugin_enabled_with_profile(
            "tool-defer",
            profile,
            enabled,
            disabled,
        ))
}

/// 计算当前生效插件能力快照，供会话握手 `EventMsg::PluginsConfigured` 与 `Op::QueryPlugins` 输出。
pub fn compute_plugin_capabilities_snapshot<'a>(
    profile: zhuye_protocol::PluginProfile,
    enabled: &[String],
    disabled: &[String],
    extra_active_ids: impl IntoIterator<Item = &'a str>,
) -> zhuye_protocol::PluginsConfiguredEvent {
    let mut active_plugins = Vec::new();
    let mut disabled_out: Vec<String> = Vec::new();
    let mut bundled_plugins = Vec::with_capacity(BUNDLED_PLUGIN_DEFAULTS.len());
    for &(name, default_enabled) in BUNDLED_PLUGIN_DEFAULTS {
        let disabled_explicitly = disabled.iter().any(|id| id.split('@').next() == Some(name));
        let on = bundled_plugin_enabled_with_profile(name, profile, enabled, disabled);
        if on {
            active_plugins.push(name.to_string());
        } else {
            disabled_out.push(name.to_string());
        }
        bundled_plugins.push(zhuye_protocol::BundledPluginStatus {
            name: name.to_string(),
            default_enabled,
            enabled: on,
            disabled_explicitly,
        });
    }
    for extra in extra_active_ids {
        let short = extra.split('@').next().unwrap_or(extra);
        if !disabled.iter().any(|d| d.split('@').next() == Some(short))
            && !active_plugins.iter().any(|a| a == extra || a == short)
        {
            active_plugins.push(extra.to_string());
        }
    }
    zhuye_protocol::PluginsConfiguredEvent {
        profile: profile.as_str().to_string(),
        active_plugins,
        disabled_plugins: disabled_out,
        bundled_plugins,
        ui_hints: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 默认开关表口径:web-search / notebook / model-routing / smart-switch 等
    /// 20 项默认开,verify-hooks / lsp / goal-queue / tool-defer 默认关。
    #[test]
    fn defaults_table_matches_plan() {
        assert!(bundled_plugin_default_on("web-search"));
        assert!(bundled_plugin_default_on("notebook"));
        assert!(!bundled_plugin_default_on("verify-hooks"));
        assert!(!bundled_plugin_default_on("lsp"));
        assert!(!bundled_plugin_default_on("goal-queue"));
        assert!(!bundled_plugin_default_on("tool-defer"));
        assert!(bundled_plugin_default_on("model-routing"));
        // v1.12 smart-switch 默认开。
        assert!(bundled_plugin_default_on("smart-switch"));
        assert!(bundled_plugin_default_on("background-watch"));
        for name in [
            "privacy-masking",
            "deliverables",
            "btw",
            "arena",
            "spill-locator",
            "memory-curator",
            "notes-recall",
            "skill-curator",
            "turn-meter",
            "harness-profile",
            "code-mode",
            "workflow-dag",
            "plan-mode",
            "goal-mode",
            "smart-prompt",
        ] {
            assert!(bundled_plugin_default_on(name), "{name} 应默认启用");
        }
        // 未登记名字保守关。
        assert!(!bundled_plugin_default_on("unknown-plugin"));
    }

    /// 判定优先级:显式禁用 > 显式启用 > 默认开关。
    #[test]
    fn disable_beats_enable_beats_default() {
        let enabled = vec!["web-search@inline".to_string()];
        let disabled: Vec<String> = vec![];
        assert!(bundled_plugin_enabled("web-search", &enabled, &disabled));

        // 显式禁用最强:即使同时在 enabled 里也关。
        let disabled = vec!["web-search@user".to_string()];
        assert!(!bundled_plugin_enabled("web-search", &enabled, &disabled));

        // 裸名(不带 @marketplace)同样命中。
        let disabled = vec!["web-search".to_string()];
        assert!(!bundled_plugin_enabled("web-search", &[], &disabled));

        // 默认关插件:空列表 → 关;显式启用 → 开(goal-queue 旧口径)。
        assert!(!bundled_plugin_enabled("goal-queue", &[], &[]));
        assert!(bundled_plugin_enabled(
            "goal-queue",
            &["goal-queue@inline".to_string()],
            &[]
        ));
        // 名字必须精确(@ 前段),前缀不误伤。
        assert!(!bundled_plugin_enabled(
            "goal",
            &["goal-queue@inline".to_string()],
            &[]
        ));
    }

    /// 工具注册门构造:默认开插件在空配置下保持全开(零影响)。
    #[test]
    fn gates_default_all_on_for_default_plugins() {
        let gates = bundled_tool_gates(&[], &[]);
        assert!(gates.web_search);
        assert!(gates.notebook_edit);

        let gates = bundled_tool_gates(&[], &["notebook".to_string()]);
        assert!(gates.web_search);
        assert!(!gates.notebook_edit);
    }

    #[test]
    fn pure_profile_disables_default_plugins_unless_explicitly_enabled() {
        use zhuye_protocol::PluginProfile;
        assert!(!bundled_plugin_enabled_with_profile(
            "plan-mode",
            PluginProfile::Pure,
            &[],
            &[]
        ));
        assert!(!bundled_plugin_enabled_with_profile(
            "goal-mode",
            PluginProfile::Pure,
            &[],
            &[]
        ));
        assert!(bundled_plugin_enabled_with_profile(
            "plan-mode",
            PluginProfile::Pure,
            &["plan-mode".into()],
            &[]
        ));
        assert!(!bundled_plugin_enabled_with_profile(
            "plan-mode",
            PluginProfile::Pure,
            &["plan-mode".into()],
            &["plan-mode".into()]
        ));
    }
}

#[cfg(test)]
mod tool_defer_tests {
    use super::*;

    /// v1.x:tool-defer 门控 —— config enabled_plugins 纯名字比对
    /// (@inline 后缀容忍)生效;默认关。
    #[test]
    fn tool_defer_gate_follows_enabled_list() {
        let gates = bundled_tool_gates(&["tool-defer@inline".to_string()], &[]);
        assert!(
            gates.tool_defer,
            "@inline 后缀的 enabled 条目应打开 tool_defer 门"
        );
        let gates = bundled_tool_gates(&["tool-defer".to_string()], &[]);
        assert!(gates.tool_defer, "裸名 enabled 条目应打开 tool_defer 门");
        let gates = bundled_tool_gates(&[], &[]);
        assert!(!gates.tool_defer, "默认关");
        let gates = bundled_tool_gates(&[], &["tool-defer@inline".to_string()]);
        assert!(!gates.tool_defer, "显式禁用优先");
    }
}
