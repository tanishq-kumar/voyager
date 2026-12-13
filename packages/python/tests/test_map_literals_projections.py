"""Map literal and map projection compilation and Query Spec checks."""

from __future__ import annotations

import datetime

import pytest
from voyager_ogm import (
    AstExpr,
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    VoyagerError,
    col,
    fn,
    map_,
)
from voyager_ogm._voyager_rs import compile_query_from_spec
from voyager_ogm.expressions import MapProjectionExpr


class ZzD152UnitPerson(Node):
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


class ZzD152UnitKnows(Relationship, type_name="ZZ_D152_UNIT_KNOWS"):
    w: Mapped[int] = Field()


def _literal_query() -> Query:
    p = ZzD152UnitPerson.alias("p")
    return Query.match(p).return_(
        m=map_(
            {
                "a": 1,
                "odd_key": p.name,
                "nested": map_({"b": p.age}),
                "none": None,
            }
        )
    )


def _projection_query() -> Query:
    p = ZzD152UnitPerson.alias("p")
    return Query.match(p).return_(m=p.project("name", "age", doubled=p.age * 2))


def test_map_literal_lowers_per_dialect() -> None:
    query = _literal_query()
    assert query.compile("cypher").statement == (
        "MATCH (p:ZzD152UnitPerson) RETURN "
        "{a: $__v0, odd_key: p.name, nested: {b: p.age}, none: $__v1} AS m"
    )
    assert query.compile("iso_gql").statement == (
        "MATCH (p:ZzD152UnitPerson) RETURN "
        'RECORD { "a": $__v0, "odd_key": p.name, "nested": RECORD { "b": p.age }, "none": $__v1 } AS m'
    )
    assert "jsonb_build_object('a', CAST($__v0 AS BIGINT)" in query.compile("sql_pgq").statement
    assert "json_object('a', CAST($__v0 AS BIGINT)" in query.compile("duck_pgq").statement

    empty = Query.match(ZzD152UnitPerson.alias("p")).return_(m=map_({}))
    assert empty.compile("iso_gql").statement == (
        "MATCH (p:ZzD152UnitPerson) RETURN RECORD {} AS m"
    )


def test_map_projection_lowers_per_dialect() -> None:
    query = _projection_query()
    assert query.compile("cypher").statement == (
        "MATCH (p:ZzD152UnitPerson) RETURN p {.name, .age, doubled: p.age * $__v0} AS m"
    )
    assert 'jsonb_build_object(\'name\', "p"."name"' in query.compile("sql_pgq").statement
    assert 'json_object(\'name\', "p"."name"' in query.compile("duck_pgq").statement
    with pytest.raises(VoyagerError) as error:
        query.compile("iso_gql")
    assert error.value.code == "UNSUPPORTED_FEATURE"


def test_map_projection_all_properties_is_engine_checked() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(m=p.project("name", all_properties=True))
    assert query.compile("cypher").statement.endswith("RETURN p {.name, .*} AS m")
    for dialect in ("iso_gql", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as error:
            query.compile(dialect)
        assert error.value.code == "UNSUPPORTED_FEATURE"


def test_project_exists_on_expression_alias_node_and_relationship() -> None:
    p = ZzD152UnitPerson.alias("p")
    r = ZzD152UnitKnows.alias("r")
    q = (
        Query.match(p)
        .to(ZzD152UnitKnows, var="r")
        .node(ZzD152UnitPerson.alias("q"))
        .return_(
            ident=col("p").project("name"),
            alias=p.project("age"),
            rel=r.project("w"),
        )
    )
    statement = q.compile("cypher").statement
    assert "p {.name} AS ident" in statement
    assert "p {.age} AS alias" in statement
    assert "r {.w} AS rel" in statement
    # There is no method name clash; a concrete node instance also exposes project().
    assert ZzD152UnitPerson(name="a").project("name").to_spec()[0] == "map_proj"


def test_project_is_not_available_on_property_expressions() -> None:
    p = ZzD152UnitPerson.alias("p")
    assert not hasattr(p.name, "project")
    with pytest.raises(AttributeError):
        p.name.project("name")
    with pytest.raises(VoyagerError) as error:
        MapProjectionExpr(p.name, ["name"], False, {})
    assert error.value.code == "INVALID_CLAUSE"
    assert "map projection target" in str(error.value)


def test_map_projection_all_properties_requires_a_bool() -> None:
    p = ZzD152UnitPerson.alias("p")
    with pytest.raises(VoyagerError) as error:
        p.project(**{"all_properties": p.age})
    assert error.value.code == "INVALID_CLAUSE"
    assert "all_properties" in str(error.value)


def test_map_projection_duplicate_keys_are_refused() -> None:
    p = ZzD152UnitPerson.alias("p")
    with pytest.raises(VoyagerError) as error:
        p.project("name", name=p.age)
    assert error.value.code == "INVALID_CLAUSE"
    with pytest.raises(VoyagerError) as error:
        p.project("name", "name")
    assert error.value.code == "INVALID_CLAUSE"


def test_map_keys_reject_non_identifier_payloads() -> None:
    p = ZzD152UnitPerson.alias("p")
    for key in [
        "odd key",
        "$$) ; SELECT 1; --",
        "a`b",
        "a'b",
        'a"b',
        "back\\slash",
        "50%",
        "line\nbreak",
        "tab\tkey",
        "esc\x1b[31m",
    ]:
        with pytest.raises(VoyagerError) as error:
            Query.match(p).return_(m=map_({key: 1}))
        assert error.value.code == "INVALID_CLAUSE", key
        assert "map key" in str(error.value), key


def test_map_values_accept_the_expression_value_union() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(
        m=map_(
            {
                "xs": [1, 2],
                "nested": {"x": 1},
                "when": datetime.date(2026, 1, 2),
                "td": datetime.timedelta(days=1),
            }
        )
    )
    assert query.compile("cypher").statement.startswith("MATCH (p:ZzD152UnitPerson) RETURN {xs:")


def test_raw_dict_that_is_not_a_spec_names_map_syntax() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["ZzD152UnitPerson"]]]]}],
        "projections": [["expr", {"a": 1}, "m"]],
    }
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(spec, "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert error.value.path == "/projections/0/1"
    assert '["map", [[key, expression], ...]]' in str(error.value)


def test_map_projection_target_spec_must_be_an_identifier() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["ZzD152UnitPerson"]]]]}],
        "projections": [["expr", ["map_proj", ["prop", "p", "name"], [["prop", "name"]]], "m"]],
    }
    with pytest.raises(VoyagerError) as error:
        compile_query_from_spec(spec, "cypher")
    assert error.value.code == "INVALID_SPEC"
    assert error.value.path == "/projections/0/1/1"


def test_raw_dict_in_fluent_position_names_map_call() -> None:
    with pytest.raises(VoyagerError) as error:
        AstExpr.function("coalesce", [{"a": 1}])
    assert error.value.code == "INVALID_SPEC"
    assert "wrap it with map_(...)" in str(error.value)


def test_map_spec_round_trip() -> None:
    projection = _projection_query()
    projection_spec = projection.to_spec_dict()
    for dialect in ("cypher", "cypher_25", "age", "sql_pgq", "duck_pgq"):
        compiled = compile_query_from_spec(projection_spec, dialect, graph_name="graph_table")
        assert (
            compiled["statement"] == projection.compile(dialect, graph_name="graph_table").statement
        )

    literal = _literal_query()
    literal_spec = literal.to_spec_dict()
    for dialect in ("cypher", "cypher_25", "age", "iso_gql", "sql_pgq", "duck_pgq"):
        compiled = compile_query_from_spec(literal_spec, dialect, graph_name="graph_table")
        assert compiled["statement"] == literal.compile(dialect, graph_name="graph_table").statement


def test_map_aggregate_uses_sql_group_by_keys() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(m=map_({"name": p.name, "total": fn.sum(p.age)}))
    statement = query.compile("sql_pgq").statement
    assert statement.startswith(
        'SELECT jsonb_build_object(\'name\', "name", \'total\', COALESCE(SUM("total"), 0)) AS "m"'
    )
    assert statement.endswith('GROUP BY "name"')
    for dialect in ("cypher", "cypher_25", "age", "falkordb", "iso_gql"):
        with pytest.raises(VoyagerError) as error:
            query.compile(dialect)
        assert error.value.code == "UNSUPPORTED_FEATURE"
        assert "implicit grouping key" in str(error.value)


def test_map_with_only_aggregates_is_allowed_on_cypher() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(m=map_({"c": fn.count(p), "s": fn.sum(p.age)}))
    statement = query.compile("cypher").statement
    assert statement == "MATCH (p:ZzD152UnitPerson) RETURN {c: count(p), s: sum(p.age)} AS m"


def test_map_literal_with_with_bound_map() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).with_(p, m=p.project("name")).return_(name=p.name, m=col("m"))
    assert query.compile("cypher").statement == (
        "MATCH (p:ZzD152UnitPerson) WITH p, p {.name} AS m RETURN p.name AS name, m AS m"
    )


@pytest.mark.parametrize(
    ("value", "cypher_literal", "age_literal"),
    [
        ({"key": float("nan")}, "{`key`: 0.0/0.0}", "{`key`: toFloat('NaN')}"),
        (
            {"key": float("inf")},
            "{`key`: 1.0/0.0}",
            "{`key`: toFloat('Infinity')}",
        ),
        (
            {"outer": {"inner": float("nan")}},
            "{`outer`: {`inner`: 0.0/0.0}}",
            "{`outer`: {`inner`: toFloat('NaN')}}",
        ),
        (
            {"items": [{"item": float("inf")}]},
            "{`items`: [{`item`: 1.0/0.0}]}",
            "{`items`: [{`item`: toFloat('Infinity')}]}",
        ),
    ],
)
def test_inline_non_finite_map_keys_keep_existing_text(
    value: dict[str, object], cypher_literal: str, age_literal: str
) -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(m=value)
    assert query.compile("cypher").statement == (
        f"MATCH (p:ZzD152UnitPerson) RETURN {cypher_literal} AS m"
    )
    assert query.compile("age").statement == (
        f"SELECT * FROM cypher('age_graph', $$ MATCH (p:ZzD152UnitPerson) "
        f'RETURN {age_literal} AS m $$) AS ("m" agtype)'
    )


@pytest.mark.parametrize("dialect", ["cypher", "age"])
@pytest.mark.parametrize(
    "value",
    [
        {"$$) ; SELECT 1; --": float("nan")},
        {"outer": {"$$) ; SELECT 1; --": float("inf")}},
        {"items": [{"$$) ; SELECT 1; --": float("nan")}]},
    ],
)
def test_inline_non_finite_map_keys_are_validated_at_every_depth(
    dialect: str, value: dict[str, object]
) -> None:
    p = ZzD152UnitPerson.alias("p")
    with pytest.raises(VoyagerError) as error:
        Query.match(p).return_(m=value).compile(dialect)
    assert error.value.code == "INVALID_CLAUSE"
    assert "map key" in str(error.value)


def test_inline_non_finite_literal_map_spec_rejects_bad_keys() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["ZzD152UnitPerson"]]]]}],
        "projections": [["expr", ["lit", {"$$) ; SELECT 1; --": {"$voyager_float": "NaN"}}], "m"]],
    }
    for dialect in ("cypher", "cypher_25", "falkordb", "age"):
        with pytest.raises(VoyagerError) as error:
            compile_query_from_spec(spec, dialect)
        assert error.value.code == "INVALID_SPEC"
        assert "Invalid map key" in str(error.value)


def test_map_collection_values_use_json_text_on_sql() -> None:
    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(
        m=map_(
            {
                "empty_list": [],
                "ints": [1, 2],
                "mixed": [1, "a"],
                "nulls": ["a", None],
                "empty_map": {},
                "nested": {"x": [1, {"y": 2}]},
            }
        )
    )
    expected_parameters = {
        "__v0": "[]",
        "__v1": "[1,2]",
        "__v2": '[1,"a"]',
        "__v3": '["a",null]',
        "__v4": "{}",
        "__v5": '{"x":[1,{"y":2}]}',
    }
    for dialect, json_type in (("sql_pgq", "JSONB"), ("duck_pgq", "JSON")):
        compiled = query.compile(dialect, graph_name="graph_table")
        assert compiled.parameters == expected_parameters
        for index in range(len(expected_parameters)):
            assert f"CAST($__v{index} AS {json_type})" in compiled.statement, dialect


def _aggregate_map_branch() -> Query:
    p = ZzD152UnitPerson.alias("p")
    return Query.match(p).return_(map_({"name": p.name, "total": fn.sum(p.age)}))


def test_union_of_aggregate_maps_refuses_only_the_cypher_family() -> None:
    union = _aggregate_map_branch().union(_aggregate_map_branch())
    for dialect in ("sql_pgq", "duck_pgq"):
        assert union.compile(dialect, graph_name="graph_table").statement
    for dialect in ("cypher", "cypher_25", "falkordb", "age", "iso_gql"):
        with pytest.raises(VoyagerError) as error:
            union.compile(dialect, graph_name="graph_table")
        assert error.value.code == "UNSUPPORTED_FEATURE", dialect
        assert "implicit grouping key" in str(error.value), dialect
        assert f"'{dialect}'" in str(error.value), dialect


def test_list_comprehension_variable_is_not_a_grouping_key() -> None:
    from voyager_ogm.expressions import ident, list_comprehension

    p = ZzD152UnitPerson.alias("p")
    query = Query.match(p).return_(
        m=map_(
            {
                "c": fn.count(p),
                "xs": list_comprehension("x", [1, 2], map_expr=ident("x")),
            }
        )
    )
    statement = query.compile("cypher").statement
    assert statement == (
        "MATCH (p:ZzD152UnitPerson) RETURN {c: count(p), xs: [x IN $__v0 | x]} AS m"
    )


def test_map_accepts_aggregation_expressions() -> None:
    p = ZzD152UnitPerson.alias("p")
    lowered = {
        "count": "count(p.age)",
        "sum": "sum(p.age)",
        "avg": "avg(p.age)",
        "min": "min(p.age)",
        "max": "max(p.age)",
        "collect": "collect(p.age)",
    }
    for func, fragment in lowered.items():
        statement = (
            Query.match(p)
            .return_(m=map_({"v": getattr(p.age, func)()}))
            .compile("cypher")
            .statement
        )
        assert statement == f"MATCH (p:ZzD152UnitPerson) RETURN {{v: {fragment}}} AS m"
    # A map projection's target is itself a non-aggregated value, so Neo4j and
    # the other Cypher-family engines reject it as an implicit grouping key;
    # SQL/PGQ and DuckPGQ group by the target and support the form.
    with pytest.raises(VoyagerError) as error:
        Query.match(p).return_(m=p.project(total=p.age.sum())).compile("cypher")
    assert error.value.code == "UNSUPPORTED_FEATURE"
    assert "implicit grouping key" in str(error.value)
    projection_statement = (
        Query.match(p).return_(m=p.project(total=p.age.sum())).compile("sql_pgq").statement
    )
    assert 'SUM("total")' in projection_statement


def test_map_rejects_distinct_aggregations_with_a_rewrite() -> None:
    p = ZzD152UnitPerson.alias("p")
    cases = (
        (
            lambda: Query.match(p).return_(m=map_({"n": p.name.count_distinct()})),
            "count_distinct",
            "WITH count(DISTINCT x) AS n RETURN {n: n}",
        ),
        (
            lambda: Query.match(p).return_(m=p.project(n=p.name.count_distinct())),
            "count_distinct",
            "WITH count(DISTINCT x) AS n RETURN {n: n}",
        ),
        (
            lambda: Query.match(p).return_(m=map_({"xs": p.name.collect_distinct()})),
            "collect_distinct",
            "WITH collect(DISTINCT x) AS xs RETURN {xs: xs}",
        ),
        (
            lambda: Query.match(p).return_(m=map_({"xs": fn.collect_distinct(p.name)})),
            "collect_distinct",
            "WITH collect(DISTINCT x) AS xs RETURN {xs: xs}",
        ),
        (
            lambda: Query.match(p).return_(m=p.project(xs=p.name.collect_distinct())),
            "collect_distinct",
            "WITH collect(DISTINCT x) AS xs RETURN {xs: xs}",
        ),
    )
    for build, name, rewrite in cases:
        with pytest.raises(VoyagerError) as error:
            build()
        assert error.value.code == "INVALID_CLAUSE"
        message = str(error.value)
        assert "DISTINCT aggregates cannot be map values yet" in message
        assert f"compute {name}" in message
        assert rewrite in message


def test_map_function_form_distinct_names_are_left_to_the_compiler() -> None:
    p = ZzD152UnitPerson.alias("p")
    assert Query.match(p).return_(m=map_({"xs": fn.call("collect_distinct", p.name)})).compile(
        "cypher"
    ).statement == ("MATCH (p:ZzD152UnitPerson) RETURN {xs: collect_distinct(p.name)} AS m")
    assert Query.match(p).return_(m=map_({"n": fn.call("count_distinct", p.name)})).compile(
        "cypher"
    ).statement == ("MATCH (p:ZzD152UnitPerson) RETURN {n: count_distinct(p.name)} AS m")


def test_map_aggregation_mixed_with_a_grouping_key_is_refused() -> None:
    p = ZzD152UnitPerson.alias("p")
    mixed_literal = Query.match(p).return_(m=map_({"name": p.name, "c": p.count()}))
    for dialect in ("cypher", "cypher_25", "falkordb", "age", "iso_gql"):
        with pytest.raises(VoyagerError) as error:
            mixed_literal.compile(dialect, graph_name="graph_table")
        assert error.value.code == "UNSUPPORTED_FEATURE", dialect
        assert "implicit grouping key" in str(error.value), dialect
    mixed_projection = Query.match(p).return_(m=p.project(name=p.name, total=p.age.sum()))
    for dialect in ("cypher", "cypher_25", "falkordb", "age"):
        with pytest.raises(VoyagerError) as error:
            mixed_projection.compile(dialect, graph_name="graph_table")
        assert error.value.code == "UNSUPPORTED_FEATURE", dialect
        assert "implicit grouping key" in str(error.value), dialect
    with pytest.raises(VoyagerError) as error:
        mixed_projection.compile("iso_gql", graph_name="graph_table")
    assert error.value.code == "UNSUPPORTED_FEATURE"


def test_map_requires_a_mapping_with_a_coded_error() -> None:
    with pytest.raises(VoyagerError) as error:
        map_([("a", 1)])
    assert error.value.code == "INVALID_CLAUSE"
    assert "requires a mapping" in str(error.value)
    assert isinstance(error.value, ValueError)
