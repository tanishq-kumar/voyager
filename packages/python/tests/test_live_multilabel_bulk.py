"""Live multi-label bulk create and merge round trips."""

from __future__ import annotations

import time
import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import Field, Mapped, Node, Session

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
PERSON_LABEL = "zz_fid1_Person"
EMPLOYEE_LABEL = "zz_fid1_Employee"


class ZzIid1Person(Node):
    __labels__ = [PERSON_LABEL, EMPLOYEE_LABEL]

    id: Mapped[int] = Field(primary_key=True)
    name: str


def _labels(session: Session, key: int) -> set[str]:
    rows = session.execute(
        f"MATCH (n:{PERSON_LABEL}) WHERE n.id = {key} RETURN labels(n) AS labels"
    ).all()
    assert len(rows) == 1, rows
    return set(rows[0]["labels"])


def _exercise(uri: str, dialect: str, graph_name: str | None = None) -> float:
    started = time.monotonic()
    session = Session(uri, dialect=dialect, graph_name=graph_name)
    try:
        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
        session.execute(f"MATCH (n:{EMPLOYEE_LABEL}) DETACH DELETE n")

        created = session.run_bulk(
            session.bulk_create(
                ZzIid1Person,
                [{"id": 1, "name": "Ada"}, {"id": 2, "name": "Grace"}],
            )
        )
        assert created.total_records == 2
        for key in (1, 2):
            assert _labels(session, key) == {PERSON_LABEL, EMPLOYEE_LABEL}

        session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")

        session.execute(f"CREATE (:{PERSON_LABEL} {{id: 10, name: 'existing'}})")
        merged = session.run_bulk(
            session.bulk_upsert(
                ZzIid1Person,
                [
                    {"id": 10, "name": "updated"},
                    {"id": 11, "name": "new"},
                ],
                key_field="id",
            )
        )
        assert merged.total_records == 2

        assert _labels(session, 10) == {PERSON_LABEL}
        updated = session.execute(
            f"MATCH (n:{PERSON_LABEL}) WHERE n.id = 10 RETURN n.name AS name"
        ).first()
        assert updated == {"name": "updated"}
        assert _labels(session, 11) == {PERSON_LABEL, EMPLOYEE_LABEL}
    finally:
        try:
            session.execute(f"MATCH (n:{PERSON_LABEL}) DETACH DELETE n")
            session.execute(f"MATCH (n:{EMPLOYEE_LABEL}) DETACH DELETE n")
        finally:
            session.close()
    elapsed = time.monotonic() - started
    assert elapsed > 0.005, f"live round trip finished in {elapsed:.3f}s"
    return elapsed


@pytest.mark.skipif(
    not is_port_open(HOST, NEO4J_PORT), reason=f"Neo4j is not running on {HOST}:{NEO4J_PORT}"
)
def test_live_neo4j_multilabel_bulk_create_and_merge() -> None:
    _exercise(f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}", "cypher")


@pytest.mark.skipif(
    not is_port_open(HOST, MEMGRAPH_PORT),
    reason=f"Memgraph is not running on {HOST}:{MEMGRAPH_PORT}",
)
def test_live_memgraph_multilabel_bulk_create_and_merge() -> None:
    _exercise(f"bolt://{HOST}:{MEMGRAPH_PORT}", "cypher")


@pytest.mark.skipif(
    not is_port_open(HOST, FALKORDB_PORT),
    reason=f"FalkorDB is not running on {HOST}:{FALKORDB_PORT}",
)
def test_live_falkordb_multilabel_bulk_create_and_merge() -> None:
    falkordb: Any = pytest.importorskip("falkordb")
    graph_name = f"zz_fid1_{uuid.uuid4().hex[:8]}"
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    try:
        _exercise(f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}", "falkordb", graph_name)
    finally:
        try:
            graph.delete()
        except Exception:
            pass
