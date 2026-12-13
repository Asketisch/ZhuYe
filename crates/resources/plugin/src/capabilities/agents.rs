//! Agents capability —— 扫描 plugin 提供的 subagent markdown 定义。
//!
//! 对齐 `loadPluginAgents.ts:37-63`。每个 markdown 文件含 YAML frontmatter,
//! 字段:name / description / when-to-use / tools / disallowedTools / model /
//! maxTurns 等。本模块只解析 frontmatter 的 `name` / `description`;
//! 其余字段原样保留在 `frontmatter_raw`,由 `crate::loader::register`
//! 解析成 `SubAgentSpec` 时细分。
//!
//! 命令命名:同 commands,`<plugin_name>:<namespace>:<basename>`。

use std::path::{Path, PathBuf};

use crate::errors::{PluginError, Result};
use crate::manifest::AgentSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedAgent {
    pub name: String,
    pub file_path: PathBuf,
    pub description: Option<String>,
    /// 整个 frontmatter 块原文 —— `loader::register` 构造 `SubAgentSpec`
    /// 时解析细分。
    pub frontmatter_raw: Option<String>,
    /// frontmatter 之后的 Markdown 正文 —— 作为 subagent `system_prompt` 主体。
    pub body: String,
}

pub fn load(spec: &AgentSpec, plugin_root: &Path, plugin_name: &str) -> Result<Vec<LoadedAgent>> {
    let dirs: Vec<PathBuf> = match spec {
        AgentSpec::None => return Ok(Vec::new()),
        AgentSpec::Path(p) => vec![super::resolve_within_plugin_root(plugin_root, p, "agent")?],
        AgentSpec::Paths(paths) => paths
            .iter()
            .map(|p| super::resolve_within_plugin_root(plugin_root, p, "agent"))
            .collect::<Result<Vec<_>>>()?,
    };

    let mut out = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            tracing::warn!(path = %dir.display(), "plugin agents 目录不存在");
            continue;
        }
        scan_dir_recursive(&dir, &dir, plugin_name, &mut out)?;
    }
    Ok(out)
}

fn scan_dir_recursive(
    base: &Path,
    current: &Path,
    plugin_name: &str,
    out: &mut Vec<LoadedAgent>,
) -> Result<()> {
    for entry in std::fs::read_dir(current).map_err(|e| PluginError::ManifestIo {
        path: current.to_path_buf(),
        source: e,
    })? {
        let entry = entry.map_err(|e| PluginError::ManifestIo {
            path: current.to_path_buf(),
            source: e,
        })?;
        let path = entry.path();
        let ty = entry.file_type().map_err(|e| PluginError::ManifestIo {
            path: path.clone(),
            source: e,
        })?;
        if ty.is_dir() {
            scan_dir_recursive(base, &path, plugin_name, out)?;
        } else if ty.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            let rel = path.strip_prefix(base).unwrap_or(&path);
            let mut parts: Vec<String> = Vec::new();
            if let Some(parent) = rel.parent() {
                for seg in parent.components() {
                    if let std::path::Component::Normal(s) = seg
                        && let Some(s) = s.to_str()
                    {
                        parts.push(s.to_string());
                    }
                }
            }
            let stem = rel
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("agent")
                .to_string();
            let name = if parts.is_empty() {
                format!("{plugin_name}:{stem}")
            } else {
                format!("{plugin_name}:{}:{stem}", parts.join(":"))
            };
            let (description, frontmatter_raw, body) = parse_agent_metadata(&path)?;
            out.push(LoadedAgent {
                name,
                file_path: path,
                description,
                frontmatter_raw,
                body,
            });
        }
    }
    Ok(())
}

/// 提取 frontmatter 的 `description`、YAML 原文与 Markdown 正文。
/// 与 commands 共用解析模式 —— 兼容 `\r\n` 与无 frontmatter 的纯 Markdown 文件。
fn parse_agent_metadata(path: &Path) -> Result<(Option<String>, Option<String>, String)> {
    let text = std::fs::read_to_string(path).map_err(|e| PluginError::ManifestIo {
        path: path.to_path_buf(),
        source: e,
    })?;
    let trimmed = text.trim_start();
    if !trimmed.starts_with("---") {
        return Ok((None, None, trimmed.trim().to_string()));
    }
    let after_open = &trimmed[3..];
    let after_open_line = after_open
        .strip_prefix("\r\n")
        .or_else(|| after_open.strip_prefix('\n'))
        .unwrap_or(after_open);
    let mut front_end: Option<(usize, usize)> = None;
    let mut offset = 0usize;
    for line in after_open_line.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare.trim() == "---" {
            front_end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((front_bytes, body_start)) = front_end else {
        return Ok((None, None, trimmed.trim().to_string()));
    };
    let front = &after_open_line[..front_bytes];
    let body = after_open_line[body_start..].trim().to_string();
    let raw = Some(front.to_string());
    let mut desc = None;
    for line in front.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("description:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            desc = Some(v.to_string());
            break;
        }
    }
    Ok((desc, raw, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_none() {
        let tmp = TempDir::new().unwrap();
        assert!(
            load(&AgentSpec::None, tmp.path(), "demo")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn load_path() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("agents")).unwrap();
        std::fs::write(
            tmp.path().join("agents/review.md"),
            "---\ndescription: Review PR\n---\n# body\n",
        )
        .unwrap();
        let out = load(&AgentSpec::Path("./agents".into()), tmp.path(), "demo").unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "demo:review");
        assert_eq!(out[0].description.as_deref(), Some("Review PR"));
        assert!(out[0].frontmatter_raw.is_some());
        assert_eq!(out[0].body, "# body");
    }

    #[test]
    fn load_missing_dir_warns() {
        let tmp = TempDir::new().unwrap();
        let out = load(&AgentSpec::Path("./nonexistent".into()), tmp.path(), "demo").unwrap();
        assert!(out.is_empty());
    }
}
