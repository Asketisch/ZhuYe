#!/usr/bin/env python3
"""协议变体计数的散文同步门禁。

修复原因/依据:`Op` / `EventMsg` 的散文计数（如「30 种 Op / 66 种 EventMsg」）
靠人工维护，连续新增变体后与源码脱节；既有 `release_sdk.sh check_docs` 只校验
README 是否收录全集，不校验散文数字。本脚本按同一口径从源码提取变体数，再核对
约定文档里所有 `Op` / `EventMsg` 的计数表述，不一致即失败。

用法：python3 scripts/checks/check_protocol_counts.py
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
OP_RS = ROOT / "crates/protocol/protocol/src/op.rs"
EVENT_RS = ROOT / "crates/protocol/protocol/src/event_msg/mod.rs"

# 纳入核对的文档：只扫描述「全集规模」的正式文档。增量表述（「新增 2 个 Op」）
# 由负向断言排除，避免把增量误判为总数。
DOCS = [
    "AGENTS.md",
    "README.md",
    "README.en.md",
    "docs/architecture/architecture.md",
    "docs/architecture/architecture.en.md",
    "docs/architecture/features.md",
    "docs/architecture/features.en.md",
    "crates/protocol/AGENTS.md",
    "crates/protocol/protocol/AGENTS.md",
    "sdks/AGENTS.md",
    "sdks/PROTOCOL.md",
    "sdks/PROTOCOL.en.md",
]

# 计数表述的四种形态（中文在前 / 中文在后 / 英文在前 / 英文在后），
# 统一用命名捕获组 `name`（枚举名）与 `count`（散文里的数字）。
_NOT_INCREMENT = r"(?<!新增)(?<!新增 )(?<!增加)(?<!增加 )"
COUNT_PATTERNS = [
    re.compile(_NOT_INCREMENT + r"(?P<count>\d+)\s*(?:种|个)\s*`?(?P<name>Op|EventMsg)`?"),
    re.compile(r"`(?P<name>Op|EventMsg)`\s*[（(]\s*(?P<count>\d+)\s*(?:种|个)\s*[）)]"),
    re.compile(r"(?P<count>\d+)\s+`?(?P<name>Op|EventMsg)`?(?![A-Za-z])"),
    re.compile(r"`(?P<name>Op|EventMsg)`\s*\(\s*(?P<count>\d+)\s*(?:variants)?\s*\)"),
]

# 自检底线：提取到的变体数低于它说明解析口径漂移，直接失败而不是静默放行。
MIN_EXPECTED = {"Op": 30, "EventMsg": 66}


def extract_enum_variants(src: str, enum_name: str) -> list[str]:
    """与 `release_sdk.sh check_docs` 同口径：列 0 的 `}` 收尾、四空格缩进的变体。"""
    marker = f"pub enum {enum_name}"
    if marker not in src:
        sys.exit(f"FAIL: 未能找到 `{marker}`")
    lines, closed = [], False
    for ln in src.split(marker, 1)[1].splitlines():
        if ln == "}":
            closed = True
            break
        lines.append(ln)
    if not closed:
        sys.exit(f"FAIL: 未能解析 `{marker}` 的列 0 收尾边界")
    return re.findall(r"^    ([A-Z][A-Za-z0-9]+)\s*(?:\{|,|\(|$)", "\n".join(lines), re.M)


def main() -> int:
    actual = {
        "Op": len(set(extract_enum_variants(OP_RS.read_text(encoding="utf-8"), "Op"))),
        "EventMsg": len(
            set(extract_enum_variants(EVENT_RS.read_text(encoding="utf-8"), "EventMsg"))
        ),
    }
    for name, floor in MIN_EXPECTED.items():
        if actual[name] < floor:
            sys.exit(f"FAIL: `{name}` 提取到 {actual[name]} 种，低于自检底线 {floor}")
    print(f"check_protocol_counts: Op 全集 {actual['Op']} 种 / EventMsg 全集 {actual['EventMsg']} 种")

    mismatches, checked = [], 0
    for rel in DOCS:
        path = ROOT / rel
        if not path.exists():
            continue
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for pattern in COUNT_PATTERNS:
                for match in pattern.finditer(line):
                    name, num = match.group("name"), int(match.group("count"))
                    if num != actual[name]:
                        mismatches.append(
                            f"  {rel}:{lineno}: 写作 {num} 种 `{name}`，源码实际 {actual[name]} 种"
                        )
                    checked += 1
    if mismatches:
        print("FAIL: 协议变体计数的散文表述与源码不一致：", file=sys.stderr)
        for item in mismatches:
            print(item, file=sys.stderr)
        return 1
    print(f"check_protocol_counts: 核对 {checked} 处散文计数，全部一致")
    return 0


if __name__ == "__main__":
    sys.exit(main())
