//! `bash` —— 在 workspace 中执行 shell 命令。
//!
//! 不并发安全(有副作用)。M3 将加入 `cwd` 沙箱、完整的环境变量白名单与审批集成;
//! M1 仅交付一个能用的最小版本。
//!
//! v1.1.0 P1 `bash-classifier`: [`classify_command`] 将命令分为
//! Safe / Risky / Dangerous,供 `ToolExecutionQueue` 动态设置审批风险等级。
//! 实现已下沉到 `hooks::bash_classify`(因 `PlanModeGate` 需复用,
//! 而依赖方向为 tools → hooks),此处 re-export 保持对外
//! API 不变。
//!
//! v1.7 持久 shell 状态:同一 [`BashTool`] 实例(= 同一 session 的
//! registry)跨调用保留工作目录 —— 用户命令被包进 `{ ...; }` 组,组后用
//! sentinel 行回报 `$?` 与 `$PWD`(同时打到 stdout 与 stderr:单一流被
//! 输出上限截断时另一条仍存活),工具解析后存入 `workspace → cwd` 映射;
//! 下次调用前置 `cd` 恢复。目录丢失时回落 workspace 根并提示。
//! `run_in_background` 的命令同样前置 `cd`,但不更新持久状态(后台进程
//! 不代表前台 shell 的去向)。命令被超时/取消杀死时拿不到 sentinel,
//! 保持旧状态。sentinel 行对模型不可见(解析后从两条流中剥除;剥除后
//! 恢复一个尾部换行,保持与未包裹时字节语义一致)。输出超过
//! [`OUTPUT_LIMIT`] 截断时,把已捕获的输出落盘到临时文件并在输出
//! 末尾给出路径,供模型用 read 工具取回。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::process::Command;
#[cfg(not(windows))]
use tracing::error;
use tracing::warn;

use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
pub use zhuye_hooks::{BashCommandClass, classify_command};
use zhuye_protocol::{PermissionMode, RiskLevel};

// `ToolError` 与 `ToolOutput` 通过 `crate::tool::*` 从 `zhuye_protocol` 重新导出。

/// 每个流(stdout 或 stderr)在截断前最多捕获的字节数。
const OUTPUT_LIMIT: usize = 100 * 1024;

#[cfg(not(windows))]
const ENV_WHITELIST: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "USER", "SHELL", "TMPDIR"];

#[cfg(windows)]
const ENV_WHITELIST: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "LANG",
    "LC_ALL",
];

/// v1.7 持久 cwd:sentinel 行前缀基座。每次执行拼接随机 nonce（防止命令输出伪造状态行）。
const SENTINEL_BASE: &str = "__ZHUYE_STATE_";

/// 生成单次 bash 调用专用的随机 sentinel 前缀。
fn new_sentinel_prefix() -> String {
    format!("{SENTINEL_BASE}{}__ ", uuid::Uuid::new_v4().simple())
}

/// 判断 shell 回报的 `$PWD` / `%CD%` 是否为合法绝对路径（兼容 POSIX 与 Windows 盘符/UNC）。
fn is_absolute_shell_cwd(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with("\\\\") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// 持久 shell 状态的工作目录。`BashTool` 实例按注册周期存活
/// (builder / headless 每个 session 构造一个 registry),实例字段即
/// session 级状态:workspace 路径 → 该 workspace 下最近一次命令结束时的
/// `$PWD`。`enter_worktree` 热切换 workspace 后自然分键,互不串扰。
#[derive(Default)]
pub struct BashTool {
    shell_cwd: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
}

impl BashTool {
    pub fn new() -> Self {
        Self::default()
    }
}

/// 单引号 shell 转义(`'` → `'\''`),用于 `cd -- '<path>'` 前缀。
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// v1.7:从 stdout 字节中定位并解析 sentinel 行。
///
/// 返回 `(解析结果, 剥除 sentinel 后的输出)`。解析结果:
/// `Some((rc, cwd))` 当最后一行形如 `<sentinel_prefix>rc=<n> cwd=<path>`;
/// 找不到 / 格式不符时 `None`(输出原样返回)。
///
/// 剥除规则:sentinel 由 `printf '\n<sentinel_prefix>...'` 追加,永远
/// 独占一行且前面多一个 `\n`;剥除该行后把输出尾部多出的一个 `\n`
/// 去掉,字节语义与未包裹版本对齐。
fn extract_shell_state(out: &[u8], sentinel_prefix: &str) -> (Option<(i32, String)>, Vec<u8>) {
    let prefix = sentinel_prefix.as_bytes();
    // 从后往前找「行首 + 前缀」的最后一次出现(用户输出也可能包含该
    // 字面串,取最后一行保证命中的是我们追加的那个)。
    let mut start = None;
    for i in (0..out.len()).rev() {
        if (i == 0 || out[i - 1] == b'\n') && out[i..].starts_with(prefix) {
            start = Some(i);
            break;
        }
    }
    let Some(start) = start else {
        return (None, out.to_vec());
    };
    let line_end = out[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(out.len(), |p| start + p);
    let line = String::from_utf8_lossy(&out[start..line_end]);
    let rest = &line[sentinel_prefix.len()..];
    let parsed = parse_state_fields(rest);
    // 剥除 sentinel 行(含行尾换行),再补回被 printf 前置 `\n` 多出的
    // 一个换行,恢复原始输出形态。
    let mut cleaned: Vec<u8> = Vec::with_capacity(out.len());
    cleaned.extend_from_slice(&out[..start]);
    if line_end < out.len() {
        cleaned.extend_from_slice(&out[line_end + 1..]);
    }
    if parsed.is_some() && cleaned.last() == Some(&b'\n') {
        cleaned.pop();
    }
    (parsed, cleaned)
}

/// 解析 sentinel 行的 `rc=<n> cwd=<path>` 字段。cwd 取 `cwd=` 之后的
/// 整段(允许含空格);rc 或 cwd 缺失 / rc 非整数 → `None`。
fn parse_state_fields(rest: &str) -> Option<(i32, String)> {
    let rc = rest
        .split_whitespace()
        .find_map(|t| t.strip_prefix("rc="))
        .and_then(|v| v.parse::<i32>().ok())?;
    let cwd = rest.split_once("cwd=")?.1.trim_end().to_string();
    Some((rc, cwd))
}

/// v1.4 A3:收割单个输出流(stdout / stderr)。
///
/// - `progress = None`:一次性 `read_to_end`(历史路径,零额外开销);
/// - `progress = Some`:按行 `read_until(b'\n')` 逐行回调(字节级,容忍
///   非 UTF-8 输出——`read_line` 遇无效 UTF-8 会报错中断,这里用字节
///   缓冲 + 送达回调时做 lossy 转换)。两条路径都受 `OUTPUT_LIMIT`
///   总量限制,最终 `ToolOutput` 的完整文本语义一致(增量只是预览)。
///
/// review 修复:捕获到 `OUTPUT_LIMIT` 上限后必须**继续排空管道(丢弃
/// 剩余输出)直至 EOF** —— `Take` 到达限额后返回 EOF 语义,若就此停读,
/// 子进程把 pipe 缓冲写满后会永久阻塞在 write 上,`wait()` 挂死直到外层
/// timeout 把命令误杀(表现为「输出超限的命令必然超时」)。
async fn drain_pipe<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    progress: Option<&crate::tool::ProgressSink>,
    is_stderr: bool,
    sentinel_prefix: &str,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(8192);
    let Some(pipe) = pipe else {
        return (buf, false);
    };
    let mut limited = pipe.take(OUTPUT_LIMIT as u64);
    let (discarded, tail) = match progress {
        None => {
            let _ = limited.read_to_end(&mut buf).await;
            drain_after_cap(&mut limited).await
        }
        Some(sink) => {
            use tokio::io::AsyncBufReadExt;
            let mut reader = tokio::io::BufReader::new(limited);
            let mut line: Vec<u8> = Vec::new();
            // v1.7:sentinel 行不进增量流。sentinel 由 `printf '\n<sentinel_prefix>…'`
            // 追加,前面恒有一个空 "\n" 行 —— 用「延迟一行」缓冲:当前行
            // 先扣住,看到下一行再发;若下一行是 sentinel,则把扣住的空行
            // 一并吞掉,保证增量视图与最终剥除后的输出完全一致(否则 TUI
            // 会闪现协议行 / 多余空行)。
            let mut pending: Option<Vec<u8>> = None;
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        // sentinel 只从增量事件过滤;完整捕获必须保留,供解析退出码。
                        buf.extend_from_slice(&line);
                        if line.starts_with(sentinel_prefix.as_bytes()) {
                            if pending.as_deref() == Some(b"\n".as_slice()) {
                                pending = None;
                            }
                            continue;
                        }
                        if let Some(p) = pending.take() {
                            sink.emit(is_stderr, &zhuye_sandbox::decode_output_bytes(&p));
                        }
                        pending = Some(line.clone());
                    }
                }
            }
            if let Some(p) = pending.take() {
                sink.emit(is_stderr, &zhuye_sandbox::decode_output_bytes(&p));
            }
            drain_after_cap(reader.get_mut()).await
        }
    };
    // 状态行由包装器追加；只丢弃状态行不等于丢弃了命令输出。
    let mut suffix = if discarded <= tail.len() {
        buf.clone()
    } else {
        Vec::new()
    };
    suffix.extend_from_slice(&tail);
    let (state, cleaned) = extract_shell_state(&suffix, sentinel_prefix);
    let state_bytes = if state.is_some() {
        suffix.len().saturating_sub(cleaned.len())
    } else {
        0
    };
    let output_bytes = buf
        .len()
        .saturating_add(discarded)
        .saturating_sub(state_bytes);
    let truncated = output_bytes > OUTPUT_LIMIT;
    if state.is_some() && discarded > 0 {
        buf.truncate(output_bytes.min(buf.len()));
        if let Some((rc, cwd)) = state {
            buf.extend_from_slice(format!("\n{sentinel_prefix}rc={rc} cwd={cwd}").as_bytes());
        }
    }
    (buf, truncated)
}

/// 捕获满后继续排空管道(丢弃剩余输出)直至 EOF,防子进程写满 pipe
/// 缓冲后阻塞在 write 上(见 [`drain_pipe`] 的 review 修复说明)。
async fn drain_after_cap<T: tokio::io::AsyncRead + Unpin>(
    limited: &mut tokio::io::Take<T>,
) -> (usize, Vec<u8>) {
    use tokio::io::AsyncReadExt;
    let mut discard = [0u8; 8192];
    let mut count = 0usize;
    let mut tail = Vec::new();
    loop {
        match limited.get_mut().read(&mut discard).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                count = count.saturating_add(n);
                tail.extend_from_slice(&discard[..n]);
                // 保留有界尾部以识别包装器的状态行；只保留头部会误判恰好封顶的输出。
                if tail.len() > 16384 {
                    tail.drain(..tail.len() - 16384);
                }
            }
        }
    }
    (count, tail)
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.bash")
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "cmd": {"type": "string", "description": "Shell command to execute"},
                "timeout_ms": {"type": "integer", "minimum": 0, "description": "Timeout in milliseconds (default 120000)"},
                "run_in_background": {"type": "boolean", "description": "Run in background: return a task id immediately; output is injected at the next turn boundary (query via background_status)"}
            },
            "required": ["cmd"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn required_permission(&self) -> PermissionMode {
        // M6:bash 会改变外部状态;除非用户把它加入 session 白名单,否则
        // queue 会走 `ApprovalGate`。
        //
        // F04:这只是**门禁底噪** —— 逐条命令的读写语义由 `action_permission`
        // 按 argv 判定,纯读命令可自动放行(见下),不改这里。
        PermissionMode::Prompt
    }

    /// F04:按命令的实际读写语义决定本条调用的权限。
    ///
    /// `git status` / `git config --get` / `gh pr view` 这类纯读命令
    /// 自动放行(除非用户显式配了 Deny 规则 —— 那条链路在权限引擎里,
    /// 优先级高于此处);写命令与判不准的情况维持 `Prompt`(走审批)。
    ///
    /// **保守原则**:`Opaque`(`sh -c` / `eval` / `xargs`)与 `Unknown`
    /// 一律回落到 `Prompt` —— 绝不因为"外层看着像读"放行内层。
    fn action_permission(&self, args: &Value) -> PermissionMode {
        // 命令归一化与语义裁决统一委托 `zhuye_permissions::classify_shell_access`，
        // 与 Hook 层共用同一事实源。
        let Some(cmd) = crate::bash_command::resolve_bash_command(args) else {
            return PermissionMode::Prompt;
        };
        if zhuye_permissions::classify_shell_access(cmd).is_auto_allow() {
            PermissionMode::Auto
        } else {
            PermissionMode::Prompt
        }
    }

    fn action_permission_in_mode(&self, mode: PermissionMode, args: &Value) -> PermissionMode {
        // v1.x Plan mode 特例：PlanModeGate 已把 Risky/Dangerous 拦截，能到达执行队列的
        // bash 必为 Safe 只读命令，在 Plan 模式下免二次 y/n 弹窗避免卡死调研。
        // 仅限定 Plan 模式；其他模式仍走 `action_permission`（保留 v1.3 "删除 Auto+Safe 后门" 基线）。
        if mode == PermissionMode::Plan
            && crate::bash_command::resolve_bash_command(args)
                .is_some_and(|cmd| classify_command(cmd) == BashCommandClass::Safe)
        {
            return PermissionMode::Auto;
        }
        self.action_permission(args)
    }

    fn risk_level(&self, args: &Value) -> RiskLevel {
        // 0.3：必须经 `resolve_bash_command` 统一别名解析，防止 `{"command": "rm -rf /"}`
        // 将风险等级从 High 降级为 Medium 绕过强制审批。
        crate::bash_command::resolve_bash_command(args)
            .map_or(RiskLevel::Medium, |cmd| classify_command(cmd).risk_level())
    }

    fn permission_command<'a>(&self, args: &'a Value) -> Option<&'a str> {
        crate::bash_command::resolve_bash_command(args)
    }

    fn execution_timeout(&self, args: &Value) -> Option<Duration> {
        let timeout_ms = resolved_bash_timeout_ms(args);
        let default_ms =
            u64::try_from(crate::tool::DEFAULT_TOOL_TIMEOUT.as_millis()).unwrap_or(120_000);
        // 调用方显式指定了长耗时命令预算时，放宽队列超时至命令预算 + 5s 以保留完整退出输出。
        (timeout_ms > default_ms && timeout_ms.saturating_add(5_000) > default_ms)
            .then(|| Duration::from_millis(timeout_ms.saturating_add(5_000)))
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // 弱模型(如 step-3.7-flash)常把命令放进 `command` / `cmdline` 而非
        // schema 声明的 `cmd`;流式 JSON 解析失败时 args 还会退化为 `Value::Null`
        // (见 `model_call/stream.rs` 的 `unwrap_or(Value::Null)`)。在此归一化:
        // 按 `cmd` → `command` → `cmdline` 顺序取首个非空字符串,schema 不变。
        // `.filter(!is_empty)` 一并挡掉 `{"cmd": ""}` / `{"cmd": "  "}` 与
        // `Value::Null` 退化两种静默失败,统一落到 `InvalidArgs`(沿用既有错误信息,
        // 不破坏 TUI 渲染 / 快照)。
        //
        // 0.3:该规范化收敛到 `crate::bash_command::resolve_bash_command`,
        // 与 queue / approval gate / PlanModeGate 等**所有安全判定点**共用
        // 同一实现 —— 此前这些点各自 `args.get("cmd")`,模型用 `command`
        // 别名就能让整条风险管线静默降级(详见 bash_command.rs 模块文档)。
        let cmd = crate::bash_command::resolve_bash_command(&args)
            .map(|s| s.to_string())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "missing 'cmd'".into(),
            })?;

        let timeout_ms = resolved_bash_timeout_ms(&args);
        let timeout = Duration::from_millis(timeout_ms);

        // 已取消的请求不能再启动命令产生副作用。
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let workspace = ctx.workspace_path();

        // v1.7 持久 shell 状态:取本 workspace 记录的上次 `$PWD`。目录已
        // 不存在(被删 / worktree 已清理)→ 清除记录,回落 workspace 根。
        let saved_cwd = {
            let mut map = self.shell_cwd.lock();
            match map.get(&workspace).cloned() {
                Some(c) if c.as_path().exists() => Some(c),
                Some(_) => {
                    map.remove(&workspace);
                    None
                }
                None => None,
            }
        };
        // 命令执行前的有效 cwd(用于判断本次命令是否移动了目录)。
        let effective_prev = saved_cwd
            .clone()
            .or_else(|| std::fs::canonicalize(&workspace).ok());

        // v1.5 R2:后台执行 —— 立即返回任务 id,输出经队列在下一回合
        // 边界注入(或 background_status 查询)。宿主未接后台生成器时
        // 明确报错,不静默降级为前台执行。OS 沙箱覆盖随调用透传,由
        // 宿主侧与前台同等执行(严格模式 fail-closed)。
        // 后台命令同样从持久 cwd 起跑(前置 `cd`),但**不**写回状态:
        // 后台进程的去向不代表前台 shell。
        if args.get("run_in_background").and_then(|v| v.as_bool()) == Some(true) {
            let spawner = ctx
                .background
                .as_ref()
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "run_in_background: 本线程未接入后台任务生成器".into(),
                })?;
            let bg_cmd = match &saved_cwd {
                // 同样不依赖 `2>/dev/null`(见下方 script 处的注释):
                // Landlock 下写 /dev/null 被拒会让重定向失败并中止命令。
                Some(c) if cfg!(windows) => {
                    let escaped = c.to_string_lossy().replace('"', "");
                    format!("if exist \"{escaped}\" cd /d \"{escaped}\" && {cmd}")
                }
                Some(c) => format!(
                    "if [ -d {q} ]; then cd -- {q}; fi; {cmd}",
                    q = shell_quote(c)
                ),
                None => cmd.clone(),
            };
            let task_id = spawner.spawn_bash(
                &bg_cmd,
                &ctx.workspace_path(),
                &crate::tool::BackgroundBashSandbox::from_context(&ctx),
            )?;
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(format!(
                    "[background task {task_id} started] 命令已在后台执行;完成结果将在下一个回合边界自动注入,也可用 background_status 查询。"
                ))],
                is_error: false,
                metadata: serde_json::json!({
                    "background": true,
                    "task_id": task_id,
                }),
                elapsed_ms: 0,
            });
        }

        // v1.7:把用户命令包进 `{ ...; }` 组,组后由 sentinel 行回报退出码
        // 与 `$PWD`(parse 失败 / shell 提前退出时无 sentinel,退出码与错误
        // 信息语义与未包裹版本一致)。前置 `cd` 恢复持久 cwd,恢复失败仅
        // 提示 stderr、不阻断执行。
        let mut script = String::new();
        if let Some(c) = &saved_cwd {
            // 恢复持久 cwd。**刻意不依赖 `>/dev/null`**:Linux Landlock
            // 沙箱此前未放行 /dev/null 写(只有 macOS Seatbelt 放行),
            // 重定向失败时 sh 报 "cannot create /dev/null: Permission
            // denied" 并**中止整条命令** —— cd 根本没执行,目录明明还在
            // 却被误判成"已不存在"(CI 实测:持久 cwd 跨调用失效)。
            // 改用 `test -d` 判定:目录没了才提示回落,目录在就直接 cd。
            // 修复原因/依据：此前将 `c.display()` 直接插入双引号字符串中，目录名含 `$(...)` 或双引号会触发命令注入。
            script.push_str(&format!(
                "if [ -d {q} ]; then cd -- {q}; else printf 'zhuye: 持久工作目录 %s 已不存在,回落到 workspace 根\\n' {q} >&2; fi\n",
                q = shell_quote(c),
            ));
        }
        let sentinel_prefix = new_sentinel_prefix();
        script.push_str(&format!(
            "{{ {cmd}\n}} ; __zhuye_rc=$? ; printf '\\n{sentinel_prefix}rc=%s cwd=%s' \"$__zhuye_rc\" \"$PWD\" ; printf '\\n{sentinel_prefix}rc=%s cwd=%s' \"$__zhuye_rc\" \"$PWD\" >&2 ; exit \"$__zhuye_rc\"\n"
        ));

        // v1.3:OS 沙箱。`OsSandbox::default()` v1.3 起 enabled + strict,
        // `enforce_or_fail()` 集中决定 fail-closed 行为:
        // - 后端可用 → 走 Seatbelt 包裹 / Landlock pre_exec。
        // - strict + 后端不可用 / profile 写失败 → 返回
        //   `ToolError::SandboxUnavailable`,**绝不**回退到裸 `sh -c`。
        // - Linux 只要启用沙箱，非 strict 也不得降级裸执行。
        // v1.5 R1:OS 沙箱来源优先级 —— ToolContext 覆盖(`sandbox_policy`
        // 每 turn 下发)> env(`OsSandbox::from_env`)。
        // v1.x:`[sandbox].writable_dirs` / `allow_network` 经 ToolContext
        // 透传(此前框架内无消费方);空列表 / None 时维持 OsSandbox 自带的
        // 统一经 `BackgroundBashSandbox::prepare_os_sandbox` 装配 OS 沙箱并执行
        // `UntrustedGate`、`enforce_or_fail` 与 `enforce_protected_paths`（与后台 bash 同源）。
        let sandbox_cfg = crate::tool::BackgroundBashSandbox::from_context(&ctx);
        let full_access_bare = sandbox_cfg.full_access_bare;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut sandbox = sandbox_cfg.prepare_os_sandbox(&workspace)?;
        // 决定 (program, argv):沙箱激活且为 Seatbelt → sandbox-exec 包裹;
        // 否则 → sh -c(Linux Landlock 在下方 pre_exec 应用)。
        // 注意:strict 模式下 `enforce_or_fail` 已确保 status 不会是
        // NoBackend / Disabled,所以这里只有"成功"和"非 strict 透传"两种分支。
        #[cfg(windows)]
        let (program, argv): (String, Vec<String>) = {
            let _ = &script;
            zhuye_sandbox::default_shell_command(&cmd)
        };
        #[cfg(not(windows))]
        let (program, argv): (String, Vec<String>) = if matches!(
            sandbox.status(),
            zhuye_sandbox::OsSandboxStatus::Seatbelt
        ) {
            match sandbox.seatbelt_argv(&workspace, &script) {
                Ok(pair) => pair,
                Err(e) => {
                    if sandbox.strict {
                        // strict + profile 写失败 → fail-closed,不裸执行。
                        let reason = format!("sandbox profile 生成失败: {e};严格模式下拒绝裸执行");
                        warn!(error = %e, "sandbox fail-closed on profile write");
                        return Err(ToolError::SandboxUnavailable { reason });
                    }
                    warn!(error = %e, "sandbox profile generation failed; falling back to unsandboxed exec");
                    sandbox.enabled = false;
                    if let Err(reason) = sandbox.enforce_protected_paths(&workspace) {
                        return Err(ToolError::SandboxUnavailable { reason });
                    }
                    ("sh".to_string(), vec!["-c".to_string(), script.clone()])
                }
            }
        } else {
            ("sh".to_string(), vec!["-c".to_string(), script.clone()])
        };
        // Seatbelt 模式下 argv[1] 是临时 .sb profile 路径；用 RAII Drop 守卫确保
        // 正常结束、错误返回与 future 取消均会删除，避免临时目录泄漏。
        struct TempProfileGuard(Option<std::path::PathBuf>);
        impl Drop for TempProfileGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let _seatbelt_profile_guard = TempProfileGuard(if program == "/usr/bin/sandbox-exec" {
            argv.get(1).map(std::path::PathBuf::from)
        } else {
            None
        });
        let mut command = Command::new(&program);
        #[cfg(windows)]
        {
            if argv.len() == 4
                && argv[0].eq_ignore_ascii_case("/D")
                && argv[1].eq_ignore_ascii_case("/S")
                && argv[2].eq_ignore_ascii_case("/C")
            {
                use std::os::windows::process::CommandExt;
                // 避免 Rust CRT 参数转义破坏 cmd.exe /D /S /C "<script>" 内的双引号。
                command
                    .as_std_mut()
                    .raw_arg(format!("/D /S /C \"{}\"", argv[3]));
            } else {
                command.args(&argv);
            }
        }
        #[cfg(not(windows))]
        command.args(&argv);
        // Linux Landlock:在 fork 后、exec 前应用规则，安装失败时拒绝启动。
        // 注意:`pre_exec` 来自 tokio::process::Command 的固有方法,
        // 无需(也不能)导入 std 的 CommandExt —— 否则 Linux 上
        // `-D warnings` 会报 unused import(macOS 下该 cfg 块不编译,
        // 本地发现不了;CI ubuntu 实测踩坑)。
        //
        #[cfg(target_os = "linux")]
        let landlock_applied = matches!(sandbox.status(), zhuye_sandbox::OsSandboxStatus::Landlock);
        #[cfg(not(target_os = "linux"))]
        let landlock_applied = false;
        #[cfg(target_os = "linux")]
        if landlock_applied {
            let ws_clone = workspace.clone();
            let mut pre_exec = sandbox.landlock_pre_exec(ws_clone);
            unsafe {
                command.pre_exec(move || pre_exec());
            }
        }
        #[cfg(unix)]
        if !landlock_applied {
            // 修复原因/依据：所有 Unix 子进程均统一安装 FD_CLOEXEC + RLIMIT_CORE=0 护栏，
            // 防止父进程未标 CLOEXEC 的句柄或崩溃核心转储泄露宿主敏感信息。
            unsafe {
                command.pre_exec(zhuye_sandbox::unix_harden_pre_exec);
            }
        }
        command
            .current_dir(&workspace)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);

        #[cfg(windows)]
        let mut collected_env = std::collections::BTreeMap::new();
        for key in ENV_WHITELIST {
            if zhuye_sandbox::is_sensitive_env_key(key) {
                continue;
            }
            if let Ok(v) = std::env::var(key) {
                #[cfg(windows)]
                collected_env.insert((*key).to_string(), v.clone());
                command.env(key, v);
            }
        }
        if full_access_bare {
            for (key, v) in zhuye_sandbox::collect_full_access_env() {
                #[cfg(windows)]
                collected_env.insert(key.to_string(), v.clone());
                command.env(key, v);
            }
        }

        // 若开启了网络且配置了域名白名单，自动启动本机回环出站代理把 HTTP_PROXY / HTTPS_PROXY /
        // ALL_PROXY 收口到白名单控制点（严格模式若代理绑定失败则返回 SandboxUnavailable）。
        let _egress_proxy = if sandbox.allow_network && !sandbox.network_allowlist.is_empty() {
            match zhuye_sandbox::EgressProxyHandle::start(zhuye_sandbox::EgressProxyConfig {
                policy: sandbox.egress_policy(),
                credentials: Vec::new(),
                ..Default::default()
            })
            .await
            {
                Ok(proxy) => {
                    for (k, v) in proxy.env_pairs() {
                        if v.is_empty() {
                            #[cfg(windows)]
                            collected_env.remove(k);
                            command.env_remove(k);
                        } else {
                            #[cfg(windows)]
                            collected_env.insert(k.to_string(), v.clone());
                            command.env(k, v);
                        }
                    }
                    // 修复原因/依据：确保无论上游环境或 full_access_env 是否带 NO_PROXY，都不会绕过本地代理。
                    #[cfg(windows)]
                    {
                        collected_env.remove("NO_PROXY");
                        collected_env.remove("no_proxy");
                    }
                    command.env_remove("NO_PROXY").env_remove("no_proxy");
                    Some(proxy)
                }
                Err(e) if sandbox.strict_network => {
                    return Err(ToolError::SandboxUnavailable {
                        reason: format!("无法启动本地出站白名单代理: {e}"),
                    });
                }
                Err(e) => {
                    warn!(error = %e, "egress proxy bind failed; proceeding without proxy env");
                    None
                }
            }
        } else {
            None
        };

        #[cfg(windows)]
        let (out_bytes, err_bytes, stdout_truncated, stderr_truncated, exit_code) = if matches!(
            sandbox.status(),
            zhuye_sandbox::OsSandboxStatus::WindowsJobObject
        ) {
            let _ = landlock_applied;
            let mut win_plan = sandbox.windows_plan(&workspace);
            win_plan.env = collected_env;
            let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
            let cancel_clone = ctx.cancel.clone();
            let res = zhuye_sandbox::windows_ffi::run_windows_cmd_captured(
                &win_plan,
                &shell,
                &cmd,
                &workspace,
                timeout,
                OUTPUT_LIMIT,
                move || cancel_clone.is_cancelled(),
            )
            .await
            .map_err(|e| ToolError::SandboxUnavailable {
                reason: format!("Windows sandbox spawn failed: {e}"),
            })?;
            if res.timed_out {
                return Err(ToolError::Timeout {
                    elapsed_ms: timeout_ms,
                });
            }
            (
                res.stdout,
                res.stderr,
                res.stdout_truncated,
                res.stderr_truncated,
                res.exit_code,
            )
        } else {
            let mut child = match crate::execution::child_process::GroupedChild::spawn(&mut command)
            {
                Ok(c) => c,
                Err(e) => return Err(ToolError::from(e)),
            };
            let mut stdout = child.take_stdout();
            let mut stderr = child.take_stderr();
            let kill_on_cancel = ctx.cancel.clone();
            let progress = ctx.progress.clone();
            let result = tokio::select! {
                biased;
                _ = kill_on_cancel.cancelled() => None,
                result = tokio::time::timeout(timeout, async {
                    let stdout_fut = drain_pipe(stdout.as_mut(), progress.as_ref(), false, &sentinel_prefix);
                    let stderr_fut = drain_pipe(stderr.as_mut(), progress.as_ref(), true, &sentinel_prefix);
                    let (out_bytes, err_bytes) = tokio::join!(stdout_fut, stderr_fut);
                    let status = child.wait().await;
                    (out_bytes, err_bytes, status)
                }) => Some(result),
            };
            match result {
                None => {
                    child.terminate();
                    let _ = child.wait().await;
                    (Vec::new(), Vec::new(), false, false, -1)
                }
                Some(Ok(((out, out_truncated), (err, err_truncated), status))) => (
                    out,
                    err,
                    out_truncated,
                    err_truncated,
                    status.ok().and_then(|s| s.code()).unwrap_or(-1),
                ),
                Some(Err(_)) => {
                    warn!(cmd, "bash tool timed out");
                    child.terminate();
                    let _ = child.wait().await;
                    return Err(ToolError::Timeout {
                        elapsed_ms: timeout_ms,
                    });
                }
            }
        };

        #[cfg(not(windows))]
        let (out_bytes, err_bytes, stdout_truncated, stderr_truncated, exit_code) = {
            let mut child = match crate::execution::child_process::GroupedChild::spawn(&mut command)
            {
                Ok(c) => c,
                // 已请求 Linux 沙箱时，安装失败绝不能退回裸执行。
                Err(e) if landlock_applied => {
                    let reason = format!(
                        "Linux sandboxed spawn 失败({e});无法验证所需的沙箱或断网策略，拒绝无沙箱执行。"
                    );
                    error!(
                        cmd,
                        error = %e,
                        "sandbox fail-closed; refusing to retry without sandbox"
                    );
                    return Err(ToolError::SandboxUnavailable { reason });
                }
                Err(e) => {
                    return Err(ToolError::from(e));
                }
            };
            let mut stdout = child.take_stdout();
            let mut stderr = child.take_stderr();
            let kill_on_cancel = ctx.cancel.clone();
            // v1.4 A3:有进度回调时逐行流式上报(经 queue 转发为
            // ToolCallOutputDelta),无回调时保持原 read_to_end 路径不变。
            let progress = ctx.progress.clone();
            // 等待期间保留直接子进程句柄，确保清理进程组时 PID 尚未被回收重用。
            let result = tokio::select! {
                biased;
                _ = kill_on_cancel.cancelled() => None,
                result = tokio::time::timeout(timeout, async {
                    let stdout_fut = drain_pipe(stdout.as_mut(), progress.as_ref(), false, &sentinel_prefix);
                    let stderr_fut = drain_pipe(stderr.as_mut(), progress.as_ref(), true, &sentinel_prefix);
                    let (out_bytes, err_bytes) = tokio::join!(stdout_fut, stderr_fut);
                    let status = child.wait().await;
                    (out_bytes, err_bytes, status)
                }) => Some(result),
            };

            match result {
                None => {
                    child.terminate();
                    let _ = child.wait().await;
                    (Vec::new(), Vec::new(), false, false, -1)
                }
                Some(Ok(((out, out_truncated), (err, err_truncated), status))) => (
                    out,
                    err,
                    out_truncated,
                    err_truncated,
                    status.ok().and_then(|s| s.code()).unwrap_or(-1),
                ),
                Some(Err(_)) => {
                    warn!(cmd, "bash tool timed out");
                    child.terminate();
                    let _ = child.wait().await;
                    return Err(ToolError::Timeout {
                        elapsed_ms: timeout_ms,
                    });
                }
            }
        };
        // 显式释放 Seatbelt 临时 .sb profile 守卫。
        drop(_seatbelt_profile_guard);

        // v1.7:解析 sentinel(退出码 + 最终 `$PWD`),并把该行从两条流的
        // 输出中剥除(sentinel 同时打到 stdout 与 stderr —— 单一流被
        // OUTPUT_LIMIT 截断时另一条仍存活)。两处都缺失(shell 被 exit/
        // 杀死 / 解析错误提前终止)→ 沿用进程退出码,持久状态不动。
        // 包装脚本也以原命令退出码结束,两条流都截断而丢失状态行时仍能正确回退。
        let (state_out, cleaned_out) = extract_shell_state(&out_bytes, &sentinel_prefix);
        let (state_err, cleaned_err) = extract_shell_state(&err_bytes, &sentinel_prefix);
        let shell_state = state_out.or(state_err);
        let exit_code = shell_state.as_ref().map_or(exit_code, |(rc, _)| *rc);

        // v1.7:最终 cwd 写回持久状态(兼容 POSIX 与 Windows 盘符绝对路径)。
        let final_cwd: Option<String> = shell_state
            .as_ref()
            .map(|(_, c)| c.clone())
            .filter(|c| is_absolute_shell_cwd(c));
        if let Some(cwd) = &final_cwd {
            self.shell_cwd
                .lock()
                .insert(workspace.clone(), PathBuf::from(cwd));
        }

        let stdout_str = zhuye_sandbox::decode_output_bytes(&cleaned_out);
        let stderr_str = zhuye_sandbox::decode_output_bytes(&cleaned_err);

        let mut text = stdout_str;
        if !stderr_str.is_empty() {
            if !text.is_empty() {
                text.push_str("\nstderr:\n");
            }
            text.push_str(&stderr_str);
        }
        // v1.7:命令移动了工作目录 → 在输出末尾追加一行提示,让模型在
        // 不额外调用 pwd 的情况下感知后续命令的起始位置。
        if let Some(cwd) = &final_cwd {
            let moved = effective_prev.as_deref() != Some(Path::new(cwd));
            if moved {
                text.push_str(&format!("\n[cwd: {cwd}]"));
            }
        }
        if text.len() > OUTPUT_LIMIT {
            // v1.7 截断落盘:通过 PinnedWrite 安全写入 `<workspace>/.zhuye/spill/`(0o600, 防符号链接跟随)。
            let mut spill_text = zhuye_sandbox::decode_output_bytes(&cleaned_out);
            if !cleaned_err.is_empty() {
                spill_text.push_str("\n\n--- stderr ---\n");
                spill_text.push_str(&zhuye_sandbox::decode_output_bytes(&cleaned_err));
            }
            // 修复原因/依据：spill 文件落盘绕过执行队列的 ToolOutput 脱敏，写盘前先用 zhuye_sanitize 脱敏密钥。
            let redacted_spill = zhuye_sanitize::redact_string(&spill_text);
            let spill_res = crate::sandbox::write_spill_text(&workspace, &redacted_spill);
            // 0.8:`String::truncate` 在非 char 边界会 panic。改用协议层提供的安全截断。
            zhuye_protocol::truncate_string_in_place(&mut text, OUTPUT_LIMIT);
            text.push_str("\n... [truncated]");
            if let Ok(spill_path) = spill_res {
                text.push_str(&format!("\n[已捕获输出已落盘: {}]", spill_path.display()));
            }
        }

        if stdout_truncated || stderr_truncated {
            let streams = match (stdout_truncated, stderr_truncated) {
                (true, true) => "stdout、stderr",
                (true, false) => "stdout",
                _ => "stderr",
            };
            text.push_str(&format!(
                "\n[命令输出不完整：{streams} 超过采集上限，部分内容已丢弃]"
            ));
        }

        // M3:exit_code 进 metadata,TUI reducer 据此渲染 `ExecResult` 单元格;
        // 非零 exit code 标记 `is_error = true`(此前恒 false,无法区分失败命令)。
        // exit_code == -1 表示被信号杀死或 wait 失败(无法取 status),按错误处理。
        let is_error = exit_code != 0;
        // 子进程成功创建后才能确认 pre_exec 限制已安装；禁网路径不会裸跑重试。
        let network_restriction = if landlock_applied && !sandbox.allow_network {
            "blocked_sockets"
        } else if (program == "/usr/bin/sandbox-exec"
            || (cfg!(windows)
                && matches!(
                    sandbox.status(),
                    zhuye_sandbox::OsSandboxStatus::WindowsJobObject
                )))
            && !sandbox.allow_network
        {
            "local_only"
        } else {
            "unrestricted"
        };
        // 敏感路径保护的实际生效情况(宿主可见)。区分「已强制只读」与
        // 「平台无法强制」—— 后者不能被当成保护已生效。
        let path_protection = {
            let report = sandbox.path_protection_report(&workspace);
            let enforced: Vec<String> = report
                .iter()
                .filter(|item| {
                    matches!(
                        item.verdict,
                        zhuye_sandbox::PathProtectionVerdict::Enforced
                            | zhuye_sandbox::PathProtectionVerdict::EnforcedByDefault
                    )
                })
                .map(|item| item.resolved.display().to_string())
                .collect();
            let unsupported: Vec<String> = report
                .iter()
                .filter(|item| {
                    matches!(
                        item.verdict,
                        zhuye_sandbox::PathProtectionVerdict::Unsupported { .. }
                    )
                })
                .map(|item| {
                    let reason = match &item.verdict {
                        zhuye_sandbox::PathProtectionVerdict::Unsupported { reason } => {
                            reason.clone()
                        }
                        _ => String::new(),
                    };
                    format!("{}: {reason}", item.resolved.display())
                })
                .collect();
            serde_json::json!({
                "enforced": enforced,
                "unsupported": unsupported,
            })
        };
        Ok(ToolOutput {
            content: vec![zhuye_protocol::ContentBlock::text(text)],
            is_error,
            metadata: serde_json::json!({
                "stdout_bytes": out_bytes.len().min(OUTPUT_LIMIT),
                "stdout_truncated": stdout_truncated,
                "stderr_truncated": stderr_truncated,
                "stderr_bytes": err_bytes.len().min(OUTPUT_LIMIT),
                "exit_code": exit_code,
                "network_restriction": network_restriction,
                "path_protection": path_protection,
                "git_write_allowed": sandbox.allow_git_write,
                "cwd": final_cwd.or_else(|| effective_prev.map(|p| p.to_string_lossy().into_owned())),
            }),
            elapsed_ms: 0,
        })
    }
}

/// 从入参解析 `bash` 命令超时预算（毫秒，缺省 120s）。
fn resolved_bash_timeout_ms(args: &Value) -> u64 {
    args.get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(120_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_network_policy_reaches_foreground_bash() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let command = format!(
            "bash -c 'echo probe > /dev/tcp/127.0.0.1/{}'",
            listener.local_addr().unwrap().port()
        );
        for (allow, expected) in [(false, false), (true, true)] {
            let mut ctx = ToolContext::for_workspace(workspace.path());
            // 无单独的开关覆盖时也必须传递网络配置。
            ctx.os_sandbox = None;
            ctx.os_sandbox_network = Some(allow);
            let output = BashTool::default()
                .execute(ctx, serde_json::json!({"cmd": command}))
                .await
                .unwrap();
            assert_eq!(!output.is_error, expected, "allow={allow}: {output:?}");
            assert_eq!(
                output.metadata["network_restriction"],
                if allow {
                    "unrestricted"
                } else {
                    "blocked_sockets"
                }
            );
        }
    }

    /// 测试用「临时 workspace 根」。
    ///
    /// 修复原因:测试原先硬编码 `"/tmp"` 作 workspace,Windows 上
    /// `Command::current_dir("/tmp")` 报 `os error 267`(目录名无效),
    /// 导致 windows 矩阵 10 个 bash 用例失败,并连带毒化 `SANDBOX_ENV_LOCK`
    /// 使其余用例 `PoisonError`。非 Windows 保持 `/tmp` 不变。
    fn tmp_ws() -> std::path::PathBuf {
        if cfg!(windows) {
            std::env::temp_dir()
        } else {
            std::path::PathBuf::from("/tmp")
        }
    }

    /// 测试用上下文:显式关闭 OS 沙箱。
    ///
    /// 与进程 env 解耦 —— 同文件的 env 保存/恢复测试(SANDBOX_ENV_LOCK
    /// 串行化)在并行执行时会形成「恢复为默认 strict」的窗口,Windows
    /// 上无沙箱后端 + strict = fail-closed,未显式关沙箱的执行类测试
    /// 会随机失败。沙箱自身的行为由 env 专项测试覆盖。
    fn unsandboxed_ctx(ws: impl Into<std::path::PathBuf>) -> ToolContext {
        let mut ctx = ToolContext::for_workspace(ws);
        ctx.os_sandbox = Some(false);
        // v1.9 S2:执行机制类测试(echo/cwd/timeout 等)模拟的是
        // 「宿主/用户亲笔命令 + 全局关沙箱」的可信组合;若不声明,
        // 默认 ModelAuthored 会被不可信闸门强制回沙箱(macOS 上后端
        // 可用),掩盖被测机制。不可信来源的强制行为由下方 S2 专项
        // 测试覆盖。
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::UserAuthored);
        ctx
    }

    // 注:`classify_command` / `BashCommandClass` 的分类单测已随实现一起
    // 搬到 `hooks::bash_classify`。本模块只保留 BashTool 执行行为测试。

    #[tokio::test]
    async fn echo_runs_and_captures_stdout() {
        let t = BashTool::default();
        let ctx = unsandboxed_ctx(".");
        let out = t
            .execute(ctx, serde_json::json!({"cmd": "echo hello"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("hello"), "got: {text}");
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn already_cancelled_command_does_not_spawn() {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("must-not-run");
        let ctx = unsandboxed_ctx(workspace.path());
        ctx.cancel.cancel();
        let result = BashTool::default()
            .execute(
                ctx,
                serde_json::json!({"cmd": format!("touch '{}'", marker.display())}),
            )
            .await;
        assert!(matches!(result, Err(ToolError::Cancelled)), "{result:?}");
        assert!(!marker.exists());
    }

    // ── v1.4 A3:输出流式增量 ─────────────────────────────────────

    /// 有进度回调时:bash 逐行上报增量(stdout + stderr 各自成段),
    /// 且最终 ToolOutput 的完整文本语义与无回调路径一致。
    /// 注意沙箱 env 串行化(见 SANDBOX_ENV_LOCK):显式关沙箱跑纯 echo,
    /// 不与其它测试竞争 env。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bash_reports_line_deltas_via_progress_sink() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let deltas: std::sync::Arc<std::sync::Mutex<Vec<(bool, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_deltas = deltas.clone();
        let mut ctx = unsandboxed_ctx(tmp_ws());
        ctx.progress = Some(crate::tool::ProgressSink(std::sync::Arc::new(
            move |is_stderr, delta| {
                sink_deltas
                    .lock()
                    .unwrap()
                    .push((is_stderr, delta.to_string()));
            },
        )));
        // Windows 无沙箱走 cmd.exe:分号不是分隔符;>&2 语义相同。
        // 注意 cmd 经典坑:echo x 1>&2 会把 1 前的空格算进文本,须用 echo x>&2。
        let cmd = if cfg!(windows) {
            "echo line1& echo err1>&2& echo line2"
        } else {
            "echo line1; echo err1 1>&2; echo line2"
        };
        let out = BashTool::default()
            .execute(ctx, serde_json::json!({"cmd": cmd}))
            .await;
        match prior_on {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL") },
        }
        match prior_strict {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_STRICT", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_STRICT") },
        }
        let out = out.unwrap();
        let got = deltas.lock().unwrap().clone();
        let stdout_lines: Vec<&str> = got
            .iter()
            .filter(|(err, _)| !err)
            .map(|(_, d)| d.as_str())
            .collect();
        let stderr_lines: Vec<&str> = got
            .iter()
            .filter(|(err, _)| *err)
            .map(|(_, d)| d.as_str())
            .collect();
        // cmd.exe 输出 CRLF,增量断言按平台分叉而非用例门控,保留全平台覆盖。
        let (expect_stdout, expect_stderr): (Vec<&str>, Vec<&str>) = if cfg!(windows) {
            (vec!["line1\r\n", "line2\r\n"], vec!["err1\r\n"])
        } else {
            (vec!["line1\n", "line2\n"], vec!["err1\n"])
        };
        assert_eq!(stdout_lines, expect_stdout, "stdout 应按行逐段上报");
        assert_eq!(stderr_lines, expect_stderr, "stderr 应单独成段且标记");
        // 最终完整输出仍包含全部内容(增量只是预览)。
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("line1") && text.contains("line2") && text.contains("err1"));
    }

    /// 无进度回调(默认):行为与历史路径一致,零增量上报。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bash_without_sink_no_deltas_but_full_output() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let out = BashTool::default()
            .execute(
                unsandboxed_ctx(tmp_ws()),
                serde_json::json!({"cmd": "echo plain-path"}),
            )
            .await;
        match prior_on {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL") },
        }
        match prior_strict {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_STRICT", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_STRICT") },
        }
        let out = out.unwrap();
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("plain-path"));
    }

    /// review 回归:输出超过 OUTPUT_LIMIT(100KB)的命令必须正常完成
    /// 并带 0 退出码 —— 修复前捕获满后停止读管道,子进程写满 pipe 阻塞,
    /// `wait()` 挂死直到外层 timeout 误杀(表现为「大输出必然超时」)。
    /// 限时 8s:修复后毫秒级完成;若回归挂死,timeout(30s 默认)远超
    /// 本断言,必然失败。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn oversized_output_completes_without_timeout_kill() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let started = std::time::Instant::now();
        // Windows(cmd.exe)不依赖 Git for Windows 自带 seq:用 PowerShell 输出
        // 30000 行(约 200KB),同样触发管道排空路径;其余断言(8s 内 + exit 0)不变。
        let cmd = if cfg!(windows) {
            "powershell -NoProfile -Command 1..30000"
        } else {
            "seq 1 30000"
        };
        let out = BashTool::default()
            .execute(
                unsandboxed_ctx(tmp_ws()),
                serde_json::json!({"cmd": cmd, "timeout_ms": 30000}),
            )
            .await;
        match prior_on {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL") },
        }
        match prior_strict {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_STRICT", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_STRICT") },
        }
        let out = out.unwrap();
        // Windows(cmd.exe → powershell 启动)在 ARM runner 实测可到 ~10s,
        // 时间预算按平台分叉:真悬挂仍会被外层 30s timeout 击穿而失败。
        let budget = if cfg!(windows) { 25 } else { 8 };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(budget),
            "大输出命令应在 {budget}s 内完成,实际 {:?}(疑似管道排空回归)",
            started.elapsed()
        );
        assert_eq!(out.metadata.get("exit_code"), Some(&serde_json::json!(0)));
    }

    #[tokio::test]
    async fn bash_captures_exit_code_and_marks_failure() {
        // M3:成功命令 exit_code=0 + is_error=false;失败命令 exit_code=非0 + is_error=true。
        // metadata.exit_code 应被填充,供 TUI reducer 渲染 ExecResult 单元格。
        let t = BashTool::default();
        // 成功命令。
        let ok = t
            .execute(unsandboxed_ctx("."), serde_json::json!({"cmd": "true"}))
            .await
            .unwrap();
        assert_eq!(
            ok.metadata.get("exit_code"),
            Some(&serde_json::json!(0)),
            "exit 0 命令应记录 exit_code=0"
        );
        assert!(!ok.is_error, "exit 0 不应标记为 error");
        // 失败命令。
        let fail = t
            .execute(unsandboxed_ctx("."), serde_json::json!({"cmd": "false"}))
            .await
            .unwrap();
        assert_eq!(
            fail.metadata.get("exit_code"),
            Some(&serde_json::json!(1)),
            "exit 1 命令应记录 exit_code=1"
        );
        assert!(fail.is_error, "exit 1 应标记为 error");
    }

    /// 启用流式输出后,内部状态行仍须用于还原失败退出码,且不能泄露给消费者。
    #[tokio::test]
    async fn progress_sink_preserves_failure_exit_code() {
        let deltas = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured = deltas.clone();
        let mut ctx = unsandboxed_ctx(tmp_ws());
        ctx.os_sandbox = Some(false);
        ctx.progress = Some(crate::tool::ProgressSink(std::sync::Arc::new(
            move |_, delta| {
                captured.lock().unwrap().push_str(delta);
            },
        )));
        // Windows(cmd.exe)无 printf/false:>&2 语义相同,exit 1 直接以错误码
        // 退出进程(Windows 路径无 sentinel,退出码取进程状态)。
        let cmd = if cfg!(windows) {
            "echo failed>&2& exit 1"
        } else {
            "printf failed >&2; false"
        };
        let output = BashTool::default()
            .execute(ctx, serde_json::json!({"cmd": cmd}))
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(output.metadata["exit_code"], 1);
        let deltas = deltas.lock().unwrap();
        assert!(deltas.contains("failed"));
        assert!(!deltas.contains(SENTINEL_BASE));
    }

    /// 两条流都超过捕获上限时,状态行可能丢失,进程退出码仍须保留失败。
    #[tokio::test]
    async fn truncated_streams_preserve_failure_exit_code() {
        let mut ctx = unsandboxed_ctx(tmp_ws());
        ctx.os_sandbox = Some(false);
        ctx.progress = Some(crate::tool::ProgressSink(std::sync::Arc::new(|_, _| {})));
        let bytes = OUTPUT_LIMIT + 1024;
        // Windows(cmd.exe)无 head、/dev/zero 与 false:两条 PowerShell 分别向
        // stdout / stderr 写单行长串,cmd 层 1>&2 重定向,exit 1 保证失败退出码;
        // 截断元数据断言双平台一致。
        let cmd = if cfg!(windows) {
            format!(
                "powershell -NoProfile -Command Write-Output ([System.String]::new('x',{bytes}))& powershell -NoProfile -Command Write-Output ([System.String]::new('y',{bytes})) 1>&2& exit 1"
            )
        } else {
            format!("head -c {bytes} /dev/zero; head -c {bytes} /dev/zero >&2; false")
        };
        let output = BashTool::default()
            .execute(
                ctx,
                serde_json::json!({
                    "cmd": cmd
                }),
            )
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(output.metadata["exit_code"], 1);
        assert_eq!(output.metadata["stdout_bytes"], OUTPUT_LIMIT);
        assert_eq!(output.metadata["stderr_bytes"], OUTPUT_LIMIT);
    }

    #[tokio::test]
    async fn rejects_missing_cmd() {
        let t = BashTool::default();
        let err = t
            .execute(ToolContext::default(), serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    // ── 参数别名归一化(弱模型常把命令放进 command 而非 cmd) ──

    #[tokio::test]
    async fn bash_accepts_command_alias() {
        // 模型误用 `command` 而非 schema 声明的 `cmd`;归一化后应能执行。
        let t = BashTool::default();
        let out = t
            .execute(
                unsandboxed_ctx("."),
                serde_json::json!({"command": "echo via-command-alias"}),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "alias should execute");
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("via-command-alias"), "got: {text}");
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn rejects_empty_cmd() {
        // `{"cmd": ""}` / `{"cmd": "   "}` 视同缺失 —— trim 后为空。
        let t = BashTool::default();
        let err = t
            .execute(ToolContext::default(), serde_json::json!({"cmd": "   "}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn rejects_null_args() {
        // 模拟流式 JSON 解析失败退化为 Value::Null 的场景。
        let t = BashTool::default();
        let err = t
            .execute(ToolContext::default(), serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn bash_cmd_still_primary_over_command() {
        // 当 cmd 与 command 同时存在,必须用 schema 的 cmd,绝不被 command 污染
        // (防止别名归一化引入「命令注入/覆盖」回归)。
        let t = BashTool::default();
        let out = t
            .execute(
                unsandboxed_ctx("."),
                serde_json::json!({
                    "cmd": "echo from-cmd",
                    "command": "echo from-command-should-not-run"
                }),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("from-cmd"), "got: {text}");
                assert!(
                    !text.contains("should-not-run"),
                    "command alias must not override cmd: {text}"
                );
            }
            _ => panic!("expected text"),
        }
    }

    // v1.2 P0-1:沙箱集成测试。`std::env::set_var` 在 Rust 2024 是 unsafe,
    // 用模块级锁串行化避免并行测试竞态(镜像 core::config 的 pattern)。
    //
    // 持锁设计:下方三个 sandbox 测试在 `execute().await` 全程持有
    // `SANDBOX_ENV_LOCK` —— 这是**故意**的,因为 execute 内部会读
    // `ZHUYE_SANDBOX_OS_LEVEL` / `ZHUYE_SANDBOX_STRICT`,若并发测试在
    // execute 期间改写 env 会读到错误值。`std::sync::MutexGuard` 非 Send,
    // clippy `await_holding_lock` 会警告;但 `#[tokio::test]` 默认
    // current_thread runtime,guard 不跨线程,无死锁风险。故各测试加
    // `#[allow(clippy::await_holding_lock)]` 显式表达「故意全程持锁」。
    static SANDBOX_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// gap doc 核心验证用例:启用沙箱后,写系统目录(`/usr/local/...`)必须
    /// 被内核拒绝。BashTool 读 `ZHUYE_SANDBOX_OS_LEVEL=1` 激活 Seatbelt
    /// (macOS),`sandbox-exec` 限制 fs 写。命令尝试 `touch` 一个系统路径,
    /// 沙箱应让该写失败 → 文件不存在 → 输出 BLOCKED。
    ///
    /// 仅 macOS:Linux Landlock 需真实内核支持 + 测试进程不能已 restrict,
    /// 留集成测试覆盖。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 见 SANDBOX_ENV_LOCK 注释:故意全程持锁串行化 env
    async fn bash_sandbox_blocks_write_to_system_dir() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "1");
        }
        // 用唯一标记文件,测试后清理(沙箱下创建失败也无妨)。
        let marker = "/usr/local/.zhuye-bash-sandbox-test";
        let cmd =
            format!("touch {marker} 2>/dev/null; test -f {marker} && echo WROTE || echo BLOCKED");
        let t = BashTool::default();
        let ctx = unsandboxed_ctx(tmp_ws());
        let out = t
            .execute(ctx, serde_json::json!({"cmd": cmd, "timeout_ms": 15000}))
            .await
            .unwrap();
        // 还原 env(无论断言是否通过)。
        match prior {
            Some(p) => unsafe {
                std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p);
            },
            None => unsafe {
                std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL");
            },
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text.contains("BLOCKED"),
            "sandbox must block write to /usr/local; got: {text}"
        );
        // 清理(若沙箱失效误创建了文件)。
        let _ = std::fs::remove_file(marker);
    }

    /// v1.3:sandbox 关闭(显式 env)时,普通命令正常透传(向后兼容)。
    /// v1.3 起默认要求 sandbox,显式 `ZHUYE_SANDBOX_OS_LEVEL=0` 才
    /// 关闭;同时 `ZHUYE_SANDBOX_STRICT=0` 关闭严格模式可让 fail-closed
    /// 路径降级透传(本测试两条都设)。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 见 SANDBOX_ENV_LOCK 注释:故意全程持锁串行化 env
    async fn bash_sandbox_off_runs_normally() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let t = BashTool::default();
        let ctx = unsandboxed_ctx(tmp_ws());
        let out = t
            .execute(ctx, serde_json::json!({"cmd": "echo unsandboxed-ok"}))
            .await
            .unwrap();
        match prior_on {
            Some(p) => unsafe {
                std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p);
            },
            None => unsafe {
                std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL");
            },
        }
        match prior_strict {
            Some(p) => unsafe {
                std::env::set_var("ZHUYE_SANDBOX_STRICT", p);
            },
            None => unsafe {
                std::env::remove_var("ZHUYE_SANDBOX_STRICT");
            },
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("unsandboxed-ok"), "got: {text}");
    }

    /// v1.9 S2 核心不变式(bash 集成层):全局沙箱关闭(OS_LEVEL=0 +
    /// STRICT=0)+ 模型来源命令 → 闸门强制回沙箱,写系统目录仍被内核
    /// 拒绝。「运维关掉沙箱」对模型写的命令无效。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn untrusted_model_cmd_stays_sandboxed_when_global_off() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let t = BashTool::default();
        let mut ctx = unsandboxed_ctx(tmp_ws());
        // 显式模型来源(None 的默认也是 ModelAuthored,这里写明意图)。
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        let marker = "/usr/local/.zhuye-untrusted-gate-test";
        let cmd =
            format!("touch {marker} 2>/dev/null; test -f {marker} && echo WROTE || echo BLOCKED");
        let out = t
            .execute(ctx, serde_json::json!({"cmd": cmd, "timeout_ms": 15000}))
            .await
            .unwrap();
        // 还原 env(无论断言是否通过)。
        unsafe {
            match prior_on {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL"),
            }
            match prior_strict {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_STRICT", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_STRICT"),
            }
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text.contains("BLOCKED"),
            "S2: 全局沙箱关闭时模型命令必须仍被强制沙箱(写 /usr/local 应被拒);got: {text}"
        );
        let _ = std::fs::remove_file(marker);
    }

    /// v1.9 S2:显式逃生口 `ZHUYE_UNTRUSTED_ALLOW_BARE=1` 打开时,
    /// 模型命令允许裸跑 —— 闸门放行(BareByOverride)。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn untrusted_allow_bare_override_lets_model_cmd_run_bare() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        let prior_bare = std::env::var("ZHUYE_UNTRUSTED_ALLOW_BARE").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
            std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", "1");
        }
        let t = BashTool::default();
        let mut ctx = unsandboxed_ctx(tmp_ws());
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        // 裸跑下写 /tmp 内文件一定成功(与沙箱无关,证明命令真的执行了)。
        let out = t
            .execute(ctx, serde_json::json!({"cmd": "echo bare-override-ok"}))
            .await
            .unwrap();
        unsafe {
            match prior_on {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL"),
            }
            match prior_strict {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_STRICT", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_STRICT"),
            }
            match prior_bare {
                Some(p) => std::env::set_var("ZHUYE_UNTRUSTED_ALLOW_BARE", p),
                None => std::env::remove_var("ZHUYE_UNTRUSTED_ALLOW_BARE"),
            }
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("bare-override-ok"), "got: {text}");
    }

    /// v1.9 S2:用户亲笔命令(终端宿主代执行)在全局沙箱关闭时按旧
    /// 语义裸跑 —— 闸门不拦可信来源(与 `unsandboxed_ctx` 组合验证)。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn user_authored_cmd_bypasses_gate_when_global_off() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        let t = BashTool::default();
        let mut ctx = unsandboxed_ctx(tmp_ws());
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::UserAuthored);
        let out = t
            .execute(ctx, serde_json::json!({"cmd": "echo user-bare-ok"}))
            .await
            .unwrap();
        unsafe {
            match prior_on {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL"),
            }
            match prior_strict {
                Some(p) => std::env::set_var("ZHUYE_SANDBOX_STRICT", p),
                None => std::env::remove_var("ZHUYE_SANDBOX_STRICT"),
            }
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("user-bare-ok"), "got: {text}");
    }

    /// 当不可信来源命令触发 `UntrustedGate::ForceSandbox` 且上下文显式设置
    /// `allow_git_write = Some(true)`（如 `FullAccess` 回合）时，已有仓库
    /// `.git` 应可写，而 `.agents` 与工作区外系统路径仍受 Seatbelt 保护。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 见 SANDBOX_ENV_LOCK 注释:故意全程持锁串行化 env
    async fn untrusted_force_sandbox_preserves_allow_git_write() {
        // 修复原因/依据:与其他沙箱测试一致全程持 SANDBOX_ENV_LOCK —— 测试
        // 二进制并发跑时,env 保存/恢复测试正在 unsafe set/remove
        // ZHUYE_SANDBOX_OS_LEVEL 等(多线程改 env 本身是竞争面),本测试的
        // sandbox-exec spawn 若与之交错,Seatbelt 的元数据 deny 会被打穿
        // (CI macOS runner 实证:AGENTS_WROTE;单跑必过)。
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let ws = std::env::temp_dir().join(format!("zhuye-bash-force-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join(".git/refs/heads")).unwrap();
        std::fs::create_dir_all(ws.join(".agents")).unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(ws.join(".git/refs/heads/main"), "0000000\n").unwrap();

        let mut ctx = ToolContext::for_workspace(&ws);
        ctx.os_sandbox = Some(false);
        ctx.allow_git_write = Some(true);
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        let cmd = "touch .git/index.lock && (touch .agents/bad.sh) 2>/dev/null; \
                   test -f .git/index.lock && echo GIT_OK || echo GIT_FAIL; \
                   test -f .agents/bad.sh && echo AGENTS_WROTE || echo AGENTS_BLOCKED";
        let out = BashTool::default()
            .execute(ctx, serde_json::json!({"cmd": cmd, "timeout_ms": 15000}))
            .await
            .unwrap();
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("GIT_OK"), "FullAccess 放开 .git 失败: {text}");
        assert!(
            text.contains("AGENTS_BLOCKED"),
            ".agents 仍必须被保护: {text}"
        );
        assert_eq!(out.metadata["git_write_allowed"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// v1.3 fail-closed 不变式:strict + 后端不可用时 BashTool 必须
    /// 返回 `ToolError::SandboxUnavailable`,**绝不**裸执行。
    /// 在没有真实后端的环境里(如 Linux 旧内核 / 容器里
    /// `sandbox-exec` 缺失),`from_env` 返回 `NoBackend`,fail-closed
    /// 路径触发。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 见 SANDBOX_ENV_LOCK 注释:故意全程持锁串行化 env
    async fn bash_fail_closed_when_strict_and_no_backend() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            // 强制启用 sandbox + strict,模拟「默认基线」。
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "1");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "1");
        }
        let t = BashTool::default();
        let ctx = unsandboxed_ctx(tmp_ws());
        let out = t
            .execute(ctx, serde_json::json!({"cmd": "echo should-not-run"}))
            .await;
        match prior_on {
            Some(p) => unsafe {
                std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p);
            },
            None => unsafe {
                std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL");
            },
        }
        match prior_strict {
            Some(p) => unsafe {
                std::env::set_var("ZHUYE_SANDBOX_STRICT", p);
            },
            None => unsafe {
                std::env::remove_var("ZHUYE_SANDBOX_STRICT");
            },
        }
        match out {
            // 后端可用(macOS 有 sandbox-exec / Linux 有 Landlock)
            // → 命令在沙箱里跑成功。
            Ok(_) => {}
            // 后端不可用 → fail-closed 返回 SandboxUnavailable。
            Err(ToolError::SandboxUnavailable { reason }) => {
                assert!(!reason.is_empty(), "fail-closed reason must be non-empty");
            }
            // 其他错误 → 不应出现。
            Err(other) => {
                panic!("strict 模式下后端不可用应返回 SandboxUnavailable,得到: {other:?}")
            }
        }
    }

    // ── v1.7 持久 shell 状态(cwd 跨调用保留 + sentinel 剥除 + 截断落盘) ──

    /// 提取 sentinel 行的纯函数测试:rc 与含空格的 cwd 都能解析,输出
    /// 剥除后保留 `printf` 前置空行之前的原始内容。
    #[test]
    fn extract_state_parses_rc_and_cwd_with_spaces() {
        let out = b"abc\n\n__ZHUYE_STATE__ rc=2 cwd=/tmp/a b/c\n";
        let (state, cleaned) = extract_shell_state(out, "__ZHUYE_STATE__ ");
        let (rc, cwd) = state.expect("sentinel 应可解析");
        assert_eq!(rc, 2);
        assert_eq!(cwd, "/tmp/a b/c");
        assert_eq!(cleaned, b"abc\n");
    }

    /// 无 sentinel(进程被杀 / `exit` 提前退出)→ 输出原样返回。
    #[test]
    fn extract_state_absent_leaves_output_untouched() {
        let (state, cleaned) = extract_shell_state(b"plain output", "__ZHUYE_STATE__ ");
        assert!(state.is_none());
        assert_eq!(cleaned, b"plain output");
    }

    /// 用户输出里伪造 sentinel 行:取**最后一行**命中,真实 sentinel 被
    /// 剥除,伪造行保留在输出里(不影响 rc 解析)。
    #[test]
    fn extract_state_takes_last_sentinel_line() {
        let out = b"echo __ZHUYE_STATE__ rc=99 cwd=/fake\n__ZHUYE_STATE__ rc=0 cwd=/real\n";
        let (state, cleaned) = extract_shell_state(out, "__ZHUYE_STATE__ ");
        let (rc, cwd) = state.expect("应解析到真实 sentinel");
        assert_eq!(rc, 0);
        assert_eq!(cwd, "/real");
        assert!(
            String::from_utf8_lossy(&cleaned).contains("rc=99"),
            "伪造行应保留: {}",
            String::from_utf8_lossy(&cleaned)
        );
    }

    /// cwd 跨调用持久:第一次 `cd` 进子目录(metadata.cwd 更新 + 输出带
    /// `[cwd: ...]` 提示),第二次 `pwd` 直接落在该目录且不再重复提示。
    /// 仅 Unix:断言依赖 shell `pwd` 输出与 OS 路径形态一致(Git Bash
    /// 在 Windows 上输出 /c/... 形式,与 Windows 路径不可比)。
    /// Windows 的 cwd 归一化属后续移植工作。
    #[cfg(unix)]
    #[tokio::test]
    async fn cwd_persists_across_calls() {
        let dir = std::env::temp_dir().join(format!("zhuye-bash-cwd-{}-p", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = BashTool::default();
        let ctx = unsandboxed_ctx(tmp_ws());
        let out1 = tool
            .execute(
                ctx.clone(),
                serde_json::json!({"cmd": format!("cd -- {}", shell_quote(&dir))}),
            )
            .await
            .unwrap();
        assert!(!out1.is_error, "cd 应成功: {:?}", out1.content[0]);
        assert_eq!(
            out1.metadata.get("cwd"),
            Some(&serde_json::json!(dir.to_string_lossy().into_owned())),
            "metadata.cwd 应反映新目录"
        );
        let text1 = match &out1.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text1.contains(&format!("[cwd: {}]", dir.display())),
            "移动目录后应追加提示: {text1:?}"
        );

        let out2 = tool
            .execute(ctx, serde_json::json!({"cmd": "pwd"}))
            .await
            .unwrap();
        let text2 = match &out2.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text2.contains(dir.to_string_lossy().as_ref()),
            "pwd 应落在持久目录: {text2:?}"
        );
        assert!(
            !text2.contains("[cwd:"),
            "目录未变时不应重复提示: {text2:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// sentinel 行剥除:最终输出不泄漏协议行,且无尾部换行的输出(如
    /// `printf hello`)保持字节语义不变。
    /// 仅 Unix:sentinel 行的剥离依赖 cwd 形态一致(同 cwd_persists)。
    #[cfg(unix)]
    #[tokio::test]
    async fn sentinel_line_stripped_and_byte_semantics_kept() {
        let t = BashTool::default();
        let out = t
            .execute(
                unsandboxed_ctx(tmp_ws()),
                serde_json::json!({"cmd": "printf hello"}),
            )
            .await
            .unwrap();
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            !text.contains(SENTINEL_BASE),
            "sentinel 不应出现在输出中: {text:?}"
        );
        assert_eq!(text, "hello", "无尾部换行的输出应原样保留");
    }

    /// `exit N` 提前终止 shell → 无 sentinel,进程退出码兜底(= N),
    /// 持久 cwd 保持旧值不变。
    #[tokio::test]
    async fn early_exit_uses_process_exit_code() {
        let t = BashTool::default();
        let out = t
            .execute(
                unsandboxed_ctx(tmp_ws()),
                serde_json::json!({"cmd": "exit 7"}),
            )
            .await
            .unwrap();
        assert_eq!(out.metadata.get("exit_code"), Some(&serde_json::json!(7)));
        assert!(out.is_error, "非零退出码应标记 error");
    }

    /// 持久目录被删 → 状态清除、回落 workspace 根,命令正常执行不报错。
    #[tokio::test]
    async fn stale_cwd_falls_back_to_workspace() {
        let dir = std::env::temp_dir().join(format!("zhuye-bash-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = BashTool::default();
        // 用唯一 tempdir 作 workspace(目录名含 `.tmp`,Windows / Unix 的
        // `pwd` 回落断言都能匹配),不依赖硬编码 `/tmp`。
        let ws = tempfile::tempdir().unwrap();
        let ctx = unsandboxed_ctx(ws.path());
        tool.execute(
            ctx.clone(),
            serde_json::json!({"cmd": format!("cd -- {}", shell_quote(&dir))}),
        )
        .await
        .unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let out = tool
            .execute(ctx, serde_json::json!({"cmd": "pwd"}))
            .await
            .unwrap();
        assert!(!out.is_error, "回落路径应正常执行: {:?}", out.content[0]);
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("tmp"), "应回落到 workspace 根: {text:?}");
    }

    #[tokio::test]
    async fn reports_actual_discard_for_each_stream() {
        let t = BashTool::default();
        for (cmd, stdout, stderr) in [
            (
                format!("head -c {OUTPUT_LIMIT} /dev/zero | tr \"\\0\" x"),
                false,
                false,
            ),
            (
                format!("head -c {} /dev/zero | tr \"\\0\" x", OUTPUT_LIMIT + 1),
                true,
                false,
            ),
            (
                format!("head -c {} /dev/zero | tr \"\\0\" x >&2", OUTPUT_LIMIT + 1),
                false,
                true,
            ),
        ] {
            let out = t
                .execute(unsandboxed_ctx(tmp_ws()), serde_json::json!({"cmd": cmd}))
                .await
                .unwrap();
            assert_eq!(out.metadata["stdout_truncated"], stdout);
            assert_eq!(out.metadata["stderr_truncated"], stderr);
            assert_eq!(out.metadata["exit_code"], 0);
            let zhuye_protocol::ContentBlock::Text { text } = &out.content[0] else {
                panic!("缺少文本")
            };
            assert_eq!(text.contains("命令输出不完整"), stdout || stderr);
        }
    }

    /// 输出超过 OUTPUT_LIMIT → 截断;Unix 侧另把完整捕获输出落盘到
    /// workspace 的 `.zhuye/spill/` 并在输出末尾给出路径。
    /// 非 Unix 平台无可验证的私有文件创建方式(`write_spill_text` 按
    /// fail-closed 设计拒绝写出),只断言截断、断言不输出落盘路径。
    /// 修复历史缺陷:合并新增用例未按平台分叉断言,Windows CI 必挂。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn oversized_output_spilled_to_disk() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let prior_on = std::env::var("ZHUYE_SANDBOX_OS_LEVEL").ok();
        let prior_strict = std::env::var("ZHUYE_SANDBOX_STRICT").ok();
        unsafe {
            std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", "0");
            std::env::set_var("ZHUYE_SANDBOX_STRICT", "0");
        }
        // Windows(cmd.exe)不依赖 Git for Windows 自带 seq:用 PowerShell 双流,
        // & 分隔、cmd 层 1>&2 重定向,与 Unix 分号语义一致。
        let big_cmd = if cfg!(windows) {
            "powershell -NoProfile -Command 1..30000& powershell -NoProfile -Command 1..1000 1>&2"
        } else {
            "seq 1 30000; seq 1 1000 1>&2"
        };
        let out = BashTool::default()
            .execute(
                unsandboxed_ctx(tmp_ws()),
                // stdout 与 stderr 双流超限:确保合并文本必然超过
                // OUTPUT_LIMIT(stdout 单流恰好在 cap 上不会触发截断)。
                serde_json::json!({"cmd": big_cmd, "timeout_ms": 30000}),
            )
            .await;
        match prior_on {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_OS_LEVEL", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_OS_LEVEL") },
        }
        match prior_strict {
            Some(p) => unsafe { std::env::set_var("ZHUYE_SANDBOX_STRICT", p) },
            None => unsafe { std::env::remove_var("ZHUYE_SANDBOX_STRICT") },
        }
        let out = out.unwrap();
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("... [truncated]"), "应截断");
        // 落盘能力仅 Unix:断言分叉而非用例门控,保留全平台的截断覆盖。
        // 两个分支都只用跨平台 API,`cfg!` 常量折叠即可,不引入平台属性。
        if cfg!(unix) {
            let marker = "[已捕获输出已落盘: ";
            let path_str = text
                .split(marker)
                .nth(1)
                .and_then(|rest| rest.split(']').next())
                .expect("截断输出应带落盘路径");
            let bytes = std::fs::read(path_str).expect("落盘文件应存在");
            assert!(
                bytes.len() > OUTPUT_LIMIT,
                "落盘应包含完整捕获输出(>{} bytes),实际 {}",
                OUTPUT_LIMIT,
                bytes.len()
            );
            assert!(
                !String::from_utf8_lossy(&bytes).contains(SENTINEL_BASE),
                "落盘内容不应包含 sentinel 行"
            );
            // v1.11 F5:落盘必须在 **workspace 内**(`.zhuye/spill/`)—— read
            // 工具有 workspace 边界,写到 /tmp 的 spill 模型读不回(原实现
            // 的「供 read 取回」承诺形同虚设)。这里 workspace 是 /tmp,
            // 即 `/tmp/.zhuye/spill/`。
            // Windows 的 display 用反斜杠(`/tmp\.zhuye\spill\...`),
            // 按路径分量判断,不绑分隔符。
            let path = std::path::Path::new(path_str);
            let in_spill = path
                .components()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair[0].as_os_str() == ".zhuye" && pair[1].as_os_str() == "spill");
            assert!(
                in_spill,
                "spill 应落在 workspace 的 .zhuye/spill/ 下: {path_str}"
            );
            let _ = std::fs::remove_file(path_str);
        } else {
            assert!(
                !text.contains("[已捕获输出已落盘: "),
                "非 Unix 平台无私有落盘能力,不应输出落盘路径"
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn full_access_bare_bypasses_untrusted_gate_and_preserves_ssh_env() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let ws = tmp_ws();
        let prior_sock = std::env::var("SSH_AUTH_SOCK").ok();
        unsafe {
            std::env::set_var("SSH_AUTH_SOCK", "/tmp/zhuye-test-agent.sock");
        }

        let mut ctx = unsandboxed_ctx(ws.clone());
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::FullAccess);
        ctx.approval_policy = Some(zhuye_protocol::ApprovalPolicy::FullAccess);
        assert!(ctx.is_explicit_full_access_bare());

        // 若 sandbox_policy 仍锁定为 OsSandbox（如 protect_git=true 或降级策略），不得放开裸跑。
        let mut protected_ctx = ctx.clone();
        protected_ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::OsSandbox);
        assert!(!protected_ctx.is_explicit_full_access_bare());

        // Windows(cmd.exe)无 ${VAR:-missing} 语法:%VAR% 直接展开;测试已显式
        // set SSH_AUTH_SOCK,两平台断言同一目标值。
        let cmd = if cfg!(windows) {
            "echo SSH=%SSH_AUTH_SOCK%"
        } else {
            "echo \"SSH=${SSH_AUTH_SOCK:-missing}\""
        };
        let out = BashTool::default()
            .execute(ctx, serde_json::json!({"cmd": cmd}))
            .await
            .expect("FullAccess 应允许无沙箱执行并透传 SSH_AUTH_SOCK");

        unsafe {
            match prior_sock {
                Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
                None => std::env::remove_var("SSH_AUTH_SOCK"),
            }
        }
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text.contains("SSH=/tmp/zhuye-test-agent.sock"),
            "FullAccess 下应保留 SSH_AUTH_SOCK 以便 git push 认证: {text}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn protect_git_and_subagent_scope_block_full_access_bare_bypass() {
        let _g = SANDBOX_ENV_LOCK.lock().unwrap();
        let ws = tmp_ws();
        let prior_sock = std::env::var("SSH_AUTH_SOCK").ok();
        unsafe {
            std::env::set_var("SSH_AUTH_SOCK", "/tmp/zhuye-test-agent-blocked.sock");
        }

        // 1) allow_git_write == Some(false)（即 [sandbox].protect_git = true）时，
        // 即使同时传了 FullAccess 策略也不得裸执行或透传 SSH_AUTH_SOCK。
        let mut protected_git_ctx = unsandboxed_ctx(ws.clone());
        protected_git_ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        protected_git_ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::FullAccess);
        protected_git_ctx.approval_policy = Some(zhuye_protocol::ApprovalPolicy::FullAccess);
        protected_git_ctx.allow_git_write = Some(false);

        let res_git = BashTool::default()
            .execute(
                protected_git_ctx,
                serde_json::json!({"cmd": "echo \"SSH=${SSH_AUTH_SOCK:-missing}\""}),
            )
            .await;

        // 2) subagent_scope == true 时子代理不得借 FullAccess 脱离 OS 沙箱。
        let mut subagent_ctx = unsandboxed_ctx(ws);
        subagent_ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        subagent_ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::FullAccess);
        subagent_ctx.approval_policy = Some(zhuye_protocol::ApprovalPolicy::FullAccess);
        subagent_ctx.subagent_scope = true;

        let res_sub = BashTool::default()
            .execute(
                subagent_ctx,
                serde_json::json!({"cmd": "echo \"SSH=${SSH_AUTH_SOCK:-missing}\""}),
            )
            .await;

        // 修复原因/依据：先恢复环境变量再断言，避免 Windows fail-closed 或任一分支失败泄漏全局环境。
        unsafe {
            match prior_sock {
                Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
                None => std::env::remove_var("SSH_AUTH_SOCK"),
            }
        }

        let assert_blocked_or_sandboxed = |res: Result<ToolOutput, ToolError>, label: &str| {
            // 修复原因/依据：Windows 已接通 Job Object + AppContainer 隔离路径；若当前 Windows
            // 宿主不支持 AppContainer/ACL/嵌套 Job，strict 模式仍 fail-closed 返回 SandboxUnavailable，
            // 两种情形均确保绝未裸跑并剥离 SSH_AUTH_SOCK。
            if cfg!(target_os = "windows") {
                match res {
                    Err(ToolError::SandboxUnavailable { reason }) => {
                        assert!(
                            !reason.is_empty(),
                            "{label} 在 Windows strict 沙箱失败关闭时 reason 不应为空"
                        );
                    }
                    Ok(out) => {
                        let text = match &out.content[0] {
                            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
                            _ => panic!("expected text"),
                        };
                        assert!(
                            !text.contains("zhuye-test-agent-blocked.sock"),
                            "{label} 在 Windows 沙箱执行时不得泄露 SSH_AUTH_SOCK: {text}"
                        );
                    }
                    other => panic!(
                        "{label} 在 Windows strict 沙箱应隔离执行或 fail-closed，得到: {other:?}"
                    ),
                }
            } else {
                let out = res.unwrap_or_else(|e| {
                    panic!("{label} 回落强制沙箱时应执行成功且剥离 SSH_AUTH_SOCK: {e:?}")
                });
                let text = match &out.content[0] {
                    zhuye_protocol::ContentBlock::Text { text } => text.clone(),
                    _ => panic!("expected text"),
                };
                assert!(
                    text.contains("SSH=missing"),
                    "{label} 不得透传 SSH_AUTH_SOCK 或裸执行: {text}"
                );
            }
        };

        assert_blocked_or_sandboxed(res_git, "protect_git=true");
        assert_blocked_or_sandboxed(res_sub, "subagent_scope=true");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn full_access_bare_runs_cmd_exe_without_program_not_found() {
        let ws = tmp_ws();
        let mut ctx = unsandboxed_ctx(ws);
        ctx.command_origin = Some(zhuye_sandbox::CommandOrigin::ModelAuthored);
        ctx.sandbox_policy = Some(zhuye_protocol::SandboxPolicy::FullAccess);
        ctx.approval_policy = Some(zhuye_protocol::ApprovalPolicy::FullAccess);
        assert!(ctx.is_explicit_full_access_bare());

        let out = BashTool::default()
            .execute(ctx.clone(), serde_json::json!({"cmd": "echo hello"}))
            .await
            .expect("Windows FullAccess 无沙箱执行应走 cmd.exe 而非 sh");
        assert!(!out.is_error, "echo hello 不应失败: {out:?}");
        let text = match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("hello"), "输出应包含 hello: {text}");

        // 含内层双引号的命令经 raw_arg 原样透传，不应被 CRT 转义破坏。
        let quoted = BashTool::default()
            .execute(
                ctx,
                serde_json::json!({"cmd": r#"cmd /c "echo quoted_ok""#}),
            )
            .await
            .expect("含内层引号的命令应执行成功");
        assert!(!quoted.is_error, "带引号命令不应失败: {quoted:?}");
        let quoted_text = match &quoted.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            quoted_text.contains("quoted_ok"),
            "输出应包含 quoted_ok: {quoted_text}"
        );
    }
}
