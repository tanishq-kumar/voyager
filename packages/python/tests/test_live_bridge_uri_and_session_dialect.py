"""Live integration checks for BH-07, BH-12, and BH-13 against AGE, PG19, and Memgraph."""

from __future__ import annotations

import os
import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import AsyncSession, Field, Mapped, Node, Query, Session, create_bridge

pytestmark = pytest.mark.live

HOST = get_test_host()
AGE_PORT = 5455
PG19_PORT = 5456
MEMGRAPH_PORT = 7688


class ZzBhB3Person(Node):
    __label__ = "ZzBhB3Person"

    id: Mapped[int] = Field(primary_key=True)
    name: str
    age: int


def _unique_name(prefix: str) -> str:
    return f"zz_{prefix}_{os.getpid()}_{uuid.uuid4().hex[:8]}"


def test_live_bh07_age_modulo_via_postgres_bridge() -> None:
    """BH-07: modulo % inside AGE Cypher body succeeds through PostgresBridge."""
    if not is_port_open(HOST, AGE_PORT, timeout=1.0):
        pytest.skip(f"Apache AGE not reachable on {HOST}:{AGE_PORT}")
    pytest.importorskip("psycopg")

    graph = _unique_name("age_mod")
    uri = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph?graph={graph}"
    bridge = create_bridge(uri)
    try:
        with bridge.conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        session = Session(bridge=bridge)
        assert session.dialect == "age"
        p_create = ZzBhB3Person(id=1, name="Alice", age=25)
        session.execute(Query.create(p_create, variable="p").return_(ZzBhB3Person.alias("p").name))

        p = ZzBhB3Person.alias("p")
        rows = session.execute(Query.match(p).return_(m=(p.age % 10))).records
        assert len(rows) == 1
        assert rows[0]["m"] == 5
    finally:
        try:
            with bridge.conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            bridge.close()


def test_live_bh12_age_and_pg19_default_dialects() -> None:
    """BH-12: age:// and postgresql:// sessions run compiled Query without passing dialect."""
    pytest.importorskip("psycopg")

    # 1. Apache AGE via create_bridge("age://...")
    if not is_port_open(HOST, AGE_PORT, timeout=1.0):
        pytest.skip(f"Apache AGE not reachable on {HOST}:{AGE_PORT}")
    age_graph = _unique_name("age_def")
    age_uri = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph?graph={age_graph}"
    age_bridge = create_bridge(age_uri)
    try:
        with age_bridge.conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.create_graph(%s);", (age_graph,))
        age_session = Session(bridge=age_bridge)
        assert age_session.dialect == "age"
        p_create = ZzBhB3Person(id=1, name="Alice", age=30)
        age_session.execute(
            Query.create(p_create, variable="p").return_(ZzBhB3Person.alias("p").name)
        )
        p = ZzBhB3Person.alias("p")
        res = age_session.execute(Query.match(p).return_(p.name)).records
        assert res == [{"name": "Alice"}]
    finally:
        try:
            with age_bridge.conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (age_graph,))
        finally:
            age_bridge.close()

    # 2. PostgreSQL 19 SQL/PGQ via create_bridge("postgresql://...")
    if not is_port_open(HOST, PG19_PORT, timeout=1.0):
        pytest.skip(f"PostgreSQL 19 not reachable on {HOST}:{PG19_PORT}")
    pg_graph = _unique_name("pg19_def")
    pg_table = _unique_name("pg19_tbl")
    pg_uri = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"
    pg_bridge = create_bridge(pg_uri)
    try:
        with pg_bridge.conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {pg_table} (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(f"INSERT INTO {pg_table} VALUES (1, 'Bob', 40)")
            cur.execute(
                f"CREATE PROPERTY GRAPH {pg_graph} "
                f"VERTEX TABLES ({pg_table} KEY (id) LABEL {pg_table} PROPERTIES (id, name, age))"
            )

        class ZzPg19Node(Node):
            __label__ = pg_table
            id: Mapped[int] = Field(primary_key=True)
            name: str
            age: int

        pg_session = Session(bridge=pg_bridge, graph_name=pg_graph)
        assert pg_session.dialect == "sql_pgq"
        n = ZzPg19Node.alias("n")
        pg_rows = pg_session.execute(Query.match(n).return_(n.name)).records
        assert pg_rows == [{"name": "Bob"}]
    finally:
        try:
            with pg_bridge.conn.cursor() as cur:
                cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {pg_graph}")
                cur.execute(f"DROP TABLE IF EXISTS {pg_table}")
        finally:
            pg_bridge.close()


@pytest.mark.asyncio
async def test_live_bh13_memgraph_uri_sync_and_async() -> None:
    """BH-13: create_bridge('memgraph://...') connects and queries Memgraph (sync & async)."""
    if not is_port_open(HOST, MEMGRAPH_PORT, timeout=1.0):
        pytest.skip(f"Memgraph not reachable on {HOST}:{MEMGRAPH_PORT}")
    pytest.importorskip("neo4j")

    uri = f"memgraph://{HOST}:{MEMGRAPH_PORT}"
    sync_bridge = create_bridge(uri)
    try:
        sync_session = Session(bridge=sync_bridge)
        rows = sync_session.execute("RETURN 42 AS answer").records
        assert rows == [{"answer": 42}]
    finally:
        sync_bridge.close()

    async_bridge: Any = create_bridge(uri, is_async=True)
    try:
        async_session = AsyncSession(bridge=async_bridge)
        arows = (await async_session.execute("RETURN 99 AS answer")).records
        assert arows == [{"answer": 99}]
    finally:
        await async_bridge.close()
