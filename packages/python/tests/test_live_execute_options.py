"""Live per-call and per-session execution options for #400.

Neo4j exercises every option on the native client and the Python bridge;
Memgraph, FalkorDB and PostgreSQL 19 assert their timeouts and the documented
warning/error for options their engines cannot honour.
"""

from __future__ import annotations

import gc
import os
import socket
import time
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Session, VoyagerDriverWarning
from voyager_ogm._voyager_rs import NativeClient
from voyager_ogm.errors import VoyagerError

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
FALKOR_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))

NEO4J_URI = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
MEMGRAPH_URI = f"memgraph://{HOST}:{MEMGRAPH_PORT}"
PG19_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"

SLOW_NEO4J = "UNWIND range(1, 40000000) AS x WITH x WHERE x % 7 = 0 RETURN count(x)"
MEDIUM_NEO4J = "UNWIND range(1, 10000000) AS x WITH x WHERE x % 7 = 0 RETURN count(x)"
SLOW_MEMGRAPH = (
    "UNWIND range(1, 5000) AS a UNWIND range(1, 5000) AS b "
    "WITH a, b WHERE b % 1000 = 0 RETURN count(*)"
)
SLOW_POSTGRES = "SELECT pg_sleep(5)"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(port: int, label: str) -> None:
    if not _port_open(port):
        pytest.skip(f"{label} is not reachable on {HOST}:{port}")


def _code(exc: BaseException) -> str | None:
    return getattr(exc, "code", None)


def _bookmark() -> str:
    """Returns a real Neo4j bookmark to pass as a causal consistency token."""
    client = NativeClient(NEO4J_URI, min_idle=1, max_size=1)
    try:
        bookmark = client.execute_sync("RETURN 1 AS n").last_bookmark
    finally:
        client.close()
    assert bookmark, "Neo4j did not return a bookmark"
    return bookmark


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_neo4j_accepts_every_execution_option(backend: str) -> None:
    """database, timeout, tx_metadata and bookmarks work on Neo4j per call and per session."""
    _require(NEO4J_PORT, "Neo4j")
    bookmark = _bookmark()
    session = Session(
        NEO4J_URI,
        backend=backend,
        database="neo4j",
        timeout=5.0,
        tx_metadata={"app": "drv-398"},
        bookmarks=[bookmark],
    )
    try:
        assert session.database == "neo4j"
        assert session.timeout == 5.0
        assert session.tx_metadata == {"app": "drv-398"}
        assert session.bookmarks == (bookmark,)
        assert session.execute("RETURN 1 AS n").all() == [{"n": 1}]

        rows = session.execute(
            "CALL db.info() YIELD name RETURN name AS name", database="neo4j"
        ).all()
        assert rows == [{"name": "neo4j"}]
        assert session.execute(
            "RETURN 2 AS n", tx_metadata={"call": "value"}, bookmarks=[bookmark]
        ).all() == [{"n": 2}]
        assert session.execute("RETURN 3 AS n", timeout=5.0, database="neo4j").all() == [{"n": 3}]

        with session.transaction(
            database="neo4j",
            timeout=5.0,
            tx_metadata={"tx": "value"},
            bookmarks=[bookmark],
        ) as tx:
            assert tx.execute("RETURN 4 AS n").all() == [{"n": 4}]

        with session.stream(
            "UNWIND range(1, 25) AS i RETURN i",
            fetch_size=10,
            database="neo4j",
            timeout=5.0,
            tx_metadata={"stream": "value"},
            bookmarks=[bookmark],
        ) as stream:
            assert [len(batch) for batch in stream] == [10, 10, 5]

        assert (
            session.execute_to_arrow("RETURN 6 AS n", database="neo4j", timeout=5.0).num_rows == 1
        )
        assert session.execute_to_polars("RETURN 7 AS n", database="neo4j", timeout=5.0).height == 1
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_neo4j_timeout_is_per_call_and_reuses_the_connection(backend: str) -> None:
    """A per-call timeout aborts the statement, and the next call still works."""
    _require(NEO4J_PORT, "Neo4j")
    session = Session(NEO4J_URI, backend=backend, database="neo4j")
    try:
        session.execute("RETURN 1 AS n")
        started = time.monotonic()
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(SLOW_NEO4J, timeout=0.3)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert time.monotonic() - started < 10.0
        assert session.execute("RETURN 2 AS n").all() == [{"n": 2}]
    finally:
        session.close()


def test_live_neo4j_session_default_timeout_can_be_overridden_per_call() -> None:
    """A session timeout applies by default and a larger per-call timeout overrides it."""
    _require(NEO4J_PORT, "Neo4j")
    session = Session(NEO4J_URI, backend="native", timeout=0.2)
    try:
        session.execute("RETURN 1 AS n")
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(MEDIUM_NEO4J)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert session.execute(MEDIUM_NEO4J, timeout=30.0).all() == [{"count(x)": 1428571}]
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_memgraph_unsupported_options_are_coded_errors(backend: str) -> None:
    """Memgraph rejects bookmarks and a non-memgraph database with UNSUPPORTED_OPTION."""
    _require(MEMGRAPH_PORT, "Memgraph")
    session = Session(MEMGRAPH_URI, backend=backend)
    try:
        assert session.execute("RETURN 1 AS n").all() == [{"n": 1}]
        for options in ({"bookmarks": ["x"]}, {"database": "other"}):
            with pytest.raises(VoyagerError) as exc_info:
                session.execute("RETURN 1 AS n", **options)
            assert _code(exc_info.value) == "UNSUPPORTED_OPTION", exc_info.value
        assert session.execute("RETURN 2 AS n", tx_metadata={"a": 1}).all() == [{"n": 2}]
        with session.transaction(timeout=5.0) as tx:
            with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED"):
                assert tx.execute("RETURN 3 AS n", tx_metadata={"a": 1}).all() == [{"n": 3}]
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_memgraph_timeout_works(backend: str) -> None:
    """A per-call timeout aborts a long Memgraph statement without poisoning the session."""
    _require(MEMGRAPH_PORT, "Memgraph")
    session = Session(MEMGRAPH_URI, backend=backend)
    try:
        session.execute("RETURN 1 AS n")
        started = time.monotonic()
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(SLOW_MEMGRAPH, timeout=0.3)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert time.monotonic() - started < 15.0
        assert session.execute("RETURN 2 AS n").all() == [{"n": 2}]
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_postgres19_option_policy_and_timeout(backend: str) -> None:
    """PostgreSQL times out, ignores tx_metadata with a warning, and rejects bookmarks/db."""
    _require(PG19_PORT, "PostgreSQL 19")
    session = Session(PG19_URI, backend=backend)
    try:
        assert session.execute("SELECT 1 AS n").all() == [{"n": 1}]
        started = time.monotonic()
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(SLOW_POSTGRES, timeout=0.3)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert time.monotonic() - started < 5.0
        assert session.execute("SELECT 2 AS n").all() == [{"n": 2}]

        with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED"):
            assert session.execute("SELECT 3 AS n", tx_metadata={"a": 1}).all() == [{"n": 3}]

        with pytest.raises(VoyagerError) as exc_info:
            session.execute("SELECT 1 AS n", bookmarks=["x"])
        assert _code(exc_info.value) == "UNSUPPORTED_OPTION", exc_info.value

        with pytest.raises(VoyagerError) as exc_info:
            session.execute("SELECT 1 AS n", database="other")
        assert _code(exc_info.value) == "UNSUPPORTED_OPTION", exc_info.value
    finally:
        session.close()


def test_live_falkordb_options_and_documented_warnings() -> None:
    """FalkorDB maps timeout and database to GRAPH.QUERY and warns/errors for the rest."""
    _require(FALKOR_PORT, "FalkorDB")
    graph_a = f"zz_drv_398_opts_{uuid.uuid4().hex[:8]}"
    graph_b = f"zz_drv_398_opts_{uuid.uuid4().hex[:8]}"
    session = Session(f"falkordb://{HOST}:{FALKOR_PORT}/{graph_a}", backend="native")
    try:
        assert session.execute("RETURN 1 AS n", timeout=2.0).all() == [{"n": 1}]
        assert session.execute("RETURN 2 AS n", database=graph_b, timeout=2.0).all() == [{"n": 2}]

        with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED"):
            assert session.execute("RETURN 3 AS n", tx_metadata={"a": 1}).all() == [{"n": 3}]

        with pytest.raises(VoyagerError) as exc_info:
            session.execute("RETURN 1 AS n", bookmarks=["x"])
        assert _code(exc_info.value) == "UNSUPPORTED_OPTION", exc_info.value
    finally:
        session.close()
        try:
            import redis

            client = redis.Redis(host=HOST, port=FALKOR_PORT)
            for graph in (graph_a, graph_b):
                client.execute_command("GRAPH.DELETE", graph)
        except Exception:
            pass


def test_live_falkordb_timeout_keeps_pooled_connection_usable() -> None:
    """The native FalkorDB timeout uses server-side TIMEOUT and the socket stays usable."""
    _require(FALKOR_PORT, "FalkorDB")
    graph = f"zz_drv_398_timeout_{uuid.uuid4().hex[:8]}"
    client = NativeClient(f"falkordb://{HOST}:{FALKOR_PORT}/{graph}", min_idle=1, max_size=1)
    try:
        client.execute_sync("RETURN 1 AS n", timeout=2.0)
        created_before = client._pool_metrics()["connections_created"]
        with pytest.raises(VoyagerError) as exc_info:
            client.execute_sync("UNWIND range(1, 50000000) AS x RETURN count(x)", timeout=0.05)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert client.execute_sync("RETURN 2 AS n", timeout=2.0).to_dicts() == [{"n": 2}]
        assert client._pool_metrics()["connections_created"] == created_before
    finally:
        client.close()
        try:
            import redis

            redis.Redis(host=HOST, port=FALKOR_PORT).execute_command("GRAPH.DELETE", graph)
        except Exception:
            pass


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_neo4j_stream_batches_are_bounded_by_fetch_size(backend: str) -> None:
    """Server-side streaming yields ceil(n/fetch) batches, each at most fetch_size rows."""
    _require(NEO4J_PORT, "Neo4j")
    session = Session(NEO4J_URI, backend=backend)
    try:
        fetch_size = 100
        rows = 2_505
        with session.stream(
            f"UNWIND range(1, {rows}) AS i RETURN i", fetch_size=fetch_size
        ) as stream:
            sizes = [len(batch) for batch in stream]
        assert sum(sizes) == rows
        assert all(size <= fetch_size for size in sizes), sizes
        assert len(sizes) == (rows + fetch_size - 1) // fetch_size, sizes
        assert sizes[-1] == rows % fetch_size
    finally:
        session.close()


def test_live_age_cancel_option_reuses_connection() -> None:
    """AGE accepts a timeout through the PostgreSQL CancelRequest path and stays usable."""
    _require(AGE_PORT, "Apache AGE")
    session = Session(
        f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph",
        dialect="age",
        graph_name=f"zz_drv_398_age_opts_{uuid.uuid4().hex[:8]}",
        backend="native",
        timeout=0.3,
    )
    try:
        assert session.execute("SELECT 1 AS n").all() == [{"n": 1}]
        with pytest.raises(VoyagerError) as exc_info:
            session.execute("SELECT pg_sleep(5)")
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert session.execute("SELECT 2 AS n", timeout=10.0).all() == [{"n": 2}]
    finally:
        session.close()
        gc.collect()


@pytest.mark.parametrize(
    ("label", "port", "uri", "dialect", "same_db"),
    [
        ("neo4j", NEO4J_PORT, NEO4J_URI, "cypher", "neo4j"),
        ("memgraph", MEMGRAPH_PORT, MEMGRAPH_URI, "memgraph", "memgraph"),
    ],
)
def test_live_bolt_transaction_allows_same_database_and_rejects_mismatch(
    label: str, port: int, uri: str, dialect: str, same_db: str
) -> None:
    """Inside a Bolt transaction, passing the same database succeeds and mismatched rejects."""
    _require(port, label)
    with Session(uri, dialect=dialect, backend="native", pool_size=1) as session:
        with session.transaction(database=same_db) as tx:
            assert tx.execute("RETURN 1 AS n", database=same_db).all() == [{"n": 1}]
            assert session.execute("RETURN 2 AS n", database=same_db).all() == [{"n": 2}]
        with session.transaction(database=same_db) as tx2:
            with pytest.raises(VoyagerError) as exc_info:
                tx2.execute("RETURN 3 AS n", database="zz_drv525_other_db")
            assert _code(exc_info.value) == "UNSUPPORTED_OPTION", exc_info.value
            tx2.rollback()
        assert session.execute("RETURN 4 AS n").all() == [{"n": 4}]
