"""ZhuyeAgent —— Python SDK 主类。

最小用法::

    from zhuye import ZhuyeAgent, ToolOutput, ContentBlock

    agent = ZhuyeAgent.spawn()
    agent.register_tool(
        name="get_weather",
        description="查询指定城市的天气",
        parameters={"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
        handler=lambda args: ToolOutput(
            content=[ContentBlock(type="text", text=f"{args['city']} 晴")],
            is_error=False,
            metadata={},
            elapsed_ms=0,
        ),
    )
    for ev in agent.submit("北京天气如何?"):
        msg = ev["msg"]
        if msg["type"] == "agent_message_delta":
            print(msg["delta"], end="", flush=True)
        if msg["type"] == "turn_complete":
            break
    agent.close()

底层:spawn `zhuye serve` 子进程,JSONL stdio 协议;reader 线程把
stdout 行缓冲到内存队列,按 submission id 路由到迭代器。
"""

from __future__ import annotations

import collections
import json
import math
import os
import queue
import shutil
import subprocess
import tempfile
import threading
import time
import uuid
import warnings
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Iterable, Iterator, Optional

from .protocol import (
    EVENT_ID_NONE,
    ContentBlock,
    CustomEvent,
    Event,
    EventMsg,
    HookInvocationRequest,
    Op,
    PendingInteractions,
    PluginProfile,
    PluginsConfigured,
    PluginState,
    RemoteHookSpec,
    RemoteToolSpec,
    ReviewDecision,
    SessionForked,
    SessionTitleUpdated,
    Submission,
    ToolExecutionCancel,
    ToolOutput,
)


ZHUYE_BIN_ENV = "ZHUYE_BIN"
DEFAULT_BIN = "zhuye"
DEFAULT_HANDSHAKE_TIMEOUT = 30.0


ToolHandler = Callable[[dict[str, Any]], ToolOutput]
HookHandler = Callable[[dict[str, Any]], dict[str, Any]]
ApprovalCallback = Callable[[dict[str, Any]], ReviewDecision]
AskQuestionCallback = Callable[[dict[str, Any]], dict[str, Any]]
AskInputCallback = Callable[[dict[str, Any]], str]
ElicitationCallback = Callable[[dict[str, Any]], tuple[str, Optional[dict[str, Any]]]]
ToolCancelCallback = Callable[[str, Optional[str]], None]


class _GlobalEventQueue:
    """以临时文件保序缓存未消费事件,避免常驻会话的内存无限增长。"""

    def __init__(self) -> None:
        self._file = tempfile.TemporaryFile(mode="w+b")
        self._condition = threading.Condition()
        self._read_offset = 0
        self._write_offset = 0
        self._eof = False
        self._error: Optional[Exception] = None

    def clear(self) -> None:
        """关闭临时存储;调用后不再接受新事件。"""
        # 修复原因/依据:reader 线程在 stdout EOF 时会调 put(None) 把 _eof 设为 True(同时保留文件
        # 句柄让消费端排空残留事件),原 clear() 在 _eof=True 时提前 return 导致临时文件 FD 泄漏。
        with self._condition:
            self._eof = True
            if not self._file.closed:
                self._file.close()
            self._condition.notify_all()

    def put(self, event: Optional[dict[str, Any]]) -> None:
        with self._condition:
            if self._eof and self._file.closed:
                # 修复原因/依据：close() 后后台 reader 线程在 stdout EOF 会再调 put(None)，静默返回防未捕获异常。
                if event is None:
                    return
                raise OSError("全局事件缓冲已关闭")
            if self._eof:
                return
            if event is None:
                self._eof = True
            else:
                try:
                    # 修复原因:宿主可能永不消费全局事件,内存队列会随会话持续增长。
                    data = json.dumps(event, ensure_ascii=False).encode("utf-8") + b"\n"
                    self._file.seek(self._write_offset)
                    self._file.write(data)
                    self._write_offset += len(data)
                except Exception as exc:
                    self._error = exc
                    self._eof = True
            self._condition.notify_all()

    def get(self, timeout: Optional[float] = None) -> Optional[dict[str, Any]]:
        deadline = None if timeout is None else time.monotonic() + timeout
        with self._condition:
            while self._read_offset == self._write_offset and not self._eof:
                remaining = None if deadline is None else deadline - time.monotonic()
                if remaining is not None and remaining <= 0:
                    raise queue.Empty
                self._condition.wait(remaining)
            if self._read_offset < self._write_offset:
                self._file.seek(self._read_offset)
                line = self._file.readline()
                self._read_offset = self._file.tell()
                event = json.loads(line)
                if self._read_offset == self._write_offset:
                    self._file.seek(0)
                    self._file.truncate()
                    self._read_offset = self._write_offset = 0
                elif self._read_offset >= 1024 * 1024 and self._read_offset >= self._write_offset // 2:
                    # 修复原因:生产者持续写入时队列可能永不排空,已读前缀会无限占用磁盘。
                    replacement = None
                    try:
                        replacement = tempfile.TemporaryFile(mode="w+b")
                        self._file.seek(self._read_offset)
                        shutil.copyfileobj(self._file, replacement, length=65536)
                        remaining = self._write_offset - self._read_offset
                    except OSError as exc:
                        if replacement is not None:
                            replacement.close()
                        warnings.warn(f"全局事件缓冲回收失败: {exc}", RuntimeWarning)
                    else:
                        self._file.close()
                        self._file = replacement
                        self._read_offset = 0
                        self._write_offset = remaining
                return event
            if self._error is not None:
                raise OSError("全局事件缓冲写入失败") from self._error
            return None


@dataclass
class ZhuyeAgentOptions:
    """ZhuyeAgent.spawn 的可选配置。"""

    bin: Optional[str] = None
    cwd: Optional[Path] = None
    env: Optional[dict[str, str]] = None
    handshake_timeout_secs: float = DEFAULT_HANDSHAKE_TIMEOUT
    # 子进程 stderr 转发开关。None(默认)= 维持旧行为(透传宿主
    # stderr);设为 Callable[[bytes], None] 时每个原始块交给回调
    # (落文件 / 送日志系统 / 过滤降噪);设为 "" 或 False 时完全静默,
    # 不再硬编码直通宿主进程 stderr。
    on_stderr: Optional[Callable[[bytes], None]] = None
    forward_stderr: bool = True
    # 显式启用的插件 id 列表(如 ["demo@inline"])。传入时以
    # `--plugin <id>` 传给 serve,**覆盖** config 的
    # [plugins].enabled_plugins;None / 空 = 维持配置驱动。
    plugins: Optional[list[str]] = None
    # 显式禁用的内置/外部插件 id 列表(以 `--disable-plugin <id>` 透传给 serve)。
    disabled_plugins: Optional[list[str]] = None
    # 插件装配预设档位("standard" 默认全开 | "pure" 纯净基座)。
    plugin_profile: Optional[PluginProfile] = None
    # 可选人机交互与取消自动回调（未设置时仍照旧推入全局队列）。
    on_approval: Optional[ApprovalCallback] = None
    on_ask_question: Optional[AskQuestionCallback] = None
    on_ask_input: Optional[AskInputCallback] = None
    on_elicitation: Optional[ElicitationCallback] = None
    on_tool_cancel: Optional[ToolCancelCallback] = None


@dataclass
class _RegisteredTool:
    spec: RemoteToolSpec
    handler: ToolHandler


@dataclass
class _RegisteredHook:
    spec: RemoteHookSpec
    handler: HookHandler


def _serve_args(options: "ZhuyeAgentOptions") -> list[str]:
    """构造 `zhuye serve` 子命令 argv(`serve` + 插件开关旗标)。

    `options.plugins` 展开为 `--plugin <id>`;`options.disabled_plugins` 展开为
    `--disable-plugin <id>`;`options.plugin_profile` 展开为 `--plugin-profile <profile>`。
    """
    args = ["serve"]
    for pid in options.plugins or []:
        args += ["--plugin", str(pid)]
    for pid in options.disabled_plugins or []:
        args += ["--disable-plugin", str(pid)]
    if options.plugin_profile is not None:
        args += ["--plugin-profile", str(options.plugin_profile)]
    return args


def _text_output(text: str, *, is_error: bool = False) -> ToolOutput:
    return ToolOutput(
        content=[ContentBlock(type="text", text=text)],
        is_error=is_error,
        metadata={},
        elapsed_ms=0,
    )


def _is_terminal(msg: dict[str, Any]) -> bool:
    t = msg.get("type")
    # `submission_closed` 是 serve 在某条 submission 的 per-turn 通道排空后
    # 发出的收尾标记(挂该 submission id)。非 turn 操作(compact / rewind /
    # set_permission_mode 等)没有 turn_complete 之类终态事件,迭代器靠它
    # 收尾;turn 类操作先被 turn_complete / turn_aborted 终结,本事件届时
    # 已无监听者,被无害忽略。
    return t in ("turn_complete", "turn_aborted", "shutdown_complete", "submission_closed")


def _bundled_binary(package_dir: Optional[Path] = None) -> Optional[str]:
    """随包安装的内嵌 `zhuye` 二进制路径;未内嵌时返回 None。

    平台 wheel 由 CI 构建:先把 cli 编译产物拷到包目录 `bin/` 下
    再打包(maturin),`pip install zhuye` 后开箱即用。源码运行(本仓库)
    无此目录 → 返回 None,spawn 链回退 PATH 上的 `zhuye`。

    `package_dir` 参数供单测注入;生产路径取本模块所在包目录。
    """
    pkg_dir = package_dir if package_dir is not None else Path(__file__).resolve().parent
    exe = "zhuye.exe" if os.name == "nt" else "zhuye"
    candidate = pkg_dir / "bin" / exe
    return str(candidate) if candidate.is_file() else None


class ZhuyeAgent:
    """与 `zhuye serve` 子进程保持常驻会话的 Python 主类。

    线程模型:
    - 主线程负责用户调用 / 写 Submission / 调度按 id 路由;
    - **reader 线程**专门消费 stdout,逐行解析 Event,把全局事件
      (`id=""`) 与按 submission id 路由的事件分别入队。

    这样 `submit()` / `prompt()` 返回的迭代器天然支持并发多轮 —— 每条
    submission 互不干扰。
    """

    def __init__(
        self,
        proc: subprocess.Popen[bytes],
        options: ZhuyeAgentOptions,
        stderr_tail: Optional["collections.deque[bytes]"] = None,
    ) -> None:
        self._proc = proc
        self._closed = False
        # stderr 尾部 ring buffer(spawn 路径注入;from_popen 为 None)。
        self._stderr_tail = stderr_tail if stderr_tail is not None else collections.deque(maxlen=32)
        self._tools: dict[str, _RegisteredTool] = {}
        self._hooks: dict[str, _RegisteredHook] = {}
        self._options = options
        self._on_approval: Optional[ApprovalCallback] = options.on_approval
        self._on_ask_question: Optional[AskQuestionCallback] = options.on_ask_question
        self._on_ask_input: Optional[AskInputCallback] = options.on_ask_input
        self._on_elicitation: Optional[ElicitationCallback] = options.on_elicitation
        self._on_tool_cancel: Optional[ToolCancelCallback] = options.on_tool_cancel
        self._global_queue = _GlobalEventQueue()
        # sub.id → 订阅该 submission 事件的回调
        self._sub_listeners: dict[str, Callable[[dict[str, Any]], None]] = {}
        self._sub_lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._plugins_configured: Optional[PluginsConfigured] = None
        self._handshake_event = threading.Event()
        self._reader_thread = threading.Thread(
            target=self._reader_loop, name="zhuye-reader", daemon=True
        )
        self._reader_thread.start()
        self._wait_handshake(options.handshake_timeout_secs)

    # ── 公开 API ──────────────────────────────────────────────────────

    @classmethod
    def spawn(cls, options: Optional[ZhuyeAgentOptions] = None) -> "ZhuyeAgent":
        """启动 `zhuye serve` 子进程,等到 `session_configured` 即返回。

        二进制解析优先级:显式 `options.bin` → env `ZHUYE_BIN` → 随包
        安装的内嵌二进制(平台 wheel 自带)→ PATH 上的 `zhuye`。
        内嵌优先于 PATH:它与 SDK 版本严格配套。
        """
        options = options or ZhuyeAgentOptions()
        bin_path = (
            options.bin
            or os.environ.get(ZHUYE_BIN_ENV)
            or _bundled_binary()
            or shutil.which(DEFAULT_BIN)
        )
        if not bin_path:
            raise RuntimeError(
                "zhuye binary not found. Install it on PATH or set ZHUYE_BIN."
            )
        env = dict(os.environ)
        if options.env:
            env.update(options.env)
        # 不传 bufsize(默认 buffered text mode),reader 线程可走
        # `readline()` 文本逐行读取。`bufsize=0` 会让 stdout 退化为
        # raw `FileIO` —— 没有 `readline`,文本 JSONL 处理就崩。
        proc = subprocess.Popen(
            [bin_path, *_serve_args(options)],
            cwd=options.cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        # stderr 转发:默认透传宿主 stderr;`on_stderr` 回调或
        # `forward_stderr=False` 可接管 / 静默。无论哪种模式,尾部若干
        # 行都保留在 ring buffer 里 —— 握手期子进程死亡时把真实
        # 原因带进异常(此前只报泛化的 handshake timed out)。
        stderr_tail: collections.deque[bytes] = collections.deque(maxlen=32)
        if options.on_stderr is not None:
            threading.Thread(
                target=_forward_stream,
                args=(proc.stderr, None, options.on_stderr, stderr_tail),
                daemon=True,
            ).start()
        elif options.forward_stderr:
            threading.Thread(
                target=_forward_stream,
                args=(proc.stderr, 2, None, stderr_tail),
                daemon=True,
            ).start()
        else:
            threading.Thread(
                target=_forward_stream,
                args=(proc.stderr, None, None, stderr_tail),
                daemon=True,
            ).start()
        return cls(proc, options, stderr_tail=stderr_tail)

    @classmethod
    def from_popen(
        cls,
        proc: subprocess.Popen[bytes],
        handshake_timeout_secs: float = DEFAULT_HANDSHAKE_TIMEOUT,
    ) -> "ZhuyeAgent":
        """测试 / 注入用:用现成的 subprocess.Popen 代替 spawn。

        `proc.stdin` / `proc.stdout` 必须为非 None。该路径不转发 stderr。
        """
        options = ZhuyeAgentOptions(handshake_timeout_secs=handshake_timeout_secs)
        return cls(proc, options)

    def register_tool(
        self,
        name: str,
        description: str,
        parameters: dict[str, Any],
        handler: ToolHandler,
    ) -> None:
        """注册客户端自定义工具(LLM 调用时由本地 handler 返回结果)。

        立即 emit `Op::RegisterTools` 到 serve;同步等待回执 ack 没有
        意义(Rust 端静默接受,错误以 `EventMsg::Error` 异步回报)。
        """
        spec = RemoteToolSpec(
            name=name,
            description=description,
            parameters=parameters,
        )
        self._tools[name] = _RegisteredTool(spec, handler)
        self._write_submission(_build_submission({"type": "register_tools", "tools": [spec]}))

    def unregister_tools(self, names: list[str]) -> None:
        """动态卸载此前注册的客户端远程工具（发送 `Op::UnregisterTools`）。"""
        for n in names:
            self._tools.pop(n, None)
        if names:
            self._write_submission(_build_submission({"type": "unregister_tools", "names": list(names)}))

    def emit_tool_delta(self, call_id: str, chunk: str, *, stream: str = "stdout") -> None:
        """远程工具执行期间实时推送 stdout/stderr 输出分片。"""
        self._write_submission(
            _build_submission(
                {
                    "type": "tool_execution_output_delta",
                    "call_id": call_id,
                    "stream": stream,
                    "chunk": chunk,
                }
            )
        )

    def register_hook(
        self,
        name: str,
        events: list[str],
        handler: HookHandler,
        *,
        matcher: Optional[str] = None,
    ) -> None:
        """注册客户端托管的远程生命周期钩子（发送 `Op::RegisterHooks`）。"""
        spec: RemoteHookSpec = {"name": name, "events": list(events)}
        if matcher is not None:
            spec["matcher"] = matcher
        self._hooks[name] = _RegisteredHook(spec, handler)
        self._write_submission(_build_submission({"type": "register_hooks", "hooks": [spec]}))

    def unregister_hooks(self, names: list[str]) -> None:
        """动态移除此前通过 `register_hook` 注册的远程钩子。"""
        for n in names:
            self._hooks.pop(n, None)
        if names:
            self._write_submission(_build_submission({"type": "unregister_hooks", "names": list(names)}))

    def send_custom(self, kind: str, payload: Any = None) -> CustomEvent:
        """发送 `Op::Custom` 控制面载荷，并等待对应的 `custom` 事件回执。"""
        it = self._submit_op({"type": "custom", "kind": kind, "payload": payload})
        try:
            for ev in it:
                msg = ev["msg"]
                t = msg.get("type")
                if t == "custom":
                    return msg  # type: ignore[return-value]
                if t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before custom")
        finally:
            it.close()

    def set_hitl_callbacks(
        self,
        *,
        on_approval: Optional[ApprovalCallback] = None,
        on_ask_question: Optional[AskQuestionCallback] = None,
        on_ask_input: Optional[AskInputCallback] = None,
        on_elicitation: Optional[ElicitationCallback] = None,
        on_tool_cancel: Optional[ToolCancelCallback] = None,
    ) -> None:
        """动态更新人机交互 / 工具取消自动回调。"""
        if on_approval is not None:
            self._on_approval = on_approval
        if on_ask_question is not None:
            self._on_ask_question = on_ask_question
        if on_ask_input is not None:
            self._on_ask_input = on_ask_input
        if on_elicitation is not None:
            self._on_elicitation = on_elicitation
        if on_tool_cancel is not None:
            self._on_tool_cancel = on_tool_cancel

    def __enter__(self) -> "ZhuyeAgent":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def submit(self, text: str) -> Iterator[dict[str, Any]]:
        """提交一条用户 prompt;返回该 submission 的事件迭代器(字典)。

        迭代器结束条件:`turn_complete` / `turn_aborted` / `shutdown_complete`,
        或与子进程的连接断开。
        """
        op: Op = {
            "type": "user_input",
            "items": [{"type": "text", "text": text}],
        }
        return self._submit_op(op)

    def submit_op(self, op: Op, *, submission_id: Optional[str] = None) -> Iterator[dict[str, Any]]:
        return self._submit_op(op, submission_id=submission_id)

    def prompt(self, text: str, *, timeout_secs: Optional[float] = None) -> str:
        """高层便捷:`prompt(text)` → 最终 assistant 文本。

        聚合 `agent_message_delta` / `agent_message`,遇到 `turn_complete`
        结束;`turn_aborted` / `error` 或终态前断线抛错。

        全量 `agent_message` 到达时**清空**已累计的 delta 缓冲 ——
        协议允许同一轮 delta 与全量混合下发,不去重会产生重复文本
        (当前引擎两种形态互斥,本规则为防御性语义)。
        """
        # 修复原因/依据:prompt() 在收到 error 事件抛异常或提前退出时,若不主动摘除监听器,
        # _sub_listeners 会永久泄漏该 submission_id 条目;用 try/finally 确保必然调用 it.close()。
        deadline: Optional[float] = None
        if timeout_secs is not None:
            if (
                isinstance(timeout_secs, bool)
                or not isinstance(timeout_secs, (int, float))
                or not math.isfinite(timeout_secs)
                or timeout_secs < 0
                or timeout_secs > 2_147_483.647
            ):
                raise ValueError(f"invalid timeout_secs: {timeout_secs}")
            deadline = time.monotonic() + timeout_secs
        out: list[str] = []
        it = self.submit(text)
        first = True
        try:
            while True:
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 and not first:
                        raise RuntimeError(f"prompt timed out after {timeout_secs}s")
                    first = False
                    try:
                        ev = it._next_event(max(0.0, remaining))
                    except queue.Empty:
                        raise RuntimeError(f"prompt timed out after {timeout_secs}s") from None
                    except StopIteration:
                        break
                else:
                    try:
                        ev = next(it)
                    except StopIteration:
                        break
                msg = ev["msg"]
                t = msg.get("type")
                if t == "agent_message_delta":
                    out.append(msg["delta"])
                elif t == "agent_message_reset":
                    # 修复原因/依据:底层流失败重开前下发 agent_message_reset,必须清空已收 delta 缓冲防两次输出拼接。
                    out.clear()
                elif t == "agent_message":
                    # 全量消息覆盖 delta 缓冲:全量是权威快照。
                    out = [msg["text"]]
                elif t == "turn_complete":
                    return "".join(out)
                elif t == "turn_aborted":
                    raise RuntimeError(f"zhuye turn aborted: {msg.get('reason')}")
                elif t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before turn_complete")
        finally:
            it.close()

    def interrupt(self, child_id: Optional[str] = None) -> None:
        self._write_submission(
            _build_submission({"type": "interrupt", "child_id": child_id})
        )

    def approve(
        self,
        approval_id: str,
        decision: ReviewDecision,
    ) -> None:
        """响应 `EventMsg::ApprovalRequest` / `HookApprovalRequest`。

        `decision` 是 wire 形态的 `ReviewDecision`(serde snake_case):
        `"approve"` / `"approve_for_session"`,或
        `{"approve_edited": {"edited_args": ...}}` / `{"deny": {"reason": "..."}}` /
        `{"reject_for_session": {"reason": "..."}}`。透传 wire 值,不做形状转换。
        """
        self._write_submission(
            _build_submission(
                {"type": "tool_approval", "id": approval_id, "decision": decision}
            )
        )

    def respond_mcp_elicitation(
        self,
        request_id: str,
        action: str,
        content: Optional[dict[str, Any]] = None,
    ) -> None:
        """响应 `EventMsg::McpElicitation`。

        `action` 取 `"accept"` / `"decline"` / `"cancel"`;`content` 是表单值
        对象,键名取事件 `kind.fields[].name`(服务端 schema 属性名,不可改写)。
        `link` 形态可省略 `content`。

        不回执时引擎按 TTL(默认 300s)以 `cancel` 了结该请求 —— fail-closed。
        """
        self._write_submission(
            _build_submission(
                {
                    "type": "mcp_elicitation_response",
                    "id": request_id,
                    "action": action,
                    "content": content,
                }
            )
        )

    @property
    def plugins_configured(self) -> Optional[PluginsConfigured]:
        """握手阶段服务端上报的插件启用与 profile 快照（若服务端支持则立即可读）。"""
        return self._plugins_configured

    def query_plugins(self) -> PluginState:
        """主动查询当前会话生效的插件状态快照（发送 `Op::QueryPlugins`）。"""
        it = self._submit_op({"type": "query_plugins"})
        try:
            for ev in it:
                msg = ev["msg"]
                t = msg.get("type")
                if t == "plugin_state":
                    return msg  # type: ignore[return-value]
                if t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before plugin_state")
        finally:
            it.close()

    def rename_session(self, title: str) -> SessionTitleUpdated:
        """显式重命名当前会话标题（发送 `Op::RenameSession`）。"""
        it = self._submit_op({"type": "rename_session", "title": title})
        try:
            for ev in it:
                msg = ev["msg"]
                t = msg.get("type")
                if t == "session_title_updated":
                    return msg  # type: ignore[return-value]
                if t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before session_title_updated")
        finally:
            it.close()

    def query_pending_interactions(self) -> PendingInteractions:
        """查询当前会话仍在等待人机应答的挂起交互列表（发送 `Op::QueryPendingInteractions`）。"""
        it = self._submit_op({"type": "query_pending_interactions"})
        try:
            for ev in it:
                msg = ev["msg"]
                t = msg.get("type")
                if t == "pending_interactions":
                    return msg  # type: ignore[return-value]
                if t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before pending_interactions")
        finally:
            it.close()

    def fork_at_turn(
        self,
        to_turn_id: Optional[str] = None,
        *,
        restore_files: bool = False,
        label: Optional[str] = None,
    ) -> SessionForked:
        """从历史回合点分叉出独立子会话（发送 `Op::ForkAtTurn`）。"""
        op: dict[str, Any] = {"type": "fork_at_turn", "restore_files": restore_files}
        if to_turn_id is not None:
            op["to_turn_id"] = to_turn_id
        if label is not None:
            op["label"] = label
        it = self._submit_op(op)
        try:
            for ev in it:
                msg = ev["msg"]
                t = msg.get("type")
                if t == "session_forked":
                    return msg  # type: ignore[return-value]
                if t == "error":
                    raise RuntimeError(f"zhuye error: {msg.get('code')}: {msg.get('message')}")
            raise RuntimeError("zhuye stream ended before session_forked")
        finally:
            it.close()

    def next_global_event(self, timeout_secs: Optional[float] = None) -> Optional[Event]:
        """读取一条全局事件;超时抛 queue.Empty,stdout EOF 后返回 None。

        与 submit 的事件迭代器独立;未知事件也原样返回。
        """
        return self._global_queue.get(timeout=timeout_secs)

    def close(self) -> None:
        """发 Shutdown → 等 ShutdownComplete → 关子进程。幂等。"""
        with self._write_lock:
            if self._closed:
                return
            self._closed = True
            try:
                self._write_submission_unchecked(_build_submission({"type": "shutdown"}))
            except Exception:
                pass
            # 关 stdin 让子进程也能在写入失败时感知 EOF。
            if self._proc.stdin:
                try:
                    self._proc.stdin.close()
                except Exception:
                    pass
        # 等待子进程优雅退出(短上限,超时强杀)。
        try:
            self._proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            self._proc.kill()
            self._proc.wait()
        self._global_queue.clear()

    # ── 内部 ──────────────────────────────────────────────────────────

    def _wait_handshake(self, timeout_secs: float) -> None:
        """等待 `session_configured` 握手。

        等待期间轮询子进程存活状态 —— serve 因配置错误等
        原因启动即死时,立刻抛出携带退出码与 **stderr 尾部**(真实错误
        原因)的异常;不再傻等满超时后报泛化的 timed out。
        """
        deadline = time.monotonic() + timeout_secs
        while not self._handshake_event.wait(timeout=0.1):
            rc = self._proc.poll()
            if rc is not None:
                self.close()
                raise RuntimeError(
                    f"zhuye serve exited during handshake (code={rc}): "
                    f"{self._stderr_tail_text()}"
                )
            if time.monotonic() >= deadline:
                self.close()
                tail = self._stderr_tail_text()
                suffix = f" stderr tail: {tail}" if tail else ""
                raise RuntimeError(
                    f"zhuye serve handshake timed out after {timeout_secs}s{suffix}"
                )

    def _stderr_tail_text(self) -> str:
        """拼出 stderr 尾部文本(诊断用;解码失败容错)。"""
        return " | ".join(
            chunk.decode("utf-8", errors="replace").strip()
            for chunk in self._stderr_tail
            if chunk.strip()
        )

    def _reader_loop(self) -> None:
        """消费 stdout,逐行解析 Event;分发到全局 / 按 submission id 的队列。

        同时兼容 bytes 与 str:subprocess 默认(非 text 模式)stdout 是
        `BufferedReader`,`readline()` 返回 bytes、EOF 返回 `b""`;若调用方
        传入了 text 流则返回 str、EOF 返回 `""`。两种空值都为 falsy,
        统一用 `if not raw: break` 判断,避免 `iter(callable, sentinel)`
        在哨兵类型不匹配时的隐式行为(bytes 流下 `""` 哨兵永不命中,
        会无限自旋)。
        """
        assert self._proc.stdout is not None
        while True:
            try:
                raw = self._proc.stdout.readline()
            except Exception:
                break
            if not raw:  # EOF:b"" / ""
                break
            if isinstance(raw, bytes):
                line = raw.decode("utf-8", errors="replace")
            else:
                line = raw
            line = line.rstrip("\r\n")
            if not line:
                continue
            try:
                obj = json.loads(line)
            except (json.JSONDecodeError, TypeError):
                continue
            self._dispatch(obj)
        self._on_eof()

    def _dispatch(self, obj: dict[str, Any]) -> None:
        """单条 Event 路由:握手、远程工具请求、全局队列或按 id 回调。"""
        msg = obj.get("msg") or {}
        if msg.get("type") == "plugins_configured":
            self._plugins_configured = msg  # type: ignore[assignment]
            if not self._handshake_event.is_set() and obj.get("id", "") == EVENT_ID_NONE:
                # 修复原因/依据:serve 握手在 session_configured 前发出 plugins_configured;
                # 此处缓存到 `agent.plugins_configured`,同时维持既有 `next_global_event`
                # 队列以 `session_configured` 为首条的向后兼容契约。
                return
        if msg.get("type") == "session_configured" and not self._handshake_event.is_set():
            self._handshake_event.set()
        # 远程工具请求在 wire 上是全局事件(id="",见 PROTOCOL.md §5):
        # 无论 id 是什么都先于路由拦截,交给注册的本地 handler 执行。
        # handler 在独立线程跑 —— reader 线程必须继续消费 stdout(并行
        # 多次工具调用 / handler 内部再调 prompt() 都不能卡死读取)。
        if msg.get("type") == "tool_execution_request":
            threading.Thread(
                target=self._handle_tool_request_safely,
                args=(msg.get("call_id", ""), msg.get("tool", ""), msg.get("args") or {}),
                daemon=True,
            ).start()
            return
        if msg.get("type") == "hook_invocation_request":
            threading.Thread(
                target=self._handle_hook_request_safely,
                args=(msg,),
                daemon=True,
            ).start()
            return
        if msg.get("type") == "tool_execution_cancel" and self._on_tool_cancel is not None:
            cb = self._on_tool_cancel
            threading.Thread(
                target=cb,
                args=(msg.get("call_id", ""), msg.get("reason")),
                daemon=True,
            ).start()
        if msg.get("type") == "approval_request" and self._on_approval is not None:
            cb = self._on_approval
            threading.Thread(
                target=self._handle_approval_callback,
                args=(cb, msg),
                daemon=True,
            ).start()
            return
        if msg.get("type") == "ask_user_question" and self._on_ask_question is not None:
            cb_q = self._on_ask_question
            threading.Thread(
                target=self._handle_ask_question_callback,
                args=(cb_q, msg),
                daemon=True,
            ).start()
            return
        if msg.get("type") == "ask_user_input" and self._on_ask_input is not None:
            cb_i = self._on_ask_input
            threading.Thread(
                target=self._handle_ask_input_callback,
                args=(cb_i, msg),
                daemon=True,
            ).start()
            return
        if msg.get("type") == "mcp_elicitation" and self._on_elicitation is not None:
            cb_e = self._on_elicitation
            threading.Thread(
                target=self._handle_elicitation_callback,
                args=(cb_e, msg),
                daemon=True,
            ).start()
            return
        ev_id = obj.get("id", "")
        if ev_id == EVENT_ID_NONE:
            self._global_queue.put(obj)
            return
        with self._sub_lock:
            cb = self._sub_listeners.get(ev_id)
        if cb is not None:
            cb(obj)

    def _on_eof(self) -> None:
        """stdout EOF:唤醒所有仍挂起的 submission 监听者,结束其迭代器。"""
        with self._sub_lock:
            stale = list(self._sub_listeners.items())
            self._sub_listeners.clear()
        for _sub_id, cb in stale:
            cb(None)
        self._global_queue.put(None)

    def _submit_op(
        self,
        op: Op,
        *,
        submission_id: Optional[str] = None,
    ) -> Iterator[dict[str, Any]]:
        sub_id = submission_id or str(uuid.uuid4())
        # 必须在写 stdin 之前注册 listener,否则首批事件可能在注册前到达。
        # 用 queue 隔离 listener 提前关闭 vs 收尾。
        q: queue.Queue[Optional[dict[str, Any]]] = queue.Queue()
        def _push(ev: Optional[dict[str, Any]]) -> None:
            q.put(ev)
        with self._sub_lock:
            self._sub_listeners[sub_id] = _push
        try:
            self._write_submission(_build_submission(op, sub_id))
        except Exception:
            with self._sub_lock:
                self._sub_listeners.pop(sub_id, None)
            raise
        return _SubmissionIterator(q, sub_id, self)

    def _write_submission(self, sub: dict[str, Any]) -> None:
        # 检查与写入在同一把锁内,避免 close 与工具回执并发写入。
        with self._write_lock:
            if self._closed:
                raise RuntimeError("agent is closed")
            self._write_submission_unchecked(sub)

    def _write_submission_unchecked(self, sub: dict[str, Any]) -> None:
        """调用方持有写锁;允许 close 在标记关闭后发送最后一条 shutdown。"""
        assert self._proc.stdin is not None
        self._proc.stdin.write((json.dumps(sub) + "\n").encode("utf-8"))
        self._proc.stdin.flush()

    def _handle_tool_request_safely(
        self,
        call_id: str,
        tool: str,
        args: dict[str, Any],
    ) -> None:
        """worker 线程入口:执行 handler 并回执;异常兜底不炸线程。"""
        try:
            self._handle_tool_request(call_id, tool, args)
        except Exception:
            pass

    def _handle_tool_request(
        self,
        call_id: str,
        tool: str,
        args: dict[str, Any],
    ) -> None:
        entry = self._tools.get(tool)
        if entry is None:
            self._write_submission(
                _build_submission(
                    {
                        "type": "tool_execution_response",
                        "call_id": call_id,
                        "output": _text_output(
                            f"tool '{tool}' not registered in this SDK",
                            is_error=True,
                        ),
                    }
                )
            )
            return
        try:
            output = entry.handler(args)
        except Exception as exc:  # noqa: BLE001
            self._write_submission(
                _build_submission(
                    {
                        "type": "tool_execution_response",
                        "call_id": call_id,
                        "output": _text_output(str(exc), is_error=True),
                    }
                )
            )
            return
        self._write_submission(
            _build_submission(
                {
                    "type": "tool_execution_response",
                    "call_id": call_id,
                    "output": output,
                }
            )
        )

    def _handle_hook_request_safely(self, msg: dict[str, Any]) -> None:
        invocation_id = msg.get("invocation_id", "")
        hook_name = msg.get("hook_name", "")
        entry = self._hooks.get(hook_name)
        if entry is None:
            decision: dict[str, Any] = {
                "decision": "deny",
                "reason": f"remote hook '{hook_name}' not registered in SDK",
            }
        else:
            try:
                res = entry.handler(msg.get("payload") or {})
                decision = res if isinstance(res, dict) else {"decision": "deny", "reason": "invalid hook return type"}
            except Exception as exc:  # noqa: BLE001
                decision = {"decision": "deny", "reason": f"hook exception: {exc}"}
        try:
            self._write_submission(
                _build_submission(
                    {
                        "type": "hook_invocation_response",
                        "invocation_id": invocation_id,
                        "decision": decision,
                    }
                )
            )
        except Exception:
            pass

    def _handle_approval_callback(self, cb: ApprovalCallback, msg: dict[str, Any]) -> None:
        req_id = msg.get("request_id", "")
        try:
            decision = cb(msg)
        except Exception as exc:  # noqa: BLE001
            decision = {"deny": {"reason": f"approval callback error: {exc}"}}
        kind = (msg.get("kind") or {}).get("type", "tool")
        op_type = "hook_approval" if kind == "hook" else "tool_approval"
        try:
            self._write_submission(
                _build_submission({"type": op_type, "id": req_id, "decision": decision})
            )
        except Exception:
            pass

    def _handle_ask_question_callback(self, cb: AskQuestionCallback, msg: dict[str, Any]) -> None:
        req_id = msg.get("id", "") or msg.get("request_id", "")
        try:
            answers = cb(msg)
            self._write_submission(
                _build_submission(
                    {"type": "ask_user_question_response", "id": req_id, "answers": answers}
                )
            )
        except Exception:
            pass

    def _handle_ask_input_callback(self, cb: AskInputCallback, msg: dict[str, Any]) -> None:
        req_id = msg.get("id", "") or msg.get("request_id", "")
        try:
            text = cb(msg)
            self._write_submission(
                _build_submission(
                    {"type": "ask_user_input_response", "id": req_id, "text": text}
                )
            )
        except Exception:
            pass

    def _handle_elicitation_callback(self, cb: ElicitationCallback, msg: dict[str, Any]) -> None:
        req_id = msg.get("request_id", "")
        try:
            action, content = cb(msg)
            self.respond_mcp_elicitation(req_id, action, content)
        except Exception:
            try:
                self.respond_mcp_elicitation(req_id, "cancel", None)
            except Exception:
                pass


class _SubmissionIterator(Iterator[dict[str, Any]]):
    """按 submission id 路由的事件迭代器。"""

    def __init__(
        self,
        q: queue.Queue[Optional[dict[str, Any]]],
        sub_id: str,
        agent: ZhuyeAgent,
    ) -> None:
        self._q = q
        self._sub_id = sub_id
        self._agent = agent
        # 终态事件(turn_complete 等)已 yield 后置 True:再次 __next__
        # 直接 StopIteration,否则会永久阻塞在 q.get()(listener 已摘除,
        # 不会再有事件入队)。
        self._done = False

    def __iter__(self) -> "_SubmissionIterator":
        return self

    def close(self) -> None:
        """提前结束迭代并从 agent 监听器表中摘除该 submission,防止异常或 early-break 泄漏。"""
        self._done = True
        with self._agent._sub_lock:
            self._agent._sub_listeners.pop(self._sub_id, None)
        # 修复原因/依据：若另一线程正在 asyncio.to_thread(next(it)) 上阻塞等待，不投递 None 哨兵会永久挂起。
        self._q.put(None)

    def __enter__(self) -> "_SubmissionIterator":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def __next__(self) -> dict[str, Any]:
        return self._next_event(None)

    def _next_event(self, timeout_secs: Optional[float]) -> dict[str, Any]:
        if self._done:
            raise StopIteration
        ev = self._q.get() if timeout_secs is None else self._q.get(timeout=timeout_secs)
        if ev is None:
            # EOF / 通道关闭:抛出 StopIteration 即可。
            self._done = True
            raise StopIteration
        msg = ev.get("msg") or {}
        if _is_terminal(msg):
            self._done = True
            # 收尾:从 agent 注册表中移除 listener(若还在)。
            with self._agent._sub_lock:
                self._agent._sub_listeners.pop(self._sub_id, None)
        return ev


# ── helpers ───────────────────────────────────────────────────────────────


def _build_submission(op: dict[str, Any], sub_id: Optional[str] = None) -> dict[str, Any]:
    return {"id": sub_id or str(uuid.uuid4()), "op": op}


def _forward_stream(
    src: Any,
    dst_fd: Optional[int],
    callback: Optional[Callable[[bytes], None]],
    tail: "collections.deque[bytes]",
) -> None:
    """把 src 流逐块分发。

    分发优先级:`callback`(SDK 接管)→ `dst_fd`(透传宿主
    stdout/stderr)→ 两者皆无(静默丢弃)。无论哪种模式,最近若干块
    都追加进 `tail` ring buffer —— 子进程握手期死亡时,
    `_wait_handshake` 用它把真实错误带进异常。失败时静默退出,
    子进程关闭路径不应该让主进程崩。
    """
    import sys
    target = None
    if callback is None and dst_fd is not None:
        target = sys.stdout if dst_fd == 1 else sys.stderr if dst_fd == 2 else None
    # read1 只存在于缓冲流(BufferedReader);裸 FileIO 回退 read()。
    read_chunk = getattr(src, "read1", None) or src.read
    active_callback = callback
    try:
        for chunk in iter(read_chunk, b""):
            tail.append(chunk)
            if active_callback is not None:
                try:
                    active_callback(chunk)
                except Exception:
                    # 修复原因/依据：回调抛错时仅禁用回调并继续排空管道至 EOF，防子进程写满 stderr 管道死锁。
                    active_callback = None
            elif target is not None:
                try:
                    target.buffer.write(chunk)
                    target.flush()
                except Exception:
                    target = None
    except Exception:
        return
    finally:
        try:
            src.close()
        except Exception:
            pass
