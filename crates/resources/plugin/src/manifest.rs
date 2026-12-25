//! 插件 manifest 与 marketplace manifest 的 schema 定义。
//!
//! v0 覆盖核心字段,其余字段留 v1 扩展。
//!
//! 所有字段缺省 `None` / `Default`,本 crate 未启用 `deny_unknown_fields`:
//! 顶层与嵌套对象(`userConfig`、`mcpServers`、`uiHints` 等)的未知键都会被
//! `serde` **静默丢弃**,键名错拼不会报错、只会静默失效 —— 写文档时不得把
//! 嵌套描述成 strict;排查「配置不生效」类问题时优先怀疑键名拼写。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ── 作者 / homepage / repository 等基础字段 ────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAuthor {
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRepository {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
}

// ── 依赖声明 ─────────────────────────────────────────────────────────

/// 依赖项 —— 来自 manifest 的 `dependencies: string[]`。
///
/// 支持三种字面量(参考 `schemas.ts:1348-1391`):
/// - `"plugin"` —— 在声明 marketplace 内解析
/// - `"plugin@marketplace"` —— 限定 marketplace
/// - `"plugin@mkt@^1.0"` —— 带版本后缀,**静默 strip**(phase F 才真解析)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum PluginDependency {
    Bare(String),
    Qualified { name: String, marketplace: String },
}

impl PluginDependency {
    pub fn name(&self) -> &str {
        match self {
            PluginDependency::Bare(n) => n,
            PluginDependency::Qualified { name, .. } => name,
        }
    }
}

impl std::str::FromStr for PluginDependency {
    type Err = crate::errors::PluginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // 形态: "name" / "name@marketplace" / "name@marketplace@^1.0"
        // version 后缀(以 @^ / @~ / @= / @>= / @<= 开头)被剥离。
        let s = s.trim();
        if s.is_empty() {
            return Err(crate::errors::PluginError::Validation(
                "dependency 不能为空".into(),
            ));
        }
        let parts: Vec<&str> = s.split('@').collect();
        match parts.len() {
            1 => Ok(PluginDependency::Bare(parts[0].to_string())),
            2 => {
                // review 修复:`formatter@^1.0` 这类"版本后缀"此前被误当作
                // marketplace 名,后续解析去 known.marketplaces["^1.0"] 找
                // 必然失败(DependencyCrossMarketplace)。以约束符号(^ ~ =
                // > <)开头的第二段视为版本约束,降级为 Bare(仅名字)。
                // 数字开头的段不视为约束(marketplace 合法名允许数字开头,
                // 避免 `name@1password` 被误伤)。
                if starts_with_version_constraint(parts[1]) {
                    Ok(PluginDependency::Bare(parts[0].to_string()))
                } else {
                    Ok(PluginDependency::Qualified {
                        name: parts[0].to_string(),
                        marketplace: parts[1].to_string(),
                    })
                }
            }
            3 => {
                // 中间是 marketplace,末尾是 version 约束 —— 静默 strip。
                Ok(PluginDependency::Qualified {
                    name: parts[0].to_string(),
                    marketplace: parts[1].to_string(),
                })
            }
            _ => Err(crate::errors::PluginError::Validation(format!(
                "dependency 段过多(>3): {s:?}"
            ))),
        }
    }
}

/// 判断段是否以版本约束符号开头(`^` / `~` / `=` / `>` / `<`)。
fn starts_with_version_constraint(s: &str) -> bool {
    matches!(s.chars().next(), Some('^' | '~' | '=' | '>' | '<'))
}

impl std::fmt::Display for PluginDependency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginDependency::Bare(n) => f.write_str(n),
            PluginDependency::Qualified { name, marketplace } => {
                write!(f, "{name}@{marketplace}")
            }
        }
    }
}

impl From<PluginDependency> for String {
    fn from(dep: PluginDependency) -> String {
        match dep {
            PluginDependency::Bare(n) => n,
            PluginDependency::Qualified { name, marketplace } => format!("{name}@{marketplace}"),
        }
    }
}

impl TryFrom<String> for PluginDependency {
    type Error = crate::errors::PluginError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

// ── 钩子 ────────────────────────────────────────────────────────────

/// Hook 声明来源 —— 三种形态(对齐 `schemas.ts:348-373`)。
///
/// - 字符串:指向 hooks.json 的路径
/// - 对象:内联
/// - 数组:多个声明叠加
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HookSpec {
    #[default]
    None,
    Path(String),
    Inline(serde_json::Value),
    Many(Vec<HookSpec>),
}

// ── 命令 / 代理 / 技能 ───────────────────────────────────────

/// Commands 声明(对齐 `schemas.ts:385-451`)。
///
/// 形态:`"./commands"` | `string[]` | `record<name, InlineCommand>`。
/// 我们 v0 简化版:只支持路径 / 数组路径,inline record 留 v1。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSpec {
    #[default]
    None,
    Path(String),
    Paths(Vec<String>),
    // v1: Inline(BTreeMap<String, InlineCommandDef>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentSpec {
    #[default]
    None,
    Path(String),
    Paths(Vec<String>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SkillSpec {
    #[default]
    None,
    Path(String),
    Paths(Vec<String>),
}

// ── MCP 服务器 ──────────────────────────────────────────────────────

/// 单个 MCP server 的配置 —— 不引用 `zhuye_mcp::McpServerConfig`
/// 以避免 plugin 被 mcp 拽入依赖;phase A 接入时通过 `From` 转换。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// MCP server 声明(对齐 `schemas.ts:543-572`)。
///
/// v0 支持两种:单文件路径字符串、内联 map。混合数组形式留 v1。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpServerSpec {
    #[default]
    None,
    /// 指向 `.mcp.json` 或 `.mcpb` bundle 的路径。
    Path(String),
    /// 直接内联的多个 server。
    Inline(BTreeMap<String, McpServerConfig>),
}

/// v1.x C3:单个 WASM 工具声明。`path` 相对 plugin 根(通常
/// `bin/<name>.wasm`);`description` 可选(manifest 覆盖 describe())。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmToolSpec {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 可选单次调用超时秒数覆盖（受宿主 `MAX_WASM_TOOL_TIMEOUT` 上限约束）。
    #[serde(default, alias = "timeoutSecs")]
    pub timeout_secs: Option<u64>,
}

/// WASM `@0.3.0` 提示词段落贡献器声明（`[[prompt_contributors]]`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmPromptContributorSpec {
    /// 相对插件根目录的 `.wasm` 组件路径。
    #[serde(default)]
    pub path: Option<String>,
    /// 唯一提示词段落标识（缺省时由 `<plugin>:wasm_<idx>` 派生）。
    #[serde(default, alias = "sectionId")]
    pub section_id: Option<String>,
    /// 注入位置：`frozen_header`（默认）或 `dynamic_reminder`。
    #[serde(default)]
    pub placement: Option<String>,
}

/// 插件主动申请的受控宿主权限声明（`[permissions]`；实际授权与宿主策略取交集）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPermissionsSpec {
    /// 申请通过 WASM `@0.3.0 host-http` 访问的出站域名白名单（默认空 = 不申请网络）。
    #[serde(default, alias = "networkAllowlist")]
    pub network_allowlist: Vec<String>,
    /// 是否申请使用宿主原子落盘的持久化 KV（默认 `false` = 仅会话内存 KV）。
    #[serde(default, alias = "persistKv")]
    pub persist_kv: bool,
}

impl PluginPermissionsSpec {
    pub fn is_empty(&self) -> bool {
        self.network_allowlist.is_empty() && !self.persist_kv
    }
}

// ── 用户配置 ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserConfigType {
    String,
    Number,
    Boolean,
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserConfigOption {
    pub r#type: UserConfigType,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub multiple: bool,
}

// ── 顶层 PluginManifest ─────────────────────────────────────────────

/// 解析 `author` 字段:兼容对象(`{"name": ...}`)与外部 JSON 清单里的纯字符串(`"Alice"`)。
fn deserialize_author_opt<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<PluginAuthor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AuthorOrString {
        Struct(PluginAuthor),
        Name(String),
    }

    let opt = Option::<AuthorOrString>::deserialize(deserializer)?;
    Ok(opt.map(|item| match item {
        AuthorOrString::Struct(a) => a,
        AuthorOrString::Name(name) => PluginAuthor {
            name,
            email: None,
            url: None,
        },
    }))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// 必填,kebab-case。
    pub name: String,

    #[serde(default)]
    pub version: Option<String>,

    #[serde(default)]
    pub description: Option<String>,

    #[serde(default, deserialize_with = "deserialize_author_opt")]
    pub author: Option<PluginAuthor>,

    #[serde(default)]
    pub license: Option<String>,

    #[serde(default)]
    pub homepage: Option<String>,

    #[serde(default)]
    pub repository: Option<PluginRepository>,

    #[serde(default)]
    pub keywords: Vec<String>,

    #[serde(default)]
    pub dependencies: Vec<PluginDependency>,

    #[serde(default)]
    pub hooks: HookSpec,

    #[serde(default)]
    pub commands: CommandSpec,

    #[serde(default)]
    pub agents: AgentSpec,

    #[serde(default)]
    pub skills: SkillSpec,

    /// 外部 agent 插件格式的 manifest 把 MCP 声明写成 `mcpServers`
    /// (camelCase),ZhuYe 的规范字段名是 `mcp_servers` —— 别名让两者
    /// 等价,否则插件带的 MCP server 声明被**静默丢弃**(读得懂 manifest
    /// 却用不上能力)。
    #[serde(default, alias = "mcpServers")]
    pub mcp_servers: McpServerSpec,

    /// v1.x C3:WASM 组件工具(多语言插件生态)。组件按
    /// `crates/resources/wasm/wit/` 的 `zhuye-tool` 世界实现;运行时经 wasm 进程内实例化。
    /// 旧 zhuye 对本字段静默忽略(向后兼容)。
    #[serde(default, alias = "wasmTools", skip_serializing_if = "Vec::is_empty")]
    pub wasm_tools: Vec<WasmToolSpec>,

    /// WASM `@0.3.0` 提示词段落贡献器列表（`[[prompt_contributors]]`）。
    #[serde(
        default,
        alias = "promptContributors",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub prompt_contributors: Vec<WasmPromptContributorSpec>,

    /// 插件声明申请的受控宿主权限（与宿主 `[plugins.wasm]` 配置取交集，默认拒绝）。
    #[serde(default, skip_serializing_if = "PluginPermissionsSpec::is_empty")]
    pub permissions: PluginPermissionsSpec,

    /// 启用时询问用户的配置项。**敏感字段不进 settings.json,进 OS keychain**(v1)。
    #[serde(default, alias = "userConfig")]
    pub user_config: BTreeMap<String, UserConfigOption>,

    /// 可选桌面端 UI 固定插槽提示（仅注入预定义槽位，禁止插件注入任意原始组件）。
    #[serde(default, alias = "uiHints", skip_serializing_if = "Option::is_none")]
    pub ui_hints: Option<PluginUiHints>,
}

pub use zhuye_protocol::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};

/// manifest 静态校验问题严重度（用于 `PluginManifest::validate_dir` 与 `zhuye plugin validate`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestIssueSeverity {
    Warning,
    Error,
}

/// manifest 静态校验发现的单个问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestIssue {
    pub severity: ManifestIssueSeverity,
    pub field: String,
    pub message: String,
}

impl PluginManifest {
    /// 静态严格校验插件目录的 manifest（兼容宽松反序列化，额外报告未知字段、越界路径、重复 ID 与配置默认值违规）。
    pub fn validate_dir(root: &std::path::Path) -> crate::errors::Result<Vec<ManifestIssue>> {
        let Some(manifest_path) = Self::find_in_dir(root) else {
            return Err(crate::errors::PluginError::Validation(format!(
                "未在 {} 下找到 plugin.toml 或 .claude-plugin/plugin.json",
                root.display()
            )));
        };
        let raw_text = std::fs::read_to_string(&manifest_path).map_err(|e| {
            crate::errors::PluginError::ManifestIo {
                path: manifest_path.clone(),
                source: e,
            }
        })?;
        let is_json = manifest_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        let raw_val: serde_json::Value = if is_json {
            serde_json::from_str(&raw_text).map_err(|e| {
                crate::errors::PluginError::ManifestParse {
                    path: manifest_path.clone(),
                    message: e.to_string(),
                }
            })?
        } else {
            toml::from_str(&raw_text).map_err(|e| crate::errors::PluginError::ManifestParse {
                path: manifest_path.clone(),
                message: e.to_string(),
            })?
        };
        let manifest: PluginManifest = if is_json {
            serde_json::from_str(&raw_text).map_err(|e| {
                crate::errors::PluginError::ManifestParse {
                    path: manifest_path.clone(),
                    message: e.to_string(),
                }
            })?
        } else {
            toml::from_str(&raw_text).map_err(|e| crate::errors::PluginError::ManifestParse {
                path: manifest_path.clone(),
                message: e.to_string(),
            })?
        };
        let mut issues = manifest.validate_fields(&raw_val);
        // 校验本地声明路径是否在插件根目录内且是否存在（缺失按 Warning 报告以兼容预留目录）。
        for (field, paths) in collect_declared_paths(&manifest) {
            for rel in paths {
                match crate::capabilities::resolve_within_plugin_root(root, rel, field) {
                    Ok(joined) => {
                        if !joined.exists() {
                            issues.push(ManifestIssue {
                                severity: ManifestIssueSeverity::Warning,
                                field: field.to_string(),
                                message: format!("声明路径不存在: {rel}"),
                            });
                        }
                    }
                    Err(e) => issues.push(ManifestIssue {
                        severity: ManifestIssueSeverity::Error,
                        field: field.to_string(),
                        message: e.to_string(),
                    }),
                }
            }
        }
        Ok(issues)
    }

    /// 读取原始 manifest 文件并调用 [`Self::validate_fields`] 输出非阻断告警（安装/加载期使用，
    /// 保持向后兼容同时暴露拼错的顶层键、嵌套键与默认值越界）。
    pub fn warn_issues_from_path(&self, manifest_path: &std::path::Path) {
        let Ok(raw_text) = std::fs::read_to_string(manifest_path) else {
            return;
        };
        let is_json = manifest_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let raw_val: serde_json::Value = if is_json {
            let Ok(v) = serde_json::from_str(&raw_text) else {
                return;
            };
            v
        } else {
            let Ok(v) = toml::from_str(&raw_text) else {
                return;
            };
            v
        };
        for issue in self.validate_fields(&raw_val) {
            tracing::warn!(
                path = %manifest_path.display(),
                field = %issue.field,
                severity = ?issue.severity,
                "plugin manifest 静态校验提示: {}（可运行 `zhuye plugin validate` 查看详情）",
                issue.message
            );
        }
    }

    /// 校验已解析的 manifest 字段与原始 JSON/TOML 键名（识别拼错的顶层键与嵌套键）。
    pub fn validate_fields(&self, raw_val: &serde_json::Value) -> Vec<ManifestIssue> {
        let mut issues = Vec::new();
        if self.name.trim().is_empty() {
            issues.push(ManifestIssue {
                severity: ManifestIssueSeverity::Error,
                field: "name".into(),
                message: "插件 name 不能为空".into(),
            });
        }
        const KNOWN_TOP_KEYS: &[&str] = &[
            "name",
            "version",
            "description",
            "author",
            "license",
            "homepage",
            "repository",
            "keywords",
            "dependencies",
            "hooks",
            "commands",
            "agents",
            "skills",
            "mcp_servers",
            "mcpServers",
            "wasm_tools",
            "wasmTools",
            "prompt_contributors",
            "promptContributors",
            "permissions",
            "user_config",
            "userConfig",
            "ui_hints",
            "uiHints",
        ];
        if let Some(obj) = raw_val.as_object() {
            for k in obj.keys() {
                if !KNOWN_TOP_KEYS.contains(&k.as_str()) {
                    issues.push(ManifestIssue {
                        severity: ManifestIssueSeverity::Warning,
                        field: k.clone(),
                        message: format!("未知顶层字段 '{k}'（运行期会被静默忽略，请核对拼写）"),
                    });
                }
            }
            if let Some(perms) = obj
                .get("permissions")
                .and_then(serde_json::Value::as_object)
            {
                for k in perms.keys() {
                    if !matches!(
                        k.as_str(),
                        "network_allowlist" | "networkAllowlist" | "persist_kv" | "persistKv"
                    ) {
                        issues.push(ManifestIssue {
                            severity: ManifestIssueSeverity::Warning,
                            field: format!("permissions.{k}"),
                            message: format!("未知 permissions 字段 '{k}'"),
                        });
                    }
                }
            }
            if let Some(uc) = obj
                .get("user_config")
                .or_else(|| obj.get("userConfig"))
                .and_then(serde_json::Value::as_object)
            {
                const KNOWN_UC_KEYS: &[&str] = &[
                    "type",
                    "title",
                    "description",
                    "required",
                    "default",
                    "sensitive",
                    "min",
                    "max",
                    "multiple",
                ];
                for (cfg_key, cfg_val) in uc {
                    if let Some(cfg_obj) = cfg_val.as_object() {
                        for sub in cfg_obj.keys() {
                            if !KNOWN_UC_KEYS.contains(&sub.as_str()) {
                                issues.push(ManifestIssue {
                                    severity: ManifestIssueSeverity::Warning,
                                    field: format!("user_config.{cfg_key}.{sub}"),
                                    message: format!("未知 user_config 子字段 '{sub}'"),
                                });
                            }
                        }
                    }
                }
            }
        }
        // 校验 `user_config` 默认值是否满足自身类型与数值上下限。
        if let Err(err) = crate::config_resolver::resolve_plugin_config(self, None)
            && !self.user_config.is_empty()
            && !err.contains("缺少必填配置项")
        {
            issues.push(ManifestIssue {
                severity: ManifestIssueSeverity::Error,
                field: "user_config".into(),
                message: err,
            });
        }
        // 校验 `ui_hints.entries` 的 ID 唯一性。
        if let Some(hints) = &self.ui_hints {
            let mut seen = std::collections::HashSet::new();
            for entry in &hints.entries {
                if entry.id.trim().is_empty() {
                    issues.push(ManifestIssue {
                        severity: ManifestIssueSeverity::Error,
                        field: "ui_hints.entries".into(),
                        message: "ui_hints 条目 id 不能为空".into(),
                    });
                } else if !seen.insert(entry.id.as_str()) {
                    issues.push(ManifestIssue {
                        severity: ManifestIssueSeverity::Error,
                        field: "ui_hints.entries".into(),
                        message: format!("ui_hints 存在重复条目 id: '{}'", entry.id),
                    });
                }
            }
        }
        // 校验 `prompt_contributors` 的 placement 与必填 path。
        for (i, pc) in self.prompt_contributors.iter().enumerate() {
            if pc.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                issues.push(ManifestIssue {
                    severity: ManifestIssueSeverity::Error,
                    field: format!("prompt_contributors[{i}].path"),
                    message: "prompt_contributors 条目缺少 path".into(),
                });
            }
            if let Some(placement) = pc.placement.as_deref() {
                let norm = placement.trim().to_ascii_lowercase().replace('-', "_");
                if !matches!(
                    norm.as_str(),
                    "" | "frozen_header" | "frozen" | "dynamic_reminder" | "dynamic"
                ) {
                    issues.push(ManifestIssue {
                        severity: ManifestIssueSeverity::Warning,
                        field: format!("prompt_contributors[{i}].placement"),
                        message: format!(
                            "未知 placement '{placement}'（支持 frozen_header / dynamic_reminder）"
                        ),
                    });
                }
            }
        }
        for (i, wt) in self.wasm_tools.iter().enumerate() {
            if wt.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                issues.push(ManifestIssue {
                    severity: ManifestIssueSeverity::Error,
                    field: format!("wasm_tools[{i}].path"),
                    message: "wasm_tools 条目缺少 path".into(),
                });
            }
        }
        for (i, dom) in self.permissions.network_allowlist.iter().enumerate() {
            if dom.trim().is_empty() {
                issues.push(ManifestIssue {
                    severity: ManifestIssueSeverity::Warning,
                    field: format!("permissions.network_allowlist[{i}]"),
                    message: "network_allowlist 包含空域名条目".into(),
                });
            }
        }
        issues
    }

    /// 从 TOML 文件读取并 parse。未做字段级校验(留 `validate_plugin.rs`,
    /// phase A 后续小步合入);只保证 manifest 是合法 TOML + 结构匹配。
    pub fn from_toml_str(s: &str) -> crate::errors::Result<Self> {
        toml::from_str(s).map_err(|e| crate::errors::PluginError::ManifestParse {
            path: PathBuf::from("<inline>"),
            message: e.to_string(),
        })
    }

    /// 从磁盘读 manifest。Phase A 用于 `install(local_path)` 路径。
    ///
    /// **按扩展名分派解析器**:`.json` → serde_json,其余(TOML)→ toml。
    /// 外部 agent 插件格式的 manifest 是
    /// `<plugin_root>/.claude-plugin/plugin.json`(**JSON**),此前这里
    /// 一律走 TOML 解析器 → 装得上但读不懂(能力全挂不上)。
    pub fn from_path(path: &std::path::Path) -> crate::errors::Result<Self> {
        let text =
            std::fs::read_to_string(path).map_err(|e| crate::errors::PluginError::ManifestIo {
                path: path.to_path_buf(),
                source: e,
            })?;
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if is_json {
            return serde_json::from_str(&text).map_err(|e| {
                crate::errors::PluginError::ManifestParse {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                }
            });
        }
        toml::from_str(&text).map_err(|e| crate::errors::PluginError::ManifestParse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })
    }

    /// 取得第一份 `manifest.toml` 路径(标准约定:`<plugin_root>/.claude-plugin/plugin.json`
    /// 或 `<plugin_root>/plugin.toml`)。
    ///
    /// v0 阶段只支持 plugin.toml(TOML 比 JSON 跟现有 config 风格一致)。
    pub fn find_in_dir(root: &std::path::Path) -> Option<PathBuf> {
        let candidate = root.join("plugin.toml");
        if candidate.exists() {
            return Some(candidate);
        }
        let candidate = root.join(".claude-plugin").join("plugin.json");
        if candidate.exists() {
            return Some(candidate);
        }
        None
    }
}

fn collect_declared_paths(manifest: &PluginManifest) -> Vec<(&'static str, Vec<&str>)> {
    let mut out = Vec::new();
    match &manifest.commands {
        CommandSpec::None => {}
        CommandSpec::Path(p) => out.push(("commands", vec![p.as_str()])),
        CommandSpec::Paths(ps) => out.push(("commands", ps.iter().map(String::as_str).collect())),
    }
    match &manifest.agents {
        AgentSpec::None => {}
        AgentSpec::Path(p) => out.push(("agents", vec![p.as_str()])),
        AgentSpec::Paths(ps) => out.push(("agents", ps.iter().map(String::as_str).collect())),
    }
    match &manifest.skills {
        SkillSpec::None => {}
        SkillSpec::Path(p) => out.push(("skills", vec![p.as_str()])),
        SkillSpec::Paths(ps) => out.push(("skills", ps.iter().map(String::as_str).collect())),
    }
    if let McpServerSpec::Path(p) = &manifest.mcp_servers {
        out.push(("mcp_servers", vec![p.as_str()]));
    }
    let mut hook_paths = Vec::new();
    collect_hook_paths(&manifest.hooks, &mut hook_paths);
    if !hook_paths.is_empty() {
        out.push(("hooks", hook_paths));
    }
    let wt_paths: Vec<&str> = manifest
        .wasm_tools
        .iter()
        .filter_map(|w| w.path.as_deref())
        .collect();
    if !wt_paths.is_empty() {
        out.push(("wasm_tools", wt_paths));
    }
    let pc_paths: Vec<&str> = manifest
        .prompt_contributors
        .iter()
        .filter_map(|w| w.path.as_deref())
        .collect();
    if !pc_paths.is_empty() {
        out.push(("prompt_contributors", pc_paths));
    }
    out
}

fn collect_hook_paths<'a>(spec: &'a HookSpec, out: &mut Vec<&'a str>) {
    match spec {
        HookSpec::None | HookSpec::Inline(_) => {}
        HookSpec::Path(p) => out.push(p.as_str()),
        HookSpec::Many(items) => {
            for item in items {
                collect_hook_paths(item, out);
            }
        }
    }
}

// ── 市场清单(MarketplaceManifest)──────────────────────────

/// Marketplace 源(对齐 `schemas.ts:906-1044` 简化版,只含 v0 支持的)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
pub enum MarketplaceSource {
    /// HTTP 直链 —— 拉取的 JSON 本身就是 marketplace.json。
    Url {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    /// GitHub shorthand(owner/repo)。
    Github {
        repo: String,
        #[serde(default)]
        r#ref: Option<String>,
        #[serde(default)]
        sha: Option<String>,
    },
    /// 任意 git URL(支持子目录)。
    Git {
        url: String,
        #[serde(default)]
        r#ref: Option<String>,
        #[serde(default)]
        sha: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    /// 本地 .json 文件路径。
    File { path: PathBuf },
    /// 本地目录(含 `.claude-plugin/marketplace.json`)。
    Directory { path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginMarketplaceEntry {
    /// `flatten` 把 plugin manifest 字段全部暴露在 entry 内,
    /// entry 可覆盖 plugin 自己的 plugin.json 字段。
    #[serde(flatten)]
    pub manifest: PluginManifest,

    /// 分发源 —— 必填,marketplace 唯一职责。
    pub source: MarketplaceSource,

    #[serde(default)]
    pub category: Option<String>,

    #[serde(default)]
    pub tags: Vec<String>,

    /// `true` = 插件目录必须自带 plugin.json(默认);
    /// `false` = marketplace entry 自带完整 manifest。
    #[serde(default = "default_true")]
    pub strict: bool,
}

impl Default for PluginMarketplaceEntry {
    /// Marketplace entry 不存在天然 default —— 这是 `MarketplaceSource`
    /// tagged enum 决定的。`Default` 主要给 `BTreeMap::get` 等需要
    /// 占位的场景用;**实际构造必须显式提供 `source`**。
    fn default() -> Self {
        // 用 `File { PathBuf::new() }` 作 placeholder,反序列化时
        // serde 会用真实 source 覆盖。
        Self {
            manifest: PluginManifest::default(),
            source: MarketplaceSource::File {
                path: PathBuf::new(),
            },
            category: None,
            tags: Vec::new(),
            strict: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// 顶层 marketplace manifest(对齐 `schemas.ts:1293-1326`)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketplaceManifest {
    /// 必填,不能仿冒 builtin/inline。
    pub name: String,

    pub owner: PluginAuthor,

    pub plugins: Vec<PluginMarketplaceEntry>,

    /// `true` = 从 marketplace 移除的 plugin 自动卸载。
    #[serde(default)]
    pub force_remove_deleted_plugins: bool,
}

impl MarketplaceManifest {
    /// 从 JSON 字符串解析 marketplace manifest。
    ///
    /// 注意:`PluginManifest` 是 TOML,**`MarketplaceManifest` 是 JSON**,
    /// 便于 fetch 别人的 marketplace 直接 parse。
    pub fn from_json_str(s: &str) -> crate::errors::Result<Self> {
        serde_json::from_str(s).map_err(|e| crate::errors::PluginError::ManifestParse {
            path: PathBuf::from("<inline json>"),
            message: format!("marketplace manifest json: {e}"),
        })
    }

    /// 从磁盘读 marketplace manifest JSON 文件。
    pub fn from_json_path(manifest_path: &std::path::Path) -> crate::errors::Result<Self> {
        let text = std::fs::read_to_string(manifest_path).map_err(|e| {
            crate::errors::PluginError::ManifestIo {
                path: manifest_path.to_path_buf(),
                source: e,
            }
        })?;
        Self::from_json_str(&text).map_err(|mut e| {
            // 修复原因/依据：原模式绑定 `ref mut path` 遮蔽了同名参数，导致 `*path = path.to_path_buf()` 变成空操作。
            if let crate::errors::PluginError::ManifestParse {
                ref mut path,
                ref message,
            } = e
            {
                *path = manifest_path.to_path_buf();
                tracing::debug!(path = %path.display(), message = %message, "marketplace manifest parse");
            }
            e
        })
    }

    /// 在 marketplace 根目录下找 `.claude-plugin/marketplace.json`。
    ///
    /// 与 `PluginManifest::find_in_dir` 不同 —— plugin 同时支持
    /// `plugin.toml` 与 `.claude-plugin/plugin.json`,**marketplace 只支持
    /// `.claude-plugin/marketplace.json` 一种**。
    pub fn find_in_dir(root: &std::path::Path) -> Option<PathBuf> {
        let candidate = root.join(".claude-plugin").join("marketplace.json");
        candidate.exists().then_some(candidate)
    }
}

impl PluginMarketplaceEntry {
    /// 把 entry 内的相对 `File` / `Directory` 路径 resolve 到 marketplace
    /// 根目录之下,返回可直接给 `PluginManager::install_local` 用的绝对路径。
    ///
    /// `Git` / `Github` / `Url` 不动 —— 它们自带完整 URL,无需相对路径。
    /// 修复原因/依据：拒绝绝对路径与 `..` 回溯（以及存在时的符号链接越界），防恶意 marketplace.json 越界指向任意本地路径。
    pub fn resolve_plugin_source(
        &self,
        marketplace_cache_root: &std::path::Path,
    ) -> crate::errors::Result<MarketplaceSource> {
        let resolve_rel = |rel: &std::path::Path| -> crate::errors::Result<PathBuf> {
            let rel_str = rel.to_string_lossy();
            crate::capabilities::resolve_within_plugin_root(
                marketplace_cache_root,
                &rel_str,
                "marketplace plugin source",
            )
        };
        match &self.source {
            MarketplaceSource::File { path } => Ok(MarketplaceSource::File {
                path: resolve_rel(path)?,
            }),
            MarketplaceSource::Directory { path } => Ok(MarketplaceSource::Directory {
                path: resolve_rel(path)?,
            }),
            other => Ok(other.clone()),
        }
    }
}

// ── 单元测试 ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_minimal() {
        let toml = r#"
name = "foo"
version = "1.0.0"
"#;
        let m = PluginManifest::from_toml_str(toml).unwrap();
        assert_eq!(m.name, "foo");
        assert_eq!(m.version.as_deref(), Some("1.0.0"));
        assert!(m.description.is_none());
    }

    #[test]
    fn manifest_full() {
        let toml = r#"
name = "code-formatter"
version = "1.2.3"
description = "格式 TypeScript 代码"
author = { name = "Alice", email = "alice@example.com" }
license = "MIT"
keywords = ["code", "ts"]
dependencies = ["linter@anthropic-tools", "formatter@^1.0"]

[mcp_servers.format]
command = "node"
args = ["format.js"]
"#;
        let m = PluginManifest::from_toml_str(toml).unwrap();
        assert_eq!(m.name, "code-formatter");
        assert_eq!(m.dependencies.len(), 2);
        // review 修复:`formatter@^1.0` 的 `^1.0` 是版本约束而非 marketplace
        // 名,应降级为 Bare(此前被误解析成 marketplace="^1.0",依赖解析必败)。
        assert!(
            matches!(m.dependencies[1], PluginDependency::Bare(ref n) if n == "formatter"),
            "version-suffix dependency should degrade to Bare, got {:?}",
            m.dependencies[1]
        );
        let inline = match &m.mcp_servers {
            McpServerSpec::Inline(map) => map,
            other => panic!("expected Inline, got {other:?}"),
        };
        assert!(inline.contains_key("format"));
    }

    #[test]
    fn dependency_bare_parses() {
        let d: PluginDependency = "linter".parse().unwrap();
        assert_eq!(d.name(), "linter");
        assert!(matches!(d, PluginDependency::Bare(_)));
    }

    #[test]
    fn dependency_qualified_parses() {
        let d: PluginDependency = "linter@anthropic-tools".parse().unwrap();
        match d {
            PluginDependency::Qualified { name, marketplace } => {
                assert_eq!(name, "linter");
                assert_eq!(marketplace, "anthropic-tools");
            }
            _ => panic!("expected Qualified"),
        }
    }

    #[test]
    fn dependency_version_suffix_stripped() {
        // "formatter@^1.0" 应该解析为 Bare("formatter"),而不是 Qualified。
        // 因为 version 前缀以 ^ 开头,被识别为 version 后缀。
        let d: PluginDependency = "formatter@^1.0".parse().unwrap();
        assert_eq!(d.name(), "formatter");
    }

    #[test]
    fn dependency_too_many_segments_errors() {
        assert!("a@b@c@d".parse::<PluginDependency>().is_err());
    }

    #[test]
    fn dependency_empty_errors() {
        assert!("".parse::<PluginDependency>().is_err());
    }

    #[test]
    fn marketplace_source_github() {
        let toml = r#"
name = "official"
owner = { name = "Anthropic" }

[[plugins]]
name = "code-formatter"
source = { source = "github", repo = "anthropics/claude-plugins-official" }
"#;
        let m: MarketplaceManifest = toml::from_str(toml).unwrap();
        assert_eq!(m.name, "official");
        assert_eq!(m.plugins.len(), 1);
        let entry = &m.plugins[0];
        assert_eq!(entry.manifest.name, "code-formatter");
        assert!(entry.strict);
        assert!(
            matches!(entry.source, MarketplaceSource::Github { ref repo, .. } if repo == "anthropics/claude-plugins-official")
        );
    }

    #[test]
    fn marketplace_source_file() {
        let toml = r#"
name = "local"
owner = { name = "Local" }
plugins = []
"#;
        let m: MarketplaceManifest = toml::from_str(toml).unwrap();
        assert_eq!(m.name, "local");
        assert!(m.plugins.is_empty());
        assert!(!m.force_remove_deleted_plugins);
    }

    #[test]
    fn manifest_find_in_dir_picks_plugin_toml() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("plugin.toml"),
            "name = \"x\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let found = PluginManifest::find_in_dir(tmp.path()).unwrap();
        assert!(found.ends_with("plugin.toml"));
    }

    #[test]
    fn manifest_find_in_dir_picks_claude_plugin_json() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".claude-plugin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), r#"{"name":"x","version":"0.1.0"}"#).unwrap();
        let found = PluginManifest::find_in_dir(tmp.path()).unwrap();
        assert!(found.ends_with("plugin.json"));
    }

    #[test]
    fn manifest_find_in_dir_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(PluginManifest::find_in_dir(tmp.path()).is_none());
    }

    // ── MarketplaceManifest JSON 加载器(Phase D) ──────────────────────

    #[test]
    fn marketplace_manifest_from_json_str_parses_minimal() {
        let json = r#"{
            "name": "local",
            "owner": { "name": "Alice" },
            "plugins": []
        }"#;
        let m = MarketplaceManifest::from_json_str(json).unwrap();
        assert_eq!(m.name, "local");
        assert_eq!(m.owner.name, "Alice");
        assert!(m.plugins.is_empty());
        assert!(!m.force_remove_deleted_plugins);
    }

    #[test]
    fn marketplace_manifest_from_json_str_parses_full() {
        let json = r#"{
            "name": "official",
            "owner": { "name": "Anthropic", "email": "a@example.com" },
            "plugins": [
                {
                    "name": "code-formatter",
                    "version": "1.0.0",
                    "source": { "source": "directory", "path": "./plugins/formatter" }
                },
                {
                    "name": "remote-tool",
                    "version": "0.5.0",
                    "source": {
                        "source": "git",
                        "url": "https://example.com/repo.git",
                        "ref": "main"
                    }
                }
            ],
            "force_remove_deleted_plugins": true
        }"#;
        let m = MarketplaceManifest::from_json_str(json).unwrap();
        assert_eq!(m.name, "official");
        assert_eq!(m.plugins.len(), 2);
        assert!(m.force_remove_deleted_plugins);
        assert!(matches!(
            m.plugins[0].source,
            MarketplaceSource::Directory { .. }
        ));
        assert!(matches!(m.plugins[1].source, MarketplaceSource::Git { .. }));
    }

    #[test]
    fn marketplace_manifest_from_json_str_rejects_garbage() {
        let err = MarketplaceManifest::from_json_str("not json").unwrap_err();
        assert!(matches!(
            err,
            crate::errors::PluginError::ManifestParse { .. }
        ));
    }

    #[test]
    fn marketplace_manifest_from_json_path_reads_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("marketplace.json");
        std::fs::write(&path, r#"{"name":"x","owner":{"name":"y"},"plugins":[]}"#).unwrap();
        let m = MarketplaceManifest::from_json_path(&path).unwrap();
        assert_eq!(m.name, "x");
    }

    #[test]
    fn marketplace_manifest_from_json_path_errors_on_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nonexistent.json");
        let err = MarketplaceManifest::from_json_path(&path).unwrap_err();
        assert!(matches!(err, crate::errors::PluginError::ManifestIo { .. }));
    }

    #[test]
    fn marketplace_manifest_find_in_dir_finds_claude_plugin_json() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".claude-plugin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marketplace.json"), "{}").unwrap();
        let found = MarketplaceManifest::find_in_dir(tmp.path()).unwrap();
        assert!(found.ends_with(".claude-plugin/marketplace.json"));
    }

    #[test]
    fn marketplace_manifest_find_in_dir_returns_none_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(MarketplaceManifest::find_in_dir(tmp.path()).is_none());
    }

    #[test]
    fn plugin_marketplace_entry_resolves_relative_paths_against_root() {
        // File / Directory 路径相对于 marketplace cache root。
        let entry = PluginMarketplaceEntry {
            manifest: PluginManifest::default(),
            source: MarketplaceSource::Directory {
                path: PathBuf::from("./plugins/demo"),
            },
            category: None,
            tags: Vec::new(),
            strict: true,
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let resolved = entry.resolve_plugin_source(root).unwrap();
        match resolved {
            MarketplaceSource::Directory { path } => {
                assert_eq!(path, root.join("plugins/demo"));
            }
            other => panic!("expected Directory, got {other:?}"),
        }
    }

    #[test]
    fn plugin_marketplace_entry_resolves_file_relative_too() {
        let entry = PluginMarketplaceEntry {
            manifest: PluginManifest::default(),
            source: MarketplaceSource::File {
                path: PathBuf::from("./m.json"),
            },
            category: None,
            tags: Vec::new(),
            strict: true,
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        match entry.resolve_plugin_source(root).unwrap() {
            MarketplaceSource::File { path } => {
                assert_eq!(path, root.join("m.json"));
            }
            other => panic!("expected File, got {other:?}"),
        }
    }

    #[test]
    fn plugin_marketplace_entry_leaves_git_url_unchanged() {
        // Git 自带完整 URL,resolve 不动。
        let entry = PluginMarketplaceEntry {
            manifest: PluginManifest::default(),
            source: MarketplaceSource::Git {
                url: "https://example.com/repo.git".into(),
                r#ref: Some("main".into()),
                sha: None,
                path: None,
            },
            category: None,
            tags: Vec::new(),
            strict: true,
        };
        let root = PathBuf::from("/cache/whatever");
        match entry.resolve_plugin_source(&root).unwrap() {
            MarketplaceSource::Git {
                url,
                r#ref,
                sha,
                path,
            } => {
                assert_eq!(url, "https://example.com/repo.git");
                assert_eq!(r#ref.as_deref(), Some("main"));
                assert!(sha.is_none());
                assert!(path.is_none());
            }
            other => panic!("expected Git, got {other:?}"),
        }
    }

    #[test]
    fn manifest_v3_fields_and_validate_dir_catch_mistakes() {
        let tmp = tempfile::tempdir().unwrap();
        let toml_text = r#"
name = "v3-demo"
version = "0.1.0"
unknown_typo = true
commands = "../escape"

[[wasm_tools]]
name = "no_path_tool"

[[prompt_contributors]]
path = "bin/prompt.wasm"
section_id = "demo-sec"
placement = "dynamic_reminder"

[permissions]
network_allowlist = ["api.example.com", "  "]
persist_kv = true
extra_perm = 1

[ui_hints]
entries = [
  { id = "dup", slot = "sidebar_panel", label = "A" },
  { id = "dup", slot = "status_bar", label = "B" },
]

[user_config.retries]
type = "number"
title = "retries"
description = "retry count"
default = 99
max = 5
extra_cfg_key = true
"#;
        std::fs::write(tmp.path().join("plugin.toml"), toml_text).unwrap();
        let parsed = PluginManifest::from_toml_str(toml_text).expect("宽容反序列化仍应兼容");
        assert_eq!(parsed.prompt_contributors.len(), 1);
        assert!(parsed.permissions.persist_kv);

        let issues = PluginManifest::validate_dir(tmp.path()).expect("校验本身应正常返回问题清单");
        let fields: Vec<&str> = issues.iter().map(|i| i.field.as_str()).collect();
        assert!(fields.contains(&"unknown_typo"), "issues={issues:?}");
        assert!(fields.contains(&"commands"), "越界路径应报错: {issues:?}");
        assert!(fields.contains(&"wasm_tools[0].path"), "issues={issues:?}");
        assert!(
            fields.contains(&"permissions.extra_perm"),
            "issues={issues:?}"
        );
        assert!(
            fields.contains(&"user_config.retries.extra_cfg_key"),
            "issues={issues:?}"
        );
        assert!(
            fields.contains(&"user_config"),
            "默认值越界应报错: {issues:?}"
        );
        assert!(
            fields.contains(&"ui_hints.entries"),
            "重复 ui_hints id 应报错: {issues:?}"
        );
        assert!(
            fields.contains(&"permissions.network_allowlist[1]"),
            "空域名应告警: {issues:?}"
        );
    }
}
