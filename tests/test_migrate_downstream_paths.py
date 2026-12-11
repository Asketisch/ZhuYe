"""下游迁移脚本 scripts/migrate_downstream_paths.py 的单元测试。

覆盖:内联依赖表补 package、`[dependencies.<键>]` 表、前缀碰撞(zhuye-git vs
zhuye-git-tools、zhuye-memory vs zhuye-memory-distill)、门面 zhuye → facade、
`-p` 参数、文档路径、幂等性与 --check 退出码。
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import migrate_downstream_paths as mig  # noqa: E402

OLD_CARGO = """[workspace.dependencies]
zhuye-protocol = { path = "zhuye-agent/crates/protocol/zhuye-protocol" }
zhuye-llm      = { path = "zhuye-agent/crates/abilities/zhuye-llm", features = ["experimental"] }
zhuye-git      = { path = "zhuye-agent/crates/resources/zhuye-git" }
zhuye-git-tools = { path = "zhuye-agent/crates/integrations/zhuye-git-tools" }
zhuye-memory   = { path = "zhuye-agent/crates/abilities/zhuye-memory" }
zhuye-memory-distill = { path = "zhuye-agent/crates/integrations/zhuye-memory-distill" }
zhuye          = { path = "zhuye-agent/crates/runtime/zhuye" }
serde = { version = "1" }
zhuye-gpui = { path = "crates/zhuye-gpui" }

[dependencies.zhuye-core]
path = "zhuye-agent/crates/runtime/zhuye-core"
features = ["x"]
"""


class MigrateDownstreamTest(unittest.TestCase):
    def _repo(self, files: dict[str, str]) -> Path:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: __import__("shutil").rmtree(tmp, ignore_errors=True))
        for rel, text in files.items():
            p = tmp / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")
        return tmp

    def test_内联依赖补package且键不变(self) -> None:
        new = mig.rewrite_cargo(OLD_CARGO)
        self.assertIn('zhuye-protocol = { package = "protocol", path = "zhuye-agent/crates/protocol/protocol" }', new)
        self.assertIn('package = "llm", path = "zhuye-agent/crates/abilities/llm", features = ["experimental"]', new)
        self.assertIn('zhuye-core', new)  # 依赖键保持,extern 标识符不变

    def test_补裸包名键供crate内部继承(self) -> None:
        new = mig.rewrite_cargo(OLD_CARGO)
        # 内部 crate 写 `llm = { workspace = true }`,下游根必须有同名键且 features 一致
        self.assertIn('\nllm = { path = "zhuye-agent/crates/abilities/llm", features = ["experimental"] }', new)
        self.assertIn('\nfacade = { path = "zhuye-agent/crates/runtime/facade" }', new)
        self.assertIn('\nmemory-distill = { path = "zhuye-agent/crates/integrations/memory-distill" }', new)

    def test_前缀碰撞不误伤(self) -> None:
        new = mig.rewrite_cargo(OLD_CARGO)
        self.assertIn('package = "git", path = "zhuye-agent/crates/resources/git"', new)
        self.assertIn('package = "git-tools", path = "zhuye-agent/crates/integrations/git-tools"', new)
        self.assertIn('package = "memory", path = "zhuye-agent/crates/abilities/memory"', new)
        self.assertIn('package = "memory-distill", path = "zhuye-agent/crates/integrations/memory-distill"', new)

    def test_门面改为facade且下游自有crate不动(self) -> None:
        new = mig.rewrite_cargo(OLD_CARGO)
        self.assertIn('zhuye          = { package = "facade", path = "zhuye-agent/crates/runtime/facade" }', new)
        self.assertIn('zhuye-gpui = { path = "crates/zhuye-gpui" }', new)

    def test_表形式依赖补package行并改path(self) -> None:
        new = mig.rewrite_cargo(OLD_CARGO)
        self.assertIn('[dependencies.zhuye-core]\npackage = "core"\npath = "zhuye-agent/crates/runtime/core"', new)

    def test_文档与命令参数改写(self) -> None:
        text = "见 zhuye-agent/crates/abilities/zhuye-llm/AGENTS.md\ncargo test -p zhuye-core -p zhuye-git-tools\ncargo build --package zhuye-cli\n"
        new = mig.rewrite_text(text)
        self.assertIn("zhuye-agent/crates/abilities/llm/AGENTS.md", new)
        self.assertIn("-p core -p git-tools", new)
        self.assertIn("--package cli", new)

    def test_幂等且check不写盘(self) -> None:
        repo = self._repo({"Cargo.toml": OLD_CARGO, "README.md": "cargo test -p zhuye-llm\n"})
        self.assertEqual(mig.main(["--check", str(repo)]), 1)
        self.assertEqual((repo / "Cargo.toml").read_text(encoding="utf-8"), OLD_CARGO)
        self.assertEqual(mig.main([str(repo)]), 0)
        migrated = (repo / "Cargo.toml").read_text(encoding="utf-8")
        self.assertEqual(mig.main(["--check", str(repo)]), 0)  # 再跑无待改动
        self.assertEqual(migrated.count("\nllm = {"), 1)  # 幂等:不重复补键
        self.assertEqual((repo / "Cargo.toml").read_text(encoding="utf-8"), migrated)
        self.assertEqual((repo / "README.md").read_text(encoding="utf-8"), "cargo test -p llm\n")

    def test_跳过子模块与构建目录(self) -> None:
        repo = self._repo({
            "zhuye-agent/Cargo.toml": OLD_CARGO,
            "target/x.md": "crates/abilities/zhuye-llm",
            "Cargo.toml": "[package]\nname = \"app\"\n",
        })
        self.assertEqual(mig.main(["--check", str(repo)]), 0)

    def test_映射表与仓库真实目录一致(self) -> None:
        for old, (layer, new) in mig.MAPPING.items():
            self.assertTrue((ROOT / "crates" / layer / new / "Cargo.toml").is_file(), f"{layer}/{new}")
            text = (ROOT / "crates" / layer / new / "Cargo.toml").read_text(encoding="utf-8")
            self.assertRegex(text, rf'(?m)^name\s*=\s*"{new}"', old)
        self.assertEqual(len(mig.MAPPING), 49)


if __name__ == "__main__":
    unittest.main()
