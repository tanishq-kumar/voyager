"""FalkorDB bridge close() closes the Redis pool instead of leaking one fd per session."""

from __future__ import annotations

import gc
import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, lit

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = 6379


def _require_falkordb() -> None:
    try:
        with socket.create_connection((HOST, PORT), timeout=1.5):
            return
    except OSError:
        message = f"FalkorDB is not reachable on {HOST}:{PORT}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _fd_count() -> int:
    return len(os.listdir("/proc/self/fd"))


def test_bridge_close_does_not_leak_file_descriptors() -> None:
    _require_falkordb()
    falkordb = pytest.importorskip("falkordb")
    graph_name = f"zz718_fd_{uuid.uuid4().hex[:8]}"
    uri = f"falkordb://{HOST}:{PORT}/{graph_name}"

    # Warm up imports and driver state before measuring.
    warm = Session(uri, dialect="falkordb", backend="bridge")
    try:
        warm.execute(Query().return_(v=lit(1)))
    finally:
        warm.close()
    gc.collect()
    baseline = _fd_count()

    closed_sessions: list[Session] = []
    try:
        for _ in range(25):
            session = Session(uri, dialect="falkordb", backend="bridge")
            closed_sessions.append(session)
            try:
                assert session.execute(Query().return_(v=lit(1))).all() == [{"v": 1}]
            finally:
                session.close()
        leaked = _fd_count() - baseline
        assert leaked <= 2, f"leaked {leaked} file descriptors across 25 closed sessions"
    finally:
        client = falkordb.FalkorDB(host=HOST, port=PORT)
        try:
            client.select_graph(graph_name).delete()
        except Exception:
            pass
        finally:
            client.close()
