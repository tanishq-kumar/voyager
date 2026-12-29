"""Regression tests for non-finite float and out-of-range integer literals."""

from __future__ import annotations

import math

import pytest
from voyager_ogm import VoyagerError, compile_query_from_spec


def _cypher_expression(value: float) -> str:
    if math.isnan(value):
        return "0.0/0.0"
    if value < 0:
        return "-1.0/0.0"
    return "1.0/0.0"


def _projection(value: object) -> dict:
    return {
        "spec_version": 1,
        "projections": [["expr", ["lit", value], "v"]],
    }


@pytest.mark.parametrize(
    ("value", "token"),
    [
        (float("inf"), "Infinity"),
        (float("-inf"), "-Infinity"),
        (float("nan"), "NaN"),
    ],
)
def test_non_finite_floats_compile_to_engine_floats(value: float, token: str) -> None:
    cypher = compile_query_from_spec(_projection(value), "cypher")
    assert cypher["statement"].strip() == f"RETURN {_cypher_expression(value)} AS v"
    assert cypher["parameters"] == {}

    age = compile_query_from_spec(_projection(value), "age", graph_name="age_graph")
    assert f"toFloat('{token}')" in age["statement"]
    assert age["parameters"] == {}

    sql = compile_query_from_spec(_projection(value), "sql_pgq", graph_name="g")
    assert f"CAST('{token}' AS DOUBLE PRECISION)" in sql["statement"]
    assert sql["parameters"] == {}


def test_nested_non_finite_floats_are_not_turned_into_null() -> None:
    compiled = compile_query_from_spec(_projection([float("inf"), {"nan": float("nan")}]), "cypher")
    assert "NULL" not in compiled["statement"]
    assert "1.0/0.0" in compiled["statement"]
    assert "0.0/0.0" in compiled["statement"]


def test_a_real_nan_string_stays_a_string_literal() -> None:
    compiled = compile_query_from_spec(_projection("NaN"), "cypher")
    assert "toFloat" not in compiled["statement"]
    assert list(compiled["parameters"].values()) == ["NaN"]


def test_integer_outside_i64_raises_invalid_spec() -> None:
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(_projection(2**63), "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert "signed 64-bit" in str(error.value)


def test_non_finite_float_literal_does_not_round_trip_through_null() -> None:
    for value in (float("inf"), float("-inf")):
        compiled = compile_query_from_spec(_projection(value), "iso_gql")
        assert "CAST('" in compiled["statement"]
        assert " AS DOUBLE PRECISION)" in compiled["statement"]
        assert "NULL" not in compiled["statement"]
