//! `zhuye-code-search` — 代码索引检索增强插件的能力本体（对应 `plugins/code-search`）。
//!
//! 本 crate 定位为轻量级跨平台 MCP stdio shim，面向兼容 `coidx` HTTP / MCP
//! 接口的代码索引服务提供统一接入：
//! - **Remote 模式**：直接调用远程 `coidx-http-server` 的 REST API（`/api/search`、
//!   `/api/file`、`/api/dir`、`/api/repos`、`/about`、`/healthz` 与可选 `/api/admin/branches`），
//!   支持 macOS / Linux / Windows 全平台无依赖运行；
//! - **Local 模式**：探测本机 `coidx-mcp-server` 可执行文件、自动创建索引目录并双向代理
//!   stdio JSON-RPC 2.0，自动注入 `annotations.readOnlyHint` 解锁并发搜索、注入默认仓库/分支、
//!   隐藏无后端支撑的噪音工具；
//! - **Degraded 降级态**：未配置远程地址且未找到本地索引二进制时，以标准 MCP 协议安全启动，
//!   返回可操作的修复提示而不阻塞宿主启动。
//!
//! ## 已实现 / 未实现范围清单
//! - 已实现：Remote 只读检索与分支查询（7 工具）、Local stdio 代理与建库（8 工具）、
//!   降级引导态、默认 `repo`/`branch` 作用域自动注入、UTF-8 边界输出截断、令牌脱敏。
//! - 未实现：远程索引任务创建（`scan` / 凭据写入）暂不开放（防止绕过管理员控制面写远端索引状态）；
//!   分布式 gRPC 直连（统一收口 HTTP API）。

pub mod config;
pub mod local;
pub mod protocol;
pub mod remote;

pub use config::{
    BootTarget, ConfigError, DegradeReason, PluginMode, RemoteConfig, ResolvedConfig,
    format_scoped_query, inject_search_scope, redact_secrets, resolve_boot_target_from_env,
};
pub use protocol::{PROTOCOL_VERSION, SERVER_NAME};
