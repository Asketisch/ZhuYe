#!/usr/bin/env python3
"""校验主仓文档已将独立插件分发统一指向 Asketisch/ZhuYe-Plugins 且无旧插件 Release 死链。"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
PLUGINS_REPO = "Asketisch/ZhuYe-Plugins"
STALE_LINK_RE = re.compile(r"github\.com/Asketisch/ZhuYe/releases/[^\s)]*zhuye-plugin-")

REQUIRED_PLUGIN_POINTER_DOCS = (
    "README.md",
    "README.en.md",
    "docs/plugins/overview.md",
    "docs/plugins/overview.en.md",
)


def check_repo_plugin_migration(root_dir: Path) -> list[str]:
    """核对独立插件目录已迁出主仓且文档均指向 Asketisch/ZhuYe-Plugins。"""
    errors: list[str] = []
    if (root_dir / "plugins").exists():
        errors.append("根目录 `plugins/` 已迁移至 ZhuYe-Plugins，不应继续保留在主仓")
    if (root_dir / "scripts" / "plugins").exists():
        errors.append("`scripts/plugins/` 已迁移至 ZhuYe-Plugins，不应继续保留在主仓")

    for rel in REQUIRED_PLUGIN_POINTER_DOCS:
        p = root_dir / rel
        if not p.is_file():
            errors.append(f"缺少文档: {rel}")
            continue
        text = p.read_text(encoding="utf-8")
        if PLUGINS_REPO not in text:
            errors.append(f"{rel} 必须引用统一插件仓库 {PLUGINS_REPO}")
        if STALE_LINK_RE.search(text):
            errors.append(f"{rel} 仍包含已迁移的 Asketisch/ZhuYe 插件直链")

    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="只校验，不修改文件（CI 门禁）")
    parser.add_argument(
        "--require-latest",
        action="store_true",
        help="保留兼容参数（独立插件现由 ZhuYe-Plugins 按各自独立 tag 发布）",
    )
    args = parser.parse_args()

    errors = check_repo_plugin_migration(ROOT)
    if errors:
        sys.stderr.write("✗ 插件文档迁移守卫失败:\n  - " + "\n  - ".join(errors) + "\n")
        return 1
    mode = "--check" if args.check else "verify"
    print(f"OK: 主仓插件文档迁移守卫通过（{mode} → {PLUGINS_REPO}）。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
