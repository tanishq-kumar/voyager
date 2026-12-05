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


def test_cypher_25_rewrites_rejected_aliases_and_keeps_accepted_gql_spellings() -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["expr", ["fn", "cardinality", [["prop", "p", "tags"]]], "n"],
            ["expr", ["fn", "lower", [["prop", "p", "name"]]], "lowered"],
            ["expr", ["fn", "char_length", [["prop", "p", "name"]]], "length"],
        ],
    }

    cypher = compile_query_from_spec(spec, "cypher")
    assert "size(p.tags)" in cypher["statement"]
    assert "toLower(p.name)" in cypher["statement"]
    assert "size(p.name)" in cypher["statement"]

    cypher_25 = compile_query_from_spec(spec, "cypher_25")
    assert cypher_25["statement"] == (
        "MATCH (p:Person) RETURN size(p.tags) AS n, lower(p.name) AS lowered, "
        "char_length(p.name) AS length"
    )

    temporal_spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["expr", ["fn", "local_datetime", [["prop", "p", "at"]]], "at"],
            ["expr", ["fn", "local_time", [["prop", "p", "clock"]]], "clock"],
            ["expr", ["fn", "zoned_datetime", [["prop", "p", "at"]]], "zoned_at"],
            ["expr", ["fn", "zoned_time", [["prop", "p", "clock"]]], "zoned_clock"],
        ],
    }
    temporal = compile_query_from_spec(temporal_spec, "cypher_25")
    assert temporal["statement"] == (
        "MATCH (p:Person) RETURN localdatetime(p.at) AS at, localtime(p.clock) AS clock, "
        "datetime(p.at) AS zoned_at, time(p.clock) AS zoned_clock"
    )


def test_inspect_native_wire_accepts_cypher_25() -> None:
    import json

    payload = json.loads(inspect_native_wire("cypher_25", "RETURN $v", {"v": 1}))
    assert payload["protocol"] == "bolt"
    assert "v" in payload["values"]
