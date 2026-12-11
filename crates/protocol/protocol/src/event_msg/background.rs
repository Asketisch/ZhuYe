//! 后台进程与命令状态变更协议载荷。

use serde::{Deserialize, Serialize};

/// 后台任务生命周期状态镜像。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatusMirror {
    /// 已排队等待调度启动。
    Pending,
    /// 子进程正在后台运行。
    Running,
    /// 进程以退出码 0 正常结束。
    Completed,
    /// 进程以非 0 退出码结束或启动失败。
    Failed,
    /// 任务被用户或工具主动终止。
    Killed,
}

/// `EventMsg::BackgroundTaskUpdated` 的事件载荷：通知客户端后台进程启停、完成、失败或终止状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskEvent {
    /// 后台任务唯一 ID（例如 `bg-...`）。
    pub task_id: String,
    /// 任务类别（如 `bash`）。
    pub kind: String,
    /// 人类可读的命令或负载摘要。
    pub command: String,
    /// 当前状态。
    pub status: BackgroundTaskStatusMirror,
    /// 进程退出码（尚未退出或被信号中断时可能为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 自任务注册起已耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 输出尾部摘要预览（截断保护长度，供桌面/TUI 展示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    /// 终态是否会触发空闲期自动唤醒 LLM 续跑。
    #[serde(default)]
    pub auto_wake: bool,
}
