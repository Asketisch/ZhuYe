//! 文档状态同步。
//!
//! LSP server 拿到的方法(`textDocument/definition` 等)需要
//! `TextDocumentIdentifier` 指向已 `didOpen` 的文档。本 crate 用
//! **懒同步** 策略:调用任意 method 前若 `LspClientInner::docs` 没该 URI,
//! 读盘 → 发 `didOpen` → 记录 version+text。
//!
//! ## 为什么不主动同步全部 open files
//!
//! - 工作区可能有几万文件,主动 `didOpen` 全部既慢又吃内存;
//! - LLM 通常只问一个文件,按需打开足够;
//! - review 修复:文件被外部(Write/Edit 工具)修改后,`ensure_open`
//!   此前因 fast path `contains_key` 直接返回,LSP server 永远看到旧文本。
//!   现记录 didOpen 时的 mtime,变化时走 `didChange`(version+1,全量
//!   sync)刷新 server 视图。
//!
//! ## 版本号
//!
//! LSP `didOpen` / `didChange` 都用单调递增 `version` 字段。didOpen 时
//! version = 1;检测到磁盘变化走 didChange 每次 +1。

use std::path::Path;

use lsp_types::{
    DidChangeTextDocumentParams, TextDocumentContentChangeEvent, TextDocumentItem, Uri,
};
use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::error::LspError;
use crate::session::client::LspClientInner;

/// 单个 LSP server 视角下,一个文档的状态。
#[derive(Debug, Clone)]
pub struct DocumentState {
    /// LSP version:didOpen 用 1,后续 didChange 单调递增。
    pub version: i32,
    /// LSP `TextDocumentItem.languageId`,告诉 server 怎么解析。
    pub language_id: String,
    /// 文档内容(didOpen / 最近一次 didChange 时的快照)。
    pub text: String,
    /// didOpen / 最近一次同步时的文件 mtime(检测外部修改)。
    pub synced_mtime: Option<std::time::SystemTime>,
}

impl LspClientInner {
    /// 调用 method 前确保 server 拿到该文档(没拿到就读盘 + didOpen)。
    ///
    /// `path` 是绝对路径(已跑过 sandbox 校验);`lang_id` 是 routing
    /// 阶段选出来的 `CompiledFilePattern.language_id`。
    ///
    /// 错误路径:`fs::read_to_string` 失败 → `LspError::Io`;`didOpen`
    /// 失败 → `LspError::Call`。
    pub async fn ensure_open(&self, path: &Path, uri: &Uri, lang_id: &str) -> Result<(), LspError> {
        let file = fs::File::open(path).await.map_err(LspError::Spawn)?;
        self.ensure_open_file(file, uri, lang_id).await
    }

    pub(crate) async fn ensure_open_file(
        &self,
        mut file: fs::File,
        uri: &Uri,
        lang_id: &str,
    ) -> Result<(), LspError> {
        // 修复原因/依据：`LspTool::is_concurrency_safe() == true`，并发查询同一未打开文件时会同时
        // 穿透 docs 快路径并发多次 `didOpen(version=1)`。按 URI 串行加锁可消除同文件竞态，
        // 同时不阻塞其他文件的并发查询。
        let uri_lock = self.doc_sync_lock(uri);
        let _sync_guard = uri_lock.lock().await;
        // 快路径:已 open 且 mtime 未变 → 直接返回(短锁拷贝,不跨 await)。
        let synced_mtime: Option<std::time::SystemTime> =
            self.docs.read().get(uri).and_then(|st| st.synced_mtime);
        if let Some(recorded) = synced_mtime {
            let mtime = file.metadata().await.ok().and_then(|m| m.modified().ok());
            if mtime == Some(recorded) {
                return Ok(());
            }
        }
        // 读盘。文件不存在(中间被删除)按 IO 错误处理,call 路径会传 ToolError::Io。
        let meta = file.metadata().await.map_err(LspError::Spawn)?;
        let mtime = meta.modified().ok();
        let mut text = String::new();
        file.read_to_string(&mut text)
            .await
            .map_err(LspError::Spawn)?;
        // 已 open 但磁盘已变 → didChange 全量同步;首次 → didOpen。
        // (先在短语句里 clone 状态,guard 不能活到 await。)
        let existing: Option<DocumentState> = self.docs.read().get(uri).cloned();
        if let Some(st) = existing
            && st.synced_mtime != mtime
        {
            let new_version = st.version + 1;
            use lsp_types::notification::DidChangeTextDocument;
            self.peer
                .notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
                    text_document: lsp_types::VersionedTextDocumentIdentifier {
                        uri: uri.clone(),
                        version: new_version,
                    },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: text.clone(),
                    }],
                })
                .await?;
            self.docs.write().insert(
                uri.clone(),
                DocumentState {
                    version: new_version,
                    language_id: lang_id.to_string(),
                    text,
                    synced_mtime: mtime,
                },
            );
            return Ok(());
        }
        if self.docs.read().contains_key(uri) {
            // 已 open 且 mtime 读取不到差异(如 mtime 不可用),避免重复 didOpen。
            return Ok(());
        }
        let item = TextDocumentItem {
            uri: uri.clone(),
            language_id: lang_id.to_string(),
            // LSP 要求 version ≥ 0,初始 1。
            version: 1,
            text: text.clone(),
        };
        use lsp_types::notification::DidOpenTextDocument;
        self.peer
            .notify::<DidOpenTextDocument>(DidOpenTextDocumentParams {
                text_document: item,
            })
            .await?;
        // 记入 map。
        self.docs.write().insert(
            uri.clone(),
            DocumentState {
                version: 1,
                language_id: lang_id.to_string(),
                text,
                synced_mtime: mtime,
            },
        );
        Ok(())
    }

    /// `textDocument/didClose` 全部已 open 文档。`LspConnectionManager::stop_server`
    /// 关闭 server 前调用,server 收到 close 后释放 AST 内存。
    ///
    /// Best-effort:个别 `didClose` 失败不阻塞 shutdown(`tracing::warn` 即可)。
    pub async fn close_all(&self) {
        use lsp_types::notification::DidCloseTextDocument;
        let to_close: Vec<Uri> = self.docs.read().keys().cloned().collect();
        for uri in to_close {
            let params = DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
            };
            if let Err(e) = self.peer.notify::<DidCloseTextDocument>(params).await {
                tracing::warn!(server = %self.server_name, ?uri, error = %e, "didClose failed");
            }
        }
        self.docs.write().clear();
    }
}

// ── `lsp_types` 重新导出避免 caller 直接 import lsp_types ─────────────

use lsp_types::{DidCloseTextDocumentParams, DidOpenTextDocumentParams};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::session::client::LspClientInner;

    /// 构造一个不连 child 的 `LspClientInner`,只测文档 map 行为。
    fn make_inner() -> LspClientInner {
        LspClientInner::new(
            Arc::new(crate::transport::LspPeer::stub_for_tests()),
            "test".to_string(),
            None,
            lsp_types::ServerCapabilities::default(),
            Duration::from_secs(30),
        )
    }

    #[tokio::test]
    async fn close_all_is_empty_when_no_docs() {
        let inner = make_inner();
        inner.close_all().await;
        assert!(inner.docs.read().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_file_sync_does_not_follow_replaced_directory() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("dir")).unwrap();
        std::fs::write(workspace.path().join("dir/doc.rs"), "inside").unwrap();
        std::fs::write(outside.path().join("doc.rs"), "outside").unwrap();
        let path = workspace.path().join("dir/doc.rs").canonicalize().unwrap();
        let pinned = zhuye_tools::sandbox::open_readonly(&path).unwrap();
        std::fs::rename(workspace.path().join("dir"), workspace.path().join("old")).unwrap();
        symlink(outside.path(), workspace.path().join("dir")).unwrap();

        let (peer, mut receiver) = crate::transport::LspPeer::recording_stub_for_tests();
        let inner = LspClientInner {
            peer: Arc::new(peer),
            ..make_inner()
        };
        let uri: Uri = url::Url::from_file_path(&path)
            .unwrap()
            .as_str()
            .parse()
            .unwrap();
        inner
            .ensure_open_file(
                fs::File::from_std(pinned.file.try_clone().unwrap()),
                &uri,
                "rust",
            )
            .await
            .unwrap();
        let msg = receiver.recv().await.unwrap();
        assert_eq!(msg.params.unwrap()["textDocument"]["text"], "inside");
        assert_eq!(inner.docs.read()[&uri].text, "inside");
    }

    #[test]
    fn document_state_carries_language_id() {
        let st = DocumentState {
            version: 1,
            language_id: "rust".to_string(),
            text: "fn foo() {}".to_string(),
            synced_mtime: None,
        };
        assert_eq!(st.language_id, "rust");
        assert_eq!(st.version, 1);
    }

    #[test]
    fn uri_path_round_trip_uses_file_scheme() {
        use std::str::FromStr;
        // Windows 上 from_file_path 要求带盘符的绝对路径,不能用 /tmp。
        let path = std::env::temp_dir().join("zhuye-lsp-uri-roundtrip.rs");
        let url = url::Url::from_file_path(path).expect("from_file_path");
        let uri = lsp_types::Uri::from_str(url.as_str()).expect("uri parse");
        // lsp_types 0.97 用 fluent_uri::Scheme(无 PartialEq<str>),转字符串比对。
        let scheme = uri.scheme().map(|s| s.to_string());
        assert_eq!(scheme.as_deref(), Some("file"));
    }

    #[tokio::test]
    async fn concurrent_ensure_open_same_uri_sends_did_open_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let uri: Uri = url::Url::from_file_path(&path)
            .unwrap()
            .as_str()
            .parse()
            .unwrap();

        let (peer, mut receiver) = crate::transport::LspPeer::recording_stub_for_tests();
        let inner = Arc::new(LspClientInner {
            peer: Arc::new(peer),
            ..make_inner()
        });

        let collector = tokio::spawn(async move {
            let mut methods = Vec::new();
            while let Some(msg) = receiver.recv().await {
                methods.push(msg.method);
            }
            methods
        });

        let f1 = fs::File::open(&path).await.unwrap();
        let f2 = fs::File::open(&path).await.unwrap();
        let (r1, r2) = tokio::join!(
            inner.ensure_open_file(f1, &uri, "rust"),
            inner.ensure_open_file(f2, &uri, "rust"),
        );
        r1.unwrap();
        r2.unwrap();
        drop(inner);

        let methods = collector.await.unwrap();
        let did_open_count = methods
            .iter()
            .filter(|m| m.as_str() == "textDocument/didOpen")
            .count();
        assert_eq!(
            did_open_count, 1,
            "并发打开同一 URI 仅允许发送一次 didOpen: {methods:?}"
        );
    }
}
