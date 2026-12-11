//! 插件系统提示词段贡献器契约（`PromptSectionContributor` / `SectionPlacement`）。
//!
//! 供 `zhuye-plugin`、`zhuye-core` 与内置运行时插件共同消费，无需反向依赖高层 crate。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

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
    /// 当前生效的模型 spec（格式为 `provider/model`）。
    pub model_spec: &'a str,
    /// 可选单行回合计量摘要（由 `TurnMeterSnapshot` 格式化，供计量插件直接消费）。
    pub turn_meter_line: Option<&'a str>,
    /// 当前会话权限模式（供 `plan-mode` 等模式插件按模式渲染约束提示）。
    pub permission_mode: zhuye_protocol::PermissionMode,
    /// 当前步对模型可见的工具名切片（按需供动态提示或延迟公告插件使用）。
    pub visible_tools: &'a [String],
    /// 当前图迭代步号（1 起算或 0 起算，随调用方口径）。
    pub iteration: usize,
    /// 当前回合允许的最大迭代上限。
    pub max_iterations: usize,
    /// 上一回合的中止原因（take-once 快照，供 `plan-mode` 等模式插件在中断续作时渲染提示）。
    pub previous_abort_reason: Option<zhuye_protocol::AbortReason>,
    /// 当前回合 ID（可选，供模式插件判定目标/模式是否在回合开始前已激活）。
    pub turn_id: Option<zhuye_protocol::TurnId>,
}

impl<'a> PromptSectionContext<'a> {
    /// 构造仅含基础字段的提示词段上下文（测试与轻量调用方快捷入口）。
    pub fn minimal(workspace: &'a Path, model_spec: &'a str) -> Self {
        Self {
            workspace,
            model_spec,
            turn_meter_line: None,
            permission_mode: zhuye_protocol::PermissionMode::Auto,
            visible_tools: &[],
            iteration: 0,
            max_iterations: 0,
            previous_abort_reason: None,
            turn_id: None,
        }
    }
}

/// 运行 [`PromptTransform`] 时传入的系统提示词构建上下文。
pub struct PromptTransformContext<'a> {
    /// 当前工作区根目录。
    pub workspace: &'a Path,
    /// 当前生效模型 spec。
    pub model_spec: &'a str,
    /// 当前权限模式。
    pub permission_mode: zhuye_protocol::PermissionMode,
    /// 是否使用 facade 主提示模板（而非 headless/cli 主模板）。
    pub is_facade_main: bool,
    /// 是否由自定义 agent 定义(`.zhuye/agents/*.md`)或扩展核心覆写段提供了主提示词（为 `true` 时不应被 `smart-prompt` 替换 `system.main`）。
    pub has_custom_agent_prompt: bool,
    /// 核心路径在未启用自定义主提示时所使用的基础 `system.main` 文本（供 `smart-prompt` 安全置换头部而不扰动记忆/待办段）。
    pub base_main_prompt: &'a str,
}

/// 由 `smart-prompt` 插件对外暴露的激活提示词库与选择策略快照（供 `zhuye-subagent` 等只读消费，不反向耦合运行时实现）。
#[derive(Debug, Clone)]
pub struct ActivePromptPolicySnapshot {
    /// 当前会话提示词库实例。
    pub library: Arc<crate::PromptLibrary>,
    /// 当前生效的提示词选择策略。
    pub selection: zhuye_protocol::PromptSelection,
}

/// 系统提示词冻结前缀变换器（例如 `smart-prompt` 按模型自适应替换系统主提示词层）。
pub trait PromptTransform: Send + Sync {
    /// 唯一变换器标识（用于确定性排序与缓存指纹）。
    fn transform_id(&self) -> &str;

    /// 变换当前核心系统提示词文本（严格在冻结前缀构筑阶段运行，不得夹带高频动态状态）。
    fn transform_system_prompt(&self, ctx: &PromptTransformContext<'_>, current: String) -> String;
}

/// 工具规格列表变换器（例如 `smart-prompt` 按模型自适应覆写内置工具 `description`）。
pub trait ToolSpecTransform: Send + Sync {
    /// 唯一变换器标识。
    fn transform_id(&self) -> &str;

    /// 根据当前模型 spec 对工具定义列表执行模型特定重写。
    fn transform_tool_specs(
        &self,
        model_spec: &str,
        specs: Vec<zhuye_llm::ToolSpec>,
    ) -> Vec<zhuye_llm::ToolSpec>;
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

    /// 是否在临时 `ephemeral` 段中抑制默认的「用纯文本作答」收尾指令（例如 `plan-mode` 激活时要求 `ExitPlanMode` 收口）。
    fn suppresses_default_final_ephemeral(&self, _ctx: &PromptSectionContext<'_>) -> bool {
        false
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
            model_spec: "mock/test-model",
            turn_meter_line: Some("[meter] ctx=12%"),
            permission_mode: zhuye_protocol::PermissionMode::Auto,
            visible_tools: &[],
            iteration: 0,
            max_iterations: 0,
            previous_abort_reason: None,
            turn_id: None,
        };
        assert_eq!(
            s1.render_with_context(&ctx).as_deref(),
            Some("section(a) for mock/test-model")
        );
        let fp1 = compute_sections_fingerprint(&[("a".into(), "x".into())]);
        let fp2 = compute_sections_fingerprint(&[("a".into(), "x".into())]);
        let fp3 = compute_sections_fingerprint(&[("a".into(), "y".into())]);
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
    }
}
