"""Table-driven transaction lifecycle conformance suite across all bridges and native.

Covers sync and async bridge transactions (Neo4j/Memgraph Bolt, PostgreSQL
SQL/PGQ, Apache AGE, DuckDB/DuckPGQ, Relate, Mock, and FalkorDB refusal) plus
the native Rust backend in the live suite.

When ``VOYAGER_TX_MATRIX_OUT`` is set (or run via ``__main__ --dump <path>``),
writes the full ``bridge x scenario`` observation matrix as JSON.
"""

from __future__ import annotations

import asyncio
import json
import os
import socket
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncMockBridge,
    Field,
    Mapped,
    MockBridge,
    NativeClient,
    Node,
    Query,
    VoyagerTransactionError,
    lit,
)
from voyager_ogm.bridges import (
    AsyncDuckDbBridge,
    AsyncFalkorDBBridge,
    AsyncNeo4jBoltBridge,
    AsyncPostgresBridge,
    AsyncRelateBridge,
    DuckDbBridge,
    FalkorDBBridge,
    Neo4jBoltBridge,
    PostgresBridge,
    RelateBridge,
)
from voyager_ogm.ingestion import create_bulk_create_plan

try:
    import duckdb
except ImportError:
    duckdb = None  # type: ignore[assignment]

try:
    import relate
except ImportError:
    relate = None  # type: ignore[assignment]

try:
    import psycopg
except ImportError:
    psycopg = None  # type: ignore[assignment]

try:
    from neo4j import AsyncGraphDatabase, GraphDatabase
except ImportError:
    AsyncGraphDatabase = None  # type: ignore[assignment]
    GraphDatabase = None  # type: ignore[assignment]


class ZzTx733Item(Node):
    """Test node model for conformance query compilation."""

    __label__ = "ZzTx733Item"
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


# ---------------------------------------------------------------------------
# Strict offline fake drivers (Python 3.11+ safe: __getattr__ raises AttributeError)
# ---------------------------------------------------------------------------


class _FakePgError(Exception):
    def __init__(self, message: str, *, sqlstate: str = "42000") -> None:
        super().__init__(message)
        self.sqlstate = sqlstate
        self.pgcode = sqlstate

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakePgQueryCanceledError(Exception):
    def __init__(self, message: str = "canceling statement due to user request") -> None:
        super().__init__(message)
        self.sqlstate = "57014"
        self.pgcode = "57014"

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


_FakePgQueryCanceledError.__name__ = "QueryCanceled"


class _FakePgReadOnlyError(Exception):
    def __init__(self, message: str = "cannot execute INSERT in a read-only transaction") -> None:
        super().__init__(message)
        self.sqlstate = "25006"
        self.pgcode = "25006"

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


_FakePgReadOnlyError.__name__ = "ReadOnlySqlTransaction"


class _FakePgInfo:
    def __init__(self, conn: _FakePsycopgConnection) -> None:
        self._conn = conn
        self.transaction_status = "IDLE"
        self.dbname = "voyager_graph"
        self.server_version = 180000

    def parameter_status(self, name: str) -> str | None:
        if name == "standard_conforming_strings":
            return "on"
        if name == "server_version":
            return "18.0"
        return None

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakePgCursor:
    def __init__(self, conn: _FakePsycopgConnection, *, name: str | None = None) -> None:
        self._conn = conn
        self._name = name
        self.description: list[tuple[str, int]] | None = None
        self.statusmessage: str | None = None
        self.itersize = 1000
        self._rows: list[tuple[Any, ...]] = []
        self._pos = 0
        self._closed = False

    def __enter__(self) -> _FakePgCursor:
        return self

    def __exit__(self, *args: Any) -> bool:
        self.close()
        return False

    def close(self) -> None:
        self._closed = True

    def execute(self, stmt: str, params: Any = None, **_kwargs: Any) -> None:
        if self._conn.closed:
            raise _FakePgError("connection is closed", sqlstate="08006")
        sql = str(stmt).strip()
        upper = sql.upper()
        self._conn.history.append((sql, params))

        if "PG_SLEEP" in upper:
            self._conn.sleep_started.set()
            cancelled = self._conn.cancel_event.wait(timeout=self._conn.sleep_duration)
            self._conn.cancel_event.clear()
            if cancelled:
                if self._conn.info.transaction_status == "INTRANS":
                    self._conn.info.transaction_status = "INERROR"
                raise _FakePgQueryCanceledError()
            self.description = [("v", 23)]
            self._rows = [(None,)]
            self._pos = 0
            return

        if upper.startswith("BEGIN"):
            if self._conn.fail_begin:
                raise _FakePgError("begin failed", sqlstate="08006")
            self._conn.info.transaction_status = "INTRANS"
            self._conn.tx_rows = list(self._conn.committed_rows)
            self._conn.savepoint_stack.clear()
            self.statusmessage = "BEGIN"
            self.description = None
            return

        if upper == "COMMIT":
            if self._conn.fail_commit:
                if self._conn.info.transaction_status == "INTRANS":
                    self._conn.info.transaction_status = "IDLE"
                raise _FakePgError("commit failed", sqlstate="40001")
            if self._conn.info.transaction_status == "INERROR":
                self._conn.info.transaction_status = "IDLE"
                self._conn.tx_rows = list(self._conn.committed_rows)
                self._conn.savepoint_stack.clear()
                self.statusmessage = "ROLLBACK"
                self.description = None
                return
            self._conn.committed_rows = list(self._conn.tx_rows)
            self._conn.savepoint_stack.clear()
            self._conn.info.transaction_status = "IDLE"
            self.statusmessage = "COMMIT"
            self.description = None
            return

        if upper == "ROLLBACK":
            if self._conn.fail_rollback:
                raise _FakePgError("rollback failed", sqlstate="08006")
            self._conn.tx_rows = list(self._conn.committed_rows)
            self._conn.savepoint_stack.clear()
            self._conn.info.transaction_status = "IDLE"
            self.statusmessage = "ROLLBACK"
            self.description = None
            return

        if upper.startswith("SAVEPOINT "):
            sp_name = sql.split(None, 1)[1].rstrip(";")
            if self._conn.info.transaction_status == "INERROR":
                raise _FakePgError(
                    "current transaction is aborted, commands ignored until end of transaction block",
                    sqlstate="25P02",
                )
            if sp_name.lower() == "select" or self._conn.fail_savepoint:
                self._conn.info.transaction_status = "INERROR"
                raise _FakePgError("syntax error at or near SAVEPOINT", sqlstate="42601")
            self._conn.savepoint_stack.append((sp_name, list(self._conn.tx_rows)))
            self.statusmessage = "SAVEPOINT"
            self.description = None
            return

        if upper.startswith("ROLLBACK TO SAVEPOINT "):
            sp_name = sql.split(None, 3)[3].rstrip(";")
            idx = next(
                (
                    i
                    for i in range(len(self._conn.savepoint_stack) - 1, -1, -1)
                    if self._conn.savepoint_stack[i][0] == sp_name
                ),
                None,
            )
            if idx is None:
                self._conn.info.transaction_status = "INERROR"
                raise _FakePgError(f'savepoint "{sp_name}" does not exist', sqlstate="3B001")
            _, snapshot = self._conn.savepoint_stack[idx]
            self._conn.tx_rows = list(snapshot)
            del self._conn.savepoint_stack[idx + 1 :]
            self._conn.info.transaction_status = "INTRANS"
            self.statusmessage = "ROLLBACK"
            self.description = None
            return

        if upper.startswith("RELEASE SAVEPOINT "):
            sp_name = sql.split(None, 2)[2].rstrip(";")
            if self._conn.info.transaction_status == "INERROR":
                raise _FakePgError(
                    "current transaction is aborted, commands ignored until end of transaction block",
                    sqlstate="25P02",
                )
            idx = next(
                (
                    i
                    for i in range(len(self._conn.savepoint_stack) - 1, -1, -1)
                    if self._conn.savepoint_stack[i][0] == sp_name
                ),
                None,
            )
            if idx is None:
                self._conn.info.transaction_status = "INERROR"
                raise _FakePgError(f'savepoint "{sp_name}" does not exist', sqlstate="3B001")
            del self._conn.savepoint_stack[idx:]
            self.statusmessage = "RELEASE"
            self.description = None
            return

        if self._conn.info.transaction_status == "INERROR":
            raise _FakePgError(
                "current transaction is aborted, commands ignored until end of transaction block",
                sqlstate="25P02",
            )

        if (
            "1 / 0" in upper
            or "1/0" in upper
            or "FAIL" in upper
            or "MISSING_TABLE" in upper
            or (isinstance(params, (list, tuple)) and len(params) >= 2 and params[1] == 0)
        ):
            if self._conn.info.transaction_status == "INTRANS":
                self._conn.info.transaction_status = "INERROR"
            raise _FakePgError("division by zero", sqlstate="22012")

        if "INSERT" in upper or "CREATE " in upper:
            if self._conn.read_only_server:
                if self._conn.info.transaction_status == "INTRANS":
                    self._conn.info.transaction_status = "INERROR"
                raise _FakePgReadOnlyError()
            val = (
                params[0]
                if isinstance(params, (list, tuple)) and params
                else len(self._conn.tx_rows) + 1
            )
            if self._conn.info.transaction_status == "INTRANS":
                self._conn.tx_rows.append(val)
            else:
                self._conn.committed_rows.append(val)
                self._conn.tx_rows = list(self._conn.committed_rows)
            self.description = [("v", 23)] if "RETURN" in upper or "RETURNING" in upper else None
            self._rows = [(val,)] if self.description else []
            self._pos = 0
            return

        if "COUNT_ITEMS" in upper:
            rows = (
                self._conn.tx_rows
                if self._conn.info.transaction_status == "INTRANS"
                else self._conn.committed_rows
            )
            self.description = [("c", 23)]
            self._rows = [(len(rows),)]
            self._pos = 0
            return

        if "STREAM_SERIES" in upper:
            self.description = [("v", 23)]
            self._rows = [(1,), (2,), (3,)]
            self._pos = 0
            return

        self.description = [("v", 23)]
        self._rows = [(1,)]
        self._pos = 0

    def fetchall(self) -> list[tuple[Any, ...]]:
        rows = self._rows[self._pos :]
        self._pos = len(self._rows)
        return rows

    def fetchmany(self, size: int = 1) -> list[tuple[Any, ...]]:
        if self._pos >= len(self._rows):
            return []
        end = min(len(self._rows), self._pos + max(1, int(size)))
        batch = self._rows[self._pos : end]
        self._pos = end
        return batch

    def fetchone(self) -> tuple[Any, ...] | None:
        if self._pos >= len(self._rows):
            return None
        row = self._rows[self._pos]
        self._pos += 1
        return row

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakePsycopgConnection:
    def __init__(self, *, read_only_server: bool = False, age_initialized: bool = True) -> None:
        self.autocommit = True
        self.closed = 0
        self.pgconn = object()
        self.info = _FakePgInfo(self)
        self._voyager_age_initialized = age_initialized
        self.read_only_server = read_only_server
        self.history: list[tuple[str, Any]] = []
        self.committed_rows: list[Any] = []
        self.tx_rows: list[Any] = []
        self.savepoint_stack: list[tuple[str, list[Any]]] = []
        self.fail_begin = False
        self.fail_commit = False
        self.fail_rollback = False
        self.fail_savepoint = False
        self.sleep_duration = 5.0
        self.sleep_started = threading.Event()
        self.cancel_event = threading.Event()

    def cursor(self, name: str | None = None, scrollable: bool | None = None) -> _FakePgCursor:
        del scrollable
        return _FakePgCursor(self, name=name)

    def commit(self) -> None:
        with self.cursor() as cur:
            cur.execute("COMMIT")

    def rollback(self) -> None:
        with self.cursor() as cur:
            cur.execute("ROLLBACK")

    def cancel(self) -> None:
        self.cancel_event.set()

    def cancel_safe(self, timeout: float | None = None) -> None:
        del timeout
        self.cancel_event.set()

    def close(self) -> None:
        self.closed = 1

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeBoltError(Exception):
    def __init__(
        self, message: str, *, code: str = "Neo.ClientError.Statement.SyntaxError"
    ) -> None:
        super().__init__(message)
        self.code = code

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeBoltResult:
    def __init__(self, keys: tuple[str, ...], rows: list[dict[str, Any]]) -> None:
        self._keys = keys
        self._rows = rows

    def keys(self) -> tuple[str, ...]:
        return self._keys

    def __iter__(self) -> Any:
        return iter(self._rows)

    def data(self) -> list[dict[str, Any]]:
        return list(self._rows)

    def consume(self) -> SimpleNamespace:
        return SimpleNamespace(counters=SimpleNamespace(), notifications=[], gql_status_objects=[])

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeAsyncBoltResult(_FakeBoltResult):
    def __init__(self, keys: tuple[str, ...], rows: list[dict[str, Any]]) -> None:
        super().__init__(keys, rows)
        self._idx = 0

    def __aiter__(self) -> _FakeAsyncBoltResult:
        self._idx = 0
        return self

    async def __anext__(self) -> dict[str, Any]:
        if self._idx >= len(self._rows):
            raise StopAsyncIteration
        row = self._rows[self._idx]
        self._idx += 1
        return row

    async def data(self) -> list[dict[str, Any]]:  # type: ignore[override]
        return list(self._rows)

    async def consume(self) -> SimpleNamespace:  # type: ignore[override]
        return SimpleNamespace(counters=SimpleNamespace(), notifications=[], gql_status_objects=[])


class _FakeBoltTx:
    def __init__(self, session: _FakeBoltSession) -> None:
        self._session = session
        self._closed = False

    def closed(self) -> bool:
        return self._closed

    def run(self, statement: str, parameters: dict[str, Any] | None = None) -> _FakeBoltResult:
        if self._closed or self._session.closed:
            raise _FakeBoltError(
                "Transaction closed", code="Neo.ClientError.Transaction.Terminated"
            )
        stmt = str(statement)
        upper = stmt.upper()
        params = parameters or {}
        if "FAIL" in upper or (params.get("__v1") == 0 and "/" in upper):
            self._closed = True
            raise _FakeBoltError("Simulated Bolt failure")
        if self._session.read_only and ("CREATE" in upper or "SET " in upper or "DELETE" in upper):
            self._closed = True
            raise _FakeBoltError(
                "Writing in read access mode not allowed",
                code="Neo.ClientError.Statement.AccessMode",
            )
        if "CREATE" in upper:
            val = params.get("id", params.get("__v0", len(self._session.tx_items) + 1))
            self._session.tx_items.append(val)
            return _FakeBoltResult(("v",), [{"v": val}])
        if "UNWIND" in upper:
            batch = params.get("batch", [])
            for item in batch:
                self._session.tx_items.append(item.get("id", 1))
            return _FakeBoltResult((), [])
        if "COUNT_ITEMS" in upper:
            return _FakeBoltResult(("c",), [{"c": len(self._session.tx_items)}])
        if "STREAM_SERIES" in upper:
            return _FakeBoltResult(("v",), [{"v": 1}, {"v": 2}, {"v": 3}])
        return _FakeBoltResult(("v",), [{"v": 1}])

    def commit(self) -> None:
        if self._session._driver.fail_commit:
            self._closed = True
            raise _FakeBoltError("commit failed", code="Neo.TransientError.Transaction.Terminated")
        self._session._driver.committed_items = list(self._session.tx_items)
        self._closed = True

    def rollback(self) -> None:
        if self._session._driver.fail_rollback:
            self._closed = True
            raise _FakeBoltError(
                "rollback failed", code="Neo.DatabaseError.Transaction.CouldNotRollback"
            )
        self._session.tx_items = list(self._session._driver.committed_items)
        self._closed = True

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeAsyncBoltTx(_FakeBoltTx):
    async def run(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> _FakeAsyncBoltResult:  # type: ignore[override]
        driver = self._session._driver
        if "SLOW_EXEC" in str(statement).upper():
            driver.async_started.set()
            await asyncio.sleep(driver.sleep_duration)
        res = super().run(statement, parameters)
        return _FakeAsyncBoltResult(res._keys, res._rows)

    async def commit(self) -> None:  # type: ignore[override]
        driver = self._session._driver
        if driver.slow_commit:
            driver.async_started.set()
            await asyncio.sleep(driver.sleep_duration)
        super().commit()

    async def rollback(self) -> None:  # type: ignore[override]
        driver = self._session._driver
        if driver.slow_rollback:
            driver.async_started.set()
            await asyncio.sleep(driver.sleep_duration)
        super().rollback()

    def cancel(self) -> None:
        self._closed = True


class _FakeBoltSession:
    def __init__(self, driver: _FakeBoltDriver, **kwargs: Any) -> None:
        self._driver = driver
        self.kwargs = kwargs
        self.read_only = str(kwargs.get("default_access_mode", "")).upper() == "READ"
        self.closed = False
        self.tx_items = list(driver.committed_items)
        self.last_tx: _FakeBoltTx | None = None

    def __enter__(self) -> _FakeBoltSession:
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()

    def begin_transaction(self, **_kwargs: Any) -> _FakeBoltTx:
        if self._driver.fail_begin:
            raise _FakeBoltError("begin failed", code="Neo.ClientError.Transaction.StartFailed")
        tx = _FakeBoltTx(self)
        self.last_tx = tx
        return tx

    def run(self, statement: str, parameters: dict[str, Any] | None = None) -> _FakeBoltResult:
        tx = _FakeBoltTx(self)
        return tx.run(statement, parameters)

    def close(self) -> None:
        self.closed = True

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeAsyncBoltSession(_FakeBoltSession):
    async def __aenter__(self) -> _FakeAsyncBoltSession:
        return self

    async def __aexit__(self, *args: Any) -> None:
        await self.close()

    async def begin_transaction(self, **_kwargs: Any) -> _FakeAsyncBoltTx:  # type: ignore[override]
        if self._driver.fail_begin:
            raise _FakeBoltError("begin failed", code="Neo.ClientError.Transaction.StartFailed")
        tx = _FakeAsyncBoltTx(self)
        self.last_tx = tx
        return tx

    async def run(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> _FakeAsyncBoltResult:  # type: ignore[override]
        tx = _FakeAsyncBoltTx(self)
        return await tx.run(statement, parameters)

    async def close(self) -> None:  # type: ignore[override]
        self.closed = True


class _FakeBoltDriver:
    def __init__(self, *, agent: str = "Neo4j/5.26.0", is_async: bool = False) -> None:
        self._agent = agent
        self._is_async = is_async
        self.sessions: list[_FakeBoltSession] = []
        self.committed_items: list[Any] = []
        self.fail_begin = False
        self.fail_commit = False
        self.fail_rollback = False
        self.slow_commit = False
        self.slow_rollback = False
        self.sleep_duration = 5.0
        self.async_started: asyncio.Event = asyncio.Event()

    def get_server_info(self) -> SimpleNamespace:
        return SimpleNamespace(
            agent=self._agent,
            protocol_version=(5, 0),
            _metadata={"server": self._agent},
        )

    def session(self, **kwargs: Any) -> _FakeBoltSession:
        sess = (
            _FakeAsyncBoltSession(self, **kwargs)
            if self._is_async
            else _FakeBoltSession(self, **kwargs)
        )
        self.sessions.append(sess)
        return sess

    def close(self) -> None:
        pass

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FakeFalkorGraph:
    def query(self, statement: str, parameters: dict[str, Any] | None = None) -> Any:
        del statement, parameters
        return SimpleNamespace(header=[], result_set=[])

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


class _FaultyEmbeddedConnProxy:
    """Thin proxy around DuckDB or Relate connection for commit/rollback/drop/cancel faults."""

    def __init__(self, inner: Any, *, engine: str) -> None:
        self._inner = inner
        self._engine = engine
        self.fail_commit = False
        self.fail_rollback = False
        self.dropped = False
        self.slow_delay = 0.0
        self.slow_started: threading.Event = threading.Event()
        self._autocommit = getattr(inner, "autocommit", True)

    @property
    def autocommit(self) -> bool:
        if hasattr(self._inner, "autocommit"):
            return bool(self._inner.autocommit)
        return bool(self._autocommit)

    @autocommit.setter
    def autocommit(self, value: bool) -> None:
        if hasattr(self._inner, "autocommit"):
            self._inner.autocommit = value
        self._autocommit = value

    def _transaction_open(self) -> bool:
        probe = getattr(self._inner, "_transaction_open", None)
        if callable(probe):
            return bool(probe())
        return False

    def execute(self, statement: str, parameters: Any = None) -> Any:
        if self.dropped:
            raise RuntimeError("connection dropped")
        upper = str(statement).strip().upper()
        if self.slow_delay > 0 and "SLOW_EXEC" in upper:
            self.slow_started.set()
            time.sleep(self.slow_delay)
        if self._engine == "duckdb":
            if upper == "COMMIT" and self.fail_commit:
                raise RuntimeError("simulated duckdb commit failure")
            if upper == "ROLLBACK" and self.fail_rollback:
                raise RuntimeError("simulated duckdb rollback failure")
        if parameters is None:
            return self._inner.execute(statement)
        return self._inner.execute(statement, parameters)

    def sql(self, statement: str, params: Any = None) -> Any:
        if self.dropped:
            raise RuntimeError("connection dropped")
        return self._inner.sql(statement, params=params)

    def cursor(self) -> Any:
        return self._inner.cursor()

    def commit(self) -> None:
        if self.dropped:
            raise RuntimeError("connection dropped")
        if self.fail_commit:
            raise RuntimeError(f"simulated {self._engine} commit failure")
        self._inner.commit()

    def rollback(self) -> None:
        if self.dropped:
            raise RuntimeError("connection dropped")
        if self.fail_rollback:
            raise RuntimeError(f"simulated {self._engine} rollback failure")
        self._inner.rollback()

    def close(self) -> None:
        self._inner.close()

    def __getattr__(self, name: str) -> Any:
        raise AttributeError(name)


# ---------------------------------------------------------------------------
# Observation helpers
# ---------------------------------------------------------------------------


def _exc_info(exc: BaseException) -> dict[str, Any]:
    ctx = getattr(exc, "context", None)
    return {
        "type": type(exc).__name__,
        "code": getattr(exc, "code", None),
        "engine": ctx.get("engine") if isinstance(ctx, dict) else None,
        "backend": ctx.get("backend") if isinstance(ctx, dict) else None,
        "msg": str(exc)[:160],
    }


def _tx_snapshot(tx: Any) -> dict[str, Any]:
    return {
        "state": tx.state,
        "is_active": bool(tx.is_active),
        "supports_savepoints": bool(tx.supports_savepoints),
    }


async def _call(is_async: bool, fn: Any, *args: Any, **kwargs: Any) -> Any:
    res = fn(*args, **kwargs)
    if is_async and hasattr(res, "__await__"):
        return await res
    return res


@dataclass
class _TargetSpec:
    name: str
    kind: str  # mock, duckdb, relate, postgres, age, neo4j, memgraph, falkordb, native_*
    is_async: bool
    is_live: bool = False
    is_native: bool = False


class _TargetHandle:
    """Normalized adapter for driving a bridge transaction (or NativeTransaction) uniformly."""

    def __init__(
        self,
        spec: _TargetSpec,
        bridge: Any,
        *,
        raw_handle: Any = None,
        ok_stmt: str = "RETURN 1 AS v",
        ok_params: dict[str, Any] | None = None,
        fail_stmt: str = "RETURN 1 / 0 AS v",
        fail_params: dict[str, Any] | None = None,
        write_stmt: str = "CREATE (:ZzTx733Item {id: 1}) RETURN 1 AS v",
        write_params: dict[str, Any] | None = None,
        count_stmt: str = "MATCH (n:ZzTx733Item) RETURN count(n) AS c",
        stream_stmt: str = "RETURN 1 AS v",
        stream_params: dict[str, Any] | None = None,
        ro_mut_stmt: str = "CREATE (:ZzTx733Item {id: 99})",
        ro_mut_params: dict[str, Any] | None = None,
        bulk_plan_or_stmt: Any = None,
        bulk_batches: list[dict[str, Any]] | None = None,
        cleanup_fn: Any = None,
    ) -> None:
        self.spec = spec
        self.bridge = bridge
        self.raw_handle = raw_handle
        self.ok_stmt = ok_stmt
        self.ok_params = ok_params or {}
        self.fail_stmt = fail_stmt
        self.fail_params = fail_params or {}
        self.write_stmt = write_stmt
        self.write_params = write_params or {}
        self.count_stmt = count_stmt
        self.stream_stmt = stream_stmt
        self.stream_params = stream_params or {}
        self.ro_mut_stmt = ro_mut_stmt
        self.ro_mut_params = ro_mut_params or {}
        self.bulk_plan_or_stmt = bulk_plan_or_stmt
        self.bulk_batches = bulk_batches
        self.cleanup_fn = cleanup_fn

    async def begin(self) -> Any:
        if self.spec.is_native:
            if self.spec.is_async:
                return await self.bridge.begin_transaction()
            return self.bridge.begin_transaction_sync()
        return await _call(self.spec.is_async, self.bridge.begin_transaction)

    async def execute(
        self, tx: Any, stmt: str | None = None, params: dict[str, Any] | None = None, **kwargs: Any
    ) -> Any:
        s = self.ok_stmt if stmt is None else stmt
        p = self.ok_params if stmt is None and params is None else (params or {})
        if self.spec.is_native:
            fn = tx.execute if self.spec.is_async else tx.execute_sync
            return await _call(self.spec.is_async, fn, s, p, **kwargs)
        return await _call(self.spec.is_async, tx.execute, s, p, **kwargs)

    async def execute_to_arrow(
        self, tx: Any, stmt: str | None = None, params: dict[str, Any] | None = None
    ) -> Any:
        s = self.ok_stmt if stmt is None else stmt
        p = self.ok_params if stmt is None and params is None else (params or {})
        if self.spec.is_native:
            fn = tx.execute_arrow if self.spec.is_async else tx.execute_arrow_sync
            return await _call(self.spec.is_async, fn, s, p)
        return await _call(self.spec.is_async, tx.execute_to_arrow, s, p)

    async def execute_to_polars(
        self, tx: Any, stmt: str | None = None, params: dict[str, Any] | None = None
    ) -> Any:
        s = self.ok_stmt if stmt is None else stmt
        p = self.ok_params if stmt is None and params is None else (params or {})
        return await _call(self.spec.is_async, tx.execute_to_polars, s, p)

    async def stream_open(
        self,
        tx: Any,
        stmt: str | None = None,
        params: dict[str, Any] | None = None,
        fetch_size: int = 1,
    ) -> Any:
        s = self.stream_stmt if stmt is None else stmt
        p = self.stream_params if stmt is None and params is None else (params or {})
        if self.spec.is_native:
            fn = tx.stream if self.spec.is_async else tx.stream_sync
            return await _call(self.spec.is_async, fn, s, p, fetch_size)
        return await _call(self.spec.is_async, tx.stream, s, p, fetch_size)

    async def stream_next(self, stream: Any) -> Any:
        if self.spec.is_native:
            fn = stream.next_chunk if self.spec.is_async else stream.next_chunk_sync
            return await _call(self.spec.is_async, fn)
        return await _call(self.spec.is_async, stream.next_batch)

    async def stream_close(self, stream: Any) -> None:
        if self.spec.is_native:
            fn = stream.close if self.spec.is_async else stream.close_sync
            await _call(self.spec.is_async, fn)
            return
        await _call(self.spec.is_async, stream.close)

    async def execute_bulk(self, tx: Any) -> Any:
        if isinstance(self.bulk_plan_or_stmt, str):
            return await _call(
                self.spec.is_async, tx.execute_bulk, self.bulk_plan_or_stmt, self.bulk_batches
            )
        return await _call(self.spec.is_async, tx.execute_bulk, self.bulk_plan_or_stmt)

    async def commit(self, tx: Any) -> None:
        if self.spec.is_native:
            fn = tx.commit if self.spec.is_async else tx.commit_sync
            await _call(self.spec.is_async, fn)
            return
        await _call(self.spec.is_async, tx.commit)

    async def rollback(self, tx: Any) -> None:
        if self.spec.is_native:
            fn = tx.rollback if self.spec.is_async else tx.rollback_sync
            await _call(self.spec.is_async, fn)
            return
        await _call(self.spec.is_async, tx.rollback)

    async def savepoint(self, tx: Any, name: str) -> None:
        if self.spec.is_native:
            fn = tx.savepoint if self.spec.is_async else tx.savepoint_sync
            await _call(self.spec.is_async, fn, name)
            return
        await _call(self.spec.is_async, tx.savepoint, name)

    async def rollback_to_savepoint(self, tx: Any, name: str) -> None:
        if self.spec.is_native:
            fn = tx.rollback_to_savepoint if self.spec.is_async else tx.rollback_to_savepoint_sync
            await _call(self.spec.is_async, fn, name)
            return
        await _call(self.spec.is_async, tx.rollback_to_savepoint, name)

    async def release_savepoint(self, tx: Any, name: str) -> None:
        if self.spec.is_native:
            fn = tx.release_savepoint if self.spec.is_async else tx.release_savepoint_sync
            await _call(self.spec.is_async, fn, name)
            return
        await _call(self.spec.is_async, tx.release_savepoint, name)

    async def bridge_execute(
        self, stmt: str | None = None, params: dict[str, Any] | None = None
    ) -> Any:
        s = self.ok_stmt if stmt is None else stmt
        p = self.ok_params if stmt is None and params is None else (params or {})
        if self.spec.is_native:
            fn = self.bridge.execute if self.spec.is_async else self.bridge.execute_sync
            return await _call(self.spec.is_async, fn, s, p)
        return await _call(self.spec.is_async, self.bridge.execute, s, p)

    async def close(self) -> None:
        try:
            if self.spec.is_native:
                if self.spec.is_async:
                    await self.bridge.close_async()
                else:
                    self.bridge.close()
            else:
                await _call(self.spec.is_async, self.bridge.close)
        except Exception:
            pass
        if self.cleanup_fn is not None:
            try:
                res = self.cleanup_fn()
                if hasattr(res, "__await__"):
                    await res
            except Exception:
                pass

    def connection_restored(self) -> dict[str, Any]:
        if self.spec.kind in ("postgres", "age") and self.raw_handle is not None:
            return {
                "autocommit": getattr(self.raw_handle, "autocommit", None),
                "pg_status": getattr(
                    getattr(self.raw_handle, "info", None), "transaction_status", None
                ),
            }
        if self.spec.kind == "relate" and self.raw_handle is not None:
            probe = getattr(self.raw_handle, "_transaction_open", None)
            return {
                "autocommit": getattr(self.raw_handle, "autocommit", None),
                "tx_open": probe() if callable(probe) else None,
            }
        if (
            self.spec.kind in ("neo4j", "memgraph")
            and self.raw_handle is not None
            and hasattr(self.raw_handle, "sessions")
        ):
            return {
                "sessions_closed": [s.closed for s in self.raw_handle.sessions],
            }
        return {}


def _build_offline_target(
    spec: _TargetSpec,
    *,
    read_only: bool = False,
    fault_proxy: bool = False,
) -> _TargetHandle:
    kind = spec.kind
    is_async = spec.is_async

    if kind == "mock":

        class _FailAwareMockBridge(MockBridge):
            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                if "FAIL_MOCK" in str(statement):
                    raise RuntimeError("simulated mock statement failure")
                return super().execute(statement, parameters)

        class _AsyncFailAwareMockBridge(AsyncMockBridge):
            def __init__(self) -> None:
                super().__init__(sync_mock=_FailAwareMockBridge())

        bridge: Any = _AsyncFailAwareMockBridge() if is_async else _FailAwareMockBridge()
        bridge.queue_result([{"v": 1}])
        plan = create_bulk_create_plan(ZzTx733Item, [{"id": 1, "name": "a"}], dialect="cypher")
        return _TargetHandle(spec, bridge, fail_stmt="FAIL_MOCK", bulk_plan_or_stmt=plan)

    if kind == "duckdb":
        assert duckdb is not None
        raw = duckdb.connect(":memory:")
        raw.execute("CREATE TABLE zz_tx733_items(id INTEGER, name VARCHAR)")
        con: Any = _FaultyEmbeddedConnProxy(raw, engine="duckdb") if fault_proxy else raw
        bridge = (
            AsyncDuckDbBridge(con, dialect="sql_pgq")
            if False
            else (AsyncDuckDbBridge(con) if is_async else DuckDbBridge(con))
        )
        if read_only:
            bridge.read_only = True
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=con,
            ok_stmt="SELECT 1 AS v",
            fail_stmt="SELECT * FROM zz_tx733_missing_table",
            write_stmt="INSERT INTO zz_tx733_items VALUES (1, 'a')",
            count_stmt="SELECT count(*) AS c FROM zz_tx733_items",
            stream_stmt="SELECT range AS v FROM range(1, 4)",
            ro_mut_stmt="INSERT INTO zz_tx733_items VALUES (99, 'ro')",
            bulk_plan_or_stmt=create_bulk_create_plan(
                ZzTx733Item, [{"id": 10, "name": "b"}], dialect="cypher"
            ),
        )

    if kind == "relate":
        assert relate is not None
        raw = relate.connect(":memory:")
        con = _FaultyEmbeddedConnProxy(raw, engine="relate") if fault_proxy else raw
        bridge = AsyncRelateBridge(con) if is_async else RelateBridge(con)
        plan = create_bulk_create_plan(ZzTx733Item, [{"id": 1, "name": "a"}], dialect="cypher")
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=con,
            ok_stmt="RETURN 1 AS v",
            fail_stmt="RETURN 1 / 0 AS v",
            write_stmt="CREATE (:ZzTx733Item {id: 1}) RETURN 1 AS v",
            count_stmt="MATCH (n:ZzTx733Item) RETURN count(n) AS c",
            stream_stmt="RETURN 1 AS v",
            ro_mut_stmt="CREATE (:ZzTx733Item {id: 99})",
            bulk_plan_or_stmt=plan,
        )

    if kind in ("postgres", "age"):
        conn = _FakePsycopgConnection(
            read_only_server=read_only,
            age_initialized=(kind == "age"),
        )
        dialect = "age" if kind == "age" else "sql_pgq"
        bridge = (
            AsyncPostgresBridge(conn, dialect=dialect, read_only=read_only)
            if is_async
            else PostgresBridge(conn, dialect=dialect, read_only=read_only)
        )
        bulk_stmt = (
            "INSERT INTO zz_tx733_items VALUES ($id, $name)"
            if kind == "postgres"
            else create_bulk_create_plan(
                ZzTx733Item, [{"id": 1, "name": "a"}], dialect="age", graph_name="zz_tx733_g"
            )
        )
        bulk_batches = (
            [{"id": 10, "name": "b", "batch": [{"id": 10, "name": "b"}]}]
            if kind == "postgres"
            else None
        )
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=conn,
            ok_stmt="SELECT 1 AS v",
            fail_stmt="SELECT 1 / 0 AS v",
            write_stmt="INSERT INTO zz_tx733_items VALUES (1, 'a')",
            count_stmt="SELECT COUNT_ITEMS() AS c",
            stream_stmt="SELECT * FROM STREAM_SERIES() AS v",
            ro_mut_stmt="INSERT INTO zz_tx733_items VALUES (99, 'ro')",
            bulk_plan_or_stmt=bulk_stmt,
            bulk_batches=bulk_batches,
        )

    if kind in ("neo4j", "memgraph"):
        agent = "Memgraph/3.14.0" if kind == "memgraph" else "Neo4j/5.26.0"
        driver = _FakeBoltDriver(agent=agent, is_async=is_async)
        bridge = (
            AsyncNeo4jBoltBridge(driver, engine=kind, read_only=read_only)
            if is_async
            else Neo4jBoltBridge(driver, engine=kind, read_only=read_only)
        )
        plan = create_bulk_create_plan(ZzTx733Item, [{"id": 1, "name": "a"}], dialect=kind)
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=driver,
            ok_stmt="RETURN 1 AS v",
            fail_stmt="FAIL",
            write_stmt="CREATE (:ZzTx733Item {id: 1}) RETURN 1 AS v",
            count_stmt="MATCH (n:ZzTx733Item) RETURN COUNT_ITEMS() AS c",
            stream_stmt="RETURN STREAM_SERIES() AS v",
            ro_mut_stmt="CREATE (:ZzTx733Item {id: 99})",
            bulk_plan_or_stmt=plan,
        )

    if kind == "falkordb":
        graph = _FakeFalkorGraph()
        bridge = AsyncFalkorDBBridge(graph) if is_async else FalkorDBBridge(graph)
        return _TargetHandle(spec, bridge, raw_handle=graph)

    raise ValueError(f"Unknown offline target kind: {kind}")


# ---------------------------------------------------------------------------
# Scenario runners returning normalized JSON observations
# ---------------------------------------------------------------------------


async def _try_op(coro_fn: Any) -> dict[str, Any]:
    try:
        res = await coro_fn()
        return {"ok": True, "result_type": type(res).__name__ if res is not None else None}
    except BaseException as exc:
        if isinstance(exc, asyncio.CancelledError):
            raise
        return {"ok": False, "error": _exc_info(exc)}


async def _run_scenario(
    spec: _TargetSpec,
    scenario: str,
    build_handle: Any,
) -> dict[str, Any]:
    """Runs one named scenario against a target and returns a normalized observation dict."""
    if spec.kind == "falkordb" or spec.kind == "native_falkordb":
        if scenario != "begin_lifecycle":
            return {"skipped": "falkordb_no_transactions"}
        h = await build_handle(spec)
        try:
            try:
                await h.begin()
                return {"ok": True}
            except BaseException as exc:
                return {"ok": False, "error": _exc_info(exc)}
        finally:
            await h.close()

    if scenario == "begin_lifecycle":
        h = await build_handle(spec)
        try:
            tx = await h.begin()
            s0 = _tx_snapshot(tx)
            await h.execute(tx)
            s1 = _tx_snapshot(tx)
            await h.commit(tx)
            s2 = _tx_snapshot(tx)
            tx2 = await h.begin()
            await h.rollback(tx2)
            s3 = _tx_snapshot(tx2)
            return {
                "after_begin": s0,
                "after_execute": s1,
                "after_commit": s2,
                "after_rollback": s3,
                "restored": h.connection_restored(),
            }
        finally:
            await h.close()

    if scenario == "methods_when_active":
        h = await build_handle(spec)
        out: dict[str, Any] = {}
        try:
            tx = await h.begin()
            out["execute"] = await _try_op(lambda: h.execute(tx))
            out["execute_to_arrow"] = await _try_op(lambda: h.execute_to_arrow(tx))
            if hasattr(tx, "execute_to_polars"):
                out["execute_to_polars"] = await _try_op(lambda: h.execute_to_polars(tx))
            else:
                out["execute_to_polars"] = {"na": True}
            if hasattr(tx, "stream") or hasattr(tx, "stream_sync"):

                async def _do_stream() -> str:
                    st = await h.stream_open(tx)
                    try:
                        while await h.stream_next(st) is not None:
                            pass
                    finally:
                        await h.stream_close(st)
                    return "ok"

                out["stream"] = await _try_op(_do_stream)
            else:
                out["stream"] = {"na": True}
            if not spec.is_native and h.bulk_plan_or_stmt is not None:
                out["execute_bulk"] = await _try_op(lambda: h.execute_bulk(tx))
            else:
                out["execute_bulk"] = {"na": True}
            await h.rollback(tx)
            out["end_state"] = _tx_snapshot(tx)
            return out
        finally:
            await h.close()

    if scenario == "failing_statement_and_failed_state":
        h = await build_handle(spec)
        out = {}
        try:
            tx = await h.begin()
            out["fail_exec"] = await _try_op(lambda: h.execute(tx, h.fail_stmt, h.fail_params))
            out["after_fail"] = _tx_snapshot(tx)
            out["while_failed_execute"] = await _try_op(lambda: h.execute(tx))
            out["while_failed_arrow"] = await _try_op(lambda: h.execute_to_arrow(tx))
            if hasattr(tx, "execute_to_polars"):
                out["while_failed_polars"] = await _try_op(lambda: h.execute_to_polars(tx))
            else:
                out["while_failed_polars"] = {"na": True}
            if hasattr(tx, "stream") or hasattr(tx, "stream_sync"):
                out["while_failed_stream"] = await _try_op(lambda: h.stream_open(tx))
            else:
                out["while_failed_stream"] = {"na": True}
            if not spec.is_native and h.bulk_plan_or_stmt is not None:
                out["while_failed_bulk"] = await _try_op(lambda: h.execute_bulk(tx))
            else:
                out["while_failed_bulk"] = {"na": True}
            out["while_failed_commit"] = await _try_op(lambda: h.commit(tx))
            out["state_before_rollback"] = _tx_snapshot(tx)
            out["rollback"] = await _try_op(lambda: h.rollback(tx))
            out["after_rollback"] = _tx_snapshot(tx)
            out["restored"] = h.connection_restored()
            out["usable_after"] = await _try_op(lambda: h.bridge_execute())
            return out
        finally:
            await h.close()

    if scenario in ("methods_when_committed", "methods_when_rolled_back"):
        h = await build_handle(spec)
        out = {}
        try:
            tx = await h.begin()
            if scenario == "methods_when_committed":
                await h.commit(tx)
            else:
                await h.rollback(tx)
            out["initial"] = _tx_snapshot(tx)
            out["execute"] = await _try_op(lambda: h.execute(tx))
            out["execute_to_arrow"] = await _try_op(lambda: h.execute_to_arrow(tx))
            if hasattr(tx, "execute_to_polars"):
                out["execute_to_polars"] = await _try_op(lambda: h.execute_to_polars(tx))
            else:
                out["execute_to_polars"] = {"na": True}
            if hasattr(tx, "stream") or hasattr(tx, "stream_sync"):
                out["stream"] = await _try_op(lambda: h.stream_open(tx))
            else:
                out["stream"] = {"na": True}
            if not spec.is_native and h.bulk_plan_or_stmt is not None:
                out["execute_bulk"] = await _try_op(lambda: h.execute_bulk(tx))
            else:
                out["execute_bulk"] = {"na": True}
            out["commit"] = await _try_op(lambda: h.commit(tx))
            out["rollback"] = await _try_op(lambda: h.rollback(tx))
            out["end_state"] = _tx_snapshot(tx)
            return out
        finally:
            await h.close()

    if scenario == "option_validation_errors":
        h = await build_handle(spec)
        try:
            tx = await h.begin()
            if spec.kind in ("postgres", "age", "neo4j", "memgraph") or spec.is_native:
                err_res = await _try_op(
                    lambda: h.execute(tx, h.ok_stmt, h.ok_params, database="zz_other_db")
                )
            else:
                # Bridges without option kwargs: check invalid pagination parameter (-1) or savepoint name
                err_res = await _try_op(lambda: h.execute(tx, "RETURN 1 LIMIT $n", {"n": -1}))
            after_opt = _tx_snapshot(tx)
            still_usable = await _try_op(lambda: h.execute(tx))
            if tx.state == "ACTIVE":
                await h.rollback(tx)
            elif tx.state == "FAILED":
                await _try_op(lambda: h.rollback(tx))
            return {
                "validation_refusal": err_res,
                "state_after_validation_error": after_opt,
                "subsequent_execute": still_usable,
            }
        finally:
            await h.close()

    if scenario == "read_only_refusal":
        if spec.kind in ("mock", "relate"):
            return {"na": f"{spec.kind}_no_read_only_mode"}
        h = await build_handle(spec, read_only=True)
        try:
            tx = await h.begin()
            refusal = await _try_op(lambda: h.execute(tx, h.ro_mut_stmt, h.ro_mut_params))
            after_ro = _tx_snapshot(tx)
            subsequent_read = await _try_op(lambda: h.execute(tx))
            end_rb = await _try_op(lambda: h.rollback(tx))
            return {
                "refusal": refusal,
                "state_after_ro_refusal": after_ro,
                "subsequent_read": subsequent_read,
                "rollback": end_rb,
                "restored": h.connection_restored(),
            }
        finally:
            await h.close()

    if scenario == "open_stream_guards":
        h = await build_handle(spec)
        out = {}
        try:
            tx = await h.begin()
            if not (hasattr(tx, "stream") or hasattr(tx, "stream_sync")):
                await h.rollback(tx)
                return {"na": "no_stream_method"}
            st = await h.stream_open(tx)
            out["while_open_execute"] = await _try_op(lambda: h.execute(tx))
            out["while_open_arrow"] = await _try_op(lambda: h.execute_to_arrow(tx))
            if hasattr(tx, "execute_to_polars"):
                out["while_open_polars"] = await _try_op(lambda: h.execute_to_polars(tx))
            else:
                out["while_open_polars"] = {"na": True}
            out["while_open_stream"] = await _try_op(lambda: h.stream_open(tx))
            if not spec.is_native and h.bulk_plan_or_stmt is not None:
                out["while_open_bulk"] = await _try_op(lambda: h.execute_bulk(tx))
            else:
                out["while_open_bulk"] = {"na": True}
            out["while_open_commit"] = await _try_op(lambda: h.commit(tx))
            if tx.supports_savepoints:
                out["while_open_savepoint"] = await _try_op(lambda: h.savepoint(tx, "sp_stream"))
            else:
                out["while_open_savepoint"] = {"na": True}
            await h.stream_close(st)
            out["after_close_execute"] = await _try_op(lambda: h.execute(tx))
            out["after_close_commit"] = await _try_op(lambda: h.commit(tx))

            # Open stream then rollback directly
            tx2 = await h.begin()
            st2 = await h.stream_open(tx2)
            out["rollback_with_open_stream"] = await _try_op(lambda: h.rollback(tx2))
            out["stream_closed_on_rollback"] = getattr(st2, "is_closed", None)
            out["after_stream_rollback_state"] = _tx_snapshot(tx2)
            out["usable_after"] = await _try_op(lambda: h.bridge_execute())
            return out
        finally:
            await h.close()

    if scenario == "savepoints":
        h = await build_handle(spec)
        out = {}
        tx = None
        tx2 = None
        try:
            tx = await h.begin()
            if not tx.supports_savepoints:
                out["savepoint"] = await _try_op(lambda: h.savepoint(tx, "sp1"))
                out["rollback_to"] = await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
                out["release"] = await _try_op(lambda: h.release_savepoint(tx, "sp1"))
                out["after"] = _tx_snapshot(tx)
                await h.rollback(tx)
                return out

            # 1. basic savepoint + rollback_to
            await h.execute(tx, h.write_stmt, h.write_params)
            await h.savepoint(tx, "sp1")
            await h.execute(tx, h.write_stmt, h.write_params)
            out["rollback_to_sp1"] = await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            out["after_rollback_to_sp1"] = _tx_snapshot(tx)
            # 2. nested savepoints: sp2 then rollback_to sp1 discards sp2
            await h.savepoint(tx, "sp2")
            await h.rollback_to_savepoint(tx, "sp1")
            out["release_discarded_sp2"] = await _try_op(lambda: h.release_savepoint(tx, "sp2"))
            # recover if release missing marked FAILED
            if tx.state == "FAILED":
                await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            # 3. release outer discards inner
            await h.savepoint(tx, "sp_outer")
            await h.savepoint(tx, "sp_inner")
            out["release_outer"] = await _try_op(lambda: h.release_savepoint(tx, "sp_outer"))
            out["release_inner_after_outer"] = await _try_op(
                lambda: h.release_savepoint(tx, "sp_inner")
            )
            if tx.state == "FAILED":
                await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            # 4. duplicate / shadowed savepoint name
            await h.savepoint(tx, "sp_dup")
            out["duplicate_name"] = await _try_op(lambda: h.savepoint(tx, "sp_dup"))
            if tx.state == "ACTIVE" and out["duplicate_name"]["ok"]:
                out["release_shadowed"] = await _try_op(lambda: h.release_savepoint(tx, "sp_dup"))
                out["release_outer_dup"] = await _try_op(lambda: h.release_savepoint(tx, "sp_dup"))
            if tx.state == "FAILED":
                await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            # 5. invalid savepoint name
            out["invalid_name"] = await _try_op(lambda: h.savepoint(tx, "1bad-sp"))
            out["state_after_invalid_name"] = _tx_snapshot(tx)
            if tx.state == "FAILED":
                await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            # 6. missing savepoint name
            out["missing_rollback_to"] = await _try_op(
                lambda: h.rollback_to_savepoint(tx, "zz_missing_sp")
            )
            out["state_after_missing"] = _tx_snapshot(tx)
            if tx.state == "FAILED":
                await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            # 7. failing statement inside savepoint -> rollback_to recovers ACTIVE
            out["fail_inside_sp"] = await _try_op(lambda: h.execute(tx, h.fail_stmt, h.fail_params))
            out["state_before_sp_recover"] = _tx_snapshot(tx)
            out["recover_from_failed"] = await _try_op(lambda: h.rollback_to_savepoint(tx, "sp1"))
            out["state_after_sp_recover"] = _tx_snapshot(tx)
            out["exec_after_recover"] = await _try_op(lambda: h.execute(tx))
            out["commit_after_recover"] = await _try_op(lambda: h.commit(tx))

            # 8. failing savepoint SQL itself (e.g., reserved keyword 'select' on PG/AGE)
            if spec.kind in (
                "postgres",
                "age",
                "live_pg19_bridge",
                "live_pg19_native",
                "live_age_bridge",
                "live_age_native",
            ):
                tx2 = await h.begin()
                out["failing_sp_sql"] = await _try_op(lambda: h.savepoint(tx2, "select"))
                out["state_after_failing_sp_sql"] = _tx_snapshot(tx2)
                await _try_op(lambda: h.rollback(tx2))
            else:
                out["failing_sp_sql"] = {"na": True}
            return out
        finally:
            for t in (tx, tx2):
                if t is not None and getattr(t, "state", None) in ("ACTIVE", "FAILED"):
                    await _try_op(lambda t=t: h.rollback(t))
            await h.close()

    if scenario == "commit_failure":
        if spec.is_live:
            return {"na": "fault_injection_offline_only"}
        h = await build_handle(spec, fault_proxy=True)
        try:
            if spec.kind == "mock":
                return {"na": "mock_commit_cannot_fail"}
            if spec.kind in ("postgres", "age"):
                h.raw_handle.fail_commit = True
            elif spec.kind in ("neo4j", "memgraph"):
                h.raw_handle.fail_commit = True
            elif spec.kind in ("duckdb", "relate"):
                h.raw_handle.fail_commit = True
            tx = await h.begin()
            res = await _try_op(lambda: h.commit(tx))
            after = _tx_snapshot(tx)
            restored = h.connection_restored()
            if spec.kind in ("postgres", "age"):
                h.raw_handle.fail_commit = False
            elif spec.kind in ("neo4j", "memgraph"):
                h.raw_handle.fail_commit = False
            elif spec.kind in ("duckdb", "relate"):
                h.raw_handle.fail_commit = False
            # Also try rollback after commit failure
            rb_after = await _try_op(lambda: h.rollback(tx))
            usable = await _try_op(lambda: h.bridge_execute())
            return {
                "commit_error": res,
                "after_commit_failure": after,
                "restored": restored,
                "rollback_after": rb_after,
                "usable_after": usable,
            }
        finally:
            await h.close()

    if scenario == "rollback_failure":
        if spec.is_live:
            return {"na": "fault_injection_offline_only"}
        if spec.kind == "mock":
            return {"na": "mock_rollback_cannot_fail"}
        h = await build_handle(spec, fault_proxy=True)
        try:
            if spec.kind in ("postgres", "age", "neo4j", "memgraph", "duckdb", "relate"):
                h.raw_handle.fail_rollback = True
            tx = await h.begin()
            res = await _try_op(lambda: h.rollback(tx))
            after = _tx_snapshot(tx)
            restored = h.connection_restored()
            h.raw_handle.fail_rollback = False
            usable = await _try_op(lambda: h.bridge_execute())
            return {
                "rollback_error": res,
                "after_rollback_failure": after,
                "restored": restored,
                "usable_after": usable,
            }
        finally:
            await h.close()

    if scenario == "context_manager":
        h = await build_handle(spec)
        try:
            tx = await h.begin()
            enter_attr = "__aenter__" if spec.is_async else "__enter__"
            exit_attr = "__aexit__" if spec.is_async else "__exit__"
            if not (hasattr(tx, enter_attr) and hasattr(tx, exit_attr)):
                await h.rollback(tx)
                return {"supported": False}

            async def _enter(t: Any) -> Any:
                return await t.__aenter__() if spec.is_async else t.__enter__()

            async def _exit(t: Any, et: Any = None, ev: Any = None, eb: Any = None) -> Any:
                if spec.is_async:
                    return await t.__aexit__(et, ev, eb)
                return t.__exit__(et, ev, eb)

            # 1. clean exit commits
            await _enter(tx)
            await h.execute(tx)
            await _exit(tx)
            clean_state = _tx_snapshot(tx)

            # 2. exception exit rolls back
            tx2 = await h.begin()
            await _enter(tx2)
            boom = RuntimeError("boom")
            ex_res = await _try_op(lambda: _exit(tx2, RuntimeError, boom, None))
            ex_state = _tx_snapshot(tx2)

            # 3. clean exit when FAILED raises and rolls back
            tx3 = await h.begin()
            await _enter(tx3)
            await _try_op(lambda: h.execute(tx3, h.fail_stmt, h.fail_params))
            failed_clean = await _try_op(lambda: _exit(tx3))
            failed_clean_state = _tx_snapshot(tx3)

            # 4. clean exit when already committed is no-op
            tx4 = await h.begin()
            await _enter(tx4)
            await h.commit(tx4)
            already_committed_exit = await _try_op(lambda: _exit(tx4))

            return {
                "supported": True,
                "clean_state": clean_state,
                "exception_exit": ex_res,
                "exception_state": ex_state,
                "failed_clean_exit": failed_clean,
                "failed_clean_state": failed_clean_state,
                "already_committed_exit": already_committed_exit,
                "restored": h.connection_restored(),
            }
        finally:
            await h.close()

    if scenario == "connection_dropped":
        if spec.is_live:
            return {"na": "fault_injection_offline_only"}
        if spec.kind == "mock":
            return {"na": "mock_no_connection"}
        h = await build_handle(spec, fault_proxy=True)
        try:
            tx = await h.begin()
            if spec.kind in ("postgres", "age"):
                h.raw_handle.closed = 1
            elif spec.kind in ("neo4j", "memgraph"):
                h.raw_handle.sessions[-1].last_tx._closed = True
                h.raw_handle.sessions[-1].closed = True
            elif spec.kind in ("duckdb", "relate"):
                h.raw_handle.dropped = True
            snap = _tx_snapshot(tx)
            ex_res = await _try_op(lambda: h.execute(tx))
            cm_res = await _try_op(lambda: h.commit(tx))
            rb_res = await _try_op(lambda: h.rollback(tx))
            return {
                "after_drop_snapshot": snap,
                "execute": ex_res,
                "commit": cm_res,
                "rollback": rb_res,
                "after_snapshot": _tx_snapshot(tx),
                "restored": h.connection_restored(),
            }
        finally:
            await h.close()

    if scenario == "async_cancellation":
        if not spec.is_async:
            return {"na": "sync_target"}
        if spec.is_live:
            return {"na": "offline_fault_injection"}
        if spec.kind in ("mock",):
            return {"na": "mock_no_await_point"}
        out = {}

        async def _cancel_phase(phase: str) -> dict[str, Any]:
            h = await build_handle(spec, fault_proxy=True)
            try:
                if spec.kind in ("postgres", "age"):
                    h.raw_handle.sleep_duration = 5.0
                elif spec.kind in ("neo4j", "memgraph"):
                    h.raw_handle.sleep_duration = 5.0
                    if phase == "commit":
                        h.raw_handle.slow_commit = True
                    elif phase == "rollback":
                        h.raw_handle.slow_rollback = True
                elif spec.kind in ("duckdb", "relate"):
                    h.raw_handle.slow_delay = 0.25

                tx = await h.begin()
                if phase == "execute":
                    stmt = (
                        "SELECT pg_sleep(5)"
                        if spec.kind in ("postgres", "age")
                        else "MATCH (n) WHERE SLOW_EXEC RETURN n"
                        if spec.kind in ("neo4j", "memgraph", "relate")
                        else "SELECT 'SLOW_EXEC' AS v"
                    )
                    task = asyncio.create_task(h.execute(tx, stmt))
                elif phase == "stream":
                    stmt = (
                        "SELECT pg_sleep(5)"
                        if spec.kind in ("postgres", "age")
                        else "MATCH (n) WHERE SLOW_EXEC RETURN n"
                        if spec.kind in ("neo4j", "memgraph")
                        else "SELECT 'SLOW_EXEC' AS v"
                    )
                    if not hasattr(tx, "stream"):
                        await h.rollback(tx)
                        return {"na": True}
                    task = asyncio.create_task(h.stream_open(tx, stmt))
                elif phase == "commit":
                    if spec.kind not in ("neo4j", "memgraph"):
                        await h.rollback(tx)
                        return {"na": "instant_sync_commit"}
                    task = asyncio.create_task(h.commit(tx))
                else:  # rollback
                    if spec.kind not in ("neo4j", "memgraph"):
                        await h.rollback(tx)
                        return {"na": "instant_sync_rollback"}
                    task = asyncio.create_task(h.rollback(tx))

                if spec.kind in ("postgres", "age"):
                    await asyncio.to_thread(h.raw_handle.sleep_started.wait, 1.0)
                elif spec.kind in ("neo4j", "memgraph"):
                    await asyncio.wait_for(h.raw_handle.async_started.wait(), timeout=1.0)
                else:
                    await asyncio.sleep(0)

                task.cancel()
                cancelled = False
                try:
                    await task
                except asyncio.CancelledError:
                    cancelled = True
                snap = _tx_snapshot(tx)
                if phase == "rollback":
                    rb = {"na": True}
                else:
                    rb = await _try_op(lambda: h.rollback(tx))
                return {
                    "cancelled": cancelled,
                    "after_cancel": snap,
                    "rollback_after": rb,
                    "after_rollback": _tx_snapshot(tx),
                    "restored": h.connection_restored(),
                }
            finally:
                await h.close()

        for phase in ("execute", "stream", "commit", "rollback"):
            out[phase] = await _cancel_phase(phase)
        return out

    raise ValueError(f"Unknown scenario: {scenario}")


SCENARIOS: tuple[str, ...] = (
    "begin_lifecycle",
    "methods_when_active",
    "failing_statement_and_failed_state",
    "methods_when_committed",
    "methods_when_rolled_back",
    "option_validation_errors",
    "read_only_refusal",
    "open_stream_guards",
    "savepoints",
    "commit_failure",
    "rollback_failure",
    "context_manager",
    "connection_dropped",
    "async_cancellation",
)

OFFLINE_SPECS: tuple[_TargetSpec, ...] = (
    _TargetSpec("mock_sync", "mock", is_async=False),
    _TargetSpec("mock_async", "mock", is_async=True),
    _TargetSpec("duckdb_sync", "duckdb", is_async=False),
    _TargetSpec("duckdb_async", "duckdb", is_async=True),
    _TargetSpec("relate_sync", "relate", is_async=False),
    _TargetSpec("relate_async", "relate", is_async=True),
    _TargetSpec("postgres_sync", "postgres", is_async=False),
    _TargetSpec("postgres_async", "postgres", is_async=True),
    _TargetSpec("age_sync", "age", is_async=False),
    _TargetSpec("age_async", "age", is_async=True),
    _TargetSpec("neo4j_sync", "neo4j", is_async=False),
    _TargetSpec("neo4j_async", "neo4j", is_async=True),
    _TargetSpec("memgraph_sync", "memgraph", is_async=False),
    _TargetSpec("memgraph_async", "memgraph", is_async=True),
    _TargetSpec("falkordb_sync", "falkordb", is_async=False),
    _TargetSpec("falkordb_async", "falkordb", is_async=True),
)


async def _build_offline_handle(
    spec: _TargetSpec, *, read_only: bool = False, fault_proxy: bool = False
) -> _TargetHandle:
    return _build_offline_target(spec, read_only=read_only, fault_proxy=fault_proxy)


# ---------------------------------------------------------------------------
# Live target builders (use Voyager-compiled queries and clean up zz_tx733_*)
# ---------------------------------------------------------------------------

_HOST = get_test_host()
_PW = "voyagerpass123"


def _require_port_live(host: str, port: int, label: str) -> None:
    try:
        with socket.create_connection((host, port), timeout=1.5):
            return
    except OSError as exc:
        msg = f"{label} not reachable on {host}:{port}: {exc}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(msg)
    pytest.skip(msg)


def _ensure_live_age_graph(graph_name: str) -> None:
    assert psycopg is not None
    conn = psycopg.connect(
        host=_HOST,
        port=5455,
        user="postgres",
        password=_PW,
        dbname="voyager_graph",
        connect_timeout=3,
        autocommit=True,
    )
    try:
        with conn.cursor() as cur:
            cur.execute("CREATE EXTENSION IF NOT EXISTS age;")
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT count(*) FROM ag_graph WHERE name = %s;", (graph_name,))
            if int(cur.fetchone()[0]) == 0:
                cur.execute("SELECT create_graph(%s);", (graph_name,))
    finally:
        conn.close()


async def _build_live_handle(
    spec: _TargetSpec, *, read_only: bool = False, fault_proxy: bool = False
) -> _TargetHandle:
    del fault_proxy
    kind = spec.kind
    is_async = spec.is_async

    if kind in ("live_neo4j_bridge", "live_neo4j_native"):
        _require_port_live(_HOST, 7687, "Neo4j")
        c_ok = Query().return_(v=lit(1)).compile("neo4j")
        c_fail = Query().return_(v=lit(1) / lit(0)).compile("neo4j")
        n = ZzTx733Item.alias("n")
        c_write = (
            Query.create(n).set(n.id == 1, n.name == "zz_tx733").return_(v=n.id).compile("neo4j")
        )
        c_ro = Query.create(n).set(n.id == 99, n.name == "zz_tx733_ro").compile("neo4j")
        c_del = Query.match(n).detach_delete(n).compile("neo4j")
        plan = create_bulk_create_plan(
            ZzTx733Item, [{"id": 2, "name": "zz_tx733"}], dialect="neo4j"
        )
        if kind == "live_neo4j_native":
            uri = f"bolt://neo4j:{_PW}@{_HOST}:7687?connect_timeout=2"
            client = NativeClient.connect_read_only(uri) if read_only else NativeClient(uri)
            return _TargetHandle(
                spec,
                client,
                ok_stmt=c_ok.statement,
                ok_params=c_ok.parameters,
                fail_stmt=c_fail.statement,
                fail_params=c_fail.parameters,
                write_stmt=c_write.statement,
                write_params=c_write.parameters,
                stream_stmt=c_ok.statement,
                stream_params=c_ok.parameters,
                ro_mut_stmt=c_ro.statement,
                ro_mut_params=c_ro.parameters,
                cleanup_fn=(
                    (lambda: client.execute(c_del.statement, c_del.parameters))
                    if (is_async and not read_only)
                    else (
                        (lambda: client.execute_sync(c_del.statement, c_del.parameters))
                        if not read_only
                        else None
                    )
                ),
            )
        if is_async:
            assert AsyncGraphDatabase is not None
            drv = AsyncGraphDatabase.driver(
                f"bolt://{_HOST}:7687", auth=("neo4j", _PW), connection_timeout=2.0
            )
            bridge: Any = AsyncNeo4jBoltBridge(drv, engine="neo4j", read_only=read_only)
        else:
            assert GraphDatabase is not None
            drv = GraphDatabase.driver(
                f"bolt://{_HOST}:7687", auth=("neo4j", _PW), connection_timeout=2.0
            )
            bridge = Neo4jBoltBridge(drv, engine="neo4j", read_only=read_only)
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=drv,
            ok_stmt=c_ok.statement,
            ok_params=c_ok.parameters,
            fail_stmt=c_fail.statement,
            fail_params=c_fail.parameters,
            write_stmt=c_write.statement,
            write_params=c_write.parameters,
            stream_stmt=c_ok.statement,
            stream_params=c_ok.parameters,
            ro_mut_stmt=c_ro.statement,
            ro_mut_params=c_ro.parameters,
            bulk_plan_or_stmt=plan,
            cleanup_fn=(
                (lambda: bridge.execute(c_del.statement, c_del.parameters))
                if not read_only
                else None
            ),
        )

    if kind in ("live_memgraph_bridge", "live_memgraph_native"):
        _require_port_live(_HOST, 7688, "Memgraph")
        c_ok = Query().return_(v=lit(1)).compile("memgraph")
        c_fail = Query().return_(v=lit(1) / lit(0)).compile("memgraph")
        n = ZzTx733Item.alias("n")
        c_write = (
            Query.create(n).set(n.id == 1, n.name == "zz_tx733").return_(v=n.id).compile("memgraph")
        )
        c_ro = Query.create(n).set(n.id == 99, n.name == "zz_tx733_ro").compile("memgraph")
        c_del = Query.match(n).detach_delete(n).compile("memgraph")
        plan = create_bulk_create_plan(
            ZzTx733Item, [{"id": 2, "name": "zz_tx733"}], dialect="memgraph"
        )
        if kind == "live_memgraph_native":
            uri = f"memgraph://{_HOST}:7688?connect_timeout=2"
            client = NativeClient.connect_read_only(uri) if read_only else NativeClient(uri)
            return _TargetHandle(
                spec,
                client,
                ok_stmt=c_ok.statement,
                ok_params=c_ok.parameters,
                fail_stmt=c_fail.statement,
                fail_params=c_fail.parameters,
                write_stmt=c_write.statement,
                write_params=c_write.parameters,
                stream_stmt=c_ok.statement,
                stream_params=c_ok.parameters,
                ro_mut_stmt=c_ro.statement,
                ro_mut_params=c_ro.parameters,
                cleanup_fn=(
                    (lambda: client.execute(c_del.statement, c_del.parameters))
                    if (is_async and not read_only)
                    else (
                        (lambda: client.execute_sync(c_del.statement, c_del.parameters))
                        if not read_only
                        else None
                    )
                ),
            )
        if is_async:
            assert AsyncGraphDatabase is not None
            drv = AsyncGraphDatabase.driver(
                f"bolt://{_HOST}:7688", auth=("", ""), connection_timeout=2.0
            )
            bridge = AsyncNeo4jBoltBridge(drv, engine="memgraph", read_only=read_only)
        else:
            assert GraphDatabase is not None
            drv = GraphDatabase.driver(
                f"bolt://{_HOST}:7688", auth=("", ""), connection_timeout=2.0
            )
            bridge = Neo4jBoltBridge(drv, engine="memgraph", read_only=read_only)
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=drv,
            ok_stmt=c_ok.statement,
            ok_params=c_ok.parameters,
            fail_stmt=c_fail.statement,
            fail_params=c_fail.parameters,
            write_stmt=c_write.statement,
            write_params=c_write.parameters,
            stream_stmt=c_ok.statement,
            stream_params=c_ok.parameters,
            ro_mut_stmt=c_ro.statement,
            ro_mut_params=c_ro.parameters,
            bulk_plan_or_stmt=plan,
            cleanup_fn=(
                (lambda: bridge.execute(c_del.statement, c_del.parameters))
                if not read_only
                else None
            ),
        )

    if kind in ("live_pg19_bridge", "live_pg19_native"):
        _require_port_live(_HOST, 5456, "PostgreSQL 19")
        assert psycopg is not None
        table = f"zz_tx733_tbl_{uuid.uuid4().hex[:8]}"
        setup_conn = psycopg.connect(
            host=_HOST,
            port=5456,
            user="postgres",
            password=_PW,
            dbname="voyager_graph",
            autocommit=True,
        )
        setup_conn.execute(f"CREATE TABLE {table} (id INT, name TEXT)")
        setup_conn.close()
        c_ok = Query().return_(v=lit(1)).compile("sql_pgq")
        c_fail = Query().return_(v=lit(1) / lit(0)).compile("sql_pgq")

        def _drop_tbl() -> None:
            c = psycopg.connect(
                host=_HOST,
                port=5456,
                user="postgres",
                password=_PW,
                dbname="voyager_graph",
                autocommit=True,
            )
            try:
                c.execute(f"DROP TABLE IF EXISTS {table}")
            finally:
                c.close()

        if kind == "live_pg19_native":
            uri = f"postgresql://postgres:{_PW}@{_HOST}:5456/voyager_graph?connect_timeout=2"
            client = NativeClient.connect_read_only(uri) if read_only else NativeClient(uri)
            return _TargetHandle(
                spec,
                client,
                ok_stmt=c_ok.statement,
                ok_params=c_ok.parameters,
                fail_stmt=c_fail.statement,
                fail_params=c_fail.parameters,
                write_stmt=f"INSERT INTO {table} VALUES (1, 'a')",
                stream_stmt=c_ok.statement,
                stream_params=c_ok.parameters,
                ro_mut_stmt=f"INSERT INTO {table} VALUES (99, 'ro')",
                cleanup_fn=_drop_tbl,
            )
        conn = psycopg.connect(
            host=_HOST,
            port=5456,
            user="postgres",
            password=_PW,
            dbname="voyager_graph",
            autocommit=True,
        )
        bridge = (
            AsyncPostgresBridge(conn, dialect="sql_pgq", read_only=read_only)
            if is_async
            else PostgresBridge(conn, dialect="sql_pgq", read_only=read_only)
        )
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=conn,
            ok_stmt=c_ok.statement,
            ok_params=c_ok.parameters,
            fail_stmt=c_fail.statement,
            fail_params=c_fail.parameters,
            write_stmt=f"INSERT INTO {table} VALUES (1, 'a')",
            stream_stmt=c_ok.statement,
            stream_params=c_ok.parameters,
            ro_mut_stmt=f"INSERT INTO {table} VALUES (99, 'ro')",
            bulk_plan_or_stmt=f"INSERT INTO {table} VALUES ($id, $name)",
            bulk_batches=[{"id": 10, "name": "b", "batch": [{"id": 10, "name": "b"}]}],
            cleanup_fn=_drop_tbl,
        )

    if kind in ("live_age_bridge", "live_age_native"):
        _require_port_live(_HOST, 5455, "Apache AGE")
        assert psycopg is not None
        graph = "zz_tx733_age_graph"
        _ensure_live_age_graph(graph)
        c_ok = Query().return_(v=lit(1)).compile("age", graph_name=graph)
        c_fail = Query().return_(v=lit(1) / lit(0)).compile("age", graph_name=graph)
        n = ZzTx733Item.alias("n")
        c_write = (
            Query.create(n)
            .set(n.id == 1, n.name == "zz_tx733")
            .return_(v=n.id)
            .compile("age", graph_name=graph)
        )
        c_ro = (
            Query.create(n)
            .set(n.id == 99, n.name == "zz_tx733_ro")
            .compile("age", graph_name=graph)
        )
        c_del = Query.match(n).detach_delete(n).compile("age", graph_name=graph)
        plan = create_bulk_create_plan(
            ZzTx733Item, [{"id": 2, "name": "zz_tx733"}], dialect="age", graph_name=graph
        )
        if kind == "live_age_native":
            uri = f"age://postgres:{_PW}@{_HOST}:5455/voyager_graph?connect_timeout=2"
            client = (
                NativeClient.connect_read_only(uri, age=True)
                if read_only
                else NativeClient(uri, age=True)
            )
            return _TargetHandle(
                spec,
                client,
                ok_stmt=c_ok.statement,
                ok_params=c_ok.parameters,
                fail_stmt=c_fail.statement,
                fail_params=c_fail.parameters,
                write_stmt=c_write.statement,
                write_params=c_write.parameters,
                stream_stmt=c_ok.statement,
                stream_params=c_ok.parameters,
                ro_mut_stmt=c_ro.statement,
                ro_mut_params=c_ro.parameters,
                cleanup_fn=(
                    (lambda: client.execute(c_del.statement, c_del.parameters))
                    if (is_async and not read_only)
                    else (
                        (lambda: client.execute_sync(c_del.statement, c_del.parameters))
                        if not read_only
                        else None
                    )
                ),
            )
        conn = psycopg.connect(
            host=_HOST,
            port=5455,
            user="postgres",
            password=_PW,
            dbname="voyager_graph",
            autocommit=True,
        )
        bridge = (
            AsyncPostgresBridge(conn, graph_name=graph, dialect="age", read_only=read_only)
            if is_async
            else PostgresBridge(conn, graph_name=graph, dialect="age", read_only=read_only)
        )
        return _TargetHandle(
            spec,
            bridge,
            raw_handle=conn,
            ok_stmt=c_ok.statement,
            ok_params=c_ok.parameters,
            fail_stmt=c_fail.statement,
            fail_params=c_fail.parameters,
            write_stmt=c_write.statement,
            write_params=c_write.parameters,
            stream_stmt=c_ok.statement,
            stream_params=c_ok.parameters,
            ro_mut_stmt=c_ro.statement,
            ro_mut_params=c_ro.parameters,
            bulk_plan_or_stmt=plan,
            cleanup_fn=(
                (lambda: bridge.execute(c_del.statement, c_del.parameters))
                if not read_only
                else None
            ),
        )

    if kind in ("falkordb", "native_falkordb"):
        _require_port_live(_HOST, 6379, "FalkorDB")
        if kind == "native_falkordb":
            uri = f"falkordb://{_HOST}:6379/zz_tx733_graph"
            client = NativeClient(uri)
            return _TargetHandle(spec, client)
        from falkordb import FalkorDB

        fdb = FalkorDB(host=_HOST, port=6379)
        bridge = (
            AsyncFalkorDBBridge(fdb, graph_name="zz_tx733_graph")
            if is_async
            else FalkorDBBridge(fdb, graph_name="zz_tx733_graph")
        )
        return _TargetHandle(spec, bridge, raw_handle=fdb)

    raise ValueError(f"Unknown live target: {kind}")


LIVE_SPECS: tuple[_TargetSpec, ...] = (
    _TargetSpec("live_neo4j_bridge_sync", "live_neo4j_bridge", is_async=False, is_live=True),
    _TargetSpec("live_neo4j_bridge_async", "live_neo4j_bridge", is_async=True, is_live=True),
    _TargetSpec(
        "live_neo4j_native_sync", "live_neo4j_native", is_async=False, is_live=True, is_native=True
    ),
    _TargetSpec(
        "live_neo4j_native_async", "live_neo4j_native", is_async=True, is_live=True, is_native=True
    ),
    _TargetSpec("live_memgraph_bridge_sync", "live_memgraph_bridge", is_async=False, is_live=True),
    _TargetSpec("live_memgraph_bridge_async", "live_memgraph_bridge", is_async=True, is_live=True),
    _TargetSpec(
        "live_memgraph_native_sync",
        "live_memgraph_native",
        is_async=False,
        is_live=True,
        is_native=True,
    ),
    _TargetSpec(
        "live_memgraph_native_async",
        "live_memgraph_native",
        is_async=True,
        is_live=True,
        is_native=True,
    ),
    _TargetSpec("live_pg19_bridge_sync", "live_pg19_bridge", is_async=False, is_live=True),
    _TargetSpec("live_pg19_bridge_async", "live_pg19_bridge", is_async=True, is_live=True),
    _TargetSpec(
        "live_pg19_native_sync", "live_pg19_native", is_async=False, is_live=True, is_native=True
    ),
    _TargetSpec(
        "live_pg19_native_async", "live_pg19_native", is_async=True, is_live=True, is_native=True
    ),
    _TargetSpec("live_age_bridge_sync", "live_age_bridge", is_async=False, is_live=True),
    _TargetSpec("live_age_bridge_async", "live_age_bridge", is_async=True, is_live=True),
    _TargetSpec(
        "live_age_native_sync", "live_age_native", is_async=False, is_live=True, is_native=True
    ),
    _TargetSpec(
        "live_age_native_async", "live_age_native", is_async=True, is_live=True, is_native=True
    ),
    _TargetSpec("live_falkordb_bridge_sync", "falkordb", is_async=False, is_live=True),
    _TargetSpec("live_falkordb_bridge_async", "falkordb", is_async=True, is_live=True),
    _TargetSpec(
        "live_falkordb_native_sync", "native_falkordb", is_async=False, is_live=True, is_native=True
    ),
    _TargetSpec(
        "live_falkordb_native_async", "native_falkordb", is_async=True, is_live=True, is_native=True
    ),
)


def collect_matrix(*, include_live: bool = False) -> dict[str, dict[str, Any]]:
    """Runs the full conformance matrix and returns ``{target_name: {scenario: result}}``."""
    matrix: dict[str, dict[str, Any]] = {}
    specs = list(OFFLINE_SPECS) + (list(LIVE_SPECS) if include_live else [])

    async def _run_all() -> None:
        for spec in specs:
            builder = _build_live_handle if spec.is_live else _build_offline_handle
            target_results: dict[str, Any] = {}
            for scenario in SCENARIOS:
                try:
                    target_results[scenario] = await _run_scenario(spec, scenario, builder)
                except BaseException as exc:
                    target_results[scenario] = {"harness_error": _exc_info(exc)}
            matrix[spec.name] = target_results

    asyncio.run(_run_all())
    return matrix


# ---------------------------------------------------------------------------
# Pytest conformance tests (offline + live)
# ---------------------------------------------------------------------------


def _assert_scenario_conformance(spec: _TargetSpec, scenario: str, res: dict[str, Any]) -> None:
    """Asserts the unified transaction lifecycle contract for each cell."""
    assert "harness_error" not in res, res
    if spec.kind in ("falkordb", "native_falkordb"):
        if scenario == "begin_lifecycle":
            assert res["ok"] is False
            if spec.is_native:
                assert res["error"]["type"] == "VoyagerTransactionError"
                assert res["error"]["code"] == "TRANSACTION_ERROR"
            else:
                assert res["error"]["type"] == "RuntimeError"
        return

    expects_sp = spec.kind in (
        "mock",
        "postgres",
        "age",
        "live_pg19_bridge",
        "live_pg19_native",
        "live_age_bridge",
        "live_age_native",
    )

    if scenario == "begin_lifecycle":
        assert res["after_begin"] == {
            "state": "ACTIVE",
            "is_active": True,
            "supports_savepoints": expects_sp,
        }
        assert res["after_execute"] == {
            "state": "ACTIVE",
            "is_active": True,
            "supports_savepoints": expects_sp,
        }
        assert res["after_commit"] == {
            "state": "COMMITTED",
            "is_active": False,
            "supports_savepoints": expects_sp,
        }
        assert res["after_rollback"] == {
            "state": "ROLLED_BACK",
            "is_active": False,
            "supports_savepoints": expects_sp,
        }
    elif scenario == "methods_when_active":
        assert res["execute"]["ok"] is True
        assert res["execute_to_arrow"]["ok"] is True
        if not res["execute_to_polars"].get("na"):
            assert res["execute_to_polars"]["ok"] is True
        if not res["stream"].get("na"):
            assert res["stream"]["ok"] is True
        if not res["execute_bulk"].get("na"):
            assert res["execute_bulk"]["ok"] is True
        assert res["end_state"]["state"] == "ROLLED_BACK"
    elif scenario == "failing_statement_and_failed_state":
        assert res["fail_exec"]["ok"] is False
        assert res["after_fail"]["state"] == "FAILED"
        assert res["after_fail"]["is_active"] is False
        for key in (
            "while_failed_execute",
            "while_failed_arrow",
            "while_failed_polars",
            "while_failed_stream",
            "while_failed_bulk",
            "while_failed_commit",
        ):
            val = res[key]
            if not val.get("na"):
                assert val["ok"] is False
                assert val["error"]["type"] == "VoyagerTransactionError"
                assert val["error"]["code"] == "TRANSACTION_ERROR"
        assert res["rollback"]["ok"] is True
        assert res["after_rollback"]["state"] == "ROLLED_BACK"
        assert res["usable_after"]["ok"] is True
    elif scenario in ("methods_when_committed", "methods_when_rolled_back"):
        expected_state = "COMMITTED" if scenario == "methods_when_committed" else "ROLLED_BACK"
        assert res["initial"]["state"] == expected_state
        for key in (
            "execute",
            "execute_to_arrow",
            "execute_to_polars",
            "stream",
            "execute_bulk",
            "commit",
            "rollback",
        ):
            val = res[key]
            if not val.get("na"):
                assert val["ok"] is False
                assert val["error"]["type"] == "VoyagerTransactionError"
                assert val["error"]["code"] == "TRANSACTION_ERROR"
        assert res["end_state"]["state"] == expected_state
    elif scenario == "option_validation_errors":
        if spec.kind != "mock":
            assert res["validation_refusal"]["ok"] is False
        if not spec.is_native:
            assert res["state_after_validation_error"]["state"] == "ACTIVE"
            assert res["subsequent_execute"]["ok"] is True
    elif scenario == "read_only_refusal":
        if res.get("na"):
            return
        assert res["refusal"]["ok"] is False
        assert res["refusal"]["error"]["code"] == "READ_ONLY_VIOLATION"
        assert res["rollback"]["ok"] is True
        assert res["state_after_ro_refusal"]["state"] == "FAILED"
    elif scenario == "open_stream_guards":
        if res.get("na"):
            return
        for key in (
            "while_open_execute",
            "while_open_arrow",
            "while_open_polars",
            "while_open_stream",
            "while_open_bulk",
            "while_open_commit",
            "while_open_savepoint",
        ):
            val = res[key]
            if not val.get("na"):
                assert val["ok"] is False
                assert val["error"]["type"] == "VoyagerTransactionError"
                assert val["error"]["code"] == "TRANSACTION_ERROR"
        assert res["after_close_execute"]["ok"] is True
        assert res["after_close_commit"]["ok"] is True
        assert res["rollback_with_open_stream"]["ok"] is True
        if not spec.is_native:
            assert res["stream_closed_on_rollback"] is True
        assert res["after_stream_rollback_state"]["state"] == "ROLLED_BACK"
        assert res["usable_after"]["ok"] is True
    elif scenario == "savepoints":
        if not expects_sp:
            for key in ("savepoint", "rollback_to", "release"):
                assert res[key]["ok"] is False
                assert res[key]["error"]["type"] == "VoyagerTransactionError"
                assert res[key]["error"]["code"] == "TRANSACTION_ERROR"
            assert res["after"]["state"] == "ACTIVE"
            return
        assert res["rollback_to_sp1"]["ok"] is True
        assert res["after_rollback_to_sp1"]["state"] == "ACTIVE"
        assert res["release_discarded_sp2"]["ok"] is False
        assert res["release_outer"]["ok"] is True
        assert res["release_inner_after_outer"]["ok"] is False
        assert res["duplicate_name"]["ok"] is True
        assert res["release_shadowed"]["ok"] is True
        assert res["release_outer_dup"]["ok"] is True
        assert res["invalid_name"]["ok"] is False
        assert res["missing_rollback_to"]["ok"] is False
        assert res["fail_inside_sp"]["ok"] is False
        assert res["state_before_sp_recover"]["state"] == "FAILED"
        assert res["recover_from_failed"]["ok"] is True
        assert res["state_after_sp_recover"]["state"] == "ACTIVE"
        assert res["exec_after_recover"]["ok"] is True
        assert res["commit_after_recover"]["ok"] is True
        if not res["failing_sp_sql"].get("na"):
            assert res["failing_sp_sql"]["ok"] is False
            assert res["state_after_failing_sp_sql"]["state"] == "FAILED"
    elif scenario == "commit_failure":
        if res.get("na"):
            return
        assert res["commit_error"]["ok"] is False
        assert res["after_commit_failure"]["state"] == "FAILED"
        assert res["after_commit_failure"]["is_active"] is False
        assert res["usable_after"]["ok"] is True
    elif scenario == "rollback_failure":
        if res.get("na"):
            return
        assert res["rollback_error"]["ok"] is False
        assert res["after_rollback_failure"]["state"] == "FAILED"
        assert res["after_rollback_failure"]["is_active"] is False
        assert res["usable_after"]["ok"] is True
    elif scenario == "context_manager":
        if spec.is_native:
            return
        assert res["supported"] is True
        assert res["clean_state"]["state"] == "COMMITTED"
        assert res["exception_exit"]["ok"] is True
        assert res["exception_state"]["state"] == "ROLLED_BACK"
        assert res["failed_clean_exit"]["ok"] is False
        assert res["failed_clean_exit"]["error"]["type"] == "VoyagerTransactionError"
        assert res["failed_clean_exit"]["error"]["code"] == "TRANSACTION_ERROR"
        assert res["failed_clean_state"]["state"] == "ROLLED_BACK"
        assert res["already_committed_exit"]["ok"] is True
    elif scenario == "connection_dropped":
        if res.get("na"):
            return
        if spec.kind not in ("duckdb", "relate"):
            assert res["after_drop_snapshot"]["is_active"] is False
        assert res["execute"]["ok"] is False
        assert res["commit"]["ok"] is False
        assert res["commit"]["error"]["code"] == "TRANSACTION_ERROR"
    elif scenario == "async_cancellation":
        if res.get("na"):
            return
        for phase in ("execute", "stream", "commit", "rollback"):
            phase_res = res[phase]
            if phase_res.get("na"):
                continue
            assert phase_res["cancelled"] is True
            assert phase_res["after_cancel"]["state"] == "FAILED"
            assert phase_res["after_cancel"]["is_active"] is False
            if not phase_res["rollback_after"].get("na"):
                assert phase_res["rollback_after"]["ok"] is True


@pytest.mark.parametrize("spec", OFFLINE_SPECS, ids=lambda s: s.name)
@pytest.mark.parametrize("scenario", SCENARIOS)
def test_offline_bridge_transaction_conformance(spec: _TargetSpec, scenario: str) -> None:
    """Runs each conformance scenario against offline embedded and scripted bridges."""
    res = asyncio.run(_run_scenario(spec, scenario, _build_offline_handle))
    _assert_scenario_conformance(spec, scenario, res)


@pytest.mark.live
@pytest.mark.parametrize("spec", LIVE_SPECS, ids=lambda s: s.name)
@pytest.mark.parametrize("scenario", SCENARIOS)
def test_live_bridge_transaction_conformance(spec: _TargetSpec, scenario: str) -> None:
    """Runs the same conformance scenarios against live server databases and native backend."""
    res = asyncio.run(_run_scenario(spec, scenario, _build_live_handle))
    _assert_scenario_conformance(spec, scenario, res)


# ---------------------------------------------------------------------------
# Targeted lifecycle cases that need exact interleaving
# ---------------------------------------------------------------------------


def test_cancel_during_stream_close_in_rollback_fails_closed() -> None:
    """A rollback cancelled while closing its stream never leaves ACTIVE."""

    async def _main() -> None:
        driver = _FakeBoltDriver(is_async=True)
        bridge = AsyncNeo4jBoltBridge(driver)
        tx = await bridge.begin_transaction()
        closing = asyncio.Event()

        class _SlowStream:
            async def close(self) -> None:
                closing.set()
                await asyncio.sleep(30)

        tx._track_open_stream(_SlowStream())
        task = asyncio.create_task(tx.rollback())
        await closing.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert tx.state == "FAILED"
        with pytest.raises(VoyagerTransactionError):
            await tx.commit()

    asyncio.run(_main())


def test_async_context_exit_does_not_swallow_cancellation() -> None:
    """Cancelling the rollback run by ``__aexit__`` propagates the cancellation."""

    async def _main() -> None:
        bridge = AsyncNeo4jBoltBridge(_FakeBoltDriver(is_async=True))
        tx = await bridge.begin_transaction()
        started = asyncio.Event()

        async def _slow_rollback() -> None:
            started.set()
            await asyncio.sleep(30)

        tx._tx.rollback = _slow_rollback

        async def _body() -> None:
            async with tx:
                raise ValueError("body")

        task = asyncio.create_task(_body())
        await started.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert tx.state == "FAILED"

    asyncio.run(_main())


def test_clean_exit_with_open_stream_rolls_back() -> None:
    """A commit refused on clean exit does not leave the transaction open."""
    bridge = MockBridge()
    bridge.queue_result([{"id": 1}])
    tx = bridge.begin_transaction()
    with pytest.raises(VoyagerTransactionError, match="active stream"), tx:
        stream = tx.stream("MATCH (n) RETURN n")
    assert stream.is_closed
    assert tx.state == "ROLLED_BACK"

    async def _main() -> None:
        async_bridge = AsyncMockBridge()
        async_bridge.queue_result([{"id": 1}])
        atx = await async_bridge.begin_transaction()
        with pytest.raises(VoyagerTransactionError, match="active stream"):
            async with atx:
                await atx.stream("MATCH (n) RETURN n")
        assert atx.state == "ROLLED_BACK"

    asyncio.run(_main())


def test_cancelled_commit_keeps_outcome_reported_by_driver() -> None:
    """A rollback issued after a cancelled, still running commit waits for it."""

    async def _main() -> None:
        conn = _FakePsycopgConnection()
        tx = await AsyncPostgresBridge(conn).begin_transaction()
        started = threading.Event()
        release = threading.Event()
        commit_driver = tx._sync._commit_driver

        def _slow_commit() -> None:
            started.set()
            release.wait(5.0)
            commit_driver()

        tx._sync._commit_driver = _slow_commit
        task = asyncio.create_task(tx.commit())
        await asyncio.to_thread(started.wait, 5.0)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert tx.state == "FAILED"
        rollback = asyncio.create_task(tx.rollback())
        await asyncio.sleep(0.05)
        assert not rollback.done()
        release.set()
        with pytest.raises(VoyagerTransactionError, match="Cannot rollback"):
            await rollback
        assert tx.state == "COMMITTED"

    asyncio.run(_main())


@pytest.mark.parametrize("bridge_cls", [DuckDbBridge, RelateBridge], ids=["duckdb", "relate"])
def test_mock_connection_is_not_reported_closed(bridge_cls: Any) -> None:
    """A truthy non-boolean ``closed`` attribute does not mark a connection dead."""
    con = MagicMock()
    con.autocommit = True
    assert bridge_cls(con).begin_transaction().is_active


@pytest.mark.skipif(relate is None, reason="relate not installed")
def test_cancelled_relate_commit_discards_pending_work() -> None:
    """A commit cancelled before it runs leaves no open driver transaction."""

    async def _main() -> None:
        con = relate.connect(":memory:")
        bridge = AsyncRelateBridge(con)
        tx = await bridge.begin_transaction()
        await tx.execute("CREATE (:ZzTx733Item {id: 1})")
        task = asyncio.create_task(tx.commit())
        await asyncio.sleep(0)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert tx.state == "FAILED"
        assert con.autocommit is True
        await tx.rollback()
        assert tx.state == "ROLLED_BACK"
        assert await bridge.execute("MATCH (n:ZzTx733Item) RETURN n.id AS id") == []

    asyncio.run(_main())


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description="Dump bridge transaction conformance matrix.")
    parser.add_argument("--dump", required=True, help="Output JSON path")
    parser.add_argument("--live", action="store_true", help="Include live targets")
    args = parser.parse_args()
    data = collect_matrix(include_live=args.live)
    out_path = Path(args.dump)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"Wrote {len(data)} targets x {len(SCENARIOS)} scenarios to {out_path}")
