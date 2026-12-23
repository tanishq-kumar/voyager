"""Unit tests for element-keyed identity map, label-set binding, and relationship identity."""

from __future__ import annotations

import gc
import weakref
from typing import Any

import pytest
from voyager_ogm import (
    AmbiguousModelError,
    AsyncMockBridge,
    AsyncSession,
    Field,
    GraphNode,
    GraphRelationship,
    Mapped,
    MockBridge,
    Node,
    Query,
    Relationship,
    SchemaManager,
    SchemaValidationError,
    Session,
    VoyagerConfig,
    VoyagerError,
    load_project_config,
    reset_config,
)
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    Neo4jBoltBridge,
)
from voyager_ogm.errors import DIAGNOSTIC_CODES, ERROR_CODES
from voyager_ogm.query import _get_query_hidden_columns


class LbPerson(Node):
    __labels__ = ["ZzLbPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)


class LbEmployee(LbPerson):
    __labels__ = ["ZzLbPerson", "ZzLbEmployee"]

    role: Mapped[str | None] = Field(default=None)


class LbContractor(LbPerson):
    __labels__ = ["ZzLbPerson", "ZzLbContractor"]

    agency: Mapped[str | None] = Field(default=None)


class LbRequiredSub(LbPerson):
    __labels__ = ["ZzLbPerson", "ZzLbReqSub"]

    dept: Mapped[str] = Field()


class LbUnrelatedAdmin(Node):
    __labels__ = ["ZzLbPerson", "ZzLbAdmin"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    level: Mapped[int] = Field(default=1)


class LbNoKeyNode(Node):
    __labels__ = ["ZzLbNoKey"]

    note: Mapped[str] = Field()


class LbKnows(Relationship, type_name="ZZ_LB_KNOWS"):
    since: Mapped[int] = Field(default=2020)


class LbPgqEdge(Relationship, type_name="ZZ_LB_PGQ_EDGE"):
    edge_id: Mapped[str] = Field(primary_key=True)
    weight: Mapped[int] = Field(default=1)


class LbPgqEndpointA(Node):
    __labels__ = ["ZzLbPgqEp"]
    pid: Mapped[str] = Field(primary_key=True)


class LbPgqEndpointB(Node):
    __labels__ = ["ZzLbPgqEp"]
    pid: Mapped[str] = Field(primary_key=True)


class LbPgqEpRel(
    Relationship,
    type_name="ZZ_LB_PGQ_EP_REL",
    source_labels=["ZzLbPgqEp"],
    target_labels=["ZzLbPgqEp"],
):
    since: Mapped[int] = Field()


def test_diagnostic_codes_registered() -> None:
    for code in ("NO_ELEMENT_IDENTITY", "STALE_MODEL_BINDING", "BINDING_CONFLICT"):
        assert code in ERROR_CODES
        assert code in DIAGNOSTIC_CODES


def test_config_defaults_and_env_opt_out(monkeypatch: pytest.MonkeyPatch) -> None:
    assert VoyagerConfig().enable_identity_map is True
    assert load_project_config()["defaults"]["enable_identity_map"] is True
    assert Session().identity_map_enabled is True
    assert AsyncSession().identity_map_enabled is True

    monkeypatch.setenv("VOYAGER_IDENTITY_MAP", "false")
    reset_config()
    try:
        assert VoyagerConfig.from_env().enable_identity_map is False
        assert Session().identity_map_enabled is False
        assert AsyncSession().identity_map_enabled is False
        assert Session(enable_identity_map=True).identity_map_enabled is True
    finally:
        monkeypatch.delenv("VOYAGER_IDENTITY_MAP", raising=False)
        reset_config()
    assert Session().identity_map_enabled is True


def test_node_labels_frozenset_and_class_labels_tuple() -> None:
    unsaved = LbEmployee(id="e1", name="Ada", role="Staff")
    assert isinstance(unsaved.labels, frozenset)
    assert unsaved.labels == frozenset({"ZzLbPerson", "ZzLbEmployee"})
    assert LbEmployee.class_labels == ("ZzLbPerson", "ZzLbEmployee")
    assert unsaved.class_labels == ("ZzLbPerson", "ZzLbEmployee")
    assert LbEmployee.storage_label == "ZzLbPerson"
    assert unsaved.storage_label == "ZzLbPerson"

    gnode = GraphNode(
        id=1,
        element_id="4:1:1",
        labels=frozenset({"ZzLbPerson", "ZzLbEmployee", "Verified"}),
        properties={"id": "e1", "name": "Ada", "age": 30},
    )
    session = Session(dialect="cypher")
    hydrated = session.hydrate(gnode)
    assert type(hydrated) is LbEmployee
    assert hydrated.labels == frozenset({"ZzLbPerson", "ZzLbEmployee", "Verified"})
    assert hydrated.class_labels == ("ZzLbPerson", "ZzLbEmployee")
    assert hydrated.element_id == "4:1:1"


def test_multilabel_polymorphic_dedup_and_pk_index() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "b1",
                "name": "Bob",
                "age": 35,
                "__voyager_eid": "4:1:42",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    bridge.queue_result(
        [
            {
                "id": "b1",
                "name": "Bob",
                "age": 35,
                "role": "Lead",
                "__voyager_eid": "4:1:42",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")

    first = session.query(LbPerson).all()[0]
    assert type(first) is LbEmployee
    first.name = "Bob Edited"

    second = session.query(LbEmployee).all()[0]
    assert second is first
    assert second.name == "Bob Edited"
    assert second.dirty_fields == {"name": "Bob Edited"}
    assert session.get(LbPerson, "b1") is first
    assert session.get(LbEmployee, "b1") is first
    assert session.get(LbContractor, "b1") is None


def test_unsaved_node_promotion_to_element_id_on_hydrate() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    unsaved = LbEmployee(id="u1", name="Unsaved", role="Eng")
    session.register(unsaved)
    assert ("pk", "", "ZzLbPerson", "u1") in session._node_identity_map

    bridge.queue_result(
        [
            {
                "id": "u1",
                "name": "Other",
                "age": 20,
                "__voyager_eid": "4:1:900",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    loaded = session.query(LbPerson).all()[0]
    assert loaded is unsaved
    assert loaded.name == "Unsaved"
    assert loaded.element_id == "4:1:900"
    assert ("eid", "", "4:1:900") in session._node_identity_map
    assert ("pk", "", "ZzLbPerson", "u1") not in session._node_identity_map


def test_ambiguous_tie_raises_and_explicit_model_override_resolves() -> None:
    bridge = MockBridge()
    tie_row = {
        "id": "t1",
        "name": "Pat",
        "age": 41,
        "__voyager_eid": "4:1:77",
        "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee", "ZzLbContractor"],
    }
    bridge.queue_result([tie_row])
    session = Session(bridge=bridge, dialect="cypher")

    with pytest.raises(AmbiguousModelError) as exc_info:
        session.query(LbPerson).all()
    assert exc_info.value.code == "AMBIGUOUS_MODEL"

    bridge.queue_result([tie_row])
    overridden_base = session.query(LbPerson, model=LbPerson).all()[0]
    assert type(overridden_base) is LbPerson
    assert overridden_base.id == "t1"
    session.evict(overridden_base)

    bridge.queue_result([{**tie_row, "agency": "Acme"}])
    overridden = session.query(LbPerson, model=LbContractor).all()[0]
    assert type(overridden) is LbContractor
    assert overridden.id == "t1"
    assert overridden.agency == "Acme"

    tie_gnode = GraphNode(
        element_id="4:1:78",
        labels=frozenset({"ZzLbPerson", "ZzLbEmployee", "ZzLbContractor"}),
        properties={"id": "t2", "name": "Sam", "age": 29},
    )
    with pytest.raises(AmbiguousModelError):
        session.hydrate(tie_gnode)
    hydrated = session.hydrate(tie_gnode, model=LbEmployee)
    assert type(hydrated) is LbEmployee
    assert hydrated.id == "t2"


def test_binding_conflict_when_winner_not_subclass_of_requested_model() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "a1",
                "name": "Root",
                "age": 50,
                "__voyager_eid": "4:1:88",
                "__voyager_labels": ["ZzLbPerson", "ZzLbAdmin"],
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")
    with pytest.raises(VoyagerError) as exc_info:
        session.query(LbPerson).all()
    assert exc_info.value.code == "BINDING_CONFLICT"


def test_unmapped_graph_elements_returned_untouched_by_hydrate() -> None:
    session = Session(dialect="cypher")
    gnode = GraphNode(
        id=1, element_id="4:1:1", labels=frozenset({"ZzLbUnmapped"}), properties={"x": 1}
    )
    assert session.hydrate(gnode) is gnode

    grel = GraphRelationship(
        id=2, element_id="5:1:2", type="ZZ_LB_UNMAPPED", start_id=1, end_id=2, properties={"w": 3}
    )
    assert session.hydrate(grel) is grel


def test_relationship_identity_parallel_edges_dirty_and_no_element_identity() -> None:
    session = Session(dialect="cypher")
    gr1 = GraphRelationship(
        id=10,
        element_id="5:1:10",
        type="ZZ_LB_KNOWS",
        start_id=1,
        end_id=2,
        start_element_id="4:1:1",
        end_element_id="4:1:2",
        properties={"since": 2020},
    )
    gr2 = GraphRelationship(
        id=11,
        element_id="5:1:11",
        type="ZZ_LB_KNOWS",
        start_id=1,
        end_id=2,
        start_element_id="4:1:1",
        end_element_id="4:1:2",
        properties={"since": 2020},
    )
    r1 = session.hydrate(gr1)
    r2 = session.hydrate(gr2)
    r1_dup = session.hydrate(gr1)

    assert isinstance(r1, LbKnows)
    assert isinstance(r2, LbKnows)
    assert r1 is r1_dup
    assert r1 is not r2
    assert r1 != r2
    assert len({r1, r2, r1_dup}) == 2
    assert r1.element_id == "5:1:10"
    assert r1.start_element_id == "4:1:1"
    assert r1.end_element_id == "4:1:2"
    assert r1.dirty_fields == {}

    r1.since = 2021
    assert r1.dirty_fields == {"since": 2021}
    assert r1 in session._dirty_rels

    # Edge without element identity or primary_key=True cannot be registered or mutated
    no_id_rel = LbKnows(since=2022)
    with pytest.raises(VoyagerError) as reg_exc:
        session.register(no_id_rel)
    assert reg_exc.value.code == "NO_ELEMENT_IDENTITY"

    pgq_session = Session(dialect="sql_pgq")
    untracked_pgq_rel = pgq_session.hydrate(
        GraphRelationship(type="ZZ_LB_KNOWS", properties={"since": 2023}),
        model=LbKnows,
    )
    assert isinstance(untracked_pgq_rel, LbKnows)
    assert untracked_pgq_rel.since == 2023
    with pytest.raises(VoyagerError) as mut_exc:
        untracked_pgq_rel.since = 2024
    assert mut_exc.value.code == "NO_ELEMENT_IDENTITY"

    # PGQ edge WITH declared primary_key=True IS tracked and mutable
    pgq_edge = pgq_session.hydrate(
        GraphRelationship(type="ZZ_LB_PGQ_EDGE", properties={"edge_id": "e1", "weight": 5}),
        model=LbPgqEdge,
    )
    assert isinstance(pgq_edge, LbPgqEdge)
    pgq_edge.weight = 9
    assert pgq_edge.dirty_fields == {"weight": 9}
    assert ("pk", "", "ZZ_LB_PGQ_EDGE", "e1") in pgq_session._rel_identity_map


def test_falkordb_pk_first_and_raw_id_stale_hit_and_delete_eviction() -> None:
    session = Session(dialect="falkordb", graph_name="fb_g")

    # 1. PK-bearing node keys by ("pk", graph, storage_label, pk), NEVER raw id
    gnode_pk = GraphNode(
        id=0,
        labels=frozenset({"ZzLbPerson"}),
        properties={"id": "p1", "name": "Alice", "age": 30},
    )
    alice = session.hydrate(gnode_pk)
    assert type(alice) is LbPerson
    assert ("pk", "fb_g", "ZzLbPerson", "p1") in session._node_identity_map
    assert ("eid", "fb_g", "0") not in session._node_identity_map

    # Reused raw id=0 for a different PK on FalkorDB never collides with Alice
    gnode_pk2 = GraphNode(
        id=0,
        labels=frozenset({"ZzLbPerson"}),
        properties={"id": "p2", "name": "Bob", "age": 25},
    )
    bob = session.hydrate(gnode_pk2)
    assert bob is not alice
    assert alice.name == "Alice"
    assert bob.name == "Bob"

    # 2. PK-less model uses raw id fallback and evicts stale hit when labels/model mismatch
    nokey = session.hydrate(
        GraphNode(id=7, labels=frozenset({"ZzLbNoKey"}), properties={"note": "first"})
    )
    assert type(nokey) is LbNoKeyNode
    assert ("eid", "fb_g", "7") in session._node_identity_map

    # Another PK-less/different-label node reuses raw id 7 -> evicts stale entry
    stale_replacement = session.hydrate(
        GraphNode(
            id=7,
            labels=frozenset({"ZzLbPerson"}),
            properties={"id": "p7", "name": "Fresh", "age": 10},
        )
    )
    assert stale_replacement is not nokey
    assert type(stale_replacement) is LbPerson

    # 3. Relationship raw-id stale hit eviction when endpoints change
    r_old = session.hydrate(
        GraphRelationship(
            id=0, type="ZZ_LB_KNOWS", start_id=1, end_id=2, properties={"since": 2020}
        )
    )
    assert ("eid", "fb_g", "0") in session._rel_identity_map
    r_reused = session.hydrate(
        GraphRelationship(
            id=0, type="ZZ_LB_KNOWS", start_id=3, end_id=4, properties={"since": 2025}
        )
    )
    assert r_reused is not r_old
    assert r_reused.since == 2025

    # 4. Delete eviction removes keys immediately
    session.evict(bob)
    assert session.get(LbPerson, "p2") is None
    assert ("pk", "fb_g", "ZzLbPerson", "p2") not in session._node_identity_map
    session.evict(r_reused)
    assert ("eid", "fb_g", "0") not in session._rel_identity_map


def test_stale_model_binding_on_flush_and_save() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    gnode = GraphNode(
        element_id="4:1:55",
        labels=frozenset({"ZzLbPerson", "ZzLbEmployee"}),
        properties={"id": "e55", "name": "Ada", "age": 30},
    )
    emp = session.hydrate(gnode)
    assert type(emp) is LbEmployee
    emp.name = "Ada Updated"

    # Server lost :ZzLbEmployee label (re-read as plain :ZzLbPerson)
    bridge.queue_result(
        [
            {
                "id": "e55",
                "name": "Ada",
                "age": 30,
                "__voyager_eid": "4:1:55",
                "__voyager_labels": ["ZzLbPerson"],
            }
        ]
    )
    reloaded = session.query(LbPerson).all()[0]
    assert reloaded is emp
    assert emp.labels == frozenset({"ZzLbPerson"})

    with pytest.raises(VoyagerError) as flush_exc:
        session.flush()
    assert flush_exc.value.code == "STALE_MODEL_BINDING"

    with pytest.raises(VoyagerError) as save_exc:
        emp.save()
    assert save_exc.value.code == "STALE_MODEL_BINDING"


def test_multilabel_flush_preserves_secondary_labels() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    emp = LbEmployee(id="m1", name="Grace", role="Architect")
    session.register(emp)
    session.flush()
    stmt, _ = bridge.executed_queries[-1]
    assert "MERGE (_zzlbperson_0:ZzLbPerson {id: row.id})" in stmt
    assert "ON CREATE SET _zzlbperson_0:ZzLbEmployee" in stmt


def test_schema_pgq_endpoint_discovery_uses_resolve_signature() -> None:
    with pytest.raises(AmbiguousModelError) as exc_info:
        SchemaManager.generate_pgq_ddl("zz_lb_pgq", LbPgqEpRel)
    assert exc_info.value.code == "AMBIGUOUS_MODEL"


def test_unit_of_work_rollback_restores_hybrid_identity_maps() -> None:
    session = Session(dialect="cypher")
    emp = LbEmployee(id="uow1", name="Alice", role="Eng")
    session.register(emp, is_clean=True)

    rel = session.hydrate(
        GraphRelationship(
            element_id="5:1:500",
            type="ZZ_LB_KNOWS",
            start_id=1,
            end_id=2,
            properties={"since": 2020},
        )
    )
    assert isinstance(rel, LbKnows)

    with pytest.raises(RuntimeError, match="abort"):
        with session.unit_of_work():
            emp.name = "Changed"
            rel.since = 2025
            temp = LbPerson(id="uow2", name="Temp")
            session.register(temp)
            raise RuntimeError("abort")

    assert emp.name == "Alice"
    assert emp.dirty_fields == {}
    assert rel.since == 2020
    assert rel.dirty_fields == {}
    assert session.get(LbPerson, "uow2") is None
    assert emp not in session._dirty_nodes
    assert rel not in session._dirty_rels
    gc.collect()


def test_polymorphic_query_projects_and_populates_required_and_optional_subclass_fields() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "p1",
                "name": "Alice",
                "age": 30,
                "role": None,
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:1",
                "__voyager_labels": ["ZzLbPerson"],
            },
            {
                "id": "e1",
                "name": "Bob",
                "age": 35,
                "role": "Lead",
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:2",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            },
            {
                "id": "r1",
                "name": "Sue",
                "age": 28,
                "role": None,
                "agency": None,
                "dept": "Engineering",
                "__voyager_eid": "4:1:3",
                "__voyager_labels": ["ZzLbPerson", "ZzLbReqSub"],
            },
        ]
    )
    bridge.queue_result(
        [
            {
                "id": "e1",
                "name": "Bob",
                "age": 35,
                "role": "Lead",
                "__voyager_eid": "4:1:2",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")
    comp = session.query(LbPerson).query.compile("cypher")
    assert "lbperson.role AS role" in comp.statement
    assert "lbperson.dept AS dept" in comp.statement
    assert "lbperson.agency AS agency" in comp.statement
    assert [c.alias or c.name for c in comp.columns] == [
        "id",
        "name",
        "age",
        "role",
        "agency",
        "dept",
    ]

    rows = session.query(LbPerson).all()
    assert [type(r) for r in rows] == [LbPerson, LbEmployee, LbRequiredSub]
    assert isinstance(rows[1], LbEmployee)
    assert rows[1].role == "Lead"
    assert isinstance(rows[2], LbRequiredSub)
    assert rows[2].dept == "Engineering"

    emp_again = session.query(LbEmployee).all()[0]
    assert emp_again is rows[1]
    assert emp_again.role == "Lead"

    # Required subclass field missing in DB still raises SchemaValidationError
    bridge.queue_result(
        [
            {
                "id": "r_missing",
                "name": "NoDept",
                "age": 22,
                "role": None,
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:4",
                "__voyager_labels": ["ZzLbPerson", "ZzLbReqSub"],
            }
        ]
    )
    with pytest.raises(SchemaValidationError) as missing_req:
        session.query(LbPerson).all()
    assert missing_req.value.code == "SCHEMA_VALIDATION_ERROR"
    assert "dept" in str(missing_req.value)

    # Non-metadata dialects (sql_pgq, duck_pgq, iso_gql) project only Base and stay Base
    for dial in ("sql_pgq", "duck_pgq", "iso_gql"):
        pgq_session = Session(dialect=dial, graph_name="g")
        pgq_comp = pgq_session.query(LbPerson).query.compile(dial, graph_name="g")
        assert [c.alias or c.name for c in pgq_comp.columns] == ["id", "name", "age"]
        assert "role" not in pgq_comp.statement
        assert "dept" not in pgq_comp.statement


def test_pk_index_does_not_collapse_distinct_element_ids() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "dup",
                "name": "First",
                "age": 20,
                "role": None,
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:100",
                "__voyager_labels": ["ZzLbPerson"],
            },
            {
                "id": "dup",
                "name": "Second",
                "age": 30,
                "role": None,
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:200",
                "__voyager_labels": ["ZzLbPerson"],
            },
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")
    rows = session.query(LbPerson).all()
    assert len(rows) == 2
    assert rows[0] is not rows[1]
    assert rows[0].element_id == "4:1:100"
    assert rows[1].element_id == "4:1:200"
    assert rows[0].name == "First"
    assert rows[1].name == "Second"
    assert ("eid", "", "4:1:100") in session._node_identity_map
    assert ("eid", "", "4:1:200") in session._node_identity_map


def test_node_save_discards_dirty_node_for_gc() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    node = LbPerson(id="gc1", name="Before", age=20)
    session.register(node, is_clean=True)
    node.name = "After"
    assert node in session._dirty_nodes
    node.save()
    assert node not in session._dirty_nodes
    ref = weakref.ref(node)
    del node
    gc.collect()
    assert ref() is None


def test_internal_metadata_columns_hidden_from_all_user_surfaces() -> None:
    bridge = MockBridge()
    visible_row = {"id": "h1", "name": "Ada", "age": 36}
    sample_row = {
        **visible_row,
        "__voyager_eid": "4:1:1",
        "__voyager_labels": ["ZzLbPerson"],
    }
    bridge.queue_result([dict(visible_row)])
    bridge.queue_result([dict(visible_row)])
    bridge.queue_result([dict(visible_row)])
    bridge.queue_result([dict(visible_row)])
    bridge.queue_result([dict(sample_row)])
    bridge.queue_result([{**sample_row, "role": "Lead", "agency": None, "dept": None}])

    hook_stmts: list[str] = []
    hook_cols: list[tuple[str, ...]] = []
    hook_rows: list[list[dict[str, Any]]] = []
    session = Session(bridge=bridge, dialect="cypher")
    session.add_hook(
        before_execute=lambda st, _p: hook_stmts.append(st),
        after_execute=lambda _st, res, _ms: (
            hook_cols.append(tuple(res.columns)),
            hook_rows.append(list(res)),
        ),
    )

    comp = session.query(LbPerson).query.compile("cypher")
    assert "__voyager_eid" in comp.statement
    assert [c.alias or c.name for c in comp.columns] == [
        "id",
        "name",
        "age",
        "role",
        "agency",
        "dept",
    ]

    exec_res = session.query(LbPerson).execute()
    assert exec_res.columns == ("id", "name", "age")
    assert exec_res.all() == [{"id": "h1", "name": "Ada", "age": 36}]

    df = session.query(LbPerson).to_polars()
    assert df.columns == ["id", "name", "age"]

    tbl = session.query(LbPerson).to_arrow()
    assert tbl.column_names == ["id", "name", "age"]

    nx_graph = session.query(LbPerson).to_networkx()
    assert "__voyager_eid" not in nx_graph.nodes["h1"]
    assert "__voyager_labels" not in nx_graph.nodes["h1"]

    # Direct session.execute(bound.query) also strips hidden metadata columns
    direct_res = session.execute(session.query(LbPerson).query)
    assert "__voyager_eid" not in direct_res.columns
    assert "__voyager_labels" not in direct_res.columns
    assert "__voyager_eid" not in direct_res.all()[0]

    # bound.all() populates model while keeping hook result objects metadata-free
    hydrated = session.query(LbPerson).all()
    assert len(hydrated) == 1
    assert "__voyager_eid" in hook_stmts[-1]
    assert "__voyager_eid" not in hook_cols[-1]
    assert "__voyager_labels" not in hook_cols[-1]
    assert "__voyager_eid" not in hook_rows[-1][0]
    assert "__voyager_labels" not in hook_rows[-1][0]


def test_metadata_aliases_avoid_model_attribute_collision() -> None:
    class LbMetaField(Node):
        __labels__ = ["ZzLbMetaField"]
        id: Mapped[str] = Field(primary_key=True)
        user_eid: Mapped[str | None] = Field(default=None, name="__voyager_eid")
        user_labels: Mapped[str | None] = Field(default=None, name="__voyager_labels")

    # Also test a field whose Python attr itself is __voyager_eid via _schema_fields
    LbMetaField._schema_fields["__voyager_eid"] = Field(default=None)

    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "m1",
                "user_eid": "custom-eid",
                "user_labels": "custom-lbl",
                "__voyager_eid": "user-attr-val",
                "___voyager_eid": "4:1:99",
                "___voyager_labels": ["ZzLbMetaField"],
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")
    comp = session.query(LbMetaField).query.compile("cypher")
    assert "AS ___voyager_eid" in comp.statement
    assert "AS ___voyager_labels" in comp.statement
    assert [c.alias or c.name for c in comp.columns] == [
        "id",
        "user_eid",
        "user_labels",
        "__voyager_eid",
    ]
    row = session.query(LbMetaField).all()[0]
    assert row.element_id == "4:1:99"
    assert row.user_eid == "custom-eid"


def test_relationship_identity_token_prefers_eid_then_pk_then_raw_id() -> None:
    r1 = LbPgqEdge.from_graph_relationship(
        GraphRelationship(id=0, type="ZZ_LB_PGQ_EDGE", properties={"edge_id": "e1", "weight": 1})
    )
    r2 = LbPgqEdge.from_graph_relationship(
        GraphRelationship(id=0, type="ZZ_LB_PGQ_EDGE", properties={"edge_id": "e2", "weight": 2})
    )
    assert r1 != r2
    assert len({r1, r2}) == 2

    # Native element_id still takes precedence over PK
    r_eid1 = LbPgqEdge.from_graph_relationship(
        GraphRelationship(
            id=0,
            element_id="5:1:1",
            type="ZZ_LB_PGQ_EDGE",
            properties={"edge_id": "e1", "weight": 1},
        )
    )
    r_eid2 = LbPgqEdge.from_graph_relationship(
        GraphRelationship(
            id=0,
            element_id="5:1:2",
            type="ZZ_LB_PGQ_EDGE",
            properties={"edge_id": "e1", "weight": 1},
        )
    )
    assert r_eid1 != r_eid2


def test_model_override_validation_and_base_forcing() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")

    with pytest.raises(VoyagerError) as exc_info:
        session.query(LbPerson, model=LbUnrelatedAdmin)
    assert exc_info.value.code == "BINDING_CONFLICT"

    bridge.queue_result(
        [
            {
                "id": "b1",
                "name": "Bob",
                "age": 35,
                "__voyager_eid": "4:1:40",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    bound_base = session.query(LbPerson, model=LbPerson)
    comp = bound_base.query.compile("cypher")
    assert "role" not in comp.statement
    row = bound_base.all()[0]
    assert type(row) is LbPerson


def test_cached_strict_superclass_raises_binding_conflict_on_subclass_query() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    unsaved_base = LbPerson(id="u1", name="Base", age=20)
    session.register(unsaved_base)

    bridge.queue_result(
        [
            {
                "id": "u1",
                "name": "Sub",
                "age": 25,
                "role": "Lead",
                "__voyager_eid": "4:1:300",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    with pytest.raises(VoyagerError) as exc_info:
        session.query(LbEmployee).all()
    assert exc_info.value.code == "BINDING_CONFLICT"

    session.evict(unsaved_base)
    bridge.queue_result(
        [
            {
                "id": "u1",
                "name": "Sub",
                "age": 25,
                "role": "Lead",
                "__voyager_eid": "4:1:300",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    emp = session.query(LbEmployee).all()[0]
    assert type(emp) is LbEmployee
    assert emp.role == "Lead"


def test_bolt_bridge_probes_server_product_before_metadata_projection() -> None:
    class _FakeBoltRecord(dict[str, Any]):
        def data(self) -> dict[str, Any]:
            return dict(self)

    class _FakeBoltSession:
        def __init__(self, queries: list[str]) -> None:
            self._queries = queries

        def __enter__(self) -> _FakeBoltSession:
            return self

        def __exit__(self, *_args: Any) -> None:
            return None

        def run(self, stmt: str, _params: Any = None) -> list[_FakeBoltRecord]:
            self._queries.append(stmt)
            return [
                _FakeBoltRecord(
                    {
                        "id": "fb1",
                        "name": "Ada",
                        "age": 30,
                        "role": None,
                        "agency": None,
                        "dept": None,
                        "__voyager_eid": 0,
                        "__voyager_labels": ["ZzLbPerson"],
                    }
                )
            ]

    class _FakeDriver:
        def __init__(self) -> None:
            self.queries: list[str] = []

        def get_server_info(self) -> Any:
            return type(
                "Info",
                (),
                {
                    "agent": "Neo4j/5.13.0",
                    "protocol_version": (4, 4),
                    "_metadata": {"connection_id": "123e4567-e89b-12d3-a456-426614174000"},
                },
            )()

        def session(self, **_kwargs: Any) -> _FakeBoltSession:
            return _FakeBoltSession(self.queries)

        def close(self) -> None:
            return None

    drv = _FakeDriver()
    bridge = Neo4jBoltBridge(drv)
    session = Session(bridge=bridge, dialect="cypher")
    try:
        rows = session.query(LbPerson).all()
        assert len(rows) == 1
        assert type(rows[0]) is LbPerson
        assert rows[0].id == "fb1"
        assert "id(lbperson) AS __voyager_eid" in drv.queries[-1]
        assert "elementId(" not in drv.queries[-1]
    finally:
        session.close()


def test_register_rel_without_identity_map_skips_flush_registrations() -> None:
    session = Session(dialect="cypher", enable_identity_map=False)
    rel = LbKnows.from_graph_relationship(
        GraphRelationship(id=1, element_id="5:1:1", type="ZZ_LB_KNOWS", properties={"since": 2020})
    )
    returned = session.register(rel)
    assert returned is rel
    assert session._flush_registrations == {}


def test_unit_of_work_rollback_restores_promoted_node_metadata() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    unsaved = LbEmployee(id="uowp1", name="Alice", role="Eng")
    session.register(unsaved)
    assert unsaved.element_id is None
    assert unsaved._loaded_labels is None

    bridge.queue_result(
        [
            {
                "id": "uowp1",
                "name": "Alice",
                "age": 0,
                "role": "Eng",
                "__voyager_eid": "4:1:777",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee", "Extra"],
            }
        ]
    )
    with pytest.raises(RuntimeError, match="abort"):
        with session.unit_of_work():
            session.query(LbEmployee).all()
            assert unsaved.element_id == "4:1:777"
            raise RuntimeError("abort")

    assert unsaved.element_id is None
    assert unsaved._loaded_labels is None
    assert ("pk", "", "ZzLbPerson", "uowp1") in session._node_identity_map
    assert ("eid", "", "4:1:777") not in session._node_identity_map


@pytest.mark.asyncio
async def test_async_session_identity_binding_save_and_errors() -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher")

    # 1. Polymorphic hydration & query(model=) validation
    bridge.sync_mock.queue_result(
        [
            {
                "id": "ae1",
                "name": "Ada",
                "age": 31,
                "role": "Staff",
                "agency": None,
                "dept": None,
                "__voyager_eid": "4:1:801",
                "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
            }
        ]
    )
    loaded = (await session.query(LbPerson).all())[0]
    assert type(loaded) is LbEmployee
    assert loaded.role == "Staff"

    with pytest.raises(VoyagerError) as bad_override:
        session.query(LbPerson, model=LbUnrelatedAdmin)
    assert bad_override.value.code == "BINDING_CONFLICT"

    # 2. evict() removes from identity map and pk index
    session.evict(loaded)
    assert session.get(LbPerson, "ae1") is None

    # 3. hydrate() & tie AmbiguousModelError + model= override
    tie_gnode = GraphNode(
        element_id="4:1:802",
        labels=frozenset({"ZzLbPerson", "ZzLbEmployee", "ZzLbContractor"}),
        properties={"id": "at1", "name": "Pat", "age": 40},
    )
    with pytest.raises(AmbiguousModelError):
        session.hydrate(tie_gnode)
    tie_emp = session.hydrate(tie_gnode, model=LbEmployee)
    assert type(tie_emp) is LbEmployee

    # 4. BINDING_CONFLICT on incompatible hydrate
    with pytest.raises(VoyagerError) as conflict_exc:
        session.hydrate(
            GraphNode(
                element_id="4:1:802",
                labels=frozenset({"ZzLbPerson", "ZzLbAdmin"}),
                properties={"id": "at1", "name": "Admin", "age": 40},
            )
        )
    assert conflict_exc.value.code == "BINDING_CONFLICT"

    # 5. NO_ELEMENT_IDENTITY on untracked Relationship
    with pytest.raises(VoyagerError) as no_eid:
        session.register(LbKnows(since=2022))
    assert no_eid.value.code == "NO_ELEMENT_IDENTITY"

    # 6. STALE_MODEL_BINDING on async flush() and async_save()
    tie_emp.name = "Pat Edited"
    bridge.sync_mock.queue_result(
        [
            {
                "id": "at1",
                "name": "Pat",
                "age": 40,
                "__voyager_eid": "4:1:802",
                "__voyager_labels": ["ZzLbPerson"],
            }
        ]
    )
    await session.query(LbPerson).all()
    with pytest.raises(VoyagerError) as flush_stale:
        await session.flush()
    assert flush_stale.value.code == "STALE_MODEL_BINDING"
    with pytest.raises(VoyagerError) as save_stale:
        await tie_emp.async_save()
    assert save_stale.value.code == "STALE_MODEL_BINDING"

    # 7. async_save() discards self from _dirty_nodes and allows GC
    session.evict(tie_emp)
    del tie_emp
    save_node = LbPerson(id="asv1", name="Before", age=20)
    session.register(save_node, is_clean=True)
    save_node.name = "After"
    assert save_node in session._dirty_nodes
    await save_node.async_save()
    assert save_node not in session._dirty_nodes
    ref = weakref.ref(save_node)
    del save_node
    gc.collect()
    assert ref() is None


@pytest.mark.asyncio
async def test_async_bolt_bridge_probes_server_product_before_metadata_projection() -> None:
    class _FakeAsyncResult:
        def __init__(self, rows: list[dict[str, Any]]) -> None:
            self._rows = rows

        async def data(self) -> list[dict[str, Any]]:
            return self._rows

    class _FakeAsyncSession:
        def __init__(self, queries: list[str]) -> None:
            self._queries = queries

        async def __aenter__(self) -> _FakeAsyncSession:
            return self

        async def __aexit__(self, *_args: Any) -> None:
            return None

        async def run(self, stmt: str, _params: Any = None) -> _FakeAsyncResult:
            self._queries.append(stmt)
            return _FakeAsyncResult(
                [
                    {
                        "id": "afb1",
                        "name": "Ada",
                        "age": 30,
                        "role": None,
                        "agency": None,
                        "dept": None,
                        "__voyager_eid": 0,
                        "__voyager_labels": ["ZzLbPerson"],
                    }
                ]
            )

    class _FakeAsyncDriver:
        def __init__(self) -> None:
            self.queries: list[str] = []

        async def get_server_info(self) -> Any:
            return type(
                "Info",
                (),
                {
                    "agent": "Neo4j/5.13.0",
                    "protocol_version": (4, 4),
                    "_metadata": {"connection_id": "123e4567-e89b-12d3-a456-426614174000"},
                },
            )()

        def session(self, **_kwargs: Any) -> _FakeAsyncSession:
            return _FakeAsyncSession(self.queries)

        async def close(self) -> None:
            return None

    drv = _FakeAsyncDriver()
    bridge = AsyncNeo4jBoltBridge(drv)
    session = AsyncSession(bridge=bridge, dialect="cypher")
    try:
        rows = await session.query(LbPerson).all()
        assert len(rows) == 1
        assert type(rows[0]) is LbPerson
        assert "id(lbperson) AS __voyager_eid" in drv.queries[-1]
        assert "elementId(" not in drv.queries[-1]
    finally:
        await session.close()


def test_transaction_stream_hides_internal_metadata_and_keeps_user_columns() -> None:
    bridge = MockBridge()
    sample_row = {
        "id": "ts1",
        "name": "Ada",
        "age": 36,
        "role": "Lead",
        "agency": None,
        "dept": None,
        "__voyager_eid": "4:1:11",
        "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
    }
    bridge.queue_result([dict(sample_row)])
    bridge.queue_result([dict(sample_row)])
    bridge.queue_result([dict(sample_row)])
    bridge.queue_result([{"id": "ts1", "__voyager_eid": "user-eid-value"}])

    session = Session(bridge=bridge, dialect="cypher")
    model_query = session.query(LbPerson).query
    compiled_model_query = model_query.compile("cypher")
    p = LbPerson.alias("p")
    user_query = Query.match(p).return_(p.id, __voyager_eid=p.name)

    with session.transaction() as tx:
        stream_dicts = tx.stream(model_query)
        try:
            assert "__voyager_eid" not in stream_dicts.columns
            assert "__voyager_labels" not in stream_dicts.columns
            assert stream_dicts.columns == ("id", "name", "age", "role", "agency", "dept")
            rows = list(stream_dicts.iter_rows())
            assert len(rows) == 1
            assert "__voyager_eid" not in rows[0]
            assert "__voyager_labels" not in rows[0]
            assert rows[0]["id"] == "ts1"
        finally:
            stream_dicts.close()

        stream_polars = tx.stream(compiled_model_query, as_format="polars")
        try:
            batches = list(stream_polars)
            assert len(batches) == 1
            assert batches[0].columns == ["id", "name", "age", "role", "agency", "dept"]
        finally:
            stream_polars.close()

        stream_arrow = tx.stream(model_query, as_format="arrow")
        try:
            arrow_batches = list(stream_arrow)
            assert len(arrow_batches) == 1
            assert arrow_batches[0].schema.names == [
                "id",
                "name",
                "age",
                "role",
                "agency",
                "dept",
            ]
        finally:
            stream_arrow.close()

        user_stream = tx.stream(user_query)
        try:
            assert user_stream.columns == ("id", "__voyager_eid")
            assert list(user_stream.iter_rows()) == [
                {"id": "ts1", "__voyager_eid": "user-eid-value"}
            ]
        finally:
            user_stream.close()


@pytest.mark.asyncio
async def test_async_transaction_stream_hides_internal_metadata_and_keeps_user_columns() -> None:
    from voyager_ogm.bridges.base import (
        BufferedBridgeStream,
        BulkExecutionResult,
        SyncBridgeStreamAsAsync,
    )

    class _AsyncStreamTx:
        def __init__(self, rows_queue: list[list[dict[str, object]]]) -> None:
            self._rows_queue = rows_queue
            self.state = "ACTIVE"

        @property
        def is_active(self) -> bool:
            return self.state == "ACTIVE"

        async def stream(
            self, _stmt: str, _params: dict[str, object] | None = None, fetch_size: int = 100
        ) -> SyncBridgeStreamAsAsync:
            rows = self._rows_queue.pop(0)
            return SyncBridgeStreamAsAsync(
                BufferedBridgeStream.from_records(rows, fetch_size), offload=False
            )

        async def commit(self) -> None:
            self.state = "COMMITTED"

        async def rollback(self) -> None:
            self.state = "ROLLED_BACK"

    class _AsyncStreamBridge:
        def __init__(self, rows_queue: list[list[dict[str, object]]]) -> None:
            self._rows_queue = rows_queue

        async def execute(
            self, _stmt: str, _params: dict[str, object] | None = None
        ) -> list[dict[str, object]]:
            return self._rows_queue.pop(0) if self._rows_queue else []

        async def execute_to_polars(
            self, _stmt: str, _params: dict[str, object] | None = None
        ) -> object:
            import polars as pl

            return pl.DataFrame(await self.execute(_stmt, _params))

        async def execute_bulk(self, _plan: object, _batches: object = None) -> BulkExecutionResult:
            return BulkExecutionResult(0, 0, 0, 0, 0)

        async def begin_transaction(self) -> _AsyncStreamTx:
            return _AsyncStreamTx(self._rows_queue)

        async def close(self) -> None:
            return None

    sample_row: dict[str, object] = {
        "id": "ats1",
        "name": "Grace",
        "age": 42,
        "role": "Principal",
        "agency": None,
        "dept": None,
        "__voyager_eid": "4:1:12",
        "__voyager_labels": ["ZzLbPerson", "ZzLbEmployee"],
    }
    bridge = _AsyncStreamBridge(
        [
            [dict(sample_row)],
            [dict(sample_row)],
            [dict(sample_row)],
            [{"id": "ats1", "__voyager_eid": "user-eid-value"}],
        ]
    )

    session = AsyncSession(bridge=bridge, dialect="cypher")
    model_query = session.query(LbPerson).query
    compiled_model_query = model_query.compile("cypher")
    p = LbPerson.alias("p")
    user_query = Query.match(p).return_(p.id, __voyager_eid=p.name)

    async with session.transaction() as atx:
        stream_dicts = atx.stream(model_query)
        await stream_dicts.open()
        try:
            assert "__voyager_eid" not in stream_dicts.columns
            assert "__voyager_labels" not in stream_dicts.columns
            assert stream_dicts.columns == ("id", "name", "age", "role", "agency", "dept")
            rows = [row async for row in stream_dicts.iter_rows()]
            assert len(rows) == 1
            assert "__voyager_eid" not in rows[0]
            assert "__voyager_labels" not in rows[0]
            assert rows[0]["id"] == "ats1"
        finally:
            await stream_dicts.aclose()

        stream_polars = atx.stream(compiled_model_query, as_format="polars")
        try:
            batches = [batch async for batch in stream_polars]
            assert len(batches) == 1
            assert batches[0].columns == ["id", "name", "age", "role", "agency", "dept"]
        finally:
            await stream_polars.aclose()

        stream_arrow = atx.stream(model_query, as_format="arrow")
        try:
            arrow_batches = [batch async for batch in stream_arrow]
            assert len(arrow_batches) == 1
            assert arrow_batches[0].schema.names == [
                "id",
                "name",
                "age",
                "role",
                "agency",
                "dept",
            ]
        finally:
            await stream_arrow.aclose()

        user_stream = atx.stream(user_query)
        await user_stream.open()
        try:
            assert user_stream.columns == ("id", "__voyager_eid")
            user_rows = [row async for row in user_stream.iter_rows()]
            assert user_rows == [{"id": "ats1", "__voyager_eid": "user-eid-value"}]
        finally:
            await user_stream.aclose()


def test_hidden_column_bookkeeping_never_hides_user_projected_columns() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")

    # 1. BoundQuery._materialize_query(include_identity_metadata=False) registers nothing
    bound = session.query(LbNoKeyNode)
    no_meta_q = bound._materialize_query(include_identity_metadata=False)
    with_meta_q = bound._materialize_query(include_identity_metadata=True)
    assert _get_query_hidden_columns(no_meta_q) == ()
    assert _get_query_hidden_columns(with_meta_q) == ("__voyager_eid", "__voyager_labels")

    # 2. Query.return_() on a clone clears hidden columns without mutating the source query
    cloned_reprojected = with_meta_q.clone().return_(
        LbNoKeyNode.alias("lbnokeynode").note,
        __voyager_eid=LbNoKeyNode.alias("lbnokeynode").note,
    )
    assert _get_query_hidden_columns(cloned_reprojected) == ()
    assert _get_query_hidden_columns(with_meta_q) == ("__voyager_eid", "__voyager_labels")
    reproj_compiled = cloned_reprojected.compile("cypher")
    assert reproj_compiled._hidden_columns == ()
    assert "__voyager_eid" in [c.alias or c.name for c in reproj_compiled.columns]
    bridge.queue_result([{"note": "n1", "__voyager_eid": "user-val"}])
    reproj_res = session.execute(cloned_reprojected)
    assert reproj_res.columns == ("note", "__voyager_eid")
    assert reproj_res.all() == [{"note": "n1", "__voyager_eid": "user-val"}]

    # 3. union() and union_all() never hide user-projected __voyager_eid in either direction
    u_alias = LbNoKeyNode.alias("u")
    user_q = Query.match(u_alias).return_(
        u_alias.note.as_("note"),
        u_alias.note.as_("__voyager_eid"),
        u_alias.note.as_("__voyager_labels"),
    )

    left_union = with_meta_q.clone().union(user_q)
    right_union = user_q.clone().union(with_meta_q)
    left_union_all = with_meta_q.clone().union_all(user_q)
    right_union_all = user_q.clone().union_all(with_meta_q)

    for uq in (left_union, right_union, left_union_all, right_union_all):
        assert _get_query_hidden_columns(uq) == ()
        comp = uq.compile("cypher")
        assert [c.alias or c.name for c in comp.columns] == [
            "note",
            "__voyager_eid",
            "__voyager_labels",
        ]
        bridge.queue_result(
            [{"note": "x", "__voyager_eid": "visible-eid", "__voyager_labels": ["Visible"]}]
        )
        res = session.execute(uq)
        assert res.columns == ("note", "__voyager_eid", "__voyager_labels")
        assert res.all() == [
            {"note": "x", "__voyager_eid": "visible-eid", "__voyager_labels": ["Visible"]}
        ]

    # 4. union() where both branches carry identical internal metadata still hides them
    same_meta_branch = session.query(LbNoKeyNode).where(LbNoKeyNode.note == "k").query
    both_meta_union = with_meta_q.clone().union(same_meta_branch)
    assert _get_query_hidden_columns(both_meta_union) == ("__voyager_eid", "__voyager_labels")
    comp_both = both_meta_union.compile("cypher")
    assert [c.alias or c.name for c in comp_both.columns] == ["note"]
    bridge.queue_result(
        [{"note": "k", "__voyager_eid": "4:1:9", "__voyager_labels": ["ZzLbNoKey"]}]
    )
    res_both = session.execute(both_meta_union)
    assert res_both.columns == ("note",)
    assert res_both.all() == [{"note": "k"}]


def test_mock_bridge_zero_row_to_polars_and_to_arrow_preserve_schema() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")

    exec_res = session.query(LbPerson).execute()
    assert exec_res.columns == ("id", "name", "age")
    df_exec = exec_res.to_polars()
    tbl_exec = exec_res.to_arrow()
    assert df_exec.height == 0
    assert df_exec.columns == ["id", "name", "age"]
    assert tbl_exec.num_rows == 0
    assert tbl_exec.column_names == ["id", "name", "age"]

    df_bound = session.query(LbPerson).to_polars()
    tbl_bound = session.query(LbPerson).to_arrow()
    assert df_bound.height == 0
    assert df_bound.columns == ["id", "name", "age"]
    assert tbl_bound.num_rows == 0
    assert tbl_bound.column_names == ["id", "name", "age"]

    poly_res = session.execute(session.query(LbPerson).query)
    assert poly_res.columns == ("id", "name", "age", "role", "agency", "dept")
    assert poly_res.to_polars().columns == ["id", "name", "age", "role", "agency", "dept"]
    assert poly_res.to_arrow().column_names == ["id", "name", "age", "role", "agency", "dept"]

    with session.transaction() as tx:
        tx_res = tx.execute(session.query(LbPerson).query)
        assert tx_res.columns == ("id", "name", "age", "role", "agency", "dept")
        assert tx_res.to_polars().columns == ["id", "name", "age", "role", "agency", "dept"]
        assert tx_res.to_arrow().column_names == ["id", "name", "age", "role", "agency", "dept"]

    # Non-empty MockBridge result with custom keys preserves record-inferred columns
    bridge.queue_result([{"custom": 42}])
    custom_res = session.execute(session.query(LbPerson).query)
    assert custom_res.columns == ("custom",)
    assert custom_res.to_polars().columns == ["custom"]

    # Plain list bridge (no .columns attribute at all) also falls back on 0 rows
    from voyager_ogm.bridges.base import BulkExecutionResult

    class _PlainListBridge:
        def execute(
            self, _stmt: str, _params: dict[str, object] | None = None
        ) -> list[dict[str, object]]:
            return []

        def execute_to_polars(self, _stmt: str, _params: dict[str, object] | None = None) -> object:
            import polars as pl

            return pl.DataFrame()

        def execute_bulk(self, _plan: object, _batches: object = None) -> BulkExecutionResult:
            return BulkExecutionResult(0, 0, 0, 0, 0)

        def close(self) -> None:
            return None

    plain_session = Session(bridge=_PlainListBridge(), dialect="cypher")
    plain_res = plain_session.query(LbPerson).execute()
    assert plain_res.to_polars().columns == ["id", "name", "age"]
    assert plain_res.to_arrow().column_names == ["id", "name", "age"]


@pytest.mark.asyncio
async def test_async_mock_bridge_zero_row_to_polars_and_to_arrow_preserve_schema() -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher")

    df_bound = await session.query(LbPerson).to_polars()
    tbl_bound = await session.query(LbPerson).to_arrow()
    assert df_bound.height == 0
    assert df_bound.columns == ["id", "name", "age"]
    assert tbl_bound.num_rows == 0
    assert tbl_bound.column_names == ["id", "name", "age"]

    poly_res = await session.execute(session.query(LbPerson).query)
    assert poly_res.columns == ("id", "name", "age", "role", "agency", "dept")
    assert poly_res.to_polars().columns == ["id", "name", "age", "role", "agency", "dept"]
    assert poly_res.to_arrow().column_names == ["id", "name", "age", "role", "agency", "dept"]
