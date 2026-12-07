"""goal 组场景:目标模式(goal mode)的自校验闭环。

引擎事实(与 zhuye-goal / zhuye-core 对齐,改动需同步改本文件):

- `Op::EnterGoalMode {goal, verify_command, token_budget}` 建立
  `GoalController`;无 LLM client 时发 `GOAL_NO_CLIENT` 错误事件
  (不再静默丢弃目标模式);
- 每回合结束后 controller 跑一次 **LLM 自校验**(verifier 单独发一次
  模型请求 —— 会消耗 mock 脚本的一行!),回复须是结构化 JSON:
  `{"verdict":"met","evidence":[...]}` / `{"verdict":"unmet","remaining":[...]}`
  / `{"verdict":"blocked","reason":"..."}`;解析失败 → 校验失败(warn,
  不续作);
- 判定顺序:先算 verdict,再累加 `tokens_used` → 预算用尽
  (`BudgetLimited`) > verdict=met 且 verify_command 通过(`Complete`)
  > verdict=blocked 且连续 3 次(`Blocked`,BLOCKED_THRESHOLD=3)
  > 其余 `Active`;
- 未达成的续作文本以 `<system-reminder>[goal continuation]` 包裹注入
  **自动续跑回合**(goal-cont-* submission):直连 goal mode 在 unmet 且
  仍 active 时由引擎自行拉起下一回合(c5615f8),连续推进直到判定 met
  / 3-strike blocked / 预算耗尽 / 轮次上限(MAX_STANDALONE_GOAL_TURNS=16)
  / 无进展熔断;队列驱动器(goal-queue)接管时不自动拉起。用户主动输入
  会取消挂起的自动续跑,续作经 steering 队列并入该输入回合;
- 终态(Complete / Blocked / BudgetLimited)会清空 state,只把终态留在
  `last_outcome`;遥测 `goal.turn.verified` 落在
  `$ZHUYE_HOME/traces/log/zhuye-<date>.jsonl`(context 里带 verdict/status)。

mock 脚本行序:模型回复在前、verifier 的 JSON 在后(verifier 在回合
结束后才发请求)。
"""

from __future__ import annotations

import json
import time

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


VERDICT_MET = '{"verdict":"met","evidence":["目标产物已生成并通过校验命令"]}'
VERDICT_UNMET = '{"verdict":"unmet","remaining":["产物尚未创建"]}'


def _goal_records(env: lib.Env) -> list[dict]:
    return env.span_events("goal.turn.verified")


def _ctx_of(record: dict) -> dict:
    ctx = record.get("context")
    return ctx if isinstance(ctx, dict) else {}


# ── goal_met:目标达成 ──────────────────────────────────────────────────────


def _run_goal_met(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.op({"type": "enter_goal_mode", "goal": cx.p("goal") or "创建 out.txt",
          "verify_command": cx.p("verify_command") or "test -f out.txt"})

    turn = s.turn(
        "请完成目标:创建文件 out.txt(内容 done),然后用 bash 执行 "
        "`cat out.txt` 确认内容,并在答复里贴出 cat 的输出作为证据。",
        timeout=cx.timeout(),
    )
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")
    cx.checks.add("产物已创建(out.txt)", cx.exists(env.ws, "out.txt"), "路径 out.txt")

    records = _goal_records(env)
    cx.checks.add("遥测记录 goal.turn.verified", bool(records),
                  f"记录数={len(records)}")
    ctx = _ctx_of(records[-1]) if records else {}
    cx.checks.add(
        "状态机推进到终态或仍 active(goal 控制器确实在跑)",
        ctx.get("status") in ("complete", "active", "budget_limited", "blocked"),
        f"context={json.dumps(ctx, ensure_ascii=False)}",
    )
    # 「判 met」取决于模型裁判的证据判断(goal 已达成但裁判认为证据不足
    # 时判 unmet 属模型质量,不是引擎缺陷)—— 未判 met 时跳过该断言。
    if ctx.get("status") == "complete":
        cx.checks.add("判定为 met 且状态 complete", ctx.get("verdict") == "met",
                      f"context={json.dumps(ctx, ensure_ascii=False)}")
    else:
        cx.checks.skip("判定为 met 且状态 complete",
                       f"模型裁判判 {ctx.get('verdict')},未进 complete"
                       f"(goal={ctx.get('status')})")


def _mock_goal_met(params: dict) -> list[dict]:
    return [
        _tool("write", {"path": "out.txt", "content": "done\n"}),
        _tool("bash", {"command": "cat out.txt"}),
        _text("cat 输出: done"),
        _text(VERDICT_MET),
    ]


GOAL_MET = lib.Scenario(
    "goal_met",
    "目标模式:LLM 自校验判定达成 + 校验命令通过 → complete",
    _run_goal_met,
    effort="low",
    defaults={"goal": "创建 out.txt", "verify_command": "test -f out.txt"},
    gateway_script=_mock_goal_met,
)


# ── goal_unmet:未达成 → 续作文本入队 ───────────────────────────────────────


def _run_goal_unmet(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.op({"type": "enter_goal_mode", "goal": cx.p("goal") or "创建 out.txt"})
    first = s.turn("请先创建文件 out.txt(内容 done)。", timeout=cx.timeout())

    records = _goal_records(env)
    cx.checks.add("首回合后有 goal.turn.verified 记录", bool(records),
                  f"记录数={len(records)}")
    ctx = _ctx_of(records[-1]) if records else {}
    if ctx.get("verdict") == "met":
        # 真模型可能首轮就判 met —— 那就没有续作路径可观察(协议面本身
        # 无异常),判跳过而不是失败。
        lib.skip_all(cx, ["判定为 unmet(状态仍 active)", "续作文本已注入下一回合上下文"],
                     "真模型首轮即判 met,未进入续作路径")
        cx.checks.add("续作后判定 met(目标闭环)", True, "首轮即达成")
        cx.checks.add("目标达成后产物出现", cx.exists(env.ws, "out.txt"), "路径 out.txt")
        return
    cx.checks.add("判定为 unmet(状态仍 active)",
                  ctx.get("verdict") == "unmet" and ctx.get("status") == "active",
                  f"context={json.dumps(ctx, ensure_ascii=False)}")

    # 直连 goal mode 在 unmet 后由引擎自动续跑(goal-cont-* submission,
    # c5615f8):续作文本以 <system-reminder>[goal continuation] 包裹注入
    # 续跑回合,直到判定 met / 熔断。等待自动续跑闭环,不再依赖用户输入。
    deadline = time.monotonic() + cx.timeout()
    ctx2: dict = {}
    while time.monotonic() < deadline:
        records2 = _goal_records(env)
        if records2:
            ctx2 = _ctx_of(records2[-1])
            if ctx2.get("verdict") == "met" or ctx2.get("status") != "active":
                break
        time.sleep(0.3)
    # 续作文本作为 goal-cont 回合的用户项落进 rollout —— 真模型下这是不依赖
    # 「模型回显请求」的观测口(内部续跑指令以 system-reminder 包裹落盘)。
    rollout = env.rollout_text(s.session_id or "")
    in_rollout = "Continue working toward the active goal" in rollout \
        or "[goal continuation]" in rollout
    cx.checks.add(
        "续作文本已注入下一回合上下文",
        in_rollout,
        f"rollout 含续作文本={in_rollout},rollout 长度={len(rollout)}",
    )
    cx.checks.add("续作后判定 met(目标闭环)",
                  ctx2.get("verdict") == "met",
                  f"context={json.dumps(ctx2, ensure_ascii=False)}")
    cx.checks.add("目标达成后产物出现", cx.exists(env.ws, "out.txt"), "路径 out.txt")


def _mock_goal_unmet(params: dict) -> list[dict]:
    return [
        _tool("write", {"path": "out.txt", "content": "done\n"}),
        _text("已创建 out.txt。"),
        _text(VERDICT_UNMET),          # 第一回合的 verifier
        {"type": "request_echo"},      # 第二回合:回显模型看到的 messages
        _text(VERDICT_MET),            # 第二回合的 verifier
    ]


GOAL_UNMET = lib.Scenario(
    "goal_unmet",
    "目标模式:未达成 → 续作文本入队,下一回合合并注入后达成",
    _run_goal_unmet,
    effort="low",
    defaults={"goal": "创建 out.txt"},
    gateway_script=_mock_goal_unmet,
)


# ── goal_budget:token 预算耗尽 ─────────────────────────────────────────────


def _run_goal_budget(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.op({"type": "enter_goal_mode", "goal": cx.p("goal") or "做一个长期任务",
          "token_budget": int(cx.p("token_budget", 1))})
    turn = s.turn("先做一点(例如创建一个临时文件 work.txt)。", timeout=cx.timeout())

    records = _goal_records(env)
    ctx = _ctx_of(records[-1]) if records else {}
    cx.checks.add(
        "token 预算耗尽 → budget_limited",
        ctx.get("status") == "budget_limited",
        f"context={json.dumps(ctx, ensure_ascii=False)}",
    )
    cx.checks.add("回合本身正常收尾(预算收口不等于回合失败)",
                  turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _mock_goal_budget(params: dict) -> list[dict]:
    return [_text("做了一点。"), _text(VERDICT_UNMET)]


GOAL_BUDGET = lib.Scenario(
    "goal_budget",
    "目标模式:token 预算耗尽 → budget_limited 终态",
    _run_goal_budget,
    effort="low",
    defaults={"goal": "做一个长期任务", "token_budget": 1},
    gateway_script=_mock_goal_budget,
)


# ── goal_plugin:goal-queue 插件(goal / queue 工具 + 自动续作)──────────────


def _run_goal_plugin(cx: lib.Ctx) -> None:
    env = cx.env(plugins=["goal-queue"])
    s = cx.session(env)

    turn = s.turn("先用 tool_search 找到 goal/queue 工具,再用 goal 设定目标、"
                  "用 queue 排一个任务。", timeout=cx.timeout())

    tool_names = list(turn.tool_names)
    if "goal" not in tool_names and "queue" not in tool_names:
        lib.skip_all(cx, ["goal 工具被调用", "queue 工具被调用",
                          "goal / queue 调用均成功",
                          "tool_search 能搜到 goal / queue 工具"],
                     "模型未按提示调用 goal / queue 工具(真模型自由发挥)")
        return
    cx.checks.add("goal 工具被调用", "goal" in tool_names, f"工具序列={tool_names}")
    cx.checks.add("queue 工具被调用", "queue" in tool_names, f"工具序列={tool_names}")

    failed = [r for r in turn.tool_results() if r["is_error"]]
    cx.checks.add("goal / queue 调用均成功", not failed,
                  f"失败={[(r['call_id'], r['text'][:120]) for r in failed]}")

    # 插件工具以 Builtin 源注册:不进 always_on 广播集(模型经 tool_search
    # 发现),因此这里断言「tool_search 能搜到它们」而不是「广播集里有」。
    search_hit = [r for r in turn.tool_results()
                  if "queue" in r["text"] and "goal" in r["text"]]
    cx.checks.add("tool_search 能搜到 goal / queue 工具", bool(search_hit),
                  f"搜索命中={len(search_hit)}")


def _mock_goal_plugin(params: dict) -> list[dict]:
    return [
        _tool("tool_search", {"query": "goal"}),
        _tool("goal", {"action": "enter", "goal": "整理工作区"}),
        _tool("queue", {"action": "add", "prompt": "再整理一次"}),
    ]


GOAL_PLUGIN = lib.Scenario(
    "goal_plugin",
    "goal-queue 插件:goal / queue 工具注册且可调用",
    _run_goal_plugin,
    effort="low",
    defaults={},
    gateway_script=_mock_goal_plugin,
)


# ── goal_blocked_and_exit:连续 3 次 blocked 熔断 + ExitGoalMode 退出 ───────


VERDICT_BLOCKED = '{"verdict":"blocked","reason":"缺少外部硬件凭据无法继续"}'


def _run_goal_blocked_and_exit(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    # 1) 首回合 verifier 返回 blocked → 直连 goal mode 自动续跑(c5615f8),
    #    引擎自行推进后续回合,连续 3 次 blocked → Blocked 终态熔断。
    #    轮询遥测等终态,不再连发 3 条用户输入(会与自动续跑竞速互抢脚本行)。
    s.op({"type": "enter_goal_mode", "goal": "连接外部专有硬件并读取序列号"})
    t = s.turn(
        "当前环境没有专有硬件驱动与凭据,请如实说明受阻原因。",
        timeout=cx.timeout(),
    )
    assert t.completed
    deadline = time.monotonic() + cx.timeout()
    ctx_last: dict = {}
    while time.monotonic() < deadline:
        records = _goal_records(env)
        if records:
            ctx_last = _ctx_of(records[-1])
            if ctx_last.get("status") != "active":
                break
        time.sleep(0.3)
    if cx.gateway or ctx_last.get("status") == "blocked":
        cx.checks.add(
            "连续 3 次 blocked 判定进入 status=blocked 终态",
            ctx_last.get("verdict") == "blocked" and ctx_last.get("status") == "blocked",
            f"ctx={ctx_last}",
        )
    else:
        cx.checks.skip(
            "连续 3 次 blocked 判定进入 status=blocked 终态",
            f"真模型裁判判定为 {ctx_last.get('verdict')}(status={ctx_last.get('status')})",
        )

    # 2) 重新进入 goal 模式后主动发送 ExitGoalMode → 后续回合不再产生 goal.turn.verified。
    before_count = len(_goal_records(env))
    s.op({"type": "enter_goal_mode", "goal": "临时目标待取消"})
    s.op({"type": "exit_goal_mode"})
    t_after = s.turn("退出目标模式后普通回复 OK。", timeout=cx.timeout())
    time.sleep(0.3)
    after_count = len(_goal_records(env))
    cx.checks.add(
        "Op::ExitGoalMode 退出后后续回合不再触发 goal 自校验",
        t_after.completed and after_count == before_count,
        f"before={before_count}, after={after_count}",
    )


def _gw_goal_blocked_and_exit(_params: dict) -> list[dict]:
    return [
        _text("受阻第 1 次"),
        _text(VERDICT_BLOCKED),
        _text("受阻第 2 次"),
        _text(VERDICT_BLOCKED),
        _text("受阻第 3 次"),
        _text(VERDICT_BLOCKED),
        _text("OK"),
    ]


GOAL_BLOCKED_EXIT = lib.Scenario(
    "goal_blocked_and_exit",
    "目标模式:连续 3 次 blocked 终态熔断 + Op::ExitGoalMode 干净退出",
    _run_goal_blocked_and_exit,
    effort="low",
    gateway_script=_gw_goal_blocked_and_exit,
)


# ── goal_queue_multi:goal-queue 插件多目标串行入队跑通 ──────────────────────


def _run_goal_queue_multi(cx: lib.Ctx) -> None:
    env = cx.env()
    ok, _staged, detail = lib.stage_repo_plugin(cx, env, "goal-queue")
    en = lib.run_cli(cx, env, "plugin", "enable", "goal-queue@inline")
    cx.checks.add(
        "隔离安装并启用 goal-queue@inline 插件",
        ok and en.returncode == 0,
        f"{detail}; enable_rc={en.returncode}",
    )

    s = cx.session(env)
    turn = s.turn(
        "请用 queue 工具依次调用两次 add_goal(目标甲与目标乙,verify_command='true') 再调用 queue start 启动队列。",
        timeout=cx.timeout(),
    )
    q_calls = lib.tool_calls_by_name(turn, "queue")
    if len(q_calls) < 2 and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "queue add_goal ×2 + start 入队成功",
                "多 goal 任务严格串行跑完并结清 status=done",
            ],
            "真模型未按提示排入双 goal 队列",
        )
        return

    cx.checks.add(
        "queue add_goal ×2 + start 入队成功",
        len(q_calls) >= 3 and all(not c["is_error"] for c in q_calls),
        f"q_calls={[c['text'][:80] for c in q_calls]}",
    )

    import glob
    import os

    deadline = time.monotonic() + (35.0 if cx.gateway else 180.0)
    tasks: list[dict] = []
    while time.monotonic() < deadline:
        q_files = glob.glob(os.path.join(env.zhuye_home, "queue", "*.json"))
        if q_files:
            with open(q_files[0], encoding="utf-8") as f:
                data = json.load(f)
            tasks = data.get("tasks") or []
            if len(tasks) >= 2 and all(t.get("status") in ("done", "failed") for t in tasks):
                break
        time.sleep(0.3)

    cx.checks.add(
        "多 goal 任务严格串行跑完并结清 status=done",
        len(tasks) >= 2
        and all(t.get("status") == "done" and t.get("note") == "goal complete" for t in tasks[:2])
        and (tasks[0].get("started_at") or "") <= (tasks[1].get("started_at") or ""),
        f"tasks={tasks[:2]}",
    )


def _gw_goal_queue_multi(_params: dict) -> list[dict]:
    return [
        _tool("queue", {"action": "add_goal", "objective": "完成目标甲", "verify_command": "true", "token_budget": 8000}),
        _tool("queue", {"action": "add_goal", "objective": "完成目标乙", "verify_command": "true", "token_budget": 8000}),
        _tool("queue", {"action": "start"}),
        _text("两个目标已入队并启动。"),
        _text("目标甲执行完成。"),
        _text(VERDICT_MET),
        _text("目标乙执行完成。"),
        _text(VERDICT_MET),
    ]


GOAL_QUEUE_MULTI = lib.Scenario(
    "goal_queue_multi",
    "goal-queue 插件:多 goal 入队严格串行执行并结清 done",
    _run_goal_queue_multi,
    effort="low",
    gateway_script=_gw_goal_queue_multi,
)
