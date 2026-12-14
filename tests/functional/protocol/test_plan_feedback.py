"""plan 修订的反馈通道:steer 与 revise 的配合时序。

协议里 `PlanApprovalChoice::Revise` 不带反馈文本 —— 修改意见只能走
`Op::Steer`(在 revise 之后那次 pre_loop 入口被收割)。本组钉住:
正确顺序(先 steer 后 revise)下反馈确定送达;反序(先 revise 后 steer)
时反馈不丢失;超限 steer 被拒且不影响 revise;优先级包裹语义;多条反馈有序。
"""

from __future__ import annotations

import json
from typing import Any

from wire import first_event, msg_types

from plan_harness import (APPROVE, drive_plan_turn, echo, echo_json, echo_text, exit_plan,
                          mode_changes, plan_write, say, script, single_terminal,
                          wait_any, write_file)

_PLAN_V1 = "# plan d\n- 初版"


def test_D1_先steer后revise_反馈确定进入修订请求(sandbox, serve_session, mock_script) -> None:
    """正确顺序(steer 先于 revise):反馈与引擎改写文本同现于修订后请求。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), echo(),
                   plan_write("v2.md", "# plan d 修订"), exit_plan(),
                   write_file("d1.txt", "D1 产物"), say("D1 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            lambda i, msg: APPROVE if i >= 1 else
            type("R", (), {"action": "revise", "choice": "", "priority": "attachment",
                           "feedback": "D1-反馈:存储改用 SQLite"})())
        single_terminal(first, "turn_complete")
        assert timeline.of("plan_rejected"), timeline.entries
        snapshot = echo_json(first)
        flat = json.dumps(snapshot, ensure_ascii=False)
        assert "The user requested changes to the plan" in flat, flat[:300]
        assert "D1-反馈:存储改用 SQLite" in flat, flat[:300]
        assert "<system-reminder>" in flat, flat[:300]  # attachment 包裹语义
        # 反馈轮走通。
        second, _ = drive_plan_turn(session, [{"type": "text", "text": "已修订,提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert (sandbox.cwd / "d1.txt").exists()


def test_D2_先revise后steer_反馈不丢失(sandbox, serve_session, mock_script) -> None:
    """时序探针:revise 先发、steer 后发 —— 反馈仍须到达某个后续模型请求
    (无论并入本回合修订后请求还是下一回合输入合并,历史里必须可见)。

    步数说明(2026-12-14):check_stop 收尾前收割待注入 steering 并续跑
    一轮后,被打回回合会多消耗一次模型请求——say("v1 已被打回")之后
    引擎直接以转向消息续跑,下一脚本步 echo() 即在**本回合**回显
    (反馈本回合已送达);下一回合探测再回显一次确认历史留存。
    故脚本增设尾步 say("收尾") 并对**第二回显**断言(见下)。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), say("v1 已被打回"),
                   echo(), echo(), say("收尾"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        state: dict[str, Any] = {"steered": False}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready" and "revised" not in state:
                state["revised"] = True
                # 反序:先 revise 再 steer(steer 错过本次 pre_loop 入口,
                # 留队列并入下一回合输入 —— 不丢失即达标)。
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})
                session.send({"type": "steer", "priority": "attachment",
                              "items": [{"type": "text", "text": "D2-反馈:反序送达"}]})

        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        first = session.collect(sid, timeout=60.0, on_event=on_event)
        # 反馈应已在本回合续跑轮的请求里(收割行为),或并入下一回合;
        # 两种落点都接受:先看本回合回显,无则看探测回合——但探测回合的
        # 回显文本必须可解析(echo_json 对纯文本说"收尾"会抛,属脚本步错位)。
        first_text = echo_text(first)
        if "D2-反馈:反序送达" in first_text:
            # 本回合已送达(新收割行为):修订请求必带改写文本与反馈。
            flat = json.dumps(echo_json(first), ensure_ascii=False)
            assert "The user requested changes to the plan" in flat, flat[:400]
        # 下一回合:echo 探测反馈已进历史(无论本回合是否已注入,历史都应留存)。
        probe = session.submit({"type": "user_input", "items": [{"type": "text", "text": "查看"}]})
        flat = json.dumps(echo_json(probe), ensure_ascii=False)
        assert "D2-反馈:反序送达" in flat, flat[:400]


def test_D3_无反馈revise_改写文本照常(sandbox, serve_session, mock_script) -> None:
    """revise 不带反馈:引擎改写文本照常进入模型请求,流程可继续。"""
    from plan_harness import UserReply
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), echo(),
                   exit_plan(), write_file("d3.txt", "x"), say("done"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}],
                                          UserReply("revise"))
        single_terminal(first, "turn_complete")
        snapshot = echo_json(first)
        assert "The user requested changes to the plan" in json.dumps(snapshot, ensure_ascii=False)
        assert timeline.of("plan_rejected"), timeline.entries
        second, _ = drive_plan_turn(session, [{"type": "text", "text": "再提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert (sandbox.cwd / "d3.txt").exists()


def test_D4_超限steer被拒_revise不受影响(sandbox, serve_session, mock_script) -> None:
    """>200KB steer → error(steer_input_too_large) 且不入队;revise 照常,
    超限文本不出现在任何后续请求。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), echo(),
                   exit_plan(), write_file("d4.txt", "x"), say("done"))
    oversize = "X" * 250_000
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        state: dict[str, Any] = {"steered": False}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready" and "handled" not in state:
                state["handled"] = True
                session.send({"type": "steer", "priority": "attachment",
                              "items": [{"type": "text", "text": oversize}]})
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})

        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        first = session.collect(sid, timeout=60.0, on_event=on_event)
        err = wait_any(session, lambda e: e["msg"].get("type") == "error"
                       and e["msg"].get("code") == "steer_input_too_large")
        assert err is not None
        assert "The user requested changes to the plan" in \
            json.dumps(echo_json(first), ensure_ascii=False)
        # 超限文本不入历史。
        flat = json.dumps(echo_json(first), ensure_ascii=False)
        assert "X" * 1000 not in flat
        # 反馈轮正常。
        second, timeline = drive_plan_turn(session, [{"type": "text", "text": "再提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_ready"), timeline.entries


def test_D5_两种steer优先级_包裹语义(sandbox, serve_session, mock_script) -> None:
    """now = 裸用户文本;attachment = <system-reminder> 包裹。两者都进入修订请求。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), echo(),
                   exit_plan(), write_file("d5.txt", "x"), say("done"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        state: dict[str, Any] = {}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready" and "steered" not in state:
                state["steered"] = True
                session.send({"type": "steer", "priority": "now",
                              "items": [{"type": "text", "text": "D5-直接指令"}]})
                session.send({"type": "steer", "priority": "attachment",
                              "items": [{"type": "text", "text": "D5-附加信息"}]})
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})

        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        first = session.collect(sid, timeout=60.0, on_event=on_event)
        snapshot = echo_json(first)
        flat = json.dumps(snapshot, ensure_ascii=False)
        assert "D5-直接指令" in flat, flat[:300]
        assert "D5-附加信息" in flat, flat[:300]
        # attachment 被包裹,now 裸文本。
        assert "<system-reminder>D5-附加信息" in flat, flat[:300]
        assert "<system-reminder>D5-直接指令" not in flat, flat[:300]


def test_D6_同回合两次打回_反馈按序累积(sandbox, serve_session, mock_script) -> None:
    """同一回合两次 revise,各带反馈:第二条修订请求里两条反馈都在且有序。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   plan_write("v2.md", "# plan d 二版"), exit_plan(), echo(),
                   exit_plan(), write_file("d6.txt", "x"), say("done"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        state: dict[str, Any] = {"count": 0}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready":
                state["count"] += 1
                if state["count"] == 1:
                    session.send({"type": "steer", "priority": "attachment",
                                  "items": [{"type": "text", "text": "D6-反馈一"}]})
                    session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})
                elif state["count"] == 2:
                    session.send({"type": "steer", "priority": "attachment",
                                  "items": [{"type": "text", "text": "D6-反馈二"}]})
                    session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})

        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        first = session.collect(sid, timeout=60.0, on_event=on_event)
        single_terminal(first, "turn_complete")
        flat = json.dumps(echo_json(first), ensure_ascii=False)
        assert "D6-反馈一" in flat and "D6-反馈二" in flat, flat[:400]
        assert flat.index("D6-反馈一") < flat.index("D6-反馈二"), flat[:400]
        # 第三次提交:批准并执行。
        third_events, timeline = drive_plan_turn(session, [{"type": "text", "text": "再提交"}],
                                                 APPROVE)
        single_terminal(third_events, "turn_complete")
        assert (sandbox.cwd / "d6.txt").exists()
