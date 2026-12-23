"""Regression tests for whole-union ORDER BY scope and aggregate-position guards.

Covers the union ORDER BY scope follow-ups, the pipeline-ending diagnostic, and
the aggregate-in-MATCH-WHERE / aggregate-in-ORDER-BY refusals on the
Cypher-family dialects and ISO GQL.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from voyager_ogm import (
    Field,
    Node,
    Query,
    VoyagerError,
    col,
    compile_query_from_spec,
    fn,
    ident,
    lit,
    map_,
    node,
)
from voyager_ogm.expressions import STAR, ListLiteralExpr, case
from voyager_ogm.models import reset_alias_counters


@node(label="Person")
class Person(Node):
    name = Field()
    age = Field()


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


AGGREGATE_DIALECTS = ["cypher", "cypher_25", "falkordb", "age", "iso_gql"]


def _union(missing: str) -> Query:
    p = Person.alias("p")
    q = Person.alias("q")
    return (
        Query.match(p)
        .return_(name=p.name)
        .union(Query.match(q).return_(name=q.name))
        .order_by(ident(missing))
        .limit(2)
    )


def test_whole_union_order_by_matches_an_output_column_exactly() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        _union("name.length").compile("cypher_25")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", str(error)
    assert "UNION ORDER BY cannot read 'name.length'" in str(error), str(error)
    assert "name" in str(error), str(error)


def test_whole_union_order_by_accepts_a_dotted_output_column() -> None:
    p = Person.alias("p")
    q = Person.alias("q")
    query = (
        Query.match(p)
        .return_(**{"a.b": p.name})
        .union(Query.match(q).return_(**{"a.b": q.name}))
        .order_by(ident("a.b"))
        .limit(2)
    )
    compiled = query.compile("cypher_25")
    assert compiled.statement == (
        "MATCH (p:Person) RETURN p.name AS `a.b` UNION MATCH (q:Person) "
        "RETURN q.name AS `a.b` NEXT RETURN `a.b` ORDER BY `a.b` ASC LIMIT 2"
    )

    spec = {
        "spec_version": 1,
        "union": [
            {
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "p", "name", "a.b"]],
            },
            {
                "matches": [{"paths": [[["node", "q", ["Person"]]]]}],
                "projections": [["field", "q", "name", "a.b"]],
            },
        ],
        "order_by": [[["ident", "a.b"], True]],
        "limit": 2,
    }
    assert compile_query_from_spec(spec, "cypher_25")["statement"] == compiled.statement


@pytest.mark.parametrize(
    ("dialect", "suffix"),
    [
        ("iso_gql", 'NEXT RETURN "a.b" ORDER BY "a.b" ASC LIMIT 2'),
        ("sql_pgq", 'ORDER BY "a.b" ASC NULLS LAST LIMIT 2'),
        ("duck_pgq", 'ORDER BY "a.b" ASC NULLS LAST LIMIT 2'),
    ],
)
def test_dotted_output_column_is_quoted_on_every_output_column_emitter(
    dialect: str, suffix: str
) -> None:
    p = Person.alias("p")
    q = Person.alias("q")
    query = (
        Query.match(p)
        .return_(**{"a.b": p.name})
        .union(Query.match(q).return_(**{"a.b": q.name}))
        .order_by(ident("a.b"))
        .limit(2)
    )
    assert query.compile(dialect, graph_name="graph").statement.endswith(suffix)


def test_spec_whole_union_order_by_uses_the_exact_output_column() -> None:
    spec = {
        "spec_version": 1,
        "union": [
            {
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "p", "name", "name"]],
            },
            {
                "matches": [{"paths": [[["node", "q", ["Person"]]]]}],
                "projections": [["field", "q", "name", "name"]],
            },
        ],
        "order_by": [[["ident", "name.length"], True]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher_25")
    error = exc_info.value
    assert error.code == "INVALID_SPEC", str(error)
    assert error.path == "/order_by/0", str(error)
    assert "name.length" in str(error), str(error)


@pytest.mark.parametrize("field", ["name", ident("name")])
def test_fluent_order_by_rejects_a_name_out_of_scope(field: object) -> None:
    p = Person.alias("p")
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).with_("p").order_by(field).compile("cypher")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", str(error)
    assert "variable 'name' is not in scope" in str(error), str(error)


def test_pipeline_ending_in_a_non_final_clause_names_the_trailing_item() -> None:
    spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"with": {"projections": [["expr", ["ident", "p"], None]]}},
            {"match": {"paths": [[["node", "q", ["Person"]]]]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    error = exc_info.value
    assert error.code == "INVALID_SPEC", str(error)
    assert error.path == "/pipeline/2", str(error)
    assert "cannot end with a 'match' pipeline item" in str(error), str(error)


def test_union_pipeline_trailing_message_uses_the_full_pointer() -> None:
    spec = {
        "spec_version": 1,
        "union": [
            {
                "pipeline": [
                    {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                    {"with": {"projections": [["expr", ["ident", "p"], None]]}},
                    {"match": {"paths": [[["node", "q", ["Person"]]]]}},
                ]
            },
            {
                "matches": [{"paths": [[["node", "q", ["Person"]]]]}],
                "projections": [["field", "q", "name", "name"]],
            },
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    error = exc_info.value
    assert error.code == "INVALID_SPEC", str(error)
    assert error.path == "/union/0/pipeline/2", str(error)
    assert "The last 'with' item at /union/0/pipeline/1" in str(error), str(error)


def test_let_rebinding_an_in_scope_name_is_an_invalid_clause() -> None:
    p = Person.alias("p")
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).let_(p=p.age).return_(STAR).compile("cypher")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", str(error)
    assert "LET cannot re-bind 'p'" in str(error), str(error)


def test_let_rebinding_is_rejected_at_the_spec_linear_item() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "linear_clauses": [["let", "p", ["prop", "p", "age"]]],
        "projections": [["expr", ["ident", "p"], None]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    error = exc_info.value
    assert error.code == "INVALID_SPEC", str(error)
    assert error.path == "/linear_clauses/0/1", str(error)
    assert "LET cannot re-bind 'p'" in str(error), str(error)


def _refused_cases() -> list[tuple[str, Callable[[], Query]]]:
    def where_count() -> Query:
        p = Person.alias("p")
        return Query.match(p).where(fn.count(p) == 1).return_(p.name)

    def where_arithmetic() -> Query:
        p = Person.alias("p")
        return Query.match(p).where((fn.count(p) + 1) > 2).return_(p.name)

    def where_map() -> Query:
        p = Person.alias("p")
        return Query.match(p).where(map_({"c": fn.count(p)}) == map_({"c": 1})).return_(p.name)

    def where_case() -> Query:
        p = Person.alias("p")
        return (
            Query.match(p)
            .where(case().when(fn.count(p) > 0, lit(True)).else_(lit(False)))
            .return_(p.name)
        )

    def order_count() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(p.name).order_by(fn.count(p))

    def order_arithmetic() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(p.name).order_by(fn.count(p) + 1)

    def order_function() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(p.name).order_by(fn.call("toInteger", fn.count(p)))

    def with_order_count() -> Query:
        p = Person.alias("p")
        return Query.match(p).with_(n=p.name).order_by(fn.count(p)).return_(col("n"))

    def distinct_order_count() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(p.name, distinct=True).order_by(fn.count(p))

    return [
        ("where-count", where_count),
        ("where-arithmetic", where_arithmetic),
        ("where-map", where_map),
        ("where-case", where_case),
        ("order-count", order_count),
        ("order-arithmetic", order_arithmetic),
        ("order-function", order_function),
        ("with-order-count", with_order_count),
        ("distinct-order-count", distinct_order_count),
    ]


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
@pytest.mark.parametrize(("case_name", "build"), _refused_cases())
def test_aggregate_in_a_rejected_position_raises_invalid_clause(
    dialect: str, case_name: str, build: Callable[[], Query]
) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        build().compile(dialect, graph_name="graph")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", f"{case_name}/{dialect}: {error}"
    message = str(error)
    assert "aggregate function" in message, message
    assert "WITH p, count(p) AS c" in message, message


def _accepted_aggregate_with_where_alias() -> Query:
    p = Person.alias("p")
    return Query.match(p).with_(p, c=fn.count(p)).where(col("c") >= 0).return_(p.name)


def _accepted_return_aggregate_order_by_aggregate() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p)).order_by(fn.count(p))


def _accepted_with_aggregate_order_by_alias() -> Query:
    p = Person.alias("p")
    return Query.match(p).with_(n=p.name, c=fn.count(p)).order_by(col("c")).return_(col("n"))


ACCEPTED_CASES: list[tuple[str, Callable[[], Query], str]] = [
    (
        "aggregate-with-where-alias",
        _accepted_aggregate_with_where_alias,
        "MATCH (p:Person) WITH p, count(p) AS c WHERE c >= $__v0 RETURN p.name",
    ),
    (
        "return-aggregate-order-by-aggregate",
        _accepted_return_aggregate_order_by_aggregate,
        "MATCH (p:Person) RETURN count(p) AS c ORDER BY count(p) ASC",
    ),
    (
        "with-aggregate-order-by-alias",
        _accepted_with_aggregate_order_by_alias,
        "MATCH (p:Person) WITH p.name AS n, count(p) AS c ORDER BY c ASC RETURN n",
    ),
]


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
@pytest.mark.parametrize(("case_name", "build", "expected"), ACCEPTED_CASES)
def test_accepted_aggregate_positions_keep_compiling(
    dialect: str, case_name: str, build: Callable[[], Query], expected: str
) -> None:
    compiled = build().compile(dialect, graph_name="graph")
    if dialect == "cypher":
        assert compiled.statement == expected, f"{case_name}: {compiled.statement}"
    else:
        assert "count(p)" in compiled.statement.lower(), (
            f"{case_name}/{dialect}: {compiled.statement}"
        )


def test_optimizer_folds_an_aggregate_match_where_before_validation() -> None:
    p = Person.alias("p")
    and_query = Query.match(p).where(lit(False) & (fn.count(p) == 1)).return_(p.name)
    compiled = and_query.compile("cypher")
    assert compiled.statement == "MATCH (p:Person) WHERE $__v0 RETURN p.name"
    assert compiled.parameters == {"__v0": False}

    p = Person.alias("p")
    unoptimized = Query.match(p).where(lit(False) & (fn.count(p) == 1)).return_(p.name)
    with pytest.raises(VoyagerError) as exc_info:
        unoptimized.compile("cypher", optimize=False)
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "aggregate function" in str(exc_info.value)

    p = Person.alias("p")
    or_query = Query.match(p).where(lit(True) | (fn.count(p) == 1)).return_(p.name)
    assert or_query.compile("cypher").statement == "MATCH (p:Person) RETURN p.name"

    p = Person.alias("p")
    unoptimized_or = Query.match(p).where(lit(True) | (fn.count(p) == 1)).return_(p.name)
    with pytest.raises(VoyagerError) as exc_info:
        unoptimized_or.compile("cypher", optimize=False)
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)


def test_spec_optimizer_folds_an_aggregate_match_where_before_validation() -> None:
    spec = {
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "p", ["Person"]]]],
                "where": [
                    "bin",
                    "and",
                    ["lit", False],
                    ["bin", "gt", ["fn", "count", [["ident", "p"]]], ["lit", 0]],
                ],
            }
        ],
        "projections": [["field", "p", "name", None]],
    }
    compiled = compile_query_from_spec(spec, "cypher", optimize=True)
    assert compiled["statement"] == "MATCH (p:Person) WHERE $__v0 RETURN p.name"
    assert compiled["parameters"] == {"__v0": False}

    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher", optimize=False)
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == ""
    assert "aggregate function" in str(exc_info.value)

    or_spec = {
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "p", ["Person"]]]],
                "where": [
                    "bin",
                    "or",
                    ["lit", True],
                    ["bin", "gt", ["fn", "count", [["ident", "p"]]], ["lit", 0]],
                ],
            }
        ],
        "projections": [["field", "p", "name", None]],
    }
    compiled = compile_query_from_spec(or_spec, "cypher", optimize=True)
    assert compiled["statement"] == "MATCH (p:Person) RETURN p.name"
    assert compiled["parameters"] == {}
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(or_spec, "cypher", optimize=False)
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == ""


def _wrapped_aggregate_projection_cases() -> list[tuple[str, Callable[[], Query], str]]:
    def arithmetic() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.count(p))

    def with_wrapped() -> Query:
        p = Person.alias("p")
        return (
            Query.match(p)
            .with_(n=p.name, c=fn.count(p) + 1)
            .order_by(fn.count(p))
            .return_(col("n"))
        )

    def map_wrapped() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(m=map_({"c": fn.count(p)})).order_by(fn.count(p))

    def case_wrapped() -> Query:
        p = Person.alias("p")
        return (
            Query.match(p)
            .return_(c=case().when(fn.count(p) > 0, fn.count(p)).else_(0))
            .order_by(fn.count(p))
        )

    def list_wrapped() -> Query:
        p = Person.alias("p")
        return (
            Query.match(p).return_(l=ListLiteralExpr([fn.count(p), lit(1)])).order_by(fn.count(p))
        )

    def coalesce_wrapped() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(c=fn.coalesce(fn.count(p), 0)).order_by(fn.count(p))

    def nested_call_wrapped() -> Query:
        p = Person.alias("p")
        return Query.match(p).return_(c=fn.call("abs", fn.count(p))).order_by(fn.count(p))

    return [
        (
            "arithmetic",
            arithmetic,
            "MATCH (p:Person) RETURN count(p) + $__v0 AS c ORDER BY count(p) ASC",
        ),
        (
            "with-wrapped",
            with_wrapped,
            "MATCH (p:Person) WITH p.name AS n, count(p) + $__v0 AS c "
            "ORDER BY count(p) ASC RETURN n",
        ),
        (
            "map",
            map_wrapped,
            "MATCH (p:Person) RETURN {c: count(p)} AS m ORDER BY count(p) ASC",
        ),
        ("case", case_wrapped, ""),
        ("list", list_wrapped, ""),
        ("coalesce", coalesce_wrapped, ""),
        ("nested-call", nested_call_wrapped, ""),
    ]


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
@pytest.mark.parametrize(("case_name", "build", "expected"), _wrapped_aggregate_projection_cases())
def test_wrapped_aggregate_projection_with_aggregate_order_by_compiles(
    dialect: str, case_name: str, build: Callable[[], Query], expected: str
) -> None:
    compiled = build().compile(dialect, graph_name="graph")
    if dialect == "cypher" and expected:
        assert compiled.statement == expected, f"{case_name}: {compiled.statement}"
    assert "count(p)" in compiled.statement.lower(), f"{case_name}/{dialect}: {compiled.statement}"


def test_spec_wrapped_aggregate_projection_with_aggregate_order_by_compiles() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            [
                "expr",
                ["bin", "+", ["fn", "count", [["ident", "p"]]], ["lit", 1]],
                "c",
            ]
        ],
        "order_by": [[["fn", "count", [["ident", "p"]]], True]],
    }
    for dialect in ("cypher", "age"):
        compiled = compile_query_from_spec(spec, dialect, graph_name="graph")
        statement = compiled["statement"]
        assert "count(p) + $__v0 AS c ORDER BY count(p) ASC" in statement, statement
    cypher = compile_query_from_spec(spec, "cypher")
    assert (
        cypher["statement"] == "MATCH (p:Person) RETURN count(p) + $__v0 AS c ORDER BY count(p) ASC"
    )
    assert cypher["parameters"] == {"__v0": 1}


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25"])
def test_accepted_subquery_and_function_name_positions_compile(dialect: str) -> None:
    p = Person.alias("p")
    q = Person.alias("q")

    exists_query = Query.match(p).where(fn.exists(Query.match(q).return_(q.name))).return_(p.name)
    assert "EXISTS" in exists_query.compile(dialect).statement

    p = Person.alias("p")
    q = Person.alias("q")
    count_query = Query.match(p).return_(c=fn.count(Query.match(q).return_(q.name)))
    assert "COUNT {" in count_query.compile(dialect).statement

    p = Person.alias("p")
    q = Person.alias("q")
    collect_query = Query.match(p).return_(c=fn.collect_subquery(Query.match(q).return_(q.name)))
    assert "COLLECT {" in collect_query.compile(dialect).statement

    p = Person.alias("p")
    q = Person.alias("q")
    call_query = (
        Query.match(p)
        .call_subquery(Query.match(q).return_(c=fn.count(q)))
        .return_(p.name, col("c"))
    )
    assert "CALL" in call_query.compile(dialect).statement


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
def test_unknown_aggregate_like_function_names_keep_compiling(dialect: str) -> None:
    p = Person.alias("p")
    countx = Query.match(p).return_(c=fn.call("countx", p)).order_by(fn.call("countx", p))
    compiled = countx.compile(dialect, graph_name="graph")
    assert "countx(p)" in compiled.statement

    p = Person.alias("p")
    apoc = (
        Query.match(p)
        .return_(s=fn.call("apoc.coll.sum", p.age))
        .order_by(fn.call("apoc.coll.sum", p.age))
    )
    compiled = apoc.compile(dialect, graph_name="graph")
    assert "apoc.coll.sum(p.age)" in compiled.statement


@pytest.mark.parametrize(
    ("dialect", "expected"),
    [
        ("cypher", "MATCH (p:Person) RETURN p.name AS `a.b` ORDER BY `a.b` ASC"),
        ("cypher_25", "MATCH (p:Person) RETURN p.name AS `a.b` ORDER BY `a.b` ASC"),
        ("falkordb", "MATCH (p:Person) RETURN p.name AS `a.b` ORDER BY `a.b` ASC"),
        (
            "age",
            "SELECT * FROM cypher('graph', $$ MATCH (p:Person) RETURN p.name AS `a.b` "
            'ORDER BY `a.b` ASC $$) AS ("a.b" agtype)',
        ),
        ("iso_gql", 'MATCH (p:Person) RETURN p.name AS "a.b" ORDER BY "a.b" ASC'),
    ],
)
def test_dotted_alias_identifier_is_quoted_like_its_declaration(
    dialect: str, expected: str
) -> None:
    p = Person.alias("p")
    query = Query.match(p).return_(**{"a.b": p.name}).order_by(ident("a.b"))
    assert query.compile(dialect, graph_name="graph").statement == expected


@pytest.mark.parametrize(
    ("dialect", "expected"),
    [
        ("cypher", "MATCH (p:Person) WITH p.name AS `a.b` RETURN `a.b`"),
        ("cypher_25", "MATCH (p:Person) WITH p.name AS `a.b` RETURN `a.b`"),
        ("falkordb", "MATCH (p:Person) WITH p.name AS `a.b` RETURN `a.b`"),
        (
            "age",
            "SELECT * FROM cypher('graph', $$ MATCH (p:Person) WITH p.name AS `a.b` "
            'RETURN `a.b` $$) AS ("b" agtype)',
        ),
        ("iso_gql", 'MATCH (p:Person) WITH p.name AS "a.b" RETURN "a.b"'),
    ],
)
def test_dotted_alias_reference_after_with_is_quoted(dialect: str, expected: str) -> None:
    p = Person.alias("p")
    query = Query.match(p).with_(**{"a.b": p.name}).return_(ident("a.b"))
    assert query.compile(dialect, graph_name="graph").statement == expected


@pytest.mark.parametrize("dialect", ["sql_pgq", "duck_pgq"])
def test_dotted_alias_root_order_by_compiles_on_sql_emitters(dialect: str) -> None:
    p = Person.alias("p")
    query = Query.match(p).return_(**{"a.b": p.name}).order_by(ident("a.b"))
    compiled = query.compile(dialect, graph_name="graph")
    assert 'AS "a.b"' in compiled.statement
    assert compiled.statement.endswith('ORDER BY "a.b" ASC NULLS LAST')


def test_dotted_alias_property_string_order_by_rejects_unbound_variable() -> None:
    p = Person.alias("p")
    query = Query.match(p).return_(**{"a.b": p.name}).order_by("a.b")
    with pytest.raises(VoyagerError) as exc_info:
        query.compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "variable 'a' is not in scope" in str(exc_info.value)


def _dotted_union(order_by: object) -> Query:
    p = Person.alias("p")
    q = Person.alias("q")
    return (
        Query.match(p)
        .return_(**{"a.b": p.name})
        .union(Query.match(q).return_(**{"a.b": q.name}))
        .order_by(order_by)
        .limit(2)
    )


@pytest.mark.parametrize("dialect", ["cypher_25", "iso_gql", "age", "sql_pgq", "duck_pgq"])
def test_whole_union_dotted_string_order_by_resolves_the_output_column(dialect: str) -> None:
    from_ident = _dotted_union(ident("a.b")).compile(dialect, graph_name="graph")
    from_string = _dotted_union("a.b").compile(dialect, graph_name="graph")
    assert from_string.statement == from_ident.statement
    assert from_string.parameters == from_ident.parameters


@pytest.mark.parametrize("dialect", ["sql_pgq", "duck_pgq"])
def test_sql_union_order_by_refuses_cypher_rendered_property_name(dialect: str) -> None:
    def build() -> Query:
        p = Person.alias("p")
        left = Query.match(p).return_(p.name)
        p = Person.alias("p")
        right = Query.match(p).return_(p.name)
        return left.union(right).order_by(ident("p.name"))

    with pytest.raises(VoyagerError) as exc_info:
        build().compile(dialect, graph_name="graph")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", str(error)
    assert "UNION ORDER BY cannot read 'p.name'" in str(error), str(error)
    assert "union output columns (name)" in str(error), str(error)


def test_spec_sql_union_order_by_refuses_cypher_rendered_property_name() -> None:
    spec = {
        "spec_version": 1,
        "union": [
            {
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "p", "name", None]],
            },
            {
                "matches": [{"paths": [[["node", "p", ["Employee"]]]]}],
                "projections": [["field", "p", "name", None]],
            },
        ],
        "order_by": [[["ident", "p.name"], True]],
    }
    for dialect in ("sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(spec, dialect, graph_name="graph")
        error = exc_info.value
        assert error.code == "INVALID_SPEC", f"{dialect}: {error}"
        assert "UNION ORDER BY cannot read 'p.name'" in str(error), str(error)


ALL_DIALECTS = (
    "cypher",
    "cypher_25",
    "falkordb",
    "age",
    "iso_gql",
    "sql_pgq",
    "duck_pgq",
)


def _arithmetic_sum_order() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.sum(p.age))


def _arithmetic_avg_order() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.avg(p.age))


def _arithmetic_min_order() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.min(p.age))


def _arithmetic_count_distinct_order() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p) + 1).order_by(fn.call("count_distinct", p.name))


def _map_order_sum() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(m=map_({"c": fn.count(p)})).order_by(fn.sum(p.age))


def _case_order_sum() -> Query:
    p = Person.alias("p")
    return (
        Query.match(p)
        .return_(c=case().when(fn.count(p) > 0, fn.count(p)).else_(0))
        .order_by(fn.sum(p.age))
    )


def _list_order_sum() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(xs=ListLiteralExpr([fn.count(p)])).order_by(fn.sum(p.age))


def _coalesce_order_sum() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.coalesce(fn.count(p), 0)).order_by(fn.sum(p.age))


def _two_aggregates_order_avg() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(c=fn.count(p) + fn.sum(p.age)).order_by(fn.avg(p.age))


def _with_wrapped_order_sum() -> Query:
    p = Person.alias("p")
    return (
        Query.match(p).with_(n=p.name, c=fn.count(p) + 1).order_by(fn.sum(p.age)).return_(col("n"))
    )


SIBLING_AGGREGATE_CASES: list[tuple[str, Callable[[], Query], str, str]] = [
    (
        "arithmetic-sum",
        _arithmetic_sum_order,
        "count(p) + $__v0 AS c ORDER BY sum(p.age) ASC",
        "order by sum(p.age)",
    ),
    (
        "arithmetic-avg",
        _arithmetic_avg_order,
        "count(p) + $__v0 AS c ORDER BY avg(p.age) ASC",
        "order by avg(p.age)",
    ),
    (
        "arithmetic-min",
        _arithmetic_min_order,
        "count(p) + $__v0 AS c ORDER BY min(p.age) ASC",
        "order by min(p.age)",
    ),
    (
        "arithmetic-count-distinct",
        _arithmetic_count_distinct_order,
        "count(p) + $__v0 AS c ORDER BY count_distinct(p.name) ASC",
        "order by count_distinct(p.name)",
    ),
    (
        "map",
        _map_order_sum,
        "{c: count(p)} AS m ORDER BY sum(p.age) ASC",
        "order by sum(p.age)",
    ),
    (
        "case",
        _case_order_sum,
        "AS c ORDER BY sum(p.age) ASC",
        "order by sum(p.age)",
    ),
    (
        "list",
        _list_order_sum,
        "[count(p)] AS xs ORDER BY sum(p.age) ASC",
        "order by sum(p.age)",
    ),
    (
        "coalesce",
        _coalesce_order_sum,
        "coalesce(count(p), $__v0) AS c ORDER BY sum(p.age) ASC",
        "order by sum(p.age)",
    ),
    (
        "two-aggregates",
        _two_aggregates_order_avg,
        "count(p) + sum(p.age) AS c ORDER BY avg(p.age) ASC",
        "order by avg(p.age)",
    ),
    (
        "with-wrapped",
        _with_wrapped_order_sum,
        "WITH p.name AS n, count(p) + $__v0 AS c ORDER BY sum(p.age) ASC RETURN n",
        "with p.name as n",
    ),
]


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
@pytest.mark.parametrize(
    ("case_name", "build", "cypher_fragment", "order_fragment"),
    SIBLING_AGGREGATE_CASES,
)
def test_sibling_aggregate_order_by_after_wrapped_projection_compiles(
    dialect: str,
    case_name: str,
    build: Callable[[], Query],
    cypher_fragment: str,
    order_fragment: str,
) -> None:
    compiled = build().compile(dialect, graph_name="graph")
    if dialect == "cypher":
        assert cypher_fragment in compiled.statement, f"{case_name}: {compiled.statement}"
    assert order_fragment in compiled.statement.lower(), (
        f"{case_name}/{dialect}: {compiled.statement}"
    )


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "iso_gql", "age"])
def test_count_subquery_projection_with_aggregate_order_by_compiles(dialect: str) -> None:
    p = Person.alias("p")
    q = Person.alias("q")
    query = Query.match(p).return_(c=fn.count(Query.match(q).return_(q.name))).order_by(fn.count(p))
    compiled = query.compile(dialect, graph_name="graph")
    if dialect == "cypher":
        assert compiled.statement == (
            "MATCH (p:Person) RETURN COUNT { MATCH (q:Person) RETURN q.name } "
            "AS c ORDER BY count(p) ASC"
        )
    assert "count(p)" in compiled.statement.lower(), compiled.statement


def _spec_wrapped_order_doc(projection_expr: object, order_expr: object) -> dict[str, object]:
    return {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", projection_expr, "c"]],
        "order_by": [[order_expr, True]],
    }


def _spec_wrapped_order_cases() -> list[tuple[str, dict[str, object], str]]:
    count_p = ["fn", "count", [["ident", "p"]]]
    sum_age = ["fn", "sum", [["prop", "p", "age"]]]
    avg_age = ["fn", "avg", [["prop", "p", "age"]]]
    min_age = ["fn", "min", [["prop", "p", "age"]]]
    return [
        (
            "arithmetic-sum",
            _spec_wrapped_order_doc(["bin", "+", count_p, ["lit", 1]], sum_age),
            "count(p) + $__v0 AS c ORDER BY sum(p.age) ASC",
        ),
        (
            "arithmetic-avg",
            _spec_wrapped_order_doc(["bin", "+", count_p, ["lit", 1]], avg_age),
            "count(p) + $__v0 AS c ORDER BY avg(p.age) ASC",
        ),
        (
            "arithmetic-min",
            _spec_wrapped_order_doc(["bin", "+", count_p, ["lit", 1]], min_age),
            "count(p) + $__v0 AS c ORDER BY min(p.age) ASC",
        ),
        (
            "map",
            _spec_wrapped_order_doc(["map", [["c", count_p]]], sum_age),
            "{c: count(p)} AS c ORDER BY sum(p.age) ASC",
        ),
        (
            "case",
            _spec_wrapped_order_doc(
                [
                    "case",
                    None,
                    [[["bin", "gt", count_p, ["lit", 0]], count_p]],
                    ["lit", 0],
                ],
                sum_age,
            ),
            "AS c ORDER BY sum(p.age) ASC",
        ),
        (
            "list",
            _spec_wrapped_order_doc(["list", [count_p]], sum_age),
            "[count(p)] AS c ORDER BY sum(p.age) ASC",
        ),
        (
            "coalesce",
            _spec_wrapped_order_doc(["fn", "coalesce", [count_p, ["lit", 0]]], sum_age),
            "coalesce(count(p), $__v0) AS c ORDER BY sum(p.age) ASC",
        ),
        (
            "two-aggregates",
            _spec_wrapped_order_doc(["bin", "+", count_p, sum_age], avg_age),
            "count(p) + sum(p.age) AS c ORDER BY avg(p.age) ASC",
        ),
    ]


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "falkordb", "age", "iso_gql"])
@pytest.mark.parametrize(("case_name", "spec", "cypher_fragment"), _spec_wrapped_order_cases())
def test_spec_wrapped_aggregate_projection_with_sibling_aggregate_order_by_compiles(
    dialect: str, case_name: str, spec: dict[str, object], cypher_fragment: str
) -> None:
    compiled = compile_query_from_spec(spec, dialect, graph_name="graph")
    if dialect == "cypher":
        assert cypher_fragment in compiled["statement"], f"{case_name}: {compiled['statement']}"
    assert "order by" in compiled["statement"].lower(), compiled["statement"]


def test_spec_wrapped_with_aggregate_order_by_compiles() -> None:
    count_p = ["fn", "count", [["ident", "p"]]]
    sum_age = ["fn", "sum", [["prop", "p", "age"]]]
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [
            {
                "projections": [
                    ["field", "p", "name", "n"],
                    ["expr", ["bin", "+", count_p, ["lit", 1]], "c"],
                ],
                "order_by": [[sum_age, True]],
            }
        ],
        "projections": [["expr", ["ident", "n"], "n"]],
    }
    for dialect in ("cypher", "cypher_25", "falkordb", "age", "iso_gql"):
        compiled = compile_query_from_spec(spec, dialect, graph_name="graph")
        if dialect == "cypher":
            assert (
                "WITH p.name AS n, count(p) + $__v0 AS c ORDER BY sum(p.age) ASC RETURN n"
                in compiled["statement"]
            ), compiled["statement"]


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "iso_gql", "age"])
def test_spec_count_subquery_projection_with_aggregate_order_by_compiles(dialect: str) -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            [
                "expr",
                [
                    "count",
                    {
                        "spec_version": 1,
                        "matches": [{"paths": [[["node", "q", ["Person"]]]]}],
                        "projections": [["field", "q", "name", None]],
                    },
                ],
                "c",
            ]
        ],
        "order_by": [[["fn", "count", [["ident", "p"]]], True]],
    }
    compiled = compile_query_from_spec(spec, dialect, graph_name="graph")
    assert "order by count(p)" in compiled["statement"].lower(), compiled["statement"]


def _dotted_order_plus() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(**{"a.b": p.name}).order_by(ident("a.b") + 1)


def _dotted_order_function() -> Query:
    p = Person.alias("p")
    return Query.match(p).return_(**{"a.b": p.name}).order_by(fn.coalesce(ident("a.b"), lit("x")))


def _dotted_return_list() -> Query:
    p = Person.alias("p")
    return Query.match(p).with_(**{"a.b": p.name}).return_(xs=ListLiteralExpr([ident("a.b")]))


def _dotted_return_arithmetic() -> Query:
    p = Person.alias("p")
    return Query.match(p).with_(**{"a.b": p.name}).return_(c=ident("a.b") + 1)


def _dotted_where_comparison() -> Query:
    p = Person.alias("p")
    return (
        Query.match(p)
        .with_(**{"a.b": p.name})
        .where(ident("a.b") == lit("x"))
        .return_(ident("a.b"))
    )


DOTTED_EXPRESSION_CASES: list[tuple[str, Callable[[], Query]]] = [
    ("order-plus", _dotted_order_plus),
    ("order-function", _dotted_order_function),
    ("return-list", _dotted_return_list),
    ("return-arithmetic", _dotted_return_arithmetic),
    ("where-comparison", _dotted_where_comparison),
]


@pytest.mark.parametrize("dialect", ALL_DIALECTS)
@pytest.mark.parametrize(("case_name", "build"), DOTTED_EXPRESSION_CASES)
def test_dotted_alias_inside_an_expression_is_refused(
    dialect: str, case_name: str, build: Callable[[], Query]
) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        build().compile(dialect, graph_name="graph")
    error = exc_info.value
    assert error.code == "INVALID_CLAUSE", f"{case_name}/{dialect}: {error}"
    assert "dotted alias 'a.b'" in str(error), f"{case_name}/{dialect}: {error}"


@pytest.mark.parametrize("dialect", ALL_DIALECTS)
def test_bare_dotted_alias_orders(dialect: str) -> None:
    p = Person.alias("p")
    ordered = Query.match(p).return_(**{"a.b": p.name}).order_by(ident("a.b"))
    compiled = ordered.compile(dialect, graph_name="graph")
    assert "a.b" in compiled.statement, compiled.statement


@pytest.mark.parametrize("dialect", AGGREGATE_DIALECTS)
def test_bare_dotted_alias_projects_after_with(dialect: str) -> None:
    p = Person.alias("p")
    projected = Query.match(p).with_(**{"a.b": p.name}).return_(ident("a.b"))
    compiled = projected.compile(dialect, graph_name="graph")
    assert "a.b" in compiled.statement, compiled.statement


def _spec_dotted_expression_cases() -> list[tuple[str, dict[str, object]]]:
    match_p = [{"paths": [[["node", "p", ["Person"]]]]}]
    return [
        (
            "order_by-binary",
            {
                "spec_version": 1,
                "matches": match_p,
                "projections": [["field", "p", "name", "a.b"]],
                "order_by": [[["bin", "+", ["ident", "a.b"], ["lit", 1]], True]],
            },
        ),
        (
            "with-return-binary",
            {
                "spec_version": 1,
                "matches": match_p,
                "with_clauses": [{"projections": [["field", "p", "name", "a.b"]]}],
                "projections": [["expr", ["bin", "+", ["ident", "a.b"], ["lit", 1]], "c"]],
            },
        ),
        (
            "with-return-function-arg",
            {
                "spec_version": 1,
                "matches": match_p,
                "with_clauses": [{"projections": [["field", "p", "name", "a.b"]]}],
                "projections": [
                    [
                        "expr",
                        ["fn", "coalesce", [["ident", "a.b"], ["lit", "x"]]],
                        "c",
                    ]
                ],
            },
        ),
        (
            "with-where-binary",
            {
                "spec_version": 1,
                "matches": match_p,
                "with_clauses": [
                    {
                        "projections": [["field", "p", "name", "a.b"]],
                        "where": ["bin", "eq", ["ident", "a.b"], ["lit", "x"]],
                    }
                ],
                "projections": [["expr", ["ident", "a.b"], None]],
            },
        ),
    ]


@pytest.mark.parametrize("dialect", ALL_DIALECTS)
@pytest.mark.parametrize(("case_name", "spec"), _spec_dotted_expression_cases())
def test_spec_dotted_alias_inside_an_expression_is_refused(
    dialect: str, case_name: str, spec: dict[str, object]
) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, dialect, graph_name="graph")
    error = exc_info.value
    assert error.code == "INVALID_SPEC", f"{case_name}/{dialect}: {error}"
    assert error.path == "", f"{case_name}/{dialect}: {error}"
    assert "dotted alias 'a.b'" in str(error), f"{case_name}/{dialect}: {error}"
