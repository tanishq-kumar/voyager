"""Live Neo4j execution of the Cypher 25 query dialect.

The test runs the compiled statements against the Neo4j 2026 server that accepts
``CYPHER 25`` and the ``IS LABELED`` predicate. It skips when that server is
unreachable or rejects the capability probes instead of pretending the Cypher 25
criterion passed.
"""

from __future__ import annotations

import math
import os
import socket
from collections.abc import Iterator
from typing import Any

import pytest
from voyager_ogm._voyager_rs import compile_query_from_spec

pytestmark = pytest.mark.live

HOST = os.environ.get("VOYAGER_TEST_HOST") or "127.0.0.1"
NEO4J_PORT = int(os.environ.get("VOYAGER_NEO4J_2026_PORT") or "7691")
NEO4J_PASSWORD = os.environ.get("NEO4J_PASSWORD", "voyagerpass123")
LABEL = "ZzC25501Person"
EMPLOYEE = "ZzC25501Employee"
OTHER_LABEL = "ZzC25501Other"
PROBE_LABEL = "ZzC25501Probe"
KNOWS = "ZzC25501KNOWS"

SINGLE_LABEL_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [[["node", "n", [LABEL]]]],
            "where": ["label", "n", [LABEL]],
        }
    ],
    "projections": [["field", "n", "name", "name"]],
    "order_by": [[["prop", "n", "name"], "ASC"]],
}

MULTI_LABEL_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [[["node", "n", [LABEL]]]],
            "where": ["label", "n", [LABEL, EMPLOYEE]],
        }
    ],
    "projections": [["field", "n", "name", "name"]],
    "order_by": [[["prop", "n", "name"], "ASC"]],
}

OR_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [[["node", "n", []]]],
            "where": [
                "bin",
                "or",
                ["label", "n", [LABEL]],
                ["label", "n", [EMPLOYEE]],
            ],
        }
    ],
    "projections": [["field", "n", "name", "name"]],
    "order_by": [[["prop", "n", "name"], "ASC"]],
}

NOT_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [[["node", "n", [LABEL]]]],
            "where": ["unary", "not", ["label", "n", [EMPLOYEE]]],
        }
    ],
    "projections": [["field", "n", "name", "name"]],
    "order_by": [[["prop", "n", "name"], "ASC"]],
}

CASE_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [{"paths": [[["node", "n", [LABEL]]]]}],
    "projections": [
        ["field", "n", "name", "name"],
        [
            "expr",
            [
                "case",
                None,
                [
                    [
                        ["label", "n", [EMPLOYEE]],
                        ["lit", "employee"],
                    ],
                    [
                        ["label", "n", [LABEL]],
                        ["lit", "person"],
                    ],
                ],
                ["lit", "other"],
            ],
            "kind",
        ],
    ],
    "order_by": [[["prop", "n", "name"], "ASC"]],
}

PATH_LENGTH_SPEC: dict[str, Any] = {
    "spec_version": 1,
    "matches": [
        {
            "paths": [
                [
                    [
                        "node",
                        "a",
                        [LABEL],
                        None,
                    ],
                    [
                        "edge",
                        "outgoing",
                        [KNOWS],
                        "r",
                        None,
                        None,
                        None,
                    ],
                    [
                        "node",
                        "b",
                        [LABEL],
                        None,
                    ],
                ]
            ],
            "where": ["bin", "eq", ["prop", "a", "name"], ["lit", "Alice"]],
            "path_variable": "p",
        }
    ],
    "projections": [
        ["expr", ["fn", "path_length", [["ident", "p"]]], "value"],
    ],
}

ALICE_WHERE = ["bin", "eq", ["prop", "p", "name"], ["lit", "Alice"]]

SEED = (
    f"CREATE (:{LABEL}:{EMPLOYEE} {{name: 'Alice', score: 1.0, tags: ['a', 'b']}}), "
    f"(:{LABEL} {{name: 'Bob', score: 2.0, tags: ['c']}}), "
    f"(:{EMPLOYEE} {{name: 'Carol', score: 3.0, tags: []}}), "
    f"(:{OTHER_LABEL} {{name: 'Dave'}})"
)
SEED_LINK = (
    f"MATCH (a:{LABEL} {{name: 'Alice'}}), (b:{LABEL} {{name: 'Bob'}}) CREATE (a)-[:{KNOWS}]->(b)"
)
CLEANUP = (
    f"MATCH (n) WHERE n:{LABEL} OR n:{EMPLOYEE} OR n:{OTHER_LABEL} "
    f"OR n:{PROBE_LABEL} DETACH DELETE n"
)


def _is_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1):
            return True
    except OSError:
        return False


def _server_version(session: object) -> str:
    records = session.run("CALL dbms.components() YIELD versions RETURN versions").data()
    versions = records[0]["versions"] if records else []
    return ", ".join(str(version) for version in versions) or "unknown"


def _require_cypher_25_with_label_predicate(session: object) -> str:
    version = _server_version(session)
    probes = (
        "CYPHER 25 RETURN 1 AS ok",
        f"CYPHER 25 MATCH (n) WHERE n IS LABELED {PROBE_LABEL} RETURN n LIMIT 0",
    )
    for probe in probes:
        try:
            session.run(probe).consume()
        except Exception as error:
            pytest.skip(
                f"Neo4j {version} rejects the Cypher 25 probe {probe!r}: "
                f"{type(error).__name__}: {error}"
            )
    return version


def _projection_spec(expression: list[Any], where: list[Any] | None = None) -> dict[str, Any]:
    match: dict[str, Any] = {"paths": [[["node", "p", [LABEL]]]]}
    if where is not None:
        match["where"] = where
    return {
        "spec_version": 1,
        "matches": [match],
        "projections": [["expr", expression, "value"]],
    }


def _execute(session: object, spec: dict[str, Any]) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    compiled = compile_query_from_spec(spec, "cypher_25")
    statement = compiled["statement"]
    rows = [
        dict(record) for record in session.run(f"CYPHER 25 {statement}", **compiled["parameters"])
    ]
    return compiled, rows


@pytest.fixture(scope="module")
def session() -> Iterator[object]:
    if not _is_open(NEO4J_PORT):
        pytest.skip(f"Neo4j 2026 not reachable on {HOST}:{NEO4J_PORT}")

    from neo4j import GraphDatabase

    driver = GraphDatabase.driver(
        f"bolt://{HOST}:{NEO4J_PORT}",
        auth=("neo4j", NEO4J_PASSWORD),
        connection_timeout=2.0,
    )
    try:
        with driver.session() as live:
            _require_cypher_25_with_label_predicate(live)

            live.run(CLEANUP).consume()
            live.run(SEED).consume()
            live.run(SEED_LINK).consume()
            try:
                yield live
            finally:
                live.run(CLEANUP).consume()
    finally:
        driver.close()


def test_live_neo4j_cypher_25_label_predicates(session: object) -> None:
    single, rows = _execute(session, SINGLE_LABEL_SPEC)
    assert " IS LABELED " in single["statement"], single["statement"]
    assert rows == [{"name": "Alice"}, {"name": "Bob"}]

    multi, rows = _execute(session, MULTI_LABEL_SPEC)
    assert " IS LABELED " in multi["statement"], multi["statement"]
    assert rows == [{"name": "Alice"}]

    either, rows = _execute(session, OR_SPEC)
    assert " IS LABELED " in either["statement"], either["statement"]
    assert rows == [
        {"name": "Alice"},
        {"name": "Bob"},
        {"name": "Carol"},
    ]

    negated, rows = _execute(session, NOT_SPEC)
    assert " IS LABELED " in negated["statement"], negated["statement"]
    assert rows == [{"name": "Bob"}]

    cased, rows = _execute(session, CASE_SPEC)
    assert " IS LABELED " in cased["statement"], cased["statement"]
    assert rows == [
        {"name": "Alice", "kind": "employee"},
        {"name": "Bob", "kind": "person"},
    ]


def test_live_neo4j_cypher_25_accepted_function_aliases(session: object) -> None:
    compiled, rows = _execute(
        session,
        _projection_spec(["fn", "collect_list", [["prop", "p", "name"]]]),
    )
    assert "collect_list(p.name)" in compiled["statement"], compiled["statement"]
    assert sorted(rows[0]["value"]) == ["Alice", "Bob"]

    compiled, rows = _execute(session, PATH_LENGTH_SPEC)
    assert "path_length(p)" in compiled["statement"], compiled["statement"]
    assert rows == [{"value": 1}]

    compiled, rows = _execute(
        session,
        _projection_spec(
            [
                "fn",
                "duration_between",
                [
                    ["fn", "localdatetime", [["lit", "2020-01-01T00:00:00"]]],
                    ["fn", "localdatetime", [["lit", "2020-01-02T00:00:00"]]],
                ],
            ],
            where=ALICE_WHERE,
        ),
    )
    assert "duration_between(localdatetime(" in compiled["statement"], compiled["statement"]
    assert rows[0]["value"].days == 1

    compiled, rows = _execute(
        session, _projection_spec(["fn", "ceiling", [["lit", 1.2]]], where=ALICE_WHERE)
    )
    assert "ceiling(" in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == 2.0

    compiled, rows = _execute(
        session, _projection_spec(["fn", "ln", [["lit", 2.0]]], where=ALICE_WHERE)
    )
    assert "ln(" in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == pytest.approx(math.log(2.0))

    compiled, rows = _execute(session, _projection_spec(["fn", "lower", [["prop", "p", "name"]]]))
    assert "lower(p.name)" in compiled["statement"], compiled["statement"]
    assert sorted(row["value"] for row in rows) == ["alice", "bob"]

    compiled, rows = _execute(
        session, _projection_spec(["fn", "char_length", [["prop", "p", "name"]]])
    )
    assert "char_length(p.name)" in compiled["statement"], compiled["statement"]
    assert sorted(row["value"] for row in rows) == [3, 5]

    compiled, rows = _execute(
        session,
        _projection_spec(["fn", "percentile_cont", [["prop", "p", "score"], ["lit", 0.5]]]),
    )
    assert "percentile_cont(p.score," in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == pytest.approx(1.5)

    compiled, rows = _execute(
        session,
        _projection_spec(["fn", "percentile_disc", [["prop", "p", "score"], ["lit", 0.5]]]),
    )
    assert "percentile_disc(p.score," in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == pytest.approx(1.0)

    compiled, rows = _execute(
        session, _projection_spec(["fn", "stdev_samp", [["prop", "p", "score"]]])
    )
    assert "stdev_samp(p.score)" in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == pytest.approx(math.sqrt(0.5))

    compiled, rows = _execute(
        session, _projection_spec(["fn", "stdev_pop", [["prop", "p", "score"]]])
    )
    assert "stdev_pop(p.score)" in compiled["statement"], compiled["statement"]
    assert rows[0]["value"] == pytest.approx(0.5)


@pytest.mark.parametrize(
    ("source", "emitted", "literal", "prefix"),
    [
        ("local_datetime", "localdatetime", "2020-01-01T00:00:00", "2020-01-01T00:00:00"),
        ("local_time", "localtime", "12:00:00", "12:00:00"),
        (
            "zoned_datetime",
            "datetime",
            "2020-01-01T00:00:00Z",
            "2020-01-01T00:00:00",
        ),
        ("zoned_time", "time", "12:00:00", "12:00:00"),
    ],
)
def test_live_neo4j_cypher_25_temporal_rewrites(
    session: object, source: str, emitted: str, literal: str, prefix: str
) -> None:
    compiled, rows = _execute(
        session,
        _projection_spec(["fn", source, [["lit", literal]]], where=ALICE_WHERE),
    )
    assert f"{emitted}(" in compiled["statement"], compiled["statement"]
    assert f"{source}(" not in compiled["statement"], compiled["statement"]
    assert str(rows[0]["value"]).startswith(prefix), rows[0]["value"]


def test_live_neo4j_cypher_25_cardinality_rewrite(session: object) -> None:
    compiled, rows = _execute(
        session, _projection_spec(["fn", "cardinality", [["prop", "p", "tags"]]])
    )
    assert "size(p.tags)" in compiled["statement"], compiled["statement"]
    assert "cardinality(" not in compiled["statement"], compiled["statement"]
    assert sorted(row["value"] for row in rows) == [1, 2]
