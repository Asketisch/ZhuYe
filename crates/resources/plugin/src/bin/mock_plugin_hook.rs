//! 测辅 Hook 可执行文件 —— 专供插件宿主多架构解析、`Stop` 工作区切换与 fail-open 校验使用。
//!
//! 行为约定：
//! - 从 stdin 读取完整事件载荷；无论输入是否合法 JSON 均安全处理，不主动阻塞宿主回合；
//! - 若设置了 `ZHUYE_MOCK_HOOK_RECORD` 环境变量，则向该文件原子追加一行 JSON 记录，
//!   包含 `event`（stdin 解析后的 JSON 或 `{ "raw": ... }`）、`hook_cwd` 与 `config_json`；
//! - 向 stdout 输出决策 JSON（默认 `{"decision":"allow"}`，可用 `ZHUYE_MOCK_HOOK_DECISION`
//!   与 `ZHUYE_MOCK_HOOK_REASON` 覆写），并按 `ZHUYE_MOCK_HOOK_EXIT` 退出（默认 `0`）。

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process;

use serde_json::{Value, json};

fn main() {
    let mut raw_stdin = String::new();
    let _ = io::stdin().read_to_string(&mut raw_stdin);

    if let Ok(record_path) = env::var("ZHUYE_MOCK_HOOK_RECORD")
        && !record_path.trim().is_empty()
    {
        let config_json = env::var("ZHUYE_PLUGIN_CONFIG_JSON")
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let cwd = env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let record = build_record_line(&raw_stdin, cwd.as_deref(), config_json.as_ref());
        if let Err(err) = append_record_line(Path::new(&record_path), &record) {
            eprintln!("[mock_plugin_hook] 写入记录文件失败({record_path}): {err}");
        }
    }

    let decision = env::var("ZHUYE_MOCK_HOOK_DECISION").unwrap_or_else(|_| "allow".into());
    let reason = env::var("ZHUYE_MOCK_HOOK_REASON").ok();
    let output = build_decision_json(&decision, reason.as_deref());
    println!("{output}");

    let code = env::var("ZHUYE_MOCK_HOOK_EXIT")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    process::exit(code);
}

fn build_record_line(
    raw_stdin: &str,
    hook_cwd: Option<&str>,
    config_json: Option<&Value>,
) -> Value {
    let trimmed = raw_stdin.trim();
    let event = if trimmed.is_empty() {
        Value::Null
    } else {
        serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| json!({ "raw": raw_stdin }))
    };
    json!({
        "event": event,
        "hook_cwd": hook_cwd,
        "config_json": config_json,
    })
}

fn append_record_line(path: &Path, line: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let encoded = format!("{line}\n");
    file.write_all(encoded.as_bytes())
}

fn build_decision_json(decision: &str, reason: Option<&str>) -> Value {
    match reason.filter(|r| !r.is_empty()) {
        Some(reason) => json!({"decision": decision, "reason": reason}),
        None => json!({"decision": decision}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_parsed_event_and_handles_invalid_stdin_gracefully() {
        let parsed = build_record_line(
            r#"{"kind":"stop","ctx":{"workspace":"/tmp/wt"}}"#,
            Some("/tmp/wt"),
            Some(&json!({"mode": "strict"})),
        );
        assert_eq!(parsed["event"]["kind"], "stop");
        assert_eq!(parsed["event"]["ctx"]["workspace"], "/tmp/wt");
        assert_eq!(parsed["hook_cwd"], "/tmp/wt");
        assert_eq!(parsed["config_json"]["mode"], "strict");

        let fallback = build_record_line("not-json", None, None);
        assert_eq!(fallback["event"]["raw"], "not-json");
        assert_eq!(
            build_decision_json("allow", None),
            json!({"decision": "allow"})
        );
    }
}
