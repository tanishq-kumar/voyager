"""Offline regression tests for issue #507 runtime, concurrency, and state-machine fixes."""

from __future__ import annotations

import asyncio
import gc
import threading
import warnings
from typing import Any

import duckdb
import pytest
from test_native_result_stream import _BoltStreamStub
from voyager_ogm import (
    AsyncSession,
    Session,
    VoyagerError,
    VoyagerTransactionError,
    _voyager_rs,
)
from voyager_ogm._voyager_rs import AstExpr, compile_query_from_spec


def _deep_list(depth: int) -> list[Any]:
    val: Any = 1
    for _ in range(depth):
        val = [val]
    return val


def _deep_dict(depth: int) -> dict[str, Any]:
    val: Any = 1
    for _ in range(depth):
        val = {"k": val}
    return val


# ---------------------------------------------------------------------------
# Case 1: Recursion depth cap across PyO3 Python->Rust converters
# ---------------------------------------------------------------------------


def test_pyo3_cyclic_and_deep_containers_raise_coded_voyager_error() -> None:
    """Self-referencing and depth>256 inputs raise RECURSION_DEPTH_EXCEEDED without crashing."""
    cyclic_list: list[Any] = []
    cyclic_list.append(cyclic_list)
    cyclic_dict: dict[str, Any] = {}
    cyclic_dict["self"] = cyclic_dict

    deep_list = _deep_list(257)
    deep_dict = _deep_dict(257)

    # 1. AstExpr.literal (py_to_literal)
    for bad in (cyclic_list, cyclic_dict, deep_list, deep_dict):
        with pytest.raises(VoyagerError) as exc_info:
            AstExpr.literal(bad)
        assert exc_info.value.code == "RECURSION_DEPTH_EXCEEDED"

    # Depth 256 (within limit: root at 0 .. leaf at 256) succeeds.
    assert AstExpr.literal(_deep_list(256)) is not None
    assert AstExpr.literal(_deep_dict(256)) is not None

    # 2. inspect_native_params (py_any_to_param_value)
    for key, bad in [
        ("cl", cyclic_list),
        ("cd", cyclic_dict),
        ("dl", deep_list),
        ("dd", deep_dict),
    ]:
        with pytest.raises(VoyagerError) as exc_info:
            _voyager_rs.inspect_native_params({key: bad})
        assert exc_info.value.code == "RECURSION_DEPTH_EXCEEDED"

    assert _voyager_rs.inspect_native_params({"ok": _deep_list(256)})
    assert _voyager_rs.inspect_native_params({"ok": _deep_dict(256)})

    # 3. NativeClient.execute_sync (py_dict_to_params -> py_any_to_param_value)
    stub = _BoltStreamStub()
    client = _voyager_rs.NativeClient(stub.uri, min_idle=1, max_size=2)
    try:
        for key, bad in [
            ("cl", cyclic_list),
            ("cd", cyclic_dict),
            ("dl", deep_list),
            ("dd", deep_dict),
        ]:
            with pytest.raises(VoyagerError) as exc_info:
                client.execute_sync("RETURN 1", {key: bad})
            assert exc_info.value.code == "RECURSION_DEPTH_EXCEEDED"
    finally:
        client.close()
        stub.close()

    # 4. compile_query_from_spec (py_spec_to_json_value)
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(cyclic_dict, "cypher")
    assert exc_info.value.code == "RECURSION_DEPTH_EXCEEDED"


# ---------------------------------------------------------------------------
# Case 3: Thread sharing Session during a single-connection bridge transaction
# ---------------------------------------------------------------------------


def test_thread_sharing_session_during_bridge_tx_rejected() -> None:
    """Thread 2 cannot hijack Thread 1's single-connection bridge transaction."""
    con = duckdb.connect()
    session = Session(con, dialect="duckpgq")
    try:
        session.execute("CREATE TABLE zz_fix507_threads (x INT)")
        tx_ready = threading.Event()
        thread2_errors: list[BaseException] = []
        thread2_tx_errors: list[BaseException] = []

        def worker() -> None:
            assert tx_ready.wait(timeout=5)
            try:
                session.execute("INSERT INTO zz_fix507_threads VALUES (999)")
            except BaseException as exc:
                thread2_errors.append(exc)
            try:
                with session.transaction():
                    pass
            except BaseException as exc:
                thread2_tx_errors.append(exc)

        t2 = threading.Thread(target=worker)
        t2.start()
        with session.transaction() as tx:
            tx.execute("INSERT INTO zz_fix507_threads VALUES (1)")
            tx_ready.set()
            t2.join(timeout=5)
            tx.rollback()

        assert len(thread2_errors) == 1
        assert isinstance(thread2_errors[0], VoyagerTransactionError)
        assert thread2_errors[0].code == "TRANSACTION_ERROR"
        assert len(thread2_tx_errors) == 1
        assert isinstance(thread2_tx_errors[0], VoyagerTransactionError)
        assert thread2_tx_errors[0].code == "TRANSACTION_ERROR"
        assert session.execute("SELECT * FROM zz_fix507_threads").all() == []
    finally:
        session.close()


# ---------------------------------------------------------------------------
# Case 4: Circuit breaker stream rules (backend="auto", semantic errors, async bridge)
# ---------------------------------------------------------------------------


class _FakeNativeStream:
    def __init__(self, exc: Exception) -> None:
        self.columns = ["x"]
        self.is_server_streaming = True
        self.is_closed = False
        self._exc = exc

    def next_chunk_sync(self) -> Any:
        raise self._exc

    async def next_chunk(self) -> Any:
        raise self._exc

    def close_sync(self) -> None:
        self.is_closed = True

    async def close(self) -> None:
        self.is_closed = True


class _FakeNativeClient:
    def __init__(self, stream_exc: Exception) -> None:
        self._stream_exc = stream_exc

    def execute_sync(self, query: str, params: dict[str, Any] | None = None) -> Any:
        return type("Res", (), {"stream": None, "summary": None})()

    async def execute(self, query: str, params: dict[str, Any] | None = None) -> Any:
        return type("Res", (), {"stream": None, "summary": None})()

    def stream_sync(
        self, query: str, params: dict[str, Any] | None = None, fetch_size: int = 100
    ) -> _FakeNativeStream:
        return _FakeNativeStream(self._stream_exc)

    async def stream(
        self, query: str, params: dict[str, Any] | None = None, fetch_size: int = 100
    ) -> _FakeNativeStream:
        return _FakeNativeStream(self._stream_exc)

    def close(self) -> None:
        pass

    async def close_async(self) -> None:
        pass


def test_circuit_breaker_ignores_semantic_midstream_and_native_only_errors() -> None:
    """Only native transport errors under backend='auto' trip the circuit breaker."""
    # 1. Semantic SQLSTATE mid-stream error under backend="auto" does NOT trip circuit.
    semantic_err = VoyagerError(
        "Protocol error: ERROR: division by zero (SQLSTATE 22012)",
        code="PROTOCOL_ERROR",
        context={"backend": "native", "native_code": "22012"},
    )
    auto_sem = Session(bridge=_FakeNativeClient(semantic_err), backend="auto")
    try:
        with pytest.raises(VoyagerError):
            next(auto_sem.stream("SELECT 1/0"))
        assert auto_sem.circuit_router.state == "closed"
        assert auto_sem.consecutive_native_failures == 0
    finally:
        auto_sem.close()

    # 2. Transport mid-stream error under backend="native" does NOT trip circuit.
    native_only = Session(
        bridge=_FakeNativeClient(ConnectionResetError("peer reset")),
        backend="native",
    )
    try:
        with pytest.raises(ConnectionResetError):
            next(native_only.stream("SELECT 1"))
        assert native_only.circuit_router.state == "closed"
        assert native_only.consecutive_native_failures == 0
    finally:
        native_only.close()

    # 3. Transport mid-stream error under backend="auto" DOES trip circuit.
    auto_trans = Session(
        bridge=_FakeNativeClient(ConnectionResetError("peer reset")),
        backend="auto",
    )
    try:
        with pytest.raises(ConnectionResetError):
            next(auto_trans.stream("SELECT 1"))
        assert auto_trans.circuit_router.state == "open"
        assert auto_trans.consecutive_native_failures == 1
    finally:
        auto_trans.close()


@pytest.mark.asyncio
async def test_async_session_stream_bridge_error_does_not_trip_native_circuit() -> None:
    """AsyncSession.stream() must not wire _record_native_failure onto bridge streams."""

    class _FailingBridgeStream:
        columns = ["x"]
        is_server_streaming = True
        is_closed = False

        def next_batch(self) -> Any:
            raise ConnectionError("bridge stream dropped")

        def close(self) -> None:
            self.is_closed = True

    class _AsyncBridge:
        async def execute(self, stmt: str, params: dict[str, Any] | None = None) -> list[Any]:
            return []

        def execute_to_polars(self, stmt: str, params: dict[str, Any] | None = None) -> Any:
            return None

        async def execute_bulk(self, plan: Any, batches: Any = None) -> Any:
            return None

        async def stream(
            self, stmt: str, params: dict[str, Any] | None = None, fetch_size: int = 100
        ) -> _FailingBridgeStream:
            return _FailingBridgeStream()

        async def close(self) -> None:
            pass

    session = AsyncSession(_AsyncBridge(), backend="bridge")
    try:
        with pytest.raises(VoyagerError, match="bridge stream dropped") as exc_info:
            async with session.stream("RETURN 1") as stream:
                async for _ in stream:
                    pass
        assert exc_info.value.code == "CONNECTION_FAILED"
        assert isinstance(exc_info.value.__cause__, ConnectionError)
        assert session.circuit_router.state == "closed"
        assert session.consecutive_native_failures == 0
    finally:
        await session.close()


# ---------------------------------------------------------------------------
# Case 5: DuckDB bridge tx.stream() open failure marks transaction FAILED
# ---------------------------------------------------------------------------


def test_duckdb_bridge_tx_stream_open_failure_marks_failed() -> None:
    """DuckDbBridgeTransaction.stream() open failure transitions tx.state to FAILED."""
    con = duckdb.connect()
    session = Session(con, dialect="duckpgq")
    try:
        with pytest.raises(VoyagerTransactionError):
            with session.transaction() as tx:
                with pytest.raises(duckdb.CatalogException):
                    tx.stream("SELECT * FROM zz_fix507_nonexistent_table")
                assert tx.state == "FAILED"
                assert tx.is_active is False
                with pytest.raises(VoyagerTransactionError):
                    tx.execute("SELECT 1 AS ok")
        # Transaction can still be rolled back explicitly after stream open failure.
        with session.transaction() as tx:
            with pytest.raises(duckdb.CatalogException):
                tx.stream("SELECT * FROM zz_fix507_nonexistent_table")
            assert tx.state == "FAILED"
            tx.rollback()
            assert tx.state == "ROLLED_BACK"
    finally:
        session.close()


# ---------------------------------------------------------------------------
# Case 6: Savepoint rollback allowed in FAILED state (offline wrapper check)
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_transaction_wrappers_allow_rollback_to_savepoint_in_failed_state() -> None:
    """Transaction and AsyncTransaction wrappers allow rollback_to_savepoint when FAILED."""

    class _RecoverableDriverTx:
        def __init__(self) -> None:
            self.state = "ACTIVE"
            self.is_active = True
            self.supports_savepoints = True

        def execute_sync(self, stmt: str, params: Any = None) -> Any:
            if stmt == "FAIL":
                self.state = "FAILED"
                self.is_active = False
                raise RuntimeError("boom")
            return type(
                "Res",
                (),
                {
                    "stream": type(
                        "Stream",
                        (),
                        {"to_dicts": lambda _s: [{"ok": 1}], "columns": ["ok"]},
                    )(),
                    "summary": None,
                    "has_age_columns": False,
                },
            )()

        async def execute(self, stmt: str, params: Any = None) -> list[dict[str, Any]]:
            return self.execute_sync(stmt, params)

        def savepoint_sync(self, name: str) -> None:
            pass

        async def savepoint(self, name: str) -> None:
            pass

        def rollback_to_savepoint_sync(self, name: str) -> None:
            self.state = "ACTIVE"
            self.is_active = True

        async def rollback_to_savepoint(self, name: str) -> None:
            self.rollback_to_savepoint_sync(name)

        def release_savepoint_sync(self, name: str) -> None:
            pass

        async def release_savepoint(self, name: str) -> None:
            pass

        def commit_sync(self) -> None:
            self.state = "COMMITTED"
            self.is_active = False

        async def commit(self) -> None:
            self.commit_sync()

        def rollback_sync(self) -> None:
            self.state = "ROLLED_BACK"
            self.is_active = False

        async def rollback(self) -> None:
            self.rollback_sync()

    # Sync Transaction wrapper
    sync_client = type(
        "C",
        (),
        {
            "begin_transaction_sync": lambda _self: _RecoverableDriverTx(),
            "execute_sync": lambda _self, *_a: None,
            "close": lambda _self: None,
        },
    )()
    sync_sess = Session(bridge=sync_client, dialect="sql_pgq", backend="native")
    with sync_sess.transaction() as tx:
        tx.create_savepoint("sp1")
        with pytest.raises(RuntimeError, match="boom"):
            tx.execute("FAIL")
        assert tx.state == "FAILED"
        tx.rollback_to_savepoint("sp1")
        assert tx.state == "ACTIVE"
        assert tx.execute("SELECT 1").all() == [{"ok": 1}]
    sync_sess.close()

    # AsyncTransaction wrapper
    async_client = type(
        "AC",
        (),
        {
            "begin_transaction": lambda _self: asyncio.sleep(0, result=_RecoverableDriverTx()),
            "execute": lambda _self, *_a: asyncio.sleep(0, result=None),
            "execute_sync": lambda _self, *_a: None,
            "close_async": lambda _self: asyncio.sleep(0),
        },
    )()
    async_sess = AsyncSession(bridge=async_client, dialect="sql_pgq", backend="native")
    async with async_sess.transaction() as atx:
        await atx.create_savepoint("sp1")
        with pytest.raises(RuntimeError, match="boom"):
            await atx.execute("FAIL")
        assert atx.state == "FAILED"
        await atx.rollback_to_savepoint("sp1")
        assert atx.state == "ACTIVE"
        assert (await atx.execute("SELECT 1")).all() == [{"ok": 1}]
    await async_sess.close()


# ---------------------------------------------------------------------------
# Case 7: AsyncResultStream.aclose() before open() must not underflow stream count
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_unopened_async_stream_aclose_preserves_active_stream_count() -> None:
    """Closing an unopened AsyncResultStream never decrements another stream's count."""
    con = duckdb.connect()
    session = AsyncSession(con, dialect="duckpgq")
    try:
        s1 = await session.stream("SELECT range AS x FROM range(1, 20)", fetch_size=5)
        assert session.active_stream_count == 1

        s2 = session.stream("SELECT 1 AS y")
        assert session.active_stream_count == 1
        await s2.aclose()
        assert session.active_stream_count == 1

        with pytest.raises(VoyagerError) as exc_info:
            await s2.open()
        assert exc_info.value.code == "CLOSED"

        await s1.aclose()
        assert session.active_stream_count == 0
    finally:
        await session.close()


# ---------------------------------------------------------------------------
# Case 8: Concurrent AsyncTransaction.begin() and repeated begin() guards
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_concurrent_and_repeated_begin_rejected_with_coded_error() -> None:
    """Concurrent asyncio.gather(tx1.begin(), tx2.begin()) and repeated begin() fail with TRANSACTION_ERROR."""
    stub = _BoltStreamStub()
    session = AsyncSession(stub.uri, dialect="cypher", backend="native", pool_size=4)
    try:
        # 1. Two transactions created in the same task, begun concurrently via gather
        tx1 = session.transaction()
        tx2 = session.transaction()
        results = await asyncio.gather(tx1.begin(), tx2.begin(), return_exceptions=True)
        successes = [r for r in results if not isinstance(r, BaseException)]
        failures = [r for r in results if isinstance(r, BaseException)]
        assert len(successes) == 1
        assert len(failures) == 1
        assert isinstance(failures[0], VoyagerTransactionError)
        assert failures[0].code == "TRANSACTION_ERROR"
        assert session.native_client._pool_metrics()["active_count"] == 1
        await successes[0].rollback()
        assert session.native_client._pool_metrics()["active_count"] == 0

        # 2. Same transaction begun concurrently via gather
        tx3 = session.transaction()
        same_results = await asyncio.gather(tx3.begin(), tx3.begin(), return_exceptions=True)
        same_ok = [r for r in same_results if not isinstance(r, BaseException)]
        same_err = [r for r in same_results if isinstance(r, BaseException)]
        assert len(same_ok) == 1
        assert len(same_err) == 1
        assert isinstance(same_err[0], VoyagerTransactionError)
        assert same_err[0].code == "TRANSACTION_ERROR"

        # 3. Sequential repeated begin() on an already-begun transaction
        with pytest.raises(VoyagerTransactionError) as exc_info:
            await tx3.begin()
        assert exc_info.value.code == "TRANSACTION_ERROR"
        await tx3.rollback()
        assert session.native_client._pool_metrics()["active_count"] == 0
    finally:
        await session.close()
        stub.close()


def test_sync_repeated_begin_rejected_with_coded_error() -> None:
    """Repeated begin() on synchronous Transaction raises TRANSACTION_ERROR."""
    session = Session(duckdb.connect(), dialect="duckpgq")
    try:
        with session.transaction() as tx:
            with pytest.raises(VoyagerTransactionError) as exc_info:
                tx.begin()
            assert exc_info.value.code == "TRANSACTION_ERROR"
    finally:
        session.close()


# ---------------------------------------------------------------------------
# Case 9: Session.close() / AsyncSession.close() close open streams (DuckDB offline)
# ---------------------------------------------------------------------------


def test_session_close_closes_open_duckdb_stream_and_weakly_tracks() -> None:
    """Session.close() closes open DuckDB bridge streams and next() raises CLOSED."""
    session = Session(duckdb.connect(), dialect="duckpgq")
    stream = session.stream("SELECT range AS x FROM range(1, 100)", fetch_size=10)
    first = next(stream)
    assert len(first) == 10
    assert session.active_stream_count == 1

    session.close()
    assert stream.is_closed is True
    assert session.active_stream_count == 0
    with pytest.raises(VoyagerError) as exc_info:
        next(stream)
    assert exc_info.value.code == "CLOSED"
    stream.close()  # idempotent

    # Weak tracking does not keep unclosed streams alive across GC.
    session2 = Session(duckdb.connect(), dialect="duckpgq")

    def _leak() -> None:
        st = session2.stream("SELECT range AS x FROM range(1, 20)", fetch_size=5)
        next(st)

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        _leak()
        gc.collect()
    assert any(issubclass(w.category, ResourceWarning) for w in caught)
    assert session2.active_stream_count == 0
    session2.close()


@pytest.mark.asyncio
async def test_async_session_close_closes_open_and_unopened_duckdb_streams() -> None:
    """AsyncSession.close() closes open and unopened AsyncResultStreams."""
    session = AsyncSession(duckdb.connect(), dialect="duckpgq")
    open_stream = await session.stream("SELECT range AS x FROM range(1, 100)", fetch_size=10)
    unopened_stream = session.stream("SELECT range AS x FROM range(1, 20)", fetch_size=5)
    first = await open_stream.__anext__()
    assert len(first) == 10
    assert session.active_stream_count == 1

    await session.close()
    assert open_stream.is_closed is True
    assert unopened_stream.is_closed is True
    assert session.active_stream_count == 0

    for st in (open_stream, unopened_stream):
        with pytest.raises(VoyagerError) as exc_info:
            await st.__anext__()
        assert exc_info.value.code == "CLOSED"
