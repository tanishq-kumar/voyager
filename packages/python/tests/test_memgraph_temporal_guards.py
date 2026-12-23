"""Unit tests for the Python engine compile option and Memgraph temporal guards."""

from __future__ import annotations

import datetime
import warnings
from collections.abc import Awaitable, Callable
from types import SimpleNamespace

import pytest
from voyager_ogm import (
    AsyncSession,
    AsyncTransaction,
    Duration,
    Query,
    ServerInfo,
    Session,
    VoyagerError,
    fn,
    lit,
)
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    Neo4jBoltBridge,
)


def _server_info(agent: str) -> SimpleNamespace:
    return SimpleNamespace(agent=agent, protocol_version=(5, 4), _metadata={"server": agent})


class _FakeSyncDriverTransaction:
    def __init__(self, driver: _SyncDriver) -> None:
        self._driver = driver
        self._closed = False
        self.is_active = True
        self.state = "ACTIVE"

    def run(self, statement: str, parameters: object) -> list[dict[str, object]]:
        self._driver.run_calls.append((statement, parameters))
        return [{"v": "ok"}]

    def commit(self) -> None:
        self._closed = True
        self.is_active = False
        self.state = "COMMITTED"

    def rollback(self) -> None:
        self._closed = True
        self.is_active = False
        self.state = "ROLLED_BACK"

    def closed(self) -> bool:
        return self._closed


class _SyncSessionContext:
    def __init__(self, driver: _SyncDriver) -> None:
        self._driver = driver

    def __enter__(self) -> _SyncSessionContext:
        return self

    def __exit__(self, *_args: object) -> bool:
        return False

    def run(self, statement: str, parameters: object) -> list[dict[str, object]]:
        self._driver.run_calls.append((statement, parameters))
        return [{"v": "ok"}]

    def begin_transaction(self, **_kwargs: object) -> _FakeSyncDriverTransaction:
        tx = _FakeSyncDriverTransaction(self._driver)
        self._driver.transactions.append(tx)
        return tx

    def close(self) -> None:
        return None


class _SyncDriver:
    def __init__(self, agent: str) -> None:
        self.agent = agent
        self.run_calls: list[tuple[str, object]] = []
        self.session_calls = 0
        self.server_info_calls = 0
        self.transactions: list[_FakeSyncDriverTransaction] = []

    def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        return _server_info(self.agent)

    def session(self, **_kwargs: object) -> _SyncSessionContext:
        self.session_calls += 1
        return _SyncSessionContext(self)

    def close(self) -> None:
        return None


class _FakeDriverResult:
    def keys(self) -> list[str]:
        return ["v"]

    async def data(self) -> list[dict[str, object]]:
        return [{"v": "ok"}]


class _FakeDriverTransaction:
    def __init__(self, driver: _AsyncDriver) -> None:
        self._driver = driver
        self._closed = False
        self.committed = False
        self.rolled_back = False

    def closed(self) -> bool:
        return self._closed

    async def run(self, statement: str, parameters: object) -> _FakeDriverResult:
        self._driver.run_calls.append((statement, parameters))
        return _FakeDriverResult()

    async def commit(self) -> None:
        self.committed = True
        self._closed = True

    async def rollback(self) -> None:
        self.rolled_back = True
        self._closed = True


class _AsyncSessionContext:
    def __init__(self, driver: _AsyncDriver) -> None:
        self._driver = driver

    async def __aenter__(self) -> _AsyncSessionContext:
        return self

    async def __aexit__(self, *_args: object) -> bool:
        return False

    async def run(self, statement: str, parameters: object) -> object:
        self._driver.run_calls.append((statement, parameters))
        return _FakeDriverResult()

    async def begin_transaction(self, **_kwargs: object) -> _FakeDriverTransaction:
        tx = _FakeDriverTransaction(self._driver)
        self._driver.transactions.append(tx)
        return tx

    async def close(self) -> None:
        return None


class _AsyncDriver:
    def __init__(self, agent: str) -> None:
        self.agent = agent
        self.run_calls: list[tuple[str, object]] = []
        self.session_calls = 0
        self.server_info_calls = 0
        self.transactions: list[_FakeDriverTransaction] = []

    async def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        return _server_info(self.agent)

    def session(self, **_kwargs: object) -> _AsyncSessionContext:
        self.session_calls += 1
        return _AsyncSessionContext(self)

    async def close(self) -> None:
        return None


def test_query_compile_engine_memgraph_refuses_the_two_literal_kinds() -> None:
    cases = [
        (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
        (Duration(months=1), "duration literal"),
        (Duration(months=0, days=2), None),
        (datetime.time(12, 30), None),
        (datetime.time(12, 30, 0, 123_000), None),
        (datetime.time(12, 30, 0, 123_456), None),
        (datetime.timedelta(days=2), None),
    ]
    for value, kind in cases:
        query = Query().return_(v=value)
        if kind is None:
            assert query.compile("cypher", engine="memgraph").statement
        else:
            with pytest.raises(VoyagerError) as exc_info:
                query.compile("cypher", engine="memgraph")
            error = exc_info.value
            assert error.code == "UNSUPPORTED_FEATURE", (value, error)
            text = str(error)
            assert kind in text and "memgraph" in text, text


def test_query_compile_engine_none_and_neo4j_stay_byte_identical() -> None:
    query = Query().return_(t=datetime.time(12, 30, tzinfo=datetime.UTC), d=Duration(months=1))
    baseline = query.compile("cypher")
    for engine in ("neo4j_community", "neo4j_enterprise", "falkordb"):
        compiled = query.compile("cypher", engine=engine)
        assert compiled.statement == baseline.statement
        assert compiled.parameters == baseline.parameters


def test_query_compile_rejects_unknown_engine() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        Query().return_(v=1).compile("cypher", engine="not_an_engine")
    assert exc_info.value.code == "UNSUPPORTED_DIALECT"


def test_sync_session_memgraph_detection_refuses_before_sending() -> None:
    driver = _SyncDriver("Neo4j/v5.11.0 compatible graph database server - Memgraph")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        for value, kind in (
            (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
            (Duration(months=1), "duration literal"),
        ):
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(Query().return_(v=value))
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert kind in str(exc_info.value)
        assert driver.run_calls == []
        assert session.execute(Query().return_(v=datetime.time(12, 30))).all() == [{"v": "ok"}]
        assert len(driver.run_calls) == 1
    finally:
        session.close()


def test_sync_session_neo4j_detection_never_sets_memgraph() -> None:
    driver = _SyncDriver("Neo4j/5.26.33")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        for value in (datetime.time(12, 30, tzinfo=datetime.UTC), Duration(months=1)):
            assert session.execute(Query().return_(v=value)).all() == [{"v": "ok"}]
        assert len(driver.run_calls) == 2
        assert driver.server_info_calls == 1
        assert driver.session_calls == 2
    finally:
        session.close()


def test_sync_session_plain_query_does_not_probe_on_neo4j() -> None:
    driver = _SyncDriver("Neo4j/5.26.33")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        assert session.execute(Query().return_(v=1)).all() == [{"v": "ok"}]
        assert len(driver.run_calls) == 1
        assert driver.session_calls == 1
        assert driver.server_info_calls == 0
    finally:
        session.close()


def test_sync_session_dry_run_never_probes_and_uses_detected_engine() -> None:
    driver = _SyncDriver("Memgraph/2.20.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        result = session.execute(
            Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)), dry_run=True
        )
        assert "time(" in result.statement
        assert driver.server_info_calls == 0
        assert driver.session_calls == 0
        assert driver.run_calls == []

        info = session.server_info()
        assert info.product == "Memgraph"
        assert driver.server_info_calls == 1
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(
                Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)), dry_run=True
            )
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert driver.session_calls == 0
        assert driver.run_calls == []
    finally:
        session.close()


@pytest.mark.asyncio
async def test_async_session_memgraph_detection_refuses_execute_and_stream() -> None:
    driver = _AsyncDriver("Memgraph/2.20.0")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        with pytest.raises(VoyagerError) as exc_info:
            await session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "zoned time" in str(exc_info.value)
        assert driver.run_calls == []

        second_driver = _AsyncDriver("Memgraph/2.20.0")
        second_session = AsyncSession(bridge=AsyncNeo4jBoltBridge(second_driver), dialect="cypher")
        try:
            with pytest.raises(VoyagerError) as stream_info:
                await second_session.stream(Query().return_(v=Duration(months=1)))
            assert stream_info.value.code == "UNSUPPORTED_FEATURE"
            assert "duration literal" in str(stream_info.value)
            assert second_driver.run_calls == []
        finally:
            await second_session.close()
    finally:
        await session.close()


@pytest.mark.asyncio
async def test_async_session_neo4j_detection_never_sets_memgraph() -> None:
    driver = _AsyncDriver("Neo4j/5.26.33")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        result = await session.execute(Query().return_(v=Duration(months=1)))
        assert result.all() == [{"v": "ok"}]
        assert len(driver.run_calls) == 1
        assert driver.session_calls == 1
        assert driver.server_info_calls == 1
    finally:
        await session.close()


@pytest.mark.asyncio
async def test_async_session_plain_query_does_not_probe() -> None:
    driver = _AsyncDriver("Neo4j/5.26.33")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        result = await session.execute(Query().return_(v=1))
        assert result.all() == [{"v": "ok"}]
        assert driver.server_info_calls == 0
        assert driver.session_calls == 1
        assert len(driver.run_calls) == 1
    finally:
        await session.close()


@pytest.mark.asyncio
async def test_async_session_dry_run_never_probes_and_uses_detected_engine() -> None:
    driver = _AsyncDriver("Memgraph/2.20.0")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        result = await session.execute(
            Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)), dry_run=True
        )
        assert "time(" in result.statement
        assert driver.server_info_calls == 0
        assert driver.session_calls == 0
        assert driver.run_calls == []

        info = await session.server_info()
        assert info.product == "Memgraph"
        assert driver.server_info_calls == 1
        with pytest.raises(VoyagerError) as exc_info:
            await session.execute(
                Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)), dry_run=True
            )
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert driver.session_calls == 0
        assert driver.run_calls == []
    finally:
        await session.close()


class _TransientSyncDriver(_SyncDriver):
    def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        if self.server_info_calls == 1:
            raise RuntimeError("transient probe failure")
        return _server_info(self.agent)


class _RaisingSyncDriver(_SyncDriver):
    def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        raise RuntimeError("permanent probe failure")


class _TransientAsyncDriver(_AsyncDriver):
    async def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        if self.server_info_calls == 1:
            raise RuntimeError("transient probe failure")
        return _server_info(self.agent)


class _RaisingAsyncDriver(_AsyncDriver):
    async def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        raise RuntimeError("permanent probe failure")


def test_sync_probe_failure_is_not_latched_and_retries_next_guarded_query() -> None:
    driver = _TransientSyncDriver("Memgraph/2.20.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        with pytest.raises(VoyagerError) as first:
            session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert first.value.code == "UNSUPPORTED_FEATURE"
        assert "product is unknown" in str(first.value)
        assert "pass engine= explicitly" in str(first.value)
        assert driver.server_info_calls == 1
        assert driver.run_calls == []

        with pytest.raises(VoyagerError) as second:
            session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert second.value.code == "UNSUPPORTED_FEATURE"
        assert "zoned time" in str(second.value)
        assert driver.server_info_calls == 2
        assert driver.run_calls == []

        assert session.execute(Query().return_(v=1)).all() == [{"v": "ok"}]
        assert driver.server_info_calls == 2
        assert len(driver.run_calls) == 1
    finally:
        session.close()


def test_sync_permanent_probe_failure_fails_closed_for_guarded_literals() -> None:
    driver = _RaisingSyncDriver("Memgraph/2.20.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        for call in (1, 2):
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(Query().return_(v=Duration(months=1)))
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(exc_info.value)
            assert driver.server_info_calls == call
            assert driver.run_calls == []
        assert session.execute(Query().return_(v=1)).all() == [{"v": "ok"}]
        assert driver.server_info_calls == 2
        assert len(driver.run_calls) == 1
    finally:
        session.close()


@pytest.mark.asyncio
async def test_async_probe_failure_is_not_latched_and_retries_next_guarded_query() -> None:
    driver = _TransientAsyncDriver("Memgraph/2.20.0")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        with pytest.raises(VoyagerError) as first:
            await session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert first.value.code == "UNSUPPORTED_FEATURE"
        assert "product is unknown" in str(first.value)
        assert "pass engine= explicitly" in str(first.value)
        assert driver.server_info_calls == 1
        assert driver.run_calls == []

        with pytest.raises(VoyagerError) as second:
            await session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert second.value.code == "UNSUPPORTED_FEATURE"
        assert "zoned time" in str(second.value)
        assert driver.server_info_calls == 2
        assert driver.run_calls == []

        assert (await session.execute(Query().return_(v=1))).all() == [{"v": "ok"}]
        assert driver.server_info_calls == 2
        assert len(driver.run_calls) == 1
    finally:
        await session.close()


@pytest.mark.asyncio
async def test_async_permanent_probe_failure_fails_closed_for_guarded_literals() -> None:
    driver = _RaisingAsyncDriver("Memgraph/2.20.0")
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    try:
        for call in (1, 2):
            with pytest.raises(VoyagerError) as exc_info:
                await session.execute(Query().return_(v=Duration(months=1)))
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(exc_info.value)
            assert driver.server_info_calls == call
            assert driver.run_calls == []
        assert (await session.execute(Query().return_(v=1))).all() == [{"v": "ok"}]
        assert driver.server_info_calls == 2
        assert len(driver.run_calls) == 1
    finally:
        await session.close()


def test_remember_server_info_from_reads_property_value() -> None:
    driver = _SyncDriver("Neo4j/5.26.33")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        source = SimpleNamespace(server_info=ServerInfo(product="Memgraph"))
        session._remember_server_info_from(source)
        assert session._server_product == "Memgraph"
        assert session._server_product_probed is True
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert driver.server_info_calls == 0
        assert driver.run_calls == []
    finally:
        session.close()


def test_deep_coalesce_and_binary_nesting_stay_guarded_at_depth_300() -> None:
    for optimize in (True, False):
        for value, kind in (
            (datetime.time(12, 30, tzinfo=datetime.UTC), "zoned time"),
            (Duration(months=1), "duration literal"),
        ):
            expr = lit(value)
            for _ in range(300):
                expr = fn.coalesce(expr, 0)
            with pytest.raises(VoyagerError) as coalesce_error:
                Query().return_(v=expr).compile("cypher", engine="memgraph", optimize=optimize)
            assert coalesce_error.value.code == "UNSUPPORTED_FEATURE"
            assert kind in str(coalesce_error.value)

            expr = lit(value)
            for _ in range(300):
                expr = expr + 1
            with pytest.raises(VoyagerError) as binary_error:
                Query().return_(v=expr).compile("cypher", engine="memgraph", optimize=optimize)
            assert binary_error.value.code == "UNSUPPORTED_FEATURE"
            assert kind in str(binary_error.value)


class _FakeNativeStream:
    def __init__(self, rows: list[dict[str, object]]) -> None:
        self.columns = ("v",)
        self._rows = rows
        self.is_consumed = False

    def to_dicts(self) -> list[dict[str, object]]:
        self.is_consumed = True
        return list(self._rows)


class _FakeNativeResult:
    def __init__(self, rows: list[dict[str, object]]) -> None:
        self.stream = _FakeNativeStream(rows)
        self.columns = ("v",)
        self.summary = None
        self.has_notifications = False
        self.last_bookmark = None


class _FakeNativeTransaction:
    def __init__(self) -> None:
        self.state = "ACTIVE"
        self.is_active = True
        self.execute_calls: list[tuple[str, dict[str, object]]] = []
        self.stream_calls: list[tuple[str, dict[str, object], int]] = []

    def execute_sync(
        self, statement: str, parameters: dict[str, object] | None = None, **kwargs: object
    ) -> _FakeNativeResult:
        self.execute_calls.append((statement, dict(parameters or {})))
        return _FakeNativeResult([{"v": "ok"}])

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **kwargs: object
    ) -> _FakeNativeResult:
        return self.execute_sync(statement, parameters, **kwargs)

    def stream_sync(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 4000,
        **kwargs: object,
    ) -> _FakeNativeStream:
        self.stream_calls.append((statement, dict(parameters or {}), fetch_size))
        return _FakeNativeStream([{"v": "ok"}])

    async def stream(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 4000,
        **kwargs: object,
    ) -> _FakeNativeStream:
        return self.stream_sync(statement, parameters, fetch_size, **kwargs)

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


class _FakeNativeClient:
    def __init__(self, *, info_mode: str = "missing", product: str = "Neo4j") -> None:
        self.info_mode = info_mode
        self.product = product
        self.info_calls = 0
        self.execute_calls: list[tuple[str, dict[str, object]]] = []
        self.stream_calls: list[tuple[str, dict[str, object], int]] = []
        self.transactions: list[_FakeNativeTransaction] = []

    def _server_info(self) -> ServerInfo:
        self.info_calls += 1
        return ServerInfo(product=self.product)

    def _raising_server_info(self) -> ServerInfo:
        self.info_calls += 1
        raise RuntimeError("server metadata probe failed")

    async def _async_server_info(self) -> ServerInfo:
        return self._server_info()

    async def _raising_async_server_info(self) -> ServerInfo:
        self.info_calls += 1
        raise RuntimeError("server metadata probe failed")

    def __getattr__(self, name: str) -> object:
        if name == "server_info_sync":
            if self.info_mode == "missing":
                raise AttributeError(name)
            if self.info_mode == "raising":
                return self._raising_server_info
            return self._server_info
        if name == "server_info":
            if self.info_mode == "missing":
                raise AttributeError(name)
            if self.info_mode == "raising":
                return self._raising_async_server_info
            return self._async_server_info
        raise AttributeError(name)

    def execute_sync(
        self, statement: str, parameters: dict[str, object] | None = None, **kwargs: object
    ) -> _FakeNativeResult:
        self.execute_calls.append((statement, dict(parameters or {})))
        return _FakeNativeResult([{"v": "ok"}])

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **kwargs: object
    ) -> _FakeNativeResult:
        return self.execute_sync(statement, parameters, **kwargs)

    def stream_sync(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 4000,
        **kwargs: object,
    ) -> _FakeNativeStream:
        self.stream_calls.append((statement, dict(parameters or {}), fetch_size))
        return _FakeNativeStream([{"v": "ok"}])

    async def stream(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 4000,
        **kwargs: object,
    ) -> _FakeNativeStream:
        return self.stream_sync(statement, parameters, fetch_size, **kwargs)

    def begin_transaction_sync(self, **kwargs: object) -> _FakeNativeTransaction:
        tx = _FakeNativeTransaction()
        self.transactions.append(tx)
        return tx

    async def begin_transaction(self, **kwargs: object) -> _FakeNativeTransaction:
        return self.begin_transaction_sync(**kwargs)

    def close(self) -> None:
        return None

    async def close_async(self) -> None:
        return None


@pytest.mark.parametrize("info_mode", ["missing", "raising"])
def test_sync_native_client_unknown_probe_never_falls_back_to_mock_bridge(
    info_mode: str,
) -> None:
    client = _FakeNativeClient(info_mode=info_mode)
    session = Session(bridge=client, dialect="cypher", backend="native")
    try:
        for value in (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            Duration(months=1),
        ):
            query = Query().return_(v=value)
            with pytest.raises(VoyagerError) as execute_info:
                session.execute(query)
            assert execute_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(execute_info.value)
            assert "Mock" not in str(execute_info.value)
            with pytest.raises(VoyagerError) as stream_info:
                session.stream(query)
            assert stream_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(stream_info.value)
            assert "Mock" not in str(stream_info.value)
        with session.transaction() as tx:
            with pytest.raises(VoyagerError) as tx_execute:
                tx.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
            assert tx_execute.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(tx_execute.value)
            with pytest.raises(VoyagerError) as tx_stream:
                tx.stream(Query().return_(v=Duration(months=1)))
            assert tx_stream.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(tx_stream.value)
        assert session._server_product is None
        assert session._server_product_probed is False
        if info_mode == "raising":
            calls_before = client.info_calls
            with pytest.raises(VoyagerError) as retry:
                session.execute(Query().return_(v=Duration(months=1)))
            assert retry.value.code == "UNSUPPORTED_FEATURE"
            assert client.info_calls == calls_before + 1
        assert session.execute(Query().return_(v=1)).all() == [{"v": "ok"}]
        assert len(client.execute_calls) == 1
        assert all(not tx.execute_calls and not tx.stream_calls for tx in client.transactions)
    finally:
        session.close()


@pytest.mark.parametrize("info_mode", ["missing", "raising"])
@pytest.mark.asyncio
async def test_async_native_client_unknown_probe_never_falls_back_to_mock_bridge(
    info_mode: str,
) -> None:
    client = _FakeNativeClient(info_mode=info_mode)
    session = AsyncSession(bridge=client, dialect="cypher", backend="native")
    try:
        for value in (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            Duration(months=1),
        ):
            with pytest.raises(VoyagerError) as execute_info:
                await session.execute(Query().return_(v=value))
            assert execute_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(execute_info.value)
            assert "Mock" not in str(execute_info.value)
            with pytest.raises(VoyagerError) as stream_info:
                await session.stream(Query().return_(v=value))
            assert stream_info.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(stream_info.value)
        tx = AsyncTransaction(session)
        await tx.begin()
        try:
            with pytest.raises(VoyagerError) as tx_execute:
                await tx.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
            assert tx_execute.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(tx_execute.value)
            with pytest.raises(VoyagerError) as tx_stream:
                await tx.stream(Query().return_(v=Duration(months=1)))
            assert tx_stream.value.code == "UNSUPPORTED_FEATURE"
            assert "product is unknown" in str(tx_stream.value)
        finally:
            await tx.rollback()
        assert session._server_product is None
        assert session._server_product_probed is False
        if info_mode == "raising":
            calls_before = client.info_calls
            with pytest.raises(VoyagerError) as retry:
                await session.execute(Query().return_(v=Duration(months=1)))
            assert retry.value.code == "UNSUPPORTED_FEATURE"
            assert client.info_calls == calls_before + 1
        assert (await session.execute(Query().return_(v=1))).all() == [{"v": "ok"}]
        assert len(client.execute_calls) == 1
        assert all(not tx.execute_calls and not tx.stream_calls for tx in client.transactions)
    finally:
        await session.close()


@pytest.mark.parametrize("product", ["Neo4j", "Memgraph"])
def test_native_client_reported_product_still_drives_engine_guard(product: str) -> None:
    client = _FakeNativeClient(info_mode="ok", product=product)
    session = Session(bridge=client, dialect="cypher", backend="native")
    try:
        query = Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC))
        if product == "Memgraph":
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(query)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "zoned time" in str(exc_info.value)
        else:
            assert session.execute(query).all() == [{"v": "ok"}]
        assert len(client.execute_calls) == (0 if product == "Memgraph" else 1)
    finally:
        session.close()


def test_real_mock_bridge_session_keeps_mock_product_behaviour() -> None:
    session = Session(dialect="cypher")
    try:
        assert session.server_info().product == "Mock"
        session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert session._server_product == "Mock"
    finally:
        session.close()


def test_fallback_mock_with_native_client_never_uses_placeholder_as_product(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client = _FakeNativeClient(info_mode="missing")

    def _fake_create(*_args: object, **_kwargs: object) -> _FakeNativeClient:
        return client

    monkeypatch.setattr(Session, "_create_native_client", _fake_create)
    session = Session("bolt://127.0.0.1:7687", dialect="cypher", fallback="mock")
    try:
        assert session._bridge_is_placeholder is True
        assert session.server_info().product != "Mock"
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "product is unknown" in str(exc_info.value)
        assert client.execute_calls == []
    finally:
        session.close()


def test_fallback_mock_without_native_client_keeps_real_mock_product(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _fail_create(*_args: object, **_kwargs: object) -> _FakeNativeClient:
        raise RuntimeError("native backend unavailable")

    monkeypatch.setattr(Session, "_create_native_client", _fail_create)
    session = Session("bolt://127.0.0.1:7687", dialect="cypher", fallback="mock")
    try:
        assert session._bridge_is_placeholder is False
        assert session.server_info().product == "Mock"
        session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert session._server_product == "Mock"
    finally:
        session.close()


@pytest.mark.parametrize(
    ("agent", "refuses"),
    (
        ("Neo4j/5.26.33", False),
        ("Memgraph/2.20.0", True),
    ),
)
@pytest.mark.asyncio
async def test_direct_async_transaction_stream_is_engine_aware_on_bridge(
    agent: str, refuses: bool
) -> None:
    driver = _AsyncDriver(agent)
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(driver), dialect="cypher")
    tx = AsyncTransaction(session)
    await tx.begin()
    try:
        query = Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC))
        if refuses:
            with pytest.raises(VoyagerError) as exc_info:
                await tx.stream(query)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            assert "zoned time" in str(exc_info.value)
            assert driver.run_calls == []
        else:
            stream = await tx.stream(query)
            rows = [row async for row in stream.iter_rows()]
            await stream.close()
            assert rows == [{"v": "ok"}]
            assert len(driver.run_calls) == 1
            assert driver.server_info_calls == 1
    finally:
        await tx.rollback()
        await session.close()


def _path_mode_query(guarded: bool) -> Query:
    query = Query().match().node("p", ["Person"]).path_mode("simple")
    if guarded:
        return query.return_(v="p", t=datetime.time(12, 30, tzinfo=datetime.UTC))
    return query.return_(v="p")


def _assert_single_sync_warning(
    product: str, guarded: bool, operation: Callable[[], object]
) -> None:
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        if product == "Memgraph" and guarded:
            with pytest.raises(VoyagerError) as exc_info:
                operation()
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        else:
            operation()
    assert len(caught) == 1, [str(w.message) for w in caught]
    assert "path search modes" in str(caught[0].message)


async def _assert_single_async_warning(
    product: str, guarded: bool, operation: Callable[[], Awaitable[object]]
) -> None:
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        if product == "Memgraph" and guarded:
            with pytest.raises(VoyagerError) as exc_info:
                await operation()
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        else:
            await operation()
    assert len(caught) == 1, [str(w.message) for w in caught]
    assert "path search modes" in str(caught[0].message)


@pytest.mark.parametrize("product", ["Neo4j", "Memgraph"])
@pytest.mark.parametrize("guarded", [False, True])
def test_sync_session_and_transaction_warning_count_matches_single_compile(
    product: str, guarded: bool
) -> None:
    agent = "Neo4j/5.26.33" if product == "Neo4j" else "Memgraph/2.20.0"

    session = Session(bridge=Neo4jBoltBridge(_SyncDriver(agent)), dialect="cypher")
    try:
        for _ in range(2):
            _assert_single_sync_warning(
                product, guarded, lambda: session.execute(_path_mode_query(guarded))
            )
    finally:
        session.close()

    session = Session(bridge=Neo4jBoltBridge(_SyncDriver(agent)), dialect="cypher")
    try:
        for _ in range(2):

            def _stream_op() -> object:
                with session.stream(_path_mode_query(guarded)) as stream:
                    return list(stream.iter_rows())

            _assert_single_sync_warning(product, guarded, _stream_op)
    finally:
        session.close()

    session = Session(bridge=Neo4jBoltBridge(_SyncDriver(agent)), dialect="cypher")
    try:
        with session.transaction() as tx:
            for _ in range(2):
                _assert_single_sync_warning(
                    product, guarded, lambda: tx.execute(_path_mode_query(guarded))
                )
            for _ in range(2):

                def _tx_stream_op() -> object:
                    with tx.stream(_path_mode_query(guarded)) as stream:
                        return list(stream.iter_rows())

                _assert_single_sync_warning(product, guarded, _tx_stream_op)
    finally:
        session.close()


@pytest.mark.parametrize("product", ["Neo4j", "Memgraph"])
@pytest.mark.parametrize("guarded", [False, True])
@pytest.mark.asyncio
async def test_async_session_and_transaction_warning_count_matches_single_compile(
    product: str, guarded: bool
) -> None:
    agent = "Neo4j/5.26.33" if product == "Neo4j" else "Memgraph/2.20.0"

    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(_AsyncDriver(agent)), dialect="cypher")
    try:
        for _ in range(2):
            await _assert_single_async_warning(
                product,
                guarded,
                lambda: session.execute(_path_mode_query(guarded)),
            )
    finally:
        await session.close()

    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(_AsyncDriver(agent)), dialect="cypher")
    try:
        for _ in range(2):

            async def _stream_op() -> object:
                stream = await session.stream(_path_mode_query(guarded))
                try:
                    return [row async for row in stream.iter_rows()]
                finally:
                    await stream.close()

            await _assert_single_async_warning(product, guarded, _stream_op)
    finally:
        await session.close()

    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(_AsyncDriver(agent)), dialect="cypher")
    try:
        tx = AsyncTransaction(session)
        await tx.begin()
        try:
            for _ in range(2):
                await _assert_single_async_warning(
                    product,
                    guarded,
                    lambda: tx.execute(_path_mode_query(guarded)),
                )
            for _ in range(2):

                async def _tx_stream_op() -> object:
                    stream = await tx.stream(_path_mode_query(guarded))
                    try:
                        return [row async for row in stream.iter_rows()]
                    finally:
                        await stream.close()

                await _assert_single_async_warning(product, guarded, _tx_stream_op)
        finally:
            await tx.rollback()
    finally:
        await session.close()
