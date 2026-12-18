#!/usr/bin/env python3
"""从 CLI 构建产物生成 GitHub Release 结构化下载矩阵正文（独立插件已迁至 ZhuYe-Plugins）。"""

from __future__ import annotations

import argparse
from pathlib import Path

DEFAULT_REPO = "Asketisch/ZhuYe"
PLUGINS_REPO_URL = "https://github.com/Asketisch/ZhuYe-Plugins"

CLI_TARGET_SPECS: list[tuple[str, str, str, str]] = [
    ("arm64-apple-darwin.dmg", "macOS", "Apple Silicon (`arm64`)", "`.dmg`"),
    ("x86_64-apple-darwin.dmg", "macOS", "Intel (`x86_64`)", "`.dmg`"),
    ("x86_64-unknown-linux-gnu.tar.gz", "Linux", "`x86_64`", "`.tar.gz`"),
    ("aarch64-unknown-linux-gnu.tar.gz", "Linux", "`aarch64`", "`.tar.gz`"),
    ("x86_64-pc-windows-msvc.zip", "Windows", "`x86_64`", "`.zip`"),
    ("aarch64-pc-windows-msvc.zip", "Windows", "`arm64`", "`.zip`"),
]


def download_url(repo: str, tag: str, filename: str) -> str:
    return f"https://github.com/{repo}/releases/download/{tag}/{filename}"


def collect_sha256_text(assets_dir: Path, sha256sums_path: Path | None) -> str:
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


def render_cli_table(assets: set[str], repo: str, tag: str) -> list[str]:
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
        for hit in (f for f in cli_files if f.endswith(f"-{suffix}")):
            matched.add(hit)
            rows.append(
                f"| {os_label} | {arch_label} | {fmt_label} | [📦 Download]({download_url(repo, tag, hit)}) |"
            )

    for extra in cli_files:
        if extra in matched:
            continue
        matched.add(extra)
        rows.append(
            f"| Other | `{extra}` | Archive | [📦 Download]({download_url(repo, tag, extra)}) |"
        )
    return rows


def render_main_body(*, repo: str, tag: str, assets_dir: Path, sha256sums_path: Path | None) -> str:
    assets = {p.name for p in assets_dir.iterdir() if p.is_file()}
    cli_rows = render_cli_table(assets, repo, tag)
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
            "### Standalone Plugins (`🔌 独立插件`)",
            "",
            f"独立可分发插件已统一迁至 [{PLUGINS_REPO_URL}]({PLUGINS_REPO_URL}) 并按插件独立发布；"
            "运行 `zhuye plugin install-release <name>`（如 `kms`、`shell`、`memory-distill`、`plugin-demo`）"
            "默认从该仓库自动拉取对应平台包与 `SHA256SUMS.txt`。",
            "",
            f"Standalone plugins are maintained and independently released in [{PLUGINS_REPO_URL}]({PLUGINS_REPO_URL}). "
            "`zhuye plugin install-release <name>` resolves and verifies archives from that repository by default.",
            "",
        ]
    )
    if sha_text:
        out_lines.extend(
            [
                "<details>",
                "<summary>SHA256SUMS.txt</summary>",
                "",
                "```text",
                sha_text,
                "```",
                "",
                "</details>",
                "",
            ]
        )
    return "\n".join(out_lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("main",), default="main")
    parser.add_argument("--tag", required=True, help="GitHub Release tag 名")
    parser.add_argument("--repo", default=DEFAULT_REPO, help="GitHub owner/repo")
    parser.add_argument("--assets-dir", required=True, type=Path, help="待上传资产目录")
    parser.add_argument("--sha256sums", type=Path, default=None, help="可选 SHA256SUMS.txt 路径")
    parser.add_argument("--out", required=True, type=Path, help="输出 Markdown 文件路径")
    args = parser.parse_args()

    body = render_main_body(
        repo=args.repo or DEFAULT_REPO,
        tag=args.tag,
        assets_dir=args.assets_dir,
        sha256sums_path=args.sha256sums,
    )
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(body, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
