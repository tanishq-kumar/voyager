"""Live differential tests verifying query semantics across optimization levels.

For each query in the suite, compiles at ``none``, ``standard``, and ``aggressive``
and asserts identical result multisets and value types on live Neo4j 5.26 and
embedded DuckPGQ. Covers CASE folding, dead-variable pruning (self-loops, joins,
WITH/CALL/UNWIND references, Model.alias()), arithmetic identity folds,
associative reassociation boundaries, and NaN comparisons, plus ordinary queries.
"""

from __future__ import annotations

import math
import os
import time
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    CompiledQuery,
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    Session,
    case,
    compile_query_from_spec,
    fn,
    lit,
    prop,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
NEO4J_2026_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7691"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
FALKORDB_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
LABEL = "ZzFix714Person"
REL = "ZZ_FIX714_KNOWS"
DUCK_GRAPH = "zz_fix714_diff_g"
FALKOR_GRAPH = "zz_fix714_diff_falkor"
AGE_GRAPH = "zz_fix714_diff_age"
PG19_GRAPH = "zz_fix714_diff_pg19"
OPTIMIZATION_LEVELS = ("none", "standard", "aggressive")


class ZzFix714Person(Node):
    __labels__ = [LABEL]

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    val: Mapped[int] = Field()
    flt: Mapped[float] = Field()
    city: Mapped[str] = Field()


class ZzFix714Knows(Relationship):
    __type__ = REL


def _live_required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _freeze_value(value: Any) -> Any:
    """Normalizes a Python value while preserving int/float/bool types and NaN."""
    if value is None:
        return ("none", None)
    if isinstance(value, bool):
        return ("bool", value)
    if isinstance(value, int):
        return ("int", value)
    if isinstance(value, float):
        if math.isnan(value):
            return ("float", "NaN")
        if value == 0.0 and math.copysign(1.0, value) < 0:
            return ("float", "-0.0")
        return ("float", value)
    if isinstance(value, str):
        return ("str", value)
    if isinstance(value, list):
        return ("list", tuple(_freeze_value(item) for item in value))
    if isinstance(value, dict):
        return ("dict", tuple(sorted((k, _freeze_value(v)) for k, v in value.items())))
    return (type(value).__name__, repr(value))


def _canonical_rows(rows: list[dict[str, Any]]) -> list[tuple[tuple[str, Any], ...]]:
    frozen = [tuple(sorted((k, _freeze_value(v)) for k, v in row.items())) for row in rows]
    return sorted(frozen, key=repr)


def assert_optimizer_levels_agree(
    session: Session,
    queries: list[tuple[str, Query | dict[str, Any]]],
    dialect: str,
    *,
    graph_name: str | None = None,
) -> dict[str, list[dict[str, Any]]]:
    """Compiles every query at none/standard/aggressive and asserts identical rows."""
    results: dict[str, list[dict[str, Any]]] = {}
    for name, query in queries:
        baseline: list[tuple[tuple[str, Any], ...]] | None = None
        baseline_raw: list[dict[str, Any]] | None = None
        for level in OPTIMIZATION_LEVELS:
            if isinstance(query, dict):
                compiled_dict = compile_query_from_spec(
                    query,
                    dialect,
                    graph_name=graph_name,
                    optimization_level=level,
                )
                stmt = compiled_dict["statement"]
                rows = session.execute(
                    CompiledQuery(
                        statement=stmt,
                        parameters=compiled_dict["parameters"],
                        dialect=dialect,
                    )
                ).all()
            else:
                compiled = query.compile(
                    dialect,
                    graph_name=graph_name,
                    optimization_level=level,
                )
                stmt = compiled.statement
                rows = session.execute(compiled).all()
            normalized = _canonical_rows(rows)
            if baseline is None:
                baseline = normalized
                baseline_raw = rows
            else:
                assert normalized == baseline, (
                    f"{dialect} query {name!r} diverged between 'none' and {level!r}:\n"
                    f"  none rows : {baseline_raw}\n"
                    f"  {level:10s}: {rows}\n"
                    f"  stmt ({level}): {stmt}"
                )
        assert baseline_raw is not None
        results[name] = baseline_raw
    return results


def _common_queries(*, include_self_loop_and_join: bool) -> list[tuple[str, Query]]:
    nan = float("nan")
    queries: list[tuple[str, Query]] = [
        (
            "f1_case_when_true_after_predicate",
            Query.match("p", LABEL)
            .return_(
                prop("p", "id").as_("id"),
                case()
                .when(prop("p", "age") > 30, "senior")
                .when(lit(True), "other")
                .end()
                .as_("tier"),
            )
            .order_by(prop("p", "id")),
        ),
        (
            "f1_case_when_one_eq_one_with_trailing_and_false",
            Query.match("p", LABEL)
            .return_(
                prop("p", "id").as_("id"),
                case()
                .when(lit(False), "dead")
                .when(prop("p", "age") > 30, "senior")
                .when(lit(1) == lit(1), "other")
                .when(prop("p", "age") < 28, "young")
                .else_("fallback")
                .as_("tier"),
            )
            .order_by(prop("p", "id")),
        ),
        (
            "f5_div_one_preserves_type",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_((prop("p", "val") / 1).as_("v")),
        ),
        (
            "f5_literal_int_div",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(
                (lit(10) / lit(3)).as_("d1"),
                (lit(7) / lit(2)).as_("d2"),
                (lit(10) / lit(2)).as_("d3"),
            ),
        ),
        (
            "f5_arithmetic_identities",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(
                (prop("p", "val") + 0).as_("add_r"),
                (lit(0) + prop("p", "val")).as_("add_l"),
                (prop("p", "val") - 0).as_("sub_r"),
                (prop("p", "val") * 1).as_("mul_r"),
                (lit(1) * prop("p", "val")).as_("mul_l"),
            ),
        ),
        (
            "f5_reassoc_float_rounding",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(((prop("p", "flt") + 1) + 1).as_("f")),
        ),
        (
            "f5_signed_zero_identity",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(
                ((lit(-9007199254740993) * lit(0.0)) + 0).as_("v_p0"),
                (0 + (lit(-9007199254740993) * lit(0.0))).as_("v_0p"),
                (lit(-0.0) * lit(9007199254740993)).as_("raw_negzero"),
                ((lit(-0.0) * lit(9007199254740993)) + 0).as_("negzero_p0"),
            ),
        ),
        (
            "f5_signed_zero_ordered_comparisons",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(
                (lit(-0.0) < lit(0.0)).as_("lt"),
                (lit(-0.0) <= lit(0.0)).as_("lte"),
                (lit(-0.0) > lit(0.0)).as_("gt"),
                (lit(-0.0) >= lit(0.0)).as_("gte"),
                (lit(-0.0) == lit(0.0)).as_("eq"),
                (lit(-0.0) != lit(0.0)).as_("neq"),
                (lit(0.0) < lit(-0.0)).as_("lt2"),
                (lit(0.0) <= lit(-0.0)).as_("lte2"),
                (lit(0.0) > lit(-0.0)).as_("gt2"),
                (lit(0.0) >= lit(-0.0)).as_("gte2"),
            ),
        ),
        (
            "f5_nan_comparisons",
            Query.match("p", LABEL)
            .where(prop("p", "id") == 1)
            .return_(
                (lit(nan) == lit(nan)).as_("nan_eq"),
                (lit(nan) != lit(nan)).as_("nan_neq"),
                (lit(nan) > 0.0).as_("nan_gt"),
                (lit(nan) < 0.0).as_("nan_lt"),
                (lit(0) < lit(nan)).as_("zero_lt_nan"),
            ),
        ),
        (
            "ordinary_eq_pushdown",
            Query.match("p", LABEL)
            .where(prop("p", "city") == "NYC")
            .return_(prop("p", "id").as_("id"), prop("p", "name").as_("name"))
            .order_by(prop("p", "id")),
        ),
        (
            "ordinary_range_and_folding",
            Query.match("p", LABEL)
            .where((prop("p", "age") + (lit(10) + lit(20))) > 58)
            .return_(prop("p", "id").as_("id"))
            .order_by(prop("p", "id")),
        ),
        (
            "ordinary_aggregation",
            Query.match("p", LABEL).return_(
                fn.count(prop("p", "id")).as_("cnt"),
                fn.sum(prop("p", "val")).as_("total"),
            ),
        ),
        (
            "ordinary_edge_traversal",
            Query.match("a", LABEL)
            .to(REL)
            .node("b", LABEL)
            .return_(prop("a", "id").as_("src"), prop("b", "id").as_("dst"))
            .order_by(prop("a", "id"))
            .order_by(prop("b", "id")),
        ),
    ]
    if include_self_loop_and_join:
        model_a = ZzFix714Person.alias()
        model_b = ZzFix714Person.alias("b")
        queries.extend(
            [
                (
                    "f2_self_loop_underscore",
                    Query.match("_a", LABEL).to(REL).node("_a").return_(prop("_a", "id").as_("id")),
                ),
                (
                    "f2_self_loop_unprojected_underscore",
                    Query.match("_a", LABEL).to(REL).node("_a").return_(lit(1).as_("ok")),
                ),
                (
                    "f2_self_loop_model_alias",
                    Query.match(model_a).to(ZzFix714Knows).node(model_a).return_(lit(1).as_("ok")),
                ),
                (
                    "f2_join_model_alias",
                    Query.match(model_a)
                    .pattern()
                    .node(model_a)
                    .to(ZzFix714Knows)
                    .node(model_b)
                    .return_(model_b.id.as_("id"))
                    .order_by(model_b.id),
                ),
                (
                    "f2_single_unused_underscore",
                    Query.match("_unused", LABEL)
                    .to(REL)
                    .node("b", LABEL)
                    .return_(prop("b", "id").as_("id"))
                    .order_by(prop("b", "id")),
                ),
            ]
        )
    return queries


def _cypher_extended_queries(
    *,
    include_with: bool = True,
    include_call: bool = True,
    include_unwind: bool = True,
    include_reciprocal: bool = False,
) -> list[tuple[str, Query | dict[str, Any]]]:
    queries: list[tuple[str, Query | dict[str, Any]]] = list(
        _common_queries(include_self_loop_and_join=True)
    )
    a_proxy = ZzFix714Person.alias("a")
    x_proxy = ZzFix714Person.alias("x")
    sub_call = Query.match(x_proxy).where(x_proxy.id == 1).return_(_a=x_proxy)
    unwind_spec: dict[str, Any] = {
        "spec_version": 1,
        "pipeline": [
            {
                "match": {
                    "paths": [[["node", "a", [LABEL]]]],
                    "where": ["bin", "eq", ["prop", "a", "id"], ["lit", 1]],
                }
            },
            {"unwind": [["list", [["ident", "a"]]], "_a"]},
            {
                "match": {
                    "paths": [
                        [
                            ["node", "_a", []],
                            ["edge", "outgoing", [REL]],
                            ["node", "b", [LABEL]],
                        ]
                    ]
                }
            },
            {
                "return": {
                    "projections": [["field", "b", "id", "id"]],
                    "order_by": [[["prop", "b", "id"], True]],
                }
            },
        ],
    }
    queries.append(
        (
            "f2_multi_match_underscore",
            Query.match("_a", LABEL)
            .match("_a")
            .to(REL)
            .node("b", LABEL)
            .return_(prop("b", "id").as_("id"))
            .order_by(prop("b", "id")),
        )
    )
    if include_with:
        queries.append(
            (
                "f2_with_alias_underscore",
                Query.match(a_proxy)
                .where(a_proxy.id == 1)
                .with_(_a=a_proxy)
                .match("_a")
                .to(REL)
                .node("b", LABEL)
                .return_(prop("b", "id").as_("id"))
                .order_by(prop("b", "id")),
            )
        )
    if include_call:
        queries.append(
            (
                "f2_call_subquery_alias_underscore",
                Query.call_subquery(sub_call)
                .match("_a")
                .to(REL)
                .node("b", LABEL)
                .return_(prop("b", "id").as_("id"))
                .order_by(prop("b", "id")),
            )
        )
    if include_unwind:
        queries.append(("f2_unwind_alias_underscore", unwind_spec))
    if include_reciprocal:
        queries.append(
            (
                "f5_signed_zero_reciprocal",
                Query.match("p", LABEL)
                .where(prop("p", "id") == 1)
                .return_((lit(1.0) / ((lit(-9007199254740993) * lit(0.0)) + 0)).as_("inv")),
            )
        )
    queries.extend(
        [
            (
                "f5_string_plus_zero",
                Query.match("p", LABEL)
                .where(prop("p", "id") == 1)
                .return_((prop("p", "name") + 0).as_("s")),
            ),
            (
                "f5_reassoc_string_plus",
                Query.match("p", LABEL)
                .where(prop("p", "id") == 1)
                .return_(((prop("p", "name") + 10) + 20).as_("s")),
            ),
        ]
    )
    return queries


def _assert_cypher_results(
    results: dict[str, list[dict[str, Any]]],
    *,
    expect_with: bool = True,
    expect_call: bool = True,
    expect_unwind: bool = True,
    expect_nan_as_greatest: bool = False,
) -> None:
    assert results["f1_case_when_true_after_predicate"] == [
        {"id": 1, "tier": "other"},
        {"id": 2, "tier": "senior"},
        {"id": 3, "tier": "other"},
    ]
    assert results["f2_self_loop_unprojected_underscore"] == []
    assert results["f2_self_loop_model_alias"] == []
    if expect_with:
        assert results["f2_with_alias_underscore"] == [{"id": 2}]
    if expect_call:
        assert results["f2_call_subquery_alias_underscore"] == [{"id": 2}]
    if expect_unwind:
        assert results["f2_unwind_alias_underscore"] == [{"id": 2}]
    assert results["f5_string_plus_zero"] == [{"s": "Alice0"}]
    assert results["f5_reassoc_string_plus"] == [{"s": "Alice1020"}]
    assert results["f5_reassoc_float_rounding"] == [{"f": 1e16}]
    assert results["f5_literal_int_div"] == [{"d1": 3, "d2": 3, "d3": 5}]
    assert all(type(v) is int for v in results["f5_literal_int_div"][0].values())
    if expect_nan_as_greatest:
        assert results["f5_nan_comparisons"] == [
            {
                "nan_eq": True,
                "nan_neq": False,
                "nan_gt": True,
                "nan_lt": False,
                "zero_lt_nan": True,
            }
        ]
    else:
        assert results["f5_nan_comparisons"] == [
            {
                "nan_eq": False,
                "nan_neq": True,
                "nan_gt": False,
                "nan_lt": False,
                "zero_lt_nan": False,
            }
        ]
    _assert_signed_zero_identity(results)
    _assert_signed_zero_ordered_comparisons(results)
    if "f5_signed_zero_reciprocal" in results:
        inv = results["f5_signed_zero_reciprocal"][0]["inv"]
        assert isinstance(inv, float) and math.isinf(inv) and inv > 0


def _assert_signed_zero_identity(results: dict[str, list[dict[str, Any]]]) -> None:
    rows = results["f5_signed_zero_identity"]
    assert len(rows) == 1
    row = rows[0]
    assert math.copysign(1.0, row["v_p0"]) == 1.0
    assert math.copysign(1.0, row["v_0p"]) == 1.0
    assert math.copysign(1.0, row["raw_negzero"]) == -1.0
    assert math.copysign(1.0, row["negzero_p0"]) == 1.0


def _assert_signed_zero_ordered_comparisons(
    results: dict[str, list[dict[str, Any]]],
) -> None:
    rows = results["f5_signed_zero_ordered_comparisons"]
    assert len(rows) == 1
    row = rows[0]
    assert set(row) == {"lt", "lte", "gt", "gte", "eq", "neq", "lt2", "lte2", "gt2", "gte2"}
    assert all(isinstance(v, bool) for v in row.values())
    assert row["eq"] is True and row["neq"] is False


def _run_bolt_differential(
    label: str,
    port: int,
    uri: str,
    *,
    include_signed_zero_reciprocal: bool = False,
) -> None:
    if not is_port_open(HOST, port):
        msg = f"{label} is not running on {HOST}:{port}"
        if _live_required():
            pytest.fail(msg)
        pytest.skip(msg)

    started = time.monotonic()
    with Session(uri, dialect="cypher") as session:
        try:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
        except Exception as exc:
            msg = f"{label} is unreachable on {HOST}:{port}: {exc}"
            if _live_required():
                pytest.fail(msg)
            pytest.skip(msg)
        try:
            session.execute(
                f"CREATE (a:{LABEL} {{id: 1, name: 'Alice', age: 25, val: 10, flt: 1e16, city: 'NYC'}}), "
                f"(b:{LABEL} {{id: 2, name: 'Bob', age: 40, val: 20, flt: 2.5, city: 'LA'}}), "
                f"(c:{LABEL} {{id: 3, name: 'Carol', age: 30, val: 30, flt: 3.5, city: 'NYC'}}), "
                f"(a)-[:{REL}]->(b), (b)-[:{REL}]->(c)"
            )
            results = assert_optimizer_levels_agree(
                session,
                _cypher_extended_queries(include_reciprocal=include_signed_zero_reciprocal),
                "cypher",
            )
            _assert_cypher_results(results)
        finally:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")

    elapsed = time.monotonic() - started
    assert elapsed > 0.005, (
        f"{label} live differential test completed suspiciously fast: {elapsed:.4f}s"
    )


def test_live_neo4j_optimizer_differential() -> None:
    _run_bolt_differential(
        "Neo4j 5.26",
        NEO4J_PORT,
        f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}",
        include_signed_zero_reciprocal=True,
    )


def test_live_neo4j_2026_optimizer_differential() -> None:
    _run_bolt_differential(
        "Neo4j 2026.04",
        NEO4J_2026_PORT,
        f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_2026_PORT}",
        include_signed_zero_reciprocal=True,
    )


def test_live_memgraph_optimizer_differential() -> None:
    _run_bolt_differential(
        "Memgraph",
        MEMGRAPH_PORT,
        f"bolt://{HOST}:{MEMGRAPH_PORT}",
    )


def test_live_falkordb_optimizer_differential() -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        msg = f"FalkorDB is not running on {HOST}:{FALKORDB_PORT}"
        if _live_required():
            pytest.fail(msg)
        pytest.skip(msg)

    import redis

    started = time.monotonic()
    client = redis.Redis(host=HOST, port=FALKORDB_PORT, decode_responses=True)
    client.delete(FALKOR_GRAPH)
    try:
        with Session(
            f"falkordb://{HOST}:{FALKORDB_PORT}/{FALKOR_GRAPH}", dialect="falkordb"
        ) as session:
            session.execute(
                f"CREATE (a:{LABEL} {{id: 1, name: 'Alice', age: 25, val: 10, flt: 1e16, city: 'NYC'}}), "
                f"(b:{LABEL} {{id: 2, name: 'Bob', age: 40, val: 20, flt: 2.5, city: 'LA'}}), "
                f"(c:{LABEL} {{id: 3, name: 'Carol', age: 30, val: 30, flt: 3.5, city: 'NYC'}}), "
                f"(a)-[:{REL}]->(b), (b)-[:{REL}]->(c)"
            )
            results = assert_optimizer_levels_agree(session, _cypher_extended_queries(), "falkordb")
            _assert_cypher_results(results)
    finally:
        client.delete(FALKOR_GRAPH)
        client.close()

    elapsed = time.monotonic() - started
    assert elapsed > 0.005, (
        f"FalkorDB live differential test completed suspiciously fast: {elapsed:.4f}s"
    )


def test_live_age_optimizer_differential() -> None:
    if not is_port_open(HOST, AGE_PORT):
        msg = f"Apache AGE is not running on {HOST}:{AGE_PORT}"
        if _live_required():
            pytest.fail(msg)
        pytest.skip(msg)

    import psycopg

    started = time.monotonic()
    conn = psycopg.connect(
        f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph",
        autocommit=True,
    )
    try:
        with conn.cursor() as cur:
            cur.execute('SET search_path = ag_catalog, "$user", public')
            cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (AGE_GRAPH,))
            if cur.fetchone():
                cur.execute(f"SELECT ag_catalog.drop_graph('{AGE_GRAPH}', true)")
            cur.execute(f"SELECT ag_catalog.create_graph('{AGE_GRAPH}')")
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{AGE_GRAPH}', $$ CREATE "
                f"(a:{LABEL} {{id: 1, name: 'Alice', age: 25, val: 10, flt: 1e16, city: 'NYC'}}), "
                f"(b:{LABEL} {{id: 2, name: 'Bob', age: 40, val: 20, flt: 2.5, city: 'LA'}}), "
                f"(c:{LABEL} {{id: 3, name: 'Carol', age: 30, val: 30, flt: 3.5, city: 'NYC'}}), "
                f"(a)-[:{REL}]->(b), (b)-[:{REL}]->(c) $$) AS (v ag_catalog.agtype)"
            )
        with Session(
            f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph?graph={AGE_GRAPH}",
            dialect="age",
            graph_name=AGE_GRAPH,
        ) as session:
            # AGE rejects `WITH a AS _a MATCH (_a)` and `UNWIND [a] AS _a MATCH (_a)`
            # at every optimization level (DuplicateAlias / SQLSTATE 42712) and does
            # not support Cypher 5 `CALL { ... }` subqueries.
            queries = _cypher_extended_queries(
                include_with=False, include_call=False, include_unwind=False
            )
            results = assert_optimizer_levels_agree(session, queries, "age", graph_name=AGE_GRAPH)
            _assert_cypher_results(
                results,
                expect_with=False,
                expect_call=False,
                expect_unwind=False,
                expect_nan_as_greatest=True,
            )
    finally:
        with conn.cursor() as cur:
            cur.execute('SET search_path = ag_catalog, "$user", public')
            cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (AGE_GRAPH,))
            if cur.fetchone():
                cur.execute(f"SELECT ag_catalog.drop_graph('{AGE_GRAPH}', true)")
        conn.close()

    elapsed = time.monotonic() - started
    assert elapsed > 0.005, (
        f"AGE live differential test completed suspiciously fast: {elapsed:.4f}s"
    )


def test_live_pg19_optimizer_differential() -> None:
    if not is_port_open(HOST, PG19_PORT):
        msg = f"PostgreSQL 19 SQL/PGQ is not running on {HOST}:{PG19_PORT}"
        if _live_required():
            pytest.fail(msg)
        pytest.skip(msg)

    import psycopg

    started = time.monotonic()
    conn = psycopg.connect(
        f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph",
        autocommit=True,
    )
    try:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {PG19_GRAPH}")
            cur.execute("DROP TABLE IF EXISTS zz_fix714_pg19_knows")
            cur.execute("DROP TABLE IF EXISTS zz_fix714_pg19_person")
            cur.execute(
                "CREATE TABLE zz_fix714_pg19_person (id INTEGER PRIMARY KEY, name VARCHAR, age INTEGER, val INTEGER, flt DOUBLE PRECISION, city VARCHAR)"
            )
            cur.execute(
                "CREATE TABLE zz_fix714_pg19_knows (id INTEGER PRIMARY KEY, src INTEGER, dst INTEGER)"
            )
            cur.execute(
                "INSERT INTO zz_fix714_pg19_person VALUES "
                "(1, 'Alice', 25, 10, 1e16, 'NYC'), (2, 'Bob', 40, 20, 2.5, 'LA'), (3, 'Carol', 30, 30, 3.5, 'NYC')"
            )
            cur.execute("INSERT INTO zz_fix714_pg19_knows VALUES (1, 1, 2), (2, 2, 3)")
            cur.execute(
                f"CREATE PROPERTY GRAPH {PG19_GRAPH} "
                f'VERTEX TABLES (zz_fix714_pg19_person KEY (id) LABEL "{LABEL}") '
                f"EDGE TABLES (zz_fix714_pg19_knows KEY (id) SOURCE KEY (src) REFERENCES zz_fix714_pg19_person (id) "
                f'DESTINATION KEY (dst) REFERENCES zz_fix714_pg19_person (id) LABEL "{REL}")'
            )
        with Session(
            f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph?graph={PG19_GRAPH}",
            dialect="sql_pgq",
            graph_name=PG19_GRAPH,
        ) as session:
            queries = _common_queries(include_self_loop_and_join=False)
            model_a = ZzFix714Person.alias()
            queries.extend(
                [
                    (
                        "f2_self_loop_unprojected_underscore",
                        Query.match("_a", LABEL).to(REL).node("_a").return_(lit(1).as_("ok")),
                    ),
                    (
                        "f2_self_loop_model_alias",
                        Query.match(model_a)
                        .to(ZzFix714Knows)
                        .node(model_a)
                        .return_(lit(1).as_("ok")),
                    ),
                    (
                        "f2_single_unused_underscore",
                        Query.match("_unused", LABEL)
                        .to(REL)
                        .node("b", LABEL)
                        .return_(prop("b", "id").as_("id"))
                        .order_by(prop("b", "id")),
                    ),
                ]
            )
            results = assert_optimizer_levels_agree(
                session, queries, "sql_pgq", graph_name=PG19_GRAPH
            )
            assert results["f1_case_when_true_after_predicate"] == [
                {"id": 1, "tier": "other"},
                {"id": 2, "tier": "senior"},
                {"id": 3, "tier": "other"},
            ]
            assert results["f2_self_loop_unprojected_underscore"] == []
            assert results["f2_self_loop_model_alias"] == []
            assert results["f5_div_one_preserves_type"] == [{"v": 10}]
            assert results["f5_literal_int_div"] == [{"d1": 3, "d2": 3, "d3": 5}]
            assert results["f5_reassoc_float_rounding"] == [{"f": 1e16}]
            assert results["f5_nan_comparisons"] == [
                {
                    "nan_eq": True,
                    "nan_neq": False,
                    "nan_gt": True,
                    "nan_lt": False,
                    "zero_lt_nan": True,
                }
            ]
            _assert_signed_zero_identity(results)
            _assert_signed_zero_ordered_comparisons(results)
            float_mod = (
                Query.match("p", LABEL)
                .where(prop("p", "id") == 1)
                .return_((lit(-7.0) % lit(3.0)).as_("m"))
            )
            float_mod_errors: list[str] = []
            for level in OPTIMIZATION_LEVELS:
                compiled_mod = float_mod.compile(
                    "sql_pgq", graph_name=PG19_GRAPH, optimization_level=level
                )
                assert "%" in compiled_mod.statement
                with pytest.raises(Exception) as excinfo:
                    session.execute(compiled_mod).all()
                float_mod_errors.append(str(excinfo.value))
            assert all(
                "operator does not exist" in message.lower()
                and "double precision % double precision" in message.lower()
                for message in float_mod_errors
            )
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {PG19_GRAPH}")
            cur.execute("DROP TABLE IF EXISTS zz_fix714_pg19_knows")
            cur.execute("DROP TABLE IF EXISTS zz_fix714_pg19_person")
        conn.close()

    elapsed = time.monotonic() - started
    assert elapsed > 0.005, (
        f"PG19 live differential test completed suspiciously fast: {elapsed:.4f}s"
    )


def test_live_duckpgq_optimizer_differential() -> None:
    started = time.monotonic()
    with Session("duckdb://:memory:", dialect="duck_pgq", graph_name=DUCK_GRAPH) as session:
        session.execute("LOAD duckpgq")
        session.execute(
            "CREATE TABLE zz_fix714_person (id INTEGER PRIMARY KEY, name VARCHAR, age INTEGER, val INTEGER, flt DOUBLE, city VARCHAR)"
        )
        session.execute(
            "CREATE TABLE zz_fix714_knows (id INTEGER PRIMARY KEY, src INTEGER, dst INTEGER)"
        )
        session.execute(
            "INSERT INTO zz_fix714_person VALUES "
            "(1, 'Alice', 25, 10, 1e16, 'NYC'), (2, 'Bob', 40, 20, 2.5, 'LA'), (3, 'Carol', 30, 30, 3.5, 'NYC')"
        )
        session.execute("INSERT INTO zz_fix714_knows VALUES (1, 1, 2), (2, 2, 3)")
        session.execute(
            f"CREATE PROPERTY GRAPH {DUCK_GRAPH} "
            f'VERTEX TABLES (zz_fix714_person LABEL "{LABEL}") '
            f"EDGE TABLES (zz_fix714_knows SOURCE KEY (src) REFERENCES zz_fix714_person (id) "
            f'DESTINATION KEY (dst) REFERENCES zz_fix714_person (id) LABEL "{REL}")'
        )
        try:
            queries = _common_queries(include_self_loop_and_join=False)
            model_a = ZzFix714Person.alias()
            queries.extend(
                [
                    (
                        "f2_self_loop_unprojected_underscore",
                        Query.match("_a", LABEL).to(REL).node("_a").return_(lit(1).as_("ok")),
                    ),
                    (
                        "f2_self_loop_model_alias",
                        Query.match(model_a)
                        .to(ZzFix714Knows)
                        .node(model_a)
                        .return_(lit(1).as_("ok")),
                    ),
                    (
                        "f2_single_unused_underscore",
                        Query.match("_unused", LABEL)
                        .to(REL)
                        .node("b", LABEL)
                        .return_(prop("b", "id").as_("id"))
                        .order_by(prop("b", "id")),
                    ),
                    (
                        "f5_float_mixed_division_types",
                        Query.match("p", LABEL)
                        .where(prop("p", "id") == 1)
                        .return_(
                            (lit(10) / lit(4.0)).as_("mixed_div"),
                            (lit(10.0) / lit(1)).as_("float_div"),
                            (prop("p", "flt") / 1).as_("flt_div"),
                            (lit(-0.0) * lit(9007199254740993)).as_("negzero_raw"),
                            ((lit(-0.0) * lit(9007199254740993)) + 0).as_("negzero_p0"),
                        ),
                    ),
                ]
            )
            results = assert_optimizer_levels_agree(
                session, queries, "duck_pgq", graph_name=DUCK_GRAPH
            )
            assert results["f1_case_when_true_after_predicate"] == [
                {"id": 1, "tier": "other"},
                {"id": 2, "tier": "senior"},
                {"id": 3, "tier": "other"},
            ]
            assert results["f2_self_loop_unprojected_underscore"] == []
            assert results["f2_self_loop_model_alias"] == []
            assert results["f5_div_one_preserves_type"] == [{"v": 10.0}]
            assert isinstance(results["f5_div_one_preserves_type"][0]["v"], float)
            assert results["f5_literal_int_div"] == [{"d1": 10 / 3, "d2": 3.5, "d3": 5.0}]
            assert all(isinstance(v, float) for v in results["f5_literal_int_div"][0].values())
            assert results["f5_reassoc_float_rounding"] == [{"f": 1e16}]
            assert results["f5_nan_comparisons"] == [
                {
                    "nan_eq": True,
                    "nan_neq": False,
                    "nan_gt": True,
                    "nan_lt": False,
                    "zero_lt_nan": True,
                }
            ]
            _assert_signed_zero_identity(results)
            _assert_signed_zero_ordered_comparisons(results)
            division_row = results["f5_float_mixed_division_types"][0]
            assert division_row["mixed_div"] == 2.5
            assert division_row["float_div"] == 10.0
            assert division_row["flt_div"] == 1e16
            assert all(
                isinstance(division_row[key], float)
                for key in ("mixed_div", "float_div", "flt_div")
            )
            assert math.copysign(1.0, division_row["negzero_raw"]) == -1.0
            assert math.copysign(1.0, division_row["negzero_p0"]) == 1.0
        finally:
            session.execute(f"DROP PROPERTY GRAPH IF EXISTS {DUCK_GRAPH}")
            session.execute("DROP TABLE IF EXISTS zz_fix714_knows")
            session.execute("DROP TABLE IF EXISTS zz_fix714_person")

    elapsed = time.monotonic() - started
    assert elapsed > 0.001, f"DuckPGQ differential test completed in {elapsed:.4f}s"
