"""Apache AGE large numeric agtype values return float like the native backend.

The out-of-range numeric literal and its PostgreSQL-style ``::numeric`` cast are
AGE Cypher expression syntax that Voyager's fluent API does not lower to a
literal or cast, so this decoding check feeds the AGE statement directly to both
backends.
"""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Session, create_bridge

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = 5455
PW = "voyagerpass123"


def _require_age() -> None:
    try:
        with socket.create_connection((HOST, PORT), timeout=1.5):
            return
    except OSError:
        message = f"Apache AGE is not reachable on {HOST}:{PORT}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def test_live_age_large_numeric_matches_native() -> None:
    _require_age()
    pytest.importorskip("psycopg")
    graph_name = f"zz718_num_{uuid.uuid4().hex[:8]}"
    base_uri = f"age://postgres:{PW}@{HOST}:{PORT}/voyager_graph?graph={graph_name}"
    setup_bridge = create_bridge(f"postgresql://postgres:{PW}@{HOST}:{PORT}/voyager_graph")
    try:
        with setup_bridge.conn.cursor() as cur:
            cur.execute("SELECT ag_catalog.create_graph(%s)", (graph_name,))
    finally:
        setup_bridge.close()

    statement = (
        f"SELECT * FROM cypher('{graph_name}', $$ "
        "RETURN 9223372036854775808::numeric AS big, "
        "123456789012345678901234567890::numeric AS huge, "
        "9223372036854775807 AS max_i64, "
        "-9223372036854775808 AS min_i64 "
        "$$) AS (big agtype, huge agtype, max_i64 agtype, min_i64 agtype)"
    )
    native = Session(base_uri, backend="native")
    bridge = Session(base_uri, backend="bridge")
    try:
        native_rows = native.execute(statement).all()
        bridge_rows = bridge.execute(statement).all()
        assert bridge_rows == native_rows
        assert isinstance(bridge_rows[0]["big"], float)
        assert isinstance(bridge_rows[0]["huge"], float)
        assert bridge_rows[0]["max_i64"] == 9223372036854775807
        assert bridge_rows[0]["min_i64"] == -9223372036854775808
    finally:
        native.close()
        bridge.close()
        cleanup = create_bridge(f"postgresql://postgres:{PW}@{HOST}:{PORT}/voyager_graph")
        try:
            with cleanup.conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true)", (graph_name,))
        finally:
            cleanup.close()
