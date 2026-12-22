#!/usr/bin/env python3
"""仓库内自托管的 AGENTS.md 与治理文档门禁（不依赖本地未入库的 .agents/）。

校验内容：
1. 全部 AGENTS.md 的本地相对链接无死链，且均从根 AGENTS.md 可达；
2. 根篇 <= root_max_lines（默认 200）、其余 AGENTS.md <= doc_max_lines（默认 130）；
3. 治理文档（docs/LESSONS.md / docs/code-standards.md / docs/subsystems/）互相索引且链接有效；
4. 反引号路径断言可解析（忽略 .agents-map.json 中的 exclude_dirs 与 ignore_stale_paths）；
5. 根篇「代码改动 → 同步更新」映射表中的路径/glob 至少匹配 1 个已跟踪文件（防映射腐烂）。
"""

from __future__ import annotations

import fnmatch
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[2]

DEFAULT_EXCLUDED = {
    ".git", ".agents", "target", "node_modules", "dist", "build",
    "__pycache__", "venv", ".venv", ".worktrees", ".cache", ".pytest_cache",
}
FENCE_RE = re.compile(r"(?ms)^[ \t]*(`{3,}|~{3,})[^\n]*\n.*?^[ \t]*\1[ \t]*$")
INLINE_CODE_RE = re.compile(r"`[^`\n]*`")
BACKTICK_RE = re.compile(r"`([^`\n]+)`")
LINK_RE = re.compile(r"(!)?\[[^\]\n]*\]\((<[^>\n]*>|[^)\s]+)")
LINE_REF_RE = re.compile(r"(?:#L\d+(?:-L?\d+)?|:\d+(?:-\d+|:\d+)?)$")
PATHISH_RE = re.compile(r"\.[A-Za-z0-9]{1,8}$")
DIR_ASCII_RE = re.compile(r"^[A-Za-z0-9_.\-/]+$")
PATH_TOKEN_SKIP = set(' <>{*|$~"\'?=()[]&;')
OS_ABS_PREFIXES = (
    "/usr/", "/etc/", "/var/", "/tmp/", "/opt/", "/bin/", "/sbin/",
    "/dev/", "/proc/", "/sys/", "/home/", "/root/",
)


def load_cfg() -> dict:
    cfg = {
        "exclude_dirs": set(DEFAULT_EXCLUDED),
        "ignore_stale_paths": [],
        "thresholds": {"root_max_lines": 200, "doc_max_lines": 130},
        "governance": {
            "lessons_file": "docs/LESSONS.md",
            "standards_file": "docs/code-standards.md",
            "subsystems_dir": "docs/subsystems",
            "lessons_max_lines": 400,
        },
    }
    cfg_path = ROOT / ".agents-map.json"
    if not cfg_path.is_file():
        return cfg
    raw = json.loads(cfg_path.read_text(encoding="utf-8"))
    for d in raw.get("exclude_dirs", []):
        cfg["exclude_dirs"].add(str(d).strip().strip("/"))
    cfg["ignore_stale_paths"].extend(
        str(p).strip().strip("/") for p in raw.get("ignore_stale_paths", []) if str(p).strip()
    )
    for k in ("root_max_lines", "doc_max_lines"):
        v = raw.get("thresholds", {}).get(k)
        if isinstance(v, int) and v > 0:
            cfg["thresholds"][k] = v
    gov = raw.get("governance", {})
    for k in ("lessons_file", "standards_file", "subsystems_dir"):
        if isinstance(gov.get(k), str) and gov[k].strip():
            cfg["governance"][k] = gov[k].strip().strip("/")
    if isinstance(gov.get("lessons_max_lines"), int):
        cfg["governance"]["lessons_max_lines"] = gov["lessons_max_lines"]
    return cfg


def strip_fences(content: str) -> str:
    return FENCE_RE.sub("", content)


def extract_links(content: str) -> list[str]:
    text = INLINE_CODE_RE.sub("", strip_fences(content))
    out: list[str] = []
    for m in LINK_RE.finditer(text):
        if m.group(1):
            continue
        out.append(m.group(2).strip("<>"))
    return out


def discover_agents_docs(exclude_dirs: set[str]) -> list[Path]:
    docs: list[Path] = []
    for cur, dirs, files in os.walk(ROOT, followlinks=False):
        base = Path(cur)
        dirs[:] = sorted(d for d in dirs if d not in exclude_dirs)
        if "AGENTS.md" in files:
            docs.append(base / "AGENTS.md")
    return sorted(docs)


def check_links(doc: Path, errors: list[str]) -> set[Path]:
    targets: set[Path] = set()
    rel = doc.relative_to(ROOT).as_posix()
    for target in extract_links(doc.read_text(encoding="utf-8")):
        url = urlsplit(target)
        if url.scheme or url.netloc or target.startswith("#"):
            continue
        path = unquote(url.path)
        if not path:
            continue
        dest = (ROOT / path.lstrip("/") if path.startswith("/") else doc.parent / path).resolve()
        if not dest.exists():
            errors.append(f"{rel}: 死链 -> {target}")
        elif dest == ROOT or dest.is_relative_to(ROOT):
            targets.add(dest)
    return targets


def check_backtick_paths(doc: Path, cfg: dict, errors: list[str]) -> None:
    rel = doc.relative_to(ROOT).as_posix()
    bases = [doc.parent]
    for anc in doc.parent.parents:
        if anc == ROOT or anc.is_relative_to(ROOT):
            bases.append(anc)
        else:
            break
    content = strip_fences(doc.read_text(encoding="utf-8"))
    for token in BACKTICK_RE.findall(content):
        cleaned = LINE_REF_RE.sub("", token.strip())
        if not cleaned or "/" not in cleaned:
            continue
        is_dir = cleaned.endswith("/")
        t = cleaned.rstrip("/")
        if not t or "/" not in t or any(ch in t for ch in PATH_TOKEN_SKIP):
            continue
        if urlsplit(t).scheme or t.startswith(OS_ABS_PREFIXES) or (t.startswith("@") and t.count("/") == 1):
            continue
        if t.startswith(".."):
            dest = (doc.parent / t).resolve()
            if dest.is_relative_to(ROOT) and dest.exists():
                continue
            child_ok = any(
                (ch / t).resolve().is_relative_to(ROOT) and (ch / t).resolve().exists()
                for ch in doc.parent.iterdir()
                if ch.is_dir() and not ch.name.startswith(".")
            )
            if child_ok:
                continue
        else:
            repo_rel = t.removeprefix("/")
            if any((b / repo_rel).exists() or (b / "src" / repo_rel).exists() for b in bases):
                continue
        first_seg = t.removeprefix("./").removeprefix("/").split("/")[0]
        if first_seg in cfg["exclude_dirs"] or (first_seg.startswith(".") and not (ROOT / first_seg).exists()):
            continue
        if any(t == pat or t.startswith(pat + "/") or fnmatch.fnmatch(t, pat) for pat in cfg["ignore_stale_paths"]):
            continue
        if is_dir and (not DIR_ASCII_RE.match(t) or t.startswith("-")):
            continue
        if not is_dir and not PATHISH_RE.search(t):
            continue
        errors.append(f"{rel}: 位置断言失效 -> {t}")


def glob_to_regex(pat: str) -> re.Pattern[str]:
    p = pat.strip().removeprefix("./").removeprefix("/")
    if p.endswith("/"):
        p += "**"
    if "*" not in p and "?" not in p:
        return re.compile("^" + re.escape(p) + "(?:/.*)?$")
    i, out = 0, ["^"]
    while i < len(p):
        if p[i : i + 3] == "**/":
            out.append("(?:.*/)?")
            i += 3
        elif p[i : i + 2] == "**":
            out.append(".*")
            i += 2
        elif p[i] == "*":
            out.append("[^/]*")
            i += 1
        elif p[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(p[i]))
            i += 1
    out.append("$")
    return re.compile("".join(out))


def check_root_mapping_rows(root_doc: Path, errors: list[str]) -> None:
    res = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "-z"],
        capture_output=True,
        check=True,
    )
    tracked = [p.decode("utf-8", errors="replace") for p in res.stdout.split(b"\x00") if p]
    lines = root_doc.read_text(encoding="utf-8").splitlines()
    i = 0
    found_rows = 0
    while i < len(lines) - 1:
        line = lines[i].strip()
        sep = lines[i + 1].strip()
        if line.startswith("|") and sep.startswith("|") and "-" in sep and re.match(r"^\|[\s:|\-]+\|$", sep):
            headers = [h.strip().lower() for h in line.strip("|").split("|")]
            if len(headers) >= 2 and "代码改动" in headers[0] and ("同步" in headers[1] or "更新" in headers[1]):
                j = i + 2
                while j < len(lines) and lines[j].strip().startswith("|"):
                    cols = [c.strip() for c in lines[j].strip("|").split("|")]
                    if len(cols) >= 2:
                        for pat in re.findall(r"`([^`\n]+)`", cols[0]):
                            found_rows += 1
                            rx = glob_to_regex(pat)
                            if not any(rx.match(f) for f in tracked):
                                errors.append(f"AGENTS.md#L{j + 1}: 映射行 `{pat}` 匹配 0 个已跟踪文件")
                    j += 1
                break
        i += 1
    if found_rows < 8:
        errors.append(f"AGENTS.md: 映射表有效行过少({found_rows} < 8)")


def main() -> int:
    cfg = load_cfg()
    errors: list[str] = []
    docs = discover_agents_docs(cfg["exclude_dirs"])
    if not docs:
        print("FAIL: 未发现任何 AGENTS.md", file=sys.stderr)
        return 1

    root_doc = ROOT / "AGENTS.md"
    edges: dict[Path, set[Path]] = {d: set() for d in docs}
    for doc in docs:
        rel = doc.relative_to(ROOT).as_posix()
        line_count = len(doc.read_text(encoding="utf-8").splitlines())
        limit = cfg["thresholds"]["root_max_lines"] if doc == root_doc else cfg["thresholds"]["doc_max_lines"]
        if line_count > limit:
            errors.append(f"{rel}: {line_count} 行 > {limit} 行预算上限")
        for target in check_links(doc, errors):
            if target in edges:
                edges[doc].add(target)
            elif (target / "AGENTS.md") in edges:
                edges[doc].add(target / "AGENTS.md")
        check_backtick_paths(doc, cfg, errors)

    seen: set[Path] = set()
    stack = [root_doc] if root_doc in edges else []
    while stack:
        cur = stack.pop()
        if cur not in seen:
            seen.add(cur)
            stack.extend(edges[cur] - seen)
    for doc in docs:
        if doc not in seen:
            errors.append(f"AGENTS.md 不可达: {doc.relative_to(ROOT).as_posix()}")

    gov = cfg["governance"]
    root_targets = check_links(root_doc, [])
    lessons = ROOT / gov["lessons_file"]
    standards = ROOT / gov["standards_file"]
    sub_dir = ROOT / gov["subsystems_dir"]
    sub_readme = sub_dir / "README.md"

    for gdoc in (lessons, standards, sub_readme):
        if not gdoc.is_file():
            errors.append(f"缺少治理文档: {gdoc.relative_to(ROOT).as_posix()}")
            continue
        if gdoc.resolve() not in root_targets:
            errors.append(f"AGENTS.md 未链接治理文档: {gdoc.relative_to(ROOT).as_posix()}")
        targets = check_links(gdoc, errors)
        if gdoc == sub_readme:
            for sub in sorted(p for p in sub_dir.glob("*.md") if p.name != "README.md"):
                if sub.resolve() not in targets:
                    errors.append(f"{sub_readme.relative_to(ROOT).as_posix()}: 未索引 {sub.name}")
                check_links(sub, errors)
                check_backtick_paths(sub, cfg, errors)

    if lessons.is_file():
        max_l = gov["lessons_max_lines"]
        l_lines = len(lessons.read_text(encoding="utf-8").splitlines())
        if max_l > 0 and l_lines > max_l:
            errors.append(f"{gov['lessons_file']}: {l_lines} 行 > {max_l} 膨胀上限")

    check_root_mapping_rows(root_doc, errors)

    if errors:
        print(f"FAIL: AGENTS 地图门禁发现 {len(errors)} 个问题:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    sub_count = len([p for p in sub_dir.glob("*.md") if p.name != "README.md"]) if sub_dir.is_dir() else 0
    print(f"AGENTS 地图门禁通过: {len(docs)} 篇 AGENTS.md + {sub_count} 篇子系统参考（0 死链 / 0 超限 / 0 失效断言）。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
