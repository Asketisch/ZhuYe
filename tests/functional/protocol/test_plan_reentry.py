"""plan 重入与长会话(场景②:执行完成后再次进入 plan 出新 plan)。

同会话多周期:plan → 批准执行 → 完成 → 再入 plan → 新 plan → 执行。
引擎事实见 plan_harness.py;模式轨迹断言口径与 test_persistence.py P2 一致。
"""

from __future__ import annotations

import pytest

import json
from datetime import datetime
from typing import Any

from wire import first_event, msg_types, rollout_records

from plan_harness import (APPROVE, REVISE, drive_plan_turn, echo, echo_json,
                          enter_plan, exit_plan, mode_changes, plan_write, say,
                          script, single_terminal, tool, wait_any, write_file)

_PLAN_V1 = "# plan v1\n- 周期一"
_PLAN_V2 = "# plan v2\n- 周期二"
_PLAN_V3 = "# plan v3\n- 周期三"
_PLAN_V3B = "# plan v3b\n- 周期三修订"


def test_B1_执行完成后再次进入plan_新plan获批执行(sandbox, serve_session, mock_script) -> None:
    """场景②核心:两周期同会话,第二份 plan_id 互异、内容为新 plan(非陈旧快照)。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("b1.txt", "周期一产物"), say("周期一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b1-2.txt", "周期二产物"), say("周期二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline1 = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        assert (sandbox.cwd / "b1.txt").exists()
        second, timeline2 = drive_plan_turn(session, [{"type": "text", "text": "周期二"}],
                                            APPROVE)
        single_terminal(second, "turn_complete")
    # 两份 plan 独立,第二份内容是新写的 v2(不是第一周期的陈旧快照)。
    pid1 = timeline1.of("plan_ready")[0]
    pid2 = timeline2.of("plan_ready")[0]
    assert pid2 != pid1, (timeline1.entries, timeline2.entries)
    v2_ready = [e["msg"] for e in second if e["msg"].get("type") == "plan_ready"][0]
    assert "plan v2" in v2_ready["markdown"] and "plan v1" not in v2_ready["markdown"], v2_ready
    assert timeline2.of("plan_request") and timeline2.of("plan_approved"), timeline2.entries
    assert (sandbox.cwd / "b1-2.txt").read_text() == "周期二产物"


def test_B2_三周期含一次打回_模式轨迹完整落盘(sandbox, serve_session, mock_script) -> None:
    """三周期状态机:进入→批准→执行 ×3,第三周期含一次打回;rollout 全程落盘。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("b2-1.txt", "一"), say("一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b2-2.txt", "二"), say("二完成"),
                   enter_plan("周期三"), plan_write("v3.md", _PLAN_V3), exit_plan(),
                   plan_write("v3b.md", _PLAN_V3B), exit_plan(),
                   write_file("b2-3.txt", "三"), say("三完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        for round_index in range(3):
            if round_index == 2:
                # 第三周期:第一份 plan 打回,修订版批准(request i=0 批准,
                # ready i=1 打回,ready i=2 批准)。
                events, _ = drive_plan_turn(
                    session, [{"type": "text", "text": "周期三"}],
                    lambda i, msg: APPROVE if msg.get("type") == "plan_request"
                    else (REVISE if i == 1 else APPROVE))
            else:
                events, _ = drive_plan_turn(session, [{"type": "text", "text": "周期"}], APPROVE)
            single_terminal(events, "turn_complete")
        assert (sandbox.cwd / "b2-3.txt").read_text() == "三"
    import time
    time.sleep(0.8)
    recs = [r for r in rollout_records(sandbox.home) if r.get("type") == "permission_mode_changed"]
    recs.sort(key=lambda r: datetime.fromisoformat(r["at"].replace("Z", "+00:00")))
    # 轨迹:一(auto→accept_edits) 二(→plan→accept_edits) 三(→plan,打回不动,→accept_edits)。
    assert [(r["from"], r["to"]) for r in recs] == [
        ("auto", "accept_edits"),
        ("accept_edits", "plan"), ("plan", "accept_edits"),
        ("accept_edits", "plan"), ("plan", "accept_edits"),
    ], [(r["from"], r["to"]) for r in recs]


@pytest.mark.parametrize("path", ["tool", "op_enter", "set", "cycle"])
def test_B3_重入路径_工具与op等价(path, sandbox, serve_session, mock_script) -> None:
    """周期二经四种路径重入 plan:工具 EnterPlanMode / op enter / set / cycle×2。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file(f"b3-{path}-1.txt", "一"), say("一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file(f"b3-{path}-2.txt", "二"), say("二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, _ = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        if path == "tool":
            second, timeline = drive_plan_turn(session, [{"type": "text", "text": "周期二"}],
                                               APPROVE)
        else:
            if path == "op_enter":
                session.send({"type": "enter_plan_mode", "task": "周期二"})
                # op 路径同样要人工批准 plan_request(Enter 方向)才切模式。
                req_ev = wait_any(session, lambda e: e["msg"].get("type") == "plan_request")
                session.send({"type": "plan_approval", "id": req_ev["msg"]["plan_id"],
                              "choice": "auto_mode"})
            elif path == "set":
                session.send({"type": "set_permission_mode", "mode": "plan"})
            else:  # cycle:先回 auto 再两跳(UI 循环 Auto→Prompt→Plan)
                session.send({"type": "set_permission_mode", "mode": "auto"})
                wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                         and e["msg"].get("to") == "auto")
                session.send({"type": "cycle_permission_mode"})
                wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                         and e["msg"].get("to") == "prompt")
                session.send({"type": "cycle_permission_mode"})
            changed = wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                               and e["msg"].get("to") == "plan")
            assert changed["msg"]["to"] == "plan", changed["msg"]
            second, timeline = drive_plan_turn(session, [{"type": "text", "text": "周期二"}],
                                               APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_ready"), timeline.entries
        assert (sandbox.cwd / f"b3-{path}-2.txt").read_text() == "二"


def _compressible_cycle(tag: str, plan_text: str) -> list[Any]:
    """一个可压缩周期:plan 流程 + 大文本回复(撑起本地估算)。"""
    long_text = f"{tag}周期执行细节。" * 900
    return [plan_write(f"{tag}.md", plan_text), exit_plan(),
            write_file(f"{tag}.txt", tag), say(long_text)]


def test_B4_周期间手动压缩_强制压缩后重入(sandbox, serve_session, mock_script) -> None:
    """周期一收尾手动 compact(强制真压缩)→ 周期二重入不受影响。

    Op::Compact 只置标志:立即回 noop 回执,真压缩发生在下一个 turn 的
    pre_loop(force 时 llm_reported 置 u32::MAX 必触发,pre_loop.rs:181-194)。
    实测钉住:该内容形态下策略为 smart_prune(剪旧工具结果即达标,不调
    摘要模型);before_tokens == u32::MAX 是 force 的直接证据。
    """
    steps = script(*_compressible_cycle("b4", _PLAN_V1),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b4-2.txt", "二"), say("二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, _ = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        compact_sub = session.send({"type": "compact"})
        noop = wait_any(session, lambda e: e.get("id") == compact_sub
                        and e["msg"].get("type") == "context_compacted")
        assert noop["msg"]["strategy"] == "noop", noop["msg"]  # op 即时回执是 noop
        second, timeline = drive_plan_turn(session, [{"type": "text", "text": "周期二"}], APPROVE,
                                           timeout=90)
        single_terminal(second, "turn_complete")
        # 真压缩发生在周期二 pre_loop:强制触发(before_tokens 顶格)+ smart_prune。
        compacted = [e["msg"] for e in session.all_events()
                     if e["msg"].get("type") == "context_compacted"
                     and e["msg"].get("strategy") not in ("noop", None)]
        assert compacted, "强制压缩应产生非 noop 的 context_compacted"
        assert compacted[0]["before_tokens"] == 4294967295, compacted[0]
        assert compacted[0]["strategy"] == "smart_prune", compacted[0]
        assert timeline.of("plan_ready"), timeline.entries
        assert mode_changes(second) == [("accept_edits", "plan"), ("plan", "accept_edits")]
        assert (sandbox.cwd / "b4-2.txt").read_text() == "二"


def test_B6_周期间rewind_对话回退_模式与快照不动(sandbox, serve_session, mock_script) -> None:
    """rewind 截断 rollout 对话,但不回滚文件、不回退模式、plan 快照留盘。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("b6.txt", "一"), say("一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b6-2.txt", "二"), say("二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline1 = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        pid1 = timeline1.of("plan_ready")[0]
        session.send({"type": "rewind"})
        wait_any(session, lambda e: e["msg"].get("type") == "turn_rewound")
        second, timeline2 = drive_plan_turn(session, [{"type": "text", "text": "周期二"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline2.of("plan_ready") and timeline2.of("plan_ready")[0] != pid1
        # 快照只增不删:两份 plan_id 快照都在盘上,内容与 plan_ready 一致。
        plan_dir = sandbox.cwd / ".zhuye" / "plan"
        assert (plan_dir / f"{pid1}.md").exists(), sorted(p.name for p in plan_dir.glob("*.md"))
        pid2 = timeline2.of("plan_ready")[0]
        assert (plan_dir / f"{pid2}.md").read_text().startswith("# plan v2")
        # 文件不回滚、模式不回退。
        assert (sandbox.cwd / "b6.txt").read_text() == "一"
        assert mode_changes(second) == [("accept_edits", "plan"), ("plan", "accept_edits")]


def test_B7_执行中打断后再入plan_不重放已执行步骤(sandbox, serve_session, mock_script) -> None:
    """批准后执行中打断(远程工具在飞时确定性打断):回合 user_interrupt 收口,
    迟到回执被忽略;再入 plan 出新 plan 继续执行,不重放被打断的步骤。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   tool("remote_slow"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b7-2.txt", "二"), say("二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        session.send({"type": "register_tools", "tools": [{
            "name": "remote_slow", "description": "慢远程工具",
            "parameters": {"type": "object", "properties": {}},
        }]})
        state: dict[str, Any] = {"approved": False}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready" and not state["approved"]:
                state["approved"] = True
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "auto_mode"})

        # tool_execution_request 是全局事件(id=""),不在 submission 桶里;
        # collect 的 on_event 看不到 → 用后台线程等它出现后打断。
        import threading

        def _interrupter() -> None:
            session.wait_global(lambda e: e["msg"].get("type") == "tool_execution_request",
                                timeout=30)
            session.send({"type": "interrupt"})  # 不回执远程工具,直接打断

        interrupter = threading.Thread(target=_interrupter, daemon=True)
        interrupter.start()
        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "周期一"}]})
        events = session.collect(sid, timeout=60.0, on_event=on_event)
        interrupter.join(timeout=5)
        aborted = first_event(events, "turn_aborted")
        assert aborted is not None and aborted["msg"]["reason"]["type"] == "user_interrupt", \
            msg_types(events)
        # 迟到的远程工具回执:waiter 已移除,静默忽略。
        # tool_execution_request 是全局事件,从 global_events 取。
        request = next(e for e in session.global_events()
                       if e["msg"].get("type") == "tool_execution_request")
        session.send({"type": "tool_execution_response", "call_id": request["msg"]["call_id"],
                      "output": {"content": [{"type": "text", "text": "迟到"}],
                                 "is_error": False, "metadata": {}, "elapsed_ms": 0}})
        # 周期二:再入 plan 出新 plan,继续执行(不重放被取消的远程工具)。
        second, timeline = drive_plan_turn(session, [{"type": "text", "text": "周期二"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_ready") and timeline.of("plan_ready")[0] != \
            first_event(events, "plan_ready")["msg"]["plan_id"]
        assert (sandbox.cwd / "b7-2.txt").read_text() == "二"
        begins = [e["msg"].get("tool_name") for e in second
                  if e["msg"].get("type") == "tool_call_begin"]
        assert "remote_slow" not in begins, begins


def test_B8_周期间set_effort与模型覆盖不打断状态机(sandbox, serve_session, mock_script) -> None:
    """周期间隙的 set_effort / thread_settings.model 是纯控制面操作,不扰动 plan 状态。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("b8.txt", "一"), say("一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("b8-2.txt", "二"), say("二完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, _ = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        session.send({"type": "set_effort", "effort": "low"})
        second, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "周期二"}], APPROVE,
            thread_settings={"model": "mock/mock-1"})
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_ready"), timeline.entries
        assert (sandbox.cwd / "b8-2.txt").read_text() == "二"
        assert "error" not in msg_types(second), msg_types(second)


def test_B9_规划调研触顶max_iterations_以预算终态收场(sandbox, serve_session, mock_script) -> None:
    """plan 模式下只读调研耗尽迭代预算([active].max_iterations=3):
    max_iterations 终态 + iteration_budget_exhausted 事件 + 会话存活。"""
    sandbox.write_config("[active]\nmax_iterations = 3\n")
    steps = script(*[tool("read", path="seed.txt")] * 5, say("预算内收尾"))
    (sandbox.cwd / "seed.txt").write_text("seed")
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit({"type": "user_input",
                                 "items": [{"type": "text", "text": "反复调研"}]}, timeout=90)
        terminal = first_event(events, "turn_complete")
        assert terminal is not None and terminal["msg"]["status"] == "max_iterations", \
            msg_types(events)
        # 零文本产出 + 预算耗尽 → 显式 error 事件(code=iteration_budget_exhausted)。
        error_ev = first_event(events, "error")
        assert error_ev is not None and error_ev["msg"]["code"] == "iteration_budget_exhausted", \
            msg_types(events)
        # 会话存活:下一轮正常收尾(脚本续耗 read 行也在预算内收尾)。
        final = session.submit({"type": "user_input",
                                "items": [{"type": "text", "text": "存活"}]}, timeout=90)
        single_terminal(final, "turn_complete")


def test_B10_写草稿不提交_checkstop注入提示后放行(sandbox, serve_session, mock_script) -> None:
    """草稿已写、PlanReady 未发 → check_stop 否决收尾并注入 nudge(每回合至多 2 次)。

    nudge 文案(runtime.nudge-plan-submit)进入续跑请求;两次否决后放行收尾;
    会话仍 plan 模式。
    """
    steps = script(plan_write("p.md", "# B10 草稿"), say("草稿好了"), say("再想想"), echo())
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit({"type": "user_input",
                                 "items": [{"type": "text", "text": "起草"}]}, timeout=60)
        single_terminal(events, "turn_complete")
        # 否决注入的 nudge 文案进入续跑请求(echo 探测;措辞唯一,工具表
        # 里恒有 ExitPlanMode 不能作为依据)。
        snapshot = echo_json(events)
        assert "has NOT been called yet" in json.dumps(snapshot, ensure_ascii=False), \
            json.dumps(snapshot, ensure_ascii=False)[:400]
        # 仍 plan 模式:模式轨迹为空(无批准)。
        assert mode_changes(events) == [], mode_changes(events)
