"""Real database transactions for Voyager OGM sessions.

A :class:`Transaction` begins a database transaction on exactly one backend
(the native Rust client or the Python driver bridge), routes every statement
issued through the session while it is active through that transaction, and
commits or rolls back on context exit. The in-memory unit of work lives in
:mod:`voyager_ogm.unit_of_work`.
"""

from __future__ import annotations

import asyncio
import inspect
import threading
import time
from collections.abc import Callable, Coroutine, Sequence
from typing import TYPE_CHECKING, Any

from voyager_ogm._arrow_builder import records_to_arrow
from voyager_ogm.bridge import BulkExecutionResult
from voyager_ogm.bridges.base import (
    call_with_supported_options,
    resolve_own_bridge_method,
    validate_call_options,
)
from voyager_ogm.errors import (
    _mark_coroutine_function,
    _transaction_error,
    capture_caller_location,
    with_caller_location,
)
from voyager_ogm.query import _hidden_columns_for
from voyager_ogm.stream import (
    DEFAULT_STREAM_FETCH_SIZE,
    AsyncResultStream,
    ResultStream,
    _bridge_engine_name,
    _validate_stream_format,
)
from voyager_ogm.unit_of_work import UnitOfWork

if TYPE_CHECKING:
    from types import TracebackType

__all__ = ["AsyncSavepointContext", "AsyncTransaction", "Transaction", "TransactionSavepoint"]

_ABORTED_MESSAGE = "transaction is aborted; roll back before executing more statements"


def _tx_records_to_arrow(result: Any, columns: tuple[str, ...] | None) -> Any:
    """Converts raw driver transaction records to an Arrow Table, keeping zero-row columns."""
    if result is None:
        result = []
    resolved_cols = getattr(result, "columns", None)
    if not resolved_cols and not result and columns:
        resolved_cols = columns
    return records_to_arrow(
        result,
        columns=resolved_cols,
        column_hints=getattr(result, "column_hints", None),
    )


def _resolve_begin_options(
    session: Any,
    database: str | None,
    timeout: float | None,
    tx_metadata: Any,
    bookmarks: Any,
) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
    """Resolves transaction begin options against session-level defaults."""
    resolver = getattr(session, "_resolve_call_options", None)
    if callable(resolver):
        return resolver(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
    return validate_call_options(
        database=database,
        timeout=timeout,
        tx_metadata=tx_metadata,
        bookmarks=bookmarks,
    )


def _non_none_option_kwargs(
    *,
    database: str | None = None,
    timeout: float | None = None,
    tx_metadata: dict[str, Any] | None = None,
    bookmarks: Sequence[str] | tuple[str, ...] | None = None,
) -> dict[str, Any]:
    """Builds keyword args containing only non-None execution options."""
    opts: dict[str, Any] = {}
    if database is not None:
        opts["database"] = database
    if timeout is not None:
        opts["timeout"] = timeout
    if tx_metadata is not None:
        opts["tx_metadata"] = dict(tx_metadata)
    if bookmarks is not None:
        opts["bookmarks"] = list(bookmarks)
    return opts


def _select_route(session: Any) -> str:
    """Selects the backend a transaction will use for its whole lifetime.

    Args:
        session: Session or AsyncSession whose configured backends are inspected.

    Returns:
        Either ``"native"`` or ``"bridge"``.
    """
    native = getattr(session, "_native_client", None)
    requested = getattr(session, "_requested_backend", "auto")
    if native is not None and requested in ("native", "auto"):
        router = getattr(session, "_circuit_router", None)
        if router is None or router.should_route_native():
            return "native"
    return "bridge"


def _begin_error(session: Any, route: str, bridge: Any) -> NotImplementedError:
    """Builds a clear error for a backend without transaction support."""
    name = type(bridge).__name__ if bridge is not None else route
    return NotImplementedError(
        f"{name} does not support transactions; use Neo4j/Memgraph (Bolt), "
        "Apache AGE/PostgreSQL, DuckDB/DuckPGQ, or Relate for real database "
        "transactions (FalkorDB is the only built-in backend that raises, because "
        "Redis MULTI/EXEC cannot roll back)"
    )


def _savepoint_error(driver_tx: Any) -> RuntimeError:
    """Builds the backend-specific savepoint error for a transaction object."""
    message = getattr(driver_tx, "_savepoint_error_message", None)
    if message is None:
        message = (
            "Savepoints are not supported by this backend; "
            "use Apache AGE/PostgreSQL for real savepoints"
        )
    return _transaction_error(message, backend=None)


def _check_no_active_transaction(session: Any) -> None:
    """Raises when the session already has an attached database transaction."""
    active = getattr(session, "_active_transaction", None)
    if active is not None:
        raise _transaction_error(
            "A session transaction is already active; nested transactions are not supported",
            backend=None,
        )


def _prepare_bridge_transaction_error(
    session: Any,
    bridge: Any,
    exc: Exception,
    statement: str | None = None,
) -> Any:
    """Classifies a bridge transaction exception through the parent session."""
    prepare = getattr(session, "_prepare_fallback_bridge_error", None)
    if callable(prepare):
        return prepare(bridge, exc, statement)
    return None


class TransactionSavepoint:
    """Context manager for a real database savepoint.

    Rolls back to the savepoint on exception, or releases it on clean exit.

    Attributes:
        transaction: Parent real transaction.
        name: Savepoint identifier.
    """

    def __init__(self, transaction: Transaction, name: str) -> None:
        """Initializes the savepoint context.

        Args:
            transaction: Parent real database transaction.
            name: Savepoint identifier.
        """
        self.transaction = transaction
        self.name = name

    def __enter__(self) -> TransactionSavepoint:
        """Creates the database savepoint."""
        self.transaction.create_savepoint(self.name)
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Releases on success or rolls back to the savepoint on exception."""
        if exc_type is not None:
            self.transaction.rollback_to_savepoint(self.name)
            return
        self.transaction.release_savepoint(self.name)


class Transaction:
    """Real database transaction bound to one session backend.

    ``session.transaction()`` begins a transaction immediately. The session routes
    ``execute``, ``execute_to_polars``, ``execute_to_arrow``, ``run_bulk`` and
    ``flush`` through it until it commits or rolls back. An in-memory
    :class:`UnitOfWork` is opened alongside it so a database rollback also
    restores dirty entity state, explicit flush registrations and staged
    relationship writes.

    Attributes:
        state: Lifecycle state from the backend transaction ('ACTIVE',
            'FAILED', 'COMMITTED', or 'ROLLED_BACK').
        backend: Backend selected at begin ('native' or 'bridge').
    """

    def __init__(
        self,
        session: Any,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> None:
        """Begins a database transaction on the session's selected backend.

        Args:
            session: Session that will own and route statements through this transaction.
            database: Optional target database override for this transaction.
            timeout: Optional timeout in seconds for the transaction / its queries.
            tx_metadata: Optional metadata dictionary attached to the transaction.
            bookmarks: Optional causal bookmarks waited upon before starting.
        """
        self._session = session
        self._driver_tx: Any = None
        self._route: str | None = None
        self._unit_of_work: UnitOfWork | None = None
        self._begun = False
        self._released = False
        self._lock = threading.Lock()
        self._database = database
        self._timeout = timeout
        self._tx_metadata = tx_metadata
        self._bookmarks = bookmarks
        self._effective_timeout: float | None = None
        self._last_bookmark: str | None = None
        self.begin()

    def begin(self) -> Transaction:
        """Begins the database transaction.

        Returns:
            This transaction.

        Raises:
            RuntimeError: If the session already has an active transaction.
            NotImplementedError: If the selected backend has no transaction support.
        """
        with self._lock:
            if self._begun or self._released:
                raise _transaction_error(
                    "Transaction has already been begun"
                    if self._begun
                    else "Transaction cannot be reused after completion",
                    backend=self._route,
                )
            _check_no_active_transaction(self._session)
            db, to, meta, bms = _resolve_begin_options(
                self._session,
                self._database,
                self._timeout,
                self._tx_metadata,
                self._bookmarks,
            )
            self._effective_timeout = to
            opt_kwargs = _non_none_option_kwargs(
                database=db, timeout=to, tx_metadata=meta, bookmarks=bms
            )
            route = _select_route(self._session)
            bridge = getattr(self._session, "_bridge", None)
            is_single_bridge = (
                route == "bridge"
                and callable(getattr(self._session, "_is_single_connection_bridge", None))
                and self._session._is_single_connection_bridge(bridge)
            )
            if route == "native":
                begin = getattr(self._session._native_client, "begin_transaction_sync", None)
                if not callable(begin):
                    raise _begin_error(self._session, route, bridge)
                self._driver_tx = begin(**opt_kwargs) if opt_kwargs else begin()
            else:
                begin = getattr(bridge, "begin_transaction", None)
                if not callable(begin):
                    raise _begin_error(self._session, route, bridge)
                engine = _bridge_engine_name(bridge)

                def _begin_bridge() -> Any:
                    return call_with_supported_options(
                        begin,
                        engine=engine,
                        database=db,
                        timeout=to,
                        tx_metadata=meta,
                        bookmarks=bms,
                    )

                wrapper = getattr(self._session, "_call_wrapped_fallback", None)

                def _invoke_begin() -> Any:
                    if callable(wrapper):
                        return wrapper(bridge, _begin_bridge)
                    return _begin_bridge()

                if is_single_bridge:
                    with self._session._bridge_tx_lock:
                        owner = self._session._bridge_tx_owner
                        if owner is not None and not getattr(owner, "_released", False):
                            raise _transaction_error(
                                "Session bridge connection is currently held by an active transaction in another thread or task",
                                backend="bridge",
                            )
                        self._driver_tx = _invoke_begin()
                        self._session._bridge_tx_owner = self
                else:
                    self._driver_tx = _invoke_begin()

            self._route = route
            self._unit_of_work = UnitOfWork(session=self._session)
            self._session._active_transaction = self
            self._begun = True
            self._released = False
            return self

    @property
    def state(self) -> str:
        """Returns the lifecycle state reported by the backend transaction."""
        if not self._begun:
            return "PENDING"
        return str(self._driver_tx.state)

    @property
    def is_active(self) -> bool:
        """Returns whether the backend transaction is still active."""
        return bool(self._begun and self._driver_tx is not None and self._driver_tx.is_active)

    @property
    def backend(self) -> str:
        """Returns the backend chosen when the transaction began."""
        return self._route or "bridge"

    @property
    def supports_savepoints(self) -> bool:
        """Returns whether the backend supports real savepoints."""
        return bool(getattr(self._driver_tx, "supports_savepoints", False))

    def _ensure_can_execute(self) -> None:
        """Raises when the transaction cannot accept another statement."""
        if self.state == "FAILED":
            raise _transaction_error(_ABORTED_MESSAGE, backend=self._route)
        if not self.is_active:
            raise _transaction_error("Transaction is not active", backend=self._route)

    def _ensure_can_rollback(self) -> None:
        """Raises only when the transaction already completed."""
        if self.state not in ("ACTIVE", "FAILED"):
            raise _transaction_error("Transaction is not active", backend=self._route)

    @property
    def last_bookmark(self) -> str | None:
        """Most recent causal bookmark associated with this transaction, when available."""
        if self._driver_tx is not None:
            bm = getattr(self._driver_tx, "last_bookmark", None)
            if isinstance(bm, str) and bm:
                return bm
        return self._last_bookmark

    def cancel(self) -> bool:
        """Requests cooperative cancellation of an in-flight operation in this transaction.

        Returns:
            ``True`` if cancellation was signaled, ``False`` if the transaction is
            already completed or the underlying driver transaction has no cancel hook.
        """
        if self._released or self._driver_tx is None:
            return False
        cancel_fn = getattr(self._driver_tx, "cancel", None)
        if callable(cancel_fn):
            return bool(cancel_fn())
        return False

    def execute(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
        dry_run: bool = False,
    ) -> Any:
        """Executes a query through this transaction.

        Args:
            query_or_statement: Query, CompiledQuery, or raw statement string.
            parameters: Query parameters for a raw statement.
            database: Optional database override (rejected inside active transactions).
            timeout: Optional per-statement timeout in seconds.
            tx_metadata: Optional metadata override.
            bookmarks: Optional bookmarks override.
            dry_run: Compile and validate parameters without performing network I/O.

        Returns:
            The session execution result.
        """
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        direct = getattr(self._session, "_execute_on_transaction_sync", None)
        if callable(direct):
            return direct(
                self,
                query_or_statement,
                parameters,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
                dry_run=dry_run,
            )
        return self._session.execute(query_or_statement, parameters, dry_run=dry_run)

    def execute_to_polars(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> Any:
        """Executes a query through this transaction and returns a Polars DataFrame."""
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        direct = getattr(self._session, "_execute_to_polars_on_transaction_sync", None)
        if callable(direct):
            return direct(
                self,
                query_or_statement,
                parameters,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
            )
        return self._session.execute_to_polars(query_or_statement, parameters)

    def execute_to_arrow(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> Any:
        """Executes a query through this transaction and returns an Arrow Table."""
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        direct = getattr(self._session, "_execute_to_arrow_on_transaction_sync", None)
        if callable(direct):
            return direct(
                self,
                query_or_statement,
                parameters,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
            )
        return self._session.execute_to_arrow(query_or_statement, parameters)

    def stream(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        fetch_size: int = DEFAULT_STREAM_FETCH_SIZE,
        as_format: str = "dicts",
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> ResultStream:
        """Opens a pull-based stream on this transaction's connection.

        The stream sees uncommitted writes from earlier statements in the
        transaction. While it is open, further statements and ``commit()`` fail
        fast with ``RuntimeError``; close it first.

        Args:
            query_or_statement: Query, CompiledQuery, or raw statement string.
            parameters: Query parameters for a raw statement.
            fetch_size: Maximum rows per batch (default 4,000).
            as_format: Batch format: ``"dicts"``, ``"arrow"``, or ``"polars"``.
            database: Optional database override.
            timeout: Optional per-chunk / query timeout in seconds.
            tx_metadata: Optional metadata override.
            bookmarks: Optional bookmarks override.

        Returns:
            A :class:`~voyager_ogm.stream.ResultStream` of batches.
        """
        if fetch_size < 1:
            raise ValueError("fetch_size must be at least 1")
        _validate_stream_format(as_format)
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        stmt, params, q_obj = self._session._prepare_statement(query_or_statement, parameters)
        hidden_cols = _hidden_columns_for(q_obj) or _hidden_columns_for(query_or_statement)
        if self._session._is_postgres_sql_pgq_query(query_or_statement):
            self._session._ensure_tx_pgq_support_sync(self)
        start_time = time.perf_counter()
        self._session._run_before_hooks_sync(stmt, params)
        stream_obj = self._stream_prepared(
            stmt,
            params,
            fetch_size=fetch_size,
            as_format=as_format,
            database=db,
            timeout=effective_timeout,
            tx_metadata=meta,
            bookmarks=bms,
            hidden_columns=hidden_cols,
        )
        if hasattr(stream_obj, "_on_finish"):
            stream_obj._on_finish = lambda rows: self._session._run_after_hooks_sync(
                stmt,
                self._session._hook_result_for_batch(stmt, params, int(rows)),
                (time.perf_counter() - start_time) * 1000.0,
            )
        return stream_obj

    def _stream_prepared(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        fetch_size: int,
        as_format: str,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        hidden_columns: Sequence[str] | frozenset[str] | None = None,
    ) -> ResultStream:
        """Opens a stream for an already-prepared statement and parameters."""
        self._ensure_can_execute()
        opt_kwargs = _non_none_option_kwargs(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        if self.backend == "native":
            source = (
                self._driver_tx.stream_sync(statement, parameters, fetch_size, **opt_kwargs)
                if opt_kwargs
                else self._driver_tx.stream_sync(statement, parameters, fetch_size)
            )
        else:
            stream = getattr(self._driver_tx, "stream", None)
            if not callable(stream):
                raise NotImplementedError(
                    f"{type(self._driver_tx).__name__} does not support streaming; "
                    "use a native backend, DuckDB, PostgreSQL/AGE, or Neo4j/Memgraph"
                )
            source = self._call_bridge_tx(
                lambda: call_with_supported_options(
                    stream,
                    statement,
                    parameters,
                    fetch_size,
                    engine=_bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx)),
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    in_transaction=True,
                ),
                statement=statement,
            )
        stream_obj = ResultStream(
            source,
            statement=statement,
            dialect=self._session.dialect,
            as_format=as_format,
            on_release=self._session._end_stream,
            on_error=(
                self._session._record_native_failure
                if self.backend == "native"
                and getattr(self._session, "_requested_backend", "auto") == "auto"
                else None
            ),
            hidden_columns=hidden_columns,
            wrap_error=(
                lambda exc: (
                    _prepare_bridge_transaction_error(
                        self._session, self._driver_tx, exc, statement
                    )
                    if self.backend == "bridge"
                    else None
                )
            ),
        )
        self._session._begin_stream()
        track = getattr(self._session, "_track_stream", None)
        if callable(track):
            track(stream_obj)
        return stream_obj

    def _call_bridge_tx(self, fn: Callable[[], Any], *, statement: str | None = None) -> Any:
        """Runs a bridge transaction call through the parent session's error boundary."""
        wrapper = getattr(self._session, "_call_wrapped_fallback", None)
        if callable(wrapper):
            return wrapper(self._driver_tx, fn, statement=statement)
        return fn()

    def _execute_sync(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> Any:
        """Executes a statement through the selected backend transaction."""
        with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            if self.backend == "native":
                return (
                    self._driver_tx.execute_sync(statement, parameters, **opt_kwargs)
                    if opt_kwargs
                    else self._driver_tx.execute_sync(statement, parameters)
                )
            return self._call_bridge_tx(
                lambda: call_with_supported_options(
                    self._driver_tx.execute,
                    statement,
                    parameters,
                    engine=_bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx)),
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    in_transaction=True,
                ),
                statement=statement,
            )

    def _execute_to_polars_sync(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        columns: tuple[str, ...] | None = None,
        hidden_columns: frozenset[str] = frozenset(),
    ) -> Any:
        """Executes a statement and returns a Polars DataFrame."""
        with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            if self.backend == "native":
                from voyager_ogm.session import _stream_to_polars

                arrow_execute = getattr(self._driver_tx, "execute_arrow_sync", None)
                if callable(arrow_execute):
                    result = (
                        arrow_execute(statement, parameters, **opt_kwargs)
                        if opt_kwargs
                        else arrow_execute(statement, parameters)
                    )
                else:
                    result = (
                        self._driver_tx.execute_sync(statement, parameters, **opt_kwargs)
                        if opt_kwargs
                        else self._driver_tx.execute_sync(statement, parameters)
                    )
                return _stream_to_polars(result.stream)
            from voyager_ogm.session import _arrow_table_to_polars

            engine = _bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx))
            polars_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_polars")
            if polars_execute is not None:
                return self._call_bridge_tx(
                    lambda: call_with_supported_options(
                        polars_execute,
                        statement,
                        parameters,
                        engine=engine,
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
            arrow_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_arrow")
            if arrow_execute is not None:
                table = self._call_bridge_tx(
                    lambda: call_with_supported_options(
                        arrow_execute,
                        statement,
                        parameters,
                        engine=engine,
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
                return _arrow_table_to_polars(table, hidden_columns)
            result = self._call_bridge_tx(
                lambda: call_with_supported_options(
                    self._driver_tx.execute,
                    statement,
                    parameters,
                    engine=engine,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    in_transaction=True,
                ),
                statement=statement,
            )
            return _arrow_table_to_polars(_tx_records_to_arrow(result, columns), hidden_columns)

    def _execute_to_arrow_sync(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        columns: tuple[str, ...] | None = None,
    ) -> Any:
        """Executes a statement and returns an Arrow Table."""
        with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            if self.backend == "native":
                from voyager_ogm.session import _stream_to_arrow

                arrow_execute = getattr(self._driver_tx, "execute_arrow_sync", None)
                if callable(arrow_execute):
                    result = (
                        arrow_execute(statement, parameters, **opt_kwargs)
                        if opt_kwargs
                        else arrow_execute(statement, parameters)
                    )
                else:
                    result = (
                        self._driver_tx.execute_sync(statement, parameters, **opt_kwargs)
                        if opt_kwargs
                        else self._driver_tx.execute_sync(statement, parameters)
                    )
                return _stream_to_arrow(result.stream)
            engine = _bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx))
            arrow_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_arrow")
            if arrow_execute is not None:
                return self._call_bridge_tx(
                    lambda: call_with_supported_options(
                        arrow_execute,
                        statement,
                        parameters,
                        engine=engine,
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
            result = self._call_bridge_tx(
                lambda: call_with_supported_options(
                    self._driver_tx.execute,
                    statement,
                    parameters,
                    engine=engine,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    in_transaction=True,
                ),
                statement=statement,
            )
            return _tx_records_to_arrow(result, columns)

    def _execute_bulk_sync(self, plan: Any) -> BulkExecutionResult:
        """Executes every batch of a bulk plan through the transaction."""
        with self._lock:
            self._ensure_can_execute()
            if self.backend == "bridge":
                return self._call_bridge_tx(
                    lambda: self._driver_tx.execute_bulk(plan),
                    statement=getattr(plan, "statement", None),
                )

            start_time = time.perf_counter()
            total_batches = 0
            total_records = 0
            statement = plan.statement
            for batch_item in plan:
                total_batches += 1
                total_records += len(batch_item.parameters.get("batch", []))
                self._driver_tx.execute_sync(batch_item.statement, batch_item.parameters)
            return BulkExecutionResult(
                total_batches=total_batches,
                total_records=total_records,
                duration_seconds=time.perf_counter() - start_time,
                statement=statement,
            )

    def _release(self) -> None:
        """Clears the session's active-transaction pointer."""
        if self._driver_tx is not None:
            bm = getattr(self._driver_tx, "last_bookmark", None)
            if isinstance(bm, str) and bm:
                self._last_bookmark = bm
        self._released = True
        if getattr(self._session, "_active_transaction", None) is self:
            self._session._active_transaction = None
        bridge_lock = getattr(self._session, "_bridge_tx_lock", None)
        if bridge_lock is not None:
            with bridge_lock:
                if getattr(self._session, "_bridge_tx_owner", None) is self:
                    self._session._bridge_tx_owner = None

    def _commit_driver(self) -> None:
        """Commits on the selected backend's synchronous API."""
        if self.backend == "native":
            self._driver_tx.commit_sync()
        else:
            self._call_bridge_tx(lambda: self._driver_tx.commit())

    def _rollback_driver(self) -> None:
        """Rolls back on the selected backend's synchronous API."""
        if self.backend == "native":
            self._driver_tx.rollback_sync()
        else:
            self._call_bridge_tx(lambda: self._driver_tx.rollback())

    def commit(self) -> None:
        """Commits the database transaction and the paired unit of work."""
        with self._lock:
            try:
                if self.state == "FAILED":
                    # Fail closed, but still end the server-side transaction so the
                    # connection (especially psycopg after INERROR) is reusable.
                    try:
                        self._rollback_driver()
                    except BaseException:
                        pass
                    raise _transaction_error(_ABORTED_MESSAGE, backend=self._route)
                self._ensure_can_execute()
                try:
                    self._commit_driver()
                except BaseException:
                    # Best-effort rollback so a failed commit cannot leave an open
                    # server transaction behind. Never mask the original error.
                    try:
                        self._rollback_driver()
                    except BaseException:
                        pass
                    raise
                if self._unit_of_work is not None:
                    self._unit_of_work.commit()
            finally:
                self._release()

    def rollback(self) -> None:
        """Rolls back the database transaction and restores tracked entities."""
        with self._lock:
            try:
                self._ensure_can_rollback()
                self._rollback_driver()
            finally:
                if self._unit_of_work is not None:
                    self._unit_of_work.rollback()
                elif self._session is not None:
                    clear_loaded = getattr(self._session, "_clear_loaded_relationships", None)
                    if callable(clear_loaded):
                        clear_loaded()
                self._release()

    def create_savepoint(self, name: str) -> None:
        """Creates a real database savepoint (PostgreSQL/AGE only)."""
        with self._lock:
            self._ensure_can_execute()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                self._driver_tx.savepoint_sync(name)
            else:
                self._call_bridge_tx(lambda: self._driver_tx.savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.create_savepoint(name)

    def rollback_to_savepoint(self, name: str) -> None:
        """Rolls the database and unit of work back to a named savepoint."""
        with self._lock:
            self._ensure_can_rollback()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                self._driver_tx.rollback_to_savepoint_sync(name)
            else:
                self._call_bridge_tx(lambda: self._driver_tx.rollback_to_savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.rollback_to_savepoint(name)

    def release_savepoint(self, name: str) -> None:
        """Releases a named database savepoint."""
        with self._lock:
            self._ensure_can_execute()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                self._driver_tx.release_savepoint_sync(name)
            else:
                self._call_bridge_tx(lambda: self._driver_tx.release_savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.release_savepoint(name)

    def savepoint(self, name: str) -> TransactionSavepoint:
        """Creates a savepoint context manager.

        Args:
            name: Savepoint identifier.

        Returns:
            Context manager that creates and releases/rolls back the savepoint.
        """
        self._ensure_can_execute()
        if not self.supports_savepoints:
            raise _savepoint_error(self._driver_tx)
        return TransactionSavepoint(self, name)

    def __enter__(self) -> Transaction:
        """Enters the transaction context."""
        if not self._begun:
            self.begin()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back and re-raises on exception."""
        try:
            if exc_type is not None:
                if self.state in ("ACTIVE", "FAILED"):
                    try:
                        self.rollback()
                    except Exception:
                        # The original statement/body exception must surface.
                        pass
                return
            if self.state in ("ACTIVE", "FAILED"):
                self.commit()
        finally:
            self._release()


class AsyncSavepointContext:
    """Asynchronous context manager for a real database savepoint."""

    def __init__(self, transaction: AsyncTransaction, name: str) -> None:
        """Initializes the async savepoint context."""
        self.transaction = transaction
        self.name = name

    async def __aenter__(self) -> AsyncSavepointContext:
        """Creates the database savepoint."""
        await self.transaction.create_savepoint(self.name)
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Releases on success or rolls back to the savepoint on exception."""
        if exc_type is not None:
            await self.transaction.rollback_to_savepoint(self.name)
            return
        await self.transaction.release_savepoint(self.name)


class AsyncTransaction:
    """Real asynchronous database transaction bound to one session backend.

    Use ``async with session.transaction() as tx:``. The transaction begins on
    ``__aenter__`` (or an explicit ``await tx.begin()``) and every session
    execution path issued while active is routed through it.
    """

    def __init__(
        self,
        session: Any,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> None:
        """Creates a pending async transaction for the session.

        Args:
            session: AsyncSession that will own and route statements.
            database: Optional target database override for this transaction.
            timeout: Optional timeout in seconds for the transaction / its queries.
            tx_metadata: Optional metadata dictionary attached to the transaction.
            bookmarks: Optional causal bookmarks waited upon before starting.
        """
        _check_no_active_transaction(session)
        try:
            creator_task = asyncio.current_task()
        except RuntimeError:
            creator_task = None
        self._creator_task_key = id(creator_task) if creator_task is not None else 0
        has_creator = getattr(session, "_has_creator_tx", None)
        if callable(has_creator) and has_creator(self._creator_task_key):
            raise _transaction_error(
                "A session transaction is already active; nested transactions are not supported",
                backend=None,
            )
        self._session = session
        self._driver_tx: Any = None
        self._route: str | None = None
        self._unit_of_work: UnitOfWork | None = None
        self._begun = False
        self._released = False
        self._lock = asyncio.Lock()
        self._database = database
        self._timeout = timeout
        self._tx_metadata = tx_metadata
        self._bookmarks = bookmarks
        self._effective_timeout: float | None = None
        self._last_bookmark: str | None = None

    async def begin(self) -> AsyncTransaction:
        """Begins the database transaction.

        Returns:
            This transaction.
        """
        get_lock = getattr(self._session, "_get_async_begin_lock", None)
        session_lock = get_lock() if callable(get_lock) else None
        if session_lock is not None:
            async with session_lock:
                return await self._begin_locked()
        return await self._begin_locked()

    async def _begin_locked(self) -> AsyncTransaction:
        """Performs the check-and-begin transition under the session's async begin lock."""
        async with self._lock:
            if self._begun or self._released:
                raise _transaction_error(
                    "Transaction has already been begun"
                    if self._begun
                    else "Transaction cannot be reused after completion",
                    backend=self._route,
                )
            _check_no_active_transaction(self._session)
            has_creator = getattr(self._session, "_has_creator_tx", None)
            if callable(has_creator) and has_creator(self._creator_task_key):
                raise _transaction_error(
                    "A session transaction is already active; nested transactions are not supported",
                    backend=None,
                )
            route = _select_route(self._session)
            bridge = getattr(self._session, "_bridge", None)
            db, to, meta, bms = _resolve_begin_options(
                self._session,
                self._database,
                self._timeout,
                self._tx_metadata,
                self._bookmarks,
            )
            self._effective_timeout = to
            opt_kwargs = _non_none_option_kwargs(
                database=db, timeout=to, tx_metadata=meta, bookmarks=bms
            )
            if route == "native":
                begin = getattr(self._session._native_client, "begin_transaction", None)
                if not callable(begin):
                    raise _begin_error(self._session, route, bridge)
            else:
                begin = getattr(bridge, "begin_transaction", None)
                if not callable(begin):
                    raise _begin_error(self._session, route, bridge)

            engine = _bridge_engine_name(bridge) if route != "native" else "native"
            is_single_bridge = (
                route == "bridge"
                and callable(getattr(self._session, "_is_single_connection_bridge", None))
                and self._session._is_single_connection_bridge(bridge)
            )

            async def _begin_bridge_call() -> Any:
                result = call_with_supported_options(
                    begin,
                    engine=engine,
                    database=db,
                    timeout=to,
                    tx_metadata=meta,
                    bookmarks=bms,
                )
                if inspect.isawaitable(result):
                    return await result
                return result

            wrapper = getattr(self._session, "_acall_wrapped_fallback", None)

            async def _invoke_bridge_begin() -> Any:
                if callable(wrapper):
                    return await wrapper(bridge, _begin_bridge_call)
                return await _begin_bridge_call()

            if is_single_bridge:
                with self._session._bridge_tx_lock:
                    owner = self._session._bridge_tx_owner
                    if owner is not None and not getattr(owner, "_released", False):
                        raise _transaction_error(
                            "Session bridge connection is currently held by an active transaction in another thread or task",
                            backend="bridge",
                        )
                    self._session._bridge_tx_owner = self
                try:
                    self._driver_tx = await _invoke_bridge_begin()
                except BaseException:
                    with self._session._bridge_tx_lock:
                        if self._session._bridge_tx_owner is self:
                            self._session._bridge_tx_owner = None
                    raise
            else:
                if route == "native":
                    self._driver_tx = await (begin(**opt_kwargs) if opt_kwargs else begin())
                else:
                    self._driver_tx = await _invoke_bridge_begin()

            self._route = route
            self._unit_of_work = UnitOfWork(session=self._session)
            self._session._active_transaction = self
            set_creator = getattr(self._session, "_set_creator_tx", None)
            if callable(set_creator):
                set_creator(self._creator_task_key, self)
            self._begun = True
            self._released = False
            return self

    @property
    def state(self) -> str:
        """Returns the lifecycle state reported by the backend transaction."""
        if not self._begun:
            return "PENDING"
        return str(self._driver_tx.state)

    @property
    def is_active(self) -> bool:
        """Returns whether the backend transaction is still active."""
        return bool(self._begun and self._driver_tx is not None and self._driver_tx.is_active)

    @property
    def backend(self) -> str:
        """Returns the backend chosen when the transaction began."""
        return self._route or "bridge"

    @property
    def supports_savepoints(self) -> bool:
        """Returns whether the backend supports real savepoints."""
        return bool(getattr(self._driver_tx, "supports_savepoints", False))

    def _ensure_can_execute(self) -> None:
        """Raises when the transaction cannot accept another statement."""
        if self.state == "FAILED":
            raise _transaction_error(_ABORTED_MESSAGE, backend=self._route)
        if not self.is_active:
            raise _transaction_error("Transaction is not active", backend=self._route)

    def _ensure_can_rollback(self) -> None:
        """Raises only when the transaction already completed."""
        if self.state not in ("ACTIVE", "FAILED"):
            raise _transaction_error("Transaction is not active", backend=self._route)

    @property
    def last_bookmark(self) -> str | None:
        """Most recent causal bookmark associated with this transaction, when available."""
        if self._driver_tx is not None:
            bm = getattr(self._driver_tx, "last_bookmark", None)
            if isinstance(bm, str) and bm:
                return bm
        return self._last_bookmark

    def cancel(self) -> bool:
        """Requests cooperative cancellation of an in-flight operation in this transaction.

        Returns:
            ``True`` if cancellation was signaled, ``False`` if the transaction is
            already completed or the underlying driver transaction has no cancel hook.
        """
        if self._released or self._driver_tx is None:
            return False
        cancel_fn = getattr(self._driver_tx, "cancel", None)
        if callable(cancel_fn):
            return bool(cancel_fn())
        return False

    async def execute(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
        dry_run: bool = False,
    ) -> Any:
        """Executes a query through this transaction."""
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        direct = getattr(self._session, "_execute_on_transaction", None)
        if callable(direct):
            return await direct(
                self,
                query_or_statement,
                parameters,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
                dry_run=dry_run,
            )
        return await self._session.execute(query_or_statement, parameters, dry_run=dry_run)

    @_mark_coroutine_function
    def execute_to_polars(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> Coroutine[Any, Any, Any]:
        """Executes a query through this transaction and returns a Polars DataFrame."""
        caller = capture_caller_location()

        async def _run() -> Any:
            with with_caller_location(caller):
                self._ensure_can_execute()
                db, to, meta, bms = validate_call_options(
                    database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
                )
                effective_timeout = to if to is not None else self._effective_timeout
                direct = getattr(self._session, "_execute_to_polars_on_transaction", None)
                if callable(direct):
                    return await direct(
                        self,
                        query_or_statement,
                        parameters,
                        database=db,
                        timeout=effective_timeout,
                        tx_metadata=meta,
                        bookmarks=bms,
                    )
                return await self._session.execute_to_polars(query_or_statement, parameters)

        return _run()

    async def execute_to_arrow(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> Any:
        """Executes a query through this transaction and returns an Arrow Table."""
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        direct = getattr(self._session, "_execute_to_arrow_on_transaction", None)
        if callable(direct):
            return await direct(
                self,
                query_or_statement,
                parameters,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
            )
        return await self._session.execute_to_arrow(query_or_statement, parameters)

    def stream(
        self,
        query_or_statement: Any,
        parameters: dict[str, Any] | None = None,
        *,
        fetch_size: int = DEFAULT_STREAM_FETCH_SIZE,
        as_format: str = "dicts",
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Any = None,
        bookmarks: Any = None,
    ) -> AsyncResultStream:
        """Opens a lazy pull-based stream on this async transaction's connection.

        A ``Query`` containing a Memgraph-guarded literal defers compilation to
        the stream's async opener so the server product is detected on the
        caller's event loop before the statement is compiled.

        Args:
            query_or_statement: Query, CompiledQuery, or raw statement string.
            parameters: Query parameters for a raw statement.
            fetch_size: Maximum rows per batch (default 4,000).
            as_format: Batch format: ``"dicts"``, ``"arrow"``, or ``"polars"``.
            database: Optional database override.
            timeout: Optional per-chunk / query timeout in seconds.
            tx_metadata: Optional metadata override.
            bookmarks: Optional bookmarks override.

        Returns:
            A lazy :class:`~voyager_ogm.stream.AsyncResultStream` of batches.
        """
        if fetch_size < 1:
            raise ValueError("fetch_size must be at least 1")
        _validate_stream_format(as_format)
        self._ensure_can_execute()
        db, to, meta, bms = validate_call_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        effective_timeout = to if to is not None else self._effective_timeout
        session = self._session
        probe_check = getattr(session, "_needs_async_engine_probe", None)
        defer_engine_probe = (
            bool(probe_check(query_or_statement)) if callable(probe_check) else False
        )
        start_time: list[float] = [0.0]
        stmt: str = query_or_statement if isinstance(query_or_statement, str) else ""
        params: dict[str, object] = dict(parameters) if parameters else {}
        ensure_pgq = False
        hidden_cols = _hidden_columns_for(query_or_statement)
        if not defer_engine_probe:
            stmt, params, q_obj = session._prepare_statement(query_or_statement, parameters)
            hidden_cols = _hidden_columns_for(q_obj) or hidden_cols
            ensure_pgq = session._is_postgres_sql_pgq_query(query_or_statement)

        async def _before() -> None:
            start_time[0] = time.perf_counter()
            await session._run_before_hooks_async(stmt, params)

        async def _after(rows: int) -> None:
            await session._run_after_hooks_async(
                stmt,
                session._hook_result_for_batch(stmt, params, int(rows)),
                (time.perf_counter() - start_time[0]) * 1000.0,
            )

        if not defer_engine_probe:
            return self._stream_prepared(
                stmt,
                params,
                fetch_size=fetch_size,
                as_format=as_format,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
                ensure_pgq=ensure_pgq,
                before_hook=_before,
                after_hook=_after,
                hidden_columns=hidden_cols,
            )

        stream_holder: list[AsyncResultStream] = []

        async def opener() -> object:
            nonlocal ensure_pgq, params, stmt
            await session._ensure_compile_engine_probed(query_or_statement)
            stmt, params, q_obj = session._prepare_statement(query_or_statement, parameters)
            ensure_pgq = session._is_postgres_sql_pgq_query(query_or_statement)
            self._ensure_can_execute()
            if stream_holder:
                stream_holder[0]._statement = stmt
                resolved_hidden = _hidden_columns_for(q_obj) or hidden_cols
                if resolved_hidden:
                    stream_holder[0]._hidden_columns = resolved_hidden
            await _before()
            return await session._open_async_tx_stream_source(
                self,
                stmt,
                params,
                fetch_size=fetch_size,
                database=db,
                timeout=effective_timeout,
                tx_metadata=meta,
                bookmarks=bms,
                ensure_pgq=ensure_pgq,
            )

        stream = AsyncResultStream(
            opener,
            statement=stmt,
            dialect=session.dialect,
            as_format=as_format,
            on_open=session._begin_stream,
            on_release=session._end_stream,
            on_error=(
                session._record_native_failure
                if self.backend == "native"
                and getattr(session, "_requested_backend", "auto") == "auto"
                else None
            ),
            on_finish=_after,
            hidden_columns=hidden_cols,
            wrap_error=(
                lambda exc: (
                    _prepare_bridge_transaction_error(session, self._driver_tx, exc, stmt)
                    if self.backend == "bridge"
                    else None
                )
            ),
        )
        stream_holder.append(stream)
        track = getattr(session, "_track_stream", None)
        if callable(track):
            track(stream)
        return stream

    def _stream_prepared(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        fetch_size: int,
        as_format: str,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        ensure_pgq: bool = False,
        before_hook: Callable[[], Any] | None = None,
        after_hook: Callable[[int], Any] | None = None,
        hidden_columns: Sequence[str] | frozenset[str] | None = None,
    ) -> AsyncResultStream:
        """Builds a lazy stream for an already-prepared statement and parameters."""
        self._ensure_can_execute()
        opt_kwargs = _non_none_option_kwargs(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

        async def opener() -> Any:
            self._ensure_can_execute()
            if before_hook is not None:
                hook_result = before_hook()
                if inspect.isawaitable(hook_result):
                    await hook_result
            if ensure_pgq:
                await self._session._ensure_tx_pgq_support(self)
            if self.backend == "native":
                return await (
                    self._driver_tx.stream(statement, parameters, fetch_size, **opt_kwargs)
                    if opt_kwargs
                    else self._driver_tx.stream(statement, parameters, fetch_size)
                )
            stream = getattr(self._driver_tx, "stream", None)
            if not callable(stream):
                raise NotImplementedError(
                    f"{type(self._driver_tx).__name__} does not support streaming; "
                    "use a native backend, DuckDB, PostgreSQL/AGE, or Neo4j/Memgraph"
                )
            return await self._acall_bridge_tx(
                lambda: call_with_supported_options(
                    stream,
                    statement,
                    parameters,
                    fetch_size,
                    engine=_bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx)),
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                    in_transaction=True,
                ),
                statement=statement,
            )

        stream_obj = AsyncResultStream(
            opener,
            statement=statement,
            dialect=self._session.dialect,
            as_format=as_format,
            on_open=self._session._begin_stream,
            on_release=self._session._end_stream,
            on_error=(
                self._session._record_native_failure
                if self.backend == "native"
                and getattr(self._session, "_requested_backend", "auto") == "auto"
                else None
            ),
            on_finish=after_hook,
            hidden_columns=hidden_columns,
            wrap_error=(
                lambda exc: (
                    _prepare_bridge_transaction_error(
                        self._session, self._driver_tx, exc, statement
                    )
                    if self.backend == "bridge"
                    else None
                )
            ),
        )
        track = getattr(self._session, "_track_stream", None)
        if callable(track):
            track(stream_obj)
        return stream_obj

    async def _acall_bridge_tx(self, fn: Callable[[], Any], *, statement: str | None = None) -> Any:
        """Awaits a bridge transaction call through the parent session's error boundary."""
        wrapper = getattr(self._session, "_acall_wrapped_fallback", None)
        if callable(wrapper):

            async def _invoke() -> Any:
                result = fn()
                if inspect.isawaitable(result):
                    return await result
                return result

            return await wrapper(self._driver_tx, _invoke, statement=statement)
        result = fn()
        if inspect.isawaitable(result):
            return await result
        return result

    async def _execute(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
    ) -> Any:
        """Executes a statement through the selected backend transaction."""
        async with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            try:
                if self.backend == "native":
                    return await (
                        self._driver_tx.execute(statement, parameters, **opt_kwargs)
                        if opt_kwargs
                        else self._driver_tx.execute(statement, parameters)
                    )
                return await self._acall_bridge_tx(
                    lambda: call_with_supported_options(
                        self._driver_tx.execute,
                        statement,
                        parameters,
                        engine=_bridge_engine_name(
                            getattr(self._session, "_bridge", self._driver_tx)
                        ),
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
            except asyncio.CancelledError:
                self._release()
                raise

    async def _execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        columns: tuple[str, ...] | None = None,
        hidden_columns: frozenset[str] = frozenset(),
    ) -> Any:
        """Executes a statement and returns a Polars DataFrame."""
        async with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            try:
                if self.backend == "native":
                    from voyager_ogm.session import _stream_to_polars

                    arrow_execute = getattr(self._driver_tx, "execute_arrow", None)
                    if callable(arrow_execute):
                        result = await (
                            arrow_execute(statement, parameters, **opt_kwargs)
                            if opt_kwargs
                            else arrow_execute(statement, parameters)
                        )
                    else:
                        result = await (
                            self._driver_tx.execute(statement, parameters, **opt_kwargs)
                            if opt_kwargs
                            else self._driver_tx.execute(statement, parameters)
                        )
                    return _stream_to_polars(result.stream)
                from voyager_ogm.session import _arrow_table_to_polars

                engine = _bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx))
                polars_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_polars")
                if polars_execute is not None:
                    return await self._acall_bridge_tx(
                        lambda: call_with_supported_options(
                            polars_execute,
                            statement,
                            parameters,
                            engine=engine,
                            database=database,
                            timeout=timeout,
                            tx_metadata=tx_metadata,
                            bookmarks=bookmarks,
                            in_transaction=True,
                        ),
                        statement=statement,
                    )
                arrow_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_arrow")
                if arrow_execute is not None:
                    table = await self._acall_bridge_tx(
                        lambda: call_with_supported_options(
                            arrow_execute,
                            statement,
                            parameters,
                            engine=engine,
                            database=database,
                            timeout=timeout,
                            tx_metadata=tx_metadata,
                            bookmarks=bookmarks,
                            in_transaction=True,
                        ),
                        statement=statement,
                    )
                    return _arrow_table_to_polars(table, hidden_columns)
                result = await self._acall_bridge_tx(
                    lambda: call_with_supported_options(
                        self._driver_tx.execute,
                        statement,
                        parameters,
                        engine=engine,
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
                return _arrow_table_to_polars(_tx_records_to_arrow(result, columns), hidden_columns)
            except asyncio.CancelledError:
                self._release()
                raise

    async def _execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, Any] | None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: tuple[str, ...] | None = None,
        columns: tuple[str, ...] | None = None,
    ) -> Any:
        """Executes a statement and returns an Arrow Table."""
        async with self._lock:
            self._ensure_can_execute()
            opt_kwargs = _non_none_option_kwargs(
                database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
            )
            try:
                if self.backend == "native":
                    from voyager_ogm.session import _stream_to_arrow

                    arrow_execute = getattr(self._driver_tx, "execute_arrow", None)
                    if callable(arrow_execute):
                        result = await (
                            arrow_execute(statement, parameters, **opt_kwargs)
                            if opt_kwargs
                            else arrow_execute(statement, parameters)
                        )
                    else:
                        result = await (
                            self._driver_tx.execute(statement, parameters, **opt_kwargs)
                            if opt_kwargs
                            else self._driver_tx.execute(statement, parameters)
                        )
                    return _stream_to_arrow(result.stream)
                engine = _bridge_engine_name(getattr(self._session, "_bridge", self._driver_tx))
                arrow_execute = resolve_own_bridge_method(self._driver_tx, "execute_to_arrow")
                if arrow_execute is not None:
                    return await self._acall_bridge_tx(
                        lambda: call_with_supported_options(
                            arrow_execute,
                            statement,
                            parameters,
                            engine=engine,
                            database=database,
                            timeout=timeout,
                            tx_metadata=tx_metadata,
                            bookmarks=bookmarks,
                            in_transaction=True,
                        ),
                        statement=statement,
                    )
                result = await self._acall_bridge_tx(
                    lambda: call_with_supported_options(
                        self._driver_tx.execute,
                        statement,
                        parameters,
                        engine=engine,
                        database=database,
                        timeout=timeout,
                        tx_metadata=tx_metadata,
                        bookmarks=bookmarks,
                        in_transaction=True,
                    ),
                    statement=statement,
                )
                return _tx_records_to_arrow(result, columns)
            except asyncio.CancelledError:
                self._release()
                raise

    async def _execute_bulk(self, plan: Any) -> BulkExecutionResult:
        """Executes every batch of a bulk plan through the transaction."""
        async with self._lock:
            self._ensure_can_execute()
            try:
                if self.backend == "bridge":
                    return await self._acall_bridge_tx(
                        lambda: self._driver_tx.execute_bulk(plan),
                        statement=getattr(plan, "statement", None),
                    )

                start_time = time.perf_counter()
                total_batches = 0
                total_records = 0
                statement = plan.statement
                for batch_item in plan:
                    total_batches += 1
                    total_records += len(batch_item.parameters.get("batch", []))
                    await self._driver_tx.execute(batch_item.statement, batch_item.parameters)
                return BulkExecutionResult(
                    total_batches=total_batches,
                    total_records=total_records,
                    duration_seconds=time.perf_counter() - start_time,
                    statement=statement,
                )
            except asyncio.CancelledError:
                self._release()
                raise

    def _release(self) -> None:
        """Clears the session's active-transaction pointer."""
        if self._driver_tx is not None:
            bm = getattr(self._driver_tx, "last_bookmark", None)
            if isinstance(bm, str) and bm:
                self._last_bookmark = bm
        self._released = True
        if getattr(self._session, "_active_transaction", None) is self:
            self._session._active_transaction = None
        release_creator = getattr(self._session, "_release_creator_tx", None)
        if callable(release_creator):
            release_creator(self._creator_task_key, self)
        bridge_lock = getattr(self._session, "_bridge_tx_lock", None)
        if bridge_lock is not None:
            with bridge_lock:
                if getattr(self._session, "_bridge_tx_owner", None) is self:
                    self._session._bridge_tx_owner = None

    async def _commit_driver(self) -> None:
        """Commits on the selected backend's asynchronous API."""
        if self.backend == "native":
            await self._driver_tx.commit()
        else:
            await self._acall_bridge_tx(lambda: self._driver_tx.commit())

    async def _rollback_driver(self) -> None:
        """Rolls back on the selected backend's asynchronous API."""
        if self.backend == "native":
            await self._driver_tx.rollback()
        else:
            await self._acall_bridge_tx(lambda: self._driver_tx.rollback())

    async def commit(self) -> None:
        """Commits the database transaction and the paired unit of work."""
        try:
            async with self._lock:
                if self.state == "FAILED":
                    # Fail closed, but still end the server-side transaction so the
                    # connection (especially psycopg after INERROR) is reusable.
                    try:
                        await self._rollback_driver()
                    except BaseException:
                        pass
                    raise _transaction_error(_ABORTED_MESSAGE, backend=self._route)
                self._ensure_can_execute()
                try:
                    await self._commit_driver()
                except asyncio.CancelledError:
                    raise
                except BaseException:
                    # Best-effort rollback so a failed commit cannot leave an open
                    # server transaction behind. Never mask the original error.
                    try:
                        await self._rollback_driver()
                    except BaseException:
                        pass
                    raise
                if self._unit_of_work is not None:
                    self._unit_of_work.commit()
        finally:
            self._release()

    async def rollback(self) -> None:
        """Rolls back the database transaction and restores tracked entities."""
        try:
            async with self._lock:
                try:
                    self._ensure_can_rollback()
                    await self._rollback_driver()
                finally:
                    if self._unit_of_work is not None:
                        self._unit_of_work.rollback()
                    elif self._session is not None:
                        clear_loaded = getattr(self._session, "_clear_loaded_relationships", None)
                        if callable(clear_loaded):
                            clear_loaded()
        finally:
            self._release()

    async def create_savepoint(self, name: str) -> None:
        """Creates a real database savepoint (PostgreSQL/AGE only)."""
        async with self._lock:
            self._ensure_can_execute()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                await self._driver_tx.savepoint(name)
            else:
                await self._acall_bridge_tx(lambda: self._driver_tx.savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.create_savepoint(name)

    async def rollback_to_savepoint(self, name: str) -> None:
        """Rolls the database and unit of work back to a named savepoint."""
        async with self._lock:
            self._ensure_can_rollback()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                await self._driver_tx.rollback_to_savepoint(name)
            else:
                await self._acall_bridge_tx(lambda: self._driver_tx.rollback_to_savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.rollback_to_savepoint(name)

    async def release_savepoint(self, name: str) -> None:
        """Releases a named database savepoint."""
        async with self._lock:
            self._ensure_can_execute()
            if not self.supports_savepoints:
                raise _savepoint_error(self._driver_tx)
            if self.backend == "native":
                await self._driver_tx.release_savepoint(name)
            else:
                await self._acall_bridge_tx(lambda: self._driver_tx.release_savepoint(name))
            if self._unit_of_work is not None:
                self._unit_of_work.release_savepoint(name)

    def savepoint(self, name: str) -> AsyncSavepointContext:
        """Creates an async savepoint context manager."""
        self._ensure_can_execute()
        if not self.supports_savepoints:
            raise _savepoint_error(self._driver_tx)
        return AsyncSavepointContext(self, name)

    async def __aenter__(self) -> AsyncTransaction:
        """Begins the transaction and enters the async context."""
        if not self._begun:
            await self.begin()
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back and re-raises on exception."""
        try:
            if exc_type is not None:
                if self.state in ("ACTIVE", "FAILED"):
                    try:
                        await self.rollback()
                    except BaseException:
                        # The original statement/body exception (including task
                        # cancellation) must surface.
                        pass
                return
            if self.state in ("ACTIVE", "FAILED"):
                await self.commit()
        finally:
            self._release()
