"""plan 生命周期与修改循环(场景①:出 plan → 多次修改 → 满意才执行)。

断言口径:事件字段级 + 落盘产物 + 模式轨迹;全程 mock provider、零 token。
引擎事实见 plan_harness.py 模块文档。
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from wire import first_event, msg_types

from plan_harness import (APPROVE, REVISE, UserReply, drive_plan_turn, echo,
                          echo_json, enter_plan, exit_plan, mode_changes,
                          plan_write, say, script, single_terminal, tool,
                          wait_any, write_file)

_PLAN_V1 = "# plan v1\n- 方案一"
_PLAN_V2 = "# plan v2\n- 方案二"
_PLAN_V3 = "# plan v3\n- 方案三"


def test_A1_完整生命周期_进入_批准_执行(sandbox, serve_session, mock_script) -> None:
    """EnterPlanMode → PlanWrite → ExitPlanMode → 批准 → 同回合执行写文件。

    补齐 A8b 缺失的续跑断言:批准后模型确实执行 plan,单一终态。
    """
    steps = script(enter_plan("A1 任务"), plan_write("p1.md", _PLAN_V1), exit_plan(),
                   write_file("a1.txt", "A1 产物"), say("A1 构建完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "开始 A1"}],
                                           lambda i, msg: APPROVE)
        single_terminal(events, "turn_complete")
        assert first_event(events, "turn_complete")["msg"]["status"] == "success", msg_types(events)
        # 模式轨迹:进入批准 → plan;退出批准 → 默认档 auto(accept_edits 已弃用)。
        assert mode_changes(events) == [("auto", "plan"), ("plan", "auto")], mode_changes(events)
        readys = timeline.of("plan_ready")
        assert len(readys) == 1, timeline.entries
        assert timeline.of("plan_approved") == readys, timeline.entries
        # 执行产物:批准后 write 真实落盘。
        assert (sandbox.cwd / "a1.txt").read_text() == "A1 产物"
        assert "A1 构建完成" == "".join(e["msg"].get("delta", "") for e in events
                                       if e["msg"]["type"] == "agent_message_delta")


def test_A2_同一回合连续三次打回后批准(sandbox, serve_session, mock_script) -> None:
    """场景①核心:plan 模式下 3 份 plan、2 次打回(id 配对)、期间只读、最终批准执行。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   plan_write("v2.md", _PLAN_V2), exit_plan(),
                   plan_write("v3.md", _PLAN_V3), write_file("nope.txt", "打回期间不许写"),
                   exit_plan(), write_file("a2.txt", "A2 产物"), say("A2 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "开始 A2"}],
            lambda i, msg: REVISE if i < 2 else APPROVE,
        )
        single_terminal(events, "turn_complete")
        # 3 份 plan,plan_id 互异,内容逐版更新。
        readys = timeline.of("plan_ready")
        assert len(readys) == 3 and len(set(readys)) == 3, timeline.entries
        ready_events = [e["msg"] for e in events if e["msg"].get("type") == "plan_ready"]
        assert "plan v1" in ready_events[0]["markdown"], ready_events[0]
        assert "plan v2" in ready_events[1]["markdown"], ready_events[1]
        assert "plan v3" in ready_events[2]["markdown"], ready_events[2]
        # 2 次打回,plan_id 与前两份 plan 配对;批准发生在第三份。
        assert timeline.of("plan_rejected") == readys[:2], timeline.entries
        assert timeline.of("plan_approved") == [readys[2]], timeline.entries
        # 打回期间不切模式;唯一一次切换是批准 → 默认档 auto(accept_edits 已弃用)。
        assert mode_changes(events) == [("plan", "auto")], mode_changes(events)
        # 打回期间写被 hook 拒:无文件、错误结果。
        assert not (sandbox.cwd / "nope.txt").exists()
        denied = [e for e in events if e["msg"].get("type") == "tool_call_end"
                  and "nope" in json.dumps(e["msg"].get("args") or {})]
        assert denied and denied[0]["msg"]["is_error"] is True, events
        assert "Denied by hook" in json.dumps(denied[0]["msg"]["output"], ensure_ascii=False)
        # 最终产物落盘。
        assert (sandbox.cwd / "a2.txt").read_text() == "A2 产物"


def test_A3_跨回合打回_反馈作下一条用户消息(sandbox, serve_session, mock_script) -> None:
    """live plan_revise 的 CI 版:打回轮收尾留 plan,反馈轮出新 plan 并批准执行。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(), say("v1 已被打回,请给反馈"),
                   plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("a3.txt", "A3 产物"), say("A3 完成"))
    with serve_session(args=["--plan-mode"],
                       env=sandbox.mock_env(mock_script(steps))) as session:
        first, timeline1 = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], REVISE)
        single_terminal(first, "turn_complete")
        # 打回:plan_rejected 指向原 plan_id;未切模式;未产生文件。
        rejected = wait_any(session, lambda e: e["msg"].get("type") == "plan_rejected")
        assert rejected["msg"]["plan_id"] == timeline1.of("plan_ready")[0], rejected["msg"]
        assert mode_changes(first) == [], mode_changes(first)
        assert not (sandbox.cwd / "a3.txt").exists()
        # 反馈轮:新 plan → 批准 → 执行。
        second, timeline2 = drive_plan_turn(
            session, [{"type": "text", "text": "反馈:按 v2 改,创建 a3.txt"}], APPROVE)
        single_terminal(second, "turn_complete")
        ready2 = timeline2.of("plan_ready")
        assert ready2 and ready2[0] != timeline1.of("plan_ready")[0], (timeline1.entries, timeline2.entries)
        v2_ready = [e["msg"] for e in second if e["msg"].get("type") == "plan_ready"][0]
        assert "plan v2" in v2_ready["markdown"], v2_ready
        assert (sandbox.cwd / "a3.txt").read_text() == "A3 产物"


def test_A4_每条反馈进入对应那次修订的请求(sandbox, serve_session, mock_script) -> None:
    """request_echo 探针:改写后的工具输出 + steer 反馈确实进入模型请求;
    plan 期工具表无 write/edit。"""
    steps = script(enter_plan("A4 任务"), plan_write("v1.md", _PLAN_V1), exit_plan(), echo(),
                   plan_write("v2.md", _PLAN_V2), exit_plan(),
                   write_file("a4.txt", "A4 产物"), say("A4 完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        first, _ = drive_plan_turn(
            session, [{"type": "text", "text": "出方案"}],
            lambda i, msg: APPROVE if msg.get("type") == "plan_request"
            else UserReply("revise", feedback="A4-反馈:改用缓存方案"),
        )
        single_terminal(first, "turn_complete")
        snapshot = echo_json(first)
        flat = json.dumps(snapshot, ensure_ascii=False)
        # 引擎对 revise 的重写文本进入模型可见历史。
        assert "The user requested changes to the plan" in flat, flat[:400]
        # steer 反馈(attachment 优先级,system-reminder 包裹)进入同一请求。
        assert "A4-反馈:改用缓存方案" in flat, flat[:400]
        # plan 期工具表:写类被裁剪,plan 控制面工具在。
        tools = snapshot["tools"]
        assert "write" not in tools and "edit" not in tools, tools
        assert "ExitPlanMode" in tools and "PlanWrite" in tools, tools
        # 反馈轮:按修订后的方案批准并执行。
        second, timeline = drive_plan_turn(
            session, [{"type": "text", "text": "按反馈改好了,提交"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert "plan v2" in [e["msg"] for e in second
                             if e["msg"].get("type") == "plan_ready"][0]["markdown"]
        assert (sandbox.cwd / "a4.txt").read_text() == "A4 产物"


def test_A5_manual_approve切只读档_写被拒_切回auto恢复(sandbox, serve_session, mock_script) -> None:
    """manual_approve → prompt 档 = 只读语义(写类直接拒绝,不弹窗)。

    需要 ZHUYE_APPROVALS=1(注册交互门禁);set_permission_mode(auto)
    后恢复写能力。「弹窗」语义来自 approval_policy=prompt,见 A29 邻组
    (test_approval_sequences)的口径注释。
    """
    steps = script(plan_write("p5.md", _PLAN_V1), exit_plan(),
                   write_file("a5.txt", "不该写"), say("prompt 档收尾"),
                   write_file("a5b.txt", "批准后写"), say("auto 档收尾"))
    with serve_session(env=sandbox.mock_env(mock_script(steps), ZHUYE_APPROVALS="1")) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "开始 A5"}],
                                           UserReply("approve", choice="manual_approve"))
        single_terminal(events, "turn_complete")
        assert mode_changes(events) == [("auto", "prompt")], mode_changes(events)
        assert timeline.of("plan_approved") == timeline.of("plan_ready"), timeline.entries
        # prompt 档写类直接拒绝(不弹审批):无文件、无 approval_request。
        assert not (sandbox.cwd / "a5.txt").exists()
        assert first_event(events, "approval_request") is None, msg_types(events)
        denied = [e for e in events if e["msg"].get("type") == "tool_call_end"
                  and "a5.txt" in json.dumps(e["msg"].get("args") or {})]
        assert denied and denied[0]["msg"]["is_error"] is True, events
        # 切回 auto:全局 permission_mode_changed;prompt 回合策略下写类弹
        # 审批,批准后落盘(钉住「弹窗来自回合策略,拒绝来自询问档」的分工)。
        session.send({"type": "set_permission_mode", "mode": "auto"})
        wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed"
                 and e["msg"].get("to") == "auto")
        second, _ = drive_plan_turn(session, [{"type": "text", "text": "继续"}], APPROVE,
                                    thread_settings={"approval_policy": "prompt"},
                                    approve_tools=True)
        single_terminal(second, "turn_complete")
        approvals = [e["msg"] for e in second if e["msg"].get("type") == "approval_request"]
        assert approvals and approvals[0]["kind"]["type"] == "tool", msg_types(second)
        assert (sandbox.cwd / "a5b.txt").read_text() == "批准后写"


@pytest.mark.parametrize("choice", ["revise", "auto_mode", "manual_approve"])
def test_A6_进入请求按选择处置(choice, sandbox, serve_session, mock_script) -> None:
    """enter_plan_mode op → plan_request;revise=不进入(无事件),批准=切 plan。"""
    if choice == "revise":
        steps = script(write_file("a6.txt", "写"), say("完成"))
    else:
        steps = script(plan_write("p6.md", _PLAN_V1), exit_plan(), say("进入后出方案"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        evs = session.submit({"type": "enter_plan_mode", "task": "A6 探测"})
        req = first_event(evs, "plan_request")
        assert req is not None and req["msg"].get("task") == "A6 探测", msg_types(evs)
        pid = req["msg"]["plan_id"]
        session.send({"type": "plan_approval", "id": pid, "choice": choice})
        if choice == "revise":
            # Enter 方向 revise = 不进入:无模式切换、无 plan_ready,会话仍 auto。
            session.submit({"type": "query_guard_stats"})  # 会话存活性探针
            assert [e for e in session.all_events()
                    if e["msg"].get("type") == "permission_mode_changed"] == []
            second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "直接写"}]})
            single_terminal(second, "turn_complete")
            assert (sandbox.cwd / "a6.txt").exists(), "revise 后应仍在 auto,写应成功"
        else:
            changed = wait_any(session, lambda e: e["msg"].get("type") == "permission_mode_changed")
            assert changed["msg"]["to"] == "plan", changed["msg"]
            second, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], APPROVE)
            single_terminal(second, "turn_complete")
            assert timeline.of("plan_ready"), timeline.entries
            assert mode_changes(second) == [("plan", "auto")], mode_changes(second)


def test_A7_非plan模式直接提交计划(sandbox, serve_session, mock_script) -> None:
    """「非 Plan 模式直接调 ExitPlanMode」是合法工作流(tool_exec.rs 注释口径)。"""
    steps = script(plan_write("p7.md", _PLAN_V1), exit_plan(),
                   write_file("a7.txt", "A7 产物"), say("A7 完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "直接提交"}], APPROVE)
        single_terminal(events, "turn_complete")
        assert timeline.of("plan_ready") and timeline.of("plan_approved"), timeline.entries
        # 会话本就处默认档 auto:「use auto mode」批准后无模式变更(accept_edits 已弃用)。
        assert mode_changes(events) == [], mode_changes(events)
        assert (sandbox.cwd / "a7.txt").read_text() == "A7 产物"


@pytest.mark.parametrize("case", ["args_markdown", "fallback"])
def test_A8_退出计划的markdown回退链(case, sandbox, serve_session, mock_script) -> None:
    """markdown 回退链第一环(args["markdown"])与兜底 fallback。

    探针发现:第二环「最近一段非空 assistant 文本」跨 turn 不持久
    (上一 turn 的文本回复到不了下一 turn 的回退链),且 mock 下纯文本
    回复即收尾、无法在同 turn 内先文本后 ExitPlanMode —— 该环 mock 层
    不可达,不在本组钉死(fallback 文案自己也提示「prior assistant
    turn」,与 latest_content 的实际生命周期不符,见 COVERAGE.md 缺陷)。
    """
    if case == "args_markdown":
        steps = script(exit_plan(markdown="# A8 参数计划"), say("收尾"))
    else:
        steps = script(exit_plan(), say("收尾"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "提交"}], APPROVE)
        single_terminal(events, "turn_complete")
        ready = [e["msg"] for e in events if e["msg"].get("type") == "plan_ready"]
        assert ready and ready[0].get("markdown"), ready
        if case == "args_markdown":
            assert "# A8 参数计划" in ready[0]["markdown"], ready[0]["markdown"][:200]
        else:
            assert "plan markdown not provided" in ready[0]["markdown"], ready[0]["markdown"][:200]


def test_A9_规划期结构化澄清_答案进入上下文(sandbox, serve_session, mock_script) -> None:
    """plan 期 ask_user_question 可用(白名单),答案进入模型请求,plan 照常产出。

    用专用 Op `ask_user_question_response` 应答 —— 内联 question_answer item
    会开启一个新 turn 并抢走 mock 脚本的下一行(实测),编排不可靠。
    """
    steps = script(tool("ask_user_question", questions=[{
                        "header": "存储", "question": "用哪种存储?",
                        "options": [{"label": "SQLite", "description": "嵌入式"},
                                    {"label": "Postgres", "description": "服务端"}],
                        "multi_select": False}]),
                   echo(), plan_write("p9.md", _PLAN_V1), exit_plan(), say("A9 完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps), ZHUYE_APPROVALS="1")) as session:
        seen: dict[str, Any] = {}

        def on_event(ev: dict[str, Any]) -> None:
            m = ev.get("msg", {})
            if m.get("type") == "ask_user_question" and "request_id" in m and "answers" not in seen:
                seen["answers"] = True
                session.send({"type": "ask_user_question_response", "id": m["request_id"],
                              "answers": {"answers": [{"selected": [0]}]}})
            if m.get("type") == "plan_ready" and "approved" not in seen:
                seen["approved"] = True
                session.send({"type": "plan_approval", "id": m["plan_id"], "choice": "auto_mode"})

        sid = session.send({"type": "user_input", "items": [{"type": "text", "text": "先澄清再出方案"}]})
        first_events = session.collect(sid, timeout=60.0, on_event=on_event)
        # 第一回合以澄清后的 echo 收尾:答案 JSON 进入模型请求(tool 消息)。
        snapshot = echo_json(first_events)
        flat = json.dumps(snapshot, ensure_ascii=False)
        assert "selected" in flat, flat[:400]
        # echo 是纯文本回复,回合随之收尾;plan 流程在第二个回合继续。
        second, timeline = drive_plan_turn(session, [{"type": "text", "text": "出方案"}], APPROVE)
        single_terminal(second, "turn_complete")
        assert timeline.of("plan_ready"), timeline.entries


def test_A10_PlanWrite路径校验(sandbox, serve_session, mock_script) -> None:
    """绝对路径 / 路径穿越 / 非 .md 后缀 → is_error;合法路径落盘 .zhuye/plan/。"""
    steps = script(plan_write("/tmp/abs.md", "绝对路径"), plan_write("../escape.md", "穿越"),
                   plan_write("plain.txt", "非 md"), plan_write("ok.md", "# A10 合法"),
                   say("A10 完成"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "写计划"}]})
        single_terminal(events, "turn_complete")
        ends = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"]
        assert len(ends) == 4, msg_types(events)
        assert [e["is_error"] for e in ends] == [True, True, True, False], ends
        assert (sandbox.cwd / ".zhuye" / "plan" / "ok.md").read_text() == "# A10 合法"
        assert not (sandbox.cwd / "escape.md").exists()
        drafts = [e["msg"] for e in events if e["msg"].get("type") == "plan_draft_updated"]
        assert len(drafts) == 1 and "# A10 合法" in drafts[0]["markdown"], drafts


def test_A11_草稿事件不阻塞_无审批(sandbox, serve_session, mock_script) -> None:
    """多次 PlanWrite → 每次发 plan_draft_updated,不触发审批、回合正常收尾。"""
    steps = script(plan_write("a.md", "# A 草稿"), plan_write("b.md", "# B 草稿"), say("收尾"))
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "起草"}]})
        single_terminal(events, "turn_complete")
        drafts = [e["msg"] for e in events if e["msg"].get("type") == "plan_draft_updated"]
        assert [d["markdown"] for d in drafts] == ["# A 草稿", "# B 草稿"], drafts
        assert first_event(events, "plan_ready") is None, msg_types(events)
        assert first_event(events, "approval_request") is None, msg_types(events)
        assert mode_changes(events) == [], mode_changes(events)


def test_A12_多次打回的会话存活与幂等回执(sandbox, serve_session, mock_script) -> None:
    """打回两次后会话健康;批准后迟到/重复回执被幂等丢弃(不二次切模式)。"""
    steps = script(plan_write("v1.md", _PLAN_V1), exit_plan(),
                   plan_write("v2.md", _PLAN_V2), exit_plan(),
                   plan_write("v3.md", _PLAN_V3), exit_plan(),
                   write_file("a12.txt", "A12 产物"), say("A12 完成"), echo())
    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(session, [{"type": "text", "text": "开始"}],
                                           lambda i, msg: REVISE if i < 2 else APPROVE)
        single_terminal(events, "turn_complete")
        assert len(timeline.of("plan_ready")) == 3, timeline.entries
        assert (sandbox.cwd / "a12.txt").exists()
        # 会话本就处默认档 auto:「use auto mode」批准不产生模式变更(accept_edits 已弃用)。
        switches = mode_changes(events)
        assert switches == [], switches
        # 迟到 / 重复回执:无 waiter 时静默丢弃,无 error、模式不再变化。
        for pid in timeline.of("plan_ready"):
            session.send({"type": "plan_approval", "id": pid, "choice": "auto_mode"})
        session.send({"type": "plan_approval", "id": "00000000-0000-0000-0000-000000000000",
                      "choice": "auto_mode"})
        final = session.submit({"type": "user_input", "items": [{"type": "text", "text": "存活探针"}]})
        single_terminal(final, "turn_complete")
        assert mode_changes(session.all_events()) == [], mode_changes(session.all_events())
        assert "error" not in msg_types(final), msg_types(final)
