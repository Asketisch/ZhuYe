"""跨平台源码扫描 L2 守卫（防 Unix 专属假设泄漏到通用路径）。

沉淀背景（来自 LESSONS.md / docs/code-standards.md 三振晋升）：
- 9d7def3 / 95307a8 / f7b4861 / 3d52376 / 4994c67 / bb11837：
  未经 `#[cfg(unix)]` / `#[cfg(windows)]` 门控硬编码 `Command::new("sh")`、
  `current_dir("/tmp")` 或绕开共享跨平台封装，导致 Windows CI 连续报红。
"""

from __future__ import annotations

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
CRATES_DIR = ROOT / "crates"

# 至少应扫描到的 Rust 源文件数（Sanity Floor，防止路径规则漂移导致静默扫空）。
MIN_RS_FILES = 200

# 匹配 `Command::new("sh")` / `Command::new("/bin/sh")`（兼容 std/tokio 前缀）。
RAW_SH_CMD_RE = re.compile(
    r'(?:std::process::|tokio::process::)?Command::new\(\s*"(?:/bin/)?sh"\s*\)'
)

# 匹配将 `/tmp` 硬编码用于真实进程工作目录或文件系统调用。
RAW_TMP_OS_RE = re.compile(
    r'(?:\.current_dir\(\s*(?:Path::new\(\s*)?"/tmp[^"]*"\s*\)?|'
    r'(?:std::fs|tokio::fs)::[a-z_]+\(\s*"/tmp[^"]*")'
)

# 模块文件级别自带平台门控（由父模块 `#[cfg(target_os = "linux")]` 引入）。
PLATFORM_SCOPED_MODULES = {
    "crates/resources/sandbox/src/network_filter.rs",
}

BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.S)
LINE_COMMENT_RE = re.compile(r"//[^\n]*")
PLATFORM_CFG_RE = re.compile(
    r"#\[cfg\([^]]*(?:\bunix\b|\bwindows\b|not\(\s*windows\s*\)|target_os\s*=)"
)


def _strip_comments(text: str) -> str:
    """保留换行符剥除注释，保证行号与原文对齐。"""
    text = BLOCK_COMMENT_RE.sub(lambda m: "\n" * m.group(0).count("\n"), text)
    return LINE_COMMENT_RE.sub("", text)


def _cfg_scope_is_windows(lines: list[str], target_idx: int) -> bool:
    """判定 target_idx 是否位于 #[cfg(...)] 的 windows 分支内。

    与 _has_platform_cfg_scope 的区别:方向正确 —— unix 分支内的
    rustix/libc 引用不是 windows 缺边(它们在 unix 构建可见)。
    向上回溯包裹块,取最近的外层 cfg:
    - 含 ``windows`` 且非 ``not(windows)`` → True;
    - 含 ``unix`` 或 ``not(windows)`` → False;
    - 无 cfg 包裹 → False(不在 windows 块内)。
    """
    brace_depth = 0
    for idx in range(target_idx, -1, -1):
        line = lines[idx]
        for ch in reversed(line):
            if ch == "}":
                brace_depth += 1
            elif ch == "{":
                brace_depth -= 1
                if brace_depth < 0:
                    attr_window = "\n".join(lines[max(0, idx - 6): idx + 1])
                    m = PLATFORM_CFG_RE.search(attr_window)
                    if m:
                        seg = m.group(0)
                        if "not(windows)" in seg or "unix" in seg:
                            return False
                        return "windows" in seg
                    brace_depth = 0
        if brace_depth == 0 and idx >= target_idx - 12:
            m = PLATFORM_CFG_RE.search(line)
            if m:
                seg = m.group(0)
                if "not(windows)" in seg or "unix" in seg:
                    return False
                return "windows" in seg
    return False


def _has_platform_cfg_scope(lines: list[str], target_idx: int) -> bool:
    """向上回溯大括号作用域，判断目标行是否位于平台 `#[cfg(...)]` 块或模块内。"""
    brace_depth = 0
    for idx in range(target_idx, -1, -1):
        line = lines[idx]
        # 跳过包含 target_idx 本行右括号之前的片段，向上累计未闭合 `{`。
        for ch in reversed(line):
            if ch == "}":
                brace_depth += 1
            elif ch == "{":
                brace_depth -= 1
                if brace_depth < 0:
                    # 找到包裹当前块的外层 `{`：检查本行及紧邻属性行是否带 #[cfg(...)]。
                    attr_window = "\n".join(lines[max(0, idx - 6) : idx + 1])
                    if PLATFORM_CFG_RE.search(attr_window):
                        return True
                    brace_depth = 0
        # 若紧邻上方就是函数/项级 #[cfg(...)] 属性（同层还未出项头）。
        if brace_depth == 0 and idx >= target_idx - 12:
            if PLATFORM_CFG_RE.search(line):
                return True
    return False


class CrossPlatformGuardsTest(unittest.TestCase):
    """静态扫描 crates/ 下违背跨平台约束的硬编码模式与关键封装锚点。"""

    def test_no_unguarded_sh_command_or_tmp_os_paths(self) -> None:
        rs_files = sorted(CRATES_DIR.rglob("*.rs"))
        self.assertGreaterEqual(
            len(rs_files),
            MIN_RS_FILES,
            f"Sanity floor failed: scanned {len(rs_files)} < {MIN_RS_FILES} Rust files",
        )

        sh_violations: list[str] = []
        tmp_violations: list[str] = []

        for path in rs_files:
            rel = path.relative_to(ROOT).as_posix()
            if rel in PLATFORM_SCOPED_MODULES:
                continue
            stripped = _strip_comments(path.read_text(encoding="utf-8", errors="replace"))
            lines = stripped.splitlines()
            for idx, line in enumerate(lines):
                if RAW_SH_CMD_RE.search(line) and not _has_platform_cfg_scope(lines, idx):
                    sh_violations.append(f"{rel}:{idx + 1}: {line.strip()}")
                if RAW_TMP_OS_RE.search(line) and not _has_platform_cfg_scope(lines, idx):
                    tmp_violations.append(f"{rel}:{idx + 1}: {line.strip()}")

        self.assertEqual(
            sh_violations,
            [],
            "发现未受平台 #[cfg(...)] 门控的 Command::new(\"sh\"): "
            + "; ".join(sh_violations),
        )
        self.assertEqual(
            tmp_violations,
            [],
            "发现未受平台 #[cfg(...)] 门控的 /tmp OS/进程调用: "
            + "; ".join(tmp_violations),
        )

    def test_windows_gated_crate_refs_have_dep_edges(self) -> None:
        """#[cfg(windows)] 块内引用的外部 crate 必须在 Cargo.toml 有依赖边。

        修复原因(2026-12-14,run 49243086420):0b4f36d 依赖裁剪删掉
        shell 的 tracing 边,但 lib.rs 仅在 #[cfg(windows)] 的 Job
        Object 块内用 tracing::warn! —— Unix/macOS 构建不可见,
        跨平台 job 又不含 shell,直到 release windows 腿才爆 E0433。
        本守卫在无 Windows 机器上静态拦截同类漏边:扫每个 crate 的
        cfg(windows) 块内 ``<name>::`` 前缀,与其 Cargo.toml 的
        依赖名集合比对(workspace 依赖虚名以 key 为准)。
        """
        import tomllib

        known_prefixes = {
            "std", "core", "alloc", "self", "crate", "super",
            # 限定路径中间段(io::Error / fs::read 等)与属性内的伪路径
            # (clippy::)、类型片段(u32::try_from 等)都不是 crate 根。
            "io", "fs", "os", "path", "process", "net", "mem", "str",
            "slice", "vec", "option", "result", "marker", "cmp",
            "clippy", "rustfmt", "u8", "u16", "u32", "u64", "u128", "usize",
            "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
            "bool", "char", "str", "never",
            # 方法名/链式调用词形(.collect() / .watch() 等)与模块内
            # 相对路径段(platform::imp、helpers::)不是外部 crate 根。
            "collect", "watch", "imp", "helpers", "platform",
            "os_sandbox", "path_guard",
        }
        # 包名 → lib 名映射(全 workspace):依赖以包名书写(shell 的
        # windows-sys / core),源码以 lib 名引用(zhuye_core)。
        # 含 std/tokio::fs 等限定路径的根段则在行内跳过(见下)。
        pkg_to_lib: dict[str, str] = {}
        for any_toml in CRATES_DIR.rglob("Cargo.toml"):
            try:
                any_data = tomllib.loads(any_toml.read_text(encoding="utf-8"))
            except Exception:
                continue
            pkg = any_data.get("package", {}).get("name", "")
            lib = any_data.get("lib", {}).get("name", "")
            if pkg and lib:
                pkg_to_lib[pkg.replace("-", "_")] = lib.replace("-", "_")
        violations: list[str] = []

        for toml_path in sorted(CRATES_DIR.rglob("Cargo.toml")):
            crate_dir = toml_path.parent
            src_dir = crate_dir / "src"
            if not src_dir.exists():
                continue
            try:
                data = tomllib.loads(toml_path.read_text(encoding="utf-8"))
            except Exception:
                continue
            declared: set[str] = set()
            for section in (
                data.get("dependencies", {}),
                data.get("dev-dependencies", {}),
                data.get("build-dependencies", {}),
            ):
                declared |= {k.replace("-", "_") for k in section}
            # 依赖 key 是包名;源码引用 lib 名 —— 两边都入集。
            declared |= {pkg_to_lib.get(k, k) for k in list(declared)}
            for target_key, target_val in data.get("target", {}).items():
                if "windows" not in target_key:
                    continue
                for sub in ("dependencies", "dev-dependencies", "build-dependencies"):
                    declared |= {k.replace("-", "_") for k in target_val.get(sub, {})}
            # 本 crate 的 lib 名([[lib]] name 或包名)不是外部引用
            lib_name = (
                data.get("lib", {}).get("name")
                or data.get("package", {}).get("name", "")
            ).replace("-", "_")
            if lib_name:
                declared.add(lib_name)

            for rs_path in sorted(src_dir.rglob("*.rs")):
                rel = rs_path.relative_to(ROOT).as_posix()
                stripped = _strip_comments(
                    rs_path.read_text(encoding="utf-8", errors="replace")
                )
                lines = stripped.splitlines()
                for idx, line in enumerate(lines):
                    if not _cfg_scope_is_windows(lines, idx):
                        continue
                    # 只看裸 crate 根引用(x::),跳过限定路径(std::/tokio:: 的
                    # 后续段、a::b::c 的中间段):行首或非标识符字符后的首段才算根。
                    # 跳过属性行(#[allow(clippy::...)])与限定路径续段:
                    # 命中点前若紧邻 ``::`` 或行内更早出现 ``ident::`` 链,
                    # 则该段是路径中间段而非 crate 根(std::fs 的 fs)。
                    for m in re.finditer(r"(?<![A-Za-z0-9_:])([a-z_][a-z0-9_]*)::", line):
                        name = m.group(1)
                        if name in known_prefixes or name in declared:
                            continue
                        prefix = line[: m.start(1)]
                        if prefix.rstrip().endswith("#[") or "allow(" in prefix or "deny(" in prefix or "warn(" in prefix:
                            continue
                        if re.search(r"[A-Za-z0-9_]+::$", prefix):
                            continue
                        if prefix.rstrip().endswith("."):
                            continue
                        violations.append(
                            f"{rel}:{idx + 1}: cfg(windows) 块内引用 crate "
                            f"{name} 但 Cargo.toml 无依赖边: {line.strip()[:100]}"
                        )
        self.assertEqual(
            violations,
            [],
            "windows 门控 crate 引用缺依赖边: " + "; ".join(violations),
        )

    def test_cross_platform_wrappers_remain_intact(self) -> None:
        # hooks shell 封装保留 Windows %ComSpec% 回退
        hooks_shell = (ROOT / "crates/abilities/hooks/src/shell.rs").read_text(encoding="utf-8")
        self.assertIn("build_shell_command", hooks_shell)
        self.assertIn("ComSpec", hooks_shell)

        # verification hook 复用 build_shell_command，不退回裸 Command::new("sh")
        verif = (ROOT / "crates/abilities/hooks/src/builtins/verification.rs").read_text(
            encoding="utf-8"
        )
        self.assertIn("crate::shell::build_shell_command", verif)

        # shell server 保留 build_shell_argv_for + ComSpec 回退
        shell_srv = (
            ROOT / "crates/integrations/shell/src/bin/zhuye-shell-server.rs"
        ).read_text(encoding="utf-8")
        self.assertIn("build_shell_argv_for", shell_srv)
        self.assertIn("ComSpec", shell_srv)

        # bash 测试保留 tmp_ws() 跨平台临时目录助手
        bash_rs = (
            ROOT / "crates/abilities/tools/src/builtins/exec/bash.rs"
        ).read_text(encoding="utf-8")
        self.assertIn("fn tmp_ws()", bash_rs)
        self.assertIn("std::env::temp_dir()", bash_rs)

        # goal verifier 保留 Windows %ComSpec% 回退封装
        goal_verifier = (ROOT / "crates/orchestration/goal/src/verifier.rs").read_text(
            encoding="utf-8"
        )
        self.assertIn(
            "build_verify_shell_command",
            goal_verifier,
            "goal/src/verifier.rs 缺少跨平台命令构造封装",
        )
        self.assertIn(
            "ComSpec",
            goal_verifier,
            "goal/src/verifier.rs 缺少 Windows %ComSpec% 回退逻辑",
        )


if __name__ == "__main__":
    unittest.main()
