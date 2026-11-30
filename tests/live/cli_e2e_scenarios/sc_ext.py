"""ext 组场景:扩展能力(子代理 / 后台任务 / 远程工具 / 管理面 Op)。

引擎事实(与 zhuye-subagent / zhuye-tools / zhuye-exec 对齐):

- 子代理:LLM 侧工具名是 `call_<role>`(如 `call_explorer`);子代理跑
  在独立会话里(自己的模型调用 —— 会消耗 mock 脚本行!),进度经
  `subagent_progress` {child_id, role, kind: message|tool_begin|tool_end,
  text, call_id?} 汇报;`Op::QuerySubagents` 回 `subagent_status`
  {children:[{child_id, role, state: running|completed|failed|cancelled,
  iteration, total_tokens, ...}]};
- 子代理 spec 来源优先级:config `[[subagents]]` > 工作区
  `.zhuye/subagents/*.md` > `$ZHUYE_HOME/subagents/*.md` > 内置
  `explorer`(zhuye-exec/src/bootstrap.rs)。文件式 spec 的 frontmatter
  必带 `name` + `role`(正文是 system_prompt 兜底);同步结果的
  `tool_call_end` metadata 带 {subagent_role, session_id, activeWorkers},
  子会话 rollout 的 session_meta 带 `parent_session_id`,父 rollout 落
  `fork` {branch_name: <role>, child_session_id} 记录;
- 后台任务:bash 工具带 `run_in_background = true` → 返回
  {"background":true, task_id} 与文本「[background task {id} started]」;
  完成后**没有**专门的 wire 事件 —— 结果被拼成文本项
  「[background task {id} ({kind}) completed]\\n{result}」注入**下一轮**
  UserInput;查询用 `background_status` 工具;
- 远程工具:`Op::RegisterTools` 在 serve 的 stdin 循环本地处理(不进
  core),模型调用时 core 发 `tool_execution_request`
  {call_id, tool, args},客户端用 `Op::ToolExecutionResponse`
  {call_id, output} 回执;名字与既有工具撞车 → `tool_name_conflict`
  错误事件;
- 管理面 Op(不开回合,各自回一条事件):
  `Op::QuerySubagents` → subagent_status;`Op::QueryGuardStats` →
  guard_stats;`Op::PromptCommand{action:"list"}` → prompt_list;
  `Op::RescanExtensions` → extensions_rescanned;
  `Op::SetPermissionMode{mode}` / `Op::CyclePermissionMode` →
  permission_mode_changed。
"""

from __future__ import annotations

import glob
import json
import os
import time

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


# ── subagent:子代理派生 ────────────────────────────────────────────────────


def _run_subagent(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)
    turn = s.turn("请用 call_explorer 工具让 explorer 帮我找出关键文件。",
                  timeout=cx.timeout())

    if "call_explorer" not in turn.tool_names:
        lib.skip_all(cx, ["call_explorer 工具被调用", "收到 subagent_progress 事件",
                          "进度事件带 child_id / role", "子代理调用未被判错",
                          "subagent_status 回(child 列表)"],
                     "模型未按提示调用 call_explorer(真模型自由发挥)")
        return
    cx.checks.add("call_explorer 工具被调用", "call_explorer" in turn.tool_names,
                  f"工具序列={turn.tool_names}")
    progress = [lib._msg(e) for e in turn.events if lib.etype(e) == "subagent_progress"]
    cx.checks.add("收到 subagent_progress 事件", bool(progress),
                  f"事件数={len(progress)},首个={json.dumps(progress[0], ensure_ascii=False)[:160] if progress else None}")
    if progress:
        cx.checks.add("进度事件带 child_id / role",
                      bool(progress[0].get("child_id")) and bool(progress[0].get("role")),
                      f"child_id={progress[0].get('child_id')},role={progress[0].get('role')}")
    failed = [r for r in turn.tool_results() if r["is_error"]]
    cx.checks.add("子代理调用未被判错", not failed,
                  f"失败={[(r['call_id'], r['text'][:160]) for r in failed]}")

    # 状态查询:Op::QuerySubagents → subagent_status
    s.op({"type": "query_subagents"})
    evt = s.wait(lambda e: lib.etype(e) == "subagent_status", 30, what="subagent_status")
    m = lib._msg(evt)
    children = m.get("children") or []
    cx.checks.add("subagent_status 回(child 列表)",
                  isinstance(children, list), f"children={json.dumps(children, ensure_ascii=False)[:200]}")


def _mock_subagent(params: dict) -> list[dict]:
    return [
        _tool("call_explorer", {"prompt": "找出关键文件"}),
        _text("子代理:找到 src/main.rs。"),   # 子代理自己的模型回复
        _text("子代理已完成。"),
    ]


SUBAGENT = lib.Scenario(
    "subagent",
    "子代理:派生 call_explorer,回报 subagent_progress 与状态快照",
    _run_subagent,
    effort="low",
    defaults={},
    gateway_script=_mock_subagent,
)


# ── subagent_spec_file:文件式 spec(.zhuye/subagents/*.md)─────────────────


def _setup_scout(ws: str) -> None:
    subagents = os.path.join(ws, ".zhuye", "subagents")
    os.makedirs(subagents, exist_ok=True)
    with open(os.path.join(subagents, "scout.md"), "w", encoding="utf-8") as f:
        f.write(
            "---\n"
            "name: scout\n"
            "role: scout\n"
            "description: 侦察兵\n"
            "---\n"
            "你是一名侦察兵,回答以「侦察完成:」开头。\n"
        )


def _run_subagent_spec(cx: lib.Ctx) -> None:
    env = cx.env(setup=_setup_scout)
    s = cx.session(env)
    turn = s.turn("请用 call_scout 工具侦察关键文件。", timeout=cx.timeout())

    if "call_scout" not in turn.tool_names:
        lib.skip_all(cx, ["文件式 spec 注册出 call_scout 工具并被调用",
                          "子代理结果回到 tool_call_end(text + metadata)",
                          "子会话 rollout 带 parent_session_id",
                          "父 rollout 落 fork 记录(branch_name)",
                          "回合正常收尾"],
                     "模型未按提示调用 call_scout(真模型自由发挥)")
        return
    cx.checks.add("文件式 spec 注册出 call_scout 工具并被调用",
                  "call_scout" in turn.tool_names, f"工具序列={turn.tool_names}")

    calls = lib.tool_calls_by_name(turn, "call_scout")
    call = calls[0] if calls else None
    end = (call or {}).get("end")
    output_text = (call or {}).get("text") or ""
    metadata = (end or {}).get("output", {}).get("metadata") or {}
    cx.checks.add("子代理结果回到 tool_call_end(text + metadata)",
                  call is not None and not call["is_error"]
                  and "侦察完成" in output_text
                  and metadata.get("subagent_role") == "scout"
                  and bool(metadata.get("session_id")),
                  f"end={json.dumps(end, ensure_ascii=False)[:220]}")

    # 子会话 rollout:独立 JSONL,session_meta.parent_session_id 指向父会话。
    child_meta = None
    for path in glob.glob(os.path.join(env.zhuye_home, "sessions", "**", "*.jsonl"),
                          recursive=True):
        try:
            with open(path, encoding="utf-8") as f:
                first_line = f.readline().strip()
            record = json.loads(first_line) if first_line else {}
        except (OSError, json.JSONDecodeError):
            continue
        if (record.get("type") == "session_meta"
                and record.get("parent_session_id")
                and record.get("session_id") != s.session_id):
            child_meta = record
            break
    cx.checks.add("子会话 rollout 带 parent_session_id",
                  child_meta is not None and str(child_meta.get("parent_session_id")) == str(s.session_id),
                  f"child_meta={json.dumps(child_meta, ensure_ascii=False)[:160]}")

    # 父 rollout:fork 记录(branch_name = role,child_session_id 关联)。
    forks = [r for r in env.rollout_records(s.session_id or "")
             if r.get("type") == "fork"]
    cx.checks.add("父 rollout 落 fork 记录(branch_name)",
                  any(r.get("branch_name") == "scout" and r.get("child_session_id")
                      for r in forks),
                  f"forks={json.dumps(forks, ensure_ascii=False)[:200]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_subagent_spec(params: dict) -> list[dict]:
    return [
        _tool("call_scout", {"prompt": "侦察关键文件"}),
        _text("侦察完成:src/main.rs 是关键文件。"),   # 子代理自己的模型回复
        _text("侦察兵已归队。"),
    ]


SUBAGENT_SPEC = lib.Scenario(
    "subagent_spec_file",
    "子代理:文件式 spec(.zhuye/subagents/*.md)→ 结果回流 + 父子 rollout 关联",
    _run_subagent_spec,
    effort="low",
    defaults={},
    gateway_script=_mock_subagent_spec,
)


# ── background:后台 bash 任务 ──────────────────────────────────────────────


def _run_background(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)
    first = s.turn("在后台跑一条命令,然后收尾。", timeout=cx.timeout())

    results = [r for r in first.tool_results() if "background task" in r["text"]]
    if not results:
        # 本轮没有后台任务可观察:模型可能改用前台 bash、或直接查
        # background_status。协议面没暴露问题,确定性口径由 mock 自检覆盖。
        lib.skip_all(cx, ["bash 以 run_in_background 启动(回执含后台任务 id)",
                          "后台任务结果注入到下一轮上下文"],
                     "本轮没有产生后台任务(模型未用 run_in_background,真模型自由发挥)")
        return
    cx.checks.add("bash 以 run_in_background 启动(回执含后台任务 id)",
                  bool(results), f"回执={[r['text'][:120] for r in results]}")

    # 后台结果在**下一轮** UserInput 的回合边界注入(drain_completed),
    # 等后台任务真正跑完再发下一条输入。
    time.sleep(2.0)
    second = s.turn("刚才后台任务的结果是什么?", timeout=cx.timeout())
    # 注入项作为本轮用户消息落进 rollout —— 真模型不回显请求,rollout 是
    # 可靠观测口;mock 自检另有 request_echo 佐证。
    rollout = env.rollout_text(s.session_id or "")
    seen = " ".join(lib.echo_user_texts(lib.echo_text(second)))
    cx.checks.add(
        "后台任务结果注入到下一轮上下文",
        ("background task" in rollout and "completed" in rollout) or "background task" in seen,
        f"rollout 含注入项={'background task' in rollout},"
        f"模型看到的 user 文本={seen[:200]}",
    )


def _mock_background(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "echo background-done > bg.txt",
                       "run_in_background": True}),
        _text("后台任务已启动。"),
        {"type": "request_echo"},
        _text("后台结果是 background-done。"),
    ]


BACKGROUND = lib.Scenario(
    "background",
    "后台任务:bash run_in_background,结果注入下一轮上下文",
    _run_background,
    effort="low",
    defaults={},
    gateway_script=_mock_background,
)


# ── remote_tool:客户端注册的远程工具 ───────────────────────────────────────


def _run_remote_tool(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    s.op({"type": "register_tools", "tools": [{
        "name": "echo_tool",
        "description": "回显传入的文本(由客户端实现)",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]})

    requests: list[dict] = []
    responder = lib.on_remote_tool("远程工具回显:OK", log=requests)
    turn = s.turn("请调用 echo_tool 工具,把 hello 传过去。", timeout=cx.timeout(),
                  respond=[responder])

    if not requests and "echo_tool" not in turn.tool_names:
        lib.skip_all(cx, ["收到 tool_execution_request", "请求带 call_id / tool / args",
                          "远程工具回执后调用成功"],
                     "模型未按提示调用远程工具 echo_tool(真模型自由发挥)")
        return
    cx.checks.add("收到 tool_execution_request", bool(requests),
                  f"请求数={len(requests)}")
    if requests:
        cx.checks.add("请求带 call_id / tool / args",
                      bool(requests[0].get("call_id")) and bool(requests[0].get("tool")),
                      f"请求={json.dumps(requests[0], ensure_ascii=False)[:200]}")
    failed = [r for r in turn.tool_results() if r["is_error"]]
    cx.checks.add("远程工具回执后调用成功", not failed,
                  f"失败={[(r['call_id'], r['text'][:120]) for r in failed]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_remote_tool(params: dict) -> list[dict]:
    return [
        _tool("echo_tool", {"text": "hello"}),
        _text("远程工具已回显。"),
    ]


REMOTE_TOOL = lib.Scenario(
    "remote_tool",
    "远程工具:RegisterTools → tool_execution_request → 客户端回执",
    _run_remote_tool,
    effort="low",
    defaults={},
    gateway_script=_mock_remote_tool,
)


# ── admin_ops:管理面 Op(不开回合)──────────────────────────────────────────


def _run_admin_ops(cx: lib.Ctx) -> None:
    env = cx.env()
    s = cx.session(env)

    expectations = [
        ({"type": "query_subagents"}, "subagent_status", "子代理状态快照"),
        ({"type": "query_guard_stats"}, "guard_stats", "prompt guard 统计"),
        # PromptAction 是 internally tagged(snake_case):{"type":"list"}。
        ({"type": "prompt_command", "action": {"type": "list"}}, "prompt_list", "提示词列表"),
        ({"type": "rescan_extensions", "skills": True, "commands": False},
         "extensions_rescanned", "扩展重扫回执"),
        ({"type": "set_permission_mode", "mode": "prompt"},
         "permission_mode_changed", "权限模式切换"),
        ({"type": "cycle_permission_mode"}, "permission_mode_changed", "权限模式循环"),
    ]
    for op, event_name, label in expectations:
        s.op(op)
        try:
            evt = s.wait(lambda e, n=event_name: lib.etype(e) == n, 20,
                         what=f"{label}({event_name})")
            cx.checks.add(f"{label} 有回执({event_name})", evt is not None,
                          json.dumps(lib._msg(evt), ensure_ascii=False)[:160])
        except lib.WaitTimeout as e:
            cx.checks.add(f"{label} 有回执({event_name})", False, str(e))

    # 权限模式确实切到了 prompt。
    modes = [m for m in s.events if lib.etype(m) == "permission_mode_changed"]
    cx.checks.add("权限模式变更事件非空", bool(modes),
                  f"次数={len(modes)}")
    cx.checks.add("会话仍可继续对话", s.turn("还在。", timeout=cx.timeout()).completed, "")


def _mock_admin_ops(params: dict) -> list[dict]:
    return [_text("好的。")]


ADMIN_OPS = lib.Scenario(
    "admin_ops",
    "管理面 Op:子代理/guard/提示词/扩展重扫/权限模式各自回执",
    _run_admin_ops,
    effort="low",
    defaults={},
    gateway_script=_mock_admin_ops,
)
