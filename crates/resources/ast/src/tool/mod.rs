//! `AstTool` — 单一 AST tool 暴露给 LLM。
//!
//! 整个 tree-sitter 集成对 LLM 呈现为一个 tool:`ast`。`action` 字段
//! 决定走哪条路径(`list_languages` / `search` / `replace` /
//! `rename_symbol`),`path` / `pattern` / `replacement` 等参数按 action
//! 取用。4 个 action 均已实装:`list_languages` / `search` 只读;
//! `replace` / `rename_symbol` 写盘前经 approval gate 确认。
//!
//! ## 参数 schema
//!
//! ```json
//! {
//!   "type": "object",
//!   "properties": {
//!     "action": { "type": "string", "enum": ["list_languages", "search",
//!                                              "replace", "rename_symbol"] },
//!     "path":   { "type": "string" },                 // search / replace / rename_symbol 用;text: 模式作搜索根(可省)
//!     "pattern":{ "type": "string" },                 // search / replace 用
//!     "replacement": { "type": "string" },            // replace 的替换文本
//!     "from":   { "type": "string" },                 // rename_symbol 的原符号名
//!     "to":     { "type": "string" },                 // rename_symbol 的新符号名
//!     "include":   { "type": "string" },              // text 模式的 include glob
//!     "max_results": { "type": "integer", "minimum": 0 } // text 模式的截断上限
//!   },
//!   "required": ["action"],                           // 仅 action 必填
//!   "additionalProperties": false                     // 禁止多余字段
//! }
//! ```
//!
//! ## 权限 (v1.0.0-rc1+)
//!
//! - `required_permission = Auto`(tool 级别兜底)。
//! - `action_permission(&args)` 按 action 路由:`replace` / `rename_symbol`
//!   返回 `Prompt` 走 `ApprovalGate`;`list_languages` / `search` 返回 `Auto`。
//! - `is_concurrency_safe = false` —— 保守值;只读工具后续可切 true。
//!
//! ## 搜索 action
//!
//! - `kind:<node>` / `regex:<re>` —— 走 `LanguageGrid::parse` + tree-sitter 遍历。
//!   `path` 必填(单文件),`pattern` 必填;`include` / `max_results` 仅对 `text:` 生效。
//! - `text:<literal>` —— 走 `ignore::WalkBuilder`,`path` 是搜索根目录(可省,
//!   默认 workspace 根)。返回 `path:line:text` 行格式(对齐 `grep` builtin)。
//!
//! ## 替换 / 重命名符号
//!
//! - `replace` / `rename_symbol` 是变更操作,经 `Tool::action_permission` 切
//!   `Prompt`(走 `ApprovalGate`);`execute` 内在写盘前再经 `ctx.approval`
//!   ask(`RiskLevel::High`),Deny 返回 `is_error: true` 的输出而不抛 `Err`。
//!
//! ## 错误映射
//!
//! - 未知 `action` → `ToolError::InvalidArgs`(serde 反序列化失败)
//! - `search` 路径上 `path` / `pattern` 缺失 → `ToolError::InvalidArgs`
//! - 后缀无 grammar / 解析失败 → `ToolError::InvalidArgs`(转 `AstError`)
//! - 读文件 IO 错 → `ToolError::Io`
//! - 写文件 IO 错 → `ToolError::Io`

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use zhuye_protocol::{ContentBlock, PermissionMode, RiskLevel, ToolError, ToolOutput};
use zhuye_tools::Tool;

use crate::action::AstAction;
use crate::edit::{self};
use crate::grid::{AstError, LanguageGrid};
use crate::matcher::{self, CompiledPattern};

/// AST tool 实例。
///
/// `bootstrap_ast`(`exec::bootstrap_ast` 类似 `bootstrap_lsp`)
/// 构造一个 `LanguageGrid::with_defaults()` 包成 `Arc`,挂到
/// `ToolRegistry::register(Builtin, ...)`(`zhuye-tui` / `exec`
/// / `zhuye` facade 三处注册)。`grid` 是 `Arc<LanguageGrid>`,
/// 进程内全局共享一份。
pub struct AstTool {
    pub grid: Arc<LanguageGrid>,
}

impl AstTool {
    /// 构造 tool,默认 grammar bundle。
    pub fn new() -> Self {
        Self {
            grid: LanguageGrid::with_defaults(),
        }
    }

    /// 自定义 grammar 注册表(测试 / 扩展 bundle 用)。
    pub fn with_grid(grid: Arc<LanguageGrid>) -> Self {
        Self { grid }
    }
}

impl Default for AstTool {
    fn default() -> Self {
        Self::new()
    }
}

/// `text:` 模式缺省截断上限(对齐 `grep` builtin 的 `DEFAULT_MAX_RESULTS`)。
const TEXT_DEFAULT_MAX_RESULTS: usize = 100;

#[async_trait]
impl Tool for AstTool {
    fn name(&self) -> &str {
        "ast"
    }

    fn description(&self) -> &str {
        "基于 tree-sitter 做结构化代码搜索、重写与代码图谱查询。通过 action 选择 \
         `list_languages` / `search` / `replace` / `rename_symbol` / `code_graph`。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_languages", "search", "replace", "rename_symbol", "code_graph"],
                    "description": "AST action to perform"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory path relative to workspace (default: workspace root for text:/query:/code_graph)"
                },
                "pattern": {
                    "type": "string",
                    "description": "Search pattern with prefix (kind:<node> | regex:<re> | text:<literal> | query:<sexpr>)"
                },
                "replacement": {
                    "type": "string",
                    "description": "Replacement text for replace action"
                },
                "from": {
                    "type": "string",
                    "description": "Original symbol name for rename_symbol"
                },
                "to": {
                    "type": "string",
                    "description": "New symbol name for rename_symbol"
                },
                "include": {
                    "type": "string",
                    "description": "Glob filter for directory search (e.g. '*.rs')"
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Max hits to return (directory search, default 100)"
                },
                "graph_op": {
                    "type": "string",
                    "enum": ["impact", "definitions", "references", "callers", "imports", "imported_by", "stats"],
                    "description": "CodeGraph query operation for action=code_graph (default: 'impact' if symbol provided else 'stats')"
                },
                "symbol": {
                    "type": "string",
                    "description": "Target symbol/module name (or file path for imports) used by code_graph"
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        // 保守恒串行:本方法不接 args,无法按 action 细分;per-action 的
        // 只读/写判定保留在 `AstAction::is_concurrency_safe` 与
        // `is_read_only`,供需要时在 execute 层面利用。
        false
    }

    fn required_permission(&self) -> PermissionMode {
        // Tool-level fallback:`search` / `list_languages` 走 Auto;
        // `replace` / `rename_symbol` 在 `action_permission` 里切到 Prompt。
        // 这里返回 Auto 是因为 `action_permission` 在 queue 路径上覆盖
        // 这个值,返回 Prompt 只会让 LLM 在 search 时也触发 approval modal。
        PermissionMode::Auto
    }

    /// Per-action 权限路由(v1.0.0-rc1+):`replace` / `rename_symbol` 切到
    /// `Prompt`,走 `ApprovalGate` 让用户在 TUI modal 显式确认;`list_languages`
    /// / `search` 保持 `Auto`(read-only)。`PlanModeGate` hook 也按此路由
    /// 拒绝 mutation,见 `crates/hooks/src/builtins/plan_mode_gate.rs`。
    fn action_permission(&self, args: &serde_json::Value) -> PermissionMode {
        let action = args.get("action").and_then(|v| v.as_str());
        match action {
            Some("replace") | Some("rename_symbol") => PermissionMode::Prompt,
            // 缺省走 required_permission()(默认 Auto)
            _ => PermissionMode::Auto,
        }
    }

    async fn execute(
        &self,
        ctx: zhuye_tools::ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        // 1. 解析 action 字段(仅此字段,P1+ 再扩)。`args.get("action")`
        //    返回 `Option<&Value>`,再 `serde_json::from_value` 反序列化
        //    到 `AstAction`,这样 `path` / `pattern` 等多余字段不会触发
        //    "expected map with a single key" 的反序列化错误。
        let action: AstAction =
            serde_json::from_value(args.get("action").cloned().ok_or_else(|| {
                ToolError::InvalidArgs {
                    message: "ast: missing required field 'action'".to_string(),
                }
            })?)
            .map_err(|e: serde_json::Error| ToolError::InvalidArgs {
                message: format!("ast: invalid arguments: {e}"),
            })?;

        let started = std::time::Instant::now();
        let mut out = match action {
            AstAction::ListLanguages => self.exec_list_languages()?,
            AstAction::Search => self.exec_search(&ctx, &args).await?,
            AstAction::Replace => self.exec_replace(&ctx, &args).await?,
            AstAction::RenameSymbol => self.exec_rename_symbol(&ctx, &args).await?,
            AstAction::CodeGraph => self.exec_code_graph(&ctx, &args).await?,
        };
        out.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(out)
    }
}

impl AstTool {
    /// `action = list_languages` —— 返回当前 build 启用的 grammar ID
    /// 列表(JSON 数组)。
    fn exec_list_languages(&self) -> Result<ToolOutput, ToolError> {
        let langs = self.grid.list();
        let body = serde_json::to_string_pretty(&langs).unwrap_or_else(|_| format!("{langs:?}"));
        Ok(ToolOutput {
            content: vec![ContentBlock::text(body)],
            is_error: false,
            metadata: json!({
                "count": langs.len(),
                "languages": langs,
            }),
            elapsed_ms: 0,
        })
    }

    /// `action = search` —— 走 `matcher::search_in_tree` (kind:/regex:) 或
    /// `matcher::search_text` (text:)。
    ///
    /// 路径解析:
    /// - `kind:` / `regex:`:`path` 必填(单文件),workspace 相对,经 sandbox
    ///   校验(sandbox 失败 = PathEscape)。
    /// - `text:`:`path` 可选,缺省走 workspace 根;`include` / `max_results` 可选。
    async fn exec_search(
        &self,
        ctx: &zhuye_tools::ToolContext,
        args: &serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let pattern_raw = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "ast search: missing 'pattern'".to_string(),
            })?;
        let compiled = CompiledPattern::compile(pattern_raw).map_err(ast_error_to_tool_error)?;

        match &compiled {
            CompiledPattern::Text(needle) => {
                // text: 走文件系统,可省 path(默认 workspace),include/max_results 可选。
                let root = match args.get("path").and_then(|v| v.as_str()) {
                    Some(p) => zhuye_tools::sandbox::resolve_readable_path(
                        &ctx.workspace_path(),
                        Path::new(p),
                    )?,
                    None => ctx.workspace_path(),
                };
                let include = args.get("include").and_then(|v| v.as_str());
                let max_results = args
                    .get("max_results")
                    .and_then(|v| v.as_u64())
                    .map_or(TEXT_DEFAULT_MAX_RESULTS, |n| n as usize);
                let hits = matcher::search_text(&root, needle, include, max_results)
                    .map_err(ast_error_to_tool_error)?;
                Ok(self.hits_to_tool_output(hits, "text"))
            }
            CompiledPattern::Kind(_) | CompiledPattern::Regex(_) | CompiledPattern::Query(_) => {
                let include = args.get("include").and_then(|v| v.as_str());
                let max_results = args
                    .get("max_results")
                    .and_then(|v| v.as_u64())
                    .map_or(TEXT_DEFAULT_MAX_RESULTS, |n| n as usize);
                let path_opt = args.get("path").and_then(|v| v.as_str());
                let (abs, path_label) = match (path_opt, &compiled) {
                    (Some(p), _) => (
                        zhuye_tools::sandbox::resolve_readable_path(
                            &ctx.workspace_path(),
                            Path::new(p),
                        )?,
                        p.to_string(),
                    ),
                    (None, CompiledPattern::Query(_)) => (ctx.workspace_path(), ".".to_string()),
                    (None, _) => {
                        return Err(ToolError::InvalidArgs {
                            message: format!(
                                "ast search: kind:/regex: 模式必须指定 'path'(单文件或目录);pattern = {pattern_raw:?}"
                            ),
                        });
                    }
                };
                if abs.is_dir() {
                    let hits = matcher::search_tree_files(
                        &self.grid,
                        &abs,
                        &compiled,
                        include,
                        max_results,
                    )
                    .map_err(ast_error_to_tool_error)?;
                    let mode = if matches!(compiled, CompiledPattern::Query(_)) {
                        "query"
                    } else {
                        "kind_or_regex"
                    };
                    return Ok(self.hits_to_tool_output(hits, mode));
                }
                let source = fs::read_to_string(&abs)
                    .map_err(|e| ToolError::Io(format!("read {path_label}: {e}")))?;
                let lang = self
                    .grid
                    .for_ext(&abs)
                    .ok_or_else(|| ToolError::InvalidArgs {
                        message: format!(
                            "ast search: no grammar for extension of {path_label}\
                         (supported: {:?})",
                            self.grid.list()
                        ),
                    })?;
                let mut hits = matcher::search_in_tree(&self.grid, lang, &source, &compiled)
                    .map_err(ast_error_to_tool_error)?;
                // 写入 file 字段(walk 阶段 file 为空字符串占位)。
                for h in &mut hits {
                    h.file = path_label.clone();
                }
                let mode = if matches!(compiled, CompiledPattern::Query(_)) {
                    "query"
                } else {
                    "kind_or_regex"
                };
                Ok(self.hits_to_tool_output(hits, mode))
            }
        }
    }

    /// 把 `Vec<Hit>` 序列化成 JSON 文本返回。
    ///
    /// `mode` 标签("text" / "kind_or_regex")只是 metadata 备注,便于上层
    /// 区分 text 模式与 AST 模式(行为上有差异:text 模式 file 可能是绝对路径)。
    fn hits_to_tool_output(
        &self,
        hits: Vec<crate::matcher::Hit>,
        mode: &'static str,
    ) -> ToolOutput {
        let body = serde_json::to_string_pretty(&hits).unwrap_or_else(|_| format!("{hits:?}"));
        ToolOutput {
            content: vec![ContentBlock::text(body)],
            is_error: false,
            metadata: json!({
                "count": hits.len(),
                "mode": mode,
            }),
            elapsed_ms: 0,
        }
    }

    /// `action = replace` —— 用 `replacement` 改写每个匹配 `kind:<node>`
    /// 的节点,产生 unified diff 后写盘。
    ///
    /// 流程:
    /// 1. 解析 `path` / `pattern` / `replacement` —— `pattern` 必须是
    ///    `kind:<node>`(`regex:` / `text:` 在 `replace` 路径上无意义)。
    /// 2. `ctx.approval` 主动 ask —— Prompt permission,等待用户 modal 决策。
    /// 3. 读源文件 → `grid.parse` → `apply_replace` → 写回 → 返回 diff。
    ///
    /// 错误情形:
    /// - `path` / `pattern` / `replacement` 缺失 → `InvalidArgs`。
    /// - `pattern` 不是 `kind:` 前缀 → `InvalidArgs`。
    /// - extension 不在 grammar 表里 → `InvalidArgs`。
    /// - approval `Deny` → `ToolOutput { is_error: true, .. }`(不抛 `Err`)。
    /// - 读 / 写 IO 错 → `ToolError::Io`。
    async fn exec_replace(
        &self,
        ctx: &zhuye_tools::ToolContext,
        args: &serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let path_str =
            args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "ast replace: missing 'path'".to_string(),
                })?;
        let pattern_raw = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "ast replace: missing 'pattern'".to_string(),
            })?;
        let replacement = args
            .get("replacement")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "ast replace: missing 'replacement'".to_string(),
            })?;
        // pattern 必须是 `kind:<node>`(regex:/text: 在 replace 路径上语义
        // 不清,需要先 search 拿到 byte range 才能替换;留给 v1+ 单独路径)。
        let compiled = CompiledPattern::compile(pattern_raw).map_err(ast_error_to_tool_error)?;
        let target_kind = match &compiled {
            CompiledPattern::Kind(k) => k.clone(),
            _ => {
                return Err(ToolError::InvalidArgs {
                    message: format!(
                        "ast replace: pattern must be kind:<node>, got {pattern_raw:?}"
                    ),
                });
            }
        };
        // 修复原因/依据: 先做沙箱路径校验与语法扩展名检查，避免对非法路径/不支持扩展名弹出无意义的审批弹窗。
        let abs = zhuye_tools::sandbox::resolve_writable_path(
            &ctx.workspace_path(),
            &ctx.os_sandbox_writable,
            Path::new(path_str),
        )?;
        let lang = self
            .grid
            .for_ext(&abs)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: format!("ast replace: no grammar for extension of {path_str}"),
            })?;

        // Approval gate:Prompt 模式 —— headless / 无 gate 时按 Auto
        // 走(等价于 M6 之前行为);有 gate 时调用 ask_tool 等待用户决策。
        if let Some(gate) = &ctx.approval {
            let mut preview_args = args.clone();
            if let Some(obj) = preview_args.as_object_mut() {
                obj.insert("action".into(), json!("replace"));
            }
            let decision = gate
                .ask_tool("ast", &preview_args, RiskLevel::High, &ctx.cancel)
                .await;
            if let zhuye_protocol::ReviewDecision::Deny { reason } = decision {
                return Ok(ToolOutput {
                    content: vec![ContentBlock::text(format!(
                        "ast replace: approval denied: {reason}"
                    ))],
                    is_error: true,
                    metadata: json!({"approval": "denied", "action": "replace"}),
                    elapsed_ms: 0,
                });
            }
            // Approve / ApproveForSession 走下面写盘流程。
        }

        // 读源 + parse + apply_replace + 写盘。
        let source =
            fs::read_to_string(&abs).map_err(|e| ToolError::Io(format!("read {path_str}: {e}")))?;
        let tree = self
            .grid
            .parse(lang, &source)
            .map_err(ast_error_to_tool_error)?;
        let (new_source, unified_diff, replacements) =
            edit::apply_replace_counted(&source, &tree, &target_kind, replacement)
                .map_err(ast_error_to_tool_error)?;

        // diff 为空(没有命中 target_kind)时跳过写盘,但返回 is_error: false
        // + metadata `replacements: 0`,让 LLM 看到"无 op"而不是误以为
        // 出错。
        if new_source == source {
            return Ok(ToolOutput {
                content: vec![ContentBlock::text(format!(
                    "ast replace: no '{target_kind}' nodes found in {path_str}"
                ))],
                is_error: false,
                metadata: json!({
                    "path": path_str,
                    "target_kind": target_kind,
                    "replacements": 0,
                    "diff": "",
                }),
                elapsed_ms: 0,
            });
        }

        fs::write(&abs, &new_source)
            .map_err(|e| ToolError::Io(format!("write {path_str}: {e}")))?;
        Ok(ToolOutput {
            content: vec![ContentBlock::Diff {
                unified_diff: unified_diff.clone(),
            }],
            is_error: false,
            metadata: json!({
                "path": path_str,
                "target_kind": target_kind,
                "replacements": replacements,
                "diff": unified_diff,
            }),
            elapsed_ms: 0,
        })
    }

    /// `action = rename_symbol` —— 单文件 word-boundary 正则替换
    /// (`\b<from>\b` → `to`)。v1 不跨文件;AST-scoped 跨文件 rename 留 v1+。
    async fn exec_rename_symbol(
        &self,
        ctx: &zhuye_tools::ToolContext,
        args: &serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let path_str =
            args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "ast rename_symbol: missing 'path'".to_string(),
                })?;
        let from =
            args.get("from")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: "ast rename_symbol: missing 'from'".to_string(),
                })?;
        let to = args
            .get("to")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "ast rename_symbol: missing 'to'".to_string(),
            })?;
        // 修复原因/依据: 空 `from` 会导致无效正则与无意义审批弹窗；同时前置沙箱路径检查拦截越界路径。
        if from.trim().is_empty() {
            return Err(ToolError::InvalidArgs {
                message: "ast rename_symbol: 'from' cannot be empty".to_string(),
            });
        }
        let abs = zhuye_tools::sandbox::resolve_writable_path(
            &ctx.workspace_path(),
            &ctx.os_sandbox_writable,
            Path::new(path_str),
        )?;

        // 审批闸口(Approval gate)。
        if let Some(gate) = &ctx.approval {
            let mut preview_args = args.clone();
            if let Some(obj) = preview_args.as_object_mut() {
                obj.insert("action".into(), json!("rename_symbol"));
            }
            let decision = gate
                .ask_tool("ast", &preview_args, RiskLevel::High, &ctx.cancel)
                .await;
            if let zhuye_protocol::ReviewDecision::Deny { reason } = decision {
                return Ok(ToolOutput {
                    content: vec![ContentBlock::text(format!(
                        "ast rename_symbol: approval denied: {reason}"
                    ))],
                    is_error: true,
                    metadata: json!({"approval": "denied", "action": "rename_symbol"}),
                    elapsed_ms: 0,
                });
            }
        }

        let source =
            fs::read_to_string(&abs).map_err(|e| ToolError::Io(format!("read {path_str}: {e}")))?;
        let parsed_lang = self.grid.for_ext(&abs);
        let (new_source, unified_diff, count) = if let Some(lang) = parsed_lang {
            let orig_tree = self
                .grid
                .parse(lang, &source)
                .map_err(ast_error_to_tool_error)?;
            let orig_has_error = orig_tree.root_node().has_error();
            let (candidate, diff, hits) = edit::apply_ast_rename(&source, &orig_tree, from, to)
                .map_err(ast_error_to_tool_error)?;
            // 写盘前执行语法校验：若原文件语法完整而重命名后引入新语法错误，拒绝写盘。
            if hits > 0 {
                let new_tree = self
                    .grid
                    .parse(lang, &candidate)
                    .map_err(ast_error_to_tool_error)?;
                if !orig_has_error && new_tree.root_node().has_error() {
                    return Err(ToolError::InvalidArgs {
                        message: format!(
                            "ast rename_symbol: renaming '{from}' to '{to}' in {path_str} produces invalid syntax; aborted before write"
                        ),
                    });
                }
            }
            (candidate, diff, hits)
        } else {
            edit::apply_rename(&source, from, to).map_err(ast_error_to_tool_error)?
        };

        if count == 0 {
            return Ok(ToolOutput {
                content: vec![ContentBlock::text(format!(
                    "ast rename_symbol: no occurrences of {from:?} in {path_str}"
                ))],
                is_error: false,
                metadata: json!({
                    "path": path_str,
                    "from": from,
                    "to": to,
                    "replacements": 0,
                    "diff": "",
                }),
                elapsed_ms: 0,
            });
        }

        fs::write(&abs, &new_source)
            .map_err(|e| ToolError::Io(format!("write {path_str}: {e}")))?;
        Ok(ToolOutput {
            content: vec![ContentBlock::Diff {
                unified_diff: unified_diff.clone(),
            }],
            is_error: false,
            metadata: json!({
                "path": path_str,
                "from": from,
                "to": to,
                "replacements": count,
                "diff": unified_diff,
            }),
            elapsed_ms: 0,
        })
    }

    /// `action = code_graph` —— 对工作区（或指定子路径）建/增量刷新 `CodeGraph` 并执行只读查询。
    async fn exec_code_graph(
        &self,
        ctx: &zhuye_tools::ToolContext,
        args: &serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let workspace = ctx.workspace_path();
        let root = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) => zhuye_tools::sandbox::resolve_readable_path(&workspace, Path::new(p))?,
            None => workspace.clone(),
        };
        let symbol = args
            .get("symbol")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let graph_op = args
            .get("graph_op")
            .and_then(|v| v.as_str())
            .unwrap_or(if symbol.is_some() { "impact" } else { "stats" });

        let mut graph = crate::graph::CodeGraph::new();
        let mut files_indexed = 0usize;
        if root.is_file() {
            if let Ok(src) = fs::read_to_string(&root) {
                let rel = root.strip_prefix(&workspace).unwrap_or(&root);
                let _ = graph.index_file(rel, &src, &self.grid);
                files_indexed += 1;
            }
        } else {
            const IGNORE_DIRS: &[&str] = &["target", "node_modules", ".git"];
            let walker = ignore::WalkBuilder::new(&root)
                .standard_filters(true)
                .filter_entry(|e| {
                    let name = e.file_name().to_string_lossy();
                    !IGNORE_DIRS.iter().any(|d| name == *d)
                })
                .build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let p = entry.path();
                if self.grid.for_ext(p).is_none() {
                    continue;
                }
                if let Ok(meta) = entry.metadata()
                    && meta.len() > 2 * 1024 * 1024
                {
                    continue;
                }
                let Ok(src) = fs::read_to_string(p) else {
                    continue;
                };
                let rel = p.strip_prefix(&workspace).unwrap_or(p);
                let _ = graph.index_file(rel, &src, &self.grid);
                files_indexed += 1;
            }
        }

        let stats = graph.stats();
        let require_symbol = || -> Result<&str, ToolError> {
            symbol.ok_or_else(|| ToolError::InvalidArgs {
                message: format!("ast code_graph ({graph_op}): missing non-empty 'symbol'"),
            })
        };

        let payload = match graph_op {
            "stats" => json!({ "stats": stats, "symbols": graph.symbol_names() }),
            "definitions" => {
                let sym = require_symbol()?;
                json!({ "symbol": sym, "definitions": graph.find_definitions(sym) })
            }
            "references" => {
                let sym = require_symbol()?;
                json!({ "symbol": sym, "references": graph.find_references(sym) })
            }
            "callers" => {
                let sym = require_symbol()?;
                json!({ "symbol": sym, "callers": graph.callers_of(sym) })
            }
            "impact" => {
                let sym = require_symbol()?;
                json!({ "symbol": sym, "impact": graph.impact_of(sym) })
            }
            "imports" => {
                let target = symbol
                    .or_else(|| args.get("path").and_then(|v| v.as_str()))
                    .ok_or_else(|| ToolError::InvalidArgs {
                        message: "ast code_graph (imports): missing 'symbol' or 'path'".into(),
                    })?;
                json!({ "file": target, "imports": graph.imports_of(Path::new(target)) })
            }
            "imported_by" => {
                let sym = require_symbol()?;
                json!({ "module": sym, "imported_by": graph.imported_by(sym) })
            }
            other => {
                return Err(ToolError::InvalidArgs {
                    message: format!("ast code_graph: unknown graph_op {other:?}"),
                });
            }
        };

        let body = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Ok(ToolOutput {
            content: vec![ContentBlock::text(body)],
            is_error: false,
            metadata: json!({
                "action": "code_graph",
                "graph_op": graph_op,
                "files_indexed": files_indexed,
                "stats": stats,
            }),
            elapsed_ms: 0,
        })
    }
}

/// `AstError` → `ToolError` 映射。`InvalidArgs` 涵盖 `UnsupportedLanguage` /
/// `BadPattern`,`Io` 走 `Io`,`Parse` 视为 `Execution` 错(实际几乎不触发)。
fn ast_error_to_tool_error(e: AstError) -> ToolError {
    match e {
        AstError::UnsupportedLanguage(m) | AstError::BadPattern(m) => {
            ToolError::InvalidArgs { message: m }
        }
        AstError::Parse(m) => ToolError::Execution(format!("ast parse: {m}")),
        AstError::Io(m) => ToolError::Io(m),
    }
}

#[cfg(test)]
mod tests;
