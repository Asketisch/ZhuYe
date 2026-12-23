//! `model-routing` 插件配置解析与存量 `[routing]` 桥接。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};
use zhuye_config::ZhuyeConfig;
use zhuye_llm::routing::ModelTier;
use zhuye_protocol::ReasoningEffortMirror;

fn default_hysteresis() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

/// 启发式复杂度三档模型绑定(`cheap` / `standard` / `flagship`)。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBindingsConfig {
    #[serde(default)]
    pub cheap: Option<String>,
    #[serde(default)]
    pub standard: Option<String>,
    #[serde(default)]
    pub flagship: Option<String>,
}

impl TierBindingsConfig {
    /// 查询给定档位绑定的模型 spec(空字符串视作未配置)。
    pub fn spec_for(&self, tier: ModelTier) -> Option<&str> {
        let raw = match tier {
            ModelTier::Cheap => self.cheap.as_deref(),
            ModelTier::Standard => self.standard.as_deref(),
            ModelTier::Flagship => self.flagship.as_deref(),
        }?;
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// 是否至少配置了一个档位模型。
    pub fn has_any(&self) -> bool {
        self.spec_for(ModelTier::Cheap).is_some()
            || self.spec_for(ModelTier::Standard).is_some()
            || self.spec_for(ModelTier::Flagship).is_some()
    }
}

/// `[plugins.config.model-routing]` 插件配置与存量 `[routing.main]` 桥接视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoutingConfig {
    /// 是否启用 `TierRouter` 启发式分级选模(`None` = 当且仅当 `tiers` 非空时启用)。
    #[serde(default)]
    pub auto_tier: Option<bool>,
    /// 连续多少轮轻任务才降档(默认 2 轮,保护 prompt cache)。
    #[serde(default = "default_hysteresis")]
    pub hysteresis: u32,
    /// 三档启发式路由绑定(`cheap` / `standard` / `flagship`)。
    #[serde(default)]
    pub tiers: TierBindingsConfig,
    /// 思考强度(`low`..`ultra`)→ 模型 spec 显式映射(优先于启发式 `tiers`)。
    #[serde(default)]
    pub complexity: HashMap<ReasoningEffortMirror, String>,
    /// 当前模型凭据池全部耗尽时的跨模型降级候选列表。
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// 是否启用 `QuotaTracker` 用量记账与耗尽冷却切凭据(默认 `true`)。
    #[serde(default = "default_true")]
    pub quota_tracking: bool,
    /// 是否按 24h TTL 后台刷新 `models.dev` 模型能力目录(默认 `true`)。
    #[serde(default = "default_true")]
    pub models_dev_refresh: bool,
    /// 是否由插件后台托管 `SmartSwitchController` 主动配额轮询(默认随 `smart-switch` 插件开启)。
    #[serde(default = "default_true")]
    pub smart_switch_polling: bool,
    /// 可选默认主模型 spec(供离线 mock 检测使用)。
    #[serde(default)]
    pub default_model: Option<String>,
    /// 多凭据/多模型调度策略（`sticky` / `rotate` / `usage` / `expiry_first`）。
    #[serde(default)]
    pub strategy: zhuye_llm::RoutingStrategy,
    /// 是否启用轻量用户意图分类辅助选模（默认 `false`）。
    #[serde(default)]
    pub intent_routing: bool,
    /// 用户通过 `[active].credential` 显式钉住凭据的模型组 ID（该组不接受策略覆盖 preferred）。
    #[serde(default)]
    pub pinned_credential_provider: Option<String>,
}

impl Default for ModelRoutingConfig {
    fn default() -> Self {
        Self {
            auto_tier: None,
            hysteresis: default_hysteresis(),
            tiers: TierBindingsConfig::default(),
            complexity: HashMap::new(),
            fallbacks: Vec::new(),
            quota_tracking: true,
            models_dev_refresh: true,
            smart_switch_polling: true,
            default_model: None,
            strategy: zhuye_llm::RoutingStrategy::Sticky,
            intent_routing: false,
            pinned_credential_provider: None,
        }
    }
}

impl ModelRoutingConfig {
    /// 从完整 [`ZhuyeConfig`] 构造基底配置:
    /// 自动桥接存量 `[routing.main]` (`fallbacks` / `complexity`) 并叠加显式
    /// `[plugins.config.model-routing]`(显式新段覆盖旧段)。
    pub fn from_zhuye_config(cfg: &ZhuyeConfig, cli_model: Option<&str>) -> Self {
        let pinned_credential_provider = cfg
            .active_credential()
            .and_then(|_| cfg.active_group());
        let mut out = Self {
            fallbacks: cfg
                .routing
                .as_ref()
                .map_or_else(Vec::new, |r| r.main.fallbacks.clone()),
            complexity: cfg.effort_model_routes(),
            default_model: cli_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| cfg.routing.as_ref().and_then(|r| r.main.primary.clone()))
                .or_else(|| cfg.resolved_model_spec()),
            smart_switch_polling: zhuye_plugin::bundled_plugin_enabled_with_profile(
                "smart-switch",
                cfg.plugins.profile,
                &cfg.plugins.enabled_plugins,
                &cfg.plugins.disabled_plugins,
            ),
            strategy: cfg.routing.as_ref().map_or_default(|r| r.strategy),
            intent_routing: cfg.routing.as_ref().is_some_and(|r| r.intent_routing),
            pinned_credential_provider,
            ..Default::default()
        };

        if let Some(raw) = cfg
            .plugins
            .config
            .get("model-routing")
            .or_else(|| cfg.plugins.config.get("model-routing@inline"))
        {
            out.apply_plugin_json_override(raw);
        }
        out
    }

    /// 把 `[plugins.config.model-routing]` 中的显式字段增量覆盖到当前配置上。
    pub fn apply_plugin_json_override(&mut self, value: &serde_json::Value) {
        let Some(obj) = value.as_object() else {
            return;
        };
        if let Some(v) = obj.get("auto_tier").and_then(|v| v.as_bool()) {
            self.auto_tier = Some(v);
        }
        if let Some(v) = obj
            .get("hysteresis")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
        {
            self.hysteresis = v.max(1);
        }
        if let Some(tiers_val) = obj.get("tiers")
            && let Ok(parsed) = serde_json::from_value::<TierBindingsConfig>(tiers_val.clone())
        {
            if parsed.cheap.is_some() {
                self.tiers.cheap = parsed.cheap;
            }
            if parsed.standard.is_some() {
                self.tiers.standard = parsed.standard;
            }
            if parsed.flagship.is_some() {
                self.tiers.flagship = parsed.flagship;
            }
        }
        if let Some(comp_val) = obj.get("complexity")
            && let Ok(parsed) =
                serde_json::from_value::<HashMap<ReasoningEffortMirror, String>>(comp_val.clone())
        {
            for (k, v) in parsed {
                self.complexity.insert(k, v);
            }
        }
        if let Some(fb_val) = obj.get("fallbacks")
            && let Ok(parsed) = serde_json::from_value::<Vec<String>>(fb_val.clone())
        {
            self.fallbacks = parsed;
        }
        if let Some(v) = obj.get("quota_tracking").and_then(|v| v.as_bool()) {
            self.quota_tracking = v;
        }
        if let Some(v) = obj.get("models_dev_refresh").and_then(|v| v.as_bool()) {
            self.models_dev_refresh = v;
        }
        if let Some(v) = obj.get("smart_switch_polling").and_then(|v| v.as_bool()) {
            self.smart_switch_polling = v;
        }
        if let Some(v) = obj.get("default_model").and_then(|v| v.as_str()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.default_model = Some(trimmed.to_string());
            }
        }
        if let Some(strat_val) = obj.get("strategy")
            && let Ok(parsed) =
                serde_json::from_value::<zhuye_llm::RoutingStrategy>(strat_val.clone())
        {
            self.strategy = parsed;
        }
        if let Some(v) = obj.get("intent_routing").and_then(|v| v.as_bool()) {
            self.intent_routing = v;
        }
    }

    /// 判断 `TierRouter` 动态启发式分级是否应当生效。
    pub fn tier_routing_active(&self) -> bool {
        self.tiers.has_any() && self.auto_tier.unwrap_or(true)
    }

    /// 供 `RuntimePlugin::config_fingerprint` 判定 `[routing]` 或基底配置是否发生变化。
    pub fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.auto_tier.hash(&mut h);
        self.hysteresis.hash(&mut h);
        self.tiers.cheap.hash(&mut h);
        self.tiers.standard.hash(&mut h);
        self.tiers.flagship.hash(&mut h);
        let mut comp: Vec<(&ReasoningEffortMirror, &String)> = self.complexity.iter().collect();
        comp.sort_by_key(|(k, _)| format!("{k:?}"));
        for (k, v) in comp {
            format!("{k:?}").hash(&mut h);
            v.hash(&mut h);
        }
        self.fallbacks.hash(&mut h);
        self.quota_tracking.hash(&mut h);
        self.models_dev_refresh.hash(&mut h);
        self.smart_switch_polling.hash(&mut h);
        self.default_model.hash(&mut h);
        self.strategy.hash(&mut h);
        self.intent_routing.hash(&mut h);
        self.pinned_credential_provider.hash(&mut h);
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridges_legacy_routing_and_allows_plugin_override() {
        let toml_str = r#"
            [routing.main]
            primary = "openai/gpt-5"
            fallbacks = ["anthropic/claude-sonnet-4", "deepseek/deepseek-chat"]

            [routing.main.complexity]
            low = "openai/gpt-4o-mini"
            high = "anthropic/claude-opus-4"

            [plugins.config.model-routing]
            hysteresis = 4
            fallbacks = ["zhipu/glm-4.5"]

            [plugins.config.model-routing.tiers]
            cheap = "openai/gpt-4o-mini"
            flagship = "anthropic/claude-opus-4"

            [plugins.config.model-routing.complexity]
            high = "openai/o3"
        "#;
        let zhuye_cfg: ZhuyeConfig = toml::from_str(toml_str).unwrap();
        let cfg = ModelRoutingConfig::from_zhuye_config(&zhuye_cfg, None);

        assert!(cfg.tier_routing_active());
        assert_eq!(cfg.hysteresis, 4);
        assert_eq!(cfg.fallbacks, vec!["zhipu/glm-4.5"]);
        assert_eq!(
            cfg.complexity
                .get(&ReasoningEffortMirror::Low)
                .map(String::as_str),
            Some("openai/gpt-4o-mini")
        );
        // 显式 [plugins.config.model-routing.complexity] 覆盖旧 [routing.main.complexity]。
        assert_eq!(
            cfg.complexity
                .get(&ReasoningEffortMirror::High)
                .map(String::as_str),
            Some("openai/o3")
        );
    }

    #[test]
    fn auto_tier_stays_off_when_no_tiers_bound() {
        let cfg = ModelRoutingConfig::default();
        assert!(!cfg.tier_routing_active());
    }
}
