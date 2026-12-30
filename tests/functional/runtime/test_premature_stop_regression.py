"""过早结束与批量编辑返工回归测试（覆盖会话 c60d29d3 根因）。

字段级验证（走真实 `zhuye serve` 原始 JSONL wire）：
1. Plan 批准进入执行阶段重置迭代计数（紧预算 `max_iterations = 4` 下规划期消耗 3 步后执行期不被提前截断），
   且同批多次 `edit` 同一文件全部成功（`read_before_edit` 写后刷新 `mtime` 而非 `forget`）；
2. 模型在收到 `runtime.nudge-final` 强收口指令后提前停手（`state.iteration <= max_iterations`），
   `turn_complete.status` 仍诚实上报 `"max_iterations"`，且 rollout `input_disposition.reason == "max_iterations"`；
3. 默认不设 `max_iterations`（`0` = 无上限，参考 Codex / Antigravity 主代理策略）时，
   连续超过旧 32 步阈值（35 步工具调用）仍正常以 `"success"` 收尾。
"""

from __future__ import annotations

from plan_harness import (
    APPROVE,
    drive_plan_turn,
    exit_plan,
    plan_write,
    say,
    script,
    single_terminal,
    tool,
)
from wire import DRAIN_TIMEOUT, wait_rollout_record_type

_PLAN = "# 批量编辑计划\n- 读取 target.txt 后同批执行 3 次 edit"


def test_plan批准重置阶段预算且同批多edit不误杀(sandbox, serve_session, mock_script) -> None:
    """紧预算 max_iterations=4：规划期耗 3 步 → 批准重置 → 同批 3 次 edit 同一文件全部成功。"""
    sandbox.write_config("[active]\nmax_iterations = 4\n")
    target = sandbox.cwd / "target.txt"
    target.write_text("alpha\nbeta\ngamma\n", encoding="utf-8")

    steps = script(
        tool("read", path="target.txt"),
        plan_write("batch.md", _PLAN),
        exit_plan(),
        {
            "type": "tool_batch",
            "calls": [
                {
                    "name": "edit",
                    "args": {"path": "target.txt", "old_string": "alpha", "new_string": "ALPHA"},
                },
                {
                    "name": "edit",
                    "args": {"path": "target.txt", "old_string": "beta", "new_string": "BETA"},
                },
                {
                    "name": "edit",
                    "args": {"path": "target.txt", "old_string": "gamma", "new_string": "GAMMA"},
                },
            ],
        },
        say("批量编辑完成"),
    )

    with serve_session(args=["--plan-mode"], env=sandbox.mock_env(mock_script(steps))) as session:
        events, timeline = drive_plan_turn(
            session,
            [{"type": "text", "text": "先规划再同批编辑 target.txt"}],
            APPROVE,
        )

    terminal = single_terminal(events, "turn_complete")
    assert terminal["msg"]["status"] == "success", terminal
    assert timeline.of("plan_approved"), timeline.entries

    call_names = {
        e["msg"]["call_id"]: e["msg"].get("tool_name")
        for e in events
        if e["msg"].get("type") == "tool_call_begin"
    }
    edit_ends = [
        e["msg"]
        for e in events
        if e["msg"].get("type") == "tool_call_end"
        and call_names.get(e["msg"].get("call_id")) == "edit"
    ]
    assert len(edit_ends) == 3, edit_ends
    assert all(end["is_error"] is False for end in edit_ends), edit_ends
    assert target.read_text(encoding="utf-8") == "ALPHA\nBETA\nGAMMA\n"


def test_nudge_final提前收口诚实上报max_iterations(sandbox, serve_session, mock_script) -> None:
    """max_iterations=4：前 2 轮调工具，第 3 轮收到强收口提醒后停手仍须上报 max_iterations。"""
    sandbox.write_config("[active]\nmax_iterations = 4\n")
    steps = script(
        tool("echo", text="step-1"),
        tool("echo", text="step-2"),
        say("FINAL ANSWER: incomplete handoff"),
    )

    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "执行多步任务"}]},
            timeout=DRAIN_TIMEOUT,
        )
        terminal = single_terminal(events, "turn_complete")
        assert terminal["msg"]["status"] == "max_iterations", terminal

        records = wait_rollout_record_type(sandbox.home, "input_disposition")
        disps = [r for r in records if r.get("type") == "input_disposition"]
        assert disps, records
        assert disps[-1].get("disposition") == "promoted", disps[-1]
        assert disps[-1].get("reason") == "max_iterations", disps[-1]


def test_默认无上限超过旧32步阈值不提前截断(sandbox, serve_session, mock_script) -> None:
    """未配置 max_iterations（默认 0 无上限）时，35 步连续工具调用仍以 success 完成。"""
    steps = script(
        *[tool("echo", text=f"step-{i}") for i in range(35)],
        say("35 步全部完成"),
    )

    with serve_session(env=sandbox.mock_env(mock_script(steps))) as session:
        events = session.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "连续执行 35 步"}]},
            timeout=DRAIN_TIMEOUT,
        )

    terminal = single_terminal(events, "turn_complete")
    assert terminal["msg"]["status"] == "success", terminal
    ends = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"]
    assert len(ends) == 35, len(ends)
    assert all(end["is_error"] is False for end in ends), ends
    # 最终回复按流式分片下发(delta 的切分边界由 provider 决定,协议约定
    # 「按到达顺序拼接即得完整消息」),先聚合再断言文本 —— 此前直接对原始
    # JSON 做子串匹配,分片边界一变(如 "35 步" + "全部完成")即误判失败。
    streamed = "".join(
        e["msg"].get("delta", "")
        for e in events
        if e["msg"].get("type") == "agent_message_delta"
    )
    final_text = streamed + "".join(
        e["msg"].get("text", "")
        for e in events
        if e["msg"].get("type") == "agent_message"
    )
    assert "35 步全部完成" in final_text, final_text
