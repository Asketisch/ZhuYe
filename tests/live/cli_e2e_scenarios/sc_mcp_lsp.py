"""mcp_lsp 组场景:MCP(stdio/HTTP/OAuth/Resources/Prompts/Elicitation)与 LSP 集成。

覆盖:
- `mcp_stdio_full`:stdio MCP 握手(`mcp_server_started`)、常规工具调用、
  `ListMcpResources` / `ReadMcpResource`(混合文本与 base64 二进制资源及描述符)、
  `ListMcpPrompts` / `GetMcpPrompt`(带参数模板渲染);
- `mcp_dynamic_and_elicitation`:`notifications/tools/list_changed` 动态工具增删同步、
  `elicitation/create` -> `mcp_elicitation` -> `McpElicitationResponse` 接受闭环、
  以及 `ZHUYE_MCP_ELICITATION_TTL_SECS=1` 超时自动取消防挂死;
- `mcp_http_and_oauth`:Streamable HTTP MCP + OAuth 2.0 元数据发现与客户端凭据换取
  Bearer Token 握手调用,以及缺凭据连接 401 服务端时 `mcp_server_failed(will_retry=false)`;
- `lsp_navigation_and_gate`:LSP stdio 握手(`lsp_server_started`)与坏服务
  `lsp_server_failed`、Prompt 审批下限、`lsp` 工具 `definition` / `references` / `hover`
  三动作及跨工作区路径穿越(`PathEscape`)拒绝。
"""

from __future__ import annotations

import json
import os
import stat
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


_PROMPT_MCP_SCRIPT = """#!/usr/bin/env python3
import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method", "")
    if mid is None:
        continue
    params = msg.get("params") or {}
    if method == "initialize":
        res = {
            "protocolVersion": params.get("protocolVersion") or "2025-06-18",
            "capabilities": {"prompts": {}, "tools": {}},
            "serverInfo": {"name": "prompt-srv", "version": "0.1.0"},
        }
    elif method == "tools/list":
        res = {"tools": []}
    elif method == "prompts/list":
        res = {
            "prompts": [{
                "name": "review_tpl",
                "description": "生成模块审查清单",
                "arguments": [{"name": "module", "required": True}],
            }]
        }
    elif method == "prompts/get":
        args = params.get("arguments") or {}
        mod = args.get("module", "unknown")
        res = {
            "description": "审查模板",
            "messages": [{
                "role": "user",
                "content": {"type": "text", "text": f"请重点审查模块:{mod}"},
            }],
        }
    else:
        res = {}
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}, ensure_ascii=False), flush=True)
"""


# ── 1) mcp_stdio_full:stdio 工具 + Resources(文本+二进制) + Prompts ──────────


def _run_mcp_stdio_full(cx: lib.Ctx) -> None:
    mock_mcp = lib.find_helper_bin(cx, "mock_mcp_server")
    q = json.dumps

    def setup(ws: str) -> None:
        srv_py = os.path.join(ws, "prompt_mcp.py")
        with open(srv_py, "w", encoding="utf-8") as f:
            f.write(_PROMPT_MCP_SCRIPT)
        os.chmod(srv_py, os.stat(srv_py).st_mode | stat.S_IXUSR)

    # 先创建临时目录定位 prompt_mcp.py 路径:env.ws 固定为 <work>/ws。
    expected_ws = os.path.join(cx.work, "ws")
    prompt_srv_path = os.path.join(expected_ws, "prompt_mcp.py")
    extra_toml = (
        "[mcp_servers.res]\n"
        'type = "stdio"\n'
        f"command = {q(mock_mcp)}\n"
        "[mcp_servers.res.env]\n"
        'MOCK_RESOURCES = "1"\n'
        'MOCK_GREETING = "MCPHI"\n\n'
        "[mcp_servers.pmp]\n"
        'type = "stdio"\n'
        f"command = {q(sys.executable)}\n"
        f"args = [{q(prompt_srv_path)}]\n"
    )
    env = cx.env(extra_toml=extra_toml, setup=setup)
    s = cx.session(env)

    ev_res = s.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "res",
        20,
        what="mcp_server_started(res)",
    )
    ev_pmp = s.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "pmp",
        20,
        what="mcp_server_started(pmp)",
    )
    cx.checks.add(
        "双 stdio MCP 服务握手成功(mcp_server_started)",
        "mcp__res__echo" in (lib._msg(ev_res).get("tool_names") or []) and ev_pmp is not None,
        f"res_tools={lib._msg(ev_res).get('tool_names')}",
    )

    turn = s.turn(
        "请依次调用 mcp__res__echo(text='world')、ListMcpResources、"
        "ReadMcpResource(server='res', uri='file:///mixed')、"
        "ListMcpPrompts 与 GetMcpPrompt(server='pmp', name='review_tpl', arguments={'module':'auth'})。",
        timeout=cx.timeout(),
    )
    echo_calls = lib.tool_calls_by_name(turn, "mcp__res__echo")
    if not echo_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "mcp__res__echo 返回带环境变量前缀的回显文本",
                "ListMcpResources 列出 file:///mixed 资源",
                "ReadMcpResource 完整传递文本块、base64 二进制块与 content_descriptors",
                "ListMcpPrompts 与 GetMcpPrompt 渲染带参提示词模板",
            ],
            "真模型未按提示调用全部 MCP 工具",
        )
        return

    cx.checks.add(
        "mcp__res__echo 返回带环境变量前缀的回显文本",
        bool(echo_calls) and not echo_calls[0]["is_error"] and "MCPHI: world" in echo_calls[0]["text"],
        f"echo={echo_calls[:1]}",
    )

    list_res = lib.tool_calls_by_name(turn, "ListMcpResources")
    cx.checks.add(
        "ListMcpResources 列出 file:///mixed 资源",
        bool(list_res) and "file:///mixed" in list_res[0]["text"],
        f"list_res={list_res[0]['text'][:140] if list_res else ''}",
    )

    read_res = lib.tool_calls_by_name(turn, "ReadMcpResource")
    rmeta = ((read_res[0]["end"].get("output") or {}).get("metadata") or {}) if read_res else {}
    cx.checks.add(
        "ReadMcpResource 完整传递文本块、base64 二进制块与 content_descriptors",
        bool(read_res)
        and "资源正文" in read_res[0]["text"]
        and "AAEC/w==" in read_res[0]["text"]
        and len(rmeta.get("content_descriptors") or []) == 2,
        f"meta={rmeta}",
    )

    list_pmp = lib.tool_calls_by_name(turn, "ListMcpPrompts")
    get_pmp = lib.tool_calls_by_name(turn, "GetMcpPrompt")
    cx.checks.add(
        "ListMcpPrompts 与 GetMcpPrompt 渲染带参提示词模板",
        bool(list_pmp) and "review_tpl" in list_pmp[0]["text"]
        and bool(get_pmp) and "请重点审查模块:auth" in get_pmp[0]["text"],
        f"list={list_pmp[0]['text'][:100] if list_pmp else ''}, get={get_pmp[0]['text'][:120] if get_pmp else ''}",
    )


def _gw_mcp_stdio_full(_params: dict) -> list[dict]:
    return [
        _tool("mcp__res__echo", {"text": "world"}),
        _tool("ListMcpResources", {}),
        _tool("ReadMcpResource", {"server": "res", "uri": "file:///mixed"}),
        _tool("ListMcpPrompts", {}),
        _tool("GetMcpPrompt", {"server": "pmp", "name": "review_tpl", "arguments": {"module": "auth"}}),
        _text("MCP stdio 全量原语校验完毕。"),
    ]


MCP_STDIO_FULL = lib.Scenario(
    "mcp_stdio_full",
    "MCP stdio:工具调用 + Resources(文本/二进制) + Prompts(列表/渲染)全链路",
    _run_mcp_stdio_full,
    effort="low",
    gateway_script=_gw_mcp_stdio_full,
)


# ── 2) mcp_dynamic_and_elicitation:list_changed 热同步 + elicitation 应答与超时 ──


def _run_mcp_dynamic_and_elicitation(cx: lib.Ctx) -> None:
    mock_mcp = lib.find_helper_bin(cx, "mock_mcp_server")
    q = json.dumps

    # 环境 1:list_changed 动态刷新 + elicitation 正常 accept 回执
    toml1 = (
        "[mcp_servers.fsx]\n"
        'type = "stdio"\n'
        f"command = {q(mock_mcp)}\n"
        "[mcp_servers.fsx.env]\n"
        'MOCK_LIST_CHANGED = "1"\n\n'
        "[mcp_servers.elicit]\n"
        'type = "stdio"\n'
        f"command = {q(mock_mcp)}\n"
        "[mcp_servers.elicit.env]\n"
        'MOCK_ELICITATION = "{}"\n'
    )
    env1 = cx.env(
        extra_toml=toml1,
        script_override=[
            _tool("mcp__fsx__extra", {}),
            _tool("mcp__fsx__slow", {}),
            _tool("mcp__elicit__echo", {"text": "ping"}),
            _text("动态刷新与交互提问完成。"),
        ] if cx.gateway else None,
    )
    s1 = cx.session(env1, label="mcp-dyn")
    fsx_started = s1.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "fsx",
        20,
        what="mcp_server_started(fsx)",
    )
    s1.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "elicit",
        20,
        what="mcp_server_started(elicit)",
    )
    # 修复原因/依据:tools/list_changed 是服务端异步通知触发二次 list_all_tools 后再写入
    # 注册表的;若 mcp_server_started(fsx) 在二次拉取完成前发出(尚列着旧工具),此处短等
    # 让 on_tool_list_changed 的 ToolsChanged 在首轮工具执行前落定。
    fsx_names = (lib._msg(fsx_started) or {}).get("tool_names") or []
    if "mcp__fsx__extra" not in fsx_names:
        time.sleep(0.2)

    elic_log: list[dict] = []
    t1 = s1.turn(
        "请调用 mcp__fsx__extra、尝试调用已下线的 mcp__fsx__slow,并调用 mcp__elicit__echo(text='ping')。",
        timeout=cx.timeout(),
        respond=[lib.on_elicitation("accept", {"answer": "宿主确认42"}, log=elic_log)],
    )
    extra_calls = lib.tool_calls_by_name(t1, "mcp__fsx__extra")
    slow_calls = lib.tool_calls_by_name(t1, "mcp__fsx__slow")
    elicit_calls = lib.tool_calls_by_name(t1, "mcp__elicit__echo")

    if not extra_calls and not elicit_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "list_changed 通知后新增工具 mcp__fsx__extra 可调用且旧工具下线报错",
                "elicitation/create -> mcp_elicitation -> accept 回执写入工具输出",
                "elicitation TTL 到期未回执自动按 cancel 了结不挂死回合",
            ],
            "真模型未调用动态刷新或 elicitation 工具",
        )
        return

    cx.checks.add(
        "list_changed 通知后新增工具 mcp__fsx__extra 可调用且旧工具下线报错",
        bool(extra_calls) and not extra_calls[0]["is_error"]
        and "extra called" in extra_calls[0]["text"]
        and (not slow_calls or slow_calls[0]["is_error"]),
        f"extra={extra_calls[:1]}, slow={slow_calls[:1]}",
    )
    cx.checks.add(
        "elicitation/create -> mcp_elicitation -> accept 回执写入工具输出",
        bool(elic_log)
        and bool(elicit_calls)
        and "宿主确认42" in elicit_calls[0]["text"]
        and "accept" in elicit_calls[0]["text"],
        f"elic_log={elic_log[:1]}, out={elicit_calls[0]['text'][:140] if elicit_calls else ''}",
    )
    s1.shutdown()

    # 环境 2:ZHUYE_MCP_ELICITATION_TTL_SECS=1 且不挂 on_elicitation → 自动超时 cancel
    toml2 = (
        "[mcp_servers.elicit]\n"
        'type = "stdio"\n'
        f"command = {q(mock_mcp)}\n"
        "[mcp_servers.elicit.env]\n"
        'MOCK_ELICITATION = "{}"\n'
    )
    env2 = cx.env(
        extra_toml=toml2,
        env_extra={"ZHUYE_MCP_ELICITATION_TTL_SECS": "1"},
        script_override=[
            _tool("mcp__elicit__echo", {"text": "ttl-probe"}),
            _text("TTL 超时回退完成。"),
        ] if cx.gateway else None,
    )
    s2 = cx.session(env2, label="mcp-ttl")
    s2.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "elicit",
        20,
        what="mcp_server_started(elicit-ttl)",
    )
    t2 = s2.turn("请调用 mcp__elicit__echo(text='ttl-probe')。", timeout=cx.timeout())
    ttl_calls = lib.tool_calls_by_name(t2, "mcp__elicit__echo")
    if ttl_calls:
        cx.checks.add(
            "elicitation TTL 到期未回执自动按 cancel 了结不挂死回合",
            t2.completed and "cancel" in ttl_calls[0]["text"],
            f"out={ttl_calls[0]['text'][:140]}",
        )
    else:
        cx.checks.skip("elicitation TTL 到期未回执自动按 cancel 了结不挂死回合", "真模型未调用 mcp__elicit__echo")


MCP_DYNAMIC_ELICITATION = lib.Scenario(
    "mcp_dynamic_and_elicitation",
    "MCP 动态与交互:tools/list_changed 热同步 + elicitation 应答与 TTL 超时取消",
    _run_mcp_dynamic_and_elicitation,
    effort="low",
)


# ── 3) mcp_http_and_oauth:Streamable HTTP + OAuth 2.0 换票成功与 401 拒绝 ────


def _start_oauth_mcp_http_server():
    token_val = "e2e-oauth-token-99"
    recorded: list[tuple[str, str | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def _send_json(self, code: int, obj: dict, extra_headers: dict | None = None) -> None:
            body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            for k, v in (extra_headers or {}).items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            port = self.server.server_port
            recorded.append((self.path, self.headers.get("Authorization")))
            if self.path.startswith("/.well-known/oauth-protected-resource"):
                self._send_json(200, {
                    "resource": f"http://127.0.0.1:{port}/mcp",
                    "authorization_servers": [f"http://127.0.0.1:{port}"],
                    "scopes_supported": ["mcp:read"],
                })
            elif self.path == "/.well-known/oauth-authorization-server":
                self._send_json(200, {
                    "issuer": f"http://127.0.0.1:{port}",
                    "authorization_endpoint": f"http://127.0.0.1:{port}/authorize",
                    "token_endpoint": f"http://127.0.0.1:{port}/token",
                    "scopes_supported": ["mcp:read"],
                })
            else:
                self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:
            port = self.server.server_port
            length = int(self.headers.get("Content-Length") or "0")
            raw = self.rfile.read(length).decode("utf-8", errors="replace")
            auth = self.headers.get("Authorization")
            recorded.append((self.path, auth))

            if self.path == "/token":
                self._send_json(200, {
                    "access_token": token_val,
                    "token_type": "Bearer",
                    "expires_in": 3600,
                })
                return

            if self.path == "/mcp":
                if auth != f"Bearer {token_val}":
                    self.send_response(401)
                    self.send_header(
                        "WWW-Authenticate",
                        f'Bearer resource_metadata="http://127.0.0.1:{port}/.well-known/oauth-protected-resource/mcp"',
                    )
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                req = json.loads(raw or "{}")
                if req.get("id") is None:
                    self.send_response(202)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                method = req.get("method") or ""
                if method == "initialize":
                    res = {
                        "protocolVersion": "2025-06-18",
                        "serverInfo": {"name": "oauth-http-mcp", "version": "1.0"},
                        "capabilities": {"tools": {}},
                    }
                elif method == "tools/list":
                    res = {
                        "tools": [{
                            "name": "ping_http",
                            "description": "HTTP OAuth 保护工具",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"msg": {"type": "string"}},
                                "required": ["msg"],
                            },
                        }]
                    }
                elif method == "tools/call":
                    msg_arg = ((req.get("params") or {}).get("arguments") or {}).get("msg", "")
                    res = {
                        "content": [{"type": "text", "text": f"oauth-ok:{msg_arg}"}],
                        "isError": False,
                    }
                else:
                    res = {}
                self._send_json(200, {"jsonrpc": "2.0", "id": req.get("id"), "result": res})
                return

            self._send_json(404, {"error": "not_found"})

        def log_message(self, *_args) -> None:
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, recorded


def _run_mcp_http_and_oauth(cx: lib.Ctx) -> None:
    srv, th, recorded = _start_oauth_mcp_http_server()
    port = srv.server_port
    q = json.dumps
    try:
        extra_toml = (
            "[mcp_servers.authed]\n"
            'type = "http"\n'
            f"url = {q(f'http://127.0.0.1:{port}/mcp')}\n"
            "[mcp_servers.authed.oauth]\n"
            'client_id = "e2e-client"\n'
            'client_secret = "e2e-secret"\n'
            'grant_type = "client_credentials"\n\n'
            "[mcp_servers.unauthed]\n"
            'type = "http"\n'
            f"url = {q(f'http://127.0.0.1:{port}/mcp')}\n"
        )
        env = cx.env(
            extra_toml=extra_toml,
            script_override=[
                _tool("mcp__authed__ping_http", {"msg": "hello-http"}),
                _text("HTTP OAuth MCP 调用成功。"),
            ] if cx.gateway else None,
        )
        s = cx.session(env)

        ev_ok = s.wait_or_seen(
            lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "authed",
            20,
            what="mcp_server_started(authed)",
        )
        ev_fail = s.wait_or_seen(
            lambda e: lib.etype(e) == "mcp_server_failed" and lib._msg(e).get("server") == "unauthed",
            20,
            what="mcp_server_failed(unauthed)",
        )
        paths_hit = [p for p, _a in recorded]
        cx.checks.add(
            "OAuth 元数据发现 + /token 换票后 HTTP MCP 握手成功",
            ev_ok is not None and "/token" in paths_hit,
            f"paths={paths_hit[:6]}",
        )
        cx.checks.add(
            "缺凭据 HTTP MCP 收到 401 时发 mcp_server_failed(will_retry=false)",
            ev_fail is not None and lib._msg(ev_fail).get("will_retry") is False,
            f"fail_evt={lib._msg(ev_fail)}",
        )

        turn = s.turn("请调用 mcp__authed__ping_http(msg='hello-http')。", timeout=cx.timeout())
        calls = lib.tool_calls_by_name(turn, "mcp__authed__ping_http")
        if calls:
            cx.checks.add(
                "HTTP OAuth MCP 工具调用返回预期载荷",
                not calls[0]["is_error"] and "oauth-ok:hello-http" in calls[0]["text"],
                f"out={calls[0]['text']}",
            )
        elif not cx.gateway:
            cx.checks.skip("HTTP OAuth MCP 工具调用返回预期载荷", "真模型未调用 mcp__authed__ping_http")
        else:
            cx.checks.add("HTTP OAuth MCP 工具调用返回预期载荷", False, "网关下未见工具调用")
    finally:
        srv.shutdown()
        th.join(timeout=5)
        srv.server_close()


MCP_HTTP_OAUTH = lib.Scenario(
    "mcp_http_and_oauth",
    "MCP HTTP + OAuth:元数据发现换票握手调用 + 401 无凭据失败上报",
    _run_mcp_http_and_oauth,
    effort="low",
)


# ── 4) lsp_navigation_and_gate:LSP 握手 / 审批下限 / 三导航动作 / 越界拦截 ──


def _run_lsp_navigation_and_gate(cx: lib.Ctx) -> None:
    mock_lsp = lib.find_helper_bin(cx, "mock_lsp_server")
    q = json.dumps

    def setup(ws: str) -> None:
        os.makedirs(os.path.join(ws, "src"), exist_ok=True)
        with open(os.path.join(ws, "src", "lib.rs"), "w", encoding="utf-8") as f:
            f.write("// 示例模块\n\npub fn foo() -> i32 {\n    42\n}\n\npub fn bar() -> i32 {\n    foo()\n}\n")

    extra_toml = (
        "[lsp_servers.mockrs]\n"
        f"command = {q(mock_lsp)}\n"
        'file_patterns = [{ glob = "**/*.rs", language_id = "rust" }]\n\n'
        "[lsp_servers.broken]\n"
        'command = "/nonexistent/zhuye-missing-lsp-binary"\n'
        'file_patterns = [{ glob = "**/*.py", language_id = "python" }]\n'
    )
    env = cx.env(
        extra_toml=extra_toml,
        env_extra={"ZHUYE_APPROVALS": "1"},
        setup=setup,
    )
    s = cx.session(env)

    ev_ok = s.wait_or_seen(
        lambda e: lib.etype(e) == "lsp_server_started" and lib._msg(e).get("server") == "mockrs",
        20,
        what="lsp_server_started(mockrs)",
    )
    ev_bad = s.wait_or_seen(
        lambda e: lib.etype(e) == "lsp_server_failed" and lib._msg(e).get("server") == "broken",
        20,
        what="lsp_server_failed(broken)",
    )
    cx.checks.add(
        "LSP 正常服务启动(lsp_server_started)且坏服务上报 lsp_server_failed",
        ev_ok is not None and ev_bad is not None,
        f"ok={lib._msg(ev_ok)}, bad={lib._msg(ev_bad)}",
    )

    approvals: list[dict] = []
    turn = s.turn(
        "请用 lsp 工具对 src/lib.rs(line=7, character=4) 依次执行 definition、references、hover,"
        "并尝试对 /etc/hosts 执行 hover。",
        timeout=cx.timeout(),
        respond=[lib.on_approval("approve", log=approvals)],
    )
    calls = lib.tool_calls_by_name(turn, "lsp")
    if not calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "lsp 工具遵循 Prompt 审批下限触发 approval_request",
                "lsp definition / references / hover 三动作均返回结构化结果",
                "lsp 跨工作区路径(/etc/hosts)硬拒绝(PathEscape)",
            ],
            "真模型未调用 lsp 工具",
        )
        return

    approved_names = {(a.get("kind") or {}).get("tool_name") for a in approvals}
    cx.checks.add(
        "lsp 工具遵循 Prompt 审批下限触发 approval_request",
        "lsp" in approved_names,
        f"approved={approved_names}",
    )

    ok_calls = [c for c in calls if not c["is_error"]]
    err_calls = [c for c in calls if c["is_error"]]
    cx.checks.add(
        "lsp definition / references / hover 三动作均返回结构化结果",
        len(ok_calls) >= 3,
        f"ok_count={len(ok_calls)}, sample={[c['text'][:80] for c in ok_calls[:3]]}",
    )
    if cx.gateway or err_calls:
        cx.checks.add(
            "lsp 跨工作区路径(/etc/hosts)硬拒绝(PathEscape)",
            bool(err_calls) and ("escape" in err_calls[0]["text"].lower() or "hosts" in err_calls[0]["text"]),
            f"err={err_calls[:1]}",
        )
    else:
        cx.checks.skip("lsp 跨工作区路径(/etc/hosts)硬拒绝(PathEscape)", "真模型未尝试越界路径")


def _gw_lsp_navigation(_params: dict) -> list[dict]:
    return [
        _tool("lsp", {"action": "definition", "file_path": "src/lib.rs", "line": 7, "character": 4}),
        _tool("lsp", {"action": "references", "file_path": "src/lib.rs", "line": 2, "character": 7}),
        _tool("lsp", {"action": "hover", "file_path": "src/lib.rs", "line": 2, "character": 7}),
        _tool("lsp", {"action": "hover", "file_path": "/etc/hosts", "line": 0, "character": 0}),
        _text("LSP 导航与沙箱边界校验完毕。"),
    ]


LSP_NAVIGATION_GATE = lib.Scenario(
    "lsp_navigation_and_gate",
    "LSP 集成:服务握手与失败上报 + Prompt 审批下限 + definition/references/hover + 越界拒绝",
    _run_lsp_navigation_and_gate,
    effort="low",
    gateway_script=_gw_lsp_navigation,
)
