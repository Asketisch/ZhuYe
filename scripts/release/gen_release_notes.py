#!/usr/bin/env python3
"""从构建产物与 plugins/catalog.toml 生成 GitHub Release 结构化下载矩阵正文。

设计依据：随着预编译插件数量增长，GitHub Release 原生平铺附件列表会快速膨胀
（v0.1.21 已达 40 个文件）导致难以检索。本脚本扫描实际待上传的产物目录并结合
plugins/catalog.toml 与各插件 plugin.toml，生成置顶分类下载表格（通过
softprops/action-gh-release 的 body_path + generate_release_notes: true 置于
自动 PR 变更列表上方），且对缺失产物采取 fail-closed 报错阻断发布。

用法示例：
  python3 scripts/release/gen_release_notes.py --mode main --tag v0.1.21 \\
      --assets-dir release-assets --sha256sums release-assets/SHA256SUMS.txt \\
      --out release-body.md

  python3 scripts/release/gen_release_notes.py --mode plugin --plugin kms \\
      --tag plugin-kms-v0.1.0 --assets-dir artifacts --out release-body.md
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CATALOG = ROOT / "plugins" / "catalog.toml"

# 主 CLI 产物展示顺序与人类可读标签映射。
CLI_TARGET_SPECS: list[tuple[str, str, str, str]] = [
    ("arm64-apple-darwin.dmg", "macOS", "Apple Silicon (`arm64`)", "`.dmg`"),
    ("x86_64-apple-darwin.dmg", "macOS", "Intel (`x86_64`)", "`.dmg`"),
    ("x86_64-unknown-linux-gnu.tar.gz", "Linux", "`x86_64`", "`.tar.gz`"),
    ("aarch64-unknown-linux-gnu.tar.gz", "Linux", "`aarch64`", "`.tar.gz`"),
    ("x86_64-pc-windows-msvc.zip", "Windows", "`x86_64`", "`.zip`"),
    ("aarch64-pc-windows-msvc.zip", "Windows", "`arm64`", "`.zip`"),
]

# 插件矩阵中的目标平台标签（短标签使 GitHub 表格列宽紧凑）。
PLUGIN_TARGET_ORDER: list[tuple[str, str]] = [
    ("aarch64-apple-darwin", "macOS (`arm64`)"),
    ("x86_64-apple-darwin", "macOS (`x86_64`)"),
    ("x86_64-unknown-linux-gnu", "Linux (`x86_64`)"),
    ("aarch64-unknown-linux-gnu", "Linux (`arm64`)"),
    ("x86_64-pc-windows-msvc", "Windows (`x86_64`)"),
    ("aarch64-pc-windows-msvc", "Windows (`arm64`)"),
]


def load_catalog_and_manifests(
    catalog_path: Path, root_dir: Path
) -> tuple[dict, list[dict]]:
    """读取 plugins/catalog.toml，并合并每个插件 plugin.toml 中的 name 与 version。"""
    catalog = tomllib.loads(catalog_path.read_text(encoding="utf-8"))
    plugins: list[dict] = []
    for entry in catalog.get("plugins", []):
        pdir = root_dir / "plugins" / entry["dir"]
        manifest_path = pdir / "plugin.toml"
        if not manifest_path.is_file():
            raise RuntimeError(f"插件清单缺失: {manifest_path}")
        manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        merged = dict(entry)
        merged["manifest_name"] = manifest["name"]
        merged["version"] = manifest["version"]
        plugins.append(merged)
    return catalog.get("repo", {}), plugins


def download_url(repo: str, tag: str, filename: str) -> str:
    """构造 GitHub Release 资产直链。"""
    return f"https://github.com/{repo}/releases/download/{tag}/{filename}"


def tree_url(repo: str, tag: str, rel_path: str) -> str:
    """构造指定 tag 下的仓库源码浏览链接。"""
    clean = rel_path.strip("/")
    return f"https://github.com/{repo}/tree/{tag}/{clean}"


def blob_url(repo: str, tag: str, rel_path: str) -> str:
    """构造指定 tag 下的仓库文件浏览链接。"""
    clean = rel_path.strip("/")
    return f"https://github.com/{repo}/blob/{tag}/{clean}"


def collect_sha256_text(assets_dir: Path, sha256sums_path: Path | None) -> str:
    """读取统一的 SHA256SUMS.txt，或在单插件模式下汇总 *.sha256。"""
    if sha256sums_path and sha256sums_path.is_file():
        return sha256sums_path.read_text(encoding="utf-8").strip()
    auto_sums = assets_dir / "SHA256SUMS.txt"
    if auto_sums.is_file():
        return auto_sums.read_text(encoding="utf-8").strip()
    lines: list[str] = []
    for f in sorted(assets_dir.glob("*.sha256")):
        text = f.read_text(encoding="utf-8").strip()
        if text:
            lines.extend(text.splitlines())
    return "\n".join(lines).strip()


def require_asset(assets: set[str], filename: str, missing: list[str]) -> str:
    """记录预期资产是否真实存在于待发布目录，供 fail-closed 校验统一报错。"""
    if filename not in assets:
        missing.append(filename)
    return filename


def render_cli_table(
    assets: set[str], repo: str, tag: str
) -> tuple[list[str], list[str]]:
    """匹配主程序 CLI 归档并渲染平台下载表，返回 Markdown 行与命中文件名列表。"""
    cli_files = sorted(
        name
        for name in assets
        if name.startswith("zhuye-")
        and not name.startswith("zhuye-plugin-")
        and not name.endswith(".sha256")
    )
    if not cli_files:
        raise RuntimeError("assets-dir 中未找到任何主程序 zhuye-* 分发包")

    rows: list[str] = [
        "| Platform | Architecture | Package | Download |",
        "| --- | --- | --- | --- |",
    ]
    matched: set[str] = set()
    for suffix, os_label, arch_label, fmt_label in CLI_TARGET_SPECS:
        hits = [f for f in cli_files if f.endswith(f"-{suffix}")]
        for hit in hits:
            matched.add(hit)
            url = download_url(repo, tag, hit)
            rows.append(
                f"| {os_label} | {arch_label} | {fmt_label} | [📦 Download]({url}) |"
            )

    # 兜底保留未在已知映射表中出现的新平台包，确保不漏发可见入口。
    for extra in cli_files:
        if extra in matched:
            continue
        matched.add(extra)
        url = download_url(repo, tag, extra)
        rows.append(f"| Other | `{extra}` | Archive | [📦 Download]({url}) |")

    return rows, sorted(matched)


def render_main_body(
    *,
    repo: str,
    tag: str,
    assets_dir: Path,
    sha256sums_path: Path | None,
    plugins: list[dict],
) -> str:
    """生成主版本 v* Release 正文（主程序表 + 预编译插件矩阵 + 校验折叠块）。"""
    assets = {p.name for p in assets_dir.iterdir() if p.is_file()}
    cli_rows, _ = render_cli_table(assets, repo, tag)

    release_plugins = [p for p in plugins if p.get("kind") == "binary-release"]
    if not release_plugins:
        raise RuntimeError("catalog.toml 中未声明任何 binary-release 插件")

    missing: list[str] = []
    plugin_rows: list[str] = [
        "| Plugin | Ver | Source | macOS | Linux | Windows |",
        "| --- | --- | --- | --- | --- | --- |",
    ]

    for p in release_plugins:
        pdir = p["dir"]
        ver = p["version"]
        prefix = f"zhuye-plugin-{pdir}-{ver}-"
        targets = set(p.get("targets", []))

        plugin_cell = f"[**{p['manifest_name']}**]({tree_url(repo, tag, f'plugins/{pdir}')})"
        crate_rel = p["source_crate"]
        crate_name = Path(crate_rel).name
        source_cell = f"[`{crate_name}`]({tree_url(repo, tag, crate_rel)})"

        mac_links: list[str] = []
        for tgt, label in (
            ("aarch64-apple-darwin", "arm64"),
            ("x86_64-apple-darwin", "x64"),
        ):
            if tgt in targets:
                fn = require_asset(assets, f"{prefix}{tgt}.tar.gz", missing)
                mac_links.append(f"[{label}]({download_url(repo, tag, fn)})")

        linux_links: list[str] = []
        for tgt, label in (
            ("x86_64-unknown-linux-gnu", "x64"),
            ("aarch64-unknown-linux-gnu", "arm64"),
        ):
            if tgt in targets:
                fn = require_asset(assets, f"{prefix}{tgt}.tar.gz", missing)
                linux_links.append(f"[{label}]({download_url(repo, tag, fn)})")

        win_links: list[str] = []
        has_zip = p.get("has_zip", True)
        for win_tgt, arch_label in (
            ("x86_64-pc-windows-msvc", "x64"),
            ("aarch64-pc-windows-msvc", "arm64"),
        ):
            if win_tgt not in targets:
                continue
            fn_tar = require_asset(assets, f"{prefix}{win_tgt}.tar.gz", missing)
            if has_zip:
                fn_zip = require_asset(assets, f"{prefix}{win_tgt}.zip", missing)
                win_links.append(
                    f"{arch_label}: [tar.gz]({download_url(repo, tag, fn_tar)}) / "
                    f"[zip]({download_url(repo, tag, fn_zip)})"
                )
            else:
                win_links.append(
                    f"{arch_label}: [tar.gz]({download_url(repo, tag, fn_tar)})"
                )

        plugin_rows.append(
            f"| {plugin_cell} | `{ver}` | {source_cell} | "
            f"{' · '.join(mac_links) or '—'} | "
            f"{' · '.join(linux_links) or '—'} | "
            f"{' · '.join(win_links) or '—'} |"
        )

    if missing:
        # fail-closed：避免将带 404 下载链接或残缺平台的 Release 表格发到 GitHub。
        raise RuntimeError(
            f"release-assets 缺少以下预期插件归档，拒绝生成不完整表格: {', '.join(missing)}"
        )

    first_plugin = release_plugins[0]
    first_target = first_plugin["targets"][0]
    sample_archive = (
        f"zhuye-plugin-{first_plugin['dir']}-{first_plugin['version']}-{first_target}.tar.gz"
    )
    sha_text = collect_sha256_text(assets_dir, sha256sums_path)

    out_lines: list[str] = [
        "## Downloads",
        "",
        "### CLI (`zhuye`)",
        "",
        *cli_rows,
        "",
    ]
    if "SHA256SUMS.txt" in assets:
        out_lines.append(
            f"Checksums: [SHA256SUMS.txt]({download_url(repo, tag, 'SHA256SUMS.txt')})"
        )
        out_lines.append("")

    out_lines.extend(
        [
            "### Prebuilt Plugins (`📦 插件预编译包`)",
            "",
            "> 请按当前系统的 OS 与 CPU 架构直接下载对应的 `.tar.gz`，"
            "随后执行 `zhuye plugin install <archive>.tar.gz --scope user` 即可直装"
            "（Windows `.zip` 需先手动解压后传入目录）。",
            ">",
            "> Download the `.tar.gz` matching your OS and CPU architecture and install directly "
            "via `zhuye plugin install <archive>.tar.gz --scope user` "
            "(Windows `.zip` archives must be extracted before installing).",
            "",
            *plugin_rows,
            "",
            f"> 全部内置 / 门控 / 源码构建插件索引见 "
            f"[plugins/README.md]({blob_url(repo, tag, 'plugins/README.md')}) · "
            f"[English]({blob_url(repo, tag, 'plugins/README.en.md')})。",
            "",
            "<details>",
            "<summary>Quick Install & SHA256SUMS</summary>",
            "",
            "```bash",
            "# 下载本机对应平台/架构的 .tar.gz 后直接安装并启用：",
            f"zhuye plugin install ./{sample_archive} --scope user",
            f"zhuye plugin enable {first_plugin['manifest_name']}@inline",
            "```",
            "",
        ]
    )
    if sha_text:
        out_lines.extend(["```text", sha_text, "```", ""])
    out_lines.extend(["</details>", ""])
    return "\n".join(out_lines)


def render_plugin_body(
    *,
    repo: str,
    tag: str,
    assets_dir: Path,
    sha256sums_path: Path | None,
    plugins: list[dict],
    plugin_dir: str,
) -> str:
    """生成独立单插件 plugin-<name>-v* Release 正文。"""
    plugin = next((p for p in plugins if p["dir"] == plugin_dir), None)
    if plugin is None:
        raise RuntimeError(f"catalog.toml 中未登记插件: {plugin_dir}")

    assets = {p.name for p in assets_dir.iterdir() if p.is_file()}
    ver = plugin["version"]
    prefix = f"zhuye-plugin-{plugin_dir}-{ver}-"
    targets = set(plugin.get("targets", []))
    missing: list[str] = []

    rows: list[str] = [
        "| Target | Format | Download |",
        "| --- | --- | --- |",
    ]

    for tgt, label in PLUGIN_TARGET_ORDER:
        if tgt not in targets:
            continue
        fn_tar = require_asset(assets, f"{prefix}{tgt}.tar.gz", missing)
        links = [f"[📦 .tar.gz]({download_url(repo, tag, fn_tar)})"]
        fmt = "`.tar.gz`"
        if tgt in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc") and plugin.get(
            "has_zip", True
        ):
            fn_zip = require_asset(assets, f"{prefix}{tgt}.zip", missing)
            links.append(f"[.zip]({download_url(repo, tag, fn_zip)})")
            fmt = "`.tar.gz` / `.zip`"
        rows.append(f"| {label} | {fmt} | {' · '.join(links)} |")

    if missing:
        raise RuntimeError(
            f"artifacts 缺少以下预期插件归档，拒绝生成残缺 Release: {', '.join(missing)}"
        )

    sha_text = collect_sha256_text(assets_dir, sha256sums_path)
    crate_rel = plugin["source_crate"]
    sample_target = plugin["targets"][0]
    sample_archive = f"{prefix}{sample_target}.tar.gz"
    lines: list[str] = [
        f"## Plugin Release: `{plugin['manifest_name']}` (`v{ver}`)",
        "",
        f"{plugin['short_zh']}",
        "",
        f"{plugin['short_en']}",
        "",
        f"- **Source**: [`plugins/{plugin_dir}/`]({tree_url(repo, tag, f'plugins/{plugin_dir}')}) · "
        f"[`{crate_rel}`]({tree_url(repo, tag, crate_rel)})",
        f"- **Docs**: [README.md]({blob_url(repo, tag, f'plugins/{plugin_dir}/README.md')})",
        "",
        "### Downloads",
        "",
        *rows,
        "",
        "```bash",
        f"zhuye plugin install ./{sample_archive} --scope user",
        f"zhuye plugin enable {plugin['manifest_name']}@inline",
        "```",
        "",
    ]
    if sha_text:
        lines.extend(
            [
                "<details>",
                "<summary>SHA256 Checksums</summary>",
                "",
                "```text",
                sha_text,
                "```",
                "",
                "</details>",
                "",
            ]
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=("main", "plugin"),
        required=True,
        help="生成主发布表 (main) 或单插件独立发布表 (plugin)",
    )
    parser.add_argument("--tag", required=True, help="GitHub Release tag 名")
    parser.add_argument("--repo", default="", help="GitHub owner/repo，默认读 catalog.toml")
    parser.add_argument(
        "--assets-dir", required=True, type=Path, help="待上传资产目录"
    )
    parser.add_argument(
        "--sha256sums", type=Path, default=None, help="可选 SHA256SUMS.txt 路径"
    )
    parser.add_argument(
        "--plugin", default="", help="--mode plugin 时必传 plugins/<dir> 目录名"
    )
    parser.add_argument(
        "--catalog", type=Path, default=DEFAULT_CATALOG, help="plugins/catalog.toml 路径"
    )
    parser.add_argument("--out", required=True, type=Path, help="输出 Markdown 文件路径")
    args = parser.parse_args()

    root_dir = args.catalog.resolve().parents[1]
    repo_cfg, plugins = load_catalog_and_manifests(args.catalog.resolve(), root_dir)
    repo = args.repo or repo_cfg["github"]

    if args.mode == "main":
        body = render_main_body(
            repo=repo,
            tag=args.tag,
            assets_dir=args.assets_dir,
            sha256sums_path=args.sha256sums,
            plugins=plugins,
        )
    else:
        if not args.plugin:
            raise RuntimeError("--mode plugin 必须传入 --plugin <dir>")
        body = render_plugin_body(
            repo=repo,
            tag=args.tag,
            assets_dir=args.assets_dir,
            sha256sums_path=args.sha256sums,
            plugins=plugins,
            plugin_dir=args.plugin,
        )

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(body, encoding="utf-8")
    print(f"已生成 Release 正文: {args.out} ({len(body.splitlines())} 行)")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, KeyError, tomllib.TOMLDecodeError) as exc:
        print(f"✗ 生成 Release 正文失败: {exc}", file=sys.stderr)
        sys.exit(1)
