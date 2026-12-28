"""Live checks for the generated-parameter namespace and SQL/PGQ lowering.

* A user parameter named ``p0`` (the old generated spelling) and inline
  literals coexist in one query and return the right rows on every engine.
* ``AVG`` over an integer property returns a float on every engine and lane.
* SQL/PGQ list literals, projection-only specs and multi-path ``MATCH`` run on
  PostgreSQL 19 and on DuckDB with DuckPGQ.
* Relationship pattern comprehensions run on the Cypher engines.

Everything created here uses ``zz_impl544`` / ``ZzImpl544`` names and is dropped.
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import CompiledQuery, Session, VoyagerError, compile_query_from_spec

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
NEO4J_2026_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PG19_PORT = 5456
PASSWORD = "voyagerpass123"

LABEL = "ZzImpl544Person"
KNOWS = "ZZ_IMPL544_KNOWS"
PEOPLE = [("Alice", 30), ("Bob", 40), ("Carol", 20)]


def _match(where: Any | None = None) -> dict[str, Any]:
    clause: dict[str, Any] = {"paths": [[["node", "p", [LABEL]]]]}
    if where is not None:
        clause["where"] = where
    return clause


def _collision_spec() -> dict[str, Any]:
    """``WHERE p.name = $p0 AND p.age > 25``: a user ``p0`` next to a literal."""
    return {
        "spec_version": 1,
        "matches": [
            _match(
                [
                    "bin",
                    "and",
                    ["bin", "eq", ["prop", "p", "name"], ["param", "p0"]],
                    ["bin", "gt", ["prop", "p", "age"], ["lit", 25]],
                ]
            )
        ],
        "projections": [["field", "p", "name", "name"], ["field", "p", "age", "age"]],
    }


def _avg_spec() -> dict[str, Any]:
    return {
        "spec_version": 1,
        "matches": [_match()],
        "projections": [["agg", "p", "age", "avg", "avg_age"]],
    }


def _pattern_comp_spec() -> dict[str, Any]:
    return {
        "spec_version": 1,
        "matches": [_match(["bin", "eq", ["prop", "p", "name"], ["lit", "Alice"]])],
        "projections": [
            [
                "expr",
                [
                    "pattern_comp",
                    [
                        ["node", "p", []],
                        ["edge", "outgoing", [KNOWS], None],
                        ["node", "f", [LABEL]],
                    ],
                    None,
                    ["prop", "f", "name"],
                ],
                "names",
            ]
        ],
    }


def _run(
    session: Session,
    spec: dict[str, Any],
    dialect: str,
    graph_name: str | None = None,
    **params: Any,
) -> list[dict[str, Any]]:
    kwargs = {"graph_name": graph_name} if graph_name else {}
    compiled = compile_query_from_spec(spec, dialect, **kwargs)
    return [
        dict(record)
        for record in session.execute(
            CompiledQuery(
                statement=compiled["statement"],
                parameters=dict(compiled["parameters"]),
                dialect=dialect,
            ),
            params or None,
        ).all()
    ]


def _check_collision_and_avg(session: Session, dialect: str, graph_name: str | None = None) -> None:
    rows = _run(session, _collision_spec(), dialect, graph_name, p0="Bob")
    assert [(row["name"], int(row["age"])) for row in rows] == [("Bob", 40)], rows
    # The old generated name was p0, so the literal 25 used to overwrite the user value.
    assert _run(session, _collision_spec(), dialect, graph_name, p0="Carol") == []

    avg_rows = _run(session, _avg_spec(), dialect, graph_name)
    value = avg_rows[0]["avg_age"]
    assert isinstance(value, float), f"{dialect}: AVG returned {type(value).__name__} {value!r}"
    assert value == 30.0


def _cypher_create(session: Session) -> None:
    for name, age in PEOPLE:
        session.execute(f"CREATE (:{LABEL} {{name: $name, age: $age}})", {"name": name, "age": age})
    session.execute(
        f"MATCH (a:{LABEL} {{name: 'Alice'}}), (b:{LABEL} {{name: 'Bob'}}) CREATE (a)-[:{KNOWS}]->(b)"
    )


@contextmanager
def _bolt_session(port: int, dialect: str, backend: str, auth: bool = True) -> Iterator[Session]:
    if not is_port_open(HOST, port):
        pytest.skip(f"{dialect} not reachable on {HOST}:{port}")
    userinfo = f"neo4j:{PASSWORD}@" if auth else ""
    session = Session(f"bolt://{userinfo}{HOST}:{port}", dialect=dialect, backend=backend)
    session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
    _cypher_create(session)
    try:
        yield session
    finally:
        session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n")
        session.close()


@pytest.mark.parametrize("backend", ["bridge", "native"])
@pytest.mark.parametrize(
    ("port", "dialect", "auth"),
    [
        (NEO4J_PORT, "neo4j", True),
        (NEO4J_2026_PORT, "neo4j", True),
        (MEMGRAPH_PORT, "memgraph", False),
    ],
    ids=["neo4j-5", "neo4j-2026", "memgraph"],
)
def test_bolt_engines(port: int, dialect: str, auth: bool, backend: str) -> None:
    with _bolt_session(port, dialect, backend, auth) as session:
        _check_collision_and_avg(session, "cypher")
        rows = _run(session, _pattern_comp_spec(), "cypher")
        assert rows == [{"names": ["Bob"]}], rows


def test_falkordb() -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb: Any = pytest.importorskip("falkordb")
    from voyager_ogm.bridges.falkordb import FalkorDBBridge

    graph_name = f"zz_impl544_{uuid.uuid4().hex[:8]}"
    graph = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT).select_graph(graph_name)
    session = Session(bridge=FalkorDBBridge(graph, graph_name=graph_name), dialect="falkordb")
    try:
        _cypher_create(session)
        _check_collision_and_avg(session, "falkordb")
        rows = _run(session, _pattern_comp_spec(), "falkordb")
        assert rows == [{"names": ["Bob"]}], rows
    finally:
        session.close()
        graph.delete()


def _pg_connect(port: int) -> Any:
    psycopg = pytest.importorskip("psycopg")
    if not is_port_open(HOST, port):
        pytest.skip(f"PostgreSQL not reachable on {HOST}:{port}")
    return psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PASSWORD,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )


def test_apache_age() -> None:
    from voyager_ogm.bridge import PostgresBridge

    conn = _pg_connect(AGE_PORT)
    graph_name = f"zz_impl544_{uuid.uuid4().hex[:8]}"
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
            for name, age in PEOPLE:
                cur.execute(
                    f"SELECT * FROM ag_catalog.cypher('{graph_name}', $$ "
                    f"CREATE (:{LABEL} {{name: '{name}', age: {age}}}) $$) AS (a ag_catalog.agtype)"
                )
        session = Session(bridge=PostgresBridge(conn, graph_name=graph_name), dialect="age")
        _check_collision_and_avg(session, "age", graph_name)
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(_pattern_comp_spec(), "age", graph_name=graph_name)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        with conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        conn.close()


PG_GRAPH = "zz_impl544_g"


def _pg19_setup(cur: Any, schema: str) -> None:
    cur.execute(f"CREATE SCHEMA {schema}")
    cur.execute(f"SET search_path TO {schema}, public")
    cur.execute("CREATE TABLE person (id BIGINT PRIMARY KEY, name TEXT, age INTEGER)")
    cur.execute("CREATE TABLE knows (id BIGINT PRIMARY KEY, src BIGINT, dst BIGINT)")
    for idx, (name, age) in enumerate(PEOPLE, start=1):
        cur.execute("INSERT INTO person VALUES (%s, %s, %s)", (idx, name, age))
    cur.execute("INSERT INTO knows VALUES (1, 1, 2)")
    cur.execute(
        f"CREATE PROPERTY GRAPH {PG_GRAPH} "
        f'VERTEX TABLES (person KEY (id) LABEL "{LABEL}" PROPERTIES (id, name, age)) '
        f"EDGE TABLES (knows KEY (id) SOURCE KEY (src) REFERENCES person (id) "
        f'DESTINATION KEY (dst) REFERENCES person (id) LABEL "{KNOWS}" NO PROPERTIES)'
    )


def _pgq_list_and_projection_checks(execute: Any, dialect: str) -> None:
    def compiled(spec: dict[str, Any]) -> Any:
        return compile_query_from_spec(spec, dialect, graph_name=PG_GRAPH)

    def rows(spec: dict[str, Any]) -> list[dict[str, Any]]:
        result = compiled(spec)
        return execute(result["statement"], dict(result["parameters"]))

    def list_spec(items: list[Any]) -> dict[str, Any]:
        return {
            "spec_version": 1,
            "matches": [_match(["bin", "eq", ["prop", "p", "name"], ["lit", "Alice"]])],
            "projections": [["expr", ["list", items], "xs"]],
        }

    assert rows(list_spec([["lit", 1], ["lit", 2]])) == [{"xs": [1, 2]}]
    assert rows(list_spec([["lit", "a"], ["lit", "b"]])) == [{"xs": ["a", "b"]}]
    assert rows(list_spec([["lit", 1], ["lit", 2.5]])) == [{"xs": [1.0, 2.5]}]
    assert rows(list_spec([["prop", "p", "name"], ["lit", "x"]])) == [{"xs": ["Alice", "x"]}]
    assert rows(list_spec([])) == [{"xs": []}]

    projection_only = {
        "spec_version": 1,
        "projections": [["expr", ["lit", 1], "x"], ["expr", ["lit", "a"], "y"]],
        "distinct": True,
        "order_by": [[["ident", "x"], True]],
        "limit": 5,
    }
    assert rows(projection_only) == [{"x": 1, "y": "a"}]


def _multi_path_spec() -> dict[str, Any]:
    return {
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "a", [LABEL]]]],
                "where": ["bin", "eq", ["prop", "a", "name"], ["lit", "Alice"]],
            },
            {
                "paths": [[["node", "b", [LABEL]]]],
                "where": ["bin", "eq", ["prop", "b", "name"], ["lit", "Bob"]],
            },
        ],
        "projections": [["field", "a", "name", "a_name"], ["field", "b", "name", "b_name"]],
    }


@pytest.fixture
def pg19() -> Iterator[tuple[Any, str]]:
    conn = _pg_connect(PG19_PORT)
    schema = f"zz_impl544_{uuid.uuid4().hex[:8]}"
    try:
        with conn.cursor() as cur:
            _pg19_setup(cur, schema)
        yield conn, schema
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP SCHEMA IF EXISTS {schema} CASCADE")
        conn.close()


def test_pg19_bridge(pg19: tuple[Any, str]) -> None:
    from voyager_ogm.bridge import PostgresBridge

    conn, _schema = pg19
    session = Session(bridge=PostgresBridge(conn, graph_name=PG_GRAPH), dialect="sql_pgq")
    _check_collision_and_avg(session, "sql_pgq", PG_GRAPH)

    def execute(statement: str, parameters: dict[str, Any]) -> list[dict[str, Any]]:
        return [
            dict(r)
            for r in session.execute(
                CompiledQuery(statement=statement, parameters=parameters, dialect="sql_pgq")
            ).all()
        ]

    _pgq_list_and_projection_checks(execute, "sql_pgq")

    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(_multi_path_spec(), "sql_pgq", graph_name=PG_GRAPH)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(
            {
                **_collision_spec(),
                "projections": [["expr", ["list", [["lit", 1], ["lit", "a"]]], "xs"]],
            },
            "sql_pgq",
            graph_name=PG_GRAPH,
        )
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_pg19_native(pg19: tuple[Any, str]) -> None:
    _conn, schema = pg19
    uri = f"postgresql://postgres:{PASSWORD}@{HOST}:{PG19_PORT}/voyager_graph"
    session = Session(uri, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        session.execute(f"SET search_path TO {schema}, public")
        _check_collision_and_avg(session, "sql_pgq", PG_GRAPH)

        def execute(statement: str, parameters: dict[str, Any]) -> list[dict[str, Any]]:
            return [
                dict(r)
                for r in session.execute(
                    CompiledQuery(statement=statement, parameters=parameters, dialect="sql_pgq")
                ).all()
            ]

        _pgq_list_and_projection_checks(execute, "sql_pgq")
    finally:
        session.close()


def test_duckpgq_offline() -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as exc:
        pytest.skip(f"duckpgq extension not available: {exc}")
    con.execute("CREATE TABLE person (id BIGINT PRIMARY KEY, name VARCHAR, age INTEGER)")
    con.execute("CREATE TABLE knows (id BIGINT PRIMARY KEY, src BIGINT, dst BIGINT)")
    for idx, (name, age) in enumerate(PEOPLE, start=1):
        con.execute("INSERT INTO person VALUES (?, ?, ?)", [idx, name, age])
    con.execute("INSERT INTO knows VALUES (1, 1, 2)")
    con.execute(
        f"CREATE PROPERTY GRAPH {PG_GRAPH} "
        f'VERTEX TABLES (person LABEL "{LABEL}") '
        f"EDGE TABLES (knows SOURCE KEY (src) REFERENCES person (id) "
        f'DESTINATION KEY (dst) REFERENCES person (id) LABEL "{KNOWS}")'
    )
    session = Session(bridge=con, dialect="duckpgq")

    def run(spec: dict[str, Any], **params: Any) -> list[dict[str, Any]]:
        compiled = compile_query_from_spec(spec, "duckpgq", graph_name=PG_GRAPH)
        return [
            dict(r)
            for r in session.execute(
                CompiledQuery(
                    statement=compiled["statement"],
                    parameters=dict(compiled["parameters"]),
                    dialect="duckpgq",
                ),
                params or None,
            ).all()
        ]

    assert [(r["name"], r["age"]) for r in run(_collision_spec(), p0="Bob")] == [("Bob", 40)]
    assert run(_collision_spec(), p0="Carol") == []
    avg = run(_avg_spec())[0]["avg_age"]
    assert isinstance(avg, float) and avg == 30.0

    def execute(statement: str, parameters: dict[str, Any]) -> list[dict[str, Any]]:
        return [
            dict(r)
            for r in session.execute(
                CompiledQuery(statement=statement, parameters=parameters, dialect="duckpgq")
            ).all()
        ]

    _pgq_list_and_projection_checks(execute, "duckpgq")
    assert run(_multi_path_spec()) == [{"a_name": "Alice", "b_name": "Bob"}]
