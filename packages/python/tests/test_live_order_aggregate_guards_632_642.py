"""Live aggregate-position and whole-union ORDER BY checks on every graph engine.

The accepted positions are built with the fluent :class:`Query` builder and run
as Voyager-compiled text. Hand-written statements are used only to seed and
clean up fixtures. An unreachable engine skips unless ``VOYAGER_LIVE_REQUIRED``
is set.
"""

from __future__ import annotations

import os
import socket
import uuid
from collections.abc import Iterator
from contextlib import contextmanager

import pytest
from voyager_ogm import (
    Field,
    Node,
    Query,
    Session,
    VoyagerError,
    col,
    fn,
    ident,
    lit,
    map_,
    node,
)
from voyager_ogm.expressions import ListLiteralExpr, case
from voyager_ogm.models import reset_alias_counters

pytestmark = pytest.mark.live

HOST = "127.0.0.1"
NEO4J5_PORT = 7687
NEO4J26_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PASSWORD = "voyagerpass123"
LABEL = "zz_b632_live_Person"

ENGINE_DIALECT = {
    "neo4j5": "cypher",
    "neo4j26": "cypher_25",
    "memgraph": "cypher",
    "falkordb": "falkordb",
    "age": "age",
}


@node(label=LABEL)
class LivePerson(Node):
    name = Field()
    age = Field()


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _require_engine(port: int, label: str) -> None:
    if _port_open(port):
        return
    message = f"{label} is not reachable on {HOST}:{port}"
    if _required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    pytest.skip(message)


@contextmanager
def _session(engine: str) -> Iterator[tuple[Session, str | None]]:
    dialect = ENGINE_DIALECT[engine]
    if engine == "neo4j5":
        _require_engine(NEO4J5_PORT, "Neo4j 5")
        session = Session(
            f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J5_PORT}",
            dialect=dialect,
            backend="native",
        )
        session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
        try:
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "neo4j26":
        _require_engine(NEO4J26_PORT, "Neo4j 2026.04")
        session = Session(
            f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J26_PORT}",
            dialect=dialect,
            backend="native",
        )
        session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
        try:
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "memgraph":
        _require_engine(MEMGRAPH_PORT, "Memgraph")
        session = Session(f"bolt://{HOST}:{MEMGRAPH_PORT}", dialect=dialect, backend="native")
        session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
        try:
            yield session, None
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            session.close()
    elif engine == "falkordb":
        _require_engine(FALKORDB_PORT, "FalkorDB")
        redis = pytest.importorskip("redis")
        graph = f"zz_b632_live_{uuid.uuid4().hex[:8]}"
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
        _require_engine(AGE_PORT, "Apache AGE")
        psycopg = pytest.importorskip("psycopg")
        graph = f"zz_b632_live_{uuid.uuid4().hex[:8]}"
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


def _age_sql(graph: str, cypher: str) -> str:
    return f"SELECT * FROM ag_catalog.cypher('{graph}', $$ {cypher} $$) AS (result agtype);"


def _seed(session: Session, graph: str | None) -> None:
    statement = f"CREATE (:{LABEL} {{name: 'Alice', age: 30}}), (:{LABEL} {{name: 'Bob', age: 40}})"
    session.execute(_age_sql(graph, statement) if graph is not None else statement).all()


def _execute(session: Session, graph: str | None, query: Query) -> list[dict[str, object]]:
    compiled = query.compile(session.dialect, graph_name=graph)
    return session.execute(compiled).all()


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_accepted_aggregate_positions(engine: str) -> None:
    with _session(engine) as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")

        filtered = Query.match(p).with_(p, c=fn.count(p)).where(col("c") >= 0).return_(name=p.name)
        assert sorted(_execute(session, graph, filtered), key=lambda row: row["name"]) == [
            {"name": "Alice"},
            {"name": "Bob"},
        ]

        root_aggregate_order = Query.match(p).return_(n=p.name, c=fn.count(p)).order_by(col("c"))
        assert sorted(_execute(session, graph, root_aggregate_order), key=lambda row: row["n"]) == [
            {"n": "Alice", "c": 1},
            {"n": "Bob", "c": 1},
        ]

        with_aggregate_order = (
            Query.match(p).with_(n=p.name, c=fn.count(p)).order_by(col("c")).return_(col("n"))
        )
        assert sorted(_execute(session, graph, with_aggregate_order), key=lambda row: row["n"]) == [
            {"n": "Alice"},
            {"n": "Bob"},
        ]


@pytest.mark.parametrize("engine", ["neo4j26", "age"])
def test_live_whole_union_order_by_a_dotted_output_column(engine: str) -> None:
    with _session(engine) as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        query = (
            Query.match(p)
            .return_(**{"a.b": p.name})
            .union(Query.match(q).return_(**{"a.b": q.name}))
            .order_by(ident("a.b"))
            .limit(2)
        )
        assert _execute(session, graph, query) == [{"a.b": "Alice"}, {"a.b": "Bob"}]


@pytest.mark.parametrize("engine", ["neo4j5", "memgraph", "falkordb"])
def test_whole_union_order_by_stays_unsupported_on_open_cypher(engine: str) -> None:
    p = LivePerson.alias("p")
    q = LivePerson.alias("q")
    query = (
        Query.match(p)
        .return_(**{"a.b": p.name})
        .union(Query.match(q).return_(**{"a.b": q.name}))
        .order_by(ident("a.b"))
        .limit(2)
    )
    with pytest.raises(VoyagerError) as exc_info:
        query.compile(ENGINE_DIALECT[engine], graph_name="graph")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE", str(exc_info.value)


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_optimizer_folded_match_where_runs(engine: str) -> None:
    with _session(engine) as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        folded_false = Query.match(p).where(lit(False) & (fn.count(p) == 1)).return_(p.name)
        assert _execute(session, graph, folded_false) == []

        p = LivePerson.alias("p")
        folded_true = Query.match(p).where(lit(True) | (fn.count(p) == 1)).return_(p.name)
        assert sorted(
            next(iter(row.values())) for row in _execute(session, graph, folded_true)
        ) == ["Alice", "Bob"]


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_dotted_alias_is_quoted_when_referenced(engine: str) -> None:
    with _session(engine) as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        ordered = Query.match(p).return_(**{"a.b": p.name}).order_by(ident("a.b"))
        assert _execute(session, graph, ordered) == [{"a.b": "Alice"}, {"a.b": "Bob"}]

        p = LivePerson.alias("p")
        projected = Query.match(p).with_(**{"a.b": p.name}).return_(ident("a.b"))
        rows = _execute(session, graph, projected)
        assert [next(iter(row.values())) for row in rows] == ["Alice", "Bob"]


def test_live_wrapped_aggregate_order_by_runs_on_age() -> None:
    with _session("age") as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        arithmetic = Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.count(p))
        assert _execute(session, graph, arithmetic) == [{"c": 3}]

        p = LivePerson.alias("p")
        with_wrapped = (
            Query.match(p)
            .with_(n=p.name, c=fn.count(p) + 1)
            .order_by(fn.count(p))
            .return_(col("n"))
        )
        assert sorted(row["n"] for row in _execute(session, graph, with_wrapped)) == [
            "Alice",
            "Bob",
        ]

        p = LivePerson.alias("p")
        map_wrapped = Query.match(p).return_(m=map_({"c": fn.count(p)})).order_by(fn.count(p))
        result = _execute(session, graph, map_wrapped)
        assert len(result) == 1
        assert list(result[0].values())[0] == {"c": 2}


def test_live_sibling_aggregate_order_by_after_wrapped_projection_runs_on_age() -> None:
    with _session("age") as (session, graph):
        _seed(session, graph)
        for order_name in ("sum", "avg", "min"):
            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            arithmetic = Query.match(p).return_(c=fn.count(p) + 1).order_by(order)
            assert _execute(session, graph, arithmetic) == [{"c": 3}]

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            with_wrapped = (
                Query.match(p).with_(n=p.name, c=fn.count(p) + 1).order_by(order).return_(col("n"))
            )
            assert sorted(row["n"] for row in _execute(session, graph, with_wrapped)) == [
                "Alice",
                "Bob",
            ]

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            map_wrapped = Query.match(p).return_(m=map_({"c": fn.count(p)})).order_by(order)
            result = _execute(session, graph, map_wrapped)
            assert len(result) == 1
            assert list(result[0].values())[0] == {"c": 2}

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            case_wrapped = (
                Query.match(p)
                .return_(c=case().when(fn.count(p) > 0, fn.count(p)).else_(0))
                .order_by(order)
            )
            assert _execute(session, graph, case_wrapped) == [{"c": 2}]

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            list_wrapped = Query.match(p).return_(xs=ListLiteralExpr([fn.count(p)])).order_by(order)
            assert _execute(session, graph, list_wrapped) == [{"xs": [2]}]

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            coalesce_wrapped = Query.match(p).return_(c=fn.coalesce(fn.count(p), 0)).order_by(order)
            assert _execute(session, graph, coalesce_wrapped) == [{"c": 2}]

            p = LivePerson.alias("p")
            age = p.age
            if order_name == "sum":
                order = fn.sum(age)
            elif order_name == "avg":
                order = fn.avg(age)
            else:
                order = fn.min(age)
            two_aggregates = Query.match(p).return_(c=fn.count(p) + fn.sum(p.age)).order_by(order)
            assert _execute(session, graph, two_aggregates) == [{"c": 72}]


def test_live_count_subquery_projection_with_aggregate_order_by_runs_on_age() -> None:
    with _session("age") as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        query = (
            Query.match(p).return_(c=fn.count(Query.match(q).return_(q.name))).order_by(fn.count(p))
        )
        result = _execute(session, graph, query)
        assert len(result) == 1
        assert result[0]["c"] == 2


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26"])
def test_live_accepted_subquery_positions(engine: str) -> None:
    with _session(engine) as (session, graph):
        _seed(session, graph)
        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        exists_query = (
            Query.match(p).where(fn.exists(Query.match(q).return_(q.name))).return_(p.name)
        )
        assert sorted(
            next(iter(row.values())) for row in _execute(session, graph, exists_query)
        ) == ["Alice", "Bob"]

        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        count_query = Query.match(p).return_(c=fn.count(Query.match(q).return_(q.name)))
        assert _execute(session, graph, count_query)[0]["c"] == 2

        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        collect_query = Query.match(p).return_(
            c=fn.collect_subquery(Query.match(q).return_(q.name))
        )
        collected = _execute(session, graph, collect_query)[0]["c"]
        assert sorted(collected) == ["Alice", "Bob"]

        p = LivePerson.alias("p")
        q = LivePerson.alias("q")
        call_query = (
            Query.match(p)
            .call_subquery(Query.match(q).return_(c=fn.count(q)))
            .return_(name=p.name, c=col("c"))
        )
        rows = _execute(session, graph, call_query)
        assert sorted(row["name"] for row in rows) == ["Alice", "Bob"]
        assert all(row["c"] == 2 for row in rows)


@pytest.mark.parametrize("engine", ["neo4j5", "neo4j26", "memgraph", "falkordb", "age"])
def test_live_refused_aggregate_positions_never_reach_the_engine(engine: str) -> None:
    dialect = ENGINE_DIALECT[engine]
    p = LivePerson.alias("p")
    refused = [
        Query.match(p).where(fn.count(p) == 1).return_(p.name),
        Query.match(p).return_(p.name).order_by(fn.count(p)),
        Query.match(p).with_(n=p.name).order_by(fn.count(p)).return_(col("n")),
    ]
    for query in refused:
        with pytest.raises(VoyagerError) as exc_info:
            query.compile(dialect, graph_name="graph")
        assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
