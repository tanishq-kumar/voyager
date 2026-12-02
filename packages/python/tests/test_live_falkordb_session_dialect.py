"""Live FalkorDB checks for default session dialect resolution (bh-b7).

A ``Session("falkordb://...")`` created without ``dialect=`` must record the
``falkordb`` dialect and stay fully usable: CRUD, bulk ingestion, aggregation,
Arrow export, streaming, and the clear compile-time ``fn.exists`` rejection.
Uses a ``zz``-prefixed graph and deletes it afterwards.
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import Field, Mapped, Node, Query, Session, fn

pytestmark = pytest.mark.live

HOST = get_test_host()
FALKORDB_PORT = 6379
PERSON_LABEL = "ZzBhB7LivePerson"
KNOWS_TYPE = "ZZ_BH_B7_LIVE_KNOWS"


class ZzBhB7LivePerson(Node):
    __label__ = PERSON_LABEL
    id: Mapped[int] = Field(primary_key=True)
    name: str
    age: int


def _tag() -> str:
    return uuid.uuid4().hex[:8]


def _exists_query() -> Query:
    p1 = ZzBhB7LivePerson.alias("p1")
    p2 = ZzBhB7LivePerson.alias("p2")
    sub = Query.match(p1).to(KNOWS_TYPE).node(p2)
    return Query.match(p1).where(fn.exists(sub)).return_(a=p1.name)


def _cleanup(graph: Any, session: Session) -> None:
    try:
        session.close()
    finally:
        try:
            graph.delete()
        except Exception:
            pass


def test_live_default_falkordb_session_round_trip() -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb: Any = pytest.importorskip("falkordb")

    tag = _tag()
    graph_name = f"zz_bh_b7_{tag}"
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)

    # No dialect=: the URI selects FalkorDB and the bridge records it.
    session = Session(f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}")
    try:
        assert session.dialect == "falkordb"
        assert session.graph_name == graph_name

        # CRUD.
        created = ZzBhB7LivePerson(id=1, name=f"ada-{tag}", age=36)
        created_ref = ZzBhB7LivePerson.alias(created.alias)
        session.execute(Query.create(created).return_(created_ref.name))
        fetched = session.execute(
            Query.match(created)
            .where(created_ref.id == 1)
            .return_(a=created_ref.name, b=created_ref.age)
        )
        assert fetched.all() == [{"a": f"ada-{tag}", "b": 36}]

        # Bulk ingestion.
        bulk_rows = [
            {"id": 2, "name": f"grace-{tag}", "age": 45},
            {"id": 3, "name": f"alan-{tag}", "age": 41},
        ]
        plan = session.bulk_create(ZzBhB7LivePerson, bulk_rows)
        assert plan.dialect == "falkordb"
        result = session.run_bulk(plan)
        assert result.total_records == 2

        # Aggregate.
        p = ZzBhB7LivePerson.alias("p")
        totals = session.execute(
            Query.match(p).return_(count=fn.count(p.id), total=fn.sum(p.age))
        ).first()
        assert totals == {"count": 3, "total": 122}

        # Arrow export.
        table = session.execute_to_arrow(
            f"MATCH (p:{PERSON_LABEL}) RETURN p.name AS name, p.age AS age ORDER BY name"
        )
        assert table.num_rows == 3
        assert table.column("name").to_pylist() == [
            f"ada-{tag}",
            f"alan-{tag}",
            f"grace-{tag}",
        ]

        # Streaming.
        with session.stream(Query.match(p).return_(a=p.id).order_by(p.id), fetch_size=2) as stream:
            streamed = [row for batch in stream for row in batch]
        assert streamed == [{"a": 1}, {"a": 2}, {"a": 3}]
        assert session.active_stream_count == 0

        # The default FalkorDB session now rejects the construct FalkorDB cannot parse.
        with pytest.raises(ValueError, match="falkordb"):
            session.execute(_exists_query())
    finally:
        _cleanup(graph, session)
