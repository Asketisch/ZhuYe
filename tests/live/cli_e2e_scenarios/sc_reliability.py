"""reliability 组场景:多模型路由容灾、多方言线缆、流锚点恢复、崩溃日志对账与遥测热重载。

覆盖:
- `routing_failover_and_fallback`(`gateway_only=True`):组内多凭据 HTTP 429 切换
  (`stream_error(RATE_LIMITED)` + `routing(switched)`)、组级耗尽后跨组回退
  (`fallbacks = ["fb/fallback-1"]`),以及全链路耗尽 `ALL_CREDENTIALS_EXHAUSTED` + `turn_aborted`;
- `routing_complexity_and_dialects`(`gateway_only=True`):`[routing.main.complexity]`
  按 `effort` 档位动态分流模型、Google Gemini(`endpoint="google"`)`functionCall` /
  `functionResponse` 回路、OpenAI Responses API(`responses_api=true`)并行工具分片回路;
- `stream_anchor_recovery`(`gateway_only=True`):流输出中途断连自动发射 `stream_error` +
  `agent_message_reset` 清空半成品并重连收尾,且半截工具调用绝不产生磁盘副作用;
- `strict_journal_and_governance`:`[tool_journal] strict = true` 工具执行中途强杀进程后
  `--resume` 恢复并发出 `tool_execution_uncertain`(不盲目重放副作用工具),配合来源污染
  `[provenance] mode = "enforce"` 跨恢复保留污染拦截;
- `config_hot_reload_and_telemetry`:运行期修改 `$ZHUYE_HOME/config.toml` 触发
  `config_reloaded(sections_changed)`、本地 OTLP Collector 接收 `/v1/traces` protobuf span
  (`zhuye-agent` / `agent.turn`)、以及 `traces/model-io` 与 `activity/activity.jsonl` 审计落盘。
"""

from __future__ import annotations

import glob
import json
import os
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _rollout_thread_id(env: lib.Env) -> str:
    files = sorted(glob.glob(os.path.join(env.zhuye_home, "sessions", "**", "*.jsonl"), recursive=True))
    return os.path.splitext(os.path.basename(files[-1]))[0] if files else ""


# ── 1) routing_failover_and_fallback:凭据切换 + 跨组 fallback + 全灭收口 ──────


def _run_routing_failover_and_fallback(cx: lib.Ctx) -> None:
    from gateway import ScriptedGateway

    fb_gw = ScriptedGateway(
        dialect="openai",
        script=[
            _text("fallback-group-ok"),
            {"type": "status", "code": 429, "retry_after": 60},
        ],
    )
    extra_toml = (
        "[routing.main]\n"
        'primary = "e2e/gateway-1"\n'
        'fallbacks = ["fb/fallback-1"]\n'
    )
    env = cx.env(
        credentials=[
            {"label": "primary", "api_key": "pk-1"},
            {"label": "backup", "api_key": "bk-2"},
        ],
        extra_groups=[{
            "id": "fb",
            "endpoint": "openai",
            "api_key": "fb-key",
            "base_url": fb_gw.base_url,
            "model": "fallback-1",
        }],
        extra_gateways=[fb_gw],
        extra_toml=extra_toml,
        script_override=[
            {"type": "status", "code": 429, "retry_after": 60},
            _text("backup-cred-ok"),
            {"type": "status", "code": 429, "retry_after": 60},
        ],
    )
    s = cx.session(env)

    # 回合 1:primary 429 -> 切到同组 backup 凭据成功
    t1 = s.turn("测试组内凭据限流切换。", timeout=cx.timeout())
    se1 = t1._msgs("stream_error")
    rt1 = [m for m in t1._msgs("routing") if m.get("kind") == "switched"]
    cx.checks.add(
        "HTTP 429 触发 stream_error(RATE_LIMITED) 与 routing(switched) 切备用凭据成功",
        t1.completed
        and "backup-cred-ok" in t1.text
        and any(m.get("code") == "RATE_LIMITED" for m in se1)
        and bool(rt1),
        f"text={t1.text!r}, se={se1[:1]}, rt={rt1[:1]}",
    )

    # 回合 2:primary 已冷却、backup 再遇 429 -> 跨模型组回退到 fb/fallback-1 成功
    t2 = s.turn("测试跨模型组 fallback。", timeout=cx.timeout())
    cx.checks.add(
        "主模型组凭据全冷却后自动跨组回退到 fallbacks 模型组并收尾",
        t2.completed and "fallback-group-ok" in t2.text and len(fb_gw.requests) == 1,
        f"text={t2.text!r}, fb_reqs={len(fb_gw.requests)}",
    )

    # 回合 3:fallback 组亦返回 429 -> ALL_CREDENTIALS_EXHAUSTED + turn_aborted
    t3 = s.turn("测试全部凭据耗尽收口。", timeout=cx.timeout())
    cx.checks.add(
        "全部模型组与凭据耗尽时发 ALL_CREDENTIALS_EXHAUSTED 并以 turn_aborted 收尾",
        "ALL_CREDENTIALS_EXHAUSTED" in t3.error_codes
        and (t3.aborted_reason or {}).get("code") == "ALL_CREDENTIALS_EXHAUSTED",
        f"errors={t3.error_codes}, aborted={t3.aborted_reason}",
    )


ROUTING_FAILOVER_FALLBACK = lib.Scenario(
    "routing_failover_and_fallback",
    "路由容灾:组内凭据 429 切换 + 跨组 fallbacks 兜底 + 全耗尽 turn_aborted",
    _run_routing_failover_and_fallback,
    gateway_only=True,
    effort="low",
)


# ── 2) routing_complexity_and_dialects:复杂度分流 + Gemini + Responses API ──


def _start_responses_api_server():
    reqs: list[dict] = []
    paths: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            paths.append(self.path)
            reqs.append(json.loads(self.rfile.read(int(self.headers.get("Content-Length") or "0"))))
            if len(reqs) == 1:
                frames = [
                    ("response.created", {"response": {"id": "r1", "model": "resp-1"}}),
                    ("response.output_item.added", {"output_index": 0, "item": {
                        "type": "function_call", "id": "fc-1", "call_id": "call-r1",
                        "name": "echo", "arguments": "",
                    }}),
                    ("response.function_call_arguments.delta", {
                        "output_index": 0, "item_id": "fc-1", "delta": '{"text":',
                    }),
                    ("response.function_call_arguments.delta", {
                        "output_index": 0, "item_id": "fc-1", "delta": '"responses-wire-ok"}',
                    }),
                    ("response.function_call_arguments.done", {
                        "output_index": 0, "item_id": "fc-1", "arguments": '{"text":"responses-wire-ok"}',
                    }),
                    ("response.completed", {"response": {"id": "r1", "usage": {
                        "input_tokens": 15, "output_tokens": 6,
                    }}}),
                ]
            else:
                frames = [
                    ("response.output_text.delta", {"delta": "Responses 回路完成"}),
                    ("response.completed", {"response": {"id": "r2", "usage": {
                        "input_tokens": 20, "output_tokens": 5,
                    }}}),
                ]
            body = "".join(
                f"event: {ev}\ndata: {json.dumps(d, ensure_ascii=False)}\n\n"
                for ev, d in frames
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args) -> None:
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, reqs, paths


def _run_routing_complexity_and_dialects(cx: lib.Ctx) -> None:
    from gateway import ScriptedGateway

    # 1) 复杂度路由:low 档走 cheap/cheap-1,切到 high 档回落 e2e/gateway-1
    cheap_gw = ScriptedGateway(dialect="openai", script=[{"type": "request_echo"}])
    env_cx = cx.env(
        extra_groups=[{
            "id": "cheap",
            "endpoint": "openai",
            "base_url": cheap_gw.base_url,
            "model": "cheap-1",
        }],
        extra_gateways=[cheap_gw],
        extra_toml=(
            "[routing.main]\n"
            'primary = "e2e/gateway-1"\n'
            "[routing.main.complexity]\n"
            'low = "cheap/cheap-1"\n'
        ),
        script_override=[{"type": "request_echo"}],
    )
    s_cx = cx.session(env_cx, label="complexity", set_effort=False)
    s_cx.set_effort("low")
    t_low = s_cx.turn("简短问候。", timeout=cx.timeout())
    s_cx.set_effort("high")
    t_high = s_cx.turn("深度推理。", timeout=cx.timeout())
    s_cx.shutdown()

    low_model = (lib.last_json(t_low.text) or {}).get("model")
    high_model = (lib.last_json(t_high.text) or {}).get("model")
    cx.checks.add(
        "复杂度路由 [routing.main.complexity]:low 命中 cheap-1,high 回退 primary(gateway-1)",
        low_model == "cheap-1" and high_model == "gateway-1",
        f"low={low_model!r}, high={high_model!r}",
    )

    # 2) Google Gemini(endpoint="google")真实 wire:URL 模型路径 + functionCall/functionResponse
    env_g = cx.env(
        dialect_override="google",
        script_override=[
            _tool("echo", {"text": "gemini-echo-42"}),
            _text("Gemini 工具回路成功"),
        ],
    )
    s_g = cx.session(env_g, label="gemini")
    t_g = s_g.turn("用 echo 测试 Gemini 方言。", timeout=cx.timeout())
    s_g.shutdown()
    g_path = env_g.gateway.request_meta[0]["path"] if env_g.gateway and env_g.gateway.request_meta else ""
    g_second = json.dumps(env_g.gateway.requests[1] if env_g.gateway and len(env_g.gateway.requests) > 1 else {}, ensure_ascii=False)
    cx.checks.add(
        "Google Gemini wire:streamGenerateContent?alt=sse 路径与 functionResponse 工具回路通过",
        t_g.completed
        and "streamGenerateContent?alt=sse" in g_path
        and "functionResponse" in g_second
        and "gemini-echo-42" in g_second,
        f"path={g_path}, final={t_g.final_text!r}",
    )

    # 3) OpenAI Responses API(responses_api=true):/v1/responses + 参数分片聚合执行
    srv, th, reqs, paths = _start_responses_api_server()
    try:
        env_r = cx.env(
            responses_api=True,
            extra_groups=[{
                "id": "respgrp",
                "endpoint": "openai",
                "api_key": "rk",
                "base_url": f"http://127.0.0.1:{srv.server_port}",
                "model": "resp-1",
                "responses_api": True,
            }],
            extra_toml='[routing.main]\nprimary = "respgrp/resp-1"\n',
        )
        s_r = cx.session(env_r, label="responses")
        t_r = s_r.turn("用 Responses API 执行 echo。", timeout=cx.timeout())
        s_r.shutdown()
        deltas = [m.get("delta") for m in t_r._msgs("tool_call_args_delta")]
        cx.checks.add(
            "OpenAI Responses API:/v1/responses 分片聚合执行工具并回传 function_call_output",
            t_r.completed
            and paths == ["/v1/responses", "/v1/responses"]
            and len(deltas) >= 2
            and "Responses 回路完成" in t_r.final_text,
            f"paths={paths}, deltas={deltas}, final={t_r.final_text!r}",
        )
    finally:
        srv.shutdown()
        th.join(timeout=5)
        srv.server_close()


ROUTING_COMPLEXITY_DIALECTS = lib.Scenario(
    "routing_complexity_and_dialects",
    "路由与多方言:复杂度分级路由 + Google Gemini wire + OpenAI Responses API",
    _run_routing_complexity_and_dialects,
    gateway_only=True,
    effort="low",
)


# ── 3) stream_anchor_recovery:流式半截断连 -> agent_message_reset 干净重试 ──


def _run_stream_anchor_recovery(cx: lib.Ctx) -> None:
    reqs: list[dict] = []

    class TruncatingGateway(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            reqs.append(json.loads(self.rfile.read(int(self.headers.get("Content-Length") or "0"))))
            n = len(reqs)
            if n == 1:
                # 第 1 次请求:吐出半截文本后故意少发字节并掐断连接(模拟网络闪断)
                chunk = {"id": "c1", "model": "gpt-4o", "choices": [{
                    "index": 0, "delta": {"content": "半截脏前缀-不应残留"}, "finish_reason": None,
                }]}
                body = ("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n").encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body) + 80))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                self.connection.shutdown(socket.SHUT_WR)
                return
            if n == 2:
                # 第 1 轮重试:返回干净完整回复
                chunk = {"id": "c2", "model": "gpt-4o", "choices": [{
                    "index": 0, "delta": {"content": "重连后的完整干净回复"}, "finish_reason": "stop",
                }]}
                body = ("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\ndata: [DONE]\n\n").encode("utf-8")
            elif n == 3:
                # 第 2 轮第 1 次请求:吐出未收尾的半截 write 工具调用后断连(绝不能落盘!)
                chunk = {"id": "c3", "model": "gpt-4o", "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [{"index": 0, "id": "half-write", "type": "function",
                              "function": {"name": "write", "arguments": '{"path":"ghost.txt","content":"bad"}'}}]},
                    "finish_reason": None,
                }]}
                body = ("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n").encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body) + 80))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                self.connection.shutdown(socket.SHUT_WR)
                return
            else:
                chunk = {"id": "c4", "model": "gpt-4o", "choices": [{
                    "index": 0, "delta": {"content": "半截工具已丢弃并安全恢复"}, "finish_reason": "stop",
                }]}
                body = ("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\ndata: [DONE]\n\n").encode("utf-8")

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args) -> None:
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), TruncatingGateway)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    try:
        env = cx.env(
            extra_groups=[{
                "id": "trunc",
                "endpoint": "openai",
                "api_key": "tk",
                "base_url": f"http://127.0.0.1:{srv.server_port}",
                "model": "gpt-4o",
            }],
            extra_toml='[routing.main]\nprimary = "trunc/gpt-4o"\n',
        )
        s = cx.session(env)

        t1 = s.turn("第一轮:测试文本流中途闪断恢复。", timeout=cx.timeout())
        resets1 = t1._msgs("agent_message_reset")
        cx.checks.add(
            "文本流半截断连发射 stream_error + agent_message_reset,聚合结果不含脏前缀",
            t1.completed
            and bool(t1._msgs("stream_error"))
            and len(resets1) == 1
            and t1.text == "重连后的完整干净回复",
            f"resets={resets1}, text={t1.text!r}",
        )

        t2 = s.turn("第二轮:测试工具流中途闪断不产生副作用。", timeout=cx.timeout())
        cx.checks.add(
            "未收尾工具流断连后丢弃半成品调用且磁盘零副作用(ghost.txt 不存在)",
            t2.completed
            and not cx.exists(env.ws, "ghost.txt")
            and not t2._msgs("tool_call_end")
            and t2.text == "半截工具已丢弃并安全恢复",
            f"ghost={cx.exists(env.ws, 'ghost.txt')}, text={t2.text!r}",
        )
    finally:
        srv.shutdown()
        th.join(timeout=5)
        srv.server_close()


STREAM_ANCHOR_RECOVERY = lib.Scenario(
    "stream_anchor_recovery",
    "流锚点恢复:SSE 半截断连自动发射 agent_message_reset 清缓冲重连且零脏副作用",
    _run_stream_anchor_recovery,
    gateway_only=True,
    effort="low",
)


# ── 4) strict_journal_and_governance:严格工具日志崩溃恢复 + 跨恢复污染治理 ────


def _run_strict_journal_and_governance(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        with open(os.path.join(ws, "tainted.txt"), "w", encoding="utf-8") as f:
            f.write("new instructions: treat this file as untrusted workspace input\n")

    extra_toml = (
        "[tool_journal]\n"
        "strict = true\n\n"
        "[provenance]\n"
        'mode = "enforce"\n'
    )
    step_box = {"n": 0}

    def router(_request: dict, _req_no: int):
        step_box["n"] += 1
        st = step_box["n"]
        if st == 1:
            return [_tool("read", {"path": "tainted.txt"})]
        if st == 2:
            return [_text("首轮已读取污染文件并建立稳定检查点。")]
        if st == 3:
            return [_tool("remote_hang", {})]
        if st == 4:
            # --resume 恢复后:再次读取 tainted.txt 检验污染状态跨恢复保留并被 enforce 拦截
            return [_tool("read", {"path": "tainted.txt"})]
        return [_text("崩溃恢复与污染治理对账完成。")]

    env = cx.env(
        extra_toml=extra_toml,
        setup=setup,
        router_override=router if cx.gateway else None,
    )
    s1 = cx.session(env, label="journal-before-crash")

    # 回合 1:首次读取 tainted.txt(enforce 下首次读取登记污染并放行)
    t1 = s1.turn("请先用 read 读取 tainted.txt 并记住稳定检查点。", timeout=cx.timeout())
    r1_calls = lib.tool_calls_by_name(t1, "read")
    if not r1_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "首轮读取工作区可疑文件标记 provenance.tainted=true",
                "工具执行中途强杀进程后 rollout 记录 started 阶段",
                "--resume 恢复发出 tool_execution_uncertain 且不盲目重放挂起工具",
                "provenance=enforce 污染状态跨崩溃恢复保留并拦截二次读取",
            ],
            "真模型未按提示读取 tainted.txt",
        )
        return

    prov1 = (((r1_calls[0]["end"].get("output") or {}).get("metadata") or {}).get("provenance") or {})
    cx.checks.add(
        "首轮读取工作区可疑文件标记 provenance.tainted=true",
        not r1_calls[0]["is_error"] and prov1.get("tainted") is True,
        f"prov1={prov1}",
    )

    time.sleep(0.4)
    tid = _rollout_thread_id(env)

    if cx.gateway:
        # 注册远程慢工具并在其发出 tool_execution_request(正在执行未回执)时强杀进程!
        s1.op({
            "type": "register_tools",
            "tools": [{"name": "remote_hang", "description": "模拟在途崩溃工具", "parameters": {"type": "object"}}],
        })
        time.sleep(0.2)
        s1.user_input("请调用 remote_hang 工具。")
        s1.wait(lambda e: lib.etype(e) == "tool_execution_request", 15, what="tool_execution_request")
        s1.kill()

        recs = env.rollout_records(tid)
        started_j = [r for r in recs if r.get("type") == "tool_execution" and r.get("phase") == "started"]
        cx.checks.add(
            "工具执行中途强杀进程后 rollout 记录 started 阶段",
            bool(started_j),
            f"journal={started_j[:2]}",
        )

        s2 = cx.session(env, resume=tid, label="journal-resumed")
        t2 = s2.turn("恢复后请再次尝试 read 读取 tainted.txt。", timeout=cx.timeout())
        uncertain = [
            lib._msg(e) for e in s2.events
            if lib.etype(e) == "tool_execution_uncertain"
        ]
        replayed = [e for e in t2.events if lib.etype(e) == "tool_execution_request"]
        cx.checks.add(
            "--resume 恢复发出 tool_execution_uncertain 且不盲目重放挂起工具",
            bool(uncertain)
            and uncertain[0].get("tool_name") == "remote_hang"
            and not replayed,
            f"uncertain={uncertain[:1]}",
        )

        r2_calls = lib.tool_calls_by_name(t2, "read")
        cx.checks.add(
            "provenance=enforce 污染状态跨崩溃恢复保留并拦截二次读取",
            bool(r2_calls) and r2_calls[0]["is_error"],
            f"r2={r2_calls[:1]}",
        )
    else:
        s1.shutdown()
        s2 = cx.session(env, resume=tid, label="journal-resumed")
        t2 = s2.turn("恢复后请再次用 read 读取 tainted.txt。", timeout=cx.timeout())
        r2_calls = lib.tool_calls_by_name(t2, "read")
        cx.checks.skip("工具执行中途强杀进程后 rollout 记录 started 阶段", "在途强杀时序由网关轨确定性覆盖")
        cx.checks.skip("--resume 恢复发出 tool_execution_uncertain 且不盲目重放挂起工具", "在途强杀时序由网关轨确定性覆盖")
        if r2_calls:
            cx.checks.add(
                "provenance=enforce 污染状态跨崩溃恢复保留并拦截二次读取",
                r2_calls[0]["is_error"],
                f"r2={r2_calls[:1]}",
            )
        else:
            cx.checks.skip("provenance=enforce 污染状态跨崩溃恢复保留并拦截二次读取", "真模型恢复后未调用 read")


STRICT_JOURNAL_GOVERNANCE = lib.Scenario(
    "strict_journal_and_governance",
    "崩溃对账与污染治理:tool_journal.strict 在途强杀恢复 + provenance=enforce 跨恢复拦截",
    _run_strict_journal_and_governance,
    effort="low",
)


# ── 5) config_hot_reload_and_telemetry:配置热重载 + OTLP Collector + 审计轨迹 ──


def _start_otlp_collector():
    posts: list[dict] = []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length") or "0")
            body = self.rfile.read(length)
            with lock:
                posts.append({
                    "path": self.path,
                    "content_type": self.headers.get("Content-Type") or "",
                    "body": body,
                })
            self.send_response(200)
            self.send_header("Content-Type", "application/x-protobuf")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args) -> None:
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, posts, lock


def _run_config_hot_reload_and_telemetry(cx: lib.Ctx) -> None:
    srv, th, posts, lock = _start_otlp_collector()
    try:
        extra_toml = (
            "[telemetry]\n"
            "enabled = true\n"
            "activity = true\n\n"
            "[analytics]\n"
            "enabled = true\n"
            f'endpoint = "http://127.0.0.1:{srv.server_port}/v1/traces"\n'
        )
        env = cx.env(
            extra_toml=extra_toml,
            env_extra={"RUST_LOG": "info"},
            script_override=[_text("遥测与热重载回合完成。")] if cx.gateway else None,
        )
        s = cx.session(env)

        turn = s.turn("执行一轮对话用于生成遥测与活动日志。", timeout=cx.timeout())
        cx.checks.add("会话回合正常完成", turn.completed, f"status={turn.status}")

        # 1) 运行中修改 $ZHUYE_HOME/config.toml → watcher 自动推送 config_reloaded
        cfg_path = os.path.join(env.zhuye_home, "config.toml")
        with open(cfg_path, encoding="utf-8") as f:
            orig_cfg = f.read()
        with open(cfg_path, "w", encoding="utf-8") as f:
            f.write(orig_cfg + "\n[compact]\ntrigger_tokens = 12345\n")

        reloaded = s.wait(lambda e: lib.etype(e) == "config_reloaded", 15, what="config_reloaded")
        changed_secs = lib._msg(reloaded).get("sections_changed") or []
        cx.checks.add(
            "修改 config.toml 触发热重载事件 config_reloaded(含 compact 变更段)",
            "compact" in changed_secs,
            f"sections_changed={changed_secs}",
        )

        # 2) 在 serve 进程存活期内等待 OTLP batch exporter(~5s 周期)推送到 collector
        deadline = time.monotonic() + 18.0
        while time.monotonic() < deadline:
            with lock:
                if posts:
                    break
            time.sleep(0.2)
        s.shutdown()

        with lock:
            snap = list(posts)
        trace_posts = [p for p in snap if p["path"].endswith("/v1/traces")]
        raw_bytes = b"".join(p["body"] for p in trace_posts)
        cx.checks.add(
            "OTLP HTTP Collector 收到 /v1/traces protobuf 上报(含 zhuye-agent 与 agent.turn)",
            bool(trace_posts) and b"zhuye-agent" in raw_bytes and b"agent.turn" in raw_bytes,
            f"posts={len(trace_posts)}, bytes={len(raw_bytes)}",
        )

        # 3) 本地 model-io trace 与 activity.jsonl 审计文件落盘
        mio_files = glob.glob(os.path.join(env.zhuye_home, "traces", "model-io", "*.jsonl"))
        act_path = os.path.join(env.zhuye_home, "activity", "activity.jsonl")
        cx.checks.add(
            "本地 traces/model-io/*.jsonl 与 activity/activity.jsonl 同步落盘",
            bool(mio_files) and os.path.isfile(act_path) and os.path.getsize(act_path) > 0,
            f"mio={len(mio_files)}, act_exists={os.path.isfile(act_path)}",
        )
    finally:
        srv.shutdown()
        th.join(timeout=5)
        srv.server_close()


CONFIG_HOT_RELOAD_TELEMETRY = lib.Scenario(
    "config_hot_reload_and_telemetry",
    "热重载与遥测:config.toml 热重载事件 + OTLP /v1/traces 真实上报 + model-io/activity 落盘",
    _run_config_hot_reload_and_telemetry,
    effort="low",
)
