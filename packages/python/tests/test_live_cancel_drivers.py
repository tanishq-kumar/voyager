"""Live cancellation tests for #398 across the native Bolt and PostgreSQL drivers.

Each engine is cancelled from Python, then the same pooled connection is reused.
FalkorDB has no out-of-band cancel, so only its per-call ``TIMEOUT`` is covered.
"""

from __future__ import annotations

import asyncio
import gc
import os
import socket
import threading
import time
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Session
from voyager_ogm._voyager_rs import CancelHandle, NativeClient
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

LONG_BOLT = "UNWIND range(1, 100000000) AS x WITH x WHERE x % 7 = 0 RETURN count(x)"
LONG_BOLT_STREAM = "UNWIND range(1, 100000000) AS x RETURN x"
NESTED_COUNT = (
    "UNWIND range(1, 5000) AS a UNWIND range(1, 5000) AS b "
    "WITH a, b WHERE b % 1000 = 0 RETURN count(*)"
)
NESTED_ROWS = (
    "UNWIND range(1, 5000) AS a UNWIND range(1, 5000) AS b WITH a, b WHERE b < 5 RETURN a, b"
)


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


@pytest.mark.parametrize(
    ("label", "port", "uri", "query", "warm_query"),
    [
        ("neo4j", NEO4J_PORT, NEO4J_URI, LONG_BOLT, "RETURN 1 AS n"),
        ("memgraph", MEMGRAPH_PORT, MEMGRAPH_URI, NESTED_COUNT, "RETURN 1 AS n"),
        ("postgres19", PG19_PORT, PG19_URI, "SELECT pg_sleep(5)", "SELECT 1 AS n"),
    ],
)
def test_live_native_cancel_handle_cancels_and_reuses_connection(
    label: str, port: int, uri: str, query: str, warm_query: str
) -> None:
    """A CancelHandle aborts a running query promptly and keeps the connection reusable."""
    _require(port, label)
    client = NativeClient(uri, min_idle=1, max_size=1)
    try:
        client.execute_sync(warm_query)
        created_before = client._pool_metrics()["connections_created"]
        handle = CancelHandle()
        started = time.monotonic()

        def trigger() -> None:
            time.sleep(0.25)
            assert handle.cancel()

        thread = threading.Thread(target=trigger)
        thread.start()
        with pytest.raises(VoyagerError) as exc_info:
            client.execute_sync(query, cancel=handle)
        thread.join()
        elapsed = time.monotonic() - started

        assert _code(exc_info.value) == "CANCELLED", f"{label}: {exc_info.value}"
        assert elapsed < 5.0, f"{label}: cancellation took {elapsed:.2f}s"
        assert client.execute_sync(warm_query).to_dicts()
        metrics = client._pool_metrics()
        assert metrics["connections_created"] == created_before
        assert metrics["active_count"] == 0
    finally:
        client.close()


@pytest.mark.parametrize(
    ("label", "port", "uri", "query", "warm_query"),
    [
        ("neo4j", NEO4J_PORT, NEO4J_URI, LONG_BOLT_STREAM, "RETURN 1 AS n"),
        ("memgraph", MEMGRAPH_PORT, MEMGRAPH_URI, NESTED_ROWS, "RETURN 1 AS n"),
        (
            "postgres19",
            PG19_PORT,
            PG19_URI,
            "SELECT g, pg_sleep(0.05) FROM generate_series(1, 2000) g",
            "SELECT 1 AS n",
        ),
    ],
)
def test_live_native_stream_cancel_releases_and_reuses_connection(
    label: str, port: int, uri: str, query: str, warm_query: str
) -> None:
    """Cancelling a stream mid-flight aborts it and returns a reusable pooled connection."""
    _require(port, label)
    client = NativeClient(uri, min_idle=1, max_size=1)
    try:
        client.execute_sync(warm_query)
        created_before = client._pool_metrics()["connections_created"]
        stream = client.stream_sync(query, fetch_size=10)
        started = time.monotonic()

        def trigger() -> None:
            time.sleep(0.25)
            assert stream.cancel()

        thread = threading.Thread(target=trigger)
        thread.start()
        with pytest.raises(VoyagerError) as exc_info:
            for _ in stream:
                pass
        thread.join()
        elapsed = time.monotonic() - started
        stream.close_sync()

        assert _code(exc_info.value) == "CANCELLED", f"{label}: {exc_info.value}"
        assert elapsed < 5.0, f"{label}: stream cancellation took {elapsed:.2f}s"
        assert client.execute_sync(warm_query).to_dicts()
        metrics = client._pool_metrics()
        assert metrics["connections_created"] == created_before
        assert metrics["active_count"] == 0
    finally:
        client.close()


def test_live_stream_close_and_drop_midway_reuses_pool_sync_and_async() -> None:
    """Closing or dropping a partially read stream returns the connection to the pool."""
    _require(NEO4J_PORT, "Neo4j")
    client = NativeClient(NEO4J_URI, min_idle=1, max_size=1)
    try:
        client.execute_sync("RETURN 0 AS n")
        created_before = client._pool_metrics()["connections_created"]

        stream = client.stream_sync(LONG_BOLT_STREAM, fetch_size=10)
        first = stream.next_chunk_sync()
        assert first is not None and first.num_rows == 10
        stream.close_sync()
        assert client.execute_sync("RETURN 2 AS n").to_dicts()

        dropped = client.stream_sync(LONG_BOLT_STREAM, fetch_size=10)
        assert dropped.next_chunk_sync() is not None
        del dropped
        gc.collect()
        assert client.execute_sync("RETURN 3 AS n").to_dicts()
        # A dropped stream cannot close its socket without blocking, so the pool
        # replaces that connection on the next acquire.
        assert client._pool_metrics()["connections_created"] == created_before + 1

        async def run_async() -> None:
            astream = await client.stream(LONG_BOLT_STREAM, fetch_size=10)
            first_batch = await astream.next_chunk()
            assert first_batch is not None and first_batch.num_rows == 10
            await astream.close()
            assert (await client.execute("RETURN 4 AS n")).to_dicts()

        asyncio.run(run_async())
        assert client._pool_metrics()["connections_created"] == created_before + 1
        assert client._pool_metrics()["active_count"] == 0
    finally:
        client.close()


def test_live_session_cancel_cancels_blocking_execute_and_keeps_session_usable() -> None:
    """Session.cancel() from another thread aborts a blocking native execute."""
    _require(NEO4J_PORT, "Neo4j")
    session = Session(NEO4J_URI, backend="native", pool_size=1)
    try:
        session.execute("RETURN 1 AS n")
        result: dict[str, object] = {}

        def run() -> None:
            started = time.monotonic()
            try:
                session.execute(LONG_BOLT)
                result["outcome"] = "completed"
            except Exception as exc:
                result["outcome"] = _code(exc)
                result["elapsed"] = time.monotonic() - started

        thread = threading.Thread(target=run)
        thread.start()
        time.sleep(0.25)
        assert session.cancel() is True
        thread.join(timeout=10)
        assert result["outcome"] == "CANCELLED", result
        assert float(result["elapsed"]) < 4.0, result
        assert session.execute("RETURN 5 AS n").all() == [{"n": 5}]
    finally:
        session.close()


def test_live_age_cancel_and_stream_cancel_reuse_connection() -> None:
    """Apache AGE cancels both execute and streaming through the PostgreSQL CancelRequest."""
    _require(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"zz_drv_398_cancel_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(
        host=HOST,
        port=AGE_PORT,
        user="postgres",
        password="voyagerpass123",
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))

        session = Session(
            f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph",
            dialect="age",
            graph_name=graph,
            backend="native",
            pool_size=1,
        )
        try:
            session.execute("SELECT 1 AS n")
            slow = (
                f"SELECT * FROM ag_catalog.cypher('{graph}', "
                "$$ UNWIND range(1, 20000000) AS x RETURN count(x) $$) AS (c agtype)"
            )
            result: dict[str, object] = {}

            def run() -> None:
                started = time.monotonic()
                try:
                    session.execute(slow)
                    result["outcome"] = "completed"
                except Exception as exc:
                    result["outcome"] = _code(exc)
                    result["elapsed"] = time.monotonic() - started

            thread = threading.Thread(target=run)
            thread.start()
            time.sleep(0.25)
            assert session.cancel() is True
            thread.join(timeout=10)
            assert result["outcome"] == "CANCELLED", result
            assert session.execute("SELECT 2 AS n").all() == [{"n": 2}]

            stream = session.stream(
                "SELECT g, pg_sleep(0.05) FROM generate_series(1, 2000) g",
                fetch_size=10,
            )

            def cancel_stream() -> None:
                time.sleep(0.25)
                assert stream.cancel()

            thread = threading.Thread(target=cancel_stream)
            thread.start()
            with pytest.raises(VoyagerError) as exc_info:
                for _ in stream:
                    pass
            thread.join(timeout=10)
            stream.close()
            assert _code(exc_info.value) == "CANCELLED", exc_info.value
            assert session.execute("SELECT 3 AS n").all() == [{"n": 3}]
        finally:
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        conn.close()


def test_live_falkordb_timeout_does_not_poison_connection() -> None:
    """FalkorDB applies TIMEOUT server-side and keeps the pooled socket usable."""
    _require(FALKOR_PORT, "FalkorDB")
    graph = f"zz_drv_398_timeout_{uuid.uuid4().hex[:8]}"
    client = NativeClient(f"falkordb://{HOST}:{FALKOR_PORT}/{graph}", min_idle=1, max_size=1)
    try:
        assert client.execute_sync("RETURN 1 AS n", timeout=2.0).to_dicts() == [{"n": 1}]
        created_before = client._pool_metrics()["connections_created"]
        started = time.monotonic()
        with pytest.raises(VoyagerError) as exc_info:
            client.execute_sync("UNWIND range(1, 50000000) AS x RETURN count(x)", timeout=0.05)
        assert _code(exc_info.value) == "TIMEOUT", exc_info.value
        assert time.monotonic() - started < 4.0
        assert client.execute_sync("RETURN 2 AS n", timeout=2.0).to_dicts() == [{"n": 2}]
        assert client._pool_metrics()["connections_created"] == created_before
    finally:
        client.close()
        try:
            import redis

            redis.Redis(host=HOST, port=FALKOR_PORT).execute_command("GRAPH.DELETE", graph)
        except Exception:
            pass


def test_live_postgres_and_age_bridge_cancel_and_reuse_connection() -> None:
    """PostgresBridge cancels active PG19/AGE queries and transactions via Connection.cancel()."""
    import psycopg
    from voyager_ogm.bridges import PostgresBridge

    _require(PG19_PORT, "PostgreSQL 19")
    with psycopg.connect(PG19_URI, autocommit=True) as conn:
        with Session(bridge=PostgresBridge(conn), dialect="sql_pgq") as session:
            outcome: dict[str, object] = {}

            def _run_slow() -> None:
                try:
                    session.execute("SELECT pg_sleep(5)")
                    outcome["status"] = "completed"
                except Exception as exc:
                    outcome["status"] = _code(exc)

            t = threading.Thread(target=_run_slow)
            t.start()
            time.sleep(0.2)
            assert session.cancel() is True
            t.join(timeout=10)
            assert outcome["status"] == "CANCELLED", outcome
            assert session.execute("SELECT 1 AS n").all() == [{"n": 1}]

            # Active transaction cancellation via bridge transaction cancel hook.
            outcome.clear()
            with session.transaction() as tx:

                def _run_tx_slow() -> None:
                    try:
                        tx.execute("SELECT pg_sleep(5)")
                        outcome["tx_status"] = "completed"
                    except Exception as exc:
                        outcome["tx_status"] = _code(exc)

                t_tx = threading.Thread(target=_run_tx_slow)
                t_tx.start()
                time.sleep(0.2)
                assert session.cancel() is True
                t_tx.join(timeout=10)
                assert outcome["tx_status"] == "CANCELLED", outcome
                tx.rollback()
            assert session.execute("SELECT 2 AS n").all() == [{"n": 2}]


def test_live_neo4j_bridge_cancel_warns_unsupported() -> None:
    """Neo4jBoltBridge documents native-only cancel and Session.cancel() warns clearly."""
    import neo4j
    from voyager_ogm.bridges import Neo4jBoltBridge
    from voyager_ogm.errors import VoyagerDriverWarning

    _require(NEO4J_PORT, "Neo4j")
    with neo4j.GraphDatabase.driver(
        f"bolt://{HOST}:{NEO4J_PORT}", auth=("neo4j", "voyagerpass123")
    ) as drv:
        with Session(bridge=Neo4jBoltBridge(drv), dialect="cypher") as session:
            with pytest.warns(VoyagerDriverWarning, match="BRIDGE_CANCEL_UNSUPPORTED"):
                assert session.cancel() is False


def test_live_falkordb_cancel_handle_closes_socket_and_recovers() -> None:
    """Mid-flight FalkorDB cancel closes the RESP socket and the pool recovers cleanly."""
    _require(FALKOR_PORT, "FalkorDB")
    graph = f"zz_drv525_cancel_{uuid.uuid4().hex[:8]}"
    client = NativeClient(f"falkordb://{HOST}:{FALKOR_PORT}/{graph}", min_idle=1, max_size=1)
    try:
        assert client.execute_sync("RETURN 1 AS n").to_dicts() == [{"n": 1}]
        handle = CancelHandle()

        def _trigger() -> None:
            time.sleep(0.15)
            handle.cancel()

        t = threading.Thread(target=_trigger)
        t.start()
        with pytest.raises(VoyagerError) as exc_info:
            client.execute_sync("UNWIND range(1, 100000000) AS x RETURN count(x)", cancel=handle)
        t.join(timeout=10)
        assert _code(exc_info.value) == "CANCELLED", exc_info.value
        assert client.execute_sync("RETURN 2 AS n").to_dicts() == [{"n": 2}]
    finally:
        client.close()
        try:
            import redis

            redis.Redis(host=HOST, port=FALKOR_PORT).execute_command("GRAPH.DELETE", graph)
        except Exception:
            pass
