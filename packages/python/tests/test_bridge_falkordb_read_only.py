"""Unit tests for FalkorDB-over-Bolt read-only enforcement in the Bolt bridges."""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from voyager_ogm import (
    AsyncNeo4jBoltBridge,
    AsyncSession,
    Neo4jBoltBridge,
    ReadOnlyViolation,
    Session,
)
from voyager_ogm.bridge import AsyncNeo4jBoltTransaction, Neo4jBoltTransaction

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
        return self._driver.tx


class _SyncDriver:
    def __init__(self, agent: str = _COMPAT_AGENT, *, info_none: bool = False) -> None:
        self.agent = agent
        self.info_none = info_none
        self.run_calls: list[tuple[object, object]] = []
        self.session_count = 0
        self.tx = _SyncTransaction(self)

    def get_server_info(self) -> SimpleNamespace | None:
        if self.info_none:
            return None
        return _server_info(self.agent)

    def session(self, **_kwargs: object) -> _SyncSession:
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
    def __init__(self, rows: list[dict[str, object]]) -> None:
        self._rows = rows

    async def data(self) -> list[dict[str, object]]:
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

    async def __aenter__(self) -> _AsyncSessionContext:
        return self

    async def __aexit__(self, *_args: object) -> bool:
        return False

    async def close(self) -> None:
        return None

    async def run(self, statement: object, parameters: object) -> _AsyncResult:
        self._driver.run_calls.append((statement, parameters))
        return _AsyncResult([{"x": 1}])

    async def begin_transaction(self, **_kwargs: object) -> _AsyncTransaction:
        return self._driver.tx


class _AsyncDriver:
    def __init__(self, agent: str = _COMPAT_AGENT, *, info_none: bool = False) -> None:
        self.agent = agent
        self.info_none = info_none
        self.run_calls: list[tuple[object, object]] = []
        self.session_count = 0
        self.tx = _AsyncTransaction(self)

    async def get_server_info(self) -> SimpleNamespace | None:
        if self.info_none:
            return None
        return _server_info(self.agent)

    def session(self, **_kwargs: object) -> _AsyncSessionContext:
        self.session_count += 1
        return _AsyncSessionContext(self)

    async def close(self) -> None:
        return None


class _NoInfoAsyncDriver(_AsyncDriver):
    def __getattribute__(self, name: str) -> object:
        if name == "get_server_info":
            raise AttributeError(name)
        return super().__getattribute__(name)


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
    with pytest.raises(ReadOnlyViolation):
        with session.transaction() as tx:
            tx.execute("CREATE (n:ZzBridgeRo)")
    assert driver.tx.run_calls == []

    transaction = bridge.begin_transaction()
    try:
        with pytest.raises(ReadOnlyViolation):
            transaction.execute("CREATE (n:ZzBridgeRo)")
        with pytest.raises(ReadOnlyViolation):
            transaction.stream("CREATE (n:ZzBridgeRo)")
        assert driver.tx.run_calls == []
        assert transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
    finally:
        transaction.rollback()

    assert bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


def test_falkordb_bolt_bridge_read_only_refuses_keyword_identifiers() -> None:
    driver = _SyncDriver()
    bridge = Neo4jBoltBridge(driver, read_only=True)
    for statement in (
        "MATCH (n:ZzBridgeRo) RETURN n.create AS c",
        "MATCH (n:ZzBridgeRo) RETURN n.set AS s",
        "MATCH (n:ZzBridgeRo) RETURN n.`create` AS c",
        "MATCH (n:ZzBridgeRo:`Set`) RETURN n",
        "MATCH (n:ZzBridgeRo:`Delete`) RETURN n",
    ):
        with pytest.raises(ReadOnlyViolation) as exc_info:
            bridge.execute(statement)
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
    assert driver.run_calls == []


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
    with pytest.raises(ReadOnlyViolation):
        async with session.transaction() as tx:
            await tx.execute("CREATE (n:ZzBridgeRo)")
    assert driver.tx.run_calls == []

    transaction = await bridge.begin_transaction()
    try:
        with pytest.raises(ReadOnlyViolation):
            await transaction.execute("CREATE (n:ZzBridgeRo)")
        with pytest.raises(ReadOnlyViolation):
            await transaction.stream("CREATE (n:ZzBridgeRo)")
        assert driver.tx.run_calls == []
        assert await transaction.execute("MATCH (n) RETURN n") == [{"x": 1}]
    finally:
        await transaction.rollback()

    assert await bridge.execute("MATCH (n) RETURN n") == [{"x": 1}]
    assert len(driver.run_calls) == 1


@pytest.mark.asyncio
async def test_async_neo4j_bolt_bridge_read_only_keeps_server_side_mode() -> None:
    driver = _AsyncDriver(agent="Neo4j/5.26.33")
    bridge = AsyncNeo4jBoltBridge(driver, read_only=True)
    assert await bridge.execute("CREATE (n:ZzBridgeRo)") == [{"x": 1}]
    assert len(driver.run_calls) == 1


def test_direct_bolt_transaction_read_only_rejects_mutations() -> None:
    driver = _SyncDriver()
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
    driver = _AsyncDriver()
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
async def test_async_direct_transaction_keeps_explicit_server_product_without_driver() -> None:
    driver = _AsyncDriver()
    session = _AsyncSessionContext(driver)
    transaction = AsyncNeo4jBoltTransaction(
        session, driver.tx, read_only=True, server_product="FalkorDB"
    )
    try:
        with pytest.raises(ReadOnlyViolation) as exc_info:
            await transaction.execute("CREATE (n:ZzBridgeRo)")
        assert exc_info.value.code == "READ_ONLY_VIOLATION"
        assert "FalkorDB over Bolt" in str(exc_info.value)
        assert driver.tx.run_calls == []
    finally:
        if transaction.is_active:
            await transaction.rollback()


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
