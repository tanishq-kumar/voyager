"""Live FalkorDB checks that integral Point coordinates bind as floats."""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Point, Query, Session, param, prop

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))


def _require_falkordb() -> None:
    message = f"FalkorDB is not reachable on {HOST}:{PORT}"
    try:
        with socket.create_connection((HOST, PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _delete_graph(name: str) -> None:
    try:
        falkordb = pytest.importorskip("falkordb")
        falkordb.FalkorDB(host=HOST, port=PORT).select_graph(name).delete()
    except Exception:
        pass


@pytest.mark.parametrize(
    ("point", "expected"),
    [
        (Point(srid=7203, x=3.0, y=2.0), 1.5),
        (Point(latitude=1.0, longitude=3.0), 1.5),
    ],
)
def test_live_native_falkordb_point_coordinate_division(point: Point, expected: float) -> None:
    _require_falkordb()
    graph = f"zz_point_param_{uuid.uuid4().hex[:8]}"
    compiled = (
        Query()
        .with_(p=param("p"))
        .return_(v=prop("p", "longitude" if point.is_geographic else "x") / 2)
        .compile("falkordb")
    )
    try:
        for backend in ("native", "bridge"):
            session = Session(
                f"falkordb://{HOST}:{PORT}/{graph}",
                dialect="falkordb",
                backend=backend,
                pool_size=1,
            )
            try:
                row = session.execute(compiled, {"p": point}).first()
                assert row == {"v": expected}, backend
            finally:
                session.close()
    finally:
        _delete_graph(graph)
