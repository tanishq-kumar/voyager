"""Live FalkorDB check that bridge and native saves match typed timedelta predicates."""

from __future__ import annotations

import datetime
import os
import socket
import uuid
from collections.abc import Iterator
from contextlib import contextmanager

import pytest
from conftest import get_test_host
from voyager_ogm import Field, Mapped, Node, Session
from voyager_ogm.bridge import FalkorDBBridge
from voyager_ogm.query import Query

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = 6379

TIMEDELTA_CASES = [
    ("zero", datetime.timedelta(0), "PT0S"),
    ("positive", datetime.timedelta(days=3, seconds=14706), "P3DT4H5M6S"),
    ("whole-negative-days", datetime.timedelta(days=-2), "-P2D"),
    ("negative-hours", datetime.timedelta(hours=-2), "P-1DT22H"),
    ("negative-microseconds", datetime.timedelta(microseconds=-1), "P-1DT23H59M59.999999S"),
]


class ZzB637Timedelta(Node):
    __label__ = "ZzB637Timedelta"

    id: Mapped[str] = Field(primary_key=True)
    du: Mapped[datetime.timedelta] = Field()


def _skip_or_fail() -> None:
    try:
        with socket.create_connection((HOST, PORT), timeout=1.5):
            return
    except OSError:
        message = f"FalkorDB is not reachable on {HOST}:{PORT}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


@contextmanager
def _session(backend: str, graph_name: str) -> Iterator[Session]:
    if backend == "bridge":
        falkordb = pytest.importorskip("falkordb")
        client = falkordb.FalkorDB(host=HOST, port=PORT)
        graph = client.select_graph(graph_name)
        session = Session(
            bridge=FalkorDBBridge(graph, graph_name=graph_name),
            dialect="falkordb",
        )
    else:
        uri = f"redis://{HOST}:{PORT}/{graph_name}"
        session = Session(
            uri,
            dialect="falkordb",
            backend="native",
            graph_name=graph_name,
            pool_size=1,
        )
    try:
        yield session
    finally:
        session.close()


def _delete_graph(graph_name: str) -> None:
    try:
        falkordb = pytest.importorskip("falkordb")
        falkordb.FalkorDB(host=HOST, port=PORT).select_graph(graph_name).delete()
    except Exception:
        pass


@pytest.mark.parametrize("backend", ["bridge", "native"])
def test_live_falkordb_timedelta_write_matches_typed_predicate(backend: str) -> None:
    """A timedelta saved through each backend matches a typed `where` predicate."""
    _skip_or_fail()
    graph_name = f"zz_b637_{backend}_{uuid.uuid4().hex[:8]}"
    try:
        with _session(backend, graph_name) as session:
            for label, value, expected_text in TIMEDELTA_CASES:
                identifier = f"zz_b637_{backend}_{label}"
                ZzB637Timedelta(id=identifier, du=value).save(session)

                stored = (
                    Query.match(ZzB637Timedelta.alias("n"))
                    .where(ZzB637Timedelta.id == identifier)
                    .return_(du=ZzB637Timedelta.du)
                    .compile("falkordb")
                )
                row = session.execute(stored).first()
                assert row is not None, label
                assert row["du"] == expected_text, label

                predicate = (
                    Query.match(ZzB637Timedelta.alias("n"))
                    .where(ZzB637Timedelta.du == value)
                    .return_(n=ZzB637Timedelta.id)
                    .compile("falkordb")
                )
                assert predicate.parameters == {"__v0": expected_text}, label
                rows = session.execute(predicate).all()
                assert [item["n"] for item in rows] == [identifier], label

                delete = (
                    Query.match(ZzB637Timedelta.alias("n"))
                    .where(ZzB637Timedelta.id == identifier)
                    .delete(ZzB637Timedelta.alias("n"))
                    .compile("falkordb")
                )
                session.execute(delete)
    finally:
        _delete_graph(graph_name)
