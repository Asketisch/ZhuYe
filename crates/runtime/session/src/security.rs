//! 会话级密钥访问与不可绕过审计日志接线（基于 `secrets` 与 `audit`）。
//!
//! 为 `exec`（headless / serve）、`zhuye`（Builder）与桌面宿主提供统一安全底座：
//! 1. 根据会话是否启用持久化，构造文件版（`<data_dir>/audit.jsonl`）或内存版 `AuditLog`；
//! 2. 解析 `secret://<entry>` 引用并强制经 `AuditLog` 留下脱敏指纹审计记录（`AuditKind::SecretAccess`）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zhuye_audit::{AuditEntry, AuditKind, AuditLog, AuditOutcome, VecSink};
use zhuye_config::{SecretsBackendKind, SecretsSection};
use zhuye_secrets::{
    CommandProvider, EnvProvider, FileProvider, ProviderChain, ProviderError, SecretError,
    SecretProvider, SecretStore, parse_secret_uri,
};

/// 构造仅存活于内存的 `AuditLog`（供无持久化 Builder 与单元测试使用）。
pub fn in_memory_audit_log() -> Arc<AuditLog> {
    Arc::new(AuditLog::new(Arc::new(VecSink::default())))
}

/// 打开会话级持久化审计日志（fail-closed 版本）。
///
/// `audit_dir` 为 `None` 时返回内存日志（供显式 ephemeral / 无持久化测试使用）；
/// 为 `Some(dir)` 时若 `<dir>/audit.jsonl` 打开失败直接返回 `Err`，禁止静默回退内存丢失审计链。
pub fn try_open_session_audit_log(audit_dir: Option<&Path>) -> std::io::Result<Arc<AuditLog>> {
    let Some(dir) = audit_dir else {
        return Ok(in_memory_audit_log());
    };
    AuditLog::open(dir).map(Arc::new)
}

/// 遗留/测试兼容入口：打开会话级审计日志，打开失败时显式告警并回退内存日志。
///
/// 生产持久化会话入口（`exec` / `serve` / `rollout_enabled=true` 的 `Builder`）**必须**使用
/// [`try_open_session_audit_log`] 做到 fail-closed，禁止静默降级丢失审计链。
pub fn open_session_audit_log(audit_dir: Option<&Path>) -> Arc<AuditLog> {
    let Some(dir) = audit_dir else {
        return in_memory_audit_log();
    };
    match AuditLog::open(dir) {
        Ok(log) => Arc::new(log),
        Err(e) => {
            tracing::warn!(
                dir = %dir.display(),
                error = %e,
                "打开持久化审计日志失败，已回退内存审计通道"
            );
            in_memory_audit_log()
        }
    }
}

/// 解析默认用户数据目录下的加密密钥存储目录（`$ZHUYE_HOME/secrets` 或 `~/.zhuye/secrets`）。
pub fn default_secrets_dir() -> PathBuf {
    zhuye_config::paths::data_path_or_relative(&["secrets"])
}

fn file_store_provider(dir: PathBuf) -> FileProvider {
    let dir_get = dir.clone();
    let dir_set = dir.clone();
    let dir_del = dir;
    FileProvider::new(
        Box::new(move |key| {
            let store = SecretStore::open(&dir_get)
                .map_err(|e| ProviderError::Unavailable(e.to_string()))?;
            store.get(key).map_err(|e| ProviderError::LookupFailed {
                key: key.to_string(),
                detail: e.to_string(),
            })
        }),
        Box::new(move |key, val| {
            let store = SecretStore::open(&dir_set)
                .map_err(|e| ProviderError::Unavailable(e.to_string()))?;
            store.set(key, val).map_err(|e| ProviderError::StoreFailed {
                key: key.to_string(),
                detail: e.to_string(),
            })
        }),
        Box::new(move |key| {
            let store = SecretStore::open(&dir_del)
                .map_err(|e| ProviderError::Unavailable(e.to_string()))?;
            store
                .delete(key)
                .map(|_| ())
                .map_err(|e| ProviderError::DeleteFailed {
                    key: key.to_string(),
                    detail: e.to_string(),
                })
        }),
    )
}

/// 根据 `[secrets]` 配置构造凭据读取链（`file` / `keychain` / `chain`）。
pub fn build_secret_chain(
    secrets_cfg: Option<&SecretsSection>,
    secrets_dir: Option<&Path>,
    env_probe_key: Option<&str>,
) -> (ProviderChain, PathBuf) {
    let dir = secrets_cfg
        .and_then(|s| s.dir.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| secrets_dir.map(Path::to_path_buf))
        .unwrap_or_else(default_secrets_dir);
    let mode = secrets_cfg.map_or_default(|s| s.backend);
    let mut providers: Vec<Box<dyn zhuye_secrets::SecretProvider>> = Vec::new();
    match mode {
        SecretsBackendKind::File => {
            providers.push(Box::new(file_store_provider(dir.clone())));
        }
        SecretsBackendKind::Keychain => {
            if let Some(kc) = CommandProvider::os_keychain_default() {
                providers.push(Box::new(kc));
            }
        }
        SecretsBackendKind::Chain => {
            let prefix = secrets_cfg
                .and_then(|s| s.env_prefix.as_deref())
                .unwrap_or("ZHUYE_SECRET_");
            let env_provider = match env_probe_key {
                Some(k) => EnvProvider::from_process(prefix, &[k]),
                None => EnvProvider::from_process(prefix, &[]),
            };
            providers.push(Box::new(env_provider));
            if let Some(kc) = CommandProvider::os_keychain_default()
                && kc.available()
            {
                providers.push(Box::new(kc));
            }
            providers.push(Box::new(file_store_provider(dir.clone())));
        }
    }
    (ProviderChain::new(providers), dir)
}

/// 若配置值为 `secret://<key>` 引用，则经加密存储（默认文件库或 `[secrets]` 配置的钥匙串/级联链）读取真实值，
/// 并强制经 `AuditLog` 留下脱敏指纹审计记录；普通字符串原样透传。
pub fn resolve_secret_reference(
    raw_or_uri: &str,
    secrets_dir: Option<&Path>,
    audit: Option<&AuditLog>,
) -> Result<String, SecretError> {
    resolve_secret_reference_with_config(raw_or_uri, None, secrets_dir, audit)
}

/// 同 [`resolve_secret_reference`]，额外接受 `[secrets]` 后端配置（`file` / `keychain` / `chain`）。
pub fn resolve_secret_reference_with_config(
    raw_or_uri: &str,
    secrets_cfg: Option<&SecretsSection>,
    secrets_dir: Option<&Path>,
    audit: Option<&AuditLog>,
) -> Result<String, SecretError> {
    let Some(entry_key) = parse_secret_uri(raw_or_uri) else {
        return Ok(raw_or_uri.to_string());
    };
    let mode = secrets_cfg.map_or_default(|s| s.backend);
    if matches!(mode, SecretsBackendKind::File)
        && secrets_cfg.and_then(|s| s.dir.as_deref()).is_none()
    {
        let dir = secrets_dir.map_or_else(default_secrets_dir, Path::to_path_buf);
        let store = SecretStore::open(&dir)?;
        let value = store.get(entry_key)?;
        let (outcome, found) = match &value {
            Some(_) => (AuditOutcome::Allowed, true),
            None => (AuditOutcome::Failed, false),
        };
        if let Some(log) = audit {
            // 修复原因/依据：秘钥读取属于高敏访问，审计落盘失败必须 fail-closed 拒绝返回明文密钥。
            log.record(AuditEntry {
                kind: AuditKind::SecretAccess,
                subject: format!("secret://{entry_key}"),
                outcome,
                detail: serde_json::json!({
                    "entry": entry_key,
                    "found": found,
                    "backend": "file",
                    "store_dir": dir.display().to_string(),
                }),
            })
            .map_err(|e| SecretError::Corrupt(format!("secret audit log failed: {e}")))?;
        }
        return value
            .ok_or_else(|| SecretError::Corrupt(format!("secret entry '{entry_key}' not found")));
    }

    let (chain, dir) = build_secret_chain(secrets_cfg, secrets_dir, Some(entry_key));
    let resolved = chain.get(entry_key).map_err(|e| match e {
        ProviderError::Unavailable(msg) => {
            SecretError::Corrupt(format!("secret backend unavailable: {msg}"))
        }
        ProviderError::LookupFailed { detail, .. } => SecretError::Corrupt(detail),
        other => SecretError::Corrupt(other.to_string()),
    })?;
    let (outcome, found, backend_name, value) = match resolved {
        Some((kind, val)) => (AuditOutcome::Allowed, true, format!("{kind:?}"), Some(val)),
        None => (AuditOutcome::Failed, false, format!("{mode:?}"), None),
    };
    if let Some(log) = audit {
        // 修复原因/依据：同文件后端路径，审计失败时拒绝放行密钥值。
        log.record(AuditEntry {
            kind: AuditKind::SecretAccess,
            subject: format!("secret://{entry_key}"),
            outcome,
            detail: serde_json::json!({
                "entry": entry_key,
                "found": found,
                "backend": backend_name,
                "store_dir": dir.display().to_string(),
            }),
        })
        .map_err(|e| SecretError::Corrupt(format!("secret audit log failed: {e}")))?;
    }
    value.ok_or_else(|| SecretError::Corrupt(format!("secret entry '{entry_key}' not found")))
}

/// 记录通用系统/凭据/审批变更审计事实的便捷辅助入口（`detail` 由 `audit` 递归脱敏并生成 SHA-256 指纹）。
pub fn record_security_event(
    audit: Option<&AuditLog>,
    kind: AuditKind,
    subject: impl Into<String>,
    outcome: AuditOutcome,
    detail: serde_json::Value,
) {
    let Some(log) = audit else {
        return;
    };
    if let Err(e) = log.record(AuditEntry {
        kind,
        subject: subject.into(),
        outcome,
        detail,
    }) {
        tracing::warn!(error = %e, "写入会话审计日志失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_reference_resolution_records_audit_without_leaking_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        store.set("mcp_demo_token", "sk-super-secret-9999").unwrap();

        let sink = Arc::new(VecSink::default());
        let log = AuditLog::new(sink.clone());

        let resolved =
            resolve_secret_reference("secret://mcp_demo_token", Some(dir.path()), Some(&log))
                .unwrap();
        assert_eq!(resolved, "sk-super-secret-9999");

        // 非引用串直接透传。
        assert_eq!(
            resolve_secret_reference("plain-value", Some(dir.path()), Some(&log)).unwrap(),
            "plain-value"
        );

        let lines = sink.lines();
        assert_eq!(lines.len(), 1);
        let rec: zhuye_audit::AuditRecord = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(rec.kind, AuditKind::SecretAccess);
        assert_eq!(rec.outcome, AuditOutcome::Allowed);
        assert!(!lines[0].contains("sk-super-secret-9999"));
    }

    #[test]
    fn open_session_audit_log_writes_jsonl_to_directory() {
        let dir = tempfile::tempdir().unwrap();
        let log = open_session_audit_log(Some(dir.path()));
        record_security_event(
            Some(&log),
            AuditKind::SessionLifecycle,
            "session-1",
            AuditOutcome::Allowed,
            serde_json::json!({ "action": "start", "api_key": "secret-inline-val" }),
        );
        let content = std::fs::read_to_string(dir.path().join("audit.jsonl")).unwrap();
        assert!(content.contains("session-1"));
        assert!(!content.contains("secret-inline-val"));
    }

    #[test]
    fn chain_secret_backend_falls_back_to_file_store_and_audits_backend() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::open(dir.path()).unwrap();
        store.set("tavily_api_key", "tvly-phase02f-999").unwrap();

        let sink = Arc::new(VecSink::default());
        let log = AuditLog::new(sink.clone());
        let cfg = SecretsSection {
            backend: SecretsBackendKind::Chain,
            env_prefix: Some("ZHUYE_TEST_NONEXISTENT_".to_string()),
            dir: Some(dir.path().display().to_string()),
        };

        let val = resolve_secret_reference_with_config(
            "secret://tavily_api_key",
            Some(&cfg),
            None,
            Some(&log),
        )
        .unwrap();
        assert_eq!(val, "tvly-phase02f-999");

        let lines = sink.lines();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("File"));
        assert!(!lines[0].contains("tvly-phase02f-999"));
    }
}
