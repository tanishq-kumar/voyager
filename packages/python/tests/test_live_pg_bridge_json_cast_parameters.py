"""PostgreSQL bridge json/jsonb cast parameters keep SQL NULL and parse text like psycopg.

The explicit ``::json``/``::jsonb`` cast on a placeholder and the function-call
forms checked here are PostgreSQL expression syntax that Voyager's Cypher/AGE
query compilers do not emit, so these cases use raw SQL statements through the
bridge and native driver.
"""

from __future__ import annotations

import os
import socket
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Json, Session

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
PORTS = [("pg19", 5456), ("age", 5455)]
CASTS = ["json", "jsonb"]


def _require_port(port: int, name: str) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return
    except OSError:
        message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _official_scalar(conn: Any, statement: str, params: tuple[Any, ...]) -> Any:
    with conn.cursor() as cur:
        cur.execute(statement, params)
        row = cur.fetchone()
    return row[0] if row is not None else None


def _official_param(value: Any, *, wrapped: bool) -> Any:
    from psycopg.types.json import Jsonb

    if isinstance(value, Json):
        return Jsonb(value.value)
    return Jsonb(value) if wrapped else value


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_bridge_json_cast_null_text_and_containers_match_official(port: int, name: str) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        cases = [
            ("sql-null", None, False, None),
            ("json-object-text", '{"a": 1}', False, {"a": 1}),
            ("json-array-text", "[1, 2]", False, [1, 2]),
            ("json-string-text", '"text"', False, "text"),
            ("mapping", {"a": 1}, True, {"a": 1}),
            ("list", [1, {"a": 2}], True, [1, {"a": 2}]),
            ("json-wrapper-null", Json(None), True, None),
            ("json-wrapper-string", Json("not json"), True, "not json"),
        ]
        for cast in CASTS:
            for label, value, wrapped, expected in cases:
                official = _official_scalar(
                    conn,
                    f"SELECT %s::{cast} AS v",
                    (_official_param(value, wrapped=wrapped),),
                )
                bridge_value = bridge.execute(f"SELECT $p::{cast} AS v", {"p": value}).first()["v"]
                assert official == expected, (cast, label)
                assert bridge_value == official, (cast, label)

            for label, value, wrapped, expected_is_null in [
                ("plain-string", '{"a": 1}', False, False),
                ("sql-null", None, False, True),
                ("json-wrapper-null", Json(None), True, False),
            ]:
                official_null = _official_scalar(
                    conn,
                    f"SELECT %s::{cast} IS NULL AS v",
                    (_official_param(value, wrapped=wrapped),),
                )
                bridge_null = bridge.execute(
                    f"SELECT $p::{cast} IS NULL AS v", {"p": value}
                ).first()["v"]
                assert official_null is expected_is_null, (cast, label)
                assert bridge_null is expected_is_null, (cast, label)
    finally:
        bridge.close()
        conn.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_function_call_json_casts_match_official_for_both_backends(port: int, name: str) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    native = Session(uri, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        cases = [
            (
                "array_to_json",
                "SELECT array_to_json($p)::jsonb AS v",
                "SELECT array_to_json(%s)::jsonb AS v",
                {"p": [1, 2]},
                ([1, 2],),
                [1, 2],
            ),
            (
                "coalesce-two-arg",
                "SELECT coalesce($p, '{}')::jsonb AS v",
                "SELECT coalesce(%s, '{}')::jsonb AS v",
                {"p": '{"a": 1}'},
                ('{"a": 1}',),
                {"a": 1},
            ),
            (
                "coalesce-one-arg",
                "SELECT coalesce($p)::jsonb AS v",
                "SELECT coalesce(%s)::jsonb AS v",
                {"p": '{"a": 1}'},
                ('{"a": 1}',),
                {"a": 1},
            ),
            (
                "lower",
                "SELECT lower($p)::jsonb AS v",
                "SELECT lower(%s)::jsonb AS v",
                {"p": '{"A": 1}'},
                ('{"A": 1}',),
                {"a": 1},
            ),
            (
                "nested-function",
                "SELECT btrim(($p))::jsonb AS v",
                "SELECT btrim((%s))::jsonb AS v",
                {"p": " [1, 2] "},
                (" [1, 2] ",),
                [1, 2],
            ),
        ]
        for label, statement, official_statement, params, official_params, expected in cases:
            official = _official_scalar(conn, official_statement, official_params)
            bridge_value = bridge.execute(statement, params).first()["v"]
            native_value = native.execute(statement, params).first()["v"]
            assert official == expected, (label, official)
            assert bridge_value == official, (label, bridge_value)
            assert native_value == official, (label, native_value)
    finally:
        native.close()
        bridge.close()
        conn.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
@pytest.mark.parametrize("cast", CASTS)
def test_bridge_json_cast_invalid_text_raises_like_official(
    name: str, port: int, cast: str
) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        with pytest.raises(psycopg.errors.InvalidTextRepresentation) as official_exc:
            _official_scalar(conn, f"SELECT %s::{cast} AS v", ("not json",))
        with pytest.raises(Exception) as bridge_exc:
            bridge.execute(f"SELECT $p::{cast} AS v", {"p": "not json"}).first()
        server_message = str(official_exc.value).splitlines()[0]
        assert server_message in str(bridge_exc.value)
    finally:
        bridge.close()
        conn.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_bridge_untyped_and_non_json_casts_stay_unchanged(port: int, name: str) -> None:
    _require_port(port, name)
    psycopg = pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    conn = psycopg.connect(
        host=HOST,
        port=port,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        for cast, values in [
            ("", [None, "text", 3]),
            ("::text", [None, "text"]),
            ("::int", [None, 3]),
        ]:
            for value in values:
                statement = f"SELECT $p{cast} AS v"
                official_statement = f"SELECT %s{cast} AS v"
                official = _official_scalar(conn, official_statement, (value,))
                bridge_value = bridge.execute(statement, {"p": value}).first()["v"]
                assert bridge_value == official, (cast, value)
    finally:
        bridge.close()
        conn.close()
