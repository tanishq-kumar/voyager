"""Unit tests for bridge URI parsing, AGE % escaping, and Session dialect defaults (BH-07, BH-12, BH-13, BH-16)."""

from __future__ import annotations

from typing import Any
from unittest.mock import MagicMock

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Session,
    create_bridge,
)
from voyager_ogm.bridges import (
    AsyncDuckDbBridge,
    AsyncNeo4jBoltBridge,
    AsyncPostgresBridge,
    DuckDbBridge,
    Neo4jBoltBridge,
    PostgresBridge,
)


class _Person(Node):
    id: Mapped[int] = Field(primary_key=True)
    name: str
    age: int


class _MockCursor:
    """Mock psycopg cursor recording executed queries and returning a preset row."""

    def __init__(self, fetchone_return: Any = None) -> None:
        self.executed: list[tuple[str, Any]] = []
        self._fetchone_return = fetchone_return
        self.description = [("col",)]

    def __enter__(self) -> _MockCursor:
        return self

    def __exit__(self, *args: Any) -> None:
        pass

    def execute(self, stmt: str, params: Any = None) -> None:
        self.executed.append((stmt, params))

    def fetchone(self) -> Any:
        return self._fetchone_return

    def fetchall(self) -> list[Any]:
        return []


class _MockPgConnection:
    """Mock psycopg connection for offline PostgresBridge tests."""

    __module__ = "psycopg.connection"
    __qualname__ = "Connection"

    def __init__(self, fetchone_return: Any = None) -> None:
        self.cursor_inst = _MockCursor(fetchone_return=fetchone_return)
        self.closed = False
        self._voyager_age_initialized = False

    def cursor(self) -> _MockCursor:
        return self.cursor_inst

    def close(self) -> None:
        self.closed = True


# ---------------------------------------------------------------------------
# BH-07: AGE % escaping in PostgresBridge
# ---------------------------------------------------------------------------


def test_age_modulo_percent_escaped_preserving_placeholder() -> None:
    """Modulo % inside $$ ... $$ is escaped to %% while trailing , %s stays intact."""
    p = _Person.alias("p")
    compiled = Query.match(p).return_(m=(p.age % 10)).compile("age", graph_name="age_graph")

    conn = _MockPgConnection(fetchone_return=(1,))
    bridge = PostgresBridge(conn)
    stmt, params = bridge._format_pgq_statement(compiled.statement, compiled.parameters)

    assert "p.age %% $__v0" in stmt
    assert stmt.endswith('$$, %s) AS ("m" agtype)')
    assert params == ('{"__v0": 10}',)


def test_age_string_literal_percent_and_percent_s_escaped() -> None:
    """Literal % and %s inside $$ ... $$ are escaped without breaking outer , %s."""
    conn = _MockPgConnection(fetchone_return=(1,))
    bridge = PostgresBridge(conn)
    raw = (
        "SELECT * FROM cypher('age_graph', "
        "$$ MATCH (p:_Person) WHERE p.fmt = '%s %d 100%' AND p.id = $__v0 "
        'RETURN p.age % 3 $$, %s) AS ("v" agtype)'
    )
    stmt, params = bridge._format_pgq_statement(raw, {"__v0": 42})

    assert "'%%s %%d 100%%'" in stmt
    assert "p.age %% 3" in stmt
    assert stmt.endswith('$$, %s) AS ("v" agtype)')
    assert params == ('{"__v0": 42}',)


def test_async_postgres_bridge_uses_same_age_percent_escaping() -> None:
    """AsyncPostgresBridge delegates statement formatting with the same AGE % escaping."""
    conn = _MockPgConnection(fetchone_return=(1,))
    async_bridge = AsyncPostgresBridge(conn)
    p = _Person.alias("p")
    compiled = Query.match(p).return_(m=(p.age % 7)).compile("age", graph_name="age_graph")

    stmt, params = async_bridge.sync_bridge._format_pgq_statement(
        compiled.statement, compiled.parameters
    )
    assert "p.age %% $__v0" in stmt
    assert stmt.endswith('$$, %s) AS ("m" agtype)')
    assert params == ('{"__v0": 7}',)


def test_plain_sql_percent_escaping_still_works() -> None:
    """Non-AGE PostgreSQL queries still escape % and rewrite $__v0 -> %s."""
    conn = _MockPgConnection(fetchone_return=None)
    bridge = PostgresBridge(conn)
    stmt, params = bridge._format_pgq_statement(
        "SELECT id FROM t WHERE (age % 2) = $__v0",
        {"__v0": 1},
    )
    assert stmt == "SELECT id FROM t WHERE (age %% 2) = %s"
    assert params == [1]


# ---------------------------------------------------------------------------
# BH-12: Session dialect defaults for age:// and postgresql://
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("uri", "expected_dialect"),
    [
        ("age://postgres:pw@127.0.0.1:5455/voyager_graph", "age"),
        ("age+s://postgres:pw@127.0.0.1:5455/voyager_graph", "age"),
        ("age+ssc://postgres:pw@127.0.0.1:5455/voyager_graph", "age"),
        ("postgresql://postgres:pw@127.0.0.1:5456/voyager_graph", "sql_pgq"),
        ("postgres://postgres:pw@127.0.0.1:5456/voyager_graph", "sql_pgq"),
        ("postgresql+s://postgres:pw@127.0.0.1:5456/voyager_graph", "sql_pgq"),
        ("postgresql+ssc://postgres:pw@127.0.0.1:5456/voyager_graph", "sql_pgq"),
    ],
)
@pytest.mark.parametrize("is_async", [False, True])
def test_create_bridge_records_postgres_and_age_dialect(
    monkeypatch: pytest.MonkeyPatch,
    uri: str,
    expected_dialect: str,
    is_async: bool,
) -> None:
    """create_bridge records 'age' for age*:// and 'sql_pgq' for postgresql*:// (sync & async)."""
    pytest.importorskip("psycopg")
    mock_conn = _MockPgConnection(fetchone_return=(1,))
    monkeypatch.setattr("psycopg.connect", lambda *args, **kwargs: mock_conn)

    bridge = create_bridge(uri, is_async=is_async)
    assert getattr(bridge, "dialect", None) == expected_dialect

    session = AsyncSession(bridge=bridge) if is_async else Session(bridge=bridge)
    assert session.dialect == expected_dialect
    if expected_dialect == "age":
        assert session.graph_name == "age_graph"


@pytest.mark.parametrize("is_async", [False, True])
def test_session_explicit_dialect_wins_over_bridge_dialect(
    monkeypatch: pytest.MonkeyPatch, is_async: bool
) -> None:
    """Explicit dialect= on Session / AsyncSession always overrides the bridge default."""
    pytest.importorskip("psycopg")
    mock_conn = _MockPgConnection(fetchone_return=None)
    monkeypatch.setattr("psycopg.connect", lambda *args, **kwargs: mock_conn)

    age_bridge = create_bridge("age://postgres:pw@127.0.0.1:5455/db", is_async=is_async)
    pg_bridge = create_bridge("postgresql://postgres:pw@127.0.0.1:5456/db", is_async=is_async)

    s_age_override = (
        AsyncSession(bridge=age_bridge, dialect="cypher")
        if is_async
        else Session(bridge=age_bridge, dialect="cypher")
    )
    assert s_age_override.dialect == "cypher"

    s_pg_override = (
        AsyncSession(bridge=pg_bridge, dialect="age")
        if is_async
        else Session(bridge=pg_bridge, dialect="age")
    )
    assert s_pg_override.dialect == "age"
    assert s_pg_override.graph_name == "age_graph"


@pytest.mark.parametrize("is_async", [False, True])
def test_session_uri_paths_default_dialect_and_graph(
    monkeypatch: pytest.MonkeyPatch, is_async: bool
) -> None:
    """Session(uri) / AsyncSession(uri) defaults dialect across bridge, native, and mock fallback."""
    pytest.importorskip("psycopg")
    mock_conn = _MockPgConnection(fetchone_return=None)
    monkeypatch.setattr("psycopg.connect", lambda *args, **kwargs: mock_conn)

    cls = AsyncSession if is_async else Session

    # 1. backend='bridge'
    s_age = cls("age://postgres:pw@127.0.0.1:5455/voyager_graph?graph=zz_g", backend="bridge")
    assert s_age.dialect == "age"
    assert s_age.graph_name == "zz_g"
    assert s_age._wants_apache_age() is True

    s_pg = cls(
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
        backend="bridge",
        graph_name="pgq_g",
    )
    assert s_pg.dialect == "sql_pgq"
    assert s_pg.graph_name == "pgq_g"
    assert s_pg._wants_apache_age("pgq_g") is False

    # 2. fallback='mock'
    s_mock_age = cls("voy:age://postgres:pw@127.0.0.1:5455/voyager_graph", fallback="mock")
    assert s_mock_age.dialect == "age"
    assert s_mock_age.graph_name == "age_graph"

    # 3. backend='native' (NativeClient mocked so no network call happens)
    captured: list[tuple[str, bool]] = []

    def _fake_native_client(uri: str, **kwargs: Any) -> MagicMock:
        captured.append((uri, bool(kwargs.get("age"))))
        client = MagicMock()
        client.execute_sync = MagicMock()
        client.execute = MagicMock()
        return client

    monkeypatch.setattr("voyager_ogm._voyager_rs.NativeClient", _fake_native_client)

    s_native_age = cls(
        "age://postgres:pw@127.0.0.1:5455/voyager_graph?graph=native_g",
        backend="native",
    )
    assert s_native_age.dialect == "age"
    assert s_native_age.graph_name == "native_g"
    assert captured[-1][1] is True

    s_native_pg = cls(
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
        backend="native",
        graph_name="pgq_native_g",
    )
    assert s_native_pg.dialect == "sql_pgq"
    assert s_native_pg.graph_name == "pgq_native_g"
    assert captured[-1][1] is False

    s_native_pg_uri_graph = cls(
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph?graph=pgq_uri_g",
        backend="native",
    )
    assert s_native_pg_uri_graph.dialect == "sql_pgq"
    assert s_native_pg_uri_graph.graph_name == "pgq_uri_g"
    assert captured[-1][1] is False


def test_raw_postgres_connection_bridge_dialect_detection() -> None:
    """Direct PostgresBridge(conn) picks 'age' when AGE extension is present, else 'sql_pgq'."""
    age_conn = _MockPgConnection(fetchone_return=(1,))
    plain_conn = _MockPgConnection(fetchone_return=None)

    assert Session(bridge=PostgresBridge(age_conn)).dialect == "age"
    assert Session(bridge=PostgresBridge(plain_conn)).dialect == "sql_pgq"


# ---------------------------------------------------------------------------
# BH-13: memgraph://, memgraph+s://, memgraph+ssc:// scheme mapping
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("scheme", "expected_bolt_scheme"),
    [
        ("memgraph", "bolt"),
        ("memgraph+s", "bolt+s"),
        ("memgraph+ssc", "bolt+ssc"),
    ],
)
@pytest.mark.parametrize("is_async", [False, True])
def test_memgraph_schemes_map_to_bolt(
    monkeypatch: pytest.MonkeyPatch,
    scheme: str,
    expected_bolt_scheme: str,
    is_async: bool,
) -> None:
    """memgraph*:// URIs rewrite to bolt*:// for both sync and async neo4j drivers."""
    import neo4j

    mock_driver_fn = MagicMock(return_value=MagicMock())
    attr = "AsyncGraphDatabase" if is_async else "GraphDatabase"
    monkeypatch.setattr(getattr(neo4j, attr), "driver", mock_driver_fn)

    uri = f"{scheme}://mguser:mgpass@127.0.0.1:7688?connect_timeout=7"
    bridge = create_bridge(uri, is_async=is_async)

    expected_cls = AsyncNeo4jBoltBridge if is_async else Neo4jBoltBridge
    assert isinstance(bridge, expected_cls)
    mock_driver_fn.assert_called_once()
    args, kwargs = mock_driver_fn.call_args
    assert args[0] == f"{expected_bolt_scheme}://127.0.0.1:7688"
    assert kwargs.get("auth") == ("mguser", "mgpass")
    assert kwargs.get("connection_timeout") == 7.0


# ---------------------------------------------------------------------------
# BH-16: duckdb:// URI query parsing, stripping, and graph_name persistence
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("is_async", [False, True])
def test_duckdb_uri_strips_query_and_stores_graph_name(
    monkeypatch: pytest.MonkeyPatch, is_async: bool
) -> None:
    """duckdb:// URIs strip query params before duckdb.connect() and store graph_name."""
    duckdb = pytest.importorskip("duckdb")
    connect_calls: list[str] = []
    real_connect = duckdb.connect

    def _recording_connect(path: str, *args: Any, **kwargs: Any) -> Any:
        connect_calls.append(path)
        return real_connect(":memory:")

    monkeypatch.setattr(duckdb, "connect", _recording_connect)

    expected_cls = AsyncDuckDbBridge if is_async else DuckDbBridge

    b1 = create_bridge("duckdb://:memory:?graph=zz_g1", is_async=is_async)
    assert isinstance(b1, expected_cls)
    assert b1.graph_name == "zz_g1"
    assert connect_calls[-1] == ":memory:"

    b2 = create_bridge("duckdb://:memory:?graph_name=zz_g2", is_async=is_async)
    assert b2.graph_name == "zz_g2"
    assert connect_calls[-1] == ":memory:"

    b3 = create_bridge("duckdb:///tmp/zz_test.duckdb?graph=zz_g3", is_async=is_async)
    assert b3.graph_name == "zz_g3"
    assert connect_calls[-1] == "/tmp/zz_test.duckdb"

    b4 = create_bridge("duckdb://:memory:", is_async=is_async, graph_name="zz_explicit")
    assert b4.graph_name == "zz_explicit"
    assert connect_calls[-1] == ":memory:"

    b5 = create_bridge("duckdb://:memory:?graph=zz_uri", is_async=is_async, graph_name="zz_arg")
    assert b5.graph_name == "zz_arg"

    b6 = create_bridge("duckdb://:memory:?graph=zz_primary&graph_name=zz_sec", is_async=is_async)
    assert b6.graph_name == "zz_primary"

    session = AsyncSession(bridge=b1) if is_async else Session(bridge=b1)
    assert session.dialect == "duck_pgq"
    assert session.graph_name == "zz_g1"


def test_duckdb_invalid_uri_graph_name_raises() -> None:
    """Invalid graph names in duckdb:// URIs are rejected with ValueError."""
    pytest.importorskip("duckdb")
    with pytest.raises(ValueError):
        create_bridge("duckdb://:memory:?graph=bad-name")


def test_duckdb_async_bridge_from_raw_connection_keeps_graph_name() -> None:
    """create_bridge(duck_conn, is_async=True, graph_name=...) preserves graph_name."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    try:
        bridge = create_bridge(con, is_async=True, graph_name="zz_async_conn_graph")
        assert isinstance(bridge, AsyncDuckDbBridge)
        assert bridge.graph_name == "zz_async_conn_graph"
    finally:
        con.close()
