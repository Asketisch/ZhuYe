//! 两阶段语义整理（Consolidation）流水线：
//! 1. **阶段 1（确定性预聚簇）**：复用 `zhuye_bm25` 对同 scope 全部活跃条目构建局部语料，
//!    计算条目两两词项相关性，切分为每簇 `2..=5` 条（或缺少关键词锚点的待补齐组）；
//! 2. **阶段 2（端侧小模型语义判别）**：逐簇经 GBNF 约束生成去重合并（merges）、
//!    矛盾警示（conflicts）与检索关键词补充（enrichments）。
//!
//! 之所以必须分两阶段：350M 模型窗口虽有 32K，但一次塞入几十上百条无关记忆会产生严重
//! 注意力衰减；先用确定性 BM25 把真正主题接近的 2~5 条聚在一起，再交由 350M 精细裁决，
//! 准确率与吞吐量大幅提升。

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use zhuye_bm25::{rank_lines, tokenize};
use zhuye_memory::{MemoryEntry, MemoryScope};

use crate::DistillError;
use crate::config::MemoryDistillConfig;
use crate::engine::DistillEngine;
use crate::pipeline::format::{
    extract_keywords_from_body, format_enriched_body, sanitize_entry_key,
};
use crate::pipeline::schemas::{
    CONSOLIDATE_CLUSTER_SCHEMA, ClusterConsolidateOutput, ConflictNote, KeywordEnrichment,
    MergeProposal,
};
use crate::staging::{StagingPayload, StagingStore};
use crate::store_bridge::{MemoryStoreBridge, StoreWriteOutcome, WriteAuthority};

const CONSOLIDATE_SYSTEM_PROMPT: &str = "\
你是本地记忆整理助手，正在审查同一主题簇内的 2~5 条记忆。
请识别并输出结构化整理方案：
1. merges：仅当两条或多条确实表达同一事物、或新条目明显替代旧过时条目的信息时合并（keep_key 选最清晰的标题，drop_keys 列要删除的冗余旧键，merged_content 合并全部有效信息且不丢细节，keywords 给 3~6 个中英文检索词）。
2. conflicts：若条目彼此存在难以自动判定对错的矛盾，列出 key_a/key_b 与简短说明，不要贸然合并删除。
3. enrichments：若某独立条目缺少 `关键词:` 行，补充 3~5 个中英文检索关键词。
若所有条目各司其职且无冗余，全部返回空数组。";

const MAX_CLUSTER_SIZE: usize = 5;
const MAX_CLUSTER_CHARS: usize = 3_200;
const MIN_CLUSTER_RATIO: f64 = 0.22;

/// 语义整理完整报告。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConsolidateReport {
    pub scope: String,
    pub total_entries: usize,
    pub clusters_evaluated: usize,
    pub merges: Vec<MergeProposal>,
    pub conflicts: Vec<ConflictNote>,
    pub enrichments: Vec<KeywordEnrichment>,
    pub applied_merges: usize,
    pub applied_enrichments: usize,
    pub staged_suggestions: usize,
    pub dry_run: bool,
}

/// 纯函数：使用 `zhuye-bm25` 把活跃条目聚为紧凑主题簇（每簇 `2..=5` 条）+ 缺关键词孤立簇。
///
/// 返回的每个分组都是 `entries` 的下标切片，保证每组总字符数可控、不超出小模型聚焦窗口。
pub fn precluster_entries(entries: &[MemoryEntry]) -> Vec<Vec<usize>> {
    let n = entries.len();
    if n == 0 {
        return Vec::new();
    }
    if n <= MAX_CLUSTER_SIZE
        && entries.iter().map(|e| e.value.len()).sum::<usize>() <= MAX_CLUSTER_CHARS
    {
        let needs_work = n >= 2
            || entries
                .iter()
                .any(|e| extract_keywords_from_body(&e.value).is_empty());
        return if needs_work {
            vec![(0..n).collect()]
        } else {
            Vec::new()
        };
    }

    let candidates: Vec<(usize, String)> = entries
        .iter()
        .enumerate()
        .map(|(idx, e)| (idx, format!("{} {}", e.key, e.value)))
        .collect();

    let mut adjacency: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (i, (_, text)) in candidates.iter().enumerate() {
        let mut unique_q: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for tok in tokenize(text) {
            if seen.insert(tok.clone()) {
                unique_q.push(tok);
            }
        }
        if unique_q.is_empty() {
            continue;
        }
        let hits = rank_lines(&unique_q, &candidates, 1.5, 0.75);
        let self_score = hits
            .iter()
            .find(|h| h.line_no == i)
            .map_or(0.0, |h| h.score);
        if self_score <= 0.0 {
            continue;
        }
        for hit in hits {
            if hit.line_no == i {
                continue;
            }
            let ratio = hit.score / self_score;
            if ratio >= MIN_CLUSTER_RATIO {
                adjacency[i].push((hit.line_no, ratio));
            }
        }
        adjacency[i].sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    }

    let mut assigned = vec![false; n];
    let mut clusters: Vec<Vec<usize>> = Vec::new();

    // 贪心成簇：从关联边最多的条目起手，拉入最相似邻居直到达到尺寸或字符预算上限。
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(adjacency[i].len()));

    for seed in order {
        if assigned[seed] || adjacency[seed].is_empty() {
            continue;
        }
        let mut group = vec![seed];
        let mut chars = entries[seed].key.len() + entries[seed].value.len();
        assigned[seed] = true;

        for &(nbr, _) in &adjacency[seed] {
            if group.len() >= MAX_CLUSTER_SIZE {
                break;
            }
            if assigned[nbr] {
                continue;
            }
            let next_chars = chars + entries[nbr].key.len() + entries[nbr].value.len();
            if next_chars > MAX_CLUSTER_CHARS {
                continue;
            }
            assigned[nbr] = true;
            group.push(nbr);
            chars = next_chars;
        }
        if group.len() >= 2 {
            clusters.push(group);
        } else {
            // 仅有一条无法成对，回退标记，交给后续缺关键词批量富化组处理。
            assigned[seed] = false;
        }
    }

    // 未成簇但缺少 `关键词:` 行的孤立条目，打包成至多 5 条的小批交由小模型补全检索锚点。
    let mut enrich_batch: Vec<usize> = Vec::new();
    let mut batch_chars = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        if assigned[idx] || !extract_keywords_from_body(&entry.value).is_empty() {
            continue;
        }
        let item_len = entry.key.len() + entry.value.len();
        if !enrich_batch.is_empty()
            && (enrich_batch.len() >= MAX_CLUSTER_SIZE
                || batch_chars + item_len > MAX_CLUSTER_CHARS)
        {
            clusters.push(std::mem::take(&mut enrich_batch));
            batch_chars = 0;
        }
        enrich_batch.push(idx);
        batch_chars += item_len;
    }
    if !enrich_batch.is_empty() {
        clusters.push(enrich_batch);
    }

    clusters
}

/// 运行两阶段语义整理。
pub fn consolidate_scope(
    engine: &dyn DistillEngine,
    cfg: &MemoryDistillConfig,
    bridge: &MemoryStoreBridge,
    staging: &StagingStore,
    scope: MemoryScope,
    dry_run: bool,
    stage_suggestions: bool,
) -> Result<ConsolidateReport, DistillError> {
    let entries = bridge.list_entries(scope, &cfg.agent_type)?;
    let clusters = precluster_entries(&entries);

    let mut report = ConsolidateReport {
        scope: scope.to_string(),
        total_entries: entries.len(),
        clusters_evaluated: clusters.len(),
        dry_run,
        ..Default::default()
    };
    if clusters.is_empty() {
        return Ok(report);
    }

    let entry_map: HashMap<&str, &MemoryEntry> =
        entries.iter().map(|e| (e.key.as_str(), e)).collect();
    let mut raw_merges: Vec<MergeProposal> = Vec::new();
    let mut raw_conflicts: Vec<ConflictNote> = Vec::new();
    let mut raw_enrichments: Vec<KeywordEnrichment> = Vec::new();

    for group in clusters {
        let prompt = format_cluster_prompt(scope, &entries, &group);
        let json = engine.generate_json(
            CONSOLIDATE_SYSTEM_PROMPT,
            &prompt,
            CONSOLIDATE_CLUSTER_SCHEMA,
            512,
        )?;
        let out: ClusterConsolidateOutput = serde_json::from_value(json)
            .map_err(|e| DistillError::Inference(format!("解析整理 JSON 失败: {e}")))?;

        for mut m in out.merges {
            if let Some(keep) = sanitize_entry_key(&m.keep_key) {
                // 仅接收当前簇内确实存在的真实条目键，防止模型幻觉捏造键名。
                let valid_drops: Vec<String> = m
                    .drop_keys
                    .into_iter()
                    .filter(|d| d != &keep && entry_map.contains_key(d.as_str()))
                    .collect();
                if !valid_drops.is_empty() && !m.merged_content.trim().is_empty() {
                    m.keep_key = keep;
                    m.drop_keys = valid_drops;
                    raw_merges.push(m);
                }
            }
        }
        for c in out.conflicts {
            if c.key_a != c.key_b
                && entry_map.contains_key(c.key_a.as_str())
                && entry_map.contains_key(c.key_b.as_str())
            {
                raw_conflicts.push(c);
            }
        }
        for e in out.enrichments {
            if entry_map.contains_key(e.key.as_str()) && !e.keywords.is_empty() {
                raw_enrichments.push(e);
            }
        }
    }

    report.merges = raw_merges.clone();
    report.conflicts = raw_conflicts.clone();
    report.enrichments = raw_enrichments.clone();

    if dry_run {
        if stage_suggestions {
            report.staged_suggestions =
                enqueue_suggestions(staging, scope, &raw_merges, &raw_conflicts)?;
        }
        return Ok(report);
    }

    // 真实应用阶段：持进程内排他整理租约，并同步过滤掉同一条在多次合并中被删/留冲突的边界。
    let _lease =
        bridge.acquire_claim_lease(scope, &cfg.agent_type, "memory-distill-consolidate")?;
    let mut dropped_set: HashSet<String> = HashSet::new();

    for m in &raw_merges {
        if dropped_set.contains(&m.keep_key) {
            continue;
        }
        let merged_body = format_enriched_body(&m.merged_content, &m.keywords, cfg.enrich_keywords);
        let expected = entry_map.get(m.keep_key.as_str()).map(|e| e.value.as_str());
        match bridge.write_entry(
            scope,
            &cfg.agent_type,
            &m.keep_key,
            &merged_body,
            expected,
            WriteAuthority::AutoDistill,
            None,
            None,
            Some(&format!("semantic-consolidate: {}", m.reason)),
        )? {
            StoreWriteOutcome::Written { .. } => {
                for dk in &m.drop_keys {
                    bridge.delete_entry(scope, &cfg.agent_type, dk)?;
                    dropped_set.insert(dk.clone());
                }
                report.applied_merges += 1;
            }
            StoreWriteOutcome::Conflict | StoreWriteOutcome::SkippedTombstoned => {}
        }
    }

    for enr in &raw_enrichments {
        if dropped_set.contains(&enr.key) {
            continue;
        }
        let Some(orig) = entry_map.get(enr.key.as_str()) else {
            continue;
        };
        let updated = format_enriched_body(&orig.value, &enr.keywords, cfg.enrich_keywords);
        if updated == orig.value {
            continue;
        }
        if let StoreWriteOutcome::Written { .. } = bridge.write_entry(
            scope,
            &cfg.agent_type,
            &enr.key,
            &updated,
            Some(&orig.value),
            WriteAuthority::AutoDistill,
            None,
            None,
            Some("keyword-enrichment"),
        )? {
            report.applied_enrichments += 1;
        }
    }

    if !raw_conflicts.is_empty() {
        report.staged_suggestions = enqueue_suggestions(staging, scope, &[], &raw_conflicts)?;
    }

    Ok(report)
}

fn enqueue_suggestions(
    staging: &StagingStore,
    scope: MemoryScope,
    merges: &[MergeProposal],
    conflicts: &[ConflictNote],
) -> Result<usize, DistillError> {
    let mut payloads = Vec::new();
    for m in merges {
        payloads.push(StagingPayload::Merge {
            scope,
            proposal: m.clone(),
        });
    }
    for c in conflicts {
        payloads.push(StagingPayload::Conflict {
            scope,
            conflict: c.clone(),
        });
    }
    staging.enqueue(payloads)
}

fn format_cluster_prompt(scope: MemoryScope, entries: &[MemoryEntry], group: &[usize]) -> String {
    let mut out = format!(
        "作用域：{scope}，以下为同一主题候选簇内的 {} 条记忆：\n\n",
        group.len()
    );
    for &idx in group {
        let e = &entries[idx];
        out.push_str(&format!("### 条目键: {}\n{}\n\n", e.key, e.value.trim()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::StubEngine;

    #[test]
    fn precluster_groups_bm25_related_entries_and_caps_size() {
        let entries = vec![
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "auth-1".into(),
                value: "JWT 登录 鉴权 401 刷新 token 流程".into(),
                whole_document: false,
            },
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "auth-2".into(),
                value: "登录 token 过期 401 需要调 refresh 接口".into(),
                whole_document: false,
            },
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "db-1".into(),
                value: "PostgreSQL 数据库 连接池 端口 5432 关键词: postgres, db".into(),
                whole_document: false,
            },
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "db-2".into(),
                value: "PostgreSQL 数据库 迁移脚本 migrate 命令 关键词: postgres, migrate".into(),
                whole_document: false,
            },
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "k8s".into(),
                value: "Kubernetes pod 探针 liveness 配置 关键词: k8s, pod".into(),
                whole_document: false,
            },
            MemoryEntry {
                scope: MemoryScope::Project,
                key: "redis".into(),
                value: "Redis 缓存淘汰策略 volatile-lru".into(),
                whole_document: false,
            },
        ];
        let clusters = precluster_entries(&entries);
        assert!(
            clusters.len() >= 2,
            "应将相关主题分成不同小簇: {clusters:?}"
        );
        // auth-1 与 auth-2 应聚在同一簇内。
        assert!(clusters.iter().any(|g| g.contains(&0) && g.contains(&1)));
        // 缺关键词的 redis 也应被纳入待补全簇。
        assert!(clusters.iter().any(|g| g.contains(&5)));
    }

    #[test]
    fn consolidate_merges_and_deletes_dropped_keys_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data);
        let staging = StagingStore::for_workspace(&ws, &data);

        bridge
            .write_entry(
                MemoryScope::Project,
                "default",
                "build-old",
                "构建请用 cargo build",
                None,
                WriteAuthority::UserApproved,
                None,
                None,
                None,
            )
            .unwrap();
        bridge
            .write_entry(
                MemoryScope::Project,
                "default",
                "build-new",
                "构建请使用 cargo build --release，测试用 nextest",
                None,
                WriteAuthority::UserApproved,
                None,
                None,
                None,
            )
            .unwrap();

        let stub = StubEngine::from_json_values(vec![serde_json::json!({
            "merges": [{
                "keep_key": "build-new",
                "drop_keys": ["build-old"],
                "merged_content": "构建用 cargo build --release，单测用 cargo nextest run",
                "keywords": ["build", "构建", "nextest"],
                "reason": "合并新旧构建指令"
            }],
            "conflicts": [],
            "enrichments": []
        })]);

        let cfg = MemoryDistillConfig::default();
        let report = consolidate_scope(
            &stub,
            &cfg,
            &bridge,
            &staging,
            MemoryScope::Project,
            false,
            false,
        )
        .unwrap();
        assert_eq!(report.applied_merges, 1);

        let after = bridge
            .list_entries(MemoryScope::Project, "default")
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].key, "build-new");
        assert!(after[0].value.contains("关键词: build, 构建, nextest"));
    }
}
