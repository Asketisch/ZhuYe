//! `LspTool` —— 单一 LSP tool 暴露给 LLM。
//!
//! 整个 LSP 集成对 LLM 呈现为一个 tool:`lsp`。`action` 字段决定走哪条
//! LSP method,`file_path` 决定路由到哪个 server(`matching::pick_server_for`)。
//!
//! ## 参数 schema
//!
//! ```json
//! {
//!   "type": "object",
//!   "properties": {
//!     "action":  { "type": "string", "enum": ["definition", "references", "hover"] },  // LSP method 选择
//!     "file_path": { "type": "string" },                  // 目标文件路径
//!     "line":    { "type": "integer", "minimum": 0 },     // 行号(0 起)
//!     "character": { "type": "integer", "minimum": 0 },   // 列号(0 起)
//!     "include_declaration": { "type": "boolean", "default": true },  // references 是否含声明处
//!     "server":  { "type": "string" }                     // 显式指定 server(可省)
//!   },
//!   "required": ["action", "file_path", "line", "character"]  // 这四项必填
//! }
//! ```
//!
//! ## 权限
//!
//! - `required_permission = Prompt`:整个 tool 走 M6 approval gate。Phase A
//!   接受"hover 都要 confirm"的 UX 摩擦;Phase B 引入 per-action permission
//!   table 让只读 action 走 `Auto`。
//! - `is_concurrency_safe = false`:Phase A 保守,Phase B 按 action 切。
//!
//! ## 错误映射
//!
//! - 参数缺失/类型错 → `ToolError::InvalidArgs`
//! - 文件跨 workspace 边界 → `ToolError::PathEscape`
//! - 文件未匹配任何 server → `ToolError::InvalidArgs`
//! - LSP server 出错 / 超时 / 取消 → `ToolError::Execution` / `Timeout` / `Cancelled`
//! - 其他 IO 错 → `ToolError::Io`

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use lsp_types::{Position, Uri};
use serde::Deserialize;
use serde_json::json;
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

use crate::manager::LspConnectionManager;
use crate::protocol::methods::{
    LspAction, invoke_completion_with_cancel, invoke_definition_with_cancel,
    invoke_document_symbol_with_cancel, invoke_hover_with_cancel, invoke_references_with_cancel,
    invoke_signature_help_with_cancel,
};

/// 单一 LSP tool 暴露给 LLM。
///
/// `bootstrap_lsp` 阶段构造一个,挂到 `ToolRegistry::register(ToolSource::Runtime, ...)`。
pub struct LspTool {
    /// manager 句柄。`execute` 路径上查 `manager.get_client(name)` 拿
    /// `Arc<LspClientInner>`,再 `ensure_open` + invoke_*。
    pub manager: Arc<LspConnectionManager>,
}

impl LspTool {
    /// 构造 tool。
    pub fn new(manager: Arc<LspConnectionManager>) -> Self {
        Self { manager }
    }

    /// 把 `file_path`(可能相对或绝对)按 workspace 锚定,跑 sandbox 校验。
    ///
    /// 已存在的部分必须先解析符号链接；不存在的尾部按路径组件规整。
    fn resolve_path(workspace: &std::path::Path, file_path: &str) -> Result<PathBuf, ToolError> {
        let p = std::path::Path::new(file_path);
        let mut abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace.join(p)
        };
        let root = workspace
            .canonicalize()
            .map_err(|e| ToolError::Io(e.to_string()))?;
        let mut ancestor = abs.clone();
        loop {
            match ancestor.canonicalize() {
                Ok(resolved) => {
                    if !resolved.starts_with(&root) {
                        return Err(ToolError::PathEscape { path: abs });
                    }
                    let tail = abs
                        .strip_prefix(&ancestor)
                        .map_err(|e| ToolError::Io(e.to_string()))?;
                    let has_parent = tail
                        .components()
                        .any(|part| part == std::path::Component::ParentDir);
                    let candidate = normalize_path(&resolved.join(tail));
                    if !candidate.starts_with(&root) {
                        return Err(ToolError::PathEscape { path: abs });
                    }
                    if has_parent {
                        // 规整可能暴露新的符号链接，必须重新检查所有已有祖先。
                        abs = candidate;
                        ancestor = abs.clone();
                        continue;
                    }
                    return Ok(candidate);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // 悬空链接可能将来指向外部，不能按普通缺失路径放行。
                    match std::fs::symlink_metadata(&ancestor) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            return Err(ToolError::PathEscape { path: abs });
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(ToolError::Io(error.to_string())),
                    }
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| ToolError::PathEscape { path: abs.clone() })?
                        .to_path_buf();
                }
                Err(error) => return Err(ToolError::Io(error.to_string())),
            }
        }
    }
}

#[async_trait]
impl Tool for LspTool {
    fn name(&self) -> &str {
        "lsp"
    }

    fn description(&self) -> &str {
        "在 file:line:character 位置执行 LSP 查询(`definition` / \
         `references` / `hover` / `document_symbol` / `completion` / \
         `signature_help` / `diagnostics`)。返回 JSON 文本。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["definition", "references", "hover", "document_symbol", "completion", "signature_help", "diagnostics"],
                    "description": "LSP method to invoke"
                },
                "file_path": {
                    "type": "string",
                    "description": "File path relative to workspace (or absolute inside workspace)"
                },
                "line": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "0-indexed line number (ignored by document_symbol / diagnostics)"
                },
                "character": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "0-indexed character (UTF-16 code unit) offset (ignored by document_symbol / diagnostics)"
                },
                "include_declaration": {
                    "type": "boolean",
                    "default": true,
                    "description": "For references action: include the declaration site"
                },
                "server": {
                    "type": "string",
                    "description": "Optional: explicitly pick an LSP server by name (from [lsp_servers.*])"
                }
            },
            "required": ["action", "file_path"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        // Phase B1: 6 个只读 action 全部 concurrency_safe (`LspAction::is_concurrency_safe()`),
        // 不修改工作区状态,允许并发调度。
        true
    }

    fn required_permission(&self) -> PermissionMode {
        // tool-level fallback 仍保留 Prompt(未知/畸形 action 时触发确认),
        // 具体 action 权限定制见下方 `action_permission`。
        PermissionMode::Prompt
    }

    fn action_permission(&self, args: &serde_json::Value) -> PermissionMode {
        // 修复原因/依据:原实现未覆写 action_permission,导致默认回落到 tool-level Prompt,
        // 只读 action (hover/definition/references 等) 也每次弹窗阻塞用户;现按 LspAction 表分派。
        if let Some(raw_action) = args.get("action")
            && let Ok(action) = serde_json::from_value::<LspAction>(raw_action.clone())
        {
            return action.required_permission();
        }
        self.required_permission()
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        // 1. 解析参数。
        let parsed: LspArgs = serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs {
            message: format!("lsp: invalid arguments: {e}"),
        })?;
        // 2. 路径 sandbox。
        let abs = Self::resolve_path(&ctx.workspace_path(), &parsed.file_path)?;
        // 3. 拿 handles + 路由。
        let handles = self.manager.all_handles().await;
        if handles.is_empty() {
            return Err(ToolError::Execution(
                "no LSP servers running; configure [lsp_servers.*] in ~/.zhuye/config.toml"
                    .to_string(),
            ));
        }
        let route = crate::session::matching::pick_server_for(
            &abs,
            &ctx.workspace_path(),
            &handles,
            parsed.server.as_deref(),
        )
        .ok_or_else(|| ToolError::InvalidArgs {
            message: format!("no LSP server registered for {}", parsed.file_path),
        })?;
        // 4. 拿 client + ensure_open。
        let client = self
            .manager
            .get_client(&route.server_name)
            .await
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "lsp server {} disappeared during routing",
                    route.server_name
                ))
            })?;
        let uri = path_to_uri(&abs).map_err(|e| ToolError::InvalidArgs {
            message: format!("lsp: cannot convert path to URI: {e}"),
        })?;
        let pinned = zhuye_tools::sandbox::open_readonly(&abs)
            .map_err(|error| ToolError::Io(error.to_string()))?;
        let file = tokio::fs::File::from_std(
            pinned
                .file
                .try_clone()
                .map_err(|error| ToolError::Io(error.to_string()))?,
        );
        let open_res = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = client.ensure_open_file(file, &uri, &route.language_id) => res,
        };
        open_res.map_err(|e| match e {
            crate::error::LspError::Spawn(io) => ToolError::Io(io.to_string()),
            crate::error::LspError::Cancelled => ToolError::Cancelled,
            other => ToolError::Execution(format!("lsp: ensure_open: {other}")),
        })?;
        // 5. 构造 position + dispatch by action（携带 ctx.cancel 以支持 $/cancelRequest）。
        let position = Position {
            line: parsed.line.unwrap_or(0) as u32,
            character: parsed.character.unwrap_or(0) as u32,
        };
        let result = dispatch_action(
            &self.manager,
            &client,
            parsed.action,
            &uri,
            position,
            parsed.include_declaration,
            &ctx.cancel,
        )
        .await;
        // 统一在动作完成之后统计真实耗时。
        let elapsed_ms = started.elapsed().as_millis() as u64;
        // Windows 必须保持目录句柄到 LSP 请求结束，防止路径被替换。
        drop(pinned);
        // 6. 包成 ToolOutput。
        match result {
            Ok(value) => Ok(ToolOutput {
                content: vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&value)
                        .unwrap_or_else(|_| value.to_string()),
                }],
                is_error: false,
                metadata: json!({
                    "server": route.server_name,
                    "language_id": route.language_id,
                    "action": parsed.action.method_str(),
                    "elapsed_ms": elapsed_ms,
                }),
                elapsed_ms,
            }),
            Err(e) => Err(map_error(e)),
        }
    }
}

// ── args 解析 + dispatch ─────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct LspArgs {
    action: LspAction,
    file_path: String,
    /// 0-indexed 行号；`document_symbol` 不需要 position，可省略。
    #[serde(default)]
    line: Option<u64>,
    /// 0-indexed 字符偏移(UTF-16)；`document_symbol` 可省略。
    #[serde(default)]
    character: Option<u64>,
    #[serde(default = "default_true")]
    include_declaration: bool,
    #[serde(default)]
    server: Option<String>,
}

fn default_true() -> bool {
    true
}

/// 按 `action` 派发到具体 invoke_* 函数。
///
/// 返回 `serde_json::Value` 让 `ToolOutput` 直接吃;LLM 在历史里看到
/// JSON 文本即可(无需再次反序列化)。
async fn dispatch_action(
    manager: &LspConnectionManager,
    client: &Arc<crate::session::client::LspClientInner>,
    action: LspAction,
    uri: &Uri,
    position: Position,
    include_declaration: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<serde_json::Value, crate::error::LspError> {
    match action {
        LspAction::Definition => {
            let resp = invoke_definition_with_cancel(client, uri, position, cancel).await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::References => {
            let resp =
                invoke_references_with_cancel(client, uri, position, include_declaration, cancel)
                    .await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::Hover => {
            let resp = invoke_hover_with_cancel(client, uri, position, cancel).await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::DocumentSymbol => {
            // document_symbol 不需要 position,只跟 uri。
            let resp = invoke_document_symbol_with_cancel(client, uri, cancel).await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::Completion => {
            let resp = invoke_completion_with_cancel(client, uri, position, cancel).await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::SignatureHelp => {
            let resp = invoke_signature_help_with_cancel(client, uri, position, cancel).await?;
            serde_json::to_value(resp).map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
        LspAction::Diagnostics => {
            let diagnostics = manager.diagnostics().get(uri);
            serde_json::to_value(diagnostics)
                .map_err(|e| crate::error::LspError::Call(e.to_string()))
        }
    }
}

fn map_error(e: crate::error::LspError) -> ToolError {
    use crate::error::LspError;
    match e {
        LspError::Timeout { elapsed_ms } => ToolError::Timeout { elapsed_ms },
        LspError::Cancelled => ToolError::Cancelled,
        LspError::Spawn(io) => ToolError::Io(io.to_string()),
        LspError::ServerError { code, message } => {
            ToolError::Execution(format!("lsp server error {code}: {message}"))
        }
        LspError::Call(msg) => ToolError::Execution(format!("lsp: {msg}")),
        LspError::ConfigInvalid(msg) => ToolError::InvalidArgs { message: msg },
        LspError::Path(msg) => ToolError::InvalidArgs { message: msg },
        LspError::Glob(msg) => ToolError::InvalidArgs { message: msg },
        LspError::Initialize(msg) => ToolError::Execution(format!("lsp init: {msg}")),
        LspError::ShutdownTimeout => ToolError::Execution("lsp shutdown timeout".to_string()),
    }
}

// ── matching helper shim ─────────────────────────────────────────────
// `matching::pick_server_for` 接受 `&[LspServerHandle]`,直接从
// `manager.all_handles().await` 拿,无需任何适配层。

// ── path → LSP URI helper ───────────────────────────────────────────

/// 把绝对文件系统路径转 LSP `file://` URI。`lsp_types::Uri` 0.97 不提供
/// `from_file_path` helper(被 deprecated / 移除),这里用 `url::Url` 中转。
fn path_to_uri(path: &std::path::Path) -> Result<Uri, String> {
    use std::str::FromStr;
    let url = url::Url::from_file_path(path)
        .map_err(|()| "file:// conversion failed (path not absolute or unsupported)".to_string())?;
    Uri::from_str(url.as_str()).map_err(|e| format!("uri parse: {e}"))
}

/// 解析 `..` 路径组件,返回等价但已规整的路径。
///
/// `Path::components` 返回 `Component::ParentDir` 表示 `..`,我们
/// 在栈上模拟"前一个 normal 组件"——遇到 `..` 时弹栈;最后重建。
/// 不解析符号链接；调用前必须先验证已有祖先的真实路径。
fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    // 用字符串拼接而非 PathBuf::push 重建:Windows 上对 "C:"(盘符前缀、
    // 无根)push 相对组件是**盘符相对语义**,不补分隔符,会得到
    // "C:Users\..." 这样的路径,与 workspace 的组件序列失配。
    let mut prefix = std::ffi::OsString::new();
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut absolute = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => prefix = p.as_os_str().to_os_string(),
            Component::RootDir => absolute = true,
            Component::CurDir => {}
            Component::ParentDir => {
                // 如果栈顶是 normal 组件就弹出;否则保留 `..`。
                if parts.last().is_some_and(|part| part != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..".into());
                }
            }
            Component::Normal(s) => parts.push(s.to_os_string()),
        }
    }
    let sep = std::path::MAIN_SEPARATOR.to_string();
    let mut out = std::ffi::OsString::new();
    out.push(prefix);
    if absolute {
        out.push(std::path::MAIN_SEPARATOR.to_string());
    }
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(sep.clone());
        }
        out.push(part);
    }
    PathBuf::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn normalize_preserves_unmatched_parent_components() {
        assert_eq!(
            normalize_path(std::path::Path::new("../../file.rs")),
            std::path::Path::new("../../file.rs")
        );
        assert_eq!(
            normalize_path(std::path::Path::new("../dir/../file.rs")),
            std::path::Path::new("../file.rs")
        );
    }

    #[test]
    fn resolve_path_absolute_outside_workspace_errors() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        let outside = std::env::temp_dir().join("zhuye-lsp-outside-test");
        // 即使文件不存在,resolve_path 仍要走 sandbox。
        let r = LspTool::resolve_path(ws, outside.to_str().unwrap());
        assert!(matches!(r, Err(ToolError::PathEscape { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_and_missing_files_under_outside_symlink() {
        use std::os::unix::fs::symlink;
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "secret").unwrap();
        symlink(outside.path(), workspace.path().join("link")).unwrap();
        for path in [
            "link/secret.rs",
            "link/missing.rs",
            "absent/../link/secret.rs",
        ] {
            assert!(
                matches!(
                    LspTool::resolve_path(workspace.path(), path),
                    Err(ToolError::PathEscape { .. })
                ),
                "outside symlink accepted: {path}"
            );
        }
        symlink(
            outside.path().join("not-created"),
            workspace.path().join("dangling"),
        )
        .unwrap();
        assert!(matches!(
            LspTool::resolve_path(workspace.path(), "dangling/file.rs"),
            Err(ToolError::PathEscape { .. })
        ));
        assert!(matches!(
            LspTool::resolve_path(workspace.path(), "absent/../dangling/file.rs"),
            Err(ToolError::PathEscape { .. })
        ));
        std::fs::create_dir(workspace.path().join("inside")).unwrap();
        symlink(
            workspace.path().join("inside"),
            workspace.path().join("local"),
        )
        .unwrap();
        let local = LspTool::resolve_path(workspace.path(), "local/missing.rs").unwrap();
        assert_eq!(
            local,
            workspace
                .path()
                .canonicalize()
                .unwrap()
                .join("inside/missing.rs")
        );
        assert_eq!(
            LspTool::resolve_path(workspace.path(), "absent/../local/missing.rs").unwrap(),
            local
        );
    }

    #[test]
    fn resolve_path_relative_joins_workspace() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        let r = LspTool::resolve_path(ws, "src/main.rs").unwrap();
        assert_eq!(r, ws.canonicalize().unwrap().join("src/main.rs"));
    }

    #[test]
    fn parameters_schema_has_required_fields() {
        let mgr = Arc::new(LspConnectionManager::new(tokio::sync::mpsc::channel(1).0));
        let tool = LspTool::new(mgr);
        let s = tool.parameters_schema();
        let required = s["required"].as_array().expect("required array");
        let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        // Phase B1:`line` / `character` 改成 optional,`document_symbol` 不需要 position。
        assert!(names.contains(&"action"));
        assert!(names.contains(&"file_path"));
        assert!(
            !names.contains(&"line"),
            "line should be optional in Phase B1 (document_symbol doesn't need it)"
        );
        assert!(
            !names.contains(&"character"),
            "character should be optional in Phase B1 (document_symbol doesn't need it)"
        );
        // action enum 锁定到 7 个 method。
        let en = s["properties"]["action"]["enum"].as_array().unwrap();
        let enums: Vec<&str> = en.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(
            enums,
            vec![
                "definition",
                "references",
                "hover",
                "document_symbol",
                "completion",
                "signature_help",
                "diagnostics"
            ]
        );
    }

    #[test]
    fn tool_name_and_description_static() {
        let mgr = Arc::new(LspConnectionManager::new(tokio::sync::mpsc::channel(1).0));
        let tool = LspTool::new(mgr);
        assert_eq!(tool.name(), "lsp");
        assert!(tool.description().contains("definition"));
    }

    #[test]
    fn requires_prompt_fallback_and_auto_for_readonly_actions() {
        let mgr = Arc::new(LspConnectionManager::new(tokio::sync::mpsc::channel(1).0));
        let tool = LspTool::new(mgr);
        assert_eq!(tool.required_permission(), PermissionMode::Prompt);
        assert!(tool.is_concurrency_safe());
        for action in [
            "definition",
            "references",
            "hover",
            "document_symbol",
            "completion",
            "signature_help",
            "diagnostics",
        ] {
            assert_eq!(
                tool.action_permission(&json!({"action": action, "file_path": "a.rs"})),
                PermissionMode::Auto,
                "{action} 应走 Auto"
            );
        }
        assert_eq!(
            tool.action_permission(&json!({"action": "unknown", "file_path": "a.rs"})),
            PermissionMode::Prompt
        );
    }

    #[test]
    fn path_in_workspace_passes_sandbox() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        let r = LspTool::resolve_path(ws, ".").unwrap();
        // `.` 解析后等于 ws canonicalize
        let _ = r; // 任意值,只要不 Err
    }

    #[test]
    #[allow(non_snake_case)]
    fn path_dotdot_traversal_caught() {
        // `../foo` 应被 sandbox 拦下。
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        let r = LspTool::resolve_path(ws, "../etc/passwd");
        assert!(matches!(r, Err(ToolError::PathEscape { .. })), "got: {r:?}");
    }

    #[tokio::test]
    async fn lsp_diagnostics_action_reads_cached_diagnostics() {
        use crate::config::{CompiledFilePattern, LspServerConfig};
        use lsp_types::{Diagnostic, DiagnosticSeverity, Range};
        use std::collections::HashMap;
        use std::time::Duration;

        let script = r#"
import json, sys
while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    req = json.loads(sys.stdin.buffer.read(n).decode("utf-8"))
    if "id" in req:
        res = {"capabilities": {}} if req.get("method") == "initialize" else None
        resp = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}).encode("utf-8")
        sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode("ascii") + resp)
        sys.stdout.buffer.flush()
        if req.get("method") == "shutdown":
            break
"#;
        let ws = TempDir::new().unwrap();
        let file = ws.path().join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let abs = file.canonicalize().unwrap();
        let uri = path_to_uri(&abs).unwrap();

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mgr = Arc::new(LspConnectionManager::new(tx));
        mgr.start_server(LspServerConfig {
            name: "diag-mock".into(),
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();

        mgr.diagnostics().set(
            uri,
            vec![Diagnostic {
                range: Range::new(Position::new(0, 3), Position::new(0, 7)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: "unused test warning".into(),
                ..Default::default()
            }],
        );

        let tool = LspTool::new(Arc::clone(&mgr));
        let ctx = ToolContext::default();
        *ctx.workspace.write() = ws.path().to_path_buf();
        let out = tool
            .execute(
                ctx,
                json!({
                    "action": "diagnostics",
                    "file_path": "main.rs",
                }),
            )
            .await
            .expect("diagnostics 动作应成功");
        assert!(!out.is_error);
        let text = match &out.content[0] {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("expected Text output, got {other:?}"),
        };
        assert!(text.contains("unused test warning"), "got: {text}");
        mgr.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lsp_tool_execute_respects_cancel_and_sends_dollar_cancel_request() {
        use crate::config::{CompiledFilePattern, LspServerConfig};
        use std::collections::HashMap;
        use std::time::Duration;

        let ws = TempDir::new().unwrap();
        let file = ws.path().join("hang.rs");
        std::fs::write(&file, "fn hang() {}\n").unwrap();
        let log_file = ws.path().join("methods.log");

        // 应答 initialize 后对 hover 挂起，并记录后续收到的通知（含 $/cancelRequest）。
        let script = r#"
import json, sys
log_path = sys.argv[1]
while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    req = json.loads(sys.stdin.buffer.read(n).decode("utf-8"))
    with open(log_path, "a") as f:
        f.write(req.get("method", "") + "\n")
    if req.get("method") == "initialize" and "id" in req:
        resp = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"capabilities": {"hoverProvider": True}}}).encode("utf-8")
        sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode("ascii") + resp)
        sys.stdout.buffer.flush()
    elif req.get("method") == "shutdown" and "id" in req:
        resp = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": None}).encode("utf-8")
        sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode("ascii") + resp)
        sys.stdout.buffer.flush()
        break
"#;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mgr = Arc::new(LspConnectionManager::new(tx));
        mgr.start_server(LspServerConfig {
            name: "cancel-mock".into(),
            command: "python3".into(),
            args: vec![
                "-u".into(),
                "-c".into(),
                script.into(),
                log_file.display().to_string(),
            ],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(2),
        })
        .await
        .unwrap();

        let tool = LspTool::new(Arc::clone(&mgr));
        let ctx = ToolContext::default();
        *ctx.workspace.write() = ws.path().to_path_buf();
        let cancel_trigger = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_trigger.cancel();
        });

        let err = tool
            .execute(
                ctx,
                json!({
                    "action": "hover",
                    "file_path": "hang.rs",
                    "line": 0,
                    "character": 3,
                }),
            )
            .await
            .expect_err("取消后必须返回 Cancelled 而非 Timeout");
        assert!(matches!(err, ToolError::Cancelled), "got: {err:?}");

        tokio::time::sleep(Duration::from_millis(80)).await;
        let log = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            log.lines().any(|l| l == "$/cancelRequest"),
            "取消请求后必须向 LSP server 发送 $/cancelRequest，实际记录: {log:?}"
        );
        mgr.shutdown().await;
    }
}
