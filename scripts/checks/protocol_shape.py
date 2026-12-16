#!/usr/bin/env python3
"""协议形状快照、冻结守卫与跨版本能力差异。

背景(修复原因/依据):Protocol v0 的规则是「既有 `Op` / `EventMsg` /
`RolloutRecord` 变体字段与 wire 名不可改动,新变体非破坏追加」,但此前只有
`EventMsg` 靠 `tests/contracts/events.json` 的 serde roundtrip 做到字段级守护;
`Op`(客户端 → 引擎)与 `RolloutRecord`(JSONL 持久化,影响跨版本恢复)没有任何
字段级守卫,下游(Desktop / TUI / 双 SDK)升级 `zhuye-agent` 时也无从得知「两个
版本之间协议到底变了什么」。本脚本以 `crates/protocol/protocol/src` 为唯一真源:

  --write            重新生成 tests/contracts/protocol_shape.json(唯一手改键:approved_breaking)
  --check            门禁:快照与源码一致,且不存在未批准的破坏性变更
  diff A [B]         两个 git 版本(A 必填;B 缺省为工作区)之间的协议形状差异报告

判定口径(与 serde 派生一致):
  - 变体 / 字段被删、wire 名变化、字段类型变化、可选变必填、新增必填字段 → 破坏
  - 新变体、新增 `#[serde(default)]` 或 `Option<T>` 字段 → 增量(仍需 --write 刷新快照)
  - 破坏性变更必须把其键登记进 approved_breaking(附理由),否则门禁必红

用法示例:
  python3 scripts/checks/protocol_shape.py --check
  python3 scripts/checks/protocol_shape.py --write
  python3 scripts/checks/protocol_shape.py diff v0.1.20 main            # 下游升级 submodule 前的接线清单
  python3 scripts/checks/protocol_shape.py diff HEAD~1 --json
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
PROTO_SRC = "crates/protocol/protocol/src"
SNAPSHOT = ROOT / "tests/contracts/protocol_shape.json"
WIRE_ENUMS = ("Op", "EventMsg", "RolloutRecord")
SNAPSHOT_COMMENT = (
    "协议形状快照:由 scripts/checks/protocol_shape.py --write 从 crates/protocol/protocol/src 生成,"
    "除 approved_breaking 外勿手改。"
)

_IDENT = r"[A-Za-z_][A-Za-z0-9_]*"
_ITEM_RE = re.compile(rf"^pub (struct|enum) ({_IDENT})\b", re.MULTILINE)
_CHAR_LIT = re.compile(r"'(\\u\{[0-9a-fA-F]+\}|\\.|[^\\'])'")
_RAW_STR = re.compile(r'b?r(#*)"')
_WORD_RE = re.compile(r"[A-Z]+(?=[A-Z][a-z])|[A-Z][a-z0-9]*|[a-z0-9]+|[A-Z]+")

OPEN, CLOSE = "({[", ")}]"


# ── 源码读取 ───────────────────────────────────────────────────────────────

def read_sources(rev: str | None) -> dict[str, str]:
    """读取协议 crate 全部 Rust 源码;`rev = None` 表示工作区。"""
    if rev is None:
        base = ROOT / PROTO_SRC
        return {
            p.relative_to(ROOT).as_posix(): p.read_text(encoding="utf-8")
            for p in sorted(base.rglob("*.rs"))
        }
    tree = subprocess.run(
        ["git", "-C", str(ROOT), "ls-tree", "-r", "--name-only", rev],
        capture_output=True,
        text=True,
    )
    if tree.returncode != 0:
        raise SystemExit(f"无法读取版本 {rev!r}:{tree.stderr.strip()}")
    paths = tree.stdout.split("\n")
    # 协议源码根 = 含 event_msg/mod.rs 的 src 目录。目录布局在历史上换过多次
    # (品牌前缀目录 → crates/protocol/src → 六层重构后的 crates/protocol/protocol/src),
    # 跨版本 diff 的起点常常是老 tag,所以按锚点文件发现而不是写死路径;
    # 出现多份时取层级最浅的那份(主 crate)。
    anchors = [path for path in paths if path.endswith("/event_msg/mod.rs")]
    if not anchors:
        raise SystemExit(f"版本 {rev!r} 下找不到 event_msg/mod.rs,无法定位协议源码根")
    src_root = min((anchor[: -len("event_msg/mod.rs")] for anchor in anchors), key=lambda p: (p.count("/"), len(p)))
    listed = [path for path in paths if path.startswith(src_root) and path.endswith(".rs")]
    sources: dict[str, str] = {}
    for path in filter(lambda line: line.endswith(".rs"), listed):
        shown = subprocess.run(
            ["git", "-C", str(ROOT), "show", f"{rev}:{path}"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        sources[path] = shown
    if not sources:
        raise SystemExit(f"版本 {rev!r} 的 {src_root} 下找不到 Rust 源码")
    return sources


def mask_rust(text: str) -> str:
    """把注释与字符串 / 字符字面量替换成空格(保留换行),让括号配对可信。

    协议源码的 doc 注释里有大量 `{"type": "..."}` JSON 样例,直接数字符会错配。
    """
    out = list(text)
    i, n = 0, len(text)

    def blank(a: int, b: int) -> None:
        for j in range(a, b):
            if out[j] != "\n":
                out[j] = " "

    while i < n:
        ch = text[i]
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = n if end < 0 else end
            blank(i, end)
            i = end
        elif text.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif (raw := _RAW_STR.match(text, i)) is not None:
            # 原始字符串 r"..." / r#"..."#;r#ident 这类裸标识符不匹配本模式。
            closer = '"' + raw.group(1)
            end = text.find(closer, raw.end())
            end = n if end < 0 else end + len(closer)
            blank(i, end)
            i = end
        elif ch == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            blank(i, j + 1)
            i = j + 1
        elif ch == "'" and (lit := _CHAR_LIT.match(text, i)) is not None:
            blank(i, lit.end())
            i = lit.end()
        else:
            i += 1
    return "".join(out)


def split_top_level(masked: str, original: str, sep: str = ",") -> list[str]:
    """按顶层分隔符切片,返回与 masked 同位置的 original 片段。

    调用方只在类型 / 变体定义体内切片,所以 `<` / `>` 一律按泛型尖括号计深度
    (`->` 里的 `>` 除外):否则 rustfmt 把 `Option<\n String,\n>` 排成多行时,
    泛型实参之间的逗号会被当成字段分隔符。
    """
    parts, depth, angles, start = [], 0, 0, 0
    for i, ch in enumerate(masked):
        if ch in OPEN:
            depth += 1
        elif ch in CLOSE:
            depth -= 1
        elif ch == "<":
            angles += 1
        elif ch == ">" and masked[i - 1 : i] != "-":
            angles = max(angles - 1, 0)
        elif ch == sep and depth == 0 and angles == 0:
            parts.append(original[start:i])
            start = i + 1
    tail = original[start:]
    if tail.strip():
        parts.append(tail)
    return parts


def strip_attrs_and_comments(masked: str, original: str) -> tuple[list[str], str, str]:
    """剥离前导属性与注释,返回(属性原文列表,剩余 masked,剩余原文)。

    属性分组从 `#` 到与之配对的 `]`(支持多行 `#[derive(...)]`)。
    """
    attrs: list[str] = []
    i = 0
    while True:
        j = i
        while j < len(masked) and masked[j].isspace():
            j += 1
        if j >= len(masked) or masked[j] != "#":
            return attrs, masked[j:], original[j:]
        depth, k = 0, j + 1
        if k < len(masked) and masked[k] == "!":
            k += 1
        if k >= len(masked) or masked[k] != "[":
            return attrs, masked[j:], original[j:]
        while k < len(masked):
            if masked[k] in OPEN:
                depth += 1
            elif masked[k] in CLOSE:
                depth -= 1
                if depth == 0:
                    break
            k += 1
        attrs.append(original[j : k + 1])
        i = k + 1


def serde_args(attrs: list[str]) -> list[tuple[str, str | None]]:
    """提取全部 `#[serde(...)]` 的参数列表:`(键, 值)`。"""
    args: list[tuple[str, str | None]] = []
    for attr in attrs:
        match = re.match(r"#\[\s*serde\s*\((.*)\)\s*\]\s*$", attr, re.DOTALL)
        if not match:
            continue
        masked = mask_rust(match.group(1))
        for part in split_top_level(masked, match.group(1)):
            key, sep, value = part.partition("=")
            key = key.strip()
            if key:
                args.append((key, value.strip().strip('"') if sep else None))
    return args


def serde_flag(attrs: list[str], *names: str) -> bool:
    return any(key in names for key, _ in serde_args(attrs))


def serde_value(attrs: list[str], name: str) -> str | None:
    for key, value in serde_args(attrs):
        if key == name:
            return value
    return None


def serde_snake_case(name: str) -> str:
    """serde `rename_all = "snake_case"` 的逐字符词界规则(与 build.rs 同算法)。"""
    out: list[str] = []
    for index, ch in enumerate(name):
        prev = name[index - 1] if index else None
        next_ch = name[index + 1] if index + 1 < len(name) else None
        boundary = (
            index > 0
            and ch.isupper()
            and (
                (prev is not None and (prev.islower() or prev.isdigit()))
                or (prev is not None and prev.isupper() and next_ch is not None and next_ch.islower())
            )
        )
        if boundary:
            out.append("_")
        out.append(ch.lower())
    return "".join(out)


def apply_rename_all(style: str | None, name: str) -> str:
    """按 serde `rename_all` 换算 wire 名;`None` 保持原标识符。"""
    if not style:
        return name
    if style == "snake_case":
        return serde_snake_case(name)
    if style == "SCREAMING_SNAKE_CASE":
        return serde_snake_case(name).upper()
    words = _WORD_RE.findall(name) or [name]
    if len(words) == 1 and "_" in name:
        words = name.strip("_").split("_")
    lower = [word.lower() for word in words]
    table = {
        "lowercase": "".join(lower),
        "UPPERCASE": "".join(lower).upper(),
        "PascalCase": "".join(word[:1].upper() + word[1:] for word in words),
        "camelCase": lower[0] + "".join(word[:1].upper() + word[1:] for word in words[1:]),
        "kebab-case": "-".join(lower),
        "SCREAMING-KEBAB-CASE": "-".join(lower).upper(),
    }
    return table.get(style, name)


# ── 形状提取 ───────────────────────────────────────────────────────────────

def normalize_type(text: str) -> str:
    """类型文本规范化:折叠换行,统一逗号与泛型尖括号两侧的排版空格。

    快照以类型文本做跨版本比对,`Option<\n String,\n>` 与 `Option<String>` 必须相等。
    规范形:泛型内 `", "` 分隔、无尾逗号、尖括号内侧无空格。
    """
    text = re.sub(r"\s*,\s*", ", ", " ".join(text.split()))
    text = re.sub(r",\s*>", ">", text)
    text = re.sub(r"<\s+", "<", text)
    return re.sub(r"\s+>", ">", text)


def parse_fields(masked_body: str, original_body: str, container_attrs: list[str]) -> dict[str, dict]:
    """解析结构体 / 结构体变体的命名字段 → `{wire 名: {type, optional}}`。"""
    rename_all = serde_value(container_attrs, "rename_all")
    container_default = serde_flag(container_attrs, "default")
    fields: dict[str, dict] = {}
    for raw in split_top_level(masked_body, original_body):
        attrs, _, rest = strip_attrs_and_comments(mask_rust(raw), raw)
        match = re.match(
            rf"\s*(?:pub(?:\([^)]*\))?\s+)?(r#)?({_IDENT})\s*:\s*(.+?)\s*$", rest, re.DOTALL
        )
        if not match:
            if rest.strip():
                raise ValueError(f"无法解析字段:{rest.strip()[:80]!r}")
            continue
        wire = serde_value(attrs, "rename") or apply_rename_all(rename_all, match.group(2))
        field_type = normalize_type(match.group(3))
        optional = container_default or serde_flag(attrs, "default", "flatten") or bool(
            re.match(r"(?:std::)?Option\s*<", field_type)
        )
        fields[wire] = {"type": field_type, "optional": optional}
    return fields


def preceding_attrs(masked: str, original: str, item_start: int) -> list[str]:
    """收集紧贴在定义之前的属性(`#[serde(tag = ...)]` 写在 `pub enum` 上一行)。

    自定义行逐行向上扩展:扩展后的块以 `#` 开头且括号配平才纳入(支持多行
    `#[derive(...)]`);遇到空行(doc 注释已掩码)或普通定义即停。
    """
    attrs: list[str] = []
    line_start = masked.rfind("\n", 0, item_start) + 1
    while True:
        prev_end = line_start - 1
        prev_start = masked.rfind("\n", 0, prev_end) + 1
        if prev_end <= 0 or not masked[prev_start:prev_end].strip():
            break
        block = masked[prev_start:item_start]
        depth, valid = 0, block.lstrip().startswith("#")
        for ch in block:
            depth += ch in OPEN
            depth -= ch in CLOSE
            if depth < 0:
                valid = False
        if not valid:
            break
        line_start = prev_start
        if depth == 0:
            attrs.insert(0, original[line_start:item_start].strip())
            item_start = line_start
    return attrs


def type_names_in(text: str) -> set[str]:
    """类型文本里出现的全部标识符(用于在本地定义表中查可达载荷)。"""
    return set(re.findall(_IDENT, text))


def build_shape(sources: dict[str, str], wire_enums: tuple[str, ...] = WIRE_ENUMS) -> dict:
    """从源码集合提取三组线格式枚举及其可达载荷的形状。"""
    # defs[名] = (struct|enum, 属性列表, 掩码后的体内文本, 原文体内文本)
    defs: dict[str, tuple[str, list[str], str, str]] = {}
    for text in sources.values():
        masked = mask_rust(text)
        for match in _ITEM_RE.finditer(masked):
            kind, name = match.group(1), match.group(2)
            cursor = match.end()
            while cursor < len(masked) and masked[cursor] not in "{;(":
                cursor += 1
            if cursor >= len(masked) or masked[cursor] == ";":
                defs[name] = (kind, preceding_attrs(masked, text, match.start()), "", "")
                continue
            open_ch = masked[cursor]
            depth, end = 0, cursor
            while end < len(masked):
                if masked[end] in OPEN:
                    depth += 1
                elif masked[end] in CLOSE:
                    depth -= 1
                    if depth == 0:
                        break
                end += 1
            attrs, body_masked, body_orig = strip_attrs_and_comments(
                masked[cursor + 1 : end], text[cursor + 1 : end]
            )
            attrs = preceding_attrs(masked, text, match.start()) + attrs
            if open_ch == "(":
                # 元组结构体(如 `pub struct ThreadId(pub Uuid);`):体内只存类型文本。
                # 元组字段可能带可见性前缀(`pub Uuid`),只保留类型。
                tuple_types = [
                    normalize_type(re.sub(r"^\s*(?:pub(?:\([^)]*\))?\s+)?", "", mask_rust(part)))
                    for part in split_top_level(body_masked, body_orig)
                ]
                defs[name] = (kind, attrs, "", "tuple:" + "|".join(tuple_types))
            else:
                defs[name] = (kind, attrs, body_masked, body_orig)

    def enum_variants(name: str) -> dict:
        _, attrs, body_masked, body_orig = defs[name]
        rename_all = serde_value(attrs, "rename_all")
        variants: dict[str, dict] = {}
        for raw in split_top_level(body_masked, body_orig):
            variant_attrs, masked_rest, rest = strip_attrs_and_comments(mask_rust(raw), raw)
            head = re.match(rf"\s*({_IDENT})", masked_rest)
            if not head or serde_flag(variant_attrs, "skip"):
                continue
            rust = head.group(1)
            entry: dict = {"rust": rust}
            opener = re.search(r"[{(]", masked_rest[head.end() :])
            if not opener:
                entry["shape"] = "unit"
            elif opener.group() == "{":
                entry["shape"] = "struct"
                start = head.end() + opener.end()
                entry["fields"] = parse_fields(
                    masked_rest[start:-1], rest[start:-1], variant_attrs
                )
            else:
                start = head.end() + opener.end()
                # 去掉变体收尾的 `)`:元组体内按顶层逗号切片。
                inner_m, inner_o = masked_rest[start:].rstrip()[:-1], rest[start:].rstrip()[:-1]
                types = [
                    normalize_type(re.sub(r"^\s*(?:pub(?:\([^)]*\))?\s+)?", "", mask_rust(part)))
                    for part in split_top_level(inner_m, inner_o)
                ]
                entry["shape"] = "newtype" if len(types) == 1 else "tuple"
                entry["types"] = types
            variants[serde_value(variant_attrs, "rename") or apply_rename_all(rename_all, rust)] = entry
        return {
            "tag": serde_value(attrs, "tag"),
            "untagged": serde_flag(attrs, "untagged"),
            "variants": variants,
        }

    shapes: dict[str, dict] = {}

    def shape_of(name: str) -> dict:
        """任意顶层类型的形状(枚举 / 结构体 / 元组),带缓存。"""
        if name not in shapes:
            kind, attrs, body_masked, body_orig = defs[name]
            if kind == "enum":
                shapes[name] = enum_variants(name) | {"kind": "enum"}
            elif not body_masked and body_orig.startswith("tuple:"):
                shapes[name] = {"kind": "tuple", "types": body_orig[len("tuple:") :].split("|")}
            else:
                shapes[name] = {"kind": "struct", "fields": parse_fields(body_masked, body_orig, attrs)}
        return shapes[name]

    def referenced_types(shape: dict) -> list[str]:
        if shape["kind"] == "enum":
            return [t for v in shape["variants"].values() for t in v.get("types", [])] + [
                f["type"] for v in shape["variants"].values() for f in v.get("fields", {}).values()
            ]
        if shape["kind"] == "struct":
            return [f["type"] for f in shape["fields"].values()]
        return list(shape["types"])

    enums = {name: enum_variants(name) for name in wire_enums}
    # 从三组线格式枚举出发做可达闭包:只有真正上线的载荷类型才进快照。
    pending = [t for enum in enums.values() for v in enum["variants"].values() for t in v.get("types", [])]
    pending += [f["type"] for enum in enums.values() for v in enum["variants"].values() for f in v.get("fields", {}).values()]
    reachable: set[str] = set()
    while pending:
        for ident in type_names_in(pending.pop()):
            if ident in defs and ident not in reachable and ident not in wire_enums:
                reachable.add(ident)
                pending.extend(referenced_types(shape_of(ident)))
    payloads = {name: shape_of(name) for name in sorted(reachable)}
    return {"comment": SNAPSHOT_COMMENT, "approved_breaking": {}, "enums": enums, "payloads": payloads}


# ── 差异判定 ───────────────────────────────────────────────────────────────

BREAKING, ADDITIVE = "breaking", "additive"


def _diff_fields(prefix: str, before: dict | None, after: dict | None, out: list[tuple[str, str, str]]) -> None:
    before, after = before or {}, after or {}
    for wire, field in before.items():
        key = f"{prefix}.{wire}"
        if wire not in after:
            out.append((BREAKING, key, f"字段被删或改名(原类型 {field['type']})"))
        else:
            # 类型与可选性各自独立判定:一次改动同时踩两条时两条都要报。
            if after[wire]["type"] != field["type"]:
                out.append((BREAKING, key, f"字段类型变化:{field['type']} → {after[wire]['type']}"))
            if field["optional"] and not after[wire]["optional"]:
                out.append((BREAKING, key, "字段由可选变为必填"))
    for wire, field in after.items():
        if wire not in before:
            cls = ADDITIVE if field["optional"] else BREAKING
            out.append((cls, f"{prefix}.{wire}", f"新增{'可选' if field['optional'] else '必填'}字段 {field['type']}"))


def _diff_variants(prefix: str, before: dict, after: dict, out: list[tuple[str, str, str]]) -> None:
    rust_after = {v["rust"]: wire for wire, v in after.items()}
    for wire, variant in before.items():
        key = f"{prefix}/{wire}"
        if wire not in after:
            if variant["rust"] in rust_after:
                out.append((BREAKING, key, f"wire 名变化:{wire} → {rust_after[variant['rust']]}"))
            else:
                out.append((BREAKING, key, "变体被删"))
            continue
        now = after[wire]
        if now["shape"] != variant["shape"]:
            out.append((BREAKING, key, f"变体形态变化:{variant['shape']} → {now['shape']}"))
            continue
        if variant["shape"] == "struct":
            _diff_fields(key, variant["fields"], now["fields"], out)
        elif variant.get("types") != now.get("types"):
            out.append((BREAKING, key, f"载荷类型变化:{variant.get('types')} → {now.get('types')}"))
    for wire in after:
        if wire not in before:
            out.append((ADDITIVE, f"{prefix}/{wire}", "新增变体"))


def classify(before: dict, after: dict) -> list[tuple[str, str, str]]:
    """判定 `before → after` 的全部差异:`(级别, 键, 说明)`。"""
    out: list[tuple[str, str, str]] = []
    for name in WIRE_ENUMS:
        old, new = before["enums"].get(name), after["enums"].get(name)
        if old is None or new is None:
            out.append((BREAKING, name, "线格式枚举缺失"))
            continue
        if old["tag"] != new["tag"] or old["untagged"] != new["untagged"]:
            out.append((BREAKING, name, "枚举 tagging 方式变化"))
        _diff_variants(name, old["variants"], new["variants"], out)
    old_payloads, new_payloads = before.get("payloads", {}), after.get("payloads", {})
    for name, payload in old_payloads.items():
        if name not in new_payloads:
            out.append((ADDITIVE, f"payload/{name}", "载荷类型不再被协议引用"))
            continue
        now = new_payloads[name]
        if payload["kind"] != now["kind"]:
            out.append((BREAKING, f"payload/{name}", f"载荷形态变化:{payload['kind']} → {now['kind']}"))
        elif payload["kind"] == "enum":
            _diff_variants(f"payload/{name}", payload["variants"], now["variants"], out)
        elif payload["kind"] == "struct":
            _diff_fields(f"payload/{name}", payload.get("fields"), now.get("fields"), out)
        elif payload.get("types") != now.get("types"):
            out.append((BREAKING, f"payload/{name}", "元组载荷类型变化"))
    added = [name for name in new_payloads if name not in old_payloads]
    if added:
        out.append((ADDITIVE, "payload", f"新增载荷类型 {len(added)} 个:{', '.join(sorted(added))}"))
    for enum_name, enum in after["enums"].items():
        old_order = list(before["enums"].get(enum_name, {}).get("variants", {}))
        new_names = [w for w in enum["variants"] if w not in old_order]
        if new_names and list(enum["variants"])[-len(new_names) :] != new_names:
            out.append((ADDITIVE, f"{enum_name}", f"新变体未追加在末尾:{', '.join(new_names)}(协议约定追加末尾)"))
    return sorted(set(out))


def shape_only(snapshot: dict) -> dict:
    return {"enums": snapshot["enums"], "payloads": snapshot.get("payloads", {})}


# ── 命令 ──────────────────────────────────────────────────────────────────

def load_snapshot() -> dict:
    return json.loads(SNAPSHOT.read_text(encoding="utf-8"))


def cmd_write() -> int:
    shape = build_shape(read_sources(None))
    approved = load_snapshot().get("approved_breaking", {}) if SNAPSHOT.exists() else {}
    document = {"comment": SNAPSHOT_COMMENT, "approved_breaking": approved} | shape
    # 已批准键只在本次仍判为破坏时保留;刷新后基线前移,审批随之消费。
    if SNAPSHOT.exists():
        breaking = {key for level, key, _ in classify(load_snapshot(), document) if level == BREAKING}
        document["approved_breaking"] = {k: v for k, v in approved.items() if k in breaking}
    SNAPSHOT.write_text(json.dumps(document, ensure_ascii=False, indent=2, sort_keys=False) + "\n", encoding="utf-8")
    counts = {name: len(enum["variants"]) for name, enum in shape["enums"].items()}
    print(f"已写入 {SNAPSHOT.relative_to(ROOT).as_posix()}:{counts} + 载荷 {len(shape['payloads'])} 个")
    return 0


def evaluate(committed: dict, current: dict) -> tuple[int, list[str]]:
    """判定「已提交快照 → 当前源码」:返回(退出码, 报告行)。0 = 通过,1 = 必红。"""
    approved = committed.get("approved_breaking", {})
    differences = classify(committed, current)
    if not differences:
        counts = {name: len(enum["variants"]) for name, enum in current["enums"].items()}
        return 0, [f"协议形状快照与源码一致:{counts} + 载荷 {len(current.get('payloads', {}))} 个,0 破坏 0 增量"]
    lines = []
    unapproved = 0
    for level, key, note in differences:
        if level == BREAKING and key in approved:
            lines.append(f"  [破坏(已批准)] {key}:{note}")
        elif level == BREAKING:
            unapproved += 1
            lines.append(f"  [破坏] {key}:{note}")
        else:
            lines.append(f"  [增量] {key}:{note}")
    if unapproved:
        lines.append(
            f"协议冻结守卫失败:{unapproved} 处未批准的破坏性变更。Protocol v0 只允许非破坏追加;"
            "确属有意的破坏性变更,请在 tests/contracts/protocol_shape.json 的 approved_breaking 登记键并附理由。"
        )
        return 1, lines
    if shape_only(committed) != shape_only(current):
        lines.append("协议形状有增量:请运行 python3 scripts/checks/protocol_shape.py --write 刷新快照后一并提交。")
        return 1, lines
    return 0, ["协议形状快照与源码一致(破坏性变更均已批准)"]


def cmd_check() -> int:
    if not SNAPSHOT.exists():
        print(
            f"缺少快照 {SNAPSHOT.relative_to(ROOT).as_posix()},请先运行 scripts/checks/protocol_shape.py --write",
            file=sys.stderr,
        )
        return 1
    code, lines = evaluate(load_snapshot(), build_shape(read_sources(None)))
    print("\n".join(lines), file=sys.stderr if code else sys.stdout)
    return code


def cmd_diff(rev_a: str, rev_b: str | None, as_json: bool) -> int:
    before = build_shape(read_sources(rev_a))
    after = build_shape(read_sources(rev_b))
    differences = classify(before, after)
    if as_json:
        print(json.dumps({"from": rev_a, "to": rev_b or "WORKTREE", "differences": [dict(zip(("level", "key", "note"), d)) for d in differences]}, ensure_ascii=False, indent=2))
    elif not differences:
        print(f"{rev_a} → {rev_b or '工作区'}:协议形状无差异")
    else:
        print(f"{rev_a} → {rev_b or '工作区'}:共 {len(differences)} 处差异")
        for level, key, note in differences:
            print(f"  [{'破坏' if level == BREAKING else '新增'}] {key}:{note}")
    return 0


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    # `diff A [B]` 的 `diff` 只是关键字,不是版本号。
    wants_diff = bool(argv) and argv[0] == "diff"
    if wants_diff:
        argv = argv[1:]
    parser = argparse.ArgumentParser(description="协议形状快照、冻结守卫与跨版本能力差异")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--write", action="store_true", help="重新生成快照")
    mode.add_argument("--check", action="store_true", help="门禁:快照一致且无未批准的破坏性变更")
    mode.add_argument("rev_a", nargs="?", help="diff 起点版本")
    parser.add_argument("rev_b", nargs="?", help="diff 终点版本(缺省为工作区)")
    parser.add_argument("--json", action="store_true", help="diff 以 JSON 输出")
    args = parser.parse_args(argv)
    if args.write:
        return cmd_write()
    if args.check:
        return cmd_check()
    if args.rev_a:
        return cmd_diff(args.rev_a, args.rev_b, args.json)
    if wants_diff:
        parser.error("diff 需要起点版本,例如:protocol_shape.py diff v0.1.20 main")
    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
