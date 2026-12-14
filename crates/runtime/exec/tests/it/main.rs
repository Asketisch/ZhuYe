//! 集成测试统一入口（合并链接单元以减少二进制体积与链接耗时）。

mod config_reload;
mod coordinator_smoke;
mod lsp_integration;
mod mcp_integration;
mod resume_flags;
mod routing_e2e;
mod serve_stdio;
