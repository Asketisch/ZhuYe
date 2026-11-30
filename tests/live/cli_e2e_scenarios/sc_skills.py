"""skills 组场景:技能激活(目录索引 / 工具集变宽)与附属资源读取。

引擎事实(与 zhuye-skills / zhuye-prompt 对齐,改动需同步改本文件):

- 文件技能:`<workspace>/.zhuye/skills/<name>/SKILL.md`,frontmatter 必带
  `name` + `description`;`tools:` 声明**激活后才可见**的内置工具
  (zhuye-skills/src/catalog.rs)。扫描结果进 ephemeral 块的 `## Skills`
  索引,渲染格式 `- **<name>**: <desc>[ [+tools: a, b]][ (active)]`
  (builder.rs / catalog.rs render_catalog)。
- 渐进披露三级:索引 → `load_skill {name}`(回执 text 是 JSON
  {"name","body","activated_tools"},metadata {skill, activated_tools};
  未知名 → is_error `skill not found: <name>`)→ `read_skill_resource
  {skill, path}`(list 模式 path 空/`.` → `entries:\n<名> (file|dir)`;
  文件 → `[\n<rel>]\n<正文>` + metadata {skill, path, bytes};
  `..` / 绝对路径 / 目录 / >64KiB → is_error)。
- 工具集变宽的 wire 断言不落在本场景:`memory` 虽不在 always_on
  (catalog.rs ALWAYS_ON_TOOLS),但它是 Runtime 源注册工具,经
  pre_loop 的 external_tool_names 并集**恒可见** —— 「激活前不可见 /
  激活后可见」需要默认隐藏的工具面,当前工具面下不成立;变宽逻辑由
  catalog 单测覆盖,本场景断言索引展示 / 回执字段 / 激活标记。

mock 脚本行序:每回合至多一个 request_echo(echo 在整回合文本里
last_json 才无歧义);load_skill / read_skill_resource 各消耗一行。
"""

from __future__ import annotations

import json
import os

import cli_e2e_lib as lib


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _echo_system(echo: str) -> str:
    """request_echo 回复里的 system 文本(mock 与网关双格式,见 sc_persona)。"""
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


def _write_skill(ws: str, name: str, body: str, tools: list[str] | None = None) -> None:
    skill_dir = os.path.join(ws, ".zhuye", "skills", name)
    os.makedirs(skill_dir, exist_ok=True)
    front = f"name: {name}\ndescription: e2e 技能 {name}\n"
    if tools:
        front += "tools:\n"
        front += "".join(f"  - {t}\n" for t in tools)
    with open(os.path.join(skill_dir, "SKILL.md"), "w", encoding="utf-8") as f:
        f.write(f"---\n{front}---\n{body}\n")


# ── skills_activate_toolset:索引 → load_skill → (active) + 工具变宽 ────────


def _run_activate(cx: lib.Ctx) -> None:
    env = cx.env(setup=lambda ws: _write_skill(
        ws, "memory-pack", "记忆包技能正文。", tools=["memory"]))
    s = cx.session(env)

    # 回合 1:激活前 —— 索引在、memory 不在 wire 工具集。
    first = s.turn("回显你当前的工具列表与技能目录。", timeout=cx.timeout())
    echo1 = _echo_system(first.text)
    tools1 = lib.echo_tools(first.text)
    if "## Skills" not in echo1 and not cx.gateway:
        lib.skip_all(cx, ["echo system 含 ## Skills 索引(名字 + [+tools])",
                          "激活前声明的工具不在 wire 工具集",
                          "load_skill 回执 JSON(name/body/activated_tools)",
                          "激活后工具集变宽 + 索引标 (active)",
                          "两个回合都正常收尾"],
                     "模型回复里没有 request_echo 回显(真模型自由发挥)")
        return
    cx.checks.add("echo system 含 ## Skills 索引(名字 + [+tools])",
                  "## Skills" in echo1 and "- **memory-pack**:" in echo1
                  and "[+tools: memory]" in echo1,
                  f"skills 段片段={[ln for ln in echo1.splitlines() if 'memory-pack' in ln][:1]}")

    # 回合 2:load_skill → 回执 + 激活后回显。
    second = s.turn("请用 load_skill 激活 memory-pack,然后回显工具列表。",
                    timeout=cx.timeout())
    calls = lib.tool_calls_by_name(second, "load_skill")
    call = calls[0] if calls else None
    end = (call or {}).get("end")
    output_text = (call or {}).get("text") or ""
    parsed = lib.last_json(output_text) or {}
    metadata = (end or {}).get("output", {}).get("metadata") or {}
    cx.checks.add("load_skill 回执 JSON(name/body/activated_tools)",
                  end is not None and end.get("is_error") is False
                  and parsed.get("name") == "memory-pack"
                  and "记忆包技能正文" in str(parsed.get("body") or "")
                  and "memory" in (parsed.get("activated_tools") or []),
                  f"parsed={json.dumps(parsed, ensure_ascii=False)[:160]}")
    cx.checks.add("metadata 带 skill / activated_tools",
                  metadata.get("skill") == "memory-pack"
                  and "memory" in (metadata.get("activated_tools") or []),
                  f"metadata={metadata}")
    echo2 = _echo_system(second.text)
    tools2 = lib.echo_tools(second.text)
    cx.checks.add("激活后索引标 (active) 且 memory 在 wire 工具集",
                  "memory" in tools2 and "(active)" in echo2,
                  f"memory可见={'memory' in tools2},active标记={'(active)' in echo2}")
    cx.checks.add("两个回合都正常收尾",
                  first.completed and second.completed,
                  f"终态={first.status or first.aborted_reason}/"
                  f"{second.status or second.aborted_reason}")


def _mock_activate(params: dict) -> list[dict]:
    return [
        {"type": "request_echo"},
        _tool("load_skill", {"name": "memory-pack"}),
        {"type": "request_echo"},
    ]


ACTIVATE = lib.Scenario(
    "skills_activate_toolset",
    "技能:索引渐进披露 + load_skill 激活 → 工具集变宽与 (active) 标记",
    _run_activate,
    effort="low",
    defaults={},
    gateway_script=_mock_activate,
)


# ── skills_resource:附属资源 list / read / 逃逸拒绝 ────────────────────────


def _run_resource(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        _write_skill(ws, "pack", "资源包技能正文。")
        refs = os.path.join(ws, ".zhuye", "skills", "pack", "refs")
        os.makedirs(refs, exist_ok=True)
        with open(os.path.join(refs, "data.md"), "w", encoding="utf-8") as f:
            f.write("E2E-REF-MARKER 附属资源正文\n")

    env = cx.env(setup=setup)
    s = cx.session(env)
    turn = s.turn("请依次读取 pack 技能的附属资源:先列目录,再读 refs/data.md,"
                  "最后尝试读 ../escape.txt。", timeout=cx.timeout())
    calls = lib.tool_calls_by_name(turn, "read_skill_resource")
    if not calls and not cx.gateway:
        lib.skip_all(cx, ["list 模式回 entries: 目录清单",
                          "文件读取回 [<rel>] + 正文 + metadata",
                          "路径逃逸被拒(is_error)",
                          "回合正常收尾"],
                     "模型未按提示调用 read_skill_resource(真模型自由发挥)")
        return
    # 按请求参数(path)区分三次调用(args 在 begin 上,经 call_id 配对)。
    results = {}
    for c in calls:
        results[str((c.get("args") or {}).get("path") or "")] = c

    c_list = results.get("")
    cx.checks.add("list 模式回 entries: 目录清单",
                  c_list is not None and not c_list["is_error"]
                  and c_list["text"].startswith("entries:") and "refs (dir)" in c_list["text"],
                  f"text={(c_list or {}).get('text', '')[:160]!r}")
    c_file = results.get("refs/data.md")
    meta_file = ((c_file or {}).get("end") or {}).get("output", {}).get("metadata") or {}
    cx.checks.add("文件读取回 [<rel>] + 正文 + metadata",
                  c_file is not None and not c_file["is_error"]
                  and c_file["text"].startswith("[refs/data.md]")
                  and "E2E-REF-MARKER" in c_file["text"]
                  and meta_file.get("skill") == "pack"
                  and meta_file.get("path") == "refs/data.md"
                  and (meta_file.get("bytes") or 0) > 0,
                  f"text={(c_file or {}).get('text', '')[:120]!r},metadata={meta_file}")
    c_esc = results.get("../escape.txt")
    cx.checks.add("路径逃逸被拒(is_error)",
                  c_esc is not None and c_esc["is_error"],
                  f"end={json.dumps((c_esc or {}).get('end'), ensure_ascii=False)[:160]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_resource(params: dict) -> list[dict]:
    return [
        _tool("read_skill_resource", {"skill": "pack", "path": ""}),
        _tool("read_skill_resource", {"skill": "pack", "path": "refs/data.md"}),
        _tool("read_skill_resource", {"skill": "pack", "path": "../escape.txt"}),
        _text("资源读取完成。"),
    ]


RESOURCE = lib.Scenario(
    "skills_resource",
    "技能:read_skill_resource 三态(list / 文件 / 逃逸拒绝)",
    _run_resource,
    effort="low",
    defaults={},
    gateway_script=_mock_resource,
)
