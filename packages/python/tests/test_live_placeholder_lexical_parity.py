"""Live PostgreSQL 19 and Apache AGE lexical placeholder parity tests.

The same raw statement and named parameter map run through the Python bridge and
the native driver. Rows and column names must match exactly, including the three
hidden bugs from the bridge rewrite: a ``%`` operator before a ``::jsonb`` cast,
literal ``'cypher('`` text on plain PostgreSQL, and ``$`` inside an unquoted
identifier. Panels marked ``age/`` exercise an Apache AGE ``cypher()`` call whose
Cypher body contains ``%`` and ``'$x'``.
"""

from __future__ import annotations

import os
import uuid
from collections.abc import Iterator
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import Field, Mapped, Node, Query, Session
from voyager_ogm.bridge import DuckDbBridge
from voyager_ogm.errors import VoyagerError

pytestmark = pytest.mark.live

HOST = get_test_host()
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG_USER = "postgres"
PG_PASSWORD = "voyagerpass123"
PG_DATABASE = "voyager_graph"


def _require_port(port: int) -> None:
    if is_port_open(HOST, port, timeout=1.0):
        return
    message = f"PostgreSQL on {HOST}:{port} is not available"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _require_duckdb() -> Any:
    """Imports the ``duckdb`` package, failing under ``VOYAGER_LIVE_REQUIRED=1``."""
    try:
        import duckdb
    except ImportError as exc:
        message = f"duckdb package could not be imported: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)
    return duckdb


def _require_duckpgq(connection: Any) -> None:
    """Loads DuckPGQ, failing under ``VOYAGER_LIVE_REQUIRED=1`` and skipping otherwise."""
    try:
        connection.execute("LOAD 'duckpgq'")
    except Exception as exc:
        message = f"DuckPGQ extension could not be loaded: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _pg_uri(port: int) -> str:
    return f"postgresql://{PG_USER}:{PG_PASSWORD}@{HOST}:{port}/{PG_DATABASE}?connect_timeout=3"


def _age_uri(graph: str) -> str:
    return f"age://{PG_USER}:{PG_PASSWORD}@{HOST}:{AGE_PORT}/{PG_DATABASE}?graph={graph}"


def _run(session: Session, statement: str, params: dict[str, Any]) -> tuple[list, list[str]]:
    records = session.execute(statement, params).records
    columns = list(records[0].keys()) if records else []
    return records, columns


Case = tuple[str, str, dict[str, Any], list[dict[str, Any]], list[str]]


class ZzLex3Person(Node):
    """Model used to compile a real Voyager query on both engines."""

    __label__ = "ZzLex3Person"

    id: Mapped[int] = Field(primary_key=True)
    name: str


def _plain_cases() -> list[Case]:
    return [
        (
            "single-quoted",
            "SELECT '$x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "$x", "v": 3}],
            ["s", "v"],
        ),
        (
            "doubled-single-quote",
            "SELECT 'it''s $x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "it's $x", "v": 3}],
            ["s", "v"],
        ),
        (
            "escape-string",
            r"SELECT E'it\'s $x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "it's $x", "v": 3}],
            ["s", "v"],
        ),
        (
            "unicode-string",
            r"SELECT U&'$x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "$x", "v": 3}],
            ["s", "v"],
        ),
        (
            "dollar-quote",
            "SELECT $$ $x $$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "tagged-dollar-quote",
            "SELECT $t$ $x $t$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "nested-dollar-quote",
            "SELECT $a$ $b$ $x $b$ $a$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $b$ $x $b$ ", "v": 3}],
            ["s", "v"],
        ),
        (
            "utf8-dollar-quote",
            "SELECT $é$ $x $é$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "quoted-identifier",
            'SELECT $x::int AS "$x"',
            {"x": 3},
            [{"$x": 3}],
            ["$x"],
        ),
        (
            "doubled-quote-identifier",
            'SELECT $x::int AS "a""$x"',
            {"x": 3},
            [{'a"$x': 3}],
            ['a"$x'],
        ),
        (
            "dollar-in-identifier",
            "SELECT 1 AS x$y, $x::int AS v",
            {"x": 3, "y": 99},
            [{"x$y": 1, "v": 3}],
            ["x$y", "v"],
        ),
        (
            "line-comment",
            "SELECT $x::int AS v -- $x",
            {"x": 3},
            [{"v": 3}],
            ["v"],
        ),
        (
            "nested-block-comment",
            "SELECT /* a /* $x */ $x */ $x::int AS v",
            {"x": 3},
            [{"v": 3}],
            ["v"],
        ),
        (
            "percent-before-jsonb",
            "SELECT 5 % 2 AS m, $v::jsonb AS j",
            {"v": []},
            [{"m": 1, "j": []}],
            ["m", "j"],
        ),
        (
            "literal-json-cast",
            "SELECT '$x::JSON' AS s, $x AS v",
            {"x": [1, 2]},
            [{"s": "$x::JSON", "v": [1, 2]}],
            ["s", "v"],
        ),
        (
            "literal-cypher",
            "SELECT 'cypher(' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "cypher(", "v": 3}],
            ["s", "v"],
        ),
        (
            "literal-graph-table",
            "SELECT 'GRAPH_TABLE $x' AS s, $x AS v",
            {"x": 3},
            [{"s": "GRAPH_TABLE $x", "v": 3}],
            ["s", "v"],
        ),
    ]


def _age_cases(graph: str) -> list[Case]:
    return [
        (
            "age-cypher-literals",
            f"SELECT * FROM ag_catalog.cypher('{graph}', $$ RETURN '$x', $x $$, %s) "
            "AS (s agtype, v agtype)",
            {"x": 3},
            [{"s": "$x", "v": 3}],
            ["s", "v"],
        ),
        (
            "age-cypher-percent-and-nested-comment",
            f"SELECT /* outer /* %s */ */ * FROM ag_catalog.cypher("
            f"'{graph}', $$ RETURN '$x', $x % 2 $$, %s) AS (s agtype, v agtype)",
            {"x": 3},
            [{"s": "$x", "v": 1}],
            ["s", "v"],
        ),
        (
            "age-quoted-ag-catalog-schema",
            f"SELECT * FROM \"ag_catalog\".cypher('{graph}', $$ RETURN 5 % 2 $$, %s) AS (v agtype)",
            {"unused": 3},
            [{"v": 1}],
            ["v"],
        ),
        (
            "age-empty-parameter-map",
            f"SELECT * FROM cypher('{graph}', $$ RETURN 1 $$, %s) AS (v agtype)",
            {},
            [{"v": 1}],
            ["v"],
        ),
    ]


@pytest.fixture(scope="module", params=["pg19", "age"])
def engine_sessions(request: pytest.FixtureRequest) -> Iterator[dict[str, Any]]:
    engine = request.param
    port = PG19_PORT if engine == "pg19" else AGE_PORT
    _require_port(port)
    pytest.importorskip("psycopg")

    graph = f"zz_lex3_{engine}_{uuid.uuid4().hex[:10]}"
    table = f"zz_lex3_person_{uuid.uuid4().hex[:8]}"
    raw = None
    sessions: list[Session] = []
    if engine == "age":
        import psycopg

        raw = psycopg.connect(
            host=HOST,
            port=AGE_PORT,
            user=PG_USER,
            password=PG_PASSWORD,
            dbname=PG_DATABASE,
            autocommit=True,
            connect_timeout=3,
        )
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            cur.execute(
                f"SELECT * FROM cypher('{graph}', $$ CREATE (:ZzLex3Person {{id: 3, name: 'n3'}}) $$) "
                "AS (v agtype)"
            )
        uri = _age_uri(graph)
        dialect = "age"
        graph_name = graph
    else:
        import psycopg

        raw = psycopg.connect(
            host=HOST,
            port=PG19_PORT,
            user=PG_USER,
            password=PG_PASSWORD,
            dbname=PG_DATABASE,
            autocommit=True,
            connect_timeout=3,
        )
        with raw.cursor() as cur:
            cur.execute(f"CREATE TABLE {table} (id BIGINT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(f"INSERT INTO {table} VALUES (3, 'n3', 30)")
            cur.execute(
                f'CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL "ZzLex3Person")'
            )
        uri = _pg_uri(PG19_PORT)
        dialect = "sql_pgq"
        graph_name = graph

    bridge = Session(uri, dialect=dialect, graph_name=graph_name, backend="bridge")
    native = Session(uri, dialect=dialect, graph_name=graph_name, backend="native")
    sessions = [bridge, native]
    try:
        yield {"engine": engine, "bridge": bridge, "native": native, "graph": graph}
    finally:
        for session in sessions:
            session.close()
        if raw is not None:
            try:
                with raw.cursor() as cur:
                    if engine == "age":
                        cur.execute("LOAD 'age';")
                        cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
                    else:
                        cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
                        cur.execute(f"DROP TABLE IF EXISTS {table}")
            finally:
                raw.close()


def test_live_bridge_native_lexical_parity(engine_sessions: dict[str, Any]) -> None:
    bridge = engine_sessions["bridge"]
    native = engine_sessions["native"]
    cases = _plain_cases()
    if engine_sessions["engine"] == "age":
        cases += _age_cases(engine_sessions["graph"])
    for name, statement, params, expected_rows, expected_columns in cases:
        bridge_rows, bridge_columns = _run(bridge, statement, dict(params))
        native_rows, native_columns = _run(native, statement, dict(params))
        assert bridge_columns == expected_columns, name
        assert native_columns == expected_columns, name
        assert bridge_rows == expected_rows, name
        assert native_rows == expected_rows, name


@pytest.mark.parametrize(
    ("statement", "params"),
    [
        ("SELECT $1::int AS v", {"1": 3}),
        ("SELECT $missing::int AS v, $x::int AS w", {"x": 3}),
        # An empty map is still lexed and validated on both lanes.
        ("SELECT $1::int AS v", {}),
        ("SELECT $missing::int AS v", {}),
    ],
)
def test_live_bridge_native_parameter_errors_agree(
    engine_sessions: dict[str, Any], statement: str, params: dict[str, Any]
) -> None:
    captured: dict[str, tuple[str, str | None, str]] = {}
    for key in ("bridge", "native"):
        with pytest.raises(VoyagerError) as excinfo:
            engine_sessions[key].execute(statement, dict(params))
        captured[key] = (
            type(excinfo.value).__name__,
            getattr(excinfo.value, "code", None),
            str(excinfo.value),
        )
    assert captured["bridge"] == captured["native"], captured
    assert captured["bridge"][1] == "INVALID_INPUT", captured
    assert captured["bridge"][2].startswith("Invalid parameter name: "), captured


@pytest.mark.parametrize(
    ("statement", "params"),
    [
        ("WHERE $missing = 1", {}),
        ("WHERE $x = 1", {"x": 1}),
        ("WHERE $1 = 1", {"1": 1}),
    ],
)
def test_live_age_placeholders_outside_the_cypher_body_are_refused(
    engine_sessions: dict[str, Any], statement: str, params: dict[str, Any]
) -> None:
    """A placeholder outside the dollar-quoted body cannot bind the outer `%s`."""
    if engine_sessions["engine"] != "age":
        pytest.skip("Apache AGE only")
    query = (
        f"SELECT * FROM cypher('{engine_sessions['graph']}', $$ RETURN 1 $$, %s) "
        f"AS (v agtype) {statement}"
    )
    captured: dict[str, tuple[str, str | None, str]] = {}
    for key in ("bridge", "native"):
        with pytest.raises(VoyagerError) as excinfo:
            engine_sessions[key].execute(query, dict(params))
        captured[key] = (
            type(excinfo.value).__name__,
            getattr(excinfo.value, "code", None),
            str(excinfo.value),
        )
    assert captured["bridge"] == captured["native"], captured
    assert captured["bridge"][1] == "INVALID_INPUT", captured
    assert captured["bridge"][2].startswith("Invalid parameter name: "), captured


def test_live_other_schema_cypher_is_refused_with_a_coded_error(
    engine_sessions: dict[str, Any],
) -> None:
    """A `cypher(...)` call through another schema fails the same way on every lane."""
    if engine_sessions["engine"] != "age":
        pytest.skip("Apache AGE only")
    query = (
        "SELECT * FROM other_schema.cypher('"
        f"{engine_sessions['graph']}', $$ RETURN 1 $$, %s) AS (v agtype)"
    )
    captured: dict[str, tuple[str, str | None, str]] = {}
    for key in ("bridge", "native"):
        with pytest.raises(VoyagerError) as excinfo:
            engine_sessions[key].execute(query, {})
        captured[key] = (
            type(excinfo.value).__name__,
            getattr(excinfo.value, "code", None),
            str(excinfo.value),
        )
    assert captured["bridge"] == captured["native"], captured
    assert captured["bridge"][1] == "INVALID_INPUT", captured
    assert "ag_catalog" in captured["bridge"][2], captured


def test_live_bridge_native_doubly_invalid_input_reports_the_lexical_error(
    engine_sessions: dict[str, Any],
) -> None:
    """Unterminated text wins over an unbound placeholder on both lanes."""
    if engine_sessions["engine"] == "age":
        statement = (
            f"SELECT * FROM cypher('{engine_sessions['graph']}', $$ RETURN 1 $$, %s) "
            "AS (v agtype) WHERE $missing = 1 AND 'x"
        )
    else:
        statement = "SELECT $missing::int AS v, 'x"
    captured: dict[str, tuple[str, str | None, str]] = {}
    for key in ("bridge", "native"):
        with pytest.raises(VoyagerError) as excinfo:
            engine_sessions[key].execute(statement, {})
        captured[key] = (
            type(excinfo.value).__name__,
            getattr(excinfo.value, "code", None),
            str(excinfo.value),
        )
    assert captured["bridge"] == captured["native"], captured
    assert captured["bridge"][1] == "UNTERMINATED_QUERY_TEXT", captured
    assert captured["bridge"][2].startswith("Unterminated query text: "), captured
    assert "byte offset" in captured["bridge"][2], captured


@pytest.mark.parametrize("statement", ["SELECT 'x", 'SELECT "x', "SELECT /* x"])
def test_live_bridge_native_unterminated_without_parameters_agree(
    engine_sessions: dict[str, Any], statement: str
) -> None:
    captured: dict[str, tuple[str, str | None, str]] = {}
    for key in ("bridge", "native"):
        with pytest.raises(VoyagerError) as excinfo:
            engine_sessions[key].execute(statement)
        captured[key] = (
            type(excinfo.value).__name__,
            getattr(excinfo.value, "code", None),
            str(excinfo.value),
        )
    assert captured["bridge"] == captured["native"], captured
    assert captured["bridge"][1] == "UNTERMINATED_QUERY_TEXT", captured
    assert captured["bridge"][2].startswith("Unterminated query text: "), captured


def test_live_compiled_query_uses_the_same_parameter_path(
    engine_sessions: dict[str, Any],
) -> None:
    """A Voyager-compiled query runs through the bridge and native with the same rows."""
    dialect = "age" if engine_sessions["engine"] == "age" else "sql_pgq"
    person = ZzLex3Person.alias("p")
    compiled = (
        Query.match(person)
        .where(person.id == 3)
        .return_(person.name)
        .compile(dialect, graph_name=engine_sessions["graph"])
    )
    assert compiled.parameters == {"__v0": 3}, compiled.parameters
    for key in ("bridge", "native"):
        rows = engine_sessions[key].execute(compiled).records
        assert rows == [{"name": "n3"}], (key, rows)


def _duckdb_lexical_cases() -> list[Case]:
    return [
        (
            "single-quoted",
            "SELECT '$x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "$x", "v": 3}],
            ["s", "v"],
        ),
        (
            "doubled-single-quote",
            "SELECT 'it''s $x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "it's $x", "v": 3}],
            ["s", "v"],
        ),
        (
            "escape-string",
            r"SELECT E'it\'s $x' AS s, $x::int AS v",
            {"x": 3},
            [{"s": "it's $x", "v": 3}],
            ["s", "v"],
        ),
        (
            "dollar-quote",
            "SELECT $$ $x $$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "tagged-dollar-quote",
            "SELECT $t$ $x $t$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "nested-dollar-quote",
            "SELECT $a$ $b$ $x $b$ $a$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $b$ $x $b$ ", "v": 3}],
            ["s", "v"],
        ),
        (
            "utf8-dollar-quote",
            "SELECT $é$ $x $é$ AS s, $x::int AS v",
            {"x": 3},
            [{"s": " $x ", "v": 3}],
            ["s", "v"],
        ),
        (
            "quoted-identifier",
            'SELECT $x::int AS "$x"',
            {"x": 3},
            [{"$x": 3}],
            ["$x"],
        ),
        (
            "dollar-in-identifier",
            "SELECT 1 AS x$y, $x::int AS v",
            {"x": 3},
            [{"x$y": 1, "v": 3}],
            ["x$y", "v"],
        ),
        (
            "line-comment",
            "SELECT $x::int AS v -- $x",
            {"x": 3},
            [{"v": 3}],
            ["v"],
        ),
        (
            "nested-block-comment",
            "SELECT /* a /* $x */ $x */ $x::int AS v",
            {"x": 3},
            [{"v": 3}],
            ["v"],
        ),
        (
            "percent-before-json",
            "SELECT 5 % 2 AS m, $x::JSON AS j",
            {"x": []},
            [{"m": 1, "j": []}],
            ["m", "j"],
        ),
        (
            "literal-json-cast",
            "SELECT '$x::JSON' AS s, $x AS v",
            {"x": [1, 2]},
            [{"s": "$x::JSON", "v": [1, 2]}],
            ["s", "v"],
        ),
        (
            "literal-graph-table",
            "SELECT 'GRAPH_TABLE $x' AS s, $x AS v",
            {"x": 3},
            [{"s": "GRAPH_TABLE $x", "v": 3}],
            ["s", "v"],
        ),
        (
            "literal-limit",
            "SELECT 'LIMIT $x' AS s, $x::text AS v",
            {"x": "hi"},
            [{"s": "LIMIT $x", "v": "hi"}],
            ["s", "v"],
        ),
    ]


def test_live_duckdb_lexical_cases() -> None:
    """The DuckDB bridge leaves literal and identifier text untouched."""
    duckdb = _require_duckdb()
    con = duckdb.connect(":memory:")
    session = Session(bridge=DuckDbBridge(con), dialect="duckdb")
    try:
        for name, statement, params, expected_rows, expected_columns in _duckdb_lexical_cases():
            rows, columns = _run(session, statement, dict(params))
            assert columns == expected_columns, name
            assert rows == expected_rows, name
    finally:
        session.close()
        con.close()


def test_live_duckdb_pagination_ignores_literal_keywords() -> None:
    """Pagination validation uses DuckDB lexical rules and still rejects real binds."""
    duckdb = _require_duckdb()
    con = duckdb.connect(":memory:")
    session = Session(bridge=DuckDbBridge(con), dialect="duckdb")
    try:
        rows, columns = _run(
            session,
            "SELECT 'LIMIT $x' AS s, $x::text AS v /* OFFSET $x */",
            {"x": "hi"},
        )
        assert rows == [{"s": "LIMIT $x", "v": "hi"}]
        assert columns == ["s", "v"]
        with pytest.raises(ValueError, match=r"Pagination parameter '\$x'"):
            session.execute("SELECT 1 AS v LIMIT $x", {"x": -1})
    finally:
        session.close()
        con.close()


def test_live_duckpgq_graph_table_and_compiled_query() -> None:
    """DuckPGQ interpolates real placeholders but keeps literals, then runs a compiled query."""
    duckdb = _require_duckdb()
    con = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    session: Session | None = None
    graph = ""
    table = ""
    try:
        _require_duckpgq(con)
        con.execute("SET active_grammar_extensions = ['duckpgq']")
        suffix = uuid.uuid4().hex[:8]
        table = f"zz_lex3_duck_person_{suffix}"
        graph = f"zz_lex3_duck_graph_{suffix}"
        con.execute(
            f"CREATE TABLE {table} (id BIGINT PRIMARY KEY, name VARCHAR);"
            f"INSERT INTO {table} VALUES (3, 'n3');"
            f'CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL "ZzLex3Person")'
        )
        bridge = DuckDbBridge(con, graph_name=graph)
        rows = bridge.execute(
            "SELECT 'GRAPH_TABLE $x' AS s, id FROM GRAPH_TABLE "
            f"({graph} MATCH (p:ZzLex3Person) WHERE p.id = $x COLUMNS (p.id AS id))",
            {"x": 3},
        )
        assert rows == [{"s": "GRAPH_TABLE $x", "id": 3}], rows
        rows = bridge.execute(
            f"SELECT * FROM GRAPH_TABLE ({graph} MATCH (p:ZzLex3Person) "
            "WHERE p.id = ANY($ids) COLUMNS (p.id AS id))",
            {"ids": [3]},
        )
        assert rows == [{"id": 3}], rows
        person = ZzLex3Person.alias("p")
        session = Session(bridge=con, dialect="duckpgq", graph_name=graph)
        compiled = (
            Query.match(person)
            .where(person.id == 3)
            .return_(person.name)
            .compile("duckpgq", graph_name=graph)
        )
        assert session.execute(compiled).records == [{"name": "n3"}]
    finally:
        if session is None:
            if graph:
                try:
                    con.execute(f"DROP PROPERTY GRAPH {graph}")
                    con.execute(f"DROP TABLE {table}")
                except Exception:
                    pass
            con.close()
        else:
            session.close()


def test_live_pg19_pagination_ignores_literal_keywords(
    engine_sessions: dict[str, Any],
) -> None:
    """PG19 ignores pagination keywords in literals on bridge and native."""
    if engine_sessions["engine"] != "pg19":
        pytest.skip("PostgreSQL 19 only")
    for key in ("bridge", "native"):
        rows, columns = _run(
            engine_sessions[key],
            "SELECT 'LIMIT $x' AS s, $x::text AS v -- OFFSET $x",
            {"x": "hi"},
        )
        assert rows == [{"s": "LIMIT $x", "v": "hi"}], (key, rows)
        assert columns == ["s", "v"], (key, columns)
        with pytest.raises(ValueError, match=r"Pagination parameter '\$l'"):
            engine_sessions[key].execute("SELECT 1 AS v LIMIT $l", {"l": -1})
