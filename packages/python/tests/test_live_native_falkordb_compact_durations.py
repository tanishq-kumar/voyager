"""Live FalkorDB checks that compact durations keep calendar months."""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Duration, Query, Session, fn, lit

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
    ("text", "expected"),
    [
        ("P1M2D", Duration(months=1, days=2)),
        ("P1M", Duration(months=1)),
        ("P33D", Duration(months=1, days=2)),
        ("P1DT2H", Duration(months=0, days=1, seconds=7200)),
        ("PT1H", Duration(months=0, days=0, seconds=3600)),
        ("P-1M", Duration(months=-1)),
        ("P-1M-2D", Duration(months=-1, days=-2)),
        ("P-1DT-2H", Duration(months=0, days=-1, seconds=-7200)),
        ("P-2D", Duration(months=0, days=-2)),
    ],
)
def test_live_native_falkordb_compact_duration_months(text: str, expected: Duration) -> None:
    _require_falkordb()
    graph = f"zz_compact_dur_{uuid.uuid4().hex[:8]}"
    compiled = Query().return_(v=fn.duration(lit(text))).compile("falkordb")
    session = Session(
        f"falkordb://{HOST}:{PORT}/{graph}",
        dialect="falkordb",
        backend="native",
        pool_size=1,
    )
    try:
        row = session.execute(compiled).first()
        assert row == {"v": expected}
    finally:
        session.close()
        _delete_graph(graph)
