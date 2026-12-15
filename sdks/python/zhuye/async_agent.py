"""AsyncZhuyeAgent —— 基于标准库 asyncio 的零依赖异步 Python 封装。

支持 ``async with AsyncZhuyeAgent.spawn(...) as agent:`` 与 ``async for ev in agent.submit(...)``，
同时兼容同步与 ``async def`` 的工具、钩子及人机交互回调。
"""

from __future__ import annotations

import asyncio
import inspect
import subprocess
from typing import Any, AsyncIterator, Callable, Optional

from .agent import (
    ApprovalCallback,
    AskInputCallback,
    AskQuestionCallback,
    ElicitationCallback,
    HookHandler,
    ToolCancelCallback,
    ToolHandler,
    ZhuyeAgent,
    ZhuyeAgentOptions,
)
from .protocol import (
    CustomEvent,
    Event,
    Op,
    PendingInteractions,
    PluginState,
    PluginsConfigured,
    ReviewDecision,
    SessionForked,
    SessionTitleUpdated,
    ToolOutput,
)


def _adapt_sync_or_async(fn: Optional[Callable[..., Any]], loop: asyncio.AbstractEventLoop) -> Optional[Callable[..., Any]]:
    if fn is None:
        return None
    if inspect.iscoroutinefunction(fn):
        def _wrapped(*args: Any, **kwargs: Any) -> Any:
            return asyncio.run_coroutine_threadsafe(fn(*args, **kwargs), loop).result()
        return _wrapped
    def _sync_wrapped(*args: Any, **kwargs: Any) -> Any:
        res = fn(*args, **kwargs)
        if inspect.isawaitable(res):
            return asyncio.run_coroutine_threadsafe(res, loop).result()
        return res
    return _sync_wrapped


class AsyncZhuyeAgent:
    """`ZhuyeAgent` 的 `asyncio` 异步门面（零第三方运行时依赖）。"""

    def __init__(self, inner: ZhuyeAgent) -> None:
        self._inner = inner

    @classmethod
    async def spawn(cls, options: Optional[ZhuyeAgentOptions] = None) -> "AsyncZhuyeAgent":
        loop = asyncio.get_running_loop()
        opts = options or ZhuyeAgentOptions()
        adapted = ZhuyeAgentOptions(
            bin=opts.bin,
            cwd=opts.cwd,
            env=opts.env,
            handshake_timeout_secs=opts.handshake_timeout_secs,
            on_stderr=opts.on_stderr,
            forward_stderr=opts.forward_stderr,
            plugins=opts.plugins,
            disabled_plugins=opts.disabled_plugins,
            plugin_profile=opts.plugin_profile,
            on_approval=_adapt_sync_or_async(opts.on_approval, loop),
            on_ask_question=_adapt_sync_or_async(opts.on_ask_question, loop),
            on_ask_input=_adapt_sync_or_async(opts.on_ask_input, loop),
            on_elicitation=_adapt_sync_or_async(opts.on_elicitation, loop),
            on_tool_cancel=_adapt_sync_or_async(opts.on_tool_cancel, loop),
        )
        inner = await asyncio.to_thread(ZhuyeAgent.spawn, adapted)
        return cls(inner)

    @classmethod
    async def from_popen(
        cls,
        proc: subprocess.Popen[bytes],
        handshake_timeout_secs: float = 30.0,
    ) -> "AsyncZhuyeAgent":
        inner = await asyncio.to_thread(ZhuyeAgent.from_popen, proc, handshake_timeout_secs)
        return cls(inner)

    @property
    def plugins_configured(self) -> Optional[PluginsConfigured]:
        return self._inner.plugins_configured

    async def register_tool(
        self,
        name: str,
        description: str,
        parameters: dict[str, Any],
        handler: Callable[[dict[str, Any]], Any],
    ) -> None:
        loop = asyncio.get_running_loop()
        adapted = _adapt_sync_or_async(handler, loop)
        assert adapted is not None
        await asyncio.to_thread(self._inner.register_tool, name, description, parameters, adapted)

    async def unregister_tools(self, names: list[str]) -> None:
        await asyncio.to_thread(self._inner.unregister_tools, names)

    async def emit_tool_delta(self, call_id: str, chunk: str, *, stream: str = "stdout") -> None:
        await asyncio.to_thread(
            lambda: self._inner.emit_tool_delta(call_id, chunk, stream=stream)
        )

    async def register_hook(
        self,
        name: str,
        events: list[str],
        handler: Callable[[dict[str, Any]], Any],
        *,
        matcher: Optional[str] = None,
    ) -> None:
        loop = asyncio.get_running_loop()
        adapted = _adapt_sync_or_async(handler, loop)
        assert adapted is not None
        await asyncio.to_thread(
            lambda: self._inner.register_hook(name, events, adapted, matcher=matcher)
        )

    async def unregister_hooks(self, names: list[str]) -> None:
        await asyncio.to_thread(self._inner.unregister_hooks, names)

    async def submit(self, prompt: str, **kwargs: Any) -> AsyncIterator[dict[str, Any]]:
        it = await asyncio.to_thread(lambda: self._inner.submit(prompt, **kwargs))
        try:
            while True:
                ev = await asyncio.to_thread(lambda: next(it, None))
                if ev is None:
                    break
                yield ev
        finally:
            it.close()

    async def submit_op(self, op: Op, *, submission_id: Optional[str] = None) -> AsyncIterator[dict[str, Any]]:
        it = await asyncio.to_thread(
            lambda: self._inner.submit_op(op, submission_id=submission_id)
        )
        try:
            while True:
                ev = await asyncio.to_thread(lambda: next(it, None))
                if ev is None:
                    break
                yield ev
        finally:
            it.close()

    async def prompt(self, text: str, **kwargs: Any) -> str:
        return await asyncio.to_thread(lambda: self._inner.prompt(text, **kwargs))

    async def interrupt(self, child_id: Optional[str] = None) -> None:
        await asyncio.to_thread(self._inner.interrupt, child_id)

    async def approve(self, approval_id: str, decision: ReviewDecision) -> None:
        await asyncio.to_thread(self._inner.approve, approval_id, decision)

    async def query_plugins(self) -> PluginState:
        return await asyncio.to_thread(self._inner.query_plugins)

    async def rename_session(self, title: str) -> SessionTitleUpdated:
        return await asyncio.to_thread(self._inner.rename_session, title)

    async def query_pending_interactions(self) -> PendingInteractions:
        return await asyncio.to_thread(self._inner.query_pending_interactions)

    async def fork_at_turn(
        self,
        to_turn_id: Optional[str] = None,
        *,
        restore_files: bool = False,
        label: Optional[str] = None,
    ) -> SessionForked:
        return await asyncio.to_thread(
            lambda: self._inner.fork_at_turn(
                to_turn_id, restore_files=restore_files, label=label
            )
        )

    async def send_custom(self, kind: str, payload: Any = None) -> CustomEvent:
        return await asyncio.to_thread(self._inner.send_custom, kind, payload)

    def set_hitl_callbacks(
        self,
        *,
        on_approval: Optional[Callable[[dict[str, Any]], Any]] = None,
        on_ask_question: Optional[Callable[[dict[str, Any]], Any]] = None,
        on_ask_input: Optional[Callable[[dict[str, Any]], Any]] = None,
        on_elicitation: Optional[Callable[[dict[str, Any]], Any]] = None,
        on_tool_cancel: Optional[Callable[[str, Optional[str]], Any]] = None,
    ) -> None:
        loop = asyncio.get_running_loop()
        self._inner.set_hitl_callbacks(
            on_approval=_adapt_sync_or_async(on_approval, loop),
            on_ask_question=_adapt_sync_or_async(on_ask_question, loop),
            on_ask_input=_adapt_sync_or_async(on_ask_input, loop),
            on_elicitation=_adapt_sync_or_async(on_elicitation, loop),
            on_tool_cancel=_adapt_sync_or_async(on_tool_cancel, loop),
        )

    async def next_global_event(self, timeout_secs: Optional[float] = None) -> Optional[Event]:
        return await asyncio.to_thread(self._inner.next_global_event, timeout_secs)

    async def close(self) -> None:
        await asyncio.to_thread(self._inner.close)

    async def __aenter__(self) -> "AsyncZhuyeAgent":
        return self

    async def __aexit__(self, *_: Any) -> None:
        await self.close()


__all__ = [
    "AsyncZhuyeAgent",
    "ApprovalCallback",
    "AskInputCallback",
    "AskQuestionCallback",
    "ElicitationCallback",
    "HookHandler",
    "ToolCancelCallback",
    "ToolHandler",
    "ToolOutput",
]
