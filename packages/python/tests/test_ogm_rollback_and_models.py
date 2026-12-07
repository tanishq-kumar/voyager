"""Regression tests for OGM transaction rollback and model/query API fixes."""

from __future__ import annotations

import json
import os

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    Field,
    GraphNode,
    Mapped,
    MockBridge,
    Node,
    Query,
    Relationship,
    RelationshipTo,
    Session,
    VoyagerError,
    node,
    relationship,
)


@relationship("ZZ_OGMFIX_KNOWS")
class RollbackKnows(Relationship):
    """Relationship model whose property is renamed in the database."""

    since: Mapped[int] = Field(name="since_year")


@node("ZzOgmFixPerson")
class RollbackPerson(Node):
    """Node used by the transaction and relationship tests."""

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    knows: RelationshipTo[RollbackPerson] = RelationshipTo(
        target="RollbackPerson", rel_type="ZZ_OGMFIX_KNOWS", model=RollbackKnows
    )


class NoKeyPerson(Node):
    """Model with neither a primary key nor an ``id`` field."""

    name: Mapped[str] = Field()


@node("ZzOgmFixDefaults")
class DefaultsBag(Node):
    """Model with every supported mutable literal default."""

    id: Mapped[str] = Field(primary_key=True)
    tags: Mapped[list[str]] = Field(default=[])
    attrs: Mapped[dict[str, int]] = Field(default={})
    labels: Mapped[set[str]] = Field(default=set())
    nested: Mapped[list[list[int]]] = Field(default=[[1]])


@node("ZzOgmFixMerge")
class MergePerson(Node):
    """Model used to check explicit ``None`` handling in MERGE payloads."""

    id: Mapped[str] = Field(primary_key=True)
    email: Mapped[str | None] = Field(default=None)
    note: Mapped[str | None] = Field(default=None)


@node("ZzOgmFixReadme")
class ReadmePerson(Node):
    """Model used by the documented unit-of-work example."""

    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    city: Mapped[str] = Field(default="London")
    role: Mapped[str | None] = Field(default=None)


def _mock_session(identity_map: bool) -> tuple[Session, MockBridge]:
    bridge = MockBridge()
    return Session(bridge=bridge, dialect="cypher", enable_identity_map=identity_map), bridge


def test_mutable_literal_defaults_are_copied_for_each_instance() -> None:
    first = DefaultsBag(id="first")
    second = DefaultsBag(id="second")

    assert first.tags is not second.tags
    assert first.attrs is not second.attrs
    assert first.labels is not second.labels
    assert first.nested is not second.nested

    first.tags.append("only-first")
    first.attrs["only"] = 1
    first.labels.add("only-first")
    first.nested[0].append(2)

    assert second.tags == []
    assert second.attrs == {}
    assert second.labels == set()
    assert second.nested == [[1]]


def test_register_and_save_without_a_key_raise_a_coded_error() -> None:
    session = Session(bridge=MockBridge(), dialect="cypher")
    with pytest.raises(VoyagerError, match="declares no primary key") as registered:
        session.register(NoKeyPerson(name="Ada"))
    assert registered.value.code == "MISSING_FIELD"

    with pytest.raises(VoyagerError, match="declares no primary key") as saved:
        NoKeyPerson(name="Ada").save(session=session)
    assert saved.value.code == "MISSING_FIELD"


def test_merge_writes_explicit_none_and_leaves_unset_defaults_alone() -> None:
    explicit = Query.merge(MergePerson(id="m1", email=None)).compile("cypher")
    assert "ON MATCH SET" in explicit.statement
    assert any(parameter is None for parameter in explicit.parameters.values())
    assert "email" in explicit.statement

    untouched = Query.merge(MergePerson(id="m1")).compile("cypher")
    assert "email" not in untouched.statement
    assert "note" not in untouched.statement


def test_connect_properties_apply_relationship_field_renames() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    alice = RollbackPerson(id="alice", name="Alice")
    bob = RollbackPerson(id="bob", name="Bob")
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    alice.knows.connect(bob, properties={"since": 2024})
    session.flush()

    statement = next(text for text, _ in bridge.executed_queries if "ZZ_OGMFIX_KNOWS" in text)
    assert "since_year" in statement
    assert "since =" not in statement


def test_readme_unit_of_work_example_runs() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "person": GraphNode(
                    id=1,
                    element_id="1",
                    labels=frozenset({"ZzOgmFixReadme"}),
                    properties={"id": "alice_42", "name": "Alice", "city": "London"},
                )
            }
        ]
    )
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    with session.unit_of_work():
        person = ReadmePerson.alias("person")
        record = session.execute(
            Query.match(person).where(person.id == "alice_42").return_(person=person)
        ).first()
        assert record is not None
        alice = ReadmePerson.from_graph_node(record["person"])
        session.register(alice)
        alice.city = "Cambridge"
        alice.role = "Lead Architect"
        session.flush()

    assert alice.city == "Cambridge"
    assert any("MERGE" in statement for statement, _ in bridge.executed_queries)


def test_age_compiled_columns_match_emitted_sql_aliases() -> None:
    person = RollbackPerson.alias("person")
    compiled = (
        Query.match(person).return_(person.name).compile("apache_age", graph_name="zz_ogmfix_graph")
    )

    assert 'AS ("name" agtype)' in compiled.statement
    assert [column.name for column in compiled.columns] == ["name"]


@pytest.mark.parametrize("identity_map", [False, True])
def test_sync_save_retry_after_rollback_writes_again(identity_map: bool) -> None:
    session, bridge = _mock_session(identity_map)
    person = RollbackPerson(id="save-retry", name="Alice")

    with pytest.raises(RuntimeError, match="abort"):
        with session.transaction():
            person.save(session=session)
            assert person.dirty_fields == {}
            raise RuntimeError("abort")

    assert person.dirty_fields == {"id": "save-retry", "name": "Alice"}
    result = person.save(session=session)
    assert result is not None
    assert result.total_records == 1
    assert len(bridge.executed_queries) == 2


@pytest.mark.parametrize("identity_map", [False, True])
def test_sync_flush_retry_after_rollback_writes_again(identity_map: bool) -> None:
    session, _ = _mock_session(identity_map)
    person = RollbackPerson(id="flush-retry", name="Alice")

    with pytest.raises(RuntimeError, match="abort"):
        with session.transaction():
            session.register(person)
            session.flush()
            assert person.dirty_fields == {}
            raise RuntimeError("abort")

    assert person.dirty_fields == {"id": "flush-retry", "name": "Alice"}
    results = session.flush()
    assert sum(result.total_records for result in results) == 1


@pytest.mark.parametrize("identity_map", [False, True])
def test_sync_rollback_discards_relationship_staged_in_transaction(identity_map: bool) -> None:
    session, bridge = _mock_session(identity_map)
    alice = RollbackPerson(id="rel-a", name="Alice")
    bob = RollbackPerson(id="rel-b", name="Bob")
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    with pytest.raises(RuntimeError, match="abort"):
        with session.transaction():
            alice.knows.connect(bob)
            assert len(session._pending_relationships) == 1
            raise RuntimeError("abort")

    assert session._pending_relationships == []
    session.flush()
    assert not any("ZZ_OGMFIX_KNOWS" in statement for statement, _ in bridge.executed_queries)


def test_sync_savepoint_rollback_restores_dirty_fields() -> None:
    session, _ = _mock_session(False)
    person = RollbackPerson(id="sp-retry", name="Alice")

    with session.transaction() as tx:
        with pytest.raises(RuntimeError, match="abort savepoint"):
            with tx.savepoint("zz_ogmfix_sp"):
                person.save(session=session)
                assert person.dirty_fields == {}
                raise RuntimeError("abort savepoint")
        assert person.dirty_fields == {"id": "sp-retry", "name": "Alice"}

    result = person.save(session=session)
    assert result is not None
    assert result.total_records == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("identity_map", [False, True])
async def test_async_save_retry_after_rollback_writes_again(identity_map: bool) -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=identity_map)
    person = RollbackPerson(id="async-save-retry", name="Alice")

    with pytest.raises(RuntimeError, match="abort"):
        async with session.transaction():
            await person.async_save(session=session)
            assert person.dirty_fields == {}
            raise RuntimeError("abort")

    assert person.dirty_fields == {"id": "async-save-retry", "name": "Alice"}
    result = await person.async_save(session=session)
    assert result is not None
    assert result.total_records == 1
    await session.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("identity_map", [False, True])
async def test_async_rollback_discards_relationship_staged_in_transaction(
    identity_map: bool,
) -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=identity_map)
    alice = RollbackPerson(id="async-rel-a", name="Alice")
    bob = RollbackPerson(id="async-rel-b", name="Bob")
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    with pytest.raises(RuntimeError, match="abort"):
        async with session.transaction():
            alice.knows.connect(bob)
            assert len(session._pending_relationships) == 1
            raise RuntimeError("abort")

    assert session._pending_relationships == []
    await session.flush()
    assert not any("ZZ_OGMFIX_KNOWS" in statement for statement, _ in bridge.executed_queries)
    await session.close()


HOST = get_test_host()


def _live_skip(port: int, engine: str) -> None:
    if is_port_open(HOST, port):
        return
    message = f"{engine} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in ("1", "true", "yes"):
        pytest.fail(message)
    pytest.skip(message)


def _execute_raw(session: Session, statement: str, age_graph: str | None = None) -> object:
    if age_graph is None:
        return session.execute(statement)
    return session.execute(
        f"SELECT * FROM ag_catalog.cypher('{age_graph}', $$ {statement} $$) AS (res agtype)"
    )


def _exercise_live_rollback(session: Session, age_graph: str | None = None) -> None:
    _execute_raw(session, "MATCH (n:ZzOgmFixPerson) DETACH DELETE n", age_graph)
    person = RollbackPerson(id="live", name="Alice")
    with pytest.raises(RuntimeError, match="abort"):
        with session.transaction():
            person.save(session=session)
            assert person.dirty_fields == {}
            raise RuntimeError("abort")

    assert person.dirty_fields == {"id": "live", "name": "Alice"}
    result = person.save(session=session)
    assert result is not None
    assert result.total_records == 1

    rows = _execute_raw(
        session,
        "MATCH (n:ZzOgmFixPerson {id: 'live'}) RETURN n.name AS name",
        age_graph,
    ).all()
    assert rows
    value = rows[0]["res"] if age_graph is not None else rows[0]["name"]
    if isinstance(value, str) and value.startswith('"'):
        value = json.loads(value)
    assert value == "Alice"


@pytest.mark.live
def test_live_neo4j_rollback_restores_save_state() -> None:
    _live_skip(7687, "Neo4j")
    session = Session(f"bolt://neo4j:voyagerpass123@{HOST}:7687", dialect="cypher")
    try:
        _exercise_live_rollback(session)
    finally:
        _execute_raw(session, "MATCH (n:ZzOgmFixPerson) DETACH DELETE n")
        session.close()


@pytest.mark.live
def test_live_age_rollback_restores_save_state() -> None:
    _live_skip(5455, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = "zz_ogmfix_graph"
    with psycopg.connect(
        f"host={HOST} port=5455 user=postgres password=voyagerpass123 dbname=voyager_graph"
    ) as conn:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age'")
            cur.execute('SET search_path = ag_catalog, "$user", public')
            cur.execute("SELECT count(*) FROM ag_catalog.ag_graph WHERE name = %s", (graph,))
            if cur.fetchone()[0] == 0:
                cur.execute("SELECT ag_catalog.create_graph(%s)", (graph,))
        conn.commit()

    session = Session(
        f"age://postgres:voyagerpass123@{HOST}:5455/voyager_graph?graph={graph}",
        dialect="age",
        graph_name=graph,
    )
    try:
        _exercise_live_rollback(session, graph)
    finally:
        _execute_raw(session, "MATCH (n:ZzOgmFixPerson) DETACH DELETE n", graph)
        session.close()
        with psycopg.connect(
            f"host={HOST} port=5455 user=postgres password=voyagerpass123 dbname=voyager_graph"
        ) as conn:
            with conn.cursor() as cur:
                cur.execute("LOAD 'age'")
                cur.execute('SET search_path = ag_catalog, "$user", public')
                cur.execute("SELECT ag_catalog.drop_graph(%s, true)", (graph,))
            conn.commit()
