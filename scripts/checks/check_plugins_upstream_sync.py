#!/usr/bin/env python3
"""本地按需跨仓对齐检查：`ZhuYe` ↔ 兄弟仓 `../ZhuYe-Plugins`（不进无网络 CI）。

检查项：
1. `../ZhuYe-Plugins/Cargo.toml` 中引用 `https://github.com/Asketisch/ZhuYe.git` 的 `rev`
   是否与当前仓库 `HEAD`（或 `origin/main`）一致；
2. 两个根 `Cargo.toml` 的 `[workspace.dependencies]` 同名外部 crates.io 依赖与
   `[workspace.lints.clippy]` 宽松清单是否存在版本 / features / lints 漂移；
3. `crates/resources/wasm/wit/` 与 `../ZhuYe-Plugins/wit/` 的同名 `.wit` 文件是否一致。

用法：
    python3 scripts/checks/check_plugins_upstream_sync.py
    python3 scripts/checks/check_plugins_upstream_sync.py --plugins-repo ../ZhuYe-Plugins --strict
"""

from __future__ import annotations

import argparse
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
ZHUYE_GIT_URL = "https://github.com/Asketisch/ZhuYe.git"


def _normalize_dep(spec: object) -> dict[str, object]:
    if isinstance(spec, str):
        return {"version": spec}
    if isinstance(spec, dict):
        return dict(spec)
    return {}


def _git_head_rev(repo: Path) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout.strip() if proc.returncode == 0 else ""


def check_sync(root_dir: Path, plugins_dir: Path) -> tuple[list[str], list[str]]:
    """返回 `(errors, warnings)`：结构性漂移入 errors，rev 滞后入 warnings（--strict 时升级为 fail）。"""
    errors: list[str] = []
    warnings: list[str] = []

    main_cargo = root_dir / "Cargo.toml"
    plug_cargo = plugins_dir / "Cargo.toml"
    if not plug_cargo.is_file():
        errors.append(f"未找到插件仓 Cargo.toml: {plug_cargo}")
        return errors, warnings

    main_data = tomllib.loads(main_cargo.read_text(encoding="utf-8"))
    plug_data = tomllib.loads(plug_cargo.read_text(encoding="utf-8"))

    # 1) 核对插件仓锁定的 ZhuYe git rev 与本地 HEAD 对齐情况。
    head_rev = _git_head_rev(root_dir)
    plug_deps = plug_data.get("workspace", {}).get("dependencies", {})
    revs: set[str] = set()
    for name, raw in plug_deps.items():
        if isinstance(raw, dict) and raw.get("git") == ZHUYE_GIT_URL:
            rev = str(raw.get("rev", "")).strip()
            if not rev:
                errors.append(f"{plug_cargo}: `{name}` 引用 {ZHUYE_GIT_URL} 但缺少 rev")
            else:
                revs.add(rev)
    if len(revs) > 1:
        errors.append(f"{plug_cargo}: 对 {ZHUYE_GIT_URL} 锁定了多个不一致 rev: {sorted(revs)}")
    elif revs and head_rev:
        pinned = next(iter(revs))
        if pinned != head_rev:
            warnings.append(
                f"ZhuYe-Plugins 锁定 rev={pinned[:12]}，当前 ZhuYe HEAD={head_rev[:12]}"
            )

    # 2) 核对共享外部依赖（不含 path/git 内部指向）与 clippy lints 奇偶性。
    main_deps = main_data.get("workspace", {}).get("dependencies", {})
    for name, raw_plug in sorted(plug_deps.items()):
        if name not in main_deps:
            continue
        p_norm = _normalize_dep(raw_plug)
        m_norm = _normalize_dep(main_deps[name])
        if "path" in p_norm or "git" in p_norm or "path" in m_norm or "git" in m_norm:
            continue
        if p_norm.get("version") != m_norm.get("version"):
            errors.append(
                f"共享依赖 `{name}` 版本漂移: ZhuYe={m_norm.get('version')} vs ZhuYe-Plugins={p_norm.get('version')}"
            )
        if sorted(p_norm.get("features", [])) != sorted(m_norm.get("features", [])):
            warnings.append(
                f"共享依赖 `{name}` features 差异: ZhuYe={m_norm.get('features')} vs ZhuYe-Plugins={p_norm.get('features')}"
            )

    main_lints = main_data.get("workspace", {}).get("lints", {}).get("clippy", {})
    plug_lints = plug_data.get("workspace", {}).get("lints", {}).get("clippy", {})
    for k, v in sorted(main_lints.items()):
        if plug_lints.get(k) != v:
            warnings.append(
                f"[workspace.lints.clippy].{k} 差异: ZhuYe={v!r} vs ZhuYe-Plugins={plug_lints.get(k)!r}"
            )

    # 3) 核对 WIT 契约文件一致（同文件逐字节比对）。
    main_wit = root_dir / "crates" / "resources" / "wasm" / "wit"
    plug_wit = plugins_dir / "wit"
    if main_wit.is_dir() and plug_wit.is_dir():
        for wf in sorted(main_wit.glob("*.wit")):
            peer = plug_wit / wf.name
            if not peer.is_file():
                warnings.append(f"ZhuYe-Plugins 缺少对应 WIT 文件: wit/{wf.name}")
                continue
            if wf.read_text(encoding="utf-8") != peer.read_text(encoding="utf-8"):
                errors.append(f"WIT 契约漂移: {wf.relative_to(root_dir)} 与 {peer}")
    return errors, warnings


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--plugins-repo",
        default=str(ROOT.parent / "ZhuYe-Plugins"),
        help="ZhuYe-Plugins 仓库根目录（默认 ../ZhuYe-Plugins）",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="将 rev 滞后与 lints/features 告警也视为失败",
    )
    args = parser.parse_args()

    plugins_dir = Path(args.plugins_repo).resolve()
    if not plugins_dir.is_dir():
        print(f"提示: 未发现兄弟仓目录 {plugins_dir}，跳过跨仓对齐检查（请勿放入无网络 CI）。")
        return 1 if args.strict else 0

    errors, warnings = check_sync(ROOT, plugins_dir)
    for w in warnings:
        print(f"WARN: {w}")
    for e in errors:
        print(f"FAIL: {e}", file=sys.stderr)
    if errors or (args.strict and warnings):
        return 1
    print("OK: ZhuYe 与 ZhuYe-Plugins 结构对齐校验通过。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
