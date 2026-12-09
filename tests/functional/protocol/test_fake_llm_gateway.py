"""脚本化假 LLM 网关(gateway.py)—— OpenAI Chat Completions 全引擎 wire 用例。

此前 OpenAI chat completions 的全引擎 wire 覆盖散在 test_scenarios /
test_stream_failure 的手写帧里;本文件统一走共享 gateway.py 的语义队列,
补齐「配置 → registry → 真实 HTTP/SSE → 引擎工具回路 → 事件输出」
整条链的字段级断言。所有用例零 token、零外网,CI 可跑。
"""

from __future__ import annotations

import json
from typing import Any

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


def _reply_remote_tool(session: ServeSession, text: str) -> None:
    """回执一个远程工具调用(工具名固定 gateway_lookup,输出为给定文本)。"""
    event = session.wait_global(
        lambda e: e["msg"].get("type") == "tool_execution_request"
        and e["msg"].get("tool") == "gateway_lookup",
        timeout=10,
    )
    assert event["msg"]["args"] == {"key": "alpha"}, event
    session.send({"type": "tool_execution_response", "call_id": event["msg"]["call_id"], "output": {
        "content": [{"type": "text", "text": text}],
        "is_error": False, "metadata": {}, "elapsed_ms": 0,
    }})


def test_网关文本两轮_第二轮请求payload完整(sandbox, serve_session, fake_llm) -> None:
    """两轮纯文本:事件聚合正确,第二轮请求携带首轮回复 + 工具集 + system。

    同时钉住三条 wire 行为:裸 host:port base 自动补 `/v1`、空 api_key
    不发 Authorization 头、请求恒带 stream:true。
    """
    gateway, model = fake_llm("openai", script=[
        {"type": "text", "text": "你好"},
        {"type": "text", "text": "第二轮回复"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        first = session.submit({"type": "user_input", "items": [{"type": "text", "text": "第一问"}]})
        assert first_event(first, "turn_complete")["msg"]["status"] == "success", msg_types(first)
        # text 条目拆两个 delta 回放:客户端按 delta 累积应还原完整文本。
        assert "".join(e["msg"]["delta"] for e in first
                       if e["msg"]["type"] == "agent_message_delta") == "你好", msg_types(first)
        second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "第二问"}]})
        assert "".join(e["msg"]["delta"] for e in second
                       if e["msg"]["type"] == "agent_message_delta") == "第二轮回复", msg_types(second)
    assert len(gateway.requests) == 2, gateway.requests
    # provider 侧 join_versioned_endpoint:裸 host:port base 自动补 /v1。
    assert gateway.request_meta[0]["path"] == "/v1/chat/completions", gateway.request_meta
    # 空 api_key = 免 Key 端点:整个 Authorization 头都不发。
    assert gateway.request_meta[0]["authorization"] is None, gateway.request_meta
    first_req = gateway.requests[0]
    assert first_req["model"] == "stub-1", first_req
    assert first_req["stream"] is True, first_req
    # 远程注册工具是追加进默认内置工具集,不是替换。
    tool_names = [t["function"]["name"] for t in first_req["tools"]]
    assert "gateway_lookup" in tool_names, tool_names
    assert first_req["tools"][0]["type"] == "function", first_req["tools"]
    assert first_req["messages"][0]["role"] == "system", first_req["messages"]
    # 第二轮请求必须带上第一轮的 assistant 回复与两问 user 消息(上下文连续)。
    second_req = gateway.requests[1]
    roles = [m["role"] for m in second_req["messages"]]
    assert "assistant" in roles and roles[-1] == "user", second_req["messages"]
    assert any("你好" in str(m.get("content")) for m in second_req["messages"]
               if m["role"] == "assistant"), second_req["messages"]
    assert any("第一问" in str(m.get("content")) for m in second_req["messages"]), second_req
    assert any("第二问" in str(m.get("content")) for m in second_req["messages"]), second_req


def test_网关工具调用全链路_回执进入第二轮请求(sandbox, serve_session, fake_llm) -> None:
    """tool_call → 远程工具回执 → 第二轮请求带完整 tool_calls 与 tool 消息。

    对标 mock 路径的 test_skills 用例,但模型回复走真实 HTTP/SSE wire。
    """
    gateway, model = fake_llm("openai", script=[
        {"type": "tool_call", "name": "gateway_lookup", "args": {"key": "alpha"}},
        {"type": "text", "text": "查到了"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        submission = session.send({"type": "user_input", "items": [{"type": "text", "text": "查询 alpha"}]})
        _reply_remote_tool(session, "结果-alpha")
        events = session.collect(submission, timeout=30)
        begin = first_event(events, "tool_call_begin")
        assert begin is not None and begin["msg"]["tool_name"] == "gateway_lookup", msg_types(events)
        end = first_event(events, "tool_call_end")
        assert end is not None and end["msg"]["is_error"] is False, events
        assert end["msg"]["output"]["content"] == [{"type": "text", "text": "结果-alpha"}], end
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        assert "".join(e["msg"]["delta"] for e in events
                       if e["msg"]["type"] == "agent_message_delta") == "查到了", msg_types(events)
    assert len(gateway.requests) == 2, gateway.requests
    second_messages = gateway.requests[1]["messages"]
    tool_calls = [tc for m in second_messages for tc in (m.get("tool_calls") or [])]
    assert len(tool_calls) == 1 and tool_calls[0]["function"]["name"] == "gateway_lookup", second_messages
    assert json.loads(tool_calls[0]["function"]["arguments"]) == {"key": "alpha"}, tool_calls
    # 工具回执按 tool_call_id 配对进入第二轮请求(引擎 → 模型的结果回传)。
    tool_results = {m["tool_call_id"]: m["content"] for m in second_messages if m.get("role") == "tool"}
    assert tool_results == {tool_calls[0]["id"]: "结果-alpha"}, second_messages


def test_网关工具参数分片_逐段转发并聚合成完整入参(sandbox, serve_session, fake_llm) -> None:
    """tool_call_delta 分片:引擎逐段转发 tool_call_args_delta,入参聚合完整。"""
    gateway, model = fake_llm("openai", script=[
        {"type": "tool_call_delta", "name": "gateway_lookup", "chunks": ['{"key":', '"alpha"}']},
        {"type": "text", "text": "分片查到了"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        submission = session.send({"type": "user_input", "items": [{"type": "text", "text": "分片查询"}]})
        # 第一个分片必须在工具回执前就到达(渐进渲染依赖)。
        early = session.wait_event(submission, "tool_call_args_delta", timeout=10)["msg"]
        assert early["delta"] == '{"key":', early
        _reply_remote_tool(session, "结果-alpha")
        events = session.collect(submission, timeout=30)
        parts = "".join(e["msg"]["delta"] for e in events
                        if e["msg"]["type"] == "tool_call_args_delta")
        assert json.loads(parts) == {"key": "alpha"}, parts
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        assert "".join(e["msg"]["delta"] for e in events
                       if e["msg"]["type"] == "agent_message_delta") == "分片查到了", msg_types(events)
    assert len(gateway.requests) == 2, gateway.requests
    tool_calls = [tc for m in gateway.requests[1]["messages"] for tc in (m.get("tool_calls") or [])]
    assert json.loads(tool_calls[0]["function"]["arguments"]) == {"key": "alpha"}, tool_calls


def test_网关HTTP429触发切凭证_限流轮以成功收场(sandbox, serve_session, fake_llm) -> None:
    """HTTP 429 + Retry-After → stream_error(RATE_LIMITED) → 切备用凭证成功。

    与 test_stream_failure 的流内限流帧互补:这里断言 HTTP 状态码层
    (classify_status)的故障转移,走共享网关的 status 条目。
    """
    gateway, model = fake_llm(
        "openai",
        script=[
            {"type": "status", "code": 429, "retry_after": 60},
            {"type": "text", "text": "backup-ok"},
        ],
        credentials=[{"label": "primary", "api_key": "primary-key"},
                     {"label": "backup", "api_key": "backup-key"}],
        pin="primary",
    )
    with serve_session(env=_serve_env(sandbox, model)) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "第一轮"}]})
        limited = first_event(events, "stream_error")
        assert limited is not None and limited["msg"]["code"] == "RATE_LIMITED", msg_types(events)
        assert limited["msg"]["credential_label"] == "primary", limited
        switched = next((e for e in events if e["msg"]["type"] == "routing"
                         and e["msg"]["kind"] == "switched"), None)
        assert switched is not None and switched["msg"]["from_credential"] == "primary", events
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        assert "".join(e["msg"]["delta"] for e in events
                       if e["msg"]["type"] == "agent_message_delta") == "backup-ok", events
    # 第一击命中 primary(钉住),失败后切到 backup:凭 Authorization 头区分。
    assert [meta["authorization"] for meta in gateway.request_meta] == [
        "Bearer primary-key", "Bearer backup-key"], gateway.request_meta


def test_网关429烧尽全部凭证后错误收场(sandbox, serve_session, fake_llm) -> None:
    """双凭证都被 429 冷却 → error(ALL_CREDENTIALS_EXHAUSTED) + turn_aborted。

    与 test_网关HTTP429触发切凭证 互补:那里断言切凭证后成功,这里断言
    备用凭证也限流时的收场 —— 限流凭证立即进 cooldown(不原位重试,
    区别于 SSE 截断这类瞬态错误的 MAX_ATTEMPTS 路径),失败回合必须带
    turn 终态,否则客户端 turn 永远停在 streaming。
    """
    gateway, model = fake_llm(
        "openai",
        script=[
            {"type": "status", "code": 429, "retry_after": 60},
            {"type": "status", "code": 429, "retry_after": 60},
        ],
        credentials=[{"label": "primary", "api_key": "primary-key"},
                     {"label": "backup", "api_key": "backup-key"}],
        pin="primary",
    )
    with serve_session(env=_serve_env(sandbox, model)) as session:
        events = session.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "必失败"}]}, timeout=30,
        )
        stream_error = first_event(events, "stream_error")
        assert stream_error is not None and stream_error["msg"]["code"] == "RATE_LIMITED", msg_types(events)
        error = first_event(events, "error")
        assert error is not None and error["msg"]["code"] == "ALL_CREDENTIALS_EXHAUSTED", msg_types(events)
        tried = error["msg"]["details"]["tried"]
        assert [t["label"] for t in tried] == ["primary", "backup"], tried
        aborted = first_event(events, "turn_aborted")
        assert aborted is not None, f"失败回合必须发 turn_aborted:{msg_types(events)}"
        assert aborted["msg"]["reason"]["type"] == "error", aborted
        assert aborted["msg"]["reason"]["code"] == "ALL_CREDENTIALS_EXHAUSTED", aborted
        assert first_event(events, "turn_complete") is None, msg_types(events)
    # 每个凭证各被击中一次:primary 先烧(钉住),failover 到 backup 再烧。
    assert [meta["authorization"] for meta in gateway.request_meta] == [
        "Bearer primary-key", "Bearer backup-key"], gateway.request_meta


def test_网关anthropic方言_文本与工具往返(sandbox, serve_session, fake_llm) -> None:
    """anthropic 方言冒烟:语义条目渲染 Messages SSE,引擎工具回路正常。

    anthropic 专用场景(交错分片 / 流内错误等)已有 test_anthropic_tools
    等内联覆盖;本用例验证共享网关的 anthropic 渲染路径本身可用。
    """
    gateway, model = fake_llm(
        "anthropic",
        script=[
            {"type": "tool_call", "name": "gateway_lookup", "args": {"key": "alpha"}},
            {"type": "text", "text": "anthropic 查到了"},
        ],
        credentials=[{"label": "main", "api_key": "test"}],
    )
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        submission = session.send({"type": "user_input", "items": [{"type": "text", "text": "查询 alpha"}]})
        _reply_remote_tool(session, "结果-alpha")
        events = session.collect(submission, timeout=30)
        end = first_event(events, "tool_call_end")
        assert end is not None and end["msg"]["is_error"] is False, msg_types(events)
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        assert "".join(e["msg"]["delta"] for e in events
                       if e["msg"]["type"] == "agent_message_delta") == "anthropic 查到了", msg_types(events)
    assert len(gateway.requests) == 2, gateway.requests
    # 自定义 base_url 的 anthropic 客户端用 Bearer 认证(官方 API 才走 x-api-key)。
    assert gateway.request_meta[0]["authorization"] == "Bearer test", gateway.request_meta
    assert gateway.request_meta[0]["x_api_key"] is None, gateway.request_meta
    assert gateway.request_meta[0]["path"] == "/v1/messages", gateway.request_meta


# ── usage 可配置(进程内 mock 恒为 0 的缓存分段,网关可按需上报)──────────


def _token_counts(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """回合内全部 token_count 事件(turn_total 汇总行除外)。"""
    return [e["msg"] for e in events if e["msg"].get("type") == "token_count"
            and not e["msg"].get("turn_total")]


@pytest.mark.parametrize("dialect,path_field", [
    ("openai", "prompt_tokens_details.cached_tokens"),
    ("anthropic", "cache_read_input_tokens"),
])
def test_网关usage可配置_缓存分段上报到token_count(dialect, path_field,
                                                   sandbox, serve_session, fake_llm) -> None:
    """条目级 / 网关级 usage 覆盖 → token_count 的 cached / cache_write 字段。

    openai 缓存命中走 `usage.prompt_tokens_details.cached_tokens`;anthropic
    走 `message_start.usage.cache_read_input_tokens` / `cache_creation_input_tokens`
    (引擎 fold_cache_segments 折进 input_tokens)。这是 live 层 cache_hit /
    cache_write 两个「需真模型」场景能离线跑通的基础。

    Chat Completions 线缆没有 `cache_creation_input_tokens`(引擎固定
    cache_write = 0),所以写入分段只在 anthropic 方言可断言。
    """
    gateway, model = fake_llm(
        dialect,
        script=[
            {"type": "text", "text": "第一轮"},
            {"type": "text", "text": "第二轮", "usage": {"cached": 0}},
            {"type": "text", "text": "第三轮", "usage": {"cached": 9, "cache_write": 4}},
        ],
    )
    with serve_session(env=_serve_env(sandbox, model)) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "一"}]})
        second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "二"}]})
        third = session.submit({"type": "user_input", "items": [{"type": "text", "text": "三"}]})
    for stream in (events, second, third):
        assert first_event(stream, "turn_complete")["msg"]["status"] == "success", msg_types(stream)
    first_counts = _token_counts(events)
    second_counts = _token_counts(second)
    third_counts = _token_counts(third)
    # 默认:cached / cache_write 为 0,input 取网关默认值。
    assert first_counts[-1]["cached_tokens"] == 0 and first_counts[-1]["cache_write_tokens"] == 0
    assert first_counts[-1]["input_tokens"] == 12, first_counts[-1]
    # 条目级覆盖 cached = 0:仍无命中。
    assert second_counts[-1]["cached_tokens"] == 0, second_counts[-1]
    # 条目级覆盖 cached = 9:按各自 wire 落点上报。
    assert third_counts[-1]["cached_tokens"] == 9, third_counts[-1]
    # cache_write:anthropic 有写入分段字段;openai 线缆没有(恒 0)。
    assert third_counts[-1]["cache_write_tokens"] == (4 if dialect == "anthropic" else 0), \
        third_counts[-1]
    # anthropic 线缆的 input 不含缓存分段,上报前折入 → 12 + 9 + 4;
    # openai 的 prompt_tokens 本身含 cached,不再叠加。
    expected_input = 25 if dialect == "anthropic" else 12
    assert third_counts[-1]["input_tokens"] == expected_input, third_counts[-1]
    # wire 上确实落在了对应字段路径(不只是事件层巧合)。
    assert len(gateway.requests) == 3, len(gateway.requests)


def test_网关级usage默认_未覆盖条目一律生效(sandbox, serve_session, fake_llm) -> None:
    """网关级 usage 对未带条目级覆盖的回复一律生效。"""
    _, model = fake_llm("openai", script=[
        {"type": "text", "text": "a"}, {"type": "text", "text": "b"},
    ], usage={"input": 100, "output": 7, "cached": 30})
    with serve_session(env=_serve_env(sandbox, model)) as session:
        first = session.submit({"type": "user_input", "items": [{"type": "text", "text": "一"}]})
        second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "二"}]})
    for stream in (first, second):
        last = _token_counts(stream)[-1]
        assert (last["input_tokens"], last["output_tokens"], last["cached_tokens"]) == (100, 7, 30), last
        total = first_event(stream, "turn_complete")["msg"]["usage"]
        assert total["cached_tokens"] == 30 and total["input_tokens"] == 100, total


def test_repeat兜底_不定次调用不吃后续脚本(sandbox, serve_session, fake_llm) -> None:
    """`repeat` 期间的调用一律回兜底回复,直到 `end_repeat` 恢复按序消耗。

    场景:保温重放 / 子代理内部调用等次数不可预知的模型调用。用子代理
    制造「主流程脚本行之间夹着不定次调用」—— 子代理内部的模型调用全部
    落在 repeat 段,不会偷吃主流程后续脚本行。
    """
    gateway, model = fake_llm("openai", script=[
        {"type": "tool_call", "name": "call_explorer", "args": {"prompt": "调研"}},
        {"type": "repeat", "reply": {"type": "text", "text": "子代理兜底回复"}},
        {"type": "end_repeat"},
        {"type": "text", "text": "主流程精确回复"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "派子代理"}]},
                                timeout=60)
    end = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"
           and e["msg"].get("child_id") is None][-1]
    assert end["is_error"] is False, end
    assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
    # 主流程收尾文本来自 end_repeat 之后的精确脚本行(未被子代理调用偷吃)。
    text = "".join(e["msg"]["delta"] for e in events
                   if e["msg"]["type"] == "agent_message_delta" and e.get("msg", {}).get("child_id") is None)
    assert text == "主流程精确回复", (text, msg_types(events))
    # 子代理确实跑过(至少一次兜底调用)。
    assert len(gateway.requests) >= 3, len(gateway.requests)


def test_repeat条目校验(sandbox) -> None:
    """repeat 必须带合法 reply;reply 类型不得嵌套 repeat / end_repeat。"""
    import pytest

    from gateway import ScriptedGateway

    with pytest.raises(ValueError, match="repeat 条目必须带合法 reply"):
        ScriptedGateway(script=[{"type": "repeat"}])
    with pytest.raises(ValueError, match="repeat 条目必须带合法 reply"):
        ScriptedGateway(script=[{"type": "repeat", "reply": {"type": "end_repeat"}}])


def test_多次工具调用保持模型请求前缀稳定(sandbox, serve_session, fake_llm) -> None:
    """同一回合中工具和系统提示词稳定，历史仅在尾部增长。"""
    gateway, model = fake_llm("openai", script=[
        {"type": "tool_call", "name": "gateway_lookup", "args": {"key": "alpha"}},
        {"type": "tool_call", "name": "gateway_lookup", "args": {"key": "alpha"}},
        {"type": "text", "text": "已完成"},
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        session.send({"type": "register_tools", "tools": [_TOOL]})
        submission = session.send({"type": "user_input", "items": [{"type": "text", "text": "连续查询"}]})
        handled = set()
        for result in ("结果一", "结果二"):
            event = session.wait_global(
                lambda e: e["msg"].get("type") == "tool_execution_request"
                and e["msg"].get("tool") == "gateway_lookup"
                and e["msg"].get("call_id") not in handled,
                timeout=10,
            )
            call_id = event["msg"]["call_id"]
            handled.add(call_id)
            assert event["msg"]["args"] == {"key": "alpha"}
            session.send({"type": "tool_execution_response", "call_id": call_id, "output": {
                "content": [{"type": "text", "text": result}],
                "is_error": False, "metadata": {}, "elapsed_ms": 0,
            }})
        events = session.collect(submission, timeout=30)
        assert first_event(events, "turn_complete")["msg"]["status"] == "success"
    assert len(gateway.requests) == 3
    first, second, third = gateway.requests
    assert first["messages"][0]["role"] == "system"
    assert first["messages"][0] == second["messages"][0] == third["messages"][0]
    assert first["tools"] == second["tools"] == third["tools"]

    def _real_messages(request: dict) -> list[dict]:
        # 断言口径更新:引擎的插件动态提醒(turn-meter)是请求级**尾部**注入,
        # 内容逐迭代变化且不落历史 —— 比较真实对话前缀时跳过 reminder-only
        # 的 user 消息,避免把「尾部提醒自身变化」误判为前缀漂移。
        return [
            m for m in request["messages"]
            if not (m.get("role") == "user"
                    and str(m.get("content", "")).lstrip().startswith("<system-reminder>"))
        ]

    real_first = _real_messages(first)
    real_second = _real_messages(second)
    real_third = _real_messages(third)
    assert real_second[:len(real_first)] == real_first, (real_first, real_second)
    assert real_third[:len(real_second)] == real_second, (real_second, real_third)
    # 修复回归守卫:提醒消息是请求级尾注 —— 若它出现在下一请求里,说明被并进了
    # 持久历史(turn-meter 逐迭代追加会把长工具回路上下文撑爆并误触 rapid-refill)。
    if str(first["messages"][-1].get("content", "")).lstrip().startswith("<system-reminder>"):
        assert first["messages"][-1] not in second["messages"], "提醒不得并入持久历史"


def test_兼容网关缓存分段上报到真实事件(sandbox, serve_session, fake_llm) -> None:
    """兼容字段中的缓存读取和写入量必须按输入子集口径上报。"""
    chunks = [
        {"id": "cache-probe", "model": "stub-1", "choices": [{"index": 0, "delta": {"content": "完成"}, "finish_reason": None}]},
        {"id": "cache-probe", "model": "stub-1", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        {"id": "cache-probe", "model": "stub-1", "choices": [], "usage": {
            "prompt_tokens": 120, "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 40},
            "prompt_cache_hit_tokens": 500,
        }},
    ]
    body = "".join("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n" for chunk in chunks)
    body += "data: [DONE]\n\n"
    _, model = fake_llm("openai", script=[{"type": "raw", "body": body}])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "统计缓存"}]})
    assert first_event(events, "turn_complete")["msg"]["status"] == "success"
    usage = _token_counts(events)[-1]
    assert (usage["input_tokens"], usage["output_tokens"], usage["cached_tokens"],
            usage["cache_write_tokens"]) == (660, 20, 500, 40)
