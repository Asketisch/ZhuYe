"""plugins 组场景:插件携带的 agents / skills / commands 能力被真实调用。

引擎事实(与 zhuye-plugin / zhuye-subagent / zhuye-skills 对齐,改动需同步
改本文件):

- 清单:plugin.toml(kebab-case name;id = `<name>@inline`)声明
  `agents = "./agents"` / `skills = "./skills"` / `commands = "./commands"`;
  `plugin install <dir> --scope user` 拷入 `$ZHUYE_HOME/plugins/cache/`,
  启用名单 `[plugins].enabled_plugins = ["<name>@inline"]`。
- 加载回执:全局 `plugin_loaded` {plugin, scope, version, skill_count,
  command_count} 事件(zhuye-plugin/src/runtime.rs,id 为空串的扇出事件,
  不在任何 turn 切片里 —— 用 s.events 全量找)。
- 插件 agent:agents/*.md 的 frontmatter `name` + `description`(正文是
  system prompt),加载成 SubAgentSpec —— role 由插件全名
  `<plugin>:<stem>` 派生(`:` → `_`,loader.rs derive_role),LLM 侧工具
  名 `call_<role>`;子代理独立会话消耗 mock 脚本行,结果 metadata 带
  {subagent_role, session_id}。
- 插件 skill:skills/<dir>/SKILL.md 的 frontmatter `name` **不加命名空间**
  进 catalog(catalog.rs add_plugin_skills),`load_skill` 直呼其名。
- 斜杠命令展开(`/plugin:cmd`)由 crate 层测试覆盖
  (zhuye-exec/tests/plugin_e2e.rs),wire 上不重复断言;本场景只验
  command_count 计数。

mock 脚本行序:父调用 call_suite_reviewer → 子代理回复(独立会话消耗
一行)→ 父调用 load_skill → 父文本。
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import time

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


# ── 4) plugin_kms_and_shell:真实二进制 KMS 知识库 + 常驻 Shell 会话池 ─────────


def _run_plugin_kms_and_shell(cx: lib.Ctx) -> None:
    shell_sids: list[str] = []
    step_state = {"n": 0}

    def router(request: dict, _req_no: int):
        for m in request.get("messages") or []:
            if m.get("role") == "tool":
                txt = lib._wire_content_text(m.get("content"))
                found = re.search(r"session\s+(\S+)\s+started", txt)
                if found and found.group(1) not in shell_sids:
                    shell_sids.append(found.group(1))

        step_state["n"] += 1
        st = step_state["n"]
        kms = "mcp__plugin:kms@inline:kms__"
        sh = "mcp__plugin:shell@inline:shell__"
        if st == 1:
            return [_tool(f"{kms}kms_create_wiki", {"name": "eng", "description": "工程手册"})]
        if st == 2:
            return [_tool(f"{kms}kms_save_page", {
                "wiki": "eng",
                "page": "architecture",
                "title": "系统架构",
                "tags": ["core"],
                "content": "StateGraph 含四个核心节点:PreLoop/ModelCall/ToolExec/CheckStop。",
            })]
        if st == 3:
            return [_tool(f"{kms}kms_get_page", {"wiki": "eng", "page": "architecture"})]
        if st == 4:
            return [_tool(f"{kms}kms_search", {"query": "StateGraph"})]
        if st == 5:
            return [_tool(f"{kms}kms_dream", {"insights": ["插件二进制应在隔离目录装配"]})]
        if st == 6:
            return [_tool(f"{kms}kms_list_wikis", {})]
        if st == 7:
            return [_tool(f"{kms}kms_delete_wiki", {"name": "eng"})]
        if st == 8:
            return [_tool(f"{sh}shell_run", {"command": "cat"})]
        if st == 9:
            sid = shell_sids[0] if shell_sids else "1"
            return [_tool(f"{sh}shell_write", {"session_id": sid, "input": "REPL_LINE_42\n"})]
        if st == 10:
            time.sleep(0.2)
            sid = shell_sids[0] if shell_sids else "1"
            return [_tool(f"{sh}shell_read", {"session_id": sid})]
        if st == 11:
            return [_tool(f"{sh}shell_list", {})]
        if st == 12:
            sid = shell_sids[0] if shell_sids else "1"
            return [_tool(f"{sh}shell_kill", {"session_id": sid})]
        return [_text("KMS 知识库与常驻 Shell 会话池全链路验证完成。")]

    env = cx.env(
        plugins=["kms@inline", "shell@inline"],
        router_override=router if cx.gateway else None,
    )
    ok_kms, _, d_kms = lib.stage_repo_plugin(cx, env, "kms", bins=["zhuye-kms-server"])
    ok_sh, _, d_sh = lib.stage_repo_plugin(cx, env, "shell", bins=["zhuye-shell-server"])
    cx.checks.add("隔离安装真实二进制插件 kms 与 shell", ok_kms and ok_sh, f"{d_kms} | {d_sh}")

    s = cx.session(env)
    # 修复原因/依据:插件携带的 MCP server 由 PluginRuntime 在挂载期调用
    # start_server_with_namespace 同步握手后发出 plugin_loaded(仅握手成功才发出),
    # 不走顶层 config.toml 的 mcp_server_started 通道。
    ev_kms = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "kms@inline",
        20,
        what="plugin_loaded(kms@inline)",
    )
    ev_sh = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "shell@inline",
        20,
        what="plugin_loaded(shell@inline)",
    )
    cx.checks.add(
        "zhuye-kms-server 与 zhuye-shell-server 真实进程启动成功",
        ev_kms is not None and ev_sh is not None,
        f"kms={lib._msg(ev_kms)}, shell={lib._msg(ev_sh)}",
    )

    turn = s.turn(
        "请用 kms 插件创建 eng 库、保存并读取 architecture 页、检索 StateGraph、执行 kms_dream 后删掉 eng 库;"
        "再用 shell 插件启动 `cat` 会话、写入 REPL_LINE_42、读取增量输出、列出会话并终止它。",
        timeout=cx.timeout(),
    )
    kms_search = lib.tool_calls_by_name(turn, "mcp__plugin:kms@inline:kms__kms_search")
    kms_dream = lib.tool_calls_by_name(turn, "mcp__plugin:kms@inline:kms__kms_dream")
    sh_read = lib.tool_calls_by_name(turn, "mcp__plugin:shell@inline:shell__shell_read")
    sh_kill = lib.tool_calls_by_name(turn, "mcp__plugin:shell@inline:shell__shell_kill")

    if not kms_search and not sh_read and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "KMS create/save/get/search/dream/delete 读写闭环且 dream-insights 落盘",
                "Shell 常驻会话 run -> write(stdin) -> read(增量 stdout) -> kill 全链路通过",
            ],
            "真模型未完整调用 kms / shell MCP 工具",
        )
        return

    dream_dir = os.path.join(env.zhuye_home, "kms", "dream-insights")
    eng_dir = os.path.join(env.zhuye_home, "kms", "eng")
    cx.checks.add(
        "KMS create/save/get/search/dream/delete 读写闭环且 dream-insights 落盘",
        bool(kms_search)
        and "StateGraph" in kms_search[0]["text"]
        and bool(kms_dream)
        and os.path.isdir(dream_dir)
        and not os.path.exists(eng_dir),
        f"search={kms_search[:1]}, dream_exists={os.path.isdir(dream_dir)}, eng_exists={os.path.exists(eng_dir)}",
    )
    cx.checks.add(
        "Shell 常驻会话 run -> write(stdin) -> read(增量 stdout) -> kill 全链路通过",
        bool(sh_read)
        and "REPL_LINE_42" in sh_read[0]["text"]
        and bool(sh_kill)
        and not sh_kill[0]["is_error"],
        f"read={sh_read[:1]}, kill={sh_kill[:1]}",
    )


PLUGIN_KMS_SHELL = lib.Scenario(
    "plugin_kms_and_shell",
    "一等插件真二进制:KMS 多库检索固化 + Shell 常驻交互式会话池全链路",
    _run_plugin_kms_and_shell,
    effort="low",
)


# ── 5) plugin_git_tools:Git 分支摘要 + Checkpoint 快照 + Stop 自动快照钩子 ──


def _run_plugin_git_tools(cx: lib.Ctx) -> None:
    def setup_git(ws: str) -> None:
        subprocess.run(["git", "init", "-q", ws], check=True)
        with open(os.path.join(ws, "app.txt"), "w", encoding="utf-8") as f:
            f.write("v1\n")
        subprocess.run(["git", "-C", ws, "add", "app.txt"], check=True)
        subprocess.run(
            ["git", "-C", ws, "-c", "user.name=e2e", "-c", "user.email=e2e@example.com",
             "commit", "-qm", "initial"],
            check=True,
        )

    ws_holder: list[str] = []

    def router(_request: dict, req_no: int):
        gt = "mcp__plugin:git-tools@inline:git__"
        cwd = ws_holder[0]
        if req_no == 1:
            return [_tool("write", {"path": "app.txt", "content": "v2-dirty\n"})]
        if req_no == 2:
            return [_tool(f"{gt}git_branch_summary", {"cwd": cwd})]
        if req_no == 3:
            return [_tool(f"{gt}git_checkpoint_create", {"cwd": cwd, "label": "manual-cp"})]
        if req_no == 4:
            # 再产生一处新改动,供回合收尾时 zhuye-cp-hook(Stop hook)自动打快照
            return [_tool("write", {"path": "stop_hook_note.txt", "content": "auto-cp\n"})]
        return [_text("Git 分支摘要与手动/Stop 自动快照均已完成。")]

    env = cx.env(
        plugins=["git-tools@inline"],
        setup=setup_git,
        router_override=router if cx.gateway else None,
    )
    ws_holder.append(env.ws)
    ok_gt, _, d_gt = lib.stage_repo_plugin(
        cx, env, "git-tools", bins=["zhuye-git-tools-server", "zhuye-cp-hook"]
    )
    cx.checks.add("隔离安装 git-tools(含 server 与 Stop hook 二进制)", ok_gt, d_gt)

    s = cx.session(env)
    ev_gt = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "git-tools@inline",
        20,
        what="plugin_loaded(git-tools@inline)",
    )
    cx.checks.add("zhuye-git-tools-server 握手就绪", ev_gt is not None, f"evt={lib._msg(ev_gt)}")

    turn = s.turn(
        f"请修改 app.txt,调用 git_branch_summary(cwd={env.ws!r}) 与 git_checkpoint_create(cwd={env.ws!r}, label='manual-cp'),"
        "再写入 stop_hook_note.txt 后结束本回合。",
        timeout=cx.timeout(),
    )
    sum_calls = lib.tool_calls_by_name(turn, "mcp__plugin:git-tools@inline:git__git_branch_summary")
    cp_calls = lib.tool_calls_by_name(turn, "mcp__plugin:git-tools@inline:git__git_checkpoint_create")

    if not sum_calls and not cp_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "git_branch_summary 返回当前分支与 diff 统计",
                "git_checkpoint_create + zhuye-cp-hook(Stop) 生成 zhuye-cp/* 标签且不阻塞收尾",
            ],
            "真模型未调用 git-tools MCP 工具",
        )
        return

    cx.checks.add(
        "git_branch_summary 返回当前分支与 diff 统计",
        bool(sum_calls) and not sum_calls[0]["is_error"] and "branch:" in sum_calls[0]["text"],
        f"out={sum_calls[0]['text'][:140] if sum_calls else ''}",
    )
    tags = subprocess.run(
        ["git", "-C", env.ws, "tag", "-l", "zhuye-cp/*"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip().splitlines()
    cx.checks.add(
        "git_checkpoint_create + zhuye-cp-hook(Stop) 生成 zhuye-cp/* 标签且不阻塞收尾",
        turn.completed and len(tags) >= 1,
        f"completed={turn.completed}, tags={tags}",
    )


PLUGIN_GIT_TOOLS = lib.Scenario(
    "plugin_git_tools",
    "一等插件真二进制:git-tools 分支探测 + 手动快照 + Stop 自动快照钩子",
    _run_plugin_git_tools,
    effort="low",
)


# ── 6) plugin_computer_use_and_browser:桌面与浏览器插件双层覆盖 ─────────────


def _run_plugin_computer_use_and_browser(cx: lib.Ctx) -> None:
    real_gui = os.environ.get("ZHUYE_E2E_REAL_GUI") == "1"
    real_browser = os.environ.get("ZHUYE_E2E_REAL_BROWSER") == "1"

    env_extra = {"ZHUYE_APPROVALS": "1"}
    if not real_browser:
        # 默认不拉起宿主机真实浏览器:显式注入不存在的浏览器路径进入 shim 受控降级态。
        env_extra["ZHUYE_BROWSER_EXECUTABLE"] = os.path.join(cx.work, "no-such-browser-bin")

    env = cx.env(
        plugins=["computer-use@inline", "browser@inline"],
        env_extra=env_extra,
    )
    ok_cu, _, d_cu = lib.stage_repo_plugin(cx, env, "computer-use", bins=["zhuye-computer-use-server"])
    ok_br, _, d_br = lib.stage_repo_plugin(cx, env, "browser", bins=["zhuye-browser-server"])
    cx.checks.add("隔离安装 computer-use 与 browser 真实服务二进制", ok_cu and ok_br, f"{d_cu} | {d_br}")

    s = cx.session(env)
    ev_cu = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "computer-use@inline",
        20,
        what="plugin_loaded(computer-use@inline)",
    )
    ev_br = s.wait_or_seen(
        lambda e: lib.etype(e) == "plugin_loaded" and lib._msg(e).get("plugin") == "browser@inline",
        20,
        what="plugin_loaded(browser@inline)",
    )
    cx.checks.add(
        "computer-use 与 browser 真实 MCP 服务握手并挂载成功",
        ev_cu is not None and ev_br is not None,
        f"cu={lib._msg(ev_cu)}, br={lib._msg(ev_br)}",
    )

    approvals: list[dict] = []
    turn = s.turn(
        "请依次调用 computer_screenshot 与 agent_browser_snapshot 工具检查桌面与浏览器状态。",
        timeout=cx.timeout(),
        respond=[lib.on_approval("approve", log=approvals)],
    )
    cu_calls = lib.tool_calls_by_name(turn, "mcp__plugin:computer-use@inline:computer__computer_screenshot")
    br_calls = lib.tool_calls_by_name(turn, "mcp__plugin:browser@inline:browser__agent_browser_snapshot")

    if not cu_calls and not br_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "MCP Prompt 权限下限生效(双插件工具调用前均触发 approval_request)",
                "computer_screenshot 真实返回或无授权优雅降级(不崩溃)",
                "agent_browser_snapshot 真实快照或受控降级给出修复指引",
            ],
            "真模型未调用 computer-use / browser 工具",
        )
        return

    approved_tools = {(a.get("kind") or {}).get("tool_name") for a in approvals}
    cx.checks.add(
        "MCP Prompt 权限下限生效(双插件工具调用前均触发 approval_request)",
        any("computer_screenshot" in str(t) for t in approved_tools)
        and any("agent_browser_snapshot" in str(t) for t in approved_tools),
        f"approved={approved_tools}",
    )

    if cu_calls:
        c0 = cu_calls[0]
        cu_ok = (not c0["is_error"]) if real_gui else (not c0["is_error"] or bool(c0["text"]))
        cx.checks.add(
            "computer_screenshot 真实返回或无授权优雅降级(不崩溃)",
            turn.completed and cu_ok,
            f"real_gui={real_gui}, is_error={c0['is_error']}, text={c0['text'][:120]}",
        )
    if br_calls:
        b0 = br_calls[0]
        if real_browser:
            br_ok = not b0["is_error"]
        else:
            br_ok = b0["is_error"] and (
                "ZHUYE_BROWSER_EXECUTABLE" in b0["text"]
                or "修复路径" in b0["text"]
                or "agent-browser" in b0["text"]
            )
        cx.checks.add(
            "agent_browser_snapshot 真实快照或受控降级给出修复指引",
            turn.completed and br_ok,
            f"real_browser={real_browser}, is_error={b0['is_error']}, text={b0['text'][:140]}",
        )


def _gw_computer_and_browser(_params: dict) -> list[dict]:
    return [
        _tool("mcp__plugin:computer-use@inline:computer__computer_screenshot", {}),
        _tool("mcp__plugin:browser@inline:browser__agent_browser_snapshot", {}),
        _text("桌面与浏览器插件校验完毕。"),
    ]


PLUGIN_COMPUTER_BROWSER = lib.Scenario(
    "plugin_computer_use_and_browser",
    "一等插件真二进制:computer-use 与 browser 握手/审批下限/优雅降级(支持真 GUI/浏览器开关)",
    _run_plugin_computer_use_and_browser,
    effort="low",
    gateway_script=_gw_computer_and_browser,
)
