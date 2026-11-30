"""子代理角色提示词按模型智能切换(v1.13)。

硬编码 explorer 的 `system_prompt` 在 spawn 时由提示词库按**子代理实际
模型**解析 `subagent.explorer` section:Auto 选择下 claude 模型命中
claude 厂商层的策展文案,未知模型回落 default 层英文兜底。断言到字段级:
子代理请求的 user 消息里必须出现对应文案,且另一方的文案不出现。
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from wire import first_event


def _chunk(delta: dict, finish: str) -> bytes:
    body = {"id": "test", "model": "routed", "choices": [{
        "index": 0, "delta": delta, "finish_reason": finish}]}
    return ("data: " + json.dumps(body, ensure_ascii=False) + "\n\ndata: [DONE]\n\n").encode()


def _tool(call_id: str, name: str, args: dict) -> dict:
    return {"tool_calls": [{"index": 0, "id": call_id, "type": "function", "function": {
        "name": name, "arguments": json.dumps(args, ensure_ascii=False)}}]}


def _run_sandbox_spawn(sandbox, serve_session, model_spec: str) -> list[dict]:
    """父会话第 1 轮回话、第 2 轮委派 call_explorer;返回网关收到的全部请求。"""
    requests: list[dict] = []

    class Gateway(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            number = len(requests)
            if number == 1:
                delta, finish = {"content": "收到"}, "stop"
            elif number == 2:
                delta, finish = _tool("delegate", "call_explorer", {
                    "prompt": "扫一遍工作区",
                }), "tool_calls"
            else:
                delta, finish = {"content": "子代理完成" if number == 3 else "父代理完成"}, "stop"
            body = _chunk(delta, finish)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args) -> None:
            pass

    gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
    thread = threading.Thread(target=gateway.serve_forever, daemon=True)
    thread.start()
    try:
        sandbox.write_config(
            '\n[prompts]\nmode = "auto"\n\n[active]\nprovider = "openai"\n'
            '[openai]\napi_key = "test"\n'
            f'base_url = "http://127.0.0.1:{gateway.server_port}"\n'
        )
        env = {"ZHUYE_MODEL": model_spec, "ZHUYE_HOME": str(sandbox.home / ".zhuye")}
        with serve_session(env=env) as session:
            first = session.submit({"type": "user_input", "items": [
                {"type": "text", "text": "你好"}
            ]})
            assert first_event(first, "turn_complete")["msg"]["status"] == "success", first
            second = session.submit({"type": "user_input", "items": [
                {"type": "text", "text": "交给子代理"}
            ]}, timeout=30)
            assert first_event(second, "turn_complete")["msg"]["status"] == "success", second
    finally:
        gateway.shutdown()
        thread.join(timeout=5)
        gateway.server_close()
    assert len(requests) == 4, requests
    return requests


def test_claude模型的explorer角色提示词命中厂商层(sandbox, serve_session) -> None:
    # 裸模型名:引擎会拼上 active provider 前缀(openai/claude-sonnet-5-5),
    # model 段保持干净才能被目录 auto 匹配命中。
    requests = _run_sandbox_spawn(sandbox, serve_session, "claude-sonnet-5-5")
    child_wire = json.dumps(requests[2]["messages"], ensure_ascii=False)
    # Auto 命中 claude-code-sonnet-5.5 变体 → 叠加 claude 厂商层 →
    # 角色提示词是厂商层策展的中文探索文案,并带角色标签。
    assert "只读搜索子代理" in child_wire, requests[2]["messages"][0]
    assert "[Subagent role: Explorer]" in child_wire
    # default 层的英文兜底文案不得同时出现。
    assert "You are an explorer subagent" not in child_wire


def test_未匹配模型回落default层角色提示词(sandbox, serve_session) -> None:
    requests = _run_sandbox_spawn(sandbox, serve_session, "mystery-unknown-model")
    child_wire = json.dumps(requests[2]["messages"], ensure_ascii=False)
    # 全无命中 → default 层的 `subagent.explorer` 英文兜底。
    assert "You are an explorer subagent" in child_wire
    assert "[Subagent role: Explorer]" in child_wire
    assert "只读搜索子代理" not in child_wire
