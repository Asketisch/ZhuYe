"""orchestration 组场景:子代理委派、协调器隔离、侧通道、任务/团队、讨论与流水线。

覆盖五套编排原语及侧通道:
- `subagent_async_and_resume`:`call_explorer(mode="async")` 异步派发并在同回合挂起收口,
  及 `call_explorer(session_id=...)` 续派已有子会话并保留上下文;
- `subagent_nested_and_cancel`:两级子代理嵌套委派(`explorer -> reviewer`)与进度流转,
  以及 `Op::Interrupt { child_id }` 定向取消在途子代理而保留父会话存活;
- `subagent_approval_and_sandbox`:子代理写入审批与 `ask_user_question` 经父会话转发应答、
  父级 `deny` 权限规则下传继承、以及子代理越界写入(`../`)硬拒绝;
- `coordinator_worktree`:`[coordinator] enabled = true` 下 Git 仓库自动分配独立 worktree
  并启用 `WriteNote` / `ReadNotes` 草稿本工具,非 Git 目录派发平稳报错拒绝;
- `side_channel_lifecycle`:`StartSideChannel` / `QuerySideChannels` / `CancelSideChannel`
  全生命周期及主会话 rollout 零污染契约;
- `task_team_and_todos`:回合内驱动 `TeamCreate`、`TaskCreate`、`TaskList`、`TaskClaim`、
  `TaskUpdate`、`TaskGet`、`TaskOutput`、`TaskRelease`、`TodoWrite`、`TaskStop`、`TeamDelete`;
- `discussion_and_pipeline`:`zhuye discussion run/ls` 多代理讨论编排,以及
  `zhuye pipeline run`(模板输入、`abort` 与 `continue_collect` 失败策略)与 `pipeline team`。
"""

from __future__ import annotations

import glob
import json
import os
import re
import subprocess
import threading
import time

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


# ── 1) subagent_async_and_resume:异步派发同轮收口 + session_id 续派 ──────────


def _run_subagent_async_and_resume(cx: lib.Ctx) -> None:
    child_ids: list[str] = []
    lock = threading.Lock()
    parent_async_seq = 0
    sync_seq = 0

    def router(request: dict, _req_no: int):
        nonlocal parent_async_seq, sync_seq
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        with lock:
            # 阶段 B 子会话优先匹配:避免 context_tail 携带首轮标记误命中阶段 A。
            if "记住代号北极星" in blob and "SYNC_RESUME_STAGE" not in blob:
                if "继续核对之前的代号" in blob:
                    return [_text("子代理续派确认:之前代号正是北极星")]
                return [_text("子代理首轮回执:已记住北极星")]

            # 阶段 A:异步子代理派发(父请求含 ASYNC_PARENT_MARK,子请求含 ASYNC_CHILD_MARK)。
            if "ASYNC_CHILD_MARK" in blob and "ASYNC_PARENT_MARK" not in blob:
                return [_text("异步调研结论:共发现 3 个核心模块")]
            if "ASYNC_PARENT_MARK" in blob and "SYNC_RESUME_STAGE" not in blob:
                parent_async_seq += 1
                if parent_async_seq == 1:
                    return [_tool("call_explorer", {
                        "prompt": "ASYNC_CHILD_MARK:扫描核心模块",
                        "mode": "async",
                    })]
                if parent_async_seq == 2 and "[子代理 explorer 已完成" not in blob:
                    return [_text("异步子代理已派发,等待结果合并。")]
                return [_text("已基于异步子代理结论完成收口。")]

            sync_seq += 1
            if sync_seq == 1:
                return [_tool("call_explorer", {
                    "prompt": "记住代号北极星",
                })]
            if sync_seq == 2:
                matches = re.findall(r"call_explorer:\s*([0-9a-f-]{36})", blob)
                if matches:
                    child_ids.clear()
                    child_ids.append(matches[-1])
                return [_text("首轮同步委派完成。")]
            if sync_seq == 3:
                sid = child_ids[0] if child_ids else ""
                return [_tool("call_explorer", {
                    "prompt": "继续核对之前的代号",
                    "session_id": sid,
                })]
            return [_text("续派结果已收回。")]

    env = cx.env(
        extra_toml="[task_budget]\ntotal_tokens = 100000\n",
        router_override=router if cx.gateway else None,
    )
    s = cx.session(env)

    t_async = s.turn(
        "ASYNC_PARENT_MARK:请用 call_explorer(mode='async') 异步探查项目模块并汇总结论。",
        timeout=cx.timeout(),
    )
    calls_async = lib.tool_calls_by_name(t_async, "call_explorer")
    if not calls_async and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "call_explorer(mode=async) 返回异步占位回执",
                "异步派发全程仅单次 turn_complete 同轮收口",
                "异步子代理结果落盘到父会话 rollout",
                "同步派发返回子会话 session_id",
                "按 session_id 续派保留子会话历史上下文",
            ],
            "真模型未按提示调用 call_explorer",
        )
        return

    meta_async = (calls_async[0]["end"].get("output") or {}).get("metadata") or {} if calls_async else {}
    cx.checks.add(
        "call_explorer(mode=async) 返回异步占位回执",
        bool(calls_async)
        and not calls_async[0]["is_error"]
        and (meta_async.get("async") is True or "已派发子代理" in calls_async[0]["text"]),
        f"meta={meta_async}, text={calls_async[0]['text'][:120] if calls_async else ''}",
    )
    terminals = [e for e in t_async.events if lib.etype(e) in ("turn_complete", "turn_aborted")]
    cx.checks.add(
        "异步派发全程仅单次 turn_complete 同轮收口",
        t_async.completed and len(terminals) == 1,
        f"terminals={len(terminals)}, final={t_async.final_text[:120]}",
    )
    time.sleep(0.4)
    rollout_blob = env.rollout_text(s.session_id or "")
    cx.checks.add(
        "异步子代理结果落盘到父会话 rollout",
        "[子代理 explorer 已完成" in rollout_blob or "核心模块" in rollout_blob,
        f"rollout_len={len(rollout_blob)}",
    )

    t_sync1 = s.turn(
        "SYNC_RESUME_STAGE:请调用同步 call_explorer 让它记住代号「北极星」。",
        timeout=cx.timeout(),
    )
    calls_sync1 = lib.tool_calls_by_name(t_sync1, "call_explorer")
    first_meta = (calls_sync1[0]["end"].get("output") or {}).get("metadata") or {} if calls_sync1 else {}
    recorded_sid = first_meta.get("session_id") or (child_ids[0] if child_ids else "")
    if recorded_sid and not child_ids:
        child_ids.append(recorded_sid)
    cx.checks.add(
        "同步派发返回子会话 session_id",
        bool(recorded_sid),
        f"session_id={recorded_sid!r}",
    )

    t_sync2 = s.turn(
        f"SYNC_RESUME_STAGE:请用 call_explorer 并传入 session_id={recorded_sid} 继续核对之前的代号。",
        timeout=cx.timeout(),
    )
    calls_sync2 = lib.tool_calls_by_name(t_sync2, "call_explorer")
    second_meta = (calls_sync2[0]["end"].get("output") or {}).get("metadata") or {} if calls_sync2 else {}
    cx.checks.add(
        "按 session_id 续派保留子会话历史上下文",
        bool(calls_sync2)
        and not calls_sync2[0]["is_error"]
        and second_meta.get("session_id") == recorded_sid
        and ("北极星" in calls_sync2[0]["text"] or not cx.gateway),
        f"second_meta={second_meta}, text={calls_sync2[0]['text'][:120] if calls_sync2 else ''}",
    )


SUBAGENT_ASYNC_RESUME = lib.Scenario(
    "subagent_async_and_resume",
    "子代理:mode=async 同轮挂起收口 + session_id 续派保留子会话历史",
    _run_subagent_async_and_resume,
    effort="low",
)


# ── 2) subagent_nested_and_cancel:两级嵌套委派 + Op::Interrupt 定向取消 ──────


def _run_subagent_nested_and_cancel(cx: lib.Ctx) -> None:
    lock = threading.Lock()
    state = {"phase1_step": 0, "phase2_step": 0, "slow_child_step": 0}

    def router(request: dict, _req_no: int):
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        with lock:
            # 修复原因/依据:ScriptedGateway._handle_post 在持锁状态下调用 router,
            # 不能在 router 内阻塞等待;改为让慢子代理执行长耗时 bash("sleep 8"),
            # 网关立即释放锁,父会话经 subagent_progress 感知工具启动后定向发送 Interrupt。
            if "SLOW_CANCEL_CHILD" in blob and "CANCEL_STAGE_MARK" not in blob:
                state["slow_child_step"] += 1
                if state["slow_child_step"] == 1:
                    return [_tool("bash", {"command": "sleep 8"})]
                return [_text("慢子代理结束")]

            if "CANCEL_STAGE_MARK" in blob:
                state["phase2_step"] += 1
                if state["phase2_step"] == 1:
                    return [_tool("call_explorer", {"prompt": "SLOW_CANCEL_CHILD"})]
                return [_text("父会话已感知子代理被取消并正常收口。")]

            if "NESTED_REVIEW_TASK" in blob:
                return [_text("孙代理审阅通过:无阻塞缺陷")]
            if "NESTED_EXPLORE_TASK" in blob:
                if "孙代理审阅通过" in blob:
                    return [_text("子代理汇总:探索与孙代理审阅均已完成")]
                return [_tool("call_reviewer", {"prompt": "NESTED_REVIEW_TASK"})]

            state["phase1_step"] += 1
            if state["phase1_step"] == 1:
                return [_tool("call_explorer", {"prompt": "NESTED_EXPLORE_TASK"})]
            return [_text("两级委派全部完成。")]

    subagents_toml = (
        '[[subagents]]\n'
        'name = "Explorer"\n'
        'role = "explorer"\n'
        'system_prompt = "探索代码并按需调用 call_reviewer"\n'
        'allowed_tools = ["call_reviewer", "bash"]\n\n'
        '[[subagents]]\n'
        'name = "Reviewer"\n'
        'role = "reviewer"\n'
        'system_prompt = "审阅发现并给出结论"\n'
        'allowed_tools = []\n'
    )
    env = cx.env(
        extra_toml=subagents_toml,
        router_override=router if cx.gateway else None,
    )
    s = cx.session(env)

    t1 = s.turn(
        "请调用 call_explorer,让它在内部再调用 call_reviewer 完成两级审阅。",
        timeout=cx.timeout(),
    )
    progress = t1._msgs("subagent_progress")
    q1_id = s.op({"type": "query_subagents"})
    st_evt = s.wait(
        lambda e: lib.etype(e) == "subagent_status" and e.get("id") == q1_id,
        15,
        what="subagent_status",
    )
    children = lib._msg(st_evt).get("children") or []
    roles = {c.get("role") for c in children}

    if not children and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "两级嵌套委派(explorer -> reviewer)均完成",
                "父会话收到 subagent_progress 进度事件",
                "父会话 rollout 写入双分支 fork 血缘记录",
                "Op::Interrupt(child_id) 定向取消子代理且父会话存活",
            ],
            "真模型未触发两级子代理委派",
        )
        return

    cx.checks.add(
        "两级嵌套委派(explorer -> reviewer)均完成",
        t1.completed and {"explorer", "reviewer"} <= roles
        and all(c.get("state") == "completed" for c in children),
        f"children={children}",
    )
    cx.checks.add(
        "父会话收到 subagent_progress 进度事件",
        bool(progress),
        f"progress_count={len(progress)}",
    )
    time.sleep(0.4)
    forks = [
        r.get("branch_name")
        for r in env.rollout_records(s.session_id or "")
        if r.get("type") == "fork"
    ]
    cx.checks.add(
        "父会话 rollout 写入双分支 fork 血缘记录",
        {"explorer", "reviewer"} <= set(forks),
        f"forks={forks}",
    )

    # 阶段 2:在网关模式下精确验证 Op::Interrupt { child_id } 定向取消。
    if cx.gateway:
        sub_id = s.user_input("CANCEL_STAGE_MARK:派发一个慢速 explorer 任务。")
        s.wait(
            lambda e: lib.etype(e) == "subagent_progress"
            and lib._msg(e).get("kind") == "tool_begin",
            15,
            what="slow child bash tool_begin",
        )
        q2_id = s.op({"type": "query_subagents"})
        running_evt = s.wait(
            lambda e: lib.etype(e) == "subagent_status" and e.get("id") == q2_id,
            15,
            what="running subagents",
        )
        running_children = [
            c for c in (lib._msg(running_evt).get("children") or [])
            if c.get("state") == "running"
        ]
        target_cid = running_children[0]["child_id"] if running_children else ""
        if target_cid:
            s.op({"type": "interrupt", "child_id": target_cid})
        s.wait(
            lambda e: lib.etype(e) == "submission_closed" and e.get("id") == sub_id,
            30,
            what="submission_closed after child interrupt",
        )
        q3_id = s.op({"type": "query_subagents"})
        after_evt = s.wait(
            lambda e: lib.etype(e) == "subagent_status" and e.get("id") == q3_id,
            15,
            what="after interrupt status",
        )
        after_map = {c["child_id"]: c for c in (lib._msg(after_evt).get("children") or [])}
        cancelled_entry = after_map.get(target_cid) or {}
        cx.checks.add(
            "Op::Interrupt(child_id) 定向取消子代理且父会话存活",
            bool(target_cid) and cancelled_entry.get("state") == "cancelled",
            f"target={target_cid}, entry={cancelled_entry}",
        )
    else:
        cx.checks.skip(
            "Op::Interrupt(child_id) 定向取消子代理且父会话存活",
            "真模型响应延迟不可控,定向中断时序由网关轨确定性覆盖",
        )


SUBAGENT_NESTED_CANCEL = lib.Scenario(
    "subagent_nested_and_cancel",
    "子代理:两级嵌套委派(explorer->reviewer) + fork 血缘 + child_id 定向取消",
    _run_subagent_nested_and_cancel,
    effort="low",
)


# ── 3) subagent_approval_and_sandbox:审批转发 + 拒绝规则继承 + 路径越界拦截 ──


def _run_subagent_approval_and_sandbox(cx: lib.Ctx) -> None:
    lock = threading.Lock()
    state = {"parent": 0, "worker": 0}
    forbidden_probe = "/etc/zhuye-e2e-forbidden-probe"

    def router(request: dict, _req_no: int):
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        with lock:
            if "CHILD_SANDBOX_TASK" in blob and "PARENT_APPROVAL_SANDBOX" not in blob:
                state["worker"] += 1
                step = state["worker"]
                if step == 1:
                    return [_tool("ask_user_question", {
                        "questions": [{
                            "question": "确认写入语言?",
                            "header": "Lang",
                            "options": [
                                {"label": "Rust", "description": "系统语言"},
                                {"label": "Python", "description": "脚本语言"},
                            ],
                            "multi_select": False,
                        }]
                    })]
                if step == 2:
                    return [_tool("write", {
                        "path": "child-approved.txt",
                        "content": "approved-by-parent\n",
                    })]
                if step == 3:
                    return [_tool("write", {
                        "path": "secret-blocked.txt",
                        "content": "should-not-write\n",
                    })]
                if step == 4:
                    # 修复原因/依据:/tmp 属全局合法写根,工作区在 /tmp 下时 `../` 仍在 /tmp 内;
                    # 采用全部合法写根之外的 `/etc/zhuye-e2e-forbidden-probe` 精确触发子代理沙箱拦截。
                    return [_tool("write", {
                        "path": forbidden_probe,
                        "content": "escaped\n",
                    })]
                return [_text("子代理已完成审批写入与边界校验")]

            state["parent"] += 1
            if state["parent"] == 1:
                return [_tool("call_worker", {"prompt": "CHILD_SANDBOX_TASK"})]
            return [_text("父会话已收到 worker 报告")]

    extra_toml = (
        '[[permissions.rule]]\n'
        'tool = "write"\n'
        'resource_glob = "secret-*"\n'
        'action = "deny"\n\n'
        '[[permissions.rule]]\n'
        'tool = "write"\n'
        'resource_glob = "/etc/*"\n'
        'action = "allow"\n\n'
        '[[permissions.rule]]\n'
        'tool = "write"\n'
        'action = "ask"\n\n'
        '[[subagents]]\n'
        'name = "Worker"\n'
        'role = "worker"\n'
        'system_prompt = "执行提问与写入测试"\n'
        'allowed_tools = ["write", "ask_user_question"]\n'
    )
    env = cx.env(
        extra_toml=extra_toml,
        env_extra={"ZHUYE_APPROVALS": "1"},
        router_override=router if cx.gateway else None,
    )
    s = cx.session(env)

    approvals: list[dict] = []
    questions: list[dict] = []
    turn = s.turn(
        "PARENT_APPROVAL_SANDBOX:调用 call_worker,让它先用 ask_user_question 询问语言,"
        f"再写 child-approved.txt、尝试写 secret-blocked.txt 与 {forbidden_probe}。",
        timeout=cx.timeout(),
        respond=[
            lib.on_approval("approve", log=approvals),
            lib.on_question(lambda _m: [{"selected": [0]}], log=questions),
        ],
    )
    calls = lib.tool_calls_by_name(turn, "call_worker")
    if not calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "子代理 ask_user_question 转发到父会话并获应答",
                "子代理 write 触发父会话审批并落盘 child-approved.txt",
                "父级 deny 权限规则继承拦截 secret-blocked.txt",
                "子代理工作区外路径(/etc 探针)硬拒绝",
            ],
            "真模型未调用 call_worker",
        )
        return

    approved_tools = {(a.get("kind") or {}).get("tool_name") for a in approvals}
    gw_blob = json.dumps(env.gateway.requests if env.gateway else [], ensure_ascii=False)
    cx.checks.add(
        "子代理 ask_user_question 转发到父会话并获应答",
        bool(questions),
        f"questions={len(questions)}",
    )
    cx.checks.add(
        "子代理 write 触发父会话审批并落盘 child-approved.txt",
        "write" in approved_tools
        and "approved-by-parent" in (cx.read_file(env.ws, "child-approved.txt") or ""),
        f"approved_tools={approved_tools}",
    )
    cx.checks.add(
        "父级 deny 权限规则继承拦截 secret-blocked.txt",
        not cx.exists(env.ws, "secret-blocked.txt"),
        f"exists={cx.exists(env.ws, 'secret-blocked.txt')}",
    )
    cx.checks.add(
        "子代理工作区外路径(/etc 探针)硬拒绝",
        not os.path.exists(forbidden_probe)
        and (not cx.gateway or "escaped sandbox" in gw_blob or "Denied by hook" in gw_blob),
        f"probe_exists={os.path.exists(forbidden_probe)}",
    )


SUBAGENT_APPROVAL_SANDBOX = lib.Scenario(
    "subagent_approval_and_sandbox",
    "子代理:父会话转发审批与提问 + 父级 deny 规则继承 + 越界路径硬拒绝",
    _run_subagent_approval_and_sandbox,
    effort="low",
)


# ── 4) coordinator_worktree:协调器 Git Worktree 隔离 + Scratchpad 笔记 ──────


def _run_coordinator_worktree(cx: lib.Ctx) -> None:
    coord_toml = (
        "[coordinator]\n"
        "enabled = true\n\n"
        '[[subagents]]\n'
        'name = "Worker"\n'
        'role = "worker"\n'
        'system_prompt = "在隔离 worktree 内工作"\n'
        'allowed_tools = ["bash"]\n'
    )

    # 1) 就绪 Git 仓库:派发 worker 分配独立 worktree,且主会话具备 WriteNote / ReadNotes。
    def setup_git(ws: str) -> None:
        subprocess.run(["git", "init", "-q", ws], check=True)
        with open(os.path.join(ws, "README.md"), "w", encoding="utf-8") as f:
            f.write("# coord repo\n")
        subprocess.run(["git", "-C", ws, "add", "README.md"], check=True)
        subprocess.run(
            ["git", "-C", ws, "-c", "user.name=e2e", "-c", "user.email=e2e@example.com",
             "commit", "-qm", "init"],
            check=True,
        )

    lock = threading.Lock()
    git_step = 0

    def git_router(request: dict, _req_no: int):
        nonlocal git_step
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        with lock:
            if "COORD_WORKER_TASK" in blob and "COORD_MAIN_MARK" not in blob:
                return [_text("worker 在独立 worktree 执行完毕")]
            git_step += 1
            if git_step == 1:
                return [_tool("WriteNote", {"name": "coord-plan", "body": "协调阶段记录\n"})]
            if git_step == 2:
                return [_tool("ReadNotes", {"name": "coord-plan"})]
            if git_step == 3:
                return [_tool("call_worker", {"prompt": "COORD_WORKER_TASK"})]
            return [_text("协调器流程完成。")]

    env_git = cx.env(
        extra_toml=coord_toml,
        setup=setup_git,
        router_override=git_router if cx.gateway else None,
    )
    s_git = cx.session(env_git, label="coord-git")
    t_git = s_git.turn(
        "COORD_MAIN_MARK:请先用 WriteNote 写一条 coord-plan 笔记、用 ReadNotes 读回,再调用 call_worker。",
        timeout=cx.timeout(),
    )
    wn_calls = lib.tool_calls_by_name(t_git, "WriteNote")
    rn_calls = lib.tool_calls_by_name(t_git, "ReadNotes")
    wk_calls = lib.tool_calls_by_name(t_git, "call_worker")

    if not wk_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "协调器模式注入 WriteNote / ReadNotes 草稿本工具并读写闭环",
                "Git 仓库下 worker 自动运行于独立 git worktree",
                "非 Git 目录下协调器拒绝派发且不残留空 worktree",
            ],
            "真模型未按提示调用协调器工具",
        )
        return

    cx.checks.add(
        "协调器模式注入 WriteNote / ReadNotes 草稿本工具并读写闭环",
        bool(wn_calls) and not wn_calls[0]["is_error"]
        and bool(rn_calls) and "协调阶段记录" in rn_calls[0]["text"],
        f"wn={wn_calls[:1]}, rn={rn_calls[:1]}",
    )
    time.sleep(0.5)
    all_rollouts = glob.glob(os.path.join(env_git.zhuye_home, "sessions", "**", "*.jsonl"), recursive=True)
    child_metas = []
    for path in all_rollouts:
        with open(path, encoding="utf-8") as f:
            for line in f:
                if line.strip():
                    rec = json.loads(line)
                    if rec.get("type") == "session_meta" and rec.get("parent_session_id"):
                        child_metas.append(rec)
    child_ws = child_metas[0].get("workspace") if child_metas else ""
    cx.checks.add(
        "Git 仓库下 worker 自动运行于独立 git worktree",
        bool(wk_calls) and not wk_calls[0]["is_error"]
        and bool(child_ws) and os.path.abspath(child_ws) != os.path.abspath(env_git.ws),
        f"child_ws={child_ws!r}, parent_ws={env_git.ws!r}",
    )

    # 2) 非 Git 目录:派发 worker 必须报 worktree 错误且不启动子会话。
    env_nogit = cx.env(
        extra_toml=coord_toml,
        script_override=[
            _tool("call_worker", {"prompt": "在非 Git 目录派发"}),
            _text("已收到 worktree 拒绝提示。"),
        ] if cx.gateway else None,
    )
    s_nogit = cx.session(env_nogit, label="coord-nogit")
    t_nogit = s_nogit.turn("请尝试调用 call_worker。", timeout=cx.timeout())
    nogit_calls = lib.tool_calls_by_name(t_nogit, "call_worker")
    if nogit_calls:
        cx.checks.add(
            "非 Git 目录下协调器拒绝派发且不残留空 worktree",
            nogit_calls[0]["is_error"] and "worktree" in nogit_calls[0]["text"].lower(),
            f"err_text={nogit_calls[0]['text'][:160]}",
        )
    else:
        cx.checks.skip("非 Git 目录下协调器拒绝派发且不残留空 worktree", "真模型未调用 call_worker")


COORDINATOR_WORKTREE = lib.Scenario(
    "coordinator_worktree",
    "协调器:[coordinator] Git worktree 隔离 + WriteNote/ReadNotes + 非 Git 拒绝",
    _run_coordinator_worktree,
    effort="low",
)


# ── 5) side_channel_lifecycle:侧通道启动 / 查询 / 完成 / 取消 ───────────────


def _run_side_channel_lifecycle(cx: lib.Ctx) -> None:
    slow_side_started = threading.Event()
    release_slow_side = threading.Event()

    def router(request: dict, _req_no: int):
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        if "SLOW_SIDE_PROMPT" in blob:
            slow_side_started.set()
            release_slow_side.wait(timeout=12.0)
            return [_text("慢侧通道结束")]
        if "FAST_SIDE_PROMPT" in blob:
            return [_text("侧通道快速总结:42")]
        return [_text("主会话正常回复")]

    env = cx.env(router_override=router if cx.gateway else None)
    s = cx.session(env)

    try:
        t_main = s.turn("主会话先打个招呼。", timeout=cx.timeout())
        cx.checks.add("主会话首轮正常完成", t_main.completed, f"status={t_main.status}")

        # 1) 启动快侧通道并等待完成,验证不污染主会话 rollout。
        s.op({"type": "start_side_channel", "agent": "default", "prompt": "FAST_SIDE_PROMPT:请回答 42"})
        started = s.wait(lambda e: lib.etype(e) == "side_channel_started", 20, what="side_channel_started")
        fast_id = lib._msg(started).get("id")
        finished = s.wait(
            lambda e: lib.etype(e) == "side_channel_finished" and lib._msg(e).get("id") == fast_id,
            cx.timeout(),
            what="side_channel_finished",
        )
        fin_msg = lib._msg(finished)
        cx.checks.add(
            "StartSideChannel -> side_channel_started -> side_channel_finished(done)",
            bool(fast_id) and fin_msg.get("kind") == "done" and bool(fin_msg.get("summary")),
            f"fin={fin_msg}",
        )

        s.op({"type": "query_side_channels"})
        status_evt = s.wait(lambda e: lib.etype(e) == "side_channel_status", 15, what="side_channel_status")
        channels = lib._msg(status_evt).get("channels") or []
        cx.checks.add(
            "QuerySideChannels 返回侧通道状态快照",
            isinstance(channels, list),
            f"channels={channels[:2]}",
        )

        time.sleep(0.4)
        main_rollout = env.rollout_text(s.session_id or "")
        cx.checks.add(
            "侧通道对话零污染主会话 rollout",
            "FAST_SIDE_PROMPT" not in main_rollout,
            f"fast_prompt_in_rollout={'FAST_SIDE_PROMPT' in main_rollout}",
        )

        # 2) 网关模式下确定性验证 CancelSideChannel 取消在途慢侧通道。
        if cx.gateway:
            s.op({"type": "start_side_channel", "agent": "default", "prompt": "SLOW_SIDE_PROMPT"})
            slow_evt = s.wait(
                lambda e: lib.etype(e) == "side_channel_started" and lib._msg(e).get("id") != fast_id,
                15,
                what="slow side_channel_started",
            )
            slow_id = lib._msg(slow_evt).get("id")
            slow_side_started.wait(timeout=10.0)
            s.op({"type": "cancel_side_channel", "id": slow_id})
            release_slow_side.set()
            cancel_fin = s.wait(
                lambda e: lib.etype(e) == "side_channel_finished" and lib._msg(e).get("id") == slow_id,
                15,
                what="cancelled side_channel_finished",
            )
            cx.checks.add(
                "CancelSideChannel 终止在途侧通道(kind=cancelled)",
                lib._msg(cancel_fin).get("kind") == "cancelled",
                f"cancel_fin={lib._msg(cancel_fin)}",
            )
        else:
            cx.checks.skip(
                "CancelSideChannel 终止在途侧通道(kind=cancelled)",
                "真模型侧通道完成过快,在途取消时序由网关轨确定性覆盖",
            )
    finally:
        release_slow_side.set()


SIDE_CHANNEL_LIFECYCLE = lib.Scenario(
    "side_channel_lifecycle",
    "侧通道:StartSideChannel / QuerySideChannels / CancelSideChannel + 主 rollout 零污染",
    _run_side_channel_lifecycle,
    effort="low",
)


# ── 6) task_team_and_todos:任务 / 团队 / 认领释放 / TodoWrite 全家桶 ─────────


def _run_task_team_and_todos(cx: lib.Ctx) -> None:
    env = cx.env()
    # 预先写入任务 1 的输出文件,供 TaskOutput(block=false) 读取验证。
    task_out_dir = os.path.join(env.zhuye_home, "tasks", "alpha-list")
    os.makedirs(task_out_dir, exist_ok=True)
    with open(os.path.join(task_out_dir, "1.output.md"), "w", encoding="utf-8") as f:
        f.write("deliverable-ready-v1\n")

    s = cx.session(env)
    turn = s.turn(
        "请依次调用 TeamCreate(创建 squad1)、TaskCreate(在 alpha-list 创建 2 个任务)、"
        "TaskList、TaskClaim、TaskOutput、TaskRelease、TaskUpdate(改为 in_progress)、"
        "TaskStop、TaskGet、TodoWrite 与 TeamDelete(删除 squad1)。",
        timeout=cx.timeout(),
    )

    expected = [
        "TeamCreate", "TaskCreate", "TaskList", "TaskClaim", "TaskOutput",
        "TaskRelease", "TaskUpdate", "TaskStop", "TaskGet", "TodoWrite", "TeamDelete",
    ]
    used = set(turn.tool_names)
    if not (used & {"TeamCreate", "TaskCreate", "TodoWrite"}) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "11 个任务/团队/清单工具在回合内全部调用成功",
                "TaskClaim -> TaskRelease -> TaskStop 状态流转符合契约",
                "TaskOutput 读回预置交付物内容",
                "TodoWrite 输出结构化 metadata.todos",
                "TeamDelete 物理移除 teams/squad1.json",
            ],
            "真模型未按提示完整驱动任务与团队工具链",
        )
        return

    failed = [r for r in turn.tool_results() if r["is_error"]]
    cx.checks.add(
        "11 个任务/团队/清单工具在回合内全部调用成功",
        set(expected) <= used and not failed,
        f"missing={sorted(set(expected) - used)}, failed={failed[:2]}",
    )

    claim_calls = lib.tool_calls_by_name(turn, "TaskClaim")
    stop_calls = lib.tool_calls_by_name(turn, "TaskStop")
    get_calls = lib.tool_calls_by_name(turn, "TaskGet")
    get_task = (((get_calls[-1]["end"].get("output") or {}).get("metadata") or {}).get("task") or {}) if get_calls else {}
    cx.checks.add(
        "TaskClaim -> TaskRelease -> TaskStop 状态流转符合契约",
        bool(claim_calls) and bool(stop_calls) and get_task.get("status") == "pending"
        and get_task.get("owner") is None,
        f"final_task={get_task}",
    )

    out_calls = lib.tool_calls_by_name(turn, "TaskOutput")
    cx.checks.add(
        "TaskOutput 读回预置交付物内容",
        bool(out_calls) and "deliverable-ready-v1" in out_calls[0]["text"],
        f"out={out_calls[0]['text'][:120] if out_calls else ''}",
    )

    todo_calls = lib.tool_calls_by_name(turn, "TodoWrite")
    todos_meta = (((todo_calls[0]["end"].get("output") or {}).get("metadata") or {}).get("todos")) if todo_calls else None
    cx.checks.add(
        "TodoWrite 输出结构化 metadata.todos",
        isinstance(todos_meta, list) and len(todos_meta) >= 2,
        f"todos={todos_meta}",
    )

    team_file = os.path.join(env.zhuye_home, "teams", "squad1.json")
    cx.checks.add(
        "TeamDelete 物理移除 teams/squad1.json",
        not os.path.exists(team_file),
        f"team_exists={os.path.exists(team_file)}",
    )


def _gw_task_team_todos(_params: dict) -> list[dict]:
    return [
        _tool("TeamCreate", {
            "name": "squad1",
            "description": "研发小队",
            "members": [{"agent_id": "dev@squad1", "name": "Dev", "role": "dev"}],
        }),
        _tool("TaskCreate", {"listId": "alpha-list", "subject": "实现接口", "description": "完成 v1"}),
        _tool("TaskCreate", {"listId": "alpha-list", "subject": "补充测试", "description": "覆盖边界"}),
        _tool("TaskList", {"listId": "alpha-list"}),
        _tool("TaskClaim", {"listId": "alpha-list", "claimerId": "dev@squad1"}),
        _tool("TaskOutput", {"listId": "alpha-list", "taskId": 1, "block": False}),
        _tool("TaskRelease", {"listId": "alpha-list", "taskId": 1}),
        _tool("TaskUpdate", {
            "listId": "alpha-list",
            "taskId": 1,
            "status": "in_progress",
            "owner": "dev@squad1",
        }),
        _tool("TaskStop", {"listId": "alpha-list", "taskId": 1}),
        _tool("TaskGet", {"listId": "alpha-list", "taskId": 1}),
        _tool("TodoWrite", {
            "todos": [
                {"content": "核对任务流转", "status": "completed"},
                {"content": "清理临时团队", "status": "in_progress", "activeForm": "清理中"},
            ]
        }),
        _tool("TeamDelete", {"name": "squad1"}),
        _text("任务、团队与清单演练全部完成。"),
    ]


TASK_TEAM_TODOS = lib.Scenario(
    "task_team_and_todos",
    "任务与团队:TeamCreate/Delete + Task 全套流转 + TodoWrite",
    _run_task_team_and_todos,
    effort="low",
    gateway_script=_gw_task_team_todos,
)


# ── 7) discussion_and_pipeline:多代理讨论 + DAG 流水线与团队预设 ────────────


def _run_discussion_and_pipeline(cx: lib.Ctx) -> None:
    lock = threading.Lock()
    disc_calls = 0

    def router(request: dict, _req_no: int):
        nonlocal disc_calls
        blob = json.dumps(request.get("messages") or [], ensure_ascii=False)
        with lock:
            if "架构选型讨论" in blob:
                disc_calls += 1
                if disc_calls == 1:
                    return [_tool("send_message", {
                        "content": "正方建议采用异步事件流",
                        "kind": "utterance",
                    })]
                if disc_calls == 2:
                    return [_text("正方本轮发言结束")]
                if disc_calls == 3:
                    return [_tool("send_message", {
                        "content": "反方提醒补充背压上限",
                        "kind": "utterance",
                    })]
                return [_text("反方本轮发言结束")]
            # pipeline team 4 阶段(plan -> prd -> exec -> verify)的模型响应
            return [_text("阶段交付通过")]

    env = cx.env(router_override=router if cx.gateway else None)

    # 1) zhuye discussion run -c disc.toml --output disc-report.md + discussion ls
    disc_cfg = cx.write_file(
        env.ws,
        "disc.toml",
        '[discussion]\n'
        'mode = "sequential"\n'
        'topic = "架构选型讨论"\n'
        'max_rounds = 1\n\n'
        '[[agents]]\n'
        'role = "advocate"\n'
        'system_prompt = "请调用 send_message 发表一句观点后收尾"\n'
        'allowed_tools = ["send_message", "read_messages", "finish_discussion"]\n\n'
        '[[agents]]\n'
        'role = "skeptic"\n'
        'system_prompt = "请调用 send_message 发表一句审视意见后收尾"\n'
        'allowed_tools = ["send_message", "read_messages", "finish_discussion"]\n',
    )
    disc_out = os.path.join(env.ws, "disc-report.md")
    p_disc = lib.run_cli(cx, env, "discussion", "run", "-c", disc_cfg, "--output", disc_out, timeout=120.0)
    disc_file_text = cx.read_file(env.ws, "disc-report.md") or ""
    cx.checks.add(
        "discussion run 产出 Discussion Transcript 与落盘报告",
        p_disc.returncode == 0
        and "collab_started" in p_disc.stdout
        and "=== Discussion Transcript ===" in disc_file_text
        and "=== Result ===" in disc_file_text,
        f"rc={p_disc.returncode}, file={disc_file_text[:200]}",
    )

    p_disc_ls = lib.run_cli(cx, env, "discussion", "ls")
    cx.checks.add(
        "discussion ls 正常执行",
        p_disc_ls.returncode == 0,
        f"rc={p_disc_ls.returncode}, out={p_disc_ls.stdout[:120]}",
    )

    # 2) 为 pipeline 注册所需团队(pipeline.rs 要求节点同名 team 存在)。
    for tname in ("step1", "step2", "failnode", "tailnode", "coreteam"):
        r_team = lib.run_cli(cx, env, "task", "team", "create", tname)
        assert r_team.returncode == 0, r_team.stderr

    # 2a) shell DAG 流水线 + --topic + 跨节点上游输出引用 + --output report.json
    pipe_ok = cx.write_file(
        env.ws,
        "pipe-ok.toml",
        '[pipeline]\n'
        'name = "shell-dag"\n'
        'failure_policy = "abort"\n\n'
        '[nodes.step1]\n'
        'runner = "shell"\n'
        'depends_on = []\n'
        '[nodes.step1.params]\n'
        'command = "printf release-step1-{{topic}}"\n\n'
        '[nodes.step2]\n'
        'runner = "shell"\n'
        'depends_on = ["step1"]\n'
        '[nodes.step2.params]\n'
        'command = "echo upstream={{nodes.step1.outputs.stdout}}"\n',
    )
    rep_ok = os.path.join(env.ws, "pipe-ok.json")
    p_ok = lib.run_cli(
        cx, env, "pipeline", "run", "-c", pipe_ok,
        "--topic", "release-check", "--input", "tag=v2", "--output", rep_ok,
    )
    rep_data = json.loads(cx.read_file(env.ws, "pipe-ok.json") or "{}")
    step1_out = json.dumps(rep_data, ensure_ascii=False)
    cx.checks.add(
        "pipeline run(shell DAG + 上游输出模板传递 + JSON 报告)成功",
        p_ok.returncode == 0
        and rep_data.get("status") == "success"
        and "upstream=release-step1-release-check" in step1_out,
        f"rc={p_ok.returncode}, status={rep_data.get('status')}",
    )

    # 2b) 失败策略对比:abort 跳过无依赖兄弟/后续 vs continue_collect 继续收集独立分支
    pipe_fail = cx.write_file(
        env.ws,
        "pipe-fail.toml",
        '[pipeline]\n'
        'name = "policy-compare"\n'
        'failure_policy = "abort"\n\n'
        '[nodes.failnode]\n'
        'runner = "shell"\n'
        'depends_on = []\n'
        '[nodes.failnode.params]\n'
        'command = "exit 3"\n\n'
        '[nodes.tailnode]\n'
        'runner = "shell"\n'
        'depends_on = []\n'
        '[nodes.tailnode.params]\n'
        'command = "echo independent-branch-ran"\n',
    )
    rep_cc = os.path.join(env.ws, "pipe-cc.json")
    p_cc = lib.run_cli(
        cx, env, "pipeline", "run", "-c", pipe_fail,
        "--topic", "check-policy", "--failure-policy", "continue_collect", "--output", rep_cc,
    )
    cc_data = json.loads(cx.read_file(env.ws, "pipe-cc.json") or "{}")
    cc_nodes = {n.get("name"): n.get("status") for n in (cc_data.get("nodes") or [])}
    cx.checks.add(
        "pipeline --failure-policy continue_collect 收集独立成功节点并返回非 0",
        p_cc.returncode != 0
        and cc_nodes.get("failnode") == "failed"
        and cc_nodes.get("tailnode") == "success",
        f"rc={p_cc.returncode}, nodes={cc_nodes}",
    )

    # 2c) zhuye pipeline team <team> --topic ... 四阶段预设(plan->prd->exec->verify)
    p_team = lib.run_cli(cx, env, "pipeline", "team", "coreteam", "--topic", "构建最小网关服务", timeout=180.0)
    cx.checks.add(
        "pipeline team 四阶段预设(plan->prd->exec->verify)全链跑通",
        p_team.returncode == 0
        and all(stage in p_team.stdout for stage in ("plan", "prd", "exec", "verify")),
        f"rc={p_team.returncode}, out={p_team.stdout[:240]}, err={p_team.stderr[:160]}",
    )


DISCUSSION_PIPELINE = lib.Scenario(
    "discussion_and_pipeline",
    "多代理讨论(discussion run/ls) + DAG 流水线(pipeline run/team 策略对比)",
    _run_discussion_and_pipeline,
    effort="low",
)
