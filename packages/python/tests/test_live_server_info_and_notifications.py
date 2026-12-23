"""Live tests for server info, Neo4j notifications, and PostgreSQL NOTICE capture (#399)."""

from __future__ import annotations

import os
import socket

import neo4j
import psycopg
import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncSession,
    ServerInfo,
    Session,
)
from voyager_ogm.bridges import (
    Neo4jBoltBridge,
    PostgresBridge,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
FALKOR_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))

NEO4J_URI = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
MEMGRAPH_URI = f"memgraph://{HOST}:{MEMGRAPH_PORT}"
FALKOR_URI = f"redis://{HOST}:{FALKOR_PORT}/zz_drv399_live"
AGE_URI = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
PG19_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(port: int, name: str) -> None:
    if not _port_open(port):
        pytest.skip(f"{name} is not reachable on {HOST}:{port}")


@pytest.mark.parametrize(
    ("port", "name", "uri", "dialect", "expected_product"),
    [
        (NEO4J_PORT, "Neo4j", NEO4J_URI, "cypher", "Neo4j"),
        (MEMGRAPH_PORT, "Memgraph", MEMGRAPH_URI, "memgraph", "Memgraph"),
        (FALKOR_PORT, "FalkorDB", FALKOR_URI, "falkordb", "FalkorDB"),
        (AGE_PORT, "Apache AGE", AGE_URI, "age", "Apache AGE"),
        (PG19_PORT, "PostgreSQL 19", PG19_URI, "sql_pgq", "PostgreSQL"),
    ],
)
def test_live_native_server_info_all_engines(
    port: int,
    name: str,
    uri: str,
    dialect: str,
    expected_product: str,
) -> None:
    _require(port, name)
    with Session(uri, dialect=dialect, backend="native", pool_size=1) as session:
        info = session.server_info()
        assert isinstance(info, ServerInfo)
        assert info.product == expected_product
        assert info.protocol_version is not None
        if expected_product != "Memgraph":
            assert info.version is not None and len(info.version) > 0


@pytest.mark.asyncio
async def test_live_async_native_server_info_neo4j_and_pg19() -> None:
    _require(NEO4J_PORT, "Neo4j")
    _require(PG19_PORT, "PostgreSQL 19")
    async with AsyncSession(NEO4J_URI, dialect="cypher", backend="native", pool_size=1) as s1:
        info1 = await s1.server_info()
        assert info1.product == "Neo4j"
        assert info1.version is not None
        assert info1.protocol_version is not None
    async with AsyncSession(PG19_URI, dialect="sql_pgq", backend="native", pool_size=1) as s2:
        info2 = await s2.server_info()
        assert info2.product == "PostgreSQL"
        assert info2.version is not None and info2.version.startswith("19")
        assert info2.protocol_version == "3.0"


def test_live_neo4j_deprecated_or_performance_warning_produces_notification() -> None:
    _require(NEO4J_PORT, "Neo4j")
    query = "EXPLAIN MATCH (a:ZzDrv399MissingA), (b:ZzDrv399MissingB) RETURN id(a) AS aid, b"
    with Session(NEO4J_URI, dialect="cypher", backend="native", pool_size=1) as session:
        res = session.execute(query)
        notifs = res.summary.notifications
        assert len(notifs) >= 1
        assert any(
            "CartesianProduct" in n.code
            or "Deprecation" in n.code
            or "UnknownLabel" in n.code
            or "PERFORMANCE" == (n.category or "")
            or "DEPRECATION" == (n.category or "")
            for n in notifs
        )
        assert all(n.title and n.description and n.severity for n in notifs)

    with neo4j.GraphDatabase.driver(
        f"bolt://{HOST}:{NEO4J_PORT}", auth=("neo4j", "voyagerpass123")
    ) as drv:
        with Session(bridge=Neo4jBoltBridge(drv), dialect="cypher") as bridge_session:
            b_info = bridge_session.server_info()
            assert b_info.product == "Neo4j"
            assert b_info.version is not None
            b_res = bridge_session.execute(query)
            assert len(b_res.summary.notifications) >= 1


def test_live_postgres19_and_age_raise_notice_produces_notification() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    notice_sql = "DO $$ BEGIN RAISE NOTICE 'zz_drv399_live_notice %', 42; END $$;"
    with Session(PG19_URI, dialect="sql_pgq", backend="native", pool_size=1) as session:
        res = session.execute(notice_sql)
        notifs = res.summary.notifications
        assert len(notifs) == 1
        assert notifs[0].severity == "NOTICE"
        assert notifs[0].code == "00000"
        assert "zz_drv399_live_notice 42" in notifs[0].description

    with psycopg.connect(PG19_URI, autocommit=True) as conn:
        with Session(bridge=PostgresBridge(conn), dialect="sql_pgq") as bridge_session:
            b_info = bridge_session.server_info()
            assert b_info.product == "PostgreSQL"
            assert b_info.version is not None
            b_res = bridge_session.execute(notice_sql)
            assert len(b_res.summary.notifications) == 1
            assert "zz_drv399_live_notice 42" in b_res.summary.notifications[0].description

    if _port_open(AGE_PORT):
        with Session(AGE_URI, dialect="age", backend="native", pool_size=1) as age_session:
            age_res = age_session.execute(notice_sql)
            assert len(age_res.summary.notifications) == 1
            assert "zz_drv399_live_notice 42" in age_res.summary.notifications[0].description


def test_live_neo4j_and_pg19_bridge_stream_capture_notifications() -> None:
    """Streaming on Neo4jBoltBridge and PostgresBridge captures summary notifications/notices."""
    _require(NEO4J_PORT, "Neo4j")
    query = "EXPLAIN MATCH (a:ZzDrv525MissingA), (b:ZzDrv525MissingB) RETURN id(a) AS aid, b"
    with neo4j.GraphDatabase.driver(
        f"bolt://{HOST}:{NEO4J_PORT}", auth=("neo4j", "voyagerpass123")
    ) as drv:
        with Session(bridge=Neo4jBoltBridge(drv), dialect="cypher") as bridge_session:
            with bridge_session.stream(query, fetch_size=10) as stream:
                _ = list(stream)
            assert stream.summary is not None
            assert len(stream.summary.notifications) >= 1

    _require(PG19_PORT, "PostgreSQL 19")
    with psycopg.connect(PG19_URI, autocommit=False) as conn:
        with conn.cursor() as cur:
            cur.execute(
                "CREATE OR REPLACE FUNCTION pg_temp.zz_drv525_emit_notice(v int) "
                "RETURNS int LANGUAGE plpgsql AS $$ "
                "BEGIN RAISE NOTICE 'zz_drv525_stream_notice %', v; RETURN v; END; $$;"
            )
        conn.commit()
        with Session(bridge=PostgresBridge(conn), dialect="sql_pgq") as pg_sess:
            with pg_sess.transaction() as tx:
                with tx.stream(
                    "SELECT pg_temp.zz_drv525_emit_notice(i) AS v FROM generate_series(1, 2) AS i",
                    fetch_size=1,
                ) as pg_stream:
                    rows = [row for batch in pg_stream for row in batch]
                assert rows == [{"v": 1}, {"v": 2}]
                assert pg_stream.summary is not None
                assert any(
                    "zz_drv525_stream_notice" in n.description
                    for n in pg_stream.summary.notifications
                ), pg_stream.summary.notifications
