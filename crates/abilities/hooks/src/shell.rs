//! v1.5 R3:`ShellHook` —— 外部命令式 hook。
//!
//! 把 hook 逻辑委托给外部进程(外部 agent 的 shell command hooks 对
//! 等物):事件序列化为 JSON 写入子进程 stdin,进程以 shell 执行;
//! 决策经 stdout JSON 回传,支持与主流 hook 生态兼容的形态:
//!
//! - `{"decision":"deny","reason":"..."}` / `"block"` → [`HookDecision::Deny`]
//! - `{"decision":"ask","reason":"..."}` → [`HookDecision::Ask`]
//! - `{"decision":"allow"}` 或空输出 / 非 JSON 输出 → [`HookDecision::Allow`]
//!   (exit 0 的普通文本输出视为信息性,不阻断;但 JSON 含未知 `action`/`decision`/`type`
//!   值时 fail-closed 返回 [`HookDecision::Deny`],避免拼写错误静默放行)
//!
//! 失败语义(fail-closed):命令超时或非零退出 → [`HookDecision::Deny`]
//! (原因取 stderr/stdout 摘要)—— 外部守卫不可用时宁可拒绝执行。
//!
//! matcher:仅对携带工具名的事件(`PreToolUse` / `PostToolUse`)生效,
//! 支持 `*` / `?` 通配与精确名(大小写不敏感);不匹配 → 直接 Allow,
//! 不启动子进程。
//!
//! ## 0.12 环境变量卫生
//!
//! 插件 hooks.json 的每条命令都会在**每次工具调用时**执行（直指可执行文件则直接拉起，
//! 其余经 `sh -c` 或 Windows `%ComSpec%` 执行），而 `plugin` 的 `install_local` 没有签名
//! —— 装插件等同于授权任意本地代码执行（目录摘要校验仅防安装后被篡改）。原实现把
//! **完整父环境**透传给 hook 子进程,于是 `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / 各类
//! `*_TOKEN` 对插件代码完全可见(对比 `BashTool` 是 `env_clear()` + 7 项白名单)。
//!
//! 现在默认剔除名称命中 secret 模式的环境变量(见 [`SECRET_ENV_PATTERNS`]);
//! 确有需要的 hook 可在 `hooks.json` 里用 `env` 显式列名放行(白名单优先
//! 于剔除)。这不是安全边界(装插件本身就等于授权执行),只是把"顺手泄露
//! 凭据"这个默认行为关掉。

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;

use crate::decision::HookDecision;
use crate::event::{HookContext, HookEvent, HookEventKind};
use crate::hook::Hook;
use crate::hook::HookError;

/// 默认命令超时(与主流 hook 生态的 60s 对齐)。
pub const DEFAULT_SHELL_HOOK_TIMEOUT: Duration = Duration::from_secs(60);

/// 环境变量名里出现这些子串(大写比较)即视为敏感,默认不传给 hook 子进程。
///
/// 0.12:覆盖常见 provider key / token / 凭据命名。故意用"包含"而非精确
/// 匹配 —— `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `GITHUB_TOKEN` /
/// `AWS_SECRET_ACCESS_KEY` / `ZHUYE_API_KEY` 都能被同一条规则挡住。
pub const SECRET_ENV_PATTERNS: &[&str] = &[
    "API_KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "_PWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "COOKIE",
    "PRIVATE_KEY",
    "ACCESS_KEY",
    "SESSION_KEY",
    "AUTH",
];

/// 判断环境变量名是否应被默认剔除。
pub fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_ENV_PATTERNS.iter().any(|p| upper.contains(p))
}

/// 判断环境变量名是否命中显式放行列表（Windows 下环境变量名大小写无关）。
fn env_key_in_allowlist(allowlist: &[String], key: &str) -> bool {
    if cfg!(windows) {
        allowlist.iter().any(|a| a.eq_ignore_ascii_case(key))
    } else {
        allowlist.iter().any(|a| a == key)
    }
}

/// 外部命令式 hook。
#[derive(Debug, Clone)]
pub struct ShellHook {
    name: String,
    kind: HookEventKind,
    matcher: Option<String>,
    command: String,
    timeout: Duration,
    /// 0.12:显式放行的环境变量名(优先于 secret 剔除)。
    env_allowlist: Vec<String>,
    /// Plugin v2:合并默认值与 `[plugins.config.<name>]` 后的 JSON 配置字符串(透传给 `ZHUYE_PLUGIN_CONFIG_JSON`)。
    plugin_config_json: Option<String>,
}

impl ShellHook {
    pub fn new(
        name: impl Into<String>,
        kind: HookEventKind,
        matcher: Option<String>,
        command: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            matcher,
            command: command.into(),
            timeout,
            env_allowlist: Vec::new(),
            plugin_config_json: None,
        }
    }

    /// Plugin v2:注入插件合并默认值与 `[plugins.config.<name>]` 后的 JSON 配置,
    /// 子进程执行时通过 `ZHUYE_PLUGIN_CONFIG_JSON` 环境变量读取。
    pub fn with_plugin_config_json(mut self, json: impl Into<String>) -> Self {
        let s = json.into();
        if !s.is_empty() {
            self.plugin_config_json = Some(s);
        }
        self
    }

    /// 0.12:设置显式放行的环境变量名(来自 hooks.json 的 `env` 段)。
    ///
    /// 白名单**优先于** secret 剔除 —— hook 作者明确要求某个变量时尊重
    /// 其意图(例如一个把结果发到内部网关的 hook 需要 `INTERNAL_API_KEY`)。
    pub fn with_env_allowlist(mut self, names: Vec<String>) -> Self {
        self.env_allowlist = names;
        self
    }

    /// 0.12:为子进程挑选要继承的环境变量。
    ///
    /// 默认剔除名称命中 [`SECRET_ENV_PATTERNS`] 的变量;`env_allowlist`
    /// 里的名字豁免（Windows 下环境变量名不区分大小写）。其余( PATH / HOME /
    /// LANG / TMPDIR 等 hook 正常干活需要的)全部保留 —— 这里不做 `BashTool`
    /// 式的正向白名单,因为 hook 的用途太杂(git / node / python 工具链都可能
    /// 被调),全砍会让合法 hook 大面积失效。
    fn sanitized_env(&self) -> Vec<(String, String)> {
        std::env::vars()
            .filter(|(k, _)| env_key_in_allowlist(&self.env_allowlist, k) || !is_secret_env_name(k))
            .collect()
    }

    /// 从 hooks.json 的事件名字符串解析事件种类(大小写不敏感，统一委托 [`HookEventKind::from_name`])。
    /// 未知事件名返回 `None`(调用方 skip + warn)。
    pub fn parse_kind(event: &str) -> Option<HookEventKind> {
        // 修复原因/依据:此前手写第二份事件名表，仅最后 4 个事件支持 snake_case，
        // 其余 12 个事件写 `pre_tool_use` / `session_start` 会被静默跳过。
        HookEventKind::from_name(event)
    }

    /// matcher 是否放行该工具名。`None` matcher = 全放行。
    ///
    /// **matcher 只约束携带工具名的事件**(PreToolUse / PostToolUse)——
    /// 与 plugin 开发文档一致。其余事件(UserPromptSubmit / Stop /
    /// SessionStart / PreCompact …)没有工具名可供匹配,matcher 对它们
    /// 无意义,不能因此跳过 hook。
    ///
    /// 修复原因:此前 `tool=None` 直接返回 false,导致 hooks.json 里写了
    /// `"matcher": "*"`(最自然的写法)的 UserPromptSubmit / Stop hook
    /// **从不执行且无任何告警**;而工具类 hook 照常工作,故障面被掩盖。
    /// live 场景 hooks_prompt_gate / hooks_stop_veto 实测暴露(deny 不
    /// 生效、Stop 否决不触发,场景只能降级为 skip)。
    fn matcher_allows(&self, tool: Option<&str>) -> bool {
        let Some(pattern) = self.matcher.as_deref() else {
            return true;
        };
        let Some(tool) = tool else {
            return true;
        };
        wildcard_match(pattern, tool)
    }

    /// 执行外部命令:事件 JSON → stdin,读 stdout/stderr,分类决策。
    async fn run_command(&self, event_json: String) -> HookDecision {
        // 修复原因/依据：插件自带二进制 hook 在 Windows 无 Git Bash 环境下硬跑 `sh -c`
        // 会直接 spawn 失败，且反斜杠路径与用户目录空格也会在 shell 展开阶段被破坏；
        // 当整条命令可唯一解析为磁盘可执行文件（含 Windows `.exe`）时直接拉起进程，
        // 仅对真正的 shell 脚本片段保留 `sh -c`（Windows 无 `sh` 时回退 `ComSpec`）。
        let mut command = if let Some(bin) = resolve_direct_executable(&self.command) {
            tokio::process::Command::new(bin)
        } else {
            build_shell_command(&self.command)
        };
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::piped())
            .kill_on_drop(true);
        // 0.12:先清空再按需注入 —— 只 `env_remove` 不够(无法覆盖未来
        // 新增的敏感变量名),`env_clear` + 正向注入才是闭合的。
        command.env_clear();
        for (k, v) in self.sanitized_env() {
            command.env(k, v);
        }
        if let Some(cfg_json) = &self.plugin_config_json {
            command.env("ZHUYE_PLUGIN_CONFIG_JSON", cfg_json);
        }

        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(hook = %self.name, error = %e, "shell hook spawn failed; deny");
                return HookDecision::Deny {
                    reason: format!("hook '{}' spawn failed: {e}", self.name),
                };
            }
        };
        #[cfg(unix)]
        let pgid = match child.id().and_then(|id| i32::try_from(id).ok()) {
            Some(id) if id > 1 => std::sync::Arc::new(std::sync::atomic::AtomicI32::new(id)),
            _ => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return HookDecision::Deny {
                    reason: format!(
                        "hook '{}' spawn failed: invalid process group id",
                        self.name
                    ),
                };
            }
        };
        #[cfg(unix)]
        struct HookProcessGroupGuard {
            pgid: std::sync::Arc<std::sync::atomic::AtomicI32>,
        }
        #[cfg(unix)]
        impl HookProcessGroupGuard {
            fn terminate(&self) {
                let raw = self.pgid.swap(0, std::sync::atomic::Ordering::AcqRel);
                if let Some(pid) = (raw > 1)
                    .then(|| rustix::process::Pid::from_raw(raw))
                    .flatten()
                {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
            }
        }
        #[cfg(unix)]
        impl Drop for HookProcessGroupGuard {
            fn drop(&mut self) {
                // 修复原因/依据：超时或 future 被取消时终止整个子进程组，防止孙进程残留；
                // 正常 wait() 回收后会立刻清零 pgid 以避免误杀复用后的 PGID。
                self.terminate();
            }
        }
        #[cfg(unix)]
        let pg_guard = HookProcessGroupGuard {
            pgid: std::sync::Arc::clone(&pgid),
        };
        let stdin_handle = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // stdin:事件 JSON(写完即关,让 `cat` 类命令能收到 EOF)。
        // review 修复:写入必须并入 timeout 作用域 —— hook 命令不读
        // stdin 且事件 JSON 超过 pipe 缓冲(约 64KB,PreToolUse 的 args
        // 可含整份文件内容)时,无保护的 `write_all` 会永久阻塞,hook
        // 脱离超时保护卡死整个引擎事件派发。
        let collect = async {
            let in_fut = async {
                if let Some(mut stdin) = stdin_handle {
                    use tokio::io::AsyncWriteExt;
                    if let Err(e) = stdin.write_all(event_json.as_bytes()).await {
                        tracing::debug!(
                            hook = %self.name,
                            error = %e,
                            "shell hook stdin write failed"
                        );
                    }
                    let _ = stdin.shutdown().await;
                }
            };
            let out_fut = async {
                let mut captured = Vec::new();
                let mut truncated = false;
                if let Some(mut s) = stdout {
                    use tokio::io::AsyncReadExt;
                    let mut chunk = [0u8; 8192];
                    const MAX_HOOK_OUT: usize = 256 * 1024;
                    while let Ok(n) = s.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        let rem = MAX_HOOK_OUT.saturating_sub(captured.len());
                        if rem > 0 {
                            let take = n.min(rem);
                            captured.extend_from_slice(&chunk[..take]);
                            if n > rem {
                                truncated = true;
                            }
                        } else {
                            truncated = true;
                        }
                    }
                }
                (String::from_utf8_lossy(&captured).into_owned(), truncated)
            };
            let err_fut = async {
                let mut captured = Vec::new();
                if let Some(mut s) = stderr {
                    use tokio::io::AsyncReadExt;
                    let mut chunk = [0u8; 8192];
                    const MAX_HOOK_ERR: usize = 64 * 1024;
                    while let Ok(n) = s.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        let rem = MAX_HOOK_ERR.saturating_sub(captured.len());
                        if rem > 0 {
                            captured.extend_from_slice(&chunk[..n.min(rem)]);
                        }
                    }
                }
                String::from_utf8_lossy(&captured).into_owned()
            };
            let ((), (out, stdout_truncated), err) = tokio::join!(in_fut, out_fut, err_fut);
            let status = child.wait().await;
            #[cfg(unix)]
            pgid.store(0, std::sync::atomic::Ordering::Release);
            (out, stdout_truncated, err, status)
        };

        let (out, stdout_truncated, err, status) =
            match tokio::time::timeout(self.timeout, collect).await {
                Ok(r) => r,
                Err(_) => {
                    // 修复原因/依据：超时先终止整个 Unix 进程组再 kill().await 回收直接子进程，避免僵尸/孤儿进程积累。
                    #[cfg(unix)]
                    pg_guard.terminate();
                    let _ = child.kill().await;
                    tracing::warn!(
                        hook = %self.name,
                        timeout_ms = self.timeout.as_millis() as u64,
                        "shell hook timed out; deny (fail-closed)"
                    );
                    return HookDecision::Deny {
                        reason: format!(
                            "hook '{}' timed out after {}ms",
                            self.name,
                            self.timeout.as_millis()
                        ),
                    };
                }
            };

        let exit_code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        if exit_code != 0 {
            let excerpt: String = {
                let mut e = if err.trim().is_empty() { out } else { err };
                // 错误摘要可能在中文字符中间达到字节上限，需退到 UTF-8 边界。
                let mut end = e.len().min(200);
                while !e.is_char_boundary(end) {
                    end -= 1;
                }
                e.truncate(end);
                e
            };
            tracing::warn!(
                hook = %self.name,
                exit_code,
                "shell hook exited non-zero; deny (fail-closed)"
            );
            return HookDecision::Deny {
                reason: format!("hook '{}' failed (exit {exit_code}): {excerpt}", self.name),
            };
        }

        // 修复原因/依据：stdout 超过采集上限被截断时可能丢失关键 deny 决策，必须 fail-closed 拒绝。
        if stdout_truncated {
            tracing::warn!(
                hook = %self.name,
                "shell hook stdout truncated; deny (fail-closed)"
            );
            return HookDecision::Deny {
                reason: format!(
                    "hook '{}' stdout exceeded capture limit and was truncated",
                    self.name
                ),
            };
        }

        // exit 0:解析 stdout JSON 决策;空 / 普通非 JSON 文本 → Allow(信息性输出)。
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return HookDecision::Allow;
        }
        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => crate::decision::parse_decision_json_value(
                &v,
                crate::decision::DecisionParseOptions {
                    hook_name: &self.name,
                    source_label: "hook",
                    strict_modify_args: false,
                    raw_fallback: Some(trimmed),
                },
            ),
            Err(e) if trimmed.starts_with('{') => {
                // 修复原因/依据：以 `{` 开头的输出表明钩子试图返回 JSON 决策，解析失败必须 fail-closed 拒绝。
                tracing::warn!(
                    hook = %self.name,
                    error = %e,
                    "shell hook stdout looks like JSON but failed to parse; deny (fail-closed)"
                );
                HookDecision::Deny {
                    reason: format!("hook '{}' returned malformed JSON decision: {e}", self.name),
                }
            }
            Err(_) => {
                tracing::debug!(
                    hook = %self.name,
                    stdout = %trimmed,
                    "shell hook stdout is not JSON; treating as informational (allow)"
                );
                HookDecision::Allow
            }
        }
    }
}

/// 若 hook 命令对应磁盘上的单个可执行路径（含路径分隔符或已存在文件/Windows `.exe`），直接返回该路径。
fn resolve_direct_executable(raw: &str) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    if !(unquoted.contains('/') || unquoted.contains('\\')) {
        return None;
    }
    let path = std::path::Path::new(unquoted);
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let exe = std::env::consts::EXE_SUFFIX;
    if !exe.is_empty() && !unquoted.ends_with(exe) {
        let with_exe = std::path::PathBuf::from(format!("{unquoted}{exe}"));
        if with_exe.is_file() {
            return Some(with_exe);
        }
    }
    None
}

/// 构造外部 shell 命令：Unix 走 `sh -c`；Windows 优先复用 `PATH` 上的 `sh`，否则回退 `%ComSpec% /D /S /C`。
pub(crate) fn build_shell_command(raw: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        if has_executable_on_path("sh") {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(raw);
            return cmd;
        }
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut cmd = tokio::process::Command::new(comspec);
        cmd.args(["/D", "/S", "/C", raw]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(raw);
        cmd
    }
}

#[cfg(windows)]
fn has_executable_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        dir.join(name).is_file()
            || (!std::env::consts::EXE_SUFFIX.is_empty()
                && dir
                    .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
                    .is_file())
    })
}

#[async_trait]
impl Hook for ShellHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "external command hook"
    }

    fn events(&self) -> &[HookEventKind] {
        std::slice::from_ref(&self.kind)
    }

    async fn handle(&self, event: &HookEvent) -> Result<HookDecision, HookError> {
        self.handle_with_context(event, None).await
    }

    async fn handle_with_context(
        &self,
        event: &HookEvent,
        context: Option<&HookContext>,
    ) -> Result<HookDecision, HookError> {
        // matcher:仅对携带工具名的三类事件(PreToolUse / PostToolUse / PostToolUseFailure)生效。
        // 修复原因/依据:此前漏匹配 PostToolUseFailure 的 tool 字段,导致配了精确工具名
        // matcher 的失败后置钩子退化为 tool=None 无条件放行,误收不相关工具的失败事件。
        let tool = match event {
            HookEvent::PreToolUse { tool, .. }
            | HookEvent::PostToolUse { tool, .. }
            | HookEvent::PostToolUseFailure { tool, .. } => Some(tool.as_str()),
            _ => None,
        };
        if !self.matcher_allows(tool) {
            return Ok(HookDecision::Allow);
        }
        let mut payload = serde_json::to_value(event)
            .map_err(|e| HookError::Other(format!("hook event serialize failed: {e}")))?;
        if let Some(context) = context
            && let Some(object) = payload.as_object_mut()
        {
            // Stop 事件本身没有 workspace；补充当前会话目录避免操作进程目录。
            object.insert("workspace".into(), serde_json::json!(context.workspace));
        }
        let json = serde_json::to_string(&payload)
            .map_err(|e| HookError::Other(format!("hook event serialize failed: {e}")))?;
        Ok(self.run_command(json).await)
    }
}

/// 极简通配匹配:`*` 任意序列、`?` 单字符,其余按字面(大小写不敏感)。
/// 供 matcher 用;避免为一个小特性引入 globset 依赖。
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    // 修复原因/依据：递归回溯在 `"a*a*a*...b"` 对长文本时呈指数级耗时，改为迭代双指针。
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pre_tool_event(tool: &str) -> HookEvent {
        serde_json::from_value(serde_json::json!({
            "kind": "pre_tool_use",
            "tool": tool,
            "args": {},
            "ctx": {
                "session_id": "00000000-0000-0000-0000-000000000000",
                "turn_id": "00000000-0000-0000-0000-000000000000",
                "workspace": "/tmp",
                "permission_mode": "auto"
            }
        }))
        .unwrap()
    }

    /// 回归:matcher 只约束工具类事件 —— UserPromptSubmit 等无工具名的
    /// 事件即使配了 matcher 也必须执行(此前被静默跳过,见
    /// [`matcher_allows`] 修复字条)。
    ///
    /// 修复字条:本用例走真 `sh` 往返(`printf ran >> marker` 落盘断言),
    /// Windows 无 `sh`(ShellHook spawn 恒败,marker 不存在,断言 NotFound
    /// panic),曾被下游 ZhuYe-CLI 的 Windows `cargo test --workspace`
    /// 判红 —— 与同文件 [`hook_subprocess_cannot_see_secret_env`] 的宽断言
    /// 不同,这条断言硬依赖 sh 语义,故按 unix 门控。
    #[cfg(unix)]
    #[tokio::test]
    async fn matcher_does_not_skip_non_tool_events() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let hook = ShellHook::new(
            "prompt-notice",
            HookEventKind::UserPromptSubmit,
            Some("*".to_string()),
            format!("printf ran >> {}", marker.display()),
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "user_prompt_submit",
            "text": "hi",
            "ctx": {
                "session_id": "00000000-0000-0000-0000-000000000000",
                "turn_id": "00000000-0000-0000-0000-000000000000",
                "workspace": "/tmp",
                "permission_mode": "auto"
            }
        }))
        .unwrap();
        let d = hook.handle(&ev).await.unwrap();
        assert!(matches!(d, HookDecision::Allow), "{d:?}");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "ran",
            "非工具事件配 matcher 也必须执行"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nonzero_hook_truncates_multibyte_error_at_character_boundary() {
        let message = format!("{}中文错误", "x".repeat(199));
        let hook = ShellHook::new(
            "fail",
            HookEventKind::Stop,
            None,
            format!("printf '%s' '{message}' >&2; exit 1"),
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let decision = hook.run_command("{}".into()).await;
        assert!(
            matches!(decision, HookDecision::Deny { reason } if reason.contains(&"x".repeat(199)))
        );
    }

    #[test]
    fn wildcard_matches_glob_and_exact() {
        assert!(wildcard_match("bash", "bash"));
        assert!(wildcard_match("BASH", "bash"), "大小写不敏感");
        assert!(wildcard_match("mcp__*", "mcp__github"));
        assert!(wildcard_match("web_*", "web_search"));
        assert!(!wildcard_match("bash", "bashx"));
        assert!(!wildcard_match("bash", "echo"));
        assert!(wildcard_match("tool?", "tools"));
        assert!(!wildcard_match("tool?", "tool"));
    }

    /// `cat`:回显 stdin(exit 0、非 JSON)→ Allow。
    #[tokio::test]
    async fn informational_output_allows() {
        let hook = ShellHook::new(
            "audit",
            HookEventKind::PreToolUse,
            None,
            "cat",
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev = pre_tool_event("bash");
        let d = hook.handle(&ev).await.unwrap();
        assert!(matches!(d, HookDecision::Allow));
    }

    /// stdout JSON deny → Deny(带 reason)。
    #[tokio::test]
    async fn json_decision_deny() {
        let hook = ShellHook::new(
            "policy",
            HookEventKind::PreToolUse,
            Some("bash".to_string()),
            "echo '{\"decision\":\"deny\",\"reason\":\"blocked by policy\"}'",
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev = pre_tool_event("bash");
        let d = hook.handle(&ev).await.unwrap();
        match d {
            HookDecision::Deny { reason } => assert_eq!(reason, "blocked by policy"),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    /// ask 决策 → Ask(交给审批门)。
    #[tokio::test]
    async fn json_decision_ask() {
        let hook = ShellHook::new(
            "guard",
            HookEventKind::PreToolUse,
            None,
            "echo '{\"decision\":\"ask\",\"reason\":\"confirm?\"}'",
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev = pre_tool_event("bash");
        assert!(matches!(
            hook.handle(&ev).await.unwrap(),
            HookDecision::Ask { .. }
        ));
    }

    /// 非零退出 → fail-closed Deny。
    #[tokio::test]
    async fn nonzero_exit_denies() {
        let hook = ShellHook::new(
            "bad",
            HookEventKind::PreToolUse,
            None,
            "echo boom >&2; exit 3",
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev = pre_tool_event("bash");
        match hook.handle(&ev).await.unwrap() {
            HookDecision::Deny { reason } => {
                assert!(reason.contains("exit 3"), "reason: {reason}");
                assert!(reason.contains("boom"), "应带 stderr 摘要: {reason}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    /// 超时 → fail-closed Deny。
    #[tokio::test]
    async fn timeout_denies() {
        let hook = ShellHook::new(
            "stuck",
            HookEventKind::PreToolUse,
            None,
            "sleep 5",
            Duration::from_millis(150),
        );
        let ev = pre_tool_event("bash");
        match hook.handle(&ev).await.unwrap() {
            HookDecision::Deny { reason } => assert!(reason.contains("timed out")),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    /// matcher 不匹配 → 不执行命令直接 Allow(命令会 deny,但没跑)。
    #[tokio::test]
    async fn matcher_mismatch_skips_command() {
        let hook = ShellHook::new(
            "only-bash",
            HookEventKind::PreToolUse,
            Some("bash".to_string()),
            "echo '{\"decision\":\"deny\"}'",
            DEFAULT_SHELL_HOOK_TIMEOUT,
        );
        let ev = pre_tool_event("read");
        assert!(matches!(
            hook.handle(&ev).await.unwrap(),
            HookDecision::Allow
        ));
    }

    /// parse_kind:事件名映射与未知名。
    #[test]
    fn parse_kind_variants() {
        assert_eq!(
            ShellHook::parse_kind("PreToolUse"),
            Some(HookEventKind::PreToolUse)
        );
        assert_eq!(
            ShellHook::parse_kind("stop"),
            Some(HookEventKind::Stop),
            "大小写不敏感"
        );
        assert_eq!(
            ShellHook::parse_kind("PostCompact"),
            Some(HookEventKind::PostCompact)
        );
        assert_eq!(
            ShellHook::parse_kind("SessionEnd"),
            Some(HookEventKind::SessionEnd)
        );
        assert_eq!(
            ShellHook::parse_kind("pre_tool_use"),
            Some(HookEventKind::PreToolUse),
            "所有事件名应统一支持 snake_case"
        );
        assert_eq!(
            ShellHook::parse_kind("post_tool_use_failure"),
            Some(HookEventKind::PostToolUseFailure)
        );
        assert_eq!(
            ShellHook::parse_kind("session_start"),
            Some(HookEventKind::SessionStart)
        );
        assert_eq!(ShellHook::parse_kind("Nonsense"), None);
    }
    // ── 0.12 回归:环境变量卫生 ─────────────────────────────────────

    #[test]
    fn secret_env_names_detected() {
        for n in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
            "ZHUYE_API_KEY",
            "MY_PRIVATE_KEY",
            "SERVICE_CREDENTIALS",
            "AUTH_HEADER",
        ] {
            assert!(is_secret_env_name(n), "{n} 应被判为敏感");
        }
    }

    #[test]
    fn benign_env_names_kept() {
        for n in [
            "PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "USER", "SHELL", "TERM",
        ] {
            assert!(!is_secret_env_name(n), "{n} 不应被判为敏感");
        }
    }

    /// 核心回归(0.12):secret 变量默认不得传给 hook 子进程。
    /// 修复前 ShellHook 透传完整父环境,插件 hook 能直接读到
    /// `ANTHROPIC_API_KEY` 等(对比 BashTool 是 env_clear + 白名单)。
    #[test]
    fn sanitized_env_strips_secrets() {
        let hook = ShellHook::new(
            "t",
            HookEventKind::PreToolUse,
            None,
            "true",
            Duration::from_secs(1),
        );
        // 直接构造一个带 secret 的环境快照来验证过滤逻辑。
        let snapshot = [
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "sk-ant-secret".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_secret".to_string()),
        ];
        let allow: Vec<String> = Vec::new();
        let kept: Vec<&String> = snapshot
            .iter()
            .map(|(k, _)| k)
            .filter(|k| allow.iter().any(|a| a == *k) || !is_secret_env_name(k))
            .collect();
        assert!(kept.iter().any(|k| k.as_str() == "PATH"));
        assert!(kept.iter().any(|k| k.as_str() == "HOME"));
        assert!(
            !kept.iter().any(|k| k.as_str() == "ANTHROPIC_API_KEY"),
            "secret 必须被剔除"
        );
        assert!(!kept.iter().any(|k| k.as_str() == "GITHUB_TOKEN"));
        // hook 本体可正常构造(编译期连通性检查)。
        let _ = hook;
    }

    /// 回归(0.12):`env` 白名单优先于 secret 剔除。
    #[test]
    fn env_allowlist_overrides_secret_stripping() {
        let hook = ShellHook::new(
            "t",
            HookEventKind::PreToolUse,
            None,
            "true",
            Duration::from_secs(1),
        )
        .with_env_allowlist(vec!["INTERNAL_API_KEY".into()]);
        let allow = ["INTERNAL_API_KEY".to_string()];
        let kept = |k: &str| allow.iter().any(|a| a == k) || !is_secret_env_name(k);
        assert!(kept("INTERNAL_API_KEY"), "白名单变量应保留");
        assert!(!kept("ANTHROPIC_API_KEY"), "未列入白名单的 secret 仍剔除");
        let _ = hook;
    }

    /// 回归(0.12):端到端 —— hook 子进程里读不到被剔除的变量。
    /// 这条直接 spawn 一个真的 shell hook,验证 `env_clear` + 注入生效
    /// (而不是只在过滤函数层面正确)。
    #[tokio::test]
    async fn hook_subprocess_cannot_see_secret_env() {
        // 设置一个 secret 变量,让 hook 打印它。
        unsafe { std::env::set_var("ZHUYE_TEST_HOOK_SECRET", "sk-leak-me") };
        // shell 命令:把该变量原样打到 stdout。若环境未净化,stdout 会含
        // sk-leak-me,并被 Deny reason / SystemMessage 摘要带回来。
        let cmd = r#"printf '%s' "$ZHUYE_TEST_HOOK_SECRET""#;
        let hook = ShellHook::new(
            "t",
            HookEventKind::PreToolUse,
            None,
            cmd,
            Duration::from_secs(10),
        );
        let decision = hook.handle(&pre_tool_event("bash")).await;
        // 允许 / 拒绝都可能(取决于退出码),但 stdout 绝不包含 secret 值。
        let rendered = format!("{decision:?}");
        assert!(
            !rendered.contains("sk-leak-me"),
            "hook 子进程读到了应被剔除的 secret: {rendered}"
        );
        unsafe { std::env::remove_var("ZHUYE_TEST_HOOK_SECRET") };
    }

    /// 回归:`PostToolUseFailure` 携带 `ToolError::Io` 时能正常序列化并喂给子进程 stdin,
    /// 且 `matcher` 对 `PostToolUseFailure` 按工具名过滤。
    ///
    /// 修复原因/依据:本用例依赖真 `sh` 子进程(`cat > out_path`)把 stdin 落盘再反解析,
    /// Windows 无 `sh`(ShellHook spawn 恒败,out_path 不存在),按 unix 门控避免下游
    /// Windows `cargo test --workspace` 误判红(见同文件 `matcher_does_not_skip_non_tool_events`);
    /// 跨平台的 JSON 序列化与 matcher 纯逻辑由下方 `post_tool_use_failure_wire_and_matcher_cross_platform` 覆盖。
    #[cfg(unix)]
    #[tokio::test]
    async fn post_tool_use_failure_io_serializes_and_matcher_filters_by_tool() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("post-fail.json");
        let cmd = format!("cat > '{}'", out_path.display());
        let hook = ShellHook::new(
            "post_fail_read",
            HookEventKind::PostToolUseFailure,
            Some("read".into()),
            cmd,
            Duration::from_secs(10),
        );

        // 1) 工具名不匹配(`write` != `read`)→ 直接跳过,不派生子进程写文件。
        let unmatched = HookEvent::PostToolUseFailure {
            tool: "write".into(),
            error: zhuye_protocol::ToolError::Io("permission denied".into()),
            elapsed_ms: 3,
            args: None,
        };
        let d1 = hook.handle(&unmatched).await.expect("unmatched allow");
        assert!(matches!(d1, HookDecision::Allow));
        assert!(
            !out_path.exists(),
            "不匹配 matcher 的工具失败不应触发子进程"
        );

        // 2) 工具名匹配(`read`)且携带纯字符串变体 `ToolError::Io` → 正常序列化落盘。
        let matched = HookEvent::PostToolUseFailure {
            tool: "read".into(),
            error: zhuye_protocol::ToolError::Io("no such file: missing.txt".into()),
            elapsed_ms: 7,
            args: Some(serde_json::json!({"path": "missing.txt"})),
        };
        let d2 = hook.handle(&matched).await.expect("matched io serialize");
        assert!(matches!(d2, HookDecision::Allow));
        let raw = std::fs::read_to_string(&out_path).expect("stdin JSON 应写入文件");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("合法 JSON");
        assert_eq!(parsed["kind"], "post_tool_use_failure");
        assert_eq!(parsed["tool"], "read");
        assert_eq!(parsed["error"]["type"], "io");
        assert_eq!(parsed["error"]["message"], "no such file: missing.txt");
        assert_eq!(parsed["args"]["path"], "missing.txt");
    }

    /// 跨平台回归:`HookEvent::PostToolUseFailure` 携带 `ToolError::Io` / `Execution` 的
    /// JSON 序列化与 `matcher_allows` 工具名过滤在全平台(含 Windows)生效。
    #[test]
    fn post_tool_use_failure_wire_and_matcher_cross_platform() {
        let hook = ShellHook::new(
            "post_fail_read",
            HookEventKind::PostToolUseFailure,
            Some("read".into()),
            "true",
            Duration::from_secs(1),
        );
        assert!(hook.matcher_allows(Some("read")));
        assert!(!hook.matcher_allows(Some("write")));

        let ev = HookEvent::PostToolUseFailure {
            tool: "read".into(),
            error: zhuye_protocol::ToolError::Execution("exit 2".into()),
            elapsed_ms: 5,
            args: Some(serde_json::json!({"path": "a.rs"})),
        };
        let parsed = serde_json::to_value(&ev).expect("PostToolUseFailure(Execution) 应可序列化");
        assert_eq!(parsed["kind"], "post_tool_use_failure");
        assert_eq!(parsed["tool"], "read");
        assert_eq!(parsed["error"]["type"], "execution");
        assert_eq!(parsed["error"]["message"], "exit 2");
        assert_eq!(parsed["args"]["path"], "a.rs");
    }

    /// Plugin v2:验证 ShellHook 解析模型三事件、注入 `ZHUYE_PLUGIN_CONFIG_JSON` 以及解析 `switch_model` / `cooldown_credential`。
    #[tokio::test]
    async fn shell_hook_supports_model_events_config_env_and_switch_decision() {
        assert_eq!(
            ShellHook::parse_kind("before_model_call"),
            Some(HookEventKind::BeforeModelCall)
        );
        assert_eq!(
            ShellHook::parse_kind("OnModelPoolExhausted"),
            Some(HookEventKind::OnModelPoolExhausted)
        );
        assert_eq!(
            ShellHook::parse_kind("after_model_call"),
            Some(HookEventKind::AfterModelCall)
        );

        let ctx = crate::HookContext {
            session_id: zhuye_protocol::ThreadId::new(),
            turn_id: zhuye_protocol::TurnId::new(),
            workspace: std::path::PathBuf::from("/tmp"),
            permission_mode: zhuye_protocol::PermissionMode::Auto,
            approval_policy: None,
        };
        let hook = ShellHook::new(
            "ext-router",
            HookEventKind::BeforeModelCall,
            None,
            r#"cfg=$(printf '%s' "$ZHUYE_PLUGIN_CONFIG_JSON" | tr -d '"'); printf '{"decision":"switch_model","model_spec":"anthropic/claude-opus-4","effort":"high","reason":"cfg=%s"}' "$cfg""#,
            Duration::from_secs(5),
        )
        .with_plugin_config_json(r#"{"tier":"flagship"}"#);

        let decision = hook
            .handle(&HookEvent::BeforeModelCall {
                model_spec: "openai/gpt-5".into(),
                effort: zhuye_protocol::ReasoningEffortMirror::Medium,
                iteration: 0,
                prompt_chars: 120,
                last_user_text: "hello".into(),
                needs_tools: false,
                recent_failures: 0,
                visible_tools: Vec::new(),
                max_iterations: 0,
                force_final_answer: false,
                ctx: ctx.clone(),
            })
            .await
            .expect("shell hook 应执行成功");

        match decision {
            HookDecision::SwitchModel {
                model_spec,
                effort,
                reason,
            } => {
                assert_eq!(model_spec, "anthropic/claude-opus-4");
                assert_eq!(effort, Some(zhuye_protocol::ReasoningEffortMirror::High));
                assert_eq!(reason, "cfg={tier:flagship}");
            }
            other => panic!("期望 SwitchModel,实际 {other:?}"),
        }

        let cooldown_hook = ShellHook::new(
            "ext-quota",
            HookEventKind::AfterModelCall,
            None,
            r#"printf '{"decision":"cooldown_credential","provider":"openai","label":"k1","duration_ms":30000,"reason":"quota_hit","quota_notice":{"used_tokens":100,"max_tokens":100,"window_ends_secs":60}}'"#,
            Duration::from_secs(5),
        );
        let cd = cooldown_hook
            .handle(&HookEvent::AfterModelCall {
                model_spec: "openai/gpt-5".into(),
                provider: "openai".into(),
                credential_label: "k1".into(),
                usage: zhuye_protocol::TokenUsage::default(),
                truncated: false,
                has_tool_calls: false,
                elapsed_ms: 100,
                ctx,
            })
            .await
            .expect("cooldown shell hook 应执行成功");

        match cd {
            HookDecision::CooldownCredential {
                provider,
                label,
                duration_ms,
                reason,
                quota_notice,
            } => {
                assert_eq!(provider, "openai");
                assert_eq!(label, "k1");
                assert_eq!(duration_ms, 30_000);
                assert_eq!(reason, "quota_hit");
                assert_eq!(quota_notice.as_ref().map(|q| q.max_tokens), Some(100));
            }
            other => panic!("期望 CooldownCredential,实际 {other:?}"),
        }
    }

    #[test]
    fn resolve_direct_executable_handles_paths_spaces_and_ignores_shell_cmds() {
        let dir = tempfile::tempdir().unwrap();
        let space_dir = dir.path().join("dir with spaces").join("bin");
        std::fs::create_dir_all(&space_dir).unwrap();
        let exe = space_dir.join(format!("my-hook{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();

        // 不带路径分隔符的裸命令走 shell，不按可执行文件命中。
        assert!(resolve_direct_executable("cat").is_none());
        assert!(resolve_direct_executable("sleep 5").is_none());
        assert!(resolve_direct_executable("echo hi && cat").is_none());

        let raw = exe.to_string_lossy().into_owned();
        assert_eq!(
            resolve_direct_executable(&raw).as_deref(),
            Some(exe.as_path())
        );
        let quoted = format!("\"{raw}\"");
        assert_eq!(
            resolve_direct_executable(&quoted).as_deref(),
            Some(exe.as_path())
        );

        // Windows 下不写 `.exe` 也应命中同路径 `<name>.exe`
        if !std::env::consts::EXE_SUFFIX.is_empty() {
            let no_ext = space_dir.join("my-hook");
            assert_eq!(
                resolve_direct_executable(&no_ext.to_string_lossy()).as_deref(),
                Some(exe.as_path())
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_executable_runs_without_shell_even_with_spaces_in_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("Plugin Root With Spaces").join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("distill-hook");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"decision\":\"inject\",\"reason\":\"direct-ok\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let hook = ShellHook::new(
            "direct-bin",
            HookEventKind::TurnSettled,
            None,
            script.to_string_lossy().into_owned(),
            Duration::from_secs(5),
        );
        let ev: HookEvent = serde_json::from_value(serde_json::json!({
            "kind": "turn_settled",
            "turn_id": "00000000-0000-0000-0000-000000000000",
            "workspace": "/tmp",
            "tool_calls": 0,
            "summary": "ok",
            "ctx": {
                "session_id": "00000000-0000-0000-0000-000000000000",
                "turn_id": "00000000-0000-0000-0000-000000000000",
                "workspace": "/tmp",
                "permission_mode": "auto"
            }
        }))
        .unwrap();
        let d = hook.handle(&ev).await.unwrap();
        match d {
            HookDecision::InjectMessage(msg) => assert_eq!(msg.content, "direct-ok"),
            other => panic!("expected InjectMessage from direct binary, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn shell_hook_parses_extended_decision_variants() {
        let cmd = r#"cat >/dev/null; printf '{"action":"combined","decisions":[{"action":"modify_args","args":{"dry":true}},{"action":"permission_override","mode":"plan"},{"action":"filter_tools","hide":["bash"],"preserve_on_wrapup":true},{"action":"emit_event","event":{"type":"custom"}},{"action":"rewrite_tool_output","output":"redacted","metadata":{"n":1}},{"action":"schedule_next_turn","input":"resume","reason":"unfinished","emit_wake":true}]}'"#;
        let hook = ShellHook::new(
            "extended",
            HookEventKind::PreToolUse,
            None,
            cmd,
            Duration::from_secs(5),
        );
        let resolved = hook
            .handle(&pre_tool_event("read"))
            .await
            .unwrap()
            .resolve();
        assert_eq!(
            resolved.modified_args,
            Some(serde_json::json!({ "dry": true }))
        );
        assert_eq!(
            resolved.permission_override,
            Some(zhuye_protocol::PermissionMode::Plan)
        );
        assert_eq!(resolved.hidden_tools, vec!["bash"]);
        assert!(resolved.preserve_tools_on_wrapup);
        assert_eq!(
            resolved.emitted_events,
            vec![serde_json::json!({ "type": "custom" })]
        );
        assert_eq!(
            resolved.rewritten_tool_output,
            Some(("redacted".into(), Some(serde_json::json!({ "n": 1 }))))
        );
        assert_eq!(resolved.scheduled_next_turns.len(), 1);
        assert_eq!(resolved.scheduled_next_turns[0].input, "resume");
        assert!(resolved.scheduled_next_turns[0].emit_wake);
    }

    #[test]
    fn secret_env_patterns_cover_added_names() {
        for name in [
            "SESSION_COOKIE",
            "SSH_PASSPHRASE",
            "DB_PWD",
            "DB_CREDENTIALS",
        ] {
            assert!(is_secret_env_name(name), "{name} 应被判为敏感");
        }
        // 修复原因：裸子串 "PWD" 会误删 POSIX 工作目录变量，收窄为 "_PWD" 后仅过滤带前缀凭据名。
        assert!(!is_secret_env_name("PWD"));
    }

    #[tokio::test]
    async fn shell_hook_denies_malformed_json_and_truncated_stdout() {
        let bad_json = ShellHook::new(
            "bad-json",
            HookEventKind::PreToolUse,
            None,
            r#"cat >/dev/null; printf '{not-valid-json'"#,
            Duration::from_secs(5),
        );
        assert!(matches!(
            bad_json.handle(&pre_tool_event("read")).await.unwrap(),
            HookDecision::Deny { .. }
        ));

        let truncated = ShellHook::new(
            "truncated",
            HookEventKind::PreToolUse,
            None,
            r#"cat >/dev/null; printf '%0270000d' 0"#,
            Duration::from_secs(5),
        );
        assert!(matches!(
            truncated.handle(&pre_tool_event("read")).await.unwrap(),
            HookDecision::Deny { .. }
        ));
    }
}
