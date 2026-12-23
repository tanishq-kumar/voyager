"""Unit tests for columnar execution fallbacks and hook counts on custom bridges."""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import Sequence
from dataclasses import dataclass
from typing import cast

import polars as pl
import pyarrow as pa
import pytest
from voyager_ogm import AsyncSession, Field, Mapped, Node, Query, Session, VoyagerError
from voyager_ogm.bridges import (
    AsyncDatabaseBridge,
    AsyncDuckDbBridge,
    DatabaseBridge,
    MockBridge,
)
from voyager_ogm.bridges.base import BridgeResult, resolve_own_bridge_method
from voyager_ogm.bridges.mock import AsyncMockBridge
from voyager_ogm.query import CompiledQuery, _set_query_hidden_columns
from voyager_ogm.session import ExecutionResult
from voyager_ogm.types import Json, Point


class _CustomSyncTx:
    """Minimal custom transaction implementing only execute/commit/rollback."""

    def __init__(self, rows: list[dict[str, object]] | BridgeResult) -> None:
        self._rows = rows
        self.calls: list[str] = []
        self.state = "ACTIVE"
        self.is_active = True

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult | None:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    def commit(self) -> None:
        self.state = "COMMITTED"
        self.is_active = False

    def rollback(self) -> None:
        self.state = "ROLLED_BACK"
        self.is_active = False


class _CustomProtoSyncBridge(DatabaseBridge):
    """Subclass of DatabaseBridge without execute_to_arrow or execute_to_polars."""

    dialect = "cypher"

    def __init__(
        self,
        rows: list[dict[str, object]] | BridgeResult | None = None,
    ) -> None:
        self._rows: list[dict[str, object]] | BridgeResult = (
            [{"n": 1, "s": "a"}] if rows is None else rows
        )
        self.calls: list[str] = []
        self.last_tx: _CustomSyncTx | None = None

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    def begin_transaction(self) -> _CustomSyncTx:
        self.last_tx = _CustomSyncTx(self._rows)
        return self.last_tx

    def execute_bulk(
        self,
        plan_or_statement: object,
        batches: Sequence[dict[str, object]] | None = None,
    ) -> object:
        del plan_or_statement, batches
        raise NotImplementedError

    def close(self) -> None:
        pass


class _CustomPlainSyncBridge:
    """Plain object without DatabaseBridge inheritance or columnar methods."""

    dialect = "cypher"

    def __init__(self, rows: list[dict[str, object]] | BridgeResult | None = None) -> None:
        self._rows: list[dict[str, object]] | BridgeResult = (
            [{"n": 1, "s": "a"}] if rows is None else rows
        )
        self.calls: list[str] = []

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    def close(self) -> None:
        pass


class _CustomArrowOnlySyncBridge(_CustomProtoSyncBridge):
    """Custom bridge overriding execute_to_arrow only (no execute_to_polars)."""

    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_calls: list[str] = []

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        return self._table


class _CustomOverriddenSyncBridge(_CustomProtoSyncBridge):
    """Custom bridge overriding both execute_to_arrow and execute_to_polars."""

    def __init__(self) -> None:
        super().__init__(rows=[{"n": 1}])
        self.arrow_calls = 0
        self.polars_calls = 0

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        return pa.table({"n": [42]})

    def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        return pl.DataFrame({"n": [42]})


class _CustomAsyncTx:
    """Minimal custom async transaction implementing only execute/commit/rollback."""

    def __init__(self, rows: list[dict[str, object]] | BridgeResult) -> None:
        self._rows = rows
        self.calls: list[str] = []
        self.state = "ACTIVE"
        self.is_active = True

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult | None:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    async def commit(self) -> None:
        self.state = "COMMITTED"
        self.is_active = False

    async def rollback(self) -> None:
        self.state = "ROLLED_BACK"
        self.is_active = False


class _CustomProtoAsyncBridge(AsyncDatabaseBridge):
    """Subclass of AsyncDatabaseBridge without execute_to_arrow or execute_to_polars."""

    dialect = "cypher"

    def __init__(
        self,
        rows: list[dict[str, object]] | BridgeResult | None = None,
    ) -> None:
        self._rows: list[dict[str, object]] | BridgeResult = (
            [{"n": 1, "s": "a"}] if rows is None else rows
        )
        self.calls: list[str] = []
        self.last_tx: _CustomAsyncTx | None = None

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    async def begin_transaction(self) -> _CustomAsyncTx:
        self.last_tx = _CustomAsyncTx(self._rows)
        return self.last_tx

    async def execute_bulk(
        self,
        plan_or_statement: object,
        batches: Sequence[dict[str, object]] | None = None,
    ) -> object:
        del plan_or_statement, batches
        raise NotImplementedError

    async def close(self) -> None:
        pass


class _CustomPlainAsyncBridge:
    """Plain async object without AsyncDatabaseBridge inheritance or columnar methods."""

    dialect = "cypher"

    def __init__(self, rows: list[dict[str, object]] | BridgeResult | None = None) -> None:
        self._rows: list[dict[str, object]] | BridgeResult = (
            [{"n": 1, "s": "a"}] if rows is None else rows
        )
        self.calls: list[str] = []

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        return self._rows if isinstance(self._rows, BridgeResult) else list(self._rows)

    async def close(self) -> None:
        pass


class _CustomArrowOnlyAsyncBridge(_CustomProtoAsyncBridge):
    """Custom async bridge overriding execute_to_arrow only (no execute_to_polars)."""

    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_calls: list[str] = []

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        return self._table


class _CustomOverriddenAsyncBridge(_CustomProtoAsyncBridge):
    """Custom async bridge overriding both execute_to_arrow and execute_to_polars."""

    def __init__(self) -> None:
        super().__init__(rows=[{"n": 1}])
        self.arrow_calls = 0
        self.polars_calls = 0

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        return pa.table({"n": [42]})

    async def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        return pl.DataFrame({"n": [42]})


def _record_sync_hooks(session: Session) -> list[tuple[str, str, tuple[str, ...], int]]:
    events: list[tuple[str, str, tuple[str, ...], int]] = []
    session.add_hook(
        before_execute=lambda stmt, params: events.append(("before", stmt, (), len(params))),
        after_execute=lambda stmt, res, ms: events.append(
            ("after", stmt, tuple(res.columns), len(res))
        ),
    )
    return events


def _record_async_hooks(session: AsyncSession) -> list[tuple[str, str, tuple[str, ...], int]]:
    events: list[tuple[str, str, tuple[str, ...], int]] = []

    async def before(stmt: str, params: dict[str, object]) -> None:
        events.append(("before", stmt, (), len(params)))

    async def after(stmt: str, res: ExecutionResult, ms: float) -> None:
        del ms
        events.append(("after", stmt, tuple(res.columns), len(res)))

    session.add_hook(before_execute=before, after_execute=after)
    return events


def test_custom_sync_proto_bridge_execute_arrow_polars_and_hooks() -> None:
    uid = uuid.uuid4()
    rows: list[dict[str, object]] = [
        {"n": 1, "s": "alice", "u": uid, "pt": Point(srid=4326, x=1.0, y=2.0), "j": Json({"k": 1})}
    ]
    bridge = _CustomProtoSyncBridge(rows)
    with Session(bridge=bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)

        res = session.execute("RETURN 1 AS n")
        assert isinstance(res, ExecutionResult)
        assert res.all() == rows

        tbl = session.execute_to_arrow("RETURN 1 AS n")
        assert isinstance(tbl, pa.Table)
        assert tbl.column_names == ["n", "s", "u", "pt", "j"]
        assert tbl.schema.field("u").type == pa.uuid()
        assert tbl.to_pylist()[0]["n"] == 1
        assert tbl.to_pylist()[0]["s"] == "alice"

        df = session.execute_to_polars("RETURN 1 AS n")
        assert isinstance(df, pl.DataFrame)
        assert df.columns == ["n", "s", "u", "pt", "j"]
        assert df["n"].to_list() == [1]
        assert df["s"].to_list() == ["alice"]

    assert len(bridge.calls) == 3
    assert [e[0] for e in events] == ["before", "after", "before", "after", "before", "after"]
    assert all(e[3] == 1 for e in events if e[0] == "after")
    assert events[3][2] == ("n", "s", "u", "pt", "j")
    assert events[5][2] == ("n", "s", "u", "pt", "j")


def test_custom_sync_plain_object_without_methods_falls_back_with_single_hooks() -> None:
    bridge = _CustomPlainSyncBridge([{"b": 2, "a": "x"}])
    session = Session(bridge=MockBridge(), dialect="cypher")
    session._bridge = bridge
    try:
        events = _record_sync_hooks(session)

        res = session.execute("RETURN 2 AS b, 'x' AS a")
        assert isinstance(res, ExecutionResult)
        assert res.all() == [{"b": 2, "a": "x"}]

        tbl = session.execute_to_arrow("RETURN 2 AS b, 'x' AS a")
        assert isinstance(tbl, pa.Table)
        assert tbl.column_names == ["b", "a"]
        assert tbl.to_pylist() == [{"b": 2, "a": "x"}]

        df = session.execute_to_polars("RETURN 2 AS b, 'x' AS a")
        assert isinstance(df, pl.DataFrame)
        assert df.columns == ["b", "a"]
        assert df.to_dicts() == [{"b": 2, "a": "x"}]
    finally:
        session.close()

    assert len(bridge.calls) == 3
    assert [e[0] for e in events] == ["before", "after", "before", "after", "before", "after"]


def test_custom_async_proto_and_plain_bridges_execute_arrow_polars_and_hooks() -> None:
    async def run() -> None:
        proto = _CustomProtoAsyncBridge([{"n": 7, "s": "ok"}])
        async with AsyncSession(bridge=proto, dialect="cypher") as session:
            events = _record_async_hooks(session)

            res = await session.execute("RETURN 7 AS n, 'ok' AS s")
            assert isinstance(res, ExecutionResult)
            assert res.all() == [{"n": 7, "s": "ok"}]

            tbl = await session.execute_to_arrow("RETURN 7 AS n, 'ok' AS s")
            assert isinstance(tbl, pa.Table)
            assert tbl.column_names == ["n", "s"]
            assert tbl.to_pylist() == [{"n": 7, "s": "ok"}]

            df = await session.execute_to_polars("RETURN 7 AS n, 'ok' AS s")
            assert isinstance(df, pl.DataFrame)
            assert df.columns == ["n", "s"]
            assert df.to_dicts() == [{"n": 7, "s": "ok"}]

            assert len(proto.calls) == 3
            assert [e[0] for e in events] == [
                "before",
                "after",
                "before",
                "after",
                "before",
                "after",
            ]

        plain = _CustomPlainAsyncBridge([{"n": 9, "s": "plain"}])
        session2 = AsyncSession(bridge=AsyncMockBridge(), dialect="cypher")
        session2._bridge = plain
        try:
            events2 = _record_async_hooks(session2)
            tbl2 = await session2.execute_to_arrow("RETURN 9 AS n, 'plain' AS s")
            df2 = await session2.execute_to_polars("RETURN 9 AS n, 'plain' AS s")
            assert isinstance(tbl2, pa.Table)
            assert isinstance(df2, pl.DataFrame)
            assert tbl2.to_pylist() == [{"n": 9, "s": "plain"}]
            assert df2.to_dicts() == [{"n": 9, "s": "plain"}]
            assert len(plain.calls) == 2
            assert [e[0] for e in events2] == ["before", "after", "before", "after"]
        finally:
            await session2.close()

    asyncio.run(run())


def test_custom_bridge_zero_rows_and_compiled_columns_sync_and_async() -> None:
    query = Query.match("p", labels=["Person"]).return_("p.name AS name", "p.age AS age")
    compiled = query.compile("cypher")

    sync_bridge = _CustomProtoSyncBridge(rows=[])
    with Session(bridge=sync_bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        tbl_q = session.execute_to_arrow(query)
        df_q = session.execute_to_polars(query)
        tbl_c = session.execute_to_arrow(compiled)
        df_c = session.execute_to_polars(compiled)
        tbl_raw = session.execute_to_arrow("RETURN 1 AS a WHERE false")
        df_raw = session.execute_to_polars("RETURN 1 AS a WHERE false")

        assert isinstance(tbl_q, pa.Table) and tbl_q.num_rows == 0
        assert tbl_q.column_names == ["name", "age"]
        assert isinstance(df_q, pl.DataFrame) and df_q.height == 0
        assert df_q.columns == ["name", "age"]
        assert df_q.dtypes == [pl.String, pl.String]

        assert tbl_c.column_names == ["name", "age"] and tbl_c.num_rows == 0
        assert df_c.columns == ["name", "age"] and df_c.height == 0

        assert (
            isinstance(tbl_raw, pa.Table) and tbl_raw.num_rows == 0 and tbl_raw.column_names == []
        )
        assert isinstance(df_raw, pl.DataFrame) and df_raw.height == 0 and df_raw.columns == []
        assert [e[0] for e in events] == ["before", "after"] * 6

    driver_meta_bridge = _CustomProtoSyncBridge(rows=BridgeResult([], columns=("col_b", "col_a")))
    with Session(bridge=driver_meta_bridge, dialect="cypher") as session:
        tbl_m = session.execute_to_arrow("RETURN 1")
        df_m = session.execute_to_polars("RETURN 1")
        assert tbl_m.column_names == ["col_b", "col_a"] and tbl_m.num_rows == 0
        assert df_m.columns == ["col_b", "col_a"] and df_m.height == 0

    async def run_async() -> None:
        async_bridge = _CustomProtoAsyncBridge(rows=[])
        async with AsyncSession(bridge=async_bridge, dialect="cypher") as session:
            events = _record_async_hooks(session)
            tbl_q = await session.execute_to_arrow(query)
            df_q = await session.execute_to_polars(query)
            assert tbl_q.column_names == ["name", "age"] and tbl_q.num_rows == 0
            assert df_q.columns == ["name", "age"] and df_q.height == 0
            assert [e[0] for e in events] == ["before", "after", "before", "after"]

    asyncio.run(run_async())


def test_custom_bridge_transactions_sync_and_async() -> None:
    query = Query.match("p", labels=["Person"]).return_("p.name AS name")

    sync_bridge = _CustomProtoSyncBridge(rows=[{"x": 10, "y": "hi"}])
    with Session(bridge=sync_bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        with session.transaction() as tx:
            assert tx.execute("RETURN 10 AS x").all() == [{"x": 10, "y": "hi"}]
            assert tx.execute_to_arrow("RETURN 10 AS x").to_pylist() == [{"x": 10, "y": "hi"}]
            assert tx.execute_to_polars("RETURN 10 AS x").to_dicts() == [{"x": 10, "y": "hi"}]
            assert session.execute_to_arrow("RETURN 10 AS x").to_pylist() == [{"x": 10, "y": "hi"}]
            assert session.execute_to_polars("RETURN 10 AS x").to_dicts() == [{"x": 10, "y": "hi"}]
        assert sync_bridge.last_tx is not None
        assert len(sync_bridge.last_tx.calls) == 5
        assert len(sync_bridge.calls) == 0
        assert [e[0] for e in events] == ["before", "after"] * 5

    empty_sync = _CustomProtoSyncBridge(rows=[])
    with Session(bridge=empty_sync, dialect="cypher") as session:
        with session.transaction() as tx:
            assert tx.execute_to_arrow(query).column_names == ["name"]
            assert tx.execute_to_polars(query).columns == ["name"]

    async def run_async() -> None:
        async_bridge = _CustomProtoAsyncBridge(rows=[{"x": 20, "y": "yo"}])
        async with AsyncSession(bridge=async_bridge, dialect="cypher") as session:
            events = _record_async_hooks(session)
            async with session.transaction() as tx:
                assert (await tx.execute("RETURN 20 AS x")).all() == [{"x": 20, "y": "yo"}]
                assert (await tx.execute_to_arrow("RETURN 20 AS x")).to_pylist() == [
                    {"x": 20, "y": "yo"}
                ]
                assert (await tx.execute_to_polars("RETURN 20 AS x")).to_dicts() == [
                    {"x": 20, "y": "yo"}
                ]
                assert (await session.execute_to_arrow("RETURN 20 AS x")).to_pylist() == [
                    {"x": 20, "y": "yo"}
                ]
                assert (await session.execute_to_polars("RETURN 20 AS x")).to_dicts() == [
                    {"x": 20, "y": "yo"}
                ]
            assert async_bridge.last_tx is not None
            assert len(async_bridge.last_tx.calls) == 5
            assert len(async_bridge.calls) == 0
            assert [e[0] for e in events] == ["before", "after"] * 5

        empty_async = _CustomProtoAsyncBridge(rows=[])
        async with AsyncSession(bridge=empty_async, dialect="cypher") as session:
            async with session.transaction() as tx:
                assert (await tx.execute_to_arrow(query)).column_names == ["name"]
                assert (await tx.execute_to_polars(query)).columns == ["name"]

    asyncio.run(run_async())


def test_custom_bridge_arrow_only_and_overridden_methods_and_guards() -> None:
    arrow_tbl = pa.table({"k": [1, 2], "v": ["a", "b"]})
    arrow_only = _CustomArrowOnlySyncBridge(arrow_tbl)
    with Session(bridge=arrow_only, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        df = session.execute_to_polars("RETURN 1")
        assert isinstance(df, pl.DataFrame)
        assert df.to_dicts() == [{"k": 1, "v": "a"}, {"k": 2, "v": "b"}]
        assert len(arrow_only.arrow_calls) == 1
        assert len(arrow_only.calls) == 0
        assert [e[0] for e in events] == ["before", "after"]

    async def run_arrow_only_async() -> None:
        async_ao = _CustomArrowOnlyAsyncBridge(arrow_tbl)
        async with AsyncSession(bridge=async_ao, dialect="cypher") as session:
            events = _record_async_hooks(session)
            df = await session.execute_to_polars("RETURN 1")
            assert isinstance(df, pl.DataFrame)
            assert df.to_dicts() == [{"k": 1, "v": "a"}, {"k": 2, "v": "b"}]
            assert len(async_ao.arrow_calls) == 1
            assert len(async_ao.calls) == 0
            assert [e[0] for e in events] == ["before", "after"]

    asyncio.run(run_arrow_only_async())

    overridden = _CustomOverriddenSyncBridge()
    with Session(bridge=overridden, dialect="cypher") as session:
        assert session.execute_to_arrow("RETURN 1").to_pylist() == [{"n": 42}]
        assert session.execute_to_polars("RETURN 1").to_dicts() == [{"n": 42}]
        assert overridden.arrow_calls == 1
        assert overridden.polars_calls == 1
        assert len(overridden.calls) == 0

    async def run_overridden_async() -> None:
        overridden_a = _CustomOverriddenAsyncBridge()
        async with AsyncSession(bridge=overridden_a, dialect="cypher") as session:
            assert (await session.execute_to_arrow("RETURN 1")).to_pylist() == [{"n": 42}]
            assert (await session.execute_to_polars("RETURN 1")).to_dicts() == [{"n": 42}]
            assert overridden_a.arrow_calls == 1
            assert overridden_a.polars_calls == 1
            assert len(overridden_a.calls) == 0

    asyncio.run(run_overridden_async())

    # dry_run, before-hook veto, hidden columns, and duplicate-column rejection
    bridge = _CustomProtoSyncBridge([{"n": 1, "_hidden": 99}])
    with Session(bridge=bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        dry_res = session.execute("RETURN 1", dry_run=True)
        assert dry_res.dry_run is True
        assert dry_res.all() == []
        assert len(bridge.calls) == 0
        assert [e[0] for e in events] == ["before", "after"]

        q_hidden = Query.match("p", labels=["Person"]).return_("p.n AS n", "p.h AS _hidden")
        _set_query_hidden_columns(q_hidden, ("_hidden",))
        tbl_h = session.execute_to_arrow(q_hidden)
        df_h = session.execute_to_polars(q_hidden)
        assert tbl_h.column_names == ["n"]
        assert df_h.columns == ["n"]

    dup_bridge = _CustomProtoSyncBridge(rows=BridgeResult([], columns=("dup", "dup")))
    with Session(bridge=dup_bridge, dialect="cypher") as session:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute_to_polars("RETURN 1 AS dup, 2 AS dup")
        assert exc_info.value.code == "INVALID_INPUT"

    veto_bridge = _CustomProtoSyncBridge([{"n": 1}])
    with Session(bridge=veto_bridge, dialect="cypher") as session:
        after_calls = 0

        def veto(stmt: str, params: dict[str, object]) -> None:
            del stmt, params
            raise RuntimeError("vetoed")

        def after(stmt: str, res: ExecutionResult, ms: float) -> None:
            del stmt, res, ms
            nonlocal after_calls
            after_calls += 1

        session.add_hook(before_execute=veto, after_execute=after)
        with pytest.raises(RuntimeError, match="vetoed"):
            session.execute_to_arrow("RETURN 1")
        with pytest.raises(RuntimeError, match="vetoed"):
            session.execute_to_polars("RETURN 1")
        assert len(veto_bridge.calls) == 0
        assert after_calls == 0


def test_builtin_mock_and_duckdb_bridges_preserve_single_hook_and_query_counts() -> None:
    params = {"p": 1}
    mock = MockBridge()
    mock.queue_result([{"v": 1}])
    mock.queue_result([{"v": 1}])
    mock.queue_result([{"v": 1}])
    with Session(bridge=mock, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        details: list[tuple[dict[str, object], float, tuple[str, ...], int]] = []
        session.add_hook(
            after_execute=lambda _stmt, res, ms: details.append(
                (res.parameters, ms, res.columns, len(res))
            )
        )
        assert session.execute("RETURN $p AS v", params).all() == [{"v": 1}]
        assert session.execute_to_arrow("RETURN $p AS v", params).to_pylist() == [{"v": 1}]
        assert session.execute_to_polars("RETURN $p AS v", params).to_dicts() == [{"v": 1}]
        assert len(mock.executed_queries) == 3
        assert [e[0] for e in events] == ["before", "after"] * 3
        assert len(details) == 3
        for prm, ms, cols, rows in details:
            assert prm == {"p": 1}
            assert isinstance(ms, float) and ms >= 0.0
            assert cols == ("v",)
            assert rows == 1

    with Session("duckdb://:memory:", dialect="duckpgq") as session:
        events = _record_sync_hooks(session)
        sql_details: list[tuple[dict[str, object], float, tuple[str, ...], int]] = []
        session.add_hook(
            after_execute=lambda _stmt, res, ms: sql_details.append(
                (res.parameters, ms, res.columns, len(res))
            )
        )
        stmt = "SELECT $p::BIGINT AS v"
        assert session.execute(stmt, params).all() == [{"v": 1}]
        assert session.execute_to_arrow(stmt, params).to_pylist() == [{"v": 1}]
        assert session.execute_to_polars(stmt, params).to_dicts() == [{"v": 1}]
        assert [e[0] for e in events] == ["before", "after"] * 3
        assert len(sql_details) == 3
        for prm, ms, cols, rows in sql_details:
            assert prm == {"p": 1}
            assert isinstance(ms, float) and ms >= 0.0
            assert cols == ("v",)
            assert rows == 1


@dataclass
class _UnhashableCallable:
    value: int

    def __call__(self, statement: str, parameters: dict[str, object] | None = None) -> pa.Table:
        del statement, parameters
        return pa.table({"a": [self.value]})


class _UnhashableCallableHolder:
    def __init__(self) -> None:
        self.execute_to_arrow = _UnhashableCallable(7)
        self.execute_to_polars = _UnhashableCallable(9)


class _UnhashableArrowSyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.unhashable_callable = _UnhashableCallable(7)
        self.__dict__["execute_to_arrow"] = self.unhashable_callable


def test_unhashable_columnar_callable_is_not_hashed_by_resolver() -> None:
    callable_table = _UnhashableCallable(7)
    with pytest.raises(TypeError):
        hash(callable_table)
    holder = _UnhashableCallableHolder()
    assert resolve_own_bridge_method(holder, "execute_to_arrow") is holder.execute_to_arrow
    assert resolve_own_bridge_method(holder, "execute_to_polars") is holder.execute_to_polars
    assert resolve_own_bridge_method(_CustomProtoSyncBridge(), "execute_to_polars") is None

    bridge = _UnhashableArrowSyncBridge()
    assert resolve_own_bridge_method(bridge, "execute_to_arrow") is bridge.unhashable_callable
    with Session(bridge=bridge, dialect="cypher") as session:
        assert session.execute_to_arrow("RETURN 1").to_pylist() == [{"a": 7}]
        assert session.execute_to_polars("RETURN 1").to_dicts() == [{"a": 7}]


class _RaisingSyncBridge(_CustomProtoSyncBridge):
    def __init__(self, error: Exception) -> None:
        super().__init__(rows=[])
        self.error = error

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        raise self.error


class _RaisingArrowSyncBridge(_RaisingSyncBridge):
    def __init__(self, error: Exception) -> None:
        super().__init__(error)
        self.arrow_calls: list[str] = []

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        raise self.error


class _RaisingAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self, error: Exception) -> None:
        super().__init__(rows=[])
        self.error = error

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        raise self.error


class _RaisingArrowAsyncBridge(_RaisingAsyncBridge):
    def __init__(self, error: Exception) -> None:
        super().__init__(error)
        self.arrow_calls: list[str] = []

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        raise self.error


def test_custom_bridge_error_path_hooks_sync() -> None:
    events: list[str] = []

    def before(_stmt: str, _params: dict[str, object]) -> None:
        events.append("before")

    def after(_stmt: str, _res: ExecutionResult, _ms: float) -> None:
        events.append("after")

    errors: tuple[Exception, ...] = (
        RuntimeError("boom"),
        VoyagerError("coded failure", code="SYNTAX_ERROR"),
    )
    for error in errors:
        for use_arrow_bridge in (False, True):
            bridge: _RaisingSyncBridge
            if use_arrow_bridge:
                bridge = _RaisingArrowSyncBridge(error)
            else:
                bridge = _RaisingSyncBridge(error)
            with Session(bridge=bridge, dialect="cypher") as session:
                session.add_hook(before_execute=before, after_execute=after)
                methods = (session.execute_to_arrow, session.execute_to_polars)
                for method in methods:
                    events.clear()
                    calls_before = len(bridge.calls)
                    arrow_before = (
                        len(bridge.arrow_calls)
                        if isinstance(bridge, _RaisingArrowSyncBridge)
                        else 0
                    )
                    with pytest.raises(type(error)) as exc_info:
                        method("RETURN 1")
                    assert exc_info.value is error
                    assert type(exc_info.value) is type(error)
                    assert str(exc_info.value) == str(error)
                    if isinstance(error, VoyagerError):
                        assert isinstance(exc_info.value, VoyagerError)
                        assert exc_info.value.code == error.code
                    assert events == ["before"]
                    if isinstance(bridge, _RaisingArrowSyncBridge):
                        assert len(bridge.arrow_calls) == arrow_before + 1
                        assert len(bridge.calls) == calls_before
                    else:
                        assert len(bridge.calls) == calls_before + 1


def test_custom_bridge_error_path_hooks_async() -> None:
    async def run() -> None:
        events: list[str] = []

        async def before(_stmt: str, _params: dict[str, object]) -> None:
            events.append("before")

        async def after(_stmt: str, _res: ExecutionResult, _ms: float) -> None:
            events.append("after")

        errors: tuple[Exception, ...] = (
            RuntimeError("boom"),
            VoyagerError("coded failure", code="SYNTAX_ERROR"),
        )
        for error in errors:
            for use_arrow_bridge in (False, True):
                bridge: _RaisingAsyncBridge
                if use_arrow_bridge:
                    bridge = _RaisingArrowAsyncBridge(error)
                else:
                    bridge = _RaisingAsyncBridge(error)
                async with AsyncSession(bridge=bridge, dialect="cypher") as session:
                    session.add_hook(before_execute=before, after_execute=after)
                    for method in (session.execute_to_arrow, session.execute_to_polars):
                        events.clear()
                        calls_before = len(bridge.calls)
                        arrow_before = (
                            len(bridge.arrow_calls)
                            if isinstance(bridge, _RaisingArrowAsyncBridge)
                            else 0
                        )
                        with pytest.raises(type(error)) as exc_info:
                            await method("RETURN 1")
                        assert exc_info.value is error
                        assert type(exc_info.value) is type(error)
                        assert str(exc_info.value) == str(error)
                        if isinstance(error, VoyagerError):
                            assert isinstance(exc_info.value, VoyagerError)
                            assert exc_info.value.code == error.code
                        assert events == ["before"]
                        if isinstance(bridge, _RaisingArrowAsyncBridge):
                            assert len(bridge.arrow_calls) == arrow_before + 1
                            assert len(bridge.calls) == calls_before
                        else:
                            assert len(bridge.calls) == calls_before + 1

    asyncio.run(run())


class _ArrowOnlySyncTx(_CustomSyncTx):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_calls: list[str] = []

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        return self._table


class _ArrowOnlyTxSyncBridge(_CustomProtoSyncBridge):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_tx: _ArrowOnlySyncTx | None = None

    def begin_transaction(self) -> _ArrowOnlySyncTx:
        tx = _ArrowOnlySyncTx(self._table)
        self.last_tx = tx
        self.arrow_tx = tx
        return tx


class _ArrowOnlyAsyncTx(_CustomAsyncTx):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_calls: list[str] = []

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        return self._table


class _ArrowOnlyTxAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table
        self.arrow_tx: _ArrowOnlyAsyncTx | None = None

    async def begin_transaction(self) -> _ArrowOnlyAsyncTx:
        tx = _ArrowOnlyAsyncTx(self._table)
        self.last_tx = tx
        self.arrow_tx = tx
        return tx


def test_arrow_only_custom_bridge_inside_transactions_sync_and_async() -> None:
    table = pa.table({"k": [1, 2], "v": ["a", "b"]})
    sync_bridge = _ArrowOnlyTxSyncBridge(table)
    with Session(bridge=sync_bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        with session.transaction() as tx:
            assert tx.execute_to_polars("RETURN 1").to_dicts() == [
                {"k": 1, "v": "a"},
                {"k": 2, "v": "b"},
            ]
            assert tx.execute_to_arrow("RETURN 1").to_pylist() == [
                {"k": 1, "v": "a"},
                {"k": 2, "v": "b"},
            ]
        assert sync_bridge.arrow_tx is not None
        assert len(sync_bridge.arrow_tx.arrow_calls) == 2
        assert sync_bridge.arrow_tx.calls == []
        assert [e[0] for e in events] == ["before", "after"] * 2

    async def run_async() -> None:
        async_bridge = _ArrowOnlyTxAsyncBridge(table)
        async with AsyncSession(bridge=async_bridge, dialect="cypher") as session:
            events = _record_async_hooks(session)
            async with session.transaction() as tx:
                assert (await tx.execute_to_polars("RETURN 1")).to_dicts() == [
                    {"k": 1, "v": "a"},
                    {"k": 2, "v": "b"},
                ]
                assert (await tx.execute_to_arrow("RETURN 1")).to_pylist() == [
                    {"k": 1, "v": "a"},
                    {"k": 2, "v": "b"},
                ]
            assert async_bridge.arrow_tx is not None
            assert len(async_bridge.arrow_tx.arrow_calls) == 2
            assert async_bridge.arrow_tx.calls == []
            assert [e[0] for e in events] == ["before", "after"] * 2

    asyncio.run(run_async())


class _ExplicitNoneSyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.polars_calls = 0
        self.arrow_calls = 0

    def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        return cast(pl.DataFrame, None)

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        return cast(pa.Table, None)


class _NIESyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.polars_calls = 0
        self.arrow_calls = 0

    def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        raise NotImplementedError("polars disabled")

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        raise NotImplementedError("arrow disabled")


class _AttrNoneSyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[{"a": 1}])
        self.__dict__.update(execute_to_polars=None, execute_to_arrow=None)


class _ExplicitNoneAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.polars_calls = 0
        self.arrow_calls = 0

    async def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        return cast(pl.DataFrame, None)

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        return cast(pa.Table, None)


class _NIEAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.polars_calls = 0
        self.arrow_calls = 0

    async def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        raise NotImplementedError("polars disabled")

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        raise NotImplementedError("arrow disabled")


class _AttrNoneAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[{"a": 1}])
        self.__dict__.update(execute_to_polars=None, execute_to_arrow=None)


def test_explicit_columnar_overrides_and_none_attributes_sync() -> None:
    none_bridge = _ExplicitNoneSyncBridge()
    with Session(bridge=none_bridge, dialect="cypher") as session:
        assert session.execute_to_polars("RETURN 1") is None
        assert session.execute_to_arrow("RETURN 1") is None
        assert none_bridge.polars_calls == 1
        assert none_bridge.arrow_calls == 1
        assert none_bridge.calls == []

    nie_bridge = _NIESyncBridge()
    with Session(bridge=nie_bridge, dialect="cypher") as session:
        with pytest.raises(NotImplementedError, match="polars disabled") as polars_exc:
            session.execute_to_polars("RETURN 1")
        with pytest.raises(NotImplementedError, match="arrow disabled") as arrow_exc:
            session.execute_to_arrow("RETURN 1")
        assert type(polars_exc.value) is NotImplementedError
        assert type(arrow_exc.value) is NotImplementedError
        assert str(polars_exc.value) == "polars disabled"
        assert str(arrow_exc.value) == "arrow disabled"
        assert nie_bridge.polars_calls == 1
        assert nie_bridge.arrow_calls == 1
        assert nie_bridge.calls == []

    attr_none = _AttrNoneSyncBridge()
    with Session(bridge=attr_none, dialect="cypher") as session:
        assert resolve_own_bridge_method(attr_none, "execute_to_polars") is None
        assert resolve_own_bridge_method(attr_none, "execute_to_arrow") is None
        assert session.execute_to_polars("RETURN 1 AS a").to_dicts() == [{"a": 1}]
        assert session.execute_to_arrow("RETURN 1 AS a").to_pylist() == [{"a": 1}]
        assert len(attr_none.calls) == 2


def test_explicit_columnar_overrides_and_none_attributes_async() -> None:
    async def run() -> None:
        none_bridge = _ExplicitNoneAsyncBridge()
        async with AsyncSession(bridge=none_bridge, dialect="cypher") as session:
            assert await session.execute_to_polars("RETURN 1") is None
            assert await session.execute_to_arrow("RETURN 1") is None
            assert none_bridge.polars_calls == 1
            assert none_bridge.arrow_calls == 1
            assert none_bridge.calls == []

        nie_bridge = _NIEAsyncBridge()
        async with AsyncSession(bridge=nie_bridge, dialect="cypher") as session:
            with pytest.raises(NotImplementedError, match="polars disabled") as polars_exc:
                await session.execute_to_polars("RETURN 1")
            with pytest.raises(NotImplementedError, match="arrow disabled") as arrow_exc:
                await session.execute_to_arrow("RETURN 1")
            assert type(polars_exc.value) is NotImplementedError
            assert type(arrow_exc.value) is NotImplementedError
            assert str(polars_exc.value) == "polars disabled"
            assert str(arrow_exc.value) == "arrow disabled"
            assert nie_bridge.polars_calls == 1
            assert nie_bridge.arrow_calls == 1
            assert nie_bridge.calls == []

        attr_none = _AttrNoneAsyncBridge()
        async with AsyncSession(bridge=attr_none, dialect="cypher") as session:
            assert resolve_own_bridge_method(attr_none, "execute_to_polars") is None
            assert resolve_own_bridge_method(attr_none, "execute_to_arrow") is None
            assert (await session.execute_to_polars("RETURN 1 AS a")).to_dicts() == [{"a": 1}]
            assert (await session.execute_to_arrow("RETURN 1 AS a")).to_pylist() == [{"a": 1}]
            assert len(attr_none.calls) == 2

    asyncio.run(run())


class _DuplicateArrowSyncBridge(_CustomProtoSyncBridge):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        return self._table


class _DuplicateArrowAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self, table: pa.Table) -> None:
        super().__init__(rows=[])
        self._table = table

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        return self._table


def test_duplicate_arrow_columns_and_empty_bridge_result_columns_sync() -> None:
    duplicate = pa.Table.from_arrays([pa.array([1]), pa.array([2])], names=["dup", "dup"])
    dup_bridge = _DuplicateArrowSyncBridge(duplicate)
    with Session(bridge=dup_bridge, dialect="cypher") as session:
        tbl = session.execute_to_arrow("RETURN 1 AS dup, 2 AS dup")
        assert tbl.column_names == ["dup", "dup"]
        with pytest.raises(VoyagerError) as exc_info:
            session.execute_to_polars("RETURN 1 AS dup, 2 AS dup")
        assert exc_info.value.code == "INVALID_INPUT"

    empty = _CustomProtoSyncBridge(rows=BridgeResult([], columns=()))
    query = Query.match("p", labels=["Person"]).return_("p.name AS name", "p.age AS age")
    compiled = query.compile("cypher")
    with Session(bridge=empty, dialect="cypher") as session:
        for source in (query, compiled):
            tbl = session.execute_to_arrow(source)
            df = session.execute_to_polars(source)
            assert tbl.column_names == ["name", "age"]
            assert tbl.num_rows == 0
            assert df.columns == ["name", "age"]
            assert df.height == 0


def test_duplicate_arrow_columns_and_empty_bridge_result_columns_async() -> None:
    async def run() -> None:
        duplicate = pa.Table.from_arrays([pa.array([1]), pa.array([2])], names=["dup", "dup"])
        dup_bridge = _DuplicateArrowAsyncBridge(duplicate)
        async with AsyncSession(bridge=dup_bridge, dialect="cypher") as session:
            tbl = await session.execute_to_arrow("RETURN 1 AS dup, 2 AS dup")
            assert tbl.column_names == ["dup", "dup"]
            with pytest.raises(VoyagerError) as exc_info:
                await session.execute_to_polars("RETURN 1 AS dup, 2 AS dup")
            assert exc_info.value.code == "INVALID_INPUT"

        empty = _CustomProtoAsyncBridge(rows=BridgeResult([], columns=()))
        query = Query.match("p", labels=["Person"]).return_("p.name AS name", "p.age AS age")
        compiled = query.compile("cypher")
        async with AsyncSession(bridge=empty, dialect="cypher") as session:
            for source in (query, compiled):
                tbl = await session.execute_to_arrow(source)
                df = await session.execute_to_polars(source)
                assert tbl.column_names == ["name", "age"]
                assert tbl.num_rows == 0
                assert df.columns == ["name", "age"]
                assert df.height == 0

    asyncio.run(run())


def test_async_builtin_mock_and_duckdb_bridges_preserve_hook_and_query_parity() -> None:
    async def run() -> None:
        params = {"p": 1}
        stmt = "RETURN $p AS v"
        mock = AsyncMockBridge()
        for _ in range(3):
            mock.queue_result([{"v": 1}])
        async with AsyncSession(bridge=mock, dialect="cypher") as session:
            events: list[str] = []
            details: list[tuple[dict[str, object], float, tuple[str, ...], int]] = []

            async def before(_stmt: str, _params: dict[str, object]) -> None:
                events.append("before")

            async def after(_stmt: str, res: ExecutionResult, ms: float) -> None:
                events.append("after")
                details.append((res.parameters, ms, res.columns, len(res)))

            session.add_hook(before_execute=before, after_execute=after)
            assert (await session.execute(stmt, params)).all() == [{"v": 1}]
            assert len(mock.executed_queries) == 1
            assert (await session.execute_to_arrow(stmt, params)).to_pylist() == [{"v": 1}]
            assert len(mock.executed_queries) == 2
            assert (await session.execute_to_polars(stmt, params)).to_dicts() == [{"v": 1}]
            assert len(mock.executed_queries) == 3
            assert all(query == (stmt, params) for query in mock.executed_queries)
            assert events == ["before", "after"] * 3
            assert len(details) == 3
            for prm, ms, cols, rows in details:
                assert prm == {"p": 1}
                assert isinstance(ms, float) and ms >= 0.0
                assert cols == ("v",)
                assert rows == 1

        duckdb = pytest.importorskip("duckdb")
        con = duckdb.connect(":memory:")
        sql_stmt = "SELECT $p::BIGINT AS v"
        async with AsyncSession(bridge=AsyncDuckDbBridge(con), dialect="duckpgq") as session:
            sql_events: list[str] = []
            sql_details: list[tuple[dict[str, object], float, tuple[str, ...], int]] = []

            async def before_sql(_stmt: str, _params: dict[str, object]) -> None:
                sql_events.append("before")

            async def after_sql(_stmt: str, res: ExecutionResult, ms: float) -> None:
                sql_events.append("after")
                sql_details.append((res.parameters, ms, res.columns, len(res)))

            session.add_hook(before_execute=before_sql, after_execute=after_sql)
            assert (await session.execute(sql_stmt, params)).all() == [{"v": 1}]
            assert (await session.execute_to_arrow(sql_stmt, params)).to_pylist() == [{"v": 1}]
            assert (await session.execute_to_polars(sql_stmt, params)).to_dicts() == [{"v": 1}]
            assert sql_events == ["before", "after"] * 3
            assert len(sql_details) == 3
            for prm, ms, cols, rows in sql_details:
                assert prm == {"p": 1}
                assert isinstance(ms, float) and ms >= 0.0
                assert cols == ("v",)
                assert rows == 1

    asyncio.run(run())


class _CustomModel(Node):
    __label__ = "Item"
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()


class _ModelSyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.statements: list[str] = []

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.statements.append(statement)
        record: dict[str, object] = {"id": "c1", "name": "Ada"}
        if "__voyager_eid" in statement:
            record["__voyager_eid"] = "c1"
            record["__voyager_labels"] = ["Item"]
        return [record]


class _ModelAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.statements: list[str] = []

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.statements.append(statement)
        record: dict[str, object] = {"id": "c2", "name": "Grace"}
        if "__voyager_eid" in statement:
            record["__voyager_eid"] = "c2"
            record["__voyager_labels"] = ["Item"]
        return [record]


def test_session_query_model_on_custom_bridge_sync() -> None:
    bridge = _ModelSyncBridge()
    with Session(bridge=bridge, dialect="cypher") as session:
        rows = session.query(_CustomModel).all()
        assert len(rows) == 1
        assert isinstance(rows[0], _CustomModel)
        assert rows[0].id == "c1"
        assert rows[0].name == "Ada"

        hidden_query = session.query(_CustomModel)._materialize_query(
            include_identity_metadata=True
        )
        tbl = session.execute_to_arrow(hidden_query)
        df = session.execute_to_polars(hidden_query)
        assert tbl.column_names == ["id", "name"]
        assert df.columns == ["id", "name"]
        assert tbl.to_pylist() == [{"id": "c1", "name": "Ada"}]
        assert df.to_dicts() == [{"id": "c1", "name": "Ada"}]
        assert session.query(_CustomModel).to_arrow().column_names == ["id", "name"]
        assert session.query(_CustomModel).to_polars().columns == ["id", "name"]
        assert any("__voyager_eid" in stmt for stmt in bridge.statements)


def test_session_query_model_on_custom_bridge_async() -> None:
    async def run() -> None:
        bridge = _ModelAsyncBridge()
        async with AsyncSession(bridge=bridge, dialect="cypher") as session:
            rows = await session.query(_CustomModel).all()
            assert len(rows) == 1
            assert isinstance(rows[0], _CustomModel)
            assert rows[0].id == "c2"
            assert rows[0].name == "Grace"

            hidden_query = session.query(_CustomModel)._materialize_query(
                include_identity_metadata=True
            )
            tbl = await session.execute_to_arrow(hidden_query)
            df = await session.execute_to_polars(hidden_query)
            assert tbl.column_names == ["id", "name"]
            assert df.columns == ["id", "name"]
            assert tbl.to_pylist() == [{"id": "c2", "name": "Grace"}]
            assert df.to_dicts() == [{"id": "c2", "name": "Grace"}]
            assert (await session.query(_CustomModel).to_arrow()).column_names == [
                "id",
                "name",
            ]
            assert (await session.query(_CustomModel).to_polars()).columns == [
                "id",
                "name",
            ]
            assert any("__voyager_eid" in stmt for stmt in bridge.statements)

    asyncio.run(run())


class _NoneResultSyncTx(_CustomSyncTx):
    def __init__(self) -> None:
        super().__init__(rows=[])

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> None:
        del parameters
        self.calls.append(statement)
        return None


class _NoneResultSyncBridge(_CustomProtoSyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.last_tx: _NoneResultSyncTx | None = None

    def begin_transaction(self) -> _NoneResultSyncTx:
        tx = _NoneResultSyncTx()
        self.last_tx = tx
        return tx


class _NoneResultAsyncTx(_CustomAsyncTx):
    def __init__(self) -> None:
        super().__init__(rows=[])

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> None:
        del parameters
        self.calls.append(statement)
        return None


class _NoneResultAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self) -> None:
        super().__init__(rows=[])
        self.last_tx: _NoneResultAsyncTx | None = None

    async def begin_transaction(self) -> _NoneResultAsyncTx:
        tx = _NoneResultAsyncTx()
        self.last_tx = tx
        return tx


def test_custom_transaction_execute_returning_none_sync_and_async() -> None:
    query = Query.match("p", labels=["Person"]).return_("p.name AS name", "p.age AS age")
    sources: tuple[tuple[Query | CompiledQuery | str, list[str]], ...] = (
        (query, ["name", "age"]),
        (query.compile("cypher"), ["name", "age"]),
        ("RETURN 1 AS a", []),
    )

    sync_bridge = _NoneResultSyncBridge()
    with Session(bridge=sync_bridge, dialect="cypher") as session:
        events = _record_sync_hooks(session)
        with session.transaction() as tx:
            for source, expected in sources:
                for table in (tx.execute_to_arrow(source), session.execute_to_arrow(source)):
                    assert isinstance(table, pa.Table)
                    assert table.num_rows == 0
                    assert table.column_names == expected
                for frame in (tx.execute_to_polars(source), session.execute_to_polars(source)):
                    assert isinstance(frame, pl.DataFrame)
                    assert frame.height == 0
                    assert frame.columns == expected
        assert sync_bridge.last_tx is not None
        assert len(sync_bridge.last_tx.calls) == len(sources) * 4
        assert [e[0] for e in events] == ["before", "after"] * (len(sources) * 4)

    async def run_async() -> None:
        async_bridge = _NoneResultAsyncBridge()
        async with AsyncSession(bridge=async_bridge, dialect="cypher") as session:
            events = _record_async_hooks(session)
            async with session.transaction() as tx:
                for source, expected in sources:
                    for table in (
                        await tx.execute_to_arrow(source),
                        await session.execute_to_arrow(source),
                    ):
                        assert isinstance(table, pa.Table)
                        assert table.num_rows == 0
                        assert table.column_names == expected
                    for frame in (
                        await tx.execute_to_polars(source),
                        await session.execute_to_polars(source),
                    ):
                        assert isinstance(frame, pl.DataFrame)
                        assert frame.height == 0
                        assert frame.columns == expected
            assert async_bridge.last_tx is not None
            assert len(async_bridge.last_tx.calls) == len(sources) * 4
            assert [e[0] for e in events] == ["before", "after"] * (len(sources) * 4)

    asyncio.run(run_async())


class _RaisingTxSync(_CustomSyncTx):
    def __init__(self, error: Exception) -> None:
        super().__init__(rows=[])
        self.error = error

    def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        raise self.error


class _RaisingArrowTxSync(_RaisingTxSync):
    def __init__(self, error: Exception) -> None:
        super().__init__(error)
        self.arrow_calls: list[str] = []

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        raise self.error


class _RaisingTxSyncBridge(_CustomProtoSyncBridge):
    def __init__(self, error: Exception, *, raise_from_arrow: bool = False) -> None:
        super().__init__(rows=[])
        self.error = error
        self.raise_from_arrow = raise_from_arrow
        self.last_tx: _RaisingTxSync | _RaisingArrowTxSync | None = None

    def begin_transaction(self) -> _RaisingTxSync | _RaisingArrowTxSync:
        tx: _RaisingTxSync | _RaisingArrowTxSync = (
            _RaisingArrowTxSync(self.error) if self.raise_from_arrow else _RaisingTxSync(self.error)
        )
        self.last_tx = tx
        return tx


class _RaisingTxAsync(_CustomAsyncTx):
    def __init__(self, error: Exception) -> None:
        super().__init__(rows=[])
        self.error = error

    async def execute(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> list[dict[str, object]] | BridgeResult:
        del parameters
        self.calls.append(statement)
        raise self.error


class _RaisingArrowTxAsync(_RaisingTxAsync):
    def __init__(self, error: Exception) -> None:
        super().__init__(error)
        self.arrow_calls: list[str] = []

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del parameters
        self.arrow_calls.append(statement)
        raise self.error


class _RaisingTxAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self, error: Exception, *, raise_from_arrow: bool = False) -> None:
        super().__init__(rows=[])
        self.error = error
        self.raise_from_arrow = raise_from_arrow
        self.last_tx: _RaisingTxAsync | _RaisingArrowTxAsync | None = None

    async def begin_transaction(self) -> _RaisingTxAsync | _RaisingArrowTxAsync:
        tx: _RaisingTxAsync | _RaisingArrowTxAsync = (
            _RaisingArrowTxAsync(self.error)
            if self.raise_from_arrow
            else _RaisingTxAsync(self.error)
        )
        self.last_tx = tx
        return tx


def test_custom_transaction_error_path_hooks_sync_and_async() -> None:
    errors: tuple[Exception, ...] = (
        RuntimeError("boom"),
        VoyagerError("coded failure", code="SYNTAX_ERROR"),
    )
    events: list[str] = []

    def before(_stmt: str, _params: dict[str, object]) -> None:
        events.append("before")

    def after(_stmt: str, _res: ExecutionResult, _ms: float) -> None:
        events.append("after")

    for error in errors:
        for raise_from_arrow in (False, True):
            bridge = _RaisingTxSyncBridge(error, raise_from_arrow=raise_from_arrow)
            with Session(bridge=bridge, dialect="cypher") as session:
                events.clear()
                session.add_hook(before_execute=before, after_execute=after)
                with session.transaction() as active:
                    methods = (
                        active.execute_to_arrow,
                        active.execute_to_polars,
                        session.execute_to_arrow,
                        session.execute_to_polars,
                    )
                    for method in methods:
                        events.clear()
                        tx = bridge.last_tx
                        assert tx is not None
                        calls_before = len(tx.calls)
                        arrow_before = (
                            len(tx.arrow_calls) if isinstance(tx, _RaisingArrowTxSync) else 0
                        )
                        with pytest.raises(type(error)) as exc_info:
                            method("RETURN 1")
                        assert exc_info.value is error
                        if isinstance(error, VoyagerError):
                            assert isinstance(exc_info.value, VoyagerError)
                            assert exc_info.value.code == error.code
                        assert events == ["before"]
                        if isinstance(tx, _RaisingArrowTxSync):
                            assert len(tx.arrow_calls) == arrow_before + 1
                            assert len(tx.calls) == calls_before
                        else:
                            assert len(tx.calls) == calls_before + 1

    async def run_async() -> None:
        async_events: list[str] = []

        async def before(_stmt: str, _params: dict[str, object]) -> None:
            async_events.append("before")

        async def after(_stmt: str, _res: ExecutionResult, _ms: float) -> None:
            async_events.append("after")

        for error in errors:
            for raise_from_arrow in (False, True):
                bridge = _RaisingTxAsyncBridge(error, raise_from_arrow=raise_from_arrow)
                async with AsyncSession(bridge=bridge, dialect="cypher") as session:
                    async_events.clear()
                    session.add_hook(before_execute=before, after_execute=after)
                    async with session.transaction() as active:
                        methods = (
                            active.execute_to_arrow,
                            active.execute_to_polars,
                            session.execute_to_arrow,
                            session.execute_to_polars,
                        )
                        for method in methods:
                            async_events.clear()
                            tx = bridge.last_tx
                            assert tx is not None
                            calls_before = len(tx.calls)
                            arrow_before = (
                                len(tx.arrow_calls) if isinstance(tx, _RaisingArrowTxAsync) else 0
                            )
                            with pytest.raises(type(error)) as exc_info:
                                await method("RETURN 1")
                            assert exc_info.value is error
                            if isinstance(error, VoyagerError):
                                assert isinstance(exc_info.value, VoyagerError)
                                assert exc_info.value.code == error.code
                            assert async_events == ["before"]
                            if isinstance(tx, _RaisingArrowTxAsync):
                                assert len(tx.arrow_calls) == arrow_before + 1
                                assert len(tx.calls) == calls_before
                            else:
                                assert len(tx.calls) == calls_before + 1

    asyncio.run(run_async())


class _ColumnarOverrideSyncTx(_CustomSyncTx):
    def __init__(self, mode: str) -> None:
        super().__init__(rows=[{"a": 1}] if mode == "attr_none" else [])
        self.mode = mode
        self.polars_calls = 0
        self.arrow_calls = 0
        if mode == "attr_none":
            self.__dict__.update(execute_to_polars=None, execute_to_arrow=None)

    def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        if self.mode == "nie":
            raise NotImplementedError("polars disabled")
        return cast(pl.DataFrame, None)

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        if self.mode == "nie":
            raise NotImplementedError("arrow disabled")
        return cast(pa.Table, None)


class _ColumnarOverrideSyncBridge(_CustomProtoSyncBridge):
    def __init__(self, mode: str) -> None:
        super().__init__(rows=[{"a": 1}] if mode == "attr_none" else [])
        self.mode = mode
        self.last_tx: _ColumnarOverrideSyncTx | None = None

    def begin_transaction(self) -> _ColumnarOverrideSyncTx:
        tx = _ColumnarOverrideSyncTx(self.mode)
        self.last_tx = tx
        return tx


class _ColumnarOverrideAsyncTx(_CustomAsyncTx):
    def __init__(self, mode: str) -> None:
        super().__init__(rows=[{"a": 1}] if mode == "attr_none" else [])
        self.mode = mode
        self.polars_calls = 0
        self.arrow_calls = 0
        if mode == "attr_none":
            self.__dict__.update(execute_to_polars=None, execute_to_arrow=None)

    async def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pl.DataFrame:
        del statement, parameters
        self.polars_calls += 1
        if self.mode == "nie":
            raise NotImplementedError("polars disabled")
        return cast(pl.DataFrame, None)

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
    ) -> pa.Table:
        del statement, parameters
        self.arrow_calls += 1
        if self.mode == "nie":
            raise NotImplementedError("arrow disabled")
        return cast(pa.Table, None)


class _ColumnarOverrideAsyncBridge(_CustomProtoAsyncBridge):
    def __init__(self, mode: str) -> None:
        super().__init__(rows=[{"a": 1}] if mode == "attr_none" else [])
        self.mode = mode
        self.last_tx: _ColumnarOverrideAsyncTx | None = None

    async def begin_transaction(self) -> _ColumnarOverrideAsyncTx:
        tx = _ColumnarOverrideAsyncTx(self.mode)
        self.last_tx = tx
        return tx


def test_custom_transaction_columnar_override_modes_sync_and_async() -> None:
    with Session(bridge=_ColumnarOverrideSyncBridge("none"), dialect="cypher") as session:
        with session.transaction() as tx:
            assert tx.execute_to_polars("RETURN 1") is None
            assert session.execute_to_polars("RETURN 1") is None
            assert tx.execute_to_arrow("RETURN 1") is None
            assert session.execute_to_arrow("RETURN 1") is None
        bridge = cast(_ColumnarOverrideSyncBridge, session._bridge)
        assert bridge.last_tx is not None
        assert bridge.last_tx.polars_calls == 2
        assert bridge.last_tx.arrow_calls == 2
        assert bridge.last_tx.calls == []

    with Session(bridge=_ColumnarOverrideSyncBridge("nie"), dialect="cypher") as session:
        with session.transaction() as tx:
            with pytest.raises(NotImplementedError, match="polars disabled"):
                tx.execute_to_polars("RETURN 1")
            with pytest.raises(NotImplementedError, match="polars disabled"):
                session.execute_to_polars("RETURN 1")
            with pytest.raises(NotImplementedError, match="arrow disabled"):
                tx.execute_to_arrow("RETURN 1")
            with pytest.raises(NotImplementedError, match="arrow disabled"):
                session.execute_to_arrow("RETURN 1")
        bridge = cast(_ColumnarOverrideSyncBridge, session._bridge)
        assert bridge.last_tx is not None
        assert bridge.last_tx.polars_calls == 2
        assert bridge.last_tx.arrow_calls == 2
        assert bridge.last_tx.calls == []

    with Session(bridge=_ColumnarOverrideSyncBridge("attr_none"), dialect="cypher") as session:
        with session.transaction() as tx:
            assert tx.execute_to_polars("RETURN 1 AS a").to_dicts() == [{"a": 1}]
            assert session.execute_to_polars("RETURN 1 AS a").to_dicts() == [{"a": 1}]
            assert tx.execute_to_arrow("RETURN 1 AS a").to_pylist() == [{"a": 1}]
            assert session.execute_to_arrow("RETURN 1 AS a").to_pylist() == [{"a": 1}]
        bridge = cast(_ColumnarOverrideSyncBridge, session._bridge)
        assert bridge.last_tx is not None
        assert bridge.last_tx.polars_calls == 0
        assert bridge.last_tx.arrow_calls == 0
        assert len(bridge.last_tx.calls) == 4

    async def run_async() -> None:
        async with AsyncSession(
            bridge=_ColumnarOverrideAsyncBridge("none"), dialect="cypher"
        ) as session:
            async with session.transaction() as tx:
                assert await tx.execute_to_polars("RETURN 1") is None
                assert await session.execute_to_polars("RETURN 1") is None
                assert await tx.execute_to_arrow("RETURN 1") is None
                assert await session.execute_to_arrow("RETURN 1") is None
            bridge = cast(_ColumnarOverrideAsyncBridge, session._bridge)
            assert bridge.last_tx is not None
            assert bridge.last_tx.polars_calls == 2
            assert bridge.last_tx.arrow_calls == 2
            assert bridge.last_tx.calls == []

        async with AsyncSession(
            bridge=_ColumnarOverrideAsyncBridge("nie"), dialect="cypher"
        ) as session:
            async with session.transaction() as tx:
                with pytest.raises(NotImplementedError, match="polars disabled"):
                    await tx.execute_to_polars("RETURN 1")
                with pytest.raises(NotImplementedError, match="polars disabled"):
                    await session.execute_to_polars("RETURN 1")
                with pytest.raises(NotImplementedError, match="arrow disabled"):
                    await tx.execute_to_arrow("RETURN 1")
                with pytest.raises(NotImplementedError, match="arrow disabled"):
                    await session.execute_to_arrow("RETURN 1")
            bridge = cast(_ColumnarOverrideAsyncBridge, session._bridge)
            assert bridge.last_tx is not None
            assert bridge.last_tx.polars_calls == 2
            assert bridge.last_tx.arrow_calls == 2
            assert bridge.last_tx.calls == []

        async with AsyncSession(
            bridge=_ColumnarOverrideAsyncBridge("attr_none"), dialect="cypher"
        ) as session:
            async with session.transaction() as tx:
                assert (await tx.execute_to_polars("RETURN 1 AS a")).to_dicts() == [{"a": 1}]
                assert (await session.execute_to_polars("RETURN 1 AS a")).to_dicts() == [{"a": 1}]
                assert (await tx.execute_to_arrow("RETURN 1 AS a")).to_pylist() == [{"a": 1}]
                assert (await session.execute_to_arrow("RETURN 1 AS a")).to_pylist() == [{"a": 1}]
            bridge = cast(_ColumnarOverrideAsyncBridge, session._bridge)
            assert bridge.last_tx is not None
            assert bridge.last_tx.polars_calls == 0
            assert bridge.last_tx.arrow_calls == 0
            assert len(bridge.last_tx.calls) == 4

    asyncio.run(run_async())


def test_async_builtin_execute_error_includes_statement() -> None:
    """Built-in async bridge errors include the failing statement like the sync path."""

    async def run() -> VoyagerError:
        session = AsyncSession("duckdb://:memory:")
        statement = "CREATE TABLE t AS SELECT $v AS x; SELECT * FROM t"
        try:
            with pytest.raises(VoyagerError) as exc_info:
                await session.execute(statement, {"v": 1})
            return exc_info.value
        finally:
            await session.close()

    err = asyncio.run(run())
    assert err.code == "DUCKDB_MULTISTATEMENT_PARAMS"
    assert err.statement == "CREATE TABLE t AS SELECT $v AS x; SELECT * FROM t"
