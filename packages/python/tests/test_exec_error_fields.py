"""Database error statement, hint and position fields for `voyager exec`."""

from __future__ import annotations

import os
import socket
from collections.abc import Callable

import pytest
from conftest import get_test_host
from voyager_ogm import Session
from voyager_ogm.errors import VoyagerError, wrap_driver_error

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
FALKOR_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(port: int, label: str) -> None:
    if not _port_open(port):
        pytest.skip(f"{label} is not reachable on {HOST}:{port}")


def _assert_error_fields(uri: str, statement: str) -> None:
    session = Session(uri, backend="native")
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(statement)
    finally:
        session.close()
    error = exc_info.value
    assert error.statement == statement
    assert error.position is not None, error
    assert "line" in error.position and "column" in error.position, error.position
    assert error.hint is None or isinstance(error.hint, str)
    if error.position["line"] is not None and error.position["column"] is not None:
        assert error.position["line"] >= 1
        assert error.position["column"] >= 1


def test_bridge_transaction_passes_statement_to_error_boundary() -> None:
    from voyager_ogm.transaction import Transaction

    class FakeSession:
        def __init__(self) -> None:
            self._bridge = None
            self.seen_statement: str | None = None

        def _call_wrapped_fallback(
            self, _driver: object, fn: Callable[[], int], *, statement=None
        ) -> int:
            self.seen_statement = statement
            return fn()

    session = FakeSession()
    transaction = object.__new__(Transaction)
    transaction._session = session
    transaction._driver_tx = object()
    assert transaction._call_bridge_tx(lambda: 1, statement="MATCH (n) RETURN n") == 1
    assert session.seen_statement == "MATCH (n) RETURN n"


def test_wrap_driver_error_extracts_psycopg_diagnostic_fields() -> None:
    class Diagnostic:
        statement_position = "8"
        message_hint = "Use a valid expression"

    class PsycopgError(Exception):
        diag = Diagnostic()

    statement = "SELECT 1"
    error = wrap_driver_error(
        PsycopgError('syntax error at or near "1"'),
        code="EXECUTION_ERROR",
        engine="postgres",
        backend="bridge",
        statement=statement,
    )
    assert error.statement == statement
    assert error.hint == "Use a valid expression"
    assert error.position == {"offset": 7, "line": 1, "column": 8}


@pytest.mark.live
def test_live_psycopg_diagnostic_fields() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    statement = "SELECT 1 +"
    connection = psycopg.connect(
        host=HOST,
        port=PG19_PORT,
        user="postgres",
        password="voyagerpass123",
        dbname="voyager_graph",
        autocommit=True,
    )
    try:
        with pytest.raises(Exception) as exc_info:
            connection.execute(statement)
    finally:
        connection.close()
    error = wrap_driver_error(
        exc_info.value,
        code="EXECUTION_ERROR",
        engine="postgres",
        backend="bridge",
        statement=statement,
    )
    assert error.statement == statement
    assert error.position is not None, error
    assert error.position["offset"] is not None, error.position
    assert error.position["line"] == 1, error.position
    assert error.position["column"] >= 1, error.position


def test_wrap_driver_error_redacts_message_and_hint() -> None:
    class Diagnostic:
        message_hint = "retry with bolt://user:supersecret@host"

    class PsycopgError(Exception):
        diag = Diagnostic()

    error = wrap_driver_error(
        PsycopgError(
            "connection to bolt://user:supersecret@host failed; hint: bolt://user:supersecret@host"
        ),
        code="EXECUTION_ERROR",
        engine="postgres",
        backend="bridge",
        statement="RETURN 'bolt://user:supersecret@host'",
    )
    assert "supersecret" not in str(error)
    assert "supersecret" not in (error.hint or "")
    assert "***" in (error.hint or "")
    assert "supersecret" not in (error.statement or "")


@pytest.mark.live
def test_live_postgres_constraint_error_fields() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    session = Session(
        f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph",
        backend="native",
    )
    table = "zz_exec494_py_unique"
    statement = f"INSERT INTO {table} VALUES (2, 'zz_exec494@example.com')"
    try:
        session.execute(f"DROP TABLE IF EXISTS {table}")
        session.execute(f"CREATE TABLE {table} (id int primary key, email text unique not null)")
        session.execute(f"INSERT INTO {table} VALUES (1, 'zz_exec494@example.com')")
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(statement)
        error = exc_info.value
        assert error.code == "UNIQUE_VIOLATION", error
        assert error.statement == statement, error
        assert error.position is None, error.position
    finally:
        session.execute(f"DROP TABLE IF EXISTS {table}")
        session.close()


@pytest.mark.live
def test_live_neo4j_syntax_error_fields() -> None:
    _require(NEO4J_PORT, "Neo4j")
    _assert_error_fields(
        f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}",
        "MATCH (n) RETRUN n",
    )


@pytest.mark.live
def test_live_memgraph_syntax_error_fields() -> None:
    _require(MEMGRAPH_PORT, "Memgraph")
    _assert_error_fields(
        f"bolt://{HOST}:{MEMGRAPH_PORT}",
        "MATCH (n) RETRUN n",
    )


@pytest.mark.live
def test_live_falkordb_syntax_error_fields() -> None:
    _require(FALKOR_PORT, "FalkorDB")
    graph = f"zz_exec494_py_errors_{os.getpid()}"
    try:
        _assert_error_fields(
            f"falkordb://{HOST}:{FALKOR_PORT}?graph={graph}",
            "MATCH (n) RETRUN n",
        )
    finally:
        try:
            import redis

            client = redis.Redis(host=HOST, port=FALKOR_PORT)
            client.execute_command("GRAPH.DELETE", graph)
            client.close()
        except Exception:
            pass


@pytest.mark.live
def test_live_age_syntax_error_fields() -> None:
    _require(AGE_PORT, "Apache AGE")
    _assert_error_fields(
        f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph",
        "SELECT 1 +",
    )


@pytest.mark.live
def test_live_pg19_syntax_error_fields() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    _assert_error_fields(
        f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph",
        "SELECT 1 +",
    )
