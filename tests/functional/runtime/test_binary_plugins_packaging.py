"""能力覆盖层 · 独立外部二进制插件（kms / shell / git-tools / computer-use）多架构归档直装与执行全链路。

验证从独立发布 `.tar.gz` 压缩包（含多架构 `bin/<triple>/` 与异构架构假二进制干扰）直装后，
`zhuye` 能按当前宿主 triple 精确解析插件 MCP server 与 Hook 二进制，并在真实 `zhuye serve`
回合内完成工具调用与 Hook 执行。
"""

from __future__ import annotations

import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest

from wire import DRAIN_TIMEOUT, ROOT, Sandbox, ZHUYE_BIN, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")


def _plugin_bin(name: str) -> Path:
    """定位与被测 zhuye 同目录的插件二进制（由 tests/run_all.sh --bins 构建）。"""
    zhuye_bin = Path(os.environ.get("ZHUYE_BIN", str(ZHUYE_BIN))).resolve()
    exe_ext = ".exe" if sys.platform == "win32" else ""
    target = zhuye_bin.parent / f"{name}{exe_ext}"
    if not target.is_file():
        pytest.skip(f"缺少插件二进制: {target}")
    return target


def _host_target_triple() -> str:
    machine = platform.machine().lower()
    arch = "aarch64" if machine in ("arm64", "aarch64") else "x86_64"
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-gnu"
    if sys.platform == "win32":
        return f"{arch}-pc-windows-msvc"
    raise AssertionError(f"unsupported test host: {sys.platform}/{machine}")


def _other_target_triple(host_triple: str) -> str:
    return (
        "x86_64-unknown-linux-gnu"
        if host_triple != "x86_64-unknown-linux-gnu"
        else "aarch64-apple-darwin"
    )


def _pack_multiarch_plugin_tar(
    plugin_name: str, bins: list[str], tmp_path: Path
) -> Path:
    """在临时目录构造含 host + decoy 双架构 bin/<triple>/ 的独立插件 .tar.gz。"""
    src_dir = ROOT / "plugins" / plugin_name
    assert src_dir.is_dir(), f"缺少插件目录: {src_dir}"

    host_triple = _host_target_triple()
    other_triple = _other_target_triple(host_triple)
    exe_ext = ".exe" if sys.platform == "win32" else ""

    staged = tmp_path / f"stage-{plugin_name}"
    if staged.exists():
        shutil.rmtree(staged)
    staged.mkdir(parents=True)

    # 仅复制真实发布产物所含清单与资产（避免混入本地旧 bin/ 文件）。
    shutil.copy2(src_dir / "plugin.toml", staged / "plugin.toml")
    for opt_file in (".mcp.json", "README.md", "README.en.md"):
        if (src_dir / opt_file).is_file():
            shutil.copy2(src_dir / opt_file, staged / opt_file)
    for opt_dir in ("commands", "hooks"):
        if (src_dir / opt_dir).is_dir():
            shutil.copytree(src_dir / opt_dir, staged / opt_dir)

    host_bin_dir = staged / "bin" / host_triple
    other_bin_dir = staged / "bin" / other_triple
    host_bin_dir.mkdir(parents=True, exist_ok=True)
    other_bin_dir.mkdir(parents=True, exist_ok=True)

    for b in bins:
        src_bin = _plugin_bin(b)
        dst_bin = host_bin_dir / f"{b}{exe_ext}"
        shutil.copy2(src_bin, dst_bin)
        dst_bin.chmod(0o755)
        (other_bin_dir / f"{b}{exe_ext}").write_text("decoy-other-arch", encoding="utf-8")

    archive = tmp_path / f"zhuye-plugin-{plugin_name}-0.1.0-universal.tar.gz"
    with tarfile.open(archive, "w:gz") as tf:
        tf.add(staged, arcname=plugin_name)
    return archive


def _tool_output_text(tool_end_msg: dict) -> str:
    return "".join(
        b.get("text", "")
        for b in tool_end_msg.get("output", {}).get("content", [])
        if isinstance(b, dict)
    )


def test_kms_多架构归档打包直装与知识库写入全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """kms 独立 .tar.gz 直装、按宿主架构解析 bin/<triple>/ 并成功建库。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar("kms", ["zhuye-kms-server"], tmp_path)

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"kms install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "kms@inline", timeout=30)
    assert en.returncode == 0, f"kms enable 失败: {en.stdout + en.stderr}"

    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:kms@inline:kms__kms_create_wiki",
                    "args": {"name": "pkg-smoke", "description": "tar.gz packaging check"},
                }
            ),
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:kms@inline:kms__kms_list_wikis",
                    "args": {},
                }
            ),
            '{"type":"text","text":"kms archive ok"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证 kms 归档直装"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert len(ends) == 2, f"kms 应执行 2 次工具调用: {ends}"
    assert ends[0]["is_error"] is False, f"kms_create_wiki 失败: {ends[0]}"
    assert ends[1]["is_error"] is False, f"kms_list_wikis 失败: {ends[1]}"
    assert "pkg-smoke" in _tool_output_text(ends[1])

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"


def test_shell_多架构归档打包直装与会话启动全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """shell 独立 .tar.gz 直装、跨平台命令构造启动会话并返回 session_id。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar("shell", ["zhuye-shell-server"], tmp_path)

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"shell install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "shell@inline", timeout=30)
    assert en.returncode == 0, f"shell enable 失败: {en.stdout + en.stderr}"

    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:shell@inline:shell__shell_run",
                    "args": {"command": "echo pkg-shell-ok"},
                }
            ),
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:shell@inline:shell__shell_list",
                    "args": {},
                }
            ),
            '{"type":"text","text":"shell archive ok"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证 shell 归档直装"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert len(ends) == 2, f"shell 应执行 2 次工具调用: {ends}"
    assert ends[0]["is_error"] is False, f"shell_run 失败: {ends[0]}"
    assert "session " in _tool_output_text(ends[0])
    assert ends[1]["is_error"] is False, f"shell_list 失败: {ends[1]}"

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"


def test_git_tools_多架构归档打包直装与StopHook全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """git-tools 独立 .tar.gz 直装，同时解析 zhuye-git-tools-server 与 Stop hook zhuye-cp-hook。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar(
        "git-tools", ["zhuye-git-tools-server", "zhuye-cp-hook"], tmp_path
    )

    # 在隔离 workspace 初始化真实 git 仓库，供 git_branch_summary 与 zhuye-cp-hook 验证。
    git_env = sandbox.env()
    for cmd in (
        ["git", "init", "-b", "main"],
        ["git", "config", "user.email", "test@zhuye.local"],
        ["git", "config", "user.name", "ZhuYe Test"],
    ):
        subprocess.run(cmd, cwd=sandbox.cwd, env=git_env, check=True, capture_output=True)
    (sandbox.cwd / "README.txt").write_text("init\n", encoding="utf-8")
    subprocess.run(["git", "add", "."], cwd=sandbox.cwd, env=git_env, check=True)
    subprocess.run(
        ["git", "commit", "-m", "init"], cwd=sandbox.cwd, env=git_env, check=True, capture_output=True
    )

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"git-tools install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "git-tools@inline", timeout=30)
    assert en.returncode == 0, f"git-tools enable 失败: {en.stdout + en.stderr}"

    # 修改未提交文件，触发 turn 结束时的 Stop hook（zhuye-cp-hook）。
    (sandbox.cwd / "dirty.txt").write_text("pending change\n", encoding="utf-8")

    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:git-tools@inline:git__git_branch_summary",
                    "args": {"cwd": str(sandbox.cwd)},
                }
            ),
            '{"type":"text","text":"git-tools archive ok"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证 git-tools 归档直装"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert ends and ends[0]["is_error"] is False, f"git_branch_summary 失败: {ends}"
    assert "branch: main" in _tool_output_text(ends[0])

    # Stop hook zhuye-cp-hook 若解析失败会 fail-closed 拦截，能走到 turn_complete 即证明 Hook 正常退出 0。
    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"


def test_computer_use_多架构归档打包直装与工具响应全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """computer-use 独立 .tar.gz 直装、按宿主架构解析 bin/<triple>/ 并结构化返回截屏或 Unavailable。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar(
        "computer-use", ["zhuye-computer-use-server"], tmp_path
    )

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"computer-use install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "computer-use@inline", timeout=30)
    assert en.returncode == 0, f"computer-use enable 失败: {en.stdout + en.stderr}"

    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "mcp__plugin:computer-use@inline:computer__computer_screenshot",
                    "args": {},
                }
            ),
            '{"type":"text","text":"computer-use archive ok"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证 computer-use 归档直装"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert len(ends) == 1, f"computer_screenshot 应触发 1 次调用: {ends}"
    content = ends[0].get("output", {}).get("content", [])
    if ends[0]["is_error"]:
        err_text = _tool_output_text(ends[0])
        assert err_text, f"降级报错正文不应为空: {ends[0]}"
        lower = err_text.lower()
        assert any(
            k in lower or k in err_text
            for k in ("unavailable", "real", "permission", "display", "screen", "不可用", "权限")
        ), f"非预期 computer-use 错误: {err_text}"
    else:
        assert any(
            isinstance(b, dict)
            and b.get("type") == "image"
            and b.get("mimeType") == "image/png"
            and b.get("data")
            for b in content
        ), f"成功态应返回 PNG image 块: {content}"

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"
