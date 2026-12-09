//! 记忆事实沉淀（Distillation）流水线：
//! 对话上下文 → GBNF 结构化抽取 → 敏感词脱敏与写时关键词富化 → 写入策略分发（`staging` / `auto`）。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use zhuye_memory::{MemoryEntry, MemoryScope};

use crate::DistillError;
use crate::config::{MemoryDistillConfig, WriteMode};
use crate::engine::DistillEngine;
use crate::pipeline::format::{format_enriched_body, sanitize_entry_key, sanitize_topic_slug};
use crate::pipeline::schemas::{DISTILL_TURN_SCHEMA, DistillExtractionOutput, RawExtractedFact};
use crate::staging::{StagingPayload, StagingStore};
use crate::store_bridge::{MemoryStoreBridge, StoreWriteOutcome, WriteAuthority};

const DISTILL_SYSTEM_PROMPT: &str = "\
你是本地记忆沉淀助手。从给定对话或文本中提炼值得跨会话长期保留的项目/用户事实、工程决策或操作规范。
要求：
1. 仅抽取稳定、具体、可复用的信息（如构建命令、架构决策、接口约定、排障结论、明确偏好）；不要抽取寒暄、一次性临时报错或无依据猜测。
2. 最多产出 5 条精炼事实；没有值得保留的新信息时返回空数组 facts=[]。
3. 优先复用给定「已有记忆标题」中的同名标题键以便更新；仅当确属新主题时新建简短中文/英文标题键。
4. 为每条事实生成 3~6 个中英文检索关键词（keywords），覆盖报错码、命令名、同义词与口语表达。
5. 若信息本身较长且属于专门主题，填写英文短 slug 到 topic 字段，否则 topic 留空字符串 \"\"。
6. scope=project 表示项目特定知识，scope=user 表示跨项目个人习惯偏好。";

/// 单次沉淀执行统计结果。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DistillReport {
    /// 模型抽取出并通过置信度/清洗过滤的有效事实数。
    pub extracted: usize,
    /// `dry_run=true` 时预览条目明细（不写磁盘）。
    pub preview: Vec<DistilledFactView>,
    /// 写入待审候选箱的条数。
    pub staged: usize,
    /// 直接写入权威记忆库的条数（仅 `auto` 模式）。
    pub written: usize,
    /// 因冲突退回待审箱或被墓碑跳过的条数。
    pub skipped_or_conflicted: usize,
    /// 实际使用的落库策略。
    pub mode: String,
}

/// 供返回给工具调用方的精简事实视图。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistilledFactView {
    pub key: String,
    pub content: String,
    pub layer: String,
    pub scope: MemoryScope,
    pub keywords: Vec<String>,
    pub topic: Option<String>,
    pub confidence: f32,
}

/// 统一把单条沉淀事实落盘到 `zhuye-memory`（`AutoDistill` 与 `Staging -> Approve` 共用唯一写路径）。
#[allow(clippy::too_many_arguments)]
pub fn commit_fact_to_store(
    bridge: &MemoryStoreBridge,
    scope: MemoryScope,
    agent_type: &str,
    safe_key: &str,
    content: &str,
    keywords: &[String],
    topic: Option<&str>,
    enrich_keywords: bool,
    authority: WriteAuthority,
    source_session: Option<&str>,
    source_turn: Option<&str>,
    reason: Option<&str>,
) -> Result<(StoreWriteOutcome, String), DistillError> {
    let enriched = format_enriched_body(content, keywords, enrich_keywords);
    let mut topic_note = String::new();
    let main_value = if let Some(raw_topic) = topic
        && let Some(slug) = sanitize_topic_slug(raw_topic)
        && enriched.chars().count() > 260
    {
        bridge.upsert_topic_section(scope, agent_type, &slug, safe_key, &enriched)?;
        topic_note = format!(" (已同步专题 topics/{slug}.md)");
        format_enriched_body(
            &format!("详见专题 `topics/{slug}.md`"),
            keywords,
            enrich_keywords,
        )
    } else {
        enriched
    };

    let outcome = bridge.write_entry(
        scope,
        agent_type,
        safe_key,
        &main_value,
        None,
        authority,
        source_session,
        source_turn,
        reason,
    )?;
    Ok((outcome, topic_note))
}

/// 执行一次沉淀流水线：读取现有标题提示 → 调用小模型结构化抽取 → 过滤与脱敏 → 按策略分发落库。
#[allow(clippy::too_many_arguments)]
pub fn distill_text(
    engine: &dyn DistillEngine,
    cfg: &MemoryDistillConfig,
    bridge: &MemoryStoreBridge,
    staging: &StagingStore,
    raw_text: &str,
    forced_scope: Option<MemoryScope>,
    source_session: Option<&str>,
    source_turn: Option<&str>,
    dry_run: bool,
) -> Result<DistillReport, DistillError> {
    let redacted_input = zhuye_sanitize::redact_string(raw_text).trim().to_string();
    if redacted_input.chars().count() < 24 {
        return Ok(DistillReport {
            mode: if dry_run {
                "dry_run".into()
            } else {
                cfg.write_mode.as_str().into()
            },
            ..Default::default()
        });
    }

    let existing_project = bridge
        .list_entries(MemoryScope::Project, &cfg.agent_type)
        .unwrap_or_default();
    let existing_user = bridge
        .list_entries(MemoryScope::User, &cfg.agent_type)
        .unwrap_or_default();

    let user_prompt = build_distill_prompt(
        &redacted_input,
        &existing_project,
        &existing_user,
        forced_scope,
    );
    let json = engine.generate_json(
        DISTILL_SYSTEM_PROMPT,
        &user_prompt,
        DISTILL_TURN_SCHEMA,
        512,
    )?;
    let parsed: DistillExtractionOutput = serde_json::from_value(json)
        .map_err(|e| DistillError::Inference(format!("解析抽取 JSON 失败: {e}")))?;

    let filtered = normalize_and_filter_facts(
        parsed.facts,
        cfg.min_confidence,
        forced_scope,
        &existing_project,
        &existing_user,
    );

    let mut report = DistillReport {
        extracted: filtered.len(),
        mode: if dry_run {
            "dry_run".to_string()
        } else {
            cfg.write_mode.as_str().to_string()
        },
        ..Default::default()
    };

    if dry_run {
        report.preview = filtered
            .into_iter()
            .map(|f| DistilledFactView {
                key: f.key,
                content: format_enriched_body(&f.content, &f.keywords, cfg.enrich_keywords),
                layer: f.layer,
                scope: f.scope,
                keywords: f.keywords,
                topic: f.topic,
                confidence: f.confidence,
            })
            .collect();
        return Ok(report);
    }

    let mut to_stage: Vec<StagingPayload> = Vec::new();
    for fact in filtered {
        let preview_view = DistilledFactView {
            key: fact.key.clone(),
            content: format_enriched_body(&fact.content, &fact.keywords, cfg.enrich_keywords),
            layer: fact.layer.clone(),
            scope: fact.scope,
            keywords: fact.keywords.clone(),
            topic: fact.topic.clone(),
            confidence: fact.confidence,
        };
        report.preview.push(preview_view);

        match cfg.write_mode {
            WriteMode::Staging => {
                to_stage.push(fact.into_staging_payload(source_session, source_turn));
            }
            WriteMode::Auto => {
                match commit_fact_to_store(
                    bridge,
                    fact.scope,
                    &cfg.agent_type,
                    &fact.key,
                    &fact.content,
                    &fact.keywords,
                    fact.topic.as_deref(),
                    cfg.enrich_keywords,
                    WriteAuthority::AutoDistill,
                    source_session,
                    source_turn,
                    Some("turn-auto-distill"),
                )? {
                    (StoreWriteOutcome::Written { .. }, _) => {
                        report.written += 1;
                    }
                    (StoreWriteOutcome::Conflict, _) => {
                        // 自动写遇并发修改冲突时退回待审箱，不丢数据。
                        report.skipped_or_conflicted += 1;
                        to_stage.push(fact.into_staging_payload(source_session, source_turn));
                    }
                    (StoreWriteOutcome::SkippedTombstoned, _) => {
                        report.skipped_or_conflicted += 1;
                    }
                }
            }
        }
    }

    if !to_stage.is_empty() {
        report.staged = staging.enqueue(to_stage)?;
    }

    Ok(report)
}

struct NormalizedFact {
    key: String,
    content: String,
    layer: String,
    scope: MemoryScope,
    keywords: Vec<String>,
    topic: Option<String>,
    confidence: f32,
}

impl NormalizedFact {
    fn into_staging_payload(
        self,
        source_session: Option<&str>,
        source_turn: Option<&str>,
    ) -> StagingPayload {
        StagingPayload::Fact {
            key: self.key,
            content: self.content,
            layer: self.layer,
            scope: self.scope,
            keywords: self.keywords,
            topic: self.topic,
            confidence: self.confidence,
            source_session: source_session.map(str::to_string),
            source_turn: source_turn.map(str::to_string),
        }
    }
}

fn build_distill_prompt(
    redacted_input: &str,
    existing_project: &[MemoryEntry],
    existing_user: &[MemoryEntry],
    forced_scope: Option<MemoryScope>,
) -> String {
    let proj_keys = summarize_keys(existing_project, 25);
    let user_keys = summarize_keys(existing_user, 15);
    let scope_hint = match forced_scope {
        Some(MemoryScope::Project) => "本次请全部归类为 scope=\"project\"。",
        Some(MemoryScope::User) => "本次请全部归类为 scope=\"user\"。",
        _ => "按事实归属自行区分 scope=\"project\" 或 \"user\"。",
    };
    format!(
        "已有 project 记忆标题：{proj_keys}\n已有 user 记忆标题：{user_keys}\n{scope_hint}\n\n待沉淀对话/文本：\n{redacted_input}"
    )
}

fn summarize_keys(entries: &[MemoryEntry], cap: usize) -> String {
    if entries.is_empty() {
        return "(无)".to_string();
    }
    entries
        .iter()
        .take(cap)
        .map(|e| e.key.as_str())
        .collect::<Vec<_>>()
        .join("、")
}

fn normalize_and_filter_facts(
    raw_facts: Vec<RawExtractedFact>,
    min_confidence: f32,
    forced_scope: Option<MemoryScope>,
    existing_project: &[MemoryEntry],
    existing_user: &[MemoryEntry],
) -> Vec<NormalizedFact> {
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_facts.into_iter().take(5) {
        if raw.confidence < min_confidence {
            continue;
        }
        let Some(safe_key) = sanitize_entry_key(&raw.key) else {
            continue;
        };
        let content = zhuye_sanitize::redact_string(raw.content.trim());
        if content.chars().count() < 8 {
            continue;
        }
        let scope = match forced_scope {
            Some(MemoryScope::Project) => MemoryScope::Project,
            Some(MemoryScope::User) => MemoryScope::User,
            _ => raw.parsed_scope(),
        };
        let existing_list = match scope {
            MemoryScope::Project => existing_project,
            MemoryScope::User => existing_user,
            MemoryScope::Session => &[],
        };
        // 若已有完全同名条目且核心内容已经一致，跳过无意义重复写入。
        if existing_list
            .iter()
            .any(|e| e.key == safe_key && e.value.contains(content.trim()))
        {
            continue;
        }
        let sig = format!("{scope}:{}", safe_key.to_ascii_lowercase());
        if !seen_keys.insert(sig) {
            continue;
        }
        let topic = sanitize_topic_slug(&raw.topic);
        out.push(NormalizedFact {
            key: safe_key,
            content,
            layer: raw.normalized_layer().to_string(),
            scope,
            keywords: raw.keywords,
            topic,
            confidence: raw.confidence.clamp(0.0, 1.0),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::StubEngine;

    #[test]
    fn distill_respects_confidence_staging_and_auto_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data);
        let staging = StagingStore::for_workspace(&ws, &data);

        let stub = StubEngine::from_json_values(vec![
            serde_json::json!({
                "facts": [
                    {
                        "key": "构建方式",
                        "content": "使用 cargo nextest run 运行单元测试",
                        "layer": "procedural",
                        "scope": "project",
                        "keywords": ["test", "单测", "nextest"],
                        "topic": "",
                        "confidence": 0.88
                    },
                    {
                        "key": "低置信猜测",
                        "content": "可能以后会改目录结构",
                        "layer": "episodic",
                        "scope": "project",
                        "keywords": ["目录"],
                        "topic": "",
                        "confidence": 0.4
                    }
                ]
            }),
            serde_json::json!({
                "facts": [
                    {
                        "key": "包管理器",
                        "content": "前端依赖统一采用 pnpm 管理",
                        "layer": "semantic",
                        "scope": "project",
                        "keywords": ["pnpm", "前端包管理"],
                        "topic": "",
                        "confidence": 0.92
                    }
                ]
            }),
        ]);

        let cfg_staging = MemoryDistillConfig::default();
        let r1 = distill_text(
            &stub,
            &cfg_staging,
            &bridge,
            &staging,
            "用户确认以后都用 cargo nextest run 跑全部单测，不要直接 cargo test。",
            None,
            Some("sess-1"),
            Some("turn-1"),
            false,
        )
        .unwrap();
        assert_eq!(r1.extracted, 1, "低置信条目必须被阈值过滤");
        assert_eq!(r1.staged, 1);
        assert_eq!(r1.written, 0);
        assert_eq!(staging.list().unwrap().len(), 1);

        let cfg_auto = MemoryDistillConfig {
            write_mode: WriteMode::Auto,
            ..Default::default()
        };
        let r2 = distill_text(
            &stub,
            &cfg_auto,
            &bridge,
            &staging,
            "本项目 frontend 目录使用 pnpm 安装依赖，禁止使用 npm。",
            None,
            Some("sess-2"),
            Some("turn-2"),
            false,
        )
        .unwrap();
        assert_eq!(r2.written, 1);
        let entries = bridge
            .list_entries(MemoryScope::Project, "default")
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "包管理器");
        assert!(entries[0].value.contains("关键词: pnpm, 前端包管理"));
    }
}
