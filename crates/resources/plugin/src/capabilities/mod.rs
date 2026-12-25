//! 5 类 plugin capability 的解析器。
//!
//! 每个 loader 函数:
//! - 接收 `&PluginManifest` + `install_path` + 各 spec 字段对应的来源
//! - 扫描/解析 plugin 文件,返回 `LoadedCapability` 子结构
//! - **不**直接调用 `ToolRegistry` / `HookEngine` 等 —— 实际注册由
//!   `crate::loader::register` 在挂载阶段统一做。
//!
//! 这样做的好处:loader 是纯函数,易于测试,且不引入对其他 crate 的依赖。
//! "已扫描项 → 实际 registry"的映射集中在 `loader.rs::register`,
//! loader 函数保持稳定。

pub mod agents;
pub mod commands;
pub mod hooks;
pub mod mcp;
pub mod skills;

use std::path::PathBuf;

use crate::PluginId;
use crate::manifest::PluginManifest;

/// 一次 plugin load 的综合报告 —— 5 类能力的扫描结果。
///
/// 各字段都是 `Vec` 而非 `HashMap` 以保留顺序。`loader::register` 挂载时
/// 遍历这个结构,逐项注册。
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    pub plugin_id: PluginId,
    pub install_path: PathBuf,
    pub commands: Vec<commands::LoadedCommand>,
    pub agents: Vec<agents::LoadedAgent>,
    pub hooks: Vec<hooks::LoadedHook>,
    pub skills: Vec<skills::LoadedSkill>,
    pub mcp_servers: Vec<mcp::LoadedMcpServer>,
    /// v1.x C3:WASM 组件工具(manifest `[[wasm_tools]]`)。组件实现
    /// `zhuye:plugin/zhuye-tool` 世界;loader 进程内实例化注册。
    pub wasm_tools: Vec<WasmToolLoaded>,
    /// WASM `@0.3.0` 提示词段落贡献器（manifest `[[prompt_contributors]]`）。
    pub prompt_contributors: Vec<WasmPromptContributorLoaded>,
    /// 插件声明申请的受控宿主权限（与宿主策略取交集后生效）。
    pub permissions: crate::manifest::PluginPermissionsSpec,
}

/// 单个 WASM 工具的已解析形态(路径已展开为绝对)。
#[derive(Debug, Clone)]
pub struct WasmToolLoaded {
    /// 组件文件绝对路径(`.wasm`)。
    pub path: PathBuf,
    /// 工具名(缺省取组件 describe() 的 name;此处是 manifest 显式名
    /// 用于错误报告与去重)。
    pub name: String,
    /// manifest 覆盖描述(describe() 优先)。
    pub description: Option<String>,
    /// 可选超时秒数覆盖。
    pub timeout_secs: Option<u64>,
}

/// 单个 WASM `@0.3.0` 提示词段落贡献器的已解析形态。
#[derive(Debug, Clone)]
pub struct WasmPromptContributorLoaded {
    /// 组件文件绝对路径（`.wasm`）。
    pub path: PathBuf,
    /// 稳定段落标识（用于确定性排序与热卸载清理）。
    pub section_id: String,
    /// 注入位置（冻结前缀或动态提醒尾注）。
    pub placement: zhuye_prompt::SectionPlacement,
}

impl LoadedPlugin {
    /// 空 LoadedPlugin 配合具体 plugin_id 用 —— `scan_all` 内部构造。
    pub fn empty(plugin_id: PluginId, install_path: PathBuf) -> Self {
        Self {
            plugin_id,
            install_path,
            commands: Vec::new(),
            agents: Vec::new(),
            hooks: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            wasm_tools: Vec::new(),
            prompt_contributors: Vec::new(),
            permissions: crate::manifest::PluginPermissionsSpec::default(),
        }
    }
}

impl LoadedPlugin {
    /// 是否完全没有提供任何能力(纯元数据 plugin)。
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
            && self.agents.is_empty()
            && self.hooks.is_empty()
            && self.skills.is_empty()
            && self.mcp_servers.is_empty()
            // v1.x C3:wasm 工具也是真能力 —— 漏算会让「只带 wasm 工具的
            // 插件」被误判为纯元数据插件(整份能力面被忽略)。
            && self.wasm_tools.is_empty()
            && self.prompt_contributors.is_empty()
    }
}

/// 加载所有 5 类能力 —— 由 `loader.rs::load(plugin)` 调用。
///
/// 任何 loader 失败被收敛到 `Vec<CapabilityError>` —— 单个能力坏了
/// 不阻断其他能力的挂载,错误按 plugin 累积。
pub fn scan_all(
    plugin_id: &PluginId,
    manifest: &PluginManifest,
    install_path: &std::path::Path,
) -> (LoadedPlugin, Vec<CapabilityError>) {
    let mut loaded = LoadedPlugin::empty(plugin_id.clone(), install_path.to_path_buf());
    let mut errors = Vec::new();
    let plugin_name = plugin_id.name();

    // 命令
    match commands::load(&manifest.commands, install_path, plugin_name) {
        Ok(cmds) => loaded.commands = cmds,
        Err(e) => errors.push(CapabilityError {
            capability: "commands",
            message: e.to_string(),
        }),
    }
    // Agent(代理)
    match agents::load(&manifest.agents, install_path, plugin_name) {
        Ok(ag) => loaded.agents = ag,
        Err(e) => errors.push(CapabilityError {
            capability: "agents",
            message: e.to_string(),
        }),
    }
    // Hook(钩子)
    match hooks::load(&manifest.hooks, install_path) {
        Ok(hk) => loaded.hooks = hk,
        Err(e) => errors.push(CapabilityError {
            capability: "hooks",
            message: e.to_string(),
        }),
    }
    // Skill(技能)
    match skills::load(&manifest.skills, install_path) {
        Ok(sk) => loaded.skills = sk,
        Err(e) => errors.push(CapabilityError {
            capability: "skills",
            message: e.to_string(),
        }),
    }
    // WASM 工具(v1.x C3):路径展开为绝对,缺失字段到 loader 期报错
    // (组件加载需要 wasmtime,scan 阶段只收集声明)。
    for (i, spec) in manifest.wasm_tools.iter().enumerate() {
        let Some(rel) = spec.path.as_deref() else {
            errors.push(CapabilityError {
                capability: "wasm_tools",
                message: format!("第 {i} 条缺 path"),
            });
            continue;
        };
        let path = match resolve_within_plugin_root(install_path, rel, "wasm_tool") {
            Ok(p) => p,
            Err(e) => {
                errors.push(CapabilityError {
                    capability: "wasm_tools",
                    message: e.to_string(),
                });
                continue;
            }
        };
        loaded.wasm_tools.push(WasmToolLoaded {
            path,
            name: spec
                .name
                .clone()
                .unwrap_or_else(|| format!("wasm_tool_{i}")),
            description: spec.description.clone(),
            timeout_secs: spec.timeout_secs,
        });
    }
    // WASM @0.3.0 提示词段落贡献器（路径安全解析并标准化 placement）。
    for (i, spec) in manifest.prompt_contributors.iter().enumerate() {
        let Some(rel) = spec.path.as_deref() else {
            errors.push(CapabilityError {
                capability: "prompt_contributors",
                message: format!("第 {i} 条缺 path"),
            });
            continue;
        };
        let path = match resolve_within_plugin_root(install_path, rel, "prompt_contributor") {
            Ok(p) => p,
            Err(e) => {
                errors.push(CapabilityError {
                    capability: "prompt_contributors",
                    message: e.to_string(),
                });
                continue;
            }
        };
        let placement = match spec
            .placement
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"))
            .as_deref()
        {
            Some("dynamic_reminder") | Some("dynamic") => {
                zhuye_prompt::SectionPlacement::DynamicReminder
            }
            Some("frozen_header") | Some("frozen") | None | Some("") => {
                zhuye_prompt::SectionPlacement::FrozenHeader
            }
            Some(other) => {
                errors.push(CapabilityError {
                    capability: "prompt_contributors",
                    message: format!("未知 placement '{other}'，回退为 frozen_header"),
                });
                zhuye_prompt::SectionPlacement::FrozenHeader
            }
        };
        let section_id = spec
            .section_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("{plugin_name}:wasm_prompt_{i}"), str::to_string);
        loaded
            .prompt_contributors
            .push(WasmPromptContributorLoaded {
                path,
                section_id,
                placement,
            });
    }
    loaded.permissions = manifest.permissions.clone();
    // MCP(服务器)
    match mcp::load(&manifest.mcp_servers, install_path, plugin_name) {
        Ok(mc) => loaded.mcp_servers = mc,
        Err(e) => errors.push(CapabilityError {
            capability: "mcp_servers",
            message: e.to_string(),
        }),
    }

    (loaded, errors)
}

/// 单类能力加载失败的描述 —— 聚合到 `LoadedPlugin.errors`,由 UI 显示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityError {
    pub capability: &'static str,
    pub message: String,
}

/// 校验并解析插件声明的相对路径，拒绝绝对路径、`..` 回溯以及解析后越出插件根目录的符号链接。
pub(crate) fn resolve_within_plugin_root(
    plugin_root: &std::path::Path,
    rel: &str,
    kind: &str,
) -> std::result::Result<PathBuf, crate::PluginError> {
    let normalized = rel.replace('\\', "/");
    let p = std::path::Path::new(&normalized);
    if p.is_absolute()
        || rel.contains('\0')
        || p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(crate::PluginError::Validation(format!(
            "{kind} 路径非法或企图逃出 plugin 目录: {rel}"
        )));
    }
    let joined = plugin_root.join(p);
    ensure_within_plugin_root(plugin_root, &joined, rel, kind)?;
    Ok(joined)
}

/// 核对候选路径（含尚不存在的目标与悬空符号链接）规范化后仍位于插件根目录内。
fn ensure_within_plugin_root(
    plugin_root: &std::path::Path,
    candidate: &std::path::Path,
    rel: &str,
    kind: &str,
) -> std::result::Result<(), crate::PluginError> {
    // 修复原因/依据：此前 plugin_root.canonicalize() 失败或祖先回溯到达根仍未匹配时会静默返回 Ok(())，
    // 导致目录不存在、权限受限或跨根路径绕过包含检查；现一律 fail-closed 返回 Validation 错误。
    let canon_root = plugin_root.canonicalize().map_err(|e| {
        crate::PluginError::Validation(format!(
            "{kind} 插件根目录无法规范化: {} ({e})",
            plugin_root.display()
        ))
    })?;
    let mut cur = candidate;
    loop {
        if let Ok(canon_cur) = cur.canonicalize() {
            if !canon_cur.starts_with(&canon_root) {
                return Err(crate::PluginError::Validation(format!(
                    "{kind} 路径逃出 plugin 目录: {rel}"
                )));
            }
            return Ok(());
        }
        let Some(parent) = cur.parent() else {
            return Err(crate::PluginError::Validation(format!(
                "{kind} 路径无法解析且可能逃出 plugin 目录: {rel}"
            )));
        };
        if parent.as_os_str().is_empty() || parent == cur {
            return Err(crate::PluginError::Validation(format!(
                "{kind} 路径无法验证是否位于 plugin 目录内: {rel}"
            )));
        }
        cur = parent;
    }
}

/// 解析 hook 声明的 wasm 路径。
///
/// `capabilities::hooks` 在加载期已把 `${PLUGIN_ROOT}` / `${CLAUDE_PLUGIN_ROOT}`
/// 展开为插件根目录下的绝对路径；loader 消费时既要接受这种已展开路径，也要接受
/// 原始相对/占位符写法，同时继续拒绝绝对越界、`..` 回溯与软链逃逸。
pub(crate) fn resolve_hook_wasm_path(
    plugin_root: &std::path::Path,
    raw: &str,
    kind: &str,
) -> std::result::Result<PathBuf, crate::PluginError> {
    if raw.contains('\0') {
        return Err(crate::PluginError::Validation(format!(
            "{kind} 路径非法或企图逃出 plugin 目录: {raw}"
        )));
    }
    if let Some(rel) = raw
        .strip_prefix("${PLUGIN_ROOT}/")
        .or_else(|| raw.strip_prefix("${CLAUDE_PLUGIN_ROOT}/"))
    {
        return resolve_within_plugin_root(plugin_root, rel, kind);
    }
    let normalized = raw.replace('\\', "/");
    let p = std::path::Path::new(&normalized);
    if p.is_absolute() {
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(crate::PluginError::Validation(format!(
                "{kind} 路径非法或企图逃出 plugin 目录: {raw}"
            )));
        }
        ensure_within_plugin_root(plugin_root, p, raw, kind)?;
        return Ok(p.to_path_buf());
    }
    resolve_within_plugin_root(plugin_root, raw, kind)
}

/// 展开能力声明里的 `${PLUGIN_ROOT}` 等占位符为插件安装目录与宿主环境值。
///
/// 插件安装后会被复制到 `~/.zhuye/plugins/cache/...`,manifest 里写的
/// 相对路径不再成立;命令 / hook / MCP server 的可执行入口因此约定用
/// `${PLUGIN_ROOT}` 引用插件内文件(对齐外部 agent 插件生态的
/// `${CLAUDE_PLUGIN_ROOT}` 约定)。
pub(crate) fn expand_plugin_root(s: &str, plugin_root: &std::path::Path) -> String {
    let root_str = plugin_root.to_string_lossy();
    s.replace("${PLUGIN_ROOT}", &root_str)
        .replace("${CLAUDE_PLUGIN_ROOT}", &root_str)
        .replace("${PLUGIN_TARGET}", host_target_triple())
        .replace("${PLUGIN_PLATFORM}", host_platform_slug())
        .replace("${PLUGIN_OS}", std::env::consts::OS)
        .replace("${PLUGIN_ARCH}", std::env::consts::ARCH)
        .replace("${PLUGIN_EXE}", std::env::consts::EXE_SUFFIX)
}

/// 返回当前宿主对应的 Rust target triple（覆盖发布矩阵 5 目标，未知目标按 `os-arch` 拼接）。
///
/// Release 直装（[`crate::release`]）用它选平台包,故对外暴露。
pub fn host_target_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else {
        std::env::consts::ARCH
    }
}

/// 返回当前宿主对应的短平台标识（与 `release-sdks.yml` 平台 slug 口径一致）。
pub(crate) fn host_platform_slug() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "darwin-arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "darwin-x64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-arm64"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "win32-x64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "win32-arm64"
    } else {
        std::env::consts::OS
    }
}

/// 解析插件 `command` 中的可执行文件路径，自动兼容单平台 `bin/` 与多架构 `bin/<triple>/`。
///
/// 当命令以 `${PLUGIN_ROOT}/bin/<name>`（无子目录与动态变量）声明插件内置二进制时，
/// 依次探测以下目录是否存在 `<name>` 或 `<name><EXE_SUFFIX>`：
/// 1. `<plugin_root>/bin/<host_target_triple>/`
/// 2. `<plugin_root>/bin/<host_platform_slug>/`
/// 3. `<plugin_root>/bin/`（扁平回退，兼容已有插件与开发期直拷结构）
///
/// 若均未在磁盘找到（例如尚未编译或纯元数据单测路径），退回常规占位符展开以保持确定性。
pub(crate) fn resolve_plugin_bin_command(raw: &str, plugin_root: &std::path::Path) -> String {
    let trimmed = raw.trim();
    if let Some(after_prefix) = trimmed
        .strip_prefix("${PLUGIN_ROOT}/bin/")
        .or_else(|| trimmed.strip_prefix("${CLAUDE_PLUGIN_ROOT}/bin/"))
    {
        let split_at = after_prefix.find(char::is_whitespace);
        let (bin_name, trailing) = match split_at {
            Some(idx) => (&after_prefix[..idx], &after_prefix[idx..]),
            None => (after_prefix, ""),
        };
        if !bin_name.is_empty() && !bin_name.contains(['/', '\\', '$', '{', '}', '"', '\'']) {
            let candidates_dirs = [
                plugin_root.join("bin").join(host_target_triple()),
                plugin_root.join("bin").join(host_platform_slug()),
                plugin_root.join("bin"),
            ];
            let exe = std::env::consts::EXE_SUFFIX;
            for dir in candidates_dirs {
                let mut candidates = vec![dir.join(bin_name)];
                if !exe.is_empty() && !bin_name.ends_with(exe) {
                    candidates.push(dir.join(format!("{bin_name}{exe}")));
                }
                if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
                    let p = found.to_string_lossy();
                    return if trailing.is_empty() {
                        p.into_owned()
                    } else if p.contains(char::is_whitespace) {
                        format!("\"{p}\"{trailing}")
                    } else {
                        format!("{p}{trailing}")
                    };
                }
            }
        }
    }
    expand_plugin_root(raw, plugin_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_wasm_path_accepts_expanded_inside_root_and_rejects_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wasm = bin.join("hook.wasm");
        std::fs::write(&wasm, b"\0").unwrap();

        // 加载期已展开的插件根内绝对路径（hooks.rs expand_plugin_root 的产物）。
        let expanded = wasm.to_string_lossy().to_string();
        assert_eq!(
            resolve_hook_wasm_path(&root, &expanded, "hook wasm").unwrap(),
            wasm
        );
        // 原始占位符与相对路径形式仍可解析。
        assert_eq!(
            resolve_hook_wasm_path(&root, "${PLUGIN_ROOT}/bin/hook.wasm", "hook wasm").unwrap(),
            root.join("bin/hook.wasm")
        );
        assert_eq!(
            resolve_hook_wasm_path(&root, "bin/hook.wasm", "hook wasm").unwrap(),
            root.join("bin/hook.wasm")
        );

        // 回溯、绝对越界（已展开）与任意宿主绝对路径必须拒绝。
        assert!(resolve_hook_wasm_path(&root, "${PLUGIN_ROOT}/../evil.wasm", "hook wasm").is_err());
        let escape = root.parent().unwrap().join("evil.wasm");
        assert!(resolve_hook_wasm_path(&root, &escape.to_string_lossy(), "hook wasm").is_err());
        assert!(resolve_hook_wasm_path(&root, "/etc/passwd", "hook wasm").is_err());
    }

    #[test]
    fn resolve_plugin_bin_command_prefers_triple_then_slug_then_flat() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dir with spaces");
        let bin_dir = root.join("bin");
        let slug_dir = bin_dir.join(host_platform_slug());
        let triple_dir = bin_dir.join(host_target_triple());
        std::fs::create_dir_all(&triple_dir).unwrap();
        std::fs::create_dir_all(&slug_dir).unwrap();

        let exe_name = format!("my-tool{}", std::env::consts::EXE_SUFFIX);
        let flat_bin = bin_dir.join(&exe_name);
        let slug_bin = slug_dir.join(&exe_name);
        let triple_bin = triple_dir.join(&exe_name);

        // 未生成任何二进制时回退常规占位符展开
        assert_eq!(
            resolve_plugin_bin_command("${PLUGIN_ROOT}/bin/my-tool", &root),
            format!("{}/bin/my-tool", root.to_string_lossy())
        );

        std::fs::write(&flat_bin, b"flat").unwrap();
        assert_eq!(
            resolve_plugin_bin_command("${PLUGIN_ROOT}/bin/my-tool", &root),
            flat_bin.to_string_lossy()
        );

        std::fs::write(&slug_bin, b"slug").unwrap();
        assert_eq!(
            resolve_plugin_bin_command("${PLUGIN_ROOT}/bin/my-tool", &root),
            slug_bin.to_string_lossy()
        );

        std::fs::write(&triple_bin, b"triple").unwrap();
        assert_eq!(
            resolve_plugin_bin_command("${PLUGIN_ROOT}/bin/my-tool", &root),
            triple_bin.to_string_lossy()
        );

        // 含尾随参数且路径带空格时自动加引号保护
        assert_eq!(
            resolve_plugin_bin_command("${PLUGIN_ROOT}/bin/my-tool --check", &root),
            format!("\"{}\" --check", triple_bin.to_string_lossy())
        );

        // 显式使用多平台占位符时不双重拼目录
        assert_eq!(
            resolve_plugin_bin_command(
                "${PLUGIN_ROOT}/bin/${PLUGIN_TARGET}/custom${PLUGIN_EXE}",
                &root
            ),
            format!(
                "{}/bin/{}/custom{}",
                root.to_string_lossy(),
                host_target_triple(),
                std::env::consts::EXE_SUFFIX
            )
        );
    }

    #[test]
    fn ensure_within_plugin_root_fails_closed_when_root_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_root = tmp.path().join("does-not-exist");
        let candidate = missing_root.join("sub").join("tool.wasm");
        assert!(
            ensure_within_plugin_root(&missing_root, &candidate, "sub/tool.wasm", "wasm_tool")
                .is_err()
        );
    }
}
