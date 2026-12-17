"""Live tests for the FalkorDB UNION-inside-CALL guard.

Queries are built with the fluent API. The Bolt test proxies port 7689 (the
FalkorDB 4.x C engine, which reports no version) and counts RUN frames, so the
refused statement never reaches the affected server. The Redis test proxies
port 6379 (the Rust engine) and runs the query, asserting the rows returned and
that a GRAPH command reached the server. Tests skip when the database port is
unreachable unless ``VOYAGER_LIVE_REQUIRED=1``.
"""

from __future__ import annotations

import os
import socket
import threading
import time
import uuid

import pytest
from conftest import get_test_host
from test_live_falkordb_bolt import _BoltWireProxy, _require_falkordb_bolt
from voyager_ogm import Query, Session, VoyagerError, lit

pytestmark = pytest.mark.live

HOST = get_test_host()
FALKOR_BOLT_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_BOLT_PORT", "7689"))
FALKORDB_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))


def _live_required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require_port(port: int, label: str) -> None:
    if _port_open(port):
        return
    message = f"{label} is not reachable on {HOST}:{port}"
    if _live_required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    pytest.skip(message)


def _call_union() -> Query:
    first = Query().return_(v=lit(1))
    second = Query().return_(v=lit(2))
    first.union_all(second)
    return Query().call_subquery(first).return_("v")


class _RespCommandProxy:
    """Loopback TCP proxy that records RESP commands sent to FalkorDB."""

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
        self._commands: list[list[bytes]] = []
        self._conns: list[socket.socket] = []
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def record(self, args: list[bytes]) -> None:
        if not args:
            return
        with self._lock:
            self._commands.append(args)

    def commands(self) -> list[list[bytes]]:
        with self._lock:
            return [list(command) for command in self._commands]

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
        parser = _RespCommandParser(self)

        def pump(src: socket.socket, dst: socket.socket, parse: bool) -> None:
            src.settimeout(0.2)
            try:
                while not self._stop.is_set():
                    try:
                        data = src.recv(65536)
                    except TimeoutError:
                        continue
                    if not data:
                        break
                    if parse:
                        parser.feed(data)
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


class _RespCommandParser:
    """Extracts RESP array commands from a client-to-server byte stream."""

    def __init__(self, proxy: _RespCommandProxy) -> None:
        self._proxy = proxy
        self._buf = bytearray()

    def feed(self, data: bytes) -> None:
        self._buf.extend(data)
        while True:
            if not self._buf:
                return
            if self._buf[:1] != b"*":
                end = self._buf.find(b"\r\n")
                if end < 0:
                    return
                line = bytes(self._buf[:end])
                del self._buf[: end + 2]
                if line.strip():
                    self._proxy.record(line.split())
                continue
            end = self._buf.find(b"\r\n")
            if end < 0:
                return
            try:
                count = int(self._buf[1:end])
            except ValueError:
                del self._buf[:1]
                continue
            pos = end + 2
            args: list[bytes] = []
            complete = True
            for _ in range(count):
                if len(self._buf) <= pos or self._buf[pos : pos + 1] != b"$":
                    complete = False
                    break
                length_end = self._buf.find(b"\r\n", pos)
                if length_end < 0:
                    complete = False
                    break
                try:
                    length = int(self._buf[pos + 1 : length_end])
                except ValueError:
                    complete = False
                    break
                start = length_end + 2
                finish = start + length
                if len(self._buf) < finish + 2:
                    complete = False
                    break
                args.append(bytes(self._buf[start:finish]))
                pos = finish + 2
            if not complete:
                return
            del self._buf[:pos]
            self._proxy.record(args)


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_falkordb_bolt_refuses_union_in_call_before_run(backend: str) -> None:
    _require_falkordb_bolt()
    proxy = _BoltWireProxy(FALKOR_BOLT_PORT)
    started = time.perf_counter()
    session = Session(proxy.uri, dialect="falkordb", backend=backend, pool_size=1)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        error = exc_info.value
        assert error.code == "UNSUPPORTED_FEATURE", error
        text = str(error)
        assert "falkordb" in text.lower() and "4.22.6" in text, text
        assert session._server_product == "FalkorDB"
        assert proxy.run_count == 0, f"RUN frames reached affected FalkorDB: {proxy.run_count}"
    finally:
        session.close()
        proxy.stop()
    assert time.perf_counter() - started > 0.001


def _delete_graph(graph_name: str) -> None:
    try:
        falkordb = pytest.importorskip("falkordb")
        falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT).select_graph(graph_name).delete()
    except Exception:
        pass


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_falkordb_redis_runs_union_in_call(backend: str) -> None:
    _require_port(FALKORDB_PORT, "FalkorDB")
    proxy = _RespCommandProxy(FALKORDB_PORT)
    graph = f"zz_feat611_unioncall_live_{uuid.uuid4().hex[:12]}"
    uri = f"falkordb://{HOST}:{proxy.port}/{graph}"
    started = time.perf_counter()
    session = Session(uri, dialect="falkordb", backend=backend, pool_size=1)
    try:
        for _ in range(2):
            rows = session.execute(_call_union()).all()
            assert sorted(row["v"] for row in rows) == [1, 2], rows
        assert session._server_product == "FalkorDB"
        info = session.server_info()
        assert info.product == "FalkorDB"
        assert info.version is not None and info.version != "6.0.4", info
        assert info.module_version == "6.0.4", info
        assert session._server_module_version == "6.0.4"
        assert session._server_version == info.version
        graph_commands = [
            command
            for command in proxy.commands()
            if command and command[0].upper().startswith(b"GRAPH")
        ]
        assert graph_commands, "query must reach FalkorDB over the proxy"
    finally:
        session.close()
        proxy.stop()
        _delete_graph(graph)
    assert time.perf_counter() - started > 0.001


@pytest.mark.parametrize(
    "prefix",
    [
        "voyager:falkordb://",
        "voyager+native:falkordb://",
        "voyager+bridge:falkordb://",
        "voyager-drivers:falkordb://",
        "vn:falkordb://",
        "voy:falkordb://",
    ],
)
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_falkordb_prefixed_uri_forms_read_module_version(prefix: str, backend: str) -> None:
    _require_port(FALKORDB_PORT, "FalkorDB")
    graph = f"zz_feat611_unioncall_prefixed_{uuid.uuid4().hex[:12]}"
    uri = f"{prefix}{HOST}:{FALKORDB_PORT}/{graph}"
    started = time.perf_counter()
    session = Session(uri, dialect="falkordb", backend=backend, pool_size=1)
    try:
        rows = session.execute(_call_union()).all()
        assert sorted(row["v"] for row in rows) == [1, 2], rows
        info = session.server_info()
        assert info.product == "FalkorDB", info
        assert info.module_version == "6.0.4", info
        assert info.version is not None and info.version != info.module_version, info
        assert session._server_module_version == "6.0.4"
    finally:
        session.close()
        _delete_graph(graph)
    assert time.perf_counter() - started > 0.001
