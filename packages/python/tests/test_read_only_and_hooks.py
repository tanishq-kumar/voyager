"""Unit tests for read-only governance, protected sessions, dry runs, and hooks."""

from __future__ import annotations

import asyncio
from typing import Any

import pytest
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    MockBridge,
    Query,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    VoyagerInputValueError,
    VoyagerRuntimeError,
)
from voyager_ogm.ingestion import BulkIngestionPlan


class _ExplodingBridge(MockBridge):
    """Mock bridge that fails if any statement reaches it."""

    def execute(self, statement: str, parameters: dict | None = None) -> list[dict]:
        raise AssertionError(f"unexpected bridge execution: {statement}")


class _ExplodingAsyncBridge(AsyncMockBridge):
    """Async mock bridge that fails if any statement reaches it."""

    async def execute(self, statement: str, parameters: dict | None = None) -> list[dict]:
        raise AssertionError(f"unexpected bridge execution: {statement}")


def _read_query() -> Query:
    return Query.match("p").return_("p.name")


def _mutating_queries() -> list[tuple[str, Query]]:
    return [
        ("CREATE", Query.create().node(labels=["Person"], variable="p")),
        ("MERGE", Query.merge().node(labels=["Person"], variable="p")),
        ("SET", Query.match("p").set(**{"p.age": 1})),
        ("DELETE", Query.match("p").delete("p")),
        ("DETACH DELETE", Query.match("p").detach_delete("p")),
        ("REMOVE", Query.match("p").remove("p.age")),
    ]


def _destructive_queries() -> list[tuple[str, Query]]:
    return [
        ("DELETE", Query.match("p").delete("p")),
        ("DETACH DELETE", Query.match("p").detach_delete("p")),
        ("REMOVE", Query.match("p").remove("p.age")),
    ]


def _bulk_plan() -> BulkIngestionPlan:
    return BulkIngestionPlan(
        statement="CREATE (p:Person {name: $name})",
        total_records=3,
        batch_size=2,
        dialect="cypher",
        batches_data=[
            [{"name": "a"}, {"name": "b"}],
            [{"name": "c"}],
        ],
    )


class TestAstMutationDetection:
    def test_read_query_is_not_a_mutation(self) -> None:
        query = _read_query()
        assert query.has_mutations() is False
        assert query.has_destructive_mutations() is False
        compiled = query.compile()
        assert compiled.contains_mutation is False
        assert compiled.contains_destructive_mutation is False

    @pytest.mark.parametrize(("clause", "query"), _mutating_queries())
    def test_each_mutation_clause_is_detected(self, clause: str, query: Query) -> None:
        assert query.has_mutations() is True
        assert query._first_mutation_clause() == clause
        compiled = query.compile()
        assert compiled.contains_mutation is True
        assert compiled.mutation_clause == clause

    @pytest.mark.parametrize(("clause", "query"), _destructive_queries())
    def test_destructive_clauses_are_detected(self, clause: str, query: Query) -> None:
        assert query.has_destructive_mutations() is True
        assert query._first_destructive_clause() == clause
        compiled = query.compile()
        assert compiled.contains_destructive_mutation is True
        assert compiled.destructive_clause == clause

    def test_non_destructive_mutations_are_not_destructive(self) -> None:
        for _, query in _mutating_queries()[:3]:
            assert query.has_mutations() is True
            assert query.has_destructive_mutations() is False


class TestReadOnlyRejection:
    def test_read_only_rejects_mutations_before_bridge_io(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge, read_only=True)
        try:
            for clause, query in _mutating_queries():
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    session.execute(query)
                assert exc_info.value.code == "READ_ONLY_VIOLATION"
                assert clause in str(exc_info.value)
                assert exc_info.value.context["layer"] == "client"
            assert bridge.executed_queries == []
        finally:
            session.close()

    def test_read_only_is_a_runtime_voyager_error(self) -> None:
        assert issubclass(ReadOnlyViolation, VoyagerRuntimeError)

    def test_read_only_rejects_compiled_mutations(self) -> None:
        session = Session(_ExplodingBridge(), read_only=True)
        try:
            compiled = Query.match("p").detach_delete("p").compile()
            with pytest.raises(ReadOnlyViolation) as exc_info:
                session.execute(compiled)
            assert "DETACH DELETE" in str(exc_info.value)
        finally:
            session.close()

    def test_read_only_rejects_mutations_inside_transactions(self) -> None:
        session = Session(MockBridge(), read_only=True)
        try:
            with session.transaction() as tx:
                with pytest.raises(ReadOnlyViolation):
                    tx.execute(Query.create().node(labels=["Person"], variable="p"))
        finally:
            session.close()

    def test_read_only_reads_still_execute(self) -> None:
        bridge = MockBridge()
        session = Session(bridge, read_only=True)
        try:
            session.execute(_read_query())
            assert len(bridge.executed_queries) == 1
        finally:
            session.close()

    def test_read_only_rejects_flush_and_ddl(self) -> None:
        session = Session(MockBridge(), read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.flush()
            with pytest.raises(ReadOnlyViolation):
                session.create_indexes()
        finally:
            session.close()


class TestProtectedSessions:
    def test_protected_blocks_destructive_clauses_before_bridge_io(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge, protected=True)
        try:
            for clause, query in _destructive_queries():
                with pytest.raises(VoyagerError) as exc_info:
                    session.execute(query)
                assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
                assert clause in str(exc_info.value)
            assert bridge.executed_queries == []
        finally:
            session.close()

    def test_protected_allows_create_merge_and_set(self) -> None:
        bridge = MockBridge()
        session = Session(bridge, protected=True)
        try:
            for _, query in _mutating_queries()[:3]:
                session.execute(query)
            assert len(bridge.executed_queries) == 3
        finally:
            session.close()

    def test_allow_destructive_opts_in(self) -> None:
        bridge = MockBridge()
        session = Session(bridge, protected=True, allow_destructive=True)
        try:
            for _, query in _destructive_queries():
                session.execute(query)
            assert len(bridge.executed_queries) == 3
        finally:
            session.close()

    def test_read_only_wins_over_allow_destructive(self) -> None:
        session = Session(MockBridge(), read_only=True, allow_destructive=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.execute(Query.match("p").delete("p"))
        finally:
            session.close()


class TestDryRun:
    def test_execute_dry_run_skips_io_and_carries_statement(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge)
        try:
            result = session.execute(
                Query.match("p").set(**{"p.age": 2}).return_("p.name"),
                {"extra": "value"},
                dry_run=True,
            )
        finally:
            session.close()
        assert result.dry_run is True
        assert result == []
        assert "SET p.age = $p0" in result.statement
        assert result.parameters == {"p0": 2, "extra": "value"}

    def test_dry_run_validates_parameters(self) -> None:
        session = Session(MockBridge())
        try:
            with pytest.raises(ValueError):
                session.execute("RETURN 1 LIMIT $limit", {"limit": -1}, dry_run=True)
        finally:
            session.close()

    def test_dry_run_rejects_mutations_on_read_only_session(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge, read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.execute(_mutating_queries()[0][1], dry_run=True)
        finally:
            session.close()

    def test_async_execute_dry_run_matches_sync(self) -> None:
        async def run() -> None:
            bridge = _ExplodingAsyncBridge()
            session = AsyncSession(bridge=bridge, dialect="cypher")
            try:
                result = await session.execute(_read_query(), dry_run=True)
            finally:
                await session.close()
            assert result.dry_run is True
            assert result.parameters == {}
            assert "MATCH (p)" in result.statement

        asyncio.run(run())

    def test_run_bulk_dry_run_sync(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge)
        try:
            metrics = session.run_bulk(_bulk_plan(), dry_run=True)
        finally:
            session.close()
        assert metrics.simulated is True
        assert metrics.total_batches == 2
        assert metrics.total_records == 3
        assert metrics.statement == "CREATE (p:Person {name: $name})"

    def test_run_bulk_dry_run_async(self) -> None:
        async def run() -> None:
            bridge = _ExplodingAsyncBridge()
            session = AsyncSession(bridge=bridge, dialect="cypher")
            try:
                metrics = await session.run_bulk(_bulk_plan(), dry_run=True)
            finally:
                await session.close()
            assert metrics.simulated is True
            assert metrics.total_batches == 2
            assert metrics.total_records == 3

        asyncio.run(run())


class TestHooks:
    def test_hooks_fire_in_order_with_final_statement_and_duration(self) -> None:
        events: list[tuple[str, Any]] = []
        session = Session(MockBridge())
        try:
            session.add_hook(
                before_execute=lambda stmt, params: events.append(("before", (stmt, params))),
                after_execute=lambda stmt, result, ms: events.append(("after", (stmt, result, ms))),
            )
            result = session.execute(_read_query(), {"x": 1})
        finally:
            session.close()
        assert [kind for kind, _ in events] == ["before", "after"]
        before_stmt, before_params = events[0][1]
        after_stmt, after_result, after_ms = events[1][1]
        assert before_stmt == result.statement
        assert after_stmt == result.statement
        assert before_params == {"x": 1}
        assert after_result is result
        assert isinstance(after_ms, float) and after_ms >= 0.0

    def test_before_hook_can_block_and_propagates_unchanged(self) -> None:
        bridge = _ExplodingBridge()
        session = Session(bridge)
        marker = RuntimeError("blocked by policy")

        def block(stmt: str, params: dict) -> None:
            raise marker

        try:
            session.add_hook(before_execute=block)
            with pytest.raises(RuntimeError) as exc_info:
                session.execute(_read_query())
            assert exc_info.value is marker
            assert bridge.executed_queries == []
        finally:
            session.close()

    def test_hook_handle_removal(self) -> None:
        calls: list[str] = []
        session = Session(MockBridge())
        try:
            handle = session.add_hook(before_execute=lambda stmt, params: calls.append(stmt))
            assert handle.active is True
            session.execute(_read_query())
            assert len(calls) == 1
            assert handle.remove() is True
            assert handle.active is False
            assert handle.remove() is False
            session.execute(_read_query())
            assert len(calls) == 1
        finally:
            session.close()

    def test_after_hook_exception_propagates_and_session_stays_usable(self) -> None:
        session = Session(MockBridge())
        calls: list[int] = []

        def boom(stmt: str, result: object, ms: float) -> None:
            calls.append(1)
            if len(calls) == 1:
                raise RuntimeError("after hook failed")

        try:
            session.add_hook(after_execute=boom)
            with pytest.raises(RuntimeError, match="after hook failed"):
                session.execute(_read_query())
            session.execute(_read_query())
        finally:
            session.close()

    def test_hooks_fire_for_dry_run_with_flagged_result(self) -> None:
        seen: list[bool] = []
        session = Session(MockBridge())
        try:
            session.add_hook(
                after_execute=lambda stmt, result, ms: seen.append(result.dry_run),
            )
            result = session.execute(_read_query(), dry_run=True)
        finally:
            session.close()
        assert result.dry_run is True
        assert seen == [True]

    def test_add_hook_requires_a_callback(self) -> None:
        session = Session(MockBridge())
        try:
            with pytest.raises(VoyagerInputValueError):
                session.add_hook()
        finally:
            session.close()

    def test_sync_session_rejects_coroutine_hook(self) -> None:
        async def hook(stmt: str, params: dict) -> None:
            return None

        session = Session(MockBridge())
        try:
            with pytest.raises(TypeError, match="coroutine"):
                session.add_hook(before_execute=hook)
        finally:
            session.close()

    def test_async_session_accepts_sync_and_coroutine_hooks(self) -> None:
        async def run() -> list[str]:
            events: list[str] = []
            session = AsyncSession(bridge=AsyncMockBridge(), dialect="cypher")

            async def before(stmt: str, params: dict) -> None:
                events.append("async-before")

            def after(stmt: str, result: object, ms: float) -> None:
                events.append("sync-after")

            try:
                session.add_hook(before_execute=before, after_execute=after)
                await session.execute(_read_query())
                await session.execute(_read_query(), dry_run=True)
            finally:
                await session.close()
            return events

        assert asyncio.run(run()) == [
            "async-before",
            "sync-after",
            "async-before",
            "sync-after",
        ]

    def test_async_before_hook_can_block(self) -> None:
        async def run() -> None:
            session = AsyncSession(bridge=_ExplodingAsyncBridge(), dialect="cypher")

            async def before(stmt: str, params: dict) -> None:
                raise RuntimeError("blocked async")

            try:
                session.add_hook(before_execute=before)
                with pytest.raises(RuntimeError, match="blocked async"):
                    await session.execute(_read_query())
            finally:
                await session.close()

        asyncio.run(run())


class TestReadOnlySessionProperties:
    def test_explicit_arguments_win_over_profile_defaults(self) -> None:
        session = Session(MockBridge(), read_only=True, protected=True, allow_destructive=False)
        try:
            assert session.read_only is True
            assert session.protected is True
            assert session.allow_destructive is False
        finally:
            session.close()


class TestGovernanceCoverage:
    def test_write_procedure_is_a_mutation(self) -> None:
        query = Query.call("apoc.periodic.iterate", "MATCH (n) DETACH DELETE n", {})
        assert query.has_mutations() is True
        assert query.has_destructive_mutations() is True
        compiled = query.compile()
        assert compiled.contains_mutation is True
        assert compiled.contains_destructive_mutation is True

    def test_read_only_blocks_write_procedure(self) -> None:
        session = Session(MockBridge(), read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.execute(Query.call("apoc.create.node", ["Person"], {}))
        finally:
            session.close()

    def test_protected_blocks_destructive_procedure(self) -> None:
        session = Session(MockBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(Query.call("apoc.nodes.delete", ["n"], {}))
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_hand_built_compiled_query_has_unknown_metadata(self) -> None:
        from voyager_ogm.query import CompiledQuery

        compiled = CompiledQuery(statement="CREATE (n) RETURN n", parameters={})
        assert compiled.contains_mutation is None
        assert compiled.contains_destructive_mutation is None
        bridge = MockBridge()
        session = Session(bridge, read_only=True)
        try:
            # Unknown metadata is treated like a raw string: only the wire enforces it.
            session.execute(compiled)
            assert len(bridge.executed_queries) == 1
        finally:
            session.close()

    def test_raw_statement_is_not_keyword_scanned_for_protected(self) -> None:
        bridge = MockBridge()
        session = Session(bridge, protected=True)
        try:
            session.execute("MATCH (p) DETACH DELETE p")
            assert len(bridge.executed_queries) == 1
        finally:
            session.close()

    def test_schema_manager_drop_property_graph_is_blocked(self) -> None:
        from voyager_ogm.schema import SchemaManager

        session = Session(MockBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                SchemaManager.drop_property_graph(session, "g")
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_read_only_blocks_stream_bulk_and_transaction(self) -> None:
        session = Session(MockBridge(), read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.stream(Query.create().node(labels=["Person"], variable="p"))
            with pytest.raises(ReadOnlyViolation):
                session.run_bulk(_bulk_plan())
            with pytest.raises(ReadOnlyViolation):
                session.run_bulk(_bulk_plan(), dry_run=True)
            with pytest.raises(ReadOnlyViolation):
                session.transaction().execute(Query.create().node(labels=["Person"], variable="p"))
        finally:
            session.close()

    def test_async_read_only_blocks_mutations(self) -> None:
        async def run() -> None:
            session = AsyncSession(bridge=AsyncMockBridge(), read_only=True)
            try:
                with pytest.raises(ReadOnlyViolation):
                    await session.execute(Query.create().node(labels=["Person"], variable="p"))
            finally:
                await session.close()

        asyncio.run(run())

    def test_per_call_read_only_only_tightens(self) -> None:
        session = Session(MockBridge())
        try:
            with pytest.raises(ReadOnlyViolation):
                session.execute(
                    Query.create().node(labels=["Person"], variable="p"),
                    read_only=True,
                )
        finally:
            session.close()
        ro_session = Session(MockBridge(), read_only=True)
        try:
            ro_session.execute(_read_query(), read_only=False)
            with pytest.raises(ReadOnlyViolation):
                ro_session.execute(
                    Query.create().node(labels=["Person"], variable="p"),
                    read_only=False,
                )
        finally:
            ro_session.close()

    def test_dry_run_reports_whether_input_was_validated(self) -> None:
        session = Session(MockBridge())
        try:
            parsed = session.execute(_read_query(), dry_run=True)
            raw = session.execute("RETURN 1", dry_run=True)
            assert parsed.validated is True
            assert raw.validated is False
        finally:
            session.close()

    def test_hooks_fire_for_stream_polars_and_bulk(self) -> None:
        events: list[tuple[str, str, int]] = []

        def before(statement: str, params: dict) -> None:
            events.append(("before", statement, 0))

        def after(statement: str, result: Any, duration_ms: float) -> None:
            events.append(("after", statement, len(result)))

        session = Session(MockBridge())
        session.add_hook(before_execute=before, after_execute=after)
        try:
            with session.stream(_read_query(), fetch_size=2) as stream:
                list(stream)
            session.execute_to_polars(_read_query())
            session.run_bulk(_bulk_plan())
        finally:
            session.close()
        assert [event[0] for event in events].count("before") == 4
        assert [event[0] for event in events].count("after") == 4

    def test_before_hook_vetoes_columnar_and_stream_paths(self) -> None:
        def before(statement: str, params: dict) -> None:
            raise RuntimeError("blocked")

        session = Session(MockBridge())
        session.add_hook(before_execute=before)
        try:
            with pytest.raises(RuntimeError):
                session.stream(_read_query())
            with pytest.raises(RuntimeError):
                session.execute_to_polars(_read_query())
            with pytest.raises(RuntimeError):
                session.run_bulk(_bulk_plan())
        finally:
            session.close()


class TestReadOnlyConstruction:
    def test_in_memory_duckdb_cannot_be_read_only(self) -> None:
        with pytest.raises(VoyagerError) as exc_info:
            Session("duckdb://:memory:", read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"

    def test_file_duckdb_opens_read_only_and_rejects_writes(self, tmp_path: Any) -> None:
        import duckdb

        path = tmp_path / "ro.duckdb"
        duckdb.connect(str(path)).close()
        session = Session(f"duckdb://{path}", read_only=True)
        try:
            assert session.bridge.read_only is True
            with pytest.raises(Exception) as exc_info:
                session.execute("CREATE TABLE t (x int)")
            assert getattr(exc_info.value, "code", None) == "READ_ONLY_VIOLATION"
        finally:
            session.close()

    def test_caller_duckdb_connection_is_never_mutated(self) -> None:
        import duckdb

        conn = duckdb.connect(":memory:")
        with pytest.raises(VoyagerError) as exc_info:
            Session(conn, read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
        conn.close()

    def test_caller_native_client_must_already_be_read_only(self) -> None:
        from voyager_ogm._voyager_rs import NativeClient

        writable = NativeClient("bolt://127.0.0.1:1")
        with pytest.raises(VoyagerError) as exc_info:
            Session(writable, read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
        writable.close()

        read_only = NativeClient.connect_read_only("bolt://127.0.0.1:1")
        session = Session(read_only, read_only=True)
        try:
            assert session.read_only is True
            assert session.native_client.read_only is True
        finally:
            session.close()

    def test_caller_async_bridge_must_already_be_read_only(self) -> None:
        import duckdb
        from voyager_ogm.bridges import AsyncDuckDbBridge

        bridge = AsyncDuckDbBridge(duckdb.connect(":memory:"))
        with pytest.raises(VoyagerError) as exc_info:
            AsyncSession(bridge, read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"

    def test_migration_runner_carries_read_only_source(self, tmp_path: Any) -> None:
        from voyager_ogm._voyager_rs import NativeClient
        from voyager_ogm.migrations import MigrationRunner

        client = NativeClient.connect_read_only("bolt://127.0.0.1:1")
        try:
            runner = MigrationRunner(client, tmp_path)
            assert runner._read_only is True
            with pytest.raises(ReadOnlyViolation):
                runner.upgrade()
        finally:
            client.close()


class TestBridgeReadOnly:
    def test_falkordb_bridge_requires_ro_query(self) -> None:
        from voyager_ogm.bridges import FalkorDBBridge

        class _Graph:
            def __init__(self) -> None:
                self.calls: list[Any] = []

            def query(self, *args: Any, **kwargs: Any) -> Any:
                self.calls.append((args, kwargs))
                return []

        graph = _Graph()
        bridge = FalkorDBBridge(graph, read_only=True)
        with pytest.raises(VoyagerError) as exc_info:
            bridge.execute("MATCH (n) RETURN n")
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
        assert graph.calls == []

    def test_bridge_bulk_rejects_read_only(self) -> None:
        from voyager_ogm.bridges import FalkorDBBridge

        class _Graph:
            def query(self, *args: Any, **kwargs: Any) -> Any:
                raise AssertionError("bulk must not reach a read-only bridge")

        bridge = FalkorDBBridge(_Graph(), read_only=True)
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute_bulk(_bulk_plan())
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
