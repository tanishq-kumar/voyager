"""Read-only bridge statements must use psycopg 3's extended query protocol.

psycopg 3 sends ``execute(query)`` without parameters through the simple query
protocol, which runs every ``;``-separated statement. In a read-only scope that
lets ``COMMIT; INSERT ...`` end the transaction before writing. The bridge forces
``prepare=True`` (Parse/Bind/Execute) instead, and this module keeps that
decision covered for the sync and async bridge paths.
"""

from __future__ import annotations

from contextlib import contextmanager
from typing import Any

import pytest
from voyager_ogm import AsyncPostgresBridge, PostgresBridge, ReadOnlyViolation, VoyagerError
from voyager_ogm.bridges.postgres import (
    _pg_has_multiple_statements,
    _pg_standard_conforming_strings,
)

_CONTROL_STATEMENTS = {
    "BEGIN TRANSACTION READ ONLY",
    "COMMIT",
    "ROLLBACK",
    "SELECT 1 FROM pg_extension WHERE extname = 'age'",
    "SELECT oid FROM pg_catalog.pg_type "
    "WHERE typname = 'agtype' AND typnamespace = 'ag_catalog'::regnamespace",
}


class _FakeInfo:
    """Minimal psycopg ``Connection.info`` stand-in."""

    def __init__(self, standard_conforming_strings: str | None = None) -> None:
        self.transaction_status = "IDLE"
        self.standard_conforming_strings = standard_conforming_strings

    def parameter_status(self, name: str) -> str | None:
        if name == "standard_conforming_strings":
            return self.standard_conforming_strings
        return None


class _FakeCursor:
    """Records every statement the bridge executes."""

    def __init__(self, conn: _FakeConn) -> None:
        self._conn = conn
        self.description: list[tuple[str]] | None = None
        self._rows: list[tuple[Any, ...]] = []

    def __enter__(self) -> _FakeCursor:
        return self

    def __exit__(self, *args: Any) -> bool:
        return False

    def execute(self, stmt: str, params: Any = None, **kwargs: Any) -> None:
        self._conn.executed.append((stmt, params, kwargs))
        if stmt.startswith("BEGIN"):
            self._conn.info.transaction_status = "INTRANS"
        elif stmt in ("COMMIT", "ROLLBACK"):
            self._conn.info.transaction_status = "IDLE"
        self.description = [("n",)]
        self._rows = [(1,)]

    def fetchall(self) -> list[tuple[Any, ...]]:
        return self._rows

    def fetchone(self) -> tuple[Any, ...] | None:
        return self._rows[0] if self._rows else None


class _FakeConn:
    """Minimal psycopg 3 connection stand-in without any network I/O."""

    def __init__(self, *, prepare_threshold: int | None = 5, psycopg3: bool = True) -> None:
        self.executed: list[tuple[str, Any, dict[str, Any]]] = []
        self.prepare_threshold = prepare_threshold
        self.autocommit = True
        self.info = _FakeInfo()
        self._voyager_age_initialized = True
        self.pipeline_calls = 0
        if psycopg3:
            self.pgconn = object()

    def cursor(self, name: str | None = None) -> _FakeCursor:
        return _FakeCursor(self)

    @contextmanager
    def pipeline(self) -> Any:
        self.pipeline_calls += 1
        yield


def _user_calls(conn: _FakeConn) -> list[tuple[str, Any, dict[str, Any]]]:
    return [call for call in conn.executed if call[0] not in _CONTROL_STATEMENTS]


def _only_user_call(conn: _FakeConn) -> tuple[str, Any, dict[str, Any]]:
    calls = _user_calls(conn)
    assert len(calls) == 1, calls
    return calls[0]


def test_parameterless_read_only_execute_uses_extended_protocol() -> None:
    """``prepare=True`` makes psycopg send Parse/Bind/Execute, not a simple query."""
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    bridge.execute("SELECT 1 AS n")

    stmt, params, kwargs = _only_user_call(conn)
    assert stmt == "SELECT 1 AS n"
    assert params is None
    assert kwargs == {"prepare": True}


def test_parameterized_read_only_execute_also_uses_extended_protocol() -> None:
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    bridge.execute("SELECT $p0 AS n", {"p0": 7})

    stmt, params, kwargs = _only_user_call(conn)
    assert stmt == "SELECT %s AS n"
    assert params == [7]
    assert kwargs == {"prepare": True}


@pytest.mark.parametrize(
    "method",
    ["execute", "execute_to_arrow", "execute_to_polars", "stream"],
)
def test_read_only_paths_use_extended_protocol(method: str) -> None:
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    getattr(bridge, method)("SELECT 1 AS n")

    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {"prepare": True}


def test_read_only_transaction_execute_uses_extended_protocol() -> None:
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    tx = bridge.begin_transaction()
    tx.execute("SELECT 1 AS n")
    tx.rollback()

    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {"prepare": True}


def test_non_read_only_execute_keeps_plain_cursor_call() -> None:
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=False)

    bridge.execute("SELECT 1 AS n")

    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {}


def test_async_read_only_execute_uses_extended_protocol() -> None:
    import asyncio

    conn = _FakeConn()
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq", read_only=True)

    asyncio.run(bridge.execute("SELECT 1 AS n"))

    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {"prepare": True}


def test_async_read_only_arrow_polars_and_stream_use_extended_protocol() -> None:
    import asyncio

    conn = _FakeConn()
    bridge = AsyncPostgresBridge(conn, dialect="sql_pgq", read_only=True)

    async def _run() -> None:
        await bridge.execute_to_arrow("SELECT 1 AS n")
        await bridge.execute_to_polars("SELECT 1 AS n")
        await bridge.stream("SELECT 1 AS n")

    asyncio.run(_run())

    calls = _user_calls(conn)
    assert len(calls) == 3
    assert all(call[2] == {"prepare": True} for call in calls)


def test_read_only_with_preparation_disabled_uses_pipeline() -> None:
    """With ``prepare_threshold=None`` psycopg ignores ``prepare``; pipeline does not."""
    conn = _FakeConn(prepare_threshold=None)
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    bridge.execute("SELECT 1 AS n")

    assert conn.pipeline_calls == 1
    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {}


def test_legacy_driver_rejects_multi_statement_text() -> None:
    """psycopg2 has no extended protocol, so the bridge rejects extra statements."""
    conn = _FakeConn(psycopg3=False)
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)

    with pytest.raises(ReadOnlyViolation) as exc_info:
        bridge.execute("COMMIT; INSERT INTO t VALUES (1)")
    assert exc_info.value.code == "READ_ONLY_VIOLATION"
    assert _user_calls(conn) == []

    # A regular parameterless read still works.
    bridge.execute("SELECT 1 AS n")
    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {}


def test_legacy_driver_uses_connection_standard_conforming_strings() -> None:
    """The legacy scanner follows the connection's reported GUC value."""
    conn = _FakeConn(psycopg3=False)
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)
    bypass = r"SELECT '\'; INSERT INTO t VALUES (1); --'"

    with pytest.raises(ReadOnlyViolation):
        bridge.execute(bypass)

    conn.info.standard_conforming_strings = "off"
    bridge.execute(bypass)
    _stmt, _params, kwargs = _only_user_call(conn)
    assert kwargs == {}


class _LegacyParameterStatusConn:
    """psycopg2-style connection exposing ``get_parameter_status``."""

    def __init__(self, value: str | None) -> None:
        self._value = value

    def get_parameter_status(self, name: str) -> str | None:
        if name == "standard_conforming_strings":
            return self._value
        return None


@pytest.mark.parametrize(
    ("reported", "expected"),
    [("on", True), ("off", False), ("OFF", False), (None, True)],
)
def test_standard_conforming_strings_comes_from_parameter_status(
    reported: str | None, expected: bool
) -> None:
    conn = _FakeConn()
    conn.info.standard_conforming_strings = reported
    assert _pg_standard_conforming_strings(conn) is expected
    assert _pg_standard_conforming_strings(_LegacyParameterStatusConn(reported)) is expected


def test_standard_conforming_strings_defaults_to_on_without_parameter_status() -> None:
    assert _pg_standard_conforming_strings(object()) is True


def test_read_only_rejects_caller_connection_without_autocommit() -> None:
    conn = _FakeConn()
    conn.autocommit = False
    with pytest.raises(VoyagerError) as exc_info:
        PostgresBridge(conn, dialect="sql_pgq", read_only=True)
    assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
    assert conn.executed == [], "a rejected connection must not run setup statements"


def test_read_only_rejects_caller_connection_inside_transaction() -> None:
    conn = _FakeConn()
    conn.info.transaction_status = "INTRANS"
    with pytest.raises(VoyagerError) as exc_info:
        PostgresBridge(conn, dialect="sql_pgq", read_only=True)
    assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
    assert conn.executed == []


def test_read_only_execution_rejects_transaction_opened_after_construction() -> None:
    conn = _FakeConn()
    bridge = PostgresBridge(conn, dialect="sql_pgq", read_only=True)
    conn.info.transaction_status = "INTRANS"

    with pytest.raises(VoyagerError) as exc_info:
        bridge.execute("SELECT 1 AS n")
    assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
    assert _user_calls(conn) == []


def test_read_only_setup_runs_inside_a_read_only_transaction() -> None:
    conn = _FakeConn()
    conn._voyager_age_initialized = False
    PostgresBridge(conn, dialect="age", read_only=True)

    statements = [stmt for stmt, _params, _kwargs in conn.executed]
    begin = statements.index("BEGIN TRANSACTION READ ONLY")
    probe = statements.index("SELECT 1 FROM pg_extension WHERE extname = 'age'")
    load = next(i for i, stmt in enumerate(statements) if stmt.startswith("LOAD 'age'"))
    commit = statements.index("COMMIT")
    assert begin < probe < load < commit


@pytest.mark.parametrize(
    ("statement", "expected"),
    [
        ("SELECT 1", False),
        ("SELECT ';' AS s", False),
        ("SELECT $$a; b$$ AS s", False),
        ("SELECT $tag$a; b$tag$ AS s", False),
        ('SELECT "a;b" FROM t', False),
        ("SELECT 1 /* ; */", False),
        ("SELECT 1 -- ;", False),
        ("SELECT 1;", False),
        ("SELECT 1; -- trailing comment", False),
        ("SELECT 1; SELECT 2", True),
        ("COMMIT; INSERT INTO t VALUES (1)", True),
        ("COMMIT; SET default_transaction_read_only = off; INSERT INTO t VALUES (1)", True),
        # Standard-conforming strings: backslash is ordinary outside E'...'.
        (r"SELECT '\'; INSERT INTO t VALUES (1); --'", True),
        (r"SELECT E'\''; INSERT INTO t VALUES (1); --'", True),
        (r"SELECT e'\''; SELECT 2", True),
        (r"SELECT E'\'' AS s", False),
        (r"SELECT '\' AS s", False),
        (r"SELECT somee'\'; INSERT INTO t VALUES (1); --'", True),
        (r"SELECT namee FROM t WHERE name = 'x; y'", False),
        (r"SELECT U&'\0041;0042' AS s", False),
        (r"SELECT U&'\'; INSERT INTO t VALUES (1); --'", True),
        (r'SELECT "a\"; INSERT INTO t VALUES (1); --"', True),
        (r"SELECT $tag$a; b$tag$ AS s", False),
        (r"SELECT $tag$a; b$tag$; SELECT 2", True),
        (r"SELECT 1 /* outer /* inner ; */ still outer ; */", False),
        (r"SELECT 1 /* outer /* inner ; */ still outer */; SELECT 2", True),
        ("SELECT 1;   \n\t-- only comments\n/* and a block */  \n", False),
        # PostgreSQL line comments end at CR as well as LF.
        ("SELECT 1; -- x\rCOMMIT; INSERT INTO t VALUES (1)", True),
        ("SELECT 1; -- x\r\nCOMMIT; INSERT INTO t VALUES (1)", True),
        ("SELECT 1; -- x\r", False),
        ("SELECT 1 -- x\rSELECT 2", False),
    ],
)
def test_multiple_statement_detection(statement: str, expected: bool) -> None:
    assert _pg_has_multiple_statements(statement) is expected


@pytest.mark.parametrize(
    ("statement", "expected"),
    [
        (r"SELECT '\'; INSERT INTO t VALUES (1); --'", False),
        (r"SELECT '\''; INSERT INTO t VALUES (1); --'", True),
        (r"SELECT 'a\';b' AS s", False),
        (r'SELECT "a\"; INSERT INTO t VALUES (1); --"', True),
        (r"SELECT E'\''; INSERT INTO t VALUES (1); --'", True),
    ],
)
def test_multiple_statement_detection_with_standard_conforming_strings_off(
    statement: str, expected: bool
) -> None:
    assert _pg_has_multiple_statements(statement, standard_conforming_strings=False) is expected
