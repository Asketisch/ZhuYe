//! 工具:递归复制目录与安全解包插件压缩归档（`.tar.gz` / `.tgz`）。

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// 单个归档文件条目体积上限（256 MiB，足以容纳含本地推理引擎的插件二进制）。
const MAX_ARCHIVE_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// 归档解包总字节上限（1 GiB，兼容全平台/多架构聚合包并防御解包炸弹）。
const MAX_ARCHIVE_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

/// 递归复制整个目录树。`fs::copy` 单文件版,叠加自写遍历。
///
/// 用 `walkdir` 已在 workspace.dependencies,但 v0 简单场景 std 已够用,
/// 避免引入 `dirs` 之类。若未来要支持跨设备,再换 `fs_extra`。
pub(super) fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if ty.is_symlink() {
            // 跳过 symlink,避免越界与循环;plugin 通常不需要。
            tracing::debug!(path = %from.display(), "copy_dir_all: skipping symlink");
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
        } else {
            // 修复原因/依据：FIFO / socket / 设备节点走 fs::copy 会永久阻塞或复制异常数据，仅复制普通文件。
            tracing::warn!(path = %from.display(), "copy_dir_all: skipping non-regular file");
        }
    }
    Ok(())
}

/// 将 `.tar.gz` / `.tgz` 归档安全解包到 `staging_dir` 并定位其中的插件根目录。
///
/// 安全约束：
/// - 跳过符号链接/硬链接等非常规条目，仅落盘普通文件；
/// - 逐段校验相对路径，拒绝 `..`、根路径或盘符（防 zip-slip 目录逃逸）；
/// - 对单文件与总解包字节数设置上限，防压缩炸弹耗尽磁盘/内存；
/// - Unix 下保留/恢复二进制可执行权限位（或 `bin/` 下文件的可执行位）。
pub(super) fn unpack_tar_gz_plugin(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<PathBuf, String> {
    let file = fs::File::open(archive_path)
        .map_err(|e| format!("打开归档 {}: {e}", archive_path.display()))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    let mut total_bytes: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|e| format!("读取 tar.gz 归档条目失败: {e}"))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("解析 tar.gz 条目失败: {e}"))?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err("拒绝含符号链接或硬链接的插件归档".into());
        }
        if !entry_type.is_file() {
            continue;
        }
        let raw_path = entry
            .path()
            .map_err(|e| format!("读取归档条目路径失败: {e}"))?
            .into_owned();
        let rel = sanitize_archive_rel_path(&raw_path)?;
        let declared_size = entry
            .header()
            .size()
            .map_err(|e| format!("读取归档条目大小失败: {e}"))?;
        if declared_size > MAX_ARCHIVE_FILE_BYTES {
            return Err(format!(
                "归档条目 {} 超过单文件上限 {} 字节",
                rel.display(),
                MAX_ARCHIVE_FILE_BYTES
            ));
        }
        let remaining = MAX_ARCHIVE_TOTAL_BYTES.saturating_sub(total_bytes);
        if declared_size > remaining {
            return Err(format!(
                "归档条目 {} 将导致总解压体积超过上限 {} 字节",
                rel.display(),
                MAX_ARCHIVE_TOTAL_BYTES
            ));
        }
        let out_path = staging_dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建解包目录失败: {e}"))?;
        }

        let mut out_file =
            fs::File::create(&out_path).map_err(|e| format!("创建解包文件失败: {e}"))?;
        // 修复原因/依据：此前单条目均按 MAX_ARCHIVE_FILE_BYTES 读取，多条目逼近总上限时可一次超额落盘。
        let entry_cap = MAX_ARCHIVE_FILE_BYTES.min(remaining);
        let mut limited = (&mut entry).take(entry_cap.saturating_add(1));
        let written = io::copy(&mut limited, &mut out_file)
            .map_err(|e| format!("写出解包文件 {} 失败: {e}", rel.display()))?;
        if written > MAX_ARCHIVE_FILE_BYTES {
            let _ = fs::remove_file(&out_path);
            return Err(format!("归档条目 {} 实际大小超过单文件上限", rel.display()));
        }
        total_bytes = total_bytes
            .checked_add(written)
            .ok_or_else(|| "归档总字节数溢出".to_string())?;
        if total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
            let _ = fs::remove_file(&out_path);
            return Err(format!(
                "归档总解压体积超过上限 {} 字节",
                MAX_ARCHIVE_TOTAL_BYTES
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = entry.header().mode().unwrap_or(0o644);
            let is_bin_entry = rel
                .components()
                .any(|c| c == Component::Normal(std::ffi::OsStr::new("bin")));
            let final_mode = if (mode & 0o111) != 0 || is_bin_entry {
                0o755
            } else {
                0o644
            };
            let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(final_mode));
        }
    }

    find_plugin_root_in_dir(staging_dir)
}

fn sanitize_archive_rel_path(raw: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("归档包含非法逃逸路径: {}", raw.display()));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("归档条目路径为空: {}", raw.display()));
    }
    Ok(clean)
}

fn find_plugin_root_in_dir(staging_dir: &Path) -> Result<PathBuf, String> {
    if crate::manifest::PluginManifest::find_in_dir(staging_dir).is_some() {
        return Ok(staging_dir.to_path_buf());
    }
    let mut candidates = Vec::new();
    let read_dir = fs::read_dir(staging_dir).map_err(|e| format!("扫描解包目录失败: {e}"))?;
    for entry in read_dir.flatten() {
        let p = entry.path();
        if p.is_dir() && crate::manifest::PluginManifest::find_in_dir(&p).is_some() {
            candidates.push(p);
        }
    }
    match candidates.len() {
        1 => Ok(candidates.into_iter().next().unwrap()),
        0 => Err("插件归档中未找到 plugin.toml 或 .claude-plugin/plugin.json".into()),
        _ => Err("插件归档顶层包含多个并行插件清单，无法确定安装根目录".into()),
    }
}
