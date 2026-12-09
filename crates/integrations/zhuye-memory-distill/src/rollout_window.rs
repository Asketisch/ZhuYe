//! 从 `zhuye-rollout` 读取指定回合或近期会话窗口，清洗噪音并强制脱敏。
//!
//! 只提取有助于沉淀长期事实/偏好的内容（用户输入、助手最终总结、关键工具成败摘要），
//! 跳过 `<system-reminder>` 系统注入噪音，并对长工具输出/Diff 做安全字符预算截断，
//! 送入小模型前统一经过 `zhuye_sanitize::redact_string` 密钥/凭据脱敏。

use std::path::{Path, PathBuf};

use serde_json::Value;
use zhuye_protocol::{ContentBlock, MessageRole, RolloutRecord, ThreadId, TurnId};

/// 单条内容块保留的最大字符数，防止超长文件内容挤占 350M 注意力。
const MAX_BLOCK_CHARS: usize = 1_200;
/// 单轮抽取窗口最大字符预算。
const MAX_TURN_WINDOW_CHARS: usize = 5_000;
/// 整会话复盘默认最大字符预算。
const MAX_SESSION_WINDOW_CHARS: usize = 8_000;

/// 定位当前宿主的 rollout 会话根目录（与 `MemoryTool` 保持一致）。
pub fn resolve_rollout_base() -> PathBuf {
    std::env::var_os("ZHUYE_ROLLOUT_BASE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| zhuye_config::data_path(&["sessions"]))
        .unwrap_or_else(|| zhuye_config::data_path_or_relative(&["sessions"]))
}

/// 清洗并格式化单回合上下文；若 rollout 尚未落盘或读取不到，降级回退到 `fallback_summary`。
pub async fn load_turn_window(
    rollout_base: &Path,
    session_id: &str,
    turn_id: &str,
    fallback_summary: Option<&str>,
) -> String {
    if let (Ok(tid), Ok(turn)) = (ThreadId::parse_str(session_id), TurnId::parse_str(turn_id))
        && let Ok(records) = zhuye_rollout::replay(rollout_base, tid).await
    {
        let rendered = render_records_for_turn(&records, Some(turn), MAX_TURN_WINDOW_CHARS);
        if !rendered.trim().is_empty() {
            return zhuye_sanitize::redact_string(&rendered);
        }
    }
    let fallback = fallback_summary.unwrap_or("").trim();
    if fallback.is_empty() {
        return String::new();
    }
    let truncated = truncate_chars(fallback, MAX_TURN_WINDOW_CHARS);
    zhuye_sanitize::redact_string(&truncated)
}

/// 读取整场（或最近 `max_turns` 个回合）的对话窗口，用于整会话复盘沉淀。
///
/// 当 `session_id` 为 `None` 时，自动查找归属于 `workspace` 的最新一条会话。
pub async fn load_session_window(
    rollout_base: &Path,
    workspace: &Path,
    session_id: Option<&str>,
    max_turns: usize,
) -> Result<(ThreadId, String), String> {
    let tid = match session_id {
        Some(raw) => {
            ThreadId::parse_str(raw.trim()).map_err(|e| format!("无效 session_id `{raw}`: {e}"))?
        }
        None => find_latest_workspace_session(rollout_base, workspace)?,
    };
    let records = zhuye_rollout::replay(rollout_base, tid)
        .await
        .map_err(|e| format!("读取会话 {tid} rollout 失败: {e}"))?;
    let rendered = render_recent_turns(&records, max_turns.clamp(1, 32), MAX_SESSION_WINDOW_CHARS);
    Ok((tid, zhuye_sanitize::redact_string(&rendered)))
}

fn find_latest_workspace_session(
    rollout_base: &Path,
    workspace: &Path,
) -> Result<ThreadId, String> {
    let ws_canon = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let ws_str = workspace.to_string_lossy();
    let ws_canon_str = ws_canon.to_string_lossy();

    let all = zhuye_rollout::index::list_sessions(rollout_base)
        .map_err(|e| format!("扫描会话目录失败: {e}"))?;
    all.into_iter()
        .find(|info| match info.workspace.as_deref() {
            Some(w) => {
                w == ws_str.as_ref()
                    || w == ws_canon_str.as_ref()
                    || Path::new(w).canonicalize().ok().as_ref() == Some(&ws_canon)
            }
            None => false,
        })
        .map(|info| info.session_id)
        .ok_or_else(|| format!("工作区 {} 下暂无已落盘的会话记录", workspace.display()))
}

/// 纯函数：从 `RolloutRecord` 列表中抽取目标 `turn_id` 的清洗后对话窗口（便于单测）。
pub fn render_records_for_turn(
    records: &[RolloutRecord],
    target_turn: Option<TurnId>,
    max_chars: usize,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    for rec in records {
        let RolloutRecord::Message {
            turn_id,
            role,
            content,
        } = rec
        else {
            continue;
        };
        if let Some(target) = target_turn
            && *turn_id != target
        {
            continue;
        }
        if let Some(line) = format_message_line(*role, content) {
            lines.push(line);
        }
    }
    join_within_budget(&lines, max_chars)
}

/// 纯函数：从 `RolloutRecord` 列表中按回合倒序选取最近 `max_turns` 轮并正序渲染。
pub fn render_recent_turns(
    records: &[RolloutRecord],
    max_turns: usize,
    max_chars: usize,
) -> String {
    let mut turn_order: Vec<TurnId> = Vec::new();
    for rec in records {
        if let RolloutRecord::Message { turn_id, .. } = rec
            && !turn_order.contains(turn_id)
        {
            turn_order.push(*turn_id);
        }
    }
    let keep_from = turn_order.len().saturating_sub(max_turns);
    let kept: std::collections::HashSet<TurnId> = turn_order.into_iter().skip(keep_from).collect();

    let mut lines: Vec<String> = Vec::new();
    for rec in records {
        let RolloutRecord::Message {
            turn_id,
            role,
            content,
        } = rec
        else {
            continue;
        };
        if !kept.contains(turn_id) {
            continue;
        }
        if let Some(line) = format_message_line(*role, content) {
            lines.push(line);
        }
    }
    join_within_budget(&lines, max_chars)
}

fn format_message_line(role: MessageRole, content: &Value) -> Option<String> {
    if matches!(role, MessageRole::System) {
        return None;
    }
    let role_tag = match role {
        MessageRole::User => "User",
        MessageRole::Assistant => "Assistant",
        MessageRole::Tool => "Tool",
        MessageRole::System => return None,
    };

    let text = match content {
        Value::String(s) => clean_text_segment(s),
        Value::Array(_) => {
            let Ok(blocks) = serde_json::from_value::<Vec<ContentBlock>>(content.clone()) else {
                return None;
            };
            render_content_blocks(&blocks)
        }
        _ => String::new(),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("[{role_tag}] {trimmed}"))
}

fn render_content_blocks(blocks: &[ContentBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                let cleaned = clean_text_segment(text);
                if !cleaned.is_empty() {
                    parts.push(truncate_chars(&cleaned, MAX_BLOCK_CHARS));
                }
            }
            ContentBlock::ToolUse { name, args, .. } => {
                // 仅保留工具名与精简参数键名/前 160 字符，避免文件全量写参淹没小模型上下文。
                let args_preview = truncate_chars(&args.to_string(), 160);
                parts.push(format!("(调用工具 {name}: {args_preview})"));
            }
            ContentBlock::ToolResult { output, .. } => {
                let status = if output.is_error { "失败" } else { "成功" };
                let snippet: String = output
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let cleaned = clean_text_segment(&snippet);
                let preview = truncate_chars(&cleaned, 240);
                if preview.is_empty() {
                    parts.push(format!("(工具{status})"));
                } else {
                    parts.push(format!("(工具{status}: {preview})"));
                }
            }
            ContentBlock::Diff { unified_diff } => {
                parts.push(format!(
                    "(代码变更预览: {})",
                    truncate_chars(unified_diff.trim(), 240)
                ));
            }
            ContentBlock::Image { mime_type, .. } => {
                parts.push(format!("(图片:{mime_type})"));
            }
        }
    }
    parts.join("\n")
}

/// 剥离引擎内部的 `<system-reminder>...</system-reminder>` 尾部注入块，防止把历史提醒反刍成新记忆。
fn clean_text_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<system-reminder>") {
        out.push_str(&rest[..start]);
        if let Some(end_rel) = rest[start..].find("</system-reminder>") {
            rest = &rest[start + end_rel + "</system-reminder>".len()..];
        } else {
            // 未闭合的提醒块直接忽略尾部，避免残片污染抽取。
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn join_within_budget(lines: &[String], max_chars: usize) -> String {
    let mut out = String::new();
    for line in lines {
        let add_len = line.chars().count() + 1;
        if out.chars().count() + add_len > max_chars {
            let remaining = max_chars.saturating_sub(out.chars().count());
            if remaining > 32 {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&truncate_chars(line, remaining));
            }
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// 按 Unicode 字符边界安全截断文本。
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::{ToolOutput, TurnId};

    #[test]
    fn strips_system_reminder_and_redacts_secrets() {
        let t1 = TurnId::new();
        let records = vec![
            RolloutRecord::Message {
                turn_id: t1,
                role: MessageRole::User,
                content: serde_json::json!([
                    {"type": "text", "text": "部署到 staging 时遇到 OPENAI_KEY sk-abcdefghij123456789012345"},
                    {"type": "text", "text": "<system-reminder>动态提醒噪音</system-reminder>"}
                ]),
            },
            RolloutRecord::Message {
                turn_id: t1,
                role: MessageRole::Assistant,
                content: serde_json::json!([
                    {"type": "text", "text": "修复方案：执行 make test-fast 并检查 migrations。"},
                    {
                        "type": "tool_result",
                        "call_id": "c1",
                        "output": ToolOutput {
                            content: vec![ContentBlock::text("ok")],
                            is_error: false,
                            metadata: Value::Null,
                            elapsed_ms: 0,
                        }
                    }
                ]),
            },
        ];
        let rendered = render_records_for_turn(&records, Some(t1), 4000);
        let redacted = zhuye_sanitize::redact_string(&rendered);
        assert!(!redacted.contains("动态提醒噪音"));
        assert!(!redacted.contains("sk-abcdefghij123456789012345"));
        assert!(redacted.contains("make test-fast"));
    }

    #[tokio::test]
    async fn load_turn_window_falls_back_and_redacts_when_missing_rollout() {
        let tmp = tempfile::tempdir().unwrap();
        let window = load_turn_window(
            tmp.path(),
            "not-a-uuid",
            "not-a-uuid",
            Some("记住测试命令是 cargo test，密钥 ghp_1234567890abcdefghijklmnopqrstuvwxyz"),
        )
        .await;
        assert!(window.contains("cargo test"));
        assert!(!window.contains("ghp_1234567890"));
    }
}
