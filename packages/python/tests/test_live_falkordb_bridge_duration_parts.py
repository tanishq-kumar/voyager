"""FalkorDB bridge keeps compact duration calendar months separate from days."""

from __future__ import annotations

import os
import socket
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Duration, Query, Session, fn, lit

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


def _canonical_relativedelta(value: Any) -> Duration:
    return Duration(
        months=int(getattr(value, "years", 0)) * 12 + int(getattr(value, "months", 0)),
        days=int(getattr(value, "days", 0)),
        seconds=(
            int(getattr(value, "hours", 0)) * 3600
            + int(getattr(value, "minutes", 0)) * 60
            + int(getattr(value, "seconds", 0))
        ),
        nanoseconds=int(getattr(value, "microseconds", 0)) * 1000,
    )


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("P1M2D", Duration(months=1, days=2)),
        ("P1Y2M3DT4H5M6S", Duration(months=14, days=3, seconds=14706)),
        ("P15D", Duration(days=15)),
    ],
)
def test_bridge_compact_duration_keeps_calendar_months(text: str, expected: Duration) -> None:
    _require_falkordb()
    falkordb = pytest.importorskip("falkordb")
    graph_name = f"zz_dur_{uuid.uuid4().hex[:8]}"
    compiled = Query().return_(v=fn.duration(lit(text))).compile("falkordb")
    client = falkordb.FalkorDB(host=HOST, port=PORT)
    graph = client.select_graph(graph_name)
    bridge = Session(
        f"falkordb://{HOST}:{PORT}/{graph_name}",
        dialect="falkordb",
        backend="bridge",
    )
    try:
        official_row = graph.query(compiled.statement, compiled.parameters).result_set[0][0]
        official = _canonical_relativedelta(official_row)
        bridge_row = bridge.execute(compiled).first()
        assert official == expected
        assert bridge_row is not None
        assert bridge_row["v"] == official
        assert bridge_row["v"] == expected
    finally:
        bridge.close()
        try:
            graph.delete()
        except Exception:
            pass
        finally:
            client.close()
