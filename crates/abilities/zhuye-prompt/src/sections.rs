//! 插件系统提示词段贡献器契约（`PromptSectionContributor` / `SectionPlacement`）。
//!
//! 供 `zhuye-plugin`、`zhuye-core` 与内置运行时插件共同消费，无需反向依赖高层 crate。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// 插件提示词段注入位置策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SectionPlacement {
    /// 首轮组装进 `PromptPrefixCache` 核心前缀块（内容变更时触发缓存失效）。
    /// 适合稳定约束或极简档位主体替换。
    #[default]
    FrozenHeader,
    /// 由 `pre_loop` 经 `<system-reminder><dynamic-context>` 尾部消息通道注入，
    /// 严格保持首段字节不变，零破坏 provider KV-Cache（适合 `turn-meter` 与 `memory-curator`）。
    DynamicReminder,
}

/// 渲染插件提示词段时传入的只读上下文。
pub struct PromptSectionContext<'a> {
    /// 当前工作区根目录。
    pub workspace: &'a Path,
    /// 当前生效的模型 spec（例如 `anthropic/claude-sonnet-4`）。
    pub model_spec: &'a str,
    /// 可选单行回合计量摘要（由 `TurnMeterSnapshot` 格式化，供计量插件直接消费）。
    pub turn_meter_line: Option<&'a str>,
}

/// 进程内插件或运行时组件向主提示词流水线贡献段落的统一 trait。
pub trait PromptSectionContributor: Send + Sync {
    /// 唯一提示词段落标识（用于确定性排序、缓存指纹生成与热卸载清理）。
    fn section_id(&self) -> &str;

    /// 返回该段落的注入位置策略（默认为 [`SectionPlacement::FrozenHeader`]）。
    fn placement(&self) -> SectionPlacement {
        SectionPlacement::FrozenHeader
    }

    /// 当 `placement() == SectionPlacement::FrozenHeader` 且返回 `true` 时，
    /// 本段渲染结果（若为 `Some`）将替代默认 `system.main` 核心正文（例如 `minimal` 极简档）。
    fn overrides_core_prompt(&self) -> bool {
        false
    }

    /// 根据工作区与当前模型 spec 渲染本段提示词；返回 `None` 表示当前无需注入。
    fn render_section(&self, workspace: &Path, model_spec: &str) -> Option<String>;

    /// 带完整上下文的渲染入口；默认委托给 [`Self::render_section`] 以兼容既有实现。
    fn render_with_context(&self, ctx: &PromptSectionContext<'_>) -> Option<String> {
        self.render_section(ctx.workspace, ctx.model_spec)
    }
}

/// 为已排序的 `(section_id, rendered_text)` 冻结段落切片计算稳定缓存指纹。
pub fn compute_sections_fingerprint(sections: &[(String, String)]) -> u64 {
    let mut h = DefaultHasher::new();
    sections.len().hash(&mut h);
    for (id, body) in sections {
        id.hash(&mut h);
        body.hash(&mut h);
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummySection {
        id: &'static str,
        placement: SectionPlacement,
    }

    impl PromptSectionContributor for DummySection {
        fn section_id(&self) -> &str {
            self.id
        }

        fn placement(&self) -> SectionPlacement {
            self.placement
        }

        fn render_section(&self, _workspace: &Path, model_spec: &str) -> Option<String> {
            Some(format!("section({}) for {model_spec}", self.id))
        }
    }

    #[test]
    fn default_placement_and_fingerprint_stability() {
        let s1 = DummySection {
            id: "a",
            placement: SectionPlacement::FrozenHeader,
        };
        let s2 = DummySection {
            id: "b",
            placement: SectionPlacement::DynamicReminder,
        };
        assert_eq!(s1.placement(), SectionPlacement::FrozenHeader);
        assert_eq!(s2.placement(), SectionPlacement::DynamicReminder);
        assert!(!s1.overrides_core_prompt());
        let ctx = PromptSectionContext {
            workspace: Path::new("/tmp"),
            model_spec: "openai/gpt-5",
            turn_meter_line: Some("[meter] ctx=12%"),
        };
        assert_eq!(
            s1.render_with_context(&ctx).as_deref(),
            Some("section(a) for openai/gpt-5")
        );
        let fp1 = compute_sections_fingerprint(&[("a".into(), "x".into())]);
        let fp2 = compute_sections_fingerprint(&[("a".into(), "x".into())]);
        let fp3 = compute_sections_fingerprint(&[("a".into(), "y".into())]);
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
    }
}
