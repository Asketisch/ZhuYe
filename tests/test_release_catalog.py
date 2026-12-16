"""插件目录 SSOT 同步与 Release 下载矩阵生成脚本的自检单元测试。"""

from __future__ import annotations

import importlib.util
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts" / "release"
sys.path.insert(0, str(SCRIPTS_DIR))

import gen_release_notes  # noqa: E402
import sync_plugin_tables  # noqa: E402


def _stage_temp_repo(tmp_dir: Path) -> Path:
    """在临时目录构建最小可运行仓库副本，隔离验证表格修改与 release_tag 覆写。"""
    for rel in (
        "README.md",
        "README.en.md",
        "plugins/README.md",
        "plugins/README.en.md",
        "docs/plugins/overview.md",
        "docs/plugins/overview.en.md",
        "plugins/catalog.toml",
        ".github/workflows/release.yml",
    ):
        src = ROOT / rel
        dst = tmp_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)

    for manifest in (ROOT / "plugins").glob("*/plugin.toml"):
        rel = manifest.relative_to(ROOT)
        dst = tmp_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(manifest, dst)

    # 复制全部插件 README（含 5 个预编译插件的下载表与 plugin_doc_rel 回退判定）。
    for readme in (ROOT / "plugins").glob("*/README*.md"):
        dst = tmp_dir / readme.relative_to(ROOT)
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(readme, dst)

    _, entries = sync_plugin_tables.load_validated_catalog(ROOT)
    for entry in entries:
        src_crate = tmp_dir / entry["source_crate"]
        if (ROOT / entry["source_crate"]).is_dir():
            src_crate.mkdir(parents=True, exist_ok=True)
        else:
            src_crate.parent.mkdir(parents=True, exist_ok=True)
            src_crate.write_text("// stub\n", encoding="utf-8")
        script = entry.get("build_script", "")
        if script:
            sp = tmp_dir / script
            sp.parent.mkdir(parents=True, exist_ok=True)
            sp.write_text("#!/usr/bin/env bash\n", encoding="utf-8")
    return tmp_dir


class ReleaseCatalogTest(unittest.TestCase):
    """覆盖 catalog 注册表、双语表格同步门禁与 Release 下载表生成逻辑。"""

    def test_当前仓库表格与catalog完全对齐且含全平台直链(self) -> None:
        changed = sync_plugin_tables.sync_all(
            ROOT, check_only=True, require_latest=True
        )
        self.assertEqual(changed, [])

        _, plugins = sync_plugin_tables.load_validated_catalog(ROOT)
        prebuilt = [p for p in plugins if p["kind"] == "binary-release"]
        doc_texts = [
            (ROOT / rel).read_text(encoding="utf-8")
            for rel in (
                "README.md",
                "README.en.md",
                "plugins/README.md",
                "plugins/README.en.md",
                "docs/plugins/overview.md",
                "docs/plugins/overview.en.md",
            )
        ]
        for text in doc_texts:
            self.assertNotIn("-universal.tar.gz", text)
            for p in prebuilt:
                ver = p["version"]
                for tgt in p["targets"]:
                    self.assertIn(
                        f"zhuye-plugin-{p['dir']}-{ver}-{tgt}.tar.gz", text
                    )
                if p.get("has_zip", True):
                    for win_tgt in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
                        if win_tgt in p["targets"]:
                            self.assertIn(
                                f"zhuye-plugin-{p['dir']}-{ver}-{win_tgt}.zip",
                                text,
                            )

        for p in prebuilt:
            pdir = p["dir"]
            ver = p["version"]
            for name in ("README.md", "README.en.md"):
                sub_text = (ROOT / "plugins" / pdir / name).read_text(encoding="utf-8")
                self.assertNotIn("-universal.tar.gz", sub_text)
                for tgt in p["targets"]:
                    self.assertIn(
                        f"zhuye-plugin-{pdir}-{ver}-{tgt}.tar.gz", sub_text
                    )

    def test_篡改文档标记区会被check拦截且支持release_tag覆写(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _stage_temp_repo(Path(tmp))

            # 1) 篡改 README.md 标记区，--check 必须报错
            # 修复原因:README.md 标记区上方可能出现插件名（如系统/架构支持表），直接 replace("kms", ..., 1)
            # 会改到标记区外而漏测漂移拦截，因此显式定位到预编译插件表格标记区内行。
            readme = repo / "README.md"
            readme.write_text(
                readme.read_text(encoding="utf-8").replace(
                    "| [**kms**](plugins/kms/README.md)",
                    "| [**broken-kms**](plugins/kms/README.md)",
                    1,
                ),
                encoding="utf-8",
            )
            res = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "sync_plugin_tables.py"), "--check", "--root", str(repo)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(res.returncode, 0)

            # 2) 运行同步后，--check 恢复通过
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "sync_plugin_tables.py"), "--root", str(repo)],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "sync_plugin_tables.py"), "--check", "--root", str(repo)],
                check=True,
                capture_output=True,
                text=True,
            )

            # 3) 独立插件热修覆写 release_tag 时：全部平台链接改指向 tag，--check 通过而 --require-latest 阻断
            cat_path = repo / "plugins/catalog.toml"
            cat_text = cat_path.read_text(encoding="utf-8")
            cat_path.write_text(
                cat_text.replace('release_tag = "latest"', 'release_tag = "plugin-kms-v0.1.1"', 1),
                encoding="utf-8",
            )
            subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "sync_plugin_tables.py"), "--root", str(repo)],
                check=True,
                capture_output=True,
                text=True,
            )
            updated_readme = readme.read_text(encoding="utf-8")
            for suffix in (
                "aarch64-apple-darwin.tar.gz",
                "x86_64-unknown-linux-gnu.tar.gz",
                "x86_64-pc-windows-msvc.zip",
            ):
                self.assertIn(
                    f"https://github.com/Asketisch/ZhuYe/releases/download/plugin-kms-v0.1.1/zhuye-plugin-kms-",
                    updated_readme,
                )
                self.assertIn(suffix, updated_readme)
            req_latest = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "sync_plugin_tables.py"),
                    "--check",
                    "--require-latest",
                    "--root",
                    str(repo),
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(req_latest.returncode, 0)

    def test_主发布下载矩阵链接全部匹配真实资产且缺包fail_closed(self) -> None:
        _, plugins = sync_plugin_tables.load_validated_catalog(ROOT)
        prebuilt = [p for p in plugins if p["kind"] == "binary-release"]
        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp) / "release-assets"
            assets_dir.mkdir()
            cli_names = [
                "zhuye-0.1.21-arm64-apple-darwin.dmg",
                "zhuye-0.1.21-x86_64-apple-darwin.dmg",
                "zhuye-0.1.21-x86_64-unknown-linux-gnu.tar.gz",
                "zhuye-0.1.21-aarch64-unknown-linux-gnu.tar.gz",
                "zhuye-0.1.21-x86_64-pc-windows-msvc.zip",
                "zhuye-0.1.21-aarch64-pc-windows-msvc.zip",
            ]
            for fn in cli_names:
                (assets_dir / fn).write_text("cli\n", encoding="utf-8")

            for p in prebuilt:
                prefix = f"zhuye-plugin-{p['dir']}-{p['version']}-"
                for tgt in p["targets"]:
                    (assets_dir / f"{prefix}{tgt}.tar.gz").write_text("p\n", encoding="utf-8")
                if p.get("has_zip", True):
                    for win_tgt in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
                        if win_tgt in p["targets"]:
                            (assets_dir / f"{prefix}{win_tgt}.zip").write_text(
                                "zip\n", encoding="utf-8"
                            )
            sums = assets_dir / "SHA256SUMS.txt"
            sums.write_text("0" * 64 + "  zhuye-0.1.21-arm64-apple-darwin.dmg\n", encoding="utf-8")

            out_md = Path(tmp) / "release-body.md"
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "gen_release_notes.py"),
                    "--mode",
                    "main",
                    "--tag",
                    "v0.1.21",
                    "--repo",
                    "Asketisch/ZhuYe",
                    "--assets-dir",
                    str(assets_dir),
                    "--sha256sums",
                    str(sums),
                    "--out",
                    str(out_md),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            body = out_md.read_text(encoding="utf-8")
            self.assertNotIn("-universal.tar.gz", body)
            self.assertIn("| Plugin | Ver | Source | macOS | Linux | Windows |", body)
            urls = re.findall(
                r"https://github\.com/Asketisch/ZhuYe/releases/download/v0\.1\.21/([^\s\)]+)",
                body,
            )
            self.assertGreater(len(urls), 10)
            existing = {f.name for f in assets_dir.iterdir() if f.is_file()}
            for linked_file in urls:
                self.assertIn(linked_file, existing)
            for p in prebuilt:
                self.assertIn(f"**{p['manifest_name']}**", body)
            self.assertIn("zhuye-0.1.21-aarch64-pc-windows-msvc.zip", body)
            self.assertIn("zhuye-plugin-kms-", body)
            self.assertIn("aarch64-pc-windows-msvc.zip", body)

            # 删掉一个预期平台归档，脚本必须 fail-closed 报错
            (
                assets_dir
                / f"zhuye-plugin-kms-{prebuilt[0]['version']}-aarch64-apple-darwin.tar.gz"
            ).unlink()
            failed = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "gen_release_notes.py"),
                    "--mode",
                    "main",
                    "--tag",
                    "v0.1.21",
                    "--assets-dir",
                    str(assets_dir),
                    "--out",
                    str(out_md),
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(failed.returncode, 0)

    def test_单插件独立发布正文生成与防劫持latest和无universal配置(self) -> None:
        _, plugins = sync_plugin_tables.load_validated_catalog(ROOT)
        kms = next(p for p in plugins if p["dir"] == "kms")
        ver = kms["version"]
        with tempfile.TemporaryDirectory() as tmp:
            artifacts = Path(tmp) / "artifacts"
            artifacts.mkdir()
            for tgt in kms["targets"]:
                fn = f"zhuye-plugin-kms-{ver}-{tgt}.tar.gz"
                (artifacts / fn).write_text("p\n", encoding="utf-8")
                (artifacts / f"{fn}.sha256").write_text(f"{'a'*64}  {fn}\n", encoding="utf-8")
            for win_tgt in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
                if win_tgt in kms["targets"]:
                    (artifacts / f"zhuye-plugin-kms-{ver}-{win_tgt}.zip").write_text(
                        "z\n", encoding="utf-8"
                    )

            out_md = Path(tmp) / "plugin-body.md"
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "gen_release_notes.py"),
                    "--mode",
                    "plugin",
                    "--plugin",
                    "kms",
                    "--tag",
                    f"plugin-kms-v{ver}",
                    "--assets-dir",
                    str(artifacts),
                    "--out",
                    str(out_md),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            text = out_md.read_text(encoding="utf-8")
            self.assertIn(f"## Plugin Release: `kms` (`v{ver}`)", text)
            self.assertNotIn("-universal.tar.gz", text)
            self.assertIn(f"zhuye-plugin-kms-{ver}-aarch64-apple-darwin.tar.gz", text)
            self.assertIn(f"zhuye-plugin-kms-{ver}-aarch64-pc-windows-msvc.tar.gz", text)
            self.assertIn(f"zhuye-plugin-kms-{ver}-aarch64-pc-windows-msvc.zip", text)
            self.assertIn("SHA256 Checksums", text)

        # 验证发布 workflow 均已接入 body_path、正确 make_latest、无 universal 聚合且覆盖 Windows ARM64
        for wf in (
            ".github/workflows/release-plugin.yml",
            ".github/workflows/release-plugin-memory-distill.yml",
        ):
            content = (ROOT / wf).read_text(encoding="utf-8")
            self.assertIn("make_latest: 'false'", content, wf)
            self.assertIn("body_path: release-body.md", content, wf)
            self.assertNotIn("assemble-universal", content, wf)
            self.assertNotIn("-universal.tar.gz", content, wf)
            self.assertIn("windows-11-arm", content, wf)

        md_wf = (ROOT / ".github/workflows/release-plugin-memory-distill.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn("include_windows_arm64", md_wf)

        main_wf = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertIn("make_latest: 'true'", main_wf)
        self.assertIn("body_path: release-body.md", main_wf)
        self.assertNotRegex(main_wf, r"assemble-.*universal")
        self.assertNotIn("-universal.tar.gz", main_wf)
        self.assertIn("windows-11-arm", main_wf)
        self.assertIn("ubuntu-24.04-arm", main_wf)
        self.assertIn("linux-arm64", main_wf)
        self.assertIn("aarch64-pc-windows-msvc", main_wf)

        sdks_wf = (ROOT / ".github/workflows/release-sdks.yml").read_text(encoding="utf-8")
        self.assertIn("win32-arm64", sdks_wf)
        self.assertIn("windows-11-arm", sdks_wf)

        ci_wf = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertIn("windows-11-arm", ci_wf)

        by_dir = {p["dir"]: p for p in plugins}
        for pdir in ("kms", "shell", "git-tools", "computer-use"):
            self.assertIn("aarch64-pc-windows-msvc", by_dir[pdir]["targets"], pdir)
        self.assertNotIn("aarch64-pc-windows-msvc", by_dir["memory-distill"]["targets"])
        if importlib.util.find_spec("yaml") is not None:
            import yaml

            for wf_path in (ROOT / ".github/workflows").glob("*.yml"):
                yaml.safe_load(wf_path.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
