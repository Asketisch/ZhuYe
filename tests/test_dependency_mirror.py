"""workspace 依赖镜像导出与下游奇偶校验自测（L2）。

沉淀背景：Cargo 不支持嵌套 workspace，引擎 crate 的 `workspace = true` 一律解析到下游根
Cargo.toml。此前三个下游各自维护校验脚本、口径不一：CLI 的脚本对 path 依赖只比对路径
（漏 features 漂移），Desktop 的脚本只比键名（漏版本、features 与 lint 级别）。

守卫面（`scripts/checks/export_dependency_mirror.py`）：
1. 导出的镜像块能被 TOML 解析器读回，且与上游语义逐项相等（path 改写到前缀下）；
2. 缺键 / 版本漂移 / 缺 features / path 前缀与别名指向 / lints 键与级别 / 被继承的
   workspace.package 字段 → 错误；
3. 下游追加 features、独有的外部依赖、version / repository 身份差异 → 告警（可升级为错误）；
4. 下游自己的本地 path crate 与省略 `package` 的同名别名不算漂移（防误报）。
"""

from __future__ import annotations

import importlib.util
import pathlib
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "checks" / "export_dependency_mirror.py"

_spec = importlib.util.spec_from_file_location("export_dependency_mirror", SCRIPT)
assert _spec and _spec.loader
mirror = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(mirror)

UPSTREAM_PACKAGE = {"version": "0.1.26", "edition": "2024", "rust-version": "1.89", "license": "Apache-2.0"}
UPSTREAM_LINTS = {
    "clippy": {
        "all": "deny",
        "redundant_clone": "deny",
        "needless_lifetimes": {"level": "allow", "priority": 10},
    }
}
UPSTREAM_DEPS = {
    "engine-core": {"path": "crates/core"},
    "engine-lib": {"path": "crates/lib", "features": ["std"]},
    "serde": {"version": "1", "features": ["derive"]},
    "reqwest": {"version": "0.13", "default-features": False, "features": ["json", "stream"]},
    "toml_edit": "0.22",
    "pyo3": {"version": "0.26", "features": ["auto-initialize"]},
}
# 与上游同版本: faithful 镜像必须零告警;version 差异在专门用例里单独构造。
CONSUMER_PACKAGE = dict(UPSTREAM_PACKAGE)


def toml_text(dependencies: dict, lints: dict, package: dict) -> str:
    lines = ["[workspace]", "members = []", "", "[workspace.package]"]
    lines += [f"{key} = {mirror.toml_value(value)}" for key, value in package.items()]
    lines += ["", "[workspace.dependencies]"]
    lines += [f"{mirror.toml_key(name)} = {mirror.toml_value(spec)}" for name, spec in dependencies.items()]
    for table, table_lints in lints.items():
        lines += ["", f"[workspace.lints.{table}]"]
        lines += [f"{mirror.toml_key(key)} = {mirror.toml_value(value)}" for key, value in table_lints.items()]
    return "\n".join(lines) + "\n"


class Fixture:
    """临时「上游 + 下游」目录对:下游把引擎放在 zhuye-agent/ 前缀下。"""

    def __init__(self, base: pathlib.Path) -> None:
        self.base = base
        self.upstream = base / "upstream"
        self.consumer = base / "consumer"
        self.upstream.mkdir()
        (self.upstream / "Cargo.toml").write_text(
            toml_text(UPSTREAM_DEPS, UPSTREAM_LINTS, UPSTREAM_PACKAGE).replace("members = []", 'members = ["crates/*"]')
        )
        for name in ("core", "lib"):
            crate = self.upstream / "crates" / name
            crate.mkdir(parents=True)
            (crate / "Cargo.toml").write_text(
                f'[package]\nname = "engine-{name}"\nversion.workspace = true\nedition.workspace = true\nlicense.workspace = true\n'
            )
        self.consumer.mkdir()
        engine = self.consumer / "zhuye-agent" / "crates"
        engine.mkdir(parents=True)
        for name in ("core", "lib"):
            (engine / name).mkdir()
            (engine / name / "Cargo.toml").write_text(f'[package]\nname = "engine-{name}"\nversion = "0.1.0"\n')

    def write_consumer(self, dependencies: dict, lints: dict | None = None, package: dict | None = None) -> None:
        (self.consumer / "Cargo.toml").write_text(toml_text(dependencies, UPSTREAM_LINTS if lints is None else lints, CONSUMER_PACKAGE if package is None else package))

    def check(self, **overrides) -> tuple[list[str], list[str]]:
        arguments = dict(
            upstream_root=self.upstream,
            consumer_root=self.consumer,
            upstream=mirror.load_manifest(self.upstream / "Cargo.toml"),
            consumer=mirror.load_manifest(self.consumer / "Cargo.toml"),
            prefix="zhuye-agent/",
            exclude={"pyo3"},
            allow_extra=set(),
            strict_extra=False,
            require_version=False,
            allow_path_features=set(),
        )
        arguments.update(overrides)
        return mirror.check_mirror(**arguments)


def mirrored_dependencies() -> dict:
    return {
        "engine-core": {"path": "zhuye-agent/crates/core"},
        "engine-lib": {"path": "zhuye-agent/crates/lib", "features": ["std"]},
        "serde": {"version": "1", "features": ["derive"]},
        "reqwest": {"version": "0.13", "default-features": False, "features": ["json", "stream"]},
        "toml_edit": "0.22",
    }


class ExportGuards(unittest.TestCase):
    def test_export_round_trips_through_toml_with_prefix_rewrite(self) -> None:
        upstream = mirror.load_manifest(ROOT / "Cargo.toml")
        exported = tomllib.loads(mirror.render_mirror(upstream, "zhuye-agent/", {"pyo3"}))
        expected = {k: v for k, v in upstream["workspace"]["dependencies"].items() if k != "pyo3"}
        workspace = exported["workspace"]
        self.assertEqual(set(workspace["dependencies"]), set(expected))
        for name, spec in expected.items():
            if isinstance(spec, dict) and "path" in spec:
                self.assertEqual(workspace["dependencies"][name]["path"], "zhuye-agent/" + spec["path"])
                self.assertEqual(
                    {k: v for k, v in workspace["dependencies"][name].items() if k != "path"},
                    {k: v for k, v in spec.items() if k != "path"},
                    name,
                )
            else:
                self.assertEqual(workspace["dependencies"][name], spec, name)
        self.assertEqual(workspace["lints"], upstream["workspace"]["lints"])

    def test_every_exported_path_exists_and_matches_its_package(self) -> None:
        upstream = mirror.load_manifest(ROOT / "Cargo.toml")
        for name, spec in upstream["workspace"]["dependencies"].items():
            if isinstance(spec, dict) and "path" in spec:
                manifest = ROOT / spec["path"] / "Cargo.toml"
                self.assertTrue(manifest.is_file(), f"{name} 的 path 不存在:{spec['path']}")
                self.assertEqual(
                    tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["name"], spec.get("package", name), name
                )

    def test_upstream_manifest_is_self_consistent(self) -> None:
        """上游根对照自身(前缀为空)必须零错误零告警——真实数据上的最小冒烟。"""
        upstream = mirror.load_manifest(ROOT / "Cargo.toml")
        errors, warnings = mirror.check_mirror(
            ROOT, ROOT, upstream, upstream, "", set(), set(), False, False, set()
        )
        self.assertEqual((errors, warnings), ([], []))
        inherited = mirror.inherited_package_fields(ROOT, upstream)
        self.assertEqual(
            set(inherited), {"version", "edition", "license", "rust-version", "repository"}
        )
        self.assertEqual(inherited["edition"], "2024")


class CheckGuards(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.fixture = Fixture(pathlib.Path(self._tmp.name))

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_faithful_mirror_passes_silently(self) -> None:
        self.fixture.write_consumer(mirrored_dependencies())
        self.assertEqual(self.fixture.check(), ([], []))

    def test_missing_dependency_is_an_error_with_fix_hint(self) -> None:
        dependencies = mirrored_dependencies()
        del dependencies["serde"]
        self.fixture.write_consumer(dependencies)
        errors, _ = self.fixture.check()
        self.assertEqual(len(errors), 1)
        self.assertIn("缺少上游 workspace 依赖镜像:serde", errors[0])
        self.assertIn('version = "1"', errors[0], "报错必须给出可直接粘贴的修复片段")

    def test_external_version_drift_and_missing_features_are_errors(self) -> None:
        dependencies = mirrored_dependencies()
        dependencies["toml_edit"] = "0.21"
        dependencies["reqwest"]["features"] = ["json"]
        self.fixture.write_consumer(dependencies)
        errors, _ = self.fixture.check()
        self.assertTrue(any("toml_edit" in error and "漂移" in error for error in errors), errors)
        self.assertTrue(any("reqwest" in error and "缺少上游声明的 features" in error for error in errors), errors)

    def test_extra_features_on_external_dependency_only_warns(self) -> None:
        dependencies = mirrored_dependencies()
        dependencies["reqwest"]["features"] = ["json", "stream", "http2"]
        self.fixture.write_consumer(dependencies)
        errors, warnings = self.fixture.check()
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1)
        self.assertIn("reqwest + ['http2']", warnings[0])

    def test_path_dependency_prefix_and_feature_rules(self) -> None:
        dependencies = mirrored_dependencies()
        dependencies["engine-core"]["path"] = "vendor/core"
        dependencies["engine-lib"]["features"] = ["std", "experimental"]
        self.fixture.write_consumer(dependencies)
        errors, _ = self.fixture.check()
        self.assertTrue(any("engine-core" in error and "path = 'zhuye-agent/crates/core'" in error for error in errors), errors)
        self.assertTrue(any("engine-lib" in error and "experimental" in error for error in errors), errors)
        errors, warnings = self.fixture.check(allow_path_features={"experimental"})
        self.assertEqual([e for e in errors if "engine-lib" in e], [])
        self.assertTrue(any("engine-lib + ['experimental']" in warning for warning in warnings), warnings)
        # 缺上游声明的 feature 仍是错误,白名单只放行「追加」。
        dependencies["engine-lib"]["features"] = []
        dependencies["engine-core"]["path"] = "zhuye-agent/crates/core"
        self.fixture.write_consumer(dependencies)
        self.assertTrue(any("engine-lib" in e for e in self.fixture.check(allow_path_features={"experimental"})[0]))

    def test_alias_dependencies_must_point_at_real_members(self) -> None:
        dependencies = mirrored_dependencies() | {
            "zhuye-engine-core": {"path": "zhuye-agent/crates/core", "package": "engine-core"},
            "engine-lib-alias": {"path": "zhuye-agent/crates/not-there", "package": "engine-lib"},
        }
        self.fixture.write_consumer(dependencies)
        errors, _ = self.fixture.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("不指向上游 workspace 成员", errors[0])
        # 省略 package 时键名必须等于成员真实包名:engine-lib-2 ≠ engine-lib。
        dependencies = mirrored_dependencies() | {"engine-lib-2": {"path": "zhuye-agent/crates/lib"}}
        self.fixture.write_consumer(dependencies)
        errors, _ = self.fixture.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("package 字段不一致", errors[0])
        dependencies["zhuye-lib"] = {"path": "zhuye-agent/crates/lib", "package": "engine-core"}
        self.fixture.write_consumer(dependencies)
        self.assertEqual(len(self.fixture.check()[0]), 2)

    def test_consumer_only_declarations(self) -> None:
        dependencies = mirrored_dependencies() | {
            "desktop-shell": {"path": "crates/desktop-shell"},
            "ratatui": "0.29",
        }
        self.fixture.write_consumer(dependencies)
        errors, warnings = self.fixture.check()
        self.assertEqual(errors, [], "本地 crate 与未加严的独有外部依赖不得报错")
        self.assertEqual(len(warnings), 1)
        self.assertIn("ratatui", warnings[0])
        self.assertEqual(self.fixture.check(allow_extra={"ratatui"})[1], [])
        self.assertEqual(len(self.fixture.check(strict_extra=True)[0]), 1)

    def test_lint_table_keys_and_levels_must_match(self) -> None:
        lints = {"clippy": {"all": "deny", "redundant_clone": "warn", "needless_lifetimes": {"level": "allow", "priority": 10}}}
        self.fixture.write_consumer(mirrored_dependencies(), lints=lints)
        errors, _ = self.fixture.check()
        self.assertTrue(any("redundant_clone" in error and "级别漂移" in error for error in errors), errors)
        self.fixture.write_consumer(mirrored_dependencies(), lints={})
        self.assertTrue(any("缺少 [workspace.lints.clippy]" in error for error in self.fixture.check()[0]))
        downstream_only = {"clippy": UPSTREAM_LINTS["clippy"] | {"unwrap_used": "deny"}, "rust": {"unsafe_code": "forbid"}}
        self.fixture.write_consumer(mirrored_dependencies(), lints=downstream_only)
        self.assertEqual(self.fixture.check()[0], [], "下游追加自己的 lint 不算漂移")

    def test_inherited_package_fields(self) -> None:
        package = CONSUMER_PACKAGE | {"edition": "2021"}
        self.fixture.write_consumer(mirrored_dependencies(), package=package)
        self.assertTrue(any("edition 不一致" in error for error in self.fixture.check()[0]))
        package = {k: v for k, v in CONSUMER_PACKAGE.items() if k != "license"}
        self.fixture.write_consumer(mirrored_dependencies(), package=package)
        self.assertTrue(any("缺少引擎 crate 继承的 `license`" in error for error in self.fixture.check()[0]))
        self.fixture.write_consumer(mirrored_dependencies(), package=CONSUMER_PACKAGE | {"version": "0.1.5"})
        errors, warnings = self.fixture.check()
        self.assertEqual(errors, [], "version 差异默认只告警")
        self.assertTrue(any("version 不一致" in warning and "下游版本号编译" in warning for warning in warnings), warnings)
        self.assertTrue(any("version 不一致" in error for error in self.fixture.check(require_version=True)[0]))


class CliGuards(unittest.TestCase):
    def test_exit_codes(self) -> None:
        self.assertEqual(subprocess.run([sys.executable, str(SCRIPT)], capture_output=True, text=True).returncode, 0)
        with tempfile.TemporaryDirectory() as tmp:
            manifest = pathlib.Path(tmp) / "Cargo.toml"
            manifest.write_text('[workspace]\nmembers = []\n[workspace.dependencies]\nserde = "1"\n', encoding="utf-8")
            failed = subprocess.run([sys.executable, str(SCRIPT), "--check", str(manifest)], capture_output=True, text=True)
            self.assertEqual(failed.returncode, 1)
            self.assertIn("缺少上游 workspace 依赖镜像", failed.stderr)
        missing = subprocess.run([sys.executable, str(SCRIPT), "--check", "/nonexistent/Cargo.toml"], capture_output=True, text=True)
        self.assertEqual(missing.returncode, 2)


if __name__ == "__main__":
    unittest.main()
