"""DuckPGQ property-graph DDL runs unprepared, refuses quoted names, and warns."""

from __future__ import annotations

import builtins
import datetime
import json
import shutil
import sqlite3
import subprocess
import warnings
from pathlib import Path

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    SchemaManager,
    Session,
    node,
    plan_migrations_offline,
)
from voyager_ogm._voyager_rs import (
    NativeSchemaRegistry,
    emit_pgq_drop_property_graph_ddl,
    emit_pgq_property_graph_ddl,
)
from voyager_ogm.bridge import (
    AsyncDuckDbBridge,
    AsyncDuckDbBridgeTransaction,
    DuckDbBridge,
    DuckDbBridgeTransaction,
)
from voyager_ogm.errors import (
    ReadOnlyViolation,
    VoyagerInputValueError,
    VoyagerMigrationWarning,
    VoyagerTxWarning,
)
from voyager_ogm.ingestion import BulkIngestionBatch, BulkIngestionPlan
from voyager_ogm.sqlalchemy import PropertyGraph, VertexTableDef
from voyager_ogm.types import Duration

REPO_ROOT = Path(__file__).resolve().parents[3]


@node(label="ZzImplDdlPerson")
class ZzImplDdlPerson(Node):
    """Minimal vertex model used by the DuckPGQ DDL tests."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


class _FakeResult:
    description = None
    columns: tuple[object, ...] = ()
    types: tuple[object, ...] = ()

    def __init__(self, row: tuple[object, ...] | None = None) -> None:
        self._row = row

    def fetchone(self) -> tuple[object, ...] | None:
        return self._row

    def fetchall(self) -> list[tuple[object, ...]]:
        return [] if self._row is None else [self._row]


class _FakeDuckDbConnection:
    """Connection that can reject any prepared execution of property-graph DDL."""

    def __init__(self, *, reject_prepared_ddl: bool = True) -> None:
        self.calls: list[tuple[str, str, tuple[object, ...]]] = []
        self.call_kwargs: list[dict[str, object]] = []
        self.reject_prepared_ddl = reject_prepared_ddl

    def _check(
        self,
        method: str,
        statement: str,
        args: tuple[object, ...],
        kwargs: dict[str, object],
    ) -> None:
        if self.reject_prepared_ddl and "PROPERTY GRAPH" in statement.upper() and (args or kwargs):
            raise AssertionError(
                f"{method} prepared property-graph DDL: args={args!r} kwargs={kwargs!r}"
            )
        self.calls.append((method, statement, args))
        self.call_kwargs.append(dict(kwargs))

    def execute(self, statement: str, *args: object, **kwargs: object) -> _FakeResult:
        self._check("execute", statement, args, kwargs)
        upper = statement.upper()
        if "SELECT LOADED FROM DUCKDB_EXTENSIONS" in upper:
            return _FakeResult((True,))
        if "SELECT CURRENT_SETTING('ACTIVE_GRAMMAR_EXTENSIONS')" in upper:
            return _FakeResult((None,))
        return _FakeResult()

    def sql(self, statement: str, *args: object, **kwargs: object) -> object:
        self._check("sql", statement, args, kwargs)
        return _FakeResult()

    def cursor(self) -> _FakeDuckDbConnection:
        return self

    def close(self) -> None:
        pass

    def ddl_calls(self) -> list[tuple[str, str, tuple[object, ...]]]:
        return [call for call in self.calls if "PROPERTY GRAPH" in call[1].upper()]


def _assert_only_unprepared_ddl(con: _FakeDuckDbConnection) -> None:
    calls = con.ddl_calls()
    assert calls, "expected property-graph DDL to execute"
    for method, _statement, args in calls:
        assert method == "execute", f"property-graph DDL used {method}"
        assert args == (), f"property-graph DDL passed parameters: {args!r}"
    assert not any(method == "sql" for method, _statement, _args in con.calls)


def test_schema_manager_and_bridge_run_property_graph_ddl_unprepared() -> None:
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    session = Session(bridge=bridge, dialect="duckpgq")
    try:
        SchemaManager.create_property_graph(session, "zz_impl_graph", ZzImplDdlPerson)
        SchemaManager.drop_property_graph(session, "zz_impl_graph")
        bridge.execute("CREATE PROPERTY GRAPH zz_impl_g2 VERTEX TABLES (zz_implddlperson)")
        bridge.execute("DROP PROPERTY GRAPH zz_impl_g2")
        bridge.execute("ALTER PROPERTY GRAPH zz_impl_g2 ADD VERTEX TABLES (zz_implddlperson)")
        bridge.execute_to_arrow("CREATE PROPERTY GRAPH zz_impl_g3 VERTEX TABLES (zz_implddlperson)")
        bridge.execute_to_polars("DROP PROPERTY GRAPH zz_impl_g3")
        stream = bridge.stream("CREATE PROPERTY GRAPH zz_impl_g4 VERTEX TABLES (zz_implddlperson)")
        stream.close()
        bridge.execute_bulk(
            "CREATE PROPERTY GRAPH zz_impl_g5 VERTEX TABLES (zz_implddlperson)",
            [{}],
        )
    finally:
        session.close()
    _assert_only_unprepared_ddl(con)


def test_duckdb_transactions_run_property_graph_ddl_unprepared_and_warn() -> None:
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    session = Session(bridge=bridge, dialect="duckpgq")
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with session.transaction() as tx:
                tx.execute("CREATE PROPERTY GRAPH zz_impl_tx VERTEX TABLES (zz_implddlperson)")
            with session.transaction() as tx:
                tx.execute("DROP PROPERTY GRAPH IF EXISTS zz_impl_tx")
            tx = bridge.begin_transaction()
            try:
                tx.execute("CREATE PROPERTY GRAPH zz_impl_tx2 VERTEX TABLES (zz_implddlperson)")
                tx_stream = tx.stream(
                    "CREATE PROPERTY GRAPH zz_impl_tx_stream VERTEX TABLES (zz_implddlperson)"
                )
                tx_stream.close()
                tx.execute_to_arrow(
                    "CREATE PROPERTY GRAPH zz_impl_tx_arrow VERTEX TABLES (zz_implddlperson)"
                )
                tx.execute_to_polars(
                    "CREATE PROPERTY GRAPH zz_impl_tx_polars VERTEX TABLES (zz_implddlperson)"
                )
                tx.execute_bulk(
                    "CREATE PROPERTY GRAPH zz_impl_tx_bulk VERTEX TABLES (zz_implddlperson)",
                    [{}],
                )
                tx.execute("DROP PROPERTY GRAPH IF EXISTS zz_impl_tx2")
            finally:
                tx.commit()
        tx_warnings = [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        assert len(tx_warnings) == 8
        assert all(
            str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ") for w in tx_warnings
        )
    finally:
        session.close()
    _assert_only_unprepared_ddl(con)


@pytest.mark.asyncio
async def test_async_duckdb_paths_run_property_graph_ddl_unprepared() -> None:
    con = _FakeDuckDbConnection()
    bridge = AsyncDuckDbBridge(con)
    session = AsyncSession(bridge=bridge, dialect="duckpgq")
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            await session.execute(
                "CREATE PROPERTY GRAPH zz_impl_async VERTEX TABLES (zz_implddlperson)"
            )
            await session.execute("DROP PROPERTY GRAPH IF EXISTS zz_impl_async")
            arrow = await session.execute_to_arrow(
                "CREATE PROPERTY GRAPH zz_impl_async2 VERTEX TABLES (zz_implddlperson)"
            )
            assert arrow.num_rows == 0
            frame = await session.execute_to_polars("DROP PROPERTY GRAPH IF EXISTS zz_impl_async2")
            assert frame.height == 0
            stream = await session.stream(
                "CREATE PROPERTY GRAPH zz_impl_async3 VERTEX TABLES (zz_implddlperson)"
            )
            await stream.close()
            await bridge.execute_bulk("DROP PROPERTY GRAPH IF EXISTS zz_impl_async3", [{}])
            tx = await bridge.begin_transaction()
            try:
                await tx.execute(
                    "CREATE PROPERTY GRAPH zz_impl_async4 VERTEX TABLES (zz_implddlperson)"
                )
                tx_stream = await tx.stream(
                    "CREATE PROPERTY GRAPH zz_impl_async5 VERTEX TABLES (zz_implddlperson)"
                )
                await tx_stream.close()
                await tx.execute_to_arrow(
                    "CREATE PROPERTY GRAPH zz_impl_async6 VERTEX TABLES (zz_implddlperson)"
                )
                await tx.execute_to_polars(
                    "CREATE PROPERTY GRAPH zz_impl_async7 VERTEX TABLES (zz_implddlperson)"
                )
                await tx.execute_bulk(
                    "CREATE PROPERTY GRAPH zz_impl_async8 VERTEX TABLES (zz_implddlperson)",
                    [{}],
                )
            finally:
                await tx.commit()
        tx_warnings = [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        assert len(tx_warnings) == 5
        assert all(
            str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ") for w in tx_warnings
        )
    finally:
        await session.close()
    _assert_only_unprepared_ddl(con)


def test_execute_bulk_matches_main_for_cypher_plans_and_empty_batches() -> None:
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    escaped = "UNWIND $batch AS row CREATE (n:Person {name: 'O\\'Brien'})"
    result = bridge.execute_bulk(escaped, [{"batch": []}])
    assert result.total_batches == 1
    assert result.total_records == 0
    assert con.calls == []

    unterminated = _FakeDuckDbConnection()
    unterminated_bridge = DuckDbBridge(unterminated)
    empty = unterminated_bridge.execute_bulk("SELECT 'unterminated", [])
    assert empty.total_batches == 0
    assert unterminated.calls == []


def test_transaction_execute_bulk_matches_main_for_cypher_plans_and_empty_batches() -> None:
    escaped = "UNWIND $batch AS row CREATE (n:Person {name: 'O\\'Brien'})"
    for statement, batches, expected_batches in [
        (escaped, [{"batch": []}], 1),
        ("SELECT 'unterminated", [], 0),
    ]:
        con = _FakeDuckDbConnection()
        bridge = DuckDbBridge(con)
        tx = bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                result = tx.execute_bulk(statement, batches)
            assert result.total_batches == expected_batches
            assert tx.state == "ACTIVE"
            assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
            executed = [stmt for method, stmt, _args in con.calls if method == "execute"]
            assert all(stmt in ("BEGIN", "COMMIT", "ROLLBACK") for stmt in executed)
            tx.commit()
            assert tx.state == "COMMITTED"
        finally:
            if tx.is_active:
                tx.rollback()


@pytest.mark.asyncio
async def test_async_transaction_execute_bulk_matches_main_for_cypher_and_empty_batches() -> None:
    escaped = "UNWIND $batch AS row CREATE (n:Person {name: 'O\\'Brien'})"
    for statement, batches, expected_batches in [
        (escaped, [{"batch": []}], 1),
        ("SELECT 'unterminated", [], 0),
    ]:
        con = _FakeDuckDbConnection()
        bridge = AsyncDuckDbBridge(con)
        tx = await bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                result = await tx.execute_bulk(statement, batches)
            assert result.total_batches == expected_batches
            assert tx.state == "ACTIVE"
            assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
            executed = [stmt for method, stmt, _args in con.calls if method == "execute"]
            assert all(stmt in ("BEGIN", "COMMIT", "ROLLBACK") for stmt in executed)
            await tx.commit()
            assert tx.state == "COMMITTED"
        finally:
            if tx.is_active:
                await tx.rollback()


class _ParameterRaisingFakeDuckDbConnection(_FakeDuckDbConnection):
    """Fake connection that rejects non-empty parameter mappings like DuckDB DDL does."""

    def execute(self, statement: str, *args: object, **kwargs: object) -> _FakeResult:
        if args and args[0]:
            self.calls.append(("execute", statement, args))
            raise RuntimeError("Parameter/argument count mismatch")
        return super().execute(statement, *args, **kwargs)


def _install_captured_fallbacks(
    bridge: DuckDbBridge,
) -> list[tuple[str, list[dict[str, object]]]]:
    fallbacks: list[tuple[str, list[dict[str, object]]]] = []

    def _record(
        statement: str,
        batch_data: list[dict[str, object]],
        column_types: dict[str, str] | None = None,
    ) -> None:
        fallbacks.append((statement, list(batch_data)))

    bridge._fallback_bulk_ingest = _record
    return fallbacks


def test_execute_bulk_ddl_takes_unprepared_branch_only_for_empty_effective_parameters() -> None:
    ddl = "CREATE PROPERTY GRAPH zz_impl_bulk_gate VERTEX TABLES (zz_implddlperson)"
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    result = bridge.execute_bulk(ddl, [])
    assert (result.total_batches, result.total_records) == (0, 0)
    assert con.calls == []
    result = bridge.execute_bulk(ddl, [{}])
    assert (result.total_batches, result.total_records) == (1, 0)
    _assert_only_unprepared_ddl(con)

    for batches, expected_batch_data in [
        ([{"batch": []}], []),
        ([{"batch": [{"id": 1}]}], [{"id": 1}]),
    ]:
        con = _ParameterRaisingFakeDuckDbConnection(reject_prepared_ddl=False)
        bridge = DuckDbBridge(con)
        fallbacks = _install_captured_fallbacks(bridge)
        result = bridge.execute_bulk(ddl, batches)
        assert result.total_batches == 1
        assert fallbacks == [(ddl, expected_batch_data)]
        prepared = [call for call in con.calls if call[1] == ddl]
        assert prepared == [("execute", ddl, (batches[0],))]


def test_execute_bulk_plan_branch_follows_main_unless_parameters_are_empty() -> None:
    ddl = "CREATE PROPERTY GRAPH zz_impl_plan_gate VERTEX TABLES (zz_implddlperson)"
    for batches_data, expected_batch_data in [
        ([[{"id": 1}]], [{"id": 1}]),
        ([[]], []),
    ]:
        plan = BulkIngestionPlan(
            statement=ddl,
            total_records=len(expected_batch_data),
            batch_size=1,
            dialect="duckpgq",
            batches_data=batches_data,
        )
        con = _ParameterRaisingFakeDuckDbConnection(reject_prepared_ddl=False)
        bridge = DuckDbBridge(con)
        fallbacks = _install_captured_fallbacks(bridge)
        result = bridge.execute_bulk(plan)
        assert result.total_batches == 1
        assert result.total_records == len(expected_batch_data)
        assert fallbacks == [(ddl, expected_batch_data)]
        prepared = [call for call in con.calls if call[1] == ddl]
        assert prepared == [("execute", ddl, ({"batch": expected_batch_data},))]

    class EmptyParameterPlan(BulkIngestionPlan):
        def __iter__(self):
            yield BulkIngestionBatch(
                batch_index=0,
                statement=ddl,
                parameters={},
                record_count=0,
            )

    plan = EmptyParameterPlan(
        statement=ddl,
        total_records=0,
        batch_size=1,
        dialect="duckpgq",
        batches_data=[[]],
    )
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    result = bridge.execute_bulk(plan)
    assert result.total_batches == 1
    _assert_only_unprepared_ddl(con)


@pytest.mark.asyncio
async def test_async_execute_bulk_ddl_and_plan_match_main_gating() -> None:
    ddl = "DROP PROPERTY GRAPH IF EXISTS zz_impl_plan_bulk_async"
    plan = BulkIngestionPlan(
        statement=ddl,
        total_records=1,
        batch_size=1,
        dialect="duckpgq",
        batches_data=[[{"id": 1}]],
    )
    con = _ParameterRaisingFakeDuckDbConnection(reject_prepared_ddl=False)
    bridge = AsyncDuckDbBridge(con)
    fallbacks = _install_captured_fallbacks(bridge.sync_bridge)
    result = await bridge.execute_bulk(plan)
    assert result.total_batches == 1
    assert result.total_records == 1
    assert fallbacks == [(ddl, [{"id": 1}])]

    empty_con = _FakeDuckDbConnection()
    empty_bridge = AsyncDuckDbBridge(empty_con)
    empty_result = await empty_bridge.execute_bulk(ddl, [{}])
    assert empty_result.total_batches == 1
    _assert_only_unprepared_ddl(empty_con)


def _recording_sqlalchemy_duckdb_engine(
    *, fail: bool = False
) -> tuple[
    object,
    list[tuple[str, str, tuple[object, ...]]],
    list[tuple[str, str, object]],
]:
    pytest.importorskip("sqlalchemy")
    from sqlalchemy import create_engine, event
    from sqlalchemy.dialects import registry
    from sqlalchemy.engine.default import DefaultDialect
    from sqlalchemy.pool import StaticPool

    calls: list[tuple[str, str, tuple[object, ...]]] = []
    events: list[tuple[str, str, object]] = []

    class RecordingDbapiError(Exception):
        pass

    class RecordingCursor:
        description = None
        rowcount = -1

        def execute(self, statement: str, *args: object, **kwargs: object) -> RecordingCursor:
            calls.append(("cursor.execute", statement, args))
            if fail:
                raise RecordingDbapiError("zz_impl failing DDL")
            return self

        def fetchall(self) -> list[object]:
            return []

        def fetchone(self) -> None:
            return None

        def close(self) -> None:
            pass

    class RecordingConnection:
        def cursor(self) -> RecordingCursor:
            return RecordingCursor()

        def execute(self, statement: str, *args: object, **kwargs: object) -> RecordingCursor:
            calls.append(("connection.execute", statement, args))
            return RecordingCursor()

        def commit(self) -> None:
            pass

        def rollback(self) -> None:
            pass

        def close(self) -> None:
            pass

    class RecordingDbapiModule:
        paramstyle = "qmark"
        Error = RecordingDbapiError
        OperationalError = RecordingDbapiError
        InterfaceError = RecordingDbapiError
        DatabaseError = RecordingDbapiError

        @staticmethod
        def connect(*args: object, **kwargs: object) -> RecordingConnection:
            return RecordingConnection()

    class RecordingDuckDBDialect(DefaultDialect):
        name = "duckdb"
        driver = "duckdb"
        supports_statement_cache = False

        @classmethod
        def import_dbapi(cls) -> type[RecordingDbapiModule]:
            return RecordingDbapiModule

        def create_connect_args(self, url: object) -> tuple[list[object], dict[str, object]]:
            return ([], {})

    globals()["_RecordingDuckDBDialect"] = RecordingDuckDBDialect
    registry_name = "zz_impl_recording_duckdb"
    registry.register(registry_name, __name__, "_RecordingDuckDBDialect")
    try:
        engine = create_engine(f"{registry_name}:///:memory:", poolclass=StaticPool)
    finally:
        registry.deregister(registry_name)

    @event.listens_for(engine, "before_cursor_execute")
    def _record_before_cursor_execute(
        _conn: object,
        _cursor: object,
        statement: str,
        parameters: object,
        _context: object,
        _executemany: bool,
    ) -> None:
        events.append(("before_cursor_execute", statement, parameters))

    return engine, calls, events


def test_sqlalchemy_property_graph_executes_through_sqlalchemy_like_main() -> None:
    sqlalchemy = pytest.importorskip("sqlalchemy")
    from sqlalchemy.sql.elements import TextClause

    calls: list[object] = []

    class RawConnection:
        def execute(self, statement: object, *args: object, **kwargs: object) -> None:
            if args or kwargs:
                raise AssertionError(f"unexpected SQLAlchemy DDL arguments: {args!r} {kwargs!r}")
            calls.append(statement)

    graph = PropertyGraph(
        "zz_impl_sqlalchemy",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    raw = RawConnection()
    graph.create_all(raw)
    graph.drop_all(raw)
    assert [type(statement).__name__ for statement in calls] == ["TextClause", "TextClause"]
    assert all(isinstance(statement, TextClause) for statement in calls)
    create_ddl = calls[0].text
    drop_ddl = calls[1].text
    assert create_ddl.startswith("CREATE PROPERTY GRAPH zz_impl_sqlalchemy")
    assert drop_ddl.startswith("DROP PROPERTY GRAPH IF EXISTS zz_impl_sqlalchemy")

    engine, sa_calls, sa_events = _recording_sqlalchemy_duckdb_engine()
    try:
        graph.create_all(engine)
        assert len(sa_calls) == 1
        assert sa_calls[0][0] == "cursor.execute"
        assert sa_calls[0][2] == ((),)
        assert sa_calls[0][1].startswith("CREATE PROPERTY GRAPH zz_impl_sqlalchemy")
        assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]

        sa_calls.clear()
        sa_events.clear()
        with engine.connect() as conn:
            graph.drop_all(conn)
            assert len(sa_calls) == 1
            assert sa_calls[0][0] == "cursor.execute"
            assert sa_calls[0][2] == ((),)
            assert sa_calls[0][1].startswith("DROP PROPERTY GRAPH IF EXISTS zz_impl_sqlalchemy")
            assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]

            sa_calls.clear()
            sa_events.clear()
            conn.exec_driver_sql("DROP PROPERTY GRAPH IF EXISTS zz_impl_sqlalchemy")
            assert len(sa_calls) == 1
            assert sa_calls[0][0] == "cursor.execute"
            assert sa_calls[0][2] == ((),)
    finally:
        engine.dispose()

    engine, sa_calls, sa_events = _recording_sqlalchemy_duckdb_engine()
    try:
        sqlalchemy = pytest.importorskip("sqlalchemy")
        from sqlalchemy.orm import Session as SqlAlchemySession

        duckdb_session = SqlAlchemySession(engine)
        try:
            sa_calls.clear()
            sa_events.clear()
            graph.create_all(duckdb_session)
            assert len(sa_calls) == 1
            assert sa_calls[0][0] == "cursor.execute"
            assert sa_calls[0][2] == ((),)
            assert sa_calls[0][1].startswith("CREATE PROPERTY GRAPH zz_impl_sqlalchemy")
            assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]
            sa_calls.clear()
            sa_events.clear()
            graph.drop_all(duckdb_session)
            assert len(sa_calls) == 1
            assert sa_calls[0][0] == "cursor.execute"
            assert sa_calls[0][2] == ((),)
            assert sa_calls[0][1].startswith("DROP PROPERTY GRAPH IF EXISTS zz_impl_sqlalchemy")
            assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]
        finally:
            duckdb_session.close()
    finally:
        engine.dispose()

    sqlalchemy = pytest.importorskip("sqlalchemy")
    from sqlalchemy import create_engine
    from sqlalchemy.orm import Session as SqlAlchemySession

    sqlite_engine = create_engine("sqlite://")
    sqlalchemy_session = SqlAlchemySession(sqlite_engine)
    try:
        with pytest.raises(sqlalchemy.exc.OperationalError, match="PROPERTY"):
            graph.create_all(sqlalchemy_session)
        with pytest.raises(sqlalchemy.exc.OperationalError, match="PROPERTY"):
            graph.drop_all(sqlalchemy_session)
        with pytest.raises(sqlalchemy.exc.OperationalError, match="PROPERTY"):
            graph.create_all(sqlite_engine)
    finally:
        sqlalchemy_session.close()
        sqlite_engine.dispose()


def test_sqlalchemy_scoped_session_and_raw_dbapi_match_main() -> None:
    sqlalchemy = pytest.importorskip("sqlalchemy")
    from sqlalchemy import create_engine
    from sqlalchemy.orm import scoped_session, sessionmaker
    from sqlalchemy.sql.elements import TextClause

    graph = PropertyGraph(
        "zz_impl_scoped",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )

    engine, sa_calls, sa_events = _recording_sqlalchemy_duckdb_engine()
    duckdb_scoped = scoped_session(sessionmaker(bind=engine))
    try:
        graph.create_all(duckdb_scoped)
        assert len(sa_calls) == 1
        assert sa_calls[0][0] == "cursor.execute"
        assert sa_calls[0][2] == ((),)
        assert sa_calls[0][1].startswith("CREATE PROPERTY GRAPH zz_impl_scoped")
        assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]
        sa_calls.clear()
        sa_events.clear()
        graph.drop_all(duckdb_scoped)
        assert len(sa_calls) == 1
        assert sa_calls[0][0] == "cursor.execute"
        assert sa_calls[0][2] == ((),)
        assert sa_calls[0][1].startswith("DROP PROPERTY GRAPH IF EXISTS zz_impl_scoped")
        assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]
    finally:
        duckdb_scoped.remove()
        engine.dispose()

    sqlite_engine = create_engine("sqlite://")
    sqlite_scoped = scoped_session(sessionmaker(bind=sqlite_engine))
    try:
        with pytest.raises(sqlalchemy.exc.OperationalError, match="PROPERTY"):
            graph.create_all(sqlite_scoped)
        with pytest.raises(sqlalchemy.exc.OperationalError, match="PROPERTY"):
            graph.drop_all(sqlite_scoped)
    finally:
        sqlite_scoped.remove()
        sqlite_engine.dispose()

    raw_sqlite = sqlite3.connect(":memory:")
    try:
        with pytest.raises(TypeError, match="argument 1 must be str"):
            graph.create_all(raw_sqlite)
    finally:
        raw_sqlite.close()

    custom_calls: list[object] = []

    class CustomRawConnection:
        def execute(self, statement: object, *args: object, **kwargs: object) -> None:
            if args or kwargs:
                raise AssertionError(f"unexpected raw DDL arguments: {args!r} {kwargs!r}")
            custom_calls.append(statement)

    custom = CustomRawConnection()
    graph.create_all(custom)
    assert len(custom_calls) == 1
    assert isinstance(custom_calls[0], TextClause)


def test_sqlalchemy_duckdb_failing_ddl_wraps_dbapi_error_and_fires_events() -> None:
    sqlalchemy = pytest.importorskip("sqlalchemy")
    from sqlalchemy.orm import Session as SqlAlchemySession
    from sqlalchemy.orm import scoped_session, sessionmaker

    graph = PropertyGraph(
        "zz_impl_sa_fail",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    for kind in ["engine", "connection", "session", "scoped"]:
        for method_name in ["create_all", "drop_all"]:
            engine, sa_calls, sa_events = _recording_sqlalchemy_duckdb_engine(fail=True)
            target: object
            if kind == "engine":
                target = engine
            elif kind == "connection":
                target = engine.connect()
            elif kind == "session":
                target = SqlAlchemySession(engine)
            else:
                target = scoped_session(sessionmaker(bind=engine))
            try:
                with pytest.raises(sqlalchemy.exc.DBAPIError) as excinfo:
                    getattr(graph, method_name)(target)
                assert excinfo.value.orig is not None
                assert len(sa_calls) == 1
                assert sa_calls[0][0] == "cursor.execute"
                assert sa_calls[0][2] == ((),)
                expected_prefix = (
                    "CREATE PROPERTY GRAPH"
                    if method_name == "create_all"
                    else "DROP PROPERTY GRAPH IF EXISTS"
                )
                assert sa_calls[0][1].startswith(expected_prefix)
                assert sa_events == [("before_cursor_execute", sa_calls[0][1], ())]
            finally:
                remove = getattr(target, "remove", None)
                if callable(remove):
                    remove()
                elif kind == "connection":
                    target.close()
                elif kind == "session":
                    target.close()
                engine.dispose()


def test_sqlalchemy_raw_duckdb_connection_matches_main() -> None:
    pytest.importorskip("sqlalchemy")
    duckdb = pytest.importorskip("duckdb")
    graph = PropertyGraph(
        "zz_impl_raw_duckdb",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    con = duckdb.connect(":memory:")
    try:
        with pytest.raises(duckdb.InvalidInputException, match="DuckDBPyStatement"):
            graph.create_all(con)
        with pytest.raises(duckdb.InvalidInputException, match="DuckDBPyStatement"):
            graph.drop_all(con)
    finally:
        con.close()


@pytest.mark.parametrize("quote", ["'", '"', "`"])
@pytest.mark.parametrize("dialect", ["duckdb", "duckpgq", "duck_pgq"])
def test_duckpgq_ddl_refuses_quoted_graph_names_before_io(quote: str, dialect: str) -> None:
    bad_name = f"zz_impl_bad{quote}graph"
    with pytest.raises(VoyagerInputValueError) as create_error:
        SchemaManager.generate_pgq_ddl(bad_name, ZzImplDdlPerson, dialect=dialect)
    assert create_error.value.code == "INVALID_INPUT"
    assert "quote" in str(create_error.value)

    with pytest.raises(VoyagerInputValueError) as schema_error:
        SchemaManager.generate_pgq_schema_ddl(bad_name, ZzImplDdlPerson, dialect=dialect)
    assert schema_error.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as drop_error:
        SchemaManager.generate_pgq_drop_ddl(bad_name, dialect=dialect)
    assert drop_error.value.code == "INVALID_INPUT"

    registry = NativeSchemaRegistry()
    with pytest.raises(VoyagerInputValueError) as native_create:
        registry.generate_pgq_ddl(bad_name, None, dialect)
    assert native_create.value.code == "INVALID_INPUT"
    with pytest.raises(VoyagerInputValueError) as emitted_create:
        emit_pgq_property_graph_ddl(bad_name, dialect=dialect)
    assert emitted_create.value.code == "INVALID_INPUT"
    with pytest.raises(VoyagerInputValueError) as native_drop:
        registry.generate_pgq_drop_ddl(bad_name, dialect=dialect)
    assert native_drop.value.code == "INVALID_INPUT"
    with pytest.raises(VoyagerInputValueError) as emitted_drop:
        emit_pgq_drop_property_graph_ddl(bad_name, dialect=dialect)
    assert emitted_drop.value.code == "INVALID_INPUT"

    con = _FakeDuckDbConnection()
    session = Session(bridge=DuckDbBridge(con), dialect=dialect)
    try:
        with pytest.raises(VoyagerInputValueError) as create_io_error:
            SchemaManager.create_property_graph(session, bad_name, ZzImplDdlPerson)
        assert create_io_error.value.code == "INVALID_INPUT"
        with pytest.raises(VoyagerInputValueError) as drop_io_error:
            SchemaManager.drop_property_graph(session, bad_name)
        assert drop_io_error.value.code == "INVALID_INPUT"
    finally:
        session.close()
    assert con.calls == [], "quote refusal must happen before any connection call"

    graph = PropertyGraph(
        bad_name,
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    with pytest.raises(VoyagerInputValueError) as pg_error:
        graph.generate_create_ddl(dialect="duckpgq")
    assert pg_error.value.code == "INVALID_INPUT"
    with pytest.raises(VoyagerInputValueError) as pg_drop_error:
        graph.generate_drop_ddl(dialect="duckpgq")
    assert pg_drop_error.value.code == "INVALID_INPUT"


def test_postgres_pgq_ddl_refuses_quoted_graph_names_before_io() -> None:
    bad_name = "zz_impl_bad'graph"
    with pytest.raises(VoyagerInputValueError) as create_error:
        SchemaManager.generate_pgq_ddl(bad_name, ZzImplDdlPerson, dialect="postgres")
    assert create_error.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as drop_error:
        SchemaManager.generate_pgq_drop_ddl(bad_name)
    assert drop_error.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as emitted_drop:
        emit_pgq_drop_property_graph_ddl(bad_name)
    assert emitted_drop.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as emitted_pg_drop:
        emit_pgq_drop_property_graph_ddl(bad_name, dialect="postgres")
    assert emitted_pg_drop.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as native_drop:
        NativeSchemaRegistry().generate_pgq_drop_ddl(bad_name)
    assert native_drop.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerInputValueError) as emitted_create:
        emit_pgq_property_graph_ddl(bad_name, dialect="postgres")
    assert emitted_create.value.code == "INVALID_INPUT"


def test_duckpgq_non_str_graph_name_keeps_main_typeerror() -> None:
    for call in [
        lambda: SchemaManager.generate_pgq_ddl(123, ZzImplDdlPerson, dialect="duckdb"),
        lambda: SchemaManager.generate_pgq_schema_ddl(123, ZzImplDdlPerson, dialect="duckdb"),
        lambda: SchemaManager.generate_pgq_drop_ddl(123, dialect="duckdb"),
    ]:
        with pytest.raises(TypeError) as excinfo:
            call()
        assert not isinstance(excinfo.value, VoyagerInputValueError)


def test_property_graph_default_dialect_refuses_quoted_name_on_duckdb_target() -> None:
    duckdb = pytest.importorskip("duckdb")
    bad_name = "zz_impl_bad'graph"
    graph = PropertyGraph(
        bad_name,
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    raw = duckdb.connect(":memory:")
    try:
        with pytest.raises(VoyagerInputValueError) as create_error:
            graph.create_all(raw)
        assert create_error.value.code == "INVALID_INPUT"
        with pytest.raises(VoyagerInputValueError) as drop_error:
            graph.drop_all(raw)
        assert drop_error.value.code == "INVALID_INPUT"
    finally:
        raw.close()

    engine, calls, events = _recording_sqlalchemy_duckdb_engine()
    try:
        with pytest.raises(VoyagerInputValueError) as engine_error:
            graph.create_all(engine)
        assert engine_error.value.code == "INVALID_INPUT"
        with pytest.raises(VoyagerInputValueError) as engine_drop_error:
            graph.drop_all(engine)
        assert engine_drop_error.value.code == "INVALID_INPUT"
        assert calls == []
        assert events == []
    finally:
        engine.dispose()


def test_duckpgq_migration_plan_warns_property_graph_ddl_not_transactional(
    tmp_path: Path,
) -> None:
    revision = {
        "schema_version": 1,
        "id": "0001_pgddl",
        "parent": None,
        "upgrade": [
            {
                "kind": "raw",
                "dialect": "duckpgq",
                "statement": "CREATE PROPERTY GRAPH zz_impl_mig VERTEX TABLES (zz_implddlperson)",
            },
            {
                "kind": "raw",
                "dialect": "duckpgq",
                "statement": "DROP PROPERTY GRAPH IF EXISTS zz_impl_mig",
            },
        ],
        "downgrade": [],
    }
    (tmp_path / "0001_pgddl.json").write_text(json.dumps(revision), encoding="utf-8")
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        plan = plan_migrations_offline(tmp_path, "duckpgq")
    migration_warnings = [w for w in caught if issubclass(w.category, VoyagerMigrationWarning)]
    assert len(migration_warnings) == 2
    assert all(
        str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ") for w in migration_warnings
    )
    step_warnings = [
        warning
        for rev in plan["revisions"]
        for step in rev["steps"]
        for warning in step.get("warnings", [])
    ]
    assert len(step_warnings) == 2
    assert all(warning.startswith("DUCKPGQ_DDL_NOT_TRANSACTIONAL: ") for warning in step_warnings)


def _require_duckpgq():
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(
        ":memory:",
        config={
            "autoinstall_known_extensions": "false",
            "autoload_known_extensions": "false",
        },
    )
    try:
        con.execute("LOAD duckpgq;")
    except Exception:
        con.close()
        pytest.skip("duckpgq extension is not available for embedded execution")
    return duckdb, con


@pytest.mark.parametrize("parameters", [{"unused": 9}, [5]])
def test_single_ddl_with_parameters_matches_main_sync_and_tx(
    parameters: dict[str, int] | list[int],
) -> None:
    duckdb, con = _require_duckpgq()
    bridge = DuckDbBridge(con)
    bridge.ensure_duckpgq()
    statement = "DROP PROPERTY GRAPH IF EXISTS zz_impl_param_single"
    try:
        for operation in [
            lambda: bridge.execute(statement, parameters),
            lambda: bridge.execute_to_arrow(statement, parameters),
            lambda: bridge.execute_to_polars(statement, parameters),
            lambda: bridge.stream(statement, parameters),
        ]:
            with pytest.raises(duckdb.BinderException, match="Parameter/argument count mismatch"):
                operation()
        for method_name in ["execute", "execute_to_arrow", "execute_to_polars", "stream"]:
            tx = bridge.begin_transaction()
            try:
                with warnings.catch_warnings(record=True) as caught:
                    warnings.simplefilter("always")
                    with pytest.raises(
                        duckdb.BinderException, match="Parameter/argument count mismatch"
                    ):
                        getattr(tx, method_name)(statement, parameters)
                assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
                assert tx.state == "FAILED"
            finally:
                tx.rollback()
    finally:
        con.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("parameters", [{"unused": 9}, [5]])
async def test_single_ddl_with_parameters_matches_main_async(
    parameters: dict[str, int] | list[int],
) -> None:
    duckdb, con = _require_duckpgq()
    bridge = AsyncDuckDbBridge(con)
    bridge.ensure_duckpgq()
    statement = "DROP PROPERTY GRAPH IF EXISTS zz_impl_param_single_async"
    try:
        for method_name in ["execute", "execute_to_arrow", "execute_to_polars", "stream"]:
            with pytest.raises(duckdb.BinderException, match="Parameter/argument count mismatch"):
                await getattr(bridge, method_name)(statement, parameters)
        for method_name in ["execute", "execute_to_arrow", "execute_to_polars", "stream"]:
            tx = await bridge.begin_transaction()
            try:
                with warnings.catch_warnings(record=True) as caught:
                    warnings.simplefilter("always")
                    with pytest.raises(
                        duckdb.BinderException, match="Parameter/argument count mismatch"
                    ):
                        await getattr(tx, method_name)(statement, parameters)
                assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
                assert tx.state == "FAILED"
            finally:
                await tx.rollback()
    finally:
        await bridge.close()


_MULTI_STATEMENT_DDL_CASES = [
    ("DROP PROPERTY GRAPH IF EXISTS zz_impl_multi_named; SELECT $x AS v", {"x": 5}),
    ("DROP PROPERTY GRAPH IF EXISTS zz_impl_multi_pos; SELECT ? AS v", [5]),
    (
        "DROP PROPERTY GRAPH IF EXISTS zz_impl_multi_mid; SELECT 1 AS a; SELECT $x AS v",
        {"x": 5},
    ),
]


def _assert_multi_statement_ddl_results(
    target: DuckDbBridge | DuckDbBridgeTransaction,
    statement: str,
    parameters: dict[str, int] | list[int],
) -> None:
    result = target.execute(statement, parameters)
    assert list(result) == [{"v": 5}]
    assert result.columns == ("v",)
    arrow = target.execute_to_arrow(statement, parameters)
    assert arrow.column_names == ["v"]
    assert arrow.to_pylist() == [{"v": 5}]
    frame = target.execute_to_polars(statement, parameters)
    assert frame.columns == ["v"]
    assert frame.to_dicts() == [{"v": 5}]
    stream = target.stream(statement, parameters)
    assert stream.columns == ["v"]
    chunks = []
    while (chunk := stream.next_batch()) is not None:
        chunks.append(chunk.to_dicts())
    stream.close()
    assert chunks == [[{"v": 5}]]


@pytest.mark.parametrize("statement,parameters", _MULTI_STATEMENT_DDL_CASES)
def test_multi_statement_ddl_with_parameters_matches_main_sync_and_tx(
    statement: str, parameters: dict[str, int] | list[int]
) -> None:
    _duckdb, con = _require_duckpgq()
    bridge = DuckDbBridge(con)
    bridge.ensure_duckpgq()
    try:
        _assert_multi_statement_ddl_results(bridge, statement, parameters)
        tx = bridge.begin_transaction()
        try:
            _assert_multi_statement_ddl_results(tx, statement, parameters)
            tx.commit()
        finally:
            if tx.is_active:
                tx.rollback()
    finally:
        con.close()


async def _assert_multi_statement_ddl_results_async(
    target: AsyncDuckDbBridge | AsyncDuckDbBridgeTransaction,
    statement: str,
    parameters: dict[str, int] | list[int],
) -> None:
    result = await target.execute(statement, parameters)
    assert list(result) == [{"v": 5}]
    assert result.columns == ("v",)
    arrow = await target.execute_to_arrow(statement, parameters)
    assert arrow.column_names == ["v"]
    assert arrow.to_pylist() == [{"v": 5}]
    frame = await target.execute_to_polars(statement, parameters)
    assert frame.columns == ["v"]
    assert frame.to_dicts() == [{"v": 5}]
    stream = await target.stream(statement, parameters)
    assert stream.columns == ["v"]
    chunks = []
    while (chunk := await stream.next_batch()) is not None:
        chunks.append(chunk.to_dicts())
    await stream.close()
    assert chunks == [[{"v": 5}]]


@pytest.mark.asyncio
@pytest.mark.parametrize("statement,parameters", _MULTI_STATEMENT_DDL_CASES)
async def test_multi_statement_ddl_with_parameters_matches_main_async_and_tx(
    statement: str, parameters: dict[str, int] | list[int]
) -> None:
    _duckdb, con = _require_duckpgq()
    bridge = AsyncDuckDbBridge(con)
    bridge.ensure_duckpgq()
    try:
        await _assert_multi_statement_ddl_results_async(bridge, statement, parameters)
        tx = await bridge.begin_transaction()
        try:
            await _assert_multi_statement_ddl_results_async(tx, statement, parameters)
            await tx.commit()
        finally:
            if tx.is_active:
                await tx.rollback()
    finally:
        await bridge.close()


def test_multi_statement_ddl_takes_main_path_with_parameters() -> None:
    statement = "DROP PROPERTY GRAPH IF EXISTS zz_impl_main_multi; SELECT $x AS v"
    parameters = {"x": 5}
    for method_name in ["execute", "execute_to_arrow", "execute_to_polars", "stream"]:
        con = _FakeDuckDbConnection(reject_prepared_ddl=False)
        bridge = DuckDbBridge(con)
        bridge.ensure_duckpgq()
        con.calls.clear()
        con.call_kwargs.clear()
        result = getattr(bridge, method_name)(statement, parameters)
        if method_name == "stream":
            result.close()
        assert [call[0] for call in con.calls] == ["sql"]
        assert con.calls[0][1] == statement
        assert con.call_kwargs[0].get("params") == parameters


def test_multi_statement_ddl_in_transaction_takes_main_path_without_warning() -> None:
    statement = "DROP PROPERTY GRAPH IF EXISTS zz_impl_tx_multi; SELECT $x AS v"
    parameters = {"x": 5}
    con = _FakeDuckDbConnection(reject_prepared_ddl=False)
    bridge = DuckDbBridge(con)
    bridge.ensure_duckpgq()
    con.calls.clear()
    con.call_kwargs.clear()
    tx = bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            tx.execute(statement, parameters)
        assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        assert [call[0] for call in con.calls if call[1] != "BEGIN"] == ["sql"]
        tx.commit()
    finally:
        if tx.is_active:
            tx.rollback()


@pytest.mark.parametrize(
    "statement",
    [
        "EXPLAIN CREATE PROPERTY GRAPH zz_impl_explain VERTEX TABLES (zz_implddlperson)",
        "PREPARE p AS CREATE PROPERTY GRAPH zz_impl_prepare VERTEX TABLES (zz_implddlperson)",
    ],
)
def test_explain_and_prepare_property_graph_are_not_ddl(statement: str) -> None:
    batch = {"batch": [{"id": 1}]}
    con = _FakeDuckDbConnection(reject_prepared_ddl=False)
    bridge = DuckDbBridge(con)
    result = bridge.execute_bulk(statement, [batch])
    assert result.total_batches == 1
    assert con.calls == [("execute", statement, (batch,))]

    tx_con = _FakeDuckDbConnection(reject_prepared_ddl=False)
    tx_bridge = DuckDbBridge(tx_con)
    tx = tx_bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            tx_result = tx.execute_bulk(statement, [batch])
        assert tx_result.total_batches == 1
        assert tx.state == "ACTIVE"
        assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        tx.commit()
    finally:
        if tx.is_active:
            tx.rollback()


def test_transaction_execute_bulk_warns_only_for_batches_taking_unprepared_path() -> None:
    ddl = "CREATE PROPERTY GRAPH zz_impl_tx_bulk_warn VERTEX TABLES (zz_implddlperson)"
    for batches, expected_warnings in [
        ([], 0),
        ([{}], 1),
        ([{"batch": []}], 0),
        ([{"batch": [{"id": 1}]}], 0),
    ]:
        con = _ParameterRaisingFakeDuckDbConnection(reject_prepared_ddl=False)
        bridge = DuckDbBridge(con)
        fallbacks = _install_captured_fallbacks(bridge)
        tx = bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                result = tx.execute_bulk(ddl, batches)
            assert result.total_batches == len(batches)
            assert len([w for w in caught if issubclass(w.category, VoyagerTxWarning)]) == (
                expected_warnings
            )
            tx.commit()
        finally:
            if tx.is_active:
                tx.rollback()

    plan_with_ddl_batch = BulkIngestionPlan(
        statement="SELECT 1",
        total_records=1,
        batch_size=1,
        dialect="duckpgq",
        batches_data=[[{"id": 1}]],
        batch_statements=[ddl],
    )
    con = _ParameterRaisingFakeDuckDbConnection(reject_prepared_ddl=False)
    bridge = DuckDbBridge(con)
    fallbacks = _install_captured_fallbacks(bridge)
    tx = bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            result = tx.execute_bulk(plan_with_ddl_batch)
        assert result.total_batches == 1
        assert fallbacks == [(ddl, [{"id": 1}])]
        assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        tx.commit()
    finally:
        if tx.is_active:
            tx.rollback()

    class EmptyParameterPlan(BulkIngestionPlan):
        def __iter__(self):
            yield BulkIngestionBatch(
                batch_index=0,
                statement=ddl,
                parameters={},
                record_count=0,
            )

    empty_plan = EmptyParameterPlan(
        statement=ddl,
        total_records=0,
        batch_size=1,
        dialect="duckpgq",
        batches_data=[[]],
    )
    tx_con = _FakeDuckDbConnection()
    tx_bridge = DuckDbBridge(tx_con)
    tx = tx_bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            result = tx.execute_bulk(empty_plan)
        assert result.total_batches == 1
        assert len([w for w in caught if issubclass(w.category, VoyagerTxWarning)]) == 1
        tx.commit()
    finally:
        if tx.is_active:
            tx.rollback()


def _block_optional_imports(
    monkeypatch: pytest.MonkeyPatch, blocked: set[str], error_type: type[Exception]
) -> list[str]:
    attempts: list[str] = []
    real_import = builtins.__import__

    def guarded_import(
        name: str,
        globals_: dict[str, object] | None = None,
        locals_: dict[str, object] | None = None,
        fromlist: tuple[str, ...] = (),
        level: int = 0,
    ) -> object:
        if any(name == prefix or name.startswith(prefix + ".") for prefix in blocked):
            attempts.append(name)
            raise error_type(f"blocked optional import: {name}")
        return real_import(name, globals_, locals_, fromlist, level)

    monkeypatch.setattr(builtins, "__import__", guarded_import)
    return attempts


class _RecordingCustomConnection:
    def __init__(self) -> None:
        self.statements: list[object] = []

    def execute(self, statement: object, *args: object, **kwargs: object) -> None:
        if args or kwargs:
            raise AssertionError(f"unexpected DDL arguments: {args!r} {kwargs!r}")
        self.statements.append(statement)


def test_property_graph_no_quote_name_skips_target_detection_imports(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    attempts = _block_optional_imports(monkeypatch, {"duckdb", "sqlalchemy.orm"}, ImportError)
    graph = PropertyGraph(
        "zz_impl_no_quote",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    custom = _RecordingCustomConnection()
    graph.create_all(custom)
    graph.drop_all(custom)
    assert len(custom.statements) == 2
    assert attempts == []

    raw_sqlite = sqlite3.connect(":memory:")
    try:
        with pytest.raises(TypeError, match="argument 1 must be str"):
            graph.create_all(raw_sqlite)
    finally:
        raw_sqlite.close()
    assert attempts == []


@pytest.mark.parametrize(
    "blocked,error_type",
    [
        ({"duckdb"}, ImportError),
        ({"duckdb"}, OSError),
        ({"sqlalchemy.orm"}, ImportError),
        ({"duckdb", "sqlalchemy.orm"}, ImportError),
    ],
)
def test_property_graph_quoted_name_handles_blocked_optional_imports(
    monkeypatch: pytest.MonkeyPatch,
    blocked: set[str],
    error_type: type[Exception],
) -> None:
    _block_optional_imports(monkeypatch, blocked, error_type)
    graph = PropertyGraph(
        "zz_impl_bad'graph",
        [VertexTableDef("zz_implddlperson", label="ZzImplDdlPerson", key_column="id")],
    )
    custom = _RecordingCustomConnection()
    with pytest.raises(VoyagerInputValueError):
        graph.create_all(custom)
    with pytest.raises(VoyagerInputValueError):
        graph.drop_all(custom)
    assert custom.statements == []

    raw_sqlite = sqlite3.connect(":memory:")
    try:
        with pytest.raises(VoyagerInputValueError):
            graph.create_all(raw_sqlite)
    finally:
        raw_sqlite.close()


class _FailingDuckPgqConnection(_FakeDuckDbConnection):
    def __init__(self) -> None:
        super().__init__(reject_prepared_ddl=False)

    def execute(self, statement: str, *args: object, **kwargs: object) -> _FakeResult:
        upper = statement.upper()
        if "SELECT LOADED FROM DUCKDB_EXTENSIONS" in upper:
            self.calls.append(("execute", statement, args))
            return _FakeResult((False,))
        if upper.startswith("LOAD DUCKPGQ"):
            self.calls.append(("execute", statement, args))
            raise RuntimeError("LOAD duckpgq failed")
        return super().execute(statement, *args, **kwargs)


def test_transaction_warnings_wait_for_execution_prechecks() -> None:
    ddl = "CREATE PROPERTY GRAPH zz_impl_precheck VERTEX TABLES (zz_implddlperson)"
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    bridge.read_only = True
    tx = bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(ReadOnlyViolation) as excinfo:
                tx.execute_bulk(ddl, [{}])
        assert excinfo.value.code == "READ_ONLY_VIOLATION"
        assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
    finally:
        if tx.is_active:
            tx.rollback()

    for method_name in ["execute", "execute_to_arrow", "execute_to_polars", "stream"]:
        failing_con = _FailingDuckPgqConnection()
        failing_bridge = DuckDbBridge(failing_con)
        failing_tx = failing_bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                with pytest.raises(RuntimeError, match="DuckPGQ"):
                    getattr(failing_tx, method_name)(ddl)
            assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        finally:
            if failing_tx.is_active:
                failing_tx.rollback()

    bulk_con = _FailingDuckPgqConnection()
    bulk_bridge = DuckDbBridge(bulk_con)
    bulk_tx = bulk_bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            result = bulk_tx.execute_bulk(ddl, [{}])
        assert result.total_batches == 1
        assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        bulk_tx.commit()
    finally:
        if bulk_tx.is_active:
            bulk_tx.rollback()


def test_transaction_execute_bulk_does_not_prescan_plan() -> None:
    ddl = "CREATE PROPERTY GRAPH zz_impl_prescan VERTEX TABLES (zz_implddlperson)"

    class CountingEmptyParameterPlan(BulkIngestionPlan):
        def __init__(self, *args: object, **kwargs: object) -> None:
            super().__init__(*args, **kwargs)
            self.iterations = 0

        def __iter__(self):
            self.iterations += 1
            yield BulkIngestionBatch(
                batch_index=0,
                statement=ddl,
                parameters={},
                record_count=0,
            )

    plan = CountingEmptyParameterPlan(
        statement=ddl,
        total_records=0,
        batch_size=1,
        dialect="duckpgq",
        batches_data=[[]],
    )
    con = _FakeDuckDbConnection()
    bridge = DuckDbBridge(con)
    tx = bridge.begin_transaction()
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            result = tx.execute_bulk(plan)
        assert result.total_batches == 1
        assert plan.iterations == 1
        assert len([w for w in caught if issubclass(w.category, VoyagerTxWarning)]) == 1
        _assert_only_unprepared_ddl(con)
        tx.commit()
    finally:
        if tx.is_active:
            tx.rollback()


def _graph_exists(session: Session, graph_name: str) -> bool:
    try:
        session.execute(f"SELECT * FROM describe_property_graph('{graph_name}')")
        return True
    except Exception:
        return False


def test_live_embedded_duckpgq_ddl_results_and_columns_match_main() -> None:
    _duckdb, con = _require_duckpgq()
    bridge = DuckDbBridge(con)
    session = Session(bridge=bridge, dialect="duckpgq")
    try:
        for statement in SchemaManager.generate_table_ddl(ZzImplDdlPerson, dialect="duckdb"):
            session.execute(statement)

        created = bridge.execute(
            "CREATE PROPERTY GRAPH zz_impl_res_create VERTEX TABLES (zzimplddlperson)"
        )
        assert list(created) == []
        assert created.columns == ("Success",)
        dropped = bridge.execute("DROP PROPERTY GRAPH zz_impl_res_create")
        assert list(dropped) == []
        assert dropped.columns == ("success",)

        missing = "DROP PROPERTY GRAPH IF EXISTS zz_impl_res_missing"
        single = bridge.execute(missing)
        assert list(single) == []
        assert single.columns == ("success",)
        single_arrow = bridge.execute_to_arrow(missing)
        assert single_arrow.column_names == ["success"]
        assert single_arrow.num_rows == 0
        single_polars = bridge.execute_to_polars(missing)
        assert single_polars.columns == ["success"]
        assert single_polars.height == 0
        single_stream = bridge.stream(missing)
        assert single_stream.columns == ["success"]
        assert single_stream.next_batch() is None
        single_stream.close()
        tx = bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                tx_single_stream = tx.stream(missing)
                assert tx_single_stream.columns == ["success"]
                assert tx_single_stream.next_batch() is None
                tx_single_stream.close()
            assert any(
                issubclass(w.category, VoyagerTxWarning)
                and str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ")
                for w in caught
            )
            tx.commit()
        finally:
            if tx.is_active:
                tx.rollback()

        multi = "DROP PROPERTY GRAPH IF EXISTS zz_impl_res_multi; SELECT 7 AS v"
        multi_result = bridge.execute(multi)
        assert list(multi_result) == [{"v": 7}]
        assert multi_result.columns == ("v",)
        multi_arrow = bridge.execute_to_arrow(multi)
        assert multi_arrow.column_names == ["v"]
        assert multi_arrow.to_pylist() == [{"v": 7}]
        multi_polars = bridge.execute_to_polars(multi)
        assert multi_polars.columns == ["v"]
        assert multi_polars.to_dicts() == [{"v": 7}]
        multi_stream = bridge.stream(multi)
        assert multi_stream.columns == ["v"]
        chunks = []
        while (chunk := multi_stream.next_batch()) is not None:
            chunks.append(chunk.to_dicts())
        multi_stream.close()
        assert chunks == [[{"v": 7}]]
    finally:
        session.close()
        con.close()


def test_live_embedded_duckpgq_execute_bulk_matches_main_gating() -> None:
    _duckdb, con = _require_duckpgq()
    bridge = DuckDbBridge(con)
    session = Session(bridge=bridge, dialect="duckpgq")
    graph_name = "zz_impl_bulk_live_gate"
    try:
        for statement in SchemaManager.generate_table_ddl(ZzImplDdlPerson, dialect="duckdb"):
            session.execute(statement)
        ddl = SchemaManager.generate_pgq_ddl(graph_name, ZzImplDdlPerson, dialect="duckdb")

        result = bridge.execute_bulk(ddl, [])
        assert result.total_batches == 0
        assert not _graph_exists(session, graph_name)

        result = bridge.execute_bulk(ddl, [{"batch": []}])
        assert result.total_batches == 1
        assert result.total_records == 0
        assert not _graph_exists(session, graph_name)

        result = bridge.execute_bulk(ddl, [{}])
        assert result.total_batches == 1
        assert result.total_records == 0
        assert _graph_exists(session, graph_name)
        SchemaManager.drop_property_graph(session, graph_name)

        result = bridge.execute_bulk(ddl, [{"batch": [{"id": 1}]}])
        assert result.total_batches == 1
        assert result.total_records == 1
        assert not _graph_exists(session, graph_name)
        assert bridge.execute("SELECT id FROM entities") == [{"id": "1"}]

        plan = BulkIngestionPlan(
            statement=ddl,
            total_records=0,
            batch_size=1,
            dialect="duckpgq",
            batches_data=[[]],
        )
        result = bridge.execute_bulk(plan)
        assert result.total_batches == 1
        assert not _graph_exists(session, graph_name)
    finally:
        session.close()
        con.close()


def test_live_embedded_duckpgq_ddl_stream_preserves_timetz_and_isolation() -> None:
    _duckdb, con = _require_duckpgq()
    bridge = DuckDbBridge(con)
    expected_time = datetime.time(12, 34, 56, tzinfo=datetime.timezone(datetime.timedelta(hours=2)))
    timetz_statement = (
        "DROP PROPERTY GRAPH IF EXISTS zz_impl_stream_timetz; SELECT TIMETZ '12:34:56+02:00' AS t"
    )
    list_statement = (
        "DROP PROPERTY GRAPH IF EXISTS zz_impl_stream_timetz_list; "
        "SELECT [TIMETZ '12:34:56+02:00'] AS ts"
    )
    mixed_statement = (
        "DROP PROPERTY GRAPH IF EXISTS zz_impl_stream_timetz_mixed; "
        "SELECT TIMETZ '12:34:56+02:00' AS t, "
        "INTERVAL '1 month 2 days 3 seconds' AS i"
    )
    try:
        stream = bridge.stream(timetz_statement)
        assert stream.columns == ["t"]
        chunks = []
        while (chunk := stream.next_batch()) is not None:
            chunks.append(chunk.to_dicts())
        stream.close()
        assert chunks == [[{"t": expected_time}]]

        list_stream = bridge.stream(list_statement)
        list_chunks = []
        while (chunk := list_stream.next_batch()) is not None:
            list_chunks.append(chunk.to_dicts())
        list_stream.close()
        assert list_chunks == [[{"ts": [expected_time]}]]

        mixed_stream = bridge.stream(mixed_statement)
        mixed_chunks = []
        while (chunk := mixed_stream.next_batch()) is not None:
            mixed_chunks.append(chunk.to_dicts())
        mixed_stream.close()
        assert len(mixed_chunks) == 1 and len(mixed_chunks[0]) == 1
        mixed_row = mixed_chunks[0][0]
        assert mixed_row["t"] == expected_time
        assert mixed_row["i"] == Duration(months=1, days=2, seconds=3, nanoseconds=0)

        open_stream = bridge.stream(
            "DROP PROPERTY GRAPH IF EXISTS zz_impl_stream_open; SELECT 1 AS v"
        )
        try:
            assert bridge.execute("SELECT 2 AS w") == [{"w": 2}]
            first_chunk = open_stream.next_batch()
            assert first_chunk is not None
            assert first_chunk.to_dicts() == [{"v": 1}]
            assert open_stream.next_batch() is None
        finally:
            open_stream.close()

        tx = bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                tx_stream = tx.stream(timetz_statement)
                tx_chunks = []
                while (chunk := tx_stream.next_batch()) is not None:
                    tx_chunks.append(chunk.to_dicts())
                tx_stream.close()
            assert tx_chunks == [[{"t": expected_time}]]
            assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        finally:
            if tx.is_active:
                tx.rollback()
    finally:
        con.close()


@pytest.mark.asyncio
async def test_live_async_embedded_duckpgq_ddl_stream_preserves_timetz() -> None:
    _duckdb, con = _require_duckpgq()
    bridge = AsyncDuckDbBridge(con)
    expected_time = datetime.time(12, 34, 56, tzinfo=datetime.timezone(datetime.timedelta(hours=2)))
    statements = [
        (
            "DROP PROPERTY GRAPH IF EXISTS zz_impl_async_stream_timetz; "
            "SELECT TIMETZ '12:34:56+02:00' AS t",
            [[{"t": expected_time}]],
        ),
        (
            "DROP PROPERTY GRAPH IF EXISTS zz_impl_async_stream_timetz_list; "
            "SELECT [TIMETZ '12:34:56+02:00'] AS ts",
            [[{"ts": [expected_time]}]],
        ),
    ]
    try:
        for statement, expected in statements:
            stream = await bridge.stream(statement)
            chunks = []
            while (chunk := await stream.next_batch()) is not None:
                chunks.append(chunk.to_dicts())
            await stream.close()
            assert chunks == expected

        tx = await bridge.begin_transaction()
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                tx_stream = await tx.stream(statements[0][0])
                tx_chunks = []
                while (chunk := await tx_stream.next_batch()) is not None:
                    tx_chunks.append(chunk.to_dicts())
                await tx_stream.close()
            assert tx_chunks == statements[0][1]
            assert not [w for w in caught if issubclass(w.category, VoyagerTxWarning)]
        finally:
            if tx.is_active:
                await tx.rollback()
    finally:
        await bridge.close()


def test_live_embedded_duckpgq_create_drop_and_transaction_warnings(tmp_path: Path) -> None:
    duckdb, con = _require_duckpgq()
    graph_name = "zz_impl_live_ddl_graph"
    dropped_graph = "zz_impl_live_drop_graph"
    session = Session(bridge=DuckDbBridge(con), dialect="duckpgq", graph_name=graph_name)
    try:
        for statement in SchemaManager.generate_table_ddl(ZzImplDdlPerson, dialect="duckdb"):
            session.execute(statement)

        ddl = SchemaManager.create_property_graph(session, graph_name, ZzImplDdlPerson)
        assert "PROPERTIES (" not in ddl
        assert _graph_exists(session, graph_name)

        drop_ddl = SchemaManager.drop_property_graph(session, graph_name)
        assert drop_ddl == f"DROP PROPERTY GRAPH IF EXISTS {graph_name};"
        assert not _graph_exists(session, graph_name)

        with warnings.catch_warnings(record=True) as create_caught:
            warnings.simplefilter("always")
            with pytest.raises(RuntimeError, match="rollback after create"):
                with session.transaction():
                    SchemaManager.create_property_graph(session, graph_name, ZzImplDdlPerson)
                    raise RuntimeError("rollback after create")
        assert any(
            issubclass(w.category, VoyagerTxWarning)
            and str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ")
            for w in create_caught
        )
        assert _graph_exists(session, graph_name), "ROLLBACK must not undo CREATE PROPERTY GRAPH"
        SchemaManager.drop_property_graph(session, graph_name)

        SchemaManager.create_property_graph(session, dropped_graph, ZzImplDdlPerson)
        with warnings.catch_warnings(record=True) as drop_caught:
            warnings.simplefilter("always")
            with pytest.raises(RuntimeError, match="rollback after drop"):
                with session.transaction():
                    SchemaManager.drop_property_graph(session, dropped_graph)
                    raise RuntimeError("rollback after drop")
        assert any(
            issubclass(w.category, VoyagerTxWarning)
            and str(w.message).startswith("[DUCKPGQ_DDL_NOT_TRANSACTIONAL] ")
            for w in drop_caught
        )
        assert not _graph_exists(session, dropped_graph), (
            "ROLLBACK must not undo DROP PROPERTY GRAPH"
        )

        file_db = tmp_path / "zz_impl_doctor.duckdb"
        file_con = duckdb.connect(str(file_db))
        try:
            file_con.execute("LOAD duckpgq;")
            file_con.execute("SET active_grammar_extensions = ['duckpgq'];")
            file_con.execute("CREATE TABLE zz_impl_doctor_table (id BIGINT PRIMARY KEY)")
            file_con.execute(
                "CREATE PROPERTY GRAPH zz_impl_doctor_graph VERTEX TABLES (zz_impl_doctor_table)"
            )
            file_con.execute("DROP PROPERTY GRAPH zz_impl_doctor_graph")
        finally:
            file_con.close()
    finally:
        session.close()
        con.close()

    repo_binary = REPO_ROOT / "target" / "debug" / "voyager"
    binary = str(repo_binary) if repo_binary.is_file() else shutil.which("voyager")
    if binary is None:
        pytest.skip("voyager CLI binary is not built; run cargo build -p voyager-cli")
    result = subprocess.run(
        [
            binary,
            "doctor",
            "--uri",
            f"duckdb://{tmp_path / 'zz_impl_doctor.duckdb'}",
            "--dialect",
            "duck_pgq",
            "--format",
            "json",
        ],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    payload = json.loads(result.stdout)
    assert payload["engine"] == "duckdb"
    assert payload["status"] == "ok"
    assert any(
        warning.get("code") == "DUCKPGQ_DDL_NOT_TRANSACTIONAL"
        for warning in payload.get("warnings", [])
    )
