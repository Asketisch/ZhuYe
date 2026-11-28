"""plan 审批挂起期间的并发操作:打断 / 切模式 / 关停 / 乱序回执 / 并发回合。

plan 审批(ExitPlanMode 工具路径)会阻塞 turn 等待 `plan_approval` ——
本组钉住「等待期间客户端做别的操作」时引擎的每种合法行为:
不悬挂、无副作用、模式不被误切、会话始终可用。
"""

from __future__ import annotations

import json
import uuid
from typing import Any

import pytest

from wire import first_event, msg_types, rollout_thread_id

from plan_harness import (APPROVE, drive_plan_turn, echo, exit_plan, mode_changes,
                          plan_write, poll_absent, say, script, single_terminal,
                          wait_any, write_file)

_PLAN_V1 = "# plan c\n- C 组方案"


def _no_exit_switch(session) -> None:
    """断言没有任何「切出 plan」的模式切换(排除 --plan-mode 启动时的
    初始模式通告 auto→plan)。"""
    switches = [m for m in mode_changes(session.all_events()) if m[1] != "plan"]
    assert switches == [], switches


def test_C1_挂起期打断_可重提并批准(sandbox, serve_session, mock_script) -> None:
    """plan_ready 挂起时 interrupt:回合 user_interrupt 收口、无模式切换;
    重提得到新 plan_ready(markdown 来自最新 plan 文件),批准后正常执行。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   exit_plan(), write_file("c1.txt", "C1 产物"), say("C1 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline1 = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            reply_for=None, extra_op={"type": "interrupt"})
        aborted = first_event(first, "turn_aborted")
        assert aborted is not None and aborted["msg"]["reason"]["type"] == "user_interrupt", \
            msg_types(first)
        _no_exit_switch(session)
        # 打断不是 revise:无 plan_rejected。
        assert first_event(session.all_events(), "plan_rejected") is None
        # 重提:新 plan_ready,markdown 来自上一轮写的 plan 文件。
        second, timeline2 = drive_plan_turn(session, [{"type": "text", "text": "再提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline2.of("plan_ready") and timeline2.of("plan_ready")[0] not in \
            timeline1.of("plan_ready"), (timeline1.entries, timeline2.entries)
        ready2 = [e["msg"] for e in second if e["msg"].get("type") == "plan_ready"][0]
        assert "plan c" in ready2["markdown"], ready2
        assert (sandbox.cwd / "c1.txt").read_text() == "C1 产物"


def test_C2_挂起期切模式_审批作废回合不悬挂(sandbox, serve_session, mock_script) -> None:
    """plan_ready 挂起时 set_permission_mode(auto):挂起审批作废(cancel_all),
    回合继续(auto 档写放行),无 plan_approved / plan_rejected。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("c2.txt", "C2 产物"), say("C2 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, _ = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            reply_for=None, extra_op={"type": "set_permission_mode", "mode": "auto"})
        single_terminal(events, "turn_complete")
        # 模式切到 auto(plan→auto 全局事件),挂起审批被作废。
        changed = wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                           and e["msg"].get("to") == "auto")
        assert changed["msg"]["from"] == "plan", changed["msg"]
        assert first_event(session.all_events(), "plan_approved") is None
        assert first_event(session.all_events(), "plan_rejected") is None
        # 回合在 auto 档续跑:写执行成功,单一终态。
        assert (sandbox.cwd / "c2.txt").read_text() == "C2 产物"


def test_C3_挂起期shutdown_干净收场(sandbox, serve_session, mock_script) -> None:
    """plan_ready 挂起时 shutdown:回合以终态收口、shutdown_complete 全局事件、
    进程退出码 0。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan())
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, _ = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            reply_for=None, extra_op={"type": "shutdown"})
        terminals = [e for e in events
                     if e["msg"].get("type") in ("turn_complete", "turn_aborted")]
        assert terminals, f"挂起期 shutdown 后回合必须有终态:{msg_types(events)}"
        shutdown_done = wait_any(session, lambda e: e["msg"].get("type") == "shutdown_complete")
        assert shutdown_done is not None
        # 无「切出 plan」的模式切换、无审批后果。
        _no_exit_switch(session)
        assert first_event(session.all_events(), "plan_approved") is None
        code = session.close(timeout=10)
        assert code == 0, f"退出码应 0:{code}"


@pytest.mark.parametrize("case", ["late_revise", "duplicate_approve", "unknown_id"])
def test_C4_乱序与孤儿审批回执(case, sandbox, serve_session, mock_script) -> None:
    """迟到 revise / 重复 approve / 未知 id:静默丢弃,无 error、无副作用、会话存活。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("c4.txt", "C4 产物"), say("C4 完成"), echo())
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps), ZHUYE_APPROVALS="1")) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], APPROVE)
        single_terminal(events, "turn_complete")
        pid = timeline.of("plan_ready")[0]
        switches_before = mode_changes(session.all_events()).count(("plan", "accept_edits"))
        if case == "late_revise":
            session.send({"type": "plan_approval", "id": pid, "choice": "revise"})
            poll_absent(session, lambda e: e["msg"].get("type") == "plan_rejected")
        elif case == "duplicate_approve":
            session.send({"type": "plan_approval", "id": pid, "choice": "auto_mode"})
            poll_absent(session, lambda e: e["msg"].get("type") == "plan_approved"
                        and e["msg"].get("plan_id") == pid
                        and e not in events)
        else:
            session.send({"type": "plan_approval",
                          "id": str(uuid.uuid4()), "choice": "auto_mode"})
        # 会话存活 + 模式未被二次切换 + 无 error。
        final = session.submit({"type": "user_input", "items": [{"type": "text", "text": "存活探针"}]})
        single_terminal(final, "turn_complete")
        assert "error" not in msg_types(final), msg_types(final)
        switches_after = mode_changes(session.all_events()).count(("plan", "accept_edits"))
        assert switches_after == switches_before == 1, (switches_before, switches_after)
        assert (sandbox.cwd / "c4.txt").exists()


def test_C5_旧plan_id的批准不得命中新plan(sandbox, serve_session, mock_script) -> None:
    """乱序批准:pid1 的 approve 在 pid2 的 plan_ready 之后到达 —— 必须被丢弃,
    pid2 仍需自己的批准,模式只切一次。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   plan_write("v2.md", "# plan c 修订"), exit_plan(),
                   write_file("c5.txt", "C5 产物"), say("C5 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        state: dict[str, Any] = {"pid1": None, "stale_sent": False}

        def reply(_i: int, msg: dict[str, Any]) -> Any:
            if msg.get("type") == "plan_ready":
                if state["pid1"] is None:
                    state["pid1"] = msg["plan_id"]
                    return type("R", (), {"action": "revise", "choice": "",
                                          "feedback": None, "priority": ""})()
                # 第二份 plan_ready:先发 pid1 的迟到批准(此时 pid1 无 waiter),
                # 再批准 pid2。
                if not state["stale_sent"]:
                    state["stale_sent"] = True
                    session.send({"type": "plan_approval", "id": state["pid1"],
                                  "choice": "auto_mode"})
                return APPROVE
            return APPROVE

        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], reply)
        single_terminal(events, "turn_complete")
        approved_ids = timeline.of("plan_approved")
        assert len(approved_ids) == 1 and approved_ids[0] != state["pid1"], timeline.entries
        assert timeline.of("plan_rejected") == [state["pid1"]], timeline.entries
        assert mode_changes(events).count(("plan", "accept_edits")) == 1, mode_changes(events)
        assert (sandbox.cwd / "c5.txt").read_text() == "C5 产物"


def test_C6_挂起期并发新回合_互不污染(sandbox, serve_session, mock_script) -> None:
    """plan_ready 挂起时另发 user_input:新回合独立收尾(plan 档只读语义不生效于
    纯文本),批准后原回合继续,两回合各有单一终态。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   say("并发回合完成"), write_file("c6.txt", "C6 产物"), say("C6 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        sid1 = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        ready_ev = wait_any(session, lambda e: e.get("id") == sid1
                            and e["msg"].get("type") == "plan_ready")
        pid = ready_ev["msg"]["plan_id"]
        # 挂起期间发新回合并等它独立收尾。
        sid2 = session.send({"type": "user_input", "items": [{"type": "text", "text": "并发"}]})
        events2 = session.collect(sid2, timeout=30)
        single_terminal(events2, "turn_complete")
        assert "并发回合完成" == "".join(e["msg"].get("delta", "") for e in events2
                                        if e["msg"]["type"] == "agent_message_delta")
        # 批准原回合:继续执行。
        session.send({"type": "plan_approval", "id": pid, "choice": "auto_mode"})
        events1 = session.collect(sid1, timeout=60)
        single_terminal(events1, "turn_complete")
        assert (sandbox.cwd / "c6.txt").read_text() == "C6 产物"
        terminals = [e for e in session.all_events()
                     if e["msg"].get("type") in ("turn_complete", "turn_aborted")]
        assert len(terminals) == 2, [t["msg"]["type"] for t in terminals]


@pytest.mark.parametrize("injection", ["compact", "rewind"])
def test_C7_挂起期compact与rewind_批准后续跑(injection, sandbox, serve_session, mock_script) -> None:
    """挂起期注入 compact / rewind:审批仍然有效,批准后回合继续完成。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("c7.txt", "C7 产物"), say("C7 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            reply_for=APPROVE, extra_op={"type": injection})
        single_terminal(events, "turn_complete")
        receipt_type = "context_compacted" if injection == "compact" else "turn_rewound"
        wait_any(session, lambda e: e["msg"].get("type") == receipt_type)
        assert timeline.of("plan_approved"), timeline.entries
        assert (sandbox.cwd / "c7.txt").read_text() == "C7 产物"


def test_C8_挂起期强杀_resume后审批不重发(sandbox, serve_session, mock_script) -> None:
    """挂起期 kill -9:resume 后未决审批不重发,历史成对,会话直接可用。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan())
    sandbox.write_config("\n[tool_journal]\nstrict = true\n")
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        wait_any(session, lambda e: e.get("id") == sid
                 and e["msg"].get("type") == "plan_ready")
        tid = rollout_thread_id(sandbox.home)
        session.kill()
    # resume:不重发 plan_ready;直接可用。
    steps2 = script(echo())
    with serve_session(args=["--resume", tid],
                       env=sandbox.mock_env(mock_script(steps2))) as session2:
        events = session2.submit({"type": "user_input",
                                  "items": [{"type": "text", "text": "恢复"}]}, timeout=30)
        single_terminal(events, "turn_complete")
        assert first_event(session2.all_events(), "plan_ready") is None
        assert first_event(session2.all_events(), "plan_request") is None
        # 历史成对:pw 与 ep 的工具执行记录按 call_id 各有起止两条。
        from wire import rollout_records
        recs = rollout_records(sandbox.home)
        by_call: dict[str, int] = {}
        for r in recs:
            if r.get("type") == "tool_execution" and r.get("call_id"):
                by_call[r["call_id"]] = by_call.get(r["call_id"], 0) + 1
        assert len(by_call) >= 2 and all(count >= 2 for count in by_call.values()), by_call
