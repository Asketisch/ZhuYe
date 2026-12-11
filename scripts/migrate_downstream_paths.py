#!/usr/bin/env python3
"""下游仓库迁移脚本:crate 目录与包名去 `zhuye-` 前缀后的依赖声明 / 路径 / 命令改写。

背景(修复原因/依据):本仓库把 `crates/<层>/zhuye-xxx`(包 `zhuye-xxx`)统一改名为
`crates/<层>/xxx`(包 `xxx`),门面 `crates/runtime/zhuye` 改为 `crates/runtime/facade`;
各 crate 的 `[lib] name` 固定为旧标识符(`zhuye_xxx` / 门面 `zhuye`),所以下游 Rust 源码
的 `use zhuye_xxx::…` 完全不变。下游以 submodule(`zhuye-agent`)依赖本仓库,升级指针时
根 `Cargo.toml` 里写死的 `path = ".../crates/<层>/zhuye-xxx"` 会失效,须改为
`zhuye-xxx = { package = "xxx", path = ".../crates/<层>/xxx" }`(依赖键不变 → extern 名不变),
并额外补一条键为新包名的同路径条目 `xxx = { path = ".../crates/<层>/xxx" }`:本仓库各 crate 用
`xxx = { workspace = true }` 向下游根 `[workspace.dependencies]` 继承依赖(Cargo 不支持嵌套 workspace)。

改写范围:
  1. `Cargo.toml` 内联依赖表 / `[dependencies.<键>]` 表:改 path、补 `package = "<新包名>"`;
  2. 文档 / 脚本 / CI 里的 `crates/<层>/<旧目录>` 路径;
  3. `cargo … -p zhuye-xxx` / `--package zhuye-xxx` 命令参数。
不改 `.rs` 源码、`Cargo.lock`、`target/`、`node_modules/`、`.git/` 与 `zhuye-agent/` 子模块本身。

用法:
    python3 scripts/migrate_downstream_paths.py --check ../ZhuYe-CLI   # 只报告,有待改动时退出码 1
    python3 scripts/migrate_downstream_paths.py ../ZhuYe-CLI           # 实际改写(幂等)
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

# 旧包名(= 旧目录名) -> (层, 新目录名 = 新包名)。门面 `zhuye` -> `facade`。
MAPPING: dict[str, tuple[str, str]] = {
    "zhuye-protocol": ("protocol", "protocol"),
    "zhuye-agent-def": ("abilities", "agent-def"),
    "zhuye-bm25": ("abilities", "bm25"),
    "zhuye-compact": ("abilities", "compact"),
    "zhuye-eval": ("abilities", "eval"),
    "zhuye-hooks": ("abilities", "hooks"),
    "zhuye-llm": ("abilities", "llm"),
    "zhuye-memory": ("abilities", "memory"),
    "zhuye-notes": ("abilities", "notes"),
    "zhuye-prompt": ("abilities", "prompt"),
    "zhuye-recovery": ("abilities", "recovery"),
    "zhuye-sanitize": ("abilities", "sanitize"),
    "zhuye-skills": ("abilities", "skills"),
    "zhuye-tools": ("abilities", "tools"),
    "zhuye-ast": ("resources", "ast"),
    "zhuye-audit": ("resources", "audit"),
    "zhuye-config": ("resources", "config"),
    "zhuye-fs": ("resources", "fs"),
    "zhuye-git": ("resources", "git"),
    "zhuye-permissions": ("resources", "permissions"),
    "zhuye-plugin": ("resources", "plugin"),
    "zhuye-rollout": ("resources", "rollout"),
    "zhuye-sandbox": ("resources", "sandbox"),
    "zhuye-secrets": ("resources", "secrets"),
    "zhuye-telemetry": ("resources", "telemetry"),
    "zhuye-wasm": ("resources", "wasm"),
    "zhuye-discussion": ("orchestration", "discussion"),
    "zhuye-goal": ("orchestration", "goal"),
    "zhuye-pipeline": ("orchestration", "pipeline"),
    "zhuye-subagent": ("orchestration", "subagent"),
    "zhuye-task": ("orchestration", "task"),
    "zhuye-browser": ("integrations", "browser"),
    "zhuye-code-search": ("integrations", "code-search"),
    "zhuye-computer-use": ("integrations", "computer-use"),
    "zhuye-git-tools": ("integrations", "git-tools"),
    "zhuye-integration": ("integrations", "integration"),
    "zhuye-kms": ("integrations", "kms"),
    "zhuye-lsp": ("integrations", "lsp"),
    "zhuye-mcp": ("integrations", "mcp"),
    "zhuye-memory-distill": ("integrations", "memory-distill"),
    "zhuye-model-routing": ("integrations", "model-routing"),
    "zhuye-shell": ("integrations", "shell"),
    "zhuye-stream": ("integrations", "stream"),
    "zhuye-cli": ("runtime", "cli"),
    "zhuye-core": ("runtime", "core"),
    "zhuye-exec": ("runtime", "exec"),
    "zhuye": ("runtime", "facade"),
    "zhuye-py": ("runtime", "py"),
    "zhuye-session": ("runtime", "session"),
}

LAYERS = ("protocol", "abilities", "resources", "orchestration", "integrations", "runtime")
SKIP_DIRS = {".git", "target", "node_modules", "zhuye-agent", "dist", ".venv", "__pycache__"}
TEXT_SUFFIXES = {".md", ".sh", ".yml", ".yaml", ".toml", ".json", ".txt", ".mjs", ".py", ".cfg"}

_OLD_ALT = "|".join(re.escape(n) for n in sorted(MAPPING, key=len, reverse=True))
_LAYER_ALT = "|".join(LAYERS)
# 路径片段:crates/<层>/<旧目录>,后面不得再接标识符字符(避免 zhuye-git 误伤 zhuye-git-tools)。
PATH_RE = re.compile(r"crates/(%s)/(%s)(?![A-Za-z0-9_-])" % (_LAYER_ALT, _OLD_ALT))
# `-p zhuye-xxx` / `--package zhuye-xxx` / `--package=zhuye-xxx`(排除 zhuye 门面:裸 -p zhuye 太易误伤)。
_PKG_ALT = "|".join(re.escape(n) for n in sorted(MAPPING, key=len, reverse=True) if n != "zhuye")
PKG_ARG_RE = re.compile(r"(?<![A-Za-z0-9_-])((?:-p|--package)[ =])(%s)(?![A-Za-z0-9_-])" % _PKG_ALT)
# 内联依赖表:`key = { ... path = "…/crates/<层>/<旧>" ... }`
INLINE_DEP_RE = re.compile(
    r'^(?P<head>\s*[A-Za-z0-9_-]+\s*=\s*\{)(?P<body>[^}\n]*\bpath\s*=\s*"[^"\n]*crates/(?:%s)/(?:%s)")(?P<tail>[^}\n]*\})'
    % (_LAYER_ALT, _OLD_ALT)
)
TABLE_HEAD_RE = re.compile(r"^\[(?:[A-Za-z0-9_.-]*dependencies)\.(?P<key>[A-Za-z0-9_-]+)\]\s*$")
PATH_LINE_RE = re.compile(r'^(\s*path\s*=\s*")([^"\n]*crates/(?:%s)/(?:%s))(")' % (_LAYER_ALT, _OLD_ALT))


def _new_path(text: str) -> str:
    return PATH_RE.sub(lambda m: f"crates/{m.group(1)}/{MAPPING[m.group(2)][1]}", text)


def _old_of(path_text: str) -> str | None:
    m = PATH_RE.search(path_text)
    return m.group(2) if m else None


def rewrite_cargo(text: str) -> str:
    lines = text.split("\n")
    out: list[str] = []
    existing_keys = {m.group(1) for l in lines if (m := re.match(r"\s*([A-Za-z0-9_-]+)\s*=", l))}
    in_dep_table = False
    table_has_package = False
    for idx, line in enumerate(lines):
        m = INLINE_DEP_RE.match(line)
        if m:
            old = _old_of(m.group("body"))
            already = bool(re.search(r"\bpackage\s*=", line))
            body = _new_path(m.group("body"))
            bare_line = ""
            if old and not already:
                new_pkg = MAPPING[old][1]
                # 本仓库各 crate 以裸包名(如 `llm = { workspace = true }`)向下游根清单继承依赖,
                # 所以下游根 [workspace.dependencies] 还必须有一条键为新包名的同路径条目。
                if new_pkg not in existing_keys:
                    bare_line = re.sub(r"^\s*[A-Za-z0-9_-]+(\s*=\s*\{)", lambda mm: new_pkg + " = {", m.group("head") + body + m.group("tail"))
                    existing_keys.add(new_pkg)
                else:
                    print(f"警告: 键 `{new_pkg}` 已存在,未自动补条目,请人工确认其路径与 features", file=sys.stderr)
                body = body.replace("path =", f'package = "{new_pkg}", path =', 1)
            out.append(m.group("head") + body + m.group("tail"))
            if bare_line:
                out.append(bare_line)
            continue
        if line.startswith("["):
            in_dep_table = bool(TABLE_HEAD_RE.match(line))
            if in_dep_table:
                # 向后看到下一个表头为止,判断该依赖表是否已声明 package(幂等)。
                end = next((j for j in range(idx + 1, len(lines)) if lines[j].startswith("[")), len(lines))
                table_has_package = any(re.match(r"\s*package\s*=", l) for l in lines[idx + 1 : end])
            out.append(line)
            continue
        pm = PATH_LINE_RE.match(line) if in_dep_table else None
        if pm and not table_has_package:
            old = _old_of(pm.group(2))
            if old:
                out.append(f'package = "{MAPPING[old][1]}"')
                print("警告: [dependencies.<键>] 表形式依赖需人工补一条裸包名键(见脚本说明)", file=sys.stderr)
        out.append(_new_path(line))
    return "\n".join(out)


def rewrite_text(text: str) -> str:
    text = _new_path(text)
    return PKG_ARG_RE.sub(lambda m: m.group(1) + MAPPING[m.group(2)][1], text)


def iter_files(root: Path):
    for p in root.rglob("*"):
        if any(part in SKIP_DIRS for part in p.relative_to(root).parts):
            continue
        if p.is_file() and (p.name == "Cargo.toml" or p.name == "Makefile" or p.suffix in TEXT_SUFFIXES):
            yield p


def migrate_repo(root: Path, apply: bool) -> list[Path]:
    changed: list[Path] = []
    for p in iter_files(root):
        try:
            text = p.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        new = rewrite_cargo(text) if p.name == "Cargo.toml" else text
        new = rewrite_text(new)
        if new != text:
            changed.append(p)
            if apply:
                p.write_text(new, encoding="utf-8")
    return changed


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("repos", nargs="+", type=Path, help="下游仓库根目录")
    ap.add_argument("--check", action="store_true", help="只报告待改文件,不写盘;有待改动时退出码 1")
    args = ap.parse_args(argv)
    total = 0
    for repo in args.repos:
        changed = migrate_repo(repo, apply=not args.check)
        total += len(changed)
        verb = "待改写" if args.check else "已改写"
        print(f"{repo}: {verb} {len(changed)} 个文件")
        for p in changed:
            print(f"  {p.relative_to(repo)}")
    return 1 if args.check and total else 0


if __name__ == "__main__":
    sys.exit(main())
