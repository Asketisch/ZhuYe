//! `zhuye-memory-distill-hook` —— 轻量 `TurnSettled` Hook 客户端（零 C++ 推理依赖）。
//!
//! ## 为什么必须永远返回 `allow` 并退出 0
//!
//! `zhuye_hooks::ShellHook` 对外部命令采用 fail-closed 策略（非零退出或超时判为 Deny）。
//! 虽然 `TurnSettled` 语义上属于只读收敛事件，但为彻底避免任何异常影响宿主回合完成或
//! 刷屏告警，本二进制全程采用短超时（≤300ms）同步投递：无论后台服务未启动、配置关闭、
//! 队列已满还是输入异常，一律记录详情到 `stderr`，向 `stdout` 输出 `{"decision":"allow"}`
//! 并显式 `std::process::exit(0)`。

use std::io::{self, Read};
use std::time::Duration;

use serde_json::Value;
use zhuye_memory_distill::config::{MemoryDistillConfig, resolve_user_data_dir};
use zhuye_memory_distill::ipc::{TurnSettledIpcRequest, send_turn_settled};

const HOOK_IPC_TIMEOUT: Duration = Duration::from_millis(300);

fn main() {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);

    let cfg = MemoryDistillConfig::from_env();
    if cfg.auto_distill_on_turn
        && !input.trim().is_empty()
        && let Ok(v) = serde_json::from_str::<Value>(&input)
        && let Some(req) = parse_turn_settled(&v)
    {
        let data_dir = resolve_user_data_dir();
        match send_turn_settled(&data_dir, &req, HOOK_IPC_TIMEOUT) {
            Ok(ack) if ack.accepted => {}
            Ok(ack) => {
                eprintln!(
                    "[zhuye-memory-distill-hook] 后台服务未接纳本轮沉淀: {:?}",
                    ack.reason
                );
            }
            Err(e) => {
                eprintln!("[zhuye-memory-distill-hook] 投递后台沉淀跳过: {e}");
            }
        }
    }

    println!(r#"{{"decision":"allow"}}"#);
    std::process::exit(0);
}

fn parse_turn_settled(v: &Value) -> Option<TurnSettledIpcRequest> {
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
    if !kind.is_empty() && kind != "turn_settled" {
        return None;
    }
    let ctx = v.get("ctx");
    let session_id = ctx
        .and_then(|c| c.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let turn_id = v
        .get("turn_id")
        .or_else(|| ctx.and_then(|c| c.get("turn_id")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let workspace = v
        .get("workspace")
        .or_else(|| ctx.and_then(|c| c.get("workspace")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let summary = v
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_calls = v.get("tool_calls").and_then(Value::as_u64).unwrap_or(0) as u32;

    if workspace.is_empty() && summary.is_empty() {
        return None;
    }
    Some(TurnSettledIpcRequest {
        token: None,
        session_id,
        turn_id,
        workspace,
        summary,
        tool_calls,
    })
}
