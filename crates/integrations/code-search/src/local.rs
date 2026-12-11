//! 本机 `coidx-mcp-server` 进程托管与 stdio JSON-RPC 2.0 协议代理。
//!
//! 职责：
//! 1. 自动创建不存在的 `index_dir`（规避上游因空/缺失目录启动即 `exit(2)` 的问题）；
//! 2. 双向改写 MCP 请求与响应（工具名 `code_*` 统一映射、注入 `readOnlyHint`、
//!    隐藏无 `gitserver` 的 `file_log`/`diff`、自动注入默认 `repo`/`branch` 作用域）；
//! 3. 使用双 reader 线程汇入单条事件通道的异步解耦模型：单写者写 `stdout`，
//!    上游崩溃时立刻对在途请求回传错误并退出，宿主断开时兜底回收子进程不留僵尸。

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{format_scoped_query, inject_search_scope};
use crate::protocol::{
    DEFAULT_READ_MAX_BYTES, MAX_OUTPUT_BYTES, MAX_READ_BYTES_CAP, TOOL_INDEX_REPO,
    TOOL_LIST_BRANCHES, TOOL_LIST_FILES, TOOL_LIST_REPOS, TOOL_READ_FILE, TOOL_SEARCH, TOOL_STATUS,
    TOOL_SYMBOL_SEARCH, initialize_result, jsonrpc_error, jsonrpc_result, tool_text_error,
    tools_list_result, truncate_for_output,
};

/// 本地模式元数据（用于组装 `code_status` 本地状态应答）。
#[derive(Debug, Clone)]
pub struct LocalProxyConfig {
    pub bin_path: PathBuf,
    pub index_dir: PathBuf,
    pub default_repo: Option<String>,
    pub default_branch: Option<String>,
    pub timeout: Duration,
}

/// 跟踪发往上游的在途请求类型，以便响应回来时做针对性改写。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingKind {
    Initialize,
    ToolsList,
    ToolCall(String),
    Other,
}

/// 客户端入站消息改写结果。
#[derive(Debug, Clone, PartialEq)]
pub enum RequestAction {
    /// 转发改写后的请求给上游子进程。
    Forward {
        upstream_msg: Value,
        track: Option<(String, PendingKind)>,
    },
    /// 直接由 shim 本地回写给宿主，不发给上游。
    RespondLocal(Value),
    /// 静默丢弃（例如无需回应或仅在本层消化的通知）。
    Drop,
}

/// 本地索引目录即时磁盘概览。
#[derive(Debug, Clone, Default)]
pub struct IndexDirStats {
    pub exists: bool,
    pub has_manifest: bool,
    pub has_refs: bool,
    pub zrs_shards: usize,
    pub zoekt_shards: usize,
}

impl IndexDirStats {
    /// 扫描索引目录的分片与元数据文件概览（纯只读统计）。
    pub fn inspect(index_dir: &Path) -> Self {
        let mut stats = Self {
            exists: index_dir.is_dir(),
            has_manifest: index_dir.join("manifest.json").is_file(),
            has_refs: index_dir.join("refs.json").is_file(),
            ..Default::default()
        };
        if let Ok(entries) = std::fs::read_dir(index_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.ends_with(".zrs") {
                    stats.zrs_shards += 1;
                } else if name_str.ends_with(".zoekt") {
                    stats.zoekt_shards += 1;
                }
            }
        }
        stats
    }
}

/// 确保本地索引目录存在（`coidx-mcp-server` 对不存在目录会直接退出，空目录则正常启动）。
pub fn ensure_index_dir(index_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(index_dir)
        .map_err(|e| format!("无法创建索引目录 {}: {e}", index_dir.display()))
}

/// 启动本地 `coidx-mcp-server` 并运行代理主循环直到宿主断开或子进程退出。
pub fn run_local_proxy(cfg: &LocalProxyConfig) -> Result<(), String> {
    ensure_index_dir(&cfg.index_dir)?;

    let mut child = build_upstream_command(&cfg.bin_path, &cfg.index_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // 上游诊断信息走 stderr 透传给宿主日志，绝不污染 stdout 协议流。
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", cfg.bin_path.display()))?;

    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "无法获取上游子进程 stdin 管道".to_string())?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法获取上游子进程 stdout 管道".to_string())?;

    eprintln!(
        "[zhuye-code-search] 已拉起本机索引服务 {} (index_dir={})",
        cfg.bin_path.display(),
        cfg.index_dir.display()
    );

    drive_proxy_loop(cfg, &mut child, child_stdin, child_stdout);
    Ok(())
}

/// 组装上游子进程命令（仅传 `<index_dir>`，不外泄无关参数）。
pub fn build_upstream_command(bin_path: &Path, index_dir: &Path) -> Command {
    let mut cmd = Command::new(bin_path);
    cmd.arg(index_dir);
    cmd
}

enum ProxyEvent {
    HostLine(Option<String>),
    UpstreamLine(Option<String>),
}

/// 双 reader + 单分发者主循环（避免双写竞争与退出死锁）。
fn drive_proxy_loop<W: Write + Send + 'static, R: io::Read + Send + 'static>(
    cfg: &LocalProxyConfig,
    child: &mut Child,
    mut upstream_stdin: W,
    upstream_stdout: R,
) {
    let (tx, rx) = mpsc::channel::<ProxyEvent>();

    // 修复原因/依据：不可在收尾时 join 阻塞于 stdin 的读线程；当上游提前崩溃时
    // 宿主未必立即关 stdin，join 会导致 shim 挂死（对齐 zhuye-browser-server 模型）。
    let host_tx = tx.clone();
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if host_tx.send(ProxyEvent::HostLine(Some(l))).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = host_tx.send(ProxyEvent::HostLine(None));
    });

    let up_tx = tx;
    thread::spawn(move || {
        let reader = io::BufReader::new(upstream_stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if up_tx.send(ProxyEvent::UpstreamLine(Some(l))).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = up_tx.send(ProxyEvent::UpstreamLine(None));
    });

    let mut host_stdout = io::stdout();
    let mut pending: HashMap<String, (Value, PendingKind)> = HashMap::new();

    for event in rx {
        match event {
            ProxyEvent::HostLine(None) => {
                // 宿主断开：关闭上游 stdin 触发优雅退出，再兜底回收子进程。
                drop(upstream_stdin);
                reap_child_gracefully(child);
                return;
            }
            ProxyEvent::HostLine(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err =
                            jsonrpc_error(&Value::Null, -32700, &format!("JSON 解析失败: {e}"));
                        if writeln!(host_stdout, "{err}").is_err() || host_stdout.flush().is_err() {
                            break;
                        }
                        continue;
                    }
                };

                match rewrite_client_request(cfg, &msg) {
                    RequestAction::Drop => {}
                    RequestAction::RespondLocal(resp) => {
                        if writeln!(host_stdout, "{resp}").is_err() || host_stdout.flush().is_err()
                        {
                            break;
                        }
                    }
                    RequestAction::Forward {
                        upstream_msg,
                        track,
                    } => {
                        if let Some((key, kind)) = track
                            && let Some(id) = msg.get("id").cloned()
                        {
                            pending.insert(key, (id, kind));
                        }
                        if writeln!(upstream_stdin, "{upstream_msg}").is_err()
                            || upstream_stdin.flush().is_err()
                        {
                            if let Some(id) = msg.get("id") {
                                let err = jsonrpc_result(
                                    id,
                                    tool_text_error(
                                        "本机 coidx-mcp-server 写入失败（子进程已关闭），请检查 stderr 日志或重载插件。",
                                    ),
                                );
                                let _ = writeln!(host_stdout, "{err}");
                                let _ = host_stdout.flush();
                            }
                            break;
                        }
                    }
                }
            }
            ProxyEvent::UpstreamLine(None) => {
                // 上游意外结束：先给所有未决请求回传结构化错误，防止宿主无限挂等。
                for (_, (id, kind)) in pending.drain() {
                    let msg = match kind {
                        PendingKind::ToolCall(name) => jsonrpc_result(
                            &id,
                            tool_text_error(&format!(
                                "[{name}] 本机 coidx-mcp-server 子进程已退出，请检查索引目录 {} 是否损坏。",
                                cfg.index_dir.display()
                            )),
                        ),
                        _ => jsonrpc_error(
                            &id,
                            -32603,
                            &format!(
                                "本机 coidx-mcp-server 子进程意外退出 (index_dir={})",
                                cfg.index_dir.display()
                            ),
                        ),
                    };
                    let _ = writeln!(host_stdout, "{msg}");
                }
                let _ = host_stdout.flush();
                let _ = child.wait();
                return;
            }
            ProxyEvent::UpstreamLine(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(resp) = serde_json::from_str::<Value>(trimmed) else {
                    eprintln!("[zhuye-code-search] 忽略非 JSON 上游行: {trimmed}");
                    continue;
                };
                let key = resp.get("id").map(id_key);
                let kind = key
                    .as_deref()
                    .and_then(|k| pending.remove(k))
                    .map_or(PendingKind::Other, |(_, k)| k);
                let rewritten = rewrite_server_response(&resp, &kind);
                if writeln!(host_stdout, "{rewritten}").is_err() || host_stdout.flush().is_err() {
                    break;
                }
            }
        }
    }

    reap_child_gracefully(child);
}

fn reap_child_gracefully(child: &mut Child) {
    // 给上游一点点读取 EOF 自行收尾的窗口，超时再强杀避免残留进程。
    for _ in 0..10 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
}

/// 纯函数：将宿主 MCP 请求改写为上游 `coidx-mcp-server` 兼容格式或本地即时响应。
pub fn rewrite_client_request(cfg: &LocalProxyConfig, msg: &Value) -> RequestAction {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        if let Some(id) = msg.get("id") {
            return RequestAction::RespondLocal(jsonrpc_error(id, -32600, "缺少 method 字段"));
        }
        return RequestAction::Drop;
    };

    let Some(id) = msg.get("id") else {
        // Notification（如 `initialized` / `notifications/initialized`）：仅透传给上游，
        // 若上游刚接受标准 `"initialized"`，兼容把 `"notifications/initialized"` 转为 `"initialized"`。
        let mut cloned = msg.clone();
        if method == "notifications/initialized" {
            cloned["method"] = json!("initialized");
        }
        return RequestAction::Forward {
            upstream_msg: cloned,
            track: None,
        };
    };

    let key = id_key(id);
    let params = msg.get("params").unwrap_or(&Value::Null);

    match method {
        "initialize" => RequestAction::Forward {
            upstream_msg: msg.clone(),
            track: Some((key, PendingKind::Initialize)),
        },
        "tools/list" => RequestAction::Forward {
            upstream_msg: msg.clone(),
            track: Some((key, PendingKind::ToolsList)),
        },
        "ping" => RequestAction::Forward {
            upstream_msg: msg.clone(),
            track: Some((key, PendingKind::Other)),
        },
        "tools/call" => rewrite_tool_call(cfg, id, &key, params),
        other => RequestAction::RespondLocal(jsonrpc_error(
            id,
            -32601,
            &format!("method not found: {other}"),
        )),
    }
}

fn rewrite_tool_call(
    cfg: &LocalProxyConfig,
    id: &Value,
    key: &str,
    params: &Value,
) -> RequestAction {
    let tool = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").unwrap_or(&Value::Null);

    match tool {
        TOOL_STATUS => {
            let stats = IndexDirStats::inspect(&cfg.index_dir);
            let build_bin = cfg.bin_path.parent().map(|p| {
                let exe = if cfg!(windows) { ".exe" } else { "" };
                p.join(format!("coidx-build-index{exe}"))
            });
            let payload = json!({
                "mode": "local",
                "bin_path": cfg.bin_path.display().to_string(),
                "has_build_index_sibling": build_bin.as_ref().is_some_and(|p| p.is_file()),
                "index_dir": cfg.index_dir.display().to_string(),
                "index_dir_exists": stats.exists,
                "has_manifest": stats.has_manifest,
                "has_refs": stats.has_refs,
                "zrs_shards": stats.zrs_shards,
                "zoekt_shards": stats.zoekt_shards,
                "default_repo": cfg.default_repo,
                "default_branch": cfg.default_branch,
            });
            let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
            RequestAction::RespondLocal(jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            ))
        }
        TOOL_SEARCH => {
            let Some(query) = non_empty_str(args, "query") else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error("[参数错误] 缺少必填参数 'query'"),
                ));
            };
            let repo = non_empty_str(args, "repo").or(cfg.default_repo.as_deref());
            let branch = non_empty_str(args, "branch").or(cfg.default_branch.as_deref());
            // 修复原因/依据：先在 shim 层按括号包裹做安全作用域注入并移除单独的
            // repo/branch，可规避上游 inject_search_scope 对 `a OR b` 产生优先级偏差。
            let scoped = inject_search_scope(query, repo, branch);
            let mut next_args = json!({ "query": scoped });
            if let Some(limit) = args.get("limit") {
                next_args["limit"] = limit.clone();
            }
            if let Some(offset) = args.get("offset") {
                next_args["offset"] = offset.clone();
            }
            forward_tool(id, key, tool, "search", next_args)
        }
        TOOL_SYMBOL_SEARCH => {
            let Some(pattern) = non_empty_str(args, "pattern") else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error("[参数错误] 缺少必填参数 'pattern'"),
                ));
            };
            let repo = non_empty_str(args, "repo").or(cfg.default_repo.as_deref());
            let branch = non_empty_str(args, "branch").or(cfg.default_branch.as_deref());
            let lang = non_empty_str(args, "lang");
            // 统一映射为上游 `search` 的 `sym:` 查询，以便享受 repo/branch/lang 过滤、分页与超时控制。
            let scoped = format_scoped_query(pattern, lang, repo, branch);
            let mut next_args = json!({ "query": scoped });
            if let Some(limit) = args.get("limit") {
                next_args["limit"] = limit.clone();
            }
            if let Some(offset) = args.get("offset") {
                next_args["offset"] = offset.clone();
            }
            forward_tool(id, key, tool, "search", next_args)
        }
        TOOL_READ_FILE => {
            let Some(path) = non_empty_str(args, "path") else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error("[参数错误] 缺少必填参数 'path'"),
                ));
            };
            let Some(repo) = non_empty_str(args, "repo").or(cfg.default_repo.as_deref()) else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error(
                        "[参数错误] 缺少 'repo' 参数（且未配置 default_repo）；请先调用 code_list_repos 确认仓库名",
                    ),
                ));
            };
            let mut next_args = json!({
                "repo": repo,
                "path": path.trim_start_matches('/'),
            });
            if let Some(branch) = non_empty_str(args, "branch").or(cfg.default_branch.as_deref()) {
                next_args["branch"] = json!(branch);
            }
            if let Some(line) = args.get("line").filter(|v| !v.is_null()) {
                next_args["line"] = line.clone();
                if let Some(line_end) = args.get("line_end").filter(|v| !v.is_null()) {
                    next_args["line_end"] = line_end.clone();
                }
            } else {
                if let Some(offset) = args.get("offset").filter(|v| !v.is_null()) {
                    next_args["offset"] = offset.clone();
                }
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_READ_MAX_BYTES as u64)
                    .clamp(1, MAX_READ_BYTES_CAP as u64);
                next_args["max_chars"] = json!(max_bytes);
            }
            forward_tool(id, key, tool, "read_file", next_args)
        }
        TOOL_LIST_FILES => {
            let Some(repo) = non_empty_str(args, "repo").or(cfg.default_repo.as_deref()) else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error(
                        "[参数错误] 缺少 'repo' 参数（且未配置 default_repo）；请先调用 code_list_repos 确认仓库名",
                    ),
                ));
            };
            let mut next_args = json!({ "repo": repo });
            if let Some(branch) = non_empty_str(args, "branch").or(cfg.default_branch.as_deref()) {
                next_args["branch"] = json!(branch);
            }
            if let Some(dir) = args.get("dir").and_then(Value::as_str) {
                next_args["dir"] = json!(dir.trim_start_matches('/'));
            }
            if let Some(depth) = args.get("depth").filter(|v| !v.is_null()) {
                next_args["depth"] = depth.clone();
            }
            forward_tool(id, key, tool, "list_files", next_args)
        }
        TOOL_LIST_REPOS => forward_tool(id, key, tool, "list_repos", json!({})),
        TOOL_LIST_BRANCHES => {
            let mut next_args = json!({});
            let explicit_all = args.get("repo").and_then(Value::as_str) == Some("*");
            if !explicit_all
                && let Some(repo) = non_empty_str(args, "repo").or(cfg.default_repo.as_deref())
            {
                next_args["repo"] = json!(repo);
            }
            forward_tool(id, key, tool, "list_branches", next_args)
        }
        TOOL_INDEX_REPO => {
            let Some(dir) = non_empty_str(args, "dir") else {
                return RequestAction::RespondLocal(jsonrpc_result(
                    id,
                    tool_text_error("[参数错误] 缺少必填参数 'dir'"),
                ));
            };
            let mut next_args = json!({ "dir": dir });
            if let Some(name) = non_empty_str(args, "name") {
                next_args["name"] = json!(name);
            }
            forward_tool(id, key, tool, "index_repo", next_args)
        }
        other => RequestAction::RespondLocal(jsonrpc_result(
            id,
            tool_text_error(&format!("[参数错误] 未知工具: {other}")),
        )),
    }
}

fn forward_tool(
    id: &Value,
    key: &str,
    client_tool: &str,
    upstream_tool: &str,
    upstream_args: Value,
) -> RequestAction {
    RequestAction::Forward {
        upstream_msg: json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": upstream_tool,
                "arguments": upstream_args
            }
        }),
        track: Some((
            key.to_string(),
            PendingKind::ToolCall(client_tool.to_string()),
        )),
    }
}

fn non_empty_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 纯函数：按请求类型改写上游返回的 JSON-RPC 响应。
pub fn rewrite_server_response(resp: &Value, kind: &PendingKind) -> Value {
    let Some(id) = resp.get("id") else {
        return resp.clone();
    };
    if let Some(err) = resp.get("error") {
        // 若是 tool call 且上游返回了 JSON-RPC error，保留原始 error 或包装给工具上下文皆可；
        // 工具调用转成结构化 isError 工具结果更便于模型自我修正参数。
        if matches!(kind, PendingKind::ToolCall(_)) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("上游工具执行失败");
            return jsonrpc_result(id, tool_text_error(msg));
        }
        return resp.clone();
    }

    match kind {
        PendingKind::Initialize => jsonrpc_result(id, initialize_result()),
        PendingKind::ToolsList => jsonrpc_result(id, tools_list_result(true)),
        PendingKind::ToolCall(_) => {
            let mut result = resp.get("result").cloned().unwrap_or_else(|| json!({}));
            if let Some(obj) = result.as_object_mut() {
                if !obj.contains_key("isError") {
                    obj.insert("isError".to_string(), json!(false));
                }
                if let Some(content) = obj.get_mut("content").and_then(Value::as_array_mut) {
                    for item in content {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            let bounded = truncate_for_output(text, MAX_OUTPUT_BYTES);
                            item["text"] = json!(bounded);
                        }
                    }
                }
            }
            jsonrpc_result(id, result)
        }
        PendingKind::Other => resp.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_cfg(dir: &Path) -> LocalProxyConfig {
        LocalProxyConfig {
            bin_path: PathBuf::from("/usr/local/bin/coidx-mcp-server"),
            index_dir: dir.to_path_buf(),
            default_repo: Some("my/repo".to_string()),
            default_branch: Some("main".to_string()),
            timeout: Duration::from_secs(30),
        }
    }

    #[test]
    fn rewrite_client_request_maps_tools_and_handles_status_locally() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("repo_0.zrs"), b"dummy").unwrap();
        let cfg = sample_cfg(tmp.path());

        // 1. code_status 不转发，直接本地返回分片数
        let status_action = rewrite_client_request(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": TOOL_STATUS, "arguments": {}}
            }),
        );
        match status_action {
            RequestAction::RespondLocal(resp) => {
                let text = resp["result"]["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("\"mode\": \"local\""));
                assert!(text.contains("\"zrs_shards\": 1"));
            }
            other => panic!("期望 RespondLocal，实际 {other:?}"),
        }

        // 2. code_search 改写为上游 search 并安全注入默认 repo/branch
        let search_action = rewrite_client_request(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": TOOL_SEARCH, "arguments": {"query": "foo OR bar", "limit": 10}}
            }),
        );
        match search_action {
            RequestAction::Forward {
                upstream_msg,
                track: Some((_, PendingKind::ToolCall(name))),
            } => {
                assert_eq!(name, TOOL_SEARCH);
                assert_eq!(upstream_msg["params"]["name"], json!("search"));
                assert_eq!(
                    upstream_msg["params"]["arguments"]["query"],
                    json!("repo:^my/repo$ branch:^main$ (foo OR bar)")
                );
                assert_eq!(upstream_msg["params"]["arguments"]["limit"], json!(10));
            }
            other => panic!("期望 Forward，实际 {other:?}"),
        }

        // 3. code_symbol_search 转为上游 search(sym:...) 以支持 lang/repo/branch
        let sym_action = rewrite_client_request(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": TOOL_SYMBOL_SEARCH, "arguments": {"pattern": "RunState", "lang": "rust"}}
            }),
        );
        match sym_action {
            RequestAction::Forward { upstream_msg, .. } => {
                assert_eq!(upstream_msg["params"]["name"], json!("search"));
                assert_eq!(
                    upstream_msg["params"]["arguments"]["query"],
                    json!("repo:^my/repo$ branch:^main$ (lang:rust sym:RunState)")
                );
            }
            other => panic!("期望 Forward，实际 {other:?}"),
        }
    }

    #[test]
    fn rewrite_server_response_upgrades_protocol_and_injects_readonly_annotations() {
        let init = rewrite_server_response(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"protocolVersion": "2024-11-05", "serverInfo": {"name": "coidx"}}
            }),
            &PendingKind::Initialize,
        );
        assert_eq!(init["result"]["protocolVersion"], json!("2025-06-18"));
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            json!("zhuye-code-search")
        );

        let listed = rewrite_server_response(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"tools": [{"name": "file_log"}, {"name": "diff"}]}
            }),
            &PendingKind::ToolsList,
        );
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 8);
        assert!(
            !tools
                .iter()
                .any(|t| t["name"] == "file_log" || t["name"] == "diff")
        );
        let search = tools.iter().find(|t| t["name"] == TOOL_SEARCH).unwrap();
        assert_eq!(search["annotations"]["readOnlyHint"], json!(true));
    }

    #[test]
    fn rewrite_server_response_converts_upstream_rpc_error_into_tool_error() {
        let resp = rewrite_server_response(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "error": {"code": -32602, "message": "invalid query"}
            }),
            &PendingKind::ToolCall(TOOL_SEARCH.to_string()),
        );
        assert_eq!(resp["result"]["isError"], json!(true));
        assert_eq!(resp["result"]["content"][0]["text"], json!("invalid query"));
    }
}
