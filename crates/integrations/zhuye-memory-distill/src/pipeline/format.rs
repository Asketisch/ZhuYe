//! 写时关键词锚点富化与条目键/正文规范化工具。
//!
//! 本模块实现「写时检索富化」核心思路：把 350M 小模型抽取或整理出的中英文同义关键词
//! 幂等地合并到记忆正文的 `关键词: ...` 尾行中，直接提升既有 `zhuye-bm25` 与 SQLite FTS5
//! 的跨表达召回率，而读侧检索零延迟开销、无需改动主循环代码。

use std::collections::HashSet;

use zhuye_memory::validate_topic_name;

/// 条目末尾用于承载检索锚点的标准前缀（兼容检索词法分词）。
pub const KEYWORDS_LINE_PREFIX: &str = "关键词:";
const MAX_KEYWORDS: usize = 8;
const MAX_KEY_CHARS: usize = 64;

/// 清洗并规范化记忆条目标题键：
/// - 去除换行、前导 `##` 标记与首尾空白；
/// - 截断到 64 字符内，绝不产生空串或破坏 Markdown 标题边界的换行符。
pub fn sanitize_entry_key(raw: &str) -> Option<String> {
    let cleaned = raw
        .replace(['\r', '\n'], " ")
        .trim()
        .trim_start_matches('#')
        .trim()
        .to_string();
    if cleaned.is_empty() || cleaned == zhuye_memory::WHOLE_DOCUMENT_KEY {
        return None;
    }
    let truncated: String = cleaned.chars().take(MAX_KEY_CHARS).collect();
    let final_key = truncated.trim().to_string();
    (!final_key.is_empty()).then_some(final_key)
}

/// 清洗专题文件名（符合 `zhuye_memory::validate_topic_name` 的 `[A-Za-z0-9_-]` 约束）。
/// 非法字符统一映射为 `-` 并折叠连续连字符，失败则返回 `None`。
pub fn sanitize_topic_slug(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if validate_topic_name(trimmed).is_ok() {
        return Some(trimmed.to_string());
    }
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch.is_whitespace() || ch == '/' || ch == '.') && !prev_dash {
            if !slug.is_empty() {
                slug.push('-');
                prev_dash = true;
            }
        }
    }
    let slug = slug.trim_matches('-').chars().take(64).collect::<String>();
    if validate_topic_name(&slug).is_ok() {
        Some(slug)
    } else {
        None
    }
}

/// 清洗条目正文：剥离可能破坏 `MEMORY.md` 边界的 `## ` 二级标题行，并对敏感凭据脱敏。
pub fn sanitize_entry_body(raw: &str) -> String {
    let sanitized_lines: Vec<String> = raw
        .lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("## ") {
                format!("### {rest}")
            } else {
                line.to_string()
            }
        })
        .collect();
    let joined = sanitized_lines.join("\n").trim().to_string();
    zhuye_sanitize::redact_string(&joined)
}

/// 幂等合并/追加写时检索锚点（`关键词: ...`）。
///
/// 若原正文已包含 `关键词:` 行，则提取已有关键词与 `new_keywords` 大小写不敏感去重合并后
/// 原地替换该行；若不包含则追加到正文末尾。保证反复整理后不会产生重复的关键词行。
pub fn format_enriched_body(body: &str, new_keywords: &[String], enrich_enabled: bool) -> String {
    let cleaned_body = sanitize_entry_body(body);
    if !enrich_enabled {
        return cleaned_body;
    }

    let mut body_lines: Vec<&str> = Vec::new();
    let mut existing_kw: Vec<String> = Vec::new();
    for line in cleaned_body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_keywords_prefix(trimmed) {
            for kw in rest.split([',', '，', ';', '、']) {
                let k = kw.trim();
                if !k.is_empty() {
                    existing_kw.push(k.to_string());
                }
            }
        } else {
            body_lines.push(line);
        }
    }

    let core_body = body_lines.join("\n").trim().to_string();
    let merged_keywords =
        dedup_keywords(existing_kw.into_iter().chain(new_keywords.iter().cloned()));
    if merged_keywords.is_empty() {
        return core_body;
    }
    if core_body.is_empty() {
        format!("{KEYWORDS_LINE_PREFIX} {}", merged_keywords.join(", "))
    } else {
        format!(
            "{core_body}\n{KEYWORDS_LINE_PREFIX} {}",
            merged_keywords.join(", ")
        )
    }
}

fn strip_keywords_prefix(line: &str) -> Option<&str> {
    line.strip_prefix("关键词:")
        .or_else(|| line.strip_prefix("关键词："))
        .or_else(|| line.strip_prefix("Keywords:"))
        .or_else(|| line.strip_prefix("keywords:"))
}

fn dedup_keywords(iter: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in iter {
        let cleaned = raw.replace(['\r', '\n'], " ").trim().to_string();
        if cleaned.chars().count() < 2 || cleaned.chars().count() > 32 {
            continue;
        }
        let norm = cleaned.to_ascii_lowercase();
        if seen.insert(norm) {
            out.push(cleaned);
            if out.len() >= MAX_KEYWORDS {
                break;
            }
        }
    }
    out
}

/// 抽取正文里已有的关键词列表（供 UI/诊断展示或判别是否缺检索锚点）。
pub fn extract_keywords_from_body(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in body.lines() {
        if let Some(rest) = strip_keywords_prefix(line.trim()) {
            for kw in rest.split([',', '，', ';', '、']) {
                let k = kw.trim();
                if !k.is_empty() {
                    out.push(k.to_string());
                }
            }
        }
    }
    dedup_keywords(out.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriches_keywords_idempotently_and_protects_headings() {
        let first = format_enriched_body(
            "## 子标题误入\n认证 token 过期时返回 401，需刷新 refresh_token。",
            &["登录".into(), "auth".into(), "401".into()],
            true,
        );
        assert!(
            !first.contains("\n## "),
            "二级标题必须降级为三级避免破坏边界"
        );
        assert!(first.contains("### 子标题误入"));
        assert!(first.contains("关键词: 登录, auth, 401"));

        let second = format_enriched_body(
            &first,
            &["AUTH".into(), "token刷新".into(), "401".into()],
            true,
        );
        assert_eq!(second.matches("关键词:").count(), 1, "关键词行不得重复追加");
        assert!(second.contains("token刷新"));
    }

    #[test]
    fn keyword_enrichment_boosts_existing_bm25_retrieval() {
        // 验证端到端核心价值：原本只写英文技术术语的条目经写时中英文关键词富化后，
        // 即使不启用模型在线召回，现有 zhuye-bm25 也能凭口语中文问题准确命中。
        let dir = tempfile::tempdir().unwrap();
        let store =
            zhuye_memory::FileMemoryStore::with_user_data_dir(dir.path(), dir.path().join("home"));
        use zhuye_memory::{EntryWriteOptions, MemoryScope, MemoryStore};

        let raw_body = "JWT expiration triggers HTTP 401; call refresh_session().";
        let enriched = format_enriched_body(
            raw_body,
            &["登录失败".into(), "认证过期".into(), "鉴权".into()],
            true,
        );
        store
            .add_entry(
                MemoryScope::Project,
                "default",
                "auth-refresh",
                &enriched,
                &EntryWriteOptions::default(),
            )
            .unwrap();
        store
            .add_entry(
                MemoryScope::Project,
                "default",
                "db-port",
                "PostgreSQL 监听在 5432 端口",
                &EntryWriteOptions::default(),
            )
            .unwrap();

        let hit = store
            .retrieve(&[MemoryScope::Project], "default", "登录失败怎么处理", 120)
            .unwrap();
        assert!(hit.contains("auth-refresh"), "BM25 应命中富化条目: {hit}");
    }

    #[test]
    fn sanitize_key_and_topic_slug() {
        assert_eq!(
            sanitize_entry_key("  ## 部署\n命令 "),
            Some("部署 命令".into())
        );
        assert_eq!(sanitize_entry_key("(all)"), None);
        assert_eq!(
            sanitize_topic_slug("Auth / Flow.v2"),
            Some("auth-flow-v2".into())
        );
    }
}
