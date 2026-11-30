#!/usr/bin/env python3
"""对比提示词来源的固定版本和上游分支，输出供维护者审核的报告。"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "crates/abilities/zhuye-prompt/prompts/sources.json"


def gh_api(endpoint: str, *, raw: bool = False) -> bytes:
    command = ["gh", "api"]
    if raw:
        command.extend(["-H", "Accept: application/vnd.github.raw+json"])
    command.append(endpoint)
    return subprocess.check_output(command)


def tree(repository: str, revision: str) -> dict[str, str]:
    data = json.loads(gh_api(f"repos/{repository}/git/trees/{revision}?recursive=1"))
    if data.get("truncated"):
        raise RuntimeError(f"上游文件树被截断: {repository}@{revision}")
    return {item["path"]: item["sha"] for item in data["tree"] if item["type"] == "blob"}


def main() -> int:
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    collection = manifest["collection"]
    repo, pinned, branch = (collection[k] for k in ("repository", "revision", "branch"))
    old, new = tree(repo, pinned), tree(repo, branch)
    prefixes = {entry["path"].split("/", 1)[0] + "/" for entry in manifest["profiles"]}
    print(f"# 提示词来源检查\n\n来源 {repo}，基准 {pinned}，分支 {branch}。\n")
    for entry in manifest["profiles"]:
        path = entry["path"]
        content = gh_api(f"repos/{repo}/contents/{quote(path)}?ref={pinned}", raw=True)
        digest = hashlib.sha256(content).hexdigest()
        if digest != entry["sha256"]:
            raise RuntimeError(f"固定来源摘要不符: {path}")
    changed = sorted(path for path in old.keys() | new.keys()
                     if path.startswith(tuple(prefixes)) and old.get(path) != new.get(path))
    if changed:
        for path in changed:
            status = "新增" if path not in old else "删除或移动" if path not in new else "变更"
            print(f"- {status} `{path}`")
    else:
        print("跟踪目录没有变化。")
    for entry in manifest["additional_sources"]:
        repository, revision, source_branch, path = (
            entry[k] for k in ("repository", "revision", "branch", "path")
        )
        content = gh_api(f"repos/{repository}/contents/{quote(path)}?ref={revision}", raw=True)
        if hashlib.sha256(content).hexdigest() != entry["sha256"]:
            raise RuntimeError(f"固定来源摘要不符: {repository}/{path}")
        before, after = tree(repository, revision), tree(repository, source_branch)
        status = "已变化或移动" if before.get(path) != after.get(path) else "无变化"
        print(f"- {repository} `{path}` {status}")
    check_tools(manifest)
    check_archive(manifest)
    return 0


def check_archive(manifest: dict) -> None:
    """归档来源段(archive_collection + archive_files)的校验。

    v1.13 起提示词来源统一经用户归档仓库(PromptsOfHarness,CI 每日从
    官方产品仓库全量抽取)供给:每个策展文件在 `archive_files` 登记
    归档内路径 + sha256 + upstream(上游原始仓库/提交/路径)。此处按
    归档固定提交核对摘要,并报告归档 pinned → 分支的漂移;上游原始
    仓库的漂移由归档自身的 CI 跟踪,此处不重复克隆上游。
    """
    collection = manifest.get("archive_collection")
    files = manifest.get("archive_files")
    if not collection or not files:
        return
    repo, pinned, branch = (collection[k] for k in ("repository", "revision", "branch"))
    old, new = tree(repo, pinned), tree(repo, branch)
    print(f"\n## 归档来源\n\n基准 {pinned}，分支 {branch}。\n")
    prefixes = []
    for entry in files:
        path = entry["path"]
        content = gh_api(f"repos/{repo}/contents/{quote(path)}?ref={pinned}", raw=True)
        digest = hashlib.sha256(content).hexdigest()
        if digest != entry["sha256"]:
            raise RuntimeError(f"固定归档摘要不符: {entry.get('id', path)} → {path}")
        prefixes.append(path.rsplit("/", 1)[0] + "/")
    changed = sorted(path for path in old.keys() | new.keys()
                     if path.startswith(tuple(prefixes)) and old.get(path) != new.get(path))
    if changed:
        for path in changed:
            status = "新增" if path not in old else "删除或移动" if path not in new else "变更"
            print(f"- {status} `{path}`")
    else:
        print("归档来源目录没有变化。")


def check_tools(manifest: dict) -> None:
    """工具×模型两级目录(tools 段)的来源校验。

    实体变体(file + source)核对 sha256 并报告基准 → 分支的漂移;
    回引叶项(profile_ref)不在此核对 —— 其来源已由 profiles /
    additional_sources 覆盖。v1.13 起变体 `source` 可携带
    repository / revision 覆盖(直接登记归档仓库的固定提交),缺省
    回落 `tools_collection` 基准(asgeirtj 收藏)。
    """
    collection = manifest.get("tools_collection")
    tools = manifest.get("tools")
    if not collection or not tools:
        return
    default_repo = collection["repository"]
    default_pinned = collection["revision"]
    branch = collection["branch"]
    sources = [
        (tool["id"], variant)
        for tool in tools
        for variant in tool.get("variants", [])
        if "source" in variant
    ]
    # 按仓库分组做漂移对比(每个仓库一次 tree 拉(old, new)取)。
    repos: dict[str, dict[str, dict[str, str]]] = {}
    for tool_id, variant in sources:
        source = variant["source"]
        repo = source.get("repository", default_repo)
        pinned = source.get("revision", default_pinned)
        if repo not in repos:
            repos[repo] = {
                "pinned": pinned,
                "old": tree(repo, pinned),
                "new": tree(repo, branch),
            }
    print(f"\n## 工具变体目录\n\n基准 {default_pinned}，分支 {branch}。\n")
    prefixes: dict[str, set[str]] = {}
    for tool_id, variant in sources:
        source = variant["source"]
        repo = source.get("repository", default_repo)
        pinned = repos[repo]["pinned"]
        path = source["path"]
        content = gh_api(f"repos/{repo}/contents/{quote(path)}?ref={pinned}", raw=True)
        digest = hashlib.sha256(content).hexdigest()
        if digest != source["sha256"]:
            raise RuntimeError(f"固定来源摘要不符: {tool_id}/{variant['id']} → {path}")
        prefixes.setdefault(repo, set()).add(path.rsplit("/", 1)[0] + "/")
    changed_any = False
    for repo, prefixes_in_repo in prefixes.items():
        old, new = repos[repo]["old"], repos[repo]["new"]
        changed = sorted(path for path in old.keys() | new.keys()
                         if path.startswith(tuple(prefixes_in_repo))
                         and old.get(path) != new.get(path))
        for path in changed:
            changed_any = True
            status = "新增" if path not in old else "删除或移动" if path not in new else "变更"
            suffix = "" if repo == default_repo else f"（{repo}）"
            print(f"- {status} `{path}`{suffix}")
    if not changed_any:
        print("工具变体来源目录没有变化。")


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (RuntimeError, subprocess.CalledProcessError, OSError) as error:
        print(f"提示词来源检查失败: {error}", file=sys.stderr)
        raise SystemExit(1) from error
