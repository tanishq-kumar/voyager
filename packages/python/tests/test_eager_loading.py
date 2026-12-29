"""Unit and live tests for ``selectinload`` eager relationship loading."""

from __future__ import annotations

import os
import socket
import subprocess
import sys
import textwrap
import uuid
from collections.abc import Callable, Sequence
from dataclasses import FrozenInstanceError
from decimal import Decimal
from types import SimpleNamespace
from typing import cast

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    Field,
    Mapped,
    MockBridge,
    Node,
    Query,
    Relationship,
    RelationshipFrom,
    RelationshipTo,
    Session,
    VoyagerError,
    prop,
    selectinload,
)
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    Neo4jBoltBridge,
)
from voyager_ogm.loading import LoadOption
from voyager_ogm.loading import LoadOption as LoadingLoadOption
from voyager_ogm.loading import selectinload as loading_selectinload
from voyager_ogm.models import reset_alias_counters
from voyager_ogm.relationships import (
    AsyncRelationshipManager,
    RelationshipDescriptor,
    RelationshipManager,
)
from voyager_ogm.relationships import LoadOption as RelLoadOption
from voyager_ogm.relationships import selectinload as rel_selectinload

HOST = get_test_host()
PW = "voyagerpass123"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(message: str) -> None:
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


class EagerKnows(Relationship, type_name="ZZ_IMPL294D_KNOWS"):
    since: Mapped[int] = Field(default=2020)
    note: Mapped[str | None] = Field(default=None)


class EagerPgqKnows(Relationship, type_name="ZZ_IMPL294D_PGQ_KNOWS"):
    edge_id: Mapped[str] = Field(primary_key=True)
    since: Mapped[int] = Field(default=2020)


class EagerRenamedEdge(Relationship, type_name="ZZ_IMPL294D_RENAMED_EDGE"):
    since_year: Mapped[int] = Field(name="sinceYear", default=2021)


class EagerCompany(Node):
    __labels__ = ["ZzImpl294dCompany"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]


class EagerPerson(Node):
    __labels__ = ["ZzImpl294dPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS", model=EagerKnows
    )
    followers: RelationshipFrom[EagerPerson] = RelationshipFrom(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS", model=EagerKnows
    )
    employer: RelationshipTo[EagerCompany] = RelationshipTo(
        target="EagerCompany", rel_type="ZZ_IMPL294D_WORKS_AT"
    )
    mentor: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_MENTOR", cardinality="one"
    )
    plain_friends: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerEmployee(EagerPerson):
    __labels__ = ["ZzImpl294dPerson", "ZzImpl294dEmployee"]

    role: Mapped[str] = Field(default="staff")
    department: Mapped[str | None] = Field(default=None)
    desk: RelationshipTo[EagerCompany] = RelationshipTo(
        target="EagerCompany", rel_type="ZZ_IMPL294D_DESK"
    )


class EagerKeylessNode(Node):
    __labels__ = ["ZzImpl294dKeyless"]

    name: Mapped[str]
    friends: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerEmptyTarget(Node):
    __labels__ = ["ZzImpl294dEmptyTarget"]


class EagerOwnerWithEmptyTarget(Node):
    __labels__ = ["ZzImpl294dOwnerEmpty"]

    id: Mapped[str] = Field(primary_key=True)
    empties: RelationshipTo[EagerEmptyTarget] = RelationshipTo(
        target="EagerEmptyTarget", rel_type="ZZ_IMPL294D_EMPTY"
    )


class EagerRenamedPerson(Node):
    __labels__ = ["ZzImpl294dRenamedPerson"]

    person_id: Mapped[str] = Field(name="personId", primary_key=True)
    full_name: Mapped[str] = Field(name="fullName")
    links: RelationshipTo[EagerRenamedPerson] = RelationshipTo(
        target="EagerRenamedPerson",
        rel_type="ZZ_IMPL294D_RENAMED_EDGE",
        model=EagerRenamedEdge,
    )


class EagerOverrideBase(Node):
    __labels__ = ["ZzImpl294dOverrideBase"]

    id: Mapped[str] = Field(primary_key=True)
    friends: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerOverrideSub(EagerOverrideBase):
    __labels__ = ["ZzImpl294dOverrideBase", "ZzImpl294dOverrideSub"]

    friends: RelationshipTo[EagerPerson] = RelationshipTo(
        target="EagerPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerNullPkPerson(Node):
    __labels__ = ["ZzImpl294dNullPk"]

    id: Mapped[str | None] = Field(primary_key=True, default=None)
    name: Mapped[str]
    friends: RelationshipTo[EagerNullPkPerson] = RelationshipTo(
        target="EagerNullPkPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerUnhashablePkPerson(Node):
    __labels__ = ["ZzImpl294dUnhashablePk"]

    id: Mapped[object] = Field(primary_key=True)
    name: Mapped[str]
    friends: RelationshipTo[EagerUnhashablePkPerson] = RelationshipTo(
        target="EagerUnhashablePkPerson", rel_type="ZZ_IMPL294D_KNOWS"
    )


class EagerOwnerWithKeylessTarget(Node):
    __labels__ = ["ZzImpl294dOwnerKeyless"]

    id: Mapped[str] = Field(primary_key=True)
    tags: RelationshipTo[EagerKeylessNode] = RelationshipTo(
        target="EagerKeylessNode", rel_type="ZZ_IMPL294D_HAS_TAG"
    )


class EagerUndirectedPerson(Node):
    __labels__ = ["ZzImpl294dUndirectedPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    any_knows: RelationshipDescriptor[EagerUndirectedPerson] = RelationshipDescriptor(
        target="EagerUndirectedPerson",
        rel_type="ZZ_IMPL294D_KNOWS",
        direction="undirected",
        model=EagerKnows,
    )


QueryResponder = Callable[[str, dict[str, object]], list[dict[str, object]]]


class DispatchSyncBridge(MockBridge):
    """MockBridge dispatching executed queries to a caller callback."""

    def __init__(self, responder: QueryResponder) -> None:
        super().__init__()
        self._responder = responder

    def execute(
        self, statement: str, parameters: dict[str, object] | None = None
    ) -> list[dict[str, object]]:
        super().execute(statement, parameters)
        return self._responder(statement, dict(parameters or {}))


class DispatchAsyncBridge(AsyncMockBridge):
    """AsyncMockBridge dispatching executed queries to a caller callback."""

    def __init__(self, responder: QueryResponder) -> None:
        super().__init__()
        self._responder = responder

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None
    ) -> list[dict[str, object]]:
        await super().execute(statement, parameters)
        return self._responder(statement, dict(parameters or {}))


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def _cypher_person_row(
    pid: str,
    name: str,
    age: int,
    *,
    eid: str,
    role: str | None = None,
    department: str | None = None,
    labels: list[str] | None = None,
) -> dict[str, object]:
    return {
        "id": pid,
        "name": name,
        "age": age,
        "role": role,
        "department": department,
        "__voyager_eid": eid,
        "__voyager_labels": labels or ["ZzImpl294dPerson"],
    }


def _cypher_selectin_friend_row(
    src_key: str,
    dst_id: str,
    dst_name: str,
    dst_age: int,
    *,
    dst_eid: str,
    rel_eid: str,
    since: int = 2020,
    note: str | None = None,
    role: str | None = None,
    department: str | None = None,
    dst_labels: list[str] | None = None,
) -> dict[str, object]:
    return {
        "__voyager_src_key": src_key,
        "id": dst_id,
        "name": dst_name,
        "age": dst_age,
        "role": role,
        "department": department,
        "__voyager_rel_since": since,
        "__voyager_rel_note": note,
        "__voyager_dst_eid": dst_eid,
        "__voyager_dst_labels": dst_labels or ["ZzImpl294dPerson"],
        "__voyager_rel_eid": rel_eid,
    }


def _cypher_selectin_company_row(
    src_key: str,
    cid: str,
    cname: str,
    *,
    dst_eid: str,
) -> dict[str, object]:
    return {
        "__voyager_src_key": src_key,
        "id": cid,
        "name": cname,
        "__voyager_dst_eid": dst_eid,
        "__voyager_dst_labels": ["ZzImpl294dCompany"],
    }


# ---------------------------------------------------------------------------
# Re-exports, immutability, and pre-I/O validation
# ---------------------------------------------------------------------------


def test_reexports_and_immutability() -> None:
    assert LoadOption is LoadingLoadOption is RelLoadOption
    assert selectinload is loading_selectinload is rel_selectinload

    opt = selectinload(EagerPerson.friends, batch_size=250)
    assert isinstance(opt, LoadOption)
    assert opt.path == ("friends",)
    assert opt.batch_size == 250

    chained = opt.selectinload("employer", batch_size=100)
    assert chained.path == ("friends", "employer")
    assert chained.batch_size == 100
    assert opt.path == ("friends",)
    assert "friends.employer" in repr(chained)

    with pytest.raises(FrozenInstanceError):
        field_name = "_steps"
        setattr(opt, field_name, ())


def test_pre_io_validation_errors_zero_queries() -> None:
    bridge = DispatchSyncBridge(lambda _stmt, _params: [])
    session = Session(bridge=bridge, dialect="cypher")
    async_bridge = DispatchAsyncBridge(lambda _stmt, _params: [])
    async_session = AsyncSession(bridge=async_bridge, dialect="cypher")
    proxy = EagerPerson.alias("p")

    for bad_rel in ("", "   ", ".", "friends.", ".friends", "friends..followers", " friends "):
        with pytest.raises(VoyagerError) as exc_info:
            selectinload(bad_rel)
        assert exc_info.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerError) as exc_info:
        selectinload(cast(str, 123))
    assert exc_info.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerError) as exc_info:
        selectinload(cast(str, EagerPerson.name))
    assert exc_info.value.code == "INVALID_INPUT"

    for bad_batch in (0, -1, True, "10"):
        with pytest.raises(VoyagerError) as exc_info:
            selectinload(EagerPerson.friends, batch_size=cast(int, bad_batch))
        assert exc_info.value.code == "INVALID_INPUT"

    unbound = RelationshipTo(EagerPerson, "ZZ_IMPL294D_UNBOUND")
    with pytest.raises(VoyagerError) as exc_info:
        selectinload(unbound)
    assert exc_info.value.code == "SCHEMA_ERROR"

    # Raw Query / string / None / AliasProxy / .return_(...) -> INVALID_CLAUSE
    for bound_q in (
        session.query(Query.match(proxy)),
        session.query("p"),
        session.query(None),
        session.query(proxy),
        session.query(EagerPerson).return_(EagerPerson.name),
    ):
        with pytest.raises(VoyagerError) as exc_info:
            bound_q.options(selectinload(EagerPerson.friends))
        assert exc_info.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as exc_info:
        async_session.query(EagerPerson).return_(EagerPerson.name).options(
            selectinload(EagerPerson.friends)
        )
    assert exc_info.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerPerson).options(selectinload(EagerPerson.friends)).return_(
            EagerPerson.name
        )
    assert exc_info.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as exc_info:
        async_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).return_(
            EagerPerson.name
        )
    assert exc_info.value.code == "INVALID_CLAUSE"

    # Non-LoadOption argument -> INVALID_INPUT
    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerPerson).options(cast(LoadOption[Node, Node], "friends"))
    assert exc_info.value.code == "INVALID_INPUT"

    # Unknown / mismatched / keyless / empty-target paths -> SCHEMA_ERROR
    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerPerson).options(selectinload("missing_rel"))
    assert exc_info.value.code == "SCHEMA_ERROR"

    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerPerson).options(selectinload("friends.missing_rel"))
    assert exc_info.value.code == "SCHEMA_ERROR"

    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerPerson).options(selectinload(EagerEmployee.desk))
    assert exc_info.value.code == "SCHEMA_ERROR"

    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerKeylessNode).options(selectinload(EagerKeylessNode.friends))
    assert exc_info.value.code == "SCHEMA_ERROR"

    with pytest.raises(VoyagerError) as exc_info:
        session.query(EagerOwnerWithEmptyTarget).options(
            selectinload(EagerOwnerWithEmptyTarget.empties)
        )
    assert exc_info.value.code == "SCHEMA_ERROR"

    assert len(bridge.executed_queries) == 0
    assert len(async_bridge.executed_queries) == 0


def test_subclass_inherits_parent_relationship_for_selectinload() -> None:
    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert params == {"keys": ["e1"]}
            return [
                _cypher_selectin_friend_row(
                    "e1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2021
                )
            ]
        return [
            {
                "id": "e1",
                "name": "Ada",
                "age": 31,
                "role": "Lead",
                "department": "Core",
                "__voyager_eid": "4:n:1",
                "__voyager_labels": ["ZzImpl294dPerson", "ZzImpl294dEmployee"],
            }
        ]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    rows = session.query(EagerEmployee).options(selectinload(EagerPerson.friends)).all()
    assert len(rows) == 1
    assert isinstance(rows[0], EagerEmployee)
    assert len(bridge.executed_queries) == 2
    assert rows[0].friends.is_loaded is True
    assert [f.id for f in rows[0].friends.all()] == ["p2"]
    assert len(bridge.executed_queries) == 2


# ---------------------------------------------------------------------------
# Query-count invariants, prefix-tree merging, batching, cycles, Decision A
# ---------------------------------------------------------------------------


def test_twenty_parents_two_queries_and_zero_neighbor_cached() -> None:
    parent_rows = [
        _cypher_person_row(f"p{i}", f"Person{i}", 20 + i, eid=f"4:n:{i}") for i in range(20)
    ]

    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert len(cast(Sequence[object], params["keys"])) == 20
            return [
                _cypher_selectin_friend_row(
                    f"p{i}",
                    "p1",
                    "Person1",
                    21,
                    dst_eid="4:n:1",
                    rel_eid=f"5:r:{i}",
                    since=2020 + i,
                )
                for i in range(0, 10)
            ]
        return parent_rows

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")

    people = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert len(people) == 20
    assert len(bridge.executed_queries) == 2

    for idx, person in enumerate(people):
        mgr = person.friends
        assert isinstance(mgr, RelationshipManager)
        assert mgr.is_loaded is True
        if idx < 10:
            assert [f.id for f in mgr.all()] == ["p1"]
            assert mgr.all()[0] is people[1]
            edges = mgr.with_edges()
            assert len(edges) == 1
            assert edges[0][0] is people[1]
            assert edges[0][1].since == 2020 + idx
        else:
            # 0-neighbor parents must still be cached as empty without extra I/O
            assert mgr.all() == []
            assert mgr.with_edges() == []
            assert mgr.first() is None
            assert mgr.one() is None

    assert len(bridge.executed_queries) == 2


def test_zero_parent_rows_executes_one_query() -> None:
    bridge = DispatchSyncBridge(lambda _stmt, _params: [])
    session = Session(bridge=bridge, dialect="cypher")

    people = (
        session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends).selectinload("employer"))
        .all()
    )
    assert people == []
    assert len(bridge.executed_queries) == 1


def test_overlapping_paths_merge_to_four_queries_and_min_batch_size() -> None:
    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            if "-[rel:ZZ_IMPL294D_KNOWS]->" in stmt:
                return [
                    _cypher_selectin_friend_row(
                        "a1", "b1", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2020
                    )
                ]
            if "<-[rel:ZZ_IMPL294D_KNOWS]-" in stmt:
                assert params == {"keys": ["b1"]}
                return [
                    _cypher_selectin_friend_row(
                        "b1", "a1", "Alice", 30, dst_eid="4:n:1", rel_eid="5:r:1", since=2020
                    )
                ]
            if "-[rel:ZZ_IMPL294D_WORKS_AT]->" in stmt:
                assert params == {"keys": ["b1"]}
                return [_cypher_selectin_company_row("b1", "c1", "Voyager Labs", dst_eid="4:c:1")]
        return [_cypher_person_row("a1", "Alice", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")

    people = (
        session.query(EagerPerson)
        .options(
            selectinload("friends.followers", batch_size=50),
            selectinload("friends.employer", batch_size=2),
        )
        .all()
    )
    assert len(bridge.executed_queries) == 4
    alice = people[0]
    bob = alice.friends.all()[0]
    assert bob.followers.all()[0] is alice
    assert bob.employer.all()[0].name == "Voyager Labs"
    assert len(bridge.executed_queries) == 4

    # Verify merged min(batch_size) across overlapping prefix
    bridge2 = DispatchSyncBridge(
        lambda stmt, _p: (
            [_cypher_person_row(f"p{i}", f"P{i}", 20, eid=f"4:n:{i}") for i in range(3)]
            if "WHERE src.id IN $keys" not in stmt
            else []
        )
    )
    sess2 = Session(bridge=bridge2, dialect="cypher")
    sess2.query(EagerPerson).options(
        selectinload("friends.followers", batch_size=50),
        selectinload("friends.employer", batch_size=2),
    ).all()
    # 1 parent query + ceil(3 / 2) = 2 batch queries for friends + 0 for children (0 friends) = 3
    assert len(bridge2.executed_queries) == 3


def test_cyclic_selectinload_terminates_with_identity() -> None:
    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            keys = cast(list[str], params["keys"])
            if keys == ["a1"]:
                return [
                    _cypher_selectin_friend_row(
                        "a1", "b1", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1"
                    )
                ]
            if keys == ["b1"]:
                return [
                    _cypher_selectin_friend_row(
                        "b1", "a1", "Alice", 30, dst_eid="4:n:1", rel_eid="5:r:2"
                    )
                ]
            return []
        return [_cypher_person_row("a1", "Alice", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    people = (
        session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends).selectinload(EagerPerson.friends))
        .all()
    )
    assert len(bridge.executed_queries) == 3
    alice = people[0]
    bob = alice.friends.all()[0]
    assert bob.friends.all()[0] is alice
    assert len(bridge.executed_queries) == 3


def test_batch_size_chunks_parent_keys() -> None:
    seen_batches: list[list[str]] = []

    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            batch = list(cast(list[str], params["keys"]))
            seen_batches.append(batch)
            return [
                _cypher_selectin_friend_row(
                    k, "target", "Target", 40, dst_eid="4:n:99", rel_eid=f"5:r:{k}"
                )
                for k in batch
            ]
        return [_cypher_person_row(f"p{i}", f"P{i}", 20 + i, eid=f"4:n:{i}") for i in range(5)]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    people = (
        session.query(EagerPerson).options(selectinload(EagerPerson.friends, batch_size=2)).all()
    )
    assert seen_batches == [["p0", "p1"], ["p2", "p3"], ["p4"]]
    assert len(bridge.executed_queries) == 4
    assert all(
        p.friends.is_loaded and [f.id for f in p.friends.all()] == ["target"] for p in people
    )
    assert len(bridge.executed_queries) == 4


def test_first_keeps_parent_statement_unchanged_and_loads_only_returned_parent() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row("p0", "p1", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1")
            ]
        return [
            _cypher_person_row("p0", "Alice", 30, eid="4:n:1"),
            _cypher_person_row("p1", "Bob", 25, eid="4:n:2"),
        ]

    plain_bridge = DispatchSyncBridge(responder)
    plain_session = Session(bridge=plain_bridge, dialect="cypher")
    plain_session.query(EagerPerson).order_by(EagerPerson.id).first()
    plain_stmt = plain_bridge.executed_queries[0][0]

    eager_bridge = DispatchSyncBridge(responder)
    eager_session = Session(bridge=eager_bridge, dialect="cypher")
    first_person = (
        eager_session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends))
        .order_by(EagerPerson.id)
        .first()
    )
    assert first_person is not None
    assert first_person.id == "p0"
    assert len(eager_bridge.executed_queries) == 2
    assert eager_bridge.executed_queries[0][0] == plain_stmt
    assert "LIMIT" not in eager_bridge.executed_queries[0][0]
    assert eager_bridge.executed_queries[1][1] == {"keys": ["p0"]}
    assert [f.id for f in first_person.friends.all()] == ["p1"]
    assert len(eager_bridge.executed_queries) == 2

    # Empty result on .first() -> 1 query total
    empty_bridge = DispatchSyncBridge(lambda _s, _p: [])
    empty_session = Session(bridge=empty_bridge, dialect="cypher")
    assert (
        empty_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).first() is None
    )
    assert len(empty_bridge.executed_queries) == 1


def test_iter_triggers_eager_loading() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row("p0", "p1", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1")
            ]
        return [_cypher_person_row("p0", "Alice", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    people = list(session.query(EagerPerson).options(selectinload(EagerPerson.friends)))
    assert len(people) == 1
    assert len(bridge.executed_queries) == 2
    assert [f.id for f in people[0].friends.all()] == ["p1"]
    assert len(bridge.executed_queries) == 2


@pytest.mark.asyncio
async def test_async_eager_loading_counts_cycles_batches_and_first() -> None:
    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            keys = cast(list[str], params["keys"])
            if "-[rel:ZZ_IMPL294D_WORKS_AT]->" in stmt:
                return [
                    _cypher_selectin_company_row(k, "c1", "Voyager", dst_eid="4:c:1") for k in keys
                ]
            if "a1" in keys:
                return [
                    _cypher_selectin_friend_row(
                        "a1", "b1", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2024
                    )
                ]
            if keys == ["b1"]:
                return [
                    _cypher_selectin_friend_row(
                        "b1", "a1", "Alice", 30, dst_eid="4:n:1", rel_eid="5:r:2", since=2025
                    )
                ]
            return []
        return [
            _cypher_person_row("a1", "Alice", 30, eid="4:n:1"),
            _cypher_person_row("a2", "Alex", 31, eid="4:n:3"),
        ]

    bridge = DispatchAsyncBridge(responder)
    session = AsyncSession(bridge=bridge, dialect="cypher")

    people = (
        await session.query(EagerPerson)
        .options(
            selectinload(EagerPerson.friends).selectinload(EagerPerson.friends),
            selectinload("friends.employer"),
        )
        .all()
    )
    # 1 parent + 1 friends + 1 friends.friends + 1 friends.employer = 4 queries
    assert len(bridge.executed_queries) == 4
    alice = people[0]
    assert isinstance(alice.friends, AsyncRelationshipManager)
    assert alice.friends.is_loaded is True
    friends = await alice.friends.all()
    assert len(friends) == 1
    bob = friends[0]
    assert (await bob.friends.all())[0] is alice
    assert (await bob.employer.one()) is not None
    edges = await alice.friends.with_edges()
    assert len(edges) == 1 and edges[0][1].since == 2024
    assert len(bridge.executed_queries) == 4

    # Async .first() loads only returned parent
    bridge_first = DispatchAsyncBridge(responder)
    session_first = AsyncSession(bridge=bridge_first, dialect="cypher")
    first_p = (
        await session_first.query(EagerPerson).options(selectinload(EagerPerson.friends)).first()
    )
    assert first_p is not None and first_p.id == "a1"
    assert len(bridge_first.executed_queries) == 2
    assert bridge_first.executed_queries[1][1] == {"keys": ["a1"]}
    assert "LIMIT" not in bridge_first.executed_queries[0][0]

    # Async batch_size chunking across 5 parents with batch_size=2
    seen_async_batches: list[list[str]] = []

    def batch_responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            batch = list(cast(list[str], params["keys"]))
            seen_async_batches.append(batch)
            return [
                _cypher_selectin_friend_row(
                    k, "target", "Target", 40, dst_eid="4:n:99", rel_eid=f"5:r:{k}"
                )
                for k in batch
            ]
        return [_cypher_person_row(f"p{i}", f"P{i}", 20 + i, eid=f"4:n:{i}") for i in range(5)]

    batch_bridge = DispatchAsyncBridge(batch_responder)
    batch_session = AsyncSession(bridge=batch_bridge, dialect="cypher")
    batched_people = (
        await batch_session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends, batch_size=2))
        .all()
    )
    assert seen_async_batches == [["p0", "p1"], ["p2", "p3"], ["p4"]]
    assert len(batch_bridge.executed_queries) == 4
    for person in batched_people:
        assert [f.id for f in await person.friends.all()] == ["target"]
    assert len(batch_bridge.executed_queries) == 4


@pytest.mark.asyncio
async def test_async_cardinality_one_and_disabled_identity_map() -> None:
    def responder_violation(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "m1",
                    "name": "M1",
                    "age": 50,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                },
                {
                    "__voyager_src_key": "p1",
                    "id": "m2",
                    "name": "M2",
                    "age": 55,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:3",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                },
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    bad_sess = AsyncSession(bridge=DispatchAsyncBridge(responder_violation), dialect="cypher")
    with pytest.raises(VoyagerError) as exc_info:
        await bad_sess.query(EagerPerson).options(selectinload(EagerPerson.mentor)).all()
    assert exc_info.value.code == "SCHEMA_ERROR"

    def responder_ok(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "m1",
                    "name": "M1",
                    "age": 50,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                }
            ]
        return [
            _cypher_person_row("p1", "Alice", 30, eid="4:n:1"),
            _cypher_person_row("p2", "Bob", 25, eid="4:n:4"),
        ]

    ok_sess = AsyncSession(bridge=DispatchAsyncBridge(responder_ok), dialect="cypher")
    people = await ok_sess.query(EagerPerson).options(selectinload(EagerPerson.mentor)).all()
    assert await people[0].mentor.one() is not None
    assert await people[1].mentor.one() is None

    def cycle_responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            keys = cast(list[str], params["keys"])
            if keys == ["p1"]:
                return [
                    _cypher_selectin_friend_row(
                        "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1"
                    )
                ]
            if keys == ["p2"]:
                return [
                    _cypher_selectin_friend_row(
                        "p2", "p1", "Alice", 30, dst_eid="4:n:1", rel_eid="5:r:2"
                    )
                ]
            return []
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    no_id_bridge = DispatchAsyncBridge(cycle_responder)
    no_id_session = AsyncSession(bridge=no_id_bridge, dialect="cypher", enable_identity_map=False)
    res = (
        await no_id_session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends).selectinload(EagerPerson.friends))
        .all()
    )
    assert len(no_id_bridge.executed_queries) == 3
    assert res[0].friends.is_loaded is True
    hop1 = await res[0].friends.all()
    assert hop1[0].friends.is_loaded is True
    hop2 = await hop1[0].friends.all()
    assert hop2[0].id == "p1"
    assert hop2[0] is not res[0]
    assert len(no_id_bridge.executed_queries) == 3


# ---------------------------------------------------------------------------
# Decisions B, C, D, parallel edges, cardinality="one", AGE, transactions
# ---------------------------------------------------------------------------


def test_decision_b_polymorphic_targets_metadata_vs_pgq() -> None:
    def cypher_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "dst.role AS role" in stmt
            assert "dst.department AS department" in stmt
            return [
                _cypher_selectin_friend_row(
                    "p1",
                    "e1",
                    "Eve",
                    29,
                    dst_eid="4:n:2",
                    rel_eid="5:r:1",
                    role="Principal",
                    department="R&D",
                    dst_labels=["ZzImpl294dPerson", "ZzImpl294dEmployee"],
                )
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    for dialect in ("cypher", "cypher_25", "falkordb"):
        bridge = DispatchSyncBridge(cypher_responder)
        session = Session(bridge=bridge, dialect=dialect)
        alice = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
        target = alice.friends.all()[0]
        assert type(target) is EagerEmployee
        assert target.role == "Principal"
        assert target.department == "R&D"

    # SQL/PGQ & DuckPGQ omit metadata/subclass columns and hydrate declared target_model
    def pgq_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE " in stmt and "= ANY($keys)" in stmt:
            assert "role" not in stmt
            assert "department" not in stmt
            assert "__voyager_dst_eid" not in stmt
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "e1",
                    "name": "Eve",
                    "age": 29,
                    "__voyager_rel_since": 2020,
                    "__voyager_rel_note": None,
                }
            ]
        return [{"id": "p1", "name": "Alice", "age": 30}]

    for dialect in ("sql_pgq", "duck_pgq"):
        bridge = DispatchSyncBridge(pgq_responder)
        session = Session(bridge=bridge, dialect=dialect, graph_name="g")
        alice = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
        target = alice.friends.all()[0]
        assert type(target) is EagerPerson
        assert target.name == "Eve"


def test_decision_c_preserves_dirty_edits_on_mapped_nodes_and_edges() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1",
                    "p2",
                    "Bob DB",
                    25,
                    dst_eid="4:n:2",
                    rel_eid="5:r:10",
                    since=2020,
                    note="db-note",
                )
            ]
        return [_cypher_person_row("p1", "Alice DB", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")

    alice = EagerPerson(id="p1", name="Alice DB", age=30)
    alice._element_id = "4:n:1"
    session.register(alice, is_clean=True)
    alice.name = "Alice Edited"

    bob = EagerPerson(id="p2", name="Bob DB", age=25)
    bob._element_id = "4:n:2"
    session.register(bob, is_clean=True)
    bob.age = 99

    edge = EagerKnows(since=2020, note="db-note")
    edge._element_id = "5:r:10"
    session.register(edge, is_clean=True)
    edge.note = "edited-note"

    loaded = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert loaded[0] is alice
    assert alice.name == "Alice Edited"
    assert alice.dirty_fields == {"name": "Alice Edited"}
    assert "_loaded_relationships" not in alice.dirty_fields
    assert "_loaded_relationships" not in alice._values

    loaded_bob = alice.friends.all()[0]
    assert loaded_bob is bob
    assert bob.age == 99
    assert bob.dirty_fields == {"age": 99}

    pairs = alice.friends.with_edges()
    assert pairs[0][1] is edge
    assert edge.note == "edited-note"
    assert edge.dirty_fields == {"note": "edited-note"}


def test_decision_d_internal_columns_hidden_from_results_and_hooks() -> None:
    hook_rows: list[list[dict[str, object]]] = []

    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1",
                    "p2",
                    "Bob",
                    25,
                    dst_eid="4:n:2",
                    rel_eid="5:r:1",
                    since=2022,
                )
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    session.add_hook(after_execute=lambda _stmt, res, _ms: hook_rows.append(res.all()))

    alice = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    bob, edge = alice.friends.with_edges()[0]

    for values in (alice._values, bob._values, edge._values):
        for key in values:
            assert not key.startswith("__voyager_")

    for rows in hook_rows:
        for row in rows:
            assert "__voyager_eid" not in row
            assert "__voyager_labels" not in row
            assert "__voyager_dst_eid" not in row
            assert "__voyager_dst_labels" not in row
            assert "__voyager_rel_eid" not in row


def test_parallel_edges_preserved_and_deduplicated() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2020, note="a"
                ),
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:2", since=2024, note="b"
                ),
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    alice = session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    pairs = alice.friends.with_edges()
    assert len(pairs) == 2
    assert pairs[0][0] is pairs[1][0]
    assert pairs[0][1] is not pairs[1][1]
    assert [(e.since, e.note) for _, e in pairs] == [(2020, "a"), (2024, "b")]
    assert len(bridge.executed_queries) == 2


def test_cardinality_one_violation_and_valid_cases() -> None:
    def responder_violation(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "m1",
                    "name": "M1",
                    "age": 50,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                },
                {
                    "__voyager_src_key": "p1",
                    "id": "m2",
                    "name": "M2",
                    "age": 55,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:3",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                },
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    session_bad = Session(bridge=DispatchSyncBridge(responder_violation), dialect="cypher")
    with pytest.raises(VoyagerError) as exc_info:
        session_bad.query(EagerPerson).options(selectinload(EagerPerson.mentor)).all()
    assert exc_info.value.code == "SCHEMA_ERROR"

    def responder_ok(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "m1",
                    "name": "M1",
                    "age": 50,
                    "role": None,
                    "department": None,
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                }
            ]
        return [
            _cypher_person_row("p1", "Alice", 30, eid="4:n:1"),
            _cypher_person_row("p2", "Bob", 25, eid="4:n:4"),
        ]

    session_ok = Session(bridge=DispatchSyncBridge(responder_ok), dialect="cypher")
    people = session_ok.query(EagerPerson).options(selectinload(EagerPerson.mentor)).all()
    assert people[0].mentor.one() is not None
    assert people[1].mentor.one() is None


def test_age_agtype_scalar_decoding_and_renamed_fields() -> None:
    def age_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": '"p1"',
                    "id": '"e1"',
                    "name": '"Eve"',
                    "age": "29",
                    "role": '"Architect"',
                    "department": "null",
                    "__voyager_rel_since": "2023",
                    "__voyager_rel_note": '"mentor"',
                    "__voyager_dst_eid": "844424930131970",
                    "__voyager_dst_labels": '["ZzImpl294dPerson", "ZzImpl294dEmployee"]',
                    "__voyager_rel_eid": "1125899906842625",
                }
            ]
        return [
            {
                "id": "p1",
                "name": "Alice",
                "age": 30,
                "role": None,
                "department": None,
                "__voyager_eid": 844424930131969,
                "__voyager_labels": ["ZzImpl294dPerson"],
            }
        ]

    age_session = Session(
        bridge=DispatchSyncBridge(age_responder), dialect="age", graph_name="age_graph"
    )
    alice = age_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    pairs = alice.friends.with_edges()
    assert len(pairs) == 1
    eve, edge = pairs[0]
    assert type(eve) is EagerEmployee
    assert (eve.id, eve.name, eve.age, eve.role) == ("e1", "Eve", 29, "Architect")
    assert (edge.since, edge.note, edge._raw_id) == (2023, "mentor", 1125899906842625)

    # Renamed fields via Field(name=...) on source key, target, and edge
    def renamed_responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.personId IN $keys" in stmt:
            assert params == {"keys": ["r1"]}
            assert "src.personId AS __voyager_src_key" in stmt
            assert "dst.personId AS person_id" in stmt
            assert "dst.fullName AS full_name" in stmt
            assert "rel.sinceYear AS __voyager_rel_since_year" in stmt
            return [
                {
                    "__voyager_src_key": "r1",
                    "person_id": "r2",
                    "full_name": "Bob Renamed",
                    "__voyager_rel_since_year": 2024,
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dRenamedPerson"],
                    "__voyager_rel_eid": "5:r:1",
                }
            ]
        return [
            {
                "person_id": "r1",
                "full_name": "Alice Renamed",
                "__voyager_eid": "4:n:1",
                "__voyager_labels": ["ZzImpl294dRenamedPerson"],
            }
        ]

    ren_session = Session(bridge=DispatchSyncBridge(renamed_responder), dialect="cypher")
    r1 = (
        ren_session.query(EagerRenamedPerson)
        .options(selectinload(EagerRenamedPerson.links))
        .all()[0]
    )
    r_pairs = r1.links.with_edges()
    assert r_pairs[0][0].full_name == "Bob Renamed"
    assert r_pairs[0][1].since_year == 2024


def test_transactions_read_only_and_disabled_identity_map() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2021
                )
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    # Read-only session
    ro_bridge = DispatchSyncBridge(responder)
    ro_session = Session(bridge=ro_bridge, dialect="cypher", read_only=True)
    ro_people = ro_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert [f.id for f in ro_people[0].friends.all()] == ["p2"]
    assert len(ro_bridge.executed_queries) == 2

    # Transaction commit preserves cache; rollback clears cache populated inside tx
    tx_bridge = DispatchSyncBridge(responder)
    tx_session = Session(bridge=tx_bridge, dialect="cypher")
    with tx_session.transaction():
        p_ok = tx_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
        assert p_ok.friends.is_loaded is True
    assert p_ok.friends.is_loaded is True

    tx_session.clear()
    with pytest.raises(RuntimeError, match="abort"):
        with tx_session.transaction():
            p_rb = tx_session.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
            assert p_rb.friends.is_loaded is True
            raise RuntimeError("abort")
    assert p_rb.friends.is_loaded is False

    # enable_identity_map=False still caches on returned parents and terminates on cycles
    def cycle_responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            keys = cast(list[str], params["keys"])
            if keys == ["p1"]:
                return [
                    _cypher_selectin_friend_row(
                        "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1"
                    )
                ]
            if keys == ["p2"]:
                return [
                    _cypher_selectin_friend_row(
                        "p2", "p1", "Alice", 30, dst_eid="4:n:1", rel_eid="5:r:2"
                    )
                ]
            return []
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    no_id_bridge = DispatchSyncBridge(cycle_responder)
    no_id_session = Session(bridge=no_id_bridge, dialect="cypher", enable_identity_map=False)
    res = (
        no_id_session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends).selectinload(EagerPerson.friends))
        .all()
    )
    assert len(no_id_bridge.executed_queries) == 3
    assert res[0].friends.is_loaded is True
    assert res[0].friends.all()[0].friends.is_loaded is True
    assert res[0].friends.all()[0].friends.all()[0].id == "p1"
    assert res[0].friends.all()[0].friends.all()[0] is not res[0]
    assert len(no_id_bridge.executed_queries) == 3


def test_where_order_skip_limit_chaining_with_options() -> None:
    def responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert params == {"keys": ["p2"]}
            return [
                _cypher_selectin_friend_row(
                    "p2", "p3", "Carol", 28, dst_eid="4:n:3", rel_eid="5:r:2"
                )
            ]
        assert "SKIP 1 LIMIT 1" in stmt
        return [_cypher_person_row("p2", "Bob", 25, eid="4:n:2")]

    bridge = DispatchSyncBridge(responder)
    session = Session(bridge=bridge, dialect="cypher")
    people = (
        session.query(EagerPerson)
        .options(selectinload(EagerPerson.friends))
        .where(EagerPerson.age >= 20)
        .order_by(EagerPerson.id)
        .skip(1)
        .limit(1)
        .all()
    )
    assert len(people) == 1
    assert people[0].id == "p2"
    assert [f.id for f in people[0].friends.all()] == ["p3"]
    assert len(bridge.executed_queries) == 2


def test_falkordb_bolt_autodetect_selectinload_sync_and_async() -> None:
    def _make_sync_driver(
        *, agent: str, metadata: dict[str, str], responder: QueryResponder
    ) -> tuple[object, list[tuple[str, dict[str, object]]], list[int]]:
        recorded: list[tuple[str, dict[str, object]]] = []
        probe_count = [0]

        class FakeBoltResult:
            def __init__(self, rows: list[dict[str, object]]) -> None:
                self._rows = rows
                self._keys = list(rows[0].keys()) if rows else []

            def keys(self) -> list[str]:
                return self._keys

            def __iter__(self):
                return iter(self._rows)

            def consume(self) -> object:
                return SimpleNamespace(
                    counters=SimpleNamespace(nodes_created=0, properties_set=0),
                    result_available_after=1,
                    result_consumed_after=1,
                    gql_status_objects=[],
                )

        class FakeBoltSession:
            def __enter__(self) -> FakeBoltSession:
                return self

            def __exit__(self, *_args: object) -> None:
                return None

            def run(
                self, statement: str, parameters: dict[str, object] | None = None
            ) -> FakeBoltResult:
                params = dict(parameters or {})
                recorded.append((statement, params))
                return FakeBoltResult(responder(statement, params))

        def get_server_info() -> object:
            probe_count[0] += 1
            return SimpleNamespace(agent=agent, protocol_version=(5, 4), _metadata=metadata)

        driver = SimpleNamespace(
            session=lambda **_kw: FakeBoltSession(),
            get_server_info=get_server_info,
        )
        return driver, recorded, probe_count

    def _make_async_driver(
        *, agent: str, metadata: dict[str, str], responder: QueryResponder
    ) -> tuple[object, list[tuple[str, dict[str, object]]], list[int]]:
        recorded: list[tuple[str, dict[str, object]]] = []
        probe_count = [0]

        class FakeAsyncBoltResult:
            def __init__(self, rows: list[dict[str, object]]) -> None:
                self._rows = rows
                self._keys = list(rows[0].keys()) if rows else []

            def keys(self) -> list[str]:
                return self._keys

            async def __aiter__(self):
                for row in self._rows:
                    yield row

            async def consume(self) -> object:
                return SimpleNamespace(
                    counters=SimpleNamespace(nodes_created=0, properties_set=0),
                    result_available_after=1,
                    result_consumed_after=1,
                    gql_status_objects=[],
                )

        class FakeAsyncBoltSession:
            async def __aenter__(self) -> FakeAsyncBoltSession:
                return self

            async def __aexit__(self, *_args: object) -> None:
                return None

            async def run(
                self, statement: str, parameters: dict[str, object] | None = None
            ) -> FakeAsyncBoltResult:
                params = dict(parameters or {})
                recorded.append((statement, params))
                return FakeAsyncBoltResult(responder(statement, params))

        async def get_server_info() -> object:
            probe_count[0] += 1
            return SimpleNamespace(agent=agent, protocol_version=(5, 4), _metadata=metadata)

        driver = SimpleNamespace(
            session=lambda **_kw: FakeAsyncBoltSession(),
            get_server_info=get_server_info,
        )
        return driver, recorded, probe_count

    def falkor_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        assert "elementId(" not in stmt, f"FalkorDB must not emit elementId: {stmt}"
        if "WHERE src.id IN $keys" in stmt:
            assert "id(dst) AS __voyager_dst_eid" in stmt
            assert "id(rel) AS __voyager_rel_eid" in stmt
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "p2",
                    "name": "Bob",
                    "age": 25,
                    "role": None,
                    "department": None,
                    "__voyager_rel_since": 2023,
                    "__voyager_rel_note": "fk",
                    "__voyager_dst_eid": 202,
                    "__voyager_dst_labels": ["ZzImpl294dPerson"],
                    "__voyager_rel_eid": 303,
                }
            ]
        assert "id(eagerperson) AS __voyager_eid" in stmt
        return [
            {
                "id": "p1",
                "name": "Alice",
                "age": 30,
                "role": None,
                "department": None,
                "__voyager_eid": 101,
                "__voyager_labels": ["ZzImpl294dPerson"],
            }
        ]

    falkor_meta = {
        "server": "Neo4j/5.13.0",
        "connection_id": "b6f1f089-fc05-472f-a5c5-dccf08c26c8e",
    }
    sync_fk_drv, sync_fk_queries, sync_fk_probes = _make_sync_driver(
        agent="Neo4j/5.13.0", metadata=falkor_meta, responder=falkor_responder
    )
    sync_fk_sess = Session(bridge=Neo4jBoltBridge(sync_fk_drv))
    res = sync_fk_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert sync_fk_probes[0] == 1
    assert len(sync_fk_queries) == 2
    assert res[0].friends.all()[0]._raw_id == 202
    assert res[0].friends.with_edges()[0][1]._raw_id == 303
    # Second call reuses cached server probe (0 extra probes)
    sync_fk_sess.clear()
    sync_fk_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert sync_fk_probes[0] == 1
    assert len(sync_fk_queries) == 4

    def neo4j_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "elementId(dst) AS __voyager_dst_eid" in stmt
            assert "elementId(rel) AS __voyager_rel_eid" in stmt
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2022
                )
            ]
        assert "elementId(eagerperson) AS __voyager_eid" in stmt
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    sync_neo_drv, sync_neo_queries, sync_neo_probes = _make_sync_driver(
        agent="Neo4j/5.26.33", metadata={"server": "Neo4j/5.26.33"}, responder=neo4j_responder
    )
    sync_neo_sess = Session(bridge=Neo4jBoltBridge(sync_neo_drv))
    neo_res = sync_neo_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert sync_neo_probes[0] == 1
    assert len(sync_neo_queries) == 2
    assert neo_res[0].friends.all()[0].element_id == "4:n:2"

    import asyncio

    async def _check_async() -> None:
        async_fk_drv, async_fk_queries, async_fk_probes = _make_async_driver(
            agent="Neo4j/5.13.0", metadata=falkor_meta, responder=falkor_responder
        )
        async_fk_sess = AsyncSession(bridge=AsyncNeo4jBoltBridge(async_fk_drv))
        ares = (
            await async_fk_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
        )
        assert async_fk_probes[0] == 1
        assert len(async_fk_queries) == 2
        assert (await ares[0].friends.all())[0]._raw_id == 202
        async_fk_sess.clear()
        await async_fk_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
        assert async_fk_probes[0] == 1
        assert len(async_fk_queries) == 4

        async_neo_drv, async_neo_queries, async_neo_probes = _make_async_driver(
            agent="Neo4j/5.26.33", metadata={"server": "Neo4j/5.26.33"}, responder=neo4j_responder
        )
        async_neo_sess = AsyncSession(bridge=AsyncNeo4jBoltBridge(async_neo_drv))
        aneo_res = (
            await async_neo_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
        )
        assert async_neo_probes[0] == 1
        assert len(async_neo_queries) == 2
        assert (await aneo_res[0].friends.all())[0].element_id == "4:n:2"

    asyncio.run(_check_async())


def test_overridden_descriptor_none_unhashable_pk_and_duplicate_parents() -> None:
    zero_bridge = DispatchSyncBridge(lambda _s, _p: [])
    zero_sess = Session(bridge=zero_bridge, dialect="cypher")
    with pytest.raises(VoyagerError) as exc_override:
        zero_sess.query(EagerOverrideSub).options(selectinload(EagerOverrideBase.friends))
    assert exc_override.value.code == "SCHEMA_ERROR"
    assert len(zero_bridge.executed_queries) == 0

    # Using the overriding descriptor on the subclass works cleanly
    ok_override_bridge = DispatchSyncBridge(
        lambda stmt, _p: (
            [_cypher_selectin_friend_row("o1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1")]
            if "WHERE src.id IN $keys" in stmt
            else [
                {
                    "id": "o1",
                    "__voyager_eid": "4:n:10",
                    "__voyager_labels": ["ZzImpl294dOverrideBase", "ZzImpl294dOverrideSub"],
                }
            ]
        )
    )
    ok_override_sess = Session(bridge=ok_override_bridge, dialect="cypher")
    ov_res = (
        ok_override_sess.query(EagerOverrideSub)
        .options(selectinload(EagerOverrideSub.friends))
        .all()
    )
    assert [f.id for f in ov_res[0].friends.all()] == ["p2"]

    # Null parent PK -> SCHEMA_ERROR
    null_bridge = DispatchSyncBridge(
        lambda _s, _p: [
            {
                "id": None,
                "name": "MissingPk",
                "__voyager_eid": "4:n:91",
                "__voyager_labels": ["ZzImpl294dNullPk"],
            }
        ]
    )
    null_sess = Session(bridge=null_bridge, dialect="cypher")
    with pytest.raises(VoyagerError) as exc_null:
        null_sess.query(EagerNullPkPerson).options(selectinload(EagerNullPkPerson.friends)).all()
    assert exc_null.value.code == "SCHEMA_ERROR"

    # Unhashable parent PK -> SCHEMA_ERROR
    unhash_bridge = DispatchSyncBridge(
        lambda _s, _p: [
            {
                "id": ["unhashable"],
                "name": "BadPk",
                "__voyager_eid": "4:n:92",
                "__voyager_labels": ["ZzImpl294dUnhashablePk"],
            }
        ]
    )
    unhash_sess = Session(bridge=unhash_bridge, dialect="cypher")
    with pytest.raises(VoyagerError) as exc_unhash:
        unhash_sess.query(EagerUnhashablePkPerson).options(
            selectinload(EagerUnhashablePkPerson.friends)
        ).all()
    assert exc_unhash.value.code == "SCHEMA_ERROR"

    # Duplicate parents with enable_identity_map=False deduplicate $keys and populate all parents
    seen_keys: list[list[str]] = []

    def dup_responder(stmt: str, params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            seen_keys.append(list(cast(list[str], params["keys"])))
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2022
                )
            ]
        return [
            _cypher_person_row("p1", "Alice", 30, eid="4:n:1"),
            _cypher_person_row("p1", "Alice", 30, eid="4:n:1"),
        ]

    dup_sess = Session(
        bridge=DispatchSyncBridge(dup_responder), dialect="cypher", enable_identity_map=False
    )
    dup_parents = dup_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert len(dup_parents) == 2
    assert dup_parents[0] is not dup_parents[1]
    assert seen_keys == [["p1"]]
    assert [f.id for f in dup_parents[0].friends.all()] == ["p2"]
    assert [f.id for f in dup_parents[1].friends.all()] == ["p2"]


def test_iso_gql_metadata_omission_model_override_and_keyless_target() -> None:
    def iso_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "__voyager_dst_eid" not in stmt
            assert "__voyager_dst_labels" not in stmt
            assert "__voyager_rel_eid" not in stmt
            assert "elementId(" not in stmt
            assert "labels(" not in stmt
            assert "role" not in stmt
            assert "department" not in stmt
            return [
                {
                    "__voyager_src_key": "p1",
                    "id": "e1",
                    "name": "Eve",
                    "age": 29,
                    "__voyager_rel_since": 2024,
                    "__voyager_rel_note": "gql",
                }
            ]
        return [{"id": "p1", "name": "Alice", "age": 30}]

    iso_sess = Session(bridge=DispatchSyncBridge(iso_responder), dialect="iso_gql")
    iso_people = iso_sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()
    assert type(iso_people[0].friends.all()[0]) is EagerPerson
    assert iso_people[0].friends.with_edges()[0][1].note == "gql"

    # session.query(Base, model=Sub).options(...)
    def override_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "ZZ_IMPL294D_DESK" in stmt
            return [_cypher_selectin_company_row("e1", "c1", "DeskCorp", dst_eid="4:c:1")]
        return [
            {
                "id": "e1",
                "name": "Ada",
                "age": 31,
                "role": "Lead",
                "department": "Core",
                "__voyager_eid": "4:n:1",
                "__voyager_labels": ["ZzImpl294dPerson", "ZzImpl294dEmployee"],
            }
        ]

    ov_bridge = DispatchSyncBridge(override_responder)
    ov_sess = Session(bridge=ov_bridge, dialect="cypher")
    ov_rows = (
        ov_sess.query(EagerPerson, model=EagerEmployee)
        .options(selectinload(EagerEmployee.desk))
        .all()
    )
    assert type(ov_rows[0]) is EagerEmployee
    assert [c.name for c in ov_rows[0].desk.all()] == ["DeskCorp"]
    assert len(ov_bridge.executed_queries) == 2

    # PK-less targets hydrate cleanly via selectinload
    def keyless_target_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                {
                    "__voyager_src_key": "o1",
                    "name": "vip",
                    "__voyager_dst_eid": "4:n:50",
                    "__voyager_dst_labels": ["ZzImpl294dKeyless"],
                }
            ]
        return [
            {
                "id": "o1",
                "__voyager_eid": "4:n:1",
                "__voyager_labels": ["ZzImpl294dOwnerKeyless"],
            }
        ]

    kt_bridge = DispatchSyncBridge(keyless_target_responder)
    kt_sess = Session(bridge=kt_bridge, dialect="cypher")
    owners = (
        kt_sess.query(EagerOwnerWithKeylessTarget)
        .options(selectinload(EagerOwnerWithKeylessTarget.tags))
        .all()
    )
    assert [t.name for t in owners[0].tags.all()] == ["vip"]
    assert len(kt_bridge.executed_queries) == 2


def test_incoming_undirected_self_loop_and_lazy_parity() -> None:
    def incoming_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "<-[rel:ZZ_IMPL294D_KNOWS]-" in stmt
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2021, note="in"
                )
            ]
        if "ZZ_IMPL294D_KNOWS" in stmt:
            return [
                {
                    "id": "p2",
                    "name": "Bob",
                    "age": 25,
                    "__voyager_rel_since": 2021,
                    "__voyager_rel_note": "in",
                    "__voyager_rel_eid": "5:r:1",
                }
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    in_sess = Session(bridge=DispatchSyncBridge(incoming_responder), dialect="cypher")
    p1 = in_sess.query(EagerPerson).options(selectinload(EagerPerson.followers)).all()[0]
    eager_edges = [(t.id, e.since, e.note) for t, e in p1.followers.with_edges()]
    lazy_edges = [(t.id, e.since, e.note) for t, e in p1.followers.with_edges(refresh=True)]
    assert eager_edges == lazy_edges == [("p2", 2021, "in")]

    # Undirected parity vs lazy
    def undirected_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            assert "-[rel:ZZ_IMPL294D_KNOWS]-(" in stmt
            return [
                {
                    "__voyager_src_key": "u1",
                    "id": "u2",
                    "name": "Bob",
                    "__voyager_rel_since": 2022,
                    "__voyager_rel_note": "undir",
                    "__voyager_dst_eid": "4:n:2",
                    "__voyager_dst_labels": ["ZzImpl294dUndirectedPerson"],
                    "__voyager_rel_eid": "5:r:2",
                }
            ]
        if "ZZ_IMPL294D_KNOWS" in stmt:
            return [
                {
                    "id": "u2",
                    "name": "Bob",
                    "__voyager_rel_since": 2022,
                    "__voyager_rel_note": "undir",
                    "__voyager_rel_eid": "5:r:2",
                }
            ]
        return [
            {
                "id": "u1",
                "name": "Alice",
                "__voyager_eid": "4:n:1",
                "__voyager_labels": ["ZzImpl294dUndirectedPerson"],
            }
        ]

    undir_sess = Session(bridge=DispatchSyncBridge(undirected_responder), dialect="cypher")
    u1 = (
        undir_sess.query(EagerUndirectedPerson)
        .options(selectinload(EagerUndirectedPerson.any_knows))
        .all()[0]
    )
    assert (
        [(t.id, e.since, e.note) for t, e in u1.any_knows.with_edges()]
        == [(t.id, e.since, e.note) for t, e in u1.any_knows.with_edges(refresh=True)]
        == [("u2", 2022, "undir")]
    )

    # Self-loop 2-hop cycle preserves identity and query counts
    def self_loop_responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1",
                    "p1",
                    "Alice",
                    30,
                    dst_eid="4:n:1",
                    rel_eid="5:r:9",
                    since=2024,
                    note="self",
                )
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    sl_bridge = DispatchSyncBridge(self_loop_responder)
    sl_sess = Session(bridge=sl_bridge, dialect="cypher")
    sl_p1 = (
        sl_sess.query(EagerPerson)
        .options(selectinload(EagerPerson.friends).selectinload(EagerPerson.friends))
        .all()[0]
    )
    assert sl_p1.friends.all()[0] is sl_p1
    assert sl_p1.friends.with_edges()[0][1].note == "self"
    assert len(sl_bridge.executed_queries) == 3


def test_cache_invalidation_uow_rollback_flush_and_evict() -> None:
    def responder(stmt: str, _params: dict[str, object]) -> list[dict[str, object]]:
        if "WHERE src.id IN $keys" in stmt:
            return [
                _cypher_selectin_friend_row(
                    "p1", "p2", "Bob", 25, dst_eid="4:n:2", rel_eid="5:r:1", since=2021
                )
            ]
        return [_cypher_person_row("p1", "Alice", 30, eid="4:n:1")]

    sess = Session(bridge=DispatchSyncBridge(responder), dialect="cypher")

    # 1. UnitOfWork rollback clears cache populated inside UoW
    with pytest.raises(RuntimeError, match="uow-abort"):
        with sess.unit_of_work():
            p_in = sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
            assert p_in.friends.is_loaded is True
            raise RuntimeError("uow-abort")
    assert p_in.friends.is_loaded is False

    # 2. UnitOfWork rollback restores pre-UoW eager-loaded cache invalidated inside UoW
    sess.clear()
    p_pre = sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    assert p_pre.friends.is_loaded is True
    with pytest.raises(RuntimeError, match="uow-restore"):
        with sess.unit_of_work():
            sess.evict(p_pre)
            assert p_pre.friends.is_loaded is False
            raise RuntimeError("uow-restore")
    assert p_pre.friends.is_loaded is True

    # 3. session.flush() of staged connect() invalidates parent's cache
    bob = p_pre.friends.all()[0]
    carol = EagerPerson(id="p3", name="Carol", age=28)
    sess.register(carol)
    p_pre.friends.connect(carol)
    sess.flush()
    assert p_pre.friends.is_loaded is False

    # 4. session.evict(parent) and session.evict(target) invalidate loaded caches
    sess.clear()
    p_ev1 = sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    assert p_ev1.friends.is_loaded is True
    sess.evict(p_ev1)
    assert p_ev1.friends.is_loaded is False

    sess.clear()
    p_ev2 = sess.query(EagerPerson).options(selectinload(EagerPerson.friends)).all()[0]
    bob = p_ev2.friends.all()[0]
    assert p_ev2.friends.is_loaded is True
    sess.evict(bob)
    assert p_ev2.friends.is_loaded is False


# ---------------------------------------------------------------------------
# Live tests across all graph and SQL/PGQ engines
# ---------------------------------------------------------------------------


class LiveEagerCompany(Node):
    __labels__ = ["ZzImpl294dLiveCompany"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]


class LiveEagerPerson(Node):
    __labels__ = ["ZzImpl294dLivePerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[LiveEagerPerson] = RelationshipTo(
        target="LiveEagerPerson", rel_type="ZZ_IMPL294D_LIVE_KNOWS", model=EagerKnows
    )
    followers: RelationshipFrom[LiveEagerPerson] = RelationshipFrom(
        target="LiveEagerPerson", rel_type="ZZ_IMPL294D_LIVE_KNOWS", model=EagerKnows
    )
    employer: RelationshipTo[LiveEagerCompany] = RelationshipTo(
        target="LiveEagerCompany", rel_type="ZZ_IMPL294D_LIVE_WORKS_AT"
    )
    mentor: RelationshipTo[LiveEagerPerson] = RelationshipTo(
        target="LiveEagerPerson", rel_type="ZZ_IMPL294D_LIVE_MENTOR", cardinality="one"
    )


class LiveEagerEmployee(LiveEagerPerson):
    __labels__ = ["ZzImpl294dLivePerson", "ZzImpl294dLiveEmployee"]

    role: Mapped[str] = Field(default="engineer")


def _cleanup_live_cypher_tag(session: Session, tag: str) -> None:
    for label in ("ZzImpl294dLivePerson", "ZzImpl294dLiveCompany"):
        session.execute(
            Query.match_node("n", labels=[label])
            .where(prop("n", "id").startswith(tag))
            .detach_delete("n")
        )


def _assert_live_graph_eager_suite(
    session: Session, *, tag: str, supports_multi_label: bool = True
) -> None:
    _cleanup_live_cypher_tag(session, tag)
    alice = LiveEagerPerson(id=f"{tag}_a", name="Alice", age=30)
    bob: LiveEagerPerson = (
        LiveEagerEmployee(id=f"{tag}_b", name="Bob", age=25, role="Principal")
        if supports_multi_label
        else LiveEagerPerson(id=f"{tag}_b", name="Bob", age=25)
    )
    carol = LiveEagerPerson(id=f"{tag}_c", name="Carol", age=28)
    dave = LiveEagerPerson(id=f"{tag}_d", name="Dave", age=35)
    acme = LiveEagerCompany(id=f"{tag}_comp", name="Acme")

    for entity in (alice, bob, carol, dave, acme):
        session.register(entity)
    session.flush()

    # Graph:
    # alice -> bob (2 parallel edges: 2020, 2024)
    # bob -> alice (2021) [cycle!]
    # bob -> acme
    # alice -> carol (mentor) and alice -> dave (mentor) [cardinality="one" violation check]
    alice.friends.connect(bob, properties={"since": 2020, "note": "first"})
    alice.friends.connect(bob, properties={"since": 2024, "note": "second"})
    bob.friends.connect(alice, properties={"since": 2021, "note": "back"})
    bob.employer.connect(acme)
    alice.mentor.connect(carol)
    alice.mentor.connect(dave)
    session.flush()

    recorded: list[tuple[str, dict[str, object]]] = []
    handle = session.add_hook(
        before_execute=lambda stmt, params: recorded.append((stmt, dict(params)))
    )
    try:
        # 1. 1-hop selectinload -> exact 2 queries, polymorphic target + parallel edges + 0-neighbor
        session.clear()
        recorded.clear()
        loaded = (
            session.query(LiveEagerPerson)
            .where(LiveEagerPerson.id.in_([alice.id, carol.id]))
            .order_by(LiveEagerPerson.id)
            .options(selectinload(LiveEagerPerson.friends))
            .all()
        )
        assert len(recorded) == 2
        assert [p.id for p in loaded] == [alice.id, carol.id]
        a_loaded, c_loaded = loaded
        assert a_loaded.friends.is_loaded is True
        assert c_loaded.friends.is_loaded is True
        assert [f.id for f in a_loaded.friends.all()] == [bob.id, bob.id]
        if supports_multi_label:
            assert type(a_loaded.friends.all()[0]) is LiveEagerEmployee
            assert cast(LiveEagerEmployee, a_loaded.friends.all()[0]).role == "Principal"
        else:
            assert type(a_loaded.friends.all()[0]) is LiveEagerPerson
        assert c_loaded.friends.all() == []
        edges = a_loaded.friends.with_edges()
        assert len(edges) == 2
        assert edges[0][0] is edges[1][0]
        assert edges[0][1] is not edges[1][1]
        assert sorted((e.since, e.note or "") for _, e in edges) == [
            (2020, "first"),
            (2024, "second"),
        ]
        # Still 2 queries total after reading .all() and .with_edges()
        assert len(recorded) == 2
        # Lazy refresh parity
        lazy_edges = a_loaded.friends.with_edges(refresh=True)
        assert sorted((e.since, e.note or "") for _, e in lazy_edges) == [
            (2020, "first"),
            (2024, "second"),
        ]

        # 2. Overlapping 2-hop paths -> exact 4 queries
        session.clear()
        recorded.clear()
        loaded_overlap = (
            session.query(LiveEagerPerson)
            .where(LiveEagerPerson.id == alice.id)
            .options(
                selectinload("friends.followers"),
                selectinload("friends.employer"),
            )
            .all()
        )
        assert len(recorded) == 4
        a_ov = loaded_overlap[0]
        b_ov = a_ov.friends.all()[0]
        assert b_ov.followers.all()[0] is a_ov
        assert b_ov.employer.all()[0].name == "Acme"
        assert len(recorded) == 4

        # 3. Cyclic 2-hop -> exact 3 queries, cycle identity
        session.clear()
        recorded.clear()
        loaded_cyc = (
            session.query(LiveEagerPerson)
            .where(LiveEagerPerson.id == alice.id)
            .options(selectinload(LiveEagerPerson.friends).selectinload(LiveEagerPerson.friends))
            .all()
        )
        assert len(recorded) == 3
        a_cyc = loaded_cyc[0]
        b_cyc = a_cyc.friends.all()[0]
        assert b_cyc.friends.all()[0] is a_cyc
        assert len(recorded) == 3

        # 4. .first() -> exact 2 queries, $keys length 1, parent statement unchanged
        session.clear()
        recorded.clear()
        first_p = (
            session.query(LiveEagerPerson)
            .where(LiveEagerPerson.id.in_([alice.id, carol.id]))
            .order_by(LiveEagerPerson.id)
            .options(selectinload(LiveEagerPerson.friends))
            .first()
        )
        assert first_p is not None and first_p.id == alice.id
        assert len(recorded) == 2
        assert recorded[1][1] == {"keys": [alice.id]}
        assert "LIMIT" not in recorded[0][0]

        # 5. 0 parent rows -> exact 1 query
        session.clear()
        recorded.clear()
        none_rows = (
            session.query(LiveEagerPerson)
            .where(LiveEagerPerson.id == f"{tag}_missing")
            .options(selectinload(LiveEagerPerson.friends))
            .all()
        )
        assert none_rows == []
        assert len(recorded) == 1

        # 6. cardinality="one" violation -> SCHEMA_ERROR
        session.clear()
        with pytest.raises(VoyagerError) as exc_info:
            (
                session.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(selectinload(LiveEagerPerson.mentor))
                .all()
            )
        assert exc_info.value.code == "SCHEMA_ERROR"
    finally:
        session.remove_hook(handle)
        _cleanup_live_cypher_tag(session, tag)


def _open_live_graph_session(
    engine: str,
) -> tuple[Session, str, Callable[[], None]]:
    tag = f"zz_impl294d_{engine}_{uuid.uuid4().hex[:8]}"
    if engine == "neo4j":
        if not _port_open(7687):
            _skip_or_fail(f"Neo4j not reachable on {HOST}:7687")
        session = Session(f"bolt://neo4j:{PW}@{HOST}:7687", dialect="cypher", pool_size=1)
        return session, tag, session.close

    if engine == "neo4j_2026_cypher":
        if not _port_open(7691):
            _skip_or_fail(f"Neo4j 2026.04 not reachable on {HOST}:7691")
        session = Session(f"bolt://neo4j:{PW}@{HOST}:7691", dialect="cypher", pool_size=1)
        return session, tag, session.close

    if engine == "neo4j_2026_cypher25":
        if not _port_open(7691):
            _skip_or_fail(f"Neo4j 2026.04 not reachable on {HOST}:7691")
        session = Session(f"bolt://neo4j:{PW}@{HOST}:7691", dialect="cypher_25", pool_size=1)
        return session, tag, session.close

    if engine == "memgraph":
        if not _port_open(7688):
            _skip_or_fail(f"Memgraph not reachable on {HOST}:7688")
        session = Session(f"bolt://{HOST}:7688", dialect="cypher", pool_size=1)
        return session, tag, session.close

    if engine == "falkordb_redis":
        if not _port_open(6379):
            _skip_or_fail(f"FalkorDB Redis not reachable on {HOST}:6379")
        redis_pkg = pytest.importorskip("redis")
        graph_name = f"zz_impl294d_falkor_{uuid.uuid4().hex[:8]}"
        client = redis_pkg.Redis(host=HOST, port=6379, decode_responses=True)
        session = Session(
            f"falkordb://{HOST}:6379/{graph_name}",
            dialect="falkordb",
            graph_name=graph_name,
            pool_size=1,
        )

        def _close_falkor_redis() -> None:
            session.close()
            try:
                client.delete(graph_name)
            finally:
                client.close()

        return session, tag, _close_falkor_redis

    if engine == "falkordb_bolt":
        if not _port_open(7689):
            _skip_or_fail(f"FalkorDB Bolt not reachable on {HOST}:7689")
        session = Session(f"bolt://{HOST}:7689", dialect="falkordb", pool_size=1)
        return session, tag, session.close

    if engine == "age":
        if not _port_open(5455):
            _skip_or_fail(f"Apache AGE not reachable on {HOST}:5455")
        psycopg = pytest.importorskip("psycopg")
        graph_name = f"zz_impl294d_age_{uuid.uuid4().hex[:8]}"
        uri = f"postgresql://postgres:{PW}@{HOST}:5455/voyager_graph"
        raw = psycopg.connect(uri, autocommit=True, connect_timeout=3)
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
        session = Session(
            f"age://postgres:{PW}@{HOST}:5455/voyager_graph?graph_name={graph_name}",
            dialect="age",
            graph_name=graph_name,
            pool_size=1,
        )

        def _close_age() -> None:
            session.close()
            try:
                with raw.cursor() as cur:
                    cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
            finally:
                raw.close()

        return session, tag, _close_age

    raise AssertionError(f"Unknown engine: {engine}")


@pytest.mark.live
@pytest.mark.parametrize(
    "engine",
    [
        "neo4j",
        "neo4j_2026_cypher",
        "neo4j_2026_cypher25",
        "memgraph",
        "falkordb_redis",
        "falkordb_bolt",
        "age",
    ],
)
def test_live_eager_loading_graph_engines(engine: str) -> None:
    session, tag, close = _open_live_graph_session(engine)
    try:
        _assert_live_graph_eager_suite(session, tag=tag, supports_multi_label=(engine != "age"))
    finally:
        close()


@pytest.mark.live
@pytest.mark.asyncio
async def test_live_async_eager_loading_neo4j() -> None:
    if not _port_open(7687):
        _skip_or_fail(f"Neo4j not reachable on {HOST}:7687")
    neo4j = pytest.importorskip("neo4j")
    tag = f"zz_impl294d_async_{uuid.uuid4().hex[:8]}"
    drv = neo4j.AsyncGraphDatabase.driver(f"bolt://{HOST}:7687", auth=("neo4j", PW))
    session = AsyncSession(bridge=AsyncNeo4jBoltBridge(drv), dialect="cypher")
    try:
        await session.execute(
            Query.match_node("n", labels=["ZzImpl294dLivePerson"])
            .where(prop("n", "id").startswith(tag))
            .detach_delete("n")
        )
        alice = LiveEagerPerson(id=f"{tag}_a", name="Alice", age=30)
        bob = LiveEagerEmployee(id=f"{tag}_b", name="Bob", age=25, role="Lead")
        for p in (alice, bob):
            session.register(p)
        await session.flush()
        alice.friends.connect(bob, properties={"since": 2022, "note": "async"})
        bob.friends.connect(alice, properties={"since": 2023, "note": "back"})
        await session.flush()

        recorded: list[tuple[str, dict[str, object]]] = []
        handle = session.add_hook(
            before_execute=lambda stmt, params: recorded.append((stmt, dict(params)))
        )
        try:
            session.clear()
            recorded.clear()
            people = (
                await session.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(
                    selectinload(LiveEagerPerson.friends).selectinload(LiveEagerPerson.friends)
                )
                .all()
            )
            assert len(recorded) == 3
            a_loaded = people[0]
            assert a_loaded.friends.is_loaded is True
            friends = await a_loaded.friends.all()
            assert len(friends) == 1
            assert type(friends[0]) is LiveEagerEmployee
            assert cast(LiveEagerEmployee, friends[0]).role == "Lead"
            assert (await friends[0].friends.all())[0] is a_loaded
            edges = await a_loaded.friends.with_edges()
            assert len(edges) == 1 and (edges[0][1].since, edges[0][1].note) == (2022, "async")
            assert len(recorded) == 3

            # .first()
            session.clear()
            recorded.clear()
            first_p = (
                await session.query(LiveEagerPerson)
                .where(LiveEagerPerson.id.in_([alice.id, bob.id]))
                .order_by(LiveEagerPerson.id)
                .options(selectinload(LiveEagerPerson.friends))
                .first()
            )
            assert first_p is not None and first_p.id == alice.id
            assert len(recorded) == 2
            assert recorded[1][1] == {"keys": [alice.id]}
        finally:
            session.remove_hook(handle)
    finally:
        await session.execute(
            Query.match_node("n", labels=["ZzImpl294dLivePerson"])
            .where(prop("n", "id").startswith(tag))
            .detach_delete("n")
        )
        await session.close()
        await drv.close()


class EagerLivePgqPerson(Node):
    __labels__ = ["ZzImpl294dPgqPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[EagerLivePgqPerson] = RelationshipTo(
        target="EagerLivePgqPerson", rel_type="ZZ_IMPL294D_PGQ_KNOWS", model=EagerPgqKnows
    )
    followers: RelationshipFrom[EagerLivePgqPerson] = RelationshipFrom(
        target="EagerLivePgqPerson", rel_type="ZZ_IMPL294D_PGQ_KNOWS", model=EagerPgqKnows
    )


@pytest.mark.live
def test_live_pg19_sql_pgq_eager_loading() -> None:
    if not _port_open(5456):
        _skip_or_fail(f"PostgreSQL 19 not reachable on {HOST}:5456")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    vtable = f"zz_impl294d_person_{suffix}"
    etable = f"zz_impl294d_knows_{suffix}"
    graph = f"zz_impl294d_pg_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:5456/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {vtable} (id TEXT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(
                f"INSERT INTO {vtable} VALUES "
                "('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28)"
            )
            cur.execute(
                f"CREATE TABLE {etable} ("
                "edge_id TEXT PRIMARY KEY, "
                f"src_id TEXT REFERENCES {vtable}(id), "
                f"dst_id TEXT REFERENCES {vtable}(id), "
                "since INTEGER)"
            )
            cur.execute(
                f"INSERT INTO {etable} VALUES ('e1', 'a1', 'b1', 2020), ('e2', 'b1', 'a1', 2021)"
            )
            cur.execute(
                f"CREATE PROPERTY GRAPH {graph} "
                f'VERTEX TABLES ({vtable} KEY (id) LABEL "ZzImpl294dPgqPerson" PROPERTIES (id, name, age)) '
                f"EDGE TABLES ({etable} KEY (edge_id) "
                f"SOURCE KEY (src_id) REFERENCES {vtable} (id) "
                f"DESTINATION KEY (dst_id) REFERENCES {vtable} (id) "
                'LABEL "ZZ_IMPL294D_PGQ_KNOWS" PROPERTIES (edge_id, since))'
            )

        session = Session(uri, dialect="sql_pgq", backend="native", graph_name=graph, pool_size=1)
        recorded: list[tuple[str, dict[str, object]]] = []
        handle = session.add_hook(
            before_execute=lambda stmt, params: recorded.append((stmt, dict(params)))
        )
        try:
            # 1-hop -> 2 queries
            loaded = (
                session.query(EagerLivePgqPerson)
                .where(EagerLivePgqPerson.id.in_(["a1", "c1"]))
                .order_by(EagerLivePgqPerson.id)
                .options(selectinload(EagerLivePgqPerson.friends))
                .all()
            )
            assert len(recorded) == 2
            a1, c1 = loaded
            assert a1.friends.is_loaded is True and c1.friends.is_loaded is True
            assert [f.id for f in a1.friends.all()] == ["b1"]
            assert c1.friends.all() == []
            edges = a1.friends.with_edges()
            assert len(edges) == 1 and (edges[0][1].edge_id, edges[0][1].since) == ("e1", 2020)
            assert len(recorded) == 2
            assert [f.id for f in a1.friends.all(refresh=True)] == ["b1"]

            # 2-hop cycle -> 3 queries
            session.clear()
            recorded.clear()
            cyc = (
                session.query(EagerLivePgqPerson)
                .where(EagerLivePgqPerson.id == "a1")
                .options(
                    selectinload(EagerLivePgqPerson.friends).selectinload(
                        EagerLivePgqPerson.friends
                    )
                )
                .all()
            )
            assert len(recorded) == 3
            assert cyc[0].friends.all()[0].friends.all()[0] is cyc[0]
            assert len(recorded) == 3

            # Overlapping 2-hop -> 4 queries
            session.clear()
            recorded.clear()
            overlap = (
                session.query(EagerLivePgqPerson)
                .where(EagerLivePgqPerson.id == "a1")
                .options(
                    selectinload("friends.followers"),
                    selectinload("friends.friends"),
                )
                .all()
            )
            assert len(recorded) == 4
            assert overlap[0].friends.all()[0].followers.all()[0] is overlap[0]
            assert len(recorded) == 4

            # .first() -> 2 queries, $keys length 1
            session.clear()
            recorded.clear()
            first_p = (
                session.query(EagerLivePgqPerson)
                .order_by(EagerLivePgqPerson.id)
                .options(selectinload(EagerLivePgqPerson.friends))
                .first()
            )
            assert first_p is not None and first_p.id == "a1"
            assert len(recorded) == 2
            assert recorded[1][1] == {"keys": ["a1"]}

            # 0 parents -> 1 query
            session.clear()
            recorded.clear()
            assert (
                session.query(EagerLivePgqPerson)
                .where(EagerLivePgqPerson.id == "missing")
                .options(selectinload(EagerLivePgqPerson.friends))
                .all()
                == []
            )
            assert len(recorded) == 1
        finally:
            session.remove_hook(handle)
            session.close()

        # Bridge backend on TEXT graph
        bridge_sess = Session(
            uri, dialect="sql_pgq", backend="bridge", graph_name=graph, pool_size=1
        )
        try:
            b_loaded = (
                bridge_sess.query(EagerLivePgqPerson)
                .where(EagerLivePgqPerson.id == "a1")
                .options(selectinload(EagerLivePgqPerson.friends))
                .all()
            )
            assert [f.id for f in b_loaded[0].friends.all()] == ["b1"]
            assert [f.id for f in b_loaded[0].friends.all(refresh=True)] == ["b1"]
        finally:
            bridge_sess.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
            cur.execute(f"DROP TABLE IF EXISTS {etable}")
            cur.execute(f"DROP TABLE IF EXISTS {vtable}")
        conn.close()


@pytest.mark.live
def test_live_pg19_sql_pgq_uuid_and_decimal_keys() -> None:
    if not _port_open(5456):
        _skip_or_fail(f"PostgreSQL 19 not reachable on {HOST}:5456")
    psycopg = pytest.importorskip("psycopg")

    class LivePgqUuidEdge(Relationship, type_name="ZZ_IMPL294D_PGQ_UUID_KNOWS"):
        edge_id: Mapped[uuid.UUID] = Field(primary_key=True)
        weight: Mapped[Decimal] = Field(default=Decimal("1.50"))

    class LivePgqUuidPerson(Node):
        __labels__ = ["ZzImpl294dPgqUuidPerson"]

        id: Mapped[uuid.UUID] = Field(primary_key=True)
        score: Mapped[Decimal]
        friends: RelationshipTo[LivePgqUuidPerson] = RelationshipTo(
            target="LivePgqUuidPerson",
            rel_type="ZZ_IMPL294D_PGQ_UUID_KNOWS",
            model=LivePgqUuidEdge,
        )

    class LivePgqDecimalPerson(Node):
        __labels__ = ["ZzImpl294dPgqDecPerson"]

        id: Mapped[Decimal] = Field(primary_key=True)
        name: Mapped[str]
        friends: RelationshipTo[LivePgqDecimalPerson] = RelationshipTo(
            target="LivePgqDecimalPerson",
            rel_type="ZZ_IMPL294D_PGQ_DEC_KNOWS",
        )

    suffix = uuid.uuid4().hex[:8]
    vt_u = f"zz_impl294d_up_{suffix}"
    et_u = f"zz_impl294d_uk_{suffix}"
    g_u = f"zz_impl294d_ug_{suffix}"
    vt_d = f"zz_impl294d_dp_{suffix}"
    et_d = f"zz_impl294d_dk_{suffix}"
    g_d = f"zz_impl294d_dg_{suffix}"
    u1, u2 = sorted([uuid.uuid4(), uuid.uuid4()])
    ue1 = uuid.uuid4()
    uri = f"postgresql://postgres:{PW}@{HOST}:5456/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {vt_u} (id UUID PRIMARY KEY, score NUMERIC(10, 2))")
            cur.execute(
                f"INSERT INTO {vt_u} VALUES (%s, %s), (%s, %s)",
                (u1, Decimal("10.25"), u2, Decimal("20.50")),
            )
            cur.execute(
                f"CREATE TABLE {et_u} ("
                "edge_id UUID PRIMARY KEY, "
                f"src_id UUID REFERENCES {vt_u}(id), "
                f"dst_id UUID REFERENCES {vt_u}(id), "
                "weight NUMERIC(10, 2))"
            )
            cur.execute(
                f"INSERT INTO {et_u} VALUES (%s, %s, %s, %s)", (ue1, u1, u2, Decimal("3.75"))
            )
            cur.execute(
                f"CREATE PROPERTY GRAPH {g_u} "
                f'VERTEX TABLES ({vt_u} KEY (id) LABEL "ZzImpl294dPgqUuidPerson" PROPERTIES (id, score)) '
                f"EDGE TABLES ({et_u} KEY (edge_id) SOURCE KEY (src_id) REFERENCES {vt_u}(id) "
                f"DESTINATION KEY (dst_id) REFERENCES {vt_u}(id) "
                'LABEL "ZZ_IMPL294D_PGQ_UUID_KNOWS" PROPERTIES (edge_id, weight))'
            )

            cur.execute(f"CREATE TABLE {vt_d} (id NUMERIC(10, 2) PRIMARY KEY, name TEXT)")
            cur.execute(f"INSERT INTO {vt_d} VALUES (1.25, 'DecA'), (2.50, 'DecB')")
            cur.execute(
                f"CREATE TABLE {et_d} ("
                "edge_id INTEGER PRIMARY KEY, "
                f"src_id NUMERIC(10, 2) REFERENCES {vt_d}(id), "
                f"dst_id NUMERIC(10, 2) REFERENCES {vt_d}(id))"
            )
            cur.execute(f"INSERT INTO {et_d} VALUES (1, 1.25, 2.50)")
            cur.execute(
                f"CREATE PROPERTY GRAPH {g_d} "
                f'VERTEX TABLES ({vt_d} KEY (id) LABEL "ZzImpl294dPgqDecPerson" PROPERTIES (id, name)) '
                f"EDGE TABLES ({et_d} KEY (edge_id) SOURCE KEY (src_id) REFERENCES {vt_d}(id) "
                f"DESTINATION KEY (dst_id) REFERENCES {vt_d}(id) "
                'LABEL "ZZ_IMPL294D_PGQ_DEC_KNOWS")'
            )

        for backend in ("native", "bridge"):
            s_uuid = Session(uri, dialect="sql_pgq", backend=backend, graph_name=g_u, pool_size=1)
            try:
                u_rows = (
                    s_uuid.query(LivePgqUuidPerson)
                    .order_by(LivePgqUuidPerson.id)
                    .options(selectinload(LivePgqUuidPerson.friends))
                    .all()
                )
                assert [f.id for f in u_rows[0].friends.all()] == [u2]
                assert [f.id for f in u_rows[0].friends.all(refresh=True)] == [u2]
                u_edges = u_rows[0].friends.with_edges()
                assert len(u_edges) == 1
                assert u_edges[0][1].edge_id == ue1
                assert u_edges[0][1].weight == Decimal("3.75")
            finally:
                s_uuid.close()

            s_dec = Session(uri, dialect="sql_pgq", backend=backend, graph_name=g_d, pool_size=1)
            try:
                d_rows = (
                    s_dec.query(LivePgqDecimalPerson)
                    .order_by(LivePgqDecimalPerson.id)
                    .options(selectinload(LivePgqDecimalPerson.friends))
                    .all()
                )
                assert [f.id for f in d_rows[0].friends.all()] == [Decimal("2.50")]
                assert [f.id for f in d_rows[0].friends.all(refresh=True)] == [Decimal("2.50")]
            finally:
                s_dec.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {g_u}")
            cur.execute(f"DROP TABLE IF EXISTS {et_u}")
            cur.execute(f"DROP TABLE IF EXISTS {vt_u}")
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {g_d}")
            cur.execute(f"DROP TABLE IF EXISTS {et_d}")
            cur.execute(f"DROP TABLE IF EXISTS {vt_d}")
        conn.close()


@pytest.mark.live
@pytest.mark.asyncio
async def test_live_falkordb_bolt_autodetect_and_neo4j_selectinload() -> None:
    if not _port_open(7689):
        _skip_or_fail(f"FalkorDB Bolt not reachable on {HOST}:7689")
    if not _port_open(7687):
        _skip_or_fail(f"Neo4j not reachable on {HOST}:7687")
    neo4j = pytest.importorskip("neo4j")

    tag = f"zz_impl294d_autodet_{uuid.uuid4().hex[:8]}"
    fk_uri = f"bolt://{HOST}:7689"
    neo_uri = f"bolt://neo4j:{PW}@{HOST}:7687"

    # Seed FalkorDB over Bolt using default dialect
    seed_fk = Session(fk_uri, pool_size=1)
    try:
        _cleanup_live_cypher_tag(seed_fk, tag)
        alice = LiveEagerPerson(id=f"{tag}_a", name="Alice", age=30)
        bob = LiveEagerEmployee(id=f"{tag}_b", name="Bob", age=25, role="Principal")
        seed_fk.register(alice)
        seed_fk.register(bob)
        seed_fk.flush()
        alice.friends.connect(bob, properties={"since": 2024, "note": "autodet"})
        bob.friends.connect(alice, properties={"since": 2025, "note": "cycle"})
        seed_fk.flush()

        # 1. Sync URI session with default dialect
        recorded_fk: list[str] = []
        hook = seed_fk.add_hook(before_execute=lambda stmt, _p: recorded_fk.append(stmt))
        try:
            seed_fk.clear()
            loaded = (
                seed_fk.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(
                    selectinload(LiveEagerPerson.friends).selectinload(LiveEagerPerson.friends)
                )
                .all()
            )
            assert seed_fk._server_product == "FalkorDB"
            assert len(recorded_fk) == 3
            assert all("elementId(" not in stmt for stmt in recorded_fk)
            assert all("id(" in stmt for stmt in recorded_fk)
            assert type(loaded[0].friends.all()[0]) is LiveEagerEmployee
            cycle_alice = loaded[0].friends.all()[0].friends.all()[0]
            assert cycle_alice is loaded[0]
            assert cycle_alice.id == alice.id
        finally:
            seed_fk.remove_hook(hook)

        # 2. Sync Neo4jBoltBridge with default dialect
        sync_drv = neo4j.GraphDatabase.driver(fk_uri)
        bridge_sess = Session(bridge=Neo4jBoltBridge(sync_drv))
        recorded_br: list[str] = []
        bridge_sess.add_hook(before_execute=lambda stmt, _p: recorded_br.append(stmt))
        try:
            loaded_br = (
                bridge_sess.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(selectinload(LiveEagerPerson.friends))
                .all()
            )
            assert bridge_sess._server_product == "FalkorDB"
            assert len(recorded_br) == 2
            assert all("elementId(" not in stmt for stmt in recorded_br)
            assert loaded_br[0].friends.with_edges()[0][1].note == "autodet"
        finally:
            bridge_sess.close()
            sync_drv.close()

        # 3. Async URI session with default dialect
        async_uri_sess = AsyncSession(fk_uri, pool_size=1)
        recorded_auri: list[str] = []
        async_uri_sess.add_hook(before_execute=lambda stmt, _p: recorded_auri.append(stmt))
        try:
            loaded_au = (
                await async_uri_sess.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(selectinload(LiveEagerPerson.friends))
                .all()
            )
            assert async_uri_sess._server_product == "FalkorDB"
            assert len(recorded_auri) == 2
            assert all("elementId(" not in stmt for stmt in recorded_auri)
            assert (await loaded_au[0].friends.all())[0].id == bob.id
        finally:
            await async_uri_sess.close()

        # 4. AsyncNeo4jBoltBridge with default dialect
        async_drv = neo4j.AsyncGraphDatabase.driver(fk_uri)
        async_br_sess = AsyncSession(bridge=AsyncNeo4jBoltBridge(async_drv))
        recorded_abr: list[str] = []
        async_br_sess.add_hook(before_execute=lambda stmt, _p: recorded_abr.append(stmt))
        try:
            loaded_abr = (
                await async_br_sess.query(LiveEagerPerson)
                .where(LiveEagerPerson.id == alice.id)
                .options(selectinload(LiveEagerPerson.friends))
                .all()
            )
            assert async_br_sess._server_product == "FalkorDB"
            assert len(recorded_abr) == 2
            assert all("elementId(" not in stmt for stmt in recorded_abr)
            assert (await loaded_abr[0].friends.with_edges())[0][1].note == "autodet"
        finally:
            await async_br_sess.close()
            await async_drv.close()
    finally:
        _cleanup_live_cypher_tag(seed_fk, tag)
        seed_fk.close()

    # 5. Neo4j 7687 with default dialect remains unaffected (emits elementId, exact 2 queries)
    neo_sess = Session(neo_uri, pool_size=1)
    recorded_neo: list[str] = []
    neo_sess.add_hook(before_execute=lambda stmt, _p: recorded_neo.append(stmt))
    try:
        _cleanup_live_cypher_tag(neo_sess, tag)
        na = LiveEagerPerson(id=f"{tag}_na", name="NeoAlice", age=30)
        nb = LiveEagerPerson(id=f"{tag}_nb", name="NeoBob", age=25)
        neo_sess.register(na)
        neo_sess.register(nb)
        neo_sess.flush()
        na.friends.connect(nb, properties={"since": 2024, "note": "neo"})
        neo_sess.flush()
        neo_sess.clear()
        recorded_neo.clear()
        neo_loaded = (
            neo_sess.query(LiveEagerPerson)
            .where(LiveEagerPerson.id == na.id)
            .options(selectinload(LiveEagerPerson.friends))
            .all()
        )
        assert neo_sess._server_product == "Neo4j"
        assert len(recorded_neo) == 2
        assert all("elementId(" in stmt for stmt in recorded_neo)
        assert neo_loaded[0].friends.all()[0].id == nb.id
    finally:
        _cleanup_live_cypher_tag(neo_sess, tag)
        neo_sess.close()


@pytest.mark.live
def test_live_duckpgq_eager_loading_subprocess() -> None:
    duckdb = pytest.importorskip("duckdb")
    probe = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        probe.execute("LOAD duckpgq;")
        probe.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as exc:
        probe.close()
        _skip_or_fail(f"DuckPGQ extension is not available: {exc}")
    probe.close()

    script = textwrap.dedent(
        """
        import duckdb
        from voyager_ogm import Field, Mapped, Node, Relationship, RelationshipFrom, RelationshipTo, Session, selectinload

        class DuckKnows(Relationship, type_name="ZZ_IMPL294D_DUCK_KNOWS"):
            edge_id: Mapped[str] = Field(primary_key=True)
            since: Mapped[int] = Field(default=2020)

        class DuckPerson(Node):
            __labels__ = ["ZzImpl294dDuckPerson"]
            id: Mapped[str] = Field(primary_key=True)
            name: Mapped[str]
            age: Mapped[int] = Field(default=0)
            friends: RelationshipTo["DuckPerson"] = RelationshipTo(
                target="DuckPerson", rel_type="ZZ_IMPL294D_DUCK_KNOWS", model=DuckKnows
            )
            followers: RelationshipFrom["DuckPerson"] = RelationshipFrom(
                target="DuckPerson", rel_type="ZZ_IMPL294D_DUCK_KNOWS", model=DuckKnows
            )

        con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
        con.execute("CREATE TABLE zz_impl294d_dp (id VARCHAR PRIMARY KEY, name VARCHAR, age INTEGER)")
        con.execute("INSERT INTO zz_impl294d_dp VALUES ('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28)")
        con.execute("CREATE TABLE zz_impl294d_dk (edge_id VARCHAR PRIMARY KEY, src_id VARCHAR, dst_id VARCHAR, since INTEGER)")
        con.execute("INSERT INTO zz_impl294d_dk VALUES ('e1', 'a1', 'b1', 2020), ('e2', 'b1', 'a1', 2021)")
        con.execute(
            'CREATE PROPERTY GRAPH zz_impl294d_dg '
            'VERTEX TABLES (zz_impl294d_dp LABEL "ZzImpl294dDuckPerson") '
            'EDGE TABLES (zz_impl294d_dk SOURCE KEY (src_id) REFERENCES zz_impl294d_dp (id) '
            'DESTINATION KEY (dst_id) REFERENCES zz_impl294d_dp (id) LABEL "ZZ_IMPL294D_DUCK_KNOWS")'
        )
        session = Session(bridge=con, dialect="duck_pgq", graph_name="zz_impl294d_dg")
        recorded = []
        session.add_hook(before_execute=lambda stmt, params: recorded.append((stmt, dict(params))))
        try:
            loaded = (
                session.query(DuckPerson)
                .where(DuckPerson.id.in_(["a1", "c1"]))
                .order_by(DuckPerson.id)
                .options(selectinload(DuckPerson.friends))
                .all()
            )
            assert len(recorded) == 2
            a1, c1 = loaded
            assert [f.id for f in a1.friends.all()] == ["b1"]
            assert c1.friends.all() == []
            edges = a1.friends.with_edges()
            assert len(edges) == 1 and (edges[0][1].edge_id, edges[0][1].since) == ("e1", 2020)
            assert len(recorded) == 2
            assert [f.id for f in a1.friends.all(refresh=True)] == ["b1"]

            session.clear()
            recorded.clear()
            cyc = (
                session.query(DuckPerson)
                .where(DuckPerson.id == "a1")
                .options(selectinload(DuckPerson.friends).selectinload(DuckPerson.friends))
                .all()
            )
            assert len(recorded) == 3
            assert cyc[0].friends.all()[0].friends.all()[0] is cyc[0]

            session.clear()
            recorded.clear()
            overlap = (
                session.query(DuckPerson)
                .where(DuckPerson.id == "a1")
                .options(
                    selectinload("friends.followers"),
                    selectinload("friends.friends"),
                )
                .all()
            )
            assert len(recorded) == 4
            assert overlap[0].friends.all()[0].followers.all()[0] is overlap[0]
            assert len(recorded) == 4

            session.clear()
            recorded.clear()
            assert (
                session.query(DuckPerson)
                .where(DuckPerson.id == "missing")
                .options(selectinload(DuckPerson.friends))
                .all()
                == []
            )
            assert len(recorded) == 1

            session.clear()
            recorded.clear()
            first_p = (
                session.query(DuckPerson)
                .order_by(DuckPerson.id)
                .options(selectinload(DuckPerson.friends))
                .first()
            )
            assert first_p is not None and first_p.id == "a1"
            assert len(recorded) == 2
            assert recorded[1][1] == {"keys": ["a1"]}
        finally:
            session.close()
            con.close()
        """
    )
    proc = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True)
    assert proc.returncode == 0, (
        f"DuckPGQ subprocess failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
    )


@pytest.mark.live
def test_live_relate_eager_loading_smoke() -> None:
    pytest.importorskip("relate")
    session = Session("relate://:memory:")
    try:
        _assert_live_graph_eager_suite(session, tag=f"zz_impl294d_relate_{uuid.uuid4().hex[:8]}")
    finally:
        session.close()
