"""GitHub Actions 工作流源码守卫（L2）。

沉淀背景（docs/LESSONS.md「构建、CI 与测试探针同步」，Seen 2×）：
- dc8c38b（2026-12-12）：nightly 下载发布基线的 glob 只按前缀匹配，误取独立插件包；
- 2256a31（2026-12-14）：集成测试并入 `tests/it` 后，nightly 过滤器含空格未加引号，
  YAML 解析失败、workflow 零 job 启动（run 49227851185）。

守卫面：
1. 所有 workflow 必须能被 YAML 解析器加载——语法错误在 GitHub 侧表现为零 job 静默跳过；
2. `paths` / `paths-ignore` 的静态前缀必须指向仓库内真实存在的路径；
3. 所有 `cargo … -p <包>` 的包名，以及 `cargo test --test <目标> <过滤器>` 的目标、
   模块与函数前缀，必须解析到真实测试——过滤器匹配零测试时 cargo 退出码为 0，是静默空转；
4. 下载主运行时归档的 `--pattern` 不得同时命中 `zhuye-plugin-*` 插件包。

确定性套件缺必需依赖直接失败、不 skip：本模块依赖 PyYAML（CI 的 runner-tests 一并安装）。
"""

from __future__ import annotations

import fnmatch
import pathlib
import re
import shlex
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOWS_DIR = ROOT / ".github" / "workflows"

# 至少应扫描到的 workflow 文件数（Sanity Floor，防路径规则漂移导致静默扫空）。
MIN_WORKFLOWS = 5

# 带独立取值参数的 cargo 选项：其取值不是测试过滤器，解析时须一并跳过。
CARGO_VALUE_FLAGS = {
    "-p", "--package", "--exclude", "--test", "--bench", "--bin", "--example",
    "--features", "-F", "--target", "--target-dir", "--manifest-path", "--profile",
    "--config", "-Z", "--message-format", "--color", "--jobs", "-j", "--units",
    "-E", "--expr", "--filter", "--log-level", "-v",
}

FN_RE = r"^\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+{prefix}"
CRATE_NAME_RE = re.compile(r'^\s*name\s*=\s*"([^"]+)"', re.M)


def _load_yaml():
    try:
        import yaml  # type: ignore[import-not-found]
    except ImportError as exc:  # pragma: no cover - 环境缺依赖时才触发
        raise AssertionError(
            "工作流守卫需要 PyYAML：请执行 `pip install pyyaml`（CI 的 runner-tests 一并安装）"
        ) from exc
    return yaml


def load_workflows() -> dict[str, object]:
    """解析全部 workflow；任一文件语法错误即抛出，带上文件名便于定位。"""
    yaml = _load_yaml()
    loaded: dict[str, object] = {}
    for path in sorted(WORKFLOWS_DIR.glob("*.yml")):
        try:
            loaded[path.name] = yaml.safe_load(path.read_text(encoding="utf-8"))
        except Exception as exc:  # yaml.YAMLError 的子类繁多，统一带上文件名重抛
            raise AssertionError(f"{path.name} 不是合法 YAML：{exc}") from exc
    return loaded


def workspace_packages() -> dict[str, pathlib.Path]:
    """包名 → 包目录（从根 Cargo.toml 的 `members` 解析；目录名按约定即包名，此处以清单为准）。"""
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    block = re.search(r"^members\s*=\s*\[(.*?)^\]", text, re.M | re.S)
    if not block:
        raise AssertionError("未能从根 Cargo.toml 解析 workspace.members")
    packages: dict[str, pathlib.Path] = {}
    for member in re.findall(r'"([^"]+)"', block.group(1)):
        for crate_dir in sorted(ROOT.glob(member)):
            manifest = crate_dir / "Cargo.toml"
            if not manifest.is_file():
                continue
            package_section = manifest.read_text(encoding="utf-8").split("[package]", 1)[-1]
            match = CRATE_NAME_RE.search(package_section)
            if match:
                packages[match.group(1)] = crate_dir
    return packages


def test_target_root(crate_dir: pathlib.Path, target: str) -> pathlib.Path | None:
    """定位集成测试目标的根源码文件；不存在返回 None。"""
    for candidate in (crate_dir / "tests" / f"{target}.rs", crate_dir / "tests" / target / "main.rs"):
        if candidate.is_file():
            return candidate
    manifest = (crate_dir / "Cargo.toml").read_text(encoding="utf-8")
    for section in re.split(r"^\[\[test\]\]\s*$", manifest, flags=re.M)[1:]:
        if re.search(rf'^\s*name\s*=\s*"{re.escape(target)}"', section, re.M):
            path = re.search(r'^\s*path\s*=\s*"([^"]+)"', section, re.M)
            if path and (crate_dir / path.group(1)).is_file():
                return crate_dir / path.group(1)
    return None


def resolve_module_file(current: pathlib.Path, module: str) -> pathlib.Path | None:
    """按 Rust 2018 模块规则解析 `mod <module>` 的文件；内联模块仍在当前文件。

    crate 根（main.rs / lib.rs）与 mod.rs 的子模块落在同目录；普通 `a.rs` 的
    子模块优先落 `a/` 目录，兼容旧式同目录布局。
    """
    text = current.read_text(encoding="utf-8")
    if re.search(rf"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+{re.escape(module)}\s*\{{", text, re.M):
        return current
    parent = current.parent
    candidates = [parent / f"{module}.rs", parent / module / "mod.rs"]
    if current.name not in ("main.rs", "lib.rs", "mod.rs"):
        stem_dir = parent / current.stem
        candidates = [stem_dir / f"{module}.rs", stem_dir / module / "mod.rs", *candidates]
    return next((candidate for candidate in candidates if candidate.is_file()), None)


def filter_problems(root_file: pathlib.Path, test_filter: str) -> list[str]:
    """校验测试过滤器（`a::b::` 全为模块，`a::b::prefix` 末段为函数前缀）能落到真实测试。"""
    segments = [seg for seg in test_filter.split("::") if seg]
    if not segments:
        return []
    module_segments = segments if test_filter.endswith("::") else segments[:-1]
    fn_prefix = "" if test_filter.endswith("::") else segments[-1]
    current = root_file
    for module in module_segments:
        resolved = resolve_module_file(current, module)
        if resolved is None:
            return [f"过滤器 `{test_filter}` 的模块 `{module}` 在 {current.relative_to(ROOT)} 的模块树中不存在"]
        current = resolved
    if fn_prefix and not re.search(FN_RE.format(prefix=re.escape(fn_prefix)), current.read_text(encoding="utf-8"), re.M):
        return [f"过滤器 `{test_filter}` 在 {current.relative_to(ROOT)} 中匹配不到任何 `fn {fn_prefix}*` 测试"]
    return []


GH_EXPR = "GHEXPR"
GH_EXPR_RE = re.compile(r"\$\{\{.*?\}\}", re.S)


def iter_shell_commands(run_text: str) -> list[str]:
    """把 `run:` 脚本拆成单条命令：GitHub 表达式整体视作一个不透明词元，再拼接
    续行，按换行与 `&&` / `;` / `|` 切分。"""
    joined = GH_EXPR_RE.sub(GH_EXPR, run_text).replace("\\\n", " ")
    commands: list[str] = []
    for line in joined.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        commands.extend(part.strip() for part in re.split(r"&&|;|\|\||\|", line) if part.strip())
    return commands


def cargo_invocations(doc: object) -> list[list[str]]:
    """收集 workflow 中所有 `cargo …` 调用的参数向量（含 heredoc 外的普通步骤）。"""
    found: list[list[str]] = []
    if not isinstance(doc, dict):
        return found
    jobs = doc.get("jobs") or {}
    for job in jobs.values() if isinstance(jobs, dict) else []:
        for step in (job or {}).get("steps") or []:
            run = (step or {}).get("run")
            if not isinstance(run, str):
                continue
            for command in iter_shell_commands(run):
                try:
                    argv = shlex.split(command)
                except ValueError:
                    continue
                # 跳过命令前缀里的 `VAR=value` 环境赋值（如 `ZHUYE_FUZZ_CASES=100 cargo …`）。
                while argv and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*=.*", argv[0]):
                    argv = argv[1:]
                if argv and pathlib.PurePath(argv[0]).name == "cargo":
                    found.append(argv[1:])
    return found


def cargo_problems(argv: list[str], packages: dict[str, pathlib.Path]) -> list[str]:
    """校验一次 `cargo` 调用：包名必须存在；带 `--test` 目标的过滤器必须解析到真实测试。"""
    if not argv:
        return []
    subcommand = argv[0]
    names: list[str] = []
    targets: list[str] = []
    filters: list[str] = []
    passthrough = False
    rest = argv[1:]
    i = 0
    while i < len(rest):
        token = rest[i]
        if token == "--":
            passthrough = True
        elif token in CARGO_VALUE_FLAGS:
            if token in ("-p", "--package"):
                names.append(rest[i + 1])
            elif token == "--test":
                targets.append(rest[i + 1])
            i += 1
        elif token.startswith("-") and not passthrough:
            pass
        elif subcommand == "test" and not token.startswith("-"):
            filters.append(token)
        i += 1
    if "--" in rest:  # `--` 之后的 libtest 选项（如 --exact / --nocapture）不是过滤器
        filters = [f for f in filters if not f.startswith("-")]

    # GitHub 表达式给出的包名在运行期才确定，不做静态核对。
    problems = [
        f"workflow 引用了 workspace 中不存在的包 `{name}`"
        for name in names
        if name != GH_EXPR and name not in packages
    ]
    if subcommand != "test" or not targets:
        return problems
    crate_dirs = [packages[name] for name in names if name in packages] or list(packages.values())
    for target in targets:
        roots = [root for root in (test_target_root(crate_dir, target) for crate_dir in crate_dirs) if root]
        if not roots:
            scope = " / ".join(names) or "整个 workspace"
            problems.append(f"`--test {target}` 在 {scope} 中不存在")
            continue
        # 未指定包时目标可能在多个 crate 同名，只要任一 crate 能解析过滤器即视为有效。
        for test_filter in filters:
            if all(filter_problems(root, test_filter) for root in roots):
                problems.append(filter_problems(roots[0], test_filter)[0])
    return problems


def path_filter_problems(pattern: str) -> list[str]:
    """路径过滤器在首个通配符之前的静态前缀，必须指向仓库内真实存在的路径。

    `docs/**` 核对 `docs/`，`tests/integration/**` 核对 `tests/integration/`
    （测试目录被合并或改名后，残留的过滤器会静默失效）；不含路径分隔符的
    后缀模式（如 `**.md`）不核对。
    """
    static = pattern.lstrip("!").split("*")[0].split("?")[0].split("[")[0].rstrip("/")
    if not static or "/" not in static:
        return []
    if not (ROOT / static).exists():
        return [f"路径过滤器 `{pattern}` 指向仓库中不存在的路径 `{static}/`"]
    return []


def release_pattern_problems(pattern: str, plugin_archives: list[str]) -> list[str]:
    """主运行时归档的下载 pattern 不得同时命中任何插件包归档。"""
    if not pattern.startswith("zhuye-"):
        return []
    hit = [name for name in plugin_archives if fnmatch.fnmatch(name, pattern)]
    if hit:
        return [f"运行时归档 pattern `{pattern}` 会同时命中插件包：{', '.join(hit[:3])}"]
    return []


def plugin_archive_samples() -> list[str]:
    """按插件归档命名 `zhuye-plugin-<name>-<ver>-<triple>.tar.gz` 生成碰撞测试样本。"""
    triples = [
        "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl", "aarch64-unknown-linux-gnu",
        "aarch64-apple-darwin", "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc",
    ]
    samples: list[str] = []
    for manifest in sorted((ROOT / "tests" / "fixtures" / "plugins").glob("*/plugin.toml")):
        match = re.search(r'^\s*name\s*=\s*"([^"]+)"', manifest.read_text(encoding="utf-8"), re.M)
        if match:
            samples.extend(f"zhuye-plugin-{match.group(1)}-0.1.26-{triple}.tar.gz" for triple in triples)
    return samples


def _path_filters(doc: object) -> list[str]:
    triggers = doc.get("on") or doc.get(True) or {} if isinstance(doc, dict) else {}
    # YAML 1.1 把裸 `on` 解析成布尔 True，两种键都兼容。
    if not isinstance(triggers, dict):
        return []
    patterns: list[str] = []
    for trigger in triggers.values():
        if isinstance(trigger, dict):
            for key in ("paths", "paths-ignore"):
                value = trigger.get(key)
                if isinstance(value, str):
                    patterns.append(value)
                elif isinstance(value, list):
                    patterns.extend(str(item) for item in value)
    return patterns


class WorkflowGuards(unittest.TestCase):
    def test_all_workflows_parse_and_have_jobs(self) -> None:
        workflows = load_workflows()
        self.assertGreaterEqual(len(workflows), MIN_WORKFLOWS, "workflow 扫描面不应缩水")
        for name, doc in workflows.items():
            with self.subTest(workflow=name):
                self.assertIsInstance(doc, dict, f"{name} 顶层必须是映射")
                self.assertTrue(isinstance(doc.get("jobs"), dict) and doc["jobs"], f"{name} 缺少 jobs")

    def test_path_filters_reference_existing_roots(self) -> None:
        for name, doc in load_workflows().items():
            for pattern in _path_filters(doc):
                with self.subTest(workflow=name, pattern=pattern):
                    self.assertEqual(path_filter_problems(pattern), [])

    def test_cargo_references_resolve_to_real_packages_and_tests(self) -> None:
        packages = workspace_packages()
        self.assertGreater(len(packages), 10, "workspace 包解析不应为空")
        checked = 0
        for name, doc in load_workflows().items():
            for argv in cargo_invocations(doc):
                checked += 1
                with self.subTest(workflow=name, cargo=" ".join(argv)):
                    self.assertEqual(cargo_problems(argv, packages), [])
        self.assertGreaterEqual(checked, 5, "应至少核对到若干 cargo 调用")

    def test_runtime_release_patterns_exclude_plugin_archives(self) -> None:
        samples = plugin_archive_samples()
        self.assertGreater(len(samples), 0, "插件归档样本不应为空")
        pattern_re = re.compile(r"--pattern\s+('?)([^'\s]+)\1")
        checked = 0
        for name, doc in load_workflows().items():
            jobs = doc.get("jobs") or {}
            for job in jobs.values():
                for step in job.get("steps") or []:
                    run = step.get("run")
                    if not isinstance(run, str) or "gh release download" not in run:
                        continue
                    for _, pattern in pattern_re.findall(run):
                        checked += 1
                        with self.subTest(workflow=name, pattern=pattern):
                            self.assertEqual(release_pattern_problems(pattern, samples), [])
        self.assertGreaterEqual(checked, 1, "应至少核对到一处运行时归档 pattern")

    # ── 守卫自测：违规样本必须被点名（防守卫静默放行）──────────────────

    def test_guard_rejects_historical_unquoted_filter_yaml(self) -> None:
        """2256a31 的故障形态：`::` 后带空格且未加引号的 run 步骤必须是非法 YAML。"""
        yaml = _load_yaml()
        bad = "run: ZHUYE_FUZZ_CASES=100000 cargo test -p protocol --test it a:: b --locked"
        with self.assertRaises(yaml.YAMLError):
            yaml.safe_load(bad)
        self.assertIsInstance(
            yaml.safe_load("run: 'ZHUYE_FUZZ_CASES=100000 cargo test -p protocol --test it a:: b --locked'"),
            dict,
        )

    def test_guard_sees_cargo_behind_env_assignment_prefix(self) -> None:
        doc = {"jobs": {"j": {"steps": [{"run": "ZHUYE_FUZZ_CASES=100000 cargo test -p nope --test it"}]}}}
        self.assertEqual(cargo_invocations(doc), [["test", "-p", "nope", "--test", "it"]])

    def test_guard_flags_stale_package_test_target_and_filter(self) -> None:
        packages = {"task": ROOT / "crates" / "orchestration" / "task"}
        self.assertEqual(
            cargo_problems(["test", "-p", "zhuye-task", "--test", "it"], packages),
            ["workflow 引用了 workspace 中不存在的包 `zhuye-task`"],
        )
        self.assertEqual(
            cargo_problems(["test", "-p", "task", "--test", "integration"], packages),
            ["`--test integration` 在 task 中不存在"],
        )
        stale = cargo_problems(["test", "-p", "task", "--test", "it", "removed_module::"], packages)
        self.assertEqual(len(stale), 1, stale)
        self.assertIn("removed_module", stale[0])

    def test_guard_flags_missing_path_and_overlapping_release_pattern(self) -> None:
        self.assertTrue(path_filter_problems("tests/integration/**"))
        self.assertEqual(path_filter_problems("docs/**"), [])
        self.assertEqual(path_filter_problems("**.md"), [])
        samples = ["zhuye-plugin-kms-0.1.26-x86_64-unknown-linux-gnu.tar.gz"]
        self.assertTrue(release_pattern_problems("zhuye-*x86_64-unknown-linux-gnu.tar.gz", samples))
        self.assertEqual(release_pattern_problems("zhuye-[0-9]*-x86_64-unknown-linux-gnu.tar.gz", samples), [])


if __name__ == "__main__":
    unittest.main()
