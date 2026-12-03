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
//! 重启 `zhuye exec`(交互式 TUI 见独立仓库 Zhuye-TUI)。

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

/// 一次性 load manager + config,失败报错并退出。
fn load_manager_and_config() -> anyhow::Result<(PluginManager, ZhuyeConfig)> {
    let root =
        default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))?;
    let mgr = PluginManager::load(&root)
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
    let root =
        default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))?;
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

/// `zhuye plugin list` —— 表格列出已装 + 是否启用。
pub fn list() -> anyhow::Result<()> {
    let (mgr, cfg) = load_manager_and_config()?;
    let enabled: HashSet<String> = cfg.plugins.enabled_plugins.iter().cloned().collect();
    let rows = mgr.list_with_enabled(&enabled);
    if rows.is_empty() {
        println!("(no plugins installed; run `zhuye plugin install <path>` to add one)");
        return Ok(());
    }
    println!(
        "{:<28}  {:<8}  {:<8}  {:<10}  {:<10}  installed_path",
        "id", "scope", "version", "status", "updated"
    );
    for (id, entry, on) in rows {
        let status = if on { "enabled" } else { "installed" };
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
    Ok(())
}

/// `zhuye plugin info <id>` —— 单条详细(对齐 `zhuye mcp show`)。
pub fn info(id_str: &str) -> anyhow::Result<()> {
    let (mgr, cfg) = load_manager_and_config()?;
    let id = parse_id(id_str)?;
    let Some(entry) = mgr.lookup_entry(&id) else {
        return Err(anyhow!("plugin '{id}' not installed"));
    };
    let enabled = cfg.plugins.is_enabled(id.as_str());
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
        if enabled { "enabled" } else { "installed" }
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
    Ok(())
}

/// `zhuye plugin enable <id>` —— 写 ZhuyeConfig.plugins.enabled_plugins;
/// 若此前被显式禁用(默认开的门控插件),同时从 disabled_plugins 移除。
pub fn enable(id_str: &str) -> anyhow::Result<()> {
    let (mgr, mut cfg) = load_manager_and_config()?;
    let id = parse_id(id_str)?;
    // 校验 installed(否则 enable 一个不存在的 plugin 没意义)。
    if mgr.lookup_entry(&id).is_none() {
        return Err(anyhow!(
            "plugin '{id}' not installed; run `zhuye plugin install <path>` first"
        ));
    }
    let key = id.to_string();
    let mut changed = false;
    if !cfg.plugins.enabled_plugins.iter().any(|p| p == &key) {
        cfg.plugins.enabled_plugins.push(key.clone());
        changed = true;
    }
    // 门控插件可能先被 disable(进了 disabled_plugins)再 enable ——
    // 从禁用表移除,恢复默认/启用语义。
    let before_disabled = cfg.plugins.disabled_plugins.len();
    cfg.plugins.disabled_plugins.retain(|p| p != &key);
    if cfg.plugins.disabled_plugins.len() != before_disabled {
        changed = true;
    }
    if changed {
        save_config(&cfg)?;
    }
    println!("enabled {id} (added to config.toml#plugins.enabled_plugins)");
    println!("Restart `zhuye exec` to load capabilities.");
    Ok(())
}

/// `zhuye plugin disable <id>` —— 从 enabled_plugins 移除;**仅对门控型
/// bundled 插件**(web-search / notebook / goal-queue 等,查
/// `is_bundled_plugin`)同时写入 disabled_plugins —— 对默认开插件仅移出
/// enabled 是 no-op(默认开不依赖 enabled 列表)。marketplace / 第三方
/// 插件保持旧语义:只从 enabled 移除,不留禁用痕迹。
pub fn disable(id_str: &str) -> anyhow::Result<()> {
    let (_mgr, mut cfg) = load_manager_and_config()?;
    let id = parse_id(id_str)?;
    let key = id.to_string();
    let before = cfg.plugins.enabled_plugins.len();
    cfg.plugins.enabled_plugins.retain(|p| p != &key);
    let removed_from_enabled = cfg.plugins.enabled_plugins.len() != before;
    // 仅门控插件写入显式禁用表(幂等);非门控插件写禁用表没有判定
    // 消费方,只会在卸载后的 config dump 里留残迹。
    let added_to_disabled = if zhuye_plugin::is_bundled_plugin(id.name()) {
        if !cfg.plugins.disabled_plugins.iter().any(|p| p == &key) {
            cfg.plugins.disabled_plugins.push(key);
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
        // 门控插件默认开:不依赖 enabled 列表,靠 disabled_plugins 关闭。
        println!("disabled {id} (added to config.toml#plugins.disabled_plugins)");
    } else if removed_from_enabled {
        println!("disabled {id} (removed from enabled_plugins)");
    } else {
        println!("{id} was not in config.toml#plugins.enabled_plugins (no-op)");
    }
    println!("Restart `zhuye exec` to unload capabilities.");
    Ok(())
}

/// `zhuye plugin uninstall <id>` —— 双写:installed + enabled。
///
/// Managed scope 拒绝(由 `PluginManager::uninstall` 拦截)。
pub fn uninstall(id_str: &str, scope: PluginScope, yes: bool) -> anyhow::Result<()> {
    let root =
        default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))?;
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

/// `zhuye plugin show <id>` —— 打印 manifest 原文(toml 格式)。
pub fn show_manifest(id_str: &str) -> anyhow::Result<()> {
    let root =
        default_plugins_root().ok_or_else(|| anyhow!("HOME unset; cannot locate plugins dir"))?;
    let mgr = PluginManager::load(&root)?;
    let id = parse_id(id_str)?;
    let entry = mgr
        .lookup_entry(&id)
        .ok_or_else(|| anyhow!("plugin '{id}' not installed"))?;
    let manifest_path = entry.install_path.join("plugin.toml");
    if !manifest_path.exists() {
        return Err(anyhow!(
            "manifest missing at {}; plugin cache may be corrupted",
            manifest_path.display()
        ));
    }
    let text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("read {}", manifest_path.display()))?;
    println!("[{}]", manifest_path.display());
    print!("{text}");
    Ok(())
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
