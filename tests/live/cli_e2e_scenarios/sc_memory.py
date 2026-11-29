r"""memory 组场景:记忆注入(默认 Markdown 后端 + 审计记录 + 写读回流)。

引擎事实(与 zhuye-memory / zhuye-core / zhuye-exec 对齐,改动需同步改本文件):

- 注入门控:agent 定义 `memory:` 作用域声明才注入(zhuye-agent-def,
  默认 `memory: []` 不注入)。作用域文件:
  project = `<workspace>/.zhuye/agent-memory/<agent>/MEMORY.md`,
  user = `$ZHUYE_HOME/agent-memory/<agent>/MEMORY.md`。
- 注入路径:pre_loop 每 turn 以最后一条 user 文本为查询 BM25 检索
  (8000 字符预算;装得下时整文件注入),多作用域各包一层
  `### <scope> memory` 小节头,总标题 `## Agent Memory`
  (zhuye-memory/src/store.rs 的 combine + builder MEMORY_HEADER)。
- 审计:检索非空时每 turn 落一条 rollout `memory_access` 记录
  (op="read"、scope 为逗号拼接的作用域、agent_type、chars);
  memory 工具 write 落一条 op="write"(zhuye-exec/src/tools/memory.rs)。
- 写读回流:`memory` 工具 write 回执文首
  `memory entry \`<key>\` written (<scope> scope, N chars)`,metadata
  {action:"write", scope, agent_type};MEMORY.md 落 `## <key>` 块;
  写入后**同会话下一 turn** 的检索即命中注入。

mock 脚本行序:write 是工具调用(消耗一行),request_echo 结束回合。
"""

from __future__ import annotations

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


def _write_agent_def(ws: str, scopes: str) -> None:
    """default agent 定义启用记忆作用域(默认 `memory: []` 不注入)。"""
    agents = os.path.join(ws, ".zhuye", "agents")
    os.makedirs(agents, exist_ok=True)
    with open(os.path.join(agents, "default.md"), "w", encoding="utf-8") as f:
        f.write(
            "---\n"
            "name: default\n"
            "description: 启用记忆作用域的测试 agent\n"
            f"memory: [{scopes}]\n"
            "---\n"
            "测试 agent。\n"
        )


def _seed_memory(root: str, agent: str, body: str) -> None:
    """预置某作用域的 MEMORY.md(root 为工作区或假 .zhuye 根)。"""
    mem_dir = os.path.join(root, ".zhuye", "agent-memory", agent)
    os.makedirs(mem_dir, exist_ok=True)
    with open(os.path.join(mem_dir, "MEMORY.md"), "w", encoding="utf-8") as f:
        f.write(body)


def _memory_access_records(env: lib.Env, session_id: str) -> list[dict]:
    return [r for r in env.rollout_records(session_id) if r.get("type") == "memory_access"]


# ── memory_scopes_inject:双作用域预置 → 注入 + 读审计 ───────────────────────


def _run_memory_scopes(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        _write_agent_def(ws, "project, user")
        _seed_memory(ws, "default", "## 数据库\n项目使用 postgres 16。\n")

    env = cx.env(setup=setup)
    # user 作用域在假 HOME 下,env 创建后补写。
    _seed_memory(env.home, "default", "## 偏好\n本机编辑器是 vim。\n")
    s = cx.session(env)

    turn = s.turn("回显你看到的上下文。", timeout=cx.timeout())
    echo = _echo_system(turn.text)
    if "## Agent Memory" not in echo and not cx.gateway:
        lib.skip_all(cx, ["echo system 含 ## Agent Memory 段",
                          "project 条目注入",
                          "user 条目注入",
                          "多作用域小节头 ### project/user memory",
                          "rollout memory_access 读审计(op/scope 字段)",
                          "回合正常收尾"],
                     "模型回复里没有 request_echo 回显(真模型自由发挥)")
        return
    cx.checks.add("echo system 含 ## Agent Memory 段", "## Agent Memory" in echo,
                  f"system 前 240 字={echo[:240]}")
    cx.checks.add("project 条目注入", "postgres 16" in echo, f"命中={'postgres 16' in echo}")
    cx.checks.add("user 条目注入", "vim" in echo, f"命中={'vim' in echo}")
    cx.checks.add("多作用域小节头 ### project/user memory",
                  "### project memory" in echo and "### user memory" in echo,
                  f"project头={'### project memory' in echo},user头={'### user memory' in echo}")
    records = _memory_access_records(env, s.session_id or "")
    reads = [r for r in records if r.get("op") == "read"]
    cx.checks.add("rollout memory_access 读审计(op/scope 字段)",
                  bool(reads) and reads[0].get("scope") == "project,user"
                  and reads[0].get("agent_type") == "default"
                  and (reads[0].get("chars") or 0) > 0,
                  f"records={records[:1]}")
    cx.checks.add("回合正常收尾", turn.completed,
                  f"终态={turn.status or turn.aborted_reason}")


def _mock_memory_scopes(params: dict) -> list[dict]:
    return [{"type": "request_echo"}, _text("已读取记忆。")]


MEMORY_SCOPES = lib.Scenario(
    "memory_scopes_inject",
    "记忆:project+user 双作用域预置注入 + memory_access 读审计",
    _run_memory_scopes,
    effort="low",
    defaults={},
    mock_script=_mock_memory_scopes,
)


# ── memory_write_recall_roundtrip:write → 落盘 → 下一 turn 检索命中 ────────


def _run_memory_write_recall(cx: lib.Ctx) -> None:
    env = cx.env(setup=lambda ws: _write_agent_def(ws, "project"))
    s = cx.session(env)

    first = s.turn("请把「staging 环境部署需要 ZHUYE_TOKEN」写进记忆,然后回显上下文。",
                   timeout=cx.timeout())
    ends = first.tool_results()
    if "memory" not in first.tool_names and not cx.gateway:
        lib.skip_all(cx, ["memory write 回执成功(回执文首 + metadata)",
                          "MEMORY.md 落 ## <key> 块",
                          "rollout memory_access 写审计",
                          "下一 turn 检索命中并注入条目",
                          "两个回合都正常收尾"],
                     "模型未按提示调用 memory(真模型自由发挥)")
        return
    writes = [r for r in ends if not r["is_error"] and "written" in (r["text"] or "")]
    cx.checks.add("memory write 回执成功(回执文首 + metadata)",
                  bool(writes),
                  f"回执={[r['text'][:120] for r in ends]}")
    if writes:
        # 字段级:回执文首文案 + metadata.action / scope。
        write_end = next(lib._msg(e) for e in first.events
                         if lib.etype(e) == "tool_call_end"
                         and "written" in lib.tool_output_text(e))
        cx.checks.add(
            "回执文首文案 `memory entry \\`<key>\\` written (project scope`",
            writes[0]["text"].startswith("memory entry `部署` written (project scope"),
            f"text={writes[0]['text'][:120]}")
        meta = write_end.get("output", {}).get("metadata") or {}
        cx.checks.add("metadata 带 action=write / scope=project / agent_type",
                      meta.get("action") == "write" and meta.get("scope") == "project"
                      and bool(meta.get("agent_type")),
                      f"metadata={meta}")

    memory_md = os.path.join(env.ws, ".zhuye", "agent-memory", "default", "MEMORY.md")
    content = cx.read_file(env.ws, ".zhuye/agent-memory/default/MEMORY.md") or ""
    cx.checks.add("MEMORY.md 落 ## <key> 块",
                  os.path.exists(memory_md) and "## 部署" in content and "ZHUYE_TOKEN" in content,
                  f"content={content[:160]!r}")
    records = _memory_access_records(env, s.session_id or "")
    cx.checks.add("rollout memory_access 写审计",
                  any(r.get("op") == "write" for r in records),
                  f"records={records[:2]}")

    second = s.turn("再回显一次上下文。", timeout=cx.timeout())
    echo = _echo_system(second.text)
    cx.checks.add("下一 turn 检索命中并注入条目",
                  "## Agent Memory" in echo and "ZHUYE_TOKEN" in echo,
                  f"system 前 240 字={echo[:240]}")
    cx.checks.add("两个回合都正常收尾",
                  first.completed and second.completed,
                  f"终态={first.status or first.aborted_reason}/"
                  f"{second.status or second.aborted_reason}")


def _mock_memory_write_recall(params: dict) -> list[dict]:
    return [
        _tool("memory", {"action": "write", "key": "部署",
                         "value": "staging 环境部署需要 ZHUYE_TOKEN"}),
        {"type": "request_echo"},
        {"type": "request_echo"},
    ]


MEMORY_WRITE_RECALL = lib.Scenario(
    "memory_write_recall_roundtrip",
    "记忆:memory write 落盘 + 写审计 → 下一 turn 检索注入",
    _run_memory_write_recall,
    effort="low",
    defaults={},
    mock_script=_mock_memory_write_recall,
)
