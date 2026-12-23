"""Query Spec ordered pipelines, UNION branches, and the Python union API."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    Field,
    Node,
    Query,
    VoyagerError,
    compile_query_from_spec,
)
from voyager_ogm.models import reset_alias_counters


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


class PipelineUnionPerson(Node):
    __labels__ = ["PipelineUnionPerson"]

    name = Field()
    age = Field()
    tags = Field()


def _union(all_rows: bool) -> Query:
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    left = Query.match(p).where(p.age > 20)
    left.return_(name=p.name)
    right = Query.match(q).where(q.age > 30)
    right.return_(name=q.name)
    return left.union_all(right) if all_rows else left.union(right)


def test_python_union_and_union_all_round_trip() -> None:
    for all_rows, key, operator in (
        (False, "union", " UNION "),
        (True, "union_all", " UNION ALL "),
    ):
        reset_alias_counters()
        query = _union(all_rows)
        expected = query.compile("cypher").statement
        assert operator in expected, expected

        spec = query.to_spec_dict()
        assert key in spec and len(spec[key]) == 2, spec
        compiled = compile_query_from_spec(spec, "cypher")
        assert compiled["statement"] == expected
        assert compiled["parameters"] == query.compile("cypher").parameters


def test_python_union_outer_order_and_pagination() -> None:
    for descending in (False, True):
        reset_alias_counters()
        p = PipelineUnionPerson.alias("p")
        q = PipelineUnionPerson.alias("q")
        query = Query.match(p).return_(name=p.name).union(Query.match(q).return_(name=q.name))
        if descending:
            query.order_by_desc("name")
        else:
            query.order_by("name")
        query.limit(2)
        spec = query.to_spec_dict()
        assert spec["order_by"] == [[["ident", "name"], not descending]], spec
        assert spec["limit"] == 2, spec
        for dialect in ("cypher", "cypher_25", "age", "iso_gql", "sql_pgq", "duck_pgq"):
            try:
                fluent = query.compile(dialect).statement
            except VoyagerError as error:
                with pytest.raises(VoyagerError) as spec_error:
                    compile_query_from_spec(spec, dialect)
                assert spec_error.value.code == error.code, dialect
                continue
            imported = compile_query_from_spec(spec, dialect)["statement"]
            assert imported == fluent, dialect


def test_python_union_rejects_mixed_operators() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    r = PipelineUnionPerson.alias("r")
    query = Query.match(p).return_(name=p.name)
    query.union(Query.match(q).return_(name=q.name))
    with pytest.raises(VoyagerError) as exc_info:
        query.union_all(Query.match(r).return_(name=r.name))
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "cannot be mixed" in str(exc_info.value), str(exc_info.value)


def test_python_multi_stage_pipeline_round_trips() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    query = Query.match(p).with_(p).match(q).return_(left=p.name, right=q.name)
    expected = query.compile("cypher").statement
    assert "WITH p MATCH (q:" in expected, expected

    spec = query.to_spec_dict()
    assert isinstance(spec["pipeline"], list), spec
    assert spec["pipeline"][1]["with"]["projections"] == [["expr", ["ident", "p"], None]]
    assert compile_query_from_spec(spec, "cypher")["statement"] == expected


def test_spec_pipeline_expression_unwind_compiles() -> None:
    spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["PipelineUnionPerson"]]]]}},
            {"unwind": [["prop", "p", "tags"], "tag"]},
            {
                "return": {
                    "projections": [
                        ["field", "p", "name", None],
                        ["expr", ["ident", "tag"], None],
                    ]
                }
            },
        ],
    }
    compiled = compile_query_from_spec(spec, "cypher")
    assert compiled["statement"] == (
        "MATCH (p:PipelineUnionPerson) UNWIND p.tags AS tag RETURN p.name, tag"
    )


def test_spec_union_branches_must_match_column_names() -> None:
    spec = {
        "spec_version": 1,
        "union": [
            {
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "p", "name", "name"]],
            },
            {
                "spec_version": 1,
                "matches": [{"paths": [[["node", "q", ["Person"]]]]}],
                "projections": [["field", "q", "name", "other"]],
            },
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/union/1", str(exc_info.value)
    assert "UNION branch 2" in str(exc_info.value), str(exc_info.value)


def test_spec_pipeline_cannot_be_combined_with_flat_keys() -> None:
    spec = {
        "spec_version": 1,
        "pipeline": [{"match": {"paths": [[["node", "p", ["Person"]]]]}}],
        "projections": [["field", "p", "name", None]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/pipeline", str(exc_info.value)


def test_bare_variable_with_round_trips_flat_and_pipeline() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    flat = Query.match(p).with_("p").set(p.age == 30).return_(p.name)
    expected = flat.compile("cypher").statement
    flat_spec = flat.to_spec_dict()
    assert flat_spec["with_clauses"][0]["projections"] == [["expr", ["ident", "p"], None]], (
        flat_spec
    )
    assert compile_query_from_spec(flat_spec, "cypher")["statement"] == expected

    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    direct = Query.match(p).with_("p").return_(p.name)
    expected = direct.compile("cypher").statement
    direct_spec = direct.to_spec_dict()
    assert direct_spec["with_clauses"][0]["projections"] == [["expr", ["ident", "p"], None]], (
        direct_spec
    )
    assert compile_query_from_spec(direct_spec, "cypher")["statement"] == expected

    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    pipeline = Query.match(p).with_("p").match(q).return_(p.name, q.name)
    expected = pipeline.compile("cypher").statement
    pipeline_spec = pipeline.to_spec_dict()
    assert pipeline_spec["pipeline"][1]["with"]["projections"] == [
        ["expr", ["ident", "p"], None]
    ], pipeline_spec
    assert compile_query_from_spec(pipeline_spec, "cypher")["statement"] == expected


def test_legacy_empty_property_with_still_projects_the_variable() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{"projections": [["expr", ["prop", "p", ""], None]]}],
        "mutations": [["set", "p", "age", ["lit", 30]]],
        "projections": [["field", "p", "name", None]],
    }
    assert compile_query_from_spec(spec, "cypher")["statement"] == (
        "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    )


def test_python_union_chain_after_whole_union_pagination_raises() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    r = PipelineUnionPerson.alias("r")
    a = Query.match(p).return_(name=p.name)
    b = Query.match(q).return_(name=q.name)
    c = Query.match(r).return_(name=r.name)
    with pytest.raises(VoyagerError) as exc_info:
        a.union(b).order_by("name").limit(1).union(c)
    assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
    assert "already has its own ORDER BY/SKIP/LIMIT" in str(exc_info.value)


def test_spec_rejects_nested_ordered_union_at_the_branch() -> None:
    def flat(variable: str, label: str) -> dict:
        return {
            "spec_version": 1,
            "matches": [{"paths": [[["node", variable, [label]]]]}],
            "projections": [["field", variable, "name", "name"]],
        }

    ordered = {
        "spec_version": 1,
        "union": [flat("p", "A"), flat("q", "B")],
        "order_by": [[["ident", "name"], True]],
        "limit": 1,
    }
    for index, branches in (
        (0, [ordered, flat("r", "C")]),
        (1, [flat("r", "C"), ordered]),
    ):
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec({"spec_version": 1, "union": branches}, "cypher_25")
        assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
        assert exc_info.value.path == f"/union/{index}", str(exc_info.value)


def test_spec_rejects_union_branch_execution_mode() -> None:
    def flat(variable: str, label: str) -> dict:
        return {
            "spec_version": 1,
            "matches": [{"paths": [[["node", variable, [label]]]]}],
            "projections": [["field", variable, "name", "name"]],
        }

    for index in (0, 1):
        branches = [flat("p", "A"), flat("q", "B")]
        branches[index]["execution_mode"] = "explain"
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec({"spec_version": 1, "union": branches}, "cypher")
        assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
        assert exc_info.value.path == f"/union/{index}/execution_mode", str(exc_info.value)


def test_spec_rejects_whole_union_order_by_property_form() -> None:
    def flat(variable: str, label: str) -> dict:
        return {
            "spec_version": 1,
            "matches": [{"paths": [[["node", variable, [label]]]]}],
            "projections": [["field", variable, "name", "name"]],
        }

    spec = {
        "spec_version": 1,
        "union": [flat("p", "A"), flat("q", "B")],
        "order_by": [["name", "length", True]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher_25")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/order_by/0", str(exc_info.value)


def test_pipeline_scope_errors_use_the_item_keys() -> None:
    match_spec = {
        "spec_version": 1,
        "pipeline": [
            {
                "match": {
                    "paths": [[["node", "p", ["Person"]]]],
                    "where": ["label", "mystery", ["X"]],
                }
            },
            {"return": {"projections": [["field", "p", "name", None]]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(match_spec, "cypher")
    assert exc_info.value.path == "/pipeline/0/match/where/1", str(exc_info.value)

    with_spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"with": {"projections": [["expr", ["ident", "mystery"], None]]}},
            {"return": {"projections": [["field", "p", "name", None]]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(with_spec, "cypher")
    assert exc_info.value.path == "/pipeline/1/with/projections/0/1/1", str(exc_info.value)
    assert "pipeline[1].with" in str(exc_info.value), str(exc_info.value)
    assert "with_clauses" not in str(exc_info.value), str(exc_info.value)

    linear_spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"linear": ["let", "x", ["prop", "p", "age"]]},
            {
                "linear": [
                    "filter",
                    ["bin", "gt", ["ident", "mystery"], ["lit", 5]],
                ]
            },
            {"return": {"projections": [["expr", ["ident", "x"], "x"]]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(linear_spec, "cypher")
    assert exc_info.value.path == "/pipeline/2/linear/1/2/1", str(exc_info.value)


def test_pipeline_linear_load_csv_and_return_members_compile() -> None:
    linear = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"linear": ["let", "x", ["bin", "+", ["prop", "p", "age"], ["lit", 1]]]},
            {"linear": ["filter", ["bin", "gt", ["ident", "x"], ["lit", 5]]]},
            {"return": {"projections": [["expr", ["ident", "x"], "x"]]}},
        ],
    }
    assert compile_query_from_spec(linear, "cypher")["statement"] == (
        "MATCH (p:Person) WITH *, p.age + $__v0 AS x WHERE x > $__v1 RETURN x AS x"
    )
    load_csv = {
        "spec_version": 1,
        "pipeline": [
            {"load_csv": ["file:///people.csv", True, "row"]},
            {"return": {"projections": [["field", "row", "name", "name"]]}},
        ],
    }
    assert compile_query_from_spec(load_csv, "cypher")["statement"] == (
        "LOAD CSV WITH HEADERS FROM $__v0 AS row RETURN row.name AS name"
    )
    return_members = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {
                "return": {
                    "projections": [["field", "p", "name", "name"]],
                    "distinct": True,
                    "order_by": [[["ident", "name"], False]],
                    "skip": 2,
                    "limit": 3,
                }
            },
        ],
    }
    assert compile_query_from_spec(return_members, "cypher")["statement"] == (
        "MATCH (p:Person) RETURN DISTINCT p.name AS name ORDER BY name DESC SKIP 2 LIMIT 3"
    )


def test_pipeline_branch_inside_a_union_compiles() -> None:
    pipeline_branch = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"with": {"projections": [["expr", ["ident", "p"], None]]}},
            {"match": {"paths": [[["node", "q", ["Person"]]]]}},
            {"return": {"projections": [["field", "p", "name", "name"]]}},
        ],
    }
    flat_branch = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "r", ["Employee"]]]]}],
        "projections": [["field", "r", "name", "name"]],
    }
    for branches in (
        [pipeline_branch, flat_branch],
        [flat_branch, pipeline_branch],
    ):
        statement = compile_query_from_spec({"spec_version": 1, "union": branches}, "cypher")[
            "statement"
        ]
        assert "WITH p MATCH (q:Person)" in statement, statement


def test_with_alias_order_round_trips_flat_and_pipeline() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    flat = Query.match(p).with_(n=p.name).order_by("n").limit(2).return_("n")
    expected = flat.compile("cypher").statement
    assert compile_query_from_spec(flat.to_spec_dict(), "cypher")["statement"] == expected

    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    pipeline = Query.match(p).with_(n=p.name).order_by("n").limit(2).match(q).return_("n", q.name)
    expected = pipeline.compile("cypher").statement
    spec = pipeline.to_spec_dict()
    assert isinstance(spec["pipeline"], list), spec
    assert compile_query_from_spec(spec, "cypher")["statement"] == expected


def test_with_bare_variable_followed_by_each_clause_round_trips() -> None:
    def queries() -> list[Query]:
        p = PipelineUnionPerson.alias("p")
        q = PipelineUnionPerson.alias("q")
        return [
            Query.match(p).with_("p").unwind("items", "item").return_(p.name, "item"),
            Query.match(p).with_("p").let_("x", p.age + 1).return_(p.name, "x"),
            Query.match(p).with_("p").filter_(p.age > 5).return_(p.name),
            Query.match(p).with_("p").create().node(q, ["Q"]).return_(p.name),
            Query.match(p).with_("p").delete("p").return_(p.name),
            Query.match(p).with_("p").set(p.age == 30, p.name == "x").return_(p.name),
            Query.match(p).with_("p").load_csv("file:///people.csv", True, "row").return_(p.name),
            Query.match(p)
            .with_("p")
            .order_by("p")
            .limit(2)
            .match(PipelineUnionPerson.alias("q"))
            .return_(p.name),
        ]

    for query in queries():
        expected = query.compile("cypher").statement
        spec = query.to_spec_dict()
        assert compile_query_from_spec(spec, "cypher")["statement"] == expected, spec


def test_pipeline_with_distinct_and_optional_match_compile() -> None:
    with_distinct = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {
                "with": {
                    "projections": [["field", "p", "name", "n"]],
                    "distinct": True,
                    "order_by": [[["ident", "n"], True]],
                    "limit": 2,
                }
            },
            {"return": {"projections": [["expr", ["ident", "n"], None]]}},
        ],
    }
    assert compile_query_from_spec(with_distinct, "cypher")["statement"] == (
        "MATCH (p:Person) WITH DISTINCT p.name AS n ORDER BY n ASC LIMIT 2 RETURN n"
    )

    optional_match = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {
                "match": {
                    "paths": [
                        [
                            ["node", "p", []],
                            ["edge", "outgoing", ["KNOWS"], None, 1, 1, None],
                            ["node", "q", []],
                        ]
                    ],
                    "optional": True,
                }
            },
            {
                "return": {
                    "projections": [
                        ["expr", ["prop", "p", "name"], "p"],
                        ["expr", ["prop", "q", "name"], "q"],
                    ]
                }
            },
        ],
    }
    assert compile_query_from_spec(optional_match, "cypher")["statement"] == (
        "MATCH (p:Person) OPTIONAL MATCH (p)-[:KNOWS]->(q) RETURN p.name AS p, q.name AS q"
    )


def test_return_distinct_order_by_round_trips() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    query = Query.match(p).return_("p", distinct=True).order_by("p")
    expected = query.compile("cypher").statement
    spec = query.to_spec_dict()
    assert spec["projections"] == [["expr", ["ident", "p"], None]], spec
    assert spec["order_by"] == [[["ident", "p"], True]], spec
    assert compile_query_from_spec(spec, "cypher")["statement"] == expected


def test_single_stage_pipeline_compiles() -> None:
    spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"return": {"projections": [["field", "p", "name", "name"]]}},
        ],
    }
    assert compile_query_from_spec(spec, "cypher")["statement"] == (
        "MATCH (p:Person) RETURN p.name AS name"
    )


def test_union_root_execution_mode_export_and_import() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    left = Query.match(p).return_(name=p.name)
    right = Query.match(q).return_(name=q.name)
    query = left.union(right).explain()
    spec = query.to_spec_dict()
    assert spec["execution_mode"] == "explain", spec
    compiled = compile_query_from_spec(spec, "cypher_25")
    assert compiled["statement"] == query.compile("cypher_25").statement
    assert compiled["statement"].startswith("EXPLAIN "), compiled["statement"]


def _flat_branch(variable: str, label: str) -> dict:
    return {
        "spec_version": 1,
        "matches": [{"paths": [[["node", variable, [label]]]]}],
        "projections": [["field", variable, "name", "name"]],
    }


def test_python_union_order_by_rejects_non_identifier() -> None:
    for build in (
        lambda query: query.order_by("name.length"),
        lambda query: query.order_by_desc("name.length"),
    ):
        reset_alias_counters()
        p = PipelineUnionPerson.alias("p")
        q = PipelineUnionPerson.alias("q")
        query = Query.match(p).return_(name=p.name).union(Query.match(q).return_(name=q.name))
        build(query)
        with pytest.raises(VoyagerError) as exc_info:
            query.compile("cypher_25")
        assert exc_info.value.code == "INVALID_CLAUSE", str(exc_info.value)
        assert "output column" in str(exc_info.value), str(exc_info.value)


def test_spec_rejects_whole_union_order_by_property_expression() -> None:
    spec = {
        "spec_version": 1,
        "union": [_flat_branch("p", "A"), _flat_branch("q", "B")],
        "order_by": [[["prop", "name", "length"], True]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher_25")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/order_by/0", str(exc_info.value)


def test_spec_nested_union_empty_order_by_is_a_no_op() -> None:
    nested = {
        "spec_version": 1,
        "union": [_flat_branch("p", "A"), _flat_branch("q", "B")],
        "order_by": [],
    }
    spec = {"spec_version": 1, "union": [nested, _flat_branch("r", "C")]}
    statement = compile_query_from_spec(spec, "cypher_25")["statement"]
    assert "ORDER BY" not in statement, statement

    deeper = {
        "spec_version": 1,
        "union": [
            {
                "spec_version": 1,
                "union": [
                    _flat_branch("p", "A"),
                    {
                        "spec_version": 1,
                        "union": [_flat_branch("q", "B"), _flat_branch("r", "C")],
                        "order_by": [],
                    },
                ],
            },
            _flat_branch("s", "D"),
        ],
    }
    assert compile_query_from_spec(deeper, "cypher_25")["statement"]


def test_pipeline_ends_in_with_is_rejected() -> None:
    spec = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["PipelineUnionPerson"]]]]}},
            {"with": {"projections": [["expr", ["ident", "p"], None]]}},
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/pipeline/1", str(exc_info.value)
    assert "ending in WITH needs root projections" in str(exc_info.value)

    terminated = {
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["PipelineUnionPerson"]]]]}},
            {"with": {"projections": [["expr", ["ident", "p"], None]]}},
            {"mutation": ["set", "p", "age", ["lit", 1]]},
        ],
    }
    assert compile_query_from_spec(terminated, "cypher")["statement"] == (
        "MATCH (p:PipelineUnionPerson) WITH p SET p.age = $__v0"
    )


def test_pipeline_scope_after_dropping_with_names_the_with_item() -> None:
    base = [
        {"match": {"paths": [[["node", "p", ["PipelineUnionPerson"]]]]}},
        {"with": {"projections": [["expr", ["ident", "p"], "x"]]}},
    ]
    for tail in (
        [{"mutation": ["set", "p", "age", ["lit", 1]]}],
        [{"return": {"projections": [["field", "p", "name", "name"]]}}],
    ):
        spec = {"spec_version": 1, "pipeline": base + tail}
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(spec, "cypher")
        assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
        assert "pipeline[1].with" in str(exc_info.value), str(exc_info.value)
        assert "with_clauses" not in str(exc_info.value), str(exc_info.value)


def test_flat_bare_name_order_matches_the_exported_spec() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    query = Query.match(p).return_(name=p.name).order_by("name")
    spec = query.to_spec_dict()
    assert spec["order_by"] == [[["ident", "name"], True]], spec
    for dialect in ("cypher", "cypher_25", "age", "iso_gql", "sql_pgq", "duck_pgq"):
        assert (
            compile_query_from_spec(spec, dialect)["statement"] == query.compile(dialect).statement
        ), dialect


def test_union_branch_scope_errors_keep_the_branch_pointer() -> None:
    def flat(variable: str, label: str, where: list | None = None) -> dict:
        spec = _flat_branch(variable, label)
        if where is not None:
            spec["matches"][0]["where"] = where
        return spec

    where_spec = {
        "spec_version": 1,
        "union": [
            flat("p", "A"),
            flat("q", "B", ["bin", "gt", ["prop", "mystery", "age"], ["lit", 1]]),
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(where_spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/union/1/matches/0/where/2/1", str(exc_info.value)

    with_spec = {
        "spec_version": 1,
        "union_all": [
            flat("p", "A"),
            {
                "spec_version": 1,
                "matches": [{"paths": [[["node", "q", ["B"]]]]}],
                "with_clauses": [{"projections": [["expr", ["ident", "mystery"], None]]}],
                "projections": [["field", "q", "name", "name"]],
            },
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(with_spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/union_all/1/with_clauses/0/projections/0/1/1", str(
        exc_info.value
    )

    mutation_spec = {
        "spec_version": 1,
        "union": [
            flat("p", "A"),
            {
                "spec_version": 1,
                "matches": [{"paths": [[["node", "q", ["B"]]]]}],
                "with_clauses": [{"projections": [["expr", ["ident", "q"], "x"]]}],
                "mutations": [["set", "q", "age", ["lit", 1]]],
                "projections": [["expr", ["ident", "x"], "name"]],
            },
        ],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(mutation_spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC", str(exc_info.value)
    assert exc_info.value.path == "/union/1/mutations/0/1", str(exc_info.value)


def test_python_union_rejects_non_query_arguments() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    query = Query.match(p).return_(name=p.name)
    for method in ("union", "union_all"):
        for bad in ("x", None, 1, object()):
            with pytest.raises(TypeError) as exc_info:
                getattr(query, method)(bad)
            assert "expects a Query" in str(exc_info.value), str(exc_info.value)


def test_optional_match_after_with_round_trips() -> None:
    reset_alias_counters()
    p = PipelineUnionPerson.alias("p")
    q = PipelineUnionPerson.alias("q")
    query = Query.match(p).with_("p").optional_match(q).return_(name=p.name, other=q.name)
    expected = query.compile("cypher").statement
    assert "WITH p OPTIONAL MATCH (q:" in expected, expected
    assert compile_query_from_spec(query.to_spec_dict(), "cypher")["statement"] == expected
