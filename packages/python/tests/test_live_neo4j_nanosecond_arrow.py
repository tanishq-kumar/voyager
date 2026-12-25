"""Neo4j bridge nanosecond temporals keep native Arrow/Polars temporal schemas."""

from __future__ import annotations

import datetime
import os
import socket

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, lit
from voyager_ogm.expressions import FunctionExpr

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = 7687
PW = "voyagerpass123"


def _require_neo4j() -> None:
    try:
        with socket.create_connection((HOST, PORT), timeout=1.5):
            return
    except OSError:
        message = f"Neo4j is not reachable on {HOST}:{PORT}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _uri() -> str:
    return f"bolt://neo4j:{PW}@{HOST}:{PORT}"


def test_bridge_nanosecond_localtime_and_localdatetime_arrow_polars_match_native() -> None:
    """time64[ns] and timestamp[ns] schemas match across native and bridge execute/Arrow/Polars."""
    _require_neo4j()
    pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    query = Query().return_(
        lt=FunctionExpr("localtime", [lit("10:20:30.123456789")]),
        ldt=FunctionExpr("localdatetime", [lit("2026-06-15T10:20:30.123456789")]),
        dtu=FunctionExpr("datetime", [lit("2024-01-02T03:04:05.123456789+00:00[UTC]")]),
        dtz=FunctionExpr("datetime", [lit("2024-07-02T03:04:05.123456789[Europe/Berlin]")]),
        dto=FunctionExpr("datetime", [lit("2024-01-02T03:04:05.123456789+05:30")]),
        tt=FunctionExpr("time", [lit("10:20:30.123456789+02:00")]),
    )
    native = Session(_uri(), dialect="neo4j", backend="native")
    bridge = Session(_uri(), dialect="neo4j", backend="bridge")
    try:
        assert bridge.execute(query).all() == native.execute(query).all()

        native_arrow = native.execute_to_arrow(query)
        bridge_arrow = bridge.execute_to_arrow(query)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        for name in native_arrow.column_names:
            assert (
                bridge_arrow.column(name)
                .cast(native_arrow.schema.field(name).type)
                .equals(native_arrow.column(name))
            )

        native_df = native.execute_to_polars(query)
        bridge_df = bridge.execute_to_polars(query)
        assert bridge_df.schema == native_df.schema
        for name in ("lt", "ldt", "dtu", "dtz", "dto", "tt"):
            assert bridge_df[name].cast(native_df[name].dtype).equals(native_df[name])
    finally:
        native.close()
        bridge.close()


def test_bridge_historical_named_zone_nanosecond_temporals_match_native_and_official() -> None:
    """Historical named-zone nanosecond values keep the official UTC instant and native text."""
    _require_neo4j()
    pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    neo4j = pytest.importorskip("neo4j")
    query = Query().return_(
        dtz1600=FunctionExpr("datetime", [lit("1600-01-01T00:00:00.123456789[Europe/Berlin]")]),
        dtz1900=FunctionExpr("datetime", [lit("1900-01-01T00:00:00.123456789[Europe/Berlin]")]),
    )
    expected = {
        "dtz1600": (
            "1600-01-01T00:00:00.123456789+00:53:28[Europe/Berlin]",
            datetime.datetime(1599, 12, 31, 23, 6, 32, 123456, tzinfo=datetime.UTC),
        ),
        "dtz1900": (
            "1900-01-01T00:00:00.123456789+01:00[Europe/Berlin]",
            datetime.datetime(1899, 12, 31, 23, 0, 0, 123456, tzinfo=datetime.UTC),
        ),
    }
    native = Session(_uri(), dialect="neo4j", backend="native")
    bridge = Session(_uri(), dialect="neo4j", backend="bridge")
    try:
        bridge_rows = bridge.execute(query).all()
        assert bridge_rows == native.execute(query).all()
        for name, (iso_text, _utc) in expected.items():
            assert bridge_rows[0][name] == iso_text

        native_arrow = native.execute_to_arrow(query)
        bridge_arrow = bridge.execute_to_arrow(query)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        for name in native_arrow.column_names:
            assert (
                bridge_arrow.column(name)
                .cast(native_arrow.schema.field(name).type)
                .equals(native_arrow.column(name))
            )

        native_df = native.execute_to_polars(query)
        bridge_df = bridge.execute_to_polars(query)
        assert bridge_df.schema == native_df.schema
        for name in native_df.columns:
            assert bridge_df[name].cast(native_df[name].dtype).equals(native_df[name])

        compiled = query.compile("cypher")
        driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{PORT}", auth=("neo4j", PW))
        try:
            with driver.session() as official_session:
                official = official_session.run(
                    compiled.statement, compiled.parameters or {}
                ).single()
        finally:
            driver.close()
        for name, (_iso_text, expected_utc) in expected.items():
            official_utc = official[name].to_native().astimezone(datetime.UTC)
            assert official_utc == expected_utc
    finally:
        native.close()
        bridge.close()


def test_bridge_out_of_int64_nanosecond_temporals_match_native_string_fallback() -> None:
    """Values outside int64 epoch nanoseconds fall back to string with the same metadata."""
    _require_neo4j()
    pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    query = Query().return_(
        ldt1=FunctionExpr("localdatetime", [lit("0001-01-01T00:00:00.123456789")]),
        ldt1600=FunctionExpr("localdatetime", [lit("1600-01-01T00:00:00.123456789")]),
        ldt9999=FunctionExpr("localdatetime", [lit("9999-12-31T23:59:59.123456789")]),
        dtz9999=FunctionExpr("datetime", [lit("9999-12-31T23:59:59.123456789[Europe/Berlin]")]),
        dtu9999=FunctionExpr("datetime", [lit("9999-12-31T23:59:59.123456789+00:00[UTC]")]),
        dto9999=FunctionExpr("datetime", [lit("9999-12-31T23:59:59.123456789+05:30")]),
    )
    native = Session(_uri(), dialect="neo4j", backend="native")
    bridge = Session(_uri(), dialect="neo4j", backend="bridge")
    try:
        assert bridge.execute(query).all() == native.execute(query).all()

        native_arrow = native.execute_to_arrow(query)
        bridge_arrow = bridge.execute_to_arrow(query)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        assert bridge_arrow.to_pydict() == native_arrow.to_pydict()

        native_df = native.execute_to_polars(query)
        bridge_df = bridge.execute_to_polars(query)
        assert bridge_df.schema == native_df.schema
        assert bridge_df.to_dicts() == native_df.to_dicts()
    finally:
        native.close()
        bridge.close()
