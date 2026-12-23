"""Unit and live tests for PR 3 relationship descriptor overloads, cardinality, and manager helpers."""

from __future__ import annotations

import os
import socket
from collections.abc import Callable
from typing import Literal, NoReturn, cast

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    Field,
    Mapped,
    MockBridge,
    Node,
    Relationship,
    RelationshipFrom,
    RelationshipTo,
    Session,
    VoyagerError,
    export_schema,
)
from voyager_ogm.bridge import create_bridge
from voyager_ogm.models import reset_alias_counters
from voyager_ogm.relationships import _LoadedRelationshipEntry

HOST = get_test_host()


class RecordingMgrBridge(MockBridge):
    """Mock bridge that returns configured rows on query execution."""

    def __init__(self, rows: list[dict[str, object]] | None = None) -> None:
        super().__init__()
        self.rows = rows or []

    def execute(
        self, statement: str, parameters: dict[str, object] | None = None
    ) -> list[dict[str, object]]:
        super().execute(statement, parameters)
        if (" RETURN " in statement or " COLUMNS (" in statement) and self.rows:
            return list(self.rows)
        return []


class MgrKnows(Relationship, type_name="ZZ_IMPL294C_KNOWS"):
    since: Mapped[int] = Field(default=2020)
    note: Mapped[str | None] = Field(default=None)


class MgrRenamedEdge(Relationship, type_name="ZZ_IMPL294C_RENAMED_EDGE"):
    since_year: Mapped[int] = Field(name="sinceYear", default=2022)


class MgrPgqPkEdge(Relationship, type_name="ZZ_IMPL294C_PGQ_PK_EDGE"):
    edge_id: Mapped[str] = Field(primary_key=True)
    weight: Mapped[int] = Field(default=1)


class MgrPerson(Node):
    __labels__ = ["ZzImpl294cPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[MgrPerson] = RelationshipTo(
        target="MgrPerson", rel_type="ZZ_IMPL294C_KNOWS", model=MgrKnows
    )
    followers: RelationshipFrom[MgrPerson] = RelationshipFrom(
        target="MgrPerson", rel_type="ZZ_IMPL294C_KNOWS", model=MgrKnows
    )
    mentor: RelationshipTo[MgrPerson] = RelationshipTo(
        target="MgrPerson", rel_type="ZZ_IMPL294C_MENTOR", cardinality="one"
    )
    plain_friends: RelationshipTo[MgrPerson] = RelationshipTo(
        target="MgrPerson", rel_type="ZZ_IMPL294C_KNOWS"
    )
    renamed_links: RelationshipTo[MgrPerson] = RelationshipTo(
        target="MgrPerson", rel_type="ZZ_IMPL294C_RENAMED_EDGE", model=MgrRenamedEdge
    )


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def _people() -> tuple[MgrPerson, MgrPerson, MgrPerson]:
    return (
        MgrPerson(id="alice", name="Alice", age=30),
        MgrPerson(id="bob", name="Bob", age=25),
        MgrPerson(id="carol", name="Carol", age=28),
    )


# ---------------------------------------------------------------------------
# Cardinality & descriptor metadata
# ---------------------------------------------------------------------------


def test_cardinality_metadata_and_declaration() -> None:
    assert MgrPerson.friends.cardinality == "many"
    assert MgrPerson.mentor.cardinality == "one"

    default_decl = MgrPerson.friends.to_declaration()
    assert set(default_decl) == {
        "name",
        "rel_type",
        "direction",
        "target_model",
        "relationship_model",
    }
    assert "cardinality" not in default_decl

    one_decl = MgrPerson.mentor.to_declaration()
    assert one_decl["cardinality"] == "one"
    assert one_decl["rel_type"] == "ZZ_IMPL294C_MENTOR"

    schema = export_schema([MgrPerson, MgrKnows])
    person_schema = next(item for item in schema["nodes"] if item["name"] == "MgrPerson")
    mentor_attr = next(
        item for item in person_schema["relationship_attributes"] if item["name"] == "mentor"
    )
    assert mentor_attr["rel_type"] == "ZZ_IMPL294C_MENTOR"

    bad_cardinality = cast(Literal["many", "one"], "two")
    with pytest.raises(ValueError, match="cardinality must be 'many' or 'one'"):
        RelationshipTo(target=MgrPerson, rel_type="BAD", cardinality=bad_cardinality)


def test_loaded_relationships_invisible_to_values_dirty_flush_and_uow() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    assert alice.dirty_fields == {}
    assert "_loaded_relationships" not in alice._values
    assert "_loaded_relationships" not in alice._dirty_fields

    with session.unit_of_work() as uow:
        alice._set_loaded("friends", [bob])
        assert alice.friends.is_loaded is True
        assert alice.dirty_fields == {}
        assert "_loaded_relationships" not in alice._values
        assert "_loaded_relationships" not in alice._dirty_fields
        assert alice not in session._dirty_nodes
        assert session.flush() == []
        assert bridge.executed_queries == []
        assert uow.is_active is True

    assert bridge.executed_queries == []
    assert alice.friends.is_loaded is True


def test_attribute_access_performs_zero_io() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    mgr = alice.friends
    assert mgr.is_loaded is False
    assert bridge.executed_queries == []


# ---------------------------------------------------------------------------
# Lead Decision A: empty cache queries every time, populated cache hits 0 I/O
# ---------------------------------------------------------------------------


def test_empty_cache_queries_every_time_and_never_populates_sync() -> None:
    bob_row = {"id": "bob", "name": "Bob", "age": 25}
    edge_row = {
        **bob_row,
        "__voyager_rel_since": 2020,
        "__voyager_rel_note": None,
        "__voyager_rel_eid": "5:1:10",
    }
    bridge = RecordingMgrBridge([edge_row])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    assert alice.friends.is_loaded is False
    assert len(alice.friends.all()) == 1
    assert alice.friends.is_loaded is False
    assert len(alice.friends.all()) == 1
    assert alice.friends.first() is not None
    assert alice.friends.one() is not None
    assert len(alice.friends.with_edges()) == 1
    assert len(alice.friends.filter(MgrPerson.age >= 18)) == 1
    assert alice.friends.is_loaded is False
    assert len(bridge.executed_queries) == 6

    # refresh=True on an empty cache also queries and does not populate the cache
    assert len(alice.friends.all(refresh=True)) == 1
    assert alice.friends.is_loaded is False
    assert len(bridge.executed_queries) == 7


@pytest.mark.asyncio
async def test_empty_cache_queries_every_time_and_never_populates_async() -> None:
    edge_row = {
        "id": "bob",
        "name": "Bob",
        "age": 25,
        "__voyager_rel_since": 2020,
        "__voyager_rel_note": None,
        "__voyager_rel_eid": "5:1:10",
    }
    bridge = AsyncMockBridge(RecordingMgrBridge([edge_row]))
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    assert alice.friends.is_loaded is False
    assert len(await alice.friends.all()) == 1
    assert len(await alice.friends.all()) == 1
    assert await alice.friends.first() is not None
    assert await alice.friends.one() is not None
    assert len(await alice.friends.with_edges()) == 1
    assert len(await alice.friends.filter(MgrPerson.age >= 18)) == 1
    assert alice.friends.is_loaded is False
    assert len(bridge.executed_queries) == 6


def test_populated_cache_hits_and_refresh_sync() -> None:
    bridge = RecordingMgrBridge(
        [
            {
                "id": "carol",
                "name": "Carol",
                "age": 28,
                "__voyager_rel_since": 2024,
                "__voyager_rel_note": "refreshed",
                "__voyager_rel_eid": "5:1:22",
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)
    edge = MgrKnows(since=2020)

    alice._set_loaded("friends", [bob], edges=[(bob, edge)])
    assert alice.friends.is_loaded is True
    assert isinstance(alice._loaded_relationships["friends"], _LoadedRelationshipEntry)

    # Zero-query cache hits
    all_res = alice.friends.all()
    assert all_res == [bob]
    assert all_res[0] is bob
    all_res.clear()  # mutating returned shallow copy must not mutate cache
    assert alice.friends.all() == [bob]
    assert alice.friends.first() is bob
    assert alice.friends.one() is bob
    edges_res = alice.friends.with_edges()
    assert edges_res == [(bob, edge)]
    edges_res.clear()
    assert alice.friends.with_edges() == [(bob, edge)]
    assert bridge.executed_queries == []

    # .filter() always queries even when cache is populated, without replacing cache
    filtered = alice.friends.filter(MgrPerson.age >= 20)
    assert [p.id for p in filtered] == ["carol"]
    assert len(bridge.executed_queries) == 1
    assert alice.friends.all() == [bob]

    # refresh=True re-queries and replaces cache entry
    refreshed = alice.friends.all(refresh=True)
    assert [p.id for p in refreshed] == ["carol"]
    assert len(bridge.executed_queries) == 2
    assert [p.id for p in alice.friends.all()] == ["carol"]
    assert len(bridge.executed_queries) == 2

    # with_edges() after all(refresh=True) queries because edges were cleared on refresh,
    # then updates cache entry so subsequent with_edges() is 0 I/O
    refreshed_edges = alice.friends.with_edges()
    assert len(refreshed_edges) == 1
    assert refreshed_edges[0][0].id == "carol"
    assert refreshed_edges[0][1].since == 2024
    assert refreshed_edges[0][1].note == "refreshed"
    assert len(bridge.executed_queries) == 3
    assert alice.friends.with_edges() == refreshed_edges
    assert len(bridge.executed_queries) == 3

    # with_edges(refresh=True) replaces both items and edges
    refreshed_edges_2 = alice.friends.with_edges(refresh=True)
    assert len(bridge.executed_queries) == 4
    assert alice.friends.all()[0].id == "carol"
    assert alice.friends.with_edges() == refreshed_edges_2
    assert len(bridge.executed_queries) == 4


@pytest.mark.asyncio
async def test_populated_cache_hits_and_refresh_async() -> None:
    bridge = AsyncMockBridge(
        RecordingMgrBridge(
            [
                {
                    "id": "carol",
                    "name": "Carol",
                    "age": 28,
                    "__voyager_rel_since": 2024,
                    "__voyager_rel_note": "async",
                    "__voyager_rel_eid": "5:1:33",
                }
            ]
        )
    )
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)
    edge = MgrKnows(since=2021)

    alice._set_loaded("friends", [bob], edges=[(bob, edge)])
    assert alice.friends.is_loaded is True
    assert await alice.friends.all() == [bob]
    assert await alice.friends.first() is bob
    assert await alice.friends.one() is bob
    assert await alice.friends.with_edges() == [(bob, edge)]
    assert bridge.executed_queries == []

    # .filter() always queries
    filtered = await alice.friends.filter(name="Carol")
    assert [p.id for p in filtered] == ["carol"]
    assert len(bridge.executed_queries) == 1

    # refresh=True replaces cache
    refreshed = await alice.friends.with_edges(refresh=True)
    assert len(bridge.executed_queries) == 2
    assert [p.id for p, _ in refreshed] == ["carol"]
    assert await alice.friends.all() == [refreshed[0][0]]
    assert await alice.friends.with_edges() == refreshed
    assert len(bridge.executed_queries) == 2


def test_empty_list_cache_hit_sync_and_async() -> None:
    bridge = RecordingMgrBridge([{"id": "bob", "name": "Bob", "age": 25}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    alice._set_loaded("friends", [], edges=[])
    assert alice.friends.is_loaded is True
    assert alice.friends.all() == []
    assert alice.friends.first() is None
    assert alice.friends.one() is None
    assert alice.friends.with_edges() == []
    assert bridge.executed_queries == []

    # Empty items with edges=None also returns [] for with_edges() with 0 I/O
    alice._set_loaded("friends", [])
    assert alice.friends.with_edges() == []
    assert bridge.executed_queries == []


@pytest.mark.asyncio
async def test_empty_list_cache_hit_async() -> None:
    bridge = AsyncMockBridge(RecordingMgrBridge([{"id": "bob", "name": "Bob", "age": 25}]))
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    alice._set_loaded("friends", [], edges=[])
    assert alice.friends.is_loaded is True
    assert await alice.friends.all() == []
    assert await alice.friends.first() is None
    assert await alice.friends.one() is None
    assert await alice.friends.with_edges() == []
    assert bridge.executed_queries == []


def test_one_raises_schema_error_when_more_than_one_result() -> None:
    rows = [
        {"id": "bob", "name": "Bob", "age": 25},
        {"id": "carol", "name": "Carol", "age": 28},
    ]
    bridge = RecordingMgrBridge(rows)
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    session.register(alice, is_clean=True)

    # Uncached .one() > 1 raises SCHEMA_ERROR
    with pytest.raises(VoyagerError, match="Expected at most one target") as exc_info:
        alice.friends.one()
    assert exc_info.value.code == "SCHEMA_ERROR"
    assert len(bridge.executed_queries) == 1
    assert alice.friends.is_loaded is False

    # Cached .one() > 1 raises SCHEMA_ERROR with 0 I/O
    alice._set_loaded("friends", [bob, carol])
    with pytest.raises(VoyagerError, match="Expected at most one target") as cached_exc:
        alice.friends.one()
    assert cached_exc.value.code == "SCHEMA_ERROR"
    assert len(bridge.executed_queries) == 1


@pytest.mark.asyncio
async def test_async_one_raises_schema_error_when_more_than_one_result() -> None:
    rows = [
        {"id": "bob", "name": "Bob", "age": 25},
        {"id": "carol", "name": "Carol", "age": 28},
    ]
    bridge = AsyncMockBridge(RecordingMgrBridge(rows))
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    session.register(alice, is_clean=True)

    with pytest.raises(VoyagerError) as exc_info:
        await alice.friends.one()
    assert exc_info.value.code == "SCHEMA_ERROR"
    assert len(bridge.executed_queries) == 1

    alice._set_loaded("friends", [bob, carol])
    with pytest.raises(VoyagerError) as cached_exc:
        await alice.friends.one()
    assert cached_exc.value.code == "SCHEMA_ERROR"
    assert len(bridge.executed_queries) == 1


# ---------------------------------------------------------------------------
# with_edges(): validation, parallel edges, identity map, AGE decoding, aliases
# ---------------------------------------------------------------------------


def test_with_edges_requires_relationship_model() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    alice._set_loaded("plain_friends", [bob])

    with pytest.raises(VoyagerError, match="no relationship model") as exc_info:
        alice.plain_friends.with_edges()
    assert exc_info.value.code == "SCHEMA_ERROR"
    assert bridge.executed_queries == []


def test_with_edges_parallel_edges_and_rel_identity_map() -> None:
    rows = [
        {
            "id": "bob",
            "name": "Bob",
            "age": 25,
            "__voyager_rel_since": 2020,
            "__voyager_rel_note": "college",
            "__voyager_rel_eid": "5:1:10",
        },
        {
            "id": "bob",
            "name": "Bob",
            "age": 25,
            "__voyager_rel_since": 2024,
            "__voyager_rel_note": "work",
            "__voyager_rel_eid": "5:1:11",
        },
    ]
    bridge = RecordingMgrBridge(rows)
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    pairs = alice.friends.with_edges()
    assert len(pairs) == 2
    t1, e1 = pairs[0]
    t2, e2 = pairs[1]
    assert t1 is bob and t2 is bob
    assert e1 is not e2
    assert e1 != e2
    assert e1.element_id == "5:1:10"
    assert e2.element_id == "5:1:11"
    assert (e1.since, e1.note) == (2020, "college")
    assert (e2.since, e2.note) == (2024, "work")
    assert e1.dirty_fields == {}
    assert e2.dirty_fields == {}

    # Mutate e1; second uncached with_edges() preserves identity and pending edit
    e1.note = "updated"
    pairs_again = alice.friends.with_edges()
    assert pairs_again[0][1] is e1
    assert pairs_again[1][1] is e2
    assert e1.note == "updated"
    assert e1.dirty_fields == {"note": "updated"}

    stmt = bridge.executed_queries[-1][0]
    assert "elementId(" in stmt
    assert "__voyager_rel_eid" in stmt


def test_with_edges_decodes_apache_age_agtype_and_renamed_fields() -> None:
    age_rows = [
        {
            "id": '"bob"',
            "name": '"Bob"',
            "age": "25",
            "__voyager_rel_since_year": "2023",
            "__voyager_rel_eid": "1125899906842625",
        }
    ]
    bridge = RecordingMgrBridge(age_rows)
    session = Session(
        bridge=bridge, dialect="age", graph_name="zz_impl294c_g", enable_identity_map=True
    )
    alice, _, _ = _people()
    session.register(alice, is_clean=True)

    pairs = alice.renamed_links.with_edges()
    assert len(pairs) == 1
    target, edge = pairs[0]
    assert target.id == "bob"
    assert target.name == "Bob"
    assert target.age == 25
    assert isinstance(edge, MgrRenamedEdge)
    assert edge.since_year == 2023
    assert edge._raw_id == 1125899906842625
    assert edge.dirty_fields == {}

    stmt = bridge.executed_queries[-1][0]
    assert "id(" in stmt
    assert "sinceYear" in stmt
    assert "__voyager_rel_since_year" in stmt


def test_with_edges_falkordb_and_pgq_projections() -> None:
    falkor_bridge = RecordingMgrBridge(
        [
            {
                "id": "bob",
                "name": "Bob",
                "age": 25,
                "__voyager_rel_since": 2022,
                "__voyager_rel_note": None,
                "__voyager_rel_eid": 7,
            }
        ]
    )
    falkor_session = Session(
        bridge=falkor_bridge,
        dialect="falkordb",
        graph_name="zz_impl294c_fk",
        enable_identity_map=True,
    )
    alice_fk = MgrPerson(id="alice", name="Alice", age=30)
    falkor_session.register(alice_fk, is_clean=True)
    fk_pairs = alice_fk.friends.with_edges()
    assert len(fk_pairs) == 1
    assert fk_pairs[0][1]._raw_id == 7
    assert "id(" in falkor_bridge.executed_queries[-1][0]
    assert "elementId(" not in falkor_bridge.executed_queries[-1][0]

    pgq_bridge = RecordingMgrBridge(
        [
            {
                "id": "bob",
                "name": "Bob",
                "age": 25,
                "__voyager_rel_since": 2022,
                "__voyager_rel_note": None,
            }
        ]
    )
    pgq_session = Session(
        bridge=pgq_bridge, dialect="sql_pgq", graph_name="zz_impl294c_pgq", enable_identity_map=True
    )
    alice_pgq = MgrPerson(id="alice", name="Alice", age=30)
    pgq_session.register(alice_pgq, is_clean=True)
    pgq_pairs = alice_pgq.friends.with_edges()
    assert len(pgq_pairs) == 1
    assert pgq_pairs[0][1].since == 2022
    assert pgq_pairs[0][1].note is None
    assert "GRAPH_TABLE" in pgq_bridge.executed_queries[-1][0]
    assert "__voyager_rel_eid" not in pgq_bridge.executed_queries[-1][0]
    with pytest.raises(VoyagerError) as mut_exc:
        pgq_pairs[0][1].since = 2025
    assert mut_exc.value.code == "NO_ELEMENT_IDENTITY"


# ---------------------------------------------------------------------------
# Lead Decision C: Invalidation on flush, clear(), evict(), and rollback
# ---------------------------------------------------------------------------


def test_invalidation_on_connect_disconnect_flush_sync() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    for p in (alice, bob, carol):
        session.register(p, is_clean=True)

    alice._set_loaded("friends", [bob])
    alice._set_loaded("plain_friends", [bob])
    bob._set_loaded("followers", [alice])
    assert alice.friends.is_loaded is True
    assert alice.plain_friends.is_loaded is True
    assert bob.followers.is_loaded is True

    # Staging connect does not invalidate until flush()
    alice.friends.connect(carol)
    assert alice.friends.is_loaded is True

    session.flush()
    assert alice.friends.is_loaded is False
    assert alice.plain_friends.is_loaded is False
    assert carol.followers.is_loaded is False
    # bob had no edge touched by alice.friends.connect(carol), wait: bob.followers was not target of carol
    assert bob.followers.is_loaded is True

    # Disconnect invalidates both source and target matching entries on flush()
    alice._set_loaded("friends", [bob, carol])
    alice.friends.disconnect(bob)
    assert alice.friends.is_loaded is True
    session.flush()
    assert alice.friends.is_loaded is False
    assert bob.followers.is_loaded is False


@pytest.mark.asyncio
async def test_invalidation_on_connect_disconnect_flush_async() -> None:
    bridge = AsyncMockBridge(RecordingMgrBridge())
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    for p in (alice, bob, carol):
        session.register(p, is_clean=True)

    alice._set_loaded("friends", [bob])
    carol._set_loaded("followers", [])
    alice.friends.connect(carol)
    assert alice.friends.is_loaded is True
    await session.flush()
    assert alice.friends.is_loaded is False
    assert carol.followers.is_loaded is False

    alice._set_loaded("friends", [bob, carol])
    alice.friends.disconnect(bob)
    await session.flush()
    assert alice.friends.is_loaded is False


def test_invalidation_on_connect_disconnect_flush_unregistered_matching_pk_sync() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    # Hydrate bob with an element_id so _node_identity_map keys by eid while _node_pk_index keys by pk,
    # and register carol by PK only (no element_id).
    bob._element_id = "5:1:2"
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)
    session.register(carol, is_clean=True)

    alice._set_loaded("friends", [bob])
    alice._set_loaded("plain_friends", [bob])
    bob._set_loaded("followers", [alice])
    carol._set_loaded("followers", [])

    # Unregistered target with matching PK on connect + flush invalidates identity-mapped carol
    alice.friends.connect(MgrPerson(id="carol", name="Carol", age=28))
    assert carol.followers.is_loaded is True
    session.flush()
    assert alice.friends.is_loaded is False
    assert alice.plain_friends.is_loaded is False
    assert carol.followers.is_loaded is False
    assert bob.followers.is_loaded is True

    # Unregistered target with matching PK on disconnect + flush invalidates eid-keyed bob
    alice._set_loaded("friends", [bob, carol])
    alice.friends.disconnect(MgrPerson(id="bob", name="Bob", age=25))
    assert bob.followers.is_loaded is True
    session.flush()
    assert alice.friends.is_loaded is False
    assert bob.followers.is_loaded is False

    # Unregistered source with matching PK on connect + flush invalidates identity-mapped alice
    alice._set_loaded("friends", [carol])
    alice._set_loaded("plain_friends", [carol])
    alice_unreg = MgrPerson(id="alice", name="Alice", age=30)
    alice_unreg._attach_session(session)
    alice_unreg.friends.connect(MgrPerson(id="bob", name="Bob", age=25))
    session.flush()
    assert alice.friends.is_loaded is False
    assert alice.plain_friends.is_loaded is False


@pytest.mark.asyncio
async def test_invalidation_on_connect_disconnect_flush_unregistered_matching_pk_async() -> None:
    bridge = AsyncMockBridge(RecordingMgrBridge())
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    bob._element_id = "5:1:2"
    for p in (alice, bob, carol):
        session.register(p, is_clean=True)

    alice._set_loaded("friends", [bob])
    carol._set_loaded("followers", [])
    alice.friends.connect(MgrPerson(id="carol", name="Carol", age=28))
    assert carol.followers.is_loaded is True
    await session.flush()
    assert alice.friends.is_loaded is False
    assert carol.followers.is_loaded is False

    bob._set_loaded("followers", [alice])
    alice._set_loaded("friends", [bob, carol])
    alice.friends.disconnect(MgrPerson(id="bob", name="Bob", age=25))
    assert bob.followers.is_loaded is True
    await session.flush()
    assert alice.friends.is_loaded is False
    assert bob.followers.is_loaded is False

    alice._set_loaded("friends", [carol])
    alice._set_loaded("plain_friends", [carol])
    alice_unreg = MgrPerson(id="alice", name="Alice", age=30)
    alice_unreg._attach_session(session)
    alice_unreg.friends.connect(MgrPerson(id="bob", name="Bob", age=25))
    await session.flush()
    assert alice.friends.is_loaded is False
    assert alice.plain_friends.is_loaded is False


def test_invalidation_on_session_clear_and_evict() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, carol = _people()
    for p in (alice, bob, carol):
        session.register(p, is_clean=True)
    edge = MgrKnows(since=2020)
    edge._element_id = "5:1:50"
    session.register(edge, is_clean=True)

    alice._set_loaded("friends", [bob], edges=[(bob, edge)])
    carol._set_loaded("friends", [bob])
    assert alice.friends.is_loaded is True
    assert carol.friends.is_loaded is True

    # Evicting edge removes cache entries holding that edge without clearing unrelated caches
    session.evict(edge)
    assert alice.friends.is_loaded is False
    assert carol.friends.is_loaded is True

    # Evicting bob removes carol's cache entry pointing to bob and clears bob's own cache
    bob._set_loaded("followers", [carol])
    session.evict(bob)
    assert bob.followers.is_loaded is False
    assert carol.friends.is_loaded is False

    # session.clear() clears all remaining tracked nodes' caches
    alice._set_loaded("friends", [carol])
    assert alice.friends.is_loaded is True
    session.clear()
    assert alice.friends.is_loaded is False


def test_invalidation_on_rollback_sync_and_uow() -> None:
    bridge = RecordingMgrBridge([{"id": "carol", "name": "Carol", "age": 28}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    # 1. Entry populated inside rolled-back UoW must not remain after rollback
    with pytest.raises(RuntimeError, match="boom"):
        with session.unit_of_work():
            alice._set_loaded("friends", [bob])
            assert alice.friends.is_loaded is True
            raise RuntimeError("boom")
    assert alice.friends.is_loaded is False

    # 2. Entry populated before UoW and refreshed inside rolled-back UoW reverts to pre-tx entry
    alice._set_loaded("friends", [bob])
    with pytest.raises(RuntimeError, match="boom2"):
        with session.unit_of_work():
            alice.friends.all(refresh=True)
            assert [p.id for p in alice.friends.all()] == ["carol"]
            raise RuntimeError("boom2")
    assert alice.friends.is_loaded is True
    assert alice.friends.all() == [bob]

    # 3. Node created & cached inside rolled-back Transaction must not keep stale cache
    with pytest.raises(RuntimeError, match="tx-boom"):
        with session.transaction():
            dave = MgrPerson(id="dave", name="Dave", age=40)
            session.register(dave, is_clean=True)
            dave._set_loaded("friends", [bob])
            assert dave.friends.is_loaded is True
            raise RuntimeError("tx-boom")
    assert dave.friends.is_loaded is False


@pytest.mark.asyncio
async def test_invalidation_on_rollback_async_transaction() -> None:
    bridge = AsyncMockBridge(RecordingMgrBridge([{"id": "carol", "name": "Carol", "age": 28}]))
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    alice._set_loaded("friends", [bob])
    with pytest.raises(RuntimeError, match="async-boom"):
        async with session.transaction():
            await alice.friends.all(refresh=True)
            assert [p.id for p in await alice.friends.all()] == ["carol"]
            raise RuntimeError("async-boom")
    assert alice.friends.is_loaded is True
    assert await alice.friends.all() == [bob]


def test_invalidation_on_rollback_clears_save_populated_cache_sync() -> None:
    bridge = RecordingMgrBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice, bob, _ = _people()
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    # Unregistered node populated & saved inside rolled-back Transaction must clear cache
    with pytest.raises(RuntimeError, match="tx-save-boom"):
        with session.transaction():
            dave = MgrPerson(id="dave", name="Dave", age=40)
            dave._set_loaded("friends", [bob])
            dave.save(session=session)
            assert dave.friends.is_loaded is True
            raise RuntimeError("tx-save-boom")
    assert dave.friends.is_loaded is False

    # Same inside rolled-back UnitOfWork via register + flush
    with pytest.raises(RuntimeError, match="uow-save-boom"):
        with session.unit_of_work():
            eve = MgrPerson(id="eve", name="Eve", age=41)
            session.register(eve)
            eve._set_loaded("friends", [bob])
            session.flush()
            assert eve.friends.is_loaded is True
            raise RuntimeError("uow-save-boom")
    assert eve.friends.is_loaded is False

    # With enable_identity_map=False, register + flush inside rolled-back Transaction clears cache
    stateless = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)
    with pytest.raises(RuntimeError, match="stateless-tx-boom"):
        with stateless.transaction():
            frank = MgrPerson(id="frank", name="Frank", age=42)
            stateless.register(frank)
            frank._set_loaded("friends", [bob])
            stateless.flush()
            assert frank.friends.is_loaded is True
            raise RuntimeError("stateless-tx-boom")
    assert frank.friends.is_loaded is False


@pytest.mark.asyncio
async def test_invalidation_on_rollback_clears_save_populated_cache_async() -> None:
    bridge = AsyncMockBridge(RecordingMgrBridge())
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    _, bob, _ = _people()
    session.register(bob, is_clean=True)

    with pytest.raises(RuntimeError, match="async-save-boom"):
        async with session.transaction():
            dave = MgrPerson(id="dave", name="Dave", age=40)
            dave._set_loaded("friends", [bob])
            await dave.async_save(session=session)
            assert dave.friends.is_loaded is True
            raise RuntimeError("async-save-boom")
    assert dave.friends.is_loaded is False


# ---------------------------------------------------------------------------
# Live tests across Neo4j 7687, Memgraph 7688, FalkorDB 6379, AGE 5455, PG19 5456, DuckPGQ
# ---------------------------------------------------------------------------


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _skip_or_fail(reason: str) -> NoReturn:
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(reason)
    pytest.skip(reason)


class LiveImpl294cKnows(Relationship, type_name="ZZ_IMPL294C_LIVE_KNOWS"):
    since: Mapped[int] = Field(default=2020)
    role: Mapped[str | None] = Field(default=None)


class LiveImpl294cPerson(Node):
    __labels__ = ["ZzImpl294cLivePerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[LiveImpl294cPerson] = RelationshipTo(
        target="LiveImpl294cPerson",
        rel_type="ZZ_IMPL294C_LIVE_KNOWS",
        model=LiveImpl294cKnows,
    )
    mentor: RelationshipTo[LiveImpl294cPerson] = RelationshipTo(
        target="LiveImpl294cPerson",
        rel_type="ZZ_IMPL294C_LIVE_MENTOR",
        model=LiveImpl294cKnows,
        cardinality="one",
    )


def _cleanup_cypher_live(session: Session) -> None:
    if session.dialect == "age":
        graph = session.graph_name
        session.execute(
            "SELECT * FROM cypher("
            f"'{graph}', $$ MATCH (n:ZzImpl294cLivePerson) DETACH DELETE n $$"
            ") AS (deleted agtype)"
        )
    else:
        session.execute("MATCH (n:ZzImpl294cLivePerson) DETACH DELETE n")


def _exercise_cypher_live_helpers(session: Session) -> None:
    _cleanup_cypher_live(session)
    try:
        alice = LiveImpl294cPerson(id="zz_impl294c_alice", name="Alice", age=30)
        bob = LiveImpl294cPerson(id="zz_impl294c_bob", name="Bob", age=25)
        carol = LiveImpl294cPerson(id="zz_impl294c_carol", name="Carol", age=28)
        for p in (alice, bob, carol):
            session.register(p)
        session.flush()

        # Parallel edges to Bob + edge to Carol + single mentor edge to Carol
        alice.friends.connect(bob, properties={"since": 2020, "role": "college"})
        session.flush()
        alice.friends.connect(bob, properties={"since": 2024, "role": "work"})
        alice.friends.connect(carol, properties={"since": 2022, "role": "neighbor"})
        alice.mentor.connect(carol, properties={"since": 2025, "role": "advisor"})
        session.flush()

        assert alice.friends.is_loaded is False
        assert alice.mentor.is_loaded is False

        # first() and one() on uncached relationships
        first_friend = alice.friends.first()
        assert first_friend is not None
        assert first_friend.id in {"zz_impl294c_bob", "zz_impl294c_carol"}
        assert alice.friends.is_loaded is False

        with pytest.raises(VoyagerError) as exc_info:
            alice.friends.one()
        assert exc_info.value.code == "SCHEMA_ERROR"

        only_mentor = alice.mentor.one()
        assert only_mentor is not None
        assert only_mentor.id == "zz_impl294c_carol"
        assert alice.mentor.first() is only_mentor

        # with_edges() preserves parallel edges and hydrates through _rel_identity_map
        friend_edges = alice.friends.with_edges()
        assert len(friend_edges) == 3
        bob_edges = [(t, e) for t, e in friend_edges if t is bob]
        assert len(bob_edges) == 2
        e1, e2 = bob_edges[0][1], bob_edges[1][1]
        assert e1 is not e2
        assert e1 != e2
        assert {(t.id, e.since, e.role) for t, e in friend_edges} == {
            ("zz_impl294c_bob", 2020, "college"),
            ("zz_impl294c_bob", 2024, "work"),
            ("zz_impl294c_carol", 2022, "neighbor"),
        }
        # Repeated call deduplicates edge instances via _rel_identity_map
        friend_edges_2 = alice.friends.with_edges()
        by_since_1 = {e.since: e for _, e in friend_edges}
        by_since_2 = {e.since: e for _, e in friend_edges_2}
        assert by_since_1[2020] is by_since_2[2020]
        assert by_since_1[2024] is by_since_2[2024]
        assert by_since_1[2022] is by_since_2[2022]

        mentor_edges = alice.mentor.with_edges()
        assert len(mentor_edges) == 1
        assert mentor_edges[0][0] is carol
        assert (mentor_edges[0][1].since, mentor_edges[0][1].role) == (2025, "advisor")
    finally:
        _cleanup_cypher_live(session)


def _open_live_cypher_session(
    engine: str, *, age_graph_name: str = "zz_impl294c_age"
) -> tuple[Session, Callable[[], None]]:
    if engine == "neo4j":
        if not _port_open(7687):
            _skip_or_fail(f"Neo4j not reachable on {HOST}:7687")
        session = Session(
            f"bolt://neo4j:voyagerpass123@{HOST}:7687",
            dialect="cypher",
            enable_identity_map=True,
        )
        return session, session.close

    if engine == "cypher_25":
        if not _port_open(7691):
            _skip_or_fail(f"Neo4j 2026.04 not reachable on {HOST}:7691")
        session = Session(
            f"bolt://neo4j:voyagerpass123@{HOST}:7691",
            dialect="cypher_25",
            enable_identity_map=True,
        )
        return session, session.close

    if engine == "memgraph":
        if not _port_open(7688):
            _skip_or_fail(f"Memgraph not reachable on {HOST}:7688")
        session = Session(
            f"bolt://{HOST}:7688",
            dialect="cypher",
            enable_identity_map=True,
        )
        return session, session.close

    if engine == "falkordb":
        if not _port_open(6379):
            _skip_or_fail(f"FalkorDB not reachable on {HOST}:6379")
        falkordb_pkg = pytest.importorskip("falkordb")
        graph_name = "zz_impl294c_falkor"
        client = falkordb_pkg.FalkorDB(host=HOST, port=6379)
        session = Session(
            f"redis://{HOST}:6379/{graph_name}",
            dialect="falkordb",
            graph_name=graph_name,
            enable_identity_map=True,
        )

        def _close_falkor() -> None:
            session.close()
            try:
                client.select_graph(graph_name).delete()
            except Exception:
                pass

        return session, _close_falkor

    if engine == "age":
        if not _port_open(5455):
            _skip_or_fail(f"Apache AGE not reachable on {HOST}:5455")
        psycopg = pytest.importorskip("psycopg")
        graph_name = age_graph_name
        uri = f"postgresql://postgres:voyagerpass123@{HOST}:5455/voyager_graph"
        try:
            conn = psycopg.connect(uri, autocommit=True, connect_timeout=2)
        except Exception as exc:
            _skip_or_fail(f"Apache AGE connection failed on {HOST}:5455: {exc}")
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute(
                "SELECT count(*) FROM ag_catalog.ag_graph WHERE name = %s;",
                (graph_name,),
            )
            if cur.fetchone()[0] == 0:
                cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
        session = Session(
            f"age://postgres:voyagerpass123@{HOST}:5455/voyager_graph?graph_name={graph_name}",
            dialect="age",
            graph_name=graph_name,
            enable_identity_map=True,
        )

        def _close_age() -> None:
            session.close()
            try:
                with conn.cursor() as cur:
                    cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
            except Exception:
                pass
            conn.close()

        return session, _close_age

    raise AssertionError(f"Unknown engine: {engine}")


@pytest.mark.live
@pytest.mark.parametrize("engine", ["neo4j", "cypher_25", "memgraph", "falkordb", "age"])
def test_live_manager_helpers_graph_engines(engine: str) -> None:
    session, close = _open_live_cypher_session(engine)
    try:
        _exercise_cypher_live_helpers(session)
    finally:
        close()


@pytest.mark.live
def test_live_age_savepoint_rollback_manager_helpers() -> None:
    session, close = _open_live_cypher_session("age", age_graph_name="zz_impl294c_age_sp")
    try:
        _cleanup_cypher_live(session)
        alice = LiveImpl294cPerson(id="zz_impl294c_sp_alice", name="Alice", age=30)
        bob = LiveImpl294cPerson(id="zz_impl294c_sp_bob", name="Bob", age=25)
        carol = LiveImpl294cPerson(id="zz_impl294c_sp_carol", name="Carol", age=28)
        for p in (alice, bob, carol):
            session.register(p)
        session.flush()
        alice.friends.connect(bob, properties={"since": 2020, "role": "college"})
        session.flush()

        # Pre-tx cache entry
        alice._set_loaded("friends", [bob])
        assert alice.friends.is_loaded is True
        assert alice.mentor.is_loaded is False

        with pytest.raises(RuntimeError, match="outer-tx-abort"):
            with session.transaction() as tx:
                assert tx.supports_savepoints is True
                with pytest.raises(RuntimeError, match="sp-abort"):
                    with tx.savepoint("sp1"):
                        alice.friends.connect(carol, properties={"since": 2025, "role": "temp"})
                        session.flush()
                        assert alice.friends.is_loaded is False
                        assert {p.id for p in alice.friends.all()} == {
                            "zz_impl294c_sp_bob",
                            "zz_impl294c_sp_carol",
                        }
                        dave = LiveImpl294cPerson(id="zz_impl294c_sp_dave", name="Dave", age=40)
                        dave._set_loaded("friends", [bob])
                        dave.save(session=session)
                        assert dave.friends.is_loaded is True
                        raise RuntimeError("sp-abort")

                # Savepoint rollback restores pre-savepoint cache and clears in-savepoint cache
                assert alice.friends.is_loaded is True
                assert alice.friends.all() == [bob]
                assert dave.friends.is_loaded is False
                # AGE DB savepoint also rolled back the carol edge
                assert [p.id for p in alice.friends.all(refresh=True)] == ["zz_impl294c_sp_bob"]

                # Cache populated inside outer tx (not present before tx) must be cleared on outer rollback
                alice._set_loaded("mentor", [bob])
                assert alice.mentor.is_loaded is True
                raise RuntimeError("outer-tx-abort")

        assert alice.friends.is_loaded is True
        assert alice.friends.all() == [bob]
        assert alice.mentor.is_loaded is False
    finally:
        _cleanup_cypher_live(session)
        close()


@pytest.mark.live
@pytest.mark.asyncio
async def test_live_async_manager_helpers_neo4j() -> None:
    if not _port_open(7687):
        _skip_or_fail(f"Neo4j not reachable on {HOST}:7687")
    session = AsyncSession(
        f"bolt://neo4j:voyagerpass123@{HOST}:7687",
        dialect="cypher",
        enable_identity_map=True,
    )
    await session.execute("MATCH (n:ZzImpl294cLivePerson) DETACH DELETE n")
    try:
        alice = LiveImpl294cPerson(id="zz_impl294c_a_alice", name="Alice", age=30)
        bob = LiveImpl294cPerson(id="zz_impl294c_a_bob", name="Bob", age=25)
        for p in (alice, bob):
            session.register(p)
        await session.flush()

        alice.friends.connect(bob, properties={"since": 2021, "role": "peer"})
        await session.flush()

        first_friend = await alice.friends.first()
        assert first_friend is bob
        one_friend = await alice.friends.one()
        assert one_friend is bob
        edges = await alice.friends.with_edges()
        assert len(edges) == 1
        assert edges[0][0] is bob
        assert (edges[0][1].since, edges[0][1].role) == (2021, "peer")
    finally:
        await session.execute("MATCH (n:ZzImpl294cLivePerson) DETACH DELETE n")
        await session.close()


class LivePgqPerson(Node):
    __labels__ = ["ZzImpl294cPgqPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[LivePgqPerson] = RelationshipTo(
        target="LivePgqPerson",
        rel_type="ZZ_IMPL294C_PGQ_KNOWS",
        model=MgrPgqPkEdge,
    )
    mentor: RelationshipTo[LivePgqPerson] = RelationshipTo(
        target="LivePgqPerson",
        rel_type="ZZ_IMPL294C_PGQ_MENTOR",
        model=MgrPgqPkEdge,
        cardinality="one",
    )


def _assert_live_pgq_helpers(session: Session) -> None:
    alice = LivePgqPerson(id="a1", name="Alice", age=30)
    session.register(alice, is_clean=True)

    first_friend = alice.friends.first()
    assert first_friend is not None
    assert first_friend.id in {"b1", "c1"}

    with pytest.raises(VoyagerError) as exc_info:
        alice.friends.one()
    assert exc_info.value.code == "SCHEMA_ERROR"

    mentor = alice.mentor.one()
    assert mentor is not None
    assert mentor.id == "b1"
    assert alice.mentor.first() is mentor

    edges = alice.friends.with_edges()
    assert len(edges) == 2
    assert {(t.id, e.edge_id, e.weight) for t, e in edges} == {
        ("b1", "e1", 5),
        ("c1", "e2", 9),
    }
    mentor_edges = alice.mentor.with_edges()
    assert len(mentor_edges) == 1
    assert mentor_edges[0][0] is mentor
    assert (mentor_edges[0][1].edge_id, mentor_edges[0][1].weight) == ("m1", 10)


@pytest.mark.live
def test_live_postgres19_sql_pgq_manager_helpers() -> None:
    if not _port_open(5456):
        _skip_or_fail(f"PostgreSQL 19 not reachable on {HOST}:5456")
    psycopg = pytest.importorskip("psycopg")
    graph_name = "zz_impl294c_pgq_g"
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    try:
        conn = psycopg.connect(uri, autocommit=True, connect_timeout=2)
    except Exception as exc:
        _skip_or_fail(f"PostgreSQL 19 connection failed on {HOST}:5456: {exc}")

    cur = conn.cursor()
    session: Session | None = None
    try:
        cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph_name} CASCADE;")
        cur.execute(
            "DROP TABLE IF EXISTS zz_impl294c_pgq_knows CASCADE; "
            "DROP TABLE IF EXISTS zz_impl294c_pgq_mentor CASCADE; "
            "DROP TABLE IF EXISTS zz_impl294c_pgq_person CASCADE;"
        )
        cur.execute(
            "CREATE TABLE zz_impl294c_pgq_person (id TEXT PRIMARY KEY, name TEXT, age INT);"
        )
        cur.execute(
            "CREATE TABLE zz_impl294c_pgq_knows ("
            "edge_id TEXT PRIMARY KEY, "
            "src_id TEXT REFERENCES zz_impl294c_pgq_person(id), "
            "dst_id TEXT REFERENCES zz_impl294c_pgq_person(id), "
            "weight INT);"
        )
        cur.execute(
            "CREATE TABLE zz_impl294c_pgq_mentor ("
            "edge_id TEXT PRIMARY KEY, "
            "src_id TEXT REFERENCES zz_impl294c_pgq_person(id), "
            "dst_id TEXT REFERENCES zz_impl294c_pgq_person(id), "
            "weight INT);"
        )
        cur.execute(
            "INSERT INTO zz_impl294c_pgq_person VALUES "
            "('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28);"
        )
        cur.execute(
            "INSERT INTO zz_impl294c_pgq_knows VALUES ('e1', 'a1', 'b1', 5), ('e2', 'a1', 'c1', 9);"
        )
        cur.execute("INSERT INTO zz_impl294c_pgq_mentor VALUES ('m1', 'a1', 'b1', 10);")
        cur.execute(
            f"""
            CREATE PROPERTY GRAPH {graph_name}
              VERTEX TABLES (
                zz_impl294c_pgq_person LABEL "ZzImpl294cPgqPerson"
              )
              EDGE TABLES (
                zz_impl294c_pgq_knows
                  SOURCE KEY (src_id) REFERENCES zz_impl294c_pgq_person (id)
                  DESTINATION KEY (dst_id) REFERENCES zz_impl294c_pgq_person (id)
                  LABEL "ZZ_IMPL294C_PGQ_KNOWS",
                zz_impl294c_pgq_mentor
                  SOURCE KEY (src_id) REFERENCES zz_impl294c_pgq_person (id)
                  DESTINATION KEY (dst_id) REFERENCES zz_impl294c_pgq_person (id)
                  LABEL "ZZ_IMPL294C_PGQ_MENTOR"
              );
            """
        )

        session = Session(
            bridge=create_bridge(uri),
            dialect="sql_pgq",
            graph_name=graph_name,
            enable_identity_map=True,
        )
        _assert_live_pgq_helpers(session)
    finally:
        if session is not None:
            session.close()
        try:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph_name} CASCADE;")
            cur.execute(
                "DROP TABLE IF EXISTS zz_impl294c_pgq_knows CASCADE; "
                "DROP TABLE IF EXISTS zz_impl294c_pgq_mentor CASCADE; "
                "DROP TABLE IF EXISTS zz_impl294c_pgq_person CASCADE;"
            )
        except Exception:
            pass
        conn.close()


@pytest.mark.live
def test_embedded_duckpgq_manager_helpers() -> None:
    duckdb = pytest.importorskip("duckdb")
    conn = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    try:
        conn.execute("LOAD 'duckpgq';")
    except Exception as exc:
        conn.close()
        _skip_or_fail(f"DuckPGQ extension could not be loaded: {exc}")
    conn.execute("SET active_grammar_extensions = ['duckpgq'];")

    graph_name = "zz_impl294c_duck_g"
    session: Session | None = None
    try:
        conn.execute(
            "CREATE TABLE zz_impl294c_pgq_person (id VARCHAR PRIMARY KEY, name VARCHAR, age INT);"
        )
        conn.execute(
            "CREATE TABLE zz_impl294c_pgq_knows "
            "(edge_id VARCHAR, src_id VARCHAR, dst_id VARCHAR, weight INT);"
        )
        conn.execute(
            "CREATE TABLE zz_impl294c_pgq_mentor "
            "(edge_id VARCHAR, src_id VARCHAR, dst_id VARCHAR, weight INT);"
        )
        conn.execute(
            "INSERT INTO zz_impl294c_pgq_person VALUES "
            "('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28);"
        )
        conn.execute(
            "INSERT INTO zz_impl294c_pgq_knows VALUES ('e1', 'a1', 'b1', 5), ('e2', 'a1', 'c1', 9);"
        )
        conn.execute("INSERT INTO zz_impl294c_pgq_mentor VALUES ('m1', 'a1', 'b1', 10);")
        conn.execute(
            f"""
            CREATE PROPERTY GRAPH {graph_name}
              VERTEX TABLES (
                zz_impl294c_pgq_person LABEL "ZzImpl294cPgqPerson"
              )
              EDGE TABLES (
                zz_impl294c_pgq_knows
                  SOURCE KEY (src_id) REFERENCES zz_impl294c_pgq_person (id)
                  DESTINATION KEY (dst_id) REFERENCES zz_impl294c_pgq_person (id)
                  LABEL "ZZ_IMPL294C_PGQ_KNOWS",
                zz_impl294c_pgq_mentor
                  SOURCE KEY (src_id) REFERENCES zz_impl294c_pgq_person (id)
                  DESTINATION KEY (dst_id) REFERENCES zz_impl294c_pgq_person (id)
                  LABEL "ZZ_IMPL294C_PGQ_MENTOR"
              );
            """
        )
        session = Session(
            bridge=conn,
            dialect="duckpgq",
            graph_name=graph_name,
            enable_identity_map=True,
        )
        _assert_live_pgq_helpers(session)
    finally:
        if session is not None:
            session.close()
        else:
            conn.close()
