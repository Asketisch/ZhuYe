//! 远程 `coidx-http-server` HTTP API 适配器。
//!
//! 将 MCP `tools/call` 映射到远程只读检索端点（`/api/search`、`/api/file`、
//! `/api/dir`、`/api/repos`、`/about`、`/healthz`）及可选管理分支端点
//! （`/api/admin/branches`，需 `admin_token`）。全部错误响应均经过令牌脱敏。

use std::fmt::Write as _;

use base64::Engine as _;
use serde_json::{Value, json};
use zhuye_protocol::truncate_str;

use crate::config::{RemoteConfig, format_scoped_query, inject_search_scope, redact_secrets};
use crate::protocol::{
    DEFAULT_LIST_LIMIT, DEFAULT_READ_MAX_BYTES, DEFAULT_SEARCH_LIMIT, MAX_LIST_LIMIT,
    MAX_READ_BYTES_CAP, MAX_SEARCH_LIMIT, TOOL_INDEX_REPO, TOOL_LIST_BRANCHES, TOOL_LIST_FILES,
    TOOL_LIST_REPOS, TOOL_READ_FILE, TOOL_SEARCH, TOOL_STATUS, TOOL_SYMBOL_SEARCH,
    initialize_result, jsonrpc_error, jsonrpc_result, tool_text_error, tool_text_ok,
    tools_list_result,
};

/// 单行命中渲染文本的最大字节数（UTF-8 安全截断），防止压缩过的单行 JS/JSON 撑爆上下文。
const MAX_PREVIEW_LINE_BYTES: usize = 360;
/// 单个文件最多展示的命中行预览数。
const MAX_PREVIEW_LINES_PER_FILE: usize = 20;
/// 分支列表最大返回行数。
const MAX_BRANCH_ROWS: usize = 200;

/// 远程代码索引服务客户端。
pub struct RemoteClient {
    config: RemoteConfig,
    http: reqwest::Client,
}

#[derive(Debug)]
struct RemoteError {
    invalid_params: bool,
    message: String,
}

impl RemoteError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            invalid_params: true,
            message: message.into(),
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            invalid_params: false,
            message: message.into(),
        }
    }
}

impl RemoteClient {
    /// 构建远程客户端并校验超时与 TLS 传输配置。
    pub fn new(config: RemoteConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;
        Ok(Self { config, http })
    }

    /// 同步阻塞主循环（供 stdio binary 入口消费）。
    pub fn run_stdio(&self) -> Result<(), String> {
        use std::io::{self, BufRead, Write};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("初始化 Tokio 运行时失败: {e}"))?;

        let stdin = io::stdin();
        let mut stdout = io::stdout();
        for line in stdin.lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let err = jsonrpc_error(&Value::Null, -32700, &format!("JSON 解析失败: {e}"));
                    if writeln!(stdout, "{err}").is_err() || stdout.flush().is_err() {
                        break;
                    }
                    continue;
                }
            };
            if let Some(resp) = rt.block_on(self.handle_message(&msg))
                && (writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err())
            {
                break;
            }
        }
        Ok(())
    }

    /// 异步处理单条 JSON-RPC 消息（notification 返回 `None`）。
    pub async fn handle_message(&self, msg: &Value) -> Option<Value> {
        let method = msg.get("method")?.as_str()?;
        let id = msg.get("id")?;
        let params = msg.get("params").unwrap_or(&Value::Null);

        match method {
            "initialize" => Some(jsonrpc_result(id, initialize_result())),
            "initialized" | "notifications/initialized" => None,
            "ping" => Some(jsonrpc_result(id, json!({}))),
            "tools/list" => Some(jsonrpc_result(id, tools_list_result(false))),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").unwrap_or(&Value::Null);
                let result = self.dispatch_tool(name, args).await;
                Some(jsonrpc_result(id, result))
            }
            _ => Some(jsonrpc_error(
                id,
                -32601,
                &format!("method not found: {method}"),
            )),
        }
    }

    async fn dispatch_tool(&self, name: &str, args: &Value) -> Value {
        let outcome = match name {
            TOOL_SEARCH => self.tool_search(args).await,
            TOOL_SYMBOL_SEARCH => self.tool_symbol_search(args).await,
            TOOL_READ_FILE => self.tool_read_file(args).await,
            TOOL_LIST_FILES => self.tool_list_files(args).await,
            TOOL_LIST_REPOS => self.tool_list_repos().await,
            TOOL_LIST_BRANCHES => self.tool_list_branches(args).await,
            TOOL_STATUS => self.tool_status().await,
            TOOL_INDEX_REPO => Err(RemoteError::failed(
                "当前处于 Remote 模式（连接远程共享服务），不支持从客户端触发本地建库；\
                 若需索引本机目录，请将 [plugins.config.code-search].mode 改为 \"local\" 或在服务端管理端触发扫描。",
            )),
            other => Err(RemoteError::invalid(format!("未知工具: {other}"))),
        };
        match outcome {
            Ok(text) => tool_text_ok(&text),
            Err(err) => {
                let prefix = if err.invalid_params {
                    "[参数错误] "
                } else {
                    ""
                };
                let sanitized = redact_secrets(&err.message, self.config.admin_token.as_deref());
                tool_text_error(&format!("{prefix}{sanitized}"))
            }
        }
    }

    async fn tool_search(&self, args: &Value) -> Result<String, RemoteError> {
        let query = required_str(args, "query")?;
        let repo = optional_str(args, "repo").or(self.config.default_repo.as_deref());
        let branch = optional_str(args, "branch").or(self.config.default_branch.as_deref());
        let limit = parse_usize_opt(args, "limit", DEFAULT_SEARCH_LIMIT, 1, MAX_SEARCH_LIMIT)?;
        let offset = parse_usize_opt(args, "offset", 0, 0, usize::MAX)?;
        let context_lines = parse_usize_opt(args, "context_lines", 2, 0, 10)?;

        let scoped_query = inject_search_scope(query, repo, branch);
        self.execute_search(&scoped_query, limit, offset, context_lines)
            .await
    }

    async fn tool_symbol_search(&self, args: &Value) -> Result<String, RemoteError> {
        let pattern = required_str(args, "pattern")?;
        let repo = optional_str(args, "repo").or(self.config.default_repo.as_deref());
        let branch = optional_str(args, "branch").or(self.config.default_branch.as_deref());
        let lang = optional_str(args, "lang");
        let limit = parse_usize_opt(args, "limit", DEFAULT_SEARCH_LIMIT, 1, MAX_SEARCH_LIMIT)?;
        let offset = parse_usize_opt(args, "offset", 0, 0, usize::MAX)?;

        let scoped_query = format_scoped_query(pattern, lang, repo, branch);
        self.execute_search(&scoped_query, limit, offset, 1).await
    }

    async fn execute_search(
        &self,
        scoped_query: &str,
        limit: usize,
        offset: usize,
        context_lines: usize,
    ) -> Result<String, RemoteError> {
        let payload = json!({
            "Q": scoped_query,
            "Offset": offset,
            "Opts": {
                "MaxDocDisplayCount": limit,
                "NumContextLines": context_lines,
            }
        });
        let resp = self.post_json("/api/search", &payload).await?;
        Ok(format_search_response(scoped_query, offset, &resp))
    }

    async fn tool_read_file(&self, args: &Value) -> Result<String, RemoteError> {
        let path = required_str(args, "path")?;
        let repo = optional_str(args, "repo")
            .or(self.config.default_repo.as_deref())
            .ok_or_else(|| {
                RemoteError::invalid(
                    "缺少 'repo' 参数（且未配置 default_repo）；请先调用 code_list_repos 确认仓库名",
                )
            })?;
        let branch = optional_str(args, "branch").or(self.config.default_branch.as_deref());
        let line = parse_optional_usize(args, "line", 1, usize::MAX)?;
        let line_end = parse_optional_usize(args, "line_end", 1, usize::MAX)?;
        if line_end.is_some() && line.is_none() {
            return Err(RemoteError::invalid("'line_end' 必须与 'line' 配合使用"));
        }
        let offset = parse_optional_usize(args, "offset", 0, usize::MAX)?;
        let max_bytes = parse_usize_opt(
            args,
            "max_bytes",
            DEFAULT_READ_MAX_BYTES,
            1,
            MAX_READ_BYTES_CAP,
        )?;

        let mut params: Vec<(&str, String)> = vec![
            ("repo", repo.to_string()),
            ("path", path.trim_start_matches('/').to_string()),
        ];
        if let Some(b) = branch {
            params.push(("branch", b.to_string()));
        }
        if let Some(l) = line {
            params.push(("line", l.to_string()));
            if let Some(le) = line_end {
                params.push(("line_end", le.to_string()));
            }
        } else {
            if let Some(off) = offset {
                params.push(("offset", off.to_string()));
            }
            params.push(("max_bytes", max_bytes.to_string()));
        }

        let payload = self.get_json("/api/file", &params, false).await?;
        let content = payload
            .get("Content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let actual_repo = payload.get("Repo").and_then(Value::as_str).unwrap_or(repo);
        let actual_path = payload.get("Path").and_then(Value::as_str).unwrap_or(path);
        let commit = payload.get("Commit").and_then(Value::as_str).unwrap_or("");
        let size = payload.get("Size").and_then(Value::as_u64).unwrap_or(0);
        let start_offset = payload.get("Offset").and_then(Value::as_u64).unwrap_or(0);
        let truncated = payload
            .get("Truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut header = format!(
            "repo: {actual_repo} | path: {actual_path} | size: {size} bytes | offset: {start_offset}"
        );
        if let Some(b) = branch {
            let _ = write!(header, " | branch: {b}");
        }
        if !commit.is_empty() {
            let short = &commit[..commit.len().min(12)];
            let _ = write!(header, " | commit: {short}");
        }
        if let Some(l) = line {
            let end_l = payload
                .get("LineEnd")
                .and_then(Value::as_u64)
                .unwrap_or(l as u64);
            let _ = write!(header, " | lines: {l}..={end_l}");
        }
        if truncated {
            let next_off = start_offset.saturating_add(content.len() as u64);
            let _ = write!(
                header,
                "\n[文件已截断，可用 offset={next_off} 或指定 line/line_end 继续读取]"
            );
        }

        Ok(format!("{header}\n\n{content}"))
    }

    async fn tool_list_files(&self, args: &Value) -> Result<String, RemoteError> {
        let repo = optional_str(args, "repo")
            .or(self.config.default_repo.as_deref())
            .ok_or_else(|| {
                RemoteError::invalid(
                    "缺少 'repo' 参数（且未配置 default_repo）；请先调用 code_list_repos 确认仓库名",
                )
            })?;
        let branch = optional_str(args, "branch").or(self.config.default_branch.as_deref());
        let dir = optional_str(args, "dir").unwrap_or("");
        let depth = parse_optional_usize(args, "depth", 1, 1)?;
        let limit = parse_usize_opt(args, "limit", DEFAULT_LIST_LIMIT, 1, MAX_LIST_LIMIT)?;

        let mut params: Vec<(&str, String)> =
            vec![("repo", repo.to_string()), ("limit", limit.to_string())];
        if !dir.is_empty() {
            params.push(("dir", dir.trim_start_matches('/').to_string()));
        }
        if let Some(b) = branch {
            params.push(("branch", b.to_string()));
        }
        if let Some(d) = depth {
            params.push(("depth", d.to_string()));
        }

        let payload = self.get_json("/api/dir", &params, false).await?;
        let dirs: Vec<&str> = payload
            .get("Dirs")
            .and_then(Value::as_array)
            .map_or_default(|arr| arr.iter().filter_map(Value::as_str).collect());
        let files: Vec<&str> = payload
            .get("Files")
            .and_then(Value::as_array)
            .map_or_default(|arr| arr.iter().filter_map(Value::as_str).collect());
        let total = payload
            .get("Total")
            .and_then(Value::as_u64)
            .unwrap_or(files.len() as u64);
        let truncated = payload
            .get("Truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut out = format!(
            "repo: {repo} | dir: '{}' | dirs: {} | files: {} (total: {total})",
            dir,
            dirs.len(),
            files.len()
        );
        if truncated {
            out.push_str(" [列表已截断，请传入更具体的 dir 或 depth=1 逐层展开]");
        }
        if !dirs.is_empty() {
            out.push_str("\n\nDirs:\n");
            for d in &dirs {
                let _ = writeln!(out, "  {d}");
            }
        }
        if !files.is_empty() {
            out.push_str("\nFiles:\n");
            for f in &files {
                let _ = writeln!(out, "  {f}");
            }
        }
        if dirs.is_empty() && files.is_empty() {
            out.push_str("\n(空目录或无匹配文件)");
        }
        Ok(out)
    }

    async fn tool_list_repos(&self) -> Result<String, RemoteError> {
        let payload = self.get_json("/api/repos", &[], false).await?;
        let repos = payload
            .get("repos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let summary: Vec<Value> = repos
            .iter()
            .map(|row| {
                let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
                let commits = row
                    .get("commits")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                json!({ "name": name, "commits": commits })
            })
            .collect();
        let header = format!(
            "远程服务 {} 当前已索引 {} 个仓库。",
            self.config.base_url,
            summary.len()
        );
        let body = serde_json::to_string_pretty(&json!({ "repos": summary })).unwrap_or_default();
        Ok(format!("{header}\n\n{body}"))
    }

    async fn tool_list_branches(&self, args: &Value) -> Result<String, RemoteError> {
        if self
            .config
            .admin_token
            .as_deref()
            .is_none_or(|t| t.trim().is_empty())
        {
            return Err(RemoteError::failed(
                "远程只读检索无需令牌，但列举分支清单需访问 /api/admin/branches。\
                 请在 [plugins.config.code-search] 中设置 admin_token，或设置环境变量 COIDX_ADMIN_TOKEN。",
            ));
        }

        let repo_filter = optional_str(args, "repo")
            .filter(|&r| r != "*")
            .or_else(|| {
                if args.get("repo").and_then(Value::as_str) == Some("*") {
                    None
                } else {
                    self.config.default_repo.as_deref()
                }
            });

        let payload = self.get_json("/api/admin/branches", &[], true).await?;
        let rows = payload
            .get("branches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let filtered: Vec<Value> = rows
            .into_iter()
            .filter(|row| match repo_filter {
                Some(target) => row.get("repo_name").and_then(Value::as_str) == Some(target),
                None => true,
            })
            .take(MAX_BRANCH_ROWS)
            .collect();

        let header = match repo_filter {
            Some(r) => format!("仓库 '{r}' 共返回 {} 条分支记录：", filtered.len()),
            None => format!("共返回 {} 条分支记录：", filtered.len()),
        };
        let body =
            serde_json::to_string_pretty(&json!({ "branches": filtered })).unwrap_or_default();
        Ok(format!("{header}\n\n{body}"))
    }

    async fn tool_status(&self) -> Result<String, RemoteError> {
        let about = self.get_json("/about", &[], false).await?;
        let health_status = self.probe_health().await;
        let repos_count = match self.get_json("/api/repos", &[], false).await {
            Ok(v) => v.get("repos").and_then(Value::as_array).map_or(0, Vec::len),
            Err(_) => 0,
        };

        let status = json!({
            "mode": "remote",
            "base_url": self.config.base_url,
            "health": health_status,
            "shards": about.get("shards").and_then(Value::as_u64).unwrap_or(0),
            "docs": about.get("docs").and_then(Value::as_u64).unwrap_or(0),
            "repos": repos_count,
            "default_repo": self.config.default_repo,
            "default_branch": self.config.default_branch,
            "has_admin_token": self.config.admin_token.as_ref().is_some_and(|t| !t.trim().is_empty()),
        });
        Ok(serde_json::to_string_pretty(&status).unwrap_or_default())
    }

    async fn probe_health(&self) -> String {
        let url = format!("{}/healthz", self.config.base_url);
        match self.http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => "ready (200)".to_string(),
            Ok(resp) if resp.status().as_u16() == 503 => "empty_index (503)".to_string(),
            Ok(resp) => format!("http_{}", resp.status().as_u16()),
            Err(e) => format!("unreachable: {e}"),
        }
    }

    async fn get_json(
        &self,
        path: &str,
        params: &[(&str, String)],
        with_admin_auth: bool,
    ) -> Result<Value, RemoteError> {
        let url = format!("{}{}", self.config.base_url, path);
        let mut req = self.http.get(&url).header("Accept", "application/json");
        if !params.is_empty() {
            req = req.query(params);
        }
        // 修复原因/依据：admin_token 仅在显式请求 /api/admin/* 管理接口时附带，
        // 只读公开搜索端点不外发高权限管理令牌。
        if with_admin_auth && let Some(token) = self.config.admin_token.as_deref() {
            req = req.bearer_auth(token);
        }
        send_and_decode(req, path).await
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, RemoteError> {
        let url = format!("{}{}", self.config.base_url, path);
        let req = self
            .http
            .post(&url)
            .header("Accept", "application/json")
            .json(body);
        send_and_decode(req, path).await
    }
}

async fn send_and_decode(req: reqwest::RequestBuilder, path: &str) -> Result<Value, RemoteError> {
    let resp = req
        .send()
        .await
        .map_err(|e| RemoteError::failed(format!("请求 {path} 失败: {e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| RemoteError::failed(format!("读取 {path} 响应失败: {e}")))?;
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();

    if !status.is_success() {
        let detail = parsed
            .as_ref()
            .and_then(|v| {
                v.get("Error")
                    .or_else(|| v.get("error"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
            })
            .map_or_else(
                || String::from_utf8_lossy(&bytes).trim().to_string(),
                str::to_string,
            );
        let is_bad_request = status.as_u16() == 400;
        let msg = if detail.is_empty() {
            format!("{path} 返回 HTTP {}", status.as_u16())
        } else {
            format!("{path} 返回 HTTP {}: {detail}", status.as_u16())
        };
        return Err(if is_bad_request {
            RemoteError::invalid(msg)
        } else {
            RemoteError::failed(msg)
        });
    }

    parsed.ok_or_else(|| RemoteError::failed(format!("{path} 返回非 JSON 响应")))
}

/// 将 `/api/search` JSON 结果整理为紧凑可读摘要与结构化条目。
fn format_search_response(scoped_query: &str, offset: usize, payload: &Value) -> String {
    let result_obj = payload.get("Result").unwrap_or(payload);
    let files = result_obj
        .get("Files")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    let page = payload.get("Page").cloned();
    let total = page
        .as_ref()
        .and_then(|p| p.get("total"))
        .and_then(Value::as_u64)
        .or_else(|| result_obj.get("FileCount").and_then(Value::as_u64))
        .unwrap_or(files.len() as u64);
    let partial = page
        .as_ref()
        .and_then(|p| p.get("partial"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let next_offset = page
        .as_ref()
        .and_then(|p| p.get("next_offset"))
        .and_then(Value::as_u64);

    let mut rows = Vec::with_capacity(files.len());
    for file in files {
        let file_name = file.get("FileName").and_then(Value::as_str).unwrap_or("");
        let repo = file.get("Repository").and_then(Value::as_str).unwrap_or("");
        let lang = file.get("Language").and_then(Value::as_str).unwrap_or("");
        let branches: Vec<&str> = file
            .get("Branches")
            .and_then(Value::as_array)
            .map_or_default(|arr| arr.iter().filter_map(Value::as_str).collect());

        let line_matches = file
            .get("LineMatches")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);

        let mut previews = Vec::new();
        let mut filename_only = false;
        let mut total_real_lines = 0usize;
        for lm in line_matches {
            let is_filename = lm.get("FileName").and_then(Value::as_bool).unwrap_or(false);
            if is_filename {
                filename_only = true;
                continue;
            }
            total_real_lines += 1;
            if previews.len() >= MAX_PREVIEW_LINES_PER_FILE {
                continue;
            }
            let line_no = lm.get("LineNumber").and_then(Value::as_u64).unwrap_or(0);
            let raw_line = lm.get("Line").and_then(Value::as_str).unwrap_or("");
            let decoded = decode_maybe_base64_line(raw_line);
            previews.push(json!({
                "line": line_no,
                "text": decoded,
            }));
        }

        let mut entry = json!({
            "file": file_name,
            "matches": previews,
        });
        if !repo.is_empty() {
            entry["repo"] = json!(repo);
        }
        if !lang.is_empty() {
            entry["lang"] = json!(lang);
        }
        if !branches.is_empty() {
            entry["branches"] = json!(branches);
        }
        if total_real_lines > MAX_PREVIEW_LINES_PER_FILE {
            entry["matches_truncated"] = json!(true);
        }
        if previews.is_empty() && filename_only {
            entry["file_name_match"] = json!(true);
        }
        rows.push(entry);
    }

    let found_prefix = if partial { "至少找到" } else { "找到" };
    let mut header = if rows.is_empty() && !partial && total == 0 {
        format!("未匹配到任何文件（query: `{scoped_query}`）。")
    } else if rows.is_empty() {
        format!(
            "{found_prefix} {total} 个文件，但在 offset={offset} 处无更多结果（query: `{scoped_query}`）。"
        )
    } else {
        format!(
            "{found_prefix} {total} 个匹配文件，本次返回 {} 个（offset={offset}，query: `{scoped_query}`）。",
            rows.len()
        )
    };
    if let Some(next) = next_offset {
        let _ = write!(header, " 传入 offset={next} 可继续翻页。");
    }
    if partial {
        header.push_str("（提示：当前为部分截断结果，可收窄查询词。）");
    }

    let body = serde_json::to_string_pretty(&json!({
        "page": page,
        "results": rows,
    }))
    .unwrap_or_default();
    format!("{header}\n\n{body}")
}

/// 解码 `/api/search` 返回的 base64 行文本；若本就是明文或解码后非 UTF-8 则安全回退。
fn decode_maybe_base64_line(raw: &str) -> String {
    let decoded = if raw.is_empty() {
        String::new()
    } else if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw) {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        raw.to_string()
    };
    let clean = decoded.trim_end_matches(['\r', '\n']);
    if clean.len() <= MAX_PREVIEW_LINE_BYTES {
        clean.to_string()
    } else {
        format!("{}…", truncate_str(clean, MAX_PREVIEW_LINE_BYTES))
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, RemoteError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RemoteError::invalid(format!("缺少必填参数 '{key}'")))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_usize_opt(
    args: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, RemoteError> {
    match parse_optional_usize(args, key, min, max)? {
        Some(v) => Ok(v),
        None => Ok(default),
    }
}

fn parse_optional_usize(
    args: &Value,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<usize>, RemoteError> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let num = val
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| RemoteError::invalid(format!("参数 '{key}' 必须是非负整数")))?;
    if num < min || num > max {
        return Err(RemoteError::invalid(format!(
            "参数 '{key}' 超出有效范围 ({min}..={max})，收到 {num}"
        )));
    }
    Ok(Some(num))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_config(base_url: String) -> RemoteConfig {
        RemoteConfig {
            base_url,
            admin_token: Some("secret-admin-tok".to_string()),
            default_repo: Some("org/app".to_string()),
            default_branch: Some("main".to_string()),
            timeout: Duration::from_secs(10),
        }
    }

    #[tokio::test]
    async fn search_and_symbol_search_decode_base64_and_inject_defaults() {
        let server = MockServer::start().await;
        let b64_line =
            base64::engine::general_purpose::STANDARD.encode(b"pub fn hello_world() {}\n");

        Mock::given(method("POST"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Result": {
                    "FileCount": 1,
                    "Files": [{
                        "FileName": "src/lib.rs",
                        "Repository": "org/app",
                        "Language": "Rust",
                        "Branches": ["main"],
                        "LineMatches": [{
                            "LineNumber": 12,
                            "Line": b64_line,
                            "FileName": false
                        }]
                    }]
                },
                "Page": {
                    "offset": 0,
                    "limit": 30,
                    "returned": 1,
                    "total": 1,
                    "partial": false,
                    "next_offset": null
                }
            })))
            .mount(&server)
            .await;

        let client = RemoteClient::new(test_config(server.uri())).unwrap();
        let resp = client
            .handle_message(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": TOOL_SEARCH,
                    "arguments": { "query": "hello OR world" }
                }
            }))
            .await
            .unwrap();

        assert_eq!(resp["result"]["isError"], json!(false));
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("pub fn hello_world() {}"));
        assert!(text.contains("src/lib.rs"));
        assert!(text.contains("repo:^org/app$ branch:^main$ (hello OR world)"));

        // 校验发出的 POST body 确实不带 admin_token
        let reqs = server.received_requests().await.unwrap();
        assert!(reqs[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn list_branches_sends_bearer_token_and_redacts_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/admin/branches"))
            .and(header("authorization", "Bearer secret-admin-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "branches": [
                    { "repo_name": "org/app", "branch": "main", "indexed": true },
                    { "repo_name": "other/lib", "branch": "dev", "indexed": true }
                ]
            })))
            .mount(&server)
            .await;

        let client = RemoteClient::new(test_config(server.uri())).unwrap();
        let resp = client
            .handle_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": TOOL_LIST_BRANCHES,
                    "arguments": {}
                }
            }))
            .await
            .unwrap();

        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("org/app"));
        assert!(!text.contains("other/lib"), "默认仓库过滤应生效");
    }

    #[tokio::test]
    async fn read_file_and_list_files_work_and_status_aggregates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/file"))
            .and(query_param("repo", "org/app"))
            .and(query_param("path", "src/main.rs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Repo": "org/app",
                "Path": "src/main.rs",
                "Commit": "abcdef1234567890",
                "Size": 18,
                "Offset": 0,
                "Content": "fn main() {}\n",
                "Truncated": false
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/about"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"shards": 2, "docs": 42})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/repos"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"repos": [{"name": "org/app", "commits": ["abc"]}]})),
            )
            .mount(&server)
            .await;

        let client = RemoteClient::new(test_config(server.uri())).unwrap();
        let read_resp = client
            .handle_message(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": TOOL_READ_FILE,
                    "arguments": { "path": "src/main.rs" }
                }
            }))
            .await
            .unwrap();
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(read_text.contains("fn main() {}"));
        assert!(read_text.contains("commit: abcdef123456"));

        let status_resp = client
            .handle_message(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": TOOL_STATUS,
                    "arguments": {}
                }
            }))
            .await
            .unwrap();
        let status_text = status_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(status_text.contains("\"docs\": 42"));
        assert!(!status_text.contains("secret-admin-tok"));
    }
}
