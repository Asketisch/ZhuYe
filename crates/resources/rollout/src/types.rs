//! rollout 流水线的编译期常量。
//!
//! 集中放置,让 writer、脱敏层和测试共享同一组数字 —— 避免在模块间
//! 散落魔术数 `256 * 1024`。

/// 超过此字节数时活动 JSONL 文件被 rotate。
pub const ROTATE_AFTER_BYTES: u64 = 256 * 1024;

/// 历史保留分片阈值常量（早期版本仅保留 `.1.jsonl`..`.3.jsonl`）。
///
/// 当前 [`crate::JsonlRolloutWriter`] 已改为全历史分片无损保留，本常量仅作兼容参考与测试下限基准保留。
pub const MAX_ROTATED_FILES: usize = 3;

/// 超过此字符数时单个 JSON 字符串被截断,并附加
/// [`JSONL_REDACTION_MARKER`]。
pub const MAX_JSONL_FIELD_CHARS: usize = 16 * 1024;

/// 追加到脱敏字符串字段末尾的后缀。
pub const JSONL_REDACTION_MARKER: &str = "[redacted]";

/// 调用方未覆盖时使用的、位于 `$HOME` 下的默认基础目录。
pub const DEFAULT_ROLLOUT_DIR: &str = ".zhuye/sessions";
