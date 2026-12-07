//! 工具结果预算(result budget)—— 超长输出的落盘 + 信封替换。
//!
//! 修复背景(借鉴同类 agent 的 result-serialization 三层预算):此前的处理是
//! 「各工具独立截断上限,超长直接砍掉」—— 被砍掉的内容**彻底蒸发**,
//! 模型既拿不到全文,也没有任何"还有更多"的信号。现在:文本总量超过
//! [`ResultBudget::max_inline_bytes`] 时,全文落盘到
//! `$ZHUYE_HOME/artifacts/<call_id>.txt`,模型收到 `<persisted-output>`
//! 信封(路径 + 字节数 + 开头预览)—— 需要细节时可用 `read` 工具按
//! 路径取回全文。禁用落盘(或落盘失败)时退化为中间截断(保留头尾,
//! 砍中间)。空输出替换为显式占位符,防止"静默成功"被误读为正常回复。
//!
//! 纯函数 + 同步落盘;由 `ToolExecutionQueue` 在 sanitizer 之后、
//! PostToolUse hook 之前应用(hook 与模型看到的是同一份预算后输出)。

use std::path::{Path, PathBuf};

use zhuye_protocol::{ContentBlock, ToolOutput};

/// 工具结果预算设置。
#[derive(Debug, Clone)]
pub struct ResultBudget {
    /// 总开关。`false` = 完全 no-op(历史行为)。
    pub enabled: bool,
    /// 文本字节上限:超过即落盘 + 信封替换。
    pub max_inline_bytes: usize,
    /// 信封内预览的字符数(开头连续取,不受中间截断影响)。
    pub preview_chars: usize,
    /// 是否落盘全文。`false` = 超限走中间截断(保留头尾),不写文件。
    pub persist: bool,
}

impl Default for ResultBudget {
    fn default() -> Self {
        Self {
            enabled: true,
            max_inline_bytes: 100_000,
            preview_chars: 2_000,
            persist: true,
        }
    }
}

/// 空输出占位符:防止"静默成功"被模型误读为正常回复。
pub const EMPTY_OUTPUT_PLACEHOLDER: &str = "(Tool completed with no output)";

/// 信封开标签(wire 上模型可见;`read` 工具按 `path` 取全文)。
pub const PERSISTED_OUTPUT_OPEN: &str = "<persisted-output";

/// 中间截断:保留头尾各半,中间替换为省略标记。
///
/// 修复背景:旧实现"从尾部按字符边界截断"只保留开头 —— 日志类输出的
/// 结尾(错误摘要、最终状态)往往比开头更有信息量。
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3) / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(total - keep).collect();
    format!("{head}\n…[中间省略 {} 字符]…\n{tail}", total - keep * 2)
}

/// 应用结果预算:原地修改 `output`。
///
/// - `tool` / `call_id`:仅用于 artifact 文件命名与 metadata 标注;
/// - 落盘目录:`$ZHUYE_HOME > $HOME/.zhuye` 下 `artifacts/`(zhuye-fs
///   单点解析);目录不存在时自动创建,写失败退化为中间截断并 warn。
pub fn apply(output: &mut ToolOutput, tool: &str, call_id: &str, budget: &ResultBudget) {
    if !budget.enabled {
        return;
    }
    // 空输出占位(先于预算:空输出永远不该原样出门)。
    if output.content.is_empty() {
        output
            .content
            .push(ContentBlock::text(EMPTY_OUTPUT_PLACEHOLDER));
        return;
    }
    // 仅统计文本块字节;非文本块(图像等)受保护通道,不参与预算。
    let text_bytes: usize = output
        .content
        .iter()
        .map(|c| match c {
            ContentBlock::Text { text } => text.len(),
            _ => 0,
        })
        .sum();
    if text_bytes <= budget.max_inline_bytes {
        return;
    }
    // 拼接全部文本(非文本块原样保留在原位)。
    let full_text = output
        .content
        .iter()
        .map(|c| match c {
            ContentBlock::Text { text } => text.as_str(),
            _ => "",
        })
        .collect::<Vec<_>>()
        .join("\n");
    let total_chars = full_text.chars().count() as u64;

    // 优先落盘全文;失败(或被禁用)退化为中间截断。
    let artifact_path = if budget.persist {
        write_artifact(tool, call_id, &full_text)
    } else {
        None
    };
    tracing::info!(
        tool,
        text_bytes,
        limit = budget.max_inline_bytes,
        persisted = artifact_path.is_some(),
        "工具结果预算处理"
    );
    let envelope = match artifact_path.as_ref() {
        Some(path) => {
            let preview: String = full_text.chars().take(budget.preview_chars).collect();
            let open_tag = format!(
                "{} path=\"{}\" bytes=\"{text_bytes}\" tool=\"{tool}\"",
                PERSISTED_OUTPUT_OPEN,
                path.display()
            );
            format!(
                "{open_tag}\n{preview}\n…(输出共 {total_chars} 字符,已全文落盘;\
                 用 read 工具按 path 读取)\n</persisted-output>"
            )
        }
        None => format!(
            "{}\n[{}]",
            truncate_middle(
                &full_text,
                budget.max_inline_bytes.saturating_div(3).max(1000),
            ),
            if budget.persist {
                "完整文本保存失败"
            } else {
                "完整文本保存已禁用"
            }
        ),
    };
    // 替换全部文本块为单个信封块;非文本块原样保留。
    let mut new_content = Vec::with_capacity(output.content.len());
    let mut envelope_pushed = false;
    for block in output.content.drain(..) {
        match block {
            ContentBlock::Text { .. } => {
                if !envelope_pushed {
                    new_content.push(ContentBlock::text(envelope.clone()));
                    envelope_pushed = true;
                }
                // 其余文本块丢弃(已并入信封 / 截断)。
            }
            other => new_content.push(other),
        }
    }
    output.content = new_content;
    output.metadata["artifact"] = artifact_path.as_ref().map_or(
        serde_json::json!(if budget.persist {
            "(persist failed)"
        } else {
            "(persist disabled)"
        }),
        |p| serde_json::json!(p.display().to_string()),
    );
}

static ARTIFACT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 把全文写到 artifacts 目录,返回绝对路径。目录按需创建。
fn write_artifact(tool: &str, call_id: &str, full_text: &str) -> Option<PathBuf> {
    let dir = zhuye_fs::data_dir()?.join("artifacts");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(dir = ?dir, error = %e, "tool artifacts 目录创建失败;退化为中间截断");
        return None;
    }
    // 文件名清洗:call_id 来自 provider,tool 名来自注册表 —— 只保留
    // 白名单字符,防路径逃逸(与会话数据落盘同纪律)。
    // 修复原因/依据:此前直接以 `sanitize(tool)_sanitize(call_id).txt` 覆盖写入,
    // 重复 call_id(子代理或重试)与清洗折叠(`a/b` vs `a:b`)会覆盖先前落盘结果;
    // 叠加原始内容指纹与进程内原子序号+PID 确保唯一不覆盖。
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(tool.as_bytes());
    hasher.update(b"\0");
    hasher.update(call_id.as_bytes());
    let key_hash: String = hasher
        .finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    let seq = ARTIFACT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut candidate = dir.join(format!(
        "{}_{}_{}_{}_{}.txt",
        sanitize(tool),
        sanitize(call_id),
        key_hash,
        std::process::id(),
        seq
    ));
    let mut collision_bump = 0u64;
    while candidate.exists() {
        collision_bump += 1;
        candidate = dir.join(format!(
            "{}_{}_{}_{}_{}_{}.txt",
            sanitize(tool),
            sanitize(call_id),
            key_hash,
            std::process::id(),
            seq,
            collision_bump
        ));
    }
    match zhuye_fs::write_atomic(&candidate, full_text.as_bytes()) {
        Ok(()) => Some(candidate),
        Err(e) => {
            tracing::warn!(path = ?candidate, error = %e, "tool artifact 落盘失败;退化为中间截断");
            None
        }
    }
}

/// 文本低于 rollout 单字段上限，避免恢复时再次截断并丢失溢出路径。
pub const MODEL_TOOL_TEXT_PREVIEW_BYTES: usize = 8 * 1024;
/// 进入模型上下文的单条工具结果字节上限。
pub const MODEL_TOOL_TEXT_LIMIT_BYTES: usize = 12 * 1024;

/// 限制进入模型上下文的工具/异步子代理输出文本，超限则落盘溢出文本并返回头尾定位预览；
/// 图片等非文本块保持原样保留。
pub async fn limit_model_content(
    content: &mut Vec<ContentBlock>,
    workspace: &Path,
    budget: Option<&ResultBudget>,
) {
    if content.is_empty() && budget.is_some_and(|b| b.enabled) {
        content.push(ContentBlock::text(EMPTY_OUTPUT_PLACEHOLDER));
        return;
    }
    let text_parts: Vec<String> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { .. } => None,
            ContentBlock::Text { text } => Some(text.clone()),
            other => Some(serde_json::to_string(other).unwrap_or_default()),
        })
        .collect();
    let text = text_parts.join("\n");
    let budget = budget.filter(|b| b.enabled);
    let limit = budget.map_or(MODEL_TOOL_TEXT_LIMIT_BYTES, |b| {
        b.max_inline_bytes.min(MODEL_TOOL_TEXT_LIMIT_BYTES)
    });
    if text.len() <= limit {
        return;
    }
    let text_bytes = text.len();
    let images = content
        .iter()
        .filter(|block| matches!(block, ContentBlock::Image { .. }))
        .count();
    let preview_chars = budget.map_or(usize::MAX, |b| b.preview_chars);
    let persist = !budget.is_some_and(|b| !b.persist);
    let result = if persist {
        let workspace = workspace.to_path_buf();
        let full_text = text.clone();
        Some(
            tokio::task::spawn_blocking(move || {
                crate::sandbox::write_spill_text(&workspace, &full_text)
            })
            .await,
        )
    } else {
        None
    };
    let status = match result {
        Some(Ok(Ok(path))) => format!(
            "完整文本可用 read 字节分页读取: {}；建议先搜索错误或查看末尾，再从 byte_offset=头部结束偏移 按 next_byte_offset 继续",
            path.display()
        ),
        Some(Ok(Err(error))) => {
            tracing::warn!(%error, "工具输出溢出文件写入失败");
            "完整文本保存失败，无法读回".to_string()
        }
        Some(Err(error)) => {
            tracing::warn!(%error, "工具输出溢出任务失败");
            "完整文本保存失败，无法读回".to_string()
        }
        None => "完整文本保存已禁用，无法读回".to_string(),
    };
    tracing::info!(text_bytes, limit, images, "工具输出模型预算");
    let preview = model_tool_receipt(&text, limit, preview_chars, &status);
    let mut emitted = false;
    *content = content
        .drain(..)
        .filter_map(|block| match block {
            ContentBlock::Image { .. } => Some(block),
            _ if !emitted => {
                emitted = true;
                Some(ContentBlock::text(preview.clone()))
            }
            _ => None,
        })
        .collect();
}

/// 在总预算内生成可定位的头尾预览，偏移始终指向原始 UTF-8 文本。
pub fn model_tool_receipt(text: &str, limit: usize, preview_chars: usize, status: &str) -> String {
    let total = text.len();
    let char_head = preview_chars / 2;
    let char_tail = preview_chars.saturating_sub(char_head);
    let head_chars_end = text.char_indices().nth(char_head).map_or(total, |(i, _)| i);
    let tail_chars_start = text
        .char_indices()
        .rev()
        .nth(char_tail.saturating_sub(1))
        .map_or(0, |(i, _)| i);
    let tail_chars_start = if char_tail == 0 {
        total
    } else {
        tail_chars_start
    };
    let mut allowance = MODEL_TOOL_TEXT_PREVIEW_BYTES.min(limit);
    loop {
        let head_end =
            zhuye_protocol::truncate_str(text, (allowance / 2).min(head_chars_end)).len();
        let mut tail_start = total
            .saturating_sub(allowance - allowance / 2)
            .max(tail_chars_start)
            .max(head_end);
        while tail_start < total && !text.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        let notice = format!(
            "\n[输出已截断，中间省略；总字节数={total}；头部结束偏移={head_end}；尾部起始偏移={tail_start}；{status}]\n"
        );
        let size = head_end + notice.len() + total - tail_start;
        if size <= limit {
            return format!("{}{notice}{}", &text[..head_end], &text[tail_start..]);
        }
        if allowance == 0 {
            return zhuye_protocol::truncate_str("[输出已截断，回执预算不足]", limit).to_owned();
        }
        allowance = allowance.saturating_sub(size - limit);
    }
}

/// 供测试与调用方核对信封形状。
pub fn is_persisted_envelope(text: &str) -> bool {
    text.starts_with(PERSISTED_OUTPUT_OPEN)
}

/// 供测试构造超限输出。
pub fn budget_for_test(max_inline_bytes: usize) -> ResultBudget {
    ResultBudget {
        enabled: true,
        max_inline_bytes,
        preview_chars: 2_000,
        persist: true,
    }
}

/// 供测试引用 Path 类型(避免 unused import 警告)。
#[allow(dead_code)]
fn _path_type_used(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_output(text: &str) -> ToolOutput {
        ToolOutput {
            content: vec![ContentBlock::text(text)],
            is_error: false,
            metadata: serde_json::json!({}),
            elapsed_ms: 1,
        }
    }

    #[test]
    fn 空输出替换为占位符() {
        let mut out = ToolOutput {
            content: vec![],
            is_error: false,
            metadata: serde_json::json!({}),
            elapsed_ms: 1,
        };
        apply(&mut out, "bash", "c1", &ResultBudget::default());
        assert!(
            matches!(
                &out.content[0],
                ContentBlock::Text { text } if text == EMPTY_OUTPUT_PLACEHOLDER
            ),
            "空输出应为占位符: {:?}",
            out.content
        );
    }

    #[test]
    fn 预算内输出原样保留() {
        let mut out = make_output("short");
        apply(&mut out, "bash", "c1", &budget_for_test(1000));
        assert!(
            matches!(&out.content[0], ContentBlock::Text { text } if text == "short"),
            "预算内输出应原样保留: {:?}",
            out.content
        );
        assert!(out.metadata.get("artifact").is_none());
    }

    #[test]
    fn 超限输出落盘并出信封() {
        let big = "x".repeat(5_000);
        let mut out = make_output(&big);
        apply(&mut out, "bash", "call-1", &budget_for_test(1_000));
        assert_eq!(out.content.len(), 1, "文本块应折叠为单个信封");
        let text = match &out.content[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expect text, got {other:?}"),
        };
        assert!(
            is_persisted_envelope(text),
            "应有 persisted-output 信封: {text}"
        );
        assert!(
            text.contains("5000") || text.contains("5000 字符") || text.contains("bytes=\"5000\"")
        );
        assert!(text.contains('…'), "应有省略标记");
        // metadata 标注 artifact 路径(落盘成功时)。
        let artifact = out.metadata.get("artifact").and_then(|v| v.as_str());
        assert!(
            artifact.is_some_and(|p| p.contains("artifacts")),
            "metadata 应含 artifact 路径: {out:?}"
        );
        // 落盘文件真实存在且为全文。
        if let Some(p) = artifact {
            let content = std::fs::read_to_string(p).expect("artifact 可读");
            assert_eq!(content, big, "artifact 应是未截断全文");
        }
    }

    #[test]
    fn 中间截断保留头尾() {
        let long = format!("HEAD{}TAIL", "m".repeat(500));
        let cut = truncate_middle(&long, 50);
        assert!(cut.starts_with("HEAD"));
        assert!(cut.ends_with("TAIL"));
        assert!(cut.contains("中间省略"));
        assert!(cut.chars().count() < 120);
        // 预算内不截断。
        assert_eq!(truncate_middle("short", 50), "short");
    }

    #[test]
    fn 非文本块受保护保留原位() {
        let mut out = ToolOutput {
            content: vec![
                ContentBlock::text("x".repeat(5_000)),
                ContentBlock::Image {
                    mime_type: "image/png".into(),
                    data: "aGk=".into(),
                },
            ],
            is_error: false,
            metadata: serde_json::json!({}),
            elapsed_ms: 1,
        };
        apply(&mut out, "bash", "call-2", &budget_for_test(1_000));
        assert!(
            out.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. })),
            "图像块应原样保留"
        );
        assert!(
            out.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if is_persisted_envelope(text))),
            "文本块应折叠为信封"
        );
    }

    #[test]
    fn duplicate_and_colliding_call_ids_do_not_overwrite_artifacts() {
        let mut o1 = make_output(&"a".repeat(3_000));
        let mut o2 = make_output(&"b".repeat(3_000));
        let mut o3 = make_output(&"c".repeat(3_000));
        let budget = budget_for_test(1_000);
        apply(&mut o1, "bash", "a/b", &budget);
        apply(&mut o2, "bash", "a/b", &budget);
        apply(&mut o3, "bash", "a:b", &budget);

        let p1 = o1.metadata["artifact"].as_str().unwrap();
        let p2 = o2.metadata["artifact"].as_str().unwrap();
        let p3 = o3.metadata["artifact"].as_str().unwrap();
        assert_ne!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p2, p3);
        assert_eq!(std::fs::read_to_string(p1).unwrap(), "a".repeat(3_000));
        assert_eq!(std::fs::read_to_string(p2).unwrap(), "b".repeat(3_000));
        assert_eq!(std::fs::read_to_string(p3).unwrap(), "c".repeat(3_000));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn model_output_spills_text_and_preserves_images() {
        let workspace = tempfile::tempdir().unwrap();
        let original = "中文".repeat(4000);
        let mut content = vec![
            ContentBlock::text(&original),
            ContentBlock::Image {
                data: vec![1, 2, 3],
                mime_type: "image/png".into(),
            },
            ContentBlock::text("末尾"),
        ];
        limit_model_content(&mut content, workspace.path(), None).await;
        let ContentBlock::Text { text: preview } = &content[0] else {
            panic!("缺少文本回执")
        };
        assert!(preview.len() < MODEL_TOOL_TEXT_LIMIT_BYTES);
        assert!(preview.contains("完整文本可用 read 字节分页读取"));
        assert!(matches!(&content[1], ContentBlock::Image { data, .. } if data == &[1, 2, 3]));
        let files: Vec<_> = std::fs::read_dir(workspace.path().join(".zhuye/spill"))
            .unwrap()
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap(),
            format!("{original}\n末尾")
        );
    }

    #[tokio::test]
    #[cfg(not(unix))]
    async fn model_output_without_spill_falls_back_to_failure_notice() {
        let workspace = tempfile::tempdir().unwrap();
        let mut content = vec![
            ContentBlock::text("中文".repeat(4000)),
            ContentBlock::Image {
                data: vec![1, 2, 3],
                mime_type: "image/png".into(),
            },
        ];
        limit_model_content(&mut content, workspace.path(), None).await;
        let ContentBlock::Text { text: preview } = &content[0] else {
            panic!("缺少文本回执")
        };
        assert!(preview.len() < MODEL_TOOL_TEXT_LIMIT_BYTES);
        assert!(preview.contains("完整文本保存失败"));
        assert!(matches!(&content[1], ContentBlock::Image { data, .. } if data == &[1, 2, 3]));
        assert!(!workspace.path().join(".zhuye/spill").exists());
    }

    #[tokio::test]
    async fn configured_budget_without_persistence_preserves_both_ends() {
        let workspace = tempfile::tempdir().unwrap();
        let original = format!("起始{}末尾", "中".repeat(5000));
        let mut content = vec![ContentBlock::text(original)];
        let budget = ResultBudget {
            enabled: true,
            max_inline_bytes: 3000,
            preview_chars: 200,
            persist: false,
        };
        limit_model_content(&mut content, workspace.path(), Some(&budget)).await;
        let ContentBlock::Text { text } = &content[0] else {
            panic!("缺少文本回执")
        };
        assert!(text.starts_with("起始"));
        assert!(text.ends_with("末尾"));
        assert!(text.len() < 3100);
        assert!(!workspace.path().join(".zhuye/spill").exists());
    }

    #[tokio::test]
    async fn failed_spill_reports_loss_without_claiming_readback() {
        let workspace = tempfile::tempdir().unwrap();
        let mut content = vec![ContentBlock::text(format!(
            "开始{}结束",
            "x".repeat(MODEL_TOOL_TEXT_LIMIT_BYTES + 1)
        ))];
        limit_model_content(&mut content, &workspace.path().join("missing"), None).await;
        let ContentBlock::Text { text } = &content[0] else {
            panic!("缺少失败回执")
        };
        assert!(text.contains("完整文本保存失败"));
        assert!(text.contains("开始") && text.contains("结束"));
        assert!(!text.contains("完整文本可用 read 字节分页读取"));
    }

    #[test]
    fn receipt_respects_utf8_offsets_and_tiny_budgets() {
        let input = format!("开头{}结尾", "😀中".repeat(5000));
        let receipt = model_tool_receipt(&input, 800, 100, "可回读");
        assert!(receipt.len() <= 800);
        assert!(receipt.starts_with("开头") && receipt.ends_with("结尾"));
        let value = |name: &str| -> usize {
            receipt
                .split(name)
                .nth(1)
                .unwrap()
                .split('；')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let head = value("头部结束偏移=");
        let tail = value("尾部起始偏移=");
        assert!(input.is_char_boundary(head) && input.is_char_boundary(tail));
        assert!(receipt.starts_with(&input[..head]) && receipt.ends_with(&input[tail..]));
        for limit in 0..200 {
            assert!(model_tool_receipt(&input, limit, 100, "可回读").len() <= limit);
        }
    }
}
