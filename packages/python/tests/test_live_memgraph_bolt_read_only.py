"""Live read-only tests for Memgraph reached through a bolt:// URI.

Queries are built with the fluent API and compiled by Voyager. Each test skips
when port 7688 is unreachable; ``VOYAGER_LIVE_REQUIRED=1`` turns a skip into a
failure.
"""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Query, Session, col, fn

pytestmark = pytest.mark.live

HOST = get_test_host()
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
MEMGRAPH_BOLT_URI = f"bolt://{HOST}:{MEMGRAPH_PORT}"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _live_required() -> bool:
    value = os.environ.get("VOYAGER_LIVE_REQUIRED", "")
    return value.strip().lower() in ("1", "true", "yes")


def _require_memgraph() -> None:
    if not _port_open(MEMGRAPH_PORT):
        message = f"Memgraph is not reachable on {HOST}:{MEMGRAPH_PORT}"
        if _live_required():
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)


def _compile(query: Query) -> tuple[str, dict[str, object]]:
    compiled = query.compile("cypher")
    return compiled.statement, compiled.parameters


def _count(session: Session, label: str) -> int:
    count_query = Query.match_node("n", labels=[label]).return_(total=fn.count(col("n")))
    statement, parameters = _compile(count_query)
    records = session.execute(statement, parameters).records
    return int(records[0]["total"])


@pytest.mark.parametrize(
    ("backend", "dialect"),
    [
        ("bridge", "memgraph"),
        ("bridge", "cypher"),
        ("native", "memgraph"),
        ("native", "cypher"),
    ],
)
def test_live_memgraph_over_bolt_read_only_rejects_mutations(backend: str, dialect: str) -> None:
    _require_memgraph()
    label = f"ZzB630MemRo_{uuid.uuid4().hex[:8]}"
    create = Query.create().node("n", labels=[label])
    merge = Query.merge().node("n", labels=[label])
    update = Query.match("n", labels=[label]).set(**{"n.x": 1})
    delete = Query.match("n", labels=[label]).delete("n")
    read = Query.match_node("n", labels=[label]).return_("n")
    mutations = [("CREATE", create), ("MERGE", merge), ("SET", update), ("DELETE", delete)]

    writable = Session(MEMGRAPH_BOLT_URI, dialect="cypher", backend="bridge", pool_size=1)
    readonly = Session(
        MEMGRAPH_BOLT_URI,
        dialect=dialect,
        backend=backend,
        read_only=True,
        pool_size=1,
    )
    try:
        assert _count(writable, label) == 0
        for what, query in mutations:
            statement, parameters = _compile(query)
            before = _count(writable, label)
            with pytest.raises(Exception) as exc_info:
                readonly.execute(statement, parameters)
            error = exc_info.value
            assert (
                getattr(error, "code", None) == "READ_ONLY_VIOLATION"
                or "misaligned" in str(error).lower()
            ), f"{backend} {what}: {error}"
            assert (before, _count(writable, label)) == (0, 0), f"{backend} {what}"

        create_statement, create_parameters = _compile(create)
        before = _count(writable, label)
        with pytest.raises(Exception) as exc_info:
            stream = readonly.stream(create_statement, create_parameters, fetch_size=1)
            try:
                list(stream)
            finally:
                stream.close()
        error = exc_info.value
        assert (
            getattr(error, "code", None) == "READ_ONLY_VIOLATION"
            or "misaligned" in str(error).lower()
        ), f"{backend} stream: {error}"
        assert (before, _count(writable, label)) == (0, 0), f"{backend} stream"

        read_statement, read_parameters = _compile(read)
        assert readonly.execute(read_statement, read_parameters).records == []
        assert _count(writable, label) == 0
    finally:
        readonly.close()
        delete_statement, _ = _compile(delete)
        writable.execute(delete_statement)
        writable.close()
