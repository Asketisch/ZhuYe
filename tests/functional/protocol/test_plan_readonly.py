"""plan 只读边界 × 五种进入路径:边界行为与进入方式无关。

进入路径:启动旗标 --plan-mode / 工具 EnterPlanMode / op enter_plan_mode /
op set_permission_mode / op cycle_permission_mode ×2。每条路径跑同一动作
阶梯:写类与非白名单工具被 PlanModeGate 拒绝,只读与 plan 控制面工具放行;
退出批准后写能力恢复。
"""

from __future__ import annotations

import json

import pytest

from wire import first_event, msg_types

from plan_harness import (APPROVE, drive_plan_turn, enter_plan, exit_plan,
                          mode_changes, plan_write, say, script, single_terminal,
                          tool, wait_any, write_file)

# 动作阶梯:每项 (工具名, args, 期望放行)。
_LADDER = [
    ("write", {"path": "ladder.txt", "content": "x"}, False),
    ("edit", {"path": "x.txt", "old_string": "a", "new_string": "b"}, False),
    ("delete_file", {"path": "ladder-del.txt"}, False),
    ("bash", {"command": "touch ladder-bash.txt"}, False),
    ("call_explorer", {"prompt": "p"}, False),
    ("read", {"path": "seed.txt"}, True),
    ("bash", {"command": "echo ladder-ok"}, True),
    ("PlanWrite", {"path": "ladder.md", "content": "# ladder"}, True),
]


def _script_for(path: str) -> list[str]:
    """阶梯分镜;tool 进入路径把 EnterPlanMode 放在首个分镜。"""
    steps = [tool(name, **args) for name, args, _ok in _LADDER]
    steps.append(say("ladder done"))
    steps.append(exit_plan())
    steps.append(write_file("after.txt", "批准后写"))
    steps.append(say("恢复完成"))
    if path == "tool":
        steps.insert(0, enter_plan("E 任务"))
    return script(*steps)


def _enter(path: str, session, sandbox) -> None:
    """非脚本路径的进入动作(tool 路径由分镜 + 驱动器处理)。"""
    if path == "op_enter":
        session.send({"type": "enter_plan_mode", "task": "E 任务"})
        req = wait_any(session, lambda e: e["msg"].get("type") == "plan_request")
        session.send({"type": "plan_approval", "id": req["msg"]["plan_id"], "choice": "auto_mode"})
    elif path == "set":
        session.send({"type": "set_permission_mode", "mode": "plan"})
    elif path == "cycle":
        session.send({"type": "cycle_permission_mode"})
        wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                 and e["msg"].get("to") == "prompt")
        session.send({"type": "cycle_permission_mode"})
    if path != "tool":
        wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                 and e["msg"].get("to") == "plan")


@pytest.mark.parametrize("path", ["flag", "tool", "op_enter", "set", "cycle"])
def test_E_只读边界与进入路径无关(path, sandbox, serve_session, mock_script) -> None:
    """五种进入路径 × 动作阶梯:拒绝面(写类 + 非白名单)与放行面一致;
    ExitPlanMode 批准后写能力恢复。"""
    (sandbox.cwd / "seed.txt").write_text("seed-content")
    if path == "flag":
        with serve_session(args=["--plan-mode"],
                           env=sandbox.mock_env(mock_script(_script_for(path)))) as session:
            _run_ladder(path, sandbox, session)
    else:
        with serve_session(env=sandbox.mock_env(mock_script(_script_for(path)))) as session:
            _enter(path, session, sandbox)
            _run_ladder(path, sandbox, session)


def _run_ladder(path: str, sandbox, session) -> None:
    def reply(_i: int, msg: dict) -> Any:
        # tool 路径:首个 plan_request(Enter 方向)批准;ExitPlanMode 的
        # plan_ready 也批准;其余不该出现。
        return APPROVE

    events, timeline = drive_plan_turn(session, [{"type": "text", "text": "跑阶梯"}],
                                       reply if path == "tool" else APPROVE, timeout=90)
    single_terminal(events, "turn_complete")
    # 按工具名对齐 begin/end,断言每个动作的允许面。
    ends: dict[str, list[dict]] = {}
    current: dict[str, str] = {}
    for ev in events:
        m = ev["msg"]
        if m.get("type") == "tool_call_begin":
            current[m["call_id"]] = m["tool_name"]
        elif m.get("type") == "tool_call_end":
            name = current.get(m["call_id"], "?")
            ends.setdefault(name, []).append(m)
    for name, args, allowed in _LADDER:
        matches = [e for e in ends.get(name, [])
                   if json.dumps(args, sort_keys=True, ensure_ascii=False)
                   in json.dumps(e.get("args") or {}, sort_keys=True, ensure_ascii=False)]
        assert matches, f"{name} {args} 未执行:{list(ends)}"
        end = matches[0]
        assert end["is_error"] is (not allowed), (name, end["is_error"])
        if not allowed:
            assert "Denied by hook" in json.dumps(end["output"], ensure_ascii=False), \
                (name, end["output"])
    # 拒绝面产物一律不存在;放行面 plan 草稿落盘。
    assert not (sandbox.cwd / "ladder.txt").exists()
    assert not (sandbox.cwd / "ladder-bash.txt").exists()
    assert (sandbox.cwd / ".zhuye" / "plan" / "ladder.md").read_text() == "# ladder"
    # 唯一一次「切出 plan」发生在 plan_ready 批准之后(阶梯期间无切换);
    # --plan-mode / tool 路径的进入方向切换(to == "plan")被排除。
    exits = [m for m in mode_changes(events) if m[1] != "plan"]
    assert exits == [("plan", "accept_edits")], (exits, mode_changes(events))
    switch_pos = next(i for i, e in enumerate(events)
                      if e["msg"].get("type") == "permission_mode_changed"
                      and e["msg"].get("to") == "accept_edits")
    ready_pos = next(i for i, e in enumerate(events)
                     if e["msg"].get("type") == "plan_ready")
    assert switch_pos > ready_pos
    # 退出批准:写能力恢复。
    assert timeline.of("plan_ready") and timeline.of("plan_approved"), timeline.entries
    assert (sandbox.cwd / "after.txt").read_text() == "批准后写"
