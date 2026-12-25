"""Closing a bridge over a shared FalkorDB client leaves the shared pool usable."""

from __future__ import annotations

import os
import socket
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, create_bridge, lit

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


def _new_client(falkordb: Any, kind: str) -> Any:
    if kind == "from_url":
        return falkordb.FalkorDB.from_url(f"redis://{HOST}:{PORT}")
    return falkordb.FalkorDB(host=HOST, port=PORT)


@pytest.mark.parametrize("kind", ["from_url", "host"])
def test_bridge_close_keeps_shared_client_pool_and_other_session_usable(kind: str) -> None:
    _require_falkordb()
    falkordb = pytest.importorskip("falkordb")
    run = uuid.uuid4().hex[:8]
    graph_a = f"zz718_shared_a_{run}"
    graph_b = f"zz718_shared_b_{run}"
    client = _new_client(falkordb, kind)
    session_a = Session(bridge=create_bridge(client, graph_name=graph_a), dialect="falkordb")
    session_b = Session(bridge=create_bridge(client, graph_name=graph_b), dialect="falkordb")
    shared_pool = client.connection.connection_pool
    borrowed = None
    try:
        assert session_b.execute(Query().return_(v=lit(2))).all() == [{"v": 2}]
        borrowed = shared_pool.get_connection()
        borrowed.send_command("PING")
        assert borrowed.read_response() == "PONG"

        session_a.close()

        assert getattr(borrowed, "is_connected", True)
        borrowed.send_command("PING")
        assert borrowed.read_response() == "PONG"
        assert session_b.execute(Query().return_(v=lit(3))).all() == [{"v": 3}]
    finally:
        if borrowed is not None:
            try:
                shared_pool.release(borrowed)
            except Exception:
                pass
        session_a.close()
        session_b.close()
        for graph_name in (graph_a, graph_b):
            try:
                client.select_graph(graph_name).delete()
            except Exception:
                pass
        client.close()
