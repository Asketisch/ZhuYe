//! MCP JSON-RPC 2.0 协议派发、`tools_json()` 工具清单与后台异步沉淀队列消费器。
//!
//! 严格与 `zhuye-kms` / `zhuye-git-tools` 保持同一 MCP stdio 协议口径：
//! - `PROTOCOL_VERSION = "2025-06-18"`；
//! - `tools_json()` 为工具定义单一事实源；
//! - 后台 `TurnSettled` 队列经有界通道消费，单条沉淀不阻塞 stdio JSON-RPC 响应。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zhuye_memory::MemoryScope;

use crate::config::{MemoryDistillConfig, resolve_user_data_dir};
use crate::engine::DistillEngine;
use crate::ipc::TurnSettledIpcRequest;
use crate::pipeline::consolidate::consolidate_scope;
use crate::pipeline::distill::distill_text;
use crate::rollout_window::{load_session_window, load_turn_window, resolve_rollout_base};
use crate::staging::StagingStore;
use crate::store_bridge::MemoryStoreBridge;

/// 固定 MCP 协议版本号（与 `zhuye-mcp` / `zhuye-kms` 对齐）。
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// 后台异步沉淀与 MCP 调度上下文。
pub struct DistillService {
    pub cfg: MemoryDistillConfig,
    pub engine: Arc<dyn DistillEngine>,
    pub default_workspace: PathBuf,
    pub user_data_dir: PathBuf,
    pub rollout_base: PathBuf,
    /// 自上次自动整理以来新产生的事实计数，达到 `auto_consolidate_every` 触发建议生成。
    distilled_since_consolidate: AtomicUsize,
    /// 后台已处理回合数统计（供 `memory_distill_status` 观测）。
    background_processed: AtomicU64,
    background_skipped: AtomicU64,
}

impl DistillService {
    pub fn new(
        cfg: MemoryDistillConfig,
        engine: Arc<dyn DistillEngine>,
        default_workspace: PathBuf,
    ) -> Self {
        Self {
            cfg,
            engine,
            default_workspace,
            user_data_dir: resolve_user_data_dir(),
            rollout_base: resolve_rollout_base(),
            distilled_since_consolidate: AtomicUsize::new(0),
            background_processed: AtomicU64::new(0),
            background_skipped: AtomicU64::new(0),
        }
    }

    pub fn with_dirs(
        cfg: MemoryDistillConfig,
        engine: Arc<dyn DistillEngine>,
        default_workspace: PathBuf,
        user_data_dir: PathBuf,
        rollout_base: PathBuf,
    ) -> Self {
        Self {
            cfg,
            engine,
            default_workspace,
            user_data_dir,
            rollout_base,
            distilled_since_consolidate: AtomicUsize::new(0),
            background_processed: AtomicU64::new(0),
            background_skipped: AtomicU64::new(0),
        }
    }

    fn resolve_workspace(&self, arg: Option<&str>) -> PathBuf {
        match arg.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => self.default_workspace.clone(),
        }
    }

    /// 消费单条来自 `TurnSettled` Hook 的后台沉淀任务。
    pub async fn process_background_turn(&self, req: TurnSettledIpcRequest) {
        if !self.cfg.auto_distill_on_turn {
            self.background_skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // 未编译或未配置本地 GGUF 时安静跳过后台沉淀，不报错刷屏。
        if !self.engine.status().ready {
            self.background_skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let ws = if req.workspace.trim().is_empty() {
            self.default_workspace.clone()
        } else {
            PathBuf::from(&req.workspace)
        };
        let window = load_turn_window(
            &self.rollout_base,
            &req.session_id,
            &req.turn_id,
            Some(&req.summary),
        )
        .await;
        if window.chars().count() < self.cfg.min_turn_chars {
            self.background_skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let cfg = self.cfg.clone();
        let engine = Arc::clone(&self.engine);
        let data_dir = self.user_data_dir.clone();
        let session_id = req.session_id.clone();
        let turn_id = req.turn_id.clone();

        let res = tokio::task::spawn_blocking(move || {
            let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
            let staging = StagingStore::for_workspace(&ws, &data_dir);
            let report = distill_text(
                engine.as_ref(),
                &cfg,
                &bridge,
                &staging,
                &window,
                None,
                Some(&session_id),
                Some(&turn_id),
                false,
            )?;
            Ok::<(usize, PathBuf), crate::DistillError>((report.staged + report.written, ws))
        })
        .await;

        match res {
            Ok(Ok((produced, ws))) => {
                self.background_processed.fetch_add(1, Ordering::Relaxed);
                if produced > 0 && self.cfg.auto_consolidate_every > 0 {
                    let prev = self
                        .distilled_since_consolidate
                        .fetch_add(produced, Ordering::Relaxed);
                    if prev + produced >= self.cfg.auto_consolidate_every {
                        self.distilled_since_consolidate.store(0, Ordering::Relaxed);
                        self.run_background_consolidate(ws).await;
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "后台记忆沉淀失败（已忽略，不影响主会话）");
            }
            Err(e) => {
                tracing::warn!(error = %e, "后台记忆沉淀任务 join 异常");
            }
        }
    }

    async fn run_background_consolidate(&self, workspace: PathBuf) {
        let cfg = self.cfg.clone();
        let engine = Arc::clone(&self.engine);
        let data_dir = self.user_data_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let bridge = MemoryStoreBridge::open_with_data_dir(&workspace, &data_dir);
            let staging = StagingStore::for_workspace(&workspace, &data_dir);
            let dry_run = !cfg.auto_apply_consolidate;
            if let Err(e) = consolidate_scope(
                engine.as_ref(),
                &cfg,
                &bridge,
                &staging,
                MemoryScope::Project,
                dry_run,
                dry_run,
            ) {
                tracing::warn!(error = %e, "自动阈值触发语义整理失败（已忽略）");
            }
        })
        .await;
    }
}

/// 在后台顺序消费 IPC 投递过来的 `TurnSettled` 任务队列。
pub async fn run_background_queue(
    service: Arc<DistillService>,
    mut rx: mpsc::Receiver<TurnSettledIpcRequest>,
) {
    while let Some(req) = rx.recv().await {
        service.process_background_turn(req).await;
    }
}

/// 工具清单（MCP `tools/list` 唯一定义处）。
pub fn tools_json() -> Value {
    json!({
        "tools": [
            {
                "name": "memory_distill_status",
                "description": "查看端侧记忆沉淀引擎（GGUF 模型加载状态、硬件加速后端、记忆存储后端、待审候选数量与后台处理计数）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "可选工作区路径（默认当前目录）" }
                    }
                }
            },
            {
                "name": "memory_distill_extract",
                "description": "显式用本地 GGUF 小模型对指定文本（或最新会话回合）沉淀结构化记忆事实并附加中英文检索关键词。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "待提炼的文本或对话摘要（缺省则尝试读取最近回合）" },
                        "scope": { "type": "string", "enum": ["project", "user"], "description": "可选强制归属作用域" },
                        "workspace": { "type": "string", "description": "可选工作区路径" },
                        "dry_run": { "type": "boolean", "description": "为 true 时仅预览抽取结果不落盘（默认 false）" }
                    }
                }
            },
            {
                "name": "memory_distill_digest_session",
                "description": "读取指定（或当前工作区最近）会话的 JSONL rollout，由本地小模型复盘沉淀长期事实、规范与专题知识。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "string", "description": "会话 UUID（缺省自动取当前工作区最新会话）" },
                        "max_turns": { "type": "integer", "description": "最多回看最近 N 轮对话（默认 12）" },
                        "scope": { "type": "string", "enum": ["project", "user"] },
                        "workspace": { "type": "string" },
                        "dry_run": { "type": "boolean" }
                    }
                }
            },
            {
                "name": "memory_distill_consolidate",
                "description": "两阶段语义整理：先用 BM25 将记忆预聚成 2~5 条小簇，再由本地小模型识别冗余合并、矛盾冲突与缺失关键词补充。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "scope": { "type": "string", "enum": ["project", "user"], "description": "整理作用域（默认 project）" },
                        "workspace": { "type": "string" },
                        "dry_run": { "type": "boolean", "description": "仅输出方案不修改记忆库（默认 true）" },
                        "stage_suggestions": { "type": "boolean", "description": "dry_run 时是否将建议写入待审候选箱（默认 false）" }
                    }
                }
            },
            {
                "name": "memory_distill_review",
                "description": "管理待审候选箱：列出（list）、批准写入权威记忆库（approve）或拒绝丢弃（reject）候选事实与整理建议。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "approve", "reject"] },
                        "ids": { "type": "array", "items": { "type": "string" }, "description": "待审项 ID 列表" },
                        "all": { "type": "boolean", "description": "为 true 时批量操作全部待审项" },
                        "workspace": { "type": "string" }
                    },
                    "required": ["action"]
                }
            }
        ]
    })
}

/// 分派单条 JSON-RPC 请求并返回 MCP `result` 对象。
pub async fn handle_request(method: &str, params: &Value, service: &Arc<DistillService>) -> Value {
    match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "serverInfo": {
                "name": "zhuye-memory-distill",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": { "tools": { "listChanged": false } },
        }),
        "tools/list" => tools_json(),
        "tools/call" => dispatch_tool(params, service).await,
        "ping" => json!({}),
        other => json!({
            "content": [{ "type": "text", "text": format!("method not implemented: {other}") }],
            "isError": true,
        }),
    }
}

async fn dispatch_tool(params: &Value, service: &Arc<DistillService>) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let result = match name {
        "memory_distill_status" => tool_status(&args, service).await,
        "memory_distill_extract" => tool_extract(&args, service).await,
        "memory_distill_digest_session" => tool_digest_session(&args, service).await,
        "memory_distill_consolidate" => tool_consolidate(&args, service).await,
        "memory_distill_review" => tool_review(&args, service).await,
        other => Err(format!("unknown tool: {other}")),
    };
    match result {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        }),
        Err(err) => json!({
            "content": [{ "type": "text", "text": err }],
            "isError": true,
        }),
    }
}

fn parse_scope_opt(args: &Value) -> Option<MemoryScope> {
    match args
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("user") | Some("global") => Some(MemoryScope::User),
        Some("project") => Some(MemoryScope::Project),
        _ => None,
    }
}

fn ws_arg(args: &Value, service: &DistillService) -> PathBuf {
    service.resolve_workspace(args.get("workspace").and_then(Value::as_str))
}

async fn tool_status(args: &Value, service: &Arc<DistillService>) -> Result<String, String> {
    let ws = ws_arg(args, service);
    let data_dir = service.user_data_dir.clone();
    let cfg = service.cfg.clone();
    let engine_status = service.engine.status();
    let bg_ok = service.background_processed.load(Ordering::Relaxed);
    let bg_skip = service.background_skipped.load(Ordering::Relaxed);

    let snapshot = tokio::task::spawn_blocking(move || {
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
        let staging = StagingStore::for_workspace(&ws, &data_dir);
        let pending = staging.list().map_or(0, |v| v.len());
        let project_entries = bridge
            .list_entries(MemoryScope::Project, &cfg.agent_type)
            .map_or(0, |v| v.len());
        json!({
            "engine": engine_status,
            "memory_backend": bridge.backend_name(),
            "workspace": ws,
            "project_entries": project_entries,
            "staging_pending": pending,
            "staging_path": staging.path(),
            "write_mode": cfg.write_mode.as_str(),
            "auto_distill_on_turn": cfg.auto_distill_on_turn,
            "enrich_keywords": cfg.enrich_keywords,
            "auto_consolidate_every": cfg.auto_consolidate_every,
            "background_processed": bg_ok,
            "background_skipped": bg_skip,
        })
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| snapshot.to_string()))
}

async fn tool_extract(args: &Value, service: &Arc<DistillService>) -> Result<String, String> {
    let ws = ws_arg(args, service);
    let text_arg = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let input_text = match text_arg {
        Some(t) => t,
        None => {
            let (_, window) = load_session_window(&service.rollout_base, &ws, None, 2).await?;
            window
        }
    };
    if input_text.trim().is_empty() {
        return Err("缺少待沉淀 text，且当前工作区下未找到可用会话记录".into());
    }

    let forced_scope = parse_scope_opt(args);
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cfg = service.cfg.clone();
    let engine = Arc::clone(&service.engine);
    let data_dir = service.user_data_dir.clone();

    let report = tokio::task::spawn_blocking(move || {
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
        let staging = StagingStore::for_workspace(&ws, &data_dir);
        distill_text(
            engine.as_ref(),
            &cfg,
            &bridge,
            &staging,
            &input_text,
            forced_scope,
            None,
            None,
            dry_run,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    Ok(serde_json::to_string_pretty(&report).unwrap_or_default())
}

async fn tool_digest_session(
    args: &Value,
    service: &Arc<DistillService>,
) -> Result<String, String> {
    let ws = ws_arg(args, service);
    let session_arg = args.get("session_id").and_then(Value::as_str);
    let max_turns = args
        .get("max_turns")
        .and_then(Value::as_u64)
        .unwrap_or(12)
        .clamp(1, 32) as usize;
    let (tid, window) =
        load_session_window(&service.rollout_base, &ws, session_arg, max_turns).await?;
    if window.trim().is_empty() {
        return Err(format!("会话 {tid} 中没有可用于沉淀的对话内容"));
    }

    let forced_scope = parse_scope_opt(args);
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cfg = service.cfg.clone();
    let engine = Arc::clone(&service.engine);
    let data_dir = service.user_data_dir.clone();
    let tid_str = tid.to_string();

    let report = tokio::task::spawn_blocking(move || {
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
        let staging = StagingStore::for_workspace(&ws, &data_dir);
        distill_text(
            engine.as_ref(),
            &cfg,
            &bridge,
            &staging,
            &window,
            forced_scope,
            Some(&tid_str),
            None,
            dry_run,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let summary = json!({
        "session_id": tid.to_string(),
        "report": report,
    });
    Ok(serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string()))
}

async fn tool_consolidate(args: &Value, service: &Arc<DistillService>) -> Result<String, String> {
    let ws = ws_arg(args, service);
    let scope = parse_scope_opt(args).unwrap_or(MemoryScope::Project);
    let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
    let stage_suggestions = args
        .get("stage_suggestions")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let cfg = service.cfg.clone();
    let engine = Arc::clone(&service.engine);
    let data_dir = service.user_data_dir.clone();

    let report = tokio::task::spawn_blocking(move || {
        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
        let staging = StagingStore::for_workspace(&ws, &data_dir);
        consolidate_scope(
            engine.as_ref(),
            &cfg,
            &bridge,
            &staging,
            scope,
            dry_run,
            stage_suggestions,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    Ok(serde_json::to_string_pretty(&report).unwrap_or_default())
}

async fn tool_review(args: &Value, service: &Arc<DistillService>) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("缺少 action 参数 (list|approve|reject)")?
        .to_ascii_lowercase();
    let ids: Vec<String> = args
        .get("ids")
        .and_then(Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        });
    let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
    let ws = ws_arg(args, service);
    let data_dir = service.user_data_dir.clone();
    let cfg = service.cfg.clone();

    tokio::task::spawn_blocking(move || {
        let staging = StagingStore::for_workspace(&ws, &data_dir);
        match action.as_str() {
            "list" => {
                let items = staging.list().map_err(|e| e.to_string())?;
                let payload = json!({
                    "count": items.len(),
                    "items": items,
                });
                Ok(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()))
            }
            "approve" => {
                if !all && ids.is_empty() {
                    return Err("approve 需传入 ids 或设置 all=true".into());
                }
                let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data_dir);
                let report = staging
                    .approve(&ids, all, &bridge, &cfg.agent_type, cfg.enrich_keywords)
                    .map_err(|e| e.to_string())?;
                Ok(serde_json::to_string_pretty(&report).unwrap_or_default())
            }
            "reject" => {
                if !all && ids.is_empty() {
                    return Err("reject 需传入 ids 或设置 all=true".into());
                }
                let report = staging.reject(&ids, all).map_err(|e| e.to_string())?;
                Ok(serde_json::to_string_pretty(&report).unwrap_or_default())
            }
            other => Err(format!("未知 review action: {other}")),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::StubEngine;

    #[tokio::test]
    async fn mcp_tools_list_and_extract_review_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("home");
        let rollout = data.join("sessions");
        std::fs::create_dir_all(&ws).unwrap();

        let stub = Arc::new(StubEngine::from_json_values(vec![serde_json::json!({
            "facts": [{
                "key": "release-rule",
                "content": "记忆插件单独打包发布，不跟主 agent 同步发版",
                "layer": "procedural",
                "scope": "project",
                "keywords": ["插件发布", "memory-distill"],
                "topic": "",
                "confidence": 0.95
            }]
        })]));

        let service = Arc::new(DistillService::with_dirs(
            MemoryDistillConfig::default(),
            stub,
            ws.clone(),
            data.clone(),
            rollout,
        ));

        let init = handle_request("initialize", &Value::Null, &service).await;
        assert_eq!(init["serverInfo"]["name"], "zhuye-memory-distill");

        let list = handle_request("tools/list", &Value::Null, &service).await;
        assert_eq!(
            list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["name"].as_str())
                .count(),
            5
        );

        let extract_resp = handle_request(
            "tools/call",
            &json!({
                "name": "memory_distill_extract",
                "arguments": {
                    "text": "经团队确认：memory-distill 作为独立插件包发布，不跟随主 agent 同步发版。",
                    "workspace": ws.display().to_string()
                }
            }),
            &service,
        )
        .await;
        assert_eq!(extract_resp["isError"], false);

        let review_resp = handle_request(
            "tools/call",
            &json!({
                "name": "memory_distill_review",
                "arguments": { "action": "approve", "all": true }
            }),
            &service,
        )
        .await;
        assert_eq!(review_resp["isError"], false);

        let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data);
        let entries = bridge
            .list_entries(MemoryScope::Project, "default")
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "release-rule");
    }
}
