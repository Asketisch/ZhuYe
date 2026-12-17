"""能力覆盖层 · code-search 代码索引检索插件全链路（Remote / Local / Degraded）。

直接驱动真实编译产物（`zhuye-code-search-server` 与 `zhuye`），断言到**字段级**：
1. 降级态 stdio wire：`initialize` / `tools/list`（8 工具 + `annotations.readOnlyHint`）/
   `tools/call` 统一 `isError` 含修复指引 / `ping` / stdin EOF 退出；
2. Remote 模式全流程：本地 mock HTTP `coidx-http-server`，校验 7 只读工具（隐藏 `code_index_repo`）、
   base64 行解码、默认 `repo`/`branch` 作用域与括号保护、Bearer 仅发给 `/api/admin/branches`、
   `code_status` 聚合且不泄露 `admin_token`；
3. 插件安装启用与 `zhuye serve` 透传：`zhuye plugin install` + `enable` +
   `[plugins.config.code-search]` 透传到 MCP Server，并在 mock 回合内实际调用工具与激活 Skill；
4. Local 模式真 `coidx` 联调（当宿主或 `ZHUYE_TEST_COIDX_BIN_DIR` 存在真二进制时执行，
   否则 skip 以保证无外部二进制的 CI 稳定通过）。
"""

from __future__ import annotations

import base64
import json
import os
import platform
import shutil
import subprocess
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from wire import DRAIN_TIMEOUT, ROOT, Sandbox, ZHUYE_BIN, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")

PROTOCOL_VERSION = "2025-06-18"
ALL_TOOLS = [
    "code_search",
    "code_symbol_search",
    "code_read_file",
    "code_list_files",
    "code_list_repos",
    "code_list_branches",
    "code_status",
    "code_index_repo",
]
READ_ONLY_TOOLS = [t for t in ALL_TOOLS if t != "code_index_repo"]


def _plugin_bin(name: str) -> Path:
    """定位与被测 zhuye 同目录的插件二进制（由 tests/run_all.sh 构建）。"""
    zhuye_bin = Path(os.environ.get("ZHUYE_BIN", str(ZHUYE_BIN))).resolve()
    target = zhuye_bin.parent / name
    if not target.is_file():
        pytest.skip(
            f"缺少插件二进制:{target}(先跑 tests/run_all.sh 或 cargo build -p code-search --bins)"
        )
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


def _stage_code_search_plugin(tmp_path: Path) -> Path:
    """将 tests/fixtures/plugins/code-search 复制到临时目录并放入对应架构可执行文件。"""
    src_dir = ROOT / "tests" / "fixtures" / "plugins" / "code-search"
    assert src_dir.is_dir(), f"插件目录缺失:{src_dir}"
    staged = tmp_path / "staged-code-search"
    if staged.exists():
        shutil.rmtree(staged)
    shutil.copytree(src_dir, staged, ignore=shutil.ignore_patterns("bin"))
    triple = _host_target_triple()
    bin_dir = staged / "bin" / triple
    bin_dir.mkdir(parents=True, exist_ok=True)
    exe_ext = ".exe" if sys.platform == "win32" else ""
    src_bin = _plugin_bin(f"zhuye-code-search-server{exe_ext}")
    dst_bin = bin_dir / f"zhuye-code-search-server{exe_ext}"
    shutil.copy2(src_bin, dst_bin)
    dst_bin.chmod(0o755)
    return staged


class _McpStdioSession:
    """与 zhuye-code-search-server 的行分隔 JSON-RPC 会话。"""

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
                raise RuntimeError(f"server stdout EOF: {err[:600]}")
            resp = json.loads(line)
            if resp.get("id") == req_id:
                return resp

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)


class _MockCoidxHttpServer:
    """进程内 mock coidx-http-server（零外网依赖）。"""

    def __init__(self, admin_token: str = "tok-test-999") -> None:
        self.admin_token = admin_token
        self.requests: list[tuple[str, str, dict[str, str], str]] = []
        parent = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _send_json(self, code: int, obj: Any) -> None:
                raw = json.dumps(obj).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                headers = {k.lower(): v for k, v in self.headers.items()}
                parent.requests.append(("GET", self.path, headers, ""))
                if parsed.path == "/healthz":
                    self._send_json(200, {"status": "ok"})
                elif parsed.path == "/about":
                    self._send_json(200, {"shards": 3, "docs": 128})
                elif parsed.path == "/api/repos":
                    self._send_json(
                        200,
                        {"repos": [{"name": "acme/core", "commits": ["abc1234", "def5678"]}]},
                    )
                elif parsed.path == "/api/file":
                    qs = urllib.parse.parse_qs(parsed.query)
                    self._send_json(
                        200,
                        {
                            "Repo": qs.get("repo", ["?"])[0],
                            "Path": qs.get("path", ["?"])[0],
                            "Branch": qs.get("branch", [None])[0],
                            "Commit": "deadbeef123456",
                            "Size": 25,
                            "Offset": 0,
                            "Content": "pub fn indexed_fn() {}\n",
                            "Truncated": False,
                        },
                    )
                elif parsed.path == "/api/dir":
                    qs = urllib.parse.parse_qs(parsed.query)
                    self._send_json(
                        200,
                        {
                            "Repo": qs.get("repo", ["?"])[0],
                            "Dir": qs.get("dir", [""])[0],
                            "Total": 2,
                            "Dirs": ["crates/"],
                            "Files": ["Cargo.toml", "src/lib.rs"],
                            "Truncated": False,
                        },
                    )
                elif parsed.path == "/api/admin/branches":
                    if headers.get("authorization") != f"Bearer {parent.admin_token}":
                        self._send_json(401, {"Error": "unauthorized"})
                        return
                    self._send_json(
                        200,
                        {
                            "branches": [
                                {
                                    "repo": 0,
                                    "repo_name": "acme/core",
                                    "branch": "main",
                                    "commit_sha": "deadbeef",
                                    "indexed": True,
                                }
                            ]
                        },
                    )
                else:
                    self._send_json(404, {"Error": "not found"})

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length).decode("utf-8") if length else ""
                headers = {k.lower(): v for k, v in self.headers.items()}
                parent.requests.append(("POST", self.path, headers, raw))
                if self.path == "/api/search":
                    b64 = base64.b64encode(b"pub fn indexed_fn() {}").decode("ascii")
                    self._send_json(
                        200,
                        {
                            "Result": {
                                "FileCount": 1,
                                "Files": [
                                    {
                                        "FileName": "src/lib.rs",
                                        "Repository": "acme/core",
                                        "Language": "Rust",
                                        "Branches": ["main"],
                                        "LineMatches": [
                                            {
                                                "LineNumber": 7,
                                                "Line": b64,
                                                "FileName": False,
                                            }
                                        ],
                                    }
                                ],
                            },
                            "Page": {
                                "offset": 0,
                                "limit": 30,
                                "returned": 1,
                                "total": 1,
                                "partial": False,
                                "next_offset": None,
                            },
                        },
                    )
                else:
                    self._send_json(404, {"Error": "not found"})

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self) -> _MockCoidxHttpServer:
        self._thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


def test_code_search_degraded_wire_protocol(sandbox: Sandbox) -> None:
    """降级态：无远程地址且隔离 PATH 后启动不崩，8 工具全带注解并返修复提示。"""
    server_bin = _plugin_bin("zhuye-code-search-server")
    env = sandbox.env(
        extra={
            "PATH": "",
            "ZHUYE_PLUGIN_CONFIG_JSON": json.dumps({"mode": "auto"}),
        }
    )
    session = _McpStdioSession(server_bin, env, sandbox.cwd)
    try:
        init = session.call("initialize", {"protocolVersion": PROTOCOL_VERSION})["result"]
        assert init["protocolVersion"] == PROTOCOL_VERSION
        assert init["serverInfo"]["name"] == "zhuye-code-search"
        assert init["capabilities"]["tools"] == {"listChanged": False}

        tools = session.call("tools/list")["result"]["tools"]
        names = [t["name"] for t in tools]
        assert names == ALL_TOOLS
        for tool in tools:
            expected_ro = tool["name"] != "code_index_repo"
            assert tool["annotations"]["readOnlyHint"] is expected_ro

        res = session.call(
            "tools/call", {"name": "code_search", "arguments": {"query": "main"}}
        )["result"]
        assert res["isError"] is True
        text = res["content"][0]["text"]
        assert "base_url" in text
        assert "build_code_search_plugin.sh" in text

        assert session.call("ping")["result"] == {}
    finally:
        session.close()
    assert session.proc.returncode == 0


def test_code_search_remote_mode_mock_http_wire(sandbox: Sandbox) -> None:
    """Remote 模式：隐藏建库工具、解码 base64 行、注入默认仓库并保护 Bearer 边界。"""
    server_bin = _plugin_bin("zhuye-code-search-server")
    with _MockCoidxHttpServer() as mock_srv:
        cfg = {
            "mode": "remote",
            "base_url": mock_srv.base_url,
            "admin_token": mock_srv.admin_token,
            "default_repo": "acme/core",
            "default_branch": "main",
        }
        env = sandbox.env(extra={"ZHUYE_PLUGIN_CONFIG_JSON": json.dumps(cfg)})
        session = _McpStdioSession(server_bin, env, sandbox.cwd)
        try:
            session.call("initialize", {"protocolVersion": PROTOCOL_VERSION})
            tools = session.call("tools/list")["result"]["tools"]
            assert [t["name"] for t in tools] == READ_ONLY_TOOLS

            # 1. code_search（验证 OR 括号包裹 + base64 行解码）
            search_res = session.call(
                "tools/call",
                {"name": "code_search", "arguments": {"query": "foo OR bar"}},
            )["result"]
            assert search_res["isError"] is False
            search_text = search_res["content"][0]["text"]
            assert "pub fn indexed_fn() {}" in search_text
            assert "repo:^acme/core$ branch:^main$ (foo OR bar)" in search_text

            # 2. code_symbol_search
            sym_res = session.call(
                "tools/call",
                {"name": "code_symbol_search", "arguments": {"pattern": "indexed_fn", "lang": "rust"}},
            )["result"]
            assert sym_res["isError"] is False
            assert "sym:indexed_fn" in sym_res["content"][0]["text"]

            # 3. code_read_file + code_list_files + code_list_repos + code_list_branches + code_status
            read_res = session.call(
                "tools/call",
                {"name": "code_read_file", "arguments": {"path": "src/lib.rs"}},
            )["result"]
            assert read_res["isError"] is False
            assert "pub fn indexed_fn() {}" in read_res["content"][0]["text"]

            dir_res = session.call(
                "tools/call",
                {"name": "code_list_files", "arguments": {"depth": 1}},
            )["result"]
            assert "Cargo.toml" in dir_res["content"][0]["text"]

            repos_res = session.call(
                "tools/call", {"name": "code_list_repos", "arguments": {}}
            )["result"]
            assert "acme/core" in repos_res["content"][0]["text"]

            branches_res = session.call(
                "tools/call", {"name": "code_list_branches", "arguments": {}}
            )["result"]
            assert "deadbeef" in branches_res["content"][0]["text"]

            status_res = session.call(
                "tools/call", {"name": "code_status", "arguments": {}}
            )["result"]
            status_obj = json.loads(status_res["content"][0]["text"])
            assert status_obj["mode"] == "remote"
            assert status_obj["shards"] == 3
            assert status_obj["docs"] == 128
            assert status_obj["has_admin_token"] is True
            assert mock_srv.admin_token not in status_res["content"][0]["text"]

            # 4. Remote 下调用 code_index_repo 明确拒绝
            idx_res = session.call(
                "tools/call",
                {"name": "code_index_repo", "arguments": {"dir": str(sandbox.cwd)}},
            )["result"]
            assert idx_res["isError"] is True
        finally:
            session.close()

        # 验证非 admin 请求绝不外发 Authorization 头
        search_reqs = [r for r in mock_srv.requests if r[1] == "/api/search"]
        assert search_reqs and "authorization" not in search_reqs[0][2]


def test_code_search_插件安装配置透传与serve回合执行(
    serve_session, mock_script, sandbox: Sandbox, tmp_path: Path
) -> None:
    """install + enable + [plugins.config.code-search] 透传进 MCP Server 并在回合内调通。"""
    require_binary()
    staged = _stage_code_search_plugin(tmp_path)

    inst = run_cli(sandbox, "plugin", "install", str(staged), timeout=60)
    assert inst.returncode == 0, f"install 失败: {inst.stdout + inst.stderr}"
    en = run_cli(sandbox, "plugin", "enable", "code-search@inline", timeout=30)
    assert en.returncode == 0, f"enable 失败: {en.stdout + en.stderr}"

    with _MockCoidxHttpServer() as mock_srv:
        sandbox.write_config(
            "\n[plugins.config.code-search]\n"
            'mode = "remote"\n'
            f'base_url = "{mock_srv.base_url}"\n'
            'default_repo = "acme/core"\n'
        )

        status_tool = "mcp__plugin:code-search@inline:code-search__code_status"
        search_tool = "mcp__plugin:code-search@inline:code-search__code_search"
        script = mock_script(
            [
                json.dumps({"type": "tool_call", "name": status_tool, "args": {}}),
                json.dumps(
                    {
                        "type": "tool_call",
                        "name": search_tool,
                        "args": {"query": "indexed_fn"},
                    }
                ),
                '{"type":"text","text":"code-search plugin verified"}',
            ]
        )
        with serve_session(
            args=["--full-auto"],
            env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
        ) as s:
            evs = s.submit(
                {"type": "user_input", "items": [{"type": "text", "text": "使用索引搜索"}]},
                timeout=DRAIN_TIMEOUT,
            )

        ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
        assert len(ends) == 2, f"应有两次工具执行完成: {ends}"
        assert ends[0]["is_error"] is False, f"code_status 失败: {ends[0]}"
        status_txt = "".join(
            b.get("text", "")
            for b in ends[0].get("output", {}).get("content", [])
            if isinstance(b, dict)
        )
        assert json.loads(status_txt)["base_url"] == mock_srv.base_url

        assert ends[1]["is_error"] is False, f"code_search 失败: {ends[1]}"
        search_txt = "".join(
            b.get("text", "")
            for b in ends[1].get("output", {}).get("content", [])
            if isinstance(b, dict)
        )
        assert "pub fn indexed_fn() {}" in search_txt

        completes = [e["msg"] for e in evs if e["msg"]["type"] == "turn_complete"]
        assert completes and completes[0]["status"] == "success"


def test_code_search_local_mode_with_real_coidx_binaries(
    sandbox: Sandbox, tmp_path: Path
) -> None:
    """使用本机真实 coidx 二进制验证 Local 模式（空目录启动 → 建库 → 搜索 → 读文件）。"""
    coidx_dir = Path(
        os.environ.get("ZHUYE_TEST_COIDX_BIN_DIR", "/Users/admin/Code/coidx/target/release")
    )
    if not (coidx_dir / "coidx-mcp-server").is_file() or not (
        coidx_dir / "coidx-build-index"
    ).is_file():
        pytest.skip(f"本机未找到真实 coidx 二进制 ({coidx_dir})，跳过真实建库联调")

    server_bin = _plugin_bin("zhuye-code-search-server")
    corpus = tmp_path / "sample-repo"
    (corpus / "src").mkdir(parents=True)
    (corpus / "src" / "lib.rs").write_text(
        "/// 演示函数\npub fn compute_trigram_score(n: u32) -> u32 {\n    n * 42\n}\n",
        encoding="utf-8",
    )
    index_dir = tmp_path / "missing-index-dir"  # 故意指向尚不存在的目录验证自动创建

    cfg = {
        "mode": "local",
        "bin_dir": str(coidx_dir),
        "index_dir": str(index_dir),
    }
    env = sandbox.env(extra={"ZHUYE_PLUGIN_CONFIG_JSON": json.dumps(cfg)})
    session = _McpStdioSession(server_bin, env, sandbox.cwd)
    try:
        init = session.call("initialize", {"protocolVersion": PROTOCOL_VERSION})["result"]
        assert init["protocolVersion"] == PROTOCOL_VERSION

        tools = session.call("tools/list")["result"]["tools"]
        names = [t["name"] for t in tools]
        assert names == ALL_TOOLS
        assert "file_log" not in names and "diff" not in names

        # 1. 本地索引目录自动创建 & 空库 status 不崩
        st0 = json.loads(
            session.call("tools/call", {"name": "code_status", "arguments": {}})["result"][
                "content"
            ][0]["text"]
        )
        assert st0["mode"] == "local"
        assert st0["index_dir_exists"] is True
        assert st0["zrs_shards"] == 0

        # 2. 触发本地建库并验证热重载可立即搜到
        idx_res = session.call(
            "tools/call",
            {
                "name": "code_index_repo",
                "arguments": {"dir": str(corpus), "name": "demo/sample"},
            },
        )["result"]
        assert idx_res.get("isError", False) is False, f"建库失败: {idx_res}"

        repos_res = session.call(
            "tools/call", {"name": "code_list_repos", "arguments": {}}
        )["result"]
        assert "demo/sample" in repos_res["content"][0]["text"]

        search_res = session.call(
            "tools/call",
            {
                "name": "code_search",
                "arguments": {"query": "compute_trigram_score", "repo": "demo/sample"},
            },
        )["result"]
        assert search_res.get("isError", False) is False
        assert "compute_trigram_score" in search_res["content"][0]["text"]

        sym_res = session.call(
            "tools/call",
            {
                "name": "code_symbol_search",
                "arguments": {"pattern": "compute_trigram_score", "repo": "demo/sample"},
            },
        )["result"]
        assert sym_res.get("isError", False) is False
        assert "src/lib.rs" in sym_res["content"][0]["text"]

        read_res = session.call(
            "tools/call",
            {
                "name": "code_read_file",
                "arguments": {"repo": "demo/sample", "path": "src/lib.rs", "line": 2, "line_end": 3},
            },
        )["result"]
        assert read_res.get("isError", False) is False
        assert "n * 42" in read_res["content"][0]["text"]
    finally:
        session.close()
