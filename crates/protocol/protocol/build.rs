//! 编译期从线格式枚举源码提取变体 wire 名,生成 `wire` 模块常量。
//!
//! 修复原因/依据:`Op` / `EventMsg` / `RolloutRecord` 的变体名单此前只存在于
//! 源码,运行中的二进制无法报告自己支持的线格式集,下游(CLI / Desktop /
//! 双 SDK)只能各自手抄清单、必然漂移。这里在编译期解析同一份源码,清单永不
//! 过期。解析口径与 `tests/it/event_contract.rs`、`scripts/release/release_sdk.sh
//! check_docs`、`scripts/checks/protocol_shape.py` 一致:枚举体内缩进 4 空格、以大写
//! 标识符开头的行即变体,serde `rename_all = "snake_case"` 同步换算为 wire 名。
//!
//! 本脚本零依赖(只用 std),不给协议 crate 引入任何 build-dependency。

use std::fmt::Write as _;
use std::path::Path;

/// 需要提取的三组「常量名 / 枚举名 / 源文件(相对 crate 根)」。
const SPECS: [(&str, &str, &str); 3] = [
    ("OP_WIRE_NAMES", "Op", "src/op.rs"),
    ("EVENT_MSG_WIRE_NAMES", "EventMsg", "src/event_msg/mod.rs"),
    (
        "ROLLOUT_RECORD_WIRE_NAMES",
        "RolloutRecord",
        "src/recorder.rs",
    ),
];

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("缺少 CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest_dir);
    let mut generated = String::new();
    for (const_name, enum_name, rel) in SPECS {
        let path = root.join(rel);
        // 只在这三个源文件变化时重跑,避免协议 crate 的构建指纹被无关改动扰动。
        println!("cargo:rerun-if-changed={}", path.display());
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("读取 {rel} 失败:{error}"));
        let names = wire_names(&source, enum_name)
            .unwrap_or_else(|| panic!("{rel} 中找不到 `pub enum {enum_name}`"));
        assert!(
            !names.is_empty(),
            "{rel} 的 `pub enum {enum_name}` 解析出 0 个变体,解析口径失效"
        );
        writeln!(
            generated,
            "/// `{enum_name}` 全部变体的 wire 名(编译期由 build.rs 从源码生成,勿手改)。"
        )
        .unwrap();
        writeln!(generated, "pub const {const_name}: &[&str] = &[").unwrap();
        for name in &names {
            writeln!(generated, "    \"{}\",", name.escape_default()).unwrap();
        }
        writeln!(generated, "];").unwrap();
    }
    let out_dir = std::env::var("OUT_DIR").expect("缺少 OUT_DIR");
    std::fs::write(Path::new(&out_dir).join("wire_names.rs"), generated)
        .expect("写入 wire_names.rs 失败");
}

/// 从源码中提取 `pub enum <enum_name>` 的变体并换算为 serde snake_case wire 名。
///
/// 三个枚举均为 `#[serde(tag = "type", rename_all = "snake_case")]` 且没有逐
/// 变体 rename。一旦有人在变体上加 `#[serde(rename = ...)]` 或写出非预期形态
/// 的变体行,这里直接 panic 而不是静默漏项——清单失真比编译失败代价高得多。
fn wire_names(source: &str, enum_name: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = source.lines().collect();
    let header_prefix = format!("pub enum {enum_name} ");
    let begin = lines.iter().position(|line| {
        line.starts_with(&header_prefix) || *line == format!("pub enum {enum_name} {{")
    })?;
    let mut pending_is_attribute = false;
    let mut names = Vec::new();
    for line in &lines[begin + 1..] {
        if *line == "}" {
            return Some(names);
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("///") || trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with('#') {
            // 变体属性:只允许 serde tag/rename_all 之外的普通属性;逐变体 rename
            // 会改变 wire 名,必须先在本脚本实现再启用。
            pending_is_attribute = trimmed.contains("rename");
            continue;
        }
        if !trimmed.starts_with(|c: char| c.is_ascii_uppercase()) {
            continue;
        }
        assert!(
            !pending_is_attribute,
            "`{enum_name}` 的变体带 rename 属性,build.rs 尚未支持逐变体 rename,请先同步解析逻辑"
        );
        let ident: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let rest = trimmed[ident.len()..].trim_start();
        assert!(
            rest.starts_with('{') || rest.starts_with('(') || rest.starts_with(','),
            "`{enum_name}` 的变体行形态超出解析口径:{line:?}"
        );
        names.push(serde_snake_case(&ident));
    }
    None
}

/// 按 serde 的 `rename_all = "snake_case"` 规则转换 Rust 标识符。
///
/// 与 `tests/it/event_contract.rs` 的同名函数逐字一致:小写字母或数字后跟大写
/// 字母为词界;连续大写缩写后跟「大写 + 小写」(如 `McpElicitation` 的 `pE`)
/// 为词界。
fn serde_snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, ch) in name.chars().enumerate() {
        let prev = index.checked_sub(1).and_then(|i| name.chars().nth(i));
        let next = name.chars().nth(index + 1);
        let boundary = index > 0
            && ch.is_uppercase()
            && (prev.is_some_and(|p| p.is_lowercase() || p.is_numeric())
                || (prev.is_some_and(|p| p.is_uppercase())
                    && next.is_some_and(|n| n.is_lowercase())));
        if boundary {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    out
}
