"""Unit and spec round-trip tests for emitter, query builder, and Spec JSON fixes."""

from __future__ import annotations

import json
import math
import subprocess
from pathlib import Path

import pytest
from jsonschema import Draft202012Validator
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    VoyagerError,
    VoyagerInputValueError,
    case,
    compile_query_from_spec,
    fn,
    list_comprehension,
    lit,
    map_,
    node,
    prop,
)
from voyager_ogm.expressions import AggregationExpr, ListLiteralExpr
from voyager_ogm.models import reset_alias_counters

REPO_ROOT = Path(__file__).resolve().parents[3]
SCHEMA = json.loads((REPO_ROOT / "spec" / "query_spec.v1.schema.json").read_text(encoding="utf-8"))


@node(label="Person")
class Person(Node):
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    city: Mapped[str] = Field()
    score: Mapped[float] = Field()


@pytest.fixture(autouse=True)
def _reset() -> None:
    reset_alias_counters()


def test_fn_count_distinct_emits_distinct_aggregation_across_dialects() -> None:
    p = Person.alias("p")
    expr = fn.count_distinct(p.city)
    assert isinstance(expr, AggregationExpr)
    for dialect in ("cypher", "cypher_25", "falkordb", "age", "iso_gql", "sql_pgq", "duck_pgq"):
        graph_name = "age_graph" if dialect == "age" else "g"
        compiled = Query.match(p).return_(c=expr).compile(dialect, graph_name=graph_name)
        assert "COUNT(DISTINCT " in compiled.statement, f"{dialect}: {compiled.statement}"
        assert "count_distinct(" not in compiled.statement, f"{dialect}: {compiled.statement}"


def test_fn_count_distinct_supports_expressions_and_mapped_fields() -> None:
    p = Person.alias("p")
    compiled_expr = Query.match(p).return_(c=fn.count_distinct(p.age + 1)).compile("cypher")
    assert "COUNT(DISTINCT p.age + $__v0) AS c" in compiled_expr.statement

    compiled_mapped = (
        Query.match(Person).return_(c=fn.count_distinct(Person.city)).compile("cypher")
    )
    assert "COUNT(DISTINCT _person_0.city) AS c" in compiled_mapped.statement

    compiled_node = Query.match(p).return_(c=fn.count_distinct(p)).compile("iso_gql")
    assert "COUNT(DISTINCT p) AS c" in compiled_node.statement


def test_age_not_in_empty_list_inlines_empty_list() -> None:
    p = Person.alias("p")
    compiled = (
        Query.match(p)
        .where(p.name.not_in([]))
        .return_(p.name)
        .compile("age", graph_name="age_graph")
    )
    assert "NOT (p.name IN [])" in compiled.statement, compiled.statement
    assert compiled.parameters == {}


def test_age_set_merge_inlines_map_entries() -> None:
    w = Person.alias("w")
    compiled = (
        Query.match(w)
        .set_merge(w, {"city": "Berlin", "age": 31})
        .return_(w.name)
        .compile("age", graph_name="age_graph")
    )
    assert "SET w += {`city`: $__v0, `age`: $__v1}" in compiled.statement, compiled.statement
    assert compiled.parameters == {"__v0": "Berlin", "__v1": 31}


def test_age_set_merge_empty_and_parameter_behaviour() -> None:
    w = Person.alias("w")
    empty = Query.match(w).set_merge(w, {}).return_(w.name).compile("age", graph_name="age_graph")
    assert "SET w += {}" in empty.statement, empty.statement

    spec_param = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "w", ["Person"]]]]}],
        "mutations": [["set", "w", ["param", "props"]]],
        "projections": [["field", "w", "name", None]],
    }
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec_param, "age", graph_name="age_graph")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_query_remove_resolves_prop_mapped_and_rejects_non_dotted() -> None:
    p = Person.alias("p")
    from_prop = Query.match(p).remove(prop("p", "city")).return_(p.name).compile("cypher")
    assert "REMOVE p.city" in from_prop.statement, from_prop.statement

    from_mapped = Query.match(Person).remove(Person.city).return_(Person.name).compile("cypher")
    assert "REMOVE _person_0.city" in from_mapped.statement, from_mapped.statement

    with pytest.raises(VoyagerError) as exc_info:
        Query.match(p).remove("city")
    assert exc_info.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as empty_part:
        Query.match(p).remove("p.")
    assert empty_part.value.code == "INVALID_CLAUSE"


def test_falkordb_refuses_multi_argument_round_and_allows_single_arg() -> None:
    p = Person.alias("p")
    ok_single = Query.match(p).return_(r=fn.round_(p.score)).compile("falkordb")
    assert "round(p.score) AS r" in ok_single.statement

    for call in (
        lambda: Query.match(p).return_(r=fn.round_(p.score, 2)).compile("falkordb"),
        lambda: (
            Query.match(p).return_(r=fn.round_(p.score, 2)).compile("cypher", engine="falkordb")
        ),
        lambda: (
            Query.match(p).return_(r=fn.call("round", p.score, 2, "HALF_UP")).compile("falkordb")
        ),
    ):
        with pytest.raises(VoyagerError) as exc_info:
            call()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "falkordb" in str(exc_info.value).lower()


def test_spec_json_nonfinite_floats_are_valid_json_and_lossless() -> None:
    query = Query().return_(
        nan_v=lit(float("nan")),
        inf_v=lit(float("inf")),
        ninf_v=lit(float("-inf")),
        nested=lit([float("nan"), {"inf": float("inf"), "ninf": float("-inf")}]),
    )
    text = query.to_json()
    # Strict JSON forbids bare NaN / Infinity tokens.
    parsed = json.loads(
        text,
        parse_constant=lambda c: (_ for _ in ()).throw(ValueError(f"non-JSON constant {c}")),
    )
    Draft202012Validator(SCHEMA).validate(parsed)
    assert parsed == query.to_spec() == query.to_spec_dict()
    assert parsed["projections"][0][1] == ["lit", {"$voyager_float": "NaN"}]
    assert parsed["projections"][1][1] == ["lit", {"$voyager_float": "Infinity"}]
    assert parsed["projections"][2][1] == ["lit", {"$voyager_float": "-Infinity"}]

    compiled_from_json = compile_query_from_spec(parsed, "cypher")
    direct = query.compile("cypher")
    assert compiled_from_json["statement"] == direct.statement
    assert compiled_from_json["parameters"] == direct.parameters

    # Verify the CLI binary accepts Query.to_json() output too if built.
    voyager_bin = REPO_ROOT / "target" / "debug" / "voyager"
    if voyager_bin.exists():
        proc = subprocess.run(
            [str(voyager_bin), "compile", "-d", "cypher", "-"],
            input=text,
            text=True,
            capture_output=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        assert "0.0/0.0" in proc.stdout
        assert "1.0/0.0" in proc.stdout
        assert "-1.0/0.0" in proc.stdout


def test_spec_export_refuses_reserved_float_sentinel_key() -> None:
    colliding = {"$voyager_float": "NaN"}
    query = Query().return_(v=lit(colliding))
    query_messages = []
    for export in (query.to_spec, query.to_spec_dict, query.to_json):
        with pytest.raises(VoyagerInputValueError) as exc_info:
            export()
        assert exc_info.value.code == "INVALID_INPUT"
        assert "$voyager_float" in str(exc_info.value)
        query_messages.append(str(exc_info.value))

    for reserved_value in (
        [{"$voyager_float": "Infinity"}],
        {"a": {"$voyager_float": "NaN"}},
        {"$voyager_float": "hello"},
        {"$voyager_float": 1},
    ):
        nested = Query().return_(v=lit(reserved_value))
        with pytest.raises(VoyagerInputValueError) as nested_exc:
            nested.to_spec()
        assert nested_exc.value.code == "INVALID_INPUT"
        assert "$voyager_float" in str(nested_exc.value)

    with pytest.raises(VoyagerInputValueError) as expr_exc:
        lit(colliding).to_spec_dict()
    assert expr_exc.value.code == "INVALID_INPUT"
    assert "$voyager_float" in str(expr_exc.value)
    assert str(expr_exc.value) in query_messages

    # LiteralExpr.to_spec() alone returns raw values and does not refuse user maps.
    assert lit(colliding).to_spec() == ("lit", colliding)
    assert lit({"a": {"$voyager_float": "NaN"}}).to_spec() == (
        "lit",
        {"a": {"$voyager_float": "NaN"}},
    )

    # Direct compilation still treats the map as an ordinary parameter map.
    direct = query.compile("cypher")
    assert direct.parameters == {"__v0": colliding}


def test_reserved_float_map_composite_queries_compile_and_export_is_refused() -> None:
    reserved = {"$voyager_float": "NaN"}
    expressions = [
        (lit(reserved), ("cypher", "sql_pgq")),
        (map_({"a": lit(reserved)}), ("cypher", "sql_pgq")),
        (case().when(lit(True), lit(reserved)).else_(lit(None)), ("cypher", "sql_pgq")),
        (ListLiteralExpr([lit(reserved)]), ("cypher", "sql_pgq")),
        (list_comprehension("x", ListLiteralExpr([lit(1)]), map_expr=lit(reserved)), ("cypher",)),
    ]
    for expr, dialects in expressions:
        query = Query().return_(v=expr)
        for dialect in dialects:
            compiled = query.compile(dialect, graph_name="zz_f716_graph")
            assert compiled.statement
            if dialect == "cypher":
                assert reserved in list(compiled.parameters.values())
        with pytest.raises(VoyagerInputValueError) as exc_info:
            query.to_spec()
        assert exc_info.value.code == "INVALID_INPUT"
        assert "$voyager_float" in str(exc_info.value)
        with pytest.raises(VoyagerInputValueError) as expr_exc:
            expr.to_spec_dict()
        assert expr_exc.value.code == "INVALID_INPUT"
        assert str(expr_exc.value) == str(exc_info.value)

    mapped = Query().return_(v=map_({"a": lit(reserved)})).compile("cypher")
    assert reserved in list(mapped.parameters.values())


def test_spec_export_keeps_float_suffix_key_and_nested_ordinary_map() -> None:
    for value in (
        {"$voyager_floatx": "NaN"},
        {"a": {"$voyager_float": "NaN", "b": 2}},
    ):
        query = Query().return_(v=lit(value))
        spec = query.to_spec()
        assert spec["projections"][0][1] == ["lit", value]
        parsed = json.loads(query.to_json())
        assert parsed == spec
        compiled = compile_query_from_spec(spec, "cypher")
        direct = query.compile("cypher")
        assert compiled["statement"] == direct.statement
        assert compiled["parameters"] == direct.parameters
        assert value in list(compiled["parameters"].values())


def test_spec_export_keeps_two_key_map_containing_reserved_float_key() -> None:
    value = {"$voyager_float": "NaN", "other": 1}
    query = Query().return_(v=lit(value))
    spec = query.to_spec()
    parsed = json.loads(
        query.to_json(),
        parse_constant=lambda c: (_ for _ in ()).throw(ValueError(f"non-JSON constant {c}")),
    )
    assert spec == parsed
    assert parsed["projections"][0][1] == ["lit", value]
    compiled = compile_query_from_spec(parsed, "cypher")
    direct = query.compile("cypher")
    assert compiled["statement"] == direct.statement
    assert compiled["parameters"] == direct.parameters
    assert value in list(compiled["parameters"].values())


def test_expression_spec_json_encodes_nonfinite_floats_as_strict_json() -> None:
    for raw, token in (
        (float("nan"), "NaN"),
        (float("inf"), "Infinity"),
        (float("-inf"), "-Infinity"),
    ):
        raw_spec = lit(raw).to_spec()
        assert raw_spec[0] == "lit"
        assert isinstance(raw_spec[1], float)
        if token == "NaN":
            assert math.isnan(raw_spec[1])
        elif token == "Infinity":
            assert math.isinf(raw_spec[1]) and raw_spec[1] > 0
        else:
            assert math.isinf(raw_spec[1]) and raw_spec[1] < 0
        assert lit(raw).to_spec_dict()["expr"] == ("lit", {"$voyager_float": token})

    nested = lit({"values": [float("nan"), {"neg": float("-inf")}]})
    nested_raw = nested.to_spec()
    assert isinstance(nested_raw[1], dict)
    assert math.isnan(nested_raw[1]["values"][0])
    assert math.isinf(nested_raw[1]["values"][1]["neg"])
    assert nested_raw[1]["values"][1]["neg"] < 0
    assert nested.to_spec_dict()["expr"] == (
        "lit",
        {"values": [{"$voyager_float": "NaN"}, {"neg": {"$voyager_float": "-Infinity"}}]},
    )
    assert map_({"a": lit(float("nan"))}).to_spec_dict()["expr"] == (
        "map",
        [("a", ("lit", {"$voyager_float": "NaN"}))],
    )
    for expr in (lit(float("nan")), lit(float("inf")), lit(float("-inf")), nested):
        document = expr.to_spec_dict()
        text = json.dumps(document, allow_nan=False)
        assert "$voyager_float" in text
        assert json.loads(text)["expr"][0] == "lit"


def test_expression_map_reserved_float_key_refused_on_export_like_literal_map() -> None:
    reserved_expr = map_({"$voyager_float": "NaN"})
    # Construction and raw expression serialization stay unchanged.
    assert reserved_expr.to_spec() == ("map", [("$voyager_float", ("lit", "NaN"))])

    with pytest.raises(VoyagerInputValueError) as literal_exc:
        lit({"$voyager_float": "NaN"}).to_spec_dict()
    with pytest.raises(VoyagerInputValueError) as map_exc:
        reserved_expr.to_spec_dict()
    assert map_exc.value.code == "INVALID_INPUT"
    assert "$voyager_float" in str(map_exc.value)
    assert str(map_exc.value) == str(literal_exc.value)

    with pytest.raises(VoyagerInputValueError) as nested_exc:
        map_({"a": map_({"$voyager_float": "Infinity"})}).to_spec_dict()
    assert nested_exc.value.code == "INVALID_INPUT"
    assert str(nested_exc.value) == str(literal_exc.value)

    # Two-key maps containing the reserved key remain ordinary exports.
    two_key = map_({"$voyager_float": "NaN", "other": 1})
    assert two_key.to_spec_dict()["expr"] == (
        "map",
        [("$voyager_float", ("lit", "NaN")), ("other", ("lit", 1))],
    )
    # The export guard is restored after the refusal.
    assert map_({"a": lit(float("nan"))}).to_spec()[1][0][1][1] != "NaN"


def _assert_nonfinite_float(value: object, kind: str) -> None:
    assert isinstance(value, float), f"expected a real float, got {type(value).__name__}: {value!r}"
    if kind == "nan":
        assert math.isnan(value), value
    elif kind == "inf":
        assert math.isinf(value) and value > 0, value
    else:
        assert math.isinf(value) and value < 0, value


def _collect_nonfinite_floats(value: object) -> list[float]:
    found: list[float] = []
    if isinstance(value, float) and not math.isfinite(value):
        found.append(value)
    elif isinstance(value, dict):
        assert not (len(value) == 1 and "$voyager_float" in value), (
            f"sentinel map leaked into query construction/compilation: {value!r}"
        )
        for item in value.values():
            found.extend(_collect_nonfinite_floats(item))
    elif isinstance(value, (list, tuple)):
        for item in value:
            found.extend(_collect_nonfinite_floats(item))
    return found


def _contains_sentinel(value: object, token: str) -> bool:
    if isinstance(value, dict):
        if value == {"$voyager_float": token}:
            return True
        return any(_contains_sentinel(item, token) for item in value.values())
    if isinstance(value, (list, tuple)):
        return any(_contains_sentinel(item, token) for item in value)
    return False


def _normalise_params(value: object) -> object:
    if isinstance(value, float) and not math.isfinite(value):
        if math.isnan(value):
            return ("nan",)
        return ("inf",) if value > 0 else ("-inf",)
    if isinstance(value, dict):
        return {key: _normalise_params(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_normalise_params(item) for item in value]
    return value


def test_nonfinite_composite_expressions_compile_raw_and_spec_roundtrips() -> None:
    values = (
        ("nan", float("nan"), "NaN"),
        ("inf", float("inf"), "Infinity"),
        ("-inf", float("-inf"), "-Infinity"),
    )
    inline_markers = {
        "nan": {
            "cypher": "0.0/0.0",
            "sql_pgq": "CAST('NaN' AS DOUBLE PRECISION)",
            "duck_pgq": "CAST('NaN' AS DOUBLE)",
        },
        "inf": {
            "cypher": "1.0/0.0",
            "sql_pgq": "CAST('Infinity' AS DOUBLE PRECISION)",
            "duck_pgq": "CAST('Infinity' AS DOUBLE)",
        },
        "-inf": {
            "cypher": "-1.0/0.0",
            "sql_pgq": "CAST('-Infinity' AS DOUBLE PRECISION)",
            "duck_pgq": "CAST('-Infinity' AS DOUBLE)",
        },
    }
    all_dialects = ("cypher", "sql_pgq", "duck_pgq")
    builders = (
        ("lit", lambda value: lit(value), all_dialects),
        ("lit_map", lambda value: lit({"a": value}), all_dialects),
        ("lit_list", lambda value: lit([value]), all_dialects),
        ("map_", lambda value: map_({"a": lit(value)}), all_dialects),
        ("case", lambda value: case().when(lit(True), lit(value)).else_(lit(None)), all_dialects),
        ("list_literal", lambda value: ListLiteralExpr([lit(value)]), all_dialects),
        (
            "list_comprehension",
            lambda value: list_comprehension("x", ListLiteralExpr([lit(1)]), map_expr=lit(value)),
            ("cypher",),
        ),
    )
    for label, build, dialects in builders:
        for kind, value, token in values:
            expr = build(value)
            query = Query().return_(v=expr)

            # Construction path keeps raw non-finite floats, never sentinel maps.
            raw = expr.to_spec()
            raw_floats = _collect_nonfinite_floats(raw)
            assert len(raw_floats) == 1, (label, kind, raw)
            _assert_nonfinite_float(raw_floats[0], kind)
            assert "$voyager_float" not in repr(raw)

            # Export encodes the sentinel and remains strict JSON.
            spec = query.to_spec()
            assert _contains_sentinel(spec, token), (label, kind, spec)
            assert _contains_sentinel(expr.to_spec_dict()["expr"], token)
            parsed = json.loads(
                query.to_json(),
                parse_constant=lambda c: (_ for _ in ()).throw(
                    ValueError(f"non-JSON constant {c}")
                ),
            )
            assert parsed == spec

            for dialect in dialects:
                compiled = query.compile(dialect, graph_name="zz_f716_graph")
                assert "$voyager_float" not in compiled.statement
                nonfinite_params = _collect_nonfinite_floats(compiled.parameters)
                if nonfinite_params:
                    assert len(nonfinite_params) == 1, (label, kind, dialect, compiled.parameters)
                    _assert_nonfinite_float(nonfinite_params[0], kind)
                else:
                    assert inline_markers[kind][dialect] in compiled.statement, (
                        label,
                        kind,
                        dialect,
                        compiled.statement,
                    )

                from_spec = compile_query_from_spec(parsed, dialect, graph_name="zz_f716_graph")
                assert from_spec["statement"] == compiled.statement, (label, kind, dialect)
                assert _normalise_params(from_spec["parameters"]) == _normalise_params(
                    compiled.parameters
                ), (label, kind, dialect)
