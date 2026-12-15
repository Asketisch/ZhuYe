//! `zhuye capabilities` —— 打印本二进制的协议能力清单。
//!
//! 下游(TUI / Desktop / 双 SDK)升级 `zhuye-agent` 后,需要知道「手上的这颗
//! 二进制」到底支持哪些线格式变体,才能决定哪些 `Op` 可以发、哪些事件必须
//! 处理。清单直接取自 [`zhuye_protocol::wire`](编译期由协议源码生成),不是
//! 手抄表,故与实际 serde tag 永远一致。
//!
//! 只覆盖静态协议面;工具名单依赖插件门控与运行时配置(同一颗二进制在不同
//! 配置下注册的工具不同),不在此列。

use serde_json::json;
use zhuye_protocol::wire::{EVENT_MSG_WIRE_NAMES, OP_WIRE_NAMES, ROLLOUT_RECORD_WIRE_NAMES};

/// 三组线格式枚举的「展示名 / wire 名清单」,输出顺序固定。
const GROUPS: [(&str, &[&str]); 3] = [
    ("Op", OP_WIRE_NAMES),
    ("EventMsg", EVENT_MSG_WIRE_NAMES),
    ("RolloutRecord", ROLLOUT_RECORD_WIRE_NAMES),
];

/// 打印能力清单;`json = true` 时输出机器可读 JSON,否则输出人读摘要。
pub(crate) fn run(json: bool) -> anyhow::Result<()> {
    if json {
        let document = json!({
            "zhuye_version": env!("CARGO_PKG_VERSION"),
            "protocol_version": zhuye_protocol::PROTOCOL_VERSION,
            "op_count": OP_WIRE_NAMES.len(),
            "ops": OP_WIRE_NAMES,
            "event_count": EVENT_MSG_WIRE_NAMES.len(),
            "events": EVENT_MSG_WIRE_NAMES,
            "rollout_record_count": ROLLOUT_RECORD_WIRE_NAMES.len(),
            "rollout_records": ROLLOUT_RECORD_WIRE_NAMES,
        });
        println!("{}", serde_json::to_string_pretty(&document)?);
        return Ok(());
    }
    println!(
        "zhuye {}  protocol v{}",
        env!("CARGO_PKG_VERSION"),
        zhuye_protocol::PROTOCOL_VERSION
    );
    for (label, names) in GROUPS {
        println!("{:<14} {:>3} 个: {}", label, names.len(), names.join(", "));
    }
    Ok(())
}
