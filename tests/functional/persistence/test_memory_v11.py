"""能力覆盖层 · v1.11 基建#8:deepagents 式记忆(字段级断言)。

覆盖:
- 多文件 topic 知识库:memory 工具 `write`(带 topic)→ `topics` →
  `read`(带 topic)→ `remove`(带 topic),topic 文件落
  `agent-memory/<agent>/topics/<name>.md`
- `consolidate` action:同名(大小写不敏感)条目合并 + 统计报告
- 跨会话笔记召回:会话 A 用 `add_session_note` 写笔记 → 会话 B(新
  thread)以相关查询提交 → 引擎发给模型的 messages 含「来自其他会话的
  相关笔记」与原文(排除本会话,零相关不注入)
- 后台自动整理:`ZHUYE_MEMORY_CONSOLIDATE_TURNS=1` 时 turn 结束后
  MEMORY.md 被自动去重合并(无需手动 consolidate)

观测通道:mock provider `request_echo` 快照(messages role/text)。
依据:AGENTS.md 开发流程检查表 —— 能力断言到字段级。
"""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any

import pytest

from wire import first_event, msg_types, require_binary, rollout_thread_id

pytestmark = pytest.mark.usefixtures("sandbox")


def _tool_text(msg: dict[str, Any]) -> str:
    """tool_call_end 输出里的文本拼接。"""
    return "".join(
        b.get("text", "")
        for b in msg.get("output", {}).get("content", [])
        if isinstance(b, dict)
    )


def _agent_text(events: list[dict[str, Any]]) -> str:
    """聚合事件流里模型回复文本(delta + 整段,request_echo 用)。"""
    parts: list[str] = []
    for ev in events:
        m = ev.get("msg", {})
        if m.get("type") == "agent_message_delta":
            parts.append(m.get("delta", ""))
        elif m.get("type") == "agent_message":
            parts.append(m.get("text", ""))
    return "".join(parts)


def _echo_payload(events: list[dict[str, Any]]) -> dict[str, Any]:
    """解析 request_echo 观测快照。"""
    text = _agent_text(events)
    assert text, "request_echo 应回复一段 JSON 文本"
    return json.loads(text)


def test_topic知识库工具全链路(serve_session, mock_script, sandbox) -> None:
    """memory 工具 topic 子路径:write → topics → read → remove,
    文件落 `agent-memory/<agent>/topics/<name>.md`(字段级)。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"memory","args":{"action":"write","topic":"arch","value":"# 架构\\nredis runs on port 6379"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"topics"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"read","topic":"arch"}}',
            '{"type":"text","text":"{\\"echo\\":\\"done\\"}"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        evs = s.submit({"type": "user_input", "items": [{"type": "text", "text": "记到知识库"}]})
    ends = [
        e["msg"]
        for e in evs
        if e.get("msg", {}).get("type") == "tool_call_end" and not e["msg"].get("is_error")
    ]
    assert len(ends) >= 3, f"三次工具调用都应成功:{msg_types(evs)}"
    assert "topic `arch` written" in _tool_text(ends[0]), _tool_text(ends[0])
    topics_text = _tool_text(ends[1])
    assert "arch" in topics_text, f"topics 列表应含 arch:{topics_text}"
    assert "port 6379" in _tool_text(ends[2]), "read topic 应返回正文"
    # 文件级断言:落盘路径与内容。
    topic_file = sandbox.cwd / ".zhuye" / "agent-memory" / "default" / "topics" / "arch.md"
    assert topic_file.exists(), f"topic 文件未落盘:{topic_file}"
    assert "port 6379" in topic_file.read_text()


def test_consolidate_合并同名条目(serve_session, mock_script, sandbox) -> None:
    """`consolidate` action:Deploy/deploy 两块合并为一块,报告 merged=1。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"Deploy","value":"uses github actions"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"deploy","value":"runs on main branch"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"consolidate"}}',
            '{"type":"text","text":"{\\"echo\\":\\"done\\"}"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        evs = s.submit({"type": "user_input", "items": [{"type": "text", "text": "整理记忆"}]})
    ends = [
        e["msg"]
        for e in evs
        if e.get("msg", {}).get("type") == "tool_call_end" and not e["msg"].get("is_error")
    ]
    assert len(ends) >= 3, f"write/write/consolidate 应成功:{msg_types(evs)}"
    cons_text = _tool_text(ends[2])
    assert "merged=1" in cons_text, f"应报告一次合并:{cons_text}"
    # 文件级:MEMORY.md 只剩一个标题块,双正文保留(合并不丢信息)。
    memory_md = sandbox.cwd / ".zhuye" / "agent-memory" / "default" / "MEMORY.md"
    body = memory_md.read_text()
    assert body.count("## ") == 1, f"合并后应只有一个标题块:{body!r}"
    assert "uses github actions" in body and "runs on main branch" in body


def test_跨会话笔记召回(serve_session, mock_script, sandbox) -> None:
    """会话 A 写笔记 → 会话 B 相关查询 → 引擎发给模型的 messages 含
    召回标注与笔记原文。"""
    require_binary()
    # 会话 A:add_session_note 落盘一条可检索发现。
    script_a = mock_script(
        [
            '{"type":"tool_call","name":"add_session_note","args":{"text":"staging deploy needs ZHUYE_TOKEN env var"}}',
            '{"type":"text","text":"noted"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script_a)}) as a:
        a.submit({"type": "user_input", "items": [{"type": "text", "text": "记一下部署要点"}]})
    notes_dir = sandbox.home / ".zhuye" / "session-notes"
    jsonls = list(notes_dir.glob("*.jsonl"))
    assert jsonls, f"会话 A 笔记未落盘:{notes_dir}"
    assert any("ZHUYE_TOKEN" in p.read_text() for p in jsonls)

    # 会话 B(新 thread):相关查询 → 召回。
    script_b = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script_b)}) as b:
        evs = b.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "staging deploy 需要什么"}]}
        )
    payload = _echo_payload(evs)
    user_texts = [
        m.get("text", "")
        for m in payload.get("messages", [])
        if m.get("role") == "user"
    ]
    joined = "\n".join(user_texts)
    assert "来自其他会话的相关笔记" in joined, f"缺召回标注:{joined[:600]}"
    assert "ZHUYE_TOKEN" in joined, f"召回应含笔记原文:{joined[:600]}"


def test_零相关查询不注入召回(serve_session, mock_script, sandbox) -> None:
    """无查询交集 → 不注入召回块(宁缺毋滥,不注噪声)。"""
    require_binary()
    script_a = mock_script(
        [
            '{"type":"tool_call","name":"add_session_note","args":{"text":"postgres tuning checklist for prod"}}',
            '{"type":"text","text":"noted"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script_a)}) as a:
        a.submit({"type": "user_input", "items": [{"type": "text", "text": "记录"}]})
    script_b = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script_b)}) as b:
        evs = b.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "帮我写首诗"}]}
        )
    payload = _echo_payload(evs)
    joined = "\n".join(
        m.get("text", "") for m in payload.get("messages", []) if m.get("role") == "user"
    )
    assert "来自其他会话的相关笔记" not in joined, f"零相关不得注入:{joined[:400]}"


def test_后台自动整理_周期触发(serve_session, mock_script, sandbox) -> None:
    """`ZHUYE_MEMORY_CONSOLIDATE_SECS=3`(时间节流,exec 层后台任务)→
    自动合并同名条目(无需手动 consolidate;轮询 MEMORY.md 直到合并生效)。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"Deploy","value":"uses github actions"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"deploy","value":"runs on main branch"}}',
            '{"type":"text","text":"{\\"echo\\":\\"turn1\\"}"}',
            '{"type":"request_echo"}',
        ]
    )
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script),
            "ZHUYE_MEMORY_CONSOLIDATE_SECS": "3",
        }
    ) as s:
        s.submit({"type": "user_input", "items": [{"type": "text", "text": "第一轮"}]})
        # 第二 turn:整理在第一 turn 后台 spawn,轮询等文件被合并。
        s.submit({"type": "user_input", "items": [{"type": "text", "text": "第二轮"}]})
        memory_md = sandbox.cwd / ".zhuye" / "agent-memory" / "default" / "MEMORY.md"
        deadline = time.monotonic() + 30.0
        merged = False
        while time.monotonic() < deadline:
            if memory_md.exists() and memory_md.read_text().count("## ") == 1:
                merged = True
                break
            time.sleep(0.3)
        assert merged, f"后台整理未生效:{memory_md.read_text() if memory_md.exists() else '(missing)'}"


# ── v1.11 M5a:SQLite 条目版本库(ZHUYE_MEMORY_BACKEND=sqlite)──────────


def _write_project_memory_agent(sandbox) -> None:
    """默认 agent 定义启用 project 记忆作用域(默认 `memory: []` 不注入)。"""
    agents_dir = sandbox.cwd / ".zhuye" / "agents"
    agents_dir.mkdir(parents=True, exist_ok=True)
    (agents_dir / "default.md").write_text(
        "---\n"
        "name: default\n"
        "description: 启用项目记忆的测试 agent\n"
        "memory: [project]\n"
        "---\n"
        "测试 agent。\n"
    )


def test_非法主题文件不影响合法记忆召回(serve_session, mock_script, sandbox) -> None:
    """目录中的无效主题名不会使合法主题的记忆注入整体失败。"""
    require_binary()
    _write_project_memory_agent(sandbox)
    topics = sandbox.cwd / ".zhuye/agent-memory/default/topics"
    topics.mkdir(parents=True)
    (topics / "architecture.md").write_text("## Database\npostgres memory sentinel")
    (topics / "invalid name.md").write_text("unrelated")
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env=sandbox.mock_env(script)) as session:
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "postgres"}]})
    payload = _echo_payload(events)
    assert "postgres memory sentinel" in json.dumps(payload["system"], ensure_ascii=False), payload


def test_sqlite运行中手工编辑与后续写入均保留(serve_session, mock_script, sandbox) -> None:
    """同一会话中人工编辑投影后，下一次工具写入保留两方数据。"""
    require_binary()
    _write_project_memory_agent(sandbox)
    script = mock_script([
        '{"type":"tool_call","name":"memory","args":{"action":"write","key":"A","value":"original"}}',
        '{"type":"text","text":"first done"}',
        '{"type":"tool_call","name":"memory","args":{"action":"write","key":"B","value":"new entry"}}',
        '{"type":"text","text":"second done"}',
        '{"type":"request_echo"}',
    ])
    env = sandbox.mock_env(script)
    env["ZHUYE_MEMORY_BACKEND"] = "sqlite"
    with serve_session(env=env) as session:
        first = session.submit({"type": "user_input", "items": [{"type": "text", "text": "写入记忆"}]})
        assert any(e["msg"]["type"] == "tool_call_end" and not e["msg"]["is_error"] for e in first), first
        md = sandbox.cwd / ".zhuye/agent-memory/default/MEMORY.md"
        md.write_text("## A\nmanual edit\n\n## C\nmanual addition\n")
        second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "继续写入"}]})
        assert any(e["msg"]["type"] == "tool_call_end" and not e["msg"]["is_error"] for e in second), second
        body = md.read_text()
        assert "manual edit" in body and "manual addition" in body and "new entry" in body, body
        third = session.submit({"type": "user_input", "items": [{"type": "text", "text": "manual edit new entry"}]})
    system = json.dumps(_echo_payload(third)["system"], ensure_ascii=False)
    assert "manual edit" in system and "new entry" in system, system


def test_长中文会话笔记仍注入上下文(serve_session, mock_script, sandbox) -> None:
    """合法但超过注入字节预算的中文笔记保留 UTF-8 摘要。"""
    require_binary()
    note = "关键资料" * 900
    script = mock_script([
        json.dumps({"type": "tool_call", "name": "add_session_note", "args": {"text": note}}, ensure_ascii=False),
        '{"type":"text","text":"saved"}',
        '{"type":"request_echo"}',
    ])
    with serve_session(env=sandbox.mock_env(script)) as session:
        first = session.submit({"type": "user_input", "items": [{"type": "text", "text": "保存笔记"}]})
        assert any(e["msg"]["type"] == "tool_call_end" and not e["msg"]["is_error"] for e in first), first
        second = session.submit({"type": "user_input", "items": [{"type": "text", "text": "继续"}]})
    messages = json.dumps(_echo_payload(second)["messages"], ensure_ascii=False)
    assert "Session Memory" in messages and "关键资料关键资料" in messages, messages[:1000]
    assert "…" in messages


def test_sqlite后端_中文检索与投影(serve_session, mock_script, sandbox) -> None:
    """`ZHUYE_MEMORY_BACKEND=sqlite`:中文条目经 memory 工具写入 →
    `memory.db` 条目库 + MEMORY.md 投影落盘;**新会话**(新 thread、
    新进程)以中文查询,request_echo 的 system 块含命中条目 ——
    中文词法召回 + 写后跨会话可见(字段级)。"""
    require_binary()
    _write_project_memory_agent(sandbox)
    script = mock_script(
        [
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"数据库","value":"项目使用 postgres 16,连接池 pgbouncer"}}',
            '{"type":"text","text":"{\\"echo\\":\\"done\\"}"}',
        ]
    )
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script),
            "ZHUYE_MEMORY_BACKEND": "sqlite",
        }
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "记住数据库配置"}]}
        )
    ends = [
        e["msg"]
        for e in evs
        if e.get("msg", {}).get("type") == "tool_call_end" and not e["msg"].get("is_error")
    ]
    assert ends, f"memory write 应成功:{msg_types(evs)}"
    assert "数据库" in _tool_text(ends[0]), _tool_text(ends[0])
    memory_dir = sandbox.cwd / ".zhuye" / "agent-memory" / "default"
    assert (memory_dir / "memory.db").exists(), f"SQLite 条目库应落盘:{memory_dir}"
    projection = (memory_dir / "MEMORY.md").read_text()
    assert "## 数据库" in projection, f"投影应含条目标题:{projection!r}"
    assert "postgres 16" in projection, f"投影应含条目正文:{projection!r}"

    # 新会话(跨进程)中文查询:system 块注入命中条目。
    script_b = mock_script(['{"type":"request_echo"}'])
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script_b),
            "ZHUYE_MEMORY_BACKEND": "sqlite",
        }
    ) as b:
        evs = b.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "数据库连接池怎么配"}]}
        )
    payload = _echo_payload(evs)
    system = "\n".join(payload.get("system", []))
    assert "postgres 16" in system, f"中文查询应召回条目进 system:{system[:800]}"


def test_sqlite后端_删除后投影不复活(serve_session, mock_script, sandbox) -> None:
    """sqlite 后端:remove → MEMORY.md 投影同步移除;list 只剩存活条目。"""
    require_binary()
    _write_project_memory_agent(sandbox)
    script = mock_script(
        [
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"部署","value":"github actions"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"write","key":"数据库","value":"postgres 16"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"remove","key":"部署"}}',
            '{"type":"tool_call","name":"memory","args":{"action":"list"}}',
            '{"type":"text","text":"{\\"echo\\":\\"done\\"}"}',
        ]
    )
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script),
            "ZHUYE_MEMORY_BACKEND": "sqlite",
        }
    ) as s:
        evs = s.submit({"type": "user_input", "items": [{"type": "text", "text": "写两条删一条"}]})
    ends = [
        e["msg"]
        for e in evs
        if e.get("msg", {}).get("type") == "tool_call_end" and not e["msg"].get("is_error")
    ]
    assert len(ends) >= 4, f"write×2 / remove / list 应成功:{msg_types(evs)}"
    assert "removed" in _tool_text(ends[2]), _tool_text(ends[2])
    listing = _tool_text(ends[3])
    assert "数据库" in listing, f"存活条目应在列表:{listing}"
    assert "部署" not in listing, f"已删条目不得出现在列表:{listing}"
    projection = (
        sandbox.cwd / ".zhuye" / "agent-memory" / "default" / "MEMORY.md"
    ).read_text()
    assert "github actions" not in projection, f"投影应移除已删条目:{projection!r}"
    assert "postgres 16" in projection, f"存活条目保留:{projection!r}"


def test_sqlite后端_跨会话笔记归属召回(serve_session, mock_script, sandbox) -> None:
    """sqlite 后端下跨会话笔记召回仍工作:新笔记带 workspace 归属,
    同 workspace 的新会话召回命中(归属标注与过滤口径一致;旧无归属
    笔记不参加跨项目召回由单测覆盖)。"""
    require_binary()
    script_a = mock_script(
        [
            '{"type":"tool_call","name":"add_session_note","args":{"text":"staging deploy needs ZHUYE_TOKEN env var"}}',
            '{"type":"text","text":"noted"}',
        ]
    )
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script_a),
            "ZHUYE_MEMORY_BACKEND": "sqlite",
        }
    ) as a:
        a.submit({"type": "user_input", "items": [{"type": "text", "text": "记一下部署要点"}]})
    notes_dir = sandbox.home / ".zhuye" / "session-notes"
    jsonls = list(notes_dir.glob("*.jsonl"))
    assert jsonls, f"会话 A 笔记未落盘:{notes_dir}"
    # 归属字段落盘(字段级断言)。
    assert any('"workspace"' in p.read_text() for p in jsonls), "新笔记应带 workspace 归属"

    script_b = mock_script(['{"type":"request_echo"}'])
    with serve_session(
        env={
            "ZHUYE_MODEL": "mock",
            "ZHUYE_MOCK_SCRIPT": str(script_b),
            "ZHUYE_MEMORY_BACKEND": "sqlite",
        }
    ) as b:
        evs = b.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "staging deploy 需要什么"}]}
        )
    payload = _echo_payload(evs)
    joined = "\n".join(
        m.get("text", "")
        for m in payload.get("messages", [])
        if m.get("role") == "user"
    )
    assert "来自其他会话的相关笔记" in joined, f"同 workspace 召回应命中:{joined[:600]}"
    assert "ZHUYE_TOKEN" in joined, f"召回应含笔记原文:{joined[:600]}"
