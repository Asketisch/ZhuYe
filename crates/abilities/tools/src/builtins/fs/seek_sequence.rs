//! 四级模糊文本序列定位辅助（`exact → trim_end → trim → Unicode 归一化` + EOF 锚点）。

/// 在 `lines` 中从 `start` 起按 4 级渐进归一化策略定位 `pattern` 的起始行号。
///
/// 若 `eof` 为 `true`，优先从文件末尾反向对齐（避免跨块误命中前文）。
pub fn seek_sequence(lines: &[&str], pattern: &[&str], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start.min(lines.len()));
    }
    if pattern.len() > lines.len() || start >= lines.len() {
        return None;
    }
    let search_start = if eof && lines.len() >= pattern.len() {
        lines.len() - pattern.len()
    } else {
        start
    };
    let last_start = lines.len() - pattern.len();
    if search_start > last_start {
        return None;
    }

    // 1. 精确匹配
    if let Some(i) = (search_start..=last_start).find(|&i| lines[i..i + pattern.len()] == *pattern)
    {
        return Some(i);
    }
    // 2. 忽略行尾空白
    if let Some(i) = (search_start..=last_start).find(|&i| {
        lines[i..i + pattern.len()]
            .iter()
            .zip(pattern.iter())
            .all(|(a, b)| a.trim_end() == b.trim_end())
    }) {
        return Some(i);
    }
    // 3. 忽略首尾空白
    if let Some(i) = (search_start..=last_start).find(|&i| {
        lines[i..i + pattern.len()]
            .iter()
            .zip(pattern.iter())
            .all(|(a, b)| a.trim() == b.trim())
    }) {
        return Some(i);
    }
    // 4. Unicode 标点与空白归一化（弯引号、破折号、不换行空格）
    let norm_pat: Vec<String> = pattern.iter().map(|s| normalize_unicode_line(s)).collect();
    (search_start..=last_start).find(|&i| {
        lines[i..i + pattern.len()]
            .iter()
            .zip(norm_pat.iter())
            .all(|(a, b)| normalize_unicode_line(a) == *b)
    })
}

fn normalize_unicode_line(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_level_fuzzy_seek_and_eof_anchor() {
        let lines = vec![
            "fn a() {",
            "    let x = 1;  ",
            "  let s = \u{201C}hi\u{201D};",
            "}",
        ];
        assert_eq!(seek_sequence(&lines, &["fn a() {"], 0, false), Some(0));
        assert_eq!(
            seek_sequence(&lines, &["    let x = 1;"], 0, false),
            Some(1)
        );
        assert_eq!(seek_sequence(&lines, &["let x = 1;"], 0, false), Some(1));
        assert_eq!(
            seek_sequence(&lines, &["let s = \"hi\";"], 0, false),
            Some(2)
        );
        assert_eq!(seek_sequence(&lines, &["}"], 0, true), Some(3));
        assert_eq!(seek_sequence(&lines, &["missing"], 0, false), None);
    }
}
