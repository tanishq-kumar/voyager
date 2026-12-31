"""Session management and high-level execution facade for Voyager OGM."""

from __future__ import annotations

import asyncio
import contextvars
import inspect
import itertools
import json
import logging
import os
import threading
import time
import weakref
from collections import defaultdict
from collections.abc import Awaitable, Callable, Coroutine, Hashable, Iterator, Mapping, Sequence
from pathlib import Path
from types import MappingProxyType
from typing import TYPE_CHECKING, Any, Generic, Literal, Self, TypedDict, TypeVar, cast, overload

from voyager_ogm._arrow_builder import AgeColumnHint, records_to_arrow
from voyager_ogm._context import SessionContext
from voyager_ogm._voyager_rs import ParsedUri
from voyager_ogm._voyager_rs import dialect_is_cypher_family as _dialect_is_cypher_family
from voyager_ogm._voyager_rs import dialect_is_falkordb as _dialect_is_falkordb
from voyager_ogm.bridge import (
    AsyncDatabaseBridge,
    AsyncDuckDbBridge,
    AsyncMockBridge,
    AsyncNeo4jBoltBridge,
    AsyncRelateBridge,
    BulkExecutionResult,
    DatabaseBridge,
    DuckDbBridge,
    MockBridge,
    Neo4jBoltBridge,
    RelateBridge,
    _infer_record_columns,
    _strip_uri_namespace_prefix,
    create_bridge,
    validate_graph_name,
    validate_pagination_parameters,
)
from voyager_ogm.bridges import (
    _AGE_DIALECT_ALIASES,
    _BOLT_DIALECT_ALIASES,
    _PG_URI_SCHEMES,
    _RELATE_DIALECT_ALIASES,
    _SQL_PGQ_DIALECT_ALIASES,
    _bridge_dialects_conflict,
    _is_postgres_conn,
)
from voyager_ogm.bridges._governance import (
    enforce_compiled_session_policy,
    enforce_statement_policy,
    governance_target_for_dialect,
    validate_runtime_parameter_keys,
)
from voyager_ogm.bridges.base import (
    QuerySummary,
    ServerInfo,
    _log_query_notifications,
    call_with_supported_options,
    resolve_own_bridge_method,
    validate_call_options,
)
from voyager_ogm.codecs import arrow_table_to_polars, ensure_unique_columns
from voyager_ogm.config import get_config
from voyager_ogm.entities import GraphNode, GraphRelationship
from voyager_ogm.errors import (
    AmbiguousModelError,
    ReadOnlyViolation,
    VoyagerError,
    VoyagerInputValueError,
    VoyagerQueryWarning,
    VoyagerRuntimeError,
    VoyagerTxWarning,
    _mark_coroutine_function,
    _redact_connection_credentials,
    _redact_exception,
    _redact_uri_credentials,
    _safe_exc_str,
    _transaction_error,
    capture_caller_location,
    emit_bridge_cancel_unsupported_warning,
    emit_warning,
    extract_native_error_code,
    with_caller_location,
    wrap_driver_error,
)
from voyager_ogm.expressions import Expression, FunctionExpr, IdentExpr, ParamExpr, WildcardExpr
from voyager_ogm.ingestion import (
    BulkIngestionPlan,
    create_bulk_create_plan,
    create_bulk_create_rel_plan,
    create_bulk_merge_plan,
    create_csv_ingest_plan,
    create_csv_rel_ingest_plan,
    create_parquet_ingest_plan,
    create_parquet_rel_ingest_plan,
)
from voyager_ogm.loading import (
    LoadOption,
    build_load_tree,
    execute_selectin_async,
    execute_selectin_sync,
)
from voyager_ogm.models import (
    AliasProxy,
    Node,
    Relationship,
    _canonical_element_id,
    _check_stale_model_binding,
    _model_identity,
    _require_write_key_field,
    _resolve_model_by_identity,
    get_primary_key_field,
)
from voyager_ogm.query import (
    CompiledQuery,
    Query,
    _hidden_columns_for,
    _set_query_hidden_columns,
)
from voyager_ogm.schema import SchemaRegistry
from voyager_ogm.stream import (
    DEFAULT_STREAM_FETCH_SIZE,
    AsyncResultStream,
    ResultStream,
    _bridge_engine_name,
    _validate_stream_format,
    open_async_bridge_stream,
    open_bridge_stream,
)
from voyager_ogm.transaction import AsyncTransaction, Transaction
from voyager_ogm.types import serialize_param_value
from voyager_ogm.unit_of_work import UnitOfWork

_RsCancelHandle: Any = None
_RsNativeClient: Any = None
try:
    from voyager_ogm._voyager_rs import CancelHandle as _CancelHandleCls
    from voyager_ogm._voyager_rs import NativeClient as _NativeClientCls

    _RsCancelHandle = _CancelHandleCls
    _RsNativeClient = _NativeClientCls
except ImportError:  # pragma: no cover - wheel built without native extension
    pass

logger = logging.getLogger("voyager_ogm.session")
_T_Session = TypeVar("_T_Session")
_SUPPORTS_CANCEL_CACHE: dict[tuple[type[Any], str], bool] = {}


_ModelT = TypeVar("_ModelT")
_NodeT = TypeVar("_NodeT", bound=Node)
_OverrideNodeT = TypeVar("_OverrideNodeT", bound=Node)
_RelT = TypeVar("_RelT", bound=Relationship)
_AliasT = TypeVar("_AliasT")
_RowT = TypeVar("_RowT")
_QueryProjectionItem = (
    Expression
    | WildcardExpr
    | str
    | int
    | float
    | bool
    | None
    | tuple[object, ...]
    | Sequence[object]
)


_EMBEDDED_URI_SCHEMES: frozenset[str] = frozenset({"mock", "duckdb", "relate", "relatedb"})
_NATIVE_KEY_VALUE_GRAPH_SCHEMES: frozenset[str] = frozenset(
    {"falkordb", "falkordbs", "redis", "rediss", "valkey", "valkeys"}
)


def _server_product_is_memgraph(product: object) -> bool:
    """Returns whether a detected server product name identifies Memgraph."""
    return isinstance(product, str) and product.strip().lower() == "memgraph"


def _server_product_is_falkordb(product: object) -> bool:
    """Returns whether a detected server product name identifies FalkorDB."""
    return isinstance(product, str) and product.strip().lower() == "falkordb"


def _server_product_is_redis_or_valkey(product: object) -> bool:
    """Returns whether a server product name is plain Redis or Valkey."""
    return isinstance(product, str) and product.strip().lower() in ("redis", "valkey")


def _parse_uri_or_none(uri: str) -> ParsedUri | None:
    """Parses ``uri`` via ``ParsedUri.parse``, returning ``None`` when invalid."""
    try:
        return ParsedUri.parse(uri)
    except VoyagerError:
        return None


def _uri_scheme(uri: str) -> str | None:
    """Returns the lowercase scheme from a connection URI, stripping Voyager prefixes."""
    parsed = _parse_uri_or_none(uri)
    if parsed is not None:
        return parsed.scheme
    stripped = _strip_uri_namespace_prefix(uri)
    if "://" not in stripped:
        return None
    return stripped.split("://", 1)[0].lower()


def _native_protocol_is_postgres(native_client: Any) -> bool:
    """Returns whether a native client's protocol name denotes PostgreSQL."""
    protocol = getattr(native_client, "protocol", None)
    if not isinstance(protocol, str):
        return False
    return protocol.strip().lower() in ("postgres", "postgresql")


def _default_dialect_for_uri(uri: str) -> str | None:
    """Returns the default query dialect implied by a connection URI scheme, if any.

    ``redis://`` and its TLS/alias variants are FalkorDB schemes in Voyager, matching
    ``create_bridge``, so they default to the ``falkordb`` dialect. An explicit
    ``dialect=`` argument always overrides this.
    """
    parsed = _parse_uri_or_none(uri)
    if parsed is None:
        return None
    if parsed.uses_age():
        return "age"
    if parsed.protocol == "postgres":
        return "sql_pgq"
    if parsed.protocol == "duckdb":
        return "duck_pgq"
    if parsed.protocol == "redis":
        return "falkordb"
    return None


_FALKOR_URI_SCHEMES = frozenset(
    {
        "falkordb",
        "falkordbs",
        "falkor",
        "redis",
        "rediss",
        "valkey",
        "valkeys",
    }
)


def _graph_name_from_uri(uri: str) -> str | None:
    """Extracts the graph name from a connection URI (``?graph=``/``?graph_name=`` or FalkorDB path)."""
    parsed = _parse_uri_or_none(uri)
    if parsed is None:
        return None
    if parsed.graph_name is not None:
        return parsed.graph_name
    if parsed.protocol == "redis":
        return "voyager_graph"
    return None


_EMPTY_TRANSACTIONS: Mapping[int, Any] = MappingProxyType({})
_ACTIVE_TRANSACTIONS: contextvars.ContextVar[Mapping[int, Any]] = contextvars.ContextVar(
    "voyager_active_transactions", default=_EMPTY_TRANSACTIONS
)
_SESSION_TX_COUNTER = itertools.count(1)

if TYPE_CHECKING:
    import polars as pl
    import pyarrow as pa

    from voyager_ogm.models import Node, Relationship


class SessionHealth(TypedDict):
    """Structured connectivity liveness and circuit breaker diagnostics."""

    status: Literal["healthy", "degraded", "failing"]
    backend: Literal["native", "bridge"]
    circuit_state: Literal["closed", "open", "half_open"]
    consecutive_failures: int
    remaining_cooldown_ms: float | int
    dialect: str
    latency_ms: float


def _bridge_fallback_columns(
    raw_records: object,
    compiled_cols: tuple[str, ...] | None,
) -> tuple[str, ...] | None:
    """Falls back to compiled columns only for zero-row bridge results lacking metadata."""
    if not compiled_cols:
        return None
    if getattr(raw_records, "columns", None):
        return None
    if raw_records:
        return None
    return compiled_cols


def _strip_hidden_records(
    records: Sequence[dict[str, Any]], hidden: frozenset[str]
) -> list[dict[str, Any]]:
    if not hidden:
        return list(records)
    return [{k: v for k, v in rec.items() if k not in hidden} for rec in records]


def _drop_hidden_polars(df: Any, hidden: frozenset[str]) -> Any:
    if not hidden:
        return df
    cols = getattr(df, "columns", None)
    if cols is not None and hasattr(df, "drop"):
        to_drop = [c for c in cols if c in hidden]
        if to_drop:
            return df.drop(to_drop)
    return df


def _drop_hidden_arrow(tbl: Any, hidden: frozenset[str]) -> Any:
    if not hidden:
        return tbl
    names = getattr(tbl, "column_names", None)
    if names is not None and hasattr(tbl, "drop"):
        to_drop = [c for c in names if c in hidden]
        if to_drop:
            return tbl.drop(to_drop)
    return tbl


def _arrow_table_to_polars(
    table: object, hidden_columns: frozenset[str] = frozenset()
) -> pl.DataFrame:
    """Converts a PyArrow Table to Polars after dropping hidden columns and checking uniqueness."""
    if hidden_columns:
        table = _drop_hidden_arrow(table, hidden_columns)
    cols = getattr(table, "column_names", None)
    if cols is not None:
        ensure_unique_columns(cols)
    return arrow_table_to_polars(table)


def _compiled_columns_for(
    q_obj: Query | CompiledQuery | None,
    compiled_cols: tuple[str, ...] | None = None,
) -> tuple[str, ...] | None:
    """Returns explicit compiled column aliases when available."""
    if compiled_cols is not None:
        return compiled_cols
    if isinstance(q_obj, CompiledQuery) and q_obj.columns:
        return tuple(c.alias or c.name for c in q_obj.columns)
    return None


def _stream_to_polars(stream: Any) -> pl.DataFrame:
    """Converts a native ArrowStream into a Polars DataFrame, handling empty schemas."""
    import polars as pl

    ensure_unique_columns(getattr(stream, "columns", ()))
    if getattr(stream, "num_columns", None) == 0:
        return pl.DataFrame()
    return pl.DataFrame(stream)


def _stream_to_arrow(stream: Any) -> pa.Table:
    """Converts a native ArrowStream into a PyArrow Table, handling empty schemas."""
    import pyarrow as pa

    if getattr(stream, "num_columns", None) == 0:
        return pa.Table.from_pylist([])
    reader = pa.RecordBatchReader.from_stream(stream)
    return reader.read_all()


class MappingsResult(Sequence[dict[str, Any]]):
    """SQLAlchemy-compatible dictionary mapping sequence."""

    def __init__(
        self,
        records: list[dict[str, Any]],
        columns: Sequence[str] | None = None,
    ) -> None:
        self._records = records
        if columns is not None:
            self._columns: tuple[str, ...] = tuple(str(col) for col in columns)
        else:
            self._columns = _infer_record_columns(records)

    @property
    def columns(self) -> tuple[str, ...]:
        """Read-only tuple of projected column names in projection order."""
        return self._columns

    def keys(self) -> list[str]:
        """Returns projected column names in order as a list."""
        return list(self._columns)

    def all(self) -> list[dict[str, Any]]:
        """Returns all records mapped as dictionaries."""
        return list(self._records)

    def first(self) -> dict[str, Any] | None:
        """Returns the first record mapped as a dictionary, or None."""
        return self._records[0] if self._records else None

    def fetchone(self) -> dict[str, Any] | None:
        """Synonym for `.first()`."""
        return self.first()

    def fetchall(self) -> list[dict[str, Any]]:
        """Synonym for `.all()`."""
        return self.all()

    def __iter__(self) -> Iterator[dict[str, Any]]:
        return iter(self._records)

    def __len__(self) -> int:
        return len(self._records)

    def __getitem__(self, index: Any) -> Any:
        return self._records[index]


class ScalarsResult(Sequence[Any]):
    """SQLAlchemy-compatible scalar values sequence."""

    def __init__(self, records: list[dict[str, Any]]) -> None:
        self._records = records

    def all(self) -> list[Any]:
        """Returns the first column of all records as a flat scalar list."""
        if not self._records:
            return []
        first_key = next(iter(self._records[0].keys())) if self._records[0] else None
        if first_key is None:
            return []
        return [r.get(first_key) for r in self._records]

    def first(self) -> Any | None:
        """Returns the first scalar value, or None."""
        scalars = self.all()
        return scalars[0] if scalars else None

    def fetchone(self) -> Any | None:
        """Synonym for `.first()`."""
        return self.first()

    def fetchall(self) -> list[Any]:
        """Synonym for `.all()`."""
        return self.all()

    def __iter__(self) -> Iterator[Any]:
        return iter(self.all())

    def __len__(self) -> int:
        return len(self._records)

    def __getitem__(self, index: Any) -> Any:
        return self.all()[index]


class HookHandle:
    """Removable registration handle returned by ``add_hook()``."""

    def __init__(self, hooks: list[_HookEntry], entry: _HookEntry) -> None:
        self._hooks = hooks
        self._entry = entry

    @property
    def active(self) -> bool:
        """Whether this hook registration is currently active on the session."""
        return self._entry in self._hooks

    def remove(self) -> bool:
        """Unregisters the hook callbacks from the session.

        Returns:
            ``True`` if removed by this call, or ``False`` if already removed.
        """
        try:
            self._hooks.remove(self._entry)
            return True
        except ValueError:
            return False


class _HookEntry:
    """Internal record storing registered before/after execution hook callbacks."""

    __slots__ = ("after_execute", "before_execute")

    def __init__(
        self,
        before_execute: Callable[[str, dict[str, Any]], Any] | None = None,
        after_execute: Callable[[str, ExecutionResult, float], Any] | None = None,
    ) -> None:
        self.before_execute = before_execute
        self.after_execute = after_execute


class ExecutionResult(list[dict[str, Any]]):
    """SQLAlchemy-grade query execution result with graph entity and path extraction.

    Subclasses `list[dict[str, Any]]` for 100% backwards compatibility with standard
    Python list operations, while offering SQLAlchemy-like and Neo4j Browser-grade capabilities:
    - `.columns`: Read-only tuple of projected column names (`tuple[str, ...]`), populated even for zero-row results and empty for non-returning write statements.
    - `.keys()`: Returns the same projected column names as a `list[str]`.
    - `.mappings()`: Dictionary mapping views (`result.mappings().all()`).
    - `.scalars()`: Single-column scalar extraction (`result.scalars().all()`).
    - `.all()` / `.fetchall()`: All result records.
    - `.first()` / `.fetchone()`: First record or None.
    - `.to_polars()`: Streaming Polars DataFrame export.
    - `.to_arrow()`: PyArrow Table export.
    - `.nodes`: Extracted graph nodes from the live session records.
    - `.edges`: Extracted graph edges/relationships from the live session records.
    - `.show(**kwargs)` / `.explore(**kwargs)`: Interactive GraphViewer visualizer.
    """

    def __init__(
        self,
        records: list[dict[str, Any]] | None = None,
        statement: str = "",
        query: Query | CompiledQuery | None = None,
        dialect: str = "cypher",
        stream: Any = None,
        summary: Any = None,
        columns: Sequence[str] | None = None,
        column_hints: Any = None,
        last_bookmark: str | None = None,
        parameters: dict[str, Any] | None = None,
        dry_run: bool = False,
        validated: bool = False,
        row_count: int | None = None,
        _hidden_columns: Sequence[str] | frozenset[str] | None = None,
    ) -> None:
        hidden_set = frozenset(str(c) for c in (_hidden_columns or ()))
        self._hidden_columns: frozenset[str] = hidden_set
        self._stream = stream
        self._summary = summary
        self._statement = statement
        self._query = query
        self._dialect = dialect
        self._last_bookmark = last_bookmark
        self._parameters: dict[str, Any] = dict(parameters) if parameters is not None else {}
        self._dry_run = bool(dry_run)
        self._validated = bool(validated)
        self._row_count_hint = row_count
        self._nodes: list[dict[str, Any]] | None = None
        self._edges: list[dict[str, Any]] | None = None
        self._cached_df: pl.DataFrame | None = None
        self._cached_table: pa.Table | None = None
        self._column_hints = (
            column_hints if column_hints is not None else getattr(records, "column_hints", None)
        )

        if columns is not None:
            raw_columns: tuple[str, ...] = tuple(str(col) for col in columns)
        elif records is not None:
            record_cols = getattr(records, "columns", None)
            if record_cols is not None:
                raw_columns = tuple(str(col) for col in record_cols)
            else:
                raw_columns = _infer_record_columns(records)
        elif stream is not None and hasattr(stream, "columns"):
            raw_columns = tuple(str(col) for col in stream.columns)
        elif summary is not None and hasattr(summary, "columns"):
            raw_columns = tuple(str(col) for col in summary.columns)
        else:
            raw_columns = ()
        if hidden_set:
            self._columns = tuple(col for col in raw_columns if col not in hidden_set)
        else:
            self._columns = raw_columns

        if records is not None:
            clean_records = (
                _strip_hidden_records(records, hidden_set) if hidden_set else list(records)
            )
            self._records: list[dict[str, Any]] | None = clean_records
            super().__init__(clean_records)
        else:
            self._records = None
            super().__init__()

    def _without_hidden_columns(self, hidden: frozenset[str]) -> ExecutionResult:
        """Returns a user-visible view of this ExecutionResult excluding ``hidden``."""
        if not hidden:
            return self
        recs = self._ensure_records()
        return ExecutionResult(
            records=_strip_hidden_records(recs, hidden),
            statement=self._statement,
            query=self._query,
            dialect=self._dialect,
            summary=self._summary,
            columns=tuple(c for c in self._columns if c not in hidden),
            column_hints=self._column_hints,
            last_bookmark=self._last_bookmark,
            parameters=self._parameters,
            dry_run=self._dry_run,
            validated=self._validated,
        )

    def _ensure_records(self) -> list[dict[str, Any]]:
        """Lazily materializes Python dictionaries from stream or cached DataFrame if not yet loaded."""
        ensure_unique_columns(self._columns)
        if self._records is None:
            if self._stream is not None and hasattr(self._stream, "to_dicts"):
                raw_dicts = self._stream.to_dicts()
                self._records = (
                    _strip_hidden_records(raw_dicts, self._hidden_columns)
                    if self._hidden_columns
                    else raw_dicts
                )
            elif self._cached_df is not None:
                self._records = self._cached_df.to_dicts()
            elif self._cached_table is not None:
                self._records = self._cached_table.to_pylist()
            else:
                self._records = []

            if super().__len__() > 0:
                super().clear()
            super().extend(self._records)
        return self._records

    def __len__(self) -> int:
        if self._records is not None:
            return len(self._records)
        if self._row_count_hint is not None:
            return self._row_count_hint
        if self._cached_df is not None:
            return self._cached_df.height
        if self._cached_table is not None:
            return self._cached_table.num_rows
        if self._stream is not None and hasattr(self._stream, "num_rows"):
            return int(self._stream.num_rows)
        return super().__len__()

    def __iter__(self) -> Iterator[dict[str, Any]]:
        return iter(self._ensure_records())

    def __getitem__(self, index: Any) -> Any:
        self._ensure_records()
        return super().__getitem__(index)

    def __bool__(self) -> bool:
        return len(self) > 0

    def __repr__(self) -> str:
        self._ensure_records()
        return super().__repr__()

    def __contains__(self, item: Any) -> bool:
        self._ensure_records()
        return super().__contains__(item)

    @property
    def records(self) -> list[dict[str, Any]]:
        """Returns all result records as a list of dictionaries."""
        return self._ensure_records()

    @property
    def stream(self) -> Any:
        """The underlying ArrowStream if executed via the native Rust network engine."""
        return self._stream

    @property
    def nodes_created(self) -> int:
        """Number of graph nodes created by the query."""
        return getattr(self._summary, "nodes_created", 0)

    @property
    def nodes_deleted(self) -> int:
        """Number of graph nodes deleted by the query."""
        return getattr(self._summary, "nodes_deleted", 0)

    @property
    def relationships_created(self) -> int:
        """Number of graph relationships created by the query."""
        return getattr(self._summary, "relationships_created", 0)

    @property
    def relationships_deleted(self) -> int:
        """Number of graph relationships deleted by the query."""
        return getattr(self._summary, "relationships_deleted", 0)

    @property
    def properties_set(self) -> int:
        """Number of properties set or updated by the query."""
        return getattr(self._summary, "properties_set", 0)

    @property
    def execution_time_ms(self) -> int:
        """Total server-side query planning and execution duration in milliseconds."""
        return getattr(self._summary, "execution_time_ms", 0)

    @property
    def summary(self) -> Any:
        """Execution summary metrics and server notifications for this result."""
        return self._summary if self._summary is not None else QuerySummary()

    @property
    def statement(self) -> str:
        """The executed Cypher, GQL, or SQL query statement string."""
        return self._statement

    @property
    def dialect(self) -> str:
        """The active query dialect for this result."""
        return self._dialect

    @property
    def last_bookmark(self) -> str | None:
        """Causal bookmark returned by the server for this execution, when available."""
        return self._last_bookmark

    @property
    def parameters(self) -> dict[str, Any]:
        """Copy of the serialized parameters prepared for this execution."""
        return dict(self._parameters)

    @property
    def dry_run(self) -> bool:
        """Whether this result was produced by a ``dry_run=True`` simulation without network I/O."""
        return self._dry_run

    @property
    def validated(self) -> bool:
        """Whether governance parsed this input during a dry run.

        ``False`` for raw statement strings and compiled queries without mutation
        metadata, which are not parsed client-side; wire-level enforcement still
        applies to a real run.
        """
        return self._validated

    @property
    def columns(self) -> tuple[str, ...]:
        """Read-only tuple of projected column names in projection order.

        Populated from driver metadata (or the native Arrow schema) even when
        zero rows are returned, and empty ``()`` for write statements without a
        ``RETURN`` / ``RETURNING`` clause.
        """
        return self._columns

    def keys(self) -> list[str]:
        """Returns the projected column names in projection order as a list."""
        return list(self._columns)

    def mappings(self) -> MappingsResult:
        """Provides an SQLAlchemy-style dictionary mapping view over the result rows."""
        return MappingsResult(self._ensure_records(), columns=self._columns)

    def scalars(self) -> ScalarsResult:
        """Provides an SQLAlchemy-style single-column scalar extraction view."""
        return ScalarsResult(self._ensure_records())

    def all(self) -> list[dict[str, Any]]:
        """Returns all result records as a list of dictionaries."""
        return list(self._ensure_records())

    def fetchall(self) -> list[dict[str, Any]]:
        """Synonym for `.all()`."""
        return self.all()

    def first(self) -> dict[str, Any] | None:
        """Returns the first record as a dictionary, or None if empty."""
        records = self._ensure_records()
        return records[0] if records else None

    def fetchone(self) -> dict[str, Any] | None:
        """Synonym for `.first()`."""
        return self.first()

    def to_polars(self) -> pl.DataFrame:
        """Exports the result records into a Polars DataFrame.

        When running on the native network backend, streams Arrow C data directly
        into Polars without intermediate Python dict allocation.
        """
        ensure_unique_columns(self._columns)
        if self._cached_df is not None:
            return self._cached_df

        if self._cached_table is not None:
            df = arrow_table_to_polars(self._cached_table)
            self._cached_df = df
            return df

        if self._stream is not None and not getattr(self._stream, "is_consumed", False):
            try:
                tbl = _drop_hidden_arrow(_stream_to_arrow(self._stream), self._hidden_columns)
                self._cached_table = tbl
                df = arrow_table_to_polars(tbl)
                self._cached_df = df
                return df
            except Exception:
                pass

        df = arrow_table_to_polars(self.to_arrow())
        self._cached_df = df
        return df

    def to_arrow(self) -> pa.Table:
        """Exports the result records into an Apache Arrow Table.

        When running on the native network backend, streams Arrow C data directly
        into PyArrow without intermediate Python dict allocation.
        """
        if self._cached_table is not None:
            return self._cached_table

        if self._stream is not None and not getattr(self._stream, "is_consumed", False):
            try:
                tbl = _drop_hidden_arrow(_stream_to_arrow(self._stream), self._hidden_columns)
                self._cached_table = tbl
                return tbl
            except Exception:
                pass

        if self._records is None and self._cached_df is not None:
            tbl = self._cached_df.to_arrow()
            self._cached_table = tbl
            return tbl

        # Arrow keeps every column, including repeated names, so avoid the
        # dictionary-only duplicate check when materializing records here.
        records = self._records if self._records is not None else self._ensure_records()
        tbl = records_to_arrow(
            records,
            columns=self._columns,
            column_hints=self._column_hints,
        )
        self._cached_table = tbl
        return tbl

    def iter_batches(
        self,
        batch_size: int = 10_000,
        as_format: str = "dicts",
    ) -> Iterator[Any]:
        """Slices the already-materialized execution result into chunks of `batch_size` rows.

        The query has already run and its rows are fully materialized when this
        method is called, so the chunks are views over that result and do not
        reduce peak memory. For constant-memory, pull-based streaming from the
        database, use `Session.stream()` / `AsyncSession.stream()` (or
        `Transaction.stream()`), which pulls bounded `fetch_size`-row batches
        and releases the connection on close or exhaustion.

        Parameters
        ----------
        batch_size : int, default 10,000
            Maximum number of rows per yielded batch chunk.
        as_format : str, default "dicts"
            Format of each yielded batch:
            - `"dicts"`: yields a `list[dict[str, Any]]` chunk of at most `batch_size` rows.
            - `"polars"`: yields a `polars.DataFrame` chunk of at most `batch_size` rows.
            - `"arrow"`: yields a `pyarrow.RecordBatch` or `pyarrow.Table` chunk.
            - `"stream"`: yields an `ArrowStream` slice capsule.

        Yields:
        ------
        Iterator[Any]
            Successive chunks of the result set.
        """
        chunk_size = max(1, batch_size)
        if as_format == "dicts":
            ensure_unique_columns(self._columns)
            records = self._ensure_records()
            for offset in range(0, len(records), chunk_size):
                yield records[offset : offset + chunk_size]
            return

        # 1. Native Rust ArrowStream backend
        if (
            self._stream is not None
            and hasattr(self._stream, "iter_batches")
            and not getattr(self._stream, "is_consumed", False)
        ):
            stream_chunks = self._stream.iter_batches(chunk_size)
            for chunk in stream_chunks:
                if as_format == "polars":
                    import polars as pl

                    yield _drop_hidden_polars(pl.DataFrame(chunk), self._hidden_columns)
                elif as_format == "arrow":
                    import pyarrow as pa

                    reader = pa.RecordBatchReader.from_stream(chunk)
                    batch = reader.read_next_batch()
                    if self._hidden_columns:
                        keep = [
                            name for name in batch.schema.names if name not in self._hidden_columns
                        ]
                        if len(keep) < len(batch.schema.names):
                            batch = batch.select(keep)
                    yield batch
                elif as_format == "stream":
                    yield chunk
                else:
                    raise ValueError(
                        f"Unsupported batch format: '{as_format}'. Supported formats: 'dicts', 'polars', 'arrow', 'stream'"
                    )
            return

        # 2. Cached PyArrow Table backend (preferred over Polars so Arrow
        # field types and Voyager metadata survive an earlier to_polars()).
        if self._cached_table is not None:
            total_rows = self._cached_table.num_rows
            offset = 0
            while offset < total_rows:
                length = min(chunk_size, total_rows - offset)
                sliced_table = self._cached_table.slice(offset, length)
                offset += length
                if as_format == "arrow":
                    yield sliced_table
                elif as_format == "polars":
                    import polars as pl

                    yield pl.DataFrame(sliced_table)
                elif as_format == "stream":
                    yield sliced_table
                else:
                    raise ValueError(f"Unsupported batch format: '{as_format}'")
            return

        # 3. Cached Polars DataFrame backend
        if self._cached_df is not None:
            total_rows = self._cached_df.height
            offset = 0
            while offset < total_rows:
                length = min(chunk_size, total_rows - offset)
                sliced_df = self._cached_df.slice(offset, length)
                offset += length
                if as_format == "polars":
                    yield sliced_df
                elif as_format == "arrow":
                    yield sliced_df.to_arrow()
                elif as_format == "stream":
                    yield sliced_df.to_arrow()
                else:
                    raise ValueError(f"Unsupported batch format: '{as_format}'")
            return

        # 4. Fallback: Python records list
        records = self._ensure_records()
        total_rows = len(records)
        offset = 0
        while offset < total_rows:
            chunk = records[offset : offset + chunk_size]
            offset += chunk_size
            if as_format == "dicts":
                yield chunk
            elif as_format == "polars":
                yield arrow_table_to_polars(
                    records_to_arrow(
                        chunk,
                        columns=self._columns,
                        column_hints=self._column_hints,
                    )
                )
            elif as_format in ("arrow", "stream"):
                yield records_to_arrow(
                    chunk,
                    columns=self._columns,
                    column_hints=self._column_hints,
                )
            else:
                raise ValueError(f"Unsupported batch format: '{as_format}'")

    def to_networkx(
        self,
        directed: bool = True,
        multigraph: bool = False,
        node_id_attr: str = "id",
        node_attrs: Sequence[str] | None = None,
        edge_attrs: Sequence[str] | None = None,
        edge_label_attr: str = "type",
        source_col: str | None = None,
        target_col: str | None = None,
        node_only: bool = False,
    ) -> Any:
        """Exports the query execution result into a NetworkX graph.

        Args:
            directed: Whether to create a directed graph (`DiGraph` / `MultiDiGraph`). Default True.
            multigraph: Whether to allow parallel edges between node pairs (`MultiGraph` / `MultiDiGraph`). Default False.
            node_id_attr: Name of the property representing the node's unique ID. Default "id".
            node_attrs: Optional explicit list of node attribute names to include. None preserves all properties.
            edge_attrs: Optional explicit list of edge attribute names to include. None preserves all properties.
            edge_label_attr: Attribute name under which the relationship type/label is stored on edges. Default "type".
            source_col: Explicit source node column name when converting from tabular/flat records.
                Pass empty string ("") to disable automatic edge heuristic detection.
            target_col: Explicit target node column name when converting from tabular/flat records.
                Pass empty string ("") to disable automatic edge heuristic detection.
            node_only: Whether to extract only nodes, ignoring edges. Disables automatic tabular
                edge heuristic detection when True. Default False.

        Returns:
            A NetworkX Graph (Graph, DiGraph, MultiGraph, or MultiDiGraph).

        Note:
            Node and edge attributes may contain rich objects (such as Point).
            Serializers like `write_graphml` or GEXF require primitive types and will
            require filtering or converting non-primitive attributes prior to serialization.
        """
        from voyager_ogm.analytics import to_networkx

        return to_networkx(
            self,
            directed=directed,
            multigraph=multigraph,
            node_id_attr=node_id_attr,
            node_attrs=node_attrs,
            edge_attrs=edge_attrs,
            edge_label_attr=edge_label_attr,
            source_col=source_col,
            target_col=target_col,
            node_only=node_only,
        )

    def to_graph(self) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
        """Extracts live graph nodes, relationships, and reconstructed paths from result records."""
        if self._nodes is not None and self._edges is not None:
            return self._nodes, self._edges

        from voyager_ogm.viewer import extract_graph_entities_from_records

        self._nodes, self._edges = extract_graph_entities_from_records(
            records=self._ensure_records(),
            statement=self._statement,
            query=self._query,
        )
        return self._nodes, self._edges

    @property
    def nodes(self) -> list[dict[str, Any]]:
        """List of graph nodes extracted from the executed result records."""
        nodes, _ = self.to_graph()
        return nodes

    @property
    def edges(self) -> list[dict[str, Any]]:
        """List of graph edges/relationships extracted from the executed result records."""
        _, edges = self.to_graph()
        return edges

    def show(self, **kwargs: Any) -> Any:
        """Visualizes the live executed query results in an interactive GraphViewer widget."""
        from voyager_ogm.viewer import GraphViewer

        nodes, edges = self.to_graph()
        return GraphViewer(
            nodes=nodes,
            edges=edges,
            records=self._ensure_records(),
            query_statement=self._statement,
            default_view="graph" if edges or nodes else "table",
            **kwargs,
        )

    def explore(self, **kwargs: Any) -> Any:
        """Synonym for `.show()`."""
        return self.show(**kwargs)


def _safe_redacted_exc_message(exc: BaseException, *, redact_dsn: bool = False) -> str:
    """Returns a credential-redacted message for ``exc`` without failing on broken ``__str__``."""
    raw, _ = _safe_exc_str(exc)
    if redact_dsn:
        return _redact_connection_credentials(raw)
    return _redact_uri_credentials(raw)


_NON_TRANSPORT_ERROR_CODES: frozenset[str] = frozenset(
    {
        "UNSUPPORTED_DIALECT",
        "UNSUPPORTED_FEATURE",
        "UNKNOWN_NODE_LABEL",
        "UNKNOWN_RELATIONSHIP_TYPE",
        "PROPERTY_TYPE_MISMATCH",
        "INCOMPATIBLE_ENDPOINTS",
        "UNKNOWN_PROPERTY",
        "UNIQUE_VIOLATION",
        "NOT_NULL_VIOLATION",
        "UNKNOWN_DATABASE",
        "UNKNOWN_FUNCTION",
        "UNSUPPORTED_TOPOLOGY_VERSION",
        "INVALID_CLAUSE",
        "INVALID_SPEC",
        "INVALID_NODE_HANDLE",
        "MISSING_FIELD",
        "AST_INVARIANT_VIOLATION",
        "EMISSION_ERROR",
        "CLAIMED_SIZE_EXCEEDS_BUFFER",
        "MISSING_COORDINATES",
        "INVALID_URI",
        "MISSING_CREDENTIALS",
        "EXECUTION_ERROR",
        "ARROW_ERROR",
        "TRANSACTION_ERROR",
        "SCHEMA_ERROR",
        "INVALID_PATH",
        "INTERNAL_ERROR",
        "SCHEMA_VALIDATION_ERROR",
        "FIELD_CONSTRAINT_ERROR",
        "DUCKDB_MULTISTATEMENT_PARAMS",
        "RECURSION_DEPTH_EXCEEDED",
        "FORKED_PROCESS_HANDLE",
        "POOL_EXHAUSTED",
        "CANCELLED",
        "UNSUPPORTED_OPTION",
        "READ_ONLY_VIOLATION",
        "READ_ONLY_UNSUPPORTED",
        "DESTRUCTIVE_OPERATION_BLOCKED",
        "POSTGRES_PGQ_UNAVAILABLE",
        "INVALID_INPUT",
        "UNTERMINATED_QUERY_TEXT",
    }
)


def _native_code_is_semantic(native_code: str) -> bool:
    """Classifies a native SQLSTATE or Neo4j status as a non-transport query error."""
    if native_code.startswith("Neo.ClientError."):
        return True
    return len(native_code) == 5 and not (
        native_code.startswith(("08", "53")) or native_code in ("57P01", "57P02", "57P03")
    )


def _native_code_from_voyager_error(exc: VoyagerError) -> str | None:
    """Returns the native server code attached to a coded Voyager error, if any."""
    ctx = getattr(exc, "context", None)
    native_code = ctx.get("native_code") if isinstance(ctx, dict) else None
    if isinstance(native_code, str) and native_code:
        return native_code
    return extract_native_error_code(exc)


_NATIVE_CODE_FIRST_ERROR_CODES: frozenset[str] = frozenset({"EXECUTION_ERROR", "PROTOCOL_ERROR"})


def _is_query_semantic_error(exc: Exception) -> bool:
    """Checks if the exception represents a query syntax, semantic, or constraint error.

    In async web servers, semantic query errors must NEVER trigger permanent backend degradation,
    as they are query-specific defects that would fail identically across all drivers.
    Delegates to coded Voyager diagnostics, SQLSTATE/Neo4j native codes, and voyager-drivers.
    A native code attached to an execution/protocol error is authoritative: connection-class
    codes are transport failures even when the high-level diagnostic code is generic.
    """
    from voyager_ogm._voyager_rs import NativeCircuitRouter

    if isinstance(exc, VoyagerError):
        code = getattr(exc, "code", None)
        if code in _NATIVE_CODE_FIRST_ERROR_CODES:
            native_code = _native_code_from_voyager_error(exc)
            if native_code is not None:
                return _native_code_is_semantic(native_code)
        if code in _NON_TRANSPORT_ERROR_CODES:
            return True

    # Driver exceptions carry their server code in `sqlstate`, `pgcode`, `diag.sqlstate`,
    # or a Neo4j `code` attribute even when their message text is opaque.
    native_code = extract_native_error_code(exc)
    if native_code is not None and _native_code_is_semantic(native_code):
        return True

    raw, _ = _safe_exc_str(exc)
    if NativeCircuitRouter.is_semantic_error(raw):
        return True
    return "division by zero" in raw.lower()


def _is_pool_exhausted(exc: Exception) -> bool:
    """Checks whether ``exc`` is a native connection-pool exhaustion error."""
    raw, _ = _safe_exc_str(exc)
    return "pool exhausted" in raw.lower()


_DUCKDB_MULTISTATEMENT_PARAMS_MARKER = (
    "prepared parameters are only supported for the last statement"
)


def _classify_fallback_bridge_error(exc: Exception) -> str:
    """Maps a Python bridge driver exception onto a registered diagnostic code via Rust."""
    from voyager_ogm._voyager_rs import NativeCircuitRouter

    mro_names = [cls.__name__ for cls in type(exc).__mro__]
    raw_msg, _ = _safe_exc_str(exc)
    native_code = extract_native_error_code(exc)
    exc_code = getattr(exc, "code", None)
    exc_code_str = exc_code if isinstance(exc_code, str) and exc_code else None
    return NativeCircuitRouter.classify_exception(mro_names, raw_msg, native_code, exc_code_str)


def _merge_runtime_parameters(
    compiled_params: dict[str, Any],
    runtime_params: Mapping[str, Any] | None,
) -> dict[str, Any]:
    """Merges runtime parameters over compiled ones, warning on key collisions.

    Shared by session execution and :meth:`voyager_ogm.query.CompiledQuery.for_psycopg`,
    so a direct psycopg caller gets the same values and the same override rule as
    ``Session.execute(compiled, parameters)``.
    """
    validate_runtime_parameter_keys(runtime_params)
    if not runtime_params:
        # The compiled parameter dict is never mutated by execution, so reuse
        # it instead of copying on every query of a CompiledQuery.
        return compiled_params
    collisions = set(runtime_params.keys()) & set(compiled_params.keys())
    if collisions:
        collision_keys = sorted(collisions)
        emit_warning(
            "RUNTIME_PARAM_KEY_COLLISION",
            f"Runtime parameter key collision detected: {collision_keys}; "
            "runtime values will override compiled parameters",
            category=VoyagerQueryWarning,
            cause="Both the compiled query and runtime params defined the same key",
            fix="Use distinct parameter names in runtime params",
            stacklevel=None,
        )
        logger.warning(
            "Runtime parameter key collision detected: %s. Runtime values will override compiled parameters.",
            collision_keys,
        )
    return {**compiled_params, **runtime_params}


class _SessionBase:
    """Shared query preparation, identity mapping, and plan compilation base class.

    Provides non-I/O primitives for synchronous and asynchronous sessions.
    """

    def __init__(
        self,
        bridge: Any = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        backend: str = "auto",
        pool_size: int = 10,
        acquire_timeout: float | None = None,
        is_async: bool = False,
        circuit_cooldown_seconds: float = 30.0,
        circuit_failure_threshold: int = 1,
        fallback: str | None = None,
        graph_name: str | None = None,
        install_duckpgq: bool = False,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool = False,
        protected: bool = False,
        allow_destructive: bool = False,
    ) -> None:
        default_db, default_timeout, default_meta, default_bookmarks = validate_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        self._default_database = default_db
        self._default_timeout = default_timeout
        self._default_tx_metadata = default_meta
        self._default_bookmarks = default_bookmarks
        self._read_only = bool(read_only)
        self._protected = bool(protected)
        self._allow_destructive = bool(allow_destructive)
        self._hooks: list[_HookEntry] = []
        self._has_no_default_options = (
            default_db is None
            and default_timeout is None
            and default_meta is None
            and default_bookmarks is None
        )
        cfg = get_config()
        uri_dialect = (
            _default_dialect_for_uri(bridge)
            if dialect is None and isinstance(bridge, str)
            else None
        )
        self._dialect = dialect or uri_dialect or cfg.default_dialect
        self._dialect_explicit = dialect is not None
        self._install_duckpgq = install_duckpgq
        self._enable_identity_map = (
            cfg.enable_identity_map if enable_identity_map is None else enable_identity_map
        )

        if isinstance(optimize, str):
            opt_str = optimize.strip().lower()
            if opt_str in ("none", "off", "false", "0"):
                self._optimize = False
                self._optimization_level = "none"
            else:
                self._optimize = True
                self._optimization_level = opt_str
        elif isinstance(optimize, bool):
            self._optimize = optimize
            self._optimization_level = optimization_level or cfg.optimization_level
        else:
            self._optimize = cfg.optimize
            self._optimization_level = optimization_level or cfg.optimization_level

        self._requested_backend = backend.lower() if isinstance(backend, str) else "auto"
        self._parsed_uri: ParsedUri | None = (
            _parse_uri_or_none(bridge) if isinstance(bridge, str) else None
        )
        self._uri_scheme: str | None = (
            self._parsed_uri.scheme
            if self._parsed_uri is not None
            else (_uri_scheme(bridge) if isinstance(bridge, str) else None)
        )
        self._acquire_timeout = acquire_timeout
        self._native_client: Any = None
        self._circuit_cooldown_seconds = circuit_cooldown_seconds
        self._circuit_failure_threshold = circuit_failure_threshold

        from voyager_ogm._voyager_rs import NativeCircuitRouter

        self._circuit_router = NativeCircuitRouter(
            failure_threshold=circuit_failure_threshold,
            cooldown_seconds=circuit_cooldown_seconds,
        )

        self._bridge: Any = None
        self._bridge_is_placeholder: bool = False
        self._server_product: str | None = None
        self._server_version: str | None = None
        self._server_module_version: str | None = None
        self._server_product_probed: bool = False
        self._last_probe_error: str | None = None

        # Check if bridge was passed directly as a NativeClient instance or test double
        is_native_candidate = (
            self._requested_backend in ("native", "auto")
            and (
                hasattr(bridge, "execute") and hasattr(bridge, "execute_sync")
                if is_async
                else hasattr(bridge, "execute_sync")
            )
            and not isinstance(bridge, (DatabaseBridge, AsyncDatabaseBridge))
        )
        is_embedded_auto_uri = (
            self._requested_backend == "auto" and self._uri_scheme in _EMBEDDED_URI_SCHEMES
        )

        if is_native_candidate:
            if self._read_only and not bool(getattr(bridge, "read_only", False)):
                raise VoyagerError(
                    "Cannot enforce read_only=True on a caller-supplied native client that is not read-only; "
                    "pass a URI or a client created with NativeClient.connect_read_only(...)",
                    code="READ_ONLY_UNSUPPORTED",
                    context={"layer": "construction", "handle": "native_client"},
                )
            self._native_client = bridge
            # A caller-supplied native client keeps a mock bridge so health and
            # explicit fallback checks still work, matching previous behaviour.
            # It is a plumbing placeholder, never a server-product source.
            self._bridge = AsyncMockBridge() if is_async else MockBridge()
            self._bridge_is_placeholder = True
        elif (
            self._requested_backend in ("native", "auto")
            and isinstance(bridge, str)
            and self._uri_scheme != "mock"
            and not is_embedded_auto_uri
        ):
            if fallback == "mock":
                try:
                    self._native_client = self._create_native_client(
                        bridge, pool_size, graph_name, acquire_timeout
                    )
                except Exception:
                    pass
                self._bridge = AsyncMockBridge() if is_async else MockBridge()
                self._bridge_is_placeholder = self._native_client is not None
            else:
                native_init_err: RuntimeError | None = None
                try:
                    self._native_client = self._create_native_client(
                        bridge, pool_size, graph_name, acquire_timeout
                    )
                except Exception as e:
                    if self._requested_backend == "native":
                        code = (
                            e.code
                            if isinstance(e, VoyagerError) and isinstance(e.code, str)
                            else _classify_fallback_bridge_error(e)
                        )
                        ctx = (
                            dict(e.context)
                            if isinstance(e, VoyagerError) and isinstance(e.context, dict)
                            else {}
                        )
                        ctx.setdefault("backend", "native")
                        native_init_err = VoyagerRuntimeError(
                            f"Failed to initialize native backend: {_safe_redacted_exc_message(e, redact_dsn=True)}",
                            code=code,
                            context=ctx,
                            docs_url=(
                                getattr(e, "docs_url", None)
                                if isinstance(e, VoyagerError)
                                else None
                            ),
                            path=getattr(e, "path", None) if isinstance(e, VoyagerError) else None,
                        )
                        cause_exc = _redact_exception(e, redact_dsn=True)
                        native_init_err.__cause__ = cause_exc
                        if cause_exc is not e:
                            native_init_err.__suppress_context__ = True
                    else:
                        self._circuit_router.trip()
                if native_init_err is not None:
                    raise native_init_err from native_init_err.__cause__

                if self._requested_backend == "native":
                    # A native-only session has no bridge: bridge-only
                    # features raise a clear error instead of opening an
                    # unused connection.
                    self._bridge = None
                else:
                    self._bridge = self._create_wrapped_bridge(
                        bridge,
                        is_async=is_async,
                        graph_name=graph_name,
                        read_only=self._read_only,
                        dialect=self._bridge_dialect_for_create(bridge),
                    )
        elif self._requested_backend == "native":
            raise ValueError(
                f"Native backend requires a valid URI string, got: {type(bridge).__name__}"
            )
        elif bridge is None:
            if is_async:
                async_mock_bridge = AsyncMockBridge()
                if graph_name is not None:
                    async_mock_bridge.sync_mock.graph_name = graph_name
                self._bridge = async_mock_bridge
            else:
                mock_bridge = MockBridge()
                if graph_name is not None:
                    mock_bridge.graph_name = graph_name
                self._bridge = mock_bridge
        else:
            if isinstance(bridge, (DatabaseBridge, AsyncDatabaseBridge)) and (
                self._dialect_explicit and graph_name is not None
            ):
                validate_graph_name(graph_name, dialect=self._dialect)
                bridge_dialect = getattr(bridge, "dialect", None)
                if (
                    isinstance(bridge_dialect, str)
                    and bridge_dialect.strip()
                    and _bridge_dialects_conflict(bridge_dialect, self._dialect)
                ):
                    try:
                        validate_graph_name(graph_name, dialect=bridge_dialect)
                    except VoyagerInputValueError as exc:
                        raise VoyagerInputValueError(
                            f"Graph name {graph_name!r} is invalid for existing bridge dialect "
                            f"{bridge_dialect!r} (session dialect {self._dialect!r}): {exc}",
                            code="INVALID_INPUT",
                            context={
                                "dialect": self._dialect,
                                "bridge_dialect": bridge_dialect,
                                "graph_name": graph_name,
                            },
                        ) from exc
            wrap_remote = isinstance(bridge, str) and self._uri_scheme not in _EMBEDDED_URI_SCHEMES
            self._bridge = self._create_wrapped_bridge(
                bridge,
                is_async=is_async,
                fallback=fallback,
                graph_name=graph_name,
                wrap_errors=wrap_remote,
                read_only=self._read_only,
                dialect=self._bridge_dialect_for_create(bridge),
            )

        if self._read_only and self._bridge is not None:
            # Caller-supplied bridges are never mutated: accept them only when they
            # were already constructed read-only. The mock sandbox touches no
            # database, so it needs no wire-level mode.
            if not isinstance(self._bridge, (MockBridge, AsyncMockBridge)) and not bool(
                getattr(self._bridge, "read_only", False)
            ):
                raise VoyagerError(
                    "Cannot enforce read_only=True on a caller-supplied bridge that is not read-only; "
                    "pass a URI or a bridge constructed with read_only=True",
                    code="READ_ONLY_UNSUPPORTED",
                    context={"layer": "construction", "handle": "bridge"},
                )

        self._node_identity_map: weakref.WeakValueDictionary[tuple[object, ...], Node] = (
            weakref.WeakValueDictionary()
        )
        self._node_pk_index: weakref.WeakValueDictionary[tuple[str, str, object], Node] = (
            weakref.WeakValueDictionary()
        )
        self._rel_identity_map: weakref.WeakValueDictionary[tuple[object, ...], Relationship] = (
            weakref.WeakValueDictionary()
        )
        self._dirty_nodes: set[Node] = set()
        self._dirty_rels: set[Relationship] = set()
        # Explicit register() calls stay flushable even when the identity map is
        # disabled. This registry supports writes only and holds strong references
        # until flush/close/clear, so a temporarily constructed entity that is not
        # assigned by the caller still reaches the database.
        # Lookups and instance deduplication still require the identity map.
        self._flush_registrations: dict[tuple[object, ...], Any] = {}
        self._pending_relationships: list[Any] = []
        self._last_relationship_results: list[ExecutionResult] = []
        self._is_async = is_async
        self._tx_token: int = next(_SESSION_TX_COUNTER)
        self._active_stream_count = 0
        self._stream_count_lock = threading.Lock()
        self._open_streams: weakref.WeakSet[Any] = weakref.WeakSet()
        self._bridge_tx_lock = threading.Lock()
        self._bridge_tx_owner: Any = None
        self._async_begin_locks: weakref.WeakKeyDictionary[
            asyncio.AbstractEventLoop, asyncio.Lock
        ] = weakref.WeakKeyDictionary()
        self._async_begin_locks_guard = threading.Lock()
        self._creator_task_txs: dict[int, weakref.ref[Any]] = {}
        self._active_cancels: list[Any] = []
        self._active_cancels_lock = threading.Lock()
        self._native_client_is_rs = _RsNativeClient is not None and isinstance(
            self._native_client, _RsNativeClient
        )

        self._is_explicit_mock = (
            bridge is None
            or fallback == "mock"
            or self._uri_scheme == "mock"
            or isinstance(bridge, (MockBridge, AsyncMockBridge))
        )

        bridge_read_only = getattr(self._bridge, "read_only", False)
        if isinstance(bridge_read_only, bool) and bridge_read_only:
            self._read_only = True
        native_read_only = getattr(self._native_client, "read_only", False)
        if isinstance(native_read_only, bool) and native_read_only:
            self._read_only = True

        if dialect is None:
            bridge_dialect = getattr(self._bridge, "dialect", None)
            if isinstance(bridge_dialect, str) and bridge_dialect:
                self._dialect = bridge_dialect
            elif isinstance(self._bridge, (DuckDbBridge, AsyncDuckDbBridge)):
                self._dialect = "duck_pgq"

        # Single source of truth for graph name:
        # 1. Explicit graph_name parameter passed to Session / AsyncSession.
        # 2. Configured graph_name on the underlying bridge (if any), or URI selector.
        # 3. Default "age_graph" if the dialect is Apache AGE ("age", "apache_age", "postgres_age").
        # 4. Otherwise None.
        uri_graph = _graph_name_from_uri(bridge) if isinstance(bridge, str) else None
        resolved_graph = (
            graph_name if graph_name is not None else getattr(self._bridge, "graph_name", None)
        )
        if resolved_graph is None:
            resolved_graph = uri_graph
        if resolved_graph is None and self._dialect in ("age", "apache_age", "postgres_age"):
            resolved_graph = "age_graph"

        if (self._dialect or "").lower() in ("duckpgq", "duck_pgq") and isinstance(
            self._bridge, (DuckDbBridge, AsyncDuckDbBridge)
        ):
            # The bridge loads DuckPGQ lazily, before the first SQL/PGQ statement
            # (GRAPH_TABLE, CREATE PROPERTY GRAPH), so a session that only runs
            # plain SQL never needs the extension. Pass on the install opt-in.
            if self._install_duckpgq:
                self._bridge.set_install_duckpgq(True)

        # FalkorDB/Redis graph keys are sent as RESP arguments, not interpolated
        # into SQL, so both the native and bridge paths accept names (such as
        # percent-decoded paths with spaces) that the AGE/DuckPGQ identifier
        # guard would reject.
        skip_graph_identifier_check = self._uri_scheme in _NATIVE_KEY_VALUE_GRAPH_SCHEMES
        if resolved_graph is not None and not skip_graph_identifier_check:
            validate_graph_name(resolved_graph, dialect=self._dialect)

        self._graph_name = resolved_graph
        self._closed: bool = False
        native_uri = getattr(self._native_client, "uri", None)
        if isinstance(native_uri, str) and (
            "://" in native_uri or _parse_uri_or_none(native_uri) is not None
        ):
            context_uri: str | None = native_uri
        elif self._parsed_uri is not None:
            context_uri = self._parsed_uri.raw
        elif isinstance(bridge, str) and "://" in bridge:
            context_uri = bridge
        else:
            bridge_uri = getattr(bridge, "uri", None)
            context_uri = (
                bridge_uri
                if isinstance(bridge_uri, str)
                and ("://" in bridge_uri or _parse_uri_or_none(bridge_uri) is not None)
                else None
            )
        bridge_database = getattr(self._bridge, "database", None)
        if not isinstance(bridge_database, str) or not bridge_database:
            bridge_database = None
        context_database = (
            self._default_database
            if self._default_database is not None
            else (
                self._parsed_uri.database
                if self._parsed_uri is not None and self._parsed_uri.protocol != "redis"
                else bridge_database
            )
        )
        self._context = SessionContext(
            dialect=self._dialect,
            database=context_database,
            graph_name=self._graph_name,
            read_only=self._read_only,
            protected=self._protected,
            allow_destructive=self._allow_destructive,
            uri=context_uri,
        )

    @property
    def context(self) -> SessionContext:
        """Returns the immutable session configuration context."""
        return self._context

    @property
    def _active_transaction(self) -> Any:
        """Returns the active transaction bound to the current task or thread."""
        tx = _ACTIVE_TRANSACTIONS.get().get(self._tx_token)
        if tx is not None and getattr(tx, "_released", False):
            self._active_transaction = None
            return None
        return tx

    @_active_transaction.setter
    def _active_transaction(self, value: Any) -> None:
        """Binds or clears the active transaction for the current task or thread."""
        current = _ACTIVE_TRANSACTIONS.get()
        if value is None:
            if self._tx_token not in current:
                return
            updated = dict(current)
            updated.pop(self._tx_token, None)
            _ACTIVE_TRANSACTIONS.set(MappingProxyType(updated) if updated else _EMPTY_TRANSACTIONS)
            return
        updated = dict(current)
        updated[self._tx_token] = value
        _ACTIVE_TRANSACTIONS.set(MappingProxyType(updated))

    def _format_tx_result(
        self,
        tx: Any,
        tx_result: Any,
        statement: str,
        query: Query | CompiledQuery | None,
        parameters: dict[str, Any] | None = None,
        *,
        columns: tuple[str, ...] | None = None,
        _hidden_columns: frozenset[str] = frozenset(),
    ) -> ExecutionResult:
        """Wraps a raw transaction execution result into an ExecutionResult."""
        if tx.backend == "native":
            return self._native_execution_result(
                tx_result,
                statement,
                query,
                parameters=parameters,
                _hidden_columns=_hidden_columns,
            )
        summary = getattr(tx_result, "summary", None)
        _log_query_notifications(summary)
        return ExecutionResult(
            records=tx_result,
            statement=statement,
            query=query,
            dialect=self._dialect,
            columns=_bridge_fallback_columns(tx_result, columns),
            summary=summary,
            parameters=parameters,
            _hidden_columns=_hidden_columns,
        )

    @property
    def graph_name(self) -> str | None:
        """The active graph name configured for this session (single source of truth)."""
        return self._graph_name

    def _wants_apache_age(self, graph_name: str | None = None) -> bool:
        """Returns whether the native PostgreSQL connection must run Apache AGE setup."""
        dialect = (self._dialect or "").lower()
        if dialect in ("age", "apache_age", "postgres_age"):
            return True
        if graph_name is None:
            return False
        return dialect not in ("sql_pgq", "duckpgq", "duck_pgq", "iso_gql")

    def _create_native_client(
        self,
        uri: str,
        pool_size: int,
        graph_name: str | None,
        acquire_timeout: float | None,
    ) -> Any:
        """Builds a native client, enabling wire-level read-only mode when the session asks for it."""
        from voyager_ogm._voyager_rs import NativeClient

        age = self._wants_apache_age(graph_name)
        if self._read_only:
            return NativeClient.connect_read_only(
                uri,
                max_size=pool_size,
                age=age,
                acquire_timeout=acquire_timeout,
                graph_name=graph_name,
            )
        if graph_name is not None:
            connect_with_graph_name = getattr(NativeClient, "connect_with_graph_name", None)
            if callable(connect_with_graph_name):
                return connect_with_graph_name(
                    uri,
                    graph_name,
                    min_idle=1,
                    max_size=pool_size,
                    age=age,
                    acquire_timeout=acquire_timeout,
                )
            return NativeClient(
                uri,
                min_idle=1,
                max_size=pool_size,
                age=age,
                acquire_timeout=acquire_timeout,
            )
        return NativeClient(
            uri,
            min_idle=1,
            max_size=pool_size,
            age=age,
            acquire_timeout=acquire_timeout,
        )

    def _require_bridge(self, feature: str) -> Any:
        """Returns the driver bridge or explains why a native-only session has none.

        ``backend="native"`` sessions execute through the native Rust client and do
        not build a Python driver bridge, so bridge-only features must fail with a
        clear error instead of an ``AttributeError`` on ``None``.
        """
        if self._bridge is None:
            raise RuntimeError(
                f"{feature} requires a driver bridge, but this session was created with "
                'backend="native" and has no bridge. Use backend="auto" or pass a bridge '
                "to use bridge-only features."
            )
        return self._bridge

    def _native_execution_result(
        self,
        result: Any,
        statement: str,
        query: Query | CompiledQuery | None,
        *,
        parameters: dict[str, Any] | None = None,
        _hidden_columns: frozenset[str] = frozenset(),
    ) -> ExecutionResult:
        """Builds an ExecutionResult from a native result, decoding AGE values."""
        stream = getattr(result, "stream", None)
        stream_cols = getattr(stream, "columns", None)
        columns = stream_cols if stream_cols is not None else getattr(result, "columns", None)
        last_bookmark = getattr(result, "last_bookmark", None)
        summary = getattr(result, "summary", None)
        if getattr(result, "has_notifications", True):
            _log_query_notifications(summary)
        if bool(getattr(result, "has_age_columns", False)):
            dicts = result.to_dicts()
            age_hints = (
                {str(col): AgeColumnHint() for col in columns} if columns is not None else None
            )
            return ExecutionResult(
                records=dicts,
                statement=statement,
                query=query,
                dialect=self._dialect,
                summary=summary,
                columns=columns,
                column_hints=age_hints,
                last_bookmark=last_bookmark,
                parameters=parameters,
                _hidden_columns=_hidden_columns,
            )
        return ExecutionResult(
            records=None,
            statement=statement,
            query=query,
            dialect=self._dialect,
            stream=stream,
            summary=summary,
            columns=columns,
            last_bookmark=last_bookmark,
            parameters=parameters,
            _hidden_columns=_hidden_columns,
        )

    @property
    def circuit_router(self) -> Any:
        """The native CircuitRouter managing backend routing, error classification, and failover."""
        return self._circuit_router

    @property
    def backend(self) -> Literal["native", "bridge"]:
        """The active query execution backend ('native' or 'bridge')."""
        if self._native_client is None or self._requested_backend == "bridge":
            return "bridge"
        return "native" if self._circuit_router.state == "closed" else "bridge"

    @property
    def consecutive_native_failures(self) -> int:
        """Number of consecutive native execution failures tracked by the circuit router."""
        return self._circuit_router.consecutive_failures

    def reset_backend(self) -> None:
        """Resets the active backend back to native if NativeClient is available.

        Allows web servers and health probes to restore high-throughput native
        execution after transient network connectivity issues resolve.
        """
        if self._native_client is not None and self._requested_backend in ("native", "auto"):
            self._circuit_router.reset()

    def _record_native_success(self) -> None:
        """Records successful native query execution, restoring native backend if previously downgraded."""
        was_degraded = self._circuit_router.state != "closed"
        self._circuit_router.record_success()
        if was_degraded:
            logger.info("Native execution backend recovered. Restored active backend to 'native'.")

    def _record_native_failure(self, exc: Exception) -> None:
        """Records a native transport failure under backend='auto', logging and opening the circuit."""
        if self._requested_backend != "auto":
            return
        if _is_query_semantic_error(exc) or _is_pool_exhausted(exc):
            return
        was_closed = self._circuit_router.state == "closed"
        self._circuit_router.record_failure(True)
        redacted_msg = _safe_redacted_exc_message(exc, redact_dsn=True)
        if was_closed:
            logger.warning(
                "Native backend execution failed: %s. Falling back to bridge backend.",
                redacted_msg,
            )
        else:
            logger.debug(
                "Native re-enablement probe failed: %s. Remaining on bridge backend.",
                redacted_msg,
            )

    def _build_native_fallback_unavailable_error(
        self, exc: Exception, *, operation: str = "execution"
    ) -> RuntimeError:
        """Builds a redacted ``RuntimeError`` when native execution fails without a real driver."""
        err = RuntimeError(
            f"Native backend {operation} failed: {_safe_redacted_exc_message(exc, redact_dsn=True)}. "
            "No official database driver available for fallback."
        )
        cause_exc = _redact_exception(exc, redact_dsn=True)
        err.__cause__ = cause_exc
        if cause_exc is not exc:
            err.__suppress_context__ = True
        return err

    def _engine_name_for_uri(self) -> str | None:
        """Resolves the canonical registry engine name from the session's URI scheme."""
        scheme = self._uri_scheme or ""
        dialect = (self._dialect or "").lower()
        if scheme.startswith("memgraph"):
            return "memgraph"
        if scheme.startswith(("bolt", "neo4j")):
            return "memgraph" if dialect == "memgraph" else "neo4j"
        if scheme.startswith("age"):
            return "age"
        if scheme.startswith(("postgresql", "postgres")):
            return "age" if dialect in ("age", "apache_age", "postgres_age") else "postgres"
        if scheme.startswith("valkey"):
            return "valkey"
        if scheme.startswith("redis"):
            return "redis"
        if scheme.startswith("falkor"):
            return "falkordb"
        if scheme == "duckdb":
            return "duckdb"
        if scheme in ("relate", "relatedb"):
            return "relate"
        return None

    def _fallback_engine_name(self, bridge: Any) -> str | None:
        """Resolves the canonical registry engine name for a fallback bridge."""
        uri_engine = self._engine_name_for_uri()
        if uri_engine is not None:
            return uri_engine
        cls_name = type(bridge).__name__
        dialect = (self._dialect or "").lower()
        if cls_name in ("Neo4jBoltBridge", "AsyncNeo4jBoltBridge"):
            bridge_engine = getattr(bridge, "engine", None)
            if dialect == "memgraph" or (
                isinstance(bridge_engine, str) and bridge_engine.lower() == "memgraph"
            ):
                return "memgraph"
            return "neo4j"
        if cls_name in ("PostgresBridge", "AsyncPostgresBridge"):
            return "age" if dialect in ("age", "apache_age", "postgres_age") else "postgres"
        if cls_name in ("FalkorDBBridge", "AsyncFalkorDBBridge"):
            return "falkordb"
        if cls_name in ("DuckDbBridge", "AsyncDuckDbBridge"):
            return "duckdb"
        if cls_name in ("RelateBridge", "AsyncRelateBridge"):
            return "relate"
        return None

    def _prepare_constructor_bridge_error(self, exc: Exception) -> VoyagerError | None:
        """Builds a coded `VoyagerError` for a remote constructor failure, or ``None``."""
        if isinstance(
            exc,
            (
                VoyagerError,
                ImportError,
                VoyagerInputValueError,
                TypeError,
                StopIteration,
                StopAsyncIteration,
            ),
        ):
            return None
        if self._uri_scheme in _EMBEDDED_URI_SCHEMES:
            return None
        if isinstance(exc, ValueError):
            return wrap_driver_error(
                exc,
                code="INVALID_URI",
                engine=self._engine_name_for_uri(),
                backend="bridge",
                redact_dsn=True,
            )
        return wrap_driver_error(
            exc,
            code=_classify_fallback_bridge_error(exc),
            engine=self._engine_name_for_uri(),
            backend="bridge",
            redact_dsn=True,
        )

    def _bridge_dialect_for_create(self, bridge: Any) -> str | None:
        """Selects the dialect argument forwarded to ``create_bridge`` for ``bridge``.

        Explicit ``Session(..., dialect=...)`` overrides are forwarded only when
        meaningful for the bridge target: AGE or SQL/PGQ aliases for
        ``postgresql://``-family URIs and raw ``psycopg`` connections (other
        query dialects such as ``"cypher"`` forward ``None`` so
        ``PostgresBridge`` resolves its own dialect), Bolt/Relate aliases for
        existing Bolt/Relate bridges without a fixed ``.dialect`` attribute, and
        non-empty string dialects for ``mock://`` URIs, ``MockBridge`` /
        ``AsyncMockBridge``, and custom bridges without a fixed ``dialect``
        attribute. Existing bridges with a fixed ``dialect``, fixed-scheme
        URIs, and other raw connections keep their own bridge dialect.
        """
        if not self._dialect_explicit:
            return None
        dialect = self._dialect
        if not isinstance(dialect, str):
            return None
        norm_dialect = dialect.strip().lower()
        if not norm_dialect:
            return None
        if bridge is None or isinstance(bridge, (MockBridge, AsyncMockBridge)):
            return dialect
        if isinstance(bridge, (DatabaseBridge, AsyncDatabaseBridge)):
            bridge_dialect = getattr(bridge, "dialect", None)
            if isinstance(bridge_dialect, str) and bridge_dialect.strip():
                return None
            if isinstance(bridge, (Neo4jBoltBridge, AsyncNeo4jBoltBridge)):
                return dialect if norm_dialect in _BOLT_DIALECT_ALIASES else None
            if isinstance(bridge, (RelateBridge, AsyncRelateBridge)):
                return dialect if norm_dialect in _RELATE_DIALECT_ALIASES else None
            return dialect
        if isinstance(bridge, str):
            scheme = _uri_scheme(bridge)
            if scheme == "mock":
                return dialect
            if scheme in _PG_URI_SCHEMES:
                if norm_dialect in (_AGE_DIALECT_ALIASES | _SQL_PGQ_DIALECT_ALIASES):
                    return dialect
                return None
            return None
        if _is_postgres_conn(bridge):
            if norm_dialect in (_AGE_DIALECT_ALIASES | _SQL_PGQ_DIALECT_ALIASES):
                return dialect
            return None
        return None

    def _create_wrapped_bridge(
        self,
        bridge: Any,
        *,
        is_async: bool,
        fallback: str | None = None,
        graph_name: str | None = None,
        wrap_errors: bool = True,
        read_only: bool = False,
        dialect: str | None = None,
    ) -> Any:
        """Creates a bridge and raises any wrapped constructor error outside ``except``."""
        wrapped_err: VoyagerError | None = None
        try:
            return create_bridge(
                bridge,
                is_async=is_async,
                fallback=fallback,
                graph_name=graph_name,
                read_only=read_only,
                dialect=dialect,
            )
        except Exception as bridge_exc:
            if not wrap_errors:
                raise
            wrapped_err = self._prepare_constructor_bridge_error(bridge_exc)
            if wrapped_err is None:
                raise
        raise wrapped_err from wrapped_err.__cause__

    def _prepare_fallback_bridge_error(
        self, bridge: Any, exc: Exception, statement: str | None = None
    ) -> VoyagerError | None:
        """Builds a coded `VoyagerError` for a fallback driver exception, or ``None``."""
        if isinstance(exc, (VoyagerError, StopIteration, StopAsyncIteration)):
            return None
        if isinstance(bridge, (DuckDbBridge, AsyncDuckDbBridge)) or type(bridge).__name__ in (
            "DuckDbBridgeTransaction",
            "AsyncDuckDbBridgeTransaction",
        ):
            classified = _classify_fallback_bridge_error(exc)
            if classified == "READ_ONLY_VIOLATION":
                return wrap_driver_error(
                    exc,
                    code="READ_ONLY_VIOLATION",
                    engine="duckdb",
                    backend="bridge",
                    redact_dsn=True,
                    statement=statement,
                )
            raw_msg, _ = _safe_exc_str(exc)
            if _DUCKDB_MULTISTATEMENT_PARAMS_MARKER in raw_msg.lower():
                return wrap_driver_error(
                    exc,
                    code="DUCKDB_MULTISTATEMENT_PARAMS",
                    message="DuckDB cannot bind parameters outside the last statement of a multi-statement query",
                    cause="DuckDB only supports prepared parameters in the final statement of a multi-statement query string",
                    fix="Split the query into separate execute() calls, or move all bound parameters to the last statement",
                    engine="duckdb",
                    backend="bridge",
                    extra_context={"native_error_type": type(exc).__name__},
                    statement=statement,
                )
            return None
        if isinstance(exc, (TypeError, ValueError)):
            return None
        if self._requested_backend == "bridge":
            classified = _classify_fallback_bridge_error(exc)
            if classified == "READ_ONLY_VIOLATION":
                return wrap_driver_error(
                    exc,
                    code="READ_ONLY_VIOLATION",
                    engine=self._fallback_engine_name(bridge),
                    backend="bridge",
                    redact_dsn=True,
                    statement=statement,
                )
            return wrap_driver_error(
                exc,
                code=_classify_fallback_bridge_error(exc),
                engine=self._fallback_engine_name(bridge),
                backend="bridge",
                redact_dsn=True,
                statement=statement,
            )
        if isinstance(
            bridge,
            (
                RelateBridge,
                AsyncRelateBridge,
                MockBridge,
                AsyncMockBridge,
            ),
        ):
            return None
        classified = _classify_fallback_bridge_error(exc)
        if classified == "READ_ONLY_VIOLATION":
            return wrap_driver_error(
                exc,
                code="READ_ONLY_VIOLATION",
                engine=self._fallback_engine_name(bridge),
                backend="bridge",
                redact_dsn=True,
                statement=statement,
            )
        native_failed = (
            self._circuit_router.state != "closed" or self._circuit_router.consecutive_failures > 0
        )
        if not (
            self._requested_backend == "auto"
            and (self._native_client is not None or native_failed)
            and native_failed
        ):
            return None
        return wrap_driver_error(
            exc,
            code=_classify_fallback_bridge_error(exc),
            engine=self._fallback_engine_name(bridge),
            backend="bridge",
            redact_dsn=True,
            statement=statement,
        )

    def _call_wrapped_fallback(
        self,
        bridge: Any,
        fn: Callable[[], Any],
        *,
        statement: str | None = None,
    ) -> Any:
        """Executes ``fn()`` and raises any wrapped fallback error outside ``except``."""
        wrapped_err: VoyagerError | None = None
        try:
            return fn()
        except Exception as bridge_exc:
            wrapped_err = self._prepare_fallback_bridge_error(bridge, bridge_exc, statement)
            if wrapped_err is None:
                raise
        raise wrapped_err from wrapped_err.__cause__

    async def _acall_wrapped_fallback(
        self,
        bridge: Any,
        fn: Callable[[], Awaitable[Any]],
        *,
        statement: str | None = None,
    ) -> Any:
        """Awaits ``fn()`` and raises any wrapped fallback error outside ``except``."""
        wrapped_err: VoyagerError | None = None
        try:
            return await fn()
        except Exception as bridge_exc:
            wrapped_err = self._prepare_fallback_bridge_error(bridge, bridge_exc, statement)
            if wrapped_err is None:
                raise
        raise wrapped_err from wrapped_err.__cause__

    @property
    def active_stream_count(self) -> int:
        """Number of result streams currently open on this session."""
        with self._stream_count_lock:
            return self._active_stream_count

    def _begin_stream(self) -> None:
        """Records that a result stream now holds a cursor or pooled connection."""
        with self._stream_count_lock:
            self._active_stream_count += 1

    def _end_stream(self) -> None:
        """Records that an open result stream was exhausted, closed, or dropped."""
        with self._stream_count_lock:
            if self._active_stream_count > 0:
                self._active_stream_count -= 1

    def _track_stream(self, stream: Any) -> Any:
        """Registers a weak reference to an open stream for session-close cleanup."""
        with self._stream_count_lock:
            self._open_streams.add(stream)
        return stream

    def _drain_open_streams_snapshot(self) -> list[Any]:
        """Returns a snapshot of currently tracked streams."""
        with self._stream_count_lock:
            return list(self._open_streams)

    def _resolve_call_options(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
        """Merges per-call execution options with session defaults and validates values."""
        if database is None and timeout is None and tx_metadata is None and bookmarks is None:
            if self._has_no_default_options:
                return (None, None, None, None)
            return (
                self._default_database,
                self._default_timeout,
                self._default_tx_metadata,
                self._default_bookmarks,
            )
        db_val = database if database is not None else self._default_database
        to_val = timeout if timeout is not None else self._default_timeout
        meta_val = tx_metadata if tx_metadata is not None else self._default_tx_metadata
        bms_val = bookmarks if bookmarks is not None else self._default_bookmarks
        return validate_call_options(
            database=db_val,
            timeout=to_val,
            tx_metadata=meta_val,
            bookmarks=bms_val,
        )

    def _new_native_cancel(self) -> Any:
        """Allocates and tracks a native `CancelHandle` if using `_voyager_rs`."""
        if _RsCancelHandle is None:
            return None
        handle = _RsCancelHandle()
        with self._active_cancels_lock:
            self._active_cancels.append(handle)
        return handle

    def _release_native_cancel(self, handle: Any) -> None:
        """Removes a tracked `CancelHandle` after completion or cancellation."""
        if handle is None:
            return
        with self._active_cancels_lock:
            try:
                self._active_cancels.remove(handle)
            except ValueError:
                pass

    def _native_option_kwargs(
        self,
        fn: Any,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: Any = None,
        read_only: bool | None = None,
    ) -> dict[str, Any]:
        """Builds native client keyword arguments, omitting unsupported ones on mock stubs."""
        kwargs: dict[str, Any] = {}
        if database is not None:
            kwargs["database"] = database
        if timeout is not None:
            kwargs["timeout"] = timeout
        if tx_metadata is not None:
            kwargs["tx_metadata"] = dict(tx_metadata)
        if bookmarks is not None:
            kwargs["bookmarks"] = list(bookmarks)
        if read_only is True:
            kwargs["read_only"] = True
        if cancel is not None:
            is_rs = _RsNativeClient is not None and isinstance(self._native_client, _RsNativeClient)
            if is_rs:
                kwargs["cancel"] = cancel
            else:
                key = (type(self._native_client), getattr(fn, "__name__", str(fn)))
                supports_cancel = _SUPPORTS_CANCEL_CACHE.get(key)
                if supports_cancel is None:
                    try:
                        sig = inspect.signature(fn)
                        supports_cancel = "cancel" in sig.parameters or any(
                            p.kind == inspect.Parameter.VAR_KEYWORD for p in sig.parameters.values()
                        )
                    except (TypeError, ValueError):
                        supports_cancel = False
                    _SUPPORTS_CANCEL_CACHE[key] = supports_cancel
                if supports_cancel:
                    kwargs["cancel"] = cancel
        return kwargs

    @property
    def database(self) -> str | None:
        """Default target database configured on this session, when any."""
        return self._default_database

    @property
    def timeout(self) -> float | None:
        """Default per-call query timeout in seconds configured on this session, when any."""
        return self._default_timeout

    @property
    def tx_metadata(self) -> dict[str, Any] | None:
        """Copy of the default transaction metadata mapping configured on this session."""
        return dict(self._default_tx_metadata) if self._default_tx_metadata is not None else None

    @property
    def bookmarks(self) -> tuple[str, ...] | None:
        """Default causal bookmarks configured on this session, when any."""
        return self._default_bookmarks

    def cancel(self) -> bool:
        """Cooperatively cancels active native operations, open streams, or active transactions.

        Returns:
            ``True`` if any in-flight handle signaled cancellation, ``False`` otherwise.
        """
        triggered = False
        with self._active_cancels_lock:
            handles = list(self._active_cancels)
        for handle in handles:
            cancel_fn = getattr(handle, "cancel", None)
            if callable(cancel_fn) and cancel_fn():
                triggered = True

        active_tx = self._active_transaction
        if active_tx is not None:
            tx_cancel = getattr(active_tx, "cancel", None)
            if callable(tx_cancel) and tx_cancel():
                triggered = True

        for ref in list(self._creator_task_txs.values()):
            tx = ref()
            if tx is not None and not getattr(tx, "_released", False):
                tx_cancel = getattr(tx, "cancel", None)
                if callable(tx_cancel) and tx_cancel():
                    triggered = True

        for stream in self._drain_open_streams_snapshot():
            if not getattr(stream, "is_closed", True):
                stream_cancel = getattr(stream, "cancel", None)
                if callable(stream_cancel) and stream_cancel():
                    triggered = True

        bridge = self._bridge
        if not triggered and self.backend == "bridge" and bridge is not None:
            bridge_cancel = getattr(bridge, "cancel", None)
            if callable(bridge_cancel):
                if bridge_cancel():
                    triggered = True
            else:
                emit_bridge_cancel_unsupported_warning(_bridge_engine_name(bridge))
        return triggered

    def _get_async_begin_lock(self) -> asyncio.Lock:
        """Returns the per-event-loop lock serializing AsyncTransaction.begin()."""
        loop = asyncio.get_running_loop()
        with self._async_begin_locks_guard:
            lock = self._async_begin_locks.get(loop)
            if lock is None:
                lock = asyncio.Lock()
                self._async_begin_locks[loop] = lock
            return lock

    def _has_creator_tx(self, task_key: int) -> bool:
        """Returns whether an active transaction created in ``task_key`` is still open."""
        ref = self._creator_task_txs.get(task_key)
        if ref is None:
            return False
        tx = ref()
        if tx is None or getattr(tx, "_released", False):
            self._creator_task_txs.pop(task_key, None)
            return False
        return True

    def _set_creator_tx(self, task_key: int, tx: Any) -> None:
        """Records an active transaction against its creator task key."""
        self._creator_task_txs[task_key] = weakref.ref(tx)

    def _release_creator_tx(self, task_key: int, tx: Any) -> None:
        """Clears the creator-task active transaction entry when ``tx`` releases."""
        ref = self._creator_task_txs.get(task_key)
        if ref is None:
            return
        current = ref()
        if current is None or current is tx:
            self._creator_task_txs.pop(task_key, None)

    def _is_single_connection_bridge(self, bridge: Any) -> bool:
        """Returns whether ``bridge`` shares one underlying connection across operations."""
        return bridge is not None and not isinstance(
            bridge, (Neo4jBoltBridge, AsyncNeo4jBoltBridge)
        )

    def _ensure_bridge_not_in_tx(self) -> None:
        """Rejects non-transactional bridge use from another thread/task during a single-connection tx."""
        with self._bridge_tx_lock:
            owner = self._bridge_tx_owner
            if owner is not None and not getattr(owner, "_released", False):
                raise _transaction_error(
                    "Session bridge connection is currently held by an active transaction in another thread or task",
                    backend="bridge",
                )

    def _enrich_pool_exhausted(self, exc: Exception) -> VoyagerError | None:
        """Explains a pool-exhaustion error caused by this session's own open streams.

        Local pool starvation by open user streams is not a server outage: the
        returned error tells the caller how to recover and must be re-raised
        outside the ``except`` block without recording a circuit-router failure
        or falling back to a bridge.
        """
        if not _is_pool_exhausted(exc):
            return None
        count = self.active_stream_count
        if count <= 0:
            return None
        ctx: dict[str, Any] = {"backend": "native"}
        engine = self._engine_name_for_uri()
        if engine is not None:
            ctx["engine"] = engine
        native_code = extract_native_error_code(exc)
        if native_code is not None:
            ctx["native_code"] = native_code
        err = VoyagerError(
            f"{_safe_redacted_exc_message(exc, redact_dsn=True)} ({count} active stream(s) open on this session; "
            "close open streams with a context manager or increase pool max_size)",
            code="POOL_EXHAUSTED",
            context=ctx,
        )
        cause_exc = _redact_exception(exc, redact_dsn=True)
        err.__cause__ = cause_exc
        if cause_exc is not exc:
            err.__suppress_context__ = True
        return err

    def _handle_native_exception(
        self,
        exc: Exception,
        *,
        operation: str = "execution",
        explicit_timeout: bool = False,
    ) -> tuple[VoyagerError | RuntimeError | None, bool]:
        """Handles a native execution error, returning ``(deferred_err, should_reraise)``.

        Callers must re-raise inside the active ``except`` block when
        ``should_reraise`` is ``True``, and raise ``deferred_err`` from
        ``deferred_err.__cause__`` *outside* the ``except`` block so the raw
        unredacted exception is never attached to ``__context__``.
        """
        pool_exhausted = self._enrich_pool_exhausted(exc)
        if pool_exhausted is not None:
            return pool_exhausted, False
        if (
            explicit_timeout
            and isinstance(exc, VoyagerError)
            and getattr(exc, "code", None) == "TIMEOUT"
        ):
            return None, True
        if self._requested_backend == "native" or _is_query_semantic_error(exc):
            return None, True
        if isinstance(self._bridge, (MockBridge, AsyncMockBridge)) and not self._is_explicit_mock:
            return self._build_native_fallback_unavailable_error(exc, operation=operation), False
        self._record_native_failure(exc)
        return None, False

    @property
    def native_client(self) -> Any:
        """Underlying native Rust network client if using the native backend, else None."""
        return self._native_client

    @property
    def identity_map_enabled(self) -> bool:
        """Whether the Identity Map is enabled for this session."""
        return self._enable_identity_map

    @property
    def optimize_enabled(self) -> bool:
        """Whether AST query optimization is enabled for this session."""
        return self._optimize

    @property
    def optimization_level(self) -> str:
        """The active AST optimization level ('none', 'standard', 'aggressive')."""
        return self._optimization_level

    @property
    def dialect(self) -> str:
        """Active dialect for this session."""
        return self._dialect

    @property
    def read_only(self) -> bool:
        """Whether this session enforces read-only governance."""
        return self._read_only

    @property
    def protected(self) -> bool:
        """Whether destructive operations are blocked unless ``allow_destructive=True``."""
        return self._protected

    @property
    def allow_destructive(self) -> bool:
        """Whether destructive operations are explicitly permitted on a protected session."""
        return self._allow_destructive

    def add_hook(
        self,
        before_execute: Callable[[str, dict[str, Any]], Any] | None = None,
        after_execute: Callable[[str, ExecutionResult, float], Any] | None = None,
    ) -> HookHandle:
        """Registers execution lifecycle hooks and returns a removable handle.

        Args:
            before_execute: Callable ``(statement, params) -> Any`` invoked before execution.
                Raising inside this callback blocks query execution and propagates unchanged.
            after_execute: Callable ``(statement, result, duration_ms) -> Any`` invoked after
                execution (including ``dry_run=True``).

        Returns:
            A :class:`HookHandle` whose ``.remove()`` method unregisters these hooks.
        """
        if before_execute is None and after_execute is None:
            raise VoyagerInputValueError(
                "add_hook requires at least one of before_execute or after_execute",
                code="INVALID_INPUT",
            )
        for name, cb in (("before_execute", before_execute), ("after_execute", after_execute)):
            if cb is None:
                continue
            if not callable(cb):
                raise TypeError(f"{name} must be callable or None, got {type(cb).__name__}")
            if not self._is_async and inspect.iscoroutinefunction(cb):
                raise TypeError(
                    f"Synchronous Session.{name} hook cannot be a coroutine function; use AsyncSession"
                )
        entry = _HookEntry(before_execute=before_execute, after_execute=after_execute)
        self._hooks.append(entry)
        return HookHandle(self._hooks, entry)

    def remove_hook(self, handle: HookHandle) -> bool:
        """Unregisters a previously added hook handle."""
        if not isinstance(handle, HookHandle):
            raise TypeError(f"Expected HookHandle, got {type(handle).__name__}")
        return handle.remove()

    def _run_before_hooks_sync(self, statement: str, params: dict[str, Any]) -> None:
        if not self._hooks:
            return
        params_copy = dict(params)
        for entry in list(self._hooks):
            if entry.before_execute is not None:
                entry.before_execute(statement, params_copy)

    def _run_after_hooks_sync(
        self, statement: str, result: ExecutionResult, duration_ms: float
    ) -> None:
        if not self._hooks:
            return
        for entry in list(self._hooks):
            if entry.after_execute is not None:
                entry.after_execute(statement, result, duration_ms)

    async def _run_before_hooks_async(self, statement: str, params: dict[str, Any]) -> None:
        if not self._hooks:
            return
        params_copy = dict(params)
        for entry in list(self._hooks):
            if entry.before_execute is not None:
                maybe_awaitable = entry.before_execute(statement, params_copy)
                if inspect.isawaitable(maybe_awaitable):
                    await maybe_awaitable

    async def _run_after_hooks_async(
        self, statement: str, result: ExecutionResult, duration_ms: float
    ) -> None:
        if not self._hooks:
            return
        for entry in list(self._hooks):
            if entry.after_execute is not None:
                maybe_awaitable = entry.after_execute(statement, result, duration_ms)
                if inspect.isawaitable(maybe_awaitable):
                    await maybe_awaitable

    def _after_hook_result(
        self, result: ExecutionResult, hidden_cols: frozenset[str]
    ) -> ExecutionResult:
        if hidden_cols and any(entry.after_execute is not None for entry in self._hooks):
            return result._without_hidden_columns(hidden_cols)
        return result

    def _check_read_only_write(self, operation: str) -> None:
        if self._read_only:
            raise ReadOnlyViolation(
                f"Cannot execute {operation} on a read-only session",
                code="READ_ONLY_VIOLATION",
                context={"operation": operation, "layer": "client"},
            )

    def _check_destructive_operation(self, operation: str) -> None:
        self._check_read_only_write(operation)
        if self._protected and not self._allow_destructive:
            raise VoyagerError(
                f"Destructive operation ({operation}) is blocked on a protected session; pass allow_destructive=True to permit it",
                code="DESTRUCTIVE_OPERATION_BLOCKED",
                context={"operation": operation, "layer": "client"},
            )

    def _governance_context(
        self,
        *,
        compiled_dialect: str | None = None,
        dialect_override: str | None = None,
        is_compiled_or_query: bool = False,
    ) -> tuple[str, bool, bool, str | None]:
        """Returns ``(target, server_enforced_ro, standard_conforming_strings, engine)``."""
        from voyager_ogm.bridges.falkordb import AsyncFalkorDBBridge, FalkorDBBridge
        from voyager_ogm.bridges.postgres import (
            AsyncPostgresBridge,
            PostgresBridge,
            _pg_standard_conforming_strings,
        )

        bridge = self._bridge
        effective_dialect = dialect_override or compiled_dialect or self._dialect
        resolved_target = governance_target_for_dialect(effective_dialect)

        if isinstance(bridge, (PostgresBridge, AsyncPostgresBridge)):
            sync_pg = bridge.sync_bridge if isinstance(bridge, AsyncPostgresBridge) else bridge
            engine = sync_pg._pg_engine_name()
            pg_target = "age" if engine == "age" or resolved_target == "age" else "postgres_pgq"
            scs = _pg_standard_conforming_strings(getattr(sync_pg, "conn", None))
            return pg_target, True, scs, engine

        if isinstance(bridge, (DuckDbBridge, AsyncDuckDbBridge)):
            return "duck_pgq", False, True, "duckdb"

        if isinstance(bridge, (FalkorDBBridge, AsyncFalkorDBBridge)):
            return "cypher_falkordb", False, True, "falkordb"

        if isinstance(bridge, (RelateBridge, AsyncRelateBridge)):
            return "cypher_relate", False, True, "relate"

        if isinstance(bridge, (Neo4jBoltBridge, AsyncNeo4jBoltBridge)):
            sync_bolt = getattr(bridge, "sync_bridge", bridge)
            cached = getattr(sync_bolt, "_read_only_policy_cache", None)
            if isinstance(cached, tuple) and len(cached) >= 3:
                bolt_engine, client_check, product = cached[:3]
                prod_lower = product.strip().lower() if isinstance(product, str) else ""
                if prod_lower == "falkordb" or bolt_engine == "falkordb":
                    return "cypher_falkordb", not bool(client_check), True, "falkordb"
                if prod_lower == "memgraph" or bolt_engine == "memgraph":
                    return "cypher_memgraph", not bool(client_check), True, "memgraph"
                if prod_lower == "neo4j":
                    return "cypher_neo4j", not bool(client_check), True, "neo4j"
                return "cypher_bolt_ambiguous", not bool(client_check), True, bolt_engine
            prod_lower = (
                self._server_product.strip().lower()
                if isinstance(self._server_product, str)
                else ""
            )
            if prod_lower == "falkordb":
                return "cypher_falkordb", False, True, "falkordb"
            if prod_lower == "memgraph":
                return "cypher_memgraph", True, True, "memgraph"
            if prod_lower == "neo4j":
                return "cypher_neo4j", True, True, "neo4j"
            return "cypher_bolt_ambiguous", False, True, sync_bolt._engine_name()

        native = self._native_client
        if native is not None and not isinstance(bridge, (MockBridge, AsyncMockBridge)):
            product = self._server_product
            prod_lower = product.strip().lower() if isinstance(product, str) else ""
            if prod_lower == "falkordb":
                return "cypher_falkordb", False, True, "falkordb"
            if prod_lower == "memgraph":
                return "cypher_memgraph", True, True, "memgraph"
            if prod_lower == "neo4j":
                return "cypher_neo4j", True, True, "neo4j"
            if self._native_client_is_rs:
                if resolved_target in ("postgres_pgq", "age"):
                    scs = True
                    fn = getattr(native, "standard_conforming_strings", None)
                    if callable(fn):
                        try:
                            scs = bool(fn())
                        except Exception:
                            scs = True
                    engine_name = "age" if resolved_target == "age" else "postgres"
                    return resolved_target, True, scs, engine_name
                if self._targets_falkordb():
                    return "cypher_falkordb", False, True, "falkordb"
                if resolved_target == "cypher_neo4j" and getattr(self, "_uri_scheme", None) in (
                    "bolt",
                    "bolt+s",
                    "bolt+ssc",
                    "neo4j",
                    "neo4j+s",
                    "neo4j+ssc",
                ):
                    return "cypher_bolt_ambiguous", False, True, None
            if resolved_target is not None:
                return resolved_target, False, True, effective_dialect

        if isinstance(bridge, (MockBridge, AsyncMockBridge)):
            if (
                not is_compiled_or_query
                and dialect_override is None
                and compiled_dialect is None
                and not self._dialect_explicit
            ):
                return "unknown", False, True, None
            return resolved_target or "unknown", False, True, None

        return resolved_target or "unknown", False, True, effective_dialect

    def _should_probe_bolt_ro_product(
        self,
        query_or_statement: Query | CompiledQuery | str,
        statement: str,
    ) -> bool:
        """Whether an ambiguous Bolt read-only check should probe server product first."""
        if isinstance(query_or_statement, Query) and query_or_statement.has_mutations():
            return False
        if (
            isinstance(query_or_statement, CompiledQuery)
            and query_or_statement.contains_mutation is True
        ):
            return False
        from voyager_ogm._voyager_rs import classify_statement_verdict

        verdict = classify_statement_verdict(statement, "cypher_bolt_ambiguous")
        return verdict.get("class") in ("ReadPrefixedWrite", "Procedure", "Unknown")

    def _enforce_prepared_governance(
        self,
        query_or_statement: Query | CompiledQuery | str,
        statement: str,
        parameters: Mapping[str, Any],
        *,
        compiled: CompiledQuery | None = None,
        read_only: bool | None = None,
        dialect_override: str | None = None,
        dry_run: bool = False,
    ) -> None:
        """Evaluates post-merge read-only and protected statement governance."""
        effective_read_only = self._read_only or read_only is True
        protected_block = self._protected and not self._allow_destructive
        if not effective_read_only and not protected_block:
            return

        compiled_dialect = (
            compiled.dialect
            if compiled is not None and isinstance(compiled.dialect, str) and compiled.dialect
            else None
        )
        is_compiled_or_query = isinstance(query_or_statement, (Query, CompiledQuery))
        target, server_enforced_ro, scs, engine = self._governance_context(
            compiled_dialect=compiled_dialect,
            dialect_override=dialect_override,
            is_compiled_or_query=is_compiled_or_query,
        )
        if (
            effective_read_only
            and not dry_run
            and target == "cypher_bolt_ambiguous"
            and not server_enforced_ro
            and not self._server_product_probed
            and not self._is_async
            and not isinstance(self._bridge, (MockBridge, AsyncMockBridge))
            and self._should_probe_bolt_ro_product(query_or_statement, statement)
        ):
            self._probe_server_product_sync()
            if self._server_product_probed:
                target, server_enforced_ro, scs, engine = self._governance_context(
                    compiled_dialect=compiled_dialect,
                    dialect_override=dialect_override,
                    is_compiled_or_query=is_compiled_or_query,
                )

        if isinstance(query_or_statement, Query):
            meta = compiled
            dest_clause = (
                None
                if (meta and meta.destructive_clause == "SET")
                else (meta.destructive_clause if meta else None)
            )
            has_dest = (
                False
                if (meta and meta.destructive_clause == "SET")
                else (meta.contains_destructive_mutation if meta else None)
            )
            enforce_compiled_session_policy(
                statement,
                parameters,
                target=target,
                contains_mutation=meta.contains_mutation if meta else None,
                contains_destructive_mutation=has_dest,
                mutation_clause=meta.mutation_clause if meta else None,
                destructive_clause=dest_clause,
                read_only=effective_read_only,
                protected=self._protected,
                allow_destructive=self._allow_destructive,
                server_enforced_ro=server_enforced_ro,
                standard_conforming_strings=scs,
                engine=engine,
            )
            return

        if isinstance(query_or_statement, CompiledQuery):
            enforce_compiled_session_policy(
                statement,
                parameters,
                target=target,
                contains_mutation=query_or_statement.contains_mutation,
                contains_destructive_mutation=query_or_statement.contains_destructive_mutation,
                mutation_clause=query_or_statement.mutation_clause,
                destructive_clause=query_or_statement.destructive_clause,
                read_only=effective_read_only,
                protected=self._protected,
                allow_destructive=self._allow_destructive,
                server_enforced_ro=server_enforced_ro,
                standard_conforming_strings=scs,
                engine=engine,
            )
            return

        enforce_statement_policy(
            statement,
            target,
            read_only=effective_read_only,
            protected=self._protected,
            allow_destructive=self._allow_destructive,
            server_enforced_ro=server_enforced_ro,
            standard_conforming_strings=scs,
            engine=engine,
            layer="client",
        )

    @staticmethod
    def _validate_bulk_runtime_parameters(plan: Any) -> None:
        """Refuses reserved ``__v`` parameter keys in every bulk batch item."""
        for batch_item in plan:
            validate_runtime_parameter_keys(getattr(batch_item, "parameters", None))

    def _input_validated(self, query_or_statement: Query | CompiledQuery | str) -> bool:
        """Whether governance parsed this input for a dry run."""
        if isinstance(query_or_statement, Query):
            return True
        if isinstance(query_or_statement, CompiledQuery):
            return query_or_statement.contains_mutation is not None
        return False

    def _finish_columnar_hooks_sync(
        self,
        stmt: str,
        params: dict[str, Any],
        result: Any,
        start_time: float,
    ) -> Any:
        """Fires after-execute hooks for a Polars/Arrow result and returns it."""
        raw_columns = (
            getattr(result, "column_names", None) or getattr(result, "columns", None) or ()
        )
        columns = tuple(str(column) for column in raw_columns)
        rows = getattr(result, "height", None)
        if rows is None:
            rows = getattr(result, "num_rows", 0)
        hook_result = ExecutionResult(
            None,
            statement=stmt,
            dialect=self._dialect,
            columns=columns,
            parameters=params,
            row_count=int(rows or 0),
        )
        self._run_after_hooks_sync(stmt, hook_result, (time.perf_counter() - start_time) * 1000.0)
        return result

    async def _finish_columnar_hooks_async(
        self,
        stmt: str,
        params: dict[str, Any],
        result: Any,
        start_time: float,
    ) -> Any:
        """Fires async after-execute hooks for a Polars/Arrow result and returns it."""
        raw_columns = (
            getattr(result, "column_names", None) or getattr(result, "columns", None) or ()
        )
        columns = tuple(str(column) for column in raw_columns)
        rows = getattr(result, "height", None)
        if rows is None:
            rows = getattr(result, "num_rows", 0)
        hook_result = ExecutionResult(
            None,
            statement=stmt,
            dialect=self._dialect,
            columns=columns,
            parameters=params,
            row_count=int(rows or 0),
        )
        await self._run_after_hooks_async(
            stmt, hook_result, (time.perf_counter() - start_time) * 1000.0
        )
        return result

    def _build_bridge_execution_result(
        self,
        raw_records: Any,
        stmt: str,
        params: dict[str, Any],
        q_obj: Query | CompiledQuery | None,
        compiled_cols: tuple[str, ...] | None,
        *,
        hidden_columns: frozenset[str] = frozenset(),
    ) -> ExecutionResult:
        """Builds an ExecutionResult from un-hooked bridge.execute() records."""
        summary = getattr(raw_records, "summary", None)
        _log_query_notifications(summary)
        return ExecutionResult(
            records=raw_records,
            statement=stmt,
            query=q_obj,
            dialect=self._dialect,
            columns=_bridge_fallback_columns(raw_records, compiled_cols),
            summary=summary,
            last_bookmark=getattr(raw_records, "last_bookmark", None),
            parameters=params,
            _hidden_columns=hidden_columns,
        )

    def _hook_result_for_batch(
        self, statement: str, parameters: dict[str, Any], rows: int, *, dry_run: bool = False
    ) -> ExecutionResult:
        """Builds the after-hook result for one bulk batch."""
        return ExecutionResult(
            None,
            statement=statement,
            dialect=self._dialect,
            parameters=parameters,
            row_count=rows,
            dry_run=dry_run,
        )

    @staticmethod
    def _bulk_batch_rows(batch_item: Any) -> int:
        """Returns the number of records carried by one bulk batch."""
        data = batch_item.parameters.get("batch") or batch_item.parameters.get("targets")
        if isinstance(data, (list, tuple)):
            return len(data)
        return 1

    def _check_bulk_governance(self, plan: Any) -> None:
        """Applies read-only and protected guardrails to every bulk-plan statement."""
        self._check_read_only_write("bulk execution")
        if not self._protected or self._allow_destructive:
            return

        statements: list[str] = []
        leading = getattr(plan, "statement", "") or ""
        if leading:
            statements.append(str(leading))
        batch_statements = getattr(plan, "batch_statements", None)
        if batch_statements:
            statements.extend(str(item) for item in batch_statements if item)
        if not statements:
            raise VoyagerError(
                "Cannot determine whether this bulk plan is destructive on a protected session; "
                "pass allow_destructive=True to permit it",
                code="DESTRUCTIVE_OPERATION_BLOCKED",
                context={"layer": "client", "operation": "bulk execution"},
            )

        plan_dialect = getattr(plan, "dialect", None)
        target, server_enforced_ro, scs, engine = self._governance_context(
            compiled_dialect=plan_dialect if isinstance(plan_dialect, str) else None,
            is_compiled_or_query=True,
        )
        plan_mutation = getattr(plan, "contains_mutation", None)
        plan_destructive = getattr(plan, "contains_destructive_mutation", None)
        for index, statement in enumerate(statements):
            if index == 0 and plan_mutation is not None:
                stmt_mutation = bool(plan_mutation)
                stmt_destructive = bool(plan_destructive)
            else:
                stmt_mutation = True
                stmt_destructive = False
            try:
                enforce_compiled_session_policy(
                    statement,
                    {},
                    target=target,
                    contains_mutation=stmt_mutation,
                    contains_destructive_mutation=stmt_destructive,
                    read_only=self._read_only,
                    protected=self._protected,
                    allow_destructive=self._allow_destructive,
                    server_enforced_ro=server_enforced_ro,
                    standard_conforming_strings=scs,
                    engine=engine,
                )
            except VoyagerError as exc:
                if getattr(exc, "code", None) == "DESTRUCTIVE_OPERATION_BLOCKED":
                    exc_ctx = getattr(exc, "context", None)
                    if isinstance(exc_ctx, dict) and exc_ctx.get("clause") == "destructive clause":
                        raise VoyagerError(
                            str(exc),
                            code="DESTRUCTIVE_OPERATION_BLOCKED",
                            context={
                                "layer": "client",
                                "operation": "bulk execution",
                                "statement": statement,
                            },
                        ) from exc
                    self._check_destructive_operation("bulk execution")
                raise

    @property
    def bridge(self) -> Any:
        """Active database bridge."""
        return self._require_bridge("session.bridge")

    def _get_ping_statement(self) -> str:
        """Determines the appropriate liveness probe query for the session's dialect."""
        dialect = (self._dialect or "").lower()
        if "sql" in dialect or "age" in dialect or dialect in ("duckdb", "postgres", "postgresql"):
            return "SELECT 1"
        return "RETURN 1"

    def _compute_health_status(self, is_healthy: bool, latency_ms: float) -> SessionHealth:
        """Calculates structured health and circuit breaker diagnostic metadata.

        Args:
            is_healthy: Whether the active backend responded successfully to the liveness probe.
            latency_ms: Measured round-trip ping latency in milliseconds.

        Returns:
            Diagnostic dictionary reporting status, active backend, circuit state,
            consecutive failure count, remaining cooldown, dialect, and latency.
        """
        circuit_state: Literal["closed", "open", "half_open"]
        raw_state = str(self.circuit_router.state)
        if raw_state == "closed":
            circuit_state = "closed"
        elif raw_state == "half_open":
            circuit_state = "half_open"
        else:
            circuit_state = "open"

        failures = int(self.circuit_router.consecutive_failures)
        rem_sec = self.circuit_router.remaining_cooldown()
        remaining_cooldown_ms: float | int = (
            round(rem_sec * 1000.0, 2) if rem_sec is not None and rem_sec > 0 else 0
        )
        active_backend = self.backend

        status: Literal["healthy", "degraded", "failing"]
        if not is_healthy:
            status = "failing"
        elif circuit_state != "closed":
            status = "degraded"
        elif self._requested_backend == "native" and active_backend != "native":
            status = "degraded"
        else:
            status = "healthy"

        return {
            "status": status,
            "backend": active_backend,
            "circuit_state": circuit_state,
            "consecutive_failures": failures,
            "remaining_cooldown_ms": remaining_cooldown_ms,
            "dialect": self._dialect,
            "latency_ms": latency_ms,
        }

    @staticmethod
    def _resolve_key_field(model: type[Any], key_field: str | None, *, layer: str = "write") -> str:
        """Resolves an explicit key field or the model's declared primary key.

        Args:
            model: Node or Relationship model class.
            key_field: Explicit key property name, or None to auto-detect.
            layer: Write path named in the diagnostic when no key can be resolved.

        Returns:
            The explicit key field, the model's declared primary key property, or
            'id' when the model declares no primary key but does declare an 'id' field.

        Raises:
            VoyagerError: If the model declares neither a primary key nor an 'id' field
                and no explicit ``key_field`` was supplied.
        """
        return _require_write_key_field(model, key_field, layer=layer)

    def _track_transaction_entities(self, *entities: Any) -> None:
        """Snapshots entities before `save()` or `flush()` clears their dirty state.

        Called by every OGM write path so a rollback restores pending writes even
        when the session identity map is disabled and the entity is not registered.
        """
        tx = self._active_transaction
        unit_of_work = getattr(tx, "_unit_of_work", None)
        if unit_of_work is None:
            return
        for entity in entities:
            unit_of_work.track_entity(entity)

    def _graph_scope(self) -> str:
        """Returns the session's active graph namespace for identity-map scoping."""
        return self._graph_name or ""

    @staticmethod
    def _hashable_key(value: object) -> object | None:
        if value is None:
            return None
        if not isinstance(value, Hashable):
            return None
        try:
            hash(value)
        except TypeError:
            return None
        return value

    def _node_storage_and_pk(
        self, node_obj: Node, key_field: str | None = None
    ) -> tuple[str, str | None, object | None]:
        cls = type(node_obj)
        storage_label = getattr(cls, "storage_label", cls.__name__)
        resolved_key = key_field if key_field is not None else _model_identity_key_field(cls)
        raw_val = node_obj.get(resolved_key) if resolved_key is not None else None
        return storage_label, resolved_key, self._hashable_key(raw_val)

    def _node_map_keys(
        self, node_obj: Node, key_field: str | None = None
    ) -> tuple[tuple[object, ...] | None, tuple[str, str, object] | None]:
        storage_label, _resolved_key, pk_val = self._node_storage_and_pk(
            node_obj, key_field=key_field
        )
        graph = self._graph_scope()
        pk_index_key = (graph, storage_label, pk_val) if pk_val is not None else None
        eid = _canonical_element_id(
            getattr(node_obj, "_element_id", None),
            getattr(node_obj, "_raw_id", None),
        )
        if self._targets_falkordb():
            if pk_index_key is not None:
                return ("pk", graph, storage_label, pk_val), pk_index_key
            if eid is not None:
                return ("eid", graph, eid), None
            return None, None
        if eid is not None:
            return ("eid", graph, eid), pk_index_key
        if pk_index_key is not None:
            return ("pk", graph, storage_label, pk_val), pk_index_key
        return None, None

    def _rel_map_key(
        self, rel_obj: Relationship, key_field: str | None = None
    ) -> tuple[object, ...] | None:
        graph = self._graph_scope()
        eid = _canonical_element_id(
            getattr(rel_obj, "_element_id", None),
            getattr(rel_obj, "_raw_id", None),
        )
        pk_field = key_field if key_field is not None else get_primary_key_field(type(rel_obj))
        pk_val = self._hashable_key(rel_obj.get(pk_field)) if pk_field is not None else None
        if self._targets_falkordb():
            if pk_val is not None:
                return ("pk", graph, rel_obj.edge_type, pk_val)
            if eid is not None:
                return ("eid", graph, eid)
            return None
        if eid is not None:
            return ("eid", graph, eid)
        if pk_val is not None:
            return ("pk", graph, rel_obj.edge_type, pk_val)
        return None

    def _falkordb_node_hit_matches(
        self,
        cached: Node,
        incoming_storage_label: str,
        incoming_labels: frozenset[str] | None,
        incoming_pk: object | None,
    ) -> bool:
        cached_cls = type(cached)
        if getattr(cached_cls, "storage_label", cached_cls.__name__) != incoming_storage_label:
            return False
        if incoming_labels is not None and not set(cached_cls.class_labels).issubset(
            incoming_labels
        ):
            return False
        cached_pk_field = _model_identity_key_field(cached_cls)
        cached_pk = (
            self._hashable_key(cached.get(cached_pk_field)) if cached_pk_field is not None else None
        )
        if (cached_pk is not None or incoming_pk is not None) and cached_pk != incoming_pk:
            return False
        return True

    def _falkordb_rel_hit_matches(self, cached: Relationship, incoming: Relationship) -> bool:
        if cached.edge_type != incoming.edge_type:
            return False
        c_start = _canonical_element_id(cached._start_element_id, cached._start_id)
        i_start = _canonical_element_id(incoming._start_element_id, incoming._start_id)
        if c_start is not None and i_start is not None and c_start != i_start:
            return False
        c_end = _canonical_element_id(cached._end_element_id, cached._end_id)
        i_end = _canonical_element_id(incoming._end_element_id, incoming._end_id)
        if c_end is not None and i_end is not None and c_end != i_end:
            return False
        pk_field = get_primary_key_field(type(cached))
        if pk_field is not None and cached.get(pk_field) != incoming.get(pk_field):
            return False
        return True

    def _is_tracked_node(self, node_obj: Node) -> bool:
        if any(candidate is node_obj for candidate in self._node_identity_map.values()):
            return True
        return any(candidate is node_obj for candidate in self._node_pk_index.values())

    def _is_tracked_rel(self, rel_obj: Relationship) -> bool:
        return any(candidate is rel_obj for candidate in self._rel_identity_map.values())

    def _mark_dirty(self, entity: Node | Relationship) -> None:
        if not self._enable_identity_map:
            return
        if isinstance(entity, Node):
            if entity.dirty_fields and self._is_tracked_node(entity):
                self._dirty_nodes.add(entity)
        elif isinstance(entity, Relationship):
            if entity.dirty_fields and self._is_tracked_rel(entity):
                self._dirty_rels.add(entity)

    def _iter_tracked_nodes(self) -> Iterator[Node]:
        seen: set[int] = set()
        for source in (
            self._node_identity_map.values(),
            self._node_pk_index.values(),
            self._dirty_nodes,
            self._flush_registrations.values(),
        ):
            for entity in list(source):
                if isinstance(entity, Node):
                    obj_id = id(entity)
                    if obj_id not in seen:
                        seen.add(obj_id)
                        yield entity

    def _invalidate_loaded_references_to(self, entity: Node | Relationship) -> None:
        for node_obj in self._iter_tracked_nodes():
            cache = getattr(node_obj, "_loaded_relationships", None)
            if not isinstance(cache, dict) or not cache:
                continue
            for attr, entry in list(cache.items()):
                if isinstance(entity, Node):
                    has_target = any(item is entity for item in entry.items)
                    has_edge_target = entry.edges is not None and any(
                        target is entity for target, _ in entry.edges
                    )
                    if has_target or has_edge_target:
                        cache.pop(attr, None)
                elif isinstance(entity, Relationship):
                    if entry.edges is not None and any(edge is entity for _, edge in entry.edges):
                        cache.pop(attr, None)

    def _clear_loaded_relationships(self) -> None:
        for node_obj in self._iter_tracked_nodes():
            cache = getattr(node_obj, "_loaded_relationships", None)
            if isinstance(cache, dict):
                cache.clear()

    def evict(self, entity: Node | Relationship) -> None:
        """Removes a tracked Node or Relationship and its keys from the session identity maps."""
        if isinstance(entity, Node):
            self._invalidate_loaded_references_to(entity)
            cache = getattr(entity, "_loaded_relationships", None)
            if isinstance(cache, dict):
                cache.clear()
            self._dirty_nodes.discard(entity)
            for map_key in [k for k, v in list(self._node_identity_map.items()) if v is entity]:
                self._node_identity_map.pop(map_key, None)
            for pk_key in [k for k, v in list(self._node_pk_index.items()) if v is entity]:
                self._node_pk_index.pop(pk_key, None)
            for reg_key in [k for k, v in list(self._flush_registrations.items()) if v is entity]:
                self._flush_registrations.pop(reg_key, None)
        elif isinstance(entity, Relationship):
            self._invalidate_loaded_references_to(entity)
            self._dirty_rels.discard(entity)
            for map_key in [k for k, v in list(self._rel_identity_map.items()) if v is entity]:
                self._rel_identity_map.pop(map_key, None)
            for reg_key in [k for k, v in list(self._flush_registrations.items()) if v is entity]:
                self._flush_registrations.pop(reg_key, None)

    def _register_node_internal(
        self,
        node_obj: Node,
        *,
        key_field: str | None = None,
        is_clean: bool = False,
        has_loaded_labels: bool = False,
        allow_keyless_eid: bool = False,
        register_for_flush: bool = True,
    ) -> Node:
        if hasattr(node_obj, "_validate_for_save"):
            node_obj._validate_for_save()
        if is_clean and hasattr(node_obj, "clear_dirty"):
            node_obj.clear_dirty()

        if allow_keyless_eid:
            resolved_key_field = (
                key_field if key_field is not None else _model_identity_key_field(type(node_obj))
            )
        else:
            resolved_key_field = self._resolve_key_field(
                type(node_obj), key_field, layer="session.register"
            )
        storage_label, _, key_val = self._node_storage_and_pk(
            node_obj, key_field=resolved_key_field
        )
        primary_map_key, pk_index_key = self._node_map_keys(node_obj, key_field=resolved_key_field)
        if primary_map_key is None:
            if hasattr(node_obj, "_attach_session"):
                node_obj._attach_session(self)
            return node_obj

        if self._enable_identity_map:
            existing: Node | None = self._node_identity_map.get(primary_map_key)
            if existing is None and pk_index_key is not None:
                pk_candidate = self._node_pk_index.get(pk_index_key)
                if pk_candidate is not None and pk_candidate is not node_obj:
                    candidate_eid = _canonical_element_id(
                        getattr(pk_candidate, "_element_id", None),
                        getattr(pk_candidate, "_raw_id", None),
                    )
                    incoming_eid = _canonical_element_id(
                        getattr(node_obj, "_element_id", None),
                        getattr(node_obj, "_raw_id", None),
                    )
                    # Promote only an unsaved PK-keyed node (candidate_eid is None), or
                    # match an incoming unsaved registration (incoming_eid is None).
                    # Distinct persisted nodes with different element IDs never collapse.
                    if candidate_eid is None or incoming_eid is None:
                        if not isinstance(pk_candidate, type(node_obj)):
                            raise VoyagerError(
                                f"Primary key {key_val!r} for storage label '{storage_label}' is "
                                f"already bound to {type(pk_candidate).__name__}, which cannot "
                                f"satisfy {type(node_obj).__name__}. Evict the cached instance "
                                "with session.evict(...) or pass model=... to query the base class.",
                                code="BINDING_CONFLICT",
                                context={
                                    "existing_model": type(pk_candidate).__name__,
                                    "incoming_model": type(node_obj).__name__,
                                    "storage_label": storage_label,
                                },
                            )
                        existing = pk_candidate
                        if (
                            candidate_eid is None
                            and incoming_eid is not None
                            and not self._targets_falkordb()
                        ):
                            old_pk_map_key = (
                                "pk",
                                self._graph_scope(),
                                getattr(type(existing), "storage_label", type(existing).__name__),
                                key_val,
                            )
                            if self._node_identity_map.get(old_pk_map_key) is existing:
                                self._node_identity_map.pop(old_pk_map_key, None)
                            existing._element_id = getattr(node_obj, "_element_id", None)
                            existing._raw_id = getattr(node_obj, "_raw_id", None)
                            self._node_identity_map[("eid", self._graph_scope(), incoming_eid)] = (
                                existing
                            )

            if existing is not None and existing is not node_obj:
                if (
                    self._targets_falkordb()
                    and primary_map_key[0] == "eid"
                    and not self._falkordb_node_hit_matches(
                        existing,
                        storage_label,
                        getattr(node_obj, "_loaded_labels", None),
                        key_val,
                    )
                ):
                    self._node_identity_map.pop(primary_map_key, None)
                    self._dirty_nodes.discard(existing)
                    existing = None

            if existing is not None and existing is not node_obj:
                if not isinstance(existing, type(node_obj)):
                    raise VoyagerError(
                        f"Element identity {primary_map_key!r} is already bound to "
                        f"{type(existing).__name__}, which cannot satisfy "
                        f"{type(node_obj).__name__}. Evict the cached instance with "
                        "session.evict(...) or pass model=... to query the base class.",
                        code="BINDING_CONFLICT",
                        context={
                            "existing_model": type(existing).__name__,
                            "incoming_model": type(node_obj).__name__,
                        },
                    )
                if has_loaded_labels and getattr(node_obj, "_loaded_labels", None) is not None:
                    existing._loaded_labels = node_obj._loaded_labels
                if not is_clean and hasattr(node_obj, "dirty_fields"):
                    for k, v in node_obj.dirty_fields.items():
                        setattr(existing, k, v)
                    if existing.dirty_fields:
                        self._dirty_nodes.add(existing)
                existing._attach_session(self)
                return existing

            self._node_identity_map[primary_map_key] = node_obj
            if pk_index_key is not None:
                self._node_pk_index[pk_index_key] = node_obj
            if not is_clean and getattr(node_obj, "dirty_fields", None):
                self._dirty_nodes.add(node_obj)
        elif register_for_flush:
            reg_key = (type(node_obj), key_val if key_val is not None else primary_map_key)
            self._flush_registrations[reg_key] = node_obj

        if hasattr(node_obj, "_attach_session"):
            node_obj._attach_session(self)
        return node_obj

    def _register_rel_internal(
        self,
        rel_obj: Relationship,
        *,
        key_field: str | None = None,
        is_clean: bool = False,
        raise_if_no_identity: bool = True,
    ) -> Relationship:
        if hasattr(rel_obj, "_validate_for_save"):
            rel_obj._validate_for_save()
        if is_clean:
            rel_obj.clear_dirty()

        rel_key = self._rel_map_key(rel_obj, key_field=key_field)
        if rel_key is None:
            if raise_if_no_identity:
                raise VoyagerError(
                    f"Cannot track {type(rel_obj).__name__} on dialect '{self._dialect}': "
                    "the relationship has neither a native element ID nor a declared "
                    "Field(primary_key=True). Use a graph backend with element IDs or "
                    "declare Field(primary_key=True) on the relationship model.",
                    code="NO_ELEMENT_IDENTITY",
                    context={"model": type(rel_obj).__name__, "dialect": self._dialect},
                )
            rel_obj._attach_session(self)
            return rel_obj

        if self._enable_identity_map:
            existing = self._rel_identity_map.get(rel_key)
            if existing is not None and existing is not rel_obj:
                if (
                    self._targets_falkordb()
                    and rel_key[0] == "eid"
                    and not self._falkordb_rel_hit_matches(existing, rel_obj)
                ):
                    self._rel_identity_map.pop(rel_key, None)
                    self._dirty_rels.discard(existing)
                    existing = None
            if existing is not None and existing is not rel_obj:
                if not is_clean:
                    for k, v in rel_obj.dirty_fields.items():
                        setattr(existing, k, v)
                    if existing.dirty_fields:
                        self._dirty_rels.add(existing)
                existing._attach_session(self)
                return existing
            self._rel_identity_map[rel_key] = rel_obj
            if not is_clean and rel_obj.dirty_fields:
                self._dirty_rels.add(rel_obj)

        rel_obj._attach_session(self)
        return rel_obj

    def register(
        self, node: _ModelT, key_field: str | None = None, is_clean: bool = False
    ) -> _ModelT:
        """Registers a node or relationship instance for tracking.

        For :class:`Node` instances, registration is an explicit request and is
        kept even when the identity map is disabled: :meth:`flush` still writes
        a registered new or modified node with a database MERGE. Only lookups
        and instance deduplication through :meth:`get` / :meth:`get_node`
        require ``enable_identity_map=True``.

        For :class:`Relationship` instances, tracking is in-memory only
        (deduplication in the relationship identity map and ``dirty_fields``
        inspection): :meth:`flush` does not write standalone relationship
        property mutations. Use relationship navigation ``connect()`` /
        ``disconnect()``, :class:`Query`, or :meth:`bulk_create_relationships`
        to persist relationships.

        To create entities without registering first, use ``Query.create(...)``
        or :meth:`bulk_create` / :meth:`bulk_upsert`.

        Args:
            node: Node or Relationship instance to track.
            key_field: Unique primary key property name, given by attribute or
                database property name. Defaults to the model's declared
                `Field(primary_key=True)`, falling back to 'id' for nodes.
            is_clean: Whether to clear dirty fields on the instance being
                registered before registering it. When the identity map already
                holds a different instance with the same identity, that instance
                is returned: with ``is_clean=False`` the incoming instance's
                pending edits are copied onto it; with ``is_clean=True`` it is
                returned unchanged and its own pending edits are kept.

        Returns:
            The registered instance, or an existing tracked instance with the
            same identity when the identity map is enabled.

        Raises:
            VoyagerError: With code ``NO_ELEMENT_IDENTITY`` if registering a
                relationship that lacks both a native element ID and a declared
                ``Field(primary_key=True)``.
        """
        if isinstance(node, Relationship):
            return cast(
                _ModelT,
                self._register_rel_internal(
                    node,
                    key_field=key_field,
                    is_clean=is_clean,
                    raise_if_no_identity=True,
                ),
            )
        if isinstance(node, Node):
            return cast(
                _ModelT,
                self._register_node_internal(
                    node,
                    key_field=key_field,
                    is_clean=is_clean,
                    has_loaded_labels=(getattr(node, "_loaded_labels", None) is not None),
                    allow_keyless_eid=False,
                ),
            )
        node_obj: Any = node
        if hasattr(node_obj, "_validate_for_save"):
            node_obj._validate_for_save()
        if is_clean and hasattr(node_obj, "clear_dirty"):
            node_obj.clear_dirty()
        resolved_key_field = self._resolve_key_field(
            type(node_obj), key_field, layer="session.register"
        )
        key_val = (
            node_obj.get(resolved_key_field)
            if hasattr(node_obj, "get")
            else getattr(node_obj, resolved_key_field, None)
        )
        if key_val is None:
            return node
        self._flush_registrations[(type(node_obj), key_val)] = node_obj
        if hasattr(node_obj, "_attach_session"):
            node_obj._attach_session(self)
        return node

    @overload
    def hydrate(self, entity: GraphNode, *, model: type[_NodeT]) -> _NodeT: ...

    @overload
    def hydrate(self, entity: GraphNode, *, model: None = None) -> Node | GraphNode: ...

    @overload
    def hydrate(self, entity: GraphRelationship, *, model: type[_RelT]) -> _RelT: ...

    @overload
    def hydrate(
        self, entity: GraphRelationship, *, model: None = None
    ) -> Relationship | GraphRelationship: ...

    def hydrate(
        self,
        entity: GraphNode | GraphRelationship,
        *,
        model: type[Node] | type[Relationship] | None = None,
    ) -> Node | GraphNode | Relationship | GraphRelationship:
        """Hydrates a raw :class:`GraphNode` or :class:`GraphRelationship` via schema binding.

        Uses ``SchemaRegistry.resolve_signature`` to bind node label sets to the
        most specific registered :class:`Node` subclass. Ties raise
        :class:`AmbiguousModelError` unless ``model=...`` is explicitly supplied
        as a tie override. Unmapped entities are returned untouched when
        ``model`` is ``None``.

        Args:
            entity: Raw graph node or relationship returned by query execution.
            model: Optional explicit model class override (required to resolve
                ambiguous multi-label ties when no combined subclass exists).

        Returns:
            A hydrated, identity-mapped model instance, or the untouched raw
            entity when no registered model matches and ``model`` is ``None``.
        """
        if isinstance(entity, GraphNode):
            return self._hydrate_graph_node(entity, explicit_model=cast(type[Node] | None, model))
        if isinstance(entity, GraphRelationship):
            return self._hydrate_graph_relationship(
                entity, explicit_model=cast(type[Relationship] | None, model)
            )
        raise TypeError(f"Expected GraphNode or GraphRelationship, got {type(entity).__name__}")

    @staticmethod
    def _resolve_target_node_class(
        labels: frozenset[str] | set[str],
        *,
        requested_model: type[Node] | None = None,
        explicit_model: type[Node] | None = None,
        has_loaded_labels: bool = True,
    ) -> type[Node] | None:
        if explicit_model is not None and (
            not isinstance(explicit_model, type)
            or not issubclass(explicit_model, Node)
            or explicit_model is Node
        ):
            raise TypeError(f"model override must be a Node subclass, got {explicit_model!r}")
        if explicit_model is not None:
            return explicit_model
        if not has_loaded_labels:
            return requested_model
        registry = SchemaRegistry.global_registry()
        binding = registry.resolve_signature(list(labels))
        if binding is None:
            return requested_model
        bound_cls = _resolve_model_by_identity(binding.model_id, binding.name)
        if bound_cls is None or not issubclass(bound_cls, Node):
            return requested_model
        if requested_model is not None and not issubclass(bound_cls, requested_model):
            raise VoyagerError(
                f"Loaded labels {sorted(labels)} resolved to "
                f"{bound_cls.__name__}, which is not a subclass of "
                f"{requested_model.__name__}. Subclass "
                f"{requested_model.__name__}, call "
                f"session.query({bound_cls.__name__}), or use "
                "session.hydrate(node, model=...).",
                code="BINDING_CONFLICT",
                context={
                    "requested_model": requested_model.__name__,
                    "resolved_model": bound_cls.__name__,
                    "labels": sorted(labels),
                },
            )
        return bound_cls

    def _hydrate_resolved_graph_node(
        self,
        entity: GraphNode,
        resolved_cls: type[Node],
        *,
        has_loaded_labels: bool = True,
    ) -> Node:
        instance = resolved_cls.from_graph_node(entity)
        if not has_loaded_labels:
            instance._loaded_labels = None
        instance.clear_dirty()
        if self._enable_identity_map:
            return self._register_node_internal(
                instance,
                key_field=_model_identity_key_field(resolved_cls),
                is_clean=True,
                has_loaded_labels=has_loaded_labels,
                allow_keyless_eid=True,
            )
        instance._attach_session(self)
        return instance

    def _hydrate_graph_node(
        self,
        entity: GraphNode,
        *,
        requested_model: type[Node] | None = None,
        explicit_model: type[Node] | None = None,
        has_loaded_labels: bool = True,
    ) -> Node | GraphNode:
        resolved_cls = self._resolve_target_node_class(
            entity.labels,
            requested_model=requested_model,
            explicit_model=explicit_model,
            has_loaded_labels=has_loaded_labels,
        )
        if resolved_cls is None:
            return entity
        return self._hydrate_resolved_graph_node(
            entity,
            resolved_cls,
            has_loaded_labels=has_loaded_labels,
        )

    def _hydrate_graph_relationship(
        self,
        entity: GraphRelationship,
        *,
        explicit_model: type[Relationship] | None = None,
    ) -> Relationship | GraphRelationship:
        target_cls: type[Relationship] | None = explicit_model
        if target_cls is not None:
            if (
                not isinstance(target_cls, type)
                or not issubclass(target_cls, Relationship)
                or target_cls is Relationship
            ):
                raise TypeError(
                    f"model override must be a Relationship subclass, got {target_cls!r}"
                )
        else:
            registry = SchemaRegistry.global_registry()
            candidates: list[type[Relationship]] = []
            seen: set[type[Relationship]] = set()
            for rel_schema in registry.relationship_schemas():
                if rel_schema.get("type_name") != entity.type:
                    continue
                resolved = _resolve_model_by_identity(
                    rel_schema.get("model_id"), rel_schema.get("name")
                )
                if (
                    resolved is not None
                    and issubclass(resolved, Relationship)
                    and resolved is not Relationship
                    and resolved not in seen
                ):
                    seen.add(resolved)
                    candidates.append(resolved)
            if not candidates:
                return entity
            if len(candidates) > 1:
                names = sorted(c.__name__ for c in candidates)
                raise AmbiguousModelError(
                    f"Relationship type '{entity.type}' matches multiple models: "
                    f"{', '.join(names)}. Pass model=... to session.hydrate() to disambiguate.",
                    code="AMBIGUOUS_MODEL",
                    context={"type": entity.type, "candidates": names},
                )
            target_cls = candidates[0]

        instance = target_cls.from_graph_relationship(entity)
        instance.clear_dirty()
        if self._enable_identity_map:
            return self._register_rel_internal(
                instance,
                is_clean=True,
                raise_if_no_identity=False,
            )
        instance._attach_session(self)
        return instance

    def _stage_relationship(self, operation: Any) -> None:
        """Stages a relationship connect/disconnect operation for the next flush."""
        self._pending_relationships.append(operation)

    @property
    def last_relationship_results(self) -> list[ExecutionResult]:
        """Returns the relationship write results from the most recent flush.

        Relationship writes are executed by :meth:`flush` but reported here
        instead of in the flush return value, which stays a list of
        :class:`BulkExecutionResult` entries, one per model batch.
        """
        return list(self._last_relationship_results)

    def _pending_relationship_snapshot(self) -> list[Any]:
        """Returns a shallow copy of the staged relationship operations."""
        return list(self._pending_relationships)

    def _restore_pending_relationships(self, snapshot: list[Any]) -> None:
        """Restores staged relationship operations from a snapshot."""
        self._pending_relationships = list(snapshot)

    def get_node(self, model: type[_ModelT], key: Any = None, **kwargs: Any) -> _ModelT | None:
        """Retrieves a tracked node instance from the Identity Map if present."""
        if not self._enable_identity_map:
            return None
        if key is None and kwargs:
            key = kwargs.get("id") if "id" in kwargs else next(iter(kwargs.values()))
        hashable_key = self._hashable_key(key)
        if hashable_key is None:
            return None
        storage_label = getattr(model, "storage_label", model.__name__)
        graph = self._graph_scope()
        candidate = self._node_pk_index.get((graph, storage_label, hashable_key))
        if candidate is None:
            candidate = self._node_identity_map.get(("pk", graph, storage_label, hashable_key))
        if candidate is not None and isinstance(candidate, model):
            return cast(_ModelT, candidate)
        return None

    def get(self, model: type[_ModelT], key: Any = None, **kwargs: Any) -> _ModelT | None:
        """Retrieves a tracked node instance from the Identity Map by key or kwargs (e.g. `id="alice_42"`).

        Args:
            model: The Node model class.
            key: Primary key or identity value.
            **kwargs: Named identity key (e.g. `id="alice_42"`).

        Returns:
            Tracked node instance if present in the Identity Map, or None.
        """
        return self.get_node(model, key=key, **kwargs)

    def clear(self) -> None:
        """Clears the Identity Maps, flush registry, loaded-relationship caches and staged relationship writes.

        Staged ``connect()``/``disconnect()`` operations that have not been flushed
        are dropped along with tracked entities.
        """
        self._clear_loaded_relationships()
        self._node_identity_map.clear()
        self._node_pk_index.clear()
        self._rel_identity_map.clear()
        self._dirty_nodes.clear()
        self._dirty_rels.clear()
        self._flush_registrations.clear()
        self._pending_relationships.clear()

    def unit_of_work(self) -> UnitOfWork:
        """Creates an in-memory Unit of Work bound to this session.

        The returned unit of work snapshots all identity-mapped entities at begin and
        at each savepoint. Rolling back restores their in-memory property values and
        removes entities registered inside the unit of work. It only tracks entities
        when the session identity map is enabled.

        Returns:
            An active UnitOfWork with savepoint support.
        """
        if not self._enable_identity_map:
            emit_warning(
                "UNIT_OF_WORK_IDENTITY_MAP_DISABLED",
                "session.unit_of_work() has no effect because the identity map is disabled",
                category=VoyagerTxWarning,
                cause="UnitOfWork only tracks entities stored in the session identity map",
                fix="Keep enable_identity_map=True (default) to track and restore entities",
                stacklevel=3,
            )
        return UnitOfWork(session=self)

    def _prepare_flush_batches(
        self, key_field: str | None = None
    ) -> list[tuple[type[Any], list[Any], BulkIngestionPlan]]:
        """Prepares grouped bulk upsert plans for all dirty registered entities.

        Includes entities tracked by the identity map and entities explicitly
        registered while the identity map is disabled. New entities with dirty
        fields are written with a database MERGE, so ``register()`` followed by
        ``flush()`` creates them.

        Args:
            key_field: Explicit key property name applied to every model, or None
                to use each model's declared primary key (falling back to 'id').
        """
        tracked_by_id: dict[int, Any] = {}
        if self._enable_identity_map:
            for entity in self._dirty_nodes:
                tracked_by_id[id(entity)] = entity
            for entity in list(self._node_identity_map.values()):
                tracked_by_id.setdefault(id(entity), entity)
            for entity in list(self._node_pk_index.values()):
                tracked_by_id.setdefault(id(entity), entity)
        for entity in list(self._flush_registrations.values()):
            if not isinstance(entity, Relationship):
                tracked_by_id.setdefault(id(entity), entity)
        if not tracked_by_id:
            return []

        dirty_by_model: dict[type[Any], list[Any]] = defaultdict(list)
        for node in tracked_by_id.values():
            if hasattr(node, "dirty_fields") and node.dirty_fields:
                dirty_by_model[type(node)].append(node)

        plans: list[tuple[type[Any], list[Any], BulkIngestionPlan]] = []
        for model_cls, nodes in dirty_by_model.items():
            for n in nodes:
                if isinstance(n, Node):
                    _check_stale_model_binding(n)
                if hasattr(n, "_validate_for_save"):
                    n._validate_for_save()
            resolved_key_field = self._resolve_key_field(
                model_cls, key_field, layer="session.flush"
            )
            batch_data: list[dict[str, Any]] = []
            defaulted_records: list[set[str]] = []
            from voyager_ogm.models import _attr_name_for_property

            primary_attr = _attr_name_for_property(model_cls, resolved_key_field)
            for n in nodes:
                record = {k: serialize_param_value(v) for k, v in n.dirty_fields.items()}
                primary_val = (
                    n.get(resolved_key_field)
                    if hasattr(n, "get")
                    else getattr(n, resolved_key_field, None)
                )
                if (
                    primary_val is not None
                    and primary_attr not in record
                    and resolved_key_field not in record
                ):
                    record[resolved_key_field] = serialize_param_value(primary_val)
                batch_data.append(record)
                defaulted_records.append(
                    {k for k in getattr(n, "_defaulted_fields", set()) if k in record}
                )

            if batch_data:
                plan = self.bulk_upsert(
                    model=model_cls,
                    data=batch_data,
                    key_field=resolved_key_field,
                    defaulted_fields=defaulted_records,
                )
                plans.append((model_cls, nodes, plan))
        return plans

    def _compiles_as_cypher(self, dialect: str | None) -> bool:
        """Returns whether the dialect name parses as a Cypher-family dialect."""
        return isinstance(dialect, str) and _dialect_is_cypher_family(dialect)

    def _remember_server_info(self, info: object) -> None:
        """Records a positively identified server product and version from server metadata."""
        if not isinstance(info, ServerInfo):
            return
        product = getattr(info, "product", None)
        if not isinstance(product, str) or not product.strip():
            return
        version = getattr(info, "version", None)
        module_version = getattr(info, "module_version", None)
        self._server_product = product
        self._server_version = version if isinstance(version, str) and version.strip() else None
        self._server_module_version = (
            module_version if isinstance(module_version, str) and module_version.strip() else None
        )
        self._server_product_probed = True
        self._last_probe_error = None

    def _remember_server_info_from(self, source: object) -> None:
        """Caches server metadata exposed by an already-opened result stream or transaction."""
        info = getattr(source, "server_info", None)
        if info is None:
            return
        if callable(info):
            try:
                info = info()
            except Exception:
                return
        self._remember_server_info(info)

    def _adopt_known_server_product(self) -> None:
        """Uses product metadata already known without opening a connection."""
        if self._server_product_probed:
            return
        if not self._bridge_is_placeholder:
            cache = getattr(self._bridge, "_read_only_policy_cache", None)
            if (
                isinstance(cache, tuple)
                and len(cache) >= 3
                and isinstance(cache[2], str)
                and cache[2].strip()
            ):
                self._server_product = cache[2]
                self._server_version = None
                self._server_module_version = None
                self._server_product_probed = True
                self._last_probe_error = None
                return
            cached_info = getattr(self._bridge, "_server_info_cache", None)
            if isinstance(cached_info, ServerInfo):
                self._remember_server_info(cached_info)
                if self._server_product_probed:
                    return
            bridge_engine = getattr(self._bridge, "engine", None)
            if isinstance(bridge_engine, str) and bridge_engine.strip().lower() == "memgraph":
                self._server_product = "Memgraph"
                self._server_version = None
                self._server_module_version = None
                self._server_product_probed = True
                self._last_probe_error = None
                return
        if self._uri_scheme is not None and self._uri_scheme.startswith("memgraph"):
            self._server_product = "Memgraph"
            self._server_version = None
            self._server_module_version = None
            self._server_product_probed = True
            self._last_probe_error = None
            return
        active = self._active_transaction
        if active is not None:
            driver_tx = getattr(active, "_driver_tx", None)
            if driver_tx is not None:
                self._remember_server_info_from(driver_tx)
                if self._server_product_probed:
                    return
                for attr in ("_read_only_product", "server_product"):
                    product = getattr(driver_tx, attr, None)
                    if isinstance(product, str) and product.strip():
                        self._server_product = product
                        self._server_version = None
                        self._server_module_version = None
                        self._server_product_probed = True
                        self._last_probe_error = None
                        return

    def _targets_falkordb(self) -> bool:
        """Returns whether this session targets, or may target, FalkorDB.

        FalkorDB is selected from any of: the URI scheme (including plain
        Redis/Valkey schemes), the session dialect (FalkorDB/Falkor), a detected
        FalkorDB server product, or a detected Redis/Valkey server product.
        """
        if self._uri_scheme in _FALKOR_URI_SCHEMES:
            return True
        if isinstance(self._dialect, str) and _dialect_is_falkordb(self._dialect):
            return True
        if _server_product_is_falkordb(self._server_product):
            return True
        if _server_product_is_redis_or_valkey(self._server_product):
            return True
        if not self._bridge_is_placeholder:
            bridge = self._bridge
            bridge_dialect = getattr(bridge, "dialect", None) if bridge is not None else None
            if isinstance(bridge_dialect, str) and _dialect_is_falkordb(bridge_dialect):
                return True
        return False

    def _active_probe_routes(self) -> tuple[bool, bool]:
        """Returns whether native and bridge probes may acquire a connection now."""
        active = self._active_transaction
        if active is None:
            return True, True
        route = getattr(active, "_route", None)
        if route == "native":
            return False, False
        return route == "bridge", route != "native"

    def _probe_server_product_sync(self, *, refresh: bool = False) -> None:
        """Records the server product without latching probe failures.

        With ``refresh=True`` the module version is re-read from the current
        connection even when the product was already probed; a failed refresh
        clears the cached module version so the guard fails closed.
        """
        if refresh:
            allow_native, allow_bridge = self._active_probe_routes()
            if not allow_native and not allow_bridge:
                active = self._active_transaction
                driver_tx = getattr(active, "_driver_tx", None) if active is not None else None
                if driver_tx is not None:
                    self._remember_server_info_from(driver_tx)
                return
            self._server_module_version = None
        else:
            if self._server_product_probed:
                return
            self._adopt_known_server_product()
            if self._server_product_probed:
                return
            allow_native, allow_bridge = self._active_probe_routes()
        info: object = None
        probe_error: str | None = None
        if (
            allow_native
            and self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        ):
            try:
                info_fn = getattr(self._native_client, "server_info_sync", None)
                if callable(info_fn):
                    res = info_fn()
                    if isinstance(res, ServerInfo):
                        info = res
            except Exception as exc:
                probe_error = type(exc).__name__
                info = None
        if (
            info is None
            and allow_bridge
            and self._bridge is not None
            and not self._bridge_is_placeholder
        ):
            try:
                info_fn = getattr(self._bridge, "server_info", None)
                if callable(info_fn):
                    res = info_fn()
                    if inspect.isawaitable(res):
                        close = getattr(res, "close", None)
                        if callable(close):
                            close()
                        res = None
                    if isinstance(res, ServerInfo):
                        info = res
            except Exception as exc:
                probe_error = type(exc).__name__
                info = None
        if info is not None:
            self._remember_server_info(info)
        if refresh:
            if info is None:
                self._server_module_version = None
            return
        if not self._server_product_probed:
            self._last_probe_error = probe_error or "server metadata did not report a product"

    async def _probe_server_product_async(self, *, refresh: bool = False) -> None:
        """Records the server product without latching probe failures.

        With ``refresh=True`` the module version is re-read from the current
        connection even when the product was already probed; a failed refresh
        clears the cached module version so the guard fails closed.
        """
        if refresh:
            allow_native, allow_bridge = self._active_probe_routes()
            if not allow_native and not allow_bridge:
                active = self._active_transaction
                driver_tx = getattr(active, "_driver_tx", None) if active is not None else None
                if driver_tx is not None:
                    self._remember_server_info_from(driver_tx)
                return
            self._server_module_version = None
        else:
            if self._server_product_probed:
                return
            self._adopt_known_server_product()
            if self._server_product_probed:
                return
            allow_native, allow_bridge = self._active_probe_routes()
        info: object = None
        probe_error: str | None = None
        if (
            allow_native
            and self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        ):
            try:
                info_fn = getattr(self._native_client, "server_info", None)
                if callable(info_fn):
                    res = info_fn()
                    if inspect.isawaitable(res):
                        res = await cast(Awaitable[object], res)
                    if isinstance(res, ServerInfo):
                        info = res
            except Exception as exc:
                probe_error = type(exc).__name__
                info = None
        if (
            info is None
            and allow_bridge
            and self._bridge is not None
            and not self._bridge_is_placeholder
        ):
            try:
                info_fn = getattr(self._bridge, "server_info", None)
                if callable(info_fn):
                    res = info_fn()
                    if inspect.isawaitable(res):
                        res = await cast(Awaitable[object], res)
                    if isinstance(res, ServerInfo):
                        info = res
            except Exception as exc:
                probe_error = type(exc).__name__
                info = None
        if info is not None:
            self._remember_server_info(info)
        if refresh:
            if info is None:
                self._server_module_version = None
            return
        if not self._server_product_probed:
            self._last_probe_error = probe_error or "server metadata did not report a product"

    def _engine_product_unknown_error(self) -> VoyagerError:
        """Returns a fail-closed error when an engine-guarded query's server product is unknown."""
        detail = self._last_probe_error
        reason = f" ({detail})" if detail else ""
        return VoyagerError(
            "cannot verify an engine-guarded query because the server product is unknown; "
            "pass engine= explicitly (for example Query.compile(..., engine='neo4j_community'), "
            "engine='memgraph', or engine='falkordb', engine_version='4.24.0'), pass a "
            "precompiled CompiledQuery or the CLI --engine flag, or check server_info() and retry"
            f"{reason}",
            code="UNSUPPORTED_FEATURE",
            context={"layer": "compile", "reason": "product_unknown"},
        )

    def _query_needs_engine_guard(
        self,
        query: Query,
        target_dialect: str | None,
        *,
        optimize: bool,
        optimization_level: str,
    ) -> bool:
        """Returns whether compiling ``query`` for a detected engine would raise a guard.

        Runs the native guard inspection for both engine targets, which emits no
        statement text and no Python warnings, so a caller can choose the engine
        for one real compile. The FalkorDB inspection uses an unknown version so a
        version-gated construct still triggers the product probe.
        """
        if not self._compiles_as_cypher(target_dialect):
            return False
        return any(
            bool(
                query._native.engine_guard_refuses(
                    dialect=target_dialect or "cypher",
                    graph_name=self._graph_name,
                    optimize=optimize,
                    optimization_level=optimization_level,
                    engine=engine,
                )
            )
            for engine in ("memgraph", "falkordb")
        )

    def _query_compile_settings(self, query: Query) -> tuple[bool, str]:
        """Returns the effective optimize flag and level for a Query."""
        opt = query._optimize if query._optimize is not None else self._optimize
        lvl = (
            query._optimization_level
            if query._optimization_level is not None
            else self._optimization_level
        )
        return opt, lvl

    def _compile_query_for_engine(
        self,
        query: Query,
        target_dialect: str | None,
        *,
        optimize: bool,
        optimization_level: str,
        dry_run: bool,
    ) -> CompiledQuery:
        """Compiles a Query with the detected engine, probing only when a guard applies."""
        dialect = target_dialect or "cypher"

        def compile_with(engine: str | None, engine_version: str | None = None) -> CompiledQuery:
            return query.compile(
                dialect=dialect,
                graph_name=self._graph_name,
                optimize=optimize,
                optimization_level=optimization_level,
                engine=engine,
                engine_version=engine_version,
            )

        def compile_detected() -> CompiledQuery:
            if self._targets_falkordb():
                return compile_with("falkordb", self._server_module_version)
            if _server_product_is_memgraph(self._server_product):
                return compile_with("memgraph")
            return compile_with(None)

        def compile_unprobed() -> CompiledQuery:
            if self._targets_falkordb():
                return compile_with("falkordb", self._server_module_version)
            return compile_with(None)

        if not self._compiles_as_cypher(target_dialect):
            return compile_with(None)
        self._adopt_known_server_product()
        needs_guard = self._query_needs_engine_guard(
            query,
            target_dialect,
            optimize=optimize,
            optimization_level=optimization_level,
        )
        if self._server_product_probed:
            if needs_guard and self._targets_falkordb() and not dry_run and not self._is_async:
                self._probe_server_product_sync(refresh=True)
            return compile_detected()
        if dry_run or not needs_guard:
            return compile_unprobed()
        if self._is_async:
            if self._targets_falkordb():
                return compile_with("falkordb", self._server_module_version)
            raise self._engine_product_unknown_error()
        self._probe_server_product_sync()
        if self._server_product_probed:
            return compile_detected()
        if self._targets_falkordb():
            return compile_with("falkordb", self._server_module_version)
        raise self._engine_product_unknown_error()

    def _needs_async_engine_probe(self, query_or_statement: Query | CompiledQuery | str) -> bool:
        """Returns whether an async session must await product detection or a version refresh."""
        if not isinstance(query_or_statement, Query):
            return False
        if not self._compiles_as_cypher(self._dialect):
            return False
        opt, lvl = self._query_compile_settings(query_or_statement)
        if not self._query_needs_engine_guard(
            query_or_statement, self._dialect, optimize=opt, optimization_level=lvl
        ):
            return False
        if not self._server_product_probed:
            self._adopt_known_server_product()
            if not self._server_product_probed:
                return True
        return self._targets_falkordb()

    async def _ensure_compile_engine_probed(
        self, query_or_statement: Query | CompiledQuery | str, *, dry_run: bool = False
    ) -> None:
        """Probes or refreshes the server product/module version when a guard applies."""
        if (
            self._read_only
            and not dry_run
            and not self._server_product_probed
            and self._compiles_as_cypher(self._dialect)
            and not isinstance(self._bridge, (MockBridge, AsyncMockBridge))
        ):
            self._adopt_known_server_product()
            if not self._server_product_probed:
                probe_stmt = (
                    query_or_statement.statement
                    if isinstance(query_or_statement, CompiledQuery)
                    else (query_or_statement if isinstance(query_or_statement, str) else "")
                )
                target, server_enforced_ro, _, _ = self._governance_context()
                if (
                    target == "cypher_bolt_ambiguous"
                    and not server_enforced_ro
                    and (
                        (
                            isinstance(query_or_statement, Query)
                            and not query_or_statement.has_mutations()
                        )
                        or (
                            bool(probe_stmt)
                            and self._should_probe_bolt_ro_product(query_or_statement, probe_stmt)
                        )
                    )
                ):
                    await self._probe_server_product_async()
        if not isinstance(query_or_statement, Query) or not self._compiles_as_cypher(self._dialect):
            return
        self._adopt_known_server_product()
        opt, lvl = self._query_compile_settings(query_or_statement)
        if not self._query_needs_engine_guard(
            query_or_statement, self._dialect, optimize=opt, optimization_level=lvl
        ):
            return
        if self._server_product_probed:
            if not dry_run and self._targets_falkordb():
                await self._probe_server_product_async(refresh=True)
            return
        if dry_run:
            return
        await self._probe_server_product_async()
        if not self._server_product_probed and not self._targets_falkordb():
            raise self._engine_product_unknown_error()

    def _merge_parameters(
        self,
        compiled_params: dict[str, Any],
        runtime_params: Mapping[str, Any] | None,
    ) -> dict[str, Any]:
        """Merges runtime parameters with compiled parameters, warning on key collisions."""
        return _merge_runtime_parameters(compiled_params, runtime_params)

    def _prepare_statement(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        enforce_governance: bool = True,
        read_only: bool | None = None,
        dry_run: bool = False,
    ) -> tuple[str, dict[str, Any], Query | CompiledQuery | None]:
        stmt, params, q_obj, _ = self._prepare_execution(
            query_or_statement,
            parameters,
            enforce_governance=enforce_governance,
            read_only=read_only,
            dry_run=dry_run,
        )
        return stmt, params, q_obj

    def _prepare_execution(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        enforce_governance: bool = True,
        read_only: bool | None = None,
        dry_run: bool = False,
        dialect_override: str | None = None,
    ) -> tuple[str, dict[str, Any], Query | CompiledQuery | None, tuple[str, ...] | None]:
        validate_runtime_parameter_keys(parameters)
        if not enforce_governance and type(query_or_statement) is str and not parameters:
            return query_or_statement, {}, None, None
        stmt = ""
        params = parameters or {}
        q_obj: Query | CompiledQuery | None = None
        compiled_cols: tuple[str, ...] | None = None
        compiled_for_gov: CompiledQuery | None = None

        if isinstance(query_or_statement, CompiledQuery):
            stmt = query_or_statement.statement
            params = self._merge_parameters(query_or_statement.parameters, parameters)
            q_obj = query_or_statement
            compiled_for_gov = query_or_statement
            if query_or_statement.columns:
                compiled_cols = tuple(c.alias or c.name for c in query_or_statement.columns)
        elif isinstance(query_or_statement, Query):
            if enforce_governance:
                effective_read_only = self._read_only or read_only is True
                protected_block = self._protected and not self._allow_destructive
                if effective_read_only and query_or_statement.has_mutations():
                    mut_clause = query_or_statement._first_mutation_clause() or "mutation"
                    raise ReadOnlyViolation(
                        f"Cannot execute mutating query ({mut_clause}) on a read-only session",
                        code="READ_ONLY_VIOLATION",
                        context={"clause": mut_clause, "layer": "client"},
                    )
                if protected_block and query_or_statement.has_destructive_mutations():
                    dest_clause = query_or_statement._first_destructive_clause()
                    if dest_clause != "SET":
                        clause_label = dest_clause or "destructive clause"
                        raise VoyagerError(
                            f"Destructive clause ({clause_label}) is blocked on a protected session; pass allow_destructive=True to permit it",
                            code="DESTRUCTIVE_OPERATION_BLOCKED",
                            context={"clause": clause_label, "layer": "client"},
                        )
            opt = (
                query_or_statement._optimize
                if query_or_statement._optimize is not None
                else self._optimize
            )
            lvl = (
                query_or_statement._optimization_level
                if query_or_statement._optimization_level is not None
                else self._optimization_level
            )
            target_dialect = dialect_override or self._dialect
            if isinstance(self._bridge, (DuckDbBridge, AsyncDuckDbBridge)) and target_dialect in (
                "sql_pgq",
                "pgq",
                "sql",
            ):
                target_dialect = "duck_pgq"
            compiled = self._compile_query_for_engine(
                query_or_statement,
                target_dialect,
                optimize=opt,
                optimization_level=lvl,
                dry_run=dry_run,
            )
            stmt = compiled.statement
            params = self._merge_parameters(compiled.parameters, parameters)
            q_obj = query_or_statement
            compiled_for_gov = compiled
            if compiled.columns:
                compiled_cols = tuple(c.alias or c.name for c in compiled.columns)
        else:
            stmt = str(query_or_statement)

        if enforce_governance:
            self._enforce_prepared_governance(
                query_or_statement,
                stmt,
                params,
                compiled=compiled_for_gov,
                read_only=read_only,
                dialect_override=dialect_override,
                dry_run=dry_run,
            )

        validation_dialect = dialect_override or self._dialect or "cypher"
        if isinstance(q_obj, CompiledQuery) and q_obj.dialect:
            validation_dialect = q_obj.dialect
        validate_pagination_parameters(stmt, params, dialect=validation_dialect)
        if (
            q_obj is not None
            and isinstance(validation_dialect, str)
            and validation_dialect.strip().lower() in ("age", "apache_age", "postgres_age")
            and "$" in stmt
        ):
            from voyager_ogm._voyager_rs import ensure_age_parameters_bound

            ensure_age_parameters_bound(stmt, params or {}, engine="age")
        if params:
            params = {k: serialize_param_value(v) for k, v in params.items()}
        return stmt, params, q_obj, compiled_cols

    def _simulate_bulk_plan(self, plan: BulkIngestionPlan) -> BulkExecutionResult:
        """Compiles and validates all batches in ``plan`` without network I/O."""
        start_time = time.perf_counter()
        total_batches = 0
        total_records = 0
        statement = plan.statement
        for batch_item in plan:
            total_batches += 1
            self._run_before_hooks_sync(batch_item.statement, dict(batch_item.parameters))
            validate_pagination_parameters(
                batch_item.statement,
                batch_item.parameters,
                dialect=self._dialect or "cypher",
            )
            if batch_item.parameters:
                for val in batch_item.parameters.values():
                    serialize_param_value(val)
            total_records += batch_item.record_count
            self._run_after_hooks_sync(
                batch_item.statement,
                self._hook_result_for_batch(
                    batch_item.statement,
                    batch_item.parameters,
                    self._bulk_batch_rows(batch_item),
                    dry_run=True,
                ),
                (time.perf_counter() - start_time) * 1000.0,
            )
        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
            simulated=True,
        )

    async def _simulate_bulk_plan_async(self, plan: BulkIngestionPlan) -> BulkExecutionResult:
        """Compiles and validates all batches in ``plan`` without network I/O."""
        start_time = time.perf_counter()
        total_batches = 0
        total_records = 0
        statement = plan.statement
        for batch_item in plan:
            total_batches += 1
            await self._run_before_hooks_async(batch_item.statement, dict(batch_item.parameters))
            validate_pagination_parameters(
                batch_item.statement,
                batch_item.parameters,
                dialect=self._dialect or "cypher",
            )
            if batch_item.parameters:
                for val in batch_item.parameters.values():
                    serialize_param_value(val)
            total_records += batch_item.record_count
            await self._run_after_hooks_async(
                batch_item.statement,
                self._hook_result_for_batch(
                    batch_item.statement,
                    batch_item.parameters,
                    self._bulk_batch_rows(batch_item),
                    dry_run=True,
                ),
                (time.perf_counter() - start_time) * 1000.0,
            )
        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
            simulated=True,
        )

    def _is_postgres_sql_pgq_query(self, query_or_statement: Query | CompiledQuery | str) -> bool:
        """Returns whether a query targets SQL/PGQ on a PostgreSQL server."""
        if isinstance(self._bridge, (DuckDbBridge, AsyncDuckDbBridge)):
            return False
        is_pg = (
            self._uri_scheme in ("postgresql", "postgres", "age", "age+s", "age+ssc", "voyager:age")
            or type(self._bridge).__name__ in ("PostgresBridge", "AsyncPostgresBridge")
            or _native_protocol_is_postgres(self._native_client)
        )
        if not is_pg:
            return False
        if isinstance(query_or_statement, CompiledQuery):
            dial = (query_or_statement.dialect or self._dialect or "").lower()
        elif isinstance(query_or_statement, Query):
            dial = (self._dialect or "").lower()
        else:
            return False
        return dial in ("sql_pgq", "pgq", "sql")

    def _ensure_tx_pgq_support_sync(self, tx: Any) -> None:
        driver_tx = getattr(tx, "_driver_tx", None)
        sync_check = getattr(driver_tx, "ensure_pgq_support_sync", None)
        if callable(sync_check):
            sync_check()
            return
        check = getattr(driver_tx, "ensure_pgq_support", None)
        if callable(check):
            check()

    async def _ensure_tx_pgq_support(self, tx: Any) -> None:
        driver_tx = getattr(tx, "_driver_tx", None)
        check = getattr(driver_tx, "ensure_pgq_support", None)
        if callable(check):
            await check()

    def _bulk_dialect(self, dialect: str | None) -> str:
        """Returns the dialect bulk plans are compiled for.

        An explicit ``dialect`` is used as given. Otherwise the session dialect is
        used, except on DuckDB: the DuckDB bridge ingests bulk plans relationally
        (it creates or extends a table per label and inserts the batch rows) and
        reads the label from the openCypher plan, so DuckDB sessions compile bulk
        plans as openCypher. SQL/PGQ itself has no bulk statement form.
        """
        if dialect is not None:
            return dialect
        if isinstance(self._bridge, (DuckDbBridge, AsyncDuckDbBridge)) and (
            self._dialect or ""
        ).lower() in ("duckpgq", "duck_pgq", "sql_pgq", "pgq"):
            return "cypher"
        return self._dialect

    def bulk_create(
        self,
        model: type[Node],
        data: list[dict[str, Any]] | pl.DataFrame | Any,
        batch_size: int = 50_000,
        dialect: str | None = None,
        graph_name: str | None = None,
    ) -> BulkIngestionPlan:
        """Prepares a high-throughput bulk node creation execution plan."""
        target_dialect = self._bulk_dialect(dialect)
        target_graph_name = graph_name if graph_name is not None else self._graph_name
        return create_bulk_create_plan(
            model=model,
            data=data,
            batch_size=batch_size,
            dialect=target_dialect,
            graph_name=target_graph_name,
        )

    def bulk_upsert(
        self,
        model: type[Node],
        data: list[dict[str, Any]] | pl.DataFrame | Any,
        key_field: str,
        batch_size: int = 50_000,
        dialect: str | None = None,
        graph_name: str | None = None,
        defaulted_fields: Sequence[set[str]] | None = None,
    ) -> BulkIngestionPlan:
        """Prepares a high-throughput idempotent bulk upsert (MERGE) execution plan.

        ``defaulted_fields`` optionally marks per-record values that were filled
        from a declared default so they are written only on the create path.
        """
        target_dialect = self._bulk_dialect(dialect)
        target_graph_name = graph_name if graph_name is not None else self._graph_name
        return create_bulk_merge_plan(
            model=model,
            key_field=key_field,
            data=data,
            batch_size=batch_size,
            dialect=target_dialect,
            graph_name=target_graph_name,
            defaulted_fields=defaulted_fields,
        )

    def bulk_create_relationships(
        self,
        rel_model: type[Relationship] | str,
        data: list[dict[str, Any]] | pl.DataFrame | Any,
        from_label: str,
        from_key: str,
        to_label: str,
        to_key: str,
        batch_size: int = 50_000,
        dialect: str | None = None,
        properties: list[str] | None = None,
        graph_name: str | None = None,
    ) -> BulkIngestionPlan:
        """Prepares a high-throughput bulk relationship creation execution plan."""
        target_dialect = self._bulk_dialect(dialect)
        target_graph_name = graph_name if graph_name is not None else self._graph_name
        return create_bulk_create_rel_plan(
            rel_model=rel_model,
            data=data,
            from_label=from_label,
            from_key=from_key,
            to_label=to_label,
            to_key=to_key,
            batch_size=batch_size,
            dialect=target_dialect,
            properties=properties,
            graph_name=target_graph_name,
        )


def _iter_bindable_node_subclasses(model_cls: type[Node]) -> list[type[Node]]:
    """Returns registered Node subclasses of ``model_cls`` that can bind via resolve_signature."""
    base_labels = set(getattr(model_cls, "class_labels", ()))
    if not base_labels:
        return []
    registry = SchemaRegistry.global_registry()
    seen: set[type[Node]] = set()
    bindable: list[type[Node]] = []
    queue = list(model_cls.__subclasses__())
    while queue:
        sub = queue.pop(0)
        if sub in seen:
            continue
        seen.add(sub)
        queue.extend(sub.__subclasses__())
        if not issubclass(sub, Node) or sub is Node:
            continue
        sub_labels = set(getattr(sub, "class_labels", ()))
        if (
            len(sub_labels) > len(base_labels)
            and base_labels.issubset(sub_labels)
            and registry.get_node(_model_identity(sub)) is not None
        ):
            bindable.append(sub)
    return bindable


def _polymorphic_projection_plan(
    model_cls: type[Node],
    *,
    include_subclasses: bool,
) -> tuple[
    tuple[tuple[str, str, str], ...],
    dict[type[Node], tuple[tuple[str, str, str], ...]],
]:
    """Builds deduplicated projection columns and per-model column mappings."""
    from voyager_ogm.relationships import _projection_columns

    projected: list[tuple[str, str, str]] = []
    by_attr_prop: dict[tuple[str, str], str] = {}
    used_aliases: set[str] = set()
    model_column_map: dict[type[Node], tuple[tuple[str, str, str], ...]] = {}

    def _add_model_columns(cls: type[Node]) -> None:
        cls_entries: list[tuple[str, str, str]] = []
        for attr, prop_name in _projection_columns(cls):
            key = (attr, prop_name)
            alias = by_attr_prop.get(key)
            if alias is None:
                alias = attr
                if alias in used_aliases:
                    idx = 0
                    while f"__voyager_col_{idx}_{attr}" in used_aliases:
                        idx += 1
                    alias = f"__voyager_col_{idx}_{attr}"
                used_aliases.add(alias)
                by_attr_prop[key] = alias
                projected.append((attr, prop_name, alias))
            cls_entries.append((attr, prop_name, alias))
        model_column_map[cls] = tuple(cls_entries)

    _add_model_columns(model_cls)
    if include_subclasses:
        for sub in _iter_bindable_node_subclasses(model_cls):
            _add_model_columns(sub)
    return tuple(projected), model_column_map


def _pick_metadata_aliases(projected: Sequence[tuple[str, str, str]]) -> tuple[str, str]:
    """Chooses collision-free aliases for internal element-ID and labels columns."""
    used = {alias for _, _, alias in projected} | {prop for _, prop, _ in projected}
    eid_alias = "__voyager_eid"
    while eid_alias in used:
        eid_alias = f"_{eid_alias}"
    used.add(eid_alias)
    labels_alias = "__voyager_labels"
    while labels_alias in used:
        labels_alias = f"_{labels_alias}"
    return eid_alias, labels_alias


def _needs_product_probe_for_metadata(session: object) -> bool:
    """Returns whether a Cypher-family session must probe server product before emitting elementId."""
    if getattr(session, "_is_explicit_mock", True):
        return False
    if getattr(session, "_server_product_probed", False):
        return False
    targets_falkor = getattr(session, "_targets_falkordb", None)
    if callable(targets_falkor) and targets_falkor():
        return False
    dialect = str(getattr(session, "dialect", "") or "").strip().lower()
    if dialect not in {"cypher", "cypher_25", "opencypher", "neo4j", "memgraph"}:
        return False
    scheme = getattr(session, "_uri_scheme", None)
    if scheme in ("bolt", "bolt+s", "bolt+ssc", "neo4j", "neo4j+s", "neo4j+ssc"):
        return True
    if not getattr(session, "_bridge_is_placeholder", True) and isinstance(
        getattr(session, "_bridge", None), (Neo4jBoltBridge, AsyncNeo4jBoltBridge)
    ):
        return True
    return getattr(session, "_native_client", None) is not None


def _model_bound_query(
    model_cls: type[Node],
) -> tuple[Query, type[Node], tuple[tuple[str, str], ...]]:
    """Builds a MATCH for a Node model class, projected at execution time."""
    from voyager_ogm.query import Query
    from voyager_ogm.relationships import _projection_columns

    alias = model_cls.__name__.lower()
    proxy = model_cls.alias(alias)
    return Query.match(proxy), model_cls, _projection_columns(model_cls)


def _model_identity_key_field(model_cls: type[Node]) -> str | None:
    """Returns the primary key or ``id`` fallback used for model-read identity."""
    from voyager_ogm.models import _db_property_name, get_primary_key_field

    primary_key = get_primary_key_field(model_cls)
    if primary_key is not None:
        return primary_key
    schema = getattr(model_cls, "_schema_fields", {})
    for attr, field_desc in schema.items():
        if attr == "id" or _db_property_name(field_desc, attr) == "id":
            return "id"
    return None


def _metadata_id_fn_for_session(session: object) -> str | None:
    """Returns the native element ID function name for ``session``, or ``None``."""
    targets_falkor = getattr(session, "_targets_falkordb", None)
    if callable(targets_falkor) and targets_falkor():
        return "id"
    dialect = str(getattr(session, "dialect", "") or "").strip().lower()
    if dialect in {"cypher", "cypher_25", "opencypher", "neo4j", "memgraph"}:
        return "elementId"
    if dialect in {"falkordb", "falkor", "age", "apache_age", "postgres_age"}:
        return "id"
    return None


def _decode_metadata_labels(raw_labels: object) -> frozenset[str] | None:
    """Decodes projected ``labels(n)`` values (including AGE agtype JSON strings)."""
    if raw_labels is None:
        return None
    if isinstance(raw_labels, str):
        try:
            decoded = json.loads(raw_labels)
        except (json.JSONDecodeError, ValueError):
            return frozenset({raw_labels}) if raw_labels else frozenset()
        raw_labels = decoded
    if isinstance(raw_labels, (list, tuple, set, frozenset)):
        return frozenset(str(lbl) for lbl in raw_labels)
    return None


def _decode_metadata_eid(
    raw_eid: object, *, is_falkordb: bool, is_age: bool
) -> tuple[str | None, int | str | None]:
    """Splits a projected ``__voyager_eid`` column into ``(element_id, raw_id)``."""
    if raw_eid is None:
        return None, None
    if is_age and isinstance(raw_eid, str):
        try:
            raw_eid = json.loads(raw_eid)
        except (json.JSONDecodeError, ValueError):
            pass
    if isinstance(raw_eid, str) and not is_falkordb and not is_age:
        return raw_eid, None
    if isinstance(raw_eid, (int, str)):
        return None, raw_eid
    return None, str(raw_eid)


def _hydrate_bound_model_rows(
    session: _SessionBase,
    model_cls: type[Node],
    columns: tuple[tuple[str, str, str], ...],
    records: Sequence[object],
    *,
    root_alias: str | None = None,
    model_override: type[Node] | None = None,
    model_column_map: Mapping[type[Node], tuple[tuple[str, str, str], ...]] | None = None,
    metadata_aliases: tuple[str, str] = ("__voyager_eid", "__voyager_labels"),
) -> list[Node]:
    """Hydrates projected model rows through ``ModelBinding`` and ``Node.from_graph_node``.

    On Cypher-family dialects (Neo4j, Memgraph, FalkorDB, Apache AGE, Relate)
    a projected ``None`` means the graph node has no such property, so the
    column is omitted from the property map and declared field defaults apply.
    On SQL/PGQ and DuckPGQ dialects a SQL ``NULL`` column is an explicit value
    and is passed as ``None`` to ``Node.from_graph_node``, which preserves an
    explicit ``None`` (including over a default on a nullable field). Projected
    values are handed to ``Node.from_graph_node`` as returned, and loaded labels
    resolve through ``SchemaRegistry.resolve_signature`` when projected.
    """
    from voyager_ogm.relationships import _projection_columns

    dialect = str(getattr(session, "dialect", "") or "").strip().lower()
    explicit_sql_nulls = dialect in {
        "sql_pgq",
        "pgq",
        "sql",
        "postgres",
        "postgresql",
        "postgres_pgq",
        "postgres19",
        "postgresql19",
        "duckdb",
        "duckpgq",
        "duck_pgq",
    }
    is_falkordb = bool(
        callable(getattr(session, "_targets_falkordb", None)) and session._targets_falkordb()
    ) or dialect in {"falkordb", "falkor"}
    is_age = dialect in {"age", "apache_age", "postgres_age"}
    target_fallback_cls = model_override or model_cls
    fallback_labels = frozenset(target_fallback_cls.class_labels)
    required_base_attrs = {attr for attr, _ in _projection_columns(model_cls)}
    eid_alias, labels_alias = metadata_aliases
    context = f"Cannot hydrate {model_cls.__name__} from session.query()"
    hydrated: list[Node] = []
    for record in records:
        if not isinstance(record, Mapping):
            raise VoyagerError(
                f"{context}: expected each row to be a mapping, got {type(record).__name__}.",
                code="SCHEMA_ERROR",
            )
        if not columns:
            whole_entity = record.get(root_alias) if root_alias else None
            if isinstance(whole_entity, GraphNode):
                node_obj = session._hydrate_graph_node(
                    whole_entity,
                    requested_model=model_cls,
                    explicit_model=model_override,
                    has_loaded_labels=True,
                )
            else:
                node_obj = session._hydrate_graph_node(
                    GraphNode(labels=fallback_labels, properties={}),
                    requested_model=model_cls,
                    explicit_model=model_override,
                    has_loaded_labels=False,
                )
            assert isinstance(node_obj, Node)
            hydrated.append(node_obj)
            continue

        lowered = {str(key).lower(): key for key in record if isinstance(key, str)}
        eid_col = eid_alias if eid_alias in record else lowered.get(eid_alias.lower())
        labels_col = labels_alias if labels_alias in record else lowered.get(labels_alias.lower())
        element_id, raw_id = _decode_metadata_eid(
            record[eid_col] if eid_col is not None else None,
            is_falkordb=is_falkordb,
            is_age=is_age,
        )
        decoded_labels = (
            _decode_metadata_labels(record[labels_col]) if labels_col is not None else None
        )
        has_loaded_labels = decoded_labels is not None
        loaded_labels = decoded_labels if decoded_labels is not None else fallback_labels

        resolved_cls = session._resolve_target_node_class(
            loaded_labels,
            requested_model=model_cls,
            explicit_model=model_override,
            has_loaded_labels=has_loaded_labels,
        )
        assert resolved_cls is not None

        if model_column_map is not None and resolved_cls in model_column_map:
            target_cols = model_column_map[resolved_cls]
        else:
            target_cols = tuple(
                (attr, prop, attr) for attr, prop in _projection_columns(resolved_cls)
            )

        raw: dict[str, Any] = {}
        strict_cols = model_override is not None or resolved_cls is model_cls
        for attr, _prop_name, alias in target_cols:
            column = alias if alias in record else lowered.get(alias.lower())
            if column is None:
                if strict_cols or attr in required_base_attrs:
                    available = ", ".join(sorted(str(key) for key in record)) or "<none>"
                    raise VoyagerError(
                        f"{context}: record has no '{alias}' column (available columns: {available}).",
                        code="SCHEMA_ERROR",
                    )
                continue
            raw[attr] = record[column]
        if explicit_sql_nulls:
            properties = dict(raw)
        else:
            properties = {attr: value for attr, value in raw.items() if value is not None}

        graph_node = GraphNode(
            id=raw_id,
            element_id=element_id,
            labels=loaded_labels,
            properties=properties,
        )
        node_obj = session._hydrate_resolved_graph_node(
            graph_node,
            resolved_cls,
            has_loaded_labels=has_loaded_labels,
        )
        assert isinstance(node_obj, Node)
        hydrated.append(node_obj)
    return hydrated


_OptOwnerT = TypeVar("_OptOwnerT", bound=Node)
_OptTargetT = TypeVar("_OptTargetT", bound=Node)


class _BoundQueryBase(Generic[_T_Session, _RowT]):
    """Base query builder bound to an active database session for chaining."""

    def __init__(
        self,
        session: _T_Session,
        target_or_query: object,
        *,
        model: type[Node] | None = None,
    ) -> None:
        self._session = session
        self._model_cls: type[Node] | None = None
        self._model_override: type[Node] | None = None
        self._base_columns: tuple[tuple[str, str], ...] = ()
        self._model_columns: tuple[tuple[str, str, str], ...] = ()
        self._model_column_map: dict[type[Node], tuple[tuple[str, str, str], ...]] = {}
        self._root_alias: str | None = None
        self._load_options: tuple[LoadOption[Node, Node], ...] = ()
        from voyager_ogm.query import Query

        if model is not None:
            if (
                not isinstance(target_or_query, type)
                or not issubclass(target_or_query, Node)
                or target_or_query is Node
            ):
                raise VoyagerError(
                    "model= override is only supported when querying a Node model class",
                    code="INVALID_INPUT",
                )
            if not isinstance(model, type) or not issubclass(model, Node) or model is Node:
                raise TypeError(f"model override must be a Node subclass, got {model!r}")
            if not issubclass(model, target_or_query):
                raise VoyagerError(
                    f"Model override {model.__name__} is not a subclass of "
                    f"{target_or_query.__name__}. Pass {target_or_query.__name__} or one "
                    "of its subclasses as model=.",
                    code="BINDING_CONFLICT",
                    context={
                        "requested_model": target_or_query.__name__,
                        "override_model": model.__name__,
                    },
                )

        if isinstance(target_or_query, Query):
            self._query = target_or_query
        elif isinstance(target_or_query, type) and issubclass(target_or_query, Node):
            query, model_cls, base_columns = _model_bound_query(target_or_query)
            self._query = query
            self._model_cls = model_cls
            self._model_override = model
            target_for_base = model if model is not None else model_cls
            from voyager_ogm.relationships import _projection_columns

            self._base_columns = (
                _projection_columns(target_for_base) if model is not None else base_columns
            )
            supports_labels = _metadata_id_fn_for_session(session) is not None
            poly_cols, col_map = _polymorphic_projection_plan(
                target_for_base,
                include_subclasses=(model is None and supports_labels),
            )
            self._model_columns = poly_cols
            self._model_column_map = col_map
            self._root_alias = model_cls.__name__.lower()
        elif isinstance(target_or_query, type):
            var = target_or_query.__name__.lower()
            inst = target_or_query(var)
            self._query = Query.match(inst).return_(var)
        else:
            self._query = Query.match(cast(Node, target_or_query))

    def _metadata_aliases(self) -> tuple[str, str]:
        return _pick_metadata_aliases(self._model_columns)

    @property
    def query(self) -> Query:
        """The underlying Query builder instance with any model projection applied."""
        return self._materialize_query(include_identity_metadata=True)

    def _materialize_query(self, *, include_identity_metadata: bool = True) -> Query:
        if self._model_cls is None:
            return self._query
        assert self._root_alias is not None
        adopt = getattr(self._session, "_adopt_known_server_product", None)
        if callable(adopt):
            adopt()
        projected = self._query.clone()
        if not include_identity_metadata:
            if not self._base_columns:
                projected.return_(self._root_alias)
                return projected
            projected._native.return_()
            for attr, prop_name in self._base_columns:
                projected._native.field(self._root_alias, prop_name, attr)
            _set_query_hidden_columns(projected, ())
            return projected

        if not self._model_columns:
            projected.return_(self._root_alias)
            return projected
        projected._native.return_()
        for _attr, prop_name, alias in self._model_columns:
            projected._native.field(self._root_alias, prop_name, alias)
        meta_fn = _metadata_id_fn_for_session(self._session)
        if meta_fn is not None:
            eid_alias, labels_alias = self._metadata_aliases()
            root_ident = IdentExpr(self._root_alias)
            projected._native.select_expr(
                FunctionExpr(meta_fn, [root_ident]).to_spec(),
                eid_alias,
            )
            projected._native.select_expr(
                FunctionExpr("labels", [root_ident]).to_spec(),
                labels_alias,
            )
            _set_query_hidden_columns(projected, (eid_alias, labels_alias))
        else:
            _set_query_hidden_columns(projected, ())
        return projected

    def _spawn(self, query: Query) -> Self:
        """Spawns a new bound query instance of the same type."""
        spawned = self.__class__(self._session, query)
        spawned._model_cls = self._model_cls
        spawned._model_override = self._model_override
        spawned._base_columns = self._base_columns
        spawned._model_columns = self._model_columns
        spawned._model_column_map = self._model_column_map
        spawned._root_alias = self._root_alias
        spawned._load_options = self._load_options
        return spawned

    def _bind_model_item(self, item: object) -> object:
        if self._model_cls is None or self._root_alias is None:
            return item
        from voyager_ogm.relationships import _bind_predicate

        return _bind_predicate(item, self._model_cls, self._root_alias, self._query)

    def _hydrate_records(self, records: Sequence[object]) -> list[_RowT]:
        if self._model_cls is None:
            return cast(list[_RowT], list(records))
        return cast(
            list[_RowT],
            _hydrate_bound_model_rows(
                cast(_SessionBase, self._session),
                self._model_cls,
                self._model_columns,
                records,
                root_alias=self._root_alias,
                model_override=self._model_override,
                model_column_map=self._model_column_map,
                metadata_aliases=self._metadata_aliases(),
            ),
        )

    def where(self, *predicates: Expression | bool) -> Self:
        """Appends WHERE filter predicates to the query."""
        bound = tuple(self._bind_model_item(predicate) for predicate in predicates)
        new_q = self._query.where(*bound)
        return self._spawn(new_q)

    def limit(self, limit: int | ParamExpr) -> Self:
        """Limits the maximum number of result records."""
        new_q = self._query.limit(limit)
        return self._spawn(new_q)

    def skip(self, skip: int | ParamExpr) -> Self:
        """Skips the specified number of records (OFFSET)."""
        new_q = self._query.skip(skip)
        return self._spawn(new_q)

    def order_by(
        self, field: Expression | str | tuple[object, ...], ascending: bool = True
    ) -> Self:
        """Orders the result set by a field or expression.

        Args:
            field: Field, expression, or property string to sort by.
            ascending: If True sorts ascending; if False sorts descending.
        """
        new_q = self._query.order_by(self._bind_model_item(field), ascending)
        return self._spawn(new_q)

    def options(self, *options: LoadOption[_OptOwnerT, _OptTargetT]) -> Self:
        """Attaches eager-loading options (for example ``selectinload(...)``) to a model query.

        Raises:
            VoyagerError: With ``INVALID_CLAUSE`` when called on a raw ``Query`` or
                ``.return_(...)`` query, ``INVALID_INPUT`` for non-``LoadOption`` inputs,
                or ``SCHEMA_ERROR`` when a relationship path is invalid for the model.
        """
        if self._model_cls is None:
            raise VoyagerError(
                "options() is only supported on model queries (session.query(Model)); "
                "raw Query and .return_(...) queries cannot use eager-loading options.",
                code="INVALID_CLAUSE",
            )
        if not options:
            return self._spawn(self._query)
        effective_root = self._model_override or self._model_cls
        combined = self._load_options + cast(tuple[LoadOption[Node, Node], ...], tuple(options))
        build_load_tree(effective_root, combined)
        spawned = self._spawn(self._query)
        spawned._load_options = combined
        return spawned


def _apply_return_items(
    query: Query,
    items: Sequence[_QueryProjectionItem],
    aliased_fields: Mapping[str, _QueryProjectionItem],
    *,
    distinct: bool = False,
) -> Query:
    """Replaces a query's RETURN projection with explicit fields and aliases."""
    query._native.return_()
    _set_query_hidden_columns(query, ())
    if distinct:
        query._native.distinct()
    for item in items:
        query._project_field(item, None)
    for alias, item in aliased_fields.items():
        query._project_field(item, alias)
    return query


class BoundQuery(_BoundQueryBase["Session", _RowT]):
    """Fluent query builder bound to an active database session for direct execution and export."""

    def return_(
        self,
        *items: _QueryProjectionItem,
        distinct: bool = False,
        **aliased_fields: _QueryProjectionItem,
    ) -> BoundQuery[dict[str, object]]:
        """Specifies RETURN items, switching a model query back to dictionary rows.

        Explicitly alias projections (for example ``return_(name=Model.name)``)
        when the same result-column keys are needed on every dialect; unaliased
        projections keep each dialect's native column names. ``distinct`` matches
        ``Query.return_(..., distinct=True)``.
        """
        if self._load_options:
            raise VoyagerError(
                "Cannot call return_() on a query with eager-loading options().",
                code="INVALID_CLAUSE",
            )
        new_q = _apply_return_items(self._query, items, aliased_fields, distinct=distinct)
        return BoundQuery(self._session, new_q)

    def _ensure_metadata_probed(self) -> None:
        if self._model_cls is not None and _needs_product_probe_for_metadata(self._session):
            self._session._probe_server_product_sync()

    def execute(self) -> ExecutionResult:
        """Executes the query synchronously against the session."""
        self._ensure_metadata_probed()
        return self._session.execute(self._materialize_query(include_identity_metadata=False))

    def to_networkx(self, **kwargs: Any) -> Any:
        """Executes the query and exports the graph directly into NetworkX."""
        return self.execute().to_networkx(**kwargs)

    def to_polars(self) -> pl.DataFrame:
        """Executes the query and exports records into a Polars DataFrame."""
        return self.execute().to_polars()

    def to_arrow(self) -> pa.Table:
        """Executes the query and exports records into an Apache Arrow Table."""
        return self.execute().to_arrow()

    def all(self) -> list[_RowT]:
        """Executes the query and returns all records, hydrated as models for a model query."""
        self._ensure_metadata_probed()
        res = self._session._execute_for_hydration_sync(
            self._materialize_query(include_identity_metadata=True)
        )
        hydrated = self._hydrate_records(res)
        if self._load_options and self._model_cls is not None and hydrated:
            effective_root = self._model_override or self._model_cls
            execute_selectin_sync(
                self._session,
                effective_root,
                cast(Sequence[Node], hydrated),
                self._load_options,
            )
        return hydrated

    def first(self) -> _RowT | None:
        """Executes the query and returns the first record or model instance, or None."""
        self._ensure_metadata_probed()
        res = self._session._execute_for_hydration_sync(
            self._materialize_query(include_identity_metadata=True)
        )
        if not res:
            return None
        hydrated = self._hydrate_records([res[0]])
        if self._load_options and self._model_cls is not None:
            effective_root = self._model_override or self._model_cls
            execute_selectin_sync(
                self._session,
                effective_root,
                cast(Sequence[Node], hydrated),
                self._load_options,
            )
        return hydrated[0]

    def __iter__(self) -> Iterator[_RowT]:
        return iter(self.all())


class AsyncBoundQuery(_BoundQueryBase["AsyncSession", _RowT]):
    """Fluent query builder bound to an active async database session."""

    def return_(
        self,
        *items: _QueryProjectionItem,
        distinct: bool = False,
        **aliased_fields: _QueryProjectionItem,
    ) -> AsyncBoundQuery[dict[str, object]]:
        """Specifies RETURN items, switching a model query back to dictionary rows.

        Explicitly alias projections (for example ``return_(name=Model.name)``)
        when the same result-column keys are needed on every dialect; unaliased
        projections keep each dialect's native column names. ``distinct`` matches
        ``Query.return_(..., distinct=True)``.
        """
        if self._load_options:
            raise VoyagerError(
                "Cannot call return_() on a query with eager-loading options().",
                code="INVALID_CLAUSE",
            )
        new_q = _apply_return_items(self._query, items, aliased_fields, distinct=distinct)
        return AsyncBoundQuery(self._session, new_q)

    async def _ensure_metadata_probed(self) -> None:
        if self._model_cls is not None and _needs_product_probe_for_metadata(self._session):
            await self._session._probe_server_product_async()

    async def execute(self) -> ExecutionResult:
        """Executes the query asynchronously against the session."""
        await self._ensure_metadata_probed()
        return await self._session.execute(self._materialize_query(include_identity_metadata=False))

    async def to_networkx(self, **kwargs: Any) -> Any:
        """Executes the query and exports the graph directly into NetworkX."""
        res = await self.execute()
        return res.to_networkx(**kwargs)

    async def to_polars(self) -> pl.DataFrame:
        """Executes the query and exports records into a Polars DataFrame."""
        res = await self.execute()
        return res.to_polars()

    async def to_arrow(self) -> pa.Table:
        """Executes the query and exports records into an Apache Arrow Table."""
        res = await self.execute()
        return res.to_arrow()

    async def all(self) -> list[_RowT]:
        """Executes the query and returns all records, hydrated as models for a model query."""
        await self._ensure_metadata_probed()
        res = await self._session._execute_for_hydration_async(
            self._materialize_query(include_identity_metadata=True)
        )
        hydrated = self._hydrate_records(res)
        if self._load_options and self._model_cls is not None and hydrated:
            effective_root = self._model_override or self._model_cls
            await execute_selectin_async(
                self._session,
                effective_root,
                cast(Sequence[Node], hydrated),
                self._load_options,
            )
        return hydrated

    async def first(self) -> _RowT | None:
        """Executes the query and returns the first record or model instance, or None."""
        await self._ensure_metadata_probed()
        res = await self._session._execute_for_hydration_async(
            self._materialize_query(include_identity_metadata=True)
        )
        if not res:
            return None
        hydrated = self._hydrate_records([res[0]])
        if self._load_options and self._model_cls is not None:
            effective_root = self._model_override or self._model_cls
            await execute_selectin_async(
                self._session,
                effective_root,
                cast(Sequence[Node], hydrated),
                self._load_options,
            )
        return hydrated[0]


class Session(_SessionBase):
    """Synchronous graph database session coordinator for Voyager OGM.

    Provides high-throughput bulk ingestion, Unit-of-Work transactions, and query dispatch
    over pluggable database drivers (Neo4j, Memgraph, DuckDB, Mock, etc.).
    """

    def __init__(
        self,
        bridge: Any = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        backend: str = "auto",
        pool_size: int = 10,
        acquire_timeout: float | None = None,
        circuit_cooldown_seconds: float = 30.0,
        circuit_failure_threshold: int = 1,
        fallback: str | None = None,
        graph_name: str | None = None,
        install_duckpgq: bool = False,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool = False,
        protected: bool = False,
        allow_destructive: bool = False,
    ) -> None:
        """Initializes a new Voyager Session.

        Args:
            bridge: Pluggable database driver (Neo4j Driver, DuckDB connection, MockBridge, or URI string).
                If omitted or None, explicitly defaults to an in-memory MockBridge as a zero-config sandbox.
                Note: Passing an invalid or typo'd URI string fails loudly unless fallback="mock" is passed.
            dialect: Default query dialect for statements generated by this session
                ('cypher', 'cypher_25', 'falkordb', 'iso_gql', 'sql_pgq', 'duck_pgq', 'age', 'apache_age').
                If None, defaults to global config setting. Note: ``cypher_25`` statements
                assume a Cypher-25-default database (new Neo4j 2026.02+ databases); callers
                targeting a Cypher-5-default database must prepend ``CYPHER 25 ``. A session whose
                detected server product is Memgraph compiles its Cypher ``Query`` objects with
                ``engine="memgraph"``, refusing time shapes and durations outside Memgraph's
                accepted grammar with ``UNSUPPORTED_FEATURE``. A session targeting FalkorDB (its
                URI scheme, session dialect ``falkordb``/``falkor``, detected FalkorDB product, or
                detected Redis/Valkey product) compiles its Cypher-family ``Query`` objects
                (including ``cypher_25`` and aliases) with ``engine="falkordb"`` and the FalkorDB
                graph module version read for that connection (``ServerInfo.module_version``, e.g.
                ``6.0.4``; ``ServerInfo.version`` keeps the Redis/Valkey version), re-reading it for
                each guarded shape on Python bridges and per physical connection on native, and
                refusing a ``UNION`` inside a ``CALL { ... }`` subquery on affected, unknown, 5.x,
                7.x or later, or missing versions (4.22.6 or later on the 4.x line and 6.x releases
                are fixed). A plain Redis/Valkey product is treated as FalkorDB with an unknown
                version unless ``module_version`` is known. Neo4j sessions never set an engine.
                These guards inspect only ``Query`` objects compiled here; raw statement strings and
                precompiled ``CompiledQuery`` objects are sent as written and are not AST-inspected.
                A guarded literal whose server product is still unknown fails closed with
                ``UNSUPPORTED_FEATURE`` asking for an explicit ``engine=`` instead of sending.
            enable_identity_map: Enable the session-scoped identity map (defaults to True;
                pass ``enable_identity_map=False`` or set ``VOYAGER_IDENTITY_MAP=false`` to
                disable it). Loading the same node or relationship through model queries,
                ``hydrate``, ``register``, relationship navigation, or ``selectinload``
                returns the same Python object with pending edits intact; ``get(Model, pk)``
                is a zero-I/O ``(storage_label, primary_key)`` lookup. Nodes key by native
                element identity on Neo4j, Memgraph, Apache AGE, and Relate, by
                ``(storage_label, primary_key)`` on FalkorDB models with a declared primary
                key or an ``id`` field (only models with neither fall back to raw ``id(n)``)
                and on SQL/PGQ, DuckPGQ, and ISO GQL; relationships use element identity
                where available, otherwise a declared primary key. Clean objects are held
                weakly and unflushed entities strongly until ``flush()``/``save()`` (nodes)
                or ``clear()``/``evict()``/rollback. Raw ``execute``, streams, columnar
                exports, bulk writes, and ``Query`` writes do not hydrate or refresh the map;
                ``clear()`` clears it, ``evict()`` removes one entity, and rollback restores
                the transaction/unit-of-work snapshot. With ``enable_identity_map=False``,
                model queries, relationship navigation, and ``selectinload`` return attached
                instances that are not registered for flush; explicit ``register()`` and
                ``save()`` still write.
            optimize: Enable/disable AST query optimization, or specify level ('standard', 'aggressive', 'none', True, False).
                If None, defaults to global config setting.
            optimization_level: Explicit optimization level ('standard', 'aggressive', 'none').
            backend: Query execution engine ('native', 'bridge', or 'auto'). When 'native' or 'auto',
                uses the native Rust async network engine (`voyager-drivers`) over raw sockets with connection
                pooling and direct wire-to-Arrow streaming, falling back to 'bridge' if unavailable.
            pool_size: Connection pool capacity for native network engine connections (default 10).
            acquire_timeout: Seconds to wait for a pooled connection before raising ``PoolExhausted``
                (native ``None`` keeps the pool default of 30 seconds).
            circuit_cooldown_seconds: Cooldown duration in seconds before attempting to probe native re-enablement.
            circuit_failure_threshold: Number of consecutive transient failures before opening the circuit breaker (default 1).
            fallback: Strategy when connection initialization fails (e.g. fallback="mock" for testing).
            graph_name: Apache AGE or SQL:2023 PGQ graph name to target for queries, bulk ingestion,
                transactions, and session flushes. Serves as the single source of truth for this session,
                overriding any bridge or URI graph name. For Apache AGE, defaults to "age_graph";
                for FalkorDB over Redis, defaults to "voyager_graph".
            install_duckpgq: For a DuckDB session with the ``duck_pgq``/``duckpgq`` dialect,
                install the DuckPGQ extension before loading it when it is not already
                available. Off by default because installing downloads the extension;
                without it a missing extension raises an error naming
                ``INSTALL duckpgq FROM community;``.
                A connection that already ran ``LOAD duckpgq;`` is left untouched.
            database: Optional default target database name for session operations.
            timeout: Optional default per-call timeout in seconds.
            tx_metadata: Optional default transaction metadata mapping.
            bookmarks: Optional default causal consistency bookmarks.
            read_only: Reject mutating queries client-side and enforce read-only access at
                the wire level (Bolt ``mode: "r"`` with an explicit read-only transaction
                for Memgraph auto-commit statements and streams, PostgreSQL read-only
                transactions, FalkorDB ``GRAPH.RO_QUERY`` over Redis, DuckDB read-only
                statement classification with ``autoinstall_known_extensions=false``).
                ``read_only`` is a guardrail, not an authorization
                boundary: database-role permissions are the authorization boundary. For
                PostgreSQL and Apache AGE bridges, ``standard_conforming_strings`` is read
                from the connection and ``DO`` / ``COPY`` / lexical errors are refused before
                sending to the server. On client-side read-only paths (DuckDB, FalkorDB,
                Relate, and Bolt where the server product is not positively recognised as
                Neo4j or Memgraph), statements and compiled queries are classified with the
                target engine's rules and refused with ``READ_ONLY_VIOLATION`` unless
                proven read-only; backticked names are treated as quoted identifiers.
                Runtime parameters may not use the reserved ``__v`` prefix in any mode.
                A backend that cannot enforce read-only raises ``READ_ONLY_UNSUPPORTED`` at
                construction instead of running writes.
            protected: Block destructive ``Query``, ``CompiledQuery``, raw statement string,
                schema drops and destructive or unclassifiable bulk-plan statements unless
                ``allow_destructive=True`` is also set. ``Query`` and ``CompiledQuery`` run
                parameter-aware classification over the merged runtime parameters (rejecting
                keys with the reserved ``__v`` prefix in every mode); ``CompiledQuery`` without
                destructive metadata and raw statement strings are lexed with the target
                engine's rules and refuse destructive clauses, schema and admin statements,
                lexical errors, unknown statement kinds and any procedure call in a
                Cypher statement that is not on its Cypher target's read-only allowlist (including
                calls after ``YIELD``, after another ``CALL``, or inside subqueries; PostgreSQL,
                PostgreSQL SQL/PGQ, Apache AGE outer SQL and ``cypher()`` bodies and DuckDB have
                no known read procedures, so SQL ``CALL`` is refused there and on target
                ``unknown``; DuckDB keeps its own SQL read-statement allowlist including
                plain ``FROM``-first, ``PIVOT`` and ``UNPIVOT`` forms), classify SQL
                ``SELECT ... INTO`` as a schema-creating write when a statement whose main verb is
                ``SELECT`` (including after ``WITH``/CTEs and inside ``EXPLAIN``) has any top-level
                ``INTO`` keyword not directly preceded by ``AS`` or ``.`` and not part of
                ``INSERT INTO``, ``MERGE INTO`` or ``COPY ... INTO``, and treat backticked names as
                quoted identifiers rather than keywords.
            allow_destructive: Explicitly permit destructive operations on a protected session.
        """
        super().__init__(
            bridge=bridge,
            dialect=dialect,
            enable_identity_map=enable_identity_map,
            optimize=optimize,
            optimization_level=optimization_level,
            backend=backend,
            pool_size=pool_size,
            acquire_timeout=acquire_timeout,
            is_async=False,
            circuit_cooldown_seconds=circuit_cooldown_seconds,
            circuit_failure_threshold=circuit_failure_threshold,
            fallback=fallback,
            graph_name=graph_name,
            install_duckpgq=install_duckpgq,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
        )

    @classmethod
    def _resolve_profile_kwargs(
        cls,
        profile: str | None = None,
        *,
        path: str | os.PathLike[str] | None = None,
        env_file: str | os.PathLike[str] | None = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        graph_name: str | None = None,
        database: str | None = None,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
    ) -> dict[str, Any]:
        """Resolves opt-in project config / profile settings into Session constructor kwargs."""
        from voyager_ogm._voyager_rs import resolve_project_connection_json

        start_dir = os.fspath(path) if path is not None else None
        env_path = os.fspath(env_file) if env_file is not None else None
        resolved = json.loads(resolve_project_connection_json(start_dir, profile, env_path))
        uri = resolved.get("connection_uri")
        if not uri:
            raise VoyagerError(
                "No connection URI resolved from project config or profile; "
                "configure [profiles.<name>].uri or set VOYAGER_URI",
                code="CONFIG_ERROR",
            )
        effective = resolved["effective"]
        defaults = resolved["defaults"]
        return {
            "bridge": uri,
            "dialect": dialect if dialect is not None else effective.get("dialect"),
            "enable_identity_map": (
                enable_identity_map
                if enable_identity_map is not None
                else defaults.get("enable_identity_map")
            ),
            "optimize": optimize if optimize is not None else defaults.get("optimize"),
            "optimization_level": (
                optimization_level
                if optimization_level is not None
                else defaults.get("optimization_level")
            ),
            "graph_name": graph_name if graph_name is not None else effective.get("graph_name"),
            "database": database if database is not None else effective.get("database"),
            "read_only": (
                read_only if read_only is not None else bool(effective.get("read_only", False))
            ),
            "protected": (
                protected if protected is not None else bool(effective.get("protected", False))
            ),
            "allow_destructive": (
                allow_destructive
                if allow_destructive is not None
                else bool(effective.get("allow_destructive", False))
            ),
        }

    @classmethod
    def from_profile(
        cls,
        profile: str | None = None,
        *,
        path: str | os.PathLike[str] | None = None,
        env_file: str | os.PathLike[str] | None = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        backend: str = "auto",
        pool_size: int = 10,
        acquire_timeout: float | None = None,
        circuit_cooldown_seconds: float = 30.0,
        circuit_failure_threshold: int = 1,
        fallback: str | None = None,
        graph_name: str | None = None,
        install_duckpgq: bool = False,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
    ) -> Self:
        """Creates a ``Session`` from a named profile in ``voyager.toml`` / ``pyproject.toml``."""
        resolved = cls._resolve_profile_kwargs(
            profile,
            path=path,
            env_file=env_file,
            dialect=dialect,
            enable_identity_map=enable_identity_map,
            optimize=optimize,
            optimization_level=optimization_level,
            graph_name=graph_name,
            database=database,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
        )
        return cls(
            resolved["bridge"],
            dialect=resolved["dialect"],
            enable_identity_map=resolved["enable_identity_map"],
            optimize=resolved["optimize"],
            optimization_level=resolved["optimization_level"],
            backend=backend,
            pool_size=pool_size,
            acquire_timeout=acquire_timeout,
            circuit_cooldown_seconds=circuit_cooldown_seconds,
            circuit_failure_threshold=circuit_failure_threshold,
            fallback=fallback,
            graph_name=resolved["graph_name"],
            install_duckpgq=install_duckpgq,
            database=resolved["database"],
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=resolved["read_only"],
            protected=resolved["protected"],
            allow_destructive=resolved["allow_destructive"],
        )

    @property
    def bridge(self) -> DatabaseBridge:
        """Active database bridge."""
        return self._require_bridge("session.bridge")

    @overload
    def query(
        self,
        target_or_query: type[_NodeT],
        *,
        model: type[_OverrideNodeT],
    ) -> BoundQuery[_OverrideNodeT]: ...

    @overload
    def query(
        self,
        target_or_query: type[_NodeT],
        *,
        model: None = None,
    ) -> BoundQuery[_NodeT]: ...

    @overload
    def query(
        self,
        target_or_query: Query | Node | AliasProxy[_AliasT],
    ) -> BoundQuery[dict[str, object]]: ...

    @overload
    def query(self, target_or_query: str | None) -> BoundQuery[dict[str, object]]: ...

    def query(
        self,
        target_or_query: type[_NodeT] | Query | Node | AliasProxy[_AliasT] | str | None,
        *,
        model: type[_OverrideNodeT] | None = None,
    ) -> BoundQuery[_NodeT] | BoundQuery[_OverrideNodeT] | BoundQuery[dict[str, object]]:
        """Creates a fluent query bound to this session for direct execution and export.

        Passing a ``Node`` model class projects its declared scalar columns and
        returns model instances from ``.all()``, ``.first()`` and iteration,
        hydrated through ``Node.from_graph_node`` on the projected property map.
        On Cypher-family dialects (Neo4j, Memgraph, FalkorDB, Apache AGE,
        Relate) a projected ``None`` is an absent graph property and is omitted
        so declared defaults apply; on SQL/PGQ and DuckPGQ dialects a SQL
        ``NULL`` column is an explicit value passed as ``None`` and preserved
        by ``Node.from_graph_node`` (including over a nullable field default).
        With the identity map enabled, a keyed instance already in the map is
        returned unchanged with its pending edits preserved; otherwise the new
        instance is registered clean. On ``sql_pgq``, ``duck_pgq`` and
        ``iso_gql``, which return no element identity, a model with no primary
        key and no ``id`` property, and rows with a null identity key (such as
        a nullable ``id`` fallback), hydrate without identity-map
        registration; on dialects that return element identity (``cypher``,
        ``cypher_25``, ``memgraph``, ``falkordb``, ``age``) such nodes are
        mapped by element identity. With ``enable_identity_map=False`` read
        results are attached but not registered. A model with no declared
        scalar fields still returns model
        instances, one per matched row, on dialects that accept whole-entity
        ``RETURN``; ``sql_pgq`` and ``duck_pgq`` raise the coded
        ``UNSUPPORTED_FEATURE`` projection error. Passing a ``Query``, model
        instance, alias proxy, variable name or ``None`` keeps dictionary rows;
        ``.return_(...)`` on a model query switches back to dictionary rows, and
        an explicitly aliased projection (for example
        ``return_(name=Model.name)``) keeps the same result-column names on
        every dialect.

        Args:
            target_or_query: Model class, model instance, alias proxy, variable name, None, or Query builder.
            model: Optional explicit Node subclass override for ambiguous polymorphic label-set ties.

        Returns:
            BoundQuery builder with .where(), .return_(), .to_networkx(), and .execute() methods.
        """
        return BoundQuery(self, target_or_query, model=model)

    def transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> Transaction:
        """Begins a real database transaction on the session's selected backend.

        Every execution path (``execute``, ``execute_to_polars``,
        ``execute_to_arrow``, ``run_bulk`` and ``flush``) issued while the
        transaction is active is routed through it. A clean context exit commits;
        an exception rolls back and re-raises.

        Args:
            database: Optional target database override for the transaction.
            timeout: Optional transaction timeout in seconds.
            tx_metadata: Optional metadata dictionary attached to the transaction.
            bookmarks: Optional causal bookmarks waited upon before starting.

        Returns:
            An active real database Transaction.

        Raises:
            RuntimeError: If a transaction is already active on this session.
        """
        return Transaction(
            self,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

    def _execute_on_transaction_sync(
        self,
        tx: Transaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        dry_run: bool = False,
    ) -> ExecutionResult:
        """Executes a query directly on the given synchronous transaction."""
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement, parameters, enforce_governance=True, dry_run=dry_run
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if not dry_run and self._is_postgres_sql_pgq_query(query_or_statement):
            self._ensure_tx_pgq_support_sync(tx)
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        if dry_run:
            result = ExecutionResult(
                [],
                statement=stmt,
                query=q_obj,
                dialect=self._dialect,
                columns=compiled_cols,
                parameters=params,
                dry_run=True,
                validated=self._input_validated(query_or_statement),
                _hidden_columns=hidden_cols,
            )
            self._run_after_hooks_sync(stmt, result, (time.perf_counter() - start_time) * 1000.0)
            return result
        result = self._format_tx_result(
            tx,
            tx._execute_sync(
                stmt,
                params,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            stmt,
            q_obj,
            parameters=params,
            columns=compiled_cols,
            _hidden_columns=hidden_cols,
        )
        self._run_after_hooks_sync(stmt, result, (time.perf_counter() - start_time) * 1000.0)
        return result

    def _execute_to_polars_on_transaction_sync(
        self,
        tx: Transaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> pl.DataFrame:
        """Executes a query directly on the given transaction and returns Polars."""
        stmt, params, q_obj, compiled_cols = self._prepare_execution(query_or_statement, parameters)
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if self._is_postgres_sql_pgq_query(query_or_statement):
            self._ensure_tx_pgq_support_sync(tx)
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        result = tx._execute_to_polars_sync(
            stmt,
            params,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            columns=compiled_cols,
            hidden_columns=hidden_cols,
        )
        result = _drop_hidden_polars(result, hidden_cols)
        return self._finish_columnar_hooks_sync(stmt, params, result, start_time)

    def _execute_to_arrow_on_transaction_sync(
        self,
        tx: Transaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> pa.Table:
        """Executes a query directly on the given transaction and returns Arrow."""
        stmt, params, q_obj, compiled_cols = self._prepare_execution(query_or_statement, parameters)
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if self._is_postgres_sql_pgq_query(query_or_statement):
            self._ensure_tx_pgq_support_sync(tx)
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        result = tx._execute_to_arrow_sync(
            stmt,
            params,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            columns=compiled_cols,
        )
        result = _drop_hidden_arrow(result, hidden_cols)
        return self._finish_columnar_hooks_sync(stmt, params, result, start_time)

    def _execute_for_hydration_sync(self, query: Query) -> list[dict[str, Any]]:
        return self._execute_sync_internal(query, keep_hidden_for_hydration=True).all()

    def execute(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        dry_run: bool = False,
        read_only: bool | None = None,
    ) -> ExecutionResult:
        """Executes a Query object, CompiledQuery, or raw statement through the bridge.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
                Engine guards (Memgraph temporal literals and the FalkorDB
                UNION-in-CALL guard) inspect only ``Query`` objects compiled here;
                raw statement strings and precompiled ``CompiledQuery`` objects are
                sent as written and are not AST-inspected.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            dry_run: Compile and validate parameters without performing network I/O. The
                engine-target guard applies only when an engine was already detected on
                this session (for example by ``server_info()``) or supplied explicitly;
                a fresh ``dry_run`` never probes the server. Non-dry-run guarded literals
                fail closed when the product is unknown instead of sending.
            read_only: Optional per-call read-only override on the native backend. It can
                only make this call stricter; ``False`` does not weaken a read-only session.

        Returns:
            ExecutionResult containing rows, SQLAlchemy mappings/scalars access, and graph entity extraction.
        """
        return self._execute_sync_internal(
            query_or_statement,
            parameters,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            dry_run=dry_run,
            read_only=read_only,
            keep_hidden_for_hydration=False,
        )

    def _execute_sync_internal(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        dry_run: bool = False,
        read_only: bool | None = None,
        keep_hidden_for_hydration: bool = False,
        dialect_override: str | None = None,
    ) -> ExecutionResult:
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement,
            parameters,
            enforce_governance=True,
            read_only=read_only,
            dry_run=dry_run,
            dialect_override=dialect_override,
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        result_hidden = frozenset() if keep_hidden_for_hydration else hidden_cols
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq and not dry_run:
                self._ensure_tx_pgq_support_sync(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            start_time = time.perf_counter()
            self._run_before_hooks_sync(stmt, params)
            if dry_run:
                result = ExecutionResult(
                    [],
                    statement=stmt,
                    query=q_obj,
                    dialect=self._dialect,
                    columns=compiled_cols,
                    parameters=params,
                    dry_run=True,
                    validated=self._input_validated(query_or_statement),
                    _hidden_columns=result_hidden,
                )
                hook_res = (
                    self._after_hook_result(result, hidden_cols)
                    if keep_hidden_for_hydration
                    else result
                )
                self._run_after_hooks_sync(
                    stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
                )
                return result
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            result = self._format_tx_result(
                active,
                active._execute_sync(
                    stmt,
                    params,
                    database=db,
                    timeout=eff_to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                stmt,
                q_obj,
                parameters=params,
                columns=compiled_cols,
                _hidden_columns=result_hidden,
            )
            hook_res = (
                self._after_hook_result(result, hidden_cols)
                if keep_hidden_for_hydration
                else result
            )
            self._run_after_hooks_sync(stmt, hook_res, (time.perf_counter() - start_time) * 1000.0)
            return result

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        if dry_run:
            result = ExecutionResult(
                [],
                statement=stmt,
                query=q_obj,
                dialect=self._dialect,
                columns=compiled_cols,
                parameters=params,
                dry_run=True,
                validated=self._input_validated(query_or_statement),
                _hidden_columns=result_hidden,
            )
            hook_res = (
                self._after_hook_result(result, hidden_cols)
                if keep_hidden_for_hydration
                else result
            )
            self._run_after_hooks_sync(stmt, hook_res, (time.perf_counter() - start_time) * 1000.0)
            return result

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err: VoyagerError | RuntimeError | None = None
            cancel_handle = self._new_native_cancel()
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support_sync", None)
                    if callable(check):
                        check()
                if (
                    db is None
                    and to is None
                    and meta is None
                    and bms is None
                    and _RsNativeClient is not None
                    and isinstance(self._native_client, _RsNativeClient)
                ):
                    native_res = self._native_client.execute_sync(
                        stmt, params, cancel=cancel_handle, read_only=read_only
                    )
                else:
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.execute_sync,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = (
                        self._native_client.execute_sync(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.execute_sync(stmt, params)
                    )
                self._record_native_success()
                result = self._native_execution_result(
                    native_res,
                    stmt,
                    q_obj,
                    parameters=params,
                    _hidden_columns=result_hidden,
                )
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, explicit_timeout=(to is not None)
                )
                if should_reraise:
                    raise
            else:
                hook_res = (
                    self._after_hook_result(result, hidden_cols)
                    if keep_hidden_for_hydration
                    else result
                )
                self._run_after_hooks_sync(
                    stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
                )
                return result
            finally:
                self._release_native_cancel(cancel_handle)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("Session.execute() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                check()
        result = self._execute_bridge_unhooked_sync(
            bridge,
            stmt,
            params,
            q_obj,
            compiled_cols,
            database=db,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=result_hidden,
        )
        hook_res = (
            self._after_hook_result(result, hidden_cols) if keep_hidden_for_hydration else result
        )
        self._run_after_hooks_sync(stmt, hook_res, (time.perf_counter() - start_time) * 1000.0)
        return result

    def _execute_bridge_unhooked_sync(
        self,
        bridge: Any,
        stmt: str,
        params: dict[str, Any],
        q_obj: Query | CompiledQuery | None,
        compiled_cols: tuple[str, ...] | None,
        *,
        database: str | None,
        timeout: float | None,
        tx_metadata: dict[str, Any] | None,
        bookmarks: tuple[str, ...] | None,
        hidden_columns: frozenset[str] = frozenset(),
    ) -> ExecutionResult:
        """Executes ``bridge.execute`` without firing session hooks."""
        raw_records = self._call_wrapped_fallback(
            bridge,
            lambda: call_with_supported_options(
                bridge.execute,
                stmt,
                params,
                engine=_bridge_engine_name(bridge),
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            statement=stmt,
        )
        return self._build_bridge_execution_result(
            raw_records,
            stmt,
            params,
            q_obj,
            compiled_cols,
            hidden_columns=hidden_columns,
        )

    def execute_to_polars(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> pl.DataFrame:
        """Executes a query and streams results directly into a Polars DataFrame.

        ``read_only=True`` can only tighten this call; it is rejected inside a
        read-write transaction and requires the native backend.
        """
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement, parameters, read_only=read_only
        )
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        result = self._execute_to_polars_impl(
            query_or_statement,
            parameters,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=read_only,
            _prepared=(stmt, params, q_obj),
            _compiled_columns=compiled_cols,
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        result = _drop_hidden_polars(result, hidden_cols)
        return self._finish_columnar_hooks_sync(stmt, params, result, start_time)

    def _execute_to_polars_impl(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        _prepared: tuple[str, dict[str, Any], Query | CompiledQuery | None] | None = None,
        _compiled_columns: tuple[str, ...] | None = None,
    ) -> pl.DataFrame:
        """Executes a query and streams results directly into a Polars DataFrame.

        When running on the native network backend, streams Arrow C data directly
        into Polars without intermediate Python dict allocation or ExecutionResult overhead.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            read_only: Optional per-call read-only override that can only tighten the session.

        Returns:
            Columnar Polars DataFrame containing the result records.
        """
        if _prepared is not None:
            stmt, params, q_obj = _prepared
            compiled_cols = _compiled_columns_for(q_obj, _compiled_columns)
        else:
            stmt, params, q_obj, compiled_cols = self._prepare_execution(
                query_or_statement, parameters, read_only=read_only
            )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq:
                self._ensure_tx_pgq_support_sync(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            return active._execute_to_polars_sync(
                stmt,
                params,
                database=db,
                timeout=eff_to,
                tx_metadata=meta,
                bookmarks=bms,
                columns=compiled_cols,
                hidden_columns=hidden_cols,
            )

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err: VoyagerError | RuntimeError | None = None
            cancel_handle = self._new_native_cancel()
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support_sync", None)
                    if callable(check):
                        check()
                arrow_execute = getattr(self._native_client, "execute_arrow_sync", None)
                if callable(arrow_execute):
                    opt_kwargs = self._native_option_kwargs(
                        arrow_execute,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = (
                        arrow_execute(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else arrow_execute(stmt, params)
                    )
                else:
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.execute_sync,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = (
                        self._native_client.execute_sync(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.execute_sync(stmt, params)
                    )
                self._record_native_success()
                return _stream_to_polars(native_res.stream)
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, explicit_timeout=(to is not None)
                )
                if should_reraise:
                    raise
            finally:
                self._release_native_cancel(cancel_handle)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("Session.execute_to_polars() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                check()
        polars_execute = resolve_own_bridge_method(bridge, "execute_to_polars")
        if polars_execute is not None:
            return self._call_wrapped_fallback(
                bridge,
                lambda: call_with_supported_options(
                    polars_execute,
                    stmt,
                    params,
                    engine=_bridge_engine_name(bridge),
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                statement=stmt,
            )
        arrow_execute = resolve_own_bridge_method(bridge, "execute_to_arrow")
        if arrow_execute is not None:
            table = self._call_wrapped_fallback(
                bridge,
                lambda: call_with_supported_options(
                    arrow_execute,
                    stmt,
                    params,
                    engine=_bridge_engine_name(bridge),
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                statement=stmt,
            )
            return _arrow_table_to_polars(table, hidden_cols)
        res = self._execute_bridge_unhooked_sync(
            bridge,
            stmt,
            params,
            q_obj,
            compiled_cols,
            database=db,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=hidden_cols,
        )
        return res.to_polars()

    def execute_to_arrow(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> pa.Table:
        """Executes a query and exports results directly into an Apache Arrow Table.

        ``read_only=True`` can only tighten this call; it is rejected inside a
        read-write transaction and requires the native backend.
        """
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement, parameters, read_only=read_only
        )
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)
        result = self._execute_to_arrow_impl(
            query_or_statement,
            parameters,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=read_only,
            _prepared=(stmt, params, q_obj),
            _compiled_columns=compiled_cols,
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        result = _drop_hidden_arrow(result, hidden_cols)
        return self._finish_columnar_hooks_sync(stmt, params, result, start_time)

    def _execute_to_arrow_impl(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        _prepared: tuple[str, dict[str, Any], Query | CompiledQuery | None] | None = None,
        _compiled_columns: tuple[str, ...] | None = None,
    ) -> pa.Table:
        """Executes a query and exports results directly into an Apache Arrow Table.

        When running on the native network backend, streams Arrow C data directly
        into PyArrow without intermediate Python dict allocation.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            read_only: Optional per-call read-only override that can only tighten the session.

        Returns:
            PyArrow Table containing the result records.
        """
        if _prepared is not None:
            stmt, params, q_obj = _prepared
            compiled_cols = _compiled_columns_for(q_obj, _compiled_columns)
        else:
            stmt, params, q_obj, compiled_cols = self._prepare_execution(
                query_or_statement, parameters, read_only=read_only
            )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq:
                self._ensure_tx_pgq_support_sync(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            return active._execute_to_arrow_sync(
                stmt,
                params,
                database=db,
                timeout=eff_to,
                tx_metadata=meta,
                bookmarks=bms,
                columns=compiled_cols,
            )

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err = None
            cancel_handle = self._new_native_cancel()
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support_sync", None)
                    if callable(check):
                        check()
                arrow_execute = getattr(self._native_client, "execute_arrow_sync", None)
                if callable(arrow_execute):
                    opt_kwargs = self._native_option_kwargs(
                        arrow_execute,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = (
                        arrow_execute(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else arrow_execute(stmt, params)
                    )
                else:
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.execute_sync,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = (
                        self._native_client.execute_sync(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.execute_sync(stmt, params)
                    )
                self._record_native_success()
                return _stream_to_arrow(native_res.stream)
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, explicit_timeout=(to is not None)
                )
                if should_reraise:
                    raise
            finally:
                self._release_native_cancel(cancel_handle)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("Session.execute_to_arrow() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                check()
        arrow_execute = resolve_own_bridge_method(bridge, "execute_to_arrow")
        if arrow_execute is not None:
            return self._call_wrapped_fallback(
                bridge,
                lambda: call_with_supported_options(
                    arrow_execute,
                    stmt,
                    params,
                    engine=_bridge_engine_name(bridge),
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                statement=stmt,
            )
        res = self._execute_bridge_unhooked_sync(
            bridge,
            stmt,
            params,
            q_obj,
            compiled_cols,
            database=db,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=hidden_cols,
        )
        return res.to_arrow()

    def stream(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        fetch_size: int = DEFAULT_STREAM_FETCH_SIZE,
        as_format: str = "dicts",
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> ResultStream:
        """Streams a query with a bounded ``fetch_size``-row buffer.

        The stream opens immediately, so syntax errors raise here and
        ``stream.columns`` is available before the first batch. Use it as a
        context manager to release the connection deterministically::

            with session.stream("MATCH (n) RETURN n", fetch_size=1_000) as stream:
                for batch in stream:
                    process(batch)

        Native backends pull rows from Bolt ``PULL {n}``, a PostgreSQL/AGE named
        portal, or a DuckDB Arrow record batch reader. FalkorDB buffers its RESP
        reply (no server cursor exists) and slices it client-side. A native open
        failure may fall back to the bridge; a failure after the first batch is
        always propagated, never re-executed.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw statement string.
            parameters: Query parameters dictionary (if statement is a string).
            fetch_size: Maximum rows per batch (default 4,000). Native backends
                clamp the wire fetch size to 100,000 rows, so a larger value is
                returned as batches of at most 100,000 rows (the rows are
                unchanged); the bridge backend passes the value through as its
                batch size.
            as_format: Batch format: ``"dicts"``, ``"arrow"``, or ``"polars"``.
            database: Optional target database override for this stream.
            timeout: Optional per-operation timeout in seconds applied when opening
                the stream and on each subsequent chunk pull.
            tx_metadata: Optional metadata dictionary for this stream.
            bookmarks: Optional causal bookmarks waited upon before streaming.
            read_only: Optional per-call read-only override. It can only tighten the
                session; ``True`` requires the native backend and is rejected inside
                an existing transaction.

        Returns:
            A :class:`~voyager_ogm.stream.ResultStream` of batches.

        Raises:
            ValueError: If ``fetch_size`` is below 1 or ``as_format`` is unknown.
        """
        if fetch_size < 1:
            raise ValueError("fetch_size must be at least 1")
        _validate_stream_format(as_format)
        stmt, params, q_obj = self._prepare_statement(
            query_or_statement, parameters, read_only=read_only
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        start_time = time.perf_counter()
        self._run_before_hooks_sync(stmt, params)

        def _on_stream_finish(rows: int) -> None:
            hook_result = ExecutionResult(
                None,
                statement=stmt,
                dialect=self._dialect,
                parameters=params,
                row_count=int(rows),
            )
            self._run_after_hooks_sync(
                stmt, hook_result, (time.perf_counter() - start_time) * 1000.0
            )

        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq:
                self._ensure_tx_pgq_support_sync(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            active_stream = active._stream_prepared(
                stmt,
                params,
                fetch_size=fetch_size,
                as_format=as_format,
                database=db,
                timeout=eff_to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            if hasattr(active_stream, "_on_finish"):
                active_stream._on_finish = _on_stream_finish
            if hidden_cols and hasattr(active_stream, "_hidden_columns"):
                active_stream._hidden_columns = hidden_cols
            return active_stream

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err = None
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support_sync", None)
                    if callable(check):
                        check()
                opt_kwargs = self._native_option_kwargs(
                    self._native_client.stream_sync,
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                    read_only=read_only,
                )
                native_stream = (
                    self._native_client.stream_sync(stmt, params, fetch_size, **opt_kwargs)
                    if opt_kwargs
                    else self._native_client.stream_sync(stmt, params, fetch_size)
                )
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e,
                    operation="stream",
                    explicit_timeout=(to is not None),
                )
                if should_reraise:
                    raise
            else:
                self._remember_server_info_from(native_stream)
                self._record_native_success()
                has_explicit_timeout = to is not None

                def _on_sync_stream_error(exc: Exception) -> None:
                    if (
                        has_explicit_timeout
                        and isinstance(exc, VoyagerError)
                        and getattr(exc, "code", None) == "TIMEOUT"
                    ):
                        return
                    self._record_native_failure(exc)

                stream = ResultStream(
                    native_stream,
                    statement=stmt,
                    dialect=self._dialect,
                    as_format=as_format,
                    on_release=self._end_stream,
                    on_error=(_on_sync_stream_error if self._requested_backend == "auto" else None),
                    on_finish=_on_stream_finish,
                    hidden_columns=hidden_cols,
                )
                self._begin_stream()
                return self._track_stream(stream)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("Session.stream() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                check()
        source = self._call_wrapped_fallback(
            bridge,
            lambda: open_bridge_stream(
                bridge,
                stmt,
                params,
                fetch_size,
                database=db,
                timeout=to,
                tx_metadata=meta,
                bookmarks=bms,
            ),
            statement=stmt,
        )
        stream = ResultStream(
            source,
            statement=stmt,
            dialect=self._dialect,
            as_format=as_format,
            on_release=self._end_stream,
            on_finish=_on_stream_finish,
            hidden_columns=hidden_cols,
            wrap_error=lambda exc: self._prepare_fallback_bridge_error(bridge, exc, stmt),
        )
        self._begin_stream()
        return self._track_stream(stream)

    def ping(self) -> bool:
        """Pings the database connection to verify liveness and network connectivity."""
        if self._active_transaction is not None:
            # Route the probe through the transaction's single leased
            # connection; a second pool checkout can deadlock a size-1 pool.
            try:
                self.execute(self._get_ping_statement())
                return True
            except Exception:
                return False
        if self.backend == "native" and self._native_client is not None:
            try:
                if hasattr(self._native_client, "ping_sync"):
                    return bool(self._native_client.ping_sync())
                self.execute(self._get_ping_statement())
                return True
            except Exception:
                return False
        ping_fn = getattr(self._bridge, "ping", None)
        if callable(ping_fn):
            try:
                self._ensure_bridge_not_in_tx()
                return bool(ping_fn())
            except Exception:
                return False
        try:
            self.execute(self._get_ping_statement())
            return True
        except Exception:
            return False

    def health(self) -> SessionHealth:
        """Returns detailed connectivity and circuit breaker diagnostic metadata.

        Executes a lightweight liveness probe through the active backend,
        measures round-trip ping latency, and inspects circuit breaker state.

        Returns:
            Dictionary containing:
            - "status": Overall health status ("healthy", "degraded", or "failing").
            - "backend": Active execution backend ("native" or "bridge").
            - "circuit_state": Circuit breaker state ("closed", "open", or "half_open").
            - "consecutive_failures": Number of consecutive transient failures.
            - "remaining_cooldown_ms": Milliseconds remaining before trial probe if open (0 if closed).
            - "dialect": Active query dialect.
            - "latency_ms": Measured ping round-trip latency in milliseconds.
        """
        t0 = time.perf_counter()
        is_healthy = self.ping()
        latency_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        return self._compute_health_status(is_healthy, latency_ms)

    def server_info(self) -> ServerInfo:
        """Returns server product, version, and negotiated wire protocol metadata."""
        if (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        ):
            info_fn = getattr(self._native_client, "server_info_sync", None)
            if callable(info_fn):
                try:
                    info = info_fn()
                    if isinstance(info, ServerInfo):
                        self._remember_server_info(info)
                        return info
                except Exception as exc:
                    deferred_err, should_reraise = self._handle_native_exception(
                        exc, operation="server_info"
                    )
                    if should_reraise:
                        raise
                    if deferred_err is not None and self._bridge is None:
                        raise deferred_err from deferred_err.__cause__
        if self._bridge is not None and not self._bridge_is_placeholder:
            info_fn = getattr(self._bridge, "server_info", None)
            if callable(info_fn):
                res = info_fn()
                if isinstance(res, ServerInfo):
                    self._remember_server_info(res)
                    return res
        return ServerInfo()

    def run_bulk(self, plan: BulkIngestionPlan, *, dry_run: bool = False) -> BulkExecutionResult:
        """Dispatches and executes a BulkIngestionPlan across the database bridge.

        Args:
            plan: Prepared bulk ingestion plan generated by bulk_create/bulk_upsert.
            dry_run: Compile and validate all batches without sending network requests.

        Returns:
            Execution metrics summary including total batches, records, and elapsed time.
        """
        self._validate_bulk_runtime_parameters(plan)
        self._check_bulk_governance(plan)
        if dry_run:
            return self._simulate_bulk_plan(plan)

        active = self._active_transaction
        if active is not None:
            for batch_item in plan:
                self._run_before_hooks_sync(batch_item.statement, dict(batch_item.parameters))
            start_time = time.perf_counter()
            result = active._execute_bulk_sync(plan)
            for batch_item in plan:
                rows = self._bulk_batch_rows(batch_item)
                self._run_after_hooks_sync(
                    batch_item.statement,
                    self._hook_result_for_batch(batch_item.statement, batch_item.parameters, rows),
                    (time.perf_counter() - start_time) * 1000.0,
                )
            return result

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err = None
            try:
                start_time = time.perf_counter()
                total_batches = 0
                total_records = 0
                statement = plan.statement
                for batch_item in plan:
                    total_batches += 1
                    batch_rows = self._bulk_batch_rows(batch_item)
                    total_records += batch_rows
                    batch_start = time.perf_counter()
                    self._run_before_hooks_sync(batch_item.statement, dict(batch_item.parameters))
                    self._native_client.execute_sync(batch_item.statement, batch_item.parameters)
                    self._run_after_hooks_sync(
                        batch_item.statement,
                        self._hook_result_for_batch(
                            batch_item.statement, batch_item.parameters, batch_rows
                        ),
                        (time.perf_counter() - batch_start) * 1000.0,
                    )
                self._record_native_success()
                return BulkExecutionResult(
                    total_batches=total_batches,
                    total_records=total_records,
                    duration_seconds=time.perf_counter() - start_time,
                    statement=statement,
                )
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, operation="bulk execution"
                )
                if should_reraise:
                    raise
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        bridge = self._require_bridge("Session.run_bulk() fallback")
        self._ensure_bridge_not_in_tx()
        for batch_item in plan:
            self._run_before_hooks_sync(batch_item.statement, dict(batch_item.parameters))
        start_time = time.perf_counter()
        result = self._call_wrapped_fallback(
            bridge,
            lambda: bridge.execute_bulk(plan),
            statement=getattr(plan, "statement", None),
        )
        for batch_item in plan:
            rows = self._bulk_batch_rows(batch_item)
            self._run_after_hooks_sync(
                batch_item.statement,
                self._hook_result_for_batch(batch_item.statement, batch_item.parameters, rows),
                (time.perf_counter() - start_time) * 1000.0,
            )
        return result

    def ingest_parquet(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        model: type[Node],
        mode: Literal["create", "upsert"] = "create",
        key_field: str = "id",
        batch_size: int = 50_000,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Ingests nodes directly from local or cloud Parquet files into the graph database.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            model: Target Node model class.
            mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
            key_field: Unique matching property for upsert mode (default: "id").
            batch_size: Maximum records per batch transaction.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_parquet_ingest_plan(
            model=model,
            source=source,
            mode=mode,
            key_field=key_field,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            storage_options=storage_options,
            **kwargs,
        )
        return self.run_bulk(plan)

    def ingest_csv(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        model: type[Node],
        mode: Literal["create", "upsert"] = "create",
        key_field: str = "id",
        batch_size: int = 50_000,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Ingests nodes directly from local or cloud CSV files into the graph database.

        Note:
            CSV schemas are inferred from a row sample (default 100 rows in Polars);
            for production loads with string IDs (e.g. leading zeros), all-null
            leading columns, or specific formats, pass explicit `dtypes` or
            `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            model: Target Node model class.
            mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
            key_field: Unique matching property for upsert mode (default: "id").
            batch_size: Maximum records per batch transaction.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_csv`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_csv_ingest_plan(
            model=model,
            source=source,
            mode=mode,
            key_field=key_field,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            storage_options=storage_options,
            **kwargs,
        )
        return self.run_bulk(plan)

    def ingest_parquet_relationships(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        rel_model: type[Relationship] | str,
        from_label: str,
        from_key: str,
        to_label: str,
        to_key: str,
        batch_size: int = 50_000,
        properties: list[str] | None = None,
        from_source_field: str | None = None,
        to_source_field: str | None = None,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Ingests edges directly from local or cloud Parquet files into the graph database.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            rel_model: Target Relationship class or relationship type string (e.g. "KNOWS").
            from_label: Source node label.
            from_key: Source node matching property name (e.g. "id").
            to_label: Target node label.
            to_key: Target node matching property name (e.g. "id").
            batch_size: Maximum edges per batch transaction.
            properties: Explicit list of edge properties to set, or None to infer.
            from_source_field: Optional column name in file to map to `from_<from_key>`.
            to_source_field: Optional column name in file to map to `to_<to_key>`.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_parquet_rel_ingest_plan(
            rel_model=rel_model,
            source=source,
            from_label=from_label,
            from_key=from_key,
            to_label=to_label,
            to_key=to_key,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            properties=properties,
            from_source_field=from_source_field,
            to_source_field=to_source_field,
            storage_options=storage_options,
            **kwargs,
        )
        return self.run_bulk(plan)

    def ingest_csv_relationships(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        rel_model: type[Relationship] | str,
        from_label: str,
        from_key: str,
        to_label: str,
        to_key: str,
        batch_size: int = 50_000,
        properties: list[str] | None = None,
        from_source_field: str | None = None,
        to_source_field: str | None = None,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Ingests edges directly from local or cloud CSV files into the graph database.

        Note:
            CSV schemas are inferred from a row sample (default 100 rows in Polars);
            for production loads with string IDs (e.g. leading zeros), all-null
            leading columns, or specific formats, pass explicit `dtypes` or
            `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            rel_model: Target Relationship class or relationship type string (e.g. "KNOWS").
            from_label: Source node label.
            from_key: Source node matching property name (e.g. "id").
            to_label: Target node label.
            to_key: Target node matching property name (e.g. "id").
            batch_size: Maximum edges per batch transaction.
            properties: Explicit list of edge properties to set, or None to infer.
            from_source_field: Optional column name in file to map to `from_<from_key>`.
            to_source_field: Optional column name in file to map to `to_<to_key>`.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_csv`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_csv_rel_ingest_plan(
            rel_model=rel_model,
            source=source,
            from_label=from_label,
            from_key=from_key,
            to_label=to_label,
            to_key=to_key,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            properties=properties,
            from_source_field=from_source_field,
            to_source_field=to_source_field,
            storage_options=storage_options,
            **kwargs,
        )
        return self.run_bulk(plan)

    def flush(self, key_field: str | None = None) -> list[BulkExecutionResult]:
        """Flushes dirty registered entities and staged relationship operations.

        Registered new entities and modified entities are written with a
        database MERGE; renamed fields use their database property name. The
        identity map only controls lookups and instance deduplication, so
        ``register()`` followed by ``flush()`` writes even on a session created
        without ``enable_identity_map``. To create entities without registering
        first, use ``Query.create(...)`` or :meth:`bulk_create` /
        :meth:`bulk_upsert`.

        Args:
            key_field: Explicit key property name, given by attribute or database
                property name, applied to every model; None uses each model's
                declared primary key (falling back to 'id').

        Returns:
            One BulkExecutionResult per model batch that was executed.
            Relationship write results are reported through
            :attr:`last_relationship_results` instead of this list.
        """
        self._check_read_only_write("session flush")
        batches = self._prepare_flush_batches(key_field=key_field)
        tracked_nodes = [node for _, nodes, _ in batches for node in nodes]
        if tracked_nodes:
            self._track_transaction_entities(*tracked_nodes)
        results: list[BulkExecutionResult] = []
        for _, nodes, plan in batches:
            res = self.run_bulk(plan)
            results.append(res)
            for n in nodes:
                if hasattr(n, "clear_dirty"):
                    n.clear_dirty()
                if isinstance(n, Node):
                    self._dirty_nodes.discard(n)
        self._flush_registrations.clear()
        self._last_relationship_results = []
        if self._pending_relationships:
            from voyager_ogm.relationships import flush_pending_relationships

            pending = self._pending_relationships
            self._last_relationship_results = flush_pending_relationships(self, pending)
            self._pending_relationships = []
        return results

    def explore(self, target: Any = None, **kwargs: Any) -> Any:
        """Opens an interactive graph and records visualizer for a Query, DataFrame, or database view.

        Args:
            target: Query instance, Polars DataFrame, or raw query string.
            **kwargs: Styling and layout arguments passed to GraphViewer.

        Returns:
            Interactive GraphViewer component for Marimo, Jupyter, and VS Code.
        """
        from voyager_ogm.query import Query
        from voyager_ogm.viewer import GraphViewer

        if target is None:
            target = "MATCH (n)-[r]->(m) RETURN n, r, m LIMIT 100"

        if isinstance(target, Query):
            return GraphViewer.from_query(target, session=self, **kwargs)
        if isinstance(target, str):
            res = self.execute(target)
            return res.show(**kwargs)
        if hasattr(target, "to_dicts"):
            return GraphViewer.from_polars(target, **kwargs)
        return GraphViewer(nodes=[], edges=[], records=[], **kwargs)

    def create_indexes(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
    ) -> list[str]:
        """Applies only INDEX creation statements to the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed index queries.
        """
        self._check_read_only_write("index creation DDL")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_index_ddl(
            *models, dialect=ctx.dialect, graph_name=target_graph
        )
        applied: list[str] = []
        for stmt in statements:
            try:
                self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        return applied

    def create_constraints(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Applies only CONSTRAINT creation statements to the database session.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        If a statement fails because it requires Neo4j Enterprise Edition (for
        example an existence constraint on Neo4j Community), it is recorded and the
        remaining statements still run; after the loop one `VoyagerError`
        (`SCHEMA_ERROR`) lists every skipped statement. Any other error is re-raised
        immediately.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed constraint queries.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        self._check_read_only_write("constraint creation DDL")
        from voyager_ogm.schema import (
            SchemaManager,
            _is_enterprise_only_constraint_error,
            _is_idempotent_ddl_error,
            _raise_enterprise_constraint_error,
        )

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_constraint_ddl(
            *models,
            dialect=ctx.dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        applied: list[str] = []
        skipped: list[str] = []
        first_err: BaseException | None = None
        for stmt in statements:
            try:
                self.execute(stmt)
            except Exception as exc:
                if _is_enterprise_only_constraint_error(exc):
                    if first_err is None:
                        first_err = exc
                    skipped.append(stmt)
                    continue
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        if skipped and first_err is not None:
            _raise_enterprise_constraint_error(skipped, first_err)
        return applied

    def drop_indexes(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
    ) -> list[str]:
        """Drops only INDEX statements from the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed drop index queries.
        """
        self._check_destructive_operation("DROP INDEX")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_drop_index_ddl(
            *models, dialect=ctx.dialect, graph_name=target_graph
        )
        dropped: list[str] = []
        for stmt in statements:
            try:
                self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=True):
                    continue
                raise
            dropped.append(stmt)
        return dropped

    def drop_constraints(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Drops only CONSTRAINT statements from the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            include_type_constraints: Whether to drop Property Type constraints.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed drop constraint queries.
        """
        self._check_destructive_operation("DROP CONSTRAINT")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_drop_constraint_ddl(
            *models,
            dialect=ctx.dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        dropped: list[str] = []
        for stmt in statements:
            try:
                self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=True):
                    continue
                raise
            dropped.append(stmt)
        return dropped

    def apply_schema(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Applies declarative constraints and indexes (including vector indexes) to the database session.

        If no models are provided, discovers and applies schema for all models registered
        in the global SchemaRegistry.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        Constraints that require Neo4j Enterprise Edition (for example existence
        constraints on Neo4j Community) are recorded while the remaining constraints
        and indexes are still applied; one `VoyagerError` (`SCHEMA_ERROR`) then lists
        every skipped statement. Any other error is re-raised immediately.

        Args:
            *models: Optional Node and Relationship model classes, schema dicts, or model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed DDL query statements.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        self._check_read_only_write("schema DDL application")
        from voyager_ogm.schema import SchemaManager

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        return SchemaManager.apply_schema(
            self,
            *models,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
            context=ctx,
        )

    def vector_search(
        self,
        index_or_model: type[Node] | str | Any,
        query_vector: list[float],
        k: int = 10,
        yield_node: str = "node",
        yield_score: str = "score",
    ) -> ExecutionResult:
        """Executes a vector search query against the database.

        Calls the native/Cypher vector query procedure and yields matched nodes and scores.

        Args:
            index_or_model: Target vector index name (str) or a Node model class declaring a VectorProperty.
            query_vector: Dense embedding vector to query with (list of floats).
            k: Top-k nearest neighbors to retrieve (default: 10).
            yield_node: Yielded variable alias for the matched entity node (default: 'node').
            yield_score: Yielded variable alias for the similarity score (default: 'score').

        Returns:
            ExecutionResult containing matched records with node entities and scores.
        """
        query = Query.vector_search(
            index_or_model,
            query_vector,
            k=k,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=self._dialect,
        )
        return self.execute(query)

    def fulltext_search(
        self,
        index_or_model: type[Node] | type[Relationship] | str | Any,
        query_string: str,
        yield_node: str = "node",
        yield_score: str = "score",
    ) -> ExecutionResult:
        """Executes a full-text search query against the database.

        Calls the engine's full-text search procedure and yields matched entities and scores.

        Args:
            index_or_model: Target full-text index name (str) or a Node/Relationship model class.
            query_string: Full-text search search term or expression.
            yield_node: Yielded variable alias for the matched entity (default: 'node').
            yield_score: Yielded variable alias for the relevance score (default: 'score').

        Returns:
            ExecutionResult containing matched records with entities and scores.
        """
        query = Query.fulltext_search(
            index_or_model,
            query_string,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=self._dialect,
        )
        return self.execute(query)

    # Ergonomic alias for fulltext_search
    text_search = fulltext_search

    def close(self) -> None:
        """Closes open streams, the underlying database bridge and native pool, clearing the identity map.

        Idempotent: a second call is a no-op.
        """
        if self._closed:
            return
        self._closed = True
        for open_stream in self._drain_open_streams_snapshot():
            try:
                close_from_session = getattr(open_stream, "_close_from_session", None)
                if callable(close_from_session):
                    close_from_session()
                else:
                    open_stream.close()
            except Exception:
                logger.warning("Failed to close open result stream during session close")
        active = self._active_transaction
        if active is not None:
            try:
                active.rollback()
            except Exception:
                logger.warning("Failed to roll back active transaction during session close")
            finally:
                if self._active_transaction is active:
                    self._active_transaction = None
        self.clear()
        if self._native_client is not None:
            self._native_client.close()
        if self._bridge is not None:
            self._bridge.close()

    def __enter__(self) -> Session:
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.close()


class AsyncSession(_SessionBase):
    """Asynchronous graph database session coordinator for Voyager OGM.

    Provides non-blocking async/await query execution and bulk ingestion over
    async database drivers (e.g. neo4j.AsyncDriver) or the native Rust network engine.
    """

    def __init__(
        self,
        bridge: Any = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        backend: str = "auto",
        pool_size: int = 10,
        acquire_timeout: float | None = None,
        circuit_cooldown_seconds: float = 30.0,
        circuit_failure_threshold: int = 1,
        fallback: str | None = None,
        graph_name: str | None = None,
        install_duckpgq: bool = False,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool = False,
        protected: bool = False,
        allow_destructive: bool = False,
    ) -> None:
        """Initializes a new asynchronous Voyager Session.

        Args:
            bridge: Pluggable async database driver (neo4j.AsyncDriver, AsyncMockBridge, or URI string).
                If omitted or None, explicitly defaults to an in-memory AsyncMockBridge as a zero-config sandbox.
                Note: Passing an invalid or typo'd URI string fails loudly unless fallback="mock" is passed.
            dialect: Default query dialect for statements generated by this session
                ('cypher', 'cypher_25', 'falkordb', 'iso_gql', 'sql_pgq', 'duck_pgq', 'age', 'apache_age').
                If None, defaults to global config setting. Note: ``cypher_25`` statements
                assume a Cypher-25-default database (new Neo4j 2026.02+ databases); callers
                targeting a Cypher-5-default database must prepend ``CYPHER 25 ``. A session whose
                detected server product is Memgraph compiles its Cypher ``Query`` objects with
                ``engine="memgraph"``, refusing time shapes and durations outside Memgraph's
                accepted grammar with ``UNSUPPORTED_FEATURE``. A session targeting FalkorDB (its
                URI scheme, session dialect ``falkordb``/``falkor``, detected FalkorDB product, or
                detected Redis/Valkey product) compiles its Cypher-family ``Query`` objects
                (including ``cypher_25`` and aliases) with ``engine="falkordb"`` and the FalkorDB
                graph module version read for that connection (``ServerInfo.module_version``, e.g.
                ``6.0.4``; ``ServerInfo.version`` keeps the Redis/Valkey version), re-reading it for
                each guarded shape on Python bridges and per physical connection on native, and
                refusing a ``UNION`` inside a ``CALL { ... }`` subquery on affected, unknown, 5.x,
                7.x or later, or missing versions (4.22.6 or later on the 4.x line and 6.x releases
                are fixed). A plain Redis/Valkey product is treated as FalkorDB with an unknown
                version unless ``module_version`` is known. Neo4j sessions never set an engine.
                These guards inspect only ``Query`` objects compiled here; raw statement strings and
                precompiled ``CompiledQuery`` objects are sent as written and are not AST-inspected.
                A guarded literal whose server product is still unknown fails closed with
                ``UNSUPPORTED_FEATURE`` asking for an explicit ``engine=`` instead of sending.
            enable_identity_map: Enable the session-scoped identity map (defaults to True;
                pass ``enable_identity_map=False`` or set ``VOYAGER_IDENTITY_MAP=false`` to
                disable it). Async sessions have the same guarantees as ``Session``: model
                queries, ``hydrate``, ``register``, relationship navigation, and
                ``selectinload`` return the same Python object with pending edits intact;
                ``get(Model, pk)`` is a zero-I/O ``(storage_label, primary_key)`` lookup.
                Nodes key by native element identity on Neo4j, Memgraph, Apache AGE, and
                Relate, by ``(storage_label, primary_key)`` on FalkorDB models with a
                declared primary key or an ``id`` field (only models with neither fall back
                to raw ``id(n)``) and on SQL/PGQ, DuckPGQ, and ISO GQL; relationships use
                element identity where available, otherwise a declared primary key. Clean
                objects are held weakly and unflushed entities strongly until
                ``flush()``/``save()`` (nodes) or ``clear()``/``evict()``/rollback. Raw
                ``execute``, streams, columnar exports, bulk writes, and ``Query`` writes do
                not hydrate or refresh the map; ``clear()`` clears it, ``evict()`` removes
                one entity, and rollback restores the transaction/unit-of-work snapshot.
                With ``enable_identity_map=False``, model queries, relationship navigation,
                and ``selectinload`` return attached instances that are not registered for
                flush; explicit ``register()`` and ``save()`` still write.
            optimize: Enable/disable AST query optimization, or specify level ('standard', 'aggressive', 'none', True, False).
                If None, defaults to global config setting.
            optimization_level: Explicit optimization level ('standard', 'aggressive', 'none').
            backend: Query execution engine ('native', 'bridge', or 'auto'). When 'native' or 'auto',
                uses the native Rust async network engine (`voyager-drivers`) over raw sockets with connection
                pooling and direct wire-to-Arrow streaming, falling back to 'bridge' if unavailable.
            pool_size: Connection pool capacity for native network engine connections (default 10).
            acquire_timeout: Seconds to wait for a pooled connection before raising ``PoolExhausted``
                (native ``None`` keeps the pool default of 30 seconds).
            circuit_cooldown_seconds: Cooldown duration in seconds before attempting to probe native re-enablement.
            circuit_failure_threshold: Number of consecutive transient failures before opening the circuit breaker (default 1).
            fallback: Strategy when connection initialization fails (e.g. fallback="mock" for testing).
            graph_name: Apache AGE or SQL:2023 PGQ graph name to target for queries, bulk ingestion,
                transactions, and session flushes. Serves as the single source of truth for this session,
                overriding any bridge or URI graph name. For Apache AGE, defaults to "age_graph";
                for FalkorDB over Redis, defaults to "voyager_graph".
            install_duckpgq: For a DuckDB session with the ``duck_pgq``/``duckpgq`` dialect,
                install the DuckPGQ extension before loading it when it is not already
                available. Off by default because installing downloads the extension;
                without it a missing extension raises an error naming
                ``INSTALL duckpgq FROM community;``.
                A connection that already ran ``LOAD duckpgq;`` is left untouched.
            database: Optional default target database name for session operations.
            timeout: Optional default per-call timeout in seconds.
            tx_metadata: Optional default transaction metadata mapping.
            bookmarks: Optional default causal consistency bookmarks.
            read_only: Reject mutating queries client-side and enforce read-only access at
                the wire level (Bolt ``mode: "r"`` with an explicit read-only transaction
                for Memgraph auto-commit statements and streams, PostgreSQL read-only
                transactions, FalkorDB ``GRAPH.RO_QUERY`` over Redis, DuckDB read-only
                statement classification with ``autoinstall_known_extensions=false``).
                ``read_only`` is a guardrail, not an authorization
                boundary: database-role permissions are the authorization boundary. For
                PostgreSQL and Apache AGE bridges, ``standard_conforming_strings`` is read
                from the connection and ``DO`` / ``COPY`` / lexical errors are refused before
                sending to the server. On client-side read-only paths (DuckDB, FalkorDB,
                Relate, and Bolt where the server product is not positively recognised as
                Neo4j or Memgraph), statements and compiled queries are classified with the
                target engine's rules and refused with ``READ_ONLY_VIOLATION`` unless
                proven read-only; backticked names are treated as quoted identifiers.
                Runtime parameters may not use the reserved ``__v`` prefix in any mode.
                A backend that cannot enforce read-only raises ``READ_ONLY_UNSUPPORTED`` at
                construction instead of running writes.
            protected: Block destructive ``Query``, ``CompiledQuery``, raw statement string,
                schema drops and destructive or unclassifiable bulk-plan statements unless
                ``allow_destructive=True`` is also set. ``Query`` and ``CompiledQuery`` run
                parameter-aware classification over the merged runtime parameters (rejecting
                keys with the reserved ``__v`` prefix in every mode); ``CompiledQuery`` without
                destructive metadata and raw statement strings are lexed with the target
                engine's rules and refuse destructive clauses, schema and admin statements,
                lexical errors, unknown statement kinds and any procedure call in a
                Cypher statement that is not on its Cypher target's read-only allowlist (including
                calls after ``YIELD``, after another ``CALL``, or inside subqueries; PostgreSQL,
                PostgreSQL SQL/PGQ, Apache AGE outer SQL and ``cypher()`` bodies and DuckDB have
                no known read procedures, so SQL ``CALL`` is refused there and on target
                ``unknown``; DuckDB keeps its own SQL read-statement allowlist including
                plain ``FROM``-first, ``PIVOT`` and ``UNPIVOT`` forms), classify SQL
                ``SELECT ... INTO`` as a schema-creating write when a statement whose main verb is
                ``SELECT`` (including after ``WITH``/CTEs and inside ``EXPLAIN``) has any top-level
                ``INTO`` keyword not directly preceded by ``AS`` or ``.`` and not part of
                ``INSERT INTO``, ``MERGE INTO`` or ``COPY ... INTO``, and treat backticked names as
                quoted identifiers rather than keywords.
            allow_destructive: Explicitly permit destructive operations on a protected session.
        """
        super().__init__(
            bridge=bridge,
            dialect=dialect,
            enable_identity_map=enable_identity_map,
            optimize=optimize,
            optimization_level=optimization_level,
            backend=backend,
            pool_size=pool_size,
            acquire_timeout=acquire_timeout,
            is_async=True,
            circuit_cooldown_seconds=circuit_cooldown_seconds,
            circuit_failure_threshold=circuit_failure_threshold,
            fallback=fallback,
            graph_name=graph_name,
            install_duckpgq=install_duckpgq,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
        )

    @classmethod
    def from_profile(
        cls,
        profile: str | None = None,
        *,
        path: str | os.PathLike[str] | None = None,
        env_file: str | os.PathLike[str] | None = None,
        dialect: str | None = None,
        enable_identity_map: bool | None = None,
        optimize: bool | str | None = None,
        optimization_level: str | None = None,
        backend: str = "auto",
        pool_size: int = 10,
        acquire_timeout: float | None = None,
        circuit_cooldown_seconds: float = 30.0,
        circuit_failure_threshold: int = 1,
        fallback: str | None = None,
        graph_name: str | None = None,
        install_duckpgq: bool = False,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
    ) -> Self:
        """Creates an ``AsyncSession`` from a named profile in ``voyager.toml`` / ``pyproject.toml``."""
        resolved = Session._resolve_profile_kwargs(
            profile,
            path=path,
            env_file=env_file,
            dialect=dialect,
            enable_identity_map=enable_identity_map,
            optimize=optimize,
            optimization_level=optimization_level,
            graph_name=graph_name,
            database=database,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
        )
        return cls(
            resolved["bridge"],
            dialect=resolved["dialect"],
            enable_identity_map=resolved["enable_identity_map"],
            optimize=resolved["optimize"],
            optimization_level=resolved["optimization_level"],
            backend=backend,
            pool_size=pool_size,
            acquire_timeout=acquire_timeout,
            circuit_cooldown_seconds=circuit_cooldown_seconds,
            circuit_failure_threshold=circuit_failure_threshold,
            fallback=fallback,
            graph_name=resolved["graph_name"],
            install_duckpgq=install_duckpgq,
            database=resolved["database"],
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=resolved["read_only"],
            protected=resolved["protected"],
            allow_destructive=resolved["allow_destructive"],
        )

    @property
    def bridge(self) -> AsyncDatabaseBridge:
        """Active async database bridge."""
        return self._require_bridge("session.bridge")

    @overload
    def query(
        self,
        target_or_query: type[_NodeT],
        *,
        model: type[_OverrideNodeT],
    ) -> AsyncBoundQuery[_OverrideNodeT]: ...

    @overload
    def query(
        self,
        target_or_query: type[_NodeT],
        *,
        model: None = None,
    ) -> AsyncBoundQuery[_NodeT]: ...

    @overload
    def query(
        self,
        target_or_query: Query | Node | AliasProxy[_AliasT],
    ) -> AsyncBoundQuery[dict[str, object]]: ...

    @overload
    def query(self, target_or_query: str | None) -> AsyncBoundQuery[dict[str, object]]: ...

    def query(
        self,
        target_or_query: type[_NodeT] | Query | Node | AliasProxy[_AliasT] | str | None,
        *,
        model: type[_OverrideNodeT] | None = None,
    ) -> (
        AsyncBoundQuery[_NodeT]
        | AsyncBoundQuery[_OverrideNodeT]
        | AsyncBoundQuery[dict[str, object]]
    ):
        """Creates a fluent async query bound to this session for direct execution and export.

        Passing a ``Node`` model class projects its declared scalar columns and
        returns model instances from ``.all()`` and ``.first()``, hydrated
        through ``Node.from_graph_node`` on the projected property map. On
        Cypher-family dialects (Neo4j, Memgraph, FalkorDB, Apache AGE, Relate)
        a projected ``None`` is an absent graph property and is omitted so
        declared defaults apply; on SQL/PGQ and DuckPGQ dialects a SQL ``NULL``
        column is an explicit value passed as ``None`` and preserved by
        ``Node.from_graph_node`` (including over a nullable field default).
        With the identity map enabled, a keyed instance already in the map is
        returned unchanged with its pending edits preserved; otherwise the new
        instance is registered clean. On ``sql_pgq``, ``duck_pgq`` and
        ``iso_gql``, which return no element identity, a model with no primary
        key and no ``id`` property, and rows with a null identity key (such as
        a nullable ``id`` fallback), hydrate without identity-map
        registration; on dialects that return element identity (``cypher``,
        ``cypher_25``, ``memgraph``, ``falkordb``, ``age``) such nodes are
        mapped by element identity. With ``enable_identity_map=False`` read
        results are attached but not registered. A model with no declared
        scalar fields still returns model
        instances, one per matched row, on dialects that accept whole-entity
        ``RETURN``; ``sql_pgq`` and ``duck_pgq`` raise the coded
        ``UNSUPPORTED_FEATURE`` projection error. Passing a ``Query``, model
        instance, alias proxy, variable name or ``None`` keeps dictionary rows;
        ``.return_(...)`` on a model query switches back to dictionary rows, and
        an explicitly aliased projection (for example
        ``return_(name=Model.name)``) keeps the same result-column names on
        every dialect.

        Args:
            target_or_query: Model class, model instance, alias proxy, variable name, None, or Query builder.
            model: Optional explicit Node subclass override for ambiguous polymorphic label-set ties.

        Returns:
            AsyncBoundQuery builder with .where(), .return_(), .to_networkx(), and .execute() methods.
        """
        return AsyncBoundQuery(self, target_or_query, model=model)

    def transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> AsyncTransaction:
        """Creates a real async database transaction for this session.

        Use ``async with session.transaction() as tx:``. The transaction begins on
        entry; every execution path issued while it is active is routed through it.

        Args:
            database: Optional target database override for the transaction.
            timeout: Optional transaction timeout in seconds.
            tx_metadata: Optional metadata dictionary attached to the transaction.
            bookmarks: Optional causal bookmarks waited upon before starting.

        Returns:
            A pending AsyncTransaction.

        Raises:
            RuntimeError: If a transaction is already active on this session.
        """
        return AsyncTransaction(
            self,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

    async def _execute_on_transaction(
        self,
        tx: AsyncTransaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        dry_run: bool = False,
    ) -> ExecutionResult:
        """Executes a query directly on the given asynchronous transaction."""
        await self._ensure_compile_engine_probed(query_or_statement, dry_run=dry_run)
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement, parameters, enforce_governance=True, dry_run=dry_run
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if not dry_run and self._is_postgres_sql_pgq_query(query_or_statement):
            await self._ensure_tx_pgq_support(tx)
        start_time = time.perf_counter()
        await self._run_before_hooks_async(stmt, params)
        if dry_run:
            result = ExecutionResult(
                [],
                statement=stmt,
                query=q_obj,
                dialect=self._dialect,
                columns=compiled_cols,
                parameters=params,
                dry_run=True,
                validated=self._input_validated(query_or_statement),
                _hidden_columns=hidden_cols,
            )
            await self._run_after_hooks_async(
                stmt, result, (time.perf_counter() - start_time) * 1000.0
            )
            return result
        tx_result = await tx._execute(
            stmt,
            params,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        result = self._format_tx_result(
            tx,
            tx_result,
            stmt,
            q_obj,
            parameters=params,
            columns=compiled_cols,
            _hidden_columns=hidden_cols,
        )
        await self._run_after_hooks_async(stmt, result, (time.perf_counter() - start_time) * 1000.0)
        return result

    async def _execute_to_polars_on_transaction(
        self,
        tx: AsyncTransaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> pl.DataFrame:
        """Executes a query directly on the given async transaction and returns Polars."""
        await self._ensure_compile_engine_probed(query_or_statement)
        stmt, params, q_obj, compiled_cols = self._prepare_execution(query_or_statement, parameters)
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if self._is_postgres_sql_pgq_query(query_or_statement):
            await self._ensure_tx_pgq_support(tx)
        start_time = time.perf_counter()
        await self._run_before_hooks_async(stmt, params)
        result = await tx._execute_to_polars(
            stmt,
            params,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            columns=compiled_cols,
            hidden_columns=hidden_cols,
        )
        result = _drop_hidden_polars(result, hidden_cols)
        return await self._finish_columnar_hooks_async(stmt, params, result, start_time)

    async def _execute_to_arrow_on_transaction(
        self,
        tx: AsyncTransaction,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> pa.Table:
        """Executes a query directly on the given async transaction and returns Arrow."""
        await self._ensure_compile_engine_probed(query_or_statement)
        stmt, params, q_obj, compiled_cols = self._prepare_execution(query_or_statement, parameters)
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if self._is_postgres_sql_pgq_query(query_or_statement):
            await self._ensure_tx_pgq_support(tx)
        start_time = time.perf_counter()
        await self._run_before_hooks_async(stmt, params)
        result = await tx._execute_to_arrow(
            stmt,
            params,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            columns=compiled_cols,
        )
        result = _drop_hidden_arrow(result, hidden_cols)
        return await self._finish_columnar_hooks_async(stmt, params, result, start_time)

    async def _open_async_tx_stream_source(
        self,
        tx: AsyncTransaction,
        statement: str,
        parameters: dict[str, object] | None,
        *,
        fetch_size: int,
        database: str | None,
        timeout: float | None,
        tx_metadata: Mapping[str, object] | None,
        bookmarks: Sequence[str] | None,
        ensure_pgq: bool,
    ) -> object:
        """Opens the raw stream source for an already-prepared async transaction statement."""
        if ensure_pgq:
            await self._ensure_tx_pgq_support(tx)
        opt_kwargs: dict[str, object] = {}
        if database is not None:
            opt_kwargs["database"] = database
        if timeout is not None:
            opt_kwargs["timeout"] = timeout
        if tx_metadata is not None:
            opt_kwargs["tx_metadata"] = dict(tx_metadata)
        if bookmarks is not None:
            opt_kwargs["bookmarks"] = list(bookmarks)
        if tx.backend == "native":
            driver_tx = tx._driver_tx
            return await (
                driver_tx.stream(statement, parameters, fetch_size, **opt_kwargs)
                if opt_kwargs
                else driver_tx.stream(statement, parameters, fetch_size)
            )
        stream_fn = getattr(tx._driver_tx, "stream", None)
        if not callable(stream_fn):
            raise NotImplementedError(
                f"{type(tx._driver_tx).__name__} does not support streaming; "
                "use a native backend, DuckDB, PostgreSQL/AGE, or Neo4j/Memgraph"
            )
        return await tx._acall_bridge_tx(
            lambda: call_with_supported_options(
                stream_fn,
                statement,
                parameters,
                fetch_size,
                engine=_bridge_engine_name(getattr(self, "_bridge", tx._driver_tx)),
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
                in_transaction=True,
            ),
            statement=statement,
        )

    async def _execute_for_hydration_async(self, query: Query) -> list[dict[str, Any]]:
        res = await self._execute_async_internal(query, keep_hidden_for_hydration=True)
        return res.all()

    async def execute(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        dry_run: bool = False,
        read_only: bool | None = None,
    ) -> ExecutionResult:
        """Asynchronously executes a Query object, CompiledQuery, or raw statement string.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
                Engine guards (Memgraph temporal literals and the FalkorDB
                UNION-in-CALL guard) inspect only ``Query`` objects compiled here;
                raw statement strings and precompiled ``CompiledQuery`` objects are
                sent as written and are not AST-inspected.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            dry_run: Compile and validate parameters without performing network I/O. The
                engine-target guard applies only when an engine was already detected on
                this session (for example by ``await server_info()``) or supplied
                explicitly; a fresh ``dry_run`` never probes the server. Non-dry-run guarded
                literals fail closed when the product is unknown instead of sending.
            read_only: Optional per-call read-only override on the native backend. It can
                only make this call stricter; ``False`` does not weaken a read-only session.

        Returns:
            ExecutionResult containing rows, SQLAlchemy mappings/scalars access, and graph entity extraction.
        """
        return await self._execute_async_internal(
            query_or_statement,
            parameters,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            dry_run=dry_run,
            read_only=read_only,
            keep_hidden_for_hydration=False,
        )

    async def _execute_async_internal(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        dry_run: bool = False,
        read_only: bool | None = None,
        keep_hidden_for_hydration: bool = False,
        dialect_override: str | None = None,
    ) -> ExecutionResult:
        await self._ensure_compile_engine_probed(query_or_statement, dry_run=dry_run)
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement,
            parameters,
            enforce_governance=True,
            read_only=read_only,
            dry_run=dry_run,
            dialect_override=dialect_override,
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        result_hidden = frozenset() if keep_hidden_for_hydration else hidden_cols
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq and not dry_run:
                await self._ensure_tx_pgq_support(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            start_time = time.perf_counter()
            await self._run_before_hooks_async(stmt, params)
            if dry_run:
                result = ExecutionResult(
                    [],
                    statement=stmt,
                    query=q_obj,
                    dialect=self._dialect,
                    columns=compiled_cols,
                    parameters=params,
                    dry_run=True,
                    validated=self._input_validated(query_or_statement),
                    _hidden_columns=result_hidden,
                )
                hook_res = (
                    self._after_hook_result(result, hidden_cols)
                    if keep_hidden_for_hydration
                    else result
                )
                await self._run_after_hooks_async(
                    stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
                )
                return result
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            tx_result = await active._execute(
                stmt,
                params,
                database=db,
                timeout=eff_to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            result = self._format_tx_result(
                active,
                tx_result,
                stmt,
                q_obj,
                parameters=params,
                columns=compiled_cols,
                _hidden_columns=result_hidden,
            )
            hook_res = (
                self._after_hook_result(result, hidden_cols)
                if keep_hidden_for_hydration
                else result
            )
            await self._run_after_hooks_async(
                stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
            )
            return result

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        start_time = time.perf_counter()
        await self._run_before_hooks_async(stmt, params)
        if dry_run:
            result = ExecutionResult(
                [],
                statement=stmt,
                query=q_obj,
                dialect=self._dialect,
                columns=compiled_cols,
                parameters=params,
                dry_run=True,
                validated=self._input_validated(query_or_statement),
                _hidden_columns=result_hidden,
            )
            hook_res = (
                self._after_hook_result(result, hidden_cols)
                if keep_hidden_for_hydration
                else result
            )
            await self._run_after_hooks_async(
                stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
            )
            return result

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err: VoyagerError | RuntimeError | None = None
            cancel_handle = self._new_native_cancel()
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support", None)
                    if callable(check):
                        await check()
                if (
                    db is None
                    and to is None
                    and meta is None
                    and bms is None
                    and _RsNativeClient is not None
                    and isinstance(self._native_client, _RsNativeClient)
                ):
                    native_res = await self._native_client.execute(
                        stmt, params, cancel=cancel_handle, read_only=read_only
                    )
                else:
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.execute,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = await (
                        self._native_client.execute(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.execute(stmt, params)
                    )
                self._record_native_success()
                result = self._native_execution_result(
                    native_res,
                    stmt,
                    q_obj,
                    parameters=params,
                    _hidden_columns=result_hidden,
                )
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, explicit_timeout=(to is not None)
                )
                if should_reraise:
                    raise
            else:
                hook_res = (
                    self._after_hook_result(result, hidden_cols)
                    if keep_hidden_for_hydration
                    else result
                )
                await self._run_after_hooks_async(
                    stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
                )
                return result
            finally:
                self._release_native_cancel(cancel_handle)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("AsyncSession.execute() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                await check()
        result = await self._execute_bridge_unhooked_async(
            bridge,
            stmt,
            params,
            q_obj,
            compiled_cols,
            database=db,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=result_hidden,
        )
        hook_res = (
            self._after_hook_result(result, hidden_cols) if keep_hidden_for_hydration else result
        )
        await self._run_after_hooks_async(
            stmt, hook_res, (time.perf_counter() - start_time) * 1000.0
        )
        return result

    async def _execute_bridge_unhooked_async(
        self,
        bridge: Any,
        stmt: str,
        params: dict[str, Any],
        q_obj: Query | CompiledQuery | None,
        compiled_cols: tuple[str, ...] | None,
        *,
        database: str | None,
        timeout: float | None,
        tx_metadata: dict[str, Any] | None,
        bookmarks: tuple[str, ...] | None,
        hidden_columns: frozenset[str] = frozenset(),
    ) -> ExecutionResult:
        """Awaits ``bridge.execute`` without firing session hooks."""
        raw_records = await self._acall_wrapped_fallback(
            bridge,
            lambda: call_with_supported_options(
                bridge.execute,
                stmt,
                params,
                engine=_bridge_engine_name(bridge),
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            statement=stmt,
        )
        return self._build_bridge_execution_result(
            raw_records,
            stmt,
            params,
            q_obj,
            compiled_cols,
            hidden_columns=hidden_columns,
        )

    @_mark_coroutine_function
    def execute_to_polars(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> Coroutine[Any, Any, pl.DataFrame]:
        """Asynchronously executes a query and streams results into a Polars DataFrame.

        ``read_only=True`` can only tighten this call; it is rejected inside a
        read-write transaction and requires the native backend.
        """
        caller = capture_caller_location()

        async def _run() -> pl.DataFrame:
            with with_caller_location(caller):
                await self._ensure_compile_engine_probed(query_or_statement)
                stmt, params, q_obj, compiled_cols = self._prepare_execution(
                    query_or_statement, parameters, read_only=read_only
                )
                start_time = time.perf_counter()
                await self._run_before_hooks_async(stmt, params)
                result = await self._execute_to_polars_impl(
                    query_or_statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    read_only=read_only,
                    _prepared=(stmt, params, q_obj),
                    _compiled_columns=compiled_cols,
                )
                hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
                result = _drop_hidden_polars(result, hidden_cols)
                return await self._finish_columnar_hooks_async(stmt, params, result, start_time)

        return _run()

    @_mark_coroutine_function
    def _execute_to_polars_impl(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        _prepared: tuple[str, dict[str, Any], Query | CompiledQuery | None] | None = None,
        _compiled_columns: tuple[str, ...] | None = None,
    ) -> Coroutine[Any, Any, pl.DataFrame]:
        """Asynchronously executes a query and streams results into a Polars DataFrame.

        When running on the native network backend, streams Arrow C data directly
        into Polars without intermediate Python dict allocation or ExecutionResult overhead.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            read_only: Optional per-call read-only override that can only tighten the session.

        Returns:
            Columnar Polars DataFrame containing the result records.
        """
        caller = capture_caller_location()

        async def _run() -> pl.DataFrame:
            with with_caller_location(caller):
                if _prepared is not None:
                    stmt, params, q_obj = _prepared
                    compiled_cols = _compiled_columns_for(q_obj, _compiled_columns)
                else:
                    await self._ensure_compile_engine_probed(query_or_statement)
                    stmt, params, q_obj, compiled_cols = self._prepare_execution(
                        query_or_statement, parameters, read_only=read_only
                    )
                hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
                ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
                per_call_read_only = read_only is True and not self._read_only
                if per_call_read_only and self._native_client is None:
                    raise VoyagerError(
                        "per-call read_only=True requires the native backend with an open client",
                        code="READ_ONLY_UNSUPPORTED",
                        context={"layer": "execution"},
                    )

                active = self._active_transaction
                if active is not None:
                    if per_call_read_only:
                        raise ReadOnlyViolation(
                            "per-call read_only=True cannot be enforced inside an existing transaction",
                            code="READ_ONLY_VIOLATION",
                            context={"layer": "execution"},
                        )
                    if ensure_pgq:
                        await self._ensure_tx_pgq_support(active)
                    db, to, meta, bms = validate_call_options(
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                    )
                    eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
                    return await active._execute_to_polars(
                        stmt,
                        params,
                        database=db,
                        timeout=eff_to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        columns=compiled_cols,
                        hidden_columns=hidden_cols,
                    )

                db, to, meta, bms = self._resolve_call_options(
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                )

                should_try_native = (
                    self._native_client is not None
                    and self._requested_backend in ("native", "auto")
                    and self._circuit_router.should_route_native()
                )

                if should_try_native:
                    deferred_err: VoyagerError | RuntimeError | None = None
                    cancel_handle = self._new_native_cancel()
                    try:
                        if ensure_pgq:
                            check = getattr(self._native_client, "ensure_pgq_support", None)
                            if callable(check):
                                await check()
                        arrow_execute = getattr(self._native_client, "execute_arrow", None)
                        if callable(arrow_execute):
                            opt_kwargs = self._native_option_kwargs(
                                arrow_execute,
                                database=db,
                                timeout=to,
                                tx_metadata=meta,
                                bookmarks=bms,
                                cancel=cancel_handle,
                                read_only=read_only,
                            )
                            native_res = await (
                                arrow_execute(stmt, params, **opt_kwargs)
                                if opt_kwargs
                                else arrow_execute(stmt, params)
                            )
                        else:
                            opt_kwargs = self._native_option_kwargs(
                                self._native_client.execute,
                                database=db,
                                timeout=to,
                                tx_metadata=meta,
                                bookmarks=bms,
                                cancel=cancel_handle,
                                read_only=read_only,
                            )
                            native_res = await (
                                self._native_client.execute(stmt, params, **opt_kwargs)
                                if opt_kwargs
                                else self._native_client.execute(stmt, params)
                            )
                        self._record_native_success()
                        return _stream_to_polars(native_res.stream)
                    except Exception as e:
                        deferred_err, should_reraise = self._handle_native_exception(
                            e, explicit_timeout=(to is not None)
                        )
                        if should_reraise:
                            raise
                    finally:
                        self._release_native_cancel(cancel_handle)
                    if deferred_err is not None:
                        raise deferred_err from deferred_err.__cause__

                if per_call_read_only:
                    raise VoyagerError(
                        "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                        code="READ_ONLY_UNSUPPORTED",
                        context={"layer": "execution"},
                    )
                bridge = self._require_bridge("AsyncSession.execute_to_polars() fallback")
                self._ensure_bridge_not_in_tx()
                if ensure_pgq:
                    check = getattr(bridge, "ensure_pgq_support", None)
                    if callable(check):
                        await check()
                polars_execute = resolve_own_bridge_method(bridge, "execute_to_polars")
                if polars_execute is not None:
                    return await self._acall_wrapped_fallback(
                        bridge,
                        lambda: call_with_supported_options(
                            polars_execute,
                            stmt,
                            params,
                            engine=_bridge_engine_name(bridge),
                            database=db,
                            timeout=to,
                            tx_metadata=meta,
                            bookmarks=bms,
                        ),
                        statement=stmt,
                    )
                arrow_execute = resolve_own_bridge_method(bridge, "execute_to_arrow")
                if arrow_execute is not None:
                    table = await self._acall_wrapped_fallback(
                        bridge,
                        lambda: call_with_supported_options(
                            arrow_execute,
                            stmt,
                            params,
                            engine=_bridge_engine_name(bridge),
                            database=db,
                            timeout=to,
                            tx_metadata=meta,
                            bookmarks=bms,
                        ),
                        statement=stmt,
                    )
                    return _arrow_table_to_polars(table, hidden_cols)
                res = await self._execute_bridge_unhooked_async(
                    bridge,
                    stmt,
                    params,
                    q_obj,
                    compiled_cols,
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                    hidden_columns=hidden_cols,
                )
                return res.to_polars()

        return _run()

    async def execute_to_arrow(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> pa.Table:
        """Asynchronously executes a query and exports results into an Apache Arrow Table.

        ``read_only=True`` can only tighten this call; it is rejected inside a
        read-write transaction and requires the native backend.
        """
        await self._ensure_compile_engine_probed(query_or_statement)
        stmt, params, q_obj, compiled_cols = self._prepare_execution(
            query_or_statement, parameters, read_only=read_only
        )
        start_time = time.perf_counter()
        await self._run_before_hooks_async(stmt, params)
        result = await self._execute_to_arrow_impl(
            query_or_statement,
            parameters,
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            read_only=read_only,
            _prepared=(stmt, params, q_obj),
            _compiled_columns=compiled_cols,
        )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        result = _drop_hidden_arrow(result, hidden_cols)
        return await self._finish_columnar_hooks_async(stmt, params, result, start_time)

    async def _execute_to_arrow_impl(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
        _prepared: tuple[str, dict[str, Any], Query | CompiledQuery | None] | None = None,
        _compiled_columns: tuple[str, ...] | None = None,
    ) -> pa.Table:
        """Asynchronously executes a query and exports results directly into an Apache Arrow Table.

        When running on the native network backend, streams Arrow C data directly
        into PyArrow without intermediate Python dict allocation.

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw query statement string.
            parameters: Query parameters dictionary (if statement is a string).
            database: Optional target database override for this execution.
            timeout: Optional execution timeout in seconds for this call.
            tx_metadata: Optional metadata dictionary for this call.
            bookmarks: Optional causal bookmarks waited upon by this call.
            read_only: Optional per-call read-only override that can only tighten the session.

        Returns:
            PyArrow Table containing the result records.
        """
        if _prepared is not None:
            stmt, params, q_obj = _prepared
            compiled_cols = _compiled_columns_for(q_obj, _compiled_columns)
        else:
            await self._ensure_compile_engine_probed(query_or_statement)
            stmt, params, q_obj, compiled_cols = self._prepare_execution(
                query_or_statement, parameters, read_only=read_only
            )
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        active = self._active_transaction
        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            if ensure_pgq:
                await self._ensure_tx_pgq_support(active)
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            return await active._execute_to_arrow(
                stmt,
                params,
                database=db,
                timeout=eff_to,
                tx_metadata=meta,
                bookmarks=bms,
                columns=compiled_cols,
            )

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err = None
            cancel_handle = self._new_native_cancel()
            try:
                if ensure_pgq:
                    check = getattr(self._native_client, "ensure_pgq_support", None)
                    if callable(check):
                        await check()
                arrow_execute = getattr(self._native_client, "execute_arrow", None)
                if callable(arrow_execute):
                    opt_kwargs = self._native_option_kwargs(
                        arrow_execute,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = await (
                        arrow_execute(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else arrow_execute(stmt, params)
                    )
                else:
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.execute,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=cancel_handle,
                        read_only=read_only,
                    )
                    native_res = await (
                        self._native_client.execute(stmt, params, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.execute(stmt, params)
                    )
                self._record_native_success()
                return _stream_to_arrow(native_res.stream)
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, explicit_timeout=(to is not None)
                )
                if should_reraise:
                    raise
            finally:
                self._release_native_cancel(cancel_handle)
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        if per_call_read_only:
            raise VoyagerError(
                "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )
        bridge = self._require_bridge("AsyncSession.execute_to_arrow() fallback")
        self._ensure_bridge_not_in_tx()
        if ensure_pgq:
            check = getattr(bridge, "ensure_pgq_support", None)
            if callable(check):
                await check()
        arrow_execute = resolve_own_bridge_method(bridge, "execute_to_arrow")
        if arrow_execute is not None:
            return await self._acall_wrapped_fallback(
                bridge,
                lambda: call_with_supported_options(
                    arrow_execute,
                    stmt,
                    params,
                    engine=_bridge_engine_name(bridge),
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                statement=stmt,
            )
        res = await self._execute_bridge_unhooked_async(
            bridge,
            stmt,
            params,
            q_obj,
            compiled_cols,
            database=db,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=hidden_cols,
        )
        return res.to_arrow()

    def stream(
        self,
        query_or_statement: Query | CompiledQuery | str,
        parameters: dict[str, Any] | None = None,
        *,
        fetch_size: int = DEFAULT_STREAM_FETCH_SIZE,
        as_format: str = "dicts",
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool | None = None,
    ) -> AsyncResultStream:
        """Streams a query with a bounded ``fetch_size``-row buffer.

        The returned :class:`~voyager_ogm.stream.AsyncResultStream` is an async
        context manager, so the query opens on ``__aenter__`` or when awaited::

            async with session.stream(query, fetch_size=1_000) as stream:
                async for batch in stream:
                    await process(batch)

            stream = await session.stream(query)

        Args:
            query_or_statement: Voyager Query, CompiledQuery, or raw statement string.
            parameters: Query parameters dictionary (if statement is a string).
            fetch_size: Maximum rows per batch (default 4,000). Native backends
                clamp the wire fetch size to 100,000 rows, so a larger value is
                returned as batches of at most 100,000 rows (the rows are
                unchanged); the bridge backend passes the value through as its
                batch size.
            as_format: Batch format: ``"dicts"``, ``"arrow"``, or ``"polars"``.
            database: Optional target database override for this stream.
            timeout: Optional per-operation timeout in seconds applied when opening
                the stream and on each subsequent chunk pull.
            tx_metadata: Optional metadata dictionary for this stream.
            bookmarks: Optional causal bookmarks waited upon before streaming.
            read_only: Optional per-call read-only override. It can only tighten the
                session; ``True`` requires the native backend and is rejected inside
                an existing transaction.

        A ``Query`` containing a guarded literal probes the server product by
        awaiting on the stream opener's event loop before compiling any
        statement, so a ``stream()`` call never blocks on network I/O.

        Returns:
            A lazy :class:`~voyager_ogm.stream.AsyncResultStream` of batches.

        Raises:
            ValueError: If ``fetch_size`` is below 1 or ``as_format`` is unknown.
        """
        if fetch_size < 1:
            raise ValueError("fetch_size must be at least 1")
        _validate_stream_format(as_format)
        active = self._active_transaction
        defer_engine_probe = self._needs_async_engine_probe(query_or_statement)
        hidden_cols = _hidden_columns_for(query_or_statement)
        if defer_engine_probe:
            stmt = query_or_statement if isinstance(query_or_statement, str) else ""
            params: dict[str, object] = dict(parameters) if parameters else {}
            ensure_pgq = False
        else:
            stmt, params, q_obj = self._prepare_statement(
                query_or_statement, parameters, read_only=read_only
            )
            hidden_cols = _hidden_columns_for(q_obj) or hidden_cols
            ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
        per_call_read_only = read_only is True and not self._read_only
        if per_call_read_only and self._native_client is None:
            raise VoyagerError(
                "per-call read_only=True requires the native backend with an open client",
                code="READ_ONLY_UNSUPPORTED",
                context={"layer": "execution"},
            )

        async def _on_stream_finish(rows: int) -> None:
            hook_result = ExecutionResult(
                None,
                statement=stmt,
                dialect=self._dialect,
                parameters=params,
                row_count=int(rows),
            )
            await self._run_after_hooks_async(
                stmt, hook_result, (time.perf_counter() - start_time) * 1000.0
            )

        start_time = 0.0

        async def _on_stream_before() -> None:
            nonlocal start_time
            start_time = time.perf_counter()
            await self._run_before_hooks_async(stmt, params)

        if active is not None:
            if per_call_read_only:
                raise ReadOnlyViolation(
                    "per-call read_only=True cannot be enforced inside an existing transaction",
                    code="READ_ONLY_VIOLATION",
                    context={"layer": "execution"},
                )
            db, to, meta, bms = validate_call_options(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
            eff_to = to if to is not None else getattr(active, "_effective_timeout", None)
            if not defer_engine_probe:
                active_stream = active._stream_prepared(
                    stmt,
                    params,
                    fetch_size=fetch_size,
                    as_format=as_format,
                    database=db,
                    timeout=eff_to,
                    tx_metadata=meta,
                    bookmarks=bms,
                    ensure_pgq=ensure_pgq,
                    before_hook=_on_stream_before,
                    after_hook=_on_stream_finish,
                )
                if hidden_cols and hasattr(active_stream, "_hidden_columns"):
                    active_stream._hidden_columns = hidden_cols
                return active_stream
            active_stream_holder: list[AsyncResultStream] = []

            async def active_tx_opener() -> object:
                nonlocal ensure_pgq, params, stmt
                await self._ensure_compile_engine_probed(query_or_statement)
                stmt, params, _ = self._prepare_statement(
                    query_or_statement, parameters, read_only=read_only
                )
                ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
                if active_stream_holder:
                    active_stream_holder[0]._statement = stmt
                await _on_stream_before()
                return await self._open_async_tx_stream_source(
                    active,
                    stmt,
                    params,
                    fetch_size=fetch_size,
                    database=db,
                    timeout=eff_to,
                    tx_metadata=meta,
                    bookmarks=bms,
                    ensure_pgq=ensure_pgq,
                )

            stream = AsyncResultStream(
                active_tx_opener,
                statement=stmt,
                dialect=self._dialect,
                as_format=as_format,
                on_open=self._begin_stream,
                on_release=self._end_stream,
                on_error=(
                    self._record_native_failure
                    if active.backend == "native" and self._requested_backend == "auto"
                    else None
                ),
                on_finish=_on_stream_finish,
                hidden_columns=hidden_cols,
                wrap_error=(
                    lambda exc: (
                        self._prepare_fallback_bridge_error(active._driver_tx, exc, stmt)
                        if active.backend == "bridge"
                        else None
                    )
                ),
            )
            active_stream_holder.append(stream)
            return self._track_stream(stream)

        db, to, meta, bms = self._resolve_call_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        opened_native = False
        open_cancel = self._new_native_cancel()
        stream_holder: list[AsyncResultStream] = []

        async def opener() -> Any:
            nonlocal ensure_pgq, opened_native, params, start_time, stmt
            if defer_engine_probe:
                await self._ensure_compile_engine_probed(query_or_statement)
                stmt, params, _ = self._prepare_statement(
                    query_or_statement, parameters, read_only=read_only
                )
                ensure_pgq = self._is_postgres_sql_pgq_query(query_or_statement)
                if stream_holder:
                    stream_holder[0]._statement = stmt
            await self._run_before_hooks_async(stmt, params)
            start_time = time.perf_counter()
            should_try_native = (
                self._native_client is not None
                and self._requested_backend in ("native", "auto")
                and self._circuit_router.should_route_native()
            )
            if should_try_native:
                deferred_err: VoyagerError | RuntimeError | None = None
                try:
                    if ensure_pgq:
                        check = getattr(self._native_client, "ensure_pgq_support", None)
                        if callable(check):
                            await check()
                    opt_kwargs = self._native_option_kwargs(
                        self._native_client.stream,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                        cancel=open_cancel,
                        read_only=read_only,
                    )
                    native_stream = await (
                        self._native_client.stream(stmt, params, fetch_size, **opt_kwargs)
                        if opt_kwargs
                        else self._native_client.stream(stmt, params, fetch_size)
                    )
                except Exception as e:
                    deferred_err, should_reraise = self._handle_native_exception(
                        e,
                        operation="stream",
                        explicit_timeout=(to is not None),
                    )
                    if should_reraise:
                        raise
                else:
                    self._remember_server_info_from(native_stream)
                    opened_native = True
                    self._record_native_success()
                    return native_stream
                finally:
                    self._release_native_cancel(open_cancel)
                if deferred_err is not None:
                    raise deferred_err from deferred_err.__cause__

            self._release_native_cancel(open_cancel)
            if per_call_read_only:
                raise VoyagerError(
                    "per-call read_only=True cannot be enforced on the bridge backend; use the native backend",
                    code="READ_ONLY_UNSUPPORTED",
                    context={"layer": "execution"},
                )
            bridge = self._require_bridge("AsyncSession.stream() fallback")
            self._ensure_bridge_not_in_tx()
            if ensure_pgq:
                check = getattr(bridge, "ensure_pgq_support", None)
                if callable(check):
                    await check()
            opened_native = False
            return await self._acall_wrapped_fallback(
                bridge,
                lambda: open_async_bridge_stream(
                    bridge,
                    stmt,
                    params,
                    fetch_size,
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                ),
                statement=stmt,
            )

        has_explicit_timeout = to is not None

        def _on_native_stream_error(exc: Exception) -> None:
            if (
                has_explicit_timeout
                and isinstance(exc, VoyagerError)
                and getattr(exc, "code", None) == "TIMEOUT"
            ):
                return
            if opened_native and self._requested_backend == "auto":
                self._record_native_failure(exc)

        def _on_stream_cancel() -> None:
            if open_cancel is not None:
                open_cancel.cancel()

        def _on_stream_release() -> None:
            self._release_native_cancel(open_cancel)
            self._end_stream()

        def _wrap_bridge_stream_error(exc: Exception) -> BaseException | None:
            if opened_native:
                return None
            bridge = self._bridge
            if bridge is None:
                return None
            return self._prepare_fallback_bridge_error(bridge, exc, stmt)

        stream = AsyncResultStream(
            opener,
            statement=stmt,
            dialect=self._dialect,
            as_format=as_format,
            on_open=self._begin_stream,
            on_release=_on_stream_release,
            on_error=(_on_native_stream_error if self._requested_backend == "auto" else None),
            on_cancel=_on_stream_cancel,
            on_finish=_on_stream_finish,
            hidden_columns=hidden_cols,
            wrap_error=_wrap_bridge_stream_error,
        )
        stream_holder.append(stream)
        return self._track_stream(stream)

    async def ping(self) -> bool:
        """Pings the database connection asynchronously to verify liveness."""
        if self._active_transaction is not None:
            # Route the probe through the transaction's single leased
            # connection; a second pool checkout can deadlock a size-1 pool.
            try:
                await self.execute(self._get_ping_statement())
                return True
            except Exception:
                return False
        if self.backend == "native" and self._native_client is not None:
            try:
                if hasattr(self._native_client, "ping"):
                    res = self._native_client.ping()
                    if hasattr(res, "__await__"):
                        return bool(await res)
                    return bool(res)
                await self.execute(self._get_ping_statement())
                return True
            except Exception:
                return False
        ping_fn = getattr(self._bridge, "ping", None)
        if callable(ping_fn):
            try:
                self._ensure_bridge_not_in_tx()
                res = ping_fn()
                if hasattr(res, "__await__"):
                    return bool(await res)
                return bool(res)
            except Exception:
                return False
        try:
            await self.execute(self._get_ping_statement())
            return True
        except Exception:
            return False

    async def health(self) -> SessionHealth:
        """Asynchronously returns detailed connectivity and circuit breaker diagnostic metadata.

        Executes an asynchronous lightweight liveness probe through the active backend,
        measures round-trip ping latency, and inspects circuit breaker state.

        Returns:
            Dictionary containing:
            - "status": Overall health status ("healthy", "degraded", or "failing").
            - "backend": Active execution backend ("native" or "bridge").
            - "circuit_state": Circuit breaker state ("closed", "open", or "half_open").
            - "consecutive_failures": Number of consecutive transient failures.
            - "remaining_cooldown_ms": Milliseconds remaining before trial probe if open (0 if closed).
            - "dialect": Active query dialect.
            - "latency_ms": Measured ping round-trip latency in milliseconds.
        """
        t0 = time.perf_counter()
        is_healthy = await self.ping()
        latency_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        return self._compute_health_status(is_healthy, latency_ms)

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns server product, version, and negotiated wire protocol metadata."""
        if (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        ):
            info_fn = getattr(self._native_client, "server_info", None)
            if callable(info_fn):
                try:
                    res = info_fn()
                    if inspect.isawaitable(res):
                        res = await cast(Awaitable[object], res)
                    if isinstance(res, ServerInfo):
                        self._remember_server_info(res)
                        return res
                except Exception as exc:
                    deferred_err, should_reraise = self._handle_native_exception(
                        exc, operation="server_info"
                    )
                    if should_reraise:
                        raise
                    if deferred_err is not None and self._bridge is None:
                        raise deferred_err from deferred_err.__cause__
        if self._bridge is not None and not self._bridge_is_placeholder:
            info_fn = getattr(self._bridge, "server_info", None)
            if callable(info_fn):
                res = info_fn()
                if inspect.isawaitable(res):
                    res = await res
                if isinstance(res, ServerInfo):
                    self._remember_server_info(res)
                    return res
        return ServerInfo()

    async def run_bulk(
        self, plan: BulkIngestionPlan, *, dry_run: bool = False
    ) -> BulkExecutionResult:
        """Asynchronously executes a BulkIngestionPlan across the database bridge.

        Args:
            plan: Prepared bulk ingestion plan.
            dry_run: Compile and validate all batches without sending network requests.

        Returns:
            Execution metrics summary including total batches, records, and elapsed time.
        """
        self._validate_bulk_runtime_parameters(plan)
        self._check_bulk_governance(plan)
        if dry_run:
            return await self._simulate_bulk_plan_async(plan)

        active = self._active_transaction
        if active is not None:
            for batch_item in plan:
                await self._run_before_hooks_async(
                    batch_item.statement, dict(batch_item.parameters)
                )
            start_time = time.perf_counter()
            result = await active._execute_bulk(plan)
            for batch_item in plan:
                rows = self._bulk_batch_rows(batch_item)
                await self._run_after_hooks_async(
                    batch_item.statement,
                    self._hook_result_for_batch(batch_item.statement, batch_item.parameters, rows),
                    (time.perf_counter() - start_time) * 1000.0,
                )
            return result

        should_try_native = (
            self._native_client is not None
            and self._requested_backend in ("native", "auto")
            and self._circuit_router.should_route_native()
        )

        if should_try_native:
            deferred_err = None
            try:
                start_time = time.perf_counter()
                total_batches = 0
                total_records = 0
                statement = plan.statement
                for batch_item in plan:
                    total_batches += 1
                    batch_rows = self._bulk_batch_rows(batch_item)
                    total_records += batch_rows
                    batch_start = time.perf_counter()
                    await self._run_before_hooks_async(
                        batch_item.statement, dict(batch_item.parameters)
                    )
                    await self._native_client.execute(batch_item.statement, batch_item.parameters)
                    await self._run_after_hooks_async(
                        batch_item.statement,
                        self._hook_result_for_batch(
                            batch_item.statement, batch_item.parameters, batch_rows
                        ),
                        (time.perf_counter() - batch_start) * 1000.0,
                    )
                self._record_native_success()
                return BulkExecutionResult(
                    total_batches=total_batches,
                    total_records=total_records,
                    duration_seconds=time.perf_counter() - start_time,
                    statement=statement,
                )
            except Exception as e:
                deferred_err, should_reraise = self._handle_native_exception(
                    e, operation="bulk execution"
                )
                if should_reraise:
                    raise
            if deferred_err is not None:
                raise deferred_err from deferred_err.__cause__

        bridge = self._require_bridge("AsyncSession.run_bulk() fallback")
        self._ensure_bridge_not_in_tx()
        for batch_item in plan:
            await self._run_before_hooks_async(batch_item.statement, dict(batch_item.parameters))
        start_time = time.perf_counter()
        result = await self._acall_wrapped_fallback(
            bridge,
            lambda: bridge.execute_bulk(plan),
            statement=getattr(plan, "statement", None),
        )
        for batch_item in plan:
            rows = self._bulk_batch_rows(batch_item)
            await self._run_after_hooks_async(
                batch_item.statement,
                self._hook_result_for_batch(batch_item.statement, batch_item.parameters, rows),
                (time.perf_counter() - start_time) * 1000.0,
            )
        return result

    async def ingest_parquet(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        model: type[Node],
        mode: Literal["create", "upsert"] = "create",
        key_field: str = "id",
        batch_size: int = 50_000,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Asynchronously ingests nodes directly from local or cloud Parquet files into the graph database.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            model: Target Node model class.
            mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
            key_field: Unique matching property for upsert mode (default: "id").
            batch_size: Maximum records per batch transaction.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_parquet_ingest_plan(
            model=model,
            source=source,
            mode=mode,
            key_field=key_field,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            storage_options=storage_options,
            **kwargs,
        )
        return await self.run_bulk(plan)

    async def ingest_csv(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        model: type[Node],
        mode: Literal["create", "upsert"] = "create",
        key_field: str = "id",
        batch_size: int = 50_000,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Asynchronously ingests nodes directly from local or cloud CSV files into the graph database.

        Note:
            CSV schemas are inferred from a row sample (default 100 rows in Polars);
            for production loads with string IDs (e.g. leading zeros), all-null
            leading columns, or specific formats, pass explicit `dtypes` or
            `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            model: Target Node model class.
            mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
            key_field: Unique matching property for upsert mode (default: "id").
            batch_size: Maximum records per batch transaction.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_csv`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_csv_ingest_plan(
            model=model,
            source=source,
            mode=mode,
            key_field=key_field,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            storage_options=storage_options,
            **kwargs,
        )
        return await self.run_bulk(plan)

    async def ingest_parquet_relationships(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        rel_model: type[Relationship] | str,
        from_label: str,
        from_key: str,
        to_label: str,
        to_key: str,
        batch_size: int = 50_000,
        properties: list[str] | None = None,
        from_source_field: str | None = None,
        to_source_field: str | None = None,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Asynchronously ingests edges directly from local or cloud Parquet files into the graph database.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            rel_model: Target Relationship class or relationship type string (e.g. "KNOWS").
            from_label: Source node label.
            from_key: Source node matching property name (e.g. "id").
            to_label: Target node label.
            to_key: Target node matching property name (e.g. "id").
            batch_size: Maximum edges per batch transaction.
            properties: Explicit list of edge properties to set, or None to infer.
            from_source_field: Optional column name in file to map to `from_<from_key>`.
            to_source_field: Optional column name in file to map to `to_<to_key>`.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_parquet_rel_ingest_plan(
            rel_model=rel_model,
            source=source,
            from_label=from_label,
            from_key=from_key,
            to_label=to_label,
            to_key=to_key,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            properties=properties,
            from_source_field=from_source_field,
            to_source_field=to_source_field,
            storage_options=storage_options,
            **kwargs,
        )
        return await self.run_bulk(plan)

    async def ingest_csv_relationships(
        self,
        source: str | Path | Sequence[str] | Sequence[Path],
        rel_model: type[Relationship] | str,
        from_label: str,
        from_key: str,
        to_label: str,
        to_key: str,
        batch_size: int = 50_000,
        properties: list[str] | None = None,
        from_source_field: str | None = None,
        to_source_field: str | None = None,
        storage_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> BulkExecutionResult:
        """Asynchronously ingests edges directly from local or cloud CSV files into the graph database.

        Note:
            CSV schemas are inferred from a row sample (default 100 rows in Polars);
            for production loads with string IDs (e.g. leading zeros), all-null
            leading columns, or specific formats, pass explicit `dtypes` or
            `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

        Args:
            source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
            rel_model: Target Relationship class or relationship type string (e.g. "KNOWS").
            from_label: Source node label.
            from_key: Source node matching property name (e.g. "id").
            to_label: Target node label.
            to_key: Target node matching property name (e.g. "id").
            batch_size: Maximum edges per batch transaction.
            properties: Explicit list of edge properties to set, or None to infer.
            from_source_field: Optional column name in file to map to `from_<from_key>`.
            to_source_field: Optional column name in file to map to `to_<to_key>`.
            storage_options: Multi-cloud credentials and filesystem options passed to Polars.
            **kwargs: Extra arguments forwarded to `pl.scan_csv`.

        Returns:
            BulkExecutionResult containing execution metrics and timing.
        """
        plan = create_csv_rel_ingest_plan(
            rel_model=rel_model,
            source=source,
            from_label=from_label,
            from_key=from_key,
            to_label=to_label,
            to_key=to_key,
            batch_size=batch_size,
            dialect=self._bulk_dialect(None),
            graph_name=self._graph_name,
            properties=properties,
            from_source_field=from_source_field,
            to_source_field=to_source_field,
            storage_options=storage_options,
            **kwargs,
        )
        return await self.run_bulk(plan)

    async def flush(self, key_field: str | None = None) -> list[BulkExecutionResult]:
        """Asynchronously flushes dirty registered entities and staged relationships.

        Registered new entities and modified entities are written with a
        database MERGE; renamed fields use their database property name. The
        identity map only controls lookups and instance deduplication, so
        ``register()`` followed by ``flush()`` writes even on a session created
        without ``enable_identity_map``. To create entities without registering
        first, use ``Query.create(...)`` or :meth:`bulk_create` /
        :meth:`bulk_upsert`.

        Args:
            key_field: Explicit key property name, given by attribute or database
                property name, applied to every model; None uses each model's
                declared primary key (falling back to 'id').

        Returns:
            One BulkExecutionResult per model batch that was executed.
            Relationship write results are reported through
            :attr:`last_relationship_results` instead of this list.
        """
        self._check_read_only_write("session flush")
        batches = self._prepare_flush_batches(key_field=key_field)
        tracked_nodes = [node for _, nodes, _ in batches for node in nodes]
        if tracked_nodes:
            self._track_transaction_entities(*tracked_nodes)
        results: list[BulkExecutionResult] = []
        for _, nodes, plan in batches:
            res = await self.run_bulk(plan)
            results.append(res)
            for n in nodes:
                if hasattr(n, "clear_dirty"):
                    n.clear_dirty()
                if isinstance(n, Node):
                    self._dirty_nodes.discard(n)
        self._flush_registrations.clear()
        self._last_relationship_results = []
        if self._pending_relationships:
            from voyager_ogm.relationships import async_flush_pending_relationships

            pending = self._pending_relationships
            self._last_relationship_results = await async_flush_pending_relationships(self, pending)
            self._pending_relationships = []
        return results

    async def create_indexes(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
    ) -> list[str]:
        """Asynchronously applies only INDEX creation statements to the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed index queries.
        """
        self._check_read_only_write("index creation DDL")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_index_ddl(
            *models, dialect=ctx.dialect, graph_name=target_graph
        )
        applied: list[str] = []
        for stmt in statements:
            try:
                await self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        return applied

    async def create_constraints(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Asynchronously applies only CONSTRAINT creation statements to the database session.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        If a statement fails because it requires Neo4j Enterprise Edition (for
        example an existence constraint on Neo4j Community), it is recorded and the
        remaining statements still run; after the loop one `VoyagerError`
        (`SCHEMA_ERROR`) lists every skipped statement. Any other error is re-raised
        immediately.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed constraint queries.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        self._check_read_only_write("constraint creation DDL")
        from voyager_ogm.schema import (
            SchemaManager,
            _is_enterprise_only_constraint_error,
            _is_idempotent_ddl_error,
            _raise_enterprise_constraint_error,
        )

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_constraint_ddl(
            *models,
            dialect=ctx.dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        applied: list[str] = []
        skipped: list[str] = []
        first_err: BaseException | None = None
        for stmt in statements:
            try:
                await self.execute(stmt)
            except Exception as exc:
                if _is_enterprise_only_constraint_error(exc):
                    if first_err is None:
                        first_err = exc
                    skipped.append(stmt)
                    continue
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        if skipped and first_err is not None:
            _raise_enterprise_constraint_error(skipped, first_err)
        return applied

    async def drop_indexes(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
    ) -> list[str]:
        """Asynchronously drops only INDEX statements from the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed drop index queries.
        """
        self._check_destructive_operation("DROP INDEX")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_drop_index_ddl(
            *models, dialect=ctx.dialect, graph_name=target_graph
        )
        dropped: list[str] = []
        for stmt in statements:
            try:
                await self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=True):
                    continue
                raise
            dropped.append(stmt)
        return dropped

    async def drop_constraints(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Asynchronously drops only CONSTRAINT statements from the database session.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            include_type_constraints: Whether to drop Property Type constraints.
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed drop constraint queries.
        """
        self._check_destructive_operation("DROP CONSTRAINT")
        from voyager_ogm.schema import SchemaManager, _is_idempotent_ddl_error

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        statements = SchemaManager.generate_drop_constraint_ddl(
            *models,
            dialect=ctx.dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        dropped: list[str] = []
        for stmt in statements:
            try:
                await self.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=ctx.dialect, is_drop=True):
                    continue
                raise
            dropped.append(stmt)
        return dropped

    async def apply_schema(
        self,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Asynchronously applies declarative constraints and indexes (including vector indexes) to the database session.

        If no models are provided, discovers and applies schema for all models registered
        in the global SchemaRegistry.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        Constraints that require Neo4j Enterprise Edition (for example existence
        constraints on Neo4j Community) are recorded while the remaining constraints
        and indexes are still applied; one `VoyagerError` (`SCHEMA_ERROR`) then lists
        every skipped statement. Any other error is re-raised immediately.

        Args:
            *models: Optional Node and Relationship model classes, schema dicts, or model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target (defaults to session graph name).

        Returns:
            List of executed DDL query statements.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        self._check_read_only_write("schema DDL application")
        from voyager_ogm.schema import SchemaManager

        ctx = self._context
        target_graph = graph_name if graph_name is not None else ctx.graph_name
        if target_graph is not None:
            validate_graph_name(target_graph, dialect=ctx.dialect)
        return await SchemaManager.apply_schema_async(
            self,
            *models,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
            context=ctx,
        )

    async def vector_search(
        self,
        index_or_model: type[Node] | str | Any,
        query_vector: list[float],
        k: int = 10,
        yield_node: str = "node",
        yield_score: str = "score",
    ) -> ExecutionResult:
        """Asynchronously executes a vector search query against the database.

        Calls the native/Cypher vector query procedure and yields matched nodes and scores.

        Args:
            index_or_model: Target vector index name (str) or a Node model class declaring a VectorProperty.
            query_vector: Dense embedding vector to query with (list of floats).
            k: Top-k nearest neighbors to retrieve (default: 10).
            yield_node: Yielded variable alias for the matched entity node (default: 'node').
            yield_score: Yielded variable alias for the similarity score (default: 'score').

        Returns:
            ExecutionResult containing matched records with node entities and scores.
        """
        query = Query.vector_search(
            index_or_model,
            query_vector,
            k=k,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=self._dialect,
        )
        return await self.execute(query)

    async def fulltext_search(
        self,
        index_or_model: type[Node] | type[Relationship] | str | Any,
        query_string: str,
        yield_node: str = "node",
        yield_score: str = "score",
    ) -> ExecutionResult:
        """Asynchronously executes a full-text search query against the database.

        Calls the engine's full-text search procedure and yields matched entities and scores.

        Args:
            index_or_model: Target full-text index name (str) or a Node/Relationship model class.
            query_string: Full-text search search term or expression.
            yield_node: Yielded variable alias for the matched entity (default: 'node').
            yield_score: Yielded variable alias for the relevance score (default: 'score').

        Returns:
            ExecutionResult containing matched records with entities and scores.
        """
        query = Query.fulltext_search(
            index_or_model,
            query_string,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=self._dialect,
        )
        return await self.execute(query)

    # Ergonomic alias for fulltext_search
    text_search = fulltext_search

    async def explore(self, target: Any = None, **kwargs: Any) -> Any:
        """Asynchronously opens an interactive graph and records visualizer for a Query, DataFrame, or database view.

        Args:
            target: Query instance, Polars DataFrame, or raw query string.
            **kwargs: Styling and layout arguments passed to GraphViewer.

        Returns:
            Interactive GraphViewer component for Marimo, Jupyter, and VS Code.
        """
        from voyager_ogm.query import Query
        from voyager_ogm.viewer import GraphViewer

        if target is None:
            target = "MATCH (n)-[r]->(m) RETURN n, r, m LIMIT 100"

        if isinstance(target, Query):
            cypher_stmt = ""
            gql_stmt = ""
            pgq_stmt = ""
            try:
                cypher_stmt = target.compile("cypher").statement
            except Exception:
                cypher_stmt = str(target)
            try:
                gql_stmt = target.compile("iso_gql").statement
            except Exception:
                gql_stmt = cypher_stmt
            try:
                pgq_stmt = target.compile("sql_pgq", graph_name="graph_catalog").statement
            except Exception:
                pgq_stmt = cypher_stmt
            res = await self.execute(target)
            nodes, edges = res.to_graph()
            default_view = kwargs.pop("default_view", "auto")
            detected_default = (
                default_view if default_view != "auto" else ("graph" if edges or nodes else "table")
            )
            return GraphViewer(
                nodes=nodes,
                edges=edges,
                records=res.all(),
                query_statement=cypher_stmt,
                gql_statement=gql_stmt,
                pgq_statement=pgq_stmt,
                default_view=detected_default,
                **kwargs,
            )
        if isinstance(target, str):
            res = await self.execute(target)
            return res.show(**kwargs)
        if hasattr(target, "to_dicts"):
            return GraphViewer.from_polars(target, **kwargs)
        return GraphViewer(nodes=[], edges=[], records=[], **kwargs)

    async def close(self) -> None:
        """Asynchronously closes open streams, the bridge and native pool, clearing the identity map.

        Idempotent: a second call is a no-op.
        """
        if self._closed:
            return
        self._closed = True
        for open_stream in self._drain_open_streams_snapshot():
            try:
                close_async = getattr(open_stream, "_close_from_session_async", None)
                if callable(close_async):
                    res = close_async()
                    if inspect.isawaitable(res):
                        await res
                else:
                    close_sync = getattr(open_stream, "_close_from_session", None)
                    if callable(close_sync):
                        close_sync()
                    else:
                        await open_stream.aclose()
            except Exception:
                logger.warning("Failed to close open result stream during async session close")
        active = self._active_transaction
        if active is not None:
            try:
                await active.rollback()
            except Exception:
                logger.warning("Failed to roll back active transaction during session close")
            finally:
                if self._active_transaction is active:
                    self._active_transaction = None
        self.clear()
        if self._native_client is not None:
            close_async = getattr(self._native_client, "close_async", None)
            if callable(close_async):
                res = close_async()
                if inspect.isawaitable(res):
                    await res
            else:
                self._native_client.close()
        if self._bridge is not None:
            await self._bridge.close()

    async def aclose(self) -> None:
        """Closes the session. Supported alias for :meth:`close`.

        Kept as a first-class spelling so ``contextlib.aclosing(session)`` works
        without emitting a deprecation warning (``aclosing`` calls ``aclose``).
        """
        await self.close()

    async def __aenter__(self) -> AsyncSession:
        return self

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        await self.close()
