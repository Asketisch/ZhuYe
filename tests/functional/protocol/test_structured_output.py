"""结构化 JSON 输出全链路回归测试（本地 fake SSE 网关，零外网、零 token）。

覆盖核心修复契约：
- `json_schema.name` 清洗、`strict` 折叠约束写入尾部提醒、围栏/违约输出触发引擎侧修复重试并自愈；
- 网关对 `json_schema` / `strict` 返回 HTTP 400 时按 `strict:false -> json_object -> 纯提示词` 逐档降级；
- 修复重试耗尽时返回 `STRUCTURED_OUTPUT_INVALID` 错误而非静默 `success`；
- 输出被 `finish_reason == "length"` 截断时注入裸 JSON 续写提示（不含 `FINAL ANSWER:`）并拼接校验完整 JSON。
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Callable

from wire import first_event, msg_types


def _openai_sse(text: str, finish_reason: str = "stop") -> bytes:
    chunks = [
        {
            "id": "chatcmpl-so",
            "model": "gpt-4o",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": None}],
        },
        {
            "id": "chatcmpl-so",
            "model": "gpt-4o",
            "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
        },
    ]
    body = "".join(f"data: {json.dumps(c, ensure_ascii=False)}\n\n" for c in chunks)
    body += "data: [DONE]\n\n"
    return body.encode("utf-8")


def _start_gateway(
    handler: Callable[[int, dict], tuple[int, str, bytes]],
) -> tuple[ThreadingHTTPServer, list[dict]]:
    requests: list[dict] = []

    class Gateway(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            payload = json.loads(self.rfile.read(length))
            requests.append(payload)
            status, content_type, body = handler(len(requests), payload)
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, requests


def _configure_openai(sandbox, port: int) -> dict[str, str]:
    sandbox.write_config(
        '\n[active]\nprovider = "openai"\n[openai]\napi_key = "test"\n'
        f'base_url = "http://127.0.0.1:{port}"\n'
    )
    return {"ZHUYE_MODEL": "openai/gpt-4o", "ZHUYE_HOME": str(sandbox.home / ".zhuye")}


def test_json_schema_清洗名称_折叠约束并修复违约输出(sandbox, serve_session) -> None:
    """首轮返回违约输出（违反被 strict 折叠的 minimum），引擎触发修复重试并自愈。"""

    def respond(call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        if call_idx == 1:
            return 200, "text/event-stream", _openai_sse('```json\n{"code":"ABC","port":0}\n```')
        if call_idx == 2:
            # 仍违反 original schema 的 minimum: 1，验证引擎侧校验器强制生效。
            return 200, "text/event-stream", _openai_sse('{"code":"ABC","port":0,"note":null}')
        return 200, "text/event-stream", _openai_sse('{"code":"ABC","port":8080,"note":null}')

    gateway, requests = _start_gateway(respond)
    try:
        env = _configure_openai(sandbox, gateway.server_port)
        schema_rf = {
            "kind": "json_schema",
            "name": "我的.schema v1!",
            "strict": True,
            "schema": {
                "type": "object",
                "required": ["code", "port"],
                "additionalProperties": False,
                "properties": {
                    "code": {"type": "string", "pattern": "^[A-Z]{3}$"},
                    "port": {"type": "integer", "minimum": 1, "maximum": 65535},
                    "note": {"type": "string"},
                },
            },
        }
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "返回服务配置"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
    assert len(requests) == 3, len(requests)

    # 1) wire 层名称已清洗，optional 字段转 nullable，且折叠说明位于请求尾部而非冻结 system。
    rf = requests[0]["response_format"]
    assert rf["type"] == "json_schema", rf
    assert rf["json_schema"]["name"] == "schema_v1", rf
    assert rf["json_schema"]["strict"] is True, rf
    assert rf["json_schema"]["schema"]["properties"]["note"]["type"] == ["string", "null"], rf
    assert "minimum" not in rf["json_schema"]["schema"]["properties"]["port"], rf
    last_msg = requests[0]["messages"][-1]["content"]
    assert "minimum" in last_msg and "pattern" in last_msg, last_msg

    # 2) 修复重试触发了重置事件并把错误原因回传给模型。
    resets = [e for e in events if e["msg"]["type"] == "agent_message_reset"]
    assert any(r["msg"].get("reason_code") == "STRUCTURED_OUTPUT_REPAIR" for r in resets), resets
    req3_text = json.dumps(requests[2]["messages"], ensure_ascii=False)
    assert "minimum" in req3_text, req3_text


def test_网关400拒绝json_schema自动降级并成功(sandbox, serve_session) -> None:
    """网关拒绝 strict / json_schema 返回 400 时，逐档降级到 json_object 并携带完整 schema。"""

    def respond(call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        if call_idx in (1, 2):
            err = json.dumps({"error": {"message": "response_format json_schema is not supported"}}).encode()
            return 400, "application/json", err
        return 200, "text/event-stream", _openai_sse('{"ok":true}')

    gateway, requests = _start_gateway(respond)
    try:
        env = _configure_openai(sandbox, gateway.server_port)
        schema_rf = {
            "kind": "json_schema",
            "name": "ping",
            "strict": True,
            "schema": {
                "type": "object",
                "required": ["ok"],
                "properties": {"ok": {"type": "boolean"}},
            },
        }
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "返回一个对象"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
    assert len(requests) == 3, len(requests)
    assert requests[0]["response_format"]["type"] == "json_schema"
    assert requests[0]["response_format"]["json_schema"]["strict"] is True
    assert requests[1]["response_format"]["type"] == "json_schema"
    assert requests[1]["response_format"]["json_schema"]["strict"] is False
    assert requests[2]["response_format"]["type"] == "json_object"
    assert "Required JSON Schema" in json.dumps(requests[2]["messages"], ensure_ascii=False)


def test_修复重试耗尽返回STRUCTURED_OUTPUT_INVALID(sandbox, serve_session) -> None:
    """持续输出非 JSON 散文时，重试耗尽必须显式报错中止而非静默返回 success。"""

    def respond(_call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        return 200, "text/event-stream", _openai_sse("sorry, not json at all")

    gateway, requests = _start_gateway(respond)
    try:
        env = _configure_openai(sandbox, gateway.server_port)
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "输出 JSON"}],
                    "thread_settings": {"response_format": {"kind": "json_object"}},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    # 1 次初始调用 + 2 次修复重试 = 3 次。
    assert len(requests) == 3, len(requests)
    err = first_event(events, "error")["msg"]
    assert err["code"] == "STRUCTURED_OUTPUT_INVALID", err
    assert first_event(events, "turn_aborted")["msg"]["reason"]["type"] == "error", msg_types(events)


def test_截断续写拼接完整JSON且不含FINAL_ANSWER(sandbox, serve_session) -> None:
    """结构化 JSON 输出遇 length 截断时自动续写并拼接校验，提示词不得含 FINAL ANSWER。"""

    def respond(call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        if call_idx == 1:
            return 200, "text/event-stream", _openai_sse('{"ok":true,"msg":"he', finish_reason="length")
        return 200, "text/event-stream", _openai_sse('llo"}', finish_reason="stop")

    gateway, requests = _start_gateway(respond)
    try:
        env = _configure_openai(sandbox, gateway.server_port)
        schema_rf = {
            "kind": "json_schema",
            "name": "greeting",
            "strict": True,
            "schema": {
                "type": "object",
                "required": ["ok", "msg"],
                "properties": {
                    "ok": {"type": "boolean"},
                    "msg": {"type": "string", "minLength": 5},
                },
            },
        }
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "返回问候 JSON"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
    assert len(requests) == 2, len(requests)
    # 仅检查非 system 消息（默认 plan-mode 插件系统说明里含“不要使用 FINAL ANSWER 模板”）。
    non_system_text = json.dumps(
        [m for m in requests[1]["messages"] if m.get("role") != "system"],
        ensure_ascii=False,
    )
    assert "Continue outputting the remaining raw JSON verbatim" in non_system_text, non_system_text
    assert "FINAL ANSWER" not in non_system_text, non_system_text
    deltas = "".join(e["msg"]["delta"] for e in events if e["msg"]["type"] == "agent_message_delta")
    assert json.loads(deltas) == {"ok": True, "msg": "hello"}, deltas


def _anthropic_sse(frames: list[tuple[str, dict]]) -> bytes:
    return b"".join(
        f"event: {event}\ndata: {json.dumps(data, ensure_ascii=False)}\n\n".encode("utf-8")
        for event, data in frames
    )


def test_OpenAI_refusal透传为错误(sandbox, serve_session) -> None:
    """OpenAI delta.refusal 拒答必须显式报错，不得静默变成空文本。"""

    def respond(_call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        chunk = {
            "id": "chatcmpl-refusal",
            "model": "gpt-4o",
            "choices": [
                {"index": 0, "delta": {"refusal": "policy blocked"}, "finish_reason": "stop"}
            ],
        }
        body = f"data: {json.dumps(chunk, ensure_ascii=False)}\n\ndata: [DONE]\n\n".encode("utf-8")
        return 200, "text/event-stream", body

    gateway, _requests = _start_gateway(respond)
    try:
        env = _configure_openai(sandbox, gateway.server_port)
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "输出受限内容"}],
                    "thread_settings": {"response_format": {"kind": "json_object"}},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    errors = [e["msg"] for e in events if e["msg"]["type"] == "error"]
    assert errors, msg_types(events)
    assert any("policy blocked" in json.dumps(err, ensure_ascii=False) for err in errors), errors


def test_Responses_text_format清洗与refusal透传(sandbox, serve_session) -> None:
    """Responses API 正确清洗 text.format.name 并把 response.refusal.delta 透传为错误。"""

    def respond(call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        if call_idx == 1:
            frames = [
                ("response.created", {"response": {"id": "resp-ok", "model": "gpt-4o"}}),
                ("response.output_text.delta", {"delta": '{"ok":true,"note":null}'}),
                (
                    "response.completed",
                    {"response": {"id": "resp-ok", "usage": {"input_tokens": 8, "output_tokens": 4}}},
                ),
            ]
        else:
            frames = [
                ("response.created", {"response": {"id": "resp-refuse", "model": "gpt-4o"}}),
                ("response.refusal.delta", {"delta": "safety policy block"}),
                ("response.completed", {"response": {"id": "resp-refuse"}}),
            ]
        return 200, "text/event-stream", _anthropic_sse(frames)

    gateway, requests = _start_gateway(respond)
    try:
        sandbox.write_config(
            '\n[active]\nprovider = "openai"\n[openai]\napi_key = "test"\n'
            f'responses_api = true\nbase_url = "http://127.0.0.1:{gateway.server_port}"\n'
        )
        env = {"ZHUYE_MODEL": "openai/gpt-4o", "ZHUYE_HOME": str(sandbox.home / ".zhuye")}
        schema_rf = {
            "kind": "json_schema",
            "name": "响应.Schema v1!",
            "strict": True,
            "schema": {
                "type": "object",
                "required": ["ok"],
                "properties": {
                    "ok": {"type": "boolean"},
                    "note": {"type": "string"},
                },
            },
        }
        with serve_session(env=env) as session:
            ok_events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "返回结果"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
            refuse_events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "触发拒答"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    assert first_event(ok_events, "turn_complete")["msg"]["status"] == "success", msg_types(ok_events)
    fmt = requests[0]["text"]["format"]
    assert fmt["type"] == "json_schema", fmt
    assert fmt["name"] == "Schema_v1", fmt
    assert fmt["strict"] is True, fmt
    assert fmt["schema"]["properties"]["note"]["type"] == ["string", "null"], fmt

    errors = [e["msg"] for e in refuse_events if e["msg"]["type"] == "error"]
    assert errors, msg_types(refuse_events)
    assert any(
        "safety policy block" in json.dumps(err, ensure_ascii=False) for err in errors
    ), errors


def test_Google_responseJsonSchema保留约束(sandbox, serve_session, fake_llm) -> None:
    """Google endpoint=google 保留 pattern/minLength 且仅移除顶层 $schema。"""
    gateway, model = fake_llm(
        "google",
        script=[{"type": "text", "text": '{"code":"XYZ"}'}],
        credentials=[{"label": "default", "api_key": "gk-test"}],
    )
    env = {"ZHUYE_MODEL": model, "ZHUYE_HOME": str(sandbox.home / ".zhuye")}
    schema_rf = {
        "kind": "json_schema",
        "name": "code_check",
        "strict": True,
        "schema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["code"],
            "properties": {
                "code": {"type": "string", "pattern": "^[A-Z]{3}$", "minLength": 3},
                "note": {"type": "string"},
            },
        },
    }
    with serve_session(env=env) as session:
        events = session.submit(
            {
                "type": "user_input",
                "items": [{"type": "text", "text": "返回代码"}],
                "thread_settings": {"response_format": schema_rf},
            }
        )

    tc = first_event(events, "turn_complete")
    assert tc is not None and tc["msg"]["status"] == "success", events
    gen_cfg = gateway.requests[0]["generationConfig"]
    assert gen_cfg["responseMimeType"] == "application/json", gen_cfg
    rs = gen_cfg["responseJsonSchema"]
    assert "$schema" not in rs, rs
    assert rs["properties"]["code"]["pattern"] == "^[A-Z]{3}$", rs
    assert rs["properties"]["code"]["minLength"] == 3, rs
    assert rs["properties"]["note"]["type"] == "string", rs


def test_Anthropic_工具注入剥离散文且支持首帧input(sandbox, serve_session) -> None:
    """Anthropic 注入结构化工具并丢弃前置散文，兼容 content_block_start 直接携带 input。"""

    def respond(_call_idx: int, _req: dict) -> tuple[int, str, bytes]:
        frames = [
            (
                "message_start",
                {"type": "message_start", "message": {"id": "msg-so", "model": "claude-test"}},
            ),
            (
                "content_block_start",
                {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
            ),
            (
                "content_block_delta",
                {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "好的，结果如下："},
                },
            ),
            ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            (
                "content_block_start",
                {
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-so",
                        "name": "structured_output",
                        "input": {"ok": True, "count": 2},
                    },
                },
            ),
            ("content_block_stop", {"type": "content_block_stop", "index": 1}),
            (
                "message_delta",
                {
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"input_tokens": 10, "output_tokens": 6},
                },
            ),
            ("message_stop", {"type": "message_stop"}),
        ]
        return 200, "text/event-stream", _anthropic_sse(frames)

    gateway, requests = _start_gateway(respond)
    try:
        sandbox.write_config(
            '\n[active]\nprovider = "anthropic"\n[anthropic]\napi_key = "test"\n'
            f'base_url = "http://127.0.0.1:{gateway.server_port}"\n'
        )
        env = {"ZHUYE_MODEL": "anthropic/claude-test", "ZHUYE_HOME": str(sandbox.home / ".zhuye")}
        schema_rf = {
            "kind": "json_schema",
            "name": "count_res",
            "strict": True,
            "schema": {
                "type": "object",
                "required": ["ok", "count"],
                "properties": {
                    "ok": {"type": "boolean"},
                    "count": {"type": "integer", "minimum": 1},
                },
            },
        }
        with serve_session(env=env) as session:
            events = session.submit(
                {
                    "type": "user_input",
                    "items": [{"type": "text", "text": "返回统计"}],
                    "thread_settings": {"response_format": schema_rf},
                }
            )
    finally:
        gateway.shutdown()
        gateway.server_close()

    assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
    so_tools = [t for t in requests[0]["tools"] if t["name"] == "structured_output"]
    assert len(so_tools) == 1, requests[0]["tools"]
    assert "minimum" in so_tools[0]["description"], so_tools[0]
    assert "description" not in so_tools[0]["input_schema"], so_tools[0]
    deltas = "".join(e["msg"]["delta"] for e in events if e["msg"]["type"] == "agent_message_delta")
    assert json.loads(deltas) == {"ok": True, "count": 2}, deltas
