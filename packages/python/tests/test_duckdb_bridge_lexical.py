"""DuckDB and DuckPGQ bridge scanning follows DuckDB lexical rules.

The same cases run through the Rust analysis helper and through a real in-memory
DuckDB connection, so a regression in statement classification, JSON-cast
detection, placeholder interpolation, or multi-statement detection fails here.
"""

from __future__ import annotations

import json
import os
import uuid
from typing import Any
from unittest.mock import MagicMock, patch

import pytest
from voyager_ogm._voyager_rs import (
    duckdb_analyze_statement,
    duckdb_has_multiple_statements,
)
from voyager_ogm.bridge import DuckDbBridge
from voyager_ogm.errors import VoyagerError

PARAMS = {"x": 3}


@pytest.mark.parametrize(
    ("statement", "params", "expected"),
    [
        ("SELECT '$x' AS s, $x::int AS v", PARAMS, [{"s": "$x", "v": 3}]),
        ("SELECT 'it''s $x' AS s, $x::int AS v", PARAMS, [{"s": "it's $x", "v": 3}]),
        (r"SELECT E'it\'s $x' AS s, $x::int AS v", PARAMS, [{"s": "it's $x", "v": 3}]),
        ("SELECT $$ $x $$ AS s, $x::int AS v", PARAMS, [{"s": " $x ", "v": 3}]),
        ("SELECT $t$ $x $t$ AS s, $x::int AS v", PARAMS, [{"s": " $x ", "v": 3}]),
        (
            "SELECT $a$ $b$ $x $b$ $a$ AS s, $x::int AS v",
            PARAMS,
            [{"s": " $b$ $x $b$ ", "v": 3}],
        ),
        ("SELECT $é$ $x $é$ AS s, $x::int AS v", PARAMS, [{"s": " $x ", "v": 3}]),
        ('SELECT $x::int AS "$x"', PARAMS, [{"$x": 3}]),
        ('SELECT $x::int AS "a""$x"', PARAMS, [{'a"$x': 3}]),
        (
            "SELECT 1 AS x$y, $x::int AS v",
            PARAMS,
            [{"x$y": 1, "v": 3}],
        ),
        ("SELECT $x::int AS v -- $x", PARAMS, [{"v": 3}]),
        ("SELECT /* a /* $x */ $x */ $x::int AS v", PARAMS, [{"v": 3}]),
        ("SELECT 5 % 2 AS m, $x::JSON AS j", {"x": []}, [{"m": 1, "j": []}]),
        (
            "SELECT '$x::JSON' AS s, $x AS v",
            {"x": [1, 2]},
            [{"s": "$x::JSON", "v": [1, 2]}],
        ),
        (
            "SELECT 'GRAPH_TABLE $x' AS s, $x AS v",
            PARAMS,
            [{"s": "GRAPH_TABLE $x", "v": 3}],
        ),
        (
            "SELECT 'LIMIT $x' AS s, $x::text AS v",
            {"x": "hi"},
            [{"s": "LIMIT $x", "v": "hi"}],
        ),
    ],
)
def test_duckdb_bridge_keeps_literal_and_identifier_text(
    statement: str, params: dict[str, object], expected: list[dict[str, object]]
) -> None:
    """Parameters bind outside strings, identifiers, and comments only."""
    duckdb = pytest.importorskip("duckdb")
    bridge = DuckDbBridge(duckdb.connect(":memory:"))
    try:
        assert bridge.execute(statement, params) == expected
    finally:
        bridge.close()


@pytest.mark.parametrize(
    ("statement", "params", "expected"),
    [
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id = ANY($ids) COLUMNS (n.id))",
            {"ids": [1, 2]},
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id IN (1, 2) COLUMNS (n.id))",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id <> ALL($ids) COLUMNS (n.id))",
            {"ids": [1, 2]},
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id NOT IN (1, 2) COLUMNS (n.id))",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id = ANY($ids) COLUMNS (n.id))",
            {"ids": []},
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id IN (NULL) AND FALSE "
            "COLUMNS (n.id))",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id <> ALL($ids) COLUMNS (n.id))",
            {"ids": []},
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id IN (NULL) OR TRUE COLUMNS (n.id))",
        ),
        (
            "SELECT * FROM graph_table (g MATCH (n:p) WHERE n.id >= ANY($ids) COLUMNS (n.id))",
            {"ids": [1, 2]},
            "SELECT * FROM graph_table (g MATCH (n:p) WHERE n.id >= ANY([1, 2]) COLUMNS (n.id))",
        ),
    ],
)
def test_duckpgq_membership_rewrites_keep_their_old_shape(
    statement: str, params: dict[str, object], expected: str
) -> None:
    """ANY/ALL list rewrites and the comparison-operator exception are unchanged."""
    bridge = DuckDbBridge(MagicMock())
    formatted, remaining = bridge._format_pgq_statement(statement, params)
    assert formatted == expected
    assert remaining == {}


def test_duckpgq_format_ignores_literals_and_rewrites_real_placeholders() -> None:
    """A literal ``GRAPH_TABLE $x`` stays text while the real parameter binds."""
    bridge = DuckDbBridge(MagicMock())
    statement = (
        "SELECT 'GRAPH_TABLE $x' AS s, n.id FROM GRAPH_TABLE "
        "(g MATCH (n:p) WHERE n.name = '$x' AND n.id = $x COLUMNS (n.id))"
    )
    formatted, remaining = bridge._format_pgq_statement(statement, {"x": 3})
    assert formatted == (
        "SELECT 'GRAPH_TABLE $x' AS s, n.id FROM GRAPH_TABLE "
        "(g MATCH (n:p) WHERE n.name = '$x' AND n.id = 3 COLUMNS (n.id))"
    )
    assert remaining == {}


def test_plain_statement_with_literal_graph_table_is_not_interpolated() -> None:
    """A literal alone must not send plain SQL down the DuckPGQ interpolation path."""
    bridge = DuckDbBridge(MagicMock())
    statement = "SELECT 'GRAPH_TABLE $x' AS s, $x AS v"
    assert bridge._format_pgq_statement(statement, {"x": 3}) == (statement, {"x": 3})


def test_duckdb_analysis_keeps_classification_out_of_literals() -> None:
    """Keywords inside literals, identifiers, dollar quotes, and comments do not route."""
    cases = [
        "SELECT 'INTERVAL' AS s",
        'SELECT 1 AS "UNION"',
        "SELECT 1 -- GRAPH_TABLE",
        "SELECT 1 /* PROPERTY GRAPH */",
        "SELECT $$ GRAPH_TABLE $$ AS s",
        "SELECT 'JSON' AS s",
    ]
    for statement in cases:
        info = duckdb_analyze_statement(statement)
        assert not info.needs_duckpgq, statement
        assert not info.has_graph_table, statement
        assert not info.needs_relation, statement

    graph = duckdb_analyze_statement("SELECT * FROM GRAPH_TABLE (g MATCH (n:p) COLUMNS (n.id))")
    assert graph.needs_duckpgq
    assert graph.has_graph_table
    assert graph.needs_relation


def test_duckdb_ensure_duckpgq_ignores_literal_graph_table_text() -> None:
    """Only a real ``GRAPH_TABLE`` token loads the extension."""
    bridge = DuckDbBridge(MagicMock())
    with patch.object(bridge, "ensure_duckpgq", wraps=bridge.ensure_duckpgq) as ensure:
        bridge._ensure_duckpgq_for_statement("SELECT 'GRAPH_TABLE' AS s")
        ensure.assert_not_called()
        bridge._ensure_duckpgq_for_statement(
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) COLUMNS (n.id))"
        )
        ensure.assert_called_once()


@pytest.mark.parametrize(
    ("statement", "expected", "needs_relation"),
    [
        ("SELECT 1", False, False),
        ("SELECT ';' AS s", False, False),
        ("SELECT $$a; b$$ AS s", False, False),
        ("SELECT 1 -- a;b", False, False),
        ("SELECT 1 /* ; */", False, False),
        ("SELECT 1;", False, False),
        ("SELECT 1; SELECT 2", True, True),
        ("COMMIT; INSERT INTO t VALUES (1)", True, True),
        (r"SELECT 'a\' ; SELECT 2", True, True),
        ("SELECT $tag$a; b$tag$; SELECT 2", True, True),
        ("INSERT INTO t VALUES (1) RETURNING id", False, True),
    ],
)
def test_duckdb_multiple_statement_detection(
    statement: str, expected: bool, needs_relation: bool
) -> None:
    """Multi-statement and ``RETURNING`` SQL route to the relation path."""
    from voyager_ogm.bridges.duckdb import _statement_needs_relation

    assert duckdb_has_multiple_statements(statement) is expected
    assert duckdb_analyze_statement(statement).has_multiple_statements is expected
    assert _statement_needs_relation(statement) is needs_relation


@pytest.mark.parametrize(
    "statement",
    ["SELECT 'x", 'SELECT "x', "SELECT /* x", "SELECT $tag$ x"],
)
def test_duckdb_unterminated_text_fails_with_a_coded_error(statement: str) -> None:
    """Unterminated input is refused client-side as ``UNTERMINATED_QUERY_TEXT``."""
    duckdb = pytest.importorskip("duckdb")
    bridge = DuckDbBridge(duckdb.connect(":memory:"))
    try:
        with pytest.raises(VoyagerError) as excinfo:
            bridge.execute(statement)
    finally:
        bridge.close()
    error = excinfo.value
    assert error.code == "UNTERMINATED_QUERY_TEXT"
    assert str(error).startswith("Unterminated query text: ")
    assert "byte offset" in str(error)
    assert error.context["backend"] == "bridge"
    assert error.context["engine"] == "duckdb"


# The GRAPH_TABLE interpolation path splices every real placeholder, so each row
# of the lexical matrix must be exercised in a statement that really contains
# that token. A plain SQL row only covers routing and JSON classification.
GRAPH_TABLE_CASES: list[tuple[str, str, dict[str, Any], str]] = [
    (
        "single-quoted",
        "SELECT '$x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT '$x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "doubled-single-quote",
        "SELECT 'it''s $x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT 'it''s $x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "escape-string",
        r"SELECT E'it\'s $x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        r"SELECT E'it\'s $x' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "untagged-dollar-quote",
        "SELECT $$ $x $$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT $$ $x $$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "tagged-dollar-quote",
        "SELECT $t$ $x $t$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT $t$ $x $t$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "nested-dollar-quote",
        "SELECT $a$ $b$ $x $b$ $a$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT $a$ $b$ $x $b$ $a$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "utf8-dollar-quote",
        "SELECT $é$ $x $é$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT $é$ $x $é$ AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "quoted-identifier",
        'SELECT 1 AS "$x", id FROM GRAPH_TABLE ({graph} MATCH (n:P) '
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        'SELECT 1 AS "$x", id FROM GRAPH_TABLE ({graph} MATCH (n:P) '
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "doubled-quote-identifier",
        'SELECT 1 AS "a""$x", id FROM GRAPH_TABLE ({graph} MATCH (n:P) '
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        'SELECT 1 AS "a""$x", id FROM GRAPH_TABLE ({graph} MATCH (n:P) '
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "dollar-in-identifier",
        "SELECT 1 AS x$y, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT 1 AS x$y, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "line-comment",
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x -- $x\nCOLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 -- $x\nCOLUMNS (n.id AS id))",
    ),
    (
        "nested-block-comment",
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x /* a /* $x */ $x */ COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 /* a /* $x */ $x */ COLUMNS (n.id AS id))",
    ),
    (
        "literal-cypher",
        "SELECT 'cypher(' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT 'cypher(' AS s, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "percent-before-json-cast",
        "SELECT 5 % 2 AS m, $x::JSON AS j, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 1 COLUMNS (n.id AS id))",
        {"x": [1, 2]},
        "SELECT 5 % 2 AS m, [1, 2]::JSON AS j, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 1 COLUMNS (n.id AS id))",
    ),
    (
        "literal-json-cast",
        "SELECT '$x::JSON' AS s, $x::JSON AS j, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 1 COLUMNS (n.id AS id))",
        {"x": [1, 2]},
        "SELECT '$x::JSON' AS s, [1, 2]::JSON AS j, id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 1 COLUMNS (n.id AS id))",
    ),
    (
        "repeated-parameter",
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = $x OR n.id = $x COLUMNS (n.id AS id))",
        {"x": 2},
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) "
        "WHERE n.id = 2 OR n.id = 2 COLUMNS (n.id AS id))",
    ),
    (
        "positional-dollar-parameter",
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) WHERE n.id = $1 COLUMNS (n.id AS id))",
        {"1": 2},
        "SELECT id FROM GRAPH_TABLE ({graph} MATCH (n:P) WHERE n.id = 2 COLUMNS (n.id AS id))",
    ),
]


@pytest.mark.parametrize(
    ("name", "statement", "params", "expected"),
    GRAPH_TABLE_CASES,
    ids=[case[0] for case in GRAPH_TABLE_CASES],
)
def test_duckpgq_graph_table_interpolation_splices_only_real_placeholders(
    name: str,
    statement: str,
    params: dict[str, Any],
    expected: str,
) -> None:
    """Every matrix row splices only the placeholder tokens in a GRAPH_TABLE text."""
    bridge = DuckDbBridge(MagicMock())
    formatted, remaining = bridge._format_pgq_statement(statement.format(graph="g"), dict(params))
    assert formatted == expected.format(graph="g"), name
    assert remaining == {}, name


def test_duckpgq_sequence_parameters_keep_the_native_binding_path() -> None:
    """A positional parameter sequence has no named placeholder to splice."""
    bridge = DuckDbBridge(MagicMock())
    statement = "SELECT id FROM GRAPH_TABLE (g MATCH (n:P) WHERE n.id = ? COLUMNS (n.id AS id))"
    assert bridge._format_pgq_statement(statement, [2]) == (statement, [2])


def _normalise_value(value: Any) -> Any:
    """Renders JSON values the same way whether returned as text or decoded."""
    if isinstance(value, (dict, list)):
        return json.dumps(value, sort_keys=True, default=str)
    if isinstance(value, str) and value[:1] in "[{":
        try:
            return json.dumps(json.loads(value), sort_keys=True)
        except ValueError:
            return value
    return value


def _normalise_row(row: dict[str, Any]) -> dict[str, Any]:
    return {key: _normalise_value(value) for key, value in row.items()}


@pytest.fixture(scope="module")
def duckpgq_connection() -> Any:
    """An embedded DuckDB connection with a tiny DuckPGQ property graph."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD 'duckpgq'")
    except Exception as exc:
        con.close()
        message = f"DuckPGQ extension could not be loaded: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)
    con.execute("SET active_grammar_extensions = ['duckpgq']")
    suffix = uuid.uuid4().hex[:8]
    table = f"zz_lex3_duck_person_{suffix}"
    graph = f"zz_lex3_duck_graph_{suffix}"
    con.execute(f"CREATE TABLE {table} (id BIGINT PRIMARY KEY, name VARCHAR)")
    con.execute(f"INSERT INTO {table} VALUES (1, 'n1'), (2, 'n2'), (3, 'n3')")
    con.execute(f'CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL "P")')
    try:
        yield con, graph
    finally:
        for cleanup in (f"DROP PROPERTY GRAPH {graph}", f"DROP TABLE {table}"):
            try:
                con.execute(cleanup)
            except Exception:
                pass
        con.close()


@pytest.mark.parametrize(
    ("name", "statement", "params", "expected"),
    GRAPH_TABLE_CASES,
    ids=[case[0] for case in GRAPH_TABLE_CASES],
)
def test_duckpgq_graph_table_interpolation_matches_raw_duckdb(
    duckpgq_connection: Any,
    name: str,
    statement: str,
    params: dict[str, Any],
    expected: str,
) -> None:
    """The spliced text the bridge sends runs identically through raw DuckDB."""
    con, graph = duckpgq_connection
    statement_text = statement.format(graph=graph)
    bridge = DuckDbBridge(con, graph_name=graph)
    formatted, remaining = bridge._format_pgq_statement(statement_text, dict(params))
    assert formatted == expected.format(graph=graph), name
    raw = con.execute(formatted, remaining or None)
    columns = [description[0] for description in raw.description]
    raw_rows = [dict(zip(columns, row, strict=True)) for row in raw.fetchall()]
    bridged_rows = bridge.execute(statement_text, dict(params))
    assert [_normalise_row(row) for row in bridged_rows] == [
        _normalise_row(row) for row in raw_rows
    ], name
