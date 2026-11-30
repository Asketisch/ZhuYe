"""Google AI(Gemini)provider 全引擎 wire 用例(endpoint = "google")。

`endpoint = "google"` 是继 openai / anthropic / ollama 之后的第四条线格式:
模型组 → registry → 真实 HTTP/SSE(`streamGenerateContent?alt=sse`)→
引擎工具回路 → 事件输出的整条链,在共享 gateway.py 的 google 方言上做
字段级断言。零 token、零外网,CI 可跑。

钉住的三条 wire 行为(与 `crates/abilities/zhuye-llm/src/providers/google.rs`
的单元 / wiremock 断言互补 —— 这里断言的是**引擎真实发出的请求**):
- 模型名在 URL path(`/v1beta/models/<model>:streamGenerateContent?alt=sse`),
  不在请求体;
- 自定义 base_url(假网关)→ Bearer 认证头;空 api_key → 整个头都不发
  (官方裸域才是 x-goog-api-key);
- 工具结果回灌按 `functionResponse` **工具名**配对(线缆无 call_id),
  role 只有 user / model。
"""

from __future__ import annotations

import pytest

from wire import Sandbox, ServeSession, first_event, msg_types  # noqa: F401

_TOOL = {
    "name": "gateway_lookup",
    "description": "按 key 查询",
    "parameters": {
        "type": "object",
        "properties": {"key": {"type": "string"}},
        "required": ["key"],
    },
}


def _serve_env(sandbox: Sandbox, model: str) -> dict[str, str]:
    """serve 会话环境:显式指定假模型 spec(ZHUYE_MODEL 前缀 = 组 id)。"""
    return {"ZHUYE_MODEL": model, "ZHUYE_HOME": str(sandbox.home / ".zhuye")}


def test_google文本一轮_请求payload与事件聚合(sandbox, serve_session, fake_llm) -> None:
    """endpoint=google 组的文本回合:delta 聚合还原全文,请求形状钉死。

    - URL path 带模型名与 `?alt=sse`(模型名不在请求体);
    - system 走顶层 systemInstruction.parts,contents 只有 user / model;
    - 空 api_key → 认证头(x-goog-api-key / Authorization)都不发。
    """
    gateway, model = fake_llm("google", script=[
        {"type": "text", "text": "你好"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        first = session.submit({"type": "user_input", "items": [{"type": "text", "text": "第一问"}]})
        assert first_event(first, "turn_complete")["msg"]["status"] == "success", msg_types(first)
        # text 条目拆两个 delta 回放:客户端按 delta 累积应还原完整文本。
        assert "".join(e["msg"]["delta"] for e in first
                       if e["msg"]["type"] == "agent_message_delta") == "你好", msg_types(first)

    assert len(gateway.requests) == 1, gateway.requests
    meta = gateway.request_meta[0]
    # 模型名在 URL path(引擎剥掉组前缀后的裸模型名 stub-1);alt=sse 走 SSE。
    assert meta["path"] == "/v1beta/models/stub-1:streamGenerateContent?alt=sse", meta
    # 空 api_key = 免 Key 端点:两种认证头都不发。
    assert meta["authorization"] is None, meta
    assert meta["x_goog_api_key"] is None, meta

    req = gateway.requests[0]
    # 模型名不上 wire(body),走 URL path —— Gemini 与 openai/anthropic 的差异点。
    assert req.get("model") is None, req
    # system 是顶层 systemInstruction.parts(引擎的核心 system prompt 在场,
    # 每个 block 一个 text part)。
    sys_parts = req["systemInstruction"]["parts"]
    assert sys_parts and all(p.get("text") for p in sys_parts), sys_parts
    # contents 只有 user / model 两种 role,首条是用户输入。
    contents = req["contents"]
    assert contents[0]["role"] == "user", contents
    assert contents[0]["parts"][0]["text"] == "第一问", contents
    assert all(c["role"] in ("user", "model") for c in contents), contents
    # 远程注册工具是追加进默认内置工具集:functionDeclarations 单条目承载。
    decl_names = [d["name"] for d in req["tools"][0]["functionDeclarations"]]
    assert "gateway_lookup" in decl_names, decl_names


def test_google工具调用回路_functionResponse按名字配对(sandbox, serve_session, fake_llm) -> None:
    """工具调用全链路:functionCall → 引擎执行 → functionResponse 回灌。

    Gemini 按**工具名**(非 call_id)配对工具结果;第二个请求里 model 轮
    携带 functionCall part,user 轮携带 functionResponse part 且 name 与
    调用的工具名一致。带 api_key 的凭据 → Bearer 头(自定义 base_url 的
    网关认证分派)。
    """
    gateway, model = fake_llm("google", script=[
        {"type": "tool_call", "name": "gateway_lookup", "args": {"key": "alpha"}},
        {"type": "text", "text": "工具结果已收到"},
    ], credentials=[{"label": "default", "api_key": "gk-test"}])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        # 非阻塞 send + wait_global:submit 会阻塞到回合终态,工具中介的
        # 回执必须在 turn 结束前写回,不能走 submit。
        submission = session.send({"type": "user_input", "items": [{"type": "text", "text": "查一下 alpha"}]})
        event = session.wait_global(
            lambda e: e["msg"].get("type") == "tool_execution_request"
            and e["msg"].get("tool") == "gateway_lookup",
            timeout=10,
        )
        assert event["msg"]["args"] == {"key": "alpha"}, event
        session.send({"type": "tool_execution_response", "call_id": event["msg"]["call_id"], "output": {
            "content": [{"type": "text", "text": "alpha 的值是 42"}],
            "is_error": False, "metadata": {}, "elapsed_ms": 0,
        }})
        events = session.collect(submission, timeout=30)
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        assert "".join(e["msg"]["delta"] for e in events
                       if e["msg"]["type"] == "agent_message_delta") == "工具结果已收到", msg_types(events)

    assert len(gateway.requests) == 2, gateway.requests
    # 带 api_key 的凭据 + 自定义 base_url → Bearer(官方裸域才是 x-goog-api-key)。
    assert gateway.request_meta[0]["authorization"] == "Bearer gk-test", gateway.request_meta
    assert gateway.request_meta[0]["x_goog_api_key"] is None, gateway.request_meta

    second_req = gateway.requests[1]
    contents = second_req["contents"]
    # 回合结构前缀:user(提问) → model(functionCall) → user(functionResponse)。
    # (后续可能追加引擎注入的 user 消息 —— memory / hook reminder,
    # 不在本断言范围。)
    assert [c["role"] for c in contents[:3]] == ["user", "model", "user"], contents
    call_part = contents[1]["parts"][0]["functionCall"]
    assert call_part["name"] == "gateway_lookup", contents
    assert call_part["args"] == {"key": "alpha"}, contents
    fr = contents[2]["parts"][0]["functionResponse"]
    # 按**工具名**配对(call_id 不出现在线缆上)。
    assert fr["name"] == "gateway_lookup", contents
    assert "alpha 的值是 42" in fr["response"]["output"], contents
    assert fr["response"].get("is_error") is None, contents
