"""In-memory mock bridge implementations."""

from __future__ import annotations

import time
from collections.abc import Sequence
from typing import Any

import polars as pl

from voyager_ogm.bridges._transaction import (
    _AsyncWrappedTransactionBase,
    _SyncBridgeTransactionMixin,
)
from voyager_ogm.bridges.base import (
    BridgeResult,
    BufferedBridgeStream,
    BulkExecutionResult,
    ServerInfo,
    SyncBridgeStreamAsAsync,
    _infer_record_columns,
    validate_graph_name,
)
from voyager_ogm.codecs import records_to_arrow, records_to_polars
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import unwrap_spatial_param


class MockTransaction(_SyncBridgeTransactionMixin):
    """In-memory stand-in for a database transaction on MockBridge."""

    def __init__(self, bridge: MockBridge) -> None:
        """Initializes the mock transaction.

        Args:
            bridge: Parent MockBridge that records executed statements.
        """
        super().__init__(supports_savepoints=True)
        self._bridge = bridge

    def _engine_name(self) -> str:
        """Returns the mock engine identifier for error contexts."""
        return "mock"

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> BufferedBridgeStream:
        """Slices the next canned mock result into ``fetch_size``-row batches.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per yielded batch.

        Returns:
            A buffered stream over the mock rows.
        """
        self._ensure_executable()
        records = self._run_sync_op(lambda: self._bridge.execute(statement, parameters))
        stream = BufferedBridgeStream.from_records(
            records,
            fetch_size,
            close_callback=self._clear_open_stream,
            gc_callback=self._clear_open_stream,
        )
        self._track_open_stream(stream)
        return stream

    def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Executes a statement through the mock bridge."""
        self._ensure_executable()
        return self._run_sync_op(lambda: self._bridge.execute(statement, parameters))

    def execute_to_arrow(self, statement: str, parameters: dict[str, Any] | None = None) -> Any:
        """Executes a statement through the mock bridge and returns an Arrow Table."""
        self._ensure_executable()
        return self._run_sync_op(lambda: self._bridge.execute_to_arrow(statement, parameters))

    def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> pl.DataFrame:
        """Executes a statement through the mock bridge and returns a DataFrame."""
        self._ensure_executable()
        return self._run_sync_op(lambda: self._bridge.execute_to_polars(statement, parameters))

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk plan through the mock bridge."""
        self._ensure_executable(action="execute bulk plan")
        return self._run_sync_op(lambda: self._bridge.execute_bulk(plan_or_statement, batches))

    def commit(self) -> None:
        """Marks the mock transaction committed."""
        self._run_sync_commit(lambda: None)

    def rollback(self) -> None:
        """Marks the mock transaction rolled back."""
        self._run_sync_rollback(lambda: None)

    def savepoint(self, name: str) -> None:
        """Creates an in-memory savepoint and records the query log length."""
        name = self._prepare_savepoint(name)
        self._record_savepoint(name, len(self._bridge.executed_queries))

    def rollback_to_savepoint(self, name: str) -> None:
        """Rolls the mock query log back to a savepoint."""
        name = self._prepare_rollback_to_savepoint(name)
        marker = self._pop_savepoint_rollback(name)
        del self._bridge.executed_queries[marker:]
        self._mark_active()

    def release_savepoint(self, name: str) -> None:
        """Releases an in-memory savepoint."""
        name = self._prepare_release_savepoint(name)
        self._pop_savepoint_release(name)


class MockBridge:
    """In-memory Mock Bridge for zero-network testing and query inspection.

    Note:
        This bridge simulates results in-memory and has no out-of-band query
        cancellation hook; ``Session.cancel()`` emits a warning unless an
        open stream is cancelled. Pagination parameter validation stays in
        ``Session``, which scans the statement with the session dialect before
        dispatch; the mock does not re-scan it with a dialect of its own.
    """

    def __init__(self, graph_name: str | None = None) -> None:
        if graph_name is not None:
            validate_graph_name(graph_name)
        self.graph_name = graph_name
        self.executed_queries: list[tuple[str, dict[str, Any]]] = []
        self._canned_results: list[
            tuple[list[dict[str, Any]] | pl.DataFrame, tuple[str, ...] | None]
        ] = []

    def queue_result(
        self,
        result: list[dict[str, Any]] | pl.DataFrame,
        columns: Sequence[str] | None = None,
    ) -> None:
        """Queues a canned result to be returned by future execute() calls.

        Args:
            result: Result records or DataFrame to return.
            columns: Optional explicit column names (useful when queueing an empty list).
        """
        resolved_cols: tuple[str, ...] | None
        if columns is not None:
            resolved_cols = tuple(str(c) for c in columns)
        elif isinstance(result, pl.DataFrame):
            resolved_cols = tuple(str(c) for c in result.columns)
        else:
            existing_cols = getattr(result, "columns", None)
            if existing_cols is not None:
                resolved_cols = tuple(str(c) for c in existing_cols)
            else:
                resolved_cols = _infer_record_columns(result) or None
        self._canned_results.append((result, resolved_cols))

    def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Records the query and returns the next canned result or empty list.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            List of record dictionaries.
        """
        params = unwrap_spatial_param(parameters or {})
        self.executed_queries.append((statement, params))
        if self._canned_results:
            res, cols = self._canned_results.pop(0)
            if isinstance(res, pl.DataFrame):
                return BridgeResult(
                    res.to_dicts(),
                    columns=cols if cols is not None else tuple(str(c) for c in res.columns),
                )
            return BridgeResult(res, columns=cols)
        return BridgeResult([], columns=())

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> BufferedBridgeStream:
        """Records the query and slices the next canned result into batches.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per yielded batch.

        Returns:
            A buffered stream over the canned result rows.
        """
        records = self.execute(statement, parameters)
        return BufferedBridgeStream.from_records(records, fetch_size)

    def execute_to_arrow(self, statement: str, parameters: dict[str, Any] | None = None) -> Any:
        """Records the query and returns the next canned result as an Apache Arrow Table."""
        params = unwrap_spatial_param(parameters or {})
        self.executed_queries.append((statement, params))
        if self._canned_results:
            res, cols = self._canned_results.pop(0)
            if isinstance(res, pl.DataFrame):
                return res.to_arrow()
            return records_to_arrow(BridgeResult(res, columns=cols))
        return records_to_arrow(BridgeResult([], columns=()))

    def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> pl.DataFrame:
        """Records the query and returns the next canned result as a Polars DataFrame.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            Polars DataFrame.
        """
        params = unwrap_spatial_param(parameters or {})
        self.executed_queries.append((statement, params))
        if self._canned_results:
            res, cols = self._canned_results.pop(0)
            if isinstance(res, pl.DataFrame):
                return res
            return records_to_polars(BridgeResult(res, columns=cols))
        return pl.DataFrame()

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk ingestion plan against the mock bridge.

        Args:
            plan_or_statement: BulkIngestionPlan or statement string.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult summary.
        """
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        if isinstance(plan_or_statement, str):
            statement = plan_or_statement
            batch_list = batches or []
            total_batches = len(batch_list)
            for b in batch_list:
                batch_data = b.get("batch", [])
                total_records += len(batch_data)
                self.executed_queries.append((statement, unwrap_spatial_param(b)))
        else:
            statement = plan_or_statement.statement
            for batch_item in plan_or_statement:
                total_batches += 1
                batch_data = batch_item.parameters.get("batch", [])
                total_records += len(batch_data)
                self.executed_queries.append(
                    (batch_item.statement, unwrap_spatial_param(batch_item.parameters))
                )

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def begin_transaction(self) -> MockTransaction:
        """Opens an in-memory mock transaction."""
        return MockTransaction(self)

    def ping(self) -> bool:
        """Pings the mock bridge."""
        return True

    def server_info(self) -> ServerInfo:
        """Returns mock engine metadata."""
        return ServerInfo(product="Mock", version=None, protocol_version=None, agent=None)

    def close(self) -> None:
        """Closes the bridge."""
        pass


class AsyncMockTransaction(_AsyncWrappedTransactionBase):
    """Asynchronous in-memory stand-in for a database transaction."""

    def __init__(self, transaction: MockTransaction) -> None:
        """Initializes the async wrapper around a sync mock transaction."""
        super().__init__(transaction)
        self._sync: MockTransaction = transaction

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> SyncBridgeStreamAsAsync:
        """Slices the next canned mock result into asynchronous batches."""
        return SyncBridgeStreamAsAsync(
            self._sync.stream(statement, parameters, fetch_size), offload=False
        )

    async def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Executes a statement through the mock bridge."""
        return self._sync.execute(statement, parameters)

    async def execute_to_arrow(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> Any:
        """Executes a statement and returns an Apache Arrow Table."""
        return self._sync.execute_to_arrow(statement, parameters)

    async def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> pl.DataFrame:
        """Executes a statement and returns a Polars DataFrame."""
        return self._sync.execute_to_polars(statement, parameters)

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk plan through the mock bridge."""
        return self._sync.execute_bulk(plan_or_statement, batches)

    async def commit(self) -> None:
        """Marks the mock transaction committed."""
        self._sync.commit()

    async def rollback(self) -> None:
        """Marks the mock transaction rolled back."""
        self._sync.rollback()

    async def savepoint(self, name: str) -> None:
        """Creates an in-memory savepoint."""
        self._sync.savepoint(name)

    async def rollback_to_savepoint(self, name: str) -> None:
        """Rolls the mock query log back to a savepoint."""
        self._sync.rollback_to_savepoint(name)

    async def release_savepoint(self, name: str) -> None:
        """Releases an in-memory savepoint."""
        self._sync.release_savepoint(name)


class AsyncMockBridge:
    """Asynchronous in-memory Mock Bridge for testing."""

    def __init__(self, sync_mock: MockBridge | None = None, graph_name: str | None = None) -> None:
        if graph_name is not None:
            validate_graph_name(graph_name)
        self.sync_mock = sync_mock or MockBridge(graph_name=graph_name)
        if graph_name is not None:
            self.sync_mock.graph_name = graph_name

    @property
    def graph_name(self) -> str | None:
        """Returns the configured Apache AGE graph name."""
        return self.sync_mock.graph_name

    @graph_name.setter
    def graph_name(self, value: str | None) -> None:
        if value is not None:
            validate_graph_name(value)
        self.sync_mock.graph_name = value

    @property
    def executed_queries(self) -> list[tuple[str, dict[str, Any]]]:
        """Returns history of executed queries."""
        return self.sync_mock.executed_queries

    def queue_result(
        self,
        result: list[dict[str, Any]] | pl.DataFrame,
        columns: Sequence[str] | None = None,
    ) -> None:
        """Queues canned result for future executions.

        Args:
            result: Result records or DataFrame.
            columns: Optional explicit column names (useful when queueing an empty list).
        """
        self.sync_mock.queue_result(result, columns=columns)

    async def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Asynchronously executes and records query.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            List of record dictionaries.
        """
        return self.sync_mock.execute(statement, parameters)

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> SyncBridgeStreamAsAsync:
        """Slices the next canned mock result into asynchronous batches.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per yielded batch.

        Returns:
            An async wrapper over the buffered mock stream.
        """
        return SyncBridgeStreamAsAsync(
            self.sync_mock.stream(statement, parameters, fetch_size), offload=False
        )

    async def execute_to_arrow(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> Any:
        """Asynchronously executes query returning an Apache Arrow Table."""
        return self.sync_mock.execute_to_arrow(statement, parameters)

    async def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> pl.DataFrame:
        """Asynchronously executes query returning Polars DataFrame.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            Polars DataFrame.
        """
        return self.sync_mock.execute_to_polars(statement, parameters)

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Asynchronously executes bulk ingestion plan.

        Args:
            plan_or_statement: BulkIngestionPlan or statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult.
        """
        return self.sync_mock.execute_bulk(plan_or_statement, batches)

    async def begin_transaction(self) -> AsyncMockTransaction:
        """Opens an in-memory mock transaction."""
        return AsyncMockTransaction(MockTransaction(self.sync_mock))

    async def ping(self) -> bool:
        """Pings the async mock bridge."""
        return True

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns mock engine metadata."""
        return ServerInfo(product="Mock", version=None, protocol_version=None, agent=None)

    async def close(self) -> None:
        """Closes bridge."""
        pass
