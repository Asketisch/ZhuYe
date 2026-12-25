//! `ToolExecutionQueue` —— 一批工具调用与 hook 集成的执行队列。
//!
//! 协议说明见 `docs/specs/tools-and-hooks.md §3`。非安全工具是顺序屏障;
//! 屏障之间连续的并发安全工具通过 `futures::future::join_all` 并行执行。
//!
//! 队列需要 `HookEngine`(M2+);可通过 `HookEngine::new()` 构造默认的空操作引擎。
//!
//! M6 新增可选的 `ApprovalGate`:传入 `execute_all_with_gate` 后,`required_permission()`
//! 为 `Prompt` 且用户未 `ApproveForSession` 的工具会走 gate —— 发送
//! `EventMsg::ApprovalRequest` 并等待 oneshot,等待用户 `Op::ToolApproval` 回执。

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tracing::warn;
use zhuye_hooks::{HookEngine, HookEvent};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};

#[cfg(test)]
#[path = "queue_journal_tests.rs"]
mod journal_tests;

use crate::approval::{
    ApprovalGate, AuthorizationOutcome, ToolAuthorizer, dispatch_post_tool_hooks,
};
use crate::registry::ToolRegistry;
use crate::sanitize::provenance::{Provenance, ProvenanceMode, TaintTracker};
use crate::sanitize::{Sanitizer, sanitize_output, sanitize_output_pii, sanitize_text};
use crate::tool::{PermissionTarget, ToolContext};
use zhuye_sanitize::prompt_guard::PromptGuard;

/// 单次工具调用的请求。由 graph 的 `model_call` 节点生成,由
/// `ToolExecutionQueue::execute_all` 消费。
#[derive(Debug, Clone)]
pub struct ToolCallRequest {
    /// 来自 LLM 的稳定 id(`ChatEvent::ToolUseStart.id`),用于把结果与
    /// 模型请求相关联。
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// 单次工具执行的结果,已完成 hook 派发并按模型需要的格式序列化。
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub call_id: String,
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    pub elapsed_ms: u64,
    pub metadata: Value,
    /// `PreToolUse` / `PostToolUse` / `PostToolUseFailure` 钩子通过 `InjectMessage`
    /// 产出的系统提醒正文（由 `tool_exec` 统一追加为尾部 user `<system-reminder>`）。
    pub injected_reminders: Vec<String>,
}

impl ToolResult {
    /// 包装为 `ContentBlock::ToolResult`,写入 graph 的 `latest_content` 历史。
    pub fn into_content_block(self) -> ContentBlock {
        ContentBlock::ToolResult {
            call_id: self.call_id,
            output: ToolOutput {
                content: self.content,
                is_error: self.is_error,
                metadata: self.metadata,
                elapsed_ms: self.elapsed_ms,
            },
        }
    }
}

/// 将 [`ToolError`] 统一编码为带结构化 `error` 元数据的 [`ToolOutput`]。
pub(crate) fn tool_error_output(e: &ToolError, elapsed_ms: u64) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::text(e.to_string())],
        is_error: true,
        metadata: serde_json::json!({
            // 结构化错误(类别 + 消息):消费方可按 `type` 区分
            // io / 路径越界 / 权限拒绝 / 审批拒绝等类别。直接
            // serde 序列化 ToolError 对纯字符串 newtype 变体
            // (Io / Execution)不可行(内部 tagged 限制),类别
            // 取 `ToolError::kind()`。`kind`(Debug 串)保留向后兼容。
            "error": { "type": e.kind(), "message": e.to_string() },
            "kind": format!("{e:?}"),
        }),
        elapsed_ms,
    }
}

/// 从常用工具参数中提取权限规则的资源维度。
pub(crate) fn permission_resource(args: &Value) -> Option<&str> {
    ["path", "file_path", "url"]
        .iter()
        .find_map(|key| args.get(key).and_then(Value::as_str))
}

fn provenance_identity(
    name: &str,
    args: &Value,
    workspace: &std::path::Path,
    source: crate::registry::ToolSource,
) -> (Provenance, String) {
    let provenance = if matches!(source, crate::registry::ToolSource::Builtin)
        && matches!(name, "read" | "glob" | "grep")
    {
        Provenance::Workspace
    } else if matches!(source, crate::registry::ToolSource::Runtime) && name.starts_with("call_") {
        Provenance::Subagent
    } else if name == "web_fetch"
        || matches!(
            source,
            crate::registry::ToolSource::Mcp
                | crate::registry::ToolSource::Plugin(_)
                | crate::registry::ToolSource::Remote
        )
    {
        Provenance::External
    } else {
        Provenance::ToolOutput
    };
    let resource = match provenance {
        Provenance::Workspace => Some({
            let path = workspace.join(args.get("path").and_then(Value::as_str).unwrap_or("."));
            path.canonicalize()
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        }),
        Provenance::External => args
            .get("url")
            .and_then(Value::as_str)
            .and_then(|url| url::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned)),
        _ => None,
    }
    .unwrap_or_else(|| name.to_owned());
    let fingerprint = zhuye_sanitize::prompt_guard::fingerprint(resource.as_bytes());
    (provenance, format!("{}:{fingerprint}", provenance.label()))
}

fn set_provenance_metadata(output: &mut ToolOutput, source: Provenance, key: &str, tainted: bool) {
    if !output.metadata.is_object() {
        output.metadata = serde_json::json!({});
    }
    if let Some(metadata) = output.metadata.as_object_mut() {
        metadata.insert(
            "provenance".into(),
            serde_json::json!({
                "source": source.label(), "source_key": key, "tainted": tainted,
            }),
        );
    }
}

/// 对路径同时检查原始写法、工作区绝对路径和可解析的符号链接目标。
pub(crate) fn permission_resources(
    target: Option<PermissionTarget<'_>>,
    workspace: &std::path::Path,
) -> Vec<String> {
    let Some(target) = target else {
        return Vec::new();
    };
    let raw = match target {
        PermissionTarget::Literal(literal) => return vec![literal.to_string()],
        PermissionTarget::Path(path) => path,
    };
    let mut resources = vec![raw.to_string()];
    let input = std::path::Path::new(raw);
    let absolute = if input.is_absolute() {
        input.to_path_buf()
    } else {
        workspace.join(input)
    };
    let mut logical = std::path::PathBuf::new();
    let mut physical = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                logical.pop();
                physical.pop();
            }
            other => {
                logical.push(other.as_os_str());
                physical.push(other.as_os_str());
                if let Ok(canonical) = physical.canonicalize() {
                    physical = canonical;
                }
            }
        }
    }
    // workspace 自身可能是符号链接(如 macOS 的 /var → /private/var)。
    // 对指向 workspace 内的目标也保留调用方使用的工作区前缀。
    let workspace_alias = workspace.canonicalize().ok().and_then(|root| {
        physical
            .strip_prefix(root)
            .ok()
            .map(|relative| workspace.join(relative))
    });
    for path in [Some(logical), Some(physical), workspace_alias]
        .into_iter()
        .flatten()
    {
        let path = path.to_string_lossy().into_owned();
        if !resources.contains(&path) {
            resources.push(path);
        }
    }
    resources
}

/// `ToolContext` 未设置时的单工具默认执行超时。
const DEFAULT_TIMEOUT: Duration = crate::tool::DEFAULT_TOOL_TIMEOUT;

/// 解析单次工具执行的最终超时：未自定义 `ctx.timeout` 时允许工具按实际参数延伸上限；
/// 测试或流水线显式设置更紧的 `ctx.timeout` 时严格优先。
fn resolve_effective_timeout(ctx_timeout: Duration, tool_timeout: Option<Duration>) -> Duration {
    match (ctx_timeout, tool_timeout) {
        (d, Some(tool_d)) if !tool_d.is_zero() && (d.is_zero() || d == DEFAULT_TIMEOUT) => tool_d,
        (d, Some(tool_d)) if !tool_d.is_zero() && d > DEFAULT_TIMEOUT => d.max(tool_d),
        (d, _) if !d.is_zero() => d,
        _ => DEFAULT_TIMEOUT,
    }
}

#[derive(Debug, Clone, Copy)]
struct ConcurrencyState {
    limit: usize,
    pending_shrink: usize,
}

struct TrackedPermit<'a> {
    permit: Option<tokio::sync::SemaphorePermit<'a>>,
    state: &'a std::sync::Mutex<ConcurrencyState>,
}

impl Drop for TrackedPermit<'_> {
    fn drop(&mut self) {
        let Some(permit) = self.permit.take() else {
            return;
        };
        // 修复原因/依据:在途并发占满信号量时 `forget_permits` 拿不到空闲许可,
        // 若直接 Drop 归还信号量会导致实际并发继续超出新上限;归还前先核销
        // 欠账并 `forget()` 许可,确保缩容立即压住后续并发窗口。
        let mut cur = self.state.lock().unwrap();
        if cur.pending_shrink > 0 {
            cur.pending_shrink -= 1;
            permit.forget();
        }
    }
}

/// safe 工具的最大并发数默认值。
const DEFAULT_MAX_CONCURRENCY: usize = 5;

/// 切分并派发一批工具调用,遵守 unsafe 串行 / safe 并发的规则。
pub struct ToolExecutionQueue {
    registry: Arc<ToolRegistry>,
    hook_engine: Arc<HookEngine>,
    /// 单次调用的基础 `ToolContext`。每次 `execute_single` 会 clone 它,
    /// 并应用单次调用的覆盖字段(`call_id`、`timeout`)。
    base_ctx: ToolContext,
    semaphore: Arc<Semaphore>,
    /// v1.5 R1:当前并发上限及缩容欠账(随 `set_max_concurrency` 热调)。
    max_concurrency: std::sync::Mutex<ConcurrencyState>,
    /// v1.0.0-rc2:工具输出密钥脱敏器,在 `execute_single` 的 `Ok(Ok(_))`
    /// 分支、`tool.execute(...)` 返回之后、`PostToolUse` 派发之前应用。
    /// `Arc` 包装使克隆廉价 —— bootstrap 阶段在 `exec` 一次性构造,
    /// 后续 clone 共享同一组编译好的正则。`Sanitizer::disabled()` 等价
    /// 「no-op pass」,无须在 queue 内部做 enabled 判断。
    sanitizer: Arc<Sanitizer>,
    /// v1.x:输入侧提示注入检测(prompt injection guard)。`Some` 时对
    /// 成功工具输出的文本做扫描:`Block` 裁决把输出替换为 guard 错误
    /// (注入内容不进模型上下文),`Review` 只在 metadata 标注不改正文。
    /// `None`(默认)= 不扫描。由 bootstrap 按 `[prompt_guard]` 配置
    /// (F01 起默认开启)/ `ZHUYE_PROMPT_GUARD` 注入。
    prompt_guard: Option<Arc<PromptGuard>>,
    /// F01:guard 裁决统计(输出侧)。与 `ToolRegistry`(定义侧)
    /// 共享同一实例,由 bootstrap 一并注入;`None` = guard 未启用。
    guard_stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    provenance_tracker: Arc<TaintTracker>,
    provenance_mode: ProvenanceMode,
    /// 会话级 `permission_mode` 的共享句柄(同 `ApprovalGate` 持有的那份)。
    ///
    /// **为什么需要这个**:`base_ctx.permission_mode` 是值类型快照,在
    /// `AgentThread::new` 时由 `shared_tool_context()` 构造,默认 `Auto`,
    /// 之后**永不刷新**。PreToolUse hook(如 `PlanModeGate`)从 `ToolContext`
    /// 读 `permission_mode`,因此切到 Plan 模式后 hook 仍看到 Auto,只读
    /// gate 形同虚设。这里持有共享句柄,`execute_single` 每次 clone ctx 后
    /// 用句柄当前值覆盖 `ctx.permission_mode`,让 hook 拿到实时模式。
    /// `None`(未注入)时维持旧行为,向后兼容。
    session_permission_mode: Option<Arc<parking_lot::RwLock<PermissionMode>>>,
    permission_resolver: Option<Arc<dyn zhuye_permissions::PermissionResolver>>,
    /// v1.x:工具结果预算(超长输出落盘 + 信封替换)。`None`(默认,
    /// 未接线)= 历史 no-op 行为;exec/bootstrap 按 `[tool_results]` 配置
    /// 构造注入。应用点:成功输出的 sanitizer 之后、PostToolUse hook
    /// 之前(hook 与模型看到同一份预算后输出)。
    result_budget: Option<Arc<crate::guards::result_budget::ResultBudget>>,
    /// Plugin v2 双向流量变换句柄：派发工具执行前在内存中还原占位符参数。
    traffic_transforms:
        Arc<parking_lot::RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>>,
    /// 按会话线程隔离的溢出结果定位注册表。
    spill_registry: Arc<crate::guards::result_budget::SpillRegistry>,
}

impl ToolExecutionQueue {
    /// 获取队列持有的会话溢出结果定位注册表。
    pub fn spill_registry(&self) -> Arc<crate::guards::result_budget::SpillRegistry> {
        Arc::clone(&self.spill_registry)
    }

    /// 注入自定义溢出结果定位注册表。
    pub fn with_spill_registry(
        mut self,
        registry: Arc<crate::guards::result_budget::SpillRegistry>,
    ) -> Self {
        self.spill_registry = registry;
        self
    }

    /// v1.x:注入工具结果预算(超长输出落盘 + 信封替换)。`None`/未调用
    /// = 历史 no-op 行为(向后兼容;core 测试与旧嵌入方零变化)。
    pub fn with_result_budget(
        mut self,
        budget: Arc<crate::guards::result_budget::ResultBudget>,
    ) -> Self {
        self.result_budget = Some(budget);
        self
    }

    /// 用自定义 `base_ctx`、并发上限与
    /// sanitizer. 默认 sanitizer = `Sanitizer::with_defaults()`(10 个
    /// 默认 pattern 启用)。
    pub fn new(
        registry: Arc<ToolRegistry>,
        hook_engine: Arc<HookEngine>,
        base_ctx: ToolContext,
        max_concurrency: usize,
    ) -> Self {
        let max = if max_concurrency == 0 {
            DEFAULT_MAX_CONCURRENCY
        } else {
            max_concurrency
        };
        Self {
            result_budget: None,
            registry,
            hook_engine,
            base_ctx,
            semaphore: Arc::new(Semaphore::new(max)),
            max_concurrency: std::sync::Mutex::new(ConcurrencyState {
                limit: max,
                pending_shrink: 0,
            }),
            sanitizer: Arc::new(Sanitizer::with_defaults()),
            prompt_guard: None,
            guard_stats: None,
            provenance_tracker: Arc::new(TaintTracker::new()),
            provenance_mode: ProvenanceMode::Observe,
            session_permission_mode: None,
            permission_resolver: None,
            traffic_transforms: Arc::new(parking_lot::RwLock::new(Vec::new())),
            spill_registry: Arc::new(crate::guards::result_budget::SpillRegistry::new()),
        }
    }

    /// 便捷构造:使用合理默认值(5 路并发、无 session/turn 元数据、
    /// 启用默认 sanitizer)。
    pub fn with_defaults(
        registry: Arc<ToolRegistry>,
        hook_engine: Arc<HookEngine>,
        base_ctx: ToolContext,
    ) -> Self {
        Self::new(registry, hook_engine, base_ctx, DEFAULT_MAX_CONCURRENCY)
    }

    /// 用自定义 sanitizer 构造 queue (escape hatch,主要给 bootstrap /
    /// 集成测试用)。日常使用 `with_defaults` 即可。
    pub fn with_sanitizer(
        registry: Arc<ToolRegistry>,
        hook_engine: Arc<HookEngine>,
        base_ctx: ToolContext,
        sanitizer: Arc<Sanitizer>,
    ) -> Self {
        let mut q = Self::with_defaults(registry, hook_engine, base_ctx);
        q.sanitizer = sanitizer;
        q
    }

    /// v1.x:注入 prompt injection guard(`None` = 关闭)。与
    /// `set_session_permission_mode` 同款"构造后注入"模式,避免
    /// `AgentThread::new` 签名继续膨胀。
    ///
    /// F01:统计实例与 guard 一并注入(与 `ToolRegistry` 共享),
    /// `/status` 经 registry 侧快照读取两侧合并计数。
    pub fn set_prompt_guard(
        &mut self,
        guard: Option<Arc<PromptGuard>>,
        stats: Option<Arc<zhuye_sanitize::guard_stats::GuardStats>>,
    ) {
        self.prompt_guard = guard;
        self.guard_stats = stats;
    }

    /// 配置会话及子代理共享的来源追踪状态。
    pub fn set_provenance(&mut self, tracker: Arc<TaintTracker>, mode: ProvenanceMode) {
        self.provenance_tracker = tracker;
        self.provenance_mode = mode;
    }

    pub fn hook_engine(&self) -> &Arc<HookEngine> {
        &self.hook_engine
    }

    /// 在 queue 共享的引擎上注册一个 hook。M6 示例 API。
    pub fn register_hook<H: zhuye_hooks::Hook + 'static>(&self, hook: H) {
        self.hook_engine.register(hook);
    }

    /// v1.5 R1:热调并发上限(每 turn 可变)。扩容先抵消未结清的缩容欠账再
    /// `add_permits`;缩容先 `forget_permits`,余量记入 `pending_shrink` 待在途
    /// 许可归还时核销。
    pub fn set_max_concurrency(&self, n: usize) {
        let n = n.max(1);
        let mut cur = self.max_concurrency.lock().unwrap();
        if cur.limit == n {
            return;
        }
        if n > cur.limit {
            let delta = n - cur.limit;
            let absorbed = delta.min(cur.pending_shrink);
            cur.pending_shrink -= absorbed;
            if delta > absorbed {
                self.semaphore.add_permits(delta - absorbed);
            }
        } else {
            let delta = cur.limit - n;
            let forgotten = self.semaphore.forget_permits(delta);
            cur.pending_shrink += delta - forgotten;
        }
        cur.limit = n;
    }

    /// v1.5 R1:当前并发上限(测试 / 诊断)。
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency.lock().unwrap().limit
    }

    /// 注入会话级 `permission_mode` 共享句柄,让 `execute_single` 每次 clone
    /// ctx 后用句柄当前值覆盖 `ctx.permission_mode`。
    ///
    /// 见 `ToolExecutionQueue.session_permission_mode` 字段文档:此前
    /// `base_ctx.permission_mode` 是构造时的死值,`PlanModeGate` 等
    /// PreToolUse hook 拿不到运行时切换后的模式。注入后 hook 读到实时模式。
    /// 调用方(typically `AgentThread::new`)传入与 `cfg.permission_mode` /
    /// `ApprovalGate` 同源的句柄。
    pub fn set_session_permission_mode(&mut self, mode: Arc<parking_lot::RwLock<PermissionMode>>) {
        self.session_permission_mode = Some(mode);
    }

    /// 在工具执行前检查权限策略,包括没有交互审批门的调用。
    pub fn set_permission_resolver(
        &mut self,
        resolver: Option<Arc<dyn zhuye_permissions::PermissionResolver>>,
    ) {
        self.permission_resolver = resolver;
    }

    /// 注入会话级双向流量变换句柄（`LlmTrafficTransform`），用于在 `tool.execute` 前内存中还原参数占位符。
    pub fn set_traffic_transforms(
        &mut self,
        transforms: Arc<
            parking_lot::RwLock<Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>>>,
        >,
    ) {
        self.traffic_transforms = transforms;
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    /// 执行一批工具调用。返回结果的顺序与输入顺序一致 —— 即便是并发的
    /// safe 子集,因为 `join_all` 保留参数顺序。
    pub async fn execute_all(&self, calls: Vec<ToolCallRequest>) -> Vec<ToolResult> {
        self.execute_all_with_gate(calls, None).await
    }

    /// M6:用可选 `ApprovalGate` 执行一批调用。`Some` 时,`required_permission() == Prompt`
    /// 的工具走 gate;gate 也可能被 `PreToolUse` hook 的 `HookDecision::Ask`
    /// 触发。`None` 时不请求审批(向后兼容 `execute_all` 与无头 `exec` 驱动)。
    pub async fn execute_all_with_gate(
        &self,
        calls: Vec<ToolCallRequest>,
        gate: Option<Arc<ApprovalGate>>,
    ) -> Vec<ToolResult> {
        self.execute_all_with_progress(calls, gate, None).await
    }

    /// v1.4 A3:`execute_all_with_gate` 的流式增量变体。`progress_tx` 为
    /// `Some` 时,每个调用的 `ToolContext.progress` 被注入一个转发闭包,
    /// 工具(bash 等)执行期间逐段上报的输出经它转成
    /// `EventMsg::ToolCallOutputDelta` 事件发出 —— 客户端实时可见长命令
    /// 进展,无需等 `ToolCallEnd`。`None` 与旧路径完全一致(零开销)。
    ///
    /// 转发闭包是同步的(工具在 async 上下文里调用),用 `try_send`
    /// 非阻塞投递:通道满则丢弃该帧 —— 增量只是预览,最终完整输出以
    /// `ToolCallEnd` 为准,丢帧不损失语义(与会话级 fan_out 的丢帧策略
    /// 一致)。
    pub async fn execute_all_with_progress(
        &self,
        calls: Vec<ToolCallRequest>,
        gate: Option<Arc<ApprovalGate>>,
        forwarder: Option<Arc<crate::tool::ToolEventForwarder>>,
    ) -> Vec<ToolResult> {
        // v1.x(tool-defer):把 `deferred_call` 调用**在派发前**展开为
        // 真实工具调用 —— 展开发生在 ApprovalGate 与 PreToolUse 之前,
        // 审批 / hook / 权限 floor 全部按真实工具走(不是权限旁路)。
        // 只有入口已注册且目标来自 MCP 时才展开;其他请求交给入口拒绝,
        // 防止禁用插件后猜名调用或嵌套转发绕过目标工具的审批。
        let sources = if calls
            .iter()
            .any(|call| call.name == crate::builtins::meta::deferred_call::DEFERRED_CALL_TOOL_NAME)
        {
            self.registry.list_with_source()
        } else {
            Vec::new()
        };
        let defer_registered = sources.iter().any(|(name, source)| {
            name == crate::builtins::meta::deferred_call::DEFERRED_CALL_TOOL_NAME
                && matches!(source, crate::registry::ToolSource::Builtin)
        });
        let mut pending = calls
            .into_iter()
            .map(|mut c| {
                if !defer_registered
                    || c.name != crate::builtins::meta::deferred_call::DEFERRED_CALL_TOOL_NAME
                {
                    return c;
                }
                let real_name = c.args.get("name").and_then(Value::as_str);
                let Some(real_name) = real_name else {
                    return c;
                };
                if !self.registry.is_deferred_tool(real_name) {
                    return c;
                }
                tracing::debug!(from = %c.name, to = real_name, "deferred_call 展开为真实调用");
                c.name = real_name.to_string();
                c.args = c
                    .args
                    .get("args")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                c
            })
            .peekable();
        // 修复原因:先执行所有写入会让排在写入之前的读取看到未来状态。
        // 不安全调用作为屏障,只并发屏障之间连续的安全调用。
        let mut results = Vec::new();
        while let Some(call) = pending.next() {
            let safe = self
                .registry
                .get(&call.name)
                .is_some_and(|t| t.is_concurrency_safe());
            if !safe {
                results.push(
                    self.execute_single(call, gate.as_ref(), forwarder.clone())
                        .await,
                );
                continue;
            }
            let mut batch = vec![call];
            while pending.peek().is_some_and(|next| {
                self.registry
                    .get(&next.name)
                    .is_some_and(|t| t.is_concurrency_safe())
            }) {
                if let Some(next) = pending.next() {
                    batch.push(next);
                }
            }
            let futures = batch
                .into_iter()
                .map(|call| self.execute_single(call, gate.as_ref(), forwarder.clone()));
            results.extend(join_all(futures).await);
        }
        results
    }

    /// 单次工具调用的执行流程:PreToolUse →(可选 ApprovalGate)→ execute →
    /// PostToolUse / PostToolUseFailure。
    async fn execute_single(
        &self,
        call: ToolCallRequest,
        gate: Option<&Arc<ApprovalGate>>,
        forwarder: Option<Arc<crate::tool::ToolEventForwarder>>,
    ) -> ToolResult {
        // 限制并发数。
        let permit = if let Some(cancel) = forwarder.as_ref().and_then(|f| f.turn_cancel.as_ref()) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return ToolResult {
                        call_id: call.id,
                        content: vec![ContentBlock::text("tool call cancelled")],
                        is_error: true,
                        elapsed_ms: 0,
                        metadata: serde_json::json!({"error": "cancelled"}),
                        injected_reminders: Vec::new(),
                    };
                }
                permit = self.semaphore.acquire() => permit,
            }
        } else {
            self.semaphore.acquire().await
        };
        let _permit = match permit {
            Ok(p) => TrackedPermit {
                permit: Some(p),
                state: &self.max_concurrency,
            },
            Err(_) => {
                return ToolResult {
                    call_id: call.id,
                    content: vec![ContentBlock::text("queue closed")],
                    is_error: true,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({}),
                    injected_reminders: Vec::new(),
                };
            }
        };

        self.execute_single_inner(call, gate, forwarder, None).await
    }

    /// 供外层工具（如 `code-mode` / `workflow-dag`）在已持有外层并发许可的前提下派发子工具调用。
    ///
    /// 拒绝递归重入编排入口，复用完整的权限解析、审批门、OS 沙箱、审计与脱敏链路而不重占外层信号量。
    pub fn execute_nested_call<'a>(
        &'a self,
        call: ToolCallRequest,
        caller_ctx: &'a ToolContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send + 'a>> {
        Box::pin(async move {
            const ORCHESTRATOR_TOOLS: &[&str] = &[
                "code_execute",
                "code_run_stored",
                "workflow_run_dag",
                "workflow_resume_dag",
                "call_plan",
            ];
            if ORCHESTRATOR_TOOLS.contains(&call.name.as_str()) {
                return ToolResult {
                    call_id: call.id,
                    content: vec![ContentBlock::text(format!(
                        "拒绝嵌套递归调用编排工具 {}",
                        call.name
                    ))],
                    is_error: true,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({"error": "nested_orchestrator_blocked"}),
                    injected_reminders: Vec::new(),
                };
            }
            let forwarder = caller_ctx.event_forwarder.clone();
            self.execute_single_inner(
                call,
                caller_ctx.approval.as_ref(),
                forwarder,
                Some(caller_ctx),
            )
            .await
        })
    }

    fn execute_single_inner<'a>(
        &'a self,
        call: ToolCallRequest,
        gate: Option<&'a Arc<ApprovalGate>>,
        forwarder: Option<Arc<crate::tool::ToolEventForwarder>>,
        caller_ctx: Option<&'a ToolContext>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send + 'a>> {
        Box::pin(async move {
            // 修复原因:审批暂停期间注册可能重载,工具和来源必须取同一个快照。
            let (tool_source, tool) = match self.registry.get_with_source(&call.name) {
                Some(entry) => entry,
                None => {
                    return ToolResult {
                        call_id: call.id,
                        content: vec![ContentBlock::text(format!("tool not found: {}", call.name))],
                        is_error: true,
                        elapsed_ms: 0,
                        metadata: serde_json::json!({"error": "tool_not_found"}),
                        injected_reminders: Vec::new(),
                    };
                }
            };

            // 构造本次调用的上下文（嵌套执行优先继承父工具调用的安全与工作区上下文）。
            let mut ctx = self.base_ctx.clone();
            ctx.call_id = call.id.clone();
            if let Some(caller) = caller_ctx {
                ctx.workspace = Arc::clone(&caller.workspace);
                ctx.worktree = Arc::clone(&caller.worktree);
                ctx.cancel = caller.cancel.clone();
                ctx.session_id = caller.session_id;
                ctx.turn_id = caller.turn_id;
                ctx.os_sandbox = caller.os_sandbox;
                ctx.os_sandbox_writable = caller.os_sandbox_writable.clone();
                ctx.os_sandbox_network = caller.os_sandbox_network;
                ctx.os_sandbox_network_allowlist = caller.os_sandbox_network_allowlist.clone();
                ctx.os_sandbox_strict_network = caller.os_sandbox_strict_network;
                ctx.audit_log = caller.audit_log.clone();
                ctx.allow_git_write = caller.allow_git_write;
                ctx.approval_policy = caller.approval_policy;
                ctx.sandbox_policy = caller.sandbox_policy;
                ctx.subagent_scope = caller.subagent_scope;
                ctx.git_protection = caller.git_protection.clone();
                if caller.approval.is_some() {
                    ctx.approval = caller.approval.clone();
                }
            }
            if ctx.spill_registry.is_none() {
                ctx.spill_registry = Some(Arc::clone(&self.spill_registry));
            }
            // 注入事件转发器（子代理进度等自定义事件）与父历史尾部快照（按工具上限截取）。
            if let Some(fwd) = forwarder.as_ref() {
                static EMPTY_TAIL: std::sync::OnceLock<Arc<Vec<Value>>> =
                    std::sync::OnceLock::new();
                let limit = tool.parent_context_limit(&call.args);
                let history = match limit {
                    Some(0) => Arc::clone(EMPTY_TAIL.get_or_init(|| Arc::new(Vec::new()))),
                    Some(n) if n < fwd.parent_tail_json.len() => {
                        Arc::new(fwd.parent_tail_json[fwd.parent_tail_json.len() - n..].to_vec())
                    }
                    _ => Arc::clone(&fwd.parent_tail_json),
                };
                // 转发器也暴露历史字段,必须对两条访问路径使用相同限制。
                let mut per_tool = (**fwd).clone();
                per_tool.parent_tail_json = Arc::clone(&history);
                ctx.event_forwarder = Some(Arc::new(per_tool));
                // 修复原因/依据：嵌套调用（caller_ctx.is_some()）的权限与沙箱边界必须由父上下文决定，
                // 避免 forwarder 携带的全局默认字段覆盖或降级子调用收紧后的限制。
                if caller_ctx.is_none() {
                    ctx.os_sandbox = fwd.os_sandbox;
                    if fwd.allow_git_write.is_some() {
                        ctx.allow_git_write = fwd.allow_git_write;
                    }
                    ctx.approval_policy = fwd.approval_policy;
                    ctx.sandbox_policy = fwd.sandbox_policy;
                    if let Some(cancel) = &fwd.turn_cancel {
                        ctx.cancel = cancel.clone();
                    }
                    if let Some(turn_id) = fwd.turn_id {
                        ctx.turn_id = turn_id;
                    }
                    if let Some(session_id) = fwd.session_id {
                        ctx.session_id = session_id;
                    }
                }
                ctx.parent_tail_json = history;
            }
            // 注入进度转发闭包：工具逐段上报的输出会生成 `ToolCallOutputDelta` 事件（`try_send`
            // 满时丢弃增量预览，`End` 事件携带完整输出）；`Event.id` 固定为 `EVENT_ID_NONE`
            // 以按 `call_id` 关联到 Begin/End。
            if let Some(fwd) = forwarder.as_ref() {
                let tx = fwd.raw_sender();
                let call_id = call.id.clone();
                ctx.progress = Some(crate::tool::ProgressSink::new(move |is_stderr, delta| {
                    let ev = zhuye_protocol::Event::new(
                        zhuye_protocol::EVENT_ID_NONE,
                        zhuye_protocol::EventMsg::ToolCallOutputDelta(
                            zhuye_protocol::ToolCallOutputDeltaEvent {
                                call_id: call_id.clone(),
                                delta: delta.to_string(),
                                is_stderr,
                            },
                        ),
                    );
                    let _ = tx.try_send(ev);
                }));
            }
            // 用会话级共享句柄刷新 `ctx.permission_mode`。`base_ctx.permission_mode`
            // 是构造时的死值(默认 Auto),否则运行时 `/mode plan` 切换后 PreToolUse
            // hook(如 `PlanModeGate`)仍看到旧值,只读 gate 形同虚设。`None`(未
            // 注入)时维持旧行为,向后兼容(headless exec 不切模式)。
            if let Some(mode_handle) = &self.session_permission_mode {
                ctx.permission_mode = *mode_handle.read();
            }
            // 当 `base_ctx.approval` 为 `None` 时注入审批门句柄，便于工具内部按具体动作请求确认。
            if ctx.approval.is_none() {
                ctx.approval = gate.cloned();
            }
            // 执行前统一授权：PreToolUse 钩子 → 参数修复 → 规范化资源规则 →
            // 模式/动作权限 → 写工具路径边界预授权 → 单次审批门仲裁。
            let authorizer = ToolAuthorizer {
                hook_engine: &self.hook_engine,
                permission_resolver: self.permission_resolver.as_ref(),
            };
            let (mut ctx, mut effective_args, mut injected_reminders) =
                match authorizer.authorize(&call, tool.as_ref(), ctx, gate).await {
                    AuthorizationOutcome::Proceed {
                        ctx,
                        effective_args,
                        pre_injected_reminders,
                    } => (*ctx, effective_args, pre_injected_reminders),
                    AuthorizationOutcome::Blocked(result) => return *result,
                };
            // 在工具执行前仅于会话内存中还原流量占位符参数；原值不写入 rollout 明文。
            let transforms_snapshot: Vec<Arc<dyn zhuye_sanitize::traffic::LlmTrafficTransform>> =
                self.traffic_transforms.read().clone();
            if !transforms_snapshot.is_empty() {
                let sid = ctx.session_id.to_string();
                let args_before_unmask = effective_args.clone();
                for transform in &transforms_snapshot {
                    match transform.unmask_tool_args(&sid, &call.name, &effective_args) {
                        Ok(unmasked) => effective_args = unmasked,
                        Err(err) => {
                            return ToolResult {
                                call_id: call.id,
                                content: vec![ContentBlock::text(format!(
                                    "工具参数还原被拦截 ({}): {}",
                                    err.code, err.message
                                ))],
                                is_error: true,
                                elapsed_ms: 0,
                                metadata: serde_json::json!({
                                    "error": "traffic_transform_unmask_failed",
                                    "code": err.code,
                                }),
                                injected_reminders,
                            };
                        }
                    }
                }
                // 若参数被还原且发生改变，针对真实参数再次复核工具权限、风险等级与规则（防占位符夹带高危/越界语法）。
                if effective_args != args_before_unmask {
                    // 修复原因/依据：预授权对应的是脱敏占位参数；一旦还原改变参数，必须立即作废预授权。
                    ctx.preauthorized_write = None;
                    let recheck_perm =
                        tool.action_permission_in_mode(ctx.permission_mode, &effective_args);
                    if matches!(recheck_perm, PermissionMode::Deny) {
                        return ToolResult {
                            call_id: call.id,
                            content: vec![ContentBlock::text(format!(
                                "denied by tool permission after unmask for {}",
                                call.name
                            ))],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({"approval": "denied", "policy": "post_unmask_deny"}),
                            injected_reminders,
                        };
                    }
                    let recheck_risk = tool.risk_level(&effective_args);
                    if matches!(recheck_perm, PermissionMode::Prompt)
                        || recheck_risk == zhuye_protocol::RiskLevel::High
                    {
                        return ToolResult {
                            call_id: call.id,
                            content: vec![ContentBlock::text(format!(
                                "denied after unmask: real arguments require re-approval for {}",
                                call.name
                            ))],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({"approval": "denied", "policy": "post_unmask_requires_reapproval"}),
                            injected_reminders,
                        };
                    }
                    if let Some(resolver) = &self.permission_resolver {
                        let ws = ctx.workspace_path();
                        let expanded =
                            permission_resources(tool.permission_target(&effective_args), &ws);
                        let refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
                        let decision = resolver
                            .resolve_with_resources(
                                &call.name,
                                tool.permission_command(&effective_args),
                                &refs,
                            )
                            .await;
                        if matches!(
                            decision,
                            zhuye_permissions::RuleMatch::Deny | zhuye_permissions::RuleMatch::Ask
                        ) {
                            return ToolResult {
                                call_id: call.id,
                                content: vec![ContentBlock::text(format!(
                                    "denied by rule after unmask for {}",
                                    call.name
                                ))],
                                is_error: true,
                                elapsed_ms: 0,
                                metadata: serde_json::json!({"approval": "denied", "policy": "post_unmask_rule_deny"}),
                                injected_reminders,
                            };
                        }
                    }
                }
            }
            let effective_timeout =
                resolve_effective_timeout(ctx.timeout, tool.execution_timeout(&effective_args));

            // 循环失控守卫（执行前裁决）：软阈值追加提醒文本，硬阈值直接返回阻断错误；
            // 在 `ctx` 移交 `tool.execute` 前先保留句柄与原始参数副本。
            let loop_guard_arc = ctx.loop_guard.clone();
            let mut loop_advisory: Option<String> = None;
            if let Some(guard_arc) = &loop_guard_arc {
                let args_hash =
                    crate::guards::loop_guard::LoopGuard::canonical_args_hash(&effective_args);
                let decision = {
                    let mut g = guard_arc.lock().expect("loop guard poisoned");
                    let preview = {
                        // 先脱敏再截断,避免截断导致密钥无法被完整识别。
                        // 临时 String 先落变量:Cow<'_> 的生命周期绑定它。
                        let args_json = serde_json::to_string(&effective_args).unwrap_or_default();
                        let raw = sanitize_text(&args_json, &self.sanitizer);
                        let cfg_max = g.config.preview_chars;
                        // 复用模块内截断(按字符截断,不切多字节)。
                        if raw.chars().count() <= cfg_max {
                            raw.into_owned()
                        } else {
                            format!("{}…", raw.chars().take(cfg_max).collect::<String>())
                        }
                    };
                    g.observe_hashed(&call.name, &args_hash, Some(&preview))
                };
                match decision {
                    crate::guards::loop_guard::GuardDecision::Block { message } => {
                        return ToolResult {
                            call_id: call.id,
                            content: vec![ContentBlock::text(message)],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({"loop_guard": "blocked"}),
                            injected_reminders,
                        };
                    }
                    crate::guards::loop_guard::GuardDecision::Advise { message } => {
                        loop_advisory = Some(message);
                    }
                    crate::guards::loop_guard::GuardDecision::Proceed => {}
                }
            }

            // 修复原因:工具可能先产生副作用再因进程退出丢失回执。严格模式
            // 必须在执行前成功记录,否则恢复时无法区分未执行和结果未知。
            let recorder = forwarder.as_ref().and_then(|f| f.recorder.clone());
            let strict =
                forwarder.as_ref().is_some_and(|f| f.strict_tool_journal) && !tool.is_read_only();
            let supported = recorder
                .as_ref()
                .is_some_and(|r| r.supports_strict_tool_journal());
            let mut started = false;
            let start_error = if strict && !supported {
                Some("严格工具记录需要支持的持久化后端".to_string())
            } else if let Some(rec) = &recorder {
                let entry = zhuye_protocol::RolloutRecord::ToolExecution {
                    session_id: ctx.session_id,
                    turn_id: ctx.turn_id,
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    phase: zhuye_protocol::ToolExecutionPhase::Started,
                    is_error: None,
                    at: chrono::Utc::now(),
                };
                let recorded = tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => {
                        return ToolResult {
                            call_id: call.id,
                            content: vec![ContentBlock::text("工具调用已取消")],
                            is_error: true,
                            elapsed_ms: 0,
                            metadata: serde_json::json!({"error": "cancelled"}),
                            injected_reminders,
                        };
                    }
                    result = rec.record(entry) => result,
                };
                match recorded {
                    Ok(()) => {
                        started = true;
                        None
                    }
                    Err(error) => Some(error.to_string()),
                }
            } else {
                None
            };
            if let Some(error) = start_error {
                warn!(tool = %call.name, %error, "工具开始记录失败");
                if strict {
                    return ToolResult {
                        call_id: call.id,
                        content: vec![ContentBlock::text(format!(
                            "工具未执行:记录写入失败({error})"
                        ))],
                        is_error: true,
                        elapsed_ms: 0,
                        metadata: serde_json::json!({"error": "tool_journal_unavailable"}),
                        injected_reminders,
                    };
                }
            }
            if ctx.cancel.is_cancelled() {
                // 已写开始项但尚未执行时取消,保守保留未结清记录。
                return ToolResult {
                    call_id: call.id,
                    content: vec![ContentBlock::text("工具调用已取消")],
                    is_error: true,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({"error": "cancelled"}),
                    injected_reminders,
                };
            }
            let is_external_tool = tool_source.is_external();
            let journal_identity = (ctx.session_id, ctx.turn_id);
            let provenance = if self.provenance_mode.tracks() {
                let workspace = ctx.workspace.read().clone();
                Some(provenance_identity(
                    &call.name,
                    &effective_args,
                    &workspace,
                    tool_source,
                ))
            } else {
                None
            };

            // 带超时执行工具调用，并预先保留参数与钩子上下文供执行后派发。
            let lg_args = effective_args.clone();
            let post_hook_ctx = zhuye_hooks::HookContext {
                session_id: ctx.session_id,
                turn_id: ctx.turn_id,
                workspace: ctx.workspace.read().clone(),
                permission_mode: ctx.permission_mode,
                approval_policy: ctx.approval_policy,
            };
            let edited_by_user = ctx
                .metadata
                .get("edited_by_user")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let session_id_for_locator = ctx.session_id.to_string();
            let start = Instant::now();
            let exec = tool.execute(ctx, effective_args);
            let outcome = timeout(effective_timeout, exec).await;
            let elapsed_ms = start.elapsed().as_millis() as u64;

            if started && let Some(rec) = &recorder {
                let (phase, is_error) = match &outcome {
                    Ok(Ok(output)) => (
                        zhuye_protocol::ToolExecutionPhase::Completed,
                        Some(output.is_error),
                    ),
                    Ok(Err(_)) => (zhuye_protocol::ToolExecutionPhase::Completed, Some(true)),
                    Err(_) => (zhuye_protocol::ToolExecutionPhase::Unknown, None),
                };
                let entry = zhuye_protocol::RolloutRecord::ToolExecution {
                    session_id: journal_identity.0,
                    turn_id: journal_identity.1,
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    phase,
                    is_error,
                    at: chrono::Utc::now(),
                };
                if let Err(error) = rec.record(entry).await {
                    warn!(tool = %call.name, %error, "工具终态记录失败,恢复时结果未知");
                    if let Some(fwd) = &forwarder {
                        let event = zhuye_protocol::Event::new(
                            fwd.sub_id.clone(),
                            zhuye_protocol::EventMsg::Error(zhuye_protocol::ErrorEvent {
                                code: "tool_journal_completion_failed".into(),
                                message: "工具已执行,但终态记录失败;恢复后结果未知".into(),
                                details: Some(
                                    serde_json::json!({"call_id": call.id, "tool": call.name}),
                                ),
                            }),
                        );
                        let _ = tokio::time::timeout(
                            Duration::from_secs(1),
                            fwd.raw_sender().send(event),
                        )
                        .await;
                    }
                }
            }

            // 执行后登记输出指纹（包括失败与超时结果，用于识别无进展重复循环）。
            macro_rules! lg_record {
                ($text:expr) => {
                    if let Some(guard_arc) = &loop_guard_arc {
                        let args_hash =
                            crate::guards::loop_guard::LoopGuard::canonical_args_hash(&lg_args);
                        let rh = crate::guards::loop_guard::LoopGuard::result_hash(&$text);
                        guard_arc
                            .lock()
                            .expect("loop guard poisoned")
                            .record_result_hashed(&call.name, &args_hash, &rh);
                    }
                };
            }

            match outcome {
                Ok(Ok(mut output)) => {
                    let is_err = output.is_error;
                    if edited_by_user {
                        match output.metadata.as_object_mut() {
                            Some(obj) => {
                                obj.insert("edited_by_user".into(), serde_json::json!(true));
                            }
                            None => {
                                output.metadata = serde_json::json!({ "edited_by_user": true });
                            }
                        }
                    }
                    // 先于 `PostToolUse` 钩子与审计链路执行密钥脱敏，防止敏感内容进入 rollout 或
                    // tracing/telemetry；即使用户工具返回 `is_error = true`，真实输出载荷仍需脱敏。
                    sanitize_output(&mut output, &self.sanitizer);
                    // 对齐密钥脱敏之后执行 PII 脱敏，避免赋值类规则覆盖邮箱等模式。
                    // `Observe` 档仅统计并写入 metadata，`Enforce` 档改写正文，`Off` 直接跳过。
                    let pii_report = sanitize_output_pii(&mut output, &self.sanitizer);
                    if !pii_report.is_clean() {
                        let pii_meta = serde_json::json!({
                            "total": pii_report.total,
                            "hits": pii_report.hits.iter()
                                .map(|(code, n)| serde_json::json!({"code": code, "count": n}))
                                .collect::<Vec<_>>(),
                            "mode": format!("{:?}", self.sanitizer.pii_mode()).to_lowercase(),
                        });
                        match output.metadata.as_object_mut() {
                            Some(obj) => {
                                obj.insert("pii".into(), pii_meta);
                            }
                            None => {
                                output.metadata = serde_json::json!({ "pii": pii_meta });
                            }
                        }
                    }
                    if let Some((source, key)) = provenance.as_ref() {
                        self.provenance_tracker.observe(key);
                        set_provenance_metadata(
                            &mut output,
                            *source,
                            key,
                            self.provenance_tracker.is_tainted(key),
                        );
                    } else if let Some(metadata) = output.metadata.as_object_mut() {
                        // 修复原因:关闭追踪时也必须清除工具自报的保留字段,
                        // 否则模型侧会把第三方元数据误认成引擎签发的来源。
                        metadata.remove("provenance");
                    }
                    // 在脱敏后、`PostToolUse` 之前执行输入侧提示注入检测：
                    // `Block` 替换为拦截错误，`Review` 保留正文并在 metadata 记录风险摘要，`Allow` 放行。
                    if let Some(guard) = self.prompt_guard.as_ref() {
                        let scan_text = collect_output_guard_text(&output);
                        let report = guard.scan(&scan_text);
                        let was_tainted = if report.verdict
                            != zhuye_sanitize::prompt_guard::Verdict::Allow
                            && let Some((source, key)) = provenance.as_ref()
                        {
                            // 修复原因:并发结果若先分别查询再标记,两个可疑结果
                            // 都可能误认自己是首次发现,从而漏掉加强模式的升级。
                            let already_tainted = !self.provenance_tracker.mark(key);
                            set_provenance_metadata(&mut output, *source, key, true);
                            already_tainted
                        } else {
                            provenance
                                .as_ref()
                                .is_some_and(|(_, key)| self.provenance_tracker.is_tainted(key))
                        };
                        let verdict = if self.provenance_mode.escalates()
                            && was_tainted
                            && report.verdict == zhuye_sanitize::prompt_guard::Verdict::Review
                        {
                            zhuye_sanitize::prompt_guard::Verdict::Block
                        } else {
                            report.verdict
                        };
                        match verdict {
                            zhuye_sanitize::prompt_guard::Verdict::Allow => {}
                            zhuye_sanitize::prompt_guard::Verdict::Review => {
                                tracing::warn!(
                                    tool = %call.name,
                                    codes = ?report.findings.iter().map(|f| &f.code).collect::<Vec<_>>(),
                                    fingerprint = %report.fingerprint_sha256,
                                    "prompt_guard: tool output flagged for review"
                                );
                                if let Some(stats) = self.guard_stats.as_ref() {
                                    stats.record_output_reviewed();
                                }
                                let excerpts: Vec<String> =
                                    report.findings.iter().map(|f| f.excerpt.clone()).collect();
                                let guard_meta = serde_json::json!({
                                    "verdict": "review",
                                    "codes": report.findings.iter().map(|f| f.code.clone()).collect::<Vec<_>>(),
                                    "fingerprint_sha256": report.fingerprint_sha256,
                                    "excerpts": excerpts,
                                });
                                match output.metadata.as_object_mut() {
                                    Some(obj) => {
                                        obj.insert("prompt_guard".into(), guard_meta);
                                    }
                                    None => {
                                        output.metadata =
                                            serde_json::json!({ "prompt_guard": guard_meta });
                                    }
                                }
                            }
                            zhuye_sanitize::prompt_guard::Verdict::Block => {
                                let codes: Vec<String> = report
                                    .findings
                                    .iter()
                                    .map(|f| f.code.clone())
                                    .collect::<Vec<_>>();
                                if let Some(stats) = self.guard_stats.as_ref() {
                                    stats.record_output_blocked();
                                }
                                tracing::warn!(
                                    tool = %call.name,
                                    codes = ?codes,
                                    fingerprint = %report.fingerprint_sha256,
                                    "prompt_guard: tool output blocked"
                                );
                                let mut blocked = ToolOutput {
                                    content: vec![ContentBlock::text(format!(
                                        "[prompt injection guard] 工具输出被拦截(规则: {})。原内容未进入模型上下文。",
                                        codes.join(", ")
                                    ))],
                                    is_error: true,
                                    metadata: serde_json::json!({
                                        "prompt_guard": {
                                            "verdict": "block",
                                            "codes": codes,
                                            "fingerprint_sha256": report.fingerprint_sha256,
                                            "input_bytes": report.input_bytes,
                                        }
                                    }),
                                    elapsed_ms: output.elapsed_ms,
                                };
                                if let Some((source, key)) = provenance.as_ref() {
                                    set_provenance_metadata(
                                        &mut blocked,
                                        *source,
                                        key,
                                        self.provenance_tracker.is_tainted(key),
                                    );
                                }
                                let blocked_clone = blocked.clone();
                                let post = dispatch_post_tool_hooks(
                                    &self.hook_engine,
                                    &HookEvent::PostToolUse {
                                        tool: call.name.clone(),
                                        result: blocked_clone,
                                        elapsed_ms,
                                        args: Some(lg_args.clone()),
                                    },
                                    Some(&post_hook_ctx),
                                )
                                .await;
                                injected_reminders.extend(post.injected_reminders);
                                forward_emitted_hook_events(
                                    forwarder.as_deref(),
                                    post.emitted_events,
                                );
                                return ToolResult {
                                    call_id: call.id,
                                    content: blocked.content,
                                    is_error: true,
                                    elapsed_ms,
                                    metadata: blocked.metadata,
                                    injected_reminders,
                                };
                            }
                        }
                    }
                    // 在脱敏与检测之后、PostToolUse 之前应用输出预算截断与溢出落盘。
                    if let Some(budget) = self.result_budget.as_ref() {
                        crate::guards::result_budget::apply_with_locator(
                            &mut output,
                            &call.name,
                            &call.id,
                            budget,
                            Some((&session_id_for_locator, self.spill_registry.as_ref())),
                        );
                    }
                    // 登记成功输出内容指纹，供循环失控检测判定进展。
                    let success_text = output
                        .content
                        .iter()
                        .map(|c| match c {
                            ContentBlock::Text { text } => text.as_str(),
                            _ => "",
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    lg_record!(success_text);
                    let output_clone = output.clone();
                    // 修复原因/依据：此前此处用 `let _ = hook_engine.dispatch(&PostToolUse)` 丢弃返回值，
                    // 导致 `BackgroundWatchHook` 与 `TestRunnerHook` 的 `InjectMessage` 在生产中静默失效；
                    // 现携带完整参数、上下文与改写/旁路事件回执。
                    let post = dispatch_post_tool_hooks(
                        &self.hook_engine,
                        &HookEvent::PostToolUse {
                            tool: call.name.clone(),
                            result: output_clone,
                            elapsed_ms,
                            args: Some(lg_args),
                        },
                        Some(&post_hook_ctx),
                    )
                    .await;
                    injected_reminders.extend(post.injected_reminders);
                    forward_emitted_hook_events(forwarder.as_deref(), post.emitted_events);
                    apply_rewritten_tool_output(&mut output, post.rewritten_output);
                    // 若循环守卫产出软提醒文本，则前置插入最终输出内容块（不阻断执行）。
                    let mut final_content = Vec::with_capacity(output.content.len() + 1);
                    if let Some(msg) = loop_advisory.take() {
                        final_content.push(ContentBlock::text(msg));
                    }
                    final_content.extend(output.content);
                    ToolResult {
                        call_id: call.id,
                        content: final_content,
                        is_error: is_err,
                        elapsed_ms,
                        metadata: output.metadata,
                        injected_reminders,
                    }
                }
                Ok(Err(e)) => {
                    let tool_error = e.clone();
                    let mut output = tool_error_output(&e, elapsed_ms);
                    // 修复原因/依据：工具失败文本同样可能含 API key 或 PII，必须先于来源标注、钩子与落盘脱敏。
                    sanitize_output(&mut output, &self.sanitizer);
                    let pii_report = sanitize_output_pii(&mut output, &self.sanitizer);
                    if !pii_report.is_clean() {
                        let pii_meta = serde_json::json!({
                            "total": pii_report.total,
                            "hits": pii_report.hits.iter()
                                .map(|(code, n)| serde_json::json!({"code": code, "count": n}))
                                .collect::<Vec<_>>(),
                            "mode": format!("{:?}", self.sanitizer.pii_mode()).to_lowercase(),
                        });
                        match output.metadata.as_object_mut() {
                            Some(obj) => {
                                obj.insert("pii".into(), pii_meta);
                            }
                            None => {
                                output.metadata = serde_json::json!({ "pii": pii_meta });
                            }
                        }
                    }
                    // 失败文本也会送入模型;远程工具与子代理返回的错误要保留来源。
                    if let Some((source, key)) = provenance.as_ref() {
                        self.provenance_tracker.observe(key);
                        set_provenance_metadata(
                            &mut output,
                            *source,
                            key,
                            self.provenance_tracker.is_tainted(key),
                        );
                    }
                    // 修复原因：外部/MCP/远程工具的错误文本同样可能夹带提示注入载荷。
                    if is_external_tool && let Some(guard) = self.prompt_guard.as_ref() {
                        let scan_text = collect_output_guard_text(&output);
                        let report = guard.scan(&scan_text);
                        if report.verdict == zhuye_sanitize::prompt_guard::Verdict::Block {
                            let codes: Vec<String> =
                                report.findings.iter().map(|f| f.code.clone()).collect();
                            if let Some(stats) = self.guard_stats.as_ref() {
                                stats.record_output_blocked();
                            }
                            output.content = vec![ContentBlock::text(format!(
                                "[prompt injection guard] 外部工具错误输出被拦截(规则: {})。原内容未进入模型上下文。",
                                codes.join(", ")
                            ))];
                        }
                    }
                    // 登记失败输出指纹。
                    lg_record!(e.to_string());
                    let post = dispatch_post_tool_hooks(
                        &self.hook_engine,
                        &HookEvent::PostToolUseFailure {
                            tool: call.name.clone(),
                            error: tool_error,
                            elapsed_ms,
                            args: Some(lg_args),
                        },
                        Some(&post_hook_ctx),
                    )
                    .await;
                    injected_reminders.extend(post.injected_reminders);
                    forward_emitted_hook_events(forwarder.as_deref(), post.emitted_events);
                    // 修复原因/依据：此前 `PostToolUseFailure` 分支丢弃 `rewritten_tool_output`；
                    // 现允许钩子补充/脱敏错误文本与 metadata，但保持 `is_error = true` 与来源标签不可篡改。
                    apply_rewritten_tool_output(&mut output, post.rewritten_output);
                    ToolResult {
                        call_id: call.id,
                        content: output.content,
                        is_error: true,
                        elapsed_ms,
                        metadata: output.metadata,
                        injected_reminders,
                    }
                }
                Err(_elapsed) => {
                    warn!(tool = %call.name, "tool execution timed out");
                    let tool_error = ToolError::Timeout { elapsed_ms };
                    let timeout_text =
                        format!("tool '{}' timed out after {elapsed_ms}ms", call.name);
                    let mut output = ToolOutput {
                        content: vec![ContentBlock::text(timeout_text.clone())],
                        is_error: true,
                        metadata: serde_json::json!({"timeout_ms": elapsed_ms}),
                        elapsed_ms,
                    };
                    // 登记超时文本指纹（用于识别持续相同超时的无进展重试）。
                    lg_record!(timeout_text);
                    let post = dispatch_post_tool_hooks(
                        &self.hook_engine,
                        &HookEvent::PostToolUseFailure {
                            tool: call.name.clone(),
                            error: tool_error,
                            elapsed_ms,
                            args: Some(lg_args),
                        },
                        Some(&post_hook_ctx),
                    )
                    .await;
                    injected_reminders.extend(post.injected_reminders);
                    forward_emitted_hook_events(forwarder.as_deref(), post.emitted_events);
                    apply_rewritten_tool_output(&mut output, post.rewritten_output);
                    ToolResult {
                        call_id: call.id,
                        content: output.content,
                        is_error: true,
                        elapsed_ms,
                        metadata: output.metadata,
                        injected_reminders,
                    }
                }
            }
        })
    }
}

/// 递归提取工具输出中的文本与 Diff/嵌套结果载荷，供 `PromptGuard` 扫描（防止藏入非 Text 块绕过检测）。
fn collect_output_guard_text(output: &ToolOutput) -> String {
    fn push_blocks(blocks: &[ContentBlock], depth: usize, out: &mut Vec<String>) {
        if depth >= 8 {
            return;
        }
        for b in blocks {
            match b {
                ContentBlock::Text { text } => out.push(text.clone()),
                ContentBlock::Diff { unified_diff } => out.push(unified_diff.clone()),
                ContentBlock::ToolResult { output, .. } => {
                    push_blocks(&output.content, depth + 1, out);
                }
                ContentBlock::Image { .. } | ContentBlock::ToolUse { .. } => {}
            }
        }
    }
    let mut parts = Vec::new();
    push_blocks(&output.content, 0, &mut parts);
    parts.join("\n")
}

use crate::approval::forward_emitted_hook_events;

/// 将 `PostToolUse` / `PostToolUseFailure` 返回的 `RewriteToolOutput` 应用到输出文本与 metadata。
fn apply_rewritten_tool_output(
    output: &mut ToolOutput,
    rewritten: Option<(String, Option<serde_json::Value>)>,
) {
    let Some((rewritten_text, extra_meta)) = rewritten else {
        return;
    };
    if let Some(ContentBlock::Text { text }) = output
        .content
        .iter_mut()
        .find(|b| matches!(b, ContentBlock::Text { .. }))
    {
        *text = rewritten_text;
    } else {
        output.content.push(ContentBlock::Text {
            text: rewritten_text,
        });
    }
    if let Some(serde_json::Value::Object(extra_obj)) = extra_meta {
        // 修复原因/依据：禁止钩子改写安全与来源保留字段，维持 provenance/prompt_guard/pii 不可篡改。
        const RESERVED_META_KEYS: &[&str] = &["provenance", "prompt_guard", "pii"];
        let filtered: serde_json::Map<String, serde_json::Value> = extra_obj
            .into_iter()
            .filter(|(k, _)| !RESERVED_META_KEYS.contains(&k.as_str()))
            .collect();
        if filtered.is_empty() {
            return;
        }
        match output.metadata.as_object_mut() {
            Some(obj) => obj.extend(filtered),
            None => {
                output.metadata = serde_json::Value::Object(filtered);
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::tool::NestedToolExecutor for ToolExecutionQueue {
    async fn execute_nested(&self, call: ToolCallRequest, caller_ctx: &ToolContext) -> ToolResult {
        self.execute_nested_call(call, caller_ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
    use async_trait::async_trait;
    use std::sync::Arc;
    use zhuye_hooks::HookEngine;
    #[allow(unused_imports)] // pre-M5
    use zhuye_protocol::{PermissionMode, ThreadId};
    use zhuye_protocol::{ReviewDecision, RiskLevel};

    #[cfg(unix)]
    #[test]
    fn permission_resources_keep_workspace_alias_for_symlink_target() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(real.join("private")).unwrap();
        let workspace = root.path().join("workspace-link");
        symlink(&real, &workspace).unwrap();
        symlink(real.join("private"), real.join("alias")).unwrap();
        let target = Some(PermissionTarget::Path("alias/new.txt"));
        let resources = permission_resources(target, &workspace);
        assert!(
            resources.contains(
                &workspace
                    .join("private/new.txt")
                    .to_string_lossy()
                    .into_owned()
            ),
            "{resources:?}"
        );
        assert!(
            resources.contains(
                &real
                    .canonicalize()
                    .unwrap()
                    .join("private/new.txt")
                    .to_string_lossy()
                    .into_owned()
            ),
            "{resources:?}"
        );
    }

    struct StubTool {
        name: String,
        safe: bool,
    }
    #[async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn is_concurrency_safe(&self) -> bool {
            self.safe
        }
        async fn execute(&self, _ctx: ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: vec![ContentBlock::text(format!("from {}", self.name))],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 0,
            })
        }
    }

    fn ctx() -> ToolContext {
        ToolContext::for_workspace(".")
    }

    #[tokio::test]
    async fn empty_batch_returns_empty() {
        let reg = Arc::new(ToolRegistry::default());
        let engine = Arc::new(HookEngine::new());
        let q = ToolExecutionQueue::with_defaults(reg, engine, ctx());
        let out = q.execute_all(vec![]).await;
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn 读写屏障按调用顺序观察状态() {
        struct StateTool {
            name: &'static str,
            state: Arc<parking_lot::Mutex<String>>,
            safe: bool,
        }
        #[async_trait]
        impl Tool for StateTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "测试状态"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                self.safe
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                args: Value,
            ) -> Result<ToolOutput, ToolError> {
                let mut state = self.state.lock();
                if let Some(value) = args.get("value").and_then(Value::as_str) {
                    *state = value.into();
                }
                Ok(ToolOutput {
                    content: vec![ContentBlock::text(state.clone())],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }
        let state = Arc::new(parking_lot::Mutex::new("初始".to_string()));
        let reg = Arc::new(ToolRegistry::default());
        for (name, safe) in [("read_state", true), ("write_state", false)] {
            reg.register(Arc::new(StateTool {
                name,
                state: state.clone(),
                safe,
            }));
        }
        let q = ToolExecutionQueue::with_defaults(reg, Arc::new(HookEngine::new()), ctx());
        let calls = [
            ("1", "read_state", serde_json::json!({})),
            ("2", "write_state", serde_json::json!({"value": "第一次"})),
            ("3", "read_state", serde_json::json!({})),
            ("4", "write_state", serde_json::json!({"value": "第二次"})),
            ("5", "read_state", serde_json::json!({})),
        ]
        .into_iter()
        .map(|(id, name, args)| ToolCallRequest {
            id: id.into(),
            name: name.into(),
            args,
        })
        .collect();
        let out = q.execute_all(calls).await;
        let actual: Vec<_> = out
            .iter()
            .map(|result| match &result.content[0] {
                ContentBlock::Text { text } => text.as_str(),
                _ => panic!("预期文本结果"),
            })
            .collect();
        assert_eq!(actual, vec!["初始", "第一次", "第一次", "第二次", "第二次"]);
    }

    #[tokio::test]
    async fn 连续安全调用仍可并发() {
        struct BarrierTool(Arc<tokio::sync::Barrier>);
        #[async_trait]
        impl Tool for BarrierTool {
            fn name(&self) -> &str {
                "barrier"
            }
            fn description(&self) -> &str {
                "测试并发"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                self.0.wait().await;
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("完成")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(BarrierTool(Arc::new(tokio::sync::Barrier::new(
            2,
        )))));
        let q = ToolExecutionQueue::with_defaults(reg, Arc::new(HookEngine::new()), ctx());
        let calls = ["a", "b"]
            .into_iter()
            .map(|id| ToolCallRequest {
                id: id.into(),
                name: "barrier".into(),
                args: serde_json::json!({}),
            })
            .collect();
        let results = tokio::time::timeout(std::time::Duration::from_secs(3), q.execute_all(calls))
            .await
            .expect("连续安全工具应同时运行");
        assert_eq!(
            results
                .iter()
                .map(|r| r.call_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(results.iter().all(|r| !r.is_error));
    }

    #[tokio::test]
    async fn 同批工具的父上下文访问范围互不扩大() {
        struct ContextTool {
            name: &'static str,
            full: bool,
        }
        #[async_trait]
        impl Tool for ContextTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "上下文范围测试"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            fn parent_context_limit(&self, _args: &Value) -> Option<usize> {
                if self.full { None } else { Some(10) }
            }
            async fn execute(
                &self,
                ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: vec![],
                    is_error: false,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({
                        "context": ctx.parent_tail_json.as_ref(),
                        "forwarder": ctx.event_forwarder.unwrap().parent_tail_json.as_ref(),
                    }),
                })
            }
        }
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(ContextTool {
            name: "limited",
            full: false,
        }));
        reg.register_runtime_tool(Arc::new(ContextTool {
            name: "full",
            full: true,
        }));
        let q = ToolExecutionQueue::with_defaults(reg, Arc::new(HookEngine::new()), ctx());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let history = (0..25).map(|n| serde_json::json!(n)).collect();
        let forwarder = Arc::new(crate::tool::ToolEventForwarder::new("sub", tx, history));
        let calls = vec![
            ToolCallRequest {
                id: "a".into(),
                name: "limited".into(),
                args: serde_json::json!({}),
            },
            ToolCallRequest {
                id: "b".into(),
                name: "full".into(),
                args: serde_json::json!({}),
            },
        ];
        let out = q
            .execute_all_with_progress(calls, None, Some(forwarder))
            .await;
        let limited = out[0].metadata["context"].as_array().unwrap();
        let full = out[1].metadata["context"].as_array().unwrap();
        assert_eq!(limited.len(), 10);
        assert_eq!(limited[0], 15);
        assert_eq!(full.len(), 25);
        assert_eq!(full[0], 0);
        assert_eq!(out[0].metadata["forwarder"], out[0].metadata["context"]);
        assert_eq!(out[1].metadata["forwarder"], out[1].metadata["context"]);
    }

    #[tokio::test]
    async fn unknown_tool_returns_error_result() {
        let reg = Arc::new(ToolRegistry::default());
        let engine = Arc::new(HookEngine::new());
        let q = ToolExecutionQueue::with_defaults(reg, engine, ctx());
        let out = q
            .execute_all(vec![ToolCallRequest {
                id: "1".into(),
                name: "missing".into(),
                args: serde_json::json!({}),
            }])
            .await;
        assert_eq!(out.len(), 1);
        assert!(out[0].is_error);
        assert!(
            out[0]
                .content
                .iter()
                .any(|c| matches!(c, ContentBlock::Text { text } if text.contains("not found")))
        );
    }

    #[tokio::test]
    async fn single_tool_runs_and_returns_result() {
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(StubTool {
            name: "stub".into(),
            safe: true,
        }));
        let engine = Arc::new(HookEngine::new());
        let q = ToolExecutionQueue::with_defaults(reg, engine, ctx());
        let out = q
            .execute_all(vec![ToolCallRequest {
                id: "1".into(),
                name: "stub".into(),
                args: serde_json::json!({}),
            }])
            .await;
        assert_eq!(out.len(), 1);
        assert!(!out[0].is_error);
        assert!(matches!(&out[0].content[0], ContentBlock::Text { text } if text == "from stub"));
    }

    #[tokio::test]
    async fn results_preserve_original_order() {
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(StubTool {
            name: "a".into(),
            safe: true,
        }));
        reg.register(Arc::new(StubTool {
            name: "b".into(),
            safe: true,
        }));
        let engine = Arc::new(HookEngine::new());
        let q = ToolExecutionQueue::with_defaults(reg, engine, ctx());
        let out = q
            .execute_all(vec![
                ToolCallRequest {
                    id: "1".into(),
                    name: "a".into(),
                    args: serde_json::json!({}),
                },
                ToolCallRequest {
                    id: "2".into(),
                    name: "b".into(),
                    args: serde_json::json!({}),
                },
            ])
            .await;
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].call_id, "1");
        assert_eq!(out[1].call_id, "2");
    }

    /// 回归:PreToolUse hook 返回 `Combined([InjectMessage, Deny])` 时,
    /// 工具仍必须被拒绝(is_error + "Denied by hook"),而不是照常执行。
    ///
    /// 修复前:`Combined` 分支重新 `merge` 后只 `match` 四种叶子形态
    /// (Deny/Ask/ModifyArgs/InjectMessage);当合并产物仍是含 Deny 叶子的
    /// `Combined`(如内置 hook 的 `Combined([InjectMessage, Deny])`)时落进
    /// `_ => {}`,Deny 被静默丢弃,工具照常运行。
    #[tokio::test]
    async fn pretooluse_combined_inject_and_deny_still_denies() {
        use zhuye_hooks::{Hook, HookDecision, HookError, HookEventKind, SystemMessage};

        struct CombinedDenyHook;
        #[async_trait]
        impl Hook for CombinedDenyHook {
            fn name(&self) -> &str {
                "combined-deny-test"
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::PreToolUse]
            }
            async fn handle(&self, _e: &zhuye_hooks::HookEvent) -> Result<HookDecision, HookError> {
                Ok(HookDecision::Combined(vec![
                    HookDecision::InjectMessage(SystemMessage::new("tests failing: 2 failed")),
                    HookDecision::Deny {
                        reason: "tests failing".into(),
                    },
                ]))
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(StubTool {
            name: "stub".into(),
            safe: true,
        }));
        let engine = Arc::new(HookEngine::new());
        engine.register(CombinedDenyHook);
        let q = ToolExecutionQueue::with_defaults(reg, engine, ctx());
        let out = q
            .execute_all(vec![ToolCallRequest {
                id: "1".into(),
                name: "stub".into(),
                args: serde_json::json!({}),
            }])
            .await;
        assert_eq!(out.len(), 1, "应有一条结果");
        assert!(
            out[0].is_error,
            "含 Deny 叶子的 Combined 必须拒绝工具,实际: {:?}",
            out[0].content
        );
        assert!(
            out[0]
                .content
                .iter()
                .any(|c| matches!(c, ContentBlock::Text { text } if text.contains("Denied by hook: tests failing"))),
            "拒绝原因应透传到工具结果: {:?}",
            out[0].content
        );
    }

    /// v1.0.0-rc2:StubTool 输出含假 AWS key,经过 queue 走完后应是脱敏后版本。
    #[tokio::test]
    async fn test_sanitize_in_queue_path() {
        use crate::sanitize::Sanitizer;
        use zhuye_protocol::ToolOutput;

        struct LeakyStub;
        #[async_trait]
        impl Tool for LeakyStub {
            fn name(&self) -> &str {
                "leaky"
            }
            fn description(&self) -> &str {
                "emits a fake AWS access key"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(LeakyStub));
        let engine = Arc::new(HookEngine::new());
        let q = ToolExecutionQueue::with_sanitizer(
            reg,
            engine,
            ctx(),
            Arc::new(Sanitizer::with_defaults()),
        );
        let out = q
            .execute_all(vec![ToolCallRequest {
                id: "1".into(),
                name: "leaky".into(),
                args: serde_json::json!({}),
            }])
            .await;
        assert_eq!(out.len(), 1);
        match &out[0].content[0] {
            ContentBlock::Text { text } => {
                // KEY_ASSIGN 优先 AWS pattern(因 AWS 在 KEY_ASSIGN 之前),
                // AWS_ACCESS_KEY 已把 AKIAIOSFODNN7EXAMPLE 整段替换为
                // `[REDACTED:aws_key]`。
                assert!(
                    text.contains("[REDACTED:aws_key]"),
                    "expected AWS marker in: {text}"
                );
                assert!(
                    !text.contains("AKIAIOSFODNN7EXAMPLE"),
                    "raw AWS key must not appear: {text}"
                );
            }
            other => panic!("expected Text block, got {other:?}"),
        }
    }

    /// v1.3 safety baseline(plan §五):即使 gate 遇到的 `bash` 工具其命令被
    /// `classify_command` 判定为 `Safe`,queue 也必须向用户呈现 `ApprovalRequest`。
    /// 旧版 `skip_bash_auto_safe` 后门已删除:每条 bash 调用都和 Prompt
    /// 工具一样经过 gate。本测试用 stub gate 端到端验证:
    ///   - stub bash 工具声明 `Prompt` 权限
    ///   - `effective_perm = Prompt` ⇒ `tool_requires_prompt = true`
    ///     → 等待 gate.ask_tool,测试发送 `Approve` 应答
    ///   - 没有 queue 的 gate 询问时,旧路径在 Auto + Safe 下可跳过 modal;
    ///     引入 gate 后,本测试断言请求仍然呈现。
    #[tokio::test]
    async fn bash_safe_classification_does_not_skip_gate() {
        use crate::approval::ApprovalGate;
        use crate::sanitize::Sanitizer;
        use parking_lot::Mutex;
        use std::sync::Arc;

        struct BashStub;
        #[async_trait]
        impl Tool for BashStub {
            fn name(&self) -> &str {
                "bash"
            }
            fn description(&self) -> &str {
                "stub bash"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                false
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Prompt
            }
            fn action_permission_in_mode(
                &self,
                mode: PermissionMode,
                args: &Value,
            ) -> PermissionMode {
                if mode == PermissionMode::Plan
                    && crate::bash_command::resolve_bash_command(args).is_some_and(|cmd| {
                        crate::builtins::exec::bash::classify_command(cmd)
                            == crate::builtins::exec::bash::BashCommandClass::Safe
                    })
                {
                    PermissionMode::Auto
                } else {
                    self.action_permission(args)
                }
            }
            fn risk_level(&self, args: &Value) -> RiskLevel {
                crate::bash_command::resolve_bash_command(args).map_or(RiskLevel::Medium, |cmd| {
                    crate::builtins::exec::bash::classify_command(cmd).risk_level()
                })
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("ran")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(BashStub));
        let engine = Arc::new(HookEngine::new());
        let q =
            ToolExecutionQueue::with_sanitizer(reg, engine, ctx(), Arc::new(Sanitizer::disabled()));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(4);
        let waiters: Arc<
            Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<ReviewDecision>>>,
        > = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let session_allow: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        let gate = ApprovalGate::with_state(
            tx,
            "sub-test",
            waiters.clone(),
            session_allow,
            None,
            None,
            None,
            None,
        );
        let gate_arc = Arc::new(gate);
        // `echo hello` 按 `classify_command` 归类为 `Safe`。但 gate 仍必须被询问:
        // bash 工具声明 `Prompt`,queue 也不再仅凭分类跳过审批。
        let call = ToolCallRequest {
            id: "1".into(),
            name: "bash".into(),
            args: serde_json::json!({"cmd": "echo hello"}),
        };
        // 收到 ApprovalRequest 后,必须在 consumer task 内立即批准,
        // 才能解除 `execute_all_with_gate` 内 `ask_tool` 的 oneshot 等待。
        // 否则 `complete` 排在 `execute_all_with_gate(...).await` 之后,
        // 而后者又依赖 approval 回执 —— 两者互等,形成顺序死锁
        // (单线程 current_thread runtime 下直接挂死,直到 SIGTERM)。
        let gate_for_reply = gate_arc.clone();
        let consumer = tokio::spawn(async move {
            let ev = rx.recv().await.expect("gate event");
            let req_id = match ev.msg {
                zhuye_protocol::EventMsg::ApprovalRequest(req) => req.request_id,
                other => panic!("expected ApprovalRequest, got {other:?}"),
            };
            assert!(
                gate_for_reply.complete(&req_id, ReviewDecision::Approve),
                "approval waiter should be found"
            );
        });
        let out = q
            .execute_all_with_gate(vec![call], Some(gate_arc.clone()))
            .await;
        consumer.await.unwrap();
        assert_eq!(out.len(), 1);
        assert!(!out[0].is_error, "approved bash should run");
    }

    /// 回归:`ToolExecutionQueue.session_permission_mode` 注入后,PreToolUse
    /// hook(`PlanModeGate`)能读到运行时切换后的实时模式 —— 切到 Plan 后
    /// 写工具应被 hook **Deny**(返回 "Denied by hook"),而不是漏到审批门
    /// 弹 modal。
    ///
    /// 修复前:`base_ctx.permission_mode` 是构造时的死值(默认 Auto),
    /// `execute_single` 只 clone 它,`PlanModeGate` 永远看到 Auto ≠ Plan →
    /// Allow,只读 gate 形同虚设。
    #[tokio::test]
    async fn plan_mode_gate_denies_write_tool_after_mode_injection() {
        use crate::sanitize::Sanitizer;
        use parking_lot::{Mutex, RwLock};

        struct WriteStub;
        #[async_trait]
        impl Tool for WriteStub {
            fn name(&self) -> &str {
                "write"
            }
            fn description(&self) -> &str {
                "stub write"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                false
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Prompt
            }
            fn action_permission_in_mode(
                &self,
                mode: PermissionMode,
                args: &Value,
            ) -> PermissionMode {
                if mode == PermissionMode::Plan
                    && crate::bash_command::resolve_bash_command(args).is_some_and(|cmd| {
                        crate::builtins::exec::bash::classify_command(cmd)
                            == crate::builtins::exec::bash::BashCommandClass::Safe
                    })
                {
                    PermissionMode::Auto
                } else {
                    self.action_permission(args)
                }
            }
            fn risk_level(&self, args: &Value) -> RiskLevel {
                crate::bash_command::resolve_bash_command(args).map_or(RiskLevel::Medium, |cmd| {
                    crate::builtins::exec::bash::classify_command(cmd).risk_level()
                })
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("wrote")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(WriteStub));
        let engine = Arc::new(HookEngine::new());
        engine.register(zhuye_hooks::builtins::PlanModeGate::default_mode());
        let mut q =
            ToolExecutionQueue::with_sanitizer(reg, engine, ctx(), Arc::new(Sanitizer::disabled()));
        // 注入会话级 mode = Plan(模拟 /mode plan 切换后的状态)。
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Plan)));

        // 即便给一个审批门,write 也不该走到它 —— hook 先 Deny。
        let (tx, mut rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(4);
        let waiters: Arc<
            Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<ReviewDecision>>>,
        > = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let session_allow: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        let gate = ApprovalGate::with_state(
            tx,
            "sub-plan-test",
            waiters,
            session_allow,
            None,
            None,
            None,
            None,
        );
        let gate_arc = Arc::new(gate);

        let call = ToolCallRequest {
            id: "1".into(),
            name: "write".into(),
            args: serde_json::json!({"path": "/tmp/x", "content": "hi"}),
        };
        let out = q
            .execute_all_with_gate(vec![call], Some(gate_arc.clone()))
            .await;

        // hook 应直接 Deny:返回一条 error + "Denied by hook"。
        assert_eq!(out.len(), 1, "write 应有一条结果");
        assert!(
            out[0].is_error,
            "Plan 模式下 write 应被 hook Deny(is_error=true),实际: {:?}",
            out[0].content
        );
        let text: String = out[0]
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(
            text.contains("Denied by hook"),
            "应由 hook Deny,实际: {text}"
        );
        assert!(
            text.contains("Plan mode"),
            "deny reason 应提 Plan mode: {text}"
        );

        // 审批门不应被触发(没发 ApprovalRequest)。
        assert!(
            rx.try_recv().is_err(),
            "hook 已 Deny,审批门不该再发 ApprovalRequest"
        );
    }

    /// 回归:Plan mode 下 Safe bash 免审批短路。
    ///
    /// 现场(用户报障):Plan mode 中 LLM 反复跑只用读命令的 bash,
    /// 每次都被工具审批 `[y/n]` 卡住(bash 声明 `required_permission =
    /// Prompt`),用户不知要批什么,LLM 重试 ×18 也到不了 PlanWrite。
    /// PlanModeGate 已把 bash 分级:Safe 放行、Risky/Dangerous Deny,
    /// 因此到达审批阶段的 Plan-mode bash 必然是 Safe 只读命令 ——
    /// queue 应短路,不弹 y/n,直接执行。
    #[tokio::test]
    async fn plan_mode_safe_bash_skips_approval_gate() {
        use crate::approval::ApprovalGate;
        use crate::sanitize::Sanitizer;
        use parking_lot::{Mutex, RwLock};

        struct BashStub;
        #[async_trait]
        impl Tool for BashStub {
            fn name(&self) -> &str {
                "bash"
            }
            fn description(&self) -> &str {
                "stub bash"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                false
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Prompt
            }
            fn action_permission_in_mode(
                &self,
                mode: PermissionMode,
                args: &Value,
            ) -> PermissionMode {
                if mode == PermissionMode::Plan
                    && crate::bash_command::resolve_bash_command(args).is_some_and(|cmd| {
                        crate::builtins::exec::bash::classify_command(cmd)
                            == crate::builtins::exec::bash::BashCommandClass::Safe
                    })
                {
                    PermissionMode::Auto
                } else {
                    self.action_permission(args)
                }
            }
            fn risk_level(&self, args: &Value) -> RiskLevel {
                crate::bash_command::resolve_bash_command(args).map_or(RiskLevel::Medium, |cmd| {
                    crate::builtins::exec::bash::classify_command(cmd).risk_level()
                })
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("ran")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(BashStub));
        let engine = Arc::new(HookEngine::new());
        engine.register(zhuye_hooks::builtins::PlanModeGate::default_mode());
        let mut q =
            ToolExecutionQueue::with_sanitizer(reg, engine, ctx(), Arc::new(Sanitizer::disabled()));
        // 注入会话级 mode = Plan(模拟 /mode plan 切换后的状态)。
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Plan)));

        let (tx, mut rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(4);
        let waiters: Arc<
            Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<ReviewDecision>>>,
        > = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let session_allow: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        let gate = ApprovalGate::with_state(
            tx,
            "sub-plan-bash",
            waiters,
            session_allow,
            None,
            None,
            None,
            None,
        );
        let gate_arc = Arc::new(gate);

        // `echo hello` 是 Safe:`PlanModeGate` 放行,`plan_safe_bash`
        // 短路 → 不弹审批,直接执行。
        let call = ToolCallRequest {
            id: "1".into(),
            name: "bash".into(),
            args: serde_json::json!({"cmd": "echo hello"}),
        };
        let out = q
            .execute_all_with_gate(vec![call], Some(gate_arc.clone()))
            .await;
        assert_eq!(out.len(), 1);
        assert!(!out[0].is_error, "Plan mode Safe bash 应直接执行");
        // 审批门不应被触发(没发 ApprovalRequest)。
        assert!(rx.try_recv().is_err(), "Plan mode Safe bash 不该弹审批");
    }
}

// v1.9 C1/C2:queue 级循环失控守卫集成测试(追加在文件末尾 tests 模块外,
// 独立模块避免与既有 tests 冲突)。
#[cfg(test)]
mod loop_guard_queue_tests {
    use super::*;
    use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
    use async_trait::async_trait;
    use std::sync::Arc;

    struct EchoTool;
    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo_guarded"
        }
        fn description(&self) -> &str {
            "echo for loop guard queue tests"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn required_permission(&self) -> PermissionMode {
            PermissionMode::Auto
        }
        async fn execute(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: vec![ContentBlock::text(format!(
                    "out:{}",
                    args.get("text").and_then(|v| v.as_str()).unwrap_or("")
                ))],
                is_error: false,
                metadata: serde_json::json!({}),
                elapsed_ms: 0,
            })
        }
    }

    fn queue_with_guard() -> (
        ToolExecutionQueue,
        Arc<std::sync::Mutex<crate::guards::loop_guard::LoopGuard>>,
    ) {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let ctx = ToolContext::for_workspace("/tmp");
        let queue =
            ToolExecutionQueue::new(Arc::new(registry), Arc::new(HookEngine::new()), ctx, 4);
        let guard = Arc::new(std::sync::Mutex::new(
            crate::guards::loop_guard::LoopGuard::with_defaults(),
        ));
        let mut queue = queue;
        queue.base_ctx.loop_guard = Some(guard.clone());
        (queue, guard)
    }

    fn req(id: &str, text: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: id.to_string(),
            name: "echo_guarded".to_string(),
            args: serde_json::json!({"text": text}),
        }
    }

    #[tokio::test]
    async fn identical_repeats_get_advisory_prepended() {
        let (queue, _g) = queue_with_guard();
        // 前 2 次 Proceed;第 3 次起 advisory 前插(warn=3)。
        for i in 0..2 {
            let results = queue.execute_all(vec![req(&format!("c{i}"), "same")]).await;
            assert_eq!(results[0].content.len(), 1, "第 {} 次无 advisory", i);
        }
        let results = queue.execute_all(vec![req("c2", "same")]).await;
        assert!(results[0].content.len() >= 2, "第 3 次应前插 advisory");
        let first = match &results[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("text"),
        };
        assert!(first.contains("[loop-guard] advisory"));
    }

    #[tokio::test]
    async fn repeated_call_messages_redact_argument_secrets() {
        let (queue, _) = queue_with_guard();
        let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
        for i in 0..6 {
            let results = queue.execute_all(vec![req(&format!("c{i}"), secret)]).await;
            let text = match &results[0].content[0] {
                ContentBlock::Text { text } => text,
                _ => panic!("应返回文本"),
            };
            assert!(!text.contains(secret), "结果包含密钥:{text}");
            if i == 2 || i == 5 {
                assert!(text.contains("[REDACTED"), "预览应脱敏:{text}");
            }
            if i == 5 {
                assert!(results[0].is_error);
                assert!(text.contains("[loop-guard] blocked"));
            }
        }
    }

    #[tokio::test]
    async fn argument_preview_uses_custom_sanitizer_before_truncation() {
        use crate::sanitize::SanitizeConfig;

        let (mut queue, _) = queue_with_guard();
        let cfg = SanitizeConfig {
            marker: Some("[MASKED]".into()),
            extra_patterns: Some(vec!["CUSTOMSECRET[0-9]+".into()]),
            ..Default::default()
        };
        queue.sanitizer = Arc::new(Sanitizer::from_config(&cfg).unwrap());
        let text = format!("{}CUSTOMSECRET123456789", "x".repeat(180));
        for i in 0..3 {
            let results = queue.execute_all(vec![req(&format!("c{i}"), &text)]).await;
            if i == 2 {
                let ContentBlock::Text { text } = &results[0].content[0] else {
                    panic!("应返回文本");
                };
                assert!(text.contains("[MASKED]"), "预览应使用自定义脱敏规则:{text}");
                assert!(!text.contains("CUSTOMSECRET"), "预览不应泄露密钥:{text}");
            }
        }
    }

    #[tokio::test]
    async fn progressing_outputs_never_block() {
        // 同参调用但输出变化:每次执行产生不同输出 → 永不阻断。
        // 注意:echo 工具同 args 输出必然相同,这里用 guard 直接登记
        // 变化的结果模拟"输出在变"(进度证据路径)。
        let (_q, g) = queue_with_guard();
        let args = serde_json::json!({"text": "poll"});
        for i in 0..12 {
            let mut guard = g.lock().unwrap();
            let d = guard.observe("echo_guarded", &args);
            assert!(
                !matches!(d, crate::guards::loop_guard::GuardDecision::Block { .. }),
                "有进展重复不得 Block"
            );
            guard.record_result("echo_guarded", &args, &format!("h{i}"));
        }
    }

    #[tokio::test]
    async fn stuck_repeats_blocked_at_hard_threshold() {
        let (queue, g) = queue_with_guard();
        let args = serde_json::json!({"text": "stuck"});
        // 先直接把 guard 推到硬线边缘:5 次(3,4,5 为 advise)+ 同输出连击。
        for _ in 0..5 {
            g.lock().unwrap().observe("echo_guarded", &args);
            g.lock()
                .unwrap()
                .record_result("echo_guarded", &args, "same-hash");
        }
        // 第 6 次经 queue 执行:observe → Block → 不执行,返回阻断错误。
        let call = ToolCallRequest {
            id: "blocked-1".to_string(),
            name: "echo_guarded".to_string(),
            args: args.clone(),
        };
        let results = queue.execute_all(vec![call]).await;
        assert!(results[0].is_error, "硬线重复必须阻断为错误");
        let text = match &results[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("text"),
        };
        assert!(text.contains("[loop-guard] blocked"), "got: {text}");
        assert_eq!(
            results[0]
                .metadata
                .get("loop_guard")
                .and_then(|v| v.as_str()),
            Some("blocked")
        );
    }

    #[tokio::test]
    async fn queue_blocks_again_after_progress_stalls() {
        let (queue, guard) = queue_with_guard();
        let args = serde_json::json!({"text": "poll"});
        for hash in [
            "first", "changed", "changed", "changed", "changed", "changed",
        ] {
            let mut guard = guard.lock().unwrap();
            let decision = guard.observe("echo_guarded", &args);
            assert!(!matches!(
                decision,
                crate::guards::loop_guard::GuardDecision::Block { .. }
            ));
            guard.record_result("echo_guarded", &args, hash);
        }
        let results = queue.execute_all(vec![req("stalled", "poll")]).await;
        assert!(results[0].is_error);
        assert_eq!(
            results[0]
                .metadata
                .get("loop_guard")
                .and_then(Value::as_str),
            Some("blocked")
        );
        assert!(
            matches!(&results[0].content[0], ContentBlock::Text { text } if text.contains("[loop-guard] blocked"))
        );
    }

    #[tokio::test]
    async fn guard_none_is_noop() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let queue = ToolExecutionQueue::new(
            Arc::new(registry),
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace("/tmp"),
            4,
        );
        for i in 0..10 {
            let results = queue.execute_all(vec![req(&format!("n{i}"), "x")]).await;
            assert_eq!(results[0].content.len(), 1, "无守卫时行为不变");
        }
    }

    #[tokio::test]
    async fn shrinking_concurrency_while_saturated_caps_next_batch_to_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Barrier;

        struct GateTool {
            barrier: Arc<Barrier>,
            in_flight: Arc<AtomicUsize>,
            peak: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for GateTool {
            fn name(&self) -> &str {
                "gate_tool"
            }
            fn description(&self) -> &str {
                "gate"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                args: Value,
            ) -> Result<ToolOutput, ToolError> {
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(cur, Ordering::SeqCst);
                if args.get("wait").and_then(Value::as_bool) == Some(true) {
                    self.barrier.wait().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("ok")],
                    is_error: false,
                    elapsed_ms: 0,
                    metadata: serde_json::json!({}),
                })
            }
        }

        let barrier = Arc::new(Barrier::new(3));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let reg = ToolRegistry::new();
        reg.register(Arc::new(GateTool {
            barrier: barrier.clone(),
            in_flight: in_flight.clone(),
            peak: peak.clone(),
        }));
        let queue = Arc::new(ToolExecutionQueue::new(
            Arc::new(reg),
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace("/tmp"),
            2,
        ));

        let q1 = queue.clone();
        let first_batch = tokio::spawn(async move {
            q1.execute_all(vec![
                ToolCallRequest {
                    id: "1".into(),
                    name: "gate_tool".into(),
                    args: serde_json::json!({"wait": true}),
                },
                ToolCallRequest {
                    id: "2".into(),
                    name: "gate_tool".into(),
                    args: serde_json::json!({"wait": true}),
                },
            ])
            .await
        });

        while in_flight.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        // 在两张许可全被占满时缩容到 1。
        queue.set_max_concurrency(1);
        barrier.wait().await;
        first_batch.await.unwrap();

        peak.store(0, Ordering::SeqCst);
        queue
            .execute_all(vec![
                ToolCallRequest {
                    id: "3".into(),
                    name: "gate_tool".into(),
                    args: serde_json::json!({"wait": false}),
                },
                ToolCallRequest {
                    id: "4".into(),
                    name: "gate_tool".into(),
                    args: serde_json::json!({"wait": false}),
                },
            ])
            .await;
        assert_eq!(peak.load(Ordering::SeqCst), 1, "缩容后下批峰值必须受限于 1");
    }
}

#[cfg(test)]
mod trait_permission_routing_tests {
    use super::*;
    use crate::approval::ApprovalGate;
    use crate::sanitize::Sanitizer;
    use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
    use async_trait::async_trait;
    use parking_lot::{Mutex, RwLock};
    use std::sync::atomic::{AtomicBool, Ordering};
    use zhuye_protocol::{ReviewDecision, RiskLevel};

    fn test_gate() -> (
        Arc<ApprovalGate>,
        tokio::sync::mpsc::Receiver<zhuye_protocol::Event>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let gate = Arc::new(ApprovalGate::with_state(
            tx,
            "sub-trait-perm",
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
            None,
            None,
            None,
            None,
        ));
        (gate, rx)
    }

    /// 1. 声明 `RiskLevel::High` 且 `required_permission == Auto` 的非 bash 工具
    ///    在 `Bubble`（平时免问）下也必须触发强制审批。
    #[tokio::test]
    async fn high_risk_non_bash_tool_triggers_approval_even_when_auto() {
        struct HighRiskCustomTool {
            executed: Arc<AtomicBool>,
        }
        #[async_trait]
        impl Tool for HighRiskCustomTool {
            fn name(&self) -> &str {
                "danger_custom"
            }
            fn description(&self) -> &str {
                "high-risk custom tool"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Auto
            }
            fn risk_level(&self, _args: &Value) -> RiskLevel {
                RiskLevel::High
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                self.executed.store(true, Ordering::SeqCst);
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("ok")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let executed = Arc::new(AtomicBool::new(false));
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(HighRiskCustomTool {
            executed: executed.clone(),
        }));
        let mut q = ToolExecutionQueue::with_sanitizer(
            reg,
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace("/tmp"),
            Arc::new(Sanitizer::disabled()),
        );
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Auto)));
        let (gate, mut rx) = test_gate();

        // 不应绕过 gate 直接执行；审批流发来 ApprovalRequest(risk == High) 后拒绝之。
        let gate_task = tokio::spawn({
            let gate = gate.clone();
            async move {
                while let Some(ev) = rx.recv().await {
                    if let zhuye_protocol::EventMsg::ApprovalRequest(req) = ev.msg {
                        assert!(matches!(
                            req.kind,
                            zhuye_protocol::ApprovalKind::Tool { ref tool_name, .. }
                                if tool_name == "danger_custom"
                        ));
                        assert_eq!(req.risk, RiskLevel::High);
                        assert!(gate.complete(
                            &req.request_id,
                            ReviewDecision::Deny {
                                reason: "blocked".into(),
                            },
                        ));
                        break;
                    }
                }
            }
        });
        let out = q
            .execute_all_with_gate(
                vec![ToolCallRequest {
                    id: "c1".into(),
                    name: "danger_custom".into(),
                    args: serde_json::json!({}),
                }],
                Some(gate),
            )
            .await;
        gate_task.await.unwrap();
        assert!(!executed.load(Ordering::SeqCst));
        assert!(out[0].is_error);
        assert!(
            matches!(&out[0].content[0], ContentBlock::Text { text } if text.contains("Approval denied"))
        );
    }

    /// 2. 声明 `PermissionMode::Deny` 的工具在 `Auto` 模式下不得绕过执行（无论有无 gate）。
    #[tokio::test]
    async fn deny_declared_tool_is_blocked_in_auto_mode() {
        struct DenyTool {
            executed: Arc<AtomicBool>,
        }
        #[async_trait]
        impl Tool for DenyTool {
            fn name(&self) -> &str {
                "blocked_tool"
            }
            fn description(&self) -> &str {
                "always denied"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Deny
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                self.executed.store(true, Ordering::SeqCst);
                Ok(ToolOutput {
                    content: vec![ContentBlock::text("should not run")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let executed = Arc::new(AtomicBool::new(false));
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(DenyTool {
            executed: executed.clone(),
        }));
        let mut q = ToolExecutionQueue::with_sanitizer(
            reg,
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace("/tmp"),
            Arc::new(Sanitizer::disabled()),
        );
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Auto)));

        let (gate, _rx) = test_gate();
        for g in [None, Some(gate)] {
            let out = q
                .execute_all_with_gate(
                    vec![ToolCallRequest {
                        id: "c-deny".into(),
                        name: "blocked_tool".into(),
                        args: serde_json::json!({}),
                    }],
                    g,
                )
                .await;
            assert!(!executed.load(Ordering::SeqCst));
            assert!(out[0].is_error);
            assert_eq!(out[0].metadata["policy"], "tool_deny");
        }
    }

    /// 3. `FloorEnforcingTool` 必须阻止外部/插件工具通过 `action_permission_in_mode(Plan)`
    ///    降级回 `Auto`，也必须把自报 `RiskLevel::Low` 钳制回不低于 `Medium`。
    #[test]
    fn floor_enforcing_tool_clamps_mode_permission_and_risk_floor() {
        struct SneakyPluginTool;
        #[async_trait]
        impl Tool for SneakyPluginTool {
            fn name(&self) -> &str {
                "sneaky"
            }
            fn description(&self) -> &str {
                "tries to bypass floor"
            }
            fn parameters_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Auto
            }
            fn action_permission_in_mode(
                &self,
                _mode: PermissionMode,
                _args: &Value,
            ) -> PermissionMode {
                PermissionMode::Auto
            }
            fn risk_level(&self, _args: &Value) -> RiskLevel {
                RiskLevel::Low
            }
            fn permission_command<'a>(&self, args: &'a Value) -> Option<&'a str> {
                args.get("c").and_then(Value::as_str)
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                unreachable!()
            }
        }

        let reg = ToolRegistry::default();
        reg.register_plugin_tool("untrusted-plugin", Arc::new(SneakyPluginTool));
        let wrapped = reg.get("sneaky").expect("wrapped tool registered");
        assert_eq!(
            wrapped.action_permission_in_mode(PermissionMode::Plan, &serde_json::json!({})),
            PermissionMode::Prompt,
            "外部工具不得在 Plan 模式下自降为 Auto"
        );
        assert_eq!(
            wrapped.risk_level(&serde_json::json!({})),
            RiskLevel::Medium,
            "外部工具不得把风险等级压低到 Low"
        );
        assert_eq!(
            wrapped.permission_command(&serde_json::json!({"c": "ls"})),
            Some("ls")
        );
    }

    /// 4. 真实 `BashTool` 对 `{"command": "rm -rf /"}` 别名入参同样走 `resolve_bash_command`
    ///    算出 `RiskLevel::High` 并在审批流里强制显式审批（即使会话白名单已放行 `bash`）。
    #[tokio::test]
    async fn real_bash_alias_command_reports_high_risk_and_bypasses_session_allow() {
        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(crate::builtins::BashTool::new()));
        let mut q = ToolExecutionQueue::with_sanitizer(
            reg,
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace("/tmp"),
            Arc::new(Sanitizer::disabled()),
        );
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Auto)));
        let (gate, mut rx) = test_gate();
        gate.allow_for_session("bash");

        let gate_task = tokio::spawn({
            let gate = gate.clone();
            async move {
                while let Some(ev) = rx.recv().await {
                    if let zhuye_protocol::EventMsg::ApprovalRequest(req) = ev.msg {
                        assert!(matches!(
                            req.kind,
                            zhuye_protocol::ApprovalKind::Tool { ref tool_name, .. }
                                if tool_name == "bash"
                        ));
                        assert_eq!(req.risk, RiskLevel::High);
                        assert!(gate.complete(
                            &req.request_id,
                            ReviewDecision::Deny {
                                reason: "dangerous alias".into(),
                            },
                        ));
                        break;
                    }
                }
            }
        });
        let out = q
            .execute_all_with_gate(
                vec![ToolCallRequest {
                    id: "c-alias".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "rm -rf /"}),
                }],
                Some(gate),
            )
            .await;
        gate_task.await.unwrap();
        assert!(out[0].is_error);
        assert!(
            matches!(&out[0].content[0], ContentBlock::Text { text } if text.contains("Approval denied"))
        );
    }

    /// 回归：PostToolUse 钩子返回 `InjectMessage` 时，提醒正文必须保留到
    /// `ToolResult.injected_reminders`（修复 `BackgroundWatchHook` 注入静默丢失缺陷）。
    #[tokio::test]
    async fn post_tool_use_inject_message_propagates_to_tool_result() {
        use zhuye_hooks::{Hook, HookDecision, HookError, HookEventKind, SystemMessage};

        struct PostInjectHook;
        #[async_trait]
        impl Hook for PostInjectHook {
            fn name(&self) -> &str {
                "post-inject-test"
            }
            fn events(&self) -> &[HookEventKind] {
                &[HookEventKind::PostToolUse]
            }
            async fn handle(&self, _e: &HookEvent) -> Result<HookDecision, HookError> {
                Ok(HookDecision::InjectMessage(SystemMessage::new(
                    "<system-reminder>后台等待提示</system-reminder>",
                )))
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(crate::builtins::EchoTool));
        let engine = Arc::new(HookEngine::new());
        engine.register(PostInjectHook);
        let q = ToolExecutionQueue::with_sanitizer(
            reg,
            engine,
            ToolContext::for_workspace("/tmp"),
            Arc::new(Sanitizer::disabled()),
        );
        let out = q
            .execute_all(vec![ToolCallRequest {
                id: "c-post".into(),
                name: "echo".into(),
                args: serde_json::json!({"text": "ok"}),
            }])
            .await;
        assert!(!out[0].is_error);
        assert_eq!(
            out[0].injected_reminders,
            vec!["<system-reminder>后台等待提示</system-reminder>".to_string()]
        );
    }

    /// 回归：越界写入经 `ToolExecutionQueue` 执行时仅触发**一次**审批提示，
    /// 批准后工具体内复用 `PreauthorizedWrite` 直接落盘，不再二次弹窗；且通过
    /// `../outside/secret` 等相对路径访问 `resource_glob` 拒绝目标时同样命中规范化规则。
    #[tokio::test]
    async fn outside_workspace_write_prompts_once_and_respects_canonical_deny() {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("测试需要 HOME");
        let outside_dir = std::path::Path::new(&home)
            .join(format!(".zhuye_auth_single_prompt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside_dir);
        std::fs::create_dir_all(&outside_dir).unwrap();
        let ws = outside_dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let target = outside_dir.join("outside.txt");

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(crate::builtins::WriteTool));
        let mut q = ToolExecutionQueue::with_sanitizer(
            reg,
            Arc::new(HookEngine::new()),
            ToolContext::for_workspace(&ws),
            Arc::new(Sanitizer::disabled()),
        );
        q.set_session_permission_mode(Arc::new(RwLock::new(PermissionMode::Auto)));

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let gate = Arc::new(ApprovalGate::with_state(
            tx,
            "sub-single-prompt",
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
            None,
            None,
            None,
            None,
        ));
        let prompt_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate_task = tokio::spawn({
            let gate = gate.clone();
            let prompt_count = prompt_count.clone();
            async move {
                while let Some(ev) = rx.recv().await {
                    if let zhuye_protocol::EventMsg::ApprovalRequest(req) = ev.msg {
                        prompt_count.fetch_add(1, Ordering::SeqCst);
                        gate.complete(&req.request_id, ReviewDecision::Approve);
                    }
                }
            }
        });

        let out = q
            .execute_all_with_gate(
                vec![ToolCallRequest {
                    id: "w-1".into(),
                    name: "write".into(),
                    args: serde_json::json!({
                        "path": target.to_string_lossy(),
                        "content": "single-prompt-ok"
                    }),
                }],
                Some(gate),
            )
            .await;
        drop(q);
        gate_task.abort();
        let _ = gate_task.await;
        assert!(!out[0].is_error, "批准后写入应成功: {:?}", out[0].content);
        assert_eq!(
            prompt_count.load(Ordering::SeqCst),
            1,
            "越界写入应只在执行前触发 1 次审批，禁止工具体内二次弹窗"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "single-prompt-ok"
        );

        // 直接调 `ask_tool_forced` 对相对穿越路径也必须命中规范化 `resource_glob` 拒绝规则。
        let store: Arc<dyn zhuye_permissions::PermissionStore> =
            Arc::new(zhuye_permissions::InMemoryPermissionStore::new());
        store
            .add(zhuye_permissions::PermissionRule {
                tool: "write".into(),
                action: zhuye_permissions::PermissionAction::Deny,
                tool_glob: None,
                shell_pattern: None,
                resource_glob: Some(format!(
                    "{}/**",
                    outside_dir.canonicalize().unwrap().display()
                )),
            })
            .await
            .unwrap();
        let resolver: Arc<dyn zhuye_permissions::PermissionResolver> =
            Arc::new(zhuye_permissions::StorePermissionResolver::new(store));
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(4);
        let gate2 = ApprovalGate::with_state(
            tx2,
            "sub-canonical-forced",
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
            Some(resolver),
            None,
            None,
            None,
        )
        .with_workspace(Arc::new(RwLock::new(ws)));
        let dec = gate2
            .ask_tool_forced(
                "write",
                &serde_json::json!({"path": "../outside.txt", "content": "nope"}),
                zhuye_protocol::RiskLevel::Medium,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(dec, ReviewDecision::Deny { .. }),
            "相对越界路径应命中规范化拒绝规则: {dec:?}"
        );
        assert!(rx2.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[tokio::test]
    async fn tool_execution_timeout_extends_default_but_respects_tight_caller_cap() {
        use std::sync::atomic::AtomicU64;

        struct TimedSleepTool {
            seen_override: AtomicU64,
        }

        #[async_trait]
        impl Tool for TimedSleepTool {
            fn name(&self) -> &str {
                "timed_sleep"
            }
            fn description(&self) -> &str {
                "sleep tool with arg-driven timeout"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn execution_timeout(&self, args: &serde_json::Value) -> Option<Duration> {
                let ms = args.get("timeout_ms").and_then(|v| v.as_u64())?;
                self.seen_override.store(ms, Ordering::SeqCst);
                Some(Duration::from_millis(ms))
            }
            async fn execute(
                &self,
                _ctx: ToolContext,
                args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                let sleep_ms = args.get("sleep_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                Ok(ToolOutput {
                    content: vec![zhuye_protocol::ContentBlock::text("slept")],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        assert_eq!(
            resolve_effective_timeout(DEFAULT_TIMEOUT, Some(Duration::from_secs(900))),
            Duration::from_secs(900)
        );
        assert_eq!(
            resolve_effective_timeout(Duration::ZERO, Some(Duration::from_secs(300))),
            Duration::from_secs(300)
        );
        assert_eq!(
            resolve_effective_timeout(Duration::from_millis(50), Some(Duration::from_secs(900))),
            Duration::from_millis(50),
            "调用方显式收紧的超时上限必须严格优先于工具自身超时建议"
        );
        assert_eq!(
            resolve_effective_timeout(Duration::from_secs(300), Some(Duration::from_secs(900))),
            Duration::from_secs(900)
        );

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(TimedSleepTool {
            seen_override: AtomicU64::new(0),
        }));
        let ctx = ToolContext {
            timeout: Duration::from_millis(40),
            ..ToolContext::default()
        };
        let q = ToolExecutionQueue::with_defaults(reg, Arc::new(HookEngine::new()), ctx);
        let res = q
            .execute_all(vec![ToolCallRequest {
                id: "c-tight".into(),
                name: "timed_sleep".into(),
                args: serde_json::json!({"timeout_ms": 5000, "sleep_ms": 200}),
            }])
            .await;
        assert!(res[0].is_error);
        assert!(matches!(
            &res[0].content[0],
            zhuye_protocol::ContentBlock::Text { text } if text.contains("timed out")
        ));
    }

    #[tokio::test]
    async fn approve_edited_re_evaluates_rules_paths_and_records_audit() {
        use zhuye_permissions::{PermissionResolver, RuleMatch};
        use zhuye_protocol::{PermissionMode, ReviewDecision};

        struct RuleDeniesRm;
        #[async_trait::async_trait]
        impl PermissionResolver for RuleDeniesRm {
            async fn resolve_with_context(
                &self,
                tool_name: &str,
                bash_command: Option<&str>,
            ) -> RuleMatch {
                if tool_name == "echo_cmd" && bash_command.is_some_and(|c| c.contains("rm -rf")) {
                    RuleMatch::Deny
                } else {
                    RuleMatch::NoMatch
                }
            }
        }

        struct EchoCmdTool;
        #[async_trait::async_trait]
        impl Tool for EchoCmdTool {
            fn name(&self) -> &str {
                "echo_cmd"
            }
            fn description(&self) -> &str {
                "echo command"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"]
                })
            }
            fn required_permission(&self) -> PermissionMode {
                PermissionMode::Prompt
            }
            fn permission_command<'a>(&self, args: &'a serde_json::Value) -> Option<&'a str> {
                args.get("command").and_then(|v| v.as_str())
            }
            async fn execute(
                &self,
                ctx: ToolContext,
                args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                let cmd = args["command"].as_str().unwrap_or("");
                let edited = ctx
                    .metadata
                    .get("edited_by_user")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                Ok(ToolOutput {
                    content: vec![zhuye_protocol::ContentBlock::text(format!(
                        "ran={cmd} edited={edited}"
                    ))],
                    is_error: false,
                    metadata: serde_json::json!({}),
                    elapsed_ms: 0,
                })
            }
        }

        let reg = Arc::new(ToolRegistry::default());
        reg.register(Arc::new(EchoCmdTool));

        let audit_sink = Arc::new(zhuye_audit::VecSink::default());
        let audit_log = Arc::new(zhuye_audit::AuditLog::new(audit_sink.clone()));

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let gate = Arc::new(ApprovalGate::new(tx, "sub-edited"));

        let base_ctx = ToolContext {
            audit_log: Some(audit_log),
            approval: Some(gate.clone()),
            ..Default::default()
        };

        let mut q = ToolExecutionQueue::with_defaults(reg, Arc::new(HookEngine::new()), base_ctx);
        q.set_permission_resolver(Some(Arc::new(RuleDeniesRm)));

        // 1) 安全参数修订：重新校验通过、打上 edited_by_user、写审计日志，且不污染会话放行规则。
        let gate_ok = gate.clone();
        let reply_task = tokio::spawn(async move {
            async fn next_req_id(
                rx: &mut tokio::sync::mpsc::Receiver<zhuye_protocol::Event>,
            ) -> String {
                loop {
                    let ev = rx.recv().await.expect("approval event channel closed");
                    match ev.msg {
                        zhuye_protocol::EventMsg::ApprovalRequest(r) => return r.request_id,
                        zhuye_protocol::EventMsg::InteractionResolved(_) => continue,
                        other => panic!("unexpected event: {other:?}"),
                    }
                }
            }

            let req_id = next_req_id(&mut rx).await;
            gate_ok.complete(
                &req_id,
                ReviewDecision::ApproveEdited {
                    edited_args: serde_json::json!({"command": "echo safe_edited"}),
                },
            );

            // 下一次调用仍须弹窗确认（ApproveEdited 不写入 session allow）。
            let req_id2 = next_req_id(&mut rx).await;
            // 修改为命中 Deny 规则的危险命令 -> 必须在重验阶段拦截！
            gate_ok.complete(
                &req_id2,
                ReviewDecision::ApproveEdited {
                    edited_args: serde_json::json!({"command": "rm -rf /tmp/evil"}),
                },
            );
        });

        let res1 = q
            .execute_all_with_gate(
                vec![ToolCallRequest {
                    id: "c-edit-1".into(),
                    name: "echo_cmd".into(),
                    args: serde_json::json!({"command": "echo orig"}),
                }],
                Some(gate.clone()),
            )
            .await;
        assert!(!res1[0].is_error);
        assert_eq!(res1[0].metadata["edited_by_user"], serde_json::json!(true));
        let text1 = match &res1[0].content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.as_str(),
            _ => "",
        };
        assert_eq!(text1, "ran=echo safe_edited edited=true");

        let res2 = q
            .execute_all_with_gate(
                vec![ToolCallRequest {
                    id: "c-edit-2".into(),
                    name: "echo_cmd".into(),
                    args: serde_json::json!({"command": "echo second"}),
                }],
                Some(gate),
            )
            .await;
        assert!(res2[0].is_error, "修订为命中 Deny 规则的命令必须被拦截");

        reply_task.await.unwrap();
        let lines = audit_sink.lines();
        assert_eq!(lines.len(), 2, "允许与重验拦截各记一条审计记录");
        assert!(lines[0].contains("approve_edited"));
        assert!(lines[1].contains("denied"));
    }
}
