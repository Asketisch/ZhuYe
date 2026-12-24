//! `zhuye serve` —— 常驻 stdio JSONL 会话服务,Python / TS SDK 的协议入口。
//!
//! wire 协议(见 `sdks/PROTOCOL.md`):
//! - **stdin**:每行一个 [`Submission`] JSON(`Op` 的 `"type"` snake_case 标签,
//!   与 exec / TUI 共用的 v0 协议);
//! - **stdout**:每行一个 [`Event`] JSON(turn 事件 + session 事件 + 远程工具
//!   请求,统一由单一 writer task 串行写出;tracing 日志走 stderr 不污染)。
//!
//! serve-local Op(不进 core,stdin 循环就地处理):
//! - `RegisterTools`:注册客户端自定义工具(`RemoteTool`);
//! - `ToolExecutionResponse`:投递远程工具执行回执。
//!
//! 生命周期:一个进程 = 一个常驻 `AgentThread`(多轮共享内存状态);
//! stdin EOF 或 `Op::Shutdown` → core 优雅收尾(emit `ShutdownComplete`)→ 退出。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;

use zhuye_core::AgentThread;
use zhuye_hooks::{DEFAULT_REMOTE_HOOK_TIMEOUT, HookEventKind, RemoteHook, RemoteHookBridge};
use zhuye_plugin::runtime::SharedPluginRuntime;
use zhuye_protocol::{EVENT_ID_NONE, ErrorEvent, Event, EventMsg, Op, Submission, UserInputItem};
use zhuye_tools::remote::{RemoteBridge, RemoteTool};
use zhuye_tools::{ToolRegistry, ToolSource};

use crate::headless::{
    HeadlessArgs, bootstrap_common, bootstrap_normal, bootstrap_resumed, expand_prompt_slash,
    resolve_resume_thread_id,
};

/// `serve` 协议客户端经 `Op::RegisterPromptSection` 注入的受控提示词段落。
struct RemotePromptSection {
    section_id: String,
    placement: zhuye_plugin::SectionPlacement,
    content: String,
}

impl zhuye_plugin::PromptSectionContributor for RemotePromptSection {
    fn section_id(&self) -> &str {
        &self.section_id
    }

    fn placement(&self) -> zhuye_plugin::SectionPlacement {
        self.placement
    }

    fn render_section(&self, _workspace: &std::path::Path, _model_spec: &str) -> Option<String> {
        (!self.content.trim().is_empty()).then(|| self.content.clone())
    }
}

/// 单次远程工具执行等待回执的默认上限。
const DEFAULT_REMOTE_TOOL_TIMEOUT_SECS: u64 = 120;
/// serve 退出时等待 writer 排空的上限(在跑 turn 的迟到事件直接丢弃)。
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// `serve` 子命令参数(与 `exec` 对齐,但 prompt 由 stdin Submission 驱动)。
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Agent 定义名(默认 `"default"`)。
    #[arg(long)]
    pub agent: Option<String>,
    /// 任务不持久化(内存 store)。
    #[arg(long, default_value_t = false)]
    pub ephemeral_tasks: bool,
    /// 团队不持久化(内存 store)。
    #[arg(long, default_value_t = false)]
    pub ephemeral_teams: bool,
    /// 从 cwd 向上探测项目根作为工作区。
    #[arg(long, default_value_t = false)]
    pub auto_root: bool,
    /// 启动即进入 Plan mode(只读)。
    #[arg(long, default_value_t = false)]
    pub plan_mode: bool,
    /// v1.11 基建#11:显式完全托管模式(别名 `--yolo`)—— 会话以
    /// `PermissionMode::Bubble` 启动,审批门启用时非高危工具自动批准。
    /// 与 `--plan-mode` 互斥。
    #[arg(
        long,
        alias = "yolo",
        default_value_t = false,
        conflicts_with = "plan_mode"
    )]
    pub full_auto: bool,
    /// 按 thread id 恢复历史 session(与 `-c` / `-r` 三选一)。
    #[arg(long, value_name = "UUID", conflicts_with_all = ["continue_last", "resume_by"])]
    pub resume: Option<String>,
    /// 续最近一次 session。
    #[arg(long, short = 'c', conflicts_with_all = ["resume", "resume_by"])]
    pub continue_last: bool,
    /// 按序号 resume(1-indexed,newest first)。
    #[arg(long, short = 'r', value_name = "N", conflicts_with_all = ["resume", "continue_last"])]
    pub resume_by: Option<usize>,
    /// 显式启用的插件 id(可多次,如 `--plugin demo@inline`)。
    /// 传入时**覆盖** config 的 `[plugins].enabled_plugins`,SDK 嵌入方
    /// 据此按需精确加载;未传维持配置驱动。
    #[arg(long = "plugin", value_name = "ID")]
    pub plugins: Vec<String>,
    /// 显式禁用的插件 id（可多次传入，如 `--disable-plugin plan-mode`）。
    #[arg(long = "disable-plugin", value_name = "ID")]
    pub disable_plugins: Vec<String>,
    /// 插件装配预设档位（`standard` 默认全开；`pure` 仅留纯净基座与显式启用插件）。
    #[arg(
        long = "plugin-profile",
        alias = "profile",
        value_enum,
        value_name = "PROFILE"
    )]
    pub plugin_profile: Option<crate::headless::CliPluginProfile>,
}

impl From<&ServeArgs> for HeadlessArgs {
    fn from(a: &ServeArgs) -> Self {
        Self {
            agent: a.agent.clone(),
            ephemeral_tasks: a.ephemeral_tasks,
            ephemeral_teams: a.ephemeral_teams,
            auto_root: a.auto_root,
            plan_mode: a.plan_mode,
            full_auto: a.full_auto,
            // serve 是 SDK 嵌入入口:内置 hook 需在 `[hooks].enabled`
            // 显式列出才启用(理由见 HeadlessArgs::hooks_explicit_only)。
            hooks_explicit_only: true,
            // --plugin 显式列表:非空时覆盖 config 的 enabled_plugins。
            plugins: (!a.plugins.is_empty()).then(|| a.plugins.clone()),
            disable_plugins: a.disable_plugins.clone(),
            plugin_profile: a.plugin_profile.map(Into::into),
        }
    }
}

/// 入口:构造 tokio runtime 并阻塞跑 [`serve_main`]。
pub fn run_serve(args: ServeArgs) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve_main(args))
}

/// 装配 session(或 resume)后进入 stdin 循环;所有事件经单一 `SessionEventBus` 串行写进程 stdout。
async fn serve_main(args: ServeArgs) -> anyhow::Result<()> {
    let hargs = HeadlessArgs::from(&args);
    let common = bootstrap_common(&hargs).await?;
    let resume_id =
        resolve_resume_thread_id(args.resume.as_deref(), args.continue_last, args.resume_by)?;
    let session = match resume_id.as_deref() {
        Some(id) => bootstrap_resumed(common, &hargs, id).await?,
        None => bootstrap_normal(common, &hargs).await?,
    };

    // 修复原因/依据：此前 `serve_main` 的 stdout writer 与 `spawn_reload_drainer` 独立抢占
    // `stdout().lock()`；统一通过 `SessionEventBus` 单通道串行输出，并在同一写线内
    // tee 全量去重后的 wire 事件至 `ActivityLogger`，确保 `TurnStarted`/`TurnComplete` 等
    // 回合事件同步落盘而不与 `subscribe_session` 重复。
    let mut bus = crate::event_bus::SessionEventBus::spawn_stdout_with_activity(
        session.activity_logger.clone(),
    );
    bus.forward_receiver(session.reload_rx);
    let sink = bus.sender();

    // `smart-switch` 主动配额轮询已下沉至 `ModelRoutingPlugin::mount` 随插件生命周期托管。
    let stdin = tokio::io::stdin();
    let res = serve_session(
        session.thread.clone(),
        session.tools,
        session.plugin_runtime,
        stdin,
        sink,
    )
    .await;

    // 先触发优雅关机（使 SessionEnd 钩子与最终 rollout 落盘有机会收尾），再取消并排空事件总线。
    let _ = session
        .thread
        .shutdown_and_wait(std::time::Duration::from_secs(3))
        .await;
    session.thread.cancel_token().cancel();
    bus.finish(WRITER_DRAIN_TIMEOUT).await;
    res?;
    Ok(())
}

/// serve 核心循环(IO 参数化,便于集成测试用内存管道驱动)。
///
/// `reader` 产 Submission JSONL 行;所有事件(turn / session / 远程工具
/// 请求)汇入 `sink`。返回即代表会话结束(EOF / Shutdown / 读错误)。
///
/// `plugin_runtime` 用于把 `/plugin:ns:name args` 形式的用户输入展开为
/// 插件命令正文后再转发 core;不需要命令展开的调用方传
/// [`empty_plugin_runtime`]。
pub async fn serve_session<R>(
    thread: Arc<AgentThread>,
    tools: Arc<ToolRegistry>,
    plugin_runtime: SharedPluginRuntime,
    reader: R,
    sink: mpsc::Sender<Event>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
{
    // 握手事件:serve 启动即主动 emit `session_configured`,SDK 的
    // spawn() 以此判定就绪 —— core 只在首条 user_input 处理时才发
    // (submission_loop 的 `!session_emitted` 分支),若依赖它,客户端
    // "等握手再发首条输入"会死锁。core 的首发在下方两条转发路径里
    // 被跳过,wire 上只出现本条。
    // 握手事件:serve 启动即按约先 emit `plugins_configured` 再 emit `session_configured`，
    // 让 Desktop / CLI / SDK 在就绪握手完成的瞬间即可同步获取启用/禁用插件快照；
    // 既有调用方仅等待 `session_configured` 时同样完全向后兼容。
    if thread.config().has_plugin_capabilities() {
        let cap = thread.plugin_capabilities();
        sink.send(Event::new(EVENT_ID_NONE, EventMsg::PluginsConfigured(cap)))
            .await?;
    }
    {
        let ev = proactive_session_configured(&thread);
        sink.send(ev).await?;
    }
    // 修复原因/依据：审计落盘统一由 `SessionEventBus` 单通道 tee 负责（logger 实例
    // 由 `headless::bootstrap_session` 按 `[telemetry].activity` 开关构建并随会话
    // 传递），移除此处冗余的 `ActivityLogger` 避免每条事件重复双写。
    // 远程工具与钩子桥:请求事件经独立通道产出,由专职 task 转发到 sink。
    let (bridge, mut bridge_rx) = RemoteBridge::new(64);
    let (hook_bridge, mut hook_bridge_rx) = RemoteHookBridge::new(64);
    let mut registered_remote_hooks: HashSet<String> = HashSet::new();
    let mut registered_remote_sections: HashSet<String> = HashSet::new();
    let mut registered_remote_commands: std::collections::HashMap<
        String,
        zhuye_plugin::LoadedCommand,
    > = std::collections::HashMap::new();
    let mut session_rx = thread.subscribe_session();
    let mut fwd_handles = Vec::new();
    {
        let sink2 = sink.clone();
        fwd_handles.push(tokio::spawn(async move {
            while let Some(ev) = bridge_rx.recv().await {
                if sink2.send(ev).await.is_err() {
                    break;
                }
            }
        }));
    }
    {
        let sink_h = sink.clone();
        fwd_handles.push(tokio::spawn(async move {
            while let Some(ev) = hook_bridge_rx.recv().await {
                if sink_h.send(ev).await.is_err() {
                    break;
                }
            }
        }));
    }
    {
        let sink3 = sink.clone();
        fwd_handles.push(tokio::spawn(async move {
            while let Some(ev) = session_rx.recv().await {
                // ShutdownComplete 由 Shutdown 分支同步排空该 submission
                // 的 handle 转发(保证送达后才退出循环);SessionConfigured
                // 由启动时的主动发射覆盖。此处跳过两者,避免重复。
                if matches!(
                    ev.msg,
                    EventMsg::ShutdownComplete
                        | EventMsg::SessionConfigured(_)
                        | EventMsg::PluginsConfigured(_)
                ) {
                    continue;
                }
                // 修复原因/依据：带 submission id 的同步应答（SideChannel / PluginState /
                // Error / PromptList / PromptSwitched）已由 per-submission 通道先于
                // `submission_closed` 转发；若 session 广播转发器重复写出同一事件，
                // 在 Tokio 调度竞态下会出现 `['error', 'submission_closed', 'error']`。
                // 全局广播（id 为空）仍经此处统一写出。
                if ev.id != EVENT_ID_NONE
                    && matches!(
                        ev.msg,
                        EventMsg::SideChannelStarted(_)
                            | EventMsg::SideChannelFinished(_)
                            | EventMsg::SideChannelStatus(_)
                            | EventMsg::PluginState(_)
                            | EventMsg::Error(_)
                            | EventMsg::PromptList(_)
                            | EventMsg::PromptSwitched(_)
                            | EventMsg::SteerQueued(_)
                            | EventMsg::SessionTitleUpdated(_)
                            | EventMsg::PendingInteractions(_)
                            | EventMsg::SessionForked(_)
                            | EventMsg::Custom(_)
                    )
                {
                    continue;
                }
                if sink3.send(ev).await.is_err() {
                    break;
                }
            }
        }));
    }

    let remote_timeout = remote_tool_timeout_from_env();
    let max_line_bytes = max_submission_line_bytes_from_env();
    let mut reader = BufReader::new(reader);
    loop {
        let line = match read_line_bounded(&mut reader, max_line_bytes).await {
            Ok(BoundedLine::Line(l)) => l,
            Ok(BoundedLine::TooLong { dropped_bytes }) => {
                // 修复原因/依据：此前 `BufReader::lines()` 会先把整行无上限读入内存再解析，
                // 单条恶意或异常超长行即可 OOM；超限时停止缓冲并丢弃至行尾后继续服务后续请求。
                let _ = sink
                    .send(Event::new(
                        EVENT_ID_NONE,
                        EventMsg::Error(ErrorEvent {
                            code: "invalid_submission".into(),
                            message: format!(
                                "serve: submission 单行超过上限 {max_line_bytes} 字节（实际丢弃约 {dropped_bytes} 字节），已跳过"
                            ),
                            details: Some(serde_json::json!({
                                "max_bytes": max_line_bytes,
                                "dropped_bytes": dropped_bytes,
                            })),
                        }),
                    ))
                    .await;
                continue;
            }
            Ok(BoundedLine::InvalidUtf8 { message }) => {
                // 修复原因/依据：非 UTF-8 坏行应与非法 JSON 一样仅回报 invalid_submission 并继续服务后续请求，而非断开会话。
                let _ = sink
                    .send(Event::new(
                        EVENT_ID_NONE,
                        EventMsg::Error(ErrorEvent {
                            code: "invalid_submission".into(),
                            message: format!("serve: submission 行非有效 UTF-8: {message}"),
                            details: None,
                        }),
                    ))
                    .await;
                continue;
            }
            Ok(BoundedLine::Eof) => {
                tracing::info!("serve: stdin EOF,shutting down");
                break;
            }
            Err(e) => return Err(anyhow::anyhow!("serve: read stdin failed: {e}")),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sub: Submission = match serde_json::from_str(trimmed) {
            Ok(s) => s,
            Err(e) => {
                // 坏行不终止会话:emit Error 事件让客户端知道,继续读下一行。
                let preview: String = trimmed.chars().take(120).collect();
                let _ = sink
                    .send(Event::new(
                        EVENT_ID_NONE,
                        EventMsg::Error(ErrorEvent {
                            code: "invalid_submission".into(),
                            message: format!("serve: submission JSONL 解析失败: {e}"),
                            details: Some(serde_json::json!({ "line": preview })),
                        }),
                    ))
                    .await;
                continue;
            }
        };

        // serve-local Op:进程内处理,不进 core。
        match &sub.op {
            Op::RegisterTools { tools: specs } => {
                for spec in specs {
                    register_remote_tool(&tools, spec.clone(), &bridge, remote_timeout, &sink)
                        .await;
                }
                // v1.x 保温:工具清单变化 → bump 缓存代际(下一请求 wire
                // 的 tools 段变化,保温候选 fire 时失效重验)。
                thread.config().bump_cache_generation();
            }
            Op::UnregisterTools { names } => {
                let mut changed = false;
                for name in names {
                    match tools.source_of(name) {
                        Some(ToolSource::Remote) => {
                            if tools.unregister(name) {
                                changed = true;
                            }
                        }
                        Some(_) => {
                            let _ = sink
                                .send(Event::new(
                                    EVENT_ID_NONE,
                                    EventMsg::Error(ErrorEvent {
                                        code: "tool_unregister_denied".into(),
                                        message: format!(
                                            "serve: 拒绝反注册非 Remote 来源工具 '{name}'"
                                        ),
                                        details: None,
                                    }),
                                ))
                                .await;
                        }
                        None => {}
                    }
                }
                if changed {
                    thread.config().bump_cache_generation();
                }
            }
            Op::ToolExecutionOutputDelta {
                call_id,
                stream,
                chunk,
            } => {
                bridge.emit_output_delta(call_id, stream, chunk);
            }
            Op::ToolExecutionResponse { call_id, output } => {
                bridge.complete(call_id, output.clone());
            }
            Op::RegisterHooks { hooks } => {
                for spec in hooks {
                    if spec.name.trim().is_empty() {
                        let _ = sink
                            .send(Event::new(
                                EVENT_ID_NONE,
                                EventMsg::Error(ErrorEvent {
                                    code: "hook_name_invalid".into(),
                                    message: "serve: register_hooks 收到空钩子名,已跳过".into(),
                                    details: None,
                                }),
                            ))
                            .await;
                        continue;
                    }
                    let parsed_events: Vec<HookEventKind> = spec
                        .events
                        .iter()
                        .filter_map(|e| HookEventKind::from_name(e))
                        .collect();
                    if parsed_events.is_empty() {
                        let _ = sink
                            .send(Event::new(
                                EVENT_ID_NONE,
                                EventMsg::Error(ErrorEvent {
                                    code: "hook_events_invalid".into(),
                                    message: format!(
                                        "serve: 钩子 '{}' 未包含可识别事件名",
                                        spec.name
                                    ),
                                    details: None,
                                }),
                            ))
                            .await;
                        continue;
                    }
                    // 安全边界：禁止远程钩子冒名覆盖或随后经 UnregisterHooks 删除已挂载的非远程/内置安全钩子。
                    if !registered_remote_hooks.contains(&spec.name)
                        && thread.hook_engine().contains(&spec.name)
                    {
                        let _ = sink
                            .send(Event::new(
                                EVENT_ID_NONE,
                                EventMsg::Error(ErrorEvent {
                                    code: "hook_name_conflict".into(),
                                    message: format!(
                                        "serve: 钩子 '{}' 与现有非远程/内置钩子重名，已拒绝注册",
                                        spec.name
                                    ),
                                    details: None,
                                }),
                            ))
                            .await;
                        continue;
                    }
                    if registered_remote_hooks.contains(&spec.name) {
                        thread.hook_engine().unregister(&spec.name);
                    }
                    let remote_hook = RemoteHook::new(
                        spec.name.clone(),
                        parsed_events,
                        spec.matcher.clone(),
                        Arc::clone(&hook_bridge),
                        DEFAULT_REMOTE_HOOK_TIMEOUT,
                    );
                    thread.register_hook(remote_hook);
                    registered_remote_hooks.insert(spec.name.clone());
                }
            }
            Op::UnregisterHooks { names } => {
                for name in names {
                    // 安全边界：仅允许移除本 serve 会话通过 `RegisterHooks` 注册的远程钩子。
                    if registered_remote_hooks.remove(name) {
                        thread.hook_engine().unregister(name);
                    }
                }
            }
            Op::HookInvocationResponse {
                invocation_id,
                decision,
            } => {
                hook_bridge.complete(invocation_id, decision.clone());
            }
            Op::SetPluginEnabled { plugin_id, enabled } => {
                let errors = if let Some(rt) = plugin_runtime.lock().await.as_mut() {
                    let _ = rt.set_plugin_enabled(plugin_id, *enabled).await;
                    rt.take_last_reload_errors()
                } else {
                    vec!["plugin runtime unavailable".to_string()]
                };
                emit_plugin_control_errors(&sink, &sub.id, &errors).await;
                let cap = thread.plugin_capabilities();
                let _ = sink
                    .send(Event::new(sub.id.clone(), EventMsg::PluginState(cap)))
                    .await;
            }
            Op::UpdatePluginConfig {
                plugin_name,
                config,
                replace,
            } => {
                let errors = if let Some(rt) = plugin_runtime.lock().await.as_mut() {
                    let _ = rt
                        .update_plugin_config(plugin_name, config.clone(), *replace)
                        .await;
                    rt.take_last_reload_errors()
                } else {
                    vec!["plugin runtime unavailable".to_string()]
                };
                emit_plugin_control_errors(&sink, &sub.id, &errors).await;
                let cap = thread.plugin_capabilities();
                let _ = sink
                    .send(Event::new(sub.id.clone(), EventMsg::PluginState(cap)))
                    .await;
            }
            Op::ReloadPlugins { immediate } => {
                let errors = if let Some(rt) = plugin_runtime.lock().await.as_mut() {
                    let _ = rt.reload_current(*immediate).await;
                    rt.take_last_reload_errors()
                } else {
                    vec!["plugin runtime unavailable".to_string()]
                };
                emit_plugin_control_errors(&sink, &sub.id, &errors).await;
                let cap = thread.plugin_capabilities();
                let _ = sink
                    .send(Event::new(sub.id.clone(), EventMsg::PluginState(cap)))
                    .await;
            }
            Op::RegisterPromptSection {
                section_id,
                placement,
                content,
            } => {
                let id = section_id.trim();
                if id.is_empty() {
                    let _ = sink
                        .send(Event::new(
                            EVENT_ID_NONE,
                            EventMsg::Error(ErrorEvent {
                                code: "prompt_section_id_invalid".into(),
                                message: "serve: register_prompt_section 收到空 section_id,已跳过"
                                    .into(),
                                details: None,
                            }),
                        ))
                        .await;
                } else {
                    let place = match placement.trim().to_ascii_lowercase().as_str() {
                        "dynamic_reminder" | "dynamic" => {
                            zhuye_plugin::SectionPlacement::DynamicReminder
                        }
                        _ => zhuye_plugin::SectionPlacement::FrozenHeader,
                    };
                    let contributor = Arc::new(RemotePromptSection {
                        section_id: id.to_string(),
                        placement: place,
                        content: content.clone(),
                    });
                    if let Some(rt) = plugin_runtime.lock().await.as_ref() {
                        rt.upsert_external_prompt_section(contributor);
                    } else {
                        let handle = thread.plugin_prompt_sections_handle();
                        let conflict = {
                            let mut sink_guard = handle.write();
                            // 修复原因/依据：无 plugin_runtime 的回退分支不得覆盖/随后注销非远程段落；
                            // 将写锁限定在同步代码块内，避免跨越 await 发送错误事件触发 await_holding_lock。
                            if !registered_remote_sections.contains(id)
                                && sink_guard.iter().any(|s| s.section_id() == id)
                            {
                                true
                            } else {
                                sink_guard.retain(|s| s.section_id() != id);
                                sink_guard.push(contributor);
                                sink_guard.sort_by(|a, b| a.section_id().cmp(b.section_id()));
                                false
                            }
                        };
                        if conflict {
                            let _ = sink
                                .send(Event::new(
                                    EVENT_ID_NONE,
                                    EventMsg::Error(ErrorEvent {
                                        code: "prompt_section_id_conflict".into(),
                                        message: format!(
                                            "serve: section_id '{id}' 与现有非远程段落重名，已拒绝注册"
                                        ),
                                        details: None,
                                    }),
                                ))
                                .await;
                            continue;
                        }
                        let _ = thread.config().invalidate_prompt_cache();
                    }
                    registered_remote_sections.insert(id.to_string());
                }
            }
            Op::UnregisterPromptSection { section_id } => {
                let id = section_id.trim();
                // 安全边界：仅允许移除本 serve 会话通过 `RegisterPromptSection` 注册的段落。
                if registered_remote_sections.remove(id) {
                    if let Some(rt) = plugin_runtime.lock().await.as_ref() {
                        rt.remove_external_prompt_section(id);
                    } else {
                        let handle = thread.plugin_prompt_sections_handle();
                        let mut sink_guard = handle.write();
                        sink_guard.retain(|s| s.section_id() != id);
                        let _ = thread.config().invalidate_prompt_cache();
                    }
                }
            }
            Op::RegisterCommands { commands } => {
                let mut changed = false;
                for spec in commands {
                    let name = spec.name.trim();
                    if name.is_empty() {
                        let _ = sink
                            .send(Event::new(
                                EVENT_ID_NONE,
                                EventMsg::Error(ErrorEvent {
                                    code: "command_name_invalid".into(),
                                    message: "serve: register_commands 收到空命令名,已跳过".into(),
                                    details: None,
                                }),
                            ))
                            .await;
                        continue;
                    }
                    registered_remote_commands.insert(
                        name.to_string(),
                        zhuye_plugin::LoadedCommand::inline(
                            name,
                            spec.description.clone(),
                            spec.body.clone(),
                        ),
                    );
                    changed = true;
                }
                if changed && let Some(rt) = plugin_runtime.lock().await.as_ref() {
                    let all: Vec<zhuye_plugin::LoadedCommand> =
                        registered_remote_commands.values().cloned().collect();
                    rt.commands_registry().add_plugin("__serve_remote__", all);
                }
            }
            Op::UnregisterCommands { names } => {
                let mut changed = false;
                for name in names {
                    if registered_remote_commands.remove(name.trim()).is_some() {
                        changed = true;
                    }
                }
                if changed && let Some(rt) = plugin_runtime.lock().await.as_ref() {
                    if registered_remote_commands.is_empty() {
                        rt.commands_registry().remove_plugin("__serve_remote__");
                    } else {
                        let all: Vec<zhuye_plugin::LoadedCommand> =
                            registered_remote_commands.values().cloned().collect();
                        rt.commands_registry().add_plugin("__serve_remote__", all);
                    }
                }
            }
            _ if matches!(sub.op, Op::Shutdown) => {
                // 转发给 core:触发 cancel + emit ShutdownComplete(turn
                // 通道与 session 扇出都会带上),随后退出循环。
                let sub_id = sub.id.clone();
                let mut handle = thread.submit(sub).await;
                while let Some(ev) = handle.next().await {
                    if sink.send(ev).await.is_err() {
                        break;
                    }
                }
                // 收尾标记:客户端迭代器已被 shutdown_complete 终结,
                // 此处仅为保持「每条 serve 提交的 submission 恰好一条
                // submission_closed」不变量(消费方此时已摘除 listener,
                // 该事件被无害丢弃)。
                let _ = sink
                    .send(Event::new(sub_id, EventMsg::SubmissionClosed))
                    .await;
                tracing::info!("serve: shutdown requested");
                break;
            }
            _ => {
                // v1.6.1:内置 `/prompt` slash 优先于插件展开 —— 命中时改投
                // `Op::PromptCommand`(引擎应答 PromptList / PromptSwitched,
                // 由转发 task 经 per-submission 通道送回客户端)。
                let prompt_text = match &sub.op {
                    Op::UserInput { items, .. } if items.len() == 1 => match &items[0] {
                        UserInputItem::Text { text } => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(text) = prompt_text {
                    if let Some(mut prompt_sub) = expand_prompt_slash(&text) {
                        let sub_id = sub.id.clone();
                        // 修复原因/依据:expand_prompt_slash 内部用新 UUID 构造 Submission,
                        // 写回客户端原始 sub.id 以保证 PromptList/PromptSwitched 事件 id 与请求一致。
                        prompt_sub.id = sub_id.clone();
                        let mut handle = thread.submit(prompt_sub).await;
                        let sink5 = sink.clone();
                        tokio::spawn(async move {
                            while let Some(ev) = handle.next().await {
                                // SessionConfigured / PluginsConfigured 已在握手阶段先发或走 session 扇出通道，此处跳过避免重复。
                                if matches!(
                                    ev.msg,
                                    EventMsg::SessionConfigured(_) | EventMsg::PluginsConfigured(_)
                                ) {
                                    continue;
                                }
                                if sink5.send(ev).await.is_err() {
                                    break;
                                }
                            }
                            let _ = sink5
                                .send(Event::new(sub_id, EventMsg::SubmissionClosed))
                                .await;
                        });
                        continue;
                    }
                }
                // 普通 Submission:插件命令展开后转发 core;turn 事件由后台
                // reader 汇入 sink(允许上一 turn 未结束时提交下一 turn,
                // engine 侧串行排队)。
                let sub = expand_plugin_submission(sub, &plugin_runtime).await;
                let sub_id = sub.id.clone();
                let mut handle = thread.submit(sub).await;
                let sink4 = sink.clone();
                tokio::spawn(async move {
                    while let Some(ev) = handle.next().await {
                        // SessionConfigured / PluginsConfigured 已在握手阶段先发或走 session 扇出通道，此处跳过避免重复。
                        if matches!(
                            ev.msg,
                            EventMsg::SessionConfigured(_) | EventMsg::PluginsConfigured(_)
                        ) {
                            continue;
                        }
                        if sink4.send(ev).await.is_err() {
                            break;
                        }
                    }
                    // v1.3 SDK:per-turn 通道排空 = 该 submission 在 core
                    // 处理完毕,不会再有任何事件 → 发收尾标记。非 turn 操作
                    // (compact / rewind / 权限模式切换 / goal 等)没有
                    // turn_complete 之类的终态事件,SDK 的 `submit_op`
                    // 迭代器靠本事件收尾,否则会永久阻塞;turn 类 submission
                    // 的迭代器已先被 turn_complete/turn_aborted 终结,
                    // listener 已摘除,本事件被无害丢弃。
                    let _ = sink4
                        .send(Event::new(sub_id, EventMsg::SubmissionClosed))
                        .await;
                });
            }
        }
    }

    // 收尾:停长驻转发 task(它们的 sink clone 会让 writer 永远等不到
    // 通道关闭);serve_main 侧的 writer 有界排空兜底。
    for h in fwd_handles {
        h.abort();
    }
    drop(sink);
    Ok(())
}

/// serve 侧的插件命令展开:仅处理「单条 Text 的 UserInput」—— SDK 组合
/// 输入(多 item / 非 Text)不做命令替换。命中但展开失败时 warn +
/// 原样转发(不中断已建立的 serve 会话)。
///
/// 修复原因/依据:此前直接返回 `expand_plugin_command` 新建的 `Submission`,
/// 会把客户端传入的 `sub.id` 替换成随机新 UUID 并丢弃 `thread_settings`,
/// 导致 `turn_started` / `submission_closed` 的事件 id 与请求失配(SDK `prompt()`
/// 监听原 `sub.id` 会永久挂起),且回合级模型/权限覆盖丢失。此处只原位替换文本与
/// `source_command`,完整保留 `sub.id` 与 `thread_settings`。
async fn expand_plugin_submission(
    mut sub: Submission,
    plugin_runtime: &SharedPluginRuntime,
) -> Submission {
    let text = match &sub.op {
        Op::UserInput { items, .. } if items.len() == 1 => match &items[0] {
            UserInputItem::Text { text } if text.starts_with('/') => text.clone(),
            _ => return sub,
        },
        _ => return sub,
    };
    let registry = {
        let guard = plugin_runtime.lock().await;
        match guard.as_ref() {
            Some(rt) => rt.commands(),
            None => return sub,
        }
    };
    match zhuye_plugin::expand_user_input(&text, &registry) {
        None => sub,
        Some(Ok(expanded)) => {
            tracing::info!(command = %expanded.name, "serve: plugin command expanded");
            if let Op::UserInput { items, .. } = &mut sub.op
                && let Some(UserInputItem::Text { text: slot }) = items.first_mut()
            {
                *slot = expanded.body;
            }
            sub.source_command = Some(expanded.name);
            sub
        }
        Some(Err(e)) => {
            tracing::warn!(error = %e, "serve: 插件命令展开失败,原样转发");
            sub
        }
    }
}

/// 注册单个远程工具:空名 / 与既有工具撞名时 emit Error 事件并跳过
/// (不覆盖内置或已注册工具 —— 客户端据此换名重试)。
async fn register_remote_tool(
    tools: &Arc<ToolRegistry>,
    spec: zhuye_protocol::RemoteToolSpec,
    bridge: &Arc<RemoteBridge>,
    timeout: Duration,
    sink: &mpsc::Sender<Event>,
) {
    if spec.name.is_empty() {
        let _ = sink
            .send(Event::new(
                EVENT_ID_NONE,
                EventMsg::Error(ErrorEvent {
                    code: "tool_name_invalid".into(),
                    message: "serve: register_tools 收到空工具名,已跳过".into(),
                    details: None,
                }),
            ))
            .await;
        return;
    }
    if tools.get(&spec.name).is_some() {
        let _ = sink
            .send(Event::new(
                EVENT_ID_NONE,
                EventMsg::Error(ErrorEvent {
                    code: "tool_name_conflict".into(),
                    message: format!(
                        "serve: 工具名 '{}' 已被占用(内置或已注册远程工具),已跳过",
                        spec.name
                    ),
                    details: None,
                }),
            ))
            .await;
        return;
    }
    tools.register_with_source(
        ToolSource::Remote,
        Arc::new(RemoteTool::new(spec.clone(), bridge.clone(), timeout)),
    );
    tracing::info!(tool = %spec.name, "serve: 远程工具已注册");
}

/// 默认单条 JSONL submission 最大字节数（16 MiB，兼容多模态/大工具输出回执）。
const DEFAULT_MAX_SUBMISSION_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SUBMISSION_LINE_BYTES_ENV: &str = "ZHUYE_SERVE_MAX_LINE_BYTES";

enum BoundedLine {
    Line(String),
    TooLong { dropped_bytes: usize },
    InvalidUtf8 { message: String },
    Eof,
}

fn max_submission_line_bytes_from_env() -> usize {
    std::env::var(MAX_SUBMISSION_LINE_BYTES_ENV)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_SUBMISSION_LINE_BYTES)
}

/// 流式按上限读取一行：超过 `max_bytes` 后不再向缓冲追加，并继续丢弃至 `\n` 或 EOF，
/// 防止单条超长输入 OOM 并避免半截行污染下一条 JSONL Submission。
async fn read_line_bounded<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut too_long = false;
    let mut dropped_bytes = 0usize;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if too_long {
                return Ok(BoundedLine::TooLong { dropped_bytes });
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            return Ok(match String::from_utf8(buf) {
                Ok(s) => BoundedLine::Line(s),
                Err(e) => BoundedLine::InvalidUtf8 {
                    message: e.to_string(),
                },
            });
        }
        if let Some(pos) = chunk.iter().position(|b| *b == b'\n') {
            let segment = &chunk[..pos];
            if !too_long && buf.len().saturating_add(segment.len()) <= max_bytes {
                buf.extend_from_slice(segment);
                reader.consume(pos + 1);
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
                return Ok(match String::from_utf8(buf) {
                    Ok(s) => BoundedLine::Line(s),
                    Err(e) => BoundedLine::InvalidUtf8 {
                        message: e.to_string(),
                    },
                });
            }
            dropped_bytes = dropped_bytes.saturating_add(buf.len() + segment.len());
            buf.clear();
            reader.consume(pos + 1);
            return Ok(BoundedLine::TooLong { dropped_bytes });
        }
        let len = chunk.len();
        if !too_long && buf.len().saturating_add(len) <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            if !too_long {
                dropped_bytes = dropped_bytes.saturating_add(buf.len());
                buf.clear();
                too_long = true;
            }
            dropped_bytes = dropped_bytes.saturating_add(len);
        }
        reader.consume(len);
    }
}

async fn emit_plugin_control_errors(sink: &mpsc::Sender<Event>, sub_id: &str, errors: &[String]) {
    if errors.is_empty() {
        return;
    }
    let code = if errors.len() == 1 && errors[0] == "plugin runtime unavailable" {
        "plugin_runtime_unavailable"
    } else {
        "plugin_control_failed"
    };
    let _ = sink
        .send(Event::new(
            sub_id.to_string(),
            EventMsg::Error(ErrorEvent {
                code: code.into(),
                message: format!("serve: 插件控制面操作部分或全部失败: {}", errors.join("; ")),
                details: Some(serde_json::json!({ "errors": errors })),
            }),
        ))
        .await;
}

/// env `ZHUYE_REMOTE_TOOL_TIMEOUT_SECS` → 单次远程工具等待上限。
/// 非法值回退默认(120s)。
fn remote_tool_timeout_from_env() -> Duration {
    let secs = std::env::var("ZHUYE_REMOTE_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REMOTE_TOOL_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// 构造 serve 启动时的 `session_configured` 握手事件。
///
/// 与 submission_loop 首条 user_input 分支同款填充逻辑:provider 取
/// spec 前缀,context window 走 `[context_windows]` 覆盖表 →
/// `context_window_for` 回退表,并同步写共享句柄(供
/// `get_context_remaining` 工具读到同一值)。热重载切 model 后由
/// reload 通道重新 emit(不经本函数)。
fn proactive_session_configured(thread: &Arc<AgentThread>) -> Event {
    let cfg = thread.config();
    let model = cfg.current_model();
    let provider = zhuye_llm::ModelRegistry::provider_name(&model)
        .unwrap_or("unknown")
        .to_string();
    let sc = cfg.session_configured_event(model, provider);
    Event::new(EVENT_ID_NONE, EventMsg::SessionConfigured(sc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 有界读行器拒绝超长行并保持后续行完整() {
        let input = b"0123456789abcdef\n{\"ok\":true}\r\n";
        let mut reader = BufReader::new(&input[..]);
        match read_line_bounded(&mut reader, 8).await.unwrap() {
            BoundedLine::TooLong { dropped_bytes } => assert_eq!(dropped_bytes, 16),
            _ => panic!("expected TooLong"),
        }
        match read_line_bounded(&mut reader, 64).await.unwrap() {
            BoundedLine::Line(line) => assert_eq!(line, "{\"ok\":true}"),
            _ => panic!("expected valid second line"),
        }
        assert!(matches!(
            read_line_bounded(&mut reader, 64).await.unwrap(),
            BoundedLine::Eof
        ));
    }

    #[test]
    fn 远程工具超时_env_解析与回退() {
        // 默认值。
        // SAFETY: 单测内短临界区设置 env(测试进程内串行执行)。
        unsafe {
            std::env::remove_var("ZHUYE_REMOTE_TOOL_TIMEOUT_SECS");
        }
        assert_eq!(remote_tool_timeout_from_env(), Duration::from_secs(120));
        unsafe {
            std::env::set_var("ZHUYE_REMOTE_TOOL_TIMEOUT_SECS", "5");
        }
        assert_eq!(remote_tool_timeout_from_env(), Duration::from_secs(5));
        unsafe {
            std::env::set_var("ZHUYE_REMOTE_TOOL_TIMEOUT_SECS", "not-a-number");
        }
        assert_eq!(remote_tool_timeout_from_env(), Duration::from_secs(120));
        unsafe {
            std::env::remove_var("ZHUYE_REMOTE_TOOL_TIMEOUT_SECS");
        }
    }
}
