//! `read` —— 读取文本文件(带行号、二进制检测与截断)。
//!
//! 详见 `docs/specs/tools-and-hooks.md §2.2`。

use std::io::{Read, Seek, SeekFrom};

use async_trait::async_trait;
use serde_json::Value;

use crate::sandbox::{open_readonly, resolve_readable_path};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

/// 二进制检测嗅探字节上限。
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// 行数软上限(超出后做摘要截断)。
const TRUNCATION_THRESHOLD: usize = 2000;
const TRUNCATION_HEAD: usize = 1000;
const TRUNCATION_TAIL: usize = 1000;

/// 0.9:`offset` / `limit` 的 schema 上界与运行时钳制值。
///
/// 取 `usize::MAX / 2` 而非 `usize::MAX`:这样 `offset + limit` 即使在
/// 钳制被绕过的情况下也**不可能**回绕(两个都 ≤ MAX/2,和 ≤ MAX),
/// 从数值上消除 slice 越界的可能。
const MAX_LINE_INDEX: usize = usize::MAX / 2;

/// 0.9:读入内存前的文件大小上限。
///
/// 原实现 `fs::read_to_string` 无上限,而 `TRUNCATION_THRESHOLD` 只限制
/// "显示多少行"、不限制"读入多少字节" —— 一个 10GB 文本文件会直接把
/// 进程 OOM。超过上限时给出可操作错误(引导用 grep + offset 分段)。
const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
/// 字节分页上限小于模型输出预算，单行大文件也可逐段读回。
const MAX_BYTE_PAGE: u64 = 4096;

fn read_bounded(reader: &mut impl Read, limit: u64) -> Result<Vec<u8>, ToolError> {
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ToolError::InvalidArgs {
            message: format!(
                "文件过大(超过 {limit} 字节上限):请用 grep 定位,再用 offset/limit 分段读"
            ),
        });
    }
    Ok(bytes)
}

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        zhuye_prompt::copy("tool.read")
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path relative to workspace, or absolute path under workspace."},
                // 0.9:schema 补 `maximum`。原实现只有 `minimum: 0`,模型传
                // `limit: 18446744073709551615` 时 `offset + limit` 在
                // release 下回绕 → `start > end` → slice 索引 panic。
                "offset": {"type": "integer", "minimum": 0, "maximum": MAX_LINE_INDEX, "description": "Start line (0-indexed)"},
                "limit": {"type": "integer", "minimum": 0, "maximum": MAX_LINE_INDEX, "description": "Max lines to read"},
                "byte_offset": {"type": "integer", "minimum": 0, "description": "UTF-8 byte offset for byte pagination"},
                "byte_limit": {"type": "integer", "minimum": 4, "maximum": MAX_BYTE_PAGE, "description": "Maximum bytes per byte page"}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path_str =
            args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "missing 'path'".into(),
                })?;
        // 0.9:上限钳制 + `checked_add`。原实现是 `offset + l` 裸加,
        // release 下回绕成 0,而 `start = offset.min(total)` 仍是 offset
        // → `lines[offset..0]` 直接 panic("slice index starts at .. but
        // ends at ..")。debug 下则在加法处就 overflow panic。
        let offset: usize = args
            .get("offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(MAX_LINE_INDEX as u64) as usize;
        let limit: Option<usize> = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n.min(MAX_LINE_INDEX as u64)) as usize);

        let path = std::path::Path::new(path_str);
        let abs = resolve_readable_path(&ctx.workspace_path(), path)?;
        let doc_kind = crate::builtins::fs::doc_extract::DocKind::from_extension(
            abs.extension().and_then(|e| e.to_str()),
        );

        let mut pinned = open_readonly(&abs)?;
        let f = &mut pinned.file;
        // 仅在普通文本行读路径（未传 byte_offset / byte_limit）识别 `.docx`/`.xlsx`/`.pdf` 并提取正文，
        // 拦截应在二进制 `\0` 嗅探之前，避免将合法文档误判为 `binary file detected`。
        if let Some(kind) = doc_kind
            && args.get("byte_offset").is_none()
            && args.get("byte_limit").is_none()
        {
            let meta = f.metadata()?;
            if meta.len() > MAX_READ_BYTES {
                return Err(ToolError::InvalidArgs {
                    message: format!(
                        "文档过大({} 字节 > {} 字节上限):无法一次性读取",
                        meta.len(),
                        MAX_READ_BYTES
                    ),
                });
            }
            let bytes = read_bounded(f, MAX_READ_BYTES)?;
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            let extracted = crate::builtins::fs::doc_extract::extract_document_text(&bytes, kind)
                .map_err(|e| {
                ToolError::Io(format!("read {} {}: {e}", kind.as_str(), path_str))
            })?;
            return Ok(format_sliced_text_output(
                &extracted,
                offset,
                limit,
                &abs,
                path_str,
                mtime_ms,
                Some(kind.as_str()),
            ));
        }

        // 二进制嗅探。
        let mut sniff = vec![0u8; BINARY_SNIFF_BYTES];
        let n = f.read(&mut sniff)?;
        if sniff[..n].contains(&0u8)
            && args.get("byte_offset").is_none()
            && args.get("byte_limit").is_none()
        {
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(
                    "binary file detected; use grep for binary content",
                )],
                is_error: true,
                metadata: serde_json::json!({"path": path_str, "binary": true}),
                elapsed_ms: 0,
            });
        }
        if args.get("byte_offset").is_some() || args.get("byte_limit").is_some() {
            if args.get("offset").is_some() || args.get("limit").is_some() {
                return Err(ToolError::InvalidArgs {
                    message: "byte_offset/byte_limit 与行分页不能同时使用".into(),
                });
            }
            let start = args.get("byte_offset").and_then(Value::as_u64).unwrap_or(0);
            let page_size = args
                .get("byte_limit")
                .and_then(Value::as_u64)
                .unwrap_or(MAX_BYTE_PAGE);
            if !(4..=MAX_BYTE_PAGE).contains(&page_size) {
                return Err(ToolError::InvalidArgs {
                    message: format!("byte_limit 必须在 4 到 {MAX_BYTE_PAGE} 之间"),
                });
            }
            let total = f.metadata()?.len();
            if start > total {
                return Err(ToolError::InvalidArgs {
                    message: "byte_offset 超过文件长度".into(),
                });
            }
            f.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            (&mut *f).take(page_size).read_to_end(&mut bytes)?;
            let valid = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                Err(e) => {
                    return Err(ToolError::InvalidArgs {
                        message: format!("字节偏移不在 UTF-8 字符边界或文件不是 UTF-8: {e}"),
                    });
                }
            };
            if !bytes.is_empty() && valid == 0 {
                return Err(ToolError::InvalidArgs {
                    message: "字节偏移不在 UTF-8 字符边界或文件末尾是不完整字符".into(),
                });
            }
            let text =
                std::str::from_utf8(&bytes[..valid]).map_err(|e| ToolError::Io(e.to_string()))?;
            let next = start.saturating_add(valid as u64).min(total);
            // 字节分页也必须传递读时 mtime，供后续写入检测外部修改。
            let mtime_ms = f
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            return Ok(ToolOutput {
                content: vec![zhuye_protocol::ContentBlock::text(format!(
                    "{text}\n[字节分页: next_byte_offset={next}, total_bytes={total}, has_more={}]",
                    next < total
                ))],
                is_error: false,
                metadata: serde_json::json!({"path": abs.to_string_lossy(), "mtime_ms": mtime_ms, "byte_offset": start, "next_byte_offset": next, "total_bytes": total, "has_more": next < total}),
                elapsed_ms: 0,
            });
        }
        // 0.9:读入前先查文件大小,避免把超大文件整体读进内存。
        // 原来的 `fs::read_to_string` 无上限,一个 10GB 文本文件直接 OOM;
        // 而 TRUNCATION_THRESHOLD(2000 行)限制的是"显示",不是"读入"。
        let meta = f.metadata()?;
        if meta.len() > MAX_READ_BYTES {
            return Err(ToolError::InvalidArgs {
                message: format!(
                    "文件过大({} 字节 > {} 字节上限):请用 grep 定位,再用 offset/limit 分段读",
                    meta.len(),
                    MAX_READ_BYTES
                ),
            });
        }

        f.seek(SeekFrom::Start(0))?;
        let bytes = read_bounded(f, MAX_READ_BYTES)?;
        let mtime_ms = f
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        let raw =
            String::from_utf8(bytes).map_err(|e| ToolError::Io(format!("read {path_str}: {e}")))?;
        Ok(format_sliced_text_output(
            &raw, offset, limit, &abs, path_str, mtime_ms, None,
        ))
    }
}

/// 将纯文本或文档提取后的正文统一按行切片、带行号格式化并在超长时折叠中间部分。
fn format_sliced_text_output(
    raw: &str,
    offset: usize,
    limit: Option<usize>,
    abs: &std::path::Path,
    path_str: &str,
    mtime_ms: Option<u64>,
    doc_kind: Option<&str>,
) -> ToolOutput {
    let lines: Vec<&str> = raw.lines().collect();
    let total = lines.len();
    // 0.9:`checked_add` 双保险 —— 即使上面的钳制被绕过也不会回绕。
    let end = match limit {
        Some(l) => offset.checked_add(l).unwrap_or(total).min(total),
        None => total,
    };
    let slice: Vec<&str> = lines[offset.min(total)..end].to_vec();
    let body = if slice.len() > TRUNCATION_THRESHOLD {
        let head = &slice[..TRUNCATION_HEAD];
        let tail = &slice[slice.len() - TRUNCATION_TAIL..];
        let omitted = slice.len() - TRUNCATION_HEAD - TRUNCATION_TAIL;
        let mut s = String::new();
        for (i, l) in head.iter().enumerate() {
            s.push_str(&format!("{:>6}\t{}\n", offset + i + 1, l));
        }
        s.push_str(&format!("\n[... {omitted} lines omitted ...]\n\n"));
        for (i, l) in tail.iter().enumerate() {
            s.push_str(&format!(
                "{:>6}\t{}\n",
                offset + head.len() + omitted + i + 1,
                l
            ));
        }
        s
    } else {
        let mut s = String::new();
        for (i, l) in slice.iter().enumerate() {
            s.push_str(&format!("{:>6}\t{}\n", offset + i + 1, l));
        }
        s
    };
    let mut metadata = serde_json::json!({
        "path": abs.to_string_lossy(),
        "path_str": path_str,
        "mtime_ms": mtime_ms,
        "total_lines": total,
        "shown_lines": slice.len(),
        "truncated": slice.len() > TRUNCATION_THRESHOLD,
    });
    if let Some(kind) = doc_kind {
        metadata["doc_kind"] = serde_json::json!(kind);
    }
    ToolOutput {
        content: vec![zhuye_protocol::ContentBlock::text(body)],
        is_error: false,
        metadata,
        elapsed_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn bounded_read_rejects_growth_past_the_limit() {
        let mut over_limit = std::io::repeat(b'x').take(9);
        assert!(matches!(
            read_bounded(&mut over_limit, 8),
            Err(ToolError::InvalidArgs { .. })
        ));
        let mut at_limit = std::io::repeat(b'x').take(8);
        assert_eq!(read_bounded(&mut at_limit, 8).unwrap(), b"xxxxxxxx");
    }

    fn make_ctx(workspace: &std::path::Path) -> ToolContext {
        ToolContext::for_workspace(workspace)
    }

    fn tmp_workspace() -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zhuye_read_test_{}_{}", std::process::id(), n));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).ok();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn byte_pagination_reads_beyond_standard_size_limit() {
        use std::io::Write;
        let ws = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(ws.path().join("large.txt")).unwrap();
        file.set_len(MAX_READ_BYTES + 4).unwrap();
        file.seek(SeekFrom::Start(MAX_READ_BYTES + 1)).unwrap();
        file.write_all("尾".as_bytes()).unwrap();
        let out = ReadTool.execute(make_ctx(ws.path()), serde_json::json!({"path":"large.txt", "byte_offset":MAX_READ_BYTES + 1, "byte_limit":4})).await.unwrap();
        assert!(!out.is_error);
        assert_eq!(out.metadata["next_byte_offset"], MAX_READ_BYTES + 4);
        assert!(out.metadata["mtime_ms"].as_u64().is_some());
        assert_eq!(out.metadata["has_more"], false);
        assert!(
            matches!(&out.content[0], zhuye_protocol::ContentBlock::Text { text } if text.starts_with("尾\n"))
        );
    }

    #[tokio::test]
    async fn byte_pagination_rejects_non_boundary_and_mixed_modes() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("a.txt"), "中").unwrap();
        for args in [
            serde_json::json!({"path":"a.txt", "byte_offset":1}),
            serde_json::json!({"path":"a.txt", "byte_offset":0, "offset":0}),
        ] {
            assert!(matches!(
                ReadTool.execute(make_ctx(ws.path()), args).await,
                Err(ToolError::InvalidArgs { .. })
            ));
        }
    }

    #[tokio::test]
    async fn reads_text_file_with_line_numbers() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "alpha\nbeta\ngamma").unwrap();
        let t = ReadTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"path": "a.txt"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("alpha"));
                assert!(text.contains("beta"));
                assert!(text.contains("gamma"));
                // 行号从 1 开始(1-indexed)
                assert!(text.contains("     1\t"));
                assert!(text.contains("     2\t"));
                assert!(text.contains("     3\t"));
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn detects_binary_file() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("b.bin"), [0u8, 1, 2, 3]).unwrap();
        let t = ReadTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"path": "b.bin"}))
            .await
            .unwrap();
        assert!(out.is_error);
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("binary"))
            }
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn reads_path_outside_workspace() {
        // workspace-write 口径:读全盘放行(编译/分析需读系统文件),
        // 只拒凭证路径。探针用各平台必有的系统 hosts 文件(Windows
        // 没有 /etc,CI 实证 unwrap panic)。
        let hosts = if cfg!(windows) {
            std::path::PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")
        } else {
            std::path::PathBuf::from("/etc/hosts")
        };
        let ws = tmp_workspace();
        let t = ReadTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": hosts.to_string_lossy()}),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
    }

    #[tokio::test]
    async fn rejects_credential_path() {
        let ws = tmp_workspace();
        let ssh_dir = std::env::var("HOME")
            .map(std::path::PathBuf::from)
            .ok()
            .filter(|home| home.join(".ssh").is_dir());
        let Some(ssh_dir) = ssh_dir else {
            // 无 ~/.ssh 的环境跳过(极少见)。
            return;
        };
        let err = ReadTool
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": ssh_dir.join(".ssh").to_string_lossy()}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::PermissionDenied { .. }),
            "凭证路径必须拒绝: {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_missing_path_arg() {
        let ws = tmp_workspace();
        let t = ReadTool;
        let err = t
            .execute(make_ctx(&ws), serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs { .. }));
    }

    #[tokio::test]
    async fn respects_offset_and_limit() {
        let ws = tmp_workspace();
        let body: String = (0..100)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(ws.join("big.txt"), &body).unwrap();
        let t = ReadTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "big.txt", "offset": 10, "limit": 5}),
            )
            .await
            .unwrap();
        match &out.content[0] {
            zhuye_protocol::ContentBlock::Text { text } => {
                assert!(text.contains("line10"));
                assert!(text.contains("line14"));
                assert!(!text.contains("line15"));
            }
            _ => panic!("expected text"),
        }
    }

    /// Phase 4:成功 read 在 metadata 暴露 `path`(canonical 绝对路径)
    /// 与 `mtime_ms`,供 `ReadBeforeEditHook` 的 PostToolUse 标记。
    #[tokio::test]
    async fn metadata_exposes_canonical_path_and_mtime() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "x").unwrap();
        let t = ReadTool;
        let out = t
            .execute(make_ctx(&ws), serde_json::json!({"path": "a.txt"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        let path_val = out
            .metadata
            .get("path")
            .and_then(|v| v.as_str())
            .expect("metadata.path present");
        // canonical 应是绝对路径,不是 "a.txt"。
        assert!(
            std::path::Path::new(path_val).is_absolute(),
            "metadata.path 应是 canonical 绝对路径,got {path_val:?}"
        );
        assert!(
            path_val.ends_with("a.txt"),
            "metadata.path 应以 a.txt 结尾,got {path_val:?}"
        );
        let mtime_ms = out
            .metadata
            .get("mtime_ms")
            .and_then(|v| v.as_u64())
            .expect("metadata.mtime_ms present");
        // mtime_ms 应该是合理的 epoch 时间戳(> 1.7e12 即 2024+)
        assert!(mtime_ms > 1_700_000_000_000, "got {mtime_ms}");
    }
    // ── 0.9 回归:offset/limit 溢出 ─────────────────────────────────

    /// 回归(0.9):`limit` 极大时不得 panic。
    /// 修复前 `offset + l` 在 release 下回绕成 0,而
    /// `start = offset.min(total)` 仍是 offset → `lines[offset..0]`
    /// 触发 "slice index starts at .. but ends at .." panic。
    #[tokio::test]
    async fn huge_limit_does_not_panic() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "l1\nl2\nl3\n").unwrap();
        let t = ReadTool;
        for limit in [u64::MAX, usize::MAX as u64, 1 << 63] {
            let out = t
                .execute(
                    make_ctx(&ws),
                    serde_json::json!({"path": "a.txt", "offset": 1, "limit": limit}),
                )
                .await
                .unwrap();
            assert!(!out.is_error, "limit={limit} 应正常返回");
        }
    }

    /// 回归(0.9):`offset` 极大时同样不得 panic(超出总行数 → 空结果)。
    #[tokio::test]
    async fn huge_offset_does_not_panic() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "l1\nl2\n").unwrap();
        let t = ReadTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "a.txt", "offset": u64::MAX, "limit": 10}),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
    }

    /// 回归(0.9):offset + limit 同时极大(回绕的最坏组合)。
    #[tokio::test]
    async fn huge_offset_and_limit_together_does_not_panic() {
        let ws = tmp_workspace();
        std::fs::write(ws.join("a.txt"), "l1\n").unwrap();
        let t = ReadTool;
        let out = t
            .execute(
                make_ctx(&ws),
                serde_json::json!({"path": "a.txt", "offset": u64::MAX, "limit": u64::MAX}),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
    }

    /// 回归:schema 必须声明 `maximum`,否则弱模型不知道有上界。
    #[test]
    fn schema_declares_upper_bounds() {
        let t = ReadTool;
        let schema = t.parameters_schema();
        for k in ["offset", "limit"] {
            let max = schema["properties"][k]["maximum"].as_u64();
            assert!(max.is_some(), "{k} 必须声明 maximum");
            assert_eq!(max, Some((MAX_LINE_INDEX) as u64));
        }
    }

    #[tokio::test]
    async fn read_tool_extracts_pdf_even_when_file_contains_nul_bytes() {
        let ws = tmp_workspace();
        // 含压缩或 \0 字节的 PDF：必须在 binary sniff 前被 doc_extract 拦截并提取正文。
        let pdf_bytes = b"%PDF-1.4\n% \x00binary-marker\n1 0 obj\n<< /Length 25 >>\nstream\nBT (Doc Extract OK) Tj ET\nendstream\nendobj\n%%EOF";
        std::fs::write(ws.join("report.pdf"), pdf_bytes).unwrap();
        let out = ReadTool
            .execute(make_ctx(&ws), serde_json::json!({"path": "report.pdf"}))
            .await
            .unwrap();
        assert!(!out.is_error, "PDF 不应误判为 binary 错误");
        assert_eq!(out.metadata["doc_kind"], "pdf");
        assert!(
            matches!(&out.content[0], zhuye_protocol::ContentBlock::Text { text } if text.contains("Doc Extract OK")),
            "{:?}",
            out.content
        );
    }
}
