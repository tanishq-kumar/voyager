"""Live checks that lone surrogates raise INVALID_INPUT on every native backend."""

from __future__ import annotations

import os
import socket
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, VoyagerInputValueError, param

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"

ENGINES: dict[str, tuple[str, str]] = {
    "neo4j": ("cypher", os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687")),
    "memgraph": ("cypher", os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688")),
    "falkordb": ("falkordb", os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379")),
    "age": ("age", os.environ.get("VOYAGER_TEST_AGE_PORT", "5455")),
    "pg19": ("sql_pgq", os.environ.get("VOYAGER_TEST_PG19_PORT", "5456")),
}

psycopg: Any = None
try:
    import psycopg
except ImportError:
    pass


def _require_engine(engine: str) -> int:
    port = int(ENGINES[engine][1])
    message = f"Native backend {engine} is not reachable on {HOST}:{port}"
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return port
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)
        raise AssertionError("unreachable") from None


def _uri(engine: str, port: int, graph: str) -> str:
    if engine == "neo4j":
        return f"bolt://neo4j:{PW}@{HOST}:{port}"
    if engine == "memgraph":
        return f"bolt://{HOST}:{port}"
    if engine == "falkordb":
        return f"falkordb://{HOST}:{port}/{graph}"
    return f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"


def _session(engine: str, graph: str) -> Session:
    port = _require_engine(engine)
    dialect = ENGINES[engine][0]
    kwargs: dict[str, Any] = {"dialect": dialect, "backend": "native", "pool_size": 1}
    if engine == "age":
        kwargs["graph_name"] = graph
    return Session(_uri(engine, port, graph), **kwargs)


def _compiled_statement(engine: str, graph: str) -> str:
    dialect = ENGINES[engine][0]
    query = Query().return_(v=param("v"))
    if engine == "age":
        return query.compile(dialect, graph_name=graph).statement
    return query.compile(dialect).statement


def _pg_connect(engine: str) -> Any:
    if psycopg is None:
        pytest.skip("psycopg is not installed")
    port = int(ENGINES[engine][1])
    return psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        autocommit=True,
    )


def _setup_age_graph(graph: str) -> None:
    conn = _pg_connect("age")
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
            cur.execute(f"SELECT ag_catalog.create_graph('{graph}')")
    finally:
        conn.close()


def _drop_age_graph(graph: str) -> None:
    try:
        conn = _pg_connect("age")
    except Exception:
        return
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
            cur.execute(f"SELECT ag_catalog.drop_graph('{graph}', true)")
    except Exception:
        pass
    finally:
        conn.close()


def _delete_falkordb_graph(graph: str) -> None:
    try:
        import falkordb

        falkordb.FalkorDB(host=HOST, port=int(ENGINES["falkordb"][1])).select_graph(graph).delete()
    except Exception:
        pass


SURROGATE_CASES: list[tuple[dict[str, Any], str]] = [
    ({"v": "\ud800"}, "Parameter string"),
    ({"v": {"nested": "\udfff"}}, "Parameter string"),
    ({"\ud800": 1}, "Parameter key"),
    ({"v": {"nested-\ud800": 2}}, "Parameter key"),
]


@pytest.mark.parametrize("engine", list(ENGINES))
def test_live_native_lone_surrogate_and_non_bmp_on_compiled_query(engine: str) -> None:
    graph = (
        f"zz_surrogate_{engine}_{uuid.uuid4().hex[:8]}"
        if engine in ("falkordb", "age")
        else "voyager_graph"
    )
    _require_engine(engine)
    session: Session | None = None
    try:
        if engine == "age":
            _setup_age_graph(graph)
        statement = _compiled_statement(engine, graph)
        session = _session(engine, graph)
        for params, expected_what in SURROGATE_CASES:
            with pytest.raises(VoyagerInputValueError) as exc_info:
                session.execute(statement, params)
            exc = exc_info.value
            message = str(exc)
            assert getattr(exc, "code", None) == "INVALID_INPUT"
            assert "surrogate" in message.lower()
            assert expected_what in message
        row = session.execute(statement, {"v": "\U0001f600"}).first()
        assert row == {"v": "\U0001f600"}
    finally:
        if session is not None:
            session.close()
        if engine == "age":
            _drop_age_graph(graph)
        elif engine == "falkordb":
            _delete_falkordb_graph(graph)


@pytest.mark.parametrize(
    ("statement", "params", "expected_what"),
    [
        ("SELECT $v AS v", {"v": "\ud800"}, "Parameter string"),
        ("SELECT $v AS v", {"v": {"nested": "\udfff"}}, "Parameter string"),
        ("SELECT 1 AS v", {"\ud800": 1}, "Parameter key"),
        ("SELECT $v AS v", {"v": {"nested-\ud800": 2}}, "Parameter key"),
    ],
)
def test_live_native_pg_raw_lone_surrogate_parameters_raise_invalid_input(
    statement: str, params: dict, expected_what: str
) -> None:
    """Raw-SQL driver probe for the PostgreSQL native parameter path."""
    port = _require_engine("pg19")
    uri = _uri("pg19", port, "voyager_graph")
    session = Session(uri, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with pytest.raises(VoyagerInputValueError) as exc_info:
            session.execute(statement, params)
    finally:
        session.close()
    exc = exc_info.value
    message = str(exc)
    assert getattr(exc, "code", None) == "INVALID_INPUT"
    assert "surrogate" in message.lower()
    assert expected_what in message
