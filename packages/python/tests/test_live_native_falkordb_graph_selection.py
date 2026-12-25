"""Live FalkorDB checks that native sessions honor the requested graph name.

The explicit ``graph_name`` argument must win over the URI path and ``?graph=``
for sync, async and read-only native sessions.
"""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Session,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))
LABEL = "ZzNativeGraphSelectionNode"


class ZzNativeGraphSelectionNode(Node):
    __label__ = LABEL
    key: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()


def _require_falkordb() -> None:
    message = f"FalkorDB is not reachable on {HOST}:{PORT}"
    try:
        with socket.create_connection((HOST, PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _delete_graphs(*names: str) -> None:
    try:
        falkordb = pytest.importorskip("falkordb")
        client = falkordb.FalkorDB(host=HOST, port=PORT)
        for name in names:
            if not name:
                continue
            try:
                client.select_graph(name).delete()
            except Exception:
                pass
    except Exception:
        pass


def _node_count(graph_name: str) -> int:
    falkordb = pytest.importorskip("falkordb")
    graph = falkordb.FalkorDB(host=HOST, port=PORT).select_graph(graph_name)
    result = graph.query(f"MATCH (n:{LABEL}) RETURN count(n)")
    return int(result.result_set[0][0])


def _create_query(key: str) -> Query:
    return Query.create(ZzNativeGraphSelectionNode(key=key, name="created"))


def _match_query(key: str) -> Query:
    n = ZzNativeGraphSelectionNode.alias("n")
    return Query.match(n).where(n.key == key).return_(name=n.name)


@pytest.mark.parametrize(
    ("use_path", "use_query", "explicit"),
    [
        (True, False, True),
        (True, False, False),
        (False, True, False),
        (True, True, True),
    ],
)
def test_live_native_falkordb_graph_name_precedence_sync(
    use_path: bool, use_query: bool, explicit: bool
) -> None:
    _require_falkordb()
    tag = uuid.uuid4().hex[:8]
    uri_graph = f"zz_graph_sel_path_{tag}"
    query_graph = f"zz_graph_sel_query_{tag}"
    arg_graph = f"zz_graph_sel_arg_{tag}"
    if explicit:
        expected = arg_graph
    elif use_query:
        expected = query_graph
    else:
        expected = uri_graph
    others = [name for name in (uri_graph, query_graph, arg_graph) if name != expected]
    path = f"/{uri_graph}" if use_path else ""
    query = f"?graph={query_graph}" if use_query else ""
    uri = f"falkordb://{HOST}:{PORT}{path}{query}"
    session = Session(
        uri,
        dialect="falkordb",
        backend="native",
        graph_name=arg_graph if explicit else None,
        pool_size=1,
    )
    try:
        session.execute(_create_query(f"sync-{tag}"))
        assert _node_count(expected) == 1
        for other in others:
            assert _node_count(other) == 0
        assert session.execute(_match_query(f"sync-{tag}")).all() == [{"name": "created"}]
    finally:
        session.close()
        _delete_graphs(uri_graph, query_graph, arg_graph)


def test_live_native_falkordb_graph_name_read_only_sync() -> None:
    _require_falkordb()
    tag = uuid.uuid4().hex[:8]
    uri_graph = f"zz_graph_sel_ro_uri_{tag}"
    arg_graph = f"zz_graph_sel_ro_arg_{tag}"
    try:
        falkordb = pytest.importorskip("falkordb")
        client = falkordb.FalkorDB(host=HOST, port=PORT)
        client.select_graph(arg_graph).query(
            f"CREATE (:{LABEL} {{key: 'ro-{tag}', name: 'seeded'}})"
        )
        client.select_graph(uri_graph).query(
            f"CREATE (:{LABEL} {{key: 'ro-{tag}', name: 'wrong-graph'}})"
        )
    except Exception:
        _delete_graphs(uri_graph, arg_graph)
        raise
    session = Session(
        f"falkordb://{HOST}:{PORT}/{uri_graph}",
        dialect="falkordb",
        backend="native",
        graph_name=arg_graph,
        read_only=True,
        pool_size=1,
    )
    try:
        assert session.execute(_match_query(f"ro-{tag}")).all() == [{"name": "seeded"}]
    finally:
        session.close()
        _delete_graphs(uri_graph, arg_graph)


@pytest.mark.asyncio
async def test_live_native_falkordb_graph_name_async() -> None:
    _require_falkordb()
    tag = uuid.uuid4().hex[:8]
    uri_graph = f"zz_graph_sel_async_uri_{tag}"
    arg_graph = f"zz_graph_sel_async_arg_{tag}"
    session = AsyncSession(
        f"falkordb://{HOST}:{PORT}/{uri_graph}",
        dialect="falkordb",
        backend="native",
        graph_name=arg_graph,
        pool_size=1,
    )
    try:
        await session.execute(_create_query(f"async-{tag}"))
        assert _node_count(arg_graph) == 1
        assert _node_count(uri_graph) == 0
        assert (await session.execute(_match_query(f"async-{tag}"))).all() == [{"name": "created"}]
    finally:
        await session.close()
        _delete_graphs(uri_graph, arg_graph)


@pytest.mark.asyncio
async def test_live_native_falkordb_graph_name_read_only_async() -> None:
    _require_falkordb()
    tag = uuid.uuid4().hex[:8]
    uri_graph = f"zz_graph_sel_async_ro_uri_{tag}"
    arg_graph = f"zz_graph_sel_async_ro_arg_{tag}"
    try:
        falkordb = pytest.importorskip("falkordb")
        client = falkordb.FalkorDB(host=HOST, port=PORT)
        client.select_graph(arg_graph).query(
            f"CREATE (:{LABEL} {{key: 'async-ro-{tag}', name: 'seeded'}})"
        )
        client.select_graph(uri_graph).query(
            f"CREATE (:{LABEL} {{key: 'async-ro-{tag}', name: 'wrong-graph'}})"
        )
    except Exception:
        _delete_graphs(uri_graph, arg_graph)
        raise
    session = AsyncSession(
        f"falkordb://{HOST}:{PORT}/{uri_graph}",
        dialect="falkordb",
        backend="native",
        graph_name=arg_graph,
        read_only=True,
        pool_size=1,
    )
    try:
        rows = (await session.execute(_match_query(f"async-ro-{tag}"))).all()
        assert rows == [{"name": "seeded"}]
    finally:
        await session.close()
        _delete_graphs(uri_graph, arg_graph)
