//! 插件配置解析、运行模式决策（Remote / Local / Degraded）、路径探测与查询作用域注入。
//!
//! 宿主 `plugin` 在拉起插件 MCP 子进程时，通过 `ZHUYE_PLUGIN_CONFIG_JSON`
//! 透传用户在 `[plugins.config.code-search]` 中声明并经默认值合并后的配置对象，
//! 并透传 `ZHUYE_HOME`（未显式设置时由宿主解析 `zhuye_fs::data_dir()` 补全）。

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;
use url::Url;

/// 宿主注入插件配置 JSON 的环境变量名。
pub const PLUGIN_CONFIG_ENV: &str = "ZHUYE_PLUGIN_CONFIG_JSON";
/// ZhuYe 数据目录环境变量名。
pub const ZHUYE_HOME_ENV: &str = "ZHUYE_HOME";
/// 远程服务端地址环境变量（优先于通用变量）。
pub const COIDX_URL_ENV: &str = "ZHUYE_COIDX_URL";
/// 远程服务端地址兼容环境变量。
pub const COIDX_BASE_URL_ENV: &str = "COIDX_BASE_URL";
/// 远程管理令牌环境变量（只读查询无需此令牌）。
pub const COIDX_ADMIN_TOKEN_ENV: &str = "COIDX_ADMIN_TOKEN";
/// 本机 `coidx` 二进制目录覆盖环境变量。
pub const COIDX_BIN_DIR_ENV: &str = "ZHUYE_COIDX_BIN_DIR";
/// 本机索引目录覆盖环境变量。
pub const COIDX_INDEX_DIR_ENV: &str = "ZHUYE_COIDX_INDEX_DIR";
/// 默认仓库名环境变量回退。
pub const COIDX_REPO_ENV: &str = "COIDX_REPO";
/// 上游本机 MCP 服务二进制名（Windows 下自动补 `.exe` 扩展名）。
pub const UPSTREAM_MCP_BIN: &str = "coidx-mcp-server";
/// 默认单次请求超时（秒）。
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// 允许的最小/最大超时边界（秒）。
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 300;
/// 仅写主机名/IP 时的默认端口。
const DEFAULT_HTTP_PORT: u16 = 43210;

/// 插件运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PluginMode {
    /// 自动判定：已配置 `base_url` 时优先 Remote，否则探测本机二进制走 Local。
    #[default]
    Auto,
    /// 强制走远程 HTTP 接口。
    Remote,
    /// 强制走本机 `coidx-mcp-server` stdio 代理。
    Local,
}

impl PluginMode {
    /// 解析模式字符串（忽略大小写与前后空白）。
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "remote" => Ok(Self::Remote),
            "local" => Ok(Self::Local),
            other => Err(ConfigError::InvalidMode(other.to_string())),
        }
    }

    /// 转为人类可读小写标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Remote => "remote",
            Self::Local => "local",
        }
    }
}

/// 来自 `ZHUYE_PLUGIN_CONFIG_JSON` 的原始反序列化模型。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RawPluginConfig {
    pub mode: Option<String>,
    pub base_url: Option<String>,
    pub admin_token: Option<String>,
    pub default_repo: Option<String>,
    pub default_branch: Option<String>,
    pub index_dir: Option<String>,
    pub bin_dir: Option<String>,
    pub timeout_secs: Option<serde_json::Value>,
}

/// 配置校验错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ConfigError {
    #[error("无效的插件配置 JSON: {0}")]
    JsonParse(String),
    #[error("无效的运行模式 '{0}'，可选值为 auto / remote / local")]
    InvalidMode(String),
    #[error("无效的远程服务地址 '{url}': {reason}")]
    InvalidBaseUrl { url: String, reason: String },
}

/// Remote 模式就绪配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    pub base_url: String,
    pub admin_token: Option<String>,
    pub default_repo: Option<String>,
    pub default_branch: Option<String>,
    pub timeout: Duration,
}

/// 合并环境变量与默认规则后的完整配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub mode: PluginMode,
    pub base_url: Option<String>,
    pub admin_token: Option<String>,
    pub default_repo: Option<String>,
    pub default_branch: Option<String>,
    pub index_dir: PathBuf,
    pub explicit_bin_dir: Option<PathBuf>,
    pub timeout: Duration,
}

/// 进入降级态的原因，用于输出可操作的修复指引。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DegradeReason {
    /// 配置解析或校验失败（例如非法的 `mode` 或 `base_url`）。
    InvalidConfig(String),
    /// 显式指定 `mode = "remote"`，但未配置 `base_url`。
    RemoteUrlMissing,
    /// 本机模式下未找到 `coidx-mcp-server` 可执行文件。
    LocalBinaryMissing {
        explicit_bin_dir: Option<PathBuf>,
        searched: Vec<String>,
    },
    /// `auto` 模式下既未配置远程地址，也未探测到本机索引二进制。
    Unconfigured { searched: Vec<String> },
}

impl DegradeReason {
    /// 生成面向模型与用户的可操作修复文案（不含敏感凭据）。
    pub fn message(&self) -> String {
        match self {
            Self::InvalidConfig(detail) => format!(
                "code-search 插件配置错误：{detail}。请在 [plugins.config.code-search] 中修正对应配置后重载插件。"
            ),
            Self::RemoteUrlMissing => format!(
                "code-search 当前处于 mode = \"remote\"，但未配置远程地址。\
                 修复方式（任选其一）：\
                 ① 在 config.toml 的 [plugins.config.code-search] 中设置 base_url = \"http://127.0.0.1:43210\"；\
                 ② 设置环境变量 {COIDX_URL_ENV} 或 {COIDX_BASE_URL_ENV}；\
                 ③ 将 mode 改回 \"auto\" 或 \"local\" 以使用本机离线索引。"
            ),
            Self::LocalBinaryMissing {
                explicit_bin_dir,
                searched,
            } => {
                if let Some(dir) = explicit_bin_dir {
                    // 修复原因/依据：显式配置的 bin_dir 无效时直接指明目录错误，
                    // 避免静默回退到 PATH 掩盖用户的部署偏差（同 browser 口径）。
                    format!(
                        "code-search 在显式指定的 bin_dir ({}) 下未找到 {UPSTREAM_MCP_BIN}。\
                         请确认该目录包含 {UPSTREAM_MCP_BIN}，或清空 bin_dir / {COIDX_BIN_DIR_ENV}。",
                        dir.display()
                    )
                } else {
                    format!(
                        "code-search 未找到本机 {UPSTREAM_MCP_BIN} 二进制（已探测：{}）。\
                         修复方式（任选其一）：\
                         ① 运行 ./scripts/plugins/build_code_search_plugin.sh --coidx-bin-dir <coidx发布目录> 并重新安装插件；\
                         ② 将 {UPSTREAM_MCP_BIN} 所在目录写入 PATH 或设置 {COIDX_BIN_DIR_ENV}；\
                         ③ 在 [plugins.config.code-search] 配置远程服务的 base_url。",
                        searched.join(" -> ")
                    )
                }
            }
            Self::Unconfigured { searched } => format!(
                "code-search 尚未配置可用后端（既未设置远程 base_url，本机也未探测到 {UPSTREAM_MCP_BIN}；已探测：{}）。\
                 修复方式（任选其一）：\
                 ① 连接远程共享索引：在 [plugins.config.code-search] 设置 base_url = \"http://<host>:43210\"（或环境变量 {COIDX_URL_ENV}）；\
                 ② 使用本机离线索引：运行 ./scripts/plugins/build_code_search_plugin.sh --coidx-bin-dir <coidx发布目录>，或将 {UPSTREAM_MCP_BIN} 加入 PATH / 设置 {COIDX_BIN_DIR_ENV}。",
                searched.join(" -> ")
            ),
        }
    }
}

/// 运行入口最终选定的工作目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootTarget {
    Remote(RemoteConfig),
    Local {
        bin_path: PathBuf,
        index_dir: PathBuf,
        default_repo: Option<String>,
        default_branch: Option<String>,
        timeout: Duration,
    },
    Degraded(DegradeReason),
}

/// 外部环境快照，便于纯函数解析配置并在单测中免改全局进程环境。
#[derive(Debug, Clone, Default)]
pub struct EnvSnapshot {
    pub vars: BTreeMap<String, String>,
    pub self_exe: Option<PathBuf>,
    pub fallback_data_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

impl EnvSnapshot {
    /// 从当前进程采集环境变量与可执行文件上下文。
    pub fn from_process() -> Self {
        let mut vars = BTreeMap::new();
        for key in [
            PLUGIN_CONFIG_ENV,
            ZHUYE_HOME_ENV,
            COIDX_URL_ENV,
            COIDX_BASE_URL_ENV,
            COIDX_ADMIN_TOKEN_ENV,
            COIDX_BIN_DIR_ENV,
            COIDX_INDEX_DIR_ENV,
            COIDX_REPO_ENV,
            "PATH",
            "HOME",
            "USERPROFILE",
        ] {
            if let Ok(val) = std::env::var(key) {
                vars.insert(key.to_string(), val);
            }
        }
        let home_dir = vars
            .get("HOME")
            .or_else(|| vars.get("USERPROFILE"))
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        Self {
            vars,
            self_exe: std::env::current_exe().ok(),
            fallback_data_dir: zhuye_fs::data_dir(),
            home_dir,
        }
    }

    fn non_empty(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn effective_zhuye_home(&self) -> Option<PathBuf> {
        self.non_empty(ZHUYE_HOME_ENV)
            .map(PathBuf::from)
            .or_else(|| self.fallback_data_dir.clone())
    }
}

/// 便捷入口：基于进程当前环境解析启动目标。
pub fn resolve_boot_target_from_env() -> BootTarget {
    let env = EnvSnapshot::from_process();
    resolve_boot_target(&env)
}

/// 纯函数：根据环境快照与插件配置决定启动 Remote / Local / Degraded 模式。
pub fn resolve_boot_target(env: &EnvSnapshot) -> BootTarget {
    let resolved = match resolve_config(env) {
        Ok(cfg) => cfg,
        Err(err) => return BootTarget::Degraded(DegradeReason::InvalidConfig(err.to_string())),
    };

    match resolved.mode {
        PluginMode::Remote => match resolved.base_url {
            Some(base_url) => BootTarget::Remote(RemoteConfig {
                base_url,
                admin_token: resolved.admin_token,
                default_repo: resolved.default_repo,
                default_branch: resolved.default_branch,
                timeout: resolved.timeout,
            }),
            None => BootTarget::Degraded(DegradeReason::RemoteUrlMissing),
        },
        PluginMode::Local => {
            let mut searched = Vec::new();
            match locate_upstream_binary(
                resolved.explicit_bin_dir.as_deref(),
                env.self_exe.as_deref(),
                env.non_empty("PATH").map(OsStr::new),
                &mut searched,
            ) {
                Some(bin_path) => BootTarget::Local {
                    bin_path,
                    index_dir: resolved.index_dir,
                    default_repo: resolved.default_repo,
                    default_branch: resolved.default_branch,
                    timeout: resolved.timeout,
                },
                None => BootTarget::Degraded(DegradeReason::LocalBinaryMissing {
                    explicit_bin_dir: resolved.explicit_bin_dir,
                    searched,
                }),
            }
        }
        PluginMode::Auto => {
            if let Some(base_url) = resolved.base_url {
                return BootTarget::Remote(RemoteConfig {
                    base_url,
                    admin_token: resolved.admin_token,
                    default_repo: resolved.default_repo,
                    default_branch: resolved.default_branch,
                    timeout: resolved.timeout,
                });
            }
            let mut searched = Vec::new();
            if let Some(bin_path) = locate_upstream_binary(
                resolved.explicit_bin_dir.as_deref(),
                env.self_exe.as_deref(),
                env.non_empty("PATH").map(OsStr::new),
                &mut searched,
            ) {
                BootTarget::Local {
                    bin_path,
                    index_dir: resolved.index_dir,
                    default_repo: resolved.default_repo,
                    default_branch: resolved.default_branch,
                    timeout: resolved.timeout,
                }
            } else if resolved.explicit_bin_dir.is_some() {
                BootTarget::Degraded(DegradeReason::LocalBinaryMissing {
                    explicit_bin_dir: resolved.explicit_bin_dir,
                    searched,
                })
            } else {
                BootTarget::Degraded(DegradeReason::Unconfigured { searched })
            }
        }
    }
}

/// 解析并校验配置字段（仅当配置语法错误或 URL 非法时返回 `Err`）。
pub fn resolve_config(env: &EnvSnapshot) -> Result<ResolvedConfig, ConfigError> {
    let raw: RawPluginConfig = match env.non_empty(PLUGIN_CONFIG_ENV) {
        Some(json_str) => {
            serde_json::from_str(json_str).map_err(|e| ConfigError::JsonParse(e.to_string()))?
        }
        None => RawPluginConfig::default(),
    };

    let mode = match raw.mode.as_deref() {
        Some(m) => PluginMode::parse(m)?,
        None => PluginMode::Auto,
    };

    let raw_url = clean_opt(raw.base_url)
        .or_else(|| env.non_empty(COIDX_URL_ENV).map(str::to_string))
        .or_else(|| env.non_empty(COIDX_BASE_URL_ENV).map(str::to_string));
    let base_url = match raw_url {
        Some(u) => Some(validate_base_url(&u)?),
        None => None,
    };

    let admin_token = clean_opt(raw.admin_token)
        .or_else(|| env.non_empty(COIDX_ADMIN_TOKEN_ENV).map(str::to_string));

    let default_repo =
        clean_opt(raw.default_repo).or_else(|| env.non_empty(COIDX_REPO_ENV).map(str::to_string));
    let default_branch = clean_opt(raw.default_branch);

    let zhuye_home = env.effective_zhuye_home();
    let index_dir = match clean_opt(raw.index_dir)
        .or_else(|| env.non_empty(COIDX_INDEX_DIR_ENV).map(str::to_string))
    {
        Some(p) => expand_user_path(&p, zhuye_home.as_deref(), env.home_dir.as_deref()),
        None => default_index_dir(zhuye_home.as_deref(), env.home_dir.as_deref()),
    };

    let explicit_bin_dir = clean_opt(raw.bin_dir)
        .or_else(|| env.non_empty(COIDX_BIN_DIR_ENV).map(str::to_string))
        .map(|p| expand_user_path(&p, zhuye_home.as_deref(), env.home_dir.as_deref()));

    let timeout_secs = parse_timeout_secs(raw.timeout_secs.as_ref());

    Ok(ResolvedConfig {
        mode,
        base_url,
        admin_token,
        default_repo,
        default_branch,
        index_dir,
        explicit_bin_dir,
        timeout: Duration::from_secs(timeout_secs),
    })
}

fn clean_opt(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_timeout_secs(val: Option<&serde_json::Value>) -> u64 {
    let raw = match val {
        Some(v) if v.is_u64() => v.as_u64(),
        Some(v) if v.is_f64() => v.as_f64().filter(|f| *f > 0.0).map(|f| f.round() as u64),
        Some(v) if v.is_string() => v.as_str().and_then(|s| s.trim().parse::<u64>().ok()),
        _ => None,
    };
    raw.unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS)
}

fn default_index_dir(zhuye_home: Option<&Path>, home_dir: Option<&Path>) -> PathBuf {
    if let Some(base) = zhuye_home {
        return base.join("code-search").join("index");
    }
    if let Some(home) = home_dir {
        return home.join(".zhuye").join("code-search").join("index");
    }
    std::env::temp_dir().join("zhuye-code-search").join("index")
}

/// 展开用户路径中的 `$ZHUYE_HOME/`、`${ZHUYE_HOME}/` 与 `~/` 前缀。
pub fn expand_user_path(raw: &str, zhuye_home: Option<&Path>, home_dir: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    for prefix in [
        "$ZHUYE_HOME/",
        "${ZHUYE_HOME}/",
        "$ZHUYE_HOME\\",
        "${ZHUYE_HOME}\\",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && let Some(base) = zhuye_home
        {
            return base.join(rest);
        }
    }
    if (trimmed == "$ZHUYE_HOME" || trimmed == "${ZHUYE_HOME}")
        && let Some(base) = zhuye_home
    {
        return base.to_path_buf();
    }
    if trimmed == "~"
        && let Some(home) = home_dir
    {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home_dir
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// 校验并规范化远程服务 `base_url`：
/// - 允许省略 scheme 的 `host:port` 或纯 IP（默认补 `http://`，无端口补 `:43210`）；
/// - 显式 scheme 仅允许 `http` 与 `https`；
/// - 拒绝 URL 内嵌用户名/密码（防明文凭据落入日志与配置回显）。
pub fn validate_base_url(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidBaseUrl {
            url: raw.to_string(),
            reason: "地址不能为空".to_string(),
        });
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ConfigError::InvalidBaseUrl {
            url: raw.to_string(),
            reason: "不能包含空白字符".to_string(),
        });
    }
    let has_scheme = trimmed.contains("://");
    let candidate = if has_scheme {
        trimmed.to_string()
    } else if trimmed.contains(':')
        && !trimmed.starts_with('[')
        && trimmed.split(':').count() == 2
        && trimmed
            .split(':')
            .nth(1)
            .is_some_and(|p| p.chars().all(|c| c.is_ascii_digit()))
    {
        format!("http://{trimmed}")
    } else if !trimmed.contains(':') || trimmed.starts_with('[') && trimmed.ends_with(']') {
        format!("http://{trimmed}:{DEFAULT_HTTP_PORT}")
    } else {
        format!("http://{trimmed}")
    };

    let parsed = Url::parse(&candidate).map_err(|e| ConfigError::InvalidBaseUrl {
        url: raw.to_string(),
        reason: e.to_string(),
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ConfigError::InvalidBaseUrl {
            url: raw.to_string(),
            reason: format!("仅支持 http/https 协议，收到 {}", parsed.scheme()),
        });
    }
    if parsed.host_str().is_none() {
        return Err(ConfigError::InvalidBaseUrl {
            url: raw.to_string(),
            reason: "缺少主机名".to_string(),
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::InvalidBaseUrl {
            url: raw.to_string(),
            reason: "禁止在 URL 中内嵌用户名或密码，请改用 admin_token 配置".to_string(),
        });
    }

    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// 探测本机 `coidx-mcp-server` 二进制路径。
///
/// 优先级：
/// 1. 显式指定的 `explicit_bin_dir`（存在显式指定但未找到时不回退到同目录或 `PATH`）；
/// 2. 与当前 shim 同目录（`plugins/code-search/bin/<triple>/` 随插件捆绑布局）；
/// 3. `PATH` 环境变量目录列表。
pub fn locate_upstream_binary(
    explicit_bin_dir: Option<&Path>,
    self_exe: Option<&Path>,
    path_env: Option<&OsStr>,
    searched: &mut Vec<String>,
) -> Option<PathBuf> {
    let exe_suffix = if cfg!(windows) { ".exe" } else { "" };
    let bin_name = format!("{UPSTREAM_MCP_BIN}{exe_suffix}");

    if let Some(dir) = explicit_bin_dir {
        let candidate = dir.join(&bin_name);
        searched.push(candidate.display().to_string());
        return candidate.is_file().then_some(candidate);
    }

    if let Some(parent) = self_exe.and_then(Path::parent) {
        let sibling = parent.join(&bin_name);
        searched.push(sibling.display().to_string());
        if sibling.is_file() {
            return Some(sibling);
        }
    }

    if let Some(paths) = path_env {
        searched.push("PATH".to_string());
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// 判断查询文本是否已经包含指定的过滤前缀（大小写不敏感，仅匹配起始或分隔符边界）。
fn query_has_atom(query: &str, prefixes: &[&str]) -> bool {
    let lower = query.to_ascii_lowercase();
    for prefix in prefixes {
        let mut search_start = 0usize;
        while let Some(pos) = lower[search_start..].find(prefix) {
            let abs = search_start + pos;
            let at_boundary = abs == 0
                || lower.as_bytes()[abs - 1].is_ascii_whitespace()
                || matches!(lower.as_bytes()[abs - 1], b'(' | b'-');
            if at_boundary {
                return true;
            }
            search_start = abs + prefix.len();
        }
    }
    false
}

/// 按需为查询注入默认/参数指定的 `repo` 与 `branch` 过滤原子。
///
/// 修复原因/依据：Zoekt / coidx 查询语法中隐式空格（AND）优先级高于 `OR`，
/// 若直接拼接 `repo:^foo$ a OR b` 会被解析为 `(repo:^foo$ AND a) OR b`，
/// 导致 `OR` 右侧命中泄漏到全部仓库。注入任意过滤原子时用括号包裹原查询
/// `repo:^...$ (a OR b)` 即可锁定范围不漏结果。
pub fn inject_search_scope(query: &str, repo: Option<&str>, branch: Option<&str>) -> String {
    let mut filters = Vec::new();
    if let Some(r) = repo.map(str::trim).filter(|s| !s.is_empty())
        && !query_has_atom(query, &["repo:", "r:"])
    {
        filters.push(format!("repo:^{}$", regex::escape(r)));
    }
    if let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty())
        && !query_has_atom(query, &["branch:", "b:"])
    {
        filters.push(format!("branch:^{}$", regex::escape(b)));
    }
    let trimmed = query.trim();
    if filters.is_empty() {
        return trimmed.to_string();
    }
    if trimmed.is_empty() {
        return filters.join(" ");
    }
    format!("{} ({trimmed})", filters.join(" "))
}

/// 将 `sym:` 符号检索模式与可选 `lang` 组合成标准查询表达式。
pub fn format_scoped_query(
    pattern: &str,
    lang: Option<&str>,
    repo: Option<&str>,
    branch: Option<&str>,
) -> String {
    let trimmed = pattern.trim();
    let sym_atom = if query_has_atom(trimmed, &["sym:"]) {
        trimmed.to_string()
    } else if trimmed
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '(' | ')'))
    {
        let escaped = trimmed.replace('"', "\\\"");
        format!("sym:\"{escaped}\"")
    } else {
        format!("sym:{trimmed}")
    };
    let with_lang = match lang.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) if !query_has_atom(trimmed, &["lang:"]) => format!("lang:{l} {sym_atom}"),
        _ => sym_atom,
    };
    inject_search_scope(&with_lang, repo, branch)
}

/// 剥离文本中的管理令牌字面量，防止在日志或错误提示中泄露凭据。
pub fn redact_secrets(text: &str, token: Option<&str>) -> String {
    match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) => text.replace(secret, "<redacted>"),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn validate_base_url_accepts_and_normalizes_valid_urls() {
        assert_eq!(
            validate_base_url("http://127.0.0.1:43210/").unwrap(),
            "http://127.0.0.1:43210"
        );
        assert_eq!(
            validate_base_url("https://search.example.com/prefix/").unwrap(),
            "https://search.example.com/prefix"
        );
        assert_eq!(
            validate_base_url("10.0.0.8").unwrap(),
            "http://10.0.0.8:43210"
        );
        assert_eq!(
            validate_base_url("10.0.0.8:18080").unwrap(),
            "http://10.0.0.8:18080"
        );
    }

    #[test]
    fn validate_base_url_rejects_bad_schemes_and_embedded_credentials() {
        assert!(validate_base_url("file:///etc/passwd").is_err());
        assert!(validate_base_url("ftp://127.0.0.1:21").is_err());
        assert!(validate_base_url("http://alice:secret@127.0.0.1:43210").is_err());
        assert!(validate_base_url("   ").is_err());
    }

    #[test]
    fn inject_search_scope_wraps_boolean_or_query_to_preserve_precedence() {
        let q = inject_search_scope("foo OR bar", Some("org/app.v1"), Some("main"));
        assert_eq!(q, r"repo:^org/app\.v1$ branch:^main$ (foo OR bar)");

        // 查询内已显式指定 repo:/branch: 时不得重复覆盖。
        let explicit = inject_search_scope("repo:other b:dev panic", Some("org/app"), Some("main"));
        assert_eq!(explicit, "repo:other b:dev panic");

        // 单词内含子串 "error:" 不得误判为 repo 过滤原子。
        let not_repo = inject_search_scope("foo my_repo:bar", Some("org/app"), None);
        assert_eq!(not_repo, "repo:^org/app$ (foo my_repo:bar)");
    }

    #[test]
    fn resolve_boot_target_routes_remote_local_and_degraded() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe_suffix = if cfg!(windows) { ".exe" } else { "" };
        let fake_bin = bin_dir.join(format!("{UPSTREAM_MCP_BIN}{exe_suffix}"));
        std::fs::write(&fake_bin, b"#!/bin/sh\n").unwrap();

        // 1. auto 且配置 base_url -> Remote
        let mut env = EnvSnapshot::default();
        env.vars.insert(
            PLUGIN_CONFIG_ENV.into(),
            r#"{"mode":"auto","base_url":"http://127.0.0.1:43210","default_repo":"acme/repo","timeout_secs":45}"#.into(),
        );
        match resolve_boot_target(&env) {
            BootTarget::Remote(cfg) => {
                assert_eq!(cfg.base_url, "http://127.0.0.1:43210");
                assert_eq!(cfg.default_repo.as_deref(), Some("acme/repo"));
                assert_eq!(cfg.timeout, Duration::from_secs(45));
            }
            other => panic!("期望 Remote，实际 {other:?}"),
        }

        // 2. auto 无 base_url 但同目录有二进制 -> Local
        let mut env_local = EnvSnapshot {
            self_exe: Some(bin_dir.join("zhuye-code-search-server")),
            fallback_data_dir: Some(tmp.path().join("data")),
            ..Default::default()
        };
        env_local
            .vars
            .insert(PLUGIN_CONFIG_ENV.into(), r#"{"mode":"auto"}"#.into());
        match resolve_boot_target(&env_local) {
            BootTarget::Local {
                bin_path,
                index_dir,
                ..
            } => {
                assert_eq!(bin_path, fake_bin);
                assert_eq!(index_dir, tmp.path().join("data/code-search/index"));
            }
            other => panic!("期望 Local，实际 {other:?}"),
        }

        // 3. 显式 remote 缺 base_url -> RemoteUrlMissing（绝不回退 Local）
        let mut env_remote_missing = env_local.clone();
        env_remote_missing
            .vars
            .insert(PLUGIN_CONFIG_ENV.into(), r#"{"mode":"remote"}"#.into());
        assert_eq!(
            resolve_boot_target(&env_remote_missing),
            BootTarget::Degraded(DegradeReason::RemoteUrlMissing)
        );

        // 4. 显式 bin_dir 指向空目录 -> LocalBinaryMissing（绝不回退同目录）
        let mut env_bad_bin = env_local.clone();
        env_bad_bin.vars.insert(
            PLUGIN_CONFIG_ENV.into(),
            format!(
                r#"{{"mode":"local","bin_dir":"{}"}}"#,
                tmp.path().join("missing-bin").display()
            ),
        );
        assert!(matches!(
            resolve_boot_target(&env_bad_bin),
            BootTarget::Degraded(DegradeReason::LocalBinaryMissing {
                explicit_bin_dir: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn redact_secrets_hides_admin_token() {
        let out = redact_secrets("HTTP 401 token=sec-12345 failed", Some("sec-12345"));
        assert!(!out.contains("sec-12345"));
        assert!(out.contains("<redacted>"));
    }

    #[test]
    fn expand_user_path_supports_zhuye_home_and_tilde() {
        let zh = Path::new("/tmp/zhuye-home");
        let home = Path::new("/Users/tester");
        assert_eq!(
            expand_user_path("$ZHUYE_HOME/idx", Some(zh), Some(home)),
            PathBuf::from("/tmp/zhuye-home/idx")
        );
        assert_eq!(
            expand_user_path("~/code-idx", Some(zh), Some(home)),
            PathBuf::from("/Users/tester/code-idx")
        );
    }
}
