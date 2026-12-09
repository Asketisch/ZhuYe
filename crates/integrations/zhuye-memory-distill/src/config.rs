//! 插件运行时配置解析与安全校验。
//!
//! 配置优先级（高 → 低）：
//! 1. 显式环境变量 `ZHUYE_MEMORY_LOCAL_*` / `ZHUYE_MEMORY_DISTILL_*`（兼容调试覆盖）；
//! 2. 宿主经 `[plugins.config.memory-distill]` 注入的 `ZHUYE_PLUGIN_CONFIG_JSON`；
//! 3. 与 `plugins/memory-distill/plugin.toml` 完全对齐的默认值。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 默认最大上下文长度上限（LFM2.5 训练窗口 32K）。
pub const MAX_CTX_SIZE: u32 = 32_768;
/// 默认推理上下文长度（4K 兼顾内存占用于记忆沉淀单次任务足够）。
pub const DEFAULT_CTX_SIZE: u32 = 4_096;
/// 默认空闲卸载模型等待秒数（10 分钟）。
pub const DEFAULT_IDLE_UNLOAD_SECS: u64 = 600;
/// 跳过过短寒暄回合的最小字符门槛。
pub const DEFAULT_MIN_TURN_CHARS: usize = 120;
/// 默认每累积 N 条新沉淀触发一次后台语义整理建议。
pub const DEFAULT_AUTO_CONSOLIDATE_EVERY: usize = 10;

/// 沉淀结果落库策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// 先写入待审候选箱，待用户通过 `/memory-review` 或工具批准后再写入权威记忆库（默认）。
    #[default]
    Staging,
    /// 达到 `min_confidence` 的高置信事实自动写入权威记忆库（仍遵守墓碑不复活原则）。
    Auto,
}

impl WriteMode {
    /// 从字符串解析写入模式（大小写不敏感；未知值回落 `Staging`）。
    pub fn parse_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => WriteMode::Auto,
            _ => WriteMode::Staging,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WriteMode::Staging => "staging",
            WriteMode::Auto => "auto",
        }
    }
}

/// 记忆沉淀插件运行时完整配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryDistillConfig {
    /// 本地 GGUF 模型文件路径（支持 `~` 与 `$HOME` 展开；空表示未配置）。
    pub model_path: Option<PathBuf>,
    /// 推理上下文窗口（钳制到 `[512, 32768]`）。
    pub ctx_size: u32,
    /// GPU 卸载层数（macOS 默认 99 启用 Metal；其他平台默认 0）。
    pub n_gpu_layers: u32,
    /// CPU 推理线程数（`None` 时按核数自动估算为 `min(cores / 2, 4)`）。
    pub n_threads: Option<i32>,
    /// 采样温度（LFM2.5 官方推荐 0.1）。
    pub temperature: f32,
    /// Top-K 采样窗口（LFM2.5 官方推荐 50）。
    pub top_k: i32,
    /// 重复惩罚（LFM2.5 官方推荐 1.05）。
    pub repeat_penalty: f32,
    /// 空闲多久自动卸载模型权重以释放内存（0 = 常驻不卸载）。
    pub idle_unload_secs: u64,
    /// 是否在回合收敛（`TurnSettled`）后自动入队后台沉淀。
    pub auto_distill_on_turn: bool,
    /// 触发后台自动沉淀的最小回合内容字符数。
    pub min_turn_chars: usize,
    /// 写入策略：`staging`（待审候选箱）或 `auto`（高置信直接写库）。
    pub write_mode: WriteMode,
    /// 事实保留与自动写库的最小置信度阈值（`[0.0, 1.0]`）。
    pub min_confidence: f32,
    /// 每新增 N 条沉淀自动生成一轮语义整理建议（0 = 关闭）。
    pub auto_consolidate_every: usize,
    /// 是否在写入时附加中英文检索关键词锚点，反哺既有 BM25/FTS5。
    pub enrich_keywords: bool,
    /// 归属 agent 类型名（与 `zhuye-memory` 路径口径对齐，默认 `"default"`）。
    pub agent_type: String,
    /// 是否允许 `auto` 模式下直接应用整理结果（默认 `false`：整理建议先进待审箱）。
    pub auto_apply_consolidate: bool,
}

impl Default for MemoryDistillConfig {
    fn default() -> Self {
        Self {
            model_path: None,
            ctx_size: DEFAULT_CTX_SIZE,
            n_gpu_layers: default_gpu_layers(),
            n_threads: None,
            temperature: 0.1,
            top_k: 50,
            repeat_penalty: 1.05,
            idle_unload_secs: DEFAULT_IDLE_UNLOAD_SECS,
            auto_distill_on_turn: true,
            min_turn_chars: DEFAULT_MIN_TURN_CHARS,
            write_mode: WriteMode::Staging,
            min_confidence: 0.75,
            auto_consolidate_every: DEFAULT_AUTO_CONSOLIDATE_EVERY,
            enrich_keywords: true,
            agent_type: "default".to_string(),
            auto_apply_consolidate: false,
        }
    }
}

fn default_gpu_layers() -> u32 {
    // 仅在统一内存架构 Apple Silicon macOS 默认全量卸载到 Metal，Intel Mac / Linux / Windows 默认纯 CPU，
    // 避免老旧核显或驱动受限机器首启失败；需要时可在配置显式设为 99。
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        99
    } else {
        0
    }
}

impl MemoryDistillConfig {
    /// 从当前进程环境变量加载配置（含 `ZHUYE_PLUGIN_CONFIG_JSON` 与 `ZHUYE_MEMORY_DISTILL_*`）。
    pub fn from_env() -> Self {
        let plugin_json = std::env::var("ZHUYE_PLUGIN_CONFIG_JSON").ok();
        let model_override = env_nonempty("ZHUYE_MEMORY_DISTILL_MODEL_PATH")
            .or_else(|| env_nonempty("ZHUYE_MEMORY_LOCAL_MODEL_PATH"));
        let write_mode_override = env_nonempty("ZHUYE_MEMORY_DISTILL_WRITE_MODE");
        let auto_distill_override = env_nonempty("ZHUYE_MEMORY_DISTILL_AUTO_ON_TURN");
        let agent_override = env_nonempty("ZHUYE_MEMORY_DISTILL_AGENT_TYPE");
        Self::from_sources(
            plugin_json.as_deref(),
            model_override.as_deref(),
            write_mode_override.as_deref(),
            auto_distill_override.as_deref(),
            agent_override.as_deref(),
        )
    }

    /// 纯函数配置解析入口（便于确定性单测，不直接污染进程 env）。
    pub fn from_sources(
        plugin_config_json: Option<&str>,
        model_override: Option<&str>,
        write_mode_override: Option<&str>,
        auto_distill_override: Option<&str>,
        agent_override: Option<&str>,
    ) -> Self {
        let mut cfg = Self::default();
        if let Some(raw) = plugin_config_json
            && !raw.trim().is_empty()
            && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
        {
            apply_json_map(&mut cfg, &map);
        }
        if let Some(p) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.model_path = Some(expand_home_path(p));
        }
        if let Some(m) = write_mode_override {
            cfg.write_mode = WriteMode::parse_lossy(m);
        }
        if let Some(b) = auto_distill_override.and_then(parse_bool_str) {
            cfg.auto_distill_on_turn = b;
        }
        if let Some(a) = agent_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.agent_type = a.to_string();
        }
        cfg.normalize();
        cfg
    }

    /// 归一化与边界钳制，保证后续推理和调度参数永远落在安全范围内。
    pub fn normalize(&mut self) {
        self.ctx_size = self.ctx_size.clamp(512, MAX_CTX_SIZE);
        self.temperature = self.temperature.clamp(0.0, 2.0);
        self.top_k = self.top_k.clamp(1, 200);
        self.repeat_penalty = self.repeat_penalty.clamp(0.8, 2.0);
        self.min_confidence = self.min_confidence.clamp(0.0, 1.0);
        self.min_turn_chars = self.min_turn_chars.clamp(16, 4096);
        if self.agent_type.trim().is_empty() {
            self.agent_type = "default".to_string();
        }
        if let Some(p) = &self.model_path {
            let s = p.to_string_lossy();
            if s.trim().is_empty() {
                self.model_path = None;
            } else {
                self.model_path = Some(expand_home_path(&s));
            }
        }
    }

    /// 计算默认 CPU 推理线程数（保守取物理并行度一半且不超过 4，避免抢占宿主开发工具链）。
    pub fn effective_threads(&self) -> i32 {
        if let Some(t) = self.n_threads {
            return t.clamp(1, 32);
        }
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        (cores / 2).clamp(1, 4) as i32
    }
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.round() as u64)
    })
}

fn json_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite())
            .map(|f| f.round() as i64)
    })
}

fn apply_json_map(cfg: &mut MemoryDistillConfig, map: &serde_json::Map<String, Value>) {
    if let Some(s) = map.get("model_path").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        cfg.model_path = Some(expand_home_path(s.trim()));
    }
    if let Some(n) = map.get("ctx_size").and_then(json_u64) {
        cfg.ctx_size = n.min(u64::from(u32::MAX)) as u32;
    }
    if let Some(n) = map.get("n_gpu_layers").and_then(json_u64) {
        cfg.n_gpu_layers = n.min(u64::from(u32::MAX)) as u32;
    }
    if let Some(n) = map.get("n_threads").and_then(json_i64)
        && n > 0
    {
        cfg.n_threads = Some(n.min(64) as i32);
    }
    if let Some(v) = map.get("temperature").and_then(Value::as_f64) {
        cfg.temperature = v as f32;
    }
    if let Some(v) = map.get("top_k").and_then(json_i64) {
        cfg.top_k = v as i32;
    }
    if let Some(v) = map.get("repeat_penalty").and_then(Value::as_f64) {
        cfg.repeat_penalty = v as f32;
    }
    if let Some(v) = map.get("idle_unload_secs").and_then(json_u64) {
        cfg.idle_unload_secs = v;
    }
    if let Some(v) = map.get("auto_distill_on_turn").and_then(Value::as_bool) {
        cfg.auto_distill_on_turn = v;
    }
    if let Some(v) = map.get("min_turn_chars").and_then(json_u64) {
        cfg.min_turn_chars = v as usize;
    }
    if let Some(s) = map.get("write_mode").and_then(Value::as_str) {
        cfg.write_mode = WriteMode::parse_lossy(s);
    }
    if let Some(v) = map.get("min_confidence").and_then(Value::as_f64) {
        cfg.min_confidence = v as f32;
    }
    if let Some(v) = map.get("auto_consolidate_every").and_then(json_u64) {
        cfg.auto_consolidate_every = v as usize;
    }
    if let Some(v) = map.get("enrich_keywords").and_then(Value::as_bool) {
        cfg.enrich_keywords = v;
    }
    if let Some(s) = map.get("agent_type").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        cfg.agent_type = s.trim().to_string();
    }
    if let Some(v) = map.get("auto_apply_consolidate").and_then(Value::as_bool) {
        cfg.auto_apply_consolidate = v;
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// 展开 `~/...` 与 `$HOME/...` / `$ZHUYE_HOME/...` 路径前缀，方便用户与桌面端配置共享。
pub fn expand_home_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = dirs_home()
    {
        return home.join(rest);
    }
    if let Some(rest) = trimmed.strip_prefix("$HOME/")
        && let Some(home) = dirs_home()
    {
        return home.join(rest);
    }
    if let Some(rest) = trimmed.strip_prefix("$ZHUYE_HOME/")
        && let Some(data) = zhuye_fs::data_dir()
    {
        return data.join(rest);
    }
    PathBuf::from(trimmed)
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

/// 解析宿主用户数据目录（与 `zhuye-config::data_path_or_relative` 同口径）。
pub fn resolve_user_data_dir() -> PathBuf {
    zhuye_config::data_path_or_relative(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plugin_config_json_and_env_overrides() {
        let json = r#"{
            "model_path": "/tmp/lfm2.5.gguf",
            "ctx_size": 999999,
            "write_mode": "auto",
            "min_confidence": 0.9,
            "auto_consolidate_every": 5,
            "enrich_keywords": false
        }"#;
        let cfg = MemoryDistillConfig::from_sources(
            Some(json),
            Some("/override/model.gguf"),
            Some("staging"),
            Some("false"),
            Some("coder"),
        );
        assert_eq!(cfg.model_path, Some(PathBuf::from("/override/model.gguf")));
        assert_eq!(cfg.ctx_size, MAX_CTX_SIZE, "超出上限应钳制到 32K");
        assert_eq!(cfg.write_mode, WriteMode::Staging, "显式覆盖应胜出");
        assert!(!cfg.auto_distill_on_turn);
        assert_eq!(cfg.agent_type, "coder");
        assert_eq!(cfg.auto_consolidate_every, 5);
        assert!(!cfg.enrich_keywords);
    }

    #[test]
    fn invalid_json_falls_back_to_defaults_safely() {
        let cfg = MemoryDistillConfig::from_sources(Some("{not json"), None, None, None, None);
        assert_eq!(cfg.ctx_size, DEFAULT_CTX_SIZE);
        assert_eq!(cfg.write_mode, WriteMode::Staging);
        assert!(cfg.auto_distill_on_turn);
        assert!(cfg.enrich_keywords);
        let expected_gpu = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            99
        } else {
            0
        };
        assert_eq!(cfg.n_gpu_layers, expected_gpu);
    }
}
