"""插件夹具路径守卫（L2）：防止目录迁移后测试探针残留旧路径。

沉淀背景（docs/LESSONS.md「构建、CI 与测试探针同步」与 docs/code-standards.md
「契约放宽后同轮排查旧契约探针」）：
- c3972f9e（2026-12-18）：独立插件仓外迁，插件夹具从仓库根 `plugins/`
  移到 `tests/fixtures/plugins/`。`tests/functional/runtime/test_v110.py`
  的同名助手改了，`tests/functional/orchestration/test_goal_queue.py` 的
  **孪生副本漏改**，仍指向已不存在的 `plugins/goal-queue` —— `plugin install`
  因目录缺失失败，三个用例在 CI（run 50280235554）连红，与平台无关。

守卫面：
1. 仓库根不存在 `plugins/` 目录时，任何以仓库根锚定（`REPO_ROOT` / `ROOT` …）
   的 `"plugins"` 路径段引用都是死路径 —— 一律拦截；
2. 被引用的 `tests/fixtures/plugins/<name>` 夹具目录必须真实存在 —— 防改名 /
   再迁移时漏改引用。

规则 1 的检出能力由 `test_guard_flags_stale_repo_root_plugin_reference`
自证（喂历史真实坏样例，必须报出），避免守卫自身变成「永远绿」。
"""

from __future__ import annotations

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]

# 仓库根的插件目录：独立插件仓外迁后已不存在（2026-12-18 起）。
REPO_ROOT_PLUGINS_DIR = ROOT / "plugins"

# 插件夹具的正式落点。
FIXTURE_PLUGINS_DIR = ROOT / "tests" / "fixtures" / "plugins"

# 扫描范围：测试、脚本、SDK 与 workflow 里的路径探针都在内。
SCAN_DIRS = ("tests", "scripts", "sdks", ".github")
SCAN_SUFFIXES = {".py", ".sh", ".mjs", ".ts", ".js", ".yml", ".yaml"}

# 至少应扫描到的文件数（Sanity Floor，防路径规则漂移导致静默扫空）。
MIN_SCANNED_FILES = 200

# 仓库根锚点标识符：这些名字表示「相对仓库根解析」的路径。
ANCHOR_RE = re.compile(r"\b(?:REPO_ROOT|ROOT|repo_root|REPO|ROOT_DIR|PROJECT_ROOT)\b")

# Python / JS 风格路径段：`"plugins" / "x"`、`("plugins", "x")`。
PY_PLUGINS_SEG_RE = re.compile(r"""["']plugins["']\s*(?:/|,\s*["'])""")

# Shell 风格路径段：`$ROOT/plugins/x`、`${ROOT}/plugins/x`、`REPO_ROOT/plugins/x`。
SH_PLUGINS_PATH_RE = re.compile(r"""\$\{?ROOT\}?/plugins/|REPO_ROOT/plugins/""")

# 夹具引用中的插件目录名：`"plugins" / "x"`、`("plugins", "x")`。
FIXTURE_NAME_RE = re.compile(
    r"""["']plugins["']\s*(?:/|,\s*["'])\s*["']([A-Za-z0-9._-]+)["']"""
)


def _iter_scanned_files():
    """产出待扫描文件（相对仓库根的路径 + 文本）。

    守卫自身排除：本文件内含历史坏样例字面量（自证用例的输入），
    扫到会自指误报。
    """
    self_path = Path(__file__).resolve()
    for base in SCAN_DIRS:
        base_dir = ROOT / base
        if not base_dir.is_dir():
            continue
        for path in sorted(base_dir.rglob("*")):
            if not path.is_file() or path.suffix not in SCAN_SUFFIXES:
                continue
            if path.resolve() == self_path:
                continue
            yield path, path.read_text(encoding="utf-8", errors="replace")


def find_stale_repo_root_plugin_refs(text: str) -> list[tuple[int, str]]:
    """找出以仓库根锚定、指向已迁走的 `plugins/` 目录的死路径引用。

    返回 `(行号, 该行内容)` 列表；空列表表示无残留。
    """
    hits: list[tuple[int, str]] = []
    for lineno, line in enumerate(text.splitlines(), 1):
        if "fixtures" in line:
            # 夹具路径是迁移后的合法落点，由另一条规则校验其存在性。
            continue
        if not (PY_PLUGINS_SEG_RE.search(line) or SH_PLUGINS_PATH_RE.search(line)):
            continue
        if not ANCHOR_RE.search(line):
            # 非仓库根锚定（如 `sandbox.home / ".zhuye" / "plugins" / …`）。
            continue
        hits.append((lineno, line.strip()))
    return hits


def find_missing_fixture_plugin_dirs(text: str) -> list[tuple[int, str]]:
    """找出被引用但仓库里不存在的夹具插件目录名。"""
    missing: list[tuple[int, str]] = []
    for lineno, line in enumerate(text.splitlines(), 1):
        if "fixtures" not in line:
            continue
        for match in FIXTURE_NAME_RE.finditer(line):
            name = match.group(1)
            if not (FIXTURE_PLUGINS_DIR / name).is_dir():
                missing.append((lineno, name))
    return missing


class PluginPathGuardsTest(unittest.TestCase):
    """静态扫描插件夹具路径探针：死路径拦截 + 夹具存在性校验。"""

    def test_no_stale_repo_root_plugin_paths(self) -> None:
        """仓库根已无 `plugins/` 目录时，测试/脚本里不得再引用它。"""
        if REPO_ROOT_PLUGINS_DIR.is_dir():
            self.skipTest("仓库根 plugins/ 目录存在，引用合法（规则不适用）")

        scanned = 0
        violations: list[str] = []
        for path, text in _iter_scanned_files():
            scanned += 1
            rel = path.relative_to(ROOT).as_posix()
            for lineno, line in find_stale_repo_root_plugin_refs(text):
                violations.append(f"{rel}:{lineno}: {line}")
        self.assertGreaterEqual(
            scanned,
            MIN_SCANNED_FILES,
            f"Sanity floor failed: scanned {scanned} < {MIN_SCANNED_FILES} files",
        )
        self.assertEqual(
            violations,
            [],
            "发现指向已迁走的仓库根 plugins/ 目录的残留引用: "
            + "; ".join(violations),
        )

    def test_referenced_fixture_plugin_dirs_exist(self) -> None:
        """被引用的 `tests/fixtures/plugins/<name>` 目录必须真实存在。"""
        scanned = 0
        missing: list[str] = []
        for path, text in _iter_scanned_files():
            scanned += 1
            rel = path.relative_to(ROOT).as_posix()
            for lineno, name in find_missing_fixture_plugin_dirs(text):
                missing.append(f"{rel}:{lineno}: {name}")
        self.assertGreaterEqual(
            scanned,
            MIN_SCANNED_FILES,
            f"Sanity floor failed: scanned {scanned} < {MIN_SCANNED_FILES} files",
        )
        self.assertEqual(
            missing,
            [],
            "发现指向不存在夹具插件目录的引用: " + "; ".join(missing),
        )

    def test_guard_flags_stale_repo_root_plugin_reference(self) -> None:
        """守卫自证：历史真实坏样例必须被检出（否则规则形同虚设）。"""
        # 2026-12-18 事故原样：test_goal_queue.py 的孪生助手漏改。
        stale = (
            '    src = REPO_ROOT / "plugins" / "goal-queue"\n'
            "    install = run_cli(sandbox, \"plugin\", \"install\", str(src))\n"
        )
        hits = find_stale_repo_root_plugin_refs(stale)
        self.assertEqual(len(hits), 1, hits)
        self.assertIn("plugins", hits[0][1])

        # 已迁移的夹具路径不得被误报。
        migrated = '    src = REPO_ROOT / "tests" / "fixtures" / "plugins" / "goal-queue"\n'
        self.assertEqual(find_stale_repo_root_plugin_refs(migrated), [])

        # 非仓库根锚定的运行时目录不得被误报。
        runtime_home = '    home = sandbox.home / ".zhuye" / "plugins" / "cache" / "inline"\n'
        self.assertEqual(find_stale_repo_root_plugin_refs(runtime_home), [])

        # 夹具存在性规则：夹具名写错必须被检出。
        typo = '    src = REPO_ROOT / "tests" / "fixtures" / "plugins" / "goal-queue-typo"\n'
        self.assertEqual(
            [name for _, name in find_missing_fixture_plugin_dirs(typo)],
            ["goal-queue-typo"],
        )


if __name__ == "__main__":  # pragma: no cover - 便于本地直接运行
    unittest.main()
