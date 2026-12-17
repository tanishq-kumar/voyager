"""Tests for capability-based PostgreSQL SQL/PGQ detection and diagnostics."""

from __future__ import annotations

import socket

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Session,
    VoyagerError,
    node,
)
from voyager_ogm.bridges.postgres import PostgresBridge, _probe_pgq_support_sync


def _is_reachable(port: int, host: str = "127.0.0.1") -> bool:
    try:
        with socket.create_connection((host, port), timeout=1.0):
            return True
    except OSError:
        return False


class _FakePgCursor:
    def __init__(
        self,
        has_pgq: bool,
        server_version: str = "19.0",
        *,
        probe_error: bool = False,
        conn: _FakePgConnection | None = None,
    ) -> None:
        self.has_pgq = has_pgq
        self.server_version = server_version
        self.probe_error = probe_error
        self.conn = conn
        self.queries: list[str] = []
        self.description = [("?column?",)]
        self._rows: list[tuple[object, ...]] = []

    def _fail(self, message: str) -> None:
        if self.conn is not None and self.conn.model_abort:
            self.conn.aborted = True
        raise RuntimeError(message)

    def execute(self, query: str, params: object = None) -> None:
        self.queries.append(query)
        stripped = query.lstrip().upper()
        if self.conn is not None and self.conn.aborted and not stripped.startswith("ROLLBACK"):
            raise RuntimeError(
                "current transaction is aborted, commands ignored until end of transaction block"
            )
        if "pg_propgraph_element" in query:
            if self.conn is not None and self.conn.fail_first_probes > 0:
                self.conn.fail_first_probes -= 1
                self._fail("simulated transient probe failure")
            if self.probe_error:
                self._fail('syntax error at or near "to_regclass"')
            self.description = [("pgq",)]
            self._rows = [(self.has_pgq,)]
        elif "server_version" in query:
            self.description = [("server_version",)]
            self._rows = [(self.server_version,)]
        elif stripped.startswith(("SAVEPOINT", "RELEASE", "ROLLBACK")):
            if stripped.startswith("ROLLBACK") and self.conn is not None:
                self.conn.aborted = False
            self.description = [("?column?",)]
            self._rows = []
        else:
            self.description = [("val",)]
            self._rows = [(1,)]

    def fetchall(self) -> list[tuple[object, ...]]:
        return list(self._rows)

    def fetchone(self) -> tuple[object, ...] | None:
        return self._rows[0] if self._rows else None

    def fetchmany(self, size: int) -> list[tuple[object, ...]]:
        return list(self._rows[:size])

    def close(self) -> None:
        return None

    def __enter__(self) -> _FakePgCursor:
        return self

    def __exit__(self, *exc_info: object) -> None:
        return None


class _FakePgInfo:
    def __init__(self, transaction_status: str | int | None = None) -> None:
        self.transaction_status = transaction_status

    def parameter_status(self, name: str) -> str | None:
        return None


class _FakePgConnection:
    def __init__(
        self,
        has_pgq: bool,
        server_version: str = "19.0",
        *,
        probe_error: bool = False,
        fail_first_probes: int = 0,
        transaction_status: str | int | None = None,
        autocommit: bool = True,
        model_abort: bool = False,
    ) -> None:
        self.has_pgq = has_pgq
        self.server_version = server_version
        self.probe_error = probe_error
        self.fail_first_probes = fail_first_probes
        self.autocommit = autocommit
        self.model_abort = model_abort
        self.aborted = False
        self.info = _FakePgInfo(transaction_status)
        self.cursors: list[_FakePgCursor] = []
        self.notices: list[str] = []

    def cursor(self) -> _FakePgCursor:
        cur = _FakePgCursor(
            self.has_pgq,
            self.server_version,
            probe_error=self.probe_error,
            conn=self,
        )
        self.cursors.append(cur)
        return cur

    def commit(self) -> None:
        return None

    def rollback(self) -> None:
        return None

    def close(self) -> None:
        return None

    def probe_queries(self) -> list[str]:
        return [q for c in self.cursors for q in c.queries if "pg_propgraph_element" in q]

    def all_queries(self) -> list[str]:
        return [q for c in self.cursors for q in c.queries]


@node(label="ZzCli493PgqPerson")
class ZzCli493PgqPerson(Node):
    name: Mapped[str] = Field()


def test_postgres_bridge_probes_pgq_once_and_caches_unsupported() -> None:
    conn = _FakePgConnection(has_pgq=False, server_version="19.0")
    bridge = PostgresBridge(conn)
    session = Session(bridge)

    # Plain SQL does not trigger SQL/PGQ catalog probing at all.
    res = session.execute("SELECT 1")
    assert len(res) == 1
    assert not any("pg_propgraph_element" in q for c in conn.cursors for q in c.queries)

    p = ZzCli493PgqPerson.alias("p")
    compiled = Query.match(p).return_(p.name).compile("sql_pgq", graph_name="zz_cli493_graph")
    assert compiled.dialect == "sql_pgq"

    with pytest.raises(VoyagerError) as exc_info:
        session.execute(compiled)

    err = exc_info.value
    assert err.code == "POSTGRES_PGQ_UNAVAILABLE"
    assert "DuckPGQ" in str(err)
    assert "no released PostgreSQL version has SQL/PGQ" in str(err)
    assert "PostgreSQL 19 Beta 1-3 build" in str(err)

    # Cached result avoids re-probing on the second sql_pgq execution attempt.
    probe_count_after_first = sum(
        1 for c in conn.cursors for q in c.queries if "pg_propgraph_element" in q
    )
    assert probe_count_after_first == 1

    with pytest.raises(VoyagerError) as exc_info2:
        session.execute(compiled)
    assert exc_info2.value.code == "POSTGRES_PGQ_UNAVAILABLE"
    probe_count_after_second = sum(
        1 for c in conn.cursors for q in c.queries if "pg_propgraph_element" in q
    )
    assert probe_count_after_second == 1


def test_postgres_bridge_probes_pgq_once_and_caches_supported() -> None:
    conn = _FakePgConnection(has_pgq=True, server_version="19beta3")
    bridge = PostgresBridge(conn)
    session = Session(bridge)

    p = ZzCli493PgqPerson.alias("p")
    compiled = Query.match(p).return_(p.name).compile("sql_pgq", graph_name="zz_cli493_graph")

    session.execute(compiled)
    session.execute(compiled)

    probe_count = sum(1 for c in conn.cursors for q in c.queries if "pg_propgraph_element" in q)
    assert probe_count == 1


def test_postgres_bridge_probe_error_is_not_cached_as_unsupported() -> None:
    conn = _FakePgConnection(has_pgq=False, probe_error=True)
    with pytest.raises(RuntimeError, match="to_regclass"):
        _probe_pgq_support_sync(conn)
    assert not hasattr(conn, "_voyager_pgq_support")
    # The error path retries once before propagating.
    assert len(conn.probe_queries()) == 2

    # A later successful probe on the same physical connection is cached normally.
    conn.probe_error = False
    supported, version = _probe_pgq_support_sync(conn)
    assert supported is False
    assert version == "19.0"
    assert _probe_pgq_support_sync(conn) == (False, "19.0")
    assert len(conn.probe_queries()) == 3


def test_postgres_bridge_probe_retries_once_on_transient_error() -> None:
    conn = _FakePgConnection(has_pgq=True, fail_first_probes=1)
    supported, _ = _probe_pgq_support_sync(conn)
    assert supported is True
    assert len(conn.probe_queries()) == 2


class _NamedTransactionStatus:
    def __init__(self, name: str) -> None:
        self.name = name


def test_pg_transaction_status_normalises_psycopg2_integers() -> None:
    from voyager_ogm.bridges.postgres import _pg_transaction_status

    expected = {0: "IDLE", 1: "ACTIVE", 2: "INTRANS", 3: "INERROR", 4: "UNKNOWN"}
    for value, name in expected.items():
        conn = _FakePgConnection(has_pgq=False, transaction_status=value)
        assert _pg_transaction_status(conn) == name


def test_pg_transaction_status_normalises_psycopg3_enum_names() -> None:
    from voyager_ogm.bridges.postgres import _pg_transaction_status

    conn = _FakePgConnection(has_pgq=False, transaction_status="idle")
    conn.info.transaction_status = _NamedTransactionStatus("INTRANS")
    assert _pg_transaction_status(conn) == "INTRANS"


def test_probe_accepts_a_psycopg2_idle_integer_status() -> None:
    conn = _FakePgConnection(has_pgq=True, transaction_status=0)
    assert _probe_pgq_support_sync(conn) == (True, "19.0")


def test_probe_rejects_a_psycopg2_inerror_integer_status() -> None:
    conn = _FakePgConnection(has_pgq=True, transaction_status=3)
    with pytest.raises(VoyagerError) as exc_info:
        _probe_pgq_support_sync(conn)
    assert exc_info.value.code == "TRANSACTION_ERROR"
    assert conn.probe_queries() == []


def test_probe_retry_rolls_back_to_the_savepoint_before_retrying() -> None:
    conn = _FakePgConnection(
        has_pgq=True,
        fail_first_probes=1,
        transaction_status=2,
        model_abort=True,
    )
    supported, _ = _probe_pgq_support_sync(conn)
    assert supported is True
    assert conn.aborted is False
    queries = [query.upper() for query in conn.all_queries()]
    rollback = queries.index("ROLLBACK TO SAVEPOINT VOYAGER_PGQ_PROBE")
    probes = [index for index, query in enumerate(queries) if "PG_PROPGRAPH_ELEMENT" in query]
    assert len(probes) == 2, queries
    assert probes[0] < rollback < probes[1], queries


def test_probe_retry_failure_rolls_back_and_raises_the_original_error() -> None:
    conn = _FakePgConnection(
        has_pgq=True,
        fail_first_probes=2,
        transaction_status=2,
        model_abort=True,
    )
    with pytest.raises(RuntimeError, match="simulated transient probe failure"):
        _probe_pgq_support_sync(conn)
    assert conn.aborted is False


def test_probe_uses_a_savepoint_when_autocommit_is_off_at_idle() -> None:
    conn = _FakePgConnection(
        has_pgq=True,
        fail_first_probes=1,
        transaction_status=0,
        autocommit=False,
        model_abort=True,
    )
    supported, _ = _probe_pgq_support_sync(conn)
    assert supported is True
    assert conn.aborted is False
    queries = [query.upper() for query in conn.all_queries()]
    assert any(query.startswith("SAVEPOINT VOYAGER_PGQ_PROBE") for query in queries), queries
    assert any(query.startswith("ROLLBACK TO SAVEPOINT VOYAGER_PGQ_PROBE") for query in queries), (
        queries
    )


def test_postgres_bridge_probe_inside_transaction_uses_savepoint() -> None:
    conn = _FakePgConnection(has_pgq=False, probe_error=True, transaction_status="INTRANS")
    with pytest.raises(RuntimeError, match="to_regclass"):
        _probe_pgq_support_sync(conn)
    assert not hasattr(conn, "_voyager_pgq_support")
    queries = [q.upper() for q in conn.all_queries()]
    assert any(q.startswith("SAVEPOINT VOYAGER_PGQ_PROBE") for q in queries), queries
    assert any(q.startswith("ROLLBACK TO SAVEPOINT VOYAGER_PGQ_PROBE") for q in queries), queries


@pytest.mark.live
def test_live_postgres_5455_raises_coded_pgq_unavailable_without_raw_syntax_error() -> None:
    if not _is_reachable(5455):
        pytest.skip("127.0.0.1:5455 is not reachable")

    uri = "postgresql://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph"
    p = ZzCli493PgqPerson.alias("p")
    compiled = Query.match(p).return_(p.name).compile("sql_pgq", graph_name="zz_cli493_g")

    with Session(uri, backend="native") as session:
        # Plain SQL succeeds cleanly without SQL/PGQ checks.
        assert session.execute("SELECT 1").first() is not None

        with pytest.raises(VoyagerError) as exc_info:
            session.execute(compiled)
        assert exc_info.value.code == "POSTGRES_PGQ_UNAVAILABLE"
        assert "DuckPGQ" in str(exc_info.value)
        assert 'syntax error at or near "GRAPH_TABLE"' not in str(exc_info.value)
        assert exc_info.value.context.get("engine") == "postgres"
        assert exc_info.value.context.get("backend") == "native"
        assert exc_info.value.context.get("server_version")

    psycopg = pytest.importorskip("psycopg")
    with psycopg.connect(uri) as raw_conn, Session(PostgresBridge(raw_conn)) as bridge_session:
        with pytest.raises(VoyagerError) as bridge_exc:
            bridge_session.execute(compiled)
        assert bridge_exc.value.code == "POSTGRES_PGQ_UNAVAILABLE"
        assert "DuckPGQ" in str(bridge_exc.value)


@pytest.mark.live
@pytest.mark.asyncio
async def test_live_async_postgres_5455_raises_coded_pgq_unavailable() -> None:
    if not _is_reachable(5455):
        pytest.skip("127.0.0.1:5455 is not reachable")

    uri = "postgresql://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph"
    p = ZzCli493PgqPerson.alias("p")
    compiled = Query.match(p).return_(p.name).compile("sql_pgq", graph_name="zz_cli493_g")

    async with AsyncSession(uri, backend="native") as session:
        with pytest.raises(VoyagerError) as exc_info:
            await session.execute(compiled)
        assert exc_info.value.code == "POSTGRES_PGQ_UNAVAILABLE"
        assert "DuckPGQ" in str(exc_info.value)


@pytest.mark.live
def test_live_postgres_5456_executes_sql_pgq_query_cleanly() -> None:
    if not _is_reachable(5456):
        pytest.skip("127.0.0.1:5456 is not reachable")

    uri = "postgresql://postgres:voyagerpass123@127.0.0.1:5456/voyager_graph"
    with Session(uri, backend="native") as session:
        session.execute("DROP PROPERTY GRAPH IF EXISTS zz_cli493_pgq_g")
        session.execute("DROP TABLE IF EXISTS zz_cli493_pgq_person")
        try:
            session.execute(
                "CREATE TABLE zz_cli493_pgq_person (id BIGINT PRIMARY KEY, name TEXT NOT NULL)"
            )
            session.execute("INSERT INTO zz_cli493_pgq_person (id, name) VALUES (1, 'Ada')")
            session.execute(
                "CREATE PROPERTY GRAPH zz_cli493_pgq_g "
                'VERTEX TABLES (zz_cli493_pgq_person LABEL "ZzCli493PgqPerson")'
            )
            p = ZzCli493PgqPerson.alias("p")
            compiled = (
                Query.match(p).return_(p.name).compile("sql_pgq", graph_name="zz_cli493_pgq_g")
            )
            res = session.execute(compiled)
            rows = list(res)
            assert len(rows) == 1
            assert rows[0]["name"] == "Ada"
        finally:
            session.execute("DROP PROPERTY GRAPH IF EXISTS zz_cli493_pgq_g")
            session.execute("DROP TABLE IF EXISTS zz_cli493_pgq_person")
