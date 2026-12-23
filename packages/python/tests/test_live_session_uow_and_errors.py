"""Live tests for Python session results, flush retry, UoW and error parity.

Every test skips when its target database is unreachable unless
``VOYAGER_LIVE_REQUIRED=1`` is set.
"""

from __future__ import annotations

import asyncio
import json
import os
import socket
import uuid
import warnings
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pyarrow as pa
import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncSession,
    Duration,
    Field,
    GraphNode,
    GraphPath,
    GraphRelationship,
    Mapped,
    MigrationRunner,
    Node,
    Point,
    Query,
    ReadOnlyViolation,
    Relationship,
    RelationshipTo,
    Session,
    VoyagerError,
    VoyagerTransactionError,
    lit,
    node,
    relationship,
)
from voyager_ogm.expressions import FunctionExpr
from voyager_ogm.models import reset_alias_counters

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
PASSWORD = "voyagerpass123"
NEO4J_URI = f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J_PORT}"
AGE_URI = f"postgresql://postgres:{PASSWORD}@{HOST}:{AGE_PORT}/voyager_graph"
PG19_URI = f"postgresql://postgres:{PASSWORD}@{HOST}:{PG19_PORT}/voyager_graph"

RESULT_LABEL = "ZzSessionExportNode"
RESULT_REL = "ZZ_SESSION_EXPORT_KNOWS"
FLUSH_LABEL = "ZzFlushRetryNode"
FLUSH_ONE = "ZZ_FLUSH_RETRY_ONE"
FLUSH_TWO = "ZZ_FLUSH_RETRY_TWO"
STREAM_LABEL = "ZzSessionStreamErrorNode"
STREAM_TABLE = "zz_session_stream_error_rows"
STREAM_GRAPH = "zz_session_stream_error_graph"
COMMIT_TABLE = "zz_session_commit_error"
COMMIT_GRAPH = "zz_session_commit_error_graph"
COMMIT_FUNCTION = "zz_f717_deferred_duplicate"
READONLY_TABLE = "zz_session_readonly_guard"


@node(label=RESULT_LABEL)
class SessionExportNode(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()


@relationship(type_name=RESULT_REL, source_node=SessionExportNode, target_node=SessionExportNode)
class SessionExportKnows(Relationship):
    w: Mapped[int] = Field()


@node(label=FLUSH_LABEL)
class FlushRetryNode(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    one: RelationshipTo[FlushRetryNode] = RelationshipTo(
        target="FlushRetryNode", rel_type=FLUSH_ONE
    )
    two: RelationshipTo[FlushRetryNode] = RelationshipTo(
        target="FlushRetryNode", rel_type=FLUSH_TWO
    )


@node(label="ZzUuidResultNode")
class UuidResultNode(Node):
    id: Mapped[int] = Field(primary_key=True)
    u: Mapped[str] = Field()


@node(label=STREAM_LABEL)
class StreamErrorRow(Node):
    id: Mapped[int] = Field(primary_key=True)
    i: Mapped[int] = Field()


@node(label="ZzF717ReadOnlyGuard")
class ReadOnlyGuardNode(Node):
    id: Mapped[int] = Field(primary_key=True)


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(port: int, engine: str) -> None:
    if _port_open(port):
        return
    message = f"{engine} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in ("1", "true", "yes"):
        pytest.fail(message)
    print(f"[SKIP] {message}")
    pytest.skip(message)


def _write_revision(root: Path, payload: dict[str, Any]) -> None:
    (root / f"{payload['id']}.json").write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )


def _neo4j_driver() -> Any:
    neo4j = pytest.importorskip("neo4j")
    return neo4j.GraphDatabase.driver(
        f"bolt://{HOST}:{NEO4J_PORT}",
        auth=("neo4j", PASSWORD),
        connection_timeout=3.0,
    )


def _assert_export_types(row: dict[str, Any]) -> None:
    assert isinstance(row["a"], GraphNode)
    assert isinstance(row["r"], GraphRelationship)
    assert isinstance(row["b"], GraphNode)
    assert isinstance(row["path"], GraphPath)
    assert isinstance(row["pt"], Point)
    assert isinstance(row["dur"], Duration)
    assert row["a"]["name"] == "A"
    assert row["r"]["w"] == 1
    assert row["dur"] == Duration(days=1)


def _result_export_query() -> Query:
    a = SessionExportNode.alias("a")
    b = SessionExportNode.alias("b")
    r = SessionExportKnows.alias("r")
    return (
        Query.match()
        .path_variable("path")
        .node(a)
        .to(r)
        .node(b)
        .where(a.id == "a")
        .return_(
            a,
            r,
            b,
            "path",
            pt=lit(Point(latitude=1.0, longitude=2.0)),
            dur=lit(Duration(days=1)),
        )
    )


# --- native/bridge result exports and iter_batches order ---


@pytest.mark.parametrize("backend", ["native", "bridge"])
@pytest.mark.parametrize(
    "export_order",
    [
        (),
        ("arrow",),
        ("polars",),
        ("arrow", "polars"),
        ("polars", "arrow"),
        ("arrow", "arrow"),
    ],
)
def test_live_neo4j_result_exports_and_iter_batches_keep_python_types(
    backend: str, export_order: tuple[str, ...]
) -> None:
    _require(NEO4J_PORT, "Neo4j")
    driver = _neo4j_driver()
    try:
        with driver.session() as s:
            s.run(f"MATCH (n:{RESULT_LABEL}) DETACH DELETE n").consume()
            s.run(
                f"CREATE (a:{RESULT_LABEL} {{id:'a', name:'A'}})"
                f"-[:{RESULT_REL} {{w:1}}]->"
                f"(b:{RESULT_LABEL} {{id:'b', name:'B'}})"
            ).consume()

        query = _result_export_query()
        session = Session(NEO4J_URI, dialect="cypher", backend=backend)
        try:
            result = session.execute(query)
            for export in export_order:
                getattr(result, f"to_{export}")()

            row = result.all()[0]
            _assert_export_types(row)
            dict_rows = [
                record
                for batch in result.iter_batches(batch_size=1, as_format="dicts")
                for record in batch
            ]
            assert dict_rows == result.all()
            _assert_export_types(dict_rows[0])

            arrow_batches = list(result.iter_batches(batch_size=1, as_format="arrow"))
            assert len(arrow_batches) == 1
            schema = arrow_batches[0].schema
            assert schema.field("a").metadata == {
                b"voyager.encoding": b"json",
                b"voyager.kind": b"node",
            }
            assert schema.field("r").metadata[b"voyager.kind"] == b"relationship"
            assert schema.field("pt").metadata == {b"voyager.type": b"point"}

            polars_batches = list(result.iter_batches(batch_size=1, as_format="polars"))
            assert sum(batch.height for batch in polars_batches) == 1
        finally:
            session.close()
    finally:
        with driver.session() as s:
            s.run(f"MATCH (n:{RESULT_LABEL}) DETACH DELETE n").consume()
        driver.close()


def test_live_pg19_uuid_result_export_order_keeps_uuid() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    table = "zz_uuid_result_node"
    graph = "zz_uuid_result_graph"
    expected = uuid.UUID("12345678-1234-5678-1234-567812345678")
    conn = psycopg.connect(PG19_URI, autocommit=True, connect_timeout=3)
    try:
        conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
        conn.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        conn.execute(
            f'CREATE TABLE "{table}" (id BIGINT PRIMARY KEY, u UUID NOT NULL);'
            f"INSERT INTO \"{table}\" VALUES (1, '{expected}');"
            f'CREATE PROPERTY GRAPH "{graph}" VERTEX TABLES ('
            f'"{table}" LABEL "ZzUuidResultNode" PROPERTIES (id, u))'
        )

        p = UuidResultNode.alias("p")
        query = Query.match(p).where(p.id == 1).return_(u=p.u)
        graph_uri = f"{PG19_URI}?graph={graph}"
        for export_order in (("polars",), ("arrow",), ()):
            session = Session(graph_uri, dialect="sql_pgq", backend="native")
            try:
                result = session.execute(query)
                for export in export_order:
                    getattr(result, f"to_{export}")()
                assert result.to_polars().height == 1
                assert result.to_arrow().schema.field("u").type == pa.uuid()
                row = result.all()[0]
                assert row["u"] == expected
                assert isinstance(row["u"], uuid.UUID)
            finally:
                session.close()
    finally:
        try:
            conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
            conn.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        finally:
            conn.close()


# --- to_arrow_reader null probe and drift across sync/async and backends ---


def _exercise_arrow_reader_sync(session: Any) -> None:
    query = Query.unwind("vals", "v").return_("v")
    with session.stream(query, {"vals": [None, None, 3, 4]}, fetch_size=2) as stream:
        reader = stream.to_arrow_reader()
        assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
        assert reader.read_all().to_pydict() == {"v": [None, None, 3, 4]}
    with session.stream(query, {"vals": [1, 2, 3, 4, 5, 6, 7, "8", "9"]}, fetch_size=7) as stream:
        reader = stream.to_arrow_reader()
        assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
        with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
            reader.read_all()


async def _exercise_arrow_reader_async(session: Any) -> None:
    query = Query.unwind("vals", "v").return_("v")
    async with session.stream(query, {"vals": [None, None, 3, 4]}, fetch_size=2) as stream:
        reader = await stream.to_arrow_reader()
        assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
        assert reader.read_all().to_pydict() == {"v": [None, None, 3, 4]}
    async with session.stream(
        query, {"vals": [1, 2, 3, 4, 5, 6, 7, "8", "9"]}, fetch_size=7
    ) as stream:
        reader = await stream.to_arrow_reader()
        assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
        with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
            reader.read_all()


@pytest.mark.parametrize("backend", ["bridge", "native"])
def test_live_neo4j_stream_arrow_reader_sync_matches_across_backends(backend: str) -> None:
    _require(NEO4J_PORT, "Neo4j")
    session = Session(NEO4J_URI, dialect="cypher", backend=backend)
    try:
        _exercise_arrow_reader_sync(session)
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["bridge", "native"])
def test_live_neo4j_stream_arrow_reader_async_matches_across_backends(backend: str) -> None:
    _require(NEO4J_PORT, "Neo4j")

    async def run() -> None:
        session = AsyncSession(NEO4J_URI, dialect="cypher", backend=backend)
        try:
            await _exercise_arrow_reader_async(session)
        finally:
            await session.close()

    asyncio.run(run())


# --- flush retry after partial failure does not duplicate nodes/edges ---


@contextmanager
def _flush_session(engine: str) -> Iterator[Session]:
    if engine == "neo4j":
        _require(NEO4J_PORT, "Neo4j")
        session = Session(NEO4J_URI, dialect="cypher", backend="native", enable_identity_map=True)
        try:
            session.execute(f"MATCH (n:{FLUSH_LABEL}) DETACH DELETE n")
            yield session
        finally:
            try:
                session.execute(f"MATCH (n:{FLUSH_LABEL}) DETACH DELETE n")
            finally:
                session.close()
        return

    _require(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"zz_flush_retry_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(AGE_URI, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        session = Session(
            AGE_URI, dialect="age", graph_name=graph, backend="native", enable_identity_map=True
        )
        try:
            yield session
        finally:
            session.close()
    finally:
        try:
            with conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            conn.close()


@pytest.mark.parametrize("engine", ["neo4j", "age"])
def test_live_flush_retry_after_partial_failure_does_not_duplicate(engine: str) -> None:
    with _flush_session(engine) as session:
        alice = FlushRetryNode(id="zz_flush_retry_a", name="Alice")
        bob = FlushRetryNode(id="zz_flush_retry_b", name="Bob")
        carol = FlushRetryNode(id="zz_flush_retry_c", name="Carol")
        for person in (alice, bob, carol):
            session.register(person)

        failed = {"done": False}

        def before(statement: str, _params: dict[str, Any]) -> None:
            if FLUSH_TWO in statement and not failed["done"]:
                failed["done"] = True
                raise RuntimeError("injected partial flush failure")

        session.add_hook(before_execute=before)
        alice.one.connect(bob)
        alice.two.connect(carol)
        with pytest.raises(RuntimeError, match="injected partial flush failure"):
            session.flush()
        assert len(session._pending_relationships) == 1

        session.flush()
        assert session._pending_relationships == []

        p = FlushRetryNode.alias("p")
        nodes = session.execute(Query.match(p).return_(node_id=p.id)).all()
        assert sorted(row["node_id"] for row in nodes) == [
            "zz_flush_retry_a",
            "zz_flush_retry_b",
            "zz_flush_retry_c",
        ]
        assert [target.id for target in alice.one.all(refresh=True)] == ["zz_flush_retry_b"]
        assert [target.id for target in alice.two.all(refresh=True)] == ["zz_flush_retry_c"]


# --- MigrationRunner(session) keeps session dialect and database ---


def test_live_age_migration_runner_session_keeps_age_dialect(tmp_path: Path) -> None:
    _require(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"zz_migration_session_{uuid.uuid4().hex[:8]}"
    conn = psycopg.connect(AGE_URI, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": "0001_age_node",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": "ZzAgeSessionNode",
                        "labels": ["ZzAgeSessionNode"],
                        "primary_key": "id",
                        "properties": {
                            "id": {"type": "STRING", "primary_key": True, "nullable": False},
                            "name": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
                "downgrade": [],
            },
        )
        session = Session(AGE_URI, dialect="age", graph_name=graph, backend="native")
        try:
            runner = MigrationRunner(session, tmp_path, allow_unsupported=True)
            assert runner._dialect == "age"
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                plan = runner.plan()
                expected = MigrationRunner(
                    AGE_URI, tmp_path, dialect="age", graph_name=graph, allow_unsupported=True
                ).plan()
            assert plan["plan_hash"] == expected["plan_hash"]
            statements = [
                stmt
                for rev in plan["revisions"]
                for step in rev["steps"]
                for stmt in step["statements"]
            ]
            assert not any(
                "CREATE TABLE" in stmt or "CREATE PROPERTY GRAPH" in stmt for stmt in statements
            )
        finally:
            session.close()
    finally:
        try:
            with conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            conn.close()


def test_live_neo4j_migration_runner_session_keeps_default_database(tmp_path: Path) -> None:
    _require(NEO4J_PORT, "Neo4j")
    _write_revision(
        tmp_path,
        {
            "schema_version": 1,
            "id": "0001_neo_node",
            "parent": None,
            "upgrade": [
                {
                    "kind": "raw",
                    "dialect": "cypher",
                    "statement": "RETURN 1 AS x",
                }
            ],
            "downgrade": [
                {
                    "kind": "raw",
                    "dialect": "cypher",
                    "statement": "RETURN 1 AS x",
                }
            ],
        },
    )
    session = Session(NEO4J_URI, dialect="neo4j", backend="native", database="system")
    try:
        runner = MigrationRunner(session, tmp_path)
        assert runner._database == "system"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            with pytest.raises(VoyagerError) as session_exc:
                runner.plan()
            with pytest.raises(VoyagerError) as explicit_exc:
                MigrationRunner(NEO4J_URI, tmp_path, database="system").plan()
        assert getattr(session_exc.value, "code", None) == getattr(explicit_exc.value, "code", None)
        assert "system database" in str(session_exc.value).lower()
    finally:
        session.close()


# --- native and bridge error subclasses and transaction/stream wrapping ---


@pytest.mark.parametrize("engine", ["neo4j", "postgres19"])
def test_live_backend_parity_database_errors_use_same_voyager_error(engine: str) -> None:
    if engine == "neo4j":
        _require(NEO4J_PORT, "Neo4j")
        uri = NEO4J_URI
        dialect = "cypher"
    else:
        _require(PG19_PORT, "PostgreSQL 19")
        uri = PG19_URI
        dialect = "sql_pgq"

    query = Query().return_(value=lit(1) / lit(0))
    errors: dict[str, type[BaseException]] = {}
    for backend in ("native", "bridge"):
        session = Session(uri, dialect=dialect, backend=backend)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(query)
            errors[backend] = type(exc_info.value)
        finally:
            session.close()

    assert issubclass(errors["native"], VoyagerError)
    assert issubclass(errors["bridge"], VoyagerError)
    assert errors["bridge"] is errors["native"]


@contextmanager
def _pg_stream_fixture() -> Iterator[str]:
    _require(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    conn = psycopg.connect(PG19_URI, autocommit=True, connect_timeout=3)
    try:
        conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{STREAM_GRAPH}" CASCADE')
        conn.execute(f'DROP TABLE IF EXISTS "{STREAM_TABLE}" CASCADE')
        values = ",".join(f"({i}, {i})" for i in range(1, 11))
        conn.execute(
            f'CREATE TABLE "{STREAM_TABLE}" (id BIGINT PRIMARY KEY, i BIGINT NOT NULL); '
            f'INSERT INTO "{STREAM_TABLE}" VALUES {values}; '
            f'CREATE PROPERTY GRAPH "{STREAM_GRAPH}" VERTEX TABLES ('
            f'"{STREAM_TABLE}" LABEL "{STREAM_LABEL}" PROPERTIES (id, i))'
        )
        yield f"{PG19_URI}?graph={STREAM_GRAPH}"
    finally:
        try:
            conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{STREAM_GRAPH}" CASCADE')
            conn.execute(f'DROP TABLE IF EXISTS "{STREAM_TABLE}" CASCADE')
        finally:
            conn.close()


@contextmanager
def _pg_commit_fixture() -> Iterator[None]:
    _require(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    conn = psycopg.connect(PG19_URI, autocommit=True, connect_timeout=3)
    try:
        conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{COMMIT_GRAPH}" CASCADE')
        conn.execute(f"DROP FUNCTION IF EXISTS {COMMIT_FUNCTION}()")
        conn.execute(f'DROP TABLE IF EXISTS "{COMMIT_TABLE}" CASCADE')
        conn.execute(
            f'CREATE TABLE "{COMMIT_TABLE}" ('
            "id BIGINT PRIMARY KEY, code TEXT, "
            f'CONSTRAINT "{COMMIT_TABLE}_deferred" UNIQUE (code) DEFERRABLE INITIALLY DEFERRED); '
            f'CREATE PROPERTY GRAPH "{COMMIT_GRAPH}" VERTEX TABLES ('
            f'"{COMMIT_TABLE}" LABEL "ZzCommitGuardNode" PROPERTIES (id, code))'
        )
        conn.execute(
            f"CREATE FUNCTION {COMMIT_FUNCTION}() RETURNS integer LANGUAGE plpgsql AS $$ "
            f"BEGIN INSERT INTO \"{COMMIT_TABLE}\" (id, code) VALUES (1, 'dup'), (2, 'dup'); "
            "RETURN 1; END $$"
        )
        yield None
    finally:
        try:
            conn.execute(f'DROP PROPERTY GRAPH IF EXISTS "{COMMIT_GRAPH}" CASCADE')
            conn.execute(f"DROP FUNCTION IF EXISTS {COMMIT_FUNCTION}()")
            conn.execute(f'DROP TABLE IF EXISTS "{COMMIT_TABLE}" CASCADE')
        finally:
            conn.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_explicit_transaction_errors_raise_voyager_subclasses(backend: str) -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    session = Session(PG19_URI, dialect="sql_pgq", backend=backend, pool_size=2)
    try:
        tx = session.transaction()
        try:
            with pytest.raises(VoyagerError) as statement_exc:
                tx.execute(Query().return_(value=lit(1) / lit(0)))
            assert type(statement_exc.value) is VoyagerError
            with pytest.raises(VoyagerTransactionError) as aborted_exc:
                tx.execute(Query().return_(v=lit(1)))
            assert aborted_exc.value.code == "TRANSACTION_ERROR"
        finally:
            try:
                tx.rollback()
            except Exception:
                pass
        assert session.execute(Query().return_(ok=lit(1))).all() == [{"ok": 1}]
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_commit_error_is_wrapped(backend: str) -> None:
    with _pg_commit_fixture():
        session = Session(PG19_URI, dialect="sql_pgq", backend=backend, pool_size=2)
        try:
            tx = session.transaction()
            try:
                tx.execute(Query().return_(inserted=FunctionExpr(COMMIT_FUNCTION, [])))
                with pytest.raises(VoyagerError) as commit_exc:
                    tx.commit()
                assert type(commit_exc.value) is VoyagerError
                assert commit_exc.value.code == "UNIQUE_VIOLATION"
            finally:
                if tx.is_active:
                    tx.rollback()
        finally:
            session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_savepoint_errors_are_wrapped_and_recover(backend: str) -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    session = Session(PG19_URI, dialect="sql_pgq", backend=backend, pool_size=2)
    try:
        tx = session.transaction()
        try:
            with pytest.raises(VoyagerError) as missing_exc:
                tx.rollback_to_savepoint("zz_session_missing_sp")
            assert type(missing_exc.value) is VoyagerError
        finally:
            try:
                tx.rollback()
            except Exception:
                pass

        tx = session.transaction()
        try:
            tx.create_savepoint("zz_session_sp")
            with pytest.raises(VoyagerError) as inner_exc:
                tx.execute(Query().return_(value=lit(1) / lit(0)))
            assert type(inner_exc.value) is VoyagerError
            assert tx.state == "FAILED"
            tx.rollback_to_savepoint("zz_session_sp")
            assert tx.state == "ACTIVE"
            assert tx.execute(Query().return_(ok=lit(1))).all() == [{"ok": 1}]
        finally:
            try:
                tx.rollback()
            except Exception:
                pass
    finally:
        session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_transaction_stream_mid_pull_error_is_wrapped(backend: str) -> None:
    with _pg_stream_fixture() as graph_uri:
        session = Session(graph_uri, dialect="sql_pgq", backend=backend, pool_size=2)
        try:
            row = StreamErrorRow.alias("r")
            query = Query.match(row).return_(i=row.i, value=lit(100) / (lit(10) - row.i))
            tx = session.transaction()
            try:
                batches = 0
                stream = tx.stream(query, fetch_size=2)
                try:
                    with pytest.raises(VoyagerError) as pull_exc:
                        while True:
                            next(stream)
                            batches += 1
                    assert type(pull_exc.value) is VoyagerError
                    assert batches > 0
                finally:
                    stream.close()
            finally:
                try:
                    tx.rollback()
                except Exception:
                    pass
        finally:
            session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_read_only_violation_uses_same_subclass(backend: str) -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    conn = psycopg.connect(PG19_URI, autocommit=True, connect_timeout=3)
    try:
        conn.execute(f'DROP TABLE IF EXISTS "{READONLY_TABLE}" CASCADE')
        conn.execute(f'CREATE TABLE "{READONLY_TABLE}" (id BIGINT PRIMARY KEY)')
        session = Session(PG19_URI, dialect="sql_pgq", backend=backend, pool_size=2, read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation) as exc_info:
                session.execute(Query.create(ReadOnlyGuardNode(id=1)))
            assert type(exc_info.value) is ReadOnlyViolation
            assert exc_info.value.code == "READ_ONLY_VIOLATION"
        finally:
            session.close()
    finally:
        try:
            conn.execute(f'DROP TABLE IF EXISTS "{READONLY_TABLE}" CASCADE')
        finally:
            conn.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("backend", ["native", "bridge"])
async def test_live_pg19_async_transaction_and_stream_errors_are_wrapped(backend: str) -> None:
    with _pg_stream_fixture() as graph_uri:
        session = AsyncSession(graph_uri, dialect="sql_pgq", backend=backend, pool_size=2)
        try:
            tx = session.transaction()
            await tx.begin()
            try:
                with pytest.raises(VoyagerError) as statement_exc:
                    await tx.execute(Query().return_(value=lit(1) / lit(0)))
                assert type(statement_exc.value) is VoyagerError
                with pytest.raises(VoyagerTransactionError) as aborted_exc:
                    await tx.execute(Query().return_(v=lit(1)))
                assert aborted_exc.value.code == "TRANSACTION_ERROR"
            finally:
                try:
                    await tx.rollback()
                except Exception:
                    pass

            row = StreamErrorRow.alias("r")
            query = Query.match(row).return_(i=row.i, value=lit(100) / (lit(10) - row.i))
            tx = session.transaction()
            await tx.begin()
            try:
                batches = 0
                stream = tx.stream(query, fetch_size=2)
                try:
                    with pytest.raises(VoyagerError) as pull_exc:
                        while True:
                            await stream.__anext__()
                            batches += 1
                    assert type(pull_exc.value) is VoyagerError
                    assert batches > 0
                finally:
                    await stream.close()
            finally:
                try:
                    await tx.rollback()
                except Exception:
                    pass
        finally:
            await session.close()
