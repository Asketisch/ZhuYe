"""顺序全量测试编排脚本与门禁同步的 L2 守卫测试。"""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts" / "release"
WORKFLOWS_DIR = ROOT / ".github" / "workflows"


def _bash() -> str:
    """优先使用宿主 /bin/bash，校验 macOS Bash 3.2 兼容性。"""
    return "/bin/bash" if Path("/bin/bash").is_file() else "bash"


class VerifyScriptsTest(unittest.TestCase):
    """覆盖 verify_all.sh / workflow.sh / release_preflight.sh / docker_ci.sh 的语法与契约。"""

    def test_全部测试工作台脚本通过_bash_语法检查(self) -> None:
        bash = _bash()
        for rel in (
            "scripts/release/verify_all.sh",
            "scripts/release/workflow.sh",
            "scripts/release/release_preflight.sh",
            "scripts/release/docker_ci.sh",
        ):
            proc = subprocess.run(
                [bash, "-n", str(ROOT / rel)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, f"{rel} 语法错误:\n{proc.stderr}")

    def test_verify_all_阶段列表与_dry_run_按序覆盖且无副作用(self) -> None:
        bash = _bash()
        verify = str(SCRIPTS_DIR / "verify_all.sh")

        lst = subprocess.run(
            [bash, verify, "--list"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(lst.returncode, 0, lst.stderr)
        expected_stages = [
            "static",
            "host-rust",
            "host-e2e",
            "macos-pkg",
            "linux-x64",
            "windows-xwin",
            "linux-arm64",
            "nightly",
            "artifacts-verify",
        ]
        last_pos = -1
        for sid in expected_stages:
            pos = lst.stdout.find(sid)
            self.assertGreater(pos, last_pos, f"--list 输出顺序异常或缺失 {sid}:\n{lst.stdout}")
            last_pos = pos

        verify_logs_root = ROOT / "target" / "verify-all"
        before_dirs = set(verify_logs_root.iterdir()) if verify_logs_root.is_dir() else set()

        dry = subprocess.run(
            [bash, verify, "--dry-run"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        self.assertIn("Dry-run 预览完成", dry.stdout)
        self.assertIn("linux-x64", dry.stdout)
        self.assertIn("windows-xwin", dry.stdout)
        self.assertIn("未传 --with-linux-arm64", dry.stdout)

        after_dirs = set(verify_logs_root.iterdir()) if verify_logs_root.is_dir() else set()
        self.assertEqual(before_dirs, after_dirs, "--dry-run 不得创建日志目录")

        dry_arm = subprocess.run(
            [bash, verify, "--dry-run", "--with-linux-arm64", "--ci-only"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(dry_arm.returncode, 0, dry_arm.stderr)
        self.assertIn("--ci-only", dry_arm.stdout)
        self.assertIn("Docker Linux ARM64 全量门禁", dry_arm.stdout)

        dry_from = subprocess.run(
            [bash, verify, "--dry-run", "--from", "5"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(dry_from.returncode, 0, dry_from.stderr)
        self.assertIn("跳过 (--from=linux-x64)", dry_from.stdout)

    def test_verify_all_非法参数与阶段名_fail_closed(self) -> None:
        bash = _bash()
        verify = str(SCRIPTS_DIR / "verify_all.sh")
        bad_cases = [
            ["--unknown-flag"],
            ["--from", "not-a-stage"],
            ["--from", ""],
            ["--only", "static,bogus"],
            ["--skip", "unknown-stage"],
            ["--skip", ""],
            ["--from", "static", "--only", "host-rust"],
            ["--only", ""],
        ]
        for args in bad_cases:
            with self.subTest(args=args):
                proc = subprocess.run(
                    [bash, verify, *args],
                    cwd=str(ROOT),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(proc.returncode, 0, f"应拒绝非法参数 {args}")

    def test_workflow_移除发版打标与远端触发并保持菜单可用(self) -> None:
        bash = _bash()
        wf_path = SCRIPTS_DIR / "workflow.sh"
        wf_text = wf_path.read_text(encoding="utf-8")

        self.assertIn("verify_all.sh", wf_text)
        self.assertNotIn("ci_dispatch.sh", wf_text)
        self.assertNotIn('"$ROOT/scripts/release/create_tag.sh"', wf_text)

        quit_proc = subprocess.run(
            [bash, str(wf_path)],
            cwd=str(ROOT),
            input="q\n",
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(quit_proc.returncode, 0, quit_proc.stderr)
        self.assertIn("verify_all.sh", quit_proc.stdout)

        bad_choice = subprocess.run(
            [bash, str(wf_path), "--once"],
            cwd=str(ROOT),
            input="99\n",
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(bad_choice.returncode, 0)

        all_dry = subprocess.run(
            [bash, str(wf_path), "--all", "--dry-run", "--only", "static"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(all_dry.returncode, 0, all_dry.stderr)
        self.assertIn("static", all_dry.stdout)

        # 直选式菜单: 仅输入单编号 7（Dry-run 预览）无需任何额外参数确认即可跑完退出 0。
        single_pick = subprocess.run(
            [bash, str(wf_path), "--once"],
            cwd=str(ROOT),
            input="7\n",
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(single_pick.returncode, 0, single_pick.stderr)
        self.assertIn("Dry-run 预览完成", single_pick.stdout)

    def test_preflight_与_docker_ci_同步覆盖_docs_gate_与_runner_tests(self) -> None:
        """Twin Guard：防止新增 docs-gate 脚本或 runner-tests 模块后本地预检漏跑。"""
        docs_gate = (WORKFLOWS_DIR / "docs-gate.yml").read_text(encoding="utf-8")
        ci_yml = (WORKFLOWS_DIR / "ci.yml").read_text(encoding="utf-8")

        preflight = (SCRIPTS_DIR / "release_preflight.sh").read_text(encoding="utf-8")
        docker_ci = (SCRIPTS_DIR / "docker_ci.sh").read_text(encoding="utf-8")

        # 1) docs-gate.yml 中全部脚本与测试模块必须在 release_preflight.sh 与 docker_ci.sh 出现。
        required_docs_tokens = re.findall(r"scripts/[A-Za-z0-9_./-]+\.(?:py|sh)", docs_gate)
        required_docs_tokens += re.findall(r"tests/[A-Za-z0-9_.-]+\.py", docs_gate)
        required_docs_tokens += re.findall(r"tests\.[A-Za-z0-9_.]+", docs_gate)
        self.assertGreaterEqual(len(required_docs_tokens), 7)

        for tok in required_docs_tokens:
            with self.subTest(docs_gate_token=tok):
                self.assertIn(tok, preflight, f"release_preflight.sh 缺少 docs-gate 项: {tok}")
                self.assertIn(tok, docker_ci, f"docker_ci.sh 缺少 docs-gate 项: {tok}")

        # 2) ci.yml runner-tests 全部测试模块必须在 release_preflight.sh 与 docker_ci.sh 出现
        # （不含测试文件自身外的外部测试跳过）。
        runner_line = next(
            (ln for ln in ci_yml.splitlines() if "python -m unittest" in ln),
            "",
        )
        self.assertTrue(runner_line, "ci.yml 未找到 runner-tests unittest 行")
        runner_modules = re.findall(r"tests\.[A-Za-z0-9_.]+", runner_line)
        self.assertGreaterEqual(len(runner_modules), 10)
        for mod in runner_modules:
            with self.subTest(runner_module=mod):
                self.assertIn(mod, preflight, f"release_preflight.sh 缺少 runner-tests 模块: {mod}")
                self.assertIn(mod, docker_ci, f"docker_ci.sh 缺少 runner-tests 模块: {mod}")

    def test_docker_ci_防止_ensure_up_吞掉_stdin_假绿(self) -> None:
        """L2 守卫：ensure_up 必须对 compose 重定向 </dev/null，exec_in_repo_stdin 必须先读入并校验非空。"""
        docker_ci = (SCRIPTS_DIR / "docker_ci.sh").read_text(encoding="utf-8")
        ensure_block = docker_ci.split("ensure_up()", 1)[1].split("\n}\n", 1)[0]
        self.assertIn("</dev/null", ensure_block)
        stdin_block = docker_ci.split("exec_in_repo_stdin()", 1)[1].split("\n}\n", 1)[0]
        self.assertIn("script_body=", stdin_block)
        self.assertLess(stdin_block.index("$(cat)"), stdin_block.index('ensure_up "$arch"'))

    def test_verify_all_支持_keep_going_且_docker_ci_分步非假绿限并发(self) -> None:
        """校验 --keep-going 预览与 docker_ci release 并发上限及分步汇总非零返回。"""
        bash = _bash()
        verify = str(SCRIPTS_DIR / "verify_all.sh")
        dry_kg = subprocess.run(
            [bash, verify, "--dry-run", "--keep-going", "--only", "static,windows-xwin"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(dry_kg.returncode, 0, dry_kg.stderr)
        self.assertIn("Keep-Going: true", dry_kg.stdout)

        docker_ci = (SCRIPTS_DIR / "docker_ci.sh").read_text(encoding="utf-8")
        self.assertIn("ZHUYE_DOCKER_RELEASE_JOBS", docker_ci)
        self.assertIn("run_linux_step", docker_ci)
        self.assertIn('exit "$LINUX_RC"', docker_ci)
        self.assertIn("run_linux_pkg()", docker_ci)


if __name__ == "__main__":
    unittest.main()
