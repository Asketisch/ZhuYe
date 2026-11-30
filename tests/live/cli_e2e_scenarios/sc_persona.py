r"""persona 组场景:个性化(AGENTS.md 注入 + Persona 档案 + 偏好审批门)。

引擎事实(与 zhuye-exec / zhuye-memory / zhuye-prompt 对齐,改动需同步改本文件):

- AGENTS.md:`AgentsMdHook`(zhuye-exec/src/builtin_hooks.rs)在会话首轮
  UserPromptSubmit 注入 `## Project Instructions` 段(<system-reminder>
  包裹的 user 消息):用户级 `$ZHUYE_HOME/AGENTS.md` 在前、项目级
  `<workspace>/AGENTS.md` 在后,各带 `Source: <路径>` 行;开关
  `[active].agents_md`(默认开)。
- Persona 档案(F19,v1.x 接线):`<workspace>/.zhuye/persona.toml` 在前、
  `$ZHUYE_HOME/persona.toml` 在后,取**第一个存在者**(工作区覆盖用户级);
  渲染成 `## Persona` 段(名字 / 语气 / 原则 / soul)注入 core system
  prompt(pre_loop → compose_prompt_core → append_persona_section,置于
  `## Plan Mode` / `## Agent Memory` 之前)。
- 用户偏好审批门(`preference` 工具 + `zhuye preference` CLI):工具
  observe 把偏好写成 pending 落 `$ZHUYE_HOME/preferences.json`,回执文案
  `preference \`<key>\` = <value> observed (N observation(s), status
  pending)。用户经 \`zhuye preference accept <key>\` 确认后才会注入 后续
  会话`,metadata {action, status};**pending 不注入** —— pre_loop 每
  turn 重读 preferences.json,只渲染 active(render_prompt_section 的
  审批门语义);CLI `zhuye preference ls|accept` 跨进程改同一份文件,
  accept 后**同一会话的下一 turn** 即注入 `## 用户偏好(从使用中学习,
  已确认)` 段。

mock 脚本行序:observe 是工具调用(消耗一行),request_echo 结束回合。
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


def _echo_system(echo: str) -> str:
    """request_echo 回复里的 system 文本(mock 与网关双格式)。

    mock 紧凑格式:顶层 "system" 是段落文本数组;网关真实 wire:
    system 在 messages 里 role=="system"(openai / anthropic 皆然 ——
    anthropic 的 system 也是请求体顶层字段,双口径都覆盖)。
    """
    data = lib.last_json(echo) or {}
    blocks = data.get("system")
    if not blocks:
        blocks = [
            lib._wire_content_text(m.get("content"))
            for m in data.get("messages") or []
            if m.get("role") == "system"
        ]
    parts = []
    for b in blocks or []:
        if isinstance(b, str):
            parts.append(b)
        elif isinstance(b, dict):
            parts.append(str(b.get("text") or ""))
        elif isinstance(b, list):
            parts.append(lib._wire_content_text(b))
    return "\n".join(p for p in parts if p)


def _turn_echo_text(turn) -> str:
    """回合内全部助手文本(request_echo 的回显在里面)。"""
    return turn.text


# ── persona_agents_md:AGENTS.md 双级注入 ───────────────────────────────────


def _run_persona_agents_md(cx: lib.Ctx) -> None:
    env = cx.env(setup=lambda ws: cx.write_file(
        ws, "AGENTS.md", "本项目提交信息一律使用中文。\n"))
    # 用户级 AGENTS.md 在假 HOME 下($ZHUYE_HOME/AGENTS.md)—— setup 只
    # 拿到 ws,用户级在 env 创建后补写。
    user_agents = os.path.join(env.home, ".zhuye", "AGENTS.md")
    os.makedirs(os.path.dirname(user_agents), exist_ok=True)
    with open(user_agents, "w", encoding="utf-8") as f:
        f.write("用户偏好:回答保持简短。\n")
    s = cx.session(env)

    turn = s.turn("请概述项目规范。", timeout=cx.timeout())
    echo = _turn_echo_text(turn)
    user_texts = "\n".join(lib.echo_user_texts(echo))
    if "## Project Instructions" not in user_texts and not cx.gateway:
        lib.skip_all(cx, ["注入段含 ## Project Instructions 标题",
                          "用户级正文在前、项目级正文在后",
                          "两条 Source: 行(用户级 + 项目级)",
                          "rollout user 记录含注入段",
                          "回合正常收尾"],
                     "模型回复里没有 request_echo 回显(真模型自由发挥)")
        return
    cx.checks.add("注入段含 ## Project Instructions 标题",
                  "## Project Instructions" in user_texts,
                  f"user 文本片段={user_texts[:200]}")
    cx.checks.add("用户级正文在前、项目级正文在后",
                  0 <= user_texts.find("用户偏好:回答保持简短")
                  < user_texts.find("本项目提交信息一律使用中文"),
                  f"user 文本={user_texts[:300]}")
    cx.checks.add("两条 Source: 行(用户级 + 项目级)",
                  user_texts.count("Source:") >= 2,
                  f"Source 出现次数={user_texts.count('Source:')}")
    # AGENTS.md 注入是落盘的 user 消息(resume 回放依赖)—— rollout 是
    # 不依赖「模型回显」的观测口。
    rollout = env.rollout_text(s.session_id or "")
    cx.checks.add("rollout user 记录含注入段",
                  "## Project Instructions" in rollout
                  and "本项目提交信息一律使用中文" in rollout,
                  f"rollout 命中={'## Project Instructions' in rollout}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_persona_agents_md(params: dict) -> list[dict]:
    return [{"type": "request_echo"}, _text("已阅读项目规范。")]


PERSONA_AGENTS_MD = lib.Scenario(
    "persona_agents_md",
    "个性化:AGENTS.md 用户级+项目级注入(顺序与 Source 标注)",
    _run_persona_agents_md,
    effort="low",
    defaults={},
    gateway_script=_mock_persona_agents_md,
)


# ── persona_profile_and_prefs:Persona 档案 + 偏好审批门闭环 ────────────────


def _setup_persona(ws: str) -> None:
    os.makedirs(os.path.join(ws, ".zhuye"), exist_ok=True)
    with open(os.path.join(ws, ".zhuye", "persona.toml"), "w", encoding="utf-8") as f:
        f.write('name = "烛夜"\nvoice = "简洁直接"\nprinciples = ["不编造事实"]\n')


def _run_persona_profile(cx: lib.Ctx) -> None:
    env = cx.env(setup=_setup_persona)
    s = cx.session(env)

    # 回合 A:观察一条偏好(pending)→ echo 应有 Persona 段、无偏好段。
    turn_a = s.turn("请记住我喜欢简短回答,然后回显你看到的上下文。",
                    timeout=cx.timeout(), respond=[])
    ends = turn_a.tool_results()
    observed = [r for r in ends if not r["is_error"]]
    if not any("preference" in (r["text"] or "") for r in ends) and not cx.gateway:
        lib.skip_all(cx, ["preference observe 回执成功(pending)",
                          "preferences.json 落盘 pending + 证据",
                          "回显含 ## Persona 段(名字/语气)",
                          "pending 偏好不注入(审批门)",
                          "CLI ls 列 pending,accept 翻转状态",
                          "accept 后同会话下一 turn 注入偏好条目",
                          "两个回合都正常收尾"],
                     "模型未按提示调用 preference(真模型自由发挥)")
        return
    receipt = next((r["text"] for r in observed if "observed" in (r["text"] or "")), "")
    cx.checks.add("preference observe 回执成功(pending)",
                  "status pending" in receipt and "`verbosity`" in receipt,
                  f"回执={receipt[:160]}")

    prefs_path = os.path.join(env.home, ".zhuye", "preferences.json")
    prefs = {}
    if os.path.exists(prefs_path):
        with open(prefs_path, encoding="utf-8") as f:
            prefs = json.load(f).get("prefs") or {}
    pref = prefs.get("verbosity") or {}
    cx.checks.add("preferences.json 落盘 pending + 证据",
                  pref.get("status") == "pending" and pref.get("observations") == 1
                  and bool(pref.get("evidence")),
                  f"verbosity={json.dumps(pref, ensure_ascii=False)[:160]}")

    echo_a = _echo_system(_turn_echo_text(turn_a))
    cx.checks.add("回显含 ## Persona 段(名字/语气)",
                  "## Persona" in echo_a and "烛夜" in echo_a and "简洁直接" in echo_a,
                  f"system 前 200 字={echo_a[:200]}")
    cx.checks.add("pending 偏好不注入(审批门)",
                  "## 用户偏好" not in echo_a,
                  f"system 含偏好段={'## 用户偏好' in echo_a}")

    # 用户侧审批门:CLI ls 列 pending → accept 翻转(跨进程写同一份文件)。
    ls = subprocess.run([cx.bin, "preference", "ls"], env=env.proc_env,
                        capture_output=True, text=True, timeout=60)
    cx.checks.add("CLI ls 列 pending",
                  ls.returncode == 0 and "verbosity" in ls.stdout and "pending" in ls.stdout,
                  f"rc={ls.returncode},stdout={ls.stdout[:160]}")
    accept = subprocess.run([cx.bin, "preference", "accept", "verbosity"], env=env.proc_env,
                            capture_output=True, text=True, timeout=60)
    cx.checks.add("accept 翻转状态",
                  accept.returncode == 0 and "accepted" in accept.stdout,
                  f"rc={accept.returncode},stdout={accept.stdout[:160]}")

    # 回合 B(同会话):pre_loop 每 turn 重读 preferences.json → 注入。
    turn_b = s.turn("再次回显你看到的上下文。", timeout=cx.timeout())
    echo_b = _echo_system(_turn_echo_text(turn_b))
    cx.checks.add("accept 后同会话下一 turn 注入偏好条目",
                  "## 用户偏好" in echo_b and "verbosity: concise" in echo_b,
                  f"system 前 200 字={echo_b[:200]}")
    cx.checks.add("两个回合都正常收尾",
                  turn_a.completed and turn_b.completed,
                  f"终态={turn_a.status or turn_a.aborted_reason}/"
                  f"{turn_b.status or turn_b.aborted_reason}")


def _mock_persona_profile(params: dict) -> list[dict]:
    return [
        _tool("preference", {"action": "observe", "key": "verbosity",
                             "value": "concise", "evidence": "用户明确要求简短回答"}),
        {"type": "request_echo"},
        {"type": "request_echo"},
    ]


PERSONA_PROFILE = lib.Scenario(
    "persona_profile_and_prefs",
    "个性化:persona.toml 注入 + preference observe(pending)→ CLI accept → 注入",
    _run_persona_profile,
    effort="low",
    defaults={},
    gateway_script=_mock_persona_profile,
)
