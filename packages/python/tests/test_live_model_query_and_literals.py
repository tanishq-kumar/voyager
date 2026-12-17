"""Live checks for model queries, point literals and label-expression guards.

Every query under test is built with the fluent/OGM API and executed through
Voyager's compiled output. An unreachable engine is skipped unless
``VOYAGER_LIVE_REQUIRED=1``. Every fixture uses the ``zz_feat611_`` prefix and is
removed in a ``finally`` block.
"""

from __future__ import annotations

import asyncio
import datetime
import math
import os
import socket
import uuid
from decimal import Decimal
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import (
    ANY_LABEL,
    AsyncSession,
    Field,
    Mapped,
    Node,
    Point,
    Query,
    SchemaValidationError,
    Session,
    VoyagerError,
    create_bridge,
    label,
    node,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
NEO4J_PORT = 7687
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PG19_PORT = 5456
LABEL = "zz_feat611_Person"
TYPED_LABEL = "zz_feat611_Typed"
REQUIRED_LABEL = "zz_feat611_Required"
NOKEY_LABEL = "zz_feat611_NoKey"
EMPTY_LABEL = "zz_feat611_Empty"
DEFAULTED_LABEL = "zz_feat611_Defaulted"
NULLABLE_LABEL = "zz_feat611_Nullable"
AGE_STRINGS_LABEL = "zz_feat611_AgeStrings"
PREFIX = "zz_feat611_"
SQL_NULL_DIALECTS = frozenset({"sql_pgq", "pgq", "duck_pgq", "duckpgq"})


@node(label=LABEL)
class ZzModelQueryPerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)


@node(label=TYPED_LABEL)
class ZzModelQueryTyped(Node):
    id: Mapped[str] = Field(primary_key=True)
    born: Mapped[datetime.date | None] = Field(default=None)
    seen: Mapped[datetime.datetime | None] = Field(default=None)
    amount: Mapped[Decimal] = Field()


@node(label=REQUIRED_LABEL)
class ZzModelQueryRequired(Node):
    id: Mapped[str] = Field(primary_key=True)
    loc: Mapped[str] = Field()


@node(label=NOKEY_LABEL)
class ZzModelQueryNoKey(Node):
    text: Mapped[str] = Field()


@node(label=EMPTY_LABEL)
class ZzModelQueryEmpty(Node):
    pass


@node(label=DEFAULTED_LABEL)
class ZzModelQueryDefaulted(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)


@node(label=NULLABLE_LABEL)
class ZzModelQueryNullable(Node):
    id: Mapped[str] = Field(primary_key=True)
    note: Mapped[str | None] = Field(default="fallback")
    age: Mapped[int] = Field(default=0)


@node(label=AGE_STRINGS_LABEL)
class ZzModelQueryAgeStrings(Node):
    id: Mapped[str] = Field(primary_key=True)
    code: Mapped[str] = Field()
    flag_text: Mapped[str] = Field()
    null_text: Mapped[str] = Field()
    float_text: Mapped[str] = Field()
    count: Mapped[int] = Field()
    active: Mapped[bool] = Field()


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(port: int, name: str) -> None:
    if _reachable(port):
        return
    message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _assert_hydrated(session: Session, rows: list[Any]) -> None:
    assert [type(row) for row in rows] == [ZzModelQueryPerson, ZzModelQueryPerson]
    assert [row.id for row in rows] == ["a", "b"]
    assert [row.name for row in rows] == ["Ada", "Bob"]
    assert [row.age for row in rows] == [36, 17]
    assert session.get(ZzModelQueryPerson, "a") is rows[0]
    assert session.get(ZzModelQueryPerson, "b") is rows[1]
    assert rows[0].dirty_fields == {}


def _query_rows(session: Session) -> list[ZzModelQueryPerson]:
    return (
        session.query(ZzModelQueryPerson)
        .where(ZzModelQueryPerson.age >= 17)
        .order_by(ZzModelQueryPerson.id)
        .all()
    )


def _assert_nullable_default_contract(session: Session) -> None:
    from voyager_ogm.entities import GraphNode

    is_sql = str(session.dialect or "").strip().lower() in SQL_NULL_DIALECTS
    if is_sql:
        rows = session.query(ZzModelQueryNullable).where(ZzModelQueryNullable.id == "n1").all()
        assert len(rows) == 1
        assert rows[0].note is None
        assert rows[0].age == 5
        raw_row = (
            session.query(ZzModelQueryNullable)
            .where(ZzModelQueryNullable.id == "n1")
            .return_(
                id=ZzModelQueryNullable.id,
                note=ZzModelQueryNullable.note,
                age=ZzModelQueryNullable.age,
            )
            .all()[0]
        )
        expected = ZzModelQueryNullable.from_graph_node(
            GraphNode(labels={NULLABLE_LABEL}, properties=raw_row)
        )
        assert rows[0].note is expected.note is None
        assert rows[0].age == expected.age == 5
        with pytest.raises(SchemaValidationError) as null_required:
            session.query(ZzModelQueryNullable).where(ZzModelQueryNullable.id == "n2").all()
        assert null_required.value.code == "SCHEMA_VALIDATION_ERROR"
        assert "age cannot be None" in str(null_required.value)
        return

    rows = session.query(ZzModelQueryNullable).where(ZzModelQueryNullable.id == "n1").all()
    assert len(rows) == 1
    assert rows[0].note == "fallback"
    assert rows[0].age == 0
    whole_alias = ZzModelQueryNullable.alias("wn")
    whole_rows = session.execute(
        Query.match(whole_alias).where(whole_alias.id == "n1").return_(whole_alias)
    ).all()
    assert len(whole_rows) == 1
    whole_node = next(iter(whole_rows[0].values()))
    expected = ZzModelQueryNullable.from_graph_node(whole_node)
    assert rows[0].note == expected.note == "fallback"
    assert rows[0].age == expected.age == 0


def _assert_extended_model_contracts(
    session: Session,
    *,
    flush_supported: bool,
    empty_supported: bool,
) -> None:
    aliased = (
        session.query(ZzModelQueryPerson)
        .order_by(ZzModelQueryPerson.id)
        .return_(name=ZzModelQueryPerson.name)
        .all()
    )
    assert aliased == [{"name": "Ada"}, {"name": "Bob"}]

    distinct_rows = (
        session.query(ZzModelQueryPerson)
        .where(ZzModelQueryPerson.age >= 17)
        .return_(distinct=True, name=ZzModelQueryPerson.name)
        .all()
    )
    assert sorted(row["name"] for row in distinct_rows) == ["Ada", "Bob"]

    # Both rows project the same value, so DISTINCT must collapse them.
    collapsed = (
        session.query(ZzModelQueryPerson)
        .return_(distinct=True, adult=ZzModelQueryPerson.age >= 0)
        .all()
    )
    assert collapsed == [{"adult": True}]

    raw_typed = (
        session.query(ZzModelQueryTyped)
        .order_by(ZzModelQueryTyped.id)
        .return_(
            id=ZzModelQueryTyped.id,
            born=ZzModelQueryTyped.born,
            seen=ZzModelQueryTyped.seen,
            amount=ZzModelQueryTyped.amount,
        )
        .all()
    )
    typed = session.query(ZzModelQueryTyped).order_by(ZzModelQueryTyped.id).all()
    assert [type(row) for row in typed] == [ZzModelQueryTyped, ZzModelQueryTyped]
    from voyager_ogm.entities import GraphNode

    is_sql = str(session.dialect or "").strip().lower() in SQL_NULL_DIALECTS
    expected_typed = [
        ZzModelQueryTyped.from_graph_node(
            GraphNode(
                labels={TYPED_LABEL},
                properties={
                    key: value for key, value in raw_row.items() if is_sql or value is not None
                },
            )
        )
        for raw_row in raw_typed
    ]
    for row, expected in zip(typed, expected_typed, strict=True):
        assert row.id == expected.id
        assert row.born == expected.born and type(row.born) is type(expected.born)
        assert row.seen == expected.seen and type(row.seen) is type(expected.seen)
        assert row.amount == expected.amount and type(row.amount) is type(expected.amount)

    _assert_nullable_default_contract(session)

    if is_sql:
        with pytest.raises(SchemaValidationError) as defaulted_null:
            session.query(ZzModelQueryDefaulted).all()
        assert defaulted_null.value.code == "SCHEMA_VALIDATION_ERROR"
        assert "age cannot be None" in str(defaulted_null.value)
    else:
        defaulted = session.query(ZzModelQueryDefaulted).all()
        assert len(defaulted) == 1
        assert defaulted[0].name == "NoAge"
        assert defaulted[0].age == 0

    with pytest.raises(SchemaValidationError) as required_exc:
        session.query(ZzModelQueryRequired).all()
    assert required_exc.value.code == "SCHEMA_VALIDATION_ERROR"

    no_key = session.query(ZzModelQueryNoKey).all()
    assert len(no_key) == 1
    assert isinstance(no_key[0], ZzModelQueryNoKey)
    assert no_key[0].text == "one"
    assert no_key[0].dirty_fields == {}

    if empty_supported:
        empty = session.query(ZzModelQueryEmpty).all()
        assert len(empty) == 1
        assert isinstance(empty[0], ZzModelQueryEmpty)
    else:
        with pytest.raises(VoyagerError) as empty_exc:
            session.query(ZzModelQueryEmpty).all()
        assert empty_exc.value.code == "UNSUPPORTED_FEATURE"

    bound = session.query(ZzModelQueryPerson)
    compiled = bound.query.compile(session.dialect, graph_name=session.graph_name)
    assert "RETURN" in compiled.statement or "COLUMNS" in compiled.statement
    after_query = bound.where(ZzModelQueryPerson.age >= 17).order_by(ZzModelQueryPerson.id).all()
    assert [row.id for row in after_query] == ["a", "b"]

    edited = after_query[0]
    edited.name = "Edited"
    requery = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").all()
    assert requery[0] is edited
    assert edited.name == "Edited"
    assert edited.dirty_fields == {"name": "Edited"}
    if flush_supported:
        session.flush()
        assert edited.dirty_fields == {}


def _assert_identity_map_disabled(session: Session) -> None:
    rows = session.query(ZzModelQueryPerson).order_by(ZzModelQueryPerson.id).all()
    assert [type(row) for row in rows] == [ZzModelQueryPerson, ZzModelQueryPerson]
    assert [row.id for row in rows] == ["a", "b"]
    assert all(row.dirty_fields == {} for row in rows)
    rows[0].name = "Disabled"
    assert session._prepare_flush_batches() == []
    assert session._flush_registrations == {}
    assert session.flush() == []


async def _assert_async_model_query_contract(
    *,
    uri: str,
    dialect: str,
    graph_name: str | None = None,
) -> None:
    session = AsyncSession(
        uri,
        dialect=dialect,
        backend="native",
        graph_name=graph_name,
        enable_identity_map=True,
        pool_size=1,
    )
    try:
        rows = await (
            session.query(ZzModelQueryPerson)
            .where(ZzModelQueryPerson.age >= 17)
            .order_by(ZzModelQueryPerson.id)
            .all()
        )
        assert [type(row) for row in rows] == [ZzModelQueryPerson, ZzModelQueryPerson]
        assert [row.id for row in rows] == ["a", "b"]
        assert [row.name for row in rows] == ["Ada", "Bob"]
        assert session.get(ZzModelQueryPerson, "a") is rows[0]
        assert session.get(ZzModelQueryPerson, "b") is rows[1]
        first = await session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
        assert isinstance(first, ZzModelQueryPerson)
        assert first is rows[0]
        aliased = await (
            session.query(ZzModelQueryPerson)
            .order_by(ZzModelQueryPerson.id)
            .return_(name=ZzModelQueryPerson.name)
            .all()
        )
        assert aliased == [{"name": "Ada"}, {"name": "Bob"}]
        distinct_rows = await (
            session.query(ZzModelQueryPerson)
            .where(ZzModelQueryPerson.age >= 17)
            .return_(distinct=True, name=ZzModelQueryPerson.name)
            .all()
        )
        assert sorted(row["name"] for row in distinct_rows) == ["Ada", "Bob"]
        collapsed = await (
            session.query(ZzModelQueryPerson)
            .return_(distinct=True, adult=ZzModelQueryPerson.age >= 0)
            .all()
        )
        assert collapsed == [{"adult": True}]
    finally:
        await session.close()


def _run_bolt_model_query(
    port: int,
    name: str,
    uri: str,
    dialect: str,
    *,
    async_check: bool = False,
) -> None:
    _skip_or_fail(port, name)
    session = Session(uri, dialect=dialect, enable_identity_map=True, pool_size=1)
    cleanup_labels = (
        LABEL,
        TYPED_LABEL,
        REQUIRED_LABEL,
        NOKEY_LABEL,
        EMPTY_LABEL,
        DEFAULTED_LABEL,
        NULLABLE_LABEL,
    )
    try:
        for cleanup_label in cleanup_labels:
            session.execute(f"MATCH (n:{cleanup_label}) DETACH DELETE n")
        session.execute(
            f"CREATE (:{LABEL} {{id: 'a', name: 'Ada', age: 36}}), "
            f"(:{LABEL} {{id: 'b', name: 'Bob', age: 17}}), "
            f"(:{DEFAULTED_LABEL} {{id: 'd', name: 'NoAge'}}), "
            f"(:{NULLABLE_LABEL} {{id: 'n1'}}), "
            f"(:{TYPED_LABEL} {{id: 'a', born: '2000-01-02', "
            f"seen: '2000-01-02T03:04:05', amount: 1.5}}), "
            f"(:{TYPED_LABEL} {{id: 'b', born: null, seen: null, amount: 2.0}}), "
            f"(:{REQUIRED_LABEL} {{id: 'r1'}}), "
            f"(:{NOKEY_LABEL} {{text: 'one'}}), "
            f"(:{EMPTY_LABEL} {{marker: 'x'}})"
        )
        rows = _query_rows(session)
        _assert_hydrated(session, rows)
        first = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
        assert isinstance(first, ZzModelQueryPerson)
        assert first is rows[0]
        if async_check:
            asyncio.run(_assert_async_model_query_contract(uri=uri, dialect=dialect))
        _assert_extended_model_contracts(session, flush_supported=True, empty_supported=True)
        disabled = Session(uri, dialect=dialect, enable_identity_map=False, pool_size=1)
        try:
            _assert_identity_map_disabled(disabled)
        finally:
            disabled.close()
    finally:
        try:
            for cleanup_label in cleanup_labels:
                session.execute(f"MATCH (n:{cleanup_label}) DETACH DELETE n")
        finally:
            session.close()


def test_live_neo4j_session_query_model() -> None:
    _run_bolt_model_query(
        NEO4J_PORT,
        "Neo4j 5.26",
        f"bolt://neo4j:{PW}@{HOST}:{NEO4J_PORT}",
        "cypher",
        async_check=True,
    )


def test_live_memgraph_session_query_model() -> None:
    _run_bolt_model_query(
        MEMGRAPH_PORT,
        "Memgraph",
        f"bolt://{HOST}:{MEMGRAPH_PORT}",
        "cypher",
    )


def test_live_falkordb_session_query_model() -> None:
    _skip_or_fail(FALKORDB_PORT, "FalkorDB")
    redis = pytest.importorskip("redis")
    graph = f"{PREFIX}fb_{uuid.uuid4().hex[:8]}"
    client = redis.Redis(host=HOST, port=FALKORDB_PORT, decode_responses=True)
    session = Session(
        f"falkordb://{HOST}:{FALKORDB_PORT}/{graph}",
        enable_identity_map=True,
        pool_size=1,
    )
    try:
        session.execute(f"CREATE (:{LABEL} {{id: 'a', name: 'Ada', age: 36}})")
        session.execute(f"CREATE (:{LABEL} {{id: 'b', name: 'Bob', age: 17}})")
        session.execute(f"CREATE (:{DEFAULTED_LABEL} {{id: 'd', name: 'NoAge'}})")
        session.execute(f"CREATE (:{NULLABLE_LABEL} {{id: 'n1'}})")
        session.execute(
            f"CREATE (:{TYPED_LABEL} {{id: 'a', born: '2000-01-02', "
            f"seen: '2000-01-02T03:04:05', amount: 1.5}}), "
            f"(:{TYPED_LABEL} {{id: 'b', born: null, seen: null, amount: 2.0}}), "
            f"(:{REQUIRED_LABEL} {{id: 'r1'}}), "
            f"(:{NOKEY_LABEL} {{text: 'one'}}), "
            f"(:{EMPTY_LABEL} {{marker: 'x'}})"
        )
        rows = _query_rows(session)
        _assert_hydrated(session, rows)
        first = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
        assert isinstance(first, ZzModelQueryPerson)
        assert first is rows[0]
        _assert_extended_model_contracts(session, flush_supported=True, empty_supported=True)
        disabled = Session(
            f"falkordb://{HOST}:{FALKORDB_PORT}/{graph}",
            enable_identity_map=False,
            pool_size=1,
        )
        try:
            _assert_identity_map_disabled(disabled)
        finally:
            disabled.close()
    finally:
        session.close()
        client.delete(graph)
        client.close()


def test_live_age_session_query_model() -> None:
    _skip_or_fail(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"{PREFIX}age_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{AGE_PORT}/voyager_graph"
    raw = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                f"CREATE (:{LABEL} {{id: 'a', name: 'Ada', age: 36}}), "
                f"(:{LABEL} {{id: 'b', name: 'Bob', age: 17}}), "
                f"(:{DEFAULTED_LABEL} {{id: 'd', name: 'NoAge'}}), "
                f"(:{NULLABLE_LABEL} {{id: 'n1'}}), "
                f"(:{TYPED_LABEL} {{id: 'a', born: '2000-01-02', "
                f"seen: '2000-01-02T03:04:05', amount: 1.50}}), "
                f"(:{TYPED_LABEL} {{id: 'b', born: null, seen: null, amount: 2.00}}), "
                f"(:{REQUIRED_LABEL} {{id: 'r1'}}), "
                f"(:{NOKEY_LABEL} {{text: 'one'}}), "
                f"(:{EMPTY_LABEL} {{marker: 'x'}}) $$) AS (res agtype);"
            )
        session = Session(
            bridge=create_bridge(uri),
            dialect="age",
            graph_name=graph,
            enable_identity_map=True,
        )
        try:
            rows = _query_rows(session)
            _assert_hydrated(session, rows)
            _assert_extended_model_contracts(session, flush_supported=True, empty_supported=True)
            disabled = Session(
                bridge=create_bridge(uri),
                dialect="age",
                graph_name=graph,
                enable_identity_map=False,
            )
            try:
                _assert_identity_map_disabled(disabled)
            finally:
                disabled.close()
        finally:
            session.close()
    finally:
        with raw.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        raw.close()


def test_live_pg19_session_query_model() -> None:
    _skip_or_fail(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    table = f"{PREFIX}person_{suffix}"
    typed_table = f"{PREFIX}typed_{suffix}"
    required_table = f"{PREFIX}required_{suffix}"
    nokey_table = f"{PREFIX}nokey_{suffix}"
    empty_table = f"{PREFIX}empty_{suffix}"
    defaulted_table = f"{PREFIX}defaulted_{suffix}"
    nullable_table = f"{PREFIX}nullable_{suffix}"
    graph = f"{PREFIX}pg_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{PG19_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {table} (id TEXT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(f"INSERT INTO {table} VALUES ('a', 'Ada', 36), ('b', 'Bob', 17)")
            cur.execute(
                f"CREATE TABLE {defaulted_table} (id TEXT PRIMARY KEY, name TEXT, age INTEGER)"
            )
            cur.execute(f"INSERT INTO {defaulted_table} VALUES ('d', 'NoAge', NULL)")
            cur.execute(
                f"CREATE TABLE {nullable_table} (id TEXT PRIMARY KEY, note TEXT, age INTEGER)"
            )
            cur.execute(
                f"INSERT INTO {nullable_table} VALUES ('n1', NULL, 5), ('n2', 'present', NULL)"
            )
            cur.execute(
                f"CREATE TABLE {typed_table} (id TEXT PRIMARY KEY, born DATE, seen TIMESTAMP, "
                f"amount NUMERIC(10, 2))"
            )
            cur.execute(
                f"INSERT INTO {typed_table} VALUES "
                f"('a', DATE '2000-01-02', TIMESTAMP '2000-01-02 03:04:05', 1.50), "
                f"('b', NULL, NULL, 2.00)"
            )
            cur.execute(f"CREATE TABLE {required_table} (id TEXT PRIMARY KEY, loc TEXT)")
            cur.execute(f"INSERT INTO {required_table} VALUES ('r1', NULL)")
            cur.execute(f"CREATE TABLE {nokey_table} (id TEXT PRIMARY KEY, text TEXT)")
            cur.execute(f"INSERT INTO {nokey_table} VALUES ('n1', 'one')")
            cur.execute(f"CREATE TABLE {empty_table} (id TEXT PRIMARY KEY)")
            cur.execute(f"INSERT INTO {empty_table} VALUES ('e1')")
            cur.execute(
                f"CREATE PROPERTY GRAPH {graph} VERTEX TABLES ("
                f'{table} KEY (id) LABEL "{LABEL}" PROPERTIES (id, name, age), '
                f'{typed_table} KEY (id) LABEL "{TYPED_LABEL}" PROPERTIES (id, born, seen, amount), '
                f'{required_table} KEY (id) LABEL "{REQUIRED_LABEL}" PROPERTIES (id, loc), '
                f'{nokey_table} KEY (id) LABEL "{NOKEY_LABEL}" PROPERTIES (text), '
                f'{empty_table} KEY (id) LABEL "{EMPTY_LABEL}" PROPERTIES (id), '
                f'{defaulted_table} KEY (id) LABEL "{DEFAULTED_LABEL}" PROPERTIES (id, name, age), '
                f'{nullable_table} KEY (id) LABEL "{NULLABLE_LABEL}" PROPERTIES (id, note, age))'
            )
        session = Session(
            uri,
            dialect="sql_pgq",
            backend="native",
            graph_name=graph,
            enable_identity_map=True,
            pool_size=1,
        )
        try:
            rows = _query_rows(session)
            _assert_hydrated(session, rows)
            first = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
            assert isinstance(first, ZzModelQueryPerson)
            assert first is rows[0]
            asyncio.run(
                _assert_async_model_query_contract(
                    uri=uri,
                    dialect="sql_pgq",
                    graph_name=graph,
                )
            )
            _assert_extended_model_contracts(session, flush_supported=False, empty_supported=False)
            disabled = Session(
                uri,
                dialect="sql_pgq",
                backend="native",
                graph_name=graph,
                enable_identity_map=False,
                pool_size=1,
            )
            try:
                _assert_identity_map_disabled(disabled)
            finally:
                disabled.close()
        finally:
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
            for drop_table in (
                table,
                typed_table,
                required_table,
                nokey_table,
                empty_table,
                defaulted_table,
                nullable_table,
            ):
                cur.execute(f"DROP TABLE IF EXISTS {drop_table}")
        conn.close()


def test_live_duckpgq_session_query_model() -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as exc:
        con.close()
        message = f"DuckPGQ extension is not available: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)

    suffix = uuid.uuid4().hex[:8]
    table = f"{PREFIX}duck_person_{suffix}"
    typed_table = f"{PREFIX}duck_typed_{suffix}"
    required_table = f"{PREFIX}duck_required_{suffix}"
    nokey_table = f"{PREFIX}duck_nokey_{suffix}"
    empty_table = f"{PREFIX}duck_empty_{suffix}"
    defaulted_table = f"{PREFIX}duck_defaulted_{suffix}"
    nullable_table = f"{PREFIX}duck_nullable_{suffix}"
    graph = f"{PREFIX}duck_{suffix}"
    try:
        con.execute(f"CREATE TABLE {table} (id VARCHAR PRIMARY KEY, name VARCHAR, age INTEGER)")
        con.execute(f"INSERT INTO {table} VALUES ('a', 'Ada', 36), ('b', 'Bob', 17)")
        con.execute(
            f"CREATE TABLE {defaulted_table} (id VARCHAR PRIMARY KEY, name VARCHAR, age INTEGER)"
        )
        con.execute(f"INSERT INTO {defaulted_table} VALUES ('d', 'NoAge', NULL)")
        con.execute(
            f"CREATE TABLE {nullable_table} (id VARCHAR PRIMARY KEY, note VARCHAR, age INTEGER)"
        )
        con.execute(f"INSERT INTO {nullable_table} VALUES ('n1', NULL, 5), ('n2', 'present', NULL)")
        con.execute(
            f"CREATE TABLE {typed_table} (id VARCHAR PRIMARY KEY, born DATE, seen TIMESTAMP, "
            f"amount DECIMAL(10, 2))"
        )
        con.execute(
            f"INSERT INTO {typed_table} VALUES "
            f"('a', DATE '2000-01-02', TIMESTAMP '2000-01-02 03:04:05', 1.50), "
            f"('b', NULL, NULL, 2.00)"
        )
        con.execute(f"CREATE TABLE {required_table} (id VARCHAR PRIMARY KEY, loc VARCHAR)")
        con.execute(f"INSERT INTO {required_table} VALUES ('r1', NULL)")
        con.execute(f"CREATE TABLE {nokey_table} (id VARCHAR PRIMARY KEY, text VARCHAR)")
        con.execute(f"INSERT INTO {nokey_table} VALUES ('n1', 'one')")
        con.execute(f"CREATE TABLE {empty_table} (id VARCHAR PRIMARY KEY)")
        con.execute(f"INSERT INTO {empty_table} VALUES ('e1')")
        con.execute(
            f"CREATE PROPERTY GRAPH {graph} VERTEX TABLES ("
            f'{table} LABEL "{LABEL}", '
            f'{typed_table} LABEL "{TYPED_LABEL}", '
            f'{required_table} LABEL "{REQUIRED_LABEL}", '
            f'{nokey_table} LABEL "{NOKEY_LABEL}", '
            f'{empty_table} LABEL "{EMPTY_LABEL}", '
            f'{defaulted_table} LABEL "{DEFAULTED_LABEL}", '
            f'{nullable_table} LABEL "{NULLABLE_LABEL}")'
        )
        session = Session(
            bridge=con,
            dialect="duckpgq",
            graph_name=graph,
            enable_identity_map=True,
        )
        rows = _query_rows(session)
        _assert_hydrated(session, rows)
        first = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
        assert isinstance(first, ZzModelQueryPerson)
        assert first is rows[0]
        _assert_extended_model_contracts(session, flush_supported=False, empty_supported=False)
        disabled = Session(
            bridge=con,
            dialect="duckpgq",
            graph_name=graph,
            enable_identity_map=False,
        )
        try:
            _assert_identity_map_disabled(disabled)
        finally:
            disabled.close()
    finally:
        con.close()


def test_live_age_string_fields_not_double_decoded() -> None:
    _skip_or_fail(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"{PREFIX}age_str_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{AGE_PORT}/voyager_graph"
    raw = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                f"CREATE (:{AGE_STRINGS_LABEL} {{id: '123', code: '123', flag_text: 'true', "
                f"null_text: 'null', float_text: '1.5', count: 7, active: true}}) $$) "
                "AS (res agtype);"
            )
        session = Session(
            bridge=create_bridge(uri),
            dialect="age",
            graph_name=graph,
            enable_identity_map=True,
        )
        try:
            rows = session.query(ZzModelQueryAgeStrings).all()
            assert len(rows) == 1
            row = rows[0]
            assert row.id == "123" and type(row.id) is str
            assert row.code == "123" and type(row.code) is str
            assert row.flag_text == "true" and type(row.flag_text) is str
            assert row.null_text == "null" and type(row.null_text) is str
            assert row.float_text == "1.5" and type(row.float_text) is str
            assert row.count == 7 and type(row.count) is int
            assert row.active is True
            assert session.get(ZzModelQueryAgeStrings, "123") is row
        finally:
            session.close()
    finally:
        with raw.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        raw.close()


def test_live_relate_session_query_model() -> None:
    relate = pytest.importorskip("relate")
    conn = relate.connect(":memory:")
    session = Session(bridge=conn, dialect="cypher", enable_identity_map=True)
    try:
        session.execute(
            f"CREATE (:{LABEL} {{id: 'a', name: 'Ada', age: 36}}), "
            f"(:{LABEL} {{id: 'b', name: 'Bob', age: 17}}), "
            f"(:{DEFAULTED_LABEL} {{id: 'd', name: 'NoAge'}}), "
            f"(:{NULLABLE_LABEL} {{id: 'n1'}}), "
            f"(:{TYPED_LABEL} {{id: 'a', born: '2000-01-02', "
            f"seen: '2000-01-02T03:04:05', amount: 1.5}}), "
            f"(:{TYPED_LABEL} {{id: 'b', born: null, seen: null, amount: 2.0}}), "
            f"(:{REQUIRED_LABEL} {{id: 'r1'}}), "
            f"(:{NOKEY_LABEL} {{text: 'one'}}), "
            f"(:{EMPTY_LABEL} {{marker: 'x'}})"
        )
        rows = _query_rows(session)
        _assert_hydrated(session, rows)
        first = session.query(ZzModelQueryPerson).where(ZzModelQueryPerson.id == "a").first()
        assert isinstance(first, ZzModelQueryPerson)
        assert first is rows[0]
        _assert_extended_model_contracts(session, flush_supported=True, empty_supported=True)

        disabled_conn = relate.connect(":memory:")
        disabled = Session(bridge=disabled_conn, dialect="cypher", enable_identity_map=False)
        try:
            disabled.execute(
                f"CREATE (:{LABEL} {{id: 'a', name: 'Ada', age: 36}}), "
                f"(:{LABEL} {{id: 'b', name: 'Bob', age: 17}})"
            )
            _assert_identity_map_disabled(disabled)
        finally:
            disabled.close()
    finally:
        session.close()


def test_live_point_literals_per_engine() -> None:
    point = Point(latitude=48.85, longitude=2.35)
    cypher_targets = [
        (NEO4J_PORT, "Neo4j 5.26", f"bolt://neo4j:{PW}@{HOST}:{NEO4J_PORT}", "cypher", None),
        (MEMGRAPH_PORT, "Memgraph", f"bolt://{HOST}:{MEMGRAPH_PORT}", "cypher", None),
        (FALKORDB_PORT, "FalkorDB", f"falkordb://{HOST}:{FALKORDB_PORT}", "falkordb", "fb"),
    ]
    for port, name, uri, dialect, graph_kind in cypher_targets:
        _skip_or_fail(port, name)
        graph = None
        client = None
        if graph_kind == "fb":
            redis = pytest.importorskip("redis")
            graph = f"{PREFIX}pt_{uuid.uuid4().hex[:8]}"
            uri = f"{uri}/{graph}"
            client = redis.Redis(host=HOST, port=FALKORDB_PORT, decode_responses=True)
        session = Session(uri, dialect=dialect, backend="native", pool_size=1)
        try:
            compiled = Query().return_(v=point).compile(dialect)
            value = session.execute(compiled).all()[0]["v"]
            assert isinstance(value, Point)
            assert value.srid == 4326
            assert math.isclose(value.x, point.x, abs_tol=1e-4)
            assert math.isclose(value.y, point.y, abs_tol=1e-4)
        finally:
            session.close()
            if client is not None and graph is not None:
                client.delete(graph)
                client.close()

    for port, name, dialect in (
        (AGE_PORT, "Apache AGE", "age"),
        (PG19_PORT, "PostgreSQL 19", "sql_pgq"),
    ):
        _skip_or_fail(port, name)
        with pytest.raises(VoyagerError) as exc_info:
            Query().return_(v=point).compile(dialect)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Point" in str(exc_info.value)

    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        try:
            con.execute("LOAD duckpgq;")
        except Exception as exc:
            message = f"DuckPGQ extension is not available: {exc}"
            if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
                pytest.fail(message)
            pytest.skip(message)
        with pytest.raises(VoyagerError) as exc_info:
            Query().return_(v=point).compile("duck_pgq")
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Point" in str(exc_info.value)
    finally:
        con.close()


def test_live_falkordb_label_expression_guard() -> None:
    _skip_or_fail(FALKORDB_PORT, "FalkorDB")
    redis = pytest.importorskip("redis")
    graph = f"{PREFIX}labels_{uuid.uuid4().hex[:8]}"
    client = redis.Redis(host=HOST, port=FALKORDB_PORT, decode_responses=True)
    session = Session(
        f"falkordb://{HOST}:{FALKORDB_PORT}/{graph}",
        dialect="falkordb",
        pool_size=1,
    )
    try:
        session.execute(
            "CREATE (a:zz_feat611_A:zz_feat611_B {name: 'ab'}), (b:zz_feat611_B {name: 'b'}) "
            "CREATE (a)-[:zz_feat611_T1 {name: 'e1'}]->(b)"
        )
        node_query = Query.match_node(
            "n", labels=label("zz_feat611_A") & label("zz_feat611_B")
        ).return_(n="n.name")
        compiled_node = node_query.compile("falkordb")
        assert compiled_node.statement == ("MATCH (n:zz_feat611_A:zz_feat611_B) RETURN n.name AS n")
        assert session.execute(compiled_node).all() == [{"n": "ab"}]

        edge_query = (
            Query.match_node("a", labels=["zz_feat611_A"])
            .to(label("zz_feat611_T1") | label("zz_feat611_T2"), "r")
            .node("b", labels=["zz_feat611_B"])
            .return_(a="a.name")
        )
        compiled_edge = edge_query.compile("falkordb")
        assert compiled_edge.statement == (
            "MATCH (a:zz_feat611_A)-[r:zz_feat611_T1|zz_feat611_T2]->(b:zz_feat611_B) "
            "RETURN a.name AS a"
        )
        assert session.execute(compiled_edge).all() == [{"a": "ab"}]

        refused = [
            Query.match_node("n", labels=label("zz_feat611_A") | label("zz_feat611_B")),
            Query.match_node("n", labels=~label("zz_feat611_A")),
            Query.match_node("n", labels=ANY_LABEL),
            (
                Query.match_node("a", labels=["zz_feat611_A"])
                .to(~label("zz_feat611_T1"), "r")
                .node("b", labels=["zz_feat611_B"])
            ),
            (
                Query.match_node("a", labels=["zz_feat611_A"])
                .to(label("zz_feat611_T1") & label("zz_feat611_T2"), "r")
                .node("b", labels=["zz_feat611_B"])
            ),
            (
                Query.match_node("a", labels=["zz_feat611_A"])
                .to(ANY_LABEL, "r")
                .node("b", labels=["zz_feat611_B"])
            ),
        ]
        for query in refused:
            with pytest.raises(VoyagerError) as exc_info:
                query.compile("falkordb")
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "falkordb" in str(exc_info.value).lower()
    finally:
        session.close()
        client.delete(graph)
        client.close()
