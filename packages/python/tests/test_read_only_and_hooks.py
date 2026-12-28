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
        assert "SET p.age = $__v0" in result.statement
        assert result.parameters == {"__v0": 2, "extra": "value"}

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

    def test_hand_built_compiled_query_enforces_statement_policy(self) -> None:
        from voyager_ogm.query import CompiledQuery

        compiled_write = CompiledQuery(statement="CREATE (n) RETURN n", parameters={})
        assert compiled_write.contains_mutation is None
        assert compiled_write.contains_destructive_mutation is None
        bridge = MockBridge()
        session = Session(bridge, read_only=True)
        try:
            with pytest.raises(ReadOnlyViolation):
                session.execute(compiled_write)
            compiled_read = CompiledQuery(statement="MATCH (n) RETURN n", parameters={})
            session.execute(compiled_read)
            assert len(bridge.executed_queries) == 1
        finally:
            session.close()

    def test_raw_statement_is_classified_for_protected(self) -> None:
        bridge = MockBridge()
        session = Session(bridge, protected=True)
        try:
            session.execute("MATCH (n) RETURN n")
            assert len(bridge.executed_queries) == 1
            with pytest.raises(VoyagerError) as exc_info:
                session.execute("MATCH (p) DETACH DELETE p")
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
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
    def test_relate_uri_cannot_be_read_only(self) -> None:
        from voyager_ogm.bridges import create_bridge

        with pytest.raises(VoyagerError) as exc_info:
            create_bridge("relate://:memory:", read_only=True)
        assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"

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


def _destructive_bulk_plan(statement: str = "MATCH (n) DETACH DELETE n") -> BulkIngestionPlan:
    return BulkIngestionPlan(
        statement=statement,
        total_records=1,
        batch_size=1,
        dialect="cypher",
        batches_data=[[{"name": "a"}]],
    )


class TestBulkGovernance:
    def test_protected_blocks_destructive_bulk_plan(self) -> None:
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(_destructive_bulk_plan())
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_protected_blocks_escaped_clause_keyword_bulk_statements(self) -> None:
        statements = [
            r"MATCH (n:ZzUescOffline) \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) \u0053ET n.p = null",
        ]
        for statement in statements:
            session = Session(_ExplodingBridge(), protected=True)
            try:
                with pytest.raises(VoyagerError) as exc_info:
                    session.run_bulk(_destructive_bulk_plan(statement))
                assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED", statement
            finally:
                session.close()

        session = Session(_ExplodingBridge(), protected=True)
        try:
            plan = BulkIngestionPlan(
                statement="CREATE (p:Person)",
                total_records=2,
                batch_size=1,
                dialect="cypher",
                batches_data=[[{"name": "a"}], [{"name": "b"}]],
                batch_statements=[
                    "CREATE (p:Person)",
                    r"MATCH (n:ZzUescOffline) \u0044ELETE n",
                ],
            )
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(plan)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_protected_blocks_bare_escape_outside_quotes_in_bulk_statement(self) -> None:
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(
                    _destructive_bulk_plan(r"MATCH (n:ZzUescOffline) RETURN n \u0041S x")
                )
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_protected_allows_literal_escape_that_breaks_the_decoded_text(self) -> None:
        statements = [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            'MATCH (n:ZzUescOffline) WHERE n.p = \'{"q":"\\u0027"}\' RETURN n',
            'MATCH (n:ZzUescOffline) WHERE n.p = \'{"q":"\\u005c"}\' RETURN n',
        ]
        for statement in statements:
            session = Session(MockBridge(), protected=True)
            try:
                metrics = session.run_bulk(_destructive_bulk_plan(statement))
                assert metrics.total_records == 1, statement
            finally:
                session.close()

    def test_protected_blocks_decoded_readings_with_odd_characters(self) -> None:
        statements = [
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u200bb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u034fb \u0044ELETE n",
            "MATCH (n:ZzUescOffline) // $q$ note $q$\n\\u0044ELETE n",
            "MATCH (n:ZzUescOffline) WHERE n.`$q$ $q$` = 1 \\u0044ELETE n",
            r"MATCH (n:ZzUescOffline) /* x \u002a\u002f DELETE n",
            r"MATCH (n:ZzUescOffline) /* x \u002a\u002f \u0044ELETE n",
            "MATCH (n:ZzUescOffline) /* /* */ DETACH DELETE n",
            "MATCH (n:ZzUescOffline) // note \\u000aDELETE n",
            "MATCH (n:ZzUescOffline) // note \\u000dDELETE n",
            "MATCH (n:ZzUescOffline) // note \\u000a\\u0044ELETE n",
            "MATCH (n:ZzUescOffline) // note \\u000d\\u0044ELETE n",
        ]
        for statement in statements:
            session = Session(_ExplodingBridge(), protected=True)
            try:
                with pytest.raises(VoyagerError) as exc_info:
                    session.run_bulk(_destructive_bulk_plan(statement))
                assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED", statement
            finally:
                session.close()

    def test_protected_allows_r1_literal_escape_controls(self) -> None:
        statements = [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            'MATCH (n:ZzUescOffline) WHERE n.p = \'{"q":"\\u0027"}\' RETURN n',
            'MATCH (n:ZzUescOffline) WHERE n.p = \'{"q":"\\u005c"}\' RETURN n',
        ]
        for statement in statements:
            session = Session(MockBridge(), protected=True)
            try:
                metrics = session.run_bulk(_destructive_bulk_plan(statement))
                assert metrics.total_records == 1, statement
            finally:
                session.close()

    def test_protected_refuses_unrecognized_decoded_literal_boundary(self) -> None:
        statements = [
            "SELECT '''",
            "SELECT '\\'",
            "RETURN '''",
            "RETURN '\\'",
        ]
        for statement in statements:
            session = Session(_ExplodingBridge(), protected=True)
            try:
                with pytest.raises(VoyagerError) as exc_info:
                    session.run_bulk(_destructive_bulk_plan(statement))
                assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED", statement
            finally:
                session.close()

    def test_protected_blocks_destructive_batch_statement(self) -> None:
        plan = BulkIngestionPlan(
            statement="CREATE (p:Person)",
            total_records=2,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"name": "a"}], [{"name": "b"}]],
            batch_statements=["CREATE (p:Person)", "MATCH (n) DETACH DELETE n"],
        )
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(plan)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    @pytest.mark.parametrize(
        "statement",
        [
            "MATCH (n:ZzClsOffline) WITH n AS call SET call.p = null RETURN call",
            "MATCH (n:ZzClsOffline) WITH n AS call SET call = {id: 1} RETURN call",
            "MATCH (n:ZzClsOffline) WITH n AS call SET call += {p: null} RETURN call",
            "MATCH (n:ZzClsOffline) WITH n AS call SET `call`.p = null RETURN call",
            "MATCH (n:ZzClsOffline) WITH n AS call SET `call` = {id: 1} RETURN call",
            "MATCH (n:ZzClsOffline) WITH n AS call DELETE call",
            "MATCH (n:ZzClsOffline) WITH n AS Call DETACH DELETE `call`",
            "MATCH (n:ZzClsOffline) WITH n AS CALL REMOVE call.p",
            "MATCH (n:ZzClsOffline) WITH n AS call CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
        ],
    )
    def test_protected_blocks_destructive_clause_after_identifier_named_call(
        self, statement: str
    ) -> None:
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(_destructive_bulk_plan(statement))
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_protected_allows_read_with_identifier_named_call(self) -> None:
        session = Session(MockBridge(), protected=True)
        try:
            metrics = session.run_bulk(
                _destructive_bulk_plan("MATCH (n:ZzClsOffline) RETURN n.call AS call")
            )
            assert metrics.total_records == 1
        finally:
            session.close()

    def test_protected_allows_non_destructive_bulk_plan(self) -> None:
        session = Session(MockBridge(), protected=True)
        try:
            metrics = session.run_bulk(_bulk_plan())
            assert metrics.total_records == 3
        finally:
            session.close()

    def test_allow_destructive_permits_destructive_bulk_plan(self) -> None:
        session = Session(MockBridge(), protected=True, allow_destructive=True)
        try:
            metrics = session.run_bulk(_destructive_bulk_plan())
            assert metrics.statement == "MATCH (n) DETACH DELETE n"
        finally:
            session.close()

    def test_protected_unknown_bulk_statement_fails_closed(self) -> None:
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(_destructive_bulk_plan("FROB (n)"))
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_protected_nested_block_comment_bulk_statement_fails_closed(self) -> None:
        session = Session(_ExplodingBridge(), protected=True)
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.run_bulk(_destructive_bulk_plan("MATCH (n) /* /* */ DETACH DELETE n"))
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_bulk_dry_run_fires_hooks_with_dry_marker(self) -> None:
        events: list[tuple[str, Any]] = []
        session = Session(_ExplodingBridge())
        try:
            session.add_hook(
                before_execute=lambda stmt, params: events.append(("before", stmt)),
                after_execute=lambda stmt, result, ms: events.append(("after", result)),
            )
            metrics = session.run_bulk(_bulk_plan(), dry_run=True)
        finally:
            session.close()
        assert metrics.simulated is True
        assert [kind for kind, _ in events] == ["before", "after", "before", "after"]
        after_results = [value for kind, value in events if kind == "after"]
        assert all(result.dry_run is True for result in after_results)

    def test_async_bulk_dry_run_fires_hooks_with_dry_marker(self) -> None:
        async def run() -> list[tuple[str, Any]]:
            events: list[tuple[str, Any]] = []
            session = AsyncSession(bridge=AsyncMockBridge(), dialect="cypher")

            async def before(stmt: str, params: dict) -> None:
                events.append(("before", stmt))

            def after(stmt: str, result: Any, ms: float) -> None:
                events.append(("after", result))

            try:
                session.add_hook(before_execute=before, after_execute=after)
                metrics = await session.run_bulk(_bulk_plan(), dry_run=True)
                assert metrics.simulated is True
            finally:
                await session.close()
            return events

        events = asyncio.run(run())
        assert [kind for kind, _ in events] == ["before", "after", "before", "after"]
        assert all(value.dry_run is True for kind, value in events if kind == "after")


class TestTransactionHooks:
    def test_direct_sync_transaction_stream_and_columnar_fire_hooks(self) -> None:
        events: list[str] = []
        session = Session(MockBridge())
        try:
            session.add_hook(
                before_execute=lambda stmt, params: events.append("before"),
                after_execute=lambda stmt, result, ms: events.append("after"),
            )
            with session.transaction() as tx:
                tx.execute("RETURN 1")
                tx.execute_to_polars("RETURN 1")
                tx.execute_to_arrow("RETURN 1")
                with tx.stream("RETURN 1") as stream:
                    list(stream)
        finally:
            session.close()
        assert events.count("before") == 4
        assert events.count("after") == 4

    def test_direct_transaction_stream_before_hook_can_veto(self) -> None:
        session = Session(MockBridge())
        try:
            session.add_hook(
                before_execute=lambda stmt, params: (_ for _ in ()).throw(RuntimeError("veto"))
            )
            with session.transaction() as tx:
                with pytest.raises(RuntimeError, match="veto"):
                    tx.stream("RETURN 1")
        finally:
            session.close()

    def test_async_transaction_stream_and_columnar_fire_hooks(self) -> None:
        import duckdb

        async def run() -> list[str]:
            events: list[str] = []
            session = AsyncSession(bridge=duckdb.connect(), dialect="duckpgq")

            async def before(stmt: str, params: dict) -> None:
                events.append("before")

            async def after(stmt: str, result: Any, ms: float) -> None:
                events.append("after")

            try:
                session.add_hook(before_execute=before, after_execute=after)
                async with session.transaction() as tx:
                    await tx.execute("SELECT 1 AS n")
                    await tx.execute_to_polars("SELECT 1 AS n")
                    await tx.execute_to_arrow("SELECT 1 AS n")
                    async with tx.stream("SELECT 1 AS n") as stream:
                        [batch async for batch in stream]
                    async with session.stream("SELECT 1 AS n") as stream:
                        [batch async for batch in stream]
            finally:
                await session.close()
            return events

        events = asyncio.run(run())
        assert events.count("before") == 5
        assert events.count("after") == 5

    def test_async_transaction_stream_before_hook_can_veto(self) -> None:
        import duckdb

        async def run() -> None:
            session = AsyncSession(bridge=duckdb.connect(), dialect="duckpgq")

            async def before(stmt: str, params: dict) -> None:
                raise RuntimeError("veto")

            try:
                session.add_hook(before_execute=before)
                async with session.transaction() as tx:
                    with pytest.raises(RuntimeError, match="veto"):
                        await tx.stream("SELECT 1 AS n")
            finally:
                await session.close()

        asyncio.run(run())


class TestPerCallReadOnlyPaths:
    def test_stream_polars_and_arrow_accept_read_only_only_tightening(self) -> None:
        session = Session(MockBridge())
        try:
            with pytest.raises(VoyagerError) as exc_info:
                session.stream(_read_query(), read_only=True)
            assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
            with pytest.raises(VoyagerError) as exc_info:
                session.execute_to_polars(_read_query(), read_only=True)
            assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
            with pytest.raises(VoyagerError) as exc_info:
                session.execute_to_arrow(_read_query(), read_only=True)
            assert exc_info.value.code == "READ_ONLY_UNSUPPORTED"
            with pytest.raises(ReadOnlyViolation):
                session.stream(Query.create().node(labels=["Person"], variable="p"), read_only=True)
        finally:
            session.close()

        read_only_session = Session(MockBridge(), read_only=True)
        try:
            with read_only_session.stream(_read_query(), read_only=False) as stream:
                list(stream)
            read_only_session.execute_to_polars(_read_query(), read_only=False)
            read_only_session.execute_to_arrow(_read_query(), read_only=False)
        finally:
            read_only_session.close()


class TestCompiledAndBridgeGovernance:
    def test_reserved_runtime_parameter_keys_refused_in_every_mode(self) -> None:
        from unittest.mock import MagicMock

        from voyager_ogm.ingestion import BulkIngestionBatch
        from voyager_ogm.models import Node
        from voyager_ogm.query import CompiledQuery

        class ZzGovItem(Node):
            __label__ = "ZzGovItem"
            name: str

        class _ReservedKeyPlan(BulkIngestionPlan):
            def __init__(self, reserved_key: str) -> None:
                super().__init__(
                    statement="UNWIND $batch AS row CREATE (n:ZzGovItem) SET n = row",
                    total_records=1,
                    batch_size=1,
                    dialect="cypher",
                    batches_data=[[{"name": "a"}]],
                )
                self._reserved_key = reserved_key

            def __iter__(self):
                yield BulkIngestionBatch(
                    batch_index=0,
                    statement=self.statement,
                    parameters={"batch": [{"name": "a"}], self._reserved_key: None},
                    record_count=1,
                )

        q = Query.match("n").set(**{"n.p": "keep"}).return_("n")
        cq = CompiledQuery(statement="MATCH (n) SET n.p = $__v0 RETURN n", parameters={"__v0": "x"})
        cq_sql = CompiledQuery(
            statement="SELECT * FROM zz_t WHERE a = $x",
            parameters={"x": 1},
            dialect="sql_pgq",
        )

        for key in ("__v0", "__V0", "__v_override", "__v12"):
            plan = _ReservedKeyPlan(key)
            for ro, prot in ((False, False), (True, False), (False, True)):
                sess = Session(MockBridge(), read_only=ro, protected=prot)
                try:
                    for target in (
                        "MATCH (n) RETURN n",
                        q,
                        cq,
                        CompiledQuery(statement="RETURN 1", parameters={}),
                    ):
                        with pytest.raises(VoyagerInputValueError) as exc_info:
                            sess.execute(target, parameters={key: None})
                        assert exc_info.value.code == "INVALID_INPUT"
                    with pytest.raises(VoyagerInputValueError) as exc_info:
                        with sess.transaction() as tx:
                            tx.execute("RETURN 1", parameters={key: "x"})
                    assert exc_info.value.code == "INVALID_INPUT"
                finally:
                    sess.close()

            with Session(MockBridge()) as bulk_sess:
                with pytest.raises(VoyagerInputValueError) as exc_info:
                    bulk_sess.run_bulk(plan)
                assert exc_info.value.code == "INVALID_INPUT"

            with pytest.raises(VoyagerInputValueError) as exc_info:
                cq_sql.for_psycopg(parameters={key: None})
            assert exc_info.value.code == "INVALID_INPUT"

            with Session(_ExplodingBridge(), protected=True) as prot_sess:
                with pytest.raises(VoyagerInputValueError) as exc_info:
                    prot_sess.execute(q, parameters={key: None})
                assert exc_info.value.code == "INVALID_INPUT"

            async def _async_check(
                param_key: str = key, bulk_plan: _ReservedKeyPlan = plan
            ) -> None:
                asess = AsyncSession(AsyncMockBridge())
                try:
                    with pytest.raises(VoyagerInputValueError) as exc_info:
                        await asess.execute("RETURN 1", parameters={param_key: None})
                    assert exc_info.value.code == "INVALID_INPUT"
                    with pytest.raises(VoyagerInputValueError) as exc_info:
                        async with asess.transaction() as tx:
                            await tx.execute(q, parameters={param_key: "x"})
                    assert exc_info.value.code == "INVALID_INPUT"
                    with pytest.raises(VoyagerInputValueError) as exc_info:
                        await asess.run_bulk(bulk_plan)
                    assert exc_info.value.code == "INVALID_INPUT"
                finally:
                    await asess.close()

            asyncio.run(_async_check())

        assert ZzGovItem.__label__ == "ZzGovItem"
        MagicMock()

    def test_protected_session_resolves_query_compiled_and_raw_post_merge(self) -> None:
        from voyager_ogm.query import CompiledQuery

        bridge = MockBridge()
        sess = Session(bridge, protected=True)
        try:
            q_safe = Query.match("n").set(**{"n.name": "alice"}).return_("n")
            sess.execute(q_safe)
            assert len(bridge.executed_queries) == 1

            q_null = Query.match("n").set(**{"n.name": None}).return_("n")
            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(q_null)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            q_remove = Query.match("n").remove("n.name").return_("n")
            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(q_remove)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            c_param = CompiledQuery(
                statement="MATCH (n) SET n.name = $val RETURN n",
                parameters={},
                contains_mutation=True,
                contains_destructive_mutation=False,
            )
            sess.execute(c_param, parameters={"val": "alice"})
            assert len(bridge.executed_queries) == 2

            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(c_param, parameters={"val": None})
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(c_param, parameters={})
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            forged = CompiledQuery(
                statement="MATCH (n) DETACH DELETE n",
                parameters={},
                contains_mutation=False,
                contains_destructive_mutation=False,
            )
            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(forged)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            null_compiled = CompiledQuery(
                statement="MATCH (n) SET n.name = $val RETURN n",
                parameters={"val": None},
                contains_mutation=True,
                contains_destructive_mutation=False,
            )
            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(null_compiled)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            safe_compiled = CompiledQuery(
                statement="CREATE (n:Person {name: $__v0}) RETURN n",
                parameters={"__v0": "alice"},
                contains_mutation=True,
                contains_destructive_mutation=False,
            )
            sess.execute(safe_compiled)
            assert len(bridge.executed_queries) == 3

            raw_unknown = CompiledQuery(statement="CREATE (m:Person) RETURN m", parameters={})
            with pytest.raises(VoyagerError) as exc_info:
                sess.execute(raw_unknown)
            assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"

            sess.execute("SELECT 1")
            sess.execute("MATCH (n) RETURN n")
            assert len(bridge.executed_queries) == 5
        finally:
            sess.close()

    def test_postgres_bridge_read_only_blocks_do_copy_and_uses_scs(self) -> None:
        from unittest.mock import MagicMock

        from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

        class FakePgConn:
            def __init__(self, scs: bool) -> None:
                self.pgconn = True
                self.prepare_threshold = 0
                self.autocommit = True
                self.executed: list[tuple[str, Any]] = []

                class _Info:
                    def parameter_status(self, key: str | bytes) -> str | bytes | None:
                        if key in ("standard_conforming_strings", b"standard_conforming_strings"):
                            return "on" if scs else "off"
                        return None

                self.info = _Info()

            def cursor(self, *args: Any, **kwargs: Any) -> Any:
                parent = self

                class _Cur:
                    description = None
                    statusmessage = "SELECT 1"

                    def __enter__(self) -> _Cur:
                        return self

                    def __exit__(self, *exc: Any) -> None:
                        return None

                    def execute(self, stmt: str, params: Any = None, **kw: Any) -> None:
                        parent.executed.append((stmt, params))

                    def fetchall(self) -> list[tuple[Any, ...]]:
                        return []

                    def close(self) -> None:
                        return None

                return _Cur()

            def transaction(self) -> Any:
                return MagicMock()

        conn_on = FakePgConn(scs=True)
        bridge = PostgresBridge(conn_on, dialect="sql_pgq", read_only=True)
        for bad_stmt in ("DO $$ BEGIN PERFORM 1; END $$", "COPY zz_t TO '/tmp/out.csv'"):
            for fn in (
                lambda s=bad_stmt: bridge.execute(s),
                lambda s=bad_stmt: bridge.execute_to_arrow(s),
                lambda s=bad_stmt: bridge.execute_to_polars(s),
                lambda s=bad_stmt: bridge.stream(s),
            ):
                with pytest.raises(ReadOnlyViolation):
                    fn()
            tx = bridge.begin_transaction()
            try:
                with pytest.raises(ReadOnlyViolation):
                    tx.execute(bad_stmt)
            finally:
                tx.rollback()
        assert all("DO " not in stmt and "COPY " not in stmt for stmt, _ in conn_on.executed)

        async def _async_pg() -> None:
            abridge = AsyncPostgresBridge(conn_on, dialect="sql_pgq", read_only=True)
            with pytest.raises(ReadOnlyViolation):
                await abridge.execute("COPY zz_t TO '/tmp/out.csv'")

        asyncio.run(_async_pg())

        conn_off = FakePgConn(scs=False)
        bridge_off = PostgresBridge(conn_off, dialect="sql_pgq", read_only=True)
        with pytest.raises(VoyagerError) as exc_info:
            bridge_off.execute("SELECT '\\'")
        assert exc_info.value.code == "UNTERMINATED_QUERY_TEXT"

    def test_duckdb_bridge_read_only_policy_and_autoinstall(self, tmp_path: Any) -> None:
        import duckdb
        from voyager_ogm.bridges.duckdb import AsyncDuckDbBridge, DuckDbBridge

        db_file = tmp_path / "zz_ro.duckdb"
        csv_file = tmp_path / "zz_data.csv"
        csv_file.write_text("id,k,v\n1,a,10\n", encoding="utf-8")
        parquet_file = tmp_path / "zz_data.parquet"
        wcon = duckdb.connect(str(db_file))
        wcon.execute("CREATE TABLE zz_t (id INT, k VARCHAR, v INT)")
        wcon.execute("INSERT INTO zz_t VALUES (1, 'a', 10)")
        wcon.execute('CREATE TABLE "My Table" (id INT)')
        wcon.execute('INSERT INTO "My Table" VALUES (7)')
        wcon.execute(f"COPY zz_t TO '{parquet_file}' (FORMAT PARQUET)")
        wcon.close()

        rcon = duckdb.connect(str(db_file), read_only=True)
        try:
            bridge = DuckDbBridge(rcon)
            bridge.read_only = True
            autoinstall_row = rcon.execute(
                "SELECT current_setting('autoinstall_known_extensions')"
            ).fetchone()
            assert autoinstall_row is not None
            assert autoinstall_row[0] is False

            assert bridge.execute("SELECT * FROM zz_t") == [{"id": 1, "k": "a", "v": 10}]
            assert bridge.execute("FROM zz_t") == [{"id": 1, "k": "a", "v": 10}]
            assert bridge.execute("FROM main.zz_t") == [{"id": 1, "k": "a", "v": 10}]
            assert bridge.execute('FROM "My Table"') == [{"id": 7}]
            assert bridge.execute(f"FROM read_parquet('{parquet_file}')") == [
                {"id": 1, "k": "a", "v": 10}
            ]
            assert bridge.execute(f"FROM read_csv('{csv_file}', header := true)") == [
                {"id": 1, "k": "a", "v": 10}
            ]
            assert bridge.execute("FROM range(3)") == [{"range": 0}, {"range": 1}, {"range": 2}]
            assert len(bridge.execute("PIVOT zz_t ON k USING sum(v)")) == 1
            assert len(bridge.execute("UNPIVOT zz_t ON id, v")) == 2
            assert len(bridge.execute("DESCRIBE zz_t")) >= 1

            for blocked in (
                "ATTACH ':memory:' AS zz_mem",
                "COPY zz_t TO 'zz_out.csv'",
                "EXPORT DATABASE 'zz_dir'",
                "INSTALL httpfs",
                "INSERT OR REPLACE INTO zz_t VALUES (1, 'b', 20)",
                "FROM query('SELECT 1')",
                "FROM query('DROP TABLE zz_t')",
                "FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE zz_t')",
                "FROM main.U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE zz_t')",
                "FROM U&\"qu!0065ry_table\" UESCAPE '!' ('zz_t')",
                "EXPLAIN FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE zz_t')",
                'FROM "checkpoint"()',
                "FROM `checkpoint`()",
                "FROM checkpoint()",
                "FROM force_checkpoint()",
                "FROM truncate_duckdb_logs()",
                "FROM enable_logging('QueryLog')",
                "FROM disable_logging()",
                "FROM create_external_resource('x')",
                "FROM json_execute_serialized_sql('{\"statements\":[]}')",
                "PIVOT zz_t ON k USING json_execute_serialized_sql('{}')",
                "FROM \"read_parquet\"('x')",
                "FROM main.read_parquet('x')",
                'FROM U&"zz_t"',
                "FROM zz_t UESCAPE '!'",
            ):
                for fn in (
                    lambda s=blocked: bridge.execute(s),
                    lambda s=blocked: bridge.stream(s),
                    lambda s=blocked: bridge.execute_to_arrow(s),
                    lambda s=blocked: bridge.execute_to_polars(s),
                ):
                    with pytest.raises(ReadOnlyViolation):
                        fn()
                tx = bridge.begin_transaction()
                try:
                    with pytest.raises(ReadOnlyViolation):
                        tx.stream(blocked)
                finally:
                    tx.rollback()

            class _FakeDuckNoLoad:
                def execute(self, stmt: str, params: Any = None) -> Any:
                    if stmt.strip().upper().startswith("LOAD"):
                        raise RuntimeError("not installed")
                    if "duckdb_extensions()" in stmt:
                        return type("_Res", (), {"fetchone": staticmethod(lambda: (False,))})()
                    return type("_Res", (), {"fetchone": staticmethod(lambda: None)})()

            fake_bridge = DuckDbBridge(_FakeDuckNoLoad(), install_duckpgq=True)
            fake_bridge.read_only = True
            with pytest.raises(ReadOnlyViolation):
                fake_bridge.ensure_duckpgq()

            async def _async_duck() -> None:
                abridge = AsyncDuckDbBridge(rcon)
                abridge.read_only = True
                rows = await abridge.execute("FROM zz_t")
                assert rows == [{"id": 1, "k": "a", "v": 10}]
                with pytest.raises(ReadOnlyViolation):
                    await abridge.execute("INSERT OR REPLACE INTO zz_t VALUES (2, 'b', 30)")

            asyncio.run(_async_duck())
        finally:
            rcon.close()
