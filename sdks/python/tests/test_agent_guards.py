"""Python SDK 生命周期与管道防死锁回归测试。"""

from __future__ import annotations

import collections
import io
import queue
import threading

from zhuye.agent import _GlobalEventQueue, _SubmissionIterator, _forward_stream


def test_global_event_queue_ignores_eof_sentinel_after_clear() -> None:
    """close()/clear() 后 reader 线程再投递 EOF 哨兵 None 不应抛异常。"""
    q = _GlobalEventQueue()
    q.clear()
    q.put(None)  # 应静默返回，不抛 OSError


def test_submission_iterator_close_unblocks_waiting_consumer() -> None:
    """close() 必须向队列投递 None 哨兵以唤醒阻塞中的并发消费者。"""

    class _DummyAgent:
        def __init__(self) -> None:
            self._sub_lock = threading.Lock()
            self._sub_listeners: dict[str, queue.Queue] = {"s1": queue.Queue()}

    agent = _DummyAgent()
    ev_q = agent._sub_listeners["s1"]
    it = _SubmissionIterator(ev_q, "s1", agent)  # type: ignore[arg-type]

    result: list[str] = []

    def _reader() -> None:
        try:
            next(it)
            result.append("yielded")
        except StopIteration:
            result.append("stopped")

    t = threading.Thread(target=_reader, daemon=True)
    t.start()
    it.close()
    t.join(timeout=2.0)
    assert not t.is_alive(), "close() 后等待线程不应继续阻塞"
    assert result == ["stopped"]
    assert "s1" not in agent._sub_listeners


def test_forward_stream_drains_pipe_after_callback_error() -> None:
    """on_stderr 回调抛错后仍须继续读取并排空剩余数据至 EOF，防管道写满死锁。"""
    data = b"first-chunk\n" + b"second-chunk\n" + b"final-tail"
    src = io.BytesIO(data)
    tail: collections.deque[bytes] = collections.deque(maxlen=16)
    calls = 0

    def _failing_cb(_chunk: bytes) -> None:
        nonlocal calls
        calls += 1
        raise RuntimeError("boom")

    _forward_stream(src, None, _failing_cb, tail)
    assert calls == 1, "回调异常后应停止继续调用坏回调"
    assert b"".join(tail) == data, "回调异常后仍须完整排空流"
