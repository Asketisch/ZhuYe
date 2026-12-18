"""plugins 组场景:插件携带的 agents / skills / commands 能力被真实调用。

引擎事实(与 plugin / subagent / skills 对齐,改动需同步
改本文件):

- 清单:plugin.toml(kebab-case name;id = `<name>@inline`)声明
  `agents = "./agents"` / `skills = "./skills"` / `commands = "./commands"`;
  `plugin install <dir> --scope user` 拷入 `$ZHUYE_HOME/plugins/cache/`,
  启用名单 `[plugins].enabled_plugins = ["<name>@inline"]`。
- 加载回执:全局 `plugin_loaded` {plugin, scope, version, skill_count,
  command_count} 事件(plugin/src/runtime.rs,id 为空串的扇出事件,
  不在任何 turn 切片里 —— 用 s.events 全量找)。
- 插件 agent:agents/*.md 的 frontmatter `name` + `description`(正文是
  system prompt),加载成 SubAgentSpec —— role 由插件全名
  `<plugin>:<stem>` 派生(`:` → `_`,loader.rs derive_role),LLM 侧工具
  名 `call_<role>`;子代理独立会话消耗 mock 脚本行,结果 metadata 带
  {subagent_role, session_id}。
- 插件 skill:skills/<dir>/SKILL.md 的 frontmatter `name` **不加命名空间**
  进 catalog(catalog.rs add_plugin_skills),`load_skill` 直呼其名。
- 斜杠命令展开(`/plugin:cmd`)由 crate 层测试覆盖
  (exec/tests/plugin_e2e.rs),wire 上不重复断言;本场景只验
  command_count 计数。

mock 脚本行序:父调用 call_suite_reviewer → 子代理回复(独立会话消耗
一行)→ 父调用 load_skill → 父文本。
"""

from __future__ import annotations

import json
import os
import subprocess

import cli_e2e_lib as lib


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _build_suite_plugin(work: str) -> str:
    """落一个带 agents + skills + commands 三能力的插件源目录。"""
    root = os.path.join(work, "suite")
    os.makedirs(os.path.join(root, "agents"), exist_ok=True)
    os.makedirs(os.path.join(root, "skills", "guide"), exist_ok=True)
    os.makedirs(os.path.join(root, "commands"), exist_ok=True)
    with open(os.path.join(root, "plugin.toml"), "w", encoding="utf-8") as f:
        f.write('name = "suite"\nversion = "0.1.0"\n'
                'agents = "./agents"\nskills = "./skills"\ncommands = "./commands"\n')
    # 插件 agent:frontmatter name + description(正文即 system prompt)。
    with open(os.path.join(root, "agents", "reviewer.md"), "w", encoding="utf-8") as f:
        f.write("---\nname: reviewer\ndescription: 代码评审兵\n---\n"
                "你是一名严格的代码评审兵,回答以「评审完成:」开头。\n")
    with open(os.path.join(root, "skills", "guide", "SKILL.md"), "w", encoding="utf-8") as f:
        f.write("---\nname: guide\ndescription: 套件指南\n---\n"
                "PLUGIN-GUIDE-MARKER 技能正文。\n")
    with open(os.path.join(root, "commands", "hello.md"), "w", encoding="utf-8") as f:
        f.write("向 $ARGUMENTS 打个招呼。\n")
    return root


def _run_plugin_caps(cx: lib.Ctx) -> None:
    env = cx.env(plugins=["suite@inline"])
    plugin_dir = _build_suite_plugin(env.work)
    install = subprocess.run([cx.bin, "plugin", "install", plugin_dir, "--scope", "user"],
                             env=env.proc_env, capture_output=True, text=True, timeout=120)
    cx.checks.add("插件 suite 安装成功", install.returncode == 0,
                  f"rc={install.returncode},stderr={install.stderr[:200]}")
    s = cx.session(env)

    turn = s.turn("请用 call_suite_reviewer 让评审兵看看代码,然后用 load_skill "
                  "加载 guide 技能。", timeout=cx.timeout())
    loaded = [lib._msg(e) for e in s.events
              if lib.etype(e) == "plugin_loaded"
              and "suite" in str(lib._msg(e).get("plugin") or "")]
    tool_names = list(turn.tool_names)
    if "call_suite_reviewer" not in tool_names and not cx.gateway:
        lib.skip_all(cx, ["插件安装成功",
                          "plugin_loaded 字段(plugin/version/skill_count/command_count)",
                          "插件 agent 以 call_suite_reviewer 被调用且结果回流",
                          "插件 skill 经 load_skill 激活",
                          "回合正常收尾"],
                     "模型未按提示调用 call_suite_reviewer(真模型自由发挥)")
        return
    cx.checks.add("插件安装成功", install.returncode == 0,
                  f"rc={install.returncode}")
    fields = loaded[0] if loaded else {}
    cx.checks.add("plugin_loaded 字段(plugin/version/skill_count/command_count)",
                  bool(loaded)
                  and str(fields.get("plugin")) == "suite@inline"
                  and str(fields.get("version")) == "0.1.0"
                  and fields.get("skill_count") == 1
                  and fields.get("command_count") == 1,
                  f"plugin_loaded={json.dumps(fields, ensure_ascii=False)[:200]}")

    agent_calls = lib.tool_calls_by_name(turn, "call_suite_reviewer")
    agent_call = agent_calls[0] if agent_calls else None
    end_call = (agent_call or {}).get("end") or {}
    call_meta = end_call.get("output", {}).get("metadata") or {}
    cx.checks.add("插件 agent 以 call_suite_reviewer 被调用且结果回流",
                  agent_call is not None and not agent_call["is_error"]
                  and "评审完成" in (agent_call.get("text") or "")
                  and call_meta.get("subagent_role") == "suite_reviewer"
                  and bool(call_meta.get("session_id")),
                  f"end={json.dumps(end_call, ensure_ascii=False)[:200]}")

    skill_calls = lib.tool_calls_by_name(turn, "load_skill")
    skill_call = skill_calls[0] if skill_calls else None
    parsed = lib.last_json((skill_call or {}).get("text") or "") or {}
    cx.checks.add("插件 skill 经 load_skill 激活",
                  skill_call is not None and not skill_call["is_error"]
                  and parsed.get("name") == "guide"
                  and "PLUGIN-GUIDE-MARKER" in str(parsed.get("body") or ""),
                  f"parsed={json.dumps(parsed, ensure_ascii=False)[:160]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_plugin_caps(params: dict) -> list[dict]:
    return [
        _tool("call_suite_reviewer", {"prompt": "评审当前代码"}),
        _text("评审完成:代码质量良好。"),   # 子代理(插件 agent)自己的模型回复
        _tool("load_skill", {"name": "guide"}),
        _text("已加载指南。"),
    ]


PLUGIN_CAPS = lib.Scenario(
    "plugin_agent_and_skill",
    "插件:agents(call_suite_reviewer)/ skills(load_skill)真实调用 + plugin_loaded 计数",
    _run_plugin_caps,
    effort="low",
    defaults={},
    gateway_script=_mock_plugin_caps,
)


# ── 2) plugin_demo_wasm_and_slash:WASM 组件工具/Hook + 斜杠展开 + 热重扫 ──────


def _run_plugin_demo_wasm_and_slash(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        p_dir = os.path.join(ws, ".zhuye", "prompts")
        os.makedirs(p_dir, exist_ok=True)
        with open(os.path.join(p_dir, "custom.md"), "w", encoding="utf-8") as f:
            f.write("---\nmodel: '*'\n---\n# system.extra\n自定义提示词层说明。\n")
        ws_cmd_dir = os.path.join(ws, ".zhuye", "commands")
        os.makedirs(ws_cmd_dir, exist_ok=True)
        with open(os.path.join(ws_cmd_dir, "greet.md"), "w", encoding="utf-8") as f:
            f.write("WS_SLASH_GREET_MARKER:$ARGUMENTS\n")

    env = cx.env(plugins=["demo@inline"], setup=setup)
    user_cmd_dir = os.path.join(env.zhuye_home, "commands")
    os.makedirs(user_cmd_dir, exist_ok=True)
    with open(os.path.join(user_cmd_dir, "home_ping.md"), "w", encoding="utf-8") as f:
        f.write("USER_HOME_PING_MARKER:$ARGUMENTS\n")
    ok, _staged, detail = lib.stage_repo_plugin(cx, env, "plugin-demo")
    cx.checks.add("隔离安装仓库自带 plugin-demo 成功", ok, detail)

    s = cx.session(env)
    loaded = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "demo@inline",
        20,
        what="plugin_loaded(demo@inline)",
    )
    cx.checks.add("plugin_loaded(demo@inline) 事件到达", loaded is not None, f"evt={lib._msg(loaded)}")

    # 1) 调用 WASM 工具 demo_echo(同时触发 PostToolUse 的 command + WASM hook)
    t1 = s.turn("请调用 demo_echo 工具并传入 text='wasm-hi'。", timeout=cx.timeout())
    wasm_calls = lib.tool_calls_by_name(t1, "demo_echo")
    if wasm_calls:
        cx.checks.add(
            "WASM 工具 demo_echo 进程内实例化调用并返回 echo(wasm)",
            not wasm_calls[0]["is_error"] and "echo(wasm): wasm-hi" in wasm_calls[0]["text"],
            f"out={wasm_calls[0]['text']}",
        )
    elif not cx.gateway:
        cx.checks.skip("WASM 工具 demo_echo 进程内实例化调用并返回 echo(wasm)", "真模型未调用 demo_echo")
    else:
        cx.checks.add("WASM 工具 demo_echo 进程内实例化调用并返回 echo(wasm)", False, "未见 demo_echo 调用")

    # 2) 插件斜杠命令 `/demo:hello world` 与工作区命令 `/greet team-alpha` 展开(保留客户端 submission id)
    t_slash_plugin = s.turn("/demo:hello world-arg", timeout=cx.timeout())
    t_slash_user = s.turn("/greet team-alpha", timeout=cx.timeout())
    if cx.gateway:
        u1 = "\n".join(lib.echo_user_texts(t_slash_plugin.text))
        u2 = "\n".join(lib.echo_user_texts(t_slash_user.text))
        cx.checks.add(
            "插件斜杠命令 /demo:hello 展开 $1 与 $ARGUMENTS 且保留 submission_closed id",
            "world-arg" in u1 and "/demo:hello" in u1,
            f"u1={u1[:180]}",
        )
        cx.checks.add(
            "工作区斜杠命令 /greet(.zhuye/commands/greet.md)与用户目录共存展开",
            "WS_SLASH_GREET_MARKER:team-alpha" in u2,
            f"u2={u2[-180:]}",
        )
    else:
        cx.checks.add(
            "插件斜杠命令 /demo:hello 展开 $1 与 $ARGUMENTS 且保留 submission_closed id",
            t_slash_plugin.completed,
            f"status={t_slash_plugin.status}",
        )
        cx.checks.add(
            "工作区斜杠命令 /greet(.zhuye/commands/greet.md)与用户目录共存展开",
            t_slash_user.completed,
            f"status={t_slash_user.status}",
        )

    # 3) 内置 `/prompt` 与 `/prompt reload` 斜杠命令不进模型直达 PromptList / PromptSwitched(事件 id 与提交 id 一致)
    plist_sub = s.user_input("/prompt")
    ev_plist = s.wait(lambda e: lib.etype(e) == "prompt_list" and e.get("id") == plist_sub, 15, what="prompt_list")
    s.wait(lambda e: lib.etype(e) == "submission_closed" and e.get("id") == plist_sub, 15, what="plist closed")

    pswitch_sub = s.user_input("/prompt reload")
    ev_pswitch = s.wait(lambda e: lib.etype(e) == "prompt_switched" and e.get("id") == pswitch_sub, 15, what="prompt_switched")
    s.wait(lambda e: lib.etype(e) == "submission_closed" and e.get("id") == pswitch_sub, 15, what="pswitch closed")
    cx.checks.add(
        "/prompt 与 /prompt reload 分别应答 prompt_list 与 prompt_switched",
        ev_plist is not None and ev_pswitch is not None,
        f"switched={lib._msg(ev_pswitch)}",
    )

    # 4) 运行中新增 .zhuye/skills/hot-skill/SKILL.md → RescanExtensions 热重扫 → load_skill 生效
    hot_dir = os.path.join(env.ws, ".zhuye", "skills", "hot-skill")
    os.makedirs(hot_dir, exist_ok=True)
    with open(os.path.join(hot_dir, "SKILL.md"), "w", encoding="utf-8") as f:
        f.write("---\nname: hot-skill\ndescription: 热重扫新增技能\n---\nHOT-RESCAN-BODY-88\n")

    s.op({"type": "rescan_extensions", "skills": True, "commands": True})
    ev_rescan = s.wait(lambda e: lib.etype(e) == "extensions_rescanned", 15, what="extensions_rescanned")
    t_hot = s.turn("请调用 load_skill 加载刚刚新增的 hot-skill。", timeout=cx.timeout())
    hot_calls = lib.tool_calls_by_name(t_hot, "load_skill")
    if hot_calls:
        cx.checks.add(
            "RescanExtensions 热重扫后无需重启即可 load_skill 新技能",
            ev_rescan is not None
            and not hot_calls[0]["is_error"]
            and "HOT-RESCAN-BODY-88" in hot_calls[0]["text"],
            f"rescan={lib._msg(ev_rescan)}, out={hot_calls[0]['text'][:140]}",
        )
    elif not cx.gateway:
        cx.checks.skip("RescanExtensions 热重扫后无需重启即可 load_skill 新技能", "真模型未调用 load_skill")
    else:
        cx.checks.add("RescanExtensions 热重扫后无需重启即可 load_skill 新技能", False, "未见 load_skill 调用")


def _gw_plugin_demo(_params: dict) -> list[dict]:
    return [
        _tool("demo_echo", {"text": "wasm-hi"}),
        _text("WASM 调用成功。"),
        {"type": "request_echo"},
        {"type": "request_echo"},
        _tool("load_skill", {"name": "hot-skill"}),
        _text("热重扫技能加载成功。"),
    ]


PLUGIN_DEMO_WASM_SLASH = lib.Scenario(
    "plugin_demo_wasm_and_slash",
    "插件演示包:WASM 工具与 Hook + 插件/用户斜杠命令 + /prompt + RescanExtensions 热重扫",
    _run_plugin_demo_wasm_and_slash,
    effort="low",
    gateway_script=_gw_plugin_demo,
)


# ── 3) plugin_gated_and_verify_hooks:注册门控 vs 可见性过滤 + verify-hooks ──


def _run_plugin_gated_and_verify_hooks(cx: lib.Ctx) -> None:
    # 1) disabled_plugins = ["web-search@inline"]:工具彻底不进注册表,notebook 不受波及
    env_disabled = cx.env(
        disabled_plugins=["web-search@inline"],
        script_override=[
            _tool("tool_search", {"query": "web_search"}),
            _tool("web_search", {"query": "rust"}),
            _tool("tool_search", {"query": "notebook"}),
            _text("禁用门控核验完成。"),
        ] if cx.gateway else None,
    )
    s1 = cx.session(env_disabled, label="gated-disabled")
    t1 = s1.turn(
        "请依次调用 tool_search('web_search')、尝试调用 web_search('rust')、再调用 tool_search('notebook')。",
        timeout=cx.timeout(),
    )
    ts1 = lib.tool_calls_by_name(t1, "tool_search")
    ws1 = lib.tool_calls_by_name(t1, "web_search")
    s1.shutdown()

    if len(ts1) >= 2:
        cx.checks.add(
            "disabled_plugins 彻底移除 web_search 注册且不影响 notebook_edit",
            "No tools matched" in ts1[0]["text"]
            and (not ws1 or ("tool not found" in ws1[0]["text"] and ws1[0]["is_error"]))
            and "notebook_edit" in ts1[1]["text"],
            f"ts0={ts1[0]['text']}, ws={ws1[:1]}, ts1={ts1[1]['text'][:100]}",
        )
    elif not cx.gateway:
        cx.checks.skip("disabled_plugins 彻底移除 web_search 注册且不影响 notebook_edit", "真模型未按序调用 tool_search")
    else:
        cx.checks.add("disabled_plugins 彻底移除 web_search 注册且不影响 notebook_edit", False, f"ts1={ts1}")

    # 2) disallowed_tools = ["web_search"]:只裁 LLM 直接广播可见性,tool_search 注册表仍可命中
    env_disallowed = cx.env(
        disallowed_tools=["web_search"],
        script_override=[
            _tool("tool_search", {"query": "web_search"}),
            _text("可见性过滤核验完成。"),
        ] if cx.gateway else None,
    )
    s2 = cx.session(env_disallowed, label="gated-disallowed")
    t2 = s2.turn("请调用 tool_search('web_search') 检查注册表。", timeout=cx.timeout())
    ts2 = lib.tool_calls_by_name(t2, "tool_search")
    s2.shutdown()
    if ts2:
        cx.checks.add(
            "disallowed_tools 仅裁剪模型广播可见性但保留注册面(tool_search 仍命中)",
            "web_search [builtin]" in ts2[0]["text"],
            f"ts2={ts2[0]['text'][:120]}",
        )
    elif not cx.gateway:
        cx.checks.skip("disallowed_tools 仅裁剪模型广播可见性但保留注册面(tool_search 仍命中)", "真模型未调用 tool_search")
    else:
        cx.checks.add("disallowed_tools 仅裁剪模型广播可见性但保留注册面(tool_search 仍命中)", False, "无 tool_search")

    # 3) verify-hooks 插件启用:Stop 前执行 test_command 校验,未创建标记文件时否决结束并续跑修复
    env_verify = cx.env(
        plugins=["verify-hooks@inline"],
        extra_toml='[hooks.verification]\ntest_command = "test -f verified.ok"\n',
        script_override=[
            _text("先尝试不写文件直接结束。"),
            _tool("write", {"path": "verified.ok", "content": "pass\n"}),
            _text("已补齐 verified.ok 并通过校验。"),
        ] if cx.gateway else None,
    )
    ok_vh, _vh_dir, vh_detail = lib.stage_repo_plugin(cx, env_verify, "verify-hooks")
    cx.checks.add("隔离安装 verify-hooks@inline 插件成功", ok_vh, vh_detail)

    s3 = cx.session(env_verify, label="verify-hooks")
    t3 = s3.turn(
        "最终必须让工作区存在 verified.ok(若测试钩子提醒缺失则用 write 创建它)。",
        timeout=cx.timeout(),
    )
    s3.shutdown()
    cx.checks.add(
        "verify-hooks Stop 校验钩子驱动回合补齐 verified.ok 后正常收口",
        t3.completed and (cx.exists(env_verify.ws, "verified.ok") or not cx.gateway),
        f"completed={t3.completed}, exists={cx.exists(env_verify.ws, 'verified.ok')}",
    )


PLUGIN_GATED_VERIFY = lib.Scenario(
    "plugin_gated_and_verify_hooks",
    "门控插件分界:disabled_plugins vs disallowed_tools + verify-hooks Stop 校验闭环",
    _run_plugin_gated_and_verify_hooks,
    effort="low",
)


# ── 4) plugin_binary_host:外部二进制插件多架构装配 / 审批下限 / 配置透传 ──


def _run_plugin_binary_host(cx: lib.Ctx) -> None:
    record_path = os.path.join(cx.work, "mock-binary-hook.jsonl")
    env = cx.env(
        plugins=["mock-binary-plugin@inline"],
        extra_toml=(
            '[plugins.config.mock-binary-plugin]\n'
            'greeting = "gateway-hi"\n'
            "retry_limit = 5\n"
        ),
        env_extra={
            "ZHUYE_APPROVALS": "1",
            "ZHUYE_MOCK_HOOK_RECORD": record_path,
        },
    )
    ok_bin, _, d_bin = lib.stage_repo_plugin(
        cx, env, "mock-binary-plugin", bins=["mock_plugin_server", "mock_plugin_hook"]
    )
    cx.checks.add("隔离安装外部二进制插件 mock-binary-plugin 成功", ok_bin, d_bin)

    s = cx.session(env)
    ev_loaded = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded"
        and lib._msg(e).get("plugin") == "mock-binary-plugin@inline",
        20,
        what="plugin_loaded(mock-binary-plugin@inline)",
    )
    cx.checks.add("mock_plugin_server 握手并挂载成功", ev_loaded is not None, f"evt={lib._msg(ev_loaded)}")

    approvals: list[dict] = []
    turn = s.turn(
        "请先调用 mock_write_note(key='k1', value='v1')，再调用 mock_echo(message='e2e-binary-host')。",
        timeout=cx.timeout(),
        respond=[lib.on_approval("approve", log=approvals)],
    )
    write_calls = lib.tool_calls_by_name(
        turn, "mcp__plugin:mock-binary-plugin@inline:mock__mock_write_note"
    )
    echo_calls = lib.tool_calls_by_name(
        turn, "mcp__plugin:mock-binary-plugin@inline:mock__mock_echo"
    )

    if not write_calls and not echo_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "外部 MCP 工具触发 Prompt 审批下限",
                "mock_echo 收到合并后的 ZHUYE_PLUGIN_CONFIG_JSON 与 ZHUYE_HOME",
                "Stop hook mock_plugin_hook 被触发且收到 Stop 与配置",
            ],
            "真模型未调用 mock-binary-plugin MCP 工具",
        )
        return

    approved_tools = {(a.get("kind") or {}).get("tool_name") for a in approvals}
    cx.checks.add(
        "外部 MCP 工具触发 Prompt 审批下限",
        any("mock_write_note" in str(t) for t in approved_tools),
        f"approved={approved_tools}",
    )

    echo_payload = lib.last_json(echo_calls[0]["text"]) if echo_calls else None
    cx.checks.add(
        "mock_echo 收到合并后的 ZHUYE_PLUGIN_CONFIG_JSON 与 ZHUYE_HOME",
        bool(echo_calls)
        and not echo_calls[0]["is_error"]
        and isinstance(echo_payload, dict)
        and echo_payload.get("echo") == "e2e-binary-host"
        and echo_payload.get("config")
        == {"greeting": "gateway-hi", "retry_limit": 5, "strict_mode": True}
        and echo_payload.get("zhuye_home") == env.zhuye_home,
        f"payload={echo_payload}, zhuye_home={env.zhuye_home}",
    )

    hook_ok = False
    hook_detail = f"missing record file {record_path}"
    if os.path.isfile(record_path):
        with open(record_path, encoding="utf-8") as f:
            lines = [json.loads(line) for line in f if line.strip()]
        if lines:
            last = lines[-1]
            hook_ok = (
                turn.completed
                and last.get("event", {}).get("kind") == "stop"
                and last.get("config_json")
                == {"greeting": "gateway-hi", "retry_limit": 5, "strict_mode": True}
            )
            hook_detail = f"completed={turn.completed}, last={last}"
    cx.checks.add("Stop hook mock_plugin_hook 被触发且收到 Stop 与配置", hook_ok, hook_detail)


def _gw_binary_host(_params: dict) -> list[dict]:
    ns = "mcp__plugin:mock-binary-plugin@inline:mock__"
    return [
        _tool(f"{ns}mock_write_note", {"key": "k1", "value": "v1"}),
        _tool(f"{ns}mock_echo", {"message": "e2e-binary-host"}),
        _text("外部二进制插件宿主协议验证完成。"),
    ]


PLUGIN_BINARY_HOST = lib.Scenario(
    "plugin_binary_host",
    "外部二进制插件宿主协议:mock_plugin_server 握手 / Prompt 审批 / CONFIG_JSON 透传 / Stop Hook",
    _run_plugin_binary_host,
    effort="low",
    gateway_script=_gw_binary_host,
)
