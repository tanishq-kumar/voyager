"""Live multi-stage pipelines built and compiled by Voyager on every graph engine.

Every case is constructed with the fluent :class:`Query` builder, compiled for the
session's own dialect, and then executed. Hand-written Cypher is used only to seed
and clean up the fixtures.
"""

from __future__ import annotations

import socket
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest
from voyager_ogm import (
    CompiledQuery,
    Field,
    Node,
    Query,
    Relationship,
    Session,
    VoyagerError,
    col,
    compile_query_from_spec,
    fn,
    node,
    relationship,
)
from voyager_ogm.models import reset_alias_counters

pytestmark = pytest.mark.live

HOST = "127.0.0.1"
NEO4J5_PORT = 7687
NEO4J26_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PASSWORD = "voyagerpass123"

LABEL = "zz_f1542_Person"
REL = "zz_f1542_KNOWS"


@node(label=LABEL)
class LivePipelinePerson(Node):
    """Person node used by the pipeline cases."""

    name = Field()
    age = Field()
    city = Field()


@relationship(type_name=REL)
class LivePipelineKnows(Relationship):
    """Relationship type used by the pipeline cases."""


# Dialect used for each engine session. Neo4j 2026 speaks Cypher 25.
ENGINE_DIALECT = {
    "neo4j5": "cypher",
    "neo4j26": "cypher_25",
    "memgraph": "cypher",
    "falkordb": "falkordb",
    "age": "age",
}

SEED_CYPHER = (
    f"CREATE (a:{LABEL} {{name: 'Alice', age: 30, city: 'A'}}), "
    f"(b:{LABEL} {{name: 'Bob', age: 25, city: 'B'}}), "
    f"(c:{LABEL} {{name: 'Carol', age: 35, city: 'A'}}), "
    f"(a)-[:{REL}]->(b), (a)-[:{REL}]->(c), (b)-[:{REL}]->(c)"
)

# Query Spec cannot interleave MATCH/WITH/MATCH because each clause kind has its
# own top-level array; it can still express an UNWIND + WITH + WHERE + ORDER/LIMIT
# pipeline, so that shape is exercised through a spec dict as well.
SPEC_WITH_WHERE_ORDER_LIMIT: dict[str, Any] = {
    "spec_version": 1,
    "unwinds": [["values", "i"]],
    "with_clauses": [
        {
            "projections": [["expr", ["ident", "i"], None]],
            "where": ["bin", "gt", ["ident", "i"], ["lit", 5]],
            "order_by": [[["ident", "i"], True]],
            "limit": 2,
        }
    ],
    "projections": [["expr", ["fn", "collect", [["ident", "i"]]], "value"]],
}


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _age_sql(graph: str, cypher: str, columns: tuple[str, ...]) -> str:
    projection = ", ".join(f'"{name}" agtype' for name in columns)
    return f"SELECT * FROM ag_catalog.cypher('{graph}', $$ {cypher} $$) AS ({projection});"


@contextmanager
def _session(engine: str) -> Iterator[tuple[Session, str | None]]:
    """Yields a session and, for AGE, the graph name used by its compiled SQL."""
    dialect = ENGINE_DIALECT[engine]
    if engine == "neo4j5":
        if not _port_open(NEO4J5_PORT):
            pytest.skip(f"Neo4j 5 is not reachable on {HOST}:{NEO4J5_PORT}")
        session = Session(
            f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J5_PORT}",
            dialect=dialect,
            backend="native",
        )
        try:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "neo4j26":
        if not _port_open(NEO4J26_PORT):
            pytest.skip(f"Neo4j 2026.04 is not reachable on {HOST}:{NEO4J26_PORT}")
        session = Session(
            f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J26_PORT}",
            dialect=dialect,
            backend="native",
        )
        try:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "memgraph":
        if not _port_open(MEMGRAPH_PORT):
            pytest.skip(f"Memgraph is not reachable on {HOST}:{MEMGRAPH_PORT}")
        session = Session(f"bolt://{HOST}:{MEMGRAPH_PORT}", dialect=dialect, backend="native")
        try:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "falkordb":
        if not _port_open(FALKORDB_PORT):
            pytest.skip(f"FalkorDB is not reachable on {HOST}:{FALKORDB_PORT}")
        redis = pytest.importorskip("redis")
        graph = f"zz_f1542_pipeline_{uuid.uuid4().hex[:8]}"
        session = Session(
            f"falkordb://{HOST}:{FALKORDB_PORT}/{graph}",
            dialect=dialect,
            backend="native",
        )
        try:
            yield session, None
        finally:
            session.close()
            client = redis.Redis(host=HOST, port=FALKORDB_PORT)
            try:
                client.execute_command("GRAPH.DELETE", graph)
            except redis.ResponseError:
                pass
    elif engine == "age":
        if not _port_open(AGE_PORT):
            pytest.skip(f"Apache AGE is not reachable on {HOST}:{AGE_PORT}")
        psycopg = pytest.importorskip("psycopg")
        graph = f"zz_f1542_pipeline_{uuid.uuid4().hex[:8]}"
        uri = f"postgresql://postgres:{PASSWORD}@{HOST}:{AGE_PORT}/voyager_graph"
        conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
        try:
            with conn.cursor() as cur:
                cur.execute("LOAD 'age';")
                cur.execute('SET search_path = ag_catalog, "$user", public;')
                cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            session = Session(uri, dialect=dialect, graph_name=graph, backend="native")
            try:
                yield session, graph
            finally:
                session.close()
        finally:
            with conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
            conn.close()
    else:
        raise AssertionError(f"unknown engine {engine}")


def _seed(session: Session, graph: str | None) -> None:
    statement = _age_sql(graph, SEED_CYPHER, ("result",)) if graph is not None else SEED_CYPHER
    session.execute(statement).all()


def _build_cases() -> list[tuple[str, Query, dict[str, Any], list[dict[str, Any]]]]:
    """Builds every pipeline case through the fluent Query API."""
    a = LivePipelinePerson.alias("a")
    b = LivePipelinePerson.alias("b")
    c = LivePipelinePerson.alias("c")

    match_with_aggregate_match = (
        Query.match(a)
        .to(LivePipelineKnows, "k")
        .node(b)
        .with_(a, degree=b.count())
        .where(col("degree") >= 2)
        .match(a)
        .to(LivePipelineKnows, "k2")
        .node(c)
        .return_(name=a.name, target=c.name)
        .order_by(c.name)
    )

    with_where_order_limit = (
        Query.unwind("values", "i")
        .with_("i")
        .where(col("i") > 5)
        .order_by("i")
        .limit(2)
        .return_(value=fn.collect(col("i")))
    )

    match_with_unwind = (
        Query.match(a)
        .where(a.name == "Alice")
        .with_(a)
        .unwind("extras", "x")
        .return_(name=a.name, x=col("x"))
        .order_by("x")
    )

    optional_match_after_with = (
        Query.match(a)
        .with_(a)
        .optional_match(a)
        .to(LivePipelineKnows, "k")
        .node(b)
        .return_(name=a.name, friend=b.name)
        .order_by("name")
        .order_by("friend")
    )

    mutation_after_with = (
        Query.match(a)
        .with_(a)
        .where(a.name == "Alice")
        .set(a.city == "Z")
        .return_(name=a.name, city=a.city)
    )

    return [
        (
            "match-with-aggregate-match",
            match_with_aggregate_match,
            {},
            [
                {"name": "Alice", "target": "Bob"},
                {"name": "Alice", "target": "Carol"},
            ],
        ),
        (
            "with-where-order-limit",
            with_where_order_limit,
            {"values": list(range(1, 11))},
            [{"value": [6, 7]}],
        ),
        (
            "match-with-unwind",
            match_with_unwind,
            {"extras": [1, 2]},
            [
                {"name": "Alice", "x": 1},
                {"name": "Alice", "x": 2},
            ],
        ),
        (
            "optional-match-after-with",
            optional_match_after_with,
            {},
            [
                {"name": "Alice", "friend": "Bob"},
                {"name": "Alice", "friend": "Carol"},
                {"name": "Bob", "friend": "Carol"},
                {"name": "Carol", "friend": None},
            ],
        ),
        (
            "mutation-after-with",
            mutation_after_with,
            {},
            [{"name": "Alice", "city": "Z"}],
        ),
    ]


def _compile(session: Session, graph: str | None, query: Query) -> Any:
    return query.compile(session.dialect, graph_name=graph)


def _execute(session: Session, compiled: Any, parameters: dict[str, Any] | None = None) -> Any:
    return session.execute(compiled, parameters).all()


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_multi_stage_pipelines_match_expected_rows(engine: str) -> None:
    with _session(engine) as (session, age_graph):
        _seed(session, age_graph)
        for case_name, query, parameters, expected in _build_cases():
            compiled = _compile(session, age_graph, query)
            rows = _execute(session, compiled, parameters)
            assert rows == expected, f"{engine}/{case_name}: {compiled.statement} -> {rows!r}"

        a = LivePipelinePerson.alias("a")
        read_back = Query.match(a).where(a.name == "Alice").return_(city=a.city)
        assert _execute(session, _compile(session, age_graph, read_back)) == [{"city": "Z"}]


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age"])
def test_with_where_order_limit_compiles_to_two_with_clauses(dialect: str) -> None:
    query = Query.unwind("values", "i").with_("i").where(col("i") > 5).order_by("i").limit(2)
    query.return_(value=fn.collect(col("i")))
    graph = "zz_f1542_compile" if dialect == "age" else None
    statement = query.compile(dialect, graph_name=graph).statement

    assert statement.count("WITH ") == 2, statement
    first_with = statement.index("WITH i WHERE")
    second_with = statement.index("WITH i ORDER BY")
    assert first_with < second_with, statement


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_with_where_order_limit_from_query_spec(engine: str) -> None:
    with _session(engine) as (session, age_graph):
        compiled = compile_query_from_spec(
            SPEC_WITH_WHERE_ORDER_LIMIT,
            session.dialect,
            graph_name=age_graph,
        )
        rows = session.execute(
            CompiledQuery(
                statement=compiled["statement"],
                parameters=dict(compiled["parameters"]),
                dialect=session.dialect,
            ),
            {"values": list(range(1, 11))},
        ).all()
        assert rows == [{"value": [6, 7]}], f"{engine}: {compiled['statement']} -> {rows!r}"


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
def test_multi_stage_with_is_unsupported_on_sql_pgq(dialect: str) -> None:
    p = LivePipelinePerson.alias("p")
    query = Query.match(p).with_(p).return_(p.name)

    with pytest.raises(VoyagerError) as exc_info:
        query.compile(dialect, graph_name="zz_f1542_compile")

    assert exc_info.value.code == "UNSUPPORTED_FEATURE", str(exc_info.value)


def _build_review_repro_cases() -> list[tuple[str, Query, dict[str, Any], list[dict[str, Any]]]]:
    """Builds the review repros through the fluent API with Neo4j as the reference."""
    a = LivePipelinePerson.alias("a")
    b = LivePipelinePerson.alias("b")

    order_by_non_projected = (
        Query.match(a)
        .with_(n=a.name)
        .where(a.age > 20)
        .order_by(a.age)
        .limit(2)
        .return_(n=col("n"))
    )
    where_on_dropped_variable = (
        Query.match(a).with_(n=a.name).where(a.age > 20).return_(n=col("n")).order_by("n")
    )
    filter_after_with_where = (
        Query.match(a)
        .with_(a)
        .where(a.age > 20)
        .filter_(a.age < 35)
        .return_(name=a.name)
        .order_by("name")
    )
    age_reserved_alias = (
        Query.match(a)
        .with_(**{"match": a.name})
        .where(col("match") != "x")
        .order_by(col("match"))
        .limit(1)
        .return_(name=col("match"))
    )
    set_then_match = (
        Query.match(a)
        .where(a.name == "Alice")
        .set(a.city == "Z")
        .match(b)
        .return_(name=b.name)
        .order_by("name")
    )
    unwind_after_create = (
        Query.match(a)
        .where(a.name == "Alice")
        .create()
        .node(b, labels=[LABEL])
        .unwind("extras", "x")
        .return_(x=col("x"))
    )
    dotted_identifier_order_by = (
        Query.match(a)
        .with_(n=a.name, age=a.age)
        .where(col("age") > 20)
        .order_by(col("a.age"))
        .limit(2)
        .return_(n=col("n"))
    )
    dotted_identifier_where = (
        Query.match(a).with_(n=a.name).where(col("a.age") > 20).return_(n=col("n")).order_by("n")
    )

    return [
        (
            "order-by-non-projected",
            order_by_non_projected,
            {},
            [{"n": "Bob"}, {"n": "Alice"}],
        ),
        (
            "where-on-dropped-variable",
            where_on_dropped_variable,
            {},
            [{"n": "Alice"}, {"n": "Bob"}, {"n": "Carol"}],
        ),
        (
            "filter-after-with-where",
            filter_after_with_where,
            {},
            [{"name": "Alice"}, {"name": "Bob"}],
        ),
        ("age-reserved-alias", age_reserved_alias, {}, [{"name": "Alice"}]),
        (
            "set-then-match",
            set_then_match,
            {},
            [{"name": "Alice"}, {"name": "Bob"}, {"name": "Carol"}],
        ),
        ("unwind-after-create", unwind_after_create, {"extras": [1, 2]}, [{"x": 1}, {"x": 2}]),
        (
            "dotted-identifier-order-by",
            dotted_identifier_order_by,
            {},
            [{"n": "Bob"}, {"n": "Alice"}],
        ),
        (
            "dotted-identifier-where",
            dotted_identifier_where,
            {},
            [{"n": "Alice"}, {"n": "Bob"}, {"n": "Carol"}],
        ),
    ]


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_review_repros_match_neo4j_rows(engine: str) -> None:
    with _session(engine) as (session, age_graph):
        _seed(session, age_graph)
        for case_name, query, parameters, expected in _build_review_repro_cases():
            compiled = _compile(session, age_graph, query)
            rows = _execute(session, compiled, parameters)
            assert rows == expected, f"{engine}/{case_name}: {compiled.statement} -> {rows!r}"


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_function_aggregate_with_a_dropped_order_name_is_rejected(dialect: str) -> None:
    """`fn.count` is an aggregation, so the carried-name split must not run."""
    a = LivePipelinePerson.alias("a")
    query = (
        Query.match(a)
        .with_(c=fn.count(a))
        .where(col("c") > 0)
        .order_by(a.age)
        .limit(1)
        .return_(c=col("c"))
    )

    with pytest.raises(VoyagerError) as exc_info:
        query.compile(dialect, graph_name="zz_f1542_compile")

    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
