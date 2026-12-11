//! `zhuye-browser` — 浏览器控制接口与扩展接入层（`plugins/browser` 对应 crate）。
//!
//! ## 定位（纯接口 + 发现契约 + 外部 MCP 代理 shim）
//!
//! 本仓库不内置第三方浏览器页面实现，而是保留标准控制接口与跨仓接入契约，
//! 供嵌入方、第三方开发者或桌面端（`ZhuYe-Desktop` 内置 CEF 控制器）挂载：
//!
//! 1. **Rust 抽象接口（[`crate::backend`]）**：定义 [`BrowserBackend`] trait、
//!    [`BrowserCapability`] 与 [`BrowserStatus`]，以及未挂载后端时的
//!    [`UnavailableBrowserBackend`] 兜底实现；
//! 2. **本机浏览器发现与启动契约（[`crate::chrome`]）**：读
//!    `$ZHUYE_HOME/browser-profile/DevToolsActivePort` attach 已运行实例
//!    （与桌面端共享发现契约：谁先启动谁持有），无实例时探测本机
//!    Chrome/Edge/Chromium 并以隔离 profile 启动；
//! 3. **外部 MCP stdio 接入 shim（[`crate::shim`]）**：按
//!    `ZHUYE_BROWSER_MCP_BIN` → `ZHUYE_AGENT_BROWSER` → 同目录可执行文件 → `PATH`
//!    定位外部兼容浏览器 MCP 后端，注入 `AGENT_BROWSER_CDP` /
//!    `AGENT_BROWSER_SESSION` 后做 stdio 行代理；未接入后端或浏览器不可用时
//!    降级应答 MCP（返回 `isError` + 可操作接入指引，**绝不 panic**）。
//!
//! ## 权限
//!
//! MCP 工具天然受宿主 `Prompt` 权限下限约束，浏览器操作走宿主审批，不会静默放行。

pub mod backend;
pub mod chrome;
pub mod error;
pub mod shim;

pub use backend::{
    BrowserBackend, BrowserCapability, BrowserStatus, UnavailableBrowserBackend, default_backend,
};
pub use error::BrowserError;
