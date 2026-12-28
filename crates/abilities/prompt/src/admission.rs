//! Append-only 增量 system section 准入规划器（参考 `deepseek-harness` `admission.ts`）。
//!
//! 解决动态 section（技能列表增减、模式切换、插件热加载）直接重写头部 system prompt
//! 导致厂商 KV Prefix Cache 失效的问题：对比已提交的 `section_id -> hash` 映射，
//! 仅在首次或显式 `needs_rebuild`（如上下文压缩重建窗口）时产出全量头部；
//! 常规变更产出增量替换/退役记录（供调用方以尾注/delta 消息追加，绝不重写冻结前缀）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 单个 system section 的变更指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SectionDelta {
    /// 新增或替换某 section 正文。
    Upsert { id: String, content: String },
    /// 退役某已提交 section（告知模型该规则已失效）。
    Retire { id: String },
}

/// 增量准入计划结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionPlan {
    /// 若为 `true`，说明需重建冻结头部（如首次会话或刚完成压缩）。
    pub full_rebuild: bool,
    /// 增量变更指令（仅 `full_rebuild == false` 时有意义）。
    pub deltas: Vec<SectionDelta>,
}

/// 已提交的 section 哈希状态（可随快照持久化）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionAdmissions {
    hashes: BTreeMap<String, u64>,
    pub needs_rebuild: bool,
}

fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

impl SectionAdmissions {
    /// 标记下次需要重建头部（典型时机：上下文压缩完成后）。
    pub fn mark_needs_rebuild(&mut self) {
        self.needs_rebuild = true;
    }

    /// 对比目标 `sections` 与当前已提交哈希表，返回准入计划并原子推进内部哈希状态。
    pub fn plan_and_commit(&mut self, sections: &BTreeMap<String, String>) -> AdmissionPlan {
        let next_hashes: BTreeMap<String, u64> = sections
            .iter()
            .map(|(k, v)| (k.clone(), fnv1a_64(v)))
            .collect();

        if self.needs_rebuild || self.hashes.is_empty() {
            self.hashes = next_hashes;
            self.needs_rebuild = false;
            return AdmissionPlan {
                full_rebuild: true,
                deltas: Vec::new(),
            };
        }

        let mut deltas = Vec::new();
        for (id, new_hash) in &next_hashes {
            if self.hashes.get(id) != Some(new_hash) {
                deltas.push(SectionDelta::Upsert {
                    id: id.clone(),
                    content: sections[id].clone(),
                });
            }
        }
        for id in self.hashes.keys() {
            if !next_hashes.contains_key(id) {
                deltas.push(SectionDelta::Retire { id: id.clone() });
            }
        }
        self.hashes = next_hashes;
        AdmissionPlan {
            full_rebuild: false,
            deltas,
        }
    }
}

/// 将增量变更渲染为可直接追加于请求尾部的提醒文本（无变更时返回 `None`）。
pub fn render_section_deltas(deltas: &[SectionDelta]) -> Option<String> {
    if deltas.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    for d in deltas {
        match d {
            SectionDelta::Upsert { id, content } => {
                lines.push(format!("[section-update:{id}]\n{content}"));
            }
            SectionDelta::Retire { id } => {
                lines.push(format!(
                    "[section-retired:{id}] This guidance is no longer active."
                ));
            }
        }
    }
    Some(lines.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_emits_full_once_then_only_deltas_until_rebuild() {
        let mut adm = SectionAdmissions::default();
        let mut s = BTreeMap::new();
        s.insert("core".into(), "base rules".into());
        s.insert("skills".into(), "skill-a".into());

        let first = adm.plan_and_commit(&s);
        assert!(first.full_rebuild);
        assert!(first.deltas.is_empty());

        let same = adm.plan_and_commit(&s);
        assert!(!same.full_rebuild);
        assert!(same.deltas.is_empty());

        s.insert("skills".into(), "skill-a, skill-b".into());
        s.insert("plan".into(), "read only".into());
        let updated = adm.plan_and_commit(&s);
        assert!(!updated.full_rebuild);
        assert_eq!(updated.deltas.len(), 2);
        let rendered = render_section_deltas(&updated.deltas).unwrap();
        assert!(rendered.contains("[section-update:skills]"));
        assert!(rendered.contains("[section-update:plan]"));

        s.remove("plan");
        let retired = adm.plan_and_commit(&s);
        assert_eq!(
            retired.deltas,
            vec![SectionDelta::Retire { id: "plan".into() }]
        );

        adm.mark_needs_rebuild();
        let rebuilt = adm.plan_and_commit(&s);
        assert!(rebuilt.full_rebuild);
    }
}
