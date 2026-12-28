//! 技能与记忆自动策展的文字体系幻觉门禁及容量前置校验。
//!
//! 设计依据：
//! 1. 后台小模型偶尔会在摘要或技能提炼时幻觉出输入对话从未出现过的文字体系（如中文任务混入西里尔文/阿拉伯文），
//!    若未拦截直接写入甚至连带删除旧条目，将造成不可逆污染；
//! 2. 当已激活技能数达到上限时，须在提议/暂存阶段提前阻断 `create`，仅允许 `update` 既有技能。

use std::collections::BTreeSet;

use crate::model::SkillError;

/// 默认单工作区最大激活技能数（供未显式配置时参考）。
pub const DEFAULT_MAX_ACTIVE_SKILLS: usize = 128;

/// 非拉丁文字体系分类（Latin 始终视为通用技术文本放行；Han/Hiragana/Katakana 合并为 CJK）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScriptFamily {
    Cjk,
    Hangul,
    Cyrillic,
    Arabic,
    Hebrew,
    Devanagari,
    Thai,
    Greek,
    OtherNonLatin,
}

impl ScriptFamily {
    /// 返回文字体系稳定标签。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cjk => "cjk",
            Self::Hangul => "hangul",
            Self::Cyrillic => "cyrillic",
            Self::Arabic => "arabic",
            Self::Hebrew => "hebrew",
            Self::Devanagari => "devanagari",
            Self::Thai => "thai",
            Self::Greek => "greek",
            Self::OtherNonLatin => "other_non_latin",
        }
    }
}

fn classify_script(c: char) -> Option<ScriptFamily> {
    if !c.is_alphabetic() || c.is_ascii_alphabetic() {
        return None;
    }
    let cp = c as u32;
    if (0x4E00..=0x9FFF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x3040..=0x30FF).contains(&cp)
    {
        Some(ScriptFamily::Cjk)
    } else if (0xAC00..=0xD7AF).contains(&cp) {
        Some(ScriptFamily::Hangul)
    } else if (0x0400..=0x04FF).contains(&cp) {
        Some(ScriptFamily::Cyrillic)
    } else if (0x0600..=0x06FF).contains(&cp) {
        Some(ScriptFamily::Arabic)
    } else if (0x0590..=0x05FF).contains(&cp) {
        Some(ScriptFamily::Hebrew)
    } else if (0x0900..=0x097F).contains(&cp) {
        Some(ScriptFamily::Devanagari)
    } else if (0x0E00..=0x0E7F).contains(&cp) {
        Some(ScriptFamily::Thai)
    } else if (0x0370..=0x03FF).contains(&cp) {
        Some(ScriptFamily::Greek)
    } else if cp > 0x024F {
        Some(ScriptFamily::OtherNonLatin)
    } else {
        None
    }
}

/// 检测候选文本是否包含输入上下文从未出现的文字体系异常漂移。
///
/// 判定口径：
/// - 若 `source_context` 含任意字母且候选文本中有至少 4 个字符落入来源未出现的非拉丁文字体系，
///   同时陌生文字占候选全部字母的比例超过 50%，则返回命中的陌生文字体系标签。
/// - 修复原因/依据：保留纯拉丁技术标识与合法中英混排，同时阻止整句/大段文字体系幻觉写入。
pub fn detect_unexpected_script_drift(
    candidate: &str,
    source_context: &str,
) -> Option<ScriptFamily> {
    if !source_context.chars().any(char::is_alphabetic) {
        return None;
    }
    let mut allowed: BTreeSet<ScriptFamily> = BTreeSet::new();
    for c in source_context.chars() {
        if let Some(fam) = classify_script(c) {
            allowed.insert(fam);
        }
    }
    let mut total_alpha = 0usize;
    let mut foreign_counts = std::collections::BTreeMap::<ScriptFamily, usize>::new();
    let mut foreign_total = 0usize;
    for c in candidate.chars() {
        if !c.is_alphabetic() {
            continue;
        }
        total_alpha += 1;
        if let Some(fam) = classify_script(c)
            && !allowed.contains(&fam)
        {
            *foreign_counts.entry(fam).or_insert(0) += 1;
            foreign_total += 1;
        }
    }
    if total_alpha == 0 || foreign_total < 4 {
        return None;
    }
    // 陌生文字体系占全部字母 > 50%，明确判定为文字体系幻觉（允许少数外来专有名词）。
    if foreign_total.saturating_mul(2) > total_alpha {
        return foreign_counts
            .into_iter()
            .max_by_key(|(_, cnt)| *cnt)
            .map(|(fam, _)| fam);
    }
    None
}

/// 容量前置检查：已激活技能数达上限时拒绝新增候选（允许更新既有同名技能）。
pub fn check_skill_capacity_for_stage(
    active_count: usize,
    max_skills: usize,
    is_update: bool,
) -> Result<(), SkillError> {
    if !is_update && max_skills > 0 && active_count >= max_skills {
        return Err(SkillError::Invalid(
            "skill capacity",
            format!(
                "当前已激活技能数 {active_count} 已达上限 {max_skills}，仅允许更新既有技能，禁止新增"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_unexpected_script_drift_while_allowing_cjk_latin_mix() {
        let src = "整理 Rust 工作区依赖与测试说明";
        assert!(detect_unexpected_script_drift("更新 Cargo.toml 并执行 cargo test", src).is_none());
        assert_eq!(
            detect_unexpected_script_drift("Приветмиртестированиезависимостей", src),
            Some(ScriptFamily::Cyrillic)
        );
        assert!(detect_unexpected_script_drift("使用 λ 表达式优化 Rust", src).is_none());
        assert!(detect_unexpected_script_drift("Привет", "").is_none());
    }

    #[test]
    fn rejects_new_skill_when_capacity_full_but_allows_update() {
        assert!(check_skill_capacity_for_stage(127, 128, false).is_ok());
        assert!(check_skill_capacity_for_stage(128, 128, false).is_err());
        assert!(check_skill_capacity_for_stage(128, 128, true).is_ok());
    }
}
