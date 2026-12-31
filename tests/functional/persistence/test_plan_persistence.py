"""plan 状态的持久化与恢复:记录落盘 / 快照累积 / 跨进程 resume。

resume 语义(源码口径,submission_loop/resume.rs):plan 上下文不注入恢复后
对话、未决审批不跨进程重发、模式不随 resume 恢复(仅 --plan-mode 旗标);
plan 快照只增不删。mock 脚本跨进程不续读 —— 每个进程的脚本独立从头消耗。
"""

from __future__ import annotations

import json
from datetime import datetime
from typing import Any

import pytest

from wire import (first_event, msg_types, rollout_files, rollout_records,
                  rollout_thread_id)

from plan_harness import (APPROVE, REVISE, drive_plan_turn, echo, echo_json,
                          enter_plan, exit_plan, mode_changes, plan_write, say,
                          script, single_terminal, wait_any, write_file)

_PLAN_V1 = "# plan f1\n- 周期一"
_PLAN_V2 = "# plan f2\n- 周期二"


def test_F1_plan记录跨周期落盘(sandbox, serve_session, mock_script) -> None:
    """三周期(含一次打回)后:plan_ready / plan_rejected 记录按序落盘,
    plan_id 与事件一致、带 at;快照文件与记录一一对应。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   write_file("f1-1.txt", "一"), say("一完成"),
                   enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("f1-2.txt", "二"), say("二完成"),
                   enter_plan("周期三"), plan_write("v3.md", "# plan f3"), exit_plan(),
                   plan_write("v3b.md", "# plan f3b"), exit_plan(),
                   write_file("f1-3.txt", "三"), say("三完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        pids: list[str] = []
        for round_index in range(3):
            if round_index == 2:
                events, timeline = drive_plan_turn(
                    session, [{"type": "text", "text": "周期三"}],
                    lambda i, msg: APPROVE if msg.get("type") == "plan_request"
                    else (REVISE if i == 1 else APPROVE))
            else:
                events, timeline = drive_plan_turn(session, [{"type": "text", "text": "周期"}],
                                                   APPROVE)
            single_terminal(events, "turn_complete")
            pids.extend(timeline.of("plan_ready"))
        # 三周期,第三周期含一次打回 → 4 份 plan_ready(互异)。
        assert len(pids) == 4 and len(set(pids)) == 4, pids
    import time
    time.sleep(0.8)
    recs = rollout_records(sandbox.home)
    ready_recs = [r for r in recs if r.get("type") == "plan_ready"]
    reject_recs = [r for r in recs if r.get("type") == "plan_rejected"]
    assert [r["plan_id"] for r in ready_recs] == pids, (ready_recs, pids)
    assert all(r.get("at") and r.get("markdown") for r in ready_recs), ready_recs
    assert len(reject_recs) == 1 and reject_recs[0]["plan_id"] == pids[2], reject_recs
    # 快照与记录一一对应(只增不删);快照按会话隔离落盘到 sessions/<session_id>/。
    tid = rollout_thread_id(sandbox.home)
    plan_dir = sandbox.cwd / ".zhuye" / "plan" / "sessions" / tid
    for pid in pids:
        assert (plan_dir / f"{pid}.md").exists(), sorted(p.name for p in plan_dir.glob("*.md"))
    # 记录时间戳单调(按 at 排序后 plan_id 顺序不变)。
    ordered = sorted(ready_recs, key=lambda r: datetime.fromisoformat(r["at"].replace("Z", "+00:00")))
    assert [r["plan_id"] for r in ordered] == pids


def test_F2_多次打回的快照累积与内容一致(sandbox, serve_session, mock_script) -> None:
    """同回合 3 份 plan:3 个 <plan_id>.md 快照,内容与对应 plan_ready.markdown
    完全一致;草稿文件也在。"""
    steps = script(plan_write("draft.md", "# plan f2 v1"), exit_plan(),
                   plan_write("draft.md", "# plan f2 v2"), exit_plan(),
                   plan_write("draft.md", "# plan f2 v3"), exit_plan(), say("done"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "起草"}],
                                           lambda i, msg: REVISE if i < 2 else APPROVE)
        single_terminal(events, "turn_complete")
        # plan_ready 双路送达,按 plan_id 去重后取内容。
        seen: dict[str, dict[str, Any]] = {}
        for e in events:
            m = e["msg"]
            if m.get("type") == "plan_ready":
                seen.setdefault(m["plan_id"], m)
        ready_msgs = list(seen.values())
        assert len(ready_msgs) == 3, msg_types(events)
    plan_root = sandbox.cwd / ".zhuye" / "plan"
    tid = rollout_thread_id(sandbox.home)
    snapshot_dir = plan_root / "sessions" / tid
    snapshots = {p.stem: p.read_text() for p in snapshot_dir.glob("*.md")}
    assert set(snapshots) == {m['plan_id'] for m in ready_msgs}, snapshots
    for msg in ready_msgs:
        assert snapshots[msg["plan_id"]] == msg["markdown"], msg
    assert (plan_root / "draft.md").read_text() == "# plan f2 v3"


def test_F3_执行完成后跨进程resume继续周期(sandbox, serve_session, mock_script) -> None:
    """周期一跨进程完成:--resume 后 echo 可见周期一历史,周期二完整走通
    (模式从 auto 重来,不随 resume 恢复)。"""
    steps1 = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                    write_file("f3.txt", "周期一产物"), say("一完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps1))) as session:
        first, _ = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        tid = rollout_thread_id(sandbox.home)
    steps2 = script(echo(), enter_plan("周期二"), plan_write("v2.md", _PLAN_V2), exit_plan(),
                    write_file("f3-2.txt", "周期二产物"), say("二完成"))
    with serve_session(args=["--resume", tid],
                       env=sandbox.mock_env(mock_script(steps2))) as session2:
        probe = session2.submit({"type": "user_input",
                                 "items": [{"type": "text", "text": "看看进度"}]})
        single_terminal(probe, "turn_complete")
        # 恢复的历史含周期一:assistant 收尾文本 + plan 草稿工具结果(带路径)。
        flat = json.dumps(echo_json(probe), ensure_ascii=False)
        assert "一完成" in flat and "v1.md" in flat, flat[:400]
        second, timeline = drive_plan_turn(session2, [{"type": "text", "text": "周期二"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_request") and timeline.of("plan_approved"), timeline.entries
        assert mode_changes(second) == [("auto", "plan"), ("plan", "auto")]
        assert (sandbox.cwd / "f3-2.txt").read_text() == "周期二产物"


@pytest.mark.parametrize("resume_flag", ["none", "plan"])
def test_F4_resume后模式仅来自旗标(resume_flag, sandbox, serve_session, mock_script) -> None:
    """--resume 不恢复模式:无旗标 → auto(写成功);--plan-mode → plan(写被拒)。"""
    steps1 = script(plan_write("v1.md", _PLAN_V1), exit_plan(), say("一完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps1))) as session:
        first, _ = drive_plan_turn(session, [{"type": "text", "text": "周期一"}], APPROVE)
        single_terminal(first, "turn_complete")
        tid = rollout_thread_id(sandbox.home)
    steps2 = script(write_file("f4.txt", "恢复后写"), say("done"))
    args = ["--resume", tid] + (["--plan-mode"] if resume_flag == "plan" else [])
    with serve_session(args=args, env=sandbox.mock_env(mock_script(steps2))) as session2:
        events = session2.submit({"type": "user_input",
                                  "items": [{"type": "text", "text": "继续"}]})
        single_terminal(events, "turn_complete")
        if resume_flag == "none":
            assert (sandbox.cwd / "f4.txt").read_text() == "恢复后写"
        else:
            assert not (sandbox.cwd / "f4.txt").exists()
            ends = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"]
            assert ends and ends[0]["is_error"] is True, ends
            assert "Denied by hook" in json.dumps(ends[0]["output"], ensure_ascii=False)


def test_F5_修订循环中强杀_resume历史成对会话可用(sandbox, serve_session, mock_script) -> None:
    """revise 后的修订中途 kill:恢复后无未决审批重发,历史成对,已执行的
    修订步骤(改写结果 + v2 草稿)在回显中可见。"""
    steps1 = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                    plan_write("v2.md", "# plan f5 修订"), say("修订中"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps1))) as session:
        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "出方案"}]})
        state: dict[str, Any] = {}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "plan_ready" and "revised" not in state:
                state["revised"] = True
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "revise"})

        session.collect(sid, timeout=60.0, on_event=on_event)
        # 等修订草稿事件 + 其工具结果**确实落盘**(持久化并发,事件先于记录),
        # 再杀进程 —— 保证 resume 后回显能看到修订步骤。
        wait_any(session, lambda e: e["msg"].get("type") == "plan_draft_updated"
                 and "plan f5 修订" in e["msg"].get("markdown", ""))
        from wire import wait_for
        wait_for(lambda: any("plan f5 修订" in json.dumps(r, ensure_ascii=False)
                             for r in rollout_records(sandbox.home)),
                 timeout=10, message="修订步骤未落盘")
        tid = rollout_thread_id(sandbox.home)
        session.kill()
    steps2 = script(echo())
    with serve_session(args=["--resume", tid],
                       env=sandbox.mock_env(mock_script(steps2))) as session2:
        probe = session2.submit({"type": "user_input",
                                 "items": [{"type": "text", "text": "恢复"}]})
        single_terminal(probe, "turn_complete")
        assert first_event(session2.all_events(), "plan_ready") is None
        flat = json.dumps(echo_json(probe), ensure_ascii=False)
        # 修订循环的已完成步骤都在历史里:改写结果 + v2 草稿执行。
        assert "The user requested changes to the plan" in flat, flat[:400]
        # pw v2 的结果文本含草稿路径;草稿内容本身在 args 里,不进消息回放。
        assert "v2.md" in flat, flat[:400]
        assert (sandbox.cwd / ".zhuye" / "plan" / "v2.md").read_text() == "# plan f5 修订"
