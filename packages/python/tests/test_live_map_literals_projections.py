"""Live map-literal and map-projection checks across every supported engine.

Each test compiles the query with the fluent API and runs Voyager's compiled text
through a Voyager Session. An unreachable engine is skipped unless
``VOYAGER_LIVE_REQUIRED=1``. Every fixture uses a ``zz_d152_`` prefix and is
removed in ``finally``.
"""

from __future__ import annotations

import json
import os
import socket
import uuid
from typing import Any

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    Session,
    VoyagerError,
    col,
    create_bridge,
    fn,
    map_,
    node,
    relationship,
)

pytestmark = pytest.mark.live

HOST = "127.0.0.1"
PW = "voyagerpass123"
NEO4J_PORT = 7687
NEO4J_2026_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PG19_PORT = 5456

PREFIX = "zz_d152_"
LABEL = f"{PREFIX}MapProbe"
REL = f"{PREFIX}MAP_REL"


@node(label=LABEL)
class ZzD152MapProbe(Node):
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


@relationship(type_name=REL)
class ZzD152MapRel(Relationship):
    w: Mapped[int] = Field()


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(port: int, label: str) -> None:
    if _reachable(port):
        return
    message = f"{label} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _seed(session: Session) -> None:
    session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
    session.execute(
        f"CREATE (:{LABEL} {{name: 'a', age: 1}})"
        f"-[:{REL} {{w: 2}}]->(:{LABEL} {{name: 'b', age: 2}})"
    )


def _literal_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return (
        Query.match(p)
        .where(p.name == "a")
        .return_(
            m=map_(
                {
                    "name": p.name,
                    "age": p.age,
                    "nested": map_({"x": 1}),
                    "none": None,
                }
            )
        )
    )


def _projection_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return (
        Query.match(p).where(p.name == "a").return_(m=p.project("name", "age", doubled=p.age * 2))
    )


def _all_properties_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return Query.match(p).where(p.name == "a").return_(m=p.project("name", all_properties=True))


def _relationship_query(*, all_properties: bool = True) -> Query:
    p = ZzD152MapProbe.alias("p")
    r = ZzD152MapRel.alias("r")
    return (
        Query.match(p)
        .to(ZzD152MapRel, var="r")
        .node(ZzD152MapProbe.alias("q"))
        .where(p.name == "a")
        .return_(m=r.project("w", all_properties=all_properties))
    )


def _with_map_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return (
        Query.match(p)
        .where(p.name == "a")
        .with_(p, m=p.project("name"))
        .return_(name=p.name, m=col("m"))
    )


def _collection_map_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return (
        Query.match(p)
        .where(p.name == "a")
        .return_(
            m=map_(
                {
                    "empty_list": [],
                    "ints": [1, 2],
                    "mixed": [1, "a"],
                    "nulls": ["a", None],
                    "empty_map": {},
                    "one_map": {"x": 1},
                    "nested": {"x": [1, {"y": 2}]},
                }
            )
        )
    )


def _list_comprehension_map_query() -> Query:
    from voyager_ogm.expressions import ident, list_comprehension

    p = ZzD152MapProbe.alias("p")
    return Query.match(p).return_(
        m=map_(
            {
                "c": fn.count(p),
                "xs": list_comprehension("x", [1, 2], map_expr=ident("x")),
            }
        )
    )


def _aggregation_expression_map_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return (
        Query.match(p)
        .where(p.name == "a")
        .return_(
            m=map_(
                {
                    "c": p.count(),
                    "xs": p.name.collect(),
                    "total": p.age.sum(),
                }
            )
        )
    )


def _pure_aggregate_query(*, empty: bool = False) -> Query:
    p = ZzD152MapProbe.alias("p")
    query = Query.match(p)
    if empty:
        query = query.where(p.name == "zz_d152_missing")
    return query.return_(m=map_({"c": fn.count(p), "s": fn.sum(p.age)}))


def _aggregate_constant_query(*, empty: bool = False) -> Query:
    p = ZzD152MapProbe.alias("p")
    query = Query.match(p)
    if empty:
        query = query.where(p.name == "zz_d152_missing")
    return query.return_(m=map_({"c": fn.count(p), "k": 1}))


def _mixed_aggregate_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return Query.match(p).return_(m=map_({"name": p.name, "total": fn.sum(p.age)}))


def _optional_null_projection_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    q = ZzD152MapProbe.alias("q")
    return (
        Query.match(p)
        .where(p.name == "b")
        .optional_match(p)
        .to(ZzD152MapRel, var="r")
        .node(q)
        .return_(pm=p.project("name"), qm=q.project("name"))
    )


def _map_predicate_query() -> Query:
    p = ZzD152MapProbe.alias("p")
    return Query.match(p).where(map_({"a": p.name}) == map_({"a": "a"})).return_(n=p.name)


def _value_map(value: Any) -> dict[str, Any]:
    """Normalises a Session map value, including DuckDB's JSON text."""
    if isinstance(value, str):
        decoded = json.loads(value)
        assert isinstance(decoded, dict)
        return decoded
    assert isinstance(value, dict)
    return value


def _check_cypher_maps(session: Session, dialect: str, graph_name: str | None = None) -> None:
    def compiled(query: Query):
        return query.compile(dialect, graph_name=graph_name)

    literal = session.execute(compiled(_literal_query())).all()
    assert len(literal) == 1
    assert _value_map(literal[0]["m"]) == {
        "name": "a",
        "age": 1,
        "nested": {"x": 1},
        "none": None,
    }

    projection = session.execute(compiled(_projection_query())).all()
    assert [_value_map(row["m"]) for row in projection] == [{"name": "a", "age": 1, "doubled": 2}]

    all_properties = session.execute(compiled(_all_properties_query())).all()
    assert [_value_map(row["m"]) for row in all_properties] == [{"name": "a", "age": 1}]

    relationship = session.execute(compiled(_relationship_query())).all()
    assert [_value_map(row["m"]) for row in relationship] == [{"w": 2}]

    with_map = session.execute(compiled(_with_map_query())).all()
    assert [(row["name"], _value_map(row["m"])) for row in with_map] == [("a", {"name": "a"})]

    aggregate = session.execute(compiled(_pure_aggregate_query())).all()
    assert [_value_map(row["m"]) for row in aggregate] == [{"c": 2, "s": 3}]
    empty_aggregate = session.execute(compiled(_pure_aggregate_query(empty=True))).all()
    # Apache AGE's sum over no rows is null; the other Cypher engines return 0.
    empty_sum = None if dialect == "age" else 0
    assert [_value_map(row["m"]) for row in empty_aggregate] == [{"c": 0, "s": empty_sum}]

    empty_aggregate_constant = session.execute(
        compiled(_aggregate_constant_query(empty=True))
    ).all()
    if dialect == "memgraph":
        # Memgraph treats the constant next to the aggregate as a grouping key.
        assert [_value_map(row["m"]) for row in empty_aggregate_constant] == []
    else:
        assert [_value_map(row["m"]) for row in empty_aggregate_constant] == [{"c": 0, "k": 1}]

    comprehension = session.execute(compiled(_list_comprehension_map_query())).all()
    assert [_value_map(row["m"]) for row in comprehension] == [{"c": 2, "xs": [1, 2]}]

    aggregation_expression = session.execute(compiled(_aggregation_expression_map_query())).all()
    assert [_value_map(row["m"]) for row in aggregation_expression] == [
        {"c": 1, "xs": ["a"], "total": 1}
    ]
    with pytest.raises(VoyagerError) as error:
        compiled(_mixed_aggregate_query())
    assert error.value.code == "UNSUPPORTED_FEATURE"
    assert "implicit grouping key" in str(error.value)

    optional = session.execute(compiled(_optional_null_projection_query())).all()
    assert len(optional) == 1
    assert _value_map(optional[0]["pm"]) == {"name": "b"}
    if dialect == "age":
        # Apache AGE returns an empty map for a projection over a null target.
        assert _value_map(optional[0]["qm"]) == {}
    else:
        assert optional[0]["qm"] is None


def _check_sql_maps(session: Session, dialect: str, graph_name: str) -> None:
    literal = session.execute(_literal_query().compile(dialect, graph_name=graph_name)).all()
    assert len(literal) == 1
    assert _value_map(literal[0]["m"]) == {
        "name": "a",
        "age": 1,
        "nested": {"x": 1},
        "none": None,
    }

    projection = session.execute(_projection_query().compile(dialect, graph_name=graph_name)).all()
    assert [_value_map(row["m"]) for row in projection] == [{"name": "a", "age": 1, "doubled": 2}]

    relationship = session.execute(
        _relationship_query(all_properties=False).compile(dialect, graph_name=graph_name)
    ).all()
    assert [_value_map(row["m"]) for row in relationship] == [{"w": 2}]

    p = ZzD152MapProbe.alias("p")
    aggregate = (
        Query.match(p)
        .where(p.name == "a")
        .return_(m=map_({"name": p.name, "total": fn.sum(p.age)}))
    )
    aggregate_rows = session.execute(aggregate.compile(dialect, graph_name=graph_name)).all()
    assert [_value_map(row["m"]) for row in aggregate_rows] == [{"name": "a", "total": 1}]

    predicate = session.execute(
        _map_predicate_query().compile(dialect, graph_name=graph_name)
    ).all()
    assert [row["n"] for row in predicate] == ["a"]

    collection = session.execute(
        _collection_map_query().compile(dialect, graph_name=graph_name)
    ).all()
    assert [_value_map(row["m"]) for row in collection] == [
        {
            "empty_list": [],
            "ints": [1, 2],
            "mixed": [1, "a"],
            "nulls": ["a", None],
            "empty_map": {},
            "one_map": {"x": 1},
            "nested": {"x": [1, {"y": 2}]},
        }
    ]

    aggregation_expression = session.execute(
        _aggregation_expression_map_query().compile(dialect, graph_name=graph_name)
    ).all()
    assert [_value_map(row["m"]) for row in aggregation_expression] == [
        {"c": 1, "xs": ["a"], "total": 1}
    ]

    empty_aggregate_constant = session.execute(
        _aggregate_constant_query(empty=True).compile(dialect, graph_name=graph_name)
    ).all()
    # SQL/PGQ and DuckPGQ group by the constant, so nothing matches and no row is returned.
    assert [_value_map(row["m"]) for row in empty_aggregate_constant] == []


def _run_bolt_test(port: int, dialect: str, label: str) -> None:
    _skip_or_fail(port, label)
    auth = "neo4j:voyagerpass123@" if port in (NEO4J_PORT, NEO4J_2026_PORT) else ""
    session = Session(
        f"bolt://{auth}{HOST}:{port}",
        dialect=dialect,
        backend="bridge",
    )
    try:
        _seed(session)
        _check_cypher_maps(session, dialect)
    finally:
        session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
        session.close()


def test_live_neo4j_maps() -> None:
    _run_bolt_test(NEO4J_PORT, "cypher", "Neo4j 5.26")


def test_live_neo4j_2026_maps() -> None:
    _run_bolt_test(NEO4J_2026_PORT, "cypher", "Neo4j 2026.04")


def test_live_memgraph_maps() -> None:
    _run_bolt_test(MEMGRAPH_PORT, "memgraph", "Memgraph")


def test_live_falkordb_maps() -> None:
    _skip_or_fail(FALKORDB_PORT, "FalkorDB")
    falkordb = pytest.importorskip("falkordb")
    graph_name = f"{PREFIX}maps_{uuid.uuid4().hex[:8]}"
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    session = Session(f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}")
    try:
        _seed(session)
        _check_cypher_maps(session, "falkordb")
    finally:
        session.close()
        graph.delete()


def test_live_age_maps() -> None:
    _skip_or_fail(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph_name = f"{PREFIX}maps_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{AGE_PORT}/voyager_graph"
    raw_conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw_conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{graph_name}', $$ "
                f"CREATE (:{LABEL} {{name: 'a', age: 1}})"
                f"-[:{REL} {{w: 2}}]->(:{LABEL} {{name: 'b', age: 2}}) $$) AS (res agtype);"
            )
        session = Session(bridge=create_bridge(uri), dialect="age", graph_name=graph_name)
        try:
            _check_cypher_maps(session, "age", graph_name)
        finally:
            session.close()
    finally:
        with raw_conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        raw_conn.close()


def test_live_pg19_maps() -> None:
    _skip_or_fail(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    person = f"{PREFIX}map_person_{suffix}"
    rel = f"{PREFIX}map_rel_{suffix}"
    graph_name = f"{PREFIX}map_graph_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{PG19_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {person} (id BIGINT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(
                f"CREATE TABLE {rel} (id BIGINT PRIMARY KEY, src BIGINT, dst BIGINT, w INTEGER)"
            )
            cur.execute(f"INSERT INTO {person} VALUES (1, 'a', 1), (2, 'b', 2)")
            cur.execute(f"INSERT INTO {rel} VALUES (1, 1, 2, 2)")
            cur.execute(
                f"CREATE PROPERTY GRAPH {graph_name} "
                f'VERTEX TABLES ({person} KEY (id) LABEL "{LABEL}" PROPERTIES (id, name, age)) '
                f"EDGE TABLES ({rel} KEY (id) SOURCE KEY (src) REFERENCES {person} (id) "
                f'DESTINATION KEY (dst) REFERENCES {person} (id) LABEL "{REL}" PROPERTIES (id, w))'
            )
        session = Session(
            uri,
            dialect="sql_pgq",
            backend="native",
            graph_name=graph_name,
            pool_size=1,
        )
        try:
            _check_sql_maps(session, "sql_pgq", graph_name)
        finally:
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph_name}")
            cur.execute(f"DROP TABLE IF EXISTS {rel}")
            cur.execute(f"DROP TABLE IF EXISTS {person}")
        conn.close()


def test_live_duckpgq_maps() -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as error:
        con.close()
        pytest.skip(f"duckpgq extension not available: {error}")

    suffix = uuid.uuid4().hex[:8]
    person = f"{PREFIX}duck_person_{suffix}"
    rel = f"{PREFIX}duck_rel_{suffix}"
    graph_name = f"{PREFIX}duck_graph_{suffix}"
    try:
        con.execute(f"CREATE TABLE {person} (id BIGINT PRIMARY KEY, name VARCHAR, age INTEGER)")
        con.execute(
            f"CREATE TABLE {rel} (id BIGINT PRIMARY KEY, src BIGINT, dst BIGINT, w INTEGER)"
        )
        con.execute(f"INSERT INTO {person} VALUES (1, 'a', 1), (2, 'b', 2)")
        con.execute(f"INSERT INTO {rel} VALUES (1, 1, 2, 2)")
        con.execute(
            f"CREATE PROPERTY GRAPH {graph_name} "
            f'VERTEX TABLES ({person} LABEL "{LABEL}") '
            f"EDGE TABLES ({rel} SOURCE KEY (src) REFERENCES {person} (id) "
            f'DESTINATION KEY (dst) REFERENCES {person} (id) LABEL "{REL}")'
        )
        session = Session(bridge=con, dialect="duckpgq")
        _check_sql_maps(session, "duckpgq", graph_name)
    finally:
        con.close()
