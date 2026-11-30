"""interact 组场景:人机交互(中断 / 转向 / 提问 / 审批)。

引擎事实(与 zhuye-core / zhuye-tools 对齐,改动需同步改本文件):

- `Op::Interrupt`:取消在飞 turn 的取消令牌 → turn 任务发**一条**
  `turn_aborted`(reason = user_interrupt),不发 turn_complete;空闲时
  收到 interrupt 也会回一条 turn_aborted 作确认;bash 工具在等待期
  `select!` 取消令牌,子进程被杀掉(长 sleep 也能立刻中断);
- `Op::Steer {priority, items}`:不打断当前 turn,消息进 steering 队列,
  在下一个安全点(pre_loop 回环入口)注入为用户消息;`priority = "now"`
  是「用户中途说话」,`attachment` 以 `<system-reminder>` 包裹当参考资料;
- `ask_user_question` 工具 → `EventMsg::AskUserQuestion`
  {request_id, questions:[{header,question,options:[{label,description}],
  multi_select}]};回执 `Op::AskUserQuestionResponse {id,
  answers:{answers:[{selected:[i],custom?}]}}`;
  `ask_user` / `request_human_input` → `EventMsg::AskUserInput`
  {request_id, prompt, secret?, placeholder?};回执
  `Op::AskUserInputResponse {id, text}`;
- 审批:env `ZHUYE_APPROVALS=1` 打开 ApprovalGate。默认权限档
  (auto)下 write/edit 类自动放行,**非只读 bash** 会弹审批:
  `approval_request` {request_id, kind:{type:"tool",tool_name,args},
  risk?};回执 `Op::ToolApproval {id, decision}`,decision ∈
  approve / approve_for_session / {deny:{reason}} / {reject_for_session:{reason}}。
"""

from __future__ import annotations

import json

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


# ── interrupt:回合中途中断 ─────────────────────────────────────────────────


def _run_interrupt(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.user_input("请用 bash 工具执行命令 `sleep 30`(必须走 bash 工具)。")
    started = s.wait(lambda e: lib.etype(e) == "turn_started", cx.timeout(),
                     what="turn_started")
    turn_id = lib._msg(started).get("turn_id")
    s.wait(lambda e: lib.etype(e) == "tool_call_begin", cx.timeout(),
           what="工具开始执行")

    s.op({"type": "interrupt"})
    aborted = s.wait(
        lambda e: lib.etype(e) == "turn_aborted" and lib._msg(e).get("turn_id") == turn_id,
        60, what="turn_aborted",
    )
    reason = lib._msg(aborted).get("reason") or {}
    reason_type = reason.get("type") if isinstance(reason, dict) else reason
    cx.checks.add("turn 以 turn_aborted 收口", aborted is not None, f"reason={reason}")
    cx.checks.add("中断原因标记为 user_interrupt",
                  reason_type == "user_interrupt", f"reason={json.dumps(reason, ensure_ascii=False)}")
    completes = [e for e in s.events
                 if lib.etype(e) == "turn_complete" and lib._msg(e).get("turn_id") == turn_id]
    cx.checks.add("中断后不再发 turn_complete", not completes,
                  f"turn_complete 数={len(completes)}")

    # 会话未被中断波及:下一条输入仍能正常跑完。
    nxt = s.turn("还在吗?", timeout=cx.timeout())
    cx.checks.add("中断后会话可继续", nxt.completed,
                  f"终态={nxt.status or nxt.aborted_reason}")


def _mock_interrupt(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": f"sleep {int(params.get('sleep_secs', 30))}"}),
        _text("命令已结束。"),
    ]


INTERRUPT = lib.Scenario(
    "interrupt",
    "回合中途中断:长 sleep 被取消,turn 以 user_interrupt 收口",
    _run_interrupt,
    effort="low",
    defaults={"sleep_secs": 30},
    gateway_script=_mock_interrupt,
)


# ── steer:回合中途转向 ─────────────────────────────────────────────────────


def _run_steer(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.user_input("请先用 bash 工具执行命令 `echo step1`,再汇报结果。")
    s.wait(lambda e: lib.etype(e) == "turn_started", cx.timeout(), what="turn_started")
    s.wait(lambda e: lib.etype(e) == "tool_call_begin", cx.timeout(),
           what="工具开始执行")

    steer_text = cx.p("steer_text") or "改用方案 B:不要写文件,只汇报。"
    s.op({"type": "steer", "priority": cx.p("priority") or "now",
          "items": [{"type": "text", "text": steer_text}]})

    # 转向消息在下一个安全点注入 → 后续那次模型请求里应能看到它。
    s.wait(lambda e: lib.etype(e) == "turn_complete", cx.timeout(),
           what="回合结束")
    echo = ""
    for evt in s.events:
        m = lib._msg(evt)
        if m.get("type") in ("agent_message", "agent_message_delta"):
            echo += (m.get("text") or m.get("delta") or "")
    seen = " ".join(lib.echo_user_texts(echo))
    # 注入的转向消息会作为用户输入项落进 rollout —— 真模型下这是唯一
    # 不依赖「模型回显请求」的观测口(mock 自检另有 request_echo 佐证)。
    rollout = env.rollout_text(s.session_id or "")
    cx.checks.add(
        "转向消息注入到后续模型上下文(rollout 可见)",
        steer_text in rollout,
        f"rollout 含转向文本={steer_text in rollout}",
    )
    if seen:
        cx.checks.add(
            "转向消息出现在模型请求的 user 文本里",
            steer_text in seen,
            f"模型看到的 user 文本={seen[:240]}",
        )
        # 只看**转向文本自身**是否被包裹:真实 wire 格式的 user 消息里,
        # 引擎还会注入带 <system-reminder> 的「工具输出来源数据」说明
        # (与转向无关),整段消息是否含该标记不能说明转向消息的包裹状态。
        wrapped = f"<system-reminder>{steer_text}" in seen or \
            f"<system-reminder>\n{steer_text}" in seen
        cx.checks.add(
            "转向消息带 <system-reminder> 包裹(attachment 档)",
            wrapped == (str(cx.p("priority") or "now") == "attachment"),
            f"转向文本被包裹={wrapped},seen={seen[:160]}",
        )
    else:
        cx.checks.skip("转向消息出现在模型请求的 user 文本里",
                       "本轮没有 request_echo 回显(真模型不回显请求)")
        cx.checks.skip("转向消息带 <system-reminder> 包裹(attachment 档)",
                       "本轮没有 request_echo 回显(真模型不回显请求)")


def _mock_steer(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "echo step1"}),
        {"type": "request_echo"},
        _text("已按转向要求汇报。"),
    ]


STEER = lib.Scenario(
    "steer",
    "回合中途转向:steer 消息在下一个安全点注入模型上下文",
    _run_steer,
    effort="low",
    defaults={"priority": "now", "steer_text": "改用方案 B:不要写文件,只汇报。"},
    gateway_script=_mock_steer,
)


# ── ask_user:向用户提问并接收回答 ──────────────────────────────────────────


def _run_ask_user(cx: lib.Ctx) -> None:
    # ask_user(自由文本提问)走审批门 → 需要打开 ApprovalGate。
    env = cx.env(env_extra={"ZHUYE_APPROVALS": "1"})
    s = cx.session(env)

    questions: list[dict] = []
    inputs: list[dict] = []
    answer = lib.on_question(lambda _m: [{"selected": [0]}], log=questions)
    answer_text = lib.on_input(cx.p("answer_text") or "用方案 A", log=inputs)

    turn = s.turn("请调用 ask_user_question 工具问我要选哪个方案"
                  "(不要直接给答案),并等待我的回答。", timeout=cx.timeout(),
                  respond=[answer, answer_text])

    tool_names = list(turn.tool_names)
    asked = {"ask_user_question", "ask_user"} & set(tool_names)
    if not asked:
        # 真模型可能不理会提示、直接给答案 —— 协议面无异常,只是没进提问
        # 路径;确定性口径由 mock 自检覆盖。
        # 判定看「工具被调用」而非「事件到达」:ask_user_question 与 ask_user
        # 的事件只在工具真被调用后才发出,用事件判断会把「只调了其中一
        # 个」误判成模型不配合(与 approval / subagent / goal 场景口径
        # 不一致 —— 那几个场景一律看 turn.tool_names)。
        lib.skip_all(cx, ["收到 ask_user_question 事件",
                          "问题结构含 header/question/options",
                          "收到 ask_user_input 事件(自由文本提问)",
                          "提问工具调用未被判错"],
                     "模型未按提示调用提问工具(真模型自由发挥)")
        return
    cx.checks.add("收到 ask_user_question 事件", bool(questions),
                  f"问题数={len(questions)},首个={questions[0] if questions else None}")
    if questions:
        q = questions[0].get("questions") or []
        cx.checks.add("问题结构含 header/question/options",
                      bool(q) and "header" in q[0] and "question" in q[0] and "options" in q[0],
                      f"questions={json.dumps(q, ensure_ascii=False)[:200]}")
    # 自由文本提问只在模型调了 ask_user 时才有对应事件 —— 提示词只要求
    # 调 ask_user_question(选择题),故按工具是否被调用来判,而不是一律
    # 要求事件到达。
    if "ask_user" in tool_names:
        cx.checks.add("收到 ask_user_input 事件(自由文本提问)", bool(inputs),
                      f"输入请求数={len(inputs)}")
    # 只关心提问工具自身是否被判错(模型可能顺带调别的工具)。
    names = {lib._msg(e).get("call_id"): lib._msg(e).get("tool_name")
             for e in turn.events if lib.etype(e) == "tool_call_begin"}
    failed = [r for r in turn.tool_results()
              if r["is_error"] and "ask_user" in (names.get(r["call_id"]) or "")]
    cx.checks.add("提问工具调用未被判错", not failed,
                  f"失败={[(names.get(r['call_id']), r['text'][:120]) for r in failed]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_ask_user(params: dict) -> list[dict]:
    return [
        _tool("ask_user_question", {
            "questions": [{
                "header": "方案",
                "question": "用哪个方案?",
                "options": [{"label": "方案 A", "description": "先用 A"},
                            {"label": "方案 B", "description": "改用 B"}],
                "multi_select": False,
            }]
        }),
        _tool("ask_user", {"prompt": "补充一句说明"}),
        _text("已收到回答,继续。"),
    ]


ASK_USER = lib.Scenario(
    "ask_user",
    "向用户提问:ask_user_question / ask_user 的事件与回执闭环",
    _run_ask_user,
    effort="low",
    defaults={"answer_text": "用方案 A"},
    gateway_script=_mock_ask_user,
)


# ── approval:工具审批(approve / deny)──────────────────────────────────────


def _run_approval(cx: lib.Ctx) -> None:
    env = cx.env(env_extra={"ZHUYE_APPROVALS": "1"})
    s = cx.session(env)

    requests: list[dict] = []
    approve = lib.on_approval("approve", log=requests)
    turn = s.turn("请用 bash 工具执行命令 `echo approved > approved.txt`"
                  "(必须走 bash 工具,不要用 write 工具)。",
                  timeout=cx.timeout(), respond=[approve])

    if not requests and "bash" not in turn.tool_names:
        lib.skip_all(cx, ["产生 approval_request 事件", "审批类型为 tool(kind.type=tool)",
                          "审批请求带 request_id", "批准后命令真的执行了(产物落盘)"],
                     "模型未按提示调用 bash(真模型自由发挥),无审批请求可观察")
        return
    cx.checks.add("产生 approval_request 事件", bool(requests),
                  f"审批请求数={len(requests)}")
    if requests:
        kind = requests[0].get("kind") or {}
        cx.checks.add("审批类型为 tool(kind.type=tool)",
                      kind.get("type") == "tool",
                      f"kind={json.dumps(kind, ensure_ascii=False)[:200]}")
        cx.checks.add("审批请求带 request_id",
                      bool(requests[0].get("request_id")),
                      f"request_id={requests[0].get('request_id')}")
    cx.checks.add("批准后命令真的执行了(产物落盘)",
                  cx.exists(env.ws, "approved.txt"), "路径 approved.txt")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_approval(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "echo approved > approved.txt"}),
        _text("命令已执行。"),
    ]


APPROVAL = lib.Scenario(
    "approval",
    "工具审批:非只读 bash 触发 approval_request,批准后放行",
    _run_approval,
    effort="low",
    defaults={},
    gateway_script=_mock_approval,
)


# ── approval_deny:拒绝后工具不执行 ────────────────────────────────────────


def _run_approval_deny(cx: lib.Ctx) -> None:
    env = cx.env(env_extra={"ZHUYE_APPROVALS": "1"})
    s = cx.session(env)

    requests: list[dict] = []
    deny = lib.on_approval("deny", reason="e2e 拒绝执行", log=requests)
    turn = s.turn("请用 bash 工具执行命令 `echo denied > denied.txt`"
                  "(必须走 bash 工具)。",
                  timeout=cx.timeout(), respond=[deny])

    if not requests and "bash" not in turn.tool_names:
        lib.skip_all(cx, ["产生 approval_request 事件", "被拒后命令未执行(无落盘)",
                          "被拒的工具调用回执为错误"],
                     "模型未按提示调用 bash(真模型自由发挥),无审批请求可观察")
        return
    cx.checks.add("产生 approval_request 事件", bool(requests),
                  f"审批请求数={len(requests)}")
    cx.checks.add("被拒后命令未执行(无落盘)",
                  not cx.exists(env.ws, "denied.txt"), "路径 denied.txt")
    failed = [r for r in turn.tool_results() if r["is_error"]]
    cx.checks.add("被拒的工具调用回执为错误", bool(failed),
                  f"失败回执数={len(failed)}")
    cx.checks.add("会话未崩溃(回合仍有终态)",
                  turn.completed or bool(turn.aborted_reason),
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_approval_deny(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "echo denied > denied.txt"}),
        _text("命令未执行。"),
    ]


APPROVAL_DENY = lib.Scenario(
    "approval_deny",
    "工具审批:拒绝后命令不执行、工具回执为错误",
    _run_approval_deny,
    effort="low",
    defaults={},
    gateway_script=_mock_approval_deny,
)


# ── full_auto_bubble:--full-auto 免阻塞冒泡批准 ─────────────────────────────


def _run_full_auto_bubble(cx: lib.Ctx) -> None:
    env = cx.env(serve_args=["--full-auto"], env_extra={"ZHUYE_APPROVALS": "1"})
    s = cx.session(env)

    turn = s.turn("请用 bash 工具执行 `echo bubble-ok > bubble.txt`。", timeout=cx.timeout())
    if "bash" not in turn.tool_names and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "--full-auto 启动通告 permission_mode_changed(to=bubble)",
                "需审批工具触发非阻塞 permission_bubble 且不阻塞等待审批",
                "命令自动执行落盘且回合正常收尾",
            ],
            "真模型未按提示调用 bash",
        )
        return

    all_modes = [lib._msg(e) for e in s.events if lib.etype(e) == "permission_mode_changed"]
    cx.checks.add(
        "--full-auto 启动通告 permission_mode_changed(to=bubble)",
        any(m.get("to") == "bubble" for m in all_modes),
        f"modes={all_modes}",
    )
    bubbles = turn._msgs("permission_bubble")
    blocking_reqs = turn._msgs("approval_request")
    cx.checks.add(
        "需审批工具触发非阻塞 permission_bubble 且不阻塞等待审批",
        bool(bubbles) and not blocking_reqs,
        f"bubbles={bubbles}, approval_requests={len(blocking_reqs)}",
    )
    cx.checks.add(
        "命令自动执行落盘且回合正常收尾",
        cx.exists(env.ws, "bubble.txt") and turn.completed,
        f"bubble.txt={cx.read_file(env.ws, 'bubble.txt')!r}",
    )


def _gw_full_auto_bubble(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "echo bubble-ok > bubble.txt"}),
        _text("已在全托管模式下完成写入。"),
    ]


FULL_AUTO_BUBBLE = lib.Scenario(
    "full_auto_bubble",
    "--full-auto 完全托管模式:启动 Bubble 通告 + permission_bubble 免阻塞自动批准",
    _run_full_auto_bubble,
    effort="low",
    defaults={},
    gateway_script=_gw_full_auto_bubble,
)


# ── steer_attachment_and_shutdown:attachment 包裹 + interaction_resolved + shutdown ──


def _run_steer_attachment_shutdown(cx: lib.Ctx) -> None:
    env = cx.env(env_extra={"ZHUYE_APPROVALS": "1"})
    s = cx.session(env)

    # 1) 提问应答同时触发 interaction_resolved 了结通知。
    ans = lib.on_question(lambda _m: [{"selected": [0]}])
    t1 = s.turn("请调用 ask_user_question 询问部署环境。", timeout=cx.timeout(), respond=[ans])
    resolved = [lib._msg(e) for e in s.events if lib.etype(e) == "interaction_resolved"]
    if "ask_user_question" in t1.tool_names or cx.gateway:
        cx.checks.add(
            "交互完成后发出 interaction_resolved 了结通知",
            bool(resolved),
            f"resolved={resolved[:1]}",
        )
    else:
        cx.checks.skip("交互完成后发出 interaction_resolved 了结通知", "真模型未调用提问工具")

    # 2) 在飞回合中途(bash 执行窗口内)投递 attachment 转向,由 pre_loop 以 <system-reminder> 包裹注入。
    note_text = "补充资料:接口超时上限为 30s"
    s.user_input("请先执行 `sleep 0.6`,再确认补充资料。")
    s.wait(lambda e: lib.etype(e) == "turn_started", cx.timeout(), what="turn_started")
    s.wait(lambda e: lib.etype(e) == "tool_call_begin", cx.timeout(), what="tool_call_begin")
    s.op({"type": "steer", "priority": "attachment", "items": [{"type": "text", "text": note_text}]})
    t2 = s.wait_turn_end(timeout=cx.timeout())
    seen = " ".join(lib.echo_user_texts(t2.text))
    rollout = env.rollout_text(s.session_id or "")
    if seen:
        wrapped = f"<system-reminder>{note_text}" in seen or f"<system-reminder>\n{note_text}" in seen
        cx.checks.add(
            "attachment 转向消息带 <system-reminder> 包裹进入请求",
            wrapped,
            f"wrapped={wrapped}, seen_tail={seen[-220:]}",
        )
    else:
        cx.checks.add(
            "attachment 转向消息写入会话记录",
            note_text in rollout,
            f"in_rollout={note_text in rollout}",
        )

    # 3) Op::Shutdown 优雅退出并返回 shutdown_complete。
    bye = s.shutdown(timeout=20.0)
    cx.checks.add("Op::Shutdown 返回 shutdown_complete 优雅退出", bye is not None, f"evt={bye}")


def _gw_steer_attachment_shutdown(params: dict) -> list[dict]:
    return [
        _tool("ask_user_question", {
            "questions": [{
                "header": "环境",
                "question": "部署到哪里?",
                "options": [
                    {"label": "预发", "description": "staging"},
                    {"label": "生产", "description": "prod"},
                ],
                "multi_select": False,
            }]
        }),
        _text("已记录选择。"),
        _tool("bash", {"command": "sleep 0.6"}),
        {"type": "request_echo"},
        _text("已确认补充资料。"),
    ]


STEER_ATTACHMENT_SHUTDOWN = lib.Scenario(
    "steer_attachment_and_shutdown",
    "交互收口:interaction_resolved 了结通知 + attachment 转向包裹 + Op::Shutdown 优雅退出",
    _run_steer_attachment_shutdown,
    effort="low",
    defaults={},
    gateway_script=_gw_steer_attachment_shutdown,
)
