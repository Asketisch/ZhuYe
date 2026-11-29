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
    mock_script=_mock_plugin_caps,
)
