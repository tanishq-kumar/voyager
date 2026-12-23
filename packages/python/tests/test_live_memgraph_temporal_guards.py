"""Live Memgraph temporal guard checks and the Neo4j control.

Each query is built with the fluent Query API. An unreachable database skips
unless ``VOYAGER_LIVE_REQUIRED=1`` turns it into a failure.
"""

from __future__ import annotations

import asyncio
import datetime
import os
import socket

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncSession,
    AsyncTransaction,
    Duration,
    NativeClient,
    Query,
    Session,
    VoyagerError,
    lit,
)
from voyager_ogm._voyager_rs import AstExpr

pytestmark = pytest.mark.live

HOST = get_test_host()
MEMGRAPH_PORT = 7688
NEO4J_PORT = 7687
PASSWORD = "voyagerpass123"


def _required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _require(port: int, label: str) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return
    except OSError:
        message = f"{label} is not reachable on {HOST}:{port}"
    if _required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    pytest.skip(message)


def _memgraph_uri(scheme: str) -> str:
    return f"{scheme}://{HOST}:{MEMGRAPH_PORT}"


def _neo4j_uri() -> str:
    return f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J_PORT}"


@pytest.mark.parametrize("scheme", ["bolt", "memgraph"])
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_memgraph_auto_detect_refuses_temporal_literals_at_compile_time(
    scheme: str, backend: str
) -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    uri = _memgraph_uri(scheme)
    session = Session(uri, dialect="cypher", backend=backend, pool_size=1)
    try:
        for value, kind in (
            (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
            (Duration(months=1), "duration literal"),
        ):
            query = Query().return_(v=value)
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(query)
            error = exc_info.value
            assert error.code == "UNSUPPORTED_FEATURE", (scheme, backend, value, error)
            text = str(error)
            assert kind in text and "memgraph" in text, text

        # Offset-less time and day/time-only duration stay allowed.
        local = session.execute(Query().return_(v=datetime.time(12, 30))).all()
        assert local == [{"v": datetime.time(12, 30)}]
        day = session.execute(Query().return_(v=Duration(days=2, seconds=30))).all()
        assert day[0]["v"] == Duration(days=2, seconds=30)
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.asyncio
async def test_live_async_memgraph_session_auto_detect_refuses(backend: str) -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    session = AsyncSession(_memgraph_uri("bolt"), dialect="cypher", backend=backend, pool_size=1)
    try:
        with pytest.raises(VoyagerError) as stream_info:
            await session.stream(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert stream_info.value.code == "UNSUPPORTED_FEATURE"
        assert "zoned time" in str(stream_info.value)

        with pytest.raises(VoyagerError) as exc_info:
            await session.execute(Query().return_(v=Duration(months=1)))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "duration literal" in str(exc_info.value)
        rows = (await session.execute(Query().return_(v=lit("ok")))).all()
        assert rows == [{"v": "ok"}]
    finally:
        await session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph"])
@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.asyncio
async def test_live_async_stream_then_execute_then_close(engine: str, backend: str) -> None:
    is_neo4j = engine == "neo4j"
    _require(NEO4J_PORT if is_neo4j else MEMGRAPH_PORT, "Neo4j 5.26" if is_neo4j else "Memgraph")

    async def run() -> None:
        uri = _neo4j_uri() if is_neo4j else _memgraph_uri("bolt")
        session = AsyncSession(uri, dialect="cypher", backend=backend, pool_size=1)
        try:
            time_value = (
                datetime.time(12, 30, tzinfo=datetime.UTC) if is_neo4j else datetime.time(12, 30)
            )
            stream = await session.stream(Query().return_(v=time_value))
            rows = [row async for row in stream.iter_rows()]
            await stream.close()
            assert rows == [{"v": time_value}]
            result = await session.execute(Query().return_(v=lit("ok")))
            assert result.all() == [{"v": "ok"}]
        finally:
            await session.close()

    await run()


def test_live_memgraph_unset_engine_text_still_fails_at_runtime() -> None:
    """The statement origin/main emitted is still what engine=None emits."""
    _require(MEMGRAPH_PORT, "Memgraph")
    session = Session(_memgraph_uri("bolt"), dialect="cypher", backend="native", pool_size=1)
    try:
        for value, token in (
            (datetime.time(12, 30, tzinfo=datetime.UTC), "time("),
            (Duration(months=1), "duration("),
        ):
            compiled = Query().return_(v=value).compile("cypher")
            assert token in compiled.statement, compiled.statement
            with pytest.raises(VoyagerError):
                session.execute(compiled).all()
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_neo4j_control_runs_both_literal_kinds_with_engine_unset(backend: str) -> None:
    _require(NEO4J_PORT, "Neo4j 5.26")
    session = Session(_neo4j_uri(), dialect="cypher", backend=backend, pool_size=1)
    try:
        for value in (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            Duration(months=1, days=2),
        ):
            compiled = Query().return_(v=value).compile("cypher")
            engine_compiled = Query().return_(v=value).compile("cypher", engine="neo4j_community")
            assert engine_compiled.statement == compiled.statement
            assert engine_compiled.parameters == compiled.parameters
            rows = session.execute(Query().return_(v=value)).all()
            assert len(rows) == 1
            assert rows[0]["v"] == value
            assert session.execute(engine_compiled).all() == rows
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.parametrize("mode", ["tx.stream", "session.stream"])
@pytest.mark.parametrize("value_kind", ["time", "duration", "p1y"])
@pytest.mark.asyncio
async def test_live_memgraph_fresh_async_tx_stream_refuses_guarded_literals(
    backend: str, mode: str, value_kind: str
) -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    if value_kind == "p1y":
        query = Query()
        query._native.return_()
        query._native.select_expr(AstExpr.lit_duration("P1Y"), "v")
        expected_kind = "duration literal"
    else:
        value: object = (
            datetime.time(12, 30, tzinfo=datetime.UTC)
            if value_kind == "time"
            else Duration(months=1)
        )
        query = Query().return_(v=value)
        expected_kind = "zoned time" if value_kind == "time" else "duration literal"

    async def run() -> None:
        session = AsyncSession(
            _memgraph_uri("bolt"), dialect="cypher", backend=backend, pool_size=1
        )
        try:
            async with session.transaction() as tx:
                with pytest.raises(VoyagerError) as exc_info:
                    if mode == "tx.stream":
                        stream = tx.stream(query)
                    else:
                        stream = await session.stream(query)
                    await stream
                assert exc_info.value.code == "UNSUPPORTED_FEATURE"
                assert expected_kind in str(exc_info.value)
                rows = (await tx.execute(Query().return_(v=lit("ok")))).all()
                assert rows == [{"v": "ok"}]
        finally:
            await session.close()

    await run()


@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.parametrize("mode", ["tx.stream", "session.stream"])
@pytest.mark.asyncio
async def test_live_neo4j_fresh_async_tx_stream_control_runs(backend: str, mode: str) -> None:
    _require(NEO4J_PORT, "Neo4j 5.26")

    async def run() -> None:
        session = AsyncSession(_neo4j_uri(), dialect="cypher", backend=backend, pool_size=1)
        try:
            async with session.transaction() as tx:
                query = Query().return_(v=Duration(months=1))
                if mode == "tx.stream":
                    stream = await tx.stream(query)
                else:
                    stream = await session.stream(query)
                rows = [row async for row in stream.iter_rows()]
                await stream.close()
                assert rows == [{"v": Duration(months=1)}]
        finally:
            await session.close()

    await run()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_memgraph_sync_pool_size_one_tx_refuses_guarded_literals(backend: str) -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    session = Session(_memgraph_uri("bolt"), dialect="cypher", backend=backend, pool_size=1)
    try:
        with session.transaction() as tx:
            for value, kind in (
                (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
                (Duration(months=1), "duration literal"),
            ):
                with pytest.raises(VoyagerError) as exc_info:
                    tx.execute(Query().return_(v=value))
                assert exc_info.value.code == "UNSUPPORTED_FEATURE"
                assert kind in str(exc_info.value)
                with pytest.raises(VoyagerError) as stream_exc:
                    tx.stream(Query().return_(v=value))
                assert stream_exc.value.code == "UNSUPPORTED_FEATURE"
                assert kind in str(stream_exc.value)
            assert tx.execute(Query().return_(v=lit("ok"))).all() == [{"v": "ok"}]
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.asyncio
async def test_live_memgraph_async_pool_size_one_tx_refuses_guarded_literals(
    backend: str,
) -> None:
    _require(MEMGRAPH_PORT, "Memgraph")

    async def run() -> None:
        session = AsyncSession(
            _memgraph_uri("bolt"), dialect="cypher", backend=backend, pool_size=1
        )
        try:
            async with session.transaction() as tx:
                for value, kind in (
                    (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
                    (Duration(months=1), "duration literal"),
                ):
                    with pytest.raises(VoyagerError) as exc_info:
                        await tx.execute(Query().return_(v=value))
                    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
                    assert kind in str(exc_info.value)
                rows = (await tx.execute(Query().return_(v=lit("ok")))).all()
                assert rows == [{"v": "ok"}]
        finally:
            await session.close()

    await run()


def test_live_async_neo4j_control_runs_without_memgraph_guard() -> None:
    _require(NEO4J_PORT, "Neo4j 5.26")

    async def run() -> None:
        session = AsyncSession(_neo4j_uri(), dialect="cypher", backend="native", pool_size=1)
        try:
            rows = (await session.execute(Query().return_(v=Duration(months=1)))).all()
            assert rows[0]["v"] == Duration(months=1)
        finally:
            await session.close()

    asyncio.run(run())


class _NoServerInfoProxy:
    def __init__(self, client: NativeClient) -> None:
        self._client = client

    def __getattr__(self, name: str) -> object:
        if name in ("server_info", "server_info_sync"):
            raise AttributeError(name)
        return getattr(self._client, name)


def test_live_memgraph_native_proxy_without_server_info_refuses_guarded_literals() -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    client = NativeClient(_memgraph_uri("bolt"), min_idle=1, max_size=1)
    proxy = _NoServerInfoProxy(client)
    session = Session(proxy, dialect="cypher", backend="native", pool_size=1)
    try:
        for value in (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            Duration(months=1),
        ):
            query = Query().return_(v=value)
            with pytest.raises(VoyagerError) as execute_info:
                session.execute(query)
            assert execute_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(execute_info.value)
            with pytest.raises(VoyagerError) as stream_info:
                session.stream(query)
            assert stream_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(stream_info.value)
        with session.transaction() as tx:
            with pytest.raises(VoyagerError) as tx_execute:
                tx.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
            assert tx_execute.value.code == "UNSUPPORTED_FEATURE"
            assert "Mock" not in str(tx_execute.value)
            tx_execute_text = str(tx_execute.value).lower()
            assert "product is unknown" in tx_execute_text or "memgraph" in tx_execute_text
            with pytest.raises(VoyagerError) as tx_stream:
                tx.stream(Query().return_(v=Duration(months=1)))
            assert tx_stream.value.code == "UNSUPPORTED_FEATURE"
            assert "Mock" not in str(tx_stream.value)
            tx_stream_text = str(tx_stream.value).lower()
            assert "product is unknown" in tx_stream_text or "memgraph" in tx_stream_text
            assert tx.execute(Query().return_(v=lit("ok"))).all() == [{"v": "ok"}]
        assert session.execute(Query().return_(v=lit("ok"))).all() == [{"v": "ok"}]
    finally:
        session.close()


@pytest.mark.asyncio
async def test_live_async_memgraph_native_proxy_without_server_info_refuses_guarded() -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    client = NativeClient(_memgraph_uri("bolt"), min_idle=1, max_size=1)
    proxy = _NoServerInfoProxy(client)
    session = AsyncSession(proxy, dialect="cypher", backend="native", pool_size=1)
    try:
        for value in (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            Duration(months=1),
        ):
            query = Query().return_(v=value)
            with pytest.raises(VoyagerError) as execute_info:
                await session.execute(query)
            assert execute_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(execute_info.value)
            with pytest.raises(VoyagerError) as stream_info:
                await session.stream(query)
            assert stream_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(stream_info.value)
        async with session.transaction() as tx:
            with pytest.raises(VoyagerError) as tx_execute:
                await tx.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
            assert tx_execute.value.code == "UNSUPPORTED_FEATURE"
            assert "Mock" not in str(tx_execute.value)
            tx_execute_text = str(tx_execute.value).lower()
            assert "product is unknown" in tx_execute_text or "memgraph" in tx_execute_text
            with pytest.raises(VoyagerError) as tx_stream:
                await tx.stream(Query().return_(v=Duration(months=1)))
            assert tx_stream.value.code == "UNSUPPORTED_FEATURE"
            assert "Mock" not in str(tx_stream.value)
            tx_stream_text = str(tx_stream.value).lower()
            assert "product is unknown" in tx_stream_text or "memgraph" in tx_stream_text
            rows = (await tx.execute(Query().return_(v=lit("ok")))).all()
            assert rows == [{"v": "ok"}]
        rows = (await session.execute(Query().return_(v=lit("ok")))).all()
        assert rows == [{"v": "ok"}]
    finally:
        await session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph"])
@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.asyncio
async def test_live_direct_async_transaction_stream_detects_engine(
    engine: str, backend: str
) -> None:
    is_neo4j = engine == "neo4j"
    _require(NEO4J_PORT if is_neo4j else MEMGRAPH_PORT, "Neo4j 5.26" if is_neo4j else "Memgraph")
    session = AsyncSession(
        _neo4j_uri() if is_neo4j else _memgraph_uri("bolt"),
        dialect="cypher",
        backend=backend,
        pool_size=1,
    )
    tx = AsyncTransaction(session)
    await tx.begin()
    try:
        zoned_time = datetime.time(12, 30, tzinfo=datetime.UTC)
        if is_neo4j:
            stream = await tx.stream(Query().return_(v=zoned_time))
            rows = [row async for row in stream.iter_rows()]
            await stream.close()
            assert rows == [{"v": zoned_time}]
            duration_stream = await tx.stream(Query().return_(v=Duration(months=1)))
            duration_rows = [row async for row in duration_stream.iter_rows()]
            await duration_stream.close()
            assert duration_rows == [{"v": Duration(months=1)}]
        else:
            with pytest.raises(VoyagerError) as time_info:
                await tx.stream(Query().return_(v=zoned_time))
            assert time_info.value.code == "UNSUPPORTED_FEATURE"
            assert "zoned time" in str(time_info.value)
            with pytest.raises(VoyagerError) as duration_info:
                await tx.stream(Query().return_(v=Duration(months=1)))
            assert duration_info.value.code == "UNSUPPORTED_FEATURE"
            assert "duration literal" in str(duration_info.value)
            rows = (await tx.execute(Query().return_(v=lit("ok")))).all()
            assert rows == [{"v": "ok"}]
    finally:
        await tx.rollback()
        await session.close()
