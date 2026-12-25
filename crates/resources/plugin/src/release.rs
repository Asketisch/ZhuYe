//! GitHub Release 插件资产直装:列资产 → 按插件名与目标 triple 选包 → 流式下载 →
//! 对照同批发布的 `SHA256SUMS.txt` 强制校验 → 交给 [`PluginManager::install_local`]。
//!
//! 修复原因/依据:独立可分发插件统一托管在 `Asketisch/ZhuYe-Plugins`,各插件按
//! `<plugin>-v<version>` 独立发版(`make_latest: false`),并通过浮动 `catalog` Release
//! 中的 `plugins-index.json` 对外索引每个插件的最新独立 tag 与适用宿主(`hosts`):
//!
//! - 默认仓库指向 [`DEFAULT_PLUGIN_REPO`] (`Asketisch/ZhuYe-Plugins`),支持
//!   `ZHUYE_PLUGIN_REPO` 与 CLI `--repo` 覆写;
//! - 未显式指定 `--tag` 时优先查询 `catalog` Release 的 `plugins-index.json` 定位目标插件的
//!   独立 `release_tag` 并校验 `hosts` 包含 `"cli"`,若远端无 `catalog` 则自动回退 `/releases/latest`;
//! - 校验和只认同一 Release 的 `SHA256SUMS.txt`,缺清单或摘要不一致一律拒绝——远程插件是可执行代码,不做无校验安装;
//! - 清单含同名重复条目时 fail-closed 拒绝(防重复条目掩盖真实摘要);
//! - 安装前将归档内 manifest `name` 与请求名交叉校验,不一致即回滚拒绝(防同名资产伪装);
//! - 所有请求支持 `ZHUYE_GITHUB_TOKEN` Bearer 鉴权(与 `marketplace::discover` 同键,缓解匿名限流);
//! - 校验通过的摘要写入 `checksum_sha256`,作为该次安装的 provenance。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::errors::{PluginError, Result};
use crate::identifier::{MarketplaceName, PluginId};
use crate::manager::PluginManager;
use crate::state::{InstallationEntry, PluginScope};

/// 默认插件发布仓库(`Asketisch/ZhuYe-Plugins`)。
pub const DEFAULT_PLUGIN_REPO: &str = "Asketisch/ZhuYe-Plugins";
/// 插件发布仓库环境变量覆写键。
pub const PLUGIN_REPO_ENV: &str = "ZHUYE_PLUGIN_REPO";
/// 统一插件仓库的浮动目录索引 Release tag。
pub const CATALOG_RELEASE_TAG: &str = "catalog";
/// 浮动 catalog Release 内附带的机器可读索引文件名。
pub const PLUGIN_INDEX_FILE: &str = "plugins-index.json";
/// Release 附件的固定前缀(与 `ZhuYe-Plugins/scripts/package_plugin.sh` 一致)。
pub const ASSET_PREFIX: &str = "zhuye-plugin-";
/// Release 汇总的校验和清单文件名。
pub const CHECKSUM_FILE: &str = "SHA256SUMS.txt";
/// 公共 GitHub API 根(GitHub Enterprise / 测试桩经 [`ReleaseLocator::with_api_base`] 覆盖)。
pub const DEFAULT_API_BASE: &str = "https://api.github.com";
/// 单个附件的字节上限:附件流式落盘,上限只防异常响应把磁盘写满。
pub const MAX_ASSET_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// 校验和清单 / Release 元数据 JSON 的字节上限。
const MAX_SMALL_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
/// 已知 CPU 架构段:资产名里 triple 的起点(版本段可能带 `-beta.1` 这类连字符,
/// 不能简单按「第 N 段」切)。
const KNOWN_ARCHES: &[&str] = &[
    "x86_64",
    "aarch64",
    "i686",
    "i586",
    "arm",
    "armv7",
    "riscv64gc",
    "riscv64",
    "loongarch64",
    "powerpc64",
    "powerpc64le",
    "s390x",
];

/// Release 定位:`owner/repo` + 可选 tag(缺省取 latest)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseLocator {
    /// `owner/repo`。
    pub repo: String,
    /// Release tag;`None` = 最新 Release。
    pub tag: Option<String>,
    /// API 根,缺省 [`DEFAULT_API_BASE`]。
    pub api_base: String,
}

impl ReleaseLocator {
    /// 解析 `owner/repo`(也接受完整的 `https://github.com/owner/repo`)与可选 tag。
    pub fn parse(repo: &str, tag: Option<&str>) -> Result<Self> {
        let trimmed = repo.trim().trim_end_matches('/');
        let repo = trimmed
            .strip_prefix("https://github.com/")
            .or_else(|| trimmed.strip_prefix("http://github.com/"))
            .unwrap_or(trimmed);
        let (owner, name) = repo
            .split_once('/')
            .filter(|(owner, name)| valid_repo_segment(owner) && valid_repo_segment(name))
            .ok_or_else(|| {
                PluginError::Validation(format!(
                    "--repo 需为 owner/repo 形态(收到 {repo:?});owner / name 只允许字母、数字、- _ ."
                ))
            })?;
        if let Some(tag) = tag
            && (tag.is_empty() || tag.chars().any(char::is_whitespace) || tag.contains('/'))
        {
            return Err(PluginError::Validation(format!(
                "--tag 不能为空、含空白或 `/`(收到 {tag:?})"
            )));
        }
        Ok(Self {
            repo: format!("{owner}/{name}"),
            tag: tag.map(str::to_string),
            api_base: DEFAULT_API_BASE.to_string(),
        })
    }

    /// 覆盖 API 根(GitHub Enterprise 或测试桩)。
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self
    }

    /// Release 元数据接口:`/repos/{owner}/{repo}/releases/tags/{tag}` 或 `/releases/latest`。
    pub fn release_api_url(&self) -> String {
        match &self.tag {
            Some(tag) => format!("{}/repos/{}/releases/tags/{tag}", self.api_base, self.repo),
            None => format!("{}/repos/{}/releases/latest", self.api_base, self.repo),
        }
    }

    /// 指定 tag 的 Release 元数据接口。
    pub fn release_tag_api_url(&self, tag: &str) -> String {
        format!("{}/repos/{}/releases/tags/{tag}", self.api_base, self.repo)
    }
}

/// 浮动 `catalog` Release 中的 `plugins-index.json` 结构。
#[derive(Debug, Deserialize)]
struct PluginsIndexFile {
    #[serde(default)]
    plugins: Vec<PluginsIndexEntry>,
}

#[derive(Debug, Deserialize)]
struct PluginsIndexEntry {
    #[serde(default)]
    dir: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    release_tag: String,
}

/// 校验 repo 段:非空且只含安全字符(该段会拼进 URL 与错误信息)。
fn valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.contains('/')
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Release 中的一个附件(只保留直装需要的字段)。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    /// 附件文件名,如 `zhuye-plugin-shell-0.1.26-aarch64-apple-darwin.tar.gz`。
    pub name: String,
    /// 附件字节数(GitHub 可能缺省)。
    #[serde(default)]
    pub size: Option<u64>,
    /// 公网下载地址(302 到对象存储,客户端需跟随重定向)。
    #[serde(default)]
    pub browser_download_url: String,
}

/// GitHub Releases API 的响应骨架。
#[derive(Debug, Deserialize)]
struct GithubRelease {
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// 资产名拆解结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAsset {
    /// 插件名(kebab-case)。
    pub plugin: String,
    /// 版本段(可含 `-beta.1` 这类预发布后缀)。
    pub version: String,
    /// 目标 triple,如 `x86_64-unknown-linux-gnu`。
    pub triple: String,
}

/// 解析 `zhuye-plugin-<name>-<version>-<triple>.tar.gz`。
///
/// 版本段 = 第一个形如 `数字.数字.数字` 起头的段;triple = 其后第一个已知架构段
/// 起到结尾(至少 `arch-vendor-os` 三段)。插件名不可能是别的形态:manifest 强制
/// kebab-case 且以字母开头。
pub fn parse_plugin_asset(file_name: &str) -> Option<ParsedAsset> {
    let stem = file_name
        .strip_prefix(ASSET_PREFIX)?
        .strip_suffix(".tar.gz")?;
    let segments: Vec<&str> = stem.split('-').collect();
    let version_at = segments.iter().position(|segment| {
        let mut parts = segment.split('.');
        (0..3).all(|_| {
            parts
                .next()
                .is_some_and(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        })
    })?;
    let triple_at = version_at
        + 1
        + segments[version_at + 1..]
            .iter()
            .position(|segment| *segment == "any" || KNOWN_ARCHES.contains(segment))?;
    let triple_segs = &segments[triple_at..];
    if version_at == 0 || (triple_segs != ["any"] && triple_segs.len() < 3) {
        return None;
    }
    Some(ParsedAsset {
        plugin: segments[..version_at].join("-"),
        version: segments[version_at..triple_at].join("-"),
        triple: segments[triple_at..].join("-"),
    })
}

/// 语义化版本比较(数字段逐位比较;预发布后缀按字符串序,小于正式版)。
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let core = |v: &str| {
        v.split('-')
            .next()
            .unwrap_or_default()
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let (pre_a, pre_b) = (a.contains('-'), b.contains('-'));
    core(a)
        .cmp(&core(b))
        .then_with(|| pre_b.cmp(&pre_a))
        .then_with(|| a.cmp(b))
}

/// 在 Release 资产里选出 `<plugin>` + `<triple>` 的附件:有正式版取最高正式版,
/// 只有预发布时才取最高预发布。
pub fn select_asset<'a>(
    assets: &'a [ReleaseAsset],
    plugin: &str,
    triple: &str,
) -> Result<&'a ReleaseAsset> {
    let parsed_assets: Vec<(ParsedAsset, &ReleaseAsset)> = assets
        .iter()
        .filter_map(|asset| {
            parse_plugin_asset(&asset.name)
                .filter(|parsed| parsed.plugin == plugin)
                .map(|parsed| (parsed, asset))
        })
        .collect();
    let exact: Vec<(ParsedAsset, &ReleaseAsset)> = parsed_assets
        .iter()
        .filter(|(parsed, _)| parsed.triple == triple)
        .cloned()
        .collect();
    let candidates = if !exact.is_empty() {
        exact
    } else {
        parsed_assets
            .into_iter()
            .filter(|(parsed, _)| parsed.triple == "any")
            .collect()
    };
    if candidates.is_empty() {
        return Err(PluginError::Validation(describe_missing_asset(
            assets, plugin, triple,
        )));
    }
    // 有正式版就只在正式版里择优:预发布包只在 Release 没有任何正式包时才作为候选。
    // 修复原因/依据:按纯 semver,`0.1.27-beta.1` 高于 `0.1.26`;但这里装的是可执行
    // 代码,「静默装上 beta 包」比「少用一个预发布版本」风险大得多。
    let (stable, prerelease): (Vec<_>, Vec<_>) = candidates
        .iter()
        .partition(|(parsed, _)| !parsed.version.contains('-'));
    let pool = if stable.is_empty() {
        &prerelease
    } else {
        &stable
    };
    pool.iter()
        .max_by(|(a, _), (b, _)| compare_versions(&a.version, &b.version))
        .map(|(_, asset)| *asset)
        .ok_or_else(|| PluginError::Validation(describe_missing_asset(assets, plugin, triple)))
}

/// 「找不到可用资产」的可行动错误:区分「插件未发布」与「平台不匹配」。
fn describe_missing_asset(assets: &[ReleaseAsset], plugin: &str, triple: &str) -> String {
    let parsed: Vec<ParsedAsset> = assets
        .iter()
        .filter_map(|asset| parse_plugin_asset(&asset.name))
        .collect();
    let other_triples: Vec<&str> = parsed
        .iter()
        .filter(|p| p.plugin == plugin && p.triple != triple)
        .map(|p| p.triple.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if !other_triples.is_empty() {
        return format!(
            "Release 未发布插件 {plugin} 的 {triple} 包(仅有 {});请换平台或从源码构建",
            other_triples.join(", ")
        );
    }
    let published: Vec<&str> = parsed
        .iter()
        .map(|p| p.plugin.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if published.is_empty() {
        format!("Release 未发布任何 {ASSET_PREFIX}* 插件附件,无法安装 {plugin}")
    } else {
        format!(
            "Release 未发布插件 {plugin};可用插件:{}",
            published.join(", ")
        )
    }
}

/// 解析 `sha256sum` 风格清单(`<hex>  <file>` 或 `<hex> *<file>`)→ 文件名 → 小写摘要。
///
/// 修复原因/依据:此前用 `BTreeMap::collect` 聚合,同名条目「后者静默覆盖前者」——
/// 被篡改的清单可借重复条目掩盖真实摘要。合法的 `SHA256SUMS.txt` 由发布流水线生成,
/// 同名条目不应出现,故任何重复一律 fail-closed 拒绝。
pub fn parse_sha256_sums(text: &str) -> Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((digest, name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let name = name.trim_start_matches([' ', '*']);
        if !(digest.len() == 64
            && digest.chars().all(|c| c.is_ascii_hexdigit())
            && !name.is_empty())
        {
            continue;
        }
        let name = name.to_string();
        let digest = digest.to_ascii_lowercase();
        if let Some(previous) = sums.insert(name.clone(), digest) {
            return Err(PluginError::Validation(format!(
                "{CHECKSUM_FILE} 中文件 {name} 存在重复摘要条目({previous}),合法清单不应重复,拒绝安装"
            )));
        }
    }
    Ok(sums)
}

/// 流式计算文件 SHA-256。
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(|e| PluginError::StateIo {
        path: path.to_path_buf(),
        source: e,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| PluginError::StateIo {
            path: path.to_path_buf(),
            source: e,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// 对照清单校验下载件;通过则返回其小写摘要。
///
/// 摘要不一致返回结构化的 [`PluginError::ChecksumMismatch`](调用方可按变体匹配并给出
/// 「重新下载 / 核对清单」一类的指引);清单缺条目或缺文件属入参校验问题,返回
/// [`PluginError::Validation`]。
pub fn verify_against_sums(sums_text: &str, asset_name: &str, file: &Path) -> Result<String> {
    let sums = parse_sha256_sums(sums_text)?;
    let Some(expected) = sums.get(asset_name) else {
        return Err(PluginError::Validation(format!(
            "{CHECKSUM_FILE} 中没有 {asset_name} 的摘要条目(共 {} 条),拒绝安装",
            sums.len()
        )));
    };
    let actual = sha256_file(file)?;
    if *expected != actual {
        return Err(PluginError::ChecksumMismatch {
            expected: expected.clone(),
            actual,
        });
    }
    Ok(actual)
}

/// 一次成功的 Release 直装结果。
#[derive(Debug, Clone)]
pub struct ReleaseInstall {
    /// 装入的 plugin id(`<name>@inline`,与本地直装同一身份)。
    pub id: PluginId,
    /// 记账条目(`checksum_sha256` 已填入校验通过的摘要)。
    pub entry: InstallationEntry,
    /// 选中的附件。
    pub asset: ReleaseAsset,
}

/// 从 GitHub Release 安装 `<plugin>` 的 `<triple>` 包:列资产 → 选包 → 下载 → 校验 → 安装。
///
/// 任一步失败都不留下半成品:下载件在临时目录,校验失败时尚未触碰插件缓存与
/// `installed_plugins.json`。
pub async fn install_from_release(
    manager: &mut PluginManager,
    locator: &ReleaseLocator,
    plugin: &str,
    triple: &str,
    scope: PluginScope,
) -> Result<ReleaseInstall> {
    if plugin.is_empty()
        || plugin.starts_with('-')
        || !plugin
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(PluginError::Validation(format!(
            "插件名必须是 kebab-case(收到 {plugin:?})"
        )));
    }
    let target = resolve_release_target(locator, plugin).await?;
    let canonical_plugin = target.canonical_plugin.as_str();
    let release: GithubRelease = serde_json::from_slice(
        &http_get_bytes(&target.url, MAX_SMALL_RESPONSE_BYTES, &locator.api_base).await?,
    )
    .map_err(|e| PluginError::Validation(format!("Release 元数据不是合法 JSON:{e}")))?;
    let asset = select_asset(&release.assets, canonical_plugin, triple)?.clone();
    // 远程插件是可执行代码:没有校验和清单就不装,不做「尽力而为」降级。
    let sums_asset = release
        .assets
        .iter()
        .find(|candidate| candidate.name == CHECKSUM_FILE)
        .ok_or_else(|| {
            PluginError::Validation(format!(
                "Release 缺少 {CHECKSUM_FILE},拒绝安装未经校验的远程插件 {canonical_plugin}"
            ))
        })?
        .clone();
    if asset.browser_download_url.is_empty() || sums_asset.browser_download_url.is_empty() {
        return Err(PluginError::Http(
            "Release 附件缺少 browser_download_url".into(),
        ));
    }

    // 后缀必须是 .tar.gz:`install_local` 靠后缀识别归档并走安全解包,无后缀会被当成目录。
    let archive = tempfile::Builder::new()
        .suffix(".tar.gz")
        .tempfile()
        .map_err(|e| PluginError::StateIo {
            path: std::env::temp_dir(),
            source: e,
        })?;
    let bytes = http_download(
        &asset.browser_download_url,
        MAX_ASSET_BYTES,
        archive.path(),
        &locator.api_base,
    )
    .await?;
    if bytes == 0 {
        return Err(PluginError::Validation(format!(
            "附件 {} 下载为空,已拒绝安装",
            asset.name
        )));
    }
    let sums_text = String::from_utf8(
        http_get_bytes(
            &sums_asset.browser_download_url,
            MAX_SMALL_RESPONSE_BYTES,
            &locator.api_base,
        )
        .await?,
    )
    .map_err(|_| PluginError::Validation(format!("{CHECKSUM_FILE} 不是 UTF-8 文本")))?;
    let checksum_sha256 = verify_against_sums(&sums_text, &asset.name, archive.path())?;

    let (id, entry) = manager.install_local(archive.path(), &MarketplaceName::inline(), scope)?;
    // 修复原因/依据:按 catalog 目录名 `dir`（如 `plugin-demo`）解析时 `canonical_plugin`
    // 为 manifest `name`（`demo`），既允许用户按目录名直装，也继续按选包时的规范名做交叉校验，
    // 防止同名资产伪装。发现不一致立即卸载回滚（此刻尚未 record_checksum、未触碰 enabled 列表）。
    if id.name() != canonical_plugin {
        let mismatch = PluginError::Validation(format!(
            "附件 {} 内 manifest name 为 {:?},与请求安装的插件 {:?} 不一致,已回滚拒绝安装",
            asset.name,
            id.name(),
            canonical_plugin
        ));
        if let Err(rollback_err) = manager.uninstall(&id, scope) {
            tracing::warn!(
                id = %id,
                error = %rollback_err,
                "release: manifest 名不一致回滚失败,请手动 `zhuye plugin uninstall {}` 清理",
                id
            );
        }
        return Err(mismatch);
    }
    manager.record_checksum(&id, scope, &checksum_sha256)?;
    let dir_checksum_sha256 = crate::integrity::compute_plugin_dir_sha256(&entry.install_path)?;
    manager.record_dir_checksum(&id, scope, &dir_checksum_sha256)?;
    let entry = manager
        .entries_for(&id)
        .into_iter()
        .find(|candidate| candidate.scope == scope)
        .cloned()
        .unwrap_or(entry);
    Ok(ReleaseInstall { id, entry, asset })
}

struct ResolvedReleaseTarget {
    url: String,
    canonical_plugin: String,
}

/// 当未显式传入 `tag` 时,优先查浮动 `catalog` Release 中的 `plugins-index.json`
/// 解析 `<plugin>` 对应的独立 `release_tag`、manifest `name` 并核对 `hosts` 包含 `"cli"`;
/// 若远端仓库不存在 `catalog` tag(HTTP 404),平滑回退 `/releases/latest`。
///
/// 修复原因/依据:此前将 403/500/超时/损坏 JSON 一并当成「无 catalog」回退 latest，
/// 掩盖限流与服务端异常并可能装错 Release；改为仅 HTTP 404 回退。
async fn resolve_release_target(
    locator: &ReleaseLocator,
    plugin: &str,
) -> Result<ResolvedReleaseTarget> {
    if locator.tag.is_some() {
        return Ok(ResolvedReleaseTarget {
            url: locator.release_api_url(),
            canonical_plugin: plugin.to_string(),
        });
    }
    let catalog_url = locator.release_tag_api_url(CATALOG_RELEASE_TAG);
    let Some(bytes) =
        http_get_bytes_allow_404(&catalog_url, MAX_SMALL_RESPONSE_BYTES, &locator.api_base).await?
    else {
        tracing::warn!("catalog Release({catalog_url}) 返回 404,回退 /releases/latest");
        return Ok(ResolvedReleaseTarget {
            url: locator.release_api_url(),
            canonical_plugin: plugin.to_string(),
        });
    };
    let catalog_rel: GithubRelease = serde_json::from_slice(&bytes)
        .map_err(|e| PluginError::Validation(format!("catalog Release 元数据不是合法 JSON:{e}")))?;
    let Some(index_asset) = catalog_rel
        .assets
        .iter()
        .find(|a| a.name == PLUGIN_INDEX_FILE && !a.browser_download_url.is_empty())
    else {
        tracing::warn!(
            "catalog Release({catalog_url}) 缺少 {PLUGIN_INDEX_FILE} 附件,回退 /releases/latest"
        );
        return Ok(ResolvedReleaseTarget {
            url: locator.release_api_url(),
            canonical_plugin: plugin.to_string(),
        });
    };
    let index_bytes = http_get_bytes(
        &index_asset.browser_download_url,
        MAX_SMALL_RESPONSE_BYTES,
        &locator.api_base,
    )
    .await
    .inspect_err(|_| {
        tracing::warn!("catalog 索引存在但下载失败,不再回退 latest 以免装错 Release");
    })?;
    let index: PluginsIndexFile = serde_json::from_slice(&index_bytes)
        .map_err(|e| PluginError::Validation(format!("{PLUGIN_INDEX_FILE} 解析失败:{e}")))?;
    if let Some(entry) = index
        .plugins
        .iter()
        .find(|e| e.name == plugin || e.dir == plugin)
    {
        let canonical_plugin = if entry.name.trim().is_empty() {
            plugin.to_string()
        } else {
            entry.name.trim().to_string()
        };
        if !entry.hosts.is_empty() && !entry.hosts.iter().any(|h| h == "cli") {
            return Err(PluginError::Validation(format!(
                "插件 '{plugin}' 仅面向 {} 宿主(当前为 CLI);请安装适用 cli 或双端的插件",
                entry.hosts.join(", ")
            )));
        }
        // 修复原因/依据:builtin-metadata 条目仅用于桌面端展示,不产出独立 Release 资产,
        // `release_tag` 为空;此前未拦截而落到 `/releases/latest` 报混淆 404,故明确拒绝并指引 enable。
        if entry.release_tag.trim().is_empty() {
            return Err(PluginError::Validation(format!(
                "插件 '{plugin}' 为内置/门控插件,无需 install-release,请直接运行 `zhuye plugin enable {canonical_plugin}`"
            )));
        }
        return Ok(ResolvedReleaseTarget {
            url: locator.release_tag_api_url(entry.release_tag.trim()),
            canonical_plugin,
        });
    }
    // 修复原因/依据:catalog 索引本身已解析成功时,未收录插件继续盲目请求 `/releases/latest`
    // 只会撞随机插件包或 404;fail-closed 并列出 catalog 内可用于 CLI 的候选插件名。
    let mut available: Vec<&str> = index
        .plugins
        .iter()
        .filter(|e| {
            !e.release_tag.trim().is_empty()
                && (e.hosts.is_empty() || e.hosts.iter().any(|h| h == "cli"))
        })
        .map(|e| {
            let n = e.name.trim();
            if n.is_empty() { e.dir.trim() } else { n }
        })
        .filter(|n| !n.is_empty())
        .collect();
    available.sort_unstable();
    available.dedup();
    let hint = if available.is_empty() {
        "catalog 索引内暂无可下载的 CLI 插件".to_string()
    } else {
        format!("可用 CLI 插件:{}", available.join(", "))
    };
    Err(PluginError::Validation(format!(
        "catalog 索引中未收录插件 '{plugin}'({hint})"
    )))
}

/// 校验下载 URL scheme 并判断是否允许附带 `ZHUYE_GITHUB_TOKEN`。
///
/// 修复原因/依据：Release JSON 中的 `browser_download_url` 属于外部响应字段；
/// 拒绝非 HTTPS（仅当 `api_base` 本身是本机测试桩 HTTP 时允许同源回环 HTTP），
/// 且仅在 HTTPS 且宿主匹配 `api_base` 或官方 GitHub 域名时才附带 Bearer token。
fn validate_download_url_and_auth(url: &str, api_base: &str) -> Result<bool> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| PluginError::Validation(format!("非法下载 URL {url:?}: {e}")))?;
    let base_parsed = reqwest::Url::parse(api_base).ok();
    let target_host = parsed
        .host_str()
        .ok_or_else(|| PluginError::Validation(format!("下载 URL 缺少 host: {url:?}")))?
        .to_ascii_lowercase();
    let base_host = base_parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(str::to_ascii_lowercase);
    let base_port = base_parsed.as_ref().and_then(|u| u.port_or_known_default());
    let target_port = parsed.port_or_known_default();
    let is_loopback_http = |u: &reqwest::Url| {
        u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    };
    let same_origin_loopback = base_parsed.as_ref().is_some_and(is_loopback_http)
        && is_loopback_http(&parsed)
        && base_host.as_deref() == Some(target_host.as_str())
        && base_port == target_port;
    match parsed.scheme() {
        "https" => {}
        "http" if same_origin_loopback => {}
        other => {
            return Err(PluginError::Validation(format!(
                "拒绝不安全的下载 URL scheme ({other}): {url:?}"
            )));
        }
    }
    let same_https_base = parsed.scheme() == "https"
        && base_parsed.as_ref().is_some_and(|u| u.scheme() == "https")
        && base_host.as_deref() == Some(target_host.as_str())
        && base_port == target_port;
    let attach_token = same_origin_loopback
        || same_https_base
        || (parsed.scheme() == "https"
            && matches!(target_host.as_str(), "api.github.com" | "github.com"));
    Ok(attach_token)
}

/// GET 并限长读入内存(Release 元数据 / 校验和清单这类小响应)。
async fn http_get_bytes(url: &str, max_bytes: u64, api_base: &str) -> Result<Vec<u8>> {
    let mut collected = Vec::new();
    http_stream(url, max_bytes, api_base, false, &mut |chunk| {
        collected.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(collected)
}

/// 同 [`http_get_bytes`]，但 HTTP 404 返回 `Ok(None)`（仅用于 catalog 探测）。
async fn http_get_bytes_allow_404(
    url: &str,
    max_bytes: u64,
    api_base: &str,
) -> Result<Option<Vec<u8>>> {
    let mut collected = Vec::new();
    let res = http_stream(url, max_bytes, api_base, true, &mut |chunk| {
        collected.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(res.map(|_| collected))
}

/// GET 并限长流式落盘,返回写入字节数(插件附件可达数百 MiB,不进内存)。
async fn http_download(url: &str, max_bytes: u64, path: &Path, api_base: &str) -> Result<u64> {
    let mut file = std::fs::File::create(path).map_err(|e| PluginError::StateIo {
        path: path.to_path_buf(),
        source: e,
    })?;
    let bytes = http_stream(url, max_bytes, api_base, false, &mut |chunk| {
        std::io::Write::write_all(&mut file, chunk).map_err(|e| PluginError::StateIo {
            path: path.to_path_buf(),
            source: e,
        })
    })
    .await?;
    Ok(bytes.unwrap_or(0))
}

/// 共享 HTTP 客户端:大附件下载耗时,整体超时放宽到 15 分钟、连接超时 30 秒。
///
/// GitHub API 对缺少 `User-Agent` 的请求返回 403,故必须显式带上。
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(900))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("重定向次数超过上限 (10)");
                }
                let next_scheme = attempt.url().scheme().to_owned();
                if !matches!(next_scheme.as_str(), "http" | "https") {
                    return attempt.error(format!("拒绝非 http/https 重定向: {next_scheme}"));
                }
                if let Some(prev) = attempt.previous().last()
                    && prev.scheme() == "https"
                    && next_scheme == "http"
                {
                    // 修复原因/依据：拒绝 HTTPS 到 HTTP 协议降级重定向，防止插件包或凭据遭中间人篡改窃取。
                    return attempt.error("拒绝 HTTPS 到 HTTP 的降级重定向");
                }
                attempt.follow()
            }))
            .user_agent(concat!("zhuye/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// GET 限长读取的共同实现:每个分片交给 `sink`,累计超过上限即中止。
/// `allow_404 = true` 时遇到 404 返回 `Ok(None)`。
async fn http_stream(
    url: &str,
    max_bytes: u64,
    api_base: &str,
    allow_404: bool,
    sink: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<Option<u64>> {
    let attach_token = validate_download_url_and_auth(url, api_base)?;
    let mut request = http_client()
        .get(url)
        .header(reqwest::header::ACCEPT, "application/octet-stream");
    // 修复原因/依据:与 marketplace::discover 对齐 —— 单次直装最多 5 个 API 请求，
    // 仅在 HTTPS 且命中可信 api_base / GitHub 域名时附加 `ZHUYE_GITHUB_TOKEN`。
    if attach_token
        && let Ok(token) = std::env::var("ZHUYE_GITHUB_TOKEN")
        && !token.trim().is_empty()
    {
        request = request.bearer_auth(token.trim());
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| PluginError::Http(format!("GET {url} 失败:{e}")))?;
    let status = response.status();
    if allow_404 && status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(PluginError::Http(format!(
            "GET {url} 返回 {}:可能是不存在的 Release / 仓库,或触发 API 限流",
            status.as_u16()
        )));
    }
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return Err(PluginError::Validation(format!(
            "{url} 声明长度 {length} 超过上限 {max_bytes} 字节,已拒绝"
        )));
    }
    let mut total: u64 = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| PluginError::Http(format!("读取 {url} 响应体失败:{e}")))?
    {
        total += chunk.len() as u64;
        if total > max_bytes {
            return Err(PluginError::Validation(format!(
                "{url} 实际读取超过上限 {max_bytes} 字节,已中止"
            )));
        }
        sink(&chunk)?;
    }
    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// 环境变量是进程级全局状态:读写 `ZHUYE_GITHUB_TOKEN` 的测试须串行化。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// RAII 守卫:测试结束或 panic 时自动恢复环境变量原值,防止污染后续用例。
    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let lock = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = std::env::var_os(key);
            // edition 2024 起 set_var/remove_var 为 unsafe(进程级全局状态),以 ENV_LOCK 串行化。
            unsafe { std::env::set_var(key, value) };
            Self {
                key,
                prev,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn asset(name: &str, url: Option<&str>) -> ReleaseAsset {
        ReleaseAsset {
            name: name.to_string(),
            size: None,
            browser_download_url: url.unwrap_or("https://dl.example.invalid/x").to_string(),
        }
    }

    #[test]
    fn parses_kebab_names_preflags_and_multi_vendor_triples() {
        let parsed =
            parse_plugin_asset("zhuye-plugin-git-tools-0.1.26-aarch64-apple-darwin.tar.gz")
                .expect("应解析");
        assert_eq!(
            (
                parsed.plugin.as_str(),
                parsed.version.as_str(),
                parsed.triple.as_str()
            ),
            ("git-tools", "0.1.26", "aarch64-apple-darwin")
        );
        let parsed = parse_plugin_asset(
            "zhuye-plugin-computer-use-0.2.0-beta.1-x86_64-unknown-linux-gnu.tar.gz",
        )
        .expect("应解析预发布版本");
        assert_eq!(
            (
                parsed.plugin.as_str(),
                parsed.version.as_str(),
                parsed.triple.as_str()
            ),
            ("computer-use", "0.2.0-beta.1", "x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn rejects_non_plugin_archives() {
        for name in [
            "zhuye-aarch64-apple-darwin.tar.gz",
            "zhuye-plugin-shell-0.1.26-aarch64-apple-darwin.zip",
            "zhuye-plugin-shell-aarch64-apple-darwin.tar.gz",
            "zhuye-plugin-0.1.26-aarch64-apple-darwin.tar.gz",
            "zhuye-plugin-shell-0.1.26-darwin.tar.gz",
        ] {
            assert!(
                parse_plugin_asset(name).is_none(),
                "{name} 不应被当作插件附件"
            );
        }
    }

    #[test]
    fn selects_highest_version_and_explains_missing_assets() {
        let assets = vec![
            asset(
                "zhuye-plugin-shell-0.1.25-x86_64-unknown-linux-gnu.tar.gz",
                None,
            ),
            asset(
                "zhuye-plugin-shell-0.1.26-x86_64-unknown-linux-gnu.tar.gz",
                Some("v26"),
            ),
            asset(
                "zhuye-plugin-shell-0.1.27-beta.1-x86_64-unknown-linux-gnu.tar.gz",
                Some("pre"),
            ),
            asset("zhuye-plugin-kms-0.1.26-aarch64-apple-darwin.tar.gz", None),
            asset("SHA256SUMS.txt", None),
        ];
        let chosen = select_asset(&assets, "shell", "x86_64-unknown-linux-gnu").expect("应选中");
        assert_eq!(chosen.browser_download_url, "v26", "正式版高于预发布版");

        let message = select_asset(&assets, "kms", "x86_64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(message.contains("仅有 aarch64-apple-darwin"), "{message}");
        let message = select_asset(&assets, "browser", "x86_64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(message.contains("可用插件:kms, shell"), "{message}");
    }

    #[test]
    fn checksum_verification_rejects_tampered_and_unlisted_files() {
        let dir = tempfile::tempdir().expect("临时目录");
        let file = dir.path().join("payload.bin");
        std::fs::write(&file, b"hello").unwrap();
        let digest = sha256_file(&file).unwrap();
        let sums = format!(
            "0000000000000000000000000000000000000000000000000000000000000000  other.tar.gz\n{digest} *payload.bin\n"
        );
        assert_eq!(
            verify_against_sums(&sums, "payload.bin", &file).unwrap(),
            digest
        );
        assert!(
            verify_against_sums("abc  x", "payload.bin", &file)
                .unwrap_err()
                .to_string()
                .contains("没有 payload.bin 的摘要条目")
        );
        std::fs::write(&file, b"hellO").unwrap();
        assert!(matches!(
            verify_against_sums(&sums, "payload.bin", &file),
            Err(PluginError::ChecksumMismatch { .. })
        ));
    }

    /// 修复回归测试:同名重复条目必须 fail-closed 拒绝(此前 BTreeMap collect
    /// 会让后者静默覆盖前者,被篡改清单可借此掩盖真实摘要)。
    #[test]
    fn checksum_manifest_rejects_duplicate_entries() {
        let a = "1111111111111111111111111111111111111111111111111111111111111111";
        let b = "2222222222222222222222222222222222222222222222222222222222222222";
        // 摘要不同:典型的「重复条目掩盖真实摘要」形态。
        let message = parse_sha256_sums(&format!("{a}  x.tar.gz\n{b}  x.tar.gz\n"))
            .expect_err("摘要不同的重复条目应被拒绝")
            .to_string();
        assert!(message.contains("重复"), "{message}");
        assert!(message.contains("x.tar.gz"), "{message}");
        // 摘要相同的重复条目同样拒绝:合法生成器不应产出,fail-closed 不做豁免。
        assert!(parse_sha256_sums(&format!("{a}  x.tar.gz\n{a} *x.tar.gz\n")).is_err());
        // 正常清单(含空行与注释)不受影响。
        let sums = parse_sha256_sums(&format!("# comment\n\n{a}  x.tar.gz\n")).expect("应解析");
        assert_eq!(sums.get("x.tar.gz").map(String::as_str), Some(a));
    }

    #[test]
    fn locator_validates_repo_and_tag() {
        let locator =
            ReleaseLocator::parse("https://github.com/Asketisch/ZhuYe/", Some("v0.1.26")).unwrap();
        assert_eq!(locator.repo, "Asketisch/ZhuYe");
        assert!(
            locator
                .release_api_url()
                .ends_with("/repos/Asketisch/ZhuYe/releases/tags/v0.1.26")
        );
        assert!(
            ReleaseLocator::parse("Asketisch/ZhuYe", None)
                .unwrap()
                .release_api_url()
                .ends_with("/releases/latest")
        );
        for bad in ["ZhuYe", "a/b/c", "../etc/passwd", "a b/c"] {
            assert!(ReleaseLocator::parse(bad, None).is_err(), "{bad} 应被拒绝");
        }
        assert!(ReleaseLocator::parse("a/b", Some("v1/../x")).is_err());
        assert!(ReleaseLocator::parse("a/b", Some("")).is_err());
    }

    // ── 端到端(wiremock 桩):元数据 → 选包 → 下载 → 校验 → install_local → 记账 ──

    const TRIPLE: &str = "x86_64-unknown-linux-gnu";
    const OTHER_TRIPLE: &str = "aarch64-apple-darwin";

    /// 内存里构建合法插件归档:`<name>/plugin.toml` + 一个负载文件。
    fn build_plugin_tar_gz(name: &str, version: &str) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, body) in [
            (
                format!("{name}/plugin.toml"),
                format!("name = \"{name}\"\nversion = \"{version}\"\n").into_bytes(),
            ),
            (format!("{name}/payload.txt"), b"payload".to_vec()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, body.as_slice())
                .expect("写入归档条目");
        }
        builder
            .into_inner()
            .expect("封口 tar")
            .finish()
            .expect("封口 gz")
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// 递归收集缓存根下残留的 plugin.toml(回滚干净性断言用)。
    fn walk_cache_for_manifests(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return found;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(walk_cache_for_manifests(&path));
            } else if path.file_name().is_some_and(|n| n == "plugin.toml") {
                found.push(path);
            }
        }
        found
    }

    /// 本平台包 + 另一平台包的文件名与内容。
    fn release_files() -> (String, Vec<u8>, String, Vec<u8>) {
        (
            format!("zhuye-plugin-demo-0.1.0-{TRIPLE}.tar.gz"),
            build_plugin_tar_gz("demo", "0.1.0"),
            format!("zhuye-plugin-demo-0.1.0-{OTHER_TRIPLE}.tar.gz"),
            build_plugin_tar_gz("demo", "0.1.0"),
        )
    }

    /// 起桩:`latest` 元数据 + 各附件直链;`sums = None` 表示该 Release 没发校验和清单。
    async fn mount_release<const N: usize>(
        server: &MockServer,
        files: [(&str, &Vec<u8>); N],
        sums: Option<&str>,
    ) {
        let base = server.uri();
        let mut assets = Vec::new();
        for (name, _) in &files {
            assets.push(serde_json::json!({
                "name": name,
                "size": files[0].1.len(),
                "browser_download_url": format!("{base}/dl/{name}"),
            }));
        }
        if sums.is_some() {
            assets.push(serde_json::json!({
                "name": CHECKSUM_FILE,
                "size": 0,
                "browser_download_url": format!("{base}/dl/{CHECKSUM_FILE}"),
            }));
        }
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/releases/latest"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"tag_name": "v9.9.9", "assets": assets})),
            )
            .mount(server)
            .await;
        for (name, body) in files {
            Mock::given(method("GET"))
                .and(path(format!("/dl/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body.as_slice()))
                .mount(server)
                .await;
        }
        if let Some(sums) = sums {
            Mock::given(method("GET"))
                .and(path(format!("/dl/{CHECKSUM_FILE}")))
                .respond_with(ResponseTemplate::new(200).set_body_string(sums.to_string()))
                .mount(server)
                .await;
        }
    }

    fn locator(server: &MockServer) -> ReleaseLocator {
        ReleaseLocator::parse("acme/widgets", None)
            .expect("定位")
            .with_api_base(server.uri())
    }

    #[tokio::test]
    async fn release_install_downloads_verifies_and_records_checksum() {
        let server = MockServer::start().await;
        let (name, archive, other_name, other) = release_files();
        let sums = format!(
            "{}  {other_name}\n{}  {name}\n",
            sha256_bytes(&other),
            sha256_bytes(&archive)
        );
        mount_release(
            &server,
            [(&name, &archive), (&other_name, &other)],
            Some(&sums),
        )
        .await;
        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");

        let installed = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect("直装应成功");
        assert_eq!(installed.id.to_string(), "demo@inline");
        assert_eq!(installed.asset.name, name);
        assert_eq!(installed.entry.version, "0.1.0");
        assert_eq!(
            installed.entry.checksum_sha256.as_deref(),
            Some(sha256_bytes(&archive).as_str()),
            "记账条目必须带校验通过的摘要"
        );
        assert!(installed.entry.install_path.join("payload.txt").is_file());
        // 摘要已落盘:重新加载后仍在。
        let reloaded = PluginManager::load(root.path()).expect("重新加载");
        assert_eq!(
            reloaded.entries_for(&installed.id)[0]
                .checksum_sha256
                .as_deref(),
            Some(sha256_bytes(&archive).as_str())
        );
        // 同 (id, scope) 重复安装被拒,不会产生第二份缓存。
        assert!(
            install_from_release(
                &mut manager,
                &locator(&server),
                "demo",
                TRIPLE,
                PluginScope::User
            )
            .await
            .is_err()
        );
        assert_eq!(manager.list_installed().len(), 1);

        // 平台不匹配:错误里列出已有平台,且不发起下载。
        let message = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            "riscv64gc-unknown-linux-gnu",
            PluginScope::User,
        )
        .await
        .expect_err("缺包应报错")
        .to_string();
        assert!(
            message.contains("仅有 aarch64-apple-darwin, x86_64-unknown-linux-gnu"),
            "{message}"
        );
        let downloads = server
            .received_requests()
            .await
            .expect("请求记录")
            .iter()
            .filter(|request| request.url.path() == format!("/dl/{name}"))
            .count();
        // 首次安装 + 重复安装尝试各下载一次;平台不匹配那次不得再下载。
        assert_eq!(downloads, 2);
    }

    #[tokio::test]
    async fn release_install_rejects_tampered_assets_without_touching_state() {
        let server = MockServer::start().await;
        let (name, archive, other_name, other) = release_files();
        // 清单里本平台包的摘要是别的文件的:模拟下载损坏或附件被替换。
        let tampered = format!(
            "{}  {other_name}\n{}  {name}\n",
            sha256_bytes(&other),
            sha256_bytes(b"replaced")
        );
        mount_release(
            &server,
            [(&name, &archive), (&other_name, &other)],
            Some(&tampered),
        )
        .await;
        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");
        let message = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("篡改应被拒")
        .to_string();
        assert!(message.contains("checksum 不匹配"), "{message}");
        assert!(
            manager.list_installed().is_empty(),
            "校验失败不得留下安装记录"
        );
        assert!(
            !root.path().join("cache").exists(),
            "校验失败不得触碰插件缓存"
        );
    }

    #[tokio::test]
    async fn release_install_requires_a_published_checksum_manifest() {
        let server = MockServer::start().await;
        let (name, archive, other_name, other) = release_files();
        mount_release(&server, [(&name, &archive), (&other_name, &other)], None).await;
        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");
        let message = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("缺清单应被拒")
        .to_string();
        assert!(message.contains("缺少 SHA256SUMS.txt"), "{message}");
        assert!(manager.list_installed().is_empty());

        // 不存在的 tag:HTTP 404 要以可读错误浮出,而不是 panic 或静默成功。
        let missing = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/releases/tags/v0.0.1"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&missing)
            .await;
        let locator = ReleaseLocator::parse("acme/widgets", Some("v0.0.1"))
            .unwrap()
            .with_api_base(missing.uri());
        let message =
            install_from_release(&mut manager, &locator, "demo", TRIPLE, PluginScope::User)
                .await
                .expect_err("404 应报错")
                .to_string();
        assert!(message.contains("404"), "{message}");
    }

    #[tokio::test]
    async fn catalog_index_resolves_per_plugin_tag_and_enforces_cli_host() {
        let server = MockServer::start().await;
        let base = server.uri();
        let pkg_name = "zhuye-plugin-demo-0.2.0-any.tar.gz";
        let pkg_bytes = build_plugin_tar_gz("demo", "0.2.0");
        let sums = format!("{}  {pkg_name}\n", sha256_bytes(&pkg_bytes));
        let index_json = serde_json::json!({
            "schema_version": 1,
            "repo": DEFAULT_PLUGIN_REPO,
            "plugins": [
                {
                    "dir": "plugin-demo",
                    "name": "demo",
                    "hosts": ["cli", "desktop"],
                    "release_tag": "plugin-demo-v0.2.0"
                },
                {
                    "dir": "remote-connect",
                    "name": "remote-connect",
                    "hosts": ["desktop"],
                    "release_tag": "remote-connect-v0.1.2"
                }
            ]
        })
        .to_string();

        Mock::given(method("GET"))
            .and(path("/repos/Asketisch/ZhuYe-Plugins/releases/tags/catalog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "assets": [{
                    "name": PLUGIN_INDEX_FILE,
                    "browser_download_url": format!("{base}/dl/{PLUGIN_INDEX_FILE}")
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{PLUGIN_INDEX_FILE}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(index_json))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/repos/Asketisch/ZhuYe-Plugins/releases/tags/plugin-demo-v0.2.0",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "assets": [
                    { "name": pkg_name, "browser_download_url": format!("{base}/dl/{pkg_name}") },
                    { "name": CHECKSUM_FILE, "browser_download_url": format!("{base}/dl/{CHECKSUM_FILE}") }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{pkg_name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(pkg_bytes))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{CHECKSUM_FILE}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");
        let locator = ReleaseLocator::parse(DEFAULT_PLUGIN_REPO, None)
            .unwrap()
            .with_api_base(&base);
        let installed =
            install_from_release(&mut manager, &locator, "demo", TRIPLE, PluginScope::User)
                .await
                .expect("经 catalog 索引与 any 包回退应直装成功");
        assert_eq!(installed.entry.version, "0.2.0");

        let denied = install_from_release(
            &mut manager,
            &locator,
            "remote-connect",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("desktop 专用插件在 CLI 侧应被清晰拒绝")
        .to_string();
        assert!(denied.contains("desktop"), "{denied}");
    }

    /// 修复回归测试:按 catalog 目录名(`plugin-demo`)直装 `demo` 须成功,且命中内置占位或未收录插件须显式拒绝。
    #[tokio::test]
    async fn catalog_index_dir_name_resolves_manifest_name_and_rejects_builtin_or_unknown() {
        let server = MockServer::start().await;
        let base = server.uri();
        let pkg_name = "zhuye-plugin-demo-0.2.0-any.tar.gz";
        let pkg_bytes = build_plugin_tar_gz("demo", "0.2.0");
        let sums = format!("{}  {pkg_name}\n", sha256_bytes(&pkg_bytes));
        let index_json = serde_json::json!({
            "schema_version": 1,
            "repo": DEFAULT_PLUGIN_REPO,
            "plugins": [
                {
                    "dir": "plugin-demo",
                    "name": "demo",
                    "hosts": ["cli", "desktop"],
                    "release_tag": "plugin-demo-v0.2.0"
                },
                {
                    "dir": "web-search",
                    "name": "web-search",
                    "hosts": ["cli"],
                    "release_tag": ""
                }
            ]
        })
        .to_string();

        Mock::given(method("GET"))
            .and(path("/repos/Asketisch/ZhuYe-Plugins/releases/tags/catalog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "assets": [{
                    "name": PLUGIN_INDEX_FILE,
                    "browser_download_url": format!("{base}/dl/{PLUGIN_INDEX_FILE}")
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{PLUGIN_INDEX_FILE}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(index_json))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/repos/Asketisch/ZhuYe-Plugins/releases/tags/plugin-demo-v0.2.0",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "assets": [
                    { "name": pkg_name, "browser_download_url": format!("{base}/dl/{pkg_name}") },
                    { "name": CHECKSUM_FILE, "browser_download_url": format!("{base}/dl/{CHECKSUM_FILE}") }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{pkg_name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(pkg_bytes))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/dl/{CHECKSUM_FILE}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");
        let locator = ReleaseLocator::parse(DEFAULT_PLUGIN_REPO, None)
            .unwrap()
            .with_api_base(&base);

        // 传入目录名 `plugin-demo`:须自动规范化为 manifest name `"demo"` 来选资产并校验 id。
        let installed = install_from_release(
            &mut manager,
            &locator,
            "plugin-demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect("传入目录名 plugin-demo 应解析到 demo@inline 成功安装");
        assert_eq!(installed.id.to_string(), "demo@inline");
        assert_eq!(installed.entry.version, "0.2.0");

        // 命中无 release_tag 的 builtin-metadata 条目:不得静默回退 /releases/latest，须提示使用 enable。
        let builtin_err = install_from_release(
            &mut manager,
            &locator,
            "web-search",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("builtin-metadata 插件应提示直接使用 plugin enable")
        .to_string();
        assert!(builtin_err.contains("enable"), "{builtin_err}");

        // catalog 索引已解析但未收录的插件名:应直接返回可用清单报错而非盲目请求 /releases/latest。
        let missing_err = install_from_release(
            &mut manager,
            &locator,
            "not-in-index",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("未收录插件应提示 catalog 可用列表")
        .to_string();
        assert!(missing_err.contains("demo"), "{missing_err}");
        assert!(!missing_err.contains("404"), "{missing_err}");
    }

    /// 修复回归测试:附件文件名与归档内 manifest `name` 不一致时必须回滚拒绝 ——
    /// 此前按文件名选包后直接落盘,`install-release demo` 可装入任意 name 的插件。
    #[tokio::test]
    async fn release_install_rolls_back_when_manifest_name_differs() {
        let server = MockServer::start().await;
        // 资产名叫 demo,归档内 manifest 却是 renamed:模拟借名伪装的发布。
        let name = format!("zhuye-plugin-demo-0.1.0-{TRIPLE}.tar.gz");
        let archive = build_plugin_tar_gz("renamed", "0.1.0");
        let sums = format!("{}  {name}\n", sha256_bytes(&archive));
        mount_release(&server, [(&name, &archive)], Some(&sums)).await;
        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");

        let message = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect_err("manifest 名不一致应被拒")
        .to_string();
        assert!(message.contains("不一致"), "{message}");
        assert!(message.contains("renamed"), "{message}");
        assert!(message.contains("已回滚"), "{message}");
        // 回滚必须干净:无记账残留、伪装插件的缓存内容已删除
        // (uninstall 只删 install_path 叶子目录,空父级目录链允许残留)。
        assert!(
            manager.list_installed().is_empty(),
            "回滚后不得留下安装记录"
        );
        assert!(
            !root.path().join("cache/inline/renamed/0.1.0").exists(),
            "回滚后不得留下伪装插件的缓存内容"
        );
        let cache = root.path().join("cache");
        let leftover_manifests: Vec<_> = walk_cache_for_manifests(&cache);
        assert!(
            leftover_manifests.is_empty(),
            "缓存根下不得残留任何插件 manifest:{leftover_manifests:?}"
        );
    }

    /// 修复回归测试:`ZHUYE_GITHUB_TOKEN` 非空时必须附加 Bearer 鉴权 ——
    /// 桩只接受带正确 Authorization 头的请求,缺头即 404,安装必然失败。
    #[tokio::test]
    // 环境变量须在 await 期间保持已设置(直装全程读 `ZHUYE_GITHUB_TOKEN`),
    // 与 CLI 侧 plugin/tests.rs 同先例:ENV_LOCK 守卫有意跨 await 持有。
    #[allow(clippy::await_holding_lock)]
    async fn release_install_uses_github_token_when_set() {
        let _env_guard = EnvVarGuard::set("ZHUYE_GITHUB_TOKEN", "t0k3n");
        let server = MockServer::start().await;
        let (name, archive, other_name, other) = release_files();
        let sums = format!("{}  {name}\n", sha256_bytes(&archive));
        let base = server.uri();
        // Release 元数据接口只接受 Bearer t0k3n:缺头 → 404 → 安装失败,以此断言鉴权真的带上了。
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/releases/latest"))
            .and(header("authorization", "Bearer t0k3n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": [
                    { "name": name, "browser_download_url": format!("{base}/dl/{name}") },
                    { "name": other_name, "browser_download_url": format!("{base}/dl/{other_name}") },
                    { "name": CHECKSUM_FILE, "browser_download_url": format!("{base}/dl/{CHECKSUM_FILE}") }
                ]
            })))
            .mount(&server)
            .await;
        for (asset_name, body) in [(&name, &archive), (&other_name, &other)] {
            Mock::given(method("GET"))
                .and(path(format!("/dl/{asset_name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body.as_slice()))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/dl/{CHECKSUM_FILE}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().expect("临时插件根");
        let mut manager = PluginManager::load(root.path()).expect("加载管理器");
        let installed = install_from_release(
            &mut manager,
            &locator(&server),
            "demo",
            TRIPLE,
            PluginScope::User,
        )
        .await
        .expect("带 token 鉴权应直装成功");
        assert_eq!(installed.id.to_string(), "demo@inline");
    }
}
