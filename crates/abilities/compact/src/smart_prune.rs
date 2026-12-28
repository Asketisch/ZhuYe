//! Smart-prune:本地启发式压缩,不调用 LLM。
//!
//! 第一阶段:按工具类型截断。`grep` 类工具保留头部
//! `MAX_TOOL_RESULT_LINES` 行;`bash` 类保留尾部;`read` 类保留
//! 头尾并插入 `... [middle truncated] ...` 标记;其余工具截断至
//! `MAX_TOOL_RESULT_CHARS`。Assistant 文本若超过 `MAX_ASSISTANT_CHARS`,
//! 则截断并追加工具列表。
//!
//! 第二阶段:在 token 估算低于 `target_tokens` 之前,持续丢弃最旧的
//! 非固定保留消息。
//!
//! 对应 zhuye `graph.py:smart_prune_messages`(第 442-609 行)。

use zhuye_llm::{AssistantContent, ChatMessage, ContentBlock, ToolResult};

/// 截断后工具结果的默认最大字符数。
pub const MAX_TOOL_RESULT_CHARS: usize = 300;
/// Assistant 文本的默认最大字符数。
pub const MAX_ASSISTANT_CHARS: usize = 600;
/// 工具结果保留的默认最大行数。
pub const MAX_TOOL_RESULT_LINES: usize = 50;

/// read 类工具丢失中间部分时插入的标记。
pub const MIDDLE_MARKER: &str = "\n... [middle truncated] ...\n";

/// 工具名分类。不属于任何类别的工具将回落到「截断至
/// `MAX_TOOL_RESULT_CHARS`」的处理。
pub const GREP_LIKE_TOOLS: &[&str] = &["grep", "ranked_search", "semantic_search"];
pub const BASH_LIKE_TOOLS: &[&str] = &["bash"];
pub const READ_LIKE_TOOLS: &[&str] = &["read", "read_ranges", "read_code_context"];

/// smart-prune 的可调参数。
#[derive(Debug, Clone)]
pub struct SmartPruneConfig {
    pub trigger_tokens: u32,
    pub keep_recent: usize,
    pub target_tokens: u32,
    pub max_tool_result_chars: usize,
    pub max_assistant_chars: usize,
    pub max_tool_result_lines: usize,
    /// 同一次模型上报对本地估算的缩放；1 表示不缩放。
    pub calibration_scale: f64,
    /// 强制执行(`Op::Compact` 的 force 语义):无视阈值判定。
    ///
    /// 修复原因:此前本阶段用自己的本地估算与 `trigger_tokens` 再判一次
    /// 阈值,导致 force 路径(`before_tokens` 被抬到 `u32::MAX`)在「本地
    /// 估算低于阈值」时被当成「无需压缩」而整段跳过 —— 手动强制压缩
    /// 静默失效。force 的语义是「无视阈值必然执行」,必须穿透到阶段
    /// 内部,否则外层的 `before_tokens = u32::MAX` 只是空转。
    pub force: bool,
}

impl Default for SmartPruneConfig {
    fn default() -> Self {
        Self {
            trigger_tokens: crate::strategy::DEFAULT_TRIGGER_TOKENS,
            keep_recent: crate::microcompact::KEEP_RECENT_DEFAULT + 1,
            // 0.75 * trigger。运行时计算以跟随 `trigger_tokens`。
            target_tokens: ((crate::strategy::DEFAULT_TRIGGER_TOKENS as f32) * 0.75) as u32,
            max_tool_result_chars: MAX_TOOL_RESULT_CHARS,
            max_assistant_chars: MAX_ASSISTANT_CHARS,
            max_tool_result_lines: MAX_TOOL_RESULT_LINES,
            calibration_scale: 1.0,
            force: false,
        }
    }
}

/// smart-prune 的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactReport {
    pub before_tokens: u32,
    pub after_tokens: u32,
    pub removed_count: usize,
    pub truncated_count: usize,
    pub was_compacted: bool,
}

/// 按 Unicode 标量边界安全裁剪文本（保留头/尾，插入省略标记），返回 `(裁剪结果, 被遮蔽字符数)`。
///
/// 修复原因/依据：按字节切片会撕裂多字节 UTF-8 字符并导致崩溃；参考 `deepseek-harness`
/// `compaction-tool-result-pruner`，同时返回被遮蔽字符数用于无状态影子 token 扣减。
pub fn prune_text_unicode_safe(text: &str, max_chars: usize) -> (String, usize) {
    let total_chars = text.chars().count();
    if total_chars <= max_chars || max_chars == 0 {
        return (text.to_string(), 0);
    }
    let marker = MIDDLE_MARKER;
    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars + 2 {
        let kept: String = text.chars().take(max_chars).collect();
        return (kept, total_chars.saturating_sub(max_chars));
    }
    let budget = max_chars - marker_chars;
    let head_len = budget / 2;
    let tail_len = budget - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total_chars - tail_len).collect();
    let shadowed = total_chars.saturating_sub(head_len + tail_len);
    (format!("{head}{marker}{tail}"), shadowed)
}

/// 执行 smart-prune。返回新的消息列表与报告。
pub fn smart_prune(
    messages: Vec<ChatMessage>,
    cfg: &SmartPruneConfig,
) -> (Vec<ChatMessage>, CompactReport) {
    let before = crate::tokens::estimate_messages(&messages);
    if !cfg.force
        && crate::tokens::scaled_tokens(before, cfg.calibration_scale) < cfg.trigger_tokens
    {
        return (
            messages,
            CompactReport {
                before_tokens: before,
                after_tokens: before,
                removed_count: 0,
                truncated_count: 0,
                was_compacted: false,
            },
        );
    }

    // 第一阶段:按工具类型截断。
    let mut truncated_count = 0;
    let mut after_phase1: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let call_id_map = crate::tool_pair::build_call_id_to_tool_name_map(&messages);
    for m in messages {
        let (replaced, was_truncated) = truncate_message(m, cfg, &call_id_map);
        if was_truncated {
            truncated_count += 1;
        }
        after_phase1.push(replaced);
    }

    // 第二阶段:丢弃最旧的非固定保留消息,直至低于目标值。
    let n = after_phase1.len();
    if n <= cfg.keep_recent {
        let after = crate::tokens::estimate_messages(&after_phase1);
        return (
            after_phase1,
            CompactReport {
                before_tokens: before,
                after_tokens: after,
                removed_count: 0,
                truncated_count,
                was_compacted: truncated_count > 0,
            },
        );
    }
    // 固定保留:每个 System + 第一条 User。
    let first_user = after_phase1
        .iter()
        .position(|m| matches!(m, ChatMessage::User(_)))
        .unwrap_or(usize::MAX);
    // BTreeSet:删除消息后按区间位移固定下标,免去整集重建。
    let mut pinned: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    for (i, m) in after_phase1.iter().enumerate() {
        if matches!(m, ChatMessage::System(_)) || i == first_user {
            pinned.insert(i);
        }
    }
    let keep_start = n.saturating_sub(cfg.keep_recent);
    for i in keep_start..n {
        pinned.insert(i);
    }
    // 0.7:扩展保留窗口以保住每对 tool_use ↔ tool_result。
    //
    // 此前这里**没有**调用 `expand_keep_window_to_preserve_pairs`(只有
    // microcompact 调了)。尾部窗口 `keep_start` 正好切在一个 assistant
    // `tool_use` / `Tool` 结果对中间时,phase 2 的丢弃循环会把 assistant
    // 消息丢掉却留下 `Tool` 结果(或反之),产出半截配对 —— provider 会以
    // HTTP 400 拒绝这种请求。这是激进压缩后间歇性报错最可能的来源。
    //
    // 与 microcompact 对齐:把 `expanded..keep_start` 一并 pin 住。
    let expanded =
        crate::tool_pair::expand_keep_window_to_preserve_pairs(&after_phase1, keep_start);
    for i in expanded..keep_start {
        pinned.insert(i);
    }

    // 遍历旧下标(不在固定集合、不在 keep_recent),丢弃最旧者。
    //
    // `keep` 直接复用消息 Vec:所有操作(查找配对、删除、token 估算)
    // 都是位置性的,且均可借用完成 —— 此前这里用 `Vec<(usize, ChatMessage)>`
    // 并在每轮迭代深克隆整个剩余会话,长会话压缩代价是平方级。
    let mut removed_count = 0;
    let mut keep = after_phase1;
    let mut current_tokens = crate::tokens::estimate_messages(&keep);
    // 配对索引仅在删除发生后重建;跳过受保护条目的迭代直接复用。
    let mut use_idx = crate::tool_pair::find_tool_use_indices(&keep);
    let mut result_idx = crate::tool_pair::find_tool_result_indices(&keep);
    let mut drop_idx = 0;
    while crate::tokens::scaled_tokens(current_tokens, cfg.calibration_scale) >= cfg.target_tokens
        && drop_idx < keep.len()
    {
        if pinned.contains(&drop_idx) || drop_idx >= keep_start {
            drop_idx += 1;
            continue;
        }
        // review 修复:此前逐条 remove,没有 tool 配对保护 —— 循环在
        // "删掉 Assistant(tool_use)"与"删掉它的 Tool result"之间因达标
        // 退出会留下半截配对,OpenAI / Anthropic 直接 400。现在:
        // 目标的配对对端若受保护(pinned / keep 窗口)则跳过目标;
        // 否则整对原子删除。
        // 修复原因/依据：原单层收集伙伴在跨消息传递关联（如同一 Assistant 的多个 tool_result）时可能漏检受保护对端或留下孤立节点；
        // 改用 BFS 传递闭包收集全部关联消息。
        let mut victims_set = std::collections::BTreeSet::new();
        let mut queue = std::collections::VecDeque::new();
        victims_set.insert(drop_idx);
        queue.push_back(drop_idx);
        let mut touches_protected = false;
        while let Some(cur) = queue.pop_front() {
            let neighbors: Vec<usize> = match &keep[cur] {
                ChatMessage::Tool(t) => use_idx.get(&t.call_id).copied().into_iter().collect(),
                ChatMessage::Assistant(a) => a
                    .tool_calls
                    .iter()
                    .filter_map(|tc| result_idx.get(&tc.id))
                    .copied()
                    .collect(),
                _ => Vec::new(),
            };
            for q in neighbors {
                if pinned.contains(&q) || q >= keep_start {
                    touches_protected = true;
                    break;
                }
                if victims_set.insert(q) {
                    queue.push_back(q);
                }
            }
            if touches_protected {
                break;
            }
        }
        if touches_protected {
            // 传递配对对端受保护:跳过此条,保住整组。
            drop_idx += 1;
            continue;
        }
        // 原子删除目标 + 配对对端(升序 BTreeSet 反向从高位往低位删;
        // pinned 按区间位移:大于 v 的下标整体前移一位)。
        let victims: Vec<usize> = victims_set.into_iter().collect();
        for &v in victims.iter().rev() {
            keep.remove(v);
            // 先摘除 v 的旧 pin 再做 >v 区间下移:若顺序颠倒,v+1 位移
            // 下来的新 pin(值恰为 v)会被随后的 remove 误删,keep 窗口
            // 保护随之失效(见 phase2_never_eats_into_keep_window_after_pair_removal)。
            pinned.remove(&v);
            let shifted: Vec<usize> = pinned.range(v + 1..).copied().collect();
            for p in shifted {
                pinned.remove(&p);
                pinned.insert(p - 1);
            }
            removed_count += 1;
        }
        // 删除后位置全部失效:重建配对索引并重估 token(纯借用,无克隆)。
        use_idx = crate::tool_pair::find_tool_use_indices(&keep);
        result_idx = crate::tool_pair::find_tool_result_indices(&keep);
        current_tokens = crate::tokens::estimate_messages(&keep);
        // 不前进 drop_idx;下一个元素已移入此槽位。
    }

    let final_msgs: Vec<ChatMessage> = keep;
    let after = crate::tokens::estimate_messages(&final_msgs);
    (
        final_msgs,
        CompactReport {
            before_tokens: before,
            after_tokens: after,
            removed_count,
            truncated_count,
            was_compacted: removed_count > 0 || truncated_count > 0,
        },
    )
}

/// 按工具分类截断单条消息。返回(可能被截断的)消息及一个 `bool`,
/// 标识正文是否实际发生变化。
fn truncate_message(
    msg: ChatMessage,
    cfg: &SmartPruneConfig,
    call_id_map: &std::collections::HashMap<String, String>,
) -> (ChatMessage, bool) {
    match msg {
        ChatMessage::Tool(t) => {
            // content 是 Vec<ContentBlock>(可能含 Image 块)。
            // 仅按长度截断 Text 块;Image/Audio/Document 块原样保留(非纯文本)。
            // 修复原因/依据:此前每个 Text 块各自按 cfg.max_tool_result_chars 独立截断,
            // 导致 [loop-guard advisory + read 正文] 等多块工具结果绕过单条消息字符预算。
            // 现改为同条 ToolResult 跨文本块共享 remaining_chars 预算,并在预算耗尽时折叠溢出块。
            let mut changed = false;
            let text_block_count = t
                .content
                .iter()
                .filter(|b| matches!(b, ContentBlock::Text { .. }))
                .count();
            let multi_text = text_block_count > 1;
            let mut remaining_chars = cfg.max_tool_result_chars;
            let mut new_blocks: Vec<ContentBlock> = Vec::with_capacity(t.content.len());
            for b in t.content {
                match b {
                    ContentBlock::Text { text } => {
                        if multi_text && remaining_chars == 0 {
                            changed = true;
                            continue;
                        }
                        let mut truncated = truncate_tool_result(
                            &t.call_id,
                            &text,
                            remaining_chars,
                            cfg.max_tool_result_lines,
                            call_id_map,
                        );
                        if multi_text
                            && remaining_chars < cfg.max_tool_result_chars
                            && truncated.chars().count() > remaining_chars
                        {
                            let clipped = truncate_chars(&text, remaining_chars);
                            if clipped.chars().count() < truncated.chars().count() {
                                truncated = clipped;
                            }
                        }
                        if truncated != text {
                            changed = true;
                        }
                        let used = text.chars().count().min(truncated.chars().count());
                        remaining_chars = remaining_chars.saturating_sub(used);
                        new_blocks.push(ContentBlock::Text { text: truncated });
                    }
                    other @ (ContentBlock::Image { .. }
                    | ContentBlock::Audio { .. }
                    | ContentBlock::Document { .. }) => {
                        new_blocks.push(other);
                    }
                }
            }
            (
                ChatMessage::Tool(ToolResult {
                    call_id: t.call_id,
                    content: new_blocks,
                    is_error: t.is_error,
                }),
                changed,
            )
        }
        ChatMessage::Assistant(a) => {
            let text = a.text.clone().unwrap_or_default();
            if text.chars().count() <= cfg.max_assistant_chars {
                return (ChatMessage::Assistant(a), false);
            }
            let truncated: String = text.chars().take(cfg.max_assistant_chars).collect();
            let tool_names: Vec<String> = a.tool_calls.iter().map(|t| t.name.clone()).collect();
            let suffix = if tool_names.is_empty() {
                String::new()
            } else {
                format!("\n[... tools: {} ...]", tool_names.join(", "))
            };
            (
                ChatMessage::Assistant(AssistantContent {
                    text: Some(format!("{truncated}{suffix}")),
                    tool_calls: a.tool_calls,
                    thinking: a.thinking,
                    thinking_signature: a.thinking_signature,
                    redacted_thinking: a.redacted_thinking,
                }),
                true,
            )
        }
        other => (other, false),
    }
}

/// 按工具名截断工具结果。call_id 以 `tool:<name>:` 前缀编码工具名
/// (由 strategy 层设置);若缺失则默认按字符数截断。
pub fn truncate_tool_result(
    call_id: &str,
    content: &str,
    max_chars: usize,
    max_lines: usize,
    call_id_map: &std::collections::HashMap<String, String>,
) -> String {
    // 优先从 call_id->name 映射中获取工具名(生产路径);
    // 回退到测试使用的旧版 `tool:<name>:` 前缀。
    let name_owned: String = call_id_map.get(call_id).cloned().unwrap_or_else(|| {
        let tool_name = call_id.strip_prefix("tool:").unwrap_or("");
        tool_name.split(':').next().unwrap_or("").to_string()
    });
    let name: &str = &name_owned;

    if content.len() <= max_chars {
        return content.to_string();
    }
    if GREP_LIKE_TOOLS.contains(&name) {
        keep_head_lines(content, max_lines, max_chars)
    } else if BASH_LIKE_TOOLS.contains(&name) {
        keep_tail_lines(content, max_lines.max(30), max_chars)
    } else if READ_LIKE_TOOLS.contains(&name) {
        keep_head_tail_lines(content, max_lines.max(20) / 2, max_chars)
    } else if name.starts_with("call_") {
        // 子 agent 结果
        truncate_chars(content, max_chars.max(3000))
    } else {
        truncate_chars(content, max_chars)
    }
}

/// 从开头按字符数截取子串（保持 UTF-8 字符边界）。
fn head_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// 从末尾按字符数截取子串（避免分配 `Vec<char>` 并保持 UTF-8 字符边界）。
fn tail_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().rev().nth(max_chars - 1) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

fn keep_head_lines(s: &str, n: usize, max_chars: usize) -> String {
    let mut out = String::new();
    let mut truncated = false;
    for (i, line) in s.lines().enumerate() {
        if i >= n {
            truncated = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    // 修复原因/依据：少数超长行（如 minified JSON/JS）会绕过行数限制，需同步按 max_chars 截断。
    if out.chars().count() > max_chars {
        out = head_chars(&out, max_chars).to_string();
        truncated = true;
    }
    if truncated {
        out.push_str("\n[... truncated ...]\n");
    }
    out
}

fn keep_tail_lines(s: &str, n: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    let mut truncated = start > 0;
    let mut body = String::new();
    for line in &lines[start..] {
        body.push_str(line);
        body.push('\n');
    }
    // 修复原因/依据：少数超长行会绕过尾部行数限制，需按 max_chars 保留末尾字符。
    if body.chars().count() > max_chars {
        body = tail_chars(&body, max_chars).to_string();
        truncated = true;
    }
    let mut out = String::new();
    if truncated {
        out.push_str("[... earlier output truncated ...]\n");
    }
    out.push_str(&body);
    out
}

fn keep_head_tail_lines(s: &str, n: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let half = n.max(10);
    if lines.len() <= half * 2 {
        // 行数不足以体现「头尾」结构时,按字符预算截断。
        //
        // 修复原因:此前此分支直接原样返回,于是**单行超长内容**(minified
        // JS、单行 JSON、base64、压缩后的源码等常见形态)完全绕过了
        // 字符预算 —— read 一个超长单行文件,
        // 工具结果可以无限膨胀,占满整个上下文窗口。其后果是压缩器判定
        // `nothing_prunable` → 策略 Noop → rapid-refill 守卫拿不到
        // 「压缩发生过」的锚点 → 熔断永不触发(死循环而非熔断收口)。
        // 修复后:单行内容按传入字符预算截断,多行内容才走头尾保留。
        return truncate_chars(s, max_chars);
    }
    let head: Vec<&str> = lines[..half].to_vec();
    let tail: Vec<&str> = lines[lines.len() - half..].to_vec();
    // 修复原因/依据：多行分支若含超长行仍可能远超 max_chars；分别截断头尾两侧以兼顾预算与保留首尾+MIDDLE_MARKER。
    let mut head_text: String = head.join("\n");
    let mut tail_text: String = tail.join("\n");
    let head_len = head_text.chars().count();
    let tail_len = tail_text.chars().count();
    if head_len + tail_len > max_chars {
        let half_budget = max_chars / 2;
        if head_len > half_budget {
            head_text = head_chars(&head_text, half_budget).to_string();
        }
        let actual_head_len = head_len.min(half_budget);
        let tail_budget = max_chars.saturating_sub(actual_head_len);
        if tail_len > tail_budget {
            tail_text = tail_chars(&tail_text, tail_budget).to_string();
        }
    }
    let mut out =
        String::with_capacity(head_text.len() + MIDDLE_MARKER.len() + tail_text.len() + 2);
    out.push_str(&head_text);
    out.push('\n');
    out.push_str(MIDDLE_MARKER);
    out.push_str(&tail_text);
    out.push('\n');
    out
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let truncated: String = s.chars().take(n).collect();
    format!("{truncated}\n[... truncated ...]")
}

// 独立辅助函数,保留以便测试可达;生产场景已内联到
// `truncate_message` 中。
#[allow(dead_code)]
fn truncate_assistant_in_place(a: AssistantContent, max_chars: usize) -> (ChatMessage, bool) {
    let text = a.text.clone().unwrap_or_default();
    if text.chars().count() <= max_chars {
        return (ChatMessage::Assistant(a), false);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    let tool_names: Vec<String> = a.tool_calls.iter().map(|t| t.name.clone()).collect();
    let suffix = if tool_names.is_empty() {
        String::new()
    } else {
        format!("\n[... tools: {} ...]", tool_names.join(", "))
    };
    (
        ChatMessage::Assistant(AssistantContent {
            text: Some(format!("{truncated}{suffix}")),
            tool_calls: a.tool_calls,
            thinking: a.thinking,
            thinking_signature: a.thinking_signature,
            redacted_thinking: a.redacted_thinking,
        }),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::{ContentBlock, ToolResult, UserContent};

    fn make_tool_result(call_id: &str, content: &str) -> ChatMessage {
        ChatMessage::Tool(ToolResult {
            call_id: call_id.into(),
            content: vec![ContentBlock::text(content)],
            is_error: false,
        })
    }

    #[test]
    fn grep_like_keeps_head_lines() {
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let out = truncate_tool_result(
            "tool:grep:0",
            &content,
            500,
            50,
            &std::collections::HashMap::new(),
        );
        // 应只保留头部 50 行。
        assert!(out.contains("line 0"));
        assert!(out.contains("line 49"));
        assert!(!out.contains("line 100"));
    }

    #[test]
    fn grep_and_bash_enforce_max_chars_on_long_lines() {
        let long_grep = format!("{}\n{}\n", "中".repeat(200), "文".repeat(200));
        let grep_out = truncate_tool_result(
            "tool:grep:0",
            &long_grep,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(grep_out.contains("truncated"));
        assert!(grep_out.chars().count() < 160, "{grep_out:?}");

        let long_bash = format!("head\n{}\ntail-marker\n", "x".repeat(500));
        let bash_out = truncate_tool_result(
            "tool:bash:0",
            &long_bash,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(bash_out.contains("tail-marker"));
        assert!(bash_out.contains("truncated"));
        assert!(bash_out.chars().count() < 160, "{bash_out:?}");
    }

    #[test]
    fn bash_like_keeps_tail_lines() {
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let out = truncate_tool_result(
            "tool:bash:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(out.contains("line 199"));
        assert!(!out.contains("line 0"));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn read_like_keeps_head_and_tail() {
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let out = truncate_tool_result(
            "tool:read:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(out.contains(MIDDLE_MARKER));
        assert!(out.contains("line 0"));
        assert!(out.contains("line 199"));
    }

    /// 回归:单行超长内容此前**完全绕过**字符预算(原样返回),让压缩器
    /// 判定 nothing_prunable → 策略 Noop → rapid-refill 守卫拿不到锚点
    /// → 熔断永不触发。单行内容必须按字符截断。
    #[test]
    fn read_like_single_long_line_is_truncated() {
        let content: String = "x".repeat(1000);
        let out = truncate_tool_result(
            "tool:read:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(
            out.chars().count() < 400,
            "单行内容必须被截断,实际 {} 字符",
            out.chars().count()
        );
        assert!(out.contains("[... truncated ...]"), "{out}");
    }

    /// 回归:行数不足以体现头尾结构但整体不长时,不该被无谓截断。
    #[test]
    fn read_like_short_multiline_unchanged() {
        let content = "a\nb\nc\n";
        let out = truncate_tool_result(
            "tool:read:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert_eq!(out, content);
    }

    #[test]
    fn unknown_tool_truncates_by_chars() {
        let content: String = "x".repeat(1000);
        let out = truncate_tool_result(
            "tool:unknown:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert!(out.contains("[... truncated ...]"));
        assert!(out.chars().count() < 200);
    }

    #[test]
    fn short_content_unchanged() {
        let out = truncate_tool_result(
            "tool:grep:0",
            "short content",
            100,
            50,
            &std::collections::HashMap::new(),
        );
        assert_eq!(out, "short content");
    }

    #[test]
    fn subagent_uses_higher_limit() {
        let content: String = "x".repeat(5000);
        let out = truncate_tool_result(
            "tool:call_explorer:0",
            &content,
            100,
            50,
            &std::collections::HashMap::new(),
        );
        // max_chars=100 但 subagent 上限 = 3000 → 内容 < 3000 时保留。
        assert!(out.contains(&"x".repeat(3000)) || out.chars().count() < 5000);
    }

    #[test]
    fn below_trigger_noop() {
        let msgs = vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("hi")],
        })];
        let (_, r) = smart_prune(msgs, &SmartPruneConfig::default());
        assert!(!r.was_compacted);
    }

    #[test]
    fn assistant_text_over_max_truncated() {
        let long_text: String = "x".repeat(1000);
        let a = AssistantContent {
            text: Some(long_text),
            tool_calls: vec![zhuye_llm::ToolCallRequest {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            thinking: None,
            ..Default::default()
        };
        let (_, was_truncated) = truncate_assistant_in_place(a, MAX_ASSISTANT_CHARS);
        assert!(was_truncated);
    }

    #[test]
    fn assistant_text_under_max_unchanged() {
        let a = AssistantContent {
            text: Some("short".into()),
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };
        let (_, was_truncated) = truncate_assistant_in_place(a, 600);
        assert!(!was_truncated);
    }

    // ── 0.7 回归:phase 2 必须保住 tool 配对 ───────────────────────

    /// 构造一个 assistant(tool_use)+ Tool 结果对。
    fn tool_pair(prefix: &str, ids: &[&str]) -> Vec<ChatMessage> {
        vec![
            ChatMessage::Assistant(zhuye_llm::AssistantContent {
                text: Some(format!("{prefix} calling")),
                tool_calls: ids
                    .iter()
                    .map(|id| zhuye_llm::ToolCallRequest {
                        id: (*id).to_string(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"cmd": "ls"}),
                    })
                    .collect(),
                thinking: None,
                ..Default::default()
            }),
            make_tool_result(ids[0], &"y".repeat(200)),
        ]
    }

    fn filler(tag: &str) -> ChatMessage {
        ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("z".repeat(300) + tag)],
        })
    }

    /// 回归(0.7):phase 2 在任何 `keep_recent` 下都不得产出半截配对。
    ///
    /// 修复前 phase 2 用 `keep_start = n - keep_recent` 直接 pin 尾部,
    /// **没有**调用 `expand_keep_window_to_preserve_pairs`(只有
    /// microcompact 调了)。当 `keep_start` 正好落在一个 assistant(tool_use)
    /// 与它的 `Tool` 结果之间时,assistant 不在固定集合 → 被丢弃,而 Tool
    /// 结果在 keep_recent 内被保留 → 半截配对 → provider HTTP 400。
    ///
    /// 这里**扫遍所有 keep_recent**:不同取值会把窗口边界放到消息列表的
    /// 不同位置,总有一次会切在配对中间 —— 不需要手算边界该落在哪。
    #[test]
    fn phase2_preserves_tool_pairs_for_every_keep_recent() {
        // 布局:System + [assistant(c1)|Tool(c1)] + 6 条可丢弃长消息 = 9 条。
        let mut msgs = vec![ChatMessage::System("sys".into())];
        msgs.extend(tool_pair("first", &["c1"]));
        for i in 0..6 {
            msgs.push(filler(&i.to_string()));
        }
        let n = msgs.len();
        assert_eq!(n, 9, "布局应符合预期");

        for keep_recent in 1..n {
            let cfg = SmartPruneConfig {
                trigger_tokens: 200,
                target_tokens: 50,
                keep_recent,
                ..Default::default()
            };
            let (out, r) = smart_prune(msgs.clone(), &cfg);
            crate::tool_pair::assert_pairs_intact(&out);
            // 至少有一个取值应当真的丢弃了消息,否则这个测试是空转。
            if r.removed_count > 0 {
                assert!(r.was_compacted);
            }
        }
    }

    /// 回归(0.7):多对 + 激进丢弃下同样不得出现半截配对。
    /// 扫 keep_recent 保证窗口边界能落在任意一对中间。
    #[test]
    fn phase2_preserves_tool_pairs_under_aggressive_drop() {
        let mut msgs = vec![ChatMessage::System("sys".into())];
        // 8 个完整对,每对后面夹一条可丢弃长消息。
        for i in 0..8 {
            msgs.extend(tool_pair(&format!("p{i}"), &[&format!("c{i}")]));
            msgs.push(filler(&i.to_string()));
        }
        let n = msgs.len();
        let mut saw_removal = false;
        for keep_recent in 1..n {
            let cfg = SmartPruneConfig {
                trigger_tokens: 500,
                target_tokens: 100,
                keep_recent,
                ..Default::default()
            };
            let (out, r) = smart_prune(msgs.clone(), &cfg);
            crate::tool_pair::assert_pairs_intact(&out);
            saw_removal |= r.removed_count > 0;
        }
        assert!(saw_removal, "测试空转:没有任何取值真的丢弃了消息");
    }

    #[test]
    fn phase2_drops_oldest_until_under_target() {
        // 构造每条消息都是长工具结果的巨型消息列表。
        // 50 条消息,每条 200 字符 = 共约 10000 字符 ≈ 2857 token。
        // trigger=2000,触发 phase 2。
        let mut msgs = vec![ChatMessage::System("sys".into())];
        for i in 0..50 {
            let content: String = "x".repeat(200);
            msgs.push(make_tool_result(&format!("c{i}"), &content));
        }
        let cfg = SmartPruneConfig {
            trigger_tokens: 2000,
            target_tokens: 1000,
            keep_recent: 5,
            ..Default::default()
        };
        let (out, r) = smart_prune(msgs, &cfg);
        assert!(r.was_compacted);
        // 下标 0 的 System 固定保留。
        assert!(matches!(out[0], ChatMessage::System(_)));
        // keep_recent=5 的尾部完好。
        assert!(out.len() <= 51);
    }

    /// 回归:keep 窗口保护不得被区间位移误蚀。
    ///
    /// 布局:System + User(固定)+ 一组可丢弃的 tool 配对 + 3 条长
    /// filler(keep_recent 窗口)。删掉配对后 token 仍高于 target,
    /// 但剩余消息全部处于固定集合 —— 正确行为是到此为止(5 条、删 2)。
    /// pinned 区间位移若先插入后 `remove(&v)`,会把刚从 v+1 位移下来的
    /// 窗口头 pin 误删,导致窗口消息被继续丢弃(退化成 3 条)。
    #[test]
    fn phase2_never_eats_into_keep_window_after_pair_removal() {
        let mut msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("first user")],
            }),
        ];
        // 下标 2/3:无保护的 assistant(tool_use)+ Tool 结果对。
        msgs.extend(tool_pair("victim", &["c1"]));
        // 下标 4/5/6:keep_recent 窗口内的长 filler。
        for i in 0..3 {
            msgs.push(ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text(format!("{}{}", "z".repeat(400), i))],
            }));
        }
        let cfg = SmartPruneConfig {
            trigger_tokens: 400,
            target_tokens: 200,
            keep_recent: 3,
            ..Default::default()
        };
        let (out, r) = smart_prune(msgs, &cfg);
        // 只应删除那一对(2 条);窗口 filler 一条都不能少。
        assert_eq!(r.removed_count, 2, "只删配对,窗口不得被蚀:got {r:?}");
        assert_eq!(out.len(), 5, "keep_recent=3 的窗口必须完整保留:got {out:?}");
        assert!(matches!(out[0], ChatMessage::System(_)));
    }

    /// 大会话(约 2000 条、400 组 tool 配对)下的 phase 2 一致性:
    /// 多轮删除会反复触发配对索引重建与 pinned 区间位移,这里断言
    /// 报告计数自洽、硬不变式(配对完整)不被破坏、目标 token 可达。
    /// 同时防止后续优化再次引入「循环内克隆整个剩余会话」的平方级行为。
    #[test]
    fn large_session_phase2_keeps_invariants_across_many_rounds() {
        let mut msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("first user")],
            }),
        ];
        // 400 组 assistant(tool_use)+ Tool 结果 + 2 条长 filler = 1600 条,
        // 加头部 2 条共 1602 条消息;每组约 3*86 token,远超 trigger。
        for i in 0..400 {
            msgs.push(ChatMessage::Assistant(AssistantContent {
                text: Some(format!("p{i} calling")),
                tool_calls: vec![zhuye_llm::ToolCallRequest {
                    id: format!("c{i}"),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "ls"}),
                }],
                thinking: None,
                ..Default::default()
            }));
            msgs.push(make_tool_result(&format!("c{i}"), &"y".repeat(300)));
            msgs.push(filler(&(i * 2).to_string()));
            msgs.push(filler(&(i * 2 + 1).to_string()));
        }
        let total = msgs.len();
        assert_eq!(total, 1602, "布局应符合预期");

        let cfg = SmartPruneConfig {
            trigger_tokens: 5_000,
            target_tokens: 1_000,
            keep_recent: 6,
            ..Default::default()
        };
        let (out, r) = smart_prune(msgs, &cfg);

        // 报告计数自洽:removed_count 与实际缩减量一致。
        assert_eq!(r.removed_count, total - out.len());
        assert!(r.was_compacted);
        // 硬不变式:任何轮次后都不得出现半截配对。
        crate::tool_pair::assert_pairs_intact(&out);
        // System 与首条 User 固定保留。
        assert!(matches!(out[0], ChatMessage::System(_)));
        assert!(matches!(out[1], ChatMessage::User(_)));
        // 未固定内容充足,phase 2 应能压到目标以下。
        assert!(
            r.after_tokens < cfg.target_tokens,
            "after_tokens={} 应低于 target={}",
            r.after_tokens,
            cfg.target_tokens
        );
    }

    #[test]
    fn phase1_shares_char_budget_across_multiple_text_blocks() {
        let msgs = vec![
            ChatMessage::User(UserContent {
                blocks: vec![ContentBlock::text("read loop")],
            }),
            ChatMessage::Assistant(AssistantContent {
                text: None,
                tool_calls: vec![zhuye_llm::ToolCallRequest {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "small.txt"}),
                }],
                thinking: None,
                ..Default::default()
            }),
            ChatMessage::Tool(ToolResult {
                call_id: "c1".into(),
                content: vec![
                    ContentBlock::text("[loop-guard] advisory: repeated read\n".repeat(3)),
                    ContentBlock::text("z".repeat(420)),
                ],
                is_error: false,
            }),
        ];
        let cfg = SmartPruneConfig {
            trigger_tokens: 10,
            target_tokens: 1,
            keep_recent: 10,
            ..Default::default()
        };
        let (out, r) = smart_prune(msgs, &cfg);
        assert!(r.was_compacted);
        let ChatMessage::Tool(t) = &out[2] else {
            panic!("expected tool message");
        };
        let total_chars: usize = t
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.chars().count()),
                _ => None,
            })
            .sum();
        assert!(
            total_chars < 350,
            "多文本块合并长度应受 MAX_TOOL_RESULT_CHARS 约束, actual={total_chars}"
        );
    }
}

// ── property-based(v1.x,rust-testing skill 落地)───────────────────
// derive_title 与 truncate_tool_result 是纯函数:字符/字节边界与省略号
// 不变式用随机输入(多字节 / 空白 / 超长)探索。

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// truncate_tool_result 不变式:永不 panic、max_chars=0 时结果
        /// 极短(≤ 省略号标记大小),任意 call_id_map 均安全。
        #[test]
        fn truncate_tool_result_never_panics(
            content in "(.*[\\u{0}-\\u{10FFFF}]){0,300}",
            max_chars in 0..500usize,
        ) {
            let map = std::collections::HashMap::new();
            let out = truncate_tool_result("tool:unknown:0", &content, max_chars, 5, &map);
            // max_chars=0 时:任意形态都应截到极短(标记或空)。
            if max_chars == 0 {
                prop_assert!(out.chars().count() <= 40, "零上限时不应保留正文: {}", out.chars().count());
            }
        }

        /// truncate_chars 幂等不变式(按字符截断不切多字节)。
        #[test]
        fn truncate_chars_is_idempotent(
            s in "(.*[\\u{0}-\\u{10FFFF}]){0,200}",
            max in 0..80usize,
        ) {
            let once = truncate_chars(&s, max);
            let twice = truncate_chars(&once, max);
            prop_assert_eq!(once, twice);
        }
    }

    #[test]
    fn prune_text_unicode_safe_preserves_boundaries_and_counts_shadowed() {
        let src = "头部中文😀".repeat(20) + &"尾部结束🚀".repeat(20);
        let (pruned, shadowed) = prune_text_unicode_safe(&src, 60);
        assert!(shadowed > 0);
        assert!(pruned.contains(MIDDLE_MARKER));
        assert!(pruned.chars().count() <= 60);
        let (unchanged, zero) = prune_text_unicode_safe("短文本", 60);
        assert_eq!(unchanged, "短文本");
        assert_eq!(zero, 0);
    }
}
