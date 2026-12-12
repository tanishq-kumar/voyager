"""Expression-level aggregates and COLLECT(DISTINCT) in the Python SDK."""

from __future__ import annotations

from typing import get_type_hints

import pytest
from voyager_ogm import Query, VoyagerError, compile_query_from_spec, fn
from voyager_ogm.expressions import AggregationExpr, Expression
from voyager_ogm.models import Field, Mapped, Node


class AggReview(Node):
    __labels__ = ["AggReview"]

    city: Mapped[str] = Field()
    amount: Mapped[int] = Field()
    qty: Mapped[int] = Field()
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


def _review() -> AggReview:
    return AggReview.alias("r")


@pytest.mark.parametrize(
    ("method", "rendered"),
    [
        ("count", "COUNT(r.amount * r.qty)"),
        ("count_distinct", "COUNT(DISTINCT r.amount * r.qty)"),
        ("sum", "SUM(r.amount * r.qty)"),
        ("avg", "AVG(r.amount * r.qty)"),
        ("min", "MIN(r.amount * r.qty)"),
        ("max", "MAX(r.amount * r.qty)"),
        ("collect", "COLLECT(r.amount * r.qty)"),
        ("collect_distinct", "COLLECT(DISTINCT r.amount * r.qty)"),
    ],
)
def test_expression_aggregation_methods(method: str, rendered: str) -> None:
    r = _review()
    expression = getattr((r.amount * r.qty), method)()
    assert isinstance(expression, AggregationExpr)
    assert isinstance(expression, Expression)
    statement = Query.match(r).return_(value=expression).compile("cypher").statement
    assert rendered in statement


def test_collect_distinct_over_a_property_uses_the_legacy_spec_form() -> None:
    r = _review()
    query = Query.match(r).return_(cities=r.city.collect_distinct())
    assert "COLLECT(DISTINCT r.city) AS cities" in query.compile("cypher").statement
    assert query.to_spec_dict()["projections"] == [
        ["agg", "r", "city", "collect_distinct", "cities"]
    ]


def test_collect_distinct_over_an_expression_uses_the_four_element_spec_form() -> None:
    r = _review()
    query = Query.match(r).return_(values=fn.collect_distinct(r.amount * r.qty))
    assert "COLLECT(DISTINCT r.amount * r.qty)" in query.compile("cypher").statement
    assert query.to_spec_dict()["projections"] == [
        [
            "agg",
            ["bin", "mul", ["prop", "r", "amount"], ["prop", "r", "qty"]],
            "collect_distinct",
            "values",
        ]
    ]


def test_aggregation_expr_accepts_expression_and_legacy_forms() -> None:
    r = _review()
    expression = AggregationExpr(r.city, func="collect_distinct")
    legacy = AggregationExpr("r", "city", "collect_distinct")
    assert expression.to_spec() == ("agg", ("prop", "r", "city"), "collect_distinct", None)
    assert legacy.to_spec() == ("agg", "r", "city", "collect_distinct", None)


def test_aggregation_methods_have_precise_return_types() -> None:
    hints = get_type_hints(Expression.collect_distinct)
    assert hints["return"] is AggregationExpr
    hints = get_type_hints(Expression.sum)
    assert hints["return"] is AggregationExpr


def test_with_expression_aggregate_and_order_by_alias() -> None:
    r = _review()
    query = (
        Query.match(r)
        .with_(city=r.city, revenue=(r.amount * r.qty).sum())
        .return_("city", "revenue")
        .order_by("revenue", ascending=False)
    )
    statement = query.compile("cypher").statement
    assert "SUM(r.amount * r.qty) AS revenue" in statement
    assert "ORDER BY revenue DESC" in statement


def test_four_element_aggregate_tuple_is_accepted_by_the_native_builder() -> None:
    r = _review()
    query = Query.match(r).return_()
    query._native.select_expr(
        (
            "agg",
            ("bin", "mul", ("prop", "r", "amount"), ("prop", "r", "qty")),
            "sum",
            "revenue",
        ),
        None,
    )
    assert "SUM(r.amount * r.qty) AS revenue" in query.compile("cypher").statement


def test_native_select_expr_accepts_a_spec_shaped_list_expression() -> None:
    r = _review()
    query = Query.match(r).return_()
    query._native.select_expr(("agg", ["prop", "r", "age"], "sum", "total"), None)
    assert "SUM(r.age) AS total" in query.compile("cypher").statement


def test_consumer_compiles_and_re_exports_the_four_element_aggregate() -> None:
    r = _review()
    spec = Query.match(r).return_(revenue=(r.amount * r.qty).sum()).to_spec_dict()
    compiled = compile_query_from_spec(spec, "cypher")
    assert "SUM(r.amount * r.qty) AS revenue" in compiled["statement"]


def test_nested_aggregate_is_rejected() -> None:
    r = _review()
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(r).return_(nested=r.amount.count().sum()).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"


def test_return_accepts_the_four_element_aggregate_tuple() -> None:
    r = _review()
    tuple_query = Query.match(r).return_(("agg", r.amount * r.qty, "sum", "revenue"))
    typed_query = Query.match(r).return_(revenue=(r.amount * r.qty).sum())
    tuple_statement = tuple_query.compile("cypher").statement
    assert "SUM(r.amount * r.qty) AS revenue" in tuple_statement
    assert tuple_statement == typed_query.compile("cypher").statement


def test_with_accepts_the_four_element_aggregate_tuple_and_a_later_stage_reads_it() -> None:
    r = _review()
    query = (
        Query.match(r)
        .with_(("agg", r.amount * r.qty, "sum", "revenue"))
        .return_("revenue")
        .order_by("revenue", ascending=False)
    )
    statement = query.compile("cypher").statement
    assert "WITH SUM(r.amount * r.qty) AS revenue" in statement
    assert "RETURN revenue" in statement
    assert "ORDER BY revenue DESC" in statement


@pytest.mark.parametrize(
    "projection",
    [
        ("agg", 1, "sum"),
        ("agg", 1, "sum", "alias", "extra"),
        ("agg", "r", "amount", "sum", "alias"),
        ("agg", 1, "sum", 7),
        ("agg", None, "sum", "alias"),
        ("agg", ["bin", "mul", ["prop", "r", "amount"], ["lit", 2]], "sum", "x"),
        ("agg", ("bin", "mul", ("prop", "r", "amount"), ("lit", 2)), "sum", "x"),
        ("agg", {"x": 1}, "sum", "x"),
    ],
)
def test_wrong_agg_tuple_shape_is_a_coded_error(projection: tuple[object, ...]) -> None:
    r = _review()
    for build in (
        lambda: Query.match(r).return_(projection),
        lambda: Query.match(r).with_(projection),
    ):
        with pytest.raises(VoyagerError) as exc_info:
            build()
        assert exc_info.value.code == "INVALID_CLAUSE"
        assert "projection 'agg'" in str(exc_info.value)


def test_agg_tuple_with_a_non_string_function_is_a_coded_error() -> None:
    r = _review()
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(r).return_(("agg", r.amount, None, "x"))
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "projection 'agg'" in str(exc_info.value)


def test_agg_headed_lists_keep_the_origin_main_literal_meaning() -> None:
    r = _review()
    statement = Query.match(r).return_(v=["agg", 1]).compile("cypher").statement
    control = Query.match(r).return_(v=["x", 1]).compile("cypher").statement
    assert statement == control
    assert "SUM" not in statement
    with pytest.raises(ValueError):
        Query.match(r).return_(v=["agg", r.name, "sum", "x"]).compile("cypher")


def test_function_form_collect_distinct_is_not_a_voyager_aggregate() -> None:
    r = _review()
    statements = {}
    for name in ("collect_distinct", "my_udf"):
        query = Query.match(r).return_(c=fn.call(name, r.city)).order_by(r.name)
        statements[name] = query.compile("cypher").statement
        assert f"{name}(r.city) AS c" in statements[name]
        assert "ORDER BY r.name ASC" in statements[name]
    assert (
        statements["collect_distinct"].replace("collect_distinct", "my_udf") == statements["my_udf"]
    )


def test_nested_aggregate_in_order_by_is_rejected() -> None:
    r = _review()
    nested = fn.call("sum", fn.call("count", r.age))
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(r).return_(r.name).order_by(nested).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "nested aggregation" in str(exc_info.value)


def test_nested_aggregate_in_with_where_is_rejected() -> None:
    r = _review()
    nested = fn.call("sum", fn.call("count", r.age))
    with pytest.raises(VoyagerError) as exc_info:
        (Query.match(r).with_(name=r.name).where(nested > 0).return_("name").compile("cypher"))
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "nested aggregation" in str(exc_info.value)


def test_aggregation_expr_rejects_an_unknown_positional_function() -> None:
    r = _review()
    with pytest.raises(VoyagerError) as exc_info:
        AggregationExpr(r.amount, "median")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Unknown aggregation function: median" in str(exc_info.value)
    with pytest.raises(VoyagerError) as legacy_info:
        AggregationExpr("r", "amount", "median")
    assert legacy_info.value.code == "INVALID_CLAUSE"


def test_aggregation_expr_rejects_two_function_spellings_for_an_expression() -> None:
    r = _review()
    with pytest.raises(TypeError):
        AggregationExpr(r.amount, "sum", "avg")


def test_legacy_aggregation_expr_requires_func() -> None:
    with pytest.raises(TypeError):
        AggregationExpr("r", "amount")


def test_native_unknown_aggregation_function_is_a_coded_error() -> None:
    r = _review()
    query = Query.match(r).return_()
    with pytest.raises(VoyagerError) as exc_info:
        query._native.select_expr(("agg", ("prop", "r", "age"), "median", "x"), None)
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert str(exc_info.value) == (
        "Unknown aggregation function: median. Expected one of: "
        "count, count_distinct, sum, avg, min, max, collect, collect_distinct."
    )
    with pytest.raises(VoyagerError) as arity_info:
        query._native.select_expr(("agg", ("prop", "r", "age"), "sum", "x", "extra"), None)
    assert arity_info.value.code == "INVALID_CLAUSE"


def test_bound_field_and_mapped_distinct_aggregates_use_the_legacy_spec_form() -> None:
    r = _review()
    assert r.city.count().to_spec() == ("agg", "r", "city", "count", None)
    assert r.city.count_distinct().to_spec() == ("agg", "r", "city", "count_distinct", None)
    assert r.city.collect_distinct().to_spec() == (
        "agg",
        "r",
        "city",
        "collect_distinct",
        None,
    )
    assert AggReview.city.count_distinct().to_spec() == (
        "agg",
        "",
        "city",
        "count_distinct",
        None,
    )
    assert AggReview.city.collect_distinct().to_spec() == (
        "agg",
        "",
        "city",
        "collect_distinct",
        None,
    )
    count_statement = Query.match(r).return_(cities=r.city.count_distinct()).compile("cypher")
    collect_statement = Query.match(r).return_(cities=r.city.collect_distinct()).compile("cypher")
    assert "COUNT(DISTINCT r.city)" in count_statement.statement
    assert "COLLECT(DISTINCT r.city)" in collect_statement.statement


def test_spec_five_element_aggregate_with_a_non_string_variable_reports_index_1() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "r", ["AggReview"]]]]}],
        "projections": [["agg", ["prop", "r", "age"], "sum", "total", "extra"]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    error = exc_info.value
    assert error.code == "INVALID_SPEC"
    assert error.path == "/projections/0/1"
    message = str(error)
    assert "[agg, expression, func, alias]" in message
    assert "[agg, variable, property, func, alias]" in message
