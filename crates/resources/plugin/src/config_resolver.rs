//! Pluginmanifest `user_config` 声明的默认值注入、类型/边界校验与敏感字段脱敏。
//!
//! 让 `PluginManifest.user_config` 真正成为可执行契约:
//! - 从 `[plugins.config.<name>]` 读取用户配置对象;
//! - 补齐声明了 `default` 的缺省键;
//! - 校验 `required`、`type`(`string` / `number` / `boolean` / `directory` / `file`)、
//!   `multiple` 以及数值 `min` / `max` 约束;
//! - 提供 `redact_sensitive_config` 在调试输出或状态摘要中遮蔽 `sensitive = true` 字段。

use serde_json::{Map, Value};

use crate::manifest::{PluginManifest, UserConfigOption, UserConfigType};

/// 基于 `manifest.user_config` 解析并校验用户传入的 `[plugins.config.<name>]`。
///
/// 允许透传清单未列出的附加键(如 `[plugins.config.model-routing]` 的
/// `tiers` / `complexity` 子表),仅对清单显式声明的 `user_config` 键执行默认值填充与约束检查。
pub fn resolve_plugin_config(
    manifest: &PluginManifest,
    raw_config: Option<&Value>,
) -> Result<Value, String> {
    let mut obj: Map<String, Value> = match raw_config {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(other) => {
            return Err(format!(
                "插件 '{}' 配置必须是 JSON/TOML 对象表,实际为 {}",
                manifest.name, other
            ));
        }
    };

    for (key, opt) in &manifest.user_config {
        let missing_or_null = obj.get(key).is_none_or(Value::is_null);
        if missing_or_null {
            if let Some(default_val) = &opt.default {
                obj.insert(key.clone(), default_val.clone());
            } else if opt.required {
                return Err(format!(
                    "插件 '{}' 缺少必填配置项 '{}' ({})",
                    manifest.name, key, opt.title
                ));
            } else {
                continue;
            }
        }

        if let Some(val) = obj.get(key) {
            validate_option(&manifest.name, key, val, opt)?;
        }
    }

    Ok(Value::Object(obj))
}

fn validate_option(
    plugin_name: &str,
    key: &str,
    val: &Value,
    opt: &UserConfigOption,
) -> Result<(), String> {
    if opt.multiple
        && let Some(arr) = val.as_array()
    {
        if opt.required && arr.is_empty() {
            return Err(format!(
                "插件 '{plugin_name}' 必填数组配置 '{key}' 不能为空"
            ));
        }
        for elem in arr {
            validate_scalar(plugin_name, key, elem, opt)?;
        }
        return Ok(());
    }
    validate_scalar(plugin_name, key, val, opt)
}

fn validate_scalar(
    plugin_name: &str,
    key: &str,
    val: &Value,
    opt: &UserConfigOption,
) -> Result<(), String> {
    match opt.r#type {
        UserConfigType::String | UserConfigType::Directory | UserConfigType::File => {
            let Some(s) = val.as_str() else {
                return Err(format!("插件 '{plugin_name}' 配置 '{key}' 期望字符串类型"));
            };
            if opt.required && s.trim().is_empty() {
                return Err(format!(
                    "插件 '{plugin_name}' 必填配置 '{key}' 不能为空字符串"
                ));
            }
        }
        UserConfigType::Boolean => {
            if !val.is_boolean() {
                return Err(format!("插件 '{plugin_name}' 配置 '{key}' 期望布尔类型"));
            }
        }
        UserConfigType::Number => {
            let Some(n) = val.as_f64() else {
                return Err(format!("插件 '{plugin_name}' 配置 '{key}' 期望数值类型"));
            };
            if !n.is_finite() {
                return Err(format!(
                    "插件 '{plugin_name}' 配置 '{key}' 数值必须为有限实数"
                ));
            }
            if let Some(min) = opt.min
                && n < min
            {
                return Err(format!(
                    "插件 '{plugin_name}' 配置 '{key}' ({n}) 小于下限 {min}"
                ));
            }
            if let Some(max) = opt.max
                && n > max
            {
                return Err(format!(
                    "插件 '{plugin_name}' 配置 '{key}' ({n}) 大于上限 {max}"
                ));
            }
        }
    }
    Ok(())
}

/// 生成用于日志/UI 展示的脱敏配置副本:将 `sensitive = true` 的键替换为 `"***"`。
pub fn redact_sensitive_config(manifest: &PluginManifest, resolved: &Value) -> Value {
    let Some(map) = resolved.as_object() else {
        return resolved.clone();
    };
    let mut out = map.clone();
    for (key, opt) in &manifest.user_config {
        if opt.sensitive && out.contains_key(key) {
            out.insert(key.clone(), Value::String("***".to_string()));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_manifest() -> PluginManifest {
        let mut user_config = BTreeMap::new();
        user_config.insert(
            "hysteresis".to_string(),
            UserConfigOption {
                r#type: UserConfigType::Number,
                title: "降档迟滞轮数".to_string(),
                description: "连续多少轮简单才降档".to_string(),
                required: false,
                default: Some(serde_json::json!(2)),
                sensitive: false,
                min: Some(1.0),
                max: Some(10.0),
                multiple: false,
            },
        );
        user_config.insert(
            "api_token".to_string(),
            UserConfigOption {
                r#type: UserConfigType::String,
                title: "令牌".to_string(),
                description: "敏感密钥".to_string(),
                required: false,
                default: None,
                sensitive: true,
                min: None,
                max: None,
                multiple: false,
            },
        );
        user_config.insert(
            "endpoint".to_string(),
            UserConfigOption {
                r#type: UserConfigType::String,
                title: "端点".to_string(),
                description: "必填服务地址".to_string(),
                required: true,
                default: Some(serde_json::json!("https://example.invalid")),
                sensitive: false,
                min: None,
                max: None,
                multiple: false,
            },
        );
        PluginManifest {
            name: "demo-plugin".to_string(),
            user_config,
            ..Default::default()
        }
    }

    #[test]
    fn injects_defaults_and_redacts_sensitive() {
        let manifest = sample_manifest();
        let raw = serde_json::json!({
            "api_token": "secret-xyz",
            "extra_nested": { "k": "v" }
        });
        let resolved = resolve_plugin_config(&manifest, Some(&raw)).expect("应解析成功");
        assert_eq!(resolved["hysteresis"], serde_json::json!(2));
        assert_eq!(
            resolved["endpoint"],
            serde_json::json!("https://example.invalid")
        );
        assert_eq!(resolved["extra_nested"]["k"], serde_json::json!("v"));

        let redacted = redact_sensitive_config(&manifest, &resolved);
        assert_eq!(redacted["api_token"], serde_json::json!("***"));
        assert_eq!(redacted["hysteresis"], serde_json::json!(2));
    }

    #[test]
    fn validates_type_range_and_required() {
        let mut manifest = sample_manifest();
        manifest.user_config.get_mut("endpoint").unwrap().default = None;

        // 缺必填项报错。
        let err = resolve_plugin_config(&manifest, None).unwrap_err();
        assert!(err.contains("endpoint"), "err={err}");

        // 超出数值范围报错。
        let bad_range = serde_json::json!({
            "endpoint": "ok",
            "hysteresis": 99
        });
        let err = resolve_plugin_config(&manifest, Some(&bad_range)).unwrap_err();
        assert!(err.contains("上限"), "err={err}");

        // 类型错误报错。
        let bad_type = serde_json::json!({
            "endpoint": "ok",
            "hysteresis": "not-a-number"
        });
        let err = resolve_plugin_config(&manifest, Some(&bad_type)).unwrap_err();
        assert!(err.contains("数值"), "err={err}");
    }
}
