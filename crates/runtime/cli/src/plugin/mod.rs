//! `zhuye plugin ...` —— 插件 install / list / enable / disable / uninstall / info / show。
//!
//! v1.0.0-rc2 范围:
//! - `install <path>` 走 `PluginManager::install_local`,写真实表(`installed_plugins.json`)。
//! - `enable` / `disable` 改 `ZhuyeConfig.plugins.enabled_plugins`(权威启用表)。
//! - `list` / `info` / `show` 联表(安装 + 启用)显示。
//! - `uninstall` 双写:install 事实表 + enabled 列表。
//! - `marketplace add/ls/remove`:
//!   - `add` 走 `MarketplaceFetchRouter` 真 fetch(Git / File / Directory 三种),
//!     Github / Url 报 `Phase E stub`。
//!   - `remove` 仅清理受管理的缓存，保留目录来源的原始数据。
//!
//! ## 模块拆分
//! - [`marketplace`] — marketplace add / ls / remove / refresh
//! - [`tests`] — 单测
//!
//! 与 `zhuye mcp ...` 的设计对称;不触发跨进程热重载,末尾会提示用户
//! 重启 `zhuye exec`(交互式 TUI 见独立仓库 ZhuYe-CLI)。

pub mod marketplace;
#[cfg(test)]
mod tests;

// 重导出 marketplace 公共函数,保持向后兼容。
pub use marketplace::{
    marketplace_add, marketplace_discover, marketplace_ls, marketplace_refresh, marketplace_remove,
    skill_install,
};
// `load_known_marketplaces` 供本模块的 `install` 使用。
use marketplace::load_known_marketplaces;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
#[cfg(test)]
use zhuye_config::load_default;
use zhuye_config::{ZhuyeConfig, default_config_path};
use zhuye_plugin::state::PluginScope;
#[cfg(test)]
use zhuye_plugin::{InstalledPluginsFile, PluginManifest};
use zhuye_plugin::{PluginId, PluginManager};

use crate::commands::login;

/// 用户数据目录下的插件根目录，与运行时使用同一解析规则。
fn default_plugins_root() -> Option<PathBuf> {
    zhuye_plugin::default_plugins_root()
}

/// `~/.zhuye/plugins/marketplaces.json` —— Phase D 的 known marketplaces 持久化点。
fn default_marketplaces_path() -> Option<PathBuf> {
    default_plugins_root().map(|p| p.join("marketplaces.json"))
}

/// 解析不同安装作用域对应的插件状态根目录：
/// `Project` 落在 `<cwd>/.zhuye/plugins`；其余作用域落在用户级插件目录。
fn plugins_root_for_scope(scope: PluginScope) -> anyhow::Result<PathBuf> {
    if scope == PluginScope::Project {
        let cwd = std::env::current_dir().context("cannot determine current working directory")?;
        return Ok(cwd.join(".zhuye").join("plugins"));
    }
    default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))
}

/// 一次性 load manager(含当前工作区项目级插件合并) + config,失败报错并退出。
fn load_manager_and_config() -> anyhow::Result<(PluginManager, ZhuyeConfig)> {
    let root =
        default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))?;
    let cwd = std::env::current_dir().ok();
    let mgr = PluginManager::load_with_workspace(&root, cwd.as_deref())
        .with_context(|| format!("failed to load PluginManager at {}", root.display()))?;
    let cfg = login::load_for_update()?;
    Ok((mgr, cfg))
}

/// 把 cfg 写回 `~/.zhuye/config.toml`(复用 `login::write_config_to`)。
fn save_config(cfg: &ZhuyeConfig) -> anyhow::Result<()> {
    let path =
        default_config_path().ok_or_else(|| anyhow!("HOME unset; cannot locate config dir"))?;
    login::write_config_to(cfg, &path)?;
    Ok(())
}

/// `zhuye plugin install <path|plugin-id>` —— 复制本地 plugin 到 cache 并写 installed_plugins.json。
///
/// Phase D 自动分流:
/// - `<name>@<marketplace>` 形态 → 走 `install_from_marketplace`
///   (前提:`marketplace add` 已注册,plugin 在 marketplace manifest 里)
/// - 其他 → 走 `install_local`,默认 `marketplace = inline`
pub async fn install(path: &Path, scope: PluginScope) -> anyhow::Result<()> {
    let root = plugins_root_for_scope(scope)?;
    let mut mgr = PluginManager::load(&root)?;

    // 形态判断:`<name>@<marketplace>` 走 marketplace 路径。
    // 注意:`path` 在 clap 里是 PathBuf,但 plugin id 形态如 `demo@smoke-mkt`
    // 也能被 PathBuf 接受(只含 ASCII),所以我们用 OsStr 比较 + 解析。
    let id_str = path.to_string_lossy();
    if let Some((name, marketplace)) = id_str.split_once('@') {
        // 解析 plugin id(保留名允许 —— plugin id @ 后可以是 inline/builtin/任何 mkt)。
        let mkt_name = zhuye_plugin::MarketplaceName::parse(marketplace)
            .map_err(|e| anyhow!("invalid marketplace in '{id_str}': {e}"))?;
        // 从 known_marketplaces.json 拿 install_location。
        let mp_path = default_marketplaces_path()
            .ok_or_else(|| anyhow!("HOME unset; cannot resolve marketplaces.json path"))?;
        let known = load_known_marketplaces(&mp_path)?;
        let entry = known
            .marketplaces
            .get(&mkt_name)
            .ok_or_else(|| anyhow!("marketplace '{marketplace}' not registered; run `zhuye plugin marketplace add {marketplace} --from ...` first"))?;
        let cache_root = entry.install_location.clone();
        let report = mgr
            .install_from_marketplace(&known, &cache_root, &mkt_name, name, scope)
            .with_context(|| {
                format!("install from marketplace '{marketplace}' failed for '{name}'")
            })?;
        // Phase F:多行聚合报告,失败 exit 1。
        render_install_report(&report, marketplace);
        if !report.is_success() {
            std::process::exit(1);
        }
        return Ok(());
    }

    // 默认:本地路径 → install_local,marketplace = inline。
    let (id, entry) = mgr
        .install_local(path, &zhuye_plugin::MarketplaceName::inline(), scope)
        .with_context(|| format!("install failed for {}", path.display()))?;
    println!("installed {} -> {}", id, entry.install_path.display());
    println!("Restart `zhuye exec` to load capabilities.");
    Ok(())
}

/// `zhuye plugin install-release <name> [--repo <owner/repo>]` —— 从 GitHub Release 直装平台包。
///
/// `repo` 缺省按 `ZHUYE_PLUGIN_REPO` → `Asketisch/ZhuYe-Plugins` 解析；triple 缺省取宿主；
/// 校验和取自同一 Release 的 `SHA256SUMS.txt`,不一致即拒绝
/// (实现见 `zhuye_plugin::release`)。装完的 id 与本地直装一致(`<name>@inline`),
/// 摘要记入 `installed_plugins.json` 的 `checksum_sha256`。
pub async fn install_release(
    name: &str,
    repo: Option<&str>,
    tag: Option<&str>,
    triple: Option<&str>,
    api_base: Option<&str>,
    scope: PluginScope,
) -> anyhow::Result<()> {
    let env_repo = std::env::var(zhuye_plugin::PLUGIN_REPO_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let resolved_repo = repo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(env_repo)
        .unwrap_or_else(|| zhuye_plugin::DEFAULT_PLUGIN_REPO.to_string());
    let root = plugins_root_for_scope(scope)?;
    let mut mgr = PluginManager::load(&root)?;
    let mut locator = zhuye_plugin::ReleaseLocator::parse(&resolved_repo, tag)?;
    if let Some(api_base) = api_base {
        locator = locator.with_api_base(api_base);
    }
    let triple: &str = triple.unwrap_or(zhuye_plugin::host_target_triple());
    let installed = match zhuye_plugin::install_from_release(
        &mut mgr, &locator, name, triple, scope,
    )
    .await
    {
        Ok(installed) => installed,
        Err(error) => {
            // 结构化的摘要不一致:补一条可行动指引(重试下载 / 人工核对清单)。
            let error = anyhow::Error::from(error);
            let sums = zhuye_plugin::CHECKSUM_FILE;
            if error.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<zhuye_plugin::PluginError>(),
                    Some(zhuye_plugin::PluginError::ChecksumMismatch { .. })
                )
            }) {
                eprintln!(
                    "提示:下载件与 Release 的 {sums} 不一致,可能是下载损坏或附件被替换。\n\
                         请重试,或从 Release 页面核对 {sums} 后用 `zhuye plugin install <path>` 手动安装。"
                );
            }
            return Err(error.context(format!(
                "install-release failed for '{name}' ({triple}) from {resolved_repo}"
            )));
        }
    };
    let checksum = installed
        .entry
        .checksum_sha256
        .as_deref()
        .unwrap_or_default();
    println!(
        "installed {} {} -> {}",
        installed.id,
        installed.entry.version,
        installed.entry.install_path.display()
    );
    println!(
        "asset: {} ({} bytes, sha256 verified {}…)",
        installed.asset.name,
        installed.asset.size.unwrap_or(0),
        &checksum[..checksum.len().min(16)]
    );
    println!("Restart `zhuye exec` to load capabilities.");
    Ok(())
}

/// 渲染 `InstallReport` 到 stdout —— Phase F 多行聚合(成功 / 失败分块)。
///
/// 失败块非空时调用方应 `std::process::exit(1)`,本函数只负责打印。
fn render_install_report(report: &zhuye_plugin::InstallReport, marketplace: &str) {
    println!(
        "✓ installed {} (from marketplace '{}'):",
        report.summary(),
        marketplace
    );
    for (id, entry) in &report.installed {
        println!("  + {} -> {}", id, entry.install_path.display());
    }
    if !report.failed.is_empty() {
        println!("✗ failed {}:", report.failed.len());
        for f in &report.failed {
            println!("  - {} : {}", f.target, f.error);
        }
    }
    if !report.installed.is_empty() {
        println!("Restart `zhuye exec` to load capabilities.");
    }
}

/// `zhuye plugin list` —— 表格列出已装外部插件与内建 bundled 插件（含启用状态与 profile）。
pub fn list() -> anyhow::Result<()> {
    let (mgr, cfg) = load_manager_and_config()?;
    let enabled: HashSet<String> = cfg.plugins.enabled_plugins.iter().cloned().collect();
    let rows = mgr.list_with_enabled(&enabled);
    if rows.is_empty() {
        // 修复原因/依据:保留既有 `no plugins installed` 短语供 `tests/rust/cli_modules.sh` 校验外部安装列表为空。
        println!("(no plugins installed; run `zhuye plugin install <path>` to add one)");
    } else {
        println!(
            "{:<28}  {:<8}  {:<8}  {:<10}  {:<10}  installed_path",
            "id", "scope", "version", "status", "updated"
        );
        for (id, entry, on) in rows {
            let disabled = cfg.plugins.is_disabled(id.name());
            let status = if disabled {
                "disabled"
            } else if on {
                "enabled"
            } else {
                "installed"
            };
            let updated = entry.last_updated.format("%Y-%m-%d");
            println!(
                "{:<28}  {:<8}  {:<8}  {:<10}  {:<10}  {}",
                id,
                scope_label(entry.scope),
                entry.version,
                status,
                updated,
                entry.install_path.display()
            );
        }
    }
    println!();
    println!("Builtin bundled plugins (profile={}):", cfg.plugins.profile);
    println!(
        "{:<20}  {:<10}  {:<10}  {:<10}",
        "name", "default", "status", "source"
    );
    for &(name, default_on) in zhuye_plugin::BUNDLED_PLUGIN_DEFAULTS {
        let active = zhuye_plugin::bundled_plugin_enabled_with_profile(
            name,
            cfg.plugins.profile,
            &cfg.plugins.enabled_plugins,
            &cfg.plugins.disabled_plugins,
        );
        let status = if active {
            "enabled"
        } else if cfg.plugins.is_disabled(name) {
            "disabled"
        } else {
            "off"
        };
        let def_label = if default_on { "on" } else { "off" };
        println!("{:<20}  {:<10}  {:<10}  builtin", name, def_label, status);
    }
    Ok(())
}

/// `zhuye plugin info <id>` —— 单条详细(支持已装插件与内建 bundled 插件)。
pub fn info(id_str: &str) -> anyhow::Result<()> {
    let (mgr, cfg) = load_manager_and_config()?;
    let target = parse_id_or_bundled(id_str)?;
    if let Some(entry) = target.full_id.as_ref().and_then(|id| mgr.lookup_entry(id)) {
        let id = target.full_id.as_ref().expect("checked");
        // 修复原因/依据：PluginsSection::is_disabled 按 `@` 前的插件短名比对（与 list() 口径一致），
        // 传入带 `@marketplace` 的完整 id 会导致 info() 误判禁用状态。
        let disabled = cfg.plugins.is_disabled(id.name());
        let enabled = !disabled && cfg.plugins.is_enabled(id.as_str());
        let enabled_at = cfg
            .plugins
            .enabled_plugins
            .iter()
            .find(|p| *p == id.as_str())
            .cloned()
            .unwrap_or_default();
        println!("id            : {id}");
        println!("scope         : {}", scope_label(entry.scope));
        println!("version       : {}", entry.version);
        println!(
            "status        : {}",
            if disabled {
                "disabled"
            } else if enabled {
                "enabled"
            } else {
                "installed"
            }
        );
        println!("install_path  : {}", entry.install_path.display());
        println!(
            "installed_at  : {}",
            entry.installed_at.format("%Y-%m-%d %H:%M:%SZ")
        );
        println!(
            "last_updated  : {}",
            entry.last_updated.format("%Y-%m-%d %H:%M:%SZ")
        );
        if enabled {
            println!("enabled_in    : config.toml#plugins.enabled_plugins");
            println!("  └─ entry    : {enabled_at}");
        } else {
            println!("enabled_in    : (not in config.toml#plugins.enabled_plugins)");
        }
        return Ok(());
    }
    if zhuye_plugin::is_bundled_plugin(&target.short_name) {
        let name = &target.short_name;
        let default_on = zhuye_plugin::bundled_plugin_default_on(name);
        let active = zhuye_plugin::bundled_plugin_enabled_with_profile(
            name,
            cfg.plugins.profile,
            &cfg.plugins.enabled_plugins,
            &cfg.plugins.disabled_plugins,
        );
        println!("id              : {name}@builtin");
        println!("scope           : builtin");
        println!("profile         : {}", cfg.plugins.profile);
        println!("default_enabled : {default_on}");
        println!(
            "status          : {}",
            if active { "enabled" } else { "disabled" }
        );
        println!("explicit_disable: {}", cfg.plugins.is_disabled(name));
        return Ok(());
    }
    Err(anyhow!("plugin '{}' not installed", target.display))
}

/// `zhuye plugin enable <id>` —— 启用已安装插件或内建 bundled 插件；
/// 自动按插件短名清理 `disabled_plugins` 中的残留禁用条目。
pub fn enable(id_str: &str) -> anyhow::Result<()> {
    let (mgr, mut cfg) = load_manager_and_config()?;
    let target = parse_id_or_bundled(id_str)?;
    let is_bundled = zhuye_plugin::is_bundled_plugin(&target.short_name);
    let installed = target
        .full_id
        .as_ref()
        .is_some_and(|id| mgr.lookup_entry(id).is_some());
    // 非内建且未在磁盘安装，拒绝 enable。
    if !installed && !is_bundled {
        return Err(anyhow!(
            "plugin '{}' not installed; run `zhuye plugin install <path>` first",
            target.display
        ));
    }

    let mut changed = false;
    // 修复原因/依据：此前只按完整 `<name>@<marketplace>` 删除 `disabled_plugins`，若用户在
    // config.toml 中手写了裸名 `plan-mode`，`enable plan-mode@builtin` 会留下禁用残留。
    let before_disabled = cfg.plugins.disabled_plugins.len();
    cfg.plugins
        .disabled_plugins
        .retain(|p| p.split('@').next() != Some(target.short_name.as_str()));
    if cfg.plugins.disabled_plugins.len() != before_disabled {
        changed = true;
    }

    let need_enabled_entry = installed
        || !zhuye_plugin::bundled_plugin_default_on(&target.short_name)
        || cfg.plugins.profile == zhuye_protocol::PluginProfile::Pure;
    if need_enabled_entry {
        let entry_key = target
            .full_id
            .as_ref()
            .map_or_else(|| target.short_name.clone(), ToString::to_string);
        let already = if is_bundled {
            cfg.plugins
                .enabled_plugins
                .iter()
                .any(|p| p.split('@').next() == Some(target.short_name.as_str()))
        } else {
            cfg.plugins.enabled_plugins.iter().any(|p| p == &entry_key)
        };
        if !already {
            cfg.plugins.enabled_plugins.push(entry_key);
            changed = true;
        }
    }

    if changed {
        save_config(&cfg)?;
    }
    println!("enabled {} (config.toml updated)", target.display);
    println!("Restart `zhuye exec` to load capabilities.");
    Ok(())
}

/// `zhuye plugin disable <id>` —— 按短名清理 `enabled_plugins`，对所有内建 bundled
/// 插件（支持裸名与 `<name>@builtin`）写入 `disabled_plugins` 实现明确关闭。
pub fn disable(id_str: &str) -> anyhow::Result<()> {
    let (_mgr, mut cfg) = load_manager_and_config()?;
    let target = parse_id_or_bundled(id_str)?;
    let is_bundled = zhuye_plugin::is_bundled_plugin(&target.short_name);

    let before = cfg.plugins.enabled_plugins.len();
    if is_bundled {
        cfg.plugins
            .enabled_plugins
            .retain(|p| p.split('@').next() != Some(target.short_name.as_str()));
    } else if let Some(id) = &target.full_id {
        let key = id.to_string();
        cfg.plugins.enabled_plugins.retain(|p| p != &key);
    }
    let removed_from_enabled = cfg.plugins.enabled_plugins.len() != before;

    let added_to_disabled = if is_bundled {
        if !cfg.plugins.is_disabled(&target.short_name) {
            cfg.plugins
                .disabled_plugins
                .push(target.storage_disable_key.clone());
            true
        } else {
            false
        }
    } else {
        false
    };
    if removed_from_enabled || added_to_disabled {
        save_config(&cfg)?;
    }
    if added_to_disabled {
        // 门控与内建插件默认开:靠 disabled_plugins 关闭。
        println!(
            "disabled {} (added to config.toml#plugins.disabled_plugins)",
            target.display
        );
    } else if removed_from_enabled {
        println!("disabled {} (removed from enabled_plugins)", target.display);
    } else {
        println!(
            "{} was not in config.toml#plugins.enabled_plugins (no-op)",
            target.display
        );
    }
    println!("Restart `zhuye exec` to unload capabilities.");
    Ok(())
}

/// `zhuye plugin uninstall <id>` —— 双写:installed + enabled。
///
/// Managed scope 拒绝(由 `PluginManager::uninstall` 拦截)。
pub fn uninstall(id_str: &str, scope: PluginScope, yes: bool) -> anyhow::Result<()> {
    let root = plugins_root_for_scope(scope)?;
    let mut mgr = PluginManager::load(&root)?;
    let id = parse_id(id_str)?;
    if !yes {
        eprint!("uninstall {id} ({} scope)? [y/N] ", scope_label(scope));
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !line.trim().eq_ignore_ascii_case("y") {
            println!("aborted");
            return Ok(());
        }
    }
    let mut cfg = login::load_for_update()?;
    mgr.uninstall(&id, scope)
        .with_context(|| format!("uninstall failed for {id}"))?;

    // 同时从 enabled_plugins / disabled_plugins 中清理。
    let key = id.to_string();
    let before = cfg.plugins.enabled_plugins.len() + cfg.plugins.disabled_plugins.len();
    cfg.plugins.enabled_plugins.retain(|p| p != &key);
    cfg.plugins.disabled_plugins.retain(|p| p != &key);
    if cfg.plugins.enabled_plugins.len() + cfg.plugins.disabled_plugins.len() != before {
        save_config(&cfg)?;
    }
    println!("uninstalled {id}");
    Ok(())
}

/// `zhuye plugin show <id>` —— 打印 manifest 原文（支持 `plugin.toml` / `.claude-plugin/plugin.json` 与 `@builtin` 内建插件）。
pub fn show_manifest(id_str: &str) -> anyhow::Result<()> {
    let (mgr, cfg) = load_manager_and_config()?;
    let target = parse_id_or_bundled(id_str)?;
    if let Some(entry) = target.full_id.as_ref().and_then(|id| mgr.lookup_entry(id)) {
        let manifest_path = zhuye_plugin::PluginManifest::find_in_dir(&entry.install_path)
            .ok_or_else(|| {
                anyhow!(
                    "manifest missing under {}; expected plugin.toml or .claude-plugin/plugin.json",
                    entry.install_path.display()
                )
            })?;
        let text = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?;
        println!("[{}]", manifest_path.display());
        print!("{text}");
        return Ok(());
    }
    if zhuye_plugin::is_bundled_plugin(&target.short_name) {
        let name = &target.short_name;
        let default_on = zhuye_plugin::bundled_plugin_default_on(name);
        let active = zhuye_plugin::bundled_plugin_enabled_with_profile(
            name,
            cfg.plugins.profile,
            &cfg.plugins.enabled_plugins,
            &cfg.plugins.disabled_plugins,
        );
        println!("[builtin:{name}@builtin]");
        println!("name = \"{name}\"");
        println!("scope = \"builtin\"");
        println!("profile = \"{}\"", cfg.plugins.profile);
        println!("default_enabled = {default_on}");
        println!("enabled = {active}");
        if let Some(cfg_val) = cfg.plugins.config.get(name) {
            println!("config = {cfg_val}");
        }
        return Ok(());
    }
    Err(anyhow!("plugin '{}' not installed", target.display))
}

/// `zhuye plugin validate <path> [--strict]` —— 校验插件目录的 manifest（未知字段、越界路径、重复 ID 与配置默认值约束）。
pub fn validate(path: &Path, strict: bool) -> anyhow::Result<()> {
    let issues = zhuye_plugin::PluginManifest::validate_dir(path)
        .with_context(|| format!("failed to validate plugin at {}", path.display()))?;
    let mut err_count = 0usize;
    let mut warn_count = 0usize;
    for issue in &issues {
        let level = match issue.severity {
            zhuye_plugin::ManifestIssueSeverity::Error => {
                err_count += 1;
                "ERROR"
            }
            zhuye_plugin::ManifestIssueSeverity::Warning => {
                warn_count += 1;
                "WARN"
            }
        };
        println!("[{level}] {}: {}", issue.field, issue.message);
    }
    if err_count > 0 || (strict && warn_count > 0) {
        return Err(anyhow!(
            "plugin validation failed: {err_count} error(s), {warn_count} warning(s)"
        ));
    }
    println!(
        "ok: {} ({err_count} error(s), {warn_count} warning(s))",
        path.display()
    );
    Ok(())
}

/// `zhuye plugin new <name> [--template declarative|wasm-rust|mcp] [--dir <parent>]` —— 生成插件脚手架。
pub fn scaffold_new(name: &str, template: &str, parent_dir: &Path) -> anyhow::Result<PathBuf> {
    let trimmed = name.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(anyhow!(
            "invalid plugin name '{name}': use lowercase letters, digits, '-' or '_'"
        ));
    }
    let root = parent_dir.join(&trimmed);
    if root.exists() {
        return Err(anyhow!(
            "target directory already exists: {}",
            root.display()
        ));
    }
    let tmpl = template.trim().to_ascii_lowercase();
    match tmpl.as_str() {
        "declarative" => {
            std::fs::create_dir_all(root.join("commands"))?;
            std::fs::create_dir_all(root.join("skills").join(&trimmed))?;
            std::fs::create_dir_all(root.join("hooks"))?;
            std::fs::write(
                root.join("plugin.toml"),
                format!(
                    "name = \"{trimmed}\"\nversion = \"0.1.0\"\ndescription = \"{trimmed} plugin\"\ncommands = \"./commands\"\nskills = \"./skills\"\nhooks = \"./hooks/hooks.json\"\n"
                ),
            )?;
            std::fs::write(
                root.join("commands/hello.md"),
                "---\ndescription: 示例命令\n---\n你好，$ARGUMENTS！\n",
            )?;
            std::fs::write(
                root.join("skills").join(&trimmed).join("SKILL.md"),
                format!(
                    "---\nname: {trimmed}\ndescription: {trimmed} 示例技能\n---\n\n在此编写按需加载的操作手册。\n"
                ),
            )?;
            std::fs::write(root.join("hooks/hooks.json"), "{\n  \"hooks\": {}\n}\n")?;
        }
        "wasm-rust" => {
            std::fs::create_dir_all(root.join("src"))?;
            std::fs::create_dir_all(root.join("bin"))?;
            let crate_name = trimmed.replace('-', "_");
            std::fs::write(
                root.join("plugin.toml"),
                format!(
                    "name = \"{trimmed}\"\nversion = \"0.1.0\"\ndescription = \"{trimmed} WASM plugin\"\n\n[[wasm_tools]]\npath = \"bin/{crate_name}.wasm\"\nname = \"{crate_name}_tool\"\ndescription = \"示例 WASM 工具\"\n\n[permissions]\nnetwork_allowlist = []\npersist_kv = false\n"
                ),
            )?;
            std::fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{trimmed}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\nwit-bindgen = \"0.40\"\n\n[workspace]\n"
                ),
            )?;
            std::fs::write(
                root.join("src/lib.rs"),
                "// 使用 `zhuye:plugin/zhuye-tool@0.3.0` 世界实现并编译至 wasm32-wasip2\n// 参见 docs/plugins/dev-guide.md §4。\n",
            )?;
        }
        "mcp" => {
            std::fs::create_dir_all(root.join("bin"))?;
            std::fs::write(
                root.join("plugin.toml"),
                format!(
                    "name = \"{trimmed}\"\nversion = \"0.1.0\"\ndescription = \"{trimmed} MCP plugin\"\nmcp_servers = \"./.mcp.json\"\n"
                ),
            )?;
            std::fs::write(
                root.join(".mcp.json"),
                format!(
                    "{{\n  \"mcpServers\": {{\n    \"{trimmed}\": {{\n      \"command\": \"${{PLUGIN_ROOT}}/bin/{trimmed}-mcp\",\n      \"args\": [],\n      \"timeout_secs\": 30\n    }}\n  }}\n}}\n"
                ),
            )?;
        }
        other => {
            return Err(anyhow!(
                "unknown template '{other}': expected declarative, wasm-rust, or mcp"
            ));
        }
    }
    println!("created {tmpl} plugin scaffold at {}", root.display());
    println!("Run `zhuye plugin validate {}` to verify.", root.display());
    Ok(root)
}

// ── marketplace 子命令(Phase D)────────────────────────

/// `zhuye plugin marketplace ls` —— 列已知 marketplace。
fn format_marketplace_source(src: &zhuye_plugin::manifest::MarketplaceSource) -> String {
    use zhuye_plugin::manifest::MarketplaceSource;
    match src {
        MarketplaceSource::Github { repo, .. } => format!("github:{repo}"),
        MarketplaceSource::Git { url, .. } => format!("git:{url}"),
        MarketplaceSource::Url { url, .. } => format!("url:{url}"),
        MarketplaceSource::File { path } => format!("file:{}", path.display()),
        MarketplaceSource::Directory { path } => format!("directory:{}", path.display()),
    }
}

// ── 共享辅助函数 ────────────────────────────────────────────────────

/// 把字符串解析成 `PluginId`,错误转 anyhow。
///
/// 用 `PluginId::parse_user_input`(宽松)而不是 `PluginId::parse`,
/// 因为 CLI 允许保留 marketplace 名(`inline` / `builtin`)—— 这两个对
/// 应本地 install 与 builtin 插件,是合法的 plugin id 形态。
fn parse_id(s: &str) -> anyhow::Result<PluginId> {
    PluginId::parse_user_input(s).map_err(|e| anyhow!("invalid plugin id '{s}': {e}"))
}

struct ParsedPluginTarget {
    full_id: Option<PluginId>,
    short_name: String,
    display: String,
    storage_disable_key: String,
}

/// 解析 `<name>@<marketplace>` 或裸内建插件名（如 `"plan-mode"`）。
fn parse_id_or_bundled(s: &str) -> anyhow::Result<ParsedPluginTarget> {
    if !s.contains('@') && zhuye_plugin::is_bundled_plugin(s) {
        let full_id = PluginId::parse_user_input(&format!("{s}@builtin")).ok();
        return Ok(ParsedPluginTarget {
            full_id,
            short_name: s.to_string(),
            display: s.to_string(),
            storage_disable_key: s.to_string(),
        });
    }
    let id = parse_id(s)?;
    let short_name = id.name().to_string();
    let display = id.to_string();
    Ok(ParsedPluginTarget {
        storage_disable_key: display.clone(),
        full_id: Some(id),
        short_name,
        display,
    })
}

/// 把 scope enum 格式化为 short label。
fn scope_label(scope: PluginScope) -> &'static str {
    match scope {
        PluginScope::Managed => "managed",
        PluginScope::User => "user",
        PluginScope::Project => "project",
        PluginScope::Local => "local",
    }
}

/// UTF-8 字符级截断到 `max_chars`,超出追加 `…`。与 mcp.rs 同款。
fn truncate(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, c) in s.chars().enumerate() {
        if count >= max_chars.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(c);
    }
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        out
    }
}

// ── 单元测试 ──────────────────────────────────────────────────────────
