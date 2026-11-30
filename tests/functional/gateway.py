"""脚本化假 LLM provider —— 能力覆盖层共享的 HTTP 网关。

背景:`tests/functional/` 里大量用例需要「真实 HTTP/SSE wire + 确定性回复」,
此前每个用例文件各自内联一个 `BaseHTTPRequestHandler` 子类手写 SSE 帧
(重复 20+ 处,无共享设施)。本模块把该模式收敛为一个共享网关:

- **脚本队列语义**:每条脚本 = 一次 POST 请求的响应,按序消耗;语义条目
  的词汇表与进程内 mock(`ZHUYE_MOCK_SCRIPT`,见
  `crates/abilities/zhuye-llm/src/providers/mock.rs` 的 `MockReply`)
  保持一致 —— 同一份语义脚本既能喂进程内 mock 也能喂 wire 网关;
- **原始帧逃生舱**:`status`(HTTP 状态码 + Retry-After)、`raw`
  (任意响应体原样回放)、`in_stream_error`(200 SSE + 流内 error 帧)
  覆盖语义级表达不了的场景(故障转移、交错分片、非 SSE 响应等);
- **三方言**:`dialect="openai"`(Chat Completions SSE,`[DONE]` 收尾)、
  `"anthropic"`(Messages SSE,类型化事件)与 `"google"`(Gemini
  `streamGenerateContent` SSE,无哨兵帧靠 `finishReason` 收尾),由用例
  写入的 `[[model_group]].endpoint` 决定走哪条;
- **请求记录**:`gateway.requests`(解析后的请求体)与
  `gateway.request_meta`(path / Authorization)供「引擎实际发给模型
  什么」的字段级断言(第二轮上下文 / 工具序列化 / 认证头);
- **standalone**:直接 `python3 tests/functional/gateway.py --script x.jsonl`
  起服务(stdout 打 base_url),手动跑 `zhuye exec` / examples 时把
  `[[model_group]].base_url` 指过去即可体验完整 wire 路径。

脚本耗尽 / 未配置时回退固定回复 —— 文案自带可辨识标记(理由同 mock.rs
的 `DEFAULT_MOCK_REPLY`:裸固定文案与真实回复无法区分,脚本写错 /
覆盖不足时被测流程若只断言文本非空,测试会假通过)。

文本回复一律拆成两个 delta 回放(与 mock.rs `push_text_deltas` 同口径),
锻炼下游的流式聚合路径;`agent_message` 条目则单个 delta 送全量文本,
覆盖非流式 provider 形态。
"""

from __future__ import annotations

import argparse
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

# 脚本耗尽 / 未配置时的兜底回复。文案自带「这是假网关兜底」的可辨识标记,
# 防止脚本写错时测试假绿(与 mock.rs DEFAULT_MOCK_REPLY 同哲学)。
DEFAULT_GATEWAY_REPLY = "fake gateway 默认回复(脚本未配置或已耗尽)"

# 固定 usage 数值(确定性优先;数值本身不承载断言语义,与 mock.rs 的
# 固定 Usage 事件同思路)。
_USAGE_INPUT = 12
_USAGE_OUTPUT = 8

# usage 四字段的 wire 落点(双方言);`cached` / `cache_write` 默认 0 ——
# 需要「缓存命中 / 缓存写入」的场景(prompt cache 读写)经条目级 `usage`
# 或网关级 `usage` 覆盖,是进程内 mock 做不到的能力(mock 恒为 0)。

# 语义级条目(与 mock.rs MockReply 词汇表对齐)。
_SEMANTIC_TYPES = {
    "text", "agent_message", "tool_call", "tool_batch", "tool_call_delta", "request_echo",
    # 不定次调用的兜底:保温重放 / 子代理内部调用等「次数不可预知」的模型
    # 调用,按给定回复无限次应答(不消耗后续条目),直到显式的 `end_repeat`。
    "repeat",
    "end_repeat",
}
# wire 级逃生舱条目(语义级表达不了的 HTTP / 帧级场景)。
_RAW_TYPES = {"status", "raw", "in_stream_error"}


def load_script(path: str | Path) -> list[dict[str, Any]]:
    """从 JSONL 文件读脚本队列(每行一条,与 `ZHUYE_MOCK_SCRIPT` 格式互通)。"""
    entries: list[dict[str, Any]] = []
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        if line.strip():
            entries.append(json.loads(line))
    return entries


class ScriptedGateway:
    """本地假 LLM 服务:按脚本队列逐请求回放 SSE / HTTP 响应。

    每条脚本 = 一次 POST 的响应,按序消耗;耗尽后回退
    [`DEFAULT_GATEWAY_REPLY`]。随机端口监听 127.0.0.1,`base_url` 直接
    填进 `[[model_group]].base_url`。
    """

    def __init__(
        self,
        dialect: str = "openai",
        script: list[dict[str, Any]] | None = None,
        port: int = 0,
        usage: dict[str, int] | None = None,
        router: Callable[[dict[str, Any], int], list[dict[str, Any]] | None] | None = None,
    ) -> None:
        if dialect not in ("openai", "anthropic", "google"):
            raise ValueError(f"不支持的方言:{dialect!r}(仅 openai / anthropic / google)")
        self.dialect = dialect
        # 请求路由钩子:`(请求体, 第几次调用) -> 脚本列表 | None`。
        # **仅当脚本队列已空时**调用:返回列表则整段入队(按请求内容
        # 动态编排,如 live 层按用户输入选一段多步脚本);返回 None 走
        # 兜底回复。队列非空时不介入 —— 多步脚本(tool_call → text)
        # 的后续步骤不会被路由结果清掉。
        self.router = router
        self.requests: list[dict[str, Any]] = []
        self.request_meta: list[dict[str, str]] = []
        self._queue: list[dict[str, Any]] = [self._normalize(entry) for entry in (script or [])]
        self._lock = threading.Lock()
        # 网关级 usage 默认(input / output / cached / cache_write),条目级
        # `usage` 字段按字段覆盖。
        self.usage = {"input": _USAGE_INPUT, "output": _USAGE_OUTPUT,
                      "cached": 0, "cache_write": 0, **(usage or {})}
        # `repeat` 条目的当前兜底回复(None = 无兜底,按序消耗)。
        self._repeating: dict[str, Any] | None = None
        gateway = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(inner_self: BaseHTTPRequestHandler) -> None:
                gateway._handle_post(inner_self)

            def do_GET(inner_self: BaseHTTPRequestHandler) -> None:
                gateway._handle_get(inner_self)

            def log_message(inner_self: BaseHTTPRequestHandler, *_args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    # ── 生命周期 ────────────────────────────────────────────────────────

    @property
    def port(self) -> int:
        return self.server.server_port

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def close(self) -> None:
        self.server.shutdown()
        self.thread.join(timeout=5)
        self.server.server_close()

    # ── 请求处理 ────────────────────────────────────────────────────────

    def _handle_post(self, handler: BaseHTTPRequestHandler) -> None:
        length = int(handler.headers.get("Content-Length") or 0)
        body = handler.rfile.read(length)
        try:
            parsed = json.loads(body) if body else {}
        except json.JSONDecodeError:
            parsed = {}
        with self._lock:
            self.requests.append(parsed)
            self.request_meta.append({
                "path": handler.path,
                "authorization": handler.headers.get("authorization"),
                # anthropic 官方 API 用 x-api-key(自定义 base_url 才走 Bearer)。
                "x_api_key": handler.headers.get("x-api-key"),
                # google 官方 API 用 x-goog-api-key(自定义 base_url 才走 Bearer)。
                "x_goog_api_key": handler.headers.get("x-goog-api-key"),
            })
            req_no = len(self.requests)
            if self.router is not None and self._repeating is None and not self._queue:
                routed = self.router(parsed, req_no)
                if routed is not None:
                    self._queue = [self._normalize(e) for e in routed]
            entry = self._next_entry()
        if entry is None:
            entry = {"type": "text", "text": DEFAULT_GATEWAY_REPLY}
        status, content_type, payload, extra_headers = self._render(entry, parsed, req_no)
        handler.send_response(status)
        handler.send_header("Content-Type", content_type)
        for key, value in extra_headers:
            handler.send_header(key, value)
        handler.send_header("Content-Length", str(len(payload)))
        handler.end_headers()
        handler.wfile.write(payload)

    def _next_entry(self) -> dict[str, Any] | None:
        """取下一条脚本(调用方持锁)。

        `repeat` 条目进入兜底态:之后的每次调用都回它(保温重放 / 子代理
        内部调用等次数不可预知的调用不会偷吃后续脚本行),直到遇到
        `end_repeat` 才恢复按序消耗 —— 与 mock.rs 的 warm_replay 旁路
        同目的,但适用于任意不定次调用。
        """
        if self._repeating is not None and self._queue and self._queue[0].get("type") == "end_repeat":
            self._queue.pop(0)
            self._repeating = None
        if self._repeating is not None:
            return self._repeating
        if not self._queue:
            return None
        entry = self._queue.pop(0)
        if entry.get("type") == "repeat":
            self._repeating = entry
        return entry

    def _handle_get(self, handler: BaseHTTPRequestHandler) -> None:
        # 模型清单探测(list_models)一律回空清单:假网关不做动态模型目录,
        # 显式模型名 + 脚本回复是唯一受支持的用法。形状按方言给
        # (openai `{"object":"list","data":[]}` / google `{"models":[]}`),
        # 解析器对空清单的判定路径各自可走通。
        payload = json.dumps(
            {"models": []} if self.dialect == "google" else {"object": "list", "data": []}
        ).encode()
        handler.send_response(200)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(payload)))
        handler.end_headers()
        handler.wfile.write(payload)

    # ── 脚本校验 ────────────────────────────────────────────────────────

    def _normalize(self, entry: Any) -> dict[str, Any]:
        """条目归一:JSON 字符串 → dict(与 mock 脚本 JSONL 行互通),并校验类型。"""
        if isinstance(entry, str):
            entry = json.loads(entry)
        known = _SEMANTIC_TYPES | _RAW_TYPES
        if not isinstance(entry, dict) or entry.get("type") not in known:
            raise ValueError(
                f"脚本条目不合法:{entry!r}(type 必须是 {'/'.join(sorted(known))})"
            )
        if entry["type"] == "repeat":
            reply = entry.get("reply")
            if not isinstance(reply, dict) or reply.get("type") not in (
                    _SEMANTIC_TYPES - {"repeat", "end_repeat"} | _RAW_TYPES):
                raise ValueError(
                    f"repeat 条目必须带合法 reply(语义级或逃生舱类型):{entry!r}"
                )
            # reply 继承 repeat 条目的 usage 覆盖,便于「兜底回复也上报缓存命中」。
            merged = dict(reply)
            merged.setdefault("usage", entry.get("usage"))
            entry = {**entry, "_reply": self._normalize(merged)}
        return entry

    # ── 渲染 ────────────────────────────────────────────────────────────

    def _render(
        self, entry: dict[str, Any], request: dict[str, Any], req_no: int,
    ) -> tuple[int, str, bytes, list[tuple[str, str]]]:
        """按条目类型产出 (HTTP 状态码, Content-Type, 响应体, 附加头)。"""
        if entry.get("type") == "repeat":
            entry = entry["_reply"]
        etype = entry["type"]
        if etype == "status":
            code = int(entry.get("code", 500))
            payload = json.dumps(
                entry.get("body") or self._default_error_body(code, entry),
                ensure_ascii=False,
            ).encode()
            headers = [("Retry-After", str(entry["retry_after"]))] if "retry_after" in entry else []
            return code, "application/json", payload, headers
        if etype == "raw":
            # 逃生舱:响应体原样回放(交错分片 / 缺 [DONE] / 非 SSE 等场景)。
            payload = entry.get("body", "").encode()
            return int(entry.get("status", 200)), entry.get("content_type", "text/event-stream"), payload, []
        if etype == "in_stream_error":
            return 200, "text/event-stream", self._in_stream_error_sse(entry), []
        renderer = {"openai": self._openai_sse, "anthropic": self._anthropic_sse,
                    "google": self._google_sse}[self.dialect]
        return 200, "text/event-stream", renderer(entry, request, req_no), []

    def _usage_for(self, entry: dict[str, Any]) -> dict[str, int]:
        """条目生效的 usage:网关级默认 ← 条目级 `usage` 字段覆盖。"""
        override = entry.get("usage") or {}
        merged = dict(self.usage)
        for key in merged:
            if key in override:
                merged[key] = int(override[key])
        return merged

    def _default_error_body(self, code: int, entry: dict[str, Any]) -> dict[str, Any]:
        """`status` 条目未给 body 时的按方言默认错误体。"""
        message = entry.get("message", f"fake gateway HTTP {code}")
        if self.dialect == "anthropic":
            return {"type": "error", "error": {"type": "api_error", "message": message}}
        if self.dialect == "google":
            # Google 的错误体带数值 code 与 SCREAMING status。
            return {"error": {"code": code, "message": message, "status": "INVALID_ARGUMENT"}}
        return {"error": {"message": message}}

    def _in_stream_error_sse(self, entry: dict[str, Any]) -> bytes:
        """200 SSE + 流内 error 帧(无 [DONE] / message_stop,流以错误告终)。"""
        if self.dialect == "anthropic":
            data = {"type": "error", "error": {
                "type": entry.get("error_type", "overloaded_error"),
                "message": entry.get("message", "fake gateway 流内错误"),
            }}
            return ("event: error\ndata: " + json.dumps(data, ensure_ascii=False) + "\n\n").encode()
        if self.dialect == "google":
            data = {"error": {
                "code": entry.get("code", 429),
                "message": entry.get("message", "fake gateway 流内错误"),
                "status": entry.get("status", "RESOURCE_EXHAUSTED"),
            }}
            return ("data: " + json.dumps(data, ensure_ascii=False) + "\n\n").encode()
        data = {"error": {
            "code": entry.get("code", "rate_limit_exceeded"),
            "message": entry.get("message", "fake gateway 流内错误"),
        }}
        return ("data: " + json.dumps(data, ensure_ascii=False) + "\n\n").encode()

    # ── openai(Chat Completions)方言 ──────────────────────────────────

    @staticmethod
    def _openai_chunk(
        model: str, delta: dict[str, Any],
        finish_reason: str | None = None, usage: dict[str, Any] | None = None,
    ) -> str:
        chunk: dict[str, Any] = {
            "id": "chatcmpl-fake", "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }
        if usage is not None:
            chunk["usage"] = usage
        return "data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n"

    @staticmethod
    def _openai_usage_chunk(model: str, usage: dict[str, int]) -> str:
        # 真 OpenAI 在 stream_options.include_usage 下以 choices:[] 的
        # 独立 chunk 送 usage —— 原样复刻,锻炼引擎的 usage 提取路径。
        # 缓存命中走 `prompt_tokens_details.cached_tokens`(服务端前缀缓存)。
        payload: dict[str, Any] = {"prompt_tokens": usage["input"],
                                   "completion_tokens": usage["output"]}
        if usage.get("cached"):
            payload["prompt_tokens_details"] = {"cached_tokens": usage["cached"]}
        chunk = {"id": "chatcmpl-fake", "model": model, "choices": [], "usage": payload}
        return "data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n"

    def _openai_sse(
        self, entry: dict[str, Any], request: dict[str, Any], req_no: int,
    ) -> bytes:
        model = request.get("model") or "fake-model"
        frames: list[str] = []
        finish = "stop"
        etype = entry["type"]
        if etype in ("text", "request_echo"):
            # request_echo:回显引擎请求体作为回复文本(离线断言 prompt 用)。
            text = entry.get("text") or json.dumps(request, ensure_ascii=False)
            for part in self._split_deltas(text):
                frames.append(self._openai_chunk(model, {"content": part}))
        elif etype == "agent_message":
            # 整段消息形态:单个 delta 送全量文本(不拆片),覆盖非流式通路。
            frames.append(self._openai_chunk(model, {"content": entry["text"]}))
        elif etype == "tool_call":
            frames += self._openai_tool_chunks(model, [entry], req_no)
            finish = "tool_calls"
        elif etype == "tool_batch":
            frames += self._openai_tool_chunks(model, entry["calls"], req_no)
            finish = "tool_calls"
        elif etype == "tool_call_delta":
            frames += self._openai_tool_delta_chunks(model, entry, req_no)
            finish = "tool_calls"
        else:  # _normalize 已挡住未知类型;此处仅为类型收敛
            raise ValueError(f"openai 方言未实现条目类型:{etype}")
        frames.append(self._openai_chunk(model, {}, finish_reason=finish))
        frames.append(self._openai_usage_chunk(model, self._usage_for(entry)))
        frames.append("data: [DONE]\n\n")
        return "".join(frames).encode()

    def _openai_tool_chunks(
        self, model: str, calls: list[dict[str, Any]], req_no: int,
    ) -> list[str]:
        """整包工具调用:单 chunk 带 id + 函数名 + 完整参数(实测 provider 常见形态)。"""
        frames: list[str] = []
        for index, call in enumerate(calls):
            call_id = f"call-{req_no}" if len(calls) == 1 else f"call-{req_no}-{index}"
            frames.append(self._openai_chunk(model, {"tool_calls": [{
                "index": index, "id": call_id, "type": "function",
                "function": {"name": call["name"],
                             "arguments": json.dumps(call.get("args", {}), ensure_ascii=False)},
            }]}))
        return frames

    def _openai_tool_delta_chunks(
        self, model: str, entry: dict[str, Any], req_no: int,
    ) -> list[str]:
        """分片工具调用:start 不带参数 → 逐段 argument 分片(锻炼流式聚合)。"""
        call_id = f"call-{req_no}"
        frames = [self._openai_chunk(model, {"tool_calls": [{
            "index": 0, "id": call_id, "type": "function",
            "function": {"name": entry["name"], "arguments": ""},
        }]})]
        for piece in entry.get("chunks", []):
            frames.append(self._openai_chunk(model, {
                "tool_calls": [{"index": 0, "function": {"arguments": piece}}]}))
        return frames

    # ── anthropic(Messages)方言 ───────────────────────────────────────

    @staticmethod
    def _anthropic_frame(event: str, data: dict[str, Any]) -> str:
        return ("event: " + event + "\ndata: " + json.dumps(data, ensure_ascii=False) + "\n\n")

    def _anthropic_sse(
        self, entry: dict[str, Any], request: dict[str, Any], req_no: int,
    ) -> bytes:
        frames: list[str] = []
        etype = entry["type"]
        if etype in ("text", "agent_message", "request_echo"):
            # text 拆两片(锻炼聚合);agent_message 单片送全量(非流式形态)。
            text = entry.get("text") or json.dumps(request, ensure_ascii=False)
            parts = self._split_deltas(text) if etype == "text" else [text]
            frames.append(self._anthropic_frame("message_start", {"type": "message_start", "message": {
                "id": f"msg-fake-{req_no}", "model": "claude-fake",
                "usage": self._anthropic_start_usage(entry)}}))
            frames.append(self._anthropic_frame("content_block_start", {
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}))
            for part in parts:
                frames.append(self._anthropic_frame("content_block_delta", {
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": part}}))
            frames.append(self._anthropic_frame("content_block_stop", {
                "type": "content_block_stop", "index": 0}))
            frames.append(self._anthropic_frame("message_delta", {
                "type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": self._usage_for(entry)["output"]}}))
            frames.append(self._anthropic_frame("message_stop", {"type": "message_stop"}))
        elif etype in ("tool_call", "tool_batch", "tool_call_delta"):
            # 工具块序列:tool_call / tool_call_delta 各一块,tool_batch 多块;
            # 分片参数由 input_json_delta 逐段送达(整包 = 单个含完整 JSON 的分片)。
            if etype == "tool_call":
                blocks = [(entry["name"], [json.dumps(entry.get("args", {}), ensure_ascii=False)])]
            elif etype == "tool_batch":
                blocks = [(call["name"], [json.dumps(call.get("args", {}), ensure_ascii=False)])
                          for call in entry["calls"]]
            else:  # tool_call_delta
                blocks = [(entry["name"], list(entry.get("chunks", [])))]
            frames.append(self._anthropic_frame("message_start", {"type": "message_start", "message": {
                "id": f"msg-fake-{req_no}", "model": "claude-fake",
                "usage": self._anthropic_start_usage(entry)}}))
            for index, (name, pieces) in enumerate(blocks):
                call_id = f"toolu-{req_no}" if len(blocks) == 1 else f"toolu-{req_no}-{index}"
                frames.append(self._anthropic_frame("content_block_start", {
                    "type": "content_block_start", "index": index,
                    "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}}}))
                for piece in pieces:
                    frames.append(self._anthropic_frame("content_block_delta", {
                        "type": "content_block_delta", "index": index,
                        "delta": {"type": "input_json_delta", "partial_json": piece}}))
                frames.append(self._anthropic_frame("content_block_stop", {
                    "type": "content_block_stop", "index": index}))
            frames.append(self._anthropic_frame("message_delta", {
                "type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": self._usage_for(entry)["output"]}}))
            frames.append(self._anthropic_frame("message_stop", {"type": "message_stop"}))
        else:  # _normalize 已挡住未知类型;此处仅为类型收敛
            raise ValueError(f"anthropic 方言未实现条目类型:{etype}")
        return "".join(frames).encode()

    def _anthropic_start_usage(self, entry: dict[str, Any]) -> dict[str, Any]:
        """anthropic `message_start.message.usage`:缓存读 / 写分段是独立字段
        (引擎的 fold_cache_segments 把它们折进 input_tokens 上报)。"""
        usage = self._usage_for(entry)
        payload: dict[str, Any] = {"input_tokens": usage["input"]}
        if usage.get("cached"):
            payload["cache_read_input_tokens"] = usage["cached"]
        if usage.get("cache_write"):
            payload["cache_creation_input_tokens"] = usage["cache_write"]
        return payload

    # ── google(Gemini streamGenerateContent)方言 ──────────────────────

    def _google_frame(
        self, parts: list[dict[str, Any]], req_no: int,
        finish: str | None = None, usage: dict[str, int] | None = None,
    ) -> str:
        """单帧 Gemini 流式响应。usageMetadata 语义:promptTokenCount 为
        全部输入(cachedContentTokenCount 是其子集,适配层无需折入);
        cache_write 无 wire 对应字段(Gemini 无显式 cache-write 计费段),
        脚本给的 cache_write 覆盖在该方言下被忽略。"""
        cand: dict[str, Any] = {"content": {"parts": parts, "role": "model"}, "index": 0}
        if finish is not None:
            cand["finishReason"] = finish
        frame: dict[str, Any] = {
            "candidates": [cand],
            "modelVersion": "gemini-fake",
            "responseId": f"resp-fake-{req_no}",
        }
        if usage is not None:
            meta: dict[str, Any] = {
                "promptTokenCount": usage["input"],
                "candidatesTokenCount": usage["output"],
                "totalTokenCount": usage["input"] + usage["output"],
            }
            if usage.get("cached"):
                meta["cachedContentTokenCount"] = usage["cached"]
            frame["usageMetadata"] = meta
        return "data: " + json.dumps(frame, ensure_ascii=False) + "\n\n"

    def _google_sse(
        self, entry: dict[str, Any], request: dict[str, Any], req_no: int,
    ) -> bytes:
        usage = self._usage_for(entry)
        frames: list[str] = []
        etype = entry["type"]
        if etype in ("text", "request_echo"):
            # text 拆两片(锻炼聚合);request_echo 回显引擎请求体。
            text = entry.get("text") or json.dumps(request, ensure_ascii=False)
            for part in self._split_deltas(text):
                frames.append(self._google_frame([{"text": part}], req_no))
        elif etype == "agent_message":
            # 整段消息形态:单片送全量(非流式形态)。
            frames.append(self._google_frame([{"text": entry["text"]}], req_no))
        elif etype in ("tool_call", "tool_batch"):
            # 原生工具调用:functionCall part 的 args 整块到达(无分片),
            # 一个 content 帧可携带多个 functionCall part(parallel calls)。
            calls = [entry] if etype == "tool_call" else entry["calls"]
            parts = [{"functionCall": {"name": call["name"],
                                       "args": call.get("args", {})}}
                     for call in calls]
            frames.append(self._google_frame(parts, req_no))
        elif etype == "tool_call_delta":
            # Gemini 线格式没有参数分片(functionCall.args 是完整 JSON 对象);
            # 分片语义按「逐段拼接成完整参数」降级 —— 同一脚本跨方言可用,
            # 但分片聚合路径在 google 方言下锻炼不到(由 openai / anthropic
            # 方言与 wiremock 用例覆盖)。
            whole = "".join(entry.get("chunks", []))
            args = json.loads(whole) if whole else {}
            frames.append(self._google_frame(
                [{"functionCall": {"name": entry["name"], "args": args}}], req_no))
        else:  # _normalize 已挡住未知类型;此处仅为类型收敛
            raise ValueError(f"google 方言未实现条目类型:{etype}")
        # 终态帧:finishReason STOP(Gemini 无 [DONE] 哨兵,靠它收尾;工具
        # 调用也走 STOP,不像 OpenAI 有独立 tool_calls reason)+ usage。
        frames.append(self._google_frame([], req_no, finish="STOP", usage=usage))
        return "".join(frames).encode()

    # ── 公共助手 ────────────────────────────────────────────────────────

    @staticmethod
    def _split_deltas(text: str) -> list[str]:
        """整段文本拆两个 delta(与 mock.rs push_text_deltas 同口径,锻炼
        下游流式聚合);单字符文本只有一个。"""
        if len(text) < 2:
            return [text]
        mid = len(text) // 2
        return [text[:mid], text[mid:]]


def _main() -> None:
    """standalone 入口:起一个假 provider 服务,stdout 打 base_url。

    示例:
        python3 tests/functional/gateway.py --dialect openai --script replies.jsonl
    然后把输出的 base_url 填进 `[[model_group]].base_url`。Ctrl-C 退出。
    """
    parser = argparse.ArgumentParser(description="脚本化假 LLM provider(standalone)")
    parser.add_argument("--dialect", choices=("openai", "anthropic", "google"), default="openai",
                        help="wire 方言(默认 openai Chat Completions)")
    parser.add_argument("--script", type=Path, default=None,
                        help="JSONL 脚本文件(每行一条响应,与 ZHUYE_MOCK_SCRIPT 格式互通)")
    parser.add_argument("--port", type=int, default=0, help="监听端口(默认随机)")
    args = parser.parse_args()
    script = load_script(args.script) if args.script else None
    gateway = ScriptedGateway(dialect=args.dialect, script=script, port=args.port)
    print(gateway.base_url, flush=True)
    try:
        gateway.server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        gateway.close()


if __name__ == "__main__":
    _main()
