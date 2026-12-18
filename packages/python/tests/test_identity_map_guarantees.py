"""Regression tests for the documented identity-map guarantees and non-guarantees."""

from __future__ import annotations

import gc
import weakref

import pytest
from voyager_ogm import (
    Field,
    GraphNode,
    GraphRelationship,
    Mapped,
    MockBridge,
    Node,
    Query,
    Relationship,
    RelationshipTo,
    Session,
    node,
    relationship,
    selectinload,
)


@node(labels=["ZzImpl683Person"])
class GuaranteePerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[GuaranteePerson] = RelationshipTo(
        target="GuaranteePerson", rel_type="ZZ_IMPL683_KNOWS"
    )


@relationship(type_name="ZZ_IMPL683_KNOWS")
class GuaranteeKnows(Relationship):
    since: Mapped[int] = Field(default=0)


def _person_row(person_id: str, name: str, age: int, eid: str) -> dict[str, object]:
    return {
        "id": person_id,
        "name": name,
        "age": age,
        "__voyager_eid": eid,
        "__voyager_labels": ["ZzImpl683Person"],
    }


def test_identity_map_is_per_session_and_clear_drops_state() -> None:
    first = Session()
    second = Session()
    person = GuaranteePerson(id="scope1", name="Alice", age=30)
    first.register(person, is_clean=True)

    assert first.identity_map_enabled is True
    assert first.get(GuaranteePerson, "scope1") is person
    assert second.get(GuaranteePerson, "scope1") is None
    assert second._node_identity_map == {}

    first.clear()
    assert first.get(GuaranteePerson, "scope1") is None
    assert first._node_identity_map == {}
    assert first._node_pk_index == {}

    disabled = Session(enable_identity_map=False)
    assert disabled.identity_map_enabled is False
    disabled.register(GuaranteePerson(id="scope2", name="Bob", age=20), is_clean=True)
    assert disabled.get(GuaranteePerson, "scope2") is None


@pytest.mark.parametrize(
    ("dialect", "metadata", "expected_key"),
    [
        (
            "cypher",
            {"__voyager_eid": "4:1:1", "__voyager_labels": ["ZzImpl683Person"]},
            ("eid", "", "4:1:1"),
        ),
        (
            "age",
            {"__voyager_eid": 11, "__voyager_labels": ["ZzImpl683Person"]},
            ("eid", "age_graph", "11"),
        ),
        (
            "falkordb",
            {"__voyager_eid": 7, "__voyager_labels": ["ZzImpl683Person"]},
            ("pk", "", "ZzImpl683Person", "p1"),
        ),
        ("sql_pgq", {}, ("pk", "", "ZzImpl683Person", "p1")),
        ("duck_pgq", {}, ("pk", "", "ZzImpl683Person", "p1")),
        ("iso_gql", {}, ("pk", "", "ZzImpl683Person", "p1")),
    ],
)
def test_node_identity_key_per_engine(
    dialect: str,
    metadata: dict[str, object],
    expected_key: tuple[object, ...],
) -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Alice", "age": 30, **metadata}])
    session = Session(bridge=bridge, dialect=dialect)

    loaded = session.query(GuaranteePerson).first()

    assert loaded is not None
    assert session._node_identity_map[expected_key] is loaded
    graph_scope = session._graph_name or ""
    assert (graph_scope, "ZzImpl683Person", "p1") in session._node_pk_index
    assert session.get(GuaranteePerson, "p1") is loaded


def test_session_get_is_zero_io_and_requery_preserves_pending_edits() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    row = _person_row("p1", "Alice", 30, "4:1:1")
    bridge.queue_result([dict(row)])

    first = session.query(GuaranteePerson).first()

    assert first is not None
    executed = len(bridge.executed_queries)
    assert session.get(GuaranteePerson, "p1") is first
    assert session.get(GuaranteePerson, "missing") is None
    assert len(bridge.executed_queries) == executed

    first.name = "Edited"
    bridge.queue_result([dict(row)])
    second = session.query(GuaranteePerson).first()
    assert second is first
    assert second.name == "Edited"
    assert second.dirty_fields == {"name": "Edited"}


def test_raw_execute_and_hydrate_identity_map_behavior() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    graph_node = GraphNode(
        id=1,
        element_id="4:1:10",
        labels=frozenset({"ZzImpl683Person"}),
        properties={"id": "raw1", "name": "Raw", "age": 1},
    )
    graph_rel = GraphRelationship(
        id=2,
        element_id="5:1:20",
        type="ZZ_IMPL683_KNOWS",
        start_id=1,
        end_id=1,
        properties={"since": 2020},
    )
    bridge.queue_result([{"n": graph_node, "r": graph_rel}])

    row = session.execute("MATCH (n)-[r]->(m) RETURN n, r").first()

    assert row is not None
    assert row["n"] is graph_node
    assert row["r"] is graph_rel
    assert session._node_identity_map == {}
    assert session._rel_identity_map == {}

    hydrated = session.hydrate(graph_node)
    assert isinstance(hydrated, GuaranteePerson)
    assert session.get(GuaranteePerson, "raw1") is hydrated
    hydrated.name = "Edited"
    assert session.hydrate(graph_node) is hydrated
    assert hydrated.name == "Edited"

    hydrated_rel = session.hydrate(graph_rel)
    assert isinstance(hydrated_rel, GuaranteeKnows)
    assert session.hydrate(graph_rel) is hydrated_rel


def test_bound_execute_streams_and_columnar_exports_do_not_register() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")

    bridge.queue_result([{"id": "b1", "name": "Bound", "age": 2}])
    bound_result = session.query(GuaranteePerson).execute()
    assert bound_result.first() == {"id": "b1", "name": "Bound", "age": 2}
    assert session._node_identity_map == {}

    bridge.queue_result([{"id": "s1", "name": "Stream", "age": 3}])
    model_query = session.query(GuaranteePerson).query
    with session.stream(model_query, fetch_size=1) as stream:
        rows = list(stream.iter_rows())
    assert rows == [{"id": "s1", "name": "Stream", "age": 3}]
    assert session._node_identity_map == {}

    bridge.queue_result([{"id": "c1", "name": "Columnar", "age": 4}])
    frame = session.execute_to_polars(
        "MATCH (n:ZzImpl683Person) RETURN n.id AS id, n.name AS name, n.age AS age"
    )
    assert frame["id"].to_list() == ["c1"]
    assert session._node_identity_map == {}


def test_bulk_and_query_writes_do_not_populate_refresh_or_invalidate_caches() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    bridge.queue_result([_person_row("p1", "Alice", 30, "4:1:1")])
    bridge.queue_result(
        [
            {
                "__voyager_src_key": "p1",
                "id": "p2",
                "name": "Bob",
                "age": 25,
                "__voyager_dst_eid": "4:1:2",
                "__voyager_dst_labels": ["ZzImpl683Person"],
            }
        ]
    )

    alice = session.query(GuaranteePerson).options(selectinload(GuaranteePerson.friends)).all()[0]
    assert alice.friends.is_loaded is True
    assert [friend.id for friend in alice.friends.all()] == ["p2"]

    session.run_bulk(
        session.bulk_create(
            GuaranteePerson,
            [{"id": "p3", "name": "Carol", "age": 20}],
            batch_size=1,
        )
    )
    assert session.get(GuaranteePerson, "p3") is None
    assert len(session._node_identity_map) == 2
    assert alice.name == "Alice"
    assert alice.friends.is_loaded is True

    session.run_bulk(
        session.bulk_upsert(
            GuaranteePerson,
            [{"id": "p1", "name": "Bulk Alice", "age": 99}],
            key_field="id",
            batch_size=1,
        )
    )
    assert alice.name == "Alice"
    assert alice.friends.is_loaded is True

    session.execute(Query.create(GuaranteePerson(id="q1", name="Query", age=30)))
    assert session.get(GuaranteePerson, "q1") is None
    assert alice.friends.is_loaded is True

    session.execute("CREATE (:ZzImpl683Person {id: 'raw2', name: 'Raw', age: 1})")
    assert session.get(GuaranteePerson, "raw2") is None
    assert alice.friends.is_loaded is True


def test_memory_retention_is_weak_for_clean_and_strong_for_dirty_entities() -> None:
    session = Session(bridge=MockBridge(), dialect="cypher")

    def register_clean() -> None:
        clean = GuaranteePerson(id="weak1", name="Weak", age=1)
        session.register(clean, is_clean=True)

    register_clean()
    gc.collect()
    assert session.get(GuaranteePerson, "weak1") is None

    node = GuaranteePerson(id="dirty1", name="Dirty", age=1)
    session.register(node, is_clean=True)
    node.name = "Dirty Edited"
    assert node in session._dirty_nodes
    node_ref = weakref.ref(node)
    del node
    gc.collect()
    assert node_ref() is not None
    session.flush()
    gc.collect()
    assert node_ref() is None

    edge = GuaranteeKnows(since=2020)
    edge._element_id = "5:1:99"
    session.register(edge, is_clean=True)
    edge.since = 2021
    assert edge in session._dirty_rels
    edge_ref = weakref.ref(edge)
    del edge
    gc.collect()
    assert edge_ref() is not None
    session.clear()
    gc.collect()
    assert edge_ref() is None


def test_transaction_and_savepoint_snapshots_restore_identity_map_state() -> None:
    session = Session(bridge=MockBridge(), dialect="cypher")
    person = GuaranteePerson(id="tx1", name="Alice", age=30)
    session.register(person, is_clean=True)

    with pytest.raises(RuntimeError, match="boom"):
        with session.transaction():
            person.name = "Changed"
            temporary = GuaranteePerson(id="tx2", name="Temp", age=1)
            session.register(temporary, is_clean=True)
            assert session.get(GuaranteePerson, "tx2") is temporary
            raise RuntimeError("boom")

    assert person.name == "Alice"
    assert person.dirty_fields == {}
    assert session.get(GuaranteePerson, "tx2") is None

    with session.transaction() as tx:
        person.name = "Outer"
        with pytest.raises(RuntimeError, match="inner"):
            with tx.savepoint("sp"):
                inner = GuaranteePerson(id="tx3", name="Inner", age=2)
                session.register(inner, is_clean=True)
                person.name = "Inner"
                person.age = 99
                raise RuntimeError("inner")
        assert person.name == "Outer"
        assert person.age == 30
        assert session.get(GuaranteePerson, "tx3") is None

    assert person.name == "Outer"
    assert person.dirty_fields == {"name": "Outer"}
