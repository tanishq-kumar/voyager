"""Live check that a `SET n:Label` mutation compiled by Voyager runs on Neo4j 5.26.

The statement under test is the multi-label, key-only bulk MERGE: the merged variable
is generated (`_zz_fid2_person_0`) and its only reference outside the MERGE pattern is
the `ON CREATE SET <var>:<extra label>` label item. `OptimizationLevel::Aggressive`
must not treat that item as dead code and prune the variable; the Aggressive text is
pinned by `crates/voyager-ogm/tests/optimizer_set_labels_tests.rs`, which asserts it is
byte-identical to the statement this test executes.

Timings are asserted against a floor so a silently unanswered connection cannot be
counted as a pass.
"""

from __future__ import annotations

import time

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Session,
)
from voyager_ogm.ingestion import create_bulk_merge_plan

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
STORAGE_LABEL = "zz_fid2_Person"
EXTRA_LABEL = "zz_fid2_Employee"
MERGED_VAR = "_zz_fid2_person_0"

EXPECTED_STATEMENT = (
    f"UNWIND $batch AS row MERGE ({MERGED_VAR}:{STORAGE_LABEL} {{id: row.id}}) "
    f"ON CREATE SET {MERGED_VAR}:{EXTRA_LABEL}"
)


class ZzFid2KeyOnlyPerson(Node):
    __labels__ = [STORAGE_LABEL, EXTRA_LABEL]

    id: Mapped[int] = Field(primary_key=True)


def _labels(session: Session, key: int) -> set[str]:
    rows = session.execute(
        f"MATCH (n:{STORAGE_LABEL}) WHERE n.id = {key} RETURN labels(n) AS labels"
    ).all()
    assert len(rows) == 1, rows
    return set(rows[0]["labels"])


@pytest.mark.skipif(
    not is_port_open(HOST, NEO4J_PORT), reason=f"Neo4j is not running on {HOST}:{NEO4J_PORT}"
)
def test_live_neo4j_key_only_multilabel_bulk_merge_relabels_on_create() -> None:
    plan = create_bulk_merge_plan(
        ZzFid2KeyOnlyPerson,
        "id",
        [{"id": 9001}, {"id": 9002}],
    )
    assert plan.statement == EXPECTED_STATEMENT, plan.statement

    started = time.monotonic()
    session = Session(f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}", dialect="cypher")
    try:
        session.execute(f"MATCH (n:{STORAGE_LABEL}) DETACH DELETE n")
        session.execute(f"MATCH (n:{EXTRA_LABEL}) DETACH DELETE n")

        result = session.run_bulk(plan)
        assert result.total_records == 2
        for key in (9001, 9002):
            assert _labels(session, key) == {STORAGE_LABEL, EXTRA_LABEL}

        # A node that already exists keeps its single label: the extra label is
        # create-only, so re-running the plan must not relabel it.
        session.execute(f"MATCH (n:{STORAGE_LABEL}) DETACH DELETE n")
        session.execute(f"CREATE (:{STORAGE_LABEL} {{id: 9001}})")
        session.run_bulk(plan)
        assert _labels(session, 9001) == {STORAGE_LABEL}
        assert _labels(session, 9002) == {STORAGE_LABEL, EXTRA_LABEL}
    finally:
        try:
            session.execute(f"MATCH (n:{STORAGE_LABEL}) DETACH DELETE n")
            session.execute(f"MATCH (n:{EXTRA_LABEL}) DETACH DELETE n")
        finally:
            session.close()

    elapsed = time.monotonic() - started
    assert elapsed > 0.005, f"live round trip finished in {elapsed:.3f}s"
