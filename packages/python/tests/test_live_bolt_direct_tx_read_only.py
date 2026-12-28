"""Live read-only tests for directly constructed Bolt transactions.

Queries are built with the fluent API and compiled by Voyager. Each test skips
when the target port is unreachable; ``VOYAGER_LIVE_REQUIRED=1`` turns a skip
into a failure.
"""

from __future__ import annotations

import asyncio
import os
import socket
import time
import uuid

import pytest
from conftest import (
    close_vendor_bolt_driver_without_goodbye,
    close_vendor_bolt_driver_without_goodbye_async,
    get_test_host,
)
from voyager_ogm import (
    AsyncSession,
    CompiledQuery,
    Query,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    col,
    fn,
    lit,
)
from voyager_ogm.bridge import AsyncNeo4jBoltTransaction, Neo4jBoltTransaction

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"

ENGINES = [
    ("neo4j-5", 7687, f"bolt://neo4j:{PW}@{HOST}:7687", "cypher", ("neo4j", PW)),
    ("neo4j-2026", 7691, f"bolt://neo4j:{PW}@{HOST}:7691", "cypher", ("neo4j", PW)),
    ("memgraph", 7688, f"bolt://{HOST}:7688", "cypher", None),
    ("falkordb-bolt", 7689, f"bolt://{HOST}:7689", "falkordb", None),
]


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _live_required() -> bool:
    value = os.environ.get("VOYAGER_LIVE_REQUIRED", "")
    return value.strip().lower() in ("1", "true", "yes")


def _require_port(port: int, name: str) -> None:
    if not _port_open(port):
        message = f"{name} is not reachable on {HOST}:{port}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)


def _compile(query: Query, dialect: str) -> tuple[str, dict[str, object]]:
    compiled = query.compile(dialect)
    return compiled.statement, compiled.parameters


def _count(session: Session, label: str, dialect: str) -> int:
    query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(query, dialect)
    compiled = CompiledQuery(statement=statement, parameters=parameters, dialect=dialect)
    last_error: Exception | None = None
    for attempt in range(4):
        try:
            records = session.execute(compiled).records
            return int(records[0]["total"])
        except Exception as exc:
            last_error = exc
            if attempt < 3:
                time.sleep(0.5)
    assert last_error is not None
    raise last_error


async def _async_count(session: AsyncSession, label: str, dialect: str) -> int:
    query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(query, dialect)
    compiled = CompiledQuery(statement=statement, parameters=parameters, dialect=dialect)
    last_error: Exception | None = None
    for attempt in range(4):
        try:
            result = await session.execute(compiled)
            return int(result.records[0]["total"])
        except Exception as exc:
            last_error = exc
            if attempt < 3:
                await asyncio.sleep(0.5)
    assert last_error is not None
    raise last_error


@pytest.mark.parametrize(("name", "port", "uri", "dialect", "auth"), ENGINES)
def test_live_sync_direct_transaction_read_only_rejects_writes(
    name: str,
    port: int,
    uri: str,
    dialect: str,
    auth: tuple[str, str] | None,
) -> None:
    _require_port(port, name)
    import neo4j

    if name == "falkordb-bolt":
        driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{port}", auth=auth)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                Neo4jBoltTransaction(driver, read_only=True)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "Bolt" in str(exc_info.value)
            assert "ROLLBACK" in str(exc_info.value)
        finally:
            close_vendor_bolt_driver_without_goodbye(driver)
        return

    label = f"zz_b630_SyncTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    statement, parameters = _compile(create, dialect)
    delete_statement, delete_parameters = _compile(delete, dialect)
    writable = Session(uri, dialect=dialect, backend="native", pool_size=1)
    driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{port}", auth=auth)
    try:
        assert _count(writable, label, dialect) == 0
        transaction = Neo4jBoltTransaction(driver, read_only=True)
        try:
            for lane in ("execute", "stream", "execute_bulk"):
                before = _count(writable, label, dialect)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        transaction.execute(statement, parameters)
                    elif lane == "stream":
                        transaction.stream(statement, parameters)
                    else:
                        transaction.execute_bulk(statement, [{"batch": [{}]}])
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"{name} {lane}"
                assert (before, _count(writable, label, dialect)) == (0, 0), f"{name} {lane}"
            transaction.commit()
            assert _count(writable, label, dialect) == 0, name
        finally:
            if transaction.is_active:
                transaction.rollback()
    finally:
        writable.execute(
            CompiledQuery(statement=delete_statement, parameters=delete_parameters, dialect=dialect)
        )
        writable.close()
        driver.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port", "uri", "dialect", "auth"), ENGINES)
async def test_live_async_direct_transaction_read_only_rejects_writes(
    name: str,
    port: int,
    uri: str,
    dialect: str,
    auth: tuple[str, str] | None,
) -> None:
    _require_port(port, name)
    import neo4j

    if name == "falkordb-bolt":
        driver = neo4j.AsyncGraphDatabase.driver(f"bolt://{HOST}:{port}", auth=auth)
        session = driver.session(default_access_mode=neo4j.WRITE_ACCESS)
        raw_tx = None
        try:
            raw_tx = await session.begin_transaction()
            with pytest.raises(VoyagerError) as exc_info:
                AsyncNeo4jBoltTransaction(
                    session,
                    raw_tx,
                    read_only=True,
                    driver=driver,
                    server_product="FalkorDB",
                )
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "Bolt" in str(exc_info.value)
            assert "ROLLBACK" in str(exc_info.value)
        finally:
            if raw_tx is not None:
                await raw_tx.rollback()
            await session.close()
            await close_vendor_bolt_driver_without_goodbye_async(driver)
        return

    label = f"zz_b630_AsyncTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    statement, parameters = _compile(create, dialect)
    delete_statement, delete_parameters = _compile(delete, dialect)
    writable_sync = Session(uri, dialect=dialect, backend="native", pool_size=1)
    writable_async = AsyncSession(uri, dialect=dialect, backend="native", pool_size=1)
    driver = neo4j.AsyncGraphDatabase.driver(f"bolt://{HOST}:{port}", auth=auth)
    session = driver.session(default_access_mode=neo4j.WRITE_ACCESS)
    try:
        assert _count(writable_sync, label, dialect) == 0
        raw_tx = await session.begin_transaction()
        transaction = AsyncNeo4jBoltTransaction(session, raw_tx, read_only=True, driver=driver)
        try:
            for lane in ("execute", "stream", "execute_bulk"):
                before = await _async_count(writable_async, label, dialect)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        await transaction.execute(statement, parameters)
                    elif lane == "stream":
                        await transaction.stream(statement, parameters)
                    else:
                        await transaction.execute_bulk(statement, [{"batch": [{}]}])
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"{name} {lane}"
                assert (
                    before,
                    await _async_count(writable_async, label, dialect),
                ) == (0, 0), f"{name} {lane}"
            await transaction.commit()
            assert await _async_count(writable_async, label, dialect) == 0, name
        finally:
            if transaction.is_active:
                await transaction.rollback()
    finally:
        await writable_async.close()
        writable_sync.execute(
            CompiledQuery(statement=delete_statement, parameters=delete_parameters, dialect=dialect)
        )
        writable_sync.close()
        await driver.close()


@pytest.mark.parametrize(("name", "port", "uri", "dialect", "auth"), ENGINES)
def test_live_voyager_opened_read_only_sessions_keep_server_side_mode(
    name: str,
    port: int,
    uri: str,
    dialect: str,
    auth: tuple[str, str] | None,
) -> None:
    if not name.startswith("neo4j"):
        pytest.skip("keyword-alias read check is only asserted on Neo4j")
    _require_port(port, name)
    label = f"zz_b630_AliasRead_{uuid.uuid4().hex[:8]}"
    query = Query().return_(create=lit(1), set=lit(2))
    statement, parameters = _compile(query, dialect)
    compiled_read = CompiledQuery(statement=statement, parameters=parameters, dialect=dialect)
    delete = Query.match("n", labels=[label]).delete("n")
    delete_statement, delete_parameters = _compile(delete, dialect)
    compiled_delete = CompiledQuery(
        statement=delete_statement, parameters=delete_parameters, dialect=dialect
    )
    cleanup = Session(uri, dialect=dialect, backend="bridge", pool_size=1)
    try:
        for backend in ("native", "bridge"):
            readonly = Session(
                uri,
                dialect=dialect,
                backend=backend,
                read_only=True,
                pool_size=1,
            )
            try:
                records = readonly.execute(compiled_read).records
                assert records == [{"create": 1, "set": 2}], f"{name} {backend}"
                with readonly.transaction() as tx:
                    tx_result = tx.execute(compiled_read)
                    assert tx_result.records == [{"create": 1, "set": 2}], f"{name} {backend}"
            finally:
                readonly.close()
    finally:
        cleanup.execute(compiled_delete)
        cleanup.close()
