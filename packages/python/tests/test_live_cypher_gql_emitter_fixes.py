"""Live regression checks for the Cypher / ISO GQL emitter fixes.

Covers `fn.power` producing the infix `^` operator those engines accept, and the
FalkorDB `EXISTS { MATCH ... }` rejection (FalkorDB implements openCypher 9 and
has no existential subquery block). Uses `zz`-prefixed labels, graphs and names,
and drops everything it creates.
"""

from __future__ import annotations

import json
import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import Node, Query, Session, fn

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455

PERSON_LABEL = "ZzBhB2Person"
KNOWS_TYPE = "ZZ_BH_B2_KNOWS"


class ZzBhB2Person(Node):
    __label__ = PERSON_LABEL
    name: str
    age: int


def _tag() -> str:
    return uuid.uuid4().hex[:8]


def _power_query() -> Query:
    p = ZzBhB2Person.alias("p")
    return Query.match(p).return_(v=fn.power(p.age, 2))


def _exists_query() -> Query:
    p1 = ZzBhB2Person.alias("p1")
    p2 = ZzBhB2Person.alias("p2")
    sub = Query.match(p1).to(KNOWS_TYPE).node(p2)
    return Query.match(p1).where(fn.exists(sub)).return_(a=p1.name)


def _assert_power_row(row: dict[str, Any], tag: str) -> None:
    assert row["v"] == 9, f"power(3, 2) on {tag} returned {row['v']!r}"


def test_live_neo4j_power_uses_caret() -> None:
    if not is_port_open(HOST, NEO4J_PORT):
        pytest.skip(f"Neo4j not reachable on {HOST}:{NEO4J_PORT}")

    tag = _tag()
    uri = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
    session = Session(uri, dialect="neo4j", backend="bridge")
    try:
        session.execute(
            f"CREATE (a:{PERSON_LABEL} {{name: 'a-{tag}', age: 3}})"
            f"-[:{KNOWS_TYPE}]->(b:{PERSON_LABEL} {{name: 'b-{tag}', age: 3}})"
        )
        _assert_power_row(session.execute(_power_query())[0], tag)
        # `EXISTS { MATCH ... }` must keep working on Neo4j.
        assert session.execute(_exists_query())[0]["a"] == f"a-{tag}"
    finally:
        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
        session.close()


def test_live_memgraph_power_uses_caret() -> None:
    if not is_port_open(HOST, MEMGRAPH_PORT):
        pytest.skip(f"Memgraph not reachable on {HOST}:{MEMGRAPH_PORT}")

    tag = _tag()
    uri = f"bolt://{HOST}:{MEMGRAPH_PORT}"
    session = Session(uri, dialect="memgraph", backend="bridge")
    try:
        session.execute(
            f"CREATE (a:{PERSON_LABEL} {{name: 'a-{tag}', age: 3}})"
            f"-[:{KNOWS_TYPE}]->(b:{PERSON_LABEL} {{name: 'b-{tag}', age: 3}})"
        )
        _assert_power_row(session.execute(_power_query())[0], tag)
        assert session.execute(_exists_query())[0]["a"] == f"a-{tag}"
    finally:
        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
        session.close()


def test_live_falkordb_power_and_exists_rejection() -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb: Any = pytest.importorskip("falkordb")
    redis_exceptions = pytest.importorskip("redis.exceptions")
    from voyager_ogm.bridges.falkordb import FalkorDBBridge

    tag = _tag()
    graph_name = f"zz_bh_b2_{tag}"
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    session = Session(bridge=FalkorDBBridge(graph, graph_name=graph_name), dialect="falkordb")
    try:
        session.execute(
            f"CREATE (a:{PERSON_LABEL} {{name: 'a-{tag}', age: 3}})"
            f"-[:{KNOWS_TYPE}]->(b:{PERSON_LABEL} {{name: 'b-{tag}', age: 3}})"
        )
        _assert_power_row(session.execute(_power_query())[0], tag)

        # The compiler knows the FalkorDB target and rejects the construct it
        # cannot parse, instead of emitting `EXISTS { ... }`.
        with pytest.raises(ValueError, match="falkordb"):
            _exists_query().compile("falkordb")

        # Confirm the emitted Cypher 5 block really is rejected by FalkorDB: the
        # same statement compiled for generic `cypher` fails server-side.
        unsupported = _exists_query().compile("cypher").statement
        with pytest.raises(redis_exceptions.ResponseError):
            session.execute(unsupported)
    finally:
        session.close()
        try:
            graph.delete()
        except Exception:
            pass


def test_live_age_power_uses_caret() -> None:
    if not is_port_open(HOST, AGE_PORT):
        pytest.skip(f"Apache AGE not reachable on {HOST}:{AGE_PORT}")
    psycopg = pytest.importorskip("psycopg")

    tag = _tag()
    graph_name = f"zz_bh_b2_{tag}"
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
            cur.execute("CREATE EXTENSION IF NOT EXISTS age;")
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
            cur.execute(
                f"""
                SELECT * FROM ag_catalog.cypher('{graph_name}', $$
                    CREATE (a:{PERSON_LABEL} {{name: 'a-{tag}', age: 3}})
                          -[:{KNOWS_TYPE}]->
                          (b:{PERSON_LABEL} {{name: 'b-{tag}', age: 3}})
                $$) AS (a ag_catalog.agtype);
                """
            )

            def run(compiled: Any) -> list[Any]:
                params: tuple[Any, ...] = (
                    (json.dumps(compiled.parameters),) if compiled.parameters else ()
                )
                cur.execute(compiled.statement, params)
                return cur.fetchall()

            rows = run(_power_query().compile("age", graph_name=graph_name))
            assert "9" in str(rows[0][0]), f"power(3, 2) on AGE returned {rows[0][0]!r}"

            exists_rows = run(_exists_query().compile("age", graph_name=graph_name))
            assert f"a-{tag}" in str(exists_rows[0][0])
    finally:
        with conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        conn.close()
