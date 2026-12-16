//! LSP 连接生命周期管理:`start_server` / `reload` / `shutdown`。
//!
//! 镜像 `zhuye_mcp::McpConnectionManager` 的结构,但去掉了
//! HTTP 路径(LSP 几乎都走 stdio)。
//!
//! ## 启动流程
//!
//! 1. `LspPeer::spawn_with_caps(...)` 启子进程 + 跑 `initialize` 握手,
//!    拿到 `ServerCapabilities` + `ServerInfo`。
//! 2. 构造 `LspClientInner`(持有 peer + docs map + cancel token)。
//! 3. 插 `handles: HashMap<name, LspServerHandle>`。
//! 4. 推 `LspLifecycleEvent::Started { server, methods, language_ids }`。
//!
//! ## 关闭流程(`stop_server`)
//!
//! 1. 从 handles 移除 entry。
//! 2. `close_all` 把已 open 文档批量 `didClose`(best-effort)。
//! 3. `inner.cancel.cancel()` → reader/writer task 退出 → child drop →
//!    `kill_on_drop` 杀子进程。
//! 4. 推 `LspLifecycleEvent::Stopped`。
//!
//! ## 重载流程(`reload`)
//!
//! Phase A 不做 hot reload,仅返回 diff 报告;Phase B 接入 `handle_reload`。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};

use crate::LspServerConfig;
use crate::error::LspError;
use crate::protocol::diagnostics::DiagnosticRegistry;
use crate::session::client::LspClientInner;
use crate::transport::LspPeer;

/// LSP server 在 manager 中的 entry。
///
/// 持有 client + 元数据,`LspTool::execute` 通过 `manager.get_handle(name)`
/// 拿 `Arc<LspClientInner>` 调 method。
pub struct LspServerHandle {
    pub server_name: String,
    pub client: Arc<LspClientInner>,
    /// 从 `ServerCapabilities` 推出来的 method 列表(给 TUI status_bar / CLI 展示用)。
    pub supported_methods: Vec<String>,
    /// 从 `file_patterns` 聚合的 language_id 列表。
    pub language_ids: Vec<String>,
    /// 启动用配置,reload diff 用。
    pub startup_config: LspServerConfig,
}

/// 生命周期事件,推到 `exec` 后转 `EventMsg::LspServerStarted/Failed`。
#[derive(Debug, Clone)]
pub enum LspLifecycleEvent {
    Started {
        server: String,
        methods: Vec<String>,
        language_ids: Vec<String>,
    },
    Failed {
        server: String,
        error: String,
        /// Phase A 永远为 `false`(LSP 不自动重连,配置错就让用户修)。
        will_retry: bool,
    },
    Stopped {
        server: String,
    },
}

/// 集中管理器。
///
/// 单例由 `bootstrap_lsp` 构造,`LspTool` 持有 `Arc<LspConnectionManager>`。
pub struct LspConnectionManager {
    handles: Arc<RwLock<HashMap<String, LspServerHandle>>>,
    event_tx: mpsc::Sender<LspLifecycleEvent>,
    /// Phase B:被动缓存各 server 推送的 publishDiagnostics。
    diagnostics: Arc<DiagnosticRegistry>,
}

impl LspConnectionManager {
    /// 构造 manager(不启动任何 server)。
    pub fn new(event_tx: mpsc::Sender<LspLifecycleEvent>) -> Self {
        Self {
            handles: Arc::new(RwLock::new(HashMap::new())),
            event_tx,
            diagnostics: Arc::new(DiagnosticRegistry::new()),
        }
    }

    /// 诊断注册表(跨 server 共享)。
    pub fn diagnostics(&self) -> Arc<DiagnosticRegistry> {
        self.diagnostics.clone()
    }

    /// 当前在跑的 server 名（自动过滤已取消退出的死实例）。
    pub async fn server_names(&self) -> Vec<String> {
        self.handles
            .read()
            .await
            .iter()
            .filter(|(_, h)| !h.client.cancel.is_cancelled())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// 拿一个 server 的 client(`LspTool::execute` 用；若实例已异常退出则返回 `None`)。
    pub async fn get_client(&self, name: &str) -> Option<Arc<LspClientInner>> {
        self.handles
            .read()
            .await
            .get(name)
            .filter(|h| !h.client.cancel.is_cancelled())
            .map(|h| h.client.clone())
    }

    /// 拿所有活跃 handle(`zhuye lsp list` CLI 用)。
    pub async fn all_handles(&self) -> Vec<LspServerHandle> {
        self.handles
            .read()
            .await
            .values()
            .filter(|h| !h.client.cancel.is_cancelled())
            .map(|h| LspServerHandle {
                server_name: h.server_name.clone(),
                client: h.client.clone(),
                supported_methods: h.supported_methods.clone(),
                language_ids: h.language_ids.clone(),
                startup_config: h.startup_config.clone(),
            })
            .collect()
    }

    /// 启动一个 LSP server,跑完 initialize 握手。
    ///
    /// 错误路径返回 `LspError::Spawn`(子进程 spawn 失败)或
    /// `LspError::Initialize`(握手失败)。任一阶段都推
    /// `LspLifecycleEvent::Failed { will_retry: false }`。
    pub async fn start_server(&self, cfg: LspServerConfig) -> Result<LspServerHandle, LspError> {
        let name = cfg.name.clone();
        let root_uri = cfg.root_uri.as_ref();
        let init_options = cfg.initialization_options.as_ref();
        // spawn peer + initialize 握手。
        let (peer, capabilities, server_info) = match LspPeer::spawn_with_caps(
            &cfg.command,
            &cfg.args,
            &cfg.env,
            root_uri,
            init_options,
            Some(self.diagnostics.clone()),
            cfg.timeout,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                let _ = self
                    .event_tx
                    .send(LspLifecycleEvent::Failed {
                        server: name.clone(),
                        error: format!("{e}"),
                        will_retry: false,
                    })
                    .await;
                return Err(e);
            }
        };
        let inner = Arc::new(LspClientInner::new(
            peer,
            name.clone(),
            server_info,
            capabilities,
            cfg.timeout,
        ));
        let supported_methods: Vec<String> = inner
            .supported_methods()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        let language_ids: Vec<String> = cfg
            .patterns
            .iter()
            .map(|p| p.language_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let handle = LspServerHandle {
            server_name: name.clone(),
            client: inner,
            supported_methods: supported_methods.clone(),
            language_ids: language_ids.clone(),
            startup_config: cfg,
        };
        // 插 map 并启动异常退出监听：若子进程非正常退出导致 peer cancel，自动摘除死句柄并补发 Stopped 事件。
        {
            let mut handles = self.handles.write().await;
            handles.insert(
                name.clone(),
                LspServerHandle {
                    server_name: handle.server_name.clone(),
                    client: handle.client.clone(),
                    supported_methods: handle.supported_methods.clone(),
                    language_ids: handle.language_ids.clone(),
                    startup_config: handle.startup_config.clone(),
                },
            );
        }
        {
            let handles = Arc::clone(&self.handles);
            let event_tx = self.event_tx.clone();
            let watched_client = Arc::clone(&handle.client);
            let srv_name = name.clone();
            // 修复原因/依据：此前 reader_loop 遇到子进程 EOF 仅触发 peer.cancel，
            // 未通知 LspConnectionManager 摘除死句柄，导致后续 LspTool 调用长期命中失效实例报错。
            tokio::spawn(async move {
                watched_client.cancel.cancelled().await;
                let evicted = {
                    let mut map = handles.write().await;
                    if map
                        .get(&srv_name)
                        .is_some_and(|entry| Arc::ptr_eq(&entry.client, &watched_client))
                    {
                        map.remove(&srv_name);
                        true
                    } else {
                        false
                    }
                };
                if evicted {
                    let _ = event_tx
                        .send(LspLifecycleEvent::Stopped { server: srv_name })
                        .await;
                }
            });
        }
        // 推 Started 事件。
        let _ = self
            .event_tx
            .send(LspLifecycleEvent::Started {
                server: name,
                methods: supported_methods,
                language_ids,
            })
            .await;
        Ok(handle)
    }

    /// 关掉一个 server。返回被注销的 entry 名字(给 caller 反注册用)。
    pub async fn stop_server(&self, name: &str) -> Option<String> {
        let entry = {
            let mut handles = self.handles.write().await;
            handles.remove(name)?
        };
        // 1. close_all docs(best-effort,尽力而为)
        entry.client.close_all().await;
        // 2. 优雅退出:review 修复 —— 此前注释承诺"shutdown + exit 由
        // stop_server 在结束时发",实现却直接 cancel 强杀。按 LSP 规范
        // 依次发 `shutdown` request(带超时)与 `exit` notification,
        // best-effort:server 无响应时超时后仍走 cancel 强杀。
        {
            // 注:`LspPeer::request` / `notify` 是固有方法,泛型参数实现
            // lsp_types 的 Request / Notification trait 即可,无需 trait 导入。
            use lsp_types::request::Shutdown;
            let peer = entry.client.peer.clone();
            let graceful = async {
                peer.request::<Shutdown>(()).await?;
                // lsp-types 0.97:`Exit` 的 Params 是 `()`。
                peer.notify::<lsp_types::notification::Exit>(()).await
            };
            let _ = tokio::time::timeout(entry.client.timeout, graceful)
                .await
                .inspect_err(|_| {
                    tracing::warn!(server = name, "LSP 优雅 shutdown 超时,回退强杀");
                });
        }
        // 3. cancel client 与 peer(child_cancel) → 子进程 drop → kill_on_drop 杀进程。
        // 修复原因/依据:stop_server 超时后必须显式触发 peer.cancel(child_cancel),确保即使
        // 调用方用孤立 token 构造 LspClientInner 也能终止僵死 LSP 子进程。
        entry.client.cancel.cancel();
        entry.client.peer.cancel.cancel();
        // 4. event(事件)
        let _ = self
            .event_tx
            .send(LspLifecycleEvent::Stopped {
                server: name.to_string(),
            })
            .await;
        Some(name.to_string())
    }

    /// 优雅 shutdown 所有 server。`exec` 在主进程退出前调,
    /// 让 stdio 子进程收到 cancel 而不是被 `kill_on_drop` 强杀。
    pub async fn shutdown(&self) {
        let names: Vec<String> = self.handles.read().await.keys().cloned().collect();
        for name in names {
            let _ = self.stop_server(&name).await;
        }
    }

    /// 热重载 diff 算法：按 server 名比对 `added` / `removed` / `changed`，真正停用移除项、
    /// 重启变更项、启动新增项，并由 `exec::handle_reload` 接入配置热重载。
    pub async fn reload(&self, new_configs: Vec<LspServerConfig>) -> Result<ReloadDiff, LspError> {
        let new_names: HashSet<String> = new_configs.iter().map(|c| c.name.clone()).collect();
        let old_snapshots: Vec<(String, LspServerConfig)> = {
            let handles = self.handles.read().await;
            handles
                .values()
                .map(|h| (h.server_name.clone(), h.startup_config.clone()))
                .collect()
        };
        let old_names: HashSet<String> = old_snapshots.iter().map(|(n, _)| n.clone()).collect();

        // 1. 清理被移除的 server。
        let mut removed = Vec::new();
        for name in &old_names {
            if !new_names.contains(name) && self.stop_server(name).await.is_some() {
                removed.push(name.clone());
            }
        }
        removed.sort();

        // 2. 重启关键配置字段发生变化的 server（逐台停旧再启新）。
        let new_by_name: HashMap<String, &LspServerConfig> =
            new_configs.iter().map(|c| (c.name.clone(), c)).collect();
        let mut changed = Vec::new();
        for (name, old_cfg) in &old_snapshots {
            if let Some(new_cfg) = new_by_name.get(name)
                && !lsp_config_unchanged(old_cfg, new_cfg)
            {
                tracing::info!(server = %name, "LSP server config changed, restarting");
                let _ = self.stop_server(name).await;
                if let Err(e) = self.start_server((*new_cfg).clone()).await {
                    tracing::warn!(server = %name, error = %e, "LSP server failed to restart after config change");
                }
                changed.push(name.clone());
            }
        }
        changed.sort();

        // 3. 启动新增的 server（diff 语义记录全部新增配置名，单台启动失败仅记警告）。
        let mut added = Vec::new();
        for cfg in new_configs {
            if !old_names.contains(&cfg.name) {
                let server_name = cfg.name.clone();
                if let Err(e) = self.start_server(cfg).await {
                    tracing::warn!(server = %server_name, error = %e, "LSP server failed to start on reload add");
                }
                added.push(server_name);
            }
        }
        added.sort();

        Ok(ReloadDiff {
            added,
            removed,
            changed,
        })
    }
}

/// 判断两份 [`LspServerConfig`] 是否在运行期关键字段上完全一致（包含 `pattern_str` 与 `language_id`）。
fn lsp_config_unchanged(old: &LspServerConfig, new: &LspServerConfig) -> bool {
    old.command == new.command
        && old.args == new.args
        && old.env == new.env
        && old.root_uri == new.root_uri
        && old.initialization_options == new.initialization_options
        && old.timeout == new.timeout
        && old.patterns.len() == new.patterns.len()
        && old
            .patterns
            .iter()
            .zip(new.patterns.iter())
            .all(|(a, b)| a.pattern_str == b.pattern_str && a.language_id == b.language_id)
}

/// `reload` diff 结果。
#[derive(Debug, Clone, Default)]
pub struct ReloadDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn make_cfg(name: &str) -> LspServerConfig {
        use crate::config::CompiledFilePattern;
        use std::collections::HashMap;
        LspServerConfig {
            name: name.to_string(),
            command: "nonexistent-binary".to_string(),
            args: vec![],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(30),
        }
    }

    #[tokio::test]
    async fn start_server_with_bad_binary_emits_failed_event() {
        let (tx, mut rx) = mpsc::channel::<LspLifecycleEvent>(8);
        let mgr = LspConnectionManager::new(tx);
        let cfg = make_cfg("rust");
        let r = mgr.start_server(cfg).await;
        assert!(r.is_err());
        // 失败事件被推。
        let evt = rx.try_recv().expect("failed event");
        match evt {
            LspLifecycleEvent::Failed {
                server, will_retry, ..
            } => {
                assert_eq!(server, "rust");
                assert!(!will_retry);
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_names_initially_empty() {
        let (tx, _rx) = mpsc::channel(8);
        let mgr = LspConnectionManager::new(tx);
        assert!(mgr.server_names().await.is_empty());
    }

    #[tokio::test]
    async fn reload_diff_reports_added_removed() {
        let (tx, _rx) = mpsc::channel(8);
        let mgr = LspConnectionManager::new(tx);
        let diff = mgr
            .reload(vec![make_cfg("rust"), make_cfg("go")])
            .await
            .unwrap();
        let mut added = diff.added.clone();
        added.sort();
        assert_eq!(added, vec!["go".to_string(), "rust".to_string()]);
        assert!(diff.removed.is_empty());
        assert!(diff.changed.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_server_timeout_kills_unresponsive_child_process() {
        use crate::config::CompiledFilePattern;
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("lsp.pid");
        // 假 LSP server:应答 initialize 握手后忽略 shutdown 并长时间 sleep。
        let script = r#"
import json, os, sys, time
pid_path = sys.argv[1]
with open(pid_path, "w") as f:
    f.write(str(os.getpid()))
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n).decode("utf-8"))
req = read_msg()
resp = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"capabilities": {}}}).encode("utf-8")
sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode("ascii") + resp)
sys.stdout.buffer.flush()
time.sleep(30)
"#;
        let cfg = LspServerConfig {
            name: "hung".to_string(),
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                script.to_string(),
                pid_file.display().to_string(),
            ],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            // 修复原因/依据: Rosetta 仿真或高负载 runner 下拉起 python3 与完成 initialize 握手
            // 易超过 200ms；脚本内 sleep(30) 长达 30s，放宽到 2s 仍可确定性验证 stop_server 超时强杀。
            timeout: Duration::from_secs(2),
        };
        let (tx, _rx) = mpsc::channel(8);
        let mgr = LspConnectionManager::new(tx);
        let _handle = mgr.start_server(cfg).await.expect("initialize 应成功");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        let stopped = mgr.stop_server("hung").await;
        assert_eq!(stopped.as_deref(), Some("hung"));
        // 后台 task 收到 cancel 后 drop Child 触发 kill_on_drop,短时间内进程必须消失。
        let pid_arg = pid.to_string();
        let mut alive = true;
        for _ in 0..40 {
            let still_running = std::process::Command::new("kill")
                .args(["-0", &pid_arg])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !still_running {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !alive,
            "stop_server 超时回退必须杀死僵死 LSP 子进程 pid={pid}"
        );
    }

    /// 验证 `reload` 能真正启动新增 server、重启配置变更项并停止被移除项。
    #[tokio::test]
    async fn reload_starts_added_restarts_changed_and_stops_removed_servers() {
        use crate::config::CompiledFilePattern;
        use std::collections::HashMap;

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
        let mk_cfg = |name: &str, glob: &str| LspServerConfig {
            name: name.to_string(),
            command: "python3".to_string(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile(glob, "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(5),
        };

        let (tx, _rx) = mpsc::channel(16);
        let mgr = LspConnectionManager::new(tx);

        // 1. reload added=["srv_a"]
        let d1 = mgr.reload(vec![mk_cfg("srv_a", "**/*.rs")]).await.unwrap();
        assert_eq!(d1.added, vec!["srv_a"]);
        assert!(d1.removed.is_empty());
        assert!(d1.changed.is_empty());
        assert!(mgr.get_client("srv_a").await.is_some());

        // 2. reload changed=["srv_a"], added=["srv_b"]
        let d2 = mgr
            .reload(vec![
                mk_cfg("srv_a", "**/*.toml"),
                mk_cfg("srv_b", "**/*.py"),
            ])
            .await
            .unwrap();
        assert_eq!(d2.changed, vec!["srv_a"]);
        assert_eq!(d2.added, vec!["srv_b"]);
        assert!(mgr.get_client("srv_a").await.is_some());
        assert!(mgr.get_client("srv_b").await.is_some());

        // 3. reload removed=["srv_a"], keep "srv_b"
        let d3 = mgr.reload(vec![mk_cfg("srv_b", "**/*.py")]).await.unwrap();
        assert_eq!(d3.removed, vec!["srv_a"]);
        assert!(mgr.get_client("srv_a").await.is_none());
        assert!(mgr.get_client("srv_b").await.is_some());

        mgr.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn server_request_workspace_configuration_answered_without_stalling() {
        use crate::config::CompiledFilePattern;
        use std::collections::HashMap;

        // Server 收到 initialized 后主动下发整数 id + 字符串 id 的 Server->Client 请求，
        // 必须收到正确的 JSON-RPC 2.0 响应后才回复客户端的 hover 请求。
        let script = r#"
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n).decode("utf-8"))

def send_msg(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

init = read_msg()
send_msg({"jsonrpc": "2.0", "id": init["id"], "result": {"capabilities": {"hoverProvider": True}}})
inited = read_msg()
assert inited["method"] == "initialized"

# 1. Server->Client 请求 1：id=2 与下一客户端请求可能撞号；要求返回等长 [null, null]
send_msg({
    "jsonrpc": "2.0",
    "id": 2,
    "method": "workspace/configuration",
    "params": {"items": [{"section": "a"}, {"section": "b"}]}
})
# 2. Server->Client 请求 2：字符串 id
send_msg({
    "jsonrpc": "2.0",
    "id": "srv-progress-1",
    "method": "window/workDoneProgress/create",
    "params": {"token": "t1"}
})

got_replies = {}
pending_hover = None
while len(got_replies) < 2 or pending_hover is None:
    msg = read_msg()
    if msg is None:
        sys.exit(1)
    if "method" not in msg and "id" in msg:
        got_replies[msg["id"]] = msg
    elif msg.get("method") == "textDocument/hover":
        pending_hover = msg
    elif "id" in msg:
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
        if msg.get("method") == "shutdown":
            sys.exit(0)

assert got_replies[2]["result"] == [None, None], got_replies[2]
assert got_replies["srv-progress-1"]["result"] is None, got_replies["srv-progress-1"]
send_msg({
    "jsonrpc": "2.0",
    "id": pending_hover["id"],
    "result": {"contents": "srv-req-ok"}
})

while True:
    msg = read_msg()
    if msg is None:
        break
    if msg.get("method") == "shutdown" and "id" in msg:
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": None})
        break
"#;
        let cfg = LspServerConfig {
            name: "srv-req".into(),
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(2),
        };
        let (tx, _rx) = mpsc::channel(8);
        let mgr = LspConnectionManager::new(tx);
        let handle = mgr.start_server(cfg).await.expect("start_server");
        let uri: lsp_types::Uri = "file:///tmp/srv_req.rs".parse().unwrap();
        let hover = crate::protocol::methods::invoke_hover(
            &handle.client,
            &uri,
            lsp_types::Position::new(0, 0),
        )
        .await
        .expect("Server->Client 请求得到响应后 hover 必须成功");
        assert!(format!("{hover:?}").contains("srv-req-ok"));
        mgr.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_server_exit_evicts_dead_handle_and_emits_stopped() {
        use crate::config::CompiledFilePattern;
        use std::collections::HashMap;

        let script = r#"
import json, sys, time
headers = {}
while True:
    line = sys.stdin.buffer.readline()
    if not line or line in (b"\r\n", b"\n"):
        break
    k, v = line.decode("ascii").split(":", 1)
    headers[k.strip().lower()] = v.strip()
n = int(headers.get("content-length", "0"))
req = json.loads(sys.stdin.buffer.read(n).decode("utf-8"))
resp = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"capabilities": {}}}).encode("utf-8")
sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode("ascii") + resp)
sys.stdout.buffer.flush()
time.sleep(0.05)
sys.exit(1)
"#;
        let cfg = LspServerConfig {
            name: "crash-mock".into(),
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: HashMap::new(),
            patterns: vec![CompiledFilePattern::compile("**/*.rs", "rust").unwrap()],
            root_uri: None,
            initialization_options: None,
            timeout: Duration::from_secs(3),
        };
        let (tx, mut rx) = mpsc::channel(8);
        let mgr = LspConnectionManager::new(tx);
        mgr.start_server(cfg).await.unwrap();

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            mgr.get_client("crash-mock").await.is_none(),
            "服务端异常退出后死 handle 必须被剔除"
        );
        assert!(mgr.server_names().await.is_empty());

        let mut saw_stopped = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, LspLifecycleEvent::Stopped { ref server } if server == "crash-mock") {
                saw_stopped = true;
            }
        }
        assert!(saw_stopped, "服务端意外退出后应补发 Stopped 事件");
    }
}
