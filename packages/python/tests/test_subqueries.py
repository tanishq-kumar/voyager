"""COLLECT subquery expressions and anonymous CALL subquery clauses.

The fluent API, the function-level helper, Query Spec export/import and the
compiled text must agree, and the guards must reject invalid imports, batch
sizes and terminal returning calls.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from jsonschema import Draft202012Validator
from voyager_ogm import Query, VoyagerError, compile_query_from_spec, fn, ident, lit

REPO_ROOT = Path(__file__).resolve().parents[3]
SCHEMA = json.loads((REPO_ROOT / "spec" / "query_spec.v1.schema.json").read_text(encoding="utf-8"))


def test_collect_subquery_compiles_and_round_trips() -> None:
    """A fluent COLLECT subquery exports to the v1 tag and recompiles identically."""
    sub = Query().unwind("batch", "x").return_(n=ident("x.name"))
    query = Query().match("Person", variable="p").return_(names=Query.collect_subquery(sub))
    compiled = query.compile(dialect="cypher")

    assert compiled.statement == (
        "MATCH (Person) RETURN COLLECT { UNWIND $batch AS x RETURN x.name AS n } AS names"
    )
    document = query.to_spec_dict()
    Draft202012Validator(SCHEMA).validate(document)
    again = compile_query_from_spec(document, "cypher")
    assert again["statement"] == compiled.statement
    assert again["parameters"] == compiled.parameters


def test_function_level_collect_subquery_matches_query_helper() -> None:
    """``fn.collect_subquery`` and ``Query.collect_subquery`` produce the same spec."""
    sub = Query().unwind("batch", "x").return_(n=ident("x.name"))
    from_fn = fn.collect_subquery(sub)
    from_query = Query.collect_subquery(sub)
    assert (
        from_fn.to_spec()
        == from_query.to_spec()
        == (
            "collect_subquery",
            sub._to_native_builder(),
        )
    )


def test_call_subquery_imports_and_binds_outputs() -> None:
    """A returning CALL subquery binds its aliased output for later clauses."""
    body = Query().return_(v=ident("r"))
    query = Query().unwind("batch", "r").call_subquery(body, import_vars=["r"]).return_("v")
    assert query.compile(dialect="cypher").statement == (
        "UNWIND $batch AS r CALL { WITH r RETURN r AS v } RETURN v"
    )
    assert query.compile(dialect="cypher_25").statement == (
        "UNWIND $batch AS r CALL (r) { RETURN r AS v } RETURN v"
    )


def test_call_subquery_in_transactions_is_write_only() -> None:
    """A unit CALL subquery may end the query and carries IN TRANSACTIONS."""
    body = Query().create().node(None, ["Event"])
    query = (
        Query()
        .unwind("batch", "r")
        .call_subquery(
            body,
            import_vars=["r"],
            in_transactions=True,
            batch_size=100,
        )
        .return_("r")
    )
    assert query.compile(dialect="cypher").statement == (
        "UNWIND $batch AS r CALL { WITH r CREATE (:Event) } IN TRANSACTIONS OF 100 ROWS RETURN r"
    )

    unit = Query().call_subquery(
        Query().create().node(None, ["Event"]),
        in_transactions=True,
        batch_size=10,
    )
    assert unit.compile(dialect="cypher").statement == (
        "CALL { CREATE (:Event) } IN TRANSACTIONS OF 10 ROWS"
    )


def test_call_subquery_rejects_invalid_shapes() -> None:
    """Unknown imports, batch without transactions and returning terminal calls fail."""
    body = Query().return_(v=ident("r"))
    with pytest.raises(VoyagerError) as unknown:
        Query().unwind("batch", "r").call_subquery(body, import_vars=["zz"]).return_("v").compile(
            dialect="cypher"
        )
    assert unknown.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as batch:
        Query().unwind("batch", "r").call_subquery(body, import_vars=["r"], batch_size=5).return_(
            "v"
        )
    assert batch.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as terminal:
        Query().unwind("batch", "r").call_subquery(body, import_vars=["r"]).compile(
            dialect="cypher"
        )
    assert terminal.value.code == "INVALID_CLAUSE"
    assert "returning CALL" in str(terminal.value)


def test_collect_subquery_rejects_mutations_and_multiple_columns() -> None:
    """COLLECT is read-only and must return one column."""
    body: Any = {
        "spec_version": 1,
        "projections": [
            [
                "expr",
                [
                    "collect_subquery",
                    {
                        "unwinds": [["batch", "x"]],
                        "projections": [
                            ["expr", ["ident", "x"], "a"],
                            ["expr", ["ident", "x"], "b"],
                        ],
                    },
                ],
                "c",
            ]
        ],
    }
    with pytest.raises(VoyagerError) as multiple:
        compile_query_from_spec(body, "cypher")
    assert multiple.value.code == "INVALID_SPEC"
    assert multiple.value.path == "/projections/0/1/1"


def test_nested_literals_get_distinct_parameter_names() -> None:
    """A literal inside a CALL body no longer overwrites an outer literal."""
    body = Query().return_(b=lit(2))
    query = Query().with_(a=lit(1)).call_subquery(body).return_(ident("a"), ident("b"))
    compiled = query.compile(dialect="cypher")
    assert "$__v0" in compiled.statement and "$__v1" in compiled.statement
    assert compiled.parameters == {"__v0": 1, "__v1": 2}


def test_call_union_branches_can_read_imports_from_the_fluent_api() -> None:
    """Every UNION branch in a CALL body may read an imported outer variable."""
    first = Query().return_(v=ident("r") + lit(1))
    second = Query().return_(v=ident("r") + lit(2))
    first.union_all(second)
    query = Query().unwind("rows", "r").call_subquery(first, import_vars=["r"]).return_(ident("v"))
    compiled = query.compile(dialect="cypher")
    assert "WITH r RETURN r + $__v0 AS v UNION ALL WITH r RETURN r + $__v1 AS v" in (
        compiled.statement
    )
    assert compiled.parameters["__v0"] == 1
    assert compiled.parameters["__v1"] == 2


def test_where_after_call_subquery_is_a_linear_filter() -> None:
    """A WHERE written after a returning CALL filters the CALL rows."""
    body = Query().return_(a=ident("p.age"))
    query = (
        Query()
        .match_node("p", ["Person"])
        .call_subquery(body, import_vars=["p"])
        .where(ident("p.age") > 100)
        .return_(name=ident("p.name"))
    )
    compiled = query.compile(dialect="cypher")
    assert (
        "CALL { WITH p RETURN p.age AS a } WITH * WHERE p.age > $__v0 RETURN p.name AS name"
        in compiled.statement
    )


def test_unit_call_subquery_with_only_a_filter_is_rejected() -> None:
    """A unit CALL followed only by WHERE would end in WITH * WHERE."""
    body = Query().create().node(None, ["Event"])
    query = Query().unwind("rows", "r").call_subquery(body, import_vars=["r"]).where(ident("r") > 1)
    with pytest.raises(VoyagerError) as error:
        query.compile(dialect="cypher")
    assert error.value.code == "INVALID_CLAUSE"
    assert "needs a RETURN or a write clause after it" in str(error.value)


def test_spec_unit_call_subquery_with_only_a_filter_is_invalid_spec() -> None:
    """The Query Spec pipeline form reports INVALID_SPEC at the call item."""
    document = {
        "spec_version": 1,
        "pipeline": [
            {"unwind": ["rows", "r"]},
            {
                "call_subquery": {
                    "query": {"mutations": [["create", [[["node", None, ["Event"], {}]]]]]},
                    "import": ["r"],
                }
            },
            {"linear": ["filter", ["bin", "gt", ["ident", "r"], ["lit", 1]]]},
        ],
    }
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(document, "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert error.value.path == "/pipeline/1/call_subquery"


def test_empty_call_and_collect_bodies_are_rejected() -> None:
    """A CALL/COLLECT body must contain at least one clause."""
    with pytest.raises(VoyagerError) as call_error:
        Query().unwind("rows", "r").call_subquery(Query(), import_vars=["r"])
    assert call_error.value.code == "INVALID_CLAUSE"
    assert "at least one clause" in str(call_error.value)

    with pytest.raises(VoyagerError) as collect_error:
        Query().match_node("p", ["Person"]).return_(c=fn.collect_subquery(Query())).compile(
            dialect="cypher"
        )
    assert collect_error.value.code == "INVALID_CLAUSE"
    assert "at least one clause" in str(collect_error.value)


def test_batch_size_is_validated_as_a_coded_error() -> None:
    """A boolean, non-positive or oversized batch size raises INVALID_CLAUSE."""
    body = Query().create().node(None, ["Event"])
    for bad in (True, 0, -1, 2**63):
        with pytest.raises(VoyagerError) as error:
            Query().call_subquery(body, in_transactions=True, batch_size=bad)
        assert error.value.code == "INVALID_CLAUSE", bad


def test_invalid_subquery_bodies_raise_a_coded_error() -> None:
    """A body that breaks a finish-time rule no longer raises PanicException."""
    invalid = Query().return_(a=lit(1)).where(ident("a") > 1)
    with pytest.raises(VoyagerError) as collect_error:
        Query().match_node("p", ["Person"]).return_(c=fn.collect_subquery(invalid)).compile(
            dialect="cypher"
        )
    assert collect_error.value.code == "INVALID_CLAUSE"

    invalid_exists = Query().return_(a=lit(1)).where(ident("a") > 1)
    with pytest.raises(VoyagerError) as exists_error:
        Query().match_node("p", ["Person"]).where(fn.exists(invalid_exists)).return_(
            name=ident("p.name")
        ).compile(dialect="cypher")
    assert exists_error.value.code == "INVALID_CLAUSE"


def test_call_subquery_body_scope_error_keeps_the_nested_pointer() -> None:
    """A flat CALL body scope error is reported below the call_subquery item."""
    document = {
        "spec_version": 1,
        "pipeline": [
            {"unwind": ["rows", "r"]},
            {"call_subquery": {"query": {"projections": [["expr", ["ident", "r"], "v"]]}}},
            {"return": {"projections": [["field", "v", "", None]]}},
        ],
    }
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(document, "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert error.value.path.startswith("/pipeline/1/call_subquery/query")


def test_spec_rejects_batch_size_above_i64_max() -> None:
    """The importer and schema bound batch_size to a signed 64-bit integer."""
    document = {
        "spec_version": 1,
        "pipeline": [
            {
                "call_subquery": {
                    "query": {"mutations": [{"create": [["node", None, ["Event"], {}]]}]},
                    "in_transactions": True,
                    "batch_size": 2**63,
                }
            }
        ],
    }
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(document, "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert "signed 64-bit" in str(error.value)
