"""能力覆盖层 · v1.x F19:个性化接线(Persona 档案 / 用户偏好审批门,字段级断言)。

覆盖:
- Persona 档案注入:`<workspace>/.zhuye/persona.toml` → core system prompt
  含 `## Persona` 段与 name / voice 字段;
- 显式关闭:`[active] persona = false` → 不注入(读文件也不发生);
- 偏好审批门:模型经 `preference` 工具 observe 的条目落
  `$ZHUYE_HOME/preferences.json` 为 `pending`、**不注入** system prompt;
- 审批后生效:CLI `zhuye preference accept verbosity`(跨进程)后,**同一
  会话下一回合** system prompt 注入 `## 用户偏好(从使用中学习,已确认)`
  段与条目 —— 同时回归 Prompt Snapshot 可变注入段新鲜度(写后 / accept 后
  内容变化必须重渲染,不得被首次调用的冻结字节顶掉);
- CLI 状态机:`ls` 列 pending / `reject` / `forget` 落盘。

依据:AGENTS.md 开发流程检查表 —— 能力断言到字段级,不接受"退出码 0"。
观测通道:mock provider 的 `request_echo` 快照(messages / system 块)。
"""

from __future__ import annotations

import json
from typing import Any

from wire import require_binary, run_cli


def _agent_text(events: list[dict[str, Any]]) -> str:
    """聚合一条 submission 的 agent_message_delta / agent_message 文本。"""
    parts: list[str] = []
    for ev in events:
        m = ev.get("msg", {})
        if m.get("type") == "agent_message_delta":
            parts.append(m.get("delta", ""))
        elif m.get("type") == "agent_message":
            parts.append(m.get("text", ""))
    return "".join(parts)


def _echo_payload(events: list[dict[str, Any]]) -> dict[str, Any]:
    """解析 mock request_echo 观测快照。"""
    text = _agent_text(events)
    assert text, "request_echo 应回复一段 JSON 文本"
    return json.loads(text)


def _system_text(payload: dict[str, Any]) -> str:
    """mock request_echo 的 system 段拼接。"""
    return "\n".join(str(block) for block in payload.get("system", []))


def _write_persona(sandbox) -> None:
    persona = sandbox.cwd / ".zhuye" / "persona.toml"
    persona.parent.mkdir(parents=True, exist_ok=True)
    persona.write_text(
        'name = "烛夜"\nvoice = "简洁直接"\nprinciples = ["不编造事实"]\n',
        encoding="utf-8",
    )


def test_persona档案注入system(serve_session, mock_script, sandbox) -> None:
    """persona.toml → system 首块含 `## Persona` + 名字 / 语气。"""
    require_binary()
    _write_persona(sandbox)
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
    system = _system_text(_echo_payload(events))
    assert "## Persona" in system, f"system 必须含 Persona 段:{system[:400]}"
    assert "烛夜" in system and "简洁直接" in system, f"档案字段缺失:{system[:400]}"
    assert "不编造事实" in system, "principles 应渲染为列表项"


def test_persona显式关闭(serve_session, mock_script, sandbox) -> None:
    """`[active] persona = false` → 文件存在也不注入。"""
    require_binary()
    _write_persona(sandbox)
    sandbox.write_config("\n[active]\npersona = false\n")
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
    system = _system_text(_echo_payload(events))
    assert "## Persona" not in system, "显式关闭后不得注入 Persona 段"


def test_偏好observe为pending且不注入(serve_session, mock_script, sandbox) -> None:
    """preference observe → 回执 metadata + preferences.json pending;system 无偏好段。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"preference","args":{"action":"observe",'
            '"key":"verbosity","value":"concise","evidence":"用户要求简短回答"}}',
            '{"type":"request_echo"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "记住我喜欢简短"}]})
    ends = [
        e["msg"] for e in events
        if e.get("msg", {}).get("type") == "tool_call_end"
    ]
    assert ends, f"应有 preference 工具回执:{[e.get('msg', {}).get('type') for e in events]}"
    msg = ends[0]
    text = "".join(
        b.get("text", "") for b in msg.get("output", {}).get("content", [])
        if isinstance(b, dict)
    )
    assert "status pending" in text and "`verbosity`" in text, f"回执文案:{text[:200]}"
    assert msg.get("output", {}).get("metadata", {}).get("action") == "observe", msg
    state = json.loads((sandbox.home / ".zhuye" / "preferences.json").read_text())
    pref = state["prefs"]["verbosity"]
    assert pref["status"] == "pending", pref
    assert pref["observations"] == 1, pref
    assert pref["evidence"], "证据应落盘"
    payload = _echo_payload(events)
    system = _system_text(payload)
    assert "## 用户偏好" not in system, "pending 偏好不得注入(审批门)"


def test_偏好accept后注入与CLI状态机(serve_session, mock_script, sandbox) -> None:
    """observe(pending) → CLI accept → 同会话下一回合注入;
    `ls` 反映状态,`reject` / `forget` 落盘。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"preference","args":{"action":"observe",'
            '"key":"verbosity","value":"concise"}}',
            '{"type":"request_echo"}',
            '{"type":"request_echo"}',
        ]
    )
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        s.submit({"type": "user_input", "items": [{"type": "text", "text": "记住我喜欢简短"}]})

        # CLI 用户侧:ls 列 pending;accept 翻转(跨进程写同一份文件)。
        listed = run_cli(sandbox, "preference", "ls")
        assert listed.returncode == 0, listed.stderr
        assert "verbosity" in listed.stdout and "pending" in listed.stdout, listed.stdout
        accepted = run_cli(sandbox, "preference", "accept", "verbosity")
        assert accepted.returncode == 0, accepted.stderr
        assert "accepted" in accepted.stdout, accepted.stdout

        # 同会话下一回合:pre_loop 每 turn 重读 → 注入(快照可变段回归)。
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "再回显"}]})
    system = _system_text(_echo_payload(events))
    assert "## 用户偏好(从使用中学习,已确认)" in system, (
        f"accept 后下一回合应注入偏好段:{system[-400:]}"
    )
    assert "- verbosity: concise" in system, f"条目缺失:{system[-400:]}"

    # CLI 状态机:reject 不再学习、forget 删除(字段级落盘)。
    assert run_cli(sandbox, "preference", "reject", "verbosity").returncode == 0
    state = json.loads((sandbox.home / ".zhuye" / "preferences.json").read_text())
    assert state["prefs"]["verbosity"]["status"] == "rejected", state
    assert run_cli(sandbox, "preference", "forget", "verbosity").returncode == 0
    state = json.loads((sandbox.home / ".zhuye" / "preferences.json").read_text())
    assert "verbosity" not in state.get("prefs", {}), state


def test_并发拒绝不同偏好均保留(sandbox) -> None:
    """多个 CLI 进程并发更新偏好时不能覆盖其他人的拒绝。"""
    from concurrent.futures import ThreadPoolExecutor

    require_binary()
    path = sandbox.home / ".zhuye" / "preferences.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"prefs": {
        f"key-{i}": {"key": f"key-{i}", "value": "value", "observations": 1,
                     "status": "active", "evidence": []}
        for i in range(12)
    }}))
    with ThreadPoolExecutor(max_workers=12) as pool:
        results = list(pool.map(lambda i: run_cli(sandbox, "preference", "reject", f"key-{i}"), range(12)))
    assert all(result.returncode == 0 for result in results), [result.stderr for result in results]
    state = json.loads(path.read_text())["prefs"]
    assert len(state) == 12
    assert all(entry["status"] == "rejected" for entry in state.values()), state
