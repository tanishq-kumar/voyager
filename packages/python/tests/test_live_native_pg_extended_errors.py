"""Live PostgreSQL checks for structured diagnostics on extended-query errors."""

from __future__ import annotations

import os
import socket

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, VoyagerError, fn, param

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PORT}/voyager_graph"


def _require_postgres() -> None:
    message = f"PostgreSQL is not reachable on {HOST}:{PORT}"
    try:
        with socket.create_connection((HOST, PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def test_live_native_pg_extended_error_keeps_diagnostics() -> None:
    """Raw-SQL driver probe: extended-query errors keep SQLSTATE and match simple-query codes."""
    _require_postgres()
    extended_query = "SELECT missing_column + $v AS v"
    simple_query = "SELECT missing_column + 1 AS v"
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with pytest.raises(VoyagerError) as extended_info:
            session.execute(extended_query, {"v": 1})
        with pytest.raises(VoyagerError) as simple_info:
            session.execute(simple_query, {})
    finally:
        session.close()
    extended = extended_info.value
    simple = simple_info.value
    message = str(extended)
    assert getattr(extended, "code", None) == "UNKNOWN_PROPERTY"
    assert extended.code == simple.code
    assert "Protocol error" not in message
    assert "SQLSTATE 42703" in message
    assert getattr(extended, "statement", None) == extended_query
    assert getattr(extended, "position", None) is not None
    assert extended.position["offset"] == extended_query.index("missing_column")
    assert extended.position["line"] == 1
    assert extended.position["column"] == extended.position["offset"] + 1
    context = getattr(extended, "context", {}) or {}
    assert context.get("native_code") == "42703"
    assert context.get("native_code") == (getattr(simple, "context", {}) or {}).get("native_code")


def test_live_native_pg_extended_error_remaps_position_after_long_parameter() -> None:
    """Raw-SQL driver probe: positions account for `$long_name` -> `$1` rewriting."""
    _require_postgres()
    query = "SELECT $a_very_long_parameter_name::int + $other_parameter_name::text AS v"
    params = {"a_very_long_parameter_name": 1, "other_parameter_name": "x"}
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(query, params)
    finally:
        session.close()
    exc = exc_info.value
    message = str(exc)
    assert (getattr(exc, "context", {}) or {}).get("native_code") == "42883"
    assert getattr(exc, "statement", None) == query
    assert "Detail:" in message
    assert "No operator" in message
    assert getattr(exc, "hint", None) == "You might need to add explicit type casts."
    position = getattr(exc, "position", None)
    assert position is not None
    expected_offset = query.index("+")
    assert position["offset"] == expected_offset
    assert position["line"] == 1
    assert position["column"] == expected_offset + 1


def test_live_native_pg_compiled_extended_error_keeps_diagnostics() -> None:
    """A Voyager-compiled SQL/PGQ query reaches the extended protocol error path."""
    _require_postgres()
    compiled = Query().return_(v=fn.call("voyager_missing_func", param("v"))).compile("sql_pgq")
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(compiled, {"v": 1})
    finally:
        session.close()
    exc = exc_info.value
    assert getattr(exc, "statement", None) == compiled.statement
    assert "Protocol error" not in str(exc)
    assert (getattr(exc, "context", {}) or {}).get("native_code") == "42883"
    assert "SQLSTATE 42883" in str(exc)
    position = getattr(exc, "position", None)
    assert position is not None
    assert position["offset"] == compiled.statement.index("voyager_missing_func")


def test_live_native_pg_compiled_extended_error_remaps_several_placeholders() -> None:
    """Voyager-compiled SQL with several parameters maps the error position back exactly."""
    _require_postgres()
    compiled = (
        Query()
        .return_(
            first=param("first_parameter_name"),
            second=param("second_parameter_name"),
            missing=fn.call("voyager_missing_func", param("third_parameter_name")),
        )
        .compile("sql_pgq")
    )
    assert compiled.statement.count("$") >= 3
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(
                compiled,
                {
                    "first_parameter_name": 1,
                    "second_parameter_name": 2,
                    "third_parameter_name": 3,
                },
            )
    finally:
        session.close()
    exc = exc_info.value
    assert getattr(exc, "statement", None) == compiled.statement
    assert (getattr(exc, "context", {}) or {}).get("native_code") == "42883"
    expected_offset = compiled.statement.index("voyager_missing_func")
    position = getattr(exc, "position", None)
    assert position is not None
    assert position["offset"] == expected_offset
    prefix = compiled.statement[:expected_offset]
    expected_line = prefix.count("\n") + 1
    expected_column = len(prefix.rsplit("\n", 1)[-1]) + 1
    assert position["line"] == expected_line
    assert position["column"] == expected_column
