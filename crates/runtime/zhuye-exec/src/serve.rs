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

use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;

use zhuye_core::AgentThread;
use zhuye_llm::SMART_SWITCH_POLL_SECS;
use zhuye_plugin::runtime::SharedPluginRuntime;
use zhuye_protocol::{
    EVENT_ID_NONE, ErrorEvent, Event, EventMsg, Op, RoutingEvent, RoutingEventKind, Submission,
    UserInputItem,
};
use zhuye_tools::remote::{RemoteBridge, RemoteTool};
use zhuye_tools::{ToolRegistry, ToolSource};

use crate::headless::{
    HeadlessArgs, bootstrap_common, bootstrap_normal, bootstrap_resumed, expand_prompt_slash,
    resolve_resume_thread_id,
};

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
        }
    }
}

/// v1.12 智能切换:smart-switch 编排器的常驻轮询任务。
///
/// 周期 [`zhuye_llm::SMART_SWITCH_POLL_SECS`](默认 5 分钟;interval 首
/// tick 立即触发 = 启动即做一轮预判)。每轮:
/// - `poll_once` → 耗尽凭据提前冷却 / 恢复凭据解除冷却;
/// - 与上一轮对比 `drained_groups`,新出现的整组耗尽 → 发
///   `Routing{group_drained}`(from_credential 装组 id)。
///
/// 退出条件:sink 关闭(serve 收尾)。
fn spawn_smart_switch_polling(
    controller: Arc<zhuye_llm::SmartSwitchController>,
    sink: mpsc::Sender<Event>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(SMART_SWITCH_POLL_SECS));
        let mut known_drained: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            interval.tick().await;
            let results = controller.poll_once().await;
            tracing::debug!(polled = results.len(), "smart-switch: poll round done");
            for group in update_drained_groups(&mut known_drained, controller.drained_groups()) {
                let ev = Event::new(
                    EVENT_ID_NONE,
                    EventMsg::Routing(RoutingEvent {
                        kind: RoutingEventKind::GroupDrained,
                        role: "main".into(),
                        from_credential: Some(group),
                        to_credential: None,
                        reason: "all_credentials_drained".into(),
                        cooldown_until_ms: None,
                    }),
                );
                if sink.send(ev).await.is_err() {
                    return; // serve 收尾,sink 关闭。
                }
            }
        }
    });
}

/// 更新已上报耗尽的组集合,并返回本轮新进入耗尽状态的组列表。
///
/// 修复原因/依据(L156):此前 `known_drained` 只 insert 从不清理已恢复组,某组
/// 凭据恢复后若再次耗尽永远不会重发 `GroupDrained`。先保留仍在 `current_drained`
/// 中的组,再插入新条目,保证"恢复→再耗尽"能重新告警。
fn update_drained_groups(
    known_drained: &mut std::collections::HashSet<String>,
    current_drained: Vec<String>,
) -> Vec<String> {
    known_drained.retain(|g| current_drained.iter().any(|c| c == g));
    let mut newly_drained = Vec::new();
    for group in current_drained {
        if known_drained.insert(group.clone()) {
            newly_drained.push(group);
        }
    }
    newly_drained
}

/// 入口:构造 tokio runtime 并阻塞跑 [`serve_main`]。
pub fn run_serve(args: ServeArgs) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve_main(args))
}

/// 装配 session(或 resume)后进入 stdin 循环;所有事件写进程 stdout。
async fn serve_main(args: ServeArgs) -> anyhow::Result<()> {
    let hargs = HeadlessArgs::from(&args);
    let common = bootstrap_common(&hargs).await?;
    let resume_id =
        resolve_resume_thread_id(args.resume.as_deref(), args.continue_last, args.resume_by)?;
    let session = match resume_id.as_deref() {
        Some(id) => bootstrap_resumed(common, &hargs, id).await?,
        None => bootstrap_normal(common, &hargs).await?,
    };

    let (sink, sink_rx) = mpsc::channel::<Event>(256);
    let writer = tokio::spawn(async move {
        let mut rx = sink_rx;
        while let Some(ev) = rx.recv().await {
            let mut w = crate::jsonl::JsonlWriter::new(std::io::stdout().lock());
            if w.write_event(&ev).is_err() {
                tracing::warn!(id = %ev.id, "serve: stdout 写事件失败;writer 退出");
                break;
            }
        }
        tracing::debug!("serve: writer task exited");
    });

    // v1.12 智能切换:门控装配的编排器 → 主动轮询任务(GroupDrained
    // 事件与 turn 事件同走 stdout drainer;`smart_switch` 为 None =
    // 插件关闭 / 无 quota 声明,零开销)。
    if let Some(controller) = session.smart_switch.clone() {
        spawn_smart_switch_polling(controller, sink.clone());
    }

    let stdin = tokio::io::stdin();
    serve_session(
        session.thread,
        session.tools,
        session.plugin_runtime,
        stdin,
        sink,
    )
    .await?;

    // 有界等待 writer 排空:在跑 turn 的 reader task 可能还持有 sink
    // clone,超时后直接放弃(迟到事件丢弃,进程即将退出)。
    let _ = tokio::time::timeout(WRITER_DRAIN_TIMEOUT, writer).await;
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
    {
        let ev = proactive_session_configured(&thread);
        sink.send(ev).await?;
    }
    // v1.x:Activity 审计 tee(WP12)—— serve 的三条 per-turn 排水环共用。
    let activity = zhuye_config::load_default()
        .telemetry
        .as_ref()
        .is_none_or(|config| config.activity_enabled())
        .then(zhuye_telemetry::ActivityLogger::with_default_home);
    // 远程工具桥:请求事件经独立通道产出,由专职 task 转发到 sink。
    let (bridge, mut bridge_rx) = RemoteBridge::new(64);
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
        let sink3 = sink.clone();
        fwd_handles.push(tokio::spawn(async move {
            while let Some(ev) = session_rx.recv().await {
                // ShutdownComplete 由 Shutdown 分支同步排空该 submission
                // 的 handle 转发(保证送达后才退出循环);SessionConfigured
                // 由启动时的主动发射覆盖。此处跳过两者,避免重复。
                if matches!(
                    ev.msg,
                    EventMsg::ShutdownComplete | EventMsg::SessionConfigured(_)
                ) {
                    continue;
                }
                // 侧通道请求的同步应答已由提交专属通道转发;
                // 全局终态(id 为空)仍须从会话通道发送。
                if ev.id != EVENT_ID_NONE
                    && matches!(
                        ev.msg,
                        EventMsg::SideChannelStarted(_)
                            | EventMsg::SideChannelFinished(_)
                            | EventMsg::SideChannelStatus(_)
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
    let mut lines = BufReader::new(reader).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => {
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
            Op::ToolExecutionResponse { call_id, output } => {
                bridge.complete(call_id, output.clone());
            }
            _ if matches!(sub.op, Op::Shutdown) => {
                // 转发给 core:触发 cancel + emit ShutdownComplete(turn
                // 通道与 session 扇出都会带上),随后退出循环。
                let sub_id = sub.id.clone();
                let mut handle = thread.submit(sub).await;
                while let Some(ev) = handle.next().await {
                    // 审计事件在 send 移走 ev 前先算好;record 在转发之后
                    // 执行,不阻塞事件到客户端的通路。
                    let act = zhuye_telemetry::map_event(&ev);
                    if sink.send(ev).await.is_err() {
                        break;
                    }
                    if let (Some(logger), Some(a)) = (&activity, act) {
                        let _ = logger.record(a);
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
                        let activity5 = activity.clone();
                        tokio::spawn(async move {
                            while let Some(ev) = handle.next().await {
                                // SessionConfigured 同时走 session 扇出通道,此处
                                // 跳过避免重复;审计先算后记,不阻塞客户端通路。
                                if matches!(ev.msg, EventMsg::SessionConfigured(_)) {
                                    continue;
                                }
                                let act = zhuye_telemetry::map_event(&ev);
                                if sink5.send(ev).await.is_err() {
                                    break;
                                }
                                if let (Some(logger), Some(a)) = (&activity5, act) {
                                    let _ = logger.record(a);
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
                let activity4 = activity.clone();
                tokio::spawn(async move {
                    while let Some(ev) = handle.next().await {
                        // SessionConfigured 同时走 session 扇出通道(见
                        // submission_loop),由 session 转发 task 统一写出;
                        // 此处跳过避免重复。审计先算后记,不阻塞客户端通路。
                        if matches!(ev.msg, EventMsg::SessionConfigured(_)) {
                            continue;
                        }
                        let act = zhuye_telemetry::map_event(&ev);
                        if sink4.send(ev).await.is_err() {
                            break;
                        }
                        if let (Some(logger), Some(a)) = (&activity4, act) {
                            let _ = logger.record(a);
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
    let provider = model
        .split_once('/')
        .map_or_else(|| "unknown".to_string(), |(p, _)| p.to_string());
    let mut sc = zhuye_protocol::SessionConfiguredEvent::new(model.clone(), provider);
    // v1.x:外部预分配了 session_id 时覆盖随机 id,与 recorder 文件名 /
    // SessionMeta 保持一致(见 submission_loop 同款修复)。
    sc.session_id = cfg.session_id.unwrap_or(sc.session_id);
    // RwLock guard 不是 Send:先把值拷出来再构造事件(与 core 同款注释)。
    // v1.10 功能3:归一化查覆盖表(与 submission_loop 同口径),覆盖表已
    // 合并 `[model].context_window`。
    let override_hit = cfg.context_window_override_for(&model);
    sc.context_window_size = override_hit.or_else(|| zhuye_llm::context_window_for(&model));
    *cfg.context_window_size.write() = sc.context_window_size;
    Event::new(EVENT_ID_NONE, EventMsg::SessionConfigured(sc))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// 回归测试(L156):组耗尽上报一次后持续耗尽不重复报,恢复后再耗尽须重新告警。
    #[test]
    fn drained_group_recovery_allows_realert() {
        let mut known = std::collections::HashSet::new();
        assert_eq!(
            update_drained_groups(&mut known, vec!["g1".into()]),
            vec!["g1"]
        );
        assert!(update_drained_groups(&mut known, vec!["g1".into()]).is_empty());
        assert!(update_drained_groups(&mut known, Vec::new()).is_empty());
        assert_eq!(
            update_drained_groups(&mut known, vec!["g1".into()]),
            vec!["g1"]
        );
    }
}
