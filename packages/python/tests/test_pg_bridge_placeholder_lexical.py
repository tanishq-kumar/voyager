"""Offline lexical parity tests for PostgreSQL bridge placeholder rewriting.

Each case exercises the Rust ``rewrite_pg_placeholders`` helper directly and the
``PostgresBridge._format_pgq_statement`` path that wraps it, so a regression in
either the lexer or the bridge is caught without a database.
"""

from __future__ import annotations

import importlib
import threading
from typing import Any

import pytest
from pg_multi_statement_cases import MULTI_STATEMENT_CASES
from voyager_ogm import Json
from voyager_ogm._voyager_rs import (
    ensure_pg_statement_terminated,
    pg_has_multiple_statements,
    rewrite_pg_placeholders,
)
from voyager_ogm.bridge import PostgresBridge
from voyager_ogm.bridges import postgres as postgres_bridge
from voyager_ogm.bridges.postgres import (
    _PG_FORMAT_CACHE_LIMIT,
    _execute_read_only_statement,
    _pg_standard_conforming_strings,
)
from voyager_ogm.errors import VoyagerError

Jsonb: Any = None
try:
    Jsonb = importlib.import_module("psycopg.types.json").Jsonb
except ImportError:  # pragma: no cover - psycopg is a test dependency
    pass

PARAMS = {"x": 3}


def _bridge(standard_conforming_strings: bool = True) -> PostgresBridge:
    conn = _FakeConnection(standard_conforming_strings)
    return PostgresBridge(conn)


class _FakeInfo:
    def __init__(self, standard_conforming_strings: bool) -> None:
        self._scs = standard_conforming_strings

    def parameter_status(self, name: str) -> str | None:
        if name == "standard_conforming_strings":
            return "on" if self._scs else "off"
        return None


class _FakeCursor:
    def __init__(self, conn: _FakeConnection) -> None:
        self.conn = conn

    def __enter__(self) -> _FakeCursor:
        return self

    def __exit__(self, *exc: object) -> None:
        return None

    def execute(self, statement: str, params: object = None) -> None:
        self.conn.statements.append(statement)

    def fetchone(self) -> None:
        return None


class _FakeConnection:
    def __init__(self, standard_conforming_strings: bool = True) -> None:
        self.info = _FakeInfo(standard_conforming_strings)
        self._voyager_age_initialized = False
        self.statements: list[str] = []

    def cursor(self) -> _FakeCursor:
        return _FakeCursor(self)


@pytest.mark.parametrize(
    ("statement", "expected"),
    [
        ("SELECT '$x' AS s, $x::int AS v", "SELECT '$x' AS s, %s::int AS v"),
        ("SELECT 'it''s $x' AS s, $x::int AS v", "SELECT 'it''s $x' AS s, %s::int AS v"),
        (r"SELECT E'it\'s $x' AS s, $x::int AS v", r"SELECT E'it\'s $x' AS s, %s::int AS v"),
        (r"SELECT U&'$x' AS s, $x::int AS v", r"SELECT U&'$x' AS s, %s::int AS v"),
        ("SELECT $$ $x $$ AS s, $x::int AS v", "SELECT $$ $x $$ AS s, %s::int AS v"),
        ("SELECT $t$ $x $t$ AS s, $x::int AS v", "SELECT $t$ $x $t$ AS s, %s::int AS v"),
        (
            "SELECT $a$ $b$ $x $b$ $a$ AS s, $x::int AS v",
            "SELECT $a$ $b$ $x $b$ $a$ AS s, %s::int AS v",
        ),
        ("SELECT $é$ $x $é$ AS s, $x::int AS v", "SELECT $é$ $x $é$ AS s, %s::int AS v"),
        ('SELECT $x::int AS "$x"', 'SELECT %s::int AS "$x"'),
        ('SELECT $x::int AS "a""$x"', 'SELECT %s::int AS "a""$x"'),
        ("SELECT 1 AS x$y, $x::int AS v", "SELECT 1 AS x$y, %s::int AS v"),
        ("SELECT $x::int AS v -- $x", "SELECT %s::int AS v -- $x"),
        (
            "SELECT /* a /* $x */ $x */ $x::int AS v",
            "SELECT /* a /* $x */ $x */ %s::int AS v",
        ),
        ("SELECT '$x::JSON' AS s, $x AS v", "SELECT '$x::JSON' AS s, %s AS v"),
        ("SELECT 'cypher(' AS s, $x::int AS v", "SELECT 'cypher(' AS s, %s::int AS v"),
    ],
)
def test_placeholder_rewriting_skips_literals_comments_and_identifiers(
    statement: str, expected: str
) -> None:
    mode, rewritten, bound = rewrite_pg_placeholders(statement, PARAMS)
    assert mode == "named"
    assert rewritten == expected
    assert bound == [("x", False)]


def test_percent_before_json_cast_sets_force_json_without_shifting_offsets() -> None:
    mode, rewritten, bound = rewrite_pg_placeholders("SELECT 5 % 2 AS m, $v::jsonb AS j", {"v": []})
    assert mode == "named"
    assert rewritten == "SELECT 5 %% 2 AS m, %s::jsonb AS j"
    assert bound == [("v", True)]

    formatted, ordered = _bridge()._format_pgq_statement(
        "SELECT 5 % 2 AS m, $v::jsonb AS j", {"v": []}
    )
    assert formatted == "SELECT 5 %% 2 AS m, %s::jsonb AS j"
    assert ordered[0].obj == []


def test_literal_cypher_text_never_enters_age_mode() -> None:
    conn = _FakeConnection()
    bridge = PostgresBridge(conn)
    formatted, ordered = bridge._format_pgq_statement("SELECT 'cypher(' AS s, $x::int AS v", PARAMS)
    assert formatted == "SELECT 'cypher(' AS s, %s::int AS v"
    assert ordered == [3]
    assert conn._voyager_age_initialized is False
    assert not any(statement.startswith("LOAD 'age'") for statement in conn.statements)


def test_dollar_inside_unquoted_identifier_is_not_a_placeholder() -> None:
    formatted, ordered = _bridge()._format_pgq_statement(
        "SELECT 1 AS x$y, $x::int AS v", {"x": 3, "y": 99}
    )
    assert formatted == "SELECT 1 AS x$y, %s::int AS v"
    assert ordered == [3]


def test_standard_conforming_strings_off_keeps_backslash_escaped_literal() -> None:
    statement = r"SELECT '\' $x' AS s, $x::int AS v"
    mode, rewritten, bound = rewrite_pg_placeholders(statement, PARAMS, False)
    assert mode == "named"
    assert rewritten == r"SELECT '\' $x' AS s, %s::int AS v"
    assert bound == [("x", False)]

    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders(statement, PARAMS, True)
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"


def test_age_percent_escaping_handles_nested_comments_escape_strings_and_unicode_tags() -> None:
    statement = (
        "SELECT /* outer /* %s */ */ E'\\' %s', $é$ %s $é$, * "
        "FROM ag_catalog.cypher('g', $$ RETURN '$x', $x % 2 $$, %s) AS (s agtype, v agtype)"
    )
    mode, rewritten, bound = rewrite_pg_placeholders(statement, {"x": 3})
    assert mode == "age"
    assert bound == []
    assert "/* outer /* %%s */ */" in rewritten
    assert "E'\\' %%s'" in rewritten
    assert "$é$ %%s $é$" in rewritten
    assert "'$x'" in rewritten
    assert "$x %% 2" in rewritten
    assert rewritten.endswith(", %s) AS (s agtype, v agtype)")


def test_quoted_cypher_does_not_trigger_age_percent_escaping() -> None:
    mode, rewritten, _bound = rewrite_pg_placeholders(
        "SELECT 'cypher(' AS s, 100 % $x AS v", {"x": 3}
    )
    assert mode == "named"
    assert rewritten == "SELECT 'cypher(' AS s, 100 %% %s AS v"


def test_quoted_ag_catalog_schema_is_still_an_age_call() -> None:
    statement = "SELECT * FROM \"ag_catalog\".cypher('g', $$ RETURN 100 % $x $$, %s) AS (v agtype)"
    mode, rewritten, bound = rewrite_pg_placeholders(statement, {"x": 3})
    assert mode == "age"
    assert bound == []
    assert "100 %% $x" in rewritten
    assert rewritten.endswith(", %s) AS (v agtype)")

    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders(
            "SELECT * FROM \"other_schema\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            {},
        )
    assert excinfo.value.code == "INVALID_INPUT"
    assert "ag_catalog" in str(excinfo.value)


def test_json_cast_detection_skips_comments() -> None:
    mode, _rewritten, bound = rewrite_pg_placeholders("SELECT $v /* c */ :: jsonb AS j", {"v": []})
    assert mode == "named"
    assert bound == [("v", True)]

    formatted, ordered = _bridge()._format_pgq_statement(
        "SELECT $v /* c */ :: jsonb AS j", {"v": []}
    )
    assert formatted == "SELECT %s /* c */ :: jsonb AS j"
    assert ordered[0].obj == []


def test_repeated_placeholder_encodes_each_occurrence() -> None:
    # The bridge binds per occurrence: a repeated name with different casts keeps
    # its own JSON decision instead of reusing the first occurrence.
    formatted, ordered = _bridge()._format_pgq_statement(
        "SELECT $x AS a, $x::jsonb AS b", {"x": []}
    )
    assert formatted == "SELECT %s AS a, %s::jsonb AS b"
    assert ordered[0] == []
    assert ordered[1].obj == []


def test_positional_placeholder_with_named_map_raises_invalid_input() -> None:
    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders("SELECT $1::int AS v", {"1": 3})
    assert excinfo.value.code == "INVALID_INPUT"
    assert isinstance(excinfo.value, ValueError)
    assert str(excinfo.value).startswith("Invalid parameter name: ")
    assert "$1" in str(excinfo.value)


def test_missing_named_placeholder_raises_invalid_input() -> None:
    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders("SELECT $missing::int AS v, $x::int AS w", PARAMS)
    assert excinfo.value.code == "INVALID_INPUT"
    assert str(excinfo.value).startswith("Invalid parameter name: ")
    assert "$missing" in str(excinfo.value)


@pytest.mark.parametrize(
    "statement",
    [
        "SELECT 'x",
        "SELECT $tag$ x",
        "SELECT /* x",
        "SELECT cypher('g', $$ x $$, %s), 'x",
    ],
)
@pytest.mark.parametrize("parameters", [PARAMS, {}, None])
def test_unterminated_input_fails_closed(statement: str, parameters: dict[str, int] | None) -> None:
    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders(statement, parameters or {})
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"
    assert str(excinfo.value).startswith("Unterminated query text: ")
    assert "unterminated" in str(excinfo.value)


@pytest.mark.parametrize("statement", ["SELECT 'x", 'SELECT "x', "SELECT /* x"])
def test_unterminated_input_fails_closed_through_format_pgq_statement(statement: str) -> None:
    with pytest.raises(VoyagerError) as excinfo:
        _bridge()._format_pgq_statement(statement, {})
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"
    assert str(excinfo.value).startswith("Unterminated query text: ")


def test_ensure_pg_statement_terminated_reports_the_native_error() -> None:
    assert ensure_pg_statement_terminated("SELECT 1") is None
    with pytest.raises(VoyagerError) as excinfo:
        ensure_pg_statement_terminated("SELECT 'x")
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"
    assert str(excinfo.value) == (
        "Unterminated query text: unterminated string literal in query text at byte offset "
        "7 (syntax error); the statement is refused before it is sent because it cannot "
        "be classified safely"
    )


class _LegacyGuardCursor:
    def __init__(self) -> None:
        self.statements: list[str] = []

    def execute(self, statement: str, params: object = None) -> None:
        self.statements.append(statement)


class _LegacyGuardConnection:
    """psycopg2-shaped connection: no ``pgconn``, only parameter status."""

    def __init__(self) -> None:
        self.info = _FakeInfo(True)


def test_legacy_read_only_guard_reports_unterminated_not_multi_statement() -> None:
    conn = _LegacyGuardConnection()
    cursor = _LegacyGuardCursor()
    with pytest.raises(VoyagerError) as excinfo:
        _execute_read_only_statement(conn, cursor, "SELECT 'x", None)
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"
    assert str(excinfo.value).startswith("Unterminated query text: ")
    assert cursor.statements == []


def test_legacy_read_only_guard_still_rejects_multiple_statements() -> None:
    conn = _LegacyGuardConnection()
    cursor = _LegacyGuardCursor()
    with pytest.raises(VoyagerError) as excinfo:
        _execute_read_only_statement(conn, cursor, "CREATE TABLE t (n int); DROP TABLE t", None)
    assert excinfo.value.code == "READ_ONLY_VIOLATION"
    assert cursor.statements == []


@pytest.mark.parametrize(
    ("statement", "expected"),
    MULTI_STATEMENT_CASES,
)
def test_pg_has_multiple_statements_matches_postgres_lexical_rules(
    statement: str, expected: bool
) -> None:
    assert pg_has_multiple_statements(statement) is expected


def test_pg_has_multiple_statements_honours_standard_conforming_strings() -> None:
    statement = r"SELECT '\'; INSERT INTO t VALUES (1); --'"
    assert pg_has_multiple_statements(statement, True) is True
    assert pg_has_multiple_statements(statement, False) is False


def test_age_statement_refuses_named_and_positional_placeholders_outside_body() -> None:
    age = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)"
    with pytest.raises(VoyagerError) as missing:
        rewrite_pg_placeholders(f"{age} WHERE $missing = 1", {})
    assert missing.value.code == "INVALID_INPUT"
    assert "$missing" in str(missing.value)
    assert str(missing.value).startswith("Invalid parameter name: ")

    with pytest.raises(VoyagerError) as outside:
        rewrite_pg_placeholders(f"{age} WHERE $x = 1", {"x": 1})
    assert outside.value.code == "INVALID_INPUT"
    assert "outside its dollar-quoted cypher(...) body" in str(outside.value)

    with pytest.raises(VoyagerError) as positional:
        rewrite_pg_placeholders(f"{age} WHERE $1 = 1", {"1": 1})
    assert positional.value.code == "INVALID_INPUT"
    assert "$1" in str(positional.value)

    # A name inside the dollar-quoted Cypher body is agtype text, not a SQL
    # placeholder, so the same statement without an outer reference is valid.
    mode, _rewritten, bound = rewrite_pg_placeholders(age, {})
    assert mode == "age"
    assert bound == []


def test_cypher_qualified_by_another_schema_is_refused_with_a_coded_error() -> None:
    for statement in [
        "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
        "SELECT * FROM \"other_schema\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
    ]:
        with pytest.raises(VoyagerError) as excinfo:
            rewrite_pg_placeholders(statement, {})
        assert excinfo.value.code == "INVALID_INPUT"
        assert "ag_catalog" in str(excinfo.value)
        assert str(excinfo.value).startswith("Invalid parameter name: ")


def test_bridge_lexical_errors_report_the_bridge_backend_and_engine() -> None:
    with pytest.raises(VoyagerError) as excinfo:
        rewrite_pg_placeholders("SELECT 'x", {})
    assert excinfo.value.context["backend"] == "bridge"
    assert excinfo.value.context["engine"] == "postgres"

    age_bridge = PostgresBridge(_FakeConnection(), dialect="age")
    with pytest.raises(VoyagerError) as age_excinfo:
        age_bridge._format_pgq_statement("SELECT 'x", {})
    assert age_excinfo.value.context["backend"] == "bridge"
    assert age_excinfo.value.context["engine"] == "age"

    with pytest.raises(VoyagerError) as guard_excinfo:
        _execute_read_only_statement(
            _LegacyGuardConnection(), _LegacyGuardCursor(), "SELECT 'x", None, engine="age"
        )
    assert guard_excinfo.value.context["engine"] == "age"


def test_standard_conforming_strings_falls_back_when_the_cached_getter_raises() -> None:
    conn = _FakeConnection(standard_conforming_strings=False)

    def broken_getter(_name: str) -> str:
        raise RuntimeError("connection closed")

    conn._voyager_scs_getter = broken_getter
    assert _pg_standard_conforming_strings(conn) is False


def test_rewrite_cache_reuses_values_but_rechecks_the_key_set() -> None:
    bridge = _bridge()
    statement = "SELECT $x::int AS a, $y::int AS b"
    first_stmt, first = bridge._format_pgq_statement(statement, {"x": 1, "y": 2})
    assert first == [1, 2]

    # Same text and same names, different values: the values are re-read.
    second_stmt, second = bridge._format_pgq_statement(statement, {"x": 10, "y": 20})
    assert second == [10, 20]
    assert second_stmt is first_stmt

    # A referenced name that disappears must still raise the coded error.
    with pytest.raises(VoyagerError) as excinfo:
        bridge._format_pgq_statement(statement, {"x": 1})
    assert excinfo.value.code == "INVALID_INPUT"
    assert "$y" in str(excinfo.value)

    # A different key set does not create a second cache entry.
    assert len(bridge._pg_format_cache) == 1


def test_rewrite_cache_key_includes_standard_conforming_strings() -> None:
    conn = _FakeConnection(standard_conforming_strings=True)
    bridge = PostgresBridge(conn)
    statement = r"SELECT '\' $x' AS s, $x::int AS v"

    with pytest.raises(VoyagerError) as excinfo:
        bridge._format_pgq_statement(statement, {"x": 1})
    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"

    conn.info._scs = False
    formatted, ordered = bridge._format_pgq_statement(statement, {"x": 1})
    assert formatted == r"SELECT '\' $x' AS s, %s::int AS v"
    assert ordered == [1]
    assert (statement, False) in bridge._pg_format_cache

    conn.info._scs = True
    with pytest.raises(VoyagerError) as again:
        bridge._format_pgq_statement(statement, {"x": 1})
    assert again.value.code == "UNTERMINATED_QUERY_TEXT"


def test_rewrite_cache_never_stores_errors() -> None:
    bridge = _bridge()
    with pytest.raises(VoyagerError):
        bridge._format_pgq_statement("SELECT $missing::int AS v", {})
    assert bridge._pg_format_cache == {}

    with pytest.raises(VoyagerError):
        bridge._format_pgq_statement("SELECT 'x", {})
    assert bridge._pg_format_cache == {}

    formatted, ordered = bridge._format_pgq_statement("SELECT $x::int AS v", {"x": 1})
    assert formatted == "SELECT %s::int AS v"
    assert ordered == [1]
    assert len(bridge._pg_format_cache) == 1


def test_rewrite_cache_reuses_one_entry_with_unused_parameter_keys() -> None:
    bridge = _bridge()
    statement = "SELECT $x::int AS v"
    assert bridge._format_pgq_statement(statement, {"x": 1})[1] == [1]
    unused = {f"unused_{index}": index for index in range(1000)}
    formatted, ordered = bridge._format_pgq_statement(statement, {"x": 2, **unused})
    assert formatted == "SELECT %s::int AS v"
    assert ordered == [2]
    # A hit is one entry keyed by the statement, not one entry per key set.
    assert len(bridge._pg_format_cache) == 1


@pytest.mark.skipif(Jsonb is None, reason="psycopg is not installed")
def test_rewrite_cache_hit_keeps_json_encoding_for_casts_mappings_and_markers(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bridge = _bridge()
    calls = 0
    rewrite = postgres_bridge.rewrite_pg_placeholders

    def counting_rewrite(*args: Any, **kwargs: Any) -> Any:
        nonlocal calls
        calls += 1
        return rewrite(*args, **kwargs)

    monkeypatch.setattr(postgres_bridge, "rewrite_pg_placeholders", counting_rewrite)
    cases = [
        ("empty-list", [], []),
        ("mapping", {"a": 1}, {"a": 1}),
        ("json-marker", Json([1]), [1]),
    ]
    for label, value, expected in cases:
        statement = f"SELECT $v::jsonb AS v /* {label} */"
        formatted, first = bridge._format_pgq_statement(statement, {"v": value})
        assert formatted == f"SELECT %s::jsonb AS v /* {label} */"
        assert isinstance(first[0], Jsonb)
        assert first[0].obj == expected
        assert calls == len(bridge._pg_format_cache)

        # The second call is a cache hit: no rewrite, same bound JSON.
        calls_before = calls
        _, second = bridge._format_pgq_statement(statement, {"v": value})
        assert calls == calls_before
        assert isinstance(second[0], Jsonb)
        assert second[0].obj == expected


def test_rewrite_cache_evicts_at_the_limit() -> None:
    bridge = _bridge()
    statements = [
        f"SELECT $x::int AS v /* {index} */" for index in range(_PG_FORMAT_CACHE_LIMIT + 5)
    ]
    for index, statement in enumerate(statements):
        bridge._format_pgq_statement(statement, {"x": index})
    assert len(bridge._pg_format_cache) <= _PG_FORMAT_CACHE_LIMIT
    assert (statements[0], True) not in bridge._pg_format_cache
    assert (statements[-1], True) in bridge._pg_format_cache


def test_rewrite_cache_is_thread_safe() -> None:
    bridge = _bridge()
    failures: list[BaseException] = []

    def worker(thread_id: int) -> None:
        statement = f"SELECT $x::int AS v /* thread {thread_id} */"
        try:
            for value in range(200):
                formatted, ordered = bridge._format_pgq_statement(
                    statement, {"x": value, "unused": value}
                )
                assert formatted == f"SELECT %s::int AS v /* thread {thread_id} */"
                assert ordered == [value]
        except BaseException as exc:  # pragma: no cover - re-raised below
            failures.append(exc)

    threads = [threading.Thread(target=worker, args=(index,)) for index in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert failures == []
    assert len(bridge._pg_format_cache) <= _PG_FORMAT_CACHE_LIMIT
