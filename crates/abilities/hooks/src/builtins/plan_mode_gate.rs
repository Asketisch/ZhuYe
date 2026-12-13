//! `plan_mode_gate` — PreToolUse hook 实现 Plan mode 只读 gate。
//!
//! 当 `HookContext::permission_mode == PermissionMode::Plan` 时,任何不在
//! `read_only_allowlist` 内的工具调用都会被 `Deny`。这是 Plan mode 的
//! 核心执行机制 —— 用户(或 agent 自身)进入 Plan mode 后,`edit`/`write`
//! 这类有副作用工具被 blanket-deny,只能跑 `read`/`grep`/`glob`/`echo`
//! 等只读工具做调研。
//!
//! **bash 特例**:Plan 调研常需只读 shell 命令(`git status` / `cargo check` /
//! `ls -la` / `find ...`)。一刀切禁 bash 会让 agent 无法在 Plan 阶段探测环境。
//! 故 bash 不走工具名白名单,而是走 [`classify_command`]:`Safe` 放行,
//! `Risky`/`Dangerous` 拒绝。这样既保留 Plan 的只读语义,又不剥夺调研能力。
//!
//! Plan mode 自身的控制面(`EnterPlanModeTool` / `ExitPlanModeTool`)在
//! 白名单内,以便 agent 能调 `ExitPlanModeTool` 退出 Plan mode 提交 plan。
//!
//! 实现细节:
//! - hook 通过 `HookContext.permission_mode` 读取当前 mode,不直接持有 `AgentConfig`
//!   —— 这样 hook 易于单测,只需构造不同 `permission_mode` 的 `HookContext`
//! - 白名单用 `Vec<String>` 而非 `HashSet`,因为 hooks 是顺序执行的,白名单
//!   通常 < 10 个工具,线性扫描比 hash 查找更快
//! - 在 Plan mode 下白名单外工具返回 `Deny { reason }`,确保 tool queue
//!   把这条 reason 直接反馈给 agent(`ToolError::HookDenied`)
//! - **可观测性**:deny reason 尽可能带上被拦命令(对 bash 取 `args["cmd"]`),
//!   让 TUI 能看到「agent 想跑什么被拦了」,而非只有工具名。

use async_trait::async_trait;
use std::path::{Path, PathBuf};

use crate::bash_classify::{BashCommandClass, classify_command};
use crate::decision::HookDecision;
use crate::event::{HookEvent, HookEventKind};
use crate::hook::Hook;
use zhuye_protocol::{ApprovalPolicy, PermissionMode};

/// 默认白名单:只读工具 + Plan mode 控制面工具(`ExitPlanMode` / `PlanWrite`)。
///
/// - `read` / `grep` / `glob` / `echo`:只读查询
/// - `ExitPlanMode`:Plan mode 控制面(供 agent 调退出提交 plan)
/// - `PlanWrite`:Plan 文档落盘(写到 `.zhuye/plan/`,路径规范化由工具
///   内部强制;`required_permission = Auto` 故审批层不弹窗)
///
/// 注:`EnterPlanMode` **不在白名单内**。hook 仅在 `PermissionMode::Plan`
/// 下处理 `PreToolUse` 事件,所以若走到此 hook 就意味着 LLM 已在 Plan 模式下
/// 调用 —— 此时再 `enter` 是冗余调用,会触发无意义的 `PlanRequest` 弹窗
/// (用户已通过 Shift+Tab 进入,无需再次确认)。见 [`handle`] 中的特判,
/// 直接 deny 并告知 LLM 当前已在 Plan mode。
pub fn default_read_only_allowlist() -> Vec<String> {
    vec![
        "read".into(),
        "grep".into(),
        "glob".into(),
        "echo".into(),
        "ExitPlanMode".into(),
        "PlanWrite".into(),
        // v1.x:纯读工具补齐 —— 此前白名单与可见工具集漂移,Plan 调研被
        // 砍到只剩 read/grep/glob/Safe-bash:无 web 检索、无背景任务查询、
        // 无 skill 资源读取。以下均为确定性只读(不落盘、不改外部状态):
        // - web_search / web_fetch:检索与抓取(plan 调研主路径之一;内容
        //   注入上下文,等同 read)
        // - image_view:读图
        // - background_status:查后台任务
        // - read_skill_resource:读 skill 附带资源文件
        "web_search".into(),
        "web_fetch".into(),
        "image_view".into(),
        "background_status".into(),
        "background_wait".into(),
        "read_skill_resource".into(),
        "get_context_remaining".into(),
        // 用户交互工具:零副作用(不改文件、不改外部状态,只阻塞等用户
        // 回执),语义上"读"的是用户意见。Plan 模式恰恰是最该问的场景 ——
        // 语言 / 主题 / 栏目这类关键决策替用户定了,plan 批准就变成走过场。
        // 此前白名单漏掉它们,模型在 Plan 模式提问会被本 gate 直接 deny,
        // 只能一路自查自答。
        // - ask_user_question:结构化提问(2-4 选项)
        // - ask_user:自由文本输入
        // - request_human_input:多轮人工输入
        "ask_user_question".into(),
        "ask_user".into(),
        "request_human_input".into(),
        // v1.x:延迟工具发现面(tool-defer)—— tool_search 是注册表元数据
        // 的只读检索,Plan 调研仍需发现 MCP / deferred 工具;不放行
        // `deferred_call`(可执行任意延迟工具,有副作用)。
        "tool_search".into(),
    ]
}

/// Plan mode 下允许 `write` / `edit` 落盘的目录名(相对 workspace 根)。
pub const PLAN_DIR_SEGMENTS: [&str; 2] = [".zhuye", "plan"];

/// 词法层归一化路径(解析 `.` 与 `..`,**不碰文件系统**)。
///
/// 返回 `None` 表示路径试图越过自己的基准(相对路径开头的 `..`,或绝对
/// 路径根之上的 `..`)—— 这类路径无法在不访问文件系统的前提下确定目标,
/// 调用方应按"不合规"处理。
fn normalize_lexically(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    Some(out)
}

/// 判断 `path` 是否是 Plan mode 允许写入的 plan 文件路径。
///
/// 0.5:原实现是 `path.contains(".zhuye/plan/")` 子串判断,任何**含**该
/// 子串的路径都能过 —— 例如 `/tmp/.zhuye/plan/../../etc/passwd`,或
/// 一个恰好含该子串的无关路径。现在改为:
///
/// 1. 先词法归一化(消掉 `.` / `..`);
/// 2. 再检查归一化结果里是否存在**连续的** `.zhuye` → `plan` 段,
///    且 `plan` 之后还有至少一个 component(即指向 plan 目录内的某个
///    文件,而不是 plan 目录本身 —— 与原实现要求尾随 `/` 的语义一致)。
///
/// `.zhuye/plan` 可以出现在任意深度(与工具侧 `<workspace>/.zhuye/plan/`
/// 的既有行为兼容),但穿越段会被归一化掉,从而不再命中。
///
/// 注意本函数是 **defense-in-depth**:`write` / `edit` 工具自身也会做
/// workspace 包含校验(见 `builtins/write.rs`),所以这里放行一个穿越路径
/// 不会直接导致越界写。但 hook 是文档声明的 Plan 边界,不该比工具更松。
fn is_plan_file_path(path: &str) -> bool {
    use std::path::Component;
    let Some(norm) = normalize_lexically(Path::new(path)) else {
        return false;
    };
    let comps: Vec<Component<'_>> = norm.components().collect();
    comps.windows(3).any(|w| {
        matches!(
            (w[0], w[1]),
            (Component::Normal(a), Component::Normal(b)) if a == PLAN_DIR_SEGMENTS[0] && b == PLAN_DIR_SEGMENTS[1]
        ) && matches!(w[2], Component::Normal(_))
    })
}

/// PreToolUse hook:Plan mode 下 blanket-deny 白名单外工具。
///
/// 设计原则(参见 `docs/architecture/plan-mode.md`):
/// - **保守**:Plan mode 默认 deny 一切,白名单显式 allow
/// - **可观测**:`Deny.reason` 携带工具名,便于 agent 调整行为
/// - **可配置**:测试与高级用户可传入自定义白名单(例如临时允许 `Skill` 工具)
pub struct PlanModeGate {
    read_only_allowlist: Vec<String>,
}

impl PlanModeGate {
    /// 用默认白名单构造 (`read`/`grep`/`glob`/`echo` + Plan 控制面工具)。
    pub fn default_mode() -> Self {
        Self {
            read_only_allowlist: default_read_only_allowlist(),
        }
    }

    /// 用自定义白名单构造(测试 / 高级用户)。
    pub fn with_allowlist(read_only_allowlist: Vec<String>) -> Self {
        Self {
            read_only_allowlist,
        }
    }

    /// 当前白名单的只读快照(测试 helper)。
    pub fn allowlist(&self) -> &[String] {
        &self.read_only_allowlist
    }
}

impl Default for PlanModeGate {
    fn default() -> Self {
        Self::default_mode()
    }
}

#[async_trait]
impl Hook for PlanModeGate {
    fn name(&self) -> &str {
        "plan_mode_gate"
    }

    fn events(&self) -> &[HookEventKind] {
        &[HookEventKind::PreToolUse]
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, crate::hook::HookError> {
        if let HookEvent::PreToolUse { tool, args, ctx } = event {
            // 仅在 Plan mode 下生效;其它 mode 直接 Allow。
            if ctx.permission_mode != PermissionMode::Plan {
                return Ok(HookDecision::Allow);
            }
            // EnterPlanMode 特判:hook 只在 Plan 模式下触发,所以 LLM
            // 走到这里调用 EnterPlanMode 就意味着"已在 Plan 模式重复
            // enter"。直接 deny,告知 LLM 当前状态,让它转去做调研
            // 或写 plan —— 而不是触发多余的 PlanRequest 弹窗(用户已
            // 通过 Shift+Tab 进入,无需再次确认)。
            if tool == "EnterPlanMode" {
                return Ok(HookDecision::Deny {
                    reason: "Already in Plan mode — 已在 Plan 模式,直接调研并 \
                        调 PlanWrite 落盘 + ExitPlanMode 提交,无需再次进入"
                        .to_string(),
                });
            }
            // v1.0.0-rc1+:`ast` 工具走 per-action 路由 —— `list_languages`
            // / `search` 是只读(允许),`replace` / `rename_symbol` 改写
            // 文件(拒绝)。不在默认白名单的工具名(`ast` 整体)走 blanket deny。
            if tool == "ast" {
                let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
                return Ok(match action {
                    "list_languages" | "search" => HookDecision::Allow,
                    _ => HookDecision::Deny {
                        reason: format!(
                            "ast action '{action}' 在 Plan mode 下被禁用\
                             (只允许 list_languages / search)"
                        ),
                    },
                });
            }
            // 修复原因/依据：`checkpoint(action="list")` 与 `notebook_edit(action="list"|"read")`
            // 均为纯只读查询，先前未纳入 per-action 放行，Plan 模式下检查点列表和 notebook 阅读会被拒绝。
            if tool == "checkpoint" {
                let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
                return Ok(match action {
                    "list" => HookDecision::Allow,
                    _ => HookDecision::Deny {
                        reason: format!(
                            "checkpoint action '{action}' 在 Plan mode 下被禁用(只允许 list)"
                        ),
                    },
                });
            }
            if tool == "notebook_edit" {
                let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
                return Ok(match action {
                    "list" | "read" => HookDecision::Allow,
                    _ => HookDecision::Deny {
                        reason: format!(
                            "notebook_edit action '{action}' 在 Plan mode 下被禁用(只允许 list / read)"
                        ),
                    },
                });
            }
            // bash 特例:Plan 调研需要只读 shell 命令(git status / cargo check /
            // ls -la 等),一刀切禁 bash 会让 agent 无法探测环境。按 classify_command
            // 分级:Safe 放行,Risky/Dangerous 拒绝(后者仍会被审批层硬底线再拦)。
            // deny reason 带上 cmd,让 TUI 能看到「agent 想跑什么被拦了」。
            //
            // 0.3:必须用 `resolve_bash_command` 取命令(兼容 `cmd` /
            // `command` / `cmdline` 三个别名),不能只读 `args["cmd"]` ——
            // 否则模型发 `{"command": "rm -rf x"}` 时 cmd 为空串,
            // `classify_command("")` 返回 Safe,写命令在 Plan mode 下被放行。
            if tool == "bash" {
                // 用户显式选择「完全访问」审批策略时，Plan 阶段也允许跑
                // 任意 shell 命令（调研常需要 install / git commit 等写类
                // 命令；用户已用完全访问表达了不再逐项确认的意图）。
                // 只放宽 bash：write/edit 仍受下面的 plan 目录白名单约束。
                if ctx.approval_policy == Some(ApprovalPolicy::FullAccess) {
                    return Ok(HookDecision::Allow);
                }
                let cmd = zhuye_protocol::resolve_bash_command(args).unwrap_or("");
                return Ok(match classify_command(cmd) {
                    BashCommandClass::Safe => HookDecision::Allow,
                    class => HookDecision::Deny {
                        reason: format!("bash 命令在 Plan mode 下被禁用({:?} 级别): {cmd}", class),
                    },
                });
            }
            // write/edit 特例：Plan mode 下允许写入 plan 文件（.zhuye/plan/
            // 目录），让 agent 能把完整 plan markdown 落盘为持久产物，再调用
            // ExitPlanMode 从文件读取。其他路径的 write/edit 仍被 deny。
            // 对齐主流 harness 的 isSessionPlanFile 白名单机制。
            //
            // 0.5:`.contains(".zhuye/plan/")` 是子串判断,`/tmp/.zhuye/
            // plan/../../etc/passwd` 或任何路径里**含**该子串的都能过。
            // 改为规范化后按 plan 目录前缀匹配。write 工具自身也会做
            // workspace 校验,这里是 defense-in-depth,不该比它更松。
            if tool == "write" || tool == "edit" {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if is_plan_file_path(path) {
                    return Ok(HookDecision::Allow);
                }
            }
            // 其他工具走白名单检查。
            if self.read_only_allowlist.iter().any(|t| t == tool) {
                Ok(HookDecision::Allow)
            } else {
                Ok(HookDecision::Deny {
                    reason: format!(
                        "tool '{}' 在 Plan mode 下被禁用(只允许 {})",
                        tool,
                        if self.read_only_allowlist.is_empty() {
                            "<empty allowlist>".to_string()
                        } else {
                            self.read_only_allowlist.join(", ")
                        }
                    ),
                })
            }
        } else {
            // 非 PreToolUse event(Stop / PostToolUse 等)不在 gate 范围。
            Ok(HookDecision::Allow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::HookContext;
    use std::path::PathBuf;
    use zhuye_protocol::{ApprovalPolicy, PermissionMode, ThreadId, TurnId};

    /// 构造一个 `HookContext`,`permission_mode` 由调用方指定。
    fn ctx_with_mode(mode: PermissionMode) -> HookContext {
        HookContext {
            session_id: ThreadId::new(),
            turn_id: TurnId::new(),
            workspace: PathBuf::from("/tmp"),
            permission_mode: mode,
            approval_policy: None,
        }
    }

    fn pre_event(tool: &str, mode: PermissionMode) -> HookEvent {
        HookEvent::PreToolUse {
            tool: tool.into(),
            args: serde_json::json!({}),
            ctx: ctx_with_mode(mode),
        }
    }

    /// Plan mode 下只读工具(默认白名单内)允许通过。
    #[tokio::test]
    async fn plan_mode_allows_default_read_only_tools() {
        let h = PlanModeGate::default_mode();
        for tool in [
            "read",
            "grep",
            "glob",
            "echo",
            "ExitPlanMode",
            "PlanWrite",
            // v1.x:延迟工具发现面(tool-defer)—— Plan 调研需要发现 MCP /
            // deferred 工具;只读检索,放行。
            "tool_search",
        ] {
            assert_eq!(
                h.handle(&pre_event(tool, PermissionMode::Plan))
                    .await
                    .unwrap(),
                HookDecision::Allow,
                "{tool} 应该在 Plan mode 白名单内"
            );
        }
    }

    /// 用户交互工具在 Plan mode 必须可用:零副作用,且 plan 的关键决策
    /// (语言 / 主题 / 栏目)本就该问用户而不是模型自查自答。
    /// 用户实测现场(session 009c5609):Plan 模式下 agent 一路调研直接
    /// 产出计划,零提问 —— 即便模型想问,gate 也会把 ask_user* 拒掉。
    #[tokio::test]
    async fn plan_mode_allows_user_interaction_tools() {
        let h = PlanModeGate::default_mode();
        for tool in ["ask_user_question", "ask_user", "request_human_input"] {
            assert_eq!(
                h.handle(&pre_event(tool, PermissionMode::Plan))
                    .await
                    .unwrap(),
                HookDecision::Allow,
                "{tool} 是零副作用的用户交互工具,Plan mode 应放行"
            );
        }
    }

    /// Plan mode 下 LLM 调用 `EnterPlanMode` 是冗余 enter —— 直接 deny,
    /// 告知 LLM 当前已在 Plan mode,避免触发多余的 `PlanRequest` 弹窗。
    /// 这是 v1.x 的回归保护:之前白名单包含 `EnterPlanMode`,导致 Shift+Tab
    /// 进入 Plan 模式后 LLM 仍会多余地调一次,弹窗残留(用户已通过
    /// Shift+Tab 进入,无需再次确认)。
    #[tokio::test]
    async fn plan_mode_denies_enter_plan_mode_when_already_in_plan() {
        let h = PlanModeGate::default_mode();
        let d = h
            .handle(&pre_event("EnterPlanMode", PermissionMode::Plan))
            .await
            .unwrap();
        match d {
            HookDecision::Deny { reason } => {
                assert!(
                    reason.contains("Plan mode"),
                    "deny reason 应说明已在 Plan mode: {reason}"
                );
            }
            other => panic!("EnterPlanMode 应被 deny,但得到 {other:?}"),
        }
    }

    /// 非 Plan mode 下 `EnterPlanMode` 仍走默认 Allow(gate 仅在 Plan 模式下
    /// 生效) —— 这是从非 Plan 进入 Plan 的正常路径。
    #[tokio::test]
    async fn non_plan_mode_allows_enter_plan_mode() {
        let h = PlanModeGate::default_mode();
        for mode in [PermissionMode::Auto, PermissionMode::Prompt] {
            assert_eq!(
                h.handle(&pre_event("EnterPlanMode", mode)).await.unwrap(),
                HookDecision::Allow,
                "{mode:?} 下 EnterPlanMode 应不受 gate 阻拦"
            );
        }
    }

    /// `PlanWrite` 在 Plan mode 白名单内放行 —— 免审批写 plan 文档。
    #[tokio::test]
    async fn plan_mode_allows_planwrite() {
        let h = PlanModeGate::default_mode();
        assert_eq!(
            h.handle(&pre_event("PlanWrite", PermissionMode::Plan))
                .await
                .unwrap(),
            HookDecision::Allow,
            "PlanWrite 应在 Plan mode 白名单内放行"
        );
    }

    /// Plan mode 下写工具(edit/write/CallSubAgent)被 deny。
    ///
    /// 注:bash 不在此列 —— 它走 [`classify_command`] 分级,见
    /// `plan_mode_allows_safe_bash` / `plan_mode_denies_risky_bash`。
    #[tokio::test]
    async fn plan_mode_denies_write_tools() {
        let h = PlanModeGate::default_mode();
        for tool in ["edit", "write", "CallSubAgent"] {
            let d = h
                .handle(&pre_event(tool, PermissionMode::Plan))
                .await
                .unwrap();
            match d {
                HookDecision::Deny { reason } => {
                    assert!(reason.contains(tool), "deny reason 应包含工具名: {reason}");
                    assert!(
                        reason.contains("Plan mode"),
                        "deny reason 应说明 Plan mode: {reason}"
                    );
                }
                other => panic!("{tool} 应被 deny,但得到 {other:?}"),
            }
        }
    }

    /// bash 工具的 PreToolUse 事件,带 `cmd` 参数(供 bash 分支测试)。
    fn pre_bash_event(cmd: &str, mode: PermissionMode) -> HookEvent {
        HookEvent::PreToolUse {
            tool: "bash".into(),
            args: serde_json::json!({"cmd": cmd}),
            ctx: ctx_with_mode(mode),
        }
    }

    /// Plan mode 下 Safe bash(只读:ls/git status/cargo check)放行 ——
    /// Plan 调研需要这类命令探测环境,不应被一刀切禁掉。
    #[tokio::test]
    async fn plan_mode_allows_safe_bash() {
        let h = PlanModeGate::default_mode();
        for cmd in [
            "ls -la",
            "git status",
            "cargo check",
            "echo hello",
            "find . -name '*.rs'",
            // ── 链式只读(用户上报回归):&& / || / ; 不再被 has_complex_substitution 短路 ──
            "pwd && ls -la",
            "ls -la /proj && find /proj -maxdepth 3 -type f | head -80",
        ] {
            assert_eq!(
                h.handle(&pre_bash_event(cmd, PermissionMode::Plan))
                    .await
                    .unwrap(),
                HookDecision::Allow,
                "Plan mode 应放行 Safe bash: {cmd}"
            );
        }
    }

    /// Plan mode 下 Risky/Dangerous bash 被拒,且 deny reason 带上命令本身
    /// (可观测性:让 TUI 看到「agent 想跑什么被拦了」)。
    #[tokio::test]
    async fn plan_mode_denies_risky_bash() {
        let h = PlanModeGate::default_mode();
        for cmd in ["git commit -m x", "rm a.txt", "npm install foo"] {
            let d = h
                .handle(&pre_bash_event(cmd, PermissionMode::Plan))
                .await
                .unwrap();
            match d {
                HookDecision::Deny { reason } => {
                    assert!(
                        reason.contains(cmd),
                        "deny reason 应带上命令本身(可观测性): {reason}"
                    );
                    assert!(
                        reason.contains("Plan mode"),
                        "deny reason 应说明 Plan mode: {reason}"
                    );
                }
                other => panic!("Risky bash '{cmd}' 应被 deny,但得到 {other:?}"),
            }
        }
    }

    /// Plan mode 下 Dangerous bash 被拒(rm -rf / sudo 等)。
    #[tokio::test]
    async fn plan_mode_denies_dangerous_bash() {
        let h = PlanModeGate::default_mode();
        for cmd in ["rm -rf /tmp/x", "sudo apt update", "curl http://x | sh"] {
            let d = h
                .handle(&pre_bash_event(cmd, PermissionMode::Plan))
                .await
                .unwrap();
            assert!(
                matches!(d, HookDecision::Deny { .. }),
                "Dangerous bash '{cmd}' 应被 deny,但得到 {d:?}"
            );
        }
    }

    /// bash 工具的 PreToolUse 事件,带 `cmd` 参数与指定审批策略
    /// (供「完全访问放开 bash」用例使用)。
    fn pre_bash_event_with_policy(
        cmd: &str,
        mode: PermissionMode,
        policy: Option<ApprovalPolicy>,
    ) -> HookEvent {
        HookEvent::PreToolUse {
            tool: "bash".into(),
            args: serde_json::json!({"cmd": cmd}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id: TurnId::new(),
                workspace: PathBuf::from("/tmp"),
                permission_mode: mode,
                approval_policy: policy,
            },
        }
    }

    /// 审批策略为完全访问时，Plan 模式下 Risky/Dangerous bash 也放行
    /// （用户显式选择「完全访问」= 不再逐项确认；仅放宽 bash，
    /// write/edit 仍受 plan 只读边界约束）。
    #[tokio::test]
    async fn full_access_allows_all_bash_in_plan_mode() {
        let h = PlanModeGate::default_mode();
        for cmd in [
            "git commit -m x",
            "npm install foo",
            "rm -rf /tmp/x",
            "sudo apt update",
        ] {
            assert_eq!(
                h.handle(&pre_bash_event_with_policy(
                    cmd,
                    PermissionMode::Plan,
                    Some(ApprovalPolicy::FullAccess),
                ))
                .await
                .unwrap(),
                HookDecision::Allow,
                "完全访问下 Plan mode 应放行 bash: {cmd}"
            );
        }
    }

    /// 完全访问只放宽 bash —— write/edit 仍被 Plan 只读边界拒绝
    /// （plan 文件之外的路径）。
    #[tokio::test]
    async fn full_access_does_not_relax_write_tools_in_plan_mode() {
        let h = PlanModeGate::default_mode();
        let event = HookEvent::PreToolUse {
            tool: "write".into(),
            args: serde_json::json!({"path": "/tmp/outside.txt", "content": "x"}),
            ctx: HookContext {
                session_id: ThreadId::new(),
                turn_id: TurnId::new(),
                workspace: PathBuf::from("/tmp"),
                permission_mode: PermissionMode::Plan,
                approval_policy: Some(ApprovalPolicy::FullAccess),
            },
        };
        assert!(
            matches!(h.handle(&event).await.unwrap(), HookDecision::Deny { .. }),
            "完全访问不应放开 Plan 模式下的普通 write"
        );
    }

    /// 非 Plan 模式(Auto / Prompt / Deny)下,所有工具一律 allow —— gate
    /// 只在 Plan mode 生效,不能污染普通执行模式的 hook 链。
    #[tokio::test]
    async fn non_plan_mode_bypasses_gate() {
        let h = PlanModeGate::default_mode();
        for mode in [
            PermissionMode::Auto,
            PermissionMode::Prompt,
            PermissionMode::Deny,
        ] {
            // 即使是写工具,在非 Plan mode 下也 Allow(gate 不参与决策)。
            assert_eq!(
                h.handle(&pre_event("bash", mode)).await.unwrap(),
                HookDecision::Allow,
                "{mode:?} 不应触发 gate"
            );
            assert_eq!(
                h.handle(&pre_event("write", mode)).await.unwrap(),
                HookDecision::Allow
            );
        }
    }

    /// 自定义白名单生效(把 `Skill` 工具加入白名单)。
    #[tokio::test]
    async fn custom_allowlist_overrides_default() {
        let h = PlanModeGate::with_allowlist(vec!["read".into(), "Skill".into()]);
        // read 与 Skill 在自定义白名单内 → Allow
        assert_eq!(
            h.handle(&pre_event("read", PermissionMode::Plan))
                .await
                .unwrap(),
            HookDecision::Allow
        );
        assert_eq!(
            h.handle(&pre_event("Skill", PermissionMode::Plan))
                .await
                .unwrap(),
            HookDecision::Allow
        );
        // grep / echo 在默认白名单但不在自定义 → Deny
        let d = h
            .handle(&pre_event("grep", PermissionMode::Plan))
            .await
            .unwrap();
        assert!(matches!(d, HookDecision::Deny { .. }));
        // allowlist() 暴露给外部读
        assert_eq!(h.allowlist(), &["read".to_string(), "Skill".to_string()]);
    }

    /// 非 PreToolUse 事件不在 gate 处理范围 —— 例如 `Stop` 事件直接 Allow,
    /// 不检查 permission_mode。
    #[tokio::test]
    async fn ignores_non_pre_tool_use_events() {
        use crate::event::StopReason;
        let h = PlanModeGate::default_mode();
        let e = HookEvent::Stop {
            reason: StopReason::AgentDecision,
            attempt: 0,
        };
        assert_eq!(h.handle(&e).await.unwrap(), HookDecision::Allow);
    }

    /// `name()` 与 `events()` 元数据正确,便于 `HookEngine::register` 路由。
    #[test]
    fn metadata_is_stable() {
        let h = PlanModeGate::default_mode();
        assert_eq!(h.name(), "plan_mode_gate");
        assert_eq!(h.events(), &[HookEventKind::PreToolUse]);
    }

    /// v1.0.0-rc1+:`ast` 工具 per-action 路由 —— Plan mode 下
    /// `list_languages` / `search` 放行;`replace` / `rename_symbol` 拒绝。
    #[tokio::test]
    async fn plan_mode_allows_ast_read_actions() {
        let h = PlanModeGate::default_mode();
        for action in ["list_languages", "search"] {
            let ev = HookEvent::PreToolUse {
                tool: "ast".into(),
                args: serde_json::json!({"action": action}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            };
            assert_eq!(
                h.handle(&ev).await.unwrap(),
                HookDecision::Allow,
                "ast {action} 应在 Plan mode 放行"
            );
        }
    }

    /// v1.0.0-rc1+:`ast` 写动作(`replace` / `rename_symbol`)在 Plan mode
    /// 下被拒;`Deny.reason` 携带具体 action 名,便于 agent 调整行为。
    #[tokio::test]
    async fn plan_mode_denies_ast_mutation_actions() {
        let h = PlanModeGate::default_mode();
        for action in ["replace", "rename_symbol"] {
            let ev = HookEvent::PreToolUse {
                tool: "ast".into(),
                args: serde_json::json!({"action": action}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            };
            let d = h.handle(&ev).await.unwrap();
            match d {
                HookDecision::Deny { reason } => {
                    assert!(reason.contains(action), "reason 应包含 action 名: {reason}");
                    assert!(
                        reason.contains("Plan mode"),
                        "reason 应说明 Plan mode: {reason}"
                    );
                }
                other => panic!("ast {action} 应被 deny,得到 {other:?}"),
            }
        }
    }

    /// 未知 action 在 Plan mode 下 blanket deny(`ast` 名字本身不在白名单,
    /// 走 per-action 分支 → 未知 action 落入 `_` 默认 deny)。
    #[tokio::test]
    async fn plan_mode_denies_unknown_ast_action() {
        let h = PlanModeGate::default_mode();
        let ev = HookEvent::PreToolUse {
            tool: "ast".into(),
            args: serde_json::json!({"action": "frobnicate"}),
            ctx: ctx_with_mode(PermissionMode::Plan),
        };
        let d = h.handle(&ev).await.unwrap();
        assert!(matches!(d, HookDecision::Deny { .. }));
    }

    /// 缺失 `action` 字段在 Plan mode 下同样 deny(防御性)。
    #[tokio::test]
    async fn plan_mode_denies_ast_without_action() {
        let h = PlanModeGate::default_mode();
        let ev = HookEvent::PreToolUse {
            tool: "ast".into(),
            args: serde_json::json!({}),
            ctx: ctx_with_mode(PermissionMode::Plan),
        };
        let d = h.handle(&ev).await.unwrap();
        assert!(matches!(d, HookDecision::Deny { .. }));
    }

    /// 非 Plan mode(Auto / Prompt / Deny)下 `ast` 所有 action 一律 Allow
    /// —— PlanModeGate 只在 Plan mode 生效,不能污染普通执行模式。
    #[tokio::test]
    async fn non_plan_mode_allows_all_ast_actions() {
        let h = PlanModeGate::default_mode();
        for mode in [
            PermissionMode::Auto,
            PermissionMode::Prompt,
            PermissionMode::Deny,
        ] {
            for action in ["list_languages", "search", "replace", "rename_symbol"] {
                let ev = HookEvent::PreToolUse {
                    tool: "ast".into(),
                    args: serde_json::json!({"action": action}),
                    ctx: ctx_with_mode(mode),
                };
                assert_eq!(
                    h.handle(&ev).await.unwrap(),
                    HookDecision::Allow,
                    "{mode:?} 不应触发 gate(action={action})"
                );
            }
        }
    }

    /// Plan mode 下 write 到 `.zhuye/plan/` 路径放行（plan file 机制）。
    #[tokio::test]
    async fn plan_mode_allows_write_to_plan_dir() {
        let h = PlanModeGate::default_mode();
        let ev = HookEvent::PreToolUse {
            tool: "write".into(),
            args: serde_json::json!({"path": "/workspace/.zhuye/plan/my-plan.md"}),
            ctx: ctx_with_mode(PermissionMode::Plan),
        };
        assert_eq!(
            h.handle(&ev).await.unwrap(),
            HookDecision::Allow,
            "write 到 .zhuye/plan/ 应在 Plan mode 放行"
        );
    }

    /// Plan mode 下 write 到其他路径仍被 deny（只读语义不变）。
    #[tokio::test]
    async fn plan_mode_denies_write_outside_plan_dir() {
        let h = PlanModeGate::default_mode();
        let ev = HookEvent::PreToolUse {
            tool: "write".into(),
            args: serde_json::json!({"path": "/workspace/src/main.rs"}),
            ctx: ctx_with_mode(PermissionMode::Plan),
        };
        let d = h.handle(&ev).await.unwrap();
        match d {
            HookDecision::Deny { reason } => {
                assert!(
                    reason.contains("write"),
                    "deny reason 应包含工具名: {reason}"
                );
            }
            other => panic!("write 到非 plan 路径应被 deny, 得到 {other:?}"),
        }
    }

    /// Plan mode 下 edit 到 `.zhuye/plan/` 路径放行。
    #[tokio::test]
    async fn plan_mode_allows_edit_to_plan_dir() {
        let h = PlanModeGate::default_mode();
        let ev = HookEvent::PreToolUse {
            tool: "edit".into(),
            args: serde_json::json!({"path": "/workspace/.zhuye/plan/plan-v2.md"}),
            ctx: ctx_with_mode(PermissionMode::Plan),
        };
        assert_eq!(
            h.handle(&ev).await.unwrap(),
            HookDecision::Allow,
            "edit 到 .zhuye/plan/ 应在 Plan mode 放行"
        );
    }

    // ── 0.3 回归:bash 命令别名不得绕过 Plan mode ───────────────────

    /// 回归(0.3):PlanModeGate 此前只读 `args["cmd"]`,模型发
    /// `{"command": "rm -rf x"}` 时 cmd 为空串 → `classify_command("")`
    /// 返回 `Safe` → **写命令在 Plan mode 下被放行**。
    #[tokio::test]
    async fn plan_mode_bash_alias_cannot_bypass() {
        let h = PlanModeGate::default_mode();
        for key in ["cmd", "command", "cmdline"] {
            let ev = HookEvent::PreToolUse {
                tool: "bash".into(),
                args: serde_json::json!({ key: "rm -rf /tmp/x" }),
                ctx: ctx_with_mode(PermissionMode::Plan),
            };
            match h.handle(&ev).await.unwrap() {
                HookDecision::Deny { .. } => {}
                other => panic!("别名 {key} 的危险命令必须被 deny,得到 {other:?}"),
            }
        }
    }

    /// 回归(0.3):别名形式的安全命令仍应放行(防止修复过度收紧)。
    #[tokio::test]
    async fn plan_mode_bash_alias_safe_still_allowed() {
        let h = PlanModeGate::default_mode();
        for key in ["cmd", "command", "cmdline"] {
            let ev = HookEvent::PreToolUse {
                tool: "bash".into(),
                args: serde_json::json!({ key: "git status" }),
                ctx: ctx_with_mode(PermissionMode::Plan),
            };
            assert_eq!(
                h.handle(&ev).await.unwrap(),
                HookDecision::Allow,
                "别名 {key} 的安全命令应放行"
            );
        }
    }

    // ── 0.5 回归:plan 路径子串判断 ────────────────────────────────

    /// 回归(0.5):`.contains(".zhuye/plan/")` 是子串判断,穿越路径
    /// `/tmp/.zhuye/plan/../../etc/passwd` 只因**含**该子串就被放行。
    #[tokio::test]
    async fn plan_mode_plan_path_traversal_rejected() {
        let h = PlanModeGate::default_mode();
        for p in [
            "/tmp/.zhuye/plan/../../etc/passwd",
            "/workspace/.zhuye/plan/../../../etc/shadow",
            "/some/other/.zhuye/plan/../../x.txt",
        ] {
            let ev = HookEvent::PreToolUse {
                tool: "write".into(),
                args: serde_json::json!({"path": p}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            };
            match h.handle(&ev).await.unwrap() {
                HookDecision::Deny { .. } => {}
                other => panic!("plan 路径穿越 {p} 必须被 deny,得到 {other:?}"),
            }
        }
    }

    /// 回归:合法 plan 路径(相对 / 绝对 / 任意深度)仍须放行。
    #[test]
    fn plan_file_path_accepts_legit_plan_paths() {
        assert!(is_plan_file_path(".zhuye/plan/x.md"));
        assert!(is_plan_file_path("/workspace/.zhuye/plan/x.md"));
        assert!(is_plan_file_path("a/b/.zhuye/plan/x.md"));
        // 归一化后仍落在 plan 目录内的 `.` / `..` 组合也应放行。
        assert!(is_plan_file_path(".zhuye/plan/../plan/x.md"));
        assert!(!is_plan_file_path(".zhuye/planx.md"));
        assert!(!is_plan_file_path(".zhuye/plan"));
        assert!(!is_plan_file_path("src/.zhuye/plan.rs"));
        assert!(!is_plan_file_path("x.zhuye/plan/y.md"));
        // 穿越到 plan 目录之外 → 归一化后不再命中。
        assert!(!is_plan_file_path(".zhuye/plan/../../etc/passwd"));
    }

    /// v1.x:白名单补纯读调研工具(web_search / web_fetch / image_view /
    /// background_status / read_skill_resource)—— 此前白名单与可见工具
    /// 集漂移,Plan 调研被砍到 read/grep/glob/Safe-bash,连 web 检索都拦。
    #[tokio::test]
    async fn plan_mode_allows_read_only_research_tools() {
        let h = PlanModeGate::default_mode();
        for tool in [
            "web_search",
            "web_fetch",
            "image_view",
            "background_status",
            "read_skill_resource",
            "get_context_remaining",
        ] {
            assert_eq!(
                h.handle(&pre_event(tool, PermissionMode::Plan))
                    .await
                    .unwrap(),
                HookDecision::Allow,
                "{tool} 应在 Plan mode 白名单内(纯读调研工具)"
            );
        }

        // checkpoint / notebook_edit 按只读 action 细分放行。
        assert_eq!(
            h.handle(&HookEvent::PreToolUse {
                tool: "checkpoint".into(),
                args: serde_json::json!({"action": "list"}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            })
            .await
            .unwrap(),
            HookDecision::Allow
        );
        assert!(matches!(
            h.handle(&HookEvent::PreToolUse {
                tool: "checkpoint".into(),
                args: serde_json::json!({"action": "create"}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            })
            .await
            .unwrap(),
            HookDecision::Deny { .. }
        ));
        assert_eq!(
            h.handle(&HookEvent::PreToolUse {
                tool: "notebook_edit".into(),
                args: serde_json::json!({"action": "read"}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            })
            .await
            .unwrap(),
            HookDecision::Allow
        );
        assert!(matches!(
            h.handle(&HookEvent::PreToolUse {
                tool: "notebook_edit".into(),
                args: serde_json::json!({"action": "replace"}),
                ctx: ctx_with_mode(PermissionMode::Plan),
            })
            .await
            .unwrap(),
            HookDecision::Deny { .. }
        ));
    }
}
