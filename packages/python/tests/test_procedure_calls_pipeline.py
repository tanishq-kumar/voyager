"""Procedure calls in the ordered pipeline and in Query Spec v1.

The fluent builder now keeps a ``CALL ... YIELD ...`` clause in the pipeline, so
a call can sit before or after other clauses and its yielded names are in scope
for the clauses that follow. Query Spec v1 expresses the same call as a root
``"call"`` document or as a ``{"call": ...}`` pipeline item, and the exporter
round-trips both. These tests pin the compiled text, the scope rules, the
injection guards and the per-dialect refusals.
"""

from __future__ import annotations

import json

import pytest
from voyager_ogm import Query, VoyagerError, ident
from voyager_ogm._voyager_rs import compile_query_from_spec

DIALECTS_THAT_CALL = ("cypher", "cypher_25", "falkordb", "iso_gql")
DIALECTS_WITHOUT_CALL = ("sql_pgq", "duck_pgq")


def statement(query: Query, dialect: str = "cypher") -> str:
    """Compile one fluent query and return its statement text."""
    return query.compile(dialect=dialect).statement


def test_standalone_call_text_is_unchanged() -> None:
    """A call that is the only clause keeps the standalone statement and columns."""
    query = Query.call("db.labels").yield_("label")
    assert statement(query) == "CALL db.labels() YIELD label"
    assert statement(query, "falkordb") == "CALL db.labels() YIELD label"
    assert statement(query, "iso_gql") == "CALL db.labels() YIELD label"
    assert statement(query, "age") == (
        "SELECT * FROM cypher('age_graph', $$ CALL db.labels() YIELD label $$) "
        'AS ("result" agtype)'
    )


def test_age_emits_a_pipeline_call_inside_cypher() -> None:
    """Apache AGE keeps the mid-pipeline call in place inside the cypher() body."""
    query = Query.match("n", labels="Person").call("db.labels").yield_("label").return_("label")
    assert statement(query, "age") == (
        "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) CALL db.labels() YIELD label "
        'RETURN label $$) AS ("label" agtype)'
    )


def test_call_after_match_keeps_the_pipeline() -> None:
    """A call chained after MATCH emits both clauses instead of dropping MATCH."""
    query = Query.match("n", labels="Person")
    query.call("db.labels").yield_("label").return_("label")
    assert statement(query) == "MATCH (n:Person) CALL db.labels() YIELD label RETURN label"


def test_call_before_match_keeps_the_pipeline() -> None:
    """A call chained before MATCH emits both clauses in call order."""
    query = Query.call("db.labels").yield_("label")
    query.match("n", labels="Person").return_("n.name", "label")
    assert statement(query) == "CALL db.labels() YIELD label MATCH (n:Person) RETURN n.name, label"


def test_yielded_name_and_bindings_are_in_scope_after_call() -> None:
    """The yielded name and the earlier bindings both stay readable."""
    query = (
        Query.match("n", labels="Person")
        .call("db.labels")
        .yield_("label")
        .return_("n.name", "label")
    )
    assert statement(query) == "MATCH (n:Person) CALL db.labels() YIELD label RETURN n.name, label"


def test_yield_alias_replaces_the_field_name() -> None:
    """Only the alias is bound, not the original procedure output name."""
    query = Query.call("db.labels").yield_("label AS l").return_("l")
    assert statement(query) == "CALL db.labels() YIELD label AS l RETURN l"

    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels").yield_("label AS l").return_(ident("label")).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "label" in str(exc_info.value)


def test_unyielded_name_is_not_in_scope() -> None:
    """A procedure output name that was not yielded is the usual scope error."""
    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels").return_(ident("label")).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "not in scope" in str(exc_info.value)


def test_where_after_call_is_a_linear_filter() -> None:
    """A WHERE written after a call filters the yielded rows."""
    query = Query.call("db.labels").yield_("label").where(ident("label") != "x").return_("label")
    assert (
        statement(query) == "CALL db.labels() YIELD label WITH * WHERE label <> $__v0 RETURN label"
    )
    assert (
        statement(query, "cypher_25")
        == "CALL db.labels() YIELD label FILTER label <> $__v0 RETURN label"
    )
    spec = query.to_spec_dict()
    rebuilt = compile_query_from_spec(spec, "cypher")
    assert rebuilt["statement"] == statement(query)


def test_two_calls_in_one_pipeline() -> None:
    """Two calls chained on one builder both reach the statement."""
    query = Query.call("db.labels").yield_("label")
    query.call("db.relationshipTypes").yield_("relationshipType").return_("label")
    assert (
        statement(query)
        == "CALL db.labels() YIELD label CALL db.relationshipTypes() YIELD relationshipType RETURN label"
    )


def test_where_after_call_is_flushed_before_a_mutation() -> None:
    """The call filter runs before CREATE, so only filtered rows are written."""
    query = (
        Query.call("db.labels")
        .yield_("label")
        .where(ident("label") == "A")
        .create()
        .node("n", labels="Created")
        .return_("label")
    )
    assert statement(query) == (
        "CALL db.labels() YIELD label WITH * WHERE label = $__v0 CREATE (n:Created) RETURN label"
    )
    assert statement(query, "cypher_25") == (
        "CALL db.labels() YIELD label FILTER label = $__v0 CREATE (n:Created) RETURN label"
    )


def test_where_after_call_filters_only_that_call() -> None:
    """A second CALL sees the already-filtered first call, not a late filter."""
    query = (
        Query.call("db.labels")
        .yield_("label")
        .where(ident("label") != "x")
        .call("db.relationshipTypes")
        .yield_("relationshipType")
        .return_("label")
    )
    assert statement(query) == (
        "CALL db.labels() YIELD label WITH * WHERE label <> $__v0 "
        "CALL db.relationshipTypes() YIELD relationshipType RETURN label"
    )


def test_call_where_cannot_read_a_name_bound_by_a_later_match() -> None:
    """The filter is emitted before MATCH, so it cannot see MATCH's binding."""
    with pytest.raises(VoyagerError) as exc_info:
        (
            Query.call("db.labels")
            .yield_("label")
            .where(ident("n") > 1)
            .match("n", labels="Person")
            .return_("n.name")
            .compile("cypher")
        )
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "not in scope" in str(exc_info.value)


def test_terminal_call_after_another_clause_is_refused_on_every_dialect() -> None:
    """No engine runs a query that ends in CALL after another clause."""
    for dialect in (*DIALECTS_THAT_CALL, "age"):
        with pytest.raises(VoyagerError) as exc_info:
            (Query.match("p", labels="Person").call("db.labels").yield_("label").compile(dialect))
        assert exc_info.value.code == "INVALID_CLAUSE", dialect
        assert "ends with CALL" in str(exc_info.value), dialect

    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels").yield_("label").where(ident("label") != "x").compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "ends with CALL" in str(exc_info.value)


def test_dangling_modifier_after_a_call_is_refused() -> None:
    """A modifier with no RETURN or WITH to consume it is named, not dropped."""
    cases = [
        ("ORDER BY", Query.call("db.labels").yield_("label").order_by("label")),
        ("SKIP", Query.call("db.labels").yield_("label").skip(2)),
        ("LIMIT", Query.call("db.labels").yield_("label").limit(5)),
        ("DISTINCT", Query.call("db.labels").yield_("label").distinct()),
    ]
    for modifier, query in cases:
        with pytest.raises(VoyagerError) as exc_info:
            query.compile("cypher")
        assert exc_info.value.code == "INVALID_CLAUSE", modifier
        assert modifier in str(exc_info.value), modifier

    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels").yield_("label").return_().compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "projection" in str(exc_info.value)


def test_return_consumes_a_modifier_after_a_call() -> None:
    """A RETURN keeps the LIMIT instead of the fast path dropping it."""
    query = Query.call("db.labels").yield_("label").limit(5).return_("label")
    assert statement(query) == "CALL db.labels() YIELD label RETURN label LIMIT 5"


def test_yield_after_return_is_refused() -> None:
    """YIELD follows the same clause-order rule as every other clause."""
    with pytest.raises(VoyagerError) as exc_info:
        (
            Query.call("db.labels")
            .yield_("label")
            .return_("label")
            .yield_("label AS l")
            .compile("cypher")
        )
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "YIELD after RETURN" in str(exc_info.value)


def test_duplicate_yield_output_names_are_refused() -> None:
    """Each YIELD entry must bind a distinct name."""
    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels").yield_("label", "label").compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "duplicate yield output name" in str(exc_info.value)

    with pytest.raises(VoyagerError) as spec_error:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "yield": ["label", "label"]}},
            "cypher",
        )
    assert spec_error.value.code == "INVALID_SPEC"
    assert spec_error.value.path == "/call/yield/1"


def test_terminal_pipeline_call_spec_is_rejected_at_the_call() -> None:
    """A pipeline that ends in CALL is INVALID_SPEC at the call item."""
    document = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"call": {"name": "db.labels", "yield": ["label"]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(document, "cypher")
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/pipeline/1/call"

    filtered = {
        "spec_version": 1,
        "pipeline": [
            {"call": {"name": "db.labels", "yield": ["label"]}},
            {"linear": ["filter", ["bin", "neq", ["ident", "label"], ["lit", "x"]]]},
        ],
    }
    with pytest.raises(VoyagerError) as filter_error:
        compile_query_from_spec(filtered, "cypher")
    assert filter_error.value.code == "INVALID_SPEC"
    assert filter_error.value.path == "/pipeline/0/call"


def test_call_after_return_is_refused() -> None:
    """A call after RETURN raises instead of emitting an invalid statement."""
    with pytest.raises(VoyagerError) as exc_info:
        Query.match("n", labels="Person").return_("n.name").call("db.labels").compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "CALL after RETURN" in str(exc_info.value)


def test_call_is_allowed_in_every_union_branch_position() -> None:
    """A call may sit in the first, middle or last UNION branch."""

    def call_branch() -> Query:
        return Query.call("db.labels").yield_("label AS name").return_("name")

    def match_branch(model_label: str) -> Query:
        return Query.match("p", labels=model_label).return_(name=ident("p.name"))

    first = call_branch()
    first.union(match_branch("Person"))
    assert statement(first) == (
        "CALL db.labels() YIELD label AS name RETURN name UNION "
        "MATCH (p:Person) RETURN p.name AS name"
    )
    first_spec = first.to_spec_dict()
    assert compile_query_from_spec(first_spec, "cypher")["statement"] == statement(first)

    middle = match_branch("Person")
    middle.union(call_branch())
    middle.union(match_branch("Employee"))
    assert statement(middle) == (
        "MATCH (p:Person) RETURN p.name AS name UNION "
        "CALL db.labels() YIELD label AS name RETURN name UNION "
        "MATCH (p:Employee) RETURN p.name AS name"
    )

    last = match_branch("Person")
    last.union(match_branch("Employee"))
    last.union(call_branch())
    assert statement(last) == (
        "MATCH (p:Person) RETURN p.name AS name UNION "
        "MATCH (p:Employee) RETURN p.name AS name UNION "
        "CALL db.labels() YIELD label AS name RETURN name"
    )


def test_union_spec_accepts_a_call_in_the_first_branch() -> None:
    """The spec union consumer does not special-case branch 1."""
    document = {
        "spec_version": 1,
        "union": [
            {
                "pipeline": [
                    {"call": {"name": "db.labels", "yield": ["label AS name"]}},
                    {"return": {"projections": [["expr", ["ident", "name"], None]]}},
                ]
            },
            {
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "p", "name", "name"]],
            },
        ],
    }
    compiled = compile_query_from_spec(document, "cypher")
    assert compiled["statement"] == (
        "CALL db.labels() YIELD label AS name RETURN name UNION "
        "MATCH (p:Person) RETURN p.name AS name"
    )


def test_yield_output_name_colliding_with_an_earlier_binding_is_refused() -> None:
    """YIELD cannot redeclare a name an earlier clause already bound."""
    with pytest.raises(VoyagerError) as exc_info:
        (
            Query.match("label", labels="Person")
            .call("db.labels")
            .yield_("label")
            .return_("label")
            .compile("cypher")
        )
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "already bound" in str(exc_info.value)

    with pytest.raises(VoyagerError) as alias_error:
        (
            Query.match("p", labels="Person")
            .call("db.labels")
            .yield_("label AS p")
            .return_("p")
            .compile("cypher")
        )
    assert alias_error.value.code == "INVALID_CLAUSE"
    assert "already bound" in str(alias_error.value)

    document = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "label", ["Person"]]]]}},
            {"call": {"name": "db.labels", "yield": ["label"]}},
            {"return": {"projections": [["expr", ["ident", "label"], None]]}},
        ],
    }
    with pytest.raises(VoyagerError) as spec_error:
        compile_query_from_spec(document, "cypher")
    assert spec_error.value.code == "INVALID_SPEC"
    assert spec_error.value.path == "/pipeline/1/call/yield/0"


def test_yield_separator_must_be_a_single_ascii_space() -> None:
    """Tabs, newlines, doubled and surrounding spaces are refused."""
    for entry in [" label", "label ", "label  AS l", "label\tAS\tl", "label\nAS\nl"]:
        with pytest.raises(VoyagerError) as exc_info:
            Query.call("db.labels").yield_(entry).compile("cypher")
        assert exc_info.value.code == "INVALID_CLAUSE", repr(entry)

    with pytest.raises(VoyagerError) as spec_error:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "yield": ["label\tAS\tl"]}},
            "cypher",
        )
    assert spec_error.value.code == "INVALID_SPEC"
    assert spec_error.value.path == "/call/yield/0"


def test_typed_container_arguments_are_converted_for_the_native_layer() -> None:
    """A list/dict variable is accepted and bound as a list/dict, while a str stays scalar."""
    nums: list[int] = [1, 2]
    embedding: list[float] = [0.5, 0.25]
    config: dict[str, int] = {"k": 1}
    query = Query.call("apoc.coll.sum", nums, embedding, config, "text")
    assert statement(query) == "CALL apoc.coll.sum($__v0, $__v1, $__v2, $__v3)"
    assert query.compile("cypher").parameters == {
        "__v0": [1, 2],
        "__v1": [0.5, 0.25],
        "__v2": {"k": 1},
        "__v3": "text",
    }


def test_bytes_procedure_argument_is_rejected_at_runtime() -> None:
    """The covariant container type must not let bytes through to the compiler."""
    with pytest.raises(VoyagerError) as exc_info:
        Query.call("db.labels", b"bytes").compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Unsupported parameter type" in str(exc_info.value)


def test_root_call_spec_round_trips_on_every_dialect_that_supports_it() -> None:
    """A root `call` document compiles to the same statement the fluent API emits."""
    spec = {"spec_version": 1, "call": {"name": "db.labels", "yield": ["label"]}}
    for dialect in DIALECTS_THAT_CALL:
        compiled = compile_query_from_spec(spec, dialect)
        assert compiled["statement"] == "CALL db.labels() YIELD label"
    age = compile_query_from_spec(spec, "age")
    assert age["statement"] == (
        "SELECT * FROM cypher('age_graph', $$ CALL db.labels() YIELD label $$) "
        'AS ("result" agtype)'
    )


def test_pipeline_call_spec_round_trips() -> None:
    """A pipeline call item compiles and exports back to the identical document."""
    query = (
        Query.match("n", labels="Person")
        .call("db.labels")
        .yield_("label")
        .return_("n.name", "label")
    )
    spec = query.to_spec_dict()
    assert spec["pipeline"][1] == {
        "call": {"name": "db.labels", "arguments": [], "yield": ["label"]}
    }
    for dialect in DIALECTS_THAT_CALL:
        compiled = compile_query_from_spec(spec, dialect)
        assert compiled["statement"] == statement(query, dialect)
        assert compiled["parameters"] == query.compile(dialect).parameters


def test_vector_and_fulltext_search_export_and_round_trip() -> None:
    """The vector and full-text helpers export as `call` and round-trip exactly."""
    queries = [
        Query.vector_search("idx", [0.1, 0.2], k=3, yield_node="n", yield_score="s"),
        Query.fulltext_search("idx", "hello", yield_node="n", yield_score="s"),
    ]
    for query in queries:
        spec = query.to_spec_dict()
        assert set(spec) == {"spec_version", "spec_revision", "call"}
        assert spec["call"]["name"].startswith("db.index.")
        assert spec["call"]["yield"] == ["node AS n", "score AS s"]
        for dialect in DIALECTS_THAT_CALL:
            compiled = compile_query_from_spec(spec, dialect)
            fluent = query.compile(dialect)
            assert compiled["statement"] == fluent.statement
            assert compiled["parameters"] == fluent.parameters


def test_call_arguments_are_parameters() -> None:
    """Arguments travel as parameters, never as inlined statement text."""
    query = Query.call("db.index.fulltext.queryNodes", "idx", "hello")
    assert statement(query) == "CALL db.index.fulltext.queryNodes($__v0, $__v1)"
    spec = query.to_spec_dict()
    assert spec["call"]["arguments"] == [["lit", "idx"], ["lit", "hello"]]
    rebuilt = compile_query_from_spec(spec, "cypher")
    assert rebuilt["statement"] == statement(query)


@pytest.mark.parametrize(
    "payload",
    ["a$$b", "a`b", 'a"b', "a\\b", "a\nb", "a;b", "a//b", "a}b", "a b", "", ".x", "x.", "a..b"],
)
def test_injected_procedure_name_is_refused(payload: str) -> None:
    """A procedure name can never carry statement text."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec({"spec_version": 1, "call": {"name": payload}}, "cypher")
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/call/name"

    for dialect in DIALECTS_THAT_CALL:
        with pytest.raises(VoyagerError) as fluent_error:
            Query.call(payload).yield_("x").compile(dialect)
        assert fluent_error.value.code == "INVALID_CLAUSE", dialect


@pytest.mark.parametrize(
    "payload",
    [
        "a$$b",
        "a`b",
        'a"b',
        "a\\b",
        "a\nb",
        "a;b",
        "a//b",
        "a}b",
        "a b",
        "",
        ".x",
        "a.b.c",
        "a AS b AS c",
    ],
)
def test_injected_yield_item_is_refused(payload: str) -> None:
    """A yield entry is `<identifier>` or `<identifier> AS <identifier>`."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "yield": [payload]}}, "cypher"
        )
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/call/yield/0"

    for dialect in DIALECTS_THAT_CALL:
        with pytest.raises(VoyagerError) as fluent_error:
            Query.call("db.labels").yield_(payload).compile(dialect)
        assert fluent_error.value.code == "INVALID_CLAUSE", dialect


@pytest.mark.parametrize("dialect", DIALECTS_WITHOUT_CALL)
def test_dialects_without_procedure_calls_refuse_them(dialect: str) -> None:
    """SQL/PGQ and DuckPGQ reject a procedure call with UNSUPPORTED_FEATURE."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "yield": ["label"]}}, dialect
        )
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    standalone = Query.call("db.labels").yield_("label")
    with pytest.raises(VoyagerError) as fluent_error:
        standalone.compile(dialect)
    assert fluent_error.value.code == "UNSUPPORTED_FEATURE"

    pipeline = Query.match("n", labels="Person").call("db.labels").yield_("label").return_("label")
    with pytest.raises(VoyagerError) as pipeline_error:
        pipeline.compile(dialect)
    assert pipeline_error.value.code == "UNSUPPORTED_FEATURE"


def test_call_spec_rejects_conflicting_root_keys() -> None:
    """A root call is the whole statement, so other clause keys are refused."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {
                "spec_version": 1,
                "call": {"name": "db.labels"},
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            },
            "cypher",
        )
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/matches"


def test_call_spec_rejects_unknown_keys() -> None:
    """The procedure call object key set is closed."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "args": []}}, "cypher"
        )
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/call/args"


def test_call_spec_rejects_unbound_argument() -> None:
    """A standalone call argument cannot read a name."""
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {"spec_version": 1, "call": {"name": "db.labels", "arguments": [["ident", "p"]]}},
            "cypher",
        )
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/call/arguments/0/1"


def test_call_kwargs_order_is_stable() -> None:
    """Keyword arguments map to parameters in Python keyword order, every run."""
    first = Query.call("apoc.coll.sum", 0, alpha=1, beta=2, gamma=3).compile("cypher")
    for _ in range(5):
        again = Query.call("apoc.coll.sum", 0, alpha=1, beta=2, gamma=3).compile("cypher")
        assert again.parameters == first.parameters
    assert first.parameters == {"__v0": 0, "__v1": 1, "__v2": 2, "__v3": 3}


def test_call_spec_accepts_execution_mode() -> None:
    """A root call keeps the execution mode prefix."""
    compiled = compile_query_from_spec(
        {
            "spec_version": 1,
            "execution_mode": "explain",
            "call": {"name": "dbms.components", "yield": ["name"]},
        },
        "cypher",
    )
    assert compiled["statement"] == "EXPLAIN CALL dbms.components() YIELD name"


def test_existing_flat_documents_are_unchanged() -> None:
    """A flat MATCH/RETURN document still exports and compiles as before."""
    query = Query.match("p", labels="Person").return_("p.name")
    spec = query.to_spec_dict()
    assert "call" not in spec
    assert json.loads(query.to_json()) == spec
