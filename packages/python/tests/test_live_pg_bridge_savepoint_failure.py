"""Failed PostgreSQL bridge savepoint operations mark the transaction FAILED and recover."""

from __future__ import annotations

import os
import socket

import pytest
from conftest import get_test_host
from voyager_ogm import Session, VoyagerError

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
PORTS = [("pg19", 5456), ("age", 5455)]


def _require_port(port: int, name: str) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return
    except OSError:
        message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_failed_release_savepoint_marks_transaction_failed(name: str, port: int) -> None:
    _require_port(port, name)
    pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    session = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        tx = session.transaction()
        with pytest.raises(VoyagerError):
            tx.release_savepoint("zz_missing_savepoint")
        assert tx.state == "FAILED"
        with pytest.raises(VoyagerError):
            tx.execute("SELECT 1")
        tx.rollback()
        assert session.execute("SELECT 42 AS answer").all() == [{"answer": 42}]
    finally:
        session.close()


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_failed_savepoint_marks_transaction_failed(name: str, port: int) -> None:
    _require_port(port, name)
    pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    session = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        tx = session.transaction()
        try:
            # A reserved keyword passes the client identifier check but PostgreSQL
            # rejects the SAVEPOINT syntax and aborts the transaction server-side.
            with pytest.raises(VoyagerError):
                tx.create_savepoint("select")
            assert tx.state == "FAILED"
        finally:
            tx.rollback()
        assert session.execute("SELECT 7 AS answer").all() == [{"answer": 7}]
    finally:
        session.close()
