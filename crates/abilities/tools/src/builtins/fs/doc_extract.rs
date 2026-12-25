//! 纯 Rust 文档文本提取器（`.docx` / `.xlsx` / `.pdf`）。
//!
//! 仅依赖 workspace 已锁定的 `flate2` 与 `quick-xml`，零系统工具外部依赖、零网络调用；
//! 对 ZIP（`.docx`/`.xlsx`）实施条目数、单文件解压上限与压缩比检查（防 ZIP 炸弹）。

use std::collections::HashMap;
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};
use quick_xml::Reader;
use quick_xml::events::Event;

/// 单个压缩条目解压上限（16 MiB）。
const MAX_ENTRY_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// 单个文档全部解析条目的解压总上限（32 MiB）。
const MAX_TOTAL_UNCOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
/// 允许的最大压缩比（防高倍零块 ZIP 炸弹）。
const MAX_COMPRESSION_RATIO: usize = 64;
/// 单个归档允许读取的最大条目数。
const MAX_ZIP_ENTRIES: usize = 512;

/// 支持自动结构化提取文本的文档类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Docx,
    Xlsx,
    Pdf,
}

impl DocKind {
    /// 根据扩展名（不区分大小写）识别文档类型；非受支持文档返回 `None`。
    pub fn from_extension(ext: Option<&str>) -> Option<Self> {
        match ext.map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("docx") => Some(Self::Docx),
            Some("xlsx") => Some(Self::Xlsx),
            Some("pdf") => Some(Self::Pdf),
            _ => None,
        }
    }

    /// 供工具 `metadata` 落盘的类型标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pdf => "pdf",
        }
    }
}

/// 从文档字节流提取纯文本。
pub fn extract_document_text(bytes: &[u8], kind: DocKind) -> Result<String, String> {
    match kind {
        DocKind::Docx => extract_docx_text(bytes),
        DocKind::Xlsx => extract_xlsx_text(bytes),
        DocKind::Pdf => extract_pdf_text(bytes),
    }
}

/// 按小端字节序读 `u16`。
fn le_u16(slice: &[u8]) -> u16 {
    u16::from_le_bytes([slice[0], slice[1]])
}

/// 按小端字节序读 `u32`。
fn le_u32(slice: &[u8]) -> u32 {
    u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

/// 有限读流，超过 `limit` 立即拒绝（防 ZIP 炸弹与恶意 `uncompressed_size` 伪造）。
fn read_compressed_bounded<R: Read>(mut reader: R, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| format!("解压文档流失败: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(format!("文档解压后超过上限（>{limit} 字节），已拒绝"));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

/// 解析 ZIP Central Directory，按条目解压并返回规范化路径（`/` 分隔）映射。
///
/// 采用 Central Directory 而非顺序扫 Local Header，使带 `bit 3` Data Descriptor 的真实 Office
/// XML 文档（Local Header 中 `compressed_size == 0`）也能正确读取。
fn read_zip_entries(bytes: &[u8]) -> Result<HashMap<String, Vec<u8>>, String> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    if bytes.len() < 22 {
        return Err("ZIP 归档过短或格式无效".into());
    }
    let search_start = bytes.len().saturating_sub(22 + 65_535);
    let eocd_pos = (search_start..=bytes.len() - 22)
        .rev()
        .find(|&i| bytes[i..i + 4] == EOCD_SIG)
        .ok_or_else(|| "未找到 ZIP End of Central Directory 标记".to_string())?;

    let cd_size = le_u32(&bytes[eocd_pos + 12..eocd_pos + 16]) as usize;
    let cd_offset = le_u32(&bytes[eocd_pos + 16..eocd_pos + 20]) as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| "ZIP Central Directory 偏移越界".to_string())?;

    let mut entries = HashMap::new();
    let mut pos = cd_offset;
    let mut count = 0usize;
    let mut total_uncompressed = 0usize;

    while pos.checked_add(46).is_some_and(|end| end <= cd_end) {
        if bytes[pos..pos + 4] != CD_SIG {
            break;
        }
        count += 1;
        if count > MAX_ZIP_ENTRIES {
            return Err(format!("ZIP 条目数超过上限（{MAX_ZIP_ENTRIES}）"));
        }

        let method = le_u16(&bytes[pos + 10..pos + 12]);
        let comp_size = le_u32(&bytes[pos + 20..pos + 24]) as usize;
        let uncomp_size = le_u32(&bytes[pos + 24..pos + 28]) as usize;
        let name_len = le_u16(&bytes[pos + 28..pos + 30]) as usize;
        let extra_len = le_u16(&bytes[pos + 30..pos + 32]) as usize;
        let comment_len = le_u16(&bytes[pos + 32..pos + 34]) as usize;
        let lfh_offset = le_u32(&bytes[pos + 42..pos + 46]) as usize;

        // 修复原因/依据：所有 ZIP 偏移与长度累加改用 checked_add，避免畸形头在 32 位平台或边界处溢出。
        let name_start = pos
            .checked_add(46)
            .ok_or_else(|| "ZIP 条目元信息偏移溢出".to_string())?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "ZIP 条目名偏移溢出".to_string())?;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "ZIP 条目元信息偏移溢出".to_string())?;
        if next_pos > cd_end {
            return Err("ZIP 条目元信息越界".into());
        }
        let raw_name = std::str::from_utf8(&bytes[name_start..name_end])
            .unwrap_or("")
            .replace('\\', "/");
        pos = next_pos;

        // 仅解压缩文档文本相关的 XML 条目，跳过字体/图片等重媒体载荷。
        let interesting = !raw_name.ends_with('/')
            && (raw_name.starts_with("word/") || raw_name.starts_with("xl/"))
            && raw_name.ends_with(".xml");
        if !interesting {
            continue;
        }

        if uncomp_size > MAX_ENTRY_UNCOMPRESSED_BYTES {
            return Err(format!("条目 {raw_name} 解压体积超限"));
        }
        if comp_size > 0 && uncomp_size / comp_size.max(1) > MAX_COMPRESSION_RATIO {
            return Err(format!("条目 {raw_name} 压缩比异常，疑似 ZIP 炸弹"));
        }

        let lfh_end = lfh_offset
            .checked_add(30)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| format!("条目 {raw_name} 的 Local File Header 无效"))?;
        if bytes[lfh_offset..lfh_offset + 4] != LFH_SIG {
            return Err(format!("条目 {raw_name} 的 Local File Header 无效"));
        }
        let lfh_name_len = le_u16(&bytes[lfh_offset + 26..lfh_offset + 28]) as usize;
        let lfh_extra_len = le_u16(&bytes[lfh_offset + 28..lfh_offset + 30]) as usize;
        let data_start = lfh_end
            .checked_add(lfh_name_len)
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| format!("条目 {raw_name} 数据偏移溢出"))?;
        let data_end = data_start
            .checked_add(comp_size)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| format!("条目 {raw_name} 数据区越界"))?;

        let remaining = MAX_TOTAL_UNCOMPRESSED_BYTES.saturating_sub(total_uncompressed);
        let entry_limit = MAX_ENTRY_UNCOMPRESSED_BYTES.min(remaining);
        let compressed_slice = &bytes[data_start..data_end];
        let payload = match method {
            0 => {
                if compressed_slice.len() > entry_limit {
                    return Err(format!("条目 {raw_name} 体积超限"));
                }
                compressed_slice.to_vec()
            }
            8 => {
                let raw =
                    read_compressed_bounded(DeflateDecoder::new(compressed_slice), entry_limit)?;
                if !compressed_slice.is_empty()
                    && raw.len() / compressed_slice.len() > MAX_COMPRESSION_RATIO
                {
                    return Err(format!("条目 {raw_name} 解压比异常，已拦截"));
                }
                raw
            }
            other => {
                return Err(format!("条目 {raw_name} 使用了不支持的压缩方法 ({other})"));
            }
        };

        total_uncompressed = total_uncompressed
            .checked_add(payload.len())
            .ok_or_else(|| "文档总解压体积溢出".to_string())?;
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err("文档总解压体积超过安全上限".into());
        }
        entries.insert(raw_name, payload);
    }

    Ok(entries)
}

fn xml_local_name(qname: &[u8]) -> &[u8] {
    qname.rsplit(|&b| b == b':').next().unwrap_or(qname)
}

fn parse_word_xml(xml: &[u8], out: &mut String) -> Result<(), String> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_text_node = false;
    let mut para_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match xml_local_name(e.name().as_ref()) {
                b"t" | b"delText" => in_text_node = true,
                b"tab" => para_buf.push('\t'),
                b"br" | b"cr" => para_buf.push('\n'),
                _ => {}
            },
            Ok(Event::Empty(e)) => match xml_local_name(e.name().as_ref()) {
                b"tab" => para_buf.push('\t'),
                b"br" | b"cr" => para_buf.push('\n'),
                _ => {}
            },
            Ok(Event::Text(t)) if in_text_node => {
                let text = t
                    .decode()
                    .map_err(|e| format!("Word XML 解码文本失败: {e}"))?;
                para_buf.push_str(&text);
            }
            Ok(Event::CData(c)) if in_text_node => {
                let text = std::str::from_utf8(c.as_ref())
                    .map_err(|e| format!("Word XML CDATA 非 UTF-8: {e}"))?;
                para_buf.push_str(text);
            }
            Ok(Event::End(e)) => match xml_local_name(e.name().as_ref()) {
                b"t" | b"delText" => in_text_node = false,
                b"p" => {
                    let trimmed = para_buf.trim_end_matches('\r');
                    if !trimmed.is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(trimmed);
                    }
                    para_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("解析 Word XML 失败: {e}")),
            _ => {}
        }
        buf.clear();
    }
    if !para_buf.trim().is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(para_buf.trim_end());
    }
    Ok(())
}

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let doc_xml = entries
        .get("word/document.xml")
        .ok_or_else(|| "docx 缺少核心正文 word/document.xml".to_string())?;

    let mut out = String::new();
    let mut headers: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("word/header") && k.ends_with(".xml"))
        .collect();
    headers.sort();
    for key in headers {
        parse_word_xml(&entries[key], &mut out)?;
    }
    parse_word_xml(doc_xml, &mut out)?;
    let mut footers: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("word/footer") && k.ends_with(".xml"))
        .collect();
    footers.sort();
    for key in footers {
        parse_word_xml(&entries[key], &mut out)?;
    }
    Ok(out)
}

fn parse_shared_strings(xml: &[u8]) -> Result<Vec<String>, String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut current = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match xml_local_name(e.name().as_ref()) {
                b"si" => {
                    in_si = true;
                    current.clear();
                }
                b"t" if in_si => in_t = true,
                _ => {}
            },
            Ok(Event::Text(t)) if in_si && in_t => {
                let s = t.decode().map_err(|e| format!("解码共享字符串失败: {e}"))?;
                current.push_str(&s);
            }
            Ok(Event::End(e)) => match xml_local_name(e.name().as_ref()) {
                b"t" => in_t = false,
                b"si" => {
                    in_si = false;
                    strings.push(std::mem::take(&mut current));
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("解析 xl/sharedStrings.xml 失败: {e}")),
            _ => {}
        }
        buf.clear();
    }
    Ok(strings)
}

fn parse_workbook_sheet_names(xml: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut names = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e))
                if xml_local_name(e.name().as_ref()) == b"sheet" =>
            {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"name"
                        && let Ok(val) = attr.decoded_and_normalized_value(
                            quick_xml::XmlVersion::Implicit1_0,
                            reader.decoder(),
                        )
                    {
                        names.push(val.into_owned());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    names
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let shared_strings = match entries.get("xl/sharedStrings.xml") {
        Some(xml) => parse_shared_strings(xml)?,
        None => Vec::new(),
    };
    let sheet_names = entries
        .get("xl/workbook.xml")
        .map_or_default(|xml| parse_workbook_sheet_names(xml));

    let mut sheet_keys: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("xl/worksheets/sheet") && k.ends_with(".xml"))
        .collect();
    // 按工作表编号排序（避免 sheet10 排在 sheet2 前面）。
    sheet_keys.sort_by_key(|k| {
        k.trim_start_matches("xl/worksheets/sheet")
            .trim_end_matches(".xml")
            .parse::<usize>()
            .unwrap_or(usize::MAX)
    });
    if sheet_keys.is_empty() {
        return Err("xlsx 未包含任何工作表 XML".into());
    }

    let mut out = String::new();
    for (idx, key) in sheet_keys.iter().enumerate() {
        let title = sheet_names
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{}", idx + 1));
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!("=== Sheet: {title} ==="));

        let mut reader = Reader::from_reader(entries[*key].as_slice());
        let mut buf = Vec::new();
        let mut row_cells: Vec<String> = Vec::new();
        let mut cell_type = String::new();
        let mut in_value = false;
        let mut in_inline_t = false;
        let mut cell_buf = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match xml_local_name(e.name().as_ref()) {
                    b"row" => row_cells.clear(),
                    b"c" => {
                        cell_type.clear();
                        cell_buf.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"t"
                                && let Ok(val) = attr.decoded_and_normalized_value(
                                    quick_xml::XmlVersion::Implicit1_0,
                                    reader.decoder(),
                                )
                            {
                                cell_type = val.into_owned();
                            }
                        }
                    }
                    b"v" => {
                        in_value = true;
                        cell_buf.clear();
                    }
                    b"t" => in_inline_t = true,
                    _ => {}
                },
                Ok(Event::Text(t)) if in_value || in_inline_t => {
                    let s = t.decode().map_err(|e| format!("解码单元格文本失败: {e}"))?;
                    cell_buf.push_str(&s);
                }
                Ok(Event::End(e)) => match xml_local_name(e.name().as_ref()) {
                    b"v" => in_value = false,
                    b"t" => in_inline_t = false,
                    b"c" => {
                        let rendered = if cell_type == "s" {
                            cell_buf
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|i| shared_strings.get(i))
                                .cloned()
                                .unwrap_or_default()
                        } else if cell_type == "b" {
                            if cell_buf.trim() == "1" {
                                "TRUE".to_string()
                            } else {
                                "FALSE".to_string()
                            }
                        } else {
                            cell_buf.clone()
                        };
                        if !rendered.is_empty() {
                            row_cells.push(rendered);
                        }
                    }
                    b"row" => {
                        if !row_cells.is_empty() {
                            out.push('\n');
                            out.push_str(&row_cells.join("\t"));
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(e) => return Err(format!("解析工作表 {key} 失败: {e}")),
                _ => {}
            }
            buf.clear();
        }
    }

    Ok(out)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

/// 解析 PDF 字符串常量（`(...)` 与 `<hex>`）及 UTF-16BE / ASCII 文本。
fn decode_pdf_bytes_text(raw: &[u8]) -> String {
    if raw.starts_with(&[0xFE, 0xFF]) && raw.len() >= 4 {
        let code_units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&code_units);
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn parse_pdf_literal_string(data: &[u8], start_after_open_paren: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = start_after_open_paren;
    let mut depth = 1usize;
    while i < data.len() {
        let b = data[i];
        if b == b'\\' && i + 1 < data.len() {
            let next = data[i + 1];
            match next {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0C);
                    i += 2;
                }
                b'(' | b')' | b'\\' => {
                    out.push(next);
                    i += 2;
                }
                b'0'..=b'7' => {
                    let mut oct = (next - b'0') as u16;
                    let mut consumed = 2usize;
                    while consumed < 4
                        && i + consumed < data.len()
                        && (b'0'..=b'7').contains(&data[i + consumed])
                    {
                        oct = oct * 8 + (data[i + consumed] - b'0') as u16;
                        consumed += 1;
                    }
                    out.push((oct & 0xFF) as u8);
                    i += consumed;
                }
                b'\r' | b'\n' => {
                    i += 2;
                    if next == b'\r' && i < data.len() && data[i] == b'\n' {
                        i += 1;
                    }
                }
                _ => {
                    out.push(next);
                    i += 2;
                }
            }
        } else if b == b'(' {
            depth += 1;
            out.push(b);
            i += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return (out, i + 1);
            }
            out.push(b);
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    (out, i)
}

fn parse_pdf_hex_string(data: &[u8], start_after_lt: usize) -> (Vec<u8>, usize) {
    let mut hex_digits = Vec::new();
    let mut i = start_after_lt;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b == b'>' {
            break;
        }
        if b.is_ascii_hexdigit() {
            hex_digits.push(b);
        }
    }
    if !hex_digits.len().is_multiple_of(2) {
        hex_digits.push(b'0');
    }
    let mut out = Vec::with_capacity(hex_digits.len() / 2);
    for pair in hex_digits.as_chunks::<2>().0 {
        if let Ok(s) = std::str::from_utf8(pair)
            && let Ok(val) = u8::from_str_radix(s, 16)
        {
            out.push(val);
        }
    }
    (out, i)
}

fn extract_text_operators(stream_bytes: &[u8], out: &mut String) {
    let mut i = 0usize;
    let mut current_line = String::new();
    let mut pending_strings: Vec<Vec<u8>> = Vec::new();

    while i < stream_bytes.len() {
        let b = stream_bytes[i];
        if b == b'(' {
            let (lit, next) = parse_pdf_literal_string(stream_bytes, i + 1);
            pending_strings.push(lit);
            i = next;
        } else if b == b'<' && stream_bytes.get(i + 1) != Some(&b'<') {
            let (hex, next) = parse_pdf_hex_string(stream_bytes, i + 1);
            pending_strings.push(hex);
            i = next;
        } else if b == b'%' {
            while i < stream_bytes.len() && stream_bytes[i] != b'\n' && stream_bytes[i] != b'\r' {
                i += 1;
            }
        } else if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' {
            let start = i;
            if b == b'\'' || b == b'"' {
                i += 1;
            } else {
                while i < stream_bytes.len()
                    && (stream_bytes[i].is_ascii_alphanumeric() || stream_bytes[i] == b'*')
                {
                    i += 1;
                }
            }
            let op = &stream_bytes[start..i];
            match op {
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    for piece in pending_strings.drain(..) {
                        let s = decode_pdf_bytes_text(&piece);
                        if !s.is_empty() {
                            current_line.push_str(&s);
                        }
                    }
                    if op == b"'" || op == b"\"" {
                        if !current_line.trim().is_empty() {
                            if !out.is_empty() {
                                out.push('\n');
                            }
                            out.push_str(current_line.trim_end());
                        }
                        current_line.clear();
                    }
                }
                b"Td" | b"TD" | b"T*" | b"ET" => {
                    pending_strings.clear();
                    if !current_line.trim().is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(current_line.trim_end());
                    }
                    current_line.clear();
                }
                b"BT" => {
                    pending_strings.clear();
                }
                _ => {
                    // 非文本操作符清空未消费字符串，防止 PDF 元数据字面量混入正文。
                    if pending_strings.len() > 32 {
                        pending_strings.clear();
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    if !current_line.trim().is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(current_line.trim_end());
    }
}

fn extract_pdf_text(bytes: &[u8]) -> Result<String, String> {
    if !bytes.starts_with(b"%PDF") {
        return Err("不是有效的 PDF 文件头（缺少 %PDF）".into());
    }
    let has_encrypt = find_subslice(bytes, b"/Encrypt", 0).is_some();
    let mut out = String::new();
    let mut search_from = 0usize;
    let mut total_decompressed = 0usize;

    while let Some(pos) = find_subslice(bytes, b"stream", search_from) {
        // 确保 `stream` 是独立关键字（前面是字典闭合/空白，紧接 `\r\n` 或 `\n`）。
        let prev_ok = pos == 0 || bytes[pos - 1].is_ascii_whitespace() || bytes[pos - 1] == b'>';
        let after_kw = pos + 6;
        let stream_start = if !prev_ok {
            None
        } else if bytes.get(after_kw..after_kw + 2) == Some(b"\r\n") {
            Some(after_kw + 2)
        } else if bytes.get(after_kw) == Some(&b'\n') || bytes.get(after_kw) == Some(&b'\r') {
            Some(after_kw + 1)
        } else {
            None
        };

        let Some(data_start) = stream_start else {
            search_from = after_kw;
            continue;
        };
        let Some(end_kw) = find_subslice(bytes, b"endstream", data_start) else {
            break;
        };
        let mut data_end = end_kw;
        while data_end > data_start
            && (bytes[data_end - 1] == b'\n' || bytes[data_end - 1] == b'\r')
        {
            data_end -= 1;
        }

        let dict_window = &bytes[pos.saturating_sub(1024)..pos];
        let is_image = find_subslice(dict_window, b"/Image", 0).is_some();
        let is_flate = find_subslice(dict_window, b"/FlateDecode", 0).is_some();
        let raw_slice = &bytes[data_start..data_end];

        if !is_image {
            if is_flate {
                // 修复原因/依据：多个高压缩比 PDF 流叠加可绕过单流上限耗尽内存，
                // 必须在循环内累计 total_decompressed 并按剩余预算截流中止。
                let remaining = MAX_TOTAL_UNCOMPRESSED_BYTES.saturating_sub(total_decompressed);
                if remaining == 0 {
                    return Err("PDF 累计解压体积超过安全上限".into());
                }
                let stream_limit = MAX_ENTRY_UNCOMPRESSED_BYTES.min(remaining);
                match read_compressed_bounded(ZlibDecoder::new(raw_slice), stream_limit) {
                    Ok(decompressed) => {
                        total_decompressed = total_decompressed
                            .checked_add(decompressed.len())
                            .ok_or_else(|| "PDF 累计解压体积溢出".to_string())?;
                        if total_decompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
                            return Err("PDF 累计解压体积超过安全上限".into());
                        }
                        extract_text_operators(&decompressed, &mut out);
                    }
                    Err(e) if e.contains("上限") => {
                        return Err("PDF 累计解压体积超过安全上限".into());
                    }
                    Err(_) => {}
                }
            } else {
                extract_text_operators(raw_slice, &mut out);
            }
        }

        search_from = end_kw + 9;
        if out.len() > MAX_TOTAL_UNCOMPRESSED_BYTES {
            break;
        }
    }

    if out.trim().is_empty() {
        if has_encrypt {
            return Err("PDF 已加密（/Encrypt），无法在不提供密码时提取正文".into());
        }
        return Ok(format!(
            "[PDF 未提取到可选中文本，可能是扫描件/纯图像 PDF，共 {} 字节]",
            bytes.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::{DeflateEncoder, ZlibEncoder};
    use std::io::Write;

    /// 构造标准最小 ZIP 归档（含 Central Directory + EOCD）供 `.docx`/`.xlsx` 测试复用。
    fn build_test_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut central_dir = Vec::new();
        for &(name, content) in files {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(content).unwrap();
            let compressed = encoder.finish().unwrap();

            let lfh_offset = archive.len() as u32;
            let name_bytes = name.as_bytes();
            let comp_len = compressed.len() as u32;
            let uncomp_len = content.len() as u32;

            // Local File Header
            archive.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
            archive.extend_from_slice(&0u16.to_le_bytes()); // flags
            archive.extend_from_slice(&8u16.to_le_bytes()); // method = deflate
            archive.extend_from_slice(&0u32.to_le_bytes()); // mtime
            archive.extend_from_slice(&0u32.to_le_bytes()); // crc32 (reader 不校验 crc)
            archive.extend_from_slice(&comp_len.to_le_bytes());
            archive.extend_from_slice(&uncomp_len.to_le_bytes());
            archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
            archive.extend_from_slice(name_bytes);
            archive.extend_from_slice(&compressed);

            // Central Directory Header
            central_dir.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
            central_dir.extend_from_slice(&8u16.to_le_bytes()); // method = deflate
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // mtime
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // crc32
            central_dir.extend_from_slice(&comp_len.to_le_bytes());
            central_dir.extend_from_slice(&uncomp_len.to_le_bytes());
            central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central_dir.extend_from_slice(&lfh_offset.to_le_bytes());
            central_dir.extend_from_slice(name_bytes);
        }

        let cd_offset = archive.len() as u32;
        let cd_size = central_dir.len() as u32;
        archive.extend_from_slice(&central_dir);

        // End of Central Directory
        archive.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&(files.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(files.len() as u16).to_le_bytes());
        archive.extend_from_slice(&cd_size.to_le_bytes());
        archive.extend_from_slice(&cd_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // comment len
        archive
    }

    #[test]
    fn docx_extraction_parses_paragraphs_tabs_and_line_breaks() {
        let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Hello</w:t><w:tab/><w:t>World</w:t></w:r></w:p>
    <w:p><w:r><w:t>Second line</w:t><w:br/><w:t>Third</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
        let zip = build_test_zip(&[("word/document.xml", doc_xml)]);
        let text = extract_document_text(&zip, DocKind::Docx).unwrap();
        assert_eq!(text, "Hello\tWorld\nSecond line\nThird");
    }

    #[test]
    fn xlsx_extraction_resolves_shared_strings_and_sheets() {
        let workbook =
            br#"<workbook><sheets><sheet name="Summary" sheetId="1"/></sheets></workbook>"#;
        let shared = br#"<sst><si><t>Product</t></si><si><t>Alpha</t></si></sst>"#;
        let sheet1 = br#"<worksheet><sheetData>
          <row><c t="s"><v>0</v></c><c t="inlineStr"><is><t>Price</t></is></c></row>
          <row><c t="s"><v>1</v></c><c><v>42</v></c></row>
        </sheetData></worksheet>"#;
        let zip = build_test_zip(&[
            ("xl/workbook.xml", workbook),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet1),
        ]);
        let text = extract_document_text(&zip, DocKind::Xlsx).unwrap();
        assert_eq!(text, "=== Sheet: Summary ===\nProduct\tPrice\nAlpha\t42");
    }

    #[test]
    fn pdf_extraction_decodes_flate_stream_and_utf16be_text() {
        let stream_content = b"BT /F1 12 Tf 72 720 Td (Hello \\(PDF\\)) Tj T* [(Col1 ) -120 (Col2)] TJ T* <FEFF4E2D6587> Tj ET";
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(stream_content).unwrap();
        let compressed = z.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n<< /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" /Filter /FlateDecode >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");

        let text = extract_document_text(&pdf, DocKind::Pdf).unwrap();
        assert!(text.contains("Hello (PDF)"), "{text:?}");
        assert!(text.contains("Col1 Col2"), "{text:?}");
        assert!(text.contains("中文"), "{text:?}");
    }

    #[test]
    fn zip_bomb_ratio_guard_rejects_excessive_expansion() {
        let huge = vec![b'A'; 100 * 1024];
        let zip = build_test_zip(&[("word/document.xml", &huge)]);
        let err = extract_document_text(&zip, DocKind::Docx).unwrap_err();
        assert!(err.contains("压缩比") || err.contains("炸弹"), "{err}");
    }
}
