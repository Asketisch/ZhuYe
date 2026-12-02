"""智能切换(v1.12)功能用例 —— 错误体耗尽分类 → 跨模型组 fallback。

对标 single_turn.rs 的 `quota_exhaustion_fails_over_to_fallback_spec`
进程内用例,这里走真实 HTTP wire(脚本化假网关):主组凭据 402 余额
耗尽 → QuotaExhausted 事件 + spec 链切到 fallback 组成功收尾 ——
4xx 余额错误不再 GiveUp 终止回合。

后续 smart-switch 插件(门控装配 / 余额轮询预判)的字段级断言也落
在本文件。
"""

from __future__ import annotations

from wire import Sandbox, ServeSession, require_binary  # noqa: F401


def _serve_env(sandbox: Sandbox, model: str) -> dict[str, str]:
    return {"ZHUYE_MODEL": model, "ZHUYE_HOME": str(sandbox.home / ".zhuye")}


def test_402余额耗尽_跨组fallback收尾(sandbox, serve_session, fake_llm) -> None:
    """主组 402 insufficient_balance → quota_exhausted + spec_fallback,
    回合在 fallback 组成功完成;网关收到两个请求(两组的 model 各异)。"""
    require_binary()
    gateway, model = fake_llm(
        "openai",
        script=[
            {"type": "status", "code": 402,
             "body": {"error": {"message": "Insufficient Balance",
                                "code": "insufficient_balance"}}},
            {"type": "text", "text": "fallback ok"},
        ],
        group_id="group-a",
        extra_config=lambda gw: (
            "\n[[model_group]]\n"
            'id = "group-b"\n'
            'endpoint = "openai"\n'
            'api_key = ""\n'
            f'base_url = "{gw.base_url}"\n'
            "\n[routing.main]\n"
            'primary = "group-a/group-a-1"\n'
            'fallbacks = ["group-b/group-b-1"]\n'
        ),
    )
    with serve_session(env=_serve_env(sandbox, model)) as session:
        first = session.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "第一问"}]}
        )
        msgs = [e["msg"] for e in first]
        # 耗尽信号:402 响应体被分类为额度耗尽并广播。
        assert any(m["type"] == "quota_exhausted" and m["provider"] == "group-a"
                   for m in msgs), {
            "types": [m["type"] for m in msgs],
            "errors": [m for m in msgs if m["type"] == "error"],
            "routing": [m for m in msgs if m["type"] == "routing"],
        }
        # 路由信号:spec 链切到 group-b。
        assert any(m["type"] == "routing" and m.get("kind") == "spec_fallback"
                   for m in msgs), [m["type"] for m in msgs]
        # 回合成功收尾(改前行为:PROVIDER_ERROR 终止回合)。
        assert any(m["type"] == "turn_complete" and m["status"] == "success"
                   for m in msgs), [m["type"] for m in msgs]
        # 文本按 delta 分片回放,拼接后应还原完整回复。
        text = "".join(m["delta"] for m in msgs if m["type"] == "agent_message_delta")
        assert text == "fallback ok", text
    assert len(gateway.requests) == 2, len(gateway.requests)
    assert gateway.requests[0]["model"] == "group-a-1", gateway.requests[0]
    assert gateway.requests[1]["model"] == "group-b-1", gateway.requests[1]
