"""Live checks that relationship navigation keeps pending edits on mapped targets.

Every fixture uses a ``zz_fix684_`` prefix and is removed before leaving. An
unreachable engine skips unless ``VOYAGER_LIVE_REQUIRED=1`` is set.
"""

from __future__ import annotations

import os
import socket
import uuid
from collections.abc import Iterator
from contextlib import contextmanager

import pytest
from conftest import get_test_host
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    RelationshipTo,
    Session,
    node,
)
from voyager_ogm.models import reset_alias_counters

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
AGE_PORT = 5455
PASSWORD = "voyagerpass123"
LABEL = "zz_fix684_Person"
REL_TYPE = "zz_fix684_KNOWS"


@node(label=LABEL)
class Fix684LivePerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[Fix684LivePerson] = RelationshipTo(
        target="Fix684LivePerson", rel_type=REL_TYPE
    )


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _require(port: int, name: str) -> None:
    if _reachable(port):
        return
    message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED", "") == "1":
        pytest.fail(message)
    pytest.skip(message)


@contextmanager
def _live_session(engine: str) -> Iterator[Session]:
    if engine == "neo4j":
        _require(NEO4J_PORT, "Neo4j")
        session = Session(
            f"bolt://neo4j:{PASSWORD}@{HOST}:{NEO4J_PORT}",
            dialect="cypher",
            backend="native",
            enable_identity_map=True,
        )
        try:
            session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            yield session
        finally:
            try:
                session.execute(f"MATCH (n:{LABEL}) DETACH DELETE n").all()
            finally:
                session.close()
        return

    assert engine == "age"
    _require(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"zz_fix684_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PASSWORD}@{HOST}:{AGE_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        session = Session(
            uri,
            dialect="age",
            graph_name=graph,
            backend="native",
            enable_identity_map=True,
        )
        try:
            yield session
        finally:
            session.close()
    finally:
        try:
            with conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        except Exception:  # pragma: no cover - best-effort cleanup
            pass
        finally:
            conn.close()


def _assert_navigation_preserves_pending_edits(session: Session) -> None:
    alice = Fix684LivePerson(id="zz_fix684_alice", name="Alice", age=30)
    bob = Fix684LivePerson(id="zz_fix684_bob", name="Bob", age=18)
    session.register(alice)
    session.register(bob)
    session.flush()
    alice.friends.connect(bob)
    session.flush()
    session.clear()

    alice_loaded = (
        session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_alice").first()
    )
    bob_loaded = (
        session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_bob").first()
    )
    assert alice_loaded is not None
    assert bob_loaded is not None
    assert session.get(Fix684LivePerson, "zz_fix684_alice") is alice_loaded
    assert session.get(Fix684LivePerson, "zz_fix684_bob") is bob_loaded

    bob_loaded.name = "Bob Edited"
    assert bob_loaded.dirty_fields == {"name": "Bob Edited"}
    friends = alice_loaded.friends.all()
    assert [friend.get("id") for friend in friends] == ["zz_fix684_bob"]
    assert friends[0] is bob_loaded
    assert bob_loaded.name == "Bob Edited"
    assert bob_loaded.dirty_fields == {"name": "Bob Edited"}
    session.flush()

    session.clear()
    reread = session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_bob").first()
    assert reread is not None
    assert reread.name == "Bob Edited"

    alice_filtered = (
        session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_alice").first()
    )
    bob_filtered = (
        session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_bob").first()
    )
    assert alice_filtered is not None
    assert bob_filtered is not None
    bob_filtered.age = 19
    filtered = alice_filtered.friends.filter(Fix684LivePerson.id == "zz_fix684_bob")
    assert [friend.get("id") for friend in filtered] == ["zz_fix684_bob"]
    assert filtered[0] is bob_filtered
    assert bob_filtered.age == 19
    assert bob_filtered.dirty_fields == {"age": 19}
    session.flush()

    session.clear()
    reread_age = (
        session.query(Fix684LivePerson).where(Fix684LivePerson.id == "zz_fix684_bob").first()
    )
    assert reread_age is not None
    assert reread_age.age == 19
    assert reread_age.name == "Bob Edited"


@pytest.mark.parametrize("engine", ["neo4j", "age"])
def test_live_navigation_preserves_pending_edits(engine: str) -> None:
    with _live_session(engine) as session:
        _assert_navigation_preserves_pending_edits(session)
