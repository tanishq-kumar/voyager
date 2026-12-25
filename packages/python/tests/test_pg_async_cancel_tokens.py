"""PostgreSQL bridge async cancellation releases tokens and never blocks the loop."""

from __future__ import annotations

import asyncio
import concurrent.futures
import threading
import time
from typing import Any
from unittest.mock import MagicMock

import pytest
from voyager_ogm.bridges import AsyncPostgresBridge
from voyager_ogm.bridges import postgres as postgres_module
from voyager_ogm.bridges.postgres import _run_pg_async_cancelable


def test_double_cancel_while_worker_queued_releases_cancel_token() -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        executor = concurrent.futures.ThreadPoolExecutor(max_workers=1)
        loop.set_default_executor(executor)
        gate = threading.Event()
        blocker = loop.run_in_executor(None, gate.wait)
        bridge = AsyncPostgresBridge(MagicMock(), dialect="sql_pgq")
        calls: list[object] = []
        original = bridge.sync_bridge._mark_cancel_token

        def mark(token: object) -> tuple[bool, bool, bool]:
            calls.append(token)
            return original(token)

        bridge.sync_bridge._mark_cancel_token = mark
        task: asyncio.Task[object] | None = None
        try:
            for _ in range(3):
                calls.clear()
                task = asyncio.create_task(bridge.execute("SELECT 1"))
                await asyncio.sleep(0)
                assert len(bridge.sync_bridge._active_cancel_tokens) == 1
                task.cancel()
                for _ in range(10):
                    if calls:
                        break
                    await asyncio.sleep(0)
                assert calls, "task cancellation never reached the cancel request"
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
                await asyncio.sleep(0)
                assert bridge.sync_bridge._active_cancel_tokens == []
                assert bridge.cancel() is False
                task = None
        finally:
            if task is not None and not task.done():
                task.cancel()
            gate.set()
            await blocker
            executor.shutdown(wait=True)

    asyncio.run(scenario())


def test_double_cancel_while_worker_running_waits_for_worker_and_releases_token() -> None:
    async def scenario() -> None:
        bridge = AsyncPostgresBridge(MagicMock(), dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()
        finished = threading.Event()

        def blocking() -> int:
            started.set()
            token = bridge.sync_bridge._cancel_thread_state.token
            with bridge.sync_bridge._io_guard(token, None):
                gate.wait(timeout=5)
                finished.set()
            return 7

        task: asyncio.Task[object] | None = None
        try:
            task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            assert len(bridge.sync_bridge._active_cancel_tokens) == 1

            task.cancel()
            for _ in range(100):
                tokens = bridge.sync_bridge._active_cancel_tokens
                if tokens and tokens[0].event.is_set():
                    break
                await asyncio.sleep(0)
            assert bridge.sync_bridge._active_cancel_tokens[0].event.is_set()

            for _ in range(5):
                task.cancel()
                await asyncio.sleep(0)
            await asyncio.sleep(0.02)
            assert not task.done()
            assert not finished.is_set()
            assert len(bridge.sync_bridge._active_cancel_tokens) == 1

            gate.set()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert finished.is_set()
            assert bridge.sync_bridge._active_cancel_tokens == []
            task = None
        finally:
            gate.set()
            if task is not None and not task.done():
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass

    asyncio.run(scenario())


def test_never_returning_worker_honours_wait_for_timeout() -> None:
    async def scenario() -> None:
        bridge = AsyncPostgresBridge(MagicMock(), dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()
        finished = threading.Event()

        def blocking() -> int:
            started.set()
            gate.wait(timeout=5)
            finished.set()
            return 7

        task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
        try:
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            began = time.monotonic()
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(task, timeout=0.2)
            assert time.monotonic() - began < 0.5
            assert bridge.sync_bridge._active_cancel_tokens == []
        finally:
            gate.set()
            if not task.done():
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass
        for _ in range(100):
            if finished.is_set():
                break
            await asyncio.sleep(0.01)
        assert finished.is_set()

    asyncio.run(scenario())


def test_in_flight_worker_wait_is_bounded_and_releases_token(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(postgres_module, "_PG_CANCEL_TIMEOUT", 0.1)

    async def scenario() -> None:
        bridge = AsyncPostgresBridge(MagicMock(), dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()

        def blocking() -> int:
            started.set()
            token = bridge.sync_bridge._cancel_thread_state.token
            with bridge.sync_bridge._io_guard(token, None):
                gate.wait(timeout=5)
            return 7

        task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
        try:
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            began = time.monotonic()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            elapsed = time.monotonic() - began
            assert 0.05 <= elapsed < 0.6
            assert bridge.sync_bridge._active_cancel_tokens == []
        finally:
            gate.set()

    asyncio.run(scenario())


def test_in_flight_never_returning_worker_wait_for_is_bounded(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cancel_timeout = 0.1
    monkeypatch.setattr(postgres_module, "_PG_CANCEL_TIMEOUT", cancel_timeout)

    async def scenario() -> None:
        bridge = AsyncPostgresBridge(MagicMock(), dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()
        finished = threading.Event()

        def blocking() -> int:
            token = bridge.sync_bridge._cancel_thread_state.token
            with bridge.sync_bridge._io_guard(token, None):
                started.set()
                gate.wait(timeout=5)
                finished.set()
            return 7

        task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
        try:
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            wait_timeout = 0.05
            began = time.monotonic()
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(task, timeout=wait_timeout)
            elapsed = time.monotonic() - began
            assert elapsed < cancel_timeout + 0.5
            assert task.done()
            assert not finished.is_set()
            assert bridge.sync_bridge._active_cancel_tokens == []
        finally:
            gate.set()
            if not task.done():
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass
        for _ in range(100):
            if finished.is_set():
                break
            await asyncio.sleep(0.01)
        assert finished.is_set()

    asyncio.run(scenario())


def test_never_returning_server_cancel_wait_for_is_bounded(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cancel_timeout = 0.1
    monkeypatch.setattr(postgres_module, "_PG_CANCEL_TIMEOUT", cancel_timeout)

    async def scenario() -> None:
        cancel_started = threading.Event()
        cancel_gate = threading.Event()
        cancel_finished = threading.Event()
        conn = MagicMock()

        def blocking_cancel(*args: Any, **kwargs: Any) -> None:
            cancel_started.set()
            cancel_gate.wait(timeout=5)
            cancel_finished.set()

        conn.cancel_safe = blocking_cancel
        bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()

        def blocking() -> int:
            token = bridge.sync_bridge._cancel_thread_state.token
            with bridge.sync_bridge._io_guard(token, None):
                started.set()
                gate.wait(timeout=5)
            return 7

        task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
        try:
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            wait_timeout = 0.05
            began = time.monotonic()
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(task, timeout=wait_timeout)
            elapsed = time.monotonic() - began
            assert cancel_started.is_set()
            assert elapsed < cancel_timeout + 0.5
            assert task.done()
            assert bridge.sync_bridge._active_cancel_tokens == []
        finally:
            cancel_gate.set()
            gate.set()
            if not task.done():
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass
        for _ in range(100):
            if cancel_finished.is_set():
                break
            await asyncio.sleep(0.01)
        assert cancel_finished.is_set()

    asyncio.run(scenario())


def test_async_cancel_sends_server_cancel_off_the_event_loop() -> None:
    async def scenario() -> None:
        conn = MagicMock()

        def slow_cancel_safe(*args: Any, **kwargs: Any) -> None:
            time.sleep(0.4)
            return None

        conn.cancel_safe = slow_cancel_safe
        bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
        started = threading.Event()
        gate = threading.Event()

        def blocking() -> int:
            started.set()
            token = bridge.sync_bridge._cancel_thread_state.token
            with bridge.sync_bridge._io_guard(token, None):
                gate.wait(timeout=5)
            return 1

        ticks: list[float] = []

        async def heartbeat() -> None:
            began = time.monotonic()
            for _ in range(12):
                await asyncio.sleep(0.03)
                ticks.append(time.monotonic() - began)

        task = asyncio.create_task(_run_pg_async_cancelable(blocking, bridge.sync_bridge))
        heartbeat_task = asyncio.create_task(heartbeat())
        try:
            for _ in range(100):
                if started.is_set():
                    break
                await asyncio.sleep(0)
            assert started.is_set()
            task.cancel()
            await asyncio.sleep(0.5)
            gate.set()
            with pytest.raises(asyncio.CancelledError):
                await task
            await heartbeat_task
            gaps = [b - a for a, b in zip([0.0, *ticks[:-1]], ticks, strict=True)]
            assert max(gaps) < 0.2, ticks
            assert bridge.sync_bridge._active_cancel_tokens == []
        finally:
            gate.set()
            if not task.done():
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass
            if not heartbeat_task.done():
                heartbeat_task.cancel()
                try:
                    await heartbeat_task
                except BaseException:
                    pass

    asyncio.run(scenario())
