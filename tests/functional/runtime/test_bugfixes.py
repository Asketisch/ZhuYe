"""能力覆盖层 · 缺陷修复回归。

直接驱动 `zhuye serve` / `zhuye` CLI 原始 wire,断言到**字段级**。覆盖:
- 迭代 / token 预算耗尽且零文本 → error 事件 `iteration_budget_exhausted` /
  `token_budget_exhausted`(强制收口产出了文本则不误报);
- `ZHUYE_HOME` 重定向 config.toml 读取路径(配置隔离);
- `[active] tools` / `[active] disallowed_tools` 主 agent 工具裁切;
- 提示词覆盖 `system.plan-mode = off` → core prompt 不再含 Plan Mode 段;
- mock 脚本配置错误显性化(全部行解析失败 / 路径不存在 → `INVALID_REQUEST`);
- mock 无脚本回退文案自带「mock 固定回复」可辨识标记。

`ZHUYE_MODEL` 的 provider 前缀剥离与 base_url 版本段拼接分别落在
config / llm 的 crate 单测 —— CLI 面不展示解析后模型、
serve 离线路径打不到真实网关,功能层无观测点。

运行:tests/run_all.sh functional,或
  ZHUYE_BIN=... python3 -m pytest tests/functional/test_bugfixes.py -v
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from wire import Sandbox, ServeSession, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")


@pytest.mark.parametrize("model,configured,expected", [
    ("gpt-4o", None, 16384),
    ("gpt-4-turbo", None, 4096),
    ("gpt-4o", 777, 777),
    ("gpt-4o-future", None, None),
    ("o3-mini", None, 32768),
    ("o3-mini", 777, 777),
    ("gpt-4", None, "chinese"),
])
def test_模型输出预算实际请求字段(sandbox, serve_session, model, configured, expected) -> None:
    """真实 serve 经本地网关发送模型对应的输出预算,显式配置优先。"""
    require_binary()
    received = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            received.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            body = (b'data: {"id":"test","model":"test","choices":[{"index":0,'
                    b'"delta":{"content":"ok"},"finish_reason":"stop"}]}\n\n'
                    b'data: [DONE]\n\n')
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        limit = f"max_tokens = {configured}\n" if configured is not None else ""
        sandbox.write_config(
            f'\n[active]\nprovider = "openai"\n[openai]\napi_key = "test"\n'
            f'base_url = "http://127.0.0.1:{server.server_port}"\n{limit}'
        )
        with serve_session(env={"ZHUYE_MODEL": f"openai/{model}"}) as session:
            user_text = "中" * 3000 if expected == "chinese" else "hi"
            events = session.submit({"type": "user_input", "items": [{"type": "text", "text": user_text}]})
        assert next(e for e in events if e["msg"]["type"] == "turn_complete")["msg"]["status"] == "success"
        assert len(received) == 1
        assert received[0]["model"] == model
        field = "max_completion_tokens" if model == "o3-mini" else "max_tokens"
        if expected == "chinese":
            assert 0 < received[0][field] <= 3233
        else:
            assert received[0].get(field) == expected
        if model == "o3-mini":
            assert "max_tokens" not in received[0]
        if expected is None:
            assert "max_tokens" not in received[0]
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


# ── 观测辅助 ─────────────────────────────────────────────────────────────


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


def _request_echo_payload(events: list[dict[str, Any]]) -> dict[str, Any]:
    """从 mock 的 request_echo 回复文本里解析观测快照。"""
    text = _agent_text(events)
    assert text, "request_echo 应回复一段 JSON 文本"
    return json.loads(text)


def _errors_of(events: list[dict[str, Any]], all_events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """收集某 submission 的 error 事件(Error 事件挂 submission id)。

    正常路径 error 已在 `events`(按 sub id 分桶)里;兼容 serve 把
    error 发成全局事件(id="")的历史形态,故同时扫 all_events。
    """
    ids = {ev.get("id") for ev in events}
    merged = {id(ev): ev for ev in events}
    out: list[dict[str, Any]] = []
    for ev in all_events:
        if ev.get("msg", {}).get("type") != "error":
            continue
        if ev.get("id") in ids or ev.get("id") == "":
            if id(ev) not in merged:
                out.append(ev)
    return [ev for ev in events if ev.get("msg", {}).get("type") == "error"] + out


# ── 预算耗尽显性化 ───────────────────────────────────────────────────────


def test_迭代预算耗尽零文本_发_iteration_budget_exhausted(
    serve_session, mock_script
) -> None:
    """预算 1、脚本两行连续工具调用 → 强制收口轮拿到的是
    工具调用(零文本)→ turn 不得再伪装成「正常空回复」,必须在
    turn_complete 之前发一条 code=iteration_budget_exhausted 的 error 事件。
    """
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"echo","args":{"text":"x"}}',
            '{"type":"tool_call","name":"echo","args":{"text":"y"}}',
        ]
    )
    with serve_session(
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script), "ZHUYE_MAX_ITERATIONS": "1"}
    ) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        errors = _errors_of(events, s.all_events())
        assert errors, "预算耗尽且零文本必须发 error 事件"
        err = errors[0]["msg"]
        assert err["code"] == "iteration_budget_exhausted", f"字段级断言: {err}"
        assert "迭代预算耗尽" in err["message"], err
        assert err["details"]["iterations"] >= 1, err
        # error 必须先于 turn_complete(上层先抛异常再收尾)。
        types = [e["msg"]["type"] for e in events]
        assert "turn_complete" in types, f"应有 turn_complete 收尾: {types}"
        assert "error" in types, f"error 事件应挂在该 submission 上: {types}"
        assert types.index("error") < types.index("turn_complete"), types
        # turn_complete.status = max_iterations(既有语义不变)。
        tc = next(e for e in events if e["msg"]["type"] == "turn_complete")
        assert tc["msg"]["status"] == "max_iterations"


def test_token预算耗尽零文本_发_token_budget_exhausted(
    serve_session, mock_script
) -> None:
    """token 预算 1、脚本一行工具调用(usage 4 token)→
    budget_exceeded 且零文本 → error 事件 token_budget_exhausted。"""
    require_binary()
    script = mock_script(['{"type":"tool_call","name":"echo","args":{"text":"x"}}'])
    with serve_session(
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script), "ZHUYE_TOKEN_BUDGET": "1"}
    ) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        errors = _errors_of(events, s.all_events())
        assert errors, "token 预算耗尽且零文本必须发 error 事件"
        assert errors[0]["msg"]["code"] == "token_budget_exhausted", errors[0]["msg"]
        tc = next(
            (e for e in events if e["msg"]["type"] == "turn_complete"), None
        )
        assert tc is not None and tc["msg"]["status"] == "token_budget_exceeded"


def test_resume保留会话token预算(serve_session, mock_script, sandbox) -> None:
    """恢复会话必须应用与新会话相同的 token 上限。"""
    from wire import rollout_thread_id

    with serve_session(env=sandbox.mock_env(mock_script(['{"type":"text","text":"initial"}']))) as first:
        first.submit({"type": "user_input", "items": [{"type": "text", "text": "开始"}]})
        thread_id = rollout_thread_id(sandbox.home)
    sandbox.write_config('\n[token_budget]\nsession_total_tokens = 1\n')
    steps = ['{"type":"tool_call","name":"echo","args":{"text":"must-not-run"}}',
             '{"type":"text","text":"done"}']
    with serve_session(args=["--resume", thread_id], env=sandbox.mock_env(mock_script(steps))) as resumed:
        events = resumed.submit({"type": "user_input", "items": [{"type": "text", "text": "继续"}]})
    complete = next(e["msg"] for e in events if e["msg"]["type"] == "turn_complete")
    assert complete["status"] == "token_budget_exceeded", events
    # 模型流可能已发起工具调用，但预算检查必须阻止工具执行和完成回执。
    assert not any(e["msg"]["type"] == "tool_call_end" for e in events), events


def test_预算耗尽但有最终答案_不误报_error(serve_session, mock_script) -> None:
    """反向守护:预算耗尽但强制收口轮产出了文本(合法完成)→
    **不得**发 error 事件(避免把正常收口当故障)。"""
    require_binary()
    script = mock_script(
        [
            '{"type":"tool_call","name":"echo","args":{"text":"x"}}',
            '{"type":"text","text":"final answer here"}',
        ]
    )
    with serve_session(
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script), "ZHUYE_MAX_ITERATIONS": "1"}
    ) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        errors = _errors_of(events, s.all_events())
        assert not errors, "收口成功(文本非空)不应发 error 事件"
        assert _agent_text(events).strip() != ""


# ── ZHUYE_HOME 配置隔离 ─────────────────────────────────────────────────


def test_ZHUYE_HOME_重定向_config_toml(sandbox: Sandbox, tmp_path) -> None:
    """`ZHUYE_HOME` 目录下的 config.toml 必须被 config show /
    serve 读到(与 session-notes 同一套语义),不再读 $HOME/.zhuye。"""
    require_binary()
    # ZHUYE_HOME 目录:自带一份带独特标记值的 config.toml。
    zh_home = tmp_path / "zh-home"
    zh_home.mkdir()
    (zh_home / "config.toml").write_text(
        "[hooks]\nenabled = []\n\n[compact]\ntrigger_tokens = 7777\n"
    )
    # 隔离 $HOME 的 config.toml 用不同值(证明读的是 ZHUYE_HOME 那份)。
    sandbox.write_config("\n[compact]\ntrigger_tokens = 1111\n")

    out = run_cli(
        sandbox, "config", "show", env={"ZHUYE_HOME": str(zh_home)}, timeout=60
    )
    assert out.returncode == 0, f"config show 失败: {out.stderr[:400]}"
    assert "7777" in out.stdout, (
        f"config show 应读 $ZHUYE_HOME/config.toml(含 trigger_tokens=7777);"
        f"实得: {out.stdout[:600]}"
    )
    assert "1111" not in out.stdout, "不得再读 $HOME/.zhuye/config.toml"


# ── [active] 工具裁切 ───────────────────────────────────────────────────


def _register_and_probe(serve_session, mock_script, tool: str = "get_weather") -> dict[str, Any]:
    """注册一个远程工具,用 request_echo 探测引擎实际发给模型的工具集。"""
    script = mock_script(['{"type":"request_echo"}'])
    s = serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)})
    # register_tools 无回执(T3 同款 fire-and-forget);serve 按 stdin
    # FIFO 处理,先于后续 user_input 生效。
    s.send(
        {
            "type": "register_tools",
            "tools": [
                {
                    "name": tool,
                    "description": "probe tool",
                    "parameters": {"type": "object", "properties": {}},
                }
            ],
        },
    )
    events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
    return _request_echo_payload(events)


def test_active_tools_白名单裁掉内置工具(serve_session, mock_script, sandbox) -> None:
    """`[active] tools = ["get_weather"]` → 引擎发给模型的工具集
    只剩白名单内的工具(16 个内置工具不再随行)。"""
    require_binary()
    sandbox.write_config('\n[active]\ntools = ["get_weather"]\n')
    payload = _register_and_probe(serve_session, mock_script)
    tools = payload["tools"]
    assert tools == ["get_weather"], f"白名单应裁到只剩 get_weather: {tools}"
    assert "bash" not in tools and "write" not in tools, tools


def test_active_tools_白名单无匹配时模型不见其他工具(serve_session, mock_script, sandbox) -> None:
    """白名单无匹配时必须发送空工具集，不能回退暴露全部已注册工具。"""
    require_binary()
    sandbox.write_config('\n[active]\ntools = ["not_registered"]\n')
    payload = _register_and_probe(serve_session, mock_script)
    assert payload["tools"] == [], payload


def test_active_disallowed_tools_黑名单排除(serve_session, mock_script, sandbox) -> None:
    """`[active] disallowed_tools = ["bash"]` → bash 从模型可见
    工具集中消失,其余(如 read)保留。"""
    require_binary()
    sandbox.write_config('\n[active]\ndisallowed_tools = ["bash"]\n')
    payload = _register_and_probe(serve_session, mock_script)
    tools = payload["tools"]
    assert "bash" not in tools, f"黑名单工具不得出现: {tools}"
    assert "read" in tools, f"未列入黑名单的工具应保留: {tools}"
    assert "get_weather" in tools, f"客户端注册的远程工具应保留: {tools}"


def test_无配置时内置工具仍默认暴露(serve_session, mock_script) -> None:
    """向后兼容:不写 [active] 工具配置 → 行为与此前一致(内置
    工具全量暴露)。"""
    require_binary()
    payload = _register_and_probe(serve_session, mock_script)
    tools = payload["tools"]
    assert "bash" in tools and "read" in tools, f"默认应含内置工具: {tools}"
    assert "get_weather" in tools, f"远程工具应在场: {tools}"


# ── Plan Mode 段可关闭 ─────────────────────────────────────────────────


def test_plan_mode提示词可经覆盖关闭(serve_session, mock_script, sandbox) -> None:
    """`~/.zhuye/prompts/default.md` 把 `## system.plan-mode` 覆盖为
    `off` → 引擎发出的 system prompt 不再含 `## Plan Mode` 规则段;
    自定义 `## system.main` 全文生效。"""
    require_binary()
    prompts = sandbox.home / ".zhuye" / "prompts"
    prompts.mkdir(parents=True, exist_ok=True)
    (prompts / "default.md").write_text(
        "## system.main\n你是金融预测分析师(自定义 persona)。\n\n"
        "## system.plan-mode\noff\n\n"
        "## runtime.active-mode\noff\n"
    )
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        payload = _request_echo_payload(events)
    # 只断言 core 块(system[0]):ephemeral 的 Active Tools 清单合法地
    # 含 ExitPlanMode 工具名,不属于 的规则段范畴。
    assert payload["system"], "system 块不应为空"
    core_text = payload["system"][0]
    assert "金融预测分析师" in core_text, "自定义 system.main 应生效"
    assert "## Plan Mode" not in core_text, (
        f"plan-mode=off 后不得残留 Plan Mode 段: {core_text[:500]}"
    )
    assert "ExitPlanMode" not in core_text, "Plan Mode 指引应整体消失"


def test_未关闭时Plan_Mode段仍在(serve_session, mock_script) -> None:
    """向后兼容:不写覆盖 → Plan Mode 规则段保持既有行为。"""
    require_binary()
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        payload = _request_echo_payload(events)
    core_text = payload["system"][0]
    assert "## Plan Mode" in core_text, "默认行为不变:Plan Mode 段仍在 core 块"


# ── mock 脚本配置错误显性化 ────────────────────────────────────────────


def test_mock脚本全部行解析失败_报_INVALID_REQUEST(
    serve_session, mock_script, tmp_path
) -> None:
    """脚本文件存在但全部行字段名写错 → 首次模型调用显式发
    code=INVALID_REQUEST 的 error 事件(不再静默回退固定回复)。"""
    require_binary()
    bad = tmp_path / "bad-script.jsonl"
    bad.write_text('{"tool":"echo","arguments":{"a":1}}\n')
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(bad)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        errors = _errors_of(events, s.all_events())
        assert errors, "全部行解析失败必须报错"
        err = errors[0]["msg"]
        assert err["code"] == "INVALID_REQUEST", f"字段级断言: {err}"
        assert "全部无法解析" in err["message"], err


def test_mock脚本路径不存在_报_INVALID_REQUEST(serve_session, tmp_path) -> None:
    """ZHUYE_MOCK_SCRIPT 指向不存在的路径 → 同样显式报错。"""
    require_binary()
    missing = tmp_path / "missing.jsonl"
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(missing)}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        errors = _errors_of(events, s.all_events())
        assert errors, "路径不存在必须报错"
        assert errors[0]["msg"]["code"] == "INVALID_REQUEST", errors[0]["msg"]
        assert "读取失败" in errors[0]["msg"]["message"], errors[0]["msg"]


# ── mock 默认回复可辨识 ────────────────────────────────────────────────


def test_无脚本时默认回复自带mock标记(serve_session) -> None:
    """未配置脚本 → 回退文案必须自带「mock 固定回复」标记,
    与真实回复可区分(离线测试不再假绿)。"""
    require_binary()
    with serve_session(env={"ZHUYE_MODEL": "mock"}) as s:
        events = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]})
        text = _agent_text(events)
    assert "mock 固定回复" in text, f"默认回复应带可辨识标记: {text}"


# `ZHUYE_MODEL` 的 provider 前缀剥离落在 `config` crate 单测:
# `strip_known_provider_prefix`(前缀剥离矩阵)与 `resolve_model_inner`
# 注入 env 的组合断言(见该 crate 的测试)。


def test_提示词与agent定义遵循数据目录(serve_session, mock_script, sandbox) -> None:
    """用户提示词和 agent 定义从对应 ZHUYE_HOME 加载，切换目录后不串用。"""
    require_binary()
    home_a = sandbox.cwd / "prompt-home-a"
    home_b = sandbox.cwd / "prompt-home-b"
    for home in (home_a, home_b):
        home.mkdir()
        (home / "config.toml").write_text('[hooks]\nenabled = []\n')
    prompts = home_a / "prompts"
    prompts.mkdir()
    (prompts / "default.md").write_text('## system.main\nonly-data-a-prompt\n')
    agents = home_a / "agents"
    agents.mkdir()
    (agents / "isolated.md").write_text('---\nname: isolated\ndescription: 隔离测试\n---\nonly-data-a-agent\n')
    default_prompts = sandbox.home / ".zhuye/prompts"
    default_prompts.mkdir(parents=True)
    (default_prompts / "default.md").write_text('## system.main\nlegacy-home-prompt\n')
    script = mock_script(['{"type":"request_echo"}'])
    for home, expected, forbidden in [(home_a, "only-data-a-prompt", "legacy-home-prompt"),
                                      (home_b, None, "only-data-a-prompt")]:
        with serve_session(env=sandbox.mock_env(script, ZHUYE_HOME=str(home))) as session:
            events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "测试提示词"}]})
        text = "\n".join(_request_echo_payload(events)["system"])
        assert forbidden not in text and "legacy-home-prompt" not in text
        if expected:
            assert expected in text
    for home, should_find in [(home_a, True), (home_b, False)]:
        with serve_session(args=["--agent", "isolated"], env=sandbox.mock_env(script, ZHUYE_HOME=str(home))) as session:
            events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "测试代理"}]})
        text = "\n".join(_request_echo_payload(events)["system"])
        assert ("only-data-a-agent" in text) is should_find


def test_工作区与用户级斜杠命令共存且serve保留submission_id(serve_session, mock_script, sandbox) -> None:
    """回归:工作区 `.zhuye/commands` 不得被后扫描的 `$ZHUYE_HOME/commands` 覆盖,
    同名命令以工作区优先;且 serve 展开斜杠命令与 `/prompt` 时保留客户端原始 submission id。"""
    require_binary()
    ws_cmds = sandbox.cwd / ".zhuye" / "commands"
    ws_cmds.mkdir(parents=True, exist_ok=True)
    (ws_cmds / "ws_cmd.md").write_text("WS_CMD_MARKER:$ARGUMENTS\n", encoding="utf-8")
    (ws_cmds / "shared_cmd.md").write_text("WS_SHARED_PRIORITY\n", encoding="utf-8")

    home_cmds = sandbox.home / ".zhuye" / "commands"
    home_cmds.mkdir(parents=True, exist_ok=True)
    (home_cmds / "home_cmd.md").write_text("HOME_CMD_MARKER:$1\n", encoding="utf-8")
    (home_cmds / "shared_cmd.md").write_text("HOME_SHARED_SHADOWED\n", encoding="utf-8")

    script = mock_script([
        '{"type":"request_echo"}',
        '{"type":"request_echo"}',
        '{"type":"request_echo"}',
    ])
    with serve_session(env=sandbox.mock_env(script)) as s:
        s.send({"type": "user_input", "items": [{"type": "text", "text": "/ws_cmd alpha-arg"}]}, sub_id="sub-ws-cmd-1")
        ev_ws = s.collect("sub-ws-cmd-1")

        s.send({"type": "user_input", "items": [{"type": "text", "text": "/home_cmd beta-arg"}]}, sub_id="sub-home-cmd-2")
        ev_home = s.collect("sub-home-cmd-2")

        s.send({"type": "user_input", "items": [{"type": "text", "text": "/shared_cmd"}]}, sub_id="sub-shared-cmd-3")
        ev_shared = s.collect("sub-shared-cmd-3")

        s.send({"type": "user_input", "items": [{"type": "text", "text": "/prompt"}]}, sub_id="sub-prompt-slash-4")
        ev_prompt = s.collect("sub-prompt-slash-4")

    assert all(e.get("id") in ("", "sub-ws-cmd-1") for e in ev_ws)
    assert "WS_CMD_MARKER:alpha-arg" in json.dumps(_request_echo_payload(ev_ws)["messages"], ensure_ascii=False)
    assert "HOME_CMD_MARKER:beta-arg" in json.dumps(_request_echo_payload(ev_home)["messages"], ensure_ascii=False)
    shared_msgs = json.dumps(_request_echo_payload(ev_shared)["messages"], ensure_ascii=False)
    assert "WS_SHARED_PRIORITY" in shared_msgs and "HOME_SHARED_SHADOWED" not in shared_msgs
    prompt_list_evts = [e for e in ev_prompt if (e.get("msg") or {}).get("type") == "prompt_list"]
    assert prompt_list_evts and prompt_list_evts[0].get("id") == "sub-prompt-slash-4"


def test_PostToolUseFailure对Io错误正常派发且遵守matcher(serve_session, mock_script, sandbox) -> None:
    """回归:`ToolError::Io` 在外部命令式 `PostToolUseFailure` 钩子中正常序列化并传入 stdin,
    且 `matcher` 按工具名过滤不相关工具的失败。"""
    require_binary()
    plug_dir = sandbox.cwd / "postfail-plug"
    plug_dir.mkdir(parents=True, exist_ok=True)
    capture_path = sandbox.cwd / "captured-postfail.jsonl"
    hooks_json = {
        "hooks": {
            "PostToolUseFailure": [
                {
                    "matcher": "read",
                    "hooks": [
                        {
                            "type": "command",
                            "timeout": 10,
                            "command": f"cat >> '{capture_path}'; printf '\\n' >> '{capture_path}'",
                        }
                    ],
                }
            ]
        }
    }
    (plug_dir / "hooks.json").write_text(json.dumps(hooks_json), encoding="utf-8")
    (plug_dir / "plugin.toml").write_text(
        'name = "postfail"\nversion = "0.1.0"\ndescription = "postfail test"\nhooks = "./hooks.json"\n',
        encoding="utf-8",
    )
    res = run_cli(sandbox, "plugin", "install", str(plug_dir))
    assert res.returncode == 0, res.stderr

    script = mock_script([
        # 1) write 写受保护目录 .git/config 失败(PermissionDenied),但工具名不为 read → matcher 应跳过
        '{"type":"tool_call","name":"write","args":{"path":".git/config","content":"x"}}',
        # 2) read 读不存在文件失败(ToolError::Io)且工具名命中 read → 应触发并写入 JSON
        '{"type":"tool_call","name":"read","args":{"path":"missing_io_target.txt"}}',
        '{"type":"text","text":"done"}',
    ])
    with serve_session(args=["--plugin", "postfail@inline"], env=sandbox.mock_env(script)) as s:
        s.wait_global(lambda e: (e.get("msg") or {}).get("type") == "plugin_loaded", timeout=10.0)
        s.submit({"type": "user_input", "items": [{"type": "text", "text": "触发失败钩子"}]})

    assert capture_path.is_file(), "PostToolUseFailure(read/Io) 应触发并写入捕获文件"
    lines = [json.loads(line) for line in capture_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert len(lines) == 1, f"matcher='read' 应只捕获 read 一次失败,实际: {lines}"
    evt = lines[0]
    assert evt["kind"] == "post_tool_use_failure"
    assert evt["tool"] == "read"
    assert evt["error"]["type"] == "io"
    assert isinstance(evt["error"].get("message"), str) and len(evt["error"]["message"]) > 0


@pytest.mark.skipif(__import__("os").name == "nt", reason="命令式 hook 使用 sh")
def test_Stop自动快照使用当前工作区(serve_session, mock_script, sandbox) -> None:
    """切换 worktree 后 Stop hook 收到的 workspace 必须指向当前工作区，且无工作区时保持 fail-open。"""
    import shlex
    import subprocess
    from pathlib import Path
    from wire import ROOT, ZHUYE_BIN

    require_binary()
    exe_ext = ".exe" if __import__("sys").platform == "win32" else ""
    hook_candidates = [
        ZHUYE_BIN.parent / f"mock_plugin_hook{exe_ext}",
        ROOT / "target" / "debug" / f"mock_plugin_hook{exe_ext}",
        ROOT / "target" / "release" / f"mock_plugin_hook{exe_ext}",
    ]
    mock_hook = next((p for p in hook_candidates if p.is_file()), None)
    assert mock_hook is not None, f"缺少 mock_plugin_hook: {[str(c) for c in hook_candidates]}"

    def git(root, *args):
        return subprocess.run(["git", *args], cwd=root, capture_output=True, text=True, check=True).stdout.strip()
    git(sandbox.cwd, "init", "-q")
    git(sandbox.cwd, "config", "user.email", "test@localhost")
    git(sandbox.cwd, "config", "user.name", "test")
    (sandbox.cwd / "seed.txt").write_text("seed")
    git(sandbox.cwd, "add", "seed.txt")
    git(sandbox.cwd, "commit", "-qm", "initial")
    root_head = git(sandbox.cwd, "rev-parse", "HEAD")
    (sandbox.cwd / "root-only.txt").write_text("leave uncommitted")

    # 无 workspace 字段输入时 fail-open 放行（stdout 为 allow 且退出码 0，不触碰仓库提交）。
    missing = subprocess.run([str(mock_hook)], cwd=sandbox.cwd, input='{"kind":"stop"}', text=True, capture_output=True, check=True)
    assert json.loads(missing.stdout)["decision"] == "allow"
    assert git(sandbox.cwd, "rev-parse", "HEAD") == root_head

    record_file = sandbox.home / "stop-workspace-record.jsonl"
    plug = sandbox.home / "checkpoint-plugin"
    plug.mkdir()
    (plug / "plugin.toml").write_text('name = "cpcheck"\nversion = "0.1.0"\nhooks = "./hooks.json"\n')
    (plug / "hooks.json").write_text(json.dumps({"hooks": {"Stop": [{"hooks": [
        {"type": "command", "command": shlex.quote(str(mock_hook)), "timeout": 15}
    ]}]}}))
    installed = run_cli(sandbox, "plugin", "install", str(plug))
    assert installed.returncode == 0, installed.stderr
    worktree = sandbox.home / "worktree"
    script = mock_script([
        json.dumps({"type": "tool_call", "name": "EnterWorktree", "args": {"branch": "cp-target", "path": str(worktree)}}),
        json.dumps({"type": "tool_call", "name": "write", "args": {"path": "only-worktree.txt", "content": "checkpoint me"}}),
        '{"type":"text","text":"done"}',
    ])
    env = sandbox.mock_env(script, ZHUYE_MOCK_HOOK_RECORD=str(record_file))
    with serve_session(args=["--plugin", "cpcheck@inline"], env=env) as session:
        session.wait_global(lambda e: e.get("msg", {}).get("type") == "plugin_loaded", timeout=10)
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "创建工作树并写入"}]})
    ends = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"]
    assert len(ends) == 2 and all(not e["is_error"] for e in ends), ends
    assert git(sandbox.cwd, "rev-parse", "HEAD") == root_head
    assert (sandbox.cwd / "root-only.txt").read_text() == "leave uncommitted"
    assert (worktree / "only-worktree.txt").read_text() == "checkpoint me"
    assert record_file.is_file(), f"Stop hook 未触发写记录: {record_file}"
    records = [json.loads(line) for line in record_file.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert records and records[-1]["event"]["kind"] == "stop", records
    assert Path(records[-1]["event"]["workspace"]).resolve() == worktree.resolve(), records[-1]


@pytest.mark.skipif(__import__("os").name == "nt", reason="命令式 hook 使用 sh")
def test_hook错误输出跨UTF8边界不终止会话(serve_session, mock_script, sandbox) -> None:
    """外部 hook 失败时的多字节错误摘要不会使执行任务 panic。"""
    require_binary()
    plug = sandbox.home / "unicode-hook"
    plug.mkdir()
    (plug / "plugin.toml").write_text('name = "unicodehook"\nversion = "0.1.0"\nhooks = "./hooks.json"\n')
    command = "printf '%s' '" + "x" * 199 + "中文错误' >&2; exit 1"
    (plug / "hooks.json").write_text(json.dumps({"hooks": {"PreToolUse": [{"matcher": "echo", "hooks": [
        {"type": "command", "command": command, "timeout": 10}
    ]}]}}))
    installed = run_cli(sandbox, "plugin", "install", str(plug))
    assert installed.returncode == 0, installed.stderr
    script = mock_script([
        '{"type":"tool_call","name":"echo","args":{"text":"test"}}',
        '{"type":"text","text":"continued"}',
    ])
    with serve_session(args=["--plugin", "unicodehook@inline"], env=sandbox.mock_env(script)) as session:
        session.wait_global(lambda e: e.get("msg", {}).get("type") == "plugin_loaded", timeout=10)
        events = session.submit({"type": "user_input", "items": [{"type": "text", "text": "执行"}]})
    ends = [e["msg"] for e in events if e["msg"].get("type") == "tool_call_end"]
    assert len(ends) == 1 and ends[0]["is_error"] is True, ends
    assert "x" * 199 in json.dumps(ends[0]["output"], ensure_ascii=False)
    assert any(e["msg"].get("type") == "turn_complete" for e in events), events
