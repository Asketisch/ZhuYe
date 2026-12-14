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
