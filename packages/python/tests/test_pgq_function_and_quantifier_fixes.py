"""Unit and live differential tests for SQL/PGQ function and quantifier fixes (bh-b1).

Covers:
- BH-01: 0-based ``fn.substring`` offset translation on ``sql_pgq`` and ``duckpgq``.
- BH-03: ``fn.split`` emitting ``STRING_TO_ARRAY`` on PostgreSQL vs ``STRING_SPLIT`` on DuckPGQ.
- BH-04: ``fn.to_string`` / ``to_integer`` / ``to_float`` / ``to_boolean`` SQL conversion lowering.
- BH-05: Compile-time ``UnsupportedFeature`` rejection for Cypher graph-introspection functions.
- BH-06: 2-arg ``fn.round_`` emitting ``CAST(ROUND(CAST(x AS NUMERIC), CAST(n AS INTEGER)) AS DOUBLE PRECISION)`` on PostgreSQL.
- BH-08: Compile-time ``UnsupportedFeature`` rejection for unbounded ``hops(n, None)`` and DuckPGQ zero/multi-hop quantifiers.
"""

from __future__ import annotations

import warnings
from collections.abc import Iterator
from contextlib import contextmanager
from decimal import Decimal
from typing import Any

import pytest
from conftest import get_test_host
from conftest import is_port_open as _is_port_open
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    SchemaManager,
    Session,
    VoyagerError,
    compile_query_from_spec,
    create_bridge,
    fn,
    node,
    param,
    relationship,
)

GRAPH_NAME = "zz_bh_b1_diff_graph"


@node(label="ZzBhB1Person")
class ZzBhB1Person(Node):
    """Test person vertex for SQL/PGQ differential checks."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    score: Mapped[float] = Field()
    active: Mapped[bool] = Field()
    age_str: Mapped[str] = Field()
    bool_str: Mapped[str] = Field()
    opt_text: Mapped[str | None] = Field(default=None, nullable=True)


@relationship(
    type_name="ZZ_BH_B1_KNOWS",
    source_node=ZzBhB1Person,
    target_node=ZzBhB1Person,
)
class ZzBhB1Knows(Relationship):
    """Test relationship for quantifier and introspection checks."""

    since: Mapped[int] = Field(default=2020)


# ---------------------------------------------------------------------------
# Offline compile tests (unit coverage for all 6 items)
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
def test_bh01_substring_zero_based_across_forms(dialect: str) -> None:
    p = ZzBhB1Person.alias("p")
    query = Query.match(p).return_(
        lit3=fn.substring(p.name, 0, 3),
        lit2=fn.substring(p.name, 1),
        param2=fn.substring(p.name, param("start"), param("len")),
        expr=fn.substring(p.name, p.age - 24, 2),
    )
    compiled = query.compile(dialect, graph_name=GRAPH_NAME)
    assert (
        'SUBSTRING("p"."name", CAST(($__v0) + 1 AS INTEGER), CAST($__v1 AS INTEGER))'
        in compiled.statement
    )
    assert 'SUBSTRING("p"."name", CAST(($__v2) + 1 AS INTEGER))' in compiled.statement
    assert (
        'SUBSTRING("p"."name", CAST(($start) + 1 AS INTEGER), CAST($len AS INTEGER))'
        in compiled.statement
    )
    assert (
        'SUBSTRING("p"."name", CAST(("p"."age" - $__v3) + 1 AS INTEGER), CAST($__v4 AS INTEGER))'
        in compiled.statement
    )
    assert compiled.parameters == {"__v0": 0, "__v1": 3, "__v2": 1, "__v3": 24, "__v4": 2}


def test_bh03_split_postgres_vs_duckpgq() -> None:
    p = ZzBhB1Person.alias("p")
    query = Query.match(p).return_(parts=fn.split(p.name, "i"))

    pg = query.compile("sql_pgq", graph_name=GRAPH_NAME)
    assert 'STRING_TO_ARRAY("p"."name", $__v0) AS "parts"' in pg.statement

    duck = query.compile("duckpgq", graph_name=GRAPH_NAME)
    assert 'STRING_SPLIT("p"."name", $__v0) AS "parts"' in duck.statement


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
def test_bh04_type_casts_emit_valid_sql_casts(dialect: str) -> None:
    p = ZzBhB1Person.alias("p")
    query = Query.match(p).return_(
        as_str=fn.to_string(p.age),
        as_int=fn.to_integer(p.age_str),
        as_flt=fn.to_float(p.age),
        as_bool=fn.to_boolean(p.bool_str),
    )
    compiled = query.compile(dialect, graph_name=GRAPH_NAME)
    assert 'CAST("p"."age" AS TEXT) AS "as_str"' in compiled.statement
    if dialect == "sql_pgq":
        assert "TRUNC" in compiled.statement
        assert "CASE WHEN" in compiled.statement
        assert "pg_typeof(" in compiled.statement
        assert "'boolean'::regtype" in compiled.statement
        assert "[eE][+-]?[0-9]+)?$" in compiled.statement
        assert "pg_input_is_valid(" in compiled.statement
        assert "9223372036854775808::numeric" in compiled.statement
        assert "CAST(9223372036854775807 AS BIGINT)" in compiled.statement
        assert 'AS "as_int"' in compiled.statement
        assert 'AS "as_flt"' in compiled.statement
    else:
        assert "WHEN typeof(v) = 'VARCHAR' OR typeof(v) LIKE 'DECIMAL%'" in compiled.statement
        assert (
            "FROM (SELECT v, CAST(v AS VARCHAR) AS t, TRY_CAST(t AS DECIMAL(38,19)) AS d, TRY_CAST(v AS DOUBLE) AS dv, "
            in compiled.statement
        )
        assert "CAST(9223372036854775807 AS BIGINT)" in compiled.statement
        assert "NOT BETWEEN -2147483647 AND 2147483648" in compiled.statement
        assert 'WHEN typeof(("p"."age")) = \'VARCHAR\'' in compiled.statement
        assert 'TRY_CAST(("p"."age") AS DOUBLE)' in compiled.statement
    assert 'CAST("p"."bool_str" AS BOOLEAN) AS "as_bool"' in compiled.statement


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
@pytest.mark.parametrize(
    "builder_fn",
    [
        lambda p, _k, _p2: Query.match(p).return_(v=fn.labels(p)),
        lambda p, k, p2: Query.match(p).to(k).node(p2).return_(v=fn.type_(k)),
        lambda p, _k, _p2: Query.match(p).return_(v=fn.keys(p)),
        lambda p, _k, _p2: Query.match(p).return_(v=fn.properties(p)),
        lambda p, _k, _p2: Query.match(p).return_(v=fn.element_id(p)),
        lambda p, _k, _p2: Query.match(p).return_(v=fn.nodes(p)),
        lambda p, _k, _p2: Query.match(p).return_(v=fn.relationships(p)),
        lambda p, k, p2: Query.match(p).to(k).node(p2).return_(v=fn.start_node(k)),
        lambda p, k, p2: Query.match(p).to(k).node(p2).return_(v=fn.end_node(k)),
    ],
    ids=[
        "labels",
        "type",
        "keys",
        "properties",
        "elementId",
        "nodes",
        "relationships",
        "startNode",
        "endNode",
    ],
)
def test_bh05_graph_introspection_functions_rejected(dialect: str, builder_fn: Any) -> None:
    p = ZzBhB1Person.alias("p")
    p2 = ZzBhB1Person.alias("p2")
    k = ZzBhB1Knows.alias("k")
    query = builder_fn(p, k, p2)

    with pytest.raises(ValueError, match="Graph introspection function"):
        query.compile(dialect, graph_name=GRAPH_NAME)


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
def test_bh05_id_function_rejected_via_spec(dialect: str) -> None:
    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[("node", "p", ["ZzBhB1Person"], None)]]}],
        "projections": [("expr", ("fn", "id", [("ident", "p")]), "v")],
    }
    with pytest.raises(VoyagerError, match="Graph introspection function") as exc_info:
        compile_query_from_spec(spec, dialect, graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_bh06_two_arg_round_postgres_vs_duckpgq() -> None:
    p = ZzBhB1Person.alias("p")
    query = Query.match(p).return_(r2=fn.round_(p.score, 1), r1=fn.round_(p.score))

    pg = query.compile("sql_pgq", graph_name=GRAPH_NAME)
    assert (
        'CAST(ROUND(CAST("p"."score" AS NUMERIC), CAST($__v0 AS INTEGER)) AS DOUBLE PRECISION) AS "r2"'
        in pg.statement
    )
    assert 'CAST(ROUND(CAST("p"."score" AS NUMERIC)) AS DOUBLE PRECISION) AS "r1"' in pg.statement

    duck = query.compile("duckpgq", graph_name=GRAPH_NAME)
    assert 'ROUND("p"."score", $__v0) AS "r2"' in duck.statement
    assert 'ROUND("p"."score") AS "r1"' in duck.statement


@pytest.mark.parametrize("dialect", ["sql_pgq", "duckpgq"])
@pytest.mark.parametrize("min_hops", [0, 1, 2])
def test_bh08_unbounded_hops_rejected(dialect: str, min_hops: int) -> None:
    p1 = ZzBhB1Person.alias("p1")
    p2 = ZzBhB1Person.alias("p2")
    k = ZzBhB1Knows.alias("k")
    query = Query.match(p1).to(k).hops(min_hops, None).node(p2).return_(a=p1.name, b=p2.name)

    with pytest.raises(ValueError, match="quantifier"):
        query.compile(dialect, graph_name=GRAPH_NAME)


def test_duckpgq_rejects_zero_and_multi_hop_quantifiers() -> None:
    p1 = ZzBhB1Person.alias("p1")
    p2 = ZzBhB1Person.alias("p2")
    k = ZzBhB1Knows.alias("k")

    for min_hops, max_hops, expected in (
        (0, 1, "Zero-hop variable-length path quantifier"),
        (1, 3, "Multi-hop variable-length path quantifier"),
        (2, 2, "Multi-hop variable-length path quantifier"),
    ):
        query = Query.match(p1).to(k).hops(min_hops, max_hops).node(p2).return_(a=p1.name)
        with warnings.catch_warnings(record=True) as recorded:
            warnings.simplefilter("always")
            with pytest.raises(VoyagerError, match=expected) as exc_info:
                query.compile("duckpgq", graph_name=GRAPH_NAME)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert not recorded

    single_hop = Query.match(p1).to(k).hops(1, 1).node(p2).return_(a=p1.name)
    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always")
        compiled = single_hop.compile("duckpgq", graph_name=GRAPH_NAME)
    assert not recorded
    assert "]->{1,1} " in compiled.statement


def test_duckpgq_quantifier_rejection_through_spec() -> None:
    p1 = ZzBhB1Person.alias("p1")
    p2 = ZzBhB1Person.alias("p2")
    p3 = ZzBhB1Person.alias("p3")
    k = ZzBhB1Knows.alias("k")

    bounded = Query.match(p1).to(k).hops(1, 3).node(p2).return_(a=p1.name)
    spec = bounded.to_spec_dict()
    with pytest.raises(VoyagerError, match="Multi-hop variable-length path quantifier") as exc_info:
        compile_query_from_spec(spec, "duckpgq", graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    unbounded = Query.match(p1).to(k).hops(1, "unbounded").node(p2).return_(a=p1.name)
    with pytest.raises(VoyagerError, match="Unbounded") as exc_info:
        unbounded.compile("duckpgq", graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    unbounded_spec = unbounded.to_spec_dict()
    with pytest.raises(VoyagerError, match="Unbounded") as exc_info:
        compile_query_from_spec(unbounded_spec, "duckpgq", graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    optional = Query.match(p1).optional_match(p3).to(k).hops(1, 3).node(p2).return_(a=p1.name)
    with pytest.raises(VoyagerError, match="OPTIONAL MATCH") as exc_info:
        optional.compile("duckpgq", graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    optional_spec = optional.to_spec_dict()
    with pytest.raises(VoyagerError, match="OPTIONAL MATCH") as exc_info:
        compile_query_from_spec(optional_spec, "duckpgq", graph_name=GRAPH_NAME)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


# ---------------------------------------------------------------------------
# Live differential tests: PG19 & DuckDB/DuckPGQ vs Neo4j
# ---------------------------------------------------------------------------


def _duckpgq_available() -> bool:
    """Checks whether DuckPGQ is installed locally without downloading it."""
    try:
        import duckdb
    except ImportError:
        return False

    con = duckdb.connect(
        ":memory:",
        config={
            "autoinstall_known_extensions": "false",
            "autoload_known_extensions": "false",
        },
    )
    try:
        con.execute("LOAD duckpgq;")
        return True
    except Exception:
        return False
    finally:
        con.close()


def _differential_queries() -> list[tuple[str, Query, dict[str, Any]]]:
    p = ZzBhB1Person.alias("p")
    return [
        (
            "substring_lit3",
            Query.match(p).where(p.id == 1).return_(v=fn.substring(p.name, 0, 3)),
            {},
        ),
        (
            "substring_lit2",
            Query.match(p).where(p.id == 1).return_(v=fn.substring(p.name, 1)),
            {},
        ),
        (
            "substring_param",
            Query.match(p)
            .where(p.id == 1)
            .return_(v=fn.substring(p.name, param("start"), param("len"))),
            {"start": 1, "len": 3},
        ),
        (
            "substring_param_2arg",
            Query.match(p).where(p.id == 1).return_(v=fn.substring(p.name, param("start"))),
            {"start": 2},
        ),
        (
            "substring_expr",
            Query.match(p).where(p.id == 1).return_(v=fn.substring(p.name, p.age - 24, 2)),
            {},
        ),
        (
            "substring_null_input",
            Query.match(p).where(p.id == 2).return_(v=fn.substring(p.opt_text, 0, 2)),
            {},
        ),
        (
            "split",
            Query.match(p).where(p.id == 1).return_(v=fn.split(p.name, "i")),
            {},
        ),
        (
            "to_string_int",
            Query.match(p).where(p.id == 1).return_(v=fn.to_string(p.age)),
            {},
        ),
        (
            "to_string_bool",
            Query.match(p).where(p.id == 1).return_(v=fn.to_string(p.active)),
            {},
        ),
        (
            "to_integer",
            Query.match(p).where(p.id == 1).return_(v=fn.to_integer(p.age_str)),
            {},
        ),
        (
            "to_float",
            Query.match(p).where(p.id == 1).return_(v=fn.to_float(p.age)),
            {},
        ),
        (
            "to_boolean",
            Query.match(p).where(p.id == 1).return_(v=fn.to_boolean(p.bool_str)),
            {},
        ),
        (
            "to_integer_null",
            Query.match(p).where(p.id == 2).return_(v=fn.to_integer(p.opt_text)),
            {},
        ),
        (
            "round_2arg",
            Query.match(p).where(p.id == 1).return_(v=fn.round_(p.score, 1)),
            {},
        ),
    ]


def _normalize_value(value: Any) -> Any:
    if isinstance(value, Decimal):
        return float(value)
    return value


@contextmanager
def _neo4j_seed(host: str) -> Iterator[Any]:
    neo4j = pytest.importorskip("neo4j")
    driver = neo4j.GraphDatabase.driver(f"bolt://{host}:7687", auth=("neo4j", "voyagerpass123"))
    try:
        with driver.session() as s:
            s.run("MATCH (n:ZzBhB1Person) DETACH DELETE n")
            s.run(
                "CREATE (a:ZzBhB1Person {id: 1, name: 'Alice', age: 25, score: 90.55, "
                "active: true, age_str: '42', bool_str: 'true', opt_text: 'hi'})"
                "-[:ZZ_BH_B1_KNOWS {since: 2020}]->"
                "(b:ZzBhB1Person {id: 2, name: 'Bob', age: 30, score: 80.14, "
                "active: false, age_str: '99', bool_str: 'false', opt_text: null})"
            )
        yield driver
    finally:
        with driver.session() as s:
            s.run("MATCH (n:ZzBhB1Person) DETACH DELETE n")
        driver.close()


def _neo4j_expected(driver: Any) -> dict[str, Any]:
    out: dict[str, Any] = {}
    with driver.session() as s:
        for name, query, params in _differential_queries():
            compiled = query.compile("cypher")
            merged = {**compiled.parameters, **params}
            rows = [dict(r) for r in s.run(compiled.statement, merged)]
            assert len(rows) == 1, f"Expected 1 Neo4j row for {name}, got {rows}"
            out[name] = rows[0]["v"]
    return out


@pytest.mark.live
def test_live_pg19_vs_neo4j_sql_pgq_functions() -> None:
    """Executes all fixed SQL/PGQ scalar functions on PG19 and compares against Neo4j."""
    psycopg = pytest.importorskip("psycopg")
    host = get_test_host()
    if not _is_port_open(host, 5456):
        pytest.skip(f"PostgreSQL 19 not available on {host}:5456")
    if not _is_port_open(host, 7687):
        pytest.skip(f"Neo4j not available on {host}:7687")

    pg_uri = f"postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph"
    conn_str = (
        f"host={host} port=5456 user=postgres password=voyagerpass123 "
        "dbname=voyager_graph connect_timeout=5"
    )

    with _neo4j_seed(host) as driver:
        expected = _neo4j_expected(driver)

    with psycopg.connect(conn_str, autocommit=True) as conn:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {GRAPH_NAME} CASCADE;")
            cur.execute("DROP TABLE IF EXISTS zz_bh_b1_knows CASCADE;")
            cur.execute("DROP TABLE IF EXISTS zzbhb1person CASCADE;")
        try:
            bridge = create_bridge(pg_uri)
            try:
                for ddl in SchemaManager.generate_table_ddl(
                    ZzBhB1Person, ZzBhB1Knows, dialect="postgres"
                ):
                    bridge.execute(ddl)
                bridge.execute(
                    "INSERT INTO zzbhb1person (id, name, age, score, active, age_str, bool_str, opt_text) "
                    "VALUES (1, 'Alice', 25, 90.55, true, '42', 'true', 'hi'), "
                    "(2, 'Bob', 30, 80.14, false, '99', 'false', NULL)"
                )
                bridge.execute(
                    "INSERT INTO zz_bh_b1_knows (src_id, dst_id, since) VALUES (1, 2, 2020)"
                )
                bridge_session = Session(bridge=bridge, dialect="sql_pgq", graph_name=GRAPH_NAME)
                SchemaManager.create_property_graph(
                    bridge_session, GRAPH_NAME, ZzBhB1Person, ZzBhB1Knows, dialect="postgres"
                )
                native_session = Session(
                    pg_uri, dialect="sql_pgq", graph_name=GRAPH_NAME, backend="native"
                )
                try:
                    for name, query, params in _differential_queries():
                        compiled = query.compile("sql_pgq", graph_name=GRAPH_NAME)
                        merged = {**compiled.parameters, **params}

                        bridge_rows = bridge_session.execute(compiled.statement, merged).all()
                        native_rows = native_session.execute(compiled.statement, merged).all()
                        assert len(bridge_rows) == 1, f"PG19 bridge {name}: {bridge_rows}"
                        assert len(native_rows) == 1, f"PG19 native {name}: {native_rows}"

                        actual_bridge = _normalize_value(bridge_rows[0]["v"])
                        actual_native = _normalize_value(native_rows[0]["v"])
                        if isinstance(expected[name], float):
                            assert actual_bridge == pytest.approx(expected[name]), name
                            assert actual_native == pytest.approx(expected[name]), name
                        else:
                            assert actual_bridge == expected[name], f"PG19 bridge {name}"
                            assert actual_native == expected[name], f"PG19 native {name}"
                finally:
                    native_session.close()
                    bridge_session.close()
            finally:
                bridge.close()
        finally:
            with conn.cursor() as cur:
                cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {GRAPH_NAME} CASCADE;")
                cur.execute("DROP TABLE IF EXISTS zz_bh_b1_knows CASCADE;")
                cur.execute("DROP TABLE IF EXISTS zzbhb1person CASCADE;")


@pytest.mark.live
@pytest.mark.skipif(
    not _duckpgq_available(),
    reason="duckpgq extension is not installed locally; run INSTALL duckpgq FROM community;",
)
def test_live_duckpgq_vs_neo4j_sql_pgq_functions() -> None:
    """Executes all fixed DuckPGQ scalar functions and compares against Neo4j."""
    duckdb = pytest.importorskip("duckdb")
    host = get_test_host()
    if not _is_port_open(host, 7687):
        pytest.skip(f"Neo4j not available on {host}:7687")

    with _neo4j_seed(host) as driver:
        expected = _neo4j_expected(driver)

    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        for ddl in SchemaManager.generate_table_ddl(ZzBhB1Person, ZzBhB1Knows, dialect="duckdb"):
            session.execute(ddl)
        session.execute(
            "INSERT INTO zzbhb1person (id, name, age, score, active, age_str, bool_str, opt_text) "
            "VALUES (1, 'Alice', 25, 90.55, true, '42', 'true', 'hi'), "
            "(2, 'Bob', 30, 80.14, false, '99', 'false', NULL)"
        )
        session.execute("INSERT INTO zz_bh_b1_knows (src_id, dst_id, since) VALUES (1, 2, 2020)")
        SchemaManager.create_property_graph(session, GRAPH_NAME, ZzBhB1Person, ZzBhB1Knows)

        for name, query, params in _differential_queries():
            compiled = query.compile("duckpgq", graph_name=GRAPH_NAME)
            merged = {**compiled.parameters, **params}
            rows = session.execute(compiled.statement, merged).all()
            assert len(rows) == 1, f"DuckPGQ {name}: {rows}"
            actual = _normalize_value(rows[0]["v"])
            if name == "round_2arg":
                # DuckDB rounds DOUBLE 90.55 half-to-even (IEEE 754: 90.55 -> 90.5);
                # Neo4j rounds half-away-from-zero (90.6). BH-06 keeps DuckDB unchanged.
                assert actual == pytest.approx(90.5)
            elif isinstance(expected[name], float):
                assert actual == pytest.approx(expected[name]), name
            else:
                assert actual == expected[name], f"DuckPGQ {name}"
    finally:
        session.close()
