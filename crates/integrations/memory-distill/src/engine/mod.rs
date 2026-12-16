//! 本地小模型推理引擎抽象层。
//!
//! 将「结构化 JSON（GBNF 约束）推理」与具体后端解耦：
//! - 启用 `local-llm` feature 且配置有效 GGUF 路径时使用 `llama.rs`；
//! - 未编译 `local-llm`、未配置路径或单测离线场景使用 `mock.rs` 返回明确可操作的降级提示或确定性桩响应。

pub mod mock;

#[cfg(feature = "local-llm")]
pub mod llama;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::DistillError;
use crate::config::MemoryDistillConfig;

/// 推理引擎当前状态快照（供 `memory_distill_status` 与诊断输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    /// 编译期是否启用了 `local-llm`（`llama-cpp-2`）后端。
    pub compiled_local_llm: bool,
    /// 当前是否已成功加载并可直接执行推理。
    pub ready: bool,
    /// 模型权重当前是否驻留内存（懒加载模式下首次推理前或空闲卸载后为 `false`）。
    pub model_loaded: bool,
    /// 推理后端标识（例如 `"llama-cpp-2(metal)"` / `"llama-cpp-2(cpu)"` / `"unconfigured"` / `"mock-stub"`）。
    pub backend: String,
    /// 配置的 GGUF 模型路径（若存在）。
    pub model_path: Option<PathBuf>,
    /// 不可用时的可操作诊断原因；可用时为 `None`。
    pub unavailable_reason: Option<String>,
    /// 累计成功推理次数。
    pub inference_count: u64,
    /// 最近一次推理耗时（毫秒）。
    pub last_latency_ms: Option<u64>,
    /// 检测到模型是否为混合/递推架构（如 LFM2.5）。
    pub hybrid_arch: Option<bool>,
}

/// 端侧小模型结构化生成抽象。
pub trait DistillEngine: Send + Sync {
    /// 使用给定 JSON Schema 执行一次受约束结构化生成，返回校验后的合法 JSON。
    fn generate_json(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        json_schema: &str,
        max_tokens: u32,
    ) -> Result<Value, DistillError>;

    /// 返回当前引擎健康与加载状态快照。
    fn status(&self) -> EngineStatus;

    /// 主动释放常驻模型权重以回收内存（若当前已加载）。
    fn unload(&self);
}

/// 根据配置构建运行时推理引擎实例。
pub fn build_engine(cfg: &MemoryDistillConfig) -> Arc<dyn DistillEngine> {
    #[cfg(feature = "local-llm")]
    {
        match &cfg.model_path {
            Some(path) if path.is_file() => Arc::new(llama::LlamaDistillEngine::new(cfg.clone())),
            Some(path) => Arc::new(mock::UnconfiguredEngine::with_reason(
                true,
                Some(path.clone()),
                format!(
                    "配置的 GGUF 模型文件不存在: {}。请下载推荐模型（如 LFM2.5-350M-QAD-Q4_0.gguf）或修正 `[plugins.config.memory-distill].model_path`。",
                    path.display()
                ),
            )),
            None => Arc::new(mock::UnconfiguredEngine::with_reason(
                true,
                None,
                "尚未配置 `model_path`。请在 `~/.zhuye/config.toml` 的 `[plugins.config.memory-distill]` 中设置本地 GGUF 模型路径（推荐运行 `./scripts/models/download_lfm_model.sh` 获取 LFM2.5-350M-QAD-Q4_0.gguf）。".to_string(),
            )),
        }
    }
    #[cfg(not(feature = "local-llm"))]
    {
        let reason = match &cfg.model_path {
            Some(path) => format!(
                "当前二进制未启用 `local-llm` feature 编译（已配置模型 {}）。请运行 `./scripts/plugins/build_memory_distill_plugin.sh` 重新构建含 llama-cpp-2 后端的插件二进制。",
                path.display()
            ),
            None => "当前二进制未启用 `local-llm` feature 编译且未配置 `model_path`。请运行 `./scripts/plugins/build_memory_distill_plugin.sh` 构建插件并配置本地 GGUF 路径。".to_string(),
        };
        Arc::new(mock::UnconfiguredEngine::with_reason(
            false,
            cfg.model_path.clone(),
            reason,
        ))
    }
}
