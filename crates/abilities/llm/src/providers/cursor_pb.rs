//! Cursor Connect + Protobuf 手写编解码器与 5 字节 Connect 帧解析。
//!
//! 仅覆盖 Cursor Agent API 所需的 protobuf wire 0/1/2/5 基本原语、
//! `google.protobuf.Value` 动态 JSON 互转以及 Connect 流式帧封装。

use std::io::Read;

use flate2::read::GzDecoder;
use serde_json::{Map, Value};

/// 轻量级 protobuf 字节写入器（仅依赖标准库）。
#[derive(Default, Clone)]
pub(crate) struct PbWriter {
    buf: Vec<u8>,
}

impl PbWriter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn write_uv(&mut self, mut v: u64) -> &mut Self {
        while v >= 0x80 {
            self.buf.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
        self
    }

    pub(crate) fn tag(&mut self, num: u32, wire: u8) -> &mut Self {
        self.write_uv((u64::from(num) << 3) | u64::from(wire))
    }

    pub(crate) fn varint(&mut self, num: u32, v: u64) -> &mut Self {
        self.tag(num, 0).write_uv(v)
    }

    pub(crate) fn bytes(&mut self, num: u32, data: &[u8]) -> &mut Self {
        self.tag(num, 2).write_uv(data.len() as u64);
        self.buf.extend_from_slice(data);
        self
    }

    pub(crate) fn str(&mut self, num: u32, s: &str) -> &mut Self {
        self.bytes(num, s.as_bytes())
    }

    pub(crate) fn double(&mut self, num: u32, v: f64) -> &mut Self {
        self.tag(num, 1);
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// 解码后的单个 protobuf 字段（零拷贝借用底层切片）。
#[derive(Debug, Clone)]
pub(crate) struct PbField<'a> {
    pub num: u32,
    pub num_val: u64,
    pub data: &'a [u8],
}

/// 解析一层 protobuf 字节流（截断尾部宽松忽略）。
pub(crate) fn decode_fields(b: &[u8]) -> Vec<PbField<'_>> {
    let mut out = Vec::new();
    let mut i = 0usize;

    let read_uv = |idx: &mut usize| -> Option<u64> {
        let mut v = 0u64;
        let mut shift = 0u32;
        while *idx < b.len() && shift < 64 {
            let c = b[*idx];
            *idx += 1;
            v |= u64::from(c & 0x7f) << shift;
            if c < 0x80 {
                return Some(v);
            }
            shift += 7;
        }
        None
    };

    while i < b.len() {
        let Some(key) = read_uv(&mut i) else {
            break;
        };
        let num = (key >> 3) as u32;
        let wire = (key & 0x07) as u8;
        match wire {
            0 => {
                let Some(val) = read_uv(&mut i) else {
                    break;
                };
                out.push(PbField {
                    num,
                    num_val: val,
                    data: &[],
                });
            }
            1 => {
                let Some(end) = i.checked_add(8) else {
                    break;
                };
                if end > b.len() {
                    break;
                }
                let slice = &b[i..end];
                let num_val = u64::from_le_bytes(slice.try_into().unwrap_or([0; 8]));
                i = end;
                out.push(PbField {
                    num,
                    num_val,
                    data: slice,
                });
            }
            2 => {
                let Some(len) = read_uv(&mut i) else {
                    break;
                };
                // 修复原因/依据：恶意超大 varint 长度在 32 位平台截断或相加时可能溢出绕过边界检查。
                let Ok(len) = usize::try_from(len) else {
                    break;
                };
                let Some(end) = i.checked_add(len) else {
                    break;
                };
                if end > b.len() {
                    break;
                }
                let slice = &b[i..end];
                i = end;
                out.push(PbField {
                    num,
                    num_val: 0,
                    data: slice,
                });
            }
            5 => {
                let Some(end) = i.checked_add(4) else {
                    break;
                };
                if end > b.len() {
                    break;
                }
                let slice = &b[i..end];
                let num_val = u64::from(u32::from_le_bytes(slice.try_into().unwrap_or([0; 4])));
                i = end;
                out.push(PbField {
                    num,
                    num_val,
                    data: slice,
                });
            }
            _ => break,
        }
    }
    out
}

pub(crate) fn pb_field<'a>(fs: &'a [PbField<'a>], num: u32) -> Option<&'a PbField<'a>> {
    fs.iter().find(|f| f.num == num)
}

pub(crate) fn pb_str<'a>(fs: &'a [PbField<'a>], num: u32) -> String {
    pb_field(fs, num).map_or_else(String::new, |f| {
        String::from_utf8_lossy(f.data).into_owned()
    })
}

pub(crate) fn pb_num(fs: &[PbField<'_>], num: u32) -> u64 {
    pb_field(fs, num).map_or(0, |f| f.num_val)
}

/// 把任意 `serde_json::Value` 编码为 `google.protobuf.Value`。
pub(crate) fn encode_pb_value(v: &Value) -> Vec<u8> {
    let mut w = PbWriter::new();
    match v {
        Value::Null => {
            w.varint(1, 0);
        }
        Value::Number(n) => {
            w.double(2, n.as_f64().unwrap_or(0.0));
        }
        Value::String(s) => {
            w.str(3, s);
        }
        Value::Bool(b) => {
            w.varint(4, u64::from(*b));
        }
        Value::Array(arr) => {
            let mut list = PbWriter::new();
            for item in arr {
                list.bytes(1, &encode_pb_value(item));
            }
            w.bytes(6, &list.into_bytes());
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut st = PbWriter::new();
            for k in keys {
                let mut entry = PbWriter::new();
                entry.str(1, k).bytes(2, &encode_pb_value(&map[k]));
                st.bytes(1, &entry.into_bytes());
            }
            w.bytes(5, &st.into_bytes());
        }
    }
    w.into_bytes()
}

/// 动态 protobuf 值解码最大递归深度（防止深层嵌套消息触发栈溢出）。
const MAX_PB_DEPTH: usize = 64;

/// 将 `google.protobuf.Value` 解码为 `serde_json::Value`。
pub(crate) fn decode_pb_value(bytes: &[u8]) -> Value {
    decode_pb_value_depth(bytes, 0)
}

fn decode_pb_value_depth(bytes: &[u8], depth: usize) -> Value {
    // 修复原因/依据：限制嵌套 List/Struct 解码深度，避免恶意响应导致栈溢出崩溃。
    if depth >= MAX_PB_DEPTH {
        return Value::Null;
    }
    for f in decode_fields(bytes) {
        match f.num {
            1 => return Value::Null,
            2 => {
                if f.data.len() == 8 {
                    let v = f64::from_le_bytes(f.data.try_into().unwrap_or([0; 8]));
                    return serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number);
                }
                return Value::from(0.0);
            }
            3 => return Value::String(String::from_utf8_lossy(f.data).into_owned()),
            4 => return Value::Bool(f.num_val != 0),
            5 => {
                let mut map = Map::new();
                for e in decode_fields(f.data) {
                    if e.num != 1 {
                        continue;
                    }
                    let kv = decode_fields(e.data);
                    let key = pb_str(&kv, 1);
                    let val = pb_field(&kv, 2)
                        .map_or(Value::Null, |vf| decode_pb_value_depth(vf.data, depth + 1));
                    map.insert(key, val);
                }
                return Value::Object(map);
            }
            6 => {
                let list = decode_fields(f.data)
                    .into_iter()
                    .filter(|e| e.num == 1)
                    .map(|e| decode_pb_value_depth(e.data, depth + 1))
                    .collect();
                return Value::Array(list);
            }
            _ => {}
        }
    }
    Value::Null
}

/// 打包单帧 Connect 数据（`flags = 0` 数据帧，`flags = 2` 结束帧）。
pub(crate) fn encode_connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Connect 流式 5 字节帧增量解码器。
#[derive(Default)]
pub(crate) struct ConnectFrameDecoder {
    buf: Vec<u8>,
}

impl ConnectFrameDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    pub(crate) fn has_trailing_bytes(&self) -> bool {
        !self.buf.is_empty()
    }

    pub(crate) fn next_frame(&mut self) -> Result<Option<(bool, Vec<u8>)>, String> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > (64 << 20) {
            return Err("Connect 帧长度超过 64MiB 上限".into());
        }
        let Some(total) = 5usize.checked_add(len) else {
            return Err("Connect 帧总长度溢出".into());
        };
        if self.buf.len() < total {
            return Ok(None);
        }
        let flags = self.buf[0];
        let raw = self.buf[5..total].to_vec();
        self.buf.drain(..total);

        let data = if (flags & 1) != 0 {
            const MAX_DECOMPRESSED_BYTES: usize = 64 << 20;
            let gz = GzDecoder::new(raw.as_slice());
            let mut out = Vec::new();
            std::io::Read::take(gz, (MAX_DECOMPRESSED_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| format!("解压 gzip Connect 帧失败: {e}"))?;
            if out.len() > MAX_DECOMPRESSED_BYTES {
                return Err("解压后 Connect 帧长度超过 64MiB 上限".into());
            }
            out
        } else {
            raw
        };
        Ok(Some(((flags & 2) != 0, data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_pb_value_and_connect_frames() {
        let val = serde_json::json!({
            "path": "/tmp/a.rs",
            "count": 3.0,
            "ok": true,
            "tags": ["x", null]
        });
        let encoded = encode_pb_value(&val);
        let decoded = decode_pb_value(&encoded);
        assert_eq!(decoded, val);

        let frame = encode_connect_frame(0, &encoded);
        let mut dec = ConnectFrameDecoder::default();
        dec.push(&frame[..3]);
        assert!(dec.next_frame().unwrap().is_none());
        dec.push(&frame[3..]);
        let (end, payload) = dec.next_frame().unwrap().unwrap();
        assert!(!end);
        assert_eq!(payload, encoded);
        assert!(!dec.has_trailing_bytes());
    }

    #[test]
    fn decode_fields_handles_overflow_len_and_depth_limit() {
        // 构造 wire type 2 + 超大 varint 长度（u64::MAX），不得 panic 或溢出。
        let mut w = PbWriter::new();
        w.tag(1, 2).write_uv(u64::MAX);
        assert!(decode_fields(&w.into_bytes()).is_empty());

        // 构造超过 MAX_PB_DEPTH 的嵌套 ListValue，达到上限后应折叠为 Null。
        let mut nested = encode_pb_value(&Value::String("leaf".into()));
        for _ in 0..=MAX_PB_DEPTH + 4 {
            let mut list = PbWriter::new();
            list.bytes(1, &nested);
            let mut outer = PbWriter::new();
            outer.bytes(6, &list.into_bytes());
            nested = outer.into_bytes();
        }
        let mut cur = &decode_pb_value(&nested);
        let mut depth = 0usize;
        while let Value::Array(items) = cur {
            depth += 1;
            cur = &items[0];
        }
        assert_eq!(depth, MAX_PB_DEPTH);
        assert_eq!(*cur, Value::Null);
    }
}
