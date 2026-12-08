//! v1.4 D2:记忆分节检索 —— 把平面 MEMORY.md 按 `## 标题` 拆成条目,
//! 用 BM25(与 grep 的 rank=bm25 共用 zhuye-bm25 叶 crate)按当前
//! 查询选相关条目 + 最近使用条目,替换历史上的全量整块注入。
//!
//! 兼容性:无 `## 标题` 的旧格式整文件视为单条目 —— 条目集合退化为
//! 「整个文件」,预算装得下时输出与全量注入等价。

use std::sync::Arc;

use crate::model::MemoryScope;
use crate::storage::scope::MAX_MEMORY_INJECT_CHARS;
use crate::store::MemoryStore;

/// 一个记忆条目:`## 标题` + 正文(或无标题整文件)。
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySection {
    pub scope: MemoryScope,
    /// `##` 标题文本;无标题条目为空串。
    pub title: String,
    /// 正文(不含标题行;无标题条目为整文件)。
    pub body: String,
    /// 文件内的序号(0-based,保持原顺序 —— 「最近使用」取最大序号)。
    pub index: usize,
}

/// 把一段 memory 文本按 `## ` 标题拆条目;无任何标题时返回单条目
/// (title = 空,body = 整文件)。首个标题前的引言并入首个条目的 body。
pub fn split_sections(scope: MemoryScope, body: &str) -> Vec<MemorySection> {
    let mut sections: Vec<MemorySection> = Vec::new();
    let mut current_title = String::new();
    let mut current_body = String::new();
    let mut has_content = false;
    let mut any_title = false;

    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            // 新条目开始:先落盘上一条。
            if has_content {
                sections.push(MemorySection {
                    scope,
                    title: current_title.clone(),
                    body: current_body.trim_end().to_string(),
                    index: sections.len(),
                });
            }
            any_title = true;
            current_title = rest.trim().to_string();
            current_body.clear();
            has_content = true;
        } else {
            current_body.push_str(line);
            current_body.push('\n');
            has_content = true;
        }
    }
    if has_content {
        let title = if any_title || !current_title.is_empty() {
            current_title
        } else {
            String::new()
        };
        sections.push(MemorySection {
            scope,
            title,
            body: current_body.trim_end().to_string(),
            index: sections.len(),
        });
    }
    sections
}

/// BM25 检索:加载各 scope 的记忆 → 拆条目 → 按 `query` 相关度排序,
/// 相关度为零的条目按「越新越优先」排在相关条目之后;在 `budget`
/// 字符预算内从高到低装填。`query` 为空或全部条目装得下时退化为
/// 「原顺序全量」(等价历史行为)。
///
/// 返回已格式化的注入文本(scope 分节头沿用 `load_combined` 的形态,
/// 单 scope 时不加头)。
///
/// 泛型 `?Sized`:供 [`MemoryStore::retrieve`] 默认实现以 `&Self`
/// 调用(trait 默认方法里 `&Self` 无法强转 `&dyn MemoryStore`)。
pub fn retrieve_relevant<T: MemoryStore + ?Sized>(
    store: &T,
    scopes: &[MemoryScope],
    agent_type: &str,
    query: &str,
    budget: usize,
) -> Result<String, crate::model::MemoryError> {
    retrieve_relevant_with_keys(store, scopes, agent_type, query, budget).map(|(text, _)| text)
}

/// 带命中条目标题集合的 BM25 分节检索（供文件后端记账读命中遥测）。
pub(crate) fn retrieve_relevant_with_keys<T: MemoryStore + ?Sized>(
    store: &T,
    scopes: &[MemoryScope],
    agent_type: &str,
    query: &str,
    budget: usize,
) -> Result<(String, Vec<(MemoryScope, String)>), crate::model::MemoryError> {
    // 收集全部非空 scope 正文。
    let mut non_empty: Vec<(MemoryScope, String)> = Vec::new();
    for s in scopes {
        let body = store.load(*s, agent_type)?;
        if body.trim().is_empty() {
            continue;
        }
        non_empty.push((*s, body));
    }
    // v1.11 基建#8:topic 文件(wiki 知识库)一并入池 —— 每个 topic 文件
    // 独立拆条目,标题加 `(topic:<name>)` 来源标记(防跨文件同名歧义,
    // 顺带让 topic 名参与 BM25 打分)。MEMORY.md 全量装得下时 topic 仍
    // 参与打分(小预算场景 topic 条目可能比 MEMORY.md 条目更相关);
    // MEMORY.md 装不下且 topic 为零相关时自然被预算裁掉。
    let mut topic_sections: Vec<MemorySection> = Vec::new();
    for s in scopes {
        if matches!(s, MemoryScope::Session) {
            continue;
        }
        for topic in store.list_topics(*s, agent_type)? {
            let body = store.load_topic(*s, agent_type, &topic)?;
            if body.trim().is_empty() {
                continue;
            }
            for sec in split_sections(*s, &body) {
                let title = if sec.title.is_empty() {
                    format!("(topic:{topic})")
                } else {
                    format!("(topic:{topic}) {}", sec.title)
                };
                topic_sections.push(MemorySection {
                    scope: *s,
                    title,
                    body: sec.body,
                    index: usize::MAX,
                });
            }
        }
    }
    let has_topics = !topic_sections.is_empty();
    if non_empty.is_empty() && !has_topics {
        return Ok((String::new(), Vec::new()));
    }
    // 单 scope 无标题的场景:整文件注入,等价历史行为。
    // (topic 存在时不走该捷径 —— topic 条目需要参与相关度装箱。)
    if !has_topics {
        let full = crate::store::full_combined(non_empty.clone())?;
        // scope 标题和分隔符也占预算，空查询同样不能绕过预算。
        if full.chars().count() <= budget {
            let mut keys = Vec::new();
            for (s, body) in &non_empty {
                for sec in split_sections(*s, body) {
                    if !sec.title.is_empty() {
                        keys.push((*s, sec.title));
                    }
                }
            }
            return Ok((full, keys));
        }
    }

    // 拆条目 + BM25 打分(标题并入文档,让标题命中权重自然提升)。
    let mut sections: Vec<MemorySection> = Vec::new();
    for (s, body) in &non_empty {
        sections.extend(split_sections(*s, body));
    }
    sections.extend(topic_sections);
    let query_terms = zhuye_bm25::tokenize(query);
    // review 修复:候选项的 key 必须用「拼接后向量中的位置」而不是
    // `sec.index` —— 后者由 `split_sections` 按文件各自从 0 重排,多
    // scope(Project + User 等)拼接后会出现重复 line_no,`score_of`
    // 按 line_no 查分时跨 scope 错配(条目 A 拿到条目 B 的分数)。
    let candidates: Vec<(usize, String)> = sections
        .iter()
        .enumerate()
        .map(|(pos, sec)| {
            (
                pos,
                if sec.title.is_empty() {
                    sec.body.clone()
                } else {
                    format!("{} {}", sec.title, sec.body)
                },
            )
        })
        .collect();
    let hits = zhuye_bm25::rank_lines(&query_terms, &candidates, 1.2, 0.75);
    let score_of = |idx: usize| -> f64 {
        hits.iter()
            .find(|h| h.line_no == idx)
            .map_or(0.0, |h| h.score)
    };

    // 排序:有分的按分数降序;零分的按条目新→旧(逆文件序)。
    let mut order: Vec<usize> = (0..sections.len()).collect();
    order.sort_by(|&a, &b| {
        let (sa, sb) = (score_of(a), score_of(b));
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.cmp(&a))
    });

    // 装填(预算内尽量多;至少装一条,单条超预算时截断)。
    let multi_scope = sections
        .first()
        .is_some_and(|first| sections.iter().any(|s| s.scope != first.scope));
    let mut picked: Vec<(usize, String)> = Vec::new();
    let mut used = 0usize;
    for &idx in &order {
        let sec = &sections[idx];
        let rendered = if sec.title.is_empty() {
            sec.body.clone()
        } else {
            format!("## {}\n{}", sec.title, sec.body)
        };
        let rendered = if multi_scope {
            format!("### {} memory\n\n{}", sec.scope, rendered)
        } else {
            rendered
        };
        let separator = if picked.is_empty() { 0 } else { 2 };
        let remaining = budget.saturating_sub(used + separator);
        if remaining == 0 {
            continue;
        }
        let chars = rendered.chars().count();
        if chars <= remaining {
            used += separator + chars;
            picked.push((idx, rendered));
        } else if picked.is_empty() {
            // 最高相关的单条超过预算时按字符截断，标记本身也计入预算。
            let marker = "\n…";
            let marker_chars = marker.chars().count();
            let body_chars = remaining.saturating_sub(marker_chars);
            let mut body: String = rendered.chars().take(body_chars).collect();
            if remaining >= marker_chars {
                body.push_str(marker);
            } else {
                body = rendered.chars().take(remaining).collect();
            }
            picked.push((idx, body));
            break;
        }
    }
    // 还原文件顺序输出(注入稳定性:同集合同顺序,便于 prompt cache)。
    picked.sort_by_key(|(idx, _)| *idx);
    let keys: Vec<(MemoryScope, String)> = picked
        .iter()
        .filter_map(|(idx, _)| {
            let sec = &sections[*idx];
            (!sec.title.is_empty()).then(|| (sec.scope, sec.title.clone()))
        })
        .collect();
    let parts: Vec<String> = picked.into_iter().map(|(_, text)| text).collect();
    Ok((parts.join("\n\n"), keys))
}

/// 便捷包装:Arc store 版本(供 pre_loop 等持有 `Arc<dyn MemoryStore>`
/// 的调用方)。
pub fn retrieve_relevant_arc(
    store: &Arc<dyn MemoryStore>,
    scopes: &[MemoryScope],
    agent_type: &str,
    query: &str,
) -> Result<String, crate::model::MemoryError> {
    retrieve_relevant(
        store.as_ref(),
        scopes,
        agent_type,
        query,
        MAX_MEMORY_INJECT_CHARS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::FileMemoryStore;

    fn store_with(body: &str) -> (tempfile::TempDir, FileMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FileMemoryStore::new(dir.path(), dir.path());
        store.save(MemoryScope::Project, "agent", body).unwrap();
        (dir, store)
    }

    #[test]
    fn split_sections_by_heading() {
        let body = "intro\n## A\nalpha\n## B\nbeta";
        let secs = split_sections(MemoryScope::Project, body);
        assert_eq!(secs.len(), 3);
        assert_eq!(secs[0].title, "", "标题前引言归入无标题首条");
        assert!(secs[0].body.contains("intro"));
        assert_eq!(secs[1].title, "A");
        assert!(secs[1].body.contains("alpha"));
        assert_eq!(secs[2].title, "B");
    }

    #[test]
    fn split_sections_without_headings_single_entry() {
        let secs = split_sections(MemoryScope::Project, "just one blob");
        assert_eq!(secs.len(), 1);
        assert_eq!(secs[0].title, "");
        assert_eq!(secs[0].body, "just one blob");
    }

    #[test]
    fn retrieval_ranks_relevant_section_first() {
        let body = "## Database\nUses postgres 16 with pgbouncer.\n\n## Coding Style\nAlways run cargo fmt before commit.\n\n## Deploy\nDeploy via github actions on main.";
        let (_d, store) = store_with(body);
        let out = retrieve_relevant(
            &store,
            &[MemoryScope::Project],
            "agent",
            "which database does the project use",
            8000,
        )
        .unwrap();
        // 预算充裕时全量返回,但排序上 Database 在前(prompt cache 稳定
        // 的文件序还原 —— 此处断言内容完整)。
        assert!(out.contains("postgres 16"));
        assert!(out.contains("cargo fmt"));
    }

    #[test]
    fn retrieval_budget_drops_irrelevant() {
        // 三条长文;查询命中 coding;预算只够两条 → 无关的 Deploy 被裁掉。
        let filler = "x".repeat(120);
        let body = format!(
            "## Coding Style\nfmt first {f}\n\n## Deploy\nactions deploy {f}\n\n## Database\npostgres {f}",
            f = filler
        );
        let (_d, store) = store_with(&body);
        let out = retrieve_relevant(
            &store,
            &[MemoryScope::Project],
            "agent",
            "coding style fmt",
            400,
        )
        .unwrap();
        assert!(out.contains("Coding Style"), "命中的条目必须保留");
        assert!(
            !out.contains("Deploy") || !out.contains("Database"),
            "预算裁剪应丢掉低相关条目"
        );
    }

    #[test]
    fn retrieval_empty_query_falls_back_to_full() {
        let body = "## A\nalpha\n## B\nbeta";
        let (_d, store) = store_with(body);
        let out = retrieve_relevant(&store, &[MemoryScope::Project], "agent", "", 8000).unwrap();
        assert!(out.contains("alpha") && out.contains("beta"));
    }

    #[test]
    fn retrieval_always_obeys_character_budget_including_headings() {
        let (_dir, store) = store_with("## 中文标题\n数据库连接池的详细内容\n\n## 其他\n额外内容");
        for budget in 0..60 {
            for query in ["", "数据库"] {
                let result =
                    retrieve_relevant(&store, &[MemoryScope::Project], "agent", query, budget)
                        .unwrap();
                assert!(
                    result.chars().count() <= budget,
                    "budget={budget} query={query:?} result={result:?}"
                );
            }
        }
    }

    /// review 回归:多 scope 下候选 key 不得用按文件重排的 `sec.index`
    /// —— 修复前两个 scope 的条目 line_no 都是 0,BM25 分数跨 scope
    /// 错配(查询命中 Project 的 postgres,预算内却装进 User 的 Beta)。
    #[test]
    fn multi_scope_retrieval_scores_own_sections() {
        // Project / User 各用独立根目录,避免两 scope 写同一文件互相覆盖。
        let proj = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let store = FileMemoryStore::new(proj.path(), home.path());
        store
            .save(
                MemoryScope::Project,
                "agent",
                "## Alpha\nalpha postgres database tuning",
            )
            .unwrap();
        store
            .save(
                MemoryScope::User,
                "agent",
                "## Beta\nbeta actions deploy pipeline",
            )
            .unwrap();
        // 预算只够装一条:命中的 Alpha(postgres)必须入选。
        let out = retrieve_relevant(
            &store,
            &[MemoryScope::Project, MemoryScope::User],
            "agent",
            "postgres database tuning",
            60,
        )
        .unwrap();
        assert!(
            out.contains("postgres"),
            "命中的 Project 条目必须保留: {out}"
        );
        assert!(
            !out.contains("deploy pipeline"),
            "预算内不应装进零相关的 User 条目: {out}"
        );
    }
}
