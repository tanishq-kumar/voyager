"""Live tests for FalkorDB over its opt-in 4.x Bolt listener.

Queries are built with the fluent API and compiled by Voyager; each test uses a
unique label. A test skips when port 7689 is unreachable or accepts TCP without
a usable Bolt session, and ``VOYAGER_LIVE_REQUIRED=1`` turns those skips into
failures.
"""

from __future__ import annotations

import os
import socket
import time
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import AsyncSession, NativeClient, Query, ReadOnlyViolation, Session, col, fn

pytestmark = pytest.mark.live

HOST = get_test_host()
FALKOR_BOLT_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_BOLT_PORT", "7689"))
FALKOR_BOLT_URI = f"bolt://{HOST}:{FALKOR_BOLT_PORT}"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _live_required() -> bool:
    value = os.environ.get("VOYAGER_LIVE_REQUIRED", "")
    return value.strip().lower() in ("1", "true", "yes")


def _require_falkordb_bolt() -> None:
    if not _port_open(FALKOR_BOLT_PORT):
        message = f"FalkorDB Bolt is not reachable on {HOST}:{FALKOR_BOLT_PORT}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)
    last_error: Exception | None = None
    for attempt in range(3):
        try:
            client = NativeClient(
                f"{FALKOR_BOLT_URI}?connect_timeout=2",
                min_idle=1,
                max_size=1,
            )
            try:
                if not client.ping_sync():
                    raise RuntimeError("ping returned false")
            finally:
                client.close()
            break
        except Exception as exc:
            last_error = exc
            if attempt < 2:
                time.sleep(0.5)
    else:
        message = f"FalkorDB Bolt on {HOST}:{FALKOR_BOLT_PORT} accepts TCP but not a Bolt session: {last_error}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)


def _execute_query(session: Session, query: Query) -> list[dict[str, object]]:
    compiled = query.compile("falkordb")
    return session.execute(compiled.statement, compiled.parameters).records


def test_live_falkordb_bolt_native_server_info() -> None:
    _require_falkordb_bolt()
    with Session(FALKOR_BOLT_URI, dialect="falkordb", backend="native", pool_size=1) as native:
        native_info = native.server_info()
    assert native_info.product == "FalkorDB"
    assert native_info.version is None
    assert native_info.agent == "Neo4j/5.13.0"


def test_live_falkordb_bolt_native_read_only_rejects_writes_and_allows_reads() -> None:
    _require_falkordb_bolt()
    label = f"FkBoltRo_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    merge = Query.merge().node("n", labels=[label])
    update = Query.match("n", labels=[label]).set(**{"n.x": 1})
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query.match("n", labels=[label]).return_("n")

    session = Session(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="native",
        read_only=True,
        pool_size=1,
    )
    try:
        for what, query in [
            ("CREATE", create),
            ("MERGE", merge),
            ("SET", update),
            ("DELETE", delete),
        ]:
            compiled = query.compile("falkordb")
            with pytest.raises(ReadOnlyViolation) as exc_info:
                session.execute(compiled.statement, compiled.parameters)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", what

        with pytest.raises(ReadOnlyViolation):
            with session.transaction() as tx:
                compiled_create = create.compile("falkordb")
                tx.execute(compiled_create.statement, compiled_create.parameters)

        assert _execute_query(session, read) == []
    finally:
        session.close()

    cleanup = Session(FALKOR_BOLT_URI, dialect="falkordb", backend="native", pool_size=1)
    try:
        _execute_query(cleanup, delete)
    finally:
        cleanup.close()


def _compile(query: Query) -> tuple[str, dict[str, object]]:
    compiled = query.compile("falkordb")
    return compiled.statement, compiled.parameters


def _bridge_count(session: Session, label: str) -> int:
    count_query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(count_query)
    records = session.execute(statement, parameters).records
    return int(records[0]["total"])


async def _async_bridge_count(session: AsyncSession, label: str) -> int:
    count_query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(count_query)
    result = await session.execute(statement, parameters)
    return int(result.records[0]["total"])


@pytest.mark.asyncio
async def test_live_falkordb_bolt_bridge_read_only_rejects_writes_and_allows_reads() -> None:
    _require_falkordb_bolt()
    label = f"FkBoltBridgeRo_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    merge = Query.merge().node("n", labels=[label])
    update = Query.match("n", labels=[label]).set(**{"n.x": 1})
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query.match("n", labels=[label]).return_("n")
    mutations = [("CREATE", create), ("MERGE", merge), ("SET", update), ("DELETE", delete)]

    sync_session = Session(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="bridge",
        read_only=True,
        pool_size=1,
    )
    async_session = AsyncSession(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="bridge",
        read_only=True,
        pool_size=1,
    )
    try:
        sync_info = sync_session.server_info()
        async_info = await async_session.server_info()
        assert sync_info.product == "FalkorDB"
        assert sync_info.version is None
        assert sync_info.agent == "Neo4j/5.13.0"
        assert async_info.product == "FalkorDB"
        assert async_info.version is None
        assert async_info.agent == sync_info.agent

        for what, query in mutations:
            statement, parameters = _compile(query)
            for lane in ("execute", "stream", "bridge_execute", "bridge_stream"):
                before = _bridge_count(sync_session, label)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        sync_session.execute(statement, parameters)
                    elif lane == "stream":
                        sync_session.stream(statement, parameters)
                    elif lane == "bridge_execute":
                        sync_session.bridge.execute(statement, parameters)
                    else:
                        sync_session.bridge.stream(statement, parameters)
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"sync {what} {lane}"
                assert (before, _bridge_count(sync_session, label)) == (0, 0), f"sync {what} {lane}"

        create_statement, create_parameters = _compile(create)
        for lane in ("transaction_execute", "transaction_stream"):
            before = _bridge_count(sync_session, label)
            with pytest.raises(ReadOnlyViolation) as exc_info:
                with sync_session.transaction() as tx:
                    if lane == "transaction_execute":
                        tx.execute(create_statement, create_parameters)
                    else:
                        tx.stream(create_statement, create_parameters)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", f"sync {lane}"
            assert (before, _bridge_count(sync_session, label)) == (0, 0), f"sync {lane}"

        read_statement, read_parameters = _compile(read)
        assert sync_session.execute(read_statement, read_parameters).records == []
        assert _bridge_count(sync_session, label) == 0

        for what, query in mutations:
            statement, parameters = _compile(query)
            before = await _async_bridge_count(async_session, label)
            with pytest.raises(ReadOnlyViolation) as exc_info:
                await async_session.execute(statement, parameters)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", f"async execute {what}"
            assert (before, await _async_bridge_count(async_session, label)) == (0, 0), (
                f"async execute {what}"
            )

        for lane in ("stream", "bridge_execute", "transaction_execute", "transaction_stream"):
            before = await _async_bridge_count(async_session, label)
            with pytest.raises(ReadOnlyViolation) as exc_info:
                if lane == "stream":
                    await async_session.stream(create_statement, create_parameters)
                elif lane == "bridge_execute":
                    await async_session.bridge.execute(create_statement, create_parameters)
                elif lane == "transaction_execute":
                    async with async_session.transaction() as tx:
                        await tx.execute(create_statement, create_parameters)
                else:
                    async with async_session.transaction() as tx:
                        await tx.stream(create_statement, create_parameters)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", f"async {lane}"
            assert (before, await _async_bridge_count(async_session, label)) == (0, 0), (
                f"async {lane}"
            )

        read_result = await async_session.execute(read_statement, read_parameters)
        assert read_result.records == []
        assert await _async_bridge_count(async_session, label) == 0
    finally:
        await async_session.close()
        sync_session.close()


def test_live_falkordb_bolt_direct_transaction_read_only_rejects_writes() -> None:
    _require_falkordb_bolt()
    import neo4j
    from voyager_ogm.bridge import Neo4jBoltTransaction

    label = f"FkBoltDirectTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    statement, parameters = _compile(create)
    delete_statement, _ = _compile(delete)
    writable = Session(FALKOR_BOLT_URI, dialect="falkordb", backend="bridge", pool_size=1)
    driver = neo4j.GraphDatabase.driver(FALKOR_BOLT_URI)
    try:
        assert _bridge_count(writable, label) == 0
        transaction = Neo4jBoltTransaction(driver, read_only=True)
        try:
            for lane in ("execute", "stream", "execute_bulk"):
                before = _bridge_count(writable, label)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        transaction.execute(statement, parameters)
                    elif lane == "stream":
                        transaction.stream(statement, parameters)
                    else:
                        transaction.execute_bulk(statement, [{"batch": [{}]}])
                assert exc_info.value.code == "READ_ONLY_VIOLATION", lane
                assert (before, _bridge_count(writable, label)) == (0, 0), lane
            transaction.commit()
            assert _bridge_count(writable, label) == 0
        finally:
            if transaction.is_active:
                transaction.rollback()
    finally:
        writable.execute(delete_statement)
        writable.close()
        driver.close()


@pytest.mark.asyncio
async def test_live_falkordb_bolt_async_direct_transaction_read_only_rejects_writes() -> None:
    _require_falkordb_bolt()
    import neo4j
    from voyager_ogm.bridge import AsyncNeo4jBoltTransaction

    label = f"FkBoltAsyncDirectTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    statement, parameters = _compile(create)
    delete_statement, _ = _compile(delete)
    writable = Session(FALKOR_BOLT_URI, dialect="falkordb", backend="bridge", pool_size=1)
    driver = neo4j.AsyncGraphDatabase.driver(FALKOR_BOLT_URI)
    session = driver.session(default_access_mode=neo4j.READ_ACCESS)
    try:
        assert _bridge_count(writable, label) == 0
        raw_tx = await session.begin_transaction()
        transaction = AsyncNeo4jBoltTransaction(session, raw_tx, read_only=True, driver=driver)
        try:
            for lane in ("execute", "stream", "execute_bulk"):
                before = _bridge_count(writable, label)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        await transaction.execute(statement, parameters)
                    elif lane == "stream":
                        await transaction.stream(statement, parameters)
                    else:
                        await transaction.execute_bulk(statement, [{"batch": [{}]}])
                assert exc_info.value.code == "READ_ONLY_VIOLATION", lane
                assert (before, _bridge_count(writable, label)) == (0, 0), lane
            await transaction.commit()
            assert _bridge_count(writable, label) == 0
        finally:
            if transaction.is_active:
                await transaction.rollback()
    finally:
        writable.execute(delete_statement)
        writable.close()
        await driver.close()
