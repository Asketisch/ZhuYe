//! Coordinator 模式 —— 把 `task` crate 升级为多 agent 协调中枢。
//!
//! v1.1.0 Phase 4 落地。行为契约:
//! - **启用开关**:`ZHUYE_COORDINATOR_MODE` env var 或
//!   `~/.zhuye/config.toml` 的 `[coordinator] enabled = true`(config 优先)。
//! - **System prompt**:`DEFAULT_COORDINATOR_PROMPT` 嵌入二进制,
//!   可由 `[coordinator] system_prompt_path` 指向的文件覆盖。
//! - **Worker 工具白名单**:`build_worker_tool_registry` 从父 registry
//!   复制工具,排除 `INTERNAL_WORKER_TOOLS`(`TeamCreate` / `TeamDelete`
//!   / `send_message`)。
//! - **Scratchpad**:`build_scratchpad_path` 路径格式
//!   `/tmp/zhuye-<uid>/<sanitized-cwd>/<session_id>/scratchpad`,
//!   session 启动期 `mkdir -p` 建好,SessionStart hook 触发。
//!
//! ## 模块组织
//! - 本文件:CoordinatorConfig + is_coordinator_enabled + build_worker_tool_registry
//!   + build_scratchpad_path + DEFAULT_COORDINATOR_PROMPT 常量。
//! - `coordinator/coordinator_prompt.md`:默认 prompt 资产,`include_str!` 嵌入。
//!
//! ## 关键设计取舍
//! - **默认 prompt 嵌入二进制**:与 `zhuye_skills::catalog::BUILTIN_CATALOG`
//!   同语义,确保 `ZHUYE_COORDINATOR_MODE=1` 离线工作;config 路径覆盖
//!   优先于默认。
//! - **excluded 列表 hard-coded**:不暴露 config 字段改 internal tools。
//!   用户应通过 system prompt 调整 coordinator 行为,而不是绕过白名单。

use std::path::{Path, PathBuf};

use tracing::warn;

// v1.1.0 Phase 4:把 worker 工具白名单搬到 `subagent::worker_registry`
// 避免反向依赖(本 crate 已依赖 subagent)。下方 re-export 保持
// 外部 API 不变 —— 现有 `zhuye_task::coordinator::build_worker_tool_registry`
// 引用与 11 个单测无需改动。
pub use zhuye_subagent::worker_registry::{INTERNAL_WORKER_TOOLS, build_worker_tool_registry};

/// 默认 coordinator system prompt —— `include_str!` 在编译期嵌入。
pub const DEFAULT_COORDINATOR_PROMPT: &str = include_str!("coordinator/coordinator_prompt.md");

/// Worker 子 agent 的默认 role 名(`call_<role>` 中的 role)。
pub const WORKER_ROLE: &str = "worker";

/// 默认最大并行 worker 数。`ZHUYE_COORDINATOR_MAX_WORKERS` env var
/// 或 `[coordinator] max_workers` 可覆盖。
pub const DEFAULT_MAX_WORKERS: u8 = 4;

/// `max_workers` 的硬上限 —— 防御性 clamp,避免配置错值(如 255 或
/// 极端大数)让协调器一次性 spawn 过多 worker 撑爆资源。`from_env_or_config`
/// 末尾会把超界值降回 `DEFAULT_MAX_WORKERS`,保留合理范围 `[1, 32]`。
pub const MAX_WORKERS_CAP: u8 = 32;

/// 单 worker 一次最多持有的 task 数(v1.1.0 默认 1,留 v1.2 调整)。
///
/// scratchpad note 文件名上限。Worker 用 `<name>.md` 在 scratchpad 目录
/// 下记录发现/上下文,过长的文件名容易触发 fs 限制,统一压到 64 字符。
pub const MAX_NOTE_NAME_LEN: usize = 64;

/// scratchpad note 单次写入 body 上限(字节)。超出会被 `WriteNote` 工具
/// 截断并 `metadata.truncated = true`。16 KiB 与一次工具返回块大小
/// 持平,避免巨型 note 撑爆 LLM context。
pub const MAX_NOTE_BODY_BYTES: usize = 16 * 1024;

/// 校验 scratchpad note 名:只允许 kebab-case(`[a-z0-9_-]+`),
/// 长度 1..=`MAX_NOTE_NAME_LEN`。与 `validate_team_name` 字符规则一致,
/// 但允许 `-` 开头(便于命名空间)。
pub fn validate_note_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("note name cannot be empty".into());
    }
    if name.len() > MAX_NOTE_NAME_LEN {
        return Err(format!(
            "note name '{name}' exceeds {MAX_NOTE_NAME_LEN} chars"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "note name '{name}' must be kebab-case (lowercase a-z, 0-9, '-', '_')"
        ));
    }
    Ok(())
}

/// scratchpad 路径前缀的 `zhuye-{id}` 部分 —— 路径格式
/// `/tmp/zhuye-<uid>/<sanitized-cwd>/<session_id>/scratchpad`,但避免引入 `libc` / `nix` 依赖:`std` 已暴露
/// `process::id()` (PID),跨用户隔离由 `$TMPDIR` / `/tmp` 自身的
/// per-user 权限位(700 模式)保证,PID 已足够在同一用户下区分多 session。
///
/// 注:PID 在 session 生命周期内不变,但 scratchpad 路径与 `session_id`
/// (`ThreadId` UUID) 同段,不会与其它 session 串。
///
/// v1.1.0 review P2-2:旧名 `current_session_id` 与 `session_id` 参数
/// 极易混淆(一个返 PID,一个传 UUID),改名 `current_pid` 让 caller 一眼
/// 分清两段身份(`zhuye-<pid>/<sanitized>/<uuid>/scratchpad`)。
fn current_pid() -> u32 {
    std::process::id()
}

/// 检查 coordinator 模式是否启用 —— 仅看 env var。`CoordinatorConfig::from_env_or_config`
/// 综合 env + config 后才是最终决策。
pub fn is_coordinator_enabled() -> bool {
    std::env::var("ZHUYE_COORDINATOR_MODE").is_ok_and(|v| is_truthy_env_value(&v))
}

/// 严格 truthy 解析 —— 暴露 `pub(crate)` 以便 `is_coordinator_enabled` 与单测
/// 共用同一份规则。详细语义见下;`is_coordinator_enabled` 是该规则的 wrapper。
pub(crate) fn is_truthy_env_value(v: &str) -> bool {
    if v.is_empty() {
        return false;
    }
    let lower = v.to_lowercase();
    !matches!(lower.as_str(), "0" | "false" | "no" | "off")
}

/// Coordinator 模式的运行时配置 —— 由 `CoordinatorConfig::from_env_or_config`
/// 构造,`zhuye_exec` 启动时单例化。
///
/// # 字段优先级
/// 1. `[coordinator].enabled`(`None` 时回退 env var)
/// 2. `[coordinator].system_prompt_path`(`None` 时用 `DEFAULT_COORDINATOR_PROMPT`)
/// 3. `[coordinator].max_workers`(`None` 时用 env var / `DEFAULT_MAX_WORKERS`)
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    /// 启用状态 —— 由 `from_env_or_config` 决定。
    pub enabled: bool,
    /// coordinator system prompt。默认 = `DEFAULT_COORDINATOR_PROMPT`;
    /// config 提供 `system_prompt_path` 时读取该文件覆盖。
    pub system_prompt: String,
    /// worker 子 agent 默认 role(`call_<role>` 后缀)。
    pub worker_subagent_type: String,
    /// 最大并行 worker 数。
    pub max_workers: u8,
    /// scratchpad 根路径 —— 在 `bootstrap_m4` / SessionStart hook 阶段
    /// 由 `build_scratchpad_path` 算并 `mkdir -p` 建好。
    pub scratchpad_root: Option<PathBuf>,
}

impl CoordinatorConfig {
    /// 综合 env var + `ZhuyeConfig` 构造 —— config 优先,env 兜底。
    ///
    /// 规则:
    /// - `enabled`:config 显式 `Some(_)` → 用 config;否则走
    ///   `is_coordinator_enabled()`(env var)。
    /// - `system_prompt_path`:config 显式 `Some(path)` → 读文件,失败 `warn`
    ///   并回退默认。
    /// - `max_workers`:config 显式 `Some(n)` → 用 config;否则走
    ///   `ZHUYE_COORDINATOR_MAX_WORKERS` env var(数字);否则默认 4。
    pub fn from_env_or_config(cfg: &zhuye_config::CoordinatorSection) -> Self {
        let enabled = cfg.enabled.unwrap_or_else(is_coordinator_enabled);

        // system prompt:config 路径覆盖默认。v1.6:默认文案外置为
        // 提示词库 `coordinator.system` section(可按模型覆盖),
        // `DEFAULT_COORDINATOR_PROMPT`(include_str 的 md 资产)保留作
        // 库缺失时的回落 —— 两处措辞同源,修改须同步。
        let default_prompt = || {
            zhuye_prompt::library()
                .resolve("")
                .get_or("coordinator.system", DEFAULT_COORDINATOR_PROMPT)
                .to_string()
        };
        let system_prompt = if let Some(path) = cfg.system_prompt_path.as_ref() {
            match std::fs::read_to_string(path) {
                Ok(s) if !s.trim().is_empty() => {
                    tracing::info!(
                        path = %path.display(),
                        "coordinator: 使用 config 提供的 system prompt"
                    );
                    s
                }
                Ok(_) => {
                    warn!(path = %path.display(),
                        "coordinator: config system_prompt_path 指向空文件,使用默认");
                    default_prompt()
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e,
                        "coordinator: 读 system_prompt_path 失败,使用默认");
                    default_prompt()
                }
            }
        } else {
            default_prompt()
        };

        // max_workers:config > env > 默认。末尾 clamp 到 [1, MAX_WORKERS_CAP]
        // 防御极端配置值。
        let max_workers = cfg
            .max_workers
            .unwrap_or_else(|| {
                std::env::var("ZHUYE_COORDINATOR_MAX_WORKERS")
                    .ok()
                    .and_then(|s| s.parse::<u8>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(DEFAULT_MAX_WORKERS)
            })
            .clamp(1, MAX_WORKERS_CAP);

        Self {
            enabled,
            system_prompt,
            worker_subagent_type: WORKER_ROLE.to_string(),
            max_workers,
            scratchpad_root: None,
        }
    }
}

// `build_worker_tool_registry` 与 `INTERNAL_WORKER_TOOLS` 已 re-export 自
// `zhuye_subagent::worker_registry`(见文件顶部)。原因:v1.1.0 Phase 4 把
// spawn 时调用的白名单逻辑搬到 spawn 所在 crate,避免 `subagent`
// 反向依赖 `task`(后者已依赖前者)。

/// 构造 scratchpad 路径 —— 格式
/// `/tmp/zhuye-<uid>/<sanitized-cwd>/<session_id>/scratchpad`。
///
/// `cwd` 用作 namespace(同一 workspace 不同 session 共享一组 scratchpads);
/// `session_id` 是 `ThreadId` 的字符串形式(UUID v4)。
///
/// `sanitize_cwd_for_path` 把绝对路径里的 `/` 替换为 `-`,并去掉前导 `-`,
/// 保证路径扁平无嵌套。空 `session_id` 兜底 `"unknown"`。
pub fn build_scratchpad_path(cwd: &Path, session_id: &str) -> PathBuf {
    let pid = current_pid();
    let sanitized = sanitize_cwd_for_path(cwd);
    let sid = if session_id.is_empty() {
        "unknown"
    } else {
        session_id
    };
    scratchpad_base()
        .join(format!("zhuye-{pid}"))
        .join(sanitized)
        .join(sid)
        .join("scratchpad")
}

/// 把绝对 cwd 转成单段路径:去掉前导 `/` 与尾随 `/`,中间 `/` 或 `\`
/// 替换为 `-`,便于 `/tmp/zhuye-<pid>/<sanitized>/<sid>/scratchpad`
/// 形式拼接。
///
/// 例:`/Users/me/proj` → `Users-me-proj`
///     `/Users/me/proj/` → `Users-me-proj`
///     `C:\Users\me\proj` → `C:-Users-me-proj`
fn sanitize_cwd_for_path(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let trimmed = s.trim_matches(|c| c == '/' || c == '\\');
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_sep = false;
    for c in trimmed.chars() {
        if c == '/' || c == '\\' {
            if !prev_sep {
                out.push('-');
                prev_sep = true;
            }
        } else {
            out.push(c);
            prev_sep = false;
        }
    }
    out
}

/// 在 `bootstrap_m4` 阶段调:CoordinatorConfig 启用时建 scratchpad
/// 目录(sync fs 操作),失败仅 warn,不阻塞启动。
pub fn ensure_scratchpad(cfg: &CoordinatorConfig, cwd: &Path, session_id: &str) {
    if !cfg.enabled {
        return;
    }
    let path = build_scratchpad_path(cwd, session_id);
    match create_private_scratchpad(&path) {
        Ok(()) => tracing::info!(path = %path.display(), "coordinator scratchpad created"),
        Err(e) => {
            warn!(path = %path.display(), error = %e,
                "coordinator: scratchpad mkdir 失败,worker 启动时再尝试");
        }
    }
    sweep_stale_scratchpad_roots_once();
}

/// scratchpad 根目录所在的临时目录（使用系统临时目录以兼容 Windows / 自定义 TMPDIR）。
fn scratchpad_base() -> PathBuf {
    std::env::temp_dir()
}

/// 每进程只清扫一次:首个 coordinator 会话建目录时触发。
fn sweep_stale_scratchpad_roots_once() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        let removed = sweep_stale_scratchpad_roots(&scratchpad_base());
        if removed > 0 {
            tracing::info!(
                removed,
                "coordinator: 已回收退出进程遗留的 scratchpad 根目录"
            );
        }
    });
}

/// 从目录名解析 `zhuye-<pid>` 的 pid;命名不符返回 `None`。
fn scratchpad_root_pid(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("zhuye-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// 回收 `base` 下属于已退出进程的 `zhuye-<pid>` scratchpad 根目录,返回
/// 删除的数量。
///
/// 修复原因/依据:根目录按进程 pid 命名,而此前只建不删 —— 每个 agent
/// 进程(含每次 CLI 调用与测试)退出后都留下一个孤儿目录,下游实测累积
/// 312 个。在进程首次创建自己的 scratchpad 时顺手清扫,正常退出与崩溃
/// 遗留一并覆盖。
///
/// 只删除同时满足以下条件的条目:命名严格为 `zhuye-<数字>`、是真实目录
/// (不跟随符号链接,防临时目录劫持)、属主是当前用户、对应 pid 已不存活。
/// 当前进程与存活进程的根目录绝不触碰;任何一步出错都跳过该条目。
pub(crate) fn sweep_stale_scratchpad_roots(base: &Path) -> usize {
    let own_pid = current_pid();
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(pid) = scratchpad_root_pid(name) else {
            continue;
        };
        if pid == own_pid || zhuye_tools::child_process::process_is_alive(pid) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_dir() || !is_owned_by_current_user(&meta) {
            continue;
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => tracing::debug!(path = %entry.path().display(), error = %e,
                "coordinator: 回收失效 scratchpad 根目录失败"),
        }
    }
    removed
}

/// 目录属主是否为当前用户(Windows 无 POSIX 属主概念,视为满足)。
fn is_owned_by_current_user(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        zhuye_tools::child_process::current_uid() == Some(meta.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// 私有创建 scratchpad 目录层级，防止多用户共享 `/tmp/zhuye-<pid>` 被符号链接劫持或同机他用户读取。
fn create_private_scratchpad(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let pid = current_pid();
        let tmp_root = scratchpad_base().join(format!("zhuye-{pid}"));
        if let Ok(meta) = std::fs::symlink_metadata(&tmp_root) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "scratchpad 根目录为符号链接或非目录，已拒绝",
                ));
            }
            // set_permissions 仅属主(或 root)可成功；若目录已被他用户抢占会直接报 PermissionDenied。
            std::fs::set_permissions(&tmp_root, std::fs::Permissions::from_mode(0o700))?;
        } else {
            std::fs::DirBuilder::new()
                .recursive(false)
                .mode(0o700)
                .create(&tmp_root)?;
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

// ── prompt builder 钩子 ────────────────────────────────────────────────────────

/// `PromptBuilder` 的 sections 拼接 —— 由 `prompt` 暴露 `add_section`
/// 后,`exec` 在 `is_coordinator_enabled` 时调 `add_section("coordinator",
/// &cfg.system_prompt)`,追加到 `core` layer 末尾。
///
/// 这里留一个轻量 helper 暴露给 `exec` 用 —— 不动 `prompt`
/// 的内部数据结构(避免暴露锁类型)。Phase 4 不重写 `PromptBuilder`;真正的
/// 拼接发生在 `exec::bootstrap_m4` 通过
/// `prompt_builder.add_section` 实现。
pub fn build_core_with_coordinator(
    base_core: &str,
    memory: &str,
    coordinator: Option<&str>,
) -> String {
    use zhuye_prompt::LayeredPrompt;
    // 复用 `LayeredPrompt::compose_core` 的 memory 注入语义。
    let mut out = LayeredPrompt::compose_core(base_core, memory);
    if let Some(p) = coordinator
        && !p.trim().is_empty()
    {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str("## Coordinator Mode\n");
        out.push_str(p.trim());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    // ── is_coordinator_enabled(检查是否启用 coordinator)──────────────

    /// env unset → false(走纯函数模拟)。
    #[test]
    fn is_enabled_unset_is_false() {
        assert!(!_is_enabled_match(None));
    }

    /// `ZHUYE_COORDINATOR_MODE` 任意 truthy 值 → true(env var 测试)。
    ///
    /// 注:由于 `cargo test` 多线程跑,直接改 `ZHUYE_COORDINATOR_MODE`
    /// 会污染同进程其它测试。这里改为测与生产逻辑完全等价的纯函数
    /// —— 任何 `is_truthy_env_value` 接受的值,生产 `is_coordinator_enabled`
    /// 都会接受。
    #[test]
    fn is_enabled_truthy_values() {
        for v in ["1", "true", "TRUE", "yes", "on", "anything"] {
            assert!(is_truthy_env_value(v), "value '{v}' should be truthy");
        }
    }

    /// 空串 / "0" / "false" / "no" / "off" → false(env var 测试)。
    ///
    /// v1.1.0 review P2-1:旧版 "no" / "off" 被算作 truthy(只屏蔽 "0" / "false"),
    /// 用户 `ZHUYE_COORDINATOR_MODE=no` 期望关闭却开启,违反直觉。
    /// 修复后 `is_truthy_env_value` 把显式 falsy 集合扩到 {0, false, no, off}。
    #[test]
    fn is_enabled_falsy_set_values_are_false() {
        for v in ["", "0", "false", "FALSE", "no", "NO", "off", "OFF"] {
            assert!(!is_truthy_env_value(v), "value '{v}' should NOT be truthy");
        }
    }

    /// helper:不污染全局 env,与生产 `is_coordinator_enabled` 内部
    /// 逻辑 1:1 等价。返回 `Some(bool)` 模拟 env var presence。
    fn _is_enabled_match(env_value: Option<&str>) -> bool {
        env_value.is_some_and(is_truthy_env_value)
    }

    // helper:纯函数,严格 truthy 解析。
    //
    // 接受:`"1"` / `"true"` / `"yes"` / `"on"`(大小写不敏感)以及
    // 任意非空非显式 falsy 的字符串(向后兼容:`ZHUYE_COORDINATOR_MODE=anything`
    // 仍视为开启,保持原行为)。
    // 拒绝:`""` / `"0"` / `"false"` / `"no"` / `"off"`(大小写不敏感)。
    // 与生产 `is_coordinator_enabled` 内层表达式完全一致。

    // ── sanitize_cwd_for_path(路径清洗)─────────────────────────────

    /// 标准 unix 路径:`/Users/me/proj` → `Users-me-proj`。
    #[test]
    fn sanitize_cwd_strips_slashes() {
        assert_eq!(
            sanitize_cwd_for_path(Path::new("/Users/me/proj")),
            "Users-me-proj"
        );
    }

    /// 尾随 `/` 被去除。
    #[test]
    fn sanitize_cwd_strips_trailing_slash() {
        assert_eq!(
            sanitize_cwd_for_path(Path::new("/Users/me/proj/")),
            "Users-me-proj"
        );
    }

    /// 多级嵌套:`/a/b/c/d` → `a-b-c-d`。
    #[test]
    fn sanitize_cwd_deep_path() {
        assert_eq!(sanitize_cwd_for_path(Path::new("/a/b/c/d")), "a-b-c-d");
    }

    /// 反斜杠在 windows 形态下也转 `-`(unix 测试只跑平台无关断言)。
    #[test]
    fn sanitize_cwd_handles_backslash() {
        // 不依赖平台:仅断言 sanitize 函数本身把 `\\` 也处理掉。
        let p = if cfg!(windows) {
            PathBuf::from(r"C:\Users\me\proj")
        } else {
            PathBuf::from(r"/tmp/a\b\c")
        };
        let s = sanitize_cwd_for_path(&p);
        // 不含 `/` 或 `\`。
        assert!(!s.contains('/'), "got {s:?}");
        assert!(!s.contains('\\'), "got {s:?}");
    }

    // ── build_scratchpad_path(构造 scratchpad 路径)─────────────────

    /// scratchpad 路径格式:`/tmp/zhuye-<pid>/<sanitized>/<sid>/scratchpad`。
    #[test]
    fn scratchpad_path_format() {
        let p = build_scratchpad_path(Path::new("/Users/me/proj"), "abcd-1234");
        let expected_root = scratchpad_base().join(format!("zhuye-{}", current_pid()));
        assert!(p.starts_with(&expected_root), "got: {}", p.display());
        let s = p.to_string_lossy();
        assert!(s.contains("Users-me-proj"), "got: {s}");
        assert!(
            s.ends_with("abcd-1234/scratchpad") || s.ends_with("abcd-1234\\scratchpad"),
            "got: {s}"
        );
    }

    /// 空 session_id 兜底为 `unknown`。
    #[test]
    fn scratchpad_path_empty_session_id() {
        let p = build_scratchpad_path(Path::new("/x"), "");
        assert!(p.to_string_lossy().ends_with("/unknown/scratchpad"));
    }

    // ── sweep_stale_scratchpad_roots(回收退出进程的 scratchpad 根目录)──

    /// 远超任何系统 pid 上限的编号,保证对应进程不存在。
    #[cfg(unix)]
    const IMPOSSIBLE_PID: u32 = 99_999_999;

    /// 只回收「已退出进程」的根目录:存活进程、当前进程、命名不符的目录与
    /// 符号链接一律保留。
    ///
    /// 修复原因/依据:根目录按 pid 命名且只建不删,每个 agent 进程(含每次
    /// CLI 调用与测试)退出后留下一个孤儿目录,下游实测累积 312 个。
    #[cfg(unix)]
    #[test]
    fn sweep_removes_only_roots_of_dead_processes() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();
        // 已退出进程:连同其下的会话目录一并移除。
        let dead_root = root.join(format!("zhuye-{IMPOSSIBLE_PID}"));
        let dead_note = dead_root
            .join("Users-proj")
            .join("sid")
            .join("scratchpad")
            .join("note.md");
        std::fs::create_dir_all(dead_note.parent().unwrap()).unwrap();
        std::fs::write(&dead_note, "孤儿便笺").unwrap();
        // 存活进程:用真实子进程的 pid 代表。
        let mut live = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let live_root = root.join(format!("zhuye-{}", live.id()));
        std::fs::create_dir_all(&live_root).unwrap();
        // 当前进程。
        let own_root = root.join(format!("zhuye-{}", std::process::id()));
        std::fs::create_dir_all(&own_root).unwrap();
        // 命名不符的目录,以及指向真实目录的符号链接。
        for name in ["zhuye-abc", "zhuye-", "zhuye-12x", "other-1"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let link_target = root.join("link-target");
        std::fs::create_dir_all(&link_target).unwrap();
        std::os::unix::fs::symlink(&link_target, root.join("zhuye-99999998")).unwrap();

        let removed = sweep_stale_scratchpad_roots(root);
        let _ = live.kill();
        let _ = live.wait();

        assert_eq!(removed, 1, "只应回收已退出进程的根目录");
        assert!(!dead_root.exists(), "已退出进程的根目录必须被回收");
        assert!(live_root.exists(), "存活进程的根目录不得触碰");
        assert!(own_root.exists(), "当前进程的根目录不得触碰");
        for name in ["zhuye-abc", "zhuye-", "zhuye-12x", "other-1"] {
            assert!(root.join(name).exists(), "命名不符的目录不得触碰: {name}");
        }
        assert!(link_target.exists(), "符号链接的目标目录不得被删除");
        assert!(
            std::fs::symlink_metadata(root.join("zhuye-99999998"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "符号链接本身不得被跟随或删除"
        );
    }

    /// 目录名解析:仅 `zhuye-<纯数字>` 视为 scratchpad 根目录。
    #[test]
    fn scratchpad_root_pid_parses_strictly() {
        assert_eq!(scratchpad_root_pid("zhuye-123"), Some(123));
        for name in [
            "zhuye-abc",
            "zhuye-",
            "zhuye-12x",
            "zhuye- 1",
            "other-1",
            "zhuye",
        ] {
            assert_eq!(scratchpad_root_pid(name), None, "{name:?} 不应被识别");
        }
    }

    // ── INTERNAL_WORKER_TOOLS / build_worker_tool_registry 测试 ────────
    //
    // v1.1.0 Phase 4 把这两个常量 / 函数搬到 `subagent::worker_registry`,
    // 配套测试也搬过去。`task::coordinator` 顶部 re-export 保持外部
    // API 不变 —— 调用方路径无需修改。这里不再重复测试。

    // ── validate_note_name(校验 note 名)─────────────────────────────

    /// kebab-case 名字接受。
    #[test]
    fn validate_note_name_accepts_kebab() {
        assert!(validate_note_name("findings").is_ok());
        assert!(validate_note_name("with-dash").is_ok());
        assert!(validate_note_name("under_score").is_ok());
        assert!(validate_note_name("x1").is_ok());
    }

    /// 非法名字(大写 / 空格 / 点 / 超长)被拒。
    #[test]
    fn validate_note_name_rejects_invalid() {
        assert!(validate_note_name("").is_err());
        assert!(validate_note_name("BadName").is_err());
        assert!(validate_note_name("with space").is_err());
        assert!(validate_note_name("with.dot").is_err());
        assert!(validate_note_name(&"x".repeat(MAX_NOTE_NAME_LEN + 1)).is_err());
    }

    // ── max_workers clamp(上限钳制)───────────────────────────────

    /// `from_env_or_config` 把超界 `max_workers` 钳到 `[1, MAX_WORKERS_CAP]`。
    #[test]
    fn max_workers_clamped_to_safe_range() {
        use zhuye_config::CoordinatorSection;
        let cfg = CoordinatorSection {
            enabled: Some(false),
            system_prompt_path: None,
            max_workers: Some(100), // 远超 cap
        };
        let out = CoordinatorConfig::from_env_or_config(&cfg);
        assert_eq!(out.max_workers, MAX_WORKERS_CAP, "100 应被钳到 32");

        let cfg_zero = CoordinatorSection {
            enabled: Some(false),
            system_prompt_path: None,
            max_workers: Some(0), // 非法 → 钳到 1
        };
        let out = CoordinatorConfig::from_env_or_config(&cfg_zero);
        assert_eq!(out.max_workers, 1, "0 应被钳到 1");

        let cfg_normal = CoordinatorSection {
            enabled: Some(false),
            system_prompt_path: None,
            max_workers: Some(8),
        };
        let out = CoordinatorConfig::from_env_or_config(&cfg_normal);
        assert_eq!(out.max_workers, 8, "正常值不变");
    }

    // ── DEFAULT_COORDINATOR_PROMPT(默认 prompt)─────────────────────

    /// 嵌入的 prompt 含 6 个段标识。
    #[test]
    fn default_prompt_contains_all_sections() {
        for section in [
            "Your Role",
            "Your Tools",
            "Workers",
            "Task Workflow",
            "Writing Worker Prompts",
            "Scratchpad",
            "Example Session",
        ] {
            assert!(
                DEFAULT_COORDINATOR_PROMPT.contains(section),
                "missing section: {section}"
            );
        }
    }

    // ── build_core_with_coordinator(拼接 core)───────────────────────

    /// 无 coordinator 时 = `LayeredPrompt::compose_core` 的等价结果。
    #[test]
    fn core_without_coordinator_matches_base() {
        let core = build_core_with_coordinator("you are an assistant", "## Facts\n- x", None);
        assert!(core.contains("you are an assistant"));
        assert!(core.contains("## Agent Memory"));
        assert!(!core.contains("## Coordinator Mode"));
    }

    /// 加 coordinator 时 = base + `## Coordinator Mode` + body。
    #[test]
    fn core_with_coordinator_appends_section() {
        let core = build_core_with_coordinator("base", "", Some("# Coordinator\nCustom rules."));
        assert!(core.contains("base"));
        assert!(core.contains("## Coordinator Mode"));
        assert!(core.contains("# Coordinator"));
    }

    /// 空 coordinator body 时不追加 section(避免空块)。
    #[test]
    fn core_with_empty_coordinator_body_skips_section() {
        let core = build_core_with_coordinator("base", "", Some("   \n  \n"));
        assert!(!core.contains("## Coordinator Mode"));
    }
}
