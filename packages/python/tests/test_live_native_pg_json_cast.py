"""Live PostgreSQL checks for explicit json/jsonb parameter casts."""

from __future__ import annotations

import os
import socket
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Json, Query, Session, VoyagerError, lit, map_

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
URI = f"postgresql://postgres:voyagerpass123@{HOST}:{PORT}/voyager_graph"

psycopg: Any = None
try:
    import psycopg
except ImportError:
    pass


def _require_postgres() -> None:
    message = f"PostgreSQL is not reachable on {HOST}:{PORT}"
    try:
        with socket.create_connection((HOST, PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _connect() -> Any:
    _require_postgres()
    if psycopg is None:
        pytest.skip("psycopg is not installed")
    return psycopg.connect(
        host=HOST,
        port=PORT,
        user="postgres",
        password="voyagerpass123",
        dbname="voyager_graph",
        autocommit=True,
    )


def test_live_native_pg_json_cast_none_stays_sql_null() -> None:
    conn = _connect()
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with conn.cursor() as cur:
            cur.execute(
                "SELECT %s::jsonb IS NULL AS is_null, %s::jsonb AS v",
                (None, None),
            )
            expected = cur.fetchone()
        row = session.execute(
            "SELECT $p::jsonb IS NULL AS is_null, $p::jsonb AS v", {"p": None}
        ).first()
        assert expected == (True, None)
        assert row == {"is_null": True, "v": None}
    finally:
        session.close()
        conn.close()


def test_live_native_pg_json_cast_plain_string_matches_official() -> None:
    conn = _connect()
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        with conn.cursor() as cur:
            assert psycopg is not None
            with pytest.raises(psycopg.Error):
                cur.execute("SELECT %s::jsonb AS v", ("hello",))
            cur.execute("SELECT %s::jsonb AS v", ('{"a": 1}',))
            expected_object = cur.fetchone()[0]

        with pytest.raises(VoyagerError) as exc_info:
            session.execute("SELECT $p::jsonb AS v", {"p": "hello"})
        status = getattr(exc_info.value, "context", {}).get("native_code")
        assert status == "22P02"

        row = session.execute("SELECT $p::jsonb AS v", {"p": '{"a": 1}'}).first()
        assert row == {"v": expected_object}
    finally:
        session.close()
        conn.close()


def test_live_native_pg_json_wrapper_still_binds_json_null() -> None:
    conn = _connect()
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        from psycopg.types.json import Jsonb

        with conn.cursor() as cur:
            cur.execute(
                "SELECT %s::jsonb IS NULL AS is_null, %s::jsonb AS v",
                (Jsonb(None), Jsonb(None)),
            )
            expected = cur.fetchone()
            cur.execute("SELECT %s::jsonb AS v", (Jsonb("text"),))
            expected_text = cur.fetchone()[0]
        row = session.execute(
            "SELECT $p::jsonb IS NULL AS is_null, $p::jsonb AS v", {"p": Json(None)}
        ).first()
        text_row = session.execute("SELECT $p::jsonb AS v", {"p": Json("text")}).first()
        assert expected == (False, None)
        assert row == {"is_null": False, "v": None}
        assert text_row == {"v": expected_text}
    finally:
        session.close()
        conn.close()


def test_live_native_pg_compiled_json_cast_string_matches_official() -> None:
    conn = _connect()
    session = Session(URI, dialect="sql_pgq", backend="native", pool_size=1)
    try:
        compiled = Query().return_(v=map_({"outer": lit({"a": 1})})).compile("sql_pgq")
        statement, bound = compiled.for_psycopg()
        with conn.cursor() as cur:
            cur.execute(statement, bound)
            expected = cur.fetchone()[0]
        row = session.execute(compiled).first()
        assert row == {"v": expected}
    finally:
        session.close()
        conn.close()
