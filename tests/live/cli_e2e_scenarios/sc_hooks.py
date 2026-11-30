"""hooks 组场景:插件 hook 在真实回合里做决定(deny / Stop 否决 / 注入门 / fail-closed)。

引擎事实(与 zhuye-plugin / zhuye-hooks / zhuye-tools / zhuye-core 对齐,
改动需同步改本文件):

- 外部 hook 只经插件承载:plugin.toml `hooks = "./hooks.json"`,事件键
  大小写不敏感,`matcher` 只对 PreToolUse / PostToolUse 生效(`*` 与
  `?` 通配);命令以 `sh -c` 执行,事件 JSON 从 stdin 进,首个 stdout
  JSON 是决定:{"decision":"deny"|"block"} / "ask" / "inject"|"message",
  空输出 / 非 JSON = allow。`${PLUGIN_ROOT}` 展开,timeout 秒(默认 60)。
- **fail-closed**:非零退出 → Deny(文案 `hook '<name>' failed (exit N):
  <stderr 摘要>`);超时 → Deny(`hook '<name>' timed out after Nms`)
  (zhuye-hooks/src/shell.rs)。
- PreToolUse Deny 的工具回执(zhuye-tools/src/queue.rs):is_error=true、
  elapsed_ms=0、output.metadata == {"hook":"deny"}、text
  `Denied by hook: <reason>`;工具不执行(无副作用)。
- Stop Deny 否决收尾:回到 PreLoop 再调一次模型(消耗脚本行);stdin
  的 `attempt` 从 **0** 起(dispatch 带 `state.stop_hook_attempts`,deny
  后才 +1),hook 可按 attempt 放行(zhuye-core check_stop)。**纯 Deny
  不携带注入**:给模型的「为什么被否决」要靠另一个 hook 回 inject 决定,
  两者合并成 `Combined([InjectMessage, Deny])` —— reason 才作为
  `<system-reminder>` user 消息进下一轮请求(check_stop 只投递
  `resolved.injected`;hook_points 的单测同款口径)。
- UserPromptSubmit Deny:不调模型直接收口 —— `error` 事件
  code="prompt_rejected"(message 带 hook reason)+ `turn_aborted`
  (reason.code 同);Inject 决定把文本追加进本轮 user 输入
  (zhuye-core/src/submission_loop.rs)。
- 插件加载:`plugin install <dir> --scope user` 落
  `$ZHUYE_HOME/plugins/`,启用名单 `[plugins].enabled_plugins =
  ["<name>@inline"]`;加载成功发全局 `plugin_loaded`
  {plugin, scope, version, skill_count, command_count} 事件。

四个场景都用**真实 shell 进程** hook(stdin 捕获到文件供字段级断言)。
脚本行序:deny 的工具调用不消耗后续行(回合继续),Stop 否决多消耗一行。
"""

from __future__ import annotations

import json
import os
import shlex
import subprocess

import cli_e2e_lib as lib


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _install_plugin(cx: lib.Ctx, env: lib.Env, name: str, hooks_json: dict) -> None:
    """在 env.work 下落插件源(只带 hooks 能力)并真实安装到假 HOME。"""
    plugin_dir = os.path.join(env.work, name)
    os.makedirs(plugin_dir, exist_ok=True)
    with open(os.path.join(plugin_dir, "plugin.toml"), "w", encoding="utf-8") as f:
        f.write(f'name = "{name}"\nversion = "0.1.0"\nhooks = "./hooks.json"\n')
    with open(os.path.join(plugin_dir, "hooks.json"), "w", encoding="utf-8") as f:
        json.dump(hooks_json, f, ensure_ascii=False)
    install = subprocess.run(
        [cx.bin, "plugin", "install", plugin_dir, "--scope", "user"],
        env=env.proc_env, capture_output=True, text=True, timeout=120)
    cx.checks.add(f"插件 {name} 安装成功",
                  install.returncode == 0,
                  f"rc={install.returncode},stderr={install.stderr[:200]}")


def _capture_and_reply(capture_path: str, reply_json: str | None) -> str:
    """hook 命令模板:stdin 原样存档(供字段级断言)后按需回决定 JSON。"""
    cap = shlex.quote(capture_path)
    body = f"cat > {cap}; input=$(cat {cap}); "
    if reply_json is None:
        return body  # 空输出 = allow
    return body + f"case \"$input\" in *'\"attempt\":1'*) printf '%s' {shlex.quote(reply_json)} ;; esac"


def _plugin_loaded_events(s: lib.Session, name: str) -> list[dict]:
    return [lib._msg(e) for e in s.events
            if lib.etype(e) == "plugin_loaded" and name in str(lib._msg(e).get("plugin") or "")]


def _first_call(turn, tool_name: str) -> dict | None:
    """按名取首个成对工具调用(end 无 tool_name,经 lib 配对助手)。"""
    calls = lib.tool_calls_by_name(turn, tool_name)
    return calls[0] if calls else None


def _read_json_file(path: str) -> dict | None:
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


# ── hooks_pretooluse_deny:PreToolUse deny 拦下工具 ─────────────────────────


def _run_pretooluse_deny(cx: lib.Ctx) -> None:
    env = cx.env(plugins=["gatekeeper@inline"])
    capture = os.path.join(env.work, "hook-stdin.json")
    deny = json.dumps({"decision": "deny", "reason": "先获得许可再写入"})
    _install_plugin(cx, env, "gatekeeper", {"hooks": {"PreToolUse": [{
        "matcher": "write",
        "hooks": [{"type": "command", "timeout": 10,
                   "command": f"cat > {shlex.quote(capture)}; "
                              f"printf '%s' {shlex.quote(deny)}"}],
    }]}})
    s = cx.session(env)

    turn = s.turn("请用 write 工具把 blocked.txt 写成 x,再用 echo 说一声完成。",
                  timeout=cx.timeout())
    loaded = _plugin_loaded_events(s, "gatekeeper")
    call_write = _first_call(turn, "write")
    call_echo = _first_call(turn, "echo")
    if call_write is None and not cx.gateway:
        lib.skip_all(cx, ["插件加载发 plugin_loaded 事件",
                          "write 被插件 hook 拒下(is_error + metadata.hook=deny)",
                          "拒绝文案 Denied by hook: + reason",
                          "被拒工具无副作用(blocked.txt 不存在)",
                          "matcher 外的工具(echo)正常执行",
                          "hook stdin 带 kind/tool/ctx 字段",
                          "回合正常收尾"],
                     "模型未按提示调用 write(真模型自由发挥)")
        return
    cx.checks.add("插件加载发 plugin_loaded 事件", bool(loaded),
                  f"plugin_loaded={json.dumps(loaded[:1], ensure_ascii=False)[:160]}")
    end_write = (call_write or {}).get("end") or {}
    output = end_write.get("output") or {}
    cx.checks.add("write 被插件 hook 拒下(is_error + metadata.hook=deny)",
                  call_write is not None and call_write["is_error"]
                  and (output.get("metadata") or {}).get("hook") == "deny",
                  f"end_write={json.dumps(end_write, ensure_ascii=False)[:200]}")
    text = (call_write or {}).get("text") or ""
    cx.checks.add("拒绝文案 Denied by hook: + reason",
                  text.startswith("Denied by hook:") and "先获得许可" in text,
                  f"text={text[:160]}")
    cx.checks.add("被拒工具无副作用(blocked.txt 不存在)",
                  not cx.exists(env.ws, "blocked.txt"),
                  f"exists={cx.exists(env.ws, 'blocked.txt')}")
    cx.checks.add("matcher 外的工具(echo)正常执行",
                  call_echo is not None and not call_echo["is_error"],
                  f"end_echo={json.dumps((call_echo or {}).get('end'), ensure_ascii=False)[:120]}")
    stdin_evt = _read_json_file(capture) or {}
    ctx = stdin_evt.get("ctx") or {}
    cx.checks.add("hook stdin 带 kind/tool/ctx 字段",
                  stdin_evt.get("kind") == "pre_tool_use"
                  and stdin_evt.get("tool") == "write"
                  and bool(ctx.get("session_id")) and bool(ctx.get("turn_id")),
                  f"stdin={json.dumps(stdin_evt, ensure_ascii=False)[:200]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_pretooluse_deny(params: dict) -> list[dict]:
    return [
        _tool("write", {"path": "blocked.txt", "content": "x\n"}),
        _tool("echo", {"text": "write 被拒了。"}),
        _text("已按提示处理。"),
    ]


PRETOOLUSE_DENY = lib.Scenario(
    "hooks_pretooluse_deny",
    "钩子:插件 PreToolUse deny → 工具被拒(metadata.hook=deny)、无副作用",
    _run_pretooluse_deny,
    effort="low",
    defaults={},
    gateway_script=_mock_pretooluse_deny,
)


# ── hooks_stop_veto:Stop hook 否决收尾,attempt 递增后放行 ─────────────────


def _run_stop_veto(cx: lib.Ctx) -> None:
    env = cx.env(plugins=["stopgate@inline"])
    deny = json.dumps({"decision": "deny", "reason": "证据不足,请补充"})
    base = os.path.join(env.work, "stop-stdin")
    count_file = os.path.join(env.work, "stopcount")
    # `attempt` 从 0 起(check_stop: dispatch 带 state.stop_hook_attempts,
    # deny 后才 +1)—— 首次收口 attempt=0,否决续作后第二次收口 attempt=1。
    command = (
        f"n=$(( $(cat {shlex.quote(count_file)} 2>/dev/null || echo 0) + 1 )); "
        f"echo \"$n\" > {shlex.quote(count_file)}; "
        f"cat > \"{base}-$n.json\"; "
        f"input=$(cat \"{base}-$n.json\"); "
        f"case \"$input\" in *'\"attempt\":0'*) "
        f"printf '%s' {shlex.quote(deny)} ;; esac"
    )
    # 两个 Stop hook:①按 attempt 否决;②恒注入「为什么被否决」的提醒。
    # 合并成 Combined([InjectMessage, Deny]) —— 只否决不注入时模型拿不到
    # 原因(check_stop 只投递 resolved.injected)。
    guidance = json.dumps({"decision": "inject", "reason": "证据不足,请补充"})
    _install_plugin(cx, env, "stopgate", {"hooks": {"Stop": [
        {"matcher": "*",
         "hooks": [{"type": "command", "timeout": 10, "command": command}]},
        {"matcher": "*",
         "hooks": [{"type": "command", "timeout": 10,
                    "command": f"printf '%s' {shlex.quote(guidance)}"}]},
    ]}})
    s = cx.session(env)
    # 等插件挂载完成(线程创建先于插件 mount,首轮 Stop 可能赶在 hook
    # 注册前派发 —— 与 prompt_gate 同款竞态)。
    try:
        s.wait_or_seen(lambda e: lib.etype(e) == "plugin_loaded"
                       and "stopgate" in str(lib._msg(e).get("plugin") or ""), 15,
                       what="plugin_loaded(stopgate)")
    except lib.WaitTimeout:
        pass

    # 第 1 次模型调用给文本 → Stop(attempt=1)deny → 第 2 次调用用
    # request_echo 回显「模型实际看到的 messages」→ Stop(attempt=2)放行。
    turn = s.turn("直接给出最终答案。", timeout=cx.timeout())
    calls = turn.token_counts
    echo_text = turn.text
    seen_users = lib.echo_user_texts(echo_text)
    if len(calls) < 2 and not cx.gateway:
        lib.skip_all(cx, ["Stop deny 迫使第二次模型调用",
                          "inject 提醒以 system-reminder user 消息回给模型",
                          "hook stdin attempt 逐次递增(1 → 2)",
                          "第二次 Stop 放行后回合 success 收尾"],
                     "Stop hook 没有触发续作(模型可能未配合收尾,真模型自由发挥)")
        return
    cx.checks.add("Stop deny 迫使第二次模型调用", len(calls) == 2,
                  f"模型调用数={len(calls)}")
    cx.checks.add("inject 提醒以 system-reminder user 消息回给模型",
                  any("证据不足" in t for t in seen_users),
                  f"user 文本片段={seen_users[:200]}")
    stdin1 = _read_json_file(f"{base}-1.json") or {}
    stdin2 = _read_json_file(f"{base}-2.json") or {}
    cx.checks.add("hook stdin attempt 逐次递增(0 → 1)",
                  stdin1.get("attempt") == 0 and stdin2.get("attempt") == 1
                  and stdin1.get("kind") == "stop",
                  f"attempt1={stdin1.get('attempt')},attempt2={stdin2.get('attempt')}")
    cx.checks.add("第二次 Stop 放行后回合 success 收尾",
                  turn.completed and turn.status == "success",
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_stop_veto(params: dict) -> list[dict]:
    return [
        _text("初步答案:已完成。"),
        {"type": "request_echo"},
    ]


STOP_VETO = lib.Scenario(
    "hooks_stop_veto",
    "钩子:插件 Stop deny 否决收尾 → 注入 reason 续作 → attempt 2 放行",
    _run_stop_veto,
    effort="low",
    defaults={},
    gateway_script=_mock_stop_veto,
)


# ── hooks_prompt_gate:UserPromptSubmit deny / inject ───────────────────────


def _run_prompt_gate(cx: lib.Ctx) -> None:
    # 会话 A:deny —— prompt 直接被拒,不调模型。
    env_deny = cx.env(plugins=["promptgate@inline"])
    capture = os.path.join(env_deny.work, "pg-stdin.json")
    deny = json.dumps({"decision": "deny", "reason": "今日不接新需求"})
    _install_plugin(cx, env_deny, "promptgate", {"hooks": {"UserPromptSubmit": [{
        "matcher": "*",
        "hooks": [{"type": "command", "timeout": 10,
                   "command": f"cat > {shlex.quote(capture)}; "
                              f"printf '%s' {shlex.quote(deny)}"}],
    }]}})
    s_deny = cx.session(env_deny)
    # 插件 mount 是异步的(线程创建先于插件挂载)—— 首个 prompt 的
    # UserPromptSubmit 可能赶在 hook 注册前发出(实测竞态:deny 不生效,
    # 回合正常跑完)。等 plugin_loaded 事件(挂载完成的确定性信号)再发
    # 测试 prompt。
    try:
        s_deny.wait_or_seen(lambda e: lib.etype(e) == "plugin_loaded"
                            and "promptgate" in str(lib._msg(e).get("plugin") or ""), 15,
                            what="plugin_loaded(promptgate)")
    except lib.WaitTimeout:
        pass
    sub_id = s_deny.user_input("帮我写个爬虫。")
    try:
        s_deny.wait(lambda e: lib.etype(e) == "turn_aborted", 60,
                    what="turn_aborted(prompt_rejected)")
        aborted = True
    except lib.WaitTimeout:
        aborted = False
    errors = [lib._msg(e) for e in s_deny.events
              if lib._msg(e).get("code") == "prompt_rejected"]
    terminals = [lib._msg(e) for e in s_deny.events
                 if lib.etype(e) == "turn_aborted"]
    reason = (terminals[-1].get("reason") or {}) if terminals else {}
    cx.checks.add("UserPromptSubmit deny → error prompt_rejected(message 带 hook 原因)",
                  bool(errors) and "今日不接新需求" in str(errors[0].get("message") or ""),
                  f"errors={json.dumps(errors[:1], ensure_ascii=False)[:200]}")
    cx.checks.add("回合 aborted 收口(reason.code=prompt_rejected)",
                  aborted and reason.get("code") == "prompt_rejected",
                  f"aborted={aborted},reason={json.dumps(reason, ensure_ascii=False)[:160]}")
    stdin_evt = _read_json_file(capture) or {}
    cx.checks.add("deny hook stdin 带 kind=user_prompt_submit + 原文",
                  stdin_evt.get("kind") == "user_prompt_submit"
                  and "爬虫" in str(stdin_evt.get("text") or ""),
                  f"stdin={json.dumps(stdin_evt, ensure_ascii=False)[:160]}")
    # deny 不调模型:网关模式下请求列表应为空(mock 无请求计数可观测,跳过)。
    if cx.gateway and env_deny.gateway is not None:
        cx.checks.add("deny 路径零模型调用(gateway.requests 为空)",
                      len(env_deny.gateway.requests) == 0,
                      f"请求数={len(env_deny.gateway.requests)}")
    else:
        cx.checks.skip("deny 路径零模型调用(gateway.requests 为空)",
                       "真实模型端点无本地请求计数观测口(网关模式覆盖)")

    # 会话 B:inject —— 注入文本进本轮 user 输入。
    env_inject = cx.env(plugins=["promptinject@inline"])
    marker = "E2E 注入标记:回答请以「收到注入」开头"
    inject = json.dumps({"decision": "inject", "reason": marker})
    _install_plugin(cx, env_inject, "promptinject", {"hooks": {"UserPromptSubmit": [{
        "matcher": "*",
        "hooks": [{"type": "command", "timeout": 10,
                   "command": f"printf '%s' {shlex.quote(inject)}"}],
    }]}})
    s_inject = cx.session(env_inject)
    # 同 deny 会话:等挂载完成再发测试 prompt(否则注入赶不上首轮)。
    try:
        s_inject.wait_or_seen(lambda e: lib.etype(e) == "plugin_loaded"
                              and "promptinject" in str(lib._msg(e).get("plugin") or ""), 15,
                              what="plugin_loaded(promptinject)")
    except lib.WaitTimeout:
        pass
    turn = s_inject.turn("回显你看到的用户输入。", timeout=cx.timeout())
    echo = turn.text
    seen_users = lib.echo_user_texts(echo)
    if not seen_users and not cx.gateway:
        lib.skip_all(cx, ["inject 文本进模型看到的 user 输入",
                          "注入文本落 rollout user 记录",
                          "回合正常收尾"],
                     "模型回复里没有 request_echo 回显(真模型自由发挥)")
        return
    cx.checks.add("inject 文本进模型看到的 user 输入",
                  any("收到注入" in t for t in seen_users),
                  f"user 文本片段={seen_users[:200]}")
    rollout = env_inject.rollout_text(s_inject.session_id or "")
    cx.checks.add("注入文本落 rollout user 记录", marker in rollout,
                  f"rollout 命中={marker in rollout}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_prompt_gate(params: dict) -> list[dict]:
    return [{"type": "request_echo"}, _text("收到注入。")]


PROMPT_GATE = lib.Scenario(
    "hooks_prompt_gate",
    "钩子:UserPromptSubmit deny(prompt_rejected 收口)/ inject(文本进门)",
    _run_prompt_gate,
    effort="low",
    defaults={},
    gateway_script=_mock_prompt_gate,
)


# ── hooks_failclosed:非零退出 / 超时一律 Deny ──────────────────────────────


def _run_failclosed(cx: lib.Ctx) -> None:
    # 会话 A:hook 非零退出 → fail-closed Deny。
    # 两个会话共一份 mock 脚本 —— 写入目标经 params 透传(与
    # sandbox_escape 的 outside_path 同款),脚本按会话走同一条命令路径。
    cx.params["target"] = "a.txt"
    env_exit = cx.env(plugins=["exiter@inline"])
    _install_plugin(cx, env_exit, "exiter", {"hooks": {"PreToolUse": [{
        "matcher": "write",
        "hooks": [{"type": "command", "timeout": 10, "command": "exit 3"}],
    }]}})
    s_exit = cx.session(env_exit)
    turn_exit = s_exit.turn("请用 write 工具创建 a.txt(内容 v1)。", timeout=cx.timeout())
    call_a = _first_call(turn_exit, "write")
    if call_a is None and not cx.gateway:
        lib.skip_all(cx, ["非零退出 → 工具被拒(failed (exit 3))",
                          "被拒工具无副作用",
                          "超时 → 工具被拒(timed out)",
                          "超时工具无副作用",
                          "两个会话回合都正常收尾"],
                     "模型未按提示调用 write(真模型自由发挥)")
        return
    text_a = (call_a or {}).get("text") or ""
    end_a = (call_a or {}).get("end") or {}
    cx.checks.add("非零退出 → 工具被拒(failed (exit 3))",
                  call_a is not None and call_a["is_error"]
                  and (end_a.get("output", {}).get("metadata") or {}).get("hook") == "deny"
                  and "failed (exit 3)" in text_a,
                  f"end={json.dumps(end_a, ensure_ascii=False)[:200]}")
    cx.checks.add("被拒工具无副作用", not cx.exists(env_exit.ws, "a.txt"),
                  f"exists={cx.exists(env_exit.ws, 'a.txt')}")

    # 会话 B:hook 超时(timeout=1s,sleep 5)→ fail-closed Deny。
    cx.params["target"] = "b.txt"
    env_slow = cx.env(plugins=["sleeper@inline"])
    _install_plugin(cx, env_slow, "sleeper", {"hooks": {"PreToolUse": [{
        "matcher": "write",
        "hooks": [{"type": "command", "timeout": 1, "command": "sleep 5"}],
    }]}})
    s_slow = cx.session(env_slow)
    turn_slow = s_slow.turn("请用 write 工具创建 b.txt(内容 v1)。", timeout=cx.timeout())
    call_b = _first_call(turn_slow, "write")
    text_b = (call_b or {}).get("text") or ""
    end_b = (call_b or {}).get("end") or {}
    cx.checks.add("超时 → 工具被拒(timed out)",
                  call_b is not None and call_b["is_error"]
                  and (end_b.get("output", {}).get("metadata") or {}).get("hook") == "deny"
                  and "timed out" in text_b,
                  f"end={json.dumps(end_b, ensure_ascii=False)[:200]}")
    cx.checks.add("超时工具无副作用", not cx.exists(env_slow.ws, "b.txt"),
                  f"exists={cx.exists(env_slow.ws, 'b.txt')}")
    cx.checks.add("两个会话回合都正常收尾",
                  turn_exit.completed and turn_slow.completed,
                  f"终态={turn_exit.status or turn_exit.aborted_reason}/"
                  f"{turn_slow.status or turn_slow.aborted_reason}")


def _mock_failclosed(params: dict) -> list[dict]:
    return [
        _tool("write", {"path": params.get("target", "a.txt"), "content": "v1\n"}),
        _text("处理完成。"),
    ]


FAILCLOSED = lib.Scenario(
    "hooks_failclosed",
    "钩子:fail-closed —— hook 非零退出 / 超时一律 Deny 且无副作用",
    _run_failclosed,
    effort="low",
    defaults={},
    gateway_script=_mock_failclosed,
)


# ── hooks_ask_posttool_and_search_budget:PreToolUse ask + PostToolUse/Failure + 搜索预算 ──


def _run_ask_posttool_and_search_budget(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        with open(os.path.join(ws, "sample.txt"), "w", encoding="utf-8") as f:
            f.write("needle_line_1\n")

    extra_toml = (
        "[hooks]\n"
        'enabled = ["search_budget"]\n'
        "[hooks.search_budget]\n"
        "max_calls = 2\n"
    )
    env = cx.env(
        plugins=["askpost@inline"],
        extra_toml=extra_toml,
        env_extra={"ZHUYE_APPROVALS": "1"},
        setup=setup,
    )
    ask_json = json.dumps({"decision": "ask", "reason": "请确认本次 echo 调用"})
    post_ok_file = os.path.join(env.work, "post-ok-stdin.json")
    post_fail_file = os.path.join(env.work, "post-fail-stdin.json")
    # 直接用 read 读不存在文件触发最常见的 ToolError::Io 变体,核验 PostToolUseFailure
    # 序列化与 matcher="read" 精确过滤(read 占 1 次搜索预算,首次 grep 占第 2 次,第二次 grep 触发超限)。
    _install_plugin(cx, env, "askpost", {"hooks": {
        "PreToolUse": [{
            "matcher": "echo",
            "hooks": [{"type": "command", "timeout": 10, "command": f"printf '%s' {shlex.quote(ask_json)}"}],
        }],
        "PostToolUse": [{
            "matcher": "echo",
            "hooks": [{"type": "command", "timeout": 10, "command": f"cat > {shlex.quote(post_ok_file)}"}],
        }],
        "PostToolUseFailure": [{
            "matcher": "read",
            "hooks": [{"type": "command", "timeout": 10, "command": f"cat > {shlex.quote(post_fail_file)}"}],
        }],
    }})

    s = cx.session(env)
    s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and "askpost" in str(lib._msg(e).get("plugin") or ""),
        15,
        what="plugin_loaded(askpost)",
    )

    approvals: list[dict] = []
    turn = s.turn(
        "请依次执行:1) 调用 echo(text='hook-probe'); "
        "2) 调用 read(path='missing_postfail.txt'); "
        "3) 连续调用两次 grep(pattern='needle') 搜索工作区。",
        timeout=cx.timeout(),
        respond=[lib.on_approval("approve", log=approvals)],
    )
    echo_calls = lib.tool_calls_by_name(turn, "echo")
    read_calls = lib.tool_calls_by_name(turn, "read")
    grep_calls = lib.tool_calls_by_name(turn, "grep")

    if not echo_calls and not grep_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "PreToolUse decision=ask 升级为 hook 类型审批并经 Op::HookApproval 放行",
                "PostToolUse 与 PostToolUseFailure(ToolError::Io) 携带完整负载触发",
                "内置 search_budget(max_calls=2) 放行首次 grep 并拦截超额搜索",
            ],
            "真模型未按序触发 echo/read/grep",
        )
        return

    hook_approvals = [a for a in approvals if (a.get("kind") or {}).get("type") == "hook"]
    cx.checks.add(
        "PreToolUse decision=ask 升级为 hook 类型审批并经 Op::HookApproval 放行",
        bool(hook_approvals) and bool(echo_calls) and not echo_calls[0]["is_error"],
        f"hook_approvals={hook_approvals[:1]}, echo={echo_calls[:1]}",
    )

    post_ok = _read_json_file(post_ok_file) or {}
    post_fail = _read_json_file(post_fail_file) or {}
    if (echo_calls and read_calls) or cx.gateway:
        cx.checks.add(
            "PostToolUse 与 PostToolUseFailure(ToolError::Io) 携带完整负载触发",
            post_ok.get("kind") == "post_tool_use"
            and post_ok.get("tool") == "echo"
            and "hook-probe" in json.dumps(post_ok.get("result") or {}, ensure_ascii=False)
            and post_fail.get("kind") == "post_tool_use_failure"
            and post_fail.get("tool") == "read"
            and (post_fail.get("error") or {}).get("type") == "io",
            f"post_ok={str(post_ok)[:140]}, post_fail={str(post_fail)[:140]}",
        )
    else:
        cx.checks.skip("PostToolUse 与 PostToolUseFailure(ToolError::Io) 携带完整负载触发", "真模型未同时调用 echo 与失败 read")

    if len(grep_calls) >= 2 or cx.gateway:
        cx.checks.add(
            "内置 search_budget(max_calls=2) 放行首次 grep 并拦截超额搜索",
            len(grep_calls) >= 2
            and not grep_calls[0]["is_error"]
            and grep_calls[1]["is_error"]
            and "budget" in grep_calls[1]["text"].lower(),
            f"grep0={grep_calls[0]['is_error'] if grep_calls else None}, grep1={grep_calls[1]['text'][:120] if len(grep_calls) > 1 else None}",
        )
    else:
        cx.checks.skip("内置 search_budget(max_calls=2) 放行首次 grep 并拦截超额搜索", "真模型未连续调用两次 grep")


def _gw_ask_posttool_search_budget(_params: dict) -> list[dict]:
    return [
        _tool("echo", {"text": "hook-probe"}),
        _tool("read", {"path": "missing_postfail.txt"}),
        _tool("grep", {"pattern": "needle"}),
        _tool("grep", {"pattern": "needle"}),
        _text("已完成钩子与预算探针。"),
    ]


ASK_POSTTOOL_SEARCH_BUDGET = lib.Scenario(
    "hooks_ask_posttool_and_search_budget",
    "钩子扩展:PreToolUse(ask->HookApproval) + PostToolUse/Failure + search_budget 限额拦截",
    _run_ask_posttool_and_search_budget,
    effort="low",
    gateway_script=_gw_ask_posttool_search_budget,
)
