"""Live checks that JSON fallback columns keep non-finite floats as tokens."""

from __future__ import annotations

import json
import math
import os
import socket

import pyarrow as pa
import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, lit

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
URI = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"


def _require_neo4j() -> None:
    message = f"Neo4j is not reachable on {HOST}:{NEO4J_PORT}"
    try:
        with socket.create_connection((HOST, NEO4J_PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _mixed_nonfinite_query() -> Query:
    return Query().return_(v=lit([1, float("nan"), float("inf"), float("-inf"), "x"]))


def test_live_native_json_fallback_preserves_nonfinite_tokens() -> None:
    _require_neo4j()
    session = Session(URI, dialect="cypher", backend="native", pool_size=1)
    try:
        compiled = _mixed_nonfinite_query().compile("cypher")
        rows = session.execute(compiled).all()
        values = rows[0]["v"]
        assert values[0] == 1 and values[4] == "x"
        assert math.isnan(values[1])
        assert values[2] == float("inf") and values[3] == float("-inf")

        table = session.execute_to_arrow(compiled)
        raw = table.column("v")[0].as_py()
        assert "NaN" in raw and "Infinity" in raw and "-Infinity" in raw
        decoded = json.loads(raw)
        assert decoded[0] == 1 and decoded[4] == "x"
        assert math.isnan(decoded[1])
        assert decoded[2] == float("inf") and decoded[3] == float("-inf")

        frame = session.execute_to_polars(compiled)
        raw_polars = frame["v"][0]
        decoded_polars = json.loads(raw_polars)
        assert math.isnan(decoded_polars[1])
        assert decoded_polars[2] == float("inf")
        assert decoded_polars[3] == float("-inf")

        stream_query = Query().unwind("batch", "v").return_(v="v")
        stream_compiled = stream_query.compile("cypher")
        with session.stream(
            stream_compiled,
            {"batch": [1, "x", float("nan"), float("inf"), float("-inf")]},
            fetch_size=2,
        ) as stream:
            table = stream.to_arrow_reader().read_all()
        assert table.schema.field("v").type == pa.string()
        assert table.to_pydict() == {"v": ["1", '"x"', "NaN", "Infinity", "-Infinity"]}
    finally:
        session.close()
