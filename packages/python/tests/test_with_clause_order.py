"""Tests for multi-stage query pipelines that cross WITH boundaries."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    Field,
    Node,
    Query,
    Relationship,
    VoyagerError,
    col,
    compile_query_from_spec,
    fn,
    lit,
    node,
    relationship,
)
from voyager_ogm.models import reset_alias_counters


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


@node(label="Person")
class Person(Node):
    name = Field()
    age = Field()


@relationship(type_name="KNOWS")
class Knows(Relationship):
    since = Field()


def test_match_with_match_keeps_pipeline_order() -> None:
    p1 = Person.alias("p1")
    p2 = Person.alias("p2")
    k = Knows.alias("k")

    q = (
        Query.match(p1)
        .where(p1.name == "Alice")
        .with_(p1)
        .match(p1)
        .to(k)
        .node(p2)
        .return_(a=p1.name, b=p2.name)
    )
    statement = q.compile("cypher").statement
    assert "WITH p1 MATCH (p1:Person)-[k:KNOWS]->(p2:Person)" in statement, statement
    assert statement.index("WITH p1") < statement.index("MATCH (p1:Person)-[k:KNOWS]"), statement


def test_clauses_after_with_are_accepted_and_stay_after_with() -> None:
    p = Person.alias("p")
    q = Person.alias("q")

    unwind_query = Query.match(p).with_(p).unwind("$items", "item").return_(p.name, "item")
    statement = unwind_query.compile("cypher").statement
    assert "WITH p UNWIND $items AS item" in statement, statement

    optional_query = (
        Query.match(p).with_(p).optional_match(p).to(Knows, "k").node(q).return_(p.name, q.name)
    )
    statement = optional_query.compile("cypher").statement
    assert "WITH p OPTIONAL MATCH (p:Person)-[k:KNOWS]->(q:Person)" in statement, statement

    let_query = Query.match(p).with_(p).let_("x", lit(1)).return_(p.name, "x")
    statement = let_query.compile("cypher").statement
    assert "WITH p WITH *, $__v0 AS x" in statement, statement

    csv_query = Query.load_csv("file:///people.csv").with_("row").match(p).return_(p.name, "row")
    statement = csv_query.compile("cypher").statement
    assert "LOAD CSV WITH HEADERS FROM" in statement and "WITH row MATCH (p:Person)" in statement, (
        statement
    )


def test_with_can_follow_a_mutation() -> None:
    p = Person.alias("p")
    q = Query.match(p).set(p.name == "Bob").with_(p).return_(p.name)
    statement = q.compile("cypher").statement
    assert statement == "MATCH (p:Person) SET p.name = $__v0 WITH p RETURN p.name"


def test_with_after_return_is_still_rejected() -> None:
    p = Person.alias("p")
    q = Query.match(p).return_(p.name)
    with pytest.raises(VoyagerError) as exc_info:
        q.with_(p)
    message = str(exc_info.value)
    assert exc_info.value.code == "INVALID_CLAUSE", message
    assert "WITH after RETURN is not supported" in message, message


def test_valid_with_pipelines_and_spec_roundtrip_unchanged() -> None:
    """Valid WITH + WHERE, chained WITH, WITH + SET, and QuerySpec roundtrip remain working."""
    p = Person.alias("p")

    q_set = Query.match(p).with_(p).set(p.age == 30).return_(p.name)
    assert (
        q_set.compile("cypher").statement
        == "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    )
    spec = q_set.to_spec_dict()
    assert compile_query_from_spec(spec, "cypher")["statement"] == (
        "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    )

    q_chain = Query.match(p).with_(n=p.name).with_("n").return_("n")
    assert (
        q_chain.compile("cypher").statement == "MATCH (p:Person) WITH p.name AS n WITH n RETURN n"
    )


def test_with_where_and_order_limit_compiles_to_split_clauses() -> None:
    p = Person.alias("p")
    q = Query.match(p).with_(p).where(p.age > 5).order_by(p.age).limit(2).return_(p.name)
    assert q.compile("cypher").statement == (
        "MATCH (p:Person) WITH p WHERE p.age > $__v0 WITH p ORDER BY p.age ASC LIMIT 2 RETURN p.name"
    )
    assert q.compile("falkordb").statement == (
        "MATCH (p:Person) WITH p WHERE p.age > $__v0 WITH p ORDER BY p.age ASC LIMIT 2 RETURN p.name"
    )


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_with_where_on_a_dropped_variable_filters_first(dialect: str) -> None:
    """A WITH whose WHERE reads a pre-WITH name filters before it projects."""
    p = Person.alias("p")
    q = Query.match(p).with_(n=p.name).where(p.age > 20).return_(col("n"))
    statement = q.compile(dialect, graph_name="graph").statement
    assert "WITH p WHERE p.age > $__v0 WITH p.name AS n" in statement, statement


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_with_where_order_limit_on_a_dropped_variable_carries_and_drops_it(dialect: str) -> None:
    """ORDER BY can read a carried pre-WITH name, then a third WITH drops it."""
    p = Person.alias("p")
    q = Query.match(p).with_(n=p.name).where(p.age > 5).order_by(p.age).limit(2).return_(col("n"))
    statement = q.compile(dialect, graph_name="graph").statement
    assert (
        "WITH p WHERE p.age > $__v0 WITH p.name AS n, p ORDER BY p.age ASC LIMIT 2" in statement
    ), statement
    assert "WITH n RETURN n" in statement, statement


def test_distinct_with_where_and_order_by_a_dropped_name_is_invalid() -> None:
    p = Person.alias("p")
    q = (
        Query.match(p)
        .with_(n=p.name)
        .distinct()
        .where(col("n") != "x")
        .order_by(p.name)
        .limit(1)
        .return_(col("n"))
    )
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "only exposes the projected names" in str(exc_info.value), str(exc_info.value)


AGGREGATE_METHODS = ["count", "sum", "avg", "min", "max", "collect"]
AGGREGATE_FUNCTIONS = [
    *AGGREGATE_METHODS,
    "count_distinct",
    "collect_list",
    "stdev_samp",
    "percentile_disc",
]


@pytest.mark.parametrize("name", AGGREGATE_METHODS)
def test_typed_aggregate_is_rejected_for_a_non_projected_with_order_by(name: str) -> None:
    a = Person.alias("a")
    q = (
        Query.match(a)
        .with_(c=getattr(a.age, name)())
        .where(col("c") > 0)
        .order_by(a.age)
        .limit(1)
        .return_(c=col("c"))
    )
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "WITH clause 1 ORDER BY" in str(exc_info.value), str(exc_info.value)


@pytest.mark.parametrize("name", AGGREGATE_FUNCTIONS)
def test_function_aggregate_is_rejected_for_a_non_projected_with_order_by(name: str) -> None:
    a = Person.alias("a")
    q = (
        Query.match(a)
        .with_(c=getattr(fn, name)(a))
        .where(col("c") > 0)
        .order_by(a.age)
        .limit(1)
        .return_(c=col("c"))
    )
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "WITH clause 1 ORDER BY" in str(exc_info.value), str(exc_info.value)


@pytest.mark.parametrize("name", AGGREGATE_METHODS)
def test_typed_aggregate_is_rejected_for_a_non_projected_root_order_by(name: str) -> None:
    a = Person.alias("a")
    q = Query.match(a).return_(c=getattr(a.age, name)()).order_by(a.age)
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "root ORDER BY" in str(exc_info.value), str(exc_info.value)


@pytest.mark.parametrize("name", AGGREGATE_FUNCTIONS)
def test_function_aggregate_is_rejected_for_a_non_projected_root_order_by(name: str) -> None:
    a = Person.alias("a")
    q = Query.match(a).return_(c=getattr(fn, name)(a)).order_by(a.age)
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "root ORDER BY" in str(exc_info.value), str(exc_info.value)


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_dotted_identifier_order_by_after_a_projected_alias_where(dialect: str) -> None:
    """`col("a.age")` resolves to its root, so the split carries and drops `a`."""
    a = Person.alias("a")
    q = (
        Query.match(a)
        .with_(n=a.name, age=a.age)
        .where(col("age") > 20)
        .order_by(col("a.age"))
        .limit(2)
        .return_(n=col("n"))
    )
    statement = q.compile(dialect, graph_name="graph").statement
    assert "a.age AS age" in statement, statement
    assert "ORDER BY a.age ASC LIMIT 2" in statement, statement
    assert ", a" in statement, statement


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_dotted_identifier_where_on_a_dropped_name_filters_first(dialect: str) -> None:
    """`col("a.age")` in WHERE sees `a` before the projection drops it."""
    a = Person.alias("a")
    q = Query.match(a).with_(n=a.name).where(col("a.age") > 20).return_(n=col("n"))
    statement = q.compile(dialect, graph_name="graph").statement
    assert "WHERE a.age > $__v0 WITH a.name AS n" in statement, statement


def test_second_load_csv_is_an_invalid_clause() -> None:
    q = Query.load_csv("file:///one.csv").load_csv("file:///two.csv").return_(row=col("row"))
    with pytest.raises(VoyagerError) as exc_info:
        q.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "only one LOAD CSV" in str(exc_info.value), str(exc_info.value)


def test_path_helpers_after_return_are_rejected() -> None:
    p = Person.alias("p")
    q = Person.alias("q")

    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).return_(x=p.name).node(q).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "MATCH after RETURN is not supported" in str(exc_info.value), str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).return_(x=p.name).to(Knows, "k").compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "relationship traversal after RETURN" in str(exc_info.value), str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).return_(x=p.name).where(p.age > 20).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "WHERE after RETURN is not supported" in str(exc_info.value), str(exc_info.value)


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
def test_read_after_write_gets_an_explicit_with(dialect: str) -> None:
    p = Person.alias("p")
    q = Person.alias("q")

    set_then_match = Query.match(p).set(p.age == 1).match(q).return_(q.name)
    statement = set_then_match.compile(dialect, graph_name="graph").statement
    assert "SET p.age = $__v0 WITH p MATCH (q:Person)" in statement, statement

    create_then_unwind = (
        Query.match(p).create().node(q).unwind("$items", "item").return_(q.name, "item")
    )
    statement = create_then_unwind.compile(dialect, graph_name="graph").statement
    create_clause = "INSERT (q:Person)" if dialect == "iso_gql" else "CREATE (q:Person)"
    assert f"{create_clause} WITH p, q UNWIND $items AS item" in statement, statement


def test_filter_after_with_where_combines_and_after_mutation_gets_a_with() -> None:
    p = Person.alias("p")
    with_filter = Query.match(p).with_(p).where(p.age > 1).filter_(p.age < 5).return_(p.name)
    assert with_filter.compile("cypher").statement == (
        "MATCH (p:Person) WHERE p.age > $__v0 WITH p WHERE (p.age < $__v1) RETURN p.name"
    )

    after_set = Query.match(p).set(p.age == 1).filter_(p.age < 5).return_(p.name)
    assert after_set.compile("cypher").statement == (
        "MATCH (p:Person) SET p.age = $__v0 WITH p WHERE p.age < $__v1 RETURN p.name"
    )


def test_age_reserved_alias_stays_quoted_in_the_second_with() -> None:
    p = Person.alias("p")
    q = (
        Query.match(p)
        .with_(**{"match": p.name})
        .where(col("match") != "x")
        .order_by(col("match"))
        .limit(1)
        .return_(**{"match": col("match")})
    )
    statement = q.compile("age", graph_name="graph").statement
    assert "AS `match` WHERE `match`" in statement, statement
    assert "WITH `match` ORDER BY `match`" in statement, statement
    assert "WITH match" not in statement, statement


def test_spec_export_round_trips_a_multi_stage_pipeline() -> None:
    p = Person.alias("p")
    q = Person.alias("q")
    multi_stage = Query.match(p).with_(p).match(q).return_(q.name)
    spec = multi_stage.to_spec_dict()
    assert isinstance(spec["pipeline"], list), spec
    assert compile_query_from_spec(spec, "cypher")["statement"] == (
        multi_stage.compile("cypher").statement
    )


def test_spec_export_round_trips_a_single_stage_query() -> None:
    p = Person.alias("p")
    single_stage = Query.match(p).with_(p).where(p.age > 1).return_(p.name)
    direct = single_stage.compile("cypher").statement
    assert compile_query_from_spec(single_stage.to_spec_dict(), "cypher")["statement"] == direct
