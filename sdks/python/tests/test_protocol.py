"""zhuye Python SDK 测试:用本地 Node "mock serve" 驱动协议。

不依赖真 `zhuye` 二进制 —— mock 子进程用 Node 简单回显 JSONL,
覆盖 SDK 的协议回路(handshake / submit / prompt / register_tool /
shutdown)。
"""

from __future__ import annotations

import json
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import threading
import time
from typing import Any

import pytest

from zhuye import ZhuyeAgent, ZhuyeAgentOptions, ToolOutput, ContentBlock


def test_global_event_spool_preserves_order_and_reclaims_disk() -> None:
    from zhuye.agent import _GlobalEventQueue

    events = _GlobalEventQueue()
    expected = [{"id": "", "msg": {"type": "future_event", "index": i, "payload": "中" * 500}} for i in range(500)]
    for event in expected:
        events.put(event)
    events.put(None)
    assert [events.get(timeout=1) for _ in expected] == expected
    assert events._write_offset == 0
    assert events._file.seek(0, 2) == 0
    assert events.get(timeout=1) is None
    assert events.get(timeout=1) is None


def test_global_event_spool_timeout_and_write_failure() -> None:
    from zhuye.agent import _GlobalEventQueue

    events = _GlobalEventQueue()
    with pytest.raises(queue.Empty):
        events.get(timeout=0)
    events._file.close()
    events.put({"id": "", "msg": {"type": "approval_request"}})
    with pytest.raises(OSError, match="缓冲写入失败"):
        events.get(timeout=1)


def test_global_event_spool_reclaims_consumed_prefix_before_empty() -> None:
    from zhuye.agent import _GlobalEventQueue

    events = _GlobalEventQueue()
    payload = "a" * 20000
    expected = [{"id": "", "msg": {"type": "future", "i": i, "payload": payload}} for i in range(120)]
    for event in expected:
        events.put(event)
    for event in expected[:90]:
        assert events.get(timeout=1) == event
    assert 0 < events._write_offset < len(expected) * len(payload) // 2
    assert [events.get(timeout=1) for _ in expected[90:]] == expected[90:]


def test_共享事件样本与未知字段完整透传() -> None:
    """公共样本从真实 SDK 读循环进入全局事件队列,字段和值保持不变。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node 不可用")
    samples = json.loads((Path(__file__).resolve().parents[3] / "tests/contracts/events.json").read_text())["events"]
    events = [dict(value, future_field={"version": 2}) for key, value in samples.items()
              if key not in ("tool_execution_request", "hook_invocation_request")]
    full = json.loads((Path(__file__).resolve().parents[3] / "tests/contracts/events_full.json").read_text())
    events.extend(v for k, v in full.items() if k not in ("tool_execution_request", "hook_invocation_request"))
    events.append({"type": "future_event", "payload": {"version": 2}})
    script = r"""
const corpus = JSON.parse(process.argv[1]);
console.log(JSON.stringify({id:'',msg:{type:'session_configured'}}));
const rl = require('node:readline').createInterface({input:process.stdin});
rl.on('line', line => {
  const sub = JSON.parse(line);
  if (sub.op.type === 'shutdown') { process.exit(0); return; }
  for (const msg of corpus) console.log(JSON.stringify({id:'',msg}));
  console.log(JSON.stringify({id:sub.id,msg:{type:'submission_closed'}}));
});
"""
    proc = subprocess.Popen([node, "-e", script, json.dumps(events)], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=10)
    try:
        assert agent.next_global_event(timeout_secs=5)["msg"]["type"] == "session_configured"
        list(agent.submit_op({"type": "inject_corpus"}))  # type: ignore[arg-type]
        actual = [agent.next_global_event(timeout_secs=5)["msg"] for _ in events]
        assert actual == events
    finally:
        agent.close()


MOCK_SERVE_JS = r"""
// 必须用 console.log (sync flush); process.stdout.write 是 async flush,
// 在 Node 上会让 Python readline() 在 pipe EOF 之前拿不到任何数据。
console.log(JSON.stringify({
  id: '',
  msg: {
    type: 'session_configured',
    session_id: 'mock-session',
    model: 'mock/mock-1',
    provider: 'mock',
    approval_policy: 'auto',
    sandbox_policy: 'workspace_only',
  },
}));
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
// 未收到 shutdown 就关闭 stdin 属于异常退出,用于验证客户端关闭流程。
rl.on('close', () => process.exit(23));
rl.on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  const opType = sub.op && sub.op.type;
  if (opType === 'shutdown') {
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'shutdown_complete' } }));
    process.exit(0);
    return;
  }
  if (opType === 'register_tools') {
    return;
  }
  // 测试注入:让 mock 以指定 submission id emit 一条事件(模拟
  // core 下发的 tool_execution_request 等),用于验证 SDK 侧路由与回执。
  if (opType === 'inject_event') {
    console.log(JSON.stringify({ id: sub.id, msg: sub.op.event }));
    return;
  }
  // v1.x:additive Op(RescanExtensions)—— 回新事件 + 收尾,
  // 验证 SDK 对新增 Op/事件的双向透传。
  if (opType === 'rescan_extensions') {
    const skills = sub.op.skills ? 12 : 0;
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'extensions_rescanned', skills, commands: false },
    }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'submission_closed' } }));
    return;
  }
  // v1.x:side-channel 查询 Op(非 turn)—— 回 status 快照后收尾。
  if (opType === 'query_side_channels') {
    console.log(JSON.stringify({
      id: sub.id, msg: {
        type: 'side_channel_status', channels: [
          { id: 'side-00000001', agentName: 'a', prompt: 'p',
            startedAtMs: 1, status: 'running', durationMs: null },
        ],
      },
    }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'submission_closed' } }));
    return;
  }
  // 测试回执:把客户端写回的 ToolOutput 以全局事件(id='')回显,
  // 供测试断言 SDK 确实调用了本地 handler 并写入了正确回执。
  // 注:回执 submission 的 id 是 SDK 新生成的 uuid(无监听者),
  // 故 echo 走全局事件通道。
  if (opType === 'tool_execution_response') {
    console.log(JSON.stringify({
      id: '',
      msg: {
        type: 'tool_echo',
        call_id: sub.op.call_id,
        output: sub.op.output,
      },
    }));
    return;
  }
  if (opType === 'user_input' || opType === 'interrupt') {
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'turn_started', turn_id: 't', user_message_id: 'm' },
    }));
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'agent_message_delta', delta: 'mock-reply' },
    }));
    // v1.5 additive 变体:工具参数增量(SDK 应原样透传给客户端)。
    console.log(JSON.stringify({
      id: sub.id, msg: {
        type: 'tool_call_args_delta', call_id: 'c1', delta: '{"text":"pi',
      },
    }));
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'tool_call_output_delta', call_id: 'c1', delta: 'preview', is_stderr: true },
    }));
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'tool_call_end', call_id: 'image-call', is_error: false,
        output: { content: [{ type: 'image', data: [137, 80, 78, 71], mime_type: 'image/png' }], is_error: false, metadata: { future: { nested: [1, 2] } }, elapsed_ms: 0 } },
    }));
    // 未知变体:SDK 不得因不认识而抛错(按未知 type 降级)。
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'some_future_event', payload: { x: 1 } },
    }));
    // v1.x additive 变体:side-channel(WP9)—— 真实新事件名,SDK 原样透传。
    console.log(JSON.stringify({
      id: sub.id, msg: {
        type: 'side_channel_started', kind: 'started', id: 'side-00000001',
        agent_name: 'a', prompt: 'p', started_at_ms: 1,
      },
    }));
    console.log(JSON.stringify({
      id: sub.id, msg: {
        type: 'turn_complete', turn_id: 't', status: 'success',
        usage: { input_tokens: 0, output_tokens: 1 },
      },
    }));
  }
});
"""


def _spawn_mock() -> subprocess.Popen:
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    return subprocess.Popen(
        [node, "-e", MOCK_SERVE_JS],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


@pytest.fixture
def agent() -> ZhuyeAgent:
    proc = _spawn_mock()
    try:
        ag = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=30.0)
    except Exception:
        proc.kill()
        raise
    yield ag
    if not ag._closed:
        ag.close()


def test_prompt_aggregates_deltas(agent: ZhuyeAgent) -> None:
    assert agent.prompt("hi") == "mock-reply"


def test_prompt收到部分回复后断线抛错() -> None:
    """服务进程提前退出时不能将不完整文本当作成功答案。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node 不可用")
    script = """
console.log(JSON.stringify({id:'', msg:{type:'session_configured'}}));
process.stdin.once('data', data => {
  const sub = JSON.parse(data.toString());
  console.log(JSON.stringify({id:sub.id, msg:{type:'agent_message_delta', delta:'部分回复'}}));
  process.exit(0);
});
"""
    proc = subprocess.Popen([node, "-e", script], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5)
    try:
        with pytest.raises(RuntimeError, match="before turn_complete"):
            agent.prompt("你好")
    finally:
        agent.close()


def test_prompt收到部分回复和错误后仍可继续() -> None:
    """客户端不把部分回复当作成功,同一连接还能处理下一轮。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node 不可用")
    script = r"""
console.log(JSON.stringify({id:'', msg:{type:'session_configured'}}));
const readline = require('node:readline');
let count = 0;
readline.createInterface({input:process.stdin}).on('line', line => {
  const sub = JSON.parse(line);
  if (sub.op.type === 'shutdown') {
    console.log(JSON.stringify({id:sub.id, msg:{type:'shutdown_complete'}}));
    process.exit(0);
  } else if (sub.op.type === 'user_input') {
    count++;
    if (count === 1) {
      console.log(JSON.stringify({id:sub.id, msg:{type:'agent_message_delta', delta:'部分回复'}}));
      console.log(JSON.stringify({id:sub.id, msg:{type:'error', code:'SSE_PARSE_ERROR', message:'流中断'}}));
      console.log(JSON.stringify({id:sub.id, msg:{type:'submission_closed'}}));
    } else {
      console.log(JSON.stringify({id:sub.id, msg:{type:'agent_message_delta', delta:'下一轮'}}));
      console.log(JSON.stringify({id:sub.id, msg:{type:'turn_complete', turn_id:'t', status:'success'}}));
    }
  }
});
"""
    proc = subprocess.Popen([node, "-e", script], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5)
    try:
        with pytest.raises(RuntimeError, match="SSE_PARSE_ERROR"):
            agent.prompt("第一轮")
        assert agent.prompt("第二轮") == "下一轮"
    finally:
        agent.close()


def test_register_tool_then_submit_iterates_turn_events(agent: ZhuyeAgent) -> None:
    calls = []

    def handler(args):
        calls.append(args)
        return ToolOutput(
            content=[ContentBlock(type="text", text="x")],
            is_error=False,
            metadata={},
            elapsed_ms=0,
        )

    agent.register_tool("foo", "foo tool", {"type": "object"}, handler)
    events = list(agent.submit("test"))
    types = [ev["msg"]["type"] for ev in events]
    assert "turn_started" in types
    assert "agent_message_delta" in types
    assert types[-1] == "turn_complete"
    # register_tools 被静默接受(无回执事件)。
    assert calls == []


def test_close_sends_shutdown(agent: ZhuyeAgent) -> None:
    # mock 在收到 shutdown 时退出 0,只收到 EOF 时退出 23。
    agent.close()
    agent.close()
    assert agent._closed is True
    assert agent._proc.returncode == 0
    with pytest.raises(RuntimeError, match="agent is closed"):
        agent.submit("closed")


def test_tool_execution_response_handled(agent: ZhuyeAgent) -> None:
    """喂一个全局(id="")的 tool_execution_request:SDK 应在 reader 线程外
    调本地 handler 并写回正确回执(与真实 serve 的 wire 行为一致,
    见 PROTOCOL.md §5)。mock 把回执以全局 `tool_echo` 事件回显供断言。
    """
    received = {}

    def handler(args):
        received.update(args)
        return ToolOutput(
            content=[ContentBlock(type="text", text=f"echo:{args.get('q')}")],
            is_error=False,
            metadata={},
            elapsed_ms=0,
        )

    agent.register_tool("echo", "echo back", {"type": "object"}, handler)
    # 注入 id="" 的全局事件(真实 serve 的远程工具请求即此形态)。
    agent.submit_op(
        {
            "type": "inject_event",
            "event": {
                "type": "tool_execution_request",
                "call_id": "c1",
                "tool": "echo",
                "args": {"q": "hi"},
            },
        },
        submission_id="sub-inject",
    )
    # 等 mock 回显的 tool_echo 入全局队列。
    deadline = time.monotonic() + 5.0
    echo: dict[str, Any] | None = None
    while time.monotonic() < deadline:
        try:
            ev = agent.next_global_event(timeout_secs=0.1)
        except queue.Empty:
            continue
        if ev is not None and ev.get("msg", {}).get("type") == "tool_echo":
            echo = ev
            break
    assert echo is not None, "5s 内未收到 mock 的 tool_echo 回显"
    assert echo["msg"]["call_id"] == "c1"
    assert echo["msg"]["output"]["content"][0]["text"] == "echo:hi"
    assert echo["msg"]["output"]["is_error"] is False
    assert received == {"q": "hi"}


def test_tool_call_args_delta_透传到事件流(agent: ZhuyeAgent) -> None:
    """v1.5:additive 变体 `tool_call_args_delta` 应原样出现在 turn 事件流里。

    协议变更是 additive 也必须同步 SDK —— 客户端要能拿到工具参数增量做
    渐进渲染;字段名保持 snake_case,与 Rust serde 一致。
    """
    events = list(agent.submit("hi"))
    types = [ev["msg"]["type"] for ev in events]
    assert "tool_call_args_delta" in types, f"未见 tool_call_args_delta:{types}"
    d = next(ev["msg"] for ev in events if ev["msg"]["type"] == "tool_call_args_delta")
    assert d["call_id"] == "c1", f"call_id 不对:{d}"
    assert d["delta"] == '{"text":"pi', f"delta 不对:{d}"


def test_工具图片事件透传(agent: ZhuyeAgent) -> None:
    """工具输出图片按原始字节数组透传,不影响事件流收尾。"""
    events = list(agent.submit("hi"))
    end = next(event["msg"] for event in events if event["msg"]["type"] == "tool_call_end")
    assert end["output"]["content"] == [{"type": "image", "data": [137, 80, 78, 71], "mime_type": "image/png"}]
    assert end["output"]["metadata"] == {"future": {"nested": [1, 2]}}
    assert events[-1]["msg"]["type"] == "turn_complete"


def test_未知事件变体降级不崩(agent: ZhuyeAgent) -> None:
    """协议新增变体时,SDK 不得因不认识而抛错(按未知 type 降级)。

    同时覆盖一个**真实**的 v1.x additive 变体(`side_channel_started`,
    WP9),而不只是合成名 —— 新增协议变体必须能被旧 SDK 透传不崩。
    """
    events = list(agent.submit("hi"))
    types = [ev["msg"]["type"] for ev in events]
    assert "some_future_event" in types, f"未知变体应被原样透传:{types}"
    assert "side_channel_started" in types, f"side_channel_started 应被透传:{types}"
    sc = next(ev["msg"] for ev in events if ev["msg"]["type"] == "side_channel_started")
    assert sc["id"] == "side-00000001" and sc["agent_name"] == "a", f"字段应原样:{sc}"
    assert types[-1] == "turn_complete", f"未知变体不应打断收尾:{types}"
    # agent 仍可用。
    assert agent.prompt("hi") == "mock-reply"


def test_side_channel查询Op_状态快照透传(agent: ZhuyeAgent) -> None:
    """`submit_op({"type":"query_side_channels"})`(非 turn)→ mock 回
    `side_channel_status`(channels 数组,camelCase)+ `submission_closed`
    收尾。SDK 对新 Op / 新事件原样透传,迭代器不挂起。

    真二进制层的同型用例见 tests/sdk-python/test_sdk_real_bin.py::K10。
    """
    evs = list(agent.submit_op({"type": "query_side_channels"}))
    types = [ev["msg"]["type"] for ev in evs]
    assert "side_channel_status" in types, f"缺 status 事件:{types}"
    status = next(ev["msg"] for ev in evs if ev["msg"]["type"] == "side_channel_status")
    ch = status["channels"][0]
    assert ch["id"] == "side-00000001" and ch["status"] == "running", f"字段应原样:{ch}"
    assert types[-1] == "submission_closed", f"非 turn Op 应以收尾标记结束:{types}"


def test_rescan_extensions_新增Op_事件透传字段级(agent: ZhuyeAgent) -> None:
    """v1.x additive:`Op::RescanExtensions`(skills 重扫)→
    `extensions_rescanned`(skills 计数 + commands=false)。SDK 对新增
    Op / 新事件原样透传,迭代器不挂起。

    真二进制层的同型用例见 tests/functional/test_v110.py::V11(直接
    发 serve);此处验证 SDK 侧 wire 透传与类型声明一致性。
    """
    evs = list(agent.submit_op({"type": "rescan_extensions", "skills": True, "commands": False}))
    types = [ev["msg"]["type"] for ev in evs]
    assert "extensions_rescanned" in types, f"缺 extensions_rescanned:{types}"
    evt = next(ev["msg"] for ev in evs if ev["msg"]["type"] == "extensions_rescanned")
    assert isinstance(evt["skills"], int) and evt["skills"] >= 0, f"skills 字段:{evt}"
    assert evt["commands"] is False, f"commands 位当前恒 false:{evt}"
    assert types[-1] == "submission_closed", f"非 turn Op 应以收尾标记结束:{types}"

    # 未请求重扫:照常应答(skills=0)。
    evs = list(agent.submit_op({"type": "rescan_extensions", "skills": False, "commands": False}))
    evt = next(ev["msg"] for ev in evs if ev["msg"]["type"] == "extensions_rescanned")
    assert evt["skills"] == 0, f"未请求重扫应回 0:{evt}"

    # 类型声明与 wire 一致。
    from zhuye import protocol

    assert protocol.ExtensionsRescanned.__required_keys__ == {"type"}
    assert protocol.ExtensionsRescanned.__optional_keys__ == {"skills", "commands"}


def test_wire_field_names_stable() -> None:
    """核心 wire 字段名 / 判别符保持 snake_case,与 Rust serde 一致。"""
    sub = {"id": "x", "op": {"type": "user_input", "items": [{"type": "text", "text": "hi"}]}}
    enc = json.dumps(sub)
    assert "user_input" in enc
    assert "UserInput" not in enc


def test_tool_output_wire_format() -> None:
    out = ToolOutput(
        content=[ContentBlock(type="text", text="hi")],
        is_error=False,
        metadata={},
        elapsed_ms=0,
    )
    enc = json.dumps(out)
    assert "is_error" in enc
    assert "elapsed_ms" in enc
    assert "isError" not in enc
    assert "elapsedMs" not in enc

def test_optional_fields_preserve_required_keys() -> None:
    """零依赖类型声明保留必填与可选字段,不依赖 Python 3.11 的 NotRequired。"""
    from zhuye import protocol

    assert protocol.UserInputOp.__required_keys__ == {"type", "items"}
    assert protocol.UserInputOp.__optional_keys__ == {"thread_settings"}
    assert protocol.Submission.__required_keys__ == {"id", "op"}
    assert protocol.Submission.__optional_keys__ == {"client_user_message_id"}
    assert protocol.ThreadSettings.__required_keys__ == set()
    assert protocol.ThreadSettings.__optional_keys__ == {
        "effort", "permission_mode", "model", "approval_policy",
        "sandbox_policy", "max_tool_concurrency", "response_format",
    }
    assert protocol.ErrorEvent.__required_keys__ == {"type", "code", "message"}
    assert protocol.ErrorEvent.__optional_keys__ == {"details"}
    # v1.3 收尾标记:类型层与 TS SDK 的 SubmissionClosed 对齐(此前仅在
    # agent._is_terminal 做字符串判定,联合类型漏了该变体)。
    assert protocol.SubmissionClosed.__required_keys__ == {"type"}
    assert protocol.SubmissionClosed.__optional_keys__ == set()


def test_global_events_and_eof(agent: ZhuyeAgent) -> None:
    """全局事件有公开读取口,EOF 后重复读取也不会挂起。"""
    event = agent.next_global_event(timeout_secs=1)
    assert event["msg"]["type"] == "session_configured"
    with pytest.raises(queue.Empty):
        agent.next_global_event(timeout_secs=0.01)
    agent.close()
    assert agent.next_global_event(timeout_secs=1) is None
    assert agent.next_global_event(timeout_secs=0.01) is None


def test_submission迭代器在断线后重复读取仍结束(agent: ZhuyeAgent) -> None:
    """连接断开后,迭代器后续每次读取都必须立即结束。"""
    events = agent.submit_op({"type": "inject_event", "event": {"type": "progress"}})  # type: ignore[arg-type]
    assert next(events)["msg"]["type"] == "progress"
    agent._proc.kill()
    agent._proc.wait(timeout=5)
    with pytest.raises(StopIteration):
        next(events)

    finished = threading.Event()
    def consume_again() -> None:
        try:
            next(events)
        except StopIteration:
            finished.set()

    threading.Thread(target=consume_again, daemon=True).start()
    assert finished.wait(timeout=1), "断线后的迭代器再次读取时挂起"


def test_tool_output_delta_forwarded(agent: ZhuyeAgent) -> None:
    """输出增量经过 SDK 路由后保持字段与顺序。"""
    messages = [e["msg"] for e in agent.submit("hi")]
    delta = next(m for m in messages if m["type"] == "tool_call_output_delta")
    assert delta == {"type": "tool_call_output_delta", "call_id": "c1", "delta": "preview", "is_stderr": True}
    assert messages[-1]["type"] == "turn_complete"


@pytest.mark.skipif(sys.version_info < (3, 10), reason="联合类型求值需要受支持的 Python 版本")
def test_wire_type_annotations() -> None:
    """公开注解必须描述 Rust 实际发送与接收的 wire 值。"""
    from typing import get_args, get_type_hints
    from zhuye import protocol

    assert set(get_args(get_type_hints(protocol.TurnComplete)["status"])) == {"success", "max_iterations", "stopped", "token_budget_exceeded"}
    settings = get_type_hints(protocol.ThreadSettings)
    approval = get_args(settings["approval_policy"])[0]
    sandbox = get_args(settings["sandbox_policy"])[0]
    assert set(get_args(approval)) == {"auto", "prompt", "deny", "auto_approve", "full_access"}
    assert set(get_args(sandbox)) == {"workspace_only", "os_sandbox", "full_access"}
    assert set(get_args(settings["max_tool_concurrency"])) == {int, type(None)}
    # v1.10 功能4:思考强度阶梯扩到 max / ultra(变体级 additive,旧值不变)。
    # 注解形态是 `Literal[...] | None`,get_args 外层是 (Literal, NoneType),
    # 需要再解一层 Literal 才拿到字符串集合。
    effort_union = get_args(get_type_hints(protocol.ThreadSettings)["effort"])
    effort_vals = {
        v
        for a in effort_union
        if a is not type(None)
        for v in get_args(a)
        if isinstance(v, str)
    }
    assert effort_vals == {"low", "medium", "high", "xhigh", "max", "ultra"}
    set_effort_vals = {
        a
        for a in get_args(get_type_hints(protocol.SetEffortOp)["effort"])
        if isinstance(a, str)
    }
    assert set_effort_vals == {"low", "medium", "high", "xhigh", "max", "ultra"}
    assert set(get_args(get_type_hints(protocol.PlanApprovalOp)["choice"])) == {"auto_mode", "manual_approve", "revise"}
    assert get_type_hints(protocol.TurnAborted)["reason"] == protocol.AbortReason
    assert protocol.ReviewDecisionDeny.__required_keys__ == {"deny"}
    assert protocol.ReviewDecisionApproveEdited.__required_keys__ == {"approve_edited"}
    assert protocol.ReviewDecisionRejectForSession.__required_keys__ == {"reject_for_session"}
    # L143/L145/L146/L148 协议对齐断言
    assert protocol.ImageItem.__required_keys__ == {"type", "data", "mime_type"}
    assert protocol.AskUserInput.__required_keys__ == {"type", "request_id", "prompt"}
    assert set(get_args(get_type_hints(protocol.AskUserInput)["type"])) == {"ask_user_input"}
    assert protocol.McpServerFailed.__required_keys__ == {"type", "server", "error", "will_retry"}
    assert protocol.McpToolInvoked.__required_keys__ == {"type", "server", "tool", "call_id"}
    assert protocol.LspServerFailed.__required_keys__ == {"type", "server", "error", "will_retry"}
    assert protocol.ToolOutput.__required_keys__ == {"content", "is_error", "metadata", "elapsed_ms"}
    assert protocol.ToolOutput.__optional_keys__ == set()
    assert protocol.QueryGuardStatsOp in get_args(protocol.Op)


# ── 修复回归:prompt 去重 / 握手失败定位 / stderr 分发 ───────────────────


def test_prompt_dedups_delta_then_full_message() -> None:
    """同一轮先 delta 后全量 message 时,全量覆盖 delta 缓冲,
    prompt() 不得返回重复拼接文本。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    js = r"""
console.log(JSON.stringify({
  id: '',
  msg: { type: 'session_configured', session_id: 's', model: 'mock/mock-1',
         provider: 'mock', approval_policy: 'auto', sandbox_policy: 'workspace_only' },
}));
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  if (sub.op && sub.op.type === 'shutdown') {
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'shutdown_complete' } }));
    process.exit(0);
  }
  if (sub.op && sub.op.type === 'user_input') {
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'delta-' } }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'part' } }));
    // 全量消息与 delta 同轮混发(协议允许):全量是权威快照。
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message', text: 'final-text' } }));
    console.log(JSON.stringify({
      id: sub.id, msg: { type: 'turn_complete', turn_id: 't', status: 'success',
        usage: { input_tokens: 0, output_tokens: 1 } },
    }));
  }
});
"""
    proc = subprocess.Popen(
        [node, "-e", js],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        ag = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=30.0)
    except Exception:
        proc.kill()
        raise
    try:
        # 修复前:'delta-partfinal-text'(重复计数);修复后:全量覆盖 delta。
        assert ag.prompt("hi") == "final-text"
    finally:
        ag.close()


def test_handshake_death_raises_with_stderr_tail(tmp_path) -> None:
    """子进程握手期死亡 → 立刻抛错,异常含退出码与 stderr 尾部
    (真实原因),不再傻等满握手超时报泛化的 timed out。

    走真实 `spawn()` 路径(bin 指向临时假脚本):死亡检测 + stderr
    tail 都挂在 spawn 的转发线程上,from_popen 不具备该语义。
    """
    fake_bin = tmp_path / "fake-zhuye"
    fake_bin.write_text(
        "#!/bin/sh\n"
        "echo 'config file corrupted: invalid [openai] section' >&2\n"
        "exit 7\n"
    )
    fake_bin.chmod(0o755)
    start = time.monotonic()
    with pytest.raises(RuntimeError) as excinfo:
        ZhuyeAgent.spawn(
            ZhuyeAgentOptions(bin=str(fake_bin), handshake_timeout_secs=30.0)
        )
    elapsed = time.monotonic() - start
    message = str(excinfo.value)
    assert "exited during handshake (code=7)" in message, message
    assert "config file corrupted" in message, "异常应携带 stderr 尾部"
    # 死亡后立刻抛出(远小于 30s 握手超时),不是等满超时。
    assert elapsed < 10, f"应在死亡后立刻抛错,实际耗时 {elapsed:.1f}s"


def test_stderr_forward_stream_dispatch_semantics() -> None:
    """`_forward_stream` 三种分发模式 —— 回调接管 / 静默丢弃 /
    tail ring buffer 始终保留(握手死亡时携带真实原因)。"""
    import collections
    import io
    import os as _os
    import threading as _t

    import zhuye.agent as _agent_mod

    # 回调接管:chunk 进回调 + tail。
    r1, w1 = _os.pipe()
    src1 = io.open(r1, "rb", buffering=0)
    tail1 = collections.deque(maxlen=32)
    cb: list[bytes] = []
    t1 = _t.Thread(
        target=_agent_mod._forward_stream,
        args=(src1, None, lambda chunk: cb.append(chunk), tail1),
        daemon=True,
    )
    t1.start()
    _os.write(w1, b"chunk-one\n")
    _os.close(w1)
    t1.join(timeout=5)
    assert b"chunk-one" in cb[0], "回调应收到原始块"
    assert any(b"chunk-one" in c for c in tail1), "tail ring buffer 应保留块"

    # 静默模式:无回调无 dst → 不透传,但 tail 仍保留。
    r2, w2 = _os.pipe()
    src2 = io.open(r2, "rb", buffering=0)
    tail2 = collections.deque(maxlen=32)
    t2 = _t.Thread(
        target=_agent_mod._forward_stream, args=(src2, None, None, tail2),
        daemon=True,
    )
    t2.start()
    _os.write(w2, b"quiet\n")
    _os.close(w2)
    t2.join(timeout=5)
    assert any(b"quiet" in c for c in tail2), "静默模式 tail 仍应保留"


def test_global_event_queue_clear_closes_file_even_after_eof() -> None:
    """L150:reader 线程 put(None) 置 _eof=True 后,clear() 仍必须关闭底层临时文件 FD。"""
    from zhuye.agent import _GlobalEventQueue

    q = _GlobalEventQueue()
    q.put({"id": "", "msg": {"type": "session_configured"}})
    q.put(None)
    assert q._eof is True
    assert q._file.closed is False
    q.clear()
    assert q._file.closed is True


def test_prompt_error_cleans_up_sub_listener() -> None:
    """L149:prompt() 在收到 error 事件抛错后,必须从 _sub_listeners 摘除监听器。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    js = r"""
console.log(JSON.stringify({
  id: '',
  msg: { type: 'session_configured', session_id: 's', model: 'mock/mock-1',
         provider: 'mock', approval_policy: 'auto', sandbox_policy: 'workspace_only' },
}));
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  if (sub.op && sub.op.type === 'shutdown') { process.exit(0); }
  if (sub.op && sub.op.type === 'user_input') {
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'error', code: 'boom', message: 'fail fast' } }));
  }
});
"""
    import subprocess
    proc = subprocess.Popen(
        [node, "-e", js],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0)
    try:
        with pytest.raises(RuntimeError, match="fail fast"):
            agent.prompt("trigger error")
        with agent._sub_lock:
            assert agent._sub_listeners == {}, f"监听器未清理: {agent._sub_listeners}"
    finally:
        agent.close()


def test_handshake_plugins_configured_and_query_plugins() -> None:
    """握手先发 plugins_configured 时应同步填充 agent.plugins_configured 且保留首条全局 session_configured，并支持 query_plugins()。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    js = r"""
console.log(JSON.stringify({
  id: '',
  msg: {
    type: 'plugins_configured',
    profile: 'pure',
    active_plugins: ['goal-mode'],
    disabled_plugins: ['plan-mode', 'smart-prompt'],
    bundled_plugins: [{ name: 'plan-mode', default_enabled: true, enabled: false, disabled_explicitly: false }],
    ui_hints: [{ plugin: 'privacy-mask', entries: [{ id: 'audit', slot: 'extension_center', label: 'Audit' }] }],
  },
}));
console.log(JSON.stringify({
  id: '',
  msg: { type: 'session_configured', session_id: 's', model: 'mock/mock-1',
         provider: 'mock', approval_policy: 'auto', sandbox_policy: 'workspace_only' },
}));
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  if (sub.op && sub.op.type === 'shutdown') { process.exit(0); }
  if (sub.op && sub.op.type === 'query_plugins') {
    console.log(JSON.stringify({
      id: sub.id,
      msg: { type: 'plugin_state', profile: 'pure', active_plugins: ['goal-mode'], disabled_plugins: ['plan-mode'], ui_hints: [{ plugin: 'btw', entries: [{ id: 'btw', slot: 'composer_menu', label: 'BTW', command: '/btw' }] }] },
    }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'submission_closed' } }));
  }
});
"""
    proc = subprocess.Popen(
        [node, "-e", js],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0)
    try:
        assert agent.plugins_configured is not None
        assert agent.plugins_configured["profile"] == "pure"
        assert agent.plugins_configured["active_plugins"] == ["goal-mode"]
        assert agent.plugins_configured["ui_hints"][0]["plugin"] == "privacy-mask"
        first_global = agent.next_global_event(timeout_secs=2)
        assert first_global is not None
        assert first_global["msg"]["type"] == "session_configured"
        state = agent.query_plugins()
        assert state["type"] == "plugin_state"
        assert state["profile"] == "pure"
        assert state["active_plugins"] == ["goal-mode"]
        assert state["ui_hints"][0]["entries"][0]["slot"] == "composer_menu"
    finally:
        agent.close()


def test_prompt_handles_agent_message_reset_clears_buffer() -> None:
    """收到 agent_message_reset 时必须清空半成品 delta 缓冲,只保留重试后的新输出。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    js = r"""
console.log(JSON.stringify({
  id: '',
  msg: { type: 'session_configured', session_id: 's', model: 'mock/mock-1',
         provider: 'mock', approval_policy: 'auto', sandbox_policy: 'workspace_only' },
}));
const readline = require('node:readline');
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  if (sub.op && sub.op.type === 'shutdown') { process.exit(0); }
  if (sub.op && sub.op.type === 'user_input') {
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'stale-' } }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_reset', reason_code: 'SSE', retry_in_ms: 1 } }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'fresh-ok' } }));
    console.log(JSON.stringify({ id: sub.id, msg: { type: 'turn_complete', turn_id: 't', status: 'success' } }));
  }
});
"""
    proc = subprocess.Popen(
        [node, "-e", js],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0)
    try:
        assert agent.prompt("retry me") == "fresh-ok"
    finally:
        agent.close()


def test_prompt_timeout_secs_rejects_invalid_and_aborts_local_wait_only() -> None:
    """timeout_secs 校验无效值在发线前抛 ValueError;超时仅退出本地等待并清理监听。"""
    node = shutil.which("node")
    if not node:
        pytest.skip("node not available for mock serve")
    js = r"""
console.log(JSON.stringify({
  id: '',
  msg: { type: 'session_configured', session_id: 's', model: 'mock/mock-1',
         provider: 'mock', approval_policy: 'auto', sandbox_policy: 'workspace_only' },
}));
const readline = require('node:readline');
let n = 0;
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  let sub;
  try { sub = JSON.parse(line); } catch { return; }
  if (sub.op && sub.op.type === 'shutdown') { process.exit(0); }
  if (sub.op && sub.op.type === 'user_input') {
    n++;
    if (n === 1) {
      // 第一条故意挂起不回 turn_complete
      console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'partial' } }));
    } else {
      console.log(JSON.stringify({ id: sub.id, msg: { type: 'agent_message_delta', delta: 'second-ok' } }));
      console.log(JSON.stringify({ id: sub.id, msg: { type: 'turn_complete', turn_id: 't2', status: 'success' } }));
    }
  }
});
"""
    proc = subprocess.Popen(
        [node, "-e", js],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0)
    try:
        for bad in (-1.0, True, float("nan"), float("inf"), 1e12):
            with pytest.raises(ValueError):
                agent.prompt("invalid", timeout_secs=bad)  # type: ignore[arg-type]
        with pytest.raises(RuntimeError, match="timed out"):
            agent.prompt("slow", timeout_secs=0.05)
        with agent._sub_lock:
            assert agent._sub_listeners == {}
        assert agent.prompt("fast", timeout_secs=2.0) == "second-ok"
    finally:
        agent.close()


@pytest.mark.skipif(sys.version_info < (3, 10), reason="联合类型求值需要受支持的 Python 版本")
def test_protocol_types_match_wire_fields_and_event_msg_union() -> None:
    """Step 5 回归:对齐 Rust wire 的 UserInputItem / EventMsg / 字段变更校验。"""
    from typing import get_args, get_type_hints
    from zhuye import protocol

    user_items = set(get_args(protocol.UserInputItem))
    assert {
        protocol.TextItem,
        protocol.ImageItem,
        protocol.LocalImageItem,
        protocol.SkillItem,
        protocol.FileItem,
        protocol.QuestionAnswerItem,
    }.issubset(user_items)

    ev_union = set(get_args(protocol.EventMsg))
    for cls in (
        protocol.ContextComposition,
        protocol.InteractionResolved,
        protocol.SideChannelStarted,
        protocol.SideChannelFinishedDone,
        protocol.SideChannelFinishedCancelled,
        protocol.SideChannelFinishedError,
        protocol.SideChannelStatus,
        protocol.SubagentProgress,
        protocol.SubagentStatus,
    ):
        assert cls in ev_union, f"{cls} missing from EventMsg"

    assert protocol.PlanApprovalKind in set(get_args(protocol.ApprovalKind))
    assert "instructions" in get_type_hints(protocol.CompactOp)
    assert "total_tokens" in get_type_hints(protocol.TokenUsage)
    assert set(get_args(get_type_hints(protocol.ContextCompacted)["strategy"])) == {
        "noop",
        "microcompact",
        "smart_prune",
        "ll_m_summarize",
    }
    assert "removed_messages" in get_type_hints(protocol.ContextCompacted)
    assert protocol.PermissionModeChanged.__required_keys__ == {"type", "from", "to"}
    assert {"type", "id", "from", "kind", "content", "round"} == protocol.CollabMessage.__required_keys__
    assert protocol.PlanApproved.__required_keys__ == {"type", "plan_id"}
    assert set(get_args(get_type_hints(protocol.PlanStep)["status"])) == {
        "pending",
        "in_progress",
        "done",
        "skipped",
    }
    assert "groups" in get_type_hints(protocol.PromptList)
    assert protocol.QuotaExhausted.__required_keys__ == {
        "type",
        "provider",
        "label",
        "used_tokens",
        "max_tokens",
        "window_ends_secs",
    }
    assert set(get_args(get_type_hints(protocol.Routing)["kind"])) == {
        "switched",
        "failed_over",
        "cooldown_started",
        "cooldown_cleared",
        "spec_fallback",
        "group_drained",
    }
    assert "tried" in get_type_hints(protocol.StreamError)
    assert protocol.ConfigReloaded.__required_keys__ == {"type", "path", "sections_changed", "at"}
    assert protocol.PluginLoaded.__required_keys__ == {
        "type",
        "plugin",
        "scope",
        "version",
        "skill_count",
        "command_count",
    }

    for op_cls in (protocol.RenameSessionOp, protocol.QueryPendingInteractionsOp):
        assert op_cls in set(get_args(protocol.Op)), f"{op_cls} missing from Op"
    for ev_cls in (
        protocol.HookStarted,
        protocol.HookFinished,
        protocol.SteerQueued,
        protocol.SteerDrained,
        protocol.SessionTitleUpdated,
        protocol.PendingInteractions,
    ):
        assert ev_cls in ev_union, f"{ev_cls} missing from EventMsg"
    assert "protocol_version" in get_type_hints(protocol.SessionConfigured)
    assert "capabilities" in get_type_hints(protocol.SessionConfigured)


def test_rename_session_and_query_pending_interactions_helpers() -> None:
    """rename_session() 与 query_pending_interactions() 必须发送对应 Op 并解析回执。"""
    import subprocess
    import tempfile

    script = """
import json, sys
print(json.dumps({
    "id": "",
    "msg": {
        "type": "session_configured",
        "session_id": "s-py-v1",
        "model": "mock/m1",
        "provider": "mock",
        "approval_policy": "auto",
        "sandbox_policy": "workspace_only",
        "protocol_version": 1,
        "capabilities": ["hook_lifecycle", "session_rename"],
    },
}), flush=True)
for line in sys.stdin:
    sub = json.loads(line)
    op = sub["op"]
    sid = sub["id"]
    if op["type"] == "rename_session":
        print(json.dumps({
            "id": sid,
            "msg": {
                "type": "session_title_updated",
                "session_id": "s-py-v1",
                "title": op["title"].strip(),
                "source": "user",
            },
        }), flush=True)
        print(json.dumps({"id": sid, "msg": {"type": "submission_closed"}}), flush=True)
    elif op["type"] == "query_pending_interactions":
        print(json.dumps({
            "id": sid,
            "msg": {
                "type": "pending_interactions",
                "session_id": "s-py-v1",
                "interactions": [{
                    "request_id": "req-1",
                    "kind": {"type": "question"},
                    "summary": "continue?",
                    "created_at_ms": 100,
                }],
            },
        }), flush=True)
        print(json.dumps({"id": sid, "msg": {"type": "submission_closed"}}), flush=True)
    elif op["type"] == "fork_at_turn":
        print(json.dumps({
            "id": sid,
            "msg": {
                "type": "session_forked",
                "parent_session_id": "s-py-v1",
                "child_session_id": "s-py-child",
                "fork_turn_id": op.get("to_turn_id"),
                "branch_name": op.get("label") or "fork-auto",
                "git_commit_sha": None,
                "restored_files": 0,
            },
        }), flush=True)
        print(json.dumps({"id": sid, "msg": {"type": "submission_closed"}}), flush=True)
    elif op["type"] == "shutdown":
        print(json.dumps({"id": sid, "msg": {"type": "shutdown_complete"}}), flush=True)
        break
"""
    with tempfile.NamedTemporaryFile("w", suffix=".py", delete=False) as tf:
        tf.write(script)
        script_path = tf.name

    proc = subprocess.Popen(
        ["python3", "-u", script_path],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    agent = ZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0)
    try:
        renamed = agent.rename_session("我的实验会话")
        assert renamed["title"] == "我的实验会话"
        assert renamed["source"] == "user"
        pending = agent.query_pending_interactions()
        assert len(pending["interactions"]) == 1
        assert pending["interactions"][0]["request_id"] == "req-1"
        forked = agent.fork_at_turn("t-42", restore_files=False, label="py-fork")
        assert forked["parent_session_id"] == "s-py-v1"
        assert forked["child_session_id"] == "s-py-child"
        assert forked["fork_turn_id"] == "t-42"
        assert forked["branch_name"] == "py-fork"
    finally:
        agent.close()
        import os

        os.unlink(script_path)


def test_python_remote_hooks_hitl_and_async_agent():
    import asyncio
    import os
    import tempfile
    from zhuye import AsyncZhuyeAgent

    script = r"""
import json, sys
print(json.dumps({
    "id": "",
    "msg": {
        "type": "session_configured",
        "session_id": "s-py-ext",
        "model": "mock/m1",
        "provider": "mock",
        "approval_policy": "auto",
        "sandbox_policy": "workspace_only",
    },
}), flush=True)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    sub = json.loads(line)
    sid, op = sub["id"], sub["op"]
    if op["type"] == "register_hooks":
        print(json.dumps({
            "id": "",
            "msg": {
                "type": "hook_invocation_request",
                "invocation_id": "inv-py-1",
                "hook_name": op["hooks"][0]["name"],
                "event_kind": "PreToolUse",
                "payload": {"tool": "bash"},
            },
        }), flush=True)
        print(json.dumps({
            "id": "",
            "msg": {
                "type": "approval_request",
                "request_id": "apr-py-1",
                "kind": {"type": "tool", "tool_name": "write", "args": {}},
                "risk": "low",
            },
        }), flush=True)
    elif op["type"] == "custom":
        print(json.dumps({
            "id": sid,
            "msg": {"type": "custom", "kind": op["kind"], "payload": op.get("payload")},
        }), flush=True)
        print(json.dumps({"id": sid, "msg": {"type": "submission_closed"}}), flush=True)
    elif op["type"] == "shutdown":
        print(json.dumps({"id": sid, "msg": {"type": "shutdown_complete"}}), flush=True)
        break
"""
    with tempfile.NamedTemporaryFile("w", suffix=".py", delete=False) as tf:
        tf.write(script)
        script_path = tf.name

    async def _run():
        proc = subprocess.Popen(
            ["python3", "-u", script_path],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        seen_hook = []
        seen_apr = []

        async with await AsyncZhuyeAgent.from_popen(proc, handshake_timeout_secs=5.0) as aagent:
            aagent.set_hitl_callbacks(
                on_approval=lambda req: (seen_apr.append(req["request_id"]), "approve")[1]
            )
            await aagent.register_hook(
                "py.guard",
                ["PreToolUse"],
                lambda payload: (seen_hook.append(payload), {"decision": "allow"})[1],
            )
            await asyncio.sleep(0.05)
            custom = await aagent.send_custom("demo.echo", {"n": 7})
            assert custom["kind"] == "demo.echo"
            assert custom["payload"] == {"n": 7}
            await aagent.emit_tool_delta("c-py", "hello\n")
            await aagent.unregister_hooks(["py.guard"])
            await aagent.unregister_tools(["none"])
            assert len(seen_hook) == 1
            assert seen_apr == ["apr-py-1"]

    try:
        asyncio.run(_run())
    finally:
        os.unlink(script_path)
