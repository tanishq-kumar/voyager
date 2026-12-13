"""Live wildcard projection checks across the supported graph engines.

Builds ``RETURN *`` and ``WITH *, p.age AS age`` with the fluent API, runs the
compiled text through a Voyager Session on Neo4j, Memgraph and FalkorDB, and
runs ``WITH *`` on Apache AGE (``RETURN *`` is ``UNSUPPORTED_FEATURE`` there).
Every fixture uses a ``zz_f156c_`` prefix and is cleaned up.
"""

from __future__ import annotations

import uuid

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import STAR, Field, Mapped, Node, Query, Session, create_bridge

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455

PREFIX = "zz_f156c_"
PERSON_LABEL = f"{PREFIX}WildcardPerson"


class ZzF156cWildcardPerson(Node):
    __label__ = PERSON_LABEL
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


def _seed(session: Session) -> None:
    session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
    for name, age in (("Alice", 30), ("Bob", 40)):
        session.execute(f"CREATE (:{PERSON_LABEL} {{name: '{name}', age: {age}}})")


def _single_return_star() -> Query:
    p = ZzF156cWildcardPerson.alias("p")
    return Query.match(p).return_(STAR).order_by(p.name)


def _single_with_star() -> Query:
    p = ZzF156cWildcardPerson.alias("p")
    return Query.match(p).with_(STAR, age=p.age).return_(STAR).order_by("age")


def _mixed_case_return_star() -> Query:
    a = ZzF156cWildcardPerson.alias("a")
    z = ZzF156cWildcardPerson.alias("Z")
    return Query.match(a).match(z).where(a.name != z.name).return_(STAR)


def _mixed_case_with_star() -> Query:
    a = ZzF156cWildcardPerson.alias("a")
    z = ZzF156cWildcardPerson.alias("Z")
    return Query.match(a).match(z).where(a.name != z.name).with_(STAR, age=a.age).return_(STAR)


def _compiled_columns(query: Query, dialect: str) -> list[str]:
    return [column.name for column in query.compile(dialect).columns]


def _check_cypher_family(session: Session, dialect: str) -> None:
    query = _single_return_star()
    assert _compiled_columns(query, dialect) == ["p"]
    result = session.execute(query)
    assert result.columns == ("p",)
    assert [row["p"]["name"] for row in result.all()] == ["Alice", "Bob"]

    query = _single_with_star()
    assert _compiled_columns(query, dialect) == ["age", "p"]
    result = session.execute(query)
    assert result.columns == ("age", "p")
    assert [(row["age"], row["p"]["name"]) for row in result.all()] == [
        (30, "Alice"),
        (40, "Bob"),
    ]

    query = _mixed_case_return_star()
    assert _compiled_columns(query, dialect) == ["Z", "a"]
    result = session.execute(query)
    assert result.columns == ("Z", "a")
    rows = result.all()
    assert {row["a"]["name"] for row in rows} == {"Alice", "Bob"}
    assert {row["Z"]["name"] for row in rows} == {"Alice", "Bob"}

    query = _mixed_case_with_star()
    assert _compiled_columns(query, dialect) == ["Z", "a", "age"]
    result = session.execute(query)
    assert result.columns == ("Z", "a", "age")
    assert {row["age"] for row in result.all()} == {30, 40}


def test_live_neo4j_wildcard_projections() -> None:
    if not is_port_open(HOST, NEO4J_PORT):
        pytest.skip(f"Neo4j not reachable on {HOST}:{NEO4J_PORT}")

    session = Session(
        f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}",
        dialect="cypher",
        backend="bridge",
    )
    try:
        _seed(session)
        _check_cypher_family(session, "cypher")
    finally:
        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
        session.close()


def test_live_memgraph_wildcard_projections() -> None:
    if not is_port_open(HOST, MEMGRAPH_PORT):
        pytest.skip(f"Memgraph not reachable on {HOST}:{MEMGRAPH_PORT}")

    session = Session(
        f"bolt://{HOST}:{MEMGRAPH_PORT}",
        dialect="memgraph",
        backend="bridge",
    )
    try:
        _seed(session)
        _check_cypher_family(session, "memgraph")
    finally:
        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
        session.close()


def test_live_falkordb_wildcard_projections() -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb = pytest.importorskip("falkordb")

    graph_name = f"{PREFIX}wildcard_{uuid.uuid4().hex[:8]}"
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    session = Session(f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}")
    try:
        _seed(session)
        _check_cypher_family(session, "falkordb")
    finally:
        try:
            session.close()
        finally:
            graph.delete()


def test_live_age_with_star() -> None:
    if not is_port_open(HOST, AGE_PORT):
        pytest.skip(f"Apache AGE not reachable on {HOST}:{AGE_PORT}")
    psycopg = pytest.importorskip("psycopg")

    graph_name = f"{PREFIX}wildcard_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
    raw_conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw_conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{graph_name}', $$ "
                f"CREATE (:{PERSON_LABEL} {{name: 'Alice', age: 30}}), "
                f"(:{PERSON_LABEL} {{name: 'Bob', age: 40}}) $$) AS (res agtype);"
            )

        session = Session(
            bridge=create_bridge(uri),
            dialect="age",
            graph_name=graph_name,
        )
        try:
            p = ZzF156cWildcardPerson.alias("p")
            query = (
                Query.match(p)
                .with_(STAR, age=p.age)
                .return_(name=p.name, age=p.age)
                .order_by("name")
            )
            assert "WITH *" in query.compile("age").statement
            assert _compiled_columns(query, "age") == ["name", "age"]
            result = session.execute(query)
            assert result.columns == ("name", "age")
            assert result.all() == [
                {"name": "Alice", "age": 30},
                {"name": "Bob", "age": 40},
            ]
        finally:
            session.close()
    finally:
        with raw_conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        raw_conn.close()
