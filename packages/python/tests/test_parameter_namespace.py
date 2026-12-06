"""Compiler-generated literal parameters live in the reserved `__v` namespace.

A user parameter may be named like any ASCII identifier that does not start
with `__v` (any case), so it can never collide with a compiled literal.
"""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import Query, VoyagerError, compile_query_from_spec
from voyager_ogm.models import Field, Mapped, Node

DIALECTS = ["cypher", "falkordb", "age", "iso_gql", "sql_pgq", "duckpgq"]


class ZzNsPerson(Node):
    """Minimal node model for the namespace tests."""

    name: Mapped[str] = Field(default="")
    age: Mapped[int] = Field(default=0)


def _spec(param_name: str) -> dict[str, Any]:
    return {
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "p", ["Person"]]]],
                "where": [
                    "bin",
                    "and",
                    ["bin", "eq", ["prop", "p", "name"], ["param", param_name]],
                    ["bin", "gt", ["prop", "p", "age"], ["lit", 30]],
                ],
            }
        ],
        "projections": [["field", "p", "name", None]],
    }


@pytest.mark.parametrize("dialect", DIALECTS)
def test_user_parameter_p0_coexists_with_literals(dialect: str) -> None:
    compiled = compile_query_from_spec(_spec("p0"), dialect)
    assert "$p0" in compiled["statement"]
    assert "$__v0" in compiled["statement"]
    assert dict(compiled["parameters"]) == {"__v0": 30}


@pytest.mark.parametrize("name", ["__v0", "__V0", "__v", "__v_name", "hé", "1x"])
def test_reserved_or_non_ascii_parameter_names_are_rejected(name: str) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(_spec(name), "cypher")
    assert exc_info.value.code == "INVALID_SPEC"
    assert "parameter name" in str(exc_info.value)


@pytest.mark.parametrize("field", ["limit", "skip"])
def test_reserved_pagination_parameter_names_are_rejected(field: str) -> None:
    spec = _spec("name")
    spec[field] = ["param", "__V9"]
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "INVALID_SPEC"
    assert f"/{field}/1" in str(exc_info.value)


def test_fluent_query_literals_use_the_generated_namespace() -> None:
    p = ZzNsPerson.alias("p")
    compiled = (
        Query.match(p)
        .where((p.age > 30) & (p.name == "Ann"))
        .return_(p.name)
        .compile(dialect="cypher")
    )
    assert set(compiled.parameters) == {"__v0", "__v1"}
    assert "$__v0" in compiled.statement
    assert "$__v1" in compiled.statement
