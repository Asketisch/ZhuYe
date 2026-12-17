"""能力覆盖层 · memory-distill 独立记忆沉淀插件全链路(无 C++/llama-cpp-2 降级与配置透传)。

直接驱动真实编译产物(`zhuye-memory-distill-server`、`zhuye-memory-distill-hook` 与 `zhuye`),
断言到**字段级**:
1. MCP stdio wire:`initialize` / `tools/list`(5 工具) / `memory_distill_status`(降级提示与配置字段) /
   `memory_distill_extract`(未配置模型优雅报 `isError` 含指引) / `memory_distill_review(list)` / stdin 关闭退出;
2. `zhuye-memory-distill-hook`:无常驻服务或坏输入时仍稳定输出 `{"decision":"allow"}` 且退出码 0;
3. 插件全链路:`zhuye plugin install` + `enable` + `[plugins.config.memory-distill]` 透传到 MCP Server
   (`ZHUYE_PLUGIN_CONFIG_JSON` 与 `ZHUYE_HOME`)并在 `zhuye serve` 回合内执行工具及 `TurnSettled` Hook。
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
from typing import Any

import pytest

from wire import DRAIN_TIMEOUT, ROOT, Sandbox, ZHUYE_BIN, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")

PROTOCOL_VERSION = "2025-06-18"
EXPECTED_TOOLS = [
    "memory_distill_status",
    "memory_distill_extract",
    "memory_distill_digest_session",
    "memory_distill_consolidate",
    "memory_distill_review",
]


def _plugin_bin(name: str) -> Path:
    """定位与被测 zhuye 同目录的插件二进制(由 tests/run_all.sh --bins 构建)。"""
    zhuye_bin = Path(os.environ.get("ZHUYE_BIN", str(ZHUYE_BIN))).resolve()
    target = zhuye_bin.parent / name
    if not target.is_file():
        pytest.skip(f"缺少插件二进制:{target}(先跑 tests/run_all.sh 或 cargo build -p memory-distill --bins)")
    return target


class _McpStdioSession:
    """与 zhuye-memory-distill-server 的行分隔 JSON-RPC 会话。"""

    def __init__(self, server_bin: Path, env: dict[str, str], cwd: Path) -> None:
        self.proc = subprocess.Popen(
            [str(server_bin)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=cwd,
            text=True,
        )
        self._next_id = 0

    def call(self, method: str, params: dict | None = None) -> dict[str, Any]:
        self._next_id += 1
        req_id = self._next_id
        msg = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}}
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        assert self.proc.stdout is not None
        while True:
            line = self.proc.stdout.readline()
            if not line:
                err = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(f"server stdout EOF: {err[:400]}")
            resp = json.loads(line)
            if resp.get("id") == req_id:
                return resp

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)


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


def _stage_memory_distill_plugin(
    sandbox: Sandbox, tmp_path: Path, *, arch_subdir: str | None = None
) -> Path:
    """将 tests/fixtures/plugins/memory-distill 复制到隔离临时目录并注入二进制，不污染工作树。"""
    src_dir = ROOT / "tests" / "fixtures" / "plugins" / "memory-distill"
    assert src_dir.is_dir(), f"插件目录缺失:{src_dir}"
    staged = tmp_path / "staged-memory-distill"
    if staged.exists():
        shutil.rmtree(staged)
    shutil.copytree(src_dir, staged)
    bin_dir = staged / "bin" / arch_subdir if arch_subdir else staged / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    exe_ext = ".exe" if sys.platform == "win32" else ""
    for name in ("zhuye-memory-distill-server", "zhuye-memory-distill-hook"):
        src_bin = _plugin_bin(f"{name}{exe_ext}")
        tmp_dst = bin_dir / f".{name}.tmp"
        dst = bin_dir / f"{name}{exe_ext}"
        shutil.copy2(src_bin, tmp_dst)
        tmp_dst.chmod(0o755)
        os.replace(tmp_dst, dst)
    return staged


def test_memory_distill_server_stdio_协议与降级态字段级(sandbox: Sandbox) -> None:
    """MCP stdio 协议握手、5 工具清单、降级原因字段、待审空列表与 stdin EOF 退出。"""
    server_bin = _plugin_bin("zhuye-memory-distill-server")
    session = _McpStdioSession(server_bin, sandbox.env(), sandbox.cwd)
    try:
        init = session.call("initialize", {"protocolVersion": PROTOCOL_VERSION})["result"]
        assert init["protocolVersion"] == PROTOCOL_VERSION
        assert init["serverInfo"]["name"] == "zhuye-memory-distill"
        assert init["capabilities"]["tools"] == {"listChanged": False}

        tools = session.call("tools/list")["result"]["tools"]
        names = [t["name"] for t in tools]
        assert len(tools) == len(EXPECTED_TOOLS), f"工具清单数量不符: {names}"
        for expected in EXPECTED_TOOLS:
            assert expected in names, f"缺少工具: {expected}"
            schema = next(t["inputSchema"] for t in tools if t["name"] == expected)
            assert schema.get("type") == "object"

        status_res = session.call(
            "tools/call", {"name": "memory_distill_status", "arguments": {}}
        )["result"]
        assert status_res["isError"] is False
        status_json = json.loads(status_res["content"][0]["text"])
        assert status_json["engine"]["ready"] is False
        assert status_json["write_mode"] == "staging"
        assert status_json["staging_pending"] == 0
        assert status_json["engine"]["unavailable_reason"]

        extract_res = session.call(
            "tools/call",
            {"name": "memory_distill_extract", "arguments": {"text": "记住用 nextest 跑单测，不要直接 cargo test。"}},
        )["result"]
        assert extract_res["isError"] is True
        err_text = extract_res["content"][0]["text"]
        assert "build_memory_distill_plugin.sh" in err_text or "model_path" in err_text

        review_res = session.call(
            "tools/call",
            {"name": "memory_distill_review", "arguments": {"action": "list"}},
        )["result"]
        assert review_res["isError"] is False
        assert json.loads(review_res["content"][0]["text"])["count"] == 0

        assert session.call("ping")["result"] == {}
    finally:
        session.close()
    assert session.proc.returncode == 0


def test_memory_distill_hook_无服务或坏输入永远放行退出零(sandbox: Sandbox) -> None:
    """TurnSettled Hook 在后台服务未运行或输入格式损坏时必须返回 allow 且 exit 0。"""
    hook_bin = _plugin_bin("zhuye-memory-distill-hook")
    valid_event = json.dumps(
        {
            "kind": "turn_settled",
            "turn_id": "11111111-1111-1111-1111-111111111111",
            "workspace": str(sandbox.cwd),
            "summary": "测试总结片段",
            "tool_calls": 0,
            "ctx": {
                "session_id": "22222222-2222-2222-2222-222222222222",
                "turn_id": "11111111-1111-1111-1111-111111111111",
                "workspace": str(sandbox.cwd),
                "permission_mode": "auto",
            },
        }
    )
    for payload in (valid_event, "{broken json", ""):
        proc = subprocess.run(
            [str(hook_bin)],
            input=payload,
            env=sandbox.env(),
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert proc.returncode == 0, f"Hook 必须永不返回非零退出码: {proc.stderr}"
        assert json.loads(proc.stdout.strip())["decision"] == "allow"


def test_memory_distill_插件安装配置透传与TurnSettled全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """install + enable + [plugins.config.memory-distill] 透传进 MCP Server 并在回合内调通。"""
    require_binary()
    staged = _stage_memory_distill_plugin(sandbox, tmp_path)

    inst = run_cli(sandbox, "plugin", "install", str(staged), timeout=60)
    assert inst.returncode == 0, f"install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "memory-distill@inline", timeout=30)
    assert en.returncode == 0, f"enable 失败: {en.stdout + en.stderr}"

    custom_model = "/tmp/test-custom-lfm2.5.gguf"
    sandbox.write_config(
        "\n[plugins.config.memory-distill]\n"
        f'model_path = "{custom_model}"\n'
        'write_mode = "auto"\n'
        "auto_consolidate_every = 5\n"
    )

    tool_name = "mcp__plugin:memory-distill@inline:memory-distill__memory_distill_status"
    script = mock_script(
        [
            json.dumps({"type": "tool_call", "name": tool_name, "args": {}}),
            '{"type":"text","text":"memory-distill checked"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "检查沉淀插件状态"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert ends and ends[0]["is_error"] is False, f"MCP 工具调用失败: {ends}"
    tool_text = "".join(
        b.get("text", "")
        for b in ends[0].get("output", {}).get("content", [])
        if isinstance(b, dict)
    )
    payload = json.loads(tool_text)
    assert payload["write_mode"] == "auto", f"config.toml write_mode 未透传: {payload}"
    assert payload["auto_consolidate_every"] == 5
    assert payload["engine"]["model_path"] == custom_model

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"


def test_memory_distill_多架构归档打包直装与工具调用全链路(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """含多架构 bin/<triple>/ 的独立 .tar.gz 包直接安装、按当前宿主架构解析并调用 MCP 工具。"""
    require_binary()
    host_triple = _host_target_triple()
    staged = _stage_memory_distill_plugin(sandbox, tmp_path, arch_subdir=host_triple)

    # 同一包内混入另一架构假二进制，验证不会被误选。
    other_triple = (
        "x86_64-unknown-linux-gnu"
        if host_triple != "x86_64-unknown-linux-gnu"
        else "aarch64-apple-darwin"
    )
    other_dir = staged / "bin" / other_triple
    other_dir.mkdir(parents=True, exist_ok=True)
    (other_dir / "zhuye-memory-distill-server").write_text("not-for-host", encoding="utf-8")
    (other_dir / "zhuye-memory-distill-hook").write_text("not-for-host", encoding="utf-8")

    archive_path = tmp_path / f"zhuye-plugin-memory-distill-0.1.0-universal.tar.gz"
    with tarfile.open(archive_path, "w:gz") as tf:
        tf.add(staged, arcname="memory-distill")

    inst = run_cli(sandbox, "plugin", "install", str(archive_path), timeout=60)
    assert inst.returncode == 0, f"tar.gz 直装失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "memory-distill@inline", timeout=30)
    assert en.returncode == 0, f"enable 失败: {en.stdout + en.stderr}"

    tool_name = "mcp__plugin:memory-distill@inline:memory-distill__memory_distill_status"
    script = mock_script(
        [
            json.dumps({"type": "tool_call", "name": tool_name, "args": {}}),
            '{"type":"text","text":"universal archive ok"}',
        ]
    )
    with serve_session(
        args=["--full-auto"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "多架构归档直装自检"}]},
            timeout=DRAIN_TIMEOUT,
        )

    ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
    assert ends and ends[0]["is_error"] is False, f"多架构包 MCP 工具调用失败: {ends}"
    tool_text = "".join(
        b.get("text", "")
        for b in ends[0].get("output", {}).get("content", [])
        if isinstance(b, dict)
    )
    payload = json.loads(tool_text)
    assert payload["write_mode"] == "staging"
    assert payload["engine"]["compiled_local_llm"] is False

    completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
    assert completes and completes[0]["status"] == "success"
