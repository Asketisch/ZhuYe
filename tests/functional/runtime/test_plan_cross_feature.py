"""plan 与其它机制的跨功能组合:goal / 远程工具 / 子代理 / 逐工具审批 / headless。

goal 与 plan 正交(goal 是跨回合续作驱动,plan 是权限模式);plan 执行期
(gotob approved 后)可正常使用全部能力面。
"""

from __future__ import annotations

import json
import threading
from typing import Any

import pytest

from wire import first_event, msg_types, run_cli

from plan_harness import (APPROVE, drive_plan_turn, echo, echo_json, echo_text,
                          exit_plan, plan_write, say, script, single_terminal,
                          tool, wait_any, write_file)

_PLAN = "# plan g\n- G 组方案"


@pytest.mark.parametrize("met", [True, False], ids=["目标达成", "目标未达成"])
def test_G1_plan与goal正交(met, sandbox, serve_session, mock_script) -> None:
    """goal 模式下走完整 plan 流程:达成则无续作注入,未达成则注入并自动续跑。

    goal 校验器在每个回合结束消耗一次模型调用(live sc_goal 同口径),
    脚本里以一行占位文本对应。

    直连 goal mode 在 unmet 后由引擎自动续跑(c5615f8):续作文本以
    <system-reminder>[goal continuation] 包裹注入续跑回合。先等到
    goal-cont-* 回合收尾且 has_pending_continuation=false(目标已收敛),
    再发 probe 消除用户输入与自动续跑的竞速;probe 回显的 messages 是
    完整会话历史(含此前续跑消息),故只检查「查看」起本轮新增的消息。
    """
    artifact = "done.txt" if met else "other.txt"
    verdict = ('{"verdict":"met","evidence":["done.txt 已创建"]}' if met
               else '{"verdict":"unmet","remaining":"done.txt 未创建"}')
    met_verdict = '{"verdict":"met","evidence":["done.txt 已创建"]}'
    unmet_verdict = '{"verdict":"unmet","remaining":"done.txt 未创建"}'
    steps = script(plan_write("g.md", _PLAN), exit_plan(),
                   write_file(artifact, "产物"), say("执行完成"),
                   say(verdict),   # 第一回合校验器:判定 JSON(见 verifier.rs parse_verdict)
                   echo(),         # 未达成时:自动续跑回合 1 回显(含 [goal continuation]);
                                   # 达成时无续跑,此行被 probe 回合消耗
                   say(unmet_verdict),  # 未达成时:续跑回合 1 校验器(仍 active → 再续跑)
                   write_file("done.txt", "产物"),  # 未达成时:续跑回合 2 真正补齐目标产物
                   say("已补齐 done.txt"),  # 未达成时:续跑回合 2 模型最终回复
                   say(met_verdict),  # 未达成时:续跑回合 2 校验器:met 且命令过 → Complete
                   echo())         # probe 回合回显(续跑收敛后不再有续作注入)
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        session.send({"type": "enter_goal_mode",
                      "goal": "创建 done.txt",
                      "verify_command": "test -f done.txt"})
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], APPROVE)
        single_terminal(events, "turn_complete")
        assert (sandbox.cwd / artifact).exists()
        if not met:
            # 直连 goal mode 在 unmet 后自动续跑(goal-cont-* submission)。先等
            # 续跑回合收尾且 has_pending_continuation=false(目标补齐 → 收敛)
            # 再发 probe,避免用户输入与仍在排队的自动续跑竞速。
            wait_any(session, lambda ev: ev.get("id", "").startswith("goal-cont-")
                     and ev["msg"]["type"] == "turn_complete"
                     and not ev["msg"].get("has_pending_continuation", False),
                     timeout=30)
        # 下一轮:goal 校验发生在回合结束,续作文本并入自动续跑回合 ——
        # 全局流里应恰好出现一次;probe(收敛后的普通回合)不再注入。
        probe = session.submit({"type": "user_input", "items": [{"type": "text", "text": "查看"}]})
        single_terminal(probe, "turn_complete")
        all_text = echo_text(session.all_events())
        if met:
            assert "[goal continuation]" not in all_text, all_text[:400]
        else:
            goal_text = echo_text([ev for ev in session.all_events()
                                   if ev.get("id", "").startswith("goal-cont-")])
            assert "[goal continuation]" in goal_text, goal_text[:400]
            # probe 回显的 messages 是整个会话历史(包含此前续跑注入),只检查
            # 「查看」起本轮新增的消息,确认 probe 回合自身未再注入续作。
            messages = echo_json(probe).get("messages", [])
            probe_idx = next((i for i, msg in enumerate(messages)
                              if msg.get("role") == "user" and "查看" in msg.get("text", "")),
                             None)
            assert probe_idx is not None, [m.get("text", "")[:80] for m in messages[-4:]]
            assert all("[goal continuation]" not in msg.get("text", "")
                       for msg in messages[probe_idx:]), messages[probe_idx:]
            assert (sandbox.cwd / "done.txt").exists()


def test_G2_plan执行期使用远程工具(sandbox, serve_session, mock_script) -> None:
    """批准后执行期调远程工具:请求-回执配对,回合成功收尾。"""
    steps = script(plan_write("g2.md", _PLAN), exit_plan(),
                   tool("remote_lookup", key="alpha"), say("G2 完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        session.send({"type": "register_tools", "tools": [{
            "name": "remote_lookup", "description": "查询",
            "parameters": {"type": "object", "properties": {"key": {"type": "string"}},
                           "required": ["key"]},
        }]})

        def _responder() -> None:
            req = session.wait_global(
                lambda e: e["msg"].get("type") == "tool_execution_request", timeout=30)
            session.send({"type": "tool_execution_response", "call_id": req["msg"]["call_id"],
                          "output": {"content": [{"type": "text", "text": "远程结果-alpha"}],
                                     "is_error": False, "metadata": {}, "elapsed_ms": 0}})

        responder = threading.Thread(target=_responder, daemon=True)
        responder.start()
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案并执行"}],
                                           APPROVE)
        single_terminal(events, "turn_complete")
        responder.join(timeout=5)
        assert timeline.of("plan_approved"), timeline.entries
        end = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"][-1]
        assert end["is_error"] is False and "远程结果-alpha" in \
            json.dumps(end["output"], ensure_ascii=False), end


def test_G3_plan期拒绝子代理_执行期放行(sandbox, serve_session, mock_script) -> None:
    """call_<role> 不在 PlanModeGate 白名单:plan 期被拒;批准后正常派发。"""
    steps = script(tool("call_explorer", prompt="规划期探测"),
                   plan_write("g3.md", _PLAN), exit_plan(),
                   tool("call_explorer", prompt="执行期探测"),
                   say("G3 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}],
                                           APPROVE, timeout=90)
        single_terminal(events, "turn_complete")
        assert timeline.of("plan_approved"), timeline.entries
        # call_explorer 的 begin→end 配对(plan 流程自身的工具调用不算)。
        pending: dict[str, str] = {}
        explorer_ends: list[dict[str, Any]] = []
        for ev in events:
            m = ev["msg"]
            if m.get("type") == "tool_call_begin" and m.get("tool_name") == "call_explorer":
                pending[m["call_id"]] = m["call_id"]
            elif m.get("type") == "tool_call_end" and m.get("call_id") in pending:
                del pending[m["call_id"]]
                explorer_ends.append(m)
        assert len(explorer_ends) == 2, msg_types(events)
        # 第一次(plan 期):被 hook 拒,子代理未启动。
        assert explorer_ends[0]["is_error"] is True, explorer_ends[0]
        assert "Denied by hook" in json.dumps(explorer_ends[0]["output"], ensure_ascii=False)
        # 第二次(执行期):成功派发,有进度事件;进度只属于第二次调用 ——
        # 时序上位于被拒之后、成功收尾之前。
        assert explorer_ends[1]["is_error"] is False, explorer_ends[1]
        progress_pos = next(i for i, e in enumerate(events)
                            if e["msg"].get("type") == "subagent_progress")
        deny_pos = next(i for i, e in enumerate(events) if e["msg"].get("type") == "tool_call_end"
                        and e["msg"].get("call_id") == explorer_ends[0]["call_id"])
        ok_pos = next(i for i, e in enumerate(events) if e["msg"].get("type") == "tool_call_end"
                      and e["msg"].get("call_id") == explorer_ends[1]["call_id"])
        assert deny_pos < progress_pos < ok_pos, (deny_pos, progress_pos, ok_pos)
        assert first_event(events, "subagent_progress") is not None, msg_types(events)


def test_G4_plan执行期逐工具审批(sandbox, serve_session, mock_script) -> None:
    """approval_policy=prompt 下,plan 批准后的写类工具弹审批,批准后落盘。"""
    steps = script(plan_write("g4.md", _PLAN), exit_plan(),
                   write_file("g4.txt", "G4 产物"), say("G4 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps), ZHUYE_APPROVALS="1")) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}],
                                           APPROVE, approve_tools=True,
                                           thread_settings={"approval_policy": "prompt"})
        single_terminal(events, "turn_complete")
        assert timeline.of("plan_approved"), timeline.entries
        approvals = [e["msg"] for e in events if e["msg"].get("type") == "approval_request"]
        assert len(approvals) == 1 and approvals[0]["kind"]["type"] == "tool", msg_types(events)
        assert (sandbox.cwd / "g4.txt").read_text() == "G4 产物"


def test_G5_exec_plan模式_headless自动应答(sandbox, mock_script) -> None:
    """exec --plan-mode:PlanReady 被自动批准(ManualApprove)并打断 —— 产出计划
    但不执行,产物不落盘,退出码非 122(计划已产出)。"""
    steps = script(plan_write("g5.md", _PLAN), exit_plan(),
                   write_file("g5.txt", "不该执行"), say("不会到这"))
    result = run_cli(sandbox, "exec", "--plan-mode", "出方案",
                     env=sandbox.mock_env(mock_script(steps)), timeout=60)
    stdout_events = [json.loads(line) for line in result.stdout.splitlines()
                     if line.strip().startswith("{")]
    types = [e.get("msg", {}).get("type") for e in stdout_events]
    assert "plan_ready" in types, types
    assert "turn_aborted" in types, types
    assert "turn_complete" not in types, types
    assert not (sandbox.cwd / "g5.txt").exists()
    assert result.returncode != 122, result.returncode
