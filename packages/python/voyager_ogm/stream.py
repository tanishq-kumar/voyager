"""Pull-based result streams for constant-memory query execution.

``Session.stream()`` / ``AsyncSession.stream()`` / ``Transaction.stream()`` /
``AsyncTransaction.stream()`` return the :class:`ResultStream` and
:class:`AsyncResultStream` wrappers defined here. A stream owns the leased
database cursor (a pooled native connection, a named PostgreSQL portal, a
DuckDB Arrow record batch reader, or a buffered bridge slice) until it is
exhausted, closed, or garbage collected.

The wrappers are format-agnostic: every engine yields the same batch shapes.

* ``as_format="dicts"`` yields ``list[dict[str, Any]]`` batches.
* ``as_format="arrow"`` yields ``pyarrow.RecordBatch`` batches on every engine.
* ``as_format="polars"`` yields ``polars.DataFrame`` batches.

``iter_rows()`` flattens batches back into one dictionary per row, and
``to_arrow_reader()`` exposes one long-lived ``pyarrow.RecordBatchReader``.
Before locking the Arrow schema, the reader probes leading all-null batches
(up to 64 batches or 65,536 rows) to resolve their column types and reconciles
only safe widenings (for example ``float64`` accepting ``int64``); incompatible
drift raises ``SchemaDriftError`` instead of emitting corrupt Arrow. Plain
iteration yields batches, matching the existing ``ExecutionResult.iter_batches()``
contract.
"""

from __future__ import annotations

import inspect
import warnings
from collections.abc import AsyncIterator, Callable, Iterator, Sequence
from typing import Any, Literal

from voyager_ogm.bridges.base import (
    BufferedBridgeStream,
    _log_query_notifications,
    apply_bridge_options,
    call_with_supported_options,
)
from voyager_ogm.codecs import ensure_unique_columns
from voyager_ogm.errors import VoyagerError

__all__ = [
    "DEFAULT_STREAM_FETCH_SIZE",
    "AsyncResultStream",
    "ResultStream",
    "StreamFormat",
]

DEFAULT_STREAM_FETCH_SIZE = 4_000
"""Default number of rows requested per wire pull, portal execute, or Arrow batch."""

StreamFormat = Literal["dicts", "arrow", "polars"]
"""Supported per-batch output formats."""

_STREAM_FORMATS: dict[str, StreamFormat] = {
    "dicts": "dicts",
    "arrow": "arrow",
    "polars": "polars",
}


def _validate_stream_format(as_format: str) -> StreamFormat:
    """Validates a stream batch format and returns it typed."""
    try:
        return _STREAM_FORMATS[as_format]
    except KeyError:
        raise ValueError(
            f"Unsupported stream format: {as_format!r}. Supported formats: 'dicts', 'arrow', 'polars'"
        ) from None


def _is_native_sync_source(source: Any) -> bool:
    """Returns whether ``source`` is a PyO3 ``NativeResultStream``-like object."""
    return callable(getattr(source, "next_chunk_sync", None))


def _is_native_async_source(source: Any) -> bool:
    """Returns whether ``source`` is a PyO3 ``NativeResultStream``-like object."""
    return callable(getattr(source, "next_chunk", None))


def _chunk_to_dicts(chunk: Any) -> list[dict[str, Any]]:
    """Converts one raw chunk into row dictionaries."""
    ensure_unique_columns(getattr(chunk, "columns", ()))
    to_dicts = getattr(chunk, "to_dicts", None)
    if callable(to_dicts):
        result = to_dicts()
        return result if isinstance(result, list) else list(result)
    return []


_MAX_BRIDGE_PROBE_BATCHES = 64
_MAX_BRIDGE_PROBE_ROWS = 65_536


def _empty_batch(columns: Sequence[str], schema: Any = None, *, column_hints: Any = None) -> Any:
    """Builds a zero-row ``pyarrow.RecordBatch`` for an empty result."""
    import pyarrow as pa

    if schema is not None:
        return pa.RecordBatch.from_arrays(
            [pa.array([], type=field.type) for field in schema], schema=schema
        )
    if not columns:
        return pa.RecordBatch.from_arrays([], names=[])
    from voyager_ogm._arrow_builder import records_to_record_batch

    return records_to_record_batch([], columns=columns, column_hints=column_hints)


def _is_unresolved_null_field(field: Any, array: Any) -> bool:
    """Returns whether ``field`` is an all-null column whose type should defer to later batches."""
    import pyarrow as pa

    if pa.types.is_null(field.type):
        return True
    return bool(
        pa.types.is_string(field.type) and not field.metadata and array.null_count == len(array)
    )


def _field_metadata(field: Any) -> dict[str, str]:
    """Returns a field's metadata with string keys and values."""
    raw = getattr(field, "metadata", None) or {}
    decoded: dict[str, str] = {}
    for key, value in raw.items():
        try:
            decoded[key.decode() if isinstance(key, bytes) else str(key)] = (
                value.decode() if isinstance(value, bytes) else str(value)
            )
        except UnicodeDecodeError:
            continue
    return decoded


def _format_arrow_type(arrow_type: Any) -> str:
    """Formats an Arrow type using the native backend's Rust `Debug` names."""
    import pyarrow as pa

    simple = [
        (pa.types.is_null, "Null"),
        (pa.types.is_boolean, "Boolean"),
        (pa.types.is_int8, "Int8"),
        (pa.types.is_int16, "Int16"),
        (pa.types.is_int32, "Int32"),
        (pa.types.is_int64, "Int64"),
        (pa.types.is_uint8, "UInt8"),
        (pa.types.is_uint16, "UInt16"),
        (pa.types.is_uint32, "UInt32"),
        (pa.types.is_uint64, "UInt64"),
        (pa.types.is_float16, "Float16"),
        (pa.types.is_float32, "Float32"),
        (pa.types.is_float64, "Float64"),
        (pa.types.is_string, "Utf8"),
        (pa.types.is_large_string, "LargeUtf8"),
        (pa.types.is_binary, "Binary"),
        (pa.types.is_large_binary, "LargeBinary"),
        (pa.types.is_date32, "Date32"),
        (pa.types.is_date64, "Date64"),
        (pa.types.is_decimal128, "Decimal128"),
    ]
    for predicate, name in simple:
        if predicate(arrow_type):
            if name == "Decimal128":
                return f"Decimal128({arrow_type.precision}, {arrow_type.scale})"
            return name
    if pa.types.is_timestamp(arrow_type):
        unit = {
            "s": "Second",
            "ms": "Millisecond",
            "us": "Microsecond",
            "ns": "Nanosecond",
        }.get(arrow_type.unit, arrow_type.unit)
        timezone = f'Some("{arrow_type.tz}")' if arrow_type.tz is not None else "None"
        return f"Timestamp({unit}, {timezone})"
    if pa.types.is_duration(arrow_type):
        unit = {
            "s": "Second",
            "ms": "Millisecond",
            "us": "Microsecond",
            "ns": "Nanosecond",
        }.get(arrow_type.unit, arrow_type.unit)
        return f"Duration({unit})"
    return str(arrow_type)


def _format_field_type(field: Any) -> str:
    """Formats a field like the native backend's Arrow schema-drift diagnostics."""
    metadata = _field_metadata(field)
    formatted_type = _format_arrow_type(field.type)
    if not metadata:
        return formatted_type
    pairs = ", ".join(f"{key}={metadata[key]}" for key in sorted(metadata))
    return f"{formatted_type} {{{pairs}}}"


def _schema_drift_error(
    column: str,
    locked_type: str,
    chunk_type: str,
    reason: str,
) -> ValueError:
    """Builds the same schema-drift error the native Arrow stream raises."""
    return ValueError(
        f"SchemaDriftError on column '{column}': locked Arrow type {locked_type} cannot "
        f'accept chunk type {chunk_type} ({reason}). Use as_format="dicts", add an '
        "explicit CAST(...) in your query, or increase fetch_size."
    )


def _is_json_encoded_field(field: Any) -> bool:
    """Returns whether a field is tagged as JSON-encoded UTF-8 text."""
    import pyarrow as pa

    from voyager_ogm._voyager_rs import META_ENCODING_JSON, VOYAGER_META_ENCODING

    return (
        pa.types.is_string(field.type)
        and _field_metadata(field).get(VOYAGER_META_ENCODING) == META_ENCODING_JSON
    )


def _is_generic_json_field(field: Any) -> bool:
    """Returns whether a field is the generic JSON-encoded UTF-8 widening target."""
    import pyarrow as pa

    from voyager_ogm._voyager_rs import (
        META_ENCODING_JSON,
        META_TYPE_JSON,
        VOYAGER_META_ENCODING,
        VOYAGER_META_KIND,
        VOYAGER_META_TYPE,
    )

    if not pa.types.is_string(field.type):
        return False
    metadata = _field_metadata(field)
    return (
        metadata.get(VOYAGER_META_ENCODING) == META_ENCODING_JSON
        and VOYAGER_META_KIND not in metadata
        and metadata.get(VOYAGER_META_TYPE) in (None, META_TYPE_JSON)
    )


def _json_safe_value(value: Any) -> Any:
    """Replaces non-finite floats with ``None`` so JSON output stays valid."""
    import math

    if isinstance(value, float) and not math.isfinite(value):
        return None
    if isinstance(value, dict):
        return {key: _json_safe_value(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_json_safe_value(item) for item in value]
    return value


def _widen_column_to_json_utf8(
    col: Any,
    actual_field: Any,
    locked_field: Any,
    num_rows: int,
) -> Any:
    """Encodes any column as JSON text, matching the native schema-drift widening."""
    import json

    import pyarrow as pa

    from voyager_ogm.entities import json_default

    if _is_json_encoded_field(actual_field):
        return col
    encoded: list[str | None] = []
    for value in col.to_pylist():
        if value is None:
            encoded.append(None)
            continue
        encoded.append(
            json.dumps(
                _json_safe_value(value),
                default=json_default,
                ensure_ascii=False,
                separators=(",", ":"),
            )
        )
    return pa.array(encoded, type=pa.string())


def _reconcile_column(
    col: Any,
    actual_field: Any,
    locked_field: Any,
    num_rows: int,
) -> Any:
    """Reconciles one column using only the widenings the native backend permits."""
    import pyarrow as pa

    locked_type = _format_field_type(locked_field)
    chunk_type = _format_field_type(actual_field)

    if not locked_field.nullable and col.null_count > 0:
        raise _schema_drift_error(
            locked_field.name,
            locked_type,
            chunk_type,
            "non-nullable locked column received NULL values",
        )

    if actual_field.type == locked_field.type and actual_field.metadata == locked_field.metadata:
        return col

    if _is_unresolved_null_field(actual_field, col):
        return pa.nulls(num_rows, type=locked_field.type)

    if (
        pa.types.is_float64(locked_field.type)
        and not _field_metadata(locked_field)
        and pa.types.is_int64(actual_field.type)
        and not _field_metadata(actual_field)
    ):
        return col.cast(pa.float64())

    if pa.types.is_decimal(locked_field.type) and pa.types.is_decimal(actual_field.type):
        if _field_metadata(locked_field) == _field_metadata(actual_field):
            locked_precision = locked_field.type.precision
            locked_scale = locked_field.type.scale
            actual_precision = actual_field.type.precision
            actual_scale = actual_field.type.scale
            if (
                actual_precision <= locked_precision
                and actual_scale >= 0
                and (locked_scale >= actual_scale)
            ):
                try:
                    return col.cast(pa.decimal128(locked_precision, locked_scale))
                except Exception as exc:
                    raise _schema_drift_error(
                        locked_field.name,
                        locked_type,
                        chunk_type,
                        "decimal scale widening exceeded locked precision",
                    ) from exc
        raise _schema_drift_error(
            locked_field.name,
            locked_type,
            chunk_type,
            "cannot narrow Decimal128 scale or precision across chunks",
        )

    if _is_generic_json_field(locked_field):
        return _widen_column_to_json_utf8(col, actual_field, locked_field, num_rows)

    raise _schema_drift_error(
        locked_field.name,
        locked_type,
        chunk_type,
        "incompatible Arrow column type across streaming chunks",
    )


def _reconcile_batch_to_schema(batch: Any, target_schema: Any) -> Any:
    """Reconciles ``batch`` to ``target_schema`` or raises on incompatible drift."""
    import pyarrow as pa

    if batch.schema == target_schema:
        return batch
    actual_schema = batch.schema
    if len(actual_schema) != len(target_schema):
        raise _schema_drift_error(
            "<schema>",
            f"{len(target_schema)} column(s)",
            f"{len(actual_schema)} column(s)",
            "column count changed across streaming chunks",
        )
    arrays: list[Any] = []
    num_rows = batch.num_rows
    for idx, locked_field in enumerate(target_schema):
        actual_field = actual_schema.field(idx)
        if actual_field.name != locked_field.name:
            raise _schema_drift_error(
                locked_field.name,
                _format_field_type(locked_field),
                f"{actual_field.name} ({_format_field_type(actual_field)})",
                "column name changed across streaming chunks",
            )
        arrays.append(
            _reconcile_column(
                batch.column(idx),
                actual_field,
                locked_field,
                num_rows,
            )
        )
    return pa.RecordBatch.from_arrays(arrays, schema=target_schema)


def _chunk_to_record_batch(chunk: Any) -> Any:
    """Converts one raw chunk into a single ``pyarrow.RecordBatch``."""
    import pyarrow as pa

    to_batch = getattr(chunk, "to_record_batch", None)
    if callable(to_batch):
        return to_batch()
    reader = pa.RecordBatchReader.from_stream(chunk)
    table = reader.read_all()
    if table.num_rows == 0:
        return _empty_batch(table.column_names, schema=table.schema)
    batches = table.combine_chunks().to_batches()
    if len(batches) == 1:
        return batches[0]
    return pa.concat_batches(batches)


def _chunk_to_polars(chunk: Any) -> Any:
    """Converts one raw chunk into a ``polars.DataFrame``."""
    import pyarrow as pa

    from voyager_ogm.codecs import arrow_table_to_polars

    to_batch = getattr(chunk, "to_record_batch", None)
    if callable(to_batch):
        return arrow_table_to_polars(pa.Table.from_batches([to_batch()]))
    if isinstance(chunk, pa.RecordBatch):
        return arrow_table_to_polars(pa.Table.from_batches([chunk]))
    import polars as pl

    return pl.DataFrame(chunk)


def _strip_dicts_hidden(rows: list[dict[str, Any]], hidden: frozenset[str]) -> list[dict[str, Any]]:
    if not hidden or not rows:
        return rows
    return [{k: v for k, v in row.items() if k not in hidden} for row in rows]


def _drop_batch_hidden(batch: Any, hidden: frozenset[str]) -> Any:
    if not hidden:
        return batch
    cols = getattr(batch, "columns", None)
    if isinstance(cols, (list, tuple)) and hasattr(batch, "drop"):
        to_drop = [c for c in cols if c in hidden]
        if to_drop:
            return batch.drop(to_drop)
        return batch
    names = getattr(getattr(batch, "schema", None), "names", None)
    if isinstance(names, (list, tuple)):
        keep = [idx for idx, name in enumerate(names) if name not in hidden]
        if len(keep) < len(names):
            return batch.select([names[i] for i in keep])
        return batch
    return batch


def _format_chunk(
    chunk: Any,
    as_format: StreamFormat,
    hidden_columns: frozenset[str] = frozenset(),
) -> Any:
    """Converts one raw chunk to the configured batch format."""
    if as_format == "dicts":
        return _strip_dicts_hidden(_chunk_to_dicts(chunk), hidden_columns)
    if as_format == "arrow":
        return _drop_batch_hidden(_chunk_to_record_batch(chunk), hidden_columns)
    return _drop_batch_hidden(_chunk_to_polars(chunk), hidden_columns)


class _StreamRelease:
    """One-shot reference-count release shared by sync and async stream wrappers."""

    def __init__(self, on_release: Callable[[], None] | None) -> None:
        self._on_release = on_release
        self._released = False

    @property
    def released(self) -> bool:
        """Whether the owning session has already been notified."""
        return self._released

    def release(self) -> None:
        """Notifies the owning session exactly once."""
        if self._released:
            return
        self._released = True
        callback = self._on_release
        self._on_release = None
        if callback is not None:
            callback()


class ResultStream:
    """Synchronous pull-based result stream with a bounded row buffer.

    Streams are opened by :meth:`Session.stream` (and
    :meth:`Transaction.stream`) before this object is returned, so syntax
    errors surface at the call site and ``columns`` is available immediately.
    When a ``timeout`` was passed to ``stream()``, it applies per operation
    (to opening the stream and to each subsequent chunk pull). Use it as a
    context manager so an early ``break`` discards unread
    server-side rows deterministically::

        with session.stream(query, fetch_size=1_000) as stream:
            for batch in stream:
                process(batch)

    Plain iteration yields batches in the configured ``as_format``;
    :meth:`iter_rows` yields one dictionary per row.
    """

    def __init__(
        self,
        source: Any,
        *,
        statement: str = "",
        dialect: str = "cypher",
        as_format: str = "dicts",
        on_release: Callable[[], None] | None = None,
        on_error: Callable[[Exception], None] | None = None,
        on_cancel: Callable[[], None] | None = None,
        on_finish: Callable[[int], None] | None = None,
        hidden_columns: Sequence[str] | frozenset[str] | None = None,
        wrap_error: Callable[[Exception], BaseException | None] | None = None,
    ) -> None:
        """Wraps an already-opened native or bridge stream source.

        Args:
            source: A ``NativeResultStream`` or bridge stream object.
            statement: Executed statement, for diagnostics and repr.
            dialect: Query dialect, for diagnostics.
            as_format: Batch format (``"dicts"``, ``"arrow"``, or ``"polars"``).
            on_release: Called once when the stream is exhausted, closed, or dropped.
            on_error: Called when a mid-stream pull raises, never for close/exhaustion.
            on_cancel: Optional callback invoked when :meth:`cancel` triggers.
            on_finish: Called once with the yielded row count when the stream is
                exhausted, closed, or dropped.
            hidden_columns: Optional internal column names excluded from
                ``columns`` and yielded rows/batches.
            wrap_error: Optional bridge error classifier returning the wrapped
                ``VoyagerError`` for a driver exception, or ``None`` to re-raise it.
        """
        self._source = source
        self._statement = statement
        self._dialect = dialect
        self._as_format = _validate_stream_format(as_format)
        self._release = _StreamRelease(on_release)
        self._on_error = on_error
        self._on_cancel = on_cancel
        self._on_finish = on_finish
        self._wrap_error = wrap_error
        self._hidden_columns: frozenset[str] = frozenset(str(c) for c in (hidden_columns or ()))
        self._rows_yielded = 0
        self._finish_called = False
        self._cancelled = False
        self._closed = False
        self._closed_by_session = False
        self._reader_created = False
        self._notifications_logged = False
        self._is_native_sync = _is_native_sync_source(source)
        self._next_dicts_sync = (
            getattr(source, "next_dicts_sync", None) if self._is_native_sync else None
        )
        if not callable(self._next_dicts_sync):
            self._next_dicts_sync = None

    @property
    def columns(self) -> tuple[str, ...]:
        """Projected column names, available before the first batch is pulled."""
        source = self._source
        columns = getattr(source, "columns", ()) if source is not None else ()
        if not self._hidden_columns:
            return tuple(str(column) for column in columns)
        return tuple(str(column) for column in columns if str(column) not in self._hidden_columns)

    @property
    def statement(self) -> str:
        """Executed statement."""
        return self._statement

    @property
    def dialect(self) -> str:
        """Query dialect used to compile the statement."""
        return self._dialect

    @property
    def as_format(self) -> StreamFormat:
        """Per-batch output format."""
        return self._as_format

    @property
    def is_server_streaming(self) -> bool:
        """Whether rows are pulled incrementally from the server over the wire."""
        source = self._source
        return bool(source is not None and getattr(source, "is_server_streaming", False))

    @property
    def is_closed(self) -> bool:
        """Whether the stream is exhausted, explicitly closed, or failed."""
        if self._closed or self._release.released:
            return True
        source = self._source
        return bool(source is None or getattr(source, "is_closed", False))

    @property
    def is_cancelled(self) -> bool:
        """Whether cancellation has been requested for this stream."""
        source = self._source
        if source is not None and bool(getattr(source, "is_cancelled", False)):
            return True
        return self._cancelled

    def cancel(self) -> bool:
        """Requests cooperative cancellation of an in-flight stream pull.

        Returns:
            ``True`` if this call initiated cancellation, ``False`` if the stream
            was already closed or cancelled.
        """
        if self._closed or self._release.released or self._cancelled:
            return False
        self._cancelled = True
        triggered = False
        source = self._source
        if source is not None:
            cancel_fn = getattr(source, "cancel", None)
            if callable(cancel_fn):
                triggered = bool(cancel_fn())
        if self._on_cancel is not None:
            try:
                self._on_cancel()
            except Exception:
                pass
        return triggered or self._cancelled

    @property
    def summary(self) -> Any:
        """Backend execution summary counters, when the source exposes them."""
        source = self._source
        return getattr(source, "summary", None) if source is not None else None

    def __enter__(self) -> ResultStream:
        """Enters the stream context."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: Any,
    ) -> Literal[False]:
        """Closes the stream, never masking an exception raised by the body."""
        try:
            self.close()
        except BaseException:
            if exc_type is None:
                raise
        return False

    def __iter__(self) -> ResultStream:
        """Iterates over batches in the configured format."""
        return self

    def _ensure_not_closed_by_session(self) -> None:
        """Raises a coded CLOSED error when read after the owning session closed."""
        if self._closed_by_session:
            raise VoyagerError(
                "ResultStream is closed because its owning session was closed",
                code="CLOSED",
            )

    def _close_from_session(self) -> None:
        """Closes an open stream when its owning session closes."""
        was_closed = self.is_closed
        try:
            self.close()
        finally:
            if not was_closed:
                self._closed_by_session = True

    def __next__(self) -> Any:
        """Pulls and formats the next batch, or raises ``StopIteration``."""
        self._ensure_not_closed_by_session()
        if self._as_format == "dicts" and self._next_dicts_sync is not None:
            batch = self._next_dicts_batch()
            if batch is None:
                raise StopIteration
            return batch
        chunk = self._next_chunk()
        if chunk is None:
            raise StopIteration
        return _format_chunk(chunk, self._as_format, self._hidden_columns)

    def _log_summary_notifications(self) -> None:
        """Logs server notifications / notices from stream summary at most once."""
        if self._notifications_logged:
            return
        self._notifications_logged = True
        _log_query_notifications(self.summary)

    def _finish(self) -> None:
        """Runs the finish callback once with the number of yielded rows."""
        if self._finish_called:
            return
        self._finish_called = True
        callback = self._on_finish
        self._on_finish = None
        if callback is not None:
            callback(self._rows_yielded)

    def _next_dicts_batch(self) -> list[dict[str, Any]] | None:
        """Fast path pulling one native dict batch directly without an ArrowStream wrapper."""
        self._ensure_not_closed_by_session()
        if self._closed:
            return None
        next_dicts = self._next_dicts_sync
        if next_dicts is None:
            return None
        try:
            batch = next_dicts()
        except BaseException as exc:
            self._release.release()
            if self._on_error is not None and isinstance(exc, Exception):
                try:
                    self._on_error(exc)
                except Exception:
                    pass
            raise
        if batch is None:
            self._closed = True
            self._log_summary_notifications()
            self._finish()
            self._release.release()
            return None
        self._rows_yielded += len(batch)
        return _strip_dicts_hidden(batch, self._hidden_columns)

    def _next_chunk(self) -> Any:
        """Pulls one raw chunk and releases the lease when the wire is drained."""
        self._ensure_not_closed_by_session()
        if self._closed:
            return None
        source = self._source
        if source is None:
            return None
        if self._cancelled and not callable(getattr(source, "cancel", None)):
            self.close()
            raise VoyagerError("Stream execution cancelled by caller", code="CANCELLED")
        wrapped_err: BaseException | None = None
        try:
            if self._is_native_sync:
                chunk = source.next_chunk_sync()
            else:
                chunk = source.next_batch()
        except BaseException as exc:
            self._release.release()
            if self._on_error is not None and isinstance(exc, Exception):
                try:
                    self._on_error(exc)
                except Exception:
                    pass
            if self._wrap_error is not None and isinstance(exc, Exception):
                wrapped_err = self._wrap_error(exc)
            if wrapped_err is None:
                raise
        if wrapped_err is not None:
            raise wrapped_err from wrapped_err.__cause__
        if chunk is None:
            self._closed = True
            self._log_summary_notifications()
            self._finish()
            self._release.release()
            return None
        rows = getattr(chunk, "num_rows", 0)
        self._rows_yielded += int(rows() if callable(rows) else rows)
        return chunk

    def iter_rows(self) -> Iterator[dict[str, Any]]:
        """Yields one dictionary per row regardless of the configured batch format."""
        self._ensure_not_closed_by_session()
        if self._next_dicts_sync is not None:
            while True:
                batch = self._next_dicts_batch()
                if batch is None:
                    return
                yield from batch
        while True:
            chunk = self._next_chunk()
            if chunk is None:
                return
            yield from _strip_dicts_hidden(_chunk_to_dicts(chunk), self._hidden_columns)

    def iter_batches(self) -> Iterator[Any]:
        """Yields batches in the configured format (alias for plain iteration)."""
        self._ensure_not_closed_by_session()
        if self._as_format == "dicts" and self._next_dicts_sync is not None:
            while True:
                batch = self._next_dicts_batch()
                if batch is None:
                    return
                yield batch
        while True:
            chunk = self._next_chunk()
            if chunk is None:
                return
            yield _format_chunk(chunk, self._as_format, self._hidden_columns)

    def to_arrow_reader(self) -> Any:
        """Returns a schema-locked ``pyarrow.RecordBatchReader`` over the remaining rows.

        Before locking the schema, leading all-null batches are probed (up to 64
        batches or 65,536 rows) so their types resolve from later values and
        safe widenings (for example ``float64`` accepting ``int64``) are
        reconciled; only those widenings are allowed. Incompatible drift raises
        ``SchemaDriftError``: immediately when it appears in the probed head, or
        at the point the offending remaining batch is pulled from the returned
        reader instead of emitting corrupt Arrow. A zero-row native stream keeps
        its typed empty schema.

        Raises:
            RuntimeError: If the Arrow C stream was already requested once.
        """
        if self._reader_created:
            raise RuntimeError(
                "to_arrow_reader() may only be called once per stream: "
                "the Apache Arrow C Data Interface enforces single-pass consumption"
            )
        self._ensure_not_closed_by_session()
        self._reader_created = True
        source = self._source
        if source is None:
            import pyarrow as pa

            return pa.RecordBatchReader.from_batches(
                pa.schema([(column, pa.null()) for column in self.columns]), []
            )

        import pyarrow as pa

        column_hints = getattr(source, "column_hints", None)
        try:
            first = self._next_chunk()
            if first is None:
                if _is_native_sync_source(source):
                    inner = pa.RecordBatchReader.from_stream(source)
                    empty_schema = inner.schema
                    if self._hidden_columns:
                        keep_fields = [
                            field
                            for field in empty_schema
                            if field.name not in self._hidden_columns
                        ]
                        empty_schema = pa.schema(keep_fields, metadata=empty_schema.metadata)
                else:
                    empty_schema = _empty_batch(self.columns, column_hints=column_hints).schema
                return pa.RecordBatchReader.from_batches(empty_schema, [])
            first_batch = _drop_batch_hidden(_chunk_to_record_batch(first), self._hidden_columns)
            fields = list(first_batch.schema)
            unresolved = {
                idx
                for idx, field in enumerate(fields)
                if _is_unresolved_null_field(field, first_batch.column(idx))
            }
            buffered: list[Any] = [first_batch]
            total_rows = first_batch.num_rows
            while (
                unresolved
                and len(buffered) < _MAX_BRIDGE_PROBE_BATCHES
                and total_rows < _MAX_BRIDGE_PROBE_ROWS
            ):
                nxt = self._next_chunk()
                if nxt is None:
                    break
                nxt_batch = _drop_batch_hidden(_chunk_to_record_batch(nxt), self._hidden_columns)
                buffered.append(nxt_batch)
                total_rows += nxt_batch.num_rows
                if list(nxt_batch.schema.names) != [f.name for f in fields]:
                    continue
                for idx in range(len(fields)):
                    nxt_field = nxt_batch.schema.field(idx)
                    if not _is_unresolved_null_field(nxt_field, nxt_batch.column(idx)):
                        if idx in unresolved:
                            fields[idx] = nxt_field
                            unresolved.discard(idx)
            schema = pa.schema(fields)
            reconciled_head = [_reconcile_batch_to_schema(batch, schema) for batch in buffered]
        except BaseException:
            try:
                self.close()
            except BaseException:
                pass
            raise

        def bridge_batches() -> Iterator[Any]:
            try:
                yield from reconciled_head
                while True:
                    chunk = self._next_chunk()
                    if chunk is None:
                        return
                    yield _reconcile_batch_to_schema(
                        _drop_batch_hidden(_chunk_to_record_batch(chunk), self._hidden_columns),
                        schema,
                    )
            finally:
                try:
                    self.close()
                except BaseException:
                    pass

        return pa.RecordBatchReader.from_batches(schema, bridge_batches())

    def close(self) -> None:
        """Closes the stream, discarding any unread rows. Idempotent."""
        if self._closed:
            return
        self._closed = True
        source = self._source
        try:
            if source is not None:
                close_sync = getattr(source, "close_sync", None)
                if callable(close_sync):
                    close_sync()
                else:
                    close = getattr(source, "close", None)
                    if callable(close):
                        close()
                self._log_summary_notifications()
        finally:
            self._finish()
            self._release.release()

    def __del__(self) -> None:
        """Warns when a stream is garbage collected without being closed.

        Never performs network or blocking I/O: dropping the underlying native
        stream marks its pooled connection broken in Rust and returns the permit
        immediately, and a bridge source is left for its owner's garbage
        collection.
        """
        if getattr(self, "_release", None) is None or self._release.released:
            return
        try:
            warnings.warn(
                f"Unclosed {type(self).__name__} for statement {self._statement!r}; "
                "use it as a context manager or call close() to release the connection",
                ResourceWarning,
                stacklevel=2,
                source=self,
            )
        except Exception:
            pass
        self._closed = True
        source = self._source
        if source is not None:
            suppress = getattr(source, "_suppress_drop_warning", None)
            if callable(suppress):
                try:
                    suppress()
                except Exception:
                    pass
        self._source = None
        self._finish()
        self._release.release()


class AsyncResultStream:
    """Asynchronous pull-based result stream with a bounded row buffer.

    :meth:`AsyncSession.stream` returns this context manager directly, so both
    idioms work::

        async with session.stream(query, fetch_size=1_000) as stream:
            async for batch in stream:
                await process(batch)

        stream = await session.stream(query)

    ``await stream.open()`` and ``await stream.close()`` are available for
    manual lifecycle control. When a ``timeout`` was passed to ``stream()``,
    it applies per operation (to opening the stream and to each subsequent
    chunk pull).
    """

    def __init__(
        self,
        opener: Callable[[], Any],
        *,
        statement: str = "",
        dialect: str = "cypher",
        as_format: str = "dicts",
        on_open: Callable[[], None] | None = None,
        on_release: Callable[[], None] | None = None,
        on_error: Callable[[Exception], None] | None = None,
        on_cancel: Callable[[], None] | None = None,
        on_finish: Callable[[int], Any] | None = None,
        hidden_columns: Sequence[str] | frozenset[str] | None = None,
        wrap_error: Callable[[Exception], BaseException | None] | None = None,
    ) -> None:
        """Creates a lazy async stream that opens on first use.

        Args:
            opener: Callable returning an awaitable source object.
            statement: Executed statement, for diagnostics and repr.
            dialect: Query dialect, for diagnostics.
            as_format: Batch format (``"dicts"``, ``"arrow"``, or ``"polars"``).
            on_open: Called once after the source opens.
            on_release: Called once when the stream is exhausted, closed, or dropped.
            on_error: Called when a mid-stream pull raises, never for close/exhaustion.
            on_cancel: Optional callback invoked when :meth:`cancel` triggers.
            on_finish: Called once with the yielded row count when the stream is
                exhausted, closed, or dropped; may return an awaitable.
            hidden_columns: Optional internal column names excluded from
                ``columns`` and yielded rows/batches.
            wrap_error: Optional bridge error classifier returning the wrapped
                ``VoyagerError`` for a driver exception, or ``None`` to re-raise it.
        """
        self._opener = opener
        self._statement = statement
        self._dialect = dialect
        self._as_format = _validate_stream_format(as_format)
        self._on_open = on_open
        self._release = _StreamRelease(on_release)
        self._on_error = on_error
        self._on_cancel = on_cancel
        self._on_finish = on_finish
        self._wrap_error = wrap_error
        self._hidden_columns: frozenset[str] = frozenset(str(c) for c in (hidden_columns or ()))
        self._rows_yielded = 0
        self._finish_called = False
        self._cancelled = False
        self._source: Any = None
        self._opened = False
        self._closed = False
        self._closed_by_session = False
        self._reader_created = False
        self._notifications_logged = False
        self._is_native_async = False
        self._next_dicts: Callable[[], Any] | None = None

    @property
    def columns(self) -> tuple[str, ...]:
        """Projected column names, populated after :meth:`open`."""
        source = self._source
        columns = getattr(source, "columns", ()) if source is not None else ()
        if not self._hidden_columns:
            return tuple(str(column) for column in columns)
        return tuple(str(column) for column in columns if str(column) not in self._hidden_columns)

    @property
    def statement(self) -> str:
        """Executed statement."""
        return self._statement

    @property
    def dialect(self) -> str:
        """Query dialect used to compile the statement."""
        return self._dialect

    @property
    def as_format(self) -> StreamFormat:
        """Per-batch output format."""
        return self._as_format

    @property
    def is_server_streaming(self) -> bool:
        """Whether rows are pulled incrementally from the server over the wire."""
        source = self._source
        return bool(source is not None and getattr(source, "is_server_streaming", False))

    @property
    def is_closed(self) -> bool:
        """Whether the stream is exhausted, explicitly closed, or failed."""
        if self._closed or self._release.released:
            return True
        source = self._source
        return bool(source is None or getattr(source, "is_closed", False))

    @property
    def is_cancelled(self) -> bool:
        """Whether cancellation has been requested for this stream."""
        source = self._source
        if source is not None and bool(getattr(source, "is_cancelled", False)):
            return True
        return self._cancelled

    def cancel(self) -> bool:
        """Requests cooperative cancellation of an in-flight stream open or pull.

        Returns:
            ``True`` if this call initiated cancellation, ``False`` if the stream
            was already closed or cancelled.
        """
        if self._closed or self._release.released or self._cancelled:
            return False
        self._cancelled = True
        triggered = False
        source = self._source
        if source is not None:
            cancel_fn = getattr(source, "cancel", None)
            if callable(cancel_fn):
                triggered = bool(cancel_fn())
        if self._on_cancel is not None:
            try:
                self._on_cancel()
            except Exception:
                pass
        return triggered or self._cancelled

    @property
    def summary(self) -> Any:
        """Backend execution summary counters, when the source exposes them."""
        source = self._source
        return getattr(source, "summary", None) if source is not None else None

    def _ensure_not_closed_by_session(self) -> None:
        """Raises a coded CLOSED error when read after the owning session closed."""
        if self._closed_by_session:
            raise VoyagerError(
                "AsyncResultStream is closed because its owning session was closed",
                code="CLOSED",
            )

    async def _close_from_session_async(self) -> None:
        """Closes this async stream when its owning session closes."""
        was_closed = self._closed or (self._opened and self._release.released)
        try:
            await self.aclose()
        finally:
            if not was_closed:
                self._closed_by_session = True

    async def open(self) -> AsyncResultStream:
        """Opens the stream if it is not already open and returns it."""
        self._ensure_not_closed_by_session()
        if self._closed:
            raise VoyagerError("Cannot open a closed AsyncResultStream", code="CLOSED")
        if self._cancelled:
            self._closed = True
            raise VoyagerError("Stream execution cancelled by caller", code="CANCELLED")
        if self._source is not None:
            return self
        self._source = await self._opener()
        self._opened = True
        self._is_native_async = _is_native_async_source(self._source)
        next_dicts = getattr(self._source, "next_dicts", None) if self._is_native_async else None
        self._next_dicts = next_dicts if callable(next_dicts) else None
        if self._on_open is not None:
            callback = self._on_open
            self._on_open = None
            callback()
        return self

    def __await__(self) -> Any:
        """Allows ``stream = await session.stream(...)``."""
        return self._await_open().__await__()

    async def _await_open(self) -> AsyncResultStream:
        """Opens the stream and returns ``self`` for ``__await__``."""
        return await self.open()

    async def __aenter__(self) -> AsyncResultStream:
        """Opens the stream and enters the async context."""
        return await self.open()

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: Any,
    ) -> Literal[False]:
        """Closes the stream, never masking an exception raised by the body."""
        try:
            await self.close()
        except BaseException:
            if exc_type is None:
                raise
        return False

    def __aiter__(self) -> AsyncResultStream:
        """Iterates over batches in the configured format."""
        return self

    async def __anext__(self) -> Any:
        """Pulls and formats the next batch, or raises ``StopAsyncIteration``."""
        self._ensure_not_closed_by_session()
        if self._as_format == "dicts":
            if self._source is None and not self._closed:
                await self.open()
            if self._next_dicts is not None:
                batch = await self._next_dicts_batch()
                if batch is None:
                    raise StopAsyncIteration
                return batch
        chunk = await self._next_chunk()
        if chunk is None:
            raise StopAsyncIteration
        return _format_chunk(chunk, self._as_format, self._hidden_columns)

    def _log_summary_notifications(self) -> None:
        """Logs server notifications / notices from stream summary at most once."""
        if self._notifications_logged:
            return
        self._notifications_logged = True
        _log_query_notifications(self.summary)

    async def _finish(self) -> None:
        """Runs the finish callback once with the number of yielded rows."""
        if self._finish_called:
            return
        self._finish_called = True
        callback = self._on_finish
        self._on_finish = None
        if callback is not None:
            result = callback(self._rows_yielded)
            if inspect.isawaitable(result):
                await result

    async def _next_dicts_batch(self) -> list[dict[str, Any]] | None:
        """Fast path pulling one native dict batch directly without an ArrowStream wrapper."""
        self._ensure_not_closed_by_session()
        if self._closed:
            return None
        next_dicts = self._next_dicts
        if next_dicts is None:
            return None
        try:
            batch = await next_dicts()
        except BaseException as exc:
            self._release.release()
            if self._on_error is not None and isinstance(exc, Exception):
                try:
                    self._on_error(exc)
                except Exception:
                    pass
            raise
        if batch is None:
            self._closed = True
            self._log_summary_notifications()
            await self._finish()
            self._release.release()
            return None
        self._rows_yielded += len(batch)
        return _strip_dicts_hidden(batch, self._hidden_columns)

    async def _next_chunk(self) -> Any:
        """Pulls one raw chunk and releases the lease when the wire is drained."""
        self._ensure_not_closed_by_session()
        if self._closed:
            return None
        if self._source is None:
            await self.open()
        source = self._source
        if source is None:
            return None
        if self._cancelled and not callable(getattr(source, "cancel", None)):
            await self.close()
            raise VoyagerError("Stream execution cancelled by caller", code="CANCELLED")
        wrapped_err: BaseException | None = None
        try:
            if self._is_native_async:
                chunk = await source.next_chunk()
            else:
                result = source.next_batch()
                chunk = await result if inspect.isawaitable(result) else result
        except BaseException as exc:
            self._release.release()
            if self._on_error is not None and isinstance(exc, Exception):
                try:
                    self._on_error(exc)
                except Exception:
                    pass
            if self._wrap_error is not None and isinstance(exc, Exception):
                wrapped_err = self._wrap_error(exc)
            if wrapped_err is None:
                raise
        if wrapped_err is not None:
            raise wrapped_err from wrapped_err.__cause__
        if chunk is None:
            self._closed = True
            self._log_summary_notifications()
            await self._finish()
            self._release.release()
            return None
        rows = getattr(chunk, "num_rows", 0)
        self._rows_yielded += int(rows() if callable(rows) else rows)
        return chunk

    async def iter_rows(self) -> AsyncIterator[dict[str, Any]]:
        """Yields one dictionary per row regardless of the configured batch format."""
        self._ensure_not_closed_by_session()
        if self._source is None and not self._closed:
            await self.open()
        if self._next_dicts is not None:
            while True:
                batch = await self._next_dicts_batch()
                if batch is None:
                    return
                for row in batch:
                    yield row
            return
        while True:
            chunk = await self._next_chunk()
            if chunk is None:
                return
            for row in _strip_dicts_hidden(_chunk_to_dicts(chunk), self._hidden_columns):
                yield row

    async def iter_batches(self) -> AsyncIterator[Any]:
        """Yields batches in the configured format (alias for async iteration)."""
        self._ensure_not_closed_by_session()
        if self._as_format == "dicts":
            if self._source is None and not self._closed:
                await self.open()
            if self._next_dicts is not None:
                while True:
                    batch = await self._next_dicts_batch()
                    if batch is None:
                        return
                    yield batch
                return
        while True:
            chunk = await self._next_chunk()
            if chunk is None:
                return
            yield _format_chunk(chunk, self._as_format, self._hidden_columns)

    async def to_arrow_reader(self) -> Any:
        """Collects remaining batches asynchronously into a schema-locked ``pyarrow.RecordBatchReader``.

        Before locking the schema, leading all-null batches are probed (up to 64
        batches or 65,536 rows) so their types resolve from later values and
        safe widenings (for example ``float64`` accepting ``int64``) are
        reconciled; only those widenings are allowed. Remaining batches are then
        pulled eagerly and closed. Incompatible drift raises
        ``SchemaDriftError`` immediately when it appears in the probed head, or
        while consuming the returned reader (after the earlier batches are
        yielded) for a later batch, rather than emitting corrupt Arrow. A
        zero-row stream uses its typed empty schema.

        Raises:
            RuntimeError: If the Arrow reader was already requested once.
        """
        if self._reader_created:
            raise RuntimeError(
                "to_arrow_reader() may only be called once per stream: "
                "the Apache Arrow C Data Interface enforces single-pass consumption"
            )
        self._reader_created = True
        import pyarrow as pa

        if self._source is None and not self._closed:
            await self.open()
        column_hints = getattr(self._source, "column_hints", None)
        first_batch: Any = None
        fields: list[Any] = []
        unresolved: set[int] = set()
        buffered: list[Any] = []
        total_rows = 0
        schema: Any = None
        batches: list[Any] = []
        pending_error: Exception | None = None
        try:
            first = await self._next_chunk()
            if first is not None:
                first_batch = _drop_batch_hidden(
                    _chunk_to_record_batch(first), self._hidden_columns
                )
                fields = list(first_batch.schema)
                unresolved = {
                    idx
                    for idx, field in enumerate(fields)
                    if _is_unresolved_null_field(field, first_batch.column(idx))
                }
                buffered.append(first_batch)
                total_rows = first_batch.num_rows
                while (
                    unresolved
                    and len(buffered) < _MAX_BRIDGE_PROBE_BATCHES
                    and total_rows < _MAX_BRIDGE_PROBE_ROWS
                ):
                    nxt = await self._next_chunk()
                    if nxt is None:
                        break
                    nxt_batch = _drop_batch_hidden(
                        _chunk_to_record_batch(nxt), self._hidden_columns
                    )
                    buffered.append(nxt_batch)
                    total_rows += nxt_batch.num_rows
                    if list(nxt_batch.schema.names) != [f.name for f in fields]:
                        continue
                    for idx in range(len(fields)):
                        nxt_field = nxt_batch.schema.field(idx)
                        if not _is_unresolved_null_field(nxt_field, nxt_batch.column(idx)):
                            if idx in unresolved:
                                fields[idx] = nxt_field
                                unresolved.discard(idx)
            if first_batch is None:
                if _is_native_async_source(self._source):
                    try:
                        inner = pa.RecordBatchReader.from_stream(self._source)
                        schema = inner.schema
                        if self._hidden_columns:
                            keep_fields = [
                                field for field in schema if field.name not in self._hidden_columns
                            ]
                            schema = pa.schema(keep_fields, metadata=schema.metadata)
                    except Exception:
                        schema = _empty_batch(self.columns, column_hints=column_hints).schema
                else:
                    schema = _empty_batch(self.columns, column_hints=column_hints).schema
            else:
                schema = pa.schema(fields)
                for batch in buffered:
                    batches.append(_reconcile_batch_to_schema(batch, schema))
                while True:
                    chunk = await self._next_chunk()
                    if chunk is None:
                        break
                    batch = _drop_batch_hidden(_chunk_to_record_batch(chunk), self._hidden_columns)
                    try:
                        batches.append(_reconcile_batch_to_schema(batch, schema))
                    except Exception as exc:
                        pending_error = exc
                        break
        finally:
            await self.close()

        def reader_batches() -> Iterator[Any]:
            yield from batches
            if pending_error is not None:
                raise pending_error

        return pa.RecordBatchReader.from_batches(schema, reader_batches())

    async def close(self) -> None:
        """Closes the stream, discarding any unread rows. Idempotent."""
        if self._closed:
            return
        self._closed = True
        self._on_open = None
        source = self._source
        try:
            if source is not None:
                close = getattr(source, "close", None)
                if callable(close):
                    result = close()
                    if inspect.isawaitable(result):
                        await result
                self._log_summary_notifications()
        finally:
            if self._opened:
                await self._finish()
                self._release.release()

    async def aclose(self) -> None:
        """Closes the stream. Supported alias for :meth:`close`.

        Kept as a first-class spelling so ``contextlib.aclosing(stream)`` works
        without emitting a deprecation warning (``aclosing`` calls ``aclose``).
        """
        await self.close()

    def __del__(self) -> None:
        """Warns when a stream is garbage collected without being closed.

        Never performs network or blocking I/O: dropping the underlying native
        stream marks its pooled connection broken in Rust and returns the permit
        immediately.
        """
        if (
            getattr(self, "_release", None) is None
            or not getattr(self, "_opened", False)
            or self._release.released
        ):
            return
        try:
            warnings.warn(
                f"Unclosed {type(self).__name__} for statement {self._statement!r}; "
                "use it as an async context manager or call close() to release the connection",
                ResourceWarning,
                stacklevel=2,
                source=self,
            )
        except Exception:
            pass
        self._closed = True
        source = self._source
        if source is not None:
            suppress = getattr(source, "_suppress_drop_warning", None)
            if callable(suppress):
                try:
                    suppress()
                except Exception:
                    pass
        self._source = None
        self._release.release()


def _bridge_engine_name(bridge: Any) -> str:
    """Returns a normalized lowercase engine label for option diagnostics."""
    engine = getattr(bridge, "engine", None)
    if isinstance(engine, str) and engine.strip():
        return engine.strip().lower()
    name = type(bridge).__name__.lower()
    if "neo4j" in name:
        return "neo4j"
    if "memgraph" in name:
        return "memgraph"
    if "postgres" in name:
        return "postgres"
    if "falkor" in name:
        return "falkordb"
    if "duckdb" in name:
        return "duckdb"
    if "relate" in name:
        return "relate"
    if "mock" in name:
        return "mock"
    return name


def open_bridge_stream(
    bridge: Any,
    statement: str,
    parameters: dict[str, Any] | None,
    fetch_size: int,
    *,
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: Any = None,
    bookmarks: Any = None,
) -> Any:
    """Opens a sync bridge stream, falling back to a buffered slice for custom bridges."""
    engine = _bridge_engine_name(bridge)
    stream = getattr(bridge, "stream", None)
    if callable(stream):
        return call_with_supported_options(
            stream,
            statement,
            parameters,
            fetch_size,
            engine=engine,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
    if any(opt is not None for opt in (database, timeout, tx_metadata, bookmarks)):
        apply_bridge_options(
            engine,
            supported=frozenset(),
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            allow_all_ignored=(engine == "mock"),
        )
    records = call_with_supported_options(
        bridge.execute,
        statement,
        parameters,
        engine=engine,
        database=database,
        timeout=timeout,
        tx_metadata=tx_metadata,
        bookmarks=bookmarks,
    )
    return BufferedBridgeStream.from_records(records, fetch_size)


async def open_async_bridge_stream(
    bridge: Any,
    statement: str,
    parameters: dict[str, Any] | None,
    fetch_size: int,
    *,
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: Any = None,
    bookmarks: Any = None,
) -> Any:
    """Opens an async bridge stream, falling back to a buffered slice for custom bridges."""
    engine = _bridge_engine_name(bridge)
    stream = getattr(bridge, "stream", None)
    if callable(stream):
        result = call_with_supported_options(
            stream,
            statement,
            parameters,
            fetch_size,
            engine=engine,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        if inspect.isawaitable(result):
            return await result
        return result
    if any(opt is not None for opt in (database, timeout, tx_metadata, bookmarks)):
        apply_bridge_options(
            engine,
            supported=frozenset(),
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            allow_all_ignored=(engine == "mock"),
        )
    result = call_with_supported_options(
        bridge.execute,
        statement,
        parameters,
        engine=engine,
        database=database,
        timeout=timeout,
        tx_metadata=tx_metadata,
        bookmarks=bookmarks,
    )
    records = await result if inspect.isawaitable(result) else result
    return BufferedBridgeStream.from_records(records, fetch_size)
