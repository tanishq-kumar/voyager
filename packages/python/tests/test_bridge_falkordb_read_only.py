"""Unit tests for FalkorDB-over-Bolt read-only enforcement in the Bolt bridges."""

from __future__ import annotations

import asyncio
import time
from types import SimpleNamespace

import pytest
from voyager_ogm import (
    AsyncSession,
    ReadOnlyViolation,
    Session,
    VoyagerError,
)
from voyager_ogm.bridge import AsyncNeo4jBoltTransaction, Neo4jBoltTransaction
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    Neo4jBoltBridge,
)
from voyager_ogm.errors import VoyagerDriverWarning

_COMPAT_AGENT = "Neo4j/5.13.0"
_CONNECTION_ID = "b6f1f089-fc05-472f-a5c5-dccf08c26c8e"
_MUTATIONS = (
    "CREATE (n:ZzBridgeRo)",
    "MERGE (n:ZzBridgeRo)",
    "MATCH (n:ZzBridgeRo) SET n.x = 1",
    "MATCH (n:ZzBridgeRo) DELETE n",
)


def _server_info(agent: str) -> SimpleNamespace:
    metadata: dict[str, str] = {"server": agent}
    if agent == _COMPAT_AGENT:
        metadata["connection_id"] = _CONNECTION_ID
    return SimpleNamespace(agent=agent, protocol_version=(5, 4), _metadata=metadata)


class _SyncTransaction:
    def __init__(self, driver: _SyncDriver) -> None:
        self._driver = driver
        self.run_calls: list[tuple[object, object]] = []
        self.committed = False
        self.rolled_back = False

    def run(self, statement: object, parameters: object) -> list[dict[str, object]]:
        self.run_calls.append((statement, parameters))
        return [{"x": 1}]

    def __enter__(self) -> _SyncTransaction:
        return self

    def __exit__(self, *_args: object) -> bool:
        return False

    def commit(self) -> None:
        self.committed = True

    def rollback(self) -> None:
        self.rolled_back = True

    def closed(self) -> bool:
        return False


class _SyncSession:
    def __init__(self, driver: _SyncDriver) -> None:
        self._driver = driver

    def __enter__(self) -> _SyncSession:
        return self

    def __exit__(self, *_args: object) -> bool:
        return False

    def close(self) -> None:
        return None

    def run(self, statement: object, parameters: object) -> list[dict[str, object]]:
        self._driver.run_calls.append((statement, parameters))
        return [{"x": 1}]

    def begin_transaction(self, **_kwargs: object) -> _SyncTransaction:
        self._driver.begin_calls += 1
        return self._driver.tx


class _SyncDriver:
    def __init__(self, agent: str = _COMPAT_AGENT, *, info_none: bool = False) -> None:
        self.agent = agent
        self.info_none = info_none
        self.run_calls: list[tuple[object, object]] = []
        self.session_kwargs: list[dict[str, object]] = []
        self.session_count = 0
        self.begin_calls = 0
        self.tx = _SyncTransaction(self)

    def get_server_info(self) -> SimpleNamespace | None:
        if self.info_none:
            return None
        return _server_info(self.agent)

    def session(self, **kwargs: object) -> _SyncSession:
        self.session_kwargs.append(dict(kwargs))
        self.session_count += 1
        return _SyncSession(self)

    def close(self) -> None:
        return None


class _NoInfoSyncDriver(_SyncDriver):
    def __getattribute__(self, name: str) -> object:
        if name == "get_server_info":
            raise AttributeError(name)
        return super().__getattribute__(name)


class _AsyncResult:
    def __init__(self, rows: list[dict[str, object]], *, delay: float = 0.0) -> None:
        self._rows = rows
        self._delay = delay

    async def data(self) -> list[dict[str, object]]:
        if self._delay:
            await asyncio.sleep(self._delay)
        return self._rows


class _AsyncTransaction:
    def __init__(self, driver: _AsyncDriver) -> None:
        self._driver = driver
        self.run_calls: list[tuple[object, object]] = []
        self.committed = False
        self.rolled_back = False

    async def run(self, statement: object, parameters: object) -> _AsyncResult:
        self.run_calls.append((statement, parameters))
        return _AsyncResult([{"x": 1}])

    async def __aenter__(self) -> _AsyncTransaction:
        return self

    async def __aexit__(self, *_args: object) -> bool:
        return False

    async def commit(self) -> None:
        self.committed = True

    async def rollback(self) -> None:
        self.rolled_back = True

    def closed(self) -> bool:
        return False


class _AsyncSessionContext:
    def __init__(self, driver: _AsyncDriver) -> None:
        self._driver = driver
        self.cancel_calls = 0
        self.close_calls = 0

    async def __aenter__(self) -> _AsyncSessionContext:
        return self

    async def __aexit__(self, *_args: object) -> bool:
        return False

    def cancel(self) -> None:
        self.cancel_calls += 1

    async def close(self) -> None:
        self.close_calls += 1

    async def run(self, statement: object, parameters: object) -> _AsyncResult:
        self._driver.run_calls.append((statement, parameters))
        if self._driver.run_error is not None:
            raise self._driver.run_error
        if self._driver.run_delay:
            await asyncio.sleep(self._driver.run_delay)
        return _AsyncResult([{"x": 1}], delay=self._driver.result_delay)

    async def begin_transaction(self, **_kwargs: object) -> _AsyncTransaction:
        self._driver.begin_calls += 1
        return self._driver.tx


class _AsyncDriver:
    def __init__(
        self,
        agent: str = _COMPAT_AGENT,
        *,
        info_none: bool = False,
        run_delay: float = 0.0,
        result_delay: float = 0.0,
        run_error: BaseException | None = None,
    ) -> None:
        self.agent = agent
        self.info_none = info_none
        self.run_delay = run_delay
        self.result_delay = result_delay
        self.run_error = run_error
        self.run_calls: list[tuple[object, object]] = []
        self.session_kwargs: list[dict[str, object]] = []
        self.sessions: list[_AsyncSessionContext] = []
        self.session_count = 0
        self.begin_calls = 0
        self.tx = _AsyncTransaction(self)

    async def get_server_info(self) -> SimpleNamespace | None:
        if self.info_none:
            return None
        return _server_info(self.agent)

    def session(self, **kwargs: object) -> _AsyncSessionContext:
        self.session_kwargs.append(dict(kwargs))
        self.session_count += 1
        session = _AsyncSessionContext(self)
        self.sessions.append(session)
        return session

    async def close(self) -> None:
        return None


class _NoInfoAsyncDriver(_AsyncDriver):
    def __getattribute__(self, name: str) -> object:
        if name == "get_server_info":
            raise AttributeError(name)
        return super().__getattribute__(name)


class _PoolConnection:
    def __init__(self, agent: str = _COMPAT_AGENT) -> None:
        self.server_info: SimpleNamespace | None = _server_info(agent)
        self.kill_calls = 0
        self.close_calls = 0
        self.closed = False

    def kill(self) -> None:
        self.kill_calls += 1
        self.closed = True

    def close(self) -> None:
        self.close_calls += 1
        self.closed = True


class _PoolSyncDriver(_SyncDriver):
    def __init__(self, agent: str = _COMPAT_AGENT) -> None:
        super().__init__(agent)
        self.connection = _PoolConnection(agent)
        self._pool = SimpleNamespace(connections={"bolt://localhost:7687": [self.connection]})
        self.close_calls = 0

    def close(self) -> None:
        self.close_calls += 1
        if not self.connection.closed:
            self.connection.close()


class _PoolAsyncDriver(_AsyncDriver):
    def __init__(self, agent: str = _COMPAT_AGENT) -> None:
        super().__init__(agent)
        self.connection = _PoolConnection(agent)
        self._pool = SimpleNamespace(connections={"bolt://localhost:7687": [self.connection]})
        self.close_calls = 0

    async def close(self) -> None:
        self.close_calls += 1
        if not self.connection.closed:
            self.connection.close()


def test_falkordb_bolt_bridge_read_only_rejects_mutations_without_sending() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, read_only=True)
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            bridge.stream(statement)
    assert driver.run_calls == []
    assert driver.session_count == 0

    session = Session(bridge=bridge, dialect="falkordb", read_only=True)
    with pytest.raises(VoyagerError) as tx_exc:
        with session.transaction() as tx:
            tx.execute("CREATE (n:ZzBridgeRo)")
    assert tx_exc.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(tx_exc.value)
    assert "ROLLBACK" in str(tx_exc.value)
    assert driver.tx.run_calls == []

    with pytest.raises(VoyagerError) as begin_exc:
        bridge.begin_transaction()
    assert begin_exc.value.code == "UNSUPPORTED_FEATURE"
    assert "ROLLBACK" in str(begin_exc.value)
    assert driver.tx.run_calls == []

    assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


def test_falkordb_bolt_bridge_read_only_refuses_keyword_identifiers() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, read_only=True)
    for statement in (
        "MATCH (n:ZzBridgeRo) RETURN n.create AS c",
        "MATCH (n:ZzBridgeRo) RETURN n.set AS s",
    ):
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
    assert driver.run_calls == []
    for statement in (
        "MATCH (n:ZzBridgeRo) RETURN n.`create` AS c",
        "MATCH (n:ZzBridgeRo:`Set`) RETURN n",
        "MATCH (n:ZzBridgeRo:`Delete`) RETURN n",
    ):
        assert bridge.execute(statement) == [{"x": 1}]
    assert len(driver.run_calls) == 3


def test_neo4j_bolt_bridge_read_only_keeps_server_side_mode() -> None:
    driver = _SyncDriver(agent="Neo4j/5.26.33")
    bridge = Neo4jBoltBridge(driver, read_only=True)
    assert bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert len(driver.run_calls) == 1


def test_memgraph_bolt_bridge_read_only_keeps_server_side_mode() -> None:
    driver = _SyncDriver(agent="Neo4j/v5.11.0 compatible graph database server - Memgraph")
    bridge = Neo4jBoltBridge(driver, engine="memgraph", read_only=True)
    assert bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert len(driver.tx.run_calls) == 1


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_read_only_rejects_mutations_without_sending() -> None:
    driver = _AsyncDriver()
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            await bridge.stream(statement)
    assert driver.run_calls == []
    assert driver.session_count == 0

    session = AsyncSession(bridge=bridge, dialect="falkordb", read_only=True)
    with pytest.raises(VoyagerError) as tx_exc:
        async with session.transaction() as tx:
            await tx.execute("CREATE (n:ZzBridgeRo)")
    assert tx_exc.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(tx_exc.value)
    assert "ROLLBACK" in str(tx_exc.value)
    assert driver.tx.run_calls == []

    with pytest.raises(VoyagerError) as begin_exc:
        await bridge.begin_transaction()
    assert begin_exc.value.code == "UNSUPPORTED_FEATURE"
    assert "ROLLBACK" in str(begin_exc.value)
    assert driver.tx.run_calls == []

    assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


@pytest.mark.asyncio
async def test_async_neo4j_bolt_bridge_read_only_keeps_server_side_mode() -> None:
    driver = _AsyncDriver(agent="Neo4j/5.26.33")
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    assert await bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert len(driver.run_calls) == 1


def test_direct_bolt_transaction_read_only_rejects_mutations() -> None:
    driver = _SyncDriver(agent="Neo4j/5.26.33")
    transaction = Neo4jBoltTransaction(driver, read_only=True)
    try:
        for statement in _MUTATIONS:
            with pytest.raises(ReadOnlyViolation) as exc_info:
                transaction.execute(statement)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
            with pytest.raises(ReadOnlyViolation):
                transaction.stream(statement)
            with pytest.raises(ReadOnlyViolation):
                transaction.execute_bulk(statement, [{"batch": [{"x": 1}]}])
        assert driver.tx.run_calls == []
        assert transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
        transaction.commit()
    finally:
        if transaction.is_active:
            transaction.rollback()


@pytest.mark.asyncio
async def test_async_direct_bolt_transaction_read_only_rejects_mutations() -> None:
    driver = _AsyncDriver(agent="Neo4j/5.26.33")
    session = _AsyncSessionContext(driver)
    transaction = AsyncNeo4jBoltTransaction(session, driver.tx, read_only=True, driver=driver)
    try:
        for statement in _MUTATIONS:
            with pytest.raises(ReadOnlyViolation) as exc_info:
                await transaction.execute(statement)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
            with pytest.raises(ReadOnlyViolation):
                await transaction.stream(statement)
            with pytest.raises(ReadOnlyViolation):
                await transaction.execute_bulk(statement, [{"batch": [{"x": 1}]}])
        assert driver.tx.run_calls == []
        assert await transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
        await transaction.commit()
    finally:
        if transaction.is_active:
            await transaction.rollback()


def test_read_only_bolt_bridge_caches_server_info_policy() -> None:
    class CountingDriver(_SyncDriver):
        def __init__(self) -> None:
            super().__init__()
            self.info_calls = 0

        def get_server_info(self) -> SimpleNamespace:
            self.info_calls += 1
            return _server_info(self.agent)

    driver = CountingDriver()
    bridge = Neo4jBoltBridge(driver, read_only=True)
    for _ in range(3):
        assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert driver.info_calls == 1
    assert bridge.server_info().product == "FalkorDB"
    assert driver.info_calls == 2


@pytest.mark.asyncio
async def test_async_direct_transaction_refuses_falkordb_server_product() -> None:
    driver = _AsyncDriver()
    session = _AsyncSessionContext(driver)
    with pytest.raises(VoyagerError) as exc_info:
        AsyncNeo4jBoltTransaction(session, driver.tx, read_only=True, server_product="FalkorDB")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(exc_info.value)
    assert "ROLLBACK" in str(exc_info.value)
    assert driver.tx.run_calls == []


def test_read_only_bolt_bridge_without_product_info_rejects_mutations_and_allows_reads() -> None:
    for driver in (_NoInfoSyncDriver(), _SyncDriver(info_none=True), _SyncDriver(agent="")):
        bridge = Neo4jBoltBridge(driver, read_only=True)
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute("CREATE (n:ZzBridgeRo)")
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
        assert driver.run_calls == []
        assert driver.session_count == 0
        assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
        assert len(driver.run_calls) == 1


@pytest.mark.asyncio
async def test_async_read_only_bolt_bridge_without_product_info_rejects_mutations_and_allows_reads() -> (
    None
):
    for driver in (_NoInfoAsyncDriver(), _AsyncDriver(info_none=True), _AsyncDriver(agent="")):
        bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await bridge.execute("CREATE (n:ZzBridgeRo)")
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
        assert driver.run_calls == []
        assert driver.session_count == 0
        assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
        assert len(driver.run_calls) == 1


@pytest.mark.parametrize(
    "agent",
    [
        "Neo4j/v5.11.0 compatible graph database server - Memgraph",
        "Memgraph/2.20.0",
    ],
)
def test_memgraph_over_bolt_bridge_read_only_uses_explicit_transaction(agent: str) -> None:
    driver = _SyncDriver(agent=agent)
    bridge = Neo4jBoltBridge(driver, read_only=True)
    assert bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert driver.run_calls == []
    assert len(driver.tx.run_calls) == 1


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "agent",
    [
        "Neo4j/v5.11.0 compatible graph database server - Memgraph",
        "Memgraph/2.20.0",
    ],
)
async def test_async_memgraph_over_bolt_bridge_read_only_uses_explicit_transaction(
    agent: str,
) -> None:
    driver = _AsyncDriver(agent=agent)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    assert await bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert driver.run_calls == []
    assert len(driver.tx.run_calls) == 1


@pytest.mark.parametrize("agent", ["SomeDB/1.0", "SomeDB"])
def test_unknown_product_bolt_bridge_read_only_rejects_mutations(agent: str) -> None:
    driver = _SyncDriver(agent=agent)
    bridge = Neo4jBoltBridge(driver, read_only=True)
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            bridge.stream(statement)
    assert driver.run_calls == []
    assert driver.session_count == 0
    assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("agent", ["SomeDB/1.0", "SomeDB"])
async def test_async_unknown_product_bolt_bridge_read_only_rejects_mutations(agent: str) -> None:
    driver = _AsyncDriver(agent=agent)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            await bridge.stream(statement)
    assert driver.run_calls == []
    assert driver.session_count == 0
    assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


@pytest.mark.parametrize(
    "agent",
    [
        "Neo4j/5.26.33",
        "Memgraph/2.20.0",
        "Neo4j/v5.11.0 compatible graph database server - Memgraph",
    ],
)
def test_direct_sync_transaction_read_only_always_rejects_mutations(agent: str) -> None:
    driver = _SyncDriver(agent=agent)
    transaction = Neo4jBoltTransaction(driver, read_only=True)
    try:
        for statement in _MUTATIONS:
            with pytest.raises(ReadOnlyViolation) as exc_info:
                transaction.execute(statement)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
            with pytest.raises(ReadOnlyViolation):
                transaction.stream(statement)
            with pytest.raises(ReadOnlyViolation):
                transaction.execute_bulk(statement, [{"batch": [{"x": 1}]}])
        assert driver.tx.run_calls == []
        assert transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
        transaction.commit()
    finally:
        if transaction.is_active:
            transaction.rollback()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "agent",
    [
        "Neo4j/5.26.33",
        "Memgraph/2.20.0",
        "Neo4j/v5.11.0 compatible graph database server - Memgraph",
    ],
)
async def test_async_direct_transaction_read_only_always_rejects_mutations(
    agent: str,
) -> None:
    driver = _AsyncDriver(agent=agent)
    session = _AsyncSessionContext(driver)
    transaction = AsyncNeo4jBoltTransaction(session, driver.tx, read_only=True, driver=driver)
    try:
        for statement in _MUTATIONS:
            with pytest.raises(ReadOnlyViolation) as exc_info:
                await transaction.execute(statement)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
            with pytest.raises(ReadOnlyViolation):
                await transaction.stream(statement)
            with pytest.raises(ReadOnlyViolation):
                await transaction.execute_bulk(statement, [{"batch": [{"x": 1}]}])
        assert driver.tx.run_calls == []
        assert await transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
        await transaction.commit()
    finally:
        if transaction.is_active:
            await transaction.rollback()


@pytest.mark.parametrize("agent", ["SomeDB/1.0", "SomeDB"])
def test_direct_sync_transaction_unknown_product_rejects_mutations(agent: str) -> None:
    driver = _SyncDriver(agent=agent)
    transaction = Neo4jBoltTransaction(driver, read_only=True)
    try:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            transaction.execute("CREATE (n:ZzBridgeRo)")
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
        assert driver.tx.run_calls == []
    finally:
        if transaction.is_active:
            transaction.rollback()


@pytest.mark.asyncio
@pytest.mark.parametrize("agent", ["SomeDB/1.0", "SomeDB"])
async def test_async_direct_transaction_unknown_product_rejects_mutations(agent: str) -> None:
    driver = _AsyncDriver(agent=agent)
    session = _AsyncSessionContext(driver)
    transaction = AsyncNeo4jBoltTransaction(session, driver.tx, read_only=True, driver=driver)
    try:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await transaction.execute("CREATE (n:ZzBridgeRo)")
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
        assert driver.tx.run_calls == []
    finally:
        if transaction.is_active:
            await transaction.rollback()


@pytest.mark.parametrize("agent", ["Neo4j/5.26.33", "Memgraph/2.20.0"])
def test_voyager_opened_read_only_sessions_keep_server_side_mode(agent: str) -> None:
    driver = _SyncDriver(agent=agent)
    bridge = Neo4jBoltBridge(driver, read_only=True)
    assert bridge.execute("RETURN 1 AS create, 2 AS set") == [{"x": 1}]
    write = bridge.stream("CREATE (n:ZzBridgeRo)")
    write.close()
    transaction = bridge.begin_transaction()
    try:
        assert transaction.execute("RETURN 1 AS create, 2 AS set") == [{"x": 1}]
        assert transaction.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
        transaction.commit()
    finally:
        if transaction.is_active:
            transaction.rollback()


@pytest.mark.asyncio
@pytest.mark.parametrize("agent", ["Neo4j/5.26.33", "Memgraph/2.20.0"])
async def test_async_voyager_opened_read_only_sessions_keep_server_side_mode(agent: str) -> None:
    driver = _AsyncDriver(agent=agent)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    assert await bridge.execute("RETURN 1 AS create, 2 AS set") == [{"x": 1}]
    write = await bridge.stream("CREATE (n:ZzBridgeRo)")
    await write.close()
    transaction = await bridge.begin_transaction()
    try:
        assert await transaction.execute("RETURN 1 AS create, 2 AS set") == [{"x": 1}]
        assert await transaction.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
        await transaction.commit()
    finally:
        if transaction.is_active:
            await transaction.rollback()


def test_direct_sync_transaction_refuses_falkordb_over_bolt() -> None:
    driver = _SyncDriver()
    with pytest.raises(VoyagerError) as exc_info:
        Neo4jBoltTransaction(driver, read_only=True)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(exc_info.value)
    assert "ROLLBACK" in str(exc_info.value)
    assert driver.session_count == 0
    assert driver.tx.run_calls == []


@pytest.mark.asyncio
async def test_async_direct_transaction_refuses_falkordb_over_bolt_driver() -> None:
    driver = _AsyncDriver()
    session = _AsyncSessionContext(driver)
    transaction = AsyncNeo4jBoltTransaction(session, driver.tx, read_only=True, driver=driver)
    with pytest.raises(VoyagerError) as exc_info:
        await transaction.execute("MATCH (n) RETURN n")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(exc_info.value)
    assert "ROLLBACK" in str(exc_info.value)
    assert driver.tx.run_calls == []


@pytest.mark.parametrize("agent", [_COMPAT_AGENT, "FalkorDB/4.14.0"])
def test_falkordb_bolt_bridge_close_kills_pool_without_goodbye(agent: str) -> None:
    driver = _PoolSyncDriver(agent)
    bridge = Neo4jBoltBridge(driver)
    bridge.close()
    assert driver.connection.kill_calls == 1
    assert driver.connection.close_calls == 0
    assert driver.close_calls == 1


def test_falkordb_bolt_bridge_close_uses_cached_server_info() -> None:
    driver = _PoolSyncDriver()
    driver.connection.server_info = None
    bridge = Neo4jBoltBridge(driver, read_only=True)
    assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    bridge.close()
    assert driver.connection.kill_calls == 1
    assert driver.connection.close_calls == 0
    assert driver.close_calls == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("agent", [_COMPAT_AGENT, "FalkorDB/4.14.0"])
async def test_async_falkordb_bolt_bridge_close_kills_pool_without_goodbye(agent: str) -> None:
    driver = _PoolAsyncDriver(agent)
    bridge = AsyncNeo4jBoltBridge(driver)
    await bridge.close()
    assert driver.connection.kill_calls == 1
    assert driver.connection.close_calls == 0
    assert driver.close_calls == 1


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_close_uses_cached_server_info() -> None:
    driver = _PoolAsyncDriver()
    driver.connection.server_info = None
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    await bridge.close()
    assert driver.connection.kill_calls == 1
    assert driver.connection.close_calls == 0
    assert driver.close_calls == 1


@pytest.mark.parametrize("agent", ["Neo4j/5.26.33", "Memgraph/2.20.0"])
def test_non_falkordb_bolt_bridge_close_keeps_vendor_close(agent: str) -> None:
    driver = _PoolSyncDriver(agent)
    bridge = Neo4jBoltBridge(driver)
    bridge.close()
    assert driver.connection.kill_calls == 0
    assert driver.connection.close_calls == 1
    assert driver.close_calls == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("agent", ["Neo4j/5.26.33", "Memgraph/2.20.0"])
async def test_async_non_falkordb_bolt_bridge_close_keeps_vendor_close(agent: str) -> None:
    driver = _PoolAsyncDriver(agent)
    bridge = AsyncNeo4jBoltBridge(driver)
    await bridge.close()
    assert driver.connection.kill_calls == 0
    assert driver.connection.close_calls == 1
    assert driver.close_calls == 1


def test_falkordb_bolt_bridge_drops_run_extras() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, database="ignored", read_only=True)
    with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED"):
        assert bridge.execute(
            "MATCH (n) RETURN n",
            database="other",
            timeout=30.0,
            tx_metadata={"k": 1},
            bookmarks=["bm"],
        ) == [{"x": 1}]
    assert driver.session_kwargs[-1] == {}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"

    with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED"):
        stream = bridge.stream(
            "MATCH (n) RETURN n",
            database="other",
            timeout=30.0,
            tx_metadata={"k": 1},
            bookmarks=["bm"],
        )
    stream.close()
    assert set(driver.session_kwargs[-1]) <= {"fetch_size"}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"

    writable = _SyncDriver()
    writable_bridge = Neo4jBoltBridge(writable, database="ignored")
    result = writable_bridge.execute_bulk("CREATE (n:ZzBridgeRo)", [{"batch": [{}]}])
    assert result.total_batches == 1
    assert writable.session_kwargs[-1] == {}


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_drops_run_extras() -> None:
    driver = _AsyncDriver()
    bridge = AsyncNeo4jBoltBridge(driver, database="ignored", read_only=True)
    assert await bridge.execute(
        "MATCH (n) RETURN n",
        database="other",
        timeout=30.0,
        tx_metadata={"k": 1},
        bookmarks=["bm"],
    ) == [{"x": 1}]
    assert driver.session_kwargs[-1] == {}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"

    stream = await bridge.stream(
        "MATCH (n) RETURN n",
        database="other",
        timeout=30.0,
        tx_metadata={"k": 1},
        bookmarks=["bm"],
    )
    await stream.close()
    assert set(driver.session_kwargs[-1]) <= {"fetch_size"}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"

    writable = _AsyncDriver()
    writable_bridge = AsyncNeo4jBoltBridge(writable, database="ignored")
    result = await writable_bridge.execute_bulk("CREATE (n:ZzBridgeRo)", [{"batch": [{}]}])
    assert result.total_batches == 1
    assert writable.session_kwargs[-1] == {}


def test_neo4j_bolt_bridge_keeps_run_extras() -> None:
    driver = _SyncDriver(agent="Neo4j/5.26.33")
    bridge = Neo4jBoltBridge(driver, database="analytics")
    assert bridge.execute(
        "RETURN 1 AS x",
        timeout=30.0,
        tx_metadata={"k": 1},
        bookmarks=["bm"],
    ) == [{"x": 1}]
    kwargs = driver.session_kwargs[-1]
    assert kwargs["database"] == "analytics"
    assert "bookmarks" in kwargs
    assert not isinstance(driver.run_calls[-1][0], str)


def test_falkordb_bolt_bridge_memgraph_engine_never_begins_transaction() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, engine="memgraph", read_only=True)
    assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    stream = bridge.stream("MATCH (n) RETURN n")
    stream.close()
    assert driver.begin_calls == 0
    assert driver.tx.run_calls == []
    assert [call[0] for call in driver.run_calls] == ["MATCH (n) RETURN n"] * 2
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            bridge.stream(statement)
    assert driver.begin_calls == 0
    assert driver.tx.run_calls == []


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_memgraph_engine_never_begins_transaction() -> None:
    driver = _AsyncDriver()
    bridge = AsyncNeo4jBoltBridge(driver, engine="memgraph", read_only=True)
    assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    stream = await bridge.stream("MATCH (n) RETURN n")
    await stream.close()
    assert driver.begin_calls == 0
    assert driver.tx.run_calls == []
    assert [call[0] for call in driver.run_calls] == ["MATCH (n) RETURN n"] * 2
    for statement in _MUTATIONS:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
        with pytest.raises(ReadOnlyViolation):
            await bridge.stream(statement)
    assert driver.begin_calls == 0
    assert driver.tx.run_calls == []


def test_falkordb_bolt_bridge_sync_timeout_warns_and_keeps_wire_extras_empty() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, engine="memgraph", read_only=True)
    with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED") as exc_info:
        assert bridge.execute("MATCH (n) RETURN n", timeout=30.0) == [{"x": 1}]
    message = str(exc_info[0].message)
    assert "timeout" in message
    assert "FalkorDB over Bolt" in message
    assert driver.session_kwargs[-1] == {}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"
    assert driver.begin_calls == 0

    with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED") as stream_exc:
        stream = bridge.stream("MATCH (n) RETURN n", timeout=30.0)
        stream.close()
    assert "timeout" in str(stream_exc[0].message)
    assert "FalkorDB over Bolt" in str(stream_exc[0].message)
    assert set(driver.session_kwargs[-1]) <= {"fetch_size"}
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"
    assert driver.begin_calls == 0


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_enforces_execute_timeout_client_side() -> None:
    driver = _AsyncDriver(run_delay=5.0)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    started = time.monotonic()
    with pytest.raises(VoyagerError) as exc_info:
        await bridge.execute("MATCH (n) RETURN n", timeout=0.05)
    assert exc_info.value.code == "TIMEOUT"
    assert exc_info.value.context.get("engine") == "falkordb"
    assert time.monotonic() - started < 2.0
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"
    assert driver.session_kwargs[-1] == {}
    assert driver.sessions[-1].cancel_calls == 1
    assert driver.sessions[-1].close_calls >= 1
    assert driver.begin_calls == 0


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("engine", "agent"),
    [("neo4j", "Neo4j/5.26.33"), ("memgraph", "Memgraph/2.20.0")],
)
async def test_async_bolt_bridge_stream_timeout_error_keeps_coded_timeout(
    engine: str, agent: str
) -> None:
    driver = _AsyncDriver(agent=agent, run_error=TimeoutError("recv timed out"))
    bridge = AsyncNeo4jBoltBridge(driver, engine=engine)
    with pytest.raises(VoyagerError) as exc_info:
        await bridge.stream("MATCH (n) RETURN n", timeout=30.0)
    assert exc_info.value.code == "TIMEOUT"
    assert exc_info.value.context.get("engine") == engine
    assert exc_info.value.context.get("backend") == "bridge"
    assert "recv timed out" in str(exc_info.value)
    assert driver.sessions[-1].close_calls >= 1
    assert driver.run_calls[-1][0] is not None


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_enforces_stream_open_timeout_client_side() -> None:
    driver = _AsyncDriver(run_delay=5.0)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    started = time.monotonic()
    with pytest.raises(VoyagerError) as exc_info:
        await bridge.stream("MATCH (n) RETURN n", timeout=0.05)
    assert exc_info.value.code == "TIMEOUT"
    assert exc_info.value.context.get("engine") == "falkordb"
    assert time.monotonic() - started < 2.0
    assert driver.sessions[-1].cancel_calls == 1
    assert driver.sessions[-1].close_calls >= 1


@pytest.mark.asyncio
async def test_async_falkordb_bolt_bridge_enforces_stream_timeout_client_side() -> None:
    driver = _AsyncDriver(result_delay=5.0)
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    stream = await bridge.stream("MATCH (n) RETURN n", timeout=0.05)
    started = time.monotonic()
    with pytest.raises(VoyagerError) as exc_info:
        await stream.next_batch()
    assert exc_info.value.code == "TIMEOUT"
    assert exc_info.value.context.get("engine") == "falkordb"
    assert time.monotonic() - started < 2.0
    assert driver.run_calls[-1][0] == "MATCH (n) RETURN n"
    assert driver.sessions[-1].cancel_calls == 1
    assert driver.sessions[-1].close_calls >= 1
    assert driver.begin_calls == 0
    await stream.close()


@pytest.mark.asyncio
async def test_async_direct_transaction_refuses_falkordb_commit_and_rollback_async_only() -> None:
    for action in ("commit", "rollback"):
        driver = _AsyncDriver()
        session = _AsyncSessionContext(driver)
        transaction = AsyncNeo4jBoltTransaction(session, driver.tx, driver=driver)
        with pytest.raises(VoyagerError) as exc_info:
            await getattr(transaction, action)()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Bolt" in str(exc_info.value)
        assert "ROLLBACK" in str(exc_info.value)
        assert driver.tx.committed is False
        assert driver.tx.rolled_back is False


def test_async_direct_transaction_refuses_falkordb_raw_tx_metadata_at_construction() -> None:
    driver = _AsyncDriver()
    session = _AsyncSessionContext(driver)
    raw_info = SimpleNamespace(
        agent=_COMPAT_AGENT,
        protocol_version=(5, 4),
        _metadata={"server": _COMPAT_AGENT, "connection_id": _CONNECTION_ID},
    )
    raw_tx = SimpleNamespace(_connection=SimpleNamespace(server_info=raw_info))
    with pytest.raises(VoyagerError) as exc_info:
        AsyncNeo4jBoltTransaction(session, raw_tx, read_only=True, driver=driver)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    assert "Bolt" in str(exc_info.value)
    assert "ROLLBACK" in str(exc_info.value)
    assert driver.tx.run_calls == []
