"""plan 会话场景测试的共享编排设施(与 wire.py / gateway.py 同级的唯一命名模块)。

为什么单独成文件:plan 场景的编排有固定三件套,每个用例文件都离不开 ——

1. **agent 侧分镜脚本**:PlanWrite / ExitPlanMode / 工具调用 的有序序列。
   mock 脚本一行 = 一次模型调用,跨 turn 连续消耗;审批 / 打回 / 反馈都
   发生在「两行之间」,所以分镜 + 驱动器配合才能确定性编排多轮修订。
2. **用户侧审批驱动器**:看到 plan_ready / plan_request 后按剧本回
   plan_approval。**反馈必须先 steer 后 revise** —— revise 唤醒 waiter
   后引擎立刻回 pre_loop 收割 steer 队列,后发的反馈会错过本轮入口
   (协议里 Revise 不带文本,steer 是唯一反馈通道)。
3. **事件提取器**:plan_rejected / permission_mode_changed 等扇出事件
   可能晚于所在 submission 的 submission_closed 到达(A29 实测),必须
   轮询全量事件流而不是 collect 单条 submission。

引擎事实依据(写用例前已逐条核对源码):
- 修订循环在**同一 turn 内**:revise → 引擎把 ExitPlanMode 的工具输出
  改写为「留在 Plan 模式,按反馈修改后重新提交」→ 模型继续 → 再调
  ExitPlanMode → 新 plan_id → 新 plan_ready。批准 auto_mode→auto(默认档,
  accept_edits 已弃用),manual_approve→prompt。
- plan 事件两条通道:plan_request / plan_ready / plan_draft_updated 在
  turn 通道;plan_approved / plan_rejected / permission_mode_changed 走
  session 扇出(工具路径下携带 turn 的 sub id,op 路径携带对应 op 的
  sub id)。
- request_echo 回显引擎请求快照:`{"tools":[名单],"system":[块文本],
  "messages":[{"role","text"}]}` —— 回显即纯文本回复,回合随之收尾。
- A8b 的「补发审批」模式保留在驱动器里:慢管道下审批回执若在 turn
  通道积压瞬间被丢,turn 会未等审批落地就续跑;服务端幂等(查无
  waiter 安全丢弃),补发无害。
"""

from __future__ import annotations

import json
import time
from dataclasses import dataclass, field
from typing import Any, Callable

from wire import ServeSession

# plan 流程里涉及审批等待,单回合预算放宽(默认 30s 不够两三轮修订)。
PLAN_TURN_TIMEOUT = 60.0


# ── agent 侧分镜(每项 = 一次模型调用的回复) ────────────────────────────────


def plan_write(path: str, content: str) -> dict[str, Any]:
    """写 plan 草稿(工具路径;路径相对 .zhuye/plan/,必须 .md)。"""
    return {"type": "tool_call", "name": "PlanWrite", "args": {"path": path, "content": content}}


def exit_plan(markdown: str | None = None) -> dict[str, Any]:
    """提交 plan 请求审批(工具路径;阻塞 turn 直到 plan_approval)。

    markdown 参数已废弃但仍是最优先的内容来源(resolve_plan_markdown 链第一环)。
    """
    args: dict[str, Any] = {}
    if markdown is not None:
        args["markdown"] = markdown
    return {"type": "tool_call", "name": "ExitPlanMode", "args": args}


def enter_plan(task: str) -> dict[str, Any]:
    """请求进入 Plan 模式(工具路径;阻塞直到审批)。"""
    return {"type": "tool_call", "name": "EnterPlanMode", "args": {"task": task}}


def write_file(path: str, content: str) -> dict[str, Any]:
    return {"type": "tool_call", "name": "write", "args": {"path": path, "content": content}}


def tool(name: str, **args: Any) -> dict[str, Any]:
    return {"type": "tool_call", "name": name, "args": args}


def say(text: str) -> dict[str, Any]:
    return {"type": "text", "text": text}


def echo() -> dict[str, Any]:
    """回显引擎请求快照(纯文本回复,回合随之收尾;用 echo_json 解析)。"""
    return {"type": "request_echo"}


def script(*steps: dict[str, Any]) -> list[str]:
    """分镜 → mock_script 的 JSONL 行列表。"""
    return [json.dumps(step, ensure_ascii=False) for step in steps]


# ── 用户侧决策 ──────────────────────────────────────────────────────────────


@dataclass
class UserReply:
    """驱动器对一个 plan 审批请求的处置。"""

    action: str  # "approve" | "revise" | "interrupt"
    choice: str = "auto_mode"  # approve 时: auto_mode | manual_approve
    feedback: str | None = None  # revise 时先发的 steer 文本(可 None)
    priority: str = "attachment"  # steer 优先级: now(裸文本) | attachment(system-reminder 包裹)


APPROVE = UserReply("approve")
REVISE = UserReply("revise")


@dataclass
class Timeline:
    """plan 相关事件时间线:按到达顺序记录 (类型, plan_id)。"""

    entries: list[tuple[str, str]] = field(default_factory=list)

    def of(self, kind: str) -> list[str]:
        return [pid for kind_seen, pid in self.entries if kind_seen == kind]

    def __contains__(self, kind: str) -> bool:
        return any(kind_seen == kind for kind_seen, _ in self.entries)


def drive_plan_turn(
    session: ServeSession,
    items: list[dict[str, Any]],
    reply_for: Callable[[int, dict[str, Any]], UserReply] | UserReply | None = None,
    *,
    sub_id: str | None = None,
    extra_op: dict[str, Any] | None = None,
    thread_settings: dict[str, Any] | None = None,
    approve_tools: bool = False,
    timeout: float = PLAN_TURN_TIMEOUT,
) -> tuple[list[dict[str, Any]], Timeline]:
    """发一条 user_input turn 并扮演用户,直到该 turn 收尾。

    reply_for: 每次看到 plan_ready / plan_request 时取处置(下标从 0);
    传单个 UserReply 表示一律同处置;None 表示不响应(审批挂死,配合
    并发注入类用例手动处理)。
    extra_op: turn 在飞期间收到第一个 plan 审批请求时,先发这条 op
    (interrupt / set_permission_mode / compact / rewind 等并发注入),
    然后仍按 reply_for 处置(None 处置则挂起等待注入生效)。
    approve_tools: 自动批准工具类 approval_request(prompt 审批策略下
    的写类工具弹窗),与 plan 审批互不干扰。
    返回 (turn 事件流, plan 时间线)。
    """
    timeline = Timeline()
    sent_ready = 0
    injected = False

    def on_plan_msg(msg: dict[str, Any]) -> None:
        nonlocal sent_ready, injected
        kind = msg.get("type", "")
        if kind not in ("plan_ready", "plan_request"):
            return
        pid = str(msg.get("plan_id", ""))
        # 事件会经 turn 通道与 session 扇出双路送达同一 plan_ready(serve 只对
        # session_configured / shutdown_complete 去重)—— 按 (kind, pid) 去重,
        # 否则重复事件会把 reply_for 的序号计数推歪、重复发送审批。
        if (kind, pid) in timeline.entries:
            return
        timeline.entries.append((kind, pid))
        if not injected and extra_op is not None:
            injected = True
            session.send(extra_op)
            time.sleep(0.3)  # 给注入 op 一点处理时间,避免与审批回执竞态
        if reply_for is None:
            return
        reply = reply_for if isinstance(reply_for, UserReply) else reply_for(sent_ready, msg)
        sent_ready += 1
        if reply.action == "approve":
            session.send({"type": "plan_approval", "id": pid, "choice": reply.choice})
        elif reply.action == "revise":
            if reply.feedback is not None:
                session.send({"type": "steer", "priority": reply.priority,
                              "items": [{"type": "text", "text": reply.feedback}]})
            session.send({"type": "plan_approval", "id": pid, "choice": "revise"})
        elif reply.action == "interrupt":
            session.send({"type": "interrupt"})
        # 其余动作(如 "observe")只记录不响应。

    state: dict[str, Any] = {"approved_ids": set(), "reinforced": False}

    def on_event(ev: dict[str, Any]) -> None:
        msg = ev.get("msg", {})
        on_plan_msg(msg)
        kind = msg.get("type", "")
        # 扇出通道上的 plan_ready / plan_request(A22 实测 plan_approval 回执
        # 可走全局)同样计入时间线;去重由 plan_id 完成。
        if kind in ("plan_ready", "plan_request"):
            pid = str(msg.get("plan_id", ""))
            if (kind, pid) not in timeline.entries:
                timeline.entries.append((kind, pid))
        if kind in ("plan_approved", "permission_mode_changed", "plan_rejected"):
            pid = str(msg.get("plan_id", ""))
            timeline.entries.append((kind, pid))
        if kind == "approval_request" and approve_tools and msg.get("kind", {}).get("type") == "tool":
            session.send({"type": "tool_approval", "id": msg["request_id"],
                          "decision": "approve"})
        # A8b 的补发模式:批准后首个续跑事件时重发审批(服务端幂等丢弃)。
        if (kind in ("agent_message_delta", "token_count")
                and state["approved_ids"] and not state["reinforced"]):
            state["reinforced"] = True
            for pid in state["approved_ids"]:
                session.send({"type": "plan_approval", "id": pid, "choice": "auto_mode"})
        if kind == "plan_ready" and isinstance(reply_for, UserReply) and reply_for.action == "approve":
            state["approved_ids"].add(str(msg.get("plan_id", "")))
        if on_event_extra is not None:
            on_event_extra(ev)

    on_event_extra: Callable[[dict[str, Any]], None] | None = None
    if sub_id is None:
        op: dict[str, Any] = {"type": "user_input", "items": items}
        if thread_settings:
            op["thread_settings"] = thread_settings
        sub_id = session.send(op)
    events = session.collect(sub_id, timeout=timeout, on_event=on_event)
    return events, timeline


# ── 事件提取器 ──────────────────────────────────────────────────────────────


def wait_any(session: ServeSession, predicate: Callable[[dict[str, Any]], bool],
             timeout: float = 10.0) -> dict[str, Any]:
    """轮询全量事件流等一个满足条件的事件(解决扇出事件晚于
    submission_closed 的到达时序,见 A29)。"""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for ev in session.all_events():
            if predicate(ev):
                return ev
        time.sleep(0.05)
    raise AssertionError(f"{timeout}s 内未等到事件;已见="
                         f"{[e['msg'].get('type') for e in session.all_events()]}")


def poll_absent(session: ServeSession, predicate: Callable[[dict[str, Any]], bool],
                window: float = 1.0) -> None:
    """在一个时间窗内断言某事件**不**出现(用于「迟到回执被静默丢弃」类
    断言 —— 引擎在无 waiter 时只打日志,永不发事件,窗口法是安全的)。"""
    deadline = time.monotonic() + window
    while time.monotonic() < deadline:
        for ev in session.all_events():
            if predicate(ev):
                raise AssertionError(f"不应出现的事件出现了:{ev['msg']}")
        time.sleep(0.05)


def mode_changes(events: list[dict[str, Any]]) -> list[tuple[str, str]]:
    """权限模式切换轨迹 [(from, to)],按事件顺序。"""
    out: list[tuple[str, str]] = []
    for ev in events:
        msg = ev.get("msg", {})
        if msg.get("type") == "permission_mode_changed":
            out.append((msg.get("from", ""), msg.get("to", "")))
    return out


def echo_text(events: list[dict[str, Any]]) -> str:
    """回合内 request_echo 的回显文本(该回合不应有其它文本回复)。"""
    return "".join(ev["msg"].get("delta", "") for ev in events
                   if ev.get("msg", {}).get("type") == "agent_message_delta")


def echo_json(events: list[dict[str, Any]]) -> dict[str, Any]:
    """解析 request_echo 的回显 JSON。

    同回合内 echo 之前若有其它文本回复(如 check_stop 否决注入前的
    say 行),回显 JSON 前面会拼接非 JSON 前缀 —— 从最后一个 `{` 起
    逐后缀尝试解析,取最长可解析后缀。
    """
    text = echo_text(events)
    assert text.strip(), f"回显为空:{[e['msg'].get('type') for e in events]}"
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        starts = [i for i, ch in enumerate(text) if ch == "{"]
        for start in reversed(starts):
            try:
                return json.loads(text[start:])
            except json.JSONDecodeError:
                continue
        raise AssertionError(f"回显不是合法 JSON:{text[:200]!r}")


def single_terminal(events: list[dict[str, Any]], expect: str = "turn_complete") -> dict[str, Any]:
    """断言恰一个指定终态事件并返回它。"""
    terms = [ev for ev in events if ev.get("msg", {}).get("type") in ("turn_complete", "turn_aborted")]
    assert len(terms) == 1, f"终态应恰一个,实得 {[t['msg']['type'] for t in terms]}"
    assert terms[0]["msg"]["type"] == expect, f"终态应为 {expect}:{terms[0]['msg']}"
    return terms[0]
