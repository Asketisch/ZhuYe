#!/usr/bin/env python3
"""从 plugins/catalog.toml 与各插件 plugin.toml 同步或校验双语插件表格。

设计目的：仓库在 README(.en).md、plugins/README(.en).md 与 docs/plugins/overview(.en).md
中均维护插件目录与下载入口。若纯手工维护，新增插件或插件升级 version 时极易
产生计数漂移与下载链接 404。本脚本以 plugins/catalog.toml + plugins/*/plugin.toml
作为唯一事实源，采用 HTML 注释标记区（<!-- BEGIN:... --> / <!-- END:... -->）
精确替换表格内容并保留周围说明文字，配合 CI `--check` 防止文档失真。

用法：
  python3 scripts/release/sync_plugin_tables.py                       # 校验并写回 6 份双语文档
  python3 scripts/release/sync_plugin_tables.py --check               # 只校验一致性，不修改文件（CI 使用）
  python3 scripts/release/sync_plugin_tables.py --check --require-latest
                                                            # 额外要求所有预编译插件 release_tag == "latest"
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
VALID_KINDS = {"binary-release", "binary-local", "example", "gated", "runtime-plugin"}


def load_validated_catalog(root_dir: Path) -> tuple[dict, list[dict]]:
    """读取并强校验 plugins/catalog.toml 与硬盘上 plugins/*/plugin.toml 的双向完整性。"""
    catalog_path = root_dir / "plugins" / "catalog.toml"
    catalog = tomllib.loads(catalog_path.read_text(encoding="utf-8"))
    repo_cfg = catalog.get("repo", {})
    entries = catalog.get("plugins", [])

    disk_dirs = {
        p.parent.name
        for p in sorted((root_dir / "plugins").glob("*/plugin.toml"))
        if p.is_file()
    }

    seen_dirs: set[str] = set()
    release_yml_path = root_dir / ".github" / "workflows" / "release.yml"
    release_yml_text = (
        release_yml_path.read_text(encoding="utf-8")
        if release_yml_path.is_file()
        else ""
    )

    merged_list: list[dict] = []
    for entry in entries:
        pdir = entry["dir"]
        if pdir in seen_dirs:
            raise RuntimeError(f"catalog.toml 存在重复插件条目: {pdir}")
        seen_dirs.add(pdir)

        kind = entry.get("kind", "")
        if kind not in VALID_KINDS:
            raise RuntimeError(f"插件 {pdir} 的 kind 非法: {kind!r}")

        manifest_path = root_dir / "plugins" / pdir / "plugin.toml"
        if not manifest_path.is_file():
            raise RuntimeError(f"catalog.toml 登记了不存在的插件清单: {manifest_path}")
        manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))

        source_crate = entry.get("source_crate", "")
        if not source_crate or not (root_dir / source_crate).exists():
            raise RuntimeError(
                f"插件 {pdir} 的 source_crate 路径不存在: {source_crate!r}"
            )

        build_script = entry.get("build_script", "")
        if build_script and not (root_dir / build_script).is_file():
            raise RuntimeError(
                f"插件 {pdir} 的 build_script 不存在: {build_script!r}"
            )

        if kind == "binary-release":
            if not entry.get("targets"):
                raise RuntimeError(f"binary-release 插件 {pdir} 必须声明 targets")
            if release_yml_text and f"zhuye-plugin-{pdir}-" not in release_yml_text:
                raise RuntimeError(
                    f"binary-release 插件 {pdir} 未接入 .github/workflows/release.yml"
                )

        merged = dict(entry)
        merged["manifest_name"] = manifest["name"]
        merged["version"] = manifest["version"]
        merged_list.append(merged)

    missing_on_catalog = sorted(disk_dirs - seen_dirs)
    if missing_on_catalog:
        raise RuntimeError(
            "以下 plugins/* 目录尚未登记到 plugins/catalog.toml: "
            + ", ".join(missing_on_catalog)
        )

    return repo_cfg, merged_list


def plugin_doc_rel(root_dir: Path, pdir: str, lang: str, base: str) -> str:
    """解析插件文档相对链接（英版缺失 README.en.md 时自动回退到目录或中文 README）。"""
    p_path = root_dir / "plugins" / pdir
    if lang == "en":
        if (p_path / "README.en.md").is_file():
            target = f"{pdir}/README.en.md"
        elif (p_path / "README.md").is_file():
            target = f"{pdir}/README.md"
        else:
            target = f"{pdir}/"
    else:
        if (p_path / "README.md").is_file():
            target = f"{pdir}/README.md"
        else:
            target = f"{pdir}/"
    return target if not base else f"{base}/{target}"


def asset_download_url(repo_cfg: dict, entry: dict, filename: str) -> str:
    """根据 release_tag 构造单文件 GitHub Release 下载直链。"""
    release_base = repo_cfg["release_url"].rstrip("/")
    tag = entry.get("release_tag", "latest")
    if tag == "latest":
        return f"{release_base}/latest/download/{filename}"
    return f"{release_base}/download/{tag}/{filename}"


def build_platform_links(repo_cfg: dict, entry: dict) -> dict:
    """为单个预编译插件统一构建 macOS / Linux / Windows 直链与单插件行明细。"""
    pdir = entry["dir"]
    ver = entry["version"]
    prefix = f"zhuye-plugin-{pdir}-{ver}-"
    targets = set(entry.get("targets", []))

    mac_links: list[str] = []
    linux_links: list[str] = []
    win_links: list[str] = []
    single_rows_zh: list[tuple[str, str, str, str]] = []
    single_rows_en: list[tuple[str, str, str, str]] = []

    for tgt, arch_short, arch_full in (
        ("aarch64-apple-darwin", "arm64", "Apple Silicon (`arm64`)"),
        ("x86_64-apple-darwin", "x64", "Intel (`x86_64`)"),
    ):
        if tgt in targets:
            url = asset_download_url(repo_cfg, entry, f"{prefix}{tgt}.tar.gz")
            mac_links.append(f"[{arch_short}]({url})")
            single_rows_zh.append(("macOS", arch_full, "`.tar.gz`", f"[📦 下载]({url})"))
            single_rows_en.append(("macOS", arch_full, "`.tar.gz`", f"[📦 Download]({url})"))

    for tgt, arch_short, arch_full in (
        ("x86_64-unknown-linux-gnu", "x64", "`x86_64`"),
        ("aarch64-unknown-linux-gnu", "arm64", "`arm64` (`aarch64`)"),
    ):
        if tgt in targets:
            url = asset_download_url(repo_cfg, entry, f"{prefix}{tgt}.tar.gz")
            linux_links.append(f"[{arch_short}]({url})")
            single_rows_zh.append(("Linux", arch_full, "`.tar.gz`", f"[📦 下载]({url})"))
            single_rows_en.append(("Linux", arch_full, "`.tar.gz`", f"[📦 Download]({url})"))

    has_zip = entry.get("has_zip", True)
    for win_tgt, arch_label, arch_full in (
        ("x86_64-pc-windows-msvc", "x64", "`x86_64`"),
        ("aarch64-pc-windows-msvc", "arm64", "`arm64`"),
    ):
        if win_tgt not in targets:
            continue
        tar_url = asset_download_url(repo_cfg, entry, f"{prefix}{win_tgt}.tar.gz")
        if has_zip:
            zip_url = asset_download_url(repo_cfg, entry, f"{prefix}{win_tgt}.zip")
            win_links.append(f"{arch_label}: [tar.gz]({tar_url}) / [zip]({zip_url})")
            single_rows_zh.append(
                ("Windows", arch_full, "`.tar.gz` / `.zip`", f"[📦 .tar.gz]({tar_url}) · [.zip]({zip_url})")
            )
            single_rows_en.append(
                ("Windows", arch_full, "`.tar.gz` / `.zip`", f"[📦 .tar.gz]({tar_url}) · [.zip]({zip_url})")
            )
        else:
            win_links.append(f"{arch_label}: [tar.gz]({tar_url})")
            single_rows_zh.append(("Windows", arch_full, "`.tar.gz`", f"[📦 下载]({tar_url})"))
            single_rows_en.append(("Windows", arch_full, "`.tar.gz`", f"[📦 Download]({tar_url})"))

    release_base = repo_cfg["release_url"].rstrip("/")
    standalone_prefix = entry.get("standalone_tag_prefix", f"plugin-{pdir}-v")
    return {
        "mac": " · ".join(mac_links) or "—",
        "linux": " · ".join(linux_links) or "—",
        "windows": " · ".join(win_links) or "—",
        "standalone_url": f"{release_base}?q={standalone_prefix}",
        "rows_zh": single_rows_zh,
        "rows_en": single_rows_en,
    }


def format_kind_badge(entry: dict, lang: str) -> str:
    """生成门控型与运行时插件的形态/默认状态标注。"""
    kind = entry["kind"]
    default_on = entry.get("default_enabled")
    if lang == "zh":
        if kind == "runtime-plugin":
            return "进程内 `RuntimePlugin`（**默认开**）" if default_on else "进程内 `RuntimePlugin`（默认关）"
        return "门控型（**默认开**）" if default_on else "门控型（默认关）"
    if kind == "runtime-plugin":
        return "In-process `RuntimePlugin` (**on by default**)" if default_on else "In-process `RuntimePlugin` (off by default)"
    return "Gated (**on by default**)" if default_on else "Gated (off by default)"


def render_root_prebuilt(root_dir: Path, repo_cfg: dict, plugins: list[dict], lang: str) -> str:
    """渲染根 README(.en).md 的预编译插件索引:速查表 + <details> 折叠的全平台直链完整矩阵。"""
    prebuilt = [p for p in plugins if p["kind"] == "binary-release"]
    total_count = len(plugins)
    builtin_count = sum(1 for p in plugins if p["kind"] in ("gated", "runtime-plugin"))

    # 速查表快捷下载候选:优先 macOS arm64 tar.gz,目标缺失时按常见桌面平台回退。
    # 仅作首屏单一直链入口,全平台直链仍由下方折叠完整矩阵提供;两处共用
    # asset_download_url,release_tag 热修覆写时链接同步指向 tag,不会出现口径漂移。
    quick_candidates = (
        ("aarch64-apple-darwin", "tar.gz", "tar.gz（macOS arm64）", "tar.gz (macOS arm64)"),
        ("x86_64-apple-darwin", "tar.gz", "tar.gz（macOS x64）", "tar.gz (macOS x64)"),
        ("x86_64-unknown-linux-gnu", "tar.gz", "tar.gz（Linux x64）", "tar.gz (Linux x64)"),
        ("x86_64-pc-windows-msvc", "zip", "zip（Windows x64）", "zip (Windows x64)"),
    )

    def quick_link(entry: dict) -> str:
        prefix = f"zhuye-plugin-{entry['dir']}-{entry['version']}-"
        targets = set(entry.get("targets", []))
        for tgt, ext, label_zh, label_en in quick_candidates:
            if tgt in targets:
                url = asset_download_url(repo_cfg, entry, f"{prefix}{tgt}.{ext}")
                return f"[{label_zh if lang == 'zh' else label_en}]({url})"
        # 防御:binary-release 条目强制声明 targets,正常不会走到;极端配置下宁可退化为
        # 占位符也不生成指向不存在资产的直链(与发布链 fail-closed 口径一致)
        return "—"

    if lang == "zh":
        lines = [
            "| 插件 | 版本 | 说明 | 快捷下载 |",
            "|---|---|---|---|",
        ]
        for p in prebuilt:
            doc_href = plugin_doc_rel(root_dir, p["dir"], "zh", "plugins")
            lines.append(
                f"| [**{p['manifest_name']}**]({doc_href}) | `{p['version']}` | "
                f"{p['short_zh']} | {quick_link(p)} |"
            )
        # 折叠完整矩阵:沿用旧版 7 列结构(源码路径 + 全平台直链),信息零丢失;
        # details/summary 前后必须留空行,GitHub 才会在折叠块内渲染 markdown 表格。
        lines.extend(
            [
                "",
                "<details>",
                "<summary>全部平台下载直链矩阵（源码路径 · macOS / Linux / Windows）</summary>",
                "",
                "| 插件 | 版本 | 源码路径 | macOS | Linux | Windows | 说明 |",
                "|---|---|---|---|---|---|---|",
            ]
        )
        for p in prebuilt:
            doc_href = plugin_doc_rel(root_dir, p["dir"], "zh", "plugins")
            crate = p["source_crate"]
            crate_name = Path(crate).name
            links = build_platform_links(repo_cfg, p)
            lines.append(
                f"| [**{p['manifest_name']}**]({doc_href}) | `{p['version']}` | "
                f"[`plugins/{p['dir']}/`](plugins/{p['dir']}/) · [`{crate_name}`]({crate}) | "
                f"{links['mac']} | {links['linux']} | {links['windows']} | {p['short_zh']} |"
            )
        lines.extend(
            [
                "",
                "</details>",
                "",
                f"> 仓库共含 **{total_count}** 个插件目录（除上述 {len(prebuilt)} 个预编译独立插件外，另含本地构建的 `browser`、`code-search`、示例 `plugin-demo` 与 {builtin_count} 个门控/进程内插件），完整索引与源码/安装方式见 [plugins/README.md](plugins/README.md) 与 [docs/plugins/overview.md](docs/plugins/overview.md)。",
            ]
        )
        return "\n".join(lines)

    # 英文分支,与中文分支同构。
    lines = [
        "| Plugin | Version | Description | Quick Download |",
        "|---|---|---|---|",
    ]
    for p in prebuilt:
        doc_href = plugin_doc_rel(root_dir, p["dir"], "en", "plugins")
        lines.append(
            f"| [**{p['manifest_name']}**]({doc_href}) | `{p['version']}` | "
            f"{p['short_en']} | {quick_link(p)} |"
        )
    lines.extend(
        [
            "",
            "<details>",
            "<summary>Full download matrix (source paths · macOS / Linux / Windows)</summary>",
            "",
            "| Plugin | Version | Source | macOS | Linux | Windows | Description |",
            "|---|---|---|---|---|---|---|",
        ]
    )
    for p in prebuilt:
        doc_href = plugin_doc_rel(root_dir, p["dir"], "en", "plugins")
        crate = p["source_crate"]
        crate_name = Path(crate).name
        links = build_platform_links(repo_cfg, p)
        lines.append(
            f"| [**{p['manifest_name']}**]({doc_href}) | `{p['version']}` | "
            f"[`plugins/{p['dir']}/`](plugins/{p['dir']}/) · [`{crate_name}`]({crate}) | "
            f"{links['mac']} | {links['linux']} | {links['windows']} | {p['short_en']} |"
        )
    lines.extend(
        [
            "",
            "</details>",
            "",
            f"> The repository includes **{total_count}** plugin directories in total (the {len(prebuilt)} prebuilt standalone plugins above plus local-build `browser`, `code-search`, `plugin-demo`, and {builtin_count} gated/in-process plugins). See [plugins/README.en.md](plugins/README.en.md) and [docs/plugins/overview.en.md](docs/plugins/overview.en.md) for the complete catalog.",
        ]
    )
    return "\n".join(lines)


def render_plugins_readme(root_dir: Path, repo_cfg: dict, plugins: list[dict], lang: str) -> str:
    """渲染 plugins/README(.en).md 的全量三分类插件表格。"""
    prebuilt = [p for p in plugins if p["kind"] == "binary-release"]
    local_or_ex = [p for p in plugins if p["kind"] in ("binary-local", "example")]
    builtin = [p for p in plugins if p["kind"] in ("gated", "runtime-plugin")]

    if lang == "zh":
        lines = [
            f"仓库共含 **{len(plugins)}** 个插件目录，按分发与运行形态分为三类：",
            "",
            "### 1. 预编译独立分发插件（GitHub Release 直装）",
            "",
            "| 插件目录 (id) | 源码实现 | 版本 | macOS | Linux | Windows | 独立发布 | 定位 |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for p in prebuilt:
            pdir = p["dir"]
            crate = p["source_crate"]
            links = build_platform_links(repo_cfg, p)
            lines.append(
                f"| [`{pdir}/`]({pdir}/) (`{p['manifest_name']}@inline`) | "
                f"[`{crate}`](../{crate}) | `{p['version']}` | "
                f"{links['mac']} | {links['linux']} | {links['windows']} | "
                f"[独立版]({links['standalone_url']}) | {p['summary_zh']} |"
            )

        lines.extend(
            [
                "",
                "### 2. 本地构建与示例插件",
                "",
                "| 目录 | 清单名 (id) | 源码实现 | 构建脚本 | 定位 |",
                "|---|---|---|---|---|",
            ]
        )
        for p in local_or_ex:
            pdir = p["dir"]
            crate = p["source_crate"]
            script = p.get("build_script", "")
            script_cell = f"[`{Path(script).name}`](../{script})" if script else "—"
            lines.append(
                f"| [`{pdir}/`]({pdir}/) | `{p['manifest_name']}` | "
                f"[`{crate}`](../{crate}) | {script_cell} | {p['summary_zh']} |"
            )

        lines.extend(
            [
                "",
                "### 3. 门控型与进程内运行时插件",
                "",
                "| 目录 | 清单名 (id) | 源码实现 | 形态 / 默认 | 定位 |",
                "|---|---|---|---|---|",
            ]
        )
        for p in builtin:
            pdir = p["dir"]
            crate = p["source_crate"]
            lines.append(
                f"| [`{pdir}/`]({pdir}/) | `{p['manifest_name']}` | "
                f"[`{crate}`](../{crate}) | {format_kind_badge(p, 'zh')} | {p['summary_zh']} |"
            )
        lines.extend(
            [
                "",
                "> 其余仅随引擎内置、无独立 `plugins/` 子目录的 `RuntimePlugin` 套件（如 `privacy-masking` / `deliverables` / `btw` / `arena` / `code-mode` 等）与完整开关列表见 [`docs/plugins/overview.md`](../docs/plugins/overview.md)。",
            ]
        )
        return "\n".join(lines)

    lines = [
        f"The repository contains **{len(plugins)}** plugin directories, grouped by distribution and runtime model:",
        "",
        "### 1. Prebuilt Standalone Plugins (GitHub Release)",
        "",
        "| Plugin Dir (id) | Source Crate | Version | macOS | Linux | Windows | Standalone | Purpose |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for p in prebuilt:
        pdir = p["dir"]
        crate = p["source_crate"]
        links = build_platform_links(repo_cfg, p)
        lines.append(
            f"| [`{pdir}/`]({pdir}/) (`{p['manifest_name']}@inline`) | "
            f"[`{crate}`](../{crate}) | `{p['version']}` | "
            f"{links['mac']} | {links['linux']} | {links['windows']} | "
            f"[Standalone]({links['standalone_url']}) | {p['summary_en']} |"
        )

    lines.extend(
        [
            "",
            "### 2. Local-Build & Example Plugins",
            "",
            "| Directory | Manifest (id) | Source Crate | Build Script | Purpose |",
            "|---|---|---|---|---|",
        ]
    )
    for p in local_or_ex:
        pdir = p["dir"]
        crate = p["source_crate"]
        script = p.get("build_script", "")
        script_cell = f"[`{Path(script).name}`](../{script})" if script else "—"
        lines.append(
            f"| [`{pdir}/`]({pdir}/) | `{p['manifest_name']}` | "
            f"[`{crate}`](../{crate}) | {script_cell} | {p['summary_en']} |"
        )

    lines.extend(
        [
            "",
            "### 3. Gated & In-Process Runtime Plugins",
            "",
            "| Directory | Manifest (id) | Source Crate | Kind / Default | Purpose |",
            "|---|---|---|---|---|",
        ]
    )
    for p in builtin:
        pdir = p["dir"]
        crate = p["source_crate"]
        lines.append(
            f"| [`{pdir}/`]({pdir}/) | `{p['manifest_name']}` | "
            f"[`{crate}`](../{crate}) | {format_kind_badge(p, 'en')} | {p['summary_en']} |"
        )
    lines.extend(
        [
            "",
            "> Additional built-in `RuntimePlugin`s compiled directly into the engine without `plugins/` subdirectories (`privacy-masking`, `deliverables`, `btw`, `arena`, `code-mode`, etc.) are documented in [`docs/plugins/overview.en.md`](../docs/plugins/overview.en.md).",
        ]
    )
    return "\n".join(lines)


def render_docs_plugins(repo_cfg: dict, plugins: list[dict], lang: str) -> str:
    """渲染 docs/plugins/overview(.en).md 的「仓库内置插件」全量目录表。"""
    if lang == "zh":
        lines = [
            f"仓库自带 **{len(plugins)}** 个插件目录,集中在 [`plugins/`](../../plugins/) 目录(约定见其 "
            "README)。下表中的「id」是启用 / 卸载时用的 `name@marketplace` 全名;"
            "本地安装时 marketplace 固定为 `inline`:",
            "",
            "| 目录 | 清单名 | id | 源码实现 | 分发 / 获取 | 定位 |",
            "|---|---|---|---|---|---|",
        ]
        for p in plugins:
            pdir = p["dir"]
            mname = p["manifest_name"]
            crate = p["source_crate"]
            kind = p["kind"]
            if kind == "binary-release":
                links = build_platform_links(repo_cfg, p)
                dist_cell = (
                    f"macOS: {links['mac']} / Linux: {links['linux']} / Win: {links['windows']}"
                )
            elif kind == "binary-local":
                script = p.get("build_script", "")
                dist_cell = f"本地构建 ([`{Path(script).name}`](../../{script}))" if script else "本地构建"
            elif kind == "example":
                dist_cell = "仓库内置示例"
            else:
                dist_cell = format_kind_badge(p, "zh")
            lines.append(
                f"| [`{pdir}/`](../../plugins/{pdir}/) | `{mname}` | `{mname}@inline` | "
                f"[`{Path(crate).name}`](../../{crate}) | {dist_cell} | {p['summary_zh']} |"
            )
        return "\n".join(lines)

    lines = [
        f"The repo ships **{len(plugins)}** plugin directories under [`plugins/`](../../plugins/) "
        "(conventions in its README). The \"id\" column below is the full "
        "`name@marketplace` name used for enabling / uninstalling; for local "
        "installs the marketplace is always `inline`:",
        "",
        "| Directory | Manifest name | id | Source | Distribution | Purpose |",
        "|---|---|---|---|---|---|",
    ]
    for p in plugins:
        pdir = p["dir"]
        mname = p["manifest_name"]
        crate = p["source_crate"]
        kind = p["kind"]
        if kind == "binary-release":
            links = build_platform_links(repo_cfg, p)
            dist_cell = (
                f"macOS: {links['mac']} / Linux: {links['linux']} / Win: {links['windows']}"
            )
        elif kind == "binary-local":
            script = p.get("build_script", "")
            dist_cell = f"Local build ([`{Path(script).name}`](../../{script}))" if script else "Local build"
        elif kind == "example":
            dist_cell = "Bundled example"
        else:
            dist_cell = format_kind_badge(p, "en")
        lines.append(
            f"| [`{pdir}/`](../../plugins/{pdir}/) | `{mname}` | `{mname}@inline` | "
            f"[`{Path(crate).name}`](../../{crate}) | {dist_cell} | {p['summary_en']} |"
        )
    return "\n".join(lines)


def render_single_plugin_downloads(repo_cfg: dict, entry: dict, lang: str) -> str:
    """渲染单个预编译插件 README(.en).md 的各平台直链下载表。"""
    links = build_platform_links(repo_cfg, entry)
    ver = entry["version"]
    if lang == "zh":
        lines = [
            f"| 平台 | 架构 | 格式 | 下载链接（当前版本 `v{ver}`） |",
            "|---|---|---|---|",
        ]
        for os_label, arch_label, fmt_label, dl_cell in links["rows_zh"]:
            lines.append(f"| {os_label} | {arch_label} | {fmt_label} | {dl_cell} |")
        return "\n".join(lines)

    lines = [
        f"| OS | Architecture | Format | Download (`v{ver}`) |",
        "|---|---|---|---|",
    ]
    for os_label, arch_label, fmt_label, dl_cell in links["rows_en"]:
        lines.append(f"| {os_label} | {arch_label} | {fmt_label} | {dl_cell} |")
    return "\n".join(lines)


def replace_marker_block(text: str, marker: str, body: str, file_label: str) -> str:
    """精确替换 <!-- BEGIN:<marker> --> ... <!-- END:<marker> --> 之间内容。"""
    begin = f"<!-- BEGIN:{marker} -->"
    end = f"<!-- END:{marker} -->"
    pattern = re.compile(
        rf"({re.escape(begin)})\n.*?\n({re.escape(end)})",
        re.DOTALL,
    )
    matches = list(pattern.finditer(text))
    if len(matches) != 1:
        raise RuntimeError(
            f"{file_label} 中标记块 {begin} .. {end} 必须恰出现一次（实际 {len(matches)} 次）"
        )
    return pattern.sub(rf"\1\n{body}\n\2", text, count=1)


def sync_all(root_dir: Path, *, check_only: bool, require_latest: bool) -> list[Path]:
    """同步或校验所有受管双语文档中的插件表格，返回发生变更（或不一致）的文件列表。"""
    repo_cfg, plugins = load_validated_catalog(root_dir)

    if require_latest:
        non_latest = [
            f"{p['dir']} (release_tag={p.get('release_tag')})"
            for p in plugins
            if p["kind"] == "binary-release" and p.get("release_tag", "latest") != "latest"
        ]
        if non_latest:
            raise RuntimeError(
                "主版本发布前所有 binary-release 插件的 release_tag 必须归位为 \"latest\"，"
                "当前存在覆写: " + ", ".join(non_latest)
            )

    targets: list[tuple[Path, str, str]] = [
        (
            root_dir / "README.md",
            "PLUGIN_PREBUILT_ZH",
            render_root_prebuilt(root_dir, repo_cfg, plugins, "zh"),
        ),
        (
            root_dir / "README.en.md",
            "PLUGIN_PREBUILT_EN",
            render_root_prebuilt(root_dir, repo_cfg, plugins, "en"),
        ),
        (
            root_dir / "plugins" / "README.md",
            "PLUGIN_CATALOG_ZH",
            render_plugins_readme(root_dir, repo_cfg, plugins, "zh"),
        ),
        (
            root_dir / "plugins" / "README.en.md",
            "PLUGIN_CATALOG_EN",
            render_plugins_readme(root_dir, repo_cfg, plugins, "en"),
        ),
        (
            root_dir / "docs" / "plugins" / "overview.md",
            "DOCS_PLUGINS_ZH",
            render_docs_plugins(repo_cfg, plugins, "zh"),
        ),
        (
            root_dir / "docs" / "plugins" / "overview.en.md",
            "DOCS_PLUGINS_EN",
            render_docs_plugins(repo_cfg, plugins, "en"),
        ),
    ]
    for p in plugins:
        if p["kind"] == "binary-release":
            pdir = p["dir"]
            targets.append(
                (
                    root_dir / "plugins" / pdir / "README.md",
                    "PLUGIN_DOWNLOADS_ZH",
                    render_single_plugin_downloads(repo_cfg, p, "zh"),
                )
            )
            targets.append(
                (
                    root_dir / "plugins" / pdir / "README.en.md",
                    "PLUGIN_DOWNLOADS_EN",
                    render_single_plugin_downloads(repo_cfg, p, "en"),
                )
            )

    changed: list[Path] = []
    for path, marker, generated in targets:
        original = path.read_text(encoding="utf-8")
        updated = replace_marker_block(
            original, marker, generated, path.relative_to(root_dir).as_posix()
        )
        if updated != original:
            changed.append(path)
            if not check_only:
                path.write_text(updated, encoding="utf-8")
    return changed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="只校验一致性，不改写文件；不一致时返回非零退出码",
    )
    parser.add_argument(
        "--require-latest",
        action="store_true",
        help="要求所有 binary-release 插件的 release_tag 均为 latest（主版本发版门禁）",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="仓库根目录（测试时可指定临时副本）",
    )
    args = parser.parse_args()

    changed = sync_all(
        args.root.resolve(),
        check_only=args.check,
        require_latest=args.require_latest,
    )
    if args.check:
        if changed:
            rels = ", ".join(p.relative_to(args.root.resolve()).as_posix() for p in changed)
            print(
                f"✗ 插件目录表格已过期（与 plugins/catalog.toml 或 plugin.toml 不一致）: {rels}\n"
                "请运行 `python3 scripts/release/sync_plugin_tables.py` 同步更新后提交。",
                file=sys.stderr,
            )
            return 1
        print("插件目录表格一致性校验通过。")
        return 0

    if changed:
        for p in changed:
            print(f"已更新: {p.relative_to(args.root.resolve()).as_posix()}")
    else:
        print("所有插件目录表格已是最新，无需更新。")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, KeyError, tomllib.TOMLDecodeError) as exc:
        print(f"✗ 插件目录同步失败: {exc}", file=sys.stderr)
        sys.exit(1)
