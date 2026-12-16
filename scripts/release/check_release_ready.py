#!/usr/bin/env python3
"""发版就绪检查器：在打 tag 或推送 release tag 前校验本地版本与远端演练全绿。

设计目的（两段式严谨发版的核心门禁）：
1. 杜绝「本地还没测完、或 6 平台演练尚未全绿」就直接推 `v*` / `plugin-*-v*` tag；
2. 把版本对齐校验、Tag 种类解析与 `gh` 远端 Actions 运行记录判定收敛在同一脚本，
   同时被 `scripts/release/create_tag.sh`、`scripts/release/release_sdk.sh tag` 与 `.git/hooks/pre-push`
   复用，避免三处复制状态判定逻辑。

判定规则（对必绿 workflow 逐一判定，fail-closed）：
- 按 `(createdAt, databaseId)` 降序读取同一 commit SHA 的运行记录；
- 忽略 `conclusion == "cancelled"` 的被取代记录；
- 最新一条必须满足 `status == "completed"` 且 `conclusion == "success"`；
- 对参数化单插件流水线（`Release Single Plugin`），额外核对 job 名称确实对应目标插件，
  防止用 `kms` 的演练绿灯误放行 `shell` tag。
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tomllib
from typing import Iterable

ROOT = Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$")
SINGLE_PLUGIN_TARGETS = ("kms", "shell", "git-tools", "computer-use")


@dataclass(frozen=True)
class WorkflowSpec:
    """单条必绿工作流的期望定义。"""

    workflow_name: str
    workflow_file: str
    dispatch_cmd: str
    required_job_substring: str | None = None


@dataclass(frozen=True)
class WorkflowStatus:
    """单条工作流在目标 Commit 上的评估结果。"""

    spec: WorkflowSpec
    state: str  # pass / running / fail / missing
    detail: str
    url: str = ""


@dataclass(frozen=True)
class TagTarget:
    """解析后的发布 tag 元信息。"""

    kind: str  # main / plugin
    tag_name: str
    version: str
    plugin: str | None
    workflows: tuple[WorkflowSpec, ...]


def parse_tag_target(tag_name: str | None) -> TagTarget:
    """解析发布 tag 名并返回对应的校验目标与必绿工作流矩阵。"""
    if not tag_name:
        return TagTarget(
            kind="main",
            tag_name="",
            version="",
            plugin=None,
            workflows=(
                WorkflowSpec("CI", "ci.yml", "gh workflow run ci.yml --ref main"),
                WorkflowSpec("docs-gate", "docs-gate.yml", "gh workflow run docs-gate.yml --ref main"),
                WorkflowSpec("release", "release.yml", "gh workflow run release.yml --ref main"),
                WorkflowSpec(
                    "release-sdks",
                    "release-sdks.yml",
                    "gh workflow run release-sdks.yml --ref main -f dry_run=true",
                ),
            ),
        )

    if tag_name.startswith("v"):
        ver = tag_name[1:]
        if not SEMVER_RE.match(ver):
            raise ValueError(f"主发布 tag 版本格式非法: {tag_name}（期望如 v0.1.27）")
        return TagTarget(
            kind="main",
            tag_name=tag_name,
            version=ver,
            plugin=None,
            workflows=(
                WorkflowSpec("CI", "ci.yml", "gh workflow run ci.yml --ref main"),
                WorkflowSpec("docs-gate", "docs-gate.yml", "gh workflow run docs-gate.yml --ref main"),
                WorkflowSpec("release", "release.yml", "gh workflow run release.yml --ref main"),
                WorkflowSpec(
                    "release-sdks",
                    "release-sdks.yml",
                    "gh workflow run release-sdks.yml --ref main -f dry_run=true",
                ),
            ),
        )

    if tag_name.startswith("plugin-memory-distill-v"):
        ver = tag_name.removeprefix("plugin-memory-distill-v")
        if not SEMVER_RE.match(ver):
            raise ValueError(f"独立插件 tag 版本格式非法: {tag_name}")
        return TagTarget(
            kind="plugin",
            tag_name=tag_name,
            version=ver,
            plugin="memory-distill",
            workflows=(
                WorkflowSpec("CI", "ci.yml", "gh workflow run ci.yml --ref main"),
                WorkflowSpec("docs-gate", "docs-gate.yml", "gh workflow run docs-gate.yml --ref main"),
                WorkflowSpec(
                    "Release Plugin memory-distill",
                    "release-plugin-memory-distill.yml",
                    "gh workflow run release-plugin-memory-distill.yml --ref main",
                ),
            ),
        )

    if tag_name.startswith("plugin-"):
        rest = tag_name.removeprefix("plugin-")
        if "-v" not in rest:
            raise ValueError(f"独立插件 tag 缺少 `-v<semver>` 后缀: {tag_name}")
        plugin, ver = rest.split("-v", 1)
        if plugin not in SINGLE_PLUGIN_TARGETS:
            raise ValueError(
                f"不受支持的独立插件 tag `{tag_name}`（仅支持: {', '.join(SINGLE_PLUGIN_TARGETS)}, memory-distill）"
            )
        if not SEMVER_RE.match(ver):
            raise ValueError(f"独立插件 tag 版本格式非法: {tag_name}")
        return TagTarget(
            kind="plugin",
            tag_name=tag_name,
            version=ver,
            plugin=plugin,
            workflows=(
                WorkflowSpec("CI", "ci.yml", "gh workflow run ci.yml --ref main"),
                WorkflowSpec("docs-gate", "docs-gate.yml", "gh workflow run docs-gate.yml --ref main"),
                WorkflowSpec(
                    "Release Single Plugin",
                    "release-plugin.yml",
                    f"gh workflow run release-plugin.yml --ref main -f plugin={plugin}",
                    required_job_substring=f"Build {plugin} (",
                ),
            ),
        )

    raise ValueError(f"不支持的发布 tag 命名: {tag_name}（主发布用 vX.Y.Z，插件用 plugin-<name>-vX.Y.Z）")


def read_main_versions(root_dir: Path) -> dict[str, str]:
    """读取主仓库四处版本真值（与 release-sdks gate 保持同口径）。"""
    cargo_data = tomllib.loads((root_dir / "Cargo.toml").read_text(encoding="utf-8"))
    cargo_ver = str(cargo_data.get("workspace", {}).get("package", {}).get("version", ""))

    py_data = tomllib.loads((root_dir / "sdks/python/pyproject.toml").read_text(encoding="utf-8"))
    py_ver = str(py_data.get("project", {}).get("version", ""))

    init_text = (root_dir / "sdks/python/zhuye/__init__.py").read_text(encoding="utf-8")
    init_match = re.search(r'^__version__\s*=\s*"([^"]+)"', init_text, re.M)
    init_ver = init_match.group(1) if init_match else ""

    ts_data = json.loads((root_dir / "sdks/typescript/package.json").read_text(encoding="utf-8"))
    ts_ver = str(ts_data.get("version", ""))

    return {
        "Cargo.toml": cargo_ver,
        "sdks/python/pyproject.toml": py_ver,
        "sdks/python/zhuye/__init__.py": init_ver,
        "sdks/typescript/package.json": ts_ver,
    }


def validate_local_versions(root_dir: Path, target: TagTarget) -> list[str]:
    """校验本地文件版本与目标 tag 一致性，返回错误列表。"""
    errors: list[str] = []
    if target.kind == "main":
        versions = read_main_versions(root_dir)
        distinct = {v for v in versions.values() if v}
        if len(distinct) != 1 or any(not v for v in versions.values()):
            detail = ", ".join(f"{k}={v or '<空>'}" for k, v in versions.items())
            errors.append(f"四处版本不一致: {detail}")
        elif target.version:
            cur = next(iter(distinct))
            if cur != target.version:
                errors.append(f"本地版本 `{cur}` 与目标 tag `{target.tag_name}` 不一致")
        return errors

    assert target.plugin is not None
    manifest_path = root_dir / "plugins" / target.plugin / "plugin.toml"
    if not manifest_path.is_file():
        errors.append(f"缺少插件清单: {manifest_path.relative_to(root_dir)}")
        return errors
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    ver = str(manifest.get("version", ""))
    if ver != target.version:
        errors.append(
            f"{manifest_path.relative_to(root_dir)} 版本 `{ver}` 与 tag `{target.tag_name}` 不一致"
        )
    return errors


def resolve_repo_slug(root_dir: Path, explicit_repo: str = "") -> str:
    """优先从 git origin 解析 `owner/repo`，回退读取 `plugins/catalog.toml`。"""
    if explicit_repo:
        return explicit_repo
    proc = subprocess.run(
        ["git", "-C", str(root_dir), "remote", "get-url", "origin"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0:
        url = proc.stdout.strip()
        m = re.search(r"github\.com[:/]([^/]+/[^/.]+?)(?:\.git)?$", url)
        if m:
            return m.group(1)
    catalog_path = root_dir / "plugins/catalog.toml"
    if catalog_path.is_file():
        data = tomllib.loads(catalog_path.read_text(encoding="utf-8"))
        gh_repo = data.get("repo", {}).get("github", "")
        if gh_repo:
            return str(gh_repo)
    raise RuntimeError("无法解析 GitHub 仓库 owner/repo（请检查 git origin 或传入 --repo）")


def resolve_commit_sha(root_dir: Path, ref_or_sha: str) -> str:
    """将分支/tag/HEAD 统一解引用为底层 commit SHA（兼容 annotated tag）。"""
    proc = subprocess.run(
        ["git", "-C", str(root_dir), "rev-parse", "--verify", f"{ref_or_sha}^{{commit}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"无法解析目标 commit `{ref_or_sha}`: {proc.stderr.strip()}")
    return proc.stdout.strip()


def fetch_runs_for_commit(repo: str, commit_sha: str) -> list[dict]:
    """调用 `gh run list` 拉取指定 commit 上的 GitHub Actions 运行记录。"""
    if not shutil.which("gh"):
        raise RuntimeError("未检测到 `gh` CLI（请安装 GitHub CLI 并执行 `gh auth login`）")
    proc = subprocess.run(
        [
            "gh",
            "run",
            "list",
            "--repo",
            repo,
            "--commit",
            commit_sha,
            "--limit",
            "100",
            "--json",
            "databaseId,workflowName,status,conclusion,event,headBranch,createdAt,url",
        ],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.strip() or proc.stdout.strip()
        raise RuntimeError(f"查询 GitHub Actions 状态失败: {err}")
    data = json.loads(proc.stdout or "[]")
    if not isinstance(data, list):
        raise RuntimeError(f"gh run list 返回结构异常: {type(data).__name__}")
    return data


def fetch_run_jobs(repo: str, run_id: int) -> list[str]:
    """查询单次 workflow run 的实际 job 名称，用于区分参数化单插件演练对象。"""
    proc = subprocess.run(
        ["gh", "run", "view", str(run_id), "--repo", repo, "--json", "jobs"],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    if proc.returncode != 0:
        return []
    payload = json.loads(proc.stdout or "{}")
    return [str(job.get("name", "")) for job in payload.get("jobs", []) if job.get("name")]


def evaluate_workflow_runs(
    runs: Iterable[dict],
    workflows: Iterable[WorkflowSpec],
    *,
    job_fetcher=None,
) -> tuple[bool, list[WorkflowStatus]]:
    """纯函数判定各必绿 workflow 的最新状态（便于无网络单测）。"""
    all_runs = list(runs)
    results: list[WorkflowStatus] = []
    all_ok = True

    for spec in workflows:
        matched = [
            r
            for r in all_runs
            if r.get("workflowName") == spec.workflow_name
            and r.get("conclusion") != "cancelled"
        ]
        # 若指定了参数化单插件 job 子串，则先在已匹配记录中筛选出命中该插件的 run。
        if spec.required_job_substring and job_fetcher is not None:
            filtered: list[dict] = []
            for r in matched:
                run_id = r.get("databaseId")
                if run_id is None:
                    continue
                job_names = job_fetcher(int(run_id))
                if any(spec.required_job_substring in name for name in job_names):
                    filtered.append(r)
            matched = filtered

        if not matched:
            all_ok = False
            results.append(
                WorkflowStatus(
                    spec=spec,
                    state="missing",
                    detail="尚未在该 commit 上运行",
                )
            )
            continue

        matched.sort(
            key=lambda r: (str(r.get("createdAt", "")), int(r.get("databaseId", 0))),
            reverse=True,
        )
        latest = matched[0]
        status = str(latest.get("status", ""))
        conclusion = str(latest.get("conclusion", ""))
        event = str(latest.get("event", ""))
        branch = str(latest.get("headBranch", ""))
        url = str(latest.get("url", ""))
        ctx = f"{event}/{branch}".strip("/")

        if status != "completed":
            all_ok = False
            results.append(
                WorkflowStatus(
                    spec=spec,
                    state="running",
                    detail=f"仍在运行 ({status}, {ctx})",
                    url=url,
                )
            )
        elif conclusion == "success":
            results.append(
                WorkflowStatus(
                    spec=spec,
                    state="pass",
                    detail=f"success ({ctx})",
                    url=url,
                )
            )
        else:
            all_ok = False
            results.append(
                WorkflowStatus(
                    spec=spec,
                    state="fail",
                    detail=f"{conclusion or status} ({ctx})",
                    url=url,
                )
            )

    return all_ok, results


def _print_report(
    commit_sha: str,
    target: TagTarget,
    local_errors: list[str],
    remote_ok: bool,
    statuses: list[WorkflowStatus],
) -> None:
    label = target.tag_name or "(当前 main HEAD)"
    print(f"发版门禁检查: commit={commit_sha[:12]}  target={label}")

    if local_errors:
        print("本地校验失败:")
        for err in local_errors:
            print(f"  ✗ {err}")
    else:
        print("本地版本与目标校验: ✓ 通过")

    print("远端 GitHub Actions 状态:")
    badge_map = {
        "pass": "[PASS]   ",
        "running": "[RUNNING]",
        "fail": "[FAIL]   ",
        "missing": "[MISSING]",
    }
    remedies: list[str] = []
    for item in statuses:
        badge = badge_map[item.state]
        line = f"  {badge} {item.spec.workflow_name:<28} {item.detail}"
        if item.url:
            line += f"  {item.url}"
        print(line)
        if item.state in ("missing", "fail"):
            remedies.append(item.spec.dispatch_cmd)

    if remedies:
        print("待补跑/触发演练命令:")
        for cmd in dict.fromkeys(remedies):
            print(f"  {cmd}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", default="", help="待校验的发布 tag 名（如 v0.1.27 / plugin-kms-v0.1.0）")
    parser.add_argument("--commit", default="HEAD", help="目标 commit/ref（默认 HEAD）")
    parser.add_argument("--repo", default="", help="GitHub owner/repo（默认读 origin）")
    parser.add_argument("--skip-local-version", action="store_true", help="跳过本地版本与 tag 一致性校验")
    parser.add_argument("--skip-remote", action="store_true", help="跳过远端 GitHub Actions 绿灯校验")
    parser.add_argument("--json", action="store_true", help="输出 JSON 格式结果")
    args = parser.parse_args(argv)

    try:
        target = parse_tag_target(args.tag or None)
        commit_sha = resolve_commit_sha(ROOT, args.commit)
    except (ValueError, RuntimeError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2

    local_errors: list[str] = []
    if not args.skip_local_version:
        local_errors = validate_local_versions(ROOT, target)

    remote_ok = True
    statuses: list[WorkflowStatus] = []
    if not args.skip_remote:
        try:
            repo = resolve_repo_slug(ROOT, args.repo)
            runs = fetch_runs_for_commit(repo, commit_sha)
            remote_ok, statuses = evaluate_workflow_runs(
                runs,
                target.workflows,
                job_fetcher=lambda run_id: fetch_run_jobs(repo, run_id),
            )
        except RuntimeError as exc:
            print(f"FAIL: {exc}", file=sys.stderr)
            return 2

    overall_ok = (not local_errors) and remote_ok
    if args.json:
        payload = {
            "commit": commit_sha,
            "tag": target.tag_name,
            "ok": overall_ok,
            "local_errors": local_errors,
            "workflows": [
                {
                    "workflow": s.spec.workflow_name,
                    "file": s.spec.workflow_file,
                    "state": s.state,
                    "detail": s.detail,
                    "url": s.url,
                    "dispatch_cmd": s.spec.dispatch_cmd,
                }
                for s in statuses
            ],
        }
        print(json.dumps(payload, ensure_ascii=False, indent=2))
    else:
        _print_report(commit_sha, target, local_errors, remote_ok, statuses)

    return 0 if overall_ok else 1


if __name__ == "__main__":
    sys.exit(main())
