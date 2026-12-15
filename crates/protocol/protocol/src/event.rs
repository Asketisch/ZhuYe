//! Event —— core → client 的状态单元。

use serde::{Deserialize, Serialize};

use crate::event_msg::EventMsg;

/// 用于标识不与具体 Submission 绑定的全局事件(如 SessionConfigured、ShutdownComplete)。
pub const EVENT_ID_NONE: &str = "";

/// v1.x:`Op::Steer` 输入的字节上限 —— 按 wire 序列化后的 UTF-8 字节实测
/// (借鉴同类 agent 的「按字节而非字符数」做法:巨字符场景下二者差距
/// 巨大)。超限以 `steer_input_too_large` 错误拒绝入队:
/// 防止一条巨型转向把下一轮上下文一次性撑爆,绕过压缩水位的正常节奏。
pub const MAX_STEER_INPUT_BYTES: usize = 200_000;

/// Event 表示 core 发往客户端的一条事件(serve 模式下即 stdout 的一行 JSON)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// 与 `Submission.id` 对齐;不绑定 Submission 时取 `EVENT_ID_NONE`。
    pub id: String,
    /// 事件载荷(按 `type` 判别的 [`EventMsg`] 变体)。
    pub msg: EventMsg,
    /// v1.12:会话扇出流上的单调序号(从 1 起)。由 `submission_loop` 的
    /// 会话扇出出口统一赋号,**逐会话**单调、跨进程生命周期不保证连续
    /// (进程重启归零)。客户端据此做缺口检测:收到 `seq > last + 1` 即
    /// 丢弃了事件,应走既有 replay 链路重同步;`seq == 0` 表示该事件未经
    /// 会话扇出出口(per-turn 专属流,如逐 token delta 的 SDK 快路),
    /// 不参与缺口判定。`#[serde(default)]` 双向兼容:旧 producer 的
    /// wire 无此字段,新 consumer 解析为 0;新 producer 的字段旧 consumer
    /// 忽略。
    #[serde(default)]
    pub seq: u64,
}

impl Event {
    /// 以关联 id 与载荷构造事件;全局事件的 `id` 传 [`EVENT_ID_NONE`]。
    /// `seq` 初始为 0(未赋号),由会话扇出出口统一 stamp。
    pub fn new(id: impl Into<String>, msg: EventMsg) -> Self {
        Self {
            id: id.into(),
            msg,
            seq: 0,
        }
    }

    /// 赋会话扇出序号(扇出出口专用;每条事件只赋一次)。
    pub fn with_seq(mut self, seq: u64) -> Self {
        self.seq = seq;
        self
    }
}

/// 未知未来事件变体的容错载荷：旧版本二进制收到未知 `"type"` 标签时保留原始判别值与完整 JSON 对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnknownEventMsg {
    /// 原始 JSON 里的 `"type"` 字段值（缺失或非字符串时记 `"unknown"`）。
    pub raw_type: String,
    /// 完整的原始事件 JSON 对象，供透传或审计保留。
    pub payload: serde_json::Value,
}

/// 向前兼容的事件线格式解码结果：已知 [`EventMsg`] 强类型解码，未知未来事件安全降级而不中断流消费。
#[derive(Debug, Clone)]
pub enum WireEventMsg {
    /// 当前版本已识别的标准 [`EventMsg`] 变体。
    Known(Box<EventMsg>),
    /// 当前版本尚不认识的未来事件变体。
    Unknown(UnknownEventMsg),
}

impl Serialize for WireEventMsg {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            WireEventMsg::Known(msg) => msg.serialize(serializer),
            WireEventMsg::Unknown(u) => {
                let mut obj = u.payload.as_object().cloned().unwrap_or_default();
                obj.entry("type".to_string())
                    .or_insert_with(|| serde_json::Value::String(u.raw_type.clone()));
                serde_json::Value::Object(obj).serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for WireEventMsg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Ok(known) = serde_json::from_value::<EventMsg>(value.clone()) {
            return Ok(WireEventMsg::Known(Box::new(known)));
        }
        let raw_type = value
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        Ok(WireEventMsg::Unknown(UnknownEventMsg {
            raw_type,
            payload: value,
        }))
    }
}

/// 向前兼容的线格式 [`Event`]：对未知未来事件类型自动降级为 [`WireEventMsg::Unknown`]。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvent {
    /// 与 `Submission.id` 对齐；不绑定 Submission 时取 [`EVENT_ID_NONE`]。
    pub id: String,
    /// 事件载荷（已知变体或未知降级载体）。
    pub msg: WireEventMsg,
    /// 会话扇出单调序号（0 表示未由扇出出口赋号）。
    #[serde(default)]
    pub seq: u64,
}

impl WireEvent {
    /// 从单行 JSON 解析容错 [`WireEvent`]（未知未来事件类型不会触发解析失败）。
    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }

    /// 若是已知事件变体则返回内部 [`Event`]，未知变体返回 `None`。
    pub fn into_known(self) -> Option<Event> {
        match self.msg {
            WireEventMsg::Known(msg) => Some(Event {
                id: self.id,
                msg: *msg,
                seq: self.seq,
            }),
            WireEventMsg::Unknown(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_msg::EventMsg;

    #[test]
    fn event_id_none_sentinel() {
        let e = Event::new(EVENT_ID_NONE, EventMsg::ShutdownComplete);
        assert_eq!(e.id, "");
    }

    #[test]
    fn serde_roundtrip() {
        let e = Event::new("sub-1", EventMsg::ShutdownComplete);
        let json = serde_json::to_string(&e).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, "sub-1");
    }

    #[test]
    fn seq_defaults_to_zero_and_roundtrips() {
        // v1.12:seq 缺省 0(未赋号);with_seq 赋号后 roundtrip 保持。
        let e = Event::new("sub-1", EventMsg::ShutdownComplete);
        assert_eq!(e.seq, 0, "new() 不赋号,seq 必须为 0");
        let stamped = e.with_seq(7);
        assert_eq!(stamped.seq, 7);
        let json = serde_json::to_string(&stamped).unwrap();
        assert!(json.contains(r#""seq":7"#), "got: {json}");
        let back: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(back.seq, 7);

        // 旧 producer 的 wire 无 seq 字段 → 反序列化为 0。
        let legacy: Event =
            serde_json::from_str(r#"{"id":"s","msg":{"type":"shutdown_complete"}}"#).unwrap();
        assert_eq!(legacy.seq, 0, "缺字段必须 defaults 为 0(wire 兼容)");
    }

    #[test]
    fn wire_event_tolerates_unknown_future_variant_and_preserves_known() {
        let known_line = r#"{"id":"s-1","seq":3,"msg":{"type":"shutdown_complete"}}"#;
        let known = WireEvent::from_json_line(known_line).unwrap();
        assert_eq!(known.seq, 3);
        assert!(matches!(
            known.into_known(),
            Some(Event {
                msg: EventMsg::ShutdownComplete,
                ..
            })
        ));

        let future_line = r#"{"id":"s-2","seq":9,"msg":{"type":"future_quantum_event","alpha":42,"nested":{"ok":true}}}"#;
        let future = WireEvent::from_json_line(future_line).unwrap();
        assert_eq!(future.id, "s-2");
        assert_eq!(future.seq, 9);
        match &future.msg {
            WireEventMsg::Unknown(u) => {
                assert_eq!(u.raw_type, "future_quantum_event");
                assert_eq!(u.payload["alpha"], 42);
                assert_eq!(u.payload["nested"]["ok"], true);
            }
            WireEventMsg::Known(other) => panic!("未知未来事件不应命中已知变体: {other:?}"),
        }
        assert!(future.into_known().is_none());
    }
}
