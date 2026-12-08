//! 会话级密钥访问与不可绕过审计日志接线（S2.3：`zhuye-secrets` + `zhuye-audit`）。
//!
//! 为 `zhuye-exec`（headless / serve）、`zhuye`（Builder）与桌面宿主提供统一安全底座：
//! 1. 根据会话是否启用持久化，构造文件版（`<data_dir>/audit.jsonl`）或内存版 `AuditLog`；
//! 2. 解析 `secret://<entry>` 引用并强制经 `AuditLog` 留下脱敏指纹审计记录（`AuditKind::SecretAccess`）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zhuye_audit::{AuditEntry, AuditKind, AuditLog, AuditOutcome, VecSink};
use zhuye_secrets::{SecretError, SecretStore, parse_secret_uri};

/// 构造仅存活于内存的 `AuditLog`（供无持久化 Builder 与单元测试使用）。
pub fn in_memory_audit_log() -> Arc<AuditLog> {
    Arc::new(AuditLog::new(Arc::new(VecSink::default())))
}

/// 打开会话级审计日志：当提供 `audit_dir` 时打开 `<audit_dir>/audit.jsonl`，否则或打开失败时显式告警并回退内存日志。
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

/// 若配置值为 `secret://<key>` 引用，则从 `SecretStore` 读取真实值并通过 `AuditLog` 记账；
/// 普通字符串原样透传，绝不在审计日志或诊断中输出密钥明文。
pub fn resolve_secret_reference(
    raw_or_uri: &str,
    secrets_dir: Option<&Path>,
    audit: Option<&AuditLog>,
) -> Result<String, SecretError> {
    let Some(entry_key) = parse_secret_uri(raw_or_uri) else {
        return Ok(raw_or_uri.to_string());
    };
    let dir = secrets_dir.map_or_else(default_secrets_dir, Path::to_path_buf);
    let store = SecretStore::open(&dir)?;
    let value = store.get(entry_key)?;
    let (outcome, found) = match &value {
        Some(_) => (AuditOutcome::Allowed, true),
        None => (AuditOutcome::Failed, false),
    };
    if let Some(log) = audit {
        let _ = log.record(AuditEntry {
            kind: AuditKind::SecretAccess,
            subject: format!("secret://{entry_key}"),
            outcome,
            detail: serde_json::json!({
                "entry": entry_key,
                "found": found,
                "store_dir": dir.display().to_string(),
            }),
        });
    }
    value.ok_or_else(|| SecretError::Corrupt(format!("secret entry '{entry_key}' not found")))
}

/// 记录通用系统/凭据/审批变更审计事实的便捷辅助入口（`detail` 由 `zhuye-audit` 递归脱敏并生成 SHA-256 指纹）。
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
}
