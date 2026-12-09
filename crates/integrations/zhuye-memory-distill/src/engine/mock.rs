//! 离线降级引擎与测试可控确定性桩引擎。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde_json::Value;

use crate::DistillError;
use crate::engine::{DistillEngine, EngineStatus};

/// 未启用 `local-llm` 或尚未配置本地 GGUF 路径时的降级引擎。
///
/// 在状态查询时明确报告不可用原因与修复指引；被调用推理时返回结构化 [`DistillError::ModelUnavailable`]，绝不 panic。
#[derive(Debug)]
pub struct UnconfiguredEngine {
    compiled_local_llm: bool,
    model_path: Option<PathBuf>,
    reason: String,
}

impl UnconfiguredEngine {
    pub fn with_reason(
        compiled_local_llm: bool,
        model_path: Option<PathBuf>,
        reason: String,
    ) -> Self {
        Self {
            compiled_local_llm,
            model_path,
            reason,
        }
    }
}

impl DistillEngine for UnconfiguredEngine {
    fn generate_json(
        &self,
        _system_prompt: &str,
        _user_prompt: &str,
        _json_schema: &str,
        _max_tokens: u32,
    ) -> Result<Value, DistillError> {
        Err(DistillError::ModelUnavailable(self.reason.clone()))
    }

    fn status(&self) -> EngineStatus {
        EngineStatus {
            compiled_local_llm: self.compiled_local_llm,
            ready: false,
            model_loaded: false,
            backend: if self.compiled_local_llm {
                "llama-cpp-2(unconfigured)".to_string()
            } else {
                "disabled(no-local-llm-feature)".to_string()
            },
            model_path: self.model_path.clone(),
            unavailable_reason: Some(self.reason.clone()),
            inference_count: 0,
            last_latency_ms: None,
            hybrid_arch: None,
        }
    }

    fn unload(&self) {}
}

/// 测试用确定性桩引擎：按 FIFO 队列弹出预设 JSON 响应，记录收到的每次提示词以供断言。
#[derive(Debug)]
pub struct StubEngine {
    responses: Mutex<VecDeque<Result<Value, DistillError>>>,
    calls: Mutex<Vec<(String, String)>>,
    count: AtomicU64,
}

impl StubEngine {
    /// 以预设 JSON 响应序列构造桩引擎。
    pub fn from_json_values(values: Vec<Value>) -> Self {
        Self {
            responses: Mutex::new(values.into_iter().map(Ok).collect()),
            calls: Mutex::new(Vec::new()),
            count: AtomicU64::new(0),
        }
    }

    /// 构造带错误注入能力的桩引擎。
    pub fn from_results(results: Vec<Result<Value, DistillError>>) -> Self {
        Self {
            responses: Mutex::new(results.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
            count: AtomicU64::new(0),
        }
    }

    /// 返回迄今为止记录的所有 `(system_prompt, user_prompt)` 调用。
    pub fn recorded_calls(&self) -> Vec<(String, String)> {
        self.calls.lock().clone()
    }
}

impl DistillEngine for StubEngine {
    fn generate_json(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        _json_schema: &str,
        _max_tokens: u32,
    ) -> Result<Value, DistillError> {
        self.calls
            .lock()
            .push((system_prompt.to_string(), user_prompt.to_string()));
        self.count.fetch_add(1, Ordering::Relaxed);
        self.responses
            .lock()
            .pop_front()
            .unwrap_or_else(|| Err(DistillError::Inference("StubEngine 响应队列已耗尽".into())))
    }

    fn status(&self) -> EngineStatus {
        EngineStatus {
            compiled_local_llm: false,
            ready: true,
            model_loaded: true,
            backend: "mock-stub".to_string(),
            model_path: None,
            unavailable_reason: None,
            inference_count: self.count.load(Ordering::Relaxed),
            last_latency_ms: Some(1),
            hybrid_arch: Some(true),
        }
    }

    fn unload(&self) {
        self.calls.lock().clear();
    }
}
