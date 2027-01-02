"""Shared transaction state machine and lifecycle helpers for Python bridges."""

from __future__ import annotations

import asyncio
import inspect
import threading
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING, Any, Self, TypeVar

from voyager_ogm.bridges.base import _validate_savepoint_name
from voyager_ogm.errors import _transaction_error

if TYPE_CHECKING:
    from types import TracebackType

_T = TypeVar("_T")


class _BridgeTransactionBase:
    """Shared transaction state machine for Python driver bridges.

    Owns lifecycle state (``ACTIVE``, ``FAILED``, ``COMMITTED``, ``ROLLED_BACK``),
    open-stream tracking, savepoint name stack and validation, failure marking,
    standardized refusal messages, and context-manager exit logic. Subclasses
    supply only driver-specific hooks.
    """

    _savepoint_error_message: str = (
        "Savepoints are not supported by this bridge; use Apache AGE/PostgreSQL for real savepoints"
    )

    def __init__(
        self,
        *,
        supports_savepoints: bool = False,
        savepoint_error_message: str | None = None,
    ) -> None:
        """Initializes the transaction state machine in the ``ACTIVE`` state."""
        self._state: str = "ACTIVE"
        self._supports_savepoints: bool = bool(supports_savepoints)
        if savepoint_error_message is not None:
            self._savepoint_error_message = savepoint_error_message
        self._open_stream: bool = False
        self._active_stream: Any = None
        self._savepoints: list[tuple[str, Any]] = []
        # Serializes synchronous commit/rollback: an async wrapper can be
        # cancelled while its worker thread is still completing the transaction.
        self._completion_lock = threading.RLock()

    def _engine_name(self) -> str | None:
        """Returns the engine label attached to transaction error contexts."""
        return None

    def _is_driver_alive(self) -> bool:
        """Returns whether the underlying driver handle is still open."""
        return True

    def _restore_connection(self) -> None:
        """Restores connection/session state (such as autocommit) on completion."""

    async def _restore_connection_async(self) -> None:
        """Asynchronously restores connection/session state on completion."""
        self._restore_connection()

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'FAILED', 'COMMITTED', 'ROLLED_BACK')."""
        return self._state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction currently accepts statements."""
        if self._state != "ACTIVE":
            return False
        return self._is_driver_alive()

    @property
    def supports_savepoints(self) -> bool:
        """Returns whether this transaction supports real or emulated savepoints."""
        return self._supports_savepoints

    def _mark_failed(self) -> None:
        """Marks the transaction aborted after a statement, driver, or cancel error.

        A completed transaction keeps the outcome the driver reported.
        """
        if self._state == "ACTIVE":
            self._state = "FAILED"

    def _mark_active(self) -> None:
        """Restores the active state after a successful savepoint rollback."""
        self._state = "ACTIVE"

    def _ensure_no_open_stream(self) -> None:
        """Fails fast when an unclosed stream is open on this transaction."""
        if self._open_stream:
            raise _transaction_error(
                "an active stream is open on this transaction; close or exhaust it first",
                engine=self._engine_name(),
            )

    def _track_open_stream(self, stream: Any) -> None:
        """Records an open stream on this transaction."""
        self._open_stream = True
        self._active_stream = stream

    def _clear_open_stream(self) -> None:
        """Clears the open-stream fail-fast flag."""
        self._open_stream = False
        self._active_stream = None

    def _take_active_stream(self) -> Any:
        """Detaches and returns any active stream prior to rollback cleanup."""
        stream = self._active_stream
        self._active_stream = None
        self._open_stream = False
        return stream

    def _ensure_executable(self, *, action: str = "execute query") -> None:
        """Rejects operations when the transaction is failed, inactive, or streaming."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                f"Cannot {action} on inactive transaction",
                engine=self._engine_name(),
            )
        self._ensure_no_open_stream()

    def _ensure_commit_allowed(self) -> None:
        """Rejects commit when streaming, failed, or already completed."""
        self._ensure_no_open_stream()
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot commit inactive transaction",
                engine=self._engine_name(),
            )

    def _ensure_rollback_allowed(self) -> None:
        """Rejects rollback only when the transaction has already completed."""
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback inactive transaction",
                engine=self._engine_name(),
            )

    def _ensure_savepoint_supported(self) -> None:
        """Raises a coded transaction error when savepoints are unsupported."""
        if not self.supports_savepoints:
            raise _transaction_error(
                self._savepoint_error_message,
                engine=self._engine_name(),
            )

    def _prepare_savepoint(self, name: str) -> str:
        """Validates state, open streams, and name before creating a savepoint."""
        self._ensure_savepoint_supported()
        self._ensure_executable(action="create savepoint")
        return _validate_savepoint_name(name)

    def _prepare_rollback_to_savepoint(self, name: str) -> str:
        """Validates state, open streams, and name before rolling back to a savepoint."""
        self._ensure_savepoint_supported()
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback to savepoint on inactive transaction",
                engine=self._engine_name(),
            )
        self._ensure_no_open_stream()
        return _validate_savepoint_name(name)

    def _prepare_release_savepoint(self, name: str) -> str:
        """Validates state, open streams, and name before releasing a savepoint."""
        self._ensure_savepoint_supported()
        self._ensure_executable(action="release savepoint")
        return _validate_savepoint_name(name)

    def _record_savepoint(self, name: str, data: Any = None) -> None:
        """Pushes a savepoint entry onto the ordered savepoint stack."""
        self._savepoints.append((name, data))

    def _last_savepoint_index(self, name: str) -> int | None:
        """Returns the most recent stack index matching ``name``."""
        for index in range(len(self._savepoints) - 1, -1, -1):
            if self._savepoints[index][0] == name:
                return index
        return None

    def _pop_savepoint_rollback(self, name: str, *, allow_missing: bool = False) -> Any:
        """Restores stack depth to ``name`` (discarding nested savepoints after it)."""
        idx = self._last_savepoint_index(name)
        if idx is None:
            if allow_missing:
                return None
            raise _transaction_error(
                f"Savepoint {name!r} does not exist",
                engine=self._engine_name(),
            )
        data = self._savepoints[idx][1]
        del self._savepoints[idx + 1 :]
        return data

    def _pop_savepoint_release(self, name: str, *, allow_missing: bool = False) -> Any:
        """Pops ``name`` and all nested savepoints created after it."""
        idx = self._last_savepoint_index(name)
        if idx is None:
            if allow_missing:
                return None
            raise _transaction_error(
                f"Savepoint {name!r} does not exist",
                engine=self._engine_name(),
            )
        data = self._savepoints[idx][1]
        del self._savepoints[idx:]
        return data

    def _run_sync_op(self, fn: Callable[[], _T]) -> _T:
        """Runs a driver call synchronously, marking the transaction FAILED on error."""
        try:
            return fn()
        except BaseException:
            self._mark_failed()
            raise

    def _run_sync_commit(self, commit_fn: Callable[[], Any]) -> None:
        """Commits synchronously, marking FAILED on error and restoring connection state."""
        with self._completion_lock:
            self._ensure_commit_allowed()
            try:
                commit_fn()
                self._state = "COMMITTED"
                self._savepoints.clear()
            except BaseException:
                self._mark_failed()
                raise
            finally:
                self._restore_connection()

    def _run_sync_rollback(self, rollback_fn: Callable[[], Any]) -> None:
        """Closes any open stream, rolls back synchronously, and restores connection state."""
        with self._completion_lock:
            self._ensure_rollback_allowed()
            stream = self._take_active_stream()
            try:
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass
                rollback_fn()
                self._state = "ROLLED_BACK"
                self._savepoints.clear()
            except BaseException:
                self._mark_failed()
                raise
            finally:
                self._restore_connection()

    async def _run_async_op(self, coro_fn: Callable[[], Awaitable[_T]]) -> _T:
        """Awaits a driver call, marking the transaction FAILED on error or cancellation."""
        try:
            return await coro_fn()
        except BaseException:
            self._mark_failed()
            raise

    async def _run_async_commit(self, commit_fn: Callable[[], Awaitable[Any]]) -> None:
        """Commits asynchronously, marking FAILED on error/cancel and restoring state."""
        self._ensure_commit_allowed()
        try:
            await commit_fn()
            self._state = "COMMITTED"
            self._savepoints.clear()
        except BaseException:
            self._mark_failed()
            raise
        finally:
            await self._restore_connection_async()

    async def _run_async_rollback(self, rollback_fn: Callable[[], Awaitable[Any]]) -> None:
        """Closes any open stream, rolls back asynchronously, and restores state."""
        self._ensure_rollback_allowed()
        stream = self._take_active_stream()
        try:
            if stream is not None:
                try:
                    close_res = stream.close()
                    if inspect.isawaitable(close_res):
                        await close_res
                except Exception:
                    pass
            await rollback_fn()
            self._state = "ROLLED_BACK"
            self._savepoints.clear()
        except BaseException:
            self._mark_failed()
            raise
        finally:
            await self._restore_connection_async()

    def _cm_exit_sync(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
        *,
        commit_fn: Callable[[], None],
        rollback_fn: Callable[[], None],
    ) -> None:
        """Handles synchronous context manager exit for bridge transactions."""
        del exc_val, exc_tb
        if exc_type is not None:
            if self._state in ("ACTIVE", "FAILED"):
                try:
                    rollback_fn()
                except Exception:
                    pass
            return
        if self._state == "ACTIVE":
            try:
                commit_fn()
            except BaseException:
                # Still ACTIVE means the commit was refused before it was sent.
                if self._state == "ACTIVE":
                    try:
                        rollback_fn()
                    except Exception:
                        pass
                raise
        elif self._state == "FAILED":
            try:
                rollback_fn()
            except Exception:
                pass
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )

    async def _cm_exit_async(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
        *,
        commit_fn: Callable[[], Awaitable[None]],
        rollback_fn: Callable[[], Awaitable[None]],
    ) -> None:
        """Handles asynchronous context manager exit for bridge transactions."""
        del exc_val, exc_tb
        if exc_type is not None:
            if self._state in ("ACTIVE", "FAILED"):
                try:
                    await rollback_fn()
                except Exception:
                    pass
            return
        if self._state == "ACTIVE":
            try:
                await commit_fn()
            except BaseException:
                # Still ACTIVE means the commit was refused before it was sent.
                if self._state == "ACTIVE":
                    try:
                        await rollback_fn()
                    except Exception:
                        pass
                raise
        elif self._state == "FAILED":
            try:
                await rollback_fn()
            except Exception:
                pass
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )


class _SyncBridgeTransactionMixin(_BridgeTransactionBase):
    """Synchronous context manager wiring for :class:`_BridgeTransactionBase`."""

    def commit(self) -> None:
        """Commits the transaction."""
        raise NotImplementedError

    def rollback(self) -> None:
        """Rolls the transaction back."""
        raise NotImplementedError

    def __enter__(self) -> Self:
        """Enters the synchronous transaction context."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back on exception or aborted state."""
        self._cm_exit_sync(
            exc_type,
            exc_val,
            exc_tb,
            commit_fn=self.commit,
            rollback_fn=self.rollback,
        )


class _AsyncBridgeTransactionMixin(_BridgeTransactionBase):
    """Asynchronous context manager wiring for native-async bridge transactions."""

    async def commit(self) -> None:
        """Commits the transaction asynchronously."""
        raise NotImplementedError

    async def rollback(self) -> None:
        """Rolls the transaction back asynchronously."""
        raise NotImplementedError

    async def __aenter__(self) -> Self:
        """Enters the asynchronous transaction context."""
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back on exception or aborted state."""
        await self._cm_exit_async(
            exc_type,
            exc_val,
            exc_tb,
            commit_fn=self.commit,
            rollback_fn=self.rollback,
        )


class _AsyncWrappedTransactionBase:
    """Thin async facade delegating state to an underlying sync bridge transaction."""

    def __init__(self, transaction: _BridgeTransactionBase) -> None:
        """Initializes the async facade around ``transaction``."""
        self._sync = transaction

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'FAILED', 'COMMITTED', 'ROLLED_BACK')."""
        return self._sync.state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction currently accepts statements."""
        return self._sync.is_active

    @property
    def supports_savepoints(self) -> bool:
        """Returns whether the transaction supports savepoints."""
        return self._sync.supports_savepoints

    async def _await_sync(
        self,
        coro: Awaitable[_T],
        *,
        restore_on_cancel: bool = False,
    ) -> _T:
        """Awaits an offloaded or cooperative call, marking FAILED on cancellation."""
        try:
            return await coro
        except asyncio.CancelledError:
            self._sync._mark_failed()
            if restore_on_cancel:
                self._sync._restore_connection()
            raise

    async def commit(self) -> None:
        """Commits the transaction asynchronously."""
        raise NotImplementedError

    async def rollback(self) -> None:
        """Rolls the transaction back asynchronously."""
        raise NotImplementedError

    async def __aenter__(self) -> Self:
        """Enters the asynchronous transaction context."""
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back on exception or aborted state."""
        await self._sync._cm_exit_async(
            exc_type,
            exc_val,
            exc_tb,
            commit_fn=self.commit,
            rollback_fn=self.rollback,
        )
