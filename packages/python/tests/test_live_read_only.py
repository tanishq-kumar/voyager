"""Live wire-level read-only enforcement on all five engines.

Raw write strings bypass the client-side AST guard, so a read-only session must
be rejected by the database server itself. Each engine is exercised through the
native driver and the Python bridge; reads must keep working on the same (pooled)
connection afterwards.
"""

from __future__ import annotations

import importlib.util
import os
import re
import socket
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import ReadOnlyViolation, Session, VoyagerError

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
FALKOR_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))

NEO4J_URI = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
MEMGRAPH_URI = f"memgraph://{HOST}:{MEMGRAPH_PORT}"
AGE_DSN = (
    f"host={HOST} port={AGE_PORT} user=postgres password=voyagerpass123 "
    "dbname=voyager_graph connect_timeout=2"
)
AGE_URI = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
PG19_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"

LABEL = "ZzRo127ReadOnlyNode"
ENGINES = ["neo4j", "memgraph", "falkordb", "age", "postgres19"]
PSYCOPG2_AVAILABLE = importlib.util.find_spec("psycopg2") is not None


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(engine: str) -> int:
    port = {
        "neo4j": NEO4J_PORT,
        "memgraph": MEMGRAPH_PORT,
        "falkordb": FALKOR_PORT,
        "age": AGE_PORT,
        "postgres19": PG19_PORT,
    }[engine]
    if not _port_open(port):
        pytest.skip(f"{engine} is not reachable on {HOST}:{port}")
    return port


def _to_int(value: Any) -> int:
    if isinstance(value, int):
        return value
    if isinstance(value, dict):
        value = next(iter(value.values()), 0)
    match = re.search(r"-?\d+", str(value))
    return int(match.group(0)) if match else 0


def _count(session: Session, engine: str, graph: str | None = None) -> int:
    if engine == "age":
        assert graph is not None
        statement = (
            f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
            f"MATCH (n:{LABEL}) RETURN count(n) $$) AS (c agtype);"
        )
    else:
        statement = f"MATCH (n:{LABEL}) RETURN count(n) AS c"
    rows = session.execute(statement)
    if not rows:
        return 0
    return _to_int(rows[0].get("c", 0))


def _write_statement(engine: str, graph: str | None, name: str) -> str:
    if engine == "age":
        assert graph is not None
        return (
            f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
            f"CREATE (:{LABEL} {{name: '{name}'}}) $$) AS (res agtype);"
        )
    if engine == "postgres19":
        return f'CREATE TABLE "{name}" (id integer)'
    return f"CREATE (:{LABEL} {{name: '{name}'}})"


def _session(
    engine: str,
    backend: str,
    *,
    read_only: bool,
    graph: str | None = None,
) -> Session:
    common = {"backend": backend, "read_only": read_only, "pool_size": 1}
    if engine == "neo4j":
        return Session(NEO4J_URI, dialect="cypher", **common)
    if engine == "memgraph":
        return Session(MEMGRAPH_URI, dialect="cypher", **common)
    if engine == "falkordb":
        return Session(
            f"falkordb://{HOST}:{FALKOR_PORT}/{graph}",
            dialect="cypher",
            **common,
        )
    if engine == "age":
        return Session(
            AGE_URI,
            dialect="age",
            graph_name=graph,
            **common,
        )
    return Session(PG19_URI, dialect="sql_pgq", **common)


def _prepare_engine_graph(engine: str, graph: str) -> None:
    """Creates the graph/table container a raw write needs to be meaningful."""
    if engine == "falkordb":
        session = _session(engine, "native", read_only=False, graph=graph)
        try:
            session.execute(f"CREATE (:{LABEL} {{name: 'seed'}})")
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
        finally:
            session.close()
    elif engine == "age":
        import psycopg

        conn = psycopg.connect(AGE_DSN, autocommit=True)
        try:
            with conn.cursor() as cur:
                cur.execute("CREATE EXTENSION IF NOT EXISTS age;")
                cur.execute("LOAD 'age';")
                cur.execute('SET search_path = ag_catalog, "$user", public;')
                cur.execute("SELECT count(*) FROM ag_graph WHERE name = %s;", (graph,))
                if _to_int(cur.fetchone()[0]) == 0:
                    cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        finally:
            conn.close()


def _cleanup_engine_graph(engine: str, graph: str) -> None:
    if engine == "falkordb":
        try:
            import redis

            redis.Redis(host=HOST, port=FALKOR_PORT).execute_command("GRAPH.DELETE", graph)
        except Exception:
            pass
    elif engine == "age":
        try:
            import psycopg

            conn = psycopg.connect(AGE_DSN, autocommit=True)
            try:
                with conn.cursor() as cur:
                    cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
            finally:
                conn.close()
        except Exception:
            pass


def _drop_table(table: str) -> None:
    try:
        import psycopg

        conn = psycopg.connect(
            f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph",
            autocommit=True,
        )
        try:
            with conn.cursor() as cur:
                cur.execute(f'DROP TABLE IF EXISTS "{table}"')
        finally:
            conn.close()
    except Exception:
        pass


def _create_table(table: str) -> None:
    import psycopg

    conn = psycopg.connect(
        f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph",
        autocommit=True,
    )
    try:
        with conn.cursor() as cur:
            cur.execute(f'DROP TABLE IF EXISTS "{table}"')
            cur.execute(f'CREATE TABLE "{table}" (id integer)')
    finally:
        conn.close()


@pytest.mark.parametrize("engine", ENGINES)
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_raw_write_is_rejected_by_server_in_read_only_session(engine: str, backend: str) -> None:
    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine in ("falkordb", "age") else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine in ("falkordb", "age"):
        assert graph is not None
        _prepare_engine_graph(engine, graph)

    read_session = _session(engine, backend, read_only=True, graph=graph)
    try:
        # Reads are allowed and the graph starts empty.
        if engine == "postgres19":
            assert read_session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(read_session, engine, graph) == 0

        write = _write_statement(
            engine, graph, table if engine == "postgres19" else f"raw-{backend}"
        )
        with pytest.raises(ReadOnlyViolation) as exc_info:
            read_session.execute(write)
        assert exc_info.value.code == "READ_ONLY_VIOLATION"

        # The server rejected the write, so nothing changed.
        if engine == "postgres19":
            assert read_session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(read_session, engine, graph) == 0

        # pool_size=1 on the native driver: this only succeeds if the connection that
        # saw the rejection was returned to the pool in a reusable state.
        if engine == "postgres19":
            assert read_session.execute("SELECT 2 AS n")[0]["n"] == 2
        else:
            assert _count(read_session, engine, graph) == 0
    finally:
        read_session.close()
        if engine == "postgres19":
            _drop_table(table)

    if engine in ("falkordb", "age"):
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", ENGINES)
def test_read_only_session_rejects_query_mutations_client_side(engine: str) -> None:
    _require(engine)
    from voyager_ogm import Query

    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine in ("falkordb", "age") else None
    if engine in ("falkordb", "age"):
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    session = _session(engine, "native", read_only=True, graph=graph)
    try:
        with pytest.raises(ReadOnlyViolation):
            session.execute(Query.create().node(labels=["Person"], variable="p"))
        assert session.read_only is True
    finally:
        session.close()
        if engine in ("falkordb", "age"):
            assert graph is not None
            _cleanup_engine_graph(engine, graph)


def _consume_stream_or_fail(session: Session, statement: str) -> None:
    """Asserts a raw write is rejected either when opening or when pulling a stream."""
    stream = session.stream(statement, fetch_size=1)
    try:
        list(stream)
    finally:
        stream.close()


@pytest.mark.parametrize("engine", ENGINES)
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_raw_write_through_stream_is_rejected(engine: str, backend: str) -> None:
    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine in ("falkordb", "age") else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine in ("falkordb", "age"):
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    session = _session(engine, backend, read_only=True, graph=graph)
    try:
        write = _write_statement(
            engine, graph, table if engine == "postgres19" else f"stream-{backend}"
        )
        with pytest.raises(ReadOnlyViolation):
            _consume_stream_or_fail(session, write)
        if engine == "postgres19":
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine in ("falkordb", "age"):
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", [e for e in ENGINES if e != "falkordb"])
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_raw_write_inside_transaction_is_rejected(engine: str, backend: str) -> None:
    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine == "age":
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    session = _session(engine, backend, read_only=True, graph=graph)
    try:
        write = _write_statement(
            engine, graph, table if engine == "postgres19" else f"tx-{backend}"
        )
        with pytest.raises(ReadOnlyViolation):
            with session.transaction() as tx:
                tx.execute(write)
        if engine == "postgres19":
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine == "age":
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", ENGINES)
def test_bulk_write_is_rejected_in_read_only_session(engine: str) -> None:
    _require(engine)
    from voyager_ogm.ingestion import BulkIngestionPlan

    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine in ("falkordb", "age") else None
    if engine in ("falkordb", "age"):
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    session = _session(engine, "native", read_only=True, graph=graph)
    plan = BulkIngestionPlan(
        statement=f"CREATE (n:{LABEL} {{name: $name}})",
        total_records=1,
        batch_size=1,
        dialect="age" if engine == "age" else "cypher",
        batches_data=[[{"name": "bulk"}]],
    )
    try:
        with pytest.raises(ReadOnlyViolation):
            session.run_bulk(plan)
        if engine in ("neo4j", "memgraph"):
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
    if engine in ("falkordb", "age"):
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", ["age", "postgres19"])
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_session_guc_cannot_escape_read_only(engine: str, backend: str) -> None:
    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine == "age":
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    session = _session(engine, backend, read_only=True, graph=graph)
    try:
        session.execute("SET default_transaction_read_only = off")
        write = _write_statement(
            engine, graph, table if engine == "postgres19" else f"guc-{backend}"
        )
        with pytest.raises(ReadOnlyViolation):
            session.execute(write)
        if engine == "postgres19":
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine == "age":
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", ["age", "postgres19"])
def test_caller_supplied_psycopg_default_autocommit_is_rejected(engine: str) -> None:
    _require(engine)
    import psycopg

    dsn = (
        AGE_DSN
        if engine == "age"
        else (
            f"host={HOST} port={PG19_PORT} user=postgres password=voyagerpass123 "
            "dbname=voyager_graph connect_timeout=2"
        )
    )
    conn = psycopg.connect(dsn)
    try:
        assert conn.autocommit is False
        with pytest.raises(VoyagerError) as exc_info:
            Session(conn, read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
        assert conn.autocommit is False, "read-only construction must not toggle autocommit"
    finally:
        conn.close()


@pytest.mark.parametrize("engine", ["age", "postgres19"])
def test_caller_supplied_psycopg_intrans_connection_is_rejected(engine: str) -> None:
    _require(engine)
    import psycopg

    dsn = (
        AGE_DSN
        if engine == "age"
        else (
            f"host={HOST} port={PG19_PORT} user=postgres password=voyagerpass123 "
            "dbname=voyager_graph connect_timeout=2"
        )
    )
    conn = psycopg.connect(dsn, autocommit=True)
    try:
        with conn.cursor() as cur:
            cur.execute("BEGIN")
            cur.execute("SELECT 1")
            assert cur.fetchone() == (1,)
        with pytest.raises(VoyagerError) as exc_info:
            Session(conn, read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
    finally:
        conn.close()


@pytest.mark.parametrize("engine", ["age", "postgres19"])
def test_caller_supplied_psycopg_connection_is_not_mutated(engine: str) -> None:
    _require(engine)
    import psycopg

    dsn = (
        AGE_DSN
        if engine == "age"
        else (
            f"host={HOST} port={PG19_PORT} user=postgres password=voyagerpass123 "
            "dbname=voyager_graph connect_timeout=2"
        )
    )
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine == "age":
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    conn = psycopg.connect(dsn, autocommit=True)
    session = Session(conn, read_only=True, pool_size=1, graph_name=graph)
    try:
        assert getattr(conn, "read_only", None) is not True
        session.execute("SET default_transaction_read_only = off")
        write = _write_statement(engine, graph, table if engine == "postgres19" else "caller-conn")
        with pytest.raises(ReadOnlyViolation):
            session.execute(write)
        if engine == "postgres19":
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        conn.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine == "age":
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_async_session_raw_write_is_rejected(backend: str) -> None:
    _require("memgraph")
    import asyncio

    from voyager_ogm import AsyncSession

    async def _run() -> None:
        session = AsyncSession(
            MEMGRAPH_URI, dialect="cypher", backend=backend, read_only=True, pool_size=1
        )
        try:
            with pytest.raises(ReadOnlyViolation):
                await session.execute(f"CREATE (:{LABEL} {{name: 'async-{backend}'}})")
            assert await session.execute(f"MATCH (n:{LABEL}) RETURN count(n) AS c") is not None
        finally:
            await session.close()

    asyncio.run(_run())


@pytest.mark.parametrize("engine", ["age", "postgres19"])
@pytest.mark.parametrize("backend", ["native"])
def test_multi_statement_text_cannot_escape_read_only(engine: str, backend: str) -> None:
    """A semicolon-separated COMMIT cannot end the read-only transaction early."""
    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine == "age":
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    else:
        _create_table(table)
    session = _session(engine, backend, read_only=True, graph=graph)
    try:
        if engine == "postgres19":
            escape = f'COMMIT; INSERT INTO "{table}" VALUES (1)'
        else:
            assert graph is not None
            escape = (
                f"COMMIT; SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                f"CREATE (:{LABEL} {{name: 'escape'}}) $$) AS (res agtype);"
            )
        with pytest.raises(VoyagerError):
            session.execute(escape)
        # The user statement never runs; nothing was written or committed.
        if engine == "postgres19":
            rows = session.execute(f'SELECT count(*) AS c FROM "{table}"')
            assert _to_int(rows[0]["c"]) == 0
        else:
            assert _count(session, engine, graph) == 0
        # The connection remains usable after the rejected escape.
        if engine == "postgres19":
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine == "age":
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


@pytest.mark.parametrize("engine", ["age", "postgres19"])
@pytest.mark.parametrize("with_guc_switch", [False, True])
def test_bridge_multi_statement_text_cannot_escape_read_only(
    engine: str, with_guc_switch: bool
) -> None:
    """A semicolon-separated COMMIT cannot end the bridge's read-only transaction."""
    import psycopg

    _require(engine)
    graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
    table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
    if engine == "age":
        assert graph is not None
        _prepare_engine_graph(engine, graph)
    else:
        _create_table(table)
    session = _session(engine, "bridge", read_only=True, graph=graph)
    try:
        if engine == "postgres19":
            write = f'INSERT INTO "{table}" VALUES (1)'
        else:
            assert graph is not None
            write = (
                f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                f"CREATE (:{LABEL} {{name: 'bridge-escape'}}) $$) AS (res agtype);"
            )
        escape = f"COMMIT; {write}"
        if with_guc_switch:
            escape = f"COMMIT; SET default_transaction_read_only = off; {write}"
        with pytest.raises((VoyagerError, psycopg.Error)):
            session.execute(escape)
        # The user statement never runs; nothing was written or committed.
        if engine == "postgres19":
            rows = session.execute(f'SELECT count(*) AS c FROM "{table}"')
            assert _to_int(rows[0]["c"]) == 0
            # Normal parameterless reads still work on the same connection.
            assert session.execute("SELECT 1 AS n")[0]["n"] == 1
        else:
            assert _count(session, engine, graph) == 0
    finally:
        session.close()
        if engine == "postgres19":
            _drop_table(table)
    if engine == "age":
        assert graph is not None
        _cleanup_engine_graph(engine, graph)


if PSYCOPG2_AVAILABLE:

    @pytest.mark.parametrize("engine", ["age", "postgres19"])
    def test_psycopg2_scanner_rejects_backslash_quote_escape(engine: str) -> None:
        """A backslash is not a quote escape in a standard-conforming string."""
        import psycopg2
        from voyager_ogm.bridges import PostgresBridge

        _require(engine)
        graph = f"zz_ro127_{uuid.uuid4().hex[:8]}" if engine == "age" else None
        table = f"zz_ro127_pg_{uuid.uuid4().hex[:8]}"
        if engine == "age":
            assert graph is not None
            _prepare_engine_graph(engine, graph)
        else:
            _create_table(table)
        dsn = (
            AGE_DSN
            if engine == "age"
            else (
                f"host={HOST} port={PG19_PORT} user=postgres password=voyagerpass123 "
                "dbname=voyager_graph connect_timeout=2"
            )
        )
        conn = psycopg2.connect(dsn)
        conn.autocommit = True
        bridge = PostgresBridge(
            conn,
            graph_name=graph,
            dialect="age" if engine == "age" else "sql_pgq",
            read_only=True,
        )
        try:
            if engine == "postgres19":
                escape = f"SELECT '\\'; INSERT INTO \"{table}\" VALUES (1); --'"
            else:
                assert graph is not None
                escape = (
                    f"SELECT '\\'; SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                    f"CREATE (:{LABEL} {{name: 'psycopg2-escape'}}) $$) AS (res agtype); --'"
                )
            with pytest.raises(ReadOnlyViolation):
                bridge.execute(escape)
            # The rejected statement neither wrote nor broke the connection.
            assert bridge.execute("SELECT 1 AS n")[0]["n"] == 1
            if engine == "postgres19":
                rows = bridge.execute(f'SELECT count(*) AS c FROM "{table}"')
                assert _to_int(rows[0]["c"]) == 0
        finally:
            conn.close()
            if engine == "postgres19":
                _drop_table(table)
        if engine == "age":
            assert graph is not None
            check = _session(engine, "bridge", read_only=True, graph=graph)
            try:
                assert _count(check, engine, graph) == 0
            finally:
                check.close()
            _cleanup_engine_graph(engine, graph)
