//! `zhuye plugin ...` 单测。整体迁自原 `plugin.rs` 内联 `#[cfg(test)] mod tests`。

use super::*;
use crate::plugin::marketplace::load_known_marketplaces;
use crate::test_home::{lock_home, set_home as reclaim_home};
use std::fs;
use tempfile::TempDir;

/// 构造最小可装 plugin fixture(给 install / list / enable 路径用)。
fn make_plugin(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        format!("name = \"{name}\"\nversion = \"1.0.0\"\ndescription = \"test plugin\"\n"),
    )
    .unwrap();
    dir
}

/// 单元层:truncate 行为与 mcp.rs 镜像。
#[test]
fn truncate_helper_works() {
    assert_eq!(truncate("abc", 4), "abc");
    assert_eq!(truncate("abcdefgh", 4), "abc…");
    assert_eq!(truncate("", 4), "");
}

/// 单元层:`render_install_report` 在全成功场景只打印 ✓ 块。
#[test]
fn render_install_report_success_only_prints_installed_block() {
    let mut report = zhuye_plugin::InstallReport::default();
    let id = PluginId::new("demo", "smoke-mkt").unwrap();
    let entry = zhuye_plugin::state::InstallationEntry {
        scope: PluginScope::User,
        install_path: std::path::PathBuf::from("/tmp/cache/smoke-mkt/demo/1.0.0"),
        version: "1.0.0".into(),
        installed_at: zhuye_plugin::state_now(),
        last_updated: zhuye_plugin::state_now(),
        git_commit_sha: None,
        checksum_sha256: None,
        dir_checksum_sha256: None,
    };
    report.installed.push((id, entry));
    // 抓 stdout → 用 `print!` 重新写,验证块存在。
    // 这里只验证不 panic 且不打印 ✗ 块(`failed` 为空跳过)。
    render_install_report(&report, "smoke-mkt");
    // assert! 取代:`is_success()` 必须为 true,且 `failed` 为空。
    assert!(report.is_success());
    assert!(report.failed.is_empty());
}

/// 单元层:`render_install_report` 混合场景:成功 + 失败都打印。
#[test]
fn render_install_report_mixed_prints_both_blocks() {
    let mut report = zhuye_plugin::InstallReport::default();
    let id = PluginId::new("demo", "smoke-mkt").unwrap();
    let entry = zhuye_plugin::state::InstallationEntry {
        scope: PluginScope::User,
        install_path: std::path::PathBuf::from("/tmp/cache/smoke-mkt/demo/1.0.0"),
        version: "1.0.0".into(),
        installed_at: zhuye_plugin::state_now(),
        last_updated: zhuye_plugin::state_now(),
        git_commit_sha: None,
        checksum_sha256: None,
        dir_checksum_sha256: None,
    };
    report.installed.push((id, entry));
    report.failed.push(zhuye_plugin::PluginInstallFailure {
        target: "ghost@smoke-mkt".to_string(),
        error: zhuye_plugin::PluginError::NotInstalled("ghost".into()),
    });
    render_install_report(&report, "smoke-mkt");
    assert!(!report.is_success());
    assert_eq!(report.installed.len(), 1);
    assert_eq!(report.failed.len(), 1);
}

/// 单元层:scope label 不变。
#[test]
fn scope_label_maps_all_variants() {
    assert_eq!(scope_label(PluginScope::Managed), "managed");
    assert_eq!(scope_label(PluginScope::User), "user");
    assert_eq!(scope_label(PluginScope::Project), "project");
    assert_eq!(scope_label(PluginScope::Local), "local");
}

/// 单元层:parse_id 接受标准 plugin id。
#[test]
fn parse_id_accepts_standard_id() {
    let id = parse_id("demo@inline").unwrap();
    assert_eq!(id.as_str(), "demo@inline");
}

/// 单元层:parse_id 拒绝非法 id。
#[test]
fn parse_id_rejects_invalid() {
    let err = parse_id("Bad Name@inline").unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("invalid plugin id"), "got: {msg}");
}

/// 端到端:install → list → enable → list(显示 enabled)→ disable → uninstall。
/// 走真 IO(用 HOME 重定向到 tmpdir)。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn install_enable_disable_uninstall_round_trip() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 准备 plugin fixture(make_plugin 已用单一 tab 缩进,直接用即可)。
    let src = make_plugin(&home.path().join("src"), "demo");

    // 1. 安装插件
    install(&src, PluginScope::User).await.unwrap();
    let (mgr, _cfg) = load_manager_and_config().unwrap();
    let id = PluginId::inline("demo").unwrap();
    assert!(mgr.lookup_entry(&id).is_some(), "installed entry missing");

    // 2. list → 显示 installed,1 条
    list().unwrap();
    // list 只 print,不返回值;从 state 读。
    let enabled_empty: HashSet<String> = HashSet::new();
    let rows = mgr.list_with_enabled(&enabled_empty);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, id);

    // 3. 启用插件
    enable("demo@inline").unwrap();
    let cfg = load_default();
    assert!(cfg.plugins.is_enabled("demo@inline"));

    // 4. 列表应显示 enabled=true
    let enabled_set: HashSet<String> = cfg.plugins.enabled_plugins.iter().cloned().collect();
    let rows2 = mgr.list_with_enabled(&enabled_set);
    assert!(rows2.iter().any(|(pid, _, on)| pid == &id && *on));

    // 5. 停用插件
    disable("demo@inline").unwrap();
    let cfg = load_default();
    assert!(!cfg.plugins.is_enabled("demo@inline"));

    // 6. uninstall(yes 跳过提示)
    uninstall("demo@inline", PluginScope::User, true).unwrap();
    let (mgr2, cfg2) = load_manager_and_config().unwrap();
    assert!(mgr2.lookup_entry(&id).is_none());
    assert!(!cfg2.plugins.is_enabled("demo@inline"));
}

/// enable 未知 plugin 报错。
#[test]
fn enable_unknown_plugin_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = enable("ghost@inline").unwrap_err();
    assert!(format!("{err}").contains("not installed"));
}

/// disable 不在 enabled 列表的 plugin 不报错(no-op 文案)。
#[test]
fn disable_not_enabled_is_noop() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    // 没 install 直接 disable → 应 no-op(不报错)。
    disable("ghost@inline").unwrap();
}

/// uninstall 未知 plugin 报错。
#[test]
fn uninstall_unknown_plugin_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = uninstall("ghost@inline", PluginScope::User, true).unwrap_err();
    assert!(format!("{err}").contains("uninstall failed"));
}

/// info 对未装 plugin 报错。
#[test]
fn info_unknown_plugin_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = info("ghost@inline").unwrap_err();
    assert!(format!("{err}").contains("not installed"));
}

/// info 对已装 plugin 返回完整文本(只需不 panic)。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn info_installed_plugin_does_not_panic() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let src = make_plugin(&home.path().join("src"), "demo");
    install(&src, PluginScope::User).await.unwrap();
    info("demo@inline").unwrap();
}

/// show_manifest 找不到 manifest 时报错。
#[test]
fn show_missing_manifest_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    // 直接构造一份 installed_plugins.json 指向空目录。
    let plugins_root = default_plugins_root().unwrap();
    fs::create_dir_all(&plugins_root).unwrap();
    let mgr_path = plugins_root.join("installed_plugins.json");
    let id = PluginId::inline("ghost").unwrap();
    let entry = zhuye_plugin::state::InstallationEntry {
        scope: PluginScope::User,
        install_path: home.path().join("nowhere"),
        version: "1.0.0".into(),
        installed_at: zhuye_plugin::state_now(),
        last_updated: zhuye_plugin::state_now(),
        git_commit_sha: None,
        checksum_sha256: None,
        dir_checksum_sha256: None,
    };
    let mut f = InstalledPluginsFile::new();
    f.upsert(id, entry);
    fs::write(&mgr_path, serde_json::to_string_pretty(&f).unwrap()).unwrap();

    let err = show_manifest("ghost@inline").unwrap_err();
    assert!(format!("{err}").contains("manifest missing"));
}

/// show_manifest 找到 manifest 时打印其内容。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn show_manifest_prints_content() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let src = make_plugin(&home.path().join("src"), "demo");
    install(&src, PluginScope::User).await.unwrap();
    show_manifest("demo@inline").unwrap();
}

/// marketplace_ls 空表不 panic。
#[test]
fn marketplace_ls_empty_does_not_panic() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    marketplace_ls().unwrap();
}

/// marketplace_add directory 真接通 —— 准备一个本地 marketplace 根目录,
/// 调 marketplace_add --from directory --path <root>,验证 known_marketplaces.json
/// 写入且 .claude-plugin/marketplace.json 被 find_in_dir 找到。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_directory_writes_known_marketplaces() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. 准备 marketplace fixture
    let mkt_root = home.path().join("local-mkt");
    fs::create_dir_all(mkt_root.join(".claude-plugin")).unwrap();
    let plugin_dir = mkt_root.join("plugins").join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.toml"),
        "name = \"demo\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        mkt_root.join(".claude-plugin").join("marketplace.json"),
        r#"{
                "name": "local-mkt",
                "owner": { "name": "Local" },
                "plugins": [
                    {
                        "name": "demo",
                        "version": "1.0.0",
                        "source": { "source": "directory", "path": "./plugins/demo" }
                    }
                ]
            }"#,
    )
    .unwrap();

    // 2. marketplace_add 真接通
    marketplace_add(
        "local-mkt",
        crate::MarketplaceSourceKind::Directory,
        None,
        None,
        None,
        None,
        Some(mkt_root.to_str().unwrap()),
    )
    .await
    .unwrap();

    // 3. 验证 known_marketplaces.json
    let mp_path = default_marketplaces_path().unwrap();
    let f = load_known_marketplaces(&mp_path).unwrap();
    assert!(
        f.marketplaces
            .contains_key(&zhuye_plugin::MarketplaceName::parse("local-mkt").unwrap())
    );
}

/// marketplace_add file 真接通 —— 把单文件 marketplace.json 复制到 cache。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_file_copies_into_cache_subdir() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    let src_json = home.path().join("marketplace.json");
    fs::write(
        &src_json,
        r#"{"name":"file-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();

    marketplace_add(
        "file-mkt",
        crate::MarketplaceSourceKind::File,
        None,
        None,
        None,
        None,
        Some(src_json.to_str().unwrap()),
    )
    .await
    .unwrap();

    // cache 应有 .claude-plugin/marketplace.json
    let cache_dir = home
        .path()
        .join(".zhuye")
        .join("plugins")
        .join("marketplaces")
        .join("file-mkt");
    assert!(
        cache_dir
            .join(".claude-plugin")
            .join("marketplace.json")
            .exists()
    );
    marketplace_remove("file-mkt").unwrap();
    assert!(!cache_dir.exists());
    assert!(src_json.exists(), "原始清单不能随托管缓存删除");
}

/// marketplace_add github 缺 --repo 报错(Phase E 起真的接,先校验 flag)。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_github_requires_repo() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_add(
        "x",
        crate::MarketplaceSourceKind::Github,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("--repo"));
}

/// marketplace_add url 缺 --url 报错。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_url_requires_url_flag() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_add(
        "x",
        crate::MarketplaceSourceKind::Url,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("--url"));
}

/// marketplace_add url 接 wiremock 本地 server,真 GET → 写 known_marketplaces.json。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_url_works_against_local_mock() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/m.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"name":"http-mkt","owner":{"name":"X"},"plugins":[]}"#),
        )
        .mount(&server)
        .await;

    // 修复原因/依据：生产 marketplace_add 默认启用 SSRF 防护拒绝回环地址，
    // 本测试显式注入仅在 test-loopback 特性下可用的本地路由器验证 mock 拉取链路。
    let router = zhuye_plugin::marketplace::MarketplaceFetchRouter::new_for_local_test();
    crate::plugin::marketplace::marketplace_add_with_router(
        "http-mkt",
        crate::MarketplaceSourceKind::Url,
        None,
        Some(&format!("{}/m.json", server.uri())),
        None,
        None,
        None,
        &router,
    )
    .await
    .unwrap();

    // cache 应有 .claude-plugin/marketplace.json
    let cache_dir = home
        .path()
        .join(".zhuye")
        .join("plugins")
        .join("marketplaces")
        .join("http-mkt");
    assert!(
        cache_dir
            .join(".claude-plugin")
            .join("marketplace.json")
            .exists()
    );
}

/// 生产入口 `marketplace_add` 必须默认拒绝 127.0.0.1 回环地址，防 SSRF。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_url_blocks_loopback_by_default() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/m.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"name":"http-mkt","owner":{"name":"X"},"plugins":[]}"#),
        )
        .mount(&server)
        .await;

    let err = marketplace_add(
        "http-mkt",
        crate::MarketplaceSourceKind::Url,
        None,
        Some(&format!("{}/m.json", server.uri())),
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("拒绝访问内网/保留地址"),
        "unexpected err: {err:#}"
    );
}

/// marketplace_refresh 不带 --name → 走 refresh_all。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_refresh_all_no_markets_noop() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    // 无 known_marketplaces.json → 走 "(no marketplaces configured)"。
    marketplace_refresh(None).await.unwrap();
}

/// marketplace_refresh 指定不存在的 name → 报错。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_refresh_unknown_name_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_refresh(Some("ghost")).await.unwrap_err();
    assert!(format!("{err}").contains("not registered"));
}

/// marketplace_refresh 已知 directory marketplace → OK。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_refresh_known_directory_succeeds() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. marketplace_add directory(让 known_marketplaces 写入)。
    let mkt_root = home.path().join("d-mkt");
    fs::create_dir_all(mkt_root.join(".claude-plugin")).unwrap();
    fs::write(
        mkt_root.join(".claude-plugin").join("marketplace.json"),
        r#"{"name":"d-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();
    marketplace_add(
        "d-mkt",
        crate::MarketplaceSourceKind::Directory,
        None,
        None,
        None,
        None,
        Some(mkt_root.to_str().unwrap()),
    )
    .await
    .unwrap();

    // 2. marketplace_refresh 应 OK(directory no-op)。
    marketplace_refresh(Some("d-mkt")).await.unwrap();
}

/// marketplace_add git 但缺 --url 报错。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_git_requires_url() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_add(
        "x",
        crate::MarketplaceSourceKind::Git,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("--url"));
}

/// marketplace_add directory 但缺 --path 报错。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_directory_requires_path() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_add(
        "x",
        crate::MarketplaceSourceKind::Directory,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("--path"));
}

/// marketplace_add 非法名字(inline)拒绝。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_rejects_reserved_name() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let mkt_root = home.path().join("dummy");
    fs::create_dir_all(mkt_root.join(".claude-plugin")).unwrap();
    fs::write(
        mkt_root.join(".claude-plugin").join("marketplace.json"),
        "{}",
    )
    .unwrap();
    let err = marketplace_add(
        "inline",
        crate::MarketplaceSourceKind::Directory,
        None,
        None,
        None,
        None,
        Some(mkt_root.to_str().unwrap()),
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("invalid marketplace name"));
}

/// 目录来源是用户原始目录，移除注册时不得删除目录及其中的数据。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_remove_preserves_directory_source() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. add 一个 directory marketplace —— install_location = source.path
    let mkt_root = home.path().join("purge-mkt");
    fs::create_dir_all(mkt_root.join(".claude-plugin")).unwrap();
    fs::write(
        mkt_root.join(".claude-plugin").join("marketplace.json"),
        r#"{"name":"purge-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();
    marketplace_add(
        "purge-mkt",
        crate::MarketplaceSourceKind::Directory,
        None,
        None,
        None,
        None,
        Some(mkt_root.to_str().unwrap()),
    )
    .await
    .unwrap();

    let sentinel = mkt_root.join("personal-data.txt");
    fs::write(&sentinel, "keep this").unwrap();
    marketplace_remove("purge-mkt").unwrap();
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep this");
    assert!(mkt_root.join(".claude-plugin/marketplace.json").exists());
    assert!(
        load_known_marketplaces(&default_marketplaces_path().unwrap())
            .unwrap()
            .marketplaces
            .is_empty()
    );
}

/// 损坏或被修改的注册记录不得将缓存清理指向用户目录。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_remove_preserves_unowned_record_path() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let manifest = home.path().join("marketplace.json");
    fs::write(
        &manifest,
        r#"{"name":"file-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();
    marketplace_add(
        "file-mkt",
        crate::MarketplaceSourceKind::File,
        None,
        None,
        None,
        None,
        Some(manifest.to_str().unwrap()),
    )
    .await
    .unwrap();

    let outside = home.path().join("personal");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("sentinel"), "keep this").unwrap();
    let path = default_marketplaces_path().unwrap();
    let mut known = load_known_marketplaces(&path).unwrap();
    let name = zhuye_plugin::MarketplaceName::parse("file-mkt").unwrap();
    known.marketplaces.get_mut(&name).unwrap().install_location = outside.clone();
    marketplace::write_known_marketplaces(&path, &known).unwrap();

    marketplace_remove("file-mkt").unwrap();
    assert_eq!(
        fs::read_to_string(outside.join("sentinel")).unwrap(),
        "keep this"
    );
}

/// 托管目录被替换成符号链接后，不得删除链接指向的用户文件。
#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_remove_preserves_symlinked_cache() {
    use std::os::unix::fs::symlink;

    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let manifest = home.path().join("marketplace.json");
    fs::write(
        &manifest,
        r#"{"name":"file-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();
    marketplace_add(
        "file-mkt",
        crate::MarketplaceSourceKind::File,
        None,
        None,
        None,
        None,
        Some(manifest.to_str().unwrap()),
    )
    .await
    .unwrap();
    let cache = default_plugins_root().unwrap().join("marketplaces");
    fs::remove_dir_all(&cache).unwrap();
    let personal = home.path().join("personal");
    fs::create_dir_all(personal.join("file-mkt")).unwrap();
    fs::write(personal.join("file-mkt/sentinel"), "keep this").unwrap();
    symlink(&personal, &cache).unwrap();
    marketplace_remove("file-mkt").unwrap();
    assert_eq!(
        fs::read_to_string(personal.join("file-mkt/sentinel")).unwrap(),
        "keep this"
    );
}

/// marketplace_remove 不存在的名字报错。
#[test]
fn marketplace_remove_unknown_errors() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let err = marketplace_remove("ghost").unwrap_err();
    assert!(format!("{err}").contains("not registered"));
}

/// marketplace_add git 真 clone(用本地 bare 仓库)。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn marketplace_add_git_clones_into_cache() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. 准备 bare 仓库 —— HOME 被重定向到空 tempdir,git 的
    //    init.defaultBranch 退回系统默认(可能 main),用 `-c init.defaultBranch=master`
    //    显式锁住 master 分支名,后续 push 不会因 main/master 不匹配失败。
    let bare_dir = home.path().join("test.git");
    let out = std::process::Command::new("git")
        .arg("-c")
        .arg("init.defaultBranch=master")
        .arg("init")
        .arg("--bare")
        .arg(&bare_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git init --bare failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let work_dir = home.path().join("work");
    let out = std::process::Command::new("git")
        .arg("-c")
        .arg("init.defaultBranch=master")
        .arg("clone")
        .arg(&bare_dir)
        .arg(&work_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git clone (work) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::create_dir_all(work_dir.join(".claude-plugin")).unwrap();
    fs::write(
        work_dir.join(".claude-plugin").join("marketplace.json"),
        r#"{"name":"git-mkt","owner":{"name":"X"},"plugins":[]}"#,
    )
    .unwrap();
    let out = std::process::Command::new("git")
        .current_dir(&work_dir)
        .arg("add")
        .arg(".")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git add failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = std::process::Command::new("git")
        .current_dir(&work_dir)
        .arg("-c")
        .arg("user.email=t@t")
        .arg("-c")
        .arg("user.name=t")
        .arg("commit")
        .arg("-m")
        .arg("init")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git commit failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = std::process::Command::new("git")
        .current_dir(&work_dir)
        .arg("push")
        .arg("origin")
        .arg("master")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git push failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. marketplace_add --from git --url <bare>(裸 URL)
    marketplace_add(
        "git-mkt",
        crate::MarketplaceSourceKind::Git,
        None,
        Some(bare_dir.to_str().unwrap()),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // 3. cache 应有 .claude-plugin/marketplace.json(clone 下来的)
    reclaim_home(home.path());
    let mp_path = default_marketplaces_path().expect("HOME set");
    let known = load_known_marketplaces(&mp_path).unwrap();
    let name = zhuye_plugin::MarketplaceName::parse("git-mkt").unwrap();
    let entry = known
        .marketplaces
        .get(&name)
        .expect("git-mkt should be registered");
    let manifest = entry
        .install_location
        .join(".claude-plugin")
        .join("marketplace.json");
    assert!(
        manifest.exists(),
        "manifest missing at {}",
        manifest.display()
    );
}

/// manifest 解析为空数据也能正常 install(测 plugin.toml 不带 version)。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn install_minimal_manifest_with_no_version() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());
    let src = home.path().join("src/minimal");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("plugin.toml"), "name = \"minimal\"\n").unwrap();
    install(&src, PluginScope::User).await.unwrap();
}

// ── PluginManifest 解析 sanity (跨 crate 用法) ─────────────────────

/// 确保 `PluginManifest::from_path` 能直接读 manifest(给 show / info 复用)。
#[test]
fn manifest_from_path_reads_real_plugin_toml() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("plugin.toml");
    fs::write(
        &p,
        r#"
name = "x"
version = "2.0.0"
description = "round trip"
"#,
    )
    .unwrap();
    let m = PluginManifest::from_path(&p).unwrap();
    assert_eq!(m.name, "x");
    assert_eq!(m.version.as_deref(), Some("2.0.0"));
}

/// 验证 CLI 直接识别内建 bundled 插件的 list / info / disable / enable（含裸名清理）。
#[test]
fn bundled_plugin_list_info_disable_enable_round_trip() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. list / info 直接支持内建默认开启插件（不要求 installed_plugins.json）。
    list().unwrap();
    info("plan-mode").unwrap();
    info("smart-prompt@builtin").unwrap();

    // 2. 裸名 disable 将其写入 disabled_plugins。
    disable("plan-mode").unwrap();
    let cfg = load_default();
    assert!(cfg.plugins.is_disabled("plan-mode"));

    // 3. 带 @builtin 后缀 enable 应彻底清除裸名禁用残留，并恢复启用。
    enable("plan-mode@builtin").unwrap();
    let cfg2 = load_default();
    assert!(!cfg2.plugins.is_disabled("plan-mode"));
}

/// 验证 show_manifest 同时支持内置 `@builtin` 插件与 `.claude-plugin/plugin.json` 目录结构。
#[test]
fn show_manifest_handles_claude_plugin_json_and_builtin() {
    let home = TempDir::new().unwrap();
    let _guard = lock_home(home.path());

    // 1. 内置 @builtin 直接可读 manifest。
    show_manifest("plan-mode@builtin").unwrap();

    // 2. 安装目录使用 `.claude-plugin/plugin.json` 时也可正确展示。
    let root = home.path().join("ext_claude_plugin");
    fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    fs::write(
        root.join(".claude-plugin/plugin.json"),
        r#"{"name":"ext-c","version":"1.2.3","author":"Tester"}"#,
    )
    .unwrap();
    let plugins_root = default_plugins_root().unwrap();
    fs::create_dir_all(&plugins_root).unwrap();
    let mgr_path = plugins_root.join("installed_plugins.json");
    let mut reg = InstalledPluginsFile::new();
    reg.upsert(
        PluginId::new("ext-c", "mkt").unwrap(),
        zhuye_plugin::state::InstallationEntry {
            scope: PluginScope::User,
            install_path: root,
            version: "1.2.3".into(),
            installed_at: zhuye_plugin::state_now(),
            last_updated: zhuye_plugin::state_now(),
            git_commit_sha: None,
            checksum_sha256: None,
            dir_checksum_sha256: None,
        },
    );
    fs::write(&mgr_path, serde_json::to_string_pretty(&reg).unwrap()).unwrap();
    show_manifest("ext-c@mkt").unwrap();
}

#[test]
fn scaffold_new_and_validate_roundtrip_all_templates() {
    let dir = TempDir::new().unwrap();
    for tmpl in ["declarative", "mcp"] {
        let root = scaffold_new(&format!("demo-{tmpl}"), tmpl, dir.path()).unwrap();
        validate(&root, true).expect("脚手架产物必须通过严格校验");
    }
    let wasm_root = scaffold_new("demo-wasm-rust", "wasm-rust", dir.path()).unwrap();
    assert!(
        validate(&wasm_root, false).is_ok(),
        "未编译 wasm 产物时非 strict 校验应放行（仅告警路径不存在）"
    );
    assert!(
        validate(&wasm_root, true).is_err(),
        "未编译 wasm 产物时 strict 校验应拒绝"
    );
    fs::write(wasm_root.join("bin/demo_wasm_rust.wasm"), b"stub").unwrap();
    validate(&wasm_root, true).expect("补齐 wasm 产物后应通过严格校验");
    let bad = dir.path().join("bad-plugin");
    fs::create_dir_all(&bad).unwrap();
    fs::write(
        bad.join("plugin.toml"),
        "name = \"bad\"\nunknown_key = 123\n",
    )
    .unwrap();
    assert!(validate(&bad, false).is_ok(), "仅警告时非 strict 放行");
    assert!(
        validate(&bad, true).is_err(),
        "strict 模式遇到未知键必须报错"
    );
}
