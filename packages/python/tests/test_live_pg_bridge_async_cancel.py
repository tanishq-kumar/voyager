"""Cancelling PostgreSQL bridge work cancels the server query and keeps the connection usable."""

from __future__ import annotations

import asyncio
import os
import socket
import threading
import time
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import AsyncSession, Field, Mapped, Node, Query, lit
from voyager_ogm.expressions import FunctionExpr

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
PORTS = [("pg19", 5456)]


def _require_port(port: int, name: str) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return
    except OSError:
        message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


class _CompiledCancelNode(Node):
    __label__ = "ZzPgCancelStreamNode"
    id: Mapped[int] = Field(primary_key=True)


def _compiled_slow_query(seconds: float) -> Any:
    return Query().return_(v=FunctionExpr("pg_sleep", [lit(seconds)])).compile("sql_pgq")


def _connect_observer(psycopg: Any, port: int, app_name: str) -> Any:
    return psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=f"{app_name}_observer",
    )


async def _active_count(observer: Any, app_name: str) -> int:
    with observer.cursor() as cur:
        cur.execute(
            "SELECT count(*) FROM pg_stat_activity "
            "WHERE application_name = %s AND state = 'active'",
            (app_name,),
        )
        return int(cur.fetchone()[0])


async def _wait_for_active(observer: Any, app_name: str, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if await _active_count(observer, app_name) > 0:
            return True
        await asyncio.sleep(0.02)
    return False


async def _wait_for_idle(observer: Any, app_name: str, timeout: float = 2.0) -> int:
    deadline = time.monotonic() + timeout
    active = 1
    while time.monotonic() < deadline:
        active = await _active_count(observer, app_name)
        if active == 0:
            break
        await asyncio.sleep(0.02)
    return active


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_cancelled_execute_cancels_server_query_and_keeps_session_usable(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    app_name = f"zz718_cancel_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph?application_name={app_name}"
    observer = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=f"{app_name}_observer",
    )
    session = AsyncSession(uri, dialect="sql_pgq", backend="bridge")
    try:
        slow_query = Query().return_(v=FunctionExpr("pg_sleep", [lit(4)]))
        task = asyncio.create_task(session.execute(slow_query))
        deadline = time.monotonic() + 3.0
        saw_active = False
        while time.monotonic() < deadline:
            with observer.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_stat_activity "
                    "WHERE application_name = %s AND state = 'active'",
                    (app_name,),
                )
                if cur.fetchone()[0] > 0:
                    saw_active = True
                    break
            await asyncio.sleep(0.05)
        assert saw_active, "server query never appeared in pg_stat_activity"

        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

        cancel_deadline = time.monotonic() + 2.0
        active = 1
        while time.monotonic() < cancel_deadline:
            with observer.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_stat_activity "
                    "WHERE application_name = %s AND state = 'active'",
                    (app_name,),
                )
                active = int(cur.fetchone()[0])
            if active == 0:
                break
            await asyncio.sleep(0.05)
        assert active == 0, "server query was still active after cancellation"

        started = time.monotonic()
        result = await asyncio.wait_for(session.execute(Query().return_(ok=lit(1))), timeout=1.5)
        elapsed = time.monotonic() - started
        assert result.all() == [{"ok": 1}]
        assert elapsed < 1.5
    finally:
        await session.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_cancelled_execute_bulk_cancels_server_query_and_keeps_bridge_usable(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz718_bulk_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    try:
        task = asyncio.create_task(bridge.execute_bulk("SELECT pg_sleep(1)", [{"batch": []}]))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert await _wait_for_idle(observer, app_name) == 0
        assert await asyncio.wait_for(bridge.execute("SELECT 9 AS v"), timeout=1.5) == [{"v": 9}]
    finally:
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_cancelled_transaction_bulk_cancels_server_query_and_keeps_bridge_usable(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz718_txbulk_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    try:
        tx = await bridge.begin_transaction()
        task = asyncio.create_task(tx.execute_bulk("SELECT pg_sleep(1)", [{"batch": []}]))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        await tx.rollback()
        assert await asyncio.wait_for(bridge.execute("SELECT 11 AS v"), timeout=1.5) == [{"v": 11}]
    finally:
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_immediate_cancel_stops_immediately_and_keeps_session_usable(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    app_name = f"zz718_immediate_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph?application_name={app_name}"
    observer = _connect_observer(psycopg, port, app_name)
    session = AsyncSession(uri, dialect="sql_pgq", backend="bridge")
    try:
        for iteration in range(5):
            task = asyncio.create_task(
                session.execute(Query().return_(v=FunctionExpr("pg_sleep", [lit(0.4)])))
            )
            await asyncio.sleep(0)
            started = time.monotonic()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            waited = time.monotonic() - started
            assert waited < 0.25, f"iteration {iteration} waited {waited:.3f}s after cancel"
            assert await _wait_for_idle(observer, app_name) == 0
            result = await asyncio.wait_for(
                session.execute(Query().return_(ok=lit(iteration))), timeout=1.5
            )
            assert result.all() == [{"ok": iteration}]
    finally:
        await session.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_cancel_racing_query_completion_does_not_cancel_next_query(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    class DelayedCancelConnection:
        def __init__(self, raw: Any, delay: float) -> None:
            self._raw = raw
            self._delay = delay

        def __getattr__(self, attr: str) -> Any:
            return getattr(self._raw, attr)

        def cancel_safe(self, *args: Any, **kwargs: Any) -> Any:
            time.sleep(self._delay)
            return self._raw.cancel_safe(*args, **kwargs)

        def cancel(self) -> Any:
            time.sleep(self._delay)
            return self._raw.cancel()

    raw = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    bridge = AsyncPostgresBridge(DelayedCancelConnection(raw, 0.2), dialect="sql_pgq")
    cancel_task: asyncio.Task[bool] | None = None
    query_task: asyncio.Task[list[dict[str, Any]]] | None = None
    try:
        query_task = asyncio.create_task(bridge.execute("SELECT pg_sleep(0.05) AS v"))
        await asyncio.sleep(0.02)
        cancel_task = asyncio.create_task(asyncio.to_thread(bridge.cancel))
        await asyncio.wait_for(query_task, timeout=2.0)
        rows = await asyncio.wait_for(
            bridge.execute("SELECT 42 AS ok FROM (SELECT pg_sleep(1.0)) AS s"), timeout=2.5
        )
        assert rows == [{"ok": 42}]
        assert await asyncio.wait_for(cancel_task, timeout=2.0) is True
        assert await bridge.execute("SELECT 7 AS v") == [{"v": 7}]
    finally:
        for pending in (query_task, cancel_task):
            if pending is not None and not pending.done():
                try:
                    await pending
                except BaseException:
                    pass
        await bridge.close()
        raw.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_double_cancel_while_running_waits_for_worker_and_releases_token(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz718_double_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    try:
        compiled = Query().return_(v=FunctionExpr("pg_sleep", [lit(2.0)])).compile("sql_pgq")
        for iteration in range(5):
            task = asyncio.create_task(
                bridge.execute(compiled.statement, compiled.parameters or {})
            )
            assert await _wait_for_active(observer, app_name)
            task.cancel()
            for _ in range(200):
                tokens = bridge.sync_bridge._active_cancel_tokens
                if tokens and tokens[0].event.is_set():
                    break
                await asyncio.sleep(0)
            assert bridge.sync_bridge._active_cancel_tokens[0].event.is_set()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert bridge.sync_bridge._active_cancel_tokens == [], f"iteration {iteration}"
            assert await _wait_for_idle(observer, app_name) == 0
            assert await asyncio.wait_for(bridge.execute("SELECT 8 AS v"), timeout=1.5) == [
                {"v": 8}
            ]
    finally:
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("method_name", ["stream", "execute_to_arrow", "execute_to_polars"])
async def test_compiled_query_cancels_bridge_stream_and_exports(
    name: str, port: int, method_name: str
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_compiled_{method_name}_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    slow = _compiled_slow_query(1.0)
    try:
        task = asyncio.create_task(
            getattr(bridge, method_name)(slow.statement, slow.parameters or {})
        )
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert await _wait_for_idle(observer, app_name) == 0
        assert await asyncio.wait_for(bridge.execute("SELECT 9 AS v"), timeout=1.5) == [{"v": 9}]
    finally:
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("method_name", ["execute", "execute_to_arrow", "execute_to_polars"])
async def test_compiled_query_cancels_transaction_operations(
    name: str, port: int, method_name: str
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_compiled_tx_{method_name}_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    slow = _compiled_slow_query(1.0)
    tx = None
    try:
        tx = await bridge.begin_transaction()
        task = asyncio.create_task(getattr(tx, method_name)(slow.statement, slow.parameters or {}))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        await tx.rollback()
        tx = None
        assert await asyncio.wait_for(bridge.execute("SELECT 11 AS v"), timeout=1.5) == [{"v": 11}]
    finally:
        if tx is not None:
            try:
                await tx.rollback()
            except Exception:
                pass
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_compiled_query_cancelled_transaction_stream_open_cancels_server_query(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_compiled_tx_stream_cancel_{uuid.uuid4().hex[:8]}"
    tag = uuid.uuid4().hex[:8]
    lock_table = f"zz_pg_stream_lock_{tag}"
    graph = f"zz_pg_stream_graph_{tag}"
    label = _CompiledCancelNode.__label__
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    fixture = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    holder = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    tx = None
    try:
        fixture.execute(f'CREATE TABLE "{lock_table}" (id INTEGER PRIMARY KEY)')
        fixture.execute(
            f'CREATE PROPERTY GRAPH "{graph}" VERTEX TABLES ("{lock_table}" LABEL "{label}")'
        )
        holder.execute("BEGIN")
        holder.execute(f'LOCK TABLE "{lock_table}" IN ACCESS EXCLUSIVE MODE')
        node = _CompiledCancelNode.alias("n")
        compiled = Query.match(node).return_(n=node.id).compile("sql_pgq", graph_name=graph)
        tx = await bridge.begin_transaction()
        task = asyncio.create_task(tx.stream(compiled.statement, compiled.parameters or {}))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        await tx.rollback()
        tx = None
        assert await asyncio.wait_for(bridge.execute("SELECT 12 AS v"), timeout=1.5) == [{"v": 12}]
    finally:
        if tx is not None:
            try:
                await tx.rollback()
            except Exception:
                pass
        await bridge.close()
        observer.close()
        try:
            holder.rollback()
        except Exception:
            pass
        holder.close()
        try:
            with fixture.cursor() as cur:
                cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
                cur.execute(f'DROP TABLE IF EXISTS "{lock_table}" CASCADE')
        finally:
            fixture.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("in_transaction", [False, True])
async def test_compiled_query_cancels_execute_bulk(
    name: str, port: int, in_transaction: bool
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_compiled_bulk_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    slow = _compiled_slow_query(1.0)
    batches = [{**(slow.parameters or {}), "batch": []}]
    tx = None
    try:
        target: Any = bridge
        if in_transaction:
            tx = await bridge.begin_transaction()
            target = tx
        task = asyncio.create_task(target.execute_bulk(slow.statement, batches))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        if tx is not None:
            assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        if tx is not None:
            await tx.rollback()
            tx = None
        assert await asyncio.wait_for(bridge.execute("SELECT 12 AS v"), timeout=1.5) == [{"v": 12}]
    finally:
        if tx is not None:
            try:
                await tx.rollback()
            except Exception:
                pass
        await bridge.close()
        observer.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_compiled_query_sync_cancel_reaches_server_during_execute_bulk(
    name: str, port: int
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm import Session
    from voyager_ogm.bridges import PostgresBridge

    app_name = f"zz_pg_compiled_syncbulk_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = PostgresBridge(conn, dialect="sql_pgq")
    session = Session(bridge=bridge, dialect="sql_pgq")
    slow = _compiled_slow_query(1.0)
    batches = [{**(slow.parameters or {}), "batch": []}]
    outcome: dict[str, object] = {}
    worker: threading.Thread | None = None
    try:

        def _run() -> None:
            try:
                bridge.execute_bulk(slow.statement, batches)
                outcome["status"] = "completed"
            except Exception as exc:
                outcome["status"] = getattr(exc, "code", type(exc).__name__)

        worker = threading.Thread(target=_run)
        worker.start()
        deadline = time.monotonic() + 3.0
        saw_active = False
        while time.monotonic() < deadline:
            with observer.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_stat_activity "
                    "WHERE application_name = %s AND state = 'active'",
                    (app_name,),
                )
                if cur.fetchone()[0] > 0:
                    saw_active = True
                    break
            time.sleep(0.02)
        assert saw_active, "compiled bulk query never appeared in pg_stat_activity"
        started = time.monotonic()
        cancelled = session.cancel()
        worker.join(timeout=2.0)
        assert not worker.is_alive()
        assert cancelled is True
        assert time.monotonic() - started < 0.5
        assert outcome["status"] == "CANCELLED", outcome
        with observer.cursor() as cur:
            cur.execute(
                "SELECT count(*) FROM pg_stat_activity "
                "WHERE application_name = %s AND state = 'active'",
                (app_name,),
            )
            assert int(cur.fetchone()[0]) == 0
        assert session.execute("SELECT 13 AS v").all() == [{"v": 13}]
    finally:
        if worker is not None and worker.is_alive():
            worker.join(timeout=2.0)
        session.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("method_name", ["stream", "execute_to_arrow", "execute_to_polars"])
async def test_cancelled_bridge_stream_and_exports_cancel_server_query(
    name: str, port: int, method_name: str
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_{method_name}_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    try:
        task = asyncio.create_task(getattr(bridge, method_name)("SELECT pg_sleep(1) AS v"))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert await _wait_for_idle(observer, app_name) == 0
        assert await asyncio.wait_for(bridge.execute("SELECT 9 AS v"), timeout=1.5) == [{"v": 9}]
    finally:
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("method_name", ["execute", "execute_to_arrow", "execute_to_polars"])
async def test_cancelled_transaction_operations_cancel_server_query_and_mark_failed(
    name: str, port: int, method_name: str
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_tx_{method_name}_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    tx = None
    try:
        tx = await bridge.begin_transaction()
        task = asyncio.create_task(getattr(tx, method_name)("SELECT pg_sleep(1) AS v"))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        await tx.rollback()
        tx = None
        assert await asyncio.wait_for(bridge.execute("SELECT 11 AS v"), timeout=1.5) == [{"v": 11}]
    finally:
        if tx is not None:
            try:
                await tx.rollback()
            except Exception:
                pass
        await bridge.close()
        observer.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port"), PORTS)
async def test_cancelled_transaction_stream_open_cancels_server_query(name: str, port: int) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm.bridges import AsyncPostgresBridge

    app_name = f"zz_pg_tx_stream_cancel_{uuid.uuid4().hex[:8]}"
    lock_table = f"zz_pg_stream_lock_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    fixture = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    holder = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq")
    tx = None
    try:
        fixture.execute(f"CREATE TABLE {lock_table} (x INTEGER)")
        holder.execute("BEGIN")
        holder.execute(f"LOCK TABLE {lock_table} IN ACCESS EXCLUSIVE MODE")
        tx = await bridge.begin_transaction()
        # The exclusive table lock is a raw fixture so DECLARE blocks during
        # stream open; compiled stream cancellation is covered above.
        task = asyncio.create_task(tx.stream(f"SELECT * FROM {lock_table}"))
        assert await _wait_for_active(observer, app_name)
        started = time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - started < 0.5
        assert tx.state == "FAILED"
        assert await _wait_for_idle(observer, app_name) == 0
        await tx.rollback()
        tx = None
        assert await asyncio.wait_for(bridge.execute("SELECT 12 AS v"), timeout=1.5) == [{"v": 12}]
    finally:
        if tx is not None:
            try:
                await tx.rollback()
            except Exception:
                pass
        await bridge.close()
        observer.close()
        try:
            holder.rollback()
        except Exception:
            pass
        holder.close()
        try:
            fixture.execute(f"DROP TABLE IF EXISTS {lock_table}")
        finally:
            fixture.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_sync_cancel_reaches_server_during_execute_bulk(name: str, port: int) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    from voyager_ogm import Session
    from voyager_ogm.bridges import PostgresBridge

    app_name = f"zz718_syncbulk_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
        application_name=app_name,
    )
    observer = _connect_observer(psycopg, port, app_name)
    bridge = PostgresBridge(conn, dialect="sql_pgq")
    session = Session(bridge=bridge, dialect="sql_pgq")
    outcome: dict[str, object] = {}
    worker: threading.Thread | None = None
    try:

        def _run() -> None:
            try:
                bridge.execute_bulk("SELECT pg_sleep(1)", [{"batch": []}])
                outcome["status"] = "completed"
            except Exception as exc:
                outcome["status"] = getattr(exc, "code", type(exc).__name__)

        worker = threading.Thread(target=_run)
        worker.start()
        deadline = time.monotonic() + 3.0
        saw_active = False
        while time.monotonic() < deadline:
            with observer.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_stat_activity "
                    "WHERE application_name = %s AND state = 'active'",
                    (app_name,),
                )
                if cur.fetchone()[0] > 0:
                    saw_active = True
                    break
            time.sleep(0.02)
        assert saw_active, "server bulk query never appeared in pg_stat_activity"
        started = time.monotonic()
        cancelled = session.cancel()
        worker.join(timeout=2.0)
        assert not worker.is_alive(), "bulk execute did not stop after cancel"
        assert cancelled is True
        assert time.monotonic() - started < 0.5
        assert outcome["status"] == "CANCELLED", outcome
        with observer.cursor() as cur:
            cur.execute(
                "SELECT count(*) FROM pg_stat_activity "
                "WHERE application_name = %s AND state = 'active'",
                (app_name,),
            )
            assert int(cur.fetchone()[0]) == 0
        assert session.execute("SELECT 13 AS v").all() == [{"v": 13}]
    finally:
        if worker is not None and worker.is_alive():
            worker.join(timeout=2.0)
        session.close()
        observer.close()
