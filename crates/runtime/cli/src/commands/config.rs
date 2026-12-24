//! `zhuye config ...` —— 读 / 设 / 取消单个 config key;`show` 默认隐藏凭据。

use anyhow::{Context, anyhow};
use zhuye_config::{
    HooksSection, ModelGroupSection, ModelSection, PromptGuardSection, ZhuyeConfig,
    default_config_path, load_default,
};

use super::login;

/// `zhuye config show` 默认隐藏凭据，`--reveal` 显示全文。
pub fn show(reveal: bool) -> anyhow::Result<()> {
    let cfg = load_default();
    let path = default_config_path();

    println!(
        "# ZhuyeConfig @ {}",
        path.as_ref()
            .map_or_else(|| "<no HOME>".into(), |p| p.display().to_string())
    );
    println!();

    let toml_str = toml::to_string_pretty(&cfg).context("serialize ZhuyeConfig")?;
    let rendered = if reveal {
        toml_str
    } else {
        redact_toml(&toml_str)
    };
    print!("{rendered}");
    Ok(())
}

/// v0.4: `zhuye config set <key> <value>` —— 改单个 key,然后整段写回。
/// `key` 形如 `"anthropic.model"` / `"compact.trigger_tokens"` / `"active.provider"`。
pub fn set(key: &str, value: &str) -> anyhow::Result<()> {
    let mut cfg = login::load_for_update()?;
    apply_set(&mut cfg, key, value)
        .map_err(|e| anyhow!("{e}; allowed keys: {}", allowed_keys_hint()))?;
    login::write_config_to(
        &cfg,
        &default_config_path().ok_or_else(|| anyhow!("HOME unset"))?,
    )
    .context("write config")?;
    let displayed = if key.ends_with(".api_key") {
        "[redacted]"
    } else {
        value
    };
    println!("set {key} = {displayed}");
    Ok(())
}

/// v0.4: `zhuye config unset <key>` —— 把 `Option<>` 字段置 None / `String` 字段置空。
pub fn unset(key: &str) -> anyhow::Result<()> {
    let mut cfg = login::load_for_update()?;
    apply_unset(&mut cfg, key)
        .map_err(|e| anyhow!("{e}; allowed keys: {}", allowed_keys_hint()))?;
    login::write_config_to(
        &cfg,
        &default_config_path().ok_or_else(|| anyhow!("HOME unset"))?,
    )
    .context("write config")?;
    println!("unset {key}");
    Ok(())
}

/// v0.4: `zhuye config edit` —— 用 `$EDITOR` 打开 config.toml。
pub fn edit() -> anyhow::Result<()> {
    let path = default_config_path().ok_or_else(|| anyhow!("HOME unset"))?;
    if !path.exists() {
        // 若文件不存在,先用 default 序列化创建一份,避免空编辑。
        let cfg = ZhuyeConfig::default();
        login::write_config_to(&cfg, &path)?;
    }
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
    let status = std::process::Command::new(&editor)
        .arg(&path)
        .status()
        .with_context(|| format!("failed to launch editor '{editor}'"))?;
    if !status.success() {
        return Err(anyhow!("editor exited with non-zero status"));
    }
    Ok(())
}

/// v0.4: `zhuye config ls` —— 列出已知 key + 当前值,便于脚本扫。
pub fn ls() -> anyhow::Result<()> {
    let cfg = load_default();
    for key in allowed_keys() {
        let value = current_value_of(&cfg, key);
        println!("{:<32} = {}", key, value);
    }
    Ok(())
}

// ── key 白名单 ──────────────────────────────────────────────────────────

fn allowed_keys() -> Vec<&'static str> {
    let mut keys = vec![
        "active.group",
        "anthropic.api_key",
        "anthropic.base_url",
        "anthropic.model",
        "anthropic.timeout_secs",
        "openai.api_key",
        "openai.base_url",
        "openai.model",
        "openai.timeout_secs",
        "ollama.base_url",
        "ollama.api_key",
        "ollama.model",
        "ollama.keep_alive_secs",
        "ollama.num_ctx",
        "ollama.num_gpu",
        "ollama.timeout_secs",
        // Google AI(Gemini)组的配置键(组 id = google,endpoint = google)。
        "google.api_key",
        "google.base_url",
        "google.model",
        "google.timeout_secs",
        "compact.trigger_tokens",
        "compact.trigger_ratio",
        "hooks.enabled",
        // F01:prompt_guard 开关(默认开启;false 显式关闭)。
        "prompt_guard.enabled",
        // v1.10 功能3/功能4:模型级上下文窗口 + 思考强度默认档。
        "model.context_window",
        "model.reasoning_effort",
    ];
    keys.sort();
    keys
}

fn allowed_keys_hint() -> String {
    allowed_keys().join(", ")
}

/// `apply_set` 把 `key = value` 写入 `cfg`,返回 Err 表示未知 key。
fn apply_set(cfg: &mut ZhuyeConfig, key: &str, value: &str) -> Result<(), String> {
    match key {
        "active.group" => cfg.active.group = Some(value.to_string()),
        "anthropic.api_key" => group_mut(cfg, "anthropic").api_key = Some(value.to_string()),
        "anthropic.base_url" => group_mut(cfg, "anthropic").base_url = Some(value.to_string()),
        "anthropic.model" => group_mut(cfg, "anthropic").model = Some(value.to_string()),
        "anthropic.timeout_secs" => {
            group_mut(cfg, "anthropic").timeout_secs = Some(parse_u64(value, key)?)
        }
        "openai.api_key" => group_mut(cfg, "openai").api_key = Some(value.to_string()),
        "openai.base_url" => group_mut(cfg, "openai").base_url = Some(value.to_string()),
        "openai.model" => group_mut(cfg, "openai").model = Some(value.to_string()),
        "openai.timeout_secs" => {
            group_mut(cfg, "openai").timeout_secs = Some(parse_u64(value, key)?)
        }
        "ollama.base_url" => group_mut(cfg, "ollama").base_url = Some(value.to_string()),
        "ollama.api_key" => group_mut(cfg, "ollama").api_key = Some(value.to_string()),
        "ollama.model" => group_mut(cfg, "ollama").model = Some(value.to_string()),
        "ollama.keep_alive_secs" => {
            group_mut(cfg, "ollama").keep_alive_secs = Some(parse_i64(value, key)?)
        }
        "ollama.num_ctx" => group_mut(cfg, "ollama").num_ctx = Some(parse_u32(value, key)?),
        "ollama.num_gpu" => group_mut(cfg, "ollama").num_gpu = Some(parse_u32(value, key)?),
        "ollama.timeout_secs" => {
            group_mut(cfg, "ollama").timeout_secs = Some(parse_u64(value, key)?)
        }
        // group_mut 缺组时按 id 建组,endpoint = "google" 正好落对线格式。
        "google.api_key" => group_mut(cfg, "google").api_key = Some(value.to_string()),
        "google.base_url" => group_mut(cfg, "google").base_url = Some(value.to_string()),
        "google.model" => group_mut(cfg, "google").model = Some(value.to_string()),
        "google.timeout_secs" => {
            group_mut(cfg, "google").timeout_secs = Some(parse_u64(value, key)?)
        }
        "compact.trigger_tokens" => {
            cfg.compact.trigger_tokens = Some(parse_u32(value, key)?);
        }
        // v1.x:压缩触发比例(阈值 = 模型窗口 × 比例,默认 0.85)。
        "compact.trigger_ratio" => {
            let ratio = value
                .trim()
                .parse::<f32>()
                .map_err(|_| format!("invalid value '{value}' for {key} (expected f32)"))?;
            cfg.compact.trigger_ratio = Some(ratio);
        }
        // v1.10 功能3:活跃模型上下文窗口(token)。写入 `[model]` 段,
        // bootstrap 时合并进引擎覆盖表(等价于 `[context_windows]` 里
        // 给当前模型写一行)。
        "model.context_window" => {
            model_mut(cfg).context_window = Some(parse_u32(value, key)?);
        }
        // v1.10 功能4:思考强度默认档。写前先校验(大小写不敏感的
        // low/medium/high/xhigh/max/ultra),坏值直接报错 —— config set 是
        // 交互命令,即时反馈比落盘后再被静默忽略好。
        "model.reasoning_effort" => {
            let lowered = value.trim().to_ascii_lowercase();
            if !matches!(
                lowered.as_str(),
                "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
            ) {
                return Err(format!(
                    "invalid value '{value}' for {key} (expected low|medium|high|xhigh|max|ultra)"
                ));
            }
            model_mut(cfg).reasoning_effort = Some(lowered);
        }
        "hooks.enabled" => {
            let list: Vec<String> = value
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            cfg.hooks = HooksSection {
                enabled: if list.is_empty() { None } else { Some(list) },
                ..cfg.hooks.clone()
            };
        }
        // F01:prompt_guard 开关。布尔值宽松解析(true/false/1/0),
        // 坏值即时报错(与 reasoning_effort 同款交互反馈原则)。
        "prompt_guard.enabled" => {
            let enabled = parse_bool(value, key)?;
            cfg.prompt_guard = Some(PromptGuardSection {
                enabled: Some(enabled),
            });
        }
        _ => return Err(format!("unknown key '{key}'")),
    }
    Ok(())
}

/// `apply_unset` 把 key 对应字段重置回 None / ""(区分 Option vs String)。
fn apply_unset(cfg: &mut ZhuyeConfig, key: &str) -> Result<(), String> {
    match key {
        "active.group" => cfg.active.group = None,
        "anthropic.api_key" => group_mut(cfg, "anthropic").api_key = None,
        "anthropic.base_url" => group_mut(cfg, "anthropic").base_url = None,
        "anthropic.model" => group_mut(cfg, "anthropic").model = None,
        "anthropic.timeout_secs" => group_mut(cfg, "anthropic").timeout_secs = None,
        "openai.api_key" => group_mut(cfg, "openai").api_key = None,
        "openai.base_url" => group_mut(cfg, "openai").base_url = None,
        "openai.model" => group_mut(cfg, "openai").model = None,
        "openai.timeout_secs" => group_mut(cfg, "openai").timeout_secs = None,
        "google.api_key" => group_mut(cfg, "google").api_key = None,
        "google.base_url" => group_mut(cfg, "google").base_url = None,
        "google.model" => group_mut(cfg, "google").model = None,
        "google.timeout_secs" => group_mut(cfg, "google").timeout_secs = None,
        "ollama.base_url" => group_mut(cfg, "ollama").base_url = None,
        "ollama.api_key" => group_mut(cfg, "ollama").api_key = None,
        "ollama.model" => group_mut(cfg, "ollama").model = None,
        "ollama.keep_alive_secs" => group_mut(cfg, "ollama").keep_alive_secs = None,
        "ollama.num_ctx" => group_mut(cfg, "ollama").num_ctx = None,
        "ollama.num_gpu" => group_mut(cfg, "ollama").num_gpu = None,
        "ollama.timeout_secs" => group_mut(cfg, "ollama").timeout_secs = None,
        "compact.trigger_tokens" => cfg.compact.trigger_tokens = None,
        "compact.trigger_ratio" => cfg.compact.trigger_ratio = None,
        "hooks.enabled" => cfg.hooks.enabled = None,
        // F01:回退到「配置未表态」= 默认开启(区别于显式 false)。
        "prompt_guard.enabled" => cfg.prompt_guard = None,
        "model.context_window" => {
            if let Some(m) = cfg.model.as_mut() {
                m.context_window = None;
            }
        }
        "model.reasoning_effort" => {
            if let Some(m) = cfg.model.as_mut() {
                m.reasoning_effort = None;
            }
        }
        _ => return Err(format!("unknown key '{key}'")),
    }
    Ok(())
}

/// 返回同名 id 的模型组的 mutable 引用,缺失则新建一个(endpoint 与 id
/// 同名)后再返回。
fn group_mut<'a>(cfg: &'a mut ZhuyeConfig, id: &str) -> &'a mut ModelGroupSection {
    if let Some(pos) = cfg.model_group.iter().position(|g| g.id.trim() == id) {
        return &mut cfg.model_group[pos];
    }
    cfg.model_group.push(ModelGroupSection {
        id: id.to_string(),
        endpoint: id.to_string(),
        ..Default::default()
    });
    cfg.model_group.last_mut().expect("刚 push 的组")
}

/// 读同名 id 的模型组(不存在 → 全空默认值)。
fn group(cfg: &ZhuyeConfig, id: &str) -> ModelGroupSection {
    cfg.model_group
        .iter()
        .find(|g| g.id.trim() == id)
        .cloned()
        .unwrap_or_default()
}
fn model_mut(cfg: &mut ZhuyeConfig) -> &mut ModelSection {
    cfg.model.get_or_insert_with(ModelSection::default)
}

/// `current_value_of` 返回该 key 当前值(redact api_key)。
fn current_value_of(cfg: &ZhuyeConfig, key: &str) -> String {
    let v = match key {
        "active.group" => cfg.active.group.clone().unwrap_or_default(),
        "anthropic.api_key" => group(cfg, "anthropic")
            .api_key
            .as_deref()
            .map_or_else(|| Default::default(), redact_key),
        "anthropic.base_url" => group(cfg, "anthropic").base_url.unwrap_or_default(),
        "anthropic.model" => group(cfg, "anthropic").model.unwrap_or_default(),
        "anthropic.timeout_secs" => group(cfg, "anthropic")
            .timeout_secs
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "openai.api_key" => group(cfg, "openai")
            .api_key
            .as_deref()
            .map_or_else(|| Default::default(), redact_key),
        "openai.base_url" => group(cfg, "openai").base_url.unwrap_or_default(),
        "openai.model" => group(cfg, "openai").model.unwrap_or_default(),
        "openai.timeout_secs" => group(cfg, "openai")
            .timeout_secs
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "google.api_key" => group(cfg, "google")
            .api_key
            .as_deref()
            .map_or_else(|| Default::default(), redact_key),
        "google.base_url" => group(cfg, "google").base_url.unwrap_or_default(),
        "google.model" => group(cfg, "google").model.unwrap_or_default(),
        "google.timeout_secs" => group(cfg, "google")
            .timeout_secs
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "ollama.base_url" => group(cfg, "ollama").base_url.unwrap_or_default(),
        "ollama.api_key" => group(cfg, "ollama")
            .api_key
            .map_or_else(|| Default::default(), |k| redact_key(&k)),
        "ollama.model" => group(cfg, "ollama").model.unwrap_or_default(),
        "ollama.keep_alive_secs" => group(cfg, "ollama")
            .keep_alive_secs
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "ollama.num_ctx" => group(cfg, "ollama")
            .num_ctx
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "ollama.num_gpu" => group(cfg, "ollama")
            .num_gpu
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "ollama.timeout_secs" => group(cfg, "ollama")
            .timeout_secs
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "compact.trigger_tokens" => cfg
            .compact
            .trigger_tokens
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "compact.trigger_ratio" => cfg
            .compact
            .trigger_ratio
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "model.context_window" => cfg
            .model
            .as_ref()
            .and_then(|m| m.context_window)
            .map_or_else(|| Default::default(), |v| v.to_string()),
        "model.reasoning_effort" => cfg
            .model
            .as_ref()
            .and_then(|m| m.reasoning_effort.clone())
            .unwrap_or_default(),
        "hooks.enabled" => cfg
            .hooks
            .enabled
            .clone()
            .map_or_else(|| Default::default(), |v| v.join(",")),
        // F01:未配置显示默认开启语义。
        "prompt_guard.enabled" => cfg
            .prompt_guard
            .as_ref()
            .and_then(|s| s.enabled)
            .map_or_else(|| "true".into(), |v| v.to_string()),
        _ => return "(unknown)".into(),
    };
    if v.is_empty() { "<unset>".into() } else { v }
}

// ── redact 工具 ────────────────────────────────────────────────────────────

/// 按配置键和嵌套结构隐藏凭据；解析失败时不回显原文。
pub fn redact_toml(s: &str) -> String {
    let Ok(mut value) = s.parse::<toml::Value>() else {
        return "# unable to render redacted configuration\n".into();
    };
    redact_toml_value(&mut value, false);
    toml::to_string_pretty(&value)
        .unwrap_or_else(|_| "# unable to render redacted configuration\n".into())
}

fn redact_toml_value(value: &mut toml::Value, hide_all: bool) {
    match value {
        toml::Value::String(s) if hide_all => *s = "[redacted]".into(),
        toml::Value::Array(items) => {
            for item in items {
                redact_toml_value(item, hide_all);
            }
        }
        toml::Value::Table(table) => {
            for (key, value) in table {
                let normalized = key.to_ascii_lowercase().replace('-', "_");
                // 修复原因：配置中还包含 OAuth、遥测密钥及任意请求头和环境变量，
                // 逐行识别 api_key 会把这些凭据原样打印到终端。
                let sensitive = matches!(
                    normalized.as_str(),
                    "token" | "password" | "authorization" | "secret"
                ) || normalized.ends_with("_token")
                    || normalized.ends_with("_secret")
                    || normalized.ends_with("_password")
                    || normalized.ends_with("_key");
                if !hide_all && normalized == "api_key" {
                    if let toml::Value::String(s) = value {
                        *s = redact_key(s);
                    }
                } else {
                    redact_toml_value(
                        value,
                        hide_all || sensitive || normalized == "headers" || normalized == "env",
                    );
                }
            }
        }
        _ => {}
    }
}

/// `sk-abcdefghijk` → `sk-…ijk`(保留前 3 + 后 3 字符);短于 8 的 key 直接 `*`。
pub fn redact_key(k: &str) -> String {
    let n = k.chars().count();
    if n <= 7 {
        return "*".repeat(n.max(1));
    }
    let prefix: String = k.chars().take(3).collect();
    let suffix: String = k
        .chars()
        .rev()
        .take(3)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

// ── 解析辅助函数 ──────────────────────────────────────────────────────────

fn parse_u64(s: &str, key: &str) -> Result<u64, String> {
    s.parse().map_err(|e| format!("invalid u64 for {key}: {e}"))
}
fn parse_u32(s: &str, key: &str) -> Result<u32, String> {
    s.parse().map_err(|e| format!("invalid u32 for {key}: {e}"))
}
fn parse_i64(s: &str, key: &str) -> Result<i64, String> {
    s.parse().map_err(|e| format!("invalid i64 for {key}: {e}"))
}

/// F01:`prompt_guard.enabled` 的宽松布尔解析(true/false/1/0/yes/no)。
fn parse_bool(s: &str, key: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "invalid bool '{s}' for {key} (expected true|false|1|0|yes|no)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// redact_key 基本格式。
    #[test]
    fn redact_key_preserves_prefix_suffix() {
        assert_eq!(redact_key("sk-abcdefghij"), "sk-…hij");
        assert_eq!(redact_key("short"), "*****");
    }

    /// redact_toml 改写 `api_key = "..."`,不动其它字段。
    #[test]
    fn redact_toml_only_touches_api_key() {
        let input = r#"[anthropic]
api_key = "sk-secret-1234567890"
model = "claude-3-5-sonnet-latest"
"#;
        let out = redact_toml(input);
        assert!(out.contains("api_key = \"sk-…890\""), "got: {out}");
        assert!(out.contains("model = \"claude-3-5-sonnet-latest\""));
        assert!(!out.contains("sk-secret-1234567890"));
    }

    #[test]
    fn redact_toml_hides_oauth_secrets_headers_and_environment() {
        let input = r#"
[langfuse]
secret_key = "private-telemetry-value"
[mcp_servers.demo]
type = "http"
url = "https://example.invalid"
[mcp_servers.demo.oauth]
token = "private-oauth-value"
client_secret = "private-client-value"
token_env = "TOKEN_VARIABLE"
[mcp_servers.demo.headers]
Authorization = "private-header-value"
[mcp_servers.demo.env]
CUSTOM = "private-env-value"
"#;
        let out = redact_toml(input);
        for secret in [
            "private-telemetry-value",
            "private-oauth-value",
            "private-client-value",
            "private-header-value",
            "private-env-value",
        ] {
            assert!(!out.contains(secret), "配置展示泄露凭据：{out}");
        }
        assert!(out.contains("TOKEN_VARIABLE"));
        assert!(out.parse::<toml::Value>().is_ok());
    }

    /// `zhuye config set google.*` 自动建组:group_mut 缺组时按 id 建组,
    /// `endpoint = id` 正好落成 `endpoint = "google"` 的合法线格式组。
    #[test]
    fn set_google_key_creates_google_group_with_matching_endpoint() {
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "google.api_key", "AIza-test-1234").unwrap();
        apply_set(&mut cfg, "google.model", "gemini-2.5-flash").unwrap();
        let g = cfg
            .model_group
            .iter()
            .find(|g| g.id == "google")
            .expect("google 组应被自动创建");
        assert_eq!(g.endpoint, "google", "新组 endpoint 应与 id 同名");
        assert_eq!(g.api_key.as_deref(), Some("AIza-test-1234"));
        assert_eq!(g.model.as_deref(), Some("gemini-2.5-flash"));
        // 白名单 / 读取分支同样认这批键。
        assert!(allowed_keys().contains(&"google.api_key"));
        assert_eq!(current_value_of(&cfg, "google.model"), "gemini-2.5-flash");
        assert_eq!(current_value_of(&cfg, "google.api_key"), "AIz…234");
    }

    /// set 写入并能 read 回(落到同名 id 的模型组)。
    #[test]
    fn set_anthropic_model_updates_field() {
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "anthropic.model", "claude-3-haiku-20240307").unwrap();
        assert_eq!(cfg.model_group.len(), 1);
        assert_eq!(cfg.model_group[0].id, "anthropic");
        assert_eq!(cfg.model_group[0].endpoint, "anthropic");
        assert_eq!(
            cfg.model_group[0].model.as_deref(),
            Some("claude-3-haiku-20240307")
        );
    }

    /// `active.group` 写活跃模型组 id。
    #[test]
    fn set_active_group_updates_field() {
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "active.group", "my-glm").unwrap();
        assert_eq!(cfg.active.group.as_deref(), Some("my-glm"));
    }

    /// 未知 key 拒绝。
    #[test]
    fn set_unknown_key_rejected() {
        let mut cfg = ZhuyeConfig::default();
        let r = apply_set(&mut cfg, "totally.unknown.key", "x");
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("unknown key"));
    }

    /// unset 重置 Option 字段为 None。
    #[test]
    fn unset_ollama_model_resets_to_none() {
        let mut cfg = ZhuyeConfig {
            model_group: vec![zhuye_config::ModelGroupSection {
                id: "ollama".into(),
                endpoint: "ollama".into(),
                model: Some("llama3.2".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_unset(&mut cfg, "ollama.model").unwrap();
        assert!(cfg.model_group[0].model.is_none());
    }

    /// `compact.trigger_tokens` 与 `hooks.enabled` 也能 set / unset。
    #[test]
    fn set_compact_and_hooks() {
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "compact.trigger_tokens", "12345").unwrap();
        assert_eq!(cfg.compact.trigger_tokens, Some(12_345));
        apply_set(&mut cfg, "hooks.enabled", "search_budget, verification").unwrap();
        assert_eq!(
            cfg.hooks.enabled,
            Some(vec!["search_budget".into(), "verification".into()])
        );
        apply_unset(&mut cfg, "hooks.enabled").unwrap();
        assert!(cfg.hooks.enabled.is_none());
    }

    /// F01:`prompt_guard.enabled` set(宽松布尔)/ unset(回未表态)/
    /// 坏值拒绝 / current_value_of 未配置显示默认 true。
    #[test]
    fn set_prompt_guard_enabled_roundtrip() {
        let mut cfg = ZhuyeConfig::default();
        assert_eq!(current_value_of(&cfg, "prompt_guard.enabled"), "true");
        apply_set(&mut cfg, "prompt_guard.enabled", "false").unwrap();
        assert_eq!(
            cfg.prompt_guard.as_ref().and_then(|s| s.enabled),
            Some(false)
        );
        apply_set(&mut cfg, "prompt_guard.enabled", "1").unwrap();
        assert_eq!(
            cfg.prompt_guard.as_ref().and_then(|s| s.enabled),
            Some(true)
        );
        assert!(apply_set(&mut cfg, "prompt_guard.enabled", "maybe").is_err());
        apply_unset(&mut cfg, "prompt_guard.enabled").unwrap();
        assert!(cfg.prompt_guard.is_none());
        assert_eq!(current_value_of(&cfg, "prompt_guard.enabled"), "true");
    }

    /// current_value_of 对未配置项返回 `<unset>`。
    #[test]
    fn current_value_of_handles_unset() {
        let cfg = ZhuyeConfig::default();
        assert_eq!(current_value_of(&cfg, "anthropic.model"), "<unset>");
        assert_eq!(current_value_of(&cfg, "unknown"), "(unknown)");
    }

    /// `set` 真的写盘(用 tmpdir + 临时 HOME 验证)。
    #[test]
    fn set_writes_to_disk() {
        let dir = tmpdir();
        // 把 HOME 临时改成 tmpdir;但 env 修改全局状态,可能影响并行测试 → 跳过这个 case,
        // 改测 write_config_to 直写路径。
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "anthropic.model", "gpt-4o-mini").unwrap();
        let path = dir.path().join(".zhuye").join("config.toml");
        login::write_config_to(&cfg, &path).unwrap();
        let back = zhuye_config::load_from_file(&path).unwrap();
        assert_eq!(back.model_group[0].model.as_deref(), Some("gpt-4o-mini"));
    }

    #[test]
    fn compact_trigger_ratio_roundtrip_preserves_trigger_tokens() {
        let mut cfg = ZhuyeConfig::default();
        apply_set(&mut cfg, "compact.trigger_ratio", "0.75").unwrap();
        assert_eq!(current_value_of(&cfg, "compact.trigger_ratio"), "0.75");
        apply_set(&mut cfg, "compact.trigger_tokens", "32000").unwrap();
        assert_eq!(cfg.compact.trigger_tokens, Some(32_000));
        assert_eq!(
            cfg.compact.trigger_ratio,
            Some(0.75),
            "设置 trigger_tokens 时不得覆盖清空 trigger_ratio"
        );
        apply_unset(&mut cfg, "compact.trigger_ratio").unwrap();
        assert_eq!(cfg.compact.trigger_ratio, None);
        assert_eq!(current_value_of(&cfg, "compact.trigger_ratio"), "<unset>");
    }
}
