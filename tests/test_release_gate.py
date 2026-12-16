"""两段式发版门禁与 pre-push tag 守卫的单元测试。"""

from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts" / "release"
sys.path.insert(0, str(SCRIPTS_DIR))

import check_release_ready  # noqa: E402


class ReleaseGateTest(unittest.TestCase):
    """覆盖 tag 解析、远端工作流判定、本地版本校验与 pre-push 钩子行为。"""

    def test_tag解析覆盖主发版与独立插件并拒绝非法命名(self) -> None:
        main_target = check_release_ready.parse_tag_target("v0.1.27")
        self.assertEqual(main_target.kind, "main")
        self.assertEqual(main_target.version, "0.1.27")
        self.assertEqual(
            [w.workflow_name for w in main_target.workflows],
            ["CI", "docs-gate", "release", "release-sdks"],
        )

        md_target = check_release_ready.parse_tag_target("plugin-memory-distill-v0.2.0")
        self.assertEqual(md_target.plugin, "memory-distill")
        self.assertEqual(
            [w.workflow_name for w in md_target.workflows],
            ["CI", "docs-gate", "Release Plugin memory-distill"],
        )

        kms_target = check_release_ready.parse_tag_target("plugin-kms-v0.1.0")
        self.assertEqual(kms_target.plugin, "kms")
        single_spec = next(
            w for w in kms_target.workflows if w.workflow_name == "Release Single Plugin"
        )
        self.assertEqual(single_spec.required_job_substring, "Build kms (")

        for bad in ("v1", "0.1.27", "plugin-unknown-v0.1.0", "plugin-kms-0.1.0"):
            with self.assertRaises(ValueError, msg=f"应拒绝非法 tag: {bad}"):
                check_release_ready.parse_tag_target(bad)

    def test_远端运行状态判定覆盖取消重跑和单插件隔离(self) -> None:
        target = check_release_ready.parse_tag_target("v0.1.27")

        # 场景1: 全 4 条均已最新 success（含一条更早的 cancelled 记录）
        runs_ok = [
            {
                "databaseId": 10,
                "workflowName": "CI",
                "status": "completed",
                "conclusion": "cancelled",
                "event": "push",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:00:00Z",
                "url": "https://example.com/10",
            },
            {
                "databaseId": 11,
                "workflowName": "CI",
                "status": "completed",
                "conclusion": "success",
                "event": "push",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:05:00Z",
                "url": "https://example.com/11",
            },
            {
                "databaseId": 12,
                "workflowName": "docs-gate",
                "status": "completed",
                "conclusion": "success",
                "event": "push",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:01:00Z",
                "url": "https://example.com/12",
            },
            {
                "databaseId": 13,
                "workflowName": "release",
                "status": "completed",
                "conclusion": "success",
                "event": "workflow_dispatch",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:10:00Z",
                "url": "https://example.com/13",
            },
            {
                "databaseId": 14,
                "workflowName": "release-sdks",
                "status": "completed",
                "conclusion": "success",
                "event": "workflow_dispatch",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:15:00Z",
                "url": "https://example.com/14",
            },
        ]
        ok, statuses = check_release_ready.evaluate_workflow_runs(runs_ok, target.workflows)
        self.assertTrue(ok)
        self.assertTrue(all(s.state == "pass" for s in statuses))

        # 场景2: 较晚的一次 release-sdks 运行失败时，不得因早先成功而放行
        runs_latest_fail = [
            *runs_ok,
            {
                "databaseId": 15,
                "workflowName": "release-sdks",
                "status": "completed",
                "conclusion": "failure",
                "event": "workflow_dispatch",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:20:00Z",
                "url": "https://example.com/15",
            },
        ]
        ok_fail, statuses_fail = check_release_ready.evaluate_workflow_runs(
            runs_latest_fail, target.workflows
        )
        self.assertFalse(ok_fail)
        sdks_state = next(s for s in statuses_fail if s.spec.workflow_name == "release-sdks")
        self.assertEqual(sdks_state.state, "fail")

        # 场景3: 参数化 Release Single Plugin 仅有 kms 成功时，不得放行 shell tag
        shell_target = check_release_ready.parse_tag_target("plugin-shell-v0.1.0")
        plugin_runs = [
            *runs_ok[:2],
            {
                "databaseId": 20,
                "workflowName": "Release Single Plugin",
                "status": "completed",
                "conclusion": "success",
                "event": "workflow_dispatch",
                "headBranch": "main",
                "createdAt": "2026-12-14T10:30:00Z",
                "url": "https://example.com/20",
            },
        ]
        ok_shell, statuses_shell = check_release_ready.evaluate_workflow_runs(
            plugin_runs,
            shell_target.workflows,
            job_fetcher=lambda _rid: ["Resolve plugin target", "Build kms (aarch64-apple-darwin)"],
        )
        self.assertFalse(ok_shell)
        single_status = next(
            s for s in statuses_shell if s.spec.workflow_name == "Release Single Plugin"
        )
        self.assertEqual(single_status.state, "missing")

    def test_当前仓库版本一致性校验与漂移拦截(self) -> None:
        versions = check_release_ready.read_main_versions(ROOT)
        cur = versions["Cargo.toml"]
        self.assertTrue(cur)
        self.assertEqual(
            check_release_ready.validate_local_versions(
                ROOT, check_release_ready.parse_tag_target(f"v{cur}")
            ),
            [],
        )

        with tempfile.TemporaryDirectory() as tmp:
            tmp_root = Path(tmp)
            for rel in (
                "Cargo.toml",
                "sdks/python/pyproject.toml",
                "sdks/python/zhuye/__init__.py",
                "sdks/typescript/package.json",
            ):
                dst = tmp_root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dst)
            # 故意篡改 TS package.json 版本制造不一致
            ts_pkg = tmp_root / "sdks/typescript/package.json"
            ts_pkg.write_text(
                ts_pkg.read_text(encoding="utf-8").replace(f'"{cur}"', '"9.9.9"', 1),
                encoding="utf-8",
            )
            errs = check_release_ready.validate_local_versions(
                tmp_root, check_release_ready.parse_tag_target(f"v{cur}")
            )
            self.assertTrue(errs)

    def test_pre_push钩子仅拦截发布tag且普通分支零阻塞放行(self) -> None:
        head_sha = subprocess.check_output(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True
        ).strip()
        gate = str(SCRIPTS_DIR / "git_pre_push_tag_gate.sh")

        # 1) 普通分支推送立即放行
        branch_push = subprocess.run(
            ["bash", gate, "origin", "https://example.com/repo.git"],
            input=f"refs/heads/main {head_sha} refs/heads/main {head_sha}\n",
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(branch_push.returncode, 0, branch_push.stderr)

        # 2) 删除远端 tag（local_sha 全 0）立即放行
        delete_tag = subprocess.run(
            ["bash", gate, "origin", "https://example.com/repo.git"],
            input=f"(delete) {'0'*40} refs/tags/v0.1.0 {head_sha}\n",
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(delete_tag.returncode, 0, delete_tag.stderr)

        # 3) 推送版本不匹配的发布 tag 必须被本地门禁拦截
        bad_tag = subprocess.run(
            ["bash", gate, "origin", "https://example.com/repo.git"],
            input=f"refs/tags/v99.99.99 {head_sha} refs/tags/v99.99.99 {'0'*40}\n",
            env={
                **dict(__import__("os").environ),
                "ZHUYE_SKIP_REMOTE_TAG_GATE": "1",
                "ZHUYE_IN_RELEASE_GATE_TEST": "1",
            },
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(bad_tag.returncode, 0)

    def test_release演练已覆盖资产校验且create_tag拒绝无模式直推(self) -> None:
        # 演练阶段不能再整 job 跳过 SHA256SUMS 合并与 gen_release_notes 校验
        rel_yml = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        release_job_block = rel_yml.split("  release:", 1)[1]
        self.assertNotIn(
            "runs-on: ubuntu-latest\n    if: startsWith(github.ref",
            release_job_block,
        )
        self.assertIn("if: startsWith(github.ref, 'refs/tags/v')", release_job_block)

        for wf in (
            ".github/workflows/release-plugin.yml",
            ".github/workflows/release-plugin-memory-distill.yml",
        ):
            block = (ROOT / wf).read_text(encoding="utf-8").split("  publish-release:", 1)[1]
            self.assertNotIn("runs-on: ubuntu-latest\n    if: startsWith(github.ref", block)
            self.assertIn("if: startsWith(github.ref, 'refs/tags/plugin-", block)

        # create_tag.sh 无模式参数时应提示两段式用法并退出非 0
        bare = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "create_tag.sh")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(bare.returncode, 0)
        self.assertIn("--prepare", bare.stderr)
        self.assertIn("--tag", bare.stderr)

        # --help 应完整展示两段式用法并正常退出
        help_res = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "create_tag.sh"), "--help"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(help_res.returncode, 0, help_res.stderr)
        self.assertIn("--prepare", help_res.stdout)
        self.assertIn("--tag", help_res.stdout)
        self.assertIn("--status", help_res.stdout)


if __name__ == "__main__":
    unittest.main()
