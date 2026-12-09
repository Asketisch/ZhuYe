//! `zhuye-memory-distill` —— 本地端侧 GGUF 小模型记忆沉淀与语义整理引擎。
//!
//! 职责划分：
//! - **写侧专注**：配合 `llama-cpp-2` + 本地 GGUF（推荐 `LFM2.5-350M-GGUF`）完成回合后事实提炼、
//!   写时关键词锚点富化、两阶段语义去重与冲突检测；
//! - **读侧零延迟**：不拦截 `UserPromptSubmit`，检索继续由宿主既有 `zhuye-bm25` / SQLite FTS5
//!   完成，直接受益于本引擎写时补充的中英文检索关键词。

use thiserror::Error;

pub mod config;
pub mod engine;
pub mod ipc;
pub mod mcp;
pub mod pipeline;
pub mod rollout_window;
pub mod staging;
pub mod store_bridge;

/// 本 crate 对外收敛的统一错误类型（不透传第三方 `llama-cpp-2` 内部错误类型）。
#[derive(Debug, Error)]
pub enum DistillError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("本地模型未就绪: {0}")]
    ModelUnavailable(String),
    #[error("端侧推理失败: {0}")]
    Inference(String),
    #[error("记忆存储操作失败: {0}")]
    Memory(String),
    #[error("待审候选箱操作失败: {0}")]
    Staging(String),
    #[error("IPC 通信失败: {0}")]
    Ipc(String),
}
