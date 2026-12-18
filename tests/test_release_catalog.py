"""插件迁移文档守卫与主发布 CLI 下载矩阵生成脚本的单测。"""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts" / "release"
sys.path.insert(0, str(SCRIPTS_DIR))

import gen_release_notes  # noqa: E402
import sync_plugin_tables  # noqa: E402


class ReleaseCatalogTest(unittest.TestCase):
    """覆盖插件迁移文档守卫与主 CLI Release 正文生成。"""

    def test_当前仓库文档已迁移指向_ZhuYe_Plugins_且无旧插件目录与crate(self) -> None:
        errors = sync_plugin_tables.check_repo_plugin_migration(ROOT)
        self.assertEqual(errors, [])

        proc = subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "sync_plugin_tables.py"), "--check"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_校验阻断旧插件直链与残留目录(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_root = Path(tmp)
            for rel in sync_plugin_tables.REQUIRED_PLUGIN_POINTER_DOCS:
                p = tmp_root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("Plugins live at Asketisch/ZhuYe-Plugins.\n", encoding="utf-8")
            self.assertEqual(sync_plugin_tables.check_repo_plugin_migration(tmp_root), [])

            (tmp_root / "plugins").mkdir()
            errs = sync_plugin_tables.check_repo_plugin_migration(tmp_root)
            self.assertTrue(any("plugins/" in e for e in errs))
            (tmp_root / "plugins").rmdir()

            # 已迁出的 7 个集成插件 crate 不得回流到主仓。
            moved_crate = tmp_root / "crates" / "integrations" / "kms"
            moved_crate.mkdir(parents=True)
            errs_crate = sync_plugin_tables.check_repo_plugin_migration(tmp_root)
            self.assertTrue(any("crates/integrations/kms/" in e for e in errs_crate))
            moved_crate.rmdir()

            readme = tmp_root / "README.md"
            readme.write_text(
                "https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz",
                encoding="utf-8",
            )
            errs2 = sync_plugin_tables.check_repo_plugin_migration(tmp_root)
            self.assertEqual(len(errs2), 2)

    def test_gen_release_notes_仅生成主CLI矩阵与统一插件仓库指引(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            assets = Path(tmp)
            for name in (
                "zhuye-0.1.27-arm64-apple-darwin.dmg",
                "zhuye-0.1.27-x86_64-unknown-linux-gnu.tar.gz",
                "zhuye-0.1.27-x86_64-pc-windows-msvc.zip",
                "SHA256SUMS.txt",
            ):
                (assets / name).write_bytes(b"stub")
            body = gen_release_notes.render_main_body(
                repo="Asketisch/ZhuYe",
                tag="v0.1.27",
                assets_dir=assets,
                sha256sums_path=assets / "SHA256SUMS.txt",
            )
            self.assertIn("zhuye-0.1.27-arm64-apple-darwin.dmg", body)
            self.assertIn("Asketisch/ZhuYe-Plugins", body)
            self.assertNotIn("Prebuilt Plugins (`📦 插件预编译包`)", body)


if __name__ == "__main__":
    unittest.main()
