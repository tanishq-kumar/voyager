"""Regression tests for disabled identity-map navigation and eager loading flush behaviour."""

from __future__ import annotations

from collections.abc import Callable

import pytest
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    Field,
    Mapped,
    MockBridge,
    Node,
    Relationship,
    RelationshipTo,
    Session,
    selectinload,
)
from voyager_ogm.models import reset_alias_counters

QueryResponder = Callable[[str, dict[str, object]], list[dict[str, object]]]


class DisabledKnows(Relationship, type_name="ZZ_IMPL683_DISABLED_KNOWS"):
    since: Mapped[int] = Field(default=2020)


class DisabledPerson(Node):
    __labels__ = ["ZzImpl683DisabledPerson"]

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    age: Mapped[int] = Field(default=0)
    friends: RelationshipTo[DisabledPerson] = RelationshipTo(
        target="DisabledPerson", rel_type="ZZ_IMPL683_DISABLED_KNOWS", model=DisabledKnows
    )
    mentor: RelationshipTo[DisabledPerson] = RelationshipTo(
        target="DisabledPerson",
        rel_type="ZZ_IMPL683_DISABLED_MENTOR",
        model=DisabledKnows,
        cardinality="one",
    )


class DispatchSyncBridge(MockBridge):
    def __init__(self, responder: QueryResponder) -> None:
        super().__init__()
        self._responder = responder

    def execute(
        self, statement: str, parameters: dict[str, object] | None = None
    ) -> list[dict[str, object]]:
        super().execute(statement, parameters)
        return self._responder(statement, dict(parameters or {}))


class DispatchAsyncBridge(AsyncMockBridge):
    def __init__(self, responder: QueryResponder) -> None:
        super().__init__()
        self._responder = responder

    async def execute(
        self, statement: str, parameters: dict[str, object] | None = None
    ) -> list[dict[str, object]]:
        await super().execute(statement, parameters)
        return self._responder(statement, dict(parameters or {}))


def _alice_row() -> dict[str, object]:
    return {
        "id": "alice",
        "name": "Alice",
        "age": 30,
        "__voyager_eid": "4:n:1",
        "__voyager_labels": ["ZzImpl683DisabledPerson"],
    }


def _nav_row() -> dict[str, object]:
    return {
        "id": "bob",
        "name": "Bob",
        "age": 25,
        "__voyager_rel_since": 2020,
        "__voyager_rel_eid": "5:r:1",
    }


def _eager_row() -> dict[str, object]:
    return {
        "__voyager_src_key": "alice",
        "id": "bob",
        "name": "Bob",
        "age": 25,
        "__voyager_rel_since": 2020,
        "__voyager_dst_eid": "4:n:2",
        "__voyager_dst_labels": ["ZzImpl683DisabledPerson"],
        "__voyager_rel_eid": "5:r:1",
    }


def _responder(statement: str, _params: dict[str, object]) -> list[dict[str, object]]:
    if "WHERE src.id IN $keys" in statement:
        return [_eager_row()]
    if "__voyager_eid" in statement:
        return [_alice_row()]
    if " RETURN " in statement or " COLUMNS (" in statement:
        return [_nav_row()]
    return [_alice_row()]


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


@pytest.mark.parametrize("operation", ["all", "first", "one", "with_edges"])
def test_navigation_disabled_map_is_attached_but_not_flushed(operation: str) -> None:
    bridge = DispatchSyncBridge(_responder)
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)
    alice = session.query(DisabledPerson).where(DisabledPerson.id == "alice").first()
    assert alice is not None
    assert session._flush_registrations == {}

    manager = alice.mentor if operation == "one" else alice.friends
    loaded = getattr(manager, operation)()
    if operation == "with_edges":
        target, edge = loaded[0]
        target.name = "Edited"
        edge.since = 2021
        assert edge.dirty_fields == {"since": 2021}
    elif operation == "all":
        target = loaded[0]
        target.name = "Edited"
    else:
        target = loaded
        target.name = "Edited"

    assert target._session_ref is not None and target._session_ref() is session
    assert session._node_identity_map == {}
    assert session._flush_registrations == {}
    assert target.dirty_fields == {"name": "Edited"}
    executed_before_flush = len(bridge.executed_queries)
    assert session.flush() == []
    assert len(bridge.executed_queries) == executed_before_flush


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["all", "first", "one", "with_edges"])
async def test_async_navigation_disabled_map_is_attached_but_not_flushed(
    operation: str,
) -> None:
    bridge = DispatchAsyncBridge(_responder)
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=False)
    alice = await session.query(DisabledPerson).where(DisabledPerson.id == "alice").first()
    assert alice is not None
    assert session._flush_registrations == {}

    manager = alice.mentor if operation == "one" else alice.friends
    method = getattr(manager, operation)
    loaded = await method()
    if operation == "with_edges":
        target, edge = loaded[0]
        target.name = "Edited"
        edge.since = 2021
        assert edge.dirty_fields == {"since": 2021}
    elif operation == "all":
        target = loaded[0]
        target.name = "Edited"
    else:
        target = loaded
        target.name = "Edited"

    assert target._session_ref is not None and target._session_ref() is session
    assert session._node_identity_map == {}
    assert session._flush_registrations == {}
    assert target.dirty_fields == {"name": "Edited"}
    executed_before_flush = len(bridge.sync_mock.executed_queries)
    assert await session.flush() == []
    assert len(bridge.sync_mock.executed_queries) == executed_before_flush


def test_explicit_register_and_save_still_write_with_disabled_map() -> None:
    bridge = DispatchSyncBridge(_responder)
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)
    alice = session.query(DisabledPerson).where(DisabledPerson.id == "alice").first()
    assert alice is not None
    bob = alice.friends.all()[0]
    session.register(bob)
    bob.name = "RegisteredEdited"
    results = session.flush()
    assert len(results) == 1
    assert results[0].total_records == 1
    statement, parameters = bridge.executed_queries[-1]
    assert "UNWIND" in statement
    batch = parameters["batch"]
    assert len(batch) == 1
    assert batch[0]["id"] == "bob"
    assert batch[0]["name"] == "RegisteredEdited"

    bridge_save = DispatchSyncBridge(_responder)
    session_save = Session(bridge=bridge_save, dialect="cypher", enable_identity_map=False)
    alice_save = session_save.query(DisabledPerson).where(DisabledPerson.id == "alice").first()
    assert alice_save is not None
    bob_save = alice_save.friends.all()[0]
    bob_save.name = "SavedEdited"
    save_result = bob_save.save()
    assert save_result is not None
    assert save_result.total_records == 1
    statement_save, parameters_save = bridge_save.executed_queries[-1]
    assert "UNWIND" in statement_save
    save_batch = parameters_save["batch"]
    assert len(save_batch) == 1
    assert save_batch[0]["id"] == "bob"
    assert save_batch[0]["name"] == "SavedEdited"


@pytest.mark.asyncio
async def test_async_explicit_register_still_writes_with_disabled_map() -> None:
    bridge = DispatchAsyncBridge(_responder)
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=False)
    alice = await session.query(DisabledPerson).where(DisabledPerson.id == "alice").first()
    assert alice is not None
    bob = (await alice.friends.all())[0]
    session.register(bob)
    bob.name = "RegisteredEdited"
    results = await session.flush()
    assert len(results) == 1
    assert results[0].total_records == 1
    statement, parameters = bridge.sync_mock.executed_queries[-1]
    assert "UNWIND" in statement
    batch = parameters["batch"]
    assert len(batch) == 1
    assert batch[0]["id"] == "bob"
    assert batch[0]["name"] == "RegisteredEdited"


def test_selectinload_disabled_map_targets_are_attached_but_not_flushed() -> None:
    bridge = DispatchSyncBridge(_responder)
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)
    people = session.query(DisabledPerson).options(selectinload(DisabledPerson.friends)).all()
    alice = people[0]
    assert alice.friends.is_loaded is True
    assert session._flush_registrations == {}
    friend = alice.friends.all()[0]
    assert friend._session_ref is not None and friend._session_ref() is session
    friend.name = "EagerEdited"
    assert friend.dirty_fields == {"name": "EagerEdited"}
    executed_before_flush = len(bridge.executed_queries)
    assert session.flush() == []
    assert len(bridge.executed_queries) == executed_before_flush

    session.register(friend)
    results = session.flush()
    assert len(results) == 1
    assert results[0].total_records == 1


@pytest.mark.asyncio
async def test_async_selectinload_disabled_map_targets_are_attached_but_not_flushed() -> None:
    bridge = DispatchAsyncBridge(_responder)
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=False)
    people = await session.query(DisabledPerson).options(selectinload(DisabledPerson.friends)).all()
    alice = people[0]
    assert alice.friends.is_loaded is True
    assert session._flush_registrations == {}
    friend = (await alice.friends.all())[0]
    assert friend._session_ref is not None and friend._session_ref() is session
    friend.name = "EagerEdited"
    assert friend.dirty_fields == {"name": "EagerEdited"}
    executed_before_flush = len(bridge.sync_mock.executed_queries)
    assert await session.flush() == []
    assert len(bridge.sync_mock.executed_queries) == executed_before_flush

    session.register(friend)
    results = await session.flush()
    assert len(results) == 1
    assert results[0].total_records == 1
