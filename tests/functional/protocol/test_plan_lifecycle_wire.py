"""plan 状态机在真实 HTTP/SSE wire 上的等价复跑(共享 gateway.py 假 provider)。

mock 路径(A/B/C 组)证明的是引擎状态机;本组把关键场景放到 OpenAI /
Anthropic 两种真实 wire 上复跑 —— 状态机行为与 provider 传输无关。
反馈送达改用 `gateway.requests` 的请求体断言(比 request_echo 回显更直接);
另钉住 HTTP 429 → 凭证切换(plan 修订循环中途)。
"""

from __future__ import annotations

import json

import pytest

from wire import first_event, msg_types

from plan_harness import (APPROVE, REVISE, UserReply, drive_plan_turn, enter_plan,
                          exit_plan, mode_changes, plan_write, say, script,
                          single_terminal, write_file)

_PLAN_V1 = "# plan w1\n- 初版"
_PLAN_V2 = "# plan w2\n- 修订版"


def _serve_env(sandbox, model: str) -> dict[str, str]:
    return {"ZHUYE_MODEL": model, "ZHUYE_HOME": str(sandbox.home / ".zhuye")}


@pytest.mark.parametrize("dialect", ["openai", "anthropic"])
def test_W1_三次打回后批准_修订请求含反馈(dialect, sandbox, serve_session, fake_llm) -> None:
    """A2 的 wire 版:plan 模式下 3 份 plan、2 次打回;修订后的请求体
    (gateway.requests)含引擎改写文本与 steer 反馈;批准后执行落盘。"""
    gateway, model = fake_llm(dialect, script=[
        plan_write("v1.md", _PLAN_V1), exit_plan(),
        plan_write("v2.md", _PLAN_V2), exit_plan(),
        plan_write("v3.md", "# plan w3"), exit_plan(),
        write_file("w1.txt", "W1 产物"), say("W1 完成"),
    ])
    with serve_session(args=["--plan-mode"], env=_serve_env(sandbox, model)) as session:
        events, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            lambda i, msg: UserReply("revise", feedback=f"W1-反馈:第{i + 1}次修订")
            if i < 2 else APPROVE)
        single_terminal(events, "turn_complete")
        readys = timeline.of("plan_ready")
        assert len(readys) == 3 and len(set(readys)) == 3, timeline.entries
        assert timeline.of("plan_rejected") == readys[:2], timeline.entries
        assert mode_changes(events) == [("plan", "accept_edits")], mode_changes(events)
        assert (sandbox.cwd / "w1.txt").read_text() == "W1 产物"
        # 修订后的第一次请求(第 3 次 POST)携带改写文本与反馈。
        flat = json.dumps(gateway.requests[2], ensure_ascii=False)
        assert "The user requested changes to the plan" in flat, flat[:300]
        assert "W1-反馈:第1次修订" in flat, flat[:300]
        # 方言路径:openai 裸 host 自动补 /v1;anthropic 官方端点 /v1/messages。
        expected_path = "/v1/chat/completions" if dialect == "openai" else "/v1/messages"
        assert gateway.request_meta[0]["path"] == expected_path, gateway.request_meta
        if dialect == "openai":
            # 空 api_key 不发认证头。
            assert gateway.request_meta[0]["authorization"] is None, gateway.request_meta


@pytest.mark.parametrize("dialect", ["openai", "anthropic"])
def test_W2_两周期重入_wire等价(dialect, sandbox, serve_session, fake_llm) -> None:
    """B1 的 wire 版:执行完成后再次进入 plan,第二份 plan 内容为新方案。"""
    gateway, model = fake_llm(dialect, script=[
        plan_write("v1.md", _PLAN_V1), exit_plan(),
        write_file("w2.txt", "周期一产物"), say("一完成"),
        enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
        write_file("w2-2.txt", "周期二产物"), say("二完成"),
    ])
    with serve_session(env=_serve_env(sandbox, model)) as session:
        first, timeline1 = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        second, timeline2 = drive_plan_turn(session, [{"type": "text", "text": "周期二"}], APPROVE)
        single_terminal(second, "turn_complete")
    pid1 = timeline1.of("plan_ready")[0]
    pid2 = timeline2.of("plan_ready")[0]
    assert pid2 != pid1
    v2_ready = [e["msg"] for e in second if e["msg"].get("type") == "plan_ready"][0]
    assert "plan w2" in v2_ready["markdown"] and "plan w1" not in v2_ready["markdown"]
    assert (sandbox.cwd / "w2-2.txt").read_text() == "周期二产物"
    assert len(gateway.requests) == 9, len(gateway.requests)


@pytest.mark.parametrize("dialect", ["openai", "anthropic"])
def test_W3_挂起期打断_wire等价(dialect, sandbox, serve_session, fake_llm) -> None:
    """C1 的 wire 版:plan_ready 挂起时打断,重提批准后正常执行。"""
    gateway, model = fake_llm(dialect, script=[
        plan_write("v1.md", _PLAN_V1), exit_plan(),
        exit_plan(), write_file("w3.txt", "W3 产物"), say("W3 完成"),
    ])
    with serve_session(args=["--plan-mode"], env=_serve_env(sandbox, model)) as session:
        first, timeline1 = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            reply_for=None, extra_op={"type": "interrupt"})
        aborted = first_event(first, "turn_aborted")
        assert aborted is not None and aborted["msg"]["reason"]["type"] == "user_interrupt", \
            msg_types(first)
        second, timeline2 = drive_plan_turn(session, [{"type": "text", "text": "再提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline2.of("plan_ready") and timeline2.of("plan_ready")[0] not in \
            timeline1.of("plan_ready")
        assert (sandbox.cwd / "w3.txt").read_text() == "W3 产物"
        expected_path = "/v1/chat/completions" if dialect == "openai" else "/v1/messages"
        assert gateway.request_meta[0]["path"] == expected_path


def test_W4_plan修订中途429_切凭证后继续(sandbox, serve_session, fake_llm) -> None:
    """G6:修订后的模型调用被 429 限流 → 切备用凭证 → 修订 plan 照常产出并批准。"""
    gateway, model = fake_llm(
        "openai",
        script=[
            plan_write("v1.md", _PLAN_V1), exit_plan(),
            {"type": "status", "code": 429, "retry_after": 60},
            plan_write("v2.md", _PLAN_V2), exit_plan(),
            write_file("w4.txt", "W4 产物"), say("W4 完成"),
        ],
        credentials=[{"label": "primary", "api_key": "primary-key"},
                     {"label": "backup", "api_key": "backup-key"}],
        pin="primary",
    )
    with serve_session(args=["--plan-mode"], env=_serve_env(sandbox, model)) as session:
        events, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            lambda i, msg: UserReply("revise", feedback="W4-反馈:按 v2 改")
            if i == 0 else APPROVE)
        single_terminal(events, "turn_complete")
        limited = first_event(events, "stream_error")
        assert limited is not None and limited["msg"]["code"] == "RATE_LIMITED", msg_types(events)
        assert limited["msg"]["credential_label"] == "primary", limited
        readys = timeline.of("plan_ready")
        assert len(readys) == 2 and timeline.of("plan_rejected") == readys[:1], timeline.entries
        assert timeline.of("plan_approved") == [readys[1]], timeline.entries
        assert (sandbox.cwd / "w4.txt").read_text() == "W4 产物"
        # 凭证序列:primary 的前 3 次请求(pw、ep、被 429 的修订后首调),
        # failover 到 backup 完成余下 4 次。
        auths = [meta["authorization"] for meta in gateway.request_meta]
        assert auths == ["Bearer primary-key"] * 3 + ["Bearer backup-key"] * 4, auths
        # failover 后的请求仍携带修订上下文(改写文本 + 反馈)。
        flat = json.dumps(gateway.requests[3], ensure_ascii=False)
        assert "The user requested changes to the plan" in flat, flat[:300]
