//! 集成测试统一入口（合并链接单元以减少二进制体积与链接耗时）。

mod approval_flow;
mod background_bash;
pub mod common;
mod eval_runner;
mod full_link;
mod hook_points;
mod interrupt;
mod plan_approval_signal;
mod pre_loop_m4;
mod resume;
mod retry_recovery;
mod serial_turns;
mod session_events;
mod single_turn;
mod steer_mid_turn;
mod subagent_status;
mod submission_p2;
mod thread_settings;
