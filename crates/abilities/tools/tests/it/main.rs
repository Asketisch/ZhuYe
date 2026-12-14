//! 集成测试统一入口（合并链接单元以减少二进制体积与链接耗时）。

mod ask_user_e2e;
mod ask_user_question_e2e;
mod exec_queue;
mod file_delete_e2e;
mod human_input_data_dir;
mod read_before_edit_e2e;
mod request_human_input_e2e;
mod sanitize_bootstrap;
mod sanitize_integration;
