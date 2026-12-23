"""Live parity tests for SQL/PGQ and DuckPGQ result fixes.

Builds every query with the fluent/OGM API and compares Voyager's compiled output
against Neo4j 5.26, PostgreSQL 19 SQL/PGQ and embedded DuckDB/DuckPGQ.
"""

from __future__ import annotations

import math
import socket
from collections.abc import Iterator
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    Session,
    VoyagerError,
    fn,
    lit,
    node,
    param,
    prop,
    relationship,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
PG19_PORT = 5456
NEO4J_PORT = 7687
PG19_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"
GRAPH = "zz_fix715_graph"
DEC_GRAPH = "zz_fix715_dec_graph"


@node(label="ZzFix715Person")
class ZzFix715Person(Node):
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int | None] = Field(default=None, nullable=True)
    age_str: Mapped[str] = Field()
    score: Mapped[float] = Field()
    tags: Mapped[list[str]] = Field(default_factory=list)


@relationship(type_name="ZZ_FIX715_KO", source_node=ZzFix715Person, target_node=ZzFix715Person)
class ZzFix715Ko(Relationship):
    pass


def _open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


@pytest.fixture
def neo4j_driver() -> Iterator[Any]:
    if not _open(NEO4J_PORT):
        pytest.skip(f"Neo4j 5.26 not reachable on {HOST}:{NEO4J_PORT}")
    from neo4j import GraphDatabase

    driver = GraphDatabase.driver(f"bolt://{HOST}:{NEO4J_PORT}", auth=("neo4j", "voyagerpass123"))
    try:
        with driver.session() as s:
            s.run("MATCH (n:ZzFix715Person) DETACH DELETE n")
            s.run(
                """
                CREATE (a:ZzFix715Person {id: 1, name: 'Alice', age: 10, age_str: '3.7',
                        score: 1.56, tags: ['a', 'b'],
                        big_double: 9223372036854774784.0, dec_val: 1.9999999999})
                CREATE (b:ZzFix715Person {id: 2, name: 'Bob', age: null, age_str: 'abc',
                        score: 2.5, tags: [],
                        big_double: 9223372036854775808.0, dec_val: -1.9999999999})
                CREATE (c:ZzFix715Person {id: 3, name: 'Carol', age: 30, age_str: '42',
                        score: 3.5, tags: ['x'],
                        big_double: 123.0, dec_val: 0.9999999999})
                CREATE (a)-[:ZZ_FIX715_KO]->(b)
                CREATE (a)-[:ZZ_FIX715_KO]->(c)
                CREATE (b)-[:ZZ_FIX715_KO]->(c)
                """
            )
            s.run(
                """
                CREATE (:ZzFix715Dec {id: 1, dv: 1.9999999999})
                CREATE (:ZzFix715Dec {id: 2, dv: 9223372036854775808.0})
                CREATE (:ZzFix715Dec {id: 3, dv: -9223372036854775809.0})
                CREATE (:ZzFix715Dec {id: 4, dv: 9223372036854775807.9})
                CREATE (:ZzFix715Dec {id: 5, dv: -9223372036854775808.4})
                """
            )
        yield driver
    finally:
        with driver.session() as s:
            s.run("MATCH (n:ZzFix715Person) DETACH DELETE n")
            s.run("MATCH (n:ZzFix715Dec) DETACH DELETE n")
        driver.close()


@pytest.fixture
def pg19_session() -> Iterator[Session]:
    if not _open(PG19_PORT):
        pytest.skip(f"PostgreSQL 19 not reachable on {HOST}:{PG19_PORT}")
    import psycopg

    conn = psycopg.connect(PG19_URI, autocommit=True)
    cur = conn.cursor()
    cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {GRAPH} CASCADE")
    cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {DEC_GRAPH} CASCADE")
    cur.execute("DROP TABLE IF EXISTS zz_fix715_link CASCADE")
    cur.execute("DROP TABLE IF EXISTS zz_fix715_person CASCADE")
    cur.execute("DROP TABLE IF EXISTS zz_fix715_dec CASCADE")
    cur.execute(
        """
        CREATE TABLE zz_fix715_person (
            id BIGINT PRIMARY KEY, name TEXT, age BIGINT, age_str TEXT,
            score DOUBLE PRECISION, tags TEXT[],
            big_double DOUBLE PRECISION, dec_val NUMERIC(38,10)
        );
        CREATE TABLE zz_fix715_link (
            src BIGINT REFERENCES zz_fix715_person(id),
            dst BIGINT REFERENCES zz_fix715_person(id),
            PRIMARY KEY (src, dst)
        );
        INSERT INTO zz_fix715_person VALUES
            (1, 'Alice', 10, '3.7', 1.56, ARRAY['a', 'b'],
             CAST('9223372036854774784' AS DOUBLE PRECISION), 1.9999999999),
            (2, 'Bob', NULL, 'abc', 2.5, ARRAY[]::TEXT[],
             CAST('9223372036854775808' AS DOUBLE PRECISION), -1.9999999999),
            (3, 'Carol', 30, '42', 3.5, ARRAY['x'], 123.0, 0.9999999999);
        INSERT INTO zz_fix715_link VALUES (1, 2), (1, 3), (2, 3);
        CREATE TABLE zz_fix715_dec (id BIGINT PRIMARY KEY, dv NUMERIC(38,10));
        INSERT INTO zz_fix715_dec VALUES
            (1, 1.9999999999), (2, 9223372036854775808.0),
            (3, -9223372036854775809.0), (4, 9223372036854775807.9),
            (5, -9223372036854775808.4);
        """
    )
    cur.execute(
        f"""
        CREATE PROPERTY GRAPH {DEC_GRAPH}
            VERTEX TABLES (zz_fix715_dec LABEL "ZzFix715Dec")
        """
    )
    cur.execute(
        f"""
        CREATE PROPERTY GRAPH {GRAPH}
            VERTEX TABLES (zz_fix715_person LABEL "ZzFix715Person")
            EDGE TABLES (
                zz_fix715_link
                SOURCE KEY (src) REFERENCES zz_fix715_person (id)
                DESTINATION KEY (dst) REFERENCES zz_fix715_person (id)
                LABEL "ZZ_FIX715_KO"
            )
        """
    )
    session = Session(PG19_URI, dialect="sql_pgq", backend="native", graph_name=GRAPH, pool_size=1)
    try:
        yield session
    finally:
        session.close()
        cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {GRAPH} CASCADE")
        cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {DEC_GRAPH} CASCADE")
        cur.execute("DROP TABLE IF EXISTS zz_fix715_link CASCADE")
        cur.execute("DROP TABLE IF EXISTS zz_fix715_person CASCADE")
        cur.execute("DROP TABLE IF EXISTS zz_fix715_dec CASCADE")
        conn.close()


@pytest.fixture
def duck_session() -> Iterator[Session]:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq")
    except Exception as exc:
        con.close()
        pytest.skip(f"DuckPGQ extension is not installed: {exc}")
    con.execute("SET active_grammar_extensions = ['duckpgq']")
    con.execute(
        """
        CREATE TABLE zz_fix715_person (
            id BIGINT PRIMARY KEY, name VARCHAR, age BIGINT, age_str VARCHAR,
            score DOUBLE PRECISION, tags VARCHAR[],
            big_double DOUBLE, dec_val DECIMAL(38,10)
        );
        CREATE TABLE zz_fix715_link (src BIGINT, dst BIGINT, PRIMARY KEY (src, dst));
        INSERT INTO zz_fix715_person VALUES
            (1, 'Alice', 10, '3.7', 1.56, ['a', 'b'],
             CAST('9223372036854774784' AS DOUBLE), 1.9999999999),
            (2, 'Bob', NULL, 'abc', 2.5, [],
             CAST('9223372036854775808' AS DOUBLE), -1.9999999999),
            (3, 'Carol', 30, '42', 3.5, ['x'], 123.0, 0.9999999999);
        INSERT INTO zz_fix715_link VALUES (1, 2), (1, 3), (2, 3);
        CREATE TABLE zz_fix715_dec (id BIGINT PRIMARY KEY, dv DECIMAL(38,10));
        INSERT INTO zz_fix715_dec VALUES
            (1, 1.9999999999), (2, 9223372036854775808.0),
            (3, -9223372036854775809.0), (4, 9223372036854775807.9),
            (5, -9223372036854775808.4);
        CREATE PROPERTY GRAPH zz_fix715_graph
            VERTEX TABLES (zz_fix715_person LABEL "ZzFix715Person")
            EDGE TABLES (
                zz_fix715_link
                SOURCE KEY (src) REFERENCES zz_fix715_person (id)
                DESTINATION KEY (dst) REFERENCES zz_fix715_person (id)
                LABEL "ZZ_FIX715_KO"
            );
        CREATE PROPERTY GRAPH zz_fix715_dec_graph
            VERTEX TABLES (zz_fix715_dec LABEL "ZzFix715Dec")
        """
    )
    session = Session(bridge=con, dialect="duck_pgq", graph_name=GRAPH)
    try:
        yield session
    finally:
        session.close()
        con.close()


def _rows(session: Session, query: Query, dialect: str, params: dict[str, Any] | None = None):
    compiled = query.compile(dialect, graph_name=GRAPH)
    merged = {**compiled.parameters, **(params or {})}
    return [dict(row) for row in session.execute(compiled.statement, merged).all()]


def _neo_rows(driver: Any, query: Query, params: dict[str, Any] | None = None):
    compiled = query.compile("cypher")
    merged = {**compiled.parameters, **(params or {})}
    with driver.session() as s:
        return [dict(row) for row in s.run(compiled.statement, merged)]


def _norm(value: Any) -> Any:
    if isinstance(value, float) and math.isnan(value):
        return "NaN"
    return value


def _normalise_rows(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [{k: _norm(v) for k, v in row.items()} for row in rows]


def test_live_sql_pgq_membership_null(neo4j_driver: Any, duck_session: Session) -> None:
    a = ZzFix715Person.alias("p")
    queries = [
        Query.match(a).where(prop("p", "id").not_in(lit(None))).return_(prop("p", "id").as_("id")),
        Query.match(a)
        .where(prop("p", "id").not_in(param("xs")))
        .return_(prop("p", "id").as_("id")),
    ]
    for query, params in zip(queries, [{}, {"xs": None}], strict=True):
        expected = _neo_rows(neo4j_driver, query, params)
        actual = _rows(duck_session, query, "duck_pgq", params)
        assert actual == expected == [], (actual, expected)

    q_return = (
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(
            prop("p", "id").in_(lit(None)).as_("i"),
            prop("p", "id").not_in(lit(None)).as_("ni"),
        )
    )
    expected = _neo_rows(neo4j_driver, q_return)
    assert _rows(duck_session, q_return, "duck_pgq") == expected == [{"i": None, "ni": None}]


def test_live_sql_pgq_numeric_conversions(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    a = ZzFix715Person.alias("p")
    cases = [
        ("to_int_3.7", fn.to_integer(lit(3.7))),
        ("to_int_-3.7", fn.to_integer(lit(-3.7))),
        ("to_int_str_3.7", fn.to_integer(lit("3.7"))),
        ("to_int_str_abc", fn.to_integer(lit("abc"))),
        ("to_int_str_whitespace", fn.to_integer(lit(" 12 "))),
        ("to_int_str_1e3", fn.to_integer(lit("1e3"))),
        ("to_int_1e-5", fn.to_integer(lit(1e-5))),
        ("to_int_1e16", fn.to_integer(lit(1e16))),
        ("to_int_i64max", fn.to_integer(lit(9223372036854775807))),
        ("to_int_double_near_max", fn.to_integer(lit(9223372036854774784.0))),
        ("to_int_double_2p63", fn.to_integer(lit(9223372036854775808.0))),
        (
            "to_int_str_neg_below_min_fraction",
            fn.to_integer(lit("-9223372036854775807.9")),
        ),
        ("to_int_2p53p1", fn.to_integer(lit(9007199254740993))),
        ("to_int_1e19", fn.to_integer(lit(1e19))),
        ("to_int_neg_1e19", fn.to_integer(lit(-1e19))),
        ("to_int_true", fn.to_integer(lit(True))),
        ("to_int_false", fn.to_integer(lit(False))),
        ("to_int_nan", fn.to_integer(lit(float("nan")))),
        ("to_float_str_abc", fn.to_float(lit("abc"))),
        ("to_float_str_3.7", fn.to_float(lit("3.7"))),
        ("to_float_str_whitespace", fn.to_float(lit(" 12 "))),
        ("to_float_str_nan", fn.to_float(lit("NaN"))),
        ("to_float_str_inf", fn.to_float(lit("Infinity"))),
        ("to_float_str_neg_inf", fn.to_float(lit("-Infinity"))),
        ("to_float_str_lower_inf", fn.to_float(lit("inf"))),
        ("to_float_str_1e400", fn.to_float(lit("1e400"))),
        ("to_float_str_neg_1e400", fn.to_float(lit("-1e400"))),
        ("to_float_str_1e-400", fn.to_float(lit("1e-400"))),
        (
            "to_float_str_huge_exp",
            fn.to_float(lit("1e400000000000000000")),
        ),
        ("to_float_1e19", fn.to_float(lit(1e19))),
        (
            "to_float_all_ascii_whitespace",
            fn.to_float(lit(" \t\n\r\f\v12\v\f\r\n\t ")),
        ),
    ]
    for label, expr in cases:
        query = Query.match(a).where(prop("p", "id") == 1).return_(expr.as_("v"))
        expected = _normalise_rows(_neo_rows(neo4j_driver, query))
        actual_pg = _normalise_rows(_rows(pg19_session, query, "sql_pgq"))
        actual_duck = _normalise_rows(_rows(duck_session, query, "duck_pgq"))
        assert actual_pg == expected, label
        assert actual_duck == expected, label

    param_int_query = (
        Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(param("v")))
    )
    for value in [
        "true",
        "false",
        True,
        False,
        3.7,
        -3.7,
        "3.7",
        " 12 ",
        "1e3",
        "1e-400",
        ".5",
        "1.",
        "1e400000000000000000",
        "1e-2147483648",
        9007199254740993,
        9223372036854774784.0,
        9223372036854775808.0,
        1e19,
        float("nan"),
    ]:
        expected = _normalise_rows(_neo_rows(neo4j_driver, param_int_query, {"v": value}))
        actual_pg = _normalise_rows(_rows(pg19_session, param_int_query, "sql_pgq", {"v": value}))
        actual_duck = _normalise_rows(
            _rows(duck_session, param_int_query, "duck_pgq", {"v": value})
        )
        assert actual_pg == expected, (value, actual_pg, expected)
        assert actual_duck == expected, (value, actual_duck, expected)

    param_float_query = (
        Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_float(param("v")))
    )
    for value in [
        " 12 ",
        " \t\n\r\f\v12\v\f\r\n\t ",
        "3.7",
        "NaN",
        "Infinity",
        "-Infinity",
        "inf",
        "nan",
        "1e400",
        "-1e400",
        "1e-400",
        "-1e-400",
        "1e400000000000000000",
        "1e-400000000000000000",
        "-0",
        "-0.0",
        "-0.000",
        "-0e5",
        3.7,
        1e19,
    ]:
        expected = _normalise_rows(_neo_rows(neo4j_driver, param_float_query, {"v": value}))
        actual_pg = _normalise_rows(_rows(pg19_session, param_float_query, "sql_pgq", {"v": value}))
        actual_duck = _normalise_rows(
            _rows(duck_session, param_float_query, "duck_pgq", {"v": value})
        )
        assert actual_pg == expected, (value, actual_pg, expected)
        assert actual_duck == expected, (value, actual_duck, expected)
        if value in ("-0", "-0.0", "-0.000", "-0e5", "-1e-400"):
            assert math.copysign(1.0, actual_pg[0]["v"]) == -1.0, (value, actual_pg)
            assert math.copysign(1.0, actual_duck[0]["v"]) == -1.0, (value, actual_duck)

    bool_float_query = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_float(param("v")))
    assert _rows(pg19_session, bool_float_query, "sql_pgq", {"v": True}) == [{"v": None}]
    assert _rows(duck_session, bool_float_query, "duck_pgq", {"v": True}) == [{"v": None}]

    prop_query = (
        Query.match(a)
        .return_(
            id=prop("p", "id"),
            int_str=fn.to_integer(prop("p", "age_str")),
            float_str=fn.to_float(prop("p", "age_str")),
            int_age=fn.to_integer(prop("p", "age")),
            big_double=fn.to_integer(prop("p", "big_double")),
        )
        .order_by(prop("p", "id"))
    )
    expected = _normalise_rows(_neo_rows(neo4j_driver, prop_query))
    assert _normalise_rows(_rows(pg19_session, prop_query, "sql_pgq")) == expected
    assert _normalise_rows(_rows(duck_session, prop_query, "duck_pgq")) == expected

    bool_expr_queries = [
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(
            eq_literal=fn.to_integer(prop("p", "id") == lit(1)),
            eq_param=fn.to_integer(prop("p", "id") == param("b")),
        ),
    ]
    for query in bool_expr_queries:
        expected = _neo_rows(neo4j_driver, query, {"b": 1})
        assert _rows(pg19_session, query, "sql_pgq", {"b": 1}) == expected
        assert _rows(duck_session, query, "duck_pgq", {"b": 1}) == expected


def test_live_sql_pgq_to_integer_string_boundaries_and_overflow(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    import duckdb
    from neo4j.exceptions import Neo4jError

    a = ZzFix715Person.alias("p")
    param_query = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(param("v")))
    for value in [
        "9223372036854775807",
        "9223372036854775807.0",
        "-9223372036854775808.0",
        "-9223372036854775807.9",
        "9.223372036854775e18",
        "1e-400",
        ".5",
        "1.",
        "+12",
        "00",
        "-0",
        " 12 ",
        "true",
        "abc",
        "1e400000000000000000",
        "1e-2147483648",
    ]:
        for query, params in [
            (
                Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(lit(value))),
                None,
            ),
            (param_query, {"v": value}),
        ]:
            expected = _normalise_rows(_neo_rows(neo4j_driver, query, params))
            assert _normalise_rows(_rows(pg19_session, query, "sql_pgq", params)) == expected, (
                value,
                params,
            )
            assert _normalise_rows(_rows(duck_session, query, "duck_pgq", params)) == expected, (
                value,
                params,
            )

    expected_errors = (VoyagerError, RuntimeError, duckdb.Error)
    for value in [
        "1e400",
        "9223372036854775808",
        "-9223372036854775809",
        "9223372036854775807.9",
        "-9223372036854775808.4",
        "9.223372036854776e18",
        "1e400000",
        "1e2147483648",
    ]:
        literal_query = (
            Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(lit(value)))
        )
        with pytest.raises(Neo4jError):
            _neo_rows(neo4j_driver, literal_query)
        with pytest.raises(Neo4jError):
            _neo_rows(neo4j_driver, param_query, {"v": value})
        for session, dialect in [
            (pg19_session, "sql_pgq"),
            (duck_session, "duck_pgq"),
        ]:
            compiled_literal = literal_query.compile(dialect, graph_name=GRAPH)
            with pytest.raises(expected_errors):
                session.execute(compiled_literal.statement, compiled_literal.parameters).all()
            compiled_param = param_query.compile(dialect, graph_name=GRAPH)
            with pytest.raises(expected_errors):
                session.execute(
                    compiled_param.statement, {**compiled_param.parameters, "v": value}
                ).all()


def test_live_sql_pgq_to_float_fresh_plan_overflow_and_negative_zero(
    neo4j_driver: Any, pg19_session: Session
) -> None:
    a = ZzFix715Person.alias("p")
    param_query = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_float(param("v")))
    compiled = param_query.compile("sql_pgq", graph_name=GRAPH)
    cases = [
        "1e400",
        "-1e400",
        "1e-400",
        "-1e-400",
        "1e2147483648",
        "-1e2147483648",
        "1e400000000000000000",
        "1e-400000000000000000",
        "-0",
        "-0.0",
        "-0.000",
        "-0e5",
    ]
    for value in cases:
        expected = _normalise_rows(_neo_rows(neo4j_driver, param_query, {"v": value}))
        fresh = Session(
            PG19_URI,
            dialect="sql_pgq",
            backend="native",
            graph_name=GRAPH,
            pool_size=1,
        )
        try:
            rows = [
                dict(row)
                for row in fresh.execute(
                    compiled.statement, {**compiled.parameters, "v": value}
                ).all()
            ]
        finally:
            fresh.close()
        actual = _normalise_rows(rows)
        assert actual == expected, (value, actual, expected)
        if value.startswith("-0") or value == "-1e-400":
            assert math.copysign(1.0, actual[0]["v"]) == -1.0, (value, actual)
        if value in ("1e400", "1e2147483648", "1e400000000000000000"):
            assert math.isinf(actual[0]["v"]) and actual[0]["v"] > 0, (value, actual)
        if value == "-1e400":
            assert math.isinf(actual[0]["v"]) and actual[0]["v"] < 0, (value, actual)
        if value in ("1e-400", "1e-400000000000000000"):
            assert actual[0]["v"] == 0.0 and math.copysign(1.0, actual[0]["v"]) == 1.0, (
                value,
                actual,
            )


def test_live_sql_pgq_long_fraction_string_conversions(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    a = ZzFix715Person.alias("p")
    values = [
        "1." + "0" * 20000,
        "9." + "9" * 17000,
        "1." + "0" * 20000 + "e2",
        "0." + "0" * 1500 + "1e1501",
    ]
    # toFloat still matches Neo4j on both dialects for long fractions.
    for value in values:
        for function in (fn.to_float,):
            literal_query = (
                Query.match(a).where(prop("p", "id") == 1).return_(v=function(lit(value)))
            )
            param_query = Query.match(a).where(prop("p", "id") == 1).return_(v=function(param("v")))
            expected = _normalise_rows(_neo_rows(neo4j_driver, literal_query))
            assert expected == _normalise_rows(_neo_rows(neo4j_driver, param_query, {"v": value}))
            for query, params in [(literal_query, None), (param_query, {"v": value})]:
                assert _normalise_rows(_rows(pg19_session, query, "sql_pgq", params)) == expected
                assert _normalise_rows(_rows(duck_session, query, "duck_pgq", params)) == expected
    # toInteger literals still fold exactly; runtime text limits are documented:
    # PostgreSQL numeric rejects more than 16383 fractional digits (runtime error),
    # DuckPGQ converts through DECIMAL(38,19) and can round fractions past 19 digits.
    literal_query = (
        Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(lit(values[1])))
    )
    assert _normalise_rows(_rows(pg19_session, literal_query, "sql_pgq")) == [{"v": 9}]
    assert _normalise_rows(_rows(duck_session, literal_query, "duck_pgq")) == [{"v": 9}]
    param_query = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.to_integer(param("v")))
    pg_compiled = param_query.compile("sql_pgq", graph_name=GRAPH)
    for value in values[:3]:
        with pytest.raises((VoyagerError, RuntimeError)):
            pg19_session.execute(
                pg_compiled.statement, {**pg_compiled.parameters, "v": value}
            ).all()
    duck_compiled = param_query.compile("duck_pgq", graph_name=GRAPH)
    duck_row = duck_session.execute(
        duck_compiled.statement, {**duck_compiled.parameters, "v": values[1]}
    ).all()
    assert [dict(row) for row in duck_row] == [{"v": 10}]
    shift_query = param_query
    assert _normalise_rows(_rows(pg19_session, shift_query, "sql_pgq", {"v": values[3]})) == [
        {"v": 1}
    ]
    # DuckPGQ converts runtime text through DECIMAL(38,19); this shifted value has
    # more than 38 significant digits and underflows to 0 (documented limit).
    assert _normalise_rows(_rows(duck_session, shift_query, "duck_pgq", {"v": values[3]})) == [
        {"v": 0}
    ]


def test_live_sql_pgq_decimal_column_truncates(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    a = ZzFix715Person.alias("p")
    query = (
        Query.match(a)
        .return_(id=prop("p", "id"), d=fn.to_integer(prop("p", "dec_val")))
        .order_by(prop("p", "id"))
    )
    expected = _normalise_rows(_neo_rows(neo4j_driver, query))
    assert expected == [{"id": 1, "d": 1}, {"id": 2, "d": -1}, {"id": 3, "d": 0}]
    assert _normalise_rows(_rows(pg19_session, query, "sql_pgq")) == expected
    assert _normalise_rows(_rows(duck_session, query, "duck_pgq")) == expected


def test_live_sql_pgq_decimal_overflow_saturates(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    query = (
        Query.match("r", "ZzFix715Dec")
        .return_(id=prop("r", "id"), v=fn.to_integer(prop("r", "dv")))
        .order_by(prop("r", "id"))
    )
    expected = _normalise_rows(_neo_rows(neo4j_driver, query))
    assert expected == [
        {"id": 1, "v": 1},
        {"id": 2, "v": 9223372036854775807},
        {"id": 3, "v": -9223372036854775808},
        {"id": 4, "v": 9223372036854775807},
        {"id": 5, "v": -9223372036854775808},
    ]
    pg_compiled = query.compile("sql_pgq", graph_name=DEC_GRAPH)
    pg_rows = [dict(row) for row in pg19_session.execute(pg_compiled).all()]
    assert _normalise_rows(pg_rows) == expected
    duck_compiled = query.compile("duck_pgq", graph_name=DEC_GRAPH)
    duck_rows = [dict(row) for row in duck_session.execute(duck_compiled).all()]
    assert _normalise_rows(duck_rows) == expected


def test_live_sql_pgq_model_not_in_empty_list(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    queries = [
        Query.match("p", "ZzFix715Person")
        .where(ZzFix715Person.age.not_in([]))
        .return_(prop("p", "id").as_("id"))
        .order_by(prop("p", "id")),
        Query.match("p", "ZzFix715Person")
        .where(prop("p", "age").not_in([]))
        .return_(prop("p", "id").as_("id"))
        .order_by(prop("p", "id")),
    ]
    for query in queries:
        expected = _neo_rows(neo4j_driver, query)
        assert expected == [{"id": 1}, {"id": 2}, {"id": 3}]
        assert _rows(pg19_session, query, "sql_pgq") == expected
        assert _rows(duck_session, query, "duck_pgq") == expected


def test_live_sql_pgq_left_right_size_and_round(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    a = ZzFix715Person.alias("p")
    query = (
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(
            lf=fn.left(prop("p", "name"), 1),
            rt=fn.right(prop("p", "name"), 1),
            tags_size=fn.size(prop("p", "tags")),
            name_size=fn.size(prop("p", "name")),
            rounded=fn.round_(prop("p", "score"), 1),
        )
    )
    expected = _neo_rows(neo4j_driver, query)
    actual = _rows(pg19_session, query, "sql_pgq")
    assert actual == expected
    assert isinstance(actual[0]["rounded"], float)
    assert actual[0] == {
        "lf": "A",
        "rt": "e",
        "tags_size": 2,
        "name_size": 5,
        "rounded": 1.6,
    }

    sizes = (
        Query.match(a)
        .return_(
            id=prop("p", "id"),
            tags_size=fn.size(prop("p", "tags")),
            name_size=fn.size(prop("p", "name")),
        )
        .order_by(prop("p", "id"))
    )
    assert (
        _rows(pg19_session, sizes, "sql_pgq")
        == _neo_rows(neo4j_driver, sizes)
        == [
            {"id": 1, "tags_size": 2, "name_size": 5},
            {"id": 2, "tags_size": 0, "name_size": 3},
            {"id": 3, "tags_size": 1, "name_size": 5},
        ]
    )

    nullable_numeric_size = (
        Query.match(a)
        .return_(id=prop("p", "id"), numeric_size=fn.size(prop("p", "age")))
        .order_by(prop("p", "id"))
    )
    expected_null = [
        {"id": 1, "numeric_size": None},
        {"id": 2, "numeric_size": None},
        {"id": 3, "numeric_size": None},
    ]
    assert _rows(pg19_session, nullable_numeric_size, "sql_pgq") == expected_null
    assert _rows(duck_session, nullable_numeric_size, "duck_pgq") == expected_null

    positive_query = (
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(
            lf=fn.left(prop("p", "name"), param("n")),
            rt=fn.right(prop("p", "name"), param("n")),
            rounded=fn.round_(prop("p", "score"), param("n")),
        )
    )
    expected = _neo_rows(neo4j_driver, positive_query, {"n": 1})
    assert _rows(pg19_session, positive_query, "sql_pgq", {"n": 1}) == expected
    assert _rows(duck_session, positive_query, "duck_pgq", {"n": 1}) == expected

    for func, arg in [
        ("left", lit(-1)),
        ("right", lit(-1)),
        ("round", lit(-1)),
    ]:
        for dialect in ("sql_pgq", "duck_pgq"):
            expr = (
                fn.round_(prop("p", "score"), arg)
                if func == "round"
                else fn.left(prop("p", "name"), arg)
                if func == "left"
                else fn.right(prop("p", "name"), arg)
            )
            query = Query.match(a).where(prop("p", "id") == 1).return_(v=expr)
            with pytest.raises(VoyagerError) as exc_info:
                query.compile(dialect, graph_name=GRAPH)
            assert exc_info.value.code == "EMISSION_ERROR"
            assert "cannot be negative" in str(exc_info.value)

    for query in [
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(v=fn.left(prop("p", "name"), param("n"))),
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(v=fn.right(prop("p", "name"), param("n"))),
        Query.match(a)
        .where(prop("p", "id") == 1)
        .return_(v=fn.round_(prop("p", "score"), param("n"))),
    ]:
        duckdb = pytest.importorskip("duckdb")
        expected_errors = (VoyagerError, RuntimeError, duckdb.Error)
        for session, dialect in [
            (pg19_session, "sql_pgq"),
            (duck_session, "duck_pgq"),
        ]:
            compiled = query.compile(dialect, graph_name=GRAPH)
            with pytest.raises(expected_errors):
                session.execute(compiled.statement, {**compiled.parameters, "n": -1}).all()


def test_live_sql_pgq_size_parameters_and_map_refusal(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    from neo4j.exceptions import Neo4jError

    a = ZzFix715Person.alias("p")
    param_size = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.size(param("xs")))
    for value, expected_value in [
        ([1, 2, 3], 3),
        ([], 0),
        ("Alice", 5),
        (["a", "b"], 2),
        ([[1, 2], [3, 4]], 2),
        ([[], []], 2),
        ([[[1], [2]], [[3], [4]]], 2),
        (None, None),
    ]:
        expected = _neo_rows(neo4j_driver, param_size, {"xs": value})
        assert expected == [{"v": expected_value}], (value, expected)
        assert _rows(pg19_session, param_size, "sql_pgq", {"xs": value}) == expected
        assert _rows(duck_session, param_size, "duck_pgq", {"xs": value}) == expected

    # Ragged nested lists are not representable as PostgreSQL arrays.
    ragged = [[1, 2], [3]]
    assert _neo_rows(neo4j_driver, param_size, {"xs": ragged}) == [{"v": 2}]
    assert _rows(duck_session, param_size, "duck_pgq", {"xs": ragged}) == [{"v": 2}]
    with pytest.raises((VoyagerError, RuntimeError)):
        _rows(pg19_session, param_size, "sql_pgq", {"xs": ragged})

    for expr in [fn.size(lit([])), fn.size(lit([1, 2]))]:
        query = Query.match(a).where(prop("p", "id") == 1).return_(v=expr)
        expected = _neo_rows(neo4j_driver, query)
        assert _rows(pg19_session, query, "sql_pgq") == expected
        assert _rows(duck_session, query, "duck_pgq") == expected

    map_query = Query.match(a).where(prop("p", "id") == 1).return_(v=fn.size(lit({"a": 1})))
    for dialect in ("sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            map_query.compile(dialect, graph_name=GRAPH)
        assert exc_info.value.code == "EMISSION_ERROR"
        assert "size" in str(exc_info.value)

    for value, neo_value, pg_value, duck_value in [
        ("{}", 2, 0, 2),
        ("{a,b}", 5, 2, 5),
    ]:
        assert _neo_rows(neo4j_driver, param_size, {"xs": value}) == [{"v": neo_value}]
        assert _rows(pg19_session, param_size, "sql_pgq", {"xs": value}) == [{"v": pg_value}]
        assert _rows(duck_session, param_size, "duck_pgq", {"xs": value}) == [{"v": duck_value}]

    map_param = {"a": 1}
    for session, dialect in [
        (pg19_session, "sql_pgq"),
        (duck_session, "duck_pgq"),
    ]:
        assert _rows(session, param_size, dialect, {"xs": map_param}) == [{"v": None}]
    with pytest.raises(Neo4jError):
        _neo_rows(neo4j_driver, param_size, {"xs": map_param})


def test_live_sql_pgq_columns_match_row_keys(pg19_session: Session, duck_session: Session) -> None:
    p = ZzFix715Person.alias("p")
    for session, dialect in [(pg19_session, "sql_pgq"), (duck_session, "duck_pgq")]:
        query = (
            Query.match(p)
            .to(ZzFix715Ko, var="r")
            .node(ZzFix715Person.alias("q"))
            .where(prop("p", "id") == 1)
            .return_(prop("p", "name"), prop("q", "name"))
        )
        compiled = query.compile(dialect, graph_name=GRAPH)
        rows = [dict(row) for row in session.execute(compiled).all()]
        assert rows
        assert [column.name for column in compiled.columns] == list(rows[0].keys())
        assert [column.name for column in compiled.columns] == ["name", "name_1"]
        assert all(row["name"] == "Alice" for row in rows)

        aliased = (
            Query.match(p)
            .to(ZzFix715Ko, var="r")
            .node(ZzFix715Person.alias("q"))
            .where(prop("p", "id") == 1)
            .return_(prop("p", "name").as_("x"), prop("q", "name").as_("x"))
        )
        compiled_alias = aliased.compile(dialect, graph_name=GRAPH)
        rows_alias = [dict(row) for row in session.execute(compiled_alias).all()]
        assert [column.name for column in compiled_alias.columns] == list(rows_alias[0].keys())
        assert [column.alias for column in compiled_alias.columns] == ["x", "x_1"]

        unaliased = (
            Query.match(p)
            .where(prop("p", "id") == 1)
            .return_(prop("p", "age") > lit(1), prop("p", "age") < lit(100))
        )
        compiled_expr = unaliased.compile(dialect, graph_name=GRAPH)
        rows_expr = [dict(row) for row in session.execute(compiled_expr).all()]
        assert rows_expr
        assert [column.name for column in compiled_expr.columns] == list(rows_expr[0].keys())
        assert [column.name for column in compiled_expr.columns] == ["col", "col_1"]

        collision = (
            Query.match(p)
            .to(ZzFix715Ko, var="r1")
            .node(ZzFix715Person.alias("q1"))
            .to(ZzFix715Ko, var="r2")
            .node(ZzFix715Person.alias("q2"))
            .where(prop("p", "id") == 1)
            .return_(
                prop("p", "name"),
                prop("q1", "name"),
                prop("q2", "name").as_("name_1"),
            )
        )
        compiled_collision = collision.compile(dialect, graph_name=GRAPH)
        rows_collision = [dict(row) for row in session.execute(compiled_collision).all()]
        assert rows_collision
        assert [column.name for column in compiled_collision.columns] == list(
            rows_collision[0].keys()
        )
        assert [column.name for column in compiled_collision.columns] == [
            "name",
            "name_1",
            "name_1_1",
        ]
        assert [column.alias for column in compiled_collision.columns] == [
            None,
            None,
            "name_1_1",
        ]


def test_live_sql_pgq_duckpgq_variable_paths_refused(
    neo4j_driver: Any, pg19_session: Session, duck_session: Session
) -> None:
    a = ZzFix715Person.alias("a")
    b = ZzFix715Person.alias("b")
    for min_hops, max_hops in [(0, 1), (1, 2), (2, 2)]:
        query = (
            Query.match(a)
            .to(ZzFix715Ko, var="r")
            .hops(min_hops, max_hops)
            .node(b)
            .where(prop("a", "id") == 1)
            .return_(b=prop("b", "id"))
            .order_by(prop("b", "id"))
        )
        # Neo4j returns the Cypher trail rows that DuckPGQ's quantifier drops or deduplicates.
        assert _neo_rows(neo4j_driver, query)
        for dialect in ("sql_pgq", "duck_pgq"):
            with pytest.raises(VoyagerError) as exc_info:
                query.compile(dialect, graph_name=GRAPH)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "quantifier" in str(exc_info.value)

    duck_11 = (
        Query.match(a)
        .to(ZzFix715Ko, var="r")
        .hops(1, 1)
        .node(b)
        .where(prop("a", "id") == 1)
        .return_(b=prop("b", "id"))
        .order_by(prop("b", "id"))
    )
    assert _rows(duck_session, duck_11, "duck_pgq") == _neo_rows(neo4j_driver, duck_11)
    with pytest.raises(VoyagerError) as pg_11:
        duck_11.compile("sql_pgq", graph_name=GRAPH)
    assert pg_11.value.code == "UNSUPPORTED_FEATURE"

    single_hop = (
        Query.match(a)
        .to(ZzFix715Ko, var="r")
        .node(b)
        .where(prop("a", "id") == 1)
        .return_(b=prop("b", "id"))
        .order_by(prop("b", "id"))
    )
    expected_single = _neo_rows(neo4j_driver, single_hop)
    assert expected_single == [{"b": 2}, {"b": 3}]
    assert _rows(pg19_session, single_hop, "sql_pgq") == expected_single
    assert _rows(duck_session, single_hop, "duck_pgq") == expected_single
