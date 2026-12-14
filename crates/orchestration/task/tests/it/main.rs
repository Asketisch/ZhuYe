//! 集成测试统一入口（合并链接单元以减少二进制体积与链接耗时）。

mod claim_concurrent_e2e;
mod coordinator_worker_tool_e2e;
mod file_store_lock_contention;
mod scratchpad_roundtrip_e2e;
