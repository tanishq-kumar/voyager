"""Identifier validation and quoting across Python bridges and helpers."""

from __future__ import annotations

import pytest
from voyager_ogm import Field, Mapped, Node, VoyagerInputValueError, node
from voyager_ogm._voyager_rs import (
    quote_duckdb_ident,
    quote_qualified_sql_ident,
    quote_sql_ident,
)
from voyager_ogm.bridges import validate_graph_name
from voyager_ogm.bridges.falkordb import _parse_falkordb_constraint_command

SPECIAL_PAYLOADS = [
    "a'b",
    'a"b',
    "a`b",
    "a;DROP TABLE t",
    "a--comment",
    "a//comment",
    "a/*comment*/",
    "a(b)",
    "a{b}",
    "a:b",
    "a.b",
    "a$b",
    "a$$b",
    "a\0b",
    "a\nb",
    "a\rb",
    "a\x1cb",
    "a\u0060b",
]


def _assert_invalid_input(message_part: str, func: object, *args: object, **kwargs: object) -> None:
    with pytest.raises(VoyagerInputValueError) as excinfo:
        func(*args, **kwargs)  # type: ignore[operator]
    assert excinfo.value.code == "INVALID_INPUT"
    assert message_part in str(excinfo.value)


def test_validate_graph_name_is_byte_exact_and_dialect_aware() -> None:
    assert validate_graph_name("zz_identpr4a_graph") == "zz_identpr4a_graph"
    assert validate_graph_name("a") == "a"
    assert validate_graph_name("a" * 63) == "a" * 63
    assert validate_graph_name("zz_identpr4a_graph", dialect="age") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4b-a.b", dialect="age") == "zz_identpr4b-a.b"
    assert validate_graph_name("zz_identpr4b_Mixed", dialect="age") == "zz_identpr4b_Mixed"
    assert validate_graph_name("zz_x.a", dialect="age") == "zz_x.a"
    assert validate_graph_name("zz_x..a", dialect="age") == "zz_x..a"
    assert validate_graph_name("zz_x-.a", dialect="age") == "zz_x-.a"
    assert validate_graph_name("zz_x_", dialect="age") == "zz_x_"
    assert validate_graph_name("zz_x0", dialect="age") == "zz_x0"
    assert validate_graph_name("zz_identpr4a_graph", dialect="sql_pgq") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4a_graph", dialect="duck_pgq") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4a_graph-a.b", dialect="falkordb") == (
        "zz_identpr4a_graph-a.b"
    )
    assert validate_graph_name("a", dialect="falkordb") == "a"
    assert validate_graph_name("a" * 128, dialect="falkordb") == "a" * 128

    for dialect in (None, "sql_pgq", "duck_pgq"):
        for invalid in [
            "",
            "bad-name",
            "graph.name",
            "1graph",
            "graph\n",
            "graph\r",
            "graph\0",
            " graph",
            "graph ",
            "a" * 64,
            "g'2",
            'g"2',
            "g`2",
            "g;DROP",
        ]:
            _assert_invalid_input(
                "Invalid graph name", validate_graph_name, invalid, dialect=dialect
            )

    for invalid in [
        "",
        "g",
        "g2",
        "ab",
        "bad-",
        "bad.",
        "zz_x.",
        "1graph",
        "graph\n",
        "graph\r",
        "graph\0",
        " graph",
        "graph ",
        "a" * 64,
        "g'2",
        'g"2',
        "g`2",
        "g;DROP",
    ]:
        _assert_invalid_input("Invalid graph name", validate_graph_name, invalid, dialect="age")

    for invalid in [
        "",
        "bad-name!",
        "bad name",
        "bad;name",
        "bad'name",
        'bad"name',
        "bad`name",
        "graph\0name",
        "graph\nname",
        "a" * 129,
    ]:
        _assert_invalid_input(
            "Invalid graph name", validate_graph_name, invalid, dialect="falkordb"
        )

    for invalid, type_name in [(None, "NoneType"), (123, "int"), (b"graph", "bytes")]:
        _assert_invalid_input(
            f"Invalid graph name: expected a string, got {type_name}",
            validate_graph_name,
            invalid,
        )

    _assert_invalid_input(
        "Invalid graph dialect: expected a string, got int",
        validate_graph_name,
        "zz_identpr4a_graph",
        dialect=123,
    )


def test_savepoint_name_validation_keeps_main_behavior() -> None:
    from voyager_ogm.bridges.base import _validate_savepoint_name

    assert _validate_savepoint_name("sp_1") == "sp_1"
    assert _validate_savepoint_name("_") == "_"
    assert _validate_savepoint_name("a" * 64) == "a" * 64
    assert _validate_savepoint_name("spé") == "spé"
    for invalid in ["", "1sp", "sp-1", "sp 1", "sp\n", None, 123]:
        with pytest.raises(ValueError) as excinfo:
            _validate_savepoint_name(invalid)  # type: ignore[arg-type]
        assert type(excinfo.value) is ValueError


def test_duckdb_arrow_quote_identifier_keeps_main_lenient_acceptance() -> None:
    from voyager_ogm.bridges._duckdb_arrow import _duckdb_quote_identifier

    assert _duckdb_quote_identifier("") == '""'
    assert _duckdb_quote_identifier("a\0b") == '"a\0b"'
    assert _duckdb_quote_identifier('a"b') == '"a""b"'


def test_postgres_bridge_validates_graph_name_before_io() -> None:
    from voyager_ogm.bridges.postgres import PostgresBridge

    class UntouchedConnection:
        def __getattr__(self, name: str) -> object:
            raise AssertionError(f"connection attribute {name!r} was accessed")

    for bad_name in ["bad name", "bad\ngraph", "bad'graph", "zz_x.", ""]:
        _assert_invalid_input(
            "Invalid graph name", PostgresBridge, UntouchedConnection(), graph_name=bad_name
        )
    for bad_name in ["g2", "zz_identpr4b-", "zz_x."]:
        _assert_invalid_input(
            "Invalid graph name",
            PostgresBridge,
            UntouchedConnection(),
            graph_name=bad_name,
            dialect="age",
        )


def _make_mock_psycopg_conn(*, age_installed: bool) -> object:
    class _MockCursor:
        def __init__(self) -> None:
            self.description = [("col",)]

        def __enter__(self) -> _MockCursor:
            return self

        def __exit__(self, *args: object) -> None:
            pass

        def execute(self, stmt: str, params: object = None) -> None:
            pass

        def fetchone(self) -> tuple[int] | None:
            return (1,) if age_installed else None

        def fetchall(self) -> list[object]:
            return []

    class _MockPgConn:
        __module__ = "psycopg.connection"
        __qualname__ = "Connection"

        def __init__(self) -> None:
            self._voyager_age_initialized = False

        def cursor(self) -> _MockCursor:
            return _MockCursor()

    return _MockPgConn()


@pytest.mark.parametrize("is_async", [False, True])
def test_postgres_bridge_graph_name_setter_validates_with_resolved_dialect(
    is_async: bool,
) -> None:
    from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

    bridge_cls = AsyncPostgresBridge if is_async else PostgresBridge

    age_bridge = bridge_cls(_make_mock_psycopg_conn(age_installed=True))
    assert age_bridge.dialect == "age"
    age_bridge.graph_name = "zz_x-a.b"
    assert age_bridge.graph_name == "zz_x-a.b"
    age_bridge.graph_name = "zz_x.a"
    assert age_bridge.graph_name == "zz_x.a"
    for bad_age_name in ("g2", "zz_x-", "zz_x."):
        _assert_invalid_input("Invalid graph name", setattr, age_bridge, "graph_name", bad_age_name)

    pg_bridge = bridge_cls(_make_mock_psycopg_conn(age_installed=False))
    assert pg_bridge.dialect == "sql_pgq"
    pg_bridge.graph_name = "g2"
    assert pg_bridge.graph_name == "g2"
    _assert_invalid_input("Invalid graph name", setattr, pg_bridge, "graph_name", "zz_x-a.b")


@pytest.mark.parametrize("is_async", [False, True])
def test_create_bridge_raw_psycopg_connection_validates_after_dialect_resolution(
    monkeypatch: pytest.MonkeyPatch,
    is_async: bool,
) -> None:
    from voyager_ogm import create_bridge
    from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

    expected_cls = AsyncPostgresBridge if is_async else PostgresBridge

    age_bridge = create_bridge(
        _make_mock_psycopg_conn(age_installed=True),
        is_async=is_async,
        graph_name="zz_x-a.b",
    )
    assert isinstance(age_bridge, expected_cls)
    assert age_bridge.dialect == "age"
    assert age_bridge.graph_name == "zz_x-a.b"

    _assert_invalid_input(
        "Invalid graph name",
        create_bridge,
        _make_mock_psycopg_conn(age_installed=True),
        is_async=is_async,
        graph_name="g2",
    )

    pg_bridge = create_bridge(
        _make_mock_psycopg_conn(age_installed=False),
        is_async=is_async,
        graph_name="g2",
    )
    assert isinstance(pg_bridge, expected_cls)
    assert pg_bridge.dialect == "sql_pgq"
    assert pg_bridge.graph_name == "g2"

    _assert_invalid_input(
        "Invalid graph name",
        create_bridge,
        _make_mock_psycopg_conn(age_installed=False),
        is_async=is_async,
        graph_name="zz_x-a.b",
    )

    # postgresql:// URI keeps the SQL/PGQ contract when dialect is not supplied.
    psycopg_mod = pytest.importorskip("psycopg")
    monkeypatch.setattr(
        psycopg_mod, "connect", lambda *a, **kw: _make_mock_psycopg_conn(age_installed=False)
    )
    _assert_invalid_input(
        "Invalid graph name",
        create_bridge,
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
        is_async=is_async,
        graph_name="zz_x-a.b",
    )


@pytest.mark.parametrize("is_async", [False, True])
def test_session_forwards_explicit_age_dialect_to_bridge_creation(
    monkeypatch: pytest.MonkeyPatch,
    is_async: bool,
) -> None:
    from voyager_ogm import AsyncSession, Session

    session_cls = AsyncSession if is_async else Session
    psycopg_mod = pytest.importorskip("psycopg")
    monkeypatch.setattr(
        psycopg_mod, "connect", lambda *a, **kw: _make_mock_psycopg_conn(age_installed=False)
    )

    targets = [
        _make_mock_psycopg_conn(age_installed=False),
        "mock://",
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
    ]
    for target in targets:
        session = session_cls(target, dialect="age", graph_name="zz_x-a.b", backend="bridge")
        assert session.dialect == "age"
        assert session.graph_name == "zz_x-a.b"
        if not is_async:
            session.close()

        for bad_name in ("g2", "zz_x."):
            _assert_invalid_input(
                "Invalid graph name",
                session_cls,
                target,
                dialect="age",
                graph_name=bad_name,
                backend="bridge",
            )


@pytest.mark.parametrize("is_async", [False, True])
def test_create_bridge_dialect_conflicts_fail_before_io(
    monkeypatch: pytest.MonkeyPatch,
    is_async: bool,
) -> None:
    from unittest.mock import MagicMock

    from voyager_ogm import create_bridge
    from voyager_ogm.bridges.duckdb import AsyncDuckDbBridge, DuckDbBridge
    from voyager_ogm.bridges.falkordb import AsyncFalkorDBBridge, FalkorDBBridge
    from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

    psycopg_mod = pytest.importorskip("psycopg")
    duckdb_mod = pytest.importorskip("duckdb")
    falkordb_mod = pytest.importorskip("falkordb")

    pg_connect = MagicMock(side_effect=AssertionError("psycopg.connect must not be called"))
    duck_connect = MagicMock(side_effect=AssertionError("duckdb.connect must not be called"))
    falkor_from_url = MagicMock(side_effect=AssertionError("FalkorDB.from_url must not be called"))
    monkeypatch.setattr(psycopg_mod, "connect", pg_connect)
    monkeypatch.setattr(duckdb_mod, "connect", duck_connect)
    monkeypatch.setattr(falkordb_mod.FalkorDB, "from_url", falkor_from_url)

    # 1. Fixed age:// URI scheme conflicts with dialect="sql_pgq" (with and without ?graph=/graph_name=)
    for uri, kwargs in [
        ("age://u:p@127.0.0.1:5455/db", {"dialect": "sql_pgq"}),
        ("age://u:p@127.0.0.1:5455/db?graph=g2", {"dialect": "sql_pgq"}),
        ("age://u:p@127.0.0.1:5455/db", {"graph_name": "zz_a.b", "dialect": "sql_pgq"}),
        ("age+s://u:p@127.0.0.1:5455/db", {"dialect": "neo4j"}),
    ]:
        _assert_invalid_input(
            "conflicts with URI scheme",
            create_bridge,
            uri,
            is_async=is_async,
            **kwargs,
        )

    # 2. Fixed duckdb:// URI scheme conflicts with non-DuckPGQ dialects
    for uri, bad_dialect in [
        ("duckdb://:memory:", "age"),
        ("duckdb://:memory:?graph=zz_a.b", "age"),
        ("duckdb://:memory:", "sql_pgq"),
    ]:
        _assert_invalid_input(
            "conflicts with URI scheme",
            create_bridge,
            uri,
            is_async=is_async,
            dialect=bad_dialect,
        )

    # 3. postgresql:// URI accepts only "age" or "sql_pgq" (and aliases)
    for bad_dialect in ("neo4j", "cypher", "duck_pgq", "falkordb", ""):
        _assert_invalid_input(
            "dialect",
            create_bridge,
            "postgresql://u:p@127.0.0.1:5456/db",
            is_async=is_async,
            dialect=bad_dialect,
        )

    # 4. falkordb:// URI conflicts with non-FalkorDB dialects
    _assert_invalid_input(
        "conflicts with URI scheme",
        create_bridge,
        "falkordb://127.0.0.1:6379/g",
        is_async=is_async,
        dialect="age",
    )

    assert pg_connect.call_count == 0
    assert duck_connect.call_count == 0
    assert falkor_from_url.call_count == 0

    # 5. Raw psycopg connection rejects non-PostgreSQL dialects before touching the handle
    class _UntouchedPgConn:
        __module__ = "psycopg.connection"
        __qualname__ = "Connection"

        def cursor(self) -> object:
            raise AssertionError("cursor() must not be called")

        def __getattr__(self, name: str) -> object:
            # AttributeError keeps runtime protocol checks (hasattr probes on
            # Python 3.11) working; any real use still surfaces as a non-input error.
            raise AttributeError(f"connection attribute {name!r} was accessed")

    _assert_invalid_input(
        "expected 'age' or 'sql_pgq'",
        create_bridge,
        _UntouchedPgConn(),
        is_async=is_async,
        dialect="neo4j",
    )

    # 6. Existing bridges reject conflicting dialect without mutating graph_name
    pg_bridge_cls = AsyncPostgresBridge if is_async else PostgresBridge
    pg_bridge = pg_bridge_cls(
        _make_mock_psycopg_conn(age_installed=False), graph_name="orig_g", dialect="sql_pgq"
    )
    _assert_invalid_input(
        "conflicts with existing bridge dialect",
        create_bridge,
        pg_bridge,
        is_async=is_async,
        dialect="age",
    )
    _assert_invalid_input(
        "conflicts with existing bridge dialect",
        create_bridge,
        pg_bridge,
        is_async=is_async,
        dialect="age",
        graph_name="zz_a.b",
    )
    assert pg_bridge.graph_name == "orig_g"

    duck_bridge_cls = AsyncDuckDbBridge if is_async else DuckDbBridge
    duck_bridge = duck_bridge_cls(MagicMock(), graph_name="orig_duck")
    _assert_invalid_input(
        "conflicts with existing bridge dialect",
        create_bridge,
        duck_bridge,
        is_async=is_async,
        dialect="age",
    )
    assert duck_bridge.graph_name == "orig_duck"

    falkor_bridge_cls = AsyncFalkorDBBridge if is_async else FalkorDBBridge
    fake_graph = MagicMock()
    fake_graph.name = "orig_fk"
    falkor_bridge = falkor_bridge_cls(fake_graph)
    _assert_invalid_input(
        "conflicts with existing bridge dialect",
        create_bridge,
        falkor_bridge,
        is_async=is_async,
        dialect="age",
    )


@pytest.mark.parametrize("is_async", [False, True])
def test_create_bridge_closes_opened_pg_conn_when_bridge_construction_fails(
    monkeypatch: pytest.MonkeyPatch,
    is_async: bool,
) -> None:
    from unittest.mock import MagicMock

    import voyager_ogm.bridges as bridges_mod
    from voyager_ogm import create_bridge

    psycopg_mod = pytest.importorskip("psycopg")

    # Case 1: age:// URI connects, then setup_postgres_age fails on LOAD 'age'.
    conn_no_age = _make_mock_psycopg_conn(age_installed=False)
    conn_no_age.close = MagicMock()  # type: ignore[attr-defined]
    orig_cursor = conn_no_age.cursor  # type: ignore[attr-defined]

    def _failing_load_cursor() -> object:
        cur = orig_cursor()

        def _fail_load(stmt: str, params: object = None) -> None:
            if "LOAD 'age'" in stmt:
                raise RuntimeError("Apache AGE extension unavailable")

        cur.execute = _fail_load
        return cur

    conn_no_age.cursor = _failing_load_cursor  # type: ignore[attr-defined]
    monkeypatch.setattr(psycopg_mod, "connect", lambda *a, **kw: conn_no_age)
    with pytest.raises(RuntimeError, match="Apache AGE"):
        create_bridge("age://u:p@127.0.0.1:5455/db", is_async=is_async)
    conn_no_age.close.assert_called_once()  # type: ignore[attr-defined]

    # Case 2: postgresql:// URI connects, then PostgresBridge/AsyncPostgresBridge fails.
    conn_pg = _make_mock_psycopg_conn(age_installed=False)
    conn_pg.close = MagicMock()  # type: ignore[attr-defined]
    monkeypatch.setattr(psycopg_mod, "connect", lambda *a, **kw: conn_pg)

    def _boom(*args: object, **kwargs: object) -> object:
        raise RuntimeError("bridge init boom")

    target_attr = "AsyncPostgresBridge" if is_async else "PostgresBridge"
    monkeypatch.setattr(bridges_mod, target_attr, _boom)
    with pytest.raises(RuntimeError, match="bridge init boom"):
        create_bridge("postgresql://u:p@127.0.0.1:5456/db", is_async=is_async)
    conn_pg.close.assert_called_once()  # type: ignore[attr-defined]


@pytest.mark.parametrize("is_async", [False, True])
def test_session_existing_bridge_dialect_and_graph_name_validation_no_mutation(
    is_async: bool,
) -> None:
    from voyager_ogm import AsyncSession, Session
    from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

    session_cls = AsyncSession if is_async else Session
    bridge_cls = AsyncPostgresBridge if is_async else PostgresBridge

    for initial_graph in (None, "orig_g"):
        pg_bridge = bridge_cls(
            _make_mock_psycopg_conn(age_installed=False),
            graph_name=initial_graph,
            dialect="sql_pgq",
        )
        assert pg_bridge.dialect == "sql_pgq"

        # 1. Name valid for both Session dialect ("age") and bridge dialect ("sql_pgq") -> works
        session_both = session_cls(bridge=pg_bridge, dialect="age", graph_name="my_graph")
        assert session_both.dialect == "age"
        assert session_both.graph_name == "my_graph"
        assert pg_bridge.graph_name == "my_graph"

        pg_bridge.graph_name = initial_graph

        # 2. Name valid for Session dialect ("age") only -> INVALID_INPUT naming both dialects, bridge.graph_name unchanged
        with pytest.raises(VoyagerInputValueError) as exc_conflict:
            session_cls(bridge=pg_bridge, dialect="age", graph_name="zz_x-a.b")
        assert exc_conflict.value.code == "INVALID_INPUT"
        assert "age" in str(exc_conflict.value)
        assert "sql_pgq" in str(exc_conflict.value)
        assert pg_bridge.graph_name == initial_graph

        # 3. Name invalid for Session dialect ("age") -> INVALID_INPUT, bridge.graph_name unchanged
        for bad_age_name in ("g2", "zz_x."):
            with pytest.raises(VoyagerInputValueError) as exc_invalid_name:
                session_cls(bridge=pg_bridge, dialect="age", graph_name=bad_age_name)
            assert exc_invalid_name.value.code == "INVALID_INPUT"
            assert pg_bridge.graph_name == initial_graph

        # 4. Without graph_name, Session(existing_sql_pgq_bridge, dialect="age") still succeeds
        session_override = session_cls(bridge=pg_bridge, dialect="age")
        assert session_override.dialect == "age"
        assert pg_bridge.graph_name == initial_graph

    age_bridge = bridge_cls(
        _make_mock_psycopg_conn(age_installed=True),
        graph_name="orig_age_g",
        dialect="age",
    )
    session_rev_both = session_cls(bridge=age_bridge, dialect="sql_pgq", graph_name="my_graph")
    assert session_rev_both.dialect == "sql_pgq"
    assert session_rev_both.graph_name == "my_graph"
    assert age_bridge.graph_name == "my_graph"

    age_bridge.graph_name = "orig_age_g"
    with pytest.raises(VoyagerInputValueError) as exc_rev:
        session_cls(bridge=age_bridge, dialect="sql_pgq", graph_name="g2")
    assert exc_rev.value.code == "INVALID_INPUT"
    assert "sql_pgq" in str(exc_rev.value)
    assert "age" in str(exc_rev.value)
    assert age_bridge.graph_name == "orig_age_g"

    with pytest.raises(VoyagerInputValueError) as exc_rev_invalid_session:
        session_cls(bridge=age_bridge, dialect="sql_pgq", graph_name="zz_x-a.b")
    assert exc_rev_invalid_session.value.code == "INVALID_INPUT"
    assert age_bridge.graph_name == "orig_age_g"


@pytest.mark.parametrize("is_async", [False, True])
def test_session_only_forwards_meaningful_dialect_to_create_bridge(
    monkeypatch: pytest.MonkeyPatch,
    is_async: bool,
) -> None:
    import sys
    from unittest.mock import MagicMock

    import voyager_ogm.session as session_mod
    from voyager_ogm import AsyncSession, Session, create_bridge
    from voyager_ogm.bridges.mock import AsyncMockBridge, MockBridge
    from voyager_ogm.bridges.neo4j import AsyncNeo4jBoltBridge, Neo4jBoltBridge
    from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge
    from voyager_ogm.bridges.relate import AsyncRelateBridge, RelateBridge

    session_cls = AsyncSession if is_async else Session
    bridge_cls = AsyncPostgresBridge if is_async else PostgresBridge

    psycopg_mod = pytest.importorskip("psycopg")
    monkeypatch.setattr(
        psycopg_mod, "connect", lambda *a, **kw: _make_mock_psycopg_conn(age_installed=False)
    )

    forwarded_dialects: list[tuple[object, object]] = []
    orig_create_bridge = create_bridge

    def _spy_create_bridge(
        driver_or_connection: object = None, *args: object, **kwargs: object
    ) -> object:
        forwarded_dialects.append((driver_or_connection, kwargs.get("dialect")))
        return orig_create_bridge(driver_or_connection, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(session_mod, "create_bridge", _spy_create_bridge)

    # 1. Raw psycopg connection with dialect="cypher" constructs without error and does not forward dialect
    for age_installed, expected_bridge_dialect in ((True, "age"), (False, "sql_pgq")):
        raw_pg_conn = _make_mock_psycopg_conn(age_installed=age_installed)
        s_cypher_pg = session_cls(raw_pg_conn, dialect="cypher", backend="bridge")
        assert s_cypher_pg.dialect == "cypher"
        assert isinstance(s_cypher_pg._bridge, bridge_cls)
        assert s_cypher_pg._bridge.dialect == expected_bridge_dialect
        assert forwarded_dialects[-1][1] is None
        if not is_async:
            s_cypher_pg.close()

    # 2. postgresql://-family URIs with dialect="cypher" construct without error and do not forward dialect
    for pg_uri in (
        "postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
        "postgres://postgres:pw@127.0.0.1:5456/voyager_graph",
        "postgresql+s://postgres:pw@127.0.0.1:5456/voyager_graph",
    ):
        s_pg_uri = session_cls(pg_uri, dialect="cypher", backend="bridge")
        assert s_pg_uri.dialect == "cypher"
        assert isinstance(s_pg_uri._bridge, bridge_cls)
        assert s_pg_uri._bridge.dialect == "sql_pgq"
        assert forwarded_dialects[-1][1] is None
        if not is_async:
            s_pg_uri.close()

    # 3. Raw psycopg connection with dialect="age" and graph_name="zz_x-a.b" forwards dialect and works
    raw_pg_no_age = _make_mock_psycopg_conn(age_installed=False)
    s_age_pg = session_cls(raw_pg_no_age, dialect="age", graph_name="zz_x-a.b", backend="bridge")
    assert s_age_pg.dialect == "age"
    assert s_age_pg.graph_name == "zz_x-a.b"
    assert isinstance(s_age_pg._bridge, bridge_cls)
    assert s_age_pg._bridge.dialect == "age"
    assert forwarded_dialects[-1][1] == "age"
    if not is_async:
        s_age_pg.close()

    # 4. Bridges without a .dialect attribute (Bolt, Relate, MockBridge) with non-matching dialects
    bolt_bridge = AsyncNeo4jBoltBridge(MagicMock()) if is_async else Neo4jBoltBridge(MagicMock())
    s_bolt_non_matching = session_cls(bolt_bridge, dialect="iso_gql", backend="bridge")
    assert s_bolt_non_matching.dialect == "iso_gql"
    assert forwarded_dialects[-1][1] is None
    s_bolt_matching = session_cls(bolt_bridge, dialect="cypher", backend="bridge")
    assert s_bolt_matching.dialect == "cypher"
    assert forwarded_dialects[-1][1] == "cypher"

    relate_bridge = AsyncRelateBridge(MagicMock()) if is_async else RelateBridge(MagicMock())
    s_relate_non_matching = session_cls(relate_bridge, dialect="iso_gql", backend="bridge")
    assert s_relate_non_matching.dialect == "iso_gql"
    assert forwarded_dialects[-1][1] is None
    s_relate_matching = session_cls(relate_bridge, dialect="cypher", backend="bridge")
    assert s_relate_matching.dialect == "cypher"
    assert forwarded_dialects[-1][1] == "cypher"

    mock_bridge = AsyncMockBridge() if is_async else MockBridge()
    for mock_target in (mock_bridge, "mock://"):
        s_mock_cypher = session_cls(mock_target, dialect="cypher", backend="bridge")
        assert s_mock_cypher.dialect == "cypher"
        assert forwarded_dialects[-1][1] == "cypher"
        s_mock_blank = session_cls(mock_target, dialect="   ", backend="bridge")
        assert s_mock_blank.dialect == "   "
        assert forwarded_dialects[-1][1] is None

    # 5. Fixed-scheme URIs do not forward non-matching query dialects
    duckdb_mod = pytest.importorskip("duckdb")
    monkeypatch.setattr(duckdb_mod, "connect", lambda *a, **kw: MagicMock())
    neo4j_mod = pytest.importorskip("neo4j")
    monkeypatch.setattr(neo4j_mod.GraphDatabase, "driver", lambda *a, **kw: MagicMock())
    monkeypatch.setattr(neo4j_mod.AsyncGraphDatabase, "driver", lambda *a, **kw: MagicMock())
    falkordb_mod = pytest.importorskip("falkordb")
    monkeypatch.setattr(falkordb_mod.FalkorDB, "from_url", lambda *a, **kw: MagicMock())
    monkeypatch.setitem(sys.modules, "relate", MagicMock())

    for fixed_uri, query_dialect in (
        ("age://u:p@127.0.0.1:5455/voyager_graph", "cypher"),
        ("duckdb://:memory:", "cypher"),
        ("falkordb://127.0.0.1:6379/g", "cypher"),
        ("neo4j://127.0.0.1:7687", "iso_gql"),
        ("memgraph://127.0.0.1:7688", "falkordb"),
        ("relate://:memory:", "iso_gql"),
    ):
        s_fixed = session_cls(fixed_uri, dialect=query_dialect, backend="bridge")
        assert s_fixed.dialect == query_dialect
        assert forwarded_dialects[-1][1] is None
        if not is_async:
            s_fixed.close()


def test_compile_query_from_spec_raises_invalid_input_for_bad_graph_name() -> None:
    from voyager_ogm._voyager_rs import compile_query_from_spec

    spec = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["field", "p", "name", None]],
    }
    for dialect, bad_name in [
        ("age", "g2"),
        ("age", "zz_x."),
        ("sql_pgq", "zz_x-a.b"),
    ]:
        _assert_invalid_input(
            "Invalid graph name",
            compile_query_from_spec,
            spec,
            dialect,
            graph_name=bad_name,
        )


def test_sql_and_duckdb_quote_helpers_quote_or_reject_before_use() -> None:
    for payload in SPECIAL_PAYLOADS:
        for quote in (quote_sql_ident, quote_duckdb_ident):
            if "\0" in payload:
                _assert_invalid_input("must not contain a NUL byte", quote, payload)
                continue
            quoted = quote(payload)
            assert quoted.startswith('"') and quoted.endswith('"')
            assert quoted == '"' + payload.replace('"', '""') + '"'

    assert quote_sql_ident("My Table") == '"My Table"'
    assert quote_duckdb_ident('a"b') == '"a""b"'

    assert quote_qualified_sql_ident("public.MyTable") == '"public"."MyTable"'
    assert quote_qualified_sql_ident('"MixedCase"') == '"MixedCase"'
    assert quote_qualified_sql_ident('"a""b"') == '"a""b"'
    assert quote_qualified_sql_ident('a."b""c"') == '"a"."b""c"'
    assert quote_qualified_sql_ident("a.b.c") == '"a"."b"."c"'
    assert quote_qualified_sql_ident('"a.b"') == '"""a"."b"""'
    assert quote_qualified_sql_ident('a."b.c"') == '"a"."""b"."c"""'
    assert quote_qualified_sql_ident('"a"b"') == '"""a""b"""'
    for invalid in ["", "a..b", ".a", "a.", "a\0b"]:
        _assert_invalid_input("Invalid alias", quote_qualified_sql_ident, invalid)


def test_falkordb_constraint_parser_rejects_invalid_text_graph_names() -> None:
    assert _parse_falkordb_constraint_command(
        "GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE Person PROPERTIES 1 email"
    ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", "Person", ("email",))
    assert _parse_falkordb_constraint_command(
        "GRAPH.CONSTRAINT DROP zz_identpr4a_graph-a.b MANDATORY RELATIONSHIP REL_TYPE PROPERTIES 2 x y"
    ) == ("DROP", "zz_identpr4a_graph-a.b", "MANDATORY", "RELATIONSHIP", "REL_TYPE", ("x", "y"))

    for bad_graph in [
        "bad;graph",
        "bad'graph",
        'bad"graph',
        "bad`graph",
        "bad\0graph",
        "a" * 129,
    ]:
        _assert_invalid_input(
            "Invalid graph name",
            _parse_falkordb_constraint_command,
            f"GRAPH.CONSTRAINT CREATE {bad_graph} UNIQUE NODE Person PROPERTIES 1 email",
        )

    for token in [
        "Person;DROP",
        "Person'x",
        "Pérson",
        "e-mail",
        "1email",
        "a.b",
    ]:
        assert _parse_falkordb_constraint_command(
            f"GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE {token} PROPERTIES 1 email"
        ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", token, ("email",))
        assert _parse_falkordb_constraint_command(
            f"GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE Person PROPERTIES 1 {token}"
        ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", "Person", (token,))


def test_sqlalchemy_property_graph_and_graph_table_quoting() -> None:
    pytest.importorskip("sqlalchemy")
    from voyager_ogm.sqlalchemy import (
        GraphTableClause,
        PropertyGraph,
        VertexTableDef,
        _quote_ident,
    )

    assert _quote_ident("public.MyTable") == '"public"."MyTable"'
    assert _quote_ident('"MixedCase"') == '"MixedCase"'
    assert _quote_ident('"a""b"') == '"a""b"'
    assert _quote_ident('"a.b"') == '"""a"."b"""'
    assert _quote_ident('a."b.c"') == '"a"."""b"."c"""'
    assert _quote_ident('"a"b"') == '"""a""b"""'
    for bad in ['"bad"; DROP TABLE x --', "bad\nname", "bad;DROP"]:
        quoted = _quote_ident(bad)
        assert quoted.startswith('"') and quoted.endswith('"')
    for invalid in ["", "a..b", ".a", "a.", "a\0b"]:
        _assert_invalid_input("Invalid alias", _quote_ident, invalid)

    graph = PropertyGraph(
        "zz_identpr4a_graph",
        [VertexTableDef("zz_identpr4a_users", label="ZzIdentpr4aUser", key_column="id")],
    )
    assert graph.generate_create_ddl().startswith("CREATE PROPERTY GRAPH zz_identpr4a_graph")
    assert graph.generate_drop_ddl() == "DROP PROPERTY GRAPH IF EXISTS zz_identpr4a_graph;"
    for dialect in ("sql_pgq", "postgres", "duckdb", "duckpgq", "duck_pgq"):
        for bad_name in ["zz_identpr4a_bad-name", "zz_identpr4a_bad'graph", "zz_identpr4a_bad\n"]:
            bad_graph = PropertyGraph(
                bad_name,
                [VertexTableDef("zz_identpr4a_users", label="ZzIdentpr4aUser", key_column="id")],
            )
            _assert_invalid_input(
                "Invalid graph name", bad_graph.generate_create_ddl, dialect=dialect
            )
            _assert_invalid_input(
                "Invalid graph name", bad_graph.generate_drop_ddl, dialect=dialect
            )

    _assert_invalid_input(
        "Invalid graph name",
        GraphTableClause,
        "zz_identpr4a_bad-name",
        "(n:Person)",
        [("id", "n.id")],
    )
    clause = GraphTableClause(
        "zz_identpr4a_graph",
        "(n:Person)",
        [("user id", "n.id"), ('weird"col', "n.name")],
        alias="gt name",
    )
    from sqlalchemy import literal, select

    sql = str(
        select(literal(1)).select_from(clause).compile(compile_kwargs={"literal_binds": True})
    )
    assert "GRAPH_TABLE (zz_identpr4a_graph MATCH (n:Person)" in sql
    assert 'COLUMNS (n.id AS "user id", n.name AS "weird""col")) AS "gt name"' in sql


@node("ZzIdentpr4aQuoted")
class ZzQuotedNode(Node):
    id: Mapped[int] = Field(primary_key=True)


def test_duckdb_execute_bulk_plan_rejects_undeclared_keys_and_quotes_columns() -> None:
    duckdb = pytest.importorskip("duckdb")
    from voyager_ogm.bridges.duckdb import DuckDbBridge
    from voyager_ogm.ingestion import (
        BulkIngestionPlan,
        create_bulk_create_plan,
        create_bulk_create_rel_plan,
    )

    con = duckdb.connect(":memory:")
    bridge = DuckDbBridge(con)
    try:
        node_base = create_bulk_create_plan(ZzQuotedNode, [{"id": 1}], dialect="cypher")
        plan = BulkIngestionPlan(
            statement=node_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"id": 1, 'weird"col': "value", "semi;col": 2}]],
            batch_statements=[node_base.statement],
            column_types={"id": "BIGINT", 'weird"col': "VARCHAR", "semi;col": "BIGINT"},
        )
        result = bridge.execute_bulk(plan)
        assert result.total_batches == 1
        assert result.total_records == 1
        assert con.execute(
            'SELECT "id", "weird""col", "semi;col" FROM "ZzIdentpr4aQuoted"'
        ).fetchall() == [(1, "value", 2)]

        bad_plan = BulkIngestionPlan(
            statement=node_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"id": 2, "undeclared": "x"}]],
            batch_statements=[node_base.statement],
            column_types={"id": "BIGINT"},
        )
        _assert_invalid_input("not declared on the model", bridge.execute_bulk, bad_plan)
        assert con.execute('SELECT "id" FROM "ZzIdentpr4aQuoted"').fetchall() == [(1,)]

        con.execute(
            'CREATE TABLE "zz_identpr4a_rel" '
            '("id" BIGINT, "src_id" BIGINT, "dst_id" BIGINT, "prop""x" BIGINT)'
        )
        rel_base = create_bulk_create_rel_plan(
            "ZZ_IDENTPR4A_REL",
            [{"from_id": 1, "to_id": 2}],
            "ZzIdentpr4aQuoted",
            "id",
            "ZzIdentpr4aQuoted",
            "id",
        )
        rel_plan = BulkIngestionPlan(
            statement=rel_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"from_id": 1, "to_id": 2, 'prop"x': 3}]],
            batch_statements=[rel_base.statement],
        )
        result = bridge.execute_bulk(rel_plan)
        assert result.total_batches == 1
        assert result.total_records == 1
        assert con.execute(
            'SELECT "src_id", "dst_id", "prop""x" FROM "zz_identpr4a_rel"'
        ).fetchall() == [(1, 2, 3)]
    finally:
        bridge.close()
        con.close()
