"""Live read-only tests for native transactions opened with ``read_only=True``.

Queries are built with the fluent API and compiled by Voyager. Each test skips
when the target port is unreachable; ``VOYAGER_LIVE_REQUIRED=1`` turns a skip
into a failure.
"""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import NativeClient, Query, ReadOnlyViolation, VoyagerError, col, fn, lit

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"

ENGINES = [
    ("neo4j-5", 7687, f"bolt://neo4j:{PW}@{HOST}:7687", "cypher"),
    ("neo4j-2026", 7691, f"bolt://neo4j:{PW}@{HOST}:7691", "cypher"),
    ("memgraph", 7688, f"bolt://{HOST}:7688", "cypher"),
    ("falkordb-bolt", 7689, f"bolt://{HOST}:7689", "falkordb"),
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


def _count(client: NativeClient, label: str, dialect: str) -> int:
    query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(query, dialect)
    rows = client.execute_sync(statement, parameters).to_dicts()
    return int(rows[0]["total"])


async def _async_count(client: NativeClient, label: str, dialect: str) -> int:
    query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(query, dialect)
    result = await client.execute(statement, parameters)
    return int(result.to_dicts()[0]["total"])


@pytest.mark.parametrize(("name", "port", "uri", "dialect"), ENGINES)
def test_live_native_sync_transaction_read_only_option_rejects_writes(
    name: str, port: int, uri: str, dialect: str
) -> None:
    _require_port(port, name)
    label = f"zz_b630_NativeTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query().return_(x=lit(1))
    statement, parameters = _compile(create, dialect)
    delete_statement, delete_parameters = _compile(delete, dialect)
    read_statement, read_parameters = _compile(read, dialect)

    client = NativeClient(uri, min_idle=1, max_size=2)
    try:
        assert _count(client, label, dialect) == 0
        if name == "falkordb-bolt":
            with pytest.raises(VoyagerError) as exc_info:
                client.begin_transaction_sync(read_only=True)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "ROLLBACK" in str(exc_info.value)
            client.execute_sync(statement, parameters)
            assert _count(client, label, dialect) == 1
            return

        tx = client.begin_transaction_sync(read_only=True)
        assert tx.execute_sync(read_statement, read_parameters).to_dicts() == [{"x": 1}]
        tx.commit_sync()

        for lane in ("execute_sync", "execute_arrow_sync", "stream_sync"):
            before = _count(client, label, dialect)
            tx = client.begin_transaction_sync(read_only=True)
            try:
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute_sync":
                        tx.execute_sync(statement, parameters)
                    elif lane == "execute_arrow_sync":
                        tx.execute_arrow_sync(statement, parameters)
                    else:
                        tx.stream_sync(statement, parameters)
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"{name} {lane}"
                assert (before, _count(client, label, dialect)) == (0, 0), f"{name} {lane}"
            finally:
                if tx.state in ("ACTIVE", "FAILED"):
                    tx.rollback_sync()

        client.execute_sync(statement, parameters)
        assert _count(client, label, dialect) == 1
    finally:
        client.execute_sync(delete_statement, delete_parameters)
        client.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(("name", "port", "uri", "dialect"), ENGINES)
async def test_live_native_async_transaction_read_only_option_rejects_writes(
    name: str, port: int, uri: str, dialect: str
) -> None:
    _require_port(port, name)
    label = f"zz_b630_NativeAsyncTx_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query().return_(x=lit(1))
    statement, parameters = _compile(create, dialect)
    delete_statement, delete_parameters = _compile(delete, dialect)
    read_statement, read_parameters = _compile(read, dialect)

    client = NativeClient(uri, min_idle=1, max_size=2)
    try:
        assert await _async_count(client, label, dialect) == 0
        if name == "falkordb-bolt":
            with pytest.raises(VoyagerError) as exc_info:
                await client.begin_transaction(read_only=True)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "ROLLBACK" in str(exc_info.value)
            await client.execute(statement, parameters)
            assert await _async_count(client, label, dialect) == 1
            return

        tx = await client.begin_transaction(read_only=True)
        assert (await tx.execute(read_statement, read_parameters)).to_dicts() == [{"x": 1}]
        await tx.commit()

        for lane in ("execute", "execute_arrow", "stream"):
            before = await _async_count(client, label, dialect)
            tx = await client.begin_transaction(read_only=True)
            try:
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        await tx.execute(statement, parameters)
                    elif lane == "execute_arrow":
                        await tx.execute_arrow(statement, parameters)
                    else:
                        await tx.stream(statement, parameters)
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"{name} {lane}"
                assert (
                    before,
                    await _async_count(client, label, dialect),
                ) == (0, 0), f"{name} {lane}"
            finally:
                if tx.state in ("ACTIVE", "FAILED"):
                    await tx.rollback()

        await client.execute(statement, parameters)
        assert await _async_count(client, label, dialect) == 1
    finally:
        await client.execute(delete_statement, delete_parameters)
        await client.close_async()
