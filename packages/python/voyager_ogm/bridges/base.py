"""Shared bridge protocols, result containers, and validation helpers."""

from __future__ import annotations

import asyncio
import inspect
import logging
import math
import operator
from collections.abc import AsyncIterator, Callable, Coroutine, Iterator, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Protocol, runtime_checkable

import polars as pl

from voyager_ogm._voyager_rs import (
    NotificationPosition as NotificationPosition,
)
from voyager_ogm._voyager_rs import (
    QueryNotification as QueryNotification,
)
from voyager_ogm._voyager_rs import (
    ServerInfo as ServerInfo,
)
from voyager_ogm._voyager_rs import (
    find_pagination_parameters as find_pagination_parameters,
)
from voyager_ogm._voyager_rs import (
    mask_uri_password as mask_uri_password,
)
from voyager_ogm._voyager_rs import (
    validate_graph_name as _validate_graph_name_rs,
)
from voyager_ogm.errors import (
    VoyagerError,
    VoyagerInputValueError,
    emit_driver_option_ignored_warning,
)
from voyager_ogm.ingestion import BulkIngestionPlan


def validate_pagination_parameters(
    statement: str,
    parameters: Mapping[str, Any] | None,
    *,
    dialect: str = "sql_postgres",
) -> None:
    """Rejects negative or non-integer values bound to pagination parameters.

    Engines disagree on a bad ``SKIP``/``OFFSET``/``LIMIT`` binding: Neo4j and
    Memgraph raise, while Apache AGE, PostgreSQL and DuckDB silently truncate a
    fractional value. Validating before dispatch gives every dialect the same
    clear failure and keeps the error independent of the target database.

    The statement is scanned with the target dialect's lexical rules, so a
    keyword inside a string literal, quoted identifier, or comment is ignored.

    Args:
        statement: Compiled statement, before dialect-specific parameter rewriting.
        parameters: Bound parameter values.
        dialect: Target dialect used for lexical scanning. A supported Apache AGE
            ``cypher(...)`` body is scanned whatever the dialect name.

    Raises:
        ValueError: If a parameter bound to ``SKIP``, ``OFFSET`` or ``LIMIT`` is
            not a non-negative integer.
    """
    if not parameters:
        return
    # Most OLTP statements bind no pagination at all. A case-insensitive
    # substring check avoids the lexical scan on that hot path.
    upper = statement.upper()
    if "LIMIT" not in upper and "SKIP" not in upper and "OFFSET" not in upper:
        return
    for name in find_pagination_parameters(statement, dialect):
        if name not in parameters:
            continue
        value = parameters[name]
        try:
            # operator.index accepts every true integer type (int, NumPy and
            # Polars integers) and rejects floats, strings and Decimal.
            count = None if isinstance(value, bool) else operator.index(value)
        except TypeError:
            count = None
        if count is None or count < 0:
            raise ValueError(
                f"Pagination parameter '${name}' must be a non-negative integer, "
                f"got {type(value).__name__} {value!r}"
            )


@dataclass
class BulkExecutionResult:
    """Result summary of a bulk ingestion execution.

    Attributes:
        total_batches: Number of chunks dispatched to the database.
        total_records: Total count of records inserted or merged.
        duration_seconds: Total wall-clock execution time in seconds.
        statement: Parameterized query statement executed.
    """

    total_batches: int
    total_records: int
    duration_seconds: float
    statement: str
    simulated: bool = False


def validate_call_options(
    *,
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: Mapping[str, Any] | None = None,
    bookmarks: Sequence[str] | None = None,
) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
    """Normalizes and validates per-session or per-call execution options."""
    clean_db: str | None = None
    if database is not None:
        if not isinstance(database, str) or not database.strip():
            raise VoyagerInputValueError(
                "database must be a non-empty string or None",
                code="INVALID_INPUT",
                context={"field": "database", "value": database},
            )
        clean_db = database

    clean_timeout: float | None = None
    if timeout is not None:
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
            raise VoyagerInputValueError(
                "timeout must be a positive finite number of seconds or None",
                code="INVALID_INPUT",
                context={"field": "timeout", "value": timeout},
            )
        timeout_f = float(timeout)
        if not math.isfinite(timeout_f) or timeout_f <= 0.0:
            raise VoyagerInputValueError(
                "timeout must be a positive finite number of seconds or None",
                code="INVALID_INPUT",
                context={"field": "timeout", "value": timeout},
            )
        clean_timeout = timeout_f

    clean_meta: dict[str, Any] | None = None
    if tx_metadata is not None:
        if not isinstance(tx_metadata, Mapping):
            raise VoyagerInputValueError(
                "tx_metadata must be a mapping with string keys or None",
                code="INVALID_INPUT",
                context={"field": "tx_metadata"},
            )
        clean_meta = {}
        for k, v in tx_metadata.items():
            if not isinstance(k, str):
                raise VoyagerInputValueError(
                    "tx_metadata keys must be strings",
                    code="INVALID_INPUT",
                    context={"field": "tx_metadata", "key": k},
                )
            clean_meta[k] = v

    clean_bookmarks: tuple[str, ...] | None = None
    if bookmarks is not None:
        if isinstance(bookmarks, (str, bytes, bytearray)):
            raise VoyagerInputValueError(
                "bookmarks must be a sequence of strings, not str/bytes",
                code="INVALID_INPUT",
                context={"field": "bookmarks"},
            )
        try:
            items = list(bookmarks)
        except TypeError as exc:
            raise VoyagerInputValueError(
                "bookmarks must be a sequence of strings or None",
                code="INVALID_INPUT",
                context={"field": "bookmarks"},
            ) from exc
        for bm in items:
            if not isinstance(bm, str):
                raise VoyagerInputValueError(
                    "each bookmark must be a string",
                    code="INVALID_INPUT",
                    context={"field": "bookmarks", "item": bm},
                )
        clean_bookmarks = tuple(items)

    return clean_db, clean_timeout, clean_meta, clean_bookmarks


def _unsupported_option_error(option: str, engine: str, detail: str) -> VoyagerError:
    """Builds a coded `UNSUPPORTED_OPTION` exception for an unsupported engine option."""
    return VoyagerError(
        f"[UNSUPPORTED_OPTION] Execution option '{option}' is not supported by '{engine}': {detail}",
        code="UNSUPPORTED_OPTION",
        context={"engine": engine, "option": option},
    )


def apply_bridge_options(
    engine: str,
    *,
    supported: frozenset[str],
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: Mapping[str, Any] | None = None,
    bookmarks: Sequence[str] | None = None,
    in_transaction: bool = False,
    fixed_database: str | None = None,
    allow_all_ignored: bool = False,
) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
    """Validates and filters call options for a driver bridge, raising or warning when unsupported."""
    db, to, meta, bms = validate_call_options(
        database=database,
        timeout=timeout,
        tx_metadata=tx_metadata,
        bookmarks=bookmarks,
    )

    if db is not None:
        if "database" in supported:
            if in_transaction:
                raise _unsupported_option_error(
                    "database",
                    engine,
                    "cannot override 'database' inside an active transaction",
                )
            if engine == "memgraph" and db != "memgraph":
                raise _unsupported_option_error(
                    "database",
                    engine,
                    f"Memgraph supports only the 'memgraph' database; got {db!r}",
                )
        elif allow_all_ignored:
            emit_driver_option_ignored_warning(
                "database", engine, reason="bridge does not route databases"
            )
            db = None
        elif fixed_database is not None:
            if db != fixed_database:
                raise _unsupported_option_error(
                    "database",
                    engine,
                    f"connected to {fixed_database!r}, cannot switch to {db!r}",
                )
            db = None
        else:
            raise _unsupported_option_error(
                "database", engine, f"{engine} does not support per-call 'database' routing"
            )

    if bms is not None:
        if "bookmarks" in supported:
            if in_transaction:
                raise _unsupported_option_error(
                    "bookmarks",
                    engine,
                    "pass bookmarks when beginning a transaction, not per-statement",
                )
        elif allow_all_ignored:
            emit_driver_option_ignored_warning(
                "bookmarks", engine, reason="bridge has no causal bookmarks"
            )
            bms = None
        else:
            raise _unsupported_option_error(
                "bookmarks", engine, f"{engine} does not support causal consistency bookmarks"
            )

    if meta is not None and len(meta) > 0:
        if "tx_metadata" in supported and not in_transaction:
            pass
        elif "tx_metadata" in supported and in_transaction:
            emit_driver_option_ignored_warning(
                "tx_metadata",
                engine,
                reason="ignored inside an active transaction; pass tx_metadata to transaction()",
            )
            meta = None
        else:
            emit_driver_option_ignored_warning(
                "tx_metadata",
                engine,
                reason=f"{engine} has no per-query transaction metadata support",
            )
            meta = None

    if to is not None and "timeout" not in supported:
        emit_driver_option_ignored_warning(
            "timeout", engine, reason=f"{engine} bridge does not support per-query timeouts"
        )
        to = None

    return db, to, meta, bms


def call_with_supported_options(
    fn: Callable[..., Any],
    *args: Any,
    engine: str,
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: Mapping[str, Any] | None = None,
    bookmarks: Sequence[str] | None = None,
    in_transaction: bool = False,
) -> Any:
    """Calls a bridge method, forwarding option kwargs when supported or handling leftovers."""
    options: dict[str, Any] = {
        "database": database,
        "timeout": timeout,
        "tx_metadata": tx_metadata,
        "bookmarks": bookmarks,
    }
    present = {k: v for k, v in options.items() if v is not None}
    if not present:
        return fn(*args)

    params: Mapping[str, inspect.Parameter] = {}
    try:
        sig = inspect.signature(fn)
        params = sig.parameters
        accepts_kwargs = any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values())
    except (TypeError, ValueError):
        accepts_kwargs = False

    if accepts_kwargs:
        return fn(*args, **present)

    forward: dict[str, Any] = {}
    leftover: dict[str, Any] = {}
    for k, v in present.items():
        if k in params and params[k].kind in (
            inspect.Parameter.KEYWORD_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        ):
            forward[k] = v
        else:
            leftover[k] = v

    if leftover:
        apply_bridge_options(
            engine,
            supported=frozenset(),
            database=leftover.get("database"),
            timeout=leftover.get("timeout"),
            tx_metadata=leftover.get("tx_metadata"),
            bookmarks=leftover.get("bookmarks"),
            in_transaction=in_transaction,
            allow_all_ignored=(engine == "mock"),
        )

    return fn(*args, **forward)


def _infer_record_columns(records: Sequence[Any]) -> tuple[str, ...]:
    """Extracts ordered column names from the first mapping record, if present."""
    if records and isinstance(records[0], Mapping):
        return tuple(str(key) for key in records[0].keys())
    return ()


@dataclass(frozen=True)
class QuerySummary:
    """Execution summary metrics and server notifications for a query.

    Attributes:
        nodes_created: Number of graph nodes created by the query.
        nodes_deleted: Number of graph nodes deleted by the query.
        relationships_created: Number of graph relationships created by the query.
        relationships_deleted: Number of graph relationships deleted by the query.
        properties_set: Number of properties set or updated.
        labels_added: Number of node labels added.
        labels_removed: Number of node labels removed.
        indexes_added: Number of schema indexes created.
        constraints_added: Number of schema constraints created.
        execution_time_ms: Server-side execution duration in milliseconds.
        notifications: Non-fatal server notifications, GQL statuses, or PostgreSQL notices.
    """

    nodes_created: int = 0
    nodes_deleted: int = 0
    relationships_created: int = 0
    relationships_deleted: int = 0
    properties_set: int = 0
    labels_added: int = 0
    labels_removed: int = 0
    indexes_added: int = 0
    constraints_added: int = 0
    execution_time_ms: int = 0
    notifications: tuple[QueryNotification, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        """Returns a plain dictionary representation of this query summary."""
        return {
            "nodes_created": self.nodes_created,
            "nodes_deleted": self.nodes_deleted,
            "relationships_created": self.relationships_created,
            "relationships_deleted": self.relationships_deleted,
            "properties_set": self.properties_set,
            "labels_added": self.labels_added,
            "labels_removed": self.labels_removed,
            "indexes_added": self.indexes_added,
            "constraints_added": self.constraints_added,
            "execution_time_ms": self.execution_time_ms,
            "notifications": [n.to_dict() for n in self.notifications],
        }


class BridgeResult(list[dict[str, Any]]):
    """List of record dictionaries carrying driver-reported projection column names.

    Subclasses ``list[dict[str, Any]]`` so bridges preserve their existing list
    return contract while forwarding column metadata on zero-row results.
    """

    def __init__(
        self,
        records: Sequence[dict[str, Any]] = (),
        columns: Sequence[str] | None = None,
        column_hints: Sequence[Any] | None = None,
        summary: QuerySummary | None = None,
    ) -> None:
        super().__init__(records)
        if columns is not None:
            self._columns: tuple[str, ...] = tuple(str(col) for col in columns)
        else:
            self._columns = _infer_record_columns(records)
        self._column_hints: tuple[Any, ...] = (
            tuple(column_hints) if column_hints is not None else ()
        )
        self._summary: QuerySummary | None = summary

    @property
    def columns(self) -> tuple[str, ...]:
        """Ordered projection column names from the driver metadata."""
        return self._columns

    @property
    def column_hints(self) -> tuple[Any, ...]:
        """Optional per-column Arrow schema hints from the driver metadata."""
        return self._column_hints

    @property
    def summary(self) -> QuerySummary | None:
        """Optional execution summary and notifications from the driver."""
        return self._summary


class BridgeStreamChunk:
    """One bounded batch of bridge rows, with lazy dictionary or Arrow output.

    DuckDB streams keep the raw Arrow record batch so ``to_dicts()`` reuses the
    driver's Arrow-to-Python decoding, while ``to_record_batch()`` returns the
    canonical Voyager Arrow batch. Buffered and driver-cursor bridges store row
    dictionaries directly.
    """

    def __init__(
        self,
        records: Sequence[dict[str, Any]] | None = None,
        *,
        columns: Sequence[str] = (),
        column_hints: Sequence[Any] | None = None,
        arrow_batch: Any = None,
        decode_records: Callable[[], Sequence[dict[str, Any]]] | None = None,
    ) -> None:
        """Initializes a stream chunk.

        Args:
            records: Row dictionaries, when already decoded.
            columns: Projected column names.
            column_hints: Optional per-column Arrow schema hints.
            arrow_batch: Canonical Arrow record batch, when the chunk is Arrow-backed.
            decode_records: Lazy dictionary decoder for Arrow-backed chunks.
        """
        self._records = list(records) if records is not None else None
        self._columns = tuple(str(column) for column in columns)
        self._column_hints = tuple(column_hints) if column_hints is not None else ()
        self._arrow_batch = arrow_batch
        self._decode_records = decode_records

    @property
    def columns(self) -> list[str]:
        """Projected column names."""
        return list(self._columns)

    @property
    def column_hints(self) -> tuple[Any, ...]:
        """Optional per-column Arrow schema hints."""
        return self._column_hints

    @property
    def num_rows(self) -> int:
        """Number of rows in this chunk."""
        if self._records is not None:
            return len(self._records)
        if self._arrow_batch is not None:
            return int(self._arrow_batch.num_rows)
        return 0

    def to_dicts(self) -> list[dict[str, Any]]:
        """Returns this chunk as row dictionaries."""
        if self._records is None:
            if self._decode_records is not None:
                self._records = list(self._decode_records())
            elif self._arrow_batch is not None:
                import pyarrow as pa

                self._records = pa.Table.from_batches([self._arrow_batch]).to_pylist()
            else:
                self._records = []
        return self._records

    def to_record_batch(self) -> Any:
        """Returns this chunk as a single canonical ``pyarrow.RecordBatch``."""
        if self._arrow_batch is not None:
            return self._arrow_batch
        from voyager_ogm._arrow_builder import records_to_record_batch

        records = self.to_dicts()
        return records_to_record_batch(
            records,
            columns=self._columns,
            column_hints=self._column_hints,
        )


class BridgeStream:
    """Synchronous pull-based bridge stream base class.

    Subclasses pull rows from a driver cursor; ``close()`` runs the owner's
    cleanup callback (closing a driver session or named cursor). ``__del__``
    only clears local state and calls an optional garbage-collection callback:
    it never performs network or blocking I/O.
    """

    def __init__(
        self,
        *,
        columns: Sequence[str],
        column_hints: Sequence[Any] | None = None,
        is_server_streaming: bool,
        close_callback: Callable[[], Any] | None = None,
        gc_callback: Callable[[], Any] | None = None,
    ) -> None:
        """Initializes the stream base.

        Args:
            columns: Projected column names.
            column_hints: Optional per-column Arrow schema hints.
            is_server_streaming: Whether the driver pulls rows from a server cursor.
            close_callback: Cleanup run on exhaustion or explicit close.
            gc_callback: Non-blocking local cleanup run when the stream is dropped.
        """
        self._columns = tuple(str(column) for column in columns)
        self._column_hints = tuple(column_hints) if column_hints is not None else ()
        self._is_server_streaming = bool(is_server_streaming)
        self._close_callback = close_callback
        self._gc_callback = gc_callback
        self._closed = False
        self._summary: QuerySummary | None = None

    @property
    def summary(self) -> QuerySummary | None:
        """Execution summary and notifications once collected, or ``None``."""
        return self._summary

    def _set_summary(self, summary: QuerySummary | None) -> None:
        """Attaches or updates the stream's execution summary."""
        self._summary = summary

    @property
    def columns(self) -> list[str]:
        """Projected column names."""
        return list(self._columns)

    @property
    def column_hints(self) -> tuple[Any, ...]:
        """Optional per-column Arrow schema hints."""
        return self._column_hints

    @property
    def is_server_streaming(self) -> bool:
        """Whether the driver pulls rows incrementally from a server cursor."""
        return self._is_server_streaming

    @property
    def is_closed(self) -> bool:
        """Whether the stream is exhausted or explicitly closed."""
        return self._closed

    def next_batch(self) -> BridgeStreamChunk | None:
        """Pulls the next chunk, or returns ``None`` once exhausted."""
        raise NotImplementedError

    def close(self) -> None:
        """Closes the stream and runs the owner's cleanup callback. Idempotent."""
        if self._closed:
            return
        self._closed = True
        callback = self._close_callback
        self._close_callback = None
        if callback is not None:
            callback()

    def __del__(self) -> None:
        """Clears local state when a stream is dropped without being closed."""
        if getattr(self, "_closed", True):
            return
        self._closed = True
        self._close_callback = None
        callback = getattr(self, "_gc_callback", None)
        self._gc_callback = None
        if callback is not None:
            try:
                callback()
            except Exception:
                pass


class BufferedBridgeStream(BridgeStream):
    """Client-side chunk slicer over an already-materialized bridge result."""

    def __init__(
        self,
        records: Sequence[dict[str, Any]],
        columns: Sequence[str],
        fetch_size: int = 1_000,
        *,
        column_hints: Sequence[Any] | None = None,
        is_server_streaming: bool = False,
        close_callback: Callable[[], Any] | None = None,
        gc_callback: Callable[[], Any] | None = None,
        summary: QuerySummary | None = None,
    ) -> None:
        """Initializes a buffered stream over ``records``.

        Args:
            records: Materialized row dictionaries.
            columns: Projected column names.
            fetch_size: Maximum rows per yielded chunk.
            column_hints: Optional per-column Arrow schema hints.
            is_server_streaming: Always ``False`` for buffered slicing.
            close_callback: Cleanup run on exhaustion or explicit close.
            gc_callback: Non-blocking local cleanup run when the stream is dropped.
            summary: Optional execution summary from the underlying result.
        """
        super().__init__(
            columns=columns,
            column_hints=column_hints,
            is_server_streaming=is_server_streaming,
            close_callback=close_callback,
            gc_callback=gc_callback,
        )
        self._records = list(records)
        self._fetch_size = max(1, int(fetch_size))
        self._offset = 0
        self._summary = summary

    @classmethod
    def from_records(
        cls,
        records: Sequence[dict[str, Any]],
        fetch_size: int = 1_000,
        *,
        is_server_streaming: bool = False,
        close_callback: Callable[[], Any] | None = None,
        gc_callback: Callable[[], Any] | None = None,
    ) -> BufferedBridgeStream:
        """Builds a buffered stream, reading column metadata from the result when present.

        Args:
            records: Materialized row dictionaries.
            fetch_size: Maximum rows per yielded chunk.
            is_server_streaming: Whether the source used a server cursor.
            close_callback: Cleanup run on exhaustion or explicit close.
            gc_callback: Non-blocking local cleanup run when the stream is dropped.

        Returns:
            A buffered stream over ``records``.
        """
        columns = getattr(records, "columns", None)
        if columns is None:
            columns = _infer_record_columns(records)
        column_hints = getattr(records, "column_hints", None)
        return cls(
            records,
            columns,
            fetch_size,
            column_hints=column_hints,
            is_server_streaming=is_server_streaming,
            close_callback=close_callback,
            gc_callback=gc_callback,
            summary=getattr(records, "summary", None),
        )

    def next_batch(self) -> BridgeStreamChunk | None:
        """Returns the next slice of at most ``fetch_size`` rows."""
        if self._closed:
            return None
        if self._offset >= len(self._records):
            self.close()
            return None
        end = min(len(self._records), self._offset + self._fetch_size)
        chunk = BridgeStreamChunk(
            self._records[self._offset : end],
            columns=self._columns,
            column_hints=self._column_hints,
        )
        self._offset = end
        return chunk


class GeneratorBridgeStream(BridgeStream):
    """Bridge stream backed by a generator of chunks (driver cursors, server streams)."""

    def __init__(
        self,
        chunks: Iterator[BridgeStreamChunk],
        *,
        columns: Sequence[str],
        column_hints: Sequence[Any] | None = None,
        is_server_streaming: bool,
        close_callback: Callable[[], Any] | None = None,
        gc_callback: Callable[[], Any] | None = None,
    ) -> None:
        """Initializes a generator-backed stream.

        Args:
            chunks: Iterator yielding decoded chunks.
            columns: Projected column names.
            column_hints: Optional per-column Arrow schema hints.
            is_server_streaming: Whether the driver pulls rows from a server cursor.
            close_callback: Cleanup run on exhaustion or explicit close.
            gc_callback: Non-blocking local cleanup run when the stream is dropped.
        """
        super().__init__(
            columns=columns,
            column_hints=column_hints,
            is_server_streaming=is_server_streaming,
            close_callback=close_callback,
            gc_callback=gc_callback,
        )
        self._chunks = chunks

    def next_batch(self) -> BridgeStreamChunk | None:
        """Pulls the next chunk from the underlying generator."""
        if self._closed:
            return None
        try:
            return next(self._chunks)
        except StopIteration:
            self.close()
            return None


class AsyncBridgeStream:
    """Asynchronous pull-based bridge stream backed by an async generator."""

    def __init__(
        self,
        chunks: AsyncIterator[BridgeStreamChunk],
        *,
        columns: Sequence[str],
        column_hints: Sequence[Any] | None = None,
        is_server_streaming: bool,
        close_callback: Callable[[], Any] | None = None,
        gc_callback: Callable[[], Any] | None = None,
    ) -> None:
        """Initializes an async generator-backed stream.

        Args:
            chunks: Async iterator yielding decoded chunks.
            columns: Projected column names.
            column_hints: Optional per-column Arrow schema hints.
            is_server_streaming: Whether the driver pulls rows from a server cursor.
            close_callback: Cleanup run on exhaustion or explicit close.
            gc_callback: Non-blocking local cleanup run when the stream is dropped.
        """
        self._columns = tuple(str(column) for column in columns)
        self._column_hints = tuple(column_hints) if column_hints is not None else ()
        self._is_server_streaming = bool(is_server_streaming)
        self._chunks = chunks
        self._close_callback = close_callback
        self._gc_callback = gc_callback
        self._closed = False
        self._summary: QuerySummary | None = None

    @property
    def summary(self) -> QuerySummary | None:
        """Execution summary and notifications once collected, or ``None``."""
        return self._summary

    def _set_summary(self, summary: QuerySummary | None) -> None:
        """Attaches or updates the stream's execution summary."""
        self._summary = summary

    @property
    def columns(self) -> list[str]:
        """Projected column names."""
        return list(self._columns)

    @property
    def column_hints(self) -> tuple[Any, ...]:
        """Optional per-column Arrow schema hints."""
        return self._column_hints

    @property
    def is_server_streaming(self) -> bool:
        """Whether the driver pulls rows incrementally from a server cursor."""
        return self._is_server_streaming

    @property
    def is_closed(self) -> bool:
        """Whether the stream is exhausted or explicitly closed."""
        return self._closed

    async def next_batch(self) -> BridgeStreamChunk | None:
        """Pulls the next chunk from the async generator."""
        if self._closed:
            return None
        try:
            return await self._chunks.__anext__()
        except StopAsyncIteration:
            await self.close()
            return None

    async def close(self) -> None:
        """Closes the stream and runs the owner's cleanup callback. Idempotent."""
        if self._closed:
            return
        self._closed = True
        callback = self._close_callback
        self._close_callback = None
        if callback is not None:
            result = callback()
            if inspect.isawaitable(result):
                await result

    def __del__(self) -> None:
        """Clears local state when a stream is dropped without being closed."""
        if getattr(self, "_closed", True):
            return
        self._closed = True
        self._close_callback = None
        callback = getattr(self, "_gc_callback", None)
        self._gc_callback = None
        if callback is not None:
            try:
                callback()
            except Exception:
                pass


class SyncBridgeStreamAsAsync:
    """Adapts a synchronous bridge stream to the async stream protocol.

    ``offload=True`` runs every pull and close on a worker thread, matching how
    the existing async PostgreSQL and DuckDB bridges execute statements.
    """

    def __init__(self, stream: BridgeStream, *, offload: bool = True) -> None:
        """Wraps ``stream``.

        Args:
            stream: Synchronous bridge stream.
            offload: Run pulls and close in ``asyncio.to_thread``.
        """
        self._stream = stream
        self._offload = offload

    @property
    def columns(self) -> list[str]:
        """Projected column names."""
        return self._stream.columns

    @property
    def column_hints(self) -> tuple[Any, ...]:
        """Optional per-column Arrow schema hints."""
        return getattr(self._stream, "column_hints", ())

    @property
    def is_server_streaming(self) -> bool:
        """Whether the wrapped driver pulls rows incrementally from the server."""
        return self._stream.is_server_streaming

    @property
    def is_closed(self) -> bool:
        """Whether the wrapped stream is exhausted or explicitly closed."""
        return self._stream.is_closed

    @property
    def summary(self) -> Any:
        """Execution summary and notifications exposed by the wrapped stream, if any."""
        return getattr(self._stream, "summary", None)

    async def next_batch(self) -> BridgeStreamChunk | None:
        """Pulls the next chunk, optionally on a worker thread."""
        if self._offload:
            return await asyncio.to_thread(self._stream.next_batch)
        return self._stream.next_batch()

    async def close(self) -> None:
        """Closes the wrapped stream, optionally on a worker thread."""
        if self._offload:
            await asyncio.to_thread(self._stream.close)
            return
        self._stream.close()


@runtime_checkable
class DatabaseBridge(Protocol):
    """Synchronous Database Bridge Protocol."""

    def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Executes a compiled statement and returns records as a list of dicts.

        Args:
            statement: Query statement string.
            parameters: Query parameters dictionary.

        Returns:
            List of result records.
        """
        ...

    def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> pl.DataFrame:
        """Executes a compiled statement and returns records as a Polars DataFrame.

        Args:
            statement: Query statement string.
            parameters: Query parameters dictionary.

        Returns:
            Polars DataFrame containing result records.
        """
        ...

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk ingestion plan across batches.

        Args:
            plan_or_statement: BulkIngestionPlan instance or query statement.
            batches: Batch parameter dictionaries if statement is raw string.

        Returns:
            BulkExecutionResult metrics.
        """
        ...

    def close(self) -> None:
        """Closes the underlying driver connection."""
        ...


@runtime_checkable
class AsyncDatabaseBridge(Protocol):
    """Asynchronous Database Bridge Protocol."""

    async def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        """Executes a compiled statement and returns records as a list of dicts.

        Args:
            statement: Query statement string.
            parameters: Query parameters dictionary.

        Returns:
            List of result records.
        """
        ...

    def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> Coroutine[Any, Any, pl.DataFrame]:
        """Executes a compiled statement and returns records as a Polars DataFrame.

        Args:
            statement: Query statement string.
            parameters: Query parameters dictionary.

        Returns:
            Polars DataFrame containing result records.
        """
        ...

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk ingestion plan across batches asynchronously.

        Args:
            plan_or_statement: BulkIngestionPlan instance or query statement.
            batches: Batch parameter dictionaries if statement is raw string.

        Returns:
            BulkExecutionResult metrics.
        """
        ...

    async def close(self) -> None:
        """Closes the underlying driver connection."""
        ...


_BRIDGE_PROTOCOL_STUBS: tuple[object, ...] = tuple(
    fn
    for fn in (
        getattr(DatabaseBridge, "execute_to_polars", None),
        getattr(DatabaseBridge, "execute_to_arrow", None),
        getattr(AsyncDatabaseBridge, "execute_to_polars", None),
        getattr(AsyncDatabaseBridge, "execute_to_arrow", None),
    )
    if fn is not None
)


def resolve_own_bridge_method(bridge: object, method_name: str) -> Callable[..., object] | None:
    """Returns ``bridge.<method_name>`` only when callable and not a Protocol stub."""
    method = getattr(bridge, method_name, None)
    if not callable(method):
        return None
    underlying = getattr(method, "__func__", method)
    if any(underlying is stub for stub in _BRIDGE_PROTOCOL_STUBS):
        return None
    return method


def _validate_savepoint_name(name: str) -> str:
    """Validates an unquoted savepoint identifier before interpolating SQL.

    Args:
        name: Caller-supplied savepoint name.

    Returns:
        The validated savepoint name.

    Raises:
        ValueError: If the name is not a safe SQL identifier.
    """
    if not isinstance(name, str) or not name:
        raise ValueError("Savepoint name must be a non-empty string")
    if not (name[0].isalpha() or name[0] == "_"):
        raise ValueError(f"Invalid savepoint name {name!r}")
    if not all(ch.isalnum() or ch == "_" for ch in name):
        raise ValueError(f"Invalid savepoint name {name!r}")
    return name


_notification_logger = logging.getLogger("voyager_ogm.notifications")


def _log_query_notifications(summary: Any) -> None:
    """Routes server query notifications and PostgreSQL notices through Python logging.

    Uses ``voyager_ogm.notifications`` rather than ``warnings.warn`` so routine
    server-side ``INFORMATION`` / ``NOTICE`` messages do not trigger
    ``VoyagerDriverWarning`` or fail ``-W error`` callers while remaining
    observable via standard Python logging and ``ExecutionResult.summary.notifications``.
    """
    notifications = getattr(summary, "notifications", None)
    if not notifications:
        return
    for notif in notifications:
        sev = str(getattr(notif, "severity", "") or "").upper()
        code = getattr(notif, "code", "") or ""
        title = getattr(notif, "title", "") or ""
        desc = getattr(notif, "description", "") or ""
        msg = f"[{code}] {title}: {desc}" if title and desc else f"[{code}] {desc or title}"
        if sev == "WARNING":
            _notification_logger.warning("%s", msg)
        elif sev in ("DEBUG", "LOG"):
            _notification_logger.debug("%s", msg)
        else:
            _notification_logger.info("%s", msg)


_VoyagerInputValueError = VoyagerInputValueError


def validate_graph_name(graph_name: str, dialect: str | None = None) -> str:
    """Validates a graph name for the selected dialect.

    Graph names are interpolated into SQL, Cypher wrappers or text commands, so
    the whole string must match the dialect rule (no trailing newline). The
    default rule, shared by PostgreSQL SQL/PGQ and DuckPGQ, is
    ``[A-Za-z_][A-Za-z0-9_]{0,62}``. ``age`` accepts 3-63 ASCII characters
    matching ``[A-Za-z_][A-Za-z0-9_.-]{2,62}`` and ending with a letter, digit,
    or underscore (so neither a dot nor a hyphen), and
    ``falkordb`` accepts the text-command form
    ``[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}``. Session graph keys sent as RESP
    arguments, including FalkorDB migration lock setup, are not validated by
    this helper.

    Args:
        graph_name: The graph name to validate.
        dialect: Optional target dialect name. ``None`` uses the default plain
            SQL/PGQ and DuckPGQ rule.

    Returns:
        The validated graph name, unchanged.

    Raises:
        VoyagerInputValueError: If graph_name is not a string, the dialect is
            not a string, or graph_name is not a valid identifier for the
            selected dialect.
    """
    if not isinstance(graph_name, str):
        raise VoyagerInputValueError(
            f"Invalid graph name: expected a string, got {type(graph_name).__name__}",
            code="INVALID_INPUT",
        )
    if dialect is not None and not isinstance(dialect, str):
        raise VoyagerInputValueError(
            f"Invalid graph dialect: expected a string, got {type(dialect).__name__}",
            code="INVALID_INPUT",
        )
    try:
        return _validate_graph_name_rs(graph_name, dialect)
    except ValueError as exc:
        raise VoyagerInputValueError(
            str(exc),
            code="INVALID_INPUT",
        ) from exc
