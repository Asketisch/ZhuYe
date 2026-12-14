//! 集成测试共享同步原语。

/// 串行化修改或依赖 `ZHUYE_SANDBOX_*` 环境变量的测试，
/// 防止同一测试二进制内多线程 `cargo test` 互相干扰。
pub static SANDBOX_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
