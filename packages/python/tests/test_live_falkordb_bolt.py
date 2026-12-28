"""Live tests for FalkorDB over its opt-in 4.x Bolt listener.

Queries are built with the fluent API and compiled by Voyager; each test uses a
unique label. A test skips when port 7689 is unreachable or accepts TCP without
a usable Bolt session, and ``VOYAGER_LIVE_REQUIRED=1`` turns those skips into
failures.
"""

from __future__ import annotations

import os
import socket
import threading
import time
import uuid

import pytest
from conftest import (
    close_vendor_bolt_driver_without_goodbye,
    close_vendor_bolt_driver_without_goodbye_async,
    get_test_host,
)
from voyager_ogm import (
    AsyncSession,
    CompiledQuery,
    NativeClient,
    Query,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    col,
    fn,
    lit,
)
from voyager_ogm.bridges import Neo4jBoltBridge
from voyager_ogm.errors import VoyagerDriverWarning

pytestmark = pytest.mark.live

HOST = get_test_host()
FALKOR_BOLT_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_BOLT_PORT", "7689"))
FALKOR_BOLT_URI = f"bolt://{HOST}:{FALKOR_BOLT_PORT}"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _live_required() -> bool:
    value = os.environ.get("VOYAGER_LIVE_REQUIRED", "")
    return value.strip().lower() in ("1", "true", "yes")


def _require_falkordb_bolt() -> None:
    if not _port_open(FALKOR_BOLT_PORT):
        message = f"FalkorDB Bolt is not reachable on {HOST}:{FALKOR_BOLT_PORT}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)
    last_error: Exception | None = None
    for attempt in range(3):
        try:
            client = NativeClient(
                f"{FALKOR_BOLT_URI}?connect_timeout=2",
                min_idle=1,
                max_size=1,
            )
            try:
                if not client.ping_sync():
                    raise RuntimeError("ping returned false")
            finally:
                client.close()
            break
        except Exception as exc:
            last_error = exc
            if attempt < 2:
                time.sleep(0.5)
    else:
        message = f"FalkorDB Bolt on {HOST}:{FALKOR_BOLT_PORT} accepts TCP but not a Bolt session: {last_error}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)


def _execute_query(session: Session, query: Query) -> list[dict[str, object]]:
    compiled = query.compile("falkordb")
    return session.execute(compiled).records


class _BoltFrameCounter:
    """Counts client Bolt BEGIN and RUN messages in one proxied connection."""

    def __init__(self, proxy: _BoltWireProxy) -> None:
        self._proxy = proxy
        self._buf = bytearray()
        self._message = bytearray()
        self._handshake_done = False

    def feed(self, data: bytes) -> None:
        self._buf.extend(data)
        while True:
            if not self._handshake_done:
                if len(self._buf) < 20:
                    return
                del self._buf[:20]
                self._handshake_done = True
                continue
            if len(self._buf) < 2:
                return
            size = int.from_bytes(self._buf[:2], "big")
            if size == 0:
                del self._buf[:2]
                if self._message:
                    payload = bytes(self._message)
                    self._message.clear()
                    self._count(payload)
                continue
            if len(self._buf) < 2 + size:
                return
            self._message.extend(self._buf[2 : 2 + size])
            del self._buf[: 2 + size]

    def _count(self, payload: bytes) -> None:
        if len(payload) < 2 or (payload[0] & 0xF0) != 0xB0:
            return
        tag = payload[1]
        if tag == 0x11:
            self._proxy.record_begin()
        elif tag == 0x10:
            self._proxy.record_run()


class _BoltWireProxy:
    """Loopback TCP proxy that counts Bolt messages forwarded to 7689."""

    def __init__(self, target_port: int) -> None:
        self._target_port = target_port
        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._listener.bind((HOST, 0))
        self._listener.listen()
        self._listener.settimeout(0.2)
        self.port = int(self._listener.getsockname()[1])
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self.begin_count = 0
        self.run_count = 0
        self._conns: list[socket.socket] = []
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    @property
    def uri(self) -> str:
        return f"bolt://{HOST}:{self.port}"

    def record_begin(self) -> None:
        with self._lock:
            self.begin_count += 1

    def record_run(self) -> None:
        with self._lock:
            self.run_count += 1

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                client, _ = self._listener.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            threading.Thread(target=self._handle, args=(client,), daemon=True).start()

    def _handle(self, client: socket.socket) -> None:
        try:
            upstream = socket.create_connection((HOST, self._target_port), timeout=5.0)
        except OSError:
            client.close()
            return
        with self._lock:
            self._conns.extend((client, upstream))
        counter = _BoltFrameCounter(self)

        def pump(src: socket.socket, dst: socket.socket, count: bool) -> None:
            src.settimeout(0.2)
            try:
                while not self._stop.is_set():
                    try:
                        data = src.recv(65536)
                    except TimeoutError:
                        continue
                    if not data:
                        break
                    if count:
                        counter.feed(data)
                    dst.sendall(data)
            except OSError:
                pass
            finally:
                try:
                    dst.shutdown(socket.SHUT_WR)
                except OSError:
                    pass

        client_to_server = threading.Thread(target=pump, args=(client, upstream, True), daemon=True)
        server_to_client = threading.Thread(
            target=pump, args=(upstream, client, False), daemon=True
        )
        client_to_server.start()
        server_to_client.start()
        client_to_server.join()
        server_to_client.join()
        client.close()
        upstream.close()

    def stop(self) -> None:
        self._stop.set()
        try:
            self._listener.close()
        except OSError:
            pass
        with self._lock:
            conns = list(self._conns)
            self._conns.clear()
        for conn in conns:
            try:
                conn.close()
            except OSError:
                pass
        self._thread.join(timeout=1.0)


def test_live_falkordb_bolt_native_server_info() -> None:
    _require_falkordb_bolt()
    with Session(FALKOR_BOLT_URI, dialect="falkordb", backend="native", pool_size=1) as native:
        native_info = native.server_info()
    assert native_info.product == "FalkorDB"
    assert native_info.version is None
    assert native_info.agent == "Neo4j/5.13.0"


def test_live_falkordb_bolt_native_read_only_rejects_writes_and_allows_reads() -> None:
    _require_falkordb_bolt()
    label = f"FkBoltRo_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    merge = Query.merge().node("n", labels=[label])
    update = Query.match("n", labels=[label]).set(**{"n.x": 1})
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query.match("n", labels=[label]).return_("n")

    session = Session(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="native",
        read_only=True,
        pool_size=1,
    )
    try:
        for what, query in [
            ("CREATE", create),
            ("MERGE", merge),
            ("SET", update),
            ("DELETE", delete),
        ]:
            compiled = query.compile("falkordb")
            with pytest.raises(ReadOnlyViolation) as exc_info:
                session.execute(compiled)
            assert exc_info.value.code == "READ_ONLY_VIOLATION", what

        with pytest.raises(VoyagerError) as tx_exc:
            with session.transaction() as tx:
                compiled_create = create.compile("falkordb")
                tx.execute(compiled_create)
        assert tx_exc.value.code == "UNSUPPORTED_FEATURE"
        assert "ROLLBACK" in str(tx_exc.value)

        assert _execute_query(session, read) == []
    finally:
        session.close()

    cleanup = Session(FALKOR_BOLT_URI, dialect="falkordb", backend="native", pool_size=1)
    try:
        _execute_query(cleanup, delete)
    finally:
        cleanup.close()


def _compile(query: Query) -> tuple[str, dict[str, object]]:
    compiled = query.compile("falkordb")
    return compiled.statement, compiled.parameters


def _bridge_count(session: Session, label: str) -> int:
    count_query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(count_query)
    records = session.execute(
        CompiledQuery(statement=statement, parameters=parameters, dialect="falkordb")
    ).records
    return int(records[0]["total"])


async def _async_bridge_count(session: AsyncSession, label: str) -> int:
    count_query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(count_query)
    result = await session.execute(
        CompiledQuery(statement=statement, parameters=parameters, dialect="falkordb")
    )
    return int(result.records[0]["total"])


@pytest.mark.asyncio
async def test_live_falkordb_bolt_bridge_read_only_rejects_writes_and_allows_reads() -> None:
    _require_falkordb_bolt()
    label = f"FkBoltBridgeRo_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    merge = Query.merge().node("n", labels=[label])
    update = Query.match("n", labels=[label]).set(**{"n.x": 1})
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query.match("n", labels=[label]).return_("n")
    mutations = [("CREATE", create), ("MERGE", merge), ("SET", update), ("DELETE", delete)]

    sync_session = Session(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="bridge",
        read_only=True,
        pool_size=1,
    )
    async_session = AsyncSession(
        FALKOR_BOLT_URI,
        dialect="falkordb",
        backend="bridge",
        read_only=True,
        pool_size=1,
    )
    try:
        sync_info = sync_session.server_info()
        async_info = await async_session.server_info()
        assert sync_info.product == "FalkorDB"
        assert sync_info.version is None
        assert sync_info.agent == "Neo4j/5.13.0"
        assert async_info.product == "FalkorDB"
        assert async_info.version is None
        assert async_info.agent == sync_info.agent
        assert isinstance(sync_session.bridge, Neo4jBoltBridge)

        for what, query in mutations:
            statement, parameters = _compile(query)
            for lane in ("execute", "stream", "bridge_execute", "bridge_stream"):
                before = _bridge_count(sync_session, label)
                with pytest.raises(ReadOnlyViolation) as exc_info:
                    if lane == "execute":
                        sync_session.execute(
                            CompiledQuery(
                                statement=statement, parameters=parameters, dialect="falkordb"
                            )
                        )
                    elif lane == "stream":
                        sync_session.stream(
                            CompiledQuery(
                                statement=statement, parameters=parameters, dialect="falkordb"
                            )
                        )
                    elif lane == "bridge_execute":
                        sync_session.bridge.execute(statement, parameters)
                    else:
                        sync_session.bridge.stream(statement, parameters)
                assert exc_info.value.code == "READ_ONLY_VIOLATION", f"sync {what} {lane}"
                assert (before, _bridge_count(sync_session, label)) == (0, 0), f"sync {what} {lane}"

        create_statement, create_parameters = _compile(create)
        compiled_create = CompiledQuery(
            statement=create_statement, parameters=create_parameters, dialect="falkordb"
        )
        for lane in ("transaction_execute", "transaction_stream"):
            before = _bridge_count(sync_session, label)
            with pytest.raises(VoyagerError) as exc_info:
                with sync_session.transaction() as tx:
                    if lane == "transaction_execute":
                        tx.execute(compiled_create)
                    else:
                        tx.stream(compiled_create)
            assert exc_info.value.code == "UNSUPPORTED_FEATURE", f"sync {lane}"
            assert "ROLLBACK" in str(exc_info.value), f"sync {lane}"
            assert (before, _bridge_count(sync_session, label)) == (0, 0), f"sync {lane}"

        read_statement, read_parameters = _compile(read)
        compiled_read = CompiledQuery(
            statement=read_statement, parameters=read_parameters, dialect="falkordb"
        )
        assert sync_session.execute(compiled_read).records == []
        assert _bridge_count(sync_session, label) == 0

        for what, query in mutations:
            statement, parameters = _compile(query)
            before = await _async_bridge_count(async_session, label)
            with pytest.raises(ReadOnlyViolation) as exc_info:
                await async_session.execute(
                    CompiledQuery(statement=statement, parameters=parameters, dialect="falkordb")
                )
            assert exc_info.value.code == "READ_ONLY_VIOLATION", f"async execute {what}"
            assert (before, await _async_bridge_count(async_session, label)) == (0, 0), (
                f"async execute {what}"
            )

        for lane in ("stream", "bridge_execute", "transaction_execute", "transaction_stream"):
            before = await _async_bridge_count(async_session, label)
            expected_code = (
                "UNSUPPORTED_FEATURE" if lane.startswith("transaction_") else "READ_ONLY_VIOLATION"
            )
            with pytest.raises(VoyagerError) as exc_info:
                if lane == "stream":
                    await async_session.stream(compiled_create)
                elif lane == "bridge_execute":
                    await async_session.bridge.execute(create_statement, create_parameters)
                elif lane == "transaction_execute":
                    async with async_session.transaction() as tx:
                        await tx.execute(compiled_create)
                else:
                    async with async_session.transaction() as tx:
                        await tx.stream(compiled_create)
            assert exc_info.value.code == expected_code, f"async {lane}"
            assert (before, await _async_bridge_count(async_session, label)) == (0, 0), (
                f"async {lane}"
            )

        read_result = await async_session.execute(compiled_read)
        assert read_result.records == []
        assert await _async_bridge_count(async_session, label) == 0
    finally:
        await async_session.close()
        sync_session.close()


def test_live_falkordb_bolt_direct_transaction_refused() -> None:
    _require_falkordb_bolt()
    import neo4j
    from voyager_ogm.bridge import Neo4jBoltTransaction

    driver = neo4j.GraphDatabase.driver(FALKOR_BOLT_URI)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            Neo4jBoltTransaction(driver, read_only=True)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Bolt" in str(exc_info.value)
        assert "ROLLBACK" in str(exc_info.value)
    finally:
        close_vendor_bolt_driver_without_goodbye(driver)


@pytest.mark.asyncio
async def test_live_falkordb_bolt_async_direct_transaction_refused() -> None:
    _require_falkordb_bolt()
    import neo4j
    from voyager_ogm.bridge import AsyncNeo4jBoltTransaction

    driver = neo4j.AsyncGraphDatabase.driver(FALKOR_BOLT_URI)
    session = driver.session(default_access_mode=neo4j.READ_ACCESS)
    raw_tx = None
    try:
        # The caller already sent its own raw BEGIN before constructing the wrapper;
        # the construction refusal does not undo that caller-sent BEGIN.
        raw_tx = await session.begin_transaction()
        with pytest.raises(VoyagerError) as exc_info:
            AsyncNeo4jBoltTransaction(session, raw_tx, read_only=True, driver=driver)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Bolt" in str(exc_info.value)
        assert "ROLLBACK" in str(exc_info.value)
    finally:
        if raw_tx is not None:
            await raw_tx.rollback()
        await session.close()
        await close_vendor_bolt_driver_without_goodbye_async(driver)


def test_live_falkordb_bolt_native_transaction_refused() -> None:
    _require_falkordb_bolt()
    label = f"zz_bug663_Refuse_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    read = Query.match_node("n", labels=[label]).return_("n")
    delete = Query.match("n", labels=[label]).delete("n")
    create_statement, create_parameters = _compile(create)
    read_statement, read_parameters = _compile(read)
    delete_statement, delete_parameters = _compile(delete)

    client = NativeClient(FALKOR_BOLT_URI, min_idle=1, max_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            client.begin_transaction_sync()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Bolt" in str(exc_info.value)
        assert "ROLLBACK" in str(exc_info.value)
        client.execute_sync(create_statement, create_parameters)
        records = client.execute_sync(read_statement, read_parameters).to_dicts()
    finally:
        try:
            client.execute_sync(delete_statement, delete_parameters)
        finally:
            client.close()
    assert len(records) == 1


def test_live_falkordb_bolt_bridge_timeout_reads_committed_data() -> None:
    _require_falkordb_bolt()
    label = f"zz_bug663_BridgeTimeout_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    read = Query.match_node("n", labels=[label]).return_("n")
    delete = Query.match("n", labels=[label]).delete("n")
    create_statement, create_parameters = _compile(create)
    read_statement, read_parameters = _compile(read)
    delete_statement, delete_parameters = _compile(delete)

    session = Session(FALKOR_BOLT_URI, dialect="falkordb", backend="bridge", pool_size=1)
    try:
        session.execute(
            CompiledQuery(
                statement=create_statement, parameters=create_parameters, dialect="falkordb"
            )
        )
        with pytest.raises(VoyagerError) as exc_info:
            session.transaction()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        with pytest.warns(VoyagerDriverWarning, match="DRIVER_OPTION_IGNORED") as warn_info:
            records = session.execute(
                CompiledQuery(
                    statement=read_statement, parameters=read_parameters, dialect="falkordb"
                ),
                database="ignored",
                timeout=30.0,
                tx_metadata={"k": 1},
                bookmarks=["bm"],
            ).records
        assert "timeout" in str(warn_info[0].message)
        assert "FalkorDB over Bolt" in str(warn_info[0].message)
    finally:
        try:
            session.execute(
                CompiledQuery(
                    statement=delete_statement, parameters=delete_parameters, dialect="falkordb"
                )
            )
        finally:
            session.close()
    assert len(records) == 1


@pytest.mark.asyncio
async def test_live_falkordb_bolt_async_transaction_refused() -> None:
    _require_falkordb_bolt()
    label = f"zz_bug663_AsyncRefuse_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    read = Query.match_node("n", labels=[label]).return_("n")
    delete = Query.match("n", labels=[label]).delete("n")
    create_statement, create_parameters = _compile(create)
    read_statement, read_parameters = _compile(read)
    delete_statement, delete_parameters = _compile(delete)

    client = NativeClient(FALKOR_BOLT_URI, min_idle=1, max_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            await client.begin_transaction()
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "Bolt" in str(exc_info.value)
        assert "ROLLBACK" in str(exc_info.value)
        await client.execute(create_statement, create_parameters)
        records = (await client.execute(read_statement, read_parameters)).to_dicts()
    finally:
        try:
            await client.execute(delete_statement, delete_parameters)
        finally:
            await client.close_async()
    assert len(records) == 1


@pytest.mark.asyncio
async def test_live_falkordb_bolt_async_bridge_timeout_reads_committed_data() -> None:
    _require_falkordb_bolt()
    label = f"zz_bug663_AsyncBridgeTimeout_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    read = Query.match_node("n", labels=[label]).return_("n")
    delete = Query.match("n", labels=[label]).delete("n")
    create_statement, create_parameters = _compile(create)
    read_statement, read_parameters = _compile(read)
    delete_statement, delete_parameters = _compile(delete)

    session = AsyncSession(FALKOR_BOLT_URI, dialect="falkordb", backend="bridge", pool_size=1)
    try:
        compiled_create = CompiledQuery(
            statement=create_statement, parameters=create_parameters, dialect="falkordb"
        )
        await session.execute(compiled_create)
        with pytest.raises(VoyagerError) as exc_info:
            async with session.transaction() as tx:
                await tx.execute(compiled_create)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        result = await session.execute(
            CompiledQuery(statement=read_statement, parameters=read_parameters, dialect="falkordb"),
            database="ignored",
            timeout=30.0,
            tx_metadata={"k": 1},
            bookmarks=["bm"],
        )
        records = result.records
    finally:
        try:
            await session.execute(
                CompiledQuery(
                    statement=delete_statement, parameters=delete_parameters, dialect="falkordb"
                )
            )
        finally:
            await session.close()
    assert len(records) == 1


@pytest.mark.asyncio
async def test_live_falkordb_bolt_memgraph_engine_bridge_sends_zero_begin() -> None:
    _require_falkordb_bolt()
    proxy = _BoltWireProxy(FALKOR_BOLT_PORT)
    sync_session: Session | None = None
    async_session: AsyncSession | None = None
    read_query = Query().return_(x=lit(1))
    write_query = Query.create().node("n", labels=[f"zz_bug663_NoBegin_{uuid.uuid4().hex[:8]}"])
    read_statement, read_parameters = _compile(read_query)
    write_statement, write_parameters = _compile(write_query)
    try:
        sync_session = Session(
            f"memgraph://{HOST}:{proxy.port}",
            dialect="falkordb",
            backend="bridge",
            read_only=True,
            pool_size=1,
        )
        async_session = AsyncSession(
            f"memgraph://{HOST}:{proxy.port}",
            dialect="falkordb",
            backend="bridge",
            read_only=True,
            pool_size=1,
        )
        compiled_read = CompiledQuery(
            statement=read_statement, parameters=read_parameters, dialect="falkordb"
        )
        compiled_write = CompiledQuery(
            statement=write_statement, parameters=write_parameters, dialect="falkordb"
        )
        assert sync_session.execute(compiled_read).records == [{"x": 1}]
        sync_stream = sync_session.stream(compiled_read)
        try:
            sync_rows: list[dict[str, object]] = []
            for batch in sync_stream:
                sync_rows.extend(batch)
            assert sync_rows == [{"x": 1}]
        finally:
            sync_stream.close()
        assert (await async_session.execute(compiled_read)).records == [{"x": 1}]
        async_stream = await async_session.stream(compiled_read)
        try:
            async_rows: list[dict[str, object]] = []
            async for batch in async_stream:
                async_rows.extend(batch)
            assert async_rows == [{"x": 1}]
        finally:
            await async_stream.close()

        with pytest.raises(ReadOnlyViolation):
            sync_session.execute(compiled_write)
        with pytest.raises(ReadOnlyViolation):
            await async_session.execute(compiled_write)
    finally:
        proxy.stop()
        if sync_session is not None:
            try:
                sync_session.close()
            except Exception:
                pass
        if async_session is not None:
            try:
                await async_session.close()
            except Exception:
                pass
    assert proxy.begin_count == 0
    assert proxy.run_count >= 4
