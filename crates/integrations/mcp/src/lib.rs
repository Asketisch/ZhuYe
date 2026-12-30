//! `mcp` — MCP (Model Context Protocol) client integration (v0.3)。
//!
//! 每个 MCP server 暴露 N 个 tool,通过 `Tool` trait 包装后注册到
//! `ToolRegistry::Runtime`。LLM 层 (`llm`) 无需改动:OpenAI /
//! Anthropic 的 tool schema 转换直接吃 JSON Schema 2020-12,与 MCP
//! `inputSchema` 同型。
//!
//! ## 范围 (v0.3)
//!
//! - transport: stdio + streamable-http
//! - 原语: Tools
//! - 协议版本: `2025-06-18`
//!
//! ## 能力清单(v1.6 更正)
//!
//! - 已实现:Tools、Resources(`ListMcpResources` / `ReadMcpResource` /
//!   `resources/subscribe` / `resources/unsubscribe` /
//!   `notifications/resources/updated`)、Prompts(`ListMcpPrompts` / `GetMcpPrompt`)、
//!   Elicitation、Roots(`roots/list` + `roots/list_changed`)、Progress
//!   (`progressToken` + `notifications/progress` 转发)、StructuredContent + MCP Apps
//!   (`_meta.ui` / `ui://`)、受控 Sampling(`sampling/createMessage`, 默认 fail-closed
//!   禁用且仅在显式配置 `SamplingPolicy` 与审批门后声明能力并执行) 以及自暴露
//!   [`ZhuyeMcpServer`] (`zhuye mcp-serve`)。
//! - 客户端侧 OAuth(http 传输)已接线:静态 token / `token_env` /
//!   `client_credentials` / `refresh_token` / `authorization_code`(PKCE S256
//!   + `LoopbackAuthServer` 临时回环回调 + `secrets` 加密存储与刷新回写);
//!     token 端点缺省时按受保护资源元数据(RFC 9728)与授权服务器元数据(RFC 8414)
//!     发现。浏览器打开与系统弹窗由宿主发起。
//! - 未实现(留后续):宿主浏览器自动登录无头化（OAuth PKCE 浏览器弹窗交由宿主发起）。
//!
//! ## 关键约束
//!
//! - Tool 名强制 `mcp__<server>__<tool>` 前缀并规整为
//!   `^[A-Za-z0-9_-]{1,64}$`(见 `mcp_tool_full_name`),与 7 个 Zhuye
//!   内置 tool 不冲突,也满足严格校验工具名的 provider。
//! - 配置走 `[mcp_servers.<name>]` TOML 表风格(对齐 `.mcp.json`)。
//! - env 注入用 `env_clear()` 隔离,只传 `HOME`/`PATH` + 用户显式 env,
//!   避免泄漏 `OPENAI_API_KEY` 等密钥到 MCP 子进程。

#![allow(clippy::module_name_repetitions)] // 多个模块都暴露 *Config/*Error 等命名

pub mod catalog;
/// MCP 客户端侧（连接生命周期 / transport / tool 适配器）。
pub mod client;
pub mod config;
/// MCP 协议基础形状（内容块转换 / 协议版本）。
pub mod protocol;
/// MCP 协议完整性扩展（F29 OAuth / elicitation / sampling，F30 自暴露 server）。
pub mod protocol_ext;
/// 暴露为 agent 工具的 MCP 原语（prompts / resources）。
pub mod tools;

// 公开 API re-export
pub use catalog::registry::{McpRegistryEntry, curated_catalog, find_entry, install_hint};
pub use client::manager::{
    McpConnectionManager, McpLifecycleEvent, McpRuntimeSyncOptions, McpServerHandle,
    McpServerStatus, OnToolsSyncedCallback, list_plugin_servers, scoped_plugin_name,
};
pub use client::tool::{
    MAX_MCP_TOOL_NAME_LEN, McpToolAdapter, McpToolDescriptor, mcp_server_key, mcp_tool_full_name,
    mcp_tool_prefix, sanitize_tool_segment,
};
pub use config::{McpOAuthConfig, McpServerConfig, McpTransport};
pub use protocol::content::convert_mcp_content;
pub use protocol::version::PROTOCOL_VERSION;
pub use protocol_ext::oauth::{
    LoopbackAuthServer, OAuthConfig, OAuthEndpoints, OAuthMetadata, OAuthStage, OAuthToken,
    PkceAuthFlowRequest, PkceChallenge, TokenGrant, build_pkce_authorization_url,
    delete_oauth_token, discover_authorization_server, discover_protected_resource,
    exchange_pkce_code_and_store, generate_pkce_challenge, load_oauth_token, oauth_secret_key,
    register_dynamic_client, resolve_token_with_secrets, run_pkce_auth_flow, save_oauth_token,
};
pub use protocol_ext::sampling::{
    DEFAULT_SAMPLING_MAX_TOKENS_CAP, DenyAllSamplingApprover, McpAppMeta, McpRoot,
    SamplingApproval, SamplingApprover, SamplingHandler, SamplingMessageInput, SamplingPolicy,
    SamplingRequest, SamplingResponse, extract_mcp_app_metadata, extract_tool_app_meta,
    path_to_file_uri,
};
pub use protocol_ext::server_mode::{ExposedTool, ServerCard, ServerConfig, ServerError};
pub use protocol_ext::server_runtime::ZhuyeMcpServer;
pub use tools::prompts::{GetMcpPromptTool, ListMcpPromptsTool};
pub use tools::resources::{ListMcpResourcesTool, ReadMcpResourceTool};

/// transport 模块的旧路径别名 —— 保持 `zhuye_mcp::transport::build_stdio`
/// 等既有调用点不变（实现已下沉到 [`client::transport`]）。
pub use client::transport;

/// MCP 集成错误类型。
///
/// 所有 `Tool::execute` 失败路径都映射回 `zhuye_protocol::ToolError`,
/// 此处 `McpError` 仅用于 `McpConnectionManager::start_server` 与
/// `reload` 等生命周期操作。
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// 配置校验失败(server 缺 command/url 等)。
    #[error("mcp config invalid: {0}")]
    ConfigInvalid(String),

    /// 启动 stdio 子进程失败。
    #[error("mcp spawn failed: {0}")]
    Spawn(#[from] std::io::Error),

    /// 握手 / initialize 失败。
    #[error("mcp initialize failed: {0}")]
    Initialize(String),

    /// 单次 tool call 失败。
    #[error("mcp call failed: {0}")]
    Call(String),

    /// 单次 tool call 超过 `timeout_ms`。
    #[error("mcp call timeout after {elapsed_ms}ms")]
    Timeout { elapsed_ms: u64 },

    /// 用户 (ctrl-c) 或 manager shutdown 触发 cancel。
    #[error("mcp call cancelled")]
    Cancelled,

    /// 优雅 shutdown 超时(>10s),需要 SIGKILL。
    #[error("mcp shutdown timeout")]
    ShutdownTimeout,

    /// 服务端要求 OAuth 授权,而当前没有可用凭据。
    ///
    /// 消息里带可执行的端点(授权 / token / 受保护资源元数据),宿主据此
    /// 完成授权码流程或换 token 后重试 —— 引擎不代跑浏览器。
    #[error("mcp auth required: {0}")]
    AuthRequired(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_exposed() {
        assert_eq!(PROTOCOL_VERSION, "2025-06-18");
    }

    #[test]
    fn error_display_includes_kind() {
        let e = McpError::Timeout { elapsed_ms: 250 };
        assert!(e.to_string().contains("250"));
    }
}
