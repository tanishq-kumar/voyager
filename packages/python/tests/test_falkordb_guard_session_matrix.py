"""Session/AsyncSession construction x dialect matrix for the FalkorDB guard.

The invariant: every Voyager-compiled statement sent to a server that is, or
may be, FalkorDB passes through the FalkorDB guard with the module version read
for that connection; if FalkorDB-ness or the version is not known, the guarded
shape is refused.
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from voyager_ogm import AsyncSession, Query, ServerInfo, Session, VoyagerError, lit
from voyager_ogm.bridges.base import AsyncDatabaseBridge, BridgeResult, DatabaseBridge

PREFIXES = [
    "voyager:",
    "voyager+native:",
    "voyager+bridge:",
    "voyager-drivers:",
    "vn:",
    "voy:",
]
DIALECTS = ["cypher", "cypher_25", "falkordb", "falkor", "opencypher"]
PRODUCTS = ["FalkorDB", "Redis", "Valkey", None]


def _call_union() -> Query:
    first = Query().return_(v=lit(1))
    second = Query().return_(v=lit(2))
    first.union_all(second)
    return Query().call_subquery(first).return_("v")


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


class _FakeNativeClient:
    def __init__(self, info: ServerInfo) -> None:
        self.info = info
        self.info_calls = 0
        self.execute_calls = 0

    def server_info_sync(self) -> ServerInfo:
        self.info_calls += 1
        return self.info

    async def server_info(self) -> ServerInfo:
        return self.server_info_sync()

    def execute_sync(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> _FakeNativeResult:
        del statement, parameters
        self.execute_calls += 1
        return _FakeNativeResult([{"v": 1}])

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> _FakeNativeResult:
        return self.execute_sync(statement, parameters)

    def close(self) -> None:
        return None

    async def close_async(self) -> None:
        return None


class _FakeSyncBridge(DatabaseBridge):
    dialect = "cypher"

    def __init__(self, info: ServerInfo) -> None:
        self.info = info
        self.info_calls = 0
        self.execute_calls = 0

    def server_info(self) -> ServerInfo:
        self.info_calls += 1
        return self.info

    def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> BridgeResult:
        del statement, parameters
        self.execute_calls += 1
        return BridgeResult([{"v": 1}], columns=("v",))

    def execute_to_polars(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> object:
        del statement, parameters
        return None

    def execute_bulk(self, plan_or_statement: object, batches: object = None) -> object:
        del plan_or_statement, batches
        return None

    def stream(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 100,
        **_kwargs: object,
    ) -> object:
        del statement, parameters, fetch_size
        return None

    def begin_transaction(self) -> object:
        raise NotImplementedError

    def ping(self) -> bool:
        return True

    def close(self) -> None:
        return None


class _FakeAsyncBridge(AsyncDatabaseBridge):
    dialect = "cypher"

    def __init__(self, info: ServerInfo) -> None:
        self.info = info
        self.info_calls = 0
        self.execute_calls = 0

    async def server_info(self) -> ServerInfo:
        self.info_calls += 1
        return self.info

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> BridgeResult:
        del statement, parameters
        self.execute_calls += 1
        return BridgeResult([{"v": 1}], columns=("v",))

    async def execute_to_polars(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> object:
        del statement, parameters
        return None

    async def execute_bulk(self, plan_or_statement: object, batches: object = None) -> object:
        del plan_or_statement, batches
        return None

    async def stream(
        self,
        statement: str,
        parameters: dict[str, object] | None = None,
        fetch_size: int = 100,
        **_kwargs: object,
    ) -> object:
        del statement, parameters, fetch_size
        return None

    async def begin_transaction(self) -> object:
        raise NotImplementedError

    async def ping(self) -> bool:
        return True

    async def close(self) -> None:
        return None


def _info(product: str | None, module_version: str | None) -> ServerInfo:
    return ServerInfo(
        product=product,
        version="8.10.2" if product is not None else None,
        module_version=module_version,
        protocol_version=None,
        agent=None,
    )


def _refusal_cases() -> list[tuple[str, str, ServerInfo, str]]:
    cases: list[tuple[str, str, ServerInfo, str]] = []
    for dialect in DIALECTS:
        for product in PRODUCTS:
            cases.append(
                (
                    "native",
                    dialect,
                    _info(product, None),
                    f"native-{product}-{dialect}",
                )
            )
            cases.append(
                (
                    "bridge",
                    dialect,
                    _info(product, None),
                    f"bridge-{product}-{dialect}",
                )
            )
        cases.append(
            (
                "native",
                dialect,
                _info("FalkorDB", "4.14.0"),
                f"native-falkordb-affected-{dialect}",
            )
        )
        for prefix in PREFIXES:
            cases.append(
                (
                    f"uri:{prefix}",
                    dialect,
                    _info(None, None),
                    f"uri-{prefix}-none-{dialect}",
                )
            )
    return cases


async def _refuses(
    session: Session | AsyncSession,
    query: Query,
    target: _FakeNativeClient | _FakeSyncBridge | _FakeAsyncBridge,
    expected: object,
) -> None:
    with pytest.raises(VoyagerError) as exc_info:
        if isinstance(session, AsyncSession):
            await session.execute(query)
        else:
            session.execute(query)
    assert exc_info.value.code == "UNSUPPORTED_FEATURE", expected
    assert target.execute_calls == 0, expected


async def _allows(
    session: Session | AsyncSession,
    query: Query,
    target: _FakeNativeClient | _FakeSyncBridge | _FakeAsyncBridge,
    expected: object,
) -> None:
    if isinstance(session, AsyncSession):
        result = await session.execute(query)
    else:
        result = session.execute(query)
    assert result.all() == [{"v": 1}], expected
    assert target.execute_calls == 1, expected


async def _close(session: Session | AsyncSession) -> None:
    if isinstance(session, AsyncSession):
        await session.close()
    else:
        session.close()


@pytest.mark.parametrize(
    ("construction", "dialect", "info", "label"),
    _refusal_cases(),
    ids=[case[3] for case in _refusal_cases()],
)
@pytest.mark.asyncio
async def test_session_guard_matrix_refuses_unknown_or_affected_falkordb(
    construction: str,
    dialect: str,
    info: ServerInfo,
    label: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    del label
    query = _call_union()
    for is_async in (False, True):
        if construction == "native":
            client = _FakeNativeClient(info)
            session: Session | AsyncSession = (
                AsyncSession(bridge=client, dialect=dialect, backend="native")
                if is_async
                else Session(bridge=client, dialect=dialect, backend="native")
            )
            target: _FakeNativeClient | _FakeSyncBridge | _FakeAsyncBridge = client
        elif construction == "bridge":
            bridge = _FakeAsyncBridge(info) if is_async else _FakeSyncBridge(info)
            session = (
                AsyncSession(bridge=bridge, dialect=dialect)
                if is_async
                else Session(bridge=bridge, dialect=dialect)
            )
            target = bridge
        else:
            prefix = construction.split(":", 1)[1]
            client = _FakeNativeClient(info)

            def _create(
                *_args: object, _client: _FakeNativeClient = client, **_kwargs: object
            ) -> object:
                return _client

            cls = AsyncSession if is_async else Session
            monkeypatch.setattr(cls, "_create_native_client", _create)
            uri = f"{prefix}falkordb://127.0.0.1:6379/zz_matrix"
            session = cls(uri, dialect=dialect, backend="native")
            target = client
        try:
            await _refuses(
                session,
                query,
                target,
                (construction, dialect, info, is_async),
            )
        finally:
            await _close(session)


def _allow_cases() -> list[tuple[str, str, ServerInfo, str]]:
    cases: list[tuple[str, str, ServerInfo, str]] = []
    for dialect in DIALECTS:
        for product in ("FalkorDB", "Redis", "Valkey"):
            cases.append(
                (
                    "native",
                    dialect,
                    _info(product, "6.0.4"),
                    f"native-{product}-fixed-{dialect}",
                )
            )
            cases.append(
                (
                    "bridge",
                    dialect,
                    _info(product, "4.22.6"),
                    f"bridge-{product}-fixed-{dialect}",
                )
            )
        for prefix in PREFIXES:
            cases.append(
                (
                    f"uri:{prefix}",
                    dialect,
                    _info("FalkorDB", "6.0.4"),
                    f"uri-{prefix}-fixed-{dialect}",
                )
            )
    return cases


@pytest.mark.parametrize(
    ("construction", "dialect", "info", "label"),
    _allow_cases(),
    ids=[case[3] for case in _allow_cases()],
)
@pytest.mark.asyncio
async def test_session_guard_matrix_allows_known_fixed_falkordb(
    construction: str,
    dialect: str,
    info: ServerInfo,
    label: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    del label
    query = _call_union()
    for is_async in (False, True):
        if construction == "native":
            client = _FakeNativeClient(info)
            session: Session | AsyncSession = (
                AsyncSession(bridge=client, dialect=dialect, backend="native")
                if is_async
                else Session(bridge=client, dialect=dialect, backend="native")
            )
            target: _FakeNativeClient | _FakeSyncBridge | _FakeAsyncBridge = client
        elif construction == "bridge":
            bridge = _FakeAsyncBridge(info) if is_async else _FakeSyncBridge(info)
            session = (
                AsyncSession(bridge=bridge, dialect=dialect)
                if is_async
                else Session(bridge=bridge, dialect=dialect)
            )
            target = bridge
        else:
            prefix = construction.split(":", 1)[1]
            client = _FakeNativeClient(info)

            def _create(
                *_args: object, _client: _FakeNativeClient = client, **_kwargs: object
            ) -> object:
                return _client

            cls = AsyncSession if is_async else Session
            monkeypatch.setattr(cls, "_create_native_client", _create)
            uri = f"{prefix}falkordb://127.0.0.1:6379/zz_matrix"
            session = cls(uri, dialect=dialect, backend="native")
            target = client
        try:
            await _allows(
                session,
                query,
                target,
                (construction, dialect, info, is_async),
            )
        finally:
            await _close(session)


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "opencypher"])
@pytest.mark.parametrize("prefix", PREFIXES)
def test_uri_prefix_with_unknown_product_reports_falkordb_refusal(
    prefix: str, dialect: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    client = _FakeNativeClient(_info(None, None))

    def _create(*_args: object, **_kwargs: object) -> _FakeNativeClient:
        return client

    monkeypatch.setattr(Session, "_create_native_client", _create)
    session = Session(
        f"{prefix}falkordb://127.0.0.1:6379/zz_matrix", dialect=dialect, backend="native"
    )
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        message = str(exc_info.value).lower()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "falkordb" in message and "4.22.6" in message, message
        assert client.execute_calls == 0
    finally:
        session.close()


@pytest.mark.parametrize("scheme", ["redis", "rediss", "valkey", "valkeys", "falkordb", "falkor"])
@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "opencypher"])
def test_uri_scheme_alone_targets_falkordb_guard(
    scheme: str, dialect: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    client = _FakeNativeClient(_info(None, None))

    def _create(*_args: object, **_kwargs: object) -> _FakeNativeClient:
        return client

    monkeypatch.setattr(Session, "_create_native_client", _create)
    session = Session(f"{scheme}://127.0.0.1:6379/zz_matrix", dialect=dialect, backend="native")
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert client.execute_calls == 0
    finally:
        session.close()


def test_bridge_same_target_version_change_is_revalidated_on_next_guarded_query() -> None:
    class _ChangingBridge(_FakeSyncBridge):
        def __init__(self) -> None:
            super().__init__(_info("FalkorDB", "4.22.6"))
            self.version = "4.22.6"

        def server_info(self) -> ServerInfo:
            self.info_calls += 1
            return _info("FalkorDB", self.version)

    bridge = _ChangingBridge()
    session = Session(bridge=bridge, dialect="cypher")
    try:
        assert session.execute(_call_union()).all() == [{"v": 1}]
        bridge.version = "4.14.0"
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        session.close()


def test_falkordb_bridge_same_target_version_change_is_not_cached() -> None:
    from voyager_ogm.bridges.falkordb import FalkorDBBridge

    versions = iter(("60004", "41400"))
    calls = 0

    def module_list() -> list[dict[str, object]]:
        nonlocal calls
        calls += 1
        return [{"name": "graph", "ver": int(next(versions))}]

    connection = SimpleNamespace(
        info=lambda _section: {"redis_version": "8.10.2"},
        module_list=module_list,
        connection_pool=SimpleNamespace(connection_kwargs={"protocol": 3}),
    )
    client = SimpleNamespace(
        select_graph=lambda _name: SimpleNamespace(name="zz_g"),
        connection=connection,
    )
    bridge = FalkorDBBridge(client, graph_name="zz_g")
    assert bridge.server_info().module_version == "6.0.4"
    assert bridge.server_info().module_version == "4.14.0"
    assert calls == 2


class _FakeSyncArrowBridge(_FakeSyncBridge):
    """Sync bridge with a native Arrow path, like every built-in bridge."""

    def execute_to_arrow(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> object:
        import pyarrow as pa

        del statement, parameters
        self.execute_calls += 1
        return pa.table({"v": [1]})


class _FakeAsyncArrowBridge(_FakeAsyncBridge):
    """Async bridge with a native Arrow path, like every built-in bridge."""

    async def execute_to_arrow(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> object:
        import pyarrow as pa

        del statement, parameters
        self.execute_calls += 1
        return pa.table({"v": [1]})


def test_sync_columnar_methods_probe_server_info_once_per_call() -> None:
    pytest.importorskip("pyarrow")
    bridge_polars = _FakeSyncBridge(_info("FalkorDB", "6.0.4"))
    session_polars = Session(bridge=bridge_polars, dialect="falkordb")
    try:
        session_polars.execute_to_polars(_call_union())
        assert bridge_polars.info_calls == 1
    finally:
        session_polars.close()

    bridge_arrow = _FakeSyncArrowBridge(_info("FalkorDB", "6.0.4"))
    session_arrow = Session(bridge=bridge_arrow, dialect="falkordb")
    try:
        table = session_arrow.execute_to_arrow(_call_union())
        assert table.to_pylist() == [{"v": 1}]
        assert bridge_arrow.info_calls == 1
        assert bridge_arrow.execute_calls == 1
    finally:
        session_arrow.close()


@pytest.mark.asyncio
async def test_async_columnar_methods_probe_server_info_once_per_call() -> None:
    pytest.importorskip("pyarrow")
    bridge_polars = _FakeAsyncBridge(_info("FalkorDB", "6.0.4"))
    session_polars = AsyncSession(bridge=bridge_polars, dialect="falkordb")
    try:
        await session_polars.execute_to_polars(_call_union())
        assert bridge_polars.info_calls == 1
    finally:
        await session_polars.close()

    bridge_arrow = _FakeAsyncArrowBridge(_info("FalkorDB", "6.0.4"))
    session_arrow = AsyncSession(bridge=bridge_arrow, dialect="falkordb")
    try:
        table = await session_arrow.execute_to_arrow(_call_union())
        assert table.to_pylist() == [{"v": 1}]
        assert bridge_arrow.info_calls == 1
        assert bridge_arrow.execute_calls == 1
    finally:
        await session_arrow.close()


class _FakeNativeDriverTx:
    def __init__(self, server_info: ServerInfo | None = None) -> None:
        self.server_info = server_info
        self.state = "ACTIVE"
        self.execute_calls = 0

    @property
    def is_active(self) -> bool:
        return self.state == "ACTIVE"

    def execute_sync(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> _FakeNativeResult:
        del statement, parameters
        self.execute_calls += 1
        return _FakeNativeResult([{"v": 1}])

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None, **_kwargs: object
    ) -> _FakeNativeResult:
        return self.execute_sync(statement, parameters)

    def commit_sync(self) -> None:
        self.state = "COMMITTED"

    async def commit(self) -> None:
        self.state = "COMMITTED"

    def rollback_sync(self) -> None:
        self.state = "ROLLED_BACK"

    async def rollback(self) -> None:
        self.state = "ROLLED_BACK"


class _FakeTxNativeClient(_FakeNativeClient):
    def __init__(self, info: ServerInfo, tx_info: ServerInfo | None = None) -> None:
        super().__init__(info)
        self.tx_info = tx_info

    def begin_transaction_sync(self, **_kwargs: object) -> _FakeNativeDriverTx:
        return _FakeNativeDriverTx(self.tx_info)

    async def begin_transaction(self, **_kwargs: object) -> _FakeNativeDriverTx:
        return _FakeNativeDriverTx(self.tx_info)


def test_sync_native_transaction_keeps_probed_module_version_and_fails_closed_if_none(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fixed_client = _FakeTxNativeClient(_info("FalkorDB", "6.0.4"))
    monkeypatch.setattr(Session, "_create_native_client", lambda *_a, **_kw: fixed_client)
    session = Session("falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native")
    try:
        assert session.server_info().module_version == "6.0.4"
        with session.transaction() as tx:
            assert session.execute(_call_union()).all() == [{"v": 1}]
            assert tx._driver_tx.execute_calls == 1
        assert fixed_client.execute_calls == 0
    finally:
        session.close()

    tx_info_client = _FakeTxNativeClient(
        _info("FalkorDB", "6.0.4"), tx_info=_info("FalkorDB", "4.14.0")
    )
    monkeypatch.setattr(Session, "_create_native_client", lambda *_a, **_kw: tx_info_client)
    downgraded_session = Session(
        "falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native"
    )
    try:
        assert downgraded_session.server_info().module_version == "6.0.4"
        with downgraded_session.transaction():
            with pytest.raises(VoyagerError) as exc_info:
                downgraded_session.execute(_call_union())
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        downgraded_session.close()

    unknown_client = _FakeTxNativeClient(_info("FalkorDB", None))
    monkeypatch.setattr(Session, "_create_native_client", lambda *_a, **_kw: unknown_client)
    unknown_session = Session(
        "falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native"
    )
    try:
        assert unknown_session.server_info().module_version is None
        with unknown_session.transaction():
            with pytest.raises(VoyagerError) as exc_info:
                unknown_session.execute(_call_union())
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        unknown_session.close()


@pytest.mark.asyncio
async def test_async_native_transaction_keeps_probed_module_version_and_fails_closed_if_none(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fixed_client = _FakeTxNativeClient(_info("FalkorDB", "6.0.4"))
    monkeypatch.setattr(AsyncSession, "_create_native_client", lambda *_a, **_kw: fixed_client)
    session = AsyncSession(
        "falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native"
    )
    try:
        assert (await session.server_info()).module_version == "6.0.4"
        async with session.transaction() as tx:
            assert (await session.execute(_call_union())).all() == [{"v": 1}]
            assert tx._driver_tx.execute_calls == 1
        assert fixed_client.execute_calls == 0
    finally:
        await session.close()

    tx_info_client = _FakeTxNativeClient(
        _info("FalkorDB", "6.0.4"), tx_info=_info("FalkorDB", "4.14.0")
    )
    monkeypatch.setattr(AsyncSession, "_create_native_client", lambda *_a, **_kw: tx_info_client)
    downgraded_session = AsyncSession(
        "falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native"
    )
    try:
        assert (await downgraded_session.server_info()).module_version == "6.0.4"
        async with downgraded_session.transaction():
            with pytest.raises(VoyagerError) as exc_info:
                await downgraded_session.execute(_call_union())
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        await downgraded_session.close()

    unknown_client = _FakeTxNativeClient(_info("FalkorDB", None))
    monkeypatch.setattr(AsyncSession, "_create_native_client", lambda *_a, **_kw: unknown_client)
    unknown_session = AsyncSession(
        "falkordb://127.0.0.1:6379/zz_matrix", dialect="falkordb", backend="native"
    )
    try:
        assert (await unknown_session.server_info()).module_version is None
        async with unknown_session.transaction():
            with pytest.raises(VoyagerError) as exc_info:
                await unknown_session.execute(_call_union())
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        await unknown_session.close()


def test_arrow_fallback_without_bridge_arrow_path_still_runs_through_execute() -> None:
    """A custom bridge without execute_to_arrow goes through Session.execute, as before."""
    pytest.importorskip("pyarrow")
    bridge = _FakeSyncBridge(_info("FalkorDB", "6.0.4"))
    session = Session(bridge=bridge, dialect="falkordb")
    seen: list[str] = []
    session.add_hook(after_execute=lambda statement, _result, _ms: seen.append(statement))
    try:
        table = session.execute_to_arrow(_call_union())
        assert table.to_pylist() == [{"v": 1}]
        assert bridge.execute_calls == 1
        # The after-execute hook still fires (origin/main fires it from both the
        # columnar wrapper and the inner execute on this fallback path).
        assert seen
    finally:
        session.close()
