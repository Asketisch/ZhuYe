"""能力覆盖层 · 外部二进制插件多架构归档直装、配置透传与宿主协议全链路。

使用本仓轻量测辅二进制（`mock_plugin_server` 与 `mock_plugin_hook`）和夹具
`tests/fixtures/plugins/mock-binary-plugin` 覆盖插件宿主自身的全部核心契约：
1. 独立多架构 `.tar.gz`（含当前宿主 `bin/<triple>/` 真二进制与异构假二进制干扰）
   直装、`zhuye plugin enable` 与按宿主 triple 精确解析 MCP/Hook 可执行文件；
2. `[user_config]` 默认值合并 `[plugins.config.mock-binary-plugin]` 覆写后，
   经 `ZHUYE_PLUGIN_CONFIG_JSON` 精确透传给 MCP Server 与 Stop Hook，且 `ZHUYE_HOME`
   正确注入沙箱目录；
3. 外部插件非只读 MCP 工具（`mock_write_note`）在启用审批下保留 `Prompt` 下限：
   拒绝时阻止执行、批准后正常完成调用。
"""

from __future__ import annotations

import json
import os
import platform
import shutil
import sys
import tarfile
from pathlib import Path
from typing import Any

import pytest

from wire import DRAIN_TIMEOUT, ROOT, Sandbox, ZHUYE_BIN, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")


def _plugin_bin(name: str) -> Path:
    """定位测辅二进制（兼容 ZHUYE_BIN 同目录 release 与 cargo build -p plugin --bins debug 产物）。"""
    zhuye_bin = Path(os.environ.get("ZHUYE_BIN", str(ZHUYE_BIN))).resolve()
    exe_ext = ".exe" if sys.platform == "win32" else ""
    filename = f"{name}{exe_ext}"
    candidates = [
        zhuye_bin.parent / filename,
        ROOT / "target" / "debug" / filename,
        ROOT / "target" / "release" / filename,
    ]
    for target in candidates:
        if target.is_file():
            return target
    pytest.fail(
        f"缺少测辅二进制 {filename}（已检查 {[str(c) for c in candidates]}；请先运行 cargo build -p plugin --bins）"
    )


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
    """在临时目录构造含 host + decoy 双架构 `bin/<triple>/` 的独立插件 `.tar.gz`。"""
    src_dir = ROOT / "tests" / "fixtures" / "plugins" / plugin_name
    assert src_dir.is_dir(), f"缺少插件夹具目录: {src_dir}"

    host_triple = _host_target_triple()
    other_triple = _other_target_triple(host_triple)
    exe_ext = ".exe" if sys.platform == "win32" else ""

    staged = tmp_path / f"stage-{plugin_name}"
    if staged.exists():
        shutil.rmtree(staged)
    staged.mkdir(parents=True)

    shutil.copy2(src_dir / "plugin.toml", staged / "plugin.toml")
    for opt_file in (".mcp.json", "README.md", "README.en.md"):
        if (src_dir / opt_file).is_file():
            shutil.copy2(src_dir / opt_file, staged / opt_file)
    for opt_dir in ("commands", "hooks", "agents", "skills"):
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


def _tool_output_text(tool_end_msg: dict[str, Any]) -> str:
    return "".join(
        b.get("text", "")
        for b in tool_end_msg.get("output", {}).get("content", [])
        if isinstance(b, dict)
    )


def test_多架构二进制插件直装与MCP及Hook配置透传全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """含 host + decoy 双架构 bin/<triple>/ 的 .tar.gz 直装，验证 MCP 与 Stop Hook 均精确解析与收参。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar(
        "mock-binary-plugin", ["mock_plugin_server", "mock_plugin_hook"], tmp_path
    )

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "mock-binary-plugin@inline", timeout=30)
    assert en.returncode == 0, f"enable 失败: {en.stdout + en.stderr}"

    # 只覆写部分 user_config 字段，验证默认值与用户配置合并后再透传。
    sandbox.write_config(
        '\n[plugins.config.mock-binary-plugin]\ngreeting = "custom-hi"\nretry_limit = 7\n'
    )
    hook_record = tmp_path / "stop-hook-records.jsonl"
    tool_name = "mcp__plugin:mock-binary-plugin@inline:mock__mock_echo"
    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": tool_name,
                    "args": {"message": "ping-multiarch"},
                }
            ),
            '{"type":"text","text":"binary host ok"}',
        ]
    )

    with serve_session(
        args=["--full-auto"],
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script),
            "ZHUYE_MOCK_HOOK_RECORD": str(hook_record),
        },
    ) as s:
        loaded = s.wait_global(
            lambda e: e.get("msg", {}).get("type") == "plugin_loaded"
            and e["msg"].get("plugin") == "mock-binary-plugin@inline",
            timeout=15.0,
        )
        assert loaded["msg"]["version"] == "0.1.0", loaded
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证二进制插件宿主"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert len(ends) == 1 and ends[0]["is_error"] is False, f"mock_echo 调用失败: {ends}"
    payload = json.loads(_tool_output_text(ends[0]))
    assert payload["ok"] is True
    assert payload["echo"] == "ping-multiarch"
    assert payload["config"] == {
        "greeting": "custom-hi",
        "retry_limit": 7,
        "strict_mode": True,
    }, f"MCP ZHUYE_PLUGIN_CONFIG_JSON 合并或透传异常: {payload}"
    assert payload["zhuye_home"] == str(sandbox.home / ".zhuye"), payload

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"

    assert hook_record.is_file(), f"Stop hook mock_plugin_hook 未被执行: {hook_record}"
    records = [json.loads(line) for line in hook_record.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert len(records) >= 1, records
    stop_rec = records[-1]
    assert stop_rec["event"]["kind"] == "stop", stop_rec
    assert stop_rec["config_json"] == {
        "greeting": "custom-hi",
        "retry_limit": 7,
        "strict_mode": True,
    }, f"Stop Hook 未收到合并后的 ZHUYE_PLUGIN_CONFIG_JSON: {stop_rec}"


def test_外部二进制MCP工具强制Prompt审批下限(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """开启审批时外部插件非只读 MCP 工具必须触发 approval_request；拒绝阻断、批准放行。"""
    require_binary()
    archive = _pack_multiarch_plugin_tar(
        "mock-binary-plugin", ["mock_plugin_server", "mock_plugin_hook"], tmp_path
    )

    inst = run_cli(sandbox, "plugin", "install", str(archive), "--scope", "user", timeout=60)
    assert inst.returncode == 0, f"install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "mock-binary-plugin@inline", timeout=30)
    assert en.returncode == 0, f"enable 失败: {en.stdout + en.stderr}"

    tool_name = "mcp__plugin:mock-binary-plugin@inline:mock__mock_write_note"
    script = mock_script(
        [
            json.dumps(
                {
                    "type": "tool_call",
                    "name": tool_name,
                    "args": {"key": "k1", "value": "should-deny"},
                }
            ),
            json.dumps(
                {
                    "type": "tool_call",
                    "name": tool_name,
                    "args": {"key": "k2", "value": "should-allow"},
                }
            ),
            '{"type":"text","text":"approval floor checked"}',
        ]
    )

    approvals: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script),
            "ZHUYE_APPROVALS": "1",
        },
    ) as s:
        s.wait_global(
            lambda e: e.get("msg", {}).get("type") == "plugin_loaded"
            and e["msg"].get("plugin") == "mock-binary-plugin@inline",
            timeout=15.0,
        )

        def _on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "approval_request":
                req_id = m["request_id"]
                if req_id in seen_ids:
                    return
                seen_ids.add(req_id)
                approvals.append(m)
                decision: Any = (
                    {"deny": {"reason": "test-deny"}}
                    if len(approvals) == 1
                    else "approve"
                )
                s.send({"type": "tool_approval", "id": req_id, "decision": decision})

        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "验证外部MCP审批下限"}]},
            timeout=DRAIN_TIMEOUT,
            on_event=_on_event,
        )

    assert len(approvals) == 2, f"两次外部 MCP 写入均应触发审批请求: {approvals}"
    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert len(ends) == 2, ends
    assert ends[0]["is_error"] is True, f"第一次审批拒绝后工具应报错阻断: {ends[0]}"
    assert ends[1]["is_error"] is False, f"第二次审批批准后工具应成功执行: {ends[1]}"
    allowed = json.loads(_tool_output_text(ends[1]))
    # 工具输出脱敏器按 KEY_ASSIGN 覆盖 JSON 键名（59f7bcd 起），`"key"` 字段会被脱敏，
    # 但仍必须是合法 JSON 且其余透传参数（ok / value）保持原值。
    assert allowed["ok"] is True and allowed["key"] == "[REDACTED]" and allowed["value"] == "should-allow"
