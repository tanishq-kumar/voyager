"""Fluent builder argument validation order matches the main branch."""

from __future__ import annotations

import pytest
from voyager_ogm import VoyagerError
from voyager_ogm._voyager_rs import NativeQueryBuilder

INVALID_LABEL_EXPR = {"bogus": 1}
VALID_LABEL_EXPR = {"label": "L"}
VALID_PROPERTIES = [("p", 1)]


@pytest.mark.parametrize(
    "method", ["node_label_expr", "out_label_expr", "in_label_expr", "edge_label_expr"]
)
def test_label_expr_properties_are_extracted_before_expr(method: str) -> None:
    builder = NativeQueryBuilder()
    with pytest.raises(TypeError) as exc_info:
        getattr(builder, method)(INVALID_LABEL_EXPR, "n", 7)
    assert str(exc_info.value) == "'int' object is not an instance of 'Sequence'"


@pytest.mark.parametrize(
    "method", ["node_label_expr", "out_label_expr", "in_label_expr", "edge_label_expr"]
)
def test_label_expr_good_expr_still_reports_bad_properties(method: str) -> None:
    with pytest.raises(TypeError) as exc_info:
        getattr(NativeQueryBuilder(), method)(VALID_LABEL_EXPR, "n", 7)
    assert str(exc_info.value) == "'int' object is not an instance of 'Sequence'"


@pytest.mark.parametrize(
    "method", ["node_label_expr", "out_label_expr", "in_label_expr", "edge_label_expr"]
)
def test_label_expr_bad_expr_with_valid_properties_reports_clause_error(method: str) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        getattr(NativeQueryBuilder(), method)(INVALID_LABEL_EXPR, "n", VALID_PROPERTIES)
    assert exc_info.value.code == "INVALID_CLAUSE"


def test_create_relationship_properties_are_extracted_before_direction() -> None:
    builder = NativeQueryBuilder()
    with pytest.raises(TypeError) as exc_info:
        builder.create_relationship("a", "R", "b", direction="bogus", properties=7)
    assert str(exc_info.value) == "'int' object is not an instance of 'Sequence'"


def test_create_relationship_bad_direction_with_valid_properties_reports_clause_error() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        NativeQueryBuilder().create_relationship(
            "a", "R", "b", direction="bogus", properties=VALID_PROPERTIES
        )
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Invalid edge direction 'bogus'" in str(exc_info.value)


def test_create_relationship_bad_variable_and_properties_reports_variable_error() -> None:
    with pytest.raises(TypeError) as exc_info:
        NativeQueryBuilder().create_relationship(
            "a", "R", "b", direction="outgoing", variable=7, properties=7
        )
    assert str(exc_info.value) == "'int' object is not an instance of 'str'"
