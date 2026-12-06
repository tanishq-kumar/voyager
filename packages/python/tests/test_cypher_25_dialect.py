"""Cypher 25 query dialect through the Python compile entry points."""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import Node, Query, VoyagerError
from voyager_ogm._voyager_rs import compile_query_from_spec, inspect_native_wire


class ZzC25501Person(Node):
    __label__ = "ZzC25501Person"

    name: str


LABEL_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [[["node", "i", ["Node"]]]],
            "where": ["label", "i", ["A", "B"]],
        }
    ],
    "projections": [["field", "i", "name", None]],
}

COLLECT_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
    "projections": [["expr", ["fn", "collect_list", [["prop", "p", "name"]]], "names"]],
}


def test_cypher_25_emits_is_labeled_and_cypher_is_unchanged() -> None:
    cypher = compile_query_from_spec(LABEL_SPEC, "cypher")
    assert cypher["statement"] == "MATCH (i:Node) WHERE i:A:B RETURN i.name"

    cypher_25 = compile_query_from_spec(LABEL_SPEC, "cypher_25")
    assert cypher_25["statement"] == "MATCH (i:Node) WHERE i IS LABELED A&B RETURN i.name"


def test_cypher_25_accepts_collect_list_and_cypher_rejects_it() -> None:
    compiled = compile_query_from_spec(COLLECT_SPEC, "cypher_25")
    assert compiled["statement"] == ("MATCH (p:Person) RETURN collect_list(p.name) AS names")

    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(COLLECT_SPEC, "cypher")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert "collect_list" in str(exc_info.value)
    assert "cypher_25" in str(exc_info.value)


def test_fluent_query_compiles_on_cypher_25() -> None:
    person = ZzC25501Person.alias("p")
    compiled = Query.match(person).return_(name=person.name).compile("cypher_25")
    assert compiled.statement == "MATCH (p:ZzC25501Person) RETURN p.name AS name"
    assert compiled.dialect == "cypher_25"


def test_cypher_25_rejects_unknown_aliases() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(LABEL_SPEC, "cypher25")
    assert exc_info.value.code == "UNSUPPORTED_DIALECT"


@pytest.mark.parametrize(
    "function",
    [
        "ceiling",
        "ln",
        "local_time",
        "local_datetime",
        "zoned_time",
        "zoned_datetime",
        "duration_between",
        "collect_list",
        "percentile_cont",
        "percentile_disc",
        "stdev_samp",
        "stdev_pop",
    ],
)
def test_cypher_rejects_cypher_25_only_functions(function: str) -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", ["fn", function, []], "value"]],
    }

    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert function in str(exc_info.value)
    assert "cypher_25" in str(exc_info.value)

    emitted = {
        "local_datetime": "localdatetime",
        "local_time": "localtime",
        "zoned_datetime": "datetime",
        "zoned_time": "time",
    }.get(function, function)
    compiled = compile_query_from_spec(spec, "cypher_25")
    assert compiled["statement"] == f"MATCH (p:Person) RETURN {emitted}() AS value"


@pytest.mark.parametrize(
    ("alias", "has_arg", "cypher_expected", "cypher_25_expected"),
    [
        ("ceiling", True, None, "ceiling"),
        ("ln", True, None, "ln"),
        ("duration_between", True, None, "duration_between"),
        ("collect_list", True, None, "collect_list"),
        ("percentile_cont", True, None, "percentile_cont"),
        ("percentile_disc", True, None, "percentile_disc"),
        ("stdev_samp", True, None, "stdev_samp"),
        ("stdev_pop", True, None, "stdev_pop"),
        ("local_datetime", True, None, "local_datetime"),
        ("local_datetime", False, None, "localdatetime"),
        ("local_time", True, None, "local_time"),
        ("local_time", False, None, "localtime"),
        ("zoned_datetime", True, None, "zoned_datetime"),
        ("zoned_datetime", False, None, "datetime"),
        ("zoned_time", True, None, "zoned_time"),
        ("zoned_time", False, None, "time"),
        ("char_length", True, "size", "char_length"),
        ("character_length", True, "size", "character_length"),
        ("lower", True, "toLower", "lower"),
        ("upper", True, "toUpper", "upper"),
        ("path_length", True, "length", "path_length"),
        ("cardinality", True, "size", "size"),
    ],
)
def test_function_alias_table_per_dialect(
    alias: str,
    has_arg: bool,
    cypher_expected: str | None,
    cypher_25_expected: str,
) -> None:
    args: list[Any] = [["prop", "p", "name"]] if has_arg else []
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", ["fn", alias, args], "value"]],
    }
    if cypher_expected is None:
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(spec, "cypher")
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    else:
        cypher = compile_query_from_spec(spec, "cypher")
        call = f"{cypher_expected}(p.name)" if has_arg else f"{cypher_expected}()"
        assert cypher["statement"] == f"MATCH (p:Person) RETURN {call} AS value"

    cypher_25 = compile_query_from_spec(spec, "cypher_25")
    call_25 = f"{cypher_25_expected}(p.name)" if has_arg else f"{cypher_25_expected}()"
    assert cypher_25["statement"] == f"MATCH (p:Person) RETURN {call_25} AS value"


def test_cypher_25_rewrites_cardinality_and_keeps_accepted_gql_spellings() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["expr", ["fn", "cardinality", [["prop", "p", "tags"]]], "n"],
            ["expr", ["fn", "lower", [["prop", "p", "name"]]], "lowered"],
            ["expr", ["fn", "upper", [["prop", "p", "name"]]], "uppered"],
            ["expr", ["fn", "char_length", [["prop", "p", "name"]]], "length"],
            ["expr", ["fn", "character_length", [["prop", "p", "name"]]], "full_length"],
        ],
    }

    cypher = compile_query_from_spec(spec, "cypher")
    assert "size(p.tags)" in cypher["statement"]
    assert "toLower(p.name)" in cypher["statement"]
    assert "toUpper(p.name)" in cypher["statement"]
    assert "size(p.name)" in cypher["statement"]

    cypher_25 = compile_query_from_spec(spec, "cypher_25")
    assert cypher_25["statement"] == (
        "MATCH (p:Person) RETURN size(p.tags) AS n, lower(p.name) AS lowered, "
        "upper(p.name) AS uppered, char_length(p.name) AS length, "
        "character_length(p.name) AS full_length"
    )

    temporal_spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["expr", ["fn", "local_datetime", [["prop", "p", "at"]]], "at"],
            ["expr", ["fn", "local_time", [["prop", "p", "clock"]]], "clock"],
            ["expr", ["fn", "zoned_datetime", [["prop", "p", "at"]]], "zoned_at"],
            ["expr", ["fn", "zoned_time", [["prop", "p", "clock"]]], "zoned_clock"],
            ["expr", ["fn", "local_datetime", []], "now_local_dt"],
            ["expr", ["fn", "local_time", []], "now_local_t"],
            ["expr", ["fn", "zoned_datetime", []], "now_zoned_dt"],
            ["expr", ["fn", "zoned_time", []], "now_zoned_t"],
        ],
    }
    temporal = compile_query_from_spec(temporal_spec, "cypher_25")
    assert temporal["statement"] == (
        "MATCH (p:Person) RETURN local_datetime(p.at) AS at, local_time(p.clock) AS clock, "
        "zoned_datetime(p.at) AS zoned_at, zoned_time(p.clock) AS zoned_clock, "
        "localdatetime() AS now_local_dt, localtime() AS now_local_t, "
        "datetime() AS now_zoned_dt, time() AS now_zoned_t"
    )


def test_cypher_25_let_filter_and_double_where_fix() -> None:
    spec = {
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "p", ["Person"]]]],
                "where": ["bin", "gt", ["prop", "p", "age"], ["lit", 18]],
            }
        ],
        "linear_clauses": [
            ["filter", ["bin", "gt", ["prop", "p", "score"], ["lit", 10]]],
            ["let", "doubled", ["bin", "mul", ["prop", "p", "score"], ["lit", 2]]],
            ["filter", ["bin", "gt", ["ident", "doubled"], ["lit", 25]]],
        ],
        "projections": [["field", "p", "name", None]],
    }
    c25 = compile_query_from_spec(spec, "cypher_25")
    assert c25["statement"] == (
        "MATCH (p:Person) WHERE p.age > $__v0 FILTER p.score > $__v1 "
        "LET doubled = p.score * $__v2 FILTER doubled > $__v3 RETURN p.name"
    )
    c5 = compile_query_from_spec(spec, "cypher")
    assert c5["statement"] == (
        "MATCH (p:Person) WHERE p.age > $__v0 WITH * WHERE p.score > $__v1 "
        "WITH *, p.score * $__v2 AS doubled WHERE doubled > $__v3 RETURN p.name"
    )


def test_cypher_25_path_modes() -> None:
    import warnings

    def compile_mode(mode: str, max_hops: int | str | None) -> tuple[str, list[str]]:
        spec = {
            "spec_version": 1,
            "matches": [
                {
                    "path_mode": mode,
                    "path_variable": "p",
                    "paths": [
                        [
                            ["node", "a", ["Person"]],
                            ["edge", "outgoing", ["KNOWS"], "r", 1, max_hops, None],
                            ["node", "b", ["Person"]],
                        ]
                    ],
                }
            ],
            "projections": [["field", "b", "name", None]],
        }
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            compiled = compile_query_from_spec(spec, "cypher_25")
        return compiled["statement"], [str(w.message) for w in caught]

    stmt, warns = compile_mode("trail", 3)
    assert (
        stmt
        == "MATCH DIFFERENT RELATIONSHIPS p = (a:Person)-[r:KNOWS*1..3]->(b:Person) RETURN b.name"
    )
    assert warns == []

    stmt, warns = compile_mode("walk", 3)
    assert (
        stmt == "MATCH REPEATABLE ELEMENTS p = (a:Person)-[r:KNOWS*1..3]->(b:Person) RETURN b.name"
    )
    assert warns == []

    stmt, warns = compile_mode("walk", "unbounded")
    assert stmt == "MATCH p = (a:Person)-[r:KNOWS*1..]->(b:Person) RETURN b.name"
    assert len(warns) == 1

    stmt, warns = compile_mode("acyclic", 3)
    assert stmt == "MATCH p = ACYCLIC (a:Person)-[r:KNOWS]->{1,3}(b:Person) RETURN b.name"
    assert warns == []

    stmt, warns = compile_mode("simple", 3)
    assert stmt == "MATCH p = (a:Person)-[r:KNOWS*1..3]->(b:Person) RETURN b.name"
    assert len(warns) == 1


def test_inspect_native_wire_accepts_cypher_25() -> None:
    import json

    payload = json.loads(inspect_native_wire("cypher_25", "RETURN $v", {"v": 1}))
    assert payload["protocol"] == "bolt"
    assert "v" in payload["values"]
