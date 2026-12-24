//! `turn-meter` 进程内 `RuntimePlugin` —— 回合级上下文计量与压缩压力提醒。
//!
//! 实现 [`PromptSectionContributor`]（[`SectionPlacement::DynamicReminder`]）：仅在动态提醒槽
//! 渲染 `PromptSectionContext::turn_meter_line`，零侵扰主前缀缓存，并在上下文接近阈值时提示模型收敛。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zhuye_prompt::{PromptSectionContext, PromptSectionContributor, SectionPlacement};

use crate::manifest::{PluginUiHintEntry, PluginUiHints, PluginUiSlot};
use crate::native::{PluginContributions, PluginMountContext, RuntimePlugin};

/// `turn-meter` 插件配置（对应 `[plugins.config.turn-meter]`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnMeterConfig {
    /// 当上下文利用率超过该比例且 `show_always == false` 时仅在高水位输出提醒。
    pub warn_ratio: f64,
    /// 是否只要有计量行就注入到 `DynamicReminder`（默认 `true`）。
    pub show_always: bool,
}

impl Default for TurnMeterConfig {
    fn default() -> Self {
        Self {
            warn_ratio: 0.80,
            show_always: true,
        }
    }
}

impl TurnMeterConfig {
    pub fn apply_plugin_json_override(&mut self, val: &serde_json::Value) {
        let Some(obj) = val.as_object() else {
            return;
        };
        // 修复原因/依据：f64::NAN.clamp(0.1, 0.99) 仍为 NaN，转 u32 后退化为 0 导致 ctx=0% 也触发告警。
        if let Some(r) = obj
            .get("warn_ratio")
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite())
        {
            self.warn_ratio = r.clamp(0.1, 0.99);
        }
        if let Some(b) = obj.get("show_always").and_then(serde_json::Value::as_bool) {
            self.show_always = b;
        }
    }
}

fn parse_ctx_pct(line: &str) -> Option<u32> {
    let idx = line.find("ctx=")?;
    let rest = &line[idx + 4..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok()
}

struct TurnMeterSection {
    cfg: TurnMeterConfig,
}

impl PromptSectionContributor for TurnMeterSection {
    fn section_id(&self) -> &str {
        "turn_meter"
    }

    fn placement(&self) -> SectionPlacement {
        SectionPlacement::DynamicReminder
    }

    fn render_section(&self, _workspace: &std::path::Path, _model_spec: &str) -> Option<String> {
        None
    }

    fn render_with_context(&self, ctx: &PromptSectionContext<'_>) -> Option<String> {
        let line = ctx.turn_meter_line?.trim();
        if line.is_empty() {
            return None;
        }
        if self.cfg.show_always {
            return Some(line.to_string());
        }
        let warn_pct = (self.cfg.warn_ratio * 100.0).round() as u32;
        if parse_ctx_pct(line).is_some_and(|pct| pct >= warn_pct) {
            Some(format!(
                "{line}（上下文已达告警阈值，请收敛当前变更或持久化关键状态）"
            ))
        } else {
            None
        }
    }
}

/// `turn-meter` 进程内默认开启插件。
#[derive(Default)]
pub struct TurnMeterPlugin;

impl TurnMeterPlugin {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl RuntimePlugin for TurnMeterPlugin {
    fn name(&self) -> &str {
        "turn-meter"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![PluginUiHintEntry {
                id: "turn-meter-tab".into(),
                slot: PluginUiSlot::TelemetryTab,
                label: "回合上下文计量".into(),
                description: Some("向动态提醒槽注入当前回合工具/Token/耗时与压缩压力".into()),
                command: None,
            }],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let mut cfg = TurnMeterConfig::default();
        cfg.apply_plugin_json_override(&ctx.config);
        Ok(PluginContributions {
            prompt_sections: vec![Arc::new(TurnMeterSection { cfg })],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_meter_renders_dynamic_reminder_from_context() {
        let sec = TurnMeterSection {
            cfg: TurnMeterConfig::default(),
        };
        assert_eq!(sec.placement(), SectionPlacement::DynamicReminder);
        let p = std::path::PathBuf::from("/tmp");
        let empty = PromptSectionContext::minimal(&p, "mock/test");
        assert!(sec.render_with_context(&empty).is_none());

        let mut populated = PromptSectionContext::minimal(&p, "mock/test");
        populated.turn_meter_line =
            Some("[TurnMeter] iter=2 tools=4 ctx=42% compact=false elapsed=120ms");
        let rendered = sec.render_with_context(&populated).unwrap();
        assert!(rendered.contains("iter=2"));
        assert!(rendered.contains("ctx=42%"));
    }
}
